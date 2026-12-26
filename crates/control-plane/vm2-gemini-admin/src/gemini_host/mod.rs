//! Thin Gemini host-management client and error/license tables embedded inside
//! `vm2-gemini-admin` (zero inference dataplane code).

pub mod error;
pub mod host;
pub mod host_sync;
pub mod host_tables;
pub mod http1;
pub mod license_messages;
pub mod maintenance;

pub use error::GeminiError;
