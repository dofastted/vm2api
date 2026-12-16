//! vm2d's slot-side port implementations (plan I2).
//!
//! The packages before this one defined small traits ("ports") for everything that touches a
//! slot's container, guest, kernel or host, and tested them with fakes. This crate holds the
//! production implementations over the real execution layer (vm2-slot's Docker Engine client,
//! `slot_exec`, the kin-slot-agent RPC, the lifecycle) so vm2d only has to wire them.
//!
//! See `README.md` for the port → implementation table and the exact wiring calls, and
//! `DIFFERENCES.md` for the departures from Node.
//!
//! Hard rules kept by everything here:
//! * a slot's exit is never changed by a port (exit changes go through the exit controller);
//! * "not found" is only an Engine 404 that names the object (vm2-slot's Engine client);
//! * a runner is (re)created only through `runner_image::resolve_runner_image`; an unpinned KVM
//!   container is never recreated because the image changed;
//! * a CRAG seat is reclaimed only after a confirmed destroy.

pub mod console;
pub mod crag;
pub mod create_env;
pub mod credentials;
pub mod desktop;
pub mod egress;
pub mod execution;
pub mod host;
pub mod identity;
pub mod install_boot;
pub mod kernel;
pub mod materialize;
pub mod node_boot;
pub mod node_console;
pub mod official_cc;
pub mod p6;
pub mod package_exit;
pub mod readiness;
pub mod rollback;
pub mod seed;
pub mod settings;
pub mod shell;
pub mod slot_payload;
pub mod slothost;
pub mod stores;
pub mod telemetry;
#[cfg(test)]
mod test_docker;

/// A boxed future (the ports' async style).
pub type BoxFut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
