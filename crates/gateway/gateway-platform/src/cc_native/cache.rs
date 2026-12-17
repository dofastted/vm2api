//! Prompt-caching breakpoint budget conservation, monotonic TTL repair, and rolling cache placement.

use super::build_cc_2_1_337_minimal_official_blocks;
use gateway_ir::{CacheControlMark, CacheTtl};
use gateway_proto::estimate_calibrated_text_tokens;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub(super) fn is_pure_control_wire_msg(msg: &Value) -> bool {
    msg.get("role").and_then(Value::as_str) == Some("system")
        && msg
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        && msg.get("output_config").is_some_and(Value::is_object)
}

pub(super) fn is_thinking_wire_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

pub(super) fn is_stampable_wire_msg(msg: &Value) -> bool {
    if is_pure_control_wire_msg(msg) {
        return false;
    }
    msg.get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| blocks.iter().any(|b| !is_thinking_wire_block(b)))
}

pub(super) fn wire_msg_has_cache_control(msg: &Value) -> bool {
    msg.get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|b| {
                !is_thinking_wire_block(b) && b.get("cache_control").is_some_and(Value::is_object)
            })
        })
}

pub(super) fn has_tail_message_breakpoint(messages: &[Value], tail_window: usize) -> bool {
    let stampable: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| is_stampable_wire_msg(m).then_some(i))
        .collect();
    if stampable.is_empty() {
        return true;
    }
    let keep = tail_window.max(1).min(stampable.len());
    stampable[stampable.len() - keep..]
        .iter()
        .any(|&idx| wire_msg_has_cache_control(&messages[idx]))
}

/// Carry a dropped block/directive's `cache_control` backward onto the immediately preceding
/// cacheable non-thinking block in `out_messages` (skipping pure-control turns and thinking
/// blocks, stripping `scope: "global"`, and preserving any existing `cache_control`).
pub(super) fn attach_carried_breakpoint_to_out_messages(
    out_messages: &mut [Value],
    mark: &CacheControlMark,
    default_ttl: CacheTtl,
) -> bool {
    let ttl = mark
        .ttl
        .unwrap_or(CacheTtl::Omitted)
        .resolve_with_default(default_ttl);
    let carried_cc = json!({
        "type": "ephemeral",
        "ttl": ttl.as_str(),
    });
    for msg in out_messages.iter_mut().rev() {
        if is_pure_control_wire_msg(msg) {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks.iter_mut().rev() {
            if is_thinking_wire_block(block) {
                continue;
            }
            let Some(obj) = block.as_object_mut() else {
                continue;
            };
            if obj.get("cache_control").is_some_and(Value::is_object) {
                return true;
            }
            obj.insert("cache_control".to_owned(), carried_cc);
            return true;
        }
    }
    false
}

/// Extracts and sanitizes CC 2.1.328+ top-level automatic `body.cache_control` from
/// `draft.passthrough().extra_fields`, keeping only legal ephemeral fields (`type`, optional `ttl`)
/// and capping `1h` to `5m` when `extended-cache-ttl` is disabled or `default_ttl == FiveMin`.
pub(super) fn extract_sanitized_top_level_cache_control(
    extra: &BTreeMap<String, Value>,
    default_ttl: CacheTtl,
    allow_extended_ttl: bool,
) -> Option<Value> {
    let obj = extra.get("cache_control")?.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("ephemeral") {
        return None;
    }
    let mut out = Map::new();
    out.insert("type".to_owned(), Value::String("ephemeral".to_owned()));
    match obj.get("ttl").and_then(Value::as_str).map(str::trim) {
        Some("5m") => {
            out.insert("ttl".to_owned(), Value::String("5m".to_owned()));
        }
        Some("1h") => {
            let eff = if !allow_extended_ttl || default_ttl == CacheTtl::FiveMin {
                "5m"
            } else {
                "1h"
            };
            out.insert("ttl".to_owned(), Value::String(eff.to_owned()));
        }
        _ => {
            // Omitted TTL is filled during monotonic repair using `default_ttl` / `saw_short_ttl`.
        }
    }
    Some(Value::Object(out))
}

/// Applies CC `2.1.337` rolling breakpoint #3 (`messages[1]` on Turn 1 -> `messages[last]` on
/// Turn 2+, `root-cwd-turn2.json:147,188`) and enforces Anthropic's global `<= 4` breakpoint
/// ceiling and monotonic TTL invariant (`1h` may never follow `5m`) across
/// `tools -> system -> messages -> top-level cache_control`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_cc_2_1_337_rolling_cache_and_repair(
    tools: &mut Option<Vec<Value>>,
    system: &mut Option<Vec<Value>>,
    messages: &mut [Value],
    top_level_cache_control: &mut Option<Value>,
    is_official_cc_inbound: bool,
    is_multi_turn: bool,
    system_is_gateway_injected: bool,
    reserved_gateway_system_breakpoints: usize,
    implicit_cache_minimum: Option<u64>,
    default_ttl: CacheTtl,
    allow_caching_scope: bool,
    allow_extended_ttl: bool,
    allow_rolling_breakpoint: bool,
) {
    let existing_total_breakpoints = tools
        .as_ref()
        .map(|arr| {
            arr.iter()
                .filter(|t| t.get("cache_control").is_some_and(Value::is_object))
                .count()
        })
        .unwrap_or(0)
        + system
            .as_ref()
            .map(|arr| {
                arr.iter()
                    .filter(|s| s.get("cache_control").is_some_and(Value::is_object))
                    .count()
            })
            .unwrap_or(0)
        + messages
            .iter()
            .map(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter(|b| b.get("cache_control").is_some_and(Value::is_object))
                            .count()
                    })
                    .unwrap_or(0)
            })
            .sum::<usize>()
        + usize::from(top_level_cache_control.is_some());

    let max_wire_breakpoints = if system.is_none() {
        4usize.saturating_sub(reserved_gateway_system_breakpoints)
    } else {
        4
    };

    // Rolling breakpoint #3 for third-party / fixed `2.1.337` layout:
    // - When spare breakpoint budget remains (`< 4`, accounting for CRAG-injected `system`
    //   breakpoints when `payload.system` is omitted), stamp the rolling breakpoint.
    // - Tail-coverage guard (#4195 Invariant 3): on multi-turn conversations without top-level
    //   automatic caching, if the tail window (last 2 stampable messages) has NO breakpoint
    //   (even if earlier messages/tools filled the budget), still stamp the tail cacheable
    //   non-thinking block so priority eviction below preserves the active tail and evicts
    //   stale/injected breakpoints first.
    let tail_uncovered_multi_turn = is_multi_turn
        && !is_official_cc_inbound
        && top_level_cache_control.is_none()
        && max_wire_breakpoints > 0
        && !has_tail_message_breakpoint(messages, 2);
    if allow_rolling_breakpoint
        && !is_official_cc_inbound
        && !messages.is_empty()
        && top_level_cache_control.is_none()
        && (existing_total_breakpoints + reserved_gateway_system_breakpoints < 4
            || tail_uncovered_multi_turn)
    {
        let delegated_system = system_is_gateway_injected && system.is_none();
        let target_idx = if is_multi_turn {
            messages.iter().rposition(is_stampable_wire_msg)
        } else {
            // Turn 1: ensure breakpoint #3 sits on `messages[1]` when already populated.
            // Never fall back to stamping `messages[0]` when `messages[1]` is a pure-control
            // `role: "system"` turn awaiting CRAG `# Environment` rebuild, or when CRAG owns
            // Turn-1 `system` / `# Environment` injection (`system_is_gateway_injected && system.is_none()`).
            let awaiting_crag_env =
                delegated_system || messages.get(1).is_some_and(is_pure_control_wire_msg);
            (!awaiting_crag_env).then_some(usize::from(messages.len() > 1))
        };
        if let Some((msg_idx, block_idx)) = target_idx.and_then(|msg_idx| {
            let block_idx = messages[msg_idx]
                .get("content")?
                .as_array()?
                .iter()
                .rposition(|b| !is_thinking_wire_block(b))?;
            implicit_cache_minimum
                .is_none_or(|minimum| {
                    let minimal_system = delegated_system
                        .then(|| build_cc_2_1_337_minimal_official_blocks("000", false));
                    rolling_prefix_reaches_cache_minimum(
                        tools.as_deref().unwrap_or_default(),
                        system
                            .as_deref()
                            .or(minimal_system.as_deref())
                            .unwrap_or_default(),
                        &messages[..=msg_idx],
                        block_idx,
                        minimum,
                    )
                })
                .then_some((msg_idx, block_idx))
        }) {
            if is_multi_turn {
                if let Some(msg1) = messages.get_mut(1) {
                    if msg1.get("role").and_then(Value::as_str) == Some("system") {
                        clear_message_cache_controls(msg1);
                    }
                }
            }
            stamp_cacheable_block(&mut messages[msg_idx]["content"][block_idx], default_ttl);
        }
    }

    // Sanitize illegal placements (`thinking`, `redacted_thinking`, `defer_loading`, non-system `global`).
    if let Some(tool_arr) = tools.as_mut() {
        for t in tool_arr.iter_mut() {
            if let Some(obj) = t.as_object_mut() {
                if obj.get("defer_loading").and_then(Value::as_bool) == Some(true) {
                    obj.remove("cache_control");
                } else if let Some(cc) = obj.get_mut("cache_control").and_then(Value::as_object_mut)
                {
                    cc.remove("scope");
                }
            }
        }
    }
    if let Some(sys_arr) = system.as_mut() {
        for s in sys_arr.iter_mut() {
            if let Some(cc) = s
                .as_object_mut()
                .and_then(|o| o.get_mut("cache_control"))
                .and_then(Value::as_object_mut)
            {
                if !allow_caching_scope {
                    cc.remove("scope");
                }
            }
        }
    }
    for m in messages.iter_mut() {
        if let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) {
            for b in blocks.iter_mut() {
                let is_thinking = matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                );
                if let Some(obj) = b.as_object_mut() {
                    if is_thinking {
                        obj.remove("cache_control");
                    } else if let Some(cc) =
                        obj.get_mut("cache_control").and_then(Value::as_object_mut)
                    {
                        cc.remove("scope");
                    }
                }
            }
        }
    }

    // Enforce global `<= 4` breakpoint limit across `tools -> system -> messages -> top-level`.
    #[derive(Clone, Copy)]
    enum Loc {
        Tool(usize),
        System(usize),
        Msg(usize, usize),
        TopLevel,
    }
    let collect_locs = |tools: &Option<Vec<Value>>,
                        system: &Option<Vec<Value>>,
                        messages: &[Value],
                        top_level: &Option<Value>|
     -> Vec<Loc> {
        let mut locs = Vec::new();
        if let Some(t_arr) = tools {
            for (i, t) in t_arr.iter().enumerate() {
                if t.get("cache_control").is_some_and(Value::is_object) {
                    locs.push(Loc::Tool(i));
                }
            }
        }
        if let Some(s_arr) = system {
            for (i, s) in s_arr.iter().enumerate() {
                if s.get("cache_control").is_some_and(Value::is_object) {
                    locs.push(Loc::System(i));
                }
            }
        }
        for (mi, m) in messages.iter().enumerate() {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for (bi, b) in blocks.iter().enumerate() {
                    if b.get("cache_control").is_some_and(Value::is_object) {
                        locs.push(Loc::Msg(mi, bi));
                    }
                }
            }
        }
        if top_level.as_ref().is_some_and(Value::is_object) {
            locs.push(Loc::TopLevel);
        }
        locs
    };

    let all_locs = collect_locs(tools, system, messages, top_level_cache_control);
    if all_locs.len() > max_wire_breakpoints {
        let mut stale_msgs = Vec::new();
        let mut tool_locs = Vec::new();
        let mut sys_locs = Vec::new();
        let mut tail_msgs = Vec::new();
        let msg_locs: Vec<Loc> = all_locs
            .iter()
            .copied()
            .filter(|l| matches!(l, Loc::Msg(_, _) | Loc::TopLevel))
            .collect();
        let keep_msg_tail = 2usize.min(msg_locs.len());
        let split = msg_locs.len() - keep_msg_tail;
        stale_msgs.extend_from_slice(&msg_locs[..split]);
        tail_msgs.extend_from_slice(&msg_locs[split..]);
        for l in &all_locs {
            match l {
                Loc::Tool(_) => tool_locs.push(*l),
                Loc::System(_) => sys_locs.push(*l),
                Loc::Msg(_, _) | Loc::TopLevel => {}
            }
        }
        let mut drop_order = Vec::new();
        if system_is_gateway_injected {
            // Evict gateway-injected system breakpoints (dynamic `system[3]` before static
            // `system[2]`, matching CRAG V6 `wire.rs` SSOT) before dropping caller breakpoints.
            sys_locs.reverse();
            drop_order.extend(sys_locs);
            drop_order.extend(stale_msgs);
            drop_order.extend(tool_locs);
            drop_order.extend(tail_msgs);
        } else {
            drop_order.extend(stale_msgs);
            drop_order.extend(tool_locs);
            drop_order.extend(sys_locs);
            drop_order.extend(tail_msgs);
        }

        let to_drop = all_locs.len() - max_wire_breakpoints;
        for loc in drop_order.into_iter().take(to_drop) {
            match loc {
                Loc::Tool(i) => {
                    if let Some(obj) = tools
                        .as_mut()
                        .and_then(|a| a.get_mut(i))
                        .and_then(Value::as_object_mut)
                    {
                        obj.remove("cache_control");
                    }
                }
                Loc::System(i) => {
                    if let Some(obj) = system
                        .as_mut()
                        .and_then(|a| a.get_mut(i))
                        .and_then(Value::as_object_mut)
                    {
                        obj.remove("cache_control");
                    }
                }
                Loc::Msg(mi, bi) => {
                    if let Some(obj) = messages
                        .get_mut(mi)
                        .and_then(|m| m.get_mut("content"))
                        .and_then(Value::as_array_mut)
                        .and_then(|a| a.get_mut(bi))
                        .and_then(Value::as_object_mut)
                    {
                        obj.remove("cache_control");
                    }
                }
                Loc::TopLevel => {
                    *top_level_cache_control = None;
                }
            }
        }
    }

    // Enforce monotonic TTL (`1h` -> `5m` allowed; `5m` -> `1h` forbidden) across
    // `tools -> system -> messages -> top-level`.
    let surviving = collect_locs(tools, system, messages, top_level_cache_control);
    let mut saw_short_ttl = false;
    for loc in surviving {
        let cc_opt = match loc {
            Loc::Tool(i) => tools
                .as_mut()
                .and_then(|a| a.get_mut(i))
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("cache_control"))
                .and_then(Value::as_object_mut),
            Loc::System(i) => system
                .as_mut()
                .and_then(|a| a.get_mut(i))
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("cache_control"))
                .and_then(Value::as_object_mut),
            Loc::Msg(mi, bi) => messages
                .get_mut(mi)
                .and_then(|m| m.get_mut("content"))
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(bi))
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("cache_control"))
                .and_then(Value::as_object_mut),
            Loc::TopLevel => top_level_cache_control
                .as_mut()
                .and_then(Value::as_object_mut),
        };
        let Some(cc) = cc_opt else {
            continue;
        };
        let force_five_min = !allow_extended_ttl || default_ttl == CacheTtl::FiveMin;
        if cc.get("ttl").is_none() {
            let fill = if saw_short_ttl || force_five_min {
                "5m"
            } else {
                default_ttl.as_str()
            };
            cc.insert("ttl".to_owned(), Value::String(fill.to_owned()));
        }
        if (saw_short_ttl || force_five_min) && cc.get("ttl").and_then(Value::as_str) == Some("1h")
        {
            cc.insert("ttl".to_owned(), Value::String("5m".to_owned()));
            cc.remove("scope");
        }
        if cc.get("ttl").and_then(Value::as_str) != Some("1h") {
            saw_short_ttl = true;
        }
    }
}

pub(super) fn clear_message_cache_controls(msg: &mut Value) {
    if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
        for b in blocks.iter_mut() {
            if let Some(obj) = b.as_object_mut() {
                obj.remove("cache_control");
            }
        }
    }
}

pub(super) fn rolling_prefix_reaches_cache_minimum(
    tools: &[Value],
    system: &[Value],
    messages_through_target: &[Value],
    target_block: usize,
    minimum: u64,
) -> bool {
    let last_msg = messages_through_target.len() - 1;
    let prefix =
        tools
            .iter()
            .chain(system)
            .chain(
                messages_through_target
                    .iter()
                    .enumerate()
                    .flat_map(|(idx, msg)| {
                        let blocks = msg["content"].as_array().map_or(&[][..], Vec::as_slice);
                        if idx == last_msg {
                            &blocks[..=target_block]
                        } else {
                            blocks
                        }
                    }),
            );
    let mut remaining = minimum;
    for block in prefix {
        remaining = remaining.saturating_sub(estimate_cache_prefix_block_tokens(block));
        if remaining == 0 {
            return true;
        }
    }
    false
}

pub(super) fn estimate_cache_prefix_block_tokens(block: &Value) -> u64 {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block["text"]
            .as_str()
            .map_or(0, estimate_calibrated_text_tokens),
        Some("thinking") => block["thinking"]
            .as_str()
            .map_or(0, estimate_calibrated_text_tokens),
        Some("redacted_thinking") => 0,
        Some("image" | "document") if block["source"]["type"] != "text" => 1_600,
        Some("tool_result") if block["content"].is_array() => block["content"]
            .as_array()
            .into_iter()
            .flatten()
            .map(estimate_cache_prefix_block_tokens)
            .sum(),
        _ => estimate_calibrated_text_tokens(&block.to_string()),
    }
}

pub(super) fn stamp_cacheable_block(block: &mut Value, ttl: CacheTtl) {
    if let Some(obj) = block.as_object_mut() {
        obj.entry("cache_control").or_insert_with(|| {
            json!({
                "type": "ephemeral",
                "ttl": ttl.as_str(),
            })
        });
    }
}
