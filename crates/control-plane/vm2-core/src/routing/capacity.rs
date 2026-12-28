//! Execution slots are the concurrent requests a node can accept. Session limits are independent.
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::LazyLock;

pub static STANDARD: LazyLock<Value> = LazyLock::new(|| {
    let mut rows: Value =
        serde_json::from_str(include_str!("../../../../../config/capacity-defaults.json"))
            .expect("embedded capacity defaults");
    // The JSON is also a versioned Gemini host payload. WS policy belongs to the control plane.
    for (key, target) in [
        ("openai_plus", 2),
        ("openai_pro_lite", 5),
        ("openai_pro", 10),
        ("openai_pro_ultra", 15),
        ("openai_business_premium", 0),
    ] {
        rows[key]["ws_warm_target"] = json!(target);
    }
    rows
});

/// Premium seats used to share these rows. A saved table keeps their limits.
const SPLIT_ROWS: [(&str, &str); 3] = [
    ("anthropic_team_premium", "anthropic_pro"),
    ("openai_business_premium", "openai_plus"),
    ("gemini_teams_premium", "gemini_starter"),
];

/// Add missing rows and per-plan fields. Never distribute an old shared WS target.
/// Saved numbers never change, so loading twice gives the same table.
pub fn upgrade(table: &mut Value) {
    let Some(rows) = table.as_object_mut() else {
        return;
    };
    for (added, shared) in SPLIT_ROWS {
        if !rows.contains_key(added)
            && let Some(mut row) = rows.get(shared).cloned()
        {
            if let Some(row) = row.as_object_mut() {
                row.remove("sticky_overflow");
                row.remove("ws_warm_target");
            }
            rows.insert(added.into(), row);
        }
    }
    for (key, row) in rows {
        if let Some(row) = row.as_object_mut() {
            for field in ["sticky_overflow", "ws_warm_target"] {
                if let Some(value) = STANDARD[key.as_str()].get(field) {
                    row.entry(field).or_insert_with(|| value.clone());
                }
            }
        }
    }
}

/// Highest main session limit, subagent limit and `sticky_overflow` a vendor accepts.
pub fn session_limit_max(vendor: &str) -> u64 {
    if vendor == "openai" { 256 } else { 20 }
}

fn bounds(plan: &str, field: &str) -> (u64, u64) {
    match field {
        "ws_warm_target" => (0, 128),
        "sticky_overflow" if plan.starts_with("openai_") => (0, session_limit_max("openai")),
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

/// One plan row of `routing`, see [`plan_row`].
pub fn row<'a>(routing: &'a Value, key: &str) -> Cow<'a, Value> {
    match table(routing).get(key) {
        Some(row)
            if row.get("sticky_overflow").is_some()
                && (!key.starts_with("openai_") || row.get("ws_warm_target").is_some()) =>
        {
            Cow::Borrowed(row)
        }
        _ => Cow::Owned(plan_row(routing.get("capacity_defaults"), key)),
    }
}

/// One plan row of a routing document that may not have been loaded through
/// `normalize_routing`, with the fields older versions lack filled in.
pub fn plan_row(table: Option<&Value>, key: &str) -> Value {
    let mut table = table.cloned().unwrap_or(Value::Null);
    upgrade(&mut table);
    table
        .get(key)
        .cloned()
        .unwrap_or_else(|| STANDARD[key].clone())
}

/// `sticky_overflow` of one plan row.
pub fn overflow(row: &Value) -> u32 {
    row["sticky_overflow"].as_f64().unwrap_or(0.) as u32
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

/// A Premium seat of a Claude Team plan. Keep in sync with `teamSeat` in web/src/lib/vm-status.ts.
pub fn premium_seat(seat: &str) -> bool {
    let mut parts = seat.split('_');
    seat == "team_tier_1"
        || (parts.next() == Some("team")
            && parts.next_back() == Some("premium")
            && parts.all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            }))
}

/// A Team Premium seat on the verified profile of a raw record or a summary.
fn team_premium(vm: &Value) -> bool {
    let claude = &vm["claude"];
    let verified = vm
        .get("verified_subscription")
        .filter(|p| p.is_object())
        .or_else(|| {
            let profile = claude.get("subscription_profile")?;
            ["account_uuid", "org_uuid"]
                .iter()
                .all(|k| {
                    profile[*k].as_str().is_some_and(|id| !id.is_empty())
                        && profile[*k] == claude[*k]
                })
                .then_some(profile)
        });
    let Some(profile) = verified.filter(|p| p["subscription_type"] == "team") else {
        return false;
    };
    profile["seat_tier"].as_str().is_some_and(premium_seat)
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
    // A seat that reports a Max rate tier keeps that tier's limits.
    if team_premium(vm) {
        return "anthropic_team_premium";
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
        "self_serve_business_prolite" => "openai_business_premium",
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
        "ws_gemini_teams_premium_tier" => "gemini_teams_premium",
        _ if plan == "gemini_teams_premium" => "gemini_teams_premium",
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
    pub defaults: Cow<'a, Value>,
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
            defaults: row(routing, key),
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

    /// Requests that returning sessions may run above the node's own limit.
    pub fn sticky_overflow(&self) -> u32 {
        overflow(&self.defaults)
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

    #[test]
    fn every_plan_has_its_limit_and_extra_seats() {
        let claude = |rate: &str| json!({"claude":{"rate_limit_tier":rate}});
        let seat = |tier: &str| json!({"verified_subscription":{"subscription_type":"team","seat_tier":tier}});
        for (vm, limit, extra) in [
            (json!({"claude":{"subscription_type":"pro"}}), 2, 1),
            (claude("default_claude_max_5x"), 6, 3),
            (json!({"claude":{"subscription_type":"max"}}), 6, 3),
            (claude("default_claude_max_20x"), 12, 5),
            (seat("team_tier_1"), 2, 3),
            (seat("team_premium"), 2, 3),
            (seat("team_annual_premium"), 2, 3),
            // Not named by the rule: one extra seat.
            (seat("team_standard"), 2, 1),
            (json!({"claude":{"subscription_type":"enterprise"}}), 2, 1),
            (json!({"claude":{"subscription_type":"new_plan"}}), 2, 1),
            (json!({}), 2, 1),
        ] {
            let c = Capacity::resolve(&Value::Null, &vm, None, false);
            assert_eq!(c.max_concurrency(), limit, "{vm}");
            assert_eq!(c.sticky_overflow(), extra, "{vm}");
        }
        for (plan, limit, extra) in [
            ("prolite", 15, 1),
            ("pro", 30, 1),
            ("promax", 60, 5),
            ("self_serve_business_prolite", 3, 3),
            ("plus", 3, 1),
            ("team", 3, 1),
            ("business", 3, 1),
            ("enterprise", 3, 1),
            ("new_plan", 3, 1),
        ] {
            let vm = json!({"plan_type":plan});
            let c = Capacity::resolve(&Value::Null, &vm, None, true);
            assert_eq!(c.max_concurrency(), limit, "{plan}");
            assert_eq!(c.sticky_overflow(), extra, "{plan}");
        }
        for (id, limit, extra) in [
            ("g1-pro-tier", 3, 1),
            ("g1-ultra-lite-tier", 10, 5),
            ("g1-ultra-tier", 20, 5),
            ("ws-gemini-teams-premium-tier", 2, 3),
            ("free-tier", 2, 1),
            ("new-tier", 2, 1),
        ] {
            let row = row(&Value::Null, gemini_key(&json!({"account":{"plan_id":id}})));
            assert_eq!(row["max_concurrency"], limit, "{id}");
            assert_eq!(overflow(&row), extra, "{id}");
        }
        // An account's own limit keeps its plan's extra seats.
        let own =
            json!({"plan_type":"promax","policy":{"maxConcurrency":2,"concurrencyOverride":true}});
        let c = Capacity::resolve(&Value::Null, &own, None, true);
        assert_eq!((c.max_concurrency(), c.sticky_overflow()), (&json!(2), 5));
    }

    /// The table as saved before `sticky_overflow` and the Premium rows existed.
    fn older_table() -> Value {
        let mut table = STANDARD.clone();
        let rows = table.as_object_mut().unwrap();
        for (added, _) in SPLIT_ROWS {
            rows.remove(added);
        }
        for row in rows.values_mut() {
            row.as_object_mut().unwrap().remove("sticky_overflow");
            row.as_object_mut().unwrap().remove("ws_warm_target");
        }
        table["anthropic_pro"]["session_slots"] = json!(5);
        table["openai_plus"]["max_concurrency"] = json!(9);
        table["gemini_ultra_100"]["max_sessions"] = json!(17);
        table
    }

    #[test]
    fn a_table_saved_by_an_older_version_loads_with_its_numbers() {
        let old = older_table();
        let mut doc = json!({"capacity_defaults":old,"pool":{"max_primary_sessions":4}});
        crate::routing::normalize::normalize_routing(&mut doc).unwrap();
        assert_eq!(doc["pool"]["max_primary_sessions"], 4);
        let new = doc["capacity_defaults"].clone();
        for (key, row) in old.as_object().unwrap() {
            for (field, value) in row.as_object().unwrap() {
                assert_eq!(&new[key][field], value, "{key}.{field}");
            }
        }
        for (key, row) in STANDARD.as_object().unwrap() {
            assert_eq!(new[key]["sticky_overflow"], row["sticky_overflow"], "{key}");
        }
        // A split row starts from the numbers its accounts already had.
        assert_eq!(new["anthropic_team_premium"]["session_slots"], 5);
        assert_eq!(new["openai_business_premium"]["max_concurrency"], 9);
        assert_eq!(new["openai_business_premium"]["ws_warm_target"], 0);
        assert_eq!(new["openai_plus"]["ws_warm_target"], 2);
        let mut again = doc.clone();
        crate::routing::normalize::normalize_routing(&mut again).unwrap();
        assert_eq!(again, doc);

        // Readers of the raw file see the same rows.
        let raw = json!({"capacity_defaults":old});
        for key in STANDARD.as_object().unwrap().keys() {
            assert_eq!(*row(&raw, key), new[key], "{key}");
        }
        // 0 is a choice, not a missing field.
        let mut table = new;
        table["anthropic_pro"]["sticky_overflow"] = json!(0);
        validate(&table).unwrap();
        upgrade(&mut table);
        assert_eq!(table["anthropic_pro"]["sticky_overflow"], 0);
    }
}
