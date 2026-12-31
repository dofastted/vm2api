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
pub mod view;

pub use answer::PanelAnswer;
pub use error::PanelError;
pub use host_api::HostApi;
pub use panel::{GeminiPanel, GeminiPanelDeps};
pub use request::{PanelIdentity, PanelRequest};
