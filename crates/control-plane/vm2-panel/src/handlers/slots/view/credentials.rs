use super::*;

fn expires_at_to_ms_panel(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::String(s)) if s.is_empty() => 0.0,
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.is_finite() {
                if f < 10_000_000_000.0 { f * 1000.0 } else { f }
            } else {
                0.0
            }
        }
        Some(other) => {
            let s = trim(&string(Some(other))).to_owned();
            if s.is_empty() {
                return 0.0;
            }
            let numeric = {
                let mut parts = s.splitn(2, '.');
                let a = parts.next().unwrap_or("");
                !a.is_empty()
                    && a.bytes().all(|b| b.is_ascii_digit())
                    && parts
                        .next()
                        .is_none_or(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()))
            };
            if numeric {
                let n = super::js::str_to_number(&s);
                if !n.is_finite() || n <= 0.0 {
                    return 0.0;
                }
                return if n < 10_000_000_000.0 { n * 1000.0 } else { n };
            }
            super::js::date_parse(&s).unwrap_or(0.0)
        }
    }
}

pub(super) fn normalize_panel_expires_at(a: Option<&Value>, b: Option<&Value>) -> Value {
    let best = expires_at_to_ms_panel(a).max(expires_at_to_ms_panel(b));
    if best != 0.0 { num(best) } else { Value::Null }
}

fn health_usable(h: Option<&Value>) -> bool {
    truthy(h)
        && !truthy(at(h, "transportError"))
        && at(h, "code").and_then(Value::as_str) != Some("worker_unavailable")
        && (truthy(at(h, "credential")) || at(h, "ok") == Some(&Value::Bool(true)))
}

pub fn public_live_credential(health: Option<&Value>, file: Option<&Value>, now: f64) -> Value {
    let usable = health_usable(health);
    let empty = json!({});
    let cred = if usable {
        at(health, "credential")
            .filter(|c| truthy(Some(c)))
            .unwrap_or(&empty)
    } else {
        &empty
    };
    let file_ms = super::availability::expires_at_to_ms_num(at(file, "expires_at"));
    let health_ms = super::availability::expires_at_to_ms_num(cred.get("expires_at"));
    let exp = file_ms.max(health_ms);
    let has_access = truthy(cred.get("has_access")) || truthy(at(file, "has_access"));
    let has_refresh = truthy(cred.get("has_refresh")) || truthy(at(file, "has_refresh"));
    let ttl = if exp != 0.0 {
        num(super::js::round((exp - now) / 1000.0))
    } else {
        let t = number(cred.get("ttl_seconds"));
        if t.is_finite() { num(t) } else { Value::Null }
    };
    let needs_refresh = if exp != 0.0 {
        exp - now <= 300_000.0
    } else {
        truthy(cred.get("needs_refresh"))
    };
    let state = if has_refresh && !has_access {
        "refreshable"
    } else if exp != 0.0 && exp <= now {
        if has_refresh {
            "expired_refreshable"
        } else {
            "expired"
        }
    } else if needs_refresh && has_access {
        "refresh_window"
    } else if has_access {
        "fresh"
    } else {
        "missing"
    };
    let mut last_error = if usable {
        let e = at(health, "error");
        let from_err = match e {
            Some(Value::String(_)) => e.cloned(),
            _ => at(e, "message").cloned(),
        };
        or(&[at(health, "last_error"), from_err.as_ref()])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut last_error_class = if usable {
        or_null(&[at(health, "last_error_class")])
    } else {
        Value::Null
    };
    if state == "fresh"
        && super::availability::CREDENTIAL_REFRESH_FAIL
            .is_match(&string_or_empty(Some(&last_error)))
    {
        last_error = Value::Null;
        last_error_class = Value::Null;
    }
    let source = if usable && health_ms >= file_ms {
        json!("worker-health")
    } else if truthy(file) {
        json!("slot-credentials")
    } else {
        Value::Null
    };
    json!({
        "has_access": has_access,
        "has_refresh": has_refresh,
        "needs_refresh": needs_refresh,
        "credential_state": state,
        "expires_at": if exp != 0.0 { num(exp) } else { Value::Null },
        "ttl_seconds": ttl,
        "generation": or_null(&[cred.get("generation"), at(file, "generation")]),
        "last_error_class": last_error_class,
        "last_error": last_error,
        "source": source,
        "observed_at": num(now),
    })
}

pub(super) fn live_credential(i: &ListInputs, vid: &str, now: f64) -> Option<Value> {
    let health = i
        .live_health
        .get(vid)
        .cloned()
        .unwrap_or_else(|| json!({ "ok": false, "code": "worker_unavailable" }));
    let file = i.credential_files.get(vid);
    let live = public_live_credential(Some(&health), file, now);
    if !truthy(live.get("has_access"))
        && !truthy(live.get("has_refresh"))
        && !truthy(live.get("expires_at"))
    {
        return None;
    }
    Some(live)
}
