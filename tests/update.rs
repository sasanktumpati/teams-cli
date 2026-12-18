use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::thread;
use teams_cli::update::{self, UpdateOptions};
use tiny_http::{Header, Response, Server};

fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in entries {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_str = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_str.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let cksum: u32 = header.iter().map(|&b| b as u32).sum();
        let cksum_str = format!("{cksum:06o}\0 ");
        header[148..156].copy_from_slice(cksum_str.as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.extend(std::iter::repeat_n(0u8, 512 - rem));
        }
    }
    tar.extend(std::iter::repeat_n(0u8, 1024));

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

fn fake_macho(tag: &str) -> Vec<u8> {
    let mut bytes = vec![0xCF, 0xFA, 0xED, 0xFE];
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

#[test]
fn semver_and_tag_helpers() {
    assert_eq!(update::parse_semver("v0.3.0"), Some((0, 3, 0)));
    assert_eq!(update::parse_semver("1.2.3-rc.1"), Some((1, 2, 3)));
    assert_eq!(update::parse_semver("invalid"), None);
    assert!(update::is_newer("0.3.0", "0.3.1"));
    assert!(update::is_newer("0.3.0", "v0.4.0"));
    assert!(!update::is_newer("0.3.0", "0.3.0"));
    assert!(!update::is_newer("0.3.1", "0.3.0"));

    assert_eq!(update::normalize_tag("0.3.0").unwrap(), "v0.3.0");
    assert_eq!(update::normalize_tag("v0.3.0").unwrap(), "v0.3.0");
    assert!(update::normalize_tag("").is_err());
    assert!(update::normalize_tag("../evil").is_err());
}

#[test]
fn trusted_release_urls_and_checksums() {
    assert!(update::is_trusted_release_url(
        "https://api.github.com/repos/sasanktumpati/teams-cli/releases/latest",
        false
    ));
    assert!(update::is_trusted_release_url(
        "https://objects.githubusercontent.com/github-production-release-asset/foo",
        false
    ));
    assert!(!update::is_trusted_release_url("http://github.com/a/b", false));
    assert!(!update::is_trusted_release_url(
        "https://evil.example/teams.tar.gz",
        false
    ));
    assert!(update::is_trusted_release_url("http://127.0.0.1:9999/test", true));

    let digest = hex::encode(Sha256::digest(b"hello"));
    let sums = format!(
        "{digest}  teams-v0.4.0-aarch64-apple-darwin.tar.gz\n\
         0000000000000000000000000000000000000000000000000000000000000000 *other.tar.gz\n"
    );
    assert_eq!(
        update::parse_sha256_for_asset(&sums, "teams-v0.4.0-aarch64-apple-darwin.tar.gz").as_deref(),
        Some(digest.as_str())
    );
    assert!(update::verify_sha256(b"hello", &digest).is_ok());
    assert!(update::verify_sha256(b"tampered", &digest).is_err());
}

#[test]
fn tar_gz_extraction_handles_dot_slash_and_rejects_traversal() {
    let payload = fake_macho("v0.4.0");
    let archive = build_tar_gz(&[("README.md", b"# teams-cli\n"), ("./teams", &payload)]);
    let extracted = update::extract_binary_from_tar_gz(&archive, "teams").unwrap();
    assert_eq!(extracted, payload);
    assert!(update::is_valid_macho(&extracted));

    let bad = build_tar_gz(&[("../teams", &payload)]);
    assert!(update::extract_binary_from_tar_gz(&bad, "teams").is_err());
}

#[test]
fn mock_github_release_check_install_and_checksum_failure() {
    let new_bin = fake_macho("v0.4.0-new");
    let archive = Arc::new(build_tar_gz(&[("README.md", b"hi"), ("teams", &new_bin)]));
    let good_hash = hex::encode(Sha256::digest(&*archive));
    let asset_name = "teams-v0.4.0-aarch64-apple-darwin.tar.gz";

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let base = format!("http://{addr}");

    let archive_srv = archive.clone();
    let base_srv = base.clone();
    let good_hash_srv = good_hash.clone();
    let srv = server.clone();
    let handle = thread::spawn(move || {
        while let Ok(req) = srv.recv() {
            let url = req.url().to_string();
            if url == "/repos/owner/repo/releases/latest" {
                let body = json!({
                    "tag_name": "v0.4.0",
                    "assets": [
                        {"name": asset_name, "browser_download_url": format!("{base_srv}/redirect/{asset_name}")},
                        {"name": "SHA256SUMS.txt", "browser_download_url": format!("{base_srv}/good-sums")}
                    ]
                })
                .to_string();
                let _ = req.respond(Response::from_string(body));
            } else if url == "/repos/owner/repo/releases/tags/v0.4.0-bad" {
                let body = json!({
                    "tag_name": "v0.4.0",
                    "assets": [
                        {"name": asset_name, "browser_download_url": format!("{base_srv}/download/{asset_name}")},
                        {"name": "SHA256SUMS.txt", "browser_download_url": format!("{base_srv}/bad-sums")}
                    ]
                })
                .to_string();
                let _ = req.respond(Response::from_string(body));
            } else if url == format!("/redirect/{asset_name}") {
                let loc = Header::from_bytes("Location", format!("{base_srv}/download/{asset_name}")).unwrap();
                let _ = req.respond(Response::empty(302).with_header(loc));
            } else if url == format!("/download/{asset_name}") {
                let _ = req.respond(Response::from_data((*archive_srv).clone()));
            } else if url == "/good-sums" {
                let _ = req.respond(Response::from_string(format!("{good_hash_srv}  {asset_name}\n")));
            } else if url == "/bad-sums" {
                let _ = req.respond(Response::from_string(format!("{:064x}  {asset_name}\n", 0u8)));
            } else {
                let _ = req.respond(Response::empty(404));
            }
        }
    });

    let td = tempfile::tempdir().unwrap();
    let dest = td.path().join("teams");
    fs::write(&dest, b"old-binary").unwrap();

    let check = update::run_update_with(
        &UpdateOptions {
            check_only: true,
            version: None,
            force: false,
        },
        &base,
        "owner/repo",
        "0.3.0",
        "aarch64-apple-darwin",
        &dest,
        true,
        true,
    )
    .unwrap();
    assert!(check.update_available);
    assert!(!check.updated);
    assert_eq!(fs::read(&dest).unwrap(), b"old-binary");

    let up_to_date = update::run_update_with(
        &UpdateOptions {
            check_only: false,
            version: None,
            force: false,
        },
        &base,
        "owner/repo",
        "0.4.0",
        "aarch64-apple-darwin",
        &dest,
        true,
        true,
    )
    .unwrap();
    assert!(!up_to_date.update_available);
    assert!(!up_to_date.updated);
    assert_eq!(fs::read(&dest).unwrap(), b"old-binary");

    let bad_err = update::run_update_with(
        &UpdateOptions {
            check_only: false,
            version: Some("v0.4.0-bad".to_string()),
            force: true,
        },
        &base,
        "owner/repo",
        "0.3.0",
        "aarch64-apple-darwin",
        &dest,
        true,
        true,
    )
    .unwrap_err();
    assert!(bad_err.contains("SHA-256 mismatch"), "{bad_err}");
    assert_eq!(fs::read(&dest).unwrap(), b"old-binary");

    let installed = update::run_update_with(
        &UpdateOptions {
            check_only: false,
            version: None,
            force: false,
        },
        &base,
        "owner/repo",
        "0.3.0",
        "aarch64-apple-darwin",
        &dest,
        true,
        true,
    )
    .unwrap();
    assert!(installed.updated);
    assert_eq!(installed.sha256.as_deref(), Some(good_hash.as_str()));
    assert_eq!(fs::read(&dest).unwrap(), new_bin);
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);

    server.unblock();
    handle.join().unwrap();
}

#[test]
fn update_cache_cooldown_and_version_bump() {
    let td = tempfile::tempdir().unwrap();
    let cache_path = td.path().join("update-check.json");

    assert!(update::is_check_due(None, 1_000));

    let initial = update::UpdateCheckCache {
        checked_at: 1_000,
        latest_version: Some("0.4.0".to_string()),
        tag: Some("v0.4.0".to_string()),
        last_notice_at: None,
        last_notice_version: None,
        ..Default::default()
    };
    update::save_update_cache(&cache_path, &initial).unwrap();

    assert!(!update::is_check_due(
        Some(&initial),
        1_000 + update::UPDATE_CHECK_INTERVAL_SECS - 1
    ));
    assert!(update::is_check_due(
        Some(&initial),
        1_000 + update::UPDATE_CHECK_INTERVAL_SECS
    ));

    assert_eq!(
        update::take_due_notice(&cache_path, "0.3.1", 2_000).as_deref(),
        Some("0.4.0")
    );
    assert_eq!(update::take_due_notice(&cache_path, "0.3.1", 2_100), None);
    assert_eq!(
        update::take_due_notice(&cache_path, "0.3.1", 2_000 + update::UPDATE_NOTICE_COOLDOWN_SECS - 1),
        None
    );
    assert_eq!(
        update::take_due_notice(&cache_path, "0.3.1", 2_000 + update::UPDATE_NOTICE_COOLDOWN_SECS).as_deref(),
        Some("0.4.0")
    );
    assert_eq!(update::take_due_notice(&cache_path, "0.4.0", 50_000), None);
    assert_eq!(update::take_due_notice(&cache_path, "0.5.0", 50_000), None);

    let mut bumped = update::load_update_cache(&cache_path).unwrap();
    bumped.latest_version = Some("0.4.1".to_string());
    bumped.tag = Some("v0.4.1".to_string());
    update::save_update_cache(&cache_path, &bumped).unwrap();
    assert_eq!(
        update::take_due_notice(&cache_path, "0.3.1", 2_000 + update::UPDATE_NOTICE_COOLDOWN_SECS + 10).as_deref(),
        Some("0.4.1")
    );
}

#[test]
fn update_notice_box_formatting_aligns_cleanly() {
    let plain = update::format_update_notice("0.3.1", "0.4.0", false);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 4);
    let widths: Vec<usize> = lines.iter().map(|l| l.chars().count()).collect();
    assert!(widths.iter().all(|&w| w == widths[0]), "{plain}");
    assert!(plain.contains("Update available: v0.3.1 -> v0.4.0"));
    assert!(plain.contains("Run `teams update` to upgrade"));
    assert!(!plain.contains('\x1b'));

    let colored = update::format_update_notice("v0.3.1", "v1.12.10", true);
    assert_eq!(colored.lines().count(), 4);
    assert!(colored.contains('\x1b'));
    assert!(colored.contains("v0.3.1"));
    assert!(colored.contains("v1.12.10"));
    assert!(colored.contains("teams update"));
}

#[test]
fn refresh_update_cache_records_release_and_preserves_state_on_error() {
    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = server.server_addr().to_ip().unwrap();
    let base = format!("http://{addr}");

    let srv = server.clone();
    let handle = thread::spawn(move || {
        while let Ok(req) = srv.recv() {
            match req.url() {
                "/repos/owner/ok/releases/latest" => {
                    let body = json!({"tag_name": "v0.4.2", "assets": []}).to_string();
                    let _ = req.respond(Response::from_string(body));
                }
                _ => {
                    let _ = req.respond(Response::empty(500));
                }
            }
        }
    });

    let td = tempfile::tempdir().unwrap();
    let cache_path = td.path().join("update-check.json");

    let ok = update::refresh_update_cache_with(&base, "owner/ok", &cache_path, 10_000, true).unwrap();
    assert_eq!(ok.checked_at, 10_000);
    assert_eq!(ok.latest_version.as_deref(), Some("0.4.2"));
    assert_eq!(ok.tag.as_deref(), Some("v0.4.2"));

    assert!(update::refresh_update_cache_with(&base, "owner/fail", &cache_path, 20_000, true).is_err());
    let after_err = update::load_update_cache(&cache_path).unwrap();
    assert_eq!(after_err.checked_at, 20_000);
    assert_eq!(after_err.latest_version.as_deref(), Some("0.4.2"));
    assert_eq!(after_err.tag.as_deref(), Some("v0.4.2"));

    server.unblock();
    handle.join().unwrap();
}

#[test]
fn update_notice_modes_respect_json_and_machine_commands() {
    use clap::Parser;
    use teams_cli::cli::{Cli, UpdateNoticeMode};

    let mode = |args: &[&str]| Cli::parse_from(args).command.unwrap().update_notice_mode();
    assert_eq!(mode(&["teams", "inbox"]), UpdateNoticeMode::Full);
    assert_eq!(mode(&["teams", "inbox", "--json"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "status"]), UpdateNoticeMode::CheckOnly);
    assert_eq!(mode(&["teams", "status", "--json"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "sync"]), UpdateNoticeMode::Full);
    assert_eq!(mode(&["teams", "sync", "--notify"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "sync", "--json"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "update", "--check"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "daemon", "run"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "daemon", "status"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "daemon", "logs"]), UpdateNoticeMode::Full);
    assert_eq!(mode(&["teams", "daemon", "logs", "--follow"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "archive", "backup"]), UpdateNoticeMode::Full);
    assert_eq!(mode(&["teams", "archive", "verify", "--json"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "debug", "stores"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "docs"]), UpdateNoticeMode::None);
    assert_eq!(
        mode(&["teams", "__complete", "--shell", "fish", "--", "messages", ""]),
        UpdateNoticeMode::None
    );
    assert_eq!(mode(&["teams", "token", "list"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "token", "create", "ci"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "completions", "zsh"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "chat", "export", "General"]), UpdateNoticeMode::None);
    assert_eq!(
        mode(&["teams", "msg", "send", "48:notes", "hi"]),
        UpdateNoticeMode::Full
    );
    assert_eq!(
        mode(&["teams", "msg", "send", "48:notes", "hi", "--json"]),
        UpdateNoticeMode::None
    );
    assert_eq!(mode(&["teams", "auth"]), UpdateNoticeMode::None);
    assert_eq!(mode(&["teams", "update", "--auto", "status"]), UpdateNoticeMode::None);
}

#[test]
fn background_auto_update_installs_newer_releases_and_respects_guardrails() {
    assert!(update::auto_update_enabled_for(None) || update::update_check_disabled());
    assert!(!update::is_managed_install_path(std::path::Path::new(
        "/Users/me/repo/target/debug/teams"
    )));
    assert!(!update::is_managed_install_path(std::path::Path::new("/tmp/teams")));
    assert!(update::is_managed_install_path(std::path::Path::new(
        "/Users/me/.local/bin/teams"
    )));

    let target = "aarch64-apple-darwin";
    let new_bin = fake_macho("auto-v1.0.0");
    let asset = format!("teams-v1.0.0-{target}.tar.gz");
    let tarball = build_tar_gz(&[("teams", &new_bin)]);
    let digest = hex::encode(Sha256::digest(&tarball));
    let sums = format!("{digest}  {asset}\n");

    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let base = format!("http://{}", server.server_addr());
    let base_bg = base.clone();
    let srv = Arc::clone(&server);
    let asset_bg = asset.clone();
    let handle = thread::spawn(move || {
        for _ in 0..12 {
            let Ok(req) = srv.recv() else { break };
            let url = req.url().to_string();
            let ct = Header::from_bytes("Content-Type", "application/json").unwrap();
            if url == "/repos/owner/repo/releases/latest" || url == "/repos/owner/repo/releases/tags/v1.0.0" {
                let body = json!({
                    "tag_name": "v1.0.0",
                    "published_at": "1970-01-01T01:00:00Z",
                    "assets": [
                        {"name": asset_bg, "browser_download_url": format!("{base_bg}/dl/{asset_bg}")},
                        {"name": "SHA256SUMS.txt", "browser_download_url": format!("{base_bg}/dl/SHA256SUMS.txt")}
                    ]
                })
                .to_string();
                let _ = req.respond(Response::from_string(body).with_header(ct));
            } else if url == format!("/dl/{asset_bg}") {
                let _ = req.respond(Response::from_data(tarball.clone()));
            } else if url == "/dl/SHA256SUMS.txt" {
                let _ = req.respond(Response::from_string(sums.clone()));
            } else {
                let _ = req.respond(Response::empty(404));
            }
        }
    });

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let td = tempfile::tempdir().unwrap();
    let prev_home = std::env::var_os("TEAMS_CLI_HOME");
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
    }
    struct HomeGuard(Option<std::ffi::OsString>);
    impl Drop for HomeGuard {
        fn drop(&mut self) {
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("TEAMS_CLI_HOME", v),
                    None => std::env::remove_var("TEAMS_CLI_HOME"),
                }
            }
        }
    }
    let _home_guard = HomeGuard(prev_home);
    let cache_path = td.path().join("update-check.json");
    let lock_path = td.path().join("update.lock");
    let bin_path = td.path().join("teams");
    fs::write(&bin_path, fake_macho("old-v0.5.4")).unwrap();
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();

    update::save_update_cache(
        &cache_path,
        &update::UpdateCheckCache {
            checked_at: 100,
            auto_update: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let skipped = update::run_background_check_with(
        &base,
        "owner/repo",
        &cache_path,
        &lock_path,
        "0.5.4",
        target,
        &bin_path,
        10_000,
        true,
        true,
        false,
        None,
    );
    assert!(skipped.is_none());
    assert_eq!(fs::read(&bin_path).unwrap(), fake_macho("old-v0.5.4"));

    update::save_update_cache(
        &cache_path,
        &update::UpdateCheckCache {
            checked_at: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let skipped_dev = update::run_background_check_with(
        &base,
        "owner/repo",
        &cache_path,
        &lock_path,
        "0.5.4",
        target,
        &bin_path,
        11_000,
        true,
        true,
        true,
        None,
    );
    assert!(skipped_dev.is_none());

    let skipped_young = update::run_background_check_with(
        &base,
        "owner/repo",
        &cache_path,
        &lock_path,
        "0.5.4",
        target,
        &bin_path,
        3_600 + update::AUTO_UPDATE_MIN_RELEASE_AGE_SECS - 1,
        true,
        true,
        false,
        None,
    );
    assert!(skipped_young.is_none());
    assert_eq!(fs::read(&bin_path).unwrap(), fake_macho("old-v0.5.4"));

    let installed = update::run_background_check_with(
        &base,
        "owner/repo",
        &cache_path,
        &lock_path,
        "0.5.4",
        target,
        &bin_path,
        3_600 + update::AUTO_UPDATE_MIN_RELEASE_AGE_SECS,
        true,
        true,
        false,
        None,
    )
    .unwrap();
    assert!(installed.updated);
    assert_eq!(fs::read(&bin_path).unwrap(), new_bin);
    let saved = update::load_update_cache(&cache_path).unwrap();
    assert_eq!(saved.last_auto_updated_from.as_deref(), Some("0.5.4"));
    assert_eq!(saved.last_auto_updated_to.as_deref(), Some("1.0.0"));
    assert_eq!(saved.last_auto_update_error, None);

    server.unblock();
    handle.join().unwrap();
}
