//! The shop's leader-only polling loops (server.mjs:3475-3510) as vm2-jobs tasks, with Node's
//! cadence: activation every 2 s (only while auto-activation is on), order expiry every 60 s
//! (CRAG and Gemini shops), catalog warm-up every 5 minutes (not under `KIN_CRS_MOCK=1`), each
//! first run immediately. One order per tick, single-flight (a tick during a run is dropped, as
//! Node's `processing` / `expiring` flags do), and the activation lease (120 s) bounds a run.
//! The host-subscription expiry refresh (15 s, `refreshExpiredEntitlement`) is registered here
//! too because Node starts it in the same block.

use super::ShopService;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

pub const ACTIVATION_EVERY: Duration = Duration::from_secs(2);
pub const EXPIRY_EVERY: Duration = Duration::from_secs(60);
pub const WARM_EVERY: Duration = Duration::from_secs(5 * 60);
pub const SUBSCRIPTION_REFRESH_EVERY: Duration = Duration::from_secs(15);

/// Register the shop loops. `gemini` is the Gemini shop (expiry + warm only).
pub fn register(
    runner: &Arc<JobRunner>,
    crag: Arc<ShopService>,
    gemini: Option<Arc<ShopService>>,
    crs_mock: bool,
) {
    if crag.config().activation_enabled && !crs_mock {
        let shop = Arc::clone(&crag);
        runner.register(
            JobSpec::leader("crag_shop_activation", ACTIVATION_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(super::ACTIVATION_LEASE as u64 + 30)),
            move |_ctx: JobCtx| -> JobFuture {
                let shop = Arc::clone(&shop);
                Box::pin(async move {
                    shop.poll_activation().await.map_err(|e| {
                        tracing::warn!(target: "crag-shop", code = %e.code, "activation polling deferred");
                        e.code
                    })?;
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
    let shops: Vec<Arc<ShopService>> = std::iter::once(Arc::clone(&crag))
        .chain(gemini.clone())
        .collect();
    {
        let shops = shops.clone();
        runner.register(
            JobSpec::leader("crag_shop_order_expiry", EXPIRY_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(55)),
            move |_ctx: JobCtx| -> JobFuture {
                let shops = shops.clone();
                Box::pin(async move {
                    // Both shops each tick; one failing does not skip the other (Node fires both).
                    let mut failed = None;
                    for s in &shops {
                        if let Err(e) = s.poll_order_expiry().await {
                            tracing::warn!(target: "crag-shop", code = %e.code, "order expiry deferred");
                            failed = Some(e.code);
                        }
                    }
                    match failed {
                        Some(c) => Err(c),
                        None => Ok(JobOutcome::Done),
                    }
                })
            },
        );
    }
    if !crs_mock {
        runner.register(
            JobSpec::leader("crag_shop_catalog_warm", WARM_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(60)),
            move |_ctx: JobCtx| -> JobFuture {
                let shops = shops.clone();
                Box::pin(async move {
                    for s in &shops {
                        s.warm_plans().await;
                    }
                    Ok(JobOutcome::Done)
                })
            },
        );
    }
}

/// `setInterval(refresh, 15_000)` of `cragSubscription.refreshExpiredEntitlement()`, plus the
/// re-delivery of the host grant to KVM guests whose last delivery failed (#4793).
pub fn register_subscription_refresh(
    runner: &Arc<JobRunner>,
    sub: Arc<crate::subscription::HostSubscription>,
) {
    runner.register(
        JobSpec::leader("crag_subscription_expiry_refresh", SUBSCRIPTION_REFRESH_EVERY)
            .initial_delay(Duration::ZERO)
            .timeout(Duration::from_secs(30)),
        move |_ctx: JobCtx| -> JobFuture {
            let sub = Arc::clone(&sub);
            Box::pin(async move {
                let refreshed = sub.refresh_expired_entitlement(false).await;
                if let Err(e) = sub.retry_failed_kvm_bindings().await {
                    tracing::warn!(target: "crag-subscription", code = %e.code, "KVM guest license retry deferred");
                }
                if let Err(e) = refreshed {
                    tracing::warn!(target: "crag-subscription", code = %e.code, "expired quota refresh deferred");
                    return Err(e.code);
                }
                Ok(JobOutcome::Done)
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use crate::error::{CragError, CragResult};
    use crate::license::{
        ActivateOpts, HostClaims, LicenseBackend, LicenseError, LicenseView, TargetIds,
    };
    use crate::subscription::{
        BoxFut, HostSubscription, KvmSyncState, ReadyOpts, RuntimeSnapshot, SnapshotArgs,
        SubscriptionConfig, SubscriptionHost,
    };
    use serde_json::{Map, Value, json};
    use std::collections::{HashMap, VecDeque};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use vm2_jobs::{JobRunner, TriggerResult};

    /// What one delivery into a guest does.
    #[derive(Clone, Copy)]
    enum Outcome {
        Fail,
        NotDelivered,
        Hang,
    }

    /// Running local KVM slots; each delivery takes the next scripted outcome, then succeeds.
    struct Host {
        targets: Vec<&'static str>,
        script: Mutex<HashMap<String, VecDeque<Outcome>>>,
        publishes: Mutex<HashMap<String, u32>>,
        forgets: Mutex<u32>,
    }

    impl Host {
        fn new(targets: Vec<&'static str>, script: &[(&str, &[Outcome])]) -> Arc<Self> {
            Arc::new(Self {
                targets,
                script: Mutex::new(
                    script
                        .iter()
                        .map(|(id, o)| (id.to_string(), o.iter().copied().collect()))
                        .collect(),
                ),
                publishes: Mutex::new(HashMap::new()),
                forgets: Mutex::new(0),
            })
        }
        fn publishes(&self, id: &str) -> u32 {
            self.publishes.lock().unwrap().get(id).copied().unwrap_or(0)
        }
    }

    impl SubscriptionHost for Host {
        fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>> {
            Box::pin(async {
                Ok(self
                    .targets
                    .iter()
                    .map(
                        |id| json!({ "id": id, "status": "running", "runtime": { "type": "kvm" } }),
                    )
                    .collect())
            })
        }
        fn assert_ready<'a>(&'a self, _: &'a Value, _: ReadyOpts) -> BoxFut<'a, CragResult<bool>> {
            unimplemented!()
        }
        fn publish_kvm_binding<'a>(
            &'a self,
            vm: &'a Value,
            _: bool,
        ) -> BoxFut<'a, CragResult<bool>> {
            Box::pin(async move {
                let id = vm["id"].as_str().unwrap().to_string();
                *self
                    .publishes
                    .lock()
                    .unwrap()
                    .entry(id.clone())
                    .or_insert(0) += 1;
                let next = self
                    .script
                    .lock()
                    .unwrap()
                    .get_mut(&id)
                    .and_then(VecDeque::pop_front);
                match next {
                    Some(Outcome::Fail) => {
                        Err(CragError::new("crag_subscription_projection_failed", 503))
                    }
                    Some(Outcome::NotDelivered) => Ok(false),
                    Some(Outcome::Hang) => std::future::pending().await,
                    None => Ok(true),
                }
            })
        }
        fn block_kvm_binding<'a>(&'a self, _: &'a Value) -> BoxFut<'a, CragResult<bool>> {
            unimplemented!()
        }
        fn publish_cluster_binding<'a>(
            &'a self,
            _: &'a Value,
            _: bool,
        ) -> BoxFut<'a, CragResult<bool>> {
            unimplemented!()
        }
        fn hold_publications(&self) -> Box<dyn FnOnce() + Send> {
            Box::new(|| {})
        }
        fn forget_kvm_publications(&self) {
            *self.forgets.lock().unwrap() += 1;
        }
        fn vm_lock_busy(&self, _: &str) -> bool {
            false
        }
        fn resolve_dataplane(&self, _: &Value) -> String {
            "crag".into()
        }
        fn runtime_snapshot(&self, _: SnapshotArgs) -> BoxFut<'_, CragResult<RuntimeSnapshot>> {
            unimplemented!()
        }
        fn confirm_reclaimable_stop<'a>(&'a self, _: &'a Value) -> BoxFut<'a, bool> {
            unimplemented!()
        }
    }

    /// Every slot holds a valid host-subscription permit.
    struct License;

    impl LicenseBackend for License {
        fn verify_host_entitlement(
            &self,
            _: &str,
            _: &str,
            _: bool,
            _: Option<&Value>,
        ) -> Result<HostClaims, LicenseError> {
            unimplemented!()
        }
        fn target_ids(&self, _: Option<&Value>, _: bool) -> Result<TargetIds, LicenseError> {
            unimplemented!()
        }
        fn get_license(&self, _: &Value, _: bool) -> LicenseView {
            LicenseView(json!({ "valid": true, "scope": "host" }))
        }
        fn prepare_binding(&self, _: &Value, _: bool) -> Result<String, LicenseError> {
            unimplemented!()
        }
        fn activate_binding(
            &self,
            _: &Value,
            _: &str,
            _: &ActivateOpts,
        ) -> Result<LicenseView, LicenseError> {
            unimplemented!()
        }
        fn release_candidate(
            &self,
            _: &Value,
            _: Option<&str>,
            _: bool,
        ) -> Result<Option<String>, LicenseError> {
            Ok(Some("0".repeat(64)))
        }
        fn remove_reclaimed_permit(&self, _: &Value, _: &str) -> CragResult<bool> {
            unimplemented!()
        }
        fn host_package_digest(&self) -> CragResult<String> {
            unimplemented!()
        }
        fn standard_enrollment(&self, _: &TargetIds, _: bool) -> CragResult<Map<String, Value>> {
            unimplemented!()
        }
    }

    struct NoFetch;

    impl crate::fetch::Fetch for NoFetch {
        fn fetch(
            &self,
            _: crate::fetch::FetchRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<crate::fetch::FetchResponse, crate::fetch::FetchError>,
                    > + Send
                    + '_,
            >,
        > {
            unimplemented!()
        }
    }

    fn host_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vm2-crag-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let public = dir.join("crag-subscription").join("public");
        std::fs::create_dir_all(&public).unwrap();
        let host_file = public.join("host_id");
        std::fs::write(&host_file, "h".repeat(64)).unwrap();
        std::fs::set_permissions(&host_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        dir
    }

    /// One control-plane process: the subscription over `dir` and its 15 s job.
    fn process(dir: &Path, host: &Arc<Host>) -> (Arc<HostSubscription>, Arc<JobRunner>) {
        let none = PathBuf::from("/nonexistent");
        let sub = Arc::new(
            HostSubscription::new(
                SubscriptionConfig {
                    project_root: dir.to_path_buf(),
                    kin_data_dir: Some(dir.to_path_buf()),
                    origin: crate::authority::AUTHORITY.into(),
                    sources: crate::host_id::IdentitySources {
                        machine_id_files: None,
                        net_directory: none.clone(),
                        dmi_uuid_file: none.clone(),
                        cpu_info_file: none.clone(),
                        host_id_mount: none.clone(),
                        native_machine_ids: Vec::new(),
                        containerized: false,
                    },
                },
                crate::env::HostEnv::harness("kvm-retry", crate::env::ManualClock::new(0)),
                Arc::new(NoFetch),
                host.clone(),
                Arc::new(License),
            )
            .unwrap(),
        );
        let role = vm2_core::role::RoleCell::new(vm2_core::role::Role::Leader);
        let runner = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::ZERO,
        );
        super::register_subscription_refresh(&runner, sub.clone());
        (sub, runner)
    }

    async fn tick(runner: &JobRunner) {
        let ran = runner.trigger("crag_subscription_expiry_refresh").await;
        assert!(matches!(ran, TriggerResult::Ran(Ok(_))), "{ran:?}");
    }

    fn pending(sub: &HostSubscription) -> Vec<(String, KvmSyncState, String)> {
        sub.kvm_sync_pending()
            .into_iter()
            .map(|(id, e)| (id, e.state, e.code))
            .collect()
    }

    /// #4793: a host-rights change re-delivers the grant to every running guest; a guest whose
    /// delivery failed was left fenced on the old grant and nothing touched it again. The slot
    /// must stay reported, and the 15 s job must re-deliver to it, until a delivery is confirmed:
    /// one that did not reach the guest (`Ok(false)`) is not a recovery.
    #[tokio::test]
    async fn failed_kvm_guest_delivery_is_reported_and_retried_by_the_refresh_job() {
        let dir = host_dir("kvm-retry");
        let host = Host::new(
            vec!["vm-a", "vm-c"],
            &[("vm-a", &[Outcome::Fail, Outcome::NotDelivered])],
        );
        let (sub, runner) = process(&dir, &host);

        let err = sub.restore_kvm_bindings().await.unwrap_err();
        assert_eq!(err.code, "license_crag_kvm_sync_failed");
        let failed = ("vm-a".to_string(), KvmSyncState::Failed);
        let p = pending(&sub);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].0.clone(), p[0].1), failed);
        assert_eq!(p[0].2, "crag_subscription_projection_failed");

        tick(&runner).await;
        let p = pending(&sub);
        assert_eq!(
            p.len(),
            1,
            "a delivery that did not reach the guest keeps the slot listed"
        );
        assert_eq!((p[0].0.clone(), p[0].1), failed);
        assert_eq!(p[0].2, "crag_subscription_projection_not_delivered");

        tick(&runner).await;
        assert!(pending(&sub).is_empty());
        assert_eq!(
            host.publishes("vm-a"),
            3,
            "the failed guest is re-delivered until confirmed"
        );
        assert_eq!(host.publishes("vm-c"), 1, "a delivered guest is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #4793: the failures one process recorded are gone after a restart or a leader takeover,
    /// so the new leader checks every running guest (bounded, the projection re-reads the guest's
    /// fence and digests). A pass gives each slot a bounded budget and resumes after the last slot
    /// it reached, so guests that hang cannot keep the ones behind them from being retried.
    #[tokio::test(start_paused = true)]
    async fn new_leader_reconciles_guests_and_slow_guests_do_not_starve_the_rest() {
        let dir = host_dir("kvm-takeover");
        let host = Host::new(vec!["vm-a", "vm-c"], &[("vm-a", &[Outcome::Fail])]);
        let (old, _) = process(&dir, &host);
        assert!(old.restore_kvm_bindings().await.is_err());
        drop(old);

        let (sub, runner) = process(&dir, &host);
        sub.recover(false).await.unwrap();
        assert_eq!(
            *host.forgets.lock().unwrap(),
            1,
            "takeover drops the delivery cache"
        );
        tick(&runner).await;
        assert!(pending(&sub).is_empty());
        assert_eq!(
            host.publishes("vm-a"),
            2,
            "the guest the old leader left fenced is re-delivered"
        );
        assert_eq!(host.publishes("vm-c"), 2);
        let _ = std::fs::remove_dir_all(&dir);

        let dir = host_dir("kvm-slow");
        let hang: &[Outcome] = &[Outcome::Fail, Outcome::Hang, Outcome::Hang, Outcome::Hang];
        let host = Host::new(
            vec!["vm-1", "vm-2", "vm-3"],
            &[("vm-1", hang), ("vm-2", hang), ("vm-3", &[Outcome::Fail])],
        );
        let (sub, runner) = process(&dir, &host);
        assert!(sub.restore_kvm_bindings().await.is_err());
        assert_eq!(pending(&sub).len(), 3);
        tick(&runner).await;
        assert_eq!(
            host.publishes("vm-3"),
            1,
            "the pass budget ran out on the hanging guests"
        );
        tick(&runner).await;
        assert_eq!(
            host.publishes("vm-3"),
            2,
            "the next pass starts after the last slot reached"
        );
        let p = pending(&sub);
        assert_eq!(
            p.iter()
                .map(|e| (e.0.as_str(), e.1, e.2.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    "vm-1",
                    KvmSyncState::Failed,
                    "crag_subscription_projection_timeout"
                ),
                (
                    "vm-2",
                    KvmSyncState::Failed,
                    "crag_subscription_projection_timeout"
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
