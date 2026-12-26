//! PANELSLOT: `readSlotProcessStatus({ projectRoot, vm, routing, health, timeoutMs })`
//! (src/lib/vm/slot-process-status.mjs:106) — the drawer's `kernel.telemetry` / `process_topology`
//! — with `sanitizeCragTelemetryStatus` (transport/rust-kernel-client.mjs:868), the
//! `supportsCragTelemetry*` capability checks (:822-836), `verifyCragTelemetryPolicy` (:962),
//! `isTelemetryEnabled` (protocol/seed-policy.mjs:19) and `telemetryUploadInterval` /
//! `telemetryAuditRetentionDays` (vm/native-telemetry.mjs:17-29).
//!
//! The kernel reads are ports: [`ProcessProbe::health`] is `rustKernelHealth(slotExec(vm),
//! { timeoutMs })` (an `Err` is Node's thrown health call) and [`ProcessProbe::telemetry_apply`] is
//! `callWorkerPost(exec, '/internal/v1/telemetry/apply', body, { requireInternalToken: true })` as
//! `(status, body)`. Golden: tests/panelslot_detail.rs (gen/panelslot_detail.mjs, 360 cases).

use super::detail::{crag_telemetry_status, named_kernel, to_public_kernel_health};
use super::js::Obj;
use async_trait::async_trait;
use serde_json::{Value, json};
use vm2_slot::kernel_config::{
    CAP_CRAG_NATIVE_TUI_TELEMETRY_V1, CAP_CRAG_SHM_INMEM_TELEMETRY_V1, GuestIdentity,
};

/// The kernel side of `readSlotProcessStatus`.
#[async_trait]
pub trait ProcessProbe: Send + Sync {
    /// `health(exec, { timeoutMs })`; `Err` = the call threw.
    async fn health(&self) -> Result<Value, ()>;
    /// `callWorkerPost(exec, '/internal/v1/telemetry/apply', body, ...)` → `(status, body)`.
    async fn telemetry_apply(&self, body: Value) -> (u16, Value);
    /// Whose identity this slot's telemetry would report (`KernelPlan::guest_identity`).
    fn guest_identity(&self) -> GuestIdentity;
}

fn health_has_native_telemetry_cap(h: &Value) -> bool {
    is_true(h, CAP_CRAG_NATIVE_TUI_TELEMETRY_V1)
        || is_true(h, CAP_CRAG_SHM_INMEM_TELEMETRY_V1)
        || h.get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|c| {
                    matches!(
                        c.as_str(),
                        Some(CAP_CRAG_NATIVE_TUI_TELEMETRY_V1 | CAP_CRAG_SHM_INMEM_TELEMETRY_V1)
                    )
                })
            })
}

/// Why a live apply must not turn telemetry on: the slot reports its guest's identity and the
/// running kernel is not known to read it. Turning telemetry off is never held back.
pub fn telemetry_held_off(slot: GuestIdentity, health: Option<&Value>) -> Option<&'static str> {
    if health.is_some_and(health_has_native_telemetry_cap) {
        return None;
    }
    match slot {
        GuestIdentity::NotUsed => None,
        GuestIdentity::PushedKernel => {
            Some("运行中的 CRAG 内核较旧，遥测未开启；重启虚拟机换上新内核后生效")
        }
        GuestIdentity::SharedStoreKernel => Some(
            "运行中的 CRAG 内核较旧，遥测未开启；重启不会换内核，需先更新节点共享仓里的 CRAG 内核",
        ),
    }
}

/// A guest-identity slot with a current kernel that is still off: a custom-erofs guest boots
/// off, and a kernel-only restart pushes the node the `kernel.json` already on disk.
const GUEST_KERNEL_BOOTED_OFF: &str =
    "虚拟机内核重启后遥测仍为关闭；解锁后点一次「写入配置」即可开启";

/// `scope` values of an apply answer (CRAG 6.0.44 answers `native_tui`; zero-PTY SHM answers
/// `shm_inmem`).
pub const APPLY_SCOPES: [&str; 6] = [
    "native_claude_launch",
    "headless_bridge",
    "native_tui",
    "native_cc",
    "companion_pty",
    "shm_inmem",
];

const UNCONFIRMED: &str = "未能核验 CRAG 启动策略";

fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 81
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

/// `isTelemetryEnabled(vm.seed_policy)`; `Err` = Node's TypeError on a `null` policy.
fn telemetry_enabled(vm: &Value) -> Result<bool, ()> {
    match vm.get("seed_policy") {
        None => Ok(false),
        Some(Value::Null) => Err(()),
        Some(p) => Ok(p.get("telemetry_disabled") == Some(&Value::Bool(false))),
    }
}

fn is_true(h: &Value, k: &str) -> bool {
    h.get(k) == Some(&Value::Bool(true))
}

fn supports_apply(h: &Value) -> bool {
    is_true(h, "ok") && is_true(h, "crag_telemetry_apply_v1") && named_kernel(Some(h)) == "crag-v2"
}

fn supports_upload(h: &Value) -> bool {
    supports_apply(h) && is_true(h, "crag_telemetry_upload_v1")
}

fn supports_log(h: &Value) -> bool {
    supports_apply(h) && is_true(h, "crag_telemetry_log_v1")
}

/// `cragStatus({...})`'s inputs (destructuring defaults: absent = `null` / `false`).
#[derive(Default)]
struct CragArgs {
    enabled: Value,
    opted_out: Value,
    error: Value,
    reason: Value,
    upstream_message: Value,
    upload_confirmed: Value,
    upload_supported: bool,
    last_upload_at: Value,
    last_attempt_at: Value,
    last_error: Value,
    audit_write_error: Value,
    pending_events: Value,
    sent_events_total: Value,
    failed_batches_total: Value,
    upload_interval_seconds: Value,
    has_runtime_status: bool,
}

fn truthy(v: &Value) -> bool {
    super::js::truthy(Some(v))
}

/// `x ?? d`.
fn nn(v: &Value, d: Value) -> Value {
    if v.is_null() { d } else { v.clone() }
}

fn crag_status(a: CragArgs) -> Value {
    let mut t = Obj::new();
    t.set("state", "launch_policy")
        .set("enabled", a.enabled.clone());
    if a.has_runtime_status {
        t.set("opted_out", a.opted_out == Value::Bool(true));
    }
    t.set("error", a.error.clone()).set(
        "upload_confirmed",
        a.enabled == Value::Bool(true)
            && a.opted_out != Value::Bool(true)
            && a.upload_confirmed == Value::Bool(true),
    );
    if a.upload_supported {
        t.set("upload_supported", true);
    }
    if a.upload_supported || truthy(&a.last_upload_at) {
        t.set("last_upload_at", a.last_upload_at.clone());
    }
    if a.has_runtime_status || truthy(&a.last_attempt_at) {
        t.set("last_attempt_at", a.last_attempt_at.clone());
    }
    if a.upload_supported || truthy(&a.last_error) {
        t.set("last_error", a.last_error.clone());
    }
    if a.has_runtime_status || truthy(&a.audit_write_error) {
        t.set("audit_write_error", a.audit_write_error.clone());
    }
    if a.has_runtime_status {
        t.set("pending_events", nn(&a.pending_events, json!(0)))
            .set("sent_events_total", nn(&a.sent_events_total, json!(0)))
            .set(
                "failed_batches_total",
                nn(&a.failed_batches_total, json!(0)),
            );
    }
    if !a.upload_interval_seconds.is_null() {
        t.set("upload_interval_seconds", a.upload_interval_seconds.clone());
    }
    if truthy(&a.reason) {
        t.set("reason", a.reason.clone());
    }
    if truthy(&a.upstream_message) {
        t.set("upstream_message", a.upstream_message.clone());
    }
    json!({ "telemetry": t.build(), "process_topology": null })
}

fn unconfirmed() -> Value {
    crag_status(CragArgs {
        error: json!(UNCONFIRMED),
        ..CragArgs::default()
    })
}

fn telemetry_iso(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::String(s)) if super::js::date_parse(s).is_some() => Some(json!(s)),
        _ => None,
    }
}

fn telemetry_error(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::String(s))
            if !s.is_empty()
                && s.len() <= 64
                && s.as_bytes()[0].is_ascii_lowercase()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
        {
            Some(json!(s))
        }
        _ => None,
    }
}

/// `cleanUpstreamTelemetryField(value, maxLen)`.
fn clean_field(v: Option<&Value>, max: usize) -> String {
    let Some(Value::String(s)) = v else {
        return String::new();
    };
    let collapsed: String = {
        let mut out = String::new();
        let mut ws = false;
        for ch in s.chars() {
            if vm2_store::jscompat_local::js_trim(&ch.to_string()).is_empty() {
                ws = true;
            } else {
                if ws {
                    out.push(' ');
                }
                ws = false;
                out.push(ch);
            }
        }
        if ws {
            out.push(' ');
        }
        out
    };
    let t = vm2_store::jscompat_local::js_trim(&collapsed);
    let units: Vec<u16> = t.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// `formatTelemetryErrorMessage(summary, reason, upstreamMessage)`.
fn format_error(summary: &str, reason: &str, upstream: &str) -> String {
    let detail = if !reason.is_empty() && !upstream.is_empty() {
        if upstream.contains(reason) {
            upstream.to_owned()
        } else {
            format!("{reason}: {upstream}")
        }
    } else if !reason.is_empty() {
        reason.to_owned()
    } else {
        upstream.to_owned()
    };
    if detail.is_empty() {
        summary.to_owned()
    } else {
        format!("{summary} ({detail})")
    }
}

fn crag_error_text(code: &str) -> Option<&'static str> {
    match code {
        "telemetry_policy_not_published" => Some("CRAG 未读到已发布的槽内设置"),
        "telemetry_native_settings_blocked" => Some("Claude Code 槽内设置或 OS 特征阻止开启遥测"),
        "telemetry_restart_required" => Some("槽内设置已发布；需排空并重启 CRAG 内核"),
        "telemetry_audit_unavailable" => Some("CRAG 无法清理遥测上传回执"),
        _ => None,
    }
}

/// `verifyCragTelemetryPolicy(exec, enabled, timeoutMs, auditRetentionDays)` over the apply answer,
/// shaped straight into `cragStatus({ ...verified, upload_supported })`.
fn verified_status(status: u16, body: &Value, enabled: bool, upload_supported: bool) -> Value {
    let scope_ok = body
        .get("scope")
        .and_then(Value::as_str)
        .is_some_and(|s| APPLY_SCOPES.contains(&s));
    if status == 200
        && is_true(body, "ok")
        && is_true(body, "applied")
        && body.get("enabled") == Some(&Value::Bool(enabled))
        && scope_ok
        && matches!(body.get("upload_confirmed"), Some(Value::Bool(_)))
    {
        let upload_confirmed = enabled && is_true(body, "upload_confirmed");
        let last_upload_at = telemetry_iso(body.get("last_upload_at"));
        let last_error = if enabled {
            telemetry_error(body.get("last_error"))
        } else {
            None
        };
        let audit_write_error = telemetry_error(body.get("audit_write_error"));
        return crag_status(CragArgs {
            enabled: json!(enabled),
            upload_confirmed: json!(upload_confirmed),
            upload_supported,
            last_upload_at: last_upload_at.unwrap_or(Value::Null),
            last_error: last_error.unwrap_or(Value::Null),
            audit_write_error: audit_write_error.unwrap_or(Value::Null),
            ..CragArgs::default()
        });
    }
    let err = body.get("error");
    let code = err
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reason = clean_field(err.and_then(|e| e.get("reason")), 120);
    let upstream = clean_field(err.and_then(|e| e.get("message")), 300);
    let text = if status == 409 && crag_error_text(code).is_some() {
        format_error(crag_error_text(code).unwrap_or(""), &reason, &upstream)
    } else if status == 409 && is_telemetry_code(code) {
        format_error("CRAG 拒绝应用遥测策略", &reason, &upstream)
    } else {
        format_error("CRAG 未确认原生遥测启动策略", &reason, &upstream)
    };
    crag_status(CragArgs {
        error: json!(text),
        reason: if reason.is_empty() {
            Value::Null
        } else {
            json!(reason)
        },
        upstream_message: if upstream.is_empty() {
            Value::Null
        } else {
            json!(upstream)
        },
        upload_supported,
        ..CragArgs::default()
    })
}

/// `/^telemetry_[a-z0-9_]{1,64}$/`.
fn is_telemetry_code(code: &str) -> bool {
    code.strip_prefix("telemetry_").is_some_and(|r| {
        !r.is_empty()
            && r.len() <= 64
            && r.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// `readSlotProcessStatus(...)`. `native` = `slotHost(vm).native` (a macOS native node slot).
pub async fn read_slot_process_status(
    vm: &Value,
    routing: &Value,
    native: bool,
    probe: &dyn ProcessProbe,
) -> Value {
    let unknown = json!({ "telemetry": null, "process_topology": null });
    let id = match vm.get("id") {
        Some(v) if truthy(v) => super::js::string(Some(v)),
        _ => String::new(),
    };
    if !valid_id(&id) {
        return unknown;
    }
    if native {
        return json!({
            "telemetry": { "enabled": false, "state": "unsupported", "pending_events": 0, "last_upload_at": null, "last_error": null },
            "process_topology": null,
        });
    }
    let jvm = vm2_slot::json_bridge::from_serde(vm);
    let jr = vm2_slot::json_bridge::from_serde(routing);
    let mut crag = vm2_slot::engine::resolve_kernel_dataplane(&jvm, &jr) == Some("crag");
    let Ok(observed) = probe.health().await else {
        return if crag { unconfirmed() } else { unknown };
    };
    let live_crag = named_kernel(Some(&observed)) == "crag-v2";
    crag = crag || live_crag;
    if !crag {
        return json!({
            "telemetry": to_public_kernel_health(Some(&observed)).get("telemetry").cloned().unwrap_or(Value::Null),
            "process_topology": null,
        });
    }
    if observed.get("ok") != Some(&Value::Bool(true)) {
        return unconfirmed();
    }
    if !live_crag {
        return crag_status(CragArgs {
            error: json!("运行中的内核不是 CRAG"),
            ..CragArgs::default()
        });
    }
    let runtime = crag_telemetry_status(observed.get("telemetry"));
    if !runtime.is_null() {
        let Ok(desired) = telemetry_enabled(vm) else {
            return unconfirmed();
        };
        let opted_out = runtime.get("opted_out") == Some(&Value::Bool(true));
        let enabled = runtime.get("enabled") == Some(&Value::Bool(true));
        let slot = if desired && !enabled {
            probe.guest_identity()
        } else {
            GuestIdentity::NotUsed
        };
        let mismatch = if let Some(reason) = telemetry_held_off(slot, Some(&observed)) {
            json!(reason)
        } else if desired && opted_out {
            json!("Claude Code 槽内设置或 OS 特征阻止开启遥测")
        } else if slot != GuestIdentity::NotUsed {
            json!(GUEST_KERNEL_BOOTED_OFF)
        } else if Some(&Value::Bool(desired)) != runtime.get("enabled") {
            json!("槽内设置与运行中的 CRAG 策略不一致；需排空并重启 CRAG 内核")
        } else {
            Value::Null
        };
        let g = |k: &str| runtime.get(k).cloned().unwrap_or(Value::Null);
        return crag_status(CragArgs {
            enabled: g("enabled"),
            opted_out: json!(opted_out),
            error: mismatch,
            upload_confirmed: json!(runtime.get("upload_confirmed") == Some(&Value::Bool(true))),
            upload_supported: supports_upload(&observed) || supports_log(&observed),
            last_upload_at: g("last_upload_at"),
            last_attempt_at: g("last_attempt_at"),
            last_error: if enabled {
                g("last_error")
            } else {
                Value::Null
            },
            audit_write_error: g("audit_write_error"),
            pending_events: g("pending_events"),
            sent_events_total: g("sent_events_total"),
            failed_batches_total: g("failed_batches_total"),
            upload_interval_seconds: super::js::num(crate::routing::telemetry_upload_interval(
                routing,
            )),
            has_runtime_status: true,
            ..CragArgs::default()
        });
    }
    if !supports_apply(&observed) {
        return crag_status(CragArgs {
            error: json!("运行中的 CRAG 不支持遥测核验"),
            ..CragArgs::default()
        });
    }
    let Ok(enabled) = telemetry_enabled(vm) else {
        return unconfirmed();
    };
    if enabled && let Some(reason) = telemetry_held_off(probe.guest_identity(), Some(&observed)) {
        return crag_status(CragArgs {
            enabled: json!(false),
            error: json!(reason),
            ..CragArgs::default()
        });
    }
    let mut body = Obj::new();
    body.set("enabled", enabled);
    let (status, answer) = probe.telemetry_apply(body.build()).await;
    verified_status(status, &answer, enabled, supports_upload(&observed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The 6.0.44 apply route: exactly `{enabled}`, anything else is a 400; scope `native_tui`.
    struct StrictKernel {
        health: Value,
        sent: Mutex<Vec<Value>>,
        slot: GuestIdentity,
    }

    #[async_trait::async_trait]
    impl ProcessProbe for StrictKernel {
        fn guest_identity(&self) -> GuestIdentity {
            self.slot
        }

        async fn health(&self) -> Result<Value, ()> {
            Ok(self.health.clone())
        }

        async fn telemetry_apply(&self, body: Value) -> (u16, Value) {
            self.sent.lock().unwrap().push(body.clone());
            match body.as_object().filter(|o| o.len() == 1) {
                Some(o) if o.get("enabled").is_some_and(Value::is_boolean) => (
                    200,
                    json!({
                        "ok": true,
                        "applied": true,
                        "enabled": o["enabled"],
                        "scope": "native_tui",
                        "upload_confirmed": o["enabled"],
                    }),
                ),
                _ => (400, json!({ "error": { "type": "invalid_request_error" } })),
            }
        }
    }

    #[tokio::test]
    async fn status_page_confirms_the_policy_a_running_crag_kernel_accepted() {
        let probe = StrictKernel {
            health: json!({
                "ok": true,
                "runtime_variant": "crag-v2",
                "crag_telemetry_apply_v1": true,
                "crag_telemetry_upload_v1": true,
                "crag_telemetry_audit_v1": true,
            }),
            sent: Mutex::new(Vec::new()),
            slot: GuestIdentity::NotUsed,
        };
        let vm = json!({
            "id": "vm-strict-1",
            "kernel_dataplane": "crag",
            "seed_policy": { "telemetry_disabled": false },
        });
        let out = read_slot_process_status(&vm, &json!({}), false, &probe).await;
        assert_eq!(out["telemetry"]["error"], Value::Null, "{out}");
        assert_eq!(out["telemetry"]["enabled"], true);
        assert_eq!(out["telemetry"]["upload_confirmed"], true);
        assert_eq!(
            *probe.sent.lock().unwrap(),
            vec![json!({ "enabled": true })]
        );
    }

    async fn guest_identity_status(
        slot: GuestIdentity,
        current: bool,
        runtime: bool,
        desired: bool,
    ) -> (Value, Vec<Value>) {
        let mut health = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "crag_telemetry_apply_v1": true,
        });
        if current {
            health["crag_native_tui_telemetry_v1"] = json!(true);
        }
        if runtime {
            health["telemetry"] = json!({ "enabled": false, "upload_confirmed": false });
        }
        let probe = StrictKernel {
            health,
            sent: Mutex::new(Vec::new()),
            slot,
        };
        let vm = json!({
            "id": "vm-guest-1",
            "kernel_dataplane": "crag",
            "seed_policy": { "telemetry_disabled": !desired },
        });
        let out = read_slot_process_status(&vm, &json!({}), false, &probe).await;
        let sent = probe.sent.lock().unwrap().clone();
        (out, sent)
    }

    #[tokio::test]
    async fn status_page_never_turns_an_old_guest_kernel_on() {
        for (slot, advice) in [
            (GuestIdentity::PushedKernel, "重启虚拟机换上新内核后生效"),
            (GuestIdentity::SharedStoreKernel, "节点共享仓里的 CRAG 内核"),
        ] {
            for runtime in [false, true] {
                let (out, sent) = guest_identity_status(slot, false, runtime, true).await;
                assert_eq!(out["telemetry"]["enabled"], false, "{out}");
                let error = out["telemetry"]["error"].as_str().unwrap_or_default();
                assert!(error.contains(advice), "{out}");
                assert!(sent.is_empty(), "{sent:?}");

                // Off is still confirmed, or applied when health carries no status.
                let (out, sent) = guest_identity_status(slot, false, runtime, false).await;
                assert_eq!(out["telemetry"]["error"], Value::Null, "{out}");
                assert_eq!(sent.is_empty(), runtime, "{sent:?}");
            }
        }
    }

    #[tokio::test]
    async fn status_page_advises_a_current_guest_kernel_that_booted_off() {
        for slot in [
            GuestIdentity::PushedKernel,
            GuestIdentity::SharedStoreKernel,
        ] {
            let (out, sent) = guest_identity_status(slot, true, true, true).await;
            assert_eq!(out["telemetry"]["error"], GUEST_KERNEL_BOOTED_OFF, "{out}");
            assert!(sent.is_empty(), "{sent:?}");

            // Without a runtime status the page applies on to a current kernel.
            let (out, sent) = guest_identity_status(slot, true, false, true).await;
            assert_eq!(out["telemetry"]["error"], Value::Null, "{out}");
            assert_eq!(sent, vec![json!({ "enabled": true })]);
        }
    }

    struct ShmInmemKernel {
        health: Value,
        sent: Mutex<Vec<Value>>,
        slot: GuestIdentity,
    }

    #[async_trait::async_trait]
    impl ProcessProbe for ShmInmemKernel {
        fn guest_identity(&self) -> GuestIdentity {
            self.slot
        }

        async fn health(&self) -> Result<Value, ()> {
            Ok(self.health.clone())
        }

        async fn telemetry_apply(&self, body: Value) -> (u16, Value) {
            self.sent.lock().unwrap().push(body.clone());
            let enabled = body
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (
                200,
                json!({
                    "ok": true,
                    "applied": true,
                    "enabled": enabled,
                    "scope": "shm_inmem",
                    "backend": "shm_inmem",
                    "companion_pid": Value::Null,
                    "upload_confirmed": enabled,
                }),
            )
        }
    }

    #[tokio::test]
    async fn status_page_accepts_shm_inmem_capability_scope_and_null_companion_pid() {
        let vm = json!({
            "id": "vm-shm-inmem-1",
            "kernel_dataplane": "crag",
            "seed_policy": { "telemetry_disabled": false },
        });

        // 1. Live apply path: `crag_shm_inmem_telemetry_v1` (bool or capabilities array) unlocks
        //    guest-identity slots and accepts `scope: "shm_inmem"` with `companion_pid: null`.
        for health in [
            json!({
                "ok": true,
                "runtime_variant": "crag-v2",
                "crag_telemetry_apply_v1": true,
                "crag_telemetry_upload_v1": true,
                "crag_shm_inmem_telemetry_v1": true,
                "companion_pid": Value::Null,
            }),
            json!({
                "ok": true,
                "runtime_variant": "crag-v2",
                "crag_telemetry_apply_v1": true,
                "crag_telemetry_upload_v1": true,
                "capabilities": [CAP_CRAG_SHM_INMEM_TELEMETRY_V1],
            }),
        ] {
            for slot in [
                GuestIdentity::NotUsed,
                GuestIdentity::PushedKernel,
                GuestIdentity::SharedStoreKernel,
            ] {
                assert_eq!(telemetry_held_off(slot, Some(&health)), None);
                let probe = ShmInmemKernel {
                    health: health.clone(),
                    sent: Mutex::new(Vec::new()),
                    slot,
                };
                let out = read_slot_process_status(&vm, &json!({}), false, &probe).await;
                assert_eq!(out["telemetry"]["error"], Value::Null, "{out}");
                assert_eq!(out["telemetry"]["enabled"], true, "{out}");
                assert_eq!(out["telemetry"]["upload_confirmed"], true, "{out}");
                assert_eq!(
                    *probe.sent.lock().unwrap(),
                    vec![json!({ "enabled": true })]
                );
            }
        }

        // 2. Inline runtime telemetry status with `backend: "shm_inmem"` and `companion_pid: null`.
        let inline_health = json!({
            "ok": true,
            "runtime_variant": "crag-v2",
            "crag_telemetry_apply_v1": true,
            "crag_telemetry_log_v1": true,
            "crag_shm_inmem_telemetry_v1": true,
            "telemetry": {
                "enabled": true,
                "opted_out": false,
                "upload_confirmed": true,
                "backend": "shm_inmem",
                "scope": "shm_inmem",
                "companion_pid": Value::Null,
                "pending_events": 0,
                "sent_events_total": 14,
                "failed_batches_total": 0,
                "last_upload_at": "2026-12-26T09:00:00Z",
                "last_attempt_at": "2026-12-26T09:00:00Z",
                "last_error": Value::Null,
                "audit_write_error": Value::Null,
            }
        });
        let probe = ShmInmemKernel {
            health: inline_health,
            sent: Mutex::new(Vec::new()),
            slot: GuestIdentity::PushedKernel,
        };
        let out = read_slot_process_status(&vm, &json!({}), false, &probe).await;
        assert_eq!(out["telemetry"]["error"], Value::Null, "{out}");
        assert_eq!(out["telemetry"]["enabled"], true, "{out}");
        assert_eq!(out["telemetry"]["upload_confirmed"], true, "{out}");
        assert_eq!(out["telemetry"]["sent_events_total"], 14, "{out}");
        assert!(probe.sent.lock().unwrap().is_empty());
    }
}
