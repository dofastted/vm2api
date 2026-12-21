//! vm2-core: the shared base of the vm2d rewrite (architecture §3.1, plan F2).
//!
//! - [`state`]: `AppState` (env, config, snapshots, role, invalidation sink, typed extensions).
//! - [`snapshot`]: `ArcSwap` blocks with a process-wide generation.
//! - [`env`] / [`config`]: the env table (same names/defaults as Node) and `loadConfig()`.
//! - [`routing`]: routing.json read / normalize / write-back (byte-identical to Node).
//! - [`errors`]: error taxonomy, client error bodies, request-log error classes.
//! - [`crypto`]: `enc:v1` (interchangeable with Node db/secure.mjs).
//! - [`client_ip`], [`role`], [`commit`] (`Committed<T>` / `Invalidation`).
//! - [`jscompat_local`]: JS semantics until `vm2-jscompat` lands.
//!
//! Node behaviour that is deliberately different is listed in DIFFERENCES.md.

pub mod client_ip;
pub mod commit;
pub mod config;
pub mod crag_target;
pub mod crypto;
pub mod env;
pub mod errors;
pub mod jscompat_local;
pub mod role;
pub mod routing;
pub mod snapshot;
pub mod state;

pub use commit::{Committed, Invalidation, InvalidationSink};
pub use config::CoreConfig;
pub use env::EnvMap;
pub use errors::ApiError;
pub use role::{Role, RoleCell, RoleState};
pub use snapshot::{RoutingSnapshot, SnapshotCell, Snapshots};
pub use state::AppState;
