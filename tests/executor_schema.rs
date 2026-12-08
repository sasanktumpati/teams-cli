mod common;

use common::*;
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use teams_cli::daemon::{self, SyncConfig, SyncRunner};
use teams_cli::live::service::LiveService;
use teams_cli::live::session::{SessionCache, SkypeToken, TeamsBearerToken, TeamsSession};
use teams_cli::live::transport::ServiceEndpoints;

#[test]
fn executor_app_schemas_validate_against_daemon() {
    let executor_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("executor-app");
    if !executor_dir.join("node_modules/apps").is_dir() {
        eprintln!("skipping executor_schema test: executor-app/node_modules/apps not installed");
        return;
    }
    if Command::new("bun").arg("--version").output().is_err() {
        eprintln!("skipping executor_schema test: bun not on PATH");
        return;
    }

    let _g = env_lock();
    let (_td, _home) = home_with_archive();

    let mock_server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let mock_addr = mock_server.server_addr().to_ip().unwrap();
    let mock_base = format!("http://{mock_addr}");
    let mock_thread = thread::spawn(move || {
        for req in mock_server.incoming_requests() {
            let url = req.url().to_string();
            let body = if url.contains("/fetchShortProfile") {
                json!({
                    "value": [{
                        "mri": ADA,
                        "displayName": "Ada Lovelace",
                        "email": "ada@example.com",
                        "jobTitle": "Principal Engineer",
                        "department": "R&D",
                        "type": "ADUser"
                    }]
                })
                .to_string()
            } else if url.contains("/calendarEvents") {
                json!({
                    "value": [{
                        "objectId": "cal-live-1",
                        "subject": "Live Sync",
                        "startTime": "2026-12-08T10:00:00Z",
                        "endTime": "2026-12-08T10:30:00Z",
                        "organizerName": "Ada Lovelace",
                        "organizerAddress": "ada@example.com",
                        "isOnlineMeeting": true,
                        "attendees": []
                    }]
                })
                .to_string()
            } else if url.contains("/members") {
                json!({
                    "totalMemberCount": 2,
                    "members": [{"id": ADA}, {"id": ME}]
                })
                .to_string()
            } else if url.contains("/threads/") {
                json!({
                    "id": GROUP,
                    "type": "Thread",
                    "properties": {"topic": "Launch crew", "threadType": "chat"},
                    "members": [{"id": ADA}, {"id": ME}]
                })
                .to_string()
            } else {
                json!({
                    "messages": [],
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
            token: "test-skype-token".to_string(),
            region: "amer".to_string(),
            expires_at: 4_000_000_000.0,
            skype_id: ME.to_string(),
            display_name: "Me Myself".to_string(),
        }),
        bearer: Some(TeamsBearerToken {
            token: "test-bearer-token".to_string(),
            expires_at: 4_000_000_000.0,
        }),
        sharepoint: None,
        loaded_at: Instant::now(),
        expired_skypetoken_seen: false,
    };
    let endpoints = ServiceEndpoints {
        chatsvc_base: mock_base,
        ..Default::default()
    };
    let live = Arc::new(LiveService::with_session(
        Arc::new(SessionCache::with_static_session(session)),
        endpoints,
        false,
    ));
    let runner: SyncRunner = Arc::new(|_| Ok(json!({"messages_new": 0})));
    let handle = daemon::start_with_live(0, Some(SyncConfig { runner, interval: None }), false, live).unwrap();
    let url = format!("http://{}", handle.addr());

    let out = Command::new("bun")
        .args(["test", "executor_schema.test.ts"])
        .current_dir(&executor_dir)
        .env("TEAMS_URL", &url)
        .env("TEAMS_TOKEN", api_token())
        .output()
        .unwrap();

    handle.shutdown();
    drop(mock_thread);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(" skip") && stderr.contains("1 pass"),
        "executor schema test did not run:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "bun test executor_schema.test.ts failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
