use super::{FetchError, ResolvedAttachment, is_sharepoint};
use crate::live::{graph_auth, transport};
use base64::Engine;
use serde::Deserialize;
use std::io::Read;
use std::time::Duration;
use url::Url;

pub(super) fn supported(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https"
            && is_sharepoint(&url)
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

pub(super) fn download_destination_allowed(raw: &str) -> bool {
    if supported(raw) {
        return true;
    }
    if graph_auth::graph_api_base().is_ok_and(|b| b.starts_with("http://")) {
        return Url::parse(raw)
            .is_ok_and(|u| u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    }
    false
}

#[derive(Deserialize)]
pub(super) struct File {
    pub name: String,
    pub size: u64,
    #[serde(rename = "@microsoft.graph.downloadUrl")]
    pub url: String,
}

fn parse_graph_error_detail(resp: ureq::http::Response<ureq::Body>) -> Option<String> {
    let mut body = Vec::new();
    let _ = resp.into_body().into_reader().take(16 * 1024).read_to_end(&mut body);
    let val: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let err = val.get("error")?;
    let code = err.get("code").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    let msg = err.get("message").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
    let sanitize = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_control() || *c == ' ')
            .take(160)
            .collect::<String>()
            .trim()
            .to_string()
    };
    let c = sanitize(code);
    let m = sanitize(msg);
    match (c.is_empty(), m.is_empty()) {
        (true, true) => None,
        (false, true) => Some(c),
        (true, false) => Some(m),
        (false, false) => Some(format!("{c}: {m}")),
    }
}

fn endpoint(base: &str, link: &str) -> Result<String, FetchError> {
    if !supported(link) {
        return Err(FetchError(
            "--graph requires an HTTPS SharePoint or OneDrive for Business sharing link.".into(),
        ));
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(link);
    Ok(format!(
        "{}/v1.0/shares/u!{encoded}/driveItem",
        base.trim_end_matches('/')
    ))
}

pub(super) fn resolve(att: &ResolvedAttachment) -> Result<File, FetchError> {
    let base = graph_auth::graph_api_base().map_err(|e| FetchError(e.message))?;
    let endpoint = endpoint(&base, &att.url)?;
    let mut token = graph_auth::require_access_token().map_err(|e| FetchError(e.message))?;
    let agent = transport::agent(Duration::from_secs(60));
    let mut retried = false;
    let resp = loop {
        let auth = format!("Bearer {token}");
        let resp = agent
            .get(&endpoint)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .call()
            .map_err(|_| {
                crate::trace::note("download.graph_lookup_failed");
                FetchError("Microsoft Graph request failed. Check your connection and retry.".into())
            })?;
        let status = resp.status().as_u16();
        crate::trace::response("download.graph_response", status);
        if status == 401 && !retried {
            retried = true;
            if let Ok(Some(fresh)) = graph_auth::force_refresh_access_token(&token) {
                token = fresh;
                continue;
            }
        }
        break resp;
    };
    let status = resp.status().as_u16();
    if status == 401 {
        crate::trace::note("download.graph_lookup_failed");
        return Err(FetchError(
            "Microsoft Graph rejected the token (HTTP 401). Run `teams auth login` and retry.".into(),
        ));
    }
    if status == 403 {
        crate::trace::note("download.graph_lookup_failed");
        let detail = parse_graph_error_detail(resp);
        if !graph_auth::has_shared_files_scope() {
            return Err(FetchError(
                "Microsoft Graph denied access to this file (HTTP 403). Your current Graph token is missing \
                 Files.Read.All / Files.ReadWrite.All (required for shared OneDrive/SharePoint files). \
                 Run `teams auth login` once to grant shared-file access and retry."
                    .into(),
            ));
        }
        let suffix = detail.map(|d| format!(" ({d})")).unwrap_or_default();
        return Err(FetchError(format!(
            "Microsoft Graph denied access to this file (HTTP 403){suffix}. Check file permissions or run `teams auth login`."
        )));
    }
    if status == 404 {
        crate::trace::note("download.graph_lookup_failed");
        return Err(FetchError(
            "Microsoft Graph could not find this file (HTTP 404). Try the file's Copy link URL.".into(),
        ));
    }
    if !(200..300).contains(&status) {
        crate::trace::note("download.graph_lookup_failed");
        return Err(FetchError(format!("Microsoft Graph lookup failed (HTTP {status}).")));
    }
    let mut body = Vec::new();
    resp.into_body()
        .into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|_| FetchError("Could not read Microsoft Graph response.".into()))?;
    let file: File = serde_json::from_slice(&body).map_err(|_| {
        FetchError("Graph did not return a downloadable file. Check that the link points to a file.".into())
    })?;
    if file.name.trim().is_empty() || !download_destination_allowed(&file.url) {
        return Err(FetchError(
            "Graph returned an unsupported file or download destination.".into(),
        ));
    }
    crate::trace::note("download.graph_resolved");
    Ok(file)
}
