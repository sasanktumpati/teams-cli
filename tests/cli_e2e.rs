mod common;

use clap::CommandFactory;
use common::*;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

struct Out {
    code: i32,
    out: String,
    err: String,
}

fn teams(home: &Path, args: &[&str]) -> Out {
    teams_env(home, args, &[])
}

fn teams_env(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Out {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_teams"));
    cmd.args(args)
        .env("TEAMS_CLI_HOME", home)
        .env_remove("TEAMS_CLI_CALLER")
        .env_remove("CURSOR_AGENT")
        .env_remove("CURSOR_CONVERSATION_ID")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_AGENT_SDK_VERSION")
        .env_remove("CODEX_CI")
        .env_remove("CODEX_SANDBOX")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("OPENCODE")
        .env_remove("AIDER")
        .env_remove("GEMINI_CLI")
        .env_remove("GROK_AGENT")
        .env_remove("T3_THREAD_ID")
        .env_remove("TEAMS_CLI_GRAPH_AUTH_BASE")
        .env_remove("TEAMS_CLI_GRAPH_API_BASE")
        .env_remove("TEAMS_CLI_TRACE")
        .env_remove("TEAMS_CLI_ENABLE_WRITES")
        .env_remove("TEAMS_CLI_WRITE_ALLOWLIST")
        .env("TEAMS_CLI_PORT", "1")
        .env("TEAMS_CLI_SOURCE", home.join("no-teams-cache"))
        .env("HOME", home)
        .env("TZ", "UTC");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let o = cmd.output().unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        out: String::from_utf8(o.stdout).unwrap(),
        err: String::from_utf8(o.stderr).unwrap(),
    }
}

fn teams_json(home: &Path, args: &[&str]) -> Value {
    let mut a = args.to_vec();
    a.push("--json");
    let o = teams(home, &a);
    assert_eq!(o.code, 0, "{args:?}: {}", o.err);
    serde_json::from_str(&o.out).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", o.out))
}

fn home() -> (tempfile::TempDir, std::path::PathBuf) {
    let _g = env_lock();
    home_with_archive()
}

#[test]
fn stats_are_opt_in_and_count_parse_failures_separately() {
    let (_td, h) = home();
    let path = h.join("stats.sqlite3");
    let args = ["file", "fetch", "--private-option"];
    let before = teams(&h, &args);
    assert_eq!(before.code, 2);
    assert_eq!(teams_json(&h, &["stats"])["mode"], "off");
    assert!(!path.exists());
    assert_eq!(teams_json(&h, &["stats", "on"])["mode"], "on");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let agent = [("TEAMS_CLI_CALLER", "agent")];
    for _ in 0..2 {
        let after = teams_env(&h, &args, &agent);
        assert_eq!(after.code, before.code);
        assert_eq!(after.err, before.err);
    }
    assert_eq!(teams_env(&h, &["msg", "show"], &agent).code, 2);
    assert_eq!(teams(&h, &["file", "made-up-subcommand"]).code, 2);
    assert_eq!(teams(&h, &["search", "private-query", "--json"]).code, 0);
    assert_eq!(teams_env(&h, &["docs"], &[("TEAMS_CLI_CALLER", "human")]).code, 0);
    assert_eq!(teams_env(&h, &["docs"], &[("TEAMS_CLI_CALLER", "internal")]).code, 0);
    assert_eq!(teams(&h, &["--help"]).code, 0);
    assert_eq!(teams(&h, &["--version"]).code, 0);
    let report = teams_json(&h, &["stats", "--since", "7d", "--raw"]);
    assert_eq!(report["calls"], 6, "{report}");
    assert_eq!(report["errors"], 4);
    assert_eq!(report["usageErrors"], 4);
    assert_eq!(report["recent"], serde_json::json!([]));
    let rows = report["commands"].as_array().unwrap();
    assert_eq!(rows[0]["command"], "file fetch");
    assert_eq!(rows[0]["caller"], "agent");
    assert_eq!(rows[0]["outcomes"]["unknown_flag"], 2);
    assert_eq!(rows[0]["errorRatePct"], 100.0);
    assert!(rows.iter().any(|r| r["caller"] == "human" && r["command"] == "docs"));
    assert!(rows.iter().any(|r| r["outcomes"]["missing_argument"] == 1));
    assert!(rows.iter().any(|r| r["outcomes"]["unknown_subcommand"] == 1));
    assert_eq!(teams_json(&h, &["stats", "--errors"])["calls"], 4);
    assert_eq!(teams_json(&h, &["stats", "--since", "2099-01-01"])["calls"], 0);
    assert_eq!(teams(&h, &["stats", "--since", "0d"]).code, 2);
    let bytes = std::fs::read(&path).unwrap();
    for needle in ["private-option", "private-query", "made-up-subcommand"] {
        assert!(!bytes.windows(needle.len()).any(|b| b == needle.as_bytes()));
    }
}

#[test]
fn raw_stats_require_explicit_capture_and_display() {
    let (_td, h) = home();
    assert_eq!(teams_json(&h, &["stats", "on", "--raw"])["mode"], "raw");
    let args = ["search", "two words", "--json"];
    assert_eq!(teams(&h, &args).code, 0);
    assert_eq!(teams(&h, &["search", "--typo=test"]).code, 2);
    assert_eq!(teams(&h, &["token", "invalid", "sensitive"]).code, 2);
    assert_eq!(teams(&h, &["search", "https://example.org/private", "--json"]).code, 0);
    let counts = teams_json(&h, &["stats"]);
    assert_eq!(counts["calls"], 4);
    assert!(counts.get("recent").is_none());
    assert!(!counts.to_string().contains("two words"));
    let history = teams_json(&h, &["stats", "--raw"]);
    assert_eq!(history["recent"].as_array().unwrap().len(), 2, "{history}");
    assert_eq!(
        history["recent"][1]["argv"],
        serde_json::json!(["teams", "search", "two words", "--json"])
    );
    let errors = teams_json(&h, &["stats", "--errors", "--raw"]);
    assert_eq!(errors["recent"].as_array().unwrap().len(), 1);
    assert_eq!(errors["recent"][0]["argv"][2], "--typo=test");
    assert_eq!(teams(&h, &["stats", "on"]).code, 0);
    assert_eq!(teams(&h, &["docs"]).code, 0);
    assert_eq!(teams(&h, &["stats", "off"]).code, 0);
    assert_eq!(teams(&h, &["docs"]).code, 0);
    let stopped = teams_json(&h, &["stats", "--raw"]);
    assert_eq!(stopped["calls"], 5);
    assert_eq!(stopped["recent"], history["recent"]);
    assert_eq!(teams(&h, &["stats", "reset"]).code, 0);
    let reset = teams_json(&h, &["stats", "--raw"]);
    assert_eq!(reset["calls"], 0);
    assert_eq!(reset["mode"], "off");
    assert_eq!(reset["recent"], serde_json::json!([]));
}

#[test]
fn stats_auto_detect_agent_markers_and_respect_caller_override() {
    let (_td, h) = home();
    assert_eq!(teams_json(&h, &["stats", "on"])["mode"], "on");
    assert_eq!(teams_env(&h, &["docs"], &[("CURSOR_AGENT", "1")]).code, 0);
    assert_eq!(teams_env(&h, &["docs"], &[("CLAUDECODE", "1")]).code, 0);
    assert_eq!(teams_env(&h, &["docs"], &[("CODEX_THREAD_ID", "thread-1")]).code, 0);
    assert_eq!(
        teams_env(&h, &["docs"], &[("CURSOR_AGENT", "1"), ("TEAMS_CLI_CALLER", "human")]).code,
        0
    );
    assert_eq!(teams(&h, &["docs"]).code, 0);

    let report = teams_json(&h, &["stats"]);
    let rows = report["commands"].as_array().unwrap();
    assert!(
        rows.iter().any(|r| r["caller"] == "agent" && r["calls"] == 3),
        "{report}"
    );
    assert!(
        rows.iter().any(|r| r["caller"] == "human" && r["calls"] == 1),
        "{report}"
    );
    assert!(
        rows.iter().any(|r| r["caller"] == "unknown" && r["calls"] == 1),
        "{report}"
    );
}

#[test]
fn people_lookup_and_fuzzy_suggestions_handle_word_order_and_typos() {
    let (_td, h) = home();
    let reversed = teams_json(&h, &["people", "Lovelace", "Ada"]);
    assert_eq!(reversed["person"]["id"], ADA);

    let grep_reversed = teams_json(&h, &["people", "--grep", "Lovelace Ada"]);
    let people = grep_reversed["people"].as_array().unwrap();
    assert_eq!(people.len(), 1);
    assert_eq!(people[0]["id"], ADA);

    let typo = teams(&h, &["people", "Lovlace"]);
    assert_eq!(typo.code, 2);
    assert!(typo.err.contains("Did you mean: Ada Lovelace"), "{}", typo.err);
    assert!(!typo.err.contains("\"suggestions\""), "{}", typo.err);

    let conn = teams_cli::storage::archive::connect_readonly(Some(&h.join("archive.sqlite3"))).unwrap();
    let api_err = teams_cli::query::api::person(&conn, "Lovlace", 10).unwrap_err();
    assert_eq!(api_err.status, 404);
    assert_eq!(api_err.code, "person_not_found");
    let details = api_err.details.expect("structured suggestions");
    assert_eq!(details["suggestions"][0]["name"], "Ada Lovelace");
    assert_eq!(details["suggestions"][0]["email"], "ada@corp.test");
}

#[test]
fn intuitive_subcommand_aliases_work() {
    let (_td, h) = home();
    let read = teams_json(&h, &["msg", "read", "Launch crew", "-n", "2"]);
    assert_eq!(read["chat"]["name"], "Launch crew");
    let via_flag = teams_json(&h, &["message", "list", "--chat", "Launch crew", "-n", "2"]);
    assert_eq!(via_flag["chat"]["name"], "Launch crew");
    assert_eq!(
        teams(&h, &["message", "list", "Launch crew", "--chat", "Launch crew"]).code,
        2
    );
    for flag in ["--search", "--query", "--filter"] {
        let chats = teams_json(&h, &["chat", "list", flag, "Launch"]);
        assert_eq!(chats["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chats["chats"][0]["name"], "Launch crew");
        let people = teams_json(&h, &["people", flag, "Ada"]);
        assert_eq!(people["people"].as_array().unwrap().len(), 1);
        assert_eq!(people["people"][0]["name"], "Ada Lovelace");
        let files = teams_json(&h, &["file", "list", flag, "deck"]);
        assert!(files["attachments"].is_array());
        let meetings = teams_json(&h, &["meetings", flag, "sync"]);
        assert!(meetings["meetings"].is_array());
    }
    assert_eq!(teams(&h, &["file", "download", "--help"]).code, 0);
    assert_eq!(teams(&h, &["presence", "check", "--help"]).code, 0);
    assert_eq!(teams(&h, &["presence", "ooo", "--help"]).code, 0);
    assert_eq!(teams(&h, &["presence", "out-of-office", "--help"]).code, 0);
}

#[test]
fn doctor_check_failure_is_recorded_as_check_failed_not_runtime_error() {
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    assert_eq!(teams(h, &["stats", "on"]).code, 0);
    let doc = teams(h, &["doctor", "--json"]);
    assert_eq!(doc.code, 1);
    let stats = teams_json(h, &["stats"]);
    let row = stats["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["command"] == "doctor")
        .expect("doctor row in stats");
    assert_eq!(row["outcomes"]["check_failed"], 1);
    assert!(row["outcomes"].get("runtime_error").is_none());
    assert_eq!(row["usageErrors"], 0);
    assert_eq!(stats["usageErrors"], 0);
}

#[test]
fn raw_stats_rotate_without_losing_counts_and_reject_symlinks() {
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    let db_path = h.join("stats.sqlite3");
    assert_eq!(teams(h, &["stats", "on", "--raw"]).code, 0);
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "WITH RECURSIVE rows(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<100)
         INSERT INTO recent(day,caller,outcome,argv)
         SELECT '2000-01-01','agent','ok',json_array('teams',i) FROM rows;",
    )
    .unwrap();
    drop(db);
    assert_eq!(teams(h, &["docs"]).code, 0);
    let report = teams_json(h, &["stats", "--raw"]);
    assert_eq!(report["calls"], 1);
    let history = report["recent"].as_array().unwrap();
    assert_eq!(history.len(), 100);
    assert_eq!(history[0]["argv"][1], "docs");
    assert_eq!(history[99]["argv"][1], 2);
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(db_path, other.path().join("stats.sqlite3")).unwrap();
    assert_eq!(teams(other.path(), &["stats", "reset"]).code, 1);
    assert_eq!(teams(other.path(), &["docs"]).code, 0);
    assert_eq!(teams_json(h, &["stats"])["calls"], 1);
}

#[test]
fn raw_stats_retain_recent_errors_across_many_ok_calls() {
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    let db_path = h.join("stats.sqlite3");
    assert_eq!(teams(h, &["stats", "on", "--raw"]).code, 0);
    assert_eq!(teams(h, &["search", "--typo-flag"]).code, 2);
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "WITH RECURSIVE rows(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<100)
         INSERT INTO recent(day,caller,outcome,argv)
         SELECT '2099-01-01','agent','ok',json_array('teams','docs',i) FROM rows;",
    )
    .unwrap();
    drop(db);
    assert_eq!(teams(h, &["docs"]).code, 0);
    let all_recent = teams_json(h, &["stats", "--raw"]);
    assert_eq!(all_recent["recent"].as_array().unwrap().len(), 100);
    let err_recent = teams_json(h, &["stats", "--errors", "--raw"]);
    let errs = err_recent["recent"].as_array().unwrap();
    assert_eq!(errs.len(), 1, "{err_recent}");
    assert_eq!(errs[0]["outcome"], "unknown_flag");
    assert_eq!(errs[0]["argv"][2], "--typo-flag");
}

#[test]
fn docs_lists_every_command_and_flag() {
    let td = tempfile::tempdir().unwrap();
    let o = teams(td.path(), &["docs"]);
    assert_eq!(o.code, 0);
    let text = o.out;
    let cmd = teams_cli::cli::Cli::command();
    for sub in cmd.get_subcommands() {
        let name = sub.get_name();
        if name == "docs" || name == "help" || sub.is_hide_set() {
            continue;
        }
        assert!(
            text.contains(&format!("teams {name} "))
                || text.contains(&format!("teams {name}|"))
                || text.contains(&format!("teams {name}\n")),
            "{name}"
        );
        let mut subs: Vec<&clap::Command> = vec![sub];
        subs.extend(sub.get_subcommands());
        for s in subs {
            for arg in s.get_arguments() {
                if let Some(long) = arg.get_long() {
                    if long == "help" || arg.is_hide_set() {
                        continue;
                    }
                    assert!(text.contains(&format!("--{long}")), "{name}: --{long}");
                }
            }
        }
    }
    for route in [
        "inbox",
        "mentions",
        "calls",
        "meetings",
        "saved",
        "pinned",
        "person",
        "around",
        "countOnly",
        "fetch",
        "send",
        "/v1/live/messages",
        "/v1/live/chats",
        "/v1/live/presence",
    ] {
        assert!(text.contains(route), "{route}");
    }
    assert!(text.contains("TEAMS_CLI_ENABLE_WRITES"));
    assert!(text.len() < 12000, "stays a concise single-page reference");
}

#[test]
fn messages_around_without_chat() {
    let (_td, h) = home();
    let o = teams(&h, &["msg", "list", "--around", MID, "--context", "1"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.contains("Launch crew"));
    assert!(o.out.contains("# earlier messages exist") && o.out.contains("# later messages exist"));
    assert_eq!(o.out.lines().filter(|l| l.starts_with(">>> ")).count(), 1);
    assert!(o.out.contains("group note 3"));
    let r = teams_json(
        &h,
        &[
            "message",
            "list",
            "--around",
            &format!("{GROUP}/{MID}"),
            "--context",
            "1",
        ],
    );
    assert_eq!(r["aroundMessageId"], MID);
    assert_eq!(r["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn messages_needs_chat_or_around() {
    let (_td, h) = home();
    let o = teams(&h, &["msg", "list"]);
    assert_eq!(o.code, 2);
    assert!(o.err.contains("chat is required"), "{}", o.err);
}

#[test]
fn chats_member() {
    let (_td, h) = home();
    let r = teams_json(&h, &["chat", "list", "--member", "bob@corp.test"]);
    let ids: Vec<&str> = r["chats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![DM_BOB]);
    assert_eq!(r["memberMatches"][0]["id"], BOB);
    let o = teams(&h, &["chat", "list", "--member", "o"]);
    assert_eq!(o.code, 0);
    assert!(o.err.contains("matched") && o.err.contains("people"), "{}", o.err);
}

#[test]
fn search_count_and_history() {
    let (_td, h) = home();
    let o = teams(&h, &["search", "group", "--count"]);
    assert_eq!((o.code, o.out.trim()), (0, "6"));
    let r = teams_json(&h, &["search", "group", "--count"]);
    assert_eq!((r["countOnly"].as_bool(), r["matched"].as_i64()), (Some(true), Some(6)));

    let excl = teams_json(&h, &["search", "group -2", "--count"]);
    assert_eq!(excl["matched"].as_i64(), Some(5));
    let lead_excl = teams(&h, &["search", "--json", "--count", "--", "-2", "group"]);
    assert_eq!(lead_excl.code, 0, "{}", lead_excl.err);
    assert_eq!(
        serde_json::from_str::<Value>(&lead_excl.out).unwrap()["matched"].as_i64(),
        Some(5)
    );

    assert!(teams(&h, &["search", "budget"]).out.contains("0 of 0"));
    let o = teams(&h, &["search", "budget", "--history"]);
    assert_eq!(o.code, 0);
    assert!(o.out.contains("(matched earlier version)") && o.out.contains("earlier version"));
    assert!(o.out.contains("budget draft v1") && o.out.contains("final numbers"));
}

#[test]
fn missing_history_suggests_live_backfill_only_in_text() {
    let (_td, h) = home();
    let queries: &[(&[&str], &str)] = &[
        (&["search", "samplebundle"], "results"),
        (&["file", "list", "samplebundle.zip"], "attachments"),
        (
            &["msg", "list", GROUP, "--since", "2001-01-01", "--until", "2001-01-02"],
            "messages",
        ),
    ];
    for &(args, field) in queries {
        let o = teams(&h, args);
        assert_eq!(o.code, 0, "{}", o.err);
        assert!(
            o.err.contains("local archive") && o.err.contains("teams chat backfill <chat> --since <date>"),
            "{}",
            o.err
        );
        let json = teams(&h, &[args, &["--json"]].concat());
        assert_eq!(json.code, 0, "{}", json.err);
        assert!(json.err.is_empty(), "{}", json.err);
        let result: Value = serde_json::from_str(&json.out).unwrap();
        assert_eq!(result["matched"], 0);
        assert_eq!(result["truncated"], false);
        assert!(result[field].as_array().unwrap().is_empty());
        assert!(!json.out.contains("backfill"));
    }
    let count = teams(&h, &["search", "samplebundle", "--count"]);
    assert_eq!(count.out.trim(), "0");
    let missing = teams(&h, &["file", "fetch", "--message", "978307200000", "--dry-run"]);
    assert_eq!(missing.code, 1);
    assert!(missing.err.contains("teams chat backfill"), "{}", missing.err);

    let mut historical = msg(GROUP, "978307200000", ADA, "samplebundle", 978_307_200_000, "Ada");
    historical.attachments.push(teams_cli::ingest::extract::Attachment {
        kind: "file".into(),
        name: "samplebundle.zip".into(),
        url: "https://example.invalid/samplebundle.zip".into(),
    });
    let conn = teams_cli::storage::archive::connect(Some(&h.join("archive.sqlite3"))).unwrap();
    teams_cli::storage::archive::apply_snapshot(&conn, &snapshot(vec![historical], vec![], vec![]), None).unwrap();
    for &(args, _) in queries {
        let o = teams(&h, args);
        assert_eq!(o.code, 0, "{}", o.err);
        assert!(o.out.contains("samplebundle"), "{}", o.out);
        assert!(!o.err.contains("backfill"), "{}", o.err);
    }
}

#[test]
fn archive_and_download_help_explain_limits() {
    let td = tempfile::tempdir().unwrap();
    for args in [
        &["sync", "--help"][..],
        &["search", "--help"],
        &["msg", "list", "--help"],
        &["file", "list", "--help"],
    ] {
        let o = teams(td.path(), args);
        assert!(
            o.out.contains("cache sync") && o.out.contains("teams chat backfill"),
            "{}",
            o.out
        );
    }
    let fetch = teams(td.path(), &["file", "fetch", "--help"]);
    assert!(fetch.out.contains("without network data"), "{}", fetch.out);
    assert!(fetch.out.contains("--graph") && fetch.out.contains("teams auth login"));
    assert!(
        fetch.out.contains("0 = unlimited") && fetch.out.contains("[default: 0]"),
        "{}",
        fetch.out
    );
}

#[test]
fn tracing_is_opt_in_private_and_does_not_change_output() {
    let (_td, h) = home();
    let path = h.join("logs/trace.jsonl");
    let args = ["search", "private-chat-name", "--json"];
    let baseline = teams(&h, &args);
    assert_eq!(baseline.code, 0);
    assert!(!path.exists());
    let traced = teams_env(&h, &args, &[("TEAMS_CLI_TRACE", "1")]);
    assert_eq!(
        (traced.code, traced.out, traced.err),
        (baseline.code, baseline.out, baseline.err)
    );
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(!content.contains("private-chat-name"));
    let events: Vec<Value> = content.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(events[0]["command"], "search");
    assert_eq!(events[1]["exit"], 0);
    assert!(events[1]["elapsed_ms"].is_number());
    let failed = teams(&h, &["people", "nobody-here"]);
    assert_eq!(failed.code, 2);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    assert_eq!(teams(&h, &["debug", "trace", "on"]).code, 0);
    assert!(teams(&h, &["debug", "trace"]).out.contains("Persistent tracing: on"));
    let suppressed_status = teams_env(&h, &["debug", "trace"], &[("TEAMS_CLI_TRACE", "0")]);
    assert!(
        suppressed_status
            .out
            .contains("TEAMS_CLI_TRACE disables tracing for this process."),
        "{}",
        suppressed_status.out
    );
    let before_suppressed = std::fs::read_to_string(&path).unwrap();
    let suppressed_run = teams_env(&h, &args, &[("TEAMS_CLI_TRACE", "0")]);
    assert_eq!(suppressed_run.code, 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before_suppressed);
    let error = teams(&h, &["people", "nobody-here"]);
    assert_eq!((error.code, error.err), (failed.code, failed.err));
    assert_eq!(teams(&h, &["debug", "trace", "off"]).code, 0);
    let log = std::fs::read_to_string(&path).unwrap();
    assert!(log.contains("cli.api_error") && !log.contains("nobody-here"), "{log}");
    assert!(teams(&h, &["debug", "trace"]).out.contains("Persistent tracing: off"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), log);
}

#[test]
fn graph_auth_device_code_refresh_and_logout() {
    use base64::Engine;
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr());
    let make_jwt = |upn: &str| {
        let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let pay = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"preferred_username":"{upn}","exp":4102444800}}"#));
        format!("{hdr}.{pay}.sig")
    };
    let id_jwt = make_jwt("ada@corp.test");
    let worker = std::thread::spawn(move || {
        let mut poll = 0usize;
        for _ in 0..4 {
            let Ok(Some(mut req)) = server.recv_timeout(std::time::Duration::from_secs(10)) else {
                break;
            };
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let url = req.url().to_string();
            let ct = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
            if url.ends_with("/oauth2/v2.0/devicecode") {
                let resp = serde_json::json!({
                    "device_code": "dc-123",
                    "user_code": "ABCD-1234",
                    "verification_uri": "https://microsoft.com/devicelogin",
                    "expires_in": 300,
                    "interval": 1,
                    "message": "Enter ABCD-1234 at https://microsoft.com/devicelogin"
                })
                .to_string();
                let _ = req.respond(tiny_http::Response::from_string(resp).with_header(ct));
            } else if body.contains("grant_type=refresh_token") {
                let resp = serde_json::json!({
                    "access_token": "refreshed-access-tok",
                    "refresh_token": "rotated-refresh-tok",
                    "expires_in": 3600,
                    "scope": "offline_access User.Read Files.ReadWrite.All"
                })
                .to_string();
                let _ = req.respond(tiny_http::Response::from_string(resp).with_header(ct));
            } else {
                poll += 1;
                if poll == 1 {
                    let resp = serde_json::json!({"error": "authorization_pending"}).to_string();
                    let _ = req.respond(
                        tiny_http::Response::from_string(resp)
                            .with_status_code(400)
                            .with_header(ct),
                    );
                } else {
                    let resp = serde_json::json!({
                        "access_token": "initial-access-tok",
                        "refresh_token": "initial-refresh-tok",
                        "id_token": id_jwt,
                        "expires_in": 10,
                        "scope": "offline_access User.Read Files.ReadWrite.All"
                    })
                    .to_string();
                    let _ = req.respond(tiny_http::Response::from_string(resp).with_header(ct));
                }
            }
        }
    });

    let env_vars = [("TEAMS_CLI_GRAPH_AUTH_BASE", base.as_str())];
    let st_short = teams_env(h, &["auth", "--json"], &env_vars);
    assert_eq!(st_short.code, 0, "{}", st_short.err);
    assert_eq!(
        serde_json::from_str::<Value>(&st_short.out).unwrap()["authenticated"],
        false
    );
    let st0 = teams_env(h, &["auth", "status", "--json"], &env_vars);
    assert_eq!(st0.code, 0, "{}", st0.err);
    assert_eq!(serde_json::from_str::<Value>(&st0.out).unwrap()["authenticated"], false);

    let login = teams_env(h, &["auth", "login", "--device-code", "--json"], &env_vars);
    assert_eq!(login.code, 0, "{}", login.err);
    assert!(!login.out.contains("initial-access-tok") && !login.out.contains("initial-refresh-tok"));
    let login_v: Value = serde_json::from_str(&login.out).unwrap();
    assert_eq!(login_v["authenticated"], true);
    assert_eq!(login_v["account"], "ada@corp.test");
    assert_eq!(
        h.join("graph-auth.json").metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );

    let st1 = teams_env(h, &["auth", "status", "--json"], &env_vars);
    assert_eq!(st1.code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&st1.out).unwrap()["account"],
        "ada@corp.test"
    );

    {
        let _g = env_lock();
        let prev_home = std::env::var_os("TEAMS_CLI_HOME");
        unsafe {
            std::env::set_var("TEAMS_CLI_HOME", h);
            std::env::set_var("TEAMS_CLI_GRAPH_AUTH_BASE", &base);
        }
        let refreshed = teams_cli::live::graph_auth::require_access_token().unwrap();
        assert_eq!(refreshed, "refreshed-access-tok");
        let logout_ok = teams_cli::live::graph_auth::logout().unwrap();
        assert!(logout_ok);
        assert!(teams_cli::live::graph_auth::get_access_token().unwrap().is_none());
        assert!(!h.join("graph-auth.json").exists());
        unsafe {
            std::env::remove_var("TEAMS_CLI_GRAPH_AUTH_BASE");
            match prev_home {
                Some(v) => std::env::set_var("TEAMS_CLI_HOME", v),
                None => std::env::remove_var("TEAMS_CLI_HOME"),
            }
        }
    }

    let logout = teams_env(h, &["auth", "logout", "--json"], &env_vars);
    assert_eq!(logout.code, 0, "{}", logout.err);
    assert_eq!(serde_json::from_str::<Value>(&logout.out).unwrap()["removed"], false);
    assert!(!h.join("graph-auth.json").exists());

    let bad_scope = teams_env(h, &["auth", "login", "--scope", "User.Read"], &env_vars);
    assert_eq!(bad_scope.code, 2, "{}", bad_scope.err);
    assert!(bad_scope.err.contains("offline_access"), "{}", bad_scope.err);

    std::fs::write(h.join("graph-auth.json"), b"{}").unwrap();
    std::fs::set_permissions(h.join("graph-auth.json"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let bad_perm = teams_env(h, &["auth", "status", "--json"], &env_vars);
    let bad_perm_v: Value = serde_json::from_str(&bad_perm.out).unwrap();
    assert_eq!(bad_perm_v["authenticated"], false);
    assert!(bad_perm_v["error"].as_str().is_some());

    let doc = teams_env(h, &["doctor", "--json"], &env_vars);
    let doc_v: Value = serde_json::from_str(&doc.out).unwrap();
    assert!(
        doc_v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "graph_auth" && c["ok"] == false)
    );
    worker.join().unwrap();
}

#[test]
fn graph_fetch_uses_the_original_sharing_link_and_keeps_download_links_private() {
    use base64::Engine;
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    let auth_rec = serde_json::json!({
        "client_id": "14d82eec-204b-4c2f-b7e8-296a70dab67e",
        "tenant": "organizations",
        "scope": "offline_access Files.ReadWrite.All",
        "account": "ada@corp.test",
        "access_token": "secret-bearer-token-xyz",
        "refresh_token": "secret-refresh-token-xyz",
        "expires_at": 4_102_444_800.0
    });
    std::fs::write(h.join("graph-auth.json"), auth_rec.to_string()).unwrap();
    std::fs::set_permissions(h.join("graph-auth.json"), std::fs::Permissions::from_mode(0o600)).unwrap();

    let link = "https://tenant.sharepoint.com/:u:/s/project/abc?e=share";
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(link);
    let expected_path = format!("/v1.0/shares/u!{encoded}/driveItem");

    let run_mock = |destination: String, extra: &[&str], target_link: &str, expect_hit: bool| {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let api_base = format!("http://{}", server.server_addr());
        let exp = expected_path.clone();
        let worker = std::thread::spawn(move || {
            if !expect_hit {
                return;
            }
            let req = server
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(req.url(), exp);
            let auth_ok = req
                .headers()
                .iter()
                .any(|h| h.field.equiv("Authorization") && h.value.as_str() == "Bearer secret-bearer-token-xyz");
            assert!(auth_ok);
            let metadata = serde_json::json!({
                "name": "result.zip",
                "size": 5_368_709_120_u64,
                "@microsoft.graph.downloadUrl": destination,
            })
            .to_string();
            let ct = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
            req.respond(tiny_http::Response::from_string(metadata).with_header(ct))
                .unwrap();
        });
        let mut args = vec!["file", "fetch", target_link, "--graph", "--json"];
        args.extend_from_slice(extra);
        let o = teams_env(
            h,
            &args,
            &[
                ("TEAMS_CLI_TRACE", "1"),
                ("TEAMS_CLI_GRAPH_API_BASE", api_base.as_str()),
            ],
        );
        worker.join().unwrap();
        assert!(!o.out.contains("private-value") && !o.err.contains("private-value"));
        assert!(!o.out.contains("secret-bearer-token") && !o.err.contains("secret-bearer-token"));
        o
    };

    let url = "https://tenant.sharepoint.com/download?sig=private-value".to_string();
    let o = run_mock(url.clone(), &["--dry-run"], link, true);
    assert_eq!(o.code, 0, "{}", o.err);
    let result: Value = serde_json::from_str(&o.out).unwrap();
    assert_eq!(result["name"], "result.zip");
    assert_eq!(result["sizeBytes"], 5_368_709_120_u64);
    assert_eq!(result["url"], link);
    assert!(!Path::new(result["path"].as_str().unwrap()).exists());

    let limited = run_mock(url.clone(), &["--max-bytes", "100"], link, true);
    assert_eq!(limited.code, 1);
    assert!(limited.err.contains("exceeds limit of 100 bytes"), "{}", limited.err);

    let bad = run_mock(
        "https://unrelated.example/download?sig=private-value".to_string(),
        &["--dry-run"],
        link,
        true,
    );
    assert_eq!(bad.code, 1);
    assert!(bad.err.contains("unsupported"));

    let unsupported = run_mock(url, &["--dry-run"], "https://tenant.sharepoint.com.example/file", false);
    assert_eq!(unsupported.code, 1);
    assert!(unsupported.err.contains("--graph requires"));

    let trace = std::fs::read_to_string(h.join("logs/trace.jsonl")).unwrap();
    assert!(trace.contains("download.graph_resolved"));
    assert!(
        !trace.contains("private-value")
            && !trace.contains("secret-bearer-token")
            && !trace.contains(link)
            && !trace.contains(&encoded)
    );
}

#[test]
fn trace_records_download_rejection_without_url_or_error_text() {
    let td = tempfile::tempdir().unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/private-file?sig=private-value", server.server_addr());
    let worker = std::thread::spawn(move || {
        let req = server
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        req.respond(tiny_http::Response::empty(403)).unwrap();
    });
    let o = teams_env(
        td.path(),
        &["file", "fetch", &url, "--force-download"],
        &[("TEAMS_CLI_TRACE", "1")],
    );
    worker.join().unwrap();
    assert_eq!(o.code, 1, "{}", o.err);
    assert!(o.err.contains("access denied") && !o.err.contains("expired") && !o.err.contains("private-"));
    let log = std::fs::read_to_string(td.path().join("logs/trace.jsonl")).unwrap();
    assert!(!log.contains("private-") && !log.contains("http://") && !log.contains("Authentication failed"));
    let events: Vec<Value> = log.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(events[0]["command"], "file fetch");
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "download.response" && e["status"] == 403)
    );
    assert_eq!(events.last().unwrap()["exit"], 1);
}

#[test]
fn person() {
    let (_td, h) = home();
    let o = teams(&h, &["people", "Ada", "Lovelace"]);
    assert_eq!(o.code, 0);
    for s in ["Ada Lovelace", "ada@corp.test", "Launch crew"] {
        assert!(o.out.contains(s), "{s}");
    }
    let r = teams_json(&h, &["people", "ada@corp.test"]);
    assert_eq!(r["person"]["id"], ADA);
    assert_eq!(r["person"]["messagesInArchive"], 8);
    let o = teams(&h, &["people", "nobody-here"]);
    assert_eq!(o.code, 2);
    assert!(o.err.contains("No person"), "{}", o.err);
}

#[test]
fn inbox() {
    let (_td, h) = home();
    let o = teams(&h, &["inbox"]);
    assert_eq!(o.code, 0);
    for section in [
        "## Unread chats",
        "## Mentions",
        "## Awaiting your reply",
        "## Unread activity",
    ] {
        assert!(o.out.contains(section), "{section}");
    }
    assert!(o.out.contains("Me please review"));
    let r = teams_json(&h, &["inbox", "--since", "30d"]);
    let mut keys: Vec<&String> = r["counts"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["awaitingReply", "mentions", "unreadActivities", "unreadChats"]
    );
}

#[test]
fn mentions_calls_meetings_saved_pinned() {
    let (_td, h) = home();
    let o = teams(&h, &["mentions", "--unread"]);
    assert_eq!(o.code, 0);
    assert!(o.out.contains("(unread)") && o.out.contains("1795000000009") && o.out.contains("Launch crew"));
    assert_eq!(teams_json(&h, &["mentions", "--chat", "Bob"])["matched"], 0);

    let o = teams(&h, &["calls"]);
    assert_eq!(o.code, 0);
    assert!(
        o.out.contains("Missed") && o.out.contains("Launch crew") && o.out.contains("2m05s"),
        "{}",
        o.out
    );
    let r = teams_json(&h, &["calls", "--missed", "--with", "bob"]);
    assert_eq!(r["calls"][0]["id"], "c2");
    assert_eq!(r["calls"].as_array().unwrap().len(), 1);

    let o = teams(&h, &["meetings", "--grep", "sprint"]);
    assert_eq!(o.code, 0);
    for s in [
        "Sprint review",
        "organizer Ada Lovelace",
        "2 attendees",
        "https://teams.test/join/m1",
        MEETING_CHAT,
    ] {
        assert!(o.out.contains(s), "{s}: {}", o.out);
    }
    assert_eq!(teams_json(&h, &["meetings", "--grep", "nothing"])["matched"], 0);

    let o = teams(&h, &["msg", "saved", "--include-unsaved"]);
    assert!(o.code == 0 && o.out.contains("group note 1") && o.out.contains("Launch crew"));
    let o = teams(&h, &["msg", "pinned", "--chat", "Launch"]);
    assert!(o.code == 0 && o.out.contains("Subject: Rota") && o.out.contains("group note 2"));
    assert_eq!(teams_json(&h, &["msg", "pinned"])["matched"], 1);
}

#[test]
fn status_changes_records_people_attachments_json() {
    let (_td, h) = home();
    let o = teams(&h, &["status", "--json"]);
    assert_eq!(o.code, 1, "{}", o.err);
    let st: Value = serde_json::from_str(&o.out).unwrap();
    assert_eq!(st["healthy"], false);
    assert_eq!(
        st["archive"]["schemaVersion"],
        teams_cli::storage::archive::SCHEMA_VERSION
    );
    assert_eq!(st["counts"]["messages"], 9);
    let ch = teams_json(&h, &["changes", "--since", "all"]);
    assert!(
        ch["changes"].as_array().unwrap().iter().any(|c| c["id"] == EDITED),
        "{ch}"
    );
    let src = teams_json(&h, &["debug", "records"]);
    assert!(src.to_string().contains(CALLS), "{src}");
    let p = teams_json(&h, &["people", "--grep", "ada"]);
    assert_eq!(p["people"][0]["id"], ADA);
    assert!(teams_json(&h, &["file", "list"]).get("attachments").is_some());
}

#[test]
fn export_stdout_and_private_file() {
    let (td, h) = home();
    let o = teams(&h, &["chat", "export", "Launch crew", "--history"]);
    assert_eq!(o.code, 0);
    assert!(o.out.starts_with("# Launch crew") && o.out.contains("final numbers"));
    let dest = td.path().join("out.md");
    let o = teams(&h, &["chat", "export", "Launch crew", "--out", dest.to_str().unwrap()]);
    assert_eq!((o.code, o.out.as_str()), (0, ""));
    assert!(std::fs::read_to_string(&dest).unwrap().starts_with("# Launch crew"));
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    let tmp: Vec<_> = std::fs::read_dir(td.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(tmp.is_empty());
}

#[test]
fn verify() {
    let (td, h) = home();
    let o = teams(&h, &["archive", "verify", "--no-backups"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.starts_with("OK") && o.out.contains("integrity"), "{}", o.out);
    let r = teams_json(&h, &["archive", "verify"]);
    assert_eq!(r["ok"], true);
    assert_eq!(r["errors"], serde_json::json!([]));
    let bad = td.path().join("bad.sqlite3");
    std::fs::write(&bad, b"not a database".repeat(100)).unwrap();
    let o = teams(&h, &["archive", "verify", bad.to_str().unwrap()]);
    assert_eq!(o.code, 1);
    assert!(
        o.out.starts_with("FAILED") && !o.err.is_empty(),
        "{} / {}",
        o.out,
        o.err
    );
}

#[test]
fn backup_then_restore_dry_run_and_damaged_backup() {
    let (td, h) = home();
    let dest = td.path().join("snap.sqlite3.xz");
    let o = teams(&h, &["archive", "backup", "--out", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);

    let o = teams(&h, &["archive", "restore", dest.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.contains("--yes") && o.out.contains("verified OK"), "{}", o.out);
    let r = teams_json(&h, &["archive", "restore", dest.to_str().unwrap()]);
    assert_eq!(
        r,
        serde_json::json!({"dryRun": true, "backup": dest.to_str().unwrap(), "verified": true,
                           "archive": h.join("archive.sqlite3").to_str().unwrap()})
    );

    let bad = td.path().join("bad.sqlite3");
    std::fs::write(&bad, b"garbage".repeat(200)).unwrap();
    let o = teams(&h, &["archive", "restore", bad.to_str().unwrap(), "--yes"]);
    assert_eq!(o.code, 1);
    assert!(o.err.contains("failed verification"), "{}", o.err);
}

#[test]
fn rejects_bad_numbers_with_exit_2() {
    let td = tempfile::tempdir().unwrap();
    for argv in [
        &["chat", "list", "--limit", "-1"][..],
        &["msg", "list", "x", "--context", "-2"],
        &["search", "x", "--limit", "nope"],
    ] {
        let o = teams(td.path(), argv);
        assert_eq!(o.code, 2, "{argv:?}");
        assert!(
            o.err.contains("error:") && (o.err.contains("0 or more") || o.err.contains("whole number")),
            "{argv:?}: {}",
            o.err
        );
    }
}

#[test]
fn unknown_command_is_usage_error() {
    let td = tempfile::tempdir().unwrap();
    assert_eq!(teams(td.path(), &["definitely-not-a-command"]).code, 2);
}

#[test]
fn fetch_needs_a_target() {
    let (_td, h) = home();
    let o = teams(&h, &["file", "fetch"]);
    assert_eq!(o.code, 2);
    assert!(o.err.contains("Provide a URL"), "{}", o.err);
}

#[test]
fn send_is_restricted_and_dry_run_by_default() {
    let (_td, h) = home();
    let o = teams(&h, &["msg", "send", "48:notes"]);
    assert_eq!(o.code, 2);
    assert!(o.err.contains("Message text"), "{}", o.err);

    let o = teams(&h, &["msg", "send", "48:notes", "hello", "world"]);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(
        o.out.contains("RESTRICTED") && o.out.contains("Nothing was sent"),
        "{}",
        o.out
    );
    let r = teams_json(&h, &["msg", "send", "48:notes", "hello"]);
    assert_eq!(
        (r["dryRun"].as_bool(), r["restricted"].as_bool(), r["sent"].as_bool()),
        (Some(true), Some(true), Some(false))
    );

    let o = teams(&h, &["msg", "send", "48:notes", "hello", "--yes"]);
    assert_eq!(o.code, 1);
    assert!(o.err.contains("TEAMS_CLI_ENABLE_WRITES"), "{}", o.err);

    let o = teams_env(
        &h,
        &["msg", "send", GROUP, "hello", "--yes"],
        &[
            ("TEAMS_CLI_ENABLE_WRITES", "1"),
            ("TEAMS_CLI_WRITE_ALLOWLIST", "48:notes"),
        ],
    );
    assert_eq!(o.code, 1, "{}", o.out);
    assert!(
        o.err.contains("TEAMS_CLI_WRITE_ALLOWLIST") || o.err.contains("allowlist"),
        "{}",
        o.err
    );
}

#[test]
fn migrations_doctor_and_interval_validation() {
    let (_td, h) = home();
    let m = teams_json(&h, &["archive", "migrations"]);
    assert_eq!(m["currentVersion"], teams_cli::storage::archive::SCHEMA_VERSION);
    assert_eq!(m["pending"].as_array().unwrap().len(), 0);
    assert_eq!(
        m["applied"].as_array().unwrap().len(),
        teams_cli::storage::archive::SCHEMA_VERSION as usize
    );
    let doc = teams(&h, &["doctor", "--json"]);
    let dv: Value = serde_json::from_str(&doc.out).unwrap();
    assert!(dv["checks"].is_array());
    assert!(!dv["checks"].as_array().unwrap().is_empty());

    let bad = teams(&h, &["daemon", "run", "--interval", "5"]);
    assert_eq!(bad.code, 2, "{}", bad.err);
    assert!(bad.err.contains("at least 10"), "{}", bad.err);
}

#[test]
fn dynamic_completions_work_across_all_shells() {
    let (_td, h) = home();
    for (shell, marker) in [
        ("fish", "teams __complete --shell fish"),
        ("zsh", "teams __complete --shell zsh"),
        ("bash", "teams __complete --shell bash"),
        ("elvish", "teams __complete --shell elvish"),
        ("powershell", "teams __complete --shell powershell"),
    ] {
        let o = teams(&h, &["completions", shell]);
        assert_eq!(o.code, 0, "{shell}: {}", o.err);
        assert!(o.out.contains(marker), "{shell}: {}", o.out);
    }

    let root = teams(&h, &["__complete", "--shell", "fish", "--", ""]);
    assert_eq!(root.code, 0);
    assert!(root.out.contains("inbox\t"));
    assert!(root.out.contains("message\t"));
    assert!(root.out.contains("chat\t"));
    assert!(root.out.contains("presence\t"));
    assert!(root.out.contains("daemon\t"));
    assert!(!root.out.contains("__complete"));
    assert!(root.out.trim_end().ends_with(":nofiles"));

    let daemon_sub = teams(&h, &["__complete", "--shell", "zsh", "--", "daemon", ""]);
    assert!(daemon_sub.out.contains("install\t") && daemon_sub.out.contains("logs\t"));

    let msg_sub = teams(&h, &["__complete", "--shell", "fish", "--", "message", ""]);
    assert!(msg_sub.out.contains("send\t") && msg_sub.out.contains("react\t") && msg_sub.out.contains("edit\t"));

    let flags = teams(&h, &["__complete", "--shell", "fish", "--", "update", "--"]);
    assert!(flags.out.contains("--check\t"));
    assert!(!flags.out.contains("--background-check"));

    let chats = teams(&h, &["__complete", "--shell", "fish", "--", "message", "list", ""]);
    assert!(chats.out.contains("Launch crew\tchat,"), "{}", chats.out);
    assert!(chats.out.trim_end().ends_with(":nofiles"));

    let send_chats = teams(&h, &["__complete", "--shell", "fish", "--", "message", "send", ""]);
    assert!(send_chats.out.contains("Launch crew\tchat,"), "{}", send_chats.out);

    let scopes = teams(
        &h,
        &[
            "__complete",
            "--shell",
            "fish",
            "--",
            "token",
            "create",
            "bot",
            "--scope",
            "",
        ],
    );
    assert!(scopes.out.contains("read\t") && scopes.out.contains("send\t") && scopes.out.contains("chat:manage\t"));

    let chats_bash = teams(&h, &["__complete", "--shell", "bash", "--", "search", "--chat=Lau"]);
    assert!(chats_bash.out.contains("--chat=Launch crew\n"), "{}", chats_bash.out);
    assert!(!chats_bash.out.contains('\t'), "bash omits descriptions");

    let people = teams(&h, &["__complete", "--shell", "zsh", "--", "people", ""]);
    assert!(people.out.contains("Ada Lovelace\tada@corp.test"), "{}", people.out);

    let sources = teams(&h, &["__complete", "--shell", "fish", "--", "debug", "records", ""]);
    assert!(
        sources.out.contains("call-history-manager/call-history\t"),
        "{}",
        sources.out
    );

    let times = teams(&h, &["__complete", "--shell", "fish", "--", "inbox", "--since", ""]);
    assert!(times.out.contains("today\t") && times.out.contains("7d\t"));

    let expires = teams(
        &h,
        &[
            "__complete",
            "--shell",
            "fish",
            "--",
            "token",
            "create",
            "ci",
            "--expires",
            "",
        ],
    );
    assert!(expires.out.contains("30d\t") && expires.out.contains("never\t"));

    let kinds = teams(
        &h,
        &["__complete", "--shell", "fish", "--", "chat", "list", "--kind", ""],
    );
    assert!(kinds.out.contains("channel") && kinds.out.contains("meeting"));

    let out_flag = teams(
        &h,
        &[
            "__complete",
            "--shell",
            "fish",
            "--",
            "chat",
            "export",
            "Launch",
            "--out",
            "",
        ],
    );
    assert!(out_flag.out.trim_end().ends_with(":files"));

    let src_flag = teams(&h, &["__complete", "--shell", "fish", "--", "sync", "--source", ""]);
    assert!(src_flag.out.trim_end().ends_with(":dirs"));

    let restore = teams(&h, &["__complete", "--shell", "fish", "--", "archive", "restore", ""]);
    assert!(restore.out.trim_end().ends_with(":files"));

    let status_pos = teams(&h, &["__complete", "--shell", "fish", "--", "status", ""]);
    assert_eq!(status_pos.out.trim(), ":nofiles");
}

#[test]
fn new_cli_aliases_for_export_lists_subcommands_and_filters() {
    let (td, h) = home();

    for (flag, fname) in [("-o", "a.md"), ("--output", "b.md"), ("--file", "c.md")] {
        let dest = td.path().join(fname);
        let o = teams(&h, &["chat", "export", "Launch crew", flag, dest.to_str().unwrap()]);
        assert_eq!((o.code, o.out.as_str()), (0, ""), "{flag}: {}", o.err);
        assert!(std::fs::read_to_string(&dest).unwrap().starts_with("# Launch crew"));
        assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let files_top = teams_json(&h, &["files"]);
    assert!(files_top["attachments"].is_array());
    assert_eq!(teams(&h, &["download", "--graph", "--help"]).code, 0);
    assert_eq!(teams(&h, &["file", "fetch", "--help"]).code, 0);
    assert_eq!(teams(&h, &["chat", "create", "--help"]).code, 0);
    assert_eq!(teams(&h, &["msg", "del", "--help"]).code, 0);

    let person_top = teams_json(&h, &["person", "Ada"]);
    assert_eq!(person_top["person"]["id"], ADA);

    let chats = teams_json(
        &h,
        &[
            "chat",
            "ls",
            "--type",
            "chat",
            "--with",
            "bob@corp.test",
            "--include-system",
        ],
    );
    let chat_ids: Vec<&str> = chats["chats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(chat_ids, vec![DM_BOB]);

    let msgs = teams_json(
        &h,
        &[
            "msg",
            "ls",
            "Launch crew",
            "--sender",
            "Ada",
            "--after",
            "2000-01-01",
            "--before",
            "2099-01-01",
            "--include-events",
            "--include-history",
        ],
    );
    assert_eq!(msgs["chat"]["name"], "Launch crew");
    assert!(!msgs["messages"].as_array().unwrap().is_empty());

    let shown_get = teams_json(&h, &["msg", "get", MID]);
    let shown_view = teams_json(&h, &["msg", "view", MID]);
    assert_eq!(shown_get["message"]["id"], MID);
    assert_eq!(shown_view["message"]["id"], MID);

    let drafts = teams_json(&h, &["msg", "drafts", "list"]);
    assert!(drafts["drafts"].is_array());

    let calls = teams_json(&h, &["calls", "--person", "bob", "--missed"]);
    assert_eq!(calls["calls"][0]["id"], "c2");

    let bk_path = td.path().join("short-out.sqlite3");
    let bk = teams(&h, &["archive", "backup", "-o", bk_path.to_str().unwrap()]);
    assert_eq!(bk.code, 0, "{}", bk.err);
    assert!(bk_path.is_file());
}

#[test]
fn stats_since_variants_error_pruning_secret_filters_and_raw_warning() {
    let td = tempfile::tempdir().unwrap();
    let h = td.path();
    let db_path = h.join("stats.sqlite3");
    assert_eq!(teams(h, &["stats", "on", "--raw"]).code, 0);

    assert_eq!(teams(h, &["docs"]).code, 0);
    let today = teams_json(h, &["stats", "--since", "today"]);
    let one_day = teams_json(h, &["stats", "--since", "1d"]);
    let trimmed = teams_json(h, &["stats", "--since", " TODAY "]);
    let yesterday = teams_json(h, &["stats", "--since", "yesterday"]);
    let two_weeks = teams_json(h, &["stats", "--since", "2w"]);
    let all = teams_json(h, &["stats", "--since", "all"]);
    assert_eq!(today["calls"], 1);
    assert_eq!(one_day["calls"], today["calls"]);
    assert_eq!(trimmed["calls"], today["calls"]);
    assert_eq!(yesterday["calls"], 1);
    assert_eq!(two_weeks["calls"], 1);
    assert_eq!(all["calls"], 1);
    assert_eq!(teams(h, &["stats", "--since", "0w"]).code, 2);

    let secrets = [
        "tc_0123456789abcdef0123456789abcdef",
        "eyJhbGciOiJub25lIn0.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig",
        "apikey=superval",
        "api_key=superval",
        "-----BEGIN PRIVATE KEY-----",
        "bearer\tsecretval",
    ];
    for s in secrets {
        assert_eq!(teams(h, &["docs", s]).code, 2);
    }
    let after_secrets = teams_json(h, &["stats", "--errors", "--raw"]);
    assert_eq!(after_secrets["recent"].as_array().unwrap().len(), 0, "{after_secrets}");
    let raw_bytes = std::fs::read(&db_path).unwrap();
    for needle in [
        "tc_0123456789abcdef",
        "eyJhbGciOiJub25lIn0",
        "superval",
        "BEGIN PRIVATE KEY",
        "secretval",
    ] {
        assert!(
            !raw_bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
            "secret needle leaked into stats.sqlite3: {needle}"
        );
    }

    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "WITH RECURSIVE rows(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM rows WHERE i<100)
         INSERT INTO recent(day,caller,outcome,argv)
         SELECT '2099-01-01','agent','unknown_flag',json_array('teams','err',i) FROM rows;",
    )
    .unwrap();
    drop(db);
    assert_eq!(teams(h, &["search", "--newest-bad-flag"]).code, 2);
    let err_only = teams_json(h, &["stats", "--errors", "--raw"]);
    let errs = err_only["recent"].as_array().unwrap();
    assert_eq!(errs.len(), 100);
    assert_eq!(errs[0]["argv"][2], "--newest-bad-flag");
    assert_eq!(errs[99]["argv"][2], 2);

    let db = rusqlite::Connection::open(&db_path).unwrap();
    let ok_count: i64 = db
        .query_row("SELECT count(*) FROM recent WHERE outcome = 'ok'", [], |r| r.get(0))
        .unwrap();
    drop(db);
    assert_eq!(ok_count, 1);

    let warn_on = teams(h, &["stats", "on"]);
    assert_eq!(warn_on.code, 0);
    assert!(
        warn_on.out.contains("teams stats reset"),
        "expected reset warning when switching raw -> on: {}",
        warn_on.out
    );
    let warn_off = teams(h, &["stats", "off"]);
    assert_eq!(warn_off.code, 0);
    assert!(
        warn_off.out.contains("teams stats reset"),
        "expected reset warning when switching to off with stored recent rows: {}",
        warn_off.out
    );
    assert_eq!(teams(h, &["stats", "reset"]).code, 0);
    let clean_on = teams(h, &["stats", "on"]);
    assert_eq!(clean_on.code, 0);
    assert!(!clean_on.out.contains("Previously saved raw arguments"));
}
