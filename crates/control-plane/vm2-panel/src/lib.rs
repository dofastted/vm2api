//! vm2 panel API foundation (axum): the HTTP layer the existing React console (`web/`) talks to.
//!
//! * [`routes`] — declarative route table (388 kept endpoints of inventory/panel-api.json, one
//!   module per group); unported endpoints answer 501.
//! * [`app`] — the entry gate replicating `server.mjs` + `handlePanelInner` ordering: security
//!   headers, URL normalization, CORS, controller role 503s, sessions / master key / integration,
//!   CRAG-shop buyers, RBAC ([`acl`]), tenant 404s, migration 409, post-write hooks.
//! * [`auth`], [`session`], [`twofa`], [`totp`], [`password`], [`limits`] — Node-compatible
//!   sessions (`panel_sessions`), TOTP 2FA, scrypt passwords, login brute-force guard.
//! * [`sse`], [`ws`] — panel stream registry (closed on handover), replayable `epoch:seq` hub,
//!   one-time WebSocket tickets.
//!
//! Only [`auth`] answers 401: the console treats any 401 as an expired session.

pub mod acl;
pub mod afo_key_meta;
pub mod aggregator;
pub mod app;
pub mod auth;
pub mod backup;
pub mod billing_stats;
pub mod body;
pub mod config;
pub mod gemini_viewer;
pub mod handlers;
pub mod jscompat_local;
pub mod lifecycle;
pub mod limits;
pub mod live_logs;
pub mod logview;
pub mod mutation;
pub mod node_headers;
pub mod notify;
pub mod origin;
pub mod p10;
pub mod p5;
pub mod p7;
pub mod p8;
pub mod password;
pub mod pgrow;
pub mod pool_share;
pub mod pool_share_page;
pub mod pool_viewer;
pub mod response;
pub mod routes;
pub mod routing;
pub mod security;
pub mod services;
pub mod session;
pub mod shop_route;
pub mod slot_archive;
pub mod slot_inventory;
pub mod slot_judge;
pub mod slot_reconciler;
pub mod slot_retire;
pub mod slot_usage;
pub mod sse;
pub mod state;
pub mod store;
pub mod streams;
pub mod swr;
pub mod totp;
pub mod twofa;
pub mod tz;
pub mod usage;
pub mod usage_log_stream;
pub mod usage_profile;
pub mod usage_stats;
pub mod ws;

pub use app::{IntegrationDelegated, IntegrationTokenId, TransportInfo, is_panel_path, panel_app};
pub use config::{Env, PanelConfig};
pub use state::{PanelState, PanelStateBuilder};
