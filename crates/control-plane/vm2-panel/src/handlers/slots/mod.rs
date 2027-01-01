#![allow(clippy::result_large_err)]

pub mod availability;
pub mod billing;
pub mod cache;
pub mod create;
pub mod cred;
pub mod credw;
pub mod detail;
pub mod fleet;
pub mod js;
pub mod lifecycle;
pub mod lifecycle_view;
pub mod list;
pub mod misc;
pub mod ops;
pub mod patch;
pub mod process_status;
pub mod quota;
pub mod sched;
pub mod summary;
pub mod tz;
pub mod view;

use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::routing::{MethodRouter, get, post};

pub use list::{NoSlotData, SlotDataSource, SlotsService};
pub use view::ListInputs;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    let mut out = vec![
        (Method::Get, "/api/panel/vms", get(list::list_vms)),
        (Method::Get, "/api/panel/vms/:id", get(list::get_vm)),
        (
            Method::Patch,
            "/api/panel/vms/:id",
            axum::routing::patch(patch::patch_vm),
        ),
        (
            Method::Delete,
            "/api/panel/vms/:id",
            axum::routing::delete(lifecycle::delete),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/start",
            post(lifecycle::start_request),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/stop",
            post(lifecycle::stop),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/reload",
            post(lifecycle::reload),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/recover",
            post(lifecycle::recover),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/reset",
            post(lifecycle::reset),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/schedulable",
            post(sched::schedulable),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/siwc/enabled",
            post(sched::siwc_enabled),
        ),
        (
            Method::Post,
            "/api/panel/vms/schedule/hold",
            post(sched::schedule_hold),
        ),
        (
            Method::Post,
            "/api/panel/vms/schedule/resume",
            post(sched::schedule_resume),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/auto-stop/cancel",
            post(sched::auto_stop_cancel),
        ),
        (
            Method::Patch,
            "/api/panel/vms/:id/owner",
            axum::routing::patch(sched::owner),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/activate",
            post(sched::activate),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/deactivate",
            post(sched::deactivate),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/cooldown/clear",
            post(sched::cooldown_clear),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/circuit/reset",
            post(sched::circuit_reset),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/maintain",
            post(sched::maintain),
        ),
        (
            Method::Get,
            "/api/panel/vms/fleet-status",
            get(sched::fleet_status),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/package",
            get(fleet::export_package),
        ),
        (
            Method::Put,
            "/api/panel/vms/:id/package",
            axum::routing::put(fleet::put_package),
        ),
        (
            Method::Post,
            "/api/panel/vms/package",
            post(fleet::post_package),
        ),
        (
            Method::Post,
            "/api/panel/vms/fleet-update",
            post(fleet::fleet_update),
        ),
        (
            Method::Post,
            "/api/panel/fleet/reconcile",
            post(fleet::fleet_reconcile),
        ),
        (
            Method::Post,
            "/api/panel/vms/slot-policy",
            post(fleet::slot_policy),
        ),
        (
            Method::Post,
            "/api/panel/vms/reconcile-fingerprints",
            post(fleet::reconcile_fingerprints),
        ),
    ];
    out.extend(misc::handlers());
    out.extend(ops_handlers());
    out.extend(credw_handlers());
    out
}

fn ops_handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    use axum::routing::{delete, patch, put};
    vec![
        (Method::Get, "/api/panel/afo/mode", get(ops::afo_mode_get)),
        (Method::Put, "/api/panel/afo/mode", put(ops::afo_mode_put)),
        (
            Method::Patch,
            "/api/panel/afo/mode",
            patch(ops::afo_mode_put),
        ),
        (Method::Get, "/api/panel/suppliers", get(ops::suppliers)),
        (
            Method::Put,
            "/api/panel/vms/:id/supplier",
            put(ops::supplier),
        ),
        (
            Method::Patch,
            "/api/panel/vms/:id/supplier",
            patch(ops::supplier),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/restart",
            post(ops::restart),
        ),
        (Method::Post, "/api/panel/vms/:id/warmup", post(ops::warmup)),
        (
            Method::Post,
            "/api/panel/vms/:id/warmup/graduate",
            post(ops::warmup_graduate),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/test-schedule",
            get(ops::test_schedule),
        ),
        (
            Method::Put,
            "/api/panel/vms/:id/test-schedule",
            put(ops::test_schedule),
        ),
        (
            Method::Delete,
            "/api/panel/vms/:id/test-schedule",
            delete(ops::test_schedule),
        ),
        (
            Method::Get,
            "/api/panel/test-schedule/default",
            get(ops::test_schedule_default),
        ),
        (
            Method::Put,
            "/api/panel/test-schedule/default",
            put(ops::test_schedule_default),
        ),
        (
            Method::Post,
            "/api/panel/test-schedule/sync",
            post(ops::test_schedule_sync),
        ),
        (
            Method::Get,
            "/api/panel/credentials/lifecycles",
            get(ops::credential_lifecycles),
        ),
        (
            Method::Get,
            "/api/panel/credentials/lifecycles/events",
            get(ops::credential_lifecycle_events),
        ),
        (Method::Get, "/api/panel/vms/:id/health", get(ops::health)),
        (
            Method::Get,
            "/api/panel/vms/:id/diagnose",
            get(ops::diagnose),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/exit-probe",
            post(ops::exit_probe),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/credentials/sync",
            post(ops::credentials_sync),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/collect-identity",
            post(ops::collect_identity),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/usage/query",
            post(ops::usage_query),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/probe",
            post(ops::probe_one),
        ),
        (Method::Post, "/api/panel/probe", post(ops::probe_all)),
        (
            Method::Post,
            "/api/panel/vms/:id/claude-reset/query",
            post(ops::claude_reset_query),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/claude-reset/redeem",
            post(ops::claude_reset_redeem),
        ),
        (Method::Get, "/api/panel/test-models", get(ops::test_models)),
        (
            Method::Get,
            "/api/panel/health-probe",
            get(ops::health_probe_get),
        ),
        (
            Method::Post,
            "/api/panel/health-probe",
            post(ops::health_probe_post),
        ),
        (
            Method::Get,
            "/api/panel/usage-probe",
            get(ops::usage_probe_get),
        ),
        (
            Method::Post,
            "/api/panel/usage-probe",
            post(ops::usage_probe_post),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/reconcile",
            get(ops::lifecycle_reconcile),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/reconcile-fingerprint",
            post(ops::reconcile_fingerprint),
        ),
        (
            Method::Post,
            "/api/panel/vms/pool-policy",
            post(ops::pool_policy),
        ),
        (
            Method::Get,
            "/api/panel/vms/create-options",
            get(ops::create_options),
        ),
        (Method::Post, "/api/panel/vms/create", post(create::create)),
        (
            Method::Get,
            "/api/panel/vms/:id/oauth/credential",
            get(cred::oauth_credential),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/oauth/setup-token-session",
            get(cred::setup_token_session),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/test-chat",
            post(ops::test_chat),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/count-tokens",
            post(ops::count_tokens),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/desktop",
            get(ops::desktop_get),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/desktop",
            post(ops::desktop_post),
        ),
    ]
}

fn credw_handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    use axum::routing::put;
    vec![
        (
            Method::Put,
            "/api/panel/vms/:id/oauth/credential",
            put(credw::edit::put_credential),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/oauth/to-setup-token",
            post(credw::edit::to_setup_token),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/credential/clear",
            post(credw::clear::clear),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/oauth/refresh",
            post(credw::refresh::refresh),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/oauth/generate-auth-url",
            post(credw::authlink::generate_auth_url),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/oauth/exchange-code",
            post(credw::authlink::exchange_code),
        ),
        (
            Method::Post,
            "/api/panel/vms/import",
            post(credw::import::import),
        ),
        (
            Method::Post,
            "/api/panel/vms/account-import/auth-url",
            post(credw::account_import::auth_url),
        ),
        (
            Method::Post,
            "/api/panel/vms/account-import/exchange",
            post(credw::account_import::exchange),
        ),
        (
            Method::Post,
            "/api/panel/vms/account-import/commit",
            post(credw::account_import::commit),
        ),
        (
            Method::Post,
            "/api/panel/codex/batch/preview",
            post(credw::batch::preview),
        ),
        (
            Method::Get,
            "/api/panel/codex/batch/capacity",
            axum::routing::get(credw::batch::capacity),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/seed-settings",
            axum::routing::get(credw::seed::get_seed_settings),
        ),
        (
            Method::Put,
            "/api/panel/vms/:id/seed-settings",
            put(credw::seed::put_seed_settings),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/reset-fingerprint",
            post(credw::fingerprint::reset_fingerprint),
        ),
    ]
}
