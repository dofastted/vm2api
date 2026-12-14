//! The Gemini CRAG subscription on the panel (routes.mjs:4151-4237 `crag-subscription*`, :6062-6085
//! `environments/:id/crag-license*`). These paths are registered in the panel's CRAG group;
//! [`GeminiPanel::handle`] answers them the same way Node's Gemini handler does.

use super::GeminiPanel;
use crate::answer::{PanelAnswer, fail, fail_code, ok};
use crate::error::PanelError;
use crate::jsv::trim;
use crate::request::PanelRequest;
use serde_json::{Map, Value};
use std::sync::Arc;

fn unconfigured() -> PanelAnswer {
    fail(
        503,
        "license_unconfigured",
        crate::gemini_host::license_messages::license_message("license_unconfigured").unwrap_or(""),
    )
}

fn invalid_request() -> PanelAnswer {
    fail(
        400,
        "invalid_request",
        crate::gemini_host::license_messages::license_message("invalid_request").unwrap_or(""),
    )
}

/// `Number(raw)` with JS `Number.isInteger` (query parameters).
fn query_int(raw: Option<String>, default: i64) -> Option<i64> {
    let Some(r) = raw else { return Some(default) };
    let units: Vec<u16> = r.encode_utf16().collect();
    let n = vm2_jscompat::number::string_to_number(&units);
    (n.is_finite() && n.fract() == 0.0).then_some(n as i64)
}

impl GeminiPanel {
    /// `crag-subscription*` routes; `Ok(None)` = not one of them.
    pub(super) async fn subscription_route(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<Option<PanelAnswer>, PanelError> {
        let (m, p) = (req.method.as_str(), req.path.as_str());
        let Some(rest) = p.strip_prefix("/api/panel/gemini/crag-subscription") else {
            return Ok(None);
        };
        let known = matches!(
            (m, rest),
            ("GET", "")
                | ("GET", "/orders")
                | (
                    "POST",
                    "/sync"
                        | "/redeem"
                        | "/claim-by-order"
                        | "/migrate"
                        | "/rebuild-identity"
                        | "/upgrade"
                )
        );
        if !known {
            return Ok(None);
        }
        let Some(sub) = self.deps.crag.clone() else {
            return Ok(Some(unconfigured()));
        };
        let origin_ok = || req.api_key_master || req.same_origin;
        let sched = self.deps.scheduler.clone();
        let answer = match (m, rest) {
            ("GET", "") => {
                let sync = matches!(req.query("sync").as_deref(), Some("1" | "true"));
                ok(sub.status(sync).await?)
            }
            ("GET", "/orders") => {
                let (Some(limit), Some(offset)) = (
                    query_int(req.query("limit"), 50),
                    query_int(req.query("offset"), 0),
                ) else {
                    return Ok(Some(invalid_request()));
                };
                if !(1..=200).contains(&limit) || !(0..=1_000_000).contains(&offset) {
                    return Ok(Some(invalid_request()));
                }
                ok(sub.orders(limit, offset).await?)
            }
            ("POST", "/sync") => {
                if sub.has_sync_pending() {
                    let recovered = sub.recover().await?;
                    match recovered.get("status").filter(|s| !s.is_null()) {
                        Some(st) => ok(st.clone()),
                        None => ok(sub.status(false).await?),
                    }
                } else {
                    ok(sub.status(true).await?)
                }
            }
            ("POST", "/redeem") => {
                let body = req.read_body(2048)?;
                let out = sub.redeem(body.get("redemption_code")).await?;
                sched.invalidate_catalog_cache();
                ok(out)
            }
            ("POST", "/claim-by-order") => {
                if !origin_ok() {
                    return Ok(Some(fail(
                        403,
                        "crag_subscription_origin_denied",
                        "请从本面板发起请求",
                    )));
                }
                let body = req.read_body(2048)?;
                if body
                    .get("order_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| trim(s).is_empty())
                {
                    return Ok(Some(invalid_request()));
                }
                let out = sub.claim_by_order(body.get("order_id")).await?;
                sched.invalidate_catalog_cache();
                ok(out)
            }
            ("POST", "/migrate") => {
                if !origin_ok() {
                    return Ok(Some(fail(
                        403,
                        "crag_subscription_origin_denied",
                        "请从本面板发起请求",
                    )));
                }
                let body = req.read_body(4096)?;
                if body
                    .get("from_host_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| trim(s).is_empty())
                {
                    return Ok(Some(invalid_request()));
                }
                let mut proof = Map::new();
                for k in ["proof", "proof_order_id", "proof_redemption_code"] {
                    if let Some(v) = body.get(k) {
                        proof.insert(k.into(), v.clone());
                    }
                }
                let out = sub
                    .migrate(body.get("from_host_id"), &Value::Object(proof))
                    .await?;
                sched.invalidate_catalog_cache();
                ok(out)
            }
            ("POST", "/rebuild-identity") => {
                if !origin_ok() {
                    return Ok(Some(fail(
                        403,
                        "crag_subscription_origin_denied",
                        "请从本面板发起请求",
                    )));
                }
                let out = sub.rebuild_identity().await?;
                sched.invalidate_catalog_cache();
                ok(out)
            }
            ("POST", "/upgrade") => {
                let out = sub.upgrade().await?;
                sched.invalidate_catalog_cache();
                ok(out)
            }
            _ => return Ok(None),
        };
        Ok(Some(answer))
    }

    /// `environments/:id/crag-license*` (routes.mjs:6062-6085).
    pub(super) async fn crag_license_route(
        &self,
        req: &PanelRequest,
        id: &str,
        action: &str,
        run_id: Option<&str>,
    ) -> Result<PanelAnswer, PanelError> {
        if run_id.is_some() {
            return Ok(fail_code(404, "not_found"));
        }
        let Some(sub) = self.deps.crag.clone() else {
            return Ok(unconfigured());
        };
        let sched = self.deps.scheduler.clone();
        match (req.method.as_str(), action) {
            ("GET", "crag-license") => Ok(ok(sub.environment_status(id).await?)),
            ("POST", "crag-license/bind") => {
                let out = sub.bind_environment(id).await?;
                sched.invalidate_catalog_cache();
                Ok(ok(out))
            }
            ("POST", "crag-license/activate") => {
                let body = req.read_body(16384)?;
                let out = sub.activate_environment(id, body.get("code")).await?;
                sched.invalidate_catalog_cache();
                Ok(ok(out))
            }
            ("POST", "crag-license/release") => {
                let out = sub.release_environment(id, false, false).await?;
                sched.invalidate_catalog_cache();
                Ok(ok(out))
            }
            _ => Ok(fail_code(404, "not_found")),
        }
    }
}
