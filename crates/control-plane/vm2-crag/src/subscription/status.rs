//! `status()` (crag-subscription.mjs:1340-1520): the panel's view of the host subscription —
//! identity, signed rights, Authority metadata, seat counts, slot readiness and the runtime
//! inventory — degrading to an `unavailable` shape that still shows the device identity.

use super::rights::{Confirmed, LocalRights, available_seats, projection};
use super::{HostSubscription, ReadyOpts, SnapshotArgs, vm_id};
use crate::error::CragResult;
use crate::fsx;
use crate::js;
use serde_json::{Map, Value};

fn put(m: &mut Map<String, Value>, k: &str, v: Value) {
    m.insert(k.into(), v);
}

/// `ENABLED_PROBE_CONCURRENCY` (crag-subscription.mjs:32).
pub const ENABLED_PROBE_CONCURRENCY: usize = 8;

/// Collation of `a.localeCompare(b)` approximated for slot ids (case-insensitive first).
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

impl HostSubscription {
    /// `ready(opts, targets)`.
    pub(crate) async fn ready(&self, opts: ReadyOpts, targets: &[Value]) -> CragResult<bool> {
        for vm in targets {
            match self.host.assert_ready(vm, opts).await {
                Ok(false) => {}
                Ok(true) => return Ok(true),
                Err(e) if e.code == "crag_subscription_target_unready" => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// `countEnabledSlots(vms, opts)` (crag-subscription.mjs:1320-1338): up to
    /// `ENABLED_PROBE_CONCURRENCY` (8, :32) probes run at once; any probe failure voids the count
    /// and stops starting new probes.
    ///
    /// PANELPERF: the chunks used to be awaited one future after another (`for f in futs { f.await
    /// }`), so 37 slots ran their Docker / guest checks strictly in series (~59 s in production).
    async fn count_enabled_slots(&self, vms: &[Value], opts: ReadyOpts) -> CragResult<Option<u64>> {
        let mut probes: Vec<super::BoxFut<'_, CragResult<bool>>> = Vec::new();
        for vm in vms {
            if let Some(f) = self.host.is_slot_enabled(vm, opts) {
                probes.push(f);
            }
        }
        count_enabled(probes).await.map(Some)
    }

    /// `runtimeStatus(rights)`: `Ok(None)` = the rights moved while probing (retry).
    async fn runtime_status(
        &self,
        rights: Option<&LocalRights>,
    ) -> CragResult<Option<Map<String, Value>>> {
        let mut result = Map::new();
        if !self.host.has_runtime_inventory() {
            return Ok(Some(result));
        }
        let args = match rights {
            Some(r) => SnapshotArgs {
                host_id: Some(r.host_id.clone()),
                claims: r.claims.clone(),
                pending: r.pending,
                ..Default::default()
            },
            None => SnapshotArgs {
                pending: true,
                ..Default::default()
            },
        };
        if let Ok(snap) = self.host.runtime_snapshot(args).await {
            result.insert("runtime".into(), snap.raw);
        }
        if let Some(r) = rights {
            if !r.unchanged(&self.read_local_rights()?) {
                return Ok(None);
            }
        }
        Ok(Some(result))
    }

    /// `status()`.
    pub async fn status(&self) -> Value {
        self.status_with(None, true).await
    }

    pub(crate) async fn status_with(&self, confirmed: Option<Confirmed>, may_retry: bool) -> Value {
        Box::pin(self.status_inner(confirmed, may_retry)).await
    }

    async fn status_inner(&self, mut confirmed: Option<Confirmed>, may_retry: bool) -> Value {
        let mut targets: Option<Vec<Value>> = None;
        let mut inventory = Map::new();
        let mut target_probe_failed = false;
        let mut credential_recovery: Option<String> = None;
        match self.host.list_targets().await {
            Ok(t) => {
                if self.host.has_local_crag_slot_filter() {
                    let mut activated: Vec<(f64, String, Value)> = Vec::new();
                    for vm in t.iter().filter(|vm| self.host.is_local_crag_slot(vm)) {
                        let lic = self.license.get_license(vm, true);
                        let exp = lic.expires_at().cloned().unwrap_or(Value::Null);
                        if lic.valid() && js::safe_time(&exp).is_some() {
                            let mut o = Map::new();
                            put(&mut o, "vm_id", Value::String(vm_id(vm).into()));
                            put(
                                &mut o,
                                "scope",
                                lic.0.get("scope").cloned().unwrap_or(Value::Null),
                            );
                            put(&mut o, "expires_at", exp.clone());
                            activated.push((
                                exp.as_f64().unwrap_or(0.0),
                                vm_id(vm).into(),
                                Value::Object(o),
                            ));
                        }
                    }
                    activated
                        .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| locale_cmp(&a.1, &b.1)));
                    put(
                        &mut inventory,
                        "activated_slots",
                        Value::Array(activated.into_iter().map(|x| x.2).collect()),
                    );
                }
                targets = Some(t);
            }
            Err(_) => target_probe_failed = true,
        }
        let main: CragResult<Value> = async {
            let local = self.read_local_rights()?;
            let host_id = local.host_id.clone();
            let reclaim_pending_count = self
                .read_deferred_releases(&host_id)?
                .iter()
                .filter(|e| e.get("proven") == Some(&Value::Bool(true)))
                .count();
            if let Err(e) = self.ensure_credential(&host_id).await {
                if let Some(r) = e.recovery.filter(|r| r != "unavailable") {
                    credential_recovery = Some(r);
                }
            }
            if self.host_file_present()? {
                self.credential(&host_id, false)?;
            }
            let claims = local.claims.clone();
            let pending = local.pending;
            let now_ms = self.env.now_ms();
            let needs_refresh = claims
                .as_ref()
                .is_some_and(|c| (c.expires_at as i64).saturating_mul(1000) <= now_ms);
            if needs_refresh && !pending && confirmed.is_none() && may_retry {
                if let Ok(c) = self.refresh_expired_entitlement(false).await {
                    confirmed = c;
                }
                if !local.unchanged(&self.read_local_rights()?) {
                    return Ok(self.status_with(confirmed, false).await);
                }
            }
            let mut rights = Map::new();
            if let Some(c) = &claims {
                put(
                    &mut rights,
                    "reclaim_supported",
                    Value::Bool(c.version == 2),
                );
            }
            if !pending && !needs_refresh {
                let previous = local.previous.clone();
                if let (Some(c), Some(p)) = (&claims, &previous) {
                    if let Some(r) = confirmed
                        .as_ref()
                        .filter(|x| x.code == p.code)
                        .and_then(|x| x.rights.clone())
                    {
                        rights = r;
                    } else {
                        let attempt: CragResult<Option<Value>> = async {
                            let key = self.credential(&host_id, false)?;
                            let remote = self
                                .authority("status", &host_id, Some(&key), None, true)
                                .await?;
                            let ent = remote.get("entitlement");
                            if ent.and_then(Value::as_str) == Some(p.code.as_str()) {
                                rights = projection(&remote, c)?;
                            } else if js::truthy(ent) && !self.exclusive_active() {
                                let next = self.verify_rights(&host_id, &remote, Some(p), None)?;
                                if next.claims.revision > p.claims.revision
                                    && local.unchanged(&self.read_local_rights()?)
                                    && self.read_roster_intent()?.is_none()
                                    && self
                                        .load(
                                            &self.paths.intent_file,
                                            Some(0o600),
                                            super::files::MAX_REDEEM_INTENT_BYTES,
                                            None,
                                        )?
                                        .is_none()
                                {
                                    fsx::publish(
                                        &self.env,
                                        &self.paths.entitlement_file,
                                        next.code.as_bytes(),
                                        0o644,
                                        false,
                                    )?;
                                    self.sync_online_bindings(false).await?;
                                    if may_retry {
                                        return Ok(Some(self.status_with(Some(next), false).await));
                                    }
                                }
                            }
                            Ok(None)
                        }
                        .await;
                        match attempt {
                            Ok(Some(v)) => return Ok(v),
                            Ok(None) => {}
                            Err(e) => {
                                if let Some(r) = e.recovery.filter(|r| r != "unavailable") {
                                    credential_recovery = Some(r);
                                }
                            }
                        }
                    }
                } else if claims.is_none() && confirmed.is_none() && !self.exclusive_active() {
                    let attempt: CragResult<Option<Value>> = async {
                        let key = self.optional_credential(&host_id)?;
                        let remote = self
                            .authority("status", &host_id, key.as_deref(), None, true)
                            .await?;
                        if js::truthy(remote.get("entitlement")) {
                            let next = self.verify_rights(&host_id, &remote, None, None)?;
                            if local.unchanged(&self.read_local_rights()?)
                                && self.read_roster_intent()?.is_none()
                                && self
                                    .load(
                                        &self.paths.intent_file,
                                        Some(0o600),
                                        super::files::MAX_REDEEM_INTENT_BYTES,
                                        None,
                                    )?
                                    .is_none()
                            {
                                self.store_adopted(&host_id, &next)?;
                                self.sync_online_bindings(false).await?;
                                let _ = self.recover_credential(&host_id).await;
                                if may_retry {
                                    return Ok(Some(self.status_with(Some(next), false).await));
                                }
                            }
                        }
                        Ok(None)
                    }
                    .await;
                    match attempt {
                        Ok(Some(v)) => return Ok(v),
                        Ok(None) => {}
                        Err(e) => {
                            if let Some(r) = e.recovery.filter(|r| r != "unavailable") {
                                credential_recovery = Some(r);
                            } else if e.code == "auth_forbidden" {
                                credential_recovery = Some("not_activated".into());
                            }
                        }
                    }
                }
            }
            let now_s = self.env.now_s();
            let expired = claims
                .as_ref()
                .is_some_and(|c| (c.expires_at as i64) <= now_s);
            let mut total_slots: Option<usize> = None;
            let mut enabled_slots: Option<u64> = None;
            let mut upgrade_available = false;
            let mut target_ready = false;
            let probe: CragResult<()> = async {
                if let Some(t) = &targets {
                    if self.host.has_subscription_slot_filter() {
                        total_slots = Some(
                            t.iter()
                                .filter(|vm| self.host.is_subscription_slot(vm))
                                .count(),
                        );
                    }
                    target_ready = !pending
                        && self
                            .ready(
                                ReadyOpts {
                                    allow_prepared: true,
                                    reclaim: false,
                                },
                                t,
                            )
                            .await?;
                    if claims.as_ref().is_some_and(|c| c.version == 1) && !pending {
                        upgrade_available = self
                            .ready(
                                ReadyOpts {
                                    allow_prepared: false,
                                    reclaim: true,
                                },
                                t,
                            )
                            .await?;
                    }
                    if self.host.has_slot_enabled_probe()
                        && (claims.is_some() || self.host.has_subscription_slot_filter())
                    {
                        let list: &[Value] = if claims.is_some() && !pending { t } else { &[] };
                        enabled_slots = self
                            .count_enabled_slots(
                                list,
                                ReadyOpts {
                                    allow_prepared: false,
                                    reclaim: claims.as_ref().is_some_and(|c| c.version == 2),
                                },
                            )
                            .await?;
                    }
                }
                Ok(())
            }
            .await;
            if probe.is_err() {
                target_probe_failed = true;
            }
            let runtime = self.runtime_status(Some(&local)).await?;
            if runtime.is_none() && may_retry {
                return Ok(self.status_with(confirmed, false).await);
            }
            let mut out = Map::new();
            put(&mut out, "ready", Value::Bool(target_ready));
            put(&mut out, "host_id", Value::String(host_id.clone()));
            if let Some(u) = &local.uuid {
                put(&mut out, "device_uuid", Value::String(u.clone()));
            }
            put(
                &mut out,
                "identity_source",
                Value::String(local.source.into()),
            );
            if target_probe_failed {
                put(&mut out, "target_probe_failed", Value::Bool(true));
            }
            if let Some(r) = &credential_recovery {
                put(&mut out, "credential_recovery", Value::String(r.clone()));
            }
            let state = if pending {
                "sync_pending"
            } else if claims.is_some() {
                if expired { "expired" } else { "active" }
            } else {
                "unredeemed"
            };
            put(&mut out, "state", Value::String(state.into()));
            if let Some(c) = &claims {
                put(&mut out, "slot_limit", c.slot_limit.to_json());
                put(&mut out, "expires_at", Value::from(c.expires_at));
                put(&mut out, "revision", Value::from(c.revision));
            }
            for (k, v) in &rights {
                put(&mut out, k, v.clone());
            }
            let seats = if pending || runtime.is_none() {
                Value::Null
            } else {
                available_seats(claims.as_ref(), &rights, claims.is_some() && !expired)
            };
            put(&mut out, "available_seats", seats);
            put(
                &mut out,
                "reclaim_pending_count",
                Value::from(reclaim_pending_count),
            );
            for (k, v) in &inventory {
                put(&mut out, k, v.clone());
            }
            if let Some(t) = &targets {
                put(&mut out, "vm_count", Value::from(t.len()));
            }
            if let Some(n) = total_slots {
                put(&mut out, "total_slots", Value::from(n));
            }
            if let Some(n) = enabled_slots {
                put(&mut out, "enabled_slots", Value::from(n));
            }
            if upgrade_available {
                put(&mut out, "upgrade_available", Value::Bool(true));
            }
            let sync = self.kvm_sync_pending();
            if !sync.is_empty() {
                put(
                    &mut out,
                    "kvm_sync_pending",
                    Value::Array(
                        sync.into_iter()
                            .map(|(vm, e)| {
                                serde_json::json!({ "vm_id": vm, "state": e.state.as_str(), "code": e.code })
                            })
                            .collect(),
                    ),
                );
            }
            for (k, v) in runtime.unwrap_or_default() {
                put(&mut out, &k, v);
            }
            Ok(Value::Object(out))
        }
        .await;
        match main {
            Ok(v) => v,
            Err(_) => {
                let identity = self.device_identity().ok();
                let mut out = Map::new();
                put(&mut out, "ready", Value::Bool(false));
                put(&mut out, "state", Value::String("unavailable".into()));
                if let Some(i) = &identity {
                    put(&mut out, "host_id", Value::String(i.host_id.clone()));
                    if let Some(u) = &i.uuid {
                        put(&mut out, "device_uuid", Value::String(u.clone()));
                    }
                    put(&mut out, "identity_source", Value::String(i.source.into()));
                }
                put(&mut out, "available_seats", Value::Null);
                if target_probe_failed {
                    put(&mut out, "target_probe_failed", Value::Bool(true));
                }
                for (k, v) in &inventory {
                    put(&mut out, k, v.clone());
                }
                if let Some(t) = &targets {
                    put(&mut out, "vm_count", Value::from(t.len()));
                }
                if let Ok(Some(rt)) = self.runtime_status(None).await {
                    for (k, v) in rt {
                        put(&mut out, &k, v);
                    }
                }
                Value::Object(out)
            }
        }
    }
}

/// The worker pool of `countEnabledSlots`: at most [`ENABLED_PROBE_CONCURRENCY`] probes in
/// flight; the first failure is returned and nothing new starts after it.
pub(crate) async fn count_enabled(
    probes: Vec<super::BoxFut<'_, CragResult<bool>>>,
) -> CragResult<u64> {
    use futures_util::StreamExt as _;
    let mut probes = futures_util::stream::iter(probes).buffer_unordered(ENABLED_PROBE_CONCURRENCY);
    let mut enabled = 0u64;
    while let Some(r) = probes.next().await {
        if r? {
            enabled += 1;
        }
    }
    Ok(enabled)
}

#[tokio::test(start_paused = true)]
async fn enabled_probes_bound_large_fleet_latency() {
    let start = tokio::time::Instant::now();
    let probes: Vec<super::BoxFut<'_, CragResult<bool>>> = (0..400)
        .map(|i| -> super::BoxFut<'_, CragResult<bool>> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Ok(i % 2 == 0)
            })
        })
        .collect();
    assert_eq!(count_enabled(probes).await.unwrap(), 200);
    assert!(
        start.elapsed().as_millis() < 4000,
        "elapsed={:?}",
        start.elapsed()
    );
}
