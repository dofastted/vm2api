//! Native CLI subcommands for zero-Node production boot and blue-green migration guard.
//!
//! Dispatched at the very top of `main()` before `tracing_subscriber` or `GatewayConfig::from_env()`
//! so stdout remains pure JSON / CLI output with zero log noise.

pub mod codex_kernel_owner;
pub mod crag_os_sync;
mod fetch_installer;
pub mod fleet_services;
pub mod migration_guard;
pub mod node_preflight;
pub mod official_cc_resident;
mod panel_client;
pub mod pull_os;
pub mod seed_crag;
pub mod update_crag;
pub mod upgrade_probe;
pub mod vm_maintain;

use std::io::Write;

/// Inspect `std::env::args()` and execute a CLI subcommand when requested.
///
/// Returns `Some(exit_code)` when a recognized subcommand ran (the caller should exit with that
/// code without booting the HTTP gateway), or `None` to continue normal `kin-gateway` startup.
pub fn maybe_run_from_args() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    let subcommand = args.next()?;
    let rest: Vec<String> = args.collect();
    let code = match subcommand.as_str() {
        "seed-crag" => seed_crag::run(&rest),
        "fetch-installer" => fetch_installer::run(&rest),
        "migration-guard" => migration_guard::run(&rest),
        "node-preflight" => node_preflight::run(&rest),
        "pull-os" => pull_os::run(&rest),
        "vm-maintain" => vm_maintain::run(&rest),
        "crag-os-sync" => crag_os_sync::run(&rest),
        "fleet-services" => fleet_services::run(&rest),
        "update-crag" => update_crag::run(&rest),
        "upgrade-probe" => upgrade_probe::run(&rest),
        codex_kernel_owner::NAME => codex_kernel_owner::run(&rest),
        vm2_hostports::official_cc::RESIDENT_SUBCOMMAND => official_cc_resident::run(&rest),
        _ => return None,
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    Some(code)
}
