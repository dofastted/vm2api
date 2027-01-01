use futures_util::{StreamExt as _, stream};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{RuntimeKind, runtime_kind};
use vm2_slot::naming::is_local_egress_proxy;

use crate::common::{node_id, vm_id};
use crate::world::{BoxFut, SlotRecords};

pub fn slot_restart_policy(vm: &JsObject, routing: &JsValue) -> &'static str {
    let jv = JsValue::Object(vm.clone());
    if vm2_slot::engine::resolve_kernel_dataplane(&jv, routing) == Some("crag")
        || !is_local_egress_proxy(vm.get("proxy"))
    {
        "no"
    } else {
        "unless-stopped"
    }
}

pub trait RestartPolicyPort: Send + Sync {
    fn current_policy<'a>(&'a self, vm: &'a JsObject)
    -> BoxFut<'a, Result<Option<String>, String>>;
    fn update<'a>(&'a self, vm: &'a JsObject, policy: &'a str) -> BoxFut<'a, Result<(), String>>;
}

pub async fn sync_restart_policies(
    records: &dyn SlotRecords,
    port: &dyn RestartPolicyPort,
) -> Result<Vec<String>, String> {
    let routing = records.routing();
    let mut changed = Vec::new();
    for vm in records.list().iter() {
        let id = vm_id(vm);
        if id.is_empty()
            || node_id(vm).is_some()
            || runtime_kind(&JsValue::Object((**vm).clone())) == RuntimeKind::Host
        {
            continue;
        }
        if slot_restart_policy(vm, &routing) != "no" {
            continue;
        }
        let Some(policy) = port
            .current_policy(vm)
            .await
            .map_err(|e| format!("slot restart policy {id}: {e}"))?
        else {
            continue;
        };
        if policy == "no" {
            continue;
        }
        port.update(vm, "no")
            .await
            .map_err(|e| format!("slot restart policy {id}: {e}"))?;
        changed.push(id);
    }
    Ok(changed)
}

pub trait PoolHealthPort: Send + Sync {
    fn housekeeping<'a>(&'a self) -> BoxFut<'a, ()>;
    fn refresh<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()>;
    fn node_offline(&self, _vm: &JsObject) -> bool {
        false
    }
    fn health_ttl_ms(&self) -> u64 {
        5000
    }
}

pub const POOL_MAINTENANCE_CONCURRENCY: usize = 32;

pub async fn pool_maintenance(records: &dyn SlotRecords, port: &dyn PoolHealthPort) {
    port.housekeeping().await;
    let list = records.list();
    let targets = list.iter().filter(|vm| {
        vm.get("schedulable") != Some(&JsValue::Bool(false))
            && vm.get("status").and_then(JsValue::as_str) == Some("running")
            && !vm2_slot::kind::is_codex_vm(&JsValue::Object((***vm).clone()))
            && !port.node_offline(vm)
    });
    stream::iter(targets)
        .for_each_concurrent(POOL_MAINTENANCE_CONCURRENCY, |vm| port.refresh(vm))
        .await;
    port.housekeeping().await;
}

pub fn warmup_config(routing: &JsValue) -> (bool, i64) {
    let w = routing.get("warmup");
    let enabled = match w.and_then(|w| w.get("enabled")) {
        Some(JsValue::Bool(b)) => *b,
        Some(JsValue::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => false,
    };
    let n = vm2_slot::engine::js_number(w.and_then(|w| w.get("interval_sec")));
    let sec = if !n.is_finite() || n <= 0.0 {
        600.0
    } else {
        n.clamp(60.0, 3600.0)
    };
    (enabled, (sec * 1000.0) as i64)
}

pub fn is_warming(vm: &JsObject) -> bool {
    vm.get("policy")
        .and_then(|p| p.get("warmup"))
        .filter(|w| matches!(w, JsValue::Object(_)))
        .and_then(|w| w.get("started_at"))
        .is_some_and(JsValue::truthy)
}

pub trait WarmupPort: Send + Sync {
    fn interval_ms(&self) -> i64;
    fn tick<'a>(&'a self) -> BoxFut<'a, ()>;
}

pub trait TestSchedulePort: Send + Sync {
    fn due_runs(&self, now_ms: i64) -> Vec<String>;
    fn run<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()>;
    fn renew_sweep<'a>(&'a self) -> BoxFut<'a, ()>;
}

pub const TEST_SCHEDULE_SWEEP_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbePlatform {
    Anthropic,
    OpenAi,
    Google,
}

impl ProbePlatform {
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Google => "google",
        }
    }
}

pub fn health_probe_schedule(routing: &JsValue, p: ProbePlatform) -> Option<i64> {
    let hp = routing.get("health_probe");
    if hp.and_then(|h| {
        h.get(p.name())
            .and_then(|pc| pc.get("realtime_probe"))
            .or_else(|| h.get("realtime_probe"))
    }) == Some(&JsValue::Bool(false))
    {
        return None;
    }
    let (key, def, min) = match p {
        ProbePlatform::Anthropic => ("anthropic", 600.0, 30.0),
        ProbePlatform::OpenAi => ("openai", 600.0, 30.0),
        ProbePlatform::Google => ("google", 3600.0, 60.0),
    };
    let plat = hp.and_then(|h| h.get(key));
    let enabled = match plat.and_then(|x| x.get("enabled")) {
        Some(JsValue::Bool(b)) => *b,
        _ => false,
    };
    if !enabled {
        return None;
    }
    let n = vm2_slot::engine::js_number(plat.and_then(|x| x.get("interval_sec")));
    let sec = if !n.is_finite() || n <= 0.0 {
        def
    } else {
        vm2_slot::engine::js_round(n.clamp(min, 86_400.0))
    };
    Some((sec * 1000.0) as i64)
}

pub trait HealthProbePort: Send + Sync {
    fn probe<'a>(&'a self, p: ProbePlatform) -> BoxFut<'a, ()>;
    fn schedule(&self, _p: ProbePlatform) -> Option<Option<i64>> {
        None
    }
    fn take_kick(&self, _p: ProbePlatform) -> bool {
        false
    }
    fn run_on_start(&self, _p: ProbePlatform) -> Option<bool> {
        None
    }
}

pub const CATALOG_BOOT_DELAY_MS: u64 = 5_000;
pub const CATALOG_MODELS_DEV_MS: i64 = 24 * 3_600_000;
pub const CATALOG_UPSTREAM_MS: i64 = 6 * 3_600_000;

pub trait CatalogPort: Send + Sync {
    fn sync_models_dev<'a>(&'a self) -> BoxFut<'a, ()>;
    fn sync_upstream<'a>(&'a self) -> BoxFut<'a, ()>;
}

pub trait ProxyProbePort: Send + Sync {
    fn interval_ms(&self) -> Option<i64>;
    fn probe_all<'a>(&'a self) -> BoxFut<'a, ()>;
}

pub trait RefreshPort: Send + Sync {
    fn schedule(&self) -> (bool, i64);
    fn run_once<'a>(&'a self) -> BoxFut<'a, ()>;
}

impl RefreshPort for vm2_oauth::monitor::RefreshMonitor {
    fn schedule(&self) -> (bool, i64) {
        (self.config.enabled, self.config.interval_sec as i64 * 1000)
    }
    fn run_once<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let run = vm2_oauth::monitor::RefreshMonitor::run_once(self).await;
            if !run.self_check_flagged.is_empty() {
                tracing::warn!(
                    slots = ?run.self_check_flagged,
                    "credential refresh suspended: an earlier refresh send never resolved (.refresh-attempt names the current token); re-authorize these slots"
                );
            }
        })
    }
}

pub trait KernelInstallResumePort: Send + Sync {
    fn resume<'a>(&'a self) -> BoxFut<'a, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::PatchFn;
    use std::sync::Arc;
    use vm2_slot::json_bridge::from_serde;

    struct TwoSlots;
    impl SlotRecords for TwoSlots {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            let vm = |id| Arc::new(JsObject::new().with("id", id).with("status", "running"));
            Arc::new(vec![vm("vm-1"), vm("vm-2")])
        }
        fn get(&self, _id: &str) -> Option<JsObject> {
            unreachable!()
        }
        fn patch<'a>(&'a self, _id: &'a str, _f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            unreachable!()
        }
        fn run_serial<'a>(&'a self, _id: &'a str, _job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            unreachable!()
        }
        fn pending_deletes(&self) -> Vec<String> {
            unreachable!()
        }
        fn routing(&self) -> Arc<JsValue> {
            unreachable!()
        }
    }

    struct AskedTogether(tokio::sync::Barrier);
    impl PoolHealthPort for AskedTogether {
        fn housekeeping<'a>(&'a self) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn refresh<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, ()> {
            Box::pin(async {
                self.0.wait().await;
            })
        }
    }

    #[tokio::test]
    async fn a_silent_kernel_does_not_hold_up_the_probes_of_the_others() {
        let port = AskedTogether(tokio::sync::Barrier::new(2));
        let pass = pool_maintenance(&TwoSlots, &port);
        tokio::time::timeout(std::time::Duration::from_secs(1), pass)
            .await
            .expect("the kernels are probed one after another");
    }

    #[test]
    fn health_probe_schedule_supports_openai_platform() {
        let routing = from_serde(&serde_json::json!({
            "health_probe": {
                "realtime_probe": true,
                "openai": { "enabled": true, "interval_sec": 120 }
            }
        }));
        assert_eq!(
            health_probe_schedule(&routing, ProbePlatform::OpenAi),
            Some(120_000)
        );
        assert_eq!(
            health_probe_schedule(&routing, ProbePlatform::Anthropic),
            None
        );

        let default_interval = from_serde(&serde_json::json!({
            "health_probe": {
                "openai": { "enabled": true }
            }
        }));
        assert_eq!(
            health_probe_schedule(&default_interval, ProbePlatform::OpenAi),
            Some(600_000)
        );
    }
}
