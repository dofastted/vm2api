//! The Gemini / Antigravity model policy document (protocol/gemini-model-policy.mjs).
//!
//! Ports `seedGeminiPolicy` (:559, the embedded `gemini_seed.json` dumped from Node), `entry`
//! (:494), `policyModelProviderOf` (:442), `defaultCapabilitiesForPolicyModel` (:452),
//! `cleanAliases` (:427), `stripStaleNestedCaps` (:748), `normalizeEffortOverrides` (:754),
//! `normalizeStoredModels` (:768), `migratePreferredDefaults` (:871), `loadGeminiModelPolicy`
//! (:896), `saveGeminiModelPolicy` (:1002), `resetGeminiModelPolicy` (:1129),
//! `listGeminiPolicyModels` (:1136), `getGeminiPolicyCatalogIds` (:1154),
//! `isDefaultSupportedGeminiModel` (:369), `isSyncableGeminiCatalogId` (:382),
//! `syncGeminiIdsIntoPolicy` (:1467). The id helpers are vm2-gemini's ports.

use crate::gemini_policy::catalog::{collapse_antigravity_models, is_gemini_catalog_model_enabled};
use crate::gemini_policy::jsre::LazyJsRegex;
use crate::gemini_policy::model_ids::{
    abstract_google_model_id, bare_model_id, is_antigravity_claude_base, is_blocked_upstream_id,
    is_gemini_series_id, is_google_gemini_base, normalize_gemini_effort_token, sort_efforts,
    strip_antigravity_prefix,
};
use crate::gemini_policy::policy::{
    ModelPolicy, abstract_claude_base, canonical_gemini_policy_id, is_antigravity_third_party_id,
    preferred_default_effort, supports_gemini_model_thinking,
};
use crate::js_re;
use serde_json::{Map, Value, json};

use crate::js::{entries, is_obj, locale_cmp, num, obj, sort_key, truthy};

pub const SETTINGS_KEY: &str = "gemini_model_policy";
pub const SEED_VERSION: i64 = 7;
const DEFAULT_EFFORT: &str = "medium";
const EFFORT_VALUES: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Seed v6 models that were retired/broken (404/502) in seed v7, paired with their v6 display names
/// so the v6→v7 migration only removes untouched default rows and preserves any admin edits.
const V6_DEPRECATED_ROWS: [(&str, &str); 9] = [
    ("gemini-4-argon", "Gemini 4 Argon"),
    ("gemini-3.8-flash", "Gemini 3.8 Flash"),
    ("gemini-3.7-flash", "Gemini 3.7 Flash"),
    ("gemini-3.6-flash", "Gemini 3.6 Flash"),
    ("gemini-3.1-pro", "Gemini 3.1 Pro"),
    ("anti-claude-opus-4-6", "Claude Opus 4.6"),
    ("anti-claude-sonnet-4-6", "Claude Sonnet 4.6"),
    ("anti-claude-haiku-4-5", "Claude Haiku 4.5"),
    ("ag-gpt-oss-120b-medium", "GPT-OSS 120B (Medium)"),
];

/// Models that were enabled by default in seed v6 and remain enabled in seed v7.
const V6_RETAINED_ENABLED_IDS: [&str; 5] = [
    "gemini-4-neon",
    "gemini-helium",
    "gemini-4-hydrogen",
    "gemini-4-carbon",
    "gemini-3.1-flash-image",
];

/// Models that were disabled by default in seed v6.
const V6_DEFAULT_DISABLED_IDS: [&str; 4] = [
    "gemini-nano-banana-3",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

/// Newly added active models in seed v7 (did not exist in seed v6).
const V7_NEW_SEED_IDS: [&str; 7] = [
    "gemini-pro-orchestrator",
    "gemini-pro-orchestrator-neon",
    "gemini-3-flash",
    "gemini-3.1-flash-lite",
    "gemini-3.5-flash-lite",
    "anti-claude-opus-5-5",
    "anti-claude-sonnet-5-5",
];

static NON_CHAT_RE: LazyJsRegex = js_re!(
    r"(?:^|[-_])(embedding|aqa|tts|live|audio|robotics|computer-use|imagen|veo)(?:$|[-_])",
    "i"
);
static DEFAULT_4_RE: LazyJsRegex = js_re!(
    r"^gemini-4-(?:neon|hydrogen|carbon)(?:-(?:low|medium|high|xhigh))?$",
    "i"
);
static DEFAULT_HELIUM_RE: LazyJsRegex = js_re!(
    r"^gemini-(?:4-)?helium(?:-(?:minimal|low|medium|high|xhigh))?$",
    "i"
);
static DEFAULT_ORCHESTRATOR_RE: LazyJsRegex = js_re!(
    r"^gemini-pro-orchestrator(?:-neon)?(?:-(?:low|medium|high|xhigh))?$",
    "i"
);
static DEFAULT_3_FLASH_RE: LazyJsRegex = js_re!(
    r"^gemini-3(?:-flash(?:-preview)?|\.1-flash-lite(?:-preview)?|\.5-flash-lite)(?:-(?:minimal|low|medium|high))?$",
    "i"
);
static AG_CLAUDE_RE: LazyJsRegex = js_re!(
    r"^anti-claude-(?:opus|sonnet)-5[-.]5(?:-thinking)?(?:-(?:minimal|low|medium|high|xhigh|extra-high|extra_high|max))?$",
    "i"
);
static MODELS_PREFIX_RE: LazyJsRegex = js_re!(r"^(?:publishers\/[^/]+\/)?models\/", "i");
static OPENAI_CORE_RE: LazyJsRegex = js_re!(r"^(?:gpt-|chatgpt-|codex-|o[1-9](?:-|$))", "");
static HAIKU_RE: LazyJsRegex = js_re!(r"haiku", "i");
static OPUS_RE: LazyJsRegex = js_re!(r"opus", "i");
static CLAUDE_46_RE: LazyJsRegex = js_re!(r"^claude-(?:sonnet|opus)-(?:4-[6-9]|[5-9])", "i");
static OPUS_45_RE: LazyJsRegex = js_re!(r"^claude-opus-4-5", "i");
static TIER_DN_RE: LazyJsRegex = js_re!(r"\s*\((?:Minimal|Low|Medium|High|XHigh|Max)\)\s*$", "i");

const SEED: &str = include_str!("gemini_seed.json");

/// `seedGeminiPolicy()` stamped `now_iso`.
pub fn seed(now_iso: &str) -> Value {
    let mut doc: Value = serde_json::from_str(SEED).expect("gemini seed json");
    doc["updated_at"] = json!(now_iso);
    doc
}

fn lowest_effort(tiers: &[&str]) -> &'static str {
    sort_efforts(tiers).first().copied().unwrap_or("")
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a.iter().map(|x| crate::js::string(Some(x))).collect(),
        _ => Vec::new(),
    }
}

/// `sortEfforts(list || [])` → JSON array.
fn sorted(list: &[String]) -> Vec<&'static str> {
    sort_efforts(list)
}

/// `normalizeGeminiDefaultEffort(value, fallback)`.
fn normalize_default_effort(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(v) => {
            let s = vm2_core::jscompat_local::string::js_trim(&crate::js::string(Some(v)))
                .to_lowercase();
            if s.is_empty() || !EFFORT_VALUES.contains(&s.as_str()) {
                fallback.to_owned()
            } else {
                s
            }
        }
    }
}

/// `policyModelProviderOf(id)`.
pub fn provider_of(id: &str) -> &'static str {
    let lower = vm2_core::jscompat_local::string::js_trim(id).to_lowercase();
    let core = lower.strip_prefix("ag-").unwrap_or(&lower);
    if core.starts_with("claude-") {
        return "anthropic";
    }
    if OPENAI_CORE_RE.test(core) {
        return "openai";
    }
    "google"
}

fn cap_gemini() -> Value {
    json!({
        "context_window": 1_000_000,
        "supports_1m": true,
        "thinking_mode": "level",
        "supports_thinking": true,
        "supports_adaptive": false,
        "requires_adaptive": false,
        "supports_interleaved": false,
        "supports_effort": true,
        "supports_context_management": false,
    })
}

/// `defaultCapabilitiesForPolicyModel(id)`.
fn default_caps(id: &str) -> Value {
    match provider_of(id) {
        "anthropic" => {
            let core = strip_antigravity_prefix(id).to_lowercase();
            let haiku = HAIKU_RE.test(&core);
            let opus = OPUS_RE.test(&core);
            let is46 = !haiku && CLAUDE_46_RE.test(&core);
            let effort = !haiku && (is46 || OPUS_45_RE.test(&core));
            json!({
                "context_window": 200_000,
                "supports_1m": false,
                "thinking_mode": if is46 { "adaptive_or_enabled" } else { "enabled_only" },
                "supports_thinking": true,
                "supports_adaptive": is46,
                "requires_adaptive": false,
                "supports_interleaved": true,
                "supports_effort": effort,
                "supports_context_management": !haiku,
                "supported_efforts": if !effort { json!([]) } else if opus { json!(["low", "medium", "high", "xhigh"]) } else { json!(["low", "medium", "high"]) },
            })
        }
        "openai" => json!({
            "context_window": 131_072,
            "supports_1m": false,
            "thinking_mode": "effort_only",
            "supports_thinking": true,
            "supports_adaptive": false,
            "requires_adaptive": false,
            "supports_interleaved": false,
            "supports_effort": true,
            "supports_context_management": false,
            "supported_efforts": ["low", "medium", "high"],
        }),
        _ => cap_gemini(),
    }
}

/// `cleanAliases(list)`.
fn clean_aliases(v: Option<&Value>) -> Value {
    let Some(Value::Array(a)) = v else {
        return json!([]);
    };
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    for item in a {
        let s = match item {
            Value::String(s) => vm2_core::jscompat_local::string::js_trim(s).to_owned(),
            _ => String::new(),
        };
        if s.is_empty() {
            continue;
        }
        let lower = s.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.push(lower);
        out.push(json!(s));
    }
    Value::Array(out)
}

/// `stripStaleNestedCaps(rawCaps)`.
fn strip_stale(v: Option<&Value>) -> Map<String, Value> {
    let mut m = obj(v);
    m.shift_remove("thinking");
    m.shift_remove("effort");
    m
}

/// `normalizeEffortOverrides(baseRow, tieredRows)`.
fn normalize_effort_overrides(base_row: Option<&Value>, tiered: &[(String, Value)]) -> Value {
    let mut out = Map::new();
    for (raw, row) in entries(&obj(base_row.and_then(|b| b.get("effort_overrides")))) {
        let e = normalize_gemini_effort_token(&raw);
        if !e.is_empty() && is_obj(&row) {
            out.insert(
                e.into(),
                json!({ "enabled": row.get("enabled") != Some(&json!(false)), "aliases": clean_aliases(row.get("aliases")) }),
            );
        }
    }
    for (e, row) in tiered {
        out.insert(
            e.clone(),
            json!({ "enabled": row.get("enabled") != Some(&json!(false)), "aliases": clean_aliases(row.get("aliases")) }),
        );
    }
    Value::Object(out)
}

/// `formatAnthropicParityCapabilities(baseCaps, { supportedEfforts, defaultEffort, thinkingTypes })`.
fn parity(base: &Value, efforts: &[&str], thinking_types: &Value) -> Value {
    let list: Vec<Value> = efforts.iter().map(|e| json!(e)).collect();
    vm2_sched_helpers::dataplane::catalog::format_parity_capabilities(
        base,
        Some(&list),
        Some(thinking_types),
    )
}

/// `entry(id, extra)`.
pub fn entry(id: &str, extra: &Value) -> Value {
    let raw_caps = extra.get("capabilities").filter(|v| is_obj(v));
    let raw_params = extra.get("params").filter(|v| is_obj(v));
    let rp = |k: &str| raw_params.and_then(|p| p.get(k));
    let provider = provider_of(id);
    let mut merged = obj(Some(&default_caps(id)));
    for (k, v) in obj(raw_caps) {
        merged.insert(k, v);
    }
    let supports_thinking = merged.get("supports_thinking") != Some(&json!(false))
        && merged.get("thinking_mode") != Some(&json!("none"))
        && supports_gemini_model_thinking(id);
    let supports_effort = supports_thinking && merged.get("supports_effort") != Some(&json!(false));
    let efforts: Vec<&'static str> = if supports_thinking && supports_effort {
        sorted(&str_list(merged.get("supported_efforts")))
    } else {
        Vec::new()
    };
    let min_effort = if supports_effort {
        lowest_effort(&efforts)
    } else {
        ""
    };
    let default_effort = if !supports_thinking || !supports_effort {
        "off".to_owned()
    } else {
        normalize_default_effort(rp("default_effort"), preferred_default_effort(&efforts))
    };
    let pinned = rp("default_effort_pinned") == Some(&json!(true))
        || extra.get("default_effort_pinned") == Some(&json!(true));
    let n_or = |vals: &[Option<&Value>], d: f64| -> Value {
        let v = vals.iter().copied().flatten().find(|x| !x.is_null());
        let n = num(v);
        if n.is_nan() || n == 0.0 {
            crate::js::number(d)
        } else {
            crate::js::number(n)
        }
    };
    let max_default = n_or(
        &[
            rp("max_tokens_default"),
            rp("default_max_tokens"),
            extra.get("default_max_tokens"),
        ],
        16384.0,
    );
    let max_cap = n_or(
        &[rp("max_tokens_cap"), extra.get("max_tokens_cap")],
        65536.0,
    );
    let mut base = merged.clone();
    base.insert("supports_thinking".into(), json!(supports_thinking));
    base.insert("supports_effort".into(), json!(supports_effort));
    let tm = if supports_thinking {
        merged
            .get("thinking_mode")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(json!("level"))
    } else {
        json!("none")
    };
    base.insert("thinking_mode".into(), tm);
    base.insert("supported_efforts".into(), json!(efforts));
    base.insert("min_effort".into(), json!(min_effort));
    let base = Value::Object(base);
    let tt = match provider {
        "anthropic" => {
            json!({ "adaptive": supports_thinking && base.get("supports_adaptive") == Some(&json!(true)), "enabled": supports_thinking })
        }
        "openai" => json!({ "adaptive": false, "enabled": supports_thinking }),
        _ => json!({ "adaptive": supports_thinking, "enabled": supports_thinking }),
    };
    let capabilities = parity(&base, &efforts, &tt);
    let family = extra
        .get("family")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(match provider {
                "anthropic" => "claude",
                "openai" => "openai",
                _ => "gemini",
            })
        });
    let display = extra
        .get("display_name")
        .filter(|v| truthy(Some(v)))
        .or_else(|| extra.get("label").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or(json!(id));
    let sort = {
        let n = num(extra.get("sort"));
        if n.is_finite() {
            crate::js::number(n)
        } else {
            json!(80)
        }
    };
    let mut params = Map::new();
    params.insert("max_tokens_default".into(), max_default);
    params.insert("max_tokens_cap".into(), max_cap);
    params.insert("default_effort".into(), json!(default_effort));
    if pinned {
        params.insert("default_effort_pinned".into(), json!(true));
    }
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("display_name".into(), display);
    out.insert("family".into(), family);
    out.insert(
        "enabled".into(),
        json!(extra.get("enabled") != Some(&json!(false))),
    );
    if extra.get("enabled_pinned") == Some(&json!(true)) {
        out.insert("enabled_pinned".into(), json!(true));
    }
    out.insert("sort".into(), sort);
    out.insert("capabilities".into(), capabilities);
    out.insert("params".into(), Value::Object(params));
    out.insert("aliases".into(), clean_aliases(extra.get("aliases")));
    out.insert(
        "effort_overrides".into(),
        normalize_effort_overrides(Some(extra), &[]),
    );
    Value::Object(out)
}

/// `isAntigravityPolicyModelId(id)`.
pub fn is_policy_model_id(id: &str) -> bool {
    crate::gemini_policy::catalog::is_antigravity_policy_model_id(id)
}

/// `isDefaultSupportedGeminiModel(modelId)`.
pub fn is_default_supported(model_id: &str) -> bool {
    let bare = bare_model_id(model_id).to_lowercase();
    if bare.is_empty() || is_blocked_upstream_id(&bare) {
        return false;
    }
    if matches!(
        bare.as_str(),
        "gemini-3.1-flash-image" | "nano-banana-2" | "gemini-nano-banana-3" | "nano-banana-3"
    ) {
        return true;
    }
    DEFAULT_4_RE.test(&bare)
        || DEFAULT_HELIUM_RE.test(&bare)
        || DEFAULT_ORCHESTRATOR_RE.test(&bare)
        || DEFAULT_3_FLASH_RE.test(&bare)
        || AG_CLAUDE_RE.test(&bare)
}

/// `isSyncableGeminiCatalogId(id)`.
pub fn is_syncable(id: &str) -> bool {
    let raw = vm2_core::jscompat_local::string::js_trim(id);
    if raw.contains('/') && !MODELS_PREFIX_RE.test(raw) {
        return false;
    }
    let bare = bare_model_id(raw);
    if is_blocked_upstream_id(&bare) || NON_CHAT_RE.test(&bare) {
        return false;
    }
    if is_gemini_series_id(&bare) {
        return true;
    }
    is_antigravity_third_party_id(raw)
}

/// `abstractGeminiModelId(bare, 'google' | 'anthropic')` for a policy key: `(isTiered, effort)`.
fn tier_of(bare: &str) -> Option<(bool, &'static str)> {
    if is_google_gemini_base(bare) {
        let a = abstract_google_model_id(bare);
        Some((a.is_tiered, a.effort))
    } else if is_antigravity_claude_base(bare) {
        let (_, e, t) = abstract_claude_base(strip_antigravity_prefix(bare));
        Some((t, e))
    } else {
        None
    }
}

struct Group {
    id: String,
    base_row: Option<Value>,
    tiered: Vec<(String, Value)>,
    efforts: Vec<String>,
}

/// Group raw policy rows by canonical base id (shared by normalize / save).
fn group_rows(raw: &Map<String, Value>, id_of: &dyn Fn(&str) -> String) -> Vec<Group> {
    let mut groups: Vec<(String, Group)> = Vec::new();
    for (raw_id, row) in entries(raw) {
        if !is_obj(&row) {
            continue;
        }
        let bare = bare_model_id(&raw_id);
        if bare.is_empty() || is_blocked_upstream_id(&raw_id) || is_blocked_upstream_id(&bare) {
            continue;
        }
        let base = canonical_gemini_policy_id(&raw_id);
        if base.is_empty() || !is_policy_model_id(&base) || is_blocked_upstream_id(&base) {
            continue;
        }
        let tier = tier_of(&bare);
        let key = base.to_lowercase();
        let pos = match groups.iter().position(|(k, _)| *k == key) {
            Some(p) => p,
            None => {
                groups.push((
                    key,
                    Group {
                        id: id_of(&base),
                        base_row: None,
                        tiered: Vec::new(),
                        efforts: Vec::new(),
                    },
                ));
                groups.len() - 1
            }
        };
        let g = &mut groups[pos].1;
        match tier {
            Some((true, e)) if !e.is_empty() => {
                g.efforts.push(e.to_owned());
                g.tiered.push((e.to_owned(), row.clone()));
            }
            _ => {
                if g.base_row.is_none() {
                    g.base_row = Some(row.clone());
                }
            }
        }
        if let Some(Value::Array(_)) = row
            .get("capabilities")
            .and_then(|c| c.get("supported_efforts"))
        {
            g.efforts
                .extend(str_list(row.pointer("/capabilities/supported_efforts")));
        }
    }
    groups.into_iter().map(|(_, g)| g).collect()
}

fn spread(parts: &[Option<&Value>]) -> Map<String, Value> {
    let mut m = Map::new();
    for p in parts {
        for (k, v) in obj(*p) {
            m.insert(k, v);
        }
    }
    m
}

/// `normalizeStoredModels(rawModels, { mergeSeed, preserveSavedDefaults })`.
pub fn normalize_stored_models(
    raw: Option<&Value>,
    merge_seed: bool,
    preserve_saved: bool,
    now_iso: &str,
) -> Map<String, Value> {
    let seed_doc = seed(now_iso);
    let seed_models = obj(seed_doc.get("models"));
    let mut out = Map::new();
    if merge_seed {
        for (id, row) in &seed_models {
            out.insert(id.clone(), entry(id, row));
        }
    }
    let Some(raw) = raw.filter(|r| is_obj(r)) else {
        return out;
    };
    let out_snapshot = out.clone();
    let groups = group_rows(&obj(Some(raw)), &|base: &str| {
        out_snapshot
            .get(base)
            .and_then(|r| r.get("id"))
            .or_else(|| seed_models.get(base).and_then(|r| r.get("id")))
            .filter(|v| truthy(Some(v)))
            .map(|v| crate::js::string(Some(v)))
            .unwrap_or_else(|| base.to_owned())
    });
    for g in groups {
        let id = g.id.clone();
        let seed_row = seed_models
            .get(&id)
            .or_else(|| seed_models.get(&id.to_lowercase()))
            .cloned();
        let base = out.get(&id).cloned().or_else(|| seed_row.clone());
        let empty = json!({});
        let primary = g
            .base_row
            .clone()
            .or_else(|| g.tiered.first().map(|(_, r)| r.clone()))
            .unwrap_or(empty);
        let any_enabled = match &g.base_row {
            Some(b) => b.get("enabled") != Some(&json!(false)),
            None => g
                .tiered
                .iter()
                .any(|(_, r)| r.get("enabled") != Some(&json!(false))),
        };
        let mut all_efforts = str_list(
            base.as_ref()
                .and_then(|b| b.pointer("/capabilities/supported_efforts")),
        );
        all_efforts.extend(g.efforts.clone());
        let merged_efforts = sorted(&all_efforts);
        let base_caps = strip_stale(base.as_ref().and_then(|b| b.get("capabilities")));
        let primary_caps = strip_stale(primary.get("capabilities"));
        let mut params = spread(&[
            base.as_ref().and_then(|b| b.get("params")),
            primary.get("params"),
        ]);
        let pp = primary.get("params");
        let pinned = (preserve_saved
            && pp
                .and_then(|p| p.as_object())
                .is_some_and(|p| p.contains_key("default_effort")))
            || pp.and_then(|p| p.get("default_effort_pinned")) == Some(&json!(true))
            || primary.get("default_effort_pinned") == Some(&json!(true))
            || base
                .as_ref()
                .and_then(|b| b.pointer("/params/default_effort_pinned"))
                == Some(&json!(true));
        if pinned {
            params.insert("default_effort_pinned".into(), json!(true));
        }
        let display = [
            g.base_row.as_ref().and_then(|b| b.get("display_name")),
            seed_row.as_ref().and_then(|s| s.get("display_name")),
            primary.get("display_name"),
            base.as_ref().and_then(|b| b.get("display_name")),
        ]
        .into_iter()
        .flatten()
        .find(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!(id));
        let aliases = match &g.base_row {
            Some(b)
                if b.get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty()) =>
            {
                b["aliases"].clone()
            }
            Some(_) => base
                .as_ref()
                .and_then(|b| b.get("aliases"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!([])),
            None => json!([]),
        };
        let mut caps = base_caps;
        for (k, v) in primary_caps {
            caps.insert(k, v);
        }
        if !merged_efforts.is_empty() {
            caps.insert("supported_efforts".into(), json!(merged_efforts));
        }
        let mut extra = spread(&[base.as_ref(), Some(&primary)]);
        extra.insert("id".into(), json!(id));
        extra.insert("display_name".into(), display);
        extra.insert("enabled".into(), json!(any_enabled));
        let enabled_pinned = primary.get("enabled_pinned") == Some(&json!(true))
            || base.as_ref().and_then(|b| b.get("enabled_pinned")) == Some(&json!(true));
        if enabled_pinned {
            extra.insert("enabled_pinned".into(), json!(true));
        } else {
            extra.shift_remove("enabled_pinned");
        }
        extra.insert("capabilities".into(), Value::Object(caps));
        extra.insert("params".into(), Value::Object(params));
        extra.insert("aliases".into(), aliases);
        let mut merged = entry(&id, &Value::Object(extra));
        merged["effort_overrides"] = normalize_effort_overrides(g.base_row.as_ref(), &g.tiered);
        if let Some(c) = primary.get("catalog").filter(|c| is_obj(c)) {
            merged["catalog"] = c.clone();
        } else if let Some(c) = base
            .as_ref()
            .and_then(|b| b.get("catalog"))
            .filter(|c| is_obj(c))
        {
            merged["catalog"] = c.clone();
        }
        out.insert(id, merged);
    }
    out
}

/// `migratePreferredDefaults(models)`.
fn migrate_preferred_defaults(models: &mut Map<String, Value>) {
    let ids: Vec<String> = models.keys().cloned().collect();
    for id in ids {
        let row = models[&id].clone();
        let caps = row.get("capabilities").cloned().unwrap_or(json!({}));
        let tiers = sorted(&str_list(caps.get("supported_efforts")));
        let current = row.pointer("/params/default_effort");
        let preferred = preferred_default_effort(&tiers);
        let lowest = lowest_effort(&tiers);
        if row.get("enabled") == Some(&json!(false))
            || caps.get("supports_thinking") == Some(&json!(false))
            || caps.get("supports_effort") == Some(&json!(false))
            || tiers.is_empty()
            || current == Some(&json!("off"))
            || current != Some(&json!(lowest))
            || current == Some(&json!(preferred))
        {
            continue;
        }
        let mut params = obj(row.get("params"));
        params.insert("default_effort".into(), json!(preferred));
        let mut extra = obj(Some(&row));
        extra.insert("params".into(), Value::Object(params));
        let fresh = entry(&id, &Value::Object(extra));
        let mut m = obj(Some(&row));
        for (k, v) in obj(Some(&fresh)) {
            m.insert(k, v);
        }
        models.insert(id, Value::Object(m));
    }
}

/// Returns true when a v6 deprecated model row still matches the unmodified v6 seed defaults
/// and can be safely removed during the v6→v7 seed migration.
fn is_untouched_v6_deprecated_row(row: &Value, default_display_name: &str) -> bool {
    if row.get("enabled") == Some(&json!(false)) || row.get("enabled_pinned") == Some(&json!(true))
    {
        return false;
    }
    if row.pointer("/params/default_effort_pinned") == Some(&json!(true)) {
        return false;
    }
    if row
        .get("aliases")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return false;
    }
    if row
        .get("effort_overrides")
        .and_then(Value::as_object)
        .is_some_and(|o| !o.is_empty())
    {
        return false;
    }
    if let Some(dn) = row.get("display_name").and_then(Value::as_str) {
        if !dn.is_empty() && dn != default_display_name && dn != row["id"].as_str().unwrap_or("") {
            return false;
        }
    }
    true
}

/// Migrate a `seed_version < 7` policy map to seed v7 without overwriting any explicit admin
/// toggle or customization.
fn migrate_v6_to_v7(
    normalized: &mut Map<String, Value>,
    seed_models: &Map<String, Value>,
    panel: bool,
) {
    // 1. Pin any switch that already diverged from v6 defaults so future migrations preserve it.
    for id in V6_RETAINED_ENABLED_IDS
        .iter()
        .copied()
        .chain(V6_DEPRECATED_ROWS.iter().map(|(id, _)| *id))
    {
        if let Some(row) = normalized.get_mut(id) {
            if row.get("enabled") == Some(&json!(false)) {
                row["enabled_pinned"] = json!(true);
            }
        }
    }
    for id in V6_DEFAULT_DISABLED_IDS {
        if let Some(row) = normalized.get_mut(id) {
            if row.get("enabled") == Some(&json!(true)) {
                row["enabled_pinned"] = json!(true);
            }
        }
    }

    // 2. Drop untouched v6 deprecated rows (404/502); keep rows an admin explicitly disabled or edited.
    for (id, default_dn) in V6_DEPRECATED_ROWS {
        if let Some(row) = normalized.get(id) {
            if is_untouched_v6_deprecated_row(row, default_dn) {
                normalized.shift_remove(id);
            }
        }
    }

    // 3. Promote untouched `gemini-nano-banana-3` from v6 default-off to v7 default-on, while
    //    honoring explicit `enabled_pinned: true` and panel deletions.
    if let Some(seed_row) = seed_models.get("gemini-nano-banana-3") {
        if let Some(existing) = normalized.get_mut("gemini-nano-banana-3") {
            if existing.get("enabled") == Some(&json!(false))
                && existing.get("enabled_pinned") != Some(&json!(true))
            {
                existing["enabled"] = json!(true);
            }
            let has_aliases = existing
                .get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !has_aliases && let Some(seed_aliases) = seed_row.get("aliases") {
                existing["aliases"] = seed_aliases.clone();
            }
        } else if !panel {
            normalized.insert(
                "gemini-nano-banana-3".into(),
                entry("gemini-nano-banana-3", seed_row),
            );
        }
    }

    // 4. Add brand-new v7 active models if not yet present in the stored policy.
    for id in V7_NEW_SEED_IDS {
        if let Some(seed_row) = seed_models.get(id) {
            if !normalized.contains_key(id) {
                normalized.insert(id.into(), entry(id, seed_row));
            }
        }
    }
}

/// `{ ...a, ...b, ...rest }` builder for the policy documents.
fn doc(parts: &[&Value], tail: &[(&str, Value)]) -> Value {
    let mut m = Map::new();
    for p in parts {
        for (k, v) in obj(Some(p)) {
            m.insert(k, v);
        }
    }
    for (k, v) in tail {
        m.insert((*k).to_owned(), v.clone());
    }
    Value::Object(m)
}

/// `loadGeminiModelPolicy({ force: true })` → `(policy, write?)`.
pub fn load(stored: Option<&Value>, now_iso: &str) -> (Value, Option<Value>) {
    let Some(stored) = stored.filter(|s| is_obj(s) && s.get("models").is_some_and(is_obj)) else {
        let p = seed(now_iso);
        return (p.clone(), Some(p));
    };
    let seed_doc = seed(now_iso);
    let sv = {
        let n = num(stored.get("seed_version"));
        if n.is_nan() { 0.0 } else { n }
    };
    let needs = sv < SEED_VERSION as f64;
    let panel = stored.get("source") == Some(&json!("panel"));
    let legacy = sv < 3.0;
    if legacy && !panel {
        let mut normalized = normalize_stored_models(stored.get("models"), true, false, now_iso);
        let seed_models = obj(seed_doc.get("models"));
        let ids: Vec<String> = normalized.keys().cloned().collect();
        for id in ids {
            let mut row = normalized[&id].clone();
            row["enabled"] = json!(is_default_supported(&id));
            if let Some(seed_row) = seed_models.get(&id) {
                let row_has = row
                    .get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let seed_has = seed_row
                    .get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if !row_has && seed_has {
                    row["aliases"] = seed_row["aliases"].clone();
                }
                if matches!(
                    id.as_str(),
                    "gemini-3.1-flash-image" | "gemini-nano-banana-3"
                ) {
                    if !truthy(row.get("display_name")) {
                        row["display_name"] = seed_row["display_name"].clone();
                    }
                    let mut caps = strip_stale(row.get("capabilities"));
                    for (k, v) in strip_stale(seed_row.get("capabilities")) {
                        caps.insert(k, v);
                    }
                    let mut params = obj(row.get("params"));
                    params.insert(
                        "default_effort".into(),
                        seed_row["params"]["default_effort"].clone(),
                    );
                    let mut extra = obj(Some(&row));
                    extra.insert("capabilities".into(), Value::Object(caps));
                    extra.insert("params".into(), Value::Object(params));
                    row = entry(&id, &Value::Object(extra));
                }
            }
            normalized.insert(id, row);
        }
        if sv < 5.0 {
            migrate_preferred_defaults(&mut normalized);
        }
        let mut p = doc(
            &[&seed_doc, stored],
            &[
                ("platform", json!("google")),
                ("seed_version", json!(SEED_VERSION)),
                ("allow_third_party_models", json!(true)),
                ("models", Value::Object(normalized)),
                ("updated_at", json!(now_iso)),
            ],
        );
        if !truthy(p.get("source")) {
            p["source"] = json!("settings");
        }
        return (p.clone(), Some(p));
    }
    if needs {
        let mut normalized =
            normalize_stored_models(stored.get("models"), false, sv < 4.0, now_iso);
        if sv < 4.0 {
            for (id, seed_row) in obj(seed_doc.get("models")) {
                if !normalized.contains_key(&id) && is_default_supported(&id) {
                    normalized.insert(id.clone(), entry(&id, &seed_row));
                }
            }
        }
        if sv < 5.0 {
            migrate_preferred_defaults(&mut normalized);
        }
        if sv < 6.0 {
            if let Some(seed_row) = obj(seed_doc.get("models")).get("gemini-helium") {
                if let Some(existing) = normalized.get_mut("gemini-helium") {
                    let has_aliases = existing
                        .get("aliases")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if !has_aliases && let Some(seed_aliases) = seed_row.get("aliases") {
                        existing["aliases"] = seed_aliases.clone();
                    }
                } else {
                    normalized.insert("gemini-helium".into(), entry("gemini-helium", seed_row));
                }
            }
        }
        if sv < 7.0 {
            migrate_v6_to_v7(&mut normalized, &obj(seed_doc.get("models")), panel);
        }
        let allow = if legacy {
            true
        } else {
            stored.get("allow_third_party_models") != Some(&json!(false))
        };
        let mut p = doc(
            &[&seed_doc, stored],
            &[
                ("platform", json!("google")),
                ("seed_version", json!(SEED_VERSION)),
                ("allow_third_party_models", json!(allow)),
                ("models", Value::Object(normalized)),
                ("updated_at", json!(now_iso)),
            ],
        );
        p["source"] = if panel {
            json!("panel")
        } else {
            stored
                .get("source")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("settings"))
        };
        return (p.clone(), Some(p));
    }
    let live = (stored.get("source") == Some(&json!("google")) || panel)
        && stored
            .get("models")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
    let mut p = doc(
        &[&seed_doc, stored],
        &[
            ("platform", json!("google")),
            ("seed_version", json!(SEED_VERSION)),
            (
                "allow_third_party_models",
                json!(stored.get("allow_third_party_models") != Some(&json!(false))),
            ),
            (
                "models",
                Value::Object(normalize_stored_models(
                    stored.get("models"),
                    !live,
                    false,
                    now_iso,
                )),
            ),
        ],
    );
    if !truthy(p.get("source")) {
        p["source"] = json!("settings");
    }
    (p, None)
}

/// `saveGeminiModelPolicy(next)` over the current policy `cur`.
pub fn save(cur: &Value, next: &Value, now_iso: &str) -> Value {
    let seed_doc = seed(now_iso);
    let seed_models = obj(seed_doc.get("models"));
    let incoming = next
        .get("models")
        .filter(|m| is_obj(m))
        .map(|m| obj(Some(m)))
        .unwrap_or_default();
    let source = if incoming.is_empty() {
        seed_models.clone()
    } else {
        incoming
    };
    let groups = group_rows(&source, &|base: &str| base.to_owned());
    let mut models = Map::new();
    for g in groups {
        let id = g.id.clone();
        let row = g
            .base_row
            .clone()
            .or_else(|| g.tiered.first().map(|(_, r)| r.clone()))
            .unwrap_or(json!({}));
        let mut edits = obj(Some(&row));
        edits.shift_remove("catalog");
        let edits_v = Value::Object(edits.clone());
        let prev = cur
            .get("models")
            .and_then(|m| m.get(&id))
            .filter(|v| truthy(Some(v)))
            .or_else(|| seed_models.get(&id))
            .cloned();
        let prev_caps = strip_stale(prev.as_ref().and_then(|p| p.get("capabilities")));
        let edit_caps = strip_stale(edits_v.get("capabilities"));
        let mut all = str_list(prev_caps.get("supported_efforts"));
        all.extend(str_list(edit_caps.get("supported_efforts")));
        all.extend(g.efforts.clone());
        let merged_efforts = sorted(&all);
        let mut edit_params = edits_v
            .get("params")
            .filter(|p| is_obj(p))
            .map(|p| obj(Some(p)))
            .unwrap_or_default();
        let prev_max = prev
            .as_ref()
            .and_then(|p| p.pointer("/params/max_tokens_default"))
            .cloned();
        let alias_max = edit_params
            .get("default_max_tokens")
            .cloned()
            .filter(|v| !v.is_null())
            .or_else(|| {
                edits_v
                    .get("default_max_tokens")
                    .cloned()
                    .filter(|v| !v.is_null())
            });
        let alias_defined = edit_params.contains_key("default_max_tokens")
            && !edit_params["default_max_tokens"].is_null()
            || edits_v.get("default_max_tokens").is_some();
        if let Some(am) = alias_max.clone().or_else(|| {
            if alias_defined {
                Some(Value::Null)
            } else {
                None
            }
        }) {
            let cur_max = edit_params.get("max_tokens_default").cloned();
            if cur_max.is_none() || cur_max == prev_max {
                edit_params.insert("max_tokens_default".into(), am);
            }
        }
        edit_params.shift_remove("default_max_tokens");
        if let Some(mc) = edits_v.get("max_tokens_cap") {
            if !edit_params.contains_key("max_tokens_cap") {
                edit_params.insert("max_tokens_cap".into(), mc.clone());
            }
        }
        let pinned = if edit_params.contains_key("default_effort_pinned") {
            edit_params["default_effort_pinned"] == json!(true)
        } else if let Some(Value::Bool(b)) = edits_v.get("default_effort_pinned") {
            *b
        } else if edit_params.contains_key("default_effort")
            && prev.is_some()
            && normalize_default_effort(edit_params.get("default_effort"), DEFAULT_EFFORT)
                != normalize_default_effort(
                    prev.as_ref()
                        .and_then(|p| p.pointer("/params/default_effort")),
                    DEFAULT_EFFORT,
                )
        {
            true
        } else {
            prev.as_ref()
                .and_then(|p| p.pointer("/params/default_effort_pinned"))
                == Some(&json!(true))
        };
        let mut params = obj(prev.as_ref().and_then(|p| p.get("params")));
        for (k, v) in edit_params {
            params.insert(k, v);
        }
        params.insert("default_effort_pinned".into(), json!(pinned));
        if !pinned {
            params.shift_remove("default_effort_pinned");
        }
        let aliases = if g.base_row.is_some() {
            match edits_v.get("aliases") {
                Some(Value::Array(_)) => edits_v["aliases"].clone(),
                _ => prev
                    .as_ref()
                    .and_then(|p| p.get("aliases"))
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!([])),
            }
        } else {
            prev.as_ref()
                .and_then(|p| p.get("aliases"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!([]))
        };
        let mut caps = prev_caps;
        for (k, v) in edit_caps {
            caps.insert(k, v);
        }
        if !merged_efforts.is_empty() {
            caps.insert("supported_efforts".into(), json!(merged_efforts));
        }
        let enabled = match &g.base_row {
            Some(_) => edits_v.get("enabled") != Some(&json!(false)),
            None => g
                .tiered
                .iter()
                .any(|(_, r)| r.get("enabled") != Some(&json!(false))),
        };
        let prev_enabled = prev
            .as_ref()
            .map(|p| p.get("enabled") != Some(&json!(false)));
        let enabled_pinned = if let Some(Value::Bool(b)) = edits_v.get("enabled_pinned") {
            *b
        } else if prev_enabled.is_some_and(|pe| pe != enabled) || (prev.is_none() && !enabled) {
            true
        } else {
            prev.as_ref().and_then(|p| p.get("enabled_pinned")) == Some(&json!(true))
        };
        let mut extra = spread(&[prev.as_ref(), Some(&edits_v)]);
        extra.insert("id".into(), json!(id));
        extra.insert("capabilities".into(), Value::Object(caps));
        extra.insert("params".into(), Value::Object(params));
        extra.insert("aliases".into(), aliases);
        extra.insert("enabled".into(), json!(enabled));
        if enabled_pinned {
            extra.insert("enabled_pinned".into(), json!(true));
        } else {
            extra.shift_remove("enabled_pinned");
        }
        let mut base_for_ov = obj(prev.as_ref());
        for (k, v) in obj(g.base_row.as_ref()) {
            base_for_ov.insert(k, v);
        }
        let mut e = entry(&id, &Value::Object(extra));
        e["effort_overrides"] =
            normalize_effort_overrides(Some(&Value::Object(base_for_ov)), &g.tiered);
        if let Some(c) = prev
            .as_ref()
            .and_then(|p| p.get("catalog"))
            .filter(|v| truthy(Some(v)))
        {
            e["catalog"] = c.clone();
        }
        models.insert(id, e);
    }
    let allow = if next
        .as_object()
        .is_some_and(|o| o.contains_key("allow_third_party_models"))
    {
        next["allow_third_party_models"] == json!(true)
    } else {
        cur.get("allow_third_party_models") != Some(&json!(false))
    };
    doc(
        &[&seed_doc, next],
        &[
            ("allow_third_party_models", json!(allow)),
            ("models", Value::Object(models)),
            ("platform", json!("google")),
            ("seed_version", json!(SEED_VERSION)),
            ("updated_at", json!(now_iso)),
            ("source", json!("panel")),
        ],
    )
}

/// `listGeminiPolicyModels()`.
pub fn list_models(policy: &Value) -> Value {
    let snap = ModelPolicy::from_json(policy);
    let mut rows: Vec<Value> = entries(&obj(policy.get("models")))
        .into_iter()
        .filter(|(id, _)| is_policy_model_id(id) && is_gemini_catalog_model_enabled(&snap, id))
        .map(|(id, cfg)| {
            let mut m = Map::new();
            m.insert("id".into(), json!(id));
            for (k, v) in obj(Some(&cfg)) {
                m.insert(k, v);
            }
            let fam = cfg
                .get("family")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| {
                    json!(match provider_of(&id) {
                        "anthropic" => "claude",
                        "openai" => "openai",
                        _ => "gemini",
                    })
                });
            m.insert("family".into(), fam);
            Value::Object(m)
        })
        .collect();
    rows.sort_by(|a, b| {
        sort_key(a.get("sort"), 80.0)
            .partial_cmp(&sort_key(b.get("sort"), 80.0))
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

/// `getGeminiPolicyCatalogIds({ enabledOnly })`.
pub fn catalog_ids(policy: &Value, enabled_only: bool) -> Vec<String> {
    let snap = ModelPolicy::from_json(policy);
    entries(&obj(policy.get("models")))
        .into_iter()
        .filter(|(id, _)| {
            is_policy_model_id(id)
                && !is_blocked_upstream_id(id)
                && (!enabled_only || is_gemini_catalog_model_enabled(&snap, id))
        })
        .map(|(id, _)| id)
        .collect()
}

/// One discovered model for [`sync_ids`] (a string id or the object form).
pub type SyncItem = Value;

/// `syncGeminiIdsIntoPolicy(items, { displayNameOf, contextOf, source })` →
/// `(next policy or None when nothing incoming, { ok, synced, added, ids })`.
pub fn sync_ids(
    cur: &Value,
    items: &[SyncItem],
    display_name_of: &dyn Fn(&str) -> Option<String>,
    context_of: &dyn Fn(&str) -> Option<f64>,
    source: &str,
    now_iso: &str,
) -> (Option<Value>, Value) {
    struct G {
        id: String,
        display_name: String,
        context: Option<f64>,
        catalog: Option<Value>,
        efforts: Vec<String>,
        supports_thinking: Option<bool>,
        default_enabled: bool,
    }
    let mut groups: Vec<(String, G)> = Vec::new();
    for raw in items {
        let raw_id = match raw {
            Value::String(s) => s.clone(),
            Value::Object(_) => raw
                .get("id")
                .map(|v| crate::js::string(Some(v)))
                .unwrap_or_default(),
            _ => String::new(),
        };
        let raw_id = if raw.is_object() && raw.get("id").is_none_or(Value::is_null) {
            String::new()
        } else {
            raw_id
        };
        let bare = bare_model_id(&raw_id);
        if bare.is_empty() || is_blocked_upstream_id(&raw_id) || is_blocked_upstream_id(&bare) {
            continue;
        }
        if !is_syncable(&raw_id) {
            continue;
        }
        let id = canonical_gemini_policy_id(&raw_id);
        if id.is_empty() || !is_policy_model_id(&id) || is_blocked_upstream_id(&id) {
            continue;
        }
        let tier = tier_of(&bare);
        let key = id.to_lowercase();
        let pos = match groups.iter().position(|(k, _)| *k == key) {
            Some(p) => p,
            None => {
                groups.push((
                    key,
                    G {
                        id: id.clone(),
                        display_name: String::new(),
                        context: None,
                        catalog: None,
                        efforts: Vec::new(),
                        supports_thinking: None,
                        default_enabled: false,
                    },
                ));
                groups.len() - 1
            }
        };
        let g = &mut groups[pos].1;
        let tiered = matches!(tier, Some((true, _)));
        if let Some((true, e)) = tier {
            if !e.is_empty() {
                g.efforts.push(e.to_owned());
            }
        }
        if raw.is_object() {
            if raw.get("default_enabled") == Some(&json!(true))
                || raw.get("from_agy_slot") == Some(&json!(true))
            {
                g.default_enabled = true;
            }
            if let Some(Value::Array(_)) = raw.get("supported_efforts") {
                g.efforts.extend(str_list(raw.get("supported_efforts")));
            }
            if let Some(Value::Array(_)) = raw.pointer("/capabilities/supported_efforts") {
                g.efforts
                    .extend(str_list(raw.pointer("/capabilities/supported_efforts")));
            }
            if let Some(Value::Bool(b)) = raw.pointer("/capabilities/supports_thinking") {
                g.supports_thinking = Some(*b);
            } else if let Some(Value::Bool(b)) = raw.get("supports_thinking") {
                g.supports_thinking = Some(*b);
            }
            let dn_raw = if truthy(raw.get("display_name")) {
                crate::js::string(raw.get("display_name"))
            } else {
                String::new()
            };
            let dn_raw = vm2_core::jscompat_local::string::js_trim(&dn_raw).to_owned();
            let dn = if tiered {
                vm2_core::jscompat_local::string::js_trim(&TIER_DN_RE.replace_all(&dn_raw, ""))
                    .to_owned()
            } else {
                dn_raw
            };
            if !dn.is_empty() && (!tiered || g.display_name.is_empty()) {
                g.display_name = dn;
            }
            let c = num(raw.get("context"));
            if c.is_finite() && c > 0.0 {
                g.context = Some(g.context.unwrap_or(0.0).max(c));
            }
            if let Some(c) = raw.get("catalog").filter(|c| is_obj(c)) {
                g.catalog = Some(c.clone());
            }
        }
    }
    if groups.is_empty() {
        let ids: Vec<Value> = list_models(cur)
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|m| m["id"].clone())
            .collect();
        return (
            None,
            json!({ "ok": true, "synced": 0, "added": [], "ids": ids }),
        );
    }
    let seed_models = obj(seed(now_iso).get("models"));
    let mut next = normalize_stored_models(cur.get("models"), false, false, now_iso);
    let mut added: Vec<String> = Vec::new();
    for (_, row) in &groups {
        let existing = next
            .keys()
            .find(|k| k.to_lowercase() == row.id.to_lowercase())
            .cloned();
        let key = existing.clone().unwrap_or_else(|| row.id.clone());
        let seed_row = seed_models
            .get(&row.id)
            .or_else(|| seed_models.get(&row.id.to_lowercase()))
            .cloned();
        let prev = if existing.is_some() {
            next.get(&key).cloned()
        } else {
            seed_row.clone()
        };
        if existing.is_none() {
            added.push(row.id.clone());
        }
        let provider = provider_of(&key);
        let dcaps = default_caps(&key);
        let pc = |p: &str| prev.as_ref().and_then(|x| x.pointer(p));
        let ctx = row
            .context
            .filter(|c| *c != 0.0)
            .or_else(|| context_of(&row.id).filter(|c| *c != 0.0 && !c.is_nan()))
            .or_else(|| {
                let n = num(pc("/capabilities/context_window"));
                (truthy(pc("/capabilities/context_window")) && !n.is_nan()).then_some(n)
            })
            .unwrap_or_else(|| num(dcaps.get("context_window")));
        let enabled = if existing.is_some() {
            prev.as_ref().and_then(|p| p.get("enabled")) != Some(&json!(false))
        } else if row.default_enabled {
            true
        } else if let Some(s) = &seed_row {
            s.get("enabled") != Some(&json!(false))
        } else {
            is_default_supported(&row.id)
        };
        let supports_thinking = if row.supports_thinking == Some(false)
            || pc("/capabilities/supports_thinking") == Some(&json!(false))
            || pc("/capabilities/thinking_mode") == Some(&json!("none"))
        {
            false
        } else {
            supports_gemini_model_thinking(&row.id)
        };
        let supports_effort = supports_thinking
            && dcaps.get("supports_effort") != Some(&json!(false))
            && pc("/capabilities/supports_effort") != Some(&json!(false));
        let discovered = sorted(&row.efforts);
        let prev_eff = sorted(&str_list(pc("/capabilities/supported_efforts")));
        let def_eff = sorted(&str_list(dcaps.get("supported_efforts")));
        let efforts: Vec<&str> = if !supports_thinking || !supports_effort {
            Vec::new()
        } else if !discovered.is_empty() {
            discovered
        } else if !prev_eff.is_empty() {
            prev_eff
        } else {
            def_eff
        };
        let min_effort = if supports_thinking && supports_effort {
            lowest_effort(&efforts)
        } else {
            ""
        };
        let pinned = pc("/params/default_effort_pinned") == Some(&json!(true));
        let default_effort = if !supports_thinking || !supports_effort {
            "off".to_owned()
        } else if pinned {
            normalize_default_effort(
                pc("/params/default_effort"),
                preferred_default_effort(&efforts),
            )
        } else if pc("/params/default_effort") == Some(&json!("off")) {
            "off".to_owned()
        } else {
            preferred_default_effort(&efforts).to_owned()
        };
        let prev_caps = strip_stale(Some(
            prev.as_ref()
                .and_then(|p| p.get("capabilities"))
                .filter(|v| truthy(Some(v)))
                .unwrap_or(&dcaps),
        ));
        let prev_display = prev
            .as_ref()
            .and_then(|p| p.get("display_name"))
            .filter(|v| truthy(Some(v)) && v.as_str() != Some(key.as_str()))
            .map(|v| crate::js::string(Some(v)))
            .unwrap_or_default();
        let display = [
            Some(prev_display),
            Some(row.display_name.clone()),
            display_name_of(&row.id),
            prev.as_ref()
                .and_then(|p| p.get("display_name"))
                .filter(|v| truthy(Some(v)))
                .map(|v| crate::js::string(Some(v))),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| key.clone());
        let mut caps = prev_caps.clone();
        caps.insert("context_window".into(), crate::js::number(ctx));
        caps.insert(
            "supports_1m".into(),
            json!(provider == "google" && ctx >= 1_000_000.0),
        );
        caps.insert("supports_thinking".into(), json!(supports_thinking));
        caps.insert("supports_effort".into(), json!(supports_effort));
        caps.insert(
            "thinking_mode".into(),
            if supports_thinking {
                prev_caps
                    .get("thinking_mode")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| dcaps.get("thinking_mode").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or(json!("level"))
            } else {
                json!("none")
            },
        );
        caps.insert("supported_efforts".into(), json!(efforts));
        caps.insert("min_effort".into(), json!(min_effort));
        let mut params = obj(prev.as_ref().and_then(|p| p.get("params")));
        params.insert("default_effort".into(), json!(default_effort));
        if pinned {
            params.insert("default_effort_pinned".into(), json!(true));
        }
        let aliases = match pc("/aliases") {
            Some(Value::Array(a)) if !a.is_empty() => json!(a),
            _ => seed_row
                .as_ref()
                .and_then(|s| s.get("aliases"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!([])),
        };
        let mut extra = obj(prev.as_ref());
        extra.insert("display_name".into(), json!(display));
        extra.insert("enabled".into(), json!(enabled));
        if prev.as_ref().and_then(|p| p.get("enabled_pinned")) == Some(&json!(true)) {
            extra.insert("enabled_pinned".into(), json!(true));
        }
        extra.insert("capabilities".into(), Value::Object(caps));
        extra.insert("params".into(), Value::Object(params));
        extra.insert("aliases".into(), aliases);
        let mut e = entry(&key, &Value::Object(extra));
        let catalog = if let Some(c) = &row.catalog {
            let mut m = obj(Some(c));
            m.insert("synced_at".into(), json!(now_iso));
            Value::Object(m)
        } else if let Some(c) = prev
            .as_ref()
            .and_then(|p| p.get("catalog"))
            .filter(|v| truthy(Some(v)))
        {
            let mut m = obj(Some(c));
            m.insert("synced_at".into(), json!(now_iso));
            Value::Object(m)
        } else {
            json!({ "context_window": crate::js::number(ctx), "synced_at": now_iso })
        };
        e["catalog"] = catalog;
        next.insert(key, e);
    }
    let policy = doc(
        &[cur],
        &[
            (
                "allow_third_party_models",
                json!(cur.get("allow_third_party_models") != Some(&json!(false))),
            ),
            ("models", Value::Object(next)),
            ("platform", json!("google")),
            ("seed_version", json!(SEED_VERSION)),
            ("updated_at", json!(now_iso)),
            ("source", json!(source)),
        ],
    );
    let ids: Vec<Value> = list_models(&policy)
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|m| m["id"].clone())
        .collect();
    let n = groups.len();
    (
        Some(policy),
        json!({ "ok": true, "synced": n, "added": added, "ids": ids }),
    )
}

/// The policy laid over what the accounts were probed to offer.
pub struct ProbedCatalog {
    /// The policy plus an enabled row for every probed model it has no row for. Never persisted.
    pub policy: Value,
    /// Policy ids each account offers, switched off ones included, in input order.
    pub accounts: Vec<Vec<String>>,
}

impl ProbedCatalog {
    /// [`list_models`] limited to what at least one account offers.
    pub fn list_models(&self) -> Value {
        let mut rows = list_models(&self.policy);
        if let Some(rows) = rows.as_array_mut() {
            rows.retain(|m| self.accounts.iter().flatten().any(|id| m["id"] == **id));
        }
        rows
    }
}

/// Lay the raw probed models of each account over `policy`: tiers collapse to one id, an existing
/// row wins as it is, and a model without a row is treated as switched on. `None` when no account
/// has a usable model, so the caller can fall back to the policy alone.
pub fn probed_catalog(policy: &Value, accounts: &[Vec<String>]) -> Option<ProbedCatalog> {
    let snap = ModelPolicy::from_json(policy);
    let row_of = |public_id: &str| snap.find_row(public_id).map(|r| r.id.clone());
    // Most accounts were probed to the same list, so work per distinct list.
    let mut lists: Vec<(&Vec<String>, Vec<String>)> = Vec::new();
    let mut new: Vec<SyncItem> = Vec::new();
    for raw in accounts {
        if lists.iter().any(|(seen, _)| *seen == raw) {
            continue;
        }
        let mut ids: Vec<String> = Vec::new();
        for m in collapse_antigravity_models(raw, &Vec::new()) {
            if !is_syncable(&m.public_id) {
                continue;
            }
            let id = row_of(&m.public_id).unwrap_or_else(|| {
                new.push(json!({
                    "id": m.public_id,
                    "supported_efforts": m.supported_efforts,
                    "default_enabled": true,
                }));
                canonical_gemini_policy_id(&m.public_id)
            });
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        lists.push((raw, ids));
    }
    if lists.iter().all(|(_, ids)| ids.is_empty()) {
        return None;
    }
    let mut merged = policy.clone();
    let now = policy["updated_at"].as_str().unwrap_or_default();
    if let (Some(synced), _) = sync_ids(policy, &new, &|_| None, &|_| None, "", now) {
        for (id, row) in obj(synced.get("models")) {
            if row_of(&id).is_none() {
                merged["models"][id] = row;
            }
        }
    }
    Some(ProbedCatalog {
        policy: merged,
        accounts: accounts
            .iter()
            .map(|raw| {
                lists
                    .iter()
                    .find(|(seen, _)| *seen == raw)
                    .map(|(_, ids)| ids.clone())
                    .unwrap_or_default()
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_policy::catalog::{
        ResolveOpts, is_gemini_model_enabled, resolve_upstream_model,
    };
    use crate::gemini_policy::model_ids::{quota_group_for_model, resolve_gemini_model_alias};
    use crate::gemini_policy::policy::{ModelPolicy, resolve_canonical_model_id, thinking_profile};

    #[test]
    fn seed_json_matches_model_policy_seed_struct() {
        let doc = seed("2026-12-30T00:00:00Z");
        assert_eq!(ModelPolicy::seed(), ModelPolicy::from_json(&doc));
    }

    #[test]
    fn seed_v7_cold_start_fallback_exposes_active_models_and_excludes_deprecated_v6() {
        let now = "2026-12-30T00:00:00Z";
        let (doc, persisted) = load(None, now);
        assert!(persisted.is_some());
        assert_eq!(doc["seed_version"], json!(SEED_VERSION));
        assert!(probed_catalog(&doc, &[]).is_none());
        let listed: std::collections::BTreeSet<String> = list_models(&doc)
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        for active in [
            "gemini-4-neon",
            "gemini-helium",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
            "gemini-3-flash",
            "gemini-3.1-flash-lite",
            "gemini-3.5-flash-lite",
            "gemini-3.1-flash-image",
            "gemini-nano-banana-3",
            "anti-claude-opus-5-5",
            "anti-claude-sonnet-5-5",
        ] {
            assert!(
                listed.contains(active),
                "missing active seed model {active}"
            );
            assert!(
                is_default_supported(active),
                "{active} should be default supported"
            );
        }
        for (deprecated, _) in V6_DEPRECATED_ROWS {
            assert!(
                !listed.contains(deprecated),
                "deprecated v6 model {deprecated} must not be published on cold start"
            );
            assert!(
                doc["models"].get(deprecated).is_none(),
                "deprecated v6 model {deprecated} must not exist in seed v7"
            );
            assert!(
                !is_default_supported(deprecated),
                "{deprecated} should not be default supported"
            );
        }
        for legacy_25 in [
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
        ] {
            assert!(!listed.contains(legacy_25));
            assert_eq!(doc["models"][legacy_25]["enabled"], json!(false));
        }
    }

    #[test]
    fn banana_three_is_enabled_by_default_and_removable_by_admin() {
        let now = "2026-12-30T00:00:00Z";
        let (doc, _) = load(None, now);
        let id = "gemini-nano-banana-3";
        let row = &doc["models"][id];
        assert_eq!(row["enabled"], true);
        assert_eq!(row["aliases"], json!(["nano-banana-3"]));
        assert!(is_default_supported(id));
        let policy = ModelPolicy::seed();
        assert_eq!(
            resolve_canonical_model_id(&policy, "nano-banana-3").canonical_id,
            id
        );
        let mut stored = doc;
        stored["source"] = json!("panel");
        stored["models"].as_object_mut().unwrap().remove(id);
        assert!(load(Some(&stored), now).0["models"].get(id).is_none());
    }

    #[test]
    fn load_migrates_seed_version_6_cleans_untouched_deprecated_and_preserves_admin_overrides() {
        let now = "2026-12-30T00:00:00Z";
        let stored_v6 = json!({
            "version": 1,
            "seed_version": 6,
            "source": "panel",
            "platform": "google",
            "allow_third_party_models": true,
            "models": {
                // Admin manually disabled a v6 default-enabled active model.
                "gemini-4-neon": { "id": "gemini-4-neon", "display_name": "Gemini 4 Neon", "enabled": false },
                // Untouched v6 active model stays enabled.
                "gemini-4-carbon": { "id": "gemini-4-carbon", "display_name": "Gemini 4 Carbon", "enabled": true },
                // Untouched v6 deprecated model should be removed on v6->v7 upgrade.
                "gemini-4-argon": { "id": "gemini-4-argon", "display_name": "Gemini 4 Argon", "enabled": true },
                "anti-claude-opus-4-6": { "id": "anti-claude-opus-4-6", "display_name": "Claude Opus 4.6", "enabled": true },
                // Admin manually disabled a v6 deprecated model -> must stay disabled & pinned.
                "gemini-3.8-flash": { "id": "gemini-3.8-flash", "display_name": "Gemini 3.8 Flash", "enabled": false },
                // Admin customized a v6 deprecated model's display name -> must be preserved.
                "gemini-3.1-pro": { "id": "gemini-3.1-pro", "display_name": "My Custom Pro", "enabled": true },
                // Untouched v6 default-off nano-banana-3 -> promoted to enabled in v7.
                "gemini-nano-banana-3": { "id": "gemini-nano-banana-3", "display_name": "Nano Banana 3", "enabled": false, "aliases": ["nano-banana-3"] },
                // Admin manually enabled gemini-2.5-flash -> must stay enabled & pinned.
                "gemini-2.5-flash": { "id": "gemini-2.5-flash", "display_name": "Gemini 2.5 Flash", "enabled": true },
                // Untouched v6 default-off gemini-2.5-pro -> stays disabled.
                "gemini-2.5-pro": { "id": "gemini-2.5-pro", "display_name": "Gemini 2.5 Pro", "enabled": false }
            }
        });
        let (migrated, persisted) = load(Some(&stored_v6), now);
        assert!(persisted.is_some());
        assert_eq!(migrated["seed_version"], json!(SEED_VERSION));
        let models = &migrated["models"];

        // Admin manual disable on active model preserved & pinned.
        assert_eq!(models["gemini-4-neon"]["enabled"], json!(false));
        assert_eq!(models["gemini-4-neon"]["enabled_pinned"], json!(true));

        // Untouched deprecated v6 models cleaned up.
        assert!(models.get("gemini-4-argon").is_none());
        assert!(models.get("anti-claude-opus-4-6").is_none());

        // Admin manual disable on deprecated model preserved & pinned (so probes cannot re-enable).
        assert_eq!(models["gemini-3.8-flash"]["enabled"], json!(false));
        assert_eq!(models["gemini-3.8-flash"]["enabled_pinned"], json!(true));

        // Admin-customized deprecated row preserved.
        assert_eq!(models["gemini-3.1-pro"]["enabled"], json!(true));
        assert_eq!(
            models["gemini-3.1-pro"]["display_name"],
            json!("My Custom Pro")
        );

        // Untouched nano-banana-3 upgraded to enabled.
        assert_eq!(models["gemini-nano-banana-3"]["enabled"], json!(true));

        // Admin manual enable on 2.5-flash preserved & pinned; untouched 2.5-pro stays off.
        assert_eq!(models["gemini-2.5-flash"]["enabled"], json!(true));
        assert_eq!(models["gemini-2.5-flash"]["enabled_pinned"], json!(true));
        assert_eq!(models["gemini-2.5-pro"]["enabled"], json!(false));

        // Newly added v7 models backfilled.
        for id in V7_NEW_SEED_IDS {
            assert_eq!(models[id]["enabled"], json!(true), "missing v7 model {id}");
        }
    }

    #[test]
    fn save_pins_admin_toggles_against_seed_migration_and_probed_catalog() {
        let now = "2026-12-30T00:00:00Z";
        let (cur, _) = load(None, now);
        let mut next = cur.clone();
        next["models"]["gemini-nano-banana-3"]["enabled"] = json!(false);
        next["models"]["gemini-2.5-flash"]["enabled"] = json!(true);
        let saved = save(&cur, &next, now);
        assert_eq!(
            saved["models"]["gemini-nano-banana-3"]["enabled"],
            json!(false)
        );
        assert_eq!(
            saved["models"]["gemini-nano-banana-3"]["enabled_pinned"],
            json!(true)
        );
        assert_eq!(saved["models"]["gemini-2.5-flash"]["enabled"], json!(true));
        assert_eq!(
            saved["models"]["gemini-2.5-flash"]["enabled_pinned"],
            json!(true)
        );
        // Untouched models stay unpinned.
        assert!(
            saved["models"]["gemini-4-neon"]
                .get("enabled_pinned")
                .is_none()
        );

        // Even if a future seed migration re-runs (simulated via seed_version=6), pinned toggles win.
        let mut downgraded = saved.clone();
        downgraded["seed_version"] = json!(6);
        let (reloaded, _) = load(Some(&downgraded), now);
        assert_eq!(
            reloaded["models"]["gemini-nano-banana-3"]["enabled"],
            json!(false)
        );
        assert_eq!(
            reloaded["models"]["gemini-nano-banana-3"]["enabled_pinned"],
            json!(true)
        );
        assert_eq!(
            reloaded["models"]["gemini-2.5-flash"]["enabled"],
            json!(true)
        );

        // Probed accounts offering nano-banana-3 and 2.5-flash cannot override admin switches.
        let raw = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let probed = probed_catalog(
            &reloaded,
            &[raw(&[
                "gemini-nano-banana-3",
                "gemini-2.5-flash",
                "claude-opus-5-5-high",
                "gemini-pro-orchestrator",
            ])],
        )
        .unwrap();
        let listed: std::collections::BTreeSet<String> = probed
            .list_models()
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            listed,
            [
                "anti-claude-opus-5-5",
                "gemini-2.5-flash",
                "gemini-pro-orchestrator",
            ]
            .map(str::to_owned)
            .into()
        );
    }

    #[test]
    fn probed_models_merge_across_accounts_minus_the_switched_off_ones() {
        let (mut policy, _) = load(None, "2026-12-26T00:00:00Z");
        policy["models"]["gemini-3.8-flash"] = entry(
            "gemini-3.8-flash",
            &json!({ "enabled": false, "enabled_pinned": true }),
        );
        policy["models"]["gemini-4-neon"]["display_name"] = json!("My Neon");
        let raw = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let accounts = [
            raw(&[
                "gemini-4-neon-low",
                "gemini-4-neon-high",
                "gemini-3.8-flash-high",
                "gemini-nano-banana-3",
            ]),
            raw(&[
                "claude-opus-5-5-low",
                "claude-opus-5-5-high",
                "gemini-3.1-pro-low",
                "gemini-3.1-pro-high",
                "gemini-2.5-flash",
                "tab_flash_lite_preview",
            ]),
        ];
        let ids = |v: &Value| -> std::collections::BTreeSet<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let probed = probed_catalog(&policy, &accounts).unwrap();
        // One id per model, new/probed ones included, unprobed and switched off ones gone.
        assert_eq!(
            ids(&probed.list_models()),
            [
                "anti-claude-opus-5-5",
                "gemini-3.1-pro",
                "gemini-4-neon",
                "gemini-nano-banana-3",
            ]
            .map(str::to_owned)
            .into()
        );
        assert_eq!(
            probed.accounts[0],
            ["gemini-4-neon", "gemini-3.8-flash", "gemini-nano-banana-3"]
        );
        assert_eq!(
            probed.accounts[1],
            ["anti-claude-opus-5-5", "gemini-3.1-pro", "gemini-2.5-flash"]
        );
        // The admin's rows stay as they are; a probed model without a policy row gets an editable row.
        for id in ["gemini-4-neon", "gemini-3.8-flash", "gemini-2.5-flash"] {
            assert_eq!(probed.policy["models"][id], policy["models"][id], "{id}");
        }
        let new = &probed.policy["models"]["gemini-3.1-pro"];
        assert_eq!(new["enabled"], true);
        assert_eq!(
            new["capabilities"]["supported_efforts"],
            json!(["low", "high"])
        );

        policy["allow_third_party_models"] = json!(false);
        assert_eq!(
            ids(&probed_catalog(&policy, &accounts).unwrap().list_models()),
            ["gemini-3.1-pro", "gemini-4-neon", "gemini-nano-banana-3"]
                .map(str::to_owned)
                .into()
        );
        // No probe data: nothing to lay over the policy.
        assert!(probed_catalog(&policy, &[]).is_none());
        assert!(probed_catalog(&policy, &[raw(&["tab_flash_lite_preview"])]).is_none());
    }

    #[test]
    fn a_model_switched_off_takes_its_tiers_along() {
        use crate::gemini_policy::catalog::gemini_model_switch;
        let now = "2026-12-26T00:00:00Z";
        let id = "gemini-4-neon";
        // What the panel sends back for an old deployment: its own switch plus the folded tier.
        let saved = |model: bool, high: bool| {
            let (mut policy, _) = load(None, now);
            let row = &mut policy["models"][id];
            row["enabled"] = json!(model);
            row["effort_overrides"] = json!({"high": {"enabled": high, "aliases": ["neon-max"]}});
            load(Some(&save(&policy, &policy, now)), now).0
        };
        let switch = |policy: &Value, name: &str| {
            gemini_model_switch(&ModelPolicy::from_json(policy), name, None)
        };
        let listed = |policy: &Value| {
            let rows = list_models(policy);
            rows.as_array().unwrap().iter().any(|m| m["id"] == id)
        };
        let base = [id, "gemini-4-neon-low"];
        let high = [
            "gemini-4-neon-high",
            "gemini-4-neon(high)",
            "gemini-4-neon(high)[1m]",
            "gemini-4-neon[1m](high)",
            "neon-max",
        ];

        let off = saved(false, true);
        assert_eq!(
            off["models"][id]["effort_overrides"]["high"]["enabled"],
            true
        );
        for name in base.iter().chain(&high) {
            assert_eq!(switch(&off, name), Some(false), "{name}");
        }
        assert!(!listed(&off));
        assert!(!catalog_ids(&off, true).contains(&id.to_owned()));

        let one_tier = saved(true, false);
        for name in base {
            assert_eq!(switch(&one_tier, name), Some(true), "{name}");
        }
        for name in high {
            assert_eq!(switch(&one_tier, name), Some(false), "{name}");
        }
        assert!(listed(&one_tier));

        // Old rows that only exist per tier: the model is on while one of them is.
        for (low, high, on) in [(false, true, true), (false, false, false)] {
            let tiers = json!({
                "gemini-4-neon-low": {"id": "gemini-4-neon-low", "enabled": low},
                "gemini-4-neon-high": {"id": "gemini-4-neon-high", "enabled": high},
            });
            for version in [3, SEED_VERSION] {
                let doc = json!({"source": "panel", "seed_version": version, "models": tiers});
                let policy = load(Some(&doc), now).0;
                assert_eq!(policy["models"][id]["enabled"], on, "v{version}");
                assert_eq!(switch(&policy, "gemini-4-neon-high"), Some(high));
                assert_eq!(switch(&policy, "gemini-4-neon-low"), Some(low));
                assert_eq!(listed(&policy), on);
            }
        }
    }

    #[test]
    fn seed_includes_gemini_helium_with_alias_and_five_thinking_levels() {
        let doc = seed("2026-12-19T00:00:00Z");
        assert_eq!(doc["seed_version"], json!(SEED_VERSION));
        let row = &doc["models"]["gemini-helium"];
        assert_eq!(row["id"], json!("gemini-helium"));
        assert_eq!(row["display_name"], json!("Gemini Helium"));
        assert_eq!(row["enabled"], json!(true));
        assert_eq!(row["aliases"], json!(["gemini-4-helium"]));
        assert_eq!(row["capabilities"]["context_window"], json!(1_000_000));
        assert_eq!(row["capabilities"]["supports_1m"], json!(true));
        assert_eq!(
            row["capabilities"]["supported_efforts"],
            json!(["minimal", "low", "medium", "high", "xhigh"])
        );
        assert_eq!(row["capabilities"]["min_effort"], json!("minimal"));
        assert_eq!(
            row["capabilities"]["effort"]["minimal"]["supported"],
            json!(true)
        );
        assert_eq!(
            row["capabilities"]["effort"]["xhigh"]["supported"],
            json!(true)
        );
        assert_eq!(row["params"]["default_effort"], json!("medium"));
        assert_eq!(row["params"]["max_tokens_cap"], json!(65536));
    }

    #[test]
    fn load_migrates_seed_version_5_to_include_gemini_helium_and_alias() {
        let legacy_v5 = json!({
            "version": 1,
            "seed_version": 5,
            "source": "panel",
            "platform": "google",
            "allow_third_party_models": true,
            "models": {
                "gemini-4-neon": {
                    "id": "gemini-4-neon",
                    "display_name": "Custom Neon",
                    "enabled": true,
                    "params": { "default_effort": "high" }
                }
            }
        });
        let (migrated, persisted) = load(Some(&legacy_v5), "2026-12-19T00:00:00Z");
        assert!(persisted.is_some());
        assert_eq!(migrated["seed_version"], json!(SEED_VERSION));
        assert_eq!(
            migrated["models"]["gemini-4-neon"]["display_name"],
            json!("Custom Neon")
        );
        assert_eq!(
            migrated["models"]["gemini-helium"]["display_name"],
            json!("Gemini Helium")
        );
        assert_eq!(
            migrated["models"]["gemini-helium"]["aliases"],
            json!(["gemini-4-helium"])
        );

        // Existing synced gemini-helium with empty aliases gets gemini-4-helium backfilled.
        let synced_v5 = json!({
            "version": 1,
            "seed_version": 5,
            "source": "google",
            "platform": "google",
            "models": {
                "gemini-helium": {
                    "id": "gemini-helium",
                    "display_name": "Gemini Helium",
                    "enabled": true,
                    "aliases": []
                }
            }
        });
        let (migrated2, _) = load(Some(&synced_v5), "2026-12-19T00:00:00Z");
        assert_eq!(
            migrated2["models"]["gemini-helium"]["aliases"],
            json!(["gemini-4-helium"])
        );
    }

    #[test]
    fn helium_and_gemini_4_helium_aliases_resolve_case_insensitively() {
        let policy = ModelPolicy::seed();
        let alias_map = policy.alias_map();
        for raw in [
            "gemini-helium",
            "gemini-Helium",
            "GEMINI-HELIUM",
            "gemini-4-helium",
            "gemini-4-Helium",
            "models/gemini-4-Helium",
            "gemini-vm/gemini-4-Helium",
        ] {
            assert!(
                is_default_supported(raw),
                "{raw} should be default supported"
            );
            assert!(
                is_gemini_model_enabled(&policy, raw, None),
                "{raw} should be enabled in seed policy"
            );
            let canon = resolve_canonical_model_id(&policy, raw);
            assert_eq!(canon.canonical_id, "gemini-helium", "canonical for {raw}");
            assert_eq!(canon.base_id, "gemini-helium", "base for {raw}");
            assert_eq!(canon.provider, "google");
            assert_eq!(quota_group_for_model(raw, None), "gemini");
        }

        assert_eq!(
            resolve_gemini_model_alias("gemini-4-Helium-high", &alias_map),
            "gemini-helium-high"
        );
        let tiered = resolve_canonical_model_id(&policy, "gemini-4-Helium-xhigh");
        assert_eq!(tiered.canonical_id, "gemini-helium");
        assert_eq!(tiered.implied_effort, Some("xhigh"));

        let available = vec![
            "gemini-helium-low".to_owned(),
            "gemini-helium-medium".to_owned(),
            "gemini-helium-high".to_owned(),
            "gemini-helium-xhigh".to_owned(),
        ];
        let empty_idx = Vec::new();
        let resolved = resolve_upstream_model(
            "gemini-4-Helium-high",
            &available,
            &empty_idx,
            &ResolveOpts {
                default_effort: Some("medium"),
                alias_map: &alias_map,
                ..ResolveOpts::default()
            },
        )
        .expect("gemini-4-Helium-high should resolve to gemini-helium-high");
        assert_eq!(resolved.public_id, "gemini-helium");
        assert_eq!(resolved.upstream_model, "gemini-helium-high");
        assert_eq!(resolved.resolved_effort, "high");
        assert_eq!(resolved.quota_group, "gemini");

        // Minimal clamps to lowest available upstream tier on agy accounts lacking minimal.
        let resolved_min = resolve_upstream_model(
            "gemini-4-helium-minimal",
            &available,
            &empty_idx,
            &ResolveOpts {
                default_effort: Some("medium"),
                alias_map: &alias_map,
                ..ResolveOpts::default()
            },
        )
        .expect("gemini-4-helium-minimal should clamp to gemini-helium-low");
        assert_eq!(resolved_min.upstream_model, "gemini-helium-low");

        // Thinking profile supports level mode and falls back to seed's 5 efforts when no custom row exists.
        let empty_policy = ModelPolicy {
            allow_third_party_models: true,
            rows: Vec::new(),
        };
        let tp = thinking_profile(&empty_policy, "gemini-4-Helium", None);
        assert!(tp.supported);
        assert_eq!(tp.mode, "level");
        assert_eq!(
            tp.supported_efforts,
            vec!["minimal", "low", "medium", "high", "xhigh"]
        );
        assert_eq!(tp.default_effort, "medium");

        // When an account also exposes `gemini-helium-minimal`, minimal resolves directly without clamping.
        let mut available_with_min = available.clone();
        available_with_min.push("gemini-helium-minimal".to_owned());
        let resolved_exact_min = resolve_upstream_model(
            "gemini-4-helium-minimal",
            &available_with_min,
            &empty_idx,
            &ResolveOpts {
                default_effort: Some("medium"),
                alias_map: &alias_map,
                ..ResolveOpts::default()
            },
        )
        .expect("gemini-4-helium-minimal should resolve directly when available");
        assert_eq!(resolved_exact_min.upstream_model, "gemini-helium-minimal");
    }

    #[test]
    fn gemini_policy_strip_and_base_checks_utf8_multibyte_does_not_panic() {
        use crate::gemini_policy::model_ids::{
            is_antigravity_claude_base, is_google_gemini_base, strip_antigravity_prefix,
        };
        assert_eq!(strip_antigravity_prefix("anti-中文模型"), "anti-中文模型");
        assert_eq!(
            strip_antigravity_prefix("anti-claude-opus-5-5"),
            "claude-opus-5-5"
        );
        assert!(!is_google_gemini_base("中文模型"));
        assert!(is_google_gemini_base("gemini-2.5-pro"));
        assert!(!is_antigravity_claude_base("中文模型"));
        assert!(!is_antigravity_claude_base("anti-中文模型"));
        assert!(is_antigravity_claude_base("anti-claude-opus-5-5"));
    }

    #[test]
    fn gemini_policy_canonicalize_claude_slug_utf8_multibyte_does_not_panic() {
        use crate::gemini_policy::policy::canonicalize_antigravity_claude_slug;
        assert_eq!(canonicalize_antigravity_claude_slug("中文模型"), "中文模型");
        assert_eq!(canonicalize_antigravity_claude_slug("a中文"), "a中文");
        assert_eq!(
            canonicalize_antigravity_claude_slug("anti-中文模型"),
            "anti-中文模型"
        );
        assert_eq!(
            canonicalize_antigravity_claude_slug("anti-claude-opus-5.5"),
            "anti-claude-opus-5-5"
        );
        assert_eq!(
            canonicalize_antigravity_claude_slug("ag-claude-sonnet-4.6"),
            "ag-claude-sonnet-4-6"
        );
    }

    #[test]
    fn gemini_model_switch_utf8_multibyte_does_not_panic() {
        use crate::gemini_policy::catalog::gemini_model_switch;
        let (policy_json, _) = load(None, "2026-12-30T00:00:00Z");
        let policy = ModelPolicy::from_json(&policy_json);
        let _ = gemini_model_switch(&policy, "中文模型", None);
        let _ = gemini_model_switch(&policy, "anti-中文模型", None);
        let _ = gemini_model_switch(&policy, "a中文", None);
    }
}
