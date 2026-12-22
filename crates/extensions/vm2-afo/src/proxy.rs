use vm2_slot::{
    exit::{ProxyEligibility, ProxyPool, parse_retired_for_js},
    jscompat_local::json::{JsObject, JsValue},
    kind::str_or_empty,
    naming::is_local_egress_proxy,
};
const SUPPLIER_MARK: &str = "供应商占用";
/// Whether a proxy row is reserved for one or more retired accounts.
pub fn proxy_has_retired_for(row: &JsObject) -> bool {
    parse_retired_for_js(row.get("retired_for")).is_some()
}

/// Whether a proxy row is marked as supplier-reserved (`供应商占用`).
pub fn is_supplier_reserved(row: &JsObject) -> bool {
    str_or_empty(row.get("label")).starts_with(SUPPLIER_MARK)
}

/// Whether a proxy host belongs to the local supplier batch (`167.253.154.<octet>`).
pub fn is_supplier_batch_host(host: &str) -> bool {
    let Some(rest) = host.trim().strip_prefix("167.253.154.") else {
        return false;
    };
    !rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|b| b.is_ascii_digit())
}

fn retired_account_key(entry: &JsValue) -> String {
    let provider = str_or_empty(entry.get("provider"));
    let uuid = str_or_empty(entry.get("account_uuid"));
    let id = if !uuid.is_empty() {
        uuid
    } else {
        str_or_empty(entry.get("email")).to_lowercase()
    };
    format!("{provider}:{id}")
}
/// A slot that never logged in has no account to protect: returns `Ok(None)`.
pub fn mark_retired(
    pool: &mut ProxyPool,
    proxy_id: &str,
    entry: &JsObject,
    now_iso: &str,
) -> Result<Option<JsObject>, &'static str> {
    let has_email = !str_or_empty(entry.get("email")).is_empty();
    let has_uuid = !str_or_empty(entry.get("account_uuid")).is_empty();
    if !has_email && !has_uuid {
        return Ok(None);
    }
    let Some(idx) = pool
        .rows
        .iter()
        .position(|r| str_or_empty(r.get("id")) == proxy_id)
    else {
        return Err("proxy_not_found");
    };
    if is_local_egress_proxy(Some(&JsValue::Object(pool.rows[idx].clone()))) {
        return Err("local_egress");
    }
    let mut next = entry.clone();
    if str_or_empty(next.get("at")).is_empty() {
        next.set("at", now_iso);
    }
    let next_val = JsValue::Object(next);
    let next_key = retired_account_key(&next_val);
    let mut list: Vec<JsValue> = parse_retired_for_js(pool.rows[idx].get("retired_for"))
        .unwrap_or_default()
        .into_iter()
        .filter(|e| retired_account_key(e) != next_key)
        .collect();
    list.push(next_val);
    pool.rows[idx].set("retired_for", JsValue::Array(list));
    Ok(Some(pool.rows[idx].clone()))
}

pub struct Reservations;
impl ProxyEligibility for Reservations {
    fn reserved(&self, row: &JsObject, _owner: Option<&str>) -> bool {
        proxy_has_retired_for(row) || is_supplier_reserved(row)
    }
}
