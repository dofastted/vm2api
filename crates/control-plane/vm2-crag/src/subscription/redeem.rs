//! Redemption and the operator / shop entry points (`crag-subscription.mjs:454-541`, `:1635-1770`,
//! `:2229-2316`, `:2431-3068`): voucher redemption with a crash-safe intent and a private
//! receipt, recovery, order activation onto a pinned slot, claim-by-order, migration, unbind,
//! upgrade to the H2 roster, slot bind / install authorization.

use super::files::{MAX_REDEEM_INTENT_BYTES, valid_voucher};
use super::rights::{Confirmed, Previous};
use super::{
    HostSubscription, ReadyOpts, fail, host_identity_changed, host_package_changed,
    host_package_unready, invalid_rights, is_crag_order_vm_id, is_digest, is_valid_vm_id,
    sync_pending, target_unready, valid_order_id, vm_id, vm_node,
};
use crate::error::{CragError, CragResult};
use crate::fsx;
use crate::host_id::uuid_to_host_id;
use crate::js;
use crate::license::LicenseView;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn st<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// `pinnedIntentKind(intent)` → `legacy` | `recorded`.
pub fn pinned_intent_kind(intent: &Value) -> CragResult<&'static str> {
    let invalid = || fail("crag_subscription_recovery_unverified", 409);
    let Some(i) = intent.as_object() else {
        return Err(invalid());
    };
    if !st(i, "host_id").is_some_and(is_digest)
        || !st(i, "redemption_code").is_some_and(valid_voucher)
        || !st(i, "host_package_sha256").is_some_and(is_digest)
    {
        return Err(invalid());
    }
    if i.contains_key("shop_order_id") && !st(i, "shop_order_id").is_some_and(valid_order_id) {
        return Err(invalid());
    }
    let mut keys: Vec<&str> = i
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "shop_order_id")
        .collect();
    keys.sort_unstable();
    let keys = keys.join(",");
    if keys == "host_id,host_package_sha256,redemption_code" {
        return Ok("legacy");
    }
    if keys != "enrollment,host_id,host_package_sha256,issuer_public_key_id,redemption_code" {
        return Err(invalid());
    }
    let Some(sel) = i.get("enrollment").and_then(Value::as_object) else {
        return Err(invalid());
    };
    if !st(i, "issuer_public_key_id").is_some_and(is_digest) {
        return Err(invalid());
    }
    let sk = js::sorted_keys(sel);
    if !sk.is_empty()
        && (sk != "issuer_public_key_id,payload_key_id"
            || st(sel, "issuer_public_key_id") != st(i, "issuer_public_key_id")
            || !st(sel, "payload_key_id").is_some_and(is_digest))
    {
        return Err(invalid());
    }
    Ok("recorded")
}

/// What `activateOrder` needs (the shop's `activateTarget` arguments).
#[derive(Clone)]
pub struct OrderActivation {
    pub order_id: Option<String>,
    pub vm_id: String,
    pub fingerprint: String,
    pub redeemed: bool,
    pub authorize: Option<crate::shop::AsyncCheck>,
    pub claim: crate::shop::AsyncClaim,
    pub on_redeemed: Option<crate::shop::AsyncCheck>,
}

/// `orderTarget()` result.
#[derive(Clone, Debug)]
pub struct OrderTarget {
    pub vm: Value,
    pub machine_code: String,
    pub payload_key_id: String,
    pub issuer_id: String,
    pub fingerprint: String,
}

impl HostSubscription {
    /// `hostPackageDigest` + `cragTargetIds` (via the license seam).
    fn package_digest(&self) -> CragResult<String> {
        self.license.host_package_digest()
    }

    fn assert_host_package(&self, digest: Option<&str>) -> CragResult<()> {
        if !digest.is_some_and(is_digest) || Some(self.package_digest()?.as_str()) != digest {
            return Err(host_package_unready());
        }
        Ok(())
    }

    /// `hostEnrollmentIdentity(projectRoot, digest)`.
    fn host_enrollment_identity(&self, digest: &str) -> CragResult<Map<String, Value>> {
        self.assert_host_package(Some(digest))?;
        let ids = self
            .license
            .target_ids(None, true)
            .map_err(|_| host_package_unready())?;
        self.license.standard_enrollment(&ids, true)
    }

    /// `recordedEnrollment(projectRoot, intent)`.
    fn recorded_enrollment(&self, intent: &Value) -> CragResult<Map<String, Value>> {
        if pinned_intent_kind(intent)? != "recorded" {
            return Err(fail("crag_subscription_recovery_unverified", 409));
        }
        let issuer = self.license.target_ids(None, true)?.issuer_id;
        if Some(issuer.as_str()) != intent.get("issuer_public_key_id").and_then(Value::as_str) {
            return Err(fail("crag_subscription_recovery_unverified", 409));
        }
        Ok(intent
            .get("enrollment")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default())
    }

    fn receipt_file(&self, digest: &str) -> std::path::PathBuf {
        self.paths
            .private_dir
            .join(format!("redeemed-{digest}.json"))
    }

    /// `appliedRedemption(hostId, digest)` → the installed rights when this voucher's receipt is
    /// present and consistent.
    pub fn applied_redemption(&self, host_id: &str, digest: &str) -> CragResult<Option<Previous>> {
        if !is_digest(digest) {
            return Err(fail("crag_subscription_invalid_request", 400));
        }
        if self.identity()? != host_id {
            return Err(host_identity_changed());
        }
        let limit = crate::authority::MAX_CRAG_HOST_ENTITLEMENT_BYTES as u64 + 512;
        let raw = self.load(&self.receipt_file(digest), Some(0o600), limit, None)?;
        let Some(raw) = raw else { return Ok(None) };
        let checked: CragResult<Previous> = (|| {
            let r = js::parse(&raw).ok_or_else(invalid_rights)?;
            let o = r.as_object().ok_or_else(invalid_rights)?;
            if js::sorted_keys(o) != "entitlement,host_id,version,voucher_sha256"
                || o.get("version").and_then(Value::as_f64) != Some(1.0)
                || st(o, "host_id") != Some(host_id)
                || st(o, "voucher_sha256") != Some(digest)
            {
                return Err(invalid_rights());
            }
            let ent = st(o, "entitlement").unwrap_or("");
            let proof = self
                .license
                .verify_host_entitlement(ent, host_id, true, None)?;
            let installed = self.current(host_id, None)?.ok_or_else(invalid_rights)?;
            if installed.claims.revision < proof.revision
                || (installed.claims.revision == proof.revision && installed.code != ent)
            {
                return Err(invalid_rights());
            }
            Ok(installed)
        })();
        checked
            .map(Some)
            .map_err(|_| fail("crag_subscription_invalid_redemption_receipt", 409))
    }

    /// `isRedemptionApplied(hostId, digest)`.
    pub fn is_redemption_applied(&self, host_id: &str, digest: &str) -> CragResult<bool> {
        Ok(self.applied_redemption(host_id, digest)?.is_some())
    }

    /// `prepareRecovery(hostId, intent, previous, useCurrentPackage)`.
    async fn prepare_recovery(
        &self,
        host_id: &str,
        intent: Value,
        previous: Option<&Previous>,
        use_current: bool,
    ) -> CragResult<Value> {
        let Some(pin) = intent.get("host_package_sha256").cloned() else {
            return Ok(intent);
        };
        let kind = pinned_intent_kind(&intent)?;
        let digest = self.package_digest()?;
        if Some(digest.as_str()) == pin.as_str() {
            return Ok(intent);
        }
        if !use_current {
            return Err(host_package_changed());
        }
        if kind == "recorded" {
            self.recorded_enrollment(&intent)?;
        } else {
            if previous.is_some() {
                return Err(fail("crag_subscription_recovery_unverified", 409));
            }
            let key = self.credential(host_id, false)?;
            match self
                .authority("status", host_id, Some(&key), None, true)
                .await
            {
                Ok(_) => return Err(fail("crag_subscription_recovery_unverified", 409)),
                Err(e) if e.code == "not_found" => {}
                Err(e) => return Err(e),
            }
            self.host_enrollment_identity(&digest)?;
        }
        if self.identity()? != host_id {
            return Err(host_identity_changed());
        }
        self.assert_host_package(Some(&digest))?;
        let mut next = intent.as_object().cloned().unwrap_or_default();
        next.insert("host_package_sha256".into(), Value::String(digest));
        let next = Value::Object(next);
        fsx::publish(
            &self.env,
            &self.paths.intent_file,
            js::stringify(&next).as_bytes(),
            0o600,
            false,
        )?;
        Ok(next)
    }

    /// `redeemAtAuthority(hostId, intent, enrollment)` (retries once without `order_id` against an
    /// Authority that predates it).
    async fn redeem_at_authority(
        &self,
        host_id: &str,
        intent: &Value,
        enrollment: &Map<String, Value>,
    ) -> CragResult<Value> {
        let mut body = Map::new();
        body.insert(
            "redemption_code".into(),
            intent
                .get("redemption_code")
                .cloned()
                .unwrap_or(Value::Null),
        );
        for (k, v) in enrollment {
            body.insert(k.clone(), v.clone());
        }
        let candidate = intent
            .get("shop_order_id")
            .or_else(|| intent.get("order_id"))
            .and_then(Value::as_str);
        let order = candidate.filter(|c| valid_order_id(c));
        let key = self.credential(host_id, false)?;
        let Some(order) = order else {
            return self
                .authority("redeem", host_id, Some(&key), Some(&body), true)
                .await;
        };
        let mut with_order = body.clone();
        with_order.insert("order_id".into(), Value::String(order.into()));
        match self
            .authority("redeem", host_id, Some(&key), Some(&with_order), true)
            .await
        {
            Ok(v) => Ok(v),
            Err(e) if e.code == "invalid_request" => {
                let key = self.credential(host_id, false)?;
                self.authority("redeem", host_id, Some(&key), Some(&body), true)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// `finish(hostId, intent, previous, asserted, replay)`.
    async fn finish(
        &self,
        host_id: &str,
        intent: &Value,
        previous: Option<&Previous>,
        asserted: Map<String, Value>,
        replay: bool,
    ) -> CragResult<Confirmed> {
        let code = intent
            .get("redemption_code")
            .and_then(Value::as_str)
            .unwrap_or("");
        let digest = sha_hex(code);
        if let Some(applied) = self.applied_redemption(host_id, &digest)? {
            fsx::remove(&self.paths.marker)?;
            fsx::remove(&self.paths.intent_file)?;
            return Ok(Confirmed {
                code: applied.code,
                claims: applied.claims,
                rights: None,
            });
        }
        let mut enrollment = asserted;
        let pin = intent
            .get("host_package_sha256")
            .and_then(Value::as_str)
            .map(str::to_string);
        if intent.get("host_package_sha256").is_some() {
            let kind = pinned_intent_kind(intent)?;
            self.assert_host_package(pin.as_deref())?;
            enrollment = if kind == "recorded" {
                self.recorded_enrollment(intent)?
            } else {
                self.host_enrollment_identity(pin.as_deref().unwrap_or(""))?
            };
        }
        fsx::publish(&self.env, &self.paths.marker, b"pending\n", 0o644, false)?;
        let data = match self.redeem_at_authority(host_id, intent, &enrollment).await {
            Ok(d) => d,
            Err(e) => {
                if !replay && e.code != "crag_subscription_authority_unavailable" {
                    fsx::remove(&self.paths.marker)?;
                    fsx::remove(&self.paths.intent_file)?;
                }
                return Err(e);
            }
        };
        if intent.get("host_package_sha256").is_some() {
            self.assert_host_package(pin.as_deref())?;
        }
        let confirmed = self.verify_rights(host_id, &data, previous, None)?;
        fsx::publish(
            &self.env,
            &self.paths.entitlement_file,
            confirmed.code.as_bytes(),
            0o644,
            false,
        )?;
        let receipt = json!({ "version": 1, "host_id": host_id, "voucher_sha256": digest, "entitlement": confirmed.code });
        fsx::publish(
            &self.env,
            &self.receipt_file(&digest),
            js::stringify(&receipt).as_bytes(),
            0o600,
            false,
        )?;
        fsx::remove(&self.paths.marker)?;
        fsx::remove(&self.paths.intent_file)?;
        Ok(confirmed)
    }

    fn read_intent(&self) -> CragResult<Option<Value>> {
        match self.load(
            &self.paths.intent_file,
            Some(0o600),
            MAX_REDEEM_INTENT_BYTES,
            None,
        )? {
            None => Ok(None),
            Some(raw) => js::parse(&raw)
                .map(Some)
                .ok_or_else(|| CragError::raw("SyntaxError", "redeem intent is not JSON")),
        }
    }

    /// `reconcileStaleOrderIntent(hostId, previous)`.
    async fn reconcile_stale_order_intent(
        &self,
        host_id: &str,
        previous: Option<&Previous>,
    ) -> CragResult<()> {
        let attempt: CragResult<()> = async {
            let key = self.credential(host_id, false)?;
            let remote = self
                .authority("status", host_id, Some(&key), None, true)
                .await?;
            let confirmed = self.verify_rights(host_id, &remote, previous, None)?;
            if previous.is_none_or(|p| confirmed.code != p.code) {
                fsx::publish(
                    &self.env,
                    &self.paths.entitlement_file,
                    confirmed.code.as_bytes(),
                    0o644,
                    false,
                )?;
            }
            Ok(())
        }
        .await;
        let _ = attempt;
        fsx::remove(&self.paths.marker)?;
        fsx::remove(&self.paths.intent_file)?;
        Ok(())
    }

    /// `redeem(value, renewal, expectedHost, orderId)`.
    pub async fn redeem(
        &self,
        value: &str,
        renewal: bool,
        expected_host: Option<&str>,
        order_id: Option<&str>,
    ) -> CragResult<Option<Value>> {
        let code = crate::host_id::js_trim(value).to_string();
        if !valid_voucher(&code) {
            return Err(fail("crag_subscription_invalid_request", 400));
        }
        let expected_host = expected_host.map(str::to_string);
        let order_id = order_id.map(str::to_string);
        self.exclusive(true, move || async move {
            let host_id = self.identity()?;
            if expected_host.as_deref().is_some_and(|e| e != host_id) {
                return Err(host_identity_changed());
            }
            let package_digest = if renewal {
                None
            } else {
                Some(self.package_digest()?)
            };
            self.storage(!renewal)?;
            let previous = self.current(&host_id, None)?;
            if renewal && previous.is_none() {
                return Err(fail("host_subscription_inactive", 409));
            }
            if let Some(saved) = self.read_intent()? {
                let same = !renewal
                    && saved.get("host_id").and_then(Value::as_str) == Some(host_id.as_str())
                    && saved.get("redemption_code").and_then(Value::as_str) == Some(code.as_str())
                    && saved.get("host_package_sha256").is_some()
                    && self.read_roster_intent()?.is_none();
                if same {
                    pinned_intent_kind(&saved)?;
                    if saved.get("host_package_sha256").and_then(Value::as_str)
                        != package_digest.as_deref()
                        && self
                            .applied_redemption(&host_id, &sha_hex(&code))?
                            .is_none()
                    {
                        return Err(host_package_changed());
                    }
                    let (confirmed, identity_rebuilt) = self
                        .redeem_with_collision_rebuild(
                            &host_id,
                            saved,
                            previous.as_ref(),
                            Map::new(),
                            true,
                            renewal,
                            expected_host.is_some(),
                        )
                        .await?;
                    return Ok(if expected_host.is_some() {
                        None
                    } else {
                        let mut status = self.status_with(Some(confirmed), true).await;
                        if identity_rebuilt {
                            if let Some(o) = status.as_object_mut() {
                                o.insert("identity_rebuilt".into(), Value::Bool(true));
                            }
                        }
                        Some(status)
                    });
                }
                if expected_host.is_some() {
                    return Err(sync_pending());
                }
                if saved.get("order_id").is_some() || saved.get("target_fingerprint").is_some() {
                    self.reconcile_stale_order_intent(&host_id, previous.as_ref())
                        .await?;
                }
            }
            if let Some(p) = self.read_roster_intent()? {
                if st(&p, "action") == Some("bind") && !p.contains_key("reissue") {
                    self.clear_roster_intent()?;
                }
            }
            self.check_no_intent()?;
            self.credential(&host_id, !renewal)?;
            let mut asserted = Map::new();
            if renewal {
                if let Ok(ids) = self.license.target_ids(None, true) {
                    asserted = self
                        .license
                        .standard_enrollment(&ids, false)
                        .unwrap_or_default();
                }
            }
            let mut intent = Map::new();
            intent.insert("host_id".into(), Value::String(host_id.clone()));
            intent.insert("redemption_code".into(), Value::String(code.clone()));
            if let Some(o) = order_id.as_deref().filter(|o| !o.is_empty()) {
                intent.insert("shop_order_id".into(), Value::String(o.into()));
            }
            if let Some(d) = &package_digest {
                intent.insert("host_package_sha256".into(), Value::String(d.clone()));
                intent.insert(
                    "enrollment".into(),
                    Value::Object(self.host_enrollment_identity(d)?),
                );
                intent.insert(
                    "issuer_public_key_id".into(),
                    Value::String(self.license.target_ids(None, true)?.issuer_id),
                );
            }
            let intent = Value::Object(intent);
            fsx::publish(
                &self.env,
                &self.paths.intent_file,
                js::stringify(&intent).as_bytes(),
                0o600,
                true,
            )?;
            let (confirmed, identity_rebuilt) = self
                .redeem_with_collision_rebuild(
                    &host_id,
                    intent,
                    previous.as_ref(),
                    asserted,
                    false,
                    renewal,
                    expected_host.is_some(),
                )
                .await?;
            Ok(if expected_host.is_some() {
                None
            } else {
                let mut status = self.status_with(Some(confirmed), true).await;
                if identity_rebuilt {
                    if let Some(o) = status.as_object_mut() {
                        o.insert("identity_rebuilt".into(), Value::Bool(true));
                    }
                }
                Some(status)
            })
        })
        .await
    }

    fn has_any_redemption_receipt(&self) -> bool {
        let Ok(entries) = std::fs::read_dir(&self.paths.private_dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                return false;
            };
            s.starts_with("redeemed-") && s.ends_with(".json")
        })
    }

    /// Only an unactivated host that has never stored a local entitlement or redemption receipt
    /// may automatically rebuild its identity once when the Authority explicitly rejects its
    /// credential with HTTP 403 `auth_forbidden`.
    fn can_auto_rebuild_for_auth_rejection(
        &self,
        previous: Option<&Previous>,
        err: &CragError,
    ) -> bool {
        previous.is_none()
            && !fsx::exists(&self.paths.entitlement_file)
            && !self.has_any_redemption_receipt()
            && err.code == "auth_forbidden"
            && err.status == Some(403)
            && matches!(
                err.recovery.as_deref(),
                Some("host_id_collision" | "not_activated")
            )
    }

    #[allow(clippy::too_many_arguments)]
    async fn redeem_with_collision_rebuild(
        &self,
        host_id: &str,
        intent: Value,
        previous: Option<&Previous>,
        asserted: Map<String, Value>,
        replay: bool,
        renewal: bool,
        expected_host: bool,
    ) -> CragResult<(Confirmed, bool)> {
        match self
            .finish(host_id, &intent, previous, asserted.clone(), replay)
            .await
        {
            Ok(c) => Ok((c, false)),
            Err(e) => {
                if renewal
                    || expected_host
                    || !self.can_auto_rebuild_for_auth_rejection(previous, &e)
                {
                    return Err(e);
                }
                let rebuilt = self.rebuild_device_identity("host_id_collision")?;
                self.credential(&rebuilt.host_id, true)?;
                let mut next = intent.as_object().cloned().unwrap_or_default();
                next.insert("host_id".into(), Value::String(rebuilt.host_id.clone()));
                let next = Value::Object(next);
                fsx::publish(
                    &self.env,
                    &self.paths.intent_file,
                    js::stringify(&next).as_bytes(),
                    0o600,
                    true,
                )?;
                let confirmed = self
                    .finish(&rebuilt.host_id, &next, None, asserted, false)
                    .await?;
                Ok((confirmed, true))
            }
        }
    }

    /// `preserveOtherLicense(vm)`: never replace a valid non-host grant.
    fn preserve_other_license(&self, vm: &Value) -> CragResult<()> {
        let lic = self.license.get_license(vm, true);
        if lic.valid() && lic.scope() != Some("host") {
            return Err(target_unready());
        }
        Ok(())
    }

    /// `orderTarget(hostId, vmId)`: resolve and fingerprint a shop activation target.
    pub async fn order_target(&self, host_id: &str, id: &str) -> CragResult<OrderTarget> {
        if !is_crag_order_vm_id(id) {
            return Err(target_unready());
        }
        let vm = self
            .find_target(id)
            .await?
            .filter(|v| vm_id(v) == id)
            .ok_or_else(target_unready)?;
        if !self
            .host
            .assert_ready(
                &vm,
                ReadyOpts {
                    allow_prepared: true,
                    reclaim: false,
                },
            )
            .await?
        {
            return Err(target_unready());
        }
        self.preserve_other_license(&vm)?;
        let machine_code = self.license.prepare_binding(&vm, true)?;
        let ids = self.license.target_ids(Some(&vm), true)?;
        let mut parts = vec![
            Value::String(host_id.into()),
            Value::String(machine_code.clone()),
            vm.get("owner_user_id").cloned().unwrap_or(Value::Null),
            Value::String(ids.payload_key_id.clone()),
        ];
        if js::truthy(vm.get("node_id")) {
            parts.push(vm.get("node_id").cloned().unwrap_or(Value::Null));
        }
        let fingerprint = sha_hex(&js::stringify(&Value::Array(parts)));
        Ok(OrderTarget {
            vm,
            machine_code,
            payload_key_id: ids.payload_key_id,
            issuer_id: ids.issuer_id,
            fingerprint,
        })
    }

    /// `pinOrderTarget(vmId)`.
    pub async fn pin_order_target(&self, id: &str) -> CragResult<String> {
        let host_id = self.identity()?;
        Ok(self.order_target(&host_id, id).await?.fingerprint)
    }

    /// `listOrderTargets()`.
    pub async fn list_order_targets(&self) -> CragResult<Vec<String>> {
        let ok = self.identity().and_then(|h| self.current(&h, None));
        if ok.is_err() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for vm in self.host.list_targets().await? {
            let id = vm_id(&vm).to_string();
            if !is_crag_order_vm_id(&id) {
                continue;
            }
            let r: CragResult<bool> = async {
                if !self
                    .host
                    .assert_ready(
                        &vm,
                        ReadyOpts {
                            allow_prepared: true,
                            reclaim: false,
                        },
                    )
                    .await?
                {
                    return Ok(false);
                }
                self.preserve_other_license(&vm)?;
                Ok(true)
            }
            .await;
            match r {
                Ok(true) => out.push(id),
                Ok(false) => {}
                Err(e) if e.code == "crag_subscription_target_unready" => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// `activateTarget({ orderId, target, authorize, claim, redeemed, onRedeemed })`.
    pub async fn activate_order(&self, a: OrderActivation) -> CragResult<super::roster::Bound> {
        self.exclusive(true, move || async move {
            let host_id = self.identity()?;
            let check_target = {
                let id = a.vm_id.clone();
                let fp = a.fingerprint.clone();
                let host = host_id.clone();
                let authorize = a.authorize.clone();
                let me: &HostSubscription = self;
                move || {
                    let id = id.clone();
                    let fp = fp.clone();
                    let host = host.clone();
                    let authorize = authorize.clone();
                    async move {
                        if let Some(f) = &authorize {
                            f().await?;
                        }
                        let resolved = me.order_target(&host, &id).await?;
                        if resolved.fingerprint != fp || me.identity()? != host {
                            return Err(fail("crag_subscription_target_changed", 409));
                        }
                        if let Some(f) = &authorize {
                            f().await?;
                        }
                        Ok(resolved)
                    }
                }
            };
            check_target().await?;
            if !a.redeemed {
                self.storage(true)?;
                let code = (a.claim)().await?;
                if !valid_voucher(&code) {
                    return Err(invalid_rights());
                }
                let resolved = check_target().await?;
                let ids = crate::license::TargetIds {
                    payload_key_id: resolved.payload_key_id.clone(),
                    issuer_id: resolved.issuer_id.clone(),
                };
                let standard = self.license.standard_enrollment(&ids, false)?;
                if let Some(p) = self.read_roster_intent()? {
                    if st(&p, "action") == Some("bind") && !p.contains_key("reissue") {
                        self.clear_roster_intent()?;
                    }
                }
                let mut raw = self.read_intent()?;
                let mut intent = Map::new();
                intent.insert("host_id".into(), Value::String(host_id.clone()));
                intent.insert("redemption_code".into(), Value::String(code.clone()));
                match &a.order_id {
                    Some(o) => intent.insert("order_id".into(), Value::String(o.clone())),
                    None => intent.insert(
                        "target_fingerprint".into(),
                        Value::String(a.fingerprint.clone()),
                    ),
                };
                let mut intent = Value::Object(intent);
                if let Some(saved) = &raw {
                    let same = saved.get("order_id") == intent.get("order_id")
                        && saved.get("target_fingerprint") == intent.get("target_fingerprint")
                        && saved.get("host_id").and_then(Value::as_str) == Some(host_id.as_str())
                        && saved.get("redemption_code").and_then(Value::as_str)
                            == Some(code.as_str());
                    if !same {
                        if saved.get("order_id").is_some()
                            || saved.get("target_fingerprint").is_some()
                        {
                            let cur = self.current(&host_id, None)?;
                            self.reconcile_stale_order_intent(&host_id, cur.as_ref())
                                .await?;
                            raw = None;
                        } else {
                            return Err(sync_pending());
                        }
                    } else {
                        intent = saved.clone();
                    }
                }
                if raw.is_none() {
                    let pending = self.read_roster_intent()?;
                    if a.order_id.is_none()
                        && pending.as_ref().and_then(|p| st(p, "action")) == Some("bind")
                    {
                        let cur = self.current(&host_id, None)?;
                        self.sync_roster(
                            &host_id,
                            &pending.unwrap_or_default(),
                            cur.as_ref(),
                            None,
                        )
                        .await?;
                    }
                    self.check_no_intent()?;
                    if self.current(&host_id, None)?.is_none()
                        && standard.contains_key("payload_key_id")
                    {
                        if let Some(o) = intent.as_object_mut() {
                            for (k, v) in &standard {
                                o.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    self.credential(&host_id, true)?;
                    fsx::publish(
                        &self.env,
                        &self.paths.intent_file,
                        js::stringify(&intent).as_bytes(),
                        0o600,
                        true,
                    )?;
                }
                let asserted = intent.get("payload_key_id").is_some()
                    || intent.get("issuer_public_key_id").is_some();
                if asserted
                    && (intent.get("payload_key_id") != standard.get("payload_key_id")
                        || intent.get("issuer_public_key_id")
                            != standard.get("issuer_public_key_id"))
                {
                    return Err(host_package_unready());
                }
                let cur = self.current(&host_id, None)?;
                self.finish(
                    &host_id,
                    &intent,
                    cur.as_ref(),
                    if asserted { standard } else { Map::new() },
                    raw.is_some(),
                )
                .await?;
                if let Some(f) = &a.on_redeemed {
                    f().await?;
                }
            }
            if let Some(pending) = self.read_roster_intent()? {
                if st(&pending, "action") == Some("bind") {
                    if pending.contains_key("reissue") {
                        let resolved = check_target().await?;
                        let cur = self.current(&host_id, Some(&resolved.vm))?;
                        self.sync_roster(&host_id, &pending, cur.as_ref(), Some(&resolved.vm))
                            .await?;
                    } else {
                        self.clear_roster_intent()?;
                    }
                }
            }
            self.check_no_intent()?;
            let cur = self.current(&host_id, None)?;
            self.refresh_expired(&host_id, cur, false, false).await?;
            let resolved = check_target().await?;
            let previous = self
                .current(&host_id, Some(&resolved.vm))?
                .ok_or_else(|| fail("host_subscription_inactive", 409))?;
            let check = check_target.clone();
            let recheck = move || -> super::BoxFut<'_, CragResult<Value>> {
                let check = check.clone();
                Box::pin(async move { Ok(check().await?.vm) })
            };
            let bound = self
                .bind_target(
                    &resolved.vm,
                    &host_id,
                    &previous,
                    &resolved.machine_code,
                    &resolved.payload_key_id,
                    super::roster::BindOpts {
                        allow_reissue: true,
                        check_target: Some(&recheck),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(bound)
        })
        .await
    }

    /// `activateVoucher(vmId, voucher)`.
    pub async fn activate_voucher(
        &self,
        id: &str,
        voucher: &str,
    ) -> CragResult<Option<LicenseView>> {
        let host_id = self.identity()?;
        let target = self.order_target(&host_id, id).await?;
        let v = voucher.to_string();
        let claim: crate::shop::AsyncClaim = Arc::new(move || {
            let v = v.clone();
            Box::pin(async move { Ok(v) })
        });
        let bound = self
            .activate_order(OrderActivation {
                order_id: None,
                vm_id: id.into(),
                fingerprint: target.fingerprint,
                redeemed: false,
                authorize: None,
                claim,
                on_redeemed: None,
            })
            .await?;
        Ok(bound.activated)
    }

    /// `redeemDeviceOrder(target, voucher, orderId)`: `target` = host id or device UUID.
    pub async fn redeem_device_order(
        &self,
        target: &str,
        voucher: &str,
        order_id: Option<&str>,
    ) -> CragResult<()> {
        let host_id = if is_digest(target) {
            Some(target.to_string())
        } else {
            uuid_to_host_id(target)
        };
        let Some(host_id) = host_id else {
            return Err(CragError::unavailable());
        };
        self.redeem(voucher, false, Some(&host_id), order_id)
            .await
            .map(|_| ())
    }

    /// `renewalProof()`.
    pub async fn renewal_proof(&self) -> CragResult<String> {
        let host_id = self.identity()?;
        self.check_no_intent()?;
        if self.current(&host_id, None)?.is_none() {
            return Err(fail("host_subscription_inactive", 409));
        }
        let key = self.credential(&host_id, false)?;
        let data = self
            .authority("renewal-proof", &host_id, Some(&key), None, true)
            .await?;
        let proof = data.get("proof").and_then(Value::as_str).unwrap_or("");
        let valid = proof.encode_utf16().count() <= 2048
            && proof.strip_prefix("CRAGRP1.").is_some_and(|rest| {
                let parts: Vec<&str> = rest.split('.').collect();
                parts.len() == 2
                    && parts.iter().all(|p| {
                        !p.is_empty()
                            && p.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    })
            });
        if !valid {
            return Err(invalid_rights());
        }
        Ok(proof.to_string())
    }

    /// `upgrade()`: move an H1 subscription onto the H2 roster.
    pub async fn upgrade(&self) -> CragResult<Value> {
        self.exclusive(false, move || async move {
            let host_id = self.identity()?;
            self.check_no_intent()?;
            let previous = self.current(&host_id, None)?.ok_or_else(target_unready)?;
            if previous.claims.version == 2 {
                let r = self
                    .replay_deferred_releases(&host_id, Some(&previous))
                    .await?;
                return Ok(self.status_with(r, true).await);
            }
            let targets = self.host.list_targets().await?;
            if !self
                .ready(
                    ReadyOpts {
                        allow_prepared: false,
                        reclaim: true,
                    },
                    &targets,
                )
                .await?
            {
                return Err(target_unready());
            }
            self.block_kvm_bindings().await?;
            let mut intent = Map::new();
            intent.insert("host_id".into(), Value::String(host_id.clone()));
            intent.insert("action".into(), Value::String("upgrade".into()));
            self.begin_roster_intent(&intent)?;
            let upgraded = self
                .sync_roster(&host_id, &intent, Some(&previous), None)
                .await?;
            let replayed = self
                .replay_deferred_releases(&host_id, Some(&upgraded.previous()))
                .await?;
            Ok(self
                .status_with(Some(replayed.unwrap_or(upgraded)), true)
                .await)
        })
        .await
    }

    /// `claimByOrder(orderId)`.
    pub async fn claim_by_order(&self, order_id: &str) -> CragResult<Value> {
        let order_id = order_id.to_string();
        self.exclusive(false, move || async move {
            if !valid_order_id(&order_id) {
                return Err(fail("crag_subscription_invalid_request", 400));
            }
            let mut host_id = self.identity()?;
            self.check_no_intent()?;
            self.storage(true)?;
            let mut previous = self.current(&host_id, None)?;
            self.credential(&host_id, true)?;
            let digest = self.package_digest()?;
            let enrollment = self.host_enrollment_identity(&digest)?;
            if !js::truthy(enrollment.get("payload_key_id"))
                || !js::truthy(enrollment.get("issuer_public_key_id"))
            {
                return Err(host_package_unready());
            }
            let mut body = Map::new();
            body.insert("order_id".into(), Value::String(order_id.clone()));
            for (k, v) in &enrollment {
                body.insert(k.clone(), v.clone());
            }
            let key = self.credential(&host_id, false)?;
            let mut identity_rebuilt = false;
            let data = match self
                .authority("claim-by-order", &host_id, Some(&key), Some(&body), true)
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    if !self.can_auto_rebuild_for_auth_rejection(previous.as_ref(), &e) {
                        return Err(e);
                    }
                    let rebuilt = self.rebuild_device_identity("host_id_collision")?;
                    host_id = rebuilt.host_id;
                    previous = None;
                    identity_rebuilt = true;
                    self.credential(&host_id, true)?;
                    let key = self.credential(&host_id, false)?;
                    self.authority("claim-by-order", &host_id, Some(&key), Some(&body), true)
                        .await?
                }
            };
            let confirmed = self.verify_rights(&host_id, &data, previous.as_ref(), None)?;
            fsx::publish(
                &self.env,
                &self.paths.entitlement_file,
                confirmed.code.as_bytes(),
                0o644,
                false,
            )?;
            let mut status = self.status_with(Some(confirmed), true).await;
            if identity_rebuilt {
                if let Some(o) = status.as_object_mut() {
                    o.insert("identity_rebuilt".into(), Value::Bool(true));
                }
            }
            Ok(status)
        })
        .await
    }

    /// `rebuildIdentity()`.
    pub async fn rebuild_identity(&self) -> CragResult<Value> {
        self.exclusive(true, move || async move {
            self.storage(true)?;
            self.rebuild_device_identity("host_id_collision")?;
            Ok(self.status_with(None, true).await)
        })
        .await
    }

    /// `unbind()`: retire this machine's subscription at the Authority, then drop local rights.
    pub async fn unbind(&self) -> CragResult<Value> {
        self.exclusive(false, move || async move {
            let host_id = self.identity()?;
            self.check_no_intent()?;
            if self.current(&host_id, None)?.is_none() {
                return Err(target_unready());
            }
            let key = self.credential(&host_id, false)?;
            let released = self
                .authority("unbind", &host_id, Some(&key), None, true)
                .await?;
            for f in [
                &self.paths.entitlement_file,
                &self.paths.marker,
                &self.paths.deferred_release_file,
            ] {
                fsx::remove(f)?;
            }
            let mut out = self.status_with(None, true).await;
            if let Some(o) = out.as_object_mut() {
                o.insert("released".into(), released);
            }
            Ok(out)
        })
        .await
    }

    /// `orders({ limit, offset })`.
    pub async fn orders(&self, limit: Option<i64>, offset: Option<i64>) -> CragResult<Value> {
        let safe_limit = limit.filter(|l| (1..=200).contains(l)).unwrap_or(50);
        let safe_offset = offset.filter(|o| (0..=1_000_000).contains(o)).unwrap_or(0);
        let host_id = self.identity()?;
        if self.optional_credential(&host_id)?.is_none() {
            let _ = self.status_with(None, true).await;
        }
        let mut extra = Map::new();
        extra.insert("limit".into(), Value::from(safe_limit));
        extra.insert("offset".into(), Value::from(safe_offset));
        let key = self.optional_credential(&host_id)?;
        let data = match self
            .authority("orders", &host_id, key.as_deref(), Some(&extra), true)
            .await
        {
            Ok(d) => d,
            Err(e) if e.code == "auth_forbidden" => {
                let _ = self.status_with(None, true).await;
                let key = self.optional_credential(&host_id)?;
                self.authority("orders", &host_id, key.as_deref(), Some(&extra), true)
                    .await?
            }
            Err(e) => return Err(e),
        };
        let pick = |k: &str, d: Value, ok: fn(&Value) -> bool| {
            data.get(k).filter(|v| ok(v)).cloned().unwrap_or(d)
        };
        Ok(json!({
            "host_id": pick("host_id", Value::String(host_id.clone()), Value::is_string),
            "product": pick("product", Value::String("crag-v2".into()), Value::is_string),
            "orders": pick("orders", json!([]), Value::is_array),
            "vouchers": pick("vouchers", json!([]), Value::is_array),
            "total": pick("total", json!(0), |v| js::safe_int(v).is_some()),
            "limit": pick("limit", json!(safe_limit), |v| js::safe_int(v).is_some()),
            "offset": pick("offset", json!(safe_offset), |v| js::safe_int(v).is_some()),
        }))
    }

    /// `migrate(fromHostInput, proofInput)`.
    pub async fn migrate(&self, from_host: &str, proof: &Value) -> CragResult<Value> {
        let from_host = from_host.to_string();
        let proof = proof.clone();
        self.exclusive(true, move || async move {
            let bad = || fail("crag_subscription_invalid_request", 400);
            let trimmed = crate::host_id::js_trim(&from_host).to_lowercase();
            let from = if is_digest(&trimmed) {
                Some(trimmed.clone())
            } else {
                uuid_to_host_id(&trimmed)
            };
            let Some(from) = from else { return Err(bad()) };
            let obj = match &proof {
                Value::String(s) => json!({ "proof": s }),
                Value::Object(_) => proof.clone(),
                _ => json!({}),
            };
            let mut body = Map::new();
            let ref_id = |s: &str| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            };
            if let Some(p) = obj
                .get("proof")
                .and_then(Value::as_str)
                .map(crate::host_id::js_trim)
                .filter(|p| !p.is_empty())
            {
                if p.starts_with("CRAGR1.") {
                    body.insert("proof_redemption_code".into(), Value::String(p.into()));
                } else if ref_id(p) {
                    body.insert("proof_order_id".into(), Value::String(p.into()));
                } else {
                    return Err(bad());
                }
            }
            if let Some(o) = obj
                .get("proof_order_id")
                .and_then(Value::as_str)
                .map(crate::host_id::js_trim)
                .filter(|p| !p.is_empty())
            {
                if !ref_id(o) {
                    return Err(bad());
                }
                body.insert("proof_order_id".into(), Value::String(o.into()));
            }
            if let Some(c) = obj
                .get("proof_redemption_code")
                .and_then(Value::as_str)
                .map(crate::host_id::js_trim)
                .filter(|p| !p.is_empty())
            {
                if !c.starts_with("CRAGR1.") {
                    return Err(bad());
                }
                body.insert("proof_redemption_code".into(), Value::String(c.into()));
            }
            if body.is_empty() {
                return Err(bad());
            }
            let host_id = self.identity()?;
            if from == host_id {
                return Err(bad());
            }
            self.check_no_intent()?;
            self.storage(true)?;
            let previous = self.current(&host_id, None)?;
            let dest_key = match self.optional_credential(&host_id)? {
                Some(k) => Some(k),
                None if !self.host_file_present()? && !self.key_file_present()? => {
                    Some(self.credential(&host_id, true)?)
                }
                None => None,
            };
            let mut extra = Map::new();
            extra.insert("from_host_id".into(), Value::String(from.clone()));
            extra.insert("to_host_id".into(), Value::String(host_id.clone()));
            for (k, v) in body {
                extra.insert(k, v);
            }
            let data = self
                .authority("migrate", &host_id, dest_key.as_deref(), Some(&extra), true)
                .await?;
            let mut confirmed = None;
            if let Some(r) = data
                .get("rights")
                .filter(|r| js::truthy(r.get("entitlement")))
            {
                let c = self.verify_rights(&host_id, r, previous.as_ref(), None)?;
                if !self.host_file_present()? && !self.key_file_present()? {
                    self.credential(&host_id, true)?;
                } else if !self.host_file_present()? {
                    fsx::publish(
                        &self.env,
                        &self.paths.host_file,
                        host_id.as_bytes(),
                        0o644,
                        true,
                    )?;
                }
                fsx::publish(
                    &self.env,
                    &self.paths.entitlement_file,
                    c.code.as_bytes(),
                    0o644,
                    false,
                )?;
                confirmed = Some(c);
            }
            let pick_s =
                |k: &str, d: &str| data.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
            let pick_n = |k: &str| {
                data.get(k)
                    .filter(|v| js::safe_int(v).is_some())
                    .cloned()
                    .unwrap_or(json!(0))
            };
            Ok(json!({
                "from_host_id": pick_s("from_host_id", &from),
                "to_host_id": pick_s("to_host_id", &host_id),
                "migrated_vouchers": pick_n("migrated_vouchers"),
                "migrated_orders": pick_n("migrated_orders"),
                "status": self.status_with(confirmed, true).await,
            }))
        })
        .await
    }

    /// `recover({ useCurrentPackage })`: resume an interrupted redemption / roster change.
    pub async fn recover(&self, use_current_package: bool) -> CragResult<()> {
        // Startup and leader takeover: a guest another process failed to deliver to is still
        // fenced on the old grant, and nothing here remembers it. The next retry pass checks
        // every running local KVM guest against its own state (#4793).
        self.lock().kvm_reconcile_due = true;
        self.host.forget_kvm_publications();
        let p = &self.paths;
        if !fsx::exists(&p.intent_file)
            && !fsx::exists(&p.roster_intent_file)
            && !fsx::exists(&p.marker)
            && !fsx::exists(&p.deferred_release_file)
        {
            return Ok(());
        }
        self.exclusive(false, move || async move {
            let p = &self.paths;
            if !fsx::exists(&p.intent_file) && !fsx::exists(&p.roster_intent_file) {
                if fsx::exists(&p.marker) {
                    fsx::remove(&p.marker)?;
                }
                if fsx::exists(&p.deferred_release_file) {
                    let host_id = self.identity()?;
                    let cur = self.current(&host_id, None)?;
                    self.replay_deferred_releases(&host_id, cur.as_ref())
                        .await?;
                }
                return Ok(());
            }
            let host_id = self.identity()?;
            if let Some(ri) = self.read_roster_intent()? {
                if st(&ri, "action") == Some("bind") && !ri.contains_key("reissue") {
                    self.clear_roster_intent()?;
                    return Ok(());
                }
                let cur = self.current(&host_id, None)?;
                let confirmed = self.sync_roster(&host_id, &ri, cur.as_ref(), None).await?;
                self.replay_deferred_releases(&host_id, Some(&confirmed.previous()))
                    .await?;
                return Ok(());
            }
            let raw = self.load(&p.intent_file, Some(0o600), MAX_REDEEM_INTENT_BYTES, None)?;
            let Some(raw) = raw else { return Ok(()) };
            let unverified = || fail("crag_subscription_recovery_unverified", 409);
            let mut intent = js::parse(&raw).ok_or_else(unverified)?;
            let Some(i) = intent.as_object().cloned() else {
                return Err(unverified());
            };
            if !st(&i, "host_id").is_some_and(is_digest)
                || !st(&i, "redemption_code").is_some_and(valid_voucher)
            {
                return Err(unverified());
            }
            let order_intent = i.contains_key("order_id") || i.contains_key("target_fingerprint");
            let pinned = i.contains_key("host_package_sha256");
            if pinned
                || i.contains_key("enrollment")
                || (!order_intent && i.contains_key("issuer_public_key_id"))
            {
                pinned_intent_kind(&intent)?;
            } else if !order_intent && js::sorted_keys(&i) != "host_id,redemption_code" {
                return Err(unverified());
            }
            if st(&i, "host_id") != Some(host_id.as_str()) {
                return Err(host_identity_changed());
            }
            if order_intent {
                return Ok(());
            }
            let previous = self.current(&host_id, None)?;
            let applied = self
                .applied_redemption(&host_id, &sha_hex(st(&i, "redemption_code").unwrap_or("")))?;
            if applied.is_none() {
                intent = self
                    .prepare_recovery(&host_id, intent, previous.as_ref(), use_current_package)
                    .await?;
            }
            if !pinned && previous.is_none() {
                self.package_digest()?;
            }
            let confirmed = self
                .finish(&host_id, &intent, previous.as_ref(), Map::new(), true)
                .await?;
            self.replay_deferred_releases(&host_id, Some(&confirmed.previous()))
                .await?;
            Ok(())
        })
        .await
    }

    /// `bind(vm)`: give a ready slot a seat.
    pub async fn bind(&self, vm: &Value) -> CragResult<u64> {
        let vm = vm.clone();
        self.exclusive(false, move || async move {
            if !self
                .host
                .assert_ready(
                    &vm,
                    ReadyOpts {
                        allow_prepared: true,
                        reclaim: false,
                    },
                )
                .await?
            {
                return Err(target_unready());
            }
            let host_id = self.identity()?;
            if let Some(p) = self.read_roster_intent()? {
                if st(&p, "action") == Some("bind") && !p.contains_key("reissue") {
                    self.clear_roster_intent()?;
                }
            }
            self.check_no_intent()?;
            let cur = self.current(&host_id, None)?;
            self.refresh_expired(&host_id, cur, false, false).await?;
            let previous = self.current(&host_id, Some(&vm))?;
            self.assert_active(previous.as_ref())?;
            let previous = previous.ok_or_else(CragError::unavailable)?;
            let machine = self.license.prepare_binding(&vm, true)?;
            let pk = self.license.target_ids(Some(&vm), true)?.payload_key_id;
            let b = self
                .bind_target(
                    &vm,
                    &host_id,
                    &previous,
                    &machine,
                    &pk,
                    super::roster::BindOpts {
                        allow_reissue: true,
                        ..Default::default()
                    },
                )
                .await?;
            Ok(b.seat)
        })
        .await
    }

    /// `authorizeInstall(vm, { allowLegacyReissue })`.
    pub async fn authorize_install(
        &self,
        vm: &Value,
        allow_legacy_reissue: bool,
    ) -> CragResult<Option<super::roster::Bound>> {
        let vm = vm.clone();
        self.exclusive(false, move || async move {
            if !vm
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(is_valid_vm_id)
            {
                return Err(target_unready());
            }
            let host_id = self.identity()?;
            if let Some(p) = self.read_roster_intent()? {
                if st(&p, "action") == Some("bind") && !p.contains_key("reissue") {
                    self.clear_roster_intent()?;
                }
            }
            self.check_no_intent()?;
            let cur = self.current(&host_id, None)?;
            let previous = self
                .refresh_expired(&host_id, cur, false, false)
                .await?
                .map(|c| c.previous());
            self.assert_active(previous.as_ref())?;
            let previous = previous.ok_or_else(CragError::unavailable)?;
            let license = self.license.get_license(&vm, true);
            let candidate = self.license.get_license(&vm, false);
            if !matches!(
                candidate.code(),
                Some(
                    "license_required"
                        | "license_payload_key_mismatch"
                        | "license_crag_host_over_quota"
                        | "license_binding_mismatch"
                )
            ) {
                return Err(target_unready());
            }
            if !allow_legacy_reissue && candidate.code() == Some("license_payload_key_mismatch") {
                return Err(fail("crag_subscription_migration_required", 409));
            }
            let permit =
                self.license
                    .release_candidate(&vm, Some(&host_id), !allow_legacy_reissue)?;
            let reissue_seat = previous
                .claims
                .roster()
                .iter()
                .find(|e| Some(&e.permit_sha256) == permit.as_ref())
                .map(|e| e.seat)
                .or_else(|| {
                    (license.valid() && license.scope() == Some("host"))
                        .then(|| license.seat())
                        .flatten()
                });
            if !allow_legacy_reissue && reissue_seat.is_some() {
                return Err(fail("crag_subscription_migration_required", 409));
            }
            let pk = self.license.target_ids(Some(&vm), false)?.payload_key_id;
            if allow_legacy_reissue {
                let machine = self.license.prepare_binding(&vm, false)?;
                let b = self
                    .bind_target(
                        &vm,
                        &host_id,
                        &previous,
                        &machine,
                        &pk,
                        super::roster::BindOpts {
                            install: true,
                            reissue_seat,
                            allow_reissue: true,
                            ..Default::default()
                        },
                    )
                    .await?;
                return Ok(Some(b));
            }
            self.bind_for_start(&vm, &previous, &host_id, &pk, true, None)
                .await?;
            Ok(None)
        })
        .await
    }

    /// `node_id` helper for callers.
    pub fn is_node_slot(vm: &Value) -> bool {
        vm_node(vm)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{MockFault, NOW_S, World};
    use crate::js;

    fn test_voucher(seed: u8) -> String {
        format!("CRAGR1.{}", js::b64url(&[seed; 32]))
    }

    #[tokio::test]
    async fn status_reports_credential_recovery_when_unactivated_host_gets_403() {
        // Case 1: local has no entitlement, has saved host_id + credential, Authority returns 403.
        let (world, sub, _, dir) = World::new("status-403-with-cred", vec![]);
        let host_id = sub.identity().unwrap();
        sub.credential(&host_id, true).unwrap();
        world.forbid_host(&host_id);

        let st = sub.status().await;
        assert_eq!(st["state"], "unredeemed");
        assert!(
            matches!(
                st["credential_recovery"].as_str(),
                Some("not_activated" | "host_id_collision")
            ),
            "expected credential_recovery to report collision/not_activated, got: {st}"
        );

        // Case 2: local has no entitlement and no credential yet, Authority still rejects status with 403.
        let (world2, sub2, _, dir2) = World::new("status-403-no-cred", vec![]);
        let host_id2 = sub2.identity().unwrap();
        world2.forbid_host(&host_id2);

        let st2 = sub2.status().await;
        assert_eq!(st2["state"], "unredeemed");
        assert!(
            matches!(
                st2["credential_recovery"].as_str(),
                Some("not_activated" | "host_id_collision")
            ),
            "expected credential_recovery without local cred on 403, got: {st2}"
        );

        // Case 3: 404 / 503 / 429 must NOT set credential_recovery.
        for fault in [
            MockFault::Http(404, Some("not_found")),
            MockFault::Http(503, None),
            MockFault::Http(429, None),
            MockFault::Network,
        ] {
            world2.set_fault(Some(fault));
            let st_err = sub2.status().await;
            assert!(
                st_err.get("credential_recovery").is_none(),
                "non-403 error must not report credential_recovery: {st_err}"
            );
        }

        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[tokio::test]
    async fn claim_by_order_auto_rebuilds_once_for_unactivated_host_on_403() {
        let (world, sub, _, dir) = World::new("claim-403-auto-rebuild", vec![]);
        let old_host_id = sub.identity().unwrap();
        sub.credential(&old_host_id, true).unwrap();
        world.forbid_host(&old_host_id);

        let out = sub
            .claim_by_order("ord_collision_test_1")
            .await
            .expect("unactivated host should auto-rebuild identity once and succeed");
        let new_host_id = sub.identity().unwrap();
        assert_ne!(new_host_id, old_host_id);
        assert_eq!(out["state"], "active");
        assert_eq!(out["host_id"], new_host_id);
        assert_eq!(out["identity_rebuilt"], true);

        let claim_calls: Vec<(String, String)> = world
            .call_hosts()
            .into_iter()
            .filter(|(action, _)| action == "claim-by-order")
            .collect();
        assert_eq!(claim_calls.len(), 2);
        assert_eq!(claim_calls[0].1, old_host_id);
        assert_eq!(claim_calls[1].1, new_host_id);

        // If the retry ALSO returns 403, stop after one retry (no loop).
        let (world2, sub2, _, dir2) = World::new("claim-403-retry-fails", vec![]);
        let initial_host_id = sub2.identity().unwrap();
        sub2.credential(&initial_host_id, true).unwrap();
        world2.reject_all_forbidden(true);

        let err = sub2
            .claim_by_order("ord_collision_test_2")
            .await
            .unwrap_err();
        assert_eq!(err.code, "auth_forbidden");
        let claim_calls2: Vec<_> = world2
            .call_hosts()
            .into_iter()
            .filter(|(action, _)| action == "claim-by-order")
            .collect();
        assert_eq!(claim_calls2.len(), 2, "must retry at most once");
        assert_ne!(claim_calls2[0].1, claim_calls2[1].1);

        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[tokio::test]
    async fn redeem_auto_rebuilds_once_for_unactivated_host_on_403() {
        let (world, sub, _, dir) = World::new("redeem-403-auto-rebuild", vec![]);
        let old_host_id = sub.identity().unwrap();
        sub.credential(&old_host_id, true).unwrap();
        world.forbid_host(&old_host_id);

        let out = sub
            .redeem(&test_voucher(9), false, None, None)
            .await
            .expect("unactivated host redeem should auto-rebuild once and succeed")
            .unwrap();
        let new_host_id = sub.identity().unwrap();
        assert_ne!(new_host_id, old_host_id);
        assert_eq!(out["state"], "active");
        assert_eq!(out["host_id"], new_host_id);
        assert_eq!(out["identity_rebuilt"], true);

        let redeem_calls: Vec<(String, String)> = world
            .call_hosts()
            .into_iter()
            .filter(|(action, _)| action == "redeem")
            .collect();
        assert_eq!(redeem_calls.len(), 2);
        assert_eq!(redeem_calls[0].1, old_host_id);
        assert_eq!(redeem_calls[1].1, new_host_id);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn host_with_existing_entitlement_never_auto_rebuilds_on_403() {
        for (name, expires_s) in [
            ("active-entitlement", Some(NOW_S + 86_400)),
            ("expired-entitlement", Some(NOW_S - 60)),
        ] {
            let (world, sub, _, dir) = World::new(&format!("keep-id-{name}"), vec![]);
            let host_id = sub.identity().unwrap();
            world.credit(2);
            world.set_expires_s(expires_s);
            let initial = sub.claim_by_order("ord_initial_1").await.unwrap();
            assert!(
                initial.get("identity_rebuilt").is_none(),
                "normal claim without collision must not report identity_rebuilt"
            );
            let entitlement_before =
                std::fs::read_to_string(&sub.paths().entitlement_file).unwrap();
            let cred_before = std::fs::read_to_string(&sub.paths().key_file).unwrap();

            // Now Authority rejects both requests and /recover with 403 -> recovery = host_id_collision.
            world.clear_calls();
            world.forbid_host(&host_id);

            let claim_err = sub.claim_by_order("ord_second_2").await.unwrap_err();
            assert_eq!(claim_err.code, "auth_forbidden");
            assert_eq!(claim_err.recovery.as_deref(), Some("host_id_collision"));
            assert_eq!(
                sub.identity().unwrap(),
                host_id,
                "claim_by_order must NEVER auto-rebuild when local entitlement exists ({name})"
            );
            assert_eq!(
                std::fs::read_to_string(&sub.paths().entitlement_file).unwrap(),
                entitlement_before
            );
            assert_eq!(
                std::fs::read_to_string(&sub.paths().key_file).unwrap(),
                cred_before
            );

            let redeem_err = sub
                .redeem(&test_voucher(11), false, None, None)
                .await
                .unwrap_err();
            assert_eq!(redeem_err.code, "auth_forbidden");
            assert_eq!(redeem_err.recovery.as_deref(), Some("host_id_collision"));
            assert_eq!(
                sub.identity().unwrap(),
                host_id,
                "redeem must NEVER auto-rebuild when local entitlement exists ({name})"
            );
            assert_eq!(
                std::fs::read_to_string(&sub.paths().entitlement_file).unwrap(),
                entitlement_before
            );

            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn non_auth_errors_never_trigger_auto_rebuild() {
        for (idx, fault) in [
            MockFault::Network,
            MockFault::Http(429, None),
            MockFault::Http(500, None),
            MockFault::Http(502, None),
            MockFault::Http(503, None),
            MockFault::Http(404, Some("not_found")),
            MockFault::Http(404, Some("redeem_unavailable")),
        ]
        .into_iter()
        .enumerate()
        {
            let (world, sub, _, dir) = World::new(&format!("no-rebuild-non-403-{idx}"), vec![]);
            let host_id = sub.identity().unwrap();
            let cred_before = sub.credential(&host_id, true).unwrap();
            world.set_fault(Some(fault.clone()));

            assert!(sub.claim_by_order("ord_fault_test").await.is_err());
            assert_eq!(sub.identity().unwrap(), host_id, "claim fault: {fault:?}");
            assert_eq!(
                sub.credential(&host_id, false).unwrap(),
                cred_before,
                "claim cred fault: {fault:?}"
            );
            assert_eq!(
                world
                    .call_hosts()
                    .iter()
                    .filter(|(a, _)| a == "claim-by-order")
                    .count(),
                1,
                "claim must not retry on {fault:?}"
            );

            world.clear_calls();
            assert!(
                sub.redeem(&test_voucher(13), false, None, None)
                    .await
                    .is_err()
            );
            assert_eq!(sub.identity().unwrap(), host_id, "redeem fault: {fault:?}");
            assert_eq!(
                sub.credential(&host_id, false).unwrap(),
                cred_before,
                "redeem cred fault: {fault:?}"
            );
            assert_eq!(
                world
                    .call_hosts()
                    .iter()
                    .filter(|(a, _)| a == "redeem")
                    .count(),
                1,
                "redeem must not retry on {fault:?}"
            );

            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn manual_rebuild_changes_identity_without_saved_host_file_and_keeps_gemini_dir_isolated()
    {
        let (world, sub, _, dir) = World::new("manual-rebuild-isolation", vec![]);
        let gemini_pub = dir.join("crag-gemini-subscription").join("public");
        let gemini_priv = dir.join("crag-gemini-subscription").join("private");
        std::fs::create_dir_all(&gemini_pub).unwrap();
        std::fs::create_dir_all(&gemini_priv).unwrap();
        let gemini_host_file = gemini_pub.join("host_id");
        let gemini_cred_file = gemini_priv.join("credential");
        std::fs::write(&gemini_host_file, "a".repeat(64)).unwrap();
        std::fs::write(&gemini_cred_file, "gemini-cred-marker").unwrap();

        let original_host_id = sub.identity().unwrap();
        assert!(!sub.host_file_present().unwrap());
        world.forbid_host(&original_host_id);

        let rebuilt = sub.rebuild_identity().await.unwrap();
        let new_host_id = sub.identity().unwrap();
        assert_ne!(
            new_host_id, original_host_id,
            "rebuild must generate a different host_id even before host_file was saved"
        );
        assert_eq!(rebuilt["host_id"], new_host_id);
        assert!(rebuilt.get("credential_recovery").is_none());

        // CRAG Gemini files must be completely untouched.
        assert_eq!(
            std::fs::read_to_string(&gemini_host_file).unwrap(),
            "a".repeat(64)
        );
        assert_eq!(
            std::fs::read_to_string(&gemini_cred_file).unwrap(),
            "gemini-cred-marker"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
