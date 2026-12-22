//! The Claude model policy document (protocol/model-policy.mjs).
//!
//! Ports `seedDefaultPolicy` (:155, the embedded `claude_seed.json` dumped from Node), `entry`
//! (:127), `deepMergeEntry` (:466), `normalizePolicy` (:483), `familyOfModelId` (:582),
//! `heuristicCapabilities` (:593), `loadModelPolicy` (:609) with `persistOpus55Model` (:630) /
//! `persistHaiku55Model` (:660), `saveModelPolicy` (:701), `resetModelPolicy` (:715),
//! `listPolicyModels` (:1144), `syncWorkerModelsIntoPolicy` (:1156) and
//! context-1m.mjs `normalizeContext1mWhitelist` / `shouldPassContext1m`.
//!
//! Every function is pure over `serde_json::Value` (insertion-ordered maps = JS object order);
//! persistence is the caller's ([`crate::store`]).

use serde_json::{Map, Value, json};
use vm2_sched_helpers::dataplane::catalog::{
    CLAUDE_56_IDS, DOTTED_IDS, canonical_worker_id, is_catalog_model_id,
};
use vm2_sched_helpers::dataplane::model_policy::{
    heuristic_capabilities, match_context_1m_pattern,
};

use crate::js::{is_obj, locale_cmp, obj, sort_key, truthy};

pub const SETTINGS_KEY: &str = "model_policy";
const CONTEXT_1M: &str = "context-1m-2025-08-07";
const FABLE_51_ID: &str = "claude-fable-5-1";
const FABLE_51_LEGACY_ID: &str = "claude-fable-5.1";
const OPUS_55_ID: &str = "claude-opus-5-5";
const OPUS_55_LEGACY_ID: &str = "claude-opus-5.5";
const HAIKU_55_ID: &str = "claude-haiku-5-5";
const ADAPTIVE_OPTIONAL_IDS: [&str; 4] = [
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-sonnet-5",
    "claude-opus-5",
];
const DEFAULT_CONTEXT_1M_WHITELIST: [&str; 2] = ["claude-sonnet-5", "claude-sonnet-5-*"];

const SEED: &str = include_str!("claude_seed.json");

/// `seedDefaultPolicy()` stamped `now_iso`.
pub fn seed(now_iso: &str) -> Value {
    let mut doc: Value = serde_json::from_str(SEED).expect("claude seed json");
    doc["updated_at"] = json!(now_iso);
    doc
}

/// `entry(partial)` (model-policy.mjs:127).
fn entry(p: &Value) -> Value {
    let g = |k: &str| p.get(k);
    let betas = g("betas");
    let params = g("params");
    let bp = |k: &str| betas.and_then(|b| b.get(k));
    let pp = |k: &str| params.and_then(|b| b.get(k));
    let or_truthy =
        |v: Option<&Value>, d: Value| v.filter(|x| truthy(Some(x))).cloned().unwrap_or(d);
    let nullish_or = |v: Option<&Value>, d: Value| v.filter(|x| !x.is_null()).cloned().unwrap_or(d);
    let mut b = Map::new();
    b.insert(
        "required".into(),
        or_truthy(
            bp("required"),
            json!(["oauth-2025-04-20", "interleaved-thinking-2025-05-14"]),
        ),
    );
    b.insert("drop".into(), or_truthy(bp("drop"), json!([CONTEXT_1M])));
    b.insert(
        "allow_client".into(),
        json!(bp("allow_client") != Some(&Value::Bool(false))),
    );
    if let Some(Value::Bool(x)) = bp("pass_context_1m") {
        b.insert("pass_context_1m".into(), json!(x));
    }
    let mut pr = Map::new();
    pr.insert(
        "max_tokens_default".into(),
        nullish_or(pp("max_tokens_default"), json!(16384)),
    );
    pr.insert(
        "max_tokens_cap".into(),
        nullish_or(pp("max_tokens_cap"), json!(64000)),
    );
    pr.insert(
        "thinking_fallback_budget".into(),
        nullish_or(pp("thinking_fallback_budget"), json!(4096)),
    );
    pr.insert(
        "on_adaptive".into(),
        or_truthy(pp("on_adaptive"), json!("passthrough")),
    );
    pr.insert(
        "on_enabled".into(),
        or_truthy(pp("on_enabled"), json!("passthrough")),
    );
    if let Some(e) = pp("default_effort").filter(|v| truthy(Some(v))) {
        pr.insert("default_effort".into(), e.clone());
    }
    let caps = match g("capabilities") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        // `{ ...undefined }` / `{ ...'str' }` → `{}` / index keys; only objects occur.
        _ => json!({}),
    };
    let display = g("display_name")
        .filter(|v| truthy(Some(v)))
        .or_else(|| g("id").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or(json!(""));
    json!({
        "enabled": true,
        "display_name": display,
        "family": or_truthy(g("family"), json!("other")),
        "sort": nullish_or(g("sort"), json!(100)),
        "capabilities": caps,
        "betas": Value::Object(b),
        "params": Value::Object(pr),
        "aliases": or_truthy(g("aliases"), json!([])),
    })
}

/// `{ ...a, ...b }` over objects (non-objects spread nothing).
fn spread(a: Option<&Value>, b: Option<&Value>) -> Map<String, Value> {
    let mut out = obj(a);
    for (k, v) in obj(b) {
        out.insert(k, v);
    }
    out
}

/// `deepMergeEntry(base, patch)`.
pub fn deep_merge_entry(base: &Value, patch: Option<&Value>) -> Value {
    let Some(patch) = patch.filter(|p| is_obj(p)) else {
        return base.clone();
    };
    let mut out = spread(Some(base), Some(patch));
    if truthy(patch.get("capabilities")) {
        out.insert(
            "capabilities".into(),
            Value::Object(spread(base.get("capabilities"), patch.get("capabilities"))),
        );
    }
    if truthy(patch.get("betas")) {
        let pb = patch.get("betas");
        let bb = base.get("betas");
        let mut m = spread(bb, pb);
        let nn = |v: Option<&Value>| v.filter(|x| !x.is_null()).cloned();
        m.insert(
            "required".into(),
            nn(pb.and_then(|x| x.get("required")))
                .or_else(|| bb.and_then(|x| x.get("required")).cloned())
                .unwrap_or(Value::Null),
        );
        m.insert(
            "drop".into(),
            nn(pb.and_then(|x| x.get("drop")))
                .or_else(|| bb.and_then(|x| x.get("drop")).cloned())
                .unwrap_or(Value::Null),
        );
        // `undefined` values are dropped by JSON.stringify: mirror by removing missing ones.
        if bb.and_then(|x| x.get("required")).is_none()
            && nn(pb.and_then(|x| x.get("required"))).is_none()
        {
            m.shift_remove("required");
        }
        if bb.and_then(|x| x.get("drop")).is_none() && nn(pb.and_then(|x| x.get("drop"))).is_none()
        {
            m.shift_remove("drop");
        }
        out.insert("betas".into(), Value::Object(m));
    }
    if truthy(patch.get("params")) {
        out.insert(
            "params".into(),
            Value::Object(spread(base.get("params"), patch.get("params"))),
        );
    }
    if truthy(patch.get("aliases")) {
        out.insert("aliases".into(), patch["aliases"].clone());
    }
    Value::Object(out)
}

/// `familyOfModelId(id)`.
pub fn family_of_model_id(id: &str) -> &'static str {
    let s = id.to_lowercase();
    if s.starts_with("gpt-") || s.starts_with("codex-") {
        return "codex";
    }
    for f in ["haiku", "opus", "fable", "mythos", "sonnet"] {
        if s.contains(f) {
            return f;
        }
    }
    "other"
}

/// The `heuristicCapabilities` shape of model-policy.mjs (CAP_46 for `claude-*-4-6` and the
/// fallthrough); the data plane's port covers every branch.
fn heuristic_caps(id: &str) -> Value {
    heuristic_capabilities(id)
}

/// `normalizeContext1mWhitelist(raw, fallback)`.
fn normalize_whitelist(raw: Option<&Value>, fallback: &[&str]) -> Value {
    let Some(Value::Array(a)) = raw else {
        return json!(fallback);
    };
    let mut out: Vec<String> = Vec::new();
    for v in a {
        let s = if truthy(Some(v)) {
            vm2_core::jscompat_local::value::to_js_string(Some(v))
        } else {
            String::new()
        };
        let s = vm2_core::jscompat_local::string::js_trim(&s).to_owned();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    json!(out)
}

/// `shouldPassContext1m(model, whitelist)`.
fn should_pass_context_1m(model: &str, whitelist: &Value) -> bool {
    let pats = normalize_whitelist(Some(whitelist), &DEFAULT_CONTEXT_1M_WHITELIST);
    pats.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|p| match_context_1m_pattern(p, model))
}

fn alias_list(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// `[...new Set([...])]` over JSON values (SameValueZero on primitives).
fn uniq(vals: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for v in vals {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// `/v1/models` reads raw settings, including custom catalogs that omit older defaults.
pub fn include_claude_56_models(setting: &mut Value) {
    let Some(models) = setting.get_mut("models").and_then(Value::as_object_mut) else {
        return;
    };
    let defaults = seed("");
    for (id, dotted) in CLAUDE_56_IDS {
        let base = deep_merge_entry(&defaults["models"][id], models.remove(dotted).as_ref());
        let merged = deep_merge_entry(&base, models.get(id));
        models.insert(id.into(), merged);
    }
}

/// `normalizePolicy(raw)` stamped `now_iso` where Node calls `new Date()`.
pub fn normalize(raw: &Value, now_iso: &str) -> Value {
    let seed = seed(now_iso);
    if !is_obj(raw) {
        return seed;
    }
    let mut models = obj(seed.get("models"));
    let raw_models = raw.get("models").filter(|m| is_obj(m));
    if let Some(rm) = raw_models {
        let rmo = obj(Some(rm));
        for (id, dotted) in DOTTED_IDS {
            let merged = deep_merge_entry(&models[id], rmo.get(dotted));
            models.insert(id.into(), merged);
        }
        for (id, cfg) in crate::js::entries(&rmo) {
            if id.is_empty() || canonical_worker_id(&id) != id {
                continue;
            }
            let base = match models.get(id.as_str()) {
                Some(b) if truthy(Some(b)) => b.clone(),
                _ => {
                    let fam = if id.contains("haiku") {
                        "haiku"
                    } else if id.contains("opus") {
                        "opus"
                    } else if id.contains("fable") {
                        "fable"
                    } else if id.contains("mythos") {
                        "mythos"
                    } else {
                        "sonnet"
                    };
                    entry(&json!({
                        "id": id, "display_name": id, "family": fam,
                        "capabilities": heuristic_caps(&id), "params": {},
                    }))
                }
            };
            models.insert(id.clone(), deep_merge_entry(&base, Some(&cfg)));
        }
    }
    let raw_alias = |id: &str| {
        raw_models
            .and_then(|m| m.get(id))
            .and_then(|e| e.get("aliases"))
    };
    for (id, legacy) in DOTTED_IDS {
        let mut all = vec![json!(legacy)];
        all.extend(alias_list(raw_alias(legacy)));
        all.extend(alias_list(raw_alias(id)));
        if let Some(Value::Object(m)) = models.get_mut(id) {
            m.insert("aliases".into(), Value::Array(uniq(all)));
            if m.contains_key("id") {
                m.insert("id".into(), json!(id));
            }
        }
    }
    let seed_wl = seed["defaults"]["context_1m_whitelist"].clone();
    let ids: Vec<String> = models.keys().cloned().collect();
    for id in ids {
        let Some(Value::Object(cfg)) = models.get_mut(&id) else {
            continue;
        };
        if cfg.get("params").and_then(|p| p.get("on_enabled"))
            == Some(&json!("convert_to_adaptive"))
            && id != OPUS_55_ID
            && !CLAUDE_56_IDS.iter().any(|(model, _)| *model == id)
        {
            let mut p = obj(cfg.get("params"));
            p.insert("on_enabled".into(), json!("passthrough"));
            cfg.insert("params".into(), Value::Object(p));
        }
        if ADAPTIVE_OPTIONAL_IDS.contains(&id.as_str()) {
            let mut c = obj(cfg.get("capabilities"));
            c.insert("thinking_mode".into(), json!("adaptive_or_enabled"));
            c.insert("supports_adaptive".into(), json!(true));
            c.insert("requires_adaptive".into(), json!(false));
            cfg.insert("capabilities".into(), Value::Object(c));
        }
        let pass = cfg.get("betas").and_then(|b| b.get("pass_context_1m"));
        if !matches!(pass, Some(Value::Bool(_))) {
            let seeded = seed["models"]
                .get(&id)
                .and_then(|m| m.get("betas"))
                .and_then(|b| b.get("pass_context_1m"));
            let v = match seeded {
                Some(Value::Bool(b)) => *b,
                _ => should_pass_context_1m(&id, &seed_wl),
            };
            let mut b = obj(cfg.get("betas"));
            b.insert("pass_context_1m".into(), json!(v));
            cfg.insert("betas".into(), Value::Object(b));
        }
    }
    let raw_defaults = raw.get("defaults").filter(|d| is_obj(d));
    let has_wl = raw_defaults.is_some_and(|d| d.get("context_1m_whitelist").is_some());
    let mut aliases = spread(
        seed.get("aliases"),
        raw.get("aliases").filter(|v| truthy(Some(v))),
    );
    let keys: Vec<String> = aliases.keys().cloned().collect();
    for k in keys {
        let t = vm2_core::jscompat_local::value::to_js_string(aliases.get(&k));
        let n = vm2_core::jscompat_local::string::js_trim(&t).to_lowercase();
        let target = canonical_worker_id(&n);
        if target != n {
            aliases.insert(k, json!(target));
        }
    }
    aliases.insert(FABLE_51_LEGACY_ID.into(), json!(FABLE_51_ID));
    aliases.insert(OPUS_55_LEGACY_ID.into(), json!(OPUS_55_ID));
    let mut defaults = spread(seed.get("defaults"), raw_defaults);
    defaults.insert(
        "context_1m_whitelist".into(),
        if has_wl {
            normalize_whitelist(
                raw_defaults.and_then(|d| d.get("context_1m_whitelist")),
                &[],
            )
        } else {
            seed_wl.clone()
        },
    );
    let version = {
        let n = vm2_core::jscompat_local::value::to_number(raw.get("version"));
        if n.is_nan() || n == 0.0 {
            json!(1)
        } else {
            vm2_core::jscompat_local::json::num(n)
        }
    };
    let or_t = |k: &str, d: Value| raw.get(k).filter(|v| truthy(Some(v))).cloned().unwrap_or(d);
    json!({
        "version": version,
        "updated_at": or_t("updated_at", json!(now_iso)),
        "source": or_t("source", json!("panel")),
        "defaults": Value::Object(defaults),
        "models": Value::Object(models),
        "aliases": Value::Object(aliases),
        "catalog_mode": or_t("catalog_mode", seed["catalog_mode"].clone()),
    })
}

/// `persistOpus55Model(repo, stored)` → `(next, dirty)`.
fn persist_opus55(stored: &Value, now_iso: &str) -> (Value, bool) {
    if !is_obj(stored) {
        return (stored.clone(), false);
    }
    let seed = seed(now_iso);
    let mut models = if is_obj(stored.get("models").unwrap_or(&Value::Null)) {
        obj(stored.get("models"))
    } else {
        Map::new()
    };
    let mut dirty = false;
    if truthy(models.get(OPUS_55_LEGACY_ID)) {
        let from_legacy =
            deep_merge_entry(&seed["models"][OPUS_55_ID], models.get(OPUS_55_LEGACY_ID));
        let merged = deep_merge_entry(&from_legacy, models.get(OPUS_55_ID));
        models.insert(OPUS_55_ID.into(), merged);
        models.shift_remove(OPUS_55_LEGACY_ID);
        dirty = true;
    } else if !truthy(models.get(OPUS_55_ID)) {
        models.insert(OPUS_55_ID.into(), seed["models"][OPUS_55_ID].clone());
        dirty = true;
    }
    let mut aliases = if truthy(stored.get("aliases")) {
        obj(stored.get("aliases"))
    } else {
        Map::new()
    };
    if aliases.get(OPUS_55_LEGACY_ID) != Some(&json!(OPUS_55_ID)) {
        aliases.insert(OPUS_55_LEGACY_ID.into(), json!(OPUS_55_ID));
        dirty = true;
    }
    if !dirty {
        return (stored.clone(), false);
    }
    let mut next = obj(Some(stored));
    next.insert("models".into(), Value::Object(models));
    next.insert("aliases".into(), Value::Object(aliases));
    (Value::Object(next), true)
}

/// `persistHaiku55Model(repo, stored)` → `(next, dirty)`.
fn persist_haiku55(stored: &Value, now_iso: &str) -> (Value, bool) {
    if !is_obj(stored) {
        return (stored.clone(), false);
    }
    let seed = seed(now_iso);
    let desired = seed["models"][HAIKU_55_ID].clone();
    let mut models = if is_obj(stored.get("models").unwrap_or(&Value::Null)) {
        obj(stored.get("models"))
    } else {
        Map::new()
    };
    let current = models.get(HAIKU_55_ID).cloned();
    let mut dirty = false;
    match current.filter(|c| truthy(Some(c))) {
        None => {
            models.insert(HAIKU_55_ID.into(), desired);
            dirty = true;
        }
        Some(cur) => {
            let n = |p: &str| vm2_core::jscompat_local::value::to_number(cur.pointer(p));
            if n("/capabilities/context_window") == 1_000_000.0
                && n("/params/max_tokens_default") == 128_000.0
                && n("/params/max_tokens_cap") == 128_000.0
            {
                let patch = json!({
                    "capabilities": { "context_window": desired["capabilities"]["context_window"] },
                    "params": {
                        "max_tokens_default": desired["params"]["max_tokens_default"],
                        "max_tokens_cap": desired["params"]["max_tokens_cap"],
                    },
                });
                models.insert(HAIKU_55_ID.into(), deep_merge_entry(&cur, Some(&patch)));
                dirty = true;
            }
        }
    }
    if !dirty {
        return (stored.clone(), false);
    }
    let mut next = obj(Some(stored));
    next.insert("models".into(), Value::Object(models));
    (Value::Object(next), true)
}

/// What `loadModelPolicy({ force })` does with the stored row: `(policy, rows to write in order)`.
pub fn load(stored: Option<&Value>, now_iso: &str) -> (Value, Vec<Value>) {
    match stored.filter(|v| truthy(Some(v))) {
        Some(s) => {
            let mut writes = Vec::new();
            let (a, d1) = persist_opus55(s, now_iso);
            if d1 {
                writes.push(a.clone());
            }
            let (b, d2) = persist_haiku55(&a, now_iso);
            if d2 {
                writes.push(b.clone());
            }
            let mut p = normalize(&b, now_iso);
            if !truthy(p.get("source")) {
                p["source"] = json!("settings");
            }
            (p, writes)
        }
        None => {
            let p = seed(now_iso);
            (p.clone(), vec![p])
        }
    }
}

/// `saveModelPolicy(next)`.
pub fn save(next: &Value, now_iso: &str) -> Value {
    let mut p = normalize(next, now_iso);
    p["updated_at"] = json!(now_iso);
    p["source"] = json!("panel");
    p
}

/// `listPolicyModels()`.
pub fn list_models(policy: &Value) -> Value {
    let mut rows: Vec<Value> = obj(policy.get("models"))
        .into_iter()
        .map(|(id, cfg)| {
            let mut m = Map::new();
            m.insert("id".into(), json!(id));
            for (k, v) in obj(Some(&cfg)) {
                m.insert(k, v);
            }
            Value::Object(m)
        })
        .collect();
    rows.sort_by(|a, b| {
        sort_key(a.get("sort"), 100.0)
            .partial_cmp(&sort_key(b.get("sort"), 100.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                locale_cmp(
                    a["id"].as_str().unwrap_or(""),
                    b["id"].as_str().unwrap_or(""),
                )
            })
    });
    Value::Array(rows)
}

/// `syncWorkerModelsIntoPolicy(workerIds, { displayNameOf })` → `(policy, added)`; the caller
/// persists when `added` is not empty.
pub fn sync_worker_ids(
    policy: &Value,
    worker_ids: &[String],
    display_name_of: &dyn Fn(&str) -> Option<String>,
    now_iso: &str,
) -> (Value, Vec<String>) {
    let mut p = policy.clone();
    let enabled = p.get("catalog_mode") == Some(&json!("worker_only"));
    let mut added: Vec<String> = Vec::new();
    for wid in worker_ids {
        let id = canonical_worker_id(wid).to_owned();
        if id.is_empty() || !is_catalog_model_id(&id) {
            continue;
        }
        if id.to_lowercase().starts_with("gpt") {
            continue;
        }
        if truthy(p.get("models").and_then(|m| m.get(&id))) {
            continue;
        }
        let family = family_of_model_id(&id);
        let caps = heuristic_caps(&id);
        let adaptive = caps.get("supports_adaptive") == Some(&json!(true));
        let codex = family == "codex";
        let partial = json!({
            "id": id,
            "display_name": display_name_of(&id).filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone()),
            "family": family,
            "capabilities": caps,
            "betas": if codex { json!({ "required": [], "drop": [CONTEXT_1M], "pass_context_1m": false }) } else { Value::Null },
            "params": if codex {
                json!({ "max_tokens_default": 16384, "max_tokens_cap": 128000, "on_adaptive": "passthrough", "on_enabled": "passthrough" })
            } else {
                json!({ "on_adaptive": if adaptive { "passthrough" } else { "convert_to_enabled" }, "on_enabled": "passthrough" })
            },
        });
        let mut e = entry(&partial);
        e["enabled"] = json!(enabled);
        if !is_obj(p.get("models").unwrap_or(&Value::Null)) {
            p["models"] = json!({});
        }
        p["models"][&id] = e;
        added.push(id);
    }
    if !added.is_empty() {
        p["updated_at"] = json!(now_iso);
        p["source"] = json!("worker_merge");
    }
    (p, added)
}

#[test]
fn claude_56_defaults_merge_manual_policy_without_duplicates() {
    let defaults = seed("");
    let dataplane = vm2_sched_helpers::dataplane::model_policy::ModelPolicy::seed_default("");
    assert_eq!(dataplane.doc(), &defaults);
    assert_eq!(defaults["aliases"]["opus"], "claude-opus-5");
    assert_eq!(defaults["aliases"]["sonnet"], "claude-sonnet-5-5");
    for (id, dotted) in CLAUDE_56_IDS {
        let model = &defaults["models"][id];
        assert_eq!(model["enabled"], true);
        assert_eq!(model["capabilities"]["context_window"], 1_000_000);
        assert_eq!(model["capabilities"]["requires_adaptive"], true);
        assert_ne!(model["capabilities"]["supports_between_tools"], true);
        assert_eq!(model["params"]["max_tokens_cap"], 128_000);
        assert_eq!(model["params"]["default_effort"], "medium");
        assert_eq!(dataplane.resolve_id(dotted).as_deref(), Some(id));

        let mut stored = json!({"models": {
            (dotted): {"id": dotted, "aliases": ["custom"], "params": {"max_tokens_default": 8192}},
            (id): {"enabled": false, "display_name": "Manual", "params": {"default_effort": "low"}}
        }});
        let (policy, _) = load(Some(&stored), "now");
        assert_eq!(policy["models"][id]["aliases"], json!([dotted, "custom"]));
        assert_eq!(normalize(&policy, "now"), policy);
        include_claude_56_models(&mut stored);
        for doc in [&policy, &stored] {
            assert!(doc["models"].get(dotted).is_none());
            let manual = &doc["models"][id];
            assert_eq!(manual["display_name"], "Manual");
            assert_eq!(manual["enabled"], false);
            assert_eq!(manual["params"]["default_effort"], "low");
            assert_eq!(manual["params"]["max_tokens_default"], 8192);
            for (other, _) in CLAUDE_56_IDS {
                assert!(doc["models"].get(other).is_some());
            }
        }
    }
}
