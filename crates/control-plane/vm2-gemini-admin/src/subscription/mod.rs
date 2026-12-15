//! The Gemini CRAG subscription (gemini/subscription.mjs, plan G4 with S8): one paid host
//! entitlement for the Gemini host, the Authority protocol (vm2-crag's transport and fetch),
//! seat binding per OAuth environment, deferred seat releases, recovery and the expired-quota
//! refresh the 15 s maintenance job drives.
//!
//! Ported in steps; this module currently has the token layer ([`tokens`]), the shared error
//! shape and the license messages. The [`crate::collab::GeminiSubscriptionApi`] seam lets the
//! panel run without it (Node without `cragSubscription`).

pub mod core;
pub mod tokens;

pub use core::{GeminiCragSubscription, PackageAuthority, PackageTrust};

use crate::error::PanelError;

pub type GResult<T> = Result<T, PanelError>;

/// `fail(code, status)` with the `GEMINI_LICENSE_MESSAGES` message (or the code).
pub fn gfail(code: &str, status: u16) -> PanelError {
    let message = crate::gemini_host::license_messages::license_message(code).unwrap_or(code);
    crate::gemini_host::GeminiError::with_message(code, status, message).into()
}
