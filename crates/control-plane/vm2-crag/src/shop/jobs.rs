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
        BoxFut, HostSubscription, ReadyOpts, RuntimeSnapshot, SnapshotArgs, SubscriptionConfig,
        SubscriptionHost,
    };
    use serde_json::{Map, Value, json};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use vm2_jobs::{JobRunner, TriggerResult};

    /// Two running local KVM slots; the first delivery into `vm-a` fails, every later one works.
    struct Host {
        publishes: Mutex<HashMap<String, u32>>,
    }

    impl SubscriptionHost for Host {
        fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>> {
            Box::pin(async {
                Ok(["vm-a", "vm-c"]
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
                let n = {
                    let mut p = self.publishes.lock().unwrap();
                    let n = p.entry(id.clone()).or_insert(0);
                    *n += 1;
                    *n
                };
                if id == "vm-a" && n == 1 {
                    return Err(CragError::new("crag_subscription_projection_failed", 503));
                }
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

    /// Both slots hold a valid host-subscription permit.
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

    /// #4793: a host-rights change re-delivers the grant to every running guest; a guest whose
    /// delivery failed was left fenced on the old grant and nothing touched it again. The slot
    /// must be reported and the 15 s job must re-deliver to it until it succeeds.
    #[tokio::test]
    async fn failed_kvm_guest_delivery_is_reported_and_retried_by_the_refresh_job() {
        let dir = std::env::temp_dir().join(format!("vm2-crag-kvm-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let public = dir.join("crag-subscription").join("public");
        std::fs::create_dir_all(&public).unwrap();
        let host_file = public.join("host_id");
        std::fs::write(&host_file, "h".repeat(64)).unwrap();
        std::fs::set_permissions(&host_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let host = Arc::new(Host {
            publishes: Mutex::new(HashMap::new()),
        });
        let none = PathBuf::from("/nonexistent");
        let sub = Arc::new(
            HostSubscription::new(
                SubscriptionConfig {
                    project_root: dir.clone(),
                    kin_data_dir: Some(dir.clone()),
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

        let err = sub.restore_kvm_bindings().await.unwrap_err();
        assert_eq!(err.code, "license_crag_kvm_sync_failed");
        let failed = sub.kvm_sync_failures();
        assert_eq!(failed.keys().collect::<Vec<_>>(), ["vm-a"]);
        assert_eq!(failed["vm-a"], "crag_subscription_projection_failed");

        let role = vm2_core::role::RoleCell::new(vm2_core::role::Role::Leader);
        let runner = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::ZERO,
        );
        super::register_subscription_refresh(&runner, sub.clone());
        let ran = runner.trigger("crag_subscription_expiry_refresh").await;
        assert!(matches!(ran, TriggerResult::Ran(Ok(_))), "{ran:?}");

        assert!(sub.kvm_sync_failures().is_empty());
        let publishes = host.publishes.lock().unwrap().clone();
        assert_eq!(publishes["vm-a"], 2, "the failed guest is re-delivered");
        assert_eq!(publishes["vm-c"], 1, "a delivered guest is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
