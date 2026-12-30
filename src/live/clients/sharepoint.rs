use crate::live::error::LiveError;
use crate::live::refs::UploadedFile;
use crate::live::session::SharePointSession;
use crate::live::transport::{Transport, WRITE_TIMEOUT};
use serde_json::{Value, json};
use std::io::{Cursor, Read};
use std::time::{Duration, Instant};

pub const MAX_SIMPLE_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const CHUNK_SIZE_BYTES: usize = 8 * 1024 * 1024;
const GRAPH_CHUNK_SIZE_BYTES: usize = 25 * 320 * 1024;
pub const MAX_FILE_BYTES: u64 = 250 * 1024 * 1024 * 1024;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(300);
const DIGEST_REFRESH_SECS: u64 = 15 * 60;

fn random_uuid_v4() -> Result<String, LiveError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| LiveError::internal(format!("Could not generate upload id: {e}")))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

fn read_chunk_exact<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, LiveError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(LiveError::bad(format!("Failed reading upload stream: {e}"))),
        }
    }
    Ok(filled)
}

fn encode_odata_string(s: &str) -> String {
    let escaped = s.replace('\'', "''");
    let mut out = String::with_capacity(escaped.len());
    for b in escaped.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn personal_segment_from_email(email: &str) -> String {
    email
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn cookie_secrets<'a>(cookie_header: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    if !cookie_header.is_empty() {
        out.push(cookie_header);
        for part in cookie_header.split(';') {
            if let Some((_, val)) = part.split_once('=') {
                let v = val.trim();
                if v.len() >= 6 {
                    out.push(v);
                }
            }
        }
    }
    for s in extra {
        if !s.is_empty() {
            out.push(*s);
        }
    }
    out
}

fn upload_url_secrets(upload_url: &str) -> Vec<String> {
    let mut out = vec![upload_url.to_string()];
    if let Ok(parsed) = url::Url::parse(upload_url) {
        for (_, v) in parsed.query_pairs() {
            if v.len() >= 6 {
                out.push(v.into_owned());
            }
        }
    }
    out
}

fn fetch_digest(transport: &Transport, site_url: &str, cookie_header: &str) -> Result<String, LiveError> {
    let url = format!("{}/_api/contextinfo", site_url.trim_end_matches('/'));
    let secrets = cookie_secrets(cookie_header, &[]);
    let resp = transport.request_bytes(
        "POST",
        &url,
        &[
            ("Cookie", cookie_header),
            ("Accept", "application/json;odata=nometadata"),
        ],
        Some(b""),
        &secrets,
        WRITE_TIMEOUT,
    )?;
    resp.json()
        .and_then(|v| v.get("FormDigestValue").and_then(|s| s.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("SharePoint did not return FormDigestValue."))
}

fn resolve_personal_site_and_folder(
    transport: &Transport,
    base_url: &str,
    cookie_header: &str,
) -> Result<(String, String), LiveError> {
    let url = format!("{}/_api/web/currentuser", base_url.trim_end_matches('/'));
    let secrets = cookie_secrets(cookie_header, &[]);
    let resp = transport.request_bytes(
        "GET",
        &url,
        &[
            ("Cookie", cookie_header),
            ("Accept", "application/json;odata=nometadata"),
        ],
        None,
        &secrets,
        WRITE_TIMEOUT,
    )?;
    let email = resp
        .json()
        .and_then(|v| {
            v.get("Email")
                .or_else(|| v.get("UserPrincipalName"))
                .and_then(|s| s.as_str())
                .map(String::from)
        })
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| LiveError::upstream("SharePoint currentuser did not return an email address."))?;
    let personal = personal_segment_from_email(&email);
    let site_url = format!("{}/personal/{personal}", base_url.trim_end_matches('/'));
    let folder = format!("/personal/{personal}/Documents/Microsoft Teams Chat Files");
    Ok((site_url, folder))
}

fn resolve_channel_site_and_folder(base_url: &str, folder_rel: &str) -> Result<(String, String), LiveError> {
    let trimmed = folder_rel.trim();
    if !trimmed.starts_with('/') || trimmed.chars().any(|c| c.is_control()) {
        return Err(LiveError::bad(format!(
            "Invalid channel SharePoint folder path '{trimmed}'."
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 3
        || !(parts[0].eq_ignore_ascii_case("sites") || parts[0].eq_ignore_ascii_case("teams"))
        || parts.iter().any(|p| matches!(*p, "." | ".."))
    {
        return Err(LiveError::bad(format!(
            "Cannot derive SharePoint site from channel folder '{trimmed}'."
        )));
    }
    let site_seg = crate::live::refs::percent_encode_segment(parts[1]);
    let site_url = format!("{}/{}/{}", base_url.trim_end_matches('/'), parts[0], site_seg);
    Ok((site_url, trimmed.to_string()))
}

fn create_share_link(
    transport: &Transport,
    site_url: &str,
    server_relative_url: &str,
    digest: &str,
    cookie_header: &str,
) -> (Option<String>, Option<String>) {
    let enc_file = encode_odata_string(server_relative_url);
    let url = format!(
        "{}/_api/web/GetFileByServerRelativePath(decodedurl='{enc_file}')/ListItemAllFields/ShareLink",
        site_url.trim_end_matches('/')
    );
    let body = json!({
        "request": {
            "createLink": true,
            "settings": {
                "allowAnonymousAccess": false,
                "linkKind": 3,
                "role": 2,
                "restrictShareMembership": false,
                "scope": 1,
            }
        }
    });
    let serialized = crate::json_codec::to_string(&body);
    let secrets = cookie_secrets(cookie_header, &[digest]);
    let Ok(resp) = transport.request_bytes(
        "POST",
        &url,
        &[
            ("Cookie", cookie_header),
            ("Accept", "application/json;odata=nometadata"),
            ("Content-Type", "application/json;odata=nometadata"),
            ("X-RequestDigest", digest),
        ],
        Some(serialized.as_bytes()),
        &secrets,
        WRITE_TIMEOUT,
    ) else {
        return (None, None);
    };
    let Some(v) = resp.json() else {
        return (None, None);
    };
    let info = v
        .get("sharingLinkInfo")
        .or_else(|| {
            v.get("d")
                .and_then(|d| d.get("ShareLink"))
                .and_then(|s| s.get("sharingLinkInfo"))
        })
        .unwrap_or(&v);
    let share_url = info
        .get("Url")
        .or_else(|| info.get("url"))
        .and_then(Value::as_str)
        .map(String::from);
    let share_id = info
        .get("ShareId")
        .or_else(|| info.get("shareId"))
        .and_then(Value::as_str)
        .map(String::from);
    (share_url, share_id)
}

pub fn upload_file(
    transport: &Transport,
    sp: &SharePointSession,
    channel_folder: Option<&str>,
    filename: &str,
    bytes: &[u8],
) -> Result<UploadedFile, LiveError> {
    let mut cursor = Cursor::new(bytes);
    upload_file_reader(transport, sp, channel_folder, filename, bytes.len() as u64, &mut cursor)
}

pub fn upload_file_reader<R: Read>(
    transport: &Transport,
    sp: &SharePointSession,
    channel_folder: Option<&str>,
    filename: &str,
    total_bytes: u64,
    reader: &mut R,
) -> Result<UploadedFile, LiveError> {
    if total_bytes == 0 {
        return Err(LiveError::bad(format!("File '{filename}' is empty.")));
    }
    if total_bytes > MAX_FILE_BYTES {
        return Err(LiveError::bad(format!(
            "File '{filename}' is {total_bytes} bytes (max {MAX_FILE_BYTES} bytes for SharePoint/OneDrive upload)."
        )));
    }

    let is_channel = channel_folder.is_some();
    let cookie_header = if is_channel {
        sp.team_cookie_header.as_deref().ok_or_else(|| {
            LiveError::auth(format!(
                "SharePoint session cookie for '{}' not found. Open a channel Files tab in Microsoft Teams, then try again.",
                sp.team_host
            ))
        })?
    } else {
        sp.personal_cookie_header.as_deref().ok_or_else(|| {
            LiveError::auth(format!(
                "OneDrive session cookie for '{}' not found. Open a chat file in Microsoft Teams, then try again.",
                sp.personal_host
            ))
        })?
    };

    let (base_origin, site_url, folder_rel) = if let Some(ch_folder) = channel_folder {
        let origin = transport
            .endpoints
            .sharepoint_base_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", sp.team_host));
        let (site, folder) = resolve_channel_site_and_folder(&origin, ch_folder)?;
        (origin, site, folder)
    } else {
        let origin = transport
            .endpoints
            .sharepoint_base_override
            .clone()
            .unwrap_or_else(|| format!("https://{}", sp.personal_host));
        let (site, folder) = resolve_personal_site_and_folder(transport, &origin, cookie_header)?;
        (origin, site, folder)
    };

    let mut digest = fetch_digest(transport, &site_url, cookie_header)?;
    let mut digest_at = Instant::now();
    let enc_folder = encode_odata_string(&folder_rel);
    let enc_file = encode_odata_string(filename);
    let add_url = format!(
        "{}/_api/web/GetFolderByServerRelativePath(decodedurl='{enc_folder}')/Files/AddUsingPath(decodedurl='{enc_file}',overwrite=true)",
        site_url.trim_end_matches('/')
    );

    let (body_json, uploaded_bytes) = if total_bytes <= MAX_SIMPLE_FILE_BYTES as u64 {
        let mut buf = vec![0u8; total_bytes as usize];
        let n = read_chunk_exact(reader, &mut buf)?;
        buf.truncate(n);
        if buf.is_empty() {
            return Err(LiveError::bad(format!("File '{filename}' is empty.")));
        }
        let secrets = cookie_secrets(cookie_header, &[&digest]);
        let resp = transport.request_bytes(
            "POST",
            &add_url,
            &[
                ("Cookie", cookie_header),
                ("Accept", "application/json;odata=nometadata"),
                ("X-RequestDigest", &digest),
            ],
            Some(&buf),
            &secrets,
            WRITE_TIMEOUT,
        )?;
        (resp.json().unwrap_or(Value::Null), buf.len() as u64)
    } else {
        let stub_secrets = cookie_secrets(cookie_header, &[&digest]);
        let stub_resp = transport.request_bytes(
            "POST",
            &add_url,
            &[
                ("Cookie", cookie_header),
                ("Accept", "application/json;odata=nometadata"),
                ("X-RequestDigest", &digest),
            ],
            Some(b""),
            &stub_secrets,
            WRITE_TIMEOUT,
        )?;
        let stub_json = stub_resp.json().unwrap_or(Value::Null);
        let stub_server_rel = stub_json
            .get("ServerRelativeUrl")
            .or_else(|| stub_json.get("serverRelativeUrl"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| format!("{}/{filename}", folder_rel.trim_end_matches('/')));
        let enc_file_rel = encode_odata_string(&stub_server_rel);
        let file_base = format!(
            "{}/_api/web/GetFileByServerRelativePath(decodedurl='{enc_file_rel}')",
            site_url.trim_end_matches('/')
        );
        let upload_id = random_uuid_v4()?;
        let first_cap = if total_bytes <= CHUNK_SIZE_BYTES as u64 {
            (total_bytes / 2).max(1) as usize
        } else {
            CHUNK_SIZE_BYTES
        };
        let mut buf = vec![0u8; CHUNK_SIZE_BYTES];
        let mut offset: u64 = 0;
        let mut started = false;
        let mut final_json: Option<Value> = None;

        let cancel_upload = |digest_now: &str| {
            let cancel_url = format!("{file_base}/CancelUpload(uploadId=guid'{upload_id}')");
            let secrets = cookie_secrets(cookie_header, &[digest_now]);
            let _ = transport.request_bytes(
                "POST",
                &cancel_url,
                &[
                    ("Cookie", cookie_header),
                    ("Accept", "application/json;odata=nometadata"),
                    ("X-RequestDigest", digest_now),
                ],
                Some(b""),
                &secrets,
                WRITE_TIMEOUT,
            );
        };

        let mut limited = reader.take(total_bytes);
        while offset < total_bytes {
            if digest_at.elapsed() >= Duration::from_secs(DIGEST_REFRESH_SECS)
                && let Ok(fresh) = fetch_digest(transport, &site_url, cookie_header)
            {
                digest = fresh;
                digest_at = Instant::now();
            }
            let remaining = total_bytes - offset;
            let cap = if !started {
                first_cap.min(remaining as usize)
            } else {
                CHUNK_SIZE_BYTES.min(remaining as usize)
            };
            let n = match read_chunk_exact(&mut limited, &mut buf[..cap]) {
                Ok(n) => n,
                Err(e) => {
                    if started {
                        cancel_upload(&digest);
                    }
                    return Err(e);
                }
            };
            if n == 0 {
                if started {
                    let finish_url =
                        format!("{file_base}/FinishUpload(uploadId=guid'{upload_id}',fileOffset={offset})");
                    let secrets = cookie_secrets(cookie_header, &[&digest]);
                    let resp = transport.request_bytes(
                        "POST",
                        &finish_url,
                        &[
                            ("Cookie", cookie_header),
                            ("Accept", "application/json;odata=nometadata"),
                            ("X-RequestDigest", &digest),
                        ],
                        Some(b""),
                        &secrets,
                        CHUNK_TIMEOUT,
                    )?;
                    final_json = Some(resp.json().unwrap_or(Value::Null));
                }
                break;
            }
            let chunk = &buf[..n];
            let is_last = offset + (n as u64) >= total_bytes;
            let chunk_url = if !started {
                format!("{file_base}/StartUpload(uploadId=guid'{upload_id}')")
            } else if is_last {
                format!("{file_base}/FinishUpload(uploadId=guid'{upload_id}',fileOffset={offset})")
            } else {
                format!("{file_base}/ContinueUpload(uploadId=guid'{upload_id}',fileOffset={offset})")
            };
            let chunk_secrets = cookie_secrets(cookie_header, &[&digest]);
            let resp = match transport.request_bytes(
                "POST",
                &chunk_url,
                &[
                    ("Cookie", cookie_header),
                    ("Accept", "application/json;odata=nometadata"),
                    ("X-RequestDigest", &digest),
                ],
                Some(chunk),
                &chunk_secrets,
                CHUNK_TIMEOUT,
            ) {
                Ok(r) => r,
                Err(e) => {
                    if started {
                        cancel_upload(&digest);
                    }
                    return Err(e);
                }
            };
            if !started {
                started = true;
            }
            offset += n as u64;
            if is_last {
                final_json = Some(resp.json().unwrap_or(Value::Null));
            }
        }

        let merged = match final_json {
            Some(v) if v.get("UniqueId").or_else(|| v.get("uniqueId")).is_some() => v,
            _ => stub_json,
        };
        (merged, offset)
    };

    let item_id = body_json
        .get("UniqueId")
        .or_else(|| body_json.get("uniqueId"))
        .and_then(Value::as_str)
        .map(String::from)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("SharePoint upload did not return UniqueId."))?;
    let server_rel = body_json
        .get("ServerRelativeUrl")
        .or_else(|| body_json.get("serverRelativeUrl"))
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| format!("{}/{filename}", folder_rel.trim_end_matches('/')));
    let final_name = body_json
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or(filename)
        .to_string();
    let file_type = final_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();

    let object_url = format!("{}{}", base_origin.trim_end_matches('/'), server_rel);
    let (share_url, share_id) = if is_channel {
        (None, None)
    } else {
        create_share_link(transport, &site_url, &server_rel, &digest, cookie_header)
    };

    Ok(UploadedFile {
        item_id,
        file_name: final_name,
        file_type,
        base_url: site_url.clone(),
        object_url,
        site_url,
        server_relative_url: server_rel,
        share_url,
        share_id,
        is_channel,
        size_bytes: uploaded_bytes,
    })
}

fn is_sharepoint_https_url(url: &url::Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    url.scheme() == "https"
        && (host.eq_ignore_ascii_case("sharepoint.com") || host.to_ascii_lowercase().ends_with(".sharepoint.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn validate_graph_upload_url(upload_url: &str, graph_base: &str) -> Result<(), LiveError> {
    let Ok(parsed) = url::Url::parse(upload_url) else {
        return Err(LiveError::upstream(
            "Microsoft Graph returned an invalid upload session destination.",
        ));
    };
    if is_sharepoint_https_url(&parsed) {
        return Ok(());
    }
    if graph_base.starts_with("http://")
        && let Ok(base) = url::Url::parse(graph_base)
        && parsed.scheme() == "http"
        && parsed.host_str() == base.host_str()
        && parsed.port_or_known_default() == base.port_or_known_default()
        && parsed.username().is_empty()
        && parsed.password().is_none()
    {
        return Ok(());
    }
    Err(LiveError::upstream(
        "Microsoft Graph returned an unexpected upload session destination.",
    ))
}

fn map_graph_auth_err(err: LiveError) -> LiveError {
    if err.kind == crate::live::error::LiveErrorKind::Unauthorized {
        LiveError::auth(
            "Microsoft Graph authentication failed (HTTP 401/403). Run `teams auth login` and verify file permissions, then try again.",
        )
    } else {
        err
    }
}

fn derive_site_url_from_web_url(web_url: &str) -> String {
    let Ok(u) = url::Url::parse(web_url) else {
        return String::new();
    };
    let origin = u.origin().ascii_serialization();
    let segs: Vec<&str> = u.path().split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2
        && (segs[0].eq_ignore_ascii_case("personal")
            || segs[0].eq_ignore_ascii_case("sites")
            || segs[0].eq_ignore_ascii_case("teams"))
    {
        format!("{origin}/{}/{}", segs[0], segs[1])
    } else {
        origin
    }
}

fn graph_create_share_link(
    transport: &Transport,
    drive_prefix: &str,
    graph_item_id: &str,
    auth_hdr: &str,
    access_token: &str,
) -> (Option<String>, Option<String>) {
    let enc_id = crate::live::refs::percent_encode_segment(graph_item_id);
    let url = format!("{drive_prefix}/items/{enc_id}/createLink");
    for link_type in ["edit", "view"] {
        let body = json!({
            "type": link_type,
            "scope": "organization",
        });
        let serialized = crate::json_codec::to_string(&body);
        let Ok(resp) = transport.request_bytes(
            "POST",
            &url,
            &[
                ("Authorization", auth_hdr),
                ("Accept", "application/json"),
                ("Content-Type", "application/json"),
            ],
            Some(serialized.as_bytes()),
            &[access_token],
            WRITE_TIMEOUT,
        ) else {
            continue;
        };
        let Some(v) = resp.json() else {
            continue;
        };
        let share_url = v
            .get("link")
            .and_then(|l| l.get("webUrl"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if share_url.is_some() {
            let share_id = v
                .get("shareId")
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            return (share_url, share_id);
        }
    }
    (None, None)
}

fn resolve_graph_channel_drive_and_path(
    transport: &Transport,
    graph_base: &str,
    auth_hdr: &str,
    access_token: &str,
    folder_rel: &str,
    filename: &str,
) -> Result<(String, String), LiveError> {
    let trimmed = folder_rel.trim();
    if !trimmed.starts_with('/') || trimmed.chars().any(|c| c.is_control()) {
        return Err(LiveError::bad(format!(
            "Invalid channel SharePoint folder path '{trimmed}'."
        )));
    }
    let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 3
        || !(parts[0].eq_ignore_ascii_case("sites") || parts[0].eq_ignore_ascii_case("teams"))
        || parts.iter().any(|p| matches!(*p, "." | ".."))
    {
        return Err(LiveError::bad(format!(
            "Cannot derive SharePoint site from channel folder '{trimmed}'."
        )));
    }
    let root_url = format!("{graph_base}/v1.0/sites/root?$select=webUrl");
    let root_resp = transport
        .request_bytes(
            "GET",
            &root_url,
            &[("Authorization", auth_hdr), ("Accept", "application/json")],
            None,
            &[access_token],
            WRITE_TIMEOUT,
        )
        .map_err(map_graph_auth_err)?;
    let root_web = root_resp
        .json()
        .and_then(|v| v.get("webUrl").and_then(Value::as_str).map(String::from))
        .ok_or_else(|| LiveError::upstream("Microsoft Graph did not return SharePoint root site URL."))?;
    let root_parsed = url::Url::parse(&root_web)
        .map_err(|_| LiveError::upstream("Invalid SharePoint root site URL from Microsoft Graph."))?;
    let host_ok = is_sharepoint_https_url(&root_parsed)
        || (graph_base.starts_with("http://")
            && root_parsed.scheme() == "http"
            && matches!(root_parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    if !host_ok {
        return Err(LiveError::upstream(
            "Microsoft Graph returned an unexpected SharePoint root site host.",
        ));
    }
    let host = root_parsed
        .host_str()
        .ok_or_else(|| LiveError::upstream("Invalid SharePoint root site URL from Microsoft Graph."))?
        .to_string();
    let site_seg = crate::live::refs::percent_encode_segment(parts[1]);
    let site_url = format!("{graph_base}/v1.0/sites/{host}:/{}/{site_seg}?$select=id", parts[0]);
    let site_resp = transport
        .request_bytes(
            "GET",
            &site_url,
            &[("Authorization", auth_hdr), ("Accept", "application/json")],
            None,
            &[access_token],
            WRITE_TIMEOUT,
        )
        .map_err(map_graph_auth_err)?;
    let site_id = site_resp
        .json()
        .and_then(|v| v.get("id").and_then(Value::as_str).map(String::from))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("Microsoft Graph did not return channel SharePoint site id."))?;
    let drive_url = format!(
        "{graph_base}/v1.0/sites/{}/drive?$select=id",
        crate::live::refs::percent_encode_segment(&site_id)
    );
    let drive_resp = transport
        .request_bytes(
            "GET",
            &drive_url,
            &[("Authorization", auth_hdr), ("Accept", "application/json")],
            None,
            &[access_token],
            WRITE_TIMEOUT,
        )
        .map_err(map_graph_auth_err)?;
    let drive_id = drive_resp
        .json()
        .and_then(|v| v.get("id").and_then(Value::as_str).map(String::from))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("Microsoft Graph did not return channel SharePoint drive id."))?;
    let mut segs: Vec<String> = parts[3..]
        .iter()
        .map(|s| crate::live::refs::percent_encode_segment(s))
        .collect();
    segs.push(crate::live::refs::percent_encode_segment(filename));
    let drive_prefix = format!(
        "{graph_base}/v1.0/drives/{}",
        crate::live::refs::percent_encode_segment(&drive_id)
    );
    Ok((drive_prefix, segs.join("/")))
}

pub fn upload_file_graph(
    transport: &Transport,
    access_token: &str,
    channel_folder: Option<&str>,
    filename: &str,
    bytes: &[u8],
) -> Result<UploadedFile, LiveError> {
    let mut cursor = Cursor::new(bytes);
    upload_file_graph_reader(
        transport,
        access_token,
        channel_folder,
        filename,
        bytes.len() as u64,
        &mut cursor,
    )
}

pub fn upload_file_graph_reader<R: Read>(
    transport: &Transport,
    access_token: &str,
    channel_folder: Option<&str>,
    filename: &str,
    total_bytes: u64,
    reader: &mut R,
) -> Result<UploadedFile, LiveError> {
    if total_bytes == 0 {
        return Err(LiveError::bad(format!("File '{filename}' is empty.")));
    }
    if total_bytes > MAX_FILE_BYTES {
        return Err(LiveError::bad(format!(
            "File '{filename}' is {total_bytes} bytes (max {MAX_FILE_BYTES} bytes for SharePoint/OneDrive upload)."
        )));
    }
    let graph_base = crate::live::graph_auth::graph_api_base()?;
    let auth_hdr = format!("Bearer {access_token}");
    let is_channel = channel_folder.is_some();
    let (drive_prefix, enc_path) = if let Some(ch_folder) = channel_folder {
        resolve_graph_channel_drive_and_path(transport, &graph_base, &auth_hdr, access_token, ch_folder, filename)?
    } else {
        let enc_file = crate::live::refs::percent_encode_segment(filename);
        (
            format!("{graph_base}/v1.0/me/drive"),
            format!("Microsoft%20Teams%20Chat%20Files/{enc_file}"),
        )
    };

    let (item_json, uploaded_bytes) = if total_bytes <= MAX_SIMPLE_FILE_BYTES as u64 {
        let mut buf = vec![0u8; total_bytes as usize];
        let n = read_chunk_exact(reader, &mut buf)?;
        buf.truncate(n);
        if buf.is_empty() {
            return Err(LiveError::bad(format!("File '{filename}' is empty.")));
        }
        let put_url = format!("{drive_prefix}/root:/{enc_path}:/content");
        let resp = transport
            .request_bytes(
                "PUT",
                &put_url,
                &[
                    ("Authorization", &auth_hdr),
                    ("Accept", "application/json"),
                    ("Content-Type", "application/octet-stream"),
                ],
                Some(&buf),
                &[access_token],
                WRITE_TIMEOUT,
            )
            .map_err(map_graph_auth_err)?;
        (resp.json().unwrap_or(Value::Null), buf.len() as u64)
    } else {
        let session_url = format!("{drive_prefix}/root:/{enc_path}:/createUploadSession");
        let session_body = crate::json_codec::to_string(&json!({
            "item": {
                "@microsoft.graph.conflictBehavior": "replace"
            }
        }));
        let session_resp = transport
            .request_bytes(
                "POST",
                &session_url,
                &[
                    ("Authorization", &auth_hdr),
                    ("Accept", "application/json"),
                    ("Content-Type", "application/json"),
                ],
                Some(session_body.as_bytes()),
                &[access_token],
                WRITE_TIMEOUT,
            )
            .map_err(map_graph_auth_err)?;
        let upload_url = session_resp
            .json()
            .and_then(|v| v.get("uploadUrl").and_then(Value::as_str).map(String::from))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LiveError::upstream("Microsoft Graph did not return an uploadUrl."))?;
        validate_graph_upload_url(&upload_url, &graph_base)?;
        let owned_upload_secrets = upload_url_secrets(&upload_url);
        let upload_secret_refs: Vec<&str> = owned_upload_secrets.iter().map(String::as_str).collect();

        let mut buf = vec![0u8; GRAPH_CHUNK_SIZE_BYTES];
        let mut offset: u64 = 0;
        let mut final_json: Option<Value> = None;
        let mut limited = reader.take(total_bytes);
        while offset < total_bytes {
            let remaining = (total_bytes - offset) as usize;
            let cap = GRAPH_CHUNK_SIZE_BYTES.min(remaining);
            let n = match read_chunk_exact(&mut limited, &mut buf[..cap]) {
                Ok(n) => n,
                Err(e) => {
                    let _ =
                        transport.request_bytes("DELETE", &upload_url, &[], None, &upload_secret_refs, WRITE_TIMEOUT);
                    return Err(e);
                }
            };
            if n == 0 {
                let _ = transport.request_bytes("DELETE", &upload_url, &[], None, &upload_secret_refs, WRITE_TIMEOUT);
                return Err(LiveError::bad(format!("Unexpected EOF while uploading '{filename}'.")));
            }
            let end = offset + (n as u64) - 1;
            let range = format!("bytes {offset}-{end}/{total_bytes}");
            let resp = match transport.request_bytes(
                "PUT",
                &upload_url,
                &[
                    ("Content-Range", &range),
                    ("Content-Type", "application/octet-stream"),
                    ("Accept", "application/json"),
                ],
                Some(&buf[..n]),
                &upload_secret_refs,
                CHUNK_TIMEOUT,
            ) {
                Ok(r) => r,
                Err(e) => {
                    let _ =
                        transport.request_bytes("DELETE", &upload_url, &[], None, &upload_secret_refs, WRITE_TIMEOUT);
                    return Err(map_graph_auth_err(e));
                }
            };
            offset += n as u64;
            if offset >= total_bytes {
                final_json = resp.json();
            }
        }
        (final_json.unwrap_or(Value::Null), offset)
    };

    let graph_item_id = item_json
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("Microsoft Graph upload did not return a driveItem id."))?;
    let item_id = item_json
        .get("sharepointIds")
        .and_then(|s| s.get("listItemUniqueId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(graph_item_id)
        .to_string();
    let final_name = item_json
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(filename)
        .to_string();
    let file_type = final_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let raw_web_url = item_json
        .get("webUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LiveError::upstream("Microsoft Graph upload did not return webUrl."))?
        .to_string();
    let site_url = item_json
        .get("sharepointIds")
        .and_then(|s| s.get("siteUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| derive_site_url_from_web_url(&raw_web_url));
    let is_layouts_viewer = url::Url::parse(&raw_web_url)
        .ok()
        .is_some_and(|u| u.path().to_ascii_lowercase().contains("/_layouts/"));
    let server_rel = if let Some(ch_folder) = channel_folder {
        format!("{}/{final_name}", ch_folder.trim_end_matches('/'))
    } else if is_layouts_viewer {
        let site_path = url::Url::parse(&site_url)
            .ok()
            .map(|u| crate::live::cookies::urlencoding_decode(u.path().trim_end_matches('/')))
            .unwrap_or_default();
        format!("{site_path}/Documents/Microsoft Teams Chat Files/{final_name}")
    } else {
        url::Url::parse(&raw_web_url)
            .ok()
            .map(|u| crate::live::cookies::urlencoding_decode(u.path()))
            .unwrap_or_default()
    };
    let object_url = if is_layouts_viewer && let Ok(u) = url::Url::parse(&site_url) {
        let enc_rel: String = server_rel
            .split('/')
            .map(crate::live::refs::percent_encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        format!("{}{enc_rel}", u.origin().ascii_serialization())
    } else {
        raw_web_url
    };
    let (share_url, share_id) = if is_channel {
        (None, None)
    } else {
        graph_create_share_link(transport, &drive_prefix, graph_item_id, &auth_hdr, access_token)
    };

    Ok(UploadedFile {
        item_id,
        file_name: final_name,
        file_type,
        base_url: site_url.clone(),
        object_url,
        site_url,
        server_relative_url: server_rel,
        share_url,
        share_id,
        is_channel,
        size_bytes: uploaded_bytes,
    })
}
