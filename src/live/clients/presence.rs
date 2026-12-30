use crate::live::error::LiveError;
use crate::live::graph_auth;
use crate::live::session::TeamsBearerToken;
use crate::live::transport::{self, Transport};
use serde_json::{Value, json};
use std::io::Read;

fn base(transport: &Transport) -> &str {
    transport.endpoints.presence_base.trim_end_matches('/')
}

fn bearer_header(tok: &TeamsBearerToken) -> String {
    format!("Bearer {}", tok.token)
}

pub fn get_my_presence(transport: &Transport, tok: &TeamsBearerToken) -> Result<Value, LiveError> {
    let url = format!("{}/v1/me/presence", base(transport));
    let auth = bearer_header(tok);
    let resp = transport.request_json("GET", &url, &[("Authorization", &auth)], None, &[&tok.token])?;
    resp.json()
        .ok_or_else(|| LiveError::upstream("Presence service returned non-JSON response."))
}

pub fn get_users_presence(transport: &Transport, tok: &TeamsBearerToken, mris: &[String]) -> Result<Value, LiveError> {
    let url = format!("{}/v1/presence/getpresence/", base(transport));
    let auth = bearer_header(tok);
    let payload: Value = Value::Array(mris.iter().map(|m| json!({ "mri": m })).collect());
    let resp = transport.request_json("POST", &url, &[("Authorization", &auth)], Some(&payload), &[&tok.token])?;
    resp.json()
        .ok_or_else(|| LiveError::upstream("Presence lookup returned non-JSON response."))
}

pub fn set_availability(
    transport: &Transport,
    tok: &TeamsBearerToken,
    availability: &str,
    activity: &str,
    expiry_iso: Option<&str>,
) -> Result<u16, LiveError> {
    let url = format!("{}/v1/me/forceavailability/", base(transport));
    let auth = bearer_header(tok);
    let mut payload = json!({
        "availability": availability,
    });
    if availability == "Offline" && !activity.is_empty() {
        payload["activity"] = Value::String(activity.to_string());
    }
    if let Some(exp) = expiry_iso {
        payload["desiredExpirationTime"] = Value::String(exp.to_string());
    }
    let resp = transport.request_json("PUT", &url, &[("Authorization", &auth)], Some(&payload), &[&tok.token])?;
    Ok(resp.status)
}

pub fn reset_availability(transport: &Transport, tok: &TeamsBearerToken) -> Result<u16, LiveError> {
    let url = format!("{}/v1/me/forceavailability/", base(transport));
    let auth = bearer_header(tok);
    let resp = transport.request_bytes(
        "PUT",
        &url,
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(b""),
        &[&tok.token],
        crate::live::transport::WRITE_TIMEOUT,
    )?;
    Ok(resp.status)
}

pub fn publish_status_message(
    transport: &Transport,
    tok: &TeamsBearerToken,
    message: &str,
    expiry_iso: Option<&str>,
) -> Result<u16, LiveError> {
    let url = format!("{}/v1/me/publishnote", base(transport));
    let auth = bearer_header(tok);
    let expiry = expiry_iso.unwrap_or("9999-12-30T23:59:59.000Z");
    let payload = json!({
        "message": message,
        "expiry": expiry,
    });
    let resp = transport.request_json("PUT", &url, &[("Authorization", &auth)], Some(&payload), &[&tok.token])?;
    Ok(resp.status)
}

pub fn set_work_location(
    transport: &Transport,
    tok: &TeamsBearerToken,
    location_code: u8,
    expiry_iso: Option<&str>,
) -> Result<u16, LiveError> {
    let url = format!("{}/v1/me/workLocation/", base(transport));
    let auth = bearer_header(tok);
    let mut payload = json!({
        "location": location_code,
    });
    if let Some(exp) = expiry_iso {
        payload["expirationTime"] = Value::String(exp.to_string());
    }
    let resp = transport.request_json("PUT", &url, &[("Authorization", &auth)], Some(&payload), &[&tok.token])?;
    Ok(resp.status)
}

fn parse_graph_error_detail(body: &[u8]) -> Option<String> {
    let val: Value = serde_json::from_slice(body).ok()?;
    let err = val.get("error")?;
    let sanitize = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_control() || *c == ' ')
            .take(180)
            .collect::<String>()
            .trim()
            .to_string()
    };
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .map(sanitize)
        .unwrap_or_default();
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(sanitize)
        .unwrap_or_default();
    match (code.is_empty(), msg.is_empty()) {
        (true, true) => None,
        (false, true) => Some(code),
        (true, false) => Some(msg),
        (false, false) => Some(format!("{code}: {msg}")),
    }
}

fn graph_mailbox_request(
    transport: &Transport,
    method: &str,
    suffix: &str,
    payload: Option<&Value>,
) -> Result<(u16, Value), LiveError> {
    let base = graph_auth::graph_api_base()?;
    let url = format!("{}/v1.0/me/mailboxSettings{suffix}", base.trim_end_matches('/'));
    let mut token = graph_auth::require_access_token()?;
    let ag = transport.shared_agent();
    let body_bytes = match payload {
        Some(v) => Some(
            serde_json::to_vec(v).map_err(|e| LiveError::internal(format!("Failed serializing Graph payload: {e}")))?,
        ),
        None => None,
    };
    let mut retried = false;
    loop {
        let auth = format!("Bearer {token}");
        let res = match method {
            "GET" => ag
                .get(&url)
                .header("Authorization", &auth)
                .header("Accept", "application/json")
                .call(),
            "PATCH" => ag
                .patch(&url)
                .header("Authorization", &auth)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .send(body_bytes.as_deref().unwrap_or(b"{}")),
            _ => return Err(LiveError::bad(format!("Unsupported Graph HTTP method '{method}'."))),
        };
        let resp = res.map_err(|e| {
            crate::trace::network_error(&e);
            let reason = transport::redact_secrets(&e.to_string(), &[&token]);
            LiveError::upstream(format!("Microsoft Graph request failed: {reason}"))
        })?;
        let status = resp.status().as_u16();
        crate::trace::response("live.response", status);
        if status == 401 && !retried {
            retried = true;
            if let Some(fresh) = graph_auth::force_refresh_access_token(&token)? {
                token = fresh;
                continue;
            }
        }
        if status == 429 {
            let retry_after = transport::parse_retry_after_secs(resp.headers());
            let hint = retry_after.map(|s| format!(" Retry in {s}s.")).unwrap_or_default();
            let mut err = LiveError::new(
                crate::live::error::LiveErrorKind::RateLimited,
                "rate_limited",
                format!("Microsoft Graph rate-limited mailbox settings request (HTTP 429).{hint}"),
            );
            if let Some(secs) = retry_after {
                err = err.with_retry_after(secs);
            }
            return Err(err);
        }
        let mut raw = Vec::new();
        let _ = resp.into_body().into_reader().take(512 * 1024).read_to_end(&mut raw);
        if status == 401 {
            return Err(LiveError::auth(
                "Microsoft Graph authentication failed (HTTP 401). Run `teams auth login` and try again.",
            ));
        }
        if status == 403 {
            let detail = parse_graph_error_detail(&raw)
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            if !graph_auth::has_mailbox_settings_scope() {
                return Err(LiveError::auth(format!(
                    "Microsoft Graph rejected mailbox settings access (HTTP 403){detail}. Your current sign-in does not include MailboxSettings.ReadWrite. Run `teams auth login` once to grant Out-of-Office access."
                )));
            }
            return Err(LiveError::auth(format!(
                "Microsoft Graph denied mailbox settings access (HTTP 403){detail}. Run `teams auth login` to refresh permissions or verify Exchange Online mailbox access."
            )));
        }
        if status >= 400 {
            let detail = parse_graph_error_detail(&raw)
                .or_else(|| {
                    let s = String::from_utf8_lossy(&raw).trim().to_string();
                    (!s.is_empty())
                        .then(|| transport::redact_secrets(&s.chars().take(240).collect::<String>(), &[&token]))
                })
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            return Err(LiveError::upstream(format!(
                "Microsoft Graph mailbox settings request failed (HTTP {status}){detail}"
            )));
        }
        if raw.is_empty() {
            return Ok((status, Value::Null));
        }
        let val: Value = serde_json::from_slice(&raw)
            .map_err(|_| LiveError::upstream("Microsoft Graph returned non-JSON mailbox settings response."))?;
        return Ok((status, val));
    }
}

pub fn get_automatic_replies(transport: &Transport) -> Result<Value, LiveError> {
    let (_, val) = graph_mailbox_request(transport, "GET", "/automaticRepliesSetting", None)?;
    Ok(val)
}

pub fn set_automatic_replies(transport: &Transport, setting: &Value) -> Result<(u16, Value), LiveError> {
    let payload = json!({ "automaticRepliesSetting": setting });
    graph_mailbox_request(transport, "PATCH", "", Some(&payload))
}
