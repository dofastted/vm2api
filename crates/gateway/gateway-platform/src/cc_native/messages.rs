//! Outbound `messages[]` staging, C3 placement rules, caller environment reminders, and block serialization.

use super::CcPromptMode;
use super::cache::{attach_carried_breakpoint_to_out_messages, is_pure_control_wire_msg};
use super::headers::{BETA_ADVISOR_TOOL, BETA_TOOL_PROVENANCE, is_advisor_history_payload};
use super::protocol::{sanitize_turn_output_config, serialize_inline_tool_op};
use super::system_prompt::CONTINUE_FALLBACK_TEXT;
use gateway_ir::{
    AttemptDraft, CacheControlMark, CacheTtl, DirectiveOrigin, DirectivePos, FlatBlock, FlatMedia,
    FlatRole, InlineToolOp, MediaKind, MediaSource, OfficialHarnessKind, ReminderWrapper,
    SealedBlob, SystemDirective, VendorProto,
};
use gateway_proto::wire::anthropic::{
    strip_official_boilerplate_from_reminder_text, strip_official_boilerplate_from_text,
};
use gateway_proto::{ClaudeCodeSpec, strip_billing_lines_from_text};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

// ============================================================================
// `messages[]` Assembly, `Leading` & `[mid-conv-system]` Placement (C3 Rules 1-3)
// ============================================================================

#[derive(Clone, Debug)]
enum StagedMessage {
    Conversation {
        role: FlatRole,
        blocks: Vec<Value>,
        /// User-side system / `<system-reminder>` blocks placed BELOW real user body blocks
        /// (preserving leading `tool_result` blocks first).
        reminder_blocks: Vec<Value>,
    },
    MidSystem {
        directive: Box<SystemDirective>,
        extra_inline_blocks: Vec<Value>,
    },
    /// Reminder block relocated out of a stripped `OfficialEnvBlock` (`messages[1]`) into the
    /// nearest preceding `user` turn so `messages[1]` stays pure-control for CRAG `# Environment` rebuild.
    FoldReminder(Value),
    CarryBreakpoint(CacheControlMark),
}

fn is_wrapped_caveat_block(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("<local-command-caveat>") && trimmed.ends_with("</local-command-caveat>")
}

fn is_user_system_reminder_item(item: &gateway_ir::FlatItem) -> bool {
    if item.role != FlatRole::User {
        return false;
    }
    if item.is_system_context {
        return true;
    }
    if item.readonly_protected {
        return false;
    }
    if let FlatBlock::Text {
        text,
        signature: None,
        ..
    } = &item.block
    {
        return ReminderWrapper::detect_and_unwrap(text).0 != ReminderWrapper::Plain
            || is_wrapped_caveat_block(text);
    }
    false
}

fn is_wire_reminder_block(block: &Value) -> bool {
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    let Some(text) = block.get("text").and_then(Value::as_str) else {
        return false;
    };
    ReminderWrapper::detect_and_unwrap(text).0 != ReminderWrapper::Plain
        || is_wrapped_caveat_block(text)
}

fn build_ordered_user_wire_blocks(blocks: &[Value], reminder_blocks: &[Value]) -> Vec<Value> {
    let mut tool_results = Vec::new();
    let mut body = Vec::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            tool_results.push(b.clone());
        } else {
            body.push(b.clone());
        }
    }
    let mut out = Vec::with_capacity(tool_results.len() + body.len() + reminder_blocks.len());
    out.extend(tool_results);
    out.extend(body);
    out.extend(reminder_blocks.iter().cloned());
    out
}

fn merge_user_wire_blocks(
    existing: &mut Vec<Value>,
    incoming_body: &[Value],
    incoming_reminders: &[Value],
) {
    let mut tool_results = Vec::new();
    let mut body = Vec::new();
    let mut reminders = Vec::new();
    for b in existing.drain(..) {
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            tool_results.push(b);
        } else if is_wire_reminder_block(&b) {
            reminders.push(b);
        } else {
            body.push(b);
        }
    }
    for b in incoming_body {
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            tool_results.push(b.clone());
        } else {
            body.push(b.clone());
        }
    }
    reminders.extend(incoming_reminders.iter().cloned());
    existing.reserve(tool_results.len() + body.len() + reminders.len());
    existing.extend(tool_results);
    existing.extend(body);
    existing.extend(reminders);
}

/// Splits leading balanced `<system-reminder>` segments concatenated ahead of real user text
/// inside a single non-`is_system_context` `user` text block (e.g. OpenAI Chat/Responses/Gemini).
fn split_leading_reminders_from_user_text(raw: &str) -> Option<(Vec<String>, String)> {
    let mut cursor = raw;
    let mut reminders = Vec::new();
    while let Some(seg_end) = ReminderWrapper::find_leading_balanced_reminder_end(cursor) {
        let seg = cursor[..seg_end].trim();
        if ReminderWrapper::detect_and_unwrap(seg).0 == ReminderWrapper::Plain {
            break;
        }
        reminders.push(seg.to_owned());
        cursor = &cursor[seg_end..];
    }
    if reminders.is_empty() {
        return None;
    }
    let rest = cursor
        .strip_prefix("\r\n")
        .or_else(|| cursor.strip_prefix('\n'))
        .unwrap_or(cursor);
    if rest.trim().is_empty() {
        return None;
    }
    Some((reminders, rest.to_owned()))
}

fn directive_cache_control(dir: &SystemDirective) -> Option<CacheControlMark> {
    dir.cache_control.clone().or_else(|| {
        dir.turn_controls
            .as_ref()
            .and_then(|tc| tc.cache_control.clone())
    })
}

fn staged_has_preceding_content(staged: &[StagedMessage]) -> bool {
    staged.iter().any(|entry| match entry {
        StagedMessage::Conversation {
            blocks,
            reminder_blocks,
            ..
        } => !blocks.is_empty() || !reminder_blocks.is_empty(),
        StagedMessage::MidSystem {
            directive,
            extra_inline_blocks,
        } => {
            !extra_inline_blocks.is_empty()
                || !directive
                    .turn_controls
                    .as_ref()
                    .is_some_and(|tc| tc.is_pure_output_control(&directive.text))
        }
        StagedMessage::FoldReminder(_) => true,
        StagedMessage::CarryBreakpoint(_) => false,
    })
}

fn push_staged_after_item_entries(staged: &mut Vec<StagedMessage>, entries: Vec<StagedMessage>) {
    for entry in entries {
        if matches!(entry, StagedMessage::CarryBreakpoint(_))
            && !staged_has_preceding_content(staged)
        {
            continue;
        }
        staged.push(entry);
    }
}

fn stripped_directive_as_pure_control(dir: &SystemDirective) -> Option<SystemDirective> {
    let tc = dir.turn_controls.as_ref()?;
    let out_cfg = tc.output_config.as_ref().filter(|v| !v.is_null())?.clone();
    Some(SystemDirective {
        origin: DirectiveOrigin::MidTurnContext,
        role_hint: dir.role_hint,
        position: dir.position,
        wrapper: ReminderWrapper::Plain,
        text: String::new(),
        cache_control: None,
        turn_controls: Some(gateway_ir::TurnControls {
            output_config: Some(out_cfg),
            clear_at: None,
            cache_control: None,
        }),
    })
}

// Surviving custom directives and embedded reminders must not reintroduce caller
// locale settings. Keep ordinary text (e.g. "Language: Rust") outside the section.
fn is_region_field(field: &str) -> bool {
    field.split_once([':', '=']).is_some_and(|(label, _)| {
        ["timezone", "time zone", "tz", "locale", "language"]
            .iter()
            .any(|key| label.trim().eq_ignore_ascii_case(key))
    })
}

fn without_caller_region(text: &str) -> Option<String> {
    if !text.contains("# Environment") && !text.contains("<env>") {
        return None;
    }
    let mut in_env = false;
    let mut output = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed == "<env>" || trimmed.starts_with("</") {
            in_env = matches!(trimmed, "# Environment" | "<env>");
        }
        let start = offset;
        offset += line.len();
        let field = trimmed.trim_start_matches(['-', '*']).trim_start();
        if in_env && is_region_field(field) {
            output.get_or_insert_with(|| text[..start].to_owned());
            continue;
        }
        // Older CC clients can put both region fields on the OS version bullet.
        if in_env
            && field
                .split_once(':')
                .is_some_and(|(k, _)| k.eq_ignore_ascii_case("OS Version"))
            && let Some((pos, _)) = line
                .match_indices(" - ")
                .find(|(pos, _)| is_region_field(&line[pos + 3..]))
        {
            let out = output.get_or_insert_with(|| text[..start].to_owned());
            out.push_str(&line[..pos]);
            if line.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        if let Some(out) = &mut output {
            out.push_str(line);
        }
    }
    output
}

pub(super) fn strip_caller_region(draft: &AttemptDraft) -> Option<AttemptDraft> {
    let mut cleaned = None;
    for (index, dir) in draft.directives().iter().enumerate() {
        if let Some(text) = without_caller_region(&dir.text) {
            cleaned
                .get_or_insert_with(|| draft.clone())
                .directives_mut()[index]
                .text = text;
        }
    }
    for (index, item) in draft.items().iter().enumerate() {
        if item.role != FlatRole::User || item.readonly_protected {
            continue;
        }
        let FlatBlock::Text {
            text,
            signature: None,
            ..
        } = &item.block
        else {
            continue;
        };
        if !text.trim_start().starts_with("<system-reminder") {
            continue;
        }
        if let Some(value) = without_caller_region(text) {
            let item = &mut cleaned.get_or_insert_with(|| draft.clone()).items_mut()[index];
            if let FlatBlock::Text { text, .. } = &mut item.block {
                *text = value;
            }
        }
    }
    cleaned
}

// Recover validated caller `PWD=` from stripped `# Environment` / `<env>` blocks when the
// sanitizer did not already capture a working directory. Cross-OS `Platform`/`Shell`/`OS Version`
// facts are intentionally NOT injected into `messages[0]`: CRAG assembles the single slot-aligned
// `# Environment` (native `messages[1]` on 5.x, `system[3]` on 4.x) via `prompt_spec.sections.environment`.
pub(super) fn extract_caller_pwd_from_env_directives(draft: &AttemptDraft) -> Option<String> {
    for dir in draft.directives() {
        let mut in_env = false;
        for line in dir.text.lines().map(str::trim) {
            if line.starts_with('#') || line == "<env>" || line == "</env>" {
                in_env = matches!(line, "# Environment" | "<env>");
                continue;
            }
            if !in_env {
                continue;
            }
            let Some((key, value)) = line
                .trim_start_matches(['-', '*'])
                .trim()
                .split_once([':', '='])
            else {
                continue;
            };
            if key.trim().eq_ignore_ascii_case("PWD") {
                if let Some(valid) = gateway_ir::validate_caller_cwd(value.trim()) {
                    return Some(valid);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assemble_cc_messages(
    draft: &AttemptDraft,
    caller_environment: Option<String>,
    prompt_mode: CcPromptMode,
    builtin_task_kind: Option<&'static str>,
    is_shm_channel: bool,
    allow_per_turn_control: bool,
    allow_mid_conv_clear_at: bool,
    allow_mid_conv_tools: bool,
    allow_effort: bool,
    default_ttl: CacheTtl,
    rejected_betas: &HashSet<String>,
    spec: &ClaudeCodeSpec,
) -> (Vec<Value>, bool) {
    let is_official_cc_inbound = false;
    // 1. Collect leading custom system blocks (`messages[0].content[..]`).
    let mut leading_reminder_blocks: Vec<Value> = Vec::new();
    if let Some(text) = caller_environment {
        leading_reminder_blocks.push(make_text_block_no_global_scope(text, None, default_ttl));
    }
    let mut leading_mid_directives: Vec<SystemDirective> = Vec::new();

    for dir in draft.directives() {
        if dir.position != DirectivePos::Leading {
            continue;
        }
        match dir.origin {
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate) => {
                continue;
            }
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock) => {
                // In `Zero` mode, non-control leading `OfficialEnvBlock` directives have their
                // surviving co-located custom instructions placed directly in `payload.system`
                // (never relocated into `messages[0]`).
                if prompt_mode == CcPromptMode::Zero && dir.turn_controls.is_none() {
                    continue;
                }
                if is_shm_channel || !is_official_cc_inbound {
                    let env_stripped =
                        gateway_proto::body_prep::strip_official_env_section_from_directive(
                            &dir.text,
                        );
                    let remaining = match strip_official_boilerplate_from_text(&env_stripped) {
                        Some(cleaned) => cleaned,
                        None => env_stripped,
                    };
                    let effective = remaining.trim();
                    if effective.is_empty() {
                        if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                            leading_mid_directives.push(pure_dir);
                        }
                        continue;
                    }
                    // Surgical `# Environment` stripping: preserve co-located non-environment
                    // sections (e.g. `# MCP Server Instructions`, `# Language`, `# Advisor Tool`, Skills).
                    let wrapped = ReminderWrapper::wrap_bare_idempotent(effective, true);
                    if !wrapped.trim().is_empty() {
                        let cc = if matches!(
                            prompt_mode,
                            CcPromptMode::Official | CcPromptMode::OfficialFull
                        ) {
                            None
                        } else {
                            dir.cache_control.as_ref()
                        };
                        leading_reminder_blocks.push(make_text_block_no_global_scope(
                            wrapped,
                            cc,
                            default_ttl,
                        ));
                    }
                    if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                        leading_mid_directives.push(pure_dir);
                    }
                    continue;
                }
                leading_mid_directives.push(dir.clone());
            }
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock) => {
                if is_shm_channel || !is_official_cc_inbound {
                    if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                        leading_mid_directives.push(pure_dir);
                    }
                    continue;
                }
                let wrapped = dir.wrapper.wrap_idempotent(&dir.text, false);
                if !wrapped.trim().is_empty() {
                    let cc = if matches!(
                        prompt_mode,
                        CcPromptMode::Official | CcPromptMode::OfficialFull
                    ) {
                        None
                    } else {
                        dir.cache_control.as_ref()
                    };
                    leading_reminder_blocks.push(make_text_block_no_global_scope(
                        wrapped,
                        cc,
                        default_ttl,
                    ));
                }
            }
            DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity) => {
                continue;
            }
            DirectiveOrigin::CustomSystem | DirectiveOrigin::MidTurnContext => {
                // In `Zero` and `Custom`, leading non-control directives are
                // emitted directly into `payload.system` — NEVER duplicate into `messages[0]`.
                if matches!(prompt_mode, CcPromptMode::Zero | CcPromptMode::Custom)
                    && dir.origin == DirectiveOrigin::CustomSystem
                    && dir.turn_controls.is_none()
                {
                    continue;
                }
                // Pure built-in fixed tasks (`compact` / `title` / `auto_mode_classifier`):
                // strip caller's version-specific built-in system block so CRAG emits its
                // locked-version built-in template without duplicating caller boilerplate.
                if let Some(kind) = builtin_task_kind {
                    if gateway_proto::wire::anthropic::is_builtin_task_boilerplate_text(
                        &dir.text, kind,
                    ) {
                        if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                            leading_mid_directives.push(pure_dir);
                        }
                        continue;
                    }
                }
                // Strip CC official boilerplate unconditionally across ALL protocols & origins!
                let effective_owned: String = match strip_official_boilerplate_from_text(&dir.text)
                {
                    Some(cleaned) if cleaned.trim().is_empty() => {
                        if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                            leading_mid_directives.push(pure_dir);
                        }
                        continue;
                    }
                    Some(cleaned) => cleaned,
                    None => dir.text.clone(),
                };
                let effective = effective_owned.trim();
                if effective.is_empty() {
                    if dir
                        .turn_controls
                        .as_ref()
                        .is_some_and(|tc| tc.is_pure_output_control(effective))
                    {
                        leading_mid_directives.push(dir.clone());
                    }
                    continue;
                }
                // #22 Rule 3: Always wrap custom system in canonical bare `<system-reminder>`
                // with the `MHi` override preamble (never generating `id=`).
                let wrapped = if is_official_cc_inbound {
                    dir.wrapper.wrap_idempotent(effective, true)
                } else {
                    ReminderWrapper::wrap_bare_idempotent(effective, true)
                };
                if !wrapped.trim().is_empty() {
                    // Scheme A (#4195): in fixed-official mode (`Official` / `OfficialFull`),
                    // gateway/CRAG owns the `system[]` cache prefix. Never migrate a leading
                    // `system[]` breakpoint into `messages[0]`, where it becomes a static
                    // head marker that consumes message budget and blinds rolling tail guards.
                    let cc = if matches!(
                        prompt_mode,
                        CcPromptMode::Official | CcPromptMode::OfficialFull
                    ) && dir.origin == DirectiveOrigin::CustomSystem
                    {
                        None
                    } else {
                        dir.cache_control.as_ref()
                    };
                    leading_reminder_blocks.push(make_text_block_no_global_scope(
                        wrapped,
                        cc,
                        default_ttl,
                    ));
                }
            }
        }
    }

    // Index `AfterItem(idx)` directives by item index, preserving carried breakpoints
    // when boilerplate/env directives are stripped (#4195 Invariant 2).
    let mut after_item_dirs: BTreeMap<usize, Vec<StagedMessage>> = BTreeMap::new();
    for dir in draft.directives() {
        if let DirectivePos::AfterItem(idx) = dir.position {
            match dir.origin {
                DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
                | DirectiveOrigin::OfficialHarness(OfficialHarnessKind::AgyCliIdentity) => {
                    if let Some(cc) = directive_cache_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::CarryBreakpoint(cc));
                    }
                    if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::MidSystem {
                                directive: Box::new(pure_dir),
                                extra_inline_blocks: Vec::new(),
                            });
                    }
                    continue;
                }
                DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock)
                    if is_shm_channel || !is_official_cc_inbound =>
                {
                    let env_stripped =
                        gateway_proto::body_prep::strip_official_env_section_from_directive(
                            &dir.text,
                        );
                    let remaining = match strip_official_boilerplate_from_text(&env_stripped) {
                        Some(cleaned) => cleaned,
                        None => env_stripped,
                    };
                    let effective = remaining.trim();
                    if effective.is_empty() {
                        // #74 cascade guard + #4195 carry-over: never swallow per-turn
                        // `output_config` or `cache_control` when stripping pure `# Environment`!
                        if let Some(cc) = directive_cache_control(dir) {
                            after_item_dirs
                                .entry(idx)
                                .or_default()
                                .push(StagedMessage::CarryBreakpoint(cc));
                        }
                        if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                            after_item_dirs.entry(idx).or_default().push(
                                StagedMessage::MidSystem {
                                    directive: Box::new(pure_dir),
                                    extra_inline_blocks: Vec::new(),
                                },
                            );
                        }
                        continue;
                    }
                    // Surgical `# Environment` stripping on mixed `messages[1]` `role: "system"`
                    // turns: drop ONLY `# Environment` / model / date / `<total_tokens>`, fold the
                    // surviving non-environment sections (`# MCP Server Instructions`, `# Language`,
                    // `# Advisor Tool`, deferred tools, Skills) into the preceding `user` turn as a
                    // `<system-reminder>`, and keep `messages[1]` pure-control so CRAG rebuilds the
                    // slot-aligned `# Environment` (with `caller_cwd`) in `messages[1]`!
                    let wrapped = ReminderWrapper::wrap_bare_idempotent(effective, false);
                    if !wrapped.trim().is_empty() {
                        let cc = directive_cache_control(dir);
                        let reminder_blk =
                            make_text_block_no_global_scope(wrapped, cc.as_ref(), default_ttl);
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::FoldReminder(reminder_blk));
                    } else if let Some(cc) = directive_cache_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::CarryBreakpoint(cc));
                    }
                    if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::MidSystem {
                                directive: Box::new(pure_dir),
                                extra_inline_blocks: Vec::new(),
                            });
                    }
                    continue;
                }
                DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialAttributionBlock)
                    if is_shm_channel || !is_official_cc_inbound =>
                {
                    // #74 cascade guard + #4195 carry-over: never swallow per-turn
                    // `output_config` or `cache_control` when stripping attribution!
                    if let Some(cc) = directive_cache_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::CarryBreakpoint(cc));
                    }
                    if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::MidSystem {
                                directive: Box::new(pure_dir),
                                extra_inline_blocks: Vec::new(),
                            });
                    }
                    continue;
                }
                DirectiveOrigin::CustomSystem | DirectiveOrigin::MidTurnContext
                    if !is_official_cc_inbound =>
                {
                    if let Some(cleaned) = strip_official_boilerplate_from_text(&dir.text) {
                        if cleaned.trim().is_empty() {
                            if let Some(cc) = directive_cache_control(dir) {
                                after_item_dirs
                                    .entry(idx)
                                    .or_default()
                                    .push(StagedMessage::CarryBreakpoint(cc));
                            }
                            if let Some(pure_dir) = stripped_directive_as_pure_control(dir) {
                                after_item_dirs.entry(idx).or_default().push(
                                    StagedMessage::MidSystem {
                                        directive: Box::new(pure_dir),
                                        extra_inline_blocks: Vec::new(),
                                    },
                                );
                            }
                            continue;
                        }
                        let mut updated = dir.clone();
                        updated.text = cleaned;
                        after_item_dirs
                            .entry(idx)
                            .or_default()
                            .push(StagedMessage::MidSystem {
                                directive: Box::new(updated),
                                extra_inline_blocks: Vec::new(),
                            });
                        continue;
                    }
                }
                _ => {}
            }
            after_item_dirs
                .entry(idx)
                .or_default()
                .push(StagedMessage::MidSystem {
                    directive: Box::new(dir.clone()),
                    extra_inline_blocks: Vec::new(),
                });
        }
    }

    // 2. Convert `draft.items()` into `StagedMessage` runs while attaching `AfterItem(idx)`
    //    directives at exact item boundaries and stripping leaked boilerplate from user reminders.
    let mut staged: Vec<StagedMessage> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        let mut item_override: Option<gateway_ir::FlatItem> = None;
        // Issue #4195 (Diff A5): In fixed-official mode (`official` / `official_full`), strip
        // standalone `<total_tokens>... tokens left</total_tokens>` volatile noise blocks inside
        // `role: "user"` content arrays (e.g. trailing after `tool_result`) and carry their
        // `cache_control` (preserving `ttl`) back onto the preceding retained block.
        if matches!(
            prompt_mode,
            CcPromptMode::Official | CcPromptMode::OfficialFull
        ) && item.role == FlatRole::User
            && !item.readonly_protected
        {
            if let FlatBlock::Text {
                text,
                signature: None,
                ..
            } = &item.block
            {
                if gateway_proto::body_prep::is_standalone_total_tokens_reminder(text) {
                    if let Some(ttl) = item.cache_ttl {
                        if staged_has_preceding_content(&staged) {
                            staged.push(StagedMessage::CarryBreakpoint(
                                CacheControlMark::ephemeral(ttl),
                            ));
                        }
                    }
                    if let Some(entries) = after_item_dirs.remove(&idx) {
                        push_staged_after_item_entries(&mut staged, entries);
                    }
                    continue;
                }
            }
        }

        let is_reminder_item = is_user_system_reminder_item(item);
        if !is_official_cc_inbound && is_reminder_item && !item.readonly_protected {
            if let FlatBlock::Text {
                text,
                signature: None,
                phase,
            } = &item.block
            {
                if let Some(cleaned) = strip_official_boilerplate_from_reminder_text(text) {
                    if cleaned.trim().is_empty() {
                        if let Some(ttl) = item.cache_ttl {
                            if staged_has_preceding_content(&staged) {
                                staged.push(StagedMessage::CarryBreakpoint(
                                    CacheControlMark::ephemeral(ttl),
                                ));
                            }
                        }
                        if let Some(entries) = after_item_dirs.remove(&idx) {
                            push_staged_after_item_entries(&mut staged, entries);
                        }
                        continue;
                    }
                    let mut updated = item.clone();
                    updated.block = FlatBlock::Text {
                        text: cleaned,
                        signature: None,
                        phase: phase.clone(),
                    };
                    item_override = Some(updated);
                }
            }
        }

        // Also handle concatenated `<system-reminder>...</system-reminder>\n<user text>` inside
        // a single user text item (e.g. OpenAI Chat/Responses/Gemini) so reminders are stripped
        // of CC boilerplate and placed BELOW the real user text.
        if !is_official_cc_inbound
            && !is_reminder_item
            && item.role == FlatRole::User
            && !item.readonly_protected
        {
            if let FlatBlock::Text {
                text,
                signature: None,
                phase,
            } = &item.block
            {
                if let Some((raw_reminders, rest_user_text)) =
                    split_leading_reminders_from_user_text(text)
                {
                    let mut cleaned_reminders: Vec<Value> = Vec::new();
                    for rem in raw_reminders {
                        let effective = match strip_official_boilerplate_from_reminder_text(&rem) {
                            Some(cleaned) => cleaned,
                            None => rem,
                        };
                        if !effective.trim().is_empty() {
                            cleaned_reminders.push(make_text_block_no_global_scope(
                                effective,
                                None,
                                default_ttl,
                            ));
                        }
                    }
                    let mut body_item = item.clone();
                    body_item.block = FlatBlock::Text {
                        text: rest_user_text,
                        signature: None,
                        phase: phase.clone(),
                    };
                    let body_block =
                        serialize_flat_item_block(&body_item, default_ttl, rejected_betas, spec);
                    match staged.last_mut() {
                        Some(StagedMessage::Conversation {
                            role,
                            blocks,
                            reminder_blocks,
                        }) if *role == FlatRole::User => {
                            if let Some(bv) = body_block {
                                blocks.push(bv);
                            }
                            reminder_blocks.extend(cleaned_reminders);
                        }
                        _ => {
                            let mut blocks = Vec::new();
                            if let Some(bv) = body_block {
                                blocks.push(bv);
                            }
                            if !blocks.is_empty() || !cleaned_reminders.is_empty() {
                                staged.push(StagedMessage::Conversation {
                                    role: FlatRole::User,
                                    blocks,
                                    reminder_blocks: cleaned_reminders,
                                });
                            }
                        }
                    }
                    if let Some(entries) = after_item_dirs.remove(&idx) {
                        push_staged_after_item_entries(&mut staged, entries);
                    }
                    continue;
                }
            }
        }

        if is_shm_channel
            && is_official_cc_inbound
            && item.is_system_context
            && matches!(
                &item.block,
                FlatBlock::Text { text, .. }
                    if text.contains("Attribution for git commits and pull requests")
            )
        {
            if let Some(ttl) = item.cache_ttl {
                if staged_has_preceding_content(&staged) {
                    staged.push(StagedMessage::CarryBreakpoint(CacheControlMark::ephemeral(
                        ttl,
                    )));
                }
            }
            if let Some(entries) = after_item_dirs.remove(&idx) {
                push_staged_after_item_entries(&mut staged, entries);
            }
            continue;
        }

        // Inline `tool_addition` / `tool_removal` must reside inside a `role: "system"` turn
        // rather than `user` or `assistant` (`crag-321-rectifier.mjs:44, 216`).
        if let FlatBlock::InlineToolOp(op) = &item.block {
            if matches!(
                op,
                InlineToolOp::ToolAddition { .. } | InlineToolOp::ToolRemoval { .. }
            ) {
                let mut emitted = false;
                if allow_mid_conv_tools {
                    if let Some(mut op_val) = serialize_inline_tool_op(op, rejected_betas, spec) {
                        if let (Some(item_ttl), Some(obj)) =
                            (item.cache_ttl, op_val.as_object_mut())
                        {
                            let effective_ttl = item_ttl.resolve_with_default(default_ttl);
                            obj.insert(
                                "cache_control".to_owned(),
                                json!({
                                    "type": "ephemeral",
                                    "ttl": effective_ttl.as_str(),
                                }),
                            );
                        }
                        staged.push(StagedMessage::MidSystem {
                            directive: Box::new(SystemDirective {
                                origin: DirectiveOrigin::MidTurnContext,
                                role_hint: gateway_ir::DirectiveRole::System,
                                position: DirectivePos::AfterItem(idx),
                                wrapper: ReminderWrapper::Plain,
                                text: String::new(),
                                cache_control: None,
                                turn_controls: None,
                            }),
                            extra_inline_blocks: vec![op_val],
                        });
                        emitted = true;
                    }
                }
                if !emitted {
                    if let Some(ttl) = item.cache_ttl {
                        if staged_has_preceding_content(&staged) {
                            staged.push(StagedMessage::CarryBreakpoint(
                                CacheControlMark::ephemeral(ttl),
                            ));
                        }
                    }
                }
                if let Some(entries) = after_item_dirs.remove(&idx) {
                    push_staged_after_item_entries(&mut staged, entries);
                }
                continue;
            }
        }

        let item = item_override.as_ref().unwrap_or(item);
        if let Some(block_val) = serialize_flat_item_block(item, default_ttl, rejected_betas, spec)
        {
            match staged.last_mut() {
                Some(StagedMessage::Conversation {
                    role,
                    blocks,
                    reminder_blocks,
                }) if *role == item.role => {
                    if is_reminder_item {
                        reminder_blocks.push(block_val);
                    } else {
                        blocks.push(block_val);
                    }
                }
                _ => {
                    if is_reminder_item {
                        staged.push(StagedMessage::Conversation {
                            role: item.role,
                            blocks: Vec::new(),
                            reminder_blocks: vec![block_val],
                        });
                    } else {
                        staged.push(StagedMessage::Conversation {
                            role: item.role,
                            blocks: vec![block_val],
                            reminder_blocks: Vec::new(),
                        });
                    }
                }
            }
        }

        if let Some(entries) = after_item_dirs.remove(&idx) {
            push_staged_after_item_entries(&mut staged, entries);
        }
    }
    for (_, entries) in after_item_dirs {
        push_staged_after_item_entries(&mut staged, entries);
    }

    // 3. C3 Rule 2: Guarantee `messages[0]` is ALWAYS a valid `role: "user"` turn!
    //    Never allow `messages[0].role == "system"` or `"assistant"`.
    //    Relocated top-level `system` (`leading_reminder_blocks`) and inbound user `<system-reminder>`
    //    blocks are ALWAYS placed BELOW real user body blocks (keeping leading `tool_result` blocks
    //    first, then user body blocks, then `leading_reminder_blocks`, then inbound reminders).
    let has_leading_user = matches!(
        staged.first(),
        Some(StagedMessage::Conversation {
            role: FlatRole::User,
            blocks,
            reminder_blocks,
        }) if !blocks.is_empty() || !reminder_blocks.is_empty()
    );

    let mut used_synthetic_continue_for_fp3 = false;
    if has_leading_user {
        if !leading_reminder_blocks.is_empty() {
            if let Some(StagedMessage::Conversation {
                reminder_blocks, ..
            }) = staged.first_mut()
            {
                let mut combined = leading_reminder_blocks;
                combined.append(reminder_blocks);
                *reminder_blocks = combined;
            }
        }
    } else {
        let (synth_blocks, synth_reminders) = if leading_reminder_blocks.is_empty() {
            used_synthetic_continue_for_fp3 = true;
            (
                vec![json!({ "type": "text", "text": CONTINUE_FALLBACK_TEXT })],
                Vec::new(),
            )
        } else {
            (Vec::new(), leading_reminder_blocks)
        };
        staged.insert(
            0,
            StagedMessage::Conversation {
                role: FlatRole::User,
                blocks: synth_blocks,
                reminder_blocks: synth_reminders,
            },
        );
    }

    // Attach any `leading_mid_directives` (e.g. official `# Environment` parsed as Leading)
    // immediately after `messages[0]` (`role: "user"`).
    if !leading_mid_directives.is_empty() {
        let insert_pos = 1usize.min(staged.len());
        for (offset, d) in leading_mid_directives.into_iter().enumerate() {
            staged.insert(
                insert_pos + offset,
                StagedMessage::MidSystem {
                    directive: Box::new(d),
                    extra_inline_blocks: Vec::new(),
                },
            );
        }
    }

    // Note: Do NOT inject a Turn-1-only synthetic `messages[1]` `# Environment` turn here;
    // injecting it on Turn 1 and omitting it on Turn 2 breaks Turn 1 -> Turn 2 cache prefix
    // (and mutates `messages[0]` on legacy 4.x models where mid-conv system folds in-place).
    // Environment injection is governed uniformly by CRAG V6 `crag_prompt_spec.sections.environment`.

    // 5. Resolve all `MidSystem` entries against `[mid-conv-system]` positioning rules:
    //    - C3 Rule 3: Pure control empty blocks (`is_pure_output_control` and `extra_inline_blocks.is_empty()`)
    //      emit `{"role": "system", "content": [], "output_config": ...}` at any post-`messages[0]`
    //      position (exempt from `user -> system -> user` sandwich check) when `allow_per_turn_control`.
    //    - Non-empty mid-system turns: emit native `role: "system"` iff `allow_per_turn_control`,
    //      preceded by `user` (or server `*_tool_result` assistant), AND followed by `assistant`
    //      or end-of-array. Otherwise fold in-place into the preceding `user` turn's tail wrapped
    //      idempotently in bare `<system-reminder>`!
    let mut out_messages: Vec<Value> = Vec::with_capacity(staged.len());
    let mut deferred_pure_controls: Vec<Value> = Vec::new();

    for idx in 0..staged.len() {
        match &staged[idx] {
            StagedMessage::Conversation {
                role,
                blocks,
                reminder_blocks,
            } => {
                if blocks.is_empty() && reminder_blocks.is_empty() {
                    continue;
                }
                let role_str = match role {
                    FlatRole::User => "user",
                    FlatRole::Assistant => "assistant",
                };
                // Merge if consecutive same-role conversation messages arose after folding.
                if let Some(last) = out_messages.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some(role_str)
                    && last.get("output_config").is_none()
                    && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
                {
                    if *role == FlatRole::User {
                        merge_user_wire_blocks(arr, blocks, reminder_blocks);
                    } else {
                        arr.extend(blocks.iter().cloned());
                    }
                    if *role == FlatRole::User && !deferred_pure_controls.is_empty() {
                        for cfg_val in deferred_pure_controls.drain(..) {
                            push_pure_control_system(&mut out_messages, cfg_val);
                        }
                    }
                    continue;
                }
                let wire_blocks = if *role == FlatRole::User {
                    build_ordered_user_wire_blocks(blocks, reminder_blocks)
                } else {
                    blocks.clone()
                };
                out_messages.push(json!({
                    "role": role_str,
                    "content": wire_blocks,
                }));
                if *role == FlatRole::User && !deferred_pure_controls.is_empty() {
                    for cfg_val in deferred_pure_controls.drain(..) {
                        push_pure_control_system(&mut out_messages, cfg_val);
                    }
                }
            }
            StagedMessage::FoldReminder(blk) => {
                fold_reminder_into_nearest_user(&mut out_messages, blk.clone());
            }
            StagedMessage::CarryBreakpoint(mark) => {
                attach_carried_breakpoint_to_out_messages(&mut out_messages, mark, default_ttl);
            }
            StagedMessage::MidSystem {
                directive,
                extra_inline_blocks,
            } => {
                let cleaned_out_cfg = directive
                    .turn_controls
                    .as_ref()
                    .and_then(|tc| tc.output_config.as_ref())
                    .and_then(|cfg| sanitize_turn_output_config(cfg, allow_effort));

                // C3 Rule 3: Pure output-control empty turn (`content: []` + `output_config`).
                let is_pure_ctrl = extra_inline_blocks.is_empty()
                    && directive
                        .turn_controls
                        .as_ref()
                        .is_some_and(|tc| tc.is_pure_output_control(&directive.text));
                if is_pure_ctrl {
                    if let Some(cc) = directive_cache_control(directive) {
                        attach_carried_breakpoint_to_out_messages(
                            &mut out_messages,
                            &cc,
                            default_ttl,
                        );
                    }
                    if allow_per_turn_control && let Some(cfg_val) = cleaned_out_cfg {
                        if prev_non_pure_has_tool_use(&out_messages)
                            && next_conversation_has_tool_result(&staged[idx + 1..])
                        {
                            deferred_pure_controls.push(cfg_val);
                        } else {
                            push_pure_control_system(&mut out_messages, cfg_val);
                        }
                    }
                    continue;
                }

                let stripped_text = strip_billing_lines_from_text(&directive.text);
                if stripped_text.trim().is_empty() && extra_inline_blocks.is_empty() {
                    if let Some(cc) = directive_cache_control(directive) {
                        attach_carried_breakpoint_to_out_messages(
                            &mut out_messages,
                            &cc,
                            default_ttl,
                        );
                    }
                    if allow_per_turn_control && let Some(cfg_val) = cleaned_out_cfg {
                        if prev_non_pure_has_tool_use(&out_messages)
                            && next_conversation_has_tool_result(&staged[idx + 1..])
                        {
                            deferred_pure_controls.push(cfg_val);
                        } else {
                            push_pure_control_system(&mut out_messages, cfg_val);
                        }
                    }
                    continue;
                }

                let valid_prev = can_precede_non_directive_system(&out_messages);
                let next_non_pure_role = find_next_non_pure_role(&staged[idx + 1..]);
                let valid_next = matches!(next_non_pure_role, None | Some(FlatRole::Assistant));

                if allow_per_turn_control && valid_prev && valid_next {
                    let mut content_blocks: Vec<Value> = Vec::new();
                    if !stripped_text.trim().is_empty() {
                        let cc_mark = directive.cache_control.as_ref().or_else(|| {
                            directive
                                .turn_controls
                                .as_ref()
                                .and_then(|tc| tc.cache_control.as_ref())
                        });
                        content_blocks.push(make_text_block_no_global_scope(
                            stripped_text,
                            cc_mark,
                            default_ttl,
                        ));
                    }
                    content_blocks.extend(extra_inline_blocks.iter().cloned());

                    let mut sys_msg = Map::new();
                    sys_msg.insert("role".to_owned(), Value::String("system".to_owned()));
                    sys_msg.insert("content".to_owned(), Value::Array(content_blocks));
                    if allow_mid_conv_clear_at
                        && let Some(clear_at) = directive
                            .turn_controls
                            .as_ref()
                            .and_then(|tc| tc.clear_at.clone())
                            .filter(|v| !v.is_null())
                    {
                        sys_msg.insert("clear_at".to_owned(), clear_at);
                    }
                    if let Some(cfg_val) = cleaned_out_cfg {
                        sys_msg.insert("output_config".to_owned(), cfg_val);
                    }
                    push_or_merge_non_directive_system(&mut out_messages, Value::Object(sys_msg));
                } else {
                    // Violates `[mid-conv-system]` sandwich constraints (e.g. `user -> system -> user`
                    // or `per-turn-control` disabled): fold in-place into the preceding `user` turn
                    // wrapped idempotently in bare `<system-reminder>`!
                    if !stripped_text.trim().is_empty() {
                        let wrapped =
                            ReminderWrapper::wrap_bare_idempotent(stripped_text.trim(), false);
                        let cc_mark = directive.cache_control.as_ref().or_else(|| {
                            directive
                                .turn_controls
                                .as_ref()
                                .and_then(|tc| tc.cache_control.as_ref())
                        });
                        let reminder_blk =
                            make_text_block_no_global_scope(wrapped, cc_mark, default_ttl);
                        fold_reminder_into_nearest_user(&mut out_messages, reminder_blk);
                    } else if let Some(cc) = extra_inline_blocks.iter().rev().find_map(|blk| {
                        let cc_obj = blk.get("cache_control")?.as_object()?;
                        let ttl = match cc_obj.get("ttl").and_then(Value::as_str) {
                            Some("1h") => CacheTtl::OneHour,
                            Some("5m") => CacheTtl::FiveMin,
                            _ => CacheTtl::Omitted,
                        };
                        Some(CacheControlMark::ephemeral(ttl))
                    }) {
                        attach_carried_breakpoint_to_out_messages(
                            &mut out_messages,
                            &cc,
                            default_ttl,
                        );
                    }
                    // Preserve any valid `output_config` as a pure-control `content: []` turn (C3 Rule 3).
                    if allow_per_turn_control && let Some(cfg_val) = cleaned_out_cfg {
                        if prev_non_pure_has_tool_use(&out_messages)
                            && next_conversation_has_tool_result(&staged[idx + 1..])
                        {
                            deferred_pure_controls.push(cfg_val);
                        } else {
                            push_pure_control_system(&mut out_messages, cfg_val);
                        }
                    }
                }
            }
        }
    }

    for cfg_val in deferred_pure_controls {
        push_pure_control_system(&mut out_messages, cfg_val);
    }

    (out_messages, used_synthetic_continue_for_fp3)
}

fn prev_non_pure_has_tool_use(out_messages: &[Value]) -> bool {
    out_messages
        .iter()
        .rev()
        .find(|m| !is_pure_control_wire_msg(m))
        .is_some_and(|m| {
            m.get("role").and_then(Value::as_str) == Some("assistant")
                && m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                    })
        })
}

fn next_conversation_has_tool_result(rest: &[StagedMessage]) -> bool {
    for item in rest {
        if let StagedMessage::Conversation {
            role,
            blocks,
            reminder_blocks,
        } = item
            && (!blocks.is_empty() || !reminder_blocks.is_empty())
        {
            return *role == FlatRole::User
                && blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
        }
    }
    false
}

fn can_precede_non_directive_system(out_messages: &[Value]) -> bool {
    let Some(anchor) = out_messages
        .iter()
        .rev()
        .find(|m| !is_pure_control_wire_msg(m))
    else {
        return false;
    };
    match anchor.get("role").and_then(Value::as_str) {
        Some("user" | "system") => true,
        Some("assistant") => anchor
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|b| b.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|ty| ty != "tool_result" && ty.ends_with("_tool_result")),
        _ => false,
    }
}

fn find_next_non_pure_role(rest: &[StagedMessage]) -> Option<FlatRole> {
    for item in rest {
        match item {
            StagedMessage::Conversation {
                role,
                blocks,
                reminder_blocks,
            } if !blocks.is_empty() || !reminder_blocks.is_empty() => {
                return Some(*role);
            }
            StagedMessage::MidSystem {
                directive,
                extra_inline_blocks,
            } => {
                let is_pure = extra_inline_blocks.is_empty()
                    && directive
                        .turn_controls
                        .as_ref()
                        .is_some_and(|tc| tc.is_pure_output_control(&directive.text));
                if is_pure {
                    continue;
                }
                // Another non-empty MidSystem merges into the same system slot; keep looking ahead.
            }
            StagedMessage::FoldReminder(_) | StagedMessage::CarryBreakpoint(_) => continue,
            _ => {}
        }
    }
    None
}

fn merge_output_config_into_system_msg(target: &mut Value, incoming_cfg: &Value) {
    let Some(target_obj) = target.as_object_mut() else {
        return;
    };
    match (
        target_obj
            .get_mut("output_config")
            .and_then(Value::as_object_mut),
        incoming_cfg.as_object(),
    ) {
        (Some(dst), Some(src)) => {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        _ => {
            target_obj.insert("output_config".to_owned(), incoming_cfg.clone());
        }
    }
}

fn push_pure_control_system(out_messages: &mut Vec<Value>, cfg_val: Value) {
    if let Some(last) = out_messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some("system") {
            merge_output_config_into_system_msg(last, &cfg_val);
            return;
        }
    }
    out_messages.push(json!({
        "role": "system",
        "content": [],
        "output_config": cfg_val,
    }));
}

fn push_or_merge_non_directive_system(out_messages: &mut Vec<Value>, mut sys_msg: Value) {
    let mut trailing_pure = Vec::new();
    while out_messages.last().is_some_and(is_pure_control_wire_msg) {
        trailing_pure.push(out_messages.pop().unwrap());
    }
    trailing_pure.reverse();
    if let Some(prev) = out_messages.last_mut() {
        if prev.get("role").and_then(Value::as_str) == Some("system")
            && !is_pure_control_wire_msg(prev)
        {
            for p in &trailing_pure {
                if let Some(cfg) = p.get("output_config") {
                    merge_output_config_into_system_msg(prev, cfg);
                }
            }
            if let Some(new_blocks) = sys_msg.get("content").and_then(Value::as_array).cloned() {
                if let Some(prev_blocks) = prev.get_mut("content").and_then(Value::as_array_mut) {
                    prev_blocks.extend(new_blocks);
                }
            }
            if let Some(cfg) = sys_msg.get("output_config") {
                merge_output_config_into_system_msg(prev, cfg);
            }
            if prev.get("clear_at").is_none() {
                if let Some(clear_at) = sys_msg.get("clear_at").cloned() {
                    if let Some(pobj) = prev.as_object_mut() {
                        pobj.insert("clear_at".to_owned(), clear_at);
                    }
                }
            }
            return;
        }
    }
    if !trailing_pure.is_empty() {
        // Fold preceding adjacent pure-control `output_config` into this non-empty `role: "system"`
        // turn (with `sys_msg`'s own `output_config` taking precedence) so stripping `# Environment`
        // ahead of a sibling `tool_addition` never leaves a dangling `content: []` system turn.
        let own_cfg = sys_msg
            .as_object_mut()
            .and_then(|o| o.remove("output_config"));
        for p in &trailing_pure {
            if let Some(cfg) = p.get("output_config") {
                merge_output_config_into_system_msg(&mut sys_msg, cfg);
            }
        }
        if let Some(cfg) = own_cfg {
            merge_output_config_into_system_msg(&mut sys_msg, &cfg);
        }
    }
    out_messages.push(sys_msg);
}

fn fold_reminder_into_nearest_user(out_messages: &mut Vec<Value>, reminder_block: Value) {
    if let Some(u_msg) = out_messages
        .iter_mut()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        if let Some(arr) = u_msg.get_mut("content").and_then(Value::as_array_mut) {
            arr.push(reminder_block);
            return;
        }
    }
    out_messages.push(json!({
        "role": "user",
        "content": [reminder_block],
    }));
}

pub(super) fn ends_with_non_directive_assistant(messages: &[Value]) -> bool {
    messages
        .iter()
        .rev()
        .find(|m| !is_pure_control_wire_msg(m))
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("assistant")
}

// ============================================================================
// Block & Tool Serialization + Rolling `cache_control <= 4` Budget
// ============================================================================

pub(super) fn make_text_block_no_global_scope(
    text: String,
    cc: Option<&CacheControlMark>,
    default_ttl: CacheTtl,
) -> Value {
    let mut obj = Map::new();
    obj.insert("type".to_owned(), Value::String("text".to_owned()));
    obj.insert("text".to_owned(), Value::String(text));
    // #3084: `messages[]` blocks MUST NEVER carry `scope: "global"`.
    if let Some(mark) = cc {
        let ttl = mark
            .ttl
            .unwrap_or(CacheTtl::Omitted)
            .resolve_with_default(default_ttl);
        obj.insert(
            "cache_control".to_owned(),
            json!({
                "type": "ephemeral",
                "ttl": ttl.as_str(),
            }),
        );
    }
    Value::Object(obj)
}

fn serialize_flat_item_block(
    item: &gateway_ir::FlatItem,
    default_ttl: CacheTtl,
    rejected_betas: &HashSet<String>,
    spec: &ClaudeCodeSpec,
) -> Option<Value> {
    let attach_item_cache = |mut obj: Map<String, Value>, allow_cache: bool| -> Value {
        if allow_cache {
            if let Some(item_ttl) = item.cache_ttl {
                let effective_ttl = item_ttl.resolve_with_default(default_ttl);
                // Never emit `scope: "global"` inside `messages[]` (#3084).
                obj.insert(
                    "cache_control".to_owned(),
                    json!({
                        "type": "ephemeral",
                        "ttl": effective_ttl.as_str(),
                    }),
                );
            }
        }
        Value::Object(obj)
    };

    match &item.block {
        FlatBlock::Text { text, .. } => {
            if text.is_empty() {
                return None;
            }
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("text".to_owned()));
            obj.insert("text".to_owned(), Value::String(text.clone()));
            Some(attach_item_cache(obj, true))
        }
        FlatBlock::Media(media) => {
            let obj = serialize_flat_media_block(media)?;
            Some(attach_item_cache(obj, true))
        }
        FlatBlock::Thinking {
            text,
            signature,
            sealed,
        } => {
            if let Some(sealed_blob) = sealed {
                match sealed_blob {
                    SealedBlob::AnthropicRedactedThinking { data, .. } => {
                        if data.is_empty() {
                            return None;
                        }
                        let mut obj = Map::new();
                        obj.insert(
                            "type".to_owned(),
                            Value::String("redacted_thinking".to_owned()),
                        );
                        obj.insert("data".to_owned(), Value::String(data.clone()));
                        // Anthropic forbids `cache_control` on `thinking` / `redacted_thinking`.
                        return Some(Value::Object(obj));
                    }
                    SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    } => {
                        // Advisor history is only accepted while `advisor-tool-2026-03-01` is
                        // declared: once the beta is sticky-rejected, drop every advisor
                        // `server_tool_use` / result together with the tool definition.
                        if rejected_betas.contains(BETA_ADVISOR_TOOL)
                            && is_advisor_history_payload(payload)
                        {
                            return None;
                        }
                        let mut cloned = payload.clone();
                        if let Some(obj) = cloned.as_object_mut() {
                            // Never emit `scope: "global"` inside `messages[]` (#3084).
                            if let Some(cc_obj) =
                                obj.get_mut("cache_control").and_then(Value::as_object_mut)
                            {
                                cc_obj.remove("scope");
                            }
                            // Defense-in-depth: guarantee `server_tool_use.id` and paired
                            // `*_tool_result.tool_use_id` always match `^srvtoolu_[a-zA-Z0-9_]+$`.
                            let blk_ty = obj
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if blk_ty == "server_tool_use" {
                                let raw_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                                let Some(norm) =
                                    gateway_proto::normalize_anthropic_server_tool_use_id(raw_id)
                                else {
                                    return None;
                                };
                                if norm != raw_id {
                                    obj.insert("id".to_owned(), Value::String(norm));
                                }
                            } else if gateway_proto::is_anthropic_server_tool_result_type(&blk_ty) {
                                let norm_tuid = obj
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .filter(|s| {
                                        !gateway_proto::is_valid_anthropic_server_tool_use_id(s)
                                    })
                                    .and_then(
                                        gateway_proto::normalize_anthropic_server_tool_use_id,
                                    );
                                if let Some(norm) = norm_tuid {
                                    obj.insert("tool_use_id".to_owned(), Value::String(norm));
                                }
                            }
                        }
                        return Some(cloned);
                    }
                    _ => return None,
                }
            }
            let sig = signature.as_ref()?;
            if sig.proto != VendorProto::Anthropic || sig.raw_signature.is_empty() {
                return None;
            }
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("thinking".to_owned()));
            obj.insert(
                "thinking".to_owned(),
                Value::String(text.clone().unwrap_or_default()),
            );
            obj.insert(
                "signature".to_owned(),
                Value::String(sig.raw_signature.clone()),
            );
            Some(Value::Object(obj))
        }
        FlatBlock::ToolCall {
            call_id,
            name,
            args_json,
            ..
        } => {
            let input_val: Value = serde_json::from_str(args_json)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("tool_use".to_owned()));
            obj.insert("id".to_owned(), Value::String(call_id.clone()));
            obj.insert("name".to_owned(), Value::String(name.clone()));
            obj.insert("input".to_owned(), input_val);
            if !rejected_betas.contains(BETA_TOOL_PROVENANCE) {
                obj.insert("caller".to_owned(), json!({ "type": "direct" }));
            }
            Some(attach_item_cache(obj, true))
        }
        FlatBlock::ToolResult {
            call_id,
            output_text,
            attachments,
            is_error,
            loaded_tools,
            ..
        } => {
            let mut obj = Map::new();
            obj.insert("tool_use_id".to_owned(), Value::String(call_id.clone()));
            obj.insert("type".to_owned(), Value::String("tool_result".to_owned()));
            if attachments.is_empty() && loaded_tools.is_empty() {
                obj.insert("content".to_owned(), Value::String(output_text.clone()));
            } else {
                let mut inner: Vec<Value> = Vec::new();
                if !output_text.is_empty() {
                    inner.push(json!({ "type": "text", "text": output_text }));
                }
                for media in attachments {
                    if let Some(m_obj) = serialize_flat_media_block(media) {
                        inner.push(Value::Object(m_obj));
                    }
                }
                for lt in loaded_tools {
                    inner.push(json!({
                        "type": "tool_reference",
                        "tool_name": lt,
                    }));
                }
                obj.insert("content".to_owned(), Value::Array(inner));
            }
            if *is_error {
                obj.insert("is_error".to_owned(), Value::Bool(true));
            }
            Some(attach_item_cache(obj, true))
        }
        FlatBlock::InlineToolOp(op) => {
            let val = serialize_inline_tool_op(op, rejected_betas, spec)?;
            match val {
                Value::Object(m) => Some(attach_item_cache(m, true)),
                other => Some(other),
            }
        }
    }
}

fn serialize_flat_media_block(media: &FlatMedia) -> Option<Map<String, Value>> {
    let block_type = match media.kind {
        MediaKind::Image => "image",
        MediaKind::Document => "document",
        MediaKind::Audio | MediaKind::Video => return None,
    };
    let source = match &media.source {
        MediaSource::Base64 { data } => json!({
            "type": "base64",
            "media_type": media.media_type.as_str(),
            "data": data,
        }),
        MediaSource::Text { data } => {
            if media.kind != MediaKind::Document {
                return None;
            }
            let mime = if media.media_type.is_empty() {
                "text/plain"
            } else {
                media.media_type.as_str()
            };
            json!({
                "type": "text",
                "media_type": mime,
                "data": data,
            })
        }
        MediaSource::Url { url } => json!({
            "type": "url",
            "url": url,
        }),
        MediaSource::FileId { file_id } => json!({
            "type": "file",
            "file_id": file_id,
        }),
    };
    let mut obj = Map::new();
    obj.insert("type".to_owned(), Value::String(block_type.to_owned()));
    obj.insert("source".to_owned(), source);
    if media.kind == MediaKind::Document {
        if let Some(title) = media.filename.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("title".to_owned(), Value::String(title.to_owned()));
        }
        if let Some(context) = media.context.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("context".to_owned(), Value::String(context.to_owned()));
        }
        if let Some(citations) = media.citations.as_ref().filter(|v| !v.is_null()) {
            obj.insert("citations".to_owned(), citations.clone());
        }
    }
    Some(obj)
}
