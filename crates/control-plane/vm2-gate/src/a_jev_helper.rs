use vm2_jscompat::json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, starts_with, trim, w};
use vm2_review::distill::{DEFAULT_DETECT_SCAN, LEGACY_PROMPT_SCAN, PromptScan};

pub const JEV_HELPER_EXEMPT_ENV: &str = "VM2_A_JEV_HELPER_EXEMPT";
pub const JEV_DISTILL_OFFICIAL_ENV: &str = "VM2_A_JEV_DISTILL_OFFICIAL";
pub const DISTILL_LEGACY_SCAN_ENV: &str = "VM2API_DISTILL_LEGACY_SCAN";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct APatches {
    pub helper_exempt: bool,
    pub distill_official: bool,
    pub distill_latest_turn: bool,
}

fn env_on(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    )
}

impl APatches {
    pub const OFF: APatches = APatches {
        helper_exempt: false,
        distill_official: false,
        distill_latest_turn: false,
    };

    pub fn from_values(
        helper_exempt: Option<&str>,
        distill_official: Option<&str>,
        legacy_scan: Option<&str>,
    ) -> Self {
        APatches {
            helper_exempt: helper_exempt.is_some_and(env_on),
            distill_official: distill_official.is_some_and(env_on),
            // Set: only 1/true/on/yes keeps legacy scan; unset also keeps legacy scan.
            distill_latest_turn: legacy_scan.is_some_and(|v| !env_on(v)),
        }
    }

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

    pub fn distill_scan(&self) -> PromptScan {
        if self.distill_latest_turn {
            DEFAULT_DETECT_SCAN
        } else {
            LEGACY_PROMPT_SCAN
        }
    }
}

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
pub const HELPER_MAX_TOKENS: f64 = 200_000.0;
const HELPER_TURN_MAX_CHARS: usize = 64_000;

static BILLING_PREFIX: Re = Re::new(r"^x-anthropic-billing-header:", "i");
static PERSONA_PREFIX: Re = Re::new(
    r"^You are (Claude Code, Anthropic's official CLI for Claude|a Claude agent, built on Anthropic's Claude Agent SDK)",
    "",
);
static FORMAT_BLOCK: Re = Re::new(r"^Output only the (title|label)", "");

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

fn max_tokens_ok(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Number(n)) if n.is_finite() && n.fract() == 0.0 && *n >= 1.0 && *n <= HELPER_MAX_TOKENS)
}

/// Matches Claude Code helper side requests by shape only; callers must verify `official` first.
pub fn is_claude_code_helper_side_query(body: &Value) -> bool {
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
    let turn: JsString = match messages[0].get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = JsString::new();
            for b in parts {
                if matches!(b.get("type"), Some(Value::String(t)) if t == &w("text")) {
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

pub fn distill_only_finding(fields: &vm2_jscompat::json::Object) -> bool {
    match fields.get("categories") {
        Some(Value::Array(a)) if !a.is_empty() => a
            .iter()
            .all(|c| matches!(c, Value::String(s) if s == &w("distill"))),
        _ => matches!(fields.get("category"), Some(Value::String(s)) if s == &w("distill")),
    }
}
