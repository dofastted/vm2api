//! Account warm-up: the state machine of pool/account-warmup.mjs and the periodic engine of
//! pool/warmup-monitor.mjs (`createWarmupMonitor`), behind [`WarmupWorld`].
//!
//! Each tick (Node `tick()`): the warming slots (`policy.warmup.started_at` truthy), one
//! `scheduler_pools` read (+ members), then per slot the fatal / success counts from `usage_logs`,
//! the decision, and the action under the slot lock (load → mutate → save → inherit RPM on
//! graduation), the scheduler sync after a graduation and Node's log lines. The monitor only
//! manages state it created: an operator clearing or retuning the pin wins. `warmup.enabled` gates
//! new onboarding only (panel route); the monitor runs every warming slot regardless.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use vm2_slotjobs::world::BoxFut;

use crate::js::{
    as_bool, at, clamp_num, clamp_num_f, iso_ms, math_round, num, number, number_or0, path, string,
    trim, truthy,
};

/// `DEFAULT_WARMUP` (account-warmup.mjs:20).
pub const DEFAULT_TARGET_RPM: f64 = 30.0;

/// `normalizeWarmupConfig(raw)` (account-warmup.mjs:45).
#[derive(Clone, Debug, PartialEq)]
pub struct WarmupConfig {
    pub enabled: bool,
    pub target_rpm: f64,
    pub min_hours: f64,
    pub min_requests: f64,
    pub fatal_window_hours: f64,
    pub interval_sec: f64,
    pub max_events: f64,
}

impl Default for WarmupConfig {
    fn default() -> Self {
        normalize_warmup_config(None)
    }
}

pub fn normalize_warmup_config(raw: Option<&Value>) -> WarmupConfig {
    let src = raw.filter(|v| matches!(v, Value::Object(_) | Value::Array(_)));
    let g = |k: &str| at(src, k);
    WarmupConfig {
        enabled: as_bool(g("enabled"), false),
        target_rpm: clamp_num(g("target_rpm"), 1.0, 200.0, DEFAULT_TARGET_RPM),
        min_hours: clamp_num(g("min_hours"), 1.0, 720.0, 24.0),
        min_requests: clamp_num(g("min_requests"), 1.0, 1_000_000.0, 100.0),
        fatal_window_hours: clamp_num(g("fatal_window_hours"), 1.0, 168.0, 6.0),
        interval_sec: clamp_num(g("interval_sec"), 60.0, 3600.0, 600.0),
        max_events: clamp_num(g("max_events"), 1.0, 200.0, 20.0),
    }
}

impl WarmupConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "target_rpm": num(self.target_rpm),
            "min_hours": num(self.min_hours),
            "min_requests": num(self.min_requests),
            "fatal_window_hours": num(self.fatal_window_hours),
            "interval_sec": num(self.interval_sec),
            "max_events": num(self.max_events),
        })
    }

    /// `clampNum(config.interval_sec, 60, 3600, 600) * 1000` (the timer period).
    pub fn interval_ms(&self) -> f64 {
        clamp_num_f(self.interval_sec, 60.0, 3600.0, 600.0) * 1000.0
    }
}

/// `FATAL_ERROR_SQL` (account-warmup.mjs:59).
pub const FATAL_ERROR_SQL: &str = "(error_code LIKE 'upstream_auth%' OR error_code LIKE 'oauth%'
  OR error_code IN ('refusal_guard','kernel_unavailable','upstream_forbidden')
  OR error_message LIKE '%organization%')";

/// `warmupOf(vm)`: `policy.warmup` when it is an object with a truthy `started_at`.
pub fn warmup_of(vm: &Value) -> Option<&Value> {
    let w = path(Some(vm), &["policy", "warmup"])?;
    (matches!(w, Value::Object(_) | Value::Array(_)) && truthy(at(Some(w), "started_at")))
        .then_some(w)
}

/// `pinnedRpmOf(vm)` (warmup-monitor.mjs:123): `policy.rpmOverride === true` with a positive
/// finite `maxRpm`.
pub fn pinned_rpm_of(vm: &Value) -> Option<f64> {
    let p = at(Some(vm), "policy").filter(|p| truthy(Some(p)))?;
    if at(Some(p), "rpmOverride") != Some(&Value::Bool(true)) {
        return None;
    }
    let n = number(at(Some(p), "maxRpm"));
    (n.is_finite() && n > 0.0).then_some(n)
}

/// The world outside vm.json (`evaluateWarmup`'s snapshot).
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub pinned_rpm: Option<f64>,
    pub schedulable: bool,
    pub in_pool: bool,
    pub recent_fatal: f64,
    pub success_requests: f64,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            pinned_rpm: None,
            schedulable: true,
            in_pool: true,
            recent_fatal: 0.0,
            success_requests: 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    None,
    Exit(&'static str),
    Follow(f64),
    Pause,
    HoldFatal(f64),
    Graduate,
    Accumulate,
}

impl Decision {
    pub fn to_json(&self) -> Value {
        match self {
            Self::None => json!({ "action": "none" }),
            Self::Exit(r) => json!({ "action": "exit", "reason": r }),
            Self::Follow(t) => json!({ "action": "follow", "targetRpm": num(*t) }),
            Self::Pause => json!({ "action": "pause" }),
            Self::HoldFatal(n) => json!({ "action": "hold_fatal", "recentFatal": num(*n) }),
            Self::Graduate => json!({ "action": "graduate" }),
            Self::Accumulate => json!({ "action": "accumulate" }),
        }
    }
}

/// `evaluateWarmup(vm, snapshot, config)` (account-warmup.mjs:148).
pub fn evaluate_warmup(vm: &Value, snap: &Snapshot, cfg: &WarmupConfig) -> Decision {
    let Some(w) = warmup_of(vm) else {
        return Decision::None;
    };
    let Some(pinned) = snap.pinned_rpm else {
        return Decision::Exit("operator_override");
    };
    // `Number(pinnedRpm) !== Number(w.target_rpm)` (NaN never equals).
    if pinned != number(at(Some(w), "target_rpm")) {
        return Decision::Follow(pinned);
    }
    if !snap.schedulable || !snap.in_pool {
        return Decision::Pause;
    }
    if snap.recent_fatal > 0.0 {
        return Decision::HoldFatal(snap.recent_fatal);
    }
    let minutes = number_or0(at(Some(w), "accumulated_minutes"));
    if minutes >= cfg.min_hours * 60.0 && snap.success_requests >= cfg.min_requests {
        return Decision::Graduate;
    }
    Decision::Accumulate
}

/// `{ ...w }` mutable view of `vm.policy.warmup` (present: the caller checked `warmup_of`).
fn warmup_mut(vm: &mut Value) -> &mut Map<String, Value> {
    match vm.pointer_mut("/policy/warmup") {
        Some(Value::Object(m)) => m,
        _ => unreachable!("warmup_of checked"),
    }
}

fn policy_mut(vm: &mut Value) -> &mut Map<String, Value> {
    match vm.pointer_mut("/policy") {
        Some(Value::Object(m)) => m,
        _ => unreachable!("warmup_of checked"),
    }
}

/// `pushEvent(w, event, now, maxEvents)`.
fn push_event(w: &mut Map<String, Value>, event: Vec<(&str, Value)>, now: &str, max_events: f64) {
    let mut events = match w.get("events") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let mut e = Map::new();
    e.insert("at".into(), json!(now));
    for (k, v) in event {
        e.insert(k.into(), v);
    }
    events.push(Value::Object(e));
    // `events.length > maxEvents` → `slice(-maxEvents)` (maxEvents is an integer-valued clamp).
    if (events.len() as f64) > max_events {
        let keep = max_events.max(0.0) as usize;
        events = events.split_off(events.len() - keep.min(events.len()));
    }
    w.insert("events".into(), Value::Array(events));
}

/// The outcome of `applyWarmupAction` (`result.applied` and the fields the monitor logs).
#[derive(Clone, Debug, PartialEq)]
pub enum Applied {
    SkipMissing,
    SkipGone,
    Accumulate(f64),
    Follow(f64),
    Exit(&'static str),
    Graduate,
    Pause,
    HoldFatal { deduped: bool },
}

/// `applyWarmupAction` steps between load and save on one record; returns what to save.
/// `stamp` is `now` as ISO; `interval_minutes` the rounded tick length.
pub fn apply_to_record(
    vm: &mut Value,
    decision: &Decision,
    interval_minutes: f64,
    stamp: &str,
    cfg: &WarmupConfig,
) -> (Applied, bool) {
    match decision {
        Decision::Accumulate => {
            let w = warmup_mut(vm);
            let next = number_or0(w.get("accumulated_minutes")) + interval_minutes;
            w.insert("accumulated_minutes".into(), num(next));
            (Applied::Accumulate(next), true)
        }
        Decision::Follow(t) => {
            let w = warmup_mut(vm);
            w.insert("target_rpm".into(), num(*t));
            push_event(
                w,
                vec![("kind", json!("follow_pin")), ("target_rpm", num(*t))],
                stamp,
                cfg.max_events,
            );
            (Applied::Follow(*t), true)
        }
        Decision::Exit(reason) => {
            // clearWarmup: the exit event is computed for the caller only; the segment goes.
            policy_mut(vm).shift_remove("warmup");
            (Applied::Exit(reason), true)
        }
        Decision::Graduate => {
            let p = policy_mut(vm);
            p.shift_remove("warmup");
            p.shift_remove("maxRpm");
            p.insert("rpmOverride".into(), Value::Bool(false));
            (Applied::Graduate, true)
        }
        Decision::Pause => (Applied::Pause, false),
        Decision::HoldFatal(count) => {
            let w = warmup_mut(vm);
            let stamp_ms = crate::js::date_parse(stamp).unwrap_or(f64::NAN);
            let prev = w
                .get("last_fatal_at")
                .filter(|v| truthy(Some(v)))
                .map(|v| string(Some(v)))
                .unwrap_or_default();
            let prev_ms = crate::js::date_parse(&prev).unwrap_or(f64::NAN);
            let deduped =
                prev_ms.is_finite() && stamp_ms - prev_ms < cfg.fatal_window_hours * 3_600_000.0;
            if !deduped {
                w.insert("last_fatal_at".into(), json!(stamp));
                push_event(
                    w,
                    vec![("kind", json!("hold_fatal")), ("count", num(*count))],
                    stamp,
                    cfg.max_events,
                );
            }
            (Applied::HoldFatal { deduped }, !deduped)
        }
        Decision::None => (Applied::Pause, false),
    }
}

/// `toIsoCutoff(value)` (warmup-monitor.mjs:34): `Err` is Node's `RangeError: Invalid time value`.
pub fn to_iso_cutoff(v: Option<&Value>) -> Result<Option<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::Number(n)) => {
            let ms = n.as_f64().unwrap_or(f64::NAN);
            if !ms.is_finite() {
                return Ok(None);
            }
            vm2_core::jscompat_local::time::iso_millis(ms)
                .map(Some)
                .ok_or_else(|| "Invalid time value".to_owned())
        }
        Some(other) => {
            let raw = trim(&string(Some(other))).to_owned();
            if raw.is_empty() {
                return Ok(None);
            }
            match vm2_core::jscompat_local::time::date_parse(&raw) {
                Some(ms) => vm2_core::jscompat_local::time::iso_millis(ms)
                    .map(Some)
                    .ok_or_else(|| "Invalid time value".to_owned()),
                None => Ok(Some(raw)),
            }
        }
    }
}

const NON_CLAUDE_POOL_SCOPES: [&str; 4] = ["openai", "google", "gemini", "api"];

/// `poolMemberVmIds(db)` over the two row sets (`members` is only read when needed, as in Node).
pub async fn pool_member_vm_ids(
    world: &dyn WarmupWorld,
) -> Result<Option<HashSet<String>>, String> {
    let pools = world.pool_rows().await?;
    let claude: Vec<&Value> = pools
        .iter()
        .filter(|r| {
            let scope = crate::js::lower_trim(r.get("provider_scope"), "mixed");
            !NON_CLAUDE_POOL_SCOPES.contains(&scope.as_str())
        })
        .collect();
    if claude.is_empty() {
        return Ok(None);
    }
    let enabled: HashSet<String> = claude
        .iter()
        .filter(|r| number(r.get("enabled")) == 1.0)
        .map(|r| string(r.get("id")))
        .collect();
    let mut out = HashSet::new();
    if enabled.is_empty() {
        return Ok(Some(out));
    }
    for row in world.member_rows().await? {
        if enabled.contains(&string(row.get("pool_id"))) {
            out.insert(string(row.get("node_id")));
        }
    }
    Ok(Some(out))
}

/// `isEnabledClaudeVm(vm)`.
fn is_enabled_claude_vm(vm: &Value) -> bool {
    if vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm)) {
        return false;
    }
    let st = string(
        vm.get("status")
            .filter(|v| truthy(Some(v)))
            .or(Some(&json!(""))),
    )
    .to_lowercase();
    st != "deleted" && st != "disabled"
}

/// `Math.max(0, x)` with JS NaN propagation.
fn js_max0(x: f64) -> f64 {
    if x.is_nan() { f64::NAN } else { x.max(0.0) }
}

/// Everything the monitor touches (production: vm2d over the slot files, the slot queue, PG; tests:
/// a scripted fake).
pub trait WarmupWorld: Send + Sync {
    /// `listVms` → `getVm(id) || vm` (full records).
    fn list(&self) -> Vec<Value>;
    /// `SELECT id, COALESCE(enabled, 1) AS enabled, COALESCE(provider_scope, 'mixed') AS provider_scope FROM scheduler_pools`.
    fn pool_rows(&self) -> BoxFut<'_, Result<Vec<Value>, String>>;
    /// `SELECT pool_id, node_id FROM scheduler_pool_members WHERE node_type = 'claude_vm' AND COALESCE(enabled, 1) = 1`.
    fn member_rows(&self) -> BoxFut<'_, Result<Vec<Value>, String>>;
    /// `fatalCountSince` count (`created_at >= since AND FATAL_ERROR_SQL`).
    fn fatal_count<'a>(&'a self, vm_id: &'a str, since: &'a str)
    -> BoxFut<'a, Result<f64, String>>;
    /// `successCountSince` count (`created_at >= cutoff AND SUCCESS_PRED`).
    fn success_count<'a>(
        &'a self,
        vm_id: &'a str,
        cutoff: &'a str,
    ) -> BoxFut<'a, Result<f64, String>>;
    /// `withVmLock(vmPath, job)`: run `job` as the slot's single writer.
    fn locked<'a>(
        &'a self,
        vm_id: &'a str,
        job: BoxFut<'static, LockedOut>,
    ) -> BoxFut<'a, LockedOut>;
    /// `loadVm(id)` (inside the lock).
    fn load<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Option<Value>>;
    /// `saveVm(vm)` (inside the lock).
    fn save<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<(), String>>;
    /// `inheritRpm(id)` = `inheritVmScheduling(id, { rpm: true })` (inside the lock).
    fn inherit_rpm<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()>;
    /// `syncScheduler(reason)` (`schedulerRuntime.syncConfigNow`).
    fn sync_scheduler<'a>(&'a self, reason: &'a str) -> BoxFut<'a, Result<(), String>>;
    fn log(&self, line: &str);
    fn warn(&self, payload: Value);
}

pub type LockedOut = Result<Applied, String>;

/// `createWarmupMonitor(opts)`: config + single flight; the period is the JobRunner's.
pub struct WarmupMonitor {
    pub world: Arc<dyn WarmupWorld>,
    config: Mutex<WarmupConfig>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    running: tokio::sync::Mutex<()>,
}

impl WarmupMonitor {
    pub fn new(
        world: Arc<dyn WarmupWorld>,
        config: Option<&Value>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            world,
            config: Mutex::new(normalize_warmup_config(config)),
            now,
            running: tokio::sync::Mutex::new(()),
        })
    }

    pub fn config(&self) -> WarmupConfig {
        self.config.lock().clone()
    }

    /// `setConfig(next)`.
    pub fn set_config(&self, next: Option<&Value>) {
        *self.config.lock() = normalize_warmup_config(next);
    }

    /// `run()`: one tick, skipped while another is running (Node returns the running promise).
    pub async fn tick_now(&self) {
        let Ok(_g) = self.running.try_lock() else {
            return;
        };
        self.tick().await;
    }

    async fn tick(&self) {
        let warming: Vec<Value> = self
            .world
            .list()
            .into_iter()
            .filter(|vm| warmup_of(vm).is_some())
            .collect();
        if warming.is_empty() {
            return;
        }
        let pool_ids = match pool_member_vm_ids(self.world.as_ref()).await {
            Ok(p) => p,
            Err(e) => {
                self.world
                    .warn(json!({ "event": "warmup_pool_query_failed", "error": e }));
                return;
            }
        };
        let config = self.config();
        let interval_minutes =
            math_round(clamp_num_f(config.interval_sec, 60.0, 3600.0, 600.0) / 60.0);
        for vm in &warming {
            let id = string(vm.get("id"));
            let Some(w) = warmup_of(vm) else {
                continue;
            };
            if let Err(e) = self
                .step(vm, w, &id, pool_ids.as_ref(), interval_minutes, &config)
                .await
            {
                self.world
                    .warn(json!({ "event": "warmup_tick_failed", "vm_id": id, "error": e }));
                self.world.log(&format!("warmup {id}: tick failed: {e}"));
            }
        }
    }

    async fn step(
        &self,
        vm: &Value,
        w: &Value,
        id: &str,
        pool_ids: Option<&HashSet<String>>,
        interval_minutes: f64,
        config: &WarmupConfig,
    ) -> Result<(), String> {
        let now = (self.now)();
        let hours = clamp_num_f(config.fatal_window_hours, 1.0, 168.0, 6.0);
        let since = iso_ms(now - (hours * 3_600_000.0) as i64);
        let fatal = self.world.fatal_count(id, &since).await?;
        let success_total = match to_iso_cutoff(w.get("started_at"))? {
            None => 0.0,
            Some(cutoff) => self.world.success_count(id, &cutoff).await?,
        };
        let in_pool = match pool_ids {
            None => is_enabled_claude_vm(vm),
            Some(set) => set.contains(id),
        };
        let base = {
            let b = w.get("base_success_requests").filter(|v| truthy(Some(v)));
            if b.is_some() { number(b) } else { 0.0 }
        };
        let snap = Snapshot {
            pinned_rpm: pinned_rpm_of(vm),
            schedulable: vm.get("schedulable") != Some(&Value::Bool(false)),
            in_pool,
            recent_fatal: fatal,
            success_requests: js_max0(success_total - base),
        };
        let decision = evaluate_warmup(vm, &snap, config);
        if matches!(decision, Decision::None | Decision::Pause) {
            return Ok(());
        }
        let stamp = iso_ms(now);
        let job_world = self.world_handle();
        let (job_id, job_cfg, job_dec) = (id.to_owned(), config.clone(), decision.clone());
        let job: BoxFut<'static, LockedOut> = Box::pin(async move {
            let Some(world) = job_world else {
                return Ok(Applied::SkipMissing);
            };
            let Some(mut fresh) = world.load(&job_id).await else {
                return Ok(Applied::SkipMissing);
            };
            if warmup_of(&fresh).is_none() {
                return Ok(Applied::SkipGone);
            }
            let (applied, write) =
                apply_to_record(&mut fresh, &job_dec, interval_minutes, &stamp, &job_cfg);
            if write {
                world.save(&fresh).await?;
            }
            if applied == Applied::Graduate {
                world.inherit_rpm(&job_id).await;
            }
            Ok(applied)
        });
        let applied = self.world.locked(id, job).await?;
        match applied {
            Applied::Graduate => {
                if let Err(e) = self.world.sync_scheduler("warmup_graduate").await {
                    self.world.warn(json!({
                        "event": "warmup_scheduler_sync_failed",
                        "vm_id": id,
                        "reason": "warmup_graduate",
                        "error": e,
                    }));
                }
                self.world.log(&format!(
                    "warmup {id}: graduated -> inherited scheduling RPM"
                ));
            }
            Applied::Exit(reason) => self.world.log(&format!("warmup {id}: exited ({reason})")),
            Applied::HoldFatal { deduped } => self.world.log(&format!(
                "warmup {id}: holding, {} fatal error(s) in window{}",
                crate::js::num_to_string(fatal),
                if deduped { " (already recorded)" } else { "" }
            )),
            Applied::Follow(t) => {
                let mins = or_minutes(None, w);
                self.world.log(&format!(
                    "warmup {id}: follow{} ({mins}min)",
                    if t != 0.0 && !t.is_nan() {
                        format!(" rpm={}", crate::js::num_to_string(t))
                    } else {
                        String::new()
                    }
                ));
            }
            Applied::Accumulate(m) => {
                let mins = or_minutes(Some(m), w);
                self.world
                    .log(&format!("warmup {id}: accumulate ({mins}min)"));
            }
            _ => {}
        }
        Ok(())
    }

    fn world_handle(&self) -> Option<Arc<dyn WarmupWorld>> {
        Some(self.world.clone())
    }
}

/// `${result.accumulated_minutes || w.accumulated_minutes || 0}`.
fn or_minutes(result: Option<f64>, w: &Value) -> String {
    if let Some(m) = result.filter(|m| *m != 0.0 && !m.is_nan()) {
        return crate::js::num_to_string(m);
    }
    match w.get("accumulated_minutes").filter(|v| truthy(Some(v))) {
        Some(v) => string(Some(v)),
        None => "0".into(),
    }
}

/// The S9 port: the loop asks for the live period (`setConfig` re-arms Node's timer) and runs one
/// tick when it is due.
impl vm2_slotjobs::misc::WarmupPort for WarmupMonitor {
    fn interval_ms(&self) -> i64 {
        self.config().interval_ms() as i64
    }
    fn tick<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(self.tick_now())
    }
}
