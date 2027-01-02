use std::collections::HashMap;
use std::sync::Arc;

use gateway_proto::is_claude_56_model_id;
use parking_lot::Mutex;
use serde_json::{Value, json};
use vm2_sched_helpers::dataplane::model_policy::ModelPolicy;
use vm2_slotjobs::world::BoxFut;

use crate::js::{as_bool, clamp_int, iso_ms, number, path, present, string, trim, truthy};

mod config;
mod probes;
mod targets;

use config::{bare_model_id, n, platform_cfg};
pub use config::{cache_ttl_sec, canonical_key, google_base_key, normalize_config};
use targets::is_gpt_series_id;
pub use targets::{
    anthropic_catalog, openai_catalog, resolve_probe_models, resolve_probe_models_with_gpt,
    select_targets, select_targets_for_model,
};

pub const HEALTH_REAL_HEADER: &str = "x-kin-health-real";
pub const HEALTH_VIA_CACHE: &str = "health-cache";
pub const HEALTH_VIA_UNAVAILABLE: &str = "health_unavailable";
pub const PLATFORMS: [&str; 3] = ["anthropic", "openai", "google"];

const DEFAULT_PROBE_PROMPTS: [&str; 15] = [
    "hi", "hello", "ping", "pong", "test", "ok", "check", "alive", "ready", "status", "health",
    "健康", "你好", "测试", "在吗",
];
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-haiku-4-5";
const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
const DEFAULT_TIMEOUT_MS: f64 = 60_000.0;

pub fn normalize_platform(raw: &str) -> &'static str {
    match trim(raw).to_lowercase().as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" | "gpt" | "codex" | "chatgpt" => "openai",
        "google" | "gemini" => "google",
        _ => "anthropic",
    }
}

fn utf16_prefix(s: &str, n: usize) -> String {
    vm2_core::jscompat_local::utf16_prefix(s, n).to_owned()
}

fn text_or(v: Option<&Value>, fb: &str, n: usize) -> String {
    let s = if present(v) { string(v) } else { fb.to_owned() };
    let t = utf16_prefix(trim(&s), n);
    if t.is_empty() { fb.to_owned() } else { t }
}

fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

fn obj(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| matches!(v, Value::Object(_) | Value::Array(_)))
}

fn has_own(v: Option<&Value>, k: &str) -> bool {
    match v {
        Some(Value::Object(m)) => m.contains_key(k),
        _ => false,
    }
}

fn model_list(policy: &ModelPolicy, input: Option<&Value>, platform: Option<&str>) -> Vec<String> {
    let items: Vec<String> = match input {
        Some(Value::String(s)) => s.split([',', '，', '\n']).map(str::to_owned).collect(),
        Some(Value::Array(a)) => a.iter().map(|v| str_or_empty(Some(v))).collect(),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in items {
        let id = utf16_prefix(trim(&raw), 120);
        if id.is_empty() {
            continue;
        }
        let key = match platform {
            Some(p) => canonical_key(policy, p, &id),
            None => id
                .to_lowercase()
                .split('[')
                .next()
                .unwrap_or("")
                .trim()
                .to_owned(),
        };
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(id);
    }
    out
}

pub fn snapshot_valid(snap: Option<&Value>, cfg: &Value, now: f64, p: &str) -> bool {
    let Some(s) = snap else { return false };
    if s.get("ok") != Some(&Value::Bool(true)) || !truthy(s.get("at")) {
        return false;
    }
    let Some(at) = crate::js::date_parse(&string(s.get("at"))) else {
        return false;
    };
    let age = now - at;
    age >= 0.0 && age <= cache_ttl_sec(cfg, p) * 1000.0
}

pub fn has_cached_message(snap: Option<&Value>) -> bool {
    let id = trim(&str_or_empty(path(snap, &["body", "id"]))).to_owned();
    !id.is_empty() && snap.and_then(|s| s.get("ok")) == Some(&Value::Bool(true))
}

fn or_null(v: Option<&Value>) -> Value {
    v.filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null)
}

fn view_snapshot(snap: Option<&Value>, cfg: &Value, now: f64, next_at: &Value, p: &str) -> Value {
    let valid = snapshot_valid(snap, cfg, now, p);
    let g = |k: &str| snap.and_then(|s| s.get(k));
    let age = if truthy(g("at")) {
        let a = crate::js::date_parse(&string(g("at"))).unwrap_or(f64::NAN);
        let d = now - a;
        json!(if d.is_nan() || d == 0.0 {
            0.0f64.max(0.0)
        } else {
            d.max(0.0)
        } as i64)
    } else {
        Value::Null
    };
    let status = g("status")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!(0));
    json!({
        "ok": truthy(g("ok")) && valid,
        "at": or_null(g("at")),
        "stale": !valid,
        "vm_id": or_null(g("vm_id")),
        "model": or_null(g("model")),
        "message_id": or_null(path(snap, &["body", "id"])),
        "text": or_null(g("text")),
        "status": status,
        "error": or_null(g("error")),
        "last_error": or_null(g("last_error")),
        "last_failed_at": or_null(g("last_failed_at")),
        "duration_ms": or_null(g("duration_ms")),
        "next_at": next_at,
        "age_ms": age,
        "cache_ttl_sec": n(cache_ttl_sec(cfg, p)),
        "cache_models": cfg[p]["cache_models"],
        "cache_model": cfg[p]["cache_model"],
    })
}

fn sanitize_cached_message(body: Option<&Value>, fb: &Value) -> Value {
    let src = body.filter(|b| b.is_object() && !truthy(b.get("error")));
    let sg = |k: &str| src.and_then(|s| s.get(k));
    let content: Vec<Value> = match sg("content") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|b| b.is_object() || b.is_array())
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let text = utf16_prefix(&str_or_empty(fb.get("text")), 4000);
    let id = trim(&if truthy(sg("id")) {
        string(sg("id"))
    } else {
        str_or_empty(fb.get("id"))
    })
    .to_owned();
    let pick = |a: Option<&Value>, b: Option<&Value>, d: Value| -> Value {
        a.filter(|v| truthy(Some(v)))
            .or(b.filter(|v| truthy(Some(v))))
            .cloned()
            .unwrap_or(d)
    };
    let usage = match (sg("usage"), fb.get("usage")) {
        (Some(u @ Value::Object(_)), _) => u.clone(),
        (_, Some(u @ Value::Object(_))) => u.clone(),
        _ => json!({ "input_tokens": 0, "output_tokens": 0 }),
    };
    json!({
        "id": if id.is_empty() { Value::Null } else { json!(id) },
        "type": "message",
        "role": "assistant",
        "model": pick(sg("model"), fb.get("model"), Value::Null),
        "content": if !content.is_empty() { json!(content) } else if !text.is_empty() { json!([{ "type": "text", "text": text }]) } else { json!([]) },
        "stop_reason": pick(sg("stop_reason"), fb.get("stop_reason"), json!("end_turn")),
        "stop_sequence": if src.is_some_and(|s| s.as_object().is_some_and(|m| m.contains_key("stop_sequence"))) { sg("stop_sequence").cloned().unwrap_or(Value::Null) } else { fb.get("stop_sequence").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null) },
        "usage": usage,
    })
}

#[derive(Default, Clone)]
struct PlatformState {
    by_model: Vec<(String, Value)>,
    planned: Vec<String>,
    last_run_at: i64,
    probing: bool,
}

impl PlatformState {
    fn get(&self, k: &str) -> Option<&Value> {
        self.by_model.iter().find(|(kk, _)| kk == k).map(|(_, v)| v)
    }
    fn set(&mut self, k: String, v: Value) {
        if let Some(e) = self.by_model.iter_mut().find(|(kk, _)| *kk == k) {
            e.1 = v;
        } else {
            self.by_model.push((k, v));
        }
    }
}

pub trait HealthWorld: Send + Sync {
    fn list_targets(&self) -> Vec<Value>;
    fn fable_requires_max(&self) -> bool {
        true
    }
    fn run_chat<'a>(&'a self, vm: &'a Value, real: &'a Value) -> BoxFut<'a, Result<Value, String>>;
    fn has_gemini(&self) -> bool {
        false
    }
    fn gemini_catalog(&self) -> BoxFut<'_, Option<Result<Value, String>>> {
        Box::pin(async { None })
    }
    fn run_gemini<'a>(&'a self, _req: &'a Value) -> BoxFut<'a, Result<Value, String>> {
        Box::pin(async { Err("gemini probe not wired".into()) })
    }
    fn policy(&self) -> Arc<ModelPolicy>;
    fn gpt_models(&self) -> Vec<Value> {
        Vec::new()
    }
}

struct Inner {
    config: Value,
    states: HashMap<&'static str, PlatformState>,
    kicks: HashMap<&'static str, bool>,
}

pub struct HealthProbeMonitor {
    pub world: Arc<dyn HealthWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    inner: Mutex<Inner>,
    serial: tokio::sync::Mutex<()>,
    inflight: HashMap<&'static str, tokio::sync::Mutex<()>>,
}

impl HealthProbeMonitor {
    pub fn new(
        world: Arc<dyn HealthWorld>,
        config: Option<&Value>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        let policy = world.policy();
        let mut states = HashMap::new();
        let mut inflight = HashMap::new();
        for p in PLATFORMS {
            states.insert(p, PlatformState::default());
            inflight.insert(p, tokio::sync::Mutex::new(()));
        }
        Arc::new(Self {
            world,
            now,
            inner: Mutex::new(Inner {
                config: normalize_config(&policy, config),
                states,
                kicks: HashMap::new(),
            }),
            serial: tokio::sync::Mutex::new(()),
            inflight,
        })
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    pub fn config(&self) -> Value {
        self.inner.lock().config.clone()
    }

    pub fn set_config(&self, next: Option<&Value>) {
        let policy = self.world.policy();
        let mut g = self.inner.lock();
        let prev: HashMap<&str, bool> = PLATFORMS
            .iter()
            .map(|p| {
                (
                    *p,
                    g.config[*p]["enabled"] == true && g.config[*p]["realtime_probe"] != false,
                )
            })
            .collect();
        g.config = normalize_config(&policy, next);
        let cfg = g.config.clone();
        for p in PLATFORMS {
            let pc = &cfg[p];
            if pc["enabled"] != true {
                let st = g.states.get_mut(p).unwrap();
                st.by_model.clear();
                st.planned.clear();
                g.kicks.insert(p, false);
                continue;
            }
            if pc["all_models"] != true {
                if let Some(Value::Array(models)) = pc
                    .get("models")
                    .filter(|m| m.as_array().is_some_and(|a| !a.is_empty()))
                {
                    let keep: Vec<String> = models
                        .iter()
                        .map(|m| canonical_key(&policy, p, &string(Some(m))))
                        .collect();
                    g.states
                        .get_mut(p)
                        .unwrap()
                        .by_model
                        .retain(|(k, _)| keep.contains(k));
                }
            }
            let kick = !prev[p] && pc["enabled"] == true && pc["realtime_probe"] != false;
            g.kicks.insert(p, kick);
        }
    }

    pub fn schedule(&self, p: &str) -> Option<i64> {
        let cfg = self.config();
        if cfg[p]["realtime_probe"] == false {
            return None;
        }
        let pc = platform_cfg(&cfg, p);
        if pc["enabled"] != true {
            return None;
        }
        if p == "google" && !self.world.has_gemini() {
            return None;
        }
        Some((number(pc.get("interval_sec")) * 1000.0) as i64)
    }

    pub fn take_kick(&self, p: &'static str) -> bool {
        let mut g = self.inner.lock();
        let run_on_start = g.config[p]["run_on_start"] != false;
        g.kicks.remove(p).unwrap_or(false) && run_on_start
    }

    fn next_at_iso(&self, cfg: &Value, st: &PlatformState, p: &str) -> Value {
        let pc = platform_cfg(cfg, p);
        if pc["realtime_probe"] == false || pc["enabled"] != true || st.last_run_at == 0 {
            return Value::Null;
        }
        json!(iso_ms(
            st.last_run_at + (number(pc.get("interval_sec")) * 1000.0) as i64
        ))
    }

    fn find_model_snapshot<'a>(
        &self,
        policy: &ModelPolicy,
        p: &str,
        st: &'a PlatformState,
        model: &str,
        cfg: &Value,
        now: f64,
    ) -> Option<&'a Value> {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return None;
        }
        if let Some(s) = st.get(&key) {
            return Some(s);
        }
        for (k, s) in &st.by_model {
            if canonical_key(policy, p, k) == key {
                return Some(s);
            }
        }
        if p == "google" {
            let base = google_base_key(model);
            if base.is_empty() {
                return None;
            }
            if let Some(s) = st.get(&base) {
                return Some(s);
            }
            let mut fallback = None;
            for (k, s) in &st.by_model {
                let m = s
                    .get("model")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| k.clone());
                if google_base_key(&m) != base {
                    continue;
                }
                if snapshot_valid(Some(s), cfg, now, "google") && has_cached_message(Some(s)) {
                    return Some(s);
                }
                if fallback.is_none() {
                    fallback = Some(s);
                }
            }
            return fallback;
        }
        None
    }

    pub fn snapshot(&self, platform: &str, model: &str) -> Value {
        let p = normalize_platform(platform);
        let policy = self.world.policy();
        let now = self.now() as f64;
        let g = self.inner.lock();
        let cfg = &g.config;
        let st = &g.states[p];
        let next_at = self.next_at_iso(cfg, st, p);
        if !model.is_empty() {
            let snap = self.find_model_snapshot(&policy, p, st, model, cfg, now);
            return view_snapshot(snap, cfg, now, &next_at, p);
        }
        self.summarize(&policy, p, st, cfg, now, &next_at)
    }

    fn summarize(
        &self,
        policy: &ModelPolicy,
        p: &str,
        st: &PlatformState,
        cfg: &Value,
        now: f64,
        next_at: &Value,
    ) -> Value {
        let pc = platform_cfg(cfg, p);
        let mut ordered: Vec<(String, String)> = Vec::new();
        for m in &st.planned {
            let k = canonical_key(policy, p, m);
            if !k.is_empty() && !ordered.iter().any(|(kk, _)| *kk == k) {
                ordered.push((k, m.clone()));
            }
        }
        for (k, s) in &st.by_model {
            if !ordered.iter().any(|(kk, _)| kk == k) {
                let m = s
                    .get("model")
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| k.clone());
                ordered.push((k.clone(), m));
            }
        }
        let models: Vec<Value> = ordered
            .iter()
            .map(|(k, m)| {
                let snap = st.get(k);
                let mut v = view_snapshot(snap, cfg, now, next_at, p);
                v["model"] = snap
                    .and_then(|s| s.get("model"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(m));
                v
            })
            .collect();
        let ok = models.iter().filter(|m| m["ok"] == true).count();
        let failed = models
            .iter()
            .filter(|m| m["ok"] != true && truthy(m.get("at")) && truthy(m.get("error")))
            .count();
        let stale = models
            .iter()
            .filter(|m| m["ok"] != true && truthy(m.get("at")) && !truthy(m.get("error")))
            .count();
        let rep = st
            .by_model
            .iter()
            .map(|(_, s)| s)
            .find(|s| snapshot_valid(Some(s), cfg, now, p))
            .or_else(|| {
                st.by_model
                    .iter()
                    .map(|(_, s)| s)
                    .find(|s| truthy(s.get("at")))
            });
        let mut base = view_snapshot(rep, cfg, now, next_at, p);
        let m = base.as_object_mut().unwrap();
        m.insert("platform".into(), json!(p));
        m.insert("enabled".into(), json!(pc["enabled"] == true));
        m.insert(
            "realtime_probe".into(),
            json!(pc["realtime_probe"] != false),
        );
        m.insert(
            "cache_default_enabled".into(),
            json!(pc["cache_default"]["enabled"] == true),
        );
        m.insert("all_models".into(), json!(pc["all_models"] == true));
        m.insert("probing".into(), json!(st.probing));
        m.insert("cache_ttl_sec".into(), n(cache_ttl_sec(cfg, p)));
        m.insert("next_at".into(), next_at.clone());
        m.insert("total_models".into(), json!(models.len()));
        m.insert("ok_models".into(), json!(ok));
        m.insert("failed_models".into(), json!(failed));
        m.insert("stale_models".into(), json!(stale));
        m.insert("models".into(), json!(models));
        base
    }

    pub fn snapshots(&self) -> Value {
        let a = self.snapshot("anthropic", "");
        let o = self.snapshot("openai", "");
        let g = self.snapshot("google", "");
        json!({ "anthropic": a, "openai": o, "google": g.clone(), "gemini": g })
    }

    fn prune(&self, policy: &ModelPolicy, p: &'static str, planned: &[String]) {
        let keep: Vec<String> = planned
            .iter()
            .map(|m| canonical_key(policy, p, m))
            .filter(|k| !k.is_empty())
            .collect();
        self.inner
            .lock()
            .states
            .get_mut(p)
            .unwrap()
            .by_model
            .retain(|(k, _)| keep.contains(k));
    }

    #[allow(clippy::too_many_arguments)]
    fn record_failed(
        &self,
        policy: &ModelPolicy,
        p: &'static str,
        model: &str,
        started: i64,
        vm_id: Value,
        status: Value,
        error: &str,
    ) {
        let key = canonical_key(policy, p, model);
        if key.is_empty() {
            return;
        }
        let now = self.now();
        let failed_at = iso_ms(now);
        let err = utf16_prefix(
            if error.is_empty() {
                "probe_failed"
            } else {
                error
            },
            300,
        );
        let mut g = self.inner.lock();
        let cfg = g.config.clone();
        let st = g.states.get_mut(p).unwrap();
        if let Some(prev) = st.get(&key).cloned() {
            if prev.get("ok") == Some(&Value::Bool(true))
                && snapshot_valid(Some(&prev), &cfg, now as f64, p)
            {
                let mut v = prev;
                v["last_error"] = json!(err);
                v["last_failed_at"] = json!(failed_at);
                st.set(key, v);
                return;
            }
        }
        st.set(
            key.clone(),
            json!({
                "ok": false,
                "at": failed_at,
                "vm_id": vm_id,
                "model": model,
                "canonical_model": key,
                "text": null,
                "status": status,
                "error": err,
                "duration_ms": (now - started).max(0),
            }),
        );
    }

    async fn run_fleet(&self) -> Value {
        let cfg = self.config();
        let any = cfg["anthropic"]["enabled"] == true || cfg["openai"]["enabled"] == true;
        if cfg["anthropic"]["enabled"] == true || !any {
            self.run_platform_probe("anthropic", "", !any).await;
        }
        if cfg["openai"]["enabled"] == true {
            self.run_platform_probe("openai", "", false).await;
        }
        self.snapshot("anthropic", "")
    }

    pub async fn run_real_probe(&self, platform: &str, model: &str) -> Value {
        let raw = trim(platform).to_lowercase();
        let raw = if raw.is_empty() {
            "all".to_owned()
        } else {
            raw
        };
        let cfg = self.config();
        match raw.as_str() {
            "anthropic" | "claude" => {
                let fb = model.is_empty()
                    && cfg["anthropic"]["models"]
                        .as_array()
                        .is_none_or(Vec::is_empty);
                self.run_platform_probe("anthropic", model, fb).await
            }
            "openai" | "gpt" | "codex" => self.run_platform_probe("openai", model, false).await,
            "google" | "gemini" => self.run_platform_probe("google", model, false).await,
            "fleet" => self.run_fleet().await,
            _ => {
                let any = cfg["anthropic"]["enabled"] == true
                    || cfg["openai"]["enabled"] == true
                    || cfg["google"]["enabled"] == true;
                if !any {
                    self.run_platform_probe("anthropic", "", true).await;
                    return self.snapshot("anthropic", "");
                }
                if cfg["anthropic"]["enabled"] == true {
                    self.run_platform_probe("anthropic", "", false).await;
                }
                if cfg["openai"]["enabled"] == true {
                    self.run_platform_probe("openai", "", false).await;
                }
                if cfg["google"]["enabled"] == true && self.world.has_gemini() {
                    self.run_platform_probe("google", "", false).await;
                }
                self.snapshot("anthropic", "")
            }
        }
    }

    pub fn decide(
        &self,
        headers: &http::HeaderMap,
        body: &Value,
        official: Option<bool>,
    ) -> Decision {
        self.decide_protocol(
            headers,
            body,
            official,
            gateway_proto::health_probe::HealthProbeProtocol::AnthropicMessages,
            &str_or_empty(body.get("model")),
        )
    }

    pub fn decide_protocol(
        &self,
        headers: &http::HeaderMap,
        body: &Value,
        official: Option<bool>,
        protocol: gateway_proto::health_probe::HealthProbeProtocol,
        model_s: &str,
    ) -> Decision {
        let policy = self.world.policy();
        let mut cfg = self.config();
        let p = health_platform(model_s);
        vm2_core::routing::vendors::project_probe(&mut cfg, p);
        let now = self.now() as f64;
        let pc = platform_cfg(&cfg, p);
        let global = path(Some(&cfg), &["cache_default", "enabled"]) == Some(&Value::Bool(true));
        if (pc["enabled"] != true && !global) || cfg["intercept_unofficial"] == false {
            return Decision::pass();
        }
        let hp = gateway_proto::health_probe::HealthProbeConfig::from_routing_json(
            &json!({ "health_probe": cfg }),
        );
        if !gateway_proto::health_probe::is_health_shape(headers, body, &hp, protocol, official) {
            return Decision::pass();
        }
        if !global && !inbound_matches_cache_models(model_s, &cfg) {
            return Decision::pass();
        }
        let g = self.inner.lock();
        let st = &g.states[p];
        let target = self
            .find_model_snapshot(&policy, p, st, trim(model_s), &cfg, now)
            .cloned();
        drop(g);
        let live = target
            .as_ref()
            .is_some_and(|t| snapshot_valid(Some(t), &cfg, now, p) && has_cached_message(Some(t)));
        let prefer = path(Some(&cfg), &["cache_default", "prefer_live_snapshot"])
            != Some(&Value::Bool(false));
        if live && prefer {
            let explicit_pong = pong_instruction(&hp, body);
            let pong = trim(
                &path(Some(&cfg), &["cache_default", "pong_text"])
                    .map(|v| string(Some(v)))
                    .unwrap_or_else(|| "pong".into()),
            )
            .to_lowercase();
            if explicit_pong
                && trim(&str_or_empty(target.as_ref().and_then(|t| t.get("text")))).to_lowercase()
                    != pong
            {
                return Decision {
                    action: "cache",
                    via: Some(HEALTH_VIA_CACHE),
                    source: Some("default"),
                    snapshot: target,
                    want_pong: true,
                };
            }
            return Decision {
                action: "cache",
                via: Some(HEALTH_VIA_CACHE),
                source: Some("snapshot"),
                snapshot: target,
                want_pong: false,
            };
        }
        if global {
            return Decision {
                action: "cache",
                via: Some(HEALTH_VIA_CACHE),
                source: Some("default"),
                snapshot: None,
                want_pong: false,
            };
        }
        if cfg["fail_closed"] == false {
            return Decision::pass();
        }
        if target.as_ref().and_then(|t| t.get("error")) == Some(&json!("no_schedulable_credential"))
        {
            if p == "google" {
                return Decision::pass();
            }
            let live_targets = select_targets_for_model(
                &policy,
                &self.world.list_targets(),
                &cfg,
                p,
                trim(model_s),
                now,
                self.world.fable_requires_max(),
            );
            if !live_targets.is_empty() {
                return Decision::pass();
            }
            return Decision {
                action: "fail",
                via: Some(HEALTH_VIA_UNAVAILABLE),
                source: None,
                snapshot: target,
                want_pong: false,
            };
        }
        Decision::pass()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub action: &'static str,
    pub via: Option<&'static str>,
    pub source: Option<&'static str>,
    pub snapshot: Option<Value>,
    pub want_pong: bool,
}

impl Decision {
    fn pass() -> Self {
        Self {
            action: "pass",
            via: None,
            source: None,
            snapshot: None,
            want_pong: false,
        }
    }
}

fn pong_instruction(hp: &gateway_proto::health_probe::HealthProbeConfig, body: &Value) -> bool {
    let text = first_user_text(body);
    gateway_proto::health_probe::analyze_probe_prompt(&text, &hp.match_cfg)
        .explicit_pong_instruction
}

fn first_user_text(body: &Value) -> String {
    let Some(Value::Array(msgs)) = body.get("messages") else {
        return String::new();
    };
    let Some(m) = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return String::new();
    };
    match m.get("content") {
        Some(Value::String(s)) => trim(s).to_owned(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned(),
        _ => String::new(),
    }
}

fn inbound_matches_cache_models(model: &str, cfg: &Value) -> bool {
    let list = cfg
        .get("cache_models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list.is_empty() {
        return true;
    }
    let norm = |s: &str| {
        s.to_lowercase()
            .split('[')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let inbound = norm(model);
    if inbound.is_empty() {
        return false;
    }
    list.iter().any(|id| {
        let n = norm(&string(Some(id)));
        inbound == n || inbound.starts_with(&n) || n.starts_with(&inbound)
    })
}

pub fn health_platform(model: &str) -> &'static str {
    if gateway_proto::health_probe::is_gemini_series_id(model) {
        return "google";
    }
    let raw = trim(model);
    let id = bare_model_id(raw).to_lowercase();
    if !raw.is_empty() && is_gpt_series_id(&id) {
        return "openai";
    }
    "anthropic"
}

impl vm2_slotjobs::misc::HealthProbePort for HealthProbeMonitor {
    fn probe<'a>(&'a self, p: vm2_slotjobs::misc::ProbePlatform) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let name = match p {
                vm2_slotjobs::misc::ProbePlatform::Anthropic => "anthropic",
                vm2_slotjobs::misc::ProbePlatform::OpenAi => "openai",
                vm2_slotjobs::misc::ProbePlatform::Google => "google",
            };
            let _ = self.run_platform_probe(name, "", false).await;
        })
    }
    fn schedule(&self, p: vm2_slotjobs::misc::ProbePlatform) -> Option<Option<i64>> {
        Some(match p {
            vm2_slotjobs::misc::ProbePlatform::Anthropic => {
                HealthProbeMonitor::schedule(self, "anthropic")
            }
            vm2_slotjobs::misc::ProbePlatform::OpenAi => {
                HealthProbeMonitor::schedule(self, "openai")
            }
            vm2_slotjobs::misc::ProbePlatform::Google => {
                HealthProbeMonitor::schedule(self, "google")
            }
        })
    }
    fn take_kick(&self, p: vm2_slotjobs::misc::ProbePlatform) -> bool {
        HealthProbeMonitor::take_kick(
            self,
            match p {
                vm2_slotjobs::misc::ProbePlatform::Anthropic => "anthropic",
                vm2_slotjobs::misc::ProbePlatform::OpenAi => "openai",
                vm2_slotjobs::misc::ProbePlatform::Google => "google",
            },
        )
    }
    fn run_on_start(&self, p: vm2_slotjobs::misc::ProbePlatform) -> Option<bool> {
        Some(self.config()[p.name()]["run_on_start"] != false)
    }
}

#[cfg(test)]
mod openai_health_probe_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vm2_slotjobs::misc::{HealthProbePort, ProbePlatform};

    struct MockOpenAiWorld {
        policy: Arc<ModelPolicy>,
        targets: Vec<Value>,
        gpt_models: Vec<Value>,
        calls: Arc<AtomicUsize>,
    }

    impl HealthWorld for MockOpenAiWorld {
        fn list_targets(&self) -> Vec<Value> {
            self.targets.clone()
        }

        fn run_chat<'a>(
            &'a self,
            vm: &'a Value,
            real: &'a Value,
        ) -> BoxFut<'a, Result<Value, String>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let model = real["model"].as_str().unwrap_or("");
                let vm_id = vm["id"].as_str().unwrap_or("");
                Ok(json!({
                    "ok": true,
                    "status": 200,
                    "vm_id": vm_id,
                    "model": model,
                    "text": "pong",
                    "body": {
                        "id": format!("resp_{model}"),
                        "model": model,
                        "content": [{ "type": "text", "text": "pong" }],
                    }
                }))
            })
        }

        fn policy(&self) -> Arc<ModelPolicy> {
            self.policy.clone()
        }

        fn gpt_models(&self) -> Vec<Value> {
            self.gpt_models.clone()
        }
    }

    mod cases;
}
