use crate::identity;
use crate::ingest::extract::{
    Conversation, Message, Person, RawRecord, Snapshot, derive_name, extract_attachments, extract_reactions,
    render_text,
};
use crate::ingest::sync;
use crate::live::clients::chatsvc;
use crate::live::error::LiveError;
use crate::live::policy::{self, Action, Principal};
use crate::live::refs::MessageRef;
use crate::live::service::{ArchiveSource, LiveService, resolve_scope};
use crate::query::resolve::{self, Strictness};
use crate::storage::{archive, db};
use crate::timeutil;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const DEFAULT_BACKFILL_MAX_PAGES: usize = 20;
pub const DEFAULT_BACKFILL_PAGE_SIZE: usize = 200;

#[derive(Debug, Clone)]
pub struct BackfillRequest {
    pub chat: Option<String>,
    pub all: bool,
    pub since: Option<String>,
    pub max_pages: usize,
    pub page_size: usize,
    pub conversations_only: bool,
}

fn str_any(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str).map(str::trim)
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    String::new()
}

fn val_any<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

fn conv_id_from_link(link: &str) -> Option<(String, Option<String>)> {
    let idx = link.find("/conversations/")?;
    let rest = &link[idx + "/conversations/".len()..];
    let seg = rest.split(['/', '?']).next()?;
    let decoded = crate::live::cookies::urlencoding_decode(seg);
    if decoded.is_empty() {
        return None;
    }
    if let Some((cid, tail)) = decoded.split_once(";messageid=") {
        let rt = tail.trim();
        Some((cid.to_string(), (!rt.is_empty()).then(|| rt.to_string())))
    } else {
        Some((decoded, None))
    }
}

fn kind_from_chatsvc(conv_id: &str, conv_type: &str, thread_type: &str) -> String {
    if conv_id.starts_with("48:") {
        return "system".to_string();
    }
    match thread_type.to_ascii_lowercase().as_str() {
        "topic" | "channel" => "channel".to_string(),
        "meeting" => "meeting".to_string(),
        "space" => "team".to_string(),
        "engagecommunity" => "community".to_string(),
        "chat" | "group" => "chat".to_string(),
        _ => match conv_type.to_ascii_lowercase().as_str() {
            "topic" => "channel".to_string(),
            "meeting" => "meeting".to_string(),
            "space" => "team".to_string(),
            _ => {
                if conv_id.ends_with("@thread.tacv2") {
                    "channel".to_string()
                } else {
                    "chat".to_string()
                }
            }
        },
    }
}

fn load_name_maps(conn: &Connection) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut by_mri = HashMap::new();
    let mut by_oid = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT mri, name FROM people WHERE name IS NOT NULL AND name != ''")
        && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    {
        for (mri, name) in rows.flatten() {
            if identity::is_placeholder_name(&name) {
                continue;
            }
            let o = identity::oid(&mri);
            if !o.is_empty() {
                by_oid.insert(o, name.clone());
            }
            by_mri.insert(mri, name);
        }
    }
    (by_mri, by_oid)
}

fn extract_member_people(v: &Value, people: &mut HashMap<String, Person>) {
    let Some(arr) = v.get("members").and_then(Value::as_array) else {
        return;
    };
    for m in arr {
        let Some(mo) = m.as_object() else { continue };
        let mri = identity::extract_mri(&str_any(mo, &["id", "mri", "userLink"]));
        let name = str_any(mo, &["friendlyName", "displayName"]);
        if mri.is_empty() || identity::is_placeholder_name(&name) {
            continue;
        }
        people.entry(mri.clone()).or_insert_with(|| Person {
            mri,
            name,
            email: str_any(mo, &["email", "userPrincipalName"]),
            job_title: String::new(),
            department: String::new(),
            kind: "person".to_string(),
            departed: false,
            raw: m.clone(),
        });
    }
}

fn parse_chatsvc_conversation(
    v: &Value,
    name_of: &dyn Fn(&str) -> String,
    me_mri: Option<&str>,
) -> Option<Conversation> {
    let co = v.as_object()?;
    let id = str_any(co, &["id"]);
    if id.is_empty() {
        return None;
    }
    let tp = co.get("threadProperties").and_then(Value::as_object);
    let props = co.get("properties").and_then(Value::as_object);
    let conv_type = str_any(co, &["type"]);
    let thread_type = tp
        .map(|t| str_any(t, &["threadType", "productThreadType"]))
        .unwrap_or_default();
    let kind = kind_from_chatsvc(&id, &conv_type, &thread_type);
    let topic = tp
        .map(|t| {
            let s = str_any(t, &["topic"]);
            if !s.is_empty() {
                s
            } else {
                str_any(t, &["spaceThreadTopic"])
            }
        })
        .unwrap_or_default();
    let team_id = tp
        .map(|t| str_any(t, &["teamId", "spaceId"]))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let s = str_any(co, &["teamId"]);
            (!s.is_empty()).then_some(s)
        });
    let members: Vec<String> = co
        .get("members")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.as_object()
                        .map(|mo| identity::extract_mri(&str_any(mo, &["id", "mri", "userLink"])))
                        .filter(|s| !s.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    let last_message_at = co
        .get("lastMessage")
        .and_then(Value::as_object)
        .and_then(|lm| val_any(lm, &["originalarrivaltime", "originalArrivalTime", "composetime"]))
        .and_then(timeutil::to_ms)
        .or_else(|| {
            props
                .and_then(|p| val_any(p, &["lastimreceivedtime"]))
                .and_then(timeutil::to_ms)
        });
    let (name, fallback) = if !topic.is_empty() && !identity::is_placeholder_name(&topic) {
        (topic.clone(), false)
    } else {
        derive_name(&id, &members, name_of, me_mri)
    };
    Some(Conversation {
        id,
        kind,
        name,
        name_is_fallback: fallback,
        topic,
        team_id,
        members,
        last_message_at,
        raw: v.clone(),
    })
}

pub(crate) fn parse_chatsvc_message(
    v: &Value,
    default_conv_id: &str,
    name_of: &dyn Fn(&str) -> String,
) -> Option<(Message, RawRecord)> {
    let mo = v.as_object()?;
    let link_info = val_any(mo, &["conversationLink"])
        .and_then(Value::as_str)
        .and_then(conv_id_from_link);
    let mut conv_id = str_any(mo, &["conversationid", "conversationId"]);
    if conv_id.is_empty() {
        conv_id = link_info
            .as_ref()
            .map(|(c, _)| c.clone())
            .unwrap_or_else(|| default_conv_id.to_string());
    }
    let mid = val_any(mo, &["id", "messageid", "messageId"])
        .and_then(identity::clean_id)
        .unwrap_or_default();
    if conv_id.is_empty() || mid.is_empty() {
        return None;
    }
    let props = match mo.get("properties") {
        Some(p @ Value::Object(_)) => p.clone(),
        _ => Value::Object(Map::new()),
    };
    let props_obj = props.as_object();
    let content = str_any(mo, &["content"]);
    let mtype = {
        let t = str_any(mo, &["messagetype", "messageType"]);
        if t.is_empty() { "Unknown".to_string() } else { t }
    };
    let sender_mri = {
        let from_raw = str_any(mo, &["creator", "from"]);
        identity::extract_mri(&from_raw)
    };
    let sender_name = {
        let s1 = str_any(mo, &["imdisplayname", "imDisplayName"]);
        let s2 = str_any(mo, &["fromDisplayNameInToken"]);
        let s3 = if !sender_mri.is_empty() {
            name_of(&sender_mri)
        } else {
            String::new()
        };
        [s1.as_str(), s2.as_str(), s3.as_str()]
            .into_iter()
            .find(|s| !identity::is_placeholder_name(s))
            .or_else(|| {
                [s1.as_str(), s2.as_str(), s3.as_str()]
                    .into_iter()
                    .find(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string()
    };
    let version = val_any(mo, &["version"])
        .and_then(timeutil::to_ms)
        .or_else(|| val_any(mo, &["version"]).and_then(identity::ms))
        .unwrap_or(0);
    let arrived_at = val_any(
        mo,
        &[
            "originalarrivaltime",
            "originalArrivalTime",
            "composetime",
            "composeTime",
            "clientArrivalTime",
        ],
    )
    .and_then(timeutil::to_ms)
    .or_else(|| identity::ms_str(&mid));
    let edited_at = props_obj
        .and_then(|p| val_any(p, &["edittime", "editTime"]))
        .and_then(timeutil::to_ms)
        .or_else(|| val_any(mo, &["edittime", "editTime"]).and_then(timeutil::to_ms));
    let deleted_at = props_obj
        .and_then(|p| val_any(p, &["deletetime", "deleteTime"]))
        .and_then(timeutil::to_ms)
        .or_else(|| val_any(mo, &["deletetime", "deleteTime"]).and_then(timeutil::to_ms));
    let parent_id = {
        let p = str_any(mo, &["parentMessageId", "rootMessageId", "rootmessageid"]);
        if !p.is_empty() {
            Some(p)
        } else {
            props_obj
                .map(|po| str_any(po, &["parentMessageId", "rootMessageId"]))
                .filter(|s| !s.is_empty())
                .or_else(|| link_info.and_then(|(_, rt)| rt))
        }
    };
    let thread_id = parent_id.clone().or_else(|| Some(mid.clone()));
    let subject = props_obj.map(|p| str_any(p, &["subject"])).unwrap_or_default();
    let importance = props_obj.map(|p| str_any(p, &["importance"])).unwrap_or_default();
    let (kind, text) = render_text(&mtype, &content, &props, name_of);
    let reactions = extract_reactions(&props, name_of);
    let attachments = extract_attachments(&props, &content);

    let mut raw_rec = mo.clone();
    raw_rec.insert("source".to_string(), Value::String("chatsvc".to_string()));
    let raw = RawRecord {
        source: "message".to_string(),
        key: format!("{conv_id}/{mid}"),
        data: Value::Object(raw_rec),
    };
    let msg = Message {
        conversation_id: conv_id,
        message_id: mid,
        thread_id,
        parent_id,
        version,
        arrived_at,
        edited_at,
        deleted_at,
        sender_mri,
        sender_name,
        message_type: mtype,
        kind,
        content_html: content,
        text,
        subject,
        importance,
        reactions,
        attachments,
        properties: props,
        raw: v.clone(),
    };
    Some((msg, raw))
}

fn update_backfill_state(
    conn: &Connection,
    conv_id: &str,
    oldest_ms: Option<i64>,
    newest_ms: Option<i64>,
    complete: bool,
    now: i64,
) {
    if !db::table_exists(conn, "backfill_state") {
        return;
    }
    let comp: i64 = if complete { 1 } else { 0 };
    let _ = conn.execute(
        "INSERT INTO backfill_state (conversation_id, oldest_msg_ms, newest_msg_ms, complete, last_backfill_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (conversation_id) DO UPDATE SET
             oldest_msg_ms = CASE
                 WHEN excluded.oldest_msg_ms IS NULL THEN oldest_msg_ms
                 WHEN oldest_msg_ms IS NULL THEN excluded.oldest_msg_ms
                 ELSE MIN(oldest_msg_ms, excluded.oldest_msg_ms)
             END,
             newest_msg_ms = CASE
                 WHEN excluded.newest_msg_ms IS NULL THEN newest_msg_ms
                 WHEN newest_msg_ms IS NULL THEN excluded.newest_msg_ms
                 ELSE MAX(newest_msg_ms, excluded.newest_msg_ms)
             END,
             complete = MAX(complete, excluded.complete),
             last_backfill_at = excluded.last_backfill_at",
        params![conv_id, oldest_ms, newest_ms, comp, now],
    );
}

impl LiveService {
    pub fn backfill(
        &self,
        archive_src: ArchiveSource<'_>,
        principal: &Principal,
        req: BackfillRequest,
    ) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        if req.chat.is_none() && !req.all && !req.conversations_only {
            return Err(LiveError::bad(
                "Specify a chat name/id, --all, or --conversations-only to backfill.",
            ));
        }
        let since_ms = match req.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) if s.eq_ignore_ascii_case("all") => None,
            Some(s) => timeutil::parse_when(Some(s), false).map_err(LiveError::bad)?,
        };
        let scope = resolve_scope(principal);
        let target_conv_id = match req.chat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => {
                let resolved = archive_src
                    .with_conn(|conn| Ok(resolve::resolve_chat_scoped(conn, c, Strictness::Strict, scope)?.0))?;
                Some(resolved.id)
            }
            None => None,
        };

        let tok = self.session.skypetoken()?;
        let page_size = req.page_size.clamp(1, 200);
        let max_pages = req.max_pages.clamp(1, 500);

        let _lock = sync::acquire_sync_lock(60.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let (by_mri, by_oid) = load_name_maps(&conn);
        let me_mri = archive::me_mri(&conn).or_else(|| {
            (!tok.skype_id.is_empty()).then(|| {
                if tok.skype_id.starts_with("8:") {
                    tok.skype_id.clone()
                } else {
                    format!("8:orgid:{}", tok.skype_id)
                }
            })
        });
        let name_of = |mri: &str| -> String {
            by_mri
                .get(mri)
                .or_else(|| by_oid.get(&identity::oid(mri)))
                .cloned()
                .unwrap_or_else(|| mri.to_string())
        };

        let mut conversations: HashMap<String, Conversation> = HashMap::new();
        let mut people: HashMap<String, Person> = HashMap::new();
        let mut records: Vec<RawRecord> = Vec::new();
        let mut conv_ids_to_fetch: Vec<String> = Vec::new();
        let mut conversations_fetched: usize = 0;

        if let Some(ref cid) = target_conv_id {
            if let Ok(thread_val) = chatsvc::get_thread(&self.transport, &tok, cid) {
                extract_member_people(&thread_val, &mut people);
                if let Some(conv) = parse_chatsvc_conversation(&thread_val, &name_of, me_mri.as_deref()) {
                    records.push(RawRecord {
                        source: "conversation".to_string(),
                        key: conv.id.clone(),
                        data: thread_val,
                    });
                    conversations.insert(conv.id.clone(), conv);
                    conversations_fetched += 1;
                }
            }
            conv_ids_to_fetch.push(cid.clone());
        } else {
            let mut next_url: Option<String> = None;
            let mut seen_urls: HashSet<String> = HashSet::new();
            for _ in 0..max_pages {
                let resp = self.track_upstream(chatsvc::list_conversations(
                    &self.transport,
                    &tok,
                    page_size,
                    next_url.as_deref(),
                ))?;
                let list = resp
                    .get("conversations")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for item in &list {
                    extract_member_people(item, &mut people);
                    if let Some(conv) = parse_chatsvc_conversation(item, &name_of, me_mri.as_deref()) {
                        let cid = conv.id.clone();
                        let skip_msgs = conv.kind == "system";
                        records.push(RawRecord {
                            source: "conversation".to_string(),
                            key: cid.clone(),
                            data: item.clone(),
                        });
                        conversations.insert(cid.clone(), conv);
                        conversations_fetched += 1;
                        if !req.conversations_only && !skip_msgs && !conv_ids_to_fetch.contains(&cid) {
                            conv_ids_to_fetch.push(cid);
                        }
                    }
                }
                let bl = resp
                    .get("_metadata")
                    .and_then(|m| m.get("backwardLink"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                match bl {
                    Some(u) if seen_urls.insert(u.clone()) => next_url = Some(u),
                    _ => break,
                }
            }
        }

        let mut messages: Vec<Message> = Vec::new();
        let mut total_pages: usize = 0;
        let mut truncated = false;
        let mut skipped_conversations: usize = 0;
        let mut state_updates: Vec<(String, Option<i64>, Option<i64>, bool)> = Vec::new();

        if !req.conversations_only {
            for cid in &conv_ids_to_fetch {
                let mut backward: Option<String> = None;
                let mut seen_links: HashSet<String> = HashSet::new();
                let mut conv_oldest: Option<i64> = None;
                let mut conv_newest: Option<i64> = None;
                let mut conv_complete = false;
                let mut pages_for_conv = 0usize;
                let mut conv_skipped = false;

                while pages_for_conv < max_pages {
                    let resp = match self.track_upstream(chatsvc::list_messages(
                        &self.transport,
                        &tok,
                        cid,
                        page_size,
                        since_ms,
                        backward.as_deref(),
                    )) {
                        Ok(r) => r,
                        Err(e)
                            if target_conv_id.is_none()
                                && !matches!(
                                    e.kind,
                                    crate::live::error::LiveErrorKind::Unauthorized
                                        | crate::live::error::LiveErrorKind::RateLimited
                                        | crate::live::error::LiveErrorKind::Unavailable
                                ) =>
                        {
                            skipped_conversations += 1;
                            conv_skipped = true;
                            break;
                        }
                        Err(e) => return Err(e),
                    };
                    pages_for_conv += 1;
                    total_pages += 1;
                    let batch = resp
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut reached_since = false;
                    for raw_msg in &batch {
                        if let Some((msg, rec)) = parse_chatsvc_message(raw_msg, cid, &name_of) {
                            if let Some(t) = msg.arrived_at {
                                conv_oldest = Some(conv_oldest.map_or(t, |cur| cur.min(t)));
                                conv_newest = Some(conv_newest.map_or(t, |cur| cur.max(t)));
                                if let Some(lo) = since_ms
                                    && t < lo
                                {
                                    reached_since = true;
                                }
                            }
                            if !conversations.contains_key(&msg.conversation_id) {
                                let (cname, fb) = derive_name(&msg.conversation_id, &[], &name_of, me_mri.as_deref());
                                conversations.insert(
                                    msg.conversation_id.clone(),
                                    Conversation {
                                        id: msg.conversation_id.clone(),
                                        kind: if msg.conversation_id.starts_with("48:") {
                                            "system".to_string()
                                        } else {
                                            "chat".to_string()
                                        },
                                        name: cname,
                                        name_is_fallback: fb,
                                        topic: String::new(),
                                        team_id: None,
                                        members: Vec::new(),
                                        last_message_at: msg.arrived_at,
                                        raw: Value::Object(Map::new()),
                                    },
                                );
                            }
                            messages.push(msg);
                            records.push(rec);
                        }
                    }
                    if reached_since || batch.is_empty() {
                        if batch.is_empty() {
                            conv_complete = true;
                        }
                        break;
                    }
                    let next_bl = resp
                        .get("_metadata")
                        .and_then(|m| m.get("backwardLink"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    match next_bl {
                        Some(u) if seen_links.insert(u.clone()) => backward = Some(u),
                        _ => {
                            conv_complete = true;
                            break;
                        }
                    }
                }
                if conv_skipped {
                    continue;
                }
                if !conv_complete && pages_for_conv >= max_pages {
                    truncated = true;
                }
                state_updates.push((cid.clone(), conv_oldest, conv_newest, conv_complete));
            }
        }

        let messages_fetched = messages.len();
        let snap = Snapshot {
            me_mri,
            people,
            conversations,
            messages,
            stats: BTreeMap::new(),
            records,
        };
        let now = timeutil::now_ms();
        let merged = archive::apply_snapshot(&conn, &snap, Some(now)).map_err(|e| LiveError::internal(e.0))?;
        for (cid, oldest, newest, complete) in state_updates {
            update_backfill_state(&conn, &cid, oldest, newest, complete, now);
        }
        let _ = db::wal_checkpoint(&conn, "TRUNCATE");

        let mut out = Map::new();
        out.insert("ok".into(), json!(true));
        out.insert("chatId".into(), json!(target_conv_id));
        out.insert("conversationsFetched".into(), json!(conversations_fetched));
        out.insert(
            "conversationsNew".into(),
            json!(merged.get("conversations_new").copied().unwrap_or(0)),
        );
        out.insert("messagesFetched".into(), json!(messages_fetched));
        out.insert(
            "messagesNew".into(),
            json!(merged.get("messages_new").copied().unwrap_or(0)),
        );
        out.insert(
            "messagesEdited".into(),
            json!(merged.get("messages_edited").copied().unwrap_or(0)),
        );
        out.insert(
            "messagesDeleted".into(),
            json!(merged.get("messages_deleted").copied().unwrap_or(0)),
        );
        out.insert(
            "revisionsNew".into(),
            json!(merged.get("revisions_new").copied().unwrap_or(0)),
        );
        out.insert("pages".into(), json!(total_pages));
        out.insert("truncated".into(), json!(truncated));
        if skipped_conversations > 0 {
            out.insert("skippedConversations".into(), json!(skipped_conversations));
        }
        Ok(Value::Object(out))
    }

    pub fn fetch_live_message(
        &self,
        principal: &Principal,
        conv_id: &str,
        message_id: &str,
        thread_root: Option<&str>,
    ) -> Result<bool, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        let tok = self.session.skypetoken()?;
        let target = MessageRef {
            conversation_id: conv_id.to_string(),
            chat_name: conv_id.to_string(),
            chat_kind: if conv_id.ends_with("@thread.tacv2") {
                "channel".to_string()
            } else {
                "chat".to_string()
            },
            message_id: message_id.to_string(),
            thread_root: thread_root.map(String::from),
            sender_mri: String::new(),
        };
        let raw_msg = self.track_upstream(chatsvc::get_message(&self.transport, &tok, &target))?;
        let _lock = sync::acquire_sync_lock(30.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let (by_mri, by_oid) = load_name_maps(&conn);
        let name_of = |mri: &str| -> String {
            by_mri
                .get(mri)
                .or_else(|| by_oid.get(&identity::oid(mri)))
                .cloned()
                .unwrap_or_else(|| mri.to_string())
        };
        let Some((msg, rec)) = parse_chatsvc_message(&raw_msg, conv_id, &name_of) else {
            return Ok(false);
        };
        let snap = Snapshot {
            me_mri: None,
            people: HashMap::new(),
            conversations: HashMap::new(),
            messages: vec![msg],
            stats: BTreeMap::new(),
            records: vec![rec],
        };
        let _ = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
        Ok(true)
    }

    pub fn hydrate_thread_metadata(&self, principal: &Principal, conv_id: &str) -> Result<bool, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        let tok = self.session.skypetoken()?;
        let thread_val = self.track_upstream(chatsvc::get_thread(&self.transport, &tok, conv_id))?;
        let _lock = sync::acquire_sync_lock(30.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let (by_mri, by_oid) = load_name_maps(&conn);
        let me_mri = archive::me_mri(&conn);
        let name_of = |mri: &str| -> String {
            by_mri
                .get(mri)
                .or_else(|| by_oid.get(&identity::oid(mri)))
                .cloned()
                .unwrap_or_else(|| mri.to_string())
        };
        let Some(conv) = parse_chatsvc_conversation(&thread_val, &name_of, me_mri.as_deref()) else {
            return Ok(false);
        };
        let mut conversations = HashMap::new();
        conversations.insert(conv.id.clone(), conv);
        let snap = Snapshot {
            me_mri,
            people: HashMap::new(),
            conversations,
            messages: Vec::new(),
            stats: BTreeMap::new(),
            records: vec![RawRecord {
                source: "conversation".to_string(),
                key: conv_id.to_string(),
                data: thread_val,
            }],
        };
        let _ = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
        Ok(true)
    }
}
