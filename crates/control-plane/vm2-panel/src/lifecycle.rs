//! Controller role and shutdown gate for the panel (`src/server.mjs:2724-2781`).
//!
//! * `standby` answers every panel/admin request with 503 `controller_standby`;
//! * `draining` (handed over, finishing in-flight work) answers 503 `controller_draining`;
//! * while shutting down: 503 `server_shutting_down`.
//!
//! All three set `Connection: close`. Long-lived panel streams are ended through
//! [`crate::sse::PanelStreams::close_all`] when the role leaves `leader` or shutdown begins.

use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoverRole {
    Leader,
    Standby,
    Draining,
}

pub const CONTROLLER_STANDBY: &str = "controller_standby";
pub const CONTROLLER_DRAINING: &str = "controller_draining";

#[derive(Debug)]
pub struct Lifecycle {
    role: RwLock<HandoverRole>,
    shutting_down: AtomicBool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new()
    }
}

/// What the gate decided for a panel/admin request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Open,
    /// 503 with this `error.code` and message.
    Closed(&'static str, &'static str),
}

impl Lifecycle {
    pub fn new() -> Self {
        Self {
            role: RwLock::new(HandoverRole::Leader),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn role(&self) -> HandoverRole {
        *self.role.read()
    }

    pub fn set_role(&self, role: HandoverRole) {
        *self.role.write() = role;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    /// Decision for `/api/panel*`, `/admin*` and `/api/integration*` paths.
    pub fn gate(&self) -> Gate {
        match self.role() {
            HandoverRole::Standby => Gate::Closed(
                CONTROLLER_STANDBY,
                "Gateway is switching versions; retry shortly",
            ),
            HandoverRole::Draining => Gate::Closed(
                CONTROLLER_DRAINING,
                "Gateway is switching versions; retry shortly",
            ),
            HandoverRole::Leader if self.is_shutting_down() => Gate::Closed(
                "server_shutting_down",
                "Gateway is shutting down; retry shortly",
            ),
            HandoverRole::Leader => Gate::Open,
        }
    }
}
