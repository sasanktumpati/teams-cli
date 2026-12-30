use crate::cli::CliError;
use crate::paths;
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Instant;

const FILE: &str = "trace.jsonl";
const SWITCH: &str = "trace.enabled";
const LIMIT: u64 = 2_000_000;

fn env_override() -> Option<bool> {
    let val = std::env::var("TEAMS_CLI_TRACE").ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(!matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    ))
}

fn enabled() -> bool {
    if let Some(flag) = env_override() {
        return flag;
    }
    if cfg!(test) && std::env::var_os("TEAMS_CLI_HOME").is_none() {
        return false;
    }
    paths::log_dir_path().join(SWITCH).is_file()
}

pub(crate) fn configure(mode: &str) -> io::Result<()> {
    let marker = paths::log_dir_path().join(SWITCH);
    match mode {
        "on" => {
            open_log(&paths::log_dir().join(FILE))?;
            paths::atomic_write_bytes(&marker, b"", 0o600)?;
        }
        "off" => match fs::remove_file(&marker) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        },
        _ => {}
    }
    let state = if marker.is_file() { "on" } else { "off" };
    println!("Persistent tracing: {state}");
    match env_override() {
        Some(true) => println!("TEAMS_CLI_TRACE also enables tracing for this process."),
        Some(false) => println!("TEAMS_CLI_TRACE disables tracing for this process."),
        None => {}
    }
    println!("Trace file: {}", paths::log_dir_path().join(FILE).display());
    Ok(())
}

fn open_log(path: &Path) -> io::Result<fs::File> {
    if let Ok(meta) = path.symlink_metadata()
        && (!meta.is_file() || meta.permissions().mode() & 0o077 != 0)
    {
        return Err(io::Error::other("Expected a private, regular trace file"));
    }
    OpenOptions::new().append(true).create(true).mode(0o600).open(path)
}

fn append(dir: &Path, mut line: Vec<u8>) -> io::Result<()> {
    let path = dir.join(FILE);
    let mut file = open_log(&path)?;
    let meta = file.metadata()?;
    if meta.len() >= LIMIT && file.try_lock().is_ok() {
        if path.symlink_metadata()?.ino() == meta.ino() {
            fs::rename(&path, dir.join("trace.jsonl.1"))?;
        }
        file = open_log(&path)?;
    }
    line.push(b'\n');
    file.write_all(&line)
}

fn record(event: &'static str, fields: impl FnOnce() -> Value) {
    if !enabled() {
        return;
    }
    let mut entry = fields();
    entry["event"] = json!(event);
    entry["time"] = json!(jiff::Timestamp::now().to_string());
    entry["version"] = json!(crate::VERSION);
    entry["pid"] = json!(std::process::id());
    entry["thread"] = json!(format!("{:?}", std::thread::current().id()));
    if let Ok(line) = serde_json::to_vec(&entry) {
        let _ = append(&paths::log_dir(), line);
    }
}

pub(crate) fn note(event: &'static str) {
    record(event, || json!({}));
}

fn io_error_kind(io_err: &io::Error) -> &'static str {
    if let Some(ureq_err) = io_err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()) {
        return network_error_kind(ureq_err);
    }
    match io_err.kind() {
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown => "connect",
        _ => "io",
    }
}

fn network_error_kind(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::HostNotFound => "dns",
        ureq::Error::ConnectionFailed | ureq::Error::ConnectProxyFailed(_) => "connect",
        ureq::Error::Tls(_) | ureq::Error::Pem(_) | ureq::Error::Rustls(_) | ureq::Error::TlsRequired => "tls",
        ureq::Error::Protocol(_) | ureq::Error::Http(_) | ureq::Error::LargeResponseHeader(_, _) => "protocol",
        ureq::Error::Io(io_err) => io_error_kind(io_err),
        _ => "other",
    }
}

pub(crate) fn network_error_event(event: &'static str, err: &ureq::Error) {
    let kind = network_error_kind(err);
    record(event, || json!({"kind": kind}));
}

pub(crate) fn network_error(err: &ureq::Error) {
    network_error_event("live.network_error", err);
}

pub(crate) fn io_network_error(err: &io::Error) {
    let kind = io_error_kind(err);
    record("live.network_error", || json!({"kind": kind}));
}

pub(crate) fn response(event: &'static str, status: u16) {
    record(event, || json!({"status": status}));
}

pub(crate) fn download_response(status: u16, hop: usize, head: bool, sharepoint: bool) {
    record(
        "download.response",
        || json!({"status": status, "hop": hop, "method": if head { "HEAD" } else { "GET" }, "sharepoint": sharepoint}),
    );
}

pub(crate) fn read_failure(timeout: bool, received: u64, expected: Option<u64>) {
    record(
        "download.read_error",
        || json!({"timeout": timeout, "received": received, "expected": expected}),
    );
}

pub(crate) fn failure(event: &'static str, status: u16, code: &str, retry: Option<u64>) {
    record(event, || {
        let category = match code {
            "teams_session_expired"
            | "live_auth_unavailable"
            | "auth_error"
            | "unauthorized"
            | "scope_required"
            | "chat_not_allowed"
            | "writes_disabled"
            | "rate_limited"
            | "upstream_error"
            | "internal"
            | "not_found"
            | "bad_param"
            | "ambiguous_target" => code,
            _ => "other",
        };
        json!({"status": status, "code": category, "retry_after_secs": retry})
    });
}

pub struct CommandTrace(Option<Instant>);

impl CommandTrace {
    pub fn start(mut matches: &clap::ArgMatches) -> Self {
        if matches
            .subcommand_matches("debug")
            .is_some_and(|m| m.subcommand_name() == Some("trace"))
        {
            return Self(None);
        }
        record("cli.start", || {
            let mut names = Vec::new();
            if matches
                .try_get_one::<bool>("skill")
                .ok()
                .flatten()
                .copied()
                .unwrap_or(false)
            {
                names.push("--skill");
            }
            while let Some((name, sub)) = matches.subcommand() {
                names.push(name);
                matches = sub;
            }
            json!({"command": names.join(" ")})
        });
        Self(Some(Instant::now()))
    }

    pub fn finish(self, result: &Result<i32, CliError>) {
        let Some(start) = self.0 else { return };
        let exit = match result {
            Ok(code) => *code,
            Err(CliError::Live(e)) => {
                failure("cli.live_error", e.http_status(), &e.code, e.retry_after_secs);
                e.cli_exit_code()
            }
            Err(CliError::Api(e)) => {
                failure("cli.api_error", e.status, &e.code, None);
                2
            }
            Err(CliError::Runtime(_)) => {
                note("cli.runtime_error");
                1
            }
        };
        record(
            "cli.finish",
            || json!({"exit": exit, "elapsed_ms": start.elapsed().as_millis()}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_private_log_and_skips_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(FILE);
        open_log(&path).unwrap().set_len(LIMIT).unwrap();
        append(temp.path(), b"{}".to_vec()).unwrap();
        let old = temp.path().join("trace.jsonl.1");
        assert_eq!(old.metadata().unwrap().len(), LIMIT);
        assert_eq!(fs::read(&path).unwrap(), b"{}\n");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&old, path).unwrap();
        assert!(append(temp.path(), b"{}".to_vec()).is_err());
        assert_eq!(old.metadata().unwrap().len(), LIMIT);
    }

    #[test]
    fn classifies_network_errors_without_leaking_details() {
        assert_eq!(network_error_kind(&ureq::Error::HostNotFound), "dns");
        assert_eq!(network_error_kind(&ureq::Error::ConnectionFailed), "connect");
        assert_eq!(
            network_error_kind(&ureq::Error::Timeout(ureq::Timeout::Connect)),
            "timeout"
        );
        assert_eq!(network_error_kind(&ureq::Error::Tls("handshake")), "tls");
        assert_eq!(
            network_error_kind(&ureq::Error::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "secret-host.example"
            ))),
            "connect"
        );
        assert_eq!(
            network_error_kind(&ureq::Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "secret-host.example"
            ))),
            "timeout"
        );
        assert_eq!(
            network_error_kind(&ureq::Error::Io(io::Error::other("secret-host.example"))),
            "io"
        );
        assert_eq!(
            network_error_kind(&ureq::Error::BadUri("https://secret.example/token=abc".into())),
            "other"
        );
        assert_eq!(
            io_error_kind(&io::Error::other(ureq::Error::Timeout(ureq::Timeout::RecvBody))),
            "timeout"
        );
        assert_eq!(
            io_error_kind(&io::Error::new(io::ErrorKind::NetworkDown, "secret.example")),
            "connect"
        );
    }
}
