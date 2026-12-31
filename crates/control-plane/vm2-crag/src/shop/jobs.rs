//! The shop's leader-only polling loops (server.mjs:3475-3510) as vm2-jobs tasks, with Node's
//! cadence: activation every 2 s (only while auto-activation is on), order expiry every 60 s
//! (CRAG and Gemini shops), catalog warm-up every 5 minutes (not under `KIN_CRS_MOCK=1`), each
//! first run immediately. Unpinned orders are followed every 3 s until the credit is on this host
//! (CRAG and Gemini shops). One order per tick, single-flight (a tick during a run is dropped, as
//! Node's `processing` / `expiring` flags do), and the activation lease (120 s) bounds a run.
//! The host-subscription expiry refresh (15 s, `refreshExpiredEntitlement`) is registered here
//! too because Node starts it in the same block.

use super::ShopService;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobCtx, JobFuture, JobOutcome, JobRunner, JobSpec};

pub const ACTIVATION_EVERY: Duration = Duration::from_secs(2);
pub const CREDIT_EVERY: Duration = Duration::from_secs(3);
pub const EXPIRY_EVERY: Duration = Duration::from_secs(60);
pub const WARM_EVERY: Duration = Duration::from_secs(5 * 60);
pub const SUBSCRIPTION_REFRESH_EVERY: Duration = Duration::from_secs(15);

/// Register the shop loops. `gemini` is the Gemini shop (credit sync, expiry and warm-up).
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
        let shops = shops.clone();
        runner.register(
            JobSpec::leader("crag_shop_credit_sync", CREDIT_EVERY)
                .initial_delay(Duration::ZERO)
                .timeout(Duration::from_secs(super::ACTIVATION_LEASE as u64 + 30)),
            move |_ctx: JobCtx| -> JobFuture {
                let shops = shops.clone();
                Box::pin(async move {
                    let mut failed = None;
                    for s in &shops {
                        if let Err(e) = s.poll_credit().await {
                            tracing::warn!(target: "crag-shop", code = %e.code, "credit sync deferred");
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
                if let Err(e) = sub.retry_failed_remote_bindings().await {
                    tracing::warn!(target: "crag-subscription", code = %e.code, "remote slot license retry deferred");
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

/// Seats follow the slots without anyone opening the panel: stopped CRAG slots give theirs back,
/// new rights go to running CRAG slots without a license. The pass runs detached: cutting a
/// rights change short (leader handover) would leave the subscription marked busy.
pub fn register_seat_settlement(
    runner: &Arc<JobRunner>,
    sub: Arc<crate::subscription::HostSubscription>,
) {
    runner.register(
        JobSpec::leader("crag_subscription_seats", SUBSCRIPTION_REFRESH_EVERY)
            .initial_delay(Duration::ZERO),
        move |_ctx: JobCtx| -> JobFuture {
            let sub = Arc::clone(&sub);
            Box::pin(async move {
                match tokio::spawn(async move { sub.settle_seats().await }).await {
                    Ok(Ok(())) => Ok(JobOutcome::Done),
                    Ok(Err(e)) => {
                        tracing::warn!(target: "crag-subscription", code = %e.code, "seat settlement deferred");
                        Err(e.code)
                    }
                    Err(e) => Err(e.to_string()),
                }
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use crate::error::{CragError, CragResult};
    use crate::license::{
        ActivateOpts, HostClaims, LicenseBackend, LicenseError, LicenseView, SlotLimit, TargetIds,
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
        DeliverAfter(u64),
    }

    /// Running local KVM slots; each delivery takes the next scripted outcome, then succeeds.
    struct Host {
        targets: Vec<&'static str>,
        script: Mutex<HashMap<String, VecDeque<Outcome>>>,
        publishes: Mutex<HashMap<String, u32>>,
        delivered: Mutex<Vec<String>>,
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
                delivered: Mutex::new(Vec::new()),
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
                        return Err(CragError::new("crag_subscription_projection_failed", 503));
                    }
                    Some(Outcome::NotDelivered) => return Ok(false),
                    Some(Outcome::Hang) => std::future::pending().await,
                    Some(Outcome::DeliverAfter(secs)) => {
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                    }
                    None => {}
                }
                self.delivered.lock().unwrap().push(id);
                Ok(true)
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
            code: &str,
            host_id: &str,
            _: bool,
            _: Option<&Value>,
        ) -> Result<HostClaims, LicenseError> {
            let (revision, expires_at) = match code {
                "expired" => (1, 1),
                "renewed" => (2, 3600),
                _ => return Err(LicenseError::invalid()),
            };
            Ok(HostClaims {
                version: 1,
                product: "crag".into(),
                host_id: host_id.into(),
                revision,
                issued_at: 0,
                expires_at,
                slot_limit: SlotLimit::Unlimited,
                roster: None,
            })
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

    struct Renewal;

    impl crate::fetch::Fetch for Renewal {
        fn fetch(
            &self,
            request: crate::fetch::FetchRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<crate::fetch::FetchResponse, crate::fetch::FetchError>,
                    > + Send
                    + '_,
            >,
        > {
            assert!(request.url.ends_with("/host-subscriptions/status"));
            Box::pin(async {
                Ok(crate::fetch::FetchResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    body: json!({"ok": true, "data": {
                        "entitlement": "renewed", "revision": 2,
                        "expires_at": 3600, "slot_limit": "unlimited"
                    }})
                    .to_string()
                    .into_bytes(),
                })
            })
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
                        machine_id_files: Some(vec![dir.join("machine-id")]),
                        net_directory: none.clone(),
                        dmi_uuid_file: none.clone(),
                        cpu_info_file: none.clone(),
                        host_id_mount: none.clone(),
                        native_machine_ids: Vec::new(),
                        containerized: false,
                    },
                },
                crate::env::HostEnv::harness("kvm-retry", crate::env::ManualClock::new(2000)),
                Arc::new(Renewal),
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

    #[tokio::test(start_paused = true)]
    async fn takeover_retries_guests_missed_when_renewal_times_out() {
        let dir = host_dir("kvm-renewal");
        let slow: &[Outcome] = &[Outcome::DeliverAfter(8)];
        let host = Host::new(
            vec!["vm-1", "vm-2", "vm-3", "vm-4", "vm-a"],
            &[
                ("vm-1", slow),
                ("vm-2", slow),
                ("vm-3", slow),
                ("vm-4", slow),
            ],
        );
        let (sub, runner) = process(&dir, &host);
        // The subscription checks exact directory modes even with a group-writable umask.
        for path in [&dir, &sub.paths().base, &sub.paths().public_dir] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        sub.storage(true).unwrap();
        crate::fsx::publish(sub.env(), &dir.join("machine-id"), &[b'1'; 32], 0o644, true).unwrap();
        crate::fsx::publish(sub.env(), &sub.paths().key_file, &[b'A'; 43], 0o600, true).unwrap();
        crate::fsx::publish(
            sub.env(),
            &sub.paths().entitlement_file,
            b"expired",
            0o644,
            true,
        )
        .unwrap();
        sub.recover(false).await.unwrap();

        let ran = runner.trigger("crag_subscription_expiry_refresh").await;
        assert!(
            matches!(ran, TriggerResult::Ran(Err(ref e)) if e == "timeout"),
            "{ran:?}"
        );
        assert_eq!(sub.read_local_rights().unwrap().claims.unwrap().revision, 2);
        assert_eq!(host.publishes("vm-a"), 0);
        assert_eq!(
            pending(&sub)
                .iter()
                .map(|e| (e.0.as_str(), e.1))
                .collect::<Vec<_>>(),
            [
                ("vm-4", KvmSyncState::Unverified),
                ("vm-a", KvmSyncState::Unverified),
            ]
        );

        tick(&runner).await;
        assert_eq!(
            *host.delivered.lock().unwrap(),
            ["vm-1", "vm-2", "vm-3", "vm-4", "vm-a"]
        );
        assert!(pending(&sub).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn truncated_guest_gets_a_full_retry_while_first_guest_still_hangs() {
        let dir = host_dir("kvm-truncated");
        let host = Host::new(
            vec!["vm-1", "vm-2"],
            &[
                ("vm-1", &[Outcome::Hang, Outcome::Hang]),
                (
                    "vm-2",
                    &[Outcome::DeliverAfter(6), Outcome::DeliverAfter(6)],
                ),
            ],
        );
        let (sub, runner) = process(&dir, &host);
        tick(&runner).await;
        assert_eq!(host.publishes("vm-2"), 1);
        assert!(host.delivered.lock().unwrap().is_empty());
        assert_eq!(pending(&sub).len(), 2);

        tick(&runner).await;
        assert_eq!(*host.delivered.lock().unwrap(), ["vm-2"]);
        assert_eq!(host.publishes("vm-1"), 2);
        assert_eq!(
            pending(&sub),
            [(
                "vm-1".into(),
                KvmSyncState::Failed,
                "crag_subscription_projection_timeout".into()
            )]
        );
        std::fs::remove_dir_all(dir).unwrap();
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
    /// fence and digests). A pass gives each slot a bounded budget so guests that hang cannot
    /// keep the ones behind them from being retried.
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
            "the next pass reaches the third guest even if the second hangs again"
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

    /// The CRAG shop over a real order table and a host whose Authority the test controls.
    struct Shop {
        shop: Arc<crate::shop::ShopService>,
        runner: Arc<JobRunner>,
        world: Arc<crate::subscription::testkit::World>,
        clock: Arc<crate::env::ManualClock>,
        /// Order status at the supplier.
        paid: Arc<Mutex<&'static str>>,
        admin: deadpool_postgres::Pool,
        schema: String,
        dir: PathBuf,
    }

    struct Supplied(Arc<Mutex<&'static str>>);

    impl crate::fetch::Fetch for Supplied {
        fn fetch(
            &self,
            request: crate::fetch::FetchRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<crate::fetch::FetchResponse, crate::fetch::FetchError>,
                    > + Send
                    + '_,
            >,
        > {
            let id = request.url.rsplit('/').next().unwrap().to_string();
            let body = json!({
                "order_id": id, "sku": "launch", "term": "1m", "amount_minor": 100,
                "slot_limit": 2, "status": *self.0.lock().unwrap(), "created_at": 1,
                "payment_method": "alipay", "direct_credit": true,
            });
            Box::pin(async move {
                Ok(crate::fetch::FetchResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    body: body.to_string().into_bytes(),
                })
            })
        }
    }

    struct Panel;

    impl crate::shop::ShopAuth for Panel {
        fn is_current_admin(&self, _: &crate::shop::view::ShopRequest) -> bool {
            false
        }
        fn is_activation_admin(&self, owner: Option<&str>) -> bool {
            owner == Some("panel:admin")
        }
        fn allow_device_request(&self) -> bool {
            true
        }
        fn panel_cookie_secure(&self, _: &crate::shop::view::ShopRequest) -> bool {
            true
        }
    }

    impl Shop {
        async fn open(name: &str) -> Option<Self> {
            let base = gateway_store::test_pg_url()?;
            let schema = format!("crag_{name}_{}", std::process::id());
            let admin = gateway_store::build_pg_pool(&base, 1).unwrap();
            let sql =
                format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE; CREATE SCHEMA \"{schema}\"");
            admin
                .get()
                .await
                .unwrap()
                .batch_execute(&sql)
                .await
                .unwrap();
            let sep = if base.contains('?') { '&' } else { '?' };
            let url = format!("{base}{sep}options=-csearch_path%3D{schema}");
            vm2_store::migrations::apply_migrations(
                &gateway_store::StoreConfig {
                    database_url: Some(url.clone()),
                    ..Default::default()
                },
                &vm2_store::migrations::MigrateOptions {
                    source: vm2_store::migrations::MigrationSource::Embedded,
                    lock_scope: vm2_store::migrations::LockScope::Schema,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let (world, sub, clock, dir) = crate::subscription::testkit::World::new(name, vec![]);
            // Checkout makes the receipt key before it stores an order.
            crate::shop::receipt::load_order_receipt_key(&dir, sub.env(), async { false })
                .await
                .unwrap();
            let paid = Arc::new(Mutex::new("pending"));
            let shop = crate::shop::ShopService::new(
                crate::shop::ShopConfig::crag(dir.clone(), None, false),
                sub.env().clone(),
                crate::shop::repo::ShopRepo::new(gateway_store::build_pg_pool(&url, 2).unwrap()),
                crate::shop::supplier::Supplier::new(
                    Arc::new(Supplied(paid.clone())),
                    "https://supplier.test",
                    "",
                    sub.env(),
                )
                .unwrap(),
                sub,
                Arc::new(Panel),
            );
            let role = vm2_core::role::RoleCell::new(vm2_core::role::Role::Leader);
            let runner = JobRunner::new(
                tokio::runtime::Handle::current(),
                role.subscribe(),
                Duration::ZERO,
            );
            super::register(&runner, shop.clone(), None, false);
            Some(Self {
                shop,
                runner,
                world,
                clock,
                paid,
                admin,
                schema,
                dir,
            })
        }

        async fn order(&self, id: &str) {
            let sql = format!(
                "INSERT INTO \"{}\".crag_shop_orders
                   (order_id, owner, request_id, sku, payment_method, reserved_at)
                 VALUES ($1, 'panel:u1', $1, 'launch', 'alipay', $2)",
                self.schema
            );
            let now = self.shop_now();
            let c = self.admin.get().await.unwrap();
            c.execute(&sql, &[&id, &now]).await.unwrap();
        }

        fn shop_now(&self) -> i64 {
            crate::env::Clock::now_ms(&*self.clock) / 1000
        }

        async fn tick(&self) {
            let ran = self.runner.trigger("crag_shop_credit_sync").await;
            assert!(matches!(ran, TriggerResult::Ran(Ok(_))), "{ran:?}");
        }

        async fn call(&self, user: &str, method: &str, path: &str) -> (u16, Value) {
            let path = format!("/api/panel/crag-shop/{path}");
            let request = crate::shop::view::ShopRequest {
                method: method.into(),
                query: Vec::new(),
                headers: vec![
                    ("sec-fetch-site".into(), "same-origin".into()),
                    ("content-type".into(), "application/json".into()),
                ],
                body: b"{}".to_vec(),
                body_status: None,
                encrypted: true,
                api_key_kind: None,
                panel_user: Some(user.into()),
                panel_buyer_owner: Some(format!("panel:{user}")),
                panel_role: None,
                path: path.clone(),
            };
            let route = crate::shop::view::crag_shop_route(method, &path);
            let r = self.shop.handle(&request, route).await;
            (r.status, r.body.unwrap())
        }

        async fn activation(&self, id: &str) -> Value {
            let (status, body) = self.call("u1", "GET", &format!("orders/{id}")).await;
            assert_eq!(status, 200, "{body}");
            body["data"]["activation"].clone()
        }

        async fn close(self) {
            let sql = format!("DROP SCHEMA \"{}\" CASCADE", self.schema);
            let c = self.admin.get().await.unwrap();
            c.batch_execute(&sql).await.unwrap();
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    const ORDER: &str = "11111111-1111-4111-8111-111111111111";

    /// A paid direct-credit order lands without anyone opening the page. While the Authority does
    /// not confirm the credit the order is not `active`: it shows why and when it is tried again,
    /// and the job retries until the rights are on this host.
    #[tokio::test]
    async fn paid_direct_credit_lands_in_the_background_and_a_failed_sync_is_not_active() {
        let Some(s) = Shop::open("credit_job").await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        s.order(ORDER).await;
        s.world.offline(true);
        s.tick().await;
        assert!(s.world.calls().is_empty(), "not paid yet");

        *s.paid.lock().unwrap() = "fulfilled";
        s.clock.advance(5_000);
        s.tick().await;
        let failed = json!({
            "state": "needs_attention", "error_code": "crag_subscription_authority_unavailable",
            "retryable": true, "next_retry_at": s.shop_now() + 5,
        });
        assert_eq!(s.activation(ORDER).await, failed);
        let calls = s.world.calls().len();
        s.tick().await;
        assert_eq!(s.activation(ORDER).await, failed);
        assert_eq!(s.world.calls().len(), calls, "not due yet");

        s.world.offline(false);
        s.clock.advance(5_000);
        s.tick().await;
        let e = s.activation(ORDER).await;
        assert_eq!(e["error_code"], "crag_subscription_credit_missing");
        assert_eq!(e["next_retry_at"], s.shop_now() + 10);

        s.world.credit(2);
        s.clock.advance(10_000);
        s.tick().await;
        assert_eq!(
            s.activation(ORDER).await,
            json!({ "state": "active", "retryable": false })
        );
        s.close().await;
    }

    /// `retry-activation` retries a failed credit at once, for the buyer too; the running-slot
    /// summary is for administrators.
    #[tokio::test]
    async fn failed_direct_credit_is_retried_by_hand() {
        let Some(s) = Shop::open("credit_retry").await else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        s.order(ORDER).await;
        let retry = format!("orders/{ORDER}/retry-activation");
        s.world.offline(true);
        let (status, body) = s.call("u1", "POST", &retry).await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (409, &json!("shop_claim_not_ready"))
        );

        *s.paid.lock().unwrap() = "fulfilled";
        let (status, body) = s.call("u1", "POST", &retry).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["activation"]["state"], "needs_attention");
        assert_eq!(body["data"]["activation"]["retryable"], true);

        s.world.offline(false);
        s.world.credit(2);
        let (status, body) = s.call("u1", "POST", &retry).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["activation"]["state"], "active");

        let (status, body) = s.call("u1", "GET", "slots").await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (403, &json!("shop_admin_required"))
        );
        let (status, body) = s.call("admin", "GET", "slots").await;
        assert_eq!((status, &body["data"]["available_seats"]), (200, &json!(2)));
        s.close().await;
    }
}
