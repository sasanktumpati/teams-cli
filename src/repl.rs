use crate::cli::{CliError, load_file_paths, load_media_paths};
use crate::doctor;
use crate::ingest::sync;
use crate::live::clients::{ams, sharepoint};
use crate::live::compose::{BodyFormat, Importance};
use crate::live::cookies;
use crate::live::fetch::{self, FetchOptions};
use crate::live::policy::{self, Principal};
use crate::live::service::backfill::{BackfillRequest, DEFAULT_BACKFILL_MAX_PAGES, DEFAULT_BACKFILL_PAGE_SIZE};
use crate::live::service::chats::{ChatStateRequest, CreateChatRequest, MemberChangeRequest, RenameChatRequest};
use crate::live::service::messages::{
    DeleteDraftRequest, DraftRequest, EditMessageRequest, ForwardMessageRequest, MAX_FILES_PER_MESSAGE,
    MAX_IMAGES_PER_MESSAGE, MessageActionRequest, ReactMessageRequest, ReminderRequest, SendMessageRequest,
};
use crate::live::service::{ArchiveSource, LiveService};
use crate::paths;
use crate::query::resolve::{self, Strictness};
use crate::query::{api, export, views};
use crate::stats;
use regex::Regex;
use rquickjs::{CatchResultExt, CaughtError, Context, Function, Runtime};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 300;
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const DEFAULT_MAX_INLINE_BYTES: usize = 12_000;
const MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 2 * 1024 * 1024;
const MAX_STORED_OUTS: usize = 10;
const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOGS: usize = 200;
const MAX_LOG_LINE_BYTES: usize = 16 * 1024;

static TEAMS_DATA_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<(/?\s*teams-data)").unwrap());

pub fn repl_types_dts() -> &'static str {
    include_str!("../skills/teams-cli/references/repl.d.ts")
}

pub fn discover_catalog(query: &str) -> Value {
    let q = query.trim().to_ascii_lowercase();
    let mut items = Vec::new();
    for (name, block) in split_dts_blocks(repl_types_dts()) {
        let first = block.lines().next().unwrap_or("").trim();
        let kind = if first.starts_with("declare function ") {
            "function"
        } else if first.starts_with("interface ") {
            "interface"
        } else if first.starts_with("type ") {
            "type"
        } else {
            continue;
        };
        if !q.is_empty() && !name.to_ascii_lowercase().contains(&q) && !block.to_ascii_lowercase().contains(&q) {
            continue;
        }
        let signature = first
            .strip_prefix("declare ")
            .unwrap_or(first)
            .trim_end_matches('{')
            .trim()
            .to_string();
        items.push(json!({
            "name": name,
            "kind": kind,
            "signature": signature,
        }));
    }
    json!({ "items": items })
}

fn is_reserved_binding_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with("__teams_") || name.starts_with("$out") {
        return true;
    }
    matches!(
        name,
        "__proto__"
            | "constructor"
            | "prototype"
            | "globalThis"
            | "Object"
            | "Array"
            | "String"
            | "Number"
            | "Boolean"
            | "Symbol"
            | "BigInt"
            | "Function"
            | "JSON"
            | "Math"
            | "Date"
            | "RegExp"
            | "Error"
            | "TypeError"
            | "RangeError"
            | "SyntaxError"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "Promise"
            | "Proxy"
            | "Reflect"
            | "console"
            | "teams"
            | "status"
            | "inbox"
            | "digest"
            | "chats"
            | "chat"
            | "messages"
            | "around"
            | "message"
            | "search"
            | "threads"
            | "members"
            | "people"
            | "person"
            | "files"
            | "mentions"
            | "changes"
            | "calls"
            | "meetings"
            | "recaps"
            | "saved"
            | "pinned"
            | "drafts"
            | "reminders"
            | "records"
            | "exportChat"
            | "doctor"
            | "stats"
            | "authStatus"
            | "sync"
            | "backfill"
            | "hydrate"
            | "presence"
            | "liveStatus"
            | "fetchFile"
            | "download"
            | "send"
            | "edit"
            | "deleteMessage"
            | "del"
            | "forward"
            | "createDraft"
            | "updateDraft"
            | "deleteDraft"
            | "react"
            | "unreact"
            | "pin"
            | "unpin"
            | "save"
            | "unsave"
            | "remind"
            | "unremind"
            | "createChat"
            | "renameChat"
            | "addMember"
            | "removeMember"
            | "markRead"
            | "markUnread"
            | "mute"
            | "unmute"
            | "setPresence"
            | "setStatusMessage"
            | "clearStatusMessage"
            | "setWorkLocation"
            | "ooo"
            | "setOoo"
            | "clearOoo"
            | "discover"
            | "types"
            | "shape"
            | "help"
    )
}

fn skip_balanced(toks: &[Tok], start: usize, open: char, close: char) -> Option<usize> {
    if toks.get(start)?.kind != TokKind::Punct(open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < toks.len() {
        match toks[i].kind {
            TokKind::Punct(c) if c == open => depth += 1,
            TokKind::Punct(c) if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_safe_fn_source(src: &str) -> bool {
    let t = src.trim();
    if t.is_empty() || t.len() > 64 * 1024 {
        return false;
    }
    let toks = tokenize_js(t);
    if toks.is_empty() {
        return false;
    }
    let mut i = 0;
    if matches!(&toks[i].kind, TokKind::Ident(w) if w == "async") {
        i += 1;
        if i >= toks.len() {
            return false;
        }
    }
    if matches!(&toks[i].kind, TokKind::Ident(w) if w == "function") {
        i += 1;
        if matches!(toks.get(i).map(|tok| &tok.kind), Some(TokKind::Ident(_))) {
            i += 1;
        }
        let Some(after_params) = skip_balanced(&toks, i, '(', ')') else {
            return false;
        };
        let Some(after_body) = skip_balanced(&toks, after_params, '{', '}') else {
            return false;
        };
        return after_body == toks.len();
    }
    let after_params = if matches!(&toks[i].kind, TokKind::Ident(w) if !is_js_keyword(w)) {
        i + 1
    } else if let Some(next) = skip_balanced(&toks, i, '(', ')') {
        next
    } else {
        return false;
    };
    if toks.get(after_params).map(|tok| &tok.kind) != Some(&TokKind::Arrow) {
        return false;
    }
    let body_start = after_params + 1;
    if body_start >= toks.len() {
        return false;
    }
    if toks[body_start].kind == TokKind::Punct('{') {
        return skip_balanced(&toks, body_start, '{', '}') == Some(toks.len());
    }
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    for tok in &toks[body_start..] {
        match tok.kind {
            TokKind::Punct('{') => brace += 1,
            TokKind::Punct('}') => {
                if brace == 0 {
                    return false;
                }
                brace -= 1;
            }
            TokKind::Punct('(') => paren += 1,
            TokKind::Punct(')') => {
                if paren == 0 {
                    return false;
                }
                paren -= 1;
            }
            TokKind::Punct('[') => bracket += 1,
            TokKind::Punct(']') => {
                if bracket == 0 {
                    return false;
                }
                bracket -= 1;
            }
            TokKind::Punct(',') | TokKind::Punct(';') if brace == 0 && paren == 0 && bracket == 0 => {
                return false;
            }
            _ => {}
        }
    }
    brace == 0 && paren == 0 && bracket == 0
}

fn strip_internal_fields(val: &mut Value) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                strip_internal_fields(item);
            }
        }
        Value::Object(map) => {
            map.remove("__teamsChatId");
            for v in map.values_mut() {
                strip_internal_fields(v);
            }
        }
        _ => {}
    }
}

fn canonicalize_deepest_ancestor(path: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                let resolved = fs::canonicalize(&cur)
                    .map_err(|e| format!("Invalid fetchFile `out` path '{}': {e}", cur.display()))?;
                let mut out = resolved;
                for seg in tail.into_iter().rev() {
                    out.push(seg);
                }
                return Ok(out);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(format!("Invalid fetchFile `out` path '{}'.", path.display()));
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(format!("Invalid fetchFile `out` path '{}'.", path.display()));
                };
                cur = parent.to_path_buf();
            }
            Err(e) => return Err(format!("Invalid fetchFile `out` path '{}': {e}", cur.display())),
        }
    }
}

fn confine_download_out(raw_out: &str) -> Result<String, String> {
    let trimmed = raw_out.trim();
    if trimmed.is_empty() {
        return Err("fetchFile `out` path cannot be empty.".into());
    }
    let dl_dir = fetch::downloads_dir();
    let dl_canon = fs::canonicalize(&dl_dir).map_err(|e| format!("Failed resolving downloads dir: {e}"))?;
    let candidate = Path::new(trimmed);
    let full = if candidate.is_absolute() || trimmed.starts_with("~/") {
        let expanded = paths::expanduser(trimmed);
        if expanded.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err("fetchFile `out` cannot contain '..'.".into());
        }
        expanded
    } else {
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err("fetchFile `out` cannot traverse parent directories ('..').".into());
        }
        dl_dir.join(candidate)
    };
    let resolved = canonicalize_deepest_ancestor(&full)?;
    if !resolved.starts_with(&dl_canon) {
        return Err(format!(
            "In REPL mode, fetchFile `out` must stay inside {} (got '{}').",
            dl_dir.display(),
            raw_out
        ));
    }
    Ok(resolved.to_string_lossy().into_owned())
}

pub fn lookup_types(query: &str) -> String {
    let q = query.trim();
    if q.is_empty() || q.eq_ignore_ascii_case("all") || q.eq_ignore_ascii_case("types") {
        return repl_types_dts().to_string();
    }
    let blocks = split_dts_blocks(repl_types_dts());
    let needle = q.to_ascii_lowercase();
    let mut matched: Vec<usize> = Vec::new();
    for (idx, (name, _)) in blocks.iter().enumerate() {
        if name.eq_ignore_ascii_case(&needle) {
            matched.push(idx);
        }
    }
    if matched.is_empty() {
        for (idx, (name, text)) in blocks.iter().enumerate() {
            if name.to_ascii_lowercase().contains(&needle) || text.to_ascii_lowercase().contains(&needle) {
                matched.push(idx);
            }
        }
    }
    if matched.is_empty() {
        let names: Vec<&str> = blocks.iter().map(|(n, _)| n.as_str()).collect();
        return format!(
            "No REPL type or function matching '{q}'. Try types() for full definitions. Available: {}",
            names.join(", ")
        );
    }
    let mut seen: HashSet<usize> = matched.iter().copied().collect();
    let mut expanded = matched.clone();
    let mut frontier = matched;
    for _ in 0..2 {
        let mut next = Vec::new();
        for idx in frontier {
            let body = &blocks[idx].1;
            for (other_idx, (other_name, _)) in blocks.iter().enumerate() {
                if !seen.contains(&other_idx)
                    && other_name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && !matches!(other_name.as_str(), "TimeSpec" | "ChatRef" | "ChatHandle")
                    && contains_word(body, other_name)
                {
                    seen.insert(other_idx);
                    expanded.push(other_idx);
                    next.push(other_idx);
                }
            }
        }
        frontier = next;
    }
    expanded.sort_unstable();
    expanded
        .into_iter()
        .map(|i| blocks[i].1.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn split_dts_blocks(src: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    for line in src.lines() {
        let trimmed = line.trim();
        if cur.is_empty() && trimmed.is_empty() {
            continue;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
        for ch in line.chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if depth == 0 && (trimmed.ends_with(';') || trimmed.ends_with('}')) {
            let name = extract_dts_name(&cur);
            blocks.push((name, std::mem::take(&mut cur)));
        }
    }
    if !cur.trim().is_empty() {
        let name = extract_dts_name(&cur);
        blocks.push((name, cur));
    }
    blocks
}

fn extract_dts_name(block: &str) -> String {
    let first = block.lines().next().unwrap_or("").trim();
    let rest = first
        .strip_prefix("declare function ")
        .or_else(|| first.strip_prefix("declare const "))
        .or_else(|| first.strip_prefix("interface "))
        .or_else(|| first.strip_prefix("type "))
        .unwrap_or(first);
    rest.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .collect()
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let w = word.as_bytes();
    if w.is_empty() || w.len() > bytes.len() {
        return false;
    }
    let mut i = 0;
    while i + w.len() <= bytes.len() {
        if &bytes[i..i + w.len()] == w {
            let left_ok = i == 0 || !is_js_ident_cont(bytes[i - 1]);
            let right_ok = i + w.len() == bytes.len() || !is_js_ident_cont(bytes[i + w.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn validate_opts(op: &str, obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for k in obj.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "Unknown option '{k}' for {op}(). Allowed options: {}. Call types('{op}') for exact signature.",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ReplConfig {
    pub session: String,
    pub fresh: bool,
    pub reset: bool,
    pub timeout: Duration,
    pub full: bool,
    pub max_inline_bytes: usize,
    pub allow_writes: bool,
    pub dry_run: bool,
}

impl Default for ReplConfig {
    fn default() -> Self {
        Self {
            session: default_session_name(),
            fresh: false,
            reset: false,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            full: false,
            max_inline_bytes: DEFAULT_MAX_INLINE_BYTES,
            allow_writes: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpillInfo {
    pub var: String,
    pub bytes: usize,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct ReplOutcome {
    pub result: Option<Value>,
    pub logs: Vec<String>,
    pub spilled: Option<SpillInfo>,
    pub session: String,
    pub calls: BTreeMap<String, usize>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionData {
    #[serde(default = "default_state_obj")]
    state: Value,
    #[serde(default)]
    vars: BTreeMap<String, Value>,
    #[serde(default)]
    fns: BTreeMap<String, String>,
    #[serde(default)]
    outs: Vec<(String, Value)>,
    #[serde(default = "default_next_out_id")]
    next_out_id: usize,
}

fn default_state_obj() -> Value {
    json!({})
}

fn default_next_out_id() -> usize {
    1
}

impl Default for SessionData {
    fn default() -> Self {
        Self {
            state: default_state_obj(),
            vars: BTreeMap::new(),
            fns: BTreeMap::new(),
            outs: Vec::new(),
            next_out_id: 1,
        }
    }
}

pub fn default_session_name() -> String {
    std::env::var("TEAMS_CLI_REPL_SESSION")
        .ok()
        .map(|s| sanitize_session_name(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

pub fn sanitize_session_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .skip_while(|c| *c == '-' || *c == '.')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

pub fn parse_timeout(raw: &str) -> Result<Duration, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("Timeout cannot be empty.".into());
    }
    let ms = if let Some(n) = s.strip_suffix("ms") {
        n.trim()
            .parse::<u64>()
            .map_err(|_| format!("Invalid timeout '{raw}'. Use e.g. 30s, 2m, 500ms."))?
    } else if let Some(n) = s.strip_suffix('s') {
        n.trim()
            .parse::<u64>()
            .map_err(|_| format!("Invalid timeout '{raw}'. Use e.g. 30s, 2m, 500ms."))?
            .saturating_mul(1000)
    } else if let Some(n) = s.strip_suffix('m') {
        n.trim()
            .parse::<u64>()
            .map_err(|_| format!("Invalid timeout '{raw}'. Use e.g. 30s, 2m, 500ms."))?
            .saturating_mul(60_000)
    } else {
        s.parse::<u64>()
            .map_err(|_| format!("Invalid timeout '{raw}'. Use e.g. 30s, 2m, 500ms."))?
            .saturating_mul(1000)
    };
    if ms < MIN_TIMEOUT_MS {
        return Err(format!("Timeout must be at least {MIN_TIMEOUT_MS}ms."));
    }
    if ms > MAX_TIMEOUT_SECS * 1000 {
        return Err(format!("Timeout cannot exceed {MAX_TIMEOUT_SECS}s (5m)."));
    }
    Ok(Duration::from_millis(ms))
}

fn session_path(session: &str) -> std::path::PathBuf {
    let name = sanitize_session_name(session);
    paths::repl_dir().join(format!("{name}.json"))
}

fn session_lock_path(session: &str) -> std::path::PathBuf {
    let name = sanitize_session_name(session);
    paths::repl_dir().join(format!(".{name}.lock"))
}

fn acquire_session_lock(session: &str, exclusive: bool) -> Option<File> {
    let lock_path = session_lock_path(session);
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && (!meta.is_file() || (meta.permissions().mode() & 0o077 != 0))
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || (meta.permissions().mode() & 0o077 != 0) {
        return None;
    }
    let locked = if exclusive { file.lock() } else { file.lock_shared() };
    locked.ok().map(|()| file)
}

fn load_session_unlocked(session: &str) -> SessionData {
    let path = session_path(session);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return SessionData::default();
    };
    if !meta.is_file() || (meta.permissions().mode() & 0o077 != 0) || meta.len() > (MAX_SESSION_BYTES as u64) * 2 {
        return SessionData::default();
    }
    let Ok(file) = fs::File::open(&path) else {
        return SessionData::default();
    };
    let mut bytes = Vec::new();
    if file
        .take((MAX_SESSION_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > MAX_SESSION_BYTES
    {
        return SessionData::default();
    }
    let mut data: SessionData = serde_json::from_slice(&bytes).unwrap_or_default();
    data.vars.retain(|k, _| !is_reserved_binding_name(k));
    data.fns
        .retain(|k, src| !is_reserved_binding_name(k) && is_safe_fn_source(src));
    data
}

fn load_session(session: &str) -> SessionData {
    let _guard = acquire_session_lock(session, false);
    load_session_unlocked(session)
}

fn save_session_unlocked(session: &str, data: &mut SessionData) -> Result<(), String> {
    data.vars.retain(|k, _| !is_reserved_binding_name(k));
    data.fns
        .retain(|k, src| !is_reserved_binding_name(k) && is_safe_fn_source(src));
    while data.outs.len() > MAX_STORED_OUTS {
        data.outs.remove(0);
    }
    let mut encoded = serde_json::to_string(data).map_err(|e| format!("Failed serializing REPL session: {e}"))?;
    while encoded.len() > MAX_SESSION_BYTES && !data.outs.is_empty() {
        data.outs.remove(0);
        encoded = serde_json::to_string(data).map_err(|e| format!("Failed serializing REPL session: {e}"))?;
    }
    if encoded.len() > MAX_SESSION_BYTES {
        data.vars.clear();
        encoded = serde_json::to_string(data).map_err(|e| format!("Failed serializing REPL session: {e}"))?;
    }
    if encoded.len() > MAX_SESSION_BYTES {
        data.fns.clear();
        encoded = serde_json::to_string(data).map_err(|e| format!("Failed serializing REPL session: {e}"))?;
    }
    if encoded.len() > MAX_SESSION_BYTES {
        data.state = default_state_obj();
        encoded = serde_json::to_string(data).map_err(|e| format!("Failed serializing REPL session: {e}"))?;
    }
    let path = session_path(session);
    paths::atomic_write_text(&path, &encoded).map_err(|e| format!("Failed saving REPL session: {e}"))
}

pub fn reset_session(session: &str) -> Result<(), String> {
    let _guard = acquire_session_lock(session, true);
    let mut data = load_session_unlocked(session);
    data.vars.clear();
    data.fns.clear();
    data.outs.clear();
    data.next_out_id = 1;
    save_session_unlocked(session, &mut data)
}

struct HostState {
    conn: Option<Connection>,
    live: Option<LiveService>,
    principal: Principal,
    allow_writes: bool,
    force_dry_run: bool,
    calls: BTreeMap<String, usize>,
    logs: Vec<String>,
    saved_vars: BTreeMap<String, Value>,
    saved_fns: BTreeMap<String, String>,
    deadline: Instant,
}

impl HostState {
    fn new(deadline: Instant, allow_writes: bool, force_dry_run: bool) -> Self {
        Self {
            conn: None,
            live: None,
            principal: Principal::cli(),
            allow_writes,
            force_dry_run,
            calls: BTreeMap::new(),
            logs: Vec::new(),
            saved_vars: BTreeMap::new(),
            saved_fns: BTreeMap::new(),
            deadline,
        }
    }

    fn high_impact_dry_run(&self, obj: &Map<String, Value>) -> Result<bool, String> {
        let req_dry = opt_bool_strict(obj, &["dryRun"], false)?;
        Ok(self.force_dry_run || !self.allow_writes || req_dry)
    }

    fn low_impact_dry_run(&self, obj: &Map<String, Value>) -> Result<bool, String> {
        let req_dry = opt_bool_strict(obj, &["dryRun"], false)?;
        Ok(self.force_dry_run || req_dry)
    }

    fn open_optional_archive_conn(&self) -> Option<Connection> {
        if paths::archive_path().exists() {
            api::open_archive_readonly().ok()
        } else {
            None
        }
    }

    fn record_call(&mut self, op: &str) {
        *self.calls.entry(op.to_string()).or_insert(0) += 1;
    }

    fn archive(&mut self) -> Result<&Connection, String> {
        if self.conn.is_none() {
            let c = api::open_archive_readonly().map_err(|e| e.to_string())?;
            api::require_data(&c).map_err(|e| e.message)?;
            self.conn = Some(c);
        }
        self.conn
            .as_ref()
            .ok_or_else(|| "Archive connection unavailable.".to_string())
    }

    fn archive_raw(&mut self) -> Result<&Connection, String> {
        if self.conn.is_none() {
            let c = api::open_archive_readonly().map_err(|e| e.to_string())?;
            self.conn = Some(c);
        }
        self.conn
            .as_ref()
            .ok_or_else(|| "Archive connection unavailable.".to_string())
    }

    fn drop_archive(&mut self) {
        self.conn = None;
    }

    fn live(&mut self) -> &LiveService {
        self.live.get_or_insert_with(LiveService::default)
    }
}

fn opt_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(|v| v.as_str())
            && !s.is_empty()
        {
            return Some(s);
        }
    }
    None
}

fn opt_usize_strict(obj: &Map<String, Value>, keys: &[&str], default: usize) -> Result<usize, String> {
    for k in keys {
        if let Some(v) = obj.get(*k)
            && !v.is_null()
        {
            return v
                .as_u64()
                .map(|n| n as usize)
                .ok_or_else(|| format!("Option '{k}' must be a non-negative integer."));
        }
    }
    Ok(default)
}

fn opt_bool_strict(obj: &Map<String, Value>, keys: &[&str], default: bool) -> Result<bool, String> {
    for k in keys {
        if let Some(v) = obj.get(*k)
            && !v.is_null()
        {
            return v
                .as_bool()
                .ok_or_else(|| format!("Option '{k}' must be a boolean (true or false)."));
        }
    }
    Ok(default)
}

fn opt_u64_strict(obj: &Map<String, Value>, keys: &[&str], default: u64) -> Result<u64, String> {
    for k in keys {
        if let Some(v) = obj.get(*k)
            && !v.is_null()
        {
            return v
                .as_u64()
                .ok_or_else(|| format!("Option '{k}' must be a non-negative integer."));
        }
    }
    Ok(default)
}

fn opt_usize(obj: &Map<String, Value>, keys: &[&str], default: usize) -> usize {
    opt_usize_strict(obj, keys, default).unwrap_or(default)
}

fn opt_bool(obj: &Map<String, Value>, keys: &[&str], default: bool) -> bool {
    opt_bool_strict(obj, keys, default).unwrap_or(default)
}

fn opt_str_list(obj: &Map<String, Value>, keys: &[&str]) -> Vec<String> {
    for k in keys {
        match obj.get(*k) {
            Some(Value::Array(arr)) => {
                return arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            Some(Value::String(s)) if !s.is_empty() => return vec![s.clone()],
            _ => {}
        }
    }
    Vec::new()
}

fn opt_format(obj: &Map<String, Value>) -> Result<BodyFormat, String> {
    let md = opt_bool(obj, &["markdown"], false);
    let html = opt_bool(obj, &["html"], false);
    if md && html {
        return Err("Specify only one of markdown: true or html: true.".into());
    }
    if let Some(fmt) = opt_str(obj, &["format"]) {
        return match fmt.to_ascii_lowercase().as_str() {
            "text" | "plain" => Ok(BodyFormat::Plain),
            "markdown" | "md" => Ok(BodyFormat::Markdown),
            "html" => Ok(BodyFormat::Html),
            other => Err(format!("Invalid format '{other}'. Use plain, markdown, or html.")),
        };
    }
    if html {
        Ok(BodyFormat::Html)
    } else if md {
        Ok(BodyFormat::Markdown)
    } else {
        Ok(BodyFormat::Plain)
    }
}

fn opt_importance(obj: &Map<String, Value>) -> Result<Importance, String> {
    let imp = opt_bool(obj, &["important"], false);
    let urg = opt_bool(obj, &["urgent"], false);
    if imp && urg {
        return Err("Specify only one of important: true or urgent: true.".into());
    }
    if let Some(val) = opt_str(obj, &["importance"]) {
        return match val.to_ascii_lowercase().as_str() {
            "normal" | "" => Ok(Importance::Normal),
            "important" | "high" => Ok(Importance::High),
            "urgent" => Ok(Importance::Urgent),
            other => Err(format!(
                "Invalid importance '{other}'. Use normal, important, or urgent."
            )),
        };
    }
    if urg {
        Ok(Importance::Urgent)
    } else if imp {
        Ok(Importance::High)
    } else {
        Ok(Importance::Normal)
    }
}

fn cli_err_to_string(e: CliError) -> String {
    match e {
        CliError::Api(a) => a.message,
        CliError::Live(l) => l.message,
        CliError::Runtime(r) => r,
    }
}

fn dispatch_host_call(host: &mut HostState, op: &str, args: Value) -> Result<Value, String> {
    if Instant::now() >= host.deadline {
        return Err("REPL script timed out.".into());
    }
    host.record_call(op);
    let empty = Map::new();
    let obj = args.as_object().unwrap_or(&empty);

    match op {
        "status" => {
            let conn = host.archive_raw()?;
            let mut s = api::status(conn).map_err(|e| e.message)?;
            s["graphAuth"] = crate::live::graph_auth::status();
            Ok(s)
        }
        "inbox" => {
            validate_opts("inbox", obj, &["since", "limit", "n"])?;
            let since = opt_str(obj, &["since"]).or(Some("7d"));
            let limit = opt_usize(obj, &["limit", "n"], 30);
            let conn = host.archive()?;
            views::inbox(conn, since, limit).map_err(|e| e.message)
        }
        "digest" => {
            validate_opts("digest", obj, &["since", "limit", "n"])?;
            let since = opt_str(obj, &["since"]).or(Some("24h"));
            let limit = opt_usize(obj, &["limit", "n"], 20);
            let conn = host.archive()?;
            views::digest(conn, since, limit).map_err(|e| e.message)
        }
        "chats" => {
            validate_opts(
                "chats",
                obj,
                &[
                    "query",
                    "grep",
                    "q",
                    "kind",
                    "member",
                    "limit",
                    "n",
                    "includeSystem",
                    "all",
                ],
            )?;
            let query = opt_str(obj, &["query", "grep", "q"]);
            let kind = opt_str(obj, &["kind"]);
            let member = opt_str(obj, &["member"]);
            let limit = opt_usize(obj, &["limit", "n"], 40);
            let include_system = opt_bool(obj, &["includeSystem", "all"], false);
            let conn = host.archive()?;
            api::list_chats(conn, query, kind, limit, include_system, member).map_err(|e| e.message)
        }
        "chat" => {
            let target = opt_str(obj, &["chat", "target", "id", "name"])
                .ok_or_else(|| "chat(nameOrId) requires a chat name or ID.".to_string())?;
            let conn = host.archive()?;
            let (row, others) = api::resolve_chat(conn, target).map_err(|e| e.message)?;
            let mut out = row.to_json();
            if let Some(m) = out.as_object_mut() {
                m.insert("__teamsChatId".into(), Value::String(row.id.clone()));
                if !others.is_empty() {
                    m.insert(
                        "otherMatches".into(),
                        Value::Array(others.into_iter().map(|c| c.to_json()).collect()),
                    );
                }
            }
            Ok(out)
        }
        "messages" => {
            validate_opts(
                "messages",
                obj,
                &[
                    "chat",
                    "id",
                    "around",
                    "since",
                    "until",
                    "sender",
                    "from",
                    "thread",
                    "limit",
                    "n",
                    "context",
                    "includeEvents",
                    "events",
                    "history",
                    "live",
                ],
            )?;
            let chat = opt_str(obj, &["chat", "id"]);
            let around = opt_str(obj, &["around"]);
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let sender = opt_str(obj, &["sender", "from"]);
            let thread = opt_str(obj, &["thread"]);
            let limit = opt_usize(obj, &["limit", "n"], 100);
            let context = opt_usize(obj, &["context"], 10);
            let include_events = opt_bool(obj, &["includeEvents", "events"], false);
            let history = opt_bool(obj, &["history"], false);
            let do_live = opt_bool(obj, &["live"], false);
            if do_live {
                if let Some(c) = chat {
                    let chat_str = c.to_string();
                    let since_owned = since.map(str::to_string);
                    host.drop_archive();
                    let principal = host.principal.clone();
                    let archive_conn = host.open_optional_archive_conn();
                    let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
                    let live = host.live();
                    let _ = live
                        .backfill(
                            src,
                            &principal,
                            BackfillRequest {
                                chat: Some(chat_str),
                                all: false,
                                since: since_owned,
                                max_pages: 5,
                                page_size: DEFAULT_BACKFILL_PAGE_SIZE,
                                conversations_only: false,
                                skip_thread_metadata: true,
                            },
                        )
                        .map_err(|e| e.to_string())?;
                    drop(archive_conn);
                } else {
                    return Err("messages(..., { live: true }) requires a chat.".into());
                }
            }
            let conn = host.archive()?;
            api::read_messages(
                conn,
                chat,
                since,
                until,
                sender,
                limit,
                include_events,
                thread,
                history,
                around,
                context,
            )
            .map_err(|e| e.message)
        }
        "around" => {
            validate_opts(
                "around",
                obj,
                &[
                    "around",
                    "id",
                    "messageId",
                    "msg",
                    "chat",
                    "context",
                    "n",
                    "includeEvents",
                    "events",
                    "thread",
                    "history",
                ],
            )?;
            let msg_id = opt_str(obj, &["around", "id", "messageId", "msg"])
                .ok_or_else(|| "around(msgId, opts?) requires a message ID.".to_string())?;
            let chat = opt_str(obj, &["chat"]);
            let context = opt_usize(obj, &["context", "n"], 10);
            let include_events = opt_bool(obj, &["includeEvents", "events"], false);
            let thread = opt_str(obj, &["thread"]);
            let history = opt_bool(obj, &["history"], false);
            let conn = host.archive()?;
            api::read_messages(
                conn,
                chat,
                None,
                None,
                None,
                100,
                include_events,
                thread,
                history,
                Some(msg_id),
                context,
            )
            .map_err(|e| e.message)
        }
        "message" => {
            validate_opts("message", obj, &["id", "msg", "messageId", "chat", "live"])?;
            let msg = opt_str(obj, &["id", "msg", "messageId"])
                .ok_or_else(|| "message(msgId, opts?) requires a message ID.".to_string())?;
            let chat = opt_str(obj, &["chat"]);
            let do_live = opt_bool(obj, &["live"], false);
            if do_live {
                host.drop_archive();
                let archive_conn = host.open_optional_archive_conn();
                let resolved = resolve::resolve_message_scoped(
                    archive_conn.as_ref(),
                    chat,
                    msg,
                    resolve::ResolveScope::unrestricted(),
                )
                .map_err(|e| e.to_string())?;
                drop(archive_conn);
                let principal = host.principal.clone();
                let live = host.live();
                let _ = live
                    .fetch_live_message(
                        &principal,
                        &resolved.conversation_id,
                        &resolved.message_id,
                        resolved.thread_root.as_deref(),
                    )
                    .map_err(|e| e.to_string())?;
            }
            let conn = host.archive()?;
            api::show_message(conn, chat, msg).map_err(|e| e.message)
        }
        "search" => {
            validate_opts(
                "search",
                obj,
                &[
                    "query",
                    "q",
                    "chat",
                    "sender",
                    "from",
                    "since",
                    "until",
                    "limit",
                    "n",
                    "sort",
                    "relevance",
                    "includeEvents",
                    "events",
                    "includeHistory",
                    "history",
                    "countOnly",
                    "count",
                    "hasAttachments",
                ],
            )?;
            let query = opt_str(obj, &["query", "q"]);
            let chat = opt_str(obj, &["chat"]);
            let sender = opt_str(obj, &["sender", "from"]);
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let limit = opt_usize(obj, &["limit", "n"], 30);
            let sort = if opt_bool(obj, &["relevance"], false) {
                "relevance"
            } else {
                opt_str(obj, &["sort"]).unwrap_or("recent")
            };
            let include_events = opt_bool(obj, &["includeEvents", "events"], false);
            let include_history = opt_bool(obj, &["includeHistory", "history"], false);
            let count_only = opt_bool(obj, &["countOnly", "count"], false);
            let has_attachments = opt_bool(obj, &["hasAttachments"], false);
            let conn = host.archive()?;
            api::search(
                conn,
                query,
                chat,
                sender,
                since,
                until,
                limit,
                sort,
                include_events,
                include_history,
                count_only,
                has_attachments,
            )
            .map_err(|e| e.message)
        }
        "threads" => {
            validate_opts("threads", obj, &["chat", "id", "since", "until", "limit", "n"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| "threads(chat, opts?) requires a chat name or ID.".to_string())?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            api::list_threads(conn, chat, since, until, limit).map_err(|e| e.message)
        }
        "members" => {
            validate_opts("members", obj, &["chat", "id", "live"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| "members(chat, opts?) requires a chat name or ID.".to_string())?;
            let do_live = opt_bool(obj, &["live"], false);
            if do_live {
                host.drop_archive();
                let archive_conn = host.open_optional_archive_conn();
                let resolved = resolve::resolve_chat(archive_conn.as_ref(), chat, Strictness::Loose)
                    .map_err(|e| e.to_string())?
                    .0;
                drop(archive_conn);
                let principal = host.principal.clone();
                let live = host.live();
                let _ = live
                    .hydrate_thread_metadata(&principal, &resolved.id)
                    .map_err(|e| e.to_string())?;
            }
            let conn = host.archive()?;
            api::chat_members(conn, chat).map_err(|e| e.message)
        }
        "people" => {
            validate_opts(
                "people",
                obj,
                &["query", "grep", "q", "limit", "n", "includeBots", "bots"],
            )?;
            let query = opt_str(obj, &["query", "grep", "q"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let include_bots = opt_bool(obj, &["includeBots", "bots"], false);
            let conn = host.archive()?;
            api::people(conn, query, limit, include_bots).map_err(|e| e.message)
        }
        "person" => {
            validate_opts("person", obj, &["person", "query", "name", "id", "limit", "n"])?;
            let target = opt_str(obj, &["person", "query", "name", "id"])
                .ok_or_else(|| "person(nameOrEmail, opts?) requires a person name, email, or MRI.".to_string())?;
            let limit = opt_usize(obj, &["limit", "n"], 20);
            let conn = host.archive()?;
            api::person(conn, target, limit).map_err(|e| e.message)
        }
        "files" => {
            validate_opts(
                "files",
                obj,
                &[
                    "query", "grep", "q", "chat", "sender", "from", "kind", "fileType", "type", "ext", "since",
                    "until", "limit", "n",
                ],
            )?;
            let query = opt_str(obj, &["query", "grep", "q"]);
            let chat = opt_str(obj, &["chat"]);
            let sender = opt_str(obj, &["sender", "from"]);
            let kind = opt_str(obj, &["kind"]);
            let file_type = opt_str(obj, &["fileType", "type", "ext"]);
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            api::attachments(conn, query, chat, sender, kind, file_type, since, until, limit).map_err(|e| e.message)
        }
        "mentions" => {
            validate_opts(
                "mentions",
                obj,
                &["since", "until", "chat", "unreadOnly", "unread", "limit", "n"],
            )?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let chat = opt_str(obj, &["chat"]);
            let unread_only = opt_bool(obj, &["unreadOnly", "unread"], false);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::mentions(conn, since, until, chat, unread_only, limit).map_err(|e| e.message)
        }
        "changes" => {
            validate_opts(
                "changes",
                obj,
                &["since", "until", "chat", "what", "edited", "deleted", "limit", "n"],
            )?;
            let since = opt_str(obj, &["since"]).or(Some("7d"));
            let until = opt_str(obj, &["until"]);
            let chat = opt_str(obj, &["chat"]);
            let edited = opt_bool_strict(obj, &["edited"], false)?;
            let deleted = opt_bool_strict(obj, &["deleted"], false)?;
            if edited && deleted {
                return Err("Specify only one of edited: true or deleted: true.".into());
            }
            let what_opt = opt_str(obj, &["what"]);
            if what_opt.is_some() && (edited || deleted) {
                return Err("Specify either `what` or `edited`/`deleted`, not both.".into());
            }
            let what = if edited {
                "edited"
            } else if deleted {
                "deleted"
            } else {
                what_opt.unwrap_or("all")
            };
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            api::changes(conn, since, until, chat, what, limit).map_err(|e| e.message)
        }
        "calls" => {
            validate_opts(
                "calls",
                obj,
                &["since", "until", "person", "with", "missedOnly", "missed", "limit", "n"],
            )?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let person = opt_str(obj, &["person", "with"]);
            let missed_only = opt_bool(obj, &["missedOnly", "missed"], false);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::calls(conn, since, until, person, missed_only, limit).map_err(|e| e.message)
        }
        "meetings" => {
            validate_opts("meetings", obj, &["since", "until", "query", "grep", "q", "limit", "n"])?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let query = opt_str(obj, &["query", "grep", "q"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::meetings(conn, since, until, query, limit).map_err(|e| e.message)
        }
        "recaps" => {
            validate_opts("recaps", obj, &["since", "until", "query", "grep", "q", "limit", "n"])?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let query = opt_str(obj, &["query", "grep", "q"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::recaps(conn, since, until, query, limit).map_err(|e| e.message)
        }
        "saved" => {
            validate_opts("saved", obj, &["includeUnsaved", "limit", "n"])?;
            let include_unsaved = opt_bool(obj, &["includeUnsaved"], false);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::saved(conn, include_unsaved, limit).map_err(|e| e.message)
        }
        "pinned" => {
            validate_opts("pinned", obj, &["chat", "limit", "n"])?;
            let chat = opt_str(obj, &["chat"]);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::pinned(conn, chat, limit).map_err(|e| e.message)
        }
        "drafts" => {
            validate_opts("drafts", obj, &["chat", "scheduledOnly", "scheduled", "limit", "n"])?;
            let chat = opt_str(obj, &["chat"]);
            let scheduled_only = opt_bool(obj, &["scheduledOnly", "scheduled"], false);
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::drafts(conn, chat, scheduled_only, limit).map_err(|e| e.message)
        }
        "reminders" => {
            validate_opts("reminders", obj, &["limit", "n"])?;
            let limit = opt_usize(obj, &["limit", "n"], 50);
            let conn = host.archive()?;
            views::reminders(conn, limit).map_err(|e| e.message)
        }
        "sync" => {
            validate_opts("sync", obj, &["force"])?;
            host.drop_archive();
            let force = opt_bool(obj, &["force"], false);
            let stats = sync::run_sync(None, false, force)?;
            Ok(stats)
        }
        "backfill" => {
            validate_opts(
                "backfill",
                obj,
                &["chat", "all", "since", "maxPages", "pageSize", "conversationsOnly"],
            )?;
            let chat = opt_str(obj, &["chat"]).map(str::to_string);
            let all = opt_bool(obj, &["all"], false);
            let since = opt_str(obj, &["since"]).map(str::to_string);
            let max_pages = opt_usize(obj, &["maxPages"], DEFAULT_BACKFILL_MAX_PAGES);
            let page_size = opt_usize(obj, &["pageSize"], DEFAULT_BACKFILL_PAGE_SIZE);
            let conversations_only = opt_bool(obj, &["conversationsOnly"], false);
            host.drop_archive();
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            let live = host.live();
            let r = live
                .backfill(
                    src,
                    &principal,
                    BackfillRequest {
                        chat,
                        all,
                        since,
                        max_pages,
                        page_size,
                        conversations_only,
                        skip_thread_metadata: false,
                    },
                )
                .map_err(|e| e.to_string())?;
            drop(archive_conn);
            Ok(r)
        }
        "presence" => {
            let people: Vec<String> = match obj.get("people") {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .filter(|s| !s.is_empty())
                    .collect(),
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                _ => Vec::new(),
            };
            let archive_conn = if !people.is_empty() && paths::archive_path().exists() {
                api::open_archive_readonly().ok()
            } else {
                None
            };
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            let live = host.live();
            live.get_presence(src, &principal, &people).map_err(|e| e.to_string())
        }
        "liveStatus" => {
            let mut s = host.live().status();
            s["graphAuth"] = crate::live::graph_auth::status();
            Ok(s)
        }
        "authStatus" => Ok(crate::live::graph_auth::status()),
        "doctor" => Ok(doctor::run_diagnostics()),
        "stats" => {
            validate_opts("stats", obj, &["since", "errors", "raw"])?;
            let since = opt_str(obj, &["since"]);
            let errors = opt_bool(obj, &["errors"], false);
            let raw = opt_bool(obj, &["raw"], false);
            stats::summary_json(since, errors, raw)
        }
        "records" => {
            validate_opts("records", obj, &["source", "key", "since", "allVersions", "limit", "n"])?;
            let source = opt_str(obj, &["source"]);
            let conn = host.archive()?;
            if let Some(src) = source {
                let key = opt_str(obj, &["key"]);
                let since = opt_str(obj, &["since"]);
                let all_versions = opt_bool(obj, &["allVersions"], false);
                let limit = opt_usize(obj, &["limit", "n"], 50);
                api::records(conn, src, key, since, limit, all_versions).map_err(|e| e.message)
            } else {
                api::record_sources(conn).map_err(|e| e.message)
            }
        }
        "exportChat" => {
            validate_opts(
                "exportChat",
                obj,
                &[
                    "chat",
                    "id",
                    "since",
                    "until",
                    "sender",
                    "from",
                    "includeEvents",
                    "events",
                    "history",
                    "thread",
                ],
            )?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| "exportChat(chat, opts?) requires a chat name or ID.".to_string())?;
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            let sender = opt_str(obj, &["sender", "from"]);
            let include_events = opt_bool(obj, &["includeEvents", "events"], false);
            let history = opt_bool(obj, &["history"], false);
            let thread = opt_str(obj, &["thread"]);
            let conn = host.archive()?;
            let md = export::export_markdown(conn, chat, since, until, sender, include_events, history, thread)
                .map_err(|e| e.message)?;
            Ok(Value::String(md))
        }
        "hydrate" => {
            validate_opts(
                "hydrate",
                obj,
                &["chat", "id", "people", "missingOnly", "calendar", "since", "until"],
            )?;
            let chat = opt_str(obj, &["chat", "id"]);
            let people = opt_str_list(obj, &["people"]);
            let calendar = opt_bool(obj, &["calendar"], false);
            let missing_only = opt_bool(obj, &["missingOnly"], false);
            let since = opt_str(obj, &["since"]);
            let until = opt_str(obj, &["until"]);
            host.drop_archive();
            let principal = host.principal.clone();
            let mut out = Map::new();
            if let Some(chat_q) = chat {
                let archive_conn = host.open_optional_archive_conn();
                let resolved = resolve::resolve_chat(archive_conn.as_ref(), chat_q, Strictness::Loose)
                    .map_err(|e| e.to_string())?
                    .0;
                drop(archive_conn);
                let r = host
                    .live()
                    .hydrate_thread_metadata(&principal, &resolved.id)
                    .map_err(|e| e.to_string())?;
                out.insert("chat".into(), r);
            }
            if !people.is_empty() || opt_bool(obj, &["missingOnly"], false) {
                let r = host
                    .live()
                    .hydrate_people(&principal, &people, missing_only)
                    .map_err(|e| e.to_string())?;
                out.insert("people".into(), r);
            }
            if calendar {
                let r = host
                    .live()
                    .hydrate_calendar(&principal, since, until)
                    .map_err(|e| e.to_string())?;
                out.insert("calendar".into(), r);
            }
            if out.is_empty() {
                return Err(
                    "hydrate(opts) requires at least one of chat, people, missingOnly: true, or calendar: true.".into(),
                );
            }
            Ok(Value::Object(out))
        }
        "fetchFile" => {
            validate_opts(
                "fetchFile",
                obj,
                &[
                    "target",
                    "url",
                    "query",
                    "chat",
                    "message",
                    "messageId",
                    "index",
                    "all",
                    "out",
                    "forceDownload",
                    "graph",
                    "dryRun",
                    "maxBytes",
                ],
            )?;
            let target = opt_str(obj, &["target", "url", "query"]);
            let chat = opt_str(obj, &["chat"]);
            let message = opt_str(obj, &["message", "messageId"]);
            if let Some(t) = target {
                let trimmed = t.trim();
                let lower = trimmed.to_ascii_lowercase();
                if (lower.starts_with("http://") || lower.starts_with("https://")) && !cookies::is_trusted_url(trimmed)
                {
                    return Err(format!(
                        "Refusing direct untrusted URL '{trimmed}' in REPL fetchFile. Pass a Microsoft Teams/SharePoint/OneDrive URL or resolve by archive message/chat."
                    ));
                }
            }
            let index = match obj.get("index") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .ok_or_else(|| "Option 'index' must be a positive integer.".to_string())?
                        as usize,
                ),
            };
            let all = opt_bool_strict(obj, &["all"], false)?;
            let confined_out = match opt_str(obj, &["out"]) {
                Some(raw_out) => Some(confine_download_out(raw_out)?),
                None => None,
            };
            let force_download = opt_bool_strict(obj, &["forceDownload"], false)?;
            let graph = opt_bool_strict(obj, &["graph"], false)?;
            let dry_run = host.low_impact_dry_run(obj)?;
            let max_bytes = opt_u64_strict(obj, &["maxBytes"], 0)?;
            let archive_conn = host.open_optional_archive_conn();
            if let Some(conn) = archive_conn.as_ref() {
                let resolved =
                    fetch::resolve_attachments_opts(conn, target, chat, message, index, all).map_err(|e| e.0)?;
                for att in &resolved {
                    let trimmed = att.url.trim();
                    if !cookies::is_trusted_url(trimmed) {
                        return Err(format!(
                            "Refusing untrusted attachment URL '{trimmed}' in REPL fetchFile. Only Microsoft Teams, SharePoint, and OneDrive URLs are allowed in REPL mode."
                        ));
                    }
                }
            }
            let items = fetch::fetch_with_options(
                archive_conn.as_ref(),
                target,
                chat,
                message,
                index,
                all,
                FetchOptions {
                    out: confined_out.as_deref(),
                    force_download,
                    max_bytes,
                    dry_run,
                    graph,
                },
            )
            .map_err(|e| e.0)?;
            if all {
                Ok(json!({"files": items}))
            } else {
                Ok(items.into_iter().next().unwrap_or(Value::Null))
            }
        }
        "send" => {
            validate_opts(
                "send",
                obj,
                &[
                    "target",
                    "chat",
                    "text",
                    "markdown",
                    "html",
                    "format",
                    "mention",
                    "mentions",
                    "quote",
                    "replyTo",
                    "subject",
                    "important",
                    "urgent",
                    "importance",
                    "files",
                    "file",
                    "images",
                    "image",
                    "clientMessageId",
                    "idempotencyKey",
                    "at",
                    "sendAt",
                    "dryRun",
                ],
            )?;
            let target = opt_str(obj, &["target", "chat"])
                .ok_or_else(|| "send(target, text, opts?) requires a target chat or person.".to_string())?
                .to_string();
            let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let format = opt_format(obj)?;
            let importance = opt_importance(obj)?;
            let mentions = opt_str_list(obj, &["mentions", "mention"]);
            let file_paths: Vec<PathBuf> = opt_str_list(obj, &["files", "file"])
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let image_paths: Vec<PathBuf> = opt_str_list(obj, &["images", "image"])
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let dry_run = host.high_impact_dry_run(obj)?;
            let (files, images) = if dry_run || !host.allow_writes {
                if file_paths.len() > MAX_FILES_PER_MESSAGE {
                    return Err(format!(
                        "Too many Files ({}; max {MAX_FILES_PER_MESSAGE} per message).",
                        file_paths.len()
                    ));
                }
                if image_paths.len() > MAX_IMAGES_PER_MESSAGE {
                    return Err(format!(
                        "Too many Images ({}; max {MAX_IMAGES_PER_MESSAGE} per message).",
                        image_paths.len()
                    ));
                }
                let mut preview_files = Vec::with_capacity(file_paths.len());
                for p in &file_paths {
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("Invalid file path '{}'.", p.display()))?
                        .to_string();
                    let ct = crate::live::compose::guess_mime_from_filename(&name).to_string();
                    preview_files.push(crate::live::service::messages::FileUpload::from_path(
                        name,
                        ct,
                        PathBuf::new(),
                        1,
                    ));
                }
                let mut preview_images = Vec::with_capacity(image_paths.len());
                for p in &image_paths {
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("Invalid image path '{}'.", p.display()))?
                        .to_string();
                    let ct = crate::live::compose::guess_mime_from_filename(&name).to_string();
                    preview_images.push(crate::live::service::messages::MediaUpload {
                        filename: name,
                        content_type: ct,
                        bytes: vec![0u8; 1],
                    });
                }
                (preview_files, preview_images)
            } else {
                let files = load_file_paths(&file_paths, MAX_FILES_PER_MESSAGE, sharepoint::MAX_FILE_BYTES)
                    .map_err(cli_err_to_string)?;
                let images = load_media_paths(&image_paths, MAX_IMAGES_PER_MESSAGE, ams::MAX_IMAGE_BYTES, "Image")
                    .map_err(cli_err_to_string)?;
                (files, images)
            };
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            let res = host
                .live()
                .send_message(
                    src,
                    &principal,
                    SendMessageRequest {
                        target,
                        text,
                        format,
                        reply_to: opt_str(obj, &["replyTo"]).map(str::to_string),
                        quote: opt_str(obj, &["quote"]).map(str::to_string),
                        subject: opt_str(obj, &["subject"]).map(str::to_string),
                        importance,
                        mentions,
                        images,
                        files,
                        client_message_id: opt_str(obj, &["clientMessageId"]).map(str::to_string),
                        idempotency_key: opt_str(obj, &["idempotencyKey"]).map(str::to_string),
                        send_at: opt_str(obj, &["sendAt", "at"]).map(str::to_string),
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())?;
            Ok(res)
        }
        "edit" => {
            validate_opts(
                "edit",
                obj,
                &[
                    "id",
                    "messageId",
                    "msg",
                    "chat",
                    "text",
                    "markdown",
                    "html",
                    "format",
                    "dryRun",
                ],
            )?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| "edit(msgId, text, opts?) requires a message ID.".to_string())?
                .to_string();
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "edit(msgId, text, opts?) requires replacement text.".to_string())?
                .to_string();
            let format = opt_format(obj)?;
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .edit_message(
                    src,
                    &principal,
                    EditMessageRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        text,
                        format,
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "deleteMessage" => {
            validate_opts("deleteMessage", obj, &["id", "messageId", "msg", "chat", "dryRun"])?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| "deleteMessage(msgId, opts?) requires a message ID.".to_string())?
                .to_string();
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .delete_message(
                    src,
                    &principal,
                    MessageActionRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "forward" => {
            validate_opts(
                "forward",
                obj,
                &[
                    "id",
                    "messageId",
                    "msg",
                    "fromChat",
                    "chat",
                    "toChat",
                    "to",
                    "target",
                    "comment",
                    "markdown",
                    "html",
                    "format",
                    "idempotencyKey",
                    "dryRun",
                ],
            )?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| "forward(msgId, toChat, opts?) requires a message ID.".to_string())?
                .to_string();
            let to_chat = opt_str(obj, &["toChat", "to", "target"])
                .ok_or_else(|| "forward(msgId, toChat, opts?) requires a destination chat.".to_string())?
                .to_string();
            let comment = obj.get("comment").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let format = opt_format(obj)?;
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .forward_message(
                    src,
                    &principal,
                    ForwardMessageRequest {
                        from_chat: opt_str(obj, &["fromChat", "chat"]).map(str::to_string),
                        message_id,
                        to_chat,
                        comment,
                        format,
                        idempotency_key: opt_str(obj, &["idempotencyKey"]).map(str::to_string),
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "createDraft" | "updateDraft" => {
            validate_opts(
                op,
                obj,
                &[
                    "draftId",
                    "id",
                    "target",
                    "chat",
                    "text",
                    "markdown",
                    "html",
                    "format",
                    "replyTo",
                    "subject",
                    "important",
                    "urgent",
                    "importance",
                    "mention",
                    "mentions",
                    "at",
                    "sendAt",
                    "idempotencyKey",
                    "dryRun",
                ],
            )?;
            let draft_id = if op == "updateDraft" {
                Some(
                    opt_str(obj, &["draftId", "id"])
                        .ok_or_else(|| "updateDraft(draftId, target, text, opts?) requires a draft ID.".to_string())?
                        .to_string(),
                )
            } else {
                None
            };
            let target = opt_str(obj, &["target", "chat"])
                .ok_or_else(|| format!("{op} requires a target chat."))?
                .to_string();
            let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let format = opt_format(obj)?;
            let importance = opt_importance(obj)?;
            let mentions = opt_str_list(obj, &["mentions", "mention"]);
            let dry_run = host.high_impact_dry_run(obj)?;
            if !dry_run && !policy::is_cli_writes_enabled() {
                return Err(
                    "Live writes are disabled. Set TEAMS_CLI_ENABLE_WRITES=1 and pass --yes (or preview with dryRun: true)."
                        .into(),
                );
            }
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .save_draft(
                    src,
                    &principal,
                    DraftRequest {
                        draft_id,
                        target,
                        text,
                        format,
                        reply_to: opt_str(obj, &["replyTo"]).map(str::to_string),
                        subject: opt_str(obj, &["subject"]).map(str::to_string),
                        importance,
                        mentions,
                        send_at: opt_str(obj, &["sendAt", "at"]).map(str::to_string),
                        idempotency_key: opt_str(obj, &["idempotencyKey"]).map(str::to_string),
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "deleteDraft" => {
            validate_opts("deleteDraft", obj, &["draftId", "id", "dryRun"])?;
            let draft_id = opt_str(obj, &["draftId", "id"])
                .ok_or_else(|| "deleteDraft(draftId, opts?) requires a draft ID.".to_string())?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .delete_draft(src, &principal, DeleteDraftRequest { draft_id, dry_run })
                .map_err(|e| e.to_string())
        }
        "react" | "unreact" => {
            validate_opts(op, obj, &["id", "messageId", "msg", "chat", "reaction", "dryRun"])?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| format!("{op}(msgId, reaction, opts?) requires a message ID."))?
                .to_string();
            let reaction = opt_str(obj, &["reaction"])
                .ok_or_else(|| format!("{op}(msgId, reaction, opts?) requires a reaction."))?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .react_message(
                    src,
                    &principal,
                    ReactMessageRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        reaction,
                        add: op == "react",
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "pin" | "unpin" => {
            validate_opts(op, obj, &["id", "messageId", "msg", "chat", "dryRun"])?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| format!("{op}(msgId, opts?) requires a message ID."))?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .pin_message(
                    src,
                    &principal,
                    MessageActionRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        dry_run,
                    },
                    op == "pin",
                )
                .map_err(|e| e.to_string())
        }
        "save" | "unsave" => {
            validate_opts(op, obj, &["id", "messageId", "msg", "chat", "dryRun"])?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| format!("{op}(msgId, opts?) requires a message ID."))?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .save_message(
                    src,
                    &principal,
                    MessageActionRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        dry_run,
                    },
                    op == "save",
                )
                .map_err(|e| e.to_string())
        }
        "remind" | "unremind" => {
            validate_opts(op, obj, &["id", "messageId", "msg", "chat", "at", "remindAt", "dryRun"])?;
            let message_id = opt_str(obj, &["id", "messageId", "msg"])
                .ok_or_else(|| format!("{op} requires a message ID."))?
                .to_string();
            let remind_at = if op == "remind" {
                Some(
                    opt_str(obj, &["at", "remindAt"])
                        .ok_or_else(|| "remind(msgId, at, opts?) requires a future time.".to_string())?
                        .to_string(),
                )
            } else {
                None
            };
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .set_reminder(
                    src,
                    &principal,
                    ReminderRequest {
                        chat: opt_str(obj, &["chat"]).map(str::to_string),
                        message_id,
                        remind_at,
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "createChat" => {
            validate_opts("createChat", obj, &["members", "people", "topic", "dryRun"])?;
            let members = opt_str_list(obj, &["members", "people"]);
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .create_chat(
                    src,
                    &principal,
                    CreateChatRequest {
                        members,
                        topic: opt_str(obj, &["topic"]).map(str::to_string),
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "renameChat" => {
            validate_opts("renameChat", obj, &["chat", "id", "topic", "dryRun"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| "renameChat(chat, topic, opts?) requires a chat.".to_string())?
                .to_string();
            let topic = opt_str(obj, &["topic"])
                .ok_or_else(|| "renameChat(chat, topic, opts?) requires a topic.".to_string())?
                .to_string();
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .rename_chat(src, &principal, RenameChatRequest { chat, topic, dry_run })
                .map_err(|e| e.to_string())
        }
        "addMember" | "removeMember" => {
            validate_opts(op, obj, &["chat", "id", "member", "person", "dryRun"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| format!("{op}(chat, person, opts?) requires a chat."))?
                .to_string();
            let member = opt_str(obj, &["member", "person"])
                .ok_or_else(|| format!("{op}(chat, person, opts?) requires a person."))?
                .to_string();
            let dry_run = host.high_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .change_member(
                    src,
                    &principal,
                    MemberChangeRequest {
                        chat,
                        member,
                        add: op == "addMember",
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "markRead" | "markUnread" => {
            validate_opts(op, obj, &["chat", "id", "dryRun"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| format!("{op}(chat, opts?) requires a chat."))?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .set_read_state(src, &principal, ChatStateRequest { chat, dry_run }, op == "markRead")
                .map_err(|e| e.to_string())
        }
        "mute" | "unmute" => {
            validate_opts(op, obj, &["chat", "id", "dryRun"])?;
            let chat = opt_str(obj, &["chat", "id"])
                .ok_or_else(|| format!("{op}(chat, opts?) requires a chat."))?
                .to_string();
            let dry_run = host.low_impact_dry_run(obj)?;
            let archive_conn = host.open_optional_archive_conn();
            let src = archive_conn.as_ref().map_or(ArchiveSource::None, ArchiveSource::Conn);
            let principal = host.principal.clone();
            host.live()
                .set_mute_state(src, &principal, ChatStateRequest { chat, dry_run }, op == "mute")
                .map_err(|e| e.to_string())
        }
        "setPresence" => {
            validate_opts(
                "setPresence",
                obj,
                &["availability", "status", "for", "expires", "duration", "dryRun"],
            )?;
            let availability = opt_str(obj, &["availability", "status"])
                .ok_or_else(|| "setPresence(availability, opts?) requires an availability value.".to_string())?;
            let expires = opt_str(obj, &["for", "expires", "duration"]);
            let dry_run = host.low_impact_dry_run(obj)?;
            let principal = host.principal.clone();
            host.live()
                .set_presence(&principal, availability, expires, dry_run)
                .map_err(|e| e.to_string())
        }
        "setStatusMessage" | "clearStatusMessage" => {
            validate_opts(
                op,
                obj,
                &["message", "text", "for", "expires", "duration", "clear", "dryRun"],
            )?;
            let clear = op == "clearStatusMessage" || opt_bool_strict(obj, &["clear"], false)?;
            let message = opt_str(obj, &["message", "text"]);
            let expires = opt_str(obj, &["for", "expires", "duration"]);
            let dry_run = host.low_impact_dry_run(obj)?;
            let principal = host.principal.clone();
            host.live()
                .set_status_message(&principal, message, clear, expires, dry_run)
                .map_err(|e| e.to_string())
        }
        "setWorkLocation" => {
            validate_opts(
                "setWorkLocation",
                obj,
                &["location", "for", "expires", "duration", "dryRun"],
            )?;
            let location = opt_str(obj, &["location"]).ok_or_else(|| {
                "setWorkLocation(location, opts?) requires a location (office|remote|time-off|clear).".to_string()
            })?;
            let expires = opt_str(obj, &["for", "expires", "duration"]);
            let dry_run = host.low_impact_dry_run(obj)?;
            let principal = host.principal.clone();
            host.live()
                .set_work_location(&principal, location, expires, dry_run)
                .map_err(|e| e.to_string())
        }
        "ooo" => {
            validate_opts("ooo", obj, &[])?;
            let principal = host.principal.clone();
            host.live().get_out_of_office(&principal).map_err(|e| e.to_string())
        }
        "setOoo" | "clearOoo" => {
            validate_opts(
                op,
                obj,
                &[
                    "message",
                    "text",
                    "externalMessage",
                    "external",
                    "externalAudience",
                    "audience",
                    "start",
                    "end",
                    "for",
                    "expires",
                    "clear",
                    "dryRun",
                ],
            )?;
            let clear = op == "clearOoo" || opt_bool_strict(obj, &["clear"], false)?;
            let message = opt_str(obj, &["message", "text"]).map(String::from);
            let external_message = opt_str(obj, &["externalMessage", "external"]).map(String::from);
            let external_audience = opt_str(obj, &["externalAudience", "audience"]).map(String::from);
            let start = opt_str(obj, &["start"]).map(String::from);
            let end = opt_str(obj, &["end"]).map(String::from);
            let expires = opt_str(obj, &["for", "expires"]).map(String::from);
            let dry_run = host.low_impact_dry_run(obj)?;
            let principal = host.principal.clone();
            host.live()
                .set_out_of_office(
                    &principal,
                    crate::live::service::presence::OutOfOfficeRequest {
                        message,
                        external_message,
                        external_audience,
                        start,
                        end,
                        expires,
                        clear,
                        dry_run,
                    },
                )
                .map_err(|e| e.to_string())
        }
        "types" => {
            let query = opt_str(obj, &["name", "query"]).unwrap_or("");
            Ok(Value::String(lookup_types(query)))
        }
        "discover" => {
            let query = opt_str(obj, &["query", "q"]).unwrap_or("");
            Ok(discover_catalog(query))
        }
        other => Err(format!("Unknown REPL host operation '{other}'.")),
    }
}

#[derive(Debug, Default)]
struct ScanResult {
    has_top_level_return: bool,
    declared_vars: Vec<String>,
    declared_fns: Vec<String>,
    rewrites: Vec<(usize, usize, String)>,
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_js_keyword(s: &str) -> bool {
    matches!(
        s,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "let"
            | "new"
            | "null"
            | "of"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "async"
            | "await"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Ident(String),
    Punct(char),
    Arrow,
    Other,
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
}

fn tokenize_js(code: &str) -> Vec<Tok> {
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut toks = Vec::new();
    let mut template_expr_depths: Vec<usize> = Vec::new();
    let mut brace_depth = 0usize;

    while i < n {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        if b == b'/' && can_start_regex(toks.last().map(|t: &Tok| &t.kind)) {
            let start = i;
            i += 1;
            let mut in_class = false;
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                    continue;
                }
                if bytes[i] == b'[' {
                    in_class = true;
                } else if bytes[i] == b']' {
                    in_class = false;
                } else if bytes[i] == b'/' && !in_class {
                    i += 1;
                    while i < n && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    break;
                } else if bytes[i] == b'\n' {
                    break;
                }
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
            });
            continue;
        }
        if b == b'\'' || b == b'"' {
            let start = i;
            let quote = b;
            i += 1;
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
            });
            continue;
        }
        if b == b'`' {
            let start = i;
            i += 1;
            let mut opened_expr = false;
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                    continue;
                }
                if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'{' {
                    template_expr_depths.push(brace_depth);
                    brace_depth += 1;
                    i += 2;
                    opened_expr = true;
                    break;
                }
                if bytes[i] == b'`' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
            });
            if opened_expr {
                toks.push(Tok {
                    kind: TokKind::Punct('{'),
                    start: i.saturating_sub(1),
                    end: i,
                });
            }
            continue;
        }
        if b == b'}' && template_expr_depths.last().copied() == Some(brace_depth.saturating_sub(1)) {
            template_expr_depths.pop();
            brace_depth = brace_depth.saturating_sub(1);
            let close_start = i;
            toks.push(Tok {
                kind: TokKind::Punct('}'),
                start: close_start,
                end: close_start + 1,
            });
            let start = i;
            i += 1;
            let mut opened_expr = false;
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                    continue;
                }
                if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'{' {
                    template_expr_depths.push(brace_depth);
                    brace_depth += 1;
                    i += 2;
                    opened_expr = true;
                    break;
                }
                if bytes[i] == b'`' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
            });
            if opened_expr {
                toks.push(Tok {
                    kind: TokKind::Punct('{'),
                    start: i.saturating_sub(1),
                    end: i,
                });
            }
            continue;
        }
        if is_js_ident_start(b) {
            let start = i;
            i += 1;
            while i < n && is_js_ident_cont(bytes[i]) {
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Ident(code[start..i].to_string()),
                start,
                end: i,
            });
            continue;
        }
        if b == b'=' && i + 1 < n && bytes[i + 1] == b'>' {
            toks.push(Tok {
                kind: TokKind::Arrow,
                start: i,
                end: i + 2,
            });
            i += 2;
            continue;
        }
        if matches!(
            b,
            b'{' | b'}' | b'(' | b')' | b'[' | b']' | b';' | b',' | b'=' | b':' | b'.'
        ) {
            if b == b'{' {
                brace_depth += 1;
            } else if b == b'}' {
                brace_depth = brace_depth.saturating_sub(1);
            }
            toks.push(Tok {
                kind: TokKind::Punct(b as char),
                start: i,
                end: i + 1,
            });
            i += 1;
            continue;
        }
        toks.push(Tok {
            kind: TokKind::Other,
            start: i,
            end: i + 1,
        });
        i += 1;
    }
    toks
}

fn can_start_regex(prev: Option<&TokKind>) -> bool {
    match prev {
        None => true,
        Some(TokKind::Arrow) => true,
        Some(TokKind::Punct(c)) => matches!(c, '(' | '[' | '{' | ';' | ',' | '=' | ':'),
        Some(TokKind::Ident(w)) => matches!(
            w.as_str(),
            "return" | "throw" | "case" | "in" | "of" | "typeof" | "void" | "delete" | "new" | "await" | "yield"
        ),
        Some(TokKind::Other) => true,
    }
}

fn push_unique(list: &mut Vec<String>, seen: &mut HashSet<String>, name: String) {
    if !name.is_empty() && !is_js_keyword(&name) && !is_reserved_binding_name(&name) && seen.insert(name.clone()) {
        list.push(name);
    }
}

fn parse_binding_pattern(toks: &[Tok], mut idx: usize, out: &mut Vec<String>, seen: &mut HashSet<String>) -> usize {
    if idx >= toks.len() {
        return idx;
    }
    match &toks[idx].kind {
        TokKind::Ident(name) => {
            push_unique(out, seen, name.clone());
            idx + 1
        }
        TokKind::Punct('{') => {
            idx += 1;
            while idx < toks.len() {
                if toks[idx].kind == TokKind::Punct('}') {
                    return idx + 1;
                }
                if toks[idx].kind == TokKind::Punct(',') {
                    idx += 1;
                    continue;
                }
                if toks[idx].kind == TokKind::Punct('.') {
                    while idx < toks.len() && toks[idx].kind == TokKind::Punct('.') {
                        idx += 1;
                    }
                    if let Some(TokKind::Ident(name)) = toks.get(idx).map(|t| &t.kind) {
                        push_unique(out, seen, name.clone());
                        idx += 1;
                    }
                    continue;
                }
                if let Some(TokKind::Ident(key)) = toks.get(idx).map(|t| &t.kind) {
                    if toks.get(idx + 1).map(|t| &t.kind) == Some(&TokKind::Punct(':')) {
                        idx = parse_binding_pattern(toks, idx + 2, out, seen);
                    } else {
                        push_unique(out, seen, key.clone());
                        idx += 1;
                    }
                } else {
                    idx += 1;
                }
                if toks.get(idx).map(|t| &t.kind) == Some(&TokKind::Punct('=')) {
                    idx = skip_initializer(toks, idx + 1, '}');
                }
            }
            idx
        }
        TokKind::Punct('[') => {
            idx += 1;
            while idx < toks.len() {
                if toks[idx].kind == TokKind::Punct(']') {
                    return idx + 1;
                }
                if toks[idx].kind == TokKind::Punct(',') {
                    idx += 1;
                    continue;
                }
                if toks[idx].kind == TokKind::Punct('.') {
                    while idx < toks.len() && toks[idx].kind == TokKind::Punct('.') {
                        idx += 1;
                    }
                }
                idx = parse_binding_pattern(toks, idx, out, seen);
                if toks.get(idx).map(|t| &t.kind) == Some(&TokKind::Punct('=')) {
                    idx = skip_initializer(toks, idx + 1, ']');
                }
            }
            idx
        }
        _ => idx + 1,
    }
}

fn skip_initializer(toks: &[Tok], mut idx: usize, stop_close: char) -> usize {
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while idx < toks.len() {
        match toks[idx].kind {
            TokKind::Punct('{') => brace += 1,
            TokKind::Punct('}') => {
                if brace == 0 && paren == 0 && bracket == 0 && stop_close == '}' {
                    return idx;
                }
                brace = brace.saturating_sub(1);
            }
            TokKind::Punct('(') => paren += 1,
            TokKind::Punct(')') => paren = paren.saturating_sub(1),
            TokKind::Punct('[') => bracket += 1,
            TokKind::Punct(']') => {
                if brace == 0 && paren == 0 && bracket == 0 && stop_close == ']' {
                    return idx;
                }
                bracket = bracket.saturating_sub(1);
            }
            TokKind::Punct(',') | TokKind::Punct(';') if brace == 0 && paren == 0 && bracket == 0 => {
                return idx;
            }
            _ => {}
        }
        idx += 1;
    }
    idx
}

fn apply_rewrites(code: &str, rewrites: &[(usize, usize, String)]) -> String {
    if rewrites.is_empty() {
        return code.to_string();
    }
    let mut out = String::with_capacity(code.len() + 64);
    let mut pos = 0;
    for (start, end, repl) in rewrites {
        if *start >= pos && *end <= code.len() {
            out.push_str(&code[pos..*start]);
            out.push_str(repl);
            pos = *end;
        }
    }
    out.push_str(&code[pos..]);
    out
}

fn scan_top_level(code: &str) -> ScanResult {
    let toks = tokenize_js(code);
    let mut res = ScanResult::default();
    let mut seen_vars = HashSet::new();
    let mut seen_fns = HashSet::new();

    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut fn_brace_stack: Vec<usize> = Vec::new();
    let mut pending_fn_body = false;

    let mut i = 0;
    let mut method_paren_depth: Option<usize> = None;
    while i < toks.len() {
        let prev_is_dot = i > 0 && toks[i - 1].kind == TokKind::Punct('.');
        match &toks[i].kind {
            TokKind::Punct('{') => {
                brace_depth += 1;
                if pending_fn_body && paren_depth == 0 {
                    fn_brace_stack.push(brace_depth);
                    pending_fn_body = false;
                }
            }
            TokKind::Punct('}') => {
                if fn_brace_stack.last().copied() == Some(brace_depth) {
                    fn_brace_stack.pop();
                }
                brace_depth = brace_depth.saturating_sub(1);
            }
            TokKind::Punct('(') => {
                if brace_depth > 0
                    && !pending_fn_body
                    && i > 0
                    && let TokKind::Ident(prev_word) = &toks[i - 1].kind
                    && !matches!(prev_word.as_str(), "if" | "for" | "while" | "switch" | "catch" | "with")
                    && (i < 2
                        || matches!(
                            toks[i - 2].kind,
                            TokKind::Punct('{') | TokKind::Punct(',') | TokKind::Punct(';') | TokKind::Punct('}')
                        )
                        || matches!(&toks[i - 2].kind, TokKind::Ident(w) if matches!(w.as_str(), "get" | "set" | "async" | "static")))
                {
                    method_paren_depth = Some(paren_depth);
                }
                paren_depth += 1;
            }
            TokKind::Punct(')') => {
                paren_depth = paren_depth.saturating_sub(1);
                if method_paren_depth == Some(paren_depth) {
                    method_paren_depth = None;
                    if toks.get(i + 1).map(|t| &t.kind) == Some(&TokKind::Punct('{')) {
                        pending_fn_body = true;
                    }
                }
            }
            TokKind::Punct('[') => bracket_depth += 1,
            TokKind::Punct(']') => bracket_depth = bracket_depth.saturating_sub(1),
            TokKind::Arrow => {
                if toks.get(i + 1).map(|t| &t.kind) == Some(&TokKind::Punct('{')) {
                    pending_fn_body = true;
                }
            }
            TokKind::Ident(word) if !prev_is_dot => {
                let next_is_colon = toks.get(i + 1).map(|t| &t.kind) == Some(&TokKind::Punct(':'));
                if word == "return" && !next_is_colon && fn_brace_stack.is_empty() {
                    res.has_top_level_return = true;
                } else if word == "function" && !next_is_colon {
                    pending_fn_body = true;
                    let is_statement = i == 0 || matches!(toks[i - 1].kind, TokKind::Punct(';') | TokKind::Punct('}'));
                    if is_statement
                        && brace_depth == 0
                        && paren_depth == 0
                        && bracket_depth == 0
                        && let Some(next_tok) = toks.get(i + 1)
                        && let TokKind::Ident(fname) = &next_tok.kind
                        && !is_reserved_binding_name(fname)
                    {
                        push_unique(&mut res.declared_fns, &mut seen_fns, fname.clone());
                        res.rewrites
                            .push((toks[i].start, next_tok.end, format!("var {fname} = function {fname}")));
                    }
                } else if matches!(word.as_str(), "const" | "let" | "var")
                    && !next_is_colon
                    && brace_depth == 0
                    && paren_depth == 0
                    && bracket_depth == 0
                {
                    if word != "var" {
                        res.rewrites.push((toks[i].start, toks[i].end, "var".to_string()));
                    }
                    let mut j = i + 1;
                    while j < toks.len() {
                        j = parse_binding_pattern(&toks, j, &mut res.declared_vars, &mut seen_vars);
                        if toks.get(j).map(|t| &t.kind) == Some(&TokKind::Punct('=')) {
                            j = skip_initializer(&toks, j + 1, ';');
                        }
                        if toks.get(j).map(|t| &t.kind) == Some(&TokKind::Punct(',')) {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    res
}

const REPL_PRELUDE_JS: &str = r#"
(function () {
  const __nativeCall = globalThis.__teams_call;
  const __nativeLog = globalThis.__teams_log;
  const __nativeSaveVar = globalThis.__teams_save_var;
  const __nativeSaveFn = globalThis.__teams_save_fn;
  delete globalThis.__teams_call;
  delete globalThis.__teams_log;
  delete globalThis.__teams_save_var;
  delete globalThis.__teams_save_fn;

  const __fnToString = Function.prototype.call.bind(Function.prototype.toString);
  const __jsonStringify = JSON.stringify;
  const __jsonParse = JSON.parse;

  const __call = function (op, args) {
    const raw = __nativeCall(op, __jsonStringify(args || {}));
    const parsed = __jsonParse(raw);
    if (!parsed.ok) {
      throw new Error(parsed.error || ("REPL error in " + op));
    }
    return parsed.value;
  };

  const __reqStr = function (v, label) {
    if (v === undefined || v === null || String(v).trim() === "") {
      throw new TypeError(label + " is required.");
    }
    return String(v);
  };

  const __chatId = function (c) {
    if (typeof c === "string") return c;
    if (c && typeof c === "object") {
      if (typeof c.__teamsChatId === "string") return c.__teamsChatId;
      if (typeof c.id === "string") return c.id;
    }
    return undefined;
  };

  const __wrapChat = function (obj) {
    if (!obj || typeof obj !== "object" || typeof obj.__teamsChatId !== "string") {
      return obj;
    }
    const cid = obj.__teamsChatId;
    const attach = function (name, fn) {
      Object.defineProperty(obj, name, { value: fn, enumerable: false, configurable: true });
    };
    attach("messages", function (opts) { return messages(cid, opts); });
    attach("search", function (query, opts) {
      if (typeof query === "object" && query !== null) {
        return search(Object.assign({}, query, { chat: cid }));
      }
      return search(query, Object.assign({}, opts || {}, { chat: cid }));
    });
    attach("files", function (opts) {
      if (typeof opts === "string") return files({ query: opts, chat: cid });
      return files(Object.assign({}, opts || {}, { chat: cid }));
    });
    attach("members", function (opts) { return members(cid, opts); });
    attach("threads", function (opts) { return threads(cid, opts); });
    attach("pinned", function (opts) { return pinned(Object.assign({}, opts || {}, { chat: cid })); });
    attach("drafts", function (opts) { return drafts(Object.assign({}, opts || {}, { chat: cid })); });
    attach("mentions", function (opts) { return mentions(Object.assign({}, opts || {}, { chat: cid })); });
    attach("changes", function (opts) { return changes(Object.assign({}, opts || {}, { chat: cid })); });
    attach("export", function (opts) { return exportChat(cid, opts); });
    attach("backfill", function (opts) { return backfill(cid, opts); });
    attach("send", function (text, opts) { return send(cid, text, opts); });
    attach("createDraft", function (text, opts) { return createDraft(cid, text, opts); });
    attach("rename", function (topic, opts) { return renameChat(cid, topic, opts); });
    attach("addMember", function (person, opts) { return addMember(cid, person, opts); });
    attach("removeMember", function (person, opts) { return removeMember(cid, person, opts); });
    attach("markRead", function (opts) { return markRead(cid, opts); });
    attach("markUnread", function (opts) { return markUnread(cid, opts); });
    attach("mute", function (opts) { return mute(cid, opts); });
    attach("unmute", function (opts) { return unmute(cid, opts); });
    return obj;
  };

  const __hydrate = function (val) {
    if (Array.isArray(val)) return val.map(__hydrate);
    if (val && typeof val === "object") {
      if (typeof val.__teamsChatId === "string") {
        return __wrapChat(val);
      }
      for (const k of Object.keys(val)) {
        val[k] = __hydrate(val[k]);
      }
    }
    return val;
  };
  Object.defineProperty(globalThis, "__teams_hydrate", {
    value: __hydrate,
    writable: false,
    configurable: false,
    enumerable: false,
  });

  const __fmtLog = function (args) {
    return Array.prototype.map.call(args, function (a) {
      if (typeof a === "string") return a;
      if (a === undefined) return "undefined";
      try { return JSON.stringify(a); } catch (_) { return String(a); }
    }).join(" ");
  };

  globalThis.console = {
    log: function () { __nativeLog("log", __fmtLog(arguments)); },
    info: function () { __nativeLog("info", __fmtLog(arguments)); },
    warn: function () { __nativeLog("warn", __fmtLog(arguments)); },
    error: function () { __nativeLog("error", __fmtLog(arguments)); },
  };

  globalThis.status = function () { return __call("status", {}); };
  globalThis.inbox = function (opts) { return __call("inbox", opts || {}); };
  globalThis.digest = function (opts) { return __call("digest", opts || {}); };
  globalThis.chats = function (opts) {
    if (typeof opts === "string") return __call("chats", { query: opts });
    return __call("chats", opts || {});
  };
  globalThis.chat = function (target) {
    return __wrapChat(__call("chat", { chat: __chatId(target) || target }));
  };
  globalThis.messages = function (target, opts) {
    if (typeof target === "object" && target !== null && !target.__teamsChatId && !target.id) {
      const o = Object.assign({}, target);
      if (o.chat) o.chat = __chatId(o.chat);
      return __call("messages", o);
    }
    return __call("messages", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.around = function (msgId, opts) {
    const id = __reqStr(msgId, "msgId");
    if (typeof opts === "number") return __call("around", { id: id, context: opts });
    return __call("around", Object.assign({}, opts || {}, { id: id }));
  };
  globalThis.message = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("message", o);
  };
  globalThis.search = function (query, opts) {
    if (typeof query === "object" && query !== null) {
      const o = Object.assign({}, query);
      if (o.chat) o.chat = __chatId(o.chat);
      return __call("search", o);
    }
    const o = Object.assign({}, opts || {});
    if (query !== undefined && query !== null) o.query = String(query);
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("search", o);
  };
  globalThis.threads = function (target, opts) {
    return __call("threads", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.members = function (target, opts) {
    return __call("members", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.people = function (query, opts) {
    if (typeof query === "object" && query !== null) return __call("people", query);
    const o = Object.assign({}, opts || {});
    if (query !== undefined && query !== null) o.query = String(query);
    return __call("people", o);
  };
  globalThis.person = function (target, opts) {
    return __call("person", Object.assign({}, opts || {}, { person: __reqStr(target, "person") }));
  };
  globalThis.files = function (opts) {
    if (typeof opts === "string") return __call("files", { query: opts });
    const o = Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("files", o);
  };
  globalThis.mentions = function (opts) {
    const o = Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("mentions", o);
  };
  globalThis.changes = function (opts) {
    const o = Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("changes", o);
  };
  globalThis.calls = function (opts) { return __call("calls", opts || {}); };
  globalThis.meetings = function (opts) {
    if (typeof opts === "string") return __call("meetings", { query: opts });
    return __call("meetings", opts || {});
  };
  globalThis.recaps = function (opts) {
    if (typeof opts === "string") return __call("recaps", { query: opts });
    return __call("recaps", opts || {});
  };
  globalThis.saved = function (opts) { return __call("saved", opts || {}); };
  globalThis.pinned = function (opts) {
    const o = typeof opts === "string" ? { chat: opts } : Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("pinned", o);
  };
  globalThis.drafts = function (opts) {
    const o = typeof opts === "string" ? { chat: opts } : Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("drafts", o);
  };
  globalThis.reminders = function (opts) { return __call("reminders", opts || {}); };
  globalThis.sync = function (opts) { return __call("sync", opts || {}); };
  globalThis.backfill = function (target, opts) {
    if (typeof target === "object" && target !== null && !target.__teamsChatId && !target.id) {
      const o = Object.assign({}, target);
      if (o.chat) o.chat = __chatId(o.chat);
      return __call("backfill", o);
    }
    const o = Object.assign({}, opts || {});
    if (target !== undefined && target !== null) o.chat = __chatId(target);
    return __call("backfill", o);
  };
  globalThis.presence = function (peopleArg) {
    if (peopleArg === undefined || peopleArg === null) return __call("presence", {});
    return __call("presence", { people: Array.isArray(peopleArg) ? peopleArg : [String(peopleArg)] });
  };
  globalThis.liveStatus = function () { return __call("liveStatus", {}); };
  globalThis.authStatus = function () { return __call("authStatus", {}); };
  globalThis.doctor = function () { return __call("doctor", {}); };
  globalThis.stats = function (opts) { return __call("stats", opts || {}); };
  globalThis.records = function (source, opts) {
    if (typeof source === "object" && source !== null) return __call("records", source);
    const o = Object.assign({}, opts || {});
    if (source !== undefined && source !== null) o.source = String(source);
    return __call("records", o);
  };
  globalThis.exportChat = function (target, opts) {
    return __call("exportChat", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.hydrate = function (opts) {
    if (typeof opts === "string") return __call("hydrate", { chat: opts });
    const o = Object.assign({}, opts || {});
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("hydrate", o);
  };
  globalThis.fetchFile = function (target, opts) {
    if (typeof target === "object" && target !== null) {
      const o = Object.assign({}, target);
      if (o.chat) o.chat = __chatId(o.chat);
      return __call("fetchFile", o);
    }
    const o = Object.assign({}, opts || {});
    if (target !== undefined && target !== null) o.target = String(target);
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("fetchFile", o);
  };
  globalThis.download = globalThis.fetchFile;

  globalThis.send = function (target, text, opts) {
    const o = Object.assign({}, opts || {}, { target: __chatId(target) || __reqStr(target, "target"), text: text === undefined || text === null ? "" : String(text) });
    return __call("send", o);
  };
  globalThis.edit = function (msgId, text, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId"), text: __reqStr(text, "text") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("edit", o);
  };
  globalThis.deleteMessage = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("deleteMessage", o);
  };
  globalThis.del = globalThis.deleteMessage;
  globalThis.forward = function (msgId, toChat, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId"), toChat: __chatId(toChat) || __reqStr(toChat, "toChat") });
    if (o.fromChat) o.fromChat = __chatId(o.fromChat);
    return __call("forward", o);
  };
  globalThis.createDraft = function (target, text, opts) {
    const o = Object.assign({}, opts || {}, { target: __chatId(target) || __reqStr(target, "target"), text: text === undefined || text === null ? "" : String(text) });
    return __call("createDraft", o);
  };
  globalThis.updateDraft = function (draftId, target, text, opts) {
    const o = Object.assign({}, opts || {}, { draftId: __reqStr(draftId, "draftId"), target: __chatId(target) || __reqStr(target, "target"), text: __reqStr(text, "text") });
    return __call("updateDraft", o);
  };
  globalThis.deleteDraft = function (draftId, opts) {
    return __call("deleteDraft", Object.assign({}, opts || {}, { draftId: __reqStr(draftId, "draftId") }));
  };
  globalThis.react = function (msgId, reaction, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId"), reaction: __reqStr(reaction, "reaction") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("react", o);
  };
  globalThis.unreact = function (msgId, reaction, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId"), reaction: __reqStr(reaction, "reaction") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("unreact", o);
  };
  globalThis.pin = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("pin", o);
  };
  globalThis.unpin = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("unpin", o);
  };
  globalThis.save = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("save", o);
  };
  globalThis.unsave = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("unsave", o);
  };
  globalThis.remind = function (msgId, at, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId"), at: __reqStr(at, "at") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("remind", o);
  };
  globalThis.unremind = function (msgId, opts) {
    const o = Object.assign({}, opts || {}, { id: __reqStr(msgId, "msgId") });
    if (o.chat) o.chat = __chatId(o.chat);
    return __call("unremind", o);
  };
  globalThis.createChat = function (peopleArg, opts) {
    const membersList = Array.isArray(peopleArg) ? peopleArg.map(p => __reqStr(p, "member")) : [__reqStr(peopleArg, "people")];
    return __call("createChat", Object.assign({}, opts || {}, { members: membersList }));
  };
  globalThis.renameChat = function (target, topic, opts) {
    return __call("renameChat", Object.assign({}, opts || {}, { chat: __chatId(target), topic: __reqStr(topic, "topic") }));
  };
  globalThis.addMember = function (target, personArg, opts) {
    return __call("addMember", Object.assign({}, opts || {}, { chat: __chatId(target), person: __reqStr(personArg, "person") }));
  };
  globalThis.removeMember = function (target, personArg, opts) {
    return __call("removeMember", Object.assign({}, opts || {}, { chat: __chatId(target), person: __reqStr(personArg, "person") }));
  };
  globalThis.markRead = function (target, opts) {
    return __call("markRead", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.markUnread = function (target, opts) {
    return __call("markUnread", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.mute = function (target, opts) {
    return __call("mute", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.unmute = function (target, opts) {
    return __call("unmute", Object.assign({}, opts || {}, { chat: __chatId(target) }));
  };
  globalThis.setPresence = function (availability, opts) {
    return __call("setPresence", Object.assign({}, opts || {}, { availability: __reqStr(availability, "availability") }));
  };
  globalThis.setStatusMessage = function (text, opts) {
    return __call("setStatusMessage", Object.assign({}, opts || {}, { message: __reqStr(text, "text"), clear: false }));
  };
  globalThis.clearStatusMessage = function (opts) {
    return __call("clearStatusMessage", Object.assign({}, opts || {}, { clear: true }));
  };
  globalThis.setWorkLocation = function (location, opts) {
    return __call("setWorkLocation", Object.assign({}, opts || {}, { location: __reqStr(location, "location") }));
  };
  globalThis.ooo = function () {
    return __call("ooo", {});
  };
  globalThis.setOoo = function (text, opts) {
    return __call("setOoo", Object.assign({}, opts || {}, { message: __reqStr(text, "text"), clear: false }));
  };
  globalThis.clearOoo = function (opts) {
    return __call("clearOoo", Object.assign({}, opts || {}, { clear: true }));
  };

  globalThis.discover = function (query) {
    return __call("discover", query ? { query: String(query) } : {});
  };

  globalThis.types = function (name) {
    return __call("types", name ? { name: String(name) } : {});
  };

  globalThis.shape = function (val, maxDepth) {
    const limit = typeof maxDepth === "number" ? maxDepth : 3;
    const walk = function (v, depth) {
      if (v === null) return "null";
      if (Array.isArray(v)) {
        if (v.length === 0) return "Array(0)";
        const first = v[0];
        if (first && typeof first === "object" && !Array.isArray(first)) {
          const keys = Object.keys(first).filter(k => k !== "__teamsChatId").slice(0, 14);
          return "Array(" + v.length + ") [{ " + keys.join(", ") + (Object.keys(first).length > 14 ? ", ..." : "") + " }]";
        }
        return "Array(" + v.length + ") [" + typeof first + "]";
      }
      if (typeof v === "object") {
        const keys = Object.keys(v).filter(k => k !== "__teamsChatId");
        if (depth <= 0) return "Object(" + keys.length + ") {" + keys.slice(0, 10).join(", ") + "}";
        const out = {};
        for (const k of keys.slice(0, 24)) {
          out[k] = walk(v[k], depth - 1);
        }
        return out;
      }
      return typeof v;
    };
    return walk(val, limit);
  };

  globalThis.help = function (topic) {
    const t = typeof topic === "string" ? topic.trim().toLowerCase() : "";
    if (t === "writes" || t === "write") {
      return [
        "teams repl — Live Write API",
        "High-impact (dry-run by default; requires CLI `--yes` AND `TEAMS_CLI_ENABLE_WRITES=1`):",
        "  send(target, text, {markdown,html,mention,quote,replyTo,subject,important,urgent,files,images,idempotencyKey,at,dryRun})",
        "  edit(msgId, text, {chat,markdown,html,dryRun})  |  deleteMessage(msgId, {chat,dryRun})  |  forward(msgId, toChat, {fromChat,comment,markdown,dryRun})",
        "  createDraft(target, text, opts)  |  updateDraft(draftId, target, text, opts)",
        "  createChat(people[], {topic,dryRun})  |  renameChat(chat, topic, opts)  |  addMember(chat, person, opts)  |  removeMember(chat, person, opts)",
        "Low-impact (direct unless CLI `--dry-run` or `{dryRun: true}`):",
        "  react/unreact(msgId, reaction, {chat,dryRun})  |  pin/unpin(msgId, opts)  |  save/unsave(msgId, opts)",
        "  remind(msgId, at, opts)  |  unremind(msgId, opts)  |  deleteDraft(draftId, opts)",
        "  markRead/markUnread/mute/unmute(chat, opts)",
        "  setPresence(available|busy|dnd|brb|away|offline|reset, {for,dryRun})",
        "  setStatusMessage(text, {for,dryRun})  |  clearStatusMessage(opts)  |  setWorkLocation(office|remote|time-off|clear, {for,dryRun})",
        "  ooo()  |  setOoo(text, {externalMessage,externalAudience,start,end,for,dryRun})  |  clearOoo(opts)",
      ].join("\n");
    }
    if (t) {
      return globalThis.types(topic);
    }
    return [
      "teams repl — sandboxed QuickJS code mode over your Teams archive, live reads, files, and guarded writes.",
      "Introspection: types() for full .d.ts, types('Message'|'search'|'send') for targeted TypeScript definitions, shape(val) to inspect any returned object.",
      "Archive (with return shapes):",
      "  status() -> { healthy, counts, range, lastSync, graphAuth }  |  doctor()  |  authStatus()  |  stats({since,errors,raw})",
      "  inbox({since,limit}) -> { unreadChats, awaitingReply, mentions, unreadActivities, counts }",
      "  digest({since,limit}) -> { counts, unreadChats, awaitingReply, mentions, changes, missedCalls, meetings, recaps }",
      "  chats(q|{query,kind,member,limit,all}) -> { chats, total }",
      "  chat(nameOrId) -> Chat handle (.messages .search .files .members .threads .pinned .drafts .mentions .changes .export .backfill .send .createDraft .rename .addMember .removeMember .markRead .markUnread .mute .unmute)",
      "  search(q, {chat,from,since,until,limit,relevance,history,count,hasAttachments}) -> { results, matched, truncated }",
      "  messages(chat, {since,until,from,limit,thread,history,events,live}) -> { chat, messages, matched, truncated }",
      "  around(msgId, context|{context,chat}) -> { chat, messages, aroundMessageId }",
      "  message(msgId, {chat,live})  |  threads(chat, opts)  |  members(chat, {live})  |  exportChat(chat, opts) -> markdown",
      "  people(q, {limit,bots}) -> { people }  |  person(nameOrEmail, {limit}) -> { person, sharedChats, recentFiles }",
      "  files(q|{query,chat,from,kind,type,since,until,limit}) -> { attachments, matched, truncated }",
      "  mentions/changes/calls/meetings/recaps/saved/pinned/drafts/reminders/records(opts)",
      "Live & Files:",
      "  sync({force}), backfill(chat?, {all,since,maxPages}), hydrate({chat,people,calendar}), presence(person|people[]), liveStatus(),",
      "  fetchFile(target?, {chat,message,index,all,out,forceDownload,graph,dryRun,maxBytes}) (alias: download)",
      "Writes: send, edit, deleteMessage, forward, createDraft, updateDraft, deleteDraft, react, unreact, pin, unpin, save, unsave,",
      "  remind, unremind, createChat, renameChat, addMember, removeMember, markRead, markUnread, mute, unmute,",
      "  setPresence, setStatusMessage, clearStatusMessage, setWorkLocation, ooo, setOoo, clearOoo. Call help('writes') or types('send') for exact options.",
      "Persistence: top-level const/let/var/function and `state` persist per session; outputs >12KB spill to $out1, $out2, ...",
    ].join("\n");
  };

  globalThis.teams = {
    status: globalThis.status,
    inbox: globalThis.inbox,
    digest: globalThis.digest,
    chats: globalThis.chats,
    chat: globalThis.chat,
    messages: globalThis.messages,
    around: globalThis.around,
    message: globalThis.message,
    search: globalThis.search,
    threads: globalThis.threads,
    members: globalThis.members,
    people: globalThis.people,
    person: globalThis.person,
    files: globalThis.files,
    mentions: globalThis.mentions,
    changes: globalThis.changes,
    calls: globalThis.calls,
    meetings: globalThis.meetings,
    recaps: globalThis.recaps,
    saved: globalThis.saved,
    pinned: globalThis.pinned,
    drafts: globalThis.drafts,
    reminders: globalThis.reminders,
    records: globalThis.records,
    exportChat: globalThis.exportChat,
    doctor: globalThis.doctor,
    stats: globalThis.stats,
    authStatus: globalThis.authStatus,
    sync: globalThis.sync,
    backfill: globalThis.backfill,
    hydrate: globalThis.hydrate,
    presence: globalThis.presence,
    liveStatus: globalThis.liveStatus,
    fetchFile: globalThis.fetchFile,
    download: globalThis.fetchFile,
    send: globalThis.send,
    edit: globalThis.edit,
    delete: globalThis.deleteMessage,
    deleteMessage: globalThis.deleteMessage,
    forward: globalThis.forward,
    createDraft: globalThis.createDraft,
    updateDraft: globalThis.updateDraft,
    deleteDraft: globalThis.deleteDraft,
    react: globalThis.react,
    unreact: globalThis.unreact,
    pin: globalThis.pin,
    unpin: globalThis.unpin,
    save: globalThis.save,
    unsave: globalThis.unsave,
    remind: globalThis.remind,
    unremind: globalThis.unremind,
    createChat: globalThis.createChat,
    renameChat: globalThis.renameChat,
    addMember: globalThis.addMember,
    removeMember: globalThis.removeMember,
    markRead: globalThis.markRead,
    markUnread: globalThis.markUnread,
    mute: globalThis.mute,
    unmute: globalThis.unmute,
    setPresence: globalThis.setPresence,
    setStatusMessage: globalThis.setStatusMessage,
    clearStatusMessage: globalThis.clearStatusMessage,
    setWorkLocation: globalThis.setWorkLocation,
    ooo: globalThis.ooo,
    setOoo: globalThis.setOoo,
    clearOoo: globalThis.clearOoo,
    discover: globalThis.discover,
    types: globalThis.types,
    shape: globalThis.shape,
    help: globalThis.help,
  };

  const __persist = function (name, val) {
    if (typeof val === "function") {
      __nativeSaveFn(name, __fnToString(val));
      return;
    }
    if (val === undefined) return;
    try {
      const s = __jsonStringify(val);
      if (typeof s === "string") {
        __nativeSaveVar(name, s);
      }
    } catch (_) {}
  };
  Object.defineProperty(globalThis, "__teams_persist_value", {
    value: __persist,
    writable: false,
    configurable: false,
    enumerable: false,
  });

  Object.freeze(globalThis.console);
  Object.freeze(globalThis.teams);
  for (const __k of Object.keys(globalThis.teams)) {
    if (__k in globalThis) {
      Object.defineProperty(globalThis, __k, {
        value: globalThis[__k],
        writable: false,
        configurable: false,
        enumerable: true,
      });
    }
  }
  for (const __k of ["console", "teams", "del"]) {
    Object.defineProperty(globalThis, __k, {
      value: globalThis[__k],
      writable: false,
      configurable: false,
      enumerable: true,
    });
  }
})();
"#;

fn format_caught_error<'js>(
    ctx: &rquickjs::Ctx<'js>,
    err: CaughtError<'js>,
    deadline: Instant,
    timeout: Duration,
) -> String {
    if Instant::now() >= deadline {
        return format!("REPL script timed out after {:.1}s.", timeout.as_secs_f64());
    }
    match err {
        CaughtError::Exception(val) => {
            if let Some(exc) = val.as_exception() {
                let msg = exc.message().unwrap_or_else(|| "JavaScript exception".to_string());
                if msg.contains("interrupted") {
                    return format!("REPL script timed out after {:.1}s.", timeout.as_secs_f64());
                }
                if let Some(stack) = exc.stack() {
                    let first_frame = stack.lines().next().unwrap_or("").trim();
                    if !first_frame.is_empty() {
                        return format!("{msg} ({first_frame})");
                    }
                }
                msg
            } else {
                val.to_string()
            }
        }
        CaughtError::Value(val) => ctx
            .json_stringify(val)
            .ok()
            .flatten()
            .and_then(|s| s.to_string().ok())
            .unwrap_or_else(|| "JavaScript value thrown".to_string()),
        CaughtError::Error(e) => {
            let msg = e.to_string();
            if msg.contains("interrupted") {
                format!("REPL script timed out after {:.1}s.", timeout.as_secs_f64())
            } else {
                msg
            }
        }
    }
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_encoded_len(v: &Value) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, v);
    counter.0
}

fn safe_display_key(k: &str) -> String {
    let cleaned: String = k
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(48)
        .collect();
    if k.chars().count() > 48 {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

fn describe_value_brief(v: &Value, depth: usize) -> String {
    match v {
        Value::Array(a) => {
            if let Some(Value::Object(first)) = a.first() {
                let cap = if depth == 0 { 8 } else { 6 };
                let keys: Vec<String> = first.keys().take(cap).map(|k| safe_display_key(k)).collect();
                let ellipsis = if first.len() > cap { ", …" } else { "" };
                format!("Array({}) [{{ {}{ellipsis} }}]", a.len(), keys.join(", "))
            } else {
                format!("Array({})", a.len())
            }
        }
        Value::Object(o) => {
            if o.is_empty() {
                return "Object(0)".into();
            }
            if depth == 0 {
                let cap = 6;
                let inner: Vec<String> = o
                    .iter()
                    .take(cap)
                    .map(|(k, v)| format!("{}: {}", safe_display_key(k), describe_value_brief(v, depth + 1)))
                    .collect();
                let ellipsis = if o.len() > cap { ", …" } else { "" };
                format!("{{ {}{ellipsis} }}", inner.join(", "))
            } else {
                let cap = 5;
                let keys: Vec<String> = o.keys().take(cap).map(|k| safe_display_key(k)).collect();
                let ellipsis = if o.len() > cap { ", …" } else { "" };
                format!("Object({}) {{ {}{ellipsis} }}", o.len(), keys.join(", "))
            }
        }
        Value::String(s) => format!("String({})", s.chars().count()),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
    }
}

fn summarize_spilled_value(val: &Value, var_name: &str, bytes: usize, session_name: &str) -> String {
    let kb = bytes as f64 / 1024.0;
    let sess_flag = if session_name == "default" {
        String::new()
    } else {
        format!(" --session {session_name}")
    };
    let mut lines = Vec::new();
    match val {
        Value::Array(items) => {
            lines.push(format!("Spilled to {var_name} ({} items, {kb:.1} KB).", items.len()));
            if let Some(Value::Object(first)) = items.first() {
                let keys: Vec<String> = first.keys().take(12).map(|k| safe_display_key(k)).collect();
                lines.push(format!("Item fields: [{}]", keys.join(", ")));
            }
            if !items.is_empty() {
                lines.push("Preview (first 2 items):".into());
                for item in items.iter().take(2) {
                    let s = serde_json::to_string(item).unwrap_or_default();
                    lines.push(format!("  {}", truncate_chars(&s, 240)));
                }
            }
            lines.push(format!(
                "Next: teams repl{sess_flag} 'return {var_name}.slice(0, 10)'  (or pass --full / --out result.json)"
            ));
        }
        Value::Object(map) => {
            lines.push(format!(
                "Spilled to {var_name} (object with {} keys, {kb:.1} KB).",
                map.len()
            ));
            let mut shape = Vec::new();
            for (k, v) in map.iter().take(16) {
                let dk = safe_display_key(k);
                let desc = describe_value_brief(v, 0);
                let val_bytes = json_encoded_len(v);
                if val_bytes >= 1024 {
                    shape.push(format!("{dk}: {desc} ({:.1} KB)", val_bytes as f64 / 1024.0));
                } else {
                    shape.push(format!("{dk}: {desc}"));
                }
            }
            let ellipsis = if map.len() > 16 { ", …" } else { "" };
            let shape_body = format!("{{ {}{ellipsis} }}", shape.join(", "));
            lines.push(format!("Shape: {}", truncate_chars(&shape_body, 2000)));
            lines.push(format!(
                "Next: teams repl{sess_flag} 'return Object.keys({var_name})'  (or pass --full / --out result.json)"
            ));
        }
        Value::String(s) => {
            lines.push(format!(
                "Spilled to {var_name} (string, {} chars, {kb:.1} KB).",
                s.chars().count()
            ));
            lines.push(format!("Preview: {}", truncate_chars(s, 300)));
            lines.push(format!(
                "Next: teams repl{sess_flag} 'return {var_name}.slice(0, 1000)'  (or pass --full / --out result.txt)"
            ));
        }
        _ => {
            lines.push(format!("Spilled to {var_name} ({kb:.1} KB)."));
        }
    }
    lines.join("\n")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub fn eval(code: &str, cfg: &ReplConfig) -> Result<ReplOutcome, String> {
    let started = Instant::now();
    let deadline = started + cfg.timeout;
    let session_name = sanitize_session_name(&cfg.session);

    let session = if cfg.fresh {
        SessionData::default()
    } else {
        let mut loaded = load_session(&session_name);
        if cfg.reset {
            loaded.vars.clear();
            loaded.fns.clear();
            loaded.outs.clear();
            loaded.next_out_id = 1;
        }
        loaded
    };
    let initial_session = if cfg.fresh {
        None
    } else {
        Some((session.state.clone(), session.vars.clone(), session.fns.clone()))
    };

    let rt = Runtime::new().map_err(|e| format!("Failed initializing JS runtime: {e}"))?;
    rt.set_memory_limit(MEMORY_LIMIT_BYTES);
    rt.set_max_stack_size(MAX_STACK_BYTES);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));

    let ctx = Context::full(&rt).map_err(|e| format!("Failed creating JS context: {e}"))?;
    let host = Rc::new(RefCell::new(HostState::new(deadline, cfg.allow_writes, cfg.dry_run)));

    let scan = scan_top_level(code);

    let eval_result: Result<Option<Value>, String> = ctx.with(|ctx| {
        let globals = ctx.globals();

        let host_call = Rc::clone(&host);
        let call_fn = Function::new(ctx.clone(), move |op: String, args_json: String| -> String {
            let args: Value = serde_json::from_str(&args_json).unwrap_or(Value::Object(Map::new()));
            let mut h = host_call.borrow_mut();
            match dispatch_host_call(&mut h, &op, args) {
                Ok(val) => json!({"ok": true, "value": val}).to_string(),
                Err(err) => json!({"ok": false, "error": err}).to_string(),
            }
        })
        .map_err(|e| e.to_string())?;
        globals.set("__teams_call", call_fn).map_err(|e| e.to_string())?;

        let host_log = Rc::clone(&host);
        let log_fn = Function::new(ctx.clone(), move |level: String, msg: String| {
            let mut h = host_log.borrow_mut();
            if h.logs.len() < MAX_LOGS {
                let capped = if msg.len() > MAX_LOG_LINE_BYTES {
                    truncate_chars(&msg, MAX_LOG_LINE_BYTES)
                } else {
                    msg
                };
                if level == "log" || level == "info" {
                    h.logs.push(capped);
                } else {
                    h.logs.push(format!("[{level}] {capped}"));
                }
            }
        })
        .map_err(|e| e.to_string())?;
        globals.set("__teams_log", log_fn).map_err(|e| e.to_string())?;

        let host_var = Rc::clone(&host);
        let save_var_fn = Function::new(ctx.clone(), move |name: String, val_json: String| {
            if name != "state" && is_reserved_binding_name(&name) {
                return;
            }
            if val_json.len() <= MAX_SESSION_BYTES
                && let Ok(v) = serde_json::from_str::<Value>(&val_json)
            {
                host_var.borrow_mut().saved_vars.insert(name, v);
            }
        })
        .map_err(|e| e.to_string())?;
        globals.set("__teams_save_var", save_var_fn).map_err(|e| e.to_string())?;

        let host_fn = Rc::clone(&host);
        let save_fn = Function::new(ctx.clone(), move |name: String, src: String| {
            if !is_reserved_binding_name(&name) && is_safe_fn_source(&src) {
                host_fn.borrow_mut().saved_fns.insert(name, src);
            }
        })
        .map_err(|e| e.to_string())?;
        globals.set("__teams_save_fn", save_fn).map_err(|e| e.to_string())?;

        ctx.eval::<(), _>(REPL_PRELUDE_JS)
            .catch(&ctx)
            .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;

        ctx.eval::<(), _>(
            "Object.defineProperty(globalThis, '__teams_builtins', { value: new Set(Object.getOwnPropertyNames(globalThis)), writable: false, configurable: false, enumerable: false });",
        )
        .catch(&ctx)
        .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;

        let restore_json: Function<'_> = ctx
            .eval("(k, s) => { globalThis[k] = __teams_hydrate(JSON.parse(s)); }")
            .catch(&ctx)
            .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;

        let state_json = serde_json::to_string(&session.state).unwrap_or_else(|_| "{}".into());
        restore_json
            .call::<_, ()>(("state", state_json.as_str()))
            .catch(&ctx)
            .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;

        for (k, v) in &session.outs {
            if let Ok(s) = serde_json::to_string(v) {
                let _ = restore_json.call::<_, ()>((k.as_str(), s.as_str()));
            }
        }
        for (k, v) in &session.vars {
            if !is_reserved_binding_name(k)
                && let Ok(s) = serde_json::to_string(v)
            {
                let _ = restore_json.call::<_, ()>((k.as_str(), s.as_str()));
            }
        }
        drop(restore_json);

        if !session.fns.is_empty() {
            let restore_fn: Function<'_> = ctx
                .eval("(k, src) => { try { const f = (new Function('return (\\n' + src + '\\n)'))(); if (typeof f === 'function') globalThis[k] = f; } catch (_) {} }")
                .catch(&ctx)
                .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;
            for (k, src) in &session.fns {
                if !is_reserved_binding_name(k) && is_safe_fn_source(src) {
                    let _ = restore_fn.call::<_, ()>((k.as_str(), src.as_str()));
                }
            }
        }

        let mut declared_skip: Vec<String> = Vec::new();
        let mut persist_lines = String::new();
        for name in &scan.declared_vars {
            if !is_reserved_binding_name(name) {
                declared_skip.push(name.clone());
                persist_lines.push_str(&format!(
                    "try {{ if (typeof {name} !== 'undefined') {{ globalThis[{q}] = {name}; __teams_persist_value({q}, {name}); }} else if ({q} in globalThis) {{ __teams_persist_value({q}, globalThis[{q}]); }} }} catch (_) {{ try {{ if ({q} in globalThis) __teams_persist_value({q}, globalThis[{q}]); }} catch (_) {{}} }}\n",
                    q = serde_json::to_string(name).unwrap()
                ));
            }
        }
        for name in &scan.declared_fns {
            if !is_reserved_binding_name(name) {
                declared_skip.push(name.clone());
                persist_lines.push_str(&format!(
                    "try {{ if (typeof {name} === 'function') {{ globalThis[{q}] = {name}; __teams_persist_value({q}, {name}); }} }} catch (_) {{}}\n",
                    q = serde_json::to_string(name).unwrap()
                ));
            }
        }

        let js_val = if scan.has_top_level_return {
            let rewritten = apply_rewrites(code, &scan.rewrites);
            let wrapped = format!(
                "(function () {{\n  try {{\n{rewritten}\n  }} finally {{\n{persist_lines}  }}\n}})()"
            );
            ctx.eval::<rquickjs::Value<'_>, _>(wrapped)
                .catch(&ctx)
                .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?
        } else {
            let val = ctx
                .eval::<rquickjs::Value<'_>, _>(code)
                .catch(&ctx)
                .map_err(|e| format_caught_error(&ctx, e, deadline, cfg.timeout))?;
            if !persist_lines.is_empty() {
                let _ = ctx.eval::<(), _>(persist_lines);
            }
            val
        };

        if !cfg.fresh {
            let skip_json = serde_json::to_string(&declared_skip).unwrap_or_else(|_| "[]".into());
            let snapshot_globals = format!(
                r#"
                (function () {{
                    const __skip = new Set({skip_json});
                    for (const k of Object.getOwnPropertyNames(globalThis)) {{
                        if (__skip.has(k)) continue;
                        if (k === "state" || (!__teams_builtins.has(k) && !k.startsWith("__teams_") && !/^\$out\d+$/.test(k))) {{
                            try {{ __teams_persist_value(k, globalThis[k]); }} catch (_) {{}}
                        }}
                    }}
                }})();
                "#
            );
            let _ = ctx.eval::<(), _>(snapshot_globals);
        }

        if js_val.is_undefined() {
            Ok(None)
        } else {
            match ctx.json_stringify(js_val.clone()).catch(&ctx) {
                Ok(Some(s)) => {
                    let text = s.to_string().map_err(|e| e.to_string())?;
                    let mut parsed: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                    strip_internal_fields(&mut parsed);
                    Ok(Some(parsed))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(format_caught_error(&ctx, e, deadline, cfg.timeout)),
            }
        }
    });

    let result = eval_result?;
    let mut h = host.borrow_mut();

    let mut spilled = None;
    if let Some((initial_state, initial_vars, initial_fns)) = initial_session {
        let new_state = h.saved_vars.remove("state").filter(|st| st.is_object());
        let saved_vars = std::mem::take(&mut h.saved_vars);
        let saved_fns = std::mem::take(&mut h.saved_fns);

        let state_changed = new_state.as_ref().is_some_and(|st| st != &initial_state);
        let changed_vars: Vec<(String, Value)> = saved_vars
            .iter()
            .filter(|(k, v)| initial_vars.get(*k) != Some(*v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let changed_fns: Vec<(String, String)> = saved_fns
            .iter()
            .filter(|(k, src)| initial_fns.get(*k) != Some(*src))
            .map(|(k, src)| (k.clone(), src.clone()))
            .collect();
        let removed_keys: Vec<String> = initial_vars
            .keys()
            .chain(initial_fns.keys())
            .filter(|k| !saved_vars.contains_key(*k) && !saved_fns.contains_key(*k))
            .cloned()
            .collect();
        let spill_bytes = if !cfg.full
            && let Some(ref val) = result
        {
            let encoded = serde_json::to_string_pretty(val).unwrap_or_default();
            (encoded.len() > cfg.max_inline_bytes).then_some(encoded.len())
        } else {
            None
        };

        let dirty = cfg.reset
            || state_changed
            || !changed_vars.is_empty()
            || !changed_fns.is_empty()
            || !removed_keys.is_empty()
            || spill_bytes.is_some();

        if dirty {
            let _guard = acquire_session_lock(&session_name, true);
            let mut target = load_session_unlocked(&session_name);
            if cfg.reset {
                target.vars.clear();
                target.fns.clear();
                target.outs.clear();
                target.next_out_id = 1;
            }
            if state_changed && let Some(Value::Object(new_map)) = new_state {
                if !target.state.is_object() {
                    target.state = default_state_obj();
                }
                if let Value::Object(ref mut tgt_map) = target.state {
                    let init_map = initial_state.as_object();
                    for (k, v) in &new_map {
                        if init_map.and_then(|m| m.get(k)) != Some(v) {
                            tgt_map.insert(k.clone(), v.clone());
                        }
                    }
                    if let Some(im) = init_map {
                        for k in im.keys() {
                            if !new_map.contains_key(k) {
                                tgt_map.remove(k);
                            }
                        }
                    }
                }
            }
            for k in removed_keys {
                target.vars.remove(&k);
                target.fns.remove(&k);
            }
            for (k, v) in changed_vars {
                target.fns.remove(&k);
                target.vars.insert(k, v);
            }
            for (k, src) in changed_fns {
                target.vars.remove(&k);
                target.fns.insert(k, src);
            }
            if let (Some(bytes), Some(val)) = (spill_bytes, result.as_ref()) {
                let var_name = format!("$out{}", target.next_out_id);
                target.next_out_id += 1;
                let summary = summarize_spilled_value(val, &var_name, bytes, &session_name);
                target.outs.push((var_name.clone(), val.clone()));
                spilled = Some(SpillInfo {
                    var: var_name,
                    bytes,
                    summary,
                });
            }
            save_session_unlocked(&session_name, &mut target)?;
        }
    }

    Ok(ReplOutcome {
        result,
        logs: std::mem::take(&mut h.logs),
        spilled,
        session: session_name,
        calls: std::mem::take(&mut h.calls),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn write_output_file(path: &Path, val: &Value) -> Result<(usize, &'static str), String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("csv") {
        let csv_text = value_to_csv(val).ok_or_else(|| {
            "Cannot write CSV: return an array of objects (or an object with a single array of objects), or use a .json path.".to_string()
        })?;
        let len = csv_text.len();
        paths::atomic_write_text(path, &csv_text).map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
        return Ok((len, "csv"));
    }
    let (text, format_label) = match val {
        Value::String(s) if ext.eq_ignore_ascii_case("txt") => (s.clone(), "text"),
        Value::String(s) if ext.eq_ignore_ascii_case("md") => (s.clone(), "markdown"),
        _ => (
            serde_json::to_string_pretty(val).map_err(|e| e.to_string())? + "\n",
            "json",
        ),
    };
    let len = text.len();
    paths::atomic_write_text(path, &text).map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
    Ok((len, format_label))
}

fn value_to_csv(val: &Value) -> Option<String> {
    let rows: &[Value] = match val {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Some(String::new());
            }
            arr
        }
        Value::Object(map) => {
            let mut found = None;
            for v in map.values() {
                if let Value::Array(arr) = v
                    && arr.first().is_some_and(|x| x.is_object())
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(arr.as_slice());
                }
            }
            found?
        }
        _ => return None,
    };
    let mut headers: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for r in rows {
        let obj = r.as_object()?;
        for k in obj.keys() {
            if seen.insert(k.clone()) {
                headers.push(k.clone());
            }
        }
    }
    if headers.is_empty() {
        return None;
    }
    let mut out = String::new();
    out.push_str(&headers.iter().map(|h| csv_escape(h)).collect::<Vec<_>>().join(","));
    out.push('\n');
    for r in rows {
        let obj = r.as_object()?;
        let line: Vec<String> = headers
            .iter()
            .map(|h| match obj.get(h) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => csv_escape(s),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Number(n)) => n.to_string(),
                Some(other) => csv_escape(&serde_json::to_string(other).unwrap_or_default()),
            })
            .collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    Some(out)
}

fn csv_escape(s: &str) -> String {
    let neutralized = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if neutralized.contains(',')
        || neutralized.contains('"')
        || neutralized.contains('\n')
        || neutralized.contains('\r')
    {
        format!("\"{}\"", neutralized.replace('"', "\"\""))
    } else {
        neutralized
    }
}

pub fn format_text_output(outcome: &ReplOutcome, raw: bool) -> Result<String, String> {
    let mut body = String::new();
    for line in &outcome.logs {
        body.push_str(line);
        body.push('\n');
    }
    if let Some(ref spill) = outcome.spilled {
        body.push_str(&spill.summary);
        body.push('\n');
    } else if let Some(ref val) = outcome.result {
        match val {
            Value::String(s) => {
                body.push_str(s);
                if !s.ends_with('\n') {
                    body.push('\n');
                }
            }
            other => {
                let pretty = serde_json::to_string_pretty(other).unwrap_or_default();
                body.push_str(&pretty);
                body.push('\n');
            }
        }
    }
    if raw || body.is_empty() {
        return Ok(body);
    }
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| format!("Failed generating output boundary nonce: {e}"))?;
    let nonce = hex::encode(rnd);
    let safe_body = TEAMS_DATA_TAG_RE.replace_all(&body, "&lt;$1");
    Ok(format!("<teams-data nonce=\"{nonce}\">\n{safe_body}</teams-data>\n"))
}
