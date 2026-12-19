//! vm2 Gemini (Hajimi) admin side — plan work package G4.
//!
//! Node sources (read-only reference, `src/lib/gemini/`):
//! - `routes.mjs` `createGeminiPanelHandler` (:3285-6976) → [`panel`]: the 46
//!   `/api/panel/gemini*` endpoints minus HTTP plumbing. A handler gets a [`request::PanelRequest`]
//!   (method, path, raw URL, headers, body bytes, panel identity) and returns an
//!   [`answer::PanelAnswer`] (status, JSON body, headers). The panel package wires it under its
//!   ACL gate; this crate never sees an unauthorized caller.
//! - the panel catch block (routes.mjs:6907-6973) → [`error`] (byte-identical Chinese
//!   `HOST_ERRORS` / `RUN_ERRORS` messages come from `vm2_gemini::host_tables`).
//! - `lastGoodInventory` (routes.mjs:3372, :4437, :6909-6925) → [`inventory`].
//! - `http/respond.mjs` `createSendCachedJson`, `deriveEtag`, `cache-client.mjs` `computeEtag`
//!   → [`etag`].
//!
//! Deliberate departures from Node are listed in DIFFERENCES.md next to this crate.

// `GeminiError` (vm2-gemini) mirrors the Node error property bag; boxing it on every failure
// path would buy nothing.
#![allow(clippy::result_large_err, clippy::large_enum_variant)]

pub mod answer;
pub mod axum_routes;
pub mod background;
pub mod collab;
pub mod envview;
pub mod error;
pub mod etag;
pub mod gemini_host;
pub mod host_api;
pub mod inventory;
pub mod jsv;
pub mod oauth_import;
pub mod onboarding;
pub mod package;
pub mod panel;
pub mod prefs;
pub mod reconcile;
pub mod request;
pub mod run_errors;
pub mod slot_identity;
pub mod subscription;
pub mod supplier;
pub mod terminal;
pub mod terminal_ws;
pub mod testchat;
pub mod usage_probe;
pub mod validation_probe;
pub mod view;

pub use answer::PanelAnswer;
pub use error::PanelError;
pub use host_api::HostApi;
pub use panel::{GeminiPanel, GeminiPanelDeps};
pub use request::{PanelIdentity, PanelRequest};
