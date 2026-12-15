//! CRAG shop supplier client (`admin/crag-shop-supplier.mjs`): request shapes and every reply
//! validator (`publicPlan`, `priceSnapshot`, `publicQuote`, `publicOrder`, `checkout`,
//! `parsePlans`), the commerce / status error mapping and the pilot credential file.

use crate::env::HostEnv;
use crate::fetch::{Fetch, FetchRequest, FetchResponse};
use crate::js;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const ROOT: &str = "https://www.vm2api.org";
const CALLBACK_ORIGINS: [&str; 2] = ["https://crag.fkcodex.com", ROOT];
const MAX_RESPONSE: usize = 64 * 1024;
const MAX_PLANS_RESPONSE: usize = 384 * 1024;
const SHOP_TIMEOUT: Duration = Duration::from_millis(8000);
const PLANS_TIMEOUT: Duration = Duration::from_millis(15000);
const PILOT_TOKEN_LENGTH: usize = 43;
pub const ORDER_STATES: [&str; 4] = ["reserved", "pending", "paid", "fulfilled"];

/// `ShopError(status, code, message)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShopError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub authority_request_id: Option<String>,
}

impl ShopError {
    pub fn new(status: u16, code: &str, message: &str) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            authority_request_id: None,
        }
    }
}

impl std::fmt::Display for ShopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)
    }
}
impl std::error::Error for ShopError {}

pub type ShopResult<T> = Result<T, ShopError>;

pub fn invalid_reply() -> ShopError {
    ShopError::new(502, "shop_invalid_reply", "Invalid response from CRAG shop")
}

// ------------------------------------------------------------------ validators (exported in Node)

pub fn is_payment_method(v: &Value) -> bool {
    matches!(v.as_str(), Some("wxpay" | "alipay"))
}
pub fn is_sku_str(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.encode_utf16().count() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub fn is_sku(v: &Value) -> bool {
    v.as_str().is_some_and(is_sku_str)
}
pub fn is_order_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => *c == b'4',
            19 => matches!(c, b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
        })
}
pub fn is_host_id(v: &Value) -> bool {
    v.as_str().is_some_and(crate::subscription::is_digest)
}
pub fn is_reference_order_id(v: &Value) -> bool {
    v.as_str().is_some_and(crate::subscription::valid_order_id)
}
/// `Number.isInteger(v) && 1 <= v <= 2147483647`.
pub fn is_quantity(v: &Value) -> bool {
    js::is_integer(v)
        && v.as_f64()
            .is_some_and(|f| (1.0..=2_147_483_647.0).contains(&f))
}
/// `Number.isSafeInteger(v) && v >= 1`.
pub fn is_amount(v: &Value) -> bool {
    js::safe_int(v).is_some_and(|i| i >= 1)
}
fn safe_nonneg(v: &Value) -> bool {
    js::safe_int(v).is_some_and(|i| i >= 0)
}

fn get<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k)
}

/// `publicPlan(value)`.
pub fn public_plan(value: &Value) -> ShopResult<Map<String, Value>> {
    let v = value.as_object().ok_or_else(invalid_reply)?;
    let sku = get(v, "sku").cloned().unwrap_or(Value::Null);
    let term = get(v, "term").and_then(Value::as_str).unwrap_or("\0");
    let amount = get(v, "amount_minor").cloned().unwrap_or(Value::Null);
    let slot_limit = get(v, "slot_limit").cloned().unwrap_or(Value::Null);
    if !is_sku(&sku)
        || !matches!(term, "1m" | "3m" | "1y" | "custom" | "monthly")
        || !is_amount(&amount)
        || !(slot_limit.as_str() == Some("unlimited") || is_quantity(&slot_limit))
    {
        return Err(invalid_reply());
    }
    let mut plan = Map::new();
    plan.insert("sku".into(), sku);
    plan.insert("term".into(), Value::String(term.into()));
    plan.insert("amount_minor".into(), amount);
    plan.insert("slot_limit".into(), slot_limit);
    if let Some(r) = get(v, "remaining") {
        if !r.is_null() && !safe_nonneg(r) {
            return Err(invalid_reply());
        }
        plan.insert("remaining".into(), r.clone());
    }
    if let Some(r) = get(v, "renewable") {
        if !r.is_boolean() {
            return Err(invalid_reply());
        }
        plan.insert("renewable".into(), r.clone());
    }
    if let Some(p) = get(v, "product") {
        if !matches!(p.as_str(), Some("crag-v2" | "craggemini")) {
            return Err(invalid_reply());
        }
        plan.insert("product".into(), p.clone());
    }
    if let Some(s) = get(v, "stackable") {
        if !s.is_boolean() {
            return Err(invalid_reply());
        }
        plan.insert("stackable".into(), s.clone());
    }
    Ok(plan)
}

/// `priceSnapshot(value, required)`.
fn price_snapshot(v: &Map<String, Value>, required: bool) -> ShopResult<Map<String, Value>> {
    let mut snap = Map::new();
    for key in ["months", "subtotal_minor", "discount_minor"] {
        let x = get(v, key);
        if !required && x.is_none() {
            continue;
        }
        let x = x.cloned().unwrap_or(Value::Null);
        let valid = if key == "months" {
            is_quantity(&x)
        } else {
            safe_nonneg(&x)
        };
        if !valid {
            return Err(invalid_reply());
        }
        snap.insert(key.into(), x);
    }
    for key in [
        "access_pass_amount_minor",
        "extension_amount_minor",
        "bonus_slots",
        "bonus_days",
    ] {
        if let Some(x) = get(v, key) {
            if !safe_nonneg(x) {
                return Err(invalid_reply());
            }
            snap.insert(key.into(), x.clone());
        }
    }
    let amount = get(v, "amount_minor")
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN);
    let sub = snap.get("subtotal_minor").and_then(Value::as_f64);
    let disc = snap.get("discount_minor").and_then(Value::as_f64);
    if sub.is_some_and(|s| s < amount)
        || matches!((sub, disc), (Some(s), Some(d)) if s - d != amount)
    {
        return Err(invalid_reply());
    }
    Ok(snap)
}

fn merge(a: &mut Map<String, Value>, b: Map<String, Value>) {
    for (k, v) in b {
        a.insert(k, v);
    }
}

/// `publicQuote(value, input)`.
pub fn public_quote(value: &Value, input: &Map<String, Value>) -> ShopResult<Map<String, Value>> {
    let mut plan = public_plan(value)?;
    plan.shift_remove("renewable");
    let v = value.as_object().ok_or_else(invalid_reply)?;
    let snap = price_snapshot(v, true)?;
    let renew = get(v, "renew_order_id");
    if plan.get("sku") != input.get("sku")
        || input
            .get("slots")
            .is_some_and(|s| !js_strict_eq(plan.get("slot_limit"), Some(s)))
        || input
            .get("months")
            .is_some_and(|m| !js_strict_eq(snap.get("months"), Some(m)))
        || renew.is_some_and(|r| {
            !is_reference_order_id(r) || input.get("renew_order_id").is_some_and(|i| i != r)
        })
    {
        return Err(invalid_reply());
    }
    let mut out = plan;
    merge(&mut out, snap);
    if let Some(r) = renew {
        out.insert("renew_order_id".into(), r.clone());
    }
    Ok(out)
}

/// `===` on JSON values (numbers by value).
pub fn js_strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(x), Some(y)) => match (x, y) {
            (Value::String(p), Value::String(q)) => p == q,
            (Value::Bool(p), Value::Bool(q)) => p == q,
            (Value::Null, Value::Null) => true,
            _ => false,
        },
        (None, None) => true,
        _ => false,
    }
}

/// The local order row fields `publicOrder` compares against.
#[derive(Clone, Debug, Default)]
pub struct RowRef {
    pub order_id: String,
    pub sku: String,
    pub payment_method: String,
    pub purchase_json: Option<String>,
    pub expected_amount_minor: Option<i64>,
}

/// `publicOrder(value, row)`.
pub fn public_order(value: &Value, row: &RowRef) -> ShopResult<Map<String, Value>> {
    let plan = public_plan(value)?;
    let v = value.as_object().ok_or_else(invalid_reply)?;
    let snap = price_snapshot(v, false)?;
    let purchase: Value = match &row.purchase_json {
        Some(p) if !p.is_empty() => serde_json::from_str(p).map_err(|_| invalid_reply())?,
        _ => serde_json::json!({ "sku": row.sku }),
    };
    let status = get(v, "status").and_then(Value::as_str).unwrap_or("");
    let created = get(v, "created_at").and_then(js::safe_int);
    let amount = plan.get("amount_minor").and_then(Value::as_f64);
    if get(v, "order_id").and_then(Value::as_str) != Some(row.order_id.as_str())
        || plan.get("sku").and_then(Value::as_str) != Some(row.sku.as_str())
        || get(v, "payment_method").and_then(Value::as_str) != Some(row.payment_method.as_str())
        || !ORDER_STATES[1..].contains(&status)
        || created.is_none_or(|c| c <= 0)
        || row
            .expected_amount_minor
            .is_some_and(|e| amount != Some(e as f64))
        || purchase
            .get("slots")
            .is_some_and(|s| !js_strict_eq(plan.get("slot_limit"), Some(s)))
        || (purchase.get("months").is_some()
            && snap.get("months").is_some()
            && !js_strict_eq(snap.get("months"), purchase.get("months")))
        || get(v, "host_id").is_some_and(|h| !is_host_id(h))
        || get(v, "direct_credit").is_some_and(|d| !d.is_boolean())
        || get(v, "renew_order_id").is_some_and(|r| !is_reference_order_id(r))
    {
        return Err(invalid_reply());
    }
    let mut out = plan;
    merge(&mut out, snap);
    out.insert("order_id".into(), Value::String(row.order_id.clone()));
    out.insert("status".into(), Value::String(status.into()));
    out.insert(
        "created_at".into(),
        get(v, "created_at").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "payment_method".into(),
        Value::String(row.payment_method.clone()),
    );
    for k in ["host_id", "direct_credit", "renew_order_id"] {
        if let Some(x) = get(v, k) {
            out.insert(k.into(), x.clone());
        }
    }
    Ok(out)
}

const FORM_KEYS: [&str; 10] = [
    "pid",
    "type",
    "out_trade_no",
    "notify_url",
    "name",
    "money",
    "device",
    "sign_type",
    "return_url",
    "sign",
];

/// `validGateway(value)`.
fn valid_gateway(value: &str) -> bool {
    if value.encode_utf16().count() > 300 {
        return false;
    }
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    // host[:port](/seg)*/submit.php
    let host_end = rest.find(['/', ':']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return false;
    }
    let mut tail = &rest[host_end..];
    if let Some(p) = tail.strip_prefix(':') {
        let end = p.find('/').unwrap_or(p.len());
        let port = &p[..end];
        if port.is_empty()
            || port.len() > 5
            || port.starts_with('0')
            || !port.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        tail = &p[end..];
    }
    let Some(path) = tail.strip_suffix("/submit.php") else {
        return false;
    };
    if !path.is_empty() {
        let Some(p) = path.strip_prefix('/') else {
            return false;
        };
        if p.split('/').any(|seg| {
            seg.is_empty()
                || !seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }) {
            return false;
        }
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|l| {
            l.is_empty()
                || l.len() > 63
                || !l.as_bytes()[0].is_ascii_alphanumeric()
                || !l.as_bytes()[l.len() - 1].is_ascii_alphanumeric()
        })
    {
        return false;
    }
    let tld = labels[labels.len() - 1];
    if !tld.as_bytes()[0].is_ascii_lowercase()
        || [
            "localhost",
            "local",
            "internal",
            "lan",
            "home",
            "onion",
            "invalid",
        ]
        .contains(&tld)
    {
        return false;
    }
    url::Url::parse(value)
        .map(|u| u.as_str() == value)
        .unwrap_or(false)
}

fn has_cc(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// `checkout(value, order, receipt, pathPrefix)` → the payment form or `None`.
pub fn checkout(
    value: &Value,
    order: &Map<String, Value>,
    receipt: &str,
    prefix: &str,
) -> ShopResult<Option<Value>> {
    let v = value.as_object().ok_or_else(invalid_reply)?;
    let url = get(v, "url");
    let data = get(v, "data");
    if url.is_none() && data.is_none() {
        return Ok(None);
    }
    let url_s = url.and_then(Value::as_str);
    let fields = data.and_then(Value::as_object);
    if order.get("status").and_then(Value::as_str) != Some("pending")
        || !url_s.is_some_and(valid_gateway)
        || fields.is_none()
    {
        return Err(invalid_reply());
    }
    let url_s = url_s.unwrap_or_default();
    let fields = fields.cloned().unwrap_or_default();
    if fields.len() != FORM_KEYS.len()
        || FORM_KEYS.iter().any(|k| {
            let Some(Value::String(s)) = fields.get(*k) else {
                return true;
            };
            let n = s.encode_utf16().count();
            !(1..=256).contains(&n) || has_cc(s) || s.contains(receipt) || s.contains("CRAGR1.")
        })
        || url_s.contains(receipt)
    {
        return Err(invalid_reply());
    }
    let f = |k: &str| fields.get(k).and_then(Value::as_str).unwrap_or("");
    let cents = order
        .get("amount_minor")
        .and_then(js::safe_int)
        .unwrap_or(0);
    let money = format!("{}.{:02}", cents / 100, cents % 100);
    let sign = f("sign");
    if f("out_trade_no")
        != order
            .get("order_id")
            .and_then(Value::as_str)
            .unwrap_or("\0")
        || f("type")
            != order
                .get("payment_method")
                .and_then(Value::as_str)
                .unwrap_or("\0")
        || f("money") != money
        || f("device") != "pc"
        || f("sign_type") != "MD5"
        || !(sign.len() == 32
            && sign
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        || !CALLBACK_ORIGINS.iter().any(|o| {
            f("notify_url") == format!("{o}{prefix}/shop/epay/notify")
                && f("return_url") == format!("{o}{prefix}/shop/return")
        })
    {
        return Err(invalid_reply());
    }
    let mut data = Map::new();
    for k in FORM_KEYS {
        data.insert(k.into(), fields.get(k).cloned().unwrap_or(Value::Null));
    }
    Ok(Some(
        serde_json::json!({ "url": url_s, "data": Value::Object(data) }),
    ))
}

/// `commerceErrors`.
fn commerce_error(code: &str) -> Option<(u16, &'static str, &'static str)> {
    Some(match code {
        "amount_out_of_range" => (
            400,
            "shop_amount_out_of_range",
            "Payment amount out of range",
        ),
        "quote_changed" => (
            409,
            "shop_price_changed",
            "Price changed; request a new quote",
        ),
        "out_of_stock" => (409, "shop_out_of_stock", "Launch plan sold out"),
        "coupon_unavailable" => (409, "shop_coupon_unavailable", "Coupon unavailable"),
        "renewal_unavailable" => (
            409,
            "shop_renewal_unavailable",
            "Current plan cannot be renewed",
        ),
        "access_pass_required" => (
            403,
            "shop_access_pass_required",
            "One-time access pass required before buying extra slots",
        ),
        "access_pass_already_owned" => (
            409,
            "shop_access_pass_already_owned",
            "This host already owns the one-time access pass",
        ),
        _ => return None,
    })
}

/// `supplierError(status, operation)`.
fn supplier_error(status: u16, op: &str) -> ShopError {
    let cq = op == "create" || op == "quote";
    if status == 404 && cq {
        return ShopError::new(
            404,
            "shop_item_unavailable",
            "Plan or payment method unavailable",
        );
    }
    if status == 404 && op != "plans" {
        return ShopError::new(404, "shop_order_not_found", "Order not found");
    }
    if status == 409 && op == "claim" {
        return ShopError::new(409, "shop_claim_not_ready", "Order is not ready to claim");
    }
    if status == 409 && op == "create" {
        return ShopError::new(409, "shop_order_conflict", "Order input conflicts");
    }
    if (status == 400 || status == 422) && cq {
        return ShopError::new(
            400,
            "shop_invalid_purchase",
            "Purchase options are unavailable or invalid",
        );
    }
    if matches!(status, 401 | 403 | 409) && cq {
        return ShopError::new(
            409,
            "shop_purchase_unavailable",
            "Purchase is unavailable; request a new quote",
        );
    }
    if status == 429 {
        return ShopError::new(
            429,
            "shop_rate_limited",
            "CRAG shop is busy; try again later",
        );
    }
    if status == 503 {
        return ShopError::new(
            503,
            "shop_unavailable",
            "CRAG shop unavailable; try again later",
        );
    }
    invalid_reply()
}

fn unavailable() -> ShopError {
    ShopError::new(
        503,
        "shop_unavailable",
        "CRAG shop unavailable; try again later",
    )
}

/// `readReply(res, maxBytes)`.
fn read_reply(resp: &FetchResponse, max: usize) -> ShopResult<Value> {
    if matches!(resp.status, 101 | 204 | 205 | 304)
        || !js::is_json_content_type(&resp.header("content-type").unwrap_or_default())
    {
        return Err(invalid_reply());
    }
    if let Some(cl) = resp.header("content-length") {
        let n = js_number(&cl);
        if n > max as f64 {
            return Err(invalid_reply());
        }
    }
    if resp.body.len() > max {
        return Err(invalid_reply());
    }
    let text = crate::fsx::decode_utf8_fatal(&resp.body).ok_or_else(invalid_reply)?;
    js::parse(&text).ok_or_else(invalid_reply)
}

/// `Number(string)` for a header value (NaN → NaN).
fn js_number(s: &str) -> f64 {
    let t = crate::host_id::js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `readPilotToken(file)`.
fn read_pilot_token(file: &std::path::Path, euid: u32) -> Option<String> {
    let mut f = crate::fsx::open_read_nofollow(file).ok()?;
    let st = crate::fsx::fstat(&f).ok()?;
    let max = PILOT_TOKEN_LENGTH + 2;
    if !st.is_file() || st.mode & 0o7777 != 0o600 || st.uid != euid || st.size as usize > max {
        return None;
    }
    let bytes = crate::fsx::read_at_start(&mut f, max + 1).ok()?;
    let text: String = bytes.iter().map(|b| *b as char).collect();
    let token = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text)
        .to_string();
    if bytes.len() as u64 != st.size
        || token.len() != PILOT_TOKEN_LENGTH
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || js::b64url(&js::b64url_decode_lenient(&token)) != token
    {
        return None;
    }
    Some(token)
}

/// What `fetchPlans` returns.
#[derive(Clone, Debug)]
pub enum PlansReply {
    NotModified {
        etag: Option<String>,
    },
    Ok {
        catalog: Value,
        etag: Option<String>,
    },
}

/// `createShopSupplier(fetchImpl, { pathPrefix })`.
#[derive(Clone)]
pub struct Supplier {
    root: String,
    prefix: String,
    fetch: Arc<dyn Fetch>,
    /// `VM2API_CRAG_SHOP_PILOT_TOKEN_FILE`.
    pub pilot_token_file: Option<PathBuf>,
    euid: u32,
}

impl std::fmt::Debug for Supplier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supplier")
            .field("root", &self.root)
            .field("prefix", &self.prefix)
            .finish()
    }
}

struct Send<'a> {
    method: &'a str,
    receipt: Option<&'a str>,
    body: Option<Value>,
    allow_pilot: bool,
    if_none_match: Option<&'a str>,
}

impl Supplier {
    /// `root` is `https://www.vm2api.org` in production (tests point it at a fake).
    pub fn new(
        fetch: Arc<dyn Fetch>,
        root: &str,
        path_prefix: &str,
        env: &HostEnv,
    ) -> Result<Self, String> {
        if !path_prefix.is_empty() {
            let b = path_prefix.as_bytes();
            let ok = b.len() >= 2
                && b.len() <= 33
                && b[0] == b'/'
                && b[1].is_ascii_lowercase()
                && b[2..].iter().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-'
                });
            if !ok {
                return Err("Invalid CRAG shop path prefix".into());
            }
        }
        Ok(Self {
            root: root.to_string(),
            prefix: path_prefix.to_string(),
            fetch,
            pilot_token_file: std::env::var_os("VM2API_CRAG_SHOP_PILOT_TOKEN_FILE")
                .map(PathBuf::from),
            euid: env.uid,
        })
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    fn pilot_allowed(op: &str, method: &str, path: &str) -> bool {
        (op == "plans" && method == "GET" && path == "/shop/plans")
            || (op == "quote" && method == "POST" && path == "/shop/quote")
            || (op == "create" && method == "POST" && path == "/shop/orders")
            || (op == "resume"
                && method == "POST"
                && path
                    .strip_prefix("/shop/orders/")
                    .and_then(|r| r.strip_suffix("/resume"))
                    .is_some_and(|id| {
                        id.len() == 36
                            && id.bytes().all(|b| {
                                b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-'
                            })
                    }))
    }

    async fn send(
        &self,
        op: &str,
        path: &str,
        s: Send<'_>,
    ) -> ShopResult<(Value, Option<String>, bool)> {
        let full = format!("{}{}", self.prefix, path);
        let conditional = op == "plans" && s.if_none_match.is_some_and(|v| !v.is_empty());
        let mut headers = vec![
            ("accept".to_string(), "application/json".to_string()),
            (
                "cache-control".to_string(),
                if conditional { "no-cache" } else { "no-store" }.to_string(),
            ),
        ];
        if conditional {
            headers.push((
                "if-none-match".into(),
                s.if_none_match.unwrap_or_default().to_string(),
            ));
        }
        if let Some(r) = s.receipt.filter(|r| !r.is_empty()) {
            headers.push(("authorization".into(), format!("Bearer {r}")));
        }
        if s.body.is_some() {
            headers.push(("content-type".into(), "application/json".into()));
        }
        let mut pilot: Option<String> = None;
        if s.allow_pilot {
            if let Some(file) = &self.pilot_token_file {
                if Self::pilot_allowed(op, s.method, path) {
                    pilot = read_pilot_token(file, self.euid);
                    if pilot.is_none() && op != "plans" {
                        return Err(self.log_fail(op, &full, 0, None));
                    }
                    if let Some(t) = &pilot {
                        headers.push(("x-crag-shop-pilot".into(), t.clone()));
                    }
                }
            }
        }
        let req = FetchRequest {
            method: s.method.into(),
            url: format!("{}{}", self.root, full),
            headers,
            body: s.body.as_ref().map(|b| js::stringify(b).into_bytes()),
            cache_no_store: true,
            timeout: if op == "plans" {
                PLANS_TIMEOUT
            } else {
                SHOP_TIMEOUT
            },
            // readReply enforces the real cap (invalid reply); this only bounds memory.
            max_body: 4 * if op == "plans" {
                MAX_PLANS_RESPONSE
            } else {
                MAX_RESPONSE
            },
        };
        let resp = match self.fetch.fetch(req).await {
            Ok(r) => r,
            Err(crate::fetch::FetchError::TooLarge) => {
                return Err(self.log_fail(op, &full, 0, Some(invalid_reply())));
            }
            Err(_) => return Err(self.log_fail(op, &full, 0, None)),
        };
        let etag = resp.header("etag");
        if conditional && resp.status == 304 {
            return Ok((
                Value::Null,
                etag.or_else(|| s.if_none_match.map(str::to_string)),
                true,
            ));
        }
        if !resp.ok() {
            if (op == "create" || op == "quote") && matches!(resp.status, 400 | 403 | 409) {
                if let Ok(reply) = read_reply(&resp, MAX_RESPONSE) {
                    if let Some((st, code, msg)) = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .and_then(commerce_error)
                    {
                        if st == resp.status {
                            let e = ShopError::new(st, code, msg);
                            return Err(self.log_fail(op, &full, resp.status, Some(e)));
                        }
                    }
                }
            }
            let e = supplier_error(resp.status, op);
            return Err(self.log_fail(op, &full, resp.status, Some(e)));
        }
        let value = match read_reply(
            &resp,
            if op == "plans" {
                MAX_PLANS_RESPONSE
            } else {
                MAX_RESPONSE
            },
        ) {
            Ok(v) => v,
            Err(e) => return Err(self.log_fail(op, &full, resp.status, Some(e))),
        };
        let reflected = js::stringify(&value);
        let renewal_proof = s
            .body
            .as_ref()
            .and_then(|b| b.get("renewal_proof"))
            .cloned();
        for secret in [pilot.map(Value::String), renewal_proof] {
            let Some(secret) = secret else { continue };
            if !js::truthy(Some(&secret)) {
                continue;
            }
            let q = js::stringify(&secret);
            let inner = &q[1..q.len().saturating_sub(1).max(1)];
            if reflected.contains(inner) {
                return Err(self.log_fail(op, &full, resp.status, Some(invalid_reply())));
            }
        }
        Ok((value, etag, false))
    }

    fn log_fail(&self, op: &str, path: &str, status: u16, shop: Option<ShopError>) -> ShopError {
        let code = shop
            .as_ref()
            .map(|e| e.code.clone())
            .unwrap_or_else(|| "shop_unavailable".into());
        tracing::warn!(target: "crag-shop-supplier", operation = op, path = %audit_path(path), status, code = %code, "supplier request failed");
        shop.unwrap_or_else(unavailable)
    }

    /// `plans({ allowPilot })`.
    pub async fn plans(&self, allow_pilot: bool) -> ShopResult<Value> {
        let (v, _, _) = self
            .send(
                "plans",
                "/shop/plans",
                Send {
                    method: "GET",
                    receipt: None,
                    body: None,
                    allow_pilot,
                    if_none_match: None,
                },
            )
            .await?;
        parse_plans(&v)
    }

    /// `fetchPlans({ allowPilot, ifNoneMatch })`.
    pub async fn fetch_plans(
        &self,
        allow_pilot: bool,
        if_none_match: Option<&str>,
    ) -> ShopResult<PlansReply> {
        let (v, etag, not_modified) = self
            .send(
                "plans",
                "/shop/plans",
                Send {
                    method: "GET",
                    receipt: None,
                    body: None,
                    allow_pilot,
                    if_none_match,
                },
            )
            .await?;
        if not_modified {
            return Ok(PlansReply::NotModified { etag });
        }
        Ok(PlansReply::Ok {
            catalog: parse_plans(&v)?,
            etag,
        })
    }

    /// `accessPassStatus(hostId)`.
    pub async fn access_pass_status(&self, host_id: &str) -> ShopResult<Value> {
        if !crate::subscription::is_digest(host_id) {
            return Err(invalid_reply());
        }
        let body = serde_json::json!({ "host_id": host_id });
        let (v, _, _) = self
            .send(
                "access_pass",
                "/shop/access-pass",
                Send {
                    method: "POST",
                    receipt: None,
                    body: Some(body),
                    allow_pilot: false,
                    if_none_match: None,
                },
            )
            .await?;
        let o = v.as_object().ok_or_else(invalid_reply)?;
        let bonus = o.get("bonus_slots").cloned().unwrap_or(Value::Null);
        if o.get("host_id").and_then(Value::as_str) != Some(host_id)
            || !o.get("required").is_some_and(Value::is_boolean)
            || !o.get("owned").is_some_and(Value::is_boolean)
            || !safe_nonneg(&bonus)
        {
            return Err(invalid_reply());
        }
        let mut out = Map::new();
        for k in ["host_id", "required", "owned", "bonus_slots"] {
            out.insert(k.into(), o.get(k).cloned().unwrap_or(Value::Null));
        }
        if let Some(s) = o.get("source").filter(|s| s.is_string()) {
            out.insert("source".into(), s.clone());
        }
        for k in ["bonus_expires_at", "granted_at"] {
            if let Some(x) = o.get(k).filter(|x| js::safe_int(x).is_some()) {
                out.insert(k.into(), x.clone());
            }
        }
        if let Some(s) = o.get("order_id").filter(|s| s.is_string()) {
            out.insert("order_id".into(), s.clone());
        }
        Ok(Value::Object(out))
    }

    /// `quote(input, renewalProof, { allowPilot })`.
    pub async fn quote(
        &self,
        input: &Map<String, Value>,
        renewal_proof: Option<&str>,
        allow_pilot: bool,
    ) -> ShopResult<Map<String, Value>> {
        let mut body = input.clone();
        if let Some(p) = renewal_proof.filter(|p| !p.is_empty()) {
            body.insert("renewal_proof".into(), Value::String(p.into()));
        }
        let (v, _, _) = self
            .send(
                "quote",
                "/shop/quote",
                Send {
                    method: "POST",
                    receipt: None,
                    body: Some(Value::Object(body)),
                    allow_pilot,
                    if_none_match: None,
                },
            )
            .await?;
        public_quote(&v, input)
    }

    /// `create(row, receipt, renewalProof, purchase, { allowPilot })` → `{ order, form }`.
    pub async fn create(
        &self,
        row: &RowRef,
        receipt: &str,
        renewal_proof: Option<&str>,
        purchase: &Map<String, Value>,
        allow_pilot: bool,
    ) -> ShopResult<(Map<String, Value>, Option<Value>)> {
        let mut body = Map::new();
        body.insert("order_id".into(), Value::String(row.order_id.clone()));
        for (k, v) in purchase {
            body.insert(k.clone(), v.clone());
        }
        body.insert(
            "payment_method".into(),
            Value::String(row.payment_method.clone()),
        );
        if let Some(e) = row.expected_amount_minor {
            body.insert("expected_amount_minor".into(), Value::from(e));
        }
        if let Some(p) = renewal_proof.filter(|p| !p.is_empty()) {
            body.insert("renewal_proof".into(), Value::String(p.into()));
        }
        let (v, _, _) = self
            .send(
                "create",
                "/shop/orders",
                Send {
                    method: "POST",
                    receipt: Some(receipt),
                    body: Some(Value::Object(body)),
                    allow_pilot,
                    if_none_match: None,
                },
            )
            .await?;
        let order = public_order(&v, row)?;
        let form = checkout(&v, &order, receipt, &self.prefix)?;
        Ok((order, form))
    }

    /// `resume(row, receipt, { allowPilot })`.
    pub async fn resume(
        &self,
        row: &RowRef,
        receipt: &str,
        allow_pilot: bool,
    ) -> ShopResult<(Map<String, Value>, Option<Value>)> {
        let path = format!("/shop/orders/{}/resume", row.order_id);
        let (v, _, _) = self
            .send(
                "resume",
                &path,
                Send {
                    method: "POST",
                    receipt: Some(receipt),
                    body: None,
                    allow_pilot,
                    if_none_match: None,
                },
            )
            .await?;
        let order = public_order(&v, row)?;
        let form = checkout(&v, &order, receipt, &self.prefix)?;
        Ok((order, form))
    }

    /// `status(row, receipt)`.
    pub async fn status(&self, row: &RowRef, receipt: &str) -> ShopResult<Map<String, Value>> {
        let path = format!("/shop/orders/{}", row.order_id);
        let (v, _, _) = self
            .send(
                "status",
                &path,
                Send {
                    method: "GET",
                    receipt: Some(receipt),
                    body: None,
                    allow_pilot: true,
                    if_none_match: None,
                },
            )
            .await?;
        public_order(&v, row)
    }

    /// `claim(row, receipt)` → the voucher.
    pub async fn claim(&self, row: &RowRef, receipt: &str) -> ShopResult<String> {
        let path = format!("/shop/orders/{}/claim", row.order_id);
        let (v, _, _) = self
            .send(
                "claim",
                &path,
                Send {
                    method: "POST",
                    receipt: Some(receipt),
                    body: None,
                    allow_pilot: true,
                    if_none_match: None,
                },
            )
            .await?;
        let code = v
            .get("redemption_code")
            .and_then(Value::as_str)
            .unwrap_or("");
        if v.get("order_id").and_then(Value::as_str) != Some(row.order_id.as_str())
            || code.len() != 50
            || !crate::subscription::files::valid_voucher(code)
        {
            return Err(invalid_reply());
        }
        Ok(code.to_string())
    }
}

/// `auditPath(path)`: shorten every UUID to its first 8 hex digits.
pub fn audit_path(path: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    let b = path.as_bytes();
    while i < b.len() {
        if i + 36 <= b.len() {
            let cand = &path[i..i + 36];
            let ok = cand.bytes().enumerate().all(|(j, c)| match j {
                8 | 13 | 18 | 23 => c == b'-',
                _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
            });
            if ok {
                out.push_str(&cand[..8]);
                out.push('~');
                i += 36;
                continue;
            }
        }
        let ch = path[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const LAYOUT_COLUMNS: [i64; 3] = [1, 2, 3];

fn public_layout(v: &Map<String, Value>) -> Map<String, Value> {
    let mut l = Map::new();
    if let Some(c) = v.get("plan_columns").filter(|c| {
        js::safe_int(c).is_some_and(|i| LAYOUT_COLUMNS.contains(&i)) && js::is_integer(c)
    }) {
        l.insert("plan_columns".into(), c.clone());
    }
    if let Some(c) = v
        .get("card_density")
        .filter(|c| matches!(c.as_str(), Some("regular" | "compact")))
    {
        l.insert("card_density".into(), c.clone());
    }
    if let Some(c) = v
        .get("orders_position")
        .filter(|c| matches!(c.as_str(), Some("below" | "side")))
    {
        l.insert("orders_position".into(), c.clone());
    }
    if let Some(c) = v.get("show_monthly_price").filter(|c| c.is_boolean()) {
        l.insert("show_monthly_price".into(), c.clone());
    }
    if let Some(c) = v.get("featured_sku").filter(|c| is_sku(c)) {
        l.insert("featured_sku".into(), c.clone());
    }
    if let Some(Value::String(s)) = v.get("featured_label") {
        if !crate::host_id::js_trim(s).is_empty() && s.chars().count() <= 12 {
            l.insert("featured_label".into(), Value::String(s.clone()));
        }
    }
    l
}

/// `parsePlans(value)`.
pub fn parse_plans(value: &Value) -> ShopResult<Value> {
    let v = value.as_object().ok_or_else(invalid_reply)?;
    let plans = v
        .get("plans")
        .and_then(Value::as_array)
        .ok_or_else(invalid_reply)?;
    let methods = v
        .get("payment_methods")
        .and_then(Value::as_array)
        .ok_or_else(invalid_reply)?;
    if !methods.iter().all(is_payment_method) {
        return Err(invalid_reply());
    }
    let mut out_plans = Vec::new();
    for item in plans {
        let mut plan = public_plan(item)?;
        let o = item.as_object().ok_or_else(invalid_reply)?;
        for key in ["name", "description"] {
            if let Some(x) = o.get(key) {
                if !x.is_string() {
                    return Err(invalid_reply());
                }
                plan.insert(key.into(), x.clone());
            }
        }
        if let Some(x) = o.get("enabled") {
            if !x.is_boolean() {
                return Err(invalid_reply());
            }
            plan.insert("enabled".into(), x.clone());
        }
        if let Some(x) = o.get("stock") {
            if !safe_nonneg(x) {
                return Err(invalid_reply());
            }
            plan.insert("stock".into(), x.clone());
        }
        if let Some(x) = o.get("months") {
            if !is_quantity(x) {
                return Err(invalid_reply());
            }
            plan.insert("months".into(), x.clone());
        }
        out_plans.push(Value::Object(plan));
    }
    let mut skus: Vec<String> = out_plans.iter().map(|p| js::stringify(&p["sku"])).collect();
    skus.sort();
    skus.dedup();
    if skus.len() != out_plans.len() {
        return Err(invalid_reply());
    }
    let mut seen = Vec::new();
    for m in methods {
        if !seen.contains(m) {
            seen.push(m.clone());
        }
    }
    let mut result = Map::new();
    result.insert("plans".into(), Value::Array(out_plans));
    result.insert("payment_methods".into(), Value::Array(seen));
    if let Some(c) = v.get("commerce") {
        let co = c.as_object().ok_or_else(invalid_reply)?;
        let g = |k: &str| co.get(k).cloned().unwrap_or(Value::Null);
        let min_months = co.get("min_months").cloned();
        let min_slots = co.get("min_slots").cloned();
        let one = Value::from(1);
        let mm = min_months
            .clone()
            .filter(|x| !x.is_null())
            .unwrap_or(one.clone());
        let ms = min_slots.clone().filter(|x| !x.is_null()).unwrap_or(one);
        let f = |x: &Value| x.as_f64().unwrap_or(f64::NAN);
        if !is_amount(&g("unit_amount_minor"))
            || !is_amount(&g("max_amount_minor"))
            || f(&g("unit_amount_minor")) > f(&g("max_amount_minor"))
            || !is_quantity(&g("max_months"))
            || !is_quantity(&g("max_slots"))
            || !is_quantity(&mm)
            || !is_quantity(&ms)
            || min_months.as_ref().is_some_and(Value::is_null)
            || min_slots.as_ref().is_some_and(Value::is_null)
            || f(&mm) > f(&g("max_months"))
            || f(&ms) > f(&g("max_slots"))
            || co.get("custom_enabled").is_some_and(|x| !x.is_boolean())
            || co.get("custom_renewable").is_some_and(|x| !x.is_boolean())
        {
            return Err(invalid_reply());
        }
        let mut commerce = Map::new();
        for k in [
            "unit_amount_minor",
            "max_amount_minor",
            "min_months",
            "max_months",
            "min_slots",
            "max_slots",
            "custom_enabled",
            "custom_renewable",
        ] {
            if let Some(x) = co.get(k) {
                commerce.insert(k.into(), x.clone());
            }
        }
        if let Some(ap) = co.get("access_pass") {
            let a = ap.as_object().ok_or_else(invalid_reply)?;
            let ga = |k: &str| a.get(k).cloned().unwrap_or(Value::Null);
            if !ga("enabled").is_boolean()
                || !is_amount(&ga("amount_minor"))
                || !safe_nonneg(&ga("bonus_slots"))
                || !is_quantity(&ga("bonus_days"))
                || a.get("name").is_some_and(|x| !x.is_string())
                || a.get("description").is_some_and(|x| !x.is_string())
            {
                return Err(invalid_reply());
            }
            let mut o = Map::new();
            for k in ["enabled", "amount_minor", "bonus_slots", "bonus_days"] {
                o.insert(k.into(), ga(k));
            }
            for k in ["name", "description"] {
                if let Some(x) = a.get(k) {
                    o.insert(k.into(), x.clone());
                }
            }
            commerce.insert("access_pass".into(), Value::Object(o));
        }
        result.insert("commerce".into(), Value::Object(commerce));
    }
    if let Some(r) = v.get("revision") {
        if !safe_nonneg(r) {
            return Err(invalid_reply());
        }
        result.insert("revision".into(), r.clone());
    }
    if let Some(p) = v.get("presentation") {
        let po = p.as_object().ok_or_else(invalid_reply)?;
        let mut pres = Map::new();
        for k in [
            "title",
            "description",
            "plans_title",
            "orders_title",
            "custom_title",
            "unavailable_text",
            "empty_plans_text",
            "empty_orders_text",
        ] {
            if let Some(x) = po.get(k) {
                if !x.is_string() {
                    return Err(invalid_reply());
                }
                pres.insert(k.into(), x.clone());
            }
        }
        if let Some(Value::Object(l)) = po.get("layout") {
            pres.insert("layout".into(), Value::Object(public_layout(l)));
        }
        result.insert("presentation".into(), Value::Object(pres));
    }
    Ok(Value::Object(result))
}
