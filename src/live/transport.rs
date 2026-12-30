use crate::formatters::Quoted;
use crate::live::cookies;
use crate::live::error::LiveError;
use crate::paths;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub const DEFAULT_CHATSVC_BASE: &str = "https://teams.microsoft.com";
pub const DEFAULT_AMS_BASE: &str = "https://us-api.asm.skype.com";
pub const DEFAULT_PRESENCE_BASE: &str = "https://presence.teams.microsoft.com";

#[derive(Debug, Clone)]
pub struct ServiceEndpoints {
    pub chatsvc_base: String,
    pub ams_base: String,
    pub presence_base: String,
    pub sharepoint_base_override: Option<String>,
}

impl Default for ServiceEndpoints {
    fn default() -> Self {
        Self {
            chatsvc_base: DEFAULT_CHATSVC_BASE.to_string(),
            ams_base: DEFAULT_AMS_BASE.to_string(),
            presence_base: DEFAULT_PRESENCE_BASE.to_string(),
            sharepoint_base_override: None,
        }
    }
}

pub fn agent(read_timeout: Duration) -> ureq::Agent {
    agent_with_timeouts(CONNECT_TIMEOUT, read_timeout)
}

pub fn agent_with_timeouts(connect_timeout: Duration, read_timeout: Duration) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(connect_timeout))
        .timeout_send_request(Some(read_timeout))
        .timeout_send_body(Some(read_timeout))
        .timeout_recv_response(Some(read_timeout))
        .timeout_recv_body(Some(read_timeout))
        .tls_config(tls)
        .build()
        .into()
}

pub fn is_allowed_endpoint_url(url_str: &str) -> bool {
    Url::parse(url_str).is_ok_and(|u| match u.scheme() {
        "https" => {
            cookies::is_trusted_host(u.host_str())
                || u.host_str()
                    .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case("graph.microsoft.com"))
        }
        "http" => matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        _ => false,
    })
}

pub fn is_safe_regional_redirect(orig_url: &str, location: &str) -> Option<String> {
    let orig = Url::parse(orig_url).ok()?;
    let next = orig.join(location).ok()?;
    let next_str = next.as_str();
    if !orig.scheme().eq_ignore_ascii_case("https")
        || !next.scheme().eq_ignore_ascii_case("https")
        || next.port_or_known_default() != Some(443)
        || !is_allowed_endpoint_url(next_str)
    {
        return None;
    }
    let orig_host = orig.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let next_host = next.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if cookies::is_login_host(Some(&next_host)) {
        return None;
    }
    if !next_host.ends_with(&format!(".{orig_host}")) {
        return None;
    }
    Some(next_str.to_string())
}

const MAX_REGIONAL_REDIRECTS: usize = 2;
pub const REGIONAL_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const MAX_RESPONSE_BODY_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn is_transient_offline_or_timeout(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::HostNotFound => true,
        ureq::Error::Io(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::NetworkUnreachable
                | std::io::ErrorKind::NetworkDown
                | std::io::ErrorKind::HostUnreachable
        ),
        _ => false,
    }
}

pub(crate) fn parse_retry_after_secs(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RegionalCacheFile {
    entries: HashMap<String, RegionalCacheEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegionalCacheEntry {
    host: String,
    updated_at: u64,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn https_default_port_host(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case("https") || parsed.port_or_known_default() != Some(443) {
        return None;
    }
    Some(parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase())
}

fn normalized_regional_query(url: &Url) -> Vec<(String, String)> {
    url.query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("redirect"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn is_same_regional_path(orig_url: &str, target_url: &str) -> bool {
    let (Ok(orig), Ok(next)) = (Url::parse(orig_url), Url::parse(target_url)) else {
        return false;
    };
    orig.path().trim_end_matches('/') == next.path().trim_end_matches('/')
        && normalized_regional_query(&orig) == normalized_regional_query(&next)
}

type CacheFingerprint = (u64, u64, i64, i64, u64);
static REGIONAL_CACHE: Mutex<Option<HashMap<PathBuf, (CacheFingerprint, RegionalCacheFile)>>> = Mutex::new(None);
static REGIONAL_WRITE_LOCK: Mutex<()> = Mutex::new(());

fn file_fingerprint(meta: &fs::Metadata) -> CacheFingerprint {
    (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len())
}

fn regional_entry_valid(entry: &RegionalCacheEntry, now_secs: u64) -> bool {
    entry.updated_at <= now_secs.saturating_add(60)
        && now_secs.saturating_sub(entry.updated_at) < REGIONAL_CACHE_TTL_SECS
}

fn load_regional_cache(path: &Path) -> RegionalCacheFile {
    let Ok(lmeta) = fs::symlink_metadata(path) else {
        let mut guard = REGIONAL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(map) = guard.as_mut() {
            map.remove(path);
        }
        return RegionalCacheFile::default();
    };
    if !lmeta.is_file() || (lmeta.permissions().mode() & 0o077 != 0) {
        let mut guard = REGIONAL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(map) = guard.as_mut() {
            map.remove(path);
        }
        return RegionalCacheFile::default();
    }
    let fp = file_fingerprint(&lmeta);
    {
        let guard = REGIONAL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((cached_fp, cached)) = guard.as_ref().and_then(|m| m.get(path))
            && *cached_fp == fp
        {
            return cached.clone();
        }
    }
    let parsed = (|| -> Option<RegionalCacheFile> {
        let file = fs::File::open(path).ok()?;
        let fmeta = file.metadata().ok()?;
        if !fmeta.is_file()
            || (fmeta.permissions().mode() & 0o077 != 0)
            || fmeta.dev() != lmeta.dev()
            || fmeta.ino() != lmeta.ino()
        {
            return None;
        }
        let mut buf = Vec::new();
        file.take(64 * 1024).read_to_end(&mut buf).ok()?;
        serde_json::from_slice::<RegionalCacheFile>(&buf).ok()
    })()
    .unwrap_or_default();
    let mut guard = REGIONAL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(path.to_path_buf(), (fp, parsed.clone()));
    parsed
}

fn save_regional_cache(path: &Path, cache: &RegionalCacheFile) {
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    if paths::atomic_write_bytes(path, &bytes, 0o600).is_err() {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut guard = REGIONAL_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), (file_fingerprint(&meta), cache.clone()));
    }
}

pub fn rewrite_url_host(orig_url: &str, regional_host: &str) -> Option<String> {
    let mut candidate = Url::parse(orig_url).ok()?;
    candidate.set_host(Some(regional_host)).ok()?;
    is_safe_regional_redirect(orig_url, candidate.as_str())
}

pub fn cached_regional_url_at(path: &Path, orig_url: &str, now_secs: u64) -> Option<String> {
    let orig_host = https_default_port_host(orig_url)?;
    let cache = load_regional_cache(path);
    let entry = cache.entries.get(&orig_host)?;
    if !regional_entry_valid(entry, now_secs) {
        return None;
    }
    rewrite_url_host(orig_url, &entry.host)
}

pub fn store_regional_redirect_at(path: &Path, orig_url: &str, target_url: &str, now_secs: u64) {
    let Some(validated) = is_safe_regional_redirect(orig_url, target_url) else {
        return;
    };
    if !is_same_regional_path(orig_url, &validated) {
        return;
    }
    let (Some(orig_host), Some(target_host)) = (https_default_port_host(orig_url), https_default_port_host(&validated))
    else {
        return;
    };
    if orig_host == target_host {
        return;
    }
    let _write_guard = REGIONAL_WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cache = load_regional_cache(path);
    cache.entries.retain(|_, v| regional_entry_valid(v, now_secs));
    cache.entries.insert(
        orig_host,
        RegionalCacheEntry {
            host: target_host,
            updated_at: now_secs,
        },
    );
    save_regional_cache(path, &cache);
}

pub fn invalidate_regional_host_at(path: &Path, orig_url: &str) {
    let Some(orig_host) = https_default_port_host(orig_url) else {
        return;
    };
    let _write_guard = REGIONAL_WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cache = load_regional_cache(path);
    if cache.entries.remove(&orig_host).is_some() {
        save_regional_cache(path, &cache);
    }
}

pub fn validate_endpoint_url(url_str: &str) -> Result<(), LiveError> {
    if !is_allowed_endpoint_url(url_str) {
        return Err(LiveError::bad(format!(
            "Refusing to send credentials to untrusted endpoint {}.",
            Quoted(url_str)
        )));
    }
    Ok(())
}

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "tempauth",
    "sig",
    "access_token",
    "token",
    "auth",
    "code",
    "client_secret",
    "refresh_token",
    "skypetoken",
];

fn redact_sensitive_query_params(text: &str) -> String {
    let mut out = text.to_string();
    for key in SENSITIVE_QUERY_KEYS {
        let mut search_from = 0usize;
        while search_from < out.len() {
            let lower = out[search_from..].to_ascii_lowercase();
            let needle = format!("{key}=");
            let Some(rel) = lower.find(&needle) else {
                break;
            };
            let pos = search_from + rel;
            let boundary_ok = pos == 0 || matches!(out.as_bytes()[pos - 1], b'?' | b'&' | b';' | b' ' | b'"' | b'\'');
            let val_start = pos + needle.len();
            if !boundary_ok {
                search_from = val_start;
                continue;
            }
            let val_end = out[val_start..]
                .find(['&', ' ', '\t', '\r', '\n', '"', '\'', ')', '>', ']'])
                .map(|off| val_start + off)
                .unwrap_or(out.len());
            if val_end > val_start && &out[val_start..val_end] != "[redacted]" {
                out.replace_range(val_start..val_end, "[redacted]");
                search_from = val_start + "[redacted]".len();
            } else {
                search_from = val_end;
            }
        }
    }
    out
}

pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "[redacted]");
        }
    }
    redact_sensitive_query_params(&out)
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub location: Option<String>,
}

impl HttpResponse {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_str(&self.body).ok()
    }
}

#[derive(Clone, Default)]
pub struct Transport {
    pub endpoints: ServiceEndpoints,
    shared_agent: std::sync::Arc<std::sync::OnceLock<ureq::Agent>>,
}

impl Transport {
    pub fn new(endpoints: ServiceEndpoints) -> Self {
        Self {
            endpoints,
            shared_agent: std::sync::Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub fn shared_agent(&self) -> &ureq::Agent {
        self.shared_agent.get_or_init(|| agent(WRITE_TIMEOUT))
    }

    pub fn request_bytes(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        secrets: &[&str],
        timeout: Duration,
    ) -> Result<HttpResponse, LiveError> {
        validate_endpoint_url(url)?;
        let ag = self.shared_agent();
        let cache_path = paths::regional_endpoints_path_ro();
        let (mut current_url, mut used_cached_host) = match cached_regional_url_at(&cache_path, url, now_unix_secs()) {
            Some(cached) => (cached, true),
            None => (url.to_string(), false),
        };
        let custom_timeout = timeout != WRITE_TIMEOUT;
        let send_without_body = |mut req: ureq::RequestBuilder<ureq::typestate::WithoutBody>, has_ua: bool| {
            if custom_timeout {
                req = req
                    .config()
                    .timeout_send_request(Some(timeout))
                    .timeout_send_body(Some(timeout))
                    .timeout_recv_response(Some(timeout))
                    .timeout_recv_body(Some(timeout))
                    .build();
            }
            if !has_ua {
                req = req.header("User-Agent", cookies::USER_AGENT);
            }
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            req.call()
        };
        let send_with_body =
            |mut req: ureq::RequestBuilder<ureq::typestate::WithBody>, has_ua: bool, body_opt: Option<&[u8]>| {
                if custom_timeout {
                    req = req
                        .config()
                        .timeout_send_request(Some(timeout))
                        .timeout_send_body(Some(timeout))
                        .timeout_recv_response(Some(timeout))
                        .timeout_recv_body(Some(timeout))
                        .build();
                }
                if !has_ua {
                    req = req.header("User-Agent", cookies::USER_AGENT);
                }
                for (k, v) in headers {
                    req = req.header(*k, *v);
                }
                match body_opt {
                    Some(bytes) => req.send(bytes),
                    None => req.send_empty(),
                }
            };
        let has_ua = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("User-Agent"));
        for hop in 0..=MAX_REGIONAL_REDIRECTS {
            let resp = match (method, body) {
                ("GET", None) => send_without_body(ag.get(&current_url), has_ua),
                ("HEAD", None) => send_without_body(ag.head(&current_url), has_ua),
                ("DELETE", None) => send_without_body(ag.delete(&current_url), has_ua),
                ("DELETE", Some(bytes)) => {
                    send_with_body(ag.delete(&current_url).force_send_body(), has_ua, Some(bytes))
                }
                ("POST", body_opt) => send_with_body(ag.post(&current_url), has_ua, body_opt),
                ("PUT", body_opt) => send_with_body(ag.put(&current_url), has_ua, body_opt),
                ("PATCH", body_opt) => send_with_body(ag.patch(&current_url), has_ua, body_opt),
                _ => {
                    return Err(LiveError::bad(format!("Unsupported HTTP method '{method}'.")));
                }
            };
            let (status, location, raw_body) = match resp {
                Ok(r) => {
                    let st = r.status().as_u16();
                    crate::trace::response("live.response", st);
                    let loc = r
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .map(String::from);
                    if used_cached_host && (st == 421 || st >= 500) {
                        invalidate_regional_host_at(&cache_path, url);
                        if hop < MAX_REGIONAL_REDIRECTS && matches!(method, "GET" | "HEAD" | "PUT") {
                            current_url = url.to_string();
                            used_cached_host = false;
                            continue;
                        }
                    }
                    if matches!(st, 401 | 403) {
                        return Err(LiveError::auth(format!(
                            "Authentication failed (HTTP {st}). Open Microsoft Teams to refresh your session, then try again."
                        )));
                    }
                    if st == 429 {
                        let retry_after = parse_retry_after_secs(r.headers());
                        let hint = retry_after.map(|s| format!(" Retry in {s}s.")).unwrap_or_default();
                        let mut err = LiveError::new(
                            crate::live::error::LiveErrorKind::RateLimited,
                            "rate_limited",
                            format!("Microsoft service rate-limited the request (HTTP 429).{hint}"),
                        );
                        if let Some(secs) = retry_after {
                            err = err.with_retry_after(secs);
                        }
                        return Err(err);
                    }
                    if st >= 400 {
                        let mut err_body = String::new();
                        let _ = r.into_body().into_reader().take(512).read_to_string(&mut err_body);
                        let safe_body = redact_secrets(err_body.trim(), secrets);
                        let detail = if safe_body.is_empty() {
                            format!("Microsoft service request failed (HTTP {st}).")
                        } else {
                            format!("Microsoft service request failed (HTTP {st}): {safe_body}")
                        };
                        return Err(LiveError::upstream(detail));
                    }
                    let mut buf = String::new();
                    if !matches!(st, 301 | 302 | 303 | 307 | 308) {
                        r.into_body()
                            .into_reader()
                            .take(MAX_RESPONSE_BODY_BYTES)
                            .read_to_string(&mut buf)
                            .map_err(|e| {
                                crate::trace::io_network_error(&e);
                                let reason = redact_secrets(&e.to_string(), secrets);
                                LiveError::upstream(format!("Failed reading response body: {reason}"))
                            })?;
                    }
                    (st, loc, buf)
                }
                Err(t) => {
                    if used_cached_host && !is_transient_offline_or_timeout(&t) {
                        invalidate_regional_host_at(&cache_path, url);
                        if hop < MAX_REGIONAL_REDIRECTS && matches!(method, "GET" | "HEAD" | "PUT") {
                            current_url = url.to_string();
                            used_cached_host = false;
                            continue;
                        }
                    }
                    crate::trace::network_error(&t);
                    let reason = redact_secrets(&t.to_string(), secrets);
                    return Err(LiveError::upstream(format!("Request failed: {reason}")));
                }
            };

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop < MAX_REGIONAL_REDIRECTS
                    && matches!(status, 301 | 302 | 307 | 308)
                    && let Some(ref loc) = location
                    && let Some(next_url) = is_safe_regional_redirect(url, loc)
                {
                    if matches!(status, 301 | 308) {
                        store_regional_redirect_at(&paths::regional_endpoints_path(), url, &next_url, now_unix_secs());
                    }
                    current_url = next_url;
                    used_cached_host = false;
                    continue;
                }
                if used_cached_host && hop < MAX_REGIONAL_REDIRECTS {
                    invalidate_regional_host_at(&cache_path, url);
                    current_url = url.to_string();
                    used_cached_host = false;
                    continue;
                }
                let target_hint = location
                    .as_deref()
                    .and_then(|l| Url::parse(l).ok())
                    .and_then(|u| u.host_str().map(|h| format!(" ({status} -> {h}{})", u.path())))
                    .unwrap_or_else(|| format!(" (HTTP {status})"));
                return Err(LiveError::upstream(format!(
                    "Unexpected redirect{target_hint} from Microsoft service; refusing to forward credentials."
                )));
            }

            return Ok(HttpResponse {
                status,
                body: raw_body,
                location,
            });
        }

        Err(LiveError::upstream(
            "Too many redirects from Microsoft service; refusing to forward credentials.",
        ))
    }

    pub fn request_json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        payload: Option<&Value>,
        secrets: &[&str],
    ) -> Result<HttpResponse, LiveError> {
        let mut hdrs: Vec<(&str, &str)> = headers.to_vec();
        hdrs.push(("Accept", "application/json"));
        let serialized = payload.map(crate::json_codec::to_string);
        if serialized.is_some() {
            hdrs.push(("Content-Type", "application/json"));
        }
        self.request_bytes(
            method,
            url,
            &hdrs,
            serialized.as_deref().map(str::as_bytes),
            secrets,
            WRITE_TIMEOUT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regional_redirect_cache_stores_rewrites_expires_and_invalidates() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("regional-endpoints.json");
        let orig = "https://presence.teams.microsoft.com/v1/me/presence";
        let regional = "https://noam.presence.teams.microsoft.com/v1/me/presence";

        assert!(cached_regional_url_at(&path, orig, 1_000).is_none());
        store_regional_redirect_at(&path, orig, regional, 1_000);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        assert_eq!(cached_regional_url_at(&path, orig, 1_000).as_deref(), Some(regional));
        assert_eq!(
            cached_regional_url_at(
                &path,
                "https://presence.teams.microsoft.com/v1/me/publishnote?x=1",
                1_000 + REGIONAL_CACHE_TTL_SECS - 1,
            )
            .as_deref(),
            Some("https://noam.presence.teams.microsoft.com/v1/me/publishnote?x=1")
        );
        assert!(cached_regional_url_at(&path, orig, 1_000 + REGIONAL_CACHE_TTL_SECS).is_none());

        invalidate_regional_host_at(&path, orig);
        assert!(cached_regional_url_at(&path, orig, 1_000).is_none());
    }

    #[test]
    fn regional_redirect_cache_rejects_unsafe_targets_and_insecure_files() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("regional-endpoints.json");
        let orig = "https://presence.teams.microsoft.com/v1/me/presence";

        store_regional_redirect_at(&path, orig, "https://login.microsoftonline.com/v1/me/presence", 1_000);
        store_regional_redirect_at(&path, orig, "https://evil.example/v1/me/presence", 1_000);
        store_regional_redirect_at(&path, orig, "https://noam.presence.teams.microsoft.com/v1/other", 1_000);
        assert!(!path.exists());

        let tampered = serde_json::json!({
            "entries": {
                "presence.teams.microsoft.com": {
                    "host": "evil.example",
                    "updated_at": 1_000
                }
            }
        });
        paths::atomic_write_bytes(&path, tampered.to_string().as_bytes(), 0o600).unwrap();
        assert!(cached_regional_url_at(&path, orig, 1_000).is_none());

        store_regional_redirect_at(
            &path,
            orig,
            "https://emea.presence.teams.microsoft.com/v1/me/presence",
            2_000,
        );
        assert_eq!(
            cached_regional_url_at(&path, orig, 2_000).as_deref(),
            Some("https://emea.presence.teams.microsoft.com/v1/me/presence")
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(cached_regional_url_at(&path, orig, 2_000).is_none());

        let real_copy = td.path().join("other.json");
        fs::rename(&path, &real_copy).unwrap();
        fs::set_permissions(&real_copy, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real_copy, &path).unwrap();
        assert!(cached_regional_url_at(&path, orig, 2_000).is_none());
    }

    #[test]
    fn regional_redirect_cache_ignores_redirect_query_marker_but_rejects_other_query_changes() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("regional-endpoints.json");
        let orig = "https://presence.teams.microsoft.com/v1/me/presence";

        store_regional_redirect_at(
            &path,
            orig,
            "https://noam.presence.teams.microsoft.com/v1/me/presence?error=denied",
            1_000,
        );
        assert!(!path.exists());

        store_regional_redirect_at(
            &path,
            "https://presence.teams.microsoft.com/v1/me/presence?x=1",
            "https://noam.presence.teams.microsoft.com/v1/me/presence?redirect=true",
            1_000,
        );
        assert!(!path.exists());

        store_regional_redirect_at(
            &path,
            orig,
            "https://noam.presence.teams.microsoft.com/v1/me/presence?redirect=true",
            1_000,
        );
        assert_eq!(
            cached_regional_url_at(&path, orig, 1_000).as_deref(),
            Some("https://noam.presence.teams.microsoft.com/v1/me/presence")
        );

        store_regional_redirect_at(
            &path,
            "https://presence.teams.microsoft.com/v1/me/presence?x=1",
            "https://emea.presence.teams.microsoft.com/v1/me/presence?x=1&Redirect=1",
            2_000,
        );
        assert_eq!(
            cached_regional_url_at(&path, orig, 2_000).as_deref(),
            Some("https://emea.presence.teams.microsoft.com/v1/me/presence")
        );
    }

    #[test]
    fn transient_offline_and_timeout_classification_preserves_cache_on_offline_only() {
        assert!(is_transient_offline_or_timeout(&ureq::Error::HostNotFound));
        assert!(is_transient_offline_or_timeout(&ureq::Error::Timeout(
            ureq::Timeout::Connect
        )));
        assert!(is_transient_offline_or_timeout(&ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out"
        ))));
        assert!(is_transient_offline_or_timeout(&ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NetworkDown,
            "offline"
        ))));
        assert!(is_transient_offline_or_timeout(&ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NetworkUnreachable,
            "offline"
        ))));
        assert!(!is_transient_offline_or_timeout(&ureq::Error::ConnectionFailed));
        assert!(!is_transient_offline_or_timeout(&ureq::Error::Tls("cert mismatch")));
        assert!(!is_transient_offline_or_timeout(&ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused"
        ))));
    }

    #[test]
    fn transport_handles_http_429_and_reuses_shared_agent_across_timeouts() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let base = format!("http://{addr}");
        let handle = std::thread::spawn(move || {
            for (idx, req) in server.incoming_requests().take(3).enumerate() {
                match idx {
                    0 => {
                        let resp = tiny_http::Response::from_string("slow down")
                            .with_status_code(429)
                            .with_header(tiny_http::Header::from_bytes("Retry-After", "42").unwrap());
                        let _ = req.respond(resp);
                    }
                    1 => {
                        let _ = req.respond(tiny_http::Response::from_string("{\"ok\":true}"));
                    }
                    _ => {
                        std::thread::sleep(Duration::from_millis(600));
                        let _ = req.respond(tiny_http::Response::from_string("late"));
                    }
                }
            }
        });

        let tr = Transport::new(ServiceEndpoints::default());
        let ptr_before = tr.shared_agent() as *const ureq::Agent;
        let err = tr
            .request_bytes("GET", &format!("{base}/rl"), &[], None, &[], WRITE_TIMEOUT)
            .unwrap_err();
        assert_eq!(err.kind, crate::live::error::LiveErrorKind::RateLimited);
        assert_eq!(err.code, "rate_limited");
        assert_eq!(err.retry_after_secs, Some(42));
        assert_eq!(err.http_status(), 429);

        let ok = tr
            .request_bytes("GET", &format!("{base}/ok"), &[], None, &[], READ_TIMEOUT)
            .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ptr_before, tr.shared_agent() as *const ureq::Agent);

        let timeout_err = tr
            .request_bytes(
                "GET",
                &format!("{base}/slow"),
                &[],
                None,
                &[],
                Duration::from_millis(150),
            )
            .unwrap_err();
        assert_eq!(timeout_err.kind, crate::live::error::LiveErrorKind::Upstream);
        assert_eq!(ptr_before, tr.shared_agent() as *const ureq::Agent);
        handle.join().unwrap();
    }

    #[test]
    fn redact_secrets_strips_explicit_and_sensitive_query_values() {
        let raw = "GET https://contoso.sharepoint.com/upload?tempauth=eyJsecret123&sig=abc999&keep=yes token=tok456";
        let cleaned = redact_secrets(raw, &["explicit-cookie-secret"]);
        assert!(!cleaned.contains("eyJsecret123"), "{cleaned}");
        assert!(!cleaned.contains("abc999"), "{cleaned}");
        assert!(!cleaned.contains("tok456"), "{cleaned}");
        assert!(cleaned.contains("keep=yes"), "{cleaned}");
        assert!(cleaned.contains("tempauth=[redacted]"), "{cleaned}");
        assert!(cleaned.contains("sig=[redacted]"), "{cleaned}");
    }
}
