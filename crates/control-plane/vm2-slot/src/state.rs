use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::str_or_empty;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Stopped,
    Error,
    Paused,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleOp {
    /// `start_now` starts the slot immediately on creation.
    Create {
        start_now: bool,
    },
    Start,
    Stop,
    Recover,
    Restart,
    Reload,
    Delete,
    Reset,
    Migrate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    AlreadyRunning,
    LicenceDenied,
    NoExit,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Status(RunStatus),
    Trashed,
    Unchanged,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TransitionError {
    #[error("migration_busy")]
    MigrationBusy,
    #[error("slot does not exist")]
    Missing,
    #[error("slot already exists")]
    Exists,
}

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

pub fn migration_status(vm: &JsObject) -> Option<MigrationStatus> {
    vm.get("slot_migration")
        .and_then(|m| m.get("status"))
        .and_then(JsValue::as_str)
        .and_then(MigrationStatus::parse)
}

/// Block all mutations and auto-revive while migration is active/`needs_attention` (both copies may exist).
pub fn migration_blocks(vm: &JsObject) -> bool {
    matches!(
        migration_status(vm),
        Some(MigrationStatus::Running | MigrationStatus::NeedsAttention)
    )
}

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
                // Failed power-on leaves status unchanged; only create start failures transition to `error`.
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

pub const STOP_GRACE_DOCKER_SECS: u32 = 3;
pub const STOP_GRACE_KVM_SECS: u32 = 30;
