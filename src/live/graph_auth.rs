use crate::live::{cookies, error::LiveError, transport};
use crate::{paths, timeutil};
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

pub const DEFAULT_CLIENT_ID: &str = "1fec8e78-bce4-4aaf-ab1b-5451cc387264";
pub const DEFAULT_TENANT: &str = "organizations";
pub const DEFAULT_SCOPES: &str = "offline_access https://graph.microsoft.com/.default";
pub const DEFAULT_GRAPH_API_BASE: &str = "https://graph.microsoft.com";
const DEFAULT_AUTHORITY_BASE: &str = "https://login.microsoftonline.com";
const KEYCHAIN_KEY_SERVICE: &str = "teams-cli-graph-oauth-key";
const LEGACY_KEYCHAIN_SERVICE: &str = "teams-cli-graph-oauth";
const KEYCHAIN_ACCOUNT: &str = "default";
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_LEAD_SECS: f64 = 180.0;
const BROWSER_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CALLBACK_LINE_BYTES: u64 = 8192;
const ENC_MAGIC: &[u8; 2] = b"v1";

#[derive(Clone, Serialize, Deserialize)]
pub struct GraphTokenRecord {
    pub client_id: String,
    pub tenant: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_scope: Option<String>,
    pub account: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: f64,
}

impl fmt::Debug for GraphTokenRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphTokenRecord")
            .field("client_id", &self.client_id)
            .field("tenant", &self.tenant)
            .field("scope", &self.scope)
            .field("account", &self.account)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

struct CachedToken {
    env_key: Option<std::ffi::OsString>,
    file_stamp: FileStamp,
    record: GraphTokenRecord,
}

static TOKEN_CACHE: Mutex<Option<CachedToken>> = Mutex::new(None);
static KEYCHAIN_MASTER_KEY: Mutex<Option<[u8; 48]>> = Mutex::new(None);
static REFRESH_LOCK: Mutex<()> = Mutex::new(());

fn cache_env_key() -> Option<std::ffi::OsString> {
    env::var_os("TEAMS_CLI_HOME").filter(|v| !v.is_empty())
}

fn use_plaintext_file_storage() -> bool {
    cache_env_key().is_some()
}

fn file_store_path() -> PathBuf {
    if use_plaintext_file_storage() {
        paths::home_path().join("graph-auth.json")
    } else {
        paths::home_path().join("graph-auth.enc")
    }
}

fn hmac_sha256(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, &b) in key.iter().enumerate() {
        ipad[i] ^= b;
        opad[i] ^= b;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for p in parts {
        inner.update(p);
    }
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn encrypt_record_blob(plaintext: &[u8], master_key: &[u8; 48]) -> Result<Vec<u8>, String> {
    let mut aes_key = [0u8; 16];
    let mut mac_key = [0u8; 32];
    aes_key.copy_from_slice(&master_key[..16]);
    mac_key.copy_from_slice(&master_key[16..48]);
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).map_err(|e| format!("OS random generator failed: {e}"))?;
    let ct = Aes128CbcEnc::new(&aes_key.into(), &iv.into()).encrypt_padded_vec::<Pkcs7>(plaintext);
    let tag = hmac_sha256(&mac_key, &[ENC_MAGIC, &iv, &ct]);
    let mut out = Vec::with_capacity(2 + 16 + 32 + ct.len());
    out.extend_from_slice(ENC_MAGIC);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&tag);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn decrypt_record_blob(blob: &[u8], master_key: &[u8; 48]) -> Result<Vec<u8>, String> {
    if blob.len() < 2 + 16 + 32 + 16 || &blob[..2] != ENC_MAGIC {
        return Err("Corrupted Graph OAuth file. Run `teams auth login` again.".into());
    }
    let mut aes_key = [0u8; 16];
    let mut mac_key = [0u8; 32];
    aes_key.copy_from_slice(&master_key[..16]);
    mac_key.copy_from_slice(&master_key[16..48]);
    let iv: [u8; 16] = blob[2..18].try_into().unwrap();
    let tag = &blob[18..50];
    let ct = &blob[50..];
    let expected = hmac_sha256(&mac_key, &[ENC_MAGIC, &iv, ct]);
    if !ct_eq(tag, &expected) {
        return Err("Graph OAuth file verification failed. Run `teams auth login` again.".into());
    }
    Aes128CbcDec::new(&aes_key.into(), &iv.into())
        .decrypt_padded_vec::<Pkcs7>(ct)
        .map_err(|_| "Could not decrypt Graph OAuth file. Run `teams auth login` again.".to_string())
}

fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    FileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    }
}

fn is_clean_url(url: &Url) -> bool {
    url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none()
}

fn is_loopback_http(url: &Url) -> bool {
    is_clean_url(url) && url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

pub fn authority_base() -> Result<String, String> {
    let raw = env::var("TEAMS_CLI_GRAPH_AUTH_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_AUTHORITY_BASE.to_string());
    let parsed = Url::parse(&raw).map_err(|_| "Invalid TEAMS_CLI_GRAPH_AUTH_BASE URL.".to_string())?;
    let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
    let ok = (is_clean_url(&parsed)
        && parsed.scheme() == "https"
        && parsed.port().is_none()
        && host.eq_ignore_ascii_case("login.microsoftonline.com"))
        || is_loopback_http(&parsed);
    if !ok {
        return Err("TEAMS_CLI_GRAPH_AUTH_BASE must be https://login.microsoftonline.com or loopback http.".into());
    }
    Ok(raw)
}

pub fn graph_api_base() -> Result<String, LiveError> {
    let raw = env::var("TEAMS_CLI_GRAPH_API_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GRAPH_API_BASE.to_string());
    let parsed = Url::parse(&raw).map_err(|_| LiveError::bad("Invalid TEAMS_CLI_GRAPH_API_BASE URL."))?;
    let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
    let ok = (is_clean_url(&parsed)
        && parsed.scheme() == "https"
        && parsed.port().is_none()
        && host.eq_ignore_ascii_case("graph.microsoft.com"))
        || is_loopback_http(&parsed);
    if !ok {
        return Err(LiveError::bad(
            "TEAMS_CLI_GRAPH_API_BASE must be https://graph.microsoft.com or loopback http.",
        ));
    }
    Ok(raw)
}

pub fn validate_login_params(
    tenant: Option<&str>,
    client_id: Option<&str>,
    scope: Option<&str>,
) -> Result<(String, String, String), String> {
    let t = tenant.unwrap_or(DEFAULT_TENANT).trim();
    if t.is_empty()
        || !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    {
        return Err("Invalid tenant identifier.".into());
    }
    let c = client_id.unwrap_or(DEFAULT_CLIENT_ID).trim();
    if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return Err("Invalid client id.".into());
    }
    let s = scope.map(str::trim).filter(|v| !v.is_empty()).unwrap_or(DEFAULT_SCOPES);
    if !s.split_whitespace().any(|tok| tok == "offline_access") {
        return Err("OAuth scope must include `offline_access` so tokens can refresh automatically.".into());
    }
    Ok((t.to_string(), c.to_string(), s.to_string()))
}

fn load_stored_record(bypass_cache: bool) -> Result<Option<GraphTokenRecord>, String> {
    let env_key = cache_env_key();
    let path = file_store_path();
    let lmeta = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            clear_cached_record();
            return Ok(None);
        }
        Err(e) => return Err(format!("Could not stat Graph auth file: {e}")),
        Ok(m) => m,
    };
    if !lmeta.is_file() || lmeta.permissions().mode() & 0o077 != 0 {
        clear_cached_record();
        return Err(format!(
            "Expected a private, regular {} file.",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("graph-auth")
        ));
    }
    let stamp = file_stamp(&lmeta);
    if !bypass_cache
        && let Ok(guard) = TOKEN_CACHE.lock()
        && let Some(ref cached) = *guard
        && cached.env_key == env_key
        && cached.file_stamp == stamp
    {
        return Ok(Some(cached.record.clone()));
    }

    let (raw, fstamp) = read_private_file(&path, &lmeta)?;
    let json_bytes = if use_plaintext_file_storage() {
        raw
    } else {
        let Some(master_key) = load_keychain_master_key()? else {
            return Err("Graph OAuth key missing from macOS Keychain. Run `teams auth login` again.".into());
        };
        decrypt_record_blob(&raw, &master_key)?
    };
    let rec: GraphTokenRecord =
        serde_json::from_slice(&json_bytes).map_err(|e| format!("Invalid Graph auth file: {e}"))?;
    if let Ok(mut guard) = TOKEN_CACHE.lock() {
        *guard = Some(CachedToken {
            env_key,
            file_stamp: fstamp,
            record: rec.clone(),
        });
    }
    Ok(Some(rec))
}

fn save_stored_record(rec: &GraphTokenRecord) -> Result<(), String> {
    let env_key = cache_env_key();
    let _ = paths::home();
    let json_bytes = serde_json::to_vec(rec).map_err(|e| format!("Could not encode Graph auth record: {e}"))?;
    let payload = if use_plaintext_file_storage() {
        json_bytes
    } else {
        let master_key = get_or_create_keychain_master_key()?;
        encrypt_record_blob(&json_bytes, &master_key)?
    };
    let path = file_store_path();
    paths::atomic_write_bytes(&path, &payload, 0o600).map_err(|e| format!("Could not write Graph auth file: {e}"))?;
    if let Ok(meta) = path.symlink_metadata()
        && let Ok(mut guard) = TOKEN_CACHE.lock()
    {
        *guard = Some(CachedToken {
            env_key,
            file_stamp: file_stamp(&meta),
            record: rec.clone(),
        });
    }
    Ok(())
}

fn clear_cached_record() {
    if let Ok(mut guard) = TOKEN_CACHE.lock() {
        *guard = None;
    }
}

fn read_private_file(path: &PathBuf, lmeta: &fs::Metadata) -> Result<(Vec<u8>, FileStamp), String> {
    let mut file = File::open(path).map_err(|e| format!("Could not open Graph auth file: {e}"))?;
    let fmeta = file
        .metadata()
        .map_err(|e| format!("Could not stat opened Graph auth file: {e}"))?;
    if !fmeta.is_file()
        || fmeta.permissions().mode() & 0o077 != 0
        || fmeta.dev() != lmeta.dev()
        || fmeta.ino() != lmeta.ino()
    {
        return Err("Expected a private, regular graph-auth file.".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(512 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Could not read Graph auth file: {e}"))?;
    Ok((bytes, file_stamp(&fmeta)))
}

fn delete_auth_file() -> Result<bool, String> {
    let path = file_store_path();
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("Could not remove Graph auth file: {e}")),
    }
}

fn is_keychain_not_found(output: &std::process::Output) -> bool {
    if output.status.code() == Some(44) {
        return true;
    }
    let err = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    err.contains("could not be found") || err.contains("seckeychainsearchcopynext")
}

fn load_keychain_master_key() -> Result<Option<[u8; 48]>, String> {
    if let Ok(guard) = KEYCHAIN_MASTER_KEY.lock()
        && let Some(k) = *guard
    {
        return Ok(Some(k));
    }
    let mut cmd = Command::new("security");
    cmd.args([
        "find-generic-password",
        "-s",
        KEYCHAIN_KEY_SERVICE,
        "-a",
        KEYCHAIN_ACCOUNT,
        "-w",
    ]);
    let output = paths::run_command_with_timeout(&mut cmd, KEYCHAIN_TIMEOUT).map_err(|e| match e {
        paths::CommandTimeoutError::TimedOut => "macOS Keychain timed out while reading Graph OAuth key.".into(),
        paths::CommandTimeoutError::Io(err) => format!("Could not invoke `security`: {err}"),
    })?;
    if !output.status.success() {
        if is_keychain_not_found(&output) {
            return Ok(None);
        }
        return Err(
            "Could not read Graph OAuth key from macOS Keychain. Unlock your Keychain or approve access and retry."
                .into(),
        );
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&raw)
        .map_err(|_| "Corrupted Graph OAuth key in Keychain. Run `teams auth login` again.".to_string())?;
    let key: [u8; 48] = decoded
        .try_into()
        .map_err(|_| "Corrupted Graph OAuth key in Keychain. Run `teams auth login` again.".to_string())?;
    if let Ok(mut guard) = KEYCHAIN_MASTER_KEY.lock() {
        *guard = Some(key);
    }
    Ok(Some(key))
}

fn get_or_create_keychain_master_key() -> Result<[u8; 48], String> {
    if let Some(existing) = load_keychain_master_key()? {
        return Ok(existing);
    }
    let mut key = [0u8; 48];
    getrandom::fill(&mut key).map_err(|e| format!("OS random generator failed: {e}"))?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(key);
    let line =
        format!("add-generic-password -U -s \"{KEYCHAIN_KEY_SERVICE}\" -a \"{KEYCHAIN_ACCOUNT}\" -w \"{encoded}\"\n");
    let mut cmd = Command::new("security");
    cmd.arg("-i");
    let output = paths::run_command_with_stdin_and_timeout(&mut cmd, line.as_bytes(), KEYCHAIN_TIMEOUT).map_err(
        |e| match e {
            paths::CommandTimeoutError::TimedOut => "macOS Keychain timed out while saving Graph OAuth key.".into(),
            paths::CommandTimeoutError::Io(err) => format!("Could not invoke `security`: {err}"),
        },
    )?;
    if !output.status.success() {
        let code = output.status.code().map(|c| format!(" (exit {c})")).unwrap_or_default();
        return Err(format!(
            "Could not save Graph OAuth key to macOS Keychain{code}. Unlock your Keychain and retry."
        ));
    }
    if let Ok(mut guard) = KEYCHAIN_MASTER_KEY.lock() {
        *guard = Some(key);
    }
    Ok(key)
}

fn delete_keychain_service(service: &str) -> Result<bool, String> {
    let mut cmd = Command::new("security");
    cmd.args(["delete-generic-password", "-s", service, "-a", KEYCHAIN_ACCOUNT]);
    let output = paths::run_command_with_timeout(&mut cmd, KEYCHAIN_TIMEOUT).map_err(|e| match e {
        paths::CommandTimeoutError::TimedOut => "macOS Keychain timed out while removing Graph OAuth key.".into(),
        paths::CommandTimeoutError::Io(err) => format!("Could not invoke `security`: {err}"),
    })?;
    if output.status.success() {
        return Ok(true);
    }
    if is_keychain_not_found(&output) {
        return Ok(false);
    }
    Err("Could not remove Graph OAuth key from macOS Keychain. Unlock your Keychain and retry.".into())
}

fn random_urlsafe(num_bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf).map_err(|e| format!("OS random generator failed: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sanitize_text(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn post_form_json(url: &str, pairs: &[(&str, &str)]) -> Result<(u16, Value), String> {
    let agent = transport::agent(Duration::from_secs(30));
    let body = form_encode(pairs);
    let resp = agent
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .send(body.as_bytes())
        .map_err(|e| {
            crate::trace::network_error(&e);
            let secrets: Vec<&str> = pairs
                .iter()
                .filter(|(k, _)| matches!(*k, "refresh_token" | "code" | "code_verifier" | "device_code"))
                .map(|(_, v)| *v)
                .collect();
            let reason = transport::redact_secrets(&e.to_string(), &secrets);
            format!("OAuth request failed: {reason}")
        })?;
    let status = resp.status().as_u16();
    let mut raw = String::new();
    let _ = resp.into_body().into_reader().take(256 * 1024).read_to_string(&mut raw);
    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}));
    Ok((status, val))
}

fn extract_account_from_tokens(val: &Value) -> Option<String> {
    for key in ["id_token", "access_token"] {
        if let Some(jwt) = val.get(key).and_then(Value::as_str)
            && let Ok(payload) = cookies::decode_jwt_payload(jwt)
        {
            for claim in ["preferred_username", "upn", "unique_name", "email"] {
                if let Some(s) = payload.get(claim).and_then(Value::as_str).map(str::trim)
                    && !s.is_empty()
                {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

fn parse_expires_in(val: &Value) -> f64 {
    val.get("expires_in")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(3600.0)
}

fn parse_token_response(
    val: &Value,
    client_id: &str,
    tenant: &str,
    fallback_scope: &str,
    fallback_refresh: Option<&str>,
    fallback_account: Option<&str>,
) -> Result<GraphTokenRecord, String> {
    let access_token = val
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            let desc = val
                .get("error_description")
                .or_else(|| val.get("error"))
                .and_then(Value::as_str)
                .map(sanitize_text)
                .unwrap_or_else(|| "OAuth response missing access_token".to_string());
            format!("Microsoft sign-in failed: {desc}")
        })?
        .to_string();
    let refresh_token = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .or_else(|| fallback_refresh.map(String::from))
        .ok_or_else(|| {
            "Microsoft did not return a refresh token. Ensure `offline_access` scope is included.".to_string()
        })?;
    let expires_at = cookies::now_unix_f64() + parse_expires_in(val);
    let scope = val
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_scope)
        .to_string();
    let account = extract_account_from_tokens(val).or_else(|| fallback_account.map(String::from));
    let preserved_refresh_scope = Some(refresh_scope(fallback_scope));
    Ok(GraphTokenRecord {
        client_id: client_id.to_string(),
        tenant: tenant.to_string(),
        scope,
        refresh_scope: preserved_refresh_scope,
        account,
        access_token,
        refresh_token,
        expires_at,
    })
}

fn status_json(rec: Option<&GraphTokenRecord>) -> Value {
    let storage = if use_plaintext_file_storage() {
        "file"
    } else {
        "keychain"
    };
    match rec {
        Some(r) => {
            let scopes: Vec<&str> = r.scope.split_whitespace().collect();
            let exp_iso = timeutil::iso(Some((r.expires_at * 1000.0) as i64));
            let now = cookies::now_unix_f64();
            json!({
                "authenticated": true,
                "account": r.account,
                "tenant": r.tenant,
                "clientId": r.client_id,
                "scopes": scopes,
                "sharedFilesAccess": scope_allows_shared_files(&r.scope),
                "expiresAt": exp_iso,
                "accessTokenValid": r.expires_at > now + REFRESH_LEAD_SECS,
                "hasRefreshToken": !r.refresh_token.is_empty(),
                "storage": storage,
            })
        }
        None => json!({
            "authenticated": false,
            "account": Value::Null,
            "tenant": DEFAULT_TENANT,
            "clientId": DEFAULT_CLIENT_ID,
            "scopes": [],
            "sharedFilesAccess": false,
            "expiresAt": Value::Null,
            "accessTokenValid": false,
            "hasRefreshToken": false,
            "storage": storage,
        }),
    }
}

pub fn is_authenticated() -> bool {
    load_stored_record(false).ok().flatten().is_some()
}

pub fn status() -> Value {
    match load_stored_record(true) {
        Ok(rec) => status_json(rec.as_ref()),
        Err(err) => {
            let mut v = status_json(None);
            v["error"] = json!(err);
            v
        }
    }
}

pub fn logout() -> Result<bool, String> {
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    clear_cached_record();
    if let Ok(mut guard) = KEYCHAIN_MASTER_KEY.lock() {
        *guard = None;
    }
    let file_removed = delete_auth_file()?;
    if use_plaintext_file_storage() {
        return Ok(file_removed);
    }
    let key_removed = delete_keychain_service(KEYCHAIN_KEY_SERVICE)?;
    let legacy_removed = delete_keychain_service(LEGACY_KEYCHAIN_SERVICE).unwrap_or(false);
    Ok(file_removed || key_removed || legacy_removed)
}

fn write_http_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_callback_connection(
    mut stream: std::net::TcpStream,
    expected_state: &str,
    deadline: Instant,
) -> Option<Result<String, String>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let io_timeout = remaining.min(Duration::from_secs(5));
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    let mut req_line = String::new();
    let n = {
        let mut reader = BufReader::new(Read::by_ref(&mut stream).take(MAX_CALLBACK_LINE_BYTES));
        reader.read_line(&mut req_line).unwrap_or(0)
    };
    if n == 0 {
        return None;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" {
        write_http_response(&mut stream, "405 Method Not Allowed", "");
        return None;
    }
    let dummy = format!("http://localhost{target}");
    let Ok(parsed) = Url::parse(&dummy) else {
        write_http_response(&mut stream, "400 Bad Request", "");
        return None;
    };
    if parsed.path() != "/" {
        write_http_response(&mut stream, "404 Not Found", "");
        return None;
    }
    let mut code = None;
    let mut state = None;
    let mut oauth_err = None;
    let mut oauth_desc = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => oauth_err = Some(v.into_owned()),
            "error_description" => oauth_desc = Some(v.into_owned()),
            _ => {}
        }
    }
    if !state
        .as_deref()
        .is_some_and(|s| ct_eq(s.as_bytes(), expected_state.as_bytes()))
    {
        write_http_response(
            &mut stream,
            "400 Bad Request",
            "<!doctype html><html><body><h3>Invalid sign-in request</h3></body></html>",
        );
        return None;
    }
    if let Some(err) = oauth_err {
        let msg = sanitize_text(oauth_desc.as_deref().unwrap_or(&err));
        write_http_response(
            &mut stream,
            "200 OK",
            "<!doctype html><html><body><h3>Sign-in failed</h3><p>You can close this tab and check your terminal.</p></body></html>",
        );
        return Some(Err(format!("Microsoft sign-in rejected: {msg}")));
    }
    if let Some(c) = code.filter(|s| !s.is_empty()) {
        write_http_response(
            &mut stream,
            "200 OK",
            "<!doctype html><html><body><h3>Signed in to teams-cli</h3><p>You can close this tab and return to your terminal.</p></body></html>",
        );
        return Some(Ok(c));
    }
    write_http_response(
        &mut stream,
        "400 Bad Request",
        "<!doctype html><html><body><h3>Missing authorization code</h3></body></html>",
    );
    Some(Err("OAuth callback did not contain an authorization code.".into()))
}

fn receive_oauth_callback(
    listeners: Vec<TcpListener>,
    expected_state: &str,
    timeout: Duration,
) -> Result<String, String> {
    for listener in &listeners {
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed configuring loopback listener: {e}"))?;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let mut accepted_any = false;
        for listener in &listeners {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted_any = true;
                    if let Some(outcome) = handle_callback_connection(stream, expected_state, deadline) {
                        return outcome;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("OAuth callback listener error: {e}")),
            }
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for Microsoft sign-in callback (5 minutes).".into());
        }
        if !accepted_any {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn bind_loopback_listeners() -> Result<(Vec<TcpListener>, u16), String> {
    let v4 = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Could not bind loopback callback port: {e}"))?;
    let port = v4
        .local_addr()
        .map_err(|e| format!("Could not read loopback port: {e}"))?
        .port();
    let mut listeners = vec![v4];
    if let Ok(v6) = TcpListener::bind(("::1", port)) {
        listeners.push(v6);
    }
    Ok((listeners, port))
}

fn login_browser(authority: &str, tenant: &str, client_id: &str, scope: &str) -> Result<GraphTokenRecord, String> {
    let verifier = random_urlsafe(32)?;
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_urlsafe(16)?;
    let (listeners, port) = bind_loopback_listeners()?;
    let redirect_uri = format!("http://localhost:{port}");

    let mut auth_url = Url::parse(&format!("{authority}/{tenant}/oauth2/v2.0/authorize"))
        .map_err(|e| format!("Invalid authorize URL: {e}"))?;
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_mode", "query")
        .append_pair("scope", scope)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");

    let url_str = auth_url.as_str();
    eprintln!("Opening browser for Microsoft Graph sign-in...");
    eprintln!("If the browser does not open automatically, visit:\n  {url_str}");
    let _ = Command::new("open")
        .arg(url_str)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let code = receive_oauth_callback(listeners, &state, BROWSER_CALLBACK_TIMEOUT)?;
    let token_url = format!("{authority}/{tenant}/oauth2/v2.0/token");
    let (status, val) = post_form_json(
        &token_url,
        &[
            ("client_id", client_id),
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("code_verifier", &verifier),
            ("scope", scope),
        ],
    )?;
    if !(200..300).contains(&status) {
        let desc = val
            .get("error_description")
            .or_else(|| val.get("error"))
            .and_then(Value::as_str)
            .map(sanitize_text)
            .unwrap_or_else(|| "token exchange failed".to_string());
        return Err(format!("Microsoft token exchange failed (HTTP {status}): {desc}"));
    }
    parse_token_response(&val, client_id, tenant, scope, None, None)
}

fn trusted_device_login_url(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let u = Url::parse(raw).ok()?;
    let ok = u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && matches!(
            u.host_str().map(|h| h.trim_end_matches('.')),
            Some("microsoft.com" | "www.microsoft.com" | "login.microsoft.com" | "login.microsoftonline.com")
        );
    ok.then(|| u.as_str().to_string())
}

fn copy_code_to_clipboard(code: &str) -> bool {
    if code.is_empty() || code.len() > 64 || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return false;
    }
    let mut cmd = Command::new("/usr/bin/pbcopy");
    paths::run_command_with_stdin_and_timeout(&mut cmd, code.as_bytes(), Duration::from_secs(2))
        .is_ok_and(|out| out.status.success())
}

fn login_device_code(
    authority: &str,
    tenant: &str,
    client_id: &str,
    scope: &str,
    open_browser: bool,
) -> Result<GraphTokenRecord, String> {
    let dc_url = format!("{authority}/{tenant}/oauth2/v2.0/devicecode");
    let (status, val) = post_form_json(&dc_url, &[("client_id", client_id), ("scope", scope)])?;
    if !(200..300).contains(&status) {
        let desc = val
            .get("error_description")
            .or_else(|| val.get("error"))
            .and_then(Value::as_str)
            .map(sanitize_text)
            .unwrap_or_else(|| "device code request failed".to_string());
        return Err(format!("Could not start device code sign-in (HTTP {status}): {desc}"));
    }
    let device_code = val
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or_else(|| "Microsoft device code response missing device_code.".to_string())?;
    let user_code = val
        .get("user_code")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .filter(|s| !s.is_empty());
    let message = val
        .get("message")
        .and_then(Value::as_str)
        .map(sanitize_text)
        .unwrap_or_else(|| "Complete Microsoft sign-in in your browser.".to_string());
    let verification_uri = val
        .get("verification_uri")
        .or_else(|| val.get("verification_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(trusted_device_login_url);
    let expires_in = val.get("expires_in").and_then(Value::as_u64).unwrap_or(900);
    let mut interval = val.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1);
    let interactive_browser = open_browser
        && !authority.starts_with("http://")
        && env::var_os("SSH_CONNECTION").is_none()
        && env::var_os("SSH_TTY").is_none()
        && std::io::stderr().is_terminal();
    if let (Some(code), Some(uri)) = (user_code.as_deref(), verification_uri.as_deref()) {
        if interactive_browser {
            let copied = copy_code_to_clipboard(code);
            let clip_note = if copied { "  (copied to clipboard)" } else { "" };
            eprintln!("Microsoft Graph sign-in:");
            eprintln!("  1. Code: {code}{clip_note}");
            eprintln!("  2. Opening {uri} in your browser...");
            eprintln!("  3. Paste the code and approve sign-in.");
            eprintln!("Waiting for approval...");
            let _ = Command::new("/usr/bin/open")
                .arg(uri)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        } else {
            eprintln!("Microsoft Graph sign-in:");
            eprintln!("  Open: {uri}");
            eprintln!("  Code: {code}");
            eprintln!("Waiting for approval...");
        }
    } else {
        eprintln!("{message}");
    }

    let token_url = format!("{authority}/{tenant}/oauth2/v2.0/token");
    let deadline = Instant::now() + Duration::from_secs(expires_in);
    loop {
        if Instant::now() >= deadline {
            return Err("Device code sign-in timed out before completion.".into());
        }
        let sleep_ms = if authority.starts_with("http://") {
            50
        } else {
            interval * 1000
        };
        thread::sleep(Duration::from_millis(sleep_ms));
        let (st, tok_val) = post_form_json(
            &token_url,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id),
                ("device_code", device_code),
            ],
        )?;
        if (200..300).contains(&st) {
            return parse_token_response(&tok_val, client_id, tenant, scope, None, None);
        }
        match tok_val.get("error").and_then(Value::as_str).unwrap_or("") {
            "authorization_pending" => continue,
            "slow_down" => {
                interval = interval.saturating_add(5);
                continue;
            }
            "expired_token" => return Err("Device code expired. Run `teams auth login` again.".into()),
            "authorization_declined" => return Err("Microsoft sign-in was declined.".into()),
            other => {
                let desc = tok_val
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(sanitize_text)
                    .unwrap_or_else(|| format!("HTTP {st} {other}"));
                return Err(format!("Microsoft sign-in failed: {desc}"));
            }
        }
    }
}

pub fn login(
    device_code: bool,
    tenant: Option<&str>,
    client_id: Option<&str>,
    scope: Option<&str>,
) -> Result<Value, String> {
    let authority = authority_base()?;
    let (tenant, client_id, scope) = validate_login_params(tenant, client_id, scope)?;

    let rec = if device_code || client_id.eq_ignore_ascii_case(DEFAULT_CLIENT_ID) {
        login_device_code(&authority, &tenant, &client_id, &scope, !device_code)?
    } else {
        login_browser(&authority, &tenant, &client_id, &scope)?
    };
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    save_stored_record(&rec)?;
    crate::trace::note("graph_auth.login_ok");
    Ok(status_json(Some(&rec)))
}

fn refresh_scope(raw: &str) -> String {
    if let Some(default_scope) = raw
        .split_whitespace()
        .find(|tok| tok.to_ascii_lowercase().ends_with("/.default"))
    {
        return format!("offline_access {default_scope}");
    }
    let mut tokens: Vec<&str> = raw.split_whitespace().collect();
    if !tokens.contains(&"offline_access") {
        tokens.insert(0, "offline_access");
    }
    tokens.join(" ")
}

fn refresh_record_locked(rec: &GraphTokenRecord) -> Result<GraphTokenRecord, LiveError> {
    let authority = authority_base().map_err(LiveError::bad)?;
    let token_url = format!("{authority}/{}/oauth2/v2.0/token", rec.tenant);
    let req_scope = rec
        .refresh_scope
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(refresh_scope)
        .unwrap_or_else(|| refresh_scope(&rec.scope));
    let (status, val) = post_form_json(
        &token_url,
        &[
            ("client_id", &rec.client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", &rec.refresh_token),
            ("scope", &req_scope),
        ],
    )
    .map_err(LiveError::upstream)?;
    if !(200..300).contains(&status) {
        crate::trace::note("graph_auth.refresh_failed");
        let code = val.get("error").and_then(Value::as_str).unwrap_or("");
        if matches!(code, "invalid_grant" | "interaction_required" | "consent_required") {
            return Err(LiveError::session_expired(
                "Microsoft Graph sign-in expired or requires re-consent. Run `teams auth login` and try again.",
            ));
        }
        let desc = val
            .get("error_description")
            .and_then(Value::as_str)
            .map(sanitize_text)
            .unwrap_or_else(|| "token refresh failed".to_string());
        return Err(LiveError::auth(format!(
            "Could not refresh Microsoft Graph token (HTTP {status}): {desc}"
        )));
    }
    let updated = parse_token_response(
        &val,
        &rec.client_id,
        &rec.tenant,
        &req_scope,
        Some(&rec.refresh_token),
        rec.account.as_deref(),
    )
    .map_err(LiveError::auth)?;
    save_stored_record(&updated).map_err(LiveError::internal)?;
    crate::trace::note("graph_auth.refreshed");
    Ok(updated)
}

pub fn get_access_token() -> Result<Option<String>, LiveError> {
    let Some(rec) = load_stored_record(false).map_err(LiveError::auth)? else {
        return Ok(None);
    };
    if rec.expires_at > cookies::now_unix_f64() + REFRESH_LEAD_SECS {
        return Ok(Some(rec.access_token));
    }
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let Some(fresh) = load_stored_record(true).map_err(LiveError::auth)? else {
        clear_cached_record();
        return Ok(None);
    };
    if fresh.expires_at > cookies::now_unix_f64() + REFRESH_LEAD_SECS {
        return Ok(Some(fresh.access_token));
    }
    let refreshed = refresh_record_locked(&fresh)?;
    Ok(Some(refreshed.access_token))
}

pub fn force_refresh_access_token(rejected_token: &str) -> Result<Option<String>, LiveError> {
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let Some(fresh) = load_stored_record(true).map_err(LiveError::auth)? else {
        clear_cached_record();
        return Ok(None);
    };
    if fresh.access_token != rejected_token && fresh.expires_at > cookies::now_unix_f64() + REFRESH_LEAD_SECS {
        return Ok(Some(fresh.access_token));
    }
    let refreshed = refresh_record_locked(&fresh)?;
    Ok(Some(refreshed.access_token))
}

pub fn scope_allows_shared_files(scope: &str) -> bool {
    scope.split_whitespace().any(|raw| {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "https://graph.microsoft.com/.default" | "https://graph.microsoft.us/.default"
        ) {
            return true;
        }
        let perm = lower
            .strip_prefix("https://graph.microsoft.com/")
            .or_else(|| lower.strip_prefix("https://graph.microsoft.us/"))
            .unwrap_or(lower.as_str());
        matches!(
            perm,
            "files.read.all" | "files.readwrite.all" | "sites.read.all" | "sites.readwrite.all"
        )
    })
}

pub fn has_shared_files_scope() -> bool {
    match load_stored_record(false) {
        Ok(Some(rec)) => scope_allows_shared_files(&rec.scope),
        _ => false,
    }
}

pub fn scope_allows_mailbox_settings(scope: &str) -> bool {
    scope.split_whitespace().any(|raw| {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "https://graph.microsoft.com/.default" | "https://graph.microsoft.us/.default"
        ) {
            return true;
        }
        let perm = lower
            .strip_prefix("https://graph.microsoft.com/")
            .or_else(|| lower.strip_prefix("https://graph.microsoft.us/"))
            .unwrap_or(lower.as_str());
        matches!(perm, "mailboxsettings.readwrite" | "mailboxsettings.read")
    })
}

pub fn has_mailbox_settings_scope() -> bool {
    match load_stored_record(false) {
        Ok(Some(rec)) => scope_allows_mailbox_settings(&rec.scope),
        _ => false,
    }
}

pub fn require_access_token() -> Result<String, LiveError> {
    get_access_token()?.ok_or_else(|| {
        LiveError::auth(
            "Microsoft Graph is not signed in. Run `teams auth login` once to enable Graph file uploads and downloads.",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn callback_ignores_stray_and_bad_state_requests_before_accepting_valid_code() {
        let (listeners, port) = bind_loopback_listeners().unwrap();
        let handle = thread::spawn(move || receive_oauth_callback(listeners, "expected-state", Duration::from_secs(5)));

        let mut s1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        drop(s1);

        let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s2.write_all(b"GET /?error=access_denied&state=wrong-state HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        drop(s2);

        let mut s3 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s3.write_all(b"GET /?code=auth-code-ok&state=expected-state HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        let _ = s3.read_to_string(&mut resp);
        assert!(resp.contains("200 OK"));
        assert_eq!(handle.join().unwrap().unwrap(), "auth-code-ok");
    }

    #[test]
    fn callback_sanitizes_error_description_when_state_matches() {
        let (listeners, port) = bind_loopback_listeners().unwrap();
        let handle = thread::spawn(move || receive_oauth_callback(listeners, "good-state", Duration::from_secs(5)));
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        thread::sleep(Duration::from_millis(100));
        s.write_all(b"GET /?error=access_denied&error_description=denied%0A%1B%5B31m&state=good-state HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(resp.contains("200 OK"));
        let err = handle.join().unwrap().unwrap_err();
        assert!(
            err.contains("denied") && !err.contains('\x1b') && !err.contains('\n'),
            "{err:?}"
        );
    }

    #[test]
    fn encrypted_record_blob_roundtrips_large_payload_and_rejects_tampering() {
        let mut key = [0u8; 48];
        getrandom::fill(&mut key).unwrap();
        let big = vec![b'A'; 12_000];
        let mut enc = encrypt_record_blob(&big, &key).unwrap();
        assert_eq!(decrypt_record_blob(&enc, &key).unwrap(), big);
        let last = enc.len() - 1;
        enc[last] ^= 1;
        assert!(decrypt_record_blob(&enc, &key).is_err());
    }

    #[test]
    fn default_scopes_include_shared_files_and_scope_helper_detects_variants() {
        assert!(scope_allows_shared_files(DEFAULT_SCOPES));
        assert!(!scope_allows_shared_files(
            "offline_access openid User.Read Files.ReadWrite"
        ));
        assert!(!scope_allows_shared_files("offline_access .default"));
        assert!(!scope_allows_shared_files(
            "offline_access https://outlook.office.com/.default"
        ));
        assert!(scope_allows_shared_files("User.Read Files.Read.All"));
        assert!(scope_allows_shared_files("User.Read Sites.Read.All"));
        assert!(scope_allows_shared_files(
            "User.Read HTTPS://GRAPH.MICROSOFT.COM/Files.ReadWrite.All"
        ));
        assert_eq!(
            trusted_device_login_url("https://microsoft.com/devicelogin").as_deref(),
            Some("https://microsoft.com/devicelogin")
        );
        assert!(trusted_device_login_url("https://microsoft.com/devicelogin?foo=1").is_none());
        assert!(trusted_device_login_url("https://microsoft.com/devicelogin\r\n").is_none());
        assert!(trusted_device_login_url("https://evil.example/devicelogin").is_none());
        assert_eq!(
            refresh_scope(
                "email openid profile https://graph.microsoft.com/Files.ReadWrite.All https://graph.microsoft.com/.default"
            ),
            "offline_access https://graph.microsoft.com/.default"
        );
        assert_eq!(
            refresh_scope("User.Read Files.ReadWrite"),
            "offline_access User.Read Files.ReadWrite"
        );
        let tok_val = json!({
            "access_token": "tok-1",
            "refresh_token": "rt-1",
            "expires_in": 3600,
            "scope": "email openid profile https://graph.microsoft.com/Files.ReadWrite.All"
        });
        let rec =
            parse_token_response(&tok_val, DEFAULT_CLIENT_ID, DEFAULT_TENANT, DEFAULT_SCOPES, None, None).unwrap();
        assert_eq!(
            rec.refresh_scope.as_deref(),
            Some("offline_access https://graph.microsoft.com/.default")
        );
        assert!(scope_allows_shared_files(&rec.scope));
    }
}
