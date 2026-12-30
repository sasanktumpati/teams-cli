use crate::cli::CliError;
use crate::live::error::LiveErrorKind;
use crate::{formatters, paths, timeutil};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{self, IsTerminal};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::time::{Duration, Instant};

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS settings(id INTEGER PRIMARY KEY CHECK(id=1), mode TEXT NOT NULL);
    INSERT OR IGNORE INTO settings VALUES(1,'off');
    CREATE TABLE IF NOT EXISTS counts(
        day TEXT, command TEXT, caller TEXT, outcome TEXT, calls INTEGER, elapsed_ms INTEGER,
        PRIMARY KEY(day,command,caller,outcome)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS recent(
        id INTEGER PRIMARY KEY, day TEXT, caller TEXT, outcome TEXT, argv TEXT
    );";

fn open(create: bool) -> Result<Option<Connection>, String> {
    let home = if create { paths::home() } else { paths::home_path() };
    let path = home.join("stats.sqlite3");
    if create {
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.to_string()),
            _ => {}
        }
    }
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
        Ok(m) if !m.is_file() || m.permissions().mode() & 0o077 != 0 => {
            return Err("Expected a private, regular stats.sqlite3 file".into());
        }
        _ => {}
    }
    let db = Connection::open_with_flags(
        home.canonicalize().map_err(|e| e.to_string())?.join("stats.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_millis(250)).map_err(|e| e.to_string())?;
    db.pragma_update(None, "secure_delete", true)
        .map_err(|e| e.to_string())?;
    if create {
        db.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    }
    Ok(Some(db))
}

fn mode(db: &Connection) -> rusqlite::Result<String> {
    db.query_row("SELECT mode FROM settings WHERE id=1", [], |r| r.get(0))
}

fn contains_named_token(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(pos) = rest.find("tc_") {
        let after = &rest[pos + 3..];
        let hex_len = after.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        if hex_len >= 12 {
            return true;
        }
        rest = after;
    }
    false
}

fn contains_jwt(arg: &str) -> bool {
    let mut rest = arg;
    while let Some(pos) = rest.find("eyJ") {
        let cand: &str = rest[pos..]
            .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
            .next()
            .unwrap_or("");
        let mut parts = cand.split('.');
        if let (Some(a), Some(b), Some(c), None) = (parts.next(), parts.next(), parts.next(), parts.next())
            && a.len() >= 8
            && b.len() >= 8
            && !c.is_empty()
        {
            return true;
        }
        rest = &rest[pos + 3..];
    }
    false
}

fn contains_bearer_prefix(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(pos) = rest.find("bearer") {
        let after = &rest[pos + 6..];
        if after.chars().next().is_some_and(|c| c.is_ascii_whitespace()) {
            return true;
        }
        rest = after;
    }
    false
}

fn arguments(command: &str) -> Option<String> {
    if matches!(command.split_whitespace().next(), Some("token" | "auth")) {
        return None;
    }
    let mut args = vec!["teams".to_string()];
    let mut remaining = 4096usize;
    for arg in std::env::args_os().skip(1) {
        let arg = arg.into_string().ok()?;
        remaining = remaining.checked_sub(arg.len() + 1)?;
        let lower = arg.to_ascii_lowercase();
        if contains_named_token(&lower)
            || contains_jwt(&arg)
            || contains_bearer_prefix(&lower)
            || [
                "token",
                "password",
                "passwd",
                "secret",
                "authorization",
                "api_key",
                "api-key",
                "apikey",
                "cookie",
                "sig=",
                "://",
                "-----begin",
            ]
            .iter()
            .any(|s| lower.contains(s))
        {
            return None;
        }
        args.push(arg);
    }
    serde_json::to_string(&args).ok()
}

pub struct Invocation {
    start: Instant,
    command: String,
    caller: &'static str,
    raw: bool,
}

const AGENT_TRUTHY_ENV: &[&str] = &[
    "CURSOR_AGENT",
    "CLAUDECODE",
    "CODEX_CI",
    "OPENCODE",
    "AIDER",
    "GEMINI_CLI",
    "GROK_AGENT",
];

const AGENT_PRESENT_ENV: &[&str] = &[
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_AGENT_SDK_VERSION",
    "CODEX_SANDBOX",
    "CODEX_THREAD_ID",
    "T3_THREAD_ID",
    "CURSOR_CONVERSATION_ID",
];

fn detect_caller() -> Option<&'static str> {
    if let Ok(explicit) = std::env::var("TEAMS_CLI_CALLER") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return match trimmed.to_ascii_lowercase().as_str() {
                "internal" => None,
                "agent" => Some("agent"),
                "human" => Some("human"),
                _ => Some("unknown"),
            };
        }
    }
    if AGENT_TRUTHY_ENV.iter().any(|name| paths::env_is_truthy(name))
        || AGENT_PRESENT_ENV
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    {
        return Some("agent");
    }
    if !paths::env_is_truthy("CI") && io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Some("human");
    }
    Some("unknown")
}

impl Invocation {
    pub fn start(mut cmd: &clap::Command) -> Option<Self> {
        let caller = detect_caller()?;
        let mut names = Vec::new();
        for word in std::env::args_os().skip(1) {
            let Some(sub) = word.to_str().and_then(|s| cmd.find_subcommand(s)) else {
                break;
            };
            names.push(sub.get_name());
            cmd = sub;
        }
        let command = if names.is_empty() {
            if std::env::args_os().nth(1).and_then(|s| s.into_string().ok()).as_deref() == Some("--skill") {
                "skill".to_string()
            } else {
                "teams".to_string()
            }
        } else {
            names.join(" ")
        };
        if matches!(
            command.as_str(),
            "stats" | "__complete" | "debug trace" | "daemon run" | "help"
        ) {
            return None;
        }
        let db = open(false).ok()??;
        let setting = mode(&db).ok()?;
        if setting == "off" {
            return None;
        }
        Some(Self {
            start: Instant::now(),
            command,
            caller,
            raw: setting == "raw",
        })
    }

    pub fn parse_error(&self, error: &clap::Error) {
        let outcome = match error.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => return,
            ErrorKind::InvalidSubcommand => "unknown_subcommand",
            ErrorKind::UnknownArgument => match error.get(ContextKind::InvalidArg) {
                Some(ContextValue::String(s)) if s.starts_with('-') => "unknown_flag",
                _ => "unexpected_argument",
            },
            ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => "missing_subcommand",
            ErrorKind::MissingRequiredArgument | ErrorKind::TooFewValues => "missing_argument",
            ErrorKind::ArgumentConflict => "conflicting_arguments",
            ErrorKind::InvalidValue | ErrorKind::ValueValidation => "invalid_value",
            _ => "invalid_invocation",
        };
        let _ = self.record(outcome);
    }

    pub fn finish(self, result: &Result<i32, CliError>) {
        let outcome = match result {
            Ok(0) => "ok",
            Ok(_) if self.command == "doctor" => "check_failed",
            Ok(_) => "nonzero",
            Err(CliError::Live(e)) if e.kind == LiveErrorKind::BadInput => "bad_input",
            Err(CliError::Api(e)) if e.status == 400 => "bad_input",
            Err(CliError::Api(_)) => "api_error",
            Err(CliError::Live(_)) => "live_error",
            _ => "runtime_error",
        };
        let _ = self.record(outcome);
    }

    fn record(&self, outcome: &str) -> rusqlite::Result<()> {
        let elapsed = self.start.elapsed().as_millis() as i64;
        let Ok(Some(mut db)) = open(false) else { return Ok(()) };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let setting = mode(&tx)?;
        if setting == "off" {
            return Ok(());
        }
        let day = timeutil::day(Some(timeutil::now_ms()));
        tx.execute(
            "INSERT INTO counts VALUES(?1,?2,?3,?4,1,?5)
             ON CONFLICT(day,command,caller,outcome) DO UPDATE SET
             calls=calls+1,elapsed_ms=elapsed_ms+excluded.elapsed_ms",
            params![day, self.command, self.caller, outcome, elapsed],
        )?;
        if self.raw
            && setting == "raw"
            && let Some(argv) = arguments(&self.command)
        {
            tx.execute(
                "INSERT INTO recent(day,caller,outcome,argv) VALUES(?,?,?,?)",
                params![day, self.caller, outcome, argv],
            )?;
            let prune_sql = if outcome == "ok" {
                "DELETE FROM recent WHERE outcome = 'ok' AND id NOT IN (SELECT id FROM recent WHERE outcome = 'ok' ORDER BY id DESC LIMIT 100)"
            } else {
                "DELETE FROM recent WHERE outcome != 'ok' AND id NOT IN (SELECT id FROM recent WHERE outcome != 'ok' ORDER BY id DESC LIMIT 100)"
            };
            tx.execute(prune_sql, [])?;
        }
        tx.commit()
    }
}

fn start_day(since: Option<&str>) -> Result<String, String> {
    let Some(raw) = since else { return Ok(String::new()) };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok(String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "today" {
        return Ok(timeutil::local_now().date().to_string());
    }
    if lower == "yesterday" {
        return timeutil::local_now()
            .date()
            .yesterday()
            .map(|d| d.to_string())
            .map_err(|e| e.to_string());
    }
    if let Some(days) = lower
        .strip_suffix('d')
        .and_then(|n| n.parse::<i64>().ok())
        .filter(|n| *n > 0)
    {
        return timeutil::local_now()
            .date()
            .checked_sub(jiff::Span::new().try_days(days - 1).map_err(|e| e.to_string())?)
            .map(|d| d.to_string())
            .map_err(|e| e.to_string());
    }
    if let Some(weeks) = lower
        .strip_suffix('w')
        .and_then(|n| n.parse::<i64>().ok())
        .filter(|n| *n > 0)
        && let Some(days) = weeks.checked_mul(7)
    {
        return timeutil::local_now()
            .date()
            .checked_sub(jiff::Span::new().try_days(days - 1).map_err(|e| e.to_string())?)
            .map(|d| d.to_string())
            .map_err(|e| e.to_string());
    }
    if let Ok(date) = trimmed.parse::<jiff::civil::Date>() {
        return Ok(date.to_string());
    }
    Err("Use --since today, yesterday, all, a positive number of days/weeks (7d, 2w), or YYYY-MM-DD.".into())
}

fn report(db: &Connection, since: &str, errors: bool, raw: bool) -> rusqlite::Result<Value> {
    let mut query = db.prepare(
        "SELECT command,caller,sum(n),sum(ms),sum(CASE WHEN outcome!='ok' THEN n ELSE 0 END),
                json_group_object(outcome,n)
         FROM (SELECT command,caller,outcome,sum(calls) n,sum(elapsed_ms) ms FROM counts
               WHERE day>=?1 AND (?2=0 OR outcome!='ok') GROUP BY command,caller,outcome)
         GROUP BY command,caller ORDER BY sum(n) DESC,command,caller",
    )?;
    let mut total = 0_i64;
    let mut failed = 0_i64;
    let mut invalid = 0_i64;
    let rows = query
        .query_map(params![since, errors], |r| {
            let n: i64 = r.get(2)?;
            let ms: i64 = r.get(3)?;
            let failures: i64 = r.get(4)?;
            total += n;
            failed += failures;
            let outcomes: std::collections::BTreeMap<String, i64> =
                serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
            let misuse = failures
                - ["live_error", "api_error", "runtime_error", "check_failed", "nonzero"]
                    .iter()
                    .filter_map(|key| outcomes.get(*key))
                    .sum::<i64>();
            invalid += misuse;
            let mut row = json!({
                "command": r.get::<_, String>(0)?,
                "caller": r.get::<_, String>(1)?,
                "calls": n,
                "errors": failures,
                "usageErrors": misuse,
                "avgMs": if n > 0 { ms / n } else { 0 },
                "outcomes": outcomes,
            });
            if !errors {
                row["errorRatePct"] = json!(if n > 0 { 100.0 * failures as f64 / n as f64 } else { 0.0 });
            }
            Ok(row)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = json!({
        "mode": mode(db)?,
        "calls": total,
        "errors": failed,
        "usageErrors": invalid,
        "commands": rows,
    });
    if raw {
        let mut recent = db.prepare(
            "SELECT day,caller,outcome,argv FROM recent
            WHERE day>=?1 AND (?2=0 OR outcome!='ok') ORDER BY id DESC LIMIT 100",
        )?;
        let history = recent
            .query_map(params![since, errors], |r| {
                let argv: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default();
                Ok(json!({
                    "day": r.get::<_, String>(0)?,
                    "caller": r.get::<_, String>(1)?,
                    "outcome": r.get::<_, String>(2)?,
                    "argv": argv,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        result["recent"] = json!(history);
    }
    Ok(result)
}

fn manage(db: &mut Connection, action: Option<&str>, since: &str, errors: bool, raw: bool) -> rusqlite::Result<Value> {
    if action == Some("reset") {
        db.execute_batch("BEGIN IMMEDIATE; DELETE FROM recent; DELETE FROM counts; COMMIT;")?;
    } else if let Some(action) = action {
        let setting = if action == "on" && raw { "raw" } else { action };
        db.execute("UPDATE settings SET mode=?1 WHERE id=1", [setting])?;
    }
    if action.is_some() {
        return Ok(json!({"mode":mode(db)?, "reset":action==Some("reset")}));
    }
    report(db, since, errors, raw)
}

pub(crate) fn summary_json(since: Option<&str>, errors: bool, raw: bool) -> Result<Value, String> {
    let day = start_day(since)?;
    let Some(db) = open(false)? else {
        let mut result = json!({"mode": "off", "calls": 0, "errors": 0, "usageErrors": 0, "commands": []});
        if raw {
            result["recent"] = json!([]);
        }
        return Ok(result);
    };
    report(&db, &day, errors, raw).map_err(|e| e.to_string())
}

pub(crate) fn run(
    action: Option<&str>,
    since: Option<&str>,
    errors: bool,
    raw: bool,
    json: bool,
) -> Result<(), CliError> {
    if raw && matches!(action, Some("reset" | "off")) {
        return Err(CliError::Live(crate::live::error::LiveError::bad(
            "Use --raw with stats or stats on.",
        )));
    }
    let day = start_day(since).map_err(|e| CliError::Live(crate::live::error::LiveError::bad(e)))?;
    let mut db = match open(action == Some("on")).map_err(CliError::Runtime)? {
        Some(db) => db,
        None => {
            let db = Connection::open_in_memory().map_err(|e| CliError::Runtime(e.to_string()))?;
            db.execute_batch(SCHEMA).map_err(|e| CliError::Runtime(e.to_string()))?;
            db
        }
    };
    let data = manage(&mut db, action, &day, errors, raw).map_err(|e| CliError::Runtime(e.to_string()))?;
    if json {
        formatters::print_json(&data);
        return Ok(());
    }
    println!("Local usage statistics: {}", data["mode"].as_str().unwrap_or_default());
    if action == Some("on") && raw {
        println!("Recent arguments may include private messages. Use `teams stats on` for counts only.");
    }
    if (action == Some("off") || (action == Some("on") && !raw))
        && db
            .query_row("SELECT EXISTS(SELECT 1 FROM recent)", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            != 0
    {
        println!("Previously saved raw arguments are still stored locally. Run `teams stats reset` to delete them.");
    }
    if action == Some("reset") {
        println!("Cleared counts and recent arguments.");
    }
    if let Some(rows) = data["commands"].as_array() {
        println!(
            "{} calls, {} errors ({} usage errors)",
            data["calls"], data["errors"], data["usageErrors"]
        );
        for row in rows {
            let rate = row["errorRatePct"]
                .as_f64()
                .map(|r| format!(" ({r:.1}%)"))
                .unwrap_or_default();
            println!(
                "{:<24} {:<8} {} calls, {} errors{}, {} ms avg  {}",
                row["command"].as_str().unwrap_or_default(),
                row["caller"].as_str().unwrap_or_default(),
                row["calls"],
                row["errors"],
                rate,
                row["avgMs"],
                row["outcomes"]
            );
        }
    }
    if let Some(rows) = data["recent"].as_array() {
        for row in rows {
            println!("{row}");
        }
    }
    Ok(())
}
