//! A-cluster patches 17 / 17b (vm2api 1.5.140 `0338e54f` / `3a88baa3`, `intercept-gate.mjs`
//! `isClaudeCodeHelperSideQuery`) and the gate's distill scan scope (the downstream fork `98bc460`,
//! `distill-detect.mjs` `gateDistillScan`). All three are A-cluster only and **off by default**, so
//! the the main deployment gate is unchanged unless the process environment turns them on:
//!
//! * `VM2_A_JEV_HELPER_EXEMPT` = `1` / `true` / `on` / `yes` (patch 17 + 17b): a verified official
//!   Claude Code helper side request (session title, subagent label, background-command summary,
//!   status card, progress label) is not reviewed again. A running device cooldown or device ban
//!   still holds (the same hold as the auto-mode classifier); every other stage is skipped and the
//!   decision is `pass` by `helper`. 1.5.140 runs this right after its stored-ban checks and the
//!   classifier pass, before every rule / JEV stage.
//! * `VM2_A_JEV_DISTILL_OFFICIAL` = `1` / `true` / `on` / `yes` (patch 17, user 12-08 「官方 Claude
//!   Code 流量不判蒸馏」): a JEV finding whose categories are all `distill` does not refuse verified
//!   official traffic; it passes by `jev` with keyword `distill_official`. Other categories and
//!   unofficial traffic are judged as before; regex distill rules are unchanged.
//! * `VM2API_DISTILL_LEGACY_SCAN` (name and values from the downstream fork `98bc460` `gateDistillScan`):
//!   set to `1` / `true` / `on` / `yes` = the whole conversation with tool results
//!   (`LEGACY_PROMPT_SCAN`, the fork scan); set to anything else = the 1.5.140 scan (latest user
//!   turn, no tool results), as in the downstream fork. Only *unset* differs: the downstream fork then uses the 1.5.140
//!   scan, here the fork scan (the main deployment unchanged). **The A cluster sets
//!   `VM2API_DISTILL_LEGACY_SCAN=0`.**
//!
//! The switches are read once per process ([`APatches::from_env`]) into every
//! [`crate::GateConfig`]; tests set [`crate::GateConfig::a`] directly.

use vm2_jscompat::json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, starts_with, trim, w};
use vm2_review::distill::{DEFAULT_DETECT_SCAN, LEGACY_PROMPT_SCAN, PromptScan};

/// Process switch of patch 17 + 17b (helper side requests skip the review).
pub const JEV_HELPER_EXEMPT_ENV: &str = "VM2_A_JEV_HELPER_EXEMPT";
/// Process switch of patch 17's second half (distill-only JEV findings pass official traffic).
pub const JEV_DISTILL_OFFICIAL_ENV: &str = "VM2_A_JEV_DISTILL_OFFICIAL";
/// the downstream fork's distill scan switch (`gateDistillScan`), see the module docs for the default.
pub const DISTILL_LEGACY_SCAN_ENV: &str = "VM2API_DISTILL_LEGACY_SCAN";

/// The A-cluster gate switches (all off = the the main deployment gate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct APatches {
    /// Patch 17 / 17b: [`is_claude_code_helper_side_query`] on official traffic passes unreviewed.
    pub helper_exempt: bool,
    /// Patch 17: a distill-only JEV block on official traffic is a pass.
    pub distill_official: bool,
    /// `98bc460`: the gate's distill checks scan the latest user turn without tool results.
    pub distill_latest_turn: bool,
}

fn env_on(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    )
}

impl APatches {
    /// All switches off (the the main deployment gate).
    pub const OFF: APatches = APatches {
        helper_exempt: false,
        distill_official: false,
        distill_latest_turn: false,
    };

    /// From explicit environment values (`None` = unset).
    pub fn from_values(
        helper_exempt: Option<&str>,
        distill_official: Option<&str>,
        legacy_scan: Option<&str>,
    ) -> Self {
        APatches {
            helper_exempt: helper_exempt.is_some_and(env_on),
            distill_official: distill_official.is_some_and(env_on),
            // Set: the downstream fork's rule (only 1/true/on/yes keeps the legacy scan). Unset: legacy.
            distill_latest_turn: legacy_scan.is_some_and(|v| !env_on(v)),
        }
    }

    /// The process environment, read once.
    pub fn from_env() -> Self {
        static CELL: std::sync::OnceLock<APatches> = std::sync::OnceLock::new();
        *CELL.get_or_init(|| {
            let get = |k: &str| std::env::var(k).ok();
            APatches::from_values(
                get(JEV_HELPER_EXEMPT_ENV).as_deref(),
                get(JEV_DISTILL_OFFICIAL_ENV).as_deref(),
                get(DISTILL_LEGACY_SCAN_ENV).as_deref(),
            )
        })
    }

    /// The scan the gate's distill checks use (`gateDistillScan()`).
    pub fn distill_scan(&self) -> PromptScan {
        if self.distill_latest_turn {
            // LATEST_TURN_SCAN = { latestOnly: true, includeToolResults: false }
            DEFAULT_DETECT_SCAN
        } else {
            LEGACY_PROMPT_SCAN
        }
    }
}

/// `HELPER_PROMPT_PREFIXES` (intercept-gate.mjs, patch 17).
const HELPER_PROMPT_PREFIXES: [&str; 8] = [
    "You are naming a coding session",
    "You name coding-agent sessions",
    "You write short session titles",
    "You are coming up with a succinct title",
    "You explain one background shell command",
    "You design the live status widget",
    "You write a 3-5 word progress label",
    "# Task\nLabel the delegated work",
];
/// Patch 17b: 2.1.337 sends title side queries with max_tokens 128000 (the model cap); 17 had 4096.
pub const HELPER_MAX_TOKENS: f64 = 200_000.0;
const HELPER_TURN_MAX_CHARS: usize = 64_000;

static BILLING_PREFIX: Re = Re::new(r"^x-anthropic-billing-header:", "i");
static PERSONA_PREFIX: Re = Re::new(
    r"^You are (Claude Code, Anthropic's official CLI for Claude|a Claude agent, built on Anthropic's Claude Agent SDK)",
    "",
);
static FORMAT_BLOCK: Re = Re::new(r"^Output only the (title|label)", "");

/// `helperSystemTexts(system)`: a string system, or the string / text-block entries of an array.
fn helper_system_texts(system: Option<&Value>) -> Vec<JsString> {
    match system {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => match (o.get("type"), o.get("text")) {
                    (Some(Value::String(t)), Some(Value::String(text))) if t == &w("text") => {
                        Some(text.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `Number.isInteger(v) && v >= 1 && v <= HELPER_MAX_TOKENS`.
fn max_tokens_ok(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(n)) if n.is_finite() && n.fract() == 0.0 && *n >= 1.0 && *n <= HELPER_MAX_TOKENS)
}

/// intercept-gate.mjs (patch 17 / 17b) `isClaudeCodeHelperSideQuery(body)`: one of Claude Code's
/// own helper side requests, by its fixed shape only (one of the helper prompts right after the
/// billing line / persona, at most one fixed format block after it, one user turn, max_tokens
/// 1..=200000, no tools or only the status card's `_respond`). Callers check `official` first.
pub fn is_claude_code_helper_side_query(body: &Value) -> bool {
    // `!body || typeof body !== 'object'` (an array is an object: every field read is undefined).
    if !body.is_object_like() {
        return false;
    }
    if !max_tokens_ok(body.get("max_tokens")) {
        return false;
    }
    let empty = Vec::new();
    let tools = match body.get("tools") {
        None | Some(Value::Null) => &empty,
        Some(Value::Array(a)) => a,
        Some(_) => return false,
    };
    if tools.len() > 1
        || (tools.len() == 1
            && !matches!(tools[0].get("name"), Some(Value::String(n)) if n == &w("_respond")))
    {
        return false;
    }
    let messages = match body.get("messages") {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    };
    if messages.len() != 1
        || !matches!(messages[0].get("role"), Some(Value::String(r)) if r == &w("user"))
    {
        return false;
    }
    // typeof c === 'string' ? c : Array.isArray(c) ? c.map(b => b?.type === 'text' ? b.text : '').join('') : ''
    let turn: JsString = match messages[0].get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = JsString::new();
            for b in parts {
                if matches!(b.get("type"), Some(Value::String(t)) if t == &w("text")) {
                    // `[...].join('')` turns undefined / null into '' and stringifies the rest.
                    match b.get("text") {
                        None | Some(Value::Null) => {}
                        Some(v) => out.extend(vm2_jscompat::json::to_js_string(v)),
                    }
                }
            }
            out
        }
        _ => JsString::new(),
    };
    if turn.is_empty() || turn.len() > HELPER_TURN_MAX_CHARS {
        return false;
    }
    let texts: Vec<JsString> = helper_system_texts(body.get("system"))
        .iter()
        .map(|t| trim(t).to_vec())
        .collect();
    if texts.is_empty() || texts.len() > 4 {
        return false;
    }
    let mut i = 0;
    if texts.get(i).is_some_and(|t| BILLING_PREFIX.test(t)) {
        i += 1;
    }
    if texts.get(i).is_some_and(|t| PERSONA_PREFIX.test(t)) {
        i += 1;
    }
    let Some(prompt) = texts.get(i).filter(|p| !p.is_empty()) else {
        return false;
    };
    if !HELPER_PROMPT_PREFIXES
        .iter()
        .any(|p| starts_with(prompt, &w(p)))
    {
        return false;
    }
    let rest = &texts[i + 1..];
    rest.is_empty() || (rest.len() == 1 && FORMAT_BLOCK.test(&rest[0]))
}

/// Patch 17: `categories.length > 0 && categories.every(c => c === 'distill')` with 1.5.140's
/// `categories` (`verdict.categories` when a non-empty array, else `[verdict.category || 'safety']`).
pub fn distill_only_finding(fields: &vm2_jscompat::json::Object) -> bool {
    match fields.get("categories") {
        Some(Value::Array(a)) if !a.is_empty() => a
            .iter()
            .all(|c| matches!(c, Value::String(s) if s == &w("distill"))),
        _ => matches!(fields.get("category"), Some(Value::String(s)) if s == &w("distill")),
    }
}
