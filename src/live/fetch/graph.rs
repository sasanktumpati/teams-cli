use super::{FetchError, ResolvedAttachment, is_sharepoint};
use crate::paths::{self, CommandTimeoutError};
use base64::Engine;
use serde::Deserialize;
use std::process::Command;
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

#[derive(Deserialize)]
pub(super) struct File {
    pub name: String,
    pub size: u64,
    #[serde(rename = "@microsoft.graph.downloadUrl")]
    pub url: String,
}

fn endpoint(link: &str) -> Result<String, FetchError> {
    if !supported(link) {
        return Err(FetchError(
            "--graph requires an HTTPS SharePoint or OneDrive for Business sharing link.".into(),
        ));
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(link);
    Ok(format!("https://graph.microsoft.com/v1.0/shares/u!{encoded}/driveItem"))
}

pub(super) fn resolve(att: &ResolvedAttachment) -> Result<File, FetchError> {
    let endpoint = endpoint(&att.url)?;
    let mut az = Command::new("az");
    az.args([
        "rest",
        "--method",
        "get",
        "--url",
        &endpoint,
        "--output",
        "json",
        "--only-show-errors",
    ])
    .env("AZURE_CORE_COLLECT_TELEMETRY", "no")
    .env("AZURE_LOGGING_ENABLE_LOG_FILE", "no");
    let result = paths::run_command_with_timeout(&mut az, Duration::from_secs(60)).map_err(|e| {
        FetchError(match e {
            CommandTimeoutError::TimedOut => "Azure CLI timed out resolving the SharePoint file.".into(),
            CommandTimeoutError::Io(_) => "Could not start `az`. Install Azure CLI to use --graph.".into(),
        })
    })?;
    if !result.status.success() {
        crate::trace::note("download.graph_lookup_failed");
        return Err(FetchError(
            "Microsoft Graph could not resolve the file. Check `az login` for the correct account, \
             Graph permissions and the original SharePoint sharing link."
                .into(),
        ));
    }
    let file: File = serde_json::from_slice(&result.stdout).map_err(|_| {
        FetchError("Graph did not return a downloadable file. Check that the link points to a file.".into())
    })?;
    if file.name.trim().is_empty() || !supported(&file.url) {
        return Err(FetchError(
            "Graph returned an unsupported file or download destination.".into(),
        ));
    }
    crate::trace::note("download.graph_resolved");
    Ok(file)
}
