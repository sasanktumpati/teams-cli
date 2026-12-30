mod common;

use common::*;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use teams_cli::daemon::{self, SyncConfig, SyncRunner};
use teams_cli::ingest::extract::{Attachment, Conversation, Person, RawRecord, Snapshot};
use teams_cli::live::compose;
use teams_cli::live::fetch;
use teams_cli::live::policy::{Principal, Scope};
use teams_cli::live::service::backfill::BackfillRequest;
use teams_cli::live::service::{ArchiveSource, LiveService};
use teams_cli::live::session::{SessionCache, SkypeToken, TeamsSession};
use teams_cli::live::transport::ServiceEndpoints;
use teams_cli::query::{api, views};
use teams_cli::storage::archive;
use teams_cli::timeutil;
use teams_cli::watch;

fn teams_cmd(home: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_teams"))
        .args(args)
        .env("TEAMS_CLI_HOME", home)
        .env("TEAMS_CLI_SOURCE", home.join("no-teams-cache"))
        .env("HOME", home)
        .env("TZ", "UTC")
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8(o.stderr).unwrap(),
    )
}

#[test]
fn departed_user_names_are_preserved_and_repaired_from_history() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("archive.sqlite3");

    let conn = archive::connect(Some(&path)).unwrap();
    let ex_mri = "8:orgid:dddddddd-0000-0000-0000-000000000004";
    let dm_ex = "19:dddddddd-0000-0000-0000-000000000004_aaaaaaaa-0000-0000-0000-000000000001@unq.gbl.spaces";

    let mut initial_people = HashMap::new();
    initial_people.insert(
        ex_mri.to_string(),
        Person {
            mri: ex_mri.to_string(),
            name: "Jane Former".to_string(),
            email: "jane@corp.test".to_string(),
            job_title: "Staff Engineer".to_string(),
            department: "Platform".to_string(),
            kind: "person".to_string(),
            departed: false,
            raw: json!({}),
        },
    );
    let snap1 = Snapshot {
        me_mri: Some(ME.to_string()),
        people: initial_people,
        conversations: [(dm_ex.to_string(), conv(dm_ex, "chat", "Jane Former"))]
            .into_iter()
            .collect(),
        messages: vec![msg(
            dm_ex,
            "1795000000501",
            ex_mri,
            "<p>before leaving</p>",
            t(10.0),
            "Jane Former",
        )],
        stats: BTreeMap::new(),
        records: vec![RawRecord {
            source: "person".to_string(),
            key: ex_mri.to_string(),
            data: json!({
                "mri": ex_mri,
                "displayName": "Jane Former",
                "email": "jane@corp.test",
                "jobTitle": "Staff Engineer",
                "department": "Platform"
            }),
        }],
    };
    archive::apply_snapshot(&conn, &snap1, Some(1000)).unwrap();

    let mut departed_people = HashMap::new();
    departed_people.insert(
        ex_mri.to_string(),
        Person {
            mri: ex_mri.to_string(),
            name: "Unknown User".to_string(),
            email: String::new(),
            job_title: String::new(),
            department: String::new(),
            kind: "person".to_string(),
            departed: true,
            raw: json!({}),
        },
    );
    let mut updated_msg = msg(
        dm_ex,
        "1795000000501",
        ex_mri,
        "<p>before leaving</p>",
        t(10.0),
        "Unknown User",
    );
    updated_msg.version = 2;
    let mut departed_conv = conv(dm_ex, "chat", "Unknown User");
    departed_conv.name_is_fallback = false;

    let snap2 = Snapshot {
        me_mri: Some(ME.to_string()),
        people: departed_people,
        conversations: [(dm_ex.to_string(), departed_conv)].into_iter().collect(),
        messages: vec![
            updated_msg,
            msg(
                dm_ex,
                "1795000000502",
                ex_mri,
                "<p>late cache load</p>",
                t(9.0),
                "Unknown User",
            ),
        ],
        stats: BTreeMap::new(),
        records: vec![RawRecord {
            source: "person".to_string(),
            key: ex_mri.to_string(),
            data: json!({
                "mri": ex_mri,
                "displayName": "Unknown User",
                "isDeleted": true
            }),
        }],
    };
    archive::apply_snapshot(&conn, &snap2, Some(2000)).unwrap();

    let (pname, pemail, pjob, dep_at): (String, String, String, Option<i64>) = conn
        .query_row(
            "SELECT name, email, job_title, departed_at FROM people WHERE mri = ?",
            [ex_mri],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(pname, "Jane Former");
    assert_eq!(pemail, "jane@corp.test");
    assert_eq!(pjob, "Staff Engineer");
    assert_eq!(dep_at, Some(2000));

    let cname: String = conn
        .query_row("SELECT name FROM conversations WHERE id = ?", [dm_ex], |r| r.get(0))
        .unwrap();
    assert_eq!(cname, "Jane Former");

    let mut stmt = conn
        .prepare("SELECT sender_name FROM messages WHERE conversation_id = ? ORDER BY message_id")
        .unwrap();
    let snames: Vec<String> = stmt
        .query_map([dm_ex], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(snames, vec!["Jane Former", "Jane Former"]);

    conn.execute(
        "UPDATE people SET name = 'Unknown User', departed_at = NULL WHERE mri = ?",
        [ex_mri],
    )
    .unwrap();
    conn.execute(
        "UPDATE messages SET sender_name = 'Unknown User' WHERE sender_mri = ?",
        [ex_mri],
    )
    .unwrap();
    conn.execute("UPDATE conversations SET name = 'Unknown User' WHERE id = ?", [dm_ex])
        .unwrap();

    let stats = archive::repair_people(&conn).unwrap();
    assert!(stats.people_repaired >= 1);
    assert!(stats.people_marked_departed >= 1);
    assert!(stats.messages_repaired >= 2);
    assert!(stats.conversations_repaired >= 1);

    let repaired_person = api::person(&conn, "Jane Former", 10).unwrap();
    assert_eq!(repaired_person["person"]["name"], "Jane Former");
    assert_eq!(repaired_person["person"]["departed"], true);
    assert!(repaired_person["person"]["departedAt"].is_string());
}

#[test]
fn chatsvc_backfill_paginates_preserves_departed_names_and_works_over_http() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let page2_url = format!("{mock_base}/api/chatsvc/amer/v1/users/ME/conversations/page2");

    let p2_clone = page2_url.clone();
    let server_handle = thread::spawn(move || {
        for req in mock_server.incoming_requests().take(6) {
            let url = req.url().to_string();
            let body = if url.contains("/threads/") {
                json!({
                    "id": GROUP,
                    "type": "Thread",
                    "threadProperties": {"topic": "Launch crew", "threadType": "chat"},
                    "members": [{"id": ADA}, {"id": BOB}, {"id": ME}]
                })
                .to_string()
            } else if url.contains("/page2") {
                json!({
                    "messages": [
                        {
                            "id": "1794000000001",
                            "conversationid": GROUP,
                            "from": format!("https://teams.microsoft.com/v1/users/{ADA}"),
                            "imdisplayname": "Unknown User",
                            "messagetype": "RichText/Html",
                            "content": "<p>evicted older message from page 2</p>",
                            "originalarrivaltime": "2026-11-01T10:00:00.000Z",
                            "version": "1794000000001",
                            "properties": {}
                        }
                    ],
                    "_metadata": {}
                })
                .to_string()
            } else if url.contains("/messages") {
                json!({
                    "messages": [
                        {
                            "id": "1794000000002",
                            "conversationid": GROUP,
                            "from": format!("https://teams.microsoft.com/v1/users/{BOB}"),
                            "imdisplayname": "Bob Builder",
                            "messagetype": "RichText/Html",
                            "content": "<p>evicted message from page 1</p>",
                            "originalarrivaltime": "2026-11-02T10:00:00.000Z",
                            "version": "1794000000002",
                            "properties": {}
                        }
                    ],
                    "_metadata": {
                        "backwardLink": p2_clone
                    }
                })
                .to_string()
            } else {
                json!({
                    "conversations": [
                        {
                            "id": GROUP,
                            "type": "Thread",
                            "threadProperties": {"topic": "Launch crew", "threadType": "chat"},
                            "members": [{"id": ADA}, {"id": BOB}, {"id": ME}]
                        }
                    ],
                    "_metadata": {}
                })
                .to_string()
            };
            let _ = req.respond(
                tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "test-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: None,
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = LiveService::with_session(Arc::new(SessionCache::with_static_session(session)), endpoints, false);

    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();
    let res = live
        .backfill(
            ArchiveSource::Conn(&conn),
            &Principal::cli(),
            BackfillRequest {
                chat: Some("Launch crew".to_string()),
                all: false,
                since: None,
                max_pages: 5,
                page_size: 200,
                conversations_only: false,
                skip_thread_metadata: false,
            },
        )
        .unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["messagesFetched"], 2);
    assert_eq!(res["messagesNew"], 2);
    assert_eq!(res["pages"], 2);
    assert_eq!(res["truncated"], false);

    let shown = api::show_message(&conn, Some(GROUP), "1794000000001").unwrap();
    assert_eq!(shown["message"]["sender"], "Ada Lovelace");
    assert_eq!(shown["message"]["text"], "evicted older message from page 2");

    let complete: i64 = conn
        .query_row(
            "SELECT complete FROM backfill_state WHERE conversation_id = ?",
            [GROUP],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(complete, 1);

    let runner: SyncRunner = Arc::new(|_| Ok(json!({"messages_new": 0})));
    let handle =
        daemon::start_with_live(0, Some(SyncConfig { runner, interval: None }), false, Arc::new(live)).unwrap();
    let base = format!("http://{}", handle.addr());
    let agent = teams_cli::live::transport::agent(Duration::from_secs(5));
    let auth = bearer();
    let http_resp = agent
        .post(&format!("{base}/v1/live/backfill"))
        .header("Authorization", &auth)
        .header("Content-Type", "application/json")
        .send(json!({"conversationsOnly": true}).to_string().as_bytes())
        .unwrap();
    assert_eq!(http_resp.status().as_u16(), 200);
    let body: Value = serde_json::from_str(&http_resp.into_body().read_to_string().unwrap()).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["conversationsFetched"], 1);

    handle.shutdown();
    drop(server_handle);
}

#[test]
fn chatsvc_backfill_skip_thread_metadata_avoids_redundant_thread_fetches_for_known_chat() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let requested_urls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let urls_clone = Arc::clone(&requested_urls);

    let server_handle = thread::spawn(move || {
        for req in mock_server.incoming_requests().take(1) {
            let url = req.url().to_string();
            urls_clone.lock().unwrap().push(url);
            let body = json!({
                "messages": [
                    {
                        "id": "1795000000901",
                        "conversationid": GROUP,
                        "from": format!("https://teams.microsoft.com/v1/users/{BOB}"),
                        "imdisplayname": "Bob Builder",
                        "messagetype": "RichText/Html",
                        "content": "<p>fast live read</p>",
                        "originalarrivaltime": "2026-11-03T10:00:00.000Z",
                        "version": "1795000000901",
                        "properties": {}
                    }
                ],
                "_metadata": {}
            })
            .to_string();
            let _ = req.respond(
                tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "test-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: None,
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = LiveService::with_session(Arc::new(SessionCache::with_static_session(session)), endpoints, false);

    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();
    let res = live
        .backfill(
            ArchiveSource::Conn(&conn),
            &Principal::cli(),
            BackfillRequest {
                chat: Some("Launch crew".to_string()),
                all: false,
                since: None,
                max_pages: 2,
                page_size: 200,
                conversations_only: false,
                skip_thread_metadata: true,
            },
        )
        .unwrap();
    assert_eq!(res["ok"], true);
    assert_eq!(res["messagesFetched"], 1);
    assert_eq!(res["messagesNew"], 1);
    assert_eq!(res["conversationsFetched"], 0);

    server_handle.join().unwrap();
    let seen = requested_urls.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].contains("/messages"), "{seen:?}");
    assert!(!seen.iter().any(|u| u.contains("/threads/")), "{seen:?}");

    let (name, kind): (String, String) = conn
        .query_row("SELECT name, kind FROM conversations WHERE id = ?", [GROUP], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(name, "Launch crew");
    assert_eq!(kind, "chat");
}

#[test]
fn chatsvc_backfill_does_not_hold_sync_lock_during_http_requests() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let lock_acquired_during_http = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lock_flag = Arc::clone(&lock_acquired_during_http);

    let server_handle = thread::spawn(move || {
        for req in mock_server.incoming_requests().take(1) {
            if let Ok(guard) = teams_cli::ingest::sync::acquire_sync_lock(0.0) {
                lock_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(guard);
            }
            let body = json!({
                "messages": [
                    {
                        "id": "1795000000902",
                        "conversationid": GROUP,
                        "from": format!("https://teams.microsoft.com/v1/users/{BOB}"),
                        "imdisplayname": "Bob Builder",
                        "messagetype": "RichText/Html",
                        "content": "<p>non-blocking lock read</p>",
                        "originalarrivaltime": "2026-11-03T10:01:00.000Z",
                        "version": "1795000000902",
                        "properties": {}
                    }
                ],
                "_metadata": {}
            })
            .to_string();
            let _ = req.respond(
                tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "test-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: None,
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = LiveService::with_session(Arc::new(SessionCache::with_static_session(session)), endpoints, false);
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();

    let res = live
        .backfill(
            ArchiveSource::Conn(&conn),
            &Principal::cli(),
            BackfillRequest {
                chat: Some("Launch crew".to_string()),
                all: false,
                since: None,
                max_pages: 2,
                page_size: 200,
                conversations_only: false,
                skip_thread_metadata: true,
            },
        )
        .unwrap();
    server_handle.join().unwrap();
    assert!(
        lock_acquired_during_http.load(std::sync::atomic::Ordering::SeqCst),
        "sync lock must not be held across live HTTP requests"
    );
    assert_eq!(res["ok"], true);
    assert_eq!(res["messagesNew"], 1);
}

#[test]
fn chatsvc_backfill_skip_thread_metadata_repairs_placeholder_and_fetches_unknown_chat() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();
    let placeholder_cid = "19:placeholder-chat@thread.v2";
    let unknown_cid = "19:brand-new-chat@thread.v2";
    conn.execute(
        "INSERT INTO conversations (id, kind, name, topic, members, first_seen_at, last_seen_at)
         VALUES (?, 'chat', ?, '', '[]', 1000, 1000)",
        rusqlite::params![placeholder_cid, placeholder_cid],
    )
    .unwrap();

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let requested_urls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let urls_clone = Arc::clone(&requested_urls);

    let server_handle = thread::spawn(move || {
        for req in mock_server.incoming_requests().take(6) {
            let url = req.url().to_string();
            urls_clone.lock().unwrap().push(url.clone());
            let body = if url.contains("/members") {
                json!({ "members": [] }).to_string()
            } else if url.contains("/threads/") {
                let (cid, topic) = if url.contains("placeholder-chat") {
                    (placeholder_cid, "Repaired Group")
                } else {
                    (unknown_cid, "Brand New Group")
                };
                json!({
                    "id": cid,
                    "type": "Thread",
                    "threadProperties": { "topic": topic, "threadType": "chat" },
                    "members": []
                })
                .to_string()
            } else {
                json!({ "messages": [], "_metadata": {} }).to_string()
            };
            let _ = req.respond(
                tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "test-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: None,
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = LiveService::with_session(Arc::new(SessionCache::with_static_session(session)), endpoints, false);

    for cid in [placeholder_cid, unknown_cid] {
        let res = live
            .backfill(
                ArchiveSource::Conn(&conn),
                &Principal::cli(),
                BackfillRequest {
                    chat: Some(cid.to_string()),
                    all: false,
                    since: None,
                    max_pages: 2,
                    page_size: 200,
                    conversations_only: false,
                    skip_thread_metadata: true,
                },
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["conversationsFetched"], 1);
    }

    server_handle.join().unwrap();
    let seen = requested_urls.lock().unwrap().clone();
    assert_eq!(seen.iter().filter(|u| u.contains("/threads/")).count(), 4, "{seen:?}");

    let repaired: String = conn
        .query_row("SELECT name FROM conversations WHERE id = ?", [placeholder_cid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(repaired, "Repaired Group");

    let created: String = conn
        .query_row("SELECT name FROM conversations WHERE id = ?", [unknown_cid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(created, "Brand New Group");
}

#[test]
fn chatsvc_backfill_skip_thread_metadata_stops_paginating_at_archive_overlap() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();
    let archived_max: i64 = conn
        .query_row(
            "SELECT MAX(arrived_at) FROM messages WHERE conversation_id = ?",
            [GROUP],
            |r| r.get(0),
        )
        .unwrap();
    let newer_ms = archived_max + 60_000;
    let older_ms = archived_max - 60_000;

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let page2_url = format!("{mock_base}/api/chatsvc/amer/v1/users/ME/conversations/page2");
    let requested_urls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let urls_clone = Arc::clone(&requested_urls);

    let server_handle = thread::spawn(move || {
        for req in mock_server.incoming_requests().take(1) {
            let url = req.url().to_string();
            urls_clone.lock().unwrap().push(url);
            let body = json!({
                "messages": [
                    {
                        "id": newer_ms.to_string(),
                        "conversationid": GROUP,
                        "from": format!("https://teams.microsoft.com/v1/users/{BOB}"),
                        "imdisplayname": "Bob Builder",
                        "messagetype": "RichText/Html",
                        "content": "<p>brand new</p>",
                        "originalarrivaltime": newer_ms,
                        "version": newer_ms.to_string(),
                        "properties": {}
                    },
                    {
                        "id": older_ms.to_string(),
                        "conversationid": GROUP,
                        "from": format!("https://teams.microsoft.com/v1/users/{BOB}"),
                        "imdisplayname": "Bob Builder",
                        "messagetype": "RichText/Html",
                        "content": "<p>overlaps archive</p>",
                        "originalarrivaltime": older_ms,
                        "version": older_ms.to_string(),
                        "properties": {}
                    }
                ],
                "_metadata": { "backwardLink": page2_url }
            })
            .to_string();
            let _ = req.respond(
                tiny_http::Response::from_string(body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "test-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: None,
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = LiveService::with_session(Arc::new(SessionCache::with_static_session(session)), endpoints, false);

    let res = live
        .backfill(
            ArchiveSource::Conn(&conn),
            &Principal::cli(),
            BackfillRequest {
                chat: Some("Launch crew".to_string()),
                all: false,
                since: None,
                max_pages: 5,
                page_size: 200,
                conversations_only: false,
                skip_thread_metadata: true,
            },
        )
        .unwrap();
    server_handle.join().unwrap();
    let seen = requested_urls.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "should stop after overlapping archive: {seen:?}");
    assert_eq!(res["pages"], 1);
    assert_eq!(res["truncated"], false);
    assert_eq!(res["messagesFetched"], 2);
}

#[test]
fn watch_poll_and_daemon_sse_stream_new_and_edited_events() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();

    let filter = watch::resolve_watch_filter(&conn, Some("Launch crew"), false, false).unwrap();
    let mut cursor = watch::WatchCursor::from_conn(&conn, None).unwrap();
    assert!(watch::poll_events(&conn, &mut cursor, &filter).unwrap().is_empty());

    let new_m = msg(
        GROUP,
        "1795999000001",
        BOB,
        "<p>live watch ping</p>",
        t(0.05),
        "Bob Builder",
    );
    archive::apply_snapshot(&conn, &snapshot(vec![new_m], vec![], vec![]), None).unwrap();

    let evs = watch::poll_events(&conn, &mut cursor, &filter).unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].event, "message.new");
    assert_eq!(evs[0].data["id"], "1795999000001");
    assert_eq!(evs[0].data["text"], "live watch ping");

    let mut edited_m = msg(
        GROUP,
        "1795999000001",
        BOB,
        "<p>live watch ping edited</p>",
        t(0.05),
        "Bob Builder",
    );
    edited_m.version = 2;
    edited_m.edited_at = Some(t(0.02));
    archive::apply_snapshot(&conn, &snapshot(vec![edited_m], vec![], vec![]), None).unwrap();

    let evs2 = watch::poll_events(&conn, &mut cursor, &filter).unwrap();
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].event, "message.edit");
    assert_eq!(evs2[0].data["text"], "live watch ping edited");

    let handle = daemon::start(0, None, false).unwrap();
    let addr = handle.addr();
    let auth = bearer();
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    use std::io::Write;
    write!(
        stream,
        "GET /v1/events?since=24h&once=1&maxEvents=2 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n",
        addr.port()
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut raw = String::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        raw.push_str(&line);
        line.clear();
    }
    assert!(raw.contains("200 OK"), "{raw}");
    assert!(raw.contains("text/event-stream"), "{raw}");
    assert!(raw.contains("event: message.new"), "{raw}");
    assert!(raw.contains("data: {"), "{raw}");
    handle.shutdown();

    let (code, out, err) = teams_cmd(
        &home,
        &["watch", "--no-sync", "--since", "24h", "--count", "2", "--json"],
    );
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "{out}");
    let parsed: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed["event"], "message.new");
}

#[test]
fn new_views_recaps_reminders_threads_members_show_and_digest() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();

    let mut reply = msg(
        GROUP,
        "1795000000010",
        BOB,
        "<p>threaded reply</p>",
        t(0.5),
        "Bob Builder",
    );
    reply.thread_id = Some(MID.to_string());
    reply.parent_id = Some(MID.to_string());

    let recap_rec = RawRecord {
        source: views::RECAP.to_string(),
        key: "recap-1".to_string(),
        data: json!({
            "recapId": "recap-1",
            "data": {
                "meetingStartTime": iso_utc(t(2.0)),
                "meetingEndTime": iso_utc(t(1.0)),
                "organizerId": ADA,
                "callId": "call-recap-1",
                "shortSummary": "Aligned on v0.5 launch milestones.",
                "meetingSummary": ["Shipped backfill and SSE streaming"],
                "actionItems": [{"text": "Cut release tag", "owner": "Ada Lovelace"}],
                "topicSegmentations": [{"title": "Release readiness"}],
                "attendeesCount": 4,
                "mentionedCount": 1
            }
        }),
    };
    let reminder_rec = RawRecord {
        source: views::THREADS.to_string(),
        key: format!("{GROUP}/{MID}"),
        data: json!({
            "conversationId": GROUP,
            "replyChainId": MID,
            "reminderL1DueDate": t(-2.0) as f64
        }),
    };
    archive::apply_snapshot(
        &conn,
        &snapshot(vec![reply], vec![], vec![recap_rec, reminder_rec]),
        None,
    )
    .unwrap();

    let (code, out, err) = teams_cmd(&home, &["chat", "members", "Launch crew"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Ada Lovelace") && out.contains("Bob Builder"), "{out}");

    let (code, out, err) = teams_cmd(&home, &["msg", "show", MID]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(&format!("[id:{MID}]")) && out.contains("1 replies"),
        "{out}"
    );

    let (code, out, err) = teams_cmd(&home, &["msg", "threads", "Launch crew"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(&format!("[thread:{MID}]")) && out.contains("1 replies"),
        "{out}"
    );

    let (code, out, err) = teams_cmd(&home, &["msg", "reminders"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(MID), "{out}");

    let (code, out, err) = teams_cmd(&home, &["meetings", "--recaps"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Sprint review") && out.contains("Cut release tag"),
        "{out}"
    );

    let (code, out, err) = teams_cmd(&home, &["digest", "--since", "24h", "--json"]);
    assert_eq!(code, 0, "{err}");
    let d: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(d["counts"]["recaps"], 1);
    assert_eq!(d["counts"]["meetings"], 1);
    assert!(d["archiveFreshness"].is_object());
}

#[test]
fn ux_friction_fixes_from_agent_audit() {
    let _g = env_lock();
    let (_td, home) = home_with_archive();
    let conn = archive::connect(Some(&home.join("archive.sqlite3"))).unwrap();

    let mut att_msg = msg(
        GROUP,
        "1795000000200",
        ADA,
        "<p>See https://example.sharepoint.com/sites/eng/Shared%20Documents/very/long/path/with/lots/of/segments/report.pdf</p>",
        t(0.4),
        "Ada Lovelace",
    );
    att_msg.attachments = vec![
        Attachment {
            kind: "file".to_string(),
            name: "alpha-report.pdf".to_string(),
            url: "http://127.0.0.1:9/alpha-report.pdf".to_string(),
        },
        Attachment {
            kind: "file".to_string(),
            name: "beta-deck.pptx".to_string(),
            url: "http://127.0.0.1:9/beta-deck.pptx".to_string(),
        },
    ];
    archive::apply_snapshot(&conn, &snapshot(vec![att_msg], vec![], vec![]), None).unwrap();

    let (code, help_out, _) = teams_cmd(&home, &["--help"]);
    assert_eq!(code, 0);
    assert!(help_out.contains("teams docs"), "{help_out}");

    let (code, out, err) = teams_cmd(&home, &["msg", "list", "Launch crew", "-n", "3", "--compact"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("[id:1795000000200]"), "{out}");
    assert!(out.contains("…"), "{out}");

    let (code, out, err) = teams_cmd(&home, &["chats", "-n", "5"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Launch crew"), "{out}");

    let (code, out, err) = teams_cmd(&home, &["messages", "Launch crew", "-n", "2"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Launch crew"), "{out}");

    let (code, out, err) = teams_cmd(&home, &["search", "--from", "Bob", "*", "--full"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("ping from bob") && out.contains("[id:1795000000100]"),
        "{out}"
    );

    let (code, out, err) = teams_cmd(&home, &["file", "list", GROUP]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("alpha-report.pdf") && out.contains("[msg:1795000000200]"),
        "{out}"
    );
    assert!(err.contains("as --chat"), "{err}");

    let (code, out, err) = teams_cmd(&home, &["file", "list", "--grep", "beta"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("beta-deck.pptx"), "{out}");

    let resolved_one = fetch::resolve_attachments_opts(
        &conn,
        Some("beta"),
        Some("Launch crew"),
        Some("1795000000200"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(resolved_one.len(), 1);
    assert_eq!(resolved_one[0].name.as_deref(), Some("beta-deck.pptx"));

    let resolved_all =
        fetch::resolve_attachments_opts(&conn, None, Some("Launch crew"), Some("1795000000200"), None, true).unwrap();
    assert_eq!(resolved_all.len(), 2);

    let (code, _, err) = teams_cmd(&home, &["people", "Ada Lovelaz"]);
    assert_eq!(code, 2);
    assert!(err.contains("Did you mean: Ada Lovelace"), "{err}");

    let now = timeutil::local_now();
    let parsed_hm = timeutil::parse_when_at(Some("3:50"), false, &now).unwrap();
    assert!(parsed_hm.is_some());
    let parsed_hms = timeutil::parse_when_at(Some("14:30:05"), false, &now).unwrap();
    assert!(parsed_hms.is_some());

    assert_eq!(compose::normalize_reaction_key("🤖").unwrap(), "1f916");
    assert_eq!(compose::normalize_reaction_key("👍").unwrap(), "like");

    let (code, out, err) = teams_cmd(&home, &["archive", "repair-people", "--json"]);
    assert_eq!(code, 0, "{err}");
    let rep: Value = serde_json::from_str(&out).unwrap();
    assert!(rep.get("peopleRepaired").is_some());

    let http_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let http_addr = http_server.server_addr().to_ip().unwrap();
    let url = format!("http://{http_addr}/shot.jpg");
    let srv = thread::spawn(move || {
        if let Ok(req) = http_server.recv() {
            let _ = req.respond(
                tiny_http::Response::from_data(vec![1u8, 2, 3, 4])
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "image/jpeg").unwrap())
                    .with_header(tiny_http::Header::from_bytes("Content-Length", "4").unwrap()),
            );
        }
    });
    let (code, out, err) = teams_cmd(&home, &["file", "fetch", &url, "--dry-run", "--json"]);
    assert_eq!(code, 0, "{err}");
    let dr: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(dr["dryRun"], true);
    assert_eq!(dr["sizeBytes"], 4);
    assert_eq!(dr["contentType"], "image/jpeg");
    let _ = srv.join();
    let _ = params![1];
}

#[test]
fn session_display_name_falls_back_to_authtoken_jwt() {
    use base64::Engine;
    use teams_cli::live::cookies::Cookie;
    use teams_cli::live::session::extract_session_from_cookies;

    let encode_jwt = |payload: Value| -> String {
        let h = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("{h}.{p}.sig")
    };

    let skype_jwt = encode_jwt(json!({
        "rgn": "amer",
        "exp": 4_000_000_000i64,
        "skypeid": "orgid:me-oid"
    }));
    let bearer_jwt = encode_jwt(json!({
        "aud": "https://api.spaces.skype.com",
        "exp": 4_000_000_000i64,
        "name": "Ada Lovelace"
    }));
    let cookies = vec![
        Cookie {
            host_key: ".asm.skype.com".to_string(),
            name: "skypetoken_asm".to_string(),
            value: skype_jwt,
            path: "/".to_string(),
            expires_utc: 0,
            partitioned: false,
        },
        Cookie {
            host_key: ".asyncgw.teams.microsoft.com".to_string(),
            name: "authtoken_asm".to_string(),
            value: "opaque-non-jwt-token".to_string(),
            path: "/".to_string(),
            expires_utc: 0,
            partitioned: false,
        },
        Cookie {
            host_key: "teams.microsoft.com".to_string(),
            name: "authtoken".to_string(),
            value: format!("Bearer={bearer_jwt}&Origin=https://teams.microsoft.com"),
            path: "/".to_string(),
            expires_utc: 0,
            partitioned: false,
        },
    ];
    let sess = extract_session_from_cookies(&cookies, 1_700_000_000.0);
    assert_eq!(
        sess.skypetoken.as_ref().map(|t| t.display_name.as_str()),
        Some("Ada Lovelace")
    );
}

#[test]
fn live_hydrate_fills_channel_members_people_and_calendar_via_api_and_daemon() {
    use teams_cli::live::session::TeamsBearerToken;

    let _g = env_lock();
    let (_td, _home) = home_with_archive();
    let conn = archive::connect(None).unwrap();

    let team_id = "19:team-eng@thread.skype";
    let chan_id = "19:chan-ops@thread.tacv2";
    let new_mri = "8:orgid:00000000-0000-0000-0000-000000000099";
    let departed_mri = "8:orgid:00000000-0000-0000-0000-000000000077";

    let mut snap = snapshot(
        vec![],
        vec![
            Conversation {
                id: team_id.to_string(),
                kind: "team".to_string(),
                name: "General".to_string(),
                name_is_fallback: false,
                topic: "General".to_string(),
                team_id: Some(team_id.to_string()),
                members: vec![],
                last_message_at: Some(1_795_000_000_000),
                raw: json!({}),
            },
            Conversation {
                id: chan_id.to_string(),
                kind: "channel".to_string(),
                name: "Engineering > Ops".to_string(),
                name_is_fallback: false,
                topic: "Ops".to_string(),
                team_id: Some(team_id.to_string()),
                members: vec![],
                last_message_at: Some(1_795_000_000_000),
                raw: json!({}),
            },
        ],
        vec![],
    );
    snap.people.insert(
        departed_mri.to_string(),
        Person {
            mri: departed_mri.to_string(),
            name: "Grace Hopper".to_string(),
            email: "grace@example.com".to_string(),
            job_title: "Rear Admiral".to_string(),
            department: "Navy".to_string(),
            kind: "aduser".to_string(),
            departed: false,
            raw: json!({}),
        },
    );
    snap.records.push(RawRecord {
        source: "meeting-recap-manager/meeting-recap-catchup".to_string(),
        key: "empty-stub".to_string(),
        data: json!({
            "recapId": "empty-stub",
            "data": {
                "meetingStartTime": "",
                "shortSummary": "",
                "meetingSummary": [],
                "actionItems": [],
                "topicSegmentations": [],
                "insightProcessingResults": {"meetingSummary": "NoProcessingResult"}
            },
            "syncTimeUtc": 1_795_108_902_486i64
        }),
    });
    snap.records.push(RawRecord {
        source: "replychain-metadata-manager/replychainmetadata".to_string(),
        key: format!("{GROUP}/1795000000003"),
        data: json!({
            "conversationId": GROUP,
            "replyChainId": "1795000000003",
            "reminderL1DueDate": 1_795_600_000_000i64
        }),
    });
    snap.records.push(RawRecord {
        source: "streams-replychain-manager/reminders".to_string(),
        key: "48:reminders/999".to_string(),
        data: json!({
            "conversationId": "48:reminders",
            "replyChainId": "999",
            "messageMap": {
                "k1": {
                    "id": "999",
                    "originalArrivalTime": 1_795_700_000_000i64,
                    "properties": {
                        "activity": {
                            "sourceThreadId": GROUP,
                            "sourceMessageId": "1795000000002",
                            "reminderDueDate": 1_795_700_000_000i64
                        }
                    }
                }
            }
        }),
    });
    archive::apply_snapshot(&conn, &snap, None).unwrap();

    let recaps_res = views::recaps(&conn, None, None, None, 20).unwrap();
    assert_eq!(recaps_res["matched"], 0, "empty stub recaps should be filtered out");

    let rem_res = views::reminders(&conn, 20).unwrap();
    assert_eq!(
        rem_res["matched"], 2,
        "reminders from both metadata and stream should appear"
    );

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{addr}");
    let srv = thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let url = req.url().to_string();
            let mut body_in = String::new();
            let _ = req.as_reader().read_to_string(&mut body_in);
            let resp_body = if url.contains("/threads/") && url.contains("/members") {
                json!({
                    "totalMemberCount": 3,
                    "members": [
                        {"id": ME, "role": "User"},
                        {"id": ADA, "role": "Admin"},
                        {"id": new_mri, "role": "User"}
                    ]
                })
                .to_string()
            } else if url.contains("/threads/") {
                json!({
                    "id": chan_id,
                    "type": "Thread",
                    "properties": {
                        "topic": "Ops",
                        "threadType": "topic",
                        "spaceId": team_id
                    },
                    "members": [{"id": ME, "role": "User"}]
                })
                .to_string()
            } else if url.contains("/fetchShortProfile") && url.contains("isMailAddress=true") {
                json!({
                    "value": [{
                        "mri": "8:orgid:00000000-0000-0000-0000-000000000088",
                        "displayName": "Linus Torvalds",
                        "email": "linus@example.com",
                        "jobTitle": "Creator",
                        "department": "Kernel",
                        "type": "ADUser"
                    }]
                })
                .to_string()
            } else if url.contains("/fetchShortProfile") {
                let mut vals = Vec::new();
                if body_in.contains(new_mri) {
                    vals.push(json!({
                        "mri": new_mri,
                        "displayName": "Alan Turing",
                        "email": "alan@example.com",
                        "jobTitle": "Mathematician",
                        "department": "Crypto",
                        "type": "ADUser"
                    }));
                }
                if body_in.contains(departed_mri) {
                    vals.push(json!({
                        "mri": departed_mri,
                        "displayName": "Unknown User",
                        "isDeleted": true,
                        "type": "ADUser"
                    }));
                }
                json!({ "value": vals }).to_string()
            } else if url.contains("/calendarEvents") {
                json!({
                    "value": [{
                        "objectId": "cal-mt-1",
                        "subject": "Architecture Review",
                        "startTime": "2026-12-08T15:00:00Z",
                        "endTime": "2026-12-08T16:00:00Z",
                        "organizerName": "Ada Lovelace",
                        "organizerAddress": "ada@example.com",
                        "isOnlineMeeting": true,
                        "attendees": []
                    }]
                })
                .to_string()
            } else {
                json!({}).to_string()
            };
            let _ = req.respond(
                tiny_http::Response::from_string(resp_body)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap()),
            );
        }
    });

    let session = TeamsSession {
        skypetoken: Some(SkypeToken {
            token: "tok".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: Some(TeamsBearerToken {
            token: "bearer".to_string(),
            expires_at: 4_000_000_000.0,
        }),
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let live = Arc::new(LiveService::with_session(
        Arc::new(SessionCache::with_static_session(session)),
        ServiceEndpoints {
            chatsvc_base: mock_base,
            ..Default::default()
        },
        false,
    ));

    let res = live.hydrate_thread_metadata(&Principal::cli(), chan_id).unwrap();
    assert_eq!(res["membersFetched"], 3);
    assert_eq!(res["peopleHydrated"], 1);

    let members_view = api::chat_members(&conn, chan_id).unwrap();
    assert_eq!(members_view["chat"]["name"], "Engineering > Ops");
    assert_eq!(members_view["total"], 3);
    assert!(
        members_view["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "Alan Turing" && m["email"] == "alan@example.com")
    );

    let people_res = live
        .hydrate_people(
            &Principal::cli(),
            &["linus@example.com".to_string(), "Grace Hopper".to_string()],
            false,
        )
        .unwrap();
    assert_eq!(people_res["hydrated"], 2);
    let linus = api::person(&conn, "linus@example.com", 5).unwrap();
    assert_eq!(linus["person"]["name"], "Linus Torvalds");
    let grace = api::person(&conn, departed_mri, 5).unwrap();
    assert_eq!(grace["person"]["name"], "Grace Hopper");
    assert_eq!(grace["person"]["departed"], true);

    let cal_res = live
        .hydrate_calendar(&Principal::cli(), Some("2026-12-01"), Some("2026-12-15"))
        .unwrap();
    assert_eq!(cal_res["eventsFetched"], 1);
    let mtgs = views::meetings(&conn, Some("2026-12-01"), Some("2026-12-15"), None, 20).unwrap();
    assert!(
        mtgs["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["subject"] == "Architecture Review")
    );

    let read_tok = daemon::create_named_token("ro", None, &[Scope::Read], None).unwrap();
    let sync_tok = daemon::create_named_token("syncer", None, &[Scope::Read, Scope::Sync], None).unwrap();
    let handle = daemon::start_with_live(0, None, false, live).unwrap();
    let base = format!("http://{}", handle.addr());

    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let r_forbidden = agent
        .post(&format!("{base}/v1/live/hydrate"))
        .header(
            "Authorization",
            &format!("Bearer {}", read_tok["token"].as_str().unwrap()),
        )
        .header("Content-Type", "application/json")
        .send(r#"{"calendar":true}"#)
        .unwrap();
    assert_eq!(r_forbidden.status().as_u16(), 403);

    let mut r_ok = agent
        .post(&format!("{base}/v1/live/hydrate"))
        .header(
            "Authorization",
            &format!("Bearer {}", sync_tok["token"].as_str().unwrap()),
        )
        .header("Content-Type", "application/json")
        .send(r#"{"chat":"Ops","calendar":true,"people":["linus@example.com"]}"#)
        .unwrap();
    let st_ok = r_ok.status().as_u16();
    let body_ok = r_ok.body_mut().read_to_string().unwrap();
    assert_eq!(st_ok, 200, "{body_ok}");
    let v: Value = serde_json::from_str(&body_ok).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["chat"]["membersFetched"], 3);
    assert_eq!(v["calendar"]["eventsFetched"], 1);
    assert_eq!(v["people"]["hydrated"], 1);

    handle.shutdown();
    drop(srv);
}
