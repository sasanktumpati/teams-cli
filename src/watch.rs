use crate::identity;
use crate::query::api::{self, ApiError};
use crate::storage::{archive, db};
use crate::timeutil::{iso, short};
use rusqlite::{Connection, params_from_iter, types::Value as SqlVal};
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
pub struct WatchFilter {
    pub chat_id: Option<String>,
    pub mentions_only: bool,
    pub include_events: bool,
}

#[derive(Debug, Clone)]
pub struct WatchCursor {
    pub last_msg_pk: i64,
    pub last_rev_id: i64,
    pub last_deleted_seen_ms: i64,
    pub seq: u64,
    pub me_oid: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WatchEvent {
    pub seq: u64,
    pub event: &'static str,
    pub data: Value,
}

impl WatchCursor {
    pub fn from_conn(conn: &Connection, since_ms: Option<i64>) -> Result<Self, ApiError> {
        let me_oid = archive::me_mri(conn).and_then(|m| identity::valid_oid(&m));
        let (last_msg_pk, last_rev_id, last_deleted_seen_ms) = match since_ms {
            None => {
                let pk: i64 = conn
                    .query_row("SELECT COALESCE(MAX(pk), 0) FROM messages", [], |r| r.get(0))
                    .unwrap_or(0);
                let rev: i64 = conn
                    .query_row("SELECT COALESCE(MAX(id), 0) FROM message_revisions", [], |r| r.get(0))
                    .unwrap_or(0);
                let del: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(last_seen_at), 0) FROM messages WHERE deleted_at IS NOT NULL",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (pk, rev, del)
            }
            Some(ts) => {
                let pk: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(pk), 0) FROM messages WHERE arrived_at < ?",
                        [ts],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let rev: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(id), 0) FROM message_revisions WHERE captured_at < ?",
                        [ts],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                (pk, rev, ts.saturating_sub(1))
            }
        };
        Ok(Self {
            last_msg_pk,
            last_rev_id,
            last_deleted_seen_ms,
            seq: 0,
            me_oid,
        })
    }
}

pub fn resolve_watch_filter(
    conn: &Connection,
    chat: Option<&str>,
    mentions_only: bool,
    include_events: bool,
) -> Result<WatchFilter, ApiError> {
    let chat_id = match chat.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => Some(api::resolve_chat(conn, c)?.0.id),
        None => None,
    };
    Ok(WatchFilter {
        chat_id,
        mentions_only,
        include_events,
    })
}

pub fn poll_events(
    conn: &Connection,
    cursor: &mut WatchCursor,
    filter: &WatchFilter,
) -> Result<Vec<WatchEvent>, ApiError> {
    let prev_pk = cursor.last_msg_pk;
    let mut events = Vec::new();
    let has_mention_table = db::table_exists(conn, "message_mentions");

    {
        let mut where_parts = vec!["m.pk > ?".to_string()];
        let mut args: Vec<SqlVal> = vec![SqlVal::Integer(prev_pk)];
        if !filter.include_events {
            where_parts.push("m.kind = 'message'".to_string());
        }
        if let Some(ref cid) = filter.chat_id {
            where_parts.push("m.conversation_id = ?".to_string());
            args.push(SqlVal::Text(cid.clone()));
        }
        if filter.mentions_only {
            if let Some(ref oid) = cursor.me_oid
                && has_mention_table
            {
                where_parts.push(
                    "EXISTS (SELECT 1 FROM message_mentions mm \
                     WHERE mm.conversation_id = m.conversation_id AND mm.message_id = m.message_id AND mm.oid = ?)"
                        .to_string(),
                );
                args.push(SqlVal::Text(oid.clone()));
            } else {
                where_parts.push("0 = 1".to_string());
            }
        }
        let sql = format!(
            "SELECT m.pk, m.conversation_id, m.message_id, m.thread_id, m.arrived_at, \
                    m.sender_mri, COALESCE(NULLIF(m.sender_name, ''), p.name, m.sender_mri) AS sender, \
                    m.kind, COALESCE(m.text, ''), m.subject, m.importance, \
                    c.name AS chat_name, c.kind AS chat_kind \
             FROM messages m \
             LEFT JOIN people p ON p.mri = m.sender_mri \
             LEFT JOIN conversations c ON c.id = m.conversation_id \
             WHERE {} ORDER BY m.pk ASC LIMIT 200",
            where_parts.join(" AND ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut batch_count = 0usize;
        for r in stmt.query_map(params_from_iter(args), |r| {
            let pk: i64 = r.get(0)?;
            let cid: String = r.get(1)?;
            let mid: String = r.get(2)?;
            let tid: Option<String> = r.get(3)?;
            let arr: Option<i64> = r.get(4)?;
            let smri: Option<String> = r.get(5)?;
            let sender: Option<String> = r.get(6)?;
            let kind: String = r.get(7)?;
            let text: String = r.get(8)?;
            let subject: Option<String> = r.get(9)?;
            let importance: Option<String> = r.get(10)?;
            let chat_name: Option<String> = r.get(11)?;
            let chat_kind: Option<String> = r.get(12)?;
            Ok((
                pk,
                json!({
                    "event": "message.new",
                    "id": mid,
                    "chatId": cid,
                    "chatName": chat_name,
                    "chatKind": chat_kind,
                    "threadId": tid,
                    "time": iso(arr),
                    "timeMs": arr,
                    "sender": sender,
                    "senderId": smri,
                    "kind": kind,
                    "subject": subject.as_deref().filter(|s| !s.is_empty()),
                    "importance": importance.as_deref().filter(|s| !s.is_empty()),
                    "text": text,
                }),
            ))
        })? {
            let (pk, payload) = r?;
            batch_count += 1;
            if pk > cursor.last_msg_pk {
                cursor.last_msg_pk = pk;
            }
            cursor.seq += 1;
            events.push(WatchEvent {
                seq: cursor.seq,
                event: "message.new",
                data: payload,
            });
        }
        if batch_count < 200 {
            let max_seen_pk: i64 = conn
                .query_row("SELECT COALESCE(MAX(pk), 0) FROM messages", [], |r| r.get(0))
                .unwrap_or(cursor.last_msg_pk);
            if max_seen_pk > cursor.last_msg_pk {
                cursor.last_msg_pk = max_seen_pk;
            }
        }
    }

    {
        let mut where_parts = vec![
            "r.id > ?".to_string(),
            "m.pk <= ?".to_string(),
            "m.edited_at IS NOT NULL".to_string(),
        ];
        let mut args: Vec<SqlVal> = vec![SqlVal::Integer(cursor.last_rev_id), SqlVal::Integer(prev_pk)];
        if !filter.include_events {
            where_parts.push("m.kind = 'message'".to_string());
        }
        if let Some(ref cid) = filter.chat_id {
            where_parts.push("m.conversation_id = ?".to_string());
            args.push(SqlVal::Text(cid.clone()));
        }
        if filter.mentions_only {
            if let Some(ref oid) = cursor.me_oid
                && has_mention_table
            {
                where_parts.push(
                    "EXISTS (SELECT 1 FROM message_mentions mm \
                     WHERE mm.conversation_id = m.conversation_id AND mm.message_id = m.message_id AND mm.oid = ?)"
                        .to_string(),
                );
                args.push(SqlVal::Text(oid.clone()));
            } else {
                where_parts.push("0 = 1".to_string());
            }
        }
        let sql = format!(
            "SELECT r.id, m.conversation_id, m.message_id, m.thread_id, m.edited_at, \
                    m.sender_mri, COALESCE(NULLIF(m.sender_name, ''), p.name, m.sender_mri) AS sender, \
                    COALESCE(m.text, ''), c.name AS chat_name, c.kind AS chat_kind \
             FROM message_revisions r \
             JOIN messages m ON m.conversation_id = r.conversation_id AND m.message_id = r.message_id \
             LEFT JOIN people p ON p.mri = m.sender_mri \
             LEFT JOIN conversations c ON c.id = m.conversation_id \
             WHERE {} ORDER BY r.id ASC LIMIT 200",
            where_parts.join(" AND ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut batch_count = 0usize;
        for r in stmt.query_map(params_from_iter(args), |r| {
            let rid: i64 = r.get(0)?;
            let cid: String = r.get(1)?;
            let mid: String = r.get(2)?;
            let tid: Option<String> = r.get(3)?;
            let ed: Option<i64> = r.get(4)?;
            let smri: Option<String> = r.get(5)?;
            let sender: Option<String> = r.get(6)?;
            let text: String = r.get(7)?;
            let chat_name: Option<String> = r.get(8)?;
            let chat_kind: Option<String> = r.get(9)?;
            Ok((
                rid,
                json!({
                    "event": "message.edit",
                    "id": mid,
                    "chatId": cid,
                    "chatName": chat_name,
                    "chatKind": chat_kind,
                    "threadId": tid,
                    "time": iso(ed),
                    "timeMs": ed,
                    "sender": sender,
                    "senderId": smri,
                    "text": text,
                }),
            ))
        })? {
            let (rid, payload) = r?;
            batch_count += 1;
            if rid > cursor.last_rev_id {
                cursor.last_rev_id = rid;
            }
            cursor.seq += 1;
            events.push(WatchEvent {
                seq: cursor.seq,
                event: "message.edit",
                data: payload,
            });
        }
        if batch_count < 200 {
            let max_rev: i64 = conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM message_revisions", [], |r| r.get(0))
                .unwrap_or(cursor.last_rev_id);
            if max_rev > cursor.last_rev_id {
                cursor.last_rev_id = max_rev;
            }
        }
    }

    {
        let mut where_parts = vec![
            "m.deleted_at IS NOT NULL".to_string(),
            "m.last_seen_at > ?".to_string(),
            "m.pk <= ?".to_string(),
        ];
        let mut args: Vec<SqlVal> = vec![SqlVal::Integer(cursor.last_deleted_seen_ms), SqlVal::Integer(prev_pk)];
        if !filter.include_events {
            where_parts.push("m.kind = 'message'".to_string());
        }
        if let Some(ref cid) = filter.chat_id {
            where_parts.push("m.conversation_id = ?".to_string());
            args.push(SqlVal::Text(cid.clone()));
        }
        if filter.mentions_only {
            if let Some(ref oid) = cursor.me_oid
                && has_mention_table
            {
                where_parts.push(
                    "EXISTS (SELECT 1 FROM message_mentions mm \
                     WHERE mm.conversation_id = m.conversation_id AND mm.message_id = m.message_id AND mm.oid = ?)"
                        .to_string(),
                );
                args.push(SqlVal::Text(oid.clone()));
            } else {
                where_parts.push("0 = 1".to_string());
            }
        }
        let sql = format!(
            "SELECT m.last_seen_at, m.conversation_id, m.message_id, m.thread_id, m.deleted_at, \
                    m.sender_mri, COALESCE(NULLIF(m.sender_name, ''), p.name, m.sender_mri) AS sender, \
                    COALESCE(m.text, ''), c.name AS chat_name, c.kind AS chat_kind \
             FROM messages m \
             LEFT JOIN people p ON p.mri = m.sender_mri \
             LEFT JOIN conversations c ON c.id = m.conversation_id \
             WHERE {} ORDER BY m.last_seen_at ASC LIMIT 200",
            where_parts.join(" AND ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut batch_count = 0usize;
        for r in stmt.query_map(params_from_iter(args), |r| {
            let lsa: i64 = r.get(0)?;
            let cid: String = r.get(1)?;
            let mid: String = r.get(2)?;
            let tid: Option<String> = r.get(3)?;
            let del: Option<i64> = r.get(4)?;
            let smri: Option<String> = r.get(5)?;
            let sender: Option<String> = r.get(6)?;
            let text: String = r.get(7)?;
            let chat_name: Option<String> = r.get(8)?;
            let chat_kind: Option<String> = r.get(9)?;
            Ok((
                lsa,
                json!({
                    "event": "message.delete",
                    "id": mid,
                    "chatId": cid,
                    "chatName": chat_name,
                    "chatKind": chat_kind,
                    "threadId": tid,
                    "time": iso(del),
                    "timeMs": del,
                    "sender": sender,
                    "senderId": smri,
                    "text": text,
                }),
            ))
        })? {
            let (lsa, payload) = r?;
            batch_count += 1;
            if lsa > cursor.last_deleted_seen_ms {
                cursor.last_deleted_seen_ms = lsa;
            }
            cursor.seq += 1;
            events.push(WatchEvent {
                seq: cursor.seq,
                event: "message.delete",
                data: payload,
            });
        }
        if batch_count < 200 {
            let max_del: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(last_seen_at), 0) FROM messages WHERE deleted_at IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(cursor.last_deleted_seen_ms);
            if max_del > cursor.last_deleted_seen_ms {
                cursor.last_deleted_seen_ms = max_del;
            }
        }
    }

    Ok(events)
}

pub fn format_event_text(ev: &WatchEvent) -> String {
    let d = &ev.data;
    let when = short(d["timeMs"].as_i64());
    let sender = d["sender"].as_str().filter(|s| !s.is_empty()).unwrap_or("?");
    let chat = d["chatName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| d["chatId"].as_str())
        .unwrap_or("?");
    let mid = d["id"].as_str().unwrap_or("");
    let tag = match ev.event {
        "message.edit" => " (edited)",
        "message.delete" => " (deleted)",
        _ => "",
    };
    let text = d["text"].as_str().unwrap_or("").trim();
    if text.is_empty() {
        format!("[{when}] {sender}  @ {chat}  [id:{mid}]{tag}")
    } else {
        format!(
            "[{when}] {sender}  @ {chat}  [id:{mid}]{tag}\n{}",
            crate::formatters::indent(text, "    ")
        )
    }
}
