//! What counts as one violation for the local device cooldown (policy-strike.mjs
//! `policyStrikeIdentity`), the title-copy variant the gate uses (intercept-gate.mjs:94
//! `requestStrikeIdentity`), and the rollout modes and cooldown constants (policy-rollout.mjs).

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, eq_str, join, split_str, trim};

use crate::distill::normalize_text;
use crate::document::{policy_document, read_policy_document};
use crate::node_consts::policy_strike::RETRY_NUDGE;
use crate::refusal::{ask_grams, encode_signature, refusal_signature};
use crate::session_title::session_title_description;

pub const STRIKE_TEXT_MIN: usize = 64;
pub const FOLDED_ASK_MIN: usize = 8;
const MAX_HEADS: usize = 32;

/// policy-rollout.mjs `POLICY_MODES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyMode {
    Off,
    Shadow,
    Enforce,
}

impl PolicyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PolicyMode::Off => "off",
            PolicyMode::Shadow => "shadow",
            PolicyMode::Enforce => "enforce",
        }
    }

    /// `isPolicyRolloutActive(mode)`.
    pub fn rollout_active(self) -> bool {
        matches!(self, PolicyMode::Shadow | PolicyMode::Enforce)
    }
}

/// policy-rollout.mjs `resolvePolicyMode(cfg, env)`: `env` is `VM2_POLICY_MODE` (`None` = unset),
/// `cfg_mode` is `cfg.policy_mode`.
pub fn resolve_policy_mode(cfg_mode: Option<&Value>, env: Option<&str>) -> PolicyMode {
    let env_v = env.map(Value::str);
    let value = env_v.as_ref().or(cfg_mode.filter(|v| !v.is_nullish()));
    let mode = match value {
        Some(Value::String(s)) => vm2_jscompat::string::to_lower(trim(s)),
        _ => Vec::new(),
    };
    if eq_str(&mode, "shadow") {
        PolicyMode::Shadow
    } else if eq_str(&mode, "enforce") {
        PolicyMode::Enforce
    } else {
        PolicyMode::Off
    }
}

/// policy-rollout.mjs `LOCAL_COOLDOWN_CONFIG`.
pub mod local_cooldown {
    pub const DISTINCT_FINGERPRINTS_THRESHOLD: u32 = 2;
    pub const WINDOW_MS: i64 = 60 * 60 * 1000;
    pub const COOLDOWN_MS: i64 = 30 * 60 * 1000;
    pub const MAX_FINGERPRINTS_RECORDED: usize = 10;
    pub const MAX_ROWS: usize = 1000;
}

/// policy-rollout.mjs `UPSTREAM_REFUSAL_COOLDOWN_MS`.
pub const UPSTREAM_REFUSAL_COOLDOWN_MS: i64 = 30 * 60 * 1000;

/// `{ fingerprint, signature, grams, ask, heads }` (+ `sessionTitle` for a title copy).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrikeIdentity {
    pub fingerprint: String,
    pub signature: Option<String>,
    pub grams: Option<String>,
    pub ask: Option<String>,
    pub heads: Vec<String>,
    pub session_title: bool,
}

impl StrikeIdentity {
    pub fn to_value(&self) -> Value {
        let opt = |v: &Option<String>| v.as_deref().map_or(Value::Null, Value::str);
        let mut o = Object::new();
        o.set("fingerprint", Value::str(&self.fingerprint));
        o.set("signature", opt(&self.signature));
        o.set("grams", opt(&self.grams));
        o.set("ask", opt(&self.ask));
        o.set(
            "heads",
            Value::Array(self.heads.iter().map(|h| Value::str(h)).collect()),
        );
        if self.session_title {
            o.set("sessionTitle", Value::Bool(true));
        }
        Value::Object(o)
    }
}

fn is_nudge(line: &[u16]) -> bool {
    RETRY_NUDGE.test(trim(line))
}

/// `distinctLines(text)`.
fn distinct_lines(text: &[u16]) -> JsString {
    let mut seen: Vec<JsString> = Vec::new();
    let mut kept: Vec<&[u16]> = Vec::new();
    for line in split_str(text, &[0x0A]) {
        let key = normalize_text(line);
        if key.is_empty() || is_nudge(line) || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        kept.push(line);
    }
    if kept.is_empty() {
        text.to_vec()
    } else {
        join(&kept, &[0x0A])
    }
}

/// `requestLines(doc)`.
fn request_lines(current: &[u16]) -> Vec<&[u16]> {
    let mut lines = split_str(current, &[0x0A]);
    while lines.len() > 1 {
        let last = lines[lines.len() - 1];
        if trim(last).is_empty() || is_nudge(last) {
            lines.pop();
        } else {
            break;
        }
    }
    lines
}

fn sha256_hex_units(text: &[u16]) -> String {
    vm2_jscompat::string::sha256_hex(text)
}

/// `askKey(lines)`.
fn ask_key(lines: &[&[u16]]) -> Option<String> {
    let text = normalize_text(&distinct_lines(&join(lines, &[0x0A])));
    if text.len() < FOLDED_ASK_MIN || RETRY_NUDGE.test(&text) {
        return None;
    }
    Some(sha256_hex_units(&text)[..32].to_string())
}

/// `policyStrikeIdentity(policyDocument)`: `None` when the text is not a policy document or the
/// ask is empty.
pub fn policy_strike_identity(document: &[u16]) -> Option<StrikeIdentity> {
    let doc = read_policy_document(document)?;
    let current = doc
        .get("current_user_request")
        .and_then(Value::as_str)
        .unwrap_or(&[])
        .to_vec();
    let lines = request_lines(&current);
    let cur = normalize_text(&distinct_lines(&join(&lines, &[0x0A])));
    let text = if cur.len() >= STRIKE_TEXT_MIN {
        cur
    } else {
        let mut parts: Vec<JsString> = doc
            .get("prior_user_requests")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| normalize_text(v.as_str().unwrap_or(&[])))
                    .collect()
            })
            .unwrap_or_default();
        parts.push(cur);
        let kept: Vec<JsString> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        join(&kept, &[0x0A])
    };
    if text.is_empty() {
        return None;
    }
    let mut heads: Vec<String> = Vec::new();
    let mut end = 1;
    while end < lines.len() && heads.len() < MAX_HEADS {
        if !trim(lines[end - 1]).is_empty() {
            if let Some(k) = ask_key(&lines[..end]) {
                if !heads.contains(&k) {
                    heads.push(k);
                }
            }
        }
        end += 1;
    }
    Some(StrikeIdentity {
        fingerprint: format!("ask:{}", sha256_hex_units(&text)),
        signature: encode_signature(refusal_signature(&text).as_deref()),
        grams: ask_grams(&text),
        ask: ask_key(&lines),
        heads,
        session_title: false,
    })
}

/// intercept-gate.mjs:94 `requestStrikeIdentity(document, source)`: a recognized session-title
/// copy counts by its description, marked `sessionTitle`.
pub fn request_strike_identity(document: &[u16], source: Option<&Value>) -> Option<StrikeIdentity> {
    let Some(description) = session_title_description(source) else {
        return policy_strike_identity(document);
    };
    let mut msg = Object::new();
    msg.set("role", Value::str("user"));
    msg.set("content", Value::String(description));
    let mut body = Object::new();
    body.set("messages", Value::Array(vec![Value::Object(msg)]));
    let body = Value::Object(body);
    let doc = policy_document(Some(&body), Some(&body), true);
    policy_strike_identity(&doc).map(|mut id| {
        id.session_title = true;
        id
    })
}
