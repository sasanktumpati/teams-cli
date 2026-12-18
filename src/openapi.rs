use crate::{VERSION, paths};
use serde_json::{Map, Value, json};

fn q_str(name: &str, description: &str, required: bool) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": required,
        "description": description,
        "schema": { "type": "string" }
    })
}

fn q_int(name: &str, description: &str, default: i64) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": { "type": "integer", "minimum": 0, "default": default }
    })
}

fn q_bool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": { "type": "boolean" }
    })
}

fn q_enum(name: &str, description: &str, values: &[&str]) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "description": description,
        "schema": { "type": "string", "enum": values }
    })
}

fn ref_schema(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn get_op(operation_id: &str, tag: &str, summary: &str, params: Vec<Value>, response_schema: Value) -> Value {
    json!({
        "operationId": operation_id,
        "tags": [tag],
        "summary": summary,
        "parameters": params,
        "responses": {
            "200": {
                "description": "Success",
                "content": {
                    "application/json": { "schema": response_schema }
                }
            },
            "400": {
                "description": "Bad request",
                "content": {
                    "application/json": { "schema": ref_schema("ErrorResponse") }
                }
            },
            "401": {
                "description": "Unauthorized",
                "content": {
                    "application/json": { "schema": ref_schema("ErrorResponse") }
                }
            }
        }
    })
}

fn idempotency_header() -> Value {
    json!({
        "name": "Idempotency-Key",
        "in": "header",
        "required": false,
        "description": "Optional client-generated idempotency key to prevent duplicate writes on retry",
        "schema": { "type": "string" }
    })
}

fn post_op_with_params(
    operation_id: &str,
    tag: &str,
    summary: &str,
    body_schema: Option<Value>,
    response_schema: Value,
    params: Vec<Value>,
) -> Value {
    let mut op = post_op(operation_id, tag, summary, body_schema, response_schema);
    if !params.is_empty() {
        op["parameters"] = Value::Array(params);
    }
    op
}

fn post_op(operation_id: &str, tag: &str, summary: &str, body_schema: Option<Value>, response_schema: Value) -> Value {
    let mut op = Map::new();
    op.insert("operationId".into(), json!(operation_id));
    op.insert("tags".into(), json!([tag]));
    op.insert("summary".into(), json!(summary));
    if let Some(schema) = body_schema {
        op.insert(
            "requestBody".into(),
            json!({
                "required": true,
                "content": {
                    "application/json": { "schema": schema }
                }
            }),
        );
    }
    op.insert(
        "responses".into(),
        json!({
            "200": {
                "description": "Success",
                "content": {
                    "application/json": { "schema": response_schema }
                }
            },
            "400": {
                "description": "Bad request",
                "content": {
                    "application/json": { "schema": ref_schema("ErrorResponse") }
                }
            },
            "401": {
                "description": "Unauthorized",
                "content": {
                    "application/json": { "schema": ref_schema("ErrorResponse") }
                }
            },
            "403": {
                "description": "Forbidden (missing scope, chat allowlist, or writes disabled)",
                "content": {
                    "application/json": { "schema": ref_schema("ErrorResponse") }
                }
            }
        }),
    );
    Value::Object(op)
}

fn components_schemas() -> Value {
    let mut s = Map::new();
    let mut add = |name: &str, schema: Value| {
        s.insert(name.to_string(), schema);
    };

    add(
        "ErrorResponse",
        json!({
            "type": "object",
            "required": ["error"],
            "properties": {
                "error": {
                    "type": "object",
                    "required": ["code", "message"],
                    "properties": {
                        "code": { "type": "string" },
                        "message": { "type": "string" },
                        "details": {}
                    }
                }
            }
        }),
    );
    add(
        "HealthResponse",
        json!({
            "type": "object",
            "required": ["ok", "version"],
            "properties": {
                "ok": { "type": "boolean" },
                "version": { "type": "string" }
            }
        }),
    );
    add(
        "Chat",
        json!({
            "type": "object",
            "required": ["id", "kind", "messageCount"],
            "properties": {
                "id": { "type": "string" },
                "name": { "type": ["string", "null"] },
                "kind": { "type": "string", "enum": ["chat", "channel", "meeting", "team", "community", "system"] },
                "topic": { "type": ["string", "null"] },
                "teamId": { "type": ["string", "null"] },
                "messageCount": { "type": "integer" },
                "lastActivity": { "type": ["string", "null"] },
                "lastActivityMs": { "type": ["integer", "null"] }
            }
        }),
    );
    add(
        "ChatMatch",
        json!({
            "type": "object",
            "required": ["id", "kind"],
            "properties": {
                "id": { "type": "string" },
                "name": { "type": ["string", "null"] },
                "kind": { "type": "string" }
            }
        }),
    );
    add(
        "Reaction",
        json!({
            "type": "object",
            "properties": {
                "emoji": { "type": "string" },
                "count": { "type": "integer" },
                "users": { "type": "array", "items": { "type": "string" } }
            }
        }),
    );
    add(
        "MessageAttachment",
        json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string" },
                "name": { "type": ["string", "null"] },
                "url": { "type": ["string", "null"] }
            }
        }),
    );
    add(
        "Message",
        json!({
            "type": "object",
            "required": ["id", "chatId", "isReply", "kind", "text", "edited", "deleted", "reactions", "attachments"],
            "properties": {
                "id": { "type": "string" },
                "chatId": { "type": "string" },
                "threadId": { "type": ["string", "null"] },
                "isReply": { "type": "boolean" },
                "time": { "type": ["string", "null"] },
                "timeMs": { "type": ["integer", "null"] },
                "sender": { "type": ["string", "null"] },
                "senderId": { "type": ["string", "null"] },
                "kind": { "type": "string" },
                "text": { "type": "string" },
                "subject": { "type": ["string", "null"] },
                "importance": { "type": ["string", "null"] },
                "edited": { "type": "boolean" },
                "deleted": { "type": "boolean" },
                "reactions": { "type": "array", "items": ref_schema("Reaction") },
                "attachments": { "type": "array", "items": ref_schema("MessageAttachment") },
                "editedAt": { "type": ["string", "null"] },
                "deletedAt": { "type": ["string", "null"] },
                "deletedBy": { "type": ["string", "null"] },
                "chatName": { "type": ["string", "null"] },
                "chatKind": { "type": ["string", "null"] },
                "snippet": { "type": ["string", "null"] },
                "history": { "type": "array", "items": { "type": "object" } }
            }
        }),
    );
    add(
        "Attachment",
        json!({
            "type": "object",
            "required": ["kind", "chatId", "messageId"],
            "properties": {
                "kind": { "type": "string", "enum": ["file", "image", "link"] },
                "name": { "type": ["string", "null"] },
                "type": { "type": ["string", "null"] },
                "url": { "type": ["string", "null"] },
                "time": { "type": ["string", "null"] },
                "timeMs": { "type": ["integer", "null"] },
                "sender": { "type": ["string", "null"] },
                "senderId": { "type": ["string", "null"] },
                "chatId": { "type": "string" },
                "chatName": { "type": ["string", "null"] },
                "chatKind": { "type": ["string", "null"] },
                "messageId": { "type": "string" },
                "threadId": { "type": ["string", "null"] },
                "messageDeleted": { "type": "boolean" },
                "messageText": { "type": "string" },
                "localPath": { "type": ["string", "null"] }
            }
        }),
    );
    add(
        "Person",
        json!({
            "type": "object",
            "required": ["id", "messagesInArchive"],
            "properties": {
                "id": { "type": "string" },
                "name": { "type": ["string", "null"] },
                "email": { "type": ["string", "null"] },
                "jobTitle": { "type": ["string", "null"] },
                "department": { "type": ["string", "null"] },
                "kind": { "type": ["string", "null"] },
                "messagesInArchive": { "type": "integer" }
            }
        }),
    );
    add(
        "Member",
        json!({
            "type": "object",
            "required": ["id", "messagesInChat"],
            "properties": {
                "id": { "type": "string" },
                "name": { "type": ["string", "null"] },
                "email": { "type": ["string", "null"] },
                "jobTitle": { "type": ["string", "null"] },
                "department": { "type": ["string", "null"] },
                "kind": { "type": ["string", "null"] },
                "messagesInChat": { "type": "integer" },
                "departed": { "type": "boolean" }
            }
        }),
    );
    add(
        "ThreadSummary",
        json!({
            "type": "object",
            "required": ["threadId", "replyCount", "messageCount"],
            "properties": {
                "threadId": { "type": "string" },
                "subject": { "type": ["string", "null"] },
                "sender": { "type": ["string", "null"] },
                "senderId": { "type": ["string", "null"] },
                "preview": { "type": "string" },
                "startedAt": { "type": ["string", "null"] },
                "startedAtMs": { "type": ["integer", "null"] },
                "lastReplyAt": { "type": ["string", "null"] },
                "lastReplyAtMs": { "type": ["integer", "null"] },
                "lastReplySender": { "type": ["string", "null"] },
                "lastReplyPreview": { "type": ["string", "null"] },
                "replyCount": { "type": "integer" },
                "messageCount": { "type": "integer" },
                "participants": { "type": "array", "items": { "type": "string" } }
            }
        }),
    );
    add(
        "Mention",
        json!({
            "type": "object",
            "required": ["messageId", "chatId", "text"],
            "properties": {
                "messageId": { "type": "string" },
                "chatId": { "type": "string" },
                "chatName": { "type": ["string", "null"] },
                "chatKind": { "type": ["string", "null"] },
                "threadId": { "type": ["string", "null"] },
                "time": { "type": ["string", "null"] },
                "timeMs": { "type": ["integer", "null"] },
                "sender": { "type": ["string", "null"] },
                "senderId": { "type": ["string", "null"] },
                "text": { "type": "string" },
                "isRead": { "type": ["boolean", "null"] }
            }
        }),
    );
    add(
        "CallRecord",
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "time": { "type": ["string", "null"] },
                "timeMs": { "type": ["integer", "null"] },
                "endTime": { "type": ["string", "null"] },
                "durationSeconds": { "type": ["integer", "null"] },
                "durationMs": { "type": ["integer", "null"] },
                "direction": { "type": ["string", "null"] },
                "callType": { "type": ["string", "null"] },
                "state": { "type": ["string", "null"] },
                "originator": { "type": ["object", "null"] },
                "target": { "type": ["object", "null"] },
                "participants": { "type": "array", "items": { "type": "object" } },
                "chatId": { "type": ["string", "null"] },
                "chatName": { "type": ["string", "null"] }
            }
        }),
    );
    add(
        "Meeting",
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "subject": { "type": ["string", "null"] },
                "start": { "type": ["string", "null"] },
                "startMs": { "type": ["integer", "null"] },
                "end": { "type": ["string", "null"] },
                "endMs": { "type": ["integer", "null"] },
                "organizer": { "type": ["string", "null"] },
                "organizerEmail": { "type": ["string", "null"] },
                "location": { "type": ["string", "null"] },
                "isOnlineMeeting": { "type": "boolean" },
                "joinUrl": { "type": ["string", "null"] },
                "myResponse": { "type": ["string", "null"] },
                "showAs": { "type": ["string", "null"] },
                "chatId": { "type": ["string", "null"] },
                "attendees": { "type": "array", "items": { "type": "object" } },
                "preview": { "type": ["string", "null"] }
            }
        }),
    );
    add(
        "StatusResponse",
        json!({
            "type": "object",
            "required": ["healthy", "problems", "archive", "counts"],
            "properties": {
                "healthy": { "type": "boolean" },
                "problems": { "type": "array", "items": { "type": "string" } },
                "archive": { "type": "object" },
                "counts": {
                    "type": "object",
                    "properties": {
                        "messages": { "type": "integer" },
                        "chats": { "type": "integer" },
                        "people": { "type": "integer" },
                        "revisions": { "type": "integer" },
                        "attachments": { "type": "integer" }
                    }
                },
                "range": { "type": "object" },
                "lastChecked": { "type": ["string", "null"] },
                "lastSync": { "type": ["object", "null"] },
                "lastSuccessfulSync": { "type": ["object", "null"] },
                "backups": { "type": "object" }
            }
        }),
    );
    add(
        "ChatsResponse",
        json!({
            "type": "object",
            "required": ["chats", "total"],
            "properties": {
                "chats": { "type": "array", "items": ref_schema("Chat") },
                "total": { "type": "integer" }
            }
        }),
    );
    add(
        "MembersResponse",
        json!({
            "type": "object",
            "required": ["chat", "members", "total"],
            "properties": {
                "chat": ref_schema("Chat"),
                "members": { "type": "array", "items": ref_schema("Member") },
                "total": { "type": "integer" },
                "otherMatches": { "type": "array", "items": ref_schema("ChatMatch") }
            }
        }),
    );
    add(
        "MessagesResponse",
        json!({
            "type": "object",
            "required": ["chat", "messages", "matched", "truncated"],
            "properties": {
                "chat": ref_schema("Chat"),
                "messages": { "type": "array", "items": ref_schema("Message") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" },
                "aroundMessageId": { "type": ["string", "null"] },
                "otherMatches": { "type": "array", "items": ref_schema("ChatMatch") }
            }
        }),
    );
    add(
        "SingleMessageResponse",
        json!({
            "type": "object",
            "required": ["chat", "message"],
            "properties": {
                "chat": ref_schema("Chat"),
                "message": ref_schema("Message")
            }
        }),
    );
    add(
        "ThreadsResponse",
        json!({
            "type": "object",
            "required": ["chat", "threads", "matched", "truncated"],
            "properties": {
                "chat": ref_schema("Chat"),
                "threads": { "type": "array", "items": ref_schema("ThreadSummary") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" },
                "otherMatches": { "type": "array", "items": ref_schema("ChatMatch") }
            }
        }),
    );
    add(
        "SearchResponse",
        json!({
            "type": "object",
            "required": ["matched"],
            "properties": {
                "query": { "type": ["string", "null"] },
                "chat": { "oneOf": [ref_schema("Chat"), { "type": "null" }] },
                "senders": { "oneOf": [{ "type": "array", "items": { "type": "object" } }, { "type": "null" }] },
                "results": { "type": "array", "items": ref_schema("Message") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" },
                "countOnly": { "type": "boolean" }
            }
        }),
    );
    add(
        "FilesResponse",
        json!({
            "type": "object",
            "required": ["attachments", "matched", "truncated"],
            "properties": {
                "chat": { "oneOf": [ref_schema("Chat"), { "type": "null" }] },
                "senders": { "oneOf": [{ "type": "array", "items": { "type": "object" } }, { "type": "null" }] },
                "attachments": { "type": "array", "items": ref_schema("Attachment") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            }
        }),
    );
    add(
        "ChangesResponse",
        json!({
            "type": "object",
            "required": ["changes", "matched", "truncated"],
            "properties": {
                "chat": { "oneOf": [ref_schema("Chat"), { "type": "null" }] },
                "changes": { "type": "array", "items": ref_schema("Message") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            }
        }),
    );
    add(
        "PeopleResponse",
        json!({
            "type": "object",
            "required": ["people"],
            "properties": {
                "people": { "type": "array", "items": ref_schema("Person") }
            }
        }),
    );
    add(
        "PersonDetailResponse",
        json!({
            "type": "object",
            "required": ["person", "sharedChats", "totalSharedChats", "recentFiles", "totalAttachments"],
            "properties": {
                "person": ref_schema("Person"),
                "sharedChats": { "type": "array", "items": ref_schema("Chat") },
                "totalSharedChats": { "type": "integer" },
                "recentFiles": { "type": "array", "items": ref_schema("Attachment") },
                "totalAttachments": { "type": "integer" },
                "otherMatches": { "type": "array", "items": ref_schema("Person") }
            }
        }),
    );
    add(
        "InboxResponse",
        json!({
            "type": "object",
            "required": ["me", "since", "unreadChats", "awaitingReply", "mentions", "unreadActivities", "counts"],
            "properties": {
                "me": { "type": ["object", "null"], "properties": { "id": { "type": ["string", "null"] }, "name": { "type": ["string", "null"] } } },
                "since": { "type": ["string", "null"] },
                "unreadChats": { "type": "array", "items": { "type": "object" } },
                "awaitingReply": { "type": "array", "items": { "type": "object" } },
                "mentions": { "type": "array", "items": ref_schema("Mention") },
                "unreadActivities": { "type": "array", "items": { "type": "object" } },
                "counts": {
                    "type": "object",
                    "properties": {
                        "unreadChats": { "type": "integer" },
                        "awaitingReply": { "type": "integer" },
                        "mentions": { "type": "integer" },
                        "unreadActivities": { "type": "integer" }
                    }
                }
            }
        }),
    );
    add(
        "DigestResponse",
        json!({
            "type": "object",
            "required": ["since", "me", "counts", "unreadChats", "awaitingReply", "mentions", "changes", "missedCalls", "meetings", "recaps"],
            "properties": {
                "since": { "type": ["string", "null"] },
                "me": { "type": ["object", "null"] },
                "counts": { "type": "object" },
                "unreadChats": { "type": "array", "items": { "type": "object" } },
                "awaitingReply": { "type": "array", "items": { "type": "object" } },
                "mentions": { "type": "array", "items": ref_schema("Mention") },
                "changes": { "type": "array", "items": ref_schema("Message") },
                "missedCalls": { "type": "array", "items": ref_schema("CallRecord") },
                "meetings": { "type": "array", "items": ref_schema("Meeting") },
                "recaps": { "type": "array", "items": { "type": "object" } },
                "archiveFreshness": { "type": "object" }
            }
        }),
    );
    add(
        "MentionsResponse",
        json!({
            "type": "object",
            "required": ["mentions", "matched", "truncated"],
            "properties": {
                "me": { "type": ["string", "null"] },
                "chat": { "oneOf": [ref_schema("Chat"), { "type": "null" }] },
                "mentions": { "type": "array", "items": ref_schema("Mention") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            }
        }),
    );
    add(
        "CallsResponse",
        json!({
            "type": "object",
            "required": ["calls", "matched", "truncated"],
            "properties": {
                "calls": { "type": "array", "items": ref_schema("CallRecord") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            }
        }),
    );
    add(
        "MeetingsResponse",
        json!({
            "type": "object",
            "required": ["meetings", "matched", "truncated"],
            "properties": {
                "meetings": { "type": "array", "items": ref_schema("Meeting") },
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            }
        }),
    );
    add(
        "ListViewResponse",
        json!({
            "type": "object",
            "properties": {
                "matched": { "type": "integer" },
                "truncated": { "type": "boolean" }
            },
            "additionalProperties": true
        }),
    );
    add(
        "WriteResponse",
        json!({
            "type": "object",
            "required": ["ok"],
            "properties": {
                "ok": { "type": "boolean" },
                "dryRun": { "type": "boolean" },
                "archiveVisible": { "type": "boolean" }
            },
            "additionalProperties": true
        }),
    );
    add(
        "InlineMediaBody",
        json!({
            "type": "object",
            "required": ["name", "dataBase64"],
            "properties": {
                "name": { "type": "string" },
                "contentType": { "type": "string" },
                "dataBase64": { "type": "string" }
            }
        }),
    );
    add(
        "SendMessageBody",
        json!({
            "type": "object",
            "required": ["target"],
            "properties": {
                "target": { "type": "string", "description": "Chat name, person name/email, or conversation ID" },
                "text": { "type": "string" },
                "format": { "type": "string", "enum": ["plain", "markdown"] },
                "replyTo": { "type": "string" },
                "quote": { "type": "string" },
                "subject": { "type": "string" },
                "importance": { "type": "string", "enum": ["normal", "high", "urgent"] },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "images": { "type": "array", "items": ref_schema("InlineMediaBody") },
                "files": { "type": "array", "items": ref_schema("InlineMediaBody") },
                "clientMessageId": { "type": "string" },
                "sendAt": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "EditMessageBody",
        json!({
            "type": "object",
            "required": ["messageId", "text"],
            "properties": {
                "chat": { "type": "string" },
                "messageId": { "type": "string" },
                "text": { "type": "string" },
                "format": { "type": "string", "enum": ["plain", "markdown"] },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "MessageActionBody",
        json!({
            "type": "object",
            "required": ["messageId"],
            "properties": {
                "chat": { "type": "string" },
                "messageId": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "ReactMessageBody",
        json!({
            "type": "object",
            "required": ["messageId", "reaction"],
            "properties": {
                "chat": { "type": "string" },
                "messageId": { "type": "string" },
                "reaction": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "ReminderBody",
        json!({
            "type": "object",
            "required": ["messageId", "at"],
            "properties": {
                "chat": { "type": "string" },
                "messageId": { "type": "string" },
                "at": { "type": "string", "description": "Future time (e.g. 30m, 2h, 2026-12-20T09:00)" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "ForwardMessageBody",
        json!({
            "type": "object",
            "required": ["messageId", "toChat"],
            "properties": {
                "fromChat": { "type": "string" },
                "messageId": { "type": "string" },
                "toChat": { "type": "string" },
                "comment": { "type": "string" },
                "format": { "type": "string", "enum": ["plain", "markdown"] },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "DraftCreateBody",
        json!({
            "type": "object",
            "required": ["target", "text"],
            "properties": {
                "target": { "type": "string" },
                "text": { "type": "string" },
                "format": { "type": "string", "enum": ["plain", "markdown"] },
                "replyTo": { "type": "string" },
                "subject": { "type": "string" },
                "importance": { "type": "string", "enum": ["normal", "high", "urgent"] },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "sendAt": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "DraftUpdateBody",
        json!({
            "type": "object",
            "required": ["draftId", "target", "text"],
            "properties": {
                "draftId": { "type": "string" },
                "target": { "type": "string" },
                "text": { "type": "string" },
                "format": { "type": "string", "enum": ["plain", "markdown"] },
                "replyTo": { "type": "string" },
                "subject": { "type": "string" },
                "importance": { "type": "string", "enum": ["normal", "high", "urgent"] },
                "mentions": { "type": "array", "items": { "type": "string" } },
                "sendAt": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "DraftDeleteBody",
        json!({
            "type": "object",
            "required": ["draftId"],
            "properties": {
                "draftId": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "CreateChatBody",
        json!({
            "type": "object",
            "required": ["members"],
            "properties": {
                "members": { "type": "array", "items": { "type": "string" } },
                "topic": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "RenameChatBody",
        json!({
            "type": "object",
            "required": ["chat", "topic"],
            "properties": {
                "chat": { "type": "string" },
                "topic": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "MemberChangeBody",
        json!({
            "type": "object",
            "required": ["chat", "member"],
            "properties": {
                "chat": { "type": "string" },
                "member": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "ChatStateBody",
        json!({
            "type": "object",
            "required": ["chat"],
            "properties": {
                "chat": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "SetPresenceBody",
        json!({
            "type": "object",
            "required": ["availability"],
            "properties": {
                "availability": { "type": "string", "enum": ["available", "busy", "dnd", "brb", "away", "offline", "reset"] },
                "expires": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "SetStatusMessageBody",
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" },
                "expires": { "type": "string" },
                "clear": { "type": "boolean" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "SetWorkLocationBody",
        json!({
            "type": "object",
            "required": ["location"],
            "properties": {
                "location": { "type": "string", "enum": ["office", "remote", "time-off", "clear"] },
                "expires": { "type": "string" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "SetOutOfOfficeBody",
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" },
                "externalMessage": { "type": "string" },
                "externalAudience": { "type": "string", "enum": ["all", "contacts-only", "none"] },
                "start": { "type": "string" },
                "end": { "type": "string" },
                "expires": { "type": "string" },
                "clear": { "type": "boolean" },
                "dryRun": { "type": "boolean" }
            }
        }),
    );
    add(
        "BackfillBody",
        json!({
            "type": "object",
            "properties": {
                "chat": { "type": "string" },
                "all": { "type": "boolean" },
                "since": { "type": "string" },
                "maxPages": { "type": "integer", "minimum": 1 },
                "pageSize": { "type": "integer", "minimum": 1 },
                "conversationsOnly": { "type": "boolean" }
            }
        }),
    );
    add(
        "HydrateBody",
        json!({
            "type": "object",
            "properties": {
                "chat": { "type": "string" },
                "people": { "type": "array", "items": { "type": "string" } },
                "missingPeople": { "type": "boolean" },
                "calendar": { "type": "boolean" },
                "since": { "type": "string" },
                "until": { "type": "string" }
            }
        }),
    );

    Value::Object(s)
}

pub fn spec(port: Option<u16>) -> Value {
    let p = port.unwrap_or_else(paths::port);
    let mut paths_obj = Map::new();

    let mut health = Map::new();
    let mut health_get = get_op(
        "health.check",
        "health",
        "Daemon health check (no auth required)",
        vec![],
        ref_schema("HealthResponse"),
    );
    health_get["security"] = json!([]);
    health.insert("get".into(), health_get);
    paths_obj.insert("/health".into(), Value::Object(health));

    paths_obj.insert(
        "/v1/status".into(),
        json!({
            "get": get_op("archive.status", "archive", "Archive health, counts, range, and sync status", vec![], ref_schema("StatusResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/sync".into(),
        json!({
            "post": post_op("archive.sync", "archive", "Trigger a desktop cache sync (requires sync scope)", None, ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/inbox".into(),
        json!({
            "get": get_op(
                "archive.inbox",
                "archive",
                "Unread chats, awaiting replies, mentions, and unread activity",
                vec![
                    q_str("since", "Activity at or after this time (default 7d; \"all\" for entire archive)", false),
                    q_int("limit", "Maximum items per section (0 = all)", 30),
                ],
                ref_schema("InboxResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/digest".into(),
        json!({
            "get": get_op(
                "archive.digest",
                "archive",
                "Catch-up digest: inbox, changes, missed calls, meetings, and recaps",
                vec![
                    q_str("since", "Activity at or after this time (default 24h; \"all\" for entire archive)", false),
                    q_int("limit", "Maximum items per section (0 = all)", 20),
                ],
                ref_schema("DigestResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/chats".into(),
        json!({
            "get": get_op(
                "chats.list",
                "chats",
                "List archived chats and channels",
                vec![
                    q_str("query", "Filter by chat name fragment", false),
                    q_enum("kind", "Filter by chat kind", &["chat", "channel", "meeting", "team", "community", "system"]),
                    q_str("member", "Filter to chats containing this person", false),
                    q_int("limit", "Maximum chats to return (0 = all)", 50),
                    q_bool("includeSystem", "Include system chats"),
                ],
                ref_schema("ChatsResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/chats/members".into(),
        json!({
            "get": get_op(
                "chats.members",
                "chats",
                "List members of a chat or channel",
                vec![q_str("chat", "Chat name fragment or conversation ID", true)],
                ref_schema("MembersResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/messages".into(),
        json!({
            "get": get_op(
                "messages.list",
                "messages",
                "List messages in a chat or around a specific message ID",
                vec![
                    q_str("chat", "Chat name fragment or ID (required unless around is set)", false),
                    q_str("around", "Message ID to show surrounding context around", false),
                    q_int("context", "Messages before and after around message", 10),
                    q_str("since", "Only messages at or after this time", false),
                    q_str("until", "Only messages before this time", false),
                    q_str("sender", "Filter by sender name, email, or MRI", false),
                    q_str("thread", "Filter to a thread ID", false),
                    q_int("limit", "Maximum messages to return (0 = all)", 200),
                    q_bool("includeEvents", "Include system events"),
                    q_bool("includeHistory", "Include edit history revisions"),
                ],
                ref_schema("MessagesResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/message".into(),
        json!({
            "get": get_op(
                "messages.get",
                "messages",
                "Show a single archived message by ID",
                vec![
                    q_str("id", "Message ID or chatId/messageId", true),
                    q_str("chat", "Optional chat disambiguator", false),
                ],
                ref_schema("SingleMessageResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/threads".into(),
        json!({
            "get": get_op(
                "messages.threads",
                "messages",
                "List channel or chat threads",
                vec![
                    q_str("chat", "Chat name fragment or conversation ID", true),
                    q_str("since", "Only threads at or after this time", false),
                    q_str("until", "Only threads before this time", false),
                    q_int("limit", "Maximum threads to return (0 = all)", 50),
                ],
                ref_schema("ThreadsResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/search".into(),
        json!({
            "get": get_op(
                "messages.search",
                "messages",
                "Full-text search across archived messages",
                vec![
                    q_str("query", "FTS5 search query (words, \"phrase\", OR, NOT, -exclude)", false),
                    q_str("chat", "Limit to one chat (name fragment or ID)", false),
                    q_str("sender", "Limit to one sender (name, email, or MRI)", false),
                    q_str("since", "Only messages at or after this time", false),
                    q_str("until", "Only messages before this time", false),
                    q_int("limit", "Maximum results (0 = all)", 30),
                    q_enum("sort", "Sort order", &["recent", "relevance"]),
                    q_bool("includeEvents", "Include system events"),
                    q_bool("includeHistory", "Also match wording edited out of messages"),
                    q_bool("countOnly", "Return only match count"),
                    q_bool("hasAttachments", "Only messages with attachments"),
                ],
                ref_schema("SearchResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/files".into(),
        json!({
            "get": get_op(
                "files.list",
                "files",
                "List file, image, and link attachments",
                vec![
                    q_str("query", "Filter by filename or URL fragment", false),
                    q_str("chat", "Limit to one chat", false),
                    q_str("sender", "Limit to one sender", false),
                    q_enum("kind", "Filter by attachment kind", &["file", "image", "link"]),
                    q_str("type", "Filter by file extension (e.g. pdf, xlsx)", false),
                    q_str("since", "Only items at or after this time", false),
                    q_str("until", "Only items before this time", false),
                    q_int("limit", "Maximum attachments (0 = all)", 50),
                ],
                ref_schema("FilesResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/attachments".into(),
        json!({
            "get": {
                "operationId": "files.listAttachments",
                "tags": ["files"],
                "summary": "Alias for GET /v1/files",
                "deprecated": true,
                "parameters": [
                    q_str("query", "Filter by filename or URL fragment", false),
                    q_str("chat", "Limit to one chat", false),
                    q_str("sender", "Limit to one sender", false),
                    q_enum("kind", "Filter by attachment kind", &["file", "image", "link"]),
                    q_str("type", "Filter by file extension (e.g. pdf, xlsx)", false),
                    q_str("since", "Only items at or after this time", false),
                    q_str("until", "Only items before this time", false),
                    q_int("limit", "Maximum attachments (0 = all)", 50),
                ],
                "responses": {
                    "200": {
                        "description": "Success",
                        "content": {
                            "application/json": { "schema": ref_schema("FilesResponse") }
                        }
                    }
                }
            }
        }),
    );
    paths_obj.insert(
        "/v1/events".into(),
        json!({
            "get": {
                "operationId": "archive.events",
                "tags": ["archive"],
                "summary": "Server-Sent Events stream of new, edited, and deleted messages",
                "parameters": [
                    q_str("chat", "Limit to one chat", false),
                    q_str("since", "Replay events starting at this time", false),
                    q_bool("mentionsOnly", "Only emit messages mentioning you"),
                    q_bool("includeEvents", "Include system events"),
                    q_int("pollMs", "Poll interval in milliseconds", 1500),
                    q_int("maxEvents", "Close stream after emitting this many events", 0),
                    q_bool("once", "Emit currently available events and close"),
                ],
                "responses": {
                    "200": {
                        "description": "SSE event stream",
                        "content": {
                            "text/event-stream": { "schema": { "type": "string" } }
                        }
                    }
                }
            }
        }),
    );
    paths_obj.insert(
        "/v1/changes".into(),
        json!({
            "get": get_op(
                "messages.changes",
                "messages",
                "List edited and deleted messages",
                vec![
                    q_str("since", "Only changes at or after this time (default 7d)", false),
                    q_str("until", "Only changes before this time", false),
                    q_str("chat", "Limit to one chat", false),
                    q_enum("what", "Change type filter", &["all", "edited", "deleted"]),
                    q_int("limit", "Maximum changes (0 = all)", 100),
                ],
                ref_schema("ChangesResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/records".into(),
        json!({
            "get": get_op(
                "archive.records",
                "archive",
                "List raw archived record sources or inspect records for a source",
                vec![
                    q_str("source", "Record source name (omit to list available sources)", false),
                    q_str("key", "Optional record key filter", false),
                    q_str("since", "Only records at or after this time", false),
                    q_int("limit", "Maximum records (0 = all)", 50),
                    q_bool("allVersions", "Include historical versions"),
                ],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/people".into(),
        json!({
            "get": get_op(
                "people.list",
                "people",
                "List or search people in the archive",
                vec![
                    q_str("query", "Filter by name or email fragment", false),
                    q_int("limit", "Maximum people (0 = all)", 50),
                    q_bool("includeBots", "Include bot accounts"),
                ],
                ref_schema("PeopleResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/person".into(),
        json!({
            "get": get_op(
                "people.get",
                "people",
                "Inspect one person: profile, shared chats, and recent files",
                vec![
                    q_str("person", "Person name, email, or MRI", true),
                    q_int("limit", "Maximum shared chats and files", 20),
                ],
                ref_schema("PersonDetailResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/mentions".into(),
        json!({
            "get": get_op(
                "messages.mentions",
                "messages",
                "List messages that @mention you",
                vec![
                    q_str("since", "Only mentions at or after this time", false),
                    q_str("until", "Only mentions before this time", false),
                    q_str("chat", "Limit to one chat", false),
                    q_bool("unreadOnly", "Only unread mentions"),
                    q_int("limit", "Maximum mentions (0 = all)", 50),
                ],
                ref_schema("MentionsResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/calls".into(),
        json!({
            "get": get_op(
                "calls.list",
                "calls",
                "List call history",
                vec![
                    q_str("since", "Only calls at or after this time", false),
                    q_str("until", "Only calls before this time", false),
                    q_str("person", "Filter to calls with this person", false),
                    q_bool("missedOnly", "Only missed calls"),
                    q_int("limit", "Maximum calls (0 = all)", 50),
                ],
                ref_schema("CallsResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/meetings".into(),
        json!({
            "get": get_op(
                "meetings.list",
                "meetings",
                "List calendar meetings",
                vec![
                    q_str("since", "Only meetings at or after this time", false),
                    q_str("until", "Only meetings before this time", false),
                    q_str("query", "Filter by subject or organizer", false),
                    q_int("limit", "Maximum meetings (0 = all)", 50),
                ],
                ref_schema("MeetingsResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/recaps".into(),
        json!({
            "get": get_op(
                "meetings.recaps",
                "meetings",
                "List meeting recaps",
                vec![
                    q_str("since", "Only recaps at or after this time", false),
                    q_str("until", "Only recaps before this time", false),
                    q_str("query", "Filter by meeting title", false),
                    q_int("limit", "Maximum recaps (0 = all)", 50),
                ],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/saved".into(),
        json!({
            "get": get_op(
                "messages.saved",
                "messages",
                "List saved/bookmarked messages",
                vec![
                    q_bool("includeUnsaved", "Include previously unsaved items"),
                    q_int("limit", "Maximum items (0 = all)", 50),
                ],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/pinned".into(),
        json!({
            "get": get_op(
                "messages.pinned",
                "messages",
                "List pinned messages",
                vec![
                    q_str("chat", "Limit to one chat", false),
                    q_int("limit", "Maximum items (0 = all)", 50),
                ],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/drafts".into(),
        json!({
            "get": get_op(
                "drafts.list",
                "drafts",
                "List draft and scheduled messages",
                vec![
                    q_str("chat", "Limit to one chat", false),
                    q_bool("scheduledOnly", "Only scheduled messages"),
                    q_int("limit", "Maximum drafts (0 = all)", 50),
                ],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/reminders".into(),
        json!({
            "get": get_op(
                "messages.reminders",
                "messages",
                "List message reminders",
                vec![q_int("limit", "Maximum reminders (0 = all)", 50)],
                ref_schema("ListViewResponse"),
            )
        }),
    );
    paths_obj.insert(
        "/v1/live/status".into(),
        json!({
            "get": get_op("live.status", "live", "Live Teams session and Graph auth status", vec![], json!({ "type": "object" }))
        }),
    );
    paths_obj.insert(
        "/v1/live/presence".into(),
        json!({
            "get": get_op(
                "presence.get",
                "presence",
                "Get live Teams presence for yourself or comma-separated people",
                vec![q_str("person", "Optional comma-separated person names, emails, or MRIs", false)],
                json!({ "type": "object" }),
            )
        }),
    );
    paths_obj.insert(
        "/v1/live/backfill".into(),
        json!({
            "post": post_op("live.backfill", "live", "Fetch older chat history from Teams servers into local archive", Some(ref_schema("BackfillBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/hydrate".into(),
        json!({
            "post": post_op("live.hydrate", "live", "Hydrate channel members, people profiles, or calendar from Teams servers", Some(ref_schema("HydrateBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/send".into(),
        json!({
            "post": post_op_with_params("messages.send", "messages", "Send a Teams message (supports dryRun: true preview)", Some(ref_schema("SendMessageBody")), ref_schema("WriteResponse"), vec![idempotency_header()])
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/edit".into(),
        json!({
            "post": post_op("messages.edit", "messages", "Edit a message you sent", Some(ref_schema("EditMessageBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/delete".into(),
        json!({
            "post": post_op("messages.delete", "messages", "Delete a message you sent", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/forward".into(),
        json!({
            "post": post_op_with_params("messages.forward", "messages", "Forward a message to another chat", Some(ref_schema("ForwardMessageBody")), ref_schema("WriteResponse"), vec![idempotency_header()])
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/react".into(),
        json!({
            "post": post_op("messages.react", "messages", "Add a reaction to a message", Some(ref_schema("ReactMessageBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/unreact".into(),
        json!({
            "post": post_op("messages.unreact", "messages", "Remove a reaction from a message", Some(ref_schema("ReactMessageBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/pin".into(),
        json!({
            "post": post_op("messages.pin", "messages", "Pin a message", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/unpin".into(),
        json!({
            "post": post_op("messages.unpin", "messages", "Unpin a message", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/save".into(),
        json!({
            "post": post_op("messages.save", "messages", "Save/bookmark a message", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/unsave".into(),
        json!({
            "post": post_op("messages.unsave", "messages", "Remove a saved/bookmarked message", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/remind".into(),
        json!({
            "post": post_op("messages.remind", "messages", "Set a reminder on a message", Some(ref_schema("ReminderBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/messages/unremind".into(),
        json!({
            "post": post_op("messages.unremind", "messages", "Clear a reminder on a message", Some(ref_schema("MessageActionBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/drafts/create".into(),
        json!({
            "post": post_op_with_params("drafts.create", "drafts", "Create a draft or scheduled message", Some(ref_schema("DraftCreateBody")), ref_schema("WriteResponse"), vec![idempotency_header()])
        }),
    );
    paths_obj.insert(
        "/v1/live/drafts/update".into(),
        json!({
            "post": post_op_with_params("drafts.update", "drafts", "Update an existing draft", Some(ref_schema("DraftUpdateBody")), ref_schema("WriteResponse"), vec![idempotency_header()])
        }),
    );
    paths_obj.insert(
        "/v1/live/drafts/delete".into(),
        json!({
            "post": post_op("drafts.delete", "drafts", "Delete a draft", Some(ref_schema("DraftDeleteBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/create".into(),
        json!({
            "post": post_op("chats.create", "chats", "Create a new chat", Some(ref_schema("CreateChatBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/rename".into(),
        json!({
            "post": post_op("chats.rename", "chats", "Rename a group chat", Some(ref_schema("RenameChatBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/add-member".into(),
        json!({
            "post": post_op("chats.addMember", "chats", "Add a member to a chat", Some(ref_schema("MemberChangeBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/remove-member".into(),
        json!({
            "post": post_op("chats.removeMember", "chats", "Remove a member from a chat", Some(ref_schema("MemberChangeBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/read".into(),
        json!({
            "post": post_op("chats.markRead", "chats", "Mark a chat as read", Some(ref_schema("ChatStateBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/unread".into(),
        json!({
            "post": post_op("chats.markUnread", "chats", "Mark a chat as unread", Some(ref_schema("ChatStateBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/mute".into(),
        json!({
            "post": post_op("chats.mute", "chats", "Mute a chat", Some(ref_schema("ChatStateBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/chats/unmute".into(),
        json!({
            "post": post_op("chats.unmute", "chats", "Unmute a chat", Some(ref_schema("ChatStateBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/presence/set".into(),
        json!({
            "post": post_op("presence.set", "presence", "Set your Teams availability", Some(ref_schema("SetPresenceBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/presence/message".into(),
        json!({
            "post": post_op("presence.setMessage", "presence", "Set or clear your Teams status message", Some(ref_schema("SetStatusMessageBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/presence/location".into(),
        json!({
            "post": post_op("presence.setLocation", "presence", "Set your Teams work location", Some(ref_schema("SetWorkLocationBody")), ref_schema("WriteResponse"))
        }),
    );
    paths_obj.insert(
        "/v1/live/presence/ooo".into(),
        json!({
            "get": get_op(
                "presence.getOoo",
                "presence",
                "Get Microsoft 365 Out-of-Office (automatic replies) settings via Microsoft Graph",
                vec![],
                json!({ "type": "object" }),
            ),
            "post": post_op(
                "presence.setOoo",
                "presence",
                "Enable, schedule, or disable Microsoft 365 Out-of-Office (automatic replies) via Microsoft Graph",
                Some(ref_schema("SetOutOfOfficeBody")),
                ref_schema("WriteResponse"),
            )
        }),
    );

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "teams-cli Local Archive & Live Teams API",
            "version": VERSION,
            "description": "Authenticated loopback HTTP API for the local Microsoft Teams SQLite archive and live Teams actions."
        },
        "servers": [
            { "url": format!("http://127.0.0.1:{p}") }
        ],
        "security": [
            { "bearerAuth": [] }
        ],
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "Token created via `teams token create <name> --scope ...`"
                }
            },
            "schemas": components_schemas()
        },
        "paths": Value::Object(paths_obj)
    })
}
