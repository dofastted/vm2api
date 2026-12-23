use super::*;
use vm2_panel::auth::{AuthContext, AuthKind};
use vm2_panel::config::{Env, PanelConfig};
use vm2_panel::handlers::{
    RequestMeta,
    slots::{ListInputs, SlotDataSource, SlotsService, sched::SlotSchedRuntime},
};
use vm2_panel::state::{PanelState, PanelStateBuilder};
use vm2_panel::store::{MemorySessions, MemorySettings, MemoryUsers};
use vm2_slot::env::SlotEnv;
use vm2_slot::exit_control::{BootKind, ControlError, ExitAudit};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::lifecycle::remove::IdentitySource;
use vm2_slot::lifecycle::{
    Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt,
    LifecycleSink as SlotLifecycleSink, PanelPort, Reloaded, SlotLifecycle, SlotRuntime, StartOpts,
    StepError, VmPgMirror, WatchdogPort,
};
use vm2_slot::trash::SlotTrash;
use vm2_slot::util::SystemClock;
use vm2_slot::vm_file::VmStore;

#[derive(Default)]
pub(super) struct Pause {
    pub entered: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
}

impl SlotRuntime for Pause {
    fn start_ready<'a>(&'a self, _vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
        Box::pin(async {
            Boot {
                ok: true,
                ..Default::default()
            }
        })
    }
    fn stop<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Halt> {
        Box::pin(async {
            Halt {
                ok: true,
                ..Default::default()
            }
        })
    }
    fn reload<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
        Box::pin(async { Reloaded::default() })
    }
    fn destroy<'a>(&'a self, _vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
        Box::pin(async { Destroy::default() })
    }
    fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
        Box::pin(async {
            self.entered.notify_one();
            self.resume.notified().await;
            Diagnosis {
                ok: true,
                checks: Vec::new(),
                raw: JsValue::Null,
            }
        })
    }
    fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
    fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
        Ok(())
    }
    fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
    fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
        Box::pin(async { Ok(()) })
    }
}

struct NoopExit;
impl ExitPort for NoopExit {
    fn boot(
        &self,
        _vm_id: &str,
        _kind: BootKind,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
    }
    fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
        Ok(())
    }
    fn create_exit(
        &self,
        _vm_id: &str,
        _owner: Option<&str>,
    ) -> Result<Option<ExitAudit>, ControlError> {
        Ok(None)
    }
    fn slot_deleted(&self, _vm_id: &str) {}
    fn release_create(&self, _vm_id: &str) {}
}

struct NoopMirror;
impl VmPgMirror for NoopMirror {
    fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct NoopSlotEvents;
impl SlotLifecycleSink for NoopSlotEvents {
    fn record_event(&self, _event: JsObject) {}
    fn credential_state_change(&self, _event: JsObject) {}
    fn credential_ended(&self, _event: JsObject) {}
}

struct NoopWd;
impl WatchdogPort for NoopWd {
    fn hold(&self, _vm_id: &str, _tag: &str) {}
    fn release(&self, _vm_id: &str, _tag: &str) {}
    fn reset(&self, _vm_id: &str) -> bool {
        false
    }
    fn release_install_hold(&self, _vm_id: &str) {}
}

struct NoopCredPort;
impl CredentialPort for NoopCredPort {
    fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
        true
    }
    fn invalidate_live_cache(&self) {}
}

struct NoopPanel;
impl PanelPort for NoopPanel {
    fn supplier_tag_remove(&self, _vm_id: &str) {}
    fn test_schedule_remove(&self, _vm_id: &str) {}
    fn active_cleared(&self) {}
}

struct NoopId;
impl IdentitySource for NoopId {
    fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
        Ok(JsObject::new())
    }
    fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
        JsObject::new()
    }
    fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
        fp.clone()
    }
    fn rotate_machine_profile(
        &self,
        _prev: &JsObject,
        _nonce: &str,
        _tz: &JsValue,
        _loc: Option<&JsValue>,
    ) -> JsObject {
        JsObject::new()
    }
    fn nonce_hex(&self) -> String {
        "0123456789abcdef".into()
    }
}

struct Empty;
#[async_trait::async_trait]
impl SlotDataSource for Empty {
    async fn records(&self) -> Vec<Value> {
        Vec::new()
    }
    async fn inputs(&self, _: &[Value], _: bool) -> ListInputs {
        ListInputs::default()
    }
}

pub(super) fn state(
    dir: &std::path::Path,
    engine: Arc<SchedulerEngine>,
    pause: Arc<Pause>,
    rt: Option<Arc<dyn SlotSchedRuntime>>,
) -> PanelState {
    let root_str = dir.to_string_lossy().to_string();
    let clock = Arc::new(SystemClock);
    let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
    let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
    let lc = SlotLifecycle::new(Deps {
        project_root: root_str,
        store,
        trash,
        runtime: pause,
        exit: Arc::new(NoopExit),
        mirror: Arc::new(NoopMirror),
        events: Arc::new(NoopSlotEvents),
        scheduler: Arc::new(crate::cp_wire::slots::EngineSchedulerPort {
            engine,
            on_resync: Arc::new(|_| {}),
            release_slot: Arc::new(|_, _| {}),
        }),
        watchdog: Arc::new(NoopWd),
        credentials: Arc::new(NoopCredPort),
        panel: Arc::new(NoopPanel),
        identity: Arc::new(NoopId),
        clock,
        env: SlotEnv::empty(),
        recover_settle_ms: 0,
        cluster: None,
    });

    let mut slots =
        SlotsService::new(Arc::new(Empty), Arc::new(|| CLOCK_T0 as i64)).with_lifecycle(lc);
    slots.sched_runtime = rt;
    PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([("VM2API_ADMIN_USER", "fake-admin")])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .slots(Arc::new(slots))
    .build()
}

pub(super) fn auth() -> axum::Extension<AuthContext> {
    axum::Extension(AuthContext {
        scope: None,
        kind: AuthKind::Session,
        user: Some("fake-admin".into()),
        role: Some("admin".into()),
        user_id: None,
        vm_create_quota: None,
        buyer_owner: None,
        token: String::new(),
    })
}

pub(super) fn meta(route: &str) -> axum::Extension<RequestMeta> {
    let path = format!("/api/panel/vms/vm-test/{route}");
    axum::Extension(RequestMeta {
        method: "POST".into(),
        raw_url: path.clone(),
        path,
        search: String::new(),
        headers: Default::default(),
        remote_addr: None,
        encrypted: false,
    })
}
