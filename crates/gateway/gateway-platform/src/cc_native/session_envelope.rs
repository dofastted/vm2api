//! Session UUID isolation, outbound `metadata`, and `crag_prompt_spec` transport envelope builders.

use super::headers::resolve_validated_compaction_trigger;
use super::protocol::first_real_user_text_from_draft;
use super::{CC_CLI_IDENTITY, CcNativeBuildOptions, CcPromptMode, CcPromptSectionsConfig};
use gateway_ir::{AttemptDraft, CacheTtl, SlotContext, TargetChannel, ToolChoice};
use gateway_proto::uuid_from_seed;
use serde_json::{Map, Value, json};

pub(super) fn resolve_cc_session_uuid(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    opts: &CcNativeBuildOptions,
) -> String {
    let extra = &draft.passthrough().extra_fields;
    let caller_session = draft
        .facts()
        .session_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            opts.scheduler_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            extra
                .get("scheduler_session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let default_epoch = format!("vm:{}:{}", ctx.slot_id, ctx.account_id);
    let epoch = opts
        .outbound_epoch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_epoch.as_str());
    let is_crag_native = matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    );
    // Stage 3 CRAG wire parity: always synthesize slot-isolated `X-Claude-Code-Session-Id`
    // on managed CRAG/SHM slots (disable raw `outbound_session == "passthrough"` & strict
    // passthrough session forwarding).
    let mode = if is_crag_native {
        "rebuild"
    } else {
        opts.outbound_session_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("rebuild")
    };
    let strict_passthrough = !is_crag_native && opts.strict_passthrough;
    let official_client =
        draft.facts().client_origin.is_verified_official_cc() || ctx.official_passthrough;
    let first_user = first_real_user_text_from_draft(draft);
    gateway_proto::resolve_outbound_session_id(&gateway_proto::OutboundSessionInput {
        caller_session,
        mode,
        strict_passthrough,
        official_client,
        slot_switched: ctx.slot_switched,
        session_purified: ctx.slot_switched || ctx.session_purified,
        account_id: ctx.account_id.as_str(),
        vm_id: ctx.slot_id.as_str(),
        bound_session_id: None,
        bound_vm_id: None,
        bound_account_id: None,
        session_id_seed: opts.session_id_seed.as_deref(),
        slot_epoch: opts.slot_epoch,
        epoch: Some(epoch),
        client_discriminator: opts.client_discriminator.as_deref(),
        first_user_identity: first_user,
    })
    .to_string()
}

pub(super) fn is_uuid_v4_lower(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if ch != b'-' {
                    return false;
                }
            }
            14 => {
                if ch != b'4' {
                    return false;
                }
            }
            19 => {
                if !matches!(ch, b'8' | b'9' | b'a' | b'b') {
                    return false;
                }
            }
            _ => {
                if !(ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch)) {
                    return false;
                }
            }
        }
    }
    s != "00000000-0000-0000-0000-000000000000"
}

pub(super) fn build_cc_metadata(
    draft: &AttemptDraft,
    ctx: &SlotContext,
    session_uuid: &str,
) -> Value {
    let is_crag_native = matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    );
    // Preserve valid official caller metadata only on non-CRAG/SHM channels when neither
    // switching accounts nor post-switch purified. Managed CRAG/SHM slots ALWAYS synthesize
    // slot-isolated `device_id` + `account_uuid` + `session_id` so raw caller identity never leaks.
    if !is_crag_native && !ctx.slot_switched && !ctx.session_purified {
        if let Some(Value::Object(meta)) = &draft.passthrough().anthropic_metadata {
            if let Some(Value::String(uid)) = meta.get("user_id") {
                if uid.starts_with('{')
                    && uid.contains("\"device_id\"")
                    && uid.contains(session_uuid)
                {
                    return Value::Object(meta.clone());
                }
            }
        }
    }
    let seed_part = if (ctx.slot_switched || ctx.session_purified || ctx.slot_rewrite_required)
        && ctx
            .tool_id_seed
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        ctx.tool_id_seed.as_deref().unwrap().trim()
    } else if is_crag_native && !ctx.slot_id.is_empty() {
        // A VM and a KVM guest may share an account, but not a device.
        ctx.slot_id.as_str()
    } else if !ctx.account_id.is_empty() {
        ctx.account_id.as_str()
    } else if !ctx.slot_id.is_empty() {
        ctx.slot_id.as_str()
    } else {
        "default-slot"
    };
    let u1 = uuid_from_seed(&format!("cc-dev-a:{seed_part}"));
    let u2 = uuid_from_seed(&format!("cc-dev-b:{seed_part}"));
    let device_id: String = format!("{}{}", u1.replace('-', ""), u2.replace('-', ""));
    let account_uuid = if is_uuid_v4_lower(ctx.account_id.as_str()) {
        ctx.account_id.as_str().to_owned()
    } else {
        String::new()
    };
    let user_id_json = format!(
        r#"{{"device_id":"{device_id}","account_uuid":"{account_uuid}","session_id":"{session_uuid}"}}"#
    );
    json!({ "user_id": user_id_json })
}

fn truncate_utf16_prefix(s: &str, max_utf16_units: usize) -> String {
    let mut out = String::with_capacity(max_utf16_units.min(64) * 2);
    let mut utf16_units = 0usize;
    for ch in s.chars() {
        if utf16_units >= max_utf16_units {
            break;
        }
        utf16_units += ch.len_utf16();
        out.push(ch);
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_cc_transport_envelope(
    ctx: &SlotContext,
    draft: &AttemptDraft,
    prompt_mode: CcPromptMode,
    builtin_task_kind: Option<&'static str>,
    opts: &CcNativeBuildOptions,
    default_ttl: CacheTtl,
    outbound_caller_cwd: Option<&str>,
    slot_defaults: &[&str],
    first_user_prefix: Option<&str>,
    is_tool_continuation: bool,
    ordered_wire_headers: &[(String, String)],
) -> Value {
    let passthrough = false;
    let preset = match prompt_mode {
        CcPromptMode::Zero => "zero",
        CcPromptMode::Custom => "custom",
        CcPromptMode::Official => "official",
        CcPromptMode::OfficialFull => "official_full",
    };

    let mut env_obj = Map::new();
    env_obj.insert(
        "channel".to_owned(),
        Value::String(
            match ctx.channel {
                TargetChannel::CcNativeCrag => "cc_native_crag",
                TargetChannel::CcNativeShm => "cc_native_shm",
                _ => "other",
            }
            .to_owned(),
        ),
    );
    let validated_outbound_cwd = outbound_caller_cwd.and_then(gateway_ir::validate_caller_cwd);
    if let Some(ref cwd) = validated_outbound_cwd {
        env_obj.insert("caller_cwd".to_owned(), Value::String(cwd.clone()));
        if draft.caller_cwd_virtualized
            || ctx
                .virtual_cwd
                .as_deref()
                .and_then(gateway_ir::validate_caller_cwd)
                .is_some_and(|vcwd| vcwd == *cwd)
        {
            env_obj.insert("virtual_cwd".to_owned(), Value::String(cwd.clone()));
        }
    }
    let envelope_cache_ttl = if opts.cache_breakpoints_none {
        "none"
    } else {
        default_ttl.as_str()
    };
    env_obj.insert(
        "cache_ttl".to_owned(),
        Value::String(envelope_cache_ttl.to_owned()),
    );
    env_obj.insert("preserve_cache_breakpoints".to_owned(), Value::Bool(true));
    env_obj.insert("slot_switched".to_owned(), Value::Bool(ctx.slot_switched));
    env_obj.insert(
        "is_tool_continuation".to_owned(),
        Value::Bool(is_tool_continuation),
    );
    if let Some(prefix) = first_user_prefix.filter(|s| !s.is_empty()) {
        env_obj.insert(
            "first_user_prefix".to_owned(),
            Value::String(truncate_utf16_prefix(prefix, 32)),
        );
    }
    env_obj.insert("stream".to_owned(), Value::Bool(true));
    env_obj.insert(
        "headers_wire_order".to_owned(),
        Value::Array(
            ordered_wire_headers
                .iter()
                .map(|(k, v)| json!([k, v]))
                .collect(),
        ),
    );

    // Emit `crag_prompt_spec` for BOTH `CcNativeCrag` AND `CcNativeShm` so SHM never falls back
    // to default preserve+prepend dual-prompt assembly!
    if matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    ) {
        let zero_cfg = opts.zero_billing.clone().unwrap_or_default();
        let sections = match prompt_mode {
            CcPromptMode::Official | CcPromptMode::OfficialFull => opts
                .prompt_sections
                .clone()
                .unwrap_or_else(|| CcPromptSectionsConfig::default_for_preset(preset)),
            CcPromptMode::Zero | CcPromptMode::Custom => CcPromptSectionsConfig::default(),
        };
        let (
            identity_text,
            in_system,
            in_billing,
            billing_key,
            billing_format,
            caller_policy,
            strip_id,
        ) = match prompt_mode {
            CcPromptMode::Zero => (
                zero_cfg.value,
                false,
                true,
                Some(zero_cfg.key),
                Some(zero_cfg.format),
                "preserve",
                true,
            ),
            CcPromptMode::Custom => (
                CC_CLI_IDENTITY.to_owned(),
                false,
                false,
                None,
                None,
                "preserve",
                true,
            ),
            CcPromptMode::Official | CcPromptMode::OfficialFull => (
                CC_CLI_IDENTITY.to_owned(),
                true,
                false,
                None,
                None,
                "replace",
                true,
            ),
        };
        let mut identity_obj = Map::new();
        identity_obj.insert("text".to_owned(), Value::String(identity_text));
        identity_obj.insert("in_system".to_owned(), Value::Bool(in_system));
        identity_obj.insert("in_billing".to_owned(), Value::Bool(in_billing));
        if let Some(bk) = billing_key {
            identity_obj.insert("billing_key".to_owned(), Value::String(bk));
        }
        if let Some(bf) = billing_format {
            identity_obj.insert("billing_format".to_owned(), Value::String(bf));
        }

        let mut env_sec = Map::new();
        if !slot_defaults.is_empty() {
            env_sec.insert("slot_defaults".to_owned(), json!(slot_defaults));
        }
        env_sec.insert(
            "enabled".to_owned(),
            Value::Bool(sections.environment.enabled),
        );
        env_sec.insert(
            "instructions".to_owned(),
            Value::Bool(sections.environment.instructions),
        );
        env_sec.insert(
            "timezone".to_owned(),
            Value::Bool(sections.environment.timezone),
        );
        env_sec.insert(
            "locale".to_owned(),
            Value::Bool(sections.environment.locale),
        );
        env_sec.insert(
            "model_extra".to_owned(),
            Value::Bool(sections.environment.model_extra),
        );
        env_sec.insert(
            "timezone_value".to_owned(),
            sections
                .environment
                .timezone_value
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        env_sec.insert(
            "locale_value".to_owned(),
            sections
                .environment
                .locale_value
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        if sections.environment.enabled {
            if let Some(ref cwd) = validated_outbound_cwd {
                env_sec.insert("cwd".to_owned(), Value::String(cwd.clone()));
            }
        }
        // Set by the sanitizer only for `caller_paths_verbatim_v1` workers (vm2api#4806).
        if let Some(mem) = draft
            .outbound_client_memory_dir
            .as_deref()
            .and_then(gateway_ir::validate_caller_cwd)
        {
            env_sec.insert("memory_dir".to_owned(), Value::String(mem.to_owned()));
        }

        if let Some(kind) = builtin_task_kind {
            env_obj.insert(
                "builtin_task_kind".to_owned(),
                Value::String(kind.to_owned()),
            );
            if kind == "compact" {
                env_obj.insert(
                    "compaction_trigger".to_owned(),
                    Value::String(resolve_validated_compaction_trigger(draft).to_owned()),
                );
            }
        }
        env_obj.insert(
            "crag_persona_preset".to_owned(),
            Value::String(preset.to_owned()),
        );
        let mut prompt_spec_obj = Map::new();
        prompt_spec_obj.insert("version".to_owned(), json!(1));
        prompt_spec_obj.insert("mode".to_owned(), Value::String(preset.to_owned()));
        prompt_spec_obj.insert("passthrough".to_owned(), Value::Bool(passthrough));
        prompt_spec_obj.insert("identity".to_owned(), Value::Object(identity_obj));
        prompt_spec_obj.insert(
            "caller_system".to_owned(),
            json!({
                "policy": caller_policy,
                "strip_official_identity": strip_id,
            }),
        );
        prompt_spec_obj.insert(
            "sections".to_owned(),
            json!({
                "core_prompt": sections.core_prompt,
                "behavior_guidance": sections.behavior_guidance,
                "environment": Value::Object(env_sec),
            }),
        );
        prompt_spec_obj.insert(
            "native_tools_mode".to_owned(),
            Value::String("caller".to_owned()),
        );
        if let Some(kind) = builtin_task_kind {
            prompt_spec_obj.insert(
                "builtin_task_kind".to_owned(),
                Value::String(kind.to_owned()),
            );
        }
        env_obj.insert(
            "crag_prompt_spec".to_owned(),
            Value::Object(prompt_spec_obj),
        );
    }

    if let ToolChoice::Any | ToolChoice::Tool { .. } = draft.tool_choice() {
        if let Ok(tc_val) = serde_json::to_value(draft.tool_choice()) {
            env_obj.insert("caller_tool_choice".to_owned(), tc_val);
        }
    }

    Value::Object(env_obj)
}
