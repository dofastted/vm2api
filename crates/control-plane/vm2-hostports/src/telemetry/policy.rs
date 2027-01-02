use super::transport::{sanitize_telemetry_error, sanitize_telemetry_iso};
use super::{Map, Path, TelemetryApplyFn, Value, json, uds_telemetry_apply};
use vm2_panel::handlers::slots::process_status::APPLY_SCOPES;

fn clean_upstream_telemetry_field(value: Option<&Value>, max_len: usize) -> String {
    let Some(Value::String(s)) = value else {
        return String::new();
    };
    let mut out = String::new();
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(ch);
        }
    }
    let units: Vec<u16> = out.trim().encode_utf16().take(max_len).collect();
    String::from_utf16_lossy(&units)
}

fn format_telemetry_error_message(summary: &str, reason: &str, upstream_message: &str) -> String {
    let detail = if !reason.is_empty() && !upstream_message.is_empty() {
        if upstream_message.contains(reason) {
            upstream_message.to_owned()
        } else {
            format!("{reason}: {upstream_message}")
        }
    } else if !reason.is_empty() {
        reason.to_owned()
    } else {
        upstream_message.to_owned()
    };
    if detail.is_empty() {
        summary.to_owned()
    } else {
        format!("{summary} ({detail})")
    }
}

fn crag_telemetry_error_summary(code: &str) -> Option<&'static str> {
    match code {
        "telemetry_policy_not_published" => Some("CRAG 未读到已发布的槽内设置"),
        "telemetry_native_settings_blocked" => Some("Claude Code 槽内设置或 OS 特征阻止开启遥测"),
        "telemetry_restart_required" => Some("槽内设置已发布；需排空并重启 CRAG 内核"),
        "telemetry_audit_unavailable" => Some("CRAG 无法清理遥测上传回执"),
        _ => None,
    }
}

fn is_telemetry_error_code(code: &str) -> bool {
    code.strip_prefix("telemetry_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 64
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

pub async fn verify_crag_telemetry_policy(
    project_root: &Path,
    vm: &Value,
    enabled: bool,
    timeout_ms: u64,
    apply_fn: Option<&TelemetryApplyFn>,
) -> Value {
    let mut req_body = Map::new();
    req_body.insert("enabled".into(), Value::Bool(enabled));
    let req_val = Value::Object(req_body);
    let (status, body) = match apply_fn {
        Some(f) => f(project_root.to_path_buf(), vm.clone(), req_val, timeout_ms).await,
        None => uds_telemetry_apply(project_root, vm, &req_val, timeout_ms).await,
    };

    let scope_ok = body
        .get("scope")
        .and_then(Value::as_str)
        .is_some_and(|s| APPLY_SCOPES.contains(&s));
    if status == 200
        && body.get("ok") == Some(&Value::Bool(true))
        && body.get("applied") == Some(&Value::Bool(true))
        && body.get("enabled") == Some(&Value::Bool(enabled))
        && scope_ok
        && matches!(body.get("upload_confirmed"), Some(Value::Bool(_)))
    {
        let upload_confirmed = enabled && body.get("upload_confirmed") == Some(&Value::Bool(true));
        let last_upload_at = sanitize_telemetry_iso(body.get("last_upload_at"));
        let last_error = if enabled {
            sanitize_telemetry_error(body.get("last_error"))
        } else {
            None
        };
        let audit_write_error = sanitize_telemetry_error(body.get("audit_write_error"));
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("applied".into(), Value::Bool(true));
        out.insert("action".into(), json!("applied"));
        out.insert("enabled".into(), Value::Bool(enabled));
        out.insert(
            "scope".into(),
            body.get("scope").cloned().unwrap_or(Value::Null),
        );
        out.insert("upload_confirmed".into(), Value::Bool(upload_confirmed));
        if let Some(ts) = last_upload_at {
            out.insert("last_upload_at".into(), Value::String(ts));
        }
        if let Some(e) = last_error {
            out.insert("last_error".into(), Value::String(e));
        }
        if let Some(e) = audit_write_error {
            out.insert("audit_write_error".into(), Value::String(e));
        }
        return Value::Object(out);
    }

    let err_obj = body.get("error");
    let code = err_obj
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reason = clean_upstream_telemetry_field(err_obj.and_then(|e| e.get("reason")), 120);
    let upstream_message =
        clean_upstream_telemetry_field(err_obj.and_then(|e| e.get("message")), 300);

    let (out_code, error_msg) = if status == 409 {
        if let Some(summary) = crag_telemetry_error_summary(code) {
            (
                code.to_owned(),
                format_telemetry_error_message(summary, &reason, &upstream_message),
            )
        } else if is_telemetry_error_code(code) {
            (
                code.to_owned(),
                format_telemetry_error_message("CRAG 拒绝应用遥测策略", &reason, &upstream_message),
            )
        } else {
            (
                "telemetry_observation_unavailable".to_owned(),
                format_telemetry_error_message(
                    "CRAG 未确认原生遥测启动策略",
                    &reason,
                    &upstream_message,
                ),
            )
        }
    } else {
        (
            "telemetry_observation_unavailable".to_owned(),
            format_telemetry_error_message(
                "CRAG 未确认原生遥测启动策略",
                &reason,
                &upstream_message,
            ),
        )
    };
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(false));
    out.insert("code".into(), Value::String(out_code));
    out.insert("error".into(), Value::String(error_msg));
    if !reason.is_empty() {
        out.insert("reason".into(), Value::String(reason));
    }
    if !upstream_message.is_empty() {
        out.insert("upstream_message".into(), Value::String(upstream_message));
    }
    Value::Object(out)
}
