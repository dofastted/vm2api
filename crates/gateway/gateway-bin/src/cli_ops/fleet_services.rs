//! `kin-gateway fleet-services`: native port of `legacy/scripts/fleet-services.mjs`.
//!
//! Post-upgrade slot refresh. The work goes through the running server: only that process holds
//! the cluster links.
//!
//! 1. wait until every node that hosts a slot has a ready link
//! 2. wrap-cli sync: local slots take the new kernel / cli-node files, node slots move onto a
//!    content-hashed image with the same payload
//! 3. telemetry: publish the saved VM-native policy and await its acknowledgment
//! 4. exit helpers running an older program are rebuilt one at a time
//!
//! `--reconcile` asks for the fleet reconcile instead of 2 to 4.

use std::time::Duration;

use serde_json::{Value, json};
use vm2_slot::env::SlotEnv;

use super::panel_client::{ApiError, Gateway, millis, with_dotenv};

const WAIT_MS: u64 = 120_000;
const POLL_MS: u64 = 2_000;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Node image builds stream the payload over SSH.
const SYNC_TIMEOUT_MS: u64 = 30 * 60_000;

/// Telemetry confirmation is not the upgrade: a CRAG that refuses or never acknowledges the
/// launch policy leaves the slot runnable (#4404).
const TELEMETRY_CONFIRMATION_CODES: [&str; 9] = [
    "telemetry_observation_unavailable",
    "crag_telemetry_apply_unavailable",
    "telemetry_preset_publish_failed",
    "telemetry_publish_failed",
    "telemetry_publication_superseded",
    "telemetry_config_failed",
    "telemetry_not_ready",
    "telemetry_audit_unavailable",
    "telemetry_update_failed",
];

const ENV_KEYS: [&str; 10] = [
    "KIN_MAINTAIN_FLEET_TIMEOUT_MS",
    "KIN_PROJECT_ROOT",
    "KIN_AUTO_SYNC_BASE",
    "HOST",
    "PORT",
    "VM2API_API_KEY",
    "KIN_API_KEY",
    "KIN_FLEET_LINK_WAIT_MS",
    "KIN_FLEET_READY_WAIT_MS",
    "KIN_FLEET_POLL_MS",
];

const USAGE: &str = "Usage: kin-gateway fleet-services [root] [concurrency] [options]

  --concurrency=N       Rolling concurrency (default: 4)
  --reconcile           Reconcile CRAG and telemetry instead of the post-upgrade refresh
  --dry-run             With --reconcile: preview only
  --pull-crag           With --reconcile: pull the CRAG release first
  --recreate-outdated   With --reconcile: allow recreating outdated containers
  --crag-tag=TAG        With --reconcile: pin the CRAG release or payload tag
  --components=LIST     With --reconcile: crag,telemetry
  -h, --help            Show this help

Exit codes: 0 success, 1 failure, 64 invalid arguments";

#[derive(Debug, PartialEq)]
struct Cli {
    root: String,
    concurrency: u64,
    reconcile: bool,
    dry_run: bool,
    pull_crag: bool,
    recreate_outdated: bool,
    crag_tag: String,
    components: Vec<String>,
}

/// `None`: `--help`.
fn parse(args: &[String], env: &SlotEnv) -> Result<Option<Cli>, String> {
    let mut cli = Cli {
        root: String::new(),
        concurrency: 4,
        reconcile: false,
        dry_run: false,
        pull_crag: false,
        recreate_outdated: false,
        crag_tag: String::new(),
        components: Vec::new(),
    };
    let mut positionals = Vec::new();
    let mut concurrency = None;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--reconcile" => cli.reconcile = true,
            "--dry-run" => cli.dry_run = true,
            "--pull-crag" => cli.pull_crag = true,
            "--recreate-outdated" => cli.recreate_outdated = true,
            a => match a.split_once('=') {
                Some(("--concurrency", v)) => concurrency = Some(v.to_owned()),
                Some(("--crag-tag", v)) => cli.crag_tag = v.to_owned(),
                Some(("--components", v)) => {
                    cli.components = v
                        .split(',')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
                _ if a.starts_with('-') => return Err(format!("Unknown option: {a}")),
                _ => positionals.push(a.to_owned()),
            },
        }
    }
    if let Some(n) = concurrency.or_else(|| positionals.get(1).cloned()) {
        cli.concurrency = n
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("--concurrency must be a positive integer")?;
    }
    let root = positionals
        .first()
        .cloned()
        .unwrap_or_else(|| env.trimmed("KIN_PROJECT_ROOT"));
    let root = root.trim_end_matches('/');
    cli.root = if root.is_empty() {
        "/opt/vm2api".into()
    } else {
        root.to_owned()
    };
    Ok(Some(cli))
}

fn data_of(path: &str, status: u16, mut body: Value) -> Result<Value, String> {
    if body.get("data").is_some_and(Value::is_object) {
        return Ok(body["data"].take());
    }
    let message = body["error"]["message"].as_str().map(str::to_owned);
    Err(format!(
        "{path}: {}",
        message.unwrap_or_else(|| format!("HTTP {status}"))
    ))
}

async fn post(
    gateway: &Gateway,
    path: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    match gateway.post(path, body, timeout).await {
        Ok(data) => Ok(data),
        // As the script: a report in `data` is read whatever the status, and its `ok` decides.
        Err(ApiError::Refused { data, .. }) if data.is_object() => Ok(data),
        Err(ApiError::Unanswered(why)) => Err(format!(
            "{path}: {why}; the gateway may still be working on it"
        )),
        Err(ApiError::Refused {
            status, message, ..
        }) if message.is_empty() => Err(format!("{path}: HTTP {status}")),
        Err(ApiError::Refused { message, .. }) => Err(format!("{path}: {message}")),
    }
}

/// Node ids of the slots, once the panel answers (503 while the gateway starts or hands over).
async fn slot_node_ids(gateway: &Gateway, env: &SlotEnv) -> Result<Vec<String>, String> {
    const PATH: &str = "/api/panel/vms";
    let wait = millis(env, "KIN_FLEET_READY_WAIT_MS", WAIT_MS);
    let deadline = tokio::time::Instant::now() + wait;
    let data = loop {
        let reason = match gateway.get(PATH, READ_TIMEOUT).await {
            Ok((503, _)) => "HTTP 503".to_owned(),
            Ok((status, body)) => break data_of(PATH, status, body)?,
            Err(e) => e,
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "{PATH}: control plane not ready after {} ms ({reason})",
                wait.as_millis()
            ));
        }
        tokio::time::sleep(millis(env, "KIN_FLEET_POLL_MS", POLL_MS)).await;
    };
    let items = data["items"]
        .as_array()
        .ok_or_else(|| format!("{PATH}: invalid slot list"))?;
    let mut ids: Vec<String> = Vec::new();
    for id in items.iter().filter_map(|v| v["node_id"].as_str()) {
        if !id.is_empty() && !ids.iter().any(|i| i == id) {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

/// Node ids still not ready when the wait ends. The server reconnects them on its own.
async fn wait_node_links(gateway: &Gateway, env: &SlotEnv, ids: &[String]) -> Vec<String> {
    const PATH: &str = "/api/panel/cluster/nodes";
    let deadline = tokio::time::Instant::now() + millis(env, "KIN_FLEET_LINK_WAIT_MS", WAIT_MS);
    let mut pending = ids.to_vec();
    loop {
        match gateway
            .get(PATH, READ_TIMEOUT)
            .await
            .and_then(|(status, body)| data_of(PATH, status, body))
        {
            Ok(data) => {
                let ready = |id: &String| {
                    data["items"].as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|n| n["id"] == id.as_str() && n["link"]["state"] == "ready")
                    })
                };
                pending = ids.iter().filter(|id| !ready(id)).cloned().collect();
            }
            Err(e) => eprintln!("[fleet-services] node link check failed: {e}"),
        }
        if pending.is_empty() || tokio::time::Instant::now() >= deadline {
            return pending;
        }
        tokio::time::sleep(millis(env, "KIN_FLEET_POLL_MS", POLL_MS)).await;
    }
}

fn kernel_summary(report: &Value) -> Value {
    let items: Vec<Value> = report["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            let ok = item["ok"] == true;
            let mut row = json!({
                "id": item["id"],
                "node_id": item["node_id"],
                "ok": ok,
                "kernel_changed": item["kernel_changed"] == true,
            });
            if !ok {
                row["code"] = item["code"].clone();
                row["error"] = item["error"].clone();
            }
            row
        })
        .collect();
    let count = |key: &str| report[key].as_u64().unwrap_or(0);
    json!({
        "ok": report["ok"] == true,
        "total": count("total"),
        "ok_count": count("ok_count"),
        "failed_count": count("failed_count"),
        "changed_count": count("changed_count"),
        "items": items,
    })
}

/// The report to print and whether the refresh succeeded.
struct Done {
    report: Value,
    ok: bool,
    warnings: Vec<String>,
}

fn ids_of<'a>(items: impl Iterator<Item = &'a Value>) -> String {
    items
        .map(|i| i["id"].as_str().unwrap_or("-"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn refresh_outcome(mut report: Value, kernels: Value) -> Done {
    let items = report["items"].as_array().cloned().unwrap_or_default();
    let mut warnings = Vec::new();
    if report["skipped_count"].as_u64().unwrap_or(0) > 0 {
        for item in items.iter().filter(|i| i["skipped"] == true) {
            let container = item["telemetry"]["container"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .unwrap_or("-");
            warnings.push(format!(
                "skipped {}: container unavailable ({container})",
                item["id"].as_str().unwrap_or("-")
            ));
        }
    }
    let code = |item: &Value| item["code"].as_str().unwrap_or("").to_owned();
    let failed: Vec<&Value> = items.iter().filter(|i| i["ok"] != true).collect();
    let unsupported = failed
        .iter()
        .filter(|i| code(i) == "telemetry_unsupported")
        .copied()
        .collect::<Vec<_>>();
    if !unsupported.is_empty() {
        warnings.push(format!(
            "telemetry unsupported skipped: {}",
            ids_of(unsupported.into_iter())
        ));
    }
    let confirming = |i: &&Value| TELEMETRY_CONFIRMATION_CODES.contains(&code(i).as_str());
    let unconfirmed: Vec<&Value> = failed.iter().copied().filter(confirming).collect();
    if !unconfirmed.is_empty() {
        warnings.push(format!(
            "telemetry policy not confirmed on {}; inspect the per-slot report and re-run the panel telemetry sync",
            ids_of(unconfirmed.into_iter())
        ));
    }
    let real = failed
        .iter()
        .any(|i| code(i) != "telemetry_unsupported" && !confirming(i));
    let ok = kernels["ok"] == true && !real;
    report["kernel_sync"] = kernels;
    Done {
        report,
        ok,
        warnings,
    }
}

/// Adds the exit-helper refresh: every helper left on an older program is named, and a failed
/// switch fails the upgrade.
fn egress_outcome(mut done: Done, egress: Value) -> Done {
    if let Some(error) = egress["error"].as_str() {
        done.warnings
            .push(format!("exit helper refresh did not complete: {error}"));
    }
    for item in egress["items"].as_array().into_iter().flatten() {
        let id = item["proxy_id"].as_str().unwrap_or("-");
        let why = item["error"].as_str().unwrap_or("");
        let old = match item["was"].as_str() {
            Some("go") => "Go",
            Some("rust") => "older Rust",
            _ => "unidentified",
        };
        done.warnings.push(match item["result"].as_str() {
            Some("replaced") if item["forwarding"] == false => format!(
                "exit helper {id} now runs the new program but did not forward before or after: {why}"
            ),
            Some("replaced") => continue,
            Some("failed") => format!(
                "exit helper {id} FAILED the switch from the {old} program (now running: {}): {why}; \
                 check this proxy, restarting its kin-cp-egress container clears a stuck helper",
                item["running"].as_str().unwrap_or("unknown")
            ),
            Some("not_attempted") => format!(
                "exit helper {id} still runs the {old} program: not attempted after the failure"
            ),
            Some("skipped") => {
                format!("exit helper {id} still runs the {old} program: not rebuilt, {why}")
            }
            Some("kept_go") => format!(
                "exit helper {id} still runs Go: KIN_EGRESS_ENGINE / KIN_EGRESS_BIN select the Go program"
            ),
            _ => format!("exit helper {id} left as it is: {why}"),
        });
    }
    done.ok &= egress["ok"] == true;
    done.report["egress_refresh"] = egress;
    done
}

fn reconcile_outcome(report: Value) -> Done {
    let deferred: Vec<&Value> = report["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["deferred"] == true && i["action"] != "skip")
        .collect();
    let warnings = if deferred.is_empty() {
        Vec::new()
    } else {
        vec![format!(
            "deferred recreate (pass --recreate-outdated to confirm): {}",
            ids_of(deferred.into_iter())
        )]
    };
    let ok = report["ok"] == true && report["summary"]["failed"].as_u64().unwrap_or(0) == 0;
    Done {
        report,
        ok,
        warnings,
    }
}

async fn execute(cli: &Cli, env: &SlotEnv) -> Result<Done, String> {
    let gateway = Gateway::new(env)?;
    let poll = millis(env, "KIN_FLEET_POLL_MS", POLL_MS);
    for _ in 0..90 {
        if gateway.health(Duration::from_secs(2)).await == Ok(200) {
            break;
        }
        tokio::time::sleep(poll).await;
    }
    if gateway.key.is_empty() {
        return Err("API key is unavailable; slot refresh skipped".into());
    }
    let node_ids = slot_node_ids(&gateway, env).await?;
    if !node_ids.is_empty() && !(cli.reconcile && cli.dry_run) {
        let offline = wait_node_links(&gateway, env, &node_ids).await;
        // Slots on these nodes fail below with node_not_ready; the rest still update.
        if !offline.is_empty() {
            eprintln!(
                "[fleet-services] node link not ready: {}",
                offline.join(", ")
            );
        }
    }
    let timeout = millis(env, "KIN_MAINTAIN_FLEET_TIMEOUT_MS", SYNC_TIMEOUT_MS);
    if cli.reconcile {
        let mut body = json!({
            "dry_run": cli.dry_run,
            "pull_crag": cli.pull_crag,
            "recreate_outdated_images": cli.recreate_outdated,
            "concurrency": cli.concurrency,
        });
        if !cli.crag_tag.is_empty() {
            body["crag_tag"] = json!(cli.crag_tag);
        }
        if !cli.components.is_empty() {
            body["components"] = json!(cli.components);
        }
        let report = post(&gateway, "/api/panel/fleet/reconcile", &body, timeout).await?;
        return Ok(reconcile_outcome(report));
    }
    let kernels = post(
        &gateway,
        "/api/panel/wrap-cli/sync",
        &json!({ "restart": true }),
        timeout,
    )
    .await?;
    let report = post(
        &gateway,
        "/api/panel/vms/fleet-update",
        &json!({ "action": "telemetry", "concurrency": cli.concurrency }),
        timeout,
    )
    .await?;
    // Last: the slots have their new files, and each switch cuts that exit's connections once.
    // A lost answer must not lose the reports above.
    let egress = post(
        &gateway,
        "/api/panel/proxies/refresh-helpers",
        &json!({}),
        timeout,
    )
    .await
    .unwrap_or_else(|error| json!({ "ok": false, "error": error, "items": [] }));
    Ok(egress_outcome(
        refresh_outcome(report, kernel_summary(&kernels)),
        egress,
    ))
}

pub fn run(args: &[String]) -> i32 {
    // `fleet-services --maintain …` is the older spelling of `vm-maintain …`.
    if args.iter().any(|a| a == "--maintain") {
        let rest: Vec<String> = args
            .iter()
            .filter(|a| *a != "--maintain")
            .cloned()
            .collect();
        return super::vm_maintain::run(&rest);
    }
    let process = ENV_KEYS.iter().fold(SlotEnv::from_process(), |env, key| {
        match std::env::var(key) {
            Ok(value) => env.with(key, &value),
            Err(_) => env,
        }
    });
    let cli = match parse(args, &process) {
        Ok(Some(cli)) => cli,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(error) => {
            eprintln!("[fleet-services] {error}\n{USAGE}");
            return 64;
        }
    };
    let env = with_dotenv(process, &cli.root);
    let outcome = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(execute(&cli, &env)));
    match outcome {
        Ok(done) => {
            println!("{}", done.report);
            for warning in done.warnings {
                eprintln!("[fleet-services] {warning}");
            }
            i32::from(!done.ok)
        }
        Err(error) => {
            eprintln!("[fleet-services] {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
