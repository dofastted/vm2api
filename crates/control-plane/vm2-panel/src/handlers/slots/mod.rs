//! 槽/虚拟机 routes (package P6; the directory is `slots/` because the repo .gitignore ignores `vms/`): `/api/panel/vms*` and the slot-scoped helpers of the same
//! inventory group (`panel-api.json` `group = 槽/虚拟机`, 84 kept endpoints).
//!
//! Node sources (2.0.148.2): `src/lib/admin/panel-routes.mjs` (the `/vms` branches),
//! `src/lib/admin/panel-api.mjs` (`buildVmList` / `buildVmDetail` / `enrichVm` and helpers),
//! `src/lib/admin/panel-live-credentials.mjs`, `src/lib/admin/user-vm-directory.mjs`.
//!
//! Write routes never touch slot files themselves: lifecycle, create, import/export, fleet and
//! kernel switch go through the vm2-slot service layer (S6/S6b), exits through the S5 exit
//! controller. The gate in [`crate::app`] has already applied RBAC, the tenant 404 (a user only
//! reaches their own slots) and the migration 409 before any handler here runs.
//!
//! Route checklist (P6, 84 endpoints). `owned by X` = registered in this group's table but
//! implemented by another package; `remaining` = answers 501 until ported.
//!
//! | route | status |
//! |---|---|
//! | `GET /vms` | done (SWR + ETag, panel-routes.mjs:5390, panel-api.mjs:1126) |
//! | `GET /vms/:id` | done (panel-routes.mjs:6416, panel-api.mjs:1229 `buildVmDetail`) |
//! | `POST /vms/:id/{start,stop,reload,recover,reset}`, `DELETE /vms/:id` | done (S6 `SlotLifecycle`) |
//! | `POST /vms/:id/restart` | done (vm2-slot `SlotCmd::Restart`) |
//! | `PATCH /vms/:id` | done (id → 400 `slot_id_immutable`; all other fields, panel-routes.mjs:6443) |
//! | `POST /vms/create` | done (create.rs over S6b `SlotLifecycle::create`) |
//! | `POST /vms/:id/schedulable`, `/vms/schedule/{hold,resume}`, `/vms/:id/auto-stop/cancel`, `PATCH /vms/:id/owner`, `/vms/:id/{activate,deactivate}`, `/vms/:id/cooldown/clear`, `/vms/:id/circuit/reset`, `GET /vms/fleet-status` | done (sched.rs) |
//! | `GET/PUT /vms/:id/package`, `POST /vms/package`, `POST /vms/fleet-update`, `POST /fleet/reconcile`, `POST /vms/slot-policy`, `POST /vms/reconcile-fingerprints` | done (fleet.rs over S6b) |
//! | `GET/PUT/PATCH /afo/mode`, `GET /suppliers`, `PUT/PATCH /vms/:id/supplier`, `POST /vms/:id/{warmup,warmup/graduate}`, `GET/PUT/DELETE /vms/:id/test-schedule`, `GET/PUT /test-schedule/default`, `POST /test-schedule/sync`, `GET /credentials/lifecycles(/events)`, `GET /vms/:id/{health,diagnose,desktop}`, `POST /vms/:id/{exit-probe,credentials/sync,collect-identity,usage/query,probe,claude-reset/query,claude-reset/redeem,reconcile-fingerprint,test-chat,count-tokens,desktop}`, `POST /probe`, `GET /test-models`, `GET/POST /health-probe`, `GET/POST /usage-probe`, `GET /lifecycle/reconcile`, `POST /vms/pool-policy`, `GET /vms/create-options` | done (ops.rs over `SlotOpsRuntime`) |
//! | `POST /vms/:id/update-claude-code` | done (fixed 410, panel-routes.mjs:7480) |
//! | `GET/POST /vms/:id/shell-ticket`, `desktop-ticket`, `GET /vms/:id/shell`, `/desktop/ws` | owned by P2 (done) |
//! | `GET /vms/:id/oauth/credential`, `GET /vms/:id/oauth/setup-token-session` | done (cred.rs, file reads) |
//! | `PUT /vms/:id/oauth/credential`, `POST /vms/:id/oauth/{exchange-code,generate-auth-url,refresh,to-setup-token}`, `POST /vms/:id/credential/clear`, `POST /vms/:id/reset-fingerprint`, `GET/PUT /vms/:id/seed-settings`, `POST /vms/import` | done (P6b, credw/ over `SlotCredRuntime` + vm2-oauth's single writer; golden tests/p6b_golden.rs) |

// The handlers answer early with an axum `Response` as their error value (`Result<_, Response>`,
// `?` on helpers); boxing it would only add an allocation per error path.
#![allow(clippy::result_large_err)]

pub mod afo_usage;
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
pub mod slot_lifecycle_routes;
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
            post(lifecycle::start),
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
        (
            Method::Get,
            "/api/panel/afo/usage",
            get(afo_usage::afo_usage),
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
            get(slot_lifecycle_routes::lifecycle_reconcile_get),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/reconcile/fix",
            post(slot_lifecycle_routes::lifecycle_reconcile_fix),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/slots",
            get(slot_lifecycle_routes::lifecycle_slots),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/slots/:id",
            get(slot_lifecycle_routes::lifecycle_slot_detail),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/quarantine",
            post(slot_lifecycle_routes::lifecycle_slot_quarantine),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/restore",
            post(slot_lifecycle_routes::lifecycle_slot_restore),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/slots/:id/retire",
            post(slot_lifecycle_routes::lifecycle_slot_retire),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/retire",
            post(slot_lifecycle_routes::lifecycle_retire_batch),
        ),
        (
            Method::Get,
            "/api/panel/lifecycle/archived",
            get(slot_lifecycle_routes::lifecycle_archived),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/breaker/reset",
            post(slot_lifecycle_routes::lifecycle_breaker_reset),
        ),
        (
            Method::Post,
            "/api/panel/lifecycle/judge/run",
            post(slot_lifecycle_routes::lifecycle_judge_run),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/retire",
            post(slot_lifecycle_routes::vm_retire),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/retire/cancel",
            post(slot_lifecycle_routes::vm_retire_cancel),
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

/// P6b: the credential-writing and seed routes (credw/).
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
