use crate::ingest::render;
use crate::live::clients::presence as presence_client;
use crate::live::error::LiveError;
use crate::live::policy::{self, Action, Principal};
use crate::live::service::{ArchiveSource, LiveService, resolve_scope};
use crate::query::resolve::{self, Strictness};
use crate::timeutil;
use jiff::Timestamp;
use serde_json::{Value, json};
use std::collections::HashMap;

fn normalize_availability(raw: &str) -> Result<Option<(&'static str, &'static str)>, LiveError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "available" | "online" => Ok(Some(("Available", "Available"))),
        "busy" => Ok(Some(("Busy", "Busy"))),
        "dnd" | "donotdisturb" | "do-not-disturb" => Ok(Some(("DoNotDisturb", "DoNotDisturb"))),
        "brb" | "berightback" | "be-right-back" => Ok(Some(("BeRightBack", "BeRightBack"))),
        "away" => Ok(Some(("Away", "Away"))),
        "offline" | "appearoffline" | "appear-offline" => Ok(Some(("Offline", "OffWork"))),
        "reset" => Ok(None),
        other => Err(LiveError::bad(format!(
            "Invalid availability '{other}'. Use one of: available, busy, dnd, brb, away, offline, reset."
        ))),
    }
}

fn normalize_work_location(raw: &str) -> Result<(u8, &'static str), LiveError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "office" | "in-office" => Ok((1, "Office")),
        "remote" | "wfh" | "home" => Ok((2, "Remote")),
        "time-off" | "timeoff" | "ooo" | "out-of-office" => Ok((3, "TimeOff")),
        "clear" | "none" | "unknown" | "reset" => Ok((0, "Unknown")),
        other => Err(LiveError::bad(format!(
            "Invalid work location '{other}'. Use one of: office, remote, time-off, clear."
        ))),
    }
}

pub const MAX_PRESENCE_PEOPLE: usize = 50;

#[derive(Debug, Clone, Default)]
pub struct OutOfOfficeRequest {
    pub message: Option<String>,
    pub external_message: Option<String>,
    pub external_audience: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub expires: Option<String>,
    pub clear: bool,
    pub dry_run: bool,
}

fn normalize_external_audience(raw: Option<&str>) -> Result<&'static str, LiveError> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("all") => Ok("all"),
        Some("contacts-only" | "contactsonly" | "contacts") => Ok("contactsOnly"),
        Some("none") => Ok("none"),
        Some(other) => Err(LiveError::bad(format!(
            "Invalid external audience '{other}'. Use one of: all, contacts-only, none."
        ))),
    }
}

fn parse_expiry_iso(raw: Option<&str>) -> Result<Option<String>, LiveError> {
    let Some(spec) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(ms) = timeutil::parse_expiry(Some(spec)).map_err(LiveError::bad)? else {
        return Ok(None);
    };
    let ts = Timestamp::from_millisecond(ms).map_err(|e| LiveError::bad(e.to_string()))?;
    Ok(Some(ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
}

fn parse_ooo_start_ms(raw: &str) -> Result<i64, LiveError> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("now") {
        return Ok(timeutil::now_ms());
    }
    if let Ok(Some(ms)) = timeutil::parse_expiry(Some(trimmed)) {
        return Ok(ms);
    }
    timeutil::parse_when(Some(trimmed), false)
        .map_err(LiveError::bad)?
        .ok_or_else(|| LiveError::bad(format!("Invalid out-of-office start time '{trimmed}'.")))
}

fn format_utc_iso(ms: i64) -> Result<String, LiveError> {
    let ts = Timestamp::from_millisecond(ms).map_err(|e| LiveError::bad(e.to_string()))?;
    Ok(ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn format_graph_utc(ms: i64) -> Result<String, LiveError> {
    let ts = Timestamp::from_millisecond(ms).map_err(|e| LiveError::bad(e.to_string()))?;
    Ok(ts.strftime("%Y-%m-%dT%H:%M:%S").to_string())
}

fn is_sentinel_expiry(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| s.starts_with("9999-") || s.starts_with("0001-") || s.is_empty())
}

fn extract_status_message(raw: &Value) -> Value {
    let Some(sm) = raw.get("statusMessage").and_then(Value::as_object) else {
        return Value::Null;
    };
    let msg = sm
        .get("message")
        .and_then(|m| m.as_str().or_else(|| m.get("content").and_then(Value::as_str)))
        .map(str::trim)
        .unwrap_or("");
    if msg.is_empty() {
        return Value::Null;
    }
    let exp = sm
        .get("expiry")
        .and_then(Value::as_str)
        .filter(|s| !is_sentinel_expiry(Some(s)));
    json!({
        "message": msg,
        "expiry": exp,
    })
}

fn extract_work_location(raw: &Value) -> Value {
    let Some(wl) = raw.get("workLocation").and_then(Value::as_object) else {
        return Value::Null;
    };
    let loc = wl.get("location").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if loc.is_empty() || loc.eq_ignore_ascii_case("unknown") {
        return Value::Null;
    }
    let exp = wl
        .get("expiry")
        .and_then(Value::as_str)
        .filter(|s| !is_sentinel_expiry(Some(s)));
    json!({
        "location": loc,
        "expiry": exp,
    })
}

fn extract_forced_availability(raw: &Value) -> Value {
    let Some(fa) = raw.get("forcedAvailability").and_then(Value::as_object) else {
        return Value::Null;
    };
    let avail = fa.get("availability").and_then(Value::as_str).unwrap_or("");
    if avail.is_empty() {
        return Value::Null;
    }
    let exp = fa
        .get("expiry")
        .and_then(Value::as_str)
        .filter(|s| !is_sentinel_expiry(Some(s)));
    json!({
        "availability": avail,
        "activity": fa.get("activity").and_then(Value::as_str),
        "expiry": exp,
    })
}

fn strip_reply_html(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    render::html_to_text(s, &HashMap::new()).trim().to_string()
}

fn normalize_graph_dt(v: Option<&Value>) -> Value {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Value::Null;
    };
    let dt = obj.get("dateTime").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if dt.is_empty() {
        return Value::Null;
    }
    json!({
        "dateTime": dt,
        "timeZone": obj.get("timeZone").and_then(Value::as_str).unwrap_or("UTC"),
    })
}

fn format_ooo_setting(setting: &Value) -> Value {
    let status = setting.get("status").and_then(Value::as_str).unwrap_or("disabled");
    let external_audience = setting
        .get("externalAudience")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let internal_raw = setting
        .get("internalReplyMessage")
        .and_then(Value::as_str)
        .unwrap_or("");
    let external_raw = setting
        .get("externalReplyMessage")
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "ok": true,
        "status": status,
        "enabled": status != "disabled",
        "externalAudience": external_audience,
        "internalMessage": strip_reply_html(Some(internal_raw)),
        "externalMessage": strip_reply_html(Some(external_raw)),
        "internalReplyMessage": internal_raw,
        "externalReplyMessage": external_raw,
        "scheduledStartDateTime": normalize_graph_dt(setting.get("scheduledStartDateTime")),
        "scheduledEndDateTime": normalize_graph_dt(setting.get("scheduledEndDateTime")),
        "raw": setting,
    })
}

impl LiveService {
    pub fn get_presence(
        &self,
        archive: ArchiveSource<'_>,
        principal: &Principal,
        people: &[String],
    ) -> Result<Value, LiveError> {
        policy::authorize(principal, Action::GetPresence, None, self.daemon_writes_enabled)?;
        if people.len() > MAX_PRESENCE_PEOPLE {
            return Err(LiveError::bad(format!(
                "Too many people requested ({}; max {MAX_PRESENCE_PEOPLE}).",
                people.len()
            )));
        }

        if people.is_empty() {
            let tok = self.session.bearer_token()?;
            let raw = self.track_upstream(presence_client::get_my_presence(&self.transport, &tok))?;
            let is_ooo = raw
                .get("calendarData")
                .and_then(|c| c.get("isOutOfOffice"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return Ok(json!({
                "ok": true,
                "self": true,
                "availability": raw.get("availability").and_then(Value::as_str).unwrap_or("Unknown"),
                "activity": raw.get("activity").and_then(Value::as_str).unwrap_or("Unknown"),
                "isOutOfOffice": is_ooo,
                "statusMessage": extract_status_message(&raw),
                "workLocation": extract_work_location(&raw),
                "forcedAvailability": extract_forced_availability(&raw),
                "lastActiveTime": raw.get("lastActiveTime"),
                "deviceType": raw.get("deviceType"),
                "raw": raw,
            }));
        }

        let scope = resolve_scope(principal);
        let resolved = archive.with_conn(|conn| {
            let mut list = Vec::with_capacity(people.len());
            for q in people {
                let (p, _) = resolve::resolve_person_scoped(conn, q, Strictness::Strict, scope)?;
                list.push(p);
            }
            Ok(list)
        })?;
        let tok = self.session.bearer_token()?;
        let mris: Vec<String> = resolved.iter().map(|p| p.mri.clone()).collect();
        let raw = self.track_upstream(presence_client::get_users_presence(&self.transport, &tok, &mris))?;
        let items: Vec<Value> = raw
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| {
                let mri = entry.get("mri").and_then(Value::as_str).unwrap_or("");
                let name = resolved
                    .iter()
                    .find(|p| crate::identity::same_person(Some(&p.mri), Some(mri)))
                    .map(|p| p.name.as_str())
                    .unwrap_or(mri);
                let pres = entry.get("presence").unwrap_or(&entry);
                json!({
                    "mri": mri,
                    "name": name,
                    "availability": pres.get("availability").and_then(Value::as_str).unwrap_or("Unknown"),
                    "activity": pres.get("activity").and_then(Value::as_str).unwrap_or("Unknown"),
                    "statusMessage": pres.get("statusMessage"),
                })
            })
            .collect();

        Ok(json!({
            "ok": true,
            "self": false,
            "presence": items,
        }))
    }

    pub fn set_presence(
        &self,
        principal: &Principal,
        availability: &str,
        expires: Option<&str>,
        dry_run: bool,
    ) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::SetPresence, None)?;
        let mapped = normalize_availability(availability)?;
        let expiry_iso = parse_expiry_iso(expires)?;
        let auth_check = policy::authorize(principal, Action::SetPresence, None, self.daemon_writes_enabled);

        if dry_run {
            return Ok(json!({
                "ok": true,
                "dryRun": true,
                "applied": false,
                "availability": mapped.map(|(a, _)| a).unwrap_or("Reset"),
                "expiresAt": expiry_iso,
            }));
        }

        auth_check?;
        self.check_write_rate_limit(principal, Action::SetPresence)?;

        let tok = self.session.bearer_token()?;
        let status = self.track_upstream(match mapped {
            Some((avail, act)) => {
                presence_client::set_availability(&self.transport, &tok, avail, act, expiry_iso.as_deref())
            }
            None => presence_client::reset_availability(&self.transport, &tok),
        })?;
        policy::append_audit_entry(principal, Action::SetPresence, None, None, None);

        Ok(json!({
            "ok": true,
            "dryRun": false,
            "applied": true,
            "status": status,
            "availability": mapped.map(|(a, _)| a).unwrap_or("Reset"),
            "expiresAt": expiry_iso,
        }))
    }

    pub fn set_status_message(
        &self,
        principal: &Principal,
        message: Option<&str>,
        clear: bool,
        expires: Option<&str>,
        dry_run: bool,
    ) -> Result<Value, LiveError> {
        let text = if clear { "" } else { message.unwrap_or("").trim() };
        if !clear && text.is_empty() {
            return Err(LiveError::bad(
                "Status message text cannot be empty (use --clear / clear: true to clear).",
            ));
        }
        let expiry_iso = if clear {
            Some("1970-01-01T00:00:00.000Z".to_string())
        } else {
            parse_expiry_iso(expires)?
        };
        let action = if clear {
            Action::ClearStatusMessage
        } else {
            Action::SetStatusMessage
        };
        policy::authorize_principal(principal, action, None)?;
        let auth_check = policy::authorize(principal, action, None, self.daemon_writes_enabled);

        if dry_run {
            return Ok(json!({
                "ok": true,
                "dryRun": true,
                "applied": false,
                "cleared": clear,
                "message": text,
                "expiresAt": expiry_iso,
            }));
        }

        auth_check?;
        self.check_write_rate_limit(principal, action)?;

        let tok = self.session.bearer_token()?;
        let status = self.track_upstream(presence_client::publish_status_message(
            &self.transport,
            &tok,
            text,
            expiry_iso.as_deref(),
        ))?;
        let hash = (!clear).then(|| policy::content_sha256_hex(text));
        policy::append_audit_entry(principal, action, None, None, hash.as_deref());

        Ok(json!({
            "ok": true,
            "dryRun": false,
            "applied": true,
            "status": status,
            "cleared": clear,
            "message": text,
            "expiresAt": expiry_iso,
        }))
    }

    pub fn set_work_location(
        &self,
        principal: &Principal,
        location: &str,
        expires: Option<&str>,
        dry_run: bool,
    ) -> Result<Value, LiveError> {
        policy::authorize_principal(principal, Action::SetWorkLocation, None)?;
        let (code, label) = normalize_work_location(location)?;
        let expiry_iso = if code == 0 { None } else { parse_expiry_iso(expires)? };
        let auth_check = policy::authorize(principal, Action::SetWorkLocation, None, self.daemon_writes_enabled);

        if dry_run {
            return Ok(json!({
                "ok": true,
                "dryRun": true,
                "applied": false,
                "location": label,
                "expiresAt": expiry_iso,
            }));
        }

        auth_check?;
        self.check_write_rate_limit(principal, Action::SetWorkLocation)?;

        let tok = self.session.bearer_token()?;
        let status = self.track_upstream(presence_client::set_work_location(
            &self.transport,
            &tok,
            code,
            expiry_iso.as_deref(),
        ))?;
        policy::append_audit_entry(principal, Action::SetWorkLocation, None, None, None);

        Ok(json!({
            "ok": true,
            "dryRun": false,
            "applied": true,
            "status": status,
            "location": label,
            "expiresAt": expiry_iso,
        }))
    }

    pub fn get_out_of_office(&self, principal: &Principal) -> Result<Value, LiveError> {
        policy::authorize(principal, Action::GetOutOfOffice, None, self.daemon_writes_enabled)?;
        let raw = self.track_upstream(presence_client::get_automatic_replies(&self.transport))?;
        Ok(format_ooo_setting(&raw))
    }

    pub fn set_out_of_office(&self, principal: &Principal, req: OutOfOfficeRequest) -> Result<Value, LiveError> {
        let action = if req.clear {
            Action::ClearOutOfOffice
        } else {
            Action::SetOutOfOffice
        };
        policy::authorize_principal(principal, action, None)?;
        let auth_check = policy::authorize(principal, action, None, self.daemon_writes_enabled);

        if req.clear {
            if req.dry_run {
                return Ok(json!({
                    "ok": true,
                    "dryRun": true,
                    "applied": false,
                    "cleared": true,
                    "status": "disabled",
                }));
            }
            auth_check?;
            self.check_write_rate_limit(principal, action)?;
            let payload = json!({ "status": "disabled" });
            let (http_status, raw) =
                self.track_upstream(presence_client::set_automatic_replies(&self.transport, &payload))?;
            policy::append_audit_entry(principal, action, None, None, None);
            let setting = raw.get("automaticRepliesSetting").unwrap_or(&raw);
            return Ok(json!({
                "ok": true,
                "dryRun": false,
                "applied": true,
                "cleared": true,
                "httpStatus": http_status,
                "status": setting.get("status").and_then(Value::as_str).unwrap_or("disabled"),
                "raw": setting,
            }));
        }

        let internal_msg = req.message.as_deref().map(str::trim).unwrap_or("");
        if internal_msg.is_empty() {
            return Err(LiveError::bad(
                "Out-of-office message cannot be empty (use `teams presence ooo off` / clear: true to disable).",
            ));
        }
        let audience = normalize_external_audience(req.external_audience.as_deref())?;
        let external_input = req.external_message.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if audience == "none" && external_input.is_some() {
            return Err(LiveError::bad(
                "Cannot specify an external message when externalAudience is 'none'.",
            ));
        }
        let external_msg = if audience == "none" {
            ""
        } else {
            external_input.unwrap_or(internal_msg)
        };

        let start_spec = req.start.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let end_spec = req.end.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let for_spec = req.expires.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if end_spec.is_some() && for_spec.is_some() {
            return Err(LiveError::bad("Specify either --end or --for, not both."));
        }
        let target_end = end_spec.or(for_spec);
        if start_spec.is_some() && target_end.is_none() {
            return Err(LiveError::bad(
                "Scheduled out-of-office requires --end or --for when --start is specified.",
            ));
        }

        let (ooo_status, scheduled_start, scheduled_end, mut setting) = if let Some(end_raw) = target_end {
            let end_ms = timeutil::parse_expiry(Some(end_raw))
                .map_err(LiveError::bad)?
                .ok_or_else(|| LiveError::bad("Scheduled out-of-office end time cannot be 'never'."))?;
            let start_ms = match start_spec {
                Some(s) => parse_ooo_start_ms(s)?,
                None => timeutil::now_ms(),
            };
            if start_ms >= end_ms {
                return Err(LiveError::bad(
                    "Out-of-office start time must be earlier than end time.",
                ));
            }
            let start_iso = format_utc_iso(start_ms)?;
            let end_iso = format_utc_iso(end_ms)?;
            let body = json!({
                "status": "scheduled",
                "externalAudience": audience,
                "internalReplyMessage": internal_msg,
                "externalReplyMessage": external_msg,
                "scheduledStartDateTime": {
                    "dateTime": format_graph_utc(start_ms)?,
                    "timeZone": "UTC",
                },
                "scheduledEndDateTime": {
                    "dateTime": format_graph_utc(end_ms)?,
                    "timeZone": "UTC",
                },
            });
            ("scheduled", Some(start_iso), Some(end_iso), body)
        } else {
            let body = json!({
                "status": "alwaysEnabled",
                "externalAudience": audience,
                "internalReplyMessage": internal_msg,
                "externalReplyMessage": external_msg,
            });
            ("alwaysEnabled", None, None, body)
        };

        if audience == "none"
            && let Some(obj) = setting.as_object_mut()
        {
            obj.remove("externalReplyMessage");
        }

        if req.dry_run {
            return Ok(json!({
                "ok": true,
                "dryRun": true,
                "applied": false,
                "cleared": false,
                "status": ooo_status,
                "externalAudience": audience,
                "internalMessage": internal_msg,
                "externalMessage": external_msg,
                "scheduledStart": scheduled_start,
                "scheduledEnd": scheduled_end,
            }));
        }

        auth_check?;
        self.check_write_rate_limit(principal, action)?;
        let (http_status, raw) =
            self.track_upstream(presence_client::set_automatic_replies(&self.transport, &setting))?;
        let hash = policy::content_sha256_hex(internal_msg);
        policy::append_audit_entry(principal, action, None, None, Some(&hash));
        let applied_setting = raw.get("automaticRepliesSetting").unwrap_or(&raw);
        Ok(json!({
            "ok": true,
            "dryRun": false,
            "applied": true,
            "cleared": false,
            "httpStatus": http_status,
            "status": applied_setting.get("status").and_then(Value::as_str).unwrap_or(ooo_status),
            "externalAudience": applied_setting.get("externalAudience").and_then(Value::as_str).unwrap_or(audience),
            "internalMessage": internal_msg,
            "externalMessage": external_msg,
            "scheduledStart": scheduled_start,
            "scheduledEnd": scheduled_end,
            "raw": applied_setting,
        }))
    }
}
