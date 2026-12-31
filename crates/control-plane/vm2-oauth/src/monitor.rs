use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::js::{self, or, truthy};
use crate::leader::Leadership;
use crate::lifecycle::{CredentialEnded, LifecycleSink, TrackerCall};
use crate::refresh::{EnsureOptions, RefreshCoordinator, SlotRecordWriter, SlotRef};
use crate::revocation::{self, DeadSlotReapConfig, PROACTIVE_REFRESH_SKEW_MS, as_bool};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRefreshConfig {
    pub enabled: bool,
    pub interval_sec: u64,
    pub run_on_start: bool,
    pub concurrency: usize,
    pub timeout_ms: u64,
}

impl Default for CredentialRefreshConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_sec: 300,
            run_on_start: true,
            concurrency: 3,
            timeout_ms: 60_000,
        }
    }
}

fn clamp_int(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = js::to_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    js::round(n).max(min).min(max)
}

pub fn normalize_credential_refresh_config(raw: Option<&Value>) -> CredentialRefreshConfig {
    let src = raw.filter(|v| v.is_object() || v.is_array());
    let d = CredentialRefreshConfig::default();
    CredentialRefreshConfig {
        enabled: as_bool(js::get(src, "enabled"), d.enabled),
        interval_sec: clamp_int(js::get(src, "interval_sec"), 60.0, 3600.0, 300.0) as u64,
        run_on_start: as_bool(js::get(src, "run_on_start"), d.run_on_start),
        concurrency: clamp_int(js::get(src, "concurrency"), 1.0, 32.0, 3.0) as usize,
        timeout_ms: clamp_int(js::get(src, "timeout_ms"), 10_000.0, 180_000.0, 60_000.0) as u64,
    }
}

const HARD_DOWN: [&str; 4] = ["stopped", "dead", "error", "disabled"];

pub fn is_local_egress_proxy(proxy: Option<&Value>) -> bool {
    let Some(p @ Value::Object(_)) = proxy else {
        return false;
    };
    let id = js::str_or_empty(p.get("id")).trim().to_string();
    if id == "px-local" || id.starts_with("px-local-") {
        return true;
    }
    let scheme = js::str_or_empty(or(&[p.get("scheme"), p.get("kind")]))
        .trim()
        .to_lowercase();
    let host = js::str_or_empty(p.get("host")).trim().to_lowercase();
    scheme == "local" || host == "local"
}

pub fn socks_proxy_family(proxy: Option<&Value>) -> u8 {
    let mut host = js::get(proxy, "host")
        .map(|h| js::str_or_empty(Some(h)))
        .unwrap_or_default();
    if truthy(js::get(proxy, "url")) {
        match url::Url::parse(&js::str_or_empty(js::get(proxy, "url"))) {
            Ok(u) => host = u.host_str().unwrap_or("").to_string(),
            Err(_) => return 0,
        }
    }
    let mut h = host.trim().to_string();
    if h.starts_with('[') && h.ends_with(']') && h[1..h.len() - 1].parse::<Ipv6Addr>().is_ok() {
        h = h[1..h.len() - 1].to_string();
    }
    if h.parse::<Ipv6Addr>().is_ok() {
        return 6;
    }
    if h.parse::<Ipv4Addr>().is_ok() {
        return 4;
    }
    0
}

pub fn proxy_blocked_reason(proxy: Option<&Value>, ipv6_enabled: bool) -> Option<&'static str> {
    (socks_proxy_family(proxy) == 6 && !ipv6_enabled).then_some("ipv6_disabled")
}

pub fn vm_has_proxy_path(vm: &Value, ipv6_enabled: bool) -> bool {
    let proxy = vm.get("proxy");
    if proxy_blocked_reason(proxy, ipv6_enabled).is_some() {
        return false;
    }
    if is_local_egress_proxy(proxy) {
        return true;
    }
    if truthy(vm.get("proxy_cli_enabled"))
        && truthy(or(&[
            js::get(proxy, "url"),
            js::get(proxy, "host"),
            vm.get("proxy_id"),
        ]))
    {
        return true;
    }
    truthy(js::get(proxy, "url"))
        || (truthy(js::get(proxy, "host")) && truthy(js::get(proxy, "port")))
}

pub(crate) fn has_refresh_presence(claude: Option<&Value>) -> bool {
    truthy(or(&[
        js::get(claude, "has_refresh"),
        js::get(claude, "refresh_token"),
        js::get(claude, "refreshToken"),
    ]))
}

fn has_access_presence(claude: Option<&Value>) -> bool {
    truthy(or(&[
        js::get(claude, "has_access"),
        js::get(claude, "has_api_key"),
        js::get(claude, "access_token"),
        js::get(claude, "accessToken"),
        js::get(claude, "api_key"),
        js::get(claude, "apiKey"),
    ]))
}

pub fn has_credential_presence(claude: Option<&Value>) -> bool {
    has_access_presence(claude) || has_refresh_presence(claude)
}

pub fn is_credential_refresh_target(vm: &Value, ipv6_enabled: bool) -> bool {
    if !truthy(vm.get("id")) {
        return false;
    }
    if !has_refresh_presence(vm.get("claude")) && !truthy(vm.get("has_refresh")) {
        return false;
    }
    if HARD_DOWN.contains(&js::str_or_empty(vm.get("status")).to_lowercase().as_str()) {
        return false;
    }
    vm_has_proxy_path(vm, ipv6_enabled)
}

fn needs_grant_verification(vm: &Value) -> bool {
    let park = vm.get("unschedulable");
    or(&[js::get(park, "reason"), vm.get("schedule_disabled_reason")])
        == Some(&json!("oauth_revoked"))
        && !truthy(js::get(js::get(park, "detail"), "grant_rejected"))
}

/// Due 15 minutes ahead so the host beats the in-slot CLI's 5-minute refresh.
pub fn needs_scheduled_refresh(vm: &Value, now_ms: f64, skew_ms: f64) -> bool {
    let errors = [
        vm.get("refresh_error"),
        js::get(vm.get("claude"), "refresh_error"),
    ];
    let legacy_park = needs_grant_verification(vm);
    for code in errors.into_iter().flatten().filter(|c| truthy(Some(c))) {
        if legacy_park && code == "oauth_revoked" {
            continue;
        }
        if revocation::classify_credential_refresh(&json!({ "error": { "code": code } }))
            != "retryable"
        {
            return false;
        }
    }
    legacy_park
        || revocation::needs_refresh(
            or(&[
                vm.get("expires_at"),
                js::get(vm.get("claude"), "expires_at"),
            ]),
            now_ms,
            skew_ms,
        )
}

pub fn is_upgrade_parked(vm: &Value) -> bool {
    js::get(vm.get("claude"), "refresh_error") == Some(&json!("worker_upgrade_required"))
}

pub fn is_local_credential_link_target(vm: &Value) -> bool {
    if !truthy(vm.get("id")) || truthy(vm.get("node_id")) {
        return false;
    }
    if HARD_DOWN.contains(&js::str_or_empty(vm.get("status")).to_lowercase().as_str()) {
        return false;
    }
    has_credential_presence(vm.get("claude")) || has_credential_presence(Some(vm))
}

#[async_trait::async_trait]
pub trait MonitorHost: Send + Sync {
    fn list_targets(&self) -> Vec<Value>;
    fn slot_ref(&self, vm: &Value) -> Option<SlotRef>;
    fn ipv6_enabled(&self) -> bool;
    fn dead_slot_reap(&self) -> DeadSlotReapConfig;
    async fn ensure_remote_link(&self, _vm: &Value) -> Result<bool, String> {
        Ok(true)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MonitorRun {
    pub skipped_not_leader: bool,
    pub due: usize,
    pub items: Vec<Value>,
    pub revived: Vec<String>,
    pub suspended: Vec<String>,
    pub link_failures: Vec<Value>,
    pub self_check_flagged: Vec<String>,
}

pub struct RefreshMonitor {
    pub config: CredentialRefreshConfig,
    coordinator: Arc<RefreshCoordinator>,
    leader: Arc<dyn Leadership>,
    host: Arc<dyn MonitorHost>,
    records: Arc<dyn SlotRecordWriter>,
    lifecycle: Arc<dyn LifecycleSink>,
    running: tokio::sync::Mutex<()>,
    self_checked: std::sync::atomic::AtomicBool,
}

impl RefreshMonitor {
    pub fn new(
        config: CredentialRefreshConfig,
        coordinator: Arc<RefreshCoordinator>,
        leader: Arc<dyn Leadership>,
        host: Arc<dyn MonitorHost>,
        records: Arc<dyn SlotRecordWriter>,
        lifecycle: Arc<dyn LifecycleSink>,
    ) -> Self {
        Self {
            config,
            coordinator,
            leader,
            host,
            records,
            lifecycle,
            running: tokio::sync::Mutex::new(()),
            self_checked: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub async fn run_once(&self) -> MonitorRun {
        let _single = self.running.lock().await;
        if !self.leader.is_leader() {
            return MonitorRun {
                skipped_not_leader: true,
                ..Default::default()
            };
        }
        let started = js::now_ms() as f64;
        let vms = self.host.list_targets();
        let ipv6 = self.host.ipv6_enabled();
        let mut self_check_flagged = Vec::new();
        if !self
            .self_checked
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let slots: Vec<SlotRef> = vms
                .iter()
                .filter(|vm| !truthy(vm.get("node_id")))
                .filter_map(|vm| self.host.slot_ref(vm))
                .collect();
            self_check_flagged = self
                .coordinator
                .startup_self_check(&slots)
                .await
                .into_iter()
                .map(|(id, _)| id)
                .collect();
        }
        let due: Vec<Value> = vms
            .iter()
            .filter(|vm| {
                is_credential_refresh_target(vm, ipv6)
                    && (needs_scheduled_refresh(vm, started, PROACTIVE_REFRESH_SKEW_MS)
                        || self
                            .host
                            .slot_ref(vm)
                            .is_some_and(|s| self.coordinator.has_pending_publish(&s)))
            })
            .cloned()
            .collect();
        let sem = Arc::new(Semaphore::new(self.config.concurrency.max(1)));
        let mut run = MonitorRun {
            due: due.len(),
            self_check_flagged,
            ..Default::default()
        };
        let mut tasks = Vec::new();
        for vm in due {
            let Some(slot) = self.host.slot_ref(&vm) else {
                continue;
            };
            if self.coordinator.is_suspended(&slot) {
                run.suspended.push(slot.vm_id.clone());
                continue;
            }
            let permit_src = Arc::clone(&sem);
            let coordinator = Arc::clone(&self.coordinator);
            let records = Arc::clone(&self.records);
            let lifecycle = Arc::clone(&self.lifecycle);
            let reap = self.host.dead_slot_reap();
            tasks.push(tokio::spawn(async move {
                let _permit = permit_src.acquire_owned().await;
                let opts = EnsureOptions { force: needs_grant_verification(&vm), skew_ms: PROACTIVE_REFRESH_SKEW_MS, ..Default::default() };
                let schedulable = vm.get("schedulable") != Some(&json!(false));
                // Only bounds the wait: the refresh itself runs detached and always finishes (see ensure()).
                let result = tokio::time::timeout(
                    Duration::from_secs(180),
                    coordinator.refresh_for_vm(&slot, &opts, records.as_ref(), lifecycle.as_ref(), reap),
                )
                .await;
                let (ok, class, error_code) = match &result {
                    Ok(r) => (
                        truthy(r.get("ok")),
                        js::str_or_empty(r.get("refresh_class")),
                        js::str_or_empty(js::get(r.get("error"), "code")),
                    ),
                    Err(_) => (false, "retryable".to_string(), "refresh_timeout".to_string()),
                };
                let class = if class.is_empty() { if ok { "already_fresh".into() } else { "failed".into() } } else { class };
                if class == "refreshed" {
                    lifecycle.call(TrackerCall::CredentialRefresh { slot_id: slot.vm_id.clone(), provider: "anthropic".into(), ok: true });
                } else if !ok {
                    lifecycle.call(TrackerCall::CredentialRefresh { slot_id: slot.vm_id.clone(), provider: "anthropic".into(), ok: false });
                    if class == "fatal" {
                        lifecycle.call(TrackerCall::CredentialEnded(CredentialEnded {
                            slot_id: slot.vm_id.clone(),
                            provider: "anthropic".into(),
                            status: "revoked".into(),
                            reason: if error_code.is_empty() { "oauth_revoked".into() } else { error_code },
                            end_detail: None,
                            actor: String::new(),
                        }));
                    }
                }
                json!({ "vm_id": slot.vm_id, "schedulable": schedulable, "ok": ok, "refresh_class": class })
            }));
        }
        for t in tasks {
            if let Ok(item) = t.await {
                run.items.push(item);
            }
        }
        // Recheck the marker under the slot writer in case a different refresh error arrived since list_targets().
        for vm in vms
            .iter()
            .filter(|vm| is_credential_refresh_target(vm, ipv6) && is_upgrade_parked(vm))
        {
            let id = js::str_or_empty(vm.get("id"));
            let cleared = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&cleared);
            let _ = self
                .records
                .update_vm(
                    &id,
                    Box::new(move |doc| {
                        if revocation::clear_upgrade_required(doc, js::now_ms()) {
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }),
                )
                .await;
            if cleared.load(std::sync::atomic::Ordering::SeqCst) {
                run.revived.push(id);
            }
        }
        // Idle local slots too: the in-slot CLI's write-then-rename turns the alias back into a file.
        for vm in vms.iter().filter(|vm| is_local_credential_link_target(vm)) {
            let Some(slot) = self.host.slot_ref(vm) else {
                continue;
            };
            if !self.coordinator.repair_local_link(&slot).await.linked {
                run.link_failures
                    .push(json!({ "vm_id": slot.vm_id, "reason": "local_credential_link_failed" }));
            }
        }
        for vm in vms.iter().filter(|vm| {
            truthy(vm.get("node_id"))
                && vm.get("status") == Some(&json!("running"))
                && (has_credential_presence(vm.get("claude")) || has_credential_presence(Some(vm)))
        }) {
            if !matches!(self.host.ensure_remote_link(vm).await, Ok(true)) {
                run.link_failures
                    .push(json!({ "vm_id": vm.get("id"), "reason": "credential_link_failed" }));
            }
        }
        run
    }
}
