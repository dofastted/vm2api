//! Pure parts of `admin/crag-shop.mjs`: routing, `sameOriginPost`, buyer identity, request
//! validation (`purchaseInput` / `createInput`), the order projection (`view`), catalog hashing and
//! ETag matching, and the activation-failure sanitizers.

use super::repo::OrderRow;
use super::supplier::{
    ORDER_STATES, ShopError, is_amount, is_payment_method, is_quantity, is_reference_order_id,
    is_sku,
};
use crate::js;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const ROOT: &str = "/api/panel/crag-shop";
pub const GEMINI_ROOT: &str = "/api/panel/gemini/crag-shop";
pub const DEVICE_ROOT: &str = "/api/panel/crag-shop/device";

pub fn is_crag_shop_path(p: &str) -> bool {
    p == ROOT || p.starts_with(&format!("{ROOT}/"))
}
pub fn is_gemini_crag_shop_path(p: &str) -> bool {
    p == GEMINI_ROOT || p.starts_with(&format!("{GEMINI_ROOT}/"))
}
pub fn is_crag_device_shop_path(p: &str) -> bool {
    p.starts_with(&format!("{DEVICE_ROOT}/"))
}

/// `ORDER_PATH` / `GEMINI_ORDER_PATH` match → (order id, action).
pub fn match_order_path(path: &str, gemini: bool) -> Option<(String, Option<String>)> {
    let rest = if gemini {
        path.strip_prefix("/api/panel/gemini/crag-shop/orders/")?
    } else if let Some(r) = path.strip_prefix("/api/panel/crag-shop/device/orders/") {
        r
    } else {
        path.strip_prefix("/api/panel/crag-shop/orders/")?
    };
    let (id, action) = match rest.split_once('/') {
        Some((id, a)) => (id, Some(a)),
        None => (rest, None),
    };
    if id.is_empty() {
        return None;
    }
    let allowed: &[&str] = if gemini {
        &[
            "claim",
            "resume",
            "cancel",
            "apply-renewal",
            "retry-activation",
        ]
    } else {
        &[
            "claim",
            "resume",
            "cancel",
            "apply",
            "apply-renewal",
            "retry-activation",
            "recover",
        ]
    };
    match action {
        None => Some((id.to_string(), None)),
        Some(a) if allowed.contains(&a) => Some((id.to_string(), Some(a.to_string()))),
        _ => None,
    }
}

/// `geminiCragShopRoute(method, pathname)`.
pub fn gemini_crag_shop_route(method: &str, path: &str) -> Option<&'static str> {
    if method == "GET" && path == format!("{GEMINI_ROOT}/plans") {
        return Some("plans");
    }
    if method == "GET" && path == format!("{GEMINI_ROOT}/access-pass") {
        return Some("access-pass");
    }
    if method == "POST" && path == format!("{GEMINI_ROOT}/quote") {
        return Some("quote");
    }
    if path == format!("{GEMINI_ROOT}/orders") {
        return match method {
            "GET" => Some("list"),
            "POST" => Some("create"),
            _ => None,
        };
    }
    let (_, action) = match_order_path(path, true)?;
    match action {
        Some(a) => (method == "POST").then(|| static_action(&a)).flatten(),
        None => (method == "GET").then_some("status"),
    }
}

fn static_action(a: &str) -> Option<&'static str> {
    Some(match a {
        "claim" => "claim",
        "resume" => "resume",
        "cancel" => "cancel",
        "apply" => "apply",
        "apply-renewal" => "apply-renewal",
        "retry-activation" => "retry-activation",
        "recover" => "recover",
        _ => return None,
    })
}

/// `cragShopRoute(method, pathname)`.
pub fn crag_shop_route(method: &str, path: &str) -> Option<&'static str> {
    let device = is_crag_device_shop_path(path);
    let root = if device { DEVICE_ROOT } else { ROOT };
    if method == "GET" && path == format!("{root}/plans") {
        return Some("plans");
    }
    if !device && method == "GET" && path == format!("{root}/access-pass") {
        return Some("access-pass");
    }
    if !device && method == "GET" && path == format!("{root}/activation-targets") {
        return Some("activation-targets");
    }
    if !device && method == "GET" && path == format!("{root}/slots") {
        return Some("slots");
    }
    if method == "POST" && path == format!("{root}/quote") {
        return Some("quote");
    }
    if path == format!("{root}/orders") {
        return match method {
            "GET" => Some("list"),
            "POST" => Some("create"),
            _ => None,
        };
    }
    let (_, action) = match_order_path(path, false)?;
    match action {
        Some(a) => {
            if method != "POST" {
                return None;
            }
            let ok = a == "resume"
                || a == "cancel"
                || if device {
                    a == "apply" || a == "recover" || a == "claim"
                } else {
                    a != "apply" && a != "recover"
                };
            if ok { static_action(&a) } else { None }
        }
        None => (method == "GET").then_some("status"),
    }
}

/// The parts of a panel request the shop reads.
#[derive(Clone, Debug, Default)]
pub struct ShopRequest {
    pub method: String,
    /// `url.pathname`.
    pub path: String,
    /// `url.searchParams` (decoded).
    pub query: Vec<(String, String)>,
    /// Lower-case names.
    pub headers: Vec<(String, String)>,
    /// `readRawBody(req, 4096)`; `body_status = Some(413)` when it was too large, `Some(400)` on
    /// a read failure.
    pub body: Vec<u8>,
    pub body_status: Option<u16>,
    /// `req.socket.encrypted`.
    pub encrypted: bool,
    pub api_key_kind: Option<String>,
    pub panel_user: Option<String>,
    pub panel_buyer_owner: Option<String>,
    pub panel_role: Option<String>,
}

impl ShopRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// `panelCookieSecure(req)` (core/security.mjs:1381): `PUBLIC_SCHEME`, then the first
/// `x-forwarded-proto`, then the socket.
pub fn panel_cookie_secure(req: &ShopRequest, public_scheme: Option<&str>) -> bool {
    match public_scheme
        .map(|s| crate::host_id::js_trim(s).to_lowercase())
        .as_deref()
    {
        Some("https") => return true,
        Some("http") => return false,
        _ => {}
    }
    let xf = req
        .header("x-forwarded-proto")
        .and_then(|v| v.split(',').next())
        .map(|v| crate::host_id::js_trim(v).to_lowercase())
        .unwrap_or_default();
    match xf.as_str() {
        "https" => true,
        "http" => false,
        _ => req.encrypted,
    }
}

/// `buyerOwner(req)`.
pub fn buyer_owner(req: &ShopRequest) -> Option<String> {
    if req.api_key_kind.as_deref().is_some_and(|k| !k.is_empty())
        || req.panel_user.as_deref().is_none_or(str::is_empty)
    {
        return None;
    }
    req.panel_buyer_owner.clone().filter(|o| !o.is_empty())
}

/// `sessionBuyerOwner(session, record, configuredAdmin)`.
pub fn session_buyer_owner(
    session_user: &str,
    session_buyer_id: Option<&str>,
    session_configured_admin: bool,
    record: Option<(&str, bool)>,
    configured_admin: (&str, bool),
) -> Option<String> {
    if let Some((id, enabled)) = record {
        if enabled && !id.is_empty() && session_buyer_id == Some(id) {
            return Some(format!("panel:{id}"));
        }
        return None;
    }
    let (admin_user, has_password) = configured_admin;
    if session_configured_admin && has_password && session_user == admin_user {
        return Some(format!("configured-admin:{session_user}"));
    }
    None
}

fn valid_host_header(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'[' | b']' | b'-'))
}

/// WHATWG `new URL(x).origin` (`None` when it throws).
fn url_origin(s: &str) -> Option<String> {
    let u = url::Url::parse(s).ok()?;
    Some(u.origin().ascii_serialization())
}

/// `sameOriginPost(req, publicBaseUrl)`.
pub fn same_origin_post(req: &ShopRequest, public_base_url: Option<&str>) -> bool {
    let origin = req.header("origin");
    let host = req.header("host");
    let site = req.header("sec-fetch-site");
    if site.is_some_and(|s| s != "same-origin") {
        return false;
    }
    let Some(origin) = origin else {
        return site == Some("same-origin");
    };
    let Some(host) = host.filter(|h| valid_host_header(h)) else {
        return false;
    };
    let Ok(from) = url::Url::parse(origin) else {
        return false;
    };
    if from.origin().ascii_serialization() != origin || !matches!(from.scheme(), "http" | "https") {
        return false;
    }
    let scheme = if req.encrypted { "https" } else { "http" };
    let Some(direct) = url_origin(&format!("{scheme}://{host}")) else {
        return false;
    };
    if origin == direct {
        return true;
    }
    let Some(https_host) = url_origin(&format!("https://{host}")) else {
        return false;
    };
    if !req.encrypted && site == Some("same-origin") && origin == https_host {
        return true;
    }
    site == Some("same-origin")
        && public_base_url.is_some_and(|b| !b.is_empty())
        && match public_base_url.and_then(url_origin) {
            Some(o) => origin == o,
            None => false,
        }
}

pub fn failure(status: u16, code: &str, message: &str) -> ShopError {
    ShopError::new(status, code, message)
}
pub fn missing_order() -> ShopError {
    failure(404, "shop_order_not_found", "Order not found")
}
pub fn bad_body() -> ShopError {
    failure(400, "shop_invalid_request", "Invalid CRAG shop request")
}
pub fn unavailable_device() -> ShopError {
    failure(
        503,
        "shop_device_unavailable",
        "Cannot verify the host device for CRAG checkout",
    )
}
pub fn unavailable_storage() -> ShopError {
    failure(
        503,
        "shop_private_storage_unavailable",
        "CRAG shop private storage is unavailable",
    )
}

/// `deviceApplyErrors`.
fn device_apply_error(code: &str) -> Option<(u16, &'static str)> {
    Some(match code {
        "crag_subscription_invalid_redemption_receipt" => (
            409,
            "The local redemption confirmation could not be verified. Ask the administrator to reconcile this order.",
        ),
        "crag_subscription_host_package_changed" => (
            409,
            "The CRAG package changed during redemption. Ask the administrator to recover the original redemption.",
        ),
        "crag_subscription_recovery_unverified" => (
            409,
            "The original redemption result is not confirmed. Ask the administrator to reconcile it.",
        ),
        "crag_subscription_sync_pending" => (
            409,
            "A host redemption is pending. Continue the original redemption from host subscriptions.",
        ),
        "crag_subscription_busy" => (
            409,
            "Another host subscription operation is in progress. Check this order again shortly.",
        ),
        "crag_subscription_authority_unavailable" => (
            503,
            "The authorization service did not confirm the result. Check this order before retrying.",
        ),
        "auth_forbidden" => (
            502,
            "The authorization service rejected this host credential. Ask the administrator to check the request ID.",
        ),
        "host_redeem_conflict" => (
            409,
            "This voucher does not match the host subscription. Ask the administrator to check this order.",
        ),
        "redeem_unavailable" => (
            409,
            "The original voucher could not be redeemed. Check this order with the supplier.",
        ),
        "payload_key_unknown" => (
            409,
            "The authorization service no longer offers the CRAG package key this redemption recorded. Ask the administrator to reconcile this order.",
        ),
        "issuer_mismatch" => (
            409,
            "The CRAG issuer this redemption recorded does not match the authorization service. Ask the administrator to reconcile this order.",
        ),
        _ => return None,
    })
}

/// `deviceApplyFailure(error)`.
pub fn device_apply_failure(e: &crate::CragError) -> Option<ShopError> {
    let (status, msg) = device_apply_error(&e.code)?;
    let mut r = failure(status, &e.code, msg);
    if let Some(id) = e
        .authority_request_id
        .as_deref()
        .filter(|i| crate::authority::is_authority_request_id(i))
    {
        r.authority_request_id = Some(id.to_string());
    }
    Some(r)
}

/// `hostCheckoutError(error)`.
pub fn host_checkout_error(e: &crate::CragError) -> Option<ShopError> {
    match e.code.as_str() {
        "crag_subscription_host_identity_unavailable" => Some(unavailable_device()),
        "crag_subscription_host_identity_changed" => Some(failure(
            409,
            "shop_host_identity_changed",
            "The host device no longer matches the subscription",
        )),
        "crag_subscription_storage_unavailable" => Some(unavailable_storage()),
        _ => None,
    }
}

pub const ACTIVATION_ERROR_RECOVERIES: [&str; 3] = ["not_activated", "host_id_collision", "failed"];
const TERMINAL_ACTIVATION_ERRORS: [&str; 14] = [
    "shop_admin_required",
    "crag_subscription_target_changed",
    "issuer_mismatch",
    "host_redeem_conflict",
    "redeem_unavailable",
    "host_binding_conflict",
    "slot_limit_reached",
    "payload_key_unknown",
    "payload_key_conflict",
    "auth_forbidden",
    "host_subscription_inactive",
    "not_found",
    "request_conflict",
    "invalid_request",
];

pub fn is_terminal_activation_error(code: &str) -> bool {
    TERMINAL_ACTIVATION_ERRORS.contains(&code)
}

fn is_code_shape(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() >= 2
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

/// `isActivationErrorCode(value)`.
pub fn is_activation_error_code(v: &str) -> bool {
    if !is_code_shape(v) {
        return false;
    }
    if TERMINAL_ACTIVATION_ERRORS.contains(&v)
        || v == "renewal_unavailable"
        || v == "host_transfer_cooldown"
    {
        return true;
    }
    for p in [
        "crag_subscription_",
        "crag_slot_",
        "gemini_subscription_",
        "license_",
        "shop_",
    ] {
        if let Some(rest) = v.strip_prefix(p) {
            return !rest.is_empty()
                && rest
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
        }
    }
    false
}

/// `sanitizeActivationFailure(error)` → (code, recovery, request id).
pub fn sanitize_activation_failure(
    code: &str,
    recovery: Option<&str>,
    request_id: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let code = is_activation_error_code(code).then(|| code.to_string());
    let recovery = code
        .as_ref()
        .and(recovery)
        .filter(|r| ACTIVATION_ERROR_RECOVERIES.contains(r))
        .map(str::to_string);
    let rid = request_id
        .filter(|r| crate::authority::is_authority_request_id(r))
        .map(str::to_string);
    (code, recovery, rid)
}

/// `purchaseInput(body, order)` → the purchase object (insertion order as Node builds it).
pub fn purchase_input(
    body: &Map<String, Value>,
    order: bool,
) -> Result<Map<String, Value>, ShopError> {
    let mut allowed = vec![
        "sku",
        "slots",
        "months",
        "coupon",
        "renew_order_id",
        "include_access_pass",
    ];
    if order {
        allowed.extend([
            "payment_method",
            "request_id",
            "expected_amount_minor",
            "activation_target",
        ]);
    }
    let sku = body.get("sku").cloned().unwrap_or(Value::Null);
    if body.keys().any(|k| !allowed.contains(&k.as_str())) || !is_sku(&sku) {
        return Err(bad_body());
    }
    let mut p = Map::new();
    p.insert("sku".into(), sku.clone());
    for key in ["slots", "months"] {
        let Some(v) = body.get(key) else { continue };
        if !is_quantity(v) {
            return Err(bad_body());
        }
        p.insert(key.into(), v.clone());
    }
    if let Some(c) = body.get("coupon") {
        let Some(s) = c.as_str() else {
            return Err(bad_body());
        };
        if s.encode_utf16().count() > 64 || s.chars().any(|ch| !(' '..='~').contains(&ch)) {
            return Err(bad_body());
        }
        let coupon = crate::host_id::js_trim(s);
        if !coupon.is_empty() {
            p.insert("coupon".into(), Value::String(coupon.into()));
        }
    }
    if let Some(r) = body.get("renew_order_id") {
        if sku.as_str() != Some("renewal") || !is_reference_order_id(r) {
            return Err(bad_body());
        }
        p.insert("renew_order_id".into(), r.clone());
    }
    if let Some(a) = body.get("include_access_pass") {
        let Some(b) = a.as_bool() else {
            return Err(bad_body());
        };
        if b {
            p.insert("include_access_pass".into(), Value::Bool(true));
        }
    }
    Ok(p)
}

/// `createInput(body)`.
#[derive(Clone, Debug)]
pub struct CreateInput {
    pub sku: String,
    pub payment_method: String,
    pub request_id: String,
    pub purchase: Map<String, Value>,
    pub expected_amount_minor: Option<i64>,
    pub vm_id: Option<String>,
}

pub fn create_input(body: &Map<String, Value>) -> Result<CreateInput, ShopError> {
    let purchase = purchase_input(body, true)?;
    let sku = body
        .get("sku")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pm = body.get("payment_method").cloned().unwrap_or(Value::Null);
    let rid = body.get("request_id").and_then(Value::as_str);
    let rid_ok = rid.is_some_and(|r| {
        r.encode_utf16().count() <= 128
            && r.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            && r.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    });
    if !is_payment_method(&pm) || !rid_ok {
        return Err(bad_body());
    }
    let expected = body.get("expected_amount_minor");
    let bad_expected = match expected {
        Some(e) => !is_amount(e),
        None => {
            ["custom", "renewal", "access_pass"].contains(&sku.as_str())
                || body.keys().any(|k| {
                    ["slots", "months", "coupon", "include_access_pass"].contains(&k.as_str())
                })
        }
    };
    if bad_expected {
        return Err(bad_body());
    }
    let mut vm_id = None;
    if let Some(t) = body.get("activation_target") {
        let to = t.as_object();
        let vid = to.and_then(|o| o.get("vm_id")).and_then(Value::as_str);
        if to.is_none_or(|o| o.len() != 1)
            || !vid.is_some_and(crate::subscription::is_crag_order_vm_id)
            || sku == "renewal"
        {
            return Err(bad_body());
        }
        vm_id = vid.map(str::to_string);
    }
    Ok(CreateInput {
        sku,
        payment_method: pm.as_str().unwrap_or("").to_string(),
        request_id: rid.unwrap_or("").to_string(),
        purchase,
        expected_amount_minor: expected.and_then(js::safe_int),
        vm_id,
    })
}

fn unpaid(status: &str) -> bool {
    let paid = ORDER_STATES.iter().position(|s| *s == "paid").unwrap_or(2);
    ORDER_STATES[..paid].contains(&status)
}

pub fn is_unpaid(status: &str) -> bool {
    unpaid(status)
}

/// `normalizeSlotLimit(value)`.
pub fn normalize_slot_limit(v: Option<&str>) -> Value {
    match v {
        None => Value::Null,
        Some(s)
            if !s.is_empty()
                && s.as_bytes()[0] != b'0'
                && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            match s.parse::<f64>() {
                Ok(f) if f <= js::MAX_SAFE as f64 => Value::from(f as i64),
                Ok(f) => serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                Err(_) => Value::String(s.into()),
            }
        }
        Some(s) => Value::String(s.into()),
    }
}

fn opt_i(v: Option<i64>) -> Value {
    v.map(Value::from).unwrap_or(Value::Null)
}
fn opt_s(v: &Option<String>) -> Value {
    v.clone().map(Value::String).unwrap_or(Value::Null)
}

/// `view(row, activationEnabled)`.
pub fn view(row: &OrderRow, activation_enabled: bool) -> Value {
    let closed = row.is_closed();
    let mut r = Map::new();
    r.insert("order_id".into(), Value::String(row.order_id.clone()));
    r.insert("request_id".into(), Value::String(row.request_id.clone()));
    r.insert("sku".into(), Value::String(row.sku.clone()));
    r.insert(
        "payment_method".into(),
        Value::String(row.payment_method.clone()),
    );
    r.insert(
        "status".into(),
        Value::String(if closed {
            "cancelled".into()
        } else {
            row.status.clone()
        }),
    );
    r.insert(
        "created_at".into(),
        Value::from(row.created_at.unwrap_or(row.reserved_at)),
    );
    r.insert("term".into(), opt_s(&row.term));
    r.insert("amount_minor".into(), opt_i(row.amount_minor));
    r.insert(
        "slot_limit".into(),
        normalize_slot_limit(row.slot_limit.as_deref()),
    );
    if closed {
        return Value::Object(r);
    }
    if row.dispatch_state == "unsent" || (row.dispatch_state == "submitted" && unpaid(&row.status))
    {
        r.insert("cancelable".into(), Value::Bool(true));
    }
    if let Some(v) = row.expected_amount_minor {
        r.insert("expected_amount_minor".into(), Value::from(v));
    }
    if let Some(v) = row.months {
        r.insert("months".into(), Value::from(v));
    }
    for (k, v) in [
        ("subtotal_minor", row.subtotal_minor),
        ("discount_minor", row.discount_minor),
        ("remaining", row.remaining),
    ] {
        if let Some(v) = v {
            r.insert(k.into(), Value::from(v));
        }
    }
    if let Some(v) = row.renewable {
        r.insert("renewable".into(), Value::Bool(v != 0));
    }
    let active = row.activation_phase == "active";
    let failed = !active && row.activation_error_code.is_some();
    let mut a = Map::new();
    let state = if active {
        "active"
    } else if row.owner.starts_with("device:") {
        // The device checkout retries with its own apply action.
        if row.status == "fulfilled" {
            "ready_to_apply"
        } else {
            "awaiting_fulfillment"
        }
    } else if row.activation_vm_id.is_none() {
        // A credit that did not reach this host is reported, even while a retry is scheduled.
        if failed { "needs_attention" } else { "manual" }
    } else if row.activation_next_at.is_none() {
        "needs_attention"
    } else if row.status != "fulfilled" {
        "awaiting_fulfillment"
    } else if activation_enabled {
        "activating"
    } else {
        "needs_attention"
    };
    if row.activation_vm_id.is_some() {
        a.insert("vm_id".into(), opt_s(&row.activation_vm_id));
    }
    a.insert("state".into(), Value::String(state.into()));
    if !active {
        if let Some(c) = row
            .activation_error_code
            .as_deref()
            .filter(|c| is_code_shape(c))
        {
            a.insert("error_code".into(), Value::String(c.into()));
        }
        if let Some(rc) = row
            .activation_error_recovery
            .as_deref()
            .filter(|r| ACTIVATION_ERROR_RECOVERIES.contains(r))
        {
            a.insert("recovery".into(), Value::String(rc.into()));
        }
        if let Some(id) = row
            .activation_request_id
            .as_deref()
            .filter(|i| crate::authority::is_authority_request_id(i))
        {
            a.insert("authority_request_id".into(), Value::String(id.into()));
        }
    }
    // `retryable`: `retry-activation` (device checkout: `apply`) can be sent now.
    let retryable = if row.activation_vm_id.is_some() {
        activation_enabled && state == "needs_attention"
    } else {
        failed
    };
    a.insert("retryable".into(), Value::Bool(retryable));
    if failed {
        a.insert("next_retry_at".into(), opt_i(row.activation_next_at));
    }
    let activation = Value::Object(a);
    r.insert("activation".into(), activation);
    Value::Object(r)
}

/// `canonicalJson(value)`: sorted keys, `undefined` dropped.
pub fn canonical_json(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| crate::host_id::utf16_cmp(a, b));
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|k| format!("{}:{}", js::quote(k), canonical_json(&m[*k])))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        other => js::stringify(other),
    }
}

/// `catalogHash(catalog)`.
pub fn catalog_hash(catalog: &Value) -> String {
    hex::encode(Sha256::digest(canonical_json(catalog).as_bytes()))
}

/// `etagMatches(header, hash)`.
pub fn etag_matches(header: Option<&str>, hash: &str) -> bool {
    let Some(h) = header.filter(|h| !crate::host_id::js_trim(h).is_empty()) else {
        return false;
    };
    let target = format!("\"{hash}\"");
    for part in h.split(',') {
        let c = crate::host_id::js_trim(part);
        if c == "*" {
            return true;
        }
        let n = c
            .strip_prefix("W/")
            .map(crate::host_id::js_trim)
            .unwrap_or(c);
        if n == target || n == hash {
            return true;
        }
    }
    false
}

pub fn is_catalog_hash(s: &str) -> bool {
    crate::subscription::is_digest(s)
}
