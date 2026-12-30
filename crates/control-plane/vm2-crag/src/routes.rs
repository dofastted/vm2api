//! `/api/panel/crag-subscription*` (`admin/crag-subscription-routes.mjs`): route table, request
//! validation, error-to-message mapping, and dispatch onto [`HostSubscription`]. The panel
//! package supplies the request facts (identity, headers, body) through [`ShopRequest`].

use crate::error::{CragError, CragResult};
use crate::shop::view::{ShopRequest, same_origin_post};
use crate::subscription::{BoxFut, HostSubscription};
use serde_json::{Map, Value, json};

/// The subscription operations the routes call (implemented by [`HostSubscription`]).
pub trait SubscriptionOps: Send + Sync {
    fn status(&self) -> BoxFut<'_, CragResult<Value>>;
    fn orders(&self, limit: i64, offset: i64) -> BoxFut<'_, CragResult<Value>>;
    fn redeem<'a>(&'a self, code: &'a str) -> BoxFut<'a, CragResult<Value>>;
    fn upgrade(&self) -> BoxFut<'_, CragResult<Value>>;
    fn unbind(&self) -> BoxFut<'_, CragResult<Value>>;
    fn claim_by_order<'a>(&'a self, order_id: &'a str) -> BoxFut<'a, CragResult<Value>>;
    fn rebuild_identity(&self) -> BoxFut<'_, CragResult<Value>>;
    fn migrate<'a>(&'a self, from: &'a str, proof: &'a Value) -> BoxFut<'a, CragResult<Value>>;
    fn bind<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, CragResult<Value>>;
    fn recover(&self, use_current_package: bool) -> BoxFut<'_, CragResult<()>>;
}

impl SubscriptionOps for HostSubscription {
    fn status(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(async move { Ok(HostSubscription::status(self).await) })
    }
    fn orders(&self, limit: i64, offset: i64) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(HostSubscription::orders(self, Some(limit), Some(offset)))
    }
    fn redeem<'a>(&'a self, code: &'a str) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(async move {
            Ok(HostSubscription::redeem(self, code, false, None, None)
                .await?
                .unwrap_or(Value::Null))
        })
    }
    fn upgrade(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(HostSubscription::upgrade(self))
    }
    fn unbind(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(HostSubscription::unbind(self))
    }
    fn claim_by_order<'a>(&'a self, order_id: &'a str) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(HostSubscription::claim_by_order(self, order_id))
    }
    fn rebuild_identity(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(HostSubscription::rebuild_identity(self))
    }
    fn migrate<'a>(&'a self, from: &'a str, proof: &'a Value) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(HostSubscription::migrate(self, from, proof))
    }
    fn bind<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(async move { Ok(json!({ "seat": HostSubscription::bind(self, vm).await? })) })
    }
    fn recover(&self, use_current_package: bool) -> BoxFut<'_, CragResult<()>> {
        Box::pin(HostSubscription::recover(self, use_current_package))
    }
}

const ROOT: &str = "/api/panel/crag-subscription";

/// `cragSubscriptionRoute(method, path)` → (action, vm id).
pub fn crag_subscription_route(method: &str, path: &str) -> Option<(&'static str, Option<String>)> {
    if method == "GET" && path == ROOT {
        return Some(("status", None));
    }
    if method == "GET" && path == format!("{ROOT}/orders") {
        return Some(("orders", None));
    }
    if method != "POST" {
        return None;
    }
    let action = match path.strip_prefix(ROOT) {
        Some("/redeem") => Some("redeem"),
        Some("/recover") => Some("recover"),
        Some("/upgrade") => Some("upgrade"),
        Some("/unbind") => Some("unbind"),
        Some("/claim-by-order") => Some("claim"),
        Some("/rebuild-identity") => Some("rebuild-identity"),
        Some("/migrate") => Some("migrate"),
        _ => None,
    };
    if let Some(a) = action {
        return Some((a, None));
    }
    let id = path
        .strip_prefix("/api/panel/vms/")?
        .strip_suffix("/crag-license/bind")?;
    (!id.is_empty() && !id.contains('/')).then(|| ("bind", Some(id.to_string())))
}

fn message(code: &str, action: &str) -> &'static str {
    if action == "claim" {
        match code {
            "not_found" => {
                return "No voucher is recorded for that order id. Check the id on the original order; an order redeemed before order ids were recorded has to be migrated with its voucher code instead.";
            }
            "redeem_unavailable" => {
                return "That order shares a combined quota window with other vouchers on its host and cannot be moved on its own. Retire the whole host instead.";
            }
            "request_conflict" => {
                return "That order id is already recorded against a different voucher. Keep the original order and ask the administrator to reconcile it; do not redeem again.";
            }
            _ => {}
        }
    }
    if action == "migrate" {
        match code {
            "not_found" => {
                return "No subscription, vouchers, or historical orders were found for that source host ID.";
            }
            "invalid_request" => {
                return "Enter a valid source host ID or device UUID (different from the current host) along with an order ID or redemption code belonging to that host.";
            }
            "auth_forbidden" => {
                return "Ownership verification failed. Check that the order ID or redemption code belongs to the source host.";
            }
            _ => {}
        }
    }
    match code {
        "forbidden" => "Sign in as a panel administrator to manage the host subscription.",
        "crag_subscription_origin_denied" => "Submit the request from this panel.",
        "crag_subscription_json_required" => "Expected application/json.",
        "crag_subscription_invalid_request" => "Invalid host subscription request.",
        "crag_subscription_body_too_large" => "Host subscription request is too large.",
        "crag_subscription_host_identity_unavailable" => {
            "Provide a readable host identity before retrying."
        }
        "crag_subscription_host_identity_changed" => {
            "Restore the original host identity before retrying."
        }
        "crag_subscription_storage_unavailable" => {
            "Check the host subscription data directory before retrying."
        }
        "crag_subscription_busy" => {
            "Another host subscription operation is in progress. Wait a moment and retry."
        }
        "crag_subscription_host_package_unready" => {
            "Install or restore the trusted CRAG host package before retrying."
        }
        "crag_subscription_host_package_changed" => {
            "The CRAG package changed during redemption. Confirm recovery with the current trusted package."
        }
        "crag_subscription_recovery_unverified" => {
            "Existing host rights cannot confirm this voucher. Keep the original order and ask the administrator to reconcile it."
        }
        "crag_subscription_invalid_redemption_receipt" => {
            "The saved redemption receipt could not be verified. Keep the original order and check the host subscription data."
        }
        "payload_key_unknown" => {
            "The authorization service no longer offers the CRAG package key this redemption recorded. Keep the original record and contact the administrator with the request ID."
        }
        "issuer_mismatch" => {
            "The CRAG issuer this redemption recorded does not match the authorization service. Restore the matching trusted package before retrying."
        }
        "auth_forbidden" => {
            "The authorization service rejected this host request. Contact the administrator with the request ID; do not reset the host credential."
        }
        "host_transfer_cooldown" => {
            "This host was retired too recently. Its vouchers become transferable again once the cooldown ends; see cooldown_until on the last retirement."
        }
        "not_found" => "No host subscription or slot was found at the authorization service.",
        "redeem_unavailable" => {
            "This voucher code is invalid, expired, or already used. Check the code before retrying."
        }
        "slot_limit_reached" => {
            "All host subscription slots are currently in use. Stop an existing CRAG slot or purchase additional slots before retrying."
        }
        "vm_not_found" => "VM not found.",
        _ => "The host subscription operation failed. Refresh its status before retrying.",
    }
}

/// A route response.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteResponse {
    pub status: u16,
    pub body: Value,
}

fn reject(status: u16, code: &str, err: Option<&CragError>, action: &str) -> RouteResponse {
    let mut error = json!({ "code": code, "message": message(code, action) });
    let recovery = err
        .and_then(|e| e.recovery.as_deref())
        .filter(|r| ["not_activated", "host_id_collision", "failed"].contains(r));
    let rid = err
        .and_then(|e| e.authority_request_id.as_deref())
        .filter(|r| crate::authority::is_authority_request_id(r));
    if recovery.is_some() || rid.is_some() {
        let mut d = Map::new();
        if let Some(r) = recovery {
            d.insert("recovery".into(), json!(r));
        }
        if let Some(r) = rid {
            d.insert("authority_request_id".into(), json!(r));
        }
        error["details"] = Value::Object(d);
    }
    RouteResponse {
        status,
        body: json!({ "ok": false, "error": error }),
    }
}

fn ok(data: Value) -> RouteResponse {
    RouteResponse {
        status: 200,
        body: json!({ "ok": true, "data": data }),
    }
}

fn coded(code: &str) -> bool {
    let b = code.as_bytes();
    b.len() >= 2
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

/// `createCragSubscriptionHandler({...})(req, res, { action, id })`. `get_vm` = `getVm(id)`.
pub async fn handle_crag_subscription(
    sub: &dyn SubscriptionOps,
    req: &ShopRequest,
    public_base_url: Option<&str>,
    action: &str,
    id: Option<&str>,
    get_vm: impl Fn(&str) -> Option<Value>,
) -> RouteResponse {
    let master = req.api_key_kind.as_deref() == Some("master");
    let user = if master {
        Some("master")
    } else {
        req.panel_user.as_deref().filter(|u| !u.is_empty())
    };
    let role = if master {
        "admin".to_string()
    } else {
        req.panel_role.clone().unwrap_or_else(|| "user".into())
    };
    if !master
        && (req.api_key_kind.as_deref().is_some_and(|k| !k.is_empty())
            || user.is_none()
            || role != "admin")
    {
        return reject(403, "forbidden", None, action);
    }
    let mut body = Map::new();
    if action != "status" && action != "orders" {
        if !master && !same_origin_post(req, public_base_url) {
            return reject(403, "crag_subscription_origin_denied", None, action);
        }
        if !req
            .header("content-type")
            .is_some_and(crate::js::is_json_content_type)
        {
            return reject(415, "crag_subscription_json_required", None, action);
        }
        if req.body_status == Some(413) || req.body.len() > 8192 {
            return reject(413, "crag_subscription_body_too_large", None, action);
        }
        let parsed = crate::fsx::decode_utf8_fatal(&req.body).and_then(|t| crate::js::parse(&t));
        match parsed {
            Some(Value::Object(m)) if req.body_status.is_none() => body = m,
            _ => return reject(400, "crag_subscription_invalid_request", None, action),
        }
        let nonempty = |k: &str| {
            body.get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| !crate::host_id::js_trim(s).is_empty())
        };
        let valid = match action {
            "redeem" => {
                body.len() == 1 && body.get("redemption_code").is_some_and(Value::is_string)
            }
            "claim" => body.len() == 1 && body.get("order_id").is_some_and(Value::is_string),
            "migrate" => {
                body.get("from_host_id").is_some_and(Value::is_string)
                    && body.len() == 2
                    && body.keys().all(|k| {
                        [
                            "from_host_id",
                            "proof",
                            "proof_order_id",
                            "proof_redemption_code",
                        ]
                        .contains(&k.as_str())
                    })
                    && (nonempty("proof")
                        || nonempty("proof_order_id")
                        || nonempty("proof_redemption_code"))
            }
            "recover" => {
                body.is_empty()
                    || (body.len() == 1
                        && body.get("use_current_package") == Some(&Value::Bool(true)))
            }
            _ => body.is_empty(),
        };
        if !valid {
            return reject(400, "crag_subscription_invalid_request", None, action);
        }
    }
    let result: Result<Value, CragError> = async {
        match action {
            "orders" => {
                let num = |k: &str, d: i64| -> Option<i64> {
                    match req.query(k) {
                        None => Some(d),
                        Some(s) => {
                            let t = crate::host_id::js_trim(s);
                            if t.is_empty() {
                                return Some(0);
                            }
                            t.parse::<f64>().ok().filter(|f| f.fract() == 0.0 && f.is_finite()).map(|f| f as i64)
                        }
                    }
                };
                let (Some(limit), Some(offset)) = (num("limit", 50), num("offset", 0)) else {
                    return Err(CragError::new("crag_subscription_invalid_request", 400));
                };
                if !(1..=200).contains(&limit) || !(0..=1_000_000).contains(&offset) {
                    return Err(CragError::new("crag_subscription_invalid_request", 400));
                }
                sub.orders(limit, offset).await
            }
            "redeem" => sub.redeem(body["redemption_code"].as_str().unwrap_or("")).await,
            "upgrade" => sub.upgrade().await,
            "unbind" => sub.unbind().await,
            "claim" => sub.claim_by_order(body["order_id"].as_str().unwrap_or("")).await,
            "rebuild-identity" => sub.rebuild_identity().await,
            "migrate" => {
                let proof = json!({ "proof": body.get("proof"), "proof_order_id": body.get("proof_order_id"), "proof_redemption_code": body.get("proof_redemption_code") });
                sub.migrate(body["from_host_id"].as_str().unwrap_or(""), &proof).await
            }
            "bind" => {
                let Some(vm) = id.and_then(&get_vm) else { return Err(CragError::new("vm_not_found", 404)) };
                sub.bind(&vm).await
            }
            "recover" => {
                sub.recover(body.get("use_current_package") == Some(&Value::Bool(true))).await?;
                sub.status().await
            }
            _ => sub.status().await,
        }
    }
    .await;
    match result {
        Ok(v) => ok(v),
        Err(e) => match e
            .status
            .filter(|s| (400..=599).contains(s))
            .filter(|_| coded(&e.code))
        {
            None => reject(500, "crag_subscription_failed", None, action),
            Some(s) => reject(if s == 401 { 502 } else { s }, &e.code, Some(&e), action),
        },
    }
}
