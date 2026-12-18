//! Signed host rights: the stored entitlement (`current`), what the Authority answers about it
//! (`verifyRights` / `projection` / `quotaGrants`, crag-subscription.mjs:302-398, :1616), the
//! seats the panel may show (`availableSeats`) and the cached local view (`readLocalRights`).

use super::files::MAX_REDEEM_INTENT_BYTES;
use super::{HostSubscription, fail, invalid_rights};
use crate::authority::MAX_CRAG_HOST_ENTITLEMENT_BYTES;
use crate::error::{CragError, CragResult};
use crate::js;
use crate::license::{HostClaims, SlotLimit, token::int_eq_json};
use serde_json::{Map, Value};

const MAX_QUOTA_GRANTS: usize = 256;

/// `{ code, claims }` of the stored entitlement.
#[derive(Clone, Debug, PartialEq)]
pub struct Previous {
    pub code: String,
    pub claims: HostClaims,
}

/// `verifyRights` result: `{ code, claims, rights }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirmed {
    pub code: String,
    pub claims: HostClaims,
    pub rights: Option<Map<String, Value>>,
}

impl Confirmed {
    pub fn previous(&self) -> Previous {
        Previous {
            code: self.code.clone(),
            claims: self.claims.clone(),
        }
    }
}

/// `readLocalRights()`.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalRights {
    pub host_id: String,
    pub uuid: Option<String>,
    pub source: &'static str,
    pub claims: Option<HostClaims>,
    pub pending: bool,
    pub previous: Option<Previous>,
}

impl LocalRights {
    /// `unchangedRights(before, after)`.
    pub fn unchanged(&self, after: &LocalRights) -> bool {
        self.host_id == after.host_id
            && self.pending == after.pending
            && self.previous.as_ref().map(|p| &p.code) == after.previous.as_ref().map(|p| &p.code)
    }
}

fn valid_sku(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        let b = s.as_bytes();
        !b.is_empty()
            && b.len() <= 64
            && b[0].is_ascii_alphanumeric()
            && b.iter()
                .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    })
}

fn limit_num(claims: &HostClaims) -> Option<i64> {
    match claims.slot_limit {
        SlotLimit::Unlimited => None,
        SlotLimit::Count(n) => Some(n as i64),
    }
}

/// `projection(data, claims)`.
pub fn projection(data: &Value, claims: &HostClaims) -> CragResult<Map<String, Value>> {
    let reclaim = claims.version == 2;
    let roster_len = claims.roster().len() as i64;
    let mut r = Map::new();
    r.insert("reclaim_supported".into(), Value::Bool(reclaim));
    let d = data.as_object();
    let has = |k: &str| d.is_some_and(|o| o.contains_key(k));
    let get = |k: &str| d.and_then(|o| o.get(k)).cloned().unwrap_or(Value::Null);
    if has("sku") {
        if !valid_sku(&get("sku")) {
            return Err(invalid_rights());
        }
        r.insert("sku".into(), get("sku"));
    }
    if has("months") {
        let m = get("months");
        if !js::safe_int(&m).is_some_and(|x| (1..=4_294_967_295).contains(&x)) {
            return Err(invalid_rights());
        }
        r.insert("months".into(), m);
    }
    let mut used: Option<i64> = None;
    if has("used_slots") {
        let u = get("used_slots");
        let Some(n) = js::safe_time(&u) else {
            return Err(invalid_rights());
        };
        if n > 4_294_967_295
            || limit_num(claims).is_some_and(|l| n > l)
            || (reclaim && n != roster_len)
        {
            return Err(invalid_rights());
        }
        used = Some(n);
        r.insert("used_slots".into(), u);
    }
    if has("available_slots") {
        let available = get("available_slots");
        let capacity: Option<i64> = if reclaim {
            Some(claims.slot_limit.h2_cap() as i64 - roster_len)
        } else {
            limit_num(claims).map(|l| l - used.unwrap_or(0))
        };
        let is_zero = available.as_f64() == Some(0.0);
        if !is_zero {
            let bad = match capacity {
                None => !available.is_null(),
                Some(cap) => match js::safe_time(&available) {
                    None => true,
                    Some(a) => a > cap || ((reclaim || used.is_some()) && a != cap),
                },
            };
            if bad {
                return Err(invalid_rights());
            }
        }
        r.insert("available_slots".into(), available);
    }
    if has("reclaim_supported") && get("reclaim_supported") != Value::Bool(reclaim) {
        return Err(invalid_rights());
    }
    if has("quota_grants") {
        r.insert(
            "quota_grants".into(),
            Value::Array(quota_grants(&get("quota_grants"), claims)?),
        );
    }
    Ok(r)
}

/// `quotaGrants(grants, claims)`: the unsigned per-voucher windows must reconcile exactly with
/// the signed aggregate.
pub fn quota_grants(grants: &Value, claims: &HostClaims) -> CragResult<Vec<Value>> {
    let Some(list) = grants
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= MAX_QUOTA_GRANTS)
    else {
        return Err(invalid_rights());
    };
    let mut total: i64 = 0;
    let mut unlimited = false;
    let mut soonest = f64::INFINITY;
    let mut clean = Vec::new();
    for g in list {
        if g.is_null() {
            // `grant.expires_at` on null throws a TypeError in Node (not a coded failure).
            return Err(CragError::raw(
                "TypeError",
                "Cannot read properties of null",
            ));
        }
        let o = g.as_object();
        let has = |k: &str| o.is_some_and(|m| m.contains_key(k));
        let get = |k: &str| o.and_then(|m| m.get(k)).cloned().unwrap_or(Value::Null);
        let Some(exp) = js::safe_time(&get("expires_at")).filter(|e| *e >= 1) else {
            return Err(invalid_rights());
        };
        soonest = soonest.min(exp as f64);
        if has("slot_limit") {
            let Some(l) =
                js::safe_time(&get("slot_limit")).filter(|l| (1..=4_294_967_295).contains(l))
            else {
                return Err(invalid_rights());
            };
            total += l;
        } else {
            unlimited = true;
        }
        if has("code_id")
            && !get("code_id")
                .as_str()
                .is_some_and(|s| s.encode_utf16().count() <= 64)
        {
            return Err(invalid_rights());
        }
        let mut c = Map::new();
        if has("code_id") {
            c.insert("code_id".into(), get("code_id"));
        }
        c.insert("expires_at".into(), get("expires_at"));
        if has("slot_limit") {
            c.insert("slot_limit".into(), get("slot_limit"));
        }
        clean.push(Value::Object(c));
    }
    let bad = match claims.slot_limit {
        SlotLimit::Unlimited => !unlimited,
        SlotLimit::Count(n) => unlimited || total != n as i64,
    };
    if bad || !claims.expires_is_safe() || soonest != claims.expires_at as f64 {
        return Err(invalid_rights());
    }
    Ok(clean)
}

/// `availableSeats(claims, rights, active)`.
pub fn available_seats(
    claims: Option<&HostClaims>,
    rights: &Map<String, Value>,
    active: bool,
) -> Value {
    let Some(claims) = claims.filter(|_| active) else {
        return Value::from(0);
    };
    if let Some(a) = rights.get("available_slots") {
        return if a.is_null() {
            Value::String("unlimited".into())
        } else {
            a.clone()
        };
    }
    if claims.version == 2 {
        return Value::from(claims.slot_limit.h2_cap() as i64 - claims.roster().len() as i64);
    }
    match claims.slot_limit {
        SlotLimit::Unlimited => Value::String("unlimited".into()),
        SlotLimit::Count(n) => match rights.get("used_slots").and_then(Value::as_f64) {
            None => Value::Null,
            Some(u) => Value::from(n as i64 - u as i64),
        },
    }
}

impl HostSubscription {
    /// `current(hostId, vm)`.
    pub fn current(&self, host_id: &str, vm: Option<&Value>) -> CragResult<Option<Previous>> {
        let saved = self.load(&self.paths.host_file, Some(0o644), 64, None)?;
        if saved.as_deref().is_some_and(|s| s != host_id) {
            return Err(CragError::unavailable());
        }
        let code = self.load(
            &self.paths.entitlement_file,
            Some(0o644),
            MAX_CRAG_HOST_ENTITLEMENT_BYTES as u64,
            None,
        )?;
        let Some(code) = code else { return Ok(None) };
        if saved.is_none() {
            return Err(CragError::unavailable());
        }
        let claims = self
            .license
            .verify_host_entitlement(&code, host_id, true, vm)?;
        Ok(Some(Previous { code, claims }))
    }

    /// `verifyRights(hostId, data, previous, vm)`.
    pub fn verify_rights(
        &self,
        host_id: &str,
        data: &Value,
        previous: Option<&Previous>,
        vm: Option<&Value>,
    ) -> CragResult<Confirmed> {
        let code = match data.get("entitlement") {
            Some(Value::String(s)) => s.clone(),
            _ => return Err(crate::license::LicenseError::invalid().into()),
        };
        let next = self
            .license
            .verify_host_entitlement(&code, host_id, true, vm)?;
        let slot_ok = match next.slot_limit {
            SlotLimit::Unlimited => {
                data.get("slot_limit").and_then(Value::as_str) == Some("unlimited")
            }
            SlotLimit::Count(n) => int_eq_json(n, data.get("slot_limit")),
        };
        if !int_eq_json(next.revision, data.get("revision"))
            || !int_eq_json(next.expires_at, data.get("expires_at"))
            || !slot_ok
            || previous.is_some_and(|p| {
                next.revision < p.claims.revision
                    || (p.claims.version == 2 && next.version != 2)
                    || (next.revision == p.claims.revision && code != p.code)
            })
        {
            return Err(invalid_rights());
        }
        let rights = projection(data, &next)?;
        Ok(Confirmed {
            code,
            claims: next,
            rights: Some(rights),
        })
    }

    /// `readLocalRights()` (uncached; the file-stat signature cache of Node is an optimization
    /// over the same reads).
    pub fn read_local_rights(&self) -> CragResult<LocalRights> {
        let id = self.device_identity()?;
        let previous = self.current(&id.host_id, None)?;
        let p = &self.paths;
        let pending = self.load(&p.marker, Some(0o644), 32, None)?.is_some()
            || self
                .load(&p.intent_file, Some(0o600), MAX_REDEEM_INTENT_BYTES, None)?
                .is_some()
            || self
                .load(&p.roster_intent_file, Some(0o600), 1024, None)?
                .is_some();
        let claims = previous.as_ref().map(|x| x.claims.clone());
        if let Some(c) = &claims {
            if !c.expires_is_safe() || !c.revision_is_safe() {
                return Err(fail("crag_subscription_unavailable", 503));
            }
        }
        Ok(LocalRights {
            host_id: id.host_id,
            uuid: id.uuid,
            source: id.source,
            claims,
            pending,
            previous,
        })
    }
}
