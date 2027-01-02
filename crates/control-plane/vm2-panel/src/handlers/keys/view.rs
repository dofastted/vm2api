use super::*;

pub fn mask_api_key(key: &str) -> String {
    if js_len(key) <= 12 {
        return format!("{}…", slice_start(key, 4));
    }
    format!("{}…{}", slice_start(key, 8), slice_end(key, 4))
}

fn or_zero(rec: &Value, k: &str) -> Value {
    let v = get(rec, k);
    if truthy(v) {
        v.cloned().unwrap_or(json!(0))
    } else {
        json!(0)
    }
}

pub(super) fn plain_api_key(rec: &Value, data: &PanelData) -> Option<String> {
    if let Some(p) = get(rec, "_plain_key").filter(|v| truthy(Some(v))) {
        return Some(js_string(Some(p)));
    }
    let secret = get(rec, "key_secret");
    if truthy(secret) {
        return match data
            .store
            .secret()
            .maybe_decrypt(secret.and_then(Value::as_str))
        {
            Ok(Some(p)) if !p.is_empty() => Some(p),
            Ok(_) => key_column_plain(rec),
            Err(_) => None,
        };
    }
    key_column_plain(rec)
}

fn key_column_plain(rec: &Value) -> Option<String> {
    let k = get(rec, "key");
    if truthy(k) && !js_string(k).starts_with(HASH_MARKER) {
        Some(js_string(k))
    } else {
        None
    }
}

pub(super) fn public_key_view(rec: &Value, reveal: bool, data: &PanelData) -> Map<String, Value> {
    let key_col = get(rec, "key");
    let has_inline_plain = truthy(get(rec, "_plain_key"))
        || (truthy(key_col) && !js_string(key_col).starts_with(HASH_MARKER));
    let prefix = get(rec, "key_prefix");
    let suffix = get(rec, "key_suffix");
    let mut plain: Option<String> = None;
    let masked;
    let revealable;
    if reveal || has_inline_plain || !truthy(prefix) || !truthy(suffix) {
        plain = plain_api_key(rec, data);
        masked = match &plain {
            Some(p) => mask_api_key(p),
            None => format!(
                "{}…{}",
                if truthy(prefix) {
                    js_string(prefix)
                } else {
                    KEY_PREFIX.to_owned()
                },
                if truthy(suffix) {
                    js_string(suffix)
                } else {
                    "hidden".to_owned()
                }
            ),
        };
        revealable = plain.is_some();
    } else {
        revealable = truthy(get(rec, "key_secret"));
        masked = if revealable {
            format!(
                "{}…{}",
                slice_start(&js_string(prefix), 8),
                js_string(suffix)
            )
        } else {
            format!("{}…{}", js_string(prefix), js_string(suffix))
        };
    }
    let category = match get(rec, "category").and_then(Value::as_str) {
        Some("api") => "api",
        Some("all") => "all",
        _ => "oauth",
    };
    let policy = ks::key_tier_policy_from_record(Some(rec));
    let mut o = Map::new();
    for field in ["access_mode", "platforms"] {
        o.insert(field.into(), rec[field].clone());
    }
    o.insert("id".into(), or_default(rec, "id", Value::Null));
    o.insert("name".into(), or_default(rec, "name", Value::Null));
    o.insert(
        "key".into(),
        json!(match (&plain, reveal) {
            (Some(p), true) => p.clone(),
            _ => masked,
        }),
    );
    o.insert("revealable".into(), json!(revealable));
    o.insert(
        "key_prefix".into(),
        if truthy(prefix) {
            prefix.cloned().unwrap_or(Value::Null)
        } else {
            json!(slice_start(plain.as_deref().unwrap_or(KEY_PREFIX), 10))
        },
    );
    o.insert("status".into(), or_default(rec, "status", Value::Null));
    o.insert("user_id".into(), or_default(rec, "user_id", Value::Null));
    o.insert("group_id".into(), or_default(rec, "group_id", Value::Null));
    o.insert(
        "max_concurrency".into(),
        or_default(rec, "max_concurrency", Value::Null),
    );
    o.insert(
        "quota_requests".into(),
        or_default(rec, "quota_requests", Value::Null),
    );
    o.insert(
        "quota_used".into(),
        or_default(rec, "quota_requests_used", json!(0)),
    );
    o.insert("quota_usd".into(), or_default(rec, "quota", json!(0)));
    o.insert(
        "quota_usd_used".into(),
        or_default(rec, "quota_used", json!(0)),
    );
    for k in [
        "rate_limit_5h",
        "rate_limit_1d",
        "rate_limit_7d",
        "usage_5h",
        "usage_1d",
        "usage_7d",
    ] {
        o.insert(k.into(), or_default(rec, k, json!(0)));
    }
    o.insert("rpm".into(), or_default(rec, "rpm", Value::Null));
    for k in ["expires_at", "created_at", "updated_at", "last_used_at"] {
        o.insert(k.into(), or_default(rec, k, Value::Null));
    }
    for k in ["requests", "tokens_in", "tokens_out"] {
        o.insert(k.into(), or_zero(rec, k));
    }
    o.insert("category".into(), json!(category));
    o.insert(
        "api_endpoint_id".into(),
        if category == "api" || category == "all" {
            or_default(rec, "api_endpoint_id", Value::Null)
        } else {
            Value::Null
        },
    );
    o.insert("permission_tier".into(), json!(policy.permission_tier));
    o.insert("owner_id".into(), json!(policy.owner_id));
    o.insert("allowed_endpoints".into(), json!(policy.allowed_endpoints));
    o.insert(
        "allowed_gemini_envs".into(),
        json!(policy.allowed_gemini_envs),
    );
    for (k, v) in ks::key_scope_from_record(Some(rec)) {
        o.insert(k, v);
    }
    o.insert(
        "allowed_models".into(),
        json!(ks::parse_key_allowed_models(get(rec, "allowed_models"))),
    );
    o.insert(
        "device_id_trust".into(),
        json!(normalize_device_id_trust_view(get(rec, "device_id_trust"))),
    );
    o.insert(
        "key_mode".into(),
        json!(rec["key_mode"].as_str().unwrap_or("standard")),
    );
    if rec["key_mode"] == "image_only" {
        o.insert("image_billing".into(), rec["image_billing"].clone());
    }
    o
}

fn normalize_device_id_trust_view(v: Option<&Value>) -> &'static str {
    match v.and_then(Value::as_str).map(|s| s.trim()) {
        Some(s) if s.eq_ignore_ascii_case("untrusted") => "untrusted",
        _ => "trusted",
    }
}
