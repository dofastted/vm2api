//! Execution slots are the concurrent requests a node can accept. Session limits are independent.
use serde_json::{Value, json};
use std::sync::LazyLock;

pub static STANDARD: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../config/capacity-defaults.json"))
        .expect("embedded capacity defaults")
});

fn bounds(plan: &str, field: &str) -> (u64, u64) {
    match field {
        "max_subagents_per_session" => (0, 20),
        "sticky_overflow" => (0, 20),
        "session_slots" => (1, 20),
        "max_concurrency" if plan.starts_with("gemini_") => (1, 64),
        _ => (1, 256),
    }
}

pub fn prefix(vendor: &str) -> Option<&'static str> {
    match vendor {
        "anthropic" => Some("anthropic_"),
        "openai" => Some("openai_"),
        "google" => Some("gemini_"),
        _ => None,
    }
}

pub fn presets(table: &Value) -> Value {
    let mut choices = json!({});
    for vendor in super::vendors::NAMES {
        let prefix = prefix(vendor).expect("known capacity vendor");
        let mut standard = json!({});
        let mut high = json!({});
        let mut current = json!({});
        for (plan, row) in STANDARD.as_object().expect("capacity table") {
            if !plan.starts_with(prefix) {
                continue;
            }
            standard[plan] = row.clone();
            high[plan] = row.clone();
            for (field, value) in row.as_object().expect("capacity row") {
                if matches!(
                    field.as_str(),
                    "max_concurrency"
                        | "session_slots"
                        | "max_sessions"
                        | "max_subagents_per_session"
                ) {
                    let max = bounds(plan, field).1;
                    high[plan][field] =
                        json!((value.as_u64().expect("capacity value") * 2).min(max));
                }
                current[plan][field] = json!(table[plan][field].as_f64().map(|n| n as u64));
            }
        }
        let selected = if current == standard {
            "standard"
        } else if current == high {
            "high_concurrency"
        } else {
            "custom"
        };
        choices[vendor] = json!({"current":selected,"standard":standard,"high_concurrency":high});
    }
    choices
}

pub fn validate(table: &Value) -> Result<(), String> {
    let rows = STANDARD.as_object().expect("capacity table");
    if table.as_object().map(|m| m.len()) != Some(rows.len()) {
        return Err("请提交完整的套餐默认值".into());
    }
    for (key, row) in rows {
        let fields = row.as_object().expect("capacity fields");
        if table[key].as_object().map(|m| m.len()) != Some(fields.len()) {
            return Err(format!("{key} 参数不完整"));
        }
        for field in fields.keys() {
            let (min, max) = bounds(key, field);
            if !table[key][field]
                .as_f64()
                .is_some_and(|v| v.fract() == 0. && (min as f64..=max as f64).contains(&v))
            {
                return Err(format!("{key} 的 {field} 应为 {min} 至 {max} 的整数"));
            }
        }
    }
    Ok(())
}

pub fn table(routing: &Value) -> &Value {
    routing.get("capacity_defaults").unwrap_or(&STANDARD)
}

fn first(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| {
            v.pointer(k)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_")
}

pub fn claude_key(vm: &Value, account: Option<&Value>) -> &'static str {
    let account = account.unwrap_or(&Value::Null);
    let mut rate = first(vm, &["/claude/rate_limit_tier", "/rate_limit_tier"]);
    if rate.is_empty() {
        rate = first(account, &["/unified/rate_limit_tier", "/rate_limit_tier"]);
    }
    let mut plan = first(
        vm,
        &[
            "/claude/subscription_type",
            "/subscription_type",
            "/claude/account_tier",
            "/account_tier",
            "/plan_tier",
        ],
    );
    if plan.is_empty() || plan == "default" {
        plan = first(account, &["/unified/account_tier", "/account_tier"]);
    }
    for name in [rate, plan] {
        if name.contains("max_20x") || matches!(name.as_str(), "20x" | "ultra" | "claude_ultra") {
            return "anthropic_ultra";
        }
        if name.contains("max_5x") || matches!(name.as_str(), "5x" | "max" | "claude_max") {
            return "anthropic_max";
        }
    }
    "anthropic_pro"
}

pub fn openai_key(vm: &Value) -> &'static str {
    match first(
        vm,
        &[
            "/codex/plan_type",
            "/codex/chatgpt_plan_type",
            "/codex/usage/plan_type",
            "/plan_type",
            "/chatgpt_plan_type",
            "/account_tier",
        ],
    )
    .as_str()
    {
        "prolite" | "pro_lite" | "pro_100" => "openai_pro_lite",
        "pro" | "pro_200" => "openai_pro",
        "promax" | "pro_max" | "pro_ultra" | "proultra" | "pro_500" => "openai_pro_ultra",
        _ => "openai_plus",
    }
}

pub fn gemini_key(env: &Value) -> &'static str {
    let id = first(env, &["/account/plan_id", "/plan_id"]);
    let plan = first(env, &["/account/plan", "/plan"]);
    match id.as_str() {
        "g1_ultra_tier" | "ultra_200" => "gemini_ultra_200",
        "g1_ultra_lite_tier" | "ultra_100" => "gemini_ultra_100",
        "g1_pro_tier" | "pro" => "gemini_pro",
        _ if plan.contains("ultra") && (plan.contains("200") || plan.contains("20x")) => {
            "gemini_ultra_200"
        }
        _ if plan.contains("ultra") => "gemini_ultra_100",
        _ if plan.split('_').any(|p| p == "pro") => "gemini_pro",
        _ => "gemini_starter",
    }
}

/// A false marker identifies a cached default. Older unmarked explicit numbers are
/// conservatively pinned, even when equal to today's default.
fn pinned<'a>(
    vm: &'a Value,
    field: &str,
    camel: &str,
    flag: &str,
    flat_flag: &str,
) -> Option<&'a Value> {
    let policy = &vm["policy"];
    let marker = policy.get(flag).or_else(|| vm.get(flat_flag)).or_else(|| {
        if field == "max_concurrency" {
            vm.get("concurrency_override")
        } else {
            None
        }
    });
    if marker.is_some_and(|m| m == false || m.as_f64() == Some(0.)) {
        return None;
    }
    [policy.get(camel), policy.get(field), vm.get(field)]
        .into_iter()
        .flatten()
        .find(|v| {
            v.as_f64().is_some_and(|n| {
                n.fract() == 0. && (n > 0. || (n == 0. && field == "max_subagents_per_session"))
            })
        })
}

pub struct Capacity<'a> {
    pub defaults: &'a Value,
    pub concurrency: Option<&'a Value>,
    pub sessions: Option<&'a Value>,
    pub subagents: Option<&'a Value>,
}

/// Older scheduler inputs used the OpenAI spelling for Claude session seats.
/// An explicit return to inheritance on the canonical field supersedes that alias.
pub fn claude_sessions(vm: &Value) -> Option<&Value> {
    let canonical = pinned(
        vm,
        "session_slots",
        "sessionSlots",
        "sessionSlotsOverride",
        "session_slots_override",
    );
    if canonical.is_some()
        || vm["policy"]["sessionSlotsOverride"].is_boolean()
        || vm["session_slots_override"].is_boolean()
    {
        return canonical;
    }
    pinned(
        vm,
        "max_sessions",
        "maxSessions",
        "sessionsOverride",
        "max_sessions_override",
    )
}

impl<'a> Capacity<'a> {
    pub fn resolve(
        routing: &'a Value,
        vm: &'a Value,
        account: Option<&'a Value>,
        codex: bool,
    ) -> Self {
        let key = if codex {
            openai_key(vm)
        } else {
            claude_key(vm, account)
        };
        let concurrency = pinned(
            vm,
            "max_concurrency",
            "maxConcurrency",
            "concurrencyOverride",
            "max_concurrency_override",
        )
        .or_else(|| {
            let acc = account.filter(|a| {
                !codex
                    && (a["concurrency_override"] == true
                        || a["concurrency_override"].as_f64() == Some(1.))
            })?;
            acc.get("max_concurrency")
                .filter(|v| v.as_f64().is_some_and(|n| n > 0.))
        });
        Self {
            defaults: &table(routing)[key],
            concurrency,
            sessions: if codex { None } else { claude_sessions(vm) },
            subagents: pinned(
                vm,
                "max_subagents_per_session",
                "maxSubagentsPerSession",
                "maxSubagentsPerSessionOverride",
                "max_subagents_per_session_override",
            ),
        }
    }

    pub fn max_concurrency(&self) -> &Value {
        self.concurrency
            .unwrap_or(&self.defaults["max_concurrency"])
    }

    pub fn project(&self, summary: &mut Value, codex: bool) {
        summary["max_concurrency"] = self.max_concurrency().clone();
        summary["max_concurrency_override"] = self.concurrency.is_some().into();
        if !codex {
            summary["session_slots"] = self
                .sessions
                .unwrap_or(&self.defaults["session_slots"])
                .clone();
            summary["session_slots_override"] = self.sessions.is_some().into();
            summary["max_subagents_per_session"] = self
                .subagents
                .unwrap_or(&self.defaults["max_subagents_per_session"])
                .clone();
            summary["max_subagents_per_session_override"] = self.subagents.is_some().into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_and_inheritance_survive_default_changes() {
        validate(&STANDARD).unwrap();
        for (plan, n) in [
            ("team", 3),
            ("self_serve_business_prolite", 3),
            ("prolite", 15),
            ("pro", 30),
            ("promax", 60),
        ] {
            assert_eq!(
                STANDARD[openai_key(&json!({"plan_type":plan}))]["max_concurrency"],
                n
            );
        }
        for (id, n) in [("g1-ultra-lite-tier", 10), ("g1-ultra-tier", 20)] {
            assert_eq!(
                STANDARD[gemini_key(&json!({"account":{"plan_id":id,"plan":"Google AI Ultra"}}))]["max_sessions"],
                n
            );
        }
        let vm = json!({"claude":{"rate_limit_tier":"default_claude_max_20x"},"policy":{"maxConcurrency":4,"concurrencyOverride":false,"sessionSlots":7,"maxSubagentsPerSession":0}});
        let mut view = json!({});
        Capacity::resolve(&Value::Null, &vm, None, false).project(&mut view, false);
        assert_eq!(view["max_concurrency"], 12);
        assert_eq!(view["session_slots"], 7);
        assert_eq!(view["max_subagents_per_session"], 0);
        assert_eq!(view["session_slots_override"], true);
    }
}
