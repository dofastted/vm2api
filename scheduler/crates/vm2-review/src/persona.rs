//! The crs-persona.mjs helpers the review modules call (identity/crs-persona.mjs:246-310,
//! :495-545, :559-580, :660-678, :729): system-text extraction, the auto-mode security-monitor
//! prompt, the official identity line and the customer's own ("parkable") system texts. Only the
//! read-only recognisers are here; the persona rewrite itself belongs to the dataplane.

use vm2_jscompat::json::{Value, to_js_string};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    JsString, contains, is_blank, join, sha256_hex, split_str, starts_with, to_lower, trim,
    trim_start, w,
};

use crate::node_consts_ext::crs_persona::{
    BUDGET_REMINDER_RE, CLAUDE_CODE_SECURITY_MONITOR_MARKERS, CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN,
    CLAUDE_CODE_SECURITY_MONITOR_PREFIX, CRS_OFFICIAL_CLI_SYSTEM, CRS_OFFICIAL_SYSTEM,
    KNOWN_OFFICIAL_SYSTEM_TEXTS, OFFICIAL_CC_IDENTITY_VARIANT_RE, REPLACED_CLIENT_IDENTITIES,
};

static BILLING_LINES: Re = Re::new(
    r"^[\t ]*x-anthropic-billing-header:[^\r\n]*(?:\r?\n|$)",
    "gim",
);
static BILLING_LINE: Re = Re::new(r"^\s*x-anthropic-billing-header:", "i");
static TRAILING_DOT: Re = Re::new(r"\.$", "");
static LINE_BREAK: Re = Re::new(r"\r?\n", "");

/// `String(x || '')` / `x?.text || ''` for a block text that is not a string.
fn text_of_truthy(v: Option<&Value>) -> JsString {
    match v {
        Some(v) if v.truthy() => to_js_string(v),
        _ => Vec::new(),
    }
}

/// :246 `systemToText(system)`.
pub fn system_to_text(system: Option<&Value>) -> JsString {
    let Some(system) = system.filter(|s| s.truthy()) else {
        return Vec::new();
    };
    match system {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            // `.map(b => typeof b === 'string' ? b : b?.text || '').filter(Boolean)`: the filter
            // sees the raw values, so a truthy text whose `String()` is empty (`[]`) still counts.
            let parts: Vec<JsString> = blocks
                .iter()
                .filter_map(|b| match b {
                    Value::String(s) => (!s.is_empty()).then(|| s.clone()),
                    other => other.get("text").filter(|t| t.truthy()).map(to_js_string),
                })
                .collect();
            join(&parts, &w("\n"))
        }
        other => text_of_truthy(other.get("text")),
    }
}

/// :258 `eachSystemText(system)`: the non-blank string texts.
pub fn each_system_text(system: Option<&Value>) -> Vec<&[u16]> {
    let Some(system) = system.filter(|s| s.truthy()) else {
        return Vec::new();
    };
    let nonblank = |t: &[u16]| !is_blank(t);
    match system {
        Value::String(s) => {
            if nonblank(s) {
                vec![s.as_slice()]
            } else {
                Vec::new()
            }
        }
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.as_slice()),
                other => other.get_str("text"),
            })
            .filter(|t| nonblank(t))
            .collect(),
        other => other
            .get_str("text")
            .filter(|t| nonblank(t))
            .into_iter()
            .collect(),
    }
}

/// :280 `findClaudeSecurityMonitorPrompt(system)`: the auto-mode classifier system block.
pub fn find_claude_security_monitor_prompt(system: Option<&Value>) -> Option<&[u16]> {
    let prefix = w(CLAUDE_CODE_SECURITY_MONITOR_PREFIX);
    let markers: Vec<JsString> = CLAUDE_CODE_SECURITY_MONITOR_MARKERS
        .iter()
        .map(|m| w(m))
        .collect();
    each_system_text(system).into_iter().find(|text| {
        text.len() >= CLAUDE_CODE_SECURITY_MONITOR_MIN_LEN
            && starts_with(trim_start(text), &prefix)
            && markers.iter().all(|m| contains(text, m))
    })
}

/// :299 `hasOfficialClaudeIdentityVariant(text)`.
pub fn has_official_claude_identity_variant(raw: &[u16]) -> bool {
    contains(raw, &w(CRS_OFFICIAL_SYSTEM))
        || contains(raw, &w(CRS_OFFICIAL_CLI_SYSTEM))
        || OFFICIAL_CC_IDENTITY_VARIANT_RE.test(raw)
}

/// :305 `hasOfficialClaudeLine(system)`.
pub fn has_official_claude_line(system: Option<&Value>) -> bool {
    has_official_claude_identity_variant(&system_to_text(system))
}

/// :495 `extractSystemTexts(system)` (non-string truthy block texts become `String(text)`).
fn extract_system_texts(system: Option<&Value>) -> Vec<JsString> {
    let Some(system) = system.filter(|s| s.truthy()) else {
        return Vec::new();
    };
    match system {
        Value::String(s) => vec![s.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b {
                Value::String(s) => s.clone(),
                other => text_of_truthy(other.get("text")),
            })
            .filter(|t| !is_blank(t))
            .collect(),
        Value::Object(_) => system
            .get_str("text")
            .map(<[u16]>::to_vec)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// :505 `isBillingLine(text)`.
fn is_billing_line(text: &[u16]) -> bool {
    BILLING_LINE.test(text)
}

/// :524 `isStandaloneClientIdentity(text)`.
fn is_standalone_client_identity(text: &[u16]) -> bool {
    let t = to_lower(&TRAILING_DOT.replace(trim(text), &[]));
    REPLACED_CLIENT_IDENTITIES.iter().any(|id| t == w(id))
}

/// :541 `isKnownOfficialSystemText(text)`: blank / billing-only, a client identity line, or a
/// complete known official block (compared by length + SHA-256).
pub fn is_known_official_system_text(text: &[u16]) -> bool {
    let t = trim(text);
    if t.is_empty()
        || LINE_BREAK
            .split_plain(t)
            .iter()
            .all(|line| is_blank(line) || is_billing_line(line))
    {
        return true;
    }
    if is_standalone_client_identity(t) {
        return true;
    }
    KNOWN_OFFICIAL_SYSTEM_TEXTS
        .iter()
        .any(|&(len, hash)| t.len() == len && sha256_hex(t) == hash)
}

/// :568 `stripLeakyClientText(text)`: billing lines and standalone identity lines removed.
pub fn strip_leaky_client_text(text: &[u16]) -> JsString {
    let stripped = BILLING_LINES.replace(text, &[]);
    let lines: Vec<&[u16]> = split_str(&stripped, &w("\n"))
        .into_iter()
        .filter(|line| !is_standalone_client_identity(line))
        .collect();
    trim(&join(&lines, &w("\n"))).to_vec()
}

/// :550 `dropRewriteSourceText(text)` with the default options.
fn drop_rewrite_source_text(text: &[u16]) -> JsString {
    let next = strip_leaky_client_text(text);
    if next.is_empty() || is_known_official_system_text(&next) {
        return Vec::new();
    }
    next
}

/// :670 `collapseRepeatedBudgetReminders(text, state)`: only the first budget reminder stays.
fn collapse_repeated_budget_reminders(text: &[u16], seen: &mut bool) -> JsString {
    if !contains(text, &w("total_tokens")) {
        return text.to_vec();
    }
    BUDGET_REMINDER_RE.replace_with(text, |m| {
        if *seen {
            Vec::new()
        } else {
            *seen = true;
            m.text(text).to_vec()
        }
    })
}

/// :729 `parkableSystemTexts(system)`: the caller's system texts without billing/identity lines,
/// known official blocks and repeated budget reminders.
pub fn parkable_system_texts(system: Option<&Value>) -> Vec<JsString> {
    let mut kept = Vec::new();
    let mut seen = false;
    for raw in extract_system_texts(system) {
        let cleaned = drop_rewrite_source_text(&raw);
        if cleaned.is_empty() {
            continue;
        }
        let collapsed = collapse_repeated_budget_reminders(&cleaned, &mut seen);
        let text = if collapsed == cleaned {
            cleaned
        } else {
            trim(&collapsed).to_vec()
        };
        if !text.is_empty() {
            kept.push(text);
        }
    }
    kept
}
