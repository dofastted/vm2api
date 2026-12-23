//! `kin-gateway vm-maintain`: native port of `legacy/scripts/vm-maintain.mjs`.
//!
//! With the gateway up, every record and disk change happens inside it (one
//! `POST /api/panel/vms/:id/maintain` per slot, fleet components through
//! `POST /api/panel/fleet/reconcile`); this process only asks and reports. `--offline` repairs
//! slot records directly and leaves disks and runners to the gateway.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt as _;
use serde_json::{Value, json};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use vm2_slot::kind::is_kvm_runtime;
use vm2_slot::machine_spec::SystemRandom;
use vm2_slot::maintain::{
    ConfigCtx, DEFAULT_DISK_WARN_PCT, Finding, Item, Options, disk_target, fix_record,
    inspect_host_disk, normalize_components, record_drift, remove_rollback_dirs, rerun_command,
};
use vm2_slot::vm_file::{Patch, VmStore, is_valid_vm_id, scan_vm_records};

/// One slot request: drain (120 s) + state disk expansion (180 s) + stop + boot, plus whatever
/// is ahead of it on the slot's queue.
const SLOT_TIMEOUT_MS: u64 = 20 * 60_000;
/// Fleet components stream CRAG packages to nodes.
const FLEET_TIMEOUT_MS: u64 = 30 * 60_000;
const READY_WAIT_MS: u64 = 120_000;
const POLL_MS: u64 = 2_000;
/// Deferral reasons the lifecycle records as findings.
const DEFER_CODES: [&str; 3] = [
    "maintain_boot_refused",
    "slot_drain_timeout",
    "state_disk_runner_too_old",
];

const USAGE: &str = "Usage: kin-gateway vm-maintain [root] [options]

Modes:
  --dry-run             Preview inspection & remediation plan without mutating (default)
  --apply               Execute record fixes, disk resize and fleet reconcile

Options:
  --root=PATH           Project root (default: positional [root], KIN_PROJECT_ROOT, or /opt/vm2api)
  --ids=vm-01,vm-02     Comma-separated VM IDs to target
  --components=LIST     Subset of: inventory,config,disk,runtime,crag,telemetry,circuit
  --concurrency=N       Rolling concurrency 1..8 (default: 2)
  --disk-warn-pct=N     Guest disk usage threshold % (default: 80, range 50..99)
  --no-resize           Skip offline slot-state.ext4 / disk.qcow2 expansion under --apply
  --recreate-outdated   Allow recreating containers with outdated images or env drift
  --pull-crag           Pull CRAG release package before CRAG reconcile
  --crag-tag=TAG        Pin target CRAG release or payload tag
  --strict              Under --dry-run, exit 2 if any drift or warning is detected
  --offline             Repair slot records without the control plane (no disk or runner changes)
  --json                Output pure JSON report to stdout
  -h, --help            Show this help

Exit codes:
  0  Success (applied cleanly, or dry-run completed without --strict drift)
  1  One or more maintenance checks or remediations failed
  2  --strict detected pending drift or warnings in --dry-run
  64 Invalid CLI flags or arguments";

#[derive(Clone, Debug, PartialEq)]
struct Cli {
    root: String,
    ids: Option<Vec<String>>,
    components: Vec<String>,
    concurrency: usize,
    disk_warn_pct: f64,
    crag_tag: String,
    apply: bool,
    json: bool,
    recreate_outdated: bool,
    pull_crag: bool,
    no_resize: bool,
    strict: bool,
    offline: bool,
    help: bool,
}

impl Cli {
    fn has(&self, component: &str) -> bool {
        self.components.iter().any(|c| c == component)
    }
}

fn csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `parseMaintainArgs`.
fn parse(args: &[String], env: &SlotEnv) -> Result<Cli, String> {
    const VALUES: [&str; 6] = [
        "root",
        "ids",
        "components",
        "concurrency",
        "disk-warn-pct",
        "crag-tag",
    ];
    let mut cli = Cli {
        root: String::new(),
        ids: None,
        components: normalize_components(None).unwrap_or_default(),
        concurrency: 2,
        disk_warn_pct: DEFAULT_DISK_WARN_PCT,
        crag_tag: String::new(),
        apply: false,
        json: false,
        recreate_outdated: false,
        pull_crag: false,
        no_resize: false,
        strict: false,
        offline: false,
        help: false,
    };
    let mut dry_run = false;
    let mut positionals = Vec::new();
    for arg in args {
        if arg == "-h" || arg == "--help" {
            cli.help = true;
            continue;
        }
        let Some(flag) = arg.strip_prefix("--") else {
            if arg.starts_with('-') {
                return Err(format!("Unknown option: {arg}"));
            }
            positionals.push(arg.clone());
            continue;
        };
        if let Some((key, value)) = flag.split_once('=').filter(|(k, _)| !k.is_empty()) {
            match key {
                "root" => cli.root = value.to_owned(),
                "ids" => {
                    let ids = csv(value);
                    if ids.is_empty() || !ids.iter().all(|id| is_valid_vm_id(id)) {
                        return Err("--ids must be a non-empty list of valid VM IDs".into());
                    }
                    cli.ids = Some(ids);
                }
                "components" => {
                    cli.components = normalize_components(Some(&csv(value))).ok_or(
                        "--components must be a subset of: inventory,config,disk,runtime,crag,telemetry,circuit",
                    )?;
                }
                "concurrency" => {
                    cli.concurrency = value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=8).contains(n))
                        .ok_or("--concurrency must be an integer from 1 to 8")?;
                }
                "disk-warn-pct" => {
                    cli.disk_warn_pct = value
                        .parse::<f64>()
                        .ok()
                        .filter(|n| (50.0..=99.0).contains(n))
                        .ok_or("--disk-warn-pct must be between 50 and 99")?;
                }
                "crag-tag" => cli.crag_tag = value.trim().to_owned(),
                _ => return Err(format!("Unknown option: --{key}")),
            }
            continue;
        }
        match flag {
            "dry-run" => dry_run = true,
            "apply" => cli.apply = true,
            "json" => cli.json = true,
            "recreate-outdated" => cli.recreate_outdated = true,
            "pull-crag" => cli.pull_crag = true,
            "no-resize" => cli.no_resize = true,
            "strict" => cli.strict = true,
            "offline" => cli.offline = true,
            "help" => cli.help = true,
            k if VALUES.contains(&k) => {
                return Err(format!("Option --{k} requires a value (--{k}=...)"));
            }
            k => return Err(format!("Unknown option: --{k}")),
        }
    }
    if dry_run && cli.apply {
        return Err("Cannot specify both --dry-run and --apply".into());
    }
    if positionals.len() > 1 {
        return Err(format!(
            "Unexpected positional arguments: {}",
            positionals[1..].join(" ")
        ));
    }
    let root = [
        cli.root.clone(),
        positionals.first().cloned().unwrap_or_default(),
        env.get_or_empty("KIN_PROJECT_ROOT").to_owned(),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();
    let root = root.trim_end_matches('/');
    cli.root = if root.is_empty() {
        "/opt/vm2api".into()
    } else {
        root.to_owned()
    };
    Ok(cli)
}

/// Keys the CLI reads beyond the slot layer's own ([`SlotEnv::from_process`] drops them).
const CLI_ENV_KEYS: [&str; 10] = [
    "KIN_PROJECT_ROOT",
    "KIN_AUTO_SYNC_BASE",
    "PORT",
    "VM2API_API_KEY",
    "KIN_API_KEY",
    "VM2API_CONTAINER_NAME",
    "KIN_FLEET_READY_WAIT_MS",
    "KIN_FLEET_POLL_MS",
    "KIN_MAINTAIN_SLOT_TIMEOUT_MS",
    "KIN_MAINTAIN_FLEET_TIMEOUT_MS",
];

fn cli_env(read: impl Fn(&str) -> Option<String>) -> SlotEnv {
    CLI_ENV_KEYS
        .iter()
        .fold(SlotEnv::from_process(), |env, key| match read(key) {
            Some(value) => env.with(key, &value),
            None => env,
        })
}

/// `<root>/.env` fills what the process environment leaves unset.
fn with_dotenv(mut env: SlotEnv, root: &str) -> SlotEnv {
    let Ok(text) = std::fs::read_to_string(Path::new(root).join(".env")) else {
        return env;
    };
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
        let value = value.strip_suffix(['"', '\'']).unwrap_or(value).trim();
        if !key.is_empty() && env.get_or_empty(key).is_empty() {
            env = env.with(key, value);
        }
    }
    env
}

fn millis(env: &SlotEnv, key: &str, default: u64) -> Duration {
    Duration::from_millis(env.trimmed(key).parse().unwrap_or(default))
}

struct Gateway {
    http: reqwest::Client,
    base: String,
    key: String,
}

enum ApiError {
    /// No answer: the gateway may or may not have done the work.
    Unanswered(String),
    Refused {
        status: u16,
        code: String,
        message: String,
    },
}

impl Gateway {
    fn new(env: &SlotEnv) -> Result<Self, String> {
        let base = env.trimmed("KIN_AUTO_SYNC_BASE");
        let base = if base.is_empty() {
            let port = env.trimmed("PORT");
            let port = if port.is_empty() { "8787" } else { &port };
            format!("http://127.0.0.1:{port}")
        } else {
            base.trim_end_matches('/').to_owned()
        };
        let key = [env.trimmed("VM2API_API_KEY"), env.trimmed("KIN_API_KEY")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, base, key })
    }

    /// `/health`: `Ok(status)` when something answered.
    async fn health(&self) -> Result<u16, String> {
        self.http
            .get(format!("{}/health", self.base))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    }

    /// 200 only: a draining or starting gateway answers 503.
    async fn wait_ready(&self, wait: Duration, poll: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let reason = match self.health().await {
                Ok(200) => return Ok(()),
                Ok(status) => format!("HTTP {status}"),
                Err(e) => e,
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(reason);
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn post(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value, ApiError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.key)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                ApiError::Unanswered(if e.is_timeout() {
                    format!("no answer after {} s", timeout.as_secs())
                } else {
                    format!("request failed: {e}")
                })
            })?;
        let status = response.status().as_u16();
        let mut reply: Value = response
            .json()
            .await
            .map_err(|e| ApiError::Unanswered(format!("unreadable reply (HTTP {status}): {e}")))?;
        if status == 200 && reply.get("data").is_some_and(Value::is_object) {
            return Ok(reply["data"].take());
        }
        let text = |k: &str| reply["error"][k].as_str().unwrap_or("").to_owned();
        Err(ApiError::Refused {
            status,
            code: text("code"),
            message: text("message"),
        })
    }
}

/// The report row of a slot the gateway did not report on.
fn failed_item(record: &JsObject, env: &SlotEnv, error: String) -> Value {
    let mut item = Item::of(&JsValue::Object(record.clone()), env);
    item.error = Some(error);
    item.to_json()
}

fn unanswered(env: &SlotEnv, cli: &Cli, id: &str, why: &str) -> String {
    // A preview: it changes nothing and queues behind the job that may still be running.
    format!(
        "{why}; the gateway may still be working on it. Check later with: {}",
        rerun_command(env, &cli.components.join(","), id).replace(" --apply ", " --dry-run ")
    )
}

/// One slot through the gateway. `None`: it was deleted meanwhile.
async fn ask_slot(
    gateway: &Gateway,
    env: &SlotEnv,
    cli: &Cli,
    id: &str,
    record: &JsObject,
) -> Option<Value> {
    let body = json!({
        "dry_run": !cli.apply,
        "components": cli.components,
        "disk_warn_pct": cli.disk_warn_pct,
        "no_resize": cli.no_resize,
        "recreate_outdated": cli.recreate_outdated,
    });
    let path = format!("/api/panel/vms/{id}/maintain");
    let timeout = millis(env, "KIN_MAINTAIN_SLOT_TIMEOUT_MS", SLOT_TIMEOUT_MS);
    let deadline =
        tokio::time::Instant::now() + millis(env, "KIN_FLEET_READY_WAIT_MS", READY_WAIT_MS);
    let error = loop {
        match gateway.post(&path, &body, timeout).await {
            Ok(item) => return Some(item),
            Err(ApiError::Refused { code, .. }) if code == "vm_not_found" => return None,
            // Refused at the door while the slot layer starts: nothing was queued.
            Err(ApiError::Refused { code, .. })
                if code == "slot_runtime_unwired" && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(millis(env, "KIN_FLEET_POLL_MS", POLL_MS)).await;
            }
            Err(ApiError::Refused {
                status,
                code,
                message,
            }) => break format!("HTTP {status} {code}: {message}"),
            Err(ApiError::Unanswered(why)) => break unanswered(env, cli, id, &why),
        }
    };
    Some(failed_item(record, env, error))
}

fn push(item: &mut Value, key: &str, value: Value) {
    if let Some(list) = item[key].as_array_mut() {
        if !list.contains(&value) {
            list.push(value);
        }
    }
}

fn fail_item(item: &mut Value, error: &str) {
    item["ok"] = json!(false);
    if item["error"].is_null() {
        item["error"] = json!(error);
    }
}

fn text<'a>(v: &'a Value, keys: &[&str], default: &'a str) -> &'a str {
    keys.iter()
        .find_map(|k| v[*k].as_str().filter(|s| !s.is_empty()))
        .unwrap_or(default)
}

/// Fold the CRAG / telemetry report into the slot rows (`maintainFleet` step 5).
fn merge_reconcile(items: &mut [Value], report: &Value, apply: bool) {
    let row = |items: &mut [Value], id: &Value| items.iter().position(|i| &i["id"] == id);
    for entry in report["items"].as_array().into_iter().flatten() {
        let action = text(entry, &["action"], "skip");
        let Some(at) = row(items, &entry["id"]).filter(|_| action != "skip") else {
            continue;
        };
        let item = &mut items[at];
        let failed = entry["ok"] == false;
        push(
            item,
            "findings",
            json!({
                "code": format!("crag_{action}"),
                "severity": if failed { "error" } else { "fixable" },
                "detail": text(entry, &["reason", "code"], action),
            }),
        );
        if entry["deferred"] == true {
            item["deferred"] = json!(true);
        }
        if failed {
            fail_item(
                item,
                text(entry, &["error", "code"], "crag_reconcile_failed"),
            );
        } else if apply && ["hot_reload", "update_stopped", "recreate"].contains(&action) {
            push(item, "applied_actions", json!(format!("crag_{action}")));
        } else {
            push(item, "planned_actions", json!(format!("crag_{action}")));
        }
    }
    for entry in report["telemetry"]["items"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(at) = row(items, &entry["id"]).filter(|_| entry["skipped"] != true) else {
            continue;
        };
        let item = &mut items[at];
        if entry["ok"] == false {
            let error = text(entry, &["error", "code"], "telemetry_failed").to_owned();
            fail_item(item, &error);
            push(
                item,
                "findings",
                json!({ "code": "telemetry_failed", "severity": "error", "detail": error }),
            );
        } else if apply && entry["telemetry"]["applied"] == true {
            push(item, "applied_actions", json!("telemetry_sync"));
        }
    }
}

async fn ask_reconcile(gateway: &Gateway, env: &SlotEnv, cli: &Cli) -> Value {
    let components: Vec<&str> = ["crag", "telemetry"]
        .into_iter()
        .filter(|c| cli.has(c))
        .collect();
    let mut body = json!({
        "dry_run": !cli.apply,
        "components": components,
        "crag_tag": cli.crag_tag,
        "pull_crag": cli.pull_crag,
        "recreate_outdated_images": cli.recreate_outdated,
        "concurrency": cli.concurrency,
    });
    if let Some(ids) = &cli.ids {
        body["ids"] = json!(ids);
    }
    let timeout = millis(env, "KIN_MAINTAIN_FLEET_TIMEOUT_MS", FLEET_TIMEOUT_MS);
    let (code, error) = match gateway
        .post("/api/panel/fleet/reconcile", &body, timeout)
        .await
    {
        Ok(report) => return report,
        Err(ApiError::Refused {
            status,
            code,
            message,
        }) => (code, format!("HTTP {status}: {message}")),
        Err(ApiError::Unanswered(why)) => (
            "fleet_reconcile_unanswered".into(),
            format!("{why}; the gateway may still be working on it"),
        ),
    };
    json!({ "ok": false, "code": code, "error": error, "summary": { "failed": 1 }, "items": [] })
}

/// Record repairs without a gateway: what `--offline` may write safely.
fn offline_slot(
    store: &VmStore,
    env: &SlotEnv,
    cli: &Cli,
    routing: &JsValue,
    id: &str,
    record: &JsObject,
) -> Value {
    let root = cli.root.as_str();
    let value = JsValue::Object(record.clone());
    let kvm = is_kvm_runtime(&value);
    let local = !record.get("node_id").is_some_and(JsValue::truthy);
    let options = Options {
        apply: cli.apply,
        components: cli.components.clone(),
        disk_warn_pct: cli.disk_warn_pct,
        no_resize: cli.no_resize,
        recreate_outdated: false,
    };
    let host = inspect_host_disk(root, &value, env);
    let random = SystemRandom;
    let ctx = ConfigCtx {
        project_root: root,
        routing,
        env,
        container: None,
        host: &host,
        random: &random,
    };
    let mut item = Item::of(&value, env);
    item.target_gb = kvm.then(|| vm2_slot::capacity::slot_disk_gb(&value, routing));
    if options.has("config") {
        if kvm {
            let target = disk_target(&value, routing, &host, env);
            item.target_gb = Some(target.gb);
            if let Some(f) = target.finding {
                item.push(f, Some("fix_disk_gb_config"));
            }
        } else {
            item.target_gb = None;
        }
        for (finding, action) in record_drift(record, &ctx) {
            item.push(finding, action);
        }
    }
    let resize = options.has("disk") && local && item.inspect_disk(&host, None, cli.disk_warn_pct);
    if cli.apply {
        let grow = options.has("disk")
            && item.kvm_mode.is_some()
            && item
                .target_gb
                .is_some_and(|t| t > item.config_gb.unwrap_or(0.0));
        if options.has("config") || grow {
            if remove_rollback_dirs(root, &value) {
                item.done("cleanup_rollback_dirs");
            }
            let mut applied = Vec::new();
            let mut stored = None;
            let written = store.patch(id, |record| {
                (applied, stored) =
                    fix_record(record, &ctx, options.has("config"), None, cli.disk_warn_pct);
                if applied.is_empty() {
                    Patch::Skip
                } else {
                    Patch::Mutated
                }
            });
            match written {
                Ok(Some(_)) => {
                    applied.into_iter().for_each(|a| item.done(a));
                    item.target_gb = stored.or(item.target_gb);
                }
                Ok(None) => item.error = Some("vm not found".into()),
                Err(e) => item.error = Some(format!("vm record write failed: {e}")),
            }
        }
        if resize && !cli.no_resize {
            item.deferred = true;
            item.findings.push(Finding {
                code: "offline_resize_deferred",
                severity: "warn",
                detail: "disks are only expanded through the running control plane".into(),
            });
        }
    }
    item.to_json()
}

/// Outcome of every row and the totals (Node order: failed, remediated, deferred, warn, planned).
fn summarize(items: &mut [Value], reconcile: &Value) -> Value {
    let mut counts = [0_u64; 6];
    let mut drift = 0_u64;
    const OUTCOMES: [&str; 6] = [
        "healthy",
        "remediated",
        "planned",
        "deferred",
        "warn",
        "failed",
    ];
    let filled = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty());
    for item in items.iter_mut() {
        if filled(&item["findings"]) {
            drift += 1;
        }
        let warned = item["findings"]
            .as_array()
            .is_some_and(|a| a.iter().any(|f| f["severity"] == "warn"));
        let errored = item["findings"]
            .as_array()
            .is_some_and(|a| a.iter().any(|f| f["severity"] == "error"));
        let at = if item["ok"] == false || errored {
            5
        } else if filled(&item["applied_actions"]) {
            1
        } else if item["deferred"] == true {
            3
        } else if warned {
            4
        } else if filled(&item["planned_actions"]) {
            2
        } else {
            0
        };
        item["outcome"] = json!(OUTCOMES[at]);
        counts[at] += 1;
    }
    let mut failed = counts[5];
    if reconcile["ok"] == false && failed == 0 {
        failed = reconcile["summary"]["failed"]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(1);
    }
    json!({
        "total": items.len(),
        "healthy": counts[0],
        "drift_found": drift,
        "remediated": counts[1],
        "planned": counts[2],
        "deferred": counts[3],
        "warned": counts[4],
        "failed": failed,
    })
}

/// Why a deferred row waits: the recorded code, else what it needs.
fn deferral(item: &Value) -> (String, String) {
    let recorded = item["findings"].as_array().into_iter().flatten().find(|f| {
        let code = text(f, &["code"], "");
        DEFER_CODES.contains(&code) || code == "offline_resize_deferred"
    });
    if let Some(f) = recorded {
        return (
            text(f, &["code"], "").to_owned(),
            text(f, &["detail"], "").to_owned(),
        );
    }
    let needs_flag = item["planned_actions"]
        .as_array()
        .is_some_and(|a| a.iter().any(|p| p == "needs_recreate"));
    if needs_flag {
        (
            "needs_recreate".into(),
            "rerun with --recreate-outdated to rebuild the container".into(),
        )
    } else {
        (
            "next_start".into(),
            "applies when the slot starts next".into(),
        )
    }
}

fn table(report: &Value) -> String {
    let s = &report["summary"];
    let mut lines = vec![format!(
        "[vm-maintain] mode={} total={} healthy={} drift={} remediated={} planned={} deferred={} warned={} failed={}",
        text(report, &["mode"], ""),
        s["total"],
        s["healthy"],
        s["drift_found"],
        s["remediated"],
        s["planned"],
        s["deferred"],
        s["warned"],
        s["failed"]
    )];
    let empty = Vec::new();
    let items = report["items"].as_array().unwrap_or(&empty);
    if items.is_empty() {
        lines.push("(no VMs matched)".into());
    } else {
        let mut rows = vec![
            [
                "ID",
                "RUNTIME",
                "STATUS",
                "DISK(cfg/tgt/host)",
                "GUEST_DF",
                "OUTCOME",
                "DETAILS",
            ]
            .map(str::to_owned),
        ];
        for item in items {
            let disk = &item["disk"];
            let gb = |k: &str| {
                disk[k]
                    .as_u64()
                    .map_or_else(|| "-".into(), |n| format!("{n}G"))
            };
            let host = disk["host_bytes"].as_u64().map_or_else(
                || "-".into(),
                |b| format!("{}M", (b as f64 / f64::from(1 << 20)).round()),
            );
            let runtime = match item["kvm_mode"].as_str() {
                Some(mode) => format!("{}:{mode}", text(item, &["runtime"], "-")),
                None => text(item, &["runtime"], "-").to_owned(),
            };
            let applied: Vec<&str> = item["applied_actions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let codes: Vec<&str> = item["findings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f["code"].as_str())
                .collect();
            let mut detail = match item["error"].as_str() {
                Some(e) => e.to_owned(),
                None if !applied.is_empty() => format!("applied:{}", applied.join(",")),
                None if !codes.is_empty() => codes.join(","),
                None => "ok".into(),
            };
            if item["deferred"] == true {
                detail = format!("{detail} deferred:{}", deferral(item).0);
            }
            rows.push([
                text(item, &["id"], "-").to_owned(),
                runtime,
                text(item, &["status"], "-").to_owned(),
                format!("{}/{}/{host}", gb("config_gb"), gb("target_gb")),
                disk["guest_used_pct"]
                    .as_u64()
                    .map_or_else(|| "-".into(), |n| format!("{n}%")),
                text(item, &["outcome"], "-").to_owned(),
                detail,
            ]);
        }
        let widths: Vec<usize> = (0..7)
            .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
            .collect();
        rows.insert(1, std::array::from_fn(|i| "-".repeat(widths[i])));
        for row in rows {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, w)| format!("{cell:<w$}"))
                .collect();
            lines.push(cells.join("  "));
        }
    }
    for skip in report["skipped"].as_array().into_iter().flatten() {
        lines.push(format!(
            "skipped {}: {}",
            text(skip, &["component"], ""),
            text(skip, &["reason"], "")
        ));
    }
    lines.join("\n")
}

/// One line per deferred slot, with what to do about it (stderr: stdout may be JSON).
fn deferred_lines(report: &Value, env: &SlotEnv, cli: &Cli) -> Vec<String> {
    report["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["deferred"] == true)
        .map(|item| {
            let id = text(item, &["id"], "-");
            let (code, detail) = deferral(item);
            format!(
                "[vm-maintain] deferred {id}: {code}: {detail}. Rerun: {}",
                rerun_command(env, &cli.components.join(","), id)
            )
        })
        .collect()
}

fn exit_code(cli: &Cli, report: &Value) -> i32 {
    let s = &report["summary"];
    let count = |k: &str| s[k].as_u64().unwrap_or(0);
    if count("failed") > 0 {
        1
    } else if !cli.apply && cli.strict && (count("drift_found") > 0 || count("warned") > 0) {
        2
    } else {
        0
    }
}

async fn execute(cli: &Cli, env: &SlotEnv) -> Result<Value, String> {
    let store = VmStore::new(
        cli.root.clone(),
        std::sync::Arc::new(vm2_slot::util::SystemClock),
    );
    let all = scan_vm_records(&store.vms_dir()).0;
    let vm_files = all.len();
    let slots: Vec<(String, JsObject)> = all
        .into_iter()
        .filter(|(id, _)| cli.ids.as_ref().is_none_or(|ids| ids.contains(id)))
        .collect();
    let gateway = Gateway::new(env)?;
    let mut skipped = Vec::new();
    let mut skip = |component: &str, reason: &str| {
        if cli.has(component) {
            skipped.push(json!({ "component": component, "reason": reason }));
        }
    };
    skip(
        "inventory",
        "the gateway leader reconciles vms/*.json into PostgreSQL when it starts",
    );
    skip(
        "circuit",
        "circuit state is in scheduler memory and expired cooldowns are ignored when read",
    );
    let fleet = (cli.has("crag") || cli.has("telemetry")) && !slots.is_empty();
    let mut reconcile = Value::Null;

    let mut items: Vec<Value> = if cli.offline {
        if cli.apply && gateway.health().await.is_ok() {
            return Err(format!(
                "a control plane is answering at {}; run without --offline so that only it writes slot records",
                gateway.base
            ));
        }
        for component in ["runtime", "crag", "telemetry"] {
            skip(component, "needs the running control plane (--offline)");
        }
        let routing_file = match env.trimmed("KIN_ROUTING_FILE") {
            s if s.is_empty() => {
                crate::config::resolve_project_config_file(Path::new(&cli.root), "routing.json")
            }
            s => PathBuf::from(s),
        };
        let routing = std::fs::read_to_string(routing_file)
            .ok()
            .and_then(|t| jsjson::parse(&t).ok())
            .unwrap_or(JsValue::Null);
        slots
            .iter()
            .map(|(id, record)| offline_slot(&store, env, cli, &routing, id, record))
            .collect()
    } else {
        if gateway.key.is_empty() {
            return Err(format!(
                "no API key (VM2API_API_KEY or KIN_API_KEY, environment or {}/.env); nothing was changed",
                cli.root
            ));
        }
        let wait = millis(env, "KIN_FLEET_READY_WAIT_MS", READY_WAIT_MS);
        if let Err(reason) = gateway
            .wait_ready(wait, millis(env, "KIN_FLEET_POLL_MS", POLL_MS))
            .await
        {
            return Err(format!(
                "control plane at {} not ready after {} s ({reason}); nothing was changed. Start it and rerun, or pass --offline to repair slot records only",
                gateway.base,
                wait.as_secs()
            ));
        }
        let items = futures_util::stream::iter(&slots)
            .map(|(id, record)| ask_slot(&gateway, env, cli, id, record))
            .buffered(cli.concurrency)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if fleet {
            reconcile = ask_reconcile(&gateway, env, cli).await;
        }
        items
    };

    merge_reconcile(&mut items, &reconcile, cli.apply);
    let summary = summarize(&mut items, &reconcile);
    Ok(json!({
        "ok": summary["failed"] == 0,
        "mode": if cli.apply { "apply" } else { "dry_run" },
        "project_root": cli.root,
        "components": cli.components,
        "disk_warn_pct": cli.disk_warn_pct,
        "inventory": { "vm_files": vm_files },
        "summary": summary,
        "items": items,
        "reconcile": reconcile,
        "skipped": skipped,
    }))
}

pub fn run(args: &[String]) -> i32 {
    let process = cli_env(|key| std::env::var(key).ok());
    let cli = match parse(args, &process) {
        Ok(cli) => cli,
        Err(error) => {
            eprintln!("[vm-maintain] {error}");
            eprintln!("{USAGE}");
            return 64;
        }
    };
    if cli.help {
        println!("{USAGE}");
        return 0;
    }
    let env = with_dotenv(process, &cli.root);
    let outcome = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(execute(&cli, &env)));
    match outcome {
        Ok(report) => {
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                println!("{}", table(&report));
            }
            for line in deferred_lines(&report, &env, &cli) {
                eprintln!("{line}");
            }
            exit_code(&cli, &report)
        }
        Err(error) => {
            eprintln!("[vm-maintain] {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
