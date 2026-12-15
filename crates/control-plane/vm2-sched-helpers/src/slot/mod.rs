//! Slot-shape / capacity / proxy predicates lifted from vm2-slot (pure over slot records).
//! Module paths match vm2-slot so callers only change the crate prefix.

pub mod capacity;
pub mod engine;
pub mod env;
pub mod exit;
pub mod jscompat_local;
pub mod json_bridge;
pub mod kernel_config;
pub mod kind;
pub mod naming;
pub mod socks;
pub mod time;
