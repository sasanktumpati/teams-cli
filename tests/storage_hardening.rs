mod common;

use common::*;
use jiff::ZonedDateTime;
use jiff::civil::{DateTime, date};
use jiff::tz::{Offset, TimeZone};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use teams_cli::ingest::extract::{Message, RawRecord};
use teams_cli::paths;
use teams_cli::storage::{archive, backups, db};
use teams_cli::timeutil;

fn stat(st: &BTreeMap<String, i64>, k: &str) -> i64 {
    st.get(k).copied().unwrap_or(0)
}

fn fresh_archive() -> (tempfile::TempDir, Connection) {
    let td = tempfile::tempdir().unwrap();
    let conn = archive::connect(Some(&td.path().join("archive.sqlite3"))).unwrap();
    (td, conn)
}

fn many_msgs(n: usize, offset: usize) -> Vec<Message> {
    (offset..offset + n)
        .map(|i| {
            msg(
                GROUP,
                &format!("{}", 1_800_000_000_000u64 + i as u64),
                ADA,
                &format!("<p>note {i}</p>"),
                1_700_000_000_000 + i as i64,
                "Ada Lovelace",
            )
        })
        .collect()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn incremental_snapshot_across_lookup_chunks_detects_new_edited_and_unchanged() {
    const { assert!(db::LOOKUP_CHUNK <= 300) };
    let (_td, conn) = fresh_archive();
    let first = many_msgs(1000, 0);
    let st = archive::apply_snapshot(&conn, &snapshot(first.clone(), vec![], vec![]), Some(1_000)).unwrap();
    assert_eq!(stat(&st, "messages_new"), 1000);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM messages"), 1000);

    let st = archive::apply_snapshot(&conn, &snapshot(first.clone(), vec![], vec![]), Some(2_000)).unwrap();
    assert_eq!(stat(&st, "messages_new"), 0);
    assert_eq!(stat(&st, "messages_edited"), 0);
    assert_eq!(stat(&st, "revisions_new"), 0);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM messages WHERE last_seen_at = 2000"),
        1000
    );
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM messages WHERE first_seen_at = 1000"),
        1000
    );

    let mut snap_msgs: Vec<Message> = first[..650].to_vec();
    for m in &first[650..700] {
        let mut e = m.clone();
        e.version = 2;
        e.edited_at = Some(5);
        e.content_html = format!("{} (edited)", m.content_html);
        e.text = format!("{} (edited)", m.text);
        snap_msgs.push(e);
    }
    snap_msgs.extend(many_msgs(10, 5000));
    let st = archive::apply_snapshot(&conn, &snapshot(snap_msgs, vec![], vec![]), Some(3_000)).unwrap();
    assert_eq!(stat(&st, "messages_new"), 10);
    assert_eq!(stat(&st, "messages_edited"), 50);
    assert_eq!(stat(&st, "revisions_new"), 60);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM messages"), 1010);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM messages WHERE last_seen_at = 3000"),
        710
    );
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM messages WHERE version = 2"), 50);
}

#[test]
fn small_snapshot_uses_same_unchanged_shortcut() {
    let (_td, conn) = fresh_archive();
    let mut m = msg(GROUP, "1", ADA, "<p>hi</p>", 10, "Ada Lovelace");
    m.reactions = vec![json!({"key": "like", "users": [{"mri": BOB}]})];
    m.properties = json!({"links": "[]"});
    archive::apply_snapshot(&conn, &snapshot(vec![m.clone()], vec![], vec![]), Some(1)).unwrap();
    let st = archive::apply_snapshot(&conn, &snapshot(vec![m.clone()], vec![], vec![]), Some(2)).unwrap();
    assert_eq!(
        stat(&st, "messages_new") + stat(&st, "messages_edited") + stat(&st, "revisions_new"),
        0
    );
    assert_eq!(count(&conn, "SELECT last_seen_at FROM messages"), 2);

    m.reactions = vec![];
    archive::apply_snapshot(&conn, &snapshot(vec![m], vec![], vec![]), Some(3)).unwrap();
    let r: String = conn
        .query_row("SELECT reactions FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(r, "[]");
}

#[test]
fn duplicate_copies_record_older_revision_when_archive_has_newest() {
    let (_td, conn) = fresh_archive();
    let v1 = msg(GROUP, "7", ADA, "<p>draft</p>", 10, "Ada Lovelace");
    let mut v2 = v1.clone();
    v2.version = 2;
    v2.content_html = "<p>final</p>".into();
    v2.text = "final".into();
    archive::apply_snapshot(&conn, &snapshot(vec![v2.clone()], vec![], vec![]), Some(1)).unwrap();
    let st = archive::apply_snapshot(&conn, &snapshot(vec![v1, v2], vec![], vec![]), Some(2)).unwrap();
    assert_eq!(stat(&st, "revisions_new"), 1, "the older copy becomes a revision");
    assert_eq!(stat(&st, "messages_edited"), 0);
    let text: String = conn.query_row("SELECT text FROM messages", [], |r| r.get(0)).unwrap();
    assert_eq!(text, "final");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM message_revisions"), 2);
}

#[test]
fn content_update_with_empty_text_stores_null_like_insert() {
    let (_td, conn) = fresh_archive();
    let m = msg(GROUP, "9", ADA, "<p>hello</p>", 10, "Ada Lovelace");
    archive::apply_snapshot(&conn, &snapshot(vec![m.clone()], vec![], vec![]), Some(1)).unwrap();
    let mut img = m.clone();
    img.version = 2;
    img.content_html = r#"<img src="x.png">"#.into();
    img.text = String::new();
    let st = archive::apply_snapshot(&conn, &snapshot(vec![img], vec![], vec![]), Some(2)).unwrap();
    assert_eq!(stat(&st, "messages_edited"), 1);
    let ty: String = conn
        .query_row("SELECT typeof(text) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ty, "null");

    let mut fresh = msg(GROUP, "10", ADA, r#"<img src="y.png">"#, 11, "Ada Lovelace");
    fresh.text = String::new();
    archive::apply_snapshot(&conn, &snapshot(vec![fresh], vec![], vec![]), Some(3)).unwrap();
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM messages WHERE text = ''"), 0);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM messages WHERE text IS NULL"), 2);
}

fn record(i: usize, payload: &str) -> RawRecord {
    RawRecord {
        source: "test-manager/things".into(),
        key: format!("thing/{i}"),
        data: json!({"id": i, "payload": payload}),
    }
}

#[test]
fn record_versions_dedupe_with_chunked_key_lookups() {
    let (_td, conn) = fresh_archive();
    let recs: Vec<RawRecord> = (0..750).map(|i| record(i, "a")).collect();
    let st = archive::apply_snapshot(&conn, &snapshot(vec![], vec![], recs.clone()), Some(1)).unwrap();
    assert_eq!(stat(&st, "record_versions_new"), 750);

    let st = archive::apply_snapshot(&conn, &snapshot(vec![], vec![], recs.clone()), Some(2)).unwrap();
    assert_eq!(stat(&st, "record_versions_new"), 0);

    let mut next = recs;
    next[701] = record(701, "b");
    next.push(record(701, "b"));
    let st = archive::apply_snapshot(&conn, &snapshot(vec![], vec![], next), Some(3)).unwrap();
    assert_eq!(stat(&st, "record_versions_new"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM record_versions"), 751);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM record_versions WHERE record_key = 'thing/701'"
        ),
        2
    );
}

#[test]
fn keyed_lookups_use_unique_indexes_not_table_scans() {
    let (_td, conn) = fresh_archive();
    for (table, cols, n) in [
        ("messages", "(conversation_id, message_id)", 2),
        ("record_versions", "(source, record_key, hash)", 3),
    ] {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT * FROM {table} WHERE {cols} IN (VALUES {})",
            db::values_placeholders(3, n)
        );
        let plan: Vec<String> = conn
            .prepare(&sql)
            .unwrap()
            .query_map(rusqlite::params_from_iter(vec!["x"; 3 * n]), |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|p| p.contains(&format!("SEARCH {table} USING")) && p.contains("INDEX")),
            "{table}: {plan:?}"
        );
        assert!(
            !plan.iter().any(|p| p.starts_with(&format!("SCAN {table}"))),
            "{table}: {plan:?}"
        );
    }
    assert_eq!(db::values_placeholders(2, 3), "(?, ?, ?), (?, ?, ?)");
}

#[test]
fn concurrent_writer_is_visible_to_lookup_under_write_lock() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("archive.sqlite3");
    let a = archive::connect(Some(&path)).unwrap();
    let b = archive::connect(Some(&path)).unwrap();
    let msgs = many_msgs(60, 0);
    archive::apply_snapshot(&b, &snapshot(msgs.clone(), vec![], vec![]), Some(1)).unwrap();
    let st = archive::apply_snapshot(&a, &snapshot(msgs, vec![], vec![]), Some(2)).unwrap();
    assert_eq!(stat(&st, "messages_new"), 0);
}

#[test]
fn v2_to_v3_copies_record_versions_in_batches_without_loss() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
    }
    let path = td.path().join("archive.sqlite3");
    let n = 1_234i64;
    {
        let old = Connection::open(&path).unwrap();
        archive::create_schema_at(&old, 2).unwrap();
        old.execute_batch("BEGIN;").unwrap();
        for i in 0..n {
            old.execute(
                "INSERT INTO record_versions VALUES (?, 'src', ?, ?, ?, ?)",
                params![
                    i * 3 + 7,
                    format!("k{i}"),
                    format!("h{i}"),
                    json!({"i": i}).to_string(),
                    i
                ],
            )
            .unwrap();
        }
        old.execute_batch("COMMIT;").unwrap();
    }
    let conn = archive::connect(Some(&path)).unwrap();
    assert_eq!(count(&conn, "PRAGMA user_version"), archive::SCHEMA_VERSION);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM record_versions"), n);
    assert_eq!(count(&conn, "SELECT MIN(id) FROM record_versions"), 7);
    assert_eq!(count(&conn, "SELECT MAX(id) FROM record_versions"), (n - 1) * 3 + 7);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM record_versions WHERE typeof(data) != 'blob'"
        ),
        0
    );
    let mut stmt = conn
        .prepare("SELECT id, data FROM record_versions ORDER BY id")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    let mut i = 0i64;
    while let Some(r) = rows.next().unwrap() {
        assert_eq!(r.get::<_, i64>(0).unwrap(), i * 3 + 7);
        let v = archive::decode_record_ref(r.get_ref(1).unwrap()).unwrap();
        assert_eq!(v, json!({"i": i}));
        i += 1;
    }
    assert_eq!(i, n);
}

fn set_mtime_ago(p: &Path, ago: Duration) {
    let t = SystemTime::now() - ago;
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

#[test]
fn is_scheduled_backup_classifies_names() {
    assert!(backups::is_scheduled_backup("archive-20260101-000000.sqlite3.xz"));
    assert!(backups::is_scheduled_backup("archive-20260101-000000.sqlite3"));
    assert!(!backups::is_scheduled_backup(
        "archive-before-restore-20260101-000000.sqlite3.xz"
    ));
    assert!(!backups::is_scheduled_backup(
        "archive-before-v8-20260101-000000.sqlite3.xz"
    ));
    assert!(!backups::is_scheduled_backup(
        "archive-20260101-000000.sqlite3.xz.partial"
    ));
    assert!(!backups::is_scheduled_backup("notes.sqlite3"));
    assert!(!backups::is_scheduled_backup(""));
}

#[test]
fn backup_if_due_cleans_stale_partials_even_when_skipped() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
    }
    let conn = archive::connect(Some(&td.path().join("archive.sqlite3"))).unwrap();
    archive::apply_snapshot(&conn, &snapshot(many_msgs(2, 0), vec![], vec![]), Some(1)).unwrap();
    let bdir = paths::backups_dir();
    let recent = bdir.join("archive-20261124-120000.sqlite3.xz");
    fs::write(&recent, b"recent").unwrap();
    let stale_tmp = bdir.join(".teams-backup-stale");
    fs::create_dir(&stale_tmp).unwrap();
    fs::write(stale_tmp.join("backup.sqlite3"), b"leftover").unwrap();
    set_mtime_ago(&stale_tmp, Duration::from_secs(2 * 3600));
    let fresh_tmp = bdir.join(".teams-backup-fresh");
    fs::create_dir(&fresh_tmp).unwrap();
    fs::write(fresh_tmp.join("backup.sqlite3"), b"active").unwrap();

    assert_eq!(backups::backup_if_due(&conn, 24.0).unwrap(), None);
    assert!(!stale_tmp.exists());
    assert!(fresh_tmp.exists());
}

#[test]
fn stale_verify_dirs_are_removed_fresh_ones_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let old = tmp.path().join("teams-cli-verify-old");
    let fresh = tmp.path().join("teams-cli-verify-fresh");
    let other = tmp.path().join("unrelated-old");
    for d in [&old, &fresh, &other] {
        fs::create_dir(d).unwrap();
        fs::write(d.join("verify.sqlite3"), b"x").unwrap();
    }
    set_mtime_ago(&old, Duration::from_secs(2 * 3600));
    set_mtime_ago(&other, Duration::from_secs(2 * 3600));
    assert_eq!(backups::remove_stale_verify_dirs(Some(tmp.path())), 1);
    assert!(!old.exists());
    assert!(fresh.exists());
    assert!(other.exists());
}

#[test]
fn pathless_destinations_return_errors_instead_of_panicking() {
    let (_td, conn) = fresh_archive();
    archive::apply_snapshot(&conn, &snapshot(many_msgs(2, 0), vec![], vec![]), Some(1)).unwrap();
    for bad in ["/", "..", "/tmp/.."] {
        assert!(backups::backup(&conn, Path::new(bad)).is_err(), "backup({bad})");
        let v = backups::verify_archive(None, Some(Path::new(bad)), false);
        assert_eq!(v["ok"], false, "verify({bad})");
    }
    let bk_dir = tempfile::tempdir().unwrap();
    let bk = backups::backup(&conn, &bk_dir.path().join("snap.sqlite3.xz")).unwrap();
    let err = backups::restore_backup(&bk, Some(Path::new("/")), false).unwrap_err();
    assert!(err.to_string().contains("not a file path"), "{err}");
    assert!(backups::restore_backup(Path::new("/"), None, false).is_err());
}

#[test]
fn materialized_restore_candidate_is_never_world_readable() {
    let (_td, conn) = fresh_archive();
    let mut msgs = many_msgs(3000, 0);
    for (i, m) in msgs.iter_mut().enumerate() {
        m.content_html = format!(
            "<p>{}</p>",
            format!("{:x}", (i as u64).wrapping_mul(0x9E3779B97F4A7C15)).repeat(40)
        );
    }
    archive::apply_snapshot(&conn, &snapshot(msgs, vec![], vec![]), Some(1)).unwrap();
    let bk_dir = tempfile::tempdir().unwrap();
    let bk = backups::backup(&conn, &bk_dir.path().join("snap.sqlite3.xz")).unwrap();

    let dest_dir = tempfile::tempdir().unwrap();
    let dest = dest_dir.path().join("restored.sqlite3");
    let candidate = dest_dir.path().join("restored.sqlite3.restore-partial");
    let stop = Arc::new(AtomicBool::new(false));
    let bad_mode = Arc::new(AtomicU32::new(0));
    let seen = Arc::new(AtomicU32::new(0));
    let watcher = {
        let (stop, bad_mode, seen, candidate) = (stop.clone(), bad_mode.clone(), seen.clone(), candidate.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(md) = fs::metadata(&candidate) {
                    seen.fetch_add(1, Ordering::Relaxed);
                    let mode = md.permissions().mode() & 0o777;
                    if mode != 0o600 {
                        bad_mode.store(mode, Ordering::Relaxed);
                    }
                }
            }
        })
    };
    let r = backups::restore_backup(&bk, Some(&dest), false).unwrap();
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert_eq!(bad_mode.load(Ordering::Relaxed), 0, "candidate was briefly not 0600");
    assert_eq!(r["messages"], 3000);
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!candidate.exists());
    eprintln!("watcher observed the candidate {} times", seen.load(Ordering::Relaxed));

    fs::write(&candidate, b"stale").unwrap();
    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o644)).unwrap();
    let v = backups::verify_archive(None, Some(&bk), false);
    assert_eq!(v["ok"], true, "{v}");
    backups::restore_backup(&bk, Some(&dest), false).unwrap();
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn corrupt_legacy_backup_is_skipped_and_healthy_ones_compressed() {
    let (_td, conn) = fresh_archive();
    archive::apply_snapshot(&conn, &snapshot(many_msgs(5, 0), vec![], vec![]), Some(1)).unwrap();
    let d = tempfile::tempdir().unwrap();
    let good = d.path().join("archive-20250102-000000.sqlite3");
    backups::backup(&conn, &good).unwrap();
    let corrupt = d.path().join("archive-20250101-000000.sqlite3");
    fs::write(
        &corrupt,
        b"this is not a sqlite database at all, just junk bytes".repeat(100),
    )
    .unwrap();

    let (n, warnings) = backups::compress_old_backups_with_warnings(Some(d.path()));
    assert_eq!(n, 1);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("archive-20250101-000000.sqlite3"), "{warnings:?}");
    assert!(corrupt.exists(), "corrupt legacy file left for inspection");
    assert!(!good.exists());
    assert!(d.path().join("archive-20250102-000000.sqlite3.xz").exists());
    assert_eq!(backups::compress_old_backups_with_warnings(Some(d.path())).0, 0);
}

#[test]
fn backup_if_due_still_rotates_when_a_legacy_backup_is_corrupt() {
    let _g = env_lock();
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", home.path());
    }
    let conn = archive::connect(Some(&home.path().join("archive.sqlite3"))).unwrap();
    archive::apply_snapshot(&conn, &snapshot(many_msgs(5, 0), vec![], vec![]), Some(1)).unwrap();
    let bdir = paths::backups_dir();
    if paths::disk_free_bytes(&bdir) < backups::MIN_FREE_BYTES + (64 << 20) {
        eprintln!("skipping: not enough free disk for backup_if_due");
        return;
    }
    fs::write(bdir.join("archive-20240101-000000.sqlite3"), b"junk".repeat(500)).unwrap();
    let fakes: Vec<PathBuf> = (0..12)
        .map(|i| {
            let p = bdir.join(format!("archive-20250101-0000{i:02}.sqlite3.xz"));
            fs::write(&p, b"fake").unwrap();
            p
        })
        .collect();
    let dest = backups::backup_if_due(&conn, 0.0).unwrap().expect("due");
    assert!(dest.exists());
    for p in &fakes[..6] {
        assert!(!p.exists(), "{} should be rotated away", p.display());
    }
    for p in &fakes[6..] {
        assert!(p.exists(), "{} should be kept", p.display());
    }
    let warn = archive::get_meta(&conn, "backup_warning").unwrap_or_default();
    assert!(warn.contains("archive-20240101-000000.sqlite3"), "{warn}");
    unsafe {
        std::env::remove_var("TEAMS_CLI_HOME");
    }
}

static TZ_LOCK: Mutex<()> = Mutex::new(());

fn with_tz<T>(tz: &str, f: impl FnOnce() -> T) -> T {
    let _g = TZ_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let prev = std::env::var_os("TZ");
    unsafe {
        std::env::set_var("TZ", tz);
    }
    let out = f();
    unsafe {
        match prev {
            Some(v) => std::env::set_var("TZ", v),
            None => std::env::remove_var("TZ"),
        }
    }
    out
}

fn utc_ms(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> i64 {
    DateTime::new(y, mo, d, h, mi, 0, 0)
        .unwrap()
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond()
}

fn local_zoned(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> ZonedDateTime {
    DateTime::new(y, mo, d, h, mi, 0, 0)
        .unwrap()
        .to_zoned_datetime(timeutil::local_tz())
        .unwrap()
}

fn when(v: &str, end: bool, now: &ZonedDateTime) -> i64 {
    timeutil::parse_when_at(Some(v), end, now).unwrap().unwrap()
}

#[test]
fn today_and_yesterday_follow_calendar_days_across_spring_forward() {
    if !Path::new("/usr/share/zoneinfo/America/New_York").exists() {
        return;
    }
    with_tz("America/New_York", || {
        let now = local_zoned(2026, 3, 9, 12, 0);
        assert_eq!(when("yesterday", false, &now), utc_ms(2026, 3, 8, 5, 0));
        assert_eq!(when("yesterday", true, &now), utc_ms(2026, 3, 9, 4, 0));
        assert_eq!(when("today", false, &now), utc_ms(2026, 3, 9, 4, 0));
        assert_eq!(when("today", true, &now), utc_ms(2026, 3, 10, 4, 0));
        let on_dst_day = local_zoned(2026, 3, 8, 20, 0);
        assert_eq!(
            when("today", true, &on_dst_day) - when("today", false, &on_dst_day),
            23 * 3_600_000
        );
    });
}

#[test]
fn today_and_yesterday_follow_calendar_days_across_fall_back() {
    if !Path::new("/usr/share/zoneinfo/America/New_York").exists() {
        return;
    }
    with_tz("America/New_York", || {
        let now = local_zoned(2026, 11, 2, 9, 30);
        assert_eq!(when("yesterday", false, &now), utc_ms(2026, 11, 1, 4, 0));
        assert_eq!(when("yesterday", true, &now), utc_ms(2026, 11, 2, 5, 0));
        assert_eq!(
            when("yesterday", true, &now) - when("yesterday", false, &now),
            25 * 3_600_000
        );
        assert_eq!(when("2026-11-01", true, &now), when("today", false, &now));
    });
}

#[test]
fn bare_date_in_a_midnight_dst_gap_resolves_to_first_valid_instant() {
    if !Path::new("/usr/share/zoneinfo/America/Santiago").exists() {
        return;
    }
    with_tz("America/Santiago", || {
        let first = utc_ms(2026, 9, 6, 4, 0);
        let now = local_zoned(2026, 9, 6, 10, 0);
        assert_eq!(when("2026-09-06", false, &now), first);
        assert_eq!(when("2026-09-05", true, &now), first);
        assert_eq!(when("today", false, &now), first);
        let next_day = local_zoned(2026, 9, 7, 10, 0);
        assert_eq!(when("yesterday", false, &next_day), first);
        assert_eq!(
            timeutil::first_valid_local_ms(&timeutil::local_tz(), date(2026, 9, 6)),
            Some(first)
        );
    });
}

#[test]
fn first_valid_local_ms_is_midnight_when_it_exists() {
    let tz = TimeZone::fixed(Offset::from_seconds(5 * 3600 + 1800).unwrap());
    let d = date(2026, 11, 1);
    assert_eq!(
        timeutil::first_valid_local_ms(&tz, d),
        Some(utc_ms(2026, 10, 31, 18, 30))
    );
}

#[test]
fn atomic_writes_leave_no_temp_files_and_apply_mode() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a.json");
    paths::atomic_write_bytes(&a, b"{}", 0o600).unwrap();
    paths::atomic_write_bytes(&a, b"{\"x\":1}", 0o640).unwrap();
    assert_eq!(fs::read(&a).unwrap(), b"{\"x\":1}");
    assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o640);
    let b = d.path().join("b.bin");
    assert_eq!(paths::atomic_copy_file(&a, &b, 0o600, ".copy-").unwrap(), 7);
    assert_eq!(fs::metadata(&b).unwrap().permissions().mode() & 0o777, 0o600);
    let names: Vec<String> = fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(paths::atomic_copy_file(&d.path().join("missing"), &b, 0o600, ".copy-").is_err());
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
}

#[test]
fn backups_to_keep_caps_migration_backups_and_preserves_restore_safety_copies() {
    let names: Vec<String> = vec![
        "archive-before-v2-20261123-154917.sqlite3.xz",
        "archive-before-v3-20261124-014159.sqlite3.xz",
        "archive-before-v4-20261124-020848.sqlite3.xz",
        "archive-before-v7-20261124-053500.sqlite3.xz",
        "archive-before-v8-20261124-084942.sqlite3.xz",
        "archive-before-restore-20261124-090000.sqlite3.xz",
        "archive-20261124-161754.sqlite3.xz",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let keep = backups::backups_to_keep(&names, 7, 4, 6);
    assert!(keep.contains("archive-before-v8-20261124-084942.sqlite3.xz"));
    assert!(keep.contains("archive-before-v7-20261124-053500.sqlite3.xz"));
    assert!(!keep.contains("archive-before-v4-20261124-020848.sqlite3.xz"));
    assert!(!keep.contains("archive-before-v3-20261124-014159.sqlite3.xz"));
    assert!(!keep.contains("archive-before-v2-20261123-154917.sqlite3.xz"));
    assert!(keep.contains("archive-before-restore-20261124-090000.sqlite3.xz"));
    assert!(keep.contains("archive-20261124-161754.sqlite3.xz"));
}

#[test]
fn ephemeral_record_sources_keep_only_latest_version() {
    let (_td, conn) = fresh_archive();
    let rec = |source: &str, key: &str, v: i64| teams_cli::ingest::extract::RawRecord {
        source: source.to_string(),
        key: key.to_string(),
        data: json!({"v": v}),
    };
    archive::apply_snapshot(
        &conn,
        &snapshot(
            vec![],
            vec![],
            vec![
                rec("streams-replychain-manager/drafts", "d1", 1),
                rec("consumption-horizon-manager/consumption-horizon-history", GROUP, 1),
                rec("message", &format!("{GROUP}/m1"), 1),
            ],
        ),
        Some(10),
    )
    .unwrap();
    archive::apply_snapshot(
        &conn,
        &snapshot(
            vec![],
            vec![],
            vec![
                rec("streams-replychain-manager/drafts", "d1", 2),
                rec("consumption-horizon-manager/consumption-horizon-history", GROUP, 2),
                rec("message", &format!("{GROUP}/m1"), 2),
            ],
        ),
        Some(20),
    )
    .unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM record_versions WHERE source = 'streams-replychain-manager/drafts'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM record_versions WHERE source = 'consumption-horizon-manager/consumption-horizon-history'"
        ),
        1
    );
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM record_versions WHERE source = 'message'"),
        2
    );
}

#[test]
fn prune_old_sync_runs_keeps_recent_and_errors() {
    let (_td, conn) = fresh_archive();
    let now = timeutil::now_ms();
    let old_ts = now - 120 * 86_400_000;
    for i in 0..5 {
        conn.execute(
            "INSERT INTO sync_runs (started_at, finished_at, status) VALUES (?, ?, 'ok')",
            rusqlite::params![old_ts + i, old_ts + i],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO sync_runs (started_at, finished_at, status, message) VALUES (?, ?, 'error', 'boom')",
        rusqlite::params![old_ts, old_ts],
    )
    .unwrap();
    for i in 0..3 {
        conn.execute(
            "INSERT INTO sync_runs (started_at, finished_at, status) VALUES (?, ?, 'ok')",
            rusqlite::params![now - 1000 + i, now - 1000 + i],
        )
        .unwrap();
    }
    let removed = archive::prune_old_sync_runs(&conn, 90, 3).unwrap();
    assert_eq!(removed, 5);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM sync_runs WHERE status = 'error'"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM sync_runs WHERE status = 'ok'"), 3);
}

#[test]
fn status_does_not_treat_migration_backup_as_scheduled_backup() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
    }
    let conn = archive::connect(Some(&td.path().join("archive.sqlite3"))).unwrap();
    let now = timeutil::now_ms();
    conn.execute(
        "INSERT INTO sync_runs (started_at, finished_at, status) VALUES (?, ?, 'ok')",
        rusqlite::params![now, now],
    )
    .unwrap();
    fs::write(
        paths::backups_dir().join("archive-before-v9-20261124-120000.sqlite3.xz"),
        b"migration-only",
    )
    .unwrap();
    let st = teams_cli::query::api::status(&conn).unwrap();
    let problems: Vec<&str> = st["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        problems.iter().any(|p| p.contains("No recent backup")),
        "migration snapshot must not satisfy scheduled backup check: {problems:?}"
    );
}

#[test]
fn wal_checkpoint_bounded_does_not_block_under_active_reader() {
    let td = tempfile::tempdir().unwrap();
    let db_path = td.path().join("archive.sqlite3");
    let rw = archive::connect(Some(&db_path)).unwrap();
    archive::apply_snapshot(&rw, &snapshot(many_msgs(50, 0), vec![], vec![]), Some(1_000)).unwrap();

    let ro = db::connect_ro(Some(&db_path)).unwrap();
    ro.execute_batch("BEGIN;").unwrap();
    let _cnt: i64 = ro.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap();

    archive::apply_snapshot(&rw, &snapshot(many_msgs(50, 100), vec![], vec![]), Some(2_000)).unwrap();

    let t0 = std::time::Instant::now();
    let _ = db::wal_checkpoint_bounded(&rw, Some(1)).unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "bounded checkpoint must not stall on active reader"
    );
    let timeout_after: i64 = rw.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
    assert_eq!(timeout_after, db::BUSY_TIMEOUT_MS);

    ro.execute_batch("COMMIT;").unwrap();
    drop(ro);

    let (busy, _, _) = db::wal_checkpoint_bounded(&rw, Some(1)).unwrap();
    assert_eq!(busy, 0);
}

#[test]
fn sender_mri_variants_uses_loose_scan_and_matches_exact_variants() {
    let (_td, conn) = fresh_archive();
    assert!(
        db::sender_mri_variants(&conn, "11111111-1111-1111-1111-111111111111")
            .unwrap()
            .is_empty()
    );

    let oid = "11111111-1111-1111-1111-111111111111";
    let m1 = msg(GROUP, "1", &format!("8:orgid:{oid}"), "<p>a</p>", 100, "Ada");
    let m2 = msg(GROUP, "2", &format!("8:live:{oid}"), "<p>b</p>", 200, "Ada");
    let m3 = msg(GROUP, "3", BOB, "<p>c</p>", 300, "Bob");
    let m4 = msg(GROUP, "4", "", "<p>d</p>", 400, "");
    archive::apply_snapshot(&conn, &snapshot(vec![m1, m2, m3, m4], vec![], vec![]), Some(1_000)).unwrap();

    let mut got = db::sender_mri_variants(&conn, oid).unwrap();
    got.sort();
    assert_eq!(got, vec![format!("8:live:{oid}"), format!("8:orgid:{oid}")]);
}

#[test]
fn require_data_and_status_counts_match_exact_rows() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
    }
    let conn = archive::connect(Some(&td.path().join("archive.sqlite3"))).unwrap();

    assert_eq!(
        teams_cli::query::api::require_data(&conn).unwrap_err().code,
        "empty_archive"
    );

    let now = timeutil::now_ms();
    conn.execute(
        "INSERT INTO sync_runs (started_at, finished_at, status) VALUES (?, ?, 'error')",
        params![now - 10_000, now - 9_000],
    )
    .unwrap();
    assert_eq!(
        teams_cli::query::api::require_data(&conn).unwrap_err().code,
        "empty_archive"
    );

    let m1 = msg(GROUP, "1", ADA, "<p>old</p>", 1_700_000_001_000, "Ada");
    let mut ev = msg(GROUP, "2", ADA, "", 1_700_000_002_000, "Ada");
    ev.kind = "event".to_string();
    ev.message_type = "ThreadActivity/AddMember".to_string();
    ev.text = "Ada added Bob".to_string();
    archive::apply_snapshot(&conn, &snapshot(vec![m1, ev], vec![], vec![]), Some(1_000)).unwrap();

    let st_no_ok = teams_cli::query::api::status(&conn).unwrap();
    assert_eq!(st_no_ok["counts"]["messages"], 1);
    assert_eq!(st_no_ok["counts"]["events"], 1);
    assert_eq!(st_no_ok["counts"]["preservedAfterTeamsDropped"], 0);
    assert!(st_no_ok["range"]["oldest"].is_string());
    assert_eq!(st_no_ok["range"]["oldest"], st_no_ok["range"]["newest"]);

    let m2 = msg(GROUP, "3", BOB, "<p>new</p>", 1_700_000_005_000, "Bob");
    archive::apply_snapshot(&conn, &snapshot(vec![m2], vec![], vec![]), Some(5_000)).unwrap();
    conn.execute(
        "INSERT INTO sync_runs (started_at, finished_at, status) VALUES (?, ?, 'ok')",
        params![3_000, 5_000],
    )
    .unwrap();
    assert!(teams_cli::query::api::require_data(&conn).is_ok());

    let st_ok = teams_cli::query::api::status(&conn).unwrap();
    assert_eq!(st_ok["counts"]["messages"], 2);
    assert_eq!(st_ok["counts"]["events"], 1);
    assert_eq!(st_ok["counts"]["preservedAfterTeamsDropped"], 1);
    assert_ne!(st_ok["range"]["oldest"], st_ok["range"]["newest"]);
}

#[test]
fn inbox_windowed_batched_summary_matches_unwindowed_semantics() {
    let (_td, conn) = fresh_archive();
    let now = timeutil::now_ms();
    let c_me_last = "19:me-last@thread.v2";
    let c_other_last = "19:other-last@thread.v2";
    let c_empty_sender = "19:empty-sender@thread.v2";

    let mut snap = snapshot(
        vec![
            msg(c_me_last, "1", BOB, "<p>hey</p>", now - 5_000, "Bob"),
            msg(c_me_last, "2", ME, "<p>replied</p>", now - 2_000, "Me"),
            msg(c_other_last, "3", ME, "<p>ping</p>", now - 6_000, "Me"),
            msg(c_other_last, "4", BOB, "<p>pong</p>", now - 1_000, "Bob"),
            msg(c_empty_sender, "5", BOB, "<p>earlier</p>", now - 4_000, "Bob"),
            msg(c_empty_sender, "6", "", "<p>anon</p>", now - 1_000, ""),
        ],
        vec![
            conv(c_me_last, "chat", "Me Last"),
            conv(c_other_last, "chat", "Other Last"),
            conv(c_empty_sender, "chat", "Empty Sender"),
        ],
        vec![],
    );
    snap.me_mri = Some(ME.to_string());
    archive::apply_snapshot(&conn, &snap, Some(now)).unwrap();
    conn.execute(
        "UPDATE conversations SET read_horizon = ?, is_read = NULL, last_from_me = NULL",
        [now - 10_000],
    )
    .unwrap();

    let windowed = teams_cli::query::views::inbox(&conn, Some("7d"), 20).unwrap();
    let full = teams_cli::query::views::inbox(&conn, None, 20).unwrap();

    let unread_ids = |v: &serde_json::Value| -> Vec<String> {
        let mut ids: Vec<String> = v["unreadChats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["chatId"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    let expected = vec![c_empty_sender.to_string(), c_other_last.to_string()];
    assert_eq!(unread_ids(&windowed), expected);
    assert_eq!(unread_ids(&full), expected);
    assert_eq!(windowed["counts"]["unreadChats"], 2);
    assert_eq!(full["counts"]["unreadChats"], 2);
}

#[test]
fn doctor_preserves_check_order_and_flags_unpopulated_archive() {
    let _g = env_lock();
    let td = tempfile::tempdir().unwrap();
    let missing_src = td.path().join("no-teams");
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
        std::env::set_var("TEAMS_CLI_SOURCE", &missing_src);
        std::env::set_var("TEAMS_CLI_PORT", "1");
    }
    let _conn = archive::connect(Some(&td.path().join("archive.sqlite3"))).unwrap();
    let report = teams_cli::doctor::run_diagnostics();
    unsafe {
        std::env::remove_var("TEAMS_CLI_SOURCE");
        std::env::remove_var("TEAMS_CLI_PORT");
    }
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "teams_cache",
            "archive",
            "disk_space",
            "sync",
            "backups",
            "daemon_agent",
            "local_api",
            "archive_data",
            "live_cookies",
            "graph_auth",
            "auto_update",
        ]
    );
    let archive_data = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "archive_data")
        .unwrap();
    assert_eq!(archive_data["ok"], false);
}

#[test]
fn list_backups_sorts_by_mtime_ascending() {
    let td = tempfile::tempdir().unwrap();
    let older = td.path().join("archive-20261124-010000.sqlite3.xz");
    let newer = td.path().join("archive-20261124-020000.sqlite3.xz");
    fs::write(&older, b"a").unwrap();
    fs::write(&newer, b"b").unwrap();
    let now = SystemTime::now();
    fs::File::options()
        .write(true)
        .open(&older)
        .unwrap()
        .set_modified(now - Duration::from_secs(600))
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&newer)
        .unwrap()
        .set_modified(now - Duration::from_secs(60))
        .unwrap();
    let listed = backups::list_backups(Some(td.path()));
    assert_eq!(listed, vec![older, newer]);
}
