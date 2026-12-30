use crate::identity;
use crate::ingest::extract::{
    Conversation, Message, Person, RawRecord, Snapshot, derive_name, extract_attachments, extract_reactions,
    profile_is_departed, render_text,
};
use crate::ingest::sync;
use crate::live::clients::{chatsvc, mt};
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
const MAX_AUTO_HYDRATE_PEOPLE: usize = 100;
const MAX_MISSING_HYDRATE_PEOPLE: usize = 500;

#[derive(Debug, Clone)]
pub struct BackfillRequest {
    pub chat: Option<String>,
    pub all: bool,
    pub since: Option<String>,
    pub max_pages: usize,
    pub page_size: usize,
    pub conversations_only: bool,
    pub skip_thread_metadata: bool,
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

fn load_team_names(conn: &Connection) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT team_id, name FROM conversations WHERE kind = 'channel' AND team_id IS NOT NULL AND name LIKE '% > %'",
    ) && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    {
        for (tid, name) in rows.flatten() {
            if let Some((team_prefix, _)) = name.split_once(" > ") {
                let cleaned = team_prefix.trim();
                if !cleaned.is_empty() && !cleaned.eq_ignore_ascii_case("general") {
                    out.entry(tid).or_insert_with(|| cleaned.to_string());
                }
            }
        }
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT id, COALESCE(NULLIF(topic, ''), name) FROM conversations WHERE kind = 'team'")
        && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
    {
        for (id, name) in rows.flatten() {
            if let Some(n) = name.filter(|s| !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("general")) {
                out.entry(id).or_insert(n);
            }
        }
    }
    out
}

fn load_complete_people_mris(conn: &Connection) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT mri FROM people WHERE name IS NOT NULL AND trim(name) != '' AND email IS NOT NULL AND trim(email) != ''",
    ) && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for mri in rows.flatten() {
            out.insert(mri);
        }
    }
    out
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

fn extract_member_mris(v: &Value) -> Vec<String> {
    v.get("members")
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
        .unwrap_or_default()
}

pub(crate) fn parse_mt_profile(v: &Value) -> Option<(Person, RawRecord)> {
    let po = v.as_object()?;
    let mri = {
        let m = str_any(po, &["mri"]);
        if !m.is_empty() {
            m
        } else {
            let oid = str_any(po, &["objectId"]);
            if oid.is_empty() {
                String::new()
            } else {
                format!("8:orgid:{oid}")
            }
        }
    };
    if mri.is_empty() {
        return None;
    }
    let email_raw = str_any(po, &["email", "mail", "userPrincipalName"]);
    let email = if email_raw.starts_with("8:") || email_raw.starts_with("28:") {
        String::new()
    } else {
        email_raw
    };
    let display_name = str_any(po, &["displayName", "name"]);
    let departed = profile_is_departed(po, &display_name);
    let kind_raw = str_any(po, &["type"]).to_ascii_lowercase();
    let person = Person {
        mri: mri.clone(),
        name: display_name,
        email,
        job_title: str_any(po, &["jobTitle"]),
        department: str_any(po, &["department"]),
        kind: if kind_raw.is_empty() {
            "person".to_string()
        } else {
            kind_raw
        },
        departed,
        raw: v.clone(),
    };
    let rec = RawRecord {
        source: "person".to_string(),
        key: mri,
        data: v.clone(),
    };
    Some((person, rec))
}

fn parse_chatsvc_conversation(
    v: &Value,
    default_id: Option<&str>,
    extra_members: &[String],
    team_names: &HashMap<String, String>,
    name_of: &dyn Fn(&str) -> String,
    me_mri: Option<&str>,
) -> Option<Conversation> {
    let co = v.as_object()?;
    let id = {
        let raw = str_any(co, &["id"]);
        if !raw.is_empty() {
            raw
        } else {
            default_id.unwrap_or("").trim().to_string()
        }
    };
    if id.is_empty() {
        return None;
    }
    let tp = co
        .get("threadProperties")
        .and_then(Value::as_object)
        .or_else(|| co.get("properties").and_then(Value::as_object));
    let props = co.get("properties").and_then(Value::as_object);
    let conv_type = str_any(co, &["type"]);
    let thread_type = tp
        .map(|t| str_any(t, &["threadType", "productThreadType"]))
        .unwrap_or_default();
    let kind = kind_from_chatsvc(&id, &conv_type, &thread_type);
    let topic = tp
        .map(|t| {
            let s = str_any(t, &["topic", "topicThreadTopic"]);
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
    let mut members: Vec<String> = extract_member_mris(v);
    if !extra_members.is_empty() {
        let mut seen: HashSet<String> = members.iter().cloned().collect();
        for m in extra_members {
            if seen.insert(m.clone()) {
                members.push(m.clone());
            }
        }
    }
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
    let (name, fallback) = if kind == "channel" {
        let team_name = team_id
            .as_deref()
            .and_then(|tid| team_names.get(tid))
            .map(String::as_str)
            .unwrap_or("");
        let channel = if !topic.is_empty() && !identity::is_placeholder_name(&topic) {
            topic.clone()
        } else if team_id.as_deref() == Some(id.as_str()) {
            "General".to_string()
        } else {
            String::new()
        };
        if !team_name.is_empty() && !channel.is_empty() {
            (format!("{team_name} > {channel}"), false)
        } else if !channel.is_empty() {
            (channel, false)
        } else {
            derive_name(&id, &members, name_of, me_mri)
        }
    } else if !topic.is_empty() && !identity::is_placeholder_name(&topic) {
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

fn collect_missing_people_mris(conn: &Connection) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut push = |mri: String| {
        if mri.starts_with("8:") && seen.insert(mri.clone()) {
            out.push(mri);
        }
    };
    if let Ok(mut stmt) = conn.prepare("SELECT mri, name, email FROM people WHERE kind != 'bot' AND mri LIKE '8:%'")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
    {
        for (mri, name, email) in rows.flatten() {
            let missing_email = email.as_deref().map(str::trim).is_none_or(str::is_empty);
            let missing_name = name.as_deref().is_none_or(identity::is_placeholder_name);
            if missing_email || missing_name {
                push(mri);
            }
        }
    }
    if db::table_exists(conn, "conversation_members")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT cm.mri FROM conversation_members cm
             LEFT JOIN people p ON p.mri = cm.mri
             WHERE cm.mri LIKE '8:%' AND p.mri IS NULL",
        )
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for mri in rows.flatten() {
            push(mri);
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT m.sender_mri FROM messages m
         LEFT JOIN people p ON p.mri = m.sender_mri
         WHERE m.sender_mri LIKE '8:%' AND p.mri IS NULL",
    ) && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for mri in rows.flatten() {
            push(mri);
        }
    }
    out.truncate(MAX_MISSING_HYDRATE_PEOPLE);
    out
}

fn conversation_has_resolved_name(conn: &Connection, cid: &str) -> bool {
    conn.query_row("SELECT name FROM conversations WHERE id = ?", [cid], |r| {
        r.get::<_, Option<String>>(0)
    })
    .ok()
    .flatten()
    .is_some_and(|name| {
        let trimmed = name.trim();
        !trimmed.is_empty() && trimmed != cid && !identity::is_placeholder_name(trimmed)
    })
}

fn conversation_newest_arrived_at(conn: &Connection, cid: &str) -> Option<i64> {
    conn.query_row(
        "SELECT MAX(arrived_at) FROM messages WHERE conversation_id = ?",
        [cid],
        |r| r.get(0),
    )
    .ok()
    .flatten()
}

struct ArchiveReadContext {
    by_mri: HashMap<String, String>,
    by_oid: HashMap<String, String>,
    team_names: HashMap<String, String>,
    complete_people: HashSet<String>,
    me_mri: Option<String>,
    conv_has_resolved_name: bool,
    archived_newest_ms: Option<i64>,
}

fn load_archive_read_context(
    conn: &Connection,
    target_conv_id: Option<&str>,
    skip_thread_metadata: bool,
    load_newest_arrived: bool,
) -> ArchiveReadContext {
    let conv_has_resolved_name = target_conv_id.is_some_and(|cid| {
        skip_thread_metadata && (cid.starts_with("48:") || conversation_has_resolved_name(conn, cid))
    });
    let archived_newest_ms = if load_newest_arrived {
        target_conv_id.and_then(|cid| conversation_newest_arrived_at(conn, cid))
    } else {
        None
    };
    let (by_mri, by_oid) = load_name_maps(conn);
    let team_names = if conv_has_resolved_name {
        HashMap::new()
    } else {
        load_team_names(conn)
    };
    let complete_people = load_complete_people_mris(conn);
    let me_mri = archive::me_mri(conn);
    ArchiveReadContext {
        by_mri,
        by_oid,
        team_names,
        complete_people,
        me_mri,
        conv_has_resolved_name,
        archived_newest_ms,
    }
}

impl LiveService {
    fn hydrate_mris_best_effort(
        &self,
        region: &str,
        mris: &[String],
        people: &mut HashMap<String, Person>,
        records: &mut Vec<RawRecord>,
    ) -> usize {
        let filtered: Vec<String> = mris
            .iter()
            .filter(|m| m.starts_with("8:"))
            .take(MAX_AUTO_HYDRATE_PEOPLE)
            .cloned()
            .collect();
        if filtered.is_empty() {
            return 0;
        }
        let Ok(bearer) = self.session.bearer_token() else {
            return 0;
        };
        let Ok(items) = self.track_upstream(mt::fetch_short_profiles(
            &self.transport,
            region,
            &bearer,
            &filtered,
            false,
        )) else {
            return 0;
        };
        let mut count = 0usize;
        for item in &items {
            if let Some((person, rec)) = parse_mt_profile(item) {
                people.insert(person.mri.clone(), person);
                records.push(rec);
                count += 1;
            }
        }
        count
    }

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
        let load_newest_arrived = req.skip_thread_metadata && since_ms.is_none();
        let (target_conv_id, read_ctx_opt) = archive_src.with_conn(|conn| {
            let cid = match req.chat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(c) => Some(resolve::resolve_chat_scoped(conn, c, Strictness::Strict, scope)?.0.id),
                None => None,
            };
            let ctx = conn
                .map(|c| load_archive_read_context(c, cid.as_deref(), req.skip_thread_metadata, load_newest_arrived));
            Ok((cid, ctx))
        })?;

        let tok = self.session.skypetoken()?;
        let page_size = req.page_size.clamp(1, 200);
        let max_pages = req.max_pages.clamp(1, 500);

        let read_ctx = match read_ctx_opt {
            Some(ctx) => ctx,
            None => match archive::connect_readonly(None) {
                Ok(ro) => load_archive_read_context(
                    &ro,
                    target_conv_id.as_deref(),
                    req.skip_thread_metadata,
                    load_newest_arrived,
                ),
                Err(_) => ArchiveReadContext {
                    by_mri: HashMap::new(),
                    by_oid: HashMap::new(),
                    team_names: HashMap::new(),
                    complete_people: HashSet::new(),
                    me_mri: None,
                    conv_has_resolved_name: target_conv_id
                        .as_deref()
                        .is_some_and(|cid| req.skip_thread_metadata && cid.starts_with("48:")),
                    archived_newest_ms: None,
                },
            },
        };
        let ArchiveReadContext {
            by_mri,
            by_oid,
            team_names,
            complete_people,
            me_mri: archived_me_mri,
            conv_has_resolved_name,
            archived_newest_ms,
        } = read_ctx;
        let me_mri = archived_me_mri.or_else(|| {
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
        let mut candidate_mris: Vec<String> = Vec::new();
        let mut candidate_seen: HashSet<String> = HashSet::new();

        let mut skipped_thread_metadata = false;
        if let Some(ref cid) = target_conv_id {
            if conv_has_resolved_name {
                skipped_thread_metadata = true;
            } else {
                let extra_members = match self.track_upstream(chatsvc::get_thread_members(&self.transport, &tok, cid)) {
                    Ok(mv) => {
                        extract_member_people(&mv, &mut people);
                        extract_member_mris(&mv)
                    }
                    Err(_) => Vec::new(),
                };
                if let Ok(thread_val) = self.track_upstream(chatsvc::get_thread(&self.transport, &tok, cid)) {
                    extract_member_people(&thread_val, &mut people);
                    if let Some(conv) = parse_chatsvc_conversation(
                        &thread_val,
                        Some(cid),
                        &extra_members,
                        &team_names,
                        &name_of,
                        me_mri.as_deref(),
                    ) {
                        for m in &conv.members {
                            if !complete_people.contains(m) && candidate_seen.insert(m.clone()) {
                                candidate_mris.push(m.clone());
                            }
                        }
                        records.push(RawRecord {
                            source: "conversation".to_string(),
                            key: conv.id.clone(),
                            data: thread_val,
                        });
                        conversations.insert(conv.id.clone(), conv);
                        conversations_fetched += 1;
                    }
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
                    if let Some(conv) =
                        parse_chatsvc_conversation(item, None, &[], &team_names, &name_of, me_mri.as_deref())
                    {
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
                let mut stopped_at_boundary = false;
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
                    let mut reached_archive = false;
                    for raw_msg in &batch {
                        if let Some((msg, rec)) = parse_chatsvc_message(raw_msg, cid, &name_of) {
                            if !msg.sender_mri.is_empty()
                                && !complete_people.contains(&msg.sender_mri)
                                && candidate_seen.insert(msg.sender_mri.clone())
                            {
                                candidate_mris.push(msg.sender_mri.clone());
                            }
                            if let Some(t) = msg.arrived_at {
                                conv_oldest = Some(conv_oldest.map_or(t, |cur| cur.min(t)));
                                conv_newest = Some(conv_newest.map_or(t, |cur| cur.max(t)));
                                if let Some(lo) = since_ms
                                    && t < lo
                                {
                                    reached_since = true;
                                }
                                if load_newest_arrived
                                    && let Some(hi) = archived_newest_ms
                                    && t <= hi
                                {
                                    reached_archive = true;
                                }
                            }
                            if !conversations.contains_key(&msg.conversation_id) {
                                let (cname, fb) = derive_name(&msg.conversation_id, &[], &name_of, me_mri.as_deref());
                                conversations.insert(
                                    msg.conversation_id.clone(),
                                    Conversation {
                                        id: msg.conversation_id.clone(),
                                        kind: kind_from_chatsvc(&msg.conversation_id, "", ""),
                                        name: cname,
                                        name_is_fallback: fb || skipped_thread_metadata,
                                        topic: String::new(),
                                        team_id: None,
                                        members: Vec::new(),
                                        last_message_at: msg.arrived_at,
                                        raw: Value::Object(Map::new()),
                                    },
                                );
                            } else if let Some(conv) = conversations.get_mut(&msg.conversation_id)
                                && msg.arrived_at > conv.last_message_at
                            {
                                conv.last_message_at = msg.arrived_at;
                            }
                            messages.push(msg);
                            records.push(rec);
                        }
                    }
                    if reached_since || reached_archive || batch.is_empty() {
                        if batch.is_empty() {
                            conv_complete = true;
                        } else {
                            stopped_at_boundary = true;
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
                if !conv_complete && !stopped_at_boundary && pages_for_conv >= max_pages {
                    truncated = true;
                }
                state_updates.push((cid.clone(), conv_oldest, conv_newest, conv_complete));
            }
        }

        let people_hydrated = self.hydrate_mris_best_effort(&tok.region, &candidate_mris, &mut people, &mut records);
        let messages_fetched = messages.len();
        let snap = Snapshot {
            me_mri,
            people,
            conversations,
            messages,
            stats: BTreeMap::new(),
            records,
        };
        let _lock = sync::acquire_sync_lock(60.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let now = timeutil::now_ms();
        let merged = archive::apply_snapshot(&conn, &snap, Some(now)).map_err(|e| LiveError::internal(e.0))?;
        for (cid, oldest, newest, complete) in state_updates {
            update_backfill_state(&conn, &cid, oldest, newest, complete, now);
        }
        let _ = db::wal_checkpoint(&conn, "PASSIVE");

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
        out.insert("peopleHydrated".into(), json!(people_hydrated));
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
        let (by_mri, by_oid, complete_people) = match archive::connect_readonly(None) {
            Ok(ro) => {
                let (m, o) = load_name_maps(&ro);
                let cp = load_complete_people_mris(&ro);
                (m, o, cp)
            }
            Err(_) => (HashMap::new(), HashMap::new(), HashSet::new()),
        };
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
        let mut people = HashMap::new();
        let mut records = vec![rec];
        if !msg.sender_mri.is_empty() && !complete_people.contains(&msg.sender_mri) {
            let _ = self.hydrate_mris_best_effort(
                &tok.region,
                std::slice::from_ref(&msg.sender_mri),
                &mut people,
                &mut records,
            );
        }
        let snap = Snapshot {
            me_mri: None,
            people,
            conversations: HashMap::new(),
            messages: vec![msg],
            stats: BTreeMap::new(),
            records,
        };
        let _lock = sync::acquire_sync_lock(30.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let _ = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
        let _ = db::wal_checkpoint(&conn, "PASSIVE");
        Ok(true)
    }

    pub fn hydrate_thread_metadata(&self, principal: &Principal, conv_id: &str) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        let tok = self.session.skypetoken()?;
        let thread_val = self.track_upstream(chatsvc::get_thread(&self.transport, &tok, conv_id))?;
        let members_val = self
            .track_upstream(chatsvc::get_thread_members(&self.transport, &tok, conv_id))
            .ok();
        let (by_mri, by_oid, team_names, complete_people, me_mri) = match archive::connect_readonly(None) {
            Ok(ro) => {
                let (m, o) = load_name_maps(&ro);
                (
                    m,
                    o,
                    load_team_names(&ro),
                    load_complete_people_mris(&ro),
                    archive::me_mri(&ro),
                )
            }
            Err(_) => (HashMap::new(), HashMap::new(), HashMap::new(), HashSet::new(), None),
        };
        let name_of = |mri: &str| -> String {
            by_mri
                .get(mri)
                .or_else(|| by_oid.get(&identity::oid(mri)))
                .cloned()
                .unwrap_or_else(|| mri.to_string())
        };
        let mut people = HashMap::new();
        extract_member_people(&thread_val, &mut people);
        let extra_members = match members_val {
            Some(ref mv) => {
                extract_member_people(mv, &mut people);
                extract_member_mris(mv)
            }
            None => Vec::new(),
        };
        let Some(conv) = parse_chatsvc_conversation(
            &thread_val,
            Some(conv_id),
            &extra_members,
            &team_names,
            &name_of,
            me_mri.as_deref(),
        ) else {
            return Ok(json!({
                "ok": false,
                "chatId": conv_id,
                "membersFetched": 0,
                "peopleHydrated": 0,
            }));
        };
        let missing_mris: Vec<String> = conv
            .members
            .iter()
            .filter(|m| !complete_people.contains(*m))
            .cloned()
            .collect();
        let members_fetched = conv.members.len();
        let mut records = vec![RawRecord {
            source: "conversation".to_string(),
            key: conv_id.to_string(),
            data: thread_val,
        }];
        let people_hydrated = self.hydrate_mris_best_effort(&tok.region, &missing_mris, &mut people, &mut records);
        let mut conversations = HashMap::new();
        conversations.insert(conv.id.clone(), conv);
        let snap = Snapshot {
            me_mri,
            people,
            conversations,
            messages: Vec::new(),
            stats: BTreeMap::new(),
            records,
        };
        let _lock = sync::acquire_sync_lock(30.0)
            .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
        let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
        let _ = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
        let _ = db::wal_checkpoint(&conn, "PASSIVE");
        Ok(json!({
            "ok": true,
            "chatId": conv_id,
            "membersFetched": members_fetched,
            "peopleHydrated": people_hydrated,
        }))
    }

    pub fn hydrate_people(
        &self,
        principal: &Principal,
        queries: &[String],
        missing_only: bool,
    ) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        let tok = self.session.skypetoken()?;
        let bearer = self.session.bearer_token()?;

        let mut email_queries: Vec<String> = Vec::new();
        let mut mri_queries: Vec<String> = Vec::new();
        let mut seen_emails: HashSet<String> = HashSet::new();
        let mut seen_mris: HashSet<String> = HashSet::new();

        {
            let ro_conn = archive::connect_readonly(None).ok();
            for raw in queries {
                let q = raw.trim();
                if q.is_empty() {
                    continue;
                }
                if q.contains('@') && !q.starts_with("19:") && !q.starts_with("8:") {
                    let lc = q.to_ascii_lowercase();
                    if seen_emails.insert(lc.clone()) {
                        email_queries.push(lc);
                    }
                } else if q.starts_with("8:") || q.starts_with("28:") {
                    if seen_mris.insert(q.to_string()) {
                        mri_queries.push(q.to_string());
                    }
                } else if identity::is_uuid(q) {
                    let mri = format!("8:orgid:{}", q.to_ascii_lowercase());
                    if seen_mris.insert(mri.clone()) {
                        mri_queries.push(mri);
                    }
                } else if let Ok((p, _)) =
                    resolve::resolve_person_scoped(ro_conn.as_ref(), q, Strictness::Loose, resolve_scope(principal))
                    && p.mri.starts_with("8:")
                    && seen_mris.insert(p.mri.clone())
                {
                    mri_queries.push(p.mri);
                }
            }

            if (missing_only || (email_queries.is_empty() && mri_queries.is_empty() && queries.is_empty()))
                && let Some(ref ro) = ro_conn
            {
                for mri in collect_missing_people_mris(ro) {
                    if seen_mris.insert(mri.clone()) {
                        mri_queries.push(mri);
                    }
                }
            }
        }

        let requested = email_queries.len() + mri_queries.len();
        let mut raw_profiles: Vec<Value> = Vec::new();
        if !email_queries.is_empty() {
            raw_profiles.extend(self.track_upstream(mt::fetch_short_profiles(
                &self.transport,
                &tok.region,
                &bearer,
                &email_queries,
                true,
            ))?);
        }
        if !mri_queries.is_empty() {
            raw_profiles.extend(self.track_upstream(mt::fetch_short_profiles(
                &self.transport,
                &tok.region,
                &bearer,
                &mri_queries,
                false,
            ))?);
        }

        let mut people: HashMap<String, Person> = HashMap::new();
        let mut records: Vec<RawRecord> = Vec::new();
        let mut hydrated_list: Vec<Value> = Vec::new();
        for item in &raw_profiles {
            if let Some((person, rec)) = parse_mt_profile(item) {
                hydrated_list.push(json!({
                    "id": person.mri,
                    "name": person.name,
                    "email": (!person.email.is_empty()).then_some(person.email.clone()),
                    "jobTitle": (!person.job_title.is_empty()).then_some(person.job_title.clone()),
                    "department": (!person.department.is_empty()).then_some(person.department.clone()),
                    "departed": person.departed,
                }));
                people.insert(person.mri.clone(), person);
                records.push(rec);
            }
        }
        let hydrated = people.len();
        if !people.is_empty() {
            let snap = Snapshot {
                me_mri: None,
                people,
                conversations: HashMap::new(),
                messages: Vec::new(),
                stats: BTreeMap::new(),
                records,
            };
            let _lock = sync::acquire_sync_lock(60.0)
                .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
            let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
            let _ = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
            let _ = db::wal_checkpoint(&conn, "PASSIVE");
        }
        Ok(json!({
            "ok": true,
            "requested": requested,
            "hydrated": hydrated,
            "people": hydrated_list,
        }))
    }

    pub fn hydrate_calendar(
        &self,
        principal: &Principal,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::Backfill, None)?;
        let tok = self.session.skypetoken()?;
        let bearer = self.session.bearer_token()?;
        let now = timeutil::now_ms();
        let start_ms = match since
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        {
            Some(s) => timeutil::parse_when(Some(s), false)
                .map_err(LiveError::bad)?
                .unwrap_or(now - 30 * identity::DAY_MS),
            None => now - 30 * identity::DAY_MS,
        };
        let end_ms = match until
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        {
            Some(s) => timeutil::parse_when(Some(s), true)
                .map_err(LiveError::bad)?
                .unwrap_or(now + 14 * identity::DAY_MS),
            None => now + 14 * identity::DAY_MS,
        };
        let (start_ms, end_ms) = if end_ms < start_ms {
            (end_ms, start_ms)
        } else {
            (start_ms, end_ms)
        };
        let start_iso = timeutil::iso_utc(start_ms).ok_or_else(|| LiveError::bad("Invalid start time."))?;
        let end_iso = timeutil::iso_utc(end_ms).ok_or_else(|| LiveError::bad("Invalid end time."))?;

        let events = self.track_upstream(mt::list_calendar_events(
            &self.transport,
            &tok.region,
            &bearer,
            &start_iso,
            &end_iso,
        ))?;

        let mut records = Vec::with_capacity(events.len());
        for (idx, ev) in events.iter().enumerate() {
            let key = ev
                .as_object()
                .map(|o| str_any(o, &["objectId", "id", "iCalUid"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("cal-{start_ms}-{idx}"));
            records.push(RawRecord {
                source: "calendar/calendar".to_string(),
                key,
                data: ev.clone(),
            });
        }
        let events_fetched = records.len();
        let record_versions_new = if records.is_empty() {
            0
        } else {
            let snap = Snapshot {
                me_mri: None,
                people: HashMap::new(),
                conversations: HashMap::new(),
                messages: Vec::new(),
                stats: BTreeMap::new(),
                records,
            };
            let _lock = sync::acquire_sync_lock(60.0)
                .map_err(|e| LiveError::new(crate::live::error::LiveErrorKind::Conflict, "sync_busy", e.0))?;
            let conn = archive::connect(None).map_err(|e| LiveError::internal(e.0))?;
            let merged = archive::apply_snapshot(&conn, &snap, None).map_err(|e| LiveError::internal(e.0))?;
            let _ = db::wal_checkpoint(&conn, "PASSIVE");
            merged.get("record_versions_new").copied().unwrap_or(0)
        };
        Ok(json!({
            "ok": true,
            "eventsFetched": events_fetched,
            "recordVersionsNew": record_versions_new,
            "start": start_iso,
            "end": end_iso,
        }))
    }
}
