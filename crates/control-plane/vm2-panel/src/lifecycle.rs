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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Open,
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
