//! Slot state model and transition table (slots.md §3, architecture §8.1).
//!
//! A slot's state is several independent fields of vm.json, not one enum:
//! the run status (`status` + `runtime.stopped`), the scheduling four-state
//! ([`crate::schedule_state`]), `auto_stop`, `slot_migration`,
//! `kernel_operation`, plus the in-memory watchdog. This module names them and
//! encodes which lifecycle operation may move the run status where; the
//! drivers (later packages) perform the side effects, the per-slot executor
//! ([`crate::executor`]) serialises them.

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::str_or_empty;

/// `vm.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Stopped,
    Error,
    /// UI mark of a running slot taken out of the pool (`deriveScheduleFields`).
    Paused,
    /// Anything else found on disk (`dead`, `disabled`, legacy values).
    Other,
}

impl RunStatus {
    pub fn parse(v: &str) -> Self {
        match v.to_lowercase().as_str() {
            "running" => RunStatus::Running,
            "stopped" => RunStatus::Stopped,
            "error" => RunStatus::Error,
            "paused" => RunStatus::Paused,
            _ => RunStatus::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Stopped => "stopped",
            RunStatus::Error => "error",
            RunStatus::Paused => "paused",
            RunStatus::Other => "",
        }
    }

    pub fn of(vm: &JsObject) -> Self {
        Self::parse(&str_or_empty(vm.get("status")))
    }
}

/// Operations that change the run status (slots.md §4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleOp {
    /// `POST /vms/create` (start_now = start immediately).
    Create {
        start_now: bool,
    },
    /// `POST /vms/:id/start`, the integration restart's power-on half, boot revive.
    Start,
    Stop,
    Recover,
    Restart,
    Reload,
    Delete,
    Reset,
    /// Cold migration / KVM resize job.
    Migrate,
}

/// What the driver reported for the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// Start was skipped because the container already runs with a healthy kernel.
    AlreadyRunning,
    /// The CRAG licence gate refused to start a new slot (created stopped).
    LicenceDenied,
    /// Created/reset without an exit (no proxy bound, none allocatable).
    NoExit,
    Failed,
}

/// Where the record ends up after an operation. `Trashed` = record and slot dir
/// moved to the recycle bin ([`crate::trash`]); `Unchanged` = no status write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Status(RunStatus),
    Trashed,
    Unchanged,
}

/// Errors of the transition table.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TransitionError {
    /// Any non-GET operation on a slot in migration (HTTP 409 `migration_busy`).
    #[error("migration_busy")]
    MigrationBusy,
    #[error("slot does not exist")]
    Missing,
    #[error("slot already exists")]
    Exists,
}

/// Migration journal status (`vm.slot_migration.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationStatus {
    Running,
    Done,
    Failed,
    NeedsAttention,
}

impl MigrationStatus {
    pub fn parse(v: &str) -> Option<Self> {
        Some(match v {
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "needs_attention" => Self::NeedsAttention,
            _ => return None,
        })
    }
}

/// Migration phases in journal order (slot-migration.mjs).
pub const MIGRATION_PHASES: &[&str] = &[
    "queued",
    "preflight",
    "draining",
    "stopping",
    "copying",
    "switching",
    "starting",
    "verifying",
    "cleanup",
    "done",
    "rolling_back",
    "rolled_back",
    "rollback_failed",
];

/// `vm.slot_migration.status`, if any.
pub fn migration_status(vm: &JsObject) -> Option<MigrationStatus> {
    vm.get("slot_migration")
        .and_then(|m| m.get("status"))
        .and_then(JsValue::as_str)
        .and_then(MigrationStatus::parse)
}

/// A slot whose migration is running or interrupted (`needs_attention`): both
/// copies may exist, so every mutation and every automatic revive must stay away.
pub fn migration_blocks(vm: &JsObject) -> bool {
    matches!(
        migration_status(vm),
        Some(MigrationStatus::Running | MigrationStatus::NeedsAttention)
    )
}

/// `vm.auto_stop.state` (dead-slot reaper): `pending` → `completed` | `cancelled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoStopState {
    Pending,
    Completed,
    Cancelled,
}

pub fn auto_stop_state(vm: &JsObject) -> Option<AutoStopState> {
    match vm
        .get("auto_stop")
        .and_then(|a| a.get("state"))
        .and_then(JsValue::as_str)
    {
        Some("pending") => Some(AutoStopState::Pending),
        Some("completed") => Some(AutoStopState::Completed),
        Some("cancelled") => Some(AutoStopState::Cancelled),
        _ => None,
    }
}

/// Allowed auto_stop moves.
pub fn auto_stop_transition_ok(from: Option<AutoStopState>, to: AutoStopState) -> bool {
    matches!(
        (from, to),
        (
            None | Some(AutoStopState::Cancelled | AutoStopState::Completed),
            AutoStopState::Pending
        ) | (
            Some(AutoStopState::Pending),
            AutoStopState::Completed | AutoStopState::Cancelled
        )
    )
}

/// The transition table. `exists` = a record is on disk; `vm` is that record.
pub fn transition(
    vm: Option<&JsObject>,
    op: &LifecycleOp,
    outcome: Outcome,
) -> Result<Next, TransitionError> {
    if let Some(v) = vm {
        if migration_blocks(v) && *op != LifecycleOp::Migrate {
            return Err(TransitionError::MigrationBusy);
        }
    }
    match (vm, op) {
        (Some(_), LifecycleOp::Create { .. }) => Err(TransitionError::Exists),
        (None, LifecycleOp::Create { start_now }) => Ok(Next::Status(match (start_now, outcome) {
            (_, Outcome::Failed) => RunStatus::Error,
            (true, Outcome::Ok | Outcome::AlreadyRunning) => RunStatus::Running,
            _ => RunStatus::Stopped,
        })),
        (None, _) => Err(TransitionError::Missing),
        (Some(_), LifecycleOp::Start | LifecycleOp::Recover | LifecycleOp::Restart) => {
            Ok(match outcome {
                Outcome::Ok => Next::Status(RunStatus::Running),
                Outcome::AlreadyRunning => Next::Unchanged,
                // A failed power-on keeps the record as it was; start failures of a
                // create are the only path to `error` (vm-runtime/slot-runtime).
                Outcome::Failed | Outcome::LicenceDenied | Outcome::NoExit => Next::Unchanged,
            })
        }
        (Some(_), LifecycleOp::Stop) => Ok(match outcome {
            Outcome::Ok | Outcome::AlreadyRunning => Next::Status(RunStatus::Stopped),
            _ => Next::Unchanged,
        }),
        (Some(_), LifecycleOp::Reload) => Ok(Next::Unchanged),
        (Some(_), LifecycleOp::Delete) => Ok(match outcome {
            Outcome::Ok => Next::Trashed,
            _ => Next::Unchanged,
        }),
        (Some(_), LifecycleOp::Reset) => Ok(match outcome {
            Outcome::Ok | Outcome::AlreadyRunning => Next::Status(RunStatus::Running),
            Outcome::NoExit | Outcome::LicenceDenied => Next::Status(RunStatus::Stopped),
            Outcome::Failed => Next::Unchanged,
        }),
        (Some(_), LifecycleOp::Migrate) => Ok(match outcome {
            Outcome::Ok => Next::Status(RunStatus::Running),
            _ => Next::Unchanged,
        }),
    }
}

/// Whether control-plane restart may revive this slot (`slot-recovery.mjs:727`):
/// recorded `running`, not migrating / needs_attention, not held by the watchdog.
pub fn revive_eligible(vm: &JsObject, watchdog_hold: bool) -> bool {
    RunStatus::of(vm) == RunStatus::Running && !migration_blocks(vm) && !watchdog_hold
}

/// Watchdog restart back-off (kernel-watchdog.mjs): 60/300/900 s within one hour.
pub const WATCHDOG_INTERVAL_SECS: u64 = 20;
pub const WATCHDOG_BACKOFF_SECS: [u64; 3] = [60, 300, 900];
pub const WATCHDOG_WINDOW_SECS: u64 = 3600;
/// Docker slot stop grace (`docker stop -t 3`) and KVM runner grace (`-t 30`).
pub const STOP_GRACE_DOCKER_SECS: u32 = 3;
pub const STOP_GRACE_KVM_SECS: u32 = 30;
/// Dead-slot reaper default delay before stopping a dead account's slot.
pub const AUTO_STOP_DEFAULT_SECS: u64 = 3600;

/// `docker stop -t <grace> kin-<id>` (vm-runtime.mjs:2474-2475): KVM when the
/// record or the live container says so.
pub fn stop_argv(vm: &JsValue, live_runtime_label: Option<&str>) -> Vec<String> {
    let kvm = crate::kind::is_kvm_runtime(vm) || live_runtime_label == Some("kvm");
    let grace = if kvm {
        STOP_GRACE_KVM_SECS
    } else {
        STOP_GRACE_DOCKER_SECS
    };
    let id = str_or_empty(vm.get("id"));
    vec![
        "docker".into(),
        "stop".into(),
        "-t".into(),
        grace.to_string(),
        crate::naming::container_name(&id),
    ]
}

/// `updateSlotRestartPolicy`: `docker update --restart <policy> <name>` only when it differs.
pub fn restart_policy_update_argv(
    existing_policy: Option<&str>,
    want: &str,
    container: &str,
) -> Option<Vec<String>> {
    (existing_policy != Some(want)).then(|| {
        vec![
            "docker".into(),
            "update".into(),
            "--restart".into(),
            want.to_string(),
            container.to_string(),
        ]
    })
}
