use super::*;

fn is_seed_account_row(a: &Value) -> bool {
    let unified = a.get("unified").cloned().unwrap_or(json!({}));
    let probe = nn(a.get("last_probe")).or_else(|| nn(unified.get("last_probe")));
    if let Some(p) = probe.filter(|p| truthy(p)) {
        if p.get("ok").is_some_and(Value::is_boolean) || p.get("at").is_some_and(truthy) {
            return false;
        }
    }
    for w in ["5h", "7d"] {
        let x = at(Some(&unified), &["headers", w]);
        if nn(at(x, &["utilization"])).is_some()
            || at(x, &["status"]).is_some_and(truthy)
            || at(x, &["reset"]).is_some_and(truthy)
        {
            return false;
        }
    }
    let w5 = at(Some(&unified), &["official", "5h"])
        .filter(|v| truthy(v))
        .or_else(|| unified.get("5h").filter(|v| truthy(v)));
    let util = num_or(at(w5, &["utilization"]).filter(|v| truthy(v)), 0.0);
    let status_raw = at(w5, &["status"]).filter(|v| truthy(v));
    let status = status_raw.map_or("active".to_owned(), |v| to_js_string(v).to_lowercase());
    util == 0.0
        && (status == "active" || status_raw.is_none())
        && !unified.get("official").is_some_and(truthy)
}

pub fn find_account_in<'a>(snap: &'a Value, vm: &Value) -> Option<&'a Value> {
    find_account(snap, vm)
}

fn find_account<'a>(snap: &'a Value, vm: &Value) -> Option<&'a Value> {
    let accounts = snap.get("accounts").and_then(Value::as_array)?;
    let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
    if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
        return crate::handlers::slots::view::find_account(accounts, vm);
    }
    let uuid = first_truthy(&[
        vm.get("account_uuid"),
        at(Some(vm), &["claude", "account_uuid"]),
    ]);
    let id = vm.get("id").cloned().unwrap_or(Value::Null);
    if !uuid.is_null() {
        if let Some(a) = accounts.iter().find(|a| a.get("account_id") == Some(&uuid)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
    }
    let leftover = |a: &Value| {
        !uuid.is_null()
            && a.get("account_id") == Some(&id)
            && a.get("account_id") != Some(&uuid)
            && !a.get("email").is_some_and(truthy)
    };
    accounts
        .iter()
        .find(|a| {
            (a.get("vm_id") == Some(&id) || a.get("account_id") == Some(&id))
                && !leftover(a)
                && !is_seed_account_row(a)
        })
        .or_else(|| {
            if uuid.is_null() {
                None
            } else {
                accounts.iter().find(|a| a.get("account_id") == Some(&uuid))
            }
        })
}

fn manual_level(v: Option<&Value>) -> Option<f64> {
    let v = nn(v)?;
    if v.as_str()
        .is_some_and(|s| s.is_empty() || js_trim(s).eq_ignore_ascii_case("auto"))
    {
        return None;
    }
    let x = to_number(v);
    (x.is_finite() && x.fract() == 0.0 && (1.0..=10.0).contains(&x)).then_some(x)
}

fn weekly_reset_at(unified: &Value, now: i64) -> Option<Value> {
    let has_data = |w: Option<&Value>| {
        w.is_some_and(|w| {
            w.is_object()
                && (nn(w.get("utilization")).is_some()
                    || w.get("status").is_some_and(truthy)
                    || w.get("reset").is_some_and(truthy)
                    || w.get("resets_at").is_some_and(truthy))
        })
    };
    let parse = |v: Option<&Value>| vm2_sched_helpers::dataplane::parse_reset_ms(v);
    let header = at(Some(unified), &["headers", "7d"]).filter(|w| has_data(Some(w)));
    if let Some(h) = header {
        let r = nn(h.get("reset"));
        if parse(r) > now as f64 {
            return r.cloned();
        }
    }
    let official = at(Some(unified), &["official", "7d"])
        .filter(|w| has_data(Some(w)))
        .or_else(|| {
            let src = |v: Option<&Value>| {
                matches!(
                    v.map(js_str).as_deref(),
                    Some("vm-oauth-usage" | "official-cc-usage")
                )
            };
            let legacy =
                src(unified.get("source")) || src(at(Some(unified), &["last_probe", "source"]));
            unified.get("7d").filter(|w| legacy && has_data(Some(w)))
        });
    let r = official.and_then(|o| nn(o.get("reset")).or_else(|| nn(o.get("resets_at"))));
    (parse(r) > now as f64).then(|| r.cloned()).flatten()
}

fn schedule_level(
    vm: Option<&Value>,
    unified: &Value,
    reset_priority: bool,
    now: i64,
) -> (f64, bool) {
    let manual = nn(at(vm, &["policy", "priority"])).or_else(|| at(vm, &["schedule_level_manual"]));
    if let Some(l) = manual_level(manual) {
        return (l, false);
    }
    if !reset_priority {
        return (1.0, true);
    }
    let reset =
        vm2_sched_helpers::dataplane::parse_reset_ms(weekly_reset_at(unified, now).as_ref());
    if !reset.is_finite() || reset <= now as f64 {
        return (1.0, true);
    }
    let days = ((reset - now as f64) / 86_400_000.0).floor();
    (1.0_f64.max(7.0_f64.min(7.0 - days)), true)
}

fn saturation_count(v: Option<&Value>) -> Option<f64> {
    let v = v.filter(|x| !x.is_null())?;
    let n = to_number(v);
    (n.is_finite() && n >= 0.0).then_some(n)
}

fn saturation_node_count(node: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(n) = saturation_count(node.get(*key)) {
            return Some(n);
        }
    }
    None
}

pub fn attribute_saturation(reasons: Option<&Value>, node: Option<&Value>) -> Vec<String> {
    let mut list: Vec<String> = reasons
        .and_then(Value::as_array)
        .map(|a| a.iter().map(to_js_string).collect())
        .unwrap_or_default();
    let Some(idx) = list.iter().position(|r| r == "seats_full") else {
        return list;
    };
    // Split-cause snapshot: the kernel already names its saturation causes; keep them as-is.
    if list.iter().any(|r| {
        r == "concurrency_full" || r == "sessions_full" || r == "rpm_full" || r == "kernel_busy"
    }) {
        return list;
    }
    let Some(node) = node else {
        return list;
    };

    let (Some(sessions), Some(session_cap)) = (
        saturation_count(node.get("active_sessions")),
        saturation_count(node.get("max_sessions")),
    ) else {
        return list;
    };
    if session_cap <= 0.0 || sessions >= session_cap {
        return list;
    }

    if let (Some(primary), Some(primary_cap)) = (
        saturation_count(node.get("active_primary_sessions")),
        saturation_count(node.get("max_primary_sessions")),
    ) {
        if primary_cap > 0.0 && primary >= primary_cap {
            return list;
        }
    }

    let (Some(inflight), Some(concurrency_cap)) = (
        saturation_node_count(node, &["effective_in_flight", "in_flight"]),
        saturation_node_count(node, &["effective_max_concurrency", "max_concurrency"]),
    ) else {
        return list;
    };
    if concurrency_cap <= 0.0 || inflight < concurrency_cap {
        return list;
    }

    list[idx] = "concurrency_full".to_owned();
    list
}

fn session_limit_val(v: Option<&Value>, min: f64) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= min && *f <= 20.0),
        _ => None,
    }
}

/// Return family primary-session cap when active so physical `seats_max` never overrides it.
fn family_primary_seat_cap(vm: &Value, routing: &Value) -> Option<f64> {
    let pool = routing.get("pool");
    let child_ov = nn(at(Some(vm), &["policy", "maxSubagentsPerSessionOverride"]))
        .or_else(|| nn(vm.get("max_subagents_per_session_override")));
    let inherited_sub = session_limit_val(at(pool, &["max_subagents_per_session"]), 0.0);
    let subagents = if child_ov.is_some_and(truthy) {
        session_limit_val(
            nn(at(Some(vm), &["policy", "maxSubagentsPerSession"]))
                .or_else(|| nn(vm.get("max_subagents_per_session"))),
            0.0,
        )
    } else {
        None
    }
    .or(inherited_sub);
    subagents?;

    let default_slots = at(Some(routing), &["inference", "session_slots"]);
    let vm_slots =
        nn(at(Some(vm), &["policy", "sessionSlots"])).or_else(|| nn(vm.get("session_slots")));
    let jv = as_js(vm);
    let physical = vm2_slot::engine::normalize_session_slots(
        vm_slots.map(as_js).as_ref(),
        default_slots.map(as_js).as_ref(),
    )
    .min(vm2_slot::capacity::effective_slot_count(
        &jv,
        &vm2_slot::jscompat_local::json::JsValue::Null,
        &vm2_slot::engine::CragOpts::none(),
        &vm2_slot::env::SlotEnv::empty(),
    ));
    let primary_ov = nn(at(Some(vm), &["policy", "maxPrimarySessionsOverride"]))
        .or_else(|| nn(vm.get("max_primary_sessions_override")));
    let inherited_primary =
        session_limit_val(at(pool, &["max_primary_sessions"]), 1.0).or(Some(physical));
    let primary = if primary_ov.is_some_and(truthy) {
        session_limit_val(
            nn(at(Some(vm), &["policy", "maxPrimarySessions"]))
                .or_else(|| nn(vm.get("max_primary_sessions"))),
            1.0,
        )
    } else {
        None
    }
    .or(inherited_primary);
    primary.or(Some(physical))
}

fn positive_int_val(v: Option<&Value>) -> Option<f64> {
    let n = num(v);
    (n.is_finite() && n.fract() == 0.0 && n > 0.0).then_some(n)
}

fn two_state(
    live: Option<&Value>,
    schedulable: bool,
    penalty: Option<&(i64, String)>,
    unsched_reason: &Value,
    inflight: f64,
    max_concurrency: f64,
) -> (Value, bool, Value, Value) {
    if let Some(l) = live {
        let st = l.get("availability_state").and_then(Value::as_str);
        if st == Some("available") || st == Some("unavailable") {
            let unavailable = st == Some("unavailable");
            let arr = |k: &str| {
                l.get(k)
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or(json!([]))
            };
            let reasons = if unavailable {
                json!([])
            } else {
                json!(attribute_saturation(l.get("restrict_reasons"), Some(l)))
            };
            return (
                json!(st),
                !unavailable && l.get("restricted").is_some_and(truthy),
                reasons,
                if unavailable {
                    arr("unavailable_reasons")
                } else {
                    json!([])
                },
            );
        }
    }
    if !schedulable {
        let r = if truthy(unsched_reason) {
            js_str(unsched_reason).to_lowercase()
        } else {
            "disabled".into()
        };
        let mapped = if r.contains("ban") || r.contains("suspend") {
            "permanent_ban"
        } else if r.contains("auth") || r.contains("oauth") || r.contains("cred") {
            "auth_dead"
        } else if r.contains("proxy") {
            "proxy_not_ready"
        } else if r.contains("license") {
            "license_invalid"
        } else if r.contains("missing")
            || r.contains("stop")
            || r.contains("dead")
            || r.contains("offline")
        {
            "offline"
        } else {
            "disabled"
        };
        return (json!("unavailable"), false, json!([]), json!([mapped]));
    }
    let mut reasons = Vec::new();
    if let Some((_, reason)) = penalty {
        let r = reason.to_lowercase();
        // Provider overload (529/503) is not per-account rate limiting; badge separately from 429.
        reasons.push(if r.contains("quota") {
            "quota_gate_reached"
        } else if r.contains("overloaded") || r.contains("529") {
            "upstream_overloaded"
        } else {
            "rate_limited_429"
        });
    }
    if max_concurrency > 0.0 && inflight >= max_concurrency {
        reasons.push("concurrency_full");
    }
    (
        json!("available"),
        !reasons.is_empty(),
        json!(reasons),
        json!([]),
    )
}

fn main_pool_for_node_type(t: &str, provider: &str) -> Value {
    match t {
        "claude_vm" => json!("anthropic"),
        "codex_vm" => json!("openai"),
        "gemini_env" => json!("google"),
        _ if matches!(provider, "anthropic" | "openai" | "google") => json!(provider),
        _ => Value::Null,
    }
}

pub fn enrich_member(member: &Value, ctx: &LiveCtx, live: &dyn PoolLive) -> Value {
    let t = member
        .get("node_type")
        .map(to_js_string)
        .unwrap_or_default();
    let id = member.get("node_id").map(to_js_string).unwrap_or_default();
    let node_key = format!("{t}:{id}");
    let penalty = ctx.penalties.get(&node_key);
    let ln = ctx.live_nodes.get(&node_key);
    let lnv = |k: &str| ln.and_then(|l| l.get(k));
    let slot_ident: Option<Value> = if t == "api_endpoint" {
        None
    } else {
        ctx.slot_identities.as_ref().and_then(|m| {
            let nid = js_trim(&id).to_owned();
            m.get(&nid).cloned().or_else(|| {
                if t == "gemini_env" {
                    let alias = match nid.strip_prefix("gemini:") {
                        Some(r) => r.to_owned(),
                        None => format!("gemini:{nid}"),
                    };
                    m.get(&alias).cloned()
                } else {
                    None
                }
            })
        })
    };
    let si = slot_ident.as_ref();
    let provider = match t.as_str() {
        "codex_vm" => "openai",
        "gemini_env" => "google",
        _ => "anthropic",
    };
    let reset_priority = vm2_core::routing::vendors::scheduler(&ctx.routing, provider)
        .and_then(|p| p.get("reset_priority"))
        != Some(&Value::Bool(false));
    let mut out = member.as_object().cloned().unwrap_or_default();
    let mut put = |k: &str, v: Value| {
        out.insert(k.into(), v);
    };
    let wt_override = nn(member.get("weight_tier_override")).cloned();
    let sw_override = nn(member.get("sub_weight_override")).cloned();
    let live_sub = num(lnv("effective_sub_weight"));
    let cooldown_until = penalty.map_or_else(
        || {
            let x = num(lnv("node_cooldown_until_ms"));
            if x == 0.0 || x.is_nan() {
                Value::Null
            } else {
                n(x)
            }
        },
        |p| json!(p.0),
    );
    let cooldown_reason = penalty.map_or_else(
        || {
            nn(lnv("node_cooldown_reason"))
                .cloned()
                .unwrap_or(Value::Null)
        },
        |p| json!(p.1),
    );

    if t == "claude_vm" || t == "codex_vm" {
        let vm = ctx.vm_by_id.get(&id);
        let acct = match (vm, &ctx.account_snap) {
            (Some(vm), Some(snap)) => find_account(snap, vm),
            _ => None,
        };
        let live_reset_7d_ms = lnv("quota_reset_7d_at_ms")
            .and_then(Value::as_f64)
            .filter(|ms| ms.is_finite() && *ms > 0.0);
        let live_weight_tier = lnv("weight_tier")
            .and_then(Value::as_f64)
            .filter(|wt| wt.is_finite() && (1.0..=7.0).contains(wt));
        let unified = if t == "codex_vm" {
            json!({})
        } else {
            match acct.and_then(|a| a.get("unified")).filter(|u| truthy(u)) {
                Some(u) if weekly_reset_at(u, ctx.now_ms).is_some() => u.clone(),
                _ => {
                    let reset_7d = vm
                        .and_then(|v| v.get("reset_7d"))
                        .filter(|r| truthy(r))
                        .cloned()
                        .or_else(|| live_reset_7d_ms.map(n));
                    match reset_7d {
                        Some(r) => json!({ "official": { "7d": { "resets_at": r } } }),
                        None => json!({}),
                    }
                }
            }
        };
        let (base_tier, mode, effective_tier) = if t == "codex_vm" {
            let (tier, mode) = crate::handlers::slots::quota::codex_weight(
                vm,
                vm.and_then(|v| v.get("openai_degradation")),
                ln,
                ctx.now_ms as f64,
            );
            put("weight_tier_override", Value::Null);
            put(
                "schedule_level_manual",
                crate::handlers::slots::quota::codex_manual_schedule_level_of(vm)
                    .map(n)
                    .unwrap_or(Value::Null),
            );
            (
                tier,
                match mode {
                    "fixed" => "fixed",
                    "manual" => "manual",
                    _ => "auto_7d_reset",
                },
                n(tier),
            )
        } else {
            let (mut tier, auto) = schedule_level(vm, &unified, reset_priority, ctx.now_ms);
            if auto && reset_priority && weekly_reset_at(&unified, ctx.now_ms).is_none() {
                if let Some(wt) = live_weight_tier {
                    tier = wt;
                }
            }
            (
                tier,
                if auto { "auto_7d_reset" } else { "manual" },
                wt_override.clone().unwrap_or_else(|| n(tier)),
            )
        };
        let policy = vm.and_then(|v| v.get("policy")).filter(|p| truthy(p));
        let raw_weight = if policy.is_some_and(|p| nn(p.get("weight")).is_some()) {
            let p = policy.unwrap();
            let w = p.get("weight").unwrap();
            if w.as_f64() == Some(1.0) && p.get("weightPinned") != Some(&Value::Bool(true)) {
                10.0
            } else {
                to_number(w)
            }
        } else {
            num(vm.and_then(|v| v.get("weight")))
        };
        let base_sub = if raw_weight > 0.0 { raw_weight } else { 10.0 };
        let sub = sw_override
            .clone()
            .unwrap_or_else(|| n(if live_sub > 0.0 { live_sub } else { base_sub }));
        let ps = ctx.pool_snap.as_ref();
        let seat = if t == "codex_vm" {
            at(ps, &["codex_seats", &id]).filter(|v| truthy(v))
        } else {
            at(ps, &["seats", &id]).filter(|v| truthy(v))
        }
        .or_else(|| at(ps, &["seats", &id]).filter(|v| truthy(v)));
        let find_in = |k: &str, keys: &[&str]| {
            at(ps, &[k]).and_then(Value::as_array).and_then(|a| {
                a.iter().find(|s| {
                    keys.iter()
                        .any(|kk| s.get(*kk).is_some_and(|v| v.as_str() == Some(id.as_str())))
                })
            })
        };
        let slot = seat
            .or_else(|| find_in("slots", &["id", "vm_id"]))
            .or_else(|| find_in("vms", &["id"]));
        let sv = |k: &str| slot.and_then(|s| s.get(k));
        let chain = |vals: &[Option<&Value>]| {
            vals.iter()
                .copied()
                .flatten()
                .find(|v| !v.is_null())
                .cloned()
        };
        let inflight = num_or(
            chain(&[lnv("in_flight"), sv("inflight"), sv("in_flight")]).as_ref(),
            0.0,
        );
        let vp = |path: &[&str]| at(vm, path);
        let max_conc = num_or(
            Some(
                &chain(&[
                    lnv("max_concurrency"),
                    sv("max_concurrency"),
                    vp(&["policy", "max_concurrency"]),
                    vp(&["policy", "maxConcurrency"]),
                    vp(&["max_concurrency"]),
                ])
                .unwrap_or(json!(4)),
            ),
            4.0,
        );
        let family_seats = if t == "claude_vm" {
            vm.and_then(|v| family_primary_seat_cap(v, &ctx.routing))
        } else {
            None
        };
        let active_sessions = if family_seats.is_some() {
            if let Some(primary) = saturation_count(lnv("active_primary_sessions")) {
                primary
            } else {
                num_or(
                    chain(&[
                        sv("seats_used"),
                        lnv("active_sessions"),
                        sv("active_sessions"),
                    ])
                    .as_ref(),
                    0.0,
                )
            }
        } else {
            num_or(
                chain(&[
                    lnv("active_sessions"),
                    sv("active_sessions"),
                    sv("seats_used"),
                ])
                .as_ref(),
                0.0,
            )
        };
        let slot_count = vm.and_then(|v| live.slot_count(v, &ctx.routing)).map(n);
        let live_seats_max = positive_int_val(sv("seats_max"))
            .or_else(|| positive_int_val(lnv("max_sessions")))
            .or_else(|| positive_int_val(sv("max_sessions")));
        let max_sessions = if let Some(seats_cap) = family_seats {
            seats_cap
        } else if let Some(live_cap) = live_seats_max {
            live_cap
        } else {
            num_or(
                Some(
                    &chain(&[
                        slot_count.as_ref(),
                        vp(&["policy", "session_slots"]),
                        vp(&["policy", "sessionSlots"]),
                        vp(&["session_slots"]),
                        vp(&["max_sessions"]),
                    ])
                    .unwrap_or_else(|| n(max_conc)),
                ),
                4.0,
            )
        };
        let schedulable = vm.is_some_and(|v| {
            v.get("schedulable") != Some(&Value::Bool(false))
                && !v.get("unschedulable").is_some_and(truthy)
                && v.get("status").and_then(Value::as_str) != Some("stopped")
        });
        let unsched_reason = match vm {
            None => json!("missing_vm"),
            Some(v) => match v.get("unschedulable").filter(|u| truthy(u)) {
                Some(u) if u.is_object() => {
                    let r = first_truthy(&[u.get("reason"), u.get("code")]);
                    json!(if r.is_null() {
                        "unschedulable".to_owned()
                    } else {
                        js_str(&r)
                    })
                }
                Some(u) => json!(js_str(u)),
                None if v.get("schedulable") == Some(&Value::Bool(false)) => {
                    json!("schedulable_false")
                }
                None => Value::Null,
            },
        };
        let (state, restricted, rr, ur) = two_state(
            ln,
            schedulable,
            penalty,
            &unsched_reason,
            inflight,
            max_conc,
        );
        let healthy = state == "available" && !restricted;
        let provider = if t == "codex_vm" {
            "openai"
        } else {
            "anthropic"
        };
        put("node_key", json!(node_key));
        put(
            "main_pool",
            lnv("main_pool")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| main_pool_for_node_type(&t, provider)),
        );
        put(
            "slot_code",
            first_truthy(&[si.and_then(|s| s.get("slot_code")), vp(&["slot_code"])]),
        );
        put(
            "slot_seq",
            chain(&[si.and_then(|s| s.get("slot_seq")), vp(&["slot_seq"])]).unwrap_or(Value::Null),
        );
        if let Some((code, seq)) = vm2_slot::slot_code::display_slot_number(&id, provider) {
            put("display_slot_code", json!(code));
            put("display_slot_seq", json!(seq));
        }
        put(
            "name",
            vp(&["name"])
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| json!(id)),
        );
        put(
            "email",
            first_truthy(&[
                vp(&["email"]),
                vp(&["claude", "email"]),
                vp(&["codex", "email"]),
                acct.and_then(|a| a.get("email")),
                si.and_then(|s| s.get("email")),
            ]),
        );
        put("provider", json!(provider));
        put(
            "plan_tier",
            first_truthy(&[
                vp(&["claude", "account_tier"]),
                vp(&["account_tier"]),
                vp(&["codex", "plan_type"]),
                vp(&["plan_type"]),
            ]),
        );
        put("protocol", json!(provider));
        put(
            "dataplane",
            vm.map_or(Value::Null, |v| kernel_dataplane(v, &ctx.routing)),
        );
        put("runtime_kind", runtime_kind_of_vm(vm, &ctx.routing));
        put("weight_tier_mode", json!(mode));
        put("base_weight_tier", n(base_tier));
        put("effective_weight_tier", effective_tier);
        put("effective_sub_weight", sub);
        put("inflight", n(inflight));
        put("max_concurrency", n(max_conc));
        put("active_sessions", n(active_sessions));
        put("max_sessions", n(max_sessions));
        let pct = |w: &str| {
            vm2_sched_helpers::dataplane::to_percent_used(at(Some(&unified), &[w, "utilization"]))
                .map_or(Value::Null, n)
        };
        put("quota_util_5h_pct", pct("5h"));
        put("quota_util_7d_pct", pct("7d"));
        put("healthy", json!(healthy));
        put("schedulable", json!(schedulable));
        put("availability_state", state);
        put("restricted", json!(restricted));
        put("restrict_reasons", rr);
        put("unavailable_reasons", ur);
        put("unschedulable_reason", unsched_reason);
        put("cooldown_until_ms", cooldown_until);
        put("cooldown_reason", cooldown_reason);
        put(
            "slot_prompt_mask_override",
            if t == "claude_vm" {
                vm.and_then(|v| v.get("prompt_mask_override"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            },
        );
        put(
            "credential_health",
            ctx.credential_health
                .get(&node_key)
                .cloned()
                .unwrap_or(Value::Null),
        );
        put("sink_seq", json!(0));
        return Value::Object(out);
    }

    if t == "gemini_env" {
        let env = ctx.gemini_by_id.get(&id);
        let pref = ctx.gemini_prefs.get(&id).filter(|p| truthy(p));
        let ev = |k: &str| env.and_then(|e| e.get(k));
        let pv = |k: &str| pref.and_then(|p| p.get(k));
        let groute = vm2_core::routing::normalize::normalize_gemini_routing(
            ctx.routing.get("gemini").filter(|g| truthy(g)),
        );
        let gp = |k: &str| at(Some(&groute), &["pool", k]);
        let chain = |vals: &[Option<&Value>]| {
            vals.iter()
                .copied()
                .flatten()
                .find(|v| !v.is_null())
                .cloned()
        };
        let pref_mode = pv("schedule_level_mode").and_then(Value::as_str);
        let manual_pref = if pref_mode == Some("auto") {
            None
        } else {
            manual_level(pv("schedule_level"))
        };
        let env_manual = if pref_mode == Some("auto")
            || ev("schedule_level_mode").and_then(Value::as_str) == Some("auto")
        {
            None
        } else {
            manual_level(ev("schedule_level"))
        };
        let (base_tier, gemini_auto) = if let Some(m) = manual_pref.or(env_manual) {
            (m, false)
        } else if !reset_priority {
            (1.0, true)
        } else {
            let live_wt = lnv("weight_tier")
                .and_then(Value::as_f64)
                .filter(|wt| wt.is_finite() && (1.0..=7.0).contains(wt));
            let live_reset = lnv("quota_reset_7d_at_ms")
                .and_then(Value::as_f64)
                .filter(|ms| ms.is_finite() && *ms > ctx.now_ms as f64);
            let env_reset = env.and_then(|e| {
                crate::handlers::slots::quota::gemini_auto_reset_ms(e, ctx.now_ms as f64)
            });
            let computed = crate::handlers::slots::quota::automatic_schedule_level_from_ms(
                env_reset.or(live_reset),
                reset_priority,
                ctx.now_ms as f64,
            );
            let tier = if env_reset.is_some() || live_reset.is_some() {
                computed
            } else {
                live_wt.unwrap_or(computed)
            };
            (tier, true)
        };
        let effective_tier = wt_override.clone().unwrap_or_else(|| n(base_tier));
        let raw_w = num(chain(&[pv("weight"), ev("weight")]).as_ref());
        let base_sub = if raw_w > 0.0 { raw_w } else { 10.0 };
        let sub = sw_override
            .clone()
            .unwrap_or_else(|| n(if live_sub > 0.0 { live_sub } else { base_sub }));
        let inflight = num_or(
            chain(&[lnv("in_flight"), ev("inflight"), ev("in_flight")]).as_ref(),
            0.0,
        );
        let max_conc = num_or(
            Some(
                &chain(&[
                    lnv("max_concurrency"),
                    ev("max_concurrency"),
                    pv("max_concurrency"),
                    gp("max_concurrency_per_account"),
                ])
                .unwrap_or(json!(20)),
            ),
            20.0,
        );
        let max_sessions = num_or(
            Some(
                &chain(&[
                    lnv("max_sessions"),
                    ev("max_sessions"),
                    pv("max_sessions"),
                    gp("max_sessions_per_account"),
                ])
                .unwrap_or_else(|| n(max_conc)),
            ),
            max_conc,
        );
        // Host inventories can outlive a binding. Only a live verdict can open a
        // host slot. Standalone AI Plan members have no host inventory entry.
        let has_verdict = lnv("health_verdict").is_some_and(|v| v["gemini"].is_object());
        let schedulable = if has_verdict {
            lnv("schedulable") == Some(&Value::Bool(true))
                && lnv("availability_state").and_then(Value::as_str) == Some("available")
        } else {
            env.is_none()
        };
        let unsched_reason = if schedulable {
            Value::Null
        } else {
            resolve_pool_gemini_unschedulable_reason(ln, env, ctx.credential_health.get(&node_key))
        };
        let (state, restricted, rr, ur) = two_state(
            ln,
            schedulable,
            penalty,
            &unsched_reason,
            inflight,
            max_conc,
        );
        let healthy = state == "available" && !restricted;
        let email = first_truthy(&[
            ev("email"),
            at(env, &["account", "email"]),
            at(env, &["account", "principal_email"]),
            at(env, &["computer_profile", "account", "principal_email"]),
            si.and_then(|s| s.get("email")),
        ]);
        put("node_key", json!(node_key));
        put(
            "main_pool",
            lnv("main_pool")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("google")),
        );
        put(
            "slot_code",
            first_truthy(&[
                si.and_then(|s| s.get("slot_code")),
                ev("slot_code"),
                pv("slot_code"),
            ]),
        );
        put(
            "slot_seq",
            chain(&[si.and_then(|s| s.get("slot_seq")), ev("slot_seq")]).unwrap_or(Value::Null),
        );
        let name = first_truthy(&[pv("display_name"), ev("name"), Some(&email)]);
        put("name", if name.is_null() { json!(id) } else { name });
        put("email", email);
        put("provider", json!("google"));
        put("plan_tier", first_truthy(&[ev("plan_tier"), ev("tier")]));
        put("protocol", json!("google"));
        put("dataplane", json!("crag-gemini"));
        put("runtime_kind", json!("gemini"));
        put(
            "weight_tier_mode",
            json!(if gemini_auto && reset_priority {
                "auto_7d_reset"
            } else {
                "manual"
            }),
        );
        put("base_weight_tier", n(base_tier));
        put("effective_weight_tier", effective_tier);
        put("effective_sub_weight", sub);
        put("inflight", n(inflight));
        put("max_concurrency", n(max_conc));
        put(
            "active_sessions",
            n(num_or(
                chain(&[lnv("active_sessions"), ev("active_sessions")]).as_ref(),
                0.0,
            )),
        );
        put("max_sessions", n(max_sessions));
        put("quota_util_5h_pct", Value::Null);
        put("quota_util_7d_pct", Value::Null);
        put("healthy", json!(healthy));
        put("schedulable", json!(schedulable));
        put("availability_state", state);
        put("restricted", json!(restricted));
        put("restrict_reasons", rr);
        put("unavailable_reasons", ur);
        put("unschedulable_reason", unsched_reason);
        put("cooldown_until_ms", cooldown_until);
        put("cooldown_reason", cooldown_reason);
        put("slot_prompt_mask_override", Value::Null);
        put(
            "credential_health",
            ctx.credential_health
                .get(&node_key)
                .cloned()
                .unwrap_or(Value::Null),
        );
        put("sink_seq", json!(0));
        return Value::Object(out);
    }

    let ep = ctx.ep_by_id.get(&id);
    let ev = |k: &str| ep.and_then(|e| e.get(k));
    let chain = |vals: &[Option<&Value>]| {
        vals.iter()
            .copied()
            .flatten()
            .find(|v| !v.is_null())
            .cloned()
    };
    let prio = num(ev("priority"));
    let base_tier = if prio > 0.0 {
        prio.clamp(1.0, 10.0)
    } else {
        5.0
    };
    let effective_tier = wt_override.unwrap_or_else(|| n(base_tier));
    let raw_w = num(ev("weight"));
    let base_sub = if raw_w > 0.0 { raw_w } else { 10.0 };
    let sub = sw_override.unwrap_or_else(|| n(base_sub));
    let ep_disabled = ev("disabled").is_some_and(truthy);
    let schedulable = ep.is_some() && !ep_disabled;
    let unsched_reason = match ep {
        None => json!("missing_endpoint"),
        Some(_) if ep_disabled => json!("disabled"),
        Some(_) => Value::Null,
    };
    let inflight = num_or(nn(lnv("in_flight")), 0.0);
    let mc_raw = chain(&[lnv("max_concurrency"), ev("max_concurrency")]).unwrap_or(json!(20));
    let max_conc = num_or(Some(&mc_raw), 20.0);
    let (state, restricted, rr, ur) = two_state(
        ln,
        schedulable,
        penalty,
        &unsched_reason,
        inflight,
        max_conc,
    );
    let healthy = state == "available" && !restricted;
    let ep_protocol = ev("protocol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let provider = match ep_protocol {
        Some("anthropic") => "anthropic",
        Some("openai") => "openai",
        Some("google") => "google",
        _ => "api_custom",
    };
    let protocol = ep_protocol.unwrap_or("anthropic");
    let ep_name = ev("name")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!(id));
    let ms_raw = chain(&[lnv("max_sessions"), ev("max_concurrency")]).unwrap_or(json!(20));
    let max_sessions = num_or(Some(&ms_raw), 20.0);
    put("node_key", json!(node_key));
    put(
        "main_pool",
        lnv("main_pool")
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| main_pool_for_node_type("api_endpoint", provider)),
    );
    put("name", ep_name);
    put("email", Value::Null);
    put("provider", json!(provider));
    put("plan_tier", json!("payg"));
    put("protocol", json!(protocol));
    put("dataplane", json!("api"));
    put("runtime_kind", json!("api"));
    put("weight_tier_mode", json!("manual"));
    put("base_weight_tier", n(base_tier));
    put("effective_weight_tier", effective_tier);
    put("effective_sub_weight", sub);
    put("inflight", n(inflight));
    put("max_concurrency", n(max_conc));
    put(
        "active_sessions",
        n(num_or(nn(lnv("active_sessions")), 0.0)),
    );
    put("max_sessions", n(max_sessions));
    put("quota_util_5h_pct", Value::Null);
    put("quota_util_7d_pct", Value::Null);
    put("healthy", json!(healthy));
    put("schedulable", json!(schedulable));
    put("availability_state", state);
    put("restricted", json!(restricted));
    put("restrict_reasons", rr);
    put("unavailable_reasons", ur);
    put("unschedulable_reason", unsched_reason);
    put("cooldown_until_ms", cooldown_until);
    put("cooldown_reason", cooldown_reason);
    put("sink_seq", json!(0));
    Value::Object(out)
}

pub fn enrich_pool_view(
    pool: &Value,
    bound_keys: Vec<Value>,
    ctx: &LiveCtx,
    live: &dyn PoolLive,
) -> Value {
    let members: Vec<Value> = pool
        .get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| enrich_member(m, ctx, live))
        .collect();
    let on = |m: &&Value| m.get("enabled") != Some(&Value::Bool(false));
    let state = |m: &Value, s: &str| m.get("availability_state").and_then(Value::as_str) == Some(s);
    let total = members.len();
    let active = members
        .iter()
        .filter(on)
        .filter(|m| m.get("member_role").and_then(Value::as_str) == Some("active"))
        .count();
    let available = members
        .iter()
        .filter(on)
        .filter(|m| state(m, "available"))
        .count();
    let restricted = members
        .iter()
        .filter(on)
        .filter(|m| state(m, "available") && m.get("restricted") == Some(&Value::Bool(true)))
        .count();
    let unavailable = members
        .iter()
        .filter(|m| !on(m) || state(m, "unavailable"))
        .count();
    let healthy = members
        .iter()
        .filter(on)
        .filter(|m| m.get("healthy").is_some_and(truthy))
        .count();
    let sum = |it: &mut dyn Iterator<Item = &Value>, k: &str| -> f64 {
        it.map(|m| num_or(m.get(k), 0.0)).sum()
    };
    let inflight = sum(&mut members.iter(), "inflight");
    let max_conc = sum(&mut members.iter().filter(on), "max_concurrency");
    let active_sessions = sum(&mut members.iter(), "active_sessions");
    let max_sessions = sum(&mut members.iter().filter(on), "max_sessions");
    let bound_count = bound_keys.len();
    let active_bound = bound_keys
        .iter()
        .filter(|k| k.get("status").and_then(Value::as_str) == Some("active"))
        .count();
    let vm_ids: Vec<Value> = members
        .iter()
        .filter(|m| {
            matches!(
                m.get("node_type").and_then(Value::as_str),
                Some("claude_vm" | "codex_vm")
            )
        })
        .map(|m| m.get("node_id").cloned().unwrap_or(Value::Null))
        .collect();
    let scope = pool
        .get("provider_scope")
        .and_then(Value::as_str)
        .unwrap_or("");
    let main_pool = if matches!(scope, "anthropic" | "openai" | "google") {
        json!(scope)
    } else {
        Value::Null
    };
    let mut out = pool.as_object().cloned().unwrap_or_default();
    out.insert("main_pool".into(), main_pool);
    out.insert("members".into(), Value::Array(members));
    out.insert("bound_keys".into(), Value::Array(bound_keys));
    out.insert("vm_ids".into(), Value::Array(vm_ids));
    for (k, v) in [
        ("total_members", total),
        ("healthy_members", healthy),
        ("available_members", available),
        ("restricted_members", restricted),
        ("unavailable_members", unavailable),
    ] {
        out.insert(k.into(), json!(v));
    }
    out.insert("inflight".into(), n(inflight));
    out.insert("max_concurrency".into(), n(max_conc));
    out.insert("bound_keys_count".into(), json!(bound_count));
    out.insert("active_bound_keys_count".into(), json!(active_bound));
    out.insert(
        "metrics".into(),
        json!({
            "total_members": total,
            "healthy_members": healthy,
            "available_members": available,
            "restricted_members": restricted,
            "unavailable_members": unavailable,
            "active_members": active,
            "inflight": n(inflight),
            "max_concurrency": n(max_conc),
            "active_sessions": n(active_sessions),
            "max_sessions": n(max_sessions),
            "machine_sticky_hit_rate_1h": null,
            "session_sticky_hit_rate_1h": null,
            "spill_rate_1h": null,
            "bound_keys_count": bound_count,
            "active_bound_keys_count": active_bound,
        }),
    );
    Value::Object(out)
}

fn pool_reason_priority(raw: &str) -> Option<(u8, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "permanent_ban" | "account_banned" | "tos_violation" | "banned" | "accountbanned" => {
            Some((1, "permanent_ban".to_owned()))
        }
        "account_ineligible"
        | "gemini_account_ineligible"
        | "check_eligibility"
        | "checkeligibility"
        | "ineligible" => Some((2, "account_ineligible".to_owned())),
        "verification_required" | "verify_account" | "verifyaccount" => {
            Some((3, "verification_required".to_owned()))
        }
        "reauth_required"
        | "reauth"
        | "oauth_reauth_required"
        | "oauth_revoked"
        | "credential_revoked"
        | "invalid_grant"
        | "host_reauth_required"
        | "revoked"
        | "credentialrevoked"
        | "new_credential"
        | "newcredential" => Some((4, "reauth_required".to_owned())),
        "gemini_proxy_unavailable" | "proxy_unavailable" | "proxy_egress" => {
            Some((5, "gemini_proxy_unavailable".to_owned()))
        }
        "manual_off" => Some((7, "manual_off".to_owned())),
        "model_test_pending" => Some((8, "model_test_pending".to_owned())),
        "ok" | "available" | "ready" | "initializing" | "eligible" | "valid" | "restricted"
        | "unavailable" | "disabled" | "needs_user_action" | "needsuseraction" => None,
        _ => Some((6, trimmed.to_owned())),
    }
}

fn push_pool_health_reasons(val: &Value, out: &mut Vec<String>) {
    if let Some(s) = val.as_str() {
        out.push(s.to_owned());
        return;
    }
    let Some(obj) = val.as_object() else {
        return;
    };
    if let Some(cred) = obj.get("credential") {
        push_pool_health_reasons(cred, out);
    }
    if let (Some(kind), action) = (
        obj.get("kind").and_then(Value::as_str),
        obj.get("action").and_then(Value::as_str),
    ) {
        match (kind, action) {
            ("banned", _) => out.push("permanent_ban".to_owned()),
            ("revoked", _) => out.push("reauth_required".to_owned()),
            ("needs_user_action", Some("verify_account")) => {
                out.push("verification_required".to_owned())
            }
            ("needs_user_action", Some("check_eligibility")) => {
                out.push("account_ineligible".to_owned())
            }
            ("needs_user_action", Some("reauth" | "new_credential")) => {
                out.push("reauth_required".to_owned())
            }
            _ => {}
        }
    }
    if let Some(findings) = obj.get("findings").and_then(Value::as_array) {
        for finding in findings {
            for k in ["code", "reason"] {
                if let Some(s) = finding.get(k).and_then(Value::as_str) {
                    out.push(s.to_owned());
                }
            }
        }
    }
    if let Some(gem) = obj.get("gemini") {
        push_pool_health_reasons(gem, out);
    }
    for k in [
        "reason_code",
        "reason",
        "code",
        "error_code",
        "runtime_fault",
        "status",
    ] {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            out.push(s.to_owned());
        }
    }
}

/// Resolve highest-priority reason so terminal health/remediation states never collapse to `model_test_pending`.
fn resolve_pool_gemini_unschedulable_reason(
    ln: Option<&Value>,
    env: Option<&Value>,
    credential_health: Option<&Value>,
) -> Value {
    let mut candidates: Vec<String> = Vec::new();
    for src in [ln, env].into_iter().flatten() {
        for key in [
            "health_verdict",
            "credential_health",
            "account_health",
            "remediation",
        ] {
            if let Some(v) = src.get(key) {
                push_pool_health_reasons(v, &mut candidates);
            }
        }
        for key in ["unschedulable_reason", "disabled_reason"] {
            if let Some(s) = src.get(key).and_then(Value::as_str) {
                candidates.push(s.to_owned());
            }
        }
        if let Some(arr) = src.get("unavailable_reasons").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    candidates.push(s.to_owned());
                }
            }
        }
    }
    if let Some(ch) = credential_health {
        push_pool_health_reasons(ch, &mut candidates);
    }
    let mut best: Option<(u8, String)> = None;
    for raw in candidates {
        let Some((prio, canon)) = pool_reason_priority(&raw) else {
            continue;
        };
        if best.as_ref().is_none_or(|(bp, _)| prio < *bp) {
            best = Some((prio, canon));
        }
    }
    match best {
        Some((_, canon)) => Value::String(canon),
        None => json!("model_test_pending"),
    }
}

#[cfg(test)]
mod tests;
