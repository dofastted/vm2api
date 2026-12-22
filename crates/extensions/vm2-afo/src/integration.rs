use crate::Plugin;
use http::{Method, StatusCode};
use serde_json::{Map, Value, json};
use vm2_panel::{
    ext::{BodySanitizer, IntegrationExt, IntegrationRoute, SanitizeError},
    handlers::keyscope::normalize_owner_id,
};
const FIELDS: &[&str] = &[
    "afo_key_role",
    "afo_user_id",
    "exclude_from_consumption",
    "format",
    "dynamic_afo_pool",
];
impl IntegrationExt for Plugin {
    fn match_route(&self, method: &Method, segments: &[&str]) -> Option<IntegrationRoute> {
        (*method == Method::GET && segments == ["afo", "usage"]).then(|| IntegrationRoute {
            panel_path: "/api/panel/afo/usage".into(),
            scopes: &["overview:read"],
            sanitizer: None,
        })
    }
    fn extra_allowed(&self, kind: &BodySanitizer) -> &'static [&'static str] {
        match kind {
            BodySanitizer::ApiKeyCreate | BodySanitizer::ApiKeyPatch(_) => FIELDS,
            _ => &[],
        }
    }
    fn sanitize_key_write(
        &self,
        body: &Value,
        out: &mut Map<String, Value>,
        is_create: bool,
    ) -> Result<(), SanitizeError> {
        let afo_enabled = self.keys.enabled();
        let afo_role = out
            .get("afo_key_role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        if afo_role.is_some() && !afo_enabled {
            return Err(SanitizeError {
                status: StatusCode::FORBIDDEN,
                code: "afo_mode_required",
                message: "afo_key_role requires backend_mode=afo",
            });
        }
        if afo_role.as_deref() == Some("buyer") {
            let has_pool = body
                .get("vm_pool_id")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                || body
                    .get("default_pool_id")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                || body
                    .get("allowed_pool_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
            if has_pool {
                return Err(SanitizeError {
                    status: StatusCode::FORBIDDEN,
                    code: "scope_owner_mismatch",
                    message: "AFO 买家密钥不能绑定平台调度池或 VM 池",
                });
            }
            let Some(buyer_uid) = normalize_owner_id(out.get("afo_user_id"))
                .and_then(|u| crate::afo_key_meta::afo_buyer_owner_id(&u))
            else {
                return Err(SanitizeError {
                    status: StatusCode::BAD_REQUEST,
                    code: "key_owner_required",
                    message: "buyer key requires a non-empty afo_user_id",
                });
            };
            out.insert("owner_id".into(), json!(buyer_uid));
            out.insert("permission_tier".into(), json!("tenant"));
            if is_create && !out.contains_key("exclude_from_consumption") {
                out.insert("exclude_from_consumption".into(), json!(false));
            }
        } else if afo_role.as_deref() == Some("supplier_self")
            && is_create
            && !out.contains_key("exclude_from_consumption")
        {
            out.insert("exclude_from_consumption".into(), json!(true));
        }

        let has_format = out.contains_key("format");
        let has_cat_in = out.contains_key("category");
        match crate::afo_key_meta::reconcile_afo_format_category(
            out.get("format"),
            None,
            has_format,
            out.get("category"),
            has_cat_in,
            None,
        ) {
            Ok((Some(cat), true)) => {
                out.insert("category".into(), json!(cat));
            }
            Ok(_) => {}
            Err(e) => {
                return Err(SanitizeError {
                    status: StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
                    code: e.code,
                    message: "format=\"api\" is incompatible with category=\"oauth\"",
                });
            }
        }
        Ok(())
    }
}
