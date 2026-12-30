use crate::formatters::{ARCHIVE_HINT, Quoted};
use crate::live::{compose, cookies, local_onedrive, transport};
use crate::paths;
use crate::storage::db;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use url::Url;

mod graph;
#[cfg(test)]
mod tests;

const MAX_REDIRECTS: usize = 10;
const CHUNK_SIZE: usize = 65_536;
pub const DEFAULT_MAX_BYTES: u64 = 0;
pub const MAX_FILENAME_BYTES: usize = 200;

static SHAREPOINT_SHARING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/:\w:/").unwrap());
static RFC5987_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)filename\*\s*=\s*(?:UTF-8)?'[^']*'([^;\r\n]+)").unwrap());
static CD_FILENAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)filename\s*=\s*(?:"([^"]+)"|([^;\r\n]+))"#).unwrap());

#[derive(Debug, Clone)]
pub struct FetchError(pub String);

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for FetchError {}

#[derive(Debug, Clone)]
pub struct ResolvedAttachment {
    pub url: String,
    pub name: Option<String>,
    pub kind: String,
    pub message_id: Option<String>,
}

pub fn downloads_dir() -> PathBuf {
    let d = paths::home().join("downloads");
    let _ = paths::private_dir(d.clone());
    d
}

fn is_sharepoint(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    host == "sharepoint.com" || host.ends_with(".sharepoint.com")
}

pub fn rewrite_download_url(url_str: &str) -> String {
    let Ok(mut u) = Url::parse(url_str) else {
        return url_str.to_string();
    };
    if !is_sharepoint(&u) {
        return url_str.to_string();
    }
    if !SHAREPOINT_SHARING_RE.is_match(u.path()) {
        return url_str.to_string();
    }
    if u.query_pairs().any(|(k, _)| k.eq_ignore_ascii_case("download")) {
        return url_str.to_string();
    }
    let new_q = match u.query() {
        Some(q) if !q.is_empty() => format!("{q}&download=1"),
        _ => "download=1".to_string(),
    };
    u.set_query(Some(&new_q));
    u.to_string()
}

fn direct_url_attachment(url_str: &str) -> ResolvedAttachment {
    let host = Url::parse(url_str)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    let kind = if host == "asm.skype.com" || host.ends_with(".asm.skype.com") {
        "image"
    } else {
        "file"
    };
    ResolvedAttachment {
        url: url_str.to_string(),
        name: None,
        kind: kind.to_string(),
        message_id: None,
    }
}

fn no_message_attachments(label: &str) -> FetchError {
    FetchError(format!(
        "No matching attachments in the archive for message {}. {ARCHIVE_HINT}",
        Quoted(label)
    ))
}

fn select_from_rows(
    rows: Vec<ResolvedAttachment>,
    label: &str,
    index: Option<usize>,
) -> Result<ResolvedAttachment, FetchError> {
    if rows.is_empty() {
        return Err(no_message_attachments(label));
    }
    if let Some(idx) = index {
        if idx < 1 || idx > rows.len() {
            return Err(FetchError(format!(
                "Attachment index {idx} out of range (message {} has {} attachment(s)).",
                Quoted(label),
                rows.len()
            )));
        }
        return Ok(rows[idx - 1].clone());
    }
    if rows.len() == 1 {
        return Ok(rows[0].clone());
    }
    let mut lines = vec![format!(
        "Message {} has {} attachments; specify --index (1..{}):",
        Quoted(label),
        rows.len(),
        rows.len()
    )];
    for (i, r) in rows.iter().enumerate() {
        let name = r.name.as_deref().filter(|s| !s.is_empty()).unwrap_or("(unnamed)");
        lines.push(format!("  {}. [{}] {name} — {}", i + 1, r.kind, r.url));
    }
    Err(FetchError(lines.join("\n")))
}

fn query_att_rows(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<ResolvedAttachment>, FetchError> {
    let mut stmt = conn.prepare(sql).map_err(|e| FetchError(e.to_string()))?;
    let rows = stmt
        .query_map(params, |r| {
            Ok(ResolvedAttachment {
                message_id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                url: r.get(3)?,
            })
        })
        .map_err(|e| FetchError(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| FetchError(e.to_string()))?;
    Ok(rows)
}

fn filter_by_target(rows: Vec<ResolvedAttachment>, target: &str) -> Vec<ResolvedAttachment> {
    let needle = target.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|r| {
            r.name.as_deref().unwrap_or("").to_ascii_lowercase().contains(&needle)
                || r.url.to_ascii_lowercase().contains(&needle)
        })
        .collect()
}

pub fn resolve_attachments_opts(
    conn: &Connection,
    target: Option<&str>,
    chat: Option<&str>,
    message_id: Option<&str>,
    index: Option<usize>,
    all: bool,
) -> Result<Vec<ResolvedAttachment>, FetchError> {
    if let Some(0) = index {
        return Err(FetchError("Attachment index must be >= 1.".to_string()));
    }
    if all && index.is_some() {
        return Err(FetchError("Cannot combine --all with --index.".to_string()));
    }
    let target_s = target.unwrap_or("").trim();
    let msg_id_s = message_id.unwrap_or("").trim();
    let chat_id_opt = match chat.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => Some(
            crate::query::api::resolve_chat(conn, c)
                .map_err(|e| FetchError(e.message))?
                .0
                .id,
        ),
        None => None,
    };
    if target_s.is_empty() && msg_id_s.is_empty() {
        return Err(FetchError(
            "Provide a target URL, filename/substring, or message_id.".to_string(),
        ));
    }

    let lower = target_s.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        let rows = query_att_rows(
            conn,
            "SELECT a.message_id, a.kind, a.name, a.url \
             FROM attachments a LEFT JOIN messages m ON m.conversation_id = a.conversation_id AND m.message_id = a.message_id \
             WHERE a.url = ? ORDER BY COALESCE(m.arrived_at, 0) DESC, a.id DESC LIMIT 1",
            &[&target_s],
        )?;
        return Ok(vec![
            rows.into_iter()
                .next()
                .unwrap_or_else(|| direct_url_attachment(target_s)),
        ]);
    }

    if !msg_id_s.is_empty() {
        let mut rows = if let Some((cid, mid)) = msg_id_s.rsplit_once('/') {
            query_att_rows(
                conn,
                "SELECT message_id, kind, name, url FROM attachments WHERE conversation_id = ? AND message_id = ? ORDER BY id",
                &[&cid, &mid],
            )?
        } else if let Some(ref cid) = chat_id_opt {
            query_att_rows(
                conn,
                "SELECT message_id, kind, name, url FROM attachments WHERE conversation_id = ? AND message_id = ? ORDER BY id",
                &[&cid.as_str(), &msg_id_s],
            )?
        } else {
            query_att_rows(
                conn,
                "SELECT message_id, kind, name, url FROM attachments WHERE message_id = ? ORDER BY id",
                &[&msg_id_s],
            )?
        };
        if !target_s.is_empty() {
            rows = filter_by_target(rows, target_s);
        }
        if all {
            if rows.is_empty() {
                return Err(no_message_attachments(msg_id_s));
            }
            return Ok(rows);
        }
        return Ok(vec![select_from_rows(rows, msg_id_s, index)?]);
    }

    if let Some((cid, mid)) = target_s.rsplit_once('/')
        && !cid.is_empty()
        && !mid.is_empty()
    {
        let rows = query_att_rows(
            conn,
            "SELECT message_id, kind, name, url FROM attachments WHERE conversation_id = ? AND message_id = ? ORDER BY id",
            &[&cid, &mid],
        )?;
        if !rows.is_empty() {
            if all {
                return Ok(rows);
            }
            return Ok(vec![select_from_rows(rows, target_s, index)?]);
        }
        let has_msg = conn
            .query_row(
                "SELECT 1 FROM messages WHERE conversation_id = ? AND message_id = ? LIMIT 1",
                params![cid, mid],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some();
        if has_msg {
            return Err(no_message_attachments(target_s));
        }
    }

    if target_s.chars().all(|c| c.is_ascii_digit()) {
        let rows = if let Some(ref cid) = chat_id_opt {
            query_att_rows(
                conn,
                "SELECT message_id, kind, name, url FROM attachments WHERE conversation_id = ? AND message_id = ? ORDER BY id",
                &[&cid.as_str(), &target_s],
            )?
        } else {
            query_att_rows(
                conn,
                "SELECT message_id, kind, name, url FROM attachments WHERE message_id = ? ORDER BY id",
                &[&target_s],
            )?
        };
        if !rows.is_empty() {
            if all {
                return Ok(rows);
            }
            return Ok(vec![select_from_rows(rows, target_s, index)?]);
        }
    }

    let pat = db::like_pattern(target_s);
    let rows = if let Some(ref cid) = chat_id_opt {
        query_att_rows(
            conn,
            "SELECT a.message_id, a.kind, a.name, a.url \
             FROM attachments a JOIN messages m ON m.conversation_id = a.conversation_id AND m.message_id = a.message_id \
             WHERE a.conversation_id = ? AND (a.name LIKE ? ESCAPE '\\' OR a.url LIKE ? ESCAPE '\\') \
             ORDER BY COALESCE(m.arrived_at, 0) DESC, a.id DESC",
            &[&cid.as_str(), &pat, &pat],
        )?
    } else {
        query_att_rows(
            conn,
            "SELECT a.message_id, a.kind, a.name, a.url \
             FROM attachments a JOIN messages m ON m.conversation_id = a.conversation_id AND m.message_id = a.message_id \
             WHERE a.name LIKE ? ESCAPE '\\' OR a.url LIKE ? ESCAPE '\\' \
             ORDER BY COALESCE(m.arrived_at, 0) DESC, a.id DESC",
            &[&pat, &pat],
        )?
    };
    if rows.is_empty() {
        return Err(FetchError(format!(
            "No archived attachment matches {}. {ARCHIVE_HINT}",
            Quoted(target_s)
        )));
    }

    let mut distinct = Vec::new();
    let mut seen_urls = HashSet::new();
    for r in rows {
        if seen_urls.insert(r.url.clone()) {
            distinct.push(r);
        }
    }
    if all {
        return Ok(distinct);
    }
    if let Some(idx) = index {
        if idx > distinct.len() {
            return Err(FetchError(format!(
                "Attachment index {idx} out of range ({} distinct match(es) for {}).",
                distinct.len(),
                Quoted(target_s)
            )));
        }
        return Ok(vec![distinct[idx - 1].clone()]);
    }
    if distinct.len() == 1 {
        return Ok(vec![distinct[0].clone()]);
    }
    let q_lower = target_s.to_ascii_lowercase();
    if q_lower != "image"
        && let Some(exact) = distinct
            .iter()
            .find(|r| r.name.as_deref().unwrap_or("").trim().to_ascii_lowercase() == q_lower)
    {
        return Ok(vec![exact.clone()]);
    }
    let mut lines = vec![format!(
        "Ambiguous target {} matches {} attachments; specify a more specific name, --message, --all, URL, or --index:",
        Quoted(target_s),
        distinct.len()
    )];
    for (i, r) in distinct.iter().take(10).enumerate() {
        let name = r.name.as_deref().filter(|s| !s.is_empty()).unwrap_or("(unnamed)");
        let mid = r.message_id.as_deref().unwrap_or("?");
        lines.push(format!("  {}. [{}] {name} (message {mid}) — {}", i + 1, r.kind, r.url));
    }
    Err(FetchError(lines.join("\n")))
}

pub fn resolve_attachment(
    conn: &Connection,
    target: Option<&str>,
    message_id: Option<&str>,
    index: Option<usize>,
) -> Result<ResolvedAttachment, FetchError> {
    let mut items = resolve_attachments_opts(conn, target, None, message_id, index, false)?;
    Ok(items.remove(0))
}

fn extension_for_content_type(ct: &str) -> &'static str {
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        "image/heic" => ".heic",
        "application/pdf" => ".pdf",
        "text/plain" => ".txt",
        "text/csv" => ".csv",
        "text/html" => ".html",
        "application/json" => ".json",
        "application/zip" => ".zip",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => ".docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => ".xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => ".pptx",
        _ => "",
    }
}

fn parse_cd_filename(header: Option<&str>) -> Option<String> {
    let h = header?;
    if let Some(cap) = RFC5987_RE.captures(h) {
        let v = cookies::urlencoding_decode(cap[1].trim().trim_matches('"'));
        if !v.is_empty() {
            return Some(v);
        }
    }
    if let Some(cap) = CD_FILENAME_RE.captures(h) {
        let v = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str().trim().to_string())?;
        if !v.is_empty() {
            return Some(v);
        }
    }
    None
}

fn url_basename_candidate(url_str: &str) -> Option<String> {
    let u = Url::parse(url_str).ok()?;
    if SHAREPOINT_SHARING_RE.is_match(u.path()) {
        return None;
    }
    let seg = cookies::urlencoding_decode(u.path().trim_end_matches('/').rsplit('/').next()?);
    if seg.is_empty() || matches!(seg.as_str(), "imgo" | "imgpsh_fullsize_anim" | "download.aspx") || !seg.contains('.')
    {
        return None;
    }
    Some(seg)
}

pub fn sanitize_filename(name: &str) -> String {
    let base = name.replace('\\', "/");
    let base = base.rsplit('/').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| (c as u32) >= 0x20 && (c as u32) != 0x7f)
        .map(|c| if c == ':' { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == ' ' || c == '.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "download".to_string();
    }
    if trimmed.len() > MAX_FILENAME_BYTES {
        if let Some((stem, ext)) = trimmed.rsplit_once('.')
            && ext.len() <= 16
        {
            let keep = MAX_FILENAME_BYTES.saturating_sub(ext.len() + 1);
            return format!("{}.{ext}", truncate_utf8(stem, keep));
        }
        return truncate_utf8(trimmed, MAX_FILENAME_BYTES).to_string();
    }
    trimmed.to_string()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn choose_filename(att: &ResolvedAttachment, cd: Option<&str>, final_url: &str, ct: &str) -> String {
    let ext = extension_for_content_type(ct);
    let mut raw = att.name.as_deref().unwrap_or("").trim().to_string();
    let rl = raw.to_ascii_lowercase();
    if (att.kind == "image" && rl == "image")
        || raw == att.url
        || rl.starts_with("http://")
        || rl.starts_with("https://")
    {
        raw.clear();
    }
    if raw.is_empty() {
        raw = parse_cd_filename(cd).unwrap_or_default();
    }
    if raw.is_empty() {
        raw = url_basename_candidate(final_url)
            .or_else(|| url_basename_candidate(&att.url))
            .unwrap_or_default();
    }
    if !raw.is_empty() {
        let mut clean = sanitize_filename(&raw);
        if !clean.contains('.') && !ext.is_empty() && (att.kind == "image" || ct.starts_with("image/")) {
            clean.push_str(ext);
        }
        return clean;
    }
    let tag = att.message_id.clone().unwrap_or_else(|| {
        let d = Sha256::digest(att.url.as_bytes());
        hex::encode(&d[..5])
    });
    let pfx = if att.kind == "image" || ct.starts_with("image/") {
        "image"
    } else {
        "attachment"
    };
    sanitize_filename(&format!("{pfx}-{tag}{ext}"))
}

fn looks_like_login_html(sample: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(sample).to_ascii_lowercase();
    [
        "login.microsoftonline.com",
        "sign in to your account",
        "sign in to your microsoft account",
        "aadsts",
        "login.live.com",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

fn suffixed_filename(stem: &str, suffix: &str, ext: &str) -> String {
    let max_stem = MAX_FILENAME_BYTES.saturating_sub(suffix.len() + ext.len()).max(1);
    let mut prefix = truncate_utf8(stem, max_stem);
    if prefix.is_empty() {
        prefix = stem.chars().next().map_or("", |c| &stem[..c.len_utf8()]);
    }
    sanitize_filename(&format!("{prefix}{suffix}{ext}"))
}

pub fn disambiguate_dest(dest: PathBuf, msg_id: Option<&str>) -> PathBuf {
    if !dest.exists() && !dest.is_symlink() {
        return dest;
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let fname = dest.file_name().and_then(|n| n.to_str()).unwrap_or("download");
    let (stem, ext) = match fname.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (fname.to_string(), String::new()),
    };
    let mut base_stem = stem.clone();
    if let Some(mid) = msg_id {
        let sm = sanitize_filename(mid);
        if !sm.is_empty() && !stem.ends_with(&format!("-{sm}")) {
            let cand = parent.join(suffixed_filename(&stem, &format!("-{sm}"), &ext));
            if !cand.exists() && !cand.is_symlink() {
                return cand;
            }
            base_stem = format!("{stem}-{sm}");
        }
    }
    for n in 2..100_000 {
        let cand = parent.join(suffixed_filename(&base_stem, &format!("-{n}"), &ext));
        if !cand.exists() && !cand.is_symlink() {
            return cand;
        }
    }
    dest
}

fn check_download_size(received: u64, max_bytes: u64) -> Result<(), FetchError> {
    if max_bytes > 0 && received > max_bytes {
        return Err(FetchError(format!(
            "Download exceeded limit of {max_bytes} bytes after receiving {received} bytes. \
             Verify the file size, then retry with a larger --max-bytes value."
        )));
    }
    Ok(())
}

const FETCH_DISK_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
const STREAM_DISK_CHECK_STEP: u64 = 8 * 1024 * 1024;

fn check_disk_headroom(dir: &Path, needed_bytes: u64) -> Result<(), FetchError> {
    let free = paths::disk_free_bytes(dir);
    if free > 0 && free < needed_bytes.saturating_add(FETCH_DISK_MARGIN_BYTES) {
        return Err(FetchError(format!(
            "Not enough free disk space ({:.1} MB free) for this download.",
            free as f64 / 1e6
        )));
    }
    Ok(())
}

fn resolve_dest(out: Option<&str>, filename: &str, msg_id: Option<&str>, create_dirs: bool) -> PathBuf {
    let Some(out_s) = out else {
        let dir = if create_dirs {
            downloads_dir()
        } else {
            paths::home_path().join("downloads")
        };
        return disambiguate_dest(dir.join(filename), msg_id);
    };
    let p = paths::expanduser(out_s);
    if p.is_dir() || out_s.ends_with('/') {
        if create_dirs {
            let _ = fs::create_dir_all(&p);
        }
        return disambiguate_dest(p.join(filename), msg_id);
    }
    if create_dirs && let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    p
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_attachment(
    conn: Option<&Connection>,
    target: Option<&str>,
    message_id: Option<&str>,
    index: Option<usize>,
    out: Option<&str>,
    force_download: bool,
    max_bytes: u64,
) -> Result<Value, FetchError> {
    let mut items = fetch_attachments_opts(
        conn,
        target,
        None,
        message_id,
        index,
        false,
        out,
        force_download,
        max_bytes,
        false,
    )?;
    Ok(items.remove(0))
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_attachments_opts(
    conn: Option<&Connection>,
    target: Option<&str>,
    chat: Option<&str>,
    message_id: Option<&str>,
    index: Option<usize>,
    all: bool,
    out: Option<&str>,
    force_download: bool,
    max_bytes: u64,
    dry_run: bool,
) -> Result<Vec<Value>, FetchError> {
    fetch_with_options(
        conn,
        target,
        chat,
        message_id,
        index,
        all,
        FetchOptions {
            out,
            force_download,
            max_bytes,
            dry_run,
            graph: false,
        },
    )
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FetchOptions<'a> {
    pub out: Option<&'a str>,
    pub force_download: bool,
    pub max_bytes: u64,
    pub dry_run: bool,
    pub graph: bool,
}

pub(crate) fn fetch_with_options(
    conn: Option<&Connection>,
    target: Option<&str>,
    chat: Option<&str>,
    message_id: Option<&str>,
    index: Option<usize>,
    all: bool,
    options: FetchOptions<'_>,
) -> Result<Vec<Value>, FetchError> {
    let out = options.out;
    let atts = match conn {
        None => {
            let ts = target.unwrap_or("").trim();
            let tl = ts.to_ascii_lowercase();
            if !tl.starts_with("https://") && !tl.starts_with("http://") {
                return Err(FetchError(
                    "A direct http(s) URL target is required when no archive connection is provided.".to_string(),
                ));
            }
            vec![direct_url_attachment(ts)]
        }
        Some(c) => resolve_attachments_opts(c, target, chat, message_id, index, all)?,
    };

    if atts.len() > 1
        && let Some(out_s) = out
    {
        let p = paths::expanduser(out_s);
        if p.is_file() {
            return Err(FetchError(format!(
                "Destination {} is a file, but {} attachments are being fetched; pass a directory path for --out.",
                Quoted(out_s),
                atts.len()
            )));
        }
    }

    let multi_out = if atts.len() > 1 {
        out.map(|s| {
            if s.ends_with('/') {
                s.to_string()
            } else {
                format!("{s}/")
            }
        })
    } else {
        out.map(String::from)
    };

    let options = FetchOptions {
        out: multi_out.as_deref(),
        ..options
    };
    atts.iter().map(|att| fetch_one_resolved(att, options)).collect()
}

fn fetch_one_resolved(att: &ResolvedAttachment, options: FetchOptions<'_>) -> Result<Value, FetchError> {
    let FetchOptions {
        out,
        force_download,
        max_bytes,
        dry_run,
        ..
    } = options;
    if att.kind == "file" && !force_download && !options.graph {
        let lookup = att.name.clone().or_else(|| url_basename_candidate(&att.url));
        if let Some(lname) = lookup
            && let Some(od_path) = local_onedrive::find_onedrive_file(&lname, None)
        {
            let fname = od_path.file_name().unwrap().to_string_lossy().into_owned();
            let ct = compose::guess_mime_from_filename(&fname);
            let sz = od_path.metadata().map(|m| m.len()).unwrap_or(0);
            if dry_run {
                return Ok(json!({
                    "dryRun": true,
                    "path": od_path.to_string_lossy(),
                    "sizeBytes": sz,
                    "contentType": ct,
                    "url": att.url,
                    "name": fname,
                    "kind": att.kind,
                    "source": "onedrive",
                }));
            }
            if out.is_none() {
                return Ok(json!({
                    "path": od_path.to_string_lossy(),
                    "sizeBytes": sz,
                    "contentType": ct,
                    "url": att.url,
                    "name": fname,
                    "kind": att.kind,
                    "source": "onedrive",
                }));
            }
            let clean = sanitize_filename(&fname);
            let src_len = sz;
            if max_bytes > 0 && src_len > max_bytes {
                return Err(FetchError(format!(
                    "Refusing copy of {src_len} bytes (exceeds limit of {max_bytes} bytes). \
                     If expected, retry with --max-bytes {src_len}."
                )));
            }
            let dest = resolve_dest(out, &clean, att.message_id.as_deref(), true);
            let parent = dest.parent().unwrap_or_else(|| Path::new("."));
            check_disk_headroom(parent, src_len)?;
            let copied_sz = paths::atomic_copy_file(&od_path, &dest, 0o600, ".teams-fetch-")
                .map_err(|e| FetchError(e.to_string()))?;
            return Ok(json!({
                "path": dest.to_string_lossy(),
                "sizeBytes": copied_sz,
                "contentType": ct,
                "url": att.url,
                "name": clean,
                "kind": att.kind,
                "source": "onedrive",
            }));
        }
    }

    download_attachment(att, options, transport::READ_TIMEOUT)
}

fn sign_in_required(att: &ResolvedAttachment, options: FetchOptions<'_>, reason: &str) -> FetchError {
    let next = if options.graph {
        "Run `teams auth login` and verify your Microsoft account has access to the file, then retry."
    } else if graph::supported(&att.url) {
        "Run `teams auth login` once to enable automatic Microsoft Graph downloads, or open the file in Teams and retry."
    } else {
        "Open the original file in Teams and complete any sign-in prompt, then retry."
    };
    FetchError(format!("{reason} {next}"))
}

enum TransferError {
    SignInRequired(FetchError),
    Other(FetchError),
}

impl TransferError {
    fn into_fetch_error(self) -> FetchError {
        match self {
            TransferError::SignInRequired(e) | TransferError::Other(e) => e,
        }
    }
}

impl From<FetchError> for TransferError {
    fn from(e: FetchError) -> Self {
        TransferError::Other(e)
    }
}

fn check_login_html(att: &ResolvedAttachment, options: FetchOptions<'_>, sample: &[u8]) -> Result<(), TransferError> {
    if looks_like_login_html(sample) {
        crate::trace::note("download.login_page");
        return Err(TransferError::SignInRequired(sign_in_required(
            att,
            options,
            "Received a Microsoft login page instead of the file.",
        )));
    }
    Ok(())
}

fn media_type(headers: &ureq::http::HeaderMap) -> &str {
    headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("application/octet-stream")
        .trim()
}

fn download_via_graph(
    att: &ResolvedAttachment,
    options: FetchOptions<'_>,
    read_timeout: Duration,
) -> Result<Value, FetchError> {
    let file = graph::resolve(att)?;
    if options.dry_run {
        let name = sanitize_filename(&file.name);
        let dest = resolve_dest(options.out, &name, att.message_id.as_deref(), false);
        return Ok(json!({
            "dryRun": true,
            "path": dest.to_string_lossy(),
            "sizeBytes": file.size,
            "contentType": compose::guess_mime_from_filename(&name),
            "url": att.url,
            "name": name,
            "kind": att.kind,
            "source": "download",
        }));
    }
    if options.max_bytes > 0 && file.size > options.max_bytes {
        return Err(FetchError(format!(
            "Refusing download of {} bytes (exceeds limit of {} bytes). If expected, retry with --max-bytes {}.",
            file.size, options.max_bytes, file.size
        )));
    }
    let resolved = ResolvedAttachment {
        name: Some(file.name),
        ..att.clone()
    };
    let graph_opts = FetchOptions { graph: true, ..options };
    transfer(&resolved, graph_opts, read_timeout, file.url, &[], Some(file.size))
        .map_err(TransferError::into_fetch_error)
}

fn download_attachment(
    att: &ResolvedAttachment,
    options: FetchOptions<'_>,
    read_timeout: Duration,
) -> Result<Value, FetchError> {
    if options.graph {
        return download_via_graph(att, options, read_timeout);
    }
    let cookies = if cookies::is_trusted_url(&att.url) {
        match cookies::load_cookies(None, None, None) {
            Ok(c) => c,
            Err(e) => {
                crate::trace::note("download.session_load_error");
                if graph::supported(&att.url) && crate::live::graph_auth::is_authenticated() {
                    crate::trace::note("download.graph_fallback");
                    return download_via_graph(att, options, read_timeout);
                }
                return Err(FetchError(e.to_string()));
            }
        }
    } else {
        Vec::new()
    };

    match transfer(
        att,
        options,
        read_timeout,
        rewrite_download_url(&att.url),
        &cookies,
        None,
    ) {
        Ok(v) => Ok(v),
        Err(TransferError::SignInRequired(_))
            if graph::supported(&att.url) && crate::live::graph_auth::is_authenticated() =>
        {
            crate::trace::note("download.graph_fallback");
            download_via_graph(att, options, read_timeout)
        }
        Err(err) => Err(err.into_fetch_error()),
    }
}

fn transfer(
    att: &ResolvedAttachment,
    options: FetchOptions<'_>,
    read_timeout: Duration,
    initial_url: String,
    cookies: &[cookies::Cookie],
    expected_size: Option<u64>,
) -> Result<Value, TransferError> {
    let FetchOptions {
        out,
        max_bytes,
        dry_run,
        ..
    } = options;
    let agent = transport::agent(read_timeout);
    let mut current_url = initial_url.clone();
    let mut use_head = dry_run;
    let mut hop = 0;
    let exp_html = att.name.as_deref().is_some_and(|name| {
        let name = name.to_ascii_lowercase();
        name.ends_with(".html") || name.ends_with(".htm")
    });
    let resp = loop {
        let parsed = Url::parse(&current_url).map_err(|_| FetchError("Invalid download URL.".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(TransferError::Other(FetchError(format!(
                "Unsupported URL scheme: {}",
                Quoted(parsed.scheme())
            ))));
        }
        if cookies::is_login_host(parsed.host_str()) {
            if use_head && hop > 0 {
                crate::trace::note("download.retry_get");
                use_head = false;
                current_url = initial_url.clone();
                hop = 0;
                continue;
            }
            crate::trace::note("download.login_redirect");
            return Err(TransferError::SignInRequired(sign_in_required(
                att,
                options,
                "The download points to Microsoft sign-in instead of a file.",
            )));
        }
        if options.graph && !graph::download_destination_allowed(&current_url) {
            return Err(TransferError::Other(FetchError(
                "Unexpected Graph download destination. Expected an HTTPS SharePoint file.".into(),
            )));
        }
        let req_url = parsed.as_str();
        let hdr = cookies::build_cookie_header(cookies, req_url, None);
        let call_once = |head: bool| {
            let mut req =
                if head { agent.head(req_url) } else { agent.get(req_url) }.header("User-Agent", cookies::USER_AGENT);
            if !hdr.is_empty() {
                req = req.header("Cookie", &hdr);
            }
            if !dry_run {
                req = req
                    .config()
                    .timeout_recv_body(None)
                    .timeout_per_read(Some(read_timeout))
                    .build();
            }
            req.call()
                .inspect(|resp| {
                    crate::trace::download_response(resp.status().as_u16(), hop, head, is_sharepoint(&parsed))
                })
                .inspect_err(|e| crate::trace::network_error_event("download.network_error", e))
                .map_err(|e| {
                    if options.graph {
                        FetchError("Graph file transfer failed. Check the connection and retry with --graph.".into())
                    } else {
                        let mut secrets: Vec<&str> = Vec::new();
                        if !hdr.is_empty() {
                            secrets.push(&hdr);
                            for part in hdr.split(';') {
                                if let Some((_, v)) = part.split_once('=') {
                                    let trimmed = v.trim();
                                    if trimmed.len() >= 6 {
                                        secrets.push(trimmed);
                                    }
                                }
                            }
                        }
                        let reason = transport::redact_secrets(&e.to_string(), &secrets);
                        FetchError(format!("Download failed: {reason}"))
                    }
                })
        };
        let resp = call_once(use_head)?;
        let status = resp.status().as_u16();
        if use_head
            && (matches!(status, 405 | 501)
                || (status == 200 && !exp_html && media_type(resp.headers()).eq_ignore_ascii_case("text/html")))
        {
            crate::trace::note("download.retry_get");
            use_head = false;
            continue;
        }
        if status == 401 {
            return Err(TransferError::SignInRequired(sign_in_required(
                att,
                options,
                "The file service rejected the request (HTTP 401).",
            )));
        }
        if status == 403 {
            return Err(TransferError::Other(FetchError(
                "File access denied (HTTP 403). Check that your account has permission to download this file.".into(),
            )));
        }
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| FetchError(format!("HTTP {status} redirect without Location header")))?;
            if hop >= MAX_REDIRECTS {
                return Err(TransferError::Other(FetchError(format!(
                    "Too many redirects (exceeded {MAX_REDIRECTS} hops)"
                ))));
            }
            let next = parsed
                .join(loc)
                .map_err(|e| FetchError(format!("Invalid redirect URL: {e}")))?;
            if parsed.scheme() == "https" && next.scheme() != "https" {
                return Err(TransferError::Other(FetchError(
                    "Refusing an insecure download redirect.".into(),
                )));
            }
            current_url = next.to_string();
            hop += 1;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(TransferError::Other(FetchError(format!(
                "Download failed with HTTP {status}."
            ))));
        }
        break resp;
    };

    let content_type = media_type(resp.headers()).to_ascii_lowercase();
    let content_disp = resp
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let content_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or(expected_size);
    let inspect_html = content_type == "text/html" && !exp_html;
    let mut reader = resp.into_body().into_reader();
    if dry_run && inspect_html {
        let mut sample = Vec::new();
        reader
            .by_ref()
            .take(CHUNK_SIZE as u64)
            .read_to_end(&mut sample)
            .map_err(|_| FetchError("Unable to check the HTML download response.".into()))?;
        check_login_html(att, options, &sample)?;
    }
    if dry_run {
        let filename = choose_filename(att, content_disp.as_deref(), &current_url, &content_type);
        let dest = resolve_dest(out, &filename, att.message_id.as_deref(), false);
        return Ok(json!({
            "dryRun": true,
            "path": dest.to_string_lossy(),
            "sizeBytes": content_len,
            "contentType": content_type,
            "url": att.url,
            "name": filename,
            "kind": att.kind,
            "source": "download",
        }));
    }
    if max_bytes > 0
        && let Some(cl) = content_len
        && cl > max_bytes
    {
        return Err(TransferError::Other(FetchError(format!(
            "Refusing download of {cl} bytes (exceeds limit of {max_bytes} bytes). \
             If expected, retry with --max-bytes {cl}."
        ))));
    }

    let read_error = |e: std::io::Error, received: u64| {
        let timeout = e.kind() == std::io::ErrorKind::TimedOut
            || matches!(
                e.get_ref().and_then(|err| err.downcast_ref::<ureq::Error>()),
                Some(ureq::Error::Timeout(_))
            );
        crate::trace::read_failure(timeout, received, content_len);
        let reason = if timeout {
            format!("timeout: no network data for {read_timeout:?}")
        } else {
            e.to_string()
        };
        let expected = content_len.map(|n| format!(" of {n}")).unwrap_or_default();
        FetchError(format!(
            "Download failed after receiving {received}{expected} bytes ({reason}). \
             Check the connection and retry `teams file fetch` from the start."
        ))
    };
    let mut first = Vec::with_capacity(CHUNK_SIZE);
    reader
        .by_ref()
        .take(CHUNK_SIZE as u64)
        .read_to_end(&mut first)
        .map_err(|e| read_error(e, first.len() as u64))?;
    check_download_size(first.len() as u64, max_bytes)?;

    if inspect_html {
        check_login_html(att, options, &first)?;
    }

    let filename = choose_filename(att, content_disp.as_deref(), &current_url, &content_type);
    let dest = resolve_dest(out, &filename, att.message_id.as_deref(), true);
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    check_disk_headroom(parent, content_len.unwrap_or(first.len() as u64))?;
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| FetchError(format!("Could not generate a temporary file name: {e}")))?;
    let tmp = parent.join(format!(
        ".teams-fetch-{}.{}.partial",
        std::process::id(),
        hex::encode(rnd)
    ));

    fn format_human_bytes(n: u64) -> String {
        const KIB: f64 = 1024.0;
        const MIB: f64 = KIB * 1024.0;
        const GIB: f64 = MIB * 1024.0;
        let v = n as f64;
        if v >= GIB {
            format!("{:.2} GB", v / GIB)
        } else if v >= MIB {
            format!("{:.1} MB", v / MIB)
        } else if v >= KIB {
            format!("{:.1} KB", v / KIB)
        } else {
            format!("{n} B")
        }
    }

    struct DownloadProgress {
        enabled: bool,
        label: String,
        expected: Option<u64>,
        started: Instant,
        last_drawn: Instant,
        drawn: bool,
    }

    impl DownloadProgress {
        fn new(filename: &str, expected: Option<u64>) -> Self {
            let now = Instant::now();
            let label: String = filename.chars().take(36).collect();
            Self {
                enabled: std::io::stderr().is_terminal(),
                label,
                expected,
                started: now,
                last_drawn: now - Duration::from_secs(1),
                drawn: false,
            }
        }

        fn update(&mut self, received: u64) {
            if !self.enabled || self.last_drawn.elapsed() < Duration::from_millis(250) {
                return;
            }
            self.last_drawn = Instant::now();
            self.drawn = true;
            let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
            let speed = format_human_bytes((received as f64 / elapsed) as u64);
            let line = match self.expected.filter(|&e| e > 0) {
                Some(total) => {
                    let pct = ((received as f64 / total as f64) * 100.0).min(100.0);
                    format!(
                        "\r\x1b[2K  Downloading {}  {} / {} ({pct:.1}%)  {speed}/s",
                        self.label,
                        format_human_bytes(received),
                        format_human_bytes(total)
                    )
                }
                None => format!(
                    "\r\x1b[2K  Downloading {}  {}  {speed}/s",
                    self.label,
                    format_human_bytes(received)
                ),
            };
            let mut err = std::io::stderr();
            let _ = err.write_all(line.as_bytes());
            let _ = err.flush();
        }

        fn clear(&mut self) {
            if self.drawn {
                let mut err = std::io::stderr();
                let _ = err.write_all(b"\r\x1b[2K");
                let _ = err.flush();
                self.drawn = false;
            }
        }
    }

    impl Drop for DownloadProgress {
        fn drop(&mut self) {
            self.clear();
        }
    }

    let size_bytes = (|| -> Result<u64, FetchError> {
        let mut fout = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| FetchError(e.to_string()))?;
        let mut progress = DownloadProgress::new(&filename, content_len);
        let mut total = first.len() as u64;
        fout.write_all(&first).map_err(|e| FetchError(e.to_string()))?;
        progress.update(total);
        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut next_disk_check = STREAM_DISK_CHECK_STEP;
        loop {
            let n = reader.read(&mut buf).map_err(|e| read_error(e, total))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            check_download_size(total, max_bytes)?;
            if content_len.is_none() && total >= next_disk_check {
                check_disk_headroom(parent, STREAM_DISK_CHECK_STEP)?;
                next_disk_check = total.saturating_add(STREAM_DISK_CHECK_STEP);
            }
            fout.write_all(&buf[..n]).map_err(|e| FetchError(e.to_string()))?;
            progress.update(total);
        }
        progress.clear();
        if let Some(size) = expected_size
            && total != size
        {
            return Err(FetchError(format!(
                "Graph reported {size} bytes but received {total}. Retry with --graph."
            )));
        }
        fout.sync_all().map_err(|e| FetchError(e.to_string()))?;
        drop(fout);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &dest).map_err(|e| FetchError(e.to_string()))?;
        paths::fsync_dir(parent);
        Ok(total)
    })();

    if size_bytes.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    let sz = size_bytes?;
    Ok(json!({
        "path": dest.to_string_lossy(),
        "sizeBytes": sz,
        "contentType": content_type,
        "url": att.url,
        "name": filename,
        "kind": att.kind,
        "source": "download",
    }))
}
