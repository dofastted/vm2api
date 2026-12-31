//! Invariants: never rebind exits, never create/remove containers, treat only container-named Engine 404
//! as missing, and never cycle PG pending-delete slots.

pub mod catalog;
pub mod cgroup;
pub mod cluster;
pub mod install;
pub mod reaper;
pub mod recover;
pub mod restart_policy;
pub mod shell;
