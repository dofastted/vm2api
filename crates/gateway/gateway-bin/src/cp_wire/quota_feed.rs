use crate::cp_wire::p6r::P6Runtime;
use compact_str::CompactString;
use parking_lot::Mutex;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeTelemetryUpdate, TelemetryBatchRequest, TelemetrySource};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const QUOTA_FEED_INTERVAL: Duration = Duration::from_secs(1);
const QUOTA_FEED_SIGNATURES: usize = 10_000;

fn now_ms() -> f64 {
    vm2_jscompat::time::now_millis()
}

pub fn quota_delta(quota: &Value) -> Value {
    let mut row = Map::new();
    for key in ["5h", "7d", "7d_oi"] {
        for field in ["utilization", "reset"] {
            let name = format!("{field}_{key}");
            let v = quota.get(&name).cloned().unwrap_or(Value::Null);
            row.insert(name, v);
        }
    }
    Value::Object(row)
}

pub trait QuotaFeedSource: Send + Sync {
    fn quota_for(&self, vm_id: &str, account_id: &str) -> Option<Value>;
}

pub trait QuotaFeedSink: Send + Sync {
    fn publish(&self, changes: &Map<String, Value>);
}

#[derive(Default)]
struct FeedState {
    pending: HashMap<String, String>,
    last: HashMap<String, String>,
    armed: bool,
}

pub struct QuotaFeed {
    source: Arc<dyn QuotaFeedSource>,
    sink: OnceLock<Arc<dyn QuotaFeedSink>>,
    state: Mutex<FeedState>,
    interval: Duration,
}

impl QuotaFeed {
    pub fn new(source: Arc<dyn QuotaFeedSource>) -> Arc<Self> {
        Self::with_interval(source, QUOTA_FEED_INTERVAL)
    }

    pub fn with_interval(source: Arc<dyn QuotaFeedSource>, interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            source,
            sink: OnceLock::new(),
            state: Mutex::default(),
            interval,
        })
    }

    pub fn attach(&self, sink: Arc<dyn QuotaFeedSink>) {
        let _ = self.sink.set(sink);
    }

    pub fn update(self: &Arc<Self>, vm_id: &str, account_id: &str) {
        if vm_id.is_empty() || self.sink.get().is_none() {
            return;
        }
        let arm = {
            let mut st = self.state.lock();
            st.pending.insert(vm_id.to_owned(), account_id.to_owned());
            !std::mem::replace(&mut st.armed, true)
        };
        if !arm {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.state.lock().armed = false;
            return;
        };
        let me = Arc::clone(self);
        handle.spawn(async move {
            tokio::time::sleep(me.interval).await;
            me.flush();
        });
    }

    pub fn flush(&self) -> Map<String, Value> {
        let pending = {
            let mut st = self.state.lock();
            st.armed = false;
            std::mem::take(&mut st.pending)
        };
        let mut changed = Map::new();
        for (vm_id, account_id) in pending {
            let Some(quota) = self.source.quota_for(&vm_id, &account_id) else {
                continue;
            };
            let row = quota_delta(&quota);
            let signature = row.to_string();
            let mut st = self.state.lock();
            if st.last.get(&vm_id) == Some(&signature) {
                continue;
            }
            if !st.last.contains_key(&vm_id) && st.last.len() >= QUOTA_FEED_SIGNATURES {
                if let Some(k) = st.last.keys().next().cloned() {
                    st.last.remove(&k);
                }
            }
            st.last.insert(vm_id.clone(), signature);
            changed.insert(vm_id, row);
        }
        if !changed.is_empty() {
            if let Some(sink) = self.sink.get() {
                sink.publish(&changed);
            }
        }
        changed
    }
}

pub struct RuntimeQuotaSource {
    pub rt: Arc<P6Runtime>,
}

impl QuotaFeedSource for RuntimeQuotaSource {
    fn quota_for(&self, vm_id: &str, account_id: &str) -> Option<Value> {
        let vm = self.rt.slots.vm_store.read(vm_id).ok().flatten().map(|o| {
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o))
        })?;
        if vm2_schedcfg::codex::is_codex_vm(&vm) {
            return None;
        }
        if vm2_schedcfg::claude::resolve_account_session_key(&vm) != account_id {
            return None;
        }
        let acc = Value::Object(self.rt.accounts.get(account_id)?);
        let routing = (self.rt.host.routing)();
        Some(vm2_panel::handlers::slots::quota::quota_from_account(
            Some(&acc),
            routing.get("quota"),
            now_ms(),
        ))
    }
}

pub struct PanelQuotaSink {
    pub panel: vm2_panel::PanelState,
}

impl QuotaFeedSink for PanelQuotaSink {
    fn publish(&self, changes: &Map<String, Value>) {
        if let Some(slots) = &self.panel.0.slots {
            slots.list_cache.mark_stale();
        }
        self.panel.0.pool_stream.push_quota(changes);
    }
}

pub fn ingest_passive(
    rt: &P6Runtime,
    ev: &gateway_upstream::AnthropicQuotaPersistEvent,
) -> Option<Map<String, Value>> {
    let book = &rt.accounts.quota;
    if book.account(&ev.account_id).is_none() {
        let row = rt.accounts.ensure(&ev.account_id, Some(&ev.vm_id), None);
        book.load(row);
    }
    let saved = book.ingest_passive_headers(ev, now_ms())?;
    rt.notify_quota_window(&ev.vm_id, &ev.account_id);
    Some(saved)
}

/// Must match `NO_RESET_REJECT_HOLD_MS` in `vm2-sched-helpers::panel::slots::quota`.
const SEED_NO_RESET_REJECT_HOLD_MS: f64 = 30.0 * 60_000.0;

fn parse_persisted_ts_ms(v: Option<&Value>) -> Option<f64> {
    vm2_sched_helpers::dataplane::window::parse_timestamp_ms(v)
}

fn persisted_no_reset_hold_until_ms(unified: Option<&Value>, key: &str) -> Option<f64> {
    if key != "7d_oi"
        && let Some(until) =
            vm2_sched_helpers::panel::slots::quota::no_reset_reject_until_ms(unified, key)
    {
        return Some(until);
    }
    let u = unified?;
    let headers = u.get("headers");
    let win = headers.and_then(|h| h.get(key)).or_else(|| u.get(key));
    let candidates = [
        win.and_then(|w| w.get("sampled_at")),
        if key == "7d_oi" {
            u.get("7d_oi").and_then(|w| w.get("sampled_at"))
        } else {
            None
        },
        headers.and_then(|h| h.get("exhausted_at")),
        headers.and_then(|h| h.get("sampled_at")),
        u.get("updated_at"),
    ];
    let recorded_ms = candidates.into_iter().find_map(parse_persisted_ts_ms)?;
    Some(recorded_ms + SEED_NO_RESET_REJECT_HOLD_MS)
}

fn resolve_seeded_window_bounds(
    unified: Option<&Value>,
    key: &str,
    util_pct: f64,
    real_reset_ms: Option<u64>,
    now: f64,
) -> (f32, Option<u64>) {
    if real_reset_ms.is_some() || util_pct < 100.0 {
        return (util_pct as f32, None);
    }
    match persisted_no_reset_hold_until_ms(unified, key) {
        Some(until) if until.is_finite() && until > now => (util_pct as f32, Some(until as u64)),
        _ => (0.0, None),
    }
}

/// Re-seed persisted Claude windows on restart; mark `quota_official_probe` so
/// `merge_passive_windows` does not stamp them with boot time and outrank newer headers.
pub fn seed_scheduler_from_accounts(
    engine: &SchedulerEngine,
    accounts: impl IntoIterator<Item = Map<String, Value>>,
    now: f64,
) -> usize {
    let snapshot = engine.config_snapshot();
    let accounts: Vec<_> = accounts.into_iter().map(Value::Object).collect();
    let ids: HashSet<_> = accounts
        .iter()
        .filter_map(|row| row.get("account_id")?.as_str())
        .collect();
    let mut seen = HashSet::new();
    let mut nodes = Vec::new();
    for acc_v in &accounts {
        let Some(acc) = acc_v.as_object() else {
            continue;
        };
        let Some(vm_id) = acc
            .get("vm_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let node_key = CompactString::from(format!("claude_vm:{vm_id}"));
        let Some(node) = snapshot.get_node(&node_key) else {
            continue;
        };
        let account = acc.get("account_id").and_then(Value::as_str).unwrap_or("");
        if let Some(key) = node.account_session_key.as_deref()
            && key != account
        {
            let Some((uuid, org)) = vm2_sched_helpers::claude::scoped_identity(key) else {
                continue;
            };
            if uuid != account
                || ids.contains(key)
                || !vm2_sched_helpers::claude::legacy_matches(acc, org, vm_id)
            {
                continue;
            }
        }
        if !seen.insert(node_key.clone()) {
            continue;
        }
        let unified = acc_v.get("unified").filter(|v| v.is_object());
        let q = vm2_schedcfg::gate::quota_details(&json!({}), Some(acc_v), now);
        let reset = |ms: Option<f64>| ms.filter(|m| m.is_finite() && *m > now).map(|m| m as u64);
        let reset_5h = reset(q.reset_5h_ms);
        let reset_7d = reset(q.reset_7d_ms);
        let reset_fable_7d = {
            let r = vm2_sched_helpers::panel::slots::quota::parse_reset_ms(
                unified
                    .and_then(|u| u.get("headers"))
                    .and_then(|h| h.get("7d_oi"))
                    .and_then(|w| w.get("reset"))
                    .filter(|v| !v.is_null())
                    .or_else(|| {
                        unified
                            .and_then(|u| u.get("7d_oi"))
                            .and_then(|w| w.get("reset"))
                    })
                    .or_else(|| unified.and_then(|u| u.get("reset_7d_oi"))),
            );
            (r.is_finite() && r > now).then(|| r.floor() as u64)
        };
        let (u5, fallback_5h) = resolve_seeded_window_bounds(unified, "5h", q.u5, reset_5h, now);
        let (u7, fallback_7d) = resolve_seeded_window_bounds(unified, "7d", q.u7, reset_7d, now);
        let (u_fable_7d, fallback_fable_7d) =
            resolve_seeded_window_bounds(unified, "7d_oi", q.u_fable_7d, reset_fable_7d, now);
        nodes.push(NodeTelemetryUpdate {
            node_key,
            quota_util_5h_pct: Some(u5),
            quota_util_7d_pct: Some(u7),
            quota_fable_util_7d_pct: Some(u_fable_7d),
            quota_reset_5h_at_ms: Some(reset_5h),
            quota_reset_7d_at_ms: Some(reset_7d),
            quota_reset_fable_7d_at_ms: Some(reset_fable_7d),
            quota_5h_fallback_expires_at_ms: fallback_5h,
            quota_7d_fallback_expires_at_ms: fallback_7d,
            quota_fable_7d_fallback_expires_at_ms: fallback_fable_7d,
            quota_official_probe: Some(true),
            ..Default::default()
        });
    }
    let n = nodes.len();
    if n > 0 {
        let source = TelemetrySource::DataPlane;
        let _ = engine.update_telemetry_from(source, TelemetryBatchRequest { source, nodes });
    }
    n
}
