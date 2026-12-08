use crate::live::error::LiveError;
use crate::live::refs::percent_encode_segment;
use crate::live::session::TeamsBearerToken;
use crate::live::transport::Transport;
use serde_json::{Value, json};

const PROFILE_BATCH_SIZE: usize = 50;

fn mt_base(transport: &Transport, region: &str) -> String {
    format!(
        "{}/api/mt/{region}/beta",
        transport.endpoints.chatsvc_base.trim_end_matches('/')
    )
}

fn bearer_header(bearer: &TeamsBearerToken) -> String {
    format!("Bearer {}", bearer.token)
}

pub fn fetch_short_profiles(
    transport: &Transport,
    region: &str,
    bearer: &TeamsBearerToken,
    ids: &[String],
    is_mail_address: bool,
) -> Result<Vec<Value>, LiveError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let auth = bearer_header(bearer);
    let mail_flag = if is_mail_address { "true" } else { "false" };
    let url = format!(
        "{}/users/fetchShortProfile?isMailAddress={mail_flag}&enableGuest=true&includeIBBarredUsers=true&skypeTeamsInfo=true",
        mt_base(transport, region)
    );
    let mut out = Vec::new();
    for chunk in ids.chunks(PROFILE_BATCH_SIZE) {
        let body = json!(chunk);
        let resp = transport.request_json("POST", &url, &[("Authorization", &auth)], Some(&body), &[&bearer.token])?;
        let parsed = resp
            .json()
            .ok_or_else(|| LiveError::upstream("Teams profile endpoint returned non-JSON response."))?;
        if let Some(arr) = parsed.get("value").and_then(Value::as_array) {
            out.extend(arr.iter().cloned());
        } else if let Some(arr) = parsed.as_array() {
            out.extend(arr.iter().cloned());
        }
    }
    Ok(out)
}

pub fn list_calendar_events(
    transport: &Transport,
    region: &str,
    bearer: &TeamsBearerToken,
    start_iso: &str,
    end_iso: &str,
) -> Result<Vec<Value>, LiveError> {
    let auth = bearer_header(bearer);
    let start_q = percent_encode_segment(start_iso);
    let end_q = percent_encode_segment(end_iso);
    let url = format!(
        "{}/me/calendarEvents?StartDate={start_q}&EndDate={end_q}",
        mt_base(transport, region)
    );
    let resp = transport.request_json("GET", &url, &[("Authorization", &auth)], None, &[&bearer.token])?;
    let parsed = resp
        .json()
        .ok_or_else(|| LiveError::upstream("Teams calendar endpoint returned non-JSON response."))?;
    let items = parsed
        .get("value")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(items)
}
