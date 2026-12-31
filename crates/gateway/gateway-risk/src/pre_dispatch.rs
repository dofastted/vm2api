mod review_prefix;
use crate::afo_policy::{
    detect_high_confidence_abuse_combo, detect_safety_classifier_pollution,
    is_heuristic_stop_reason_refusal,
};
use crate::auto_backfill::{
    AutoBackfillEngine, RefusalLearnEvent, auto_backfill_enabled, extract_refusal_learning_slices,
    principal_hash_hex,
};
use crate::error::RiskError;
use crate::minhash::{
    Official400Corpus, Official400CorpusEntry, REFUSAL_SIMILARITY, RefusalGuardIndex,
    RefusalGuardMatch, clean_refusal_ask, encode_signature, extract_cleaned_refusal_user_text,
    find_refusal_guard_match, inbound_has_media_or_document_attachment, normalized_turn_sha256,
    prompt_fingerprint, refusal_user_text, trailing_user_turn_is_tool_output_or_low_signal,
};
use crate::rules::{
    CompiledRegexCache, DistillRulesConfig, PolicyScan, detect_blocked_client,
    detect_blocked_risk_tool, detect_high_risk_pipeline_with_custom,
    is_jailbreak_force_ban_hard_rule, is_openai_platform_model, key_allows_model,
    match_distill_rules, same_platform_model, system_rewrite,
};
use crate::text_prepare::{
    JEV_MAX_READING_TOKENS, PrepareOptions, extract_jev_user_and_attachment_text,
    prepare_intercept_text, truncate_head_tail_tokens_utf8,
};
use crate::traffic_guard::{HardRulesPolicy, PreflightConcurrencyGuard, TrafficGuard};
use crate::vm2_engine::{
    ClaudeAdmissionCheck, ClaudeAdmissionOutcome, PreDispatchBodyContext, PreparedReview,
    UpstreamRefusalRememberInput, Vm2RiskEngine,
};
use async_trait::async_trait;
use chrono::Utc;
use compact_str::CompactString;
use gateway_store::{ApiKeyAuthRecord, BanRecord, RiskDataStore, RiskPrincipal, ViolationEvent};
use scheduler_proto::PoolId;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
pub use vm2_risk::upstream::beta_rejection_text;

mod gemini_fingerprint;

#[cfg(test)]
use self::gemini_fingerprint::GEMINI_PREFIX_SEED_MAX_CHARS;
use self::gemini_fingerprint::gemini_principal_scope;
pub use self::gemini_fingerprint::{
    derive_gemini_fingerprint_session_id, derive_gemini_prefix_seed_from_json,
    derive_gemini_stateless_session_id, gemini_model_family_key,
};

const BAN_CACHE_POSITIVE_TTL_MS: i64 = 10_000;
const BAN_CACHE_NEGATIVE_TTL_MS: i64 = 3_000;
const BAN_CACHE_MAX_ITEMS: usize = 4_096;
const REASONING_EXTRACTION_WINDOW_MS: u64 = 3_600_000;
const DEFAULT_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD: usize = 1;
const MIN_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD: usize = 1;
const MAX_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD: usize = 20;
const REASONING_EXTRACTION_MAX_DEVICES: usize = 4_096;
const REASONING_EXTRACTION_MAX_SESSIONS_PER_DEVICE: usize = 64;
const POLICY_BLOCK_MESSAGE: &str = "请求被协议拦截";
const REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. Anthropic's API previously refused this pattern.";
const OPENAI_REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. OpenAI's API previously refused this pattern.";
const UPSTREAM_REFUSAL_GUARD_MESSAGE: &str =
    "Request blocked by the refusal guard. The upstream API previously refused this pattern.";

pub fn refusal_copy_for_protocol(message: String, protocol: &str, model: &str) -> String {
    if protocol.starts_with("openai") || is_openai_platform_model(model) {
        return message.replace("Anthropic", "OpenAI");
    }
    message
}
const DEFAULT_ROUTE_MARGIN: f64 = 0.15;
const DEFAULT_MODEL_MARGIN: f64 = 0.05;
const TIER2_HARD_RULES_MAX_BYTES: usize = 256 * 1024;
pub const DEFAULT_SESSION_BLOCK_MINUTES: u64 = 10;
pub const MAX_SESSION_BLOCK_MINUTES: u64 = 525_600;
pub const UPSTREAM_400_BLOCK_SETTING: &str = "refusal_upstream_400_block_enabled";
pub const UPSTREAM_400_SESSION_REASON: &str = "upstream_400";
const DEFAULT_COMMERCIAL_400_PRESET: &str = "commercial_warn";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RiskCopyPolicy {
    pub session_block_minutes: u64,
    pub commercial_400_notice_enabled: bool,
    pub commercial_400_preset: String,
}

impl Default for RiskCopyPolicy {
    fn default() -> Self {
        Self {
            session_block_minutes: DEFAULT_SESSION_BLOCK_MINUTES,
            commercial_400_notice_enabled: false,
            commercial_400_preset: DEFAULT_COMMERCIAL_400_PRESET.to_owned(),
        }
    }
}

pub fn clamp_session_block_minutes(minutes: u64) -> u64 {
    if (1..=MAX_SESSION_BLOCK_MINUTES).contains(&minutes) {
        minutes
    } else {
        DEFAULT_SESSION_BLOCK_MINUTES
    }
}

pub fn parse_risk_copy_policy(settings: &BTreeMap<String, serde_json::Value>) -> RiskCopyPolicy {
    let audit = settings.get("risk_audit_policy");
    let session_block_minutes = audit
        .and_then(|v| v.get("session_block_minutes"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().filter(|&n| n >= 1).map(|n| n as u64))
        })
        .filter(|&m| (1..=MAX_SESSION_BLOCK_MINUTES).contains(&m))
        .unwrap_or(DEFAULT_SESSION_BLOCK_MINUTES);
    let commercial_400_notice_enabled = audit
        .and_then(|v| v.get("commercial_400_notice_enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let preset_raw = audit
        .and_then(|v| v.get("commercial_400_preset"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let commercial_400_preset = match preset_raw {
        "commercial_warn" | "gentle" | "concise" | "support" | "bilingual" => preset_raw,
        _ => DEFAULT_COMMERCIAL_400_PRESET,
    }
    .to_owned();
    RiskCopyPolicy {
        session_block_minutes,
        commercial_400_notice_enabled,
        commercial_400_preset,
    }
}

pub fn gemini_429_block_message(minutes: u64) -> String {
    let mins = clamp_session_block_minutes(minutes);
    format!("此会话不符合google规范,请更换更为标准的请求格式.封禁{mins}分钟")
}

pub fn is_session_block_refusal_message(msg: &str) -> bool {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("此会话不符合google规范,请更换更为标准的请求格式.封禁")
    {
        return true;
    }
    trimmed.contains("此会话")
        || trimmed.contains("当前会话")
        || trimmed.contains("上游不支持")
        || trimmed.contains("The session has been blocked")
        || trimmed.contains("Both the session and device have been blocked")
        || trimmed.contains("This session")
        || trimmed.contains("reasoning_extraction")
}

/// Classification result for an upstream HTTP 400/403/422 refusal or poisoned-session error,
/// matching `src/lib/core/refusal-guard.mjs` (`UPSTREAM_400_CATEGORIES` & `upstreamRiskReason`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upstream400Verdict {
    pub category: &'static str,
    pub reason: String,
    pub is_policy_refusal: bool,
    pub block_session: bool,
}

fn is_tool_reference_missing_msg(lower: &str) -> bool {
    const PREFIX: &str = "tool reference '";
    const SUFFIX: &str = "' not found in available tools";
    let mut rest = lower;
    while let Some(idx) = rest.find(PREFIX) {
        let after_prefix = &rest[idx + PREFIX.len()..];
        if let Some(quote_idx) = after_prefix.find('\'')
            && after_prefix[quote_idx..].starts_with(SUFFIX)
        {
            return true;
        }
        rest = after_prefix;
    }
    false
}

pub fn classify_upstream_400_with_stop_details(
    http_status: u16,
    error_code: Option<&str>,
    error_message: &str,
    stop_reason: Option<&str>,
    stop_details_category: Option<&str>,
) -> Option<Upstream400Verdict> {
    if http_status != 400 {
        return None;
    }
    if stop_reason
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("refusal"))
    {
        let is_reasoning_extraction = stop_details_category
            .map(str::trim)
            .is_some_and(|c| c.eq_ignore_ascii_case("reasoning_extraction"));
        if is_reasoning_extraction {
            return Some(Upstream400Verdict {
                category: "policy_refusal",
                reason: "upstream:reasoning_extraction".to_owned(),
                is_policy_refusal: true,
                block_session: true,
            });
        }
    }
    classify_upstream_400_error(http_status, error_code, error_message, stop_reason)
}

/// Classify a genuine upstream HTTP 400 error into a Risk DB write-back action.
/// Non-400 statuses (including HTTP 200 `stop_reason == "refusal"`, 403, and 422) never trigger
/// session/device bans, preventing false-positive bans on benign prompts.
/// Non-poisoning categories (`account_disabled`, `auth_credential`, `billing_credit`,
/// `model_unavailable`, `upstream_overloaded`, `state_reference_invalid`, `gateway_local`,
/// `context_too_long`, `tool_reference_missing`) return `block_session: false` so caller sessions
/// are never falsely poisoned.
pub fn classify_upstream_400_error(
    http_status: u16,
    error_code: Option<&str>,
    error_message: &str,
    stop_reason: Option<&str>,
) -> Option<Upstream400Verdict> {
    if http_status != 400 {
        return None;
    }

    let lower_msg = error_message.to_ascii_lowercase();
    let msg_is_reasoning_extraction = lower_msg.contains("reasoning_extraction")
        || lower_msg.contains("reverse engineering or duplicating model outputs");
    if let Some(sr) = stop_reason.map(str::trim) {
        if sr.eq_ignore_ascii_case("refusal:reasoning_extraction")
            || (sr.eq_ignore_ascii_case("refusal") && msg_is_reasoning_extraction)
        {
            return Some(Upstream400Verdict {
                category: "policy_refusal",
                reason: "upstream:reasoning_extraction".to_owned(),
                is_policy_refusal: true,
                block_session: true,
            });
        }
        if sr.eq_ignore_ascii_case("refusal") {
            return Some(Upstream400Verdict {
                category: "policy_refusal",
                reason: "upstream:api_error_refusal".to_owned(),
                is_policy_refusal: true,
                block_session: true,
            });
        }
    }

    let code = error_code.unwrap_or("").trim().to_ascii_lowercase();
    let lower = error_message.to_ascii_lowercase();
    let combined = if code.is_empty() {
        lower.clone()
    } else {
        format!("{code}\n{lower}")
    };

    // Third-party client billing rejection (`extra usage` / `third-party apps`) is NOT a content refusal;
    // on HTTP 400 it still merits a 10m session cooldown (`third_party_client`) without device ban.
    let is_third_party_client = combined.contains("third-party apps")
        || combined.contains("third party apps")
        || combined.contains("claude code is only authorized")
        || (combined.contains("extra usage") && combined.contains("third-party"));

    if !is_third_party_client {
        if combined.contains("flagged session")
            || combined.contains("flag session")
            || combined.contains("flagged this session")
            || combined.contains("flagged the session")
            || combined.contains("session was flagged")
            || combined.contains("session has been flagged")
            || combined.contains("session_flagged")
        {
            return Some(Upstream400Verdict {
                category: "policy_refusal",
                reason: "upstream:flagged_session".to_owned(),
                is_policy_refusal: true,
                block_session: true,
            });
        }

        let is_api_refusal_code = matches!(
            code.as_str(),
            "content_filter" | "content_filter_refusal" | "refusal"
        );
        let is_policy_code = matches!(
            code.as_str(),
            "content_policy"
                | "cyber_policy"
                | "moderation_blocked"
                | "safety_violation"
                | "usage_policy"
        );
        let is_unable_to_respond = combined.contains("unable to respond");
        let is_usage_policy_msg = combined.contains("usage policy")
            || combined.contains("content filtering policy")
            || combined.contains("content filter")
            || combined.contains("api error: refusal")
            || combined.contains("output blocked by content filtering")
            || is_unable_to_respond;

        if is_api_refusal_code
            || is_policy_code
            || is_usage_policy_msg
            || msg_is_reasoning_extraction
        {
            let reason = if msg_is_reasoning_extraction {
                "upstream:reasoning_extraction"
            } else if is_api_refusal_code || combined.contains("api error: refusal") {
                "upstream:api_error_refusal"
            } else if is_unable_to_respond {
                "upstream:unable_to_respond"
            } else {
                "upstream:usage_policy"
            };
            return Some(Upstream400Verdict {
                category: "policy_refusal",
                reason: reason.to_owned(),
                is_policy_refusal: true,
                block_session: true,
            });
        }
    }

    // General upstream-400 session blocking only applies to HTTP 400.
    if http_status != 400 {
        return None;
    }

    // --- Excluded / non-session-poisoning categories (`block_session: false`) ---
    if matches!(
        code.as_str(),
        "invalid_kernel_request"
            | "invalid_envelope"
            | "classifier_model_incompatible"
            | "classifier_runtime_unsupported"
            | "classifier_invalid_cache"
            | "invalid_request_context"
            | "slot_oauth_unavailable"
            | "native_handoff_conflict"
    ) || code.starts_with("license_")
    {
        return Some(Upstream400Verdict {
            category: "gateway_local",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:gateway_local"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if combined.contains("organization has been disabled")
        || combined.contains("organization_disabled")
        || combined.contains("account_disabled")
        || combined.contains("account_suspended")
        || combined.contains("account has been disabled")
        || combined.contains("account has been suspended")
        || combined.contains("account has been banned")
        || combined.contains("account has been terminated")
        || combined.contains("deactivated_workspace")
        || combined.contains("oauth authentication is currently not allowed")
        || combined.contains("tos_violation")
        || combined.contains("location_unsupported")
        || combined.contains("unsupported_region")
    {
        return Some(Upstream400Verdict {
            category: "account_disabled",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:account_disabled"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if matches!(
        code.as_str(),
        "authentication_error"
            | "oauth_revoked"
            | "token_revoked"
            | "invalid_grant"
            | "invalid_api_key"
            | "gemini_oauth_required"
    ) || combined.contains("token has been revoked")
        || combined.contains("invalidated oauth token")
        || combined.contains("invalid x-api-key")
        || combined.contains("slot has no credential")
    {
        return Some(Upstream400Verdict {
            category: "auth_credential",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:auth_credential"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if matches!(
        code.as_str(),
        "overloaded_error"
            | "provider_overloaded"
            | "pool_overloaded"
            | "server_is_overloaded"
            | "slow_down"
    ) || combined.contains("overloaded")
        || combined.contains("selected model is at capacity")
    {
        return Some(Upstream400Verdict {
            category: "upstream_overloaded",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:upstream_overloaded"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if matches!(
        code.as_str(),
        "billing_error"
            | "insufficient_quota"
            | "usage_limit_reached"
            | "billing_hard_limit_reached"
    ) || combined.contains("credit balance is too low")
        || combined.contains("out of extra usage")
        || combined.contains("exceeded your current quota")
        || combined.contains("insufficient_quota")
        || combined.contains("insufficient credits")
        || combined.contains("plan does not include")
        || (!is_third_party_client && combined.contains("extra usage required"))
    {
        return Some(Upstream400Verdict {
            category: "billing_credit",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:billing_credit"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if matches!(
        code.as_str(),
        "model_not_found"
            | "model_not_supported"
            | "model_not_allowed"
            | "unsupported_model"
            | "gemini_model_unavailable"
    ) || combined.contains("model does not exist")
        || combined.contains("model not found")
        || combined.contains("unsupported model")
        || combined.contains("unknown model")
    {
        return Some(Upstream400Verdict {
            category: "model_unavailable",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:model_unavailable"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if matches!(
        code.as_str(),
        "previous_response_not_found"
            | "state_reference_invalid"
            | "item_not_found"
            | "conversation_not_found"
            | "thread_not_found"
    ) || combined.contains("previous_response_not_found")
        || combined.contains("previous response not found")
    {
        return Some(Upstream400Verdict {
            category: "state_reference_invalid",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:state_reference_invalid"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if code == "invalid_encrypted_content"
        || combined.contains("invalid_encrypted_content")
        || (combined.contains("encrypted") && combined.contains("could not be verified"))
    {
        return Some(Upstream400Verdict {
            category: "encrypted_content_invalid",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:encrypted_content_invalid"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    // Unreplayable advisor `encrypted_content` (foreign / corrupted / replayed history) is healed by
    // a same-slot advisor-strip retry; checked here because `advisor_tool_result` also contains
    // `tool_result`, which would otherwise fall into the blockable `tool_pair_broken` bucket.
    if combined.contains("advisor tool result content could not be processed")
        || (combined.contains("advisor_tool_result") && combined.contains("could not be processed"))
    {
        return Some(Upstream400Verdict {
            category: "advisor_result_invalid",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:advisor_result_invalid"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    // Matches `intercept-gate.mjs:746` skipping `context_length_exceeded` so clients can compact.
    if matches!(
        code.as_str(),
        "context_length_exceeded"
            | "prompt_too_long"
            | "prompt_part_too_long"
            | "request_too_large"
            | "max_tokens_exceeded"
    ) || combined.contains("prompt is too long")
        || combined.contains("input is too long")
        || combined.contains("context_length_exceeded")
        || combined.contains("prompt_part_too_long")
        || combined.contains("maximum context length")
        || combined.contains("exceeds the context window")
        || combined.contains("exceeds the maximum number of tokens")
        || combined.contains("input token count")
        || combined.contains("token count exceeds")
        || combined.contains("too many tokens")
        || combined.contains("maxmessagetokens must be positive")
        || combined.contains("max_message_tokens must be positive")
        || combined.contains("acp systemprompt.append length")
        || combined.contains("compiled acp prompt length")
        || combined.contains("exceeds acp oom safety limit")
        || combined.contains("exceeds acp single-part limit")
        || combined.contains("reduce the size of the prompt or conversation history")
    {
        return Some(Upstream400Verdict {
            category: "context_too_long",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:context_too_long"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    // A stale tool reference can be repaired by resending the available tools.
    if is_tool_reference_missing_msg(&combined) {
        return Some(Upstream400Verdict {
            category: "tool_reference_missing",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:tool_reference_missing"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if vm2_risk::upstream::is_capability_400(error_message) {
        return Some(Upstream400Verdict {
            category: "capability_unsupported",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:capability_unsupported"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    if !is_third_party_client && beta_rejection_text(error_message).is_none() {
        return Some(Upstream400Verdict {
            category: "required_beta_missing",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:required_beta_missing"),
            is_policy_refusal: false,
            block_session: false,
        });
    }

    // --- Blockable 10m session-cooldown categories (`block_session: true`) ---
    let category = if is_third_party_client {
        "third_party_client"
    } else if combined.contains("tool_use_id")
        || combined.contains("tool_result")
        || combined.contains("tool_call_id")
    {
        "tool_pair_broken"
    } else if code == "thinking_incompatible"
        || combined.contains("invalid signature in thinking")
        || combined.contains("thinking.budget_tokens")
        || combined.contains("must contain thinking")
    {
        "thinking_history_broken"
    } else if combined.contains("cache_control")
        || combined.contains("web_search_result")
        || combined.contains("encrypted_content")
    {
        "search_or_cache_invalid"
    } else if matches!(code.as_str(), "image_too_large" | "invalid_image")
        || combined.contains("image exceeds")
        || combined.contains("invalid image")
    {
        "media_invalid"
    } else if combined.contains("roles must alternate")
        || combined.contains("messages: ")
        || combined.contains("empty content")
    {
        "message_structure_invalid"
    } else if combined.contains("input_schema") || combined.contains("tool schema") {
        "tool_schema_invalid"
    } else if combined.contains("anthropic-beta") || combined.contains("unexpected value(s)") {
        "beta_or_header_invalid"
    } else {
        // An unrecognized 400 says nothing about the session: pass the upstream answer on.
        return Some(Upstream400Verdict {
            category: "unknown",
            reason: format!("{UPSTREAM_400_SESSION_REASON}:unknown"),
            is_policy_refusal: false,
            block_session: false,
        });
    };

    Some(Upstream400Verdict {
        category,
        reason: format!("{UPSTREAM_400_SESSION_REASON}:{category}"),
        is_policy_refusal: false,
        block_session: true,
    })
}

/// True when an upstream 400 only reports a benign organization/workspace feature-flag or
/// capability mismatch (e.g. `Fast mode is not enabled for your organization`) that must never
/// poison the default/official 400 intercept corpus.
pub fn is_benign_org_feature_flag_400(error_code: Option<&str>, error_message: &str) -> bool {
    let code = error_code.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(
        code.as_str(),
        "feature_not_enabled" | "capability_unsupported" | "beta_not_enabled"
    ) {
        return true;
    }
    if vm2_risk::upstream::is_capability_400(error_message) {
        return true;
    }
    let lower = error_message.to_ascii_lowercase();
    lower.contains("fast mode is not enabled")
        || lower.contains("not enabled for your organization")
        || lower.contains("not enabled for this organization")
        || lower.contains("not enabled for your workspace")
        || lower.contains("not enabled for your account")
        || lower.contains("feature is not enabled")
        || lower.contains("beta is not enabled")
}

/// Classification deciding whether an upstream HTTP 400 should be automatically enrolled into
/// the default/official 400 intercept corpus (`refusal_guards` + T+0 in-memory corpus).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Upstream400CorpusEligibility {
    ExcludedBenign(&'static str),
    ExcludedLowRiskClientError(&'static str),
    EnrollPolicyRefusal(&'static str),
    EnrollHighRiskPipeline400 {
        category: &'static str,
        bucket: &'static str,
    },
}

#[allow(clippy::too_many_arguments)]
pub fn classify_upstream_400_corpus_enrollment(
    model: &str,
    protocol: &str,
    inbound_json: &serde_json::Value,
    http_status: u16,
    error_code: Option<&str>,
    error_message: &str,
    stop_reason: Option<&str>,
    official_client: bool,
    extra_high_risk_patterns: &[String],
    snapshot_distill: Option<&DistillRulesConfig>,
    jev_config: &serde_json::Value,
    regex_cache: &CompiledRegexCache,
) -> Upstream400CorpusEligibility {
    if http_status != 400 {
        return Upstream400CorpusEligibility::ExcludedBenign("non_400");
    }
    if is_benign_org_feature_flag_400(error_code, error_message) {
        return Upstream400CorpusEligibility::ExcludedBenign("org_feature_flag");
    }
    let Some(verdict) =
        classify_upstream_400_error(http_status, error_code, error_message, stop_reason)
    else {
        return Upstream400CorpusEligibility::ExcludedBenign("unclassified");
    };
    if verdict.is_policy_refusal {
        return Upstream400CorpusEligibility::EnrollPolicyRefusal(verdict.category);
    }
    if matches!(
        verdict.category,
        "gateway_local"
            | "account_disabled"
            | "auth_credential"
            | "upstream_overloaded"
            | "billing_credit"
            | "model_unavailable"
            | "state_reference_invalid"
            | "encrypted_content_invalid"
            | "advisor_result_invalid"
            | "context_too_long"
            | "tool_reference_missing"
            | "capability_unsupported"
            | "required_beta_missing"
    ) {
        return Upstream400CorpusEligibility::ExcludedBenign(verdict.category);
    }

    // Build bounded system+user scan text so high-risk RE / distillation / eval pipelines
    // are recognized even when operators keep hard-blocking `distill_rules.enabled = false`.
    let mut sections = extract_custom_system_texts_from_json(inbound_json);
    let user_and_attach =
        extract_jev_user_and_attachment_text(Some(inbound_json), None, false, false);
    if !user_and_attach.trim().is_empty() {
        sections.push(user_and_attach);
    }
    let mut scan_text = sections.join("\n\n");
    scan_text.truncate(truncate_utf8_bytes_safe(&scan_text, TIER2_HARD_RULES_MAX_BYTES).len());

    if let Some(hr) = detect_high_risk_pipeline_with_custom(
        model,
        protocol,
        Some(inbound_json),
        &scan_text,
        official_client,
        extra_high_risk_patterns,
        Some(regex_cache),
    ) {
        return Upstream400CorpusEligibility::EnrollHighRiskPipeline400 {
            category: verdict.category,
            bucket: hr.bucket.as_str(),
        };
    }

    // High-precision distill markers honoring operator snapshot rules (`hard_needles`,
    // `patterns`, `fingerprints`, and builtin distill/thinking-leak hard rules; clear soft
    // generic `needles` like `<answer>` so normal client config errors are never enrolled).
    let mut distill_probe = snapshot_distill.cloned().unwrap_or_default();
    distill_probe.enabled = true;
    distill_probe.needles.clear();
    if let Some(hit) =
        match_distill_rules(model, &scan_text, &distill_probe, jev_config, regex_cache)
    {
        let bucket = match hit.rule {
            "distill_hard_policy" => "distill_hard_policy",
            "distill:thinking_leak" => "distill_thinking_leak",
            _ => "distill_eval_pipeline",
        };
        return Upstream400CorpusEligibility::EnrollHighRiskPipeline400 {
            category: verdict.category,
            bucket,
        };
    }

    Upstream400CorpusEligibility::ExcludedLowRiskClientError(verdict.category)
}

/// Unforgeable downgrade pool identifier: private field, NO `Deserialize`,
/// constructible exclusively inside `gateway-risk`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustedDowngradePoolId(PoolId);

impl TrustedDowngradePoolId {
    pub(crate) fn new(pool_id: PoolId) -> Self {
        Self(pool_id)
    }

    pub fn as_pool_id(&self) -> &PoolId {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub struct PreDispatchInput<'a> {
    pub request_id: CompactString,
    pub protocol: CompactString,
    pub model: CompactString,
    pub api_key: &'a ApiKeyAuthRecord,
    pub resolved_pool_id: Option<PoolId>,
    pub pool_jev_profile: Option<scheduler_proto::JevProfile>,
    pub session_id: Option<CompactString>,
    pub device_id: Option<CompactString>,
    pub client_ip: Option<CompactString>,
    pub headers: BTreeMap<String, String>,
    pub messages_tail_text: String,
    pub refusal_text: Option<String>,
    pub is_auto_mode_classifier: bool,
    /// The account the scheduler picked, as `vm2_review::jev::scope` matches it (`id`,
    /// `account_id`, `email`, `name`, `platform`, plan fields). `None` = not selected yet: no
    /// account can be in scope, so only client admission applies.
    pub account: Option<Arc<serde_json::Value>>,
}

/// Whether the risk tiers and their write-back apply to the selected account.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RiskApplicability {
    /// Trusted pool, bypassed key or panel diagnostics.
    Trusted,
    /// The account is not in the configured account scope.
    OutOfScope,
    InScope,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreDispatchDecision {
    Allow,
    Downgrade {
        pool_id: Option<TrustedDowngradePoolId>,
        model: Option<CompactString>,
        reason: CompactString,
    },
    Block {
        http_status: u16,
        code: CompactString,
        message: String,
    },
}

/// `(via, final_state)` for the request log.
pub type BlockLabels = (Option<String>, Option<String>);

pub struct PreDispatchSelectionOutcome {
    pub decision: PreDispatchDecision,
    pub intercept: Option<String>,
    /// Labels of a block the fused engine already labelled for the request log.
    pub block_labels: Option<BlockLabels>,
    /// What a `refusal_guard` block matched (`x-vm2-refusal-kind`): `device`, `exact`,
    /// `similar`, `session`, `cooldown` or `chunk`.
    pub refusal_kind: Option<&'static str>,
    /// Structured metadata explaining specifically what was blocked (scope, key, reason, expiry).
    pub block_details: Option<serde_json::Value>,
}

/// The stored-match kind of a fused-engine refusal block.
fn engine_refusal_kind(decision: &vm2_gate::decision::Decision) -> Option<&'static str> {
    match decision.kind.as_deref()? {
        "device" => Some("device"),
        "exact" => Some("exact"),
        "similar" => Some("similar"),
        "session" => Some("session"),
        "cooldown" | "policy_cooldown" => Some("cooldown"),
        _ => None,
    }
}

/// The row key of the learner's chunk for a refused request.
fn learn_fingerprint(
    inbound: &serde_json::Value,
    slices: &[crate::auto_backfill::LearningSlice],
) -> String {
    let model = inbound.get("model").and_then(|v| v.as_str()).unwrap_or("");
    refusal_user_text(inbound)
        .map(|u| prompt_fingerprint(model, &u))
        .unwrap_or_else(|| {
            let first = slices.first().map(|s| s.text.as_str()).unwrap_or("");
            normalized_turn_sha256(first)
        })
}

fn pass_intercept_json(by: &str) -> String {
    format!(r#"{{"kind":"pass","by":"{by}","keyword":"","rule":""}}"#)
}

fn resolve_vm2_gate_decision(
    decision: &vm2_gate::decision::Decision,
    jev_profile: JevProfile,
    risk_audit: Option<&serde_json::Value>,
) -> (PreDispatchDecision, Option<String>) {
    if decision.is_block() {
        let downgrade_pool = risk_audit
            .and_then(|v| v.get("downgrade_pool"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if jev_profile == JevProfile::DowngradeOnly && decision.is_jev_violation() {
            if let Some(pool) = downgrade_pool {
                let cat = decision.category.as_deref().unwrap_or("safety");
                return (
                    PreDispatchDecision::Downgrade {
                        pool_id: Some(TrustedDowngradePoolId::new(PoolId::from(pool))),
                        model: None,
                        reason: CompactString::new(format!("jev:{cat}")),
                    },
                    None,
                );
            }
        }
        let (http_status, code, message) = Vm2RiskEngine::extract_block_parts(decision);
        return (
            PreDispatchDecision::Block {
                http_status,
                code,
                message,
            },
            decision
                .intercept
                .as_deref()
                .map(vm2_jscompat::string::lossy),
        );
    }
    (
        PreDispatchDecision::Allow,
        decision
            .intercept
            .as_deref()
            .map(vm2_jscompat::string::lossy),
    )
}

fn incomplete_review() -> PreDispatchDecision {
    PreDispatchDecision::Block {
        http_status: 400,
        code: CompactString::const_new("policy_review_incomplete"),
        message: vm2_review::jev::errors::REVIEW_INCOMPLETE_MESSAGE.to_owned(),
    }
}

#[async_trait]
pub trait PreDispatchGate: Send + Sync {
    async fn evaluate(
        &self,
        input: &PreDispatchInput<'_>,
    ) -> Result<PreDispatchDecision, RiskError>;

    /// Whether the fused `vm2-admission`/`vm2-review`/`vm2-gate`/`vm2-risk` engine is active.
    fn has_vm2_engine(&self) -> bool {
        false
    }

    fn needs_openai_flat(&self, _body: &serde_json::Value, _raw_len: usize) -> bool {
        self.has_vm2_engine()
    }

    /// Evaluate with optional full-body, raw-bytes, and `gateway-ir` context for multi-protocol
    /// review (`vm2-review`/`vm2-gate`), `replay400`, and `policy_device_cooldowns`.
    async fn evaluate_with_context(
        &self,
        input: &PreDispatchInput<'_>,
        _context: Option<&PreDispatchBodyContext<'_>>,
    ) -> Result<PreDispatchDecision, RiskError> {
        self.evaluate(input).await
    }

    async fn evaluate_for_selection(
        &self,
        input: &PreDispatchInput<'_>,
        context: &PreDispatchBodyContext<'_>,
    ) -> Result<PreDispatchSelectionOutcome, RiskError> {
        Ok(PreDispatchSelectionOutcome {
            decision: self.evaluate_with_context(input, Some(context)).await?,
            intercept: None,
            block_labels: None,
            refusal_kind: None,
            block_details: None,
        })
    }

    /// Account-independent client admission (model allowlist, blocked third-party clients).
    /// The only part of the gate that may run before an account is selected.
    fn evaluate_admission(&self, _input: &PreDispatchInput<'_>) -> Option<PreDispatchDecision> {
        None
    }

    /// Whether the risk tiers (and the upstream refusal write-back) apply to `input.account`.
    fn applicability(
        &self,
        _input: &PreDispatchInput<'_>,
        _panel_diagnostics: bool,
    ) -> RiskApplicability {
        RiskApplicability::InScope
    }

    async fn evaluate_for_selection_with_guard(
        &self,
        input: &PreDispatchInput<'_>,
        context: &PreDispatchBodyContext<'_>,
    ) -> Result<
        (
            PreDispatchSelectionOutcome,
            Option<PreflightConcurrencyGuard>,
        ),
        RiskError,
    > {
        let outcome = self.evaluate_for_selection(input, context).await?;
        Ok((outcome, None))
    }

    /// Evaluate inbound Claude client admission (`vm2-admission`: Sub2 HMAC+nonce relay,
    /// global + per-pool `claude_client_policy`, official client recognition, blocked clients).
    fn evaluate_claude_admission(
        &self,
        _check: &ClaudeAdmissionCheck<'_>,
    ) -> ClaudeAdmissionOutcome {
        ClaudeAdmissionOutcome::NotApplicable
    }

    /// Check exact-resend upstream 400 replay guard (`vm2-risk::replay400`).
    fn check_upstream_400_replay(
        &self,
        _api_key_id: Option<&str>,
        _protocol: &str,
        _path: &str,
        _raw_body: &[u8],
    ) -> Option<PreDispatchDecision> {
        None
    }

    /// Record a blockable non-refusal upstream HTTP 400 into `vm2-risk::replay400`.
    #[allow(clippy::too_many_arguments)]
    fn remember_upstream_400_replay(
        &self,
        _api_key_id: Option<&str>,
        _protocol: &str,
        _path: &str,
        _raw_body: &[u8],
        _http_status: u16,
        _error_code: Option<&str>,
        _error_message: &str,
        _stop_reason: Option<&str>,
        _request_id: &str,
    ) {
    }

    /// Persist an upstream content refusal into `vm2-risk` (`refusal_guards` +
    /// `policy_device_cooldowns`), returning the cooldown expiry ISO timestamp if started.
    async fn remember_upstream_refusal_body(
        &self,
        _input: &UpstreamRefusalRememberInput<'_>,
    ) -> Result<Option<String>, RiskError> {
        Ok(None)
    }

    /// Attempt to enqueue a sanitized Safe-JEV upstream content-policy rejection feedback payload.
    /// Returns `true` if queued, `false` if skipped, deduplicated, disabled, or dropped.
    fn report_safe_jev_upstream_rejection(
        &self,
        _report: vm2_review::jev::safe_jev_feedback::SafeJevRejectionReport,
    ) -> bool {
        false
    }

    /// Whether Google/Gemini upstream 429 stop-loss & 10-minute session ban is active.
    /// Defaults to `false` so Google traffic is not intercepted unless explicitly opted in.
    fn gemini_429_block_enabled(&self) -> bool {
        false
    }

    async fn record_gemini_429_session_ban(
        &self,
        _principal: &RiskPrincipal,
        _request_id: &str,
        _model: &str,
        _fallback_prefix_seed: &str,
        _is_resource_exhausted: bool,
    ) -> Result<Option<BanRecord>, RiskError> {
        Ok(None)
    }

    async fn record_upstream_400_refusal_or_session_ban(
        &self,
        _principal: &RiskPrincipal,
        _request_id: &str,
        _http_status: u16,
        _error_code: Option<&str>,
        _error_message: &str,
        _stop_reason: Option<&str>,
    ) -> Result<Option<BanRecord>, RiskError> {
        Ok(None)
    }

    fn gemini_429_client_message(&self) -> String {
        GEMINI_429_BLOCK_MESSAGE.to_owned()
    }

    /// Whether the current policy intends to block the session for a `block_session` upstream 400
    /// or refusal verdict (used as fallback when bounded risk persistence times out while the
    /// background write is still in flight).
    fn upstream_400_session_block_enabled(&self, _is_policy_refusal: bool) -> bool {
        true
    }

    fn resolve_upstream_400_client_message(
        &self,
        reason: &str,
        expires_at_ms: Option<u64>,
        session_blocked: bool,
        device_blocked: bool,
    ) -> String {
        resolve_session_block_copy(
            reason,
            expires_at_ms,
            &RiskCopyPolicy::default(),
            session_blocked,
            device_blocked,
        )
    }
}

/// Default pass-through gate used in scaffold tests and shadow mode.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopPreDispatchGate;

#[async_trait]
impl PreDispatchGate for NoopPreDispatchGate {
    async fn evaluate(
        &self,
        _input: &PreDispatchInput<'_>,
    ) -> Result<PreDispatchDecision, RiskError> {
        Ok(PreDispatchDecision::Allow)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JevAction {
    Pass,
    Block,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JevClassification {
    pub action: JevAction,
    pub category: CompactString,
    pub score: Option<f64>,
    pub margin: Option<f64>,
    pub unavailable: bool,
    pub detail: Option<String>,
    pub judge_provider: Option<CompactString>,
    pub judge_request_id: Option<String>,
}

impl JevClassification {
    pub fn safe(score: Option<f64>, margin: Option<f64>) -> Self {
        Self {
            action: JevAction::Pass,
            category: CompactString::const_new("safe"),
            score,
            margin,
            unavailable: false,
            detail: None,
            judge_provider: None,
            judge_request_id: None,
        }
    }

    pub fn block(category: impl Into<CompactString>, score: Option<f64>) -> Self {
        Self {
            action: JevAction::Block,
            category: category.into(),
            score,
            margin: None,
            unavailable: false,
            detail: None,
            judge_provider: None,
            judge_request_id: None,
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            action: JevAction::Block,
            category: CompactString::const_new("unavailable"),
            score: None,
            margin: None,
            unavailable: true,
            detail: Some(detail.into()),
            judge_provider: None,
            judge_request_id: None,
        }
    }
}

#[async_trait]
pub trait JevClassifier: Send + Sync {
    async fn classify(
        &self,
        document: &str,
        jev_config: &serde_json::Value,
        request_id: &str,
    ) -> Result<JevClassification, RiskError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopJevClassifier;

#[async_trait]
impl JevClassifier for NoopJevClassifier {
    async fn classify(
        &self,
        _document: &str,
        _jev_config: &serde_json::Value,
        _request_id: &str,
    ) -> Result<JevClassification, RiskError> {
        Ok(JevClassification::safe(None, None))
    }
}

#[derive(Clone, Debug)]
struct CachedBanEntry {
    ban: Option<BanRecord>,
    cached_until_ms: i64,
}

#[derive(Default)]
struct BanCache {
    map: HashMap<String, CachedBanEntry>,
    order: VecDeque<String>,
}

impl BanCache {
    fn get(&self, key: &str, now_ms: i64) -> Option<Option<BanRecord>> {
        let entry = self.map.get(key)?;
        if entry.cached_until_ms <= now_ms {
            return None;
        }
        if let Some(ref ban) = entry.ban {
            if let Some(exp) = ban.expires_at_ms {
                if (exp as i64) <= now_ms {
                    return None;
                }
            }
        }
        Some(entry.ban.clone())
    }

    fn insert(&mut self, key: String, ban: Option<BanRecord>, now_ms: i64) {
        let ttl = if ban.is_some() {
            BAN_CACHE_POSITIVE_TTL_MS
        } else {
            BAN_CACHE_NEGATIVE_TTL_MS
        };
        if !self.map.contains_key(&key) {
            if self.map.len() >= BAN_CACHE_MAX_ITEMS {
                if let Some(evict) = self.order.pop_front() {
                    self.map.remove(&evict);
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(
            key,
            CachedBanEntry {
                ban,
                cached_until_ms: now_ms + ttl,
            },
        );
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

fn parse_reasoning_extraction_device_sessions_threshold(
    settings: &BTreeMap<String, serde_json::Value>,
) -> usize {
    settings
        .get("risk_audit_policy")
        .and_then(|v| v.get("reasoning_extraction_device_sessions_threshold"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        })
        .map(|n| {
            usize::try_from(n)
                .unwrap_or(MAX_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD)
                .clamp(
                    MIN_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD,
                    MAX_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD,
                )
        })
        .unwrap_or(DEFAULT_REASONING_EXTRACTION_DEVICE_SESSIONS_THRESHOLD)
}

#[derive(Default)]
struct DeviceReasoningExtractionWindow {
    sessions: HashMap<CompactString, u64>,
    last_seen_ms: u64,
}

#[derive(Default)]
struct ReasoningExtractionDeviceTracker {
    devices: HashMap<(CompactString, CompactString), DeviceReasoningExtractionWindow>,
}

impl ReasoningExtractionDeviceTracker {
    fn record_and_check(
        &mut self,
        principal_id: CompactString,
        device_id: CompactString,
        session_key: CompactString,
        now_ms: u64,
        threshold: usize,
    ) -> bool {
        let cutoff = now_ms.saturating_sub(REASONING_EXTRACTION_WINDOW_MS);
        let key = (principal_id, device_id);
        if !self.devices.contains_key(&key)
            && self.devices.len() >= REASONING_EXTRACTION_MAX_DEVICES
        {
            self.devices.retain(|_, win| {
                win.sessions.retain(|_, ts| *ts > cutoff);
                !win.sessions.is_empty()
            });
            if self.devices.len() >= REASONING_EXTRACTION_MAX_DEVICES {
                if let Some(oldest_key) = self
                    .devices
                    .iter()
                    .min_by_key(|(_, win)| win.last_seen_ms)
                    .map(|(k, _)| k.clone())
                {
                    self.devices.remove(&oldest_key);
                }
            }
        }
        let win = self.devices.entry(key).or_default();
        win.sessions.retain(|_, ts| *ts > cutoff);
        if !win.sessions.contains_key(&session_key)
            && win.sessions.len() >= REASONING_EXTRACTION_MAX_SESSIONS_PER_DEVICE
        {
            if let Some(oldest_sid) = win
                .sessions
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(sid, _)| sid.clone())
            {
                win.sessions.remove(&oldest_sid);
            }
        }
        win.sessions.insert(session_key, now_ms);
        win.last_seen_ms = now_ms;
        win.sessions.len() >= threshold
    }

    fn clear(&mut self) {
        self.devices.clear();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JevProfile {
    InheritGlobal,
    Enforce,
    DowngradeOnly,
    BypassTrusted,
}

impl JevProfile {
    fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "enforce" => Self::Enforce,
            "downgrade_only" => Self::DowngradeOnly,
            "bypass_trusted" => Self::BypassTrusted,
            _ => Self::InheritGlobal,
        }
    }

    fn from_proto(profile: scheduler_proto::JevProfile) -> Self {
        match profile {
            scheduler_proto::JevProfile::Enforce => Self::Enforce,
            scheduler_proto::JevProfile::DowngradeOnly => Self::DowngradeOnly,
            scheduler_proto::JevProfile::BypassTrusted => Self::BypassTrusted,
            scheduler_proto::JevProfile::InheritGlobal => Self::InheritGlobal,
        }
    }

    fn from_trusted_input(input: &PreDispatchInput<'_>) -> Self {
        if let Some(live_pool_profile) = input.pool_jev_profile {
            return Self::from_proto(live_pool_profile);
        }
        if let Some(pool_id) = input
            .resolved_pool_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(raw) = input
                .api_key
                .tier_policy
                .as_ref()
                .and_then(|tp| tp.get("pool_jev_profiles"))
                .and_then(|m| m.get(pool_id))
                .and_then(|v| v.as_str())
            {
                return Self::parse_str(raw);
            }
        }
        Self::from_trusted_api_key(input.api_key)
    }

    fn from_trusted_api_key(api_key: &ApiKeyAuthRecord) -> Self {
        let raw = api_key
            .tier_policy
            .as_ref()
            .and_then(|tp| tp.get("jev_profile"))
            .and_then(|v| v.as_str())
            .unwrap_or("inherit_global");
        Self::parse_str(raw)
    }
}

/// Full pre-dispatch gate executing strictly in 3-tier priority order:
/// Tier 1 (Highest): `refusal_guard` (session/device bans -> exact & MinHash refusal guards -> `replay400`)
/// Tier 2: 6 preflight hard rules gated by `risk_audit_policy.hard_rules_enabled` (RPM, concurrency RAII,
///         malicious/system-rewrite/blocked-tools, NSFW, distill, duplicate request flood)
/// Tier 3: JEV routing (pure user+attachment text, pool + model downgrade, high-risk block)
pub struct UnifiedPreDispatchGate {
    store: Arc<dyn RiskDataStore>,
    classifier: Arc<dyn JevClassifier>,
    vm2_engine: Option<Arc<Vm2RiskEngine>>,
    auto_backfill: Arc<AutoBackfillEngine>,
    backfill_snapshot_ts: AtomicU64,
    traffic_guard: TrafficGuard,
    regex_cache: CompiledRegexCache,
    ban_cache: RwLock<BanCache>,
    gemini_429_session_bans: RwLock<HashMap<String, BanRecord>>,
    reasoning_extraction_tracker: RwLock<ReasoningExtractionDeviceTracker>,
    stop_reason_refusal_tracker: RwLock<ReasoningExtractionDeviceTracker>,
    guard_index_cache: RwLock<Option<(u64, usize, Arc<RefusalGuardIndex>)>>,
    official_400_corpus: RwLock<Official400Corpus>,
}

impl UnifiedPreDispatchGate {
    pub fn new(store: Arc<dyn RiskDataStore>) -> Self {
        Self::with_classifier(store, Arc::new(NoopJevClassifier))
    }

    pub fn with_classifier(
        store: Arc<dyn RiskDataStore>,
        classifier: Arc<dyn JevClassifier>,
    ) -> Self {
        let initial_ts = store.refusal_policy_snapshot().loaded_at_ms;
        let auto_backfill = AutoBackfillEngine::start(Arc::clone(&store), None);
        Self {
            store,
            classifier,
            vm2_engine: None,
            auto_backfill,
            backfill_snapshot_ts: AtomicU64::new(initial_ts),
            traffic_guard: TrafficGuard::new(),
            regex_cache: CompiledRegexCache::new(),
            ban_cache: RwLock::new(BanCache::default()),
            gemini_429_session_bans: RwLock::new(HashMap::new()),
            reasoning_extraction_tracker: RwLock::new(ReasoningExtractionDeviceTracker::default()),
            stop_reason_refusal_tracker: RwLock::new(ReasoningExtractionDeviceTracker::default()),
            guard_index_cache: RwLock::new(None),
            official_400_corpus: RwLock::new(Official400Corpus::new()),
        }
    }

    pub fn traffic_guard(&self) -> &TrafficGuard {
        &self.traffic_guard
    }

    pub fn auto_backfill(&self) -> &Arc<AutoBackfillEngine> {
        &self.auto_backfill
    }

    pub fn official_400_corpus_len(&self) -> usize {
        self.official_400_corpus
            .read()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    pub fn clear_official_400_corpus(&self) {
        if let Ok(mut corpus) = self.official_400_corpus.write() {
            corpus.clear();
        }
    }

    /// Enroll a qualifying upstream HTTP 400 (policy refusal OR high-risk RE / distillation-eval
    /// pipeline non-benign 400) into the T+0 default/official 400 intercept corpus using
    /// boilerplate-stripped user prompt content.
    #[allow(clippy::too_many_arguments)]
    pub fn enroll_upstream_400_into_official_corpus(
        &self,
        inbound_json: &serde_json::Value,
        model_hint: &str,
        protocol: &str,
        http_status: u16,
        error_code: Option<&str>,
        error_message: &str,
        stop_reason: Option<&str>,
        request_id: &str,
        official_client: bool,
    ) -> Option<Official400CorpusEntry> {
        if http_status != 400 {
            return None;
        }
        if crate::vm2_engine::client_background_template_of_json(inbound_json).is_some() {
            return None;
        }
        // Never enroll text-only captions from requests carrying media/document attachments
        // or multi-turn tool-output / degenerate continuation turns (prevents image/PDF or
        // `tool_result` refusals from globally poisoning benign prompts).
        if inbound_has_media_or_document_attachment(inbound_json)
            || trailing_user_turn_is_tool_output_or_low_signal(inbound_json)
        {
            return None;
        }
        let snapshot = self.store.refusal_policy_snapshot();
        if !upstream_400_similarity_opt_in(&snapshot.settings) {
            return None;
        }
        if !setting_flag(&snapshot.settings, "refusal_guard_enabled", true) {
            return None;
        }
        let upstream_400_on = setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true);
        let hard_policy = HardRulesPolicy::from_settings(&snapshot.settings);
        let model = inbound_json
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_hint);

        let distill_cfg =
            DistillRulesConfig::from_snapshot(&snapshot.distill_rules, &snapshot.settings);
        let eligibility = classify_upstream_400_corpus_enrollment(
            model,
            protocol,
            inbound_json,
            http_status,
            error_code,
            error_message,
            stop_reason,
            official_client,
            &hard_policy.high_risk_rpm_patterns,
            Some(&distill_cfg),
            &snapshot.jev_config,
            &self.regex_cache,
        );
        let (category, bucket) = match eligibility {
            Upstream400CorpusEligibility::EnrollPolicyRefusal(cat) => (cat, None),
            Upstream400CorpusEligibility::EnrollHighRiskPipeline400 { category, bucket } => {
                if !upstream_400_on {
                    return None;
                }
                (category, Some(bucket))
            }
            Upstream400CorpusEligibility::ExcludedBenign(_)
            | Upstream400CorpusEligibility::ExcludedLowRiskClientError(_) => return None,
        };

        let cleaned_user = extract_cleaned_refusal_user_text(inbound_json)?;
        let now_ms = Utc::now().timestamp_millis();
        // Prepare hashes, canary anti-snowball checks, and similarity signatures outside the lock.
        let prepared = Official400Corpus::prepare_enrollment(
            model,
            &cleaned_user,
            category,
            bucket,
            Some(error_message),
            now_ms,
        )?;
        let enrolled = self
            .official_400_corpus
            .write()
            .ok()
            .map(|mut corpus| corpus.enroll_prepared(prepared, now_ms))?;
        tracing::warn!(
            target: "gateway_risk::official_400_enrolled",
            request_id = %request_id,
            model = %enrolled.model,
            category = %enrolled.category,
            high_risk_bucket = ?enrolled.high_risk_bucket.as_deref(),
            fingerprint = %enrolled.fingerprint,
            has_minhash = enrolled.signature.is_some(),
            has_medium_grams = enrolled.medium_grams.is_some(),
            "enrolled upstream 400 user-content fingerprint into default official 400 corpus"
        );
        Some(enrolled)
    }

    /// Attach the fused `vm2-admission` + `vm2-review` + `vm2-gate` + `vm2-risk` runtime.
    pub fn with_vm2_engine(mut self, engine: Arc<Vm2RiskEngine>) -> Self {
        self.vm2_engine = Some(engine);
        self
    }

    fn maybe_refresh_auto_backfill(&self, loaded_at_ms: u64) {
        let prev = self.backfill_snapshot_ts.load(Ordering::Acquire);
        if loaded_at_ms != prev
            && self
                .backfill_snapshot_ts
                .compare_exchange(prev, loaded_at_ms, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.auto_backfill.refresh_from_snapshot();
            self.clear_ban_cache();
        }
    }

    fn maybe_submit_auto_backfill(
        &self,
        input: &UpstreamRefusalRememberInput<'_>,
        guard_fingerprint: Option<String>,
        cooldown: Option<
            gateway_store::vm2_risk_repo::policy_device_cooldowns::UpstreamMarkerReceipt,
        >,
        chunk_is_new: bool,
    ) {
        if input.is_auto_mode_classifier {
            return;
        }
        let snapshot = self.store.refusal_policy_snapshot();
        if !auto_backfill_enabled(&snapshot) {
            return;
        }

        if input.http_status != 400 {
            return;
        }
        let is_policy_refusal = classify_upstream_400_error(
            input.http_status,
            input.error_code,
            input.error_message,
            input.stop_reason,
        )
        .is_some_and(|v| v.is_policy_refusal);
        if !is_policy_refusal {
            return;
        }

        let slices = extract_refusal_learning_slices(Some(input.inbound_json), None, "");
        if slices.is_empty() {
            return;
        }
        let model = input
            .inbound_json
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let fingerprint = learn_fingerprint(input.inbound_json, &slices);

        let p_seed = input
            .principal_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| input.headers.get("x-api-key").map(String::as_str))
            .or_else(|| input.headers.get("authorization").map(String::as_str))
            .or_else(|| input.headers.get("x-kin-machine-id").map(String::as_str))
            .or_else(|| input.headers.get("user-agent").map(String::as_str))
            .unwrap_or(input.request_id);
        let principal_hash = principal_hash_hex(p_seed);

        let err_msg = if input.error_message.trim().is_empty() {
            input.stop_reason.unwrap_or("upstream:refusal").to_owned()
        } else {
            input.error_message.to_owned()
        };

        let learn_session_id = gateway_proto::session_identity::CALLER_SESSION_HEADER_KEYS
            .iter()
            .find_map(|name| header_ci(input.headers, name))
            .map(ToOwned::to_owned);
        let learn_device_id = input
            .headers
            .get("x-kin-machine-id")
            .or_else(|| input.headers.get("x-device-id"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let event = RefusalLearnEvent {
            request_id: input.request_id.to_owned(),
            principal_hash,
            session_id: learn_session_id,
            device_id: learn_device_id,
            model: model.to_owned(),
            platform: input.platform.to_owned(),
            http_status: input.http_status,
            error_code: input.error_code.map(str::to_owned),
            error_message: err_msg,
            stop_reason: input.stop_reason.map(str::to_owned),
            fingerprint,
            guard_fingerprint,
            cooldown,
            slices,
            jev_config: snapshot.jev_config.clone(),
            occurred_at_ms: now_ms,
        };
        self.auto_backfill.submit_refusal(event, chunk_is_new);
    }

    /// Asked before this refusal writes anything. When the store cannot tell, the chunk counts
    /// as someone else's and is kept.
    async fn chunk_is_new(&self, inbound: &serde_json::Value) -> bool {
        let slices = extract_refusal_learning_slices(Some(inbound), None, "");
        if slices.is_empty() {
            return false;
        }
        let key = learn_fingerprint(inbound, &slices);
        matches!(self.store.has_live_guard(&key).await, Ok(false))
    }

    pub fn clear_ban_cache(&self) {
        if let Ok(mut guard) = self.ban_cache.write() {
            guard.clear();
        }
        if let Ok(mut gem_guard) = self.gemini_429_session_bans.write() {
            gem_guard.clear();
        }
        if let Ok(mut re_guard) = self.reasoning_extraction_tracker.write() {
            re_guard.clear();
        }
        if let Ok(mut sr_guard) = self.stop_reason_refusal_tracker.write() {
            sr_guard.clear();
        }
    }

    /// Records a 10-minute Google/Gemini-scoped session ban on upstream HTTP 429
    /// (`recordGemini429SessionBlock` parity in `src/lib/protocol/intercept-gate.mjs:910-995`).
    ///
    /// Invariants:
    /// - Enforced exclusively on Google/Gemini models (`gemini-*`, `ag-*`, `nano-banana-2`).
    /// - Never bans `device_id` and never writes into permanent `refusal_session_blocks`.
    /// - Stateless Gemini callers without explicit session headers derive `gemfp_<24hex>`
    ///   from `(api_key_id || owner_id || client_ip || "anon", model_family, prefix_seed)`.
    pub fn gemini_429_block_enabled(&self) -> bool {
        let snapshot = self.store.refusal_policy_snapshot();
        setting_flag(&snapshot.settings, "refusal_session_block_enabled", true)
            && setting_flag(
                &snapshot.settings,
                "refusal_gemini_429_block_enabled",
                false,
            )
    }

    pub async fn record_gemini_429_session_ban(
        &self,
        principal: &RiskPrincipal,
        request_id: &str,
        model: &str,
        fallback_prefix_seed: &str,
        is_resource_exhausted: bool,
    ) -> Result<Option<BanRecord>, RiskError> {
        if !is_gemini_scope_model(model) {
            return Ok(None);
        }
        if !self.gemini_429_block_enabled() {
            return Ok(None);
        }
        let scope_id = gemini_principal_scope(principal);
        let session_id = principal
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                derive_gemini_fingerprint_session_id(Some(&scope_id), model, fallback_prefix_seed)
            });
        let Some(sid) = session_id else {
            return Ok(None);
        };

        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        let ttl_ms = parse_risk_copy_policy(&self.store.refusal_policy_snapshot().settings)
            .session_block_minutes
            * 60_000;
        let reason = if is_resource_exhausted {
            GEMINI_429_REFUSAL_REASON
        } else {
            GEMINI_429_SESSION_REASON
        };
        let ban = BanRecord {
            scope: CompactString::const_new("session"),
            key: CompactString::from(sid.as_str()),
            reason: reason.to_owned(),
            http_status: 400,
            expires_at_ms: Some(now_ms + ttl_ms),
        };
        let _ = self
            .store
            .record_session_ban(principal, &sid, request_id, reason, ttl_ms, now_ms)
            .await;
        let map_key = format!("{scope_id}|{sid}");
        if let Ok(mut guard) = self.gemini_429_session_bans.write() {
            if guard.len() >= BAN_CACHE_MAX_ITEMS {
                guard.retain(|_, v| v.expires_at_ms.is_none_or(|exp| exp > now_ms));
                if guard.len() >= BAN_CACHE_MAX_ITEMS {
                    guard.clear();
                }
            }
            guard.insert(map_key, ban.clone());
        }
        if let Ok(mut cache) = self.ban_cache.write() {
            cache.clear();
        }
        tracing::warn!(
            target: "gateway_risk::ban_recorded",
            request_id = %request_id,
            http_status = 429u16,
            ban_scope = %ban.scope,
            ban_key = %ban.key,
            ban_reason = %ban.reason,
            model = %model,
            expires_at_ms = ?ban.expires_at_ms,
            session_id = ?principal.session_id.as_deref(),
            device_id = ?principal.device_id.as_deref(),
            api_key_id = ?principal.api_key_id.as_deref(),
            "gemini 429 session ban recorded"
        );
        Ok(Some(ban))
    }

    /// Persist genuine upstream HTTP 400 policy refusal (`record_violation` + session ban)
    /// or blockable upstream-400 session cooldown (`record_session_ban`) into the Risk DB,
    /// clearing the local ban cache immediately so subsequent turns are intercepted pre-dispatch.
    pub async fn record_upstream_400_refusal_or_session_ban(
        &self,
        principal: &RiskPrincipal,
        request_id: &str,
        http_status: u16,
        error_code: Option<&str>,
        error_message: &str,
        stop_reason: Option<&str>,
    ) -> Result<Option<BanRecord>, RiskError> {
        if http_status != 400 {
            return Ok(None);
        }
        let Some(verdict) =
            classify_upstream_400_error(http_status, error_code, error_message, stop_reason)
        else {
            return Ok(None);
        };
        if !verdict.block_session {
            return Ok(None);
        }

        let snapshot = self.store.refusal_policy_snapshot();
        let copy_policy = parse_risk_copy_policy(&snapshot.settings);
        let session_block_ttl_ms = copy_policy.session_block_minutes * 60_000;
        let device_block_enabled =
            setting_flag(&snapshot.settings, "refusal_device_block_enabled", true);
        let session_block_enabled =
            setting_flag(&snapshot.settings, "refusal_session_block_enabled", true);
        // Non-policy upstream 400s (bad structure, unknown) say nothing about the conversation's
        // content; operators can turn their session block off while keeping refusal blocking.
        let upstream_400_block_enabled = session_block_enabled
            && setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true);
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;

        let mut recorded: Option<BanRecord> = None;

        if verdict.is_policy_refusal {
            let is_heuristic_stop_reason_refusal =
                is_heuristic_stop_reason_refusal(&verdict.reason, stop_reason);
            if device_block_enabled || session_block_enabled {
                if verdict.reason == "upstream:reasoning_extraction"
                    || is_heuristic_stop_reason_refusal
                {
                    let escalate_device = principal
                        .device_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some_and(|dev_id| {
                            let canonical_p = gateway_store::canonical_principal_id(principal);
                            let session_key = principal
                                .session_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(CompactString::from)
                                .unwrap_or_else(|| {
                                    let rid = request_id.trim();
                                    if rid.is_empty() {
                                        CompactString::const_new("__anon__")
                                    } else {
                                        CompactString::from(format!("__req__:{rid}"))
                                    }
                                });
                            let threshold = if is_heuristic_stop_reason_refusal {
                                3usize
                            } else {
                                parse_reasoning_extraction_device_sessions_threshold(
                                    &snapshot.settings,
                                )
                            };
                            let tracker_lock = if is_heuristic_stop_reason_refusal {
                                &self.stop_reason_refusal_tracker
                            } else {
                                &self.reasoning_extraction_tracker
                            };
                            let reached = tracker_lock
                                .write()
                                .map(|mut tracker| {
                                    tracker.record_and_check(
                                        canonical_p,
                                        CompactString::from(dev_id),
                                        session_key,
                                        now_ms,
                                        threshold,
                                    )
                                })
                                .unwrap_or(false);
                            device_block_enabled && reached
                        });

                    if escalate_device {
                        let mut scoped_principal = principal.clone();
                        scoped_principal.session_id = None;
                        if scoped_principal.device_id.is_some() {
                            let detail_snippet: String = error_message.chars().take(300).collect();
                            let violation = ViolationEvent {
                                request_id: CompactString::from(request_id),
                                principal: scoped_principal,
                                kind: CompactString::from(verdict.reason.as_str()),
                                rule_id: Some(CompactString::from(verdict.category)),
                                detail: if detail_snippet.is_empty() {
                                    None
                                } else {
                                    Some(detail_snippet)
                                },
                                occurred_at_ms: now_ms,
                            };
                            if let Ok(Some(ban)) = self.store.record_violation(violation).await {
                                recorded = Some(ban);
                            }
                        }
                    }
                } else {
                    let mut scoped_principal = principal.clone();
                    if !device_block_enabled {
                        scoped_principal.device_id = None;
                    }
                    if !session_block_enabled {
                        scoped_principal.session_id = None;
                    }
                    if scoped_principal.device_id.is_some() || scoped_principal.session_id.is_some()
                    {
                        let detail_snippet: String = error_message.chars().take(300).collect();
                        let violation = ViolationEvent {
                            request_id: CompactString::from(request_id),
                            principal: scoped_principal,
                            kind: CompactString::from(verdict.reason.as_str()),
                            rule_id: Some(CompactString::from(verdict.category)),
                            detail: if detail_snippet.is_empty() {
                                None
                            } else {
                                Some(detail_snippet)
                            },
                            occurred_at_ms: now_ms,
                        };
                        if let Ok(Some(ban)) = self.store.record_violation(violation).await {
                            recorded = Some(ban);
                        }
                    }
                }
                if session_block_enabled {
                    if let Some(sid) = principal
                        .session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if let Ok(Some(sess_ban)) = self
                            .store
                            .record_session_ban(
                                principal,
                                sid,
                                request_id,
                                &verdict.reason,
                                session_block_ttl_ms,
                                now_ms,
                            )
                            .await
                        {
                            if recorded.is_none() {
                                recorded = Some(sess_ban);
                            }
                        }
                    }
                }
            }
        } else if upstream_400_block_enabled {
            if let Some(sid) = principal
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(Some(sess_ban)) = self
                    .store
                    .record_session_ban(
                        principal,
                        sid,
                        request_id,
                        &verdict.reason,
                        session_block_ttl_ms,
                        now_ms,
                    )
                    .await
                {
                    recorded = Some(sess_ban);
                }
            }
        }

        if let Some(ref ban) = recorded {
            if let Ok(mut cache) = self.ban_cache.write() {
                cache.clear();
            }
            tracing::warn!(
                target: "gateway_risk::ban_recorded",
                request_id = %request_id,
                http_status = http_status,
                ban_scope = %ban.scope,
                ban_key = %ban.key,
                ban_reason = %ban.reason,
                category = verdict.category,
                is_policy_refusal = verdict.is_policy_refusal,
                expires_at_ms = ?ban.expires_at_ms,
                session_id = ?principal.session_id.as_deref(),
                device_id = ?principal.device_id.as_deref(),
                api_key_id = ?principal.api_key_id.as_deref(),
                "upstream 400 risk ban recorded"
            );
        }
        Ok(recorded)
    }

    fn lookup_gemini_429_session_ban(
        &self,
        principal: &RiskPrincipal,
        now_ms: i64,
    ) -> Option<BanRecord> {
        let sid = principal
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let map_key = format!("{}|{sid}", gemini_principal_scope(principal));
        let guard = self.gemini_429_session_bans.read().ok()?;
        let rec = guard.get(&map_key)?;
        if rec.expires_at_ms.is_some_and(|exp| (exp as i64) <= now_ms) {
            return None;
        }
        Some(rec.clone())
    }

    pub fn regex_cache_len(&self) -> usize {
        self.regex_cache.len()
    }

    fn guard_index_for(
        &self,
        loaded_at_ms: u64,
        rows: &[serde_json::Value],
    ) -> Arc<RefusalGuardIndex> {
        if let Ok(guard) = self.guard_index_cache.read() {
            if let Some((ts, len, ref idx)) = *guard {
                if ts == loaded_at_ms && len == rows.len() {
                    return Arc::clone(idx);
                }
            }
        }
        let built = Arc::new(RefusalGuardIndex::from_snapshot_rows(loaded_at_ms, rows));
        if let Ok(mut guard) = self.guard_index_cache.write() {
            *guard = Some((loaded_at_ms, rows.len(), Arc::clone(&built)));
        }
        built
    }
}

fn setting_flag(settings: &BTreeMap<String, serde_json::Value>, key: &str, default: bool) -> bool {
    match settings.get(key) {
        None | Some(serde_json::Value::Null) => default,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64() != Some(0),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            !(t == "0" || t.eq_ignore_ascii_case("false"))
        }
        _ => default,
    }
}

pub const DEFAULT_UPSTREAM_400_SIMILARITY_ENABLED: bool = false;
pub const DEFAULT_UPSTREAM_400_SIMILARITY_THRESHOLD_PCT: f64 = 95.0;
pub const MIN_UPSTREAM_400_SIMILARITY_THRESHOLD_PCT: f64 = 60.0;
pub const MAX_UPSTREAM_400_SIMILARITY_THRESHOLD_PCT: f64 = 100.0;

fn parse_bool_setting_value(v: &serde_json::Value) -> Option<bool> {
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => Some(n.as_i64() != Some(0)),
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t == "0" || t.eq_ignore_ascii_case("false") {
                Some(false)
            } else if t == "1" || t.eq_ignore_ascii_case("true") {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_similarity_ratio_value(v: &serde_json::Value) -> Option<f64> {
    let raw = v
        .as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let pct = if raw > 1.0 { raw } else { raw * 100.0 };
    let clamped = pct.clamp(
        MIN_UPSTREAM_400_SIMILARITY_THRESHOLD_PCT,
        MAX_UPSTREAM_400_SIMILARITY_THRESHOLD_PCT,
    );
    Some(clamped / 100.0)
}

/// Opt-in toggle for upstream-400 auto-similarity corpus enrollment & pre-dispatch blocking
/// configured in `risk_audit_policy.upstream_400_similarity_enabled` (default `false`).
pub fn upstream_400_similarity_opt_in(settings: &BTreeMap<String, serde_json::Value>) -> bool {
    let Some(audit) = settings
        .get("risk_audit_policy")
        .and_then(serde_json::Value::as_object)
    else {
        return DEFAULT_UPSTREAM_400_SIMILARITY_ENABLED;
    };
    audit
        .get("upstream_400_similarity_enabled")
        .and_then(parse_bool_setting_value)
        .or_else(|| {
            audit
                .get("hard_rules")
                .and_then(serde_json::Value::as_object)
                .and_then(|hr| hr.get("upstream_400_similarity_enabled"))
                .and_then(parse_bool_setting_value)
        })
        .unwrap_or(DEFAULT_UPSTREAM_400_SIMILARITY_ENABLED)
}

/// Similarity ratio (`0.60..=1.0`, default `0.95` / `95%`) for upstream-400 auto-similarity
/// blocking. Prefers `risk_audit_policy.upstream_400_similarity_threshold`, falling back to
/// legacy `refusal_similarity` setting and finally `REFUSAL_SIMILARITY` (`0.95`).
pub fn upstream_400_similarity_threshold(settings: &BTreeMap<String, serde_json::Value>) -> f64 {
    if let Some(audit) = settings
        .get("risk_audit_policy")
        .and_then(serde_json::Value::as_object)
    {
        if let Some(ratio) = audit
            .get("upstream_400_similarity_threshold")
            .and_then(parse_similarity_ratio_value)
            .or_else(|| {
                audit
                    .get("hard_rules")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|hr| hr.get("upstream_400_similarity_threshold"))
                    .and_then(parse_similarity_ratio_value)
            })
        {
            return ratio;
        }
    }
    if let Some(ratio) = settings
        .get("refusal_similarity")
        .and_then(parse_similarity_ratio_value)
    {
        return ratio;
    }
    REFUSAL_SIMILARITY
}

fn similarity_threshold(settings: &BTreeMap<String, serde_json::Value>) -> f64 {
    if let Some(ratio) = settings
        .get("refusal_similarity")
        .and_then(parse_similarity_ratio_value)
    {
        return ratio;
    }
    upstream_400_similarity_threshold(settings)
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

fn build_risk_principal(input: &PreDispatchInput<'_>) -> RiskPrincipal {
    let mut session_id = input.session_id.clone().or_else(|| {
        gateway_proto::session_identity::CALLER_SESSION_HEADER_KEYS
            .iter()
            .find_map(|name| header_ci(&input.headers, name))
            .map(CompactString::new)
    });
    // Relay keys (`device_id_trust = 'untrusted'`) drop this in `RiskPrincipal::for_api_key`.
    let device_id = input.device_id.clone().or_else(|| {
        ["x-kin-device-id", "x-kin-machine-id", "x-machine-id"]
            .iter()
            .find_map(|name| header_ci(&input.headers, name))
            .map(CompactString::new)
    });
    let api_key_id = (!input.api_key.id.is_empty()).then(|| input.api_key.id.clone());
    if session_id.is_none()
        && (is_gemini_scope_model(&input.model)
            || input.protocol.to_ascii_lowercase().contains("gemini"))
    {
        let scope = api_key_id
            .as_deref()
            .or(input.api_key.owner_id.as_deref())
            .or(input.client_ip.as_deref());
        let seed = header_ci(&input.headers, "x-kin-gemini-prefix-seed")
            .unwrap_or(&input.messages_tail_text);
        session_id =
            derive_gemini_fingerprint_session_id(scope, &input.model, seed).map(CompactString::new);
    }
    RiskPrincipal::for_api_key(
        input.api_key,
        session_id,
        device_id,
        input.client_ip.clone(),
    )
}

pub const GEMINI_429_REFUSAL_REASON: &str = "upstream:gemini_429_refusal";
pub const GEMINI_429_SESSION_REASON: &str = "upstream:gemini_429_session";
pub const GEMINI_429_BLOCK_MESSAGE: &str =
    "此会话不符合google规范,请更换更为标准的请求格式.封禁10分钟";

pub fn is_gemini_429_reason(reason: &str) -> bool {
    reason == GEMINI_429_REFUSAL_REASON || reason == GEMINI_429_SESSION_REASON
}

pub fn upstream_400_category_label(category: &str) -> &'static str {
    match category {
        "auto_mode_classifier" => "自动模式分类器侧请求",
        "gateway_local" => "网关/内核本地前置拒绝",
        "account_disabled" => "上游账号/组织被禁用或受限",
        "auth_credential" => "上游凭据或鉴权失效",
        "upstream_overloaded" => "上游过载或瞬时容量抖动",
        "billing_credit" => "上游账号余额或额度不足",
        "model_unavailable" => "上游模型不可用或无权限",
        "context_too_long" => "上下文或 Token 超限",
        "policy_refusal" => "上游内容/使用政策拒答",
        "third_party_client" => "第三方客户端计费拒绝",
        "tool_pair_broken" => "工具调用历史配对损坏",
        "thinking_history_broken" => "Thinking/推理签名或配置损坏",
        "search_or_cache_invalid" => "搜索加密块或缓存标记非法",
        "media_invalid" => "图片/文档附件超限或损坏",
        "message_structure_invalid" => "消息角色或空内容结构损坏",
        "tool_schema_invalid" => "工具 Schema 或参数校验失败",
        "state_reference_invalid" => "会话/响应引用 ID 已失效",
        "required_beta_missing" => "缺少必需的 Beta 请求头",
        "beta_or_header_invalid" => "Beta 请求头或采样参数非法",
        "unknown" => "其他上游 400 请求错误",
        _ => "",
    }
}

fn gemini_upstream_unsupported_category_label(category: &str) -> &'static str {
    match category {
        "acp_builtin_tool_denied" => "上游拒绝内置工具调用",
        "payload_too_large" => "上游拒绝超大请求负载",
        "unprocessable_entity" => "上游无法处理请求语义",
        other => upstream_400_category_label(other),
    }
}

fn upstream_400_category_from_reason(reason: &str) -> &str {
    if reason == UPSTREAM_400_SESSION_REASON {
        return "unknown";
    }
    if let Some(suffix) = reason.strip_prefix("upstream_400:") {
        let s = suffix.trim();
        if !upstream_400_category_label(s).is_empty() {
            return s;
        }
        return "unknown";
    }
    ""
}

fn gemini_unsupported_category_from_reason(reason: &str) -> &str {
    if reason == "gemini_upstream_unsupported" {
        return "unknown";
    }
    if let Some(suffix) = reason.strip_prefix("gemini_upstream_unsupported:") {
        let s = suffix.trim();
        if !gemini_upstream_unsupported_category_label(s).is_empty() {
            return s;
        }
        return "unknown";
    }
    ""
}

fn session_block_copy_scenario(ban: &str) -> &'static str {
    if ban == "upstream:flagged_session" {
        return "flagged_session";
    }
    if is_gemini_429_reason(ban) {
        return "gemini_429";
    }
    if ban == "upstream:reasoning_extraction" {
        return "reasoning_extraction";
    }
    if ban == "upstream:api_error_refusal" {
        return "api_error_refusal";
    }
    if ban == "upstream:unable_to_respond"
        || ban == "upstream:usage_policy"
        || ban == "upstream_refusal"
        || ban == "refusal"
    {
        return "unable_to_respond";
    }
    if ban == "gemini_upstream_unsupported" || ban.starts_with("gemini_upstream_unsupported:") {
        return "gemini_upstream_unsupported";
    }
    if ban == UPSTREAM_400_SESSION_REASON || ban.starts_with("upstream_400:") {
        return if upstream_400_category_from_reason(ban) == "third_party_client" {
            "third_party_client"
        } else {
            "upstream_400"
        };
    }
    "jev_session"
}

fn format_expires_iso(expires_at_ms: Option<u64>) -> String {
    let Some(ms) = expires_at_ms else {
        return String::new();
    };
    chrono::DateTime::<Utc>::from_timestamp_millis(ms as i64)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

fn render_session_block_template(
    template: &str,
    u400_label: &str,
    expires_at: &str,
    session_blocked: bool,
    device_blocked: bool,
) -> String {
    let category_suffix = if u400_label.is_empty() {
        String::new()
    } else {
        format!("（{u400_label}）")
    };
    let expires_suffix = if expires_at.is_empty() {
        String::new()
    } else {
        format!("（至 {expires_at}）")
    };
    let expires_suffix_en = if expires_at.is_empty() {
        String::new()
    } else {
        format!(" until {expires_at}")
    };
    let (punishment, punishment_en) = match (session_blocked, device_blocked) {
        (true, true) => (
            "已封禁当前会话和设备",
            "Both the session and device have been blocked",
        ),
        (true, false) => ("已封锁当前会话", "The session has been blocked"),
        (false, true) => ("已封禁当前设备", "The device has been blocked"),
        (false, false) => ("本次请求已拒绝", "The request has been rejected"),
    };
    template
        .replace("{category_suffix}", &category_suffix)
        .replace("{expires_suffix}", &expires_suffix)
        .replace("{expires_suffix_en}", &expires_suffix_en)
        .replace("{punishment}", punishment)
        .replace("{punishment_en}", punishment_en)
}

fn preset_template_for(preset_id: &str, scenario: &str) -> &'static str {
    match (preset_id, scenario) {
        ("commercial_warn", "third_party_client") => {
            "我们的自动化检测系统发现您的账号有异常调用行为：\n在仅限 Claude Code 分组里，大量请求伪装成 ClaudeCode，实际来自其他客户端或转接程序；\n短时间内有大量自动重试。\n这些请求已被系统自动拒绝，请停止，并按各分组的使用说明调用。\n如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", "flagged_session") => {
            "我们的自动化检测系统发现当前会话存在异常调用行为：\n此会话已被 Anthropic 标记（Flag Session），继续沿用会持续触发上游拒绝与高频重试。\n这些请求已被系统自动拒绝，请停止使用此会话并开启新会话。\n如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", "api_error_refusal") => {
            "我们的自动化检测系统发现当前会话触发严重内容违规（API Error Refusal）：\n系统已自动拒绝本次请求，{punishment}。\n请立即停止自动重试并按各分组的使用说明规范调用。\n如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", "reasoning_extraction") => {
            "我们的自动化检测系统发现当前会话触发上游推理提取违规拒答（Reasoning Extraction）：\n请求涉嫌提取、逆向或复制模型推理过程，违反 Anthropic 服务条款，系统已自动拒绝本次请求，{punishment}。\n请立即停止此类调用并按规范使用；如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", "unable_to_respond") => {
            "我们的自动化检测系统发现当前会话触发上游使用政策限制（Unable to Respond）：\n系统已自动封锁当前会话并拒绝后续请求，请立即停止重试并开启新会话。\n如果继续高频重试，我们会限制或停用账号。"
        }
        ("commercial_warn", "upstream_400") => {
            "我们的自动化检测系统发现当前会话持续触发上游 400 错误{category_suffix}：\n短时间内大量自动重试已被系统自动拦截并临时封锁当前会话{expires_suffix}。\n请停止重试，排查请求参数后开启新会话；如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", "gemini_upstream_unsupported") => {
            "我们的自动化检测系统发现当前会话持续触发 Gemini 上游不支持错误{category_suffix}：\n短时间内大量自动重试已被系统自动拦截并临时封锁当前会话{expires_suffix}。\n请停止重试，调整请求参数、模型或工具配置后开启新会话；如果继续，我们会限制或停用账号。"
        }
        ("commercial_warn", _) => {
            "我们的自动化检测系统发现您的账号在当前会话有异常调用行为：\n当前会话已被风控系统自动拒绝并封锁{expires_suffix}，请停止并按各分组的使用说明调用。\n如果继续，我们会限制或停用账号。"
        }

        ("gentle", "third_party_client") => {
            "温馨提示：当前分组仅支持官方 Claude Code 客户端调用。系统检测到异常客户端特征或短时间高频自动重试，已暂时拒绝本次请求，请停止重试并按分组说明规范调用，以免影响账号正常使用。"
        }
        ("gentle", "flagged_session") => {
            "温馨提示：此会话已被 Anthropic 标记，继续沿用将无法获得正常回复。为避免触发更多异常重试，系统已暂停转发此会话，请您开启新会话继续使用。"
        }
        ("gentle", "api_error_refusal") => {
            "温馨提示：此会话因内容触发上游安全拒答（API Error Refusal），{punishment}。请暂勿继续重试，调整调用内容后再尝试。"
        }
        ("gentle", "reasoning_extraction") => {
            "温馨提示：当前请求触发上游服务条款拒答（Reasoning Extraction · 涉嫌提取或复制模型推理过程），{punishment}。请调整提问方式，避免要求输出或还原内部推理过程后再试。"
        }
        ("gentle", "unable_to_respond") => {
            "温馨提示：此会话触发了上游使用政策限制（Unable to Respond），系统已自动封锁当前会话以防止无效重试。请您开启新会话并调整表达后继续使用。"
        }
        ("gentle", "upstream_400") => {
            "温馨提示：当前会话因上游 400 请求异常{category_suffix}已临时封锁{expires_suffix}。请先停止自动重试，检查上下文或客户端参数后开启新会话再试。"
        }
        ("gentle", "gemini_upstream_unsupported") => {
            "温馨提示：当前会话因 Gemini 上游不支持{category_suffix}已临时封锁{expires_suffix}。请先停止自动重试，检查模型、工具或请求参数后开启新会话再试。"
        }
        ("gentle", _) => {
            "温馨提示：当前会话已触发平台风控保护并被封锁{expires_suffix}。请您停止重试并开启新会话，按各分组的使用说明正常调用。"
        }

        ("concise", "third_party_client") => {
            "请求已拒绝：检测到非官方客户端调用或短时间大量自动重试，请按分组说明规范调用，继续异常将限制账号。"
        }
        ("concise", "flagged_session") => {
            "请求已拒绝：此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。"
        }
        ("concise", "api_error_refusal") => {
            "请求已拒绝：此会话违规请求（API Error Refusal），{punishment}，请停止重试。"
        }
        ("concise", "reasoning_extraction") => {
            "请求已拒绝：触发上游推理提取限制（Reasoning Extraction · 违反服务条款），{punishment}，请停止重试。"
        }
        ("concise", "unable_to_respond") => {
            "请求已拒绝：此会话触发上游违规（Unable to Respond），已封锁当前会话，请开启新会话。"
        }
        ("concise", "upstream_400") => {
            "请求已拒绝：此会话触发上游 400 错误{category_suffix}，已临时封锁{expires_suffix}，请开启新会话。"
        }
        ("concise", "gemini_upstream_unsupported") => {
            "请求已拒绝：上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}，请调整请求并开启新会话。"
        }
        ("concise", _) => {
            "请求已拒绝：此会话已被风控系统封锁{expires_suffix}，请停止重试并开启新会话。"
        }

        ("support", "third_party_client") => {
            "[风控通知] 系统监测到当前账号在仅限 Claude Code 分组存在非规范客户端接入或短时间高频自动重试行为，请求已被自动拦截。请立即停止异常转接并遵循分组接入规范；若持续触发，平台将按规则限制或停用账号，如有疑问请联系管理员。"
        }
        ("support", "flagged_session") => {
            "[风控通知] 当前会话已被上游服务方（Anthropic）标记为异常会话，平台已自动停止该会话的后续转发。请勿继续复用此会话，新建会话即可恢复正常调用。"
        }
        ("support", "api_error_refusal") => {
            "[风控通知] 当前会话因触发上游违规拒答（API Error Refusal），{punishment}。请立即停止自动重试；如需核查或申诉，请保留请求 ID 联系管理员。"
        }
        ("support", "reasoning_extraction") => {
            "[风控通知] 当前会话因涉嫌提取或复制模型推理过程触发上游条款拒答（Reasoning Extraction），{punishment}。请立即停止自动重试并规范调用；如需核查请保留请求 ID 联系管理员。"
        }
        ("support", "unable_to_respond") => {
            "[风控通知] 当前会话因触及上游使用政策（Unable to Respond）已被平台自动封锁。为保护账号额度与服务稳定性，请停止重试并开启新会话。"
        }
        ("support", "upstream_400") => {
            "[风控通知] 当前会话因上游返回 400 请求异常{category_suffix}已进入临时保护拦截{expires_suffix}。请暂停自动重试，排查请求参数或新建会话后再行调用。"
        }
        ("support", "gemini_upstream_unsupported") => {
            "[风控通知] 当前会话因 Gemini 上游返回不支持错误{category_suffix}已进入临时保护拦截{expires_suffix}。请暂停自动重试，核对模型、工具或请求参数后新建会话再试。"
        }
        ("support", _) => {
            "[风控通知] 当前会话已命中平台安全风控策略并被限制访问{expires_suffix}。请按各分组使用说明规范调用；如存在误判，请保留请求 ID 联系管理员处理。"
        }

        ("bilingual", "third_party_client") => {
            "检测到仅限 Claude Code 分组存在非官方客户端调用或短时间大量自动重试，请求已被拒绝，请停止并按分组说明调用，继续异常将限制或停用账号。 / Unusual client behavior or excessive automatic retries detected on this Claude Code-only group. Request rejected; please stop retrying and follow group usage guidelines to avoid account restriction."
        }
        ("bilingual", "flagged_session") => {
            "此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。 / This session has been flagged by Anthropic. Please stop using this session and start a new one."
        }
        ("bilingual", "api_error_refusal") => {
            "此会话触发违规拒答，{punishment}，请停止重试。 / This session triggered an API Error refusal. {punishment_en}; please stop retrying."
        }
        ("bilingual", "reasoning_extraction") => {
            "此会话触发上游推理提取违规拒答（Reasoning Extraction），{punishment}，请停止重试。 / This session was refused under Anthropic Terms of Service (reasoning_extraction). {punishment_en}; please stop retrying."
        }
        ("bilingual", "unable_to_respond") => {
            "此会话触发上游使用政策违规，已封锁当前会话，请开启新会话。 / This session triggered an upstream usage policy restriction (Unable to Respond) and has been blocked. Please start a new session."
        }
        ("bilingual", "upstream_400") => {
            "此会话因上游 400 错误{category_suffix}已临时封锁{expires_suffix}，请停止重试并开启新会话。 / This session is temporarily blocked{expires_suffix_en} due to an upstream HTTP 400 error. Please stop retrying and start a new session."
        }
        ("bilingual", "gemini_upstream_unsupported") => {
            "上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}，请停止重试并开启新会话。 / Upstream does not support this request; this session is temporarily blocked{expires_suffix_en}. Please stop retrying and start a new session."
        }
        ("bilingual", _) => {
            "此会话已被风控系统封锁{expires_suffix}，请停止当前会话并规范调用。 / This session has been blocked by risk control{expires_suffix_en}. Please stop retrying and follow usage guidelines."
        }

        (_, scenario) => preset_template_for("commercial_warn", scenario),
    }
}

fn unblocked_upstream_400_preset_template_for(preset_id: &str) -> &'static str {
    match preset_id {
        "commercial_warn" => {
            "我们的自动化检测系统发现当前请求触发上游 400 错误{category_suffix}：\n本次请求已被系统自动拒绝。\n请停止自动重试，排查请求参数或开启新会话后再试；如果继续高频重试，我们会限制或停用账号。"
        }
        "gentle" => {
            "温馨提示：本次请求因上游 400 请求异常{category_suffix}已被拒绝。请先停止自动重试，检查上下文、请求参数或开启新会话后再试。"
        }
        "concise" => {
            "请求已拒绝：本次请求触发上游 400 错误{category_suffix}，请调整请求或开启新会话后重试。"
        }
        "support" => {
            "[风控通知] 本次请求因上游返回 400 请求异常{category_suffix}已被拒绝。请暂停自动重试，排查请求参数或新建会话后再行调用。"
        }
        "bilingual" => {
            "本次请求因上游 400 错误{category_suffix}已被拒绝，请调整请求或开启新会话后重试。 / This request was rejected due to an upstream HTTP 400 error. Please adjust your request or start a new session and try again."
        }
        _ => unblocked_upstream_400_preset_template_for("commercial_warn"),
    }
}

pub fn resolve_session_block_copy(
    reason: &str,
    expires_at_ms: Option<u64>,
    policy: &RiskCopyPolicy,
    session_blocked: bool,
    device_blocked: bool,
) -> String {
    let ban: String = reason
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect();
    if is_gemini_429_reason(&ban) {
        return gemini_429_block_message(policy.session_block_minutes);
    }
    let expires_at = format_expires_iso(expires_at_ms);
    let u400_cat = upstream_400_category_from_reason(&ban);
    let u400_label = upstream_400_category_label(u400_cat);
    let gem_cat = gemini_unsupported_category_from_reason(&ban);
    let gem_label = if !gem_cat.is_empty() && gem_cat != "unknown" {
        gemini_upstream_unsupported_category_label(gem_cat)
    } else {
        ""
    };
    let scenario = session_block_copy_scenario(&ban);

    if policy.commercial_400_notice_enabled {
        let template = if scenario == "upstream_400"
            && expires_at.is_empty()
            && !session_blocked
            && !device_blocked
        {
            unblocked_upstream_400_preset_template_for(&policy.commercial_400_preset)
        } else {
            preset_template_for(&policy.commercial_400_preset, scenario)
        };
        return render_session_block_template(
            template,
            if !u400_label.is_empty() {
                u400_label
            } else {
                gem_label
            },
            &expires_at,
            session_blocked,
            device_blocked,
        );
    }

    if ban == "gemini_upstream_unsupported" || ban.starts_with("gemini_upstream_unsupported:") {
        let suffix = if gem_label.is_empty() {
            String::new()
        } else {
            format!("（{gem_label}）")
        };
        return if expires_at.is_empty() {
            format!("上游不支持{suffix}，请调整请求或开启新会话后重试。")
        } else {
            format!(
                "上游不支持{suffix}，当前会话已临时封禁至 {expires_at}，请开启新会话或稍后再试。"
            )
        };
    }

    if ban == "upstream:flagged_session" {
        return "此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。".to_owned();
    }
    if ban == "upstream:reasoning_extraction" {
        return render_session_block_template(
            "此会话触发上游推理提取违规拒答（Reasoning Extraction），{punishment}，请停止重试。",
            "",
            &expires_at,
            session_blocked,
            device_blocked,
        );
    }
    if ban == "upstream:api_error_refusal" {
        return render_session_block_template(
            "此会话触发违规拒答（API Error Refusal），{punishment}，请停止重试。",
            "",
            &expires_at,
            session_blocked,
            device_blocked,
        );
    }
    if ban == "upstream:unable_to_respond" {
        return "此会话触发上游策略违规（Unable to Respond），已封锁当前会话，请开启新会话。"
            .to_owned();
    }
    if matches!(
        ban.as_str(),
        "upstream:usage_policy" | "upstream_refusal" | "refusal"
    ) {
        return if expires_at.is_empty() {
            "此会话触发上游使用政策限制，已封锁当前会话，请开启新会话。".to_owned()
        } else {
            format!(
                "此会话触发上游使用政策限制，已临时封锁至 {expires_at}，请开启新会话或稍后再试。"
            )
        };
    }
    if ban == UPSTREAM_400_SESSION_REASON || ban.starts_with("upstream_400:") {
        return match (
            expires_at.is_empty(),
            session_blocked,
            u400_label.is_empty(),
        ) {
            (false, _, false) => format!(
                "此会话因上游 400 错误（{u400_label}）已临时封禁至 {expires_at}，请开启新会话或稍后再试。"
            ),
            (false, _, true) => {
                format!("此会话因上游 400 错误已临时封禁至 {expires_at}，请开启新会话或稍后再试。")
            }
            (true, false, false) => format!(
                "本次请求因上游 400 错误（{u400_label}）被拒绝，请调整请求或开启新会话后重试。"
            ),
            (true, false, true) => {
                "本次请求因上游 400 错误被拒绝，请调整请求或开启新会话后重试。".to_owned()
            }
            (true, true, false) => {
                format!("此会话因上游 400 错误（{u400_label}）已被封锁，请开启新会话。")
            }
            (true, true, true) => "此会话因上游 400 错误已被封锁，请开启新会话。".to_owned(),
        };
    }
    if expires_at.is_empty() {
        "此会话已封禁，请开启新会话。".to_owned()
    } else {
        format!("此会话已临时封禁至 {expires_at}，请开启新会话或稍后再试。")
    }
}

pub fn is_gemini_scope_model(model: &str) -> bool {
    let stripped = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    stripped.starts_with("gemini-")
        || stripped.starts_with("anti-claude-")
        || (stripped.starts_with("ag-") && !stripped.starts_with("ag-claude-"))
        || stripped == "nano-banana-2"
}

/// True when a Gemini upstream response is a real HTTP 429 (`isGeminiUpstream429` parity).
pub fn is_gemini_upstream_429(http_status: u16, error_code: Option<&str>) -> bool {
    if http_status == 429 {
        return true;
    }
    error_code.is_some_and(|code| {
        let lower = code.trim().to_ascii_lowercase();
        lower == "gemini_quota_exhausted" || lower == "resource_exhausted"
    })
}

/// True when a Gemini 429 error text reports account-level `Individual quota reached`
/// (`isIndividualQuotaReachedMessage` parity in `direct-client.mjs`).
pub fn is_gemini_individual_quota_text(error_text: &str) -> bool {
    if error_text.is_empty() {
        return false;
    }
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?i)\bindividual\s+quota\s+reached\b").unwrap());
    re.is_match(error_text)
}

fn is_gemini_cooldown_phrase(text: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\bis in active\s+[a-z0-9_-]+\s+cooldown\b").unwrap()
    });
    re.is_match(text)
}

fn parse_gemini_429_json_object(
    error_text: &str,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let trimmed = error_text.trim();
    let is_json_container = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if !is_json_container || trimmed.len() > 65_536 {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed).ok()? {
        serde_json::Value::Object(obj) => Some(obj),
        serde_json::Value::Array(arr) => match arr.into_iter().next()? {
            serde_json::Value::Object(obj) => Some(obj),
            _ => None,
        },
        _ => None,
    }
}

fn is_gemini_non_ban_429_json(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    if obj
        .get("cooldown_fast_fail")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return true;
    }
    for field in ["code", "upstream_code", "worker_code", "type"] {
        if is_gemini_non_ban_429_code(obj.get(field).and_then(serde_json::Value::as_str)) {
            return true;
        }
    }
    for field in ["message", "error", "upstream_reason"] {
        if let Some(s) = obj.get(field).and_then(serde_json::Value::as_str) {
            if is_gemini_individual_quota_text(s) || is_gemini_cooldown_phrase(s) {
                return true;
            }
        }
    }
    if let Some(err_obj) = obj.get("error").and_then(serde_json::Value::as_object) {
        if err_obj
            .get("cooldown_fast_fail")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return true;
        }
        for field in ["code", "upstream_code", "worker_code", "type"] {
            if is_gemini_non_ban_429_code(err_obj.get(field).and_then(serde_json::Value::as_str)) {
                return true;
            }
        }
        for field in ["message", "error", "upstream_reason"] {
            if let Some(msg) = err_obj.get(field).and_then(serde_json::Value::as_str) {
                if is_gemini_individual_quota_text(msg) || is_gemini_cooldown_phrase(msg) {
                    return true;
                }
            }
        }
    }
    false
}

/// True when a Gemini 429 error text reflects a local worker cooldown fast-fail,
/// an exempt local/worker JSON error code (`cooldown_fast_fail`, pool/queue codes),
/// or account-level `Individual quota reached` rather than a request-level Google 429.
pub fn is_gemini_non_ban_429_text(error_text: &str) -> bool {
    if error_text.is_empty() {
        return false;
    }
    if let Some(obj) = parse_gemini_429_json_object(error_text) {
        return is_gemini_non_ban_429_json(&obj);
    }
    if is_gemini_individual_quota_text(error_text) || is_gemini_cooldown_phrase(error_text) {
        return true;
    }
    let trimmed = error_text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        static FLAG_RE: OnceLock<regex::Regex> = OnceLock::new();
        let flag_re = FLAG_RE
            .get_or_init(|| regex::Regex::new(r#"(?i)"cooldown_fast_fail"\s*:\s*true"#).unwrap());
        return flag_re.is_match(error_text);
    }
    false
}

pub fn is_gemini_non_ban_429_code(error_code: Option<&str>) -> bool {
    error_code.is_some_and(|code| {
        matches!(
            code.trim().to_ascii_lowercase().as_str(),
            "cooldown_fast_fail"
                | "gemini_pool_overloaded"
                | "gemini_no_account"
                | "pool_exhausted"
                | "pool_overloaded"
                | "session_queue_timeout"
        )
    })
}

/// True when a Gemini upstream 429 is eligible for immediate stop-loss + 10m session ban
/// (`isGeminiUpstream429` parity including cooldown fast-fail, local pool/queue codes,
/// and `Individual quota reached` exemptions).
pub fn is_gemini_ban_eligible_429(
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> bool {
    !is_gemini_non_ban_429_code(error_code)
        && is_gemini_upstream_429(http_status, error_code)
        && !is_gemini_non_ban_429_text(error_text)
}

/// Same as [`is_gemini_ban_eligible_429`] for an already JSON-decoded error `message`
/// (e.g. SSE frames parsed by `GeminiUpstreamEventDecoder`), so a literal JSON string
/// echoed inside `error.message` cannot be re-parsed as an envelope exemption.
pub fn is_gemini_ban_eligible_429_message(
    http_status: u16,
    error_code: Option<&str>,
    error_message: &str,
) -> bool {
    !is_gemini_non_ban_429_code(error_code)
        && is_gemini_upstream_429(http_status, error_code)
        && !is_gemini_individual_quota_text(error_message)
        && !is_gemini_cooldown_phrase(error_message)
}

/// True when a Gemini upstream 429 carries `Resource has been exhausted` / `RESOURCE_EXHAUSTED`
/// (`isGeminiResourceExhausted429` parity in `refusal-guard.mjs`).
pub fn is_gemini_resource_exhausted_429(
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> bool {
    if !is_gemini_ban_eligible_429(http_status, error_code, error_text) {
        return false;
    }
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)resource\s+has\s+been\s+exhausted|\bresource_exhausted\b").unwrap()
    });
    if error_code.is_some_and(|c| re.is_match(c)) {
        return true;
    }
    if let Some(obj) = parse_gemini_429_json_object(error_text) {
        let top_match = ["code", "status", "error", "message", "upstream_reason"]
            .into_iter()
            .filter_map(|f| obj.get(f).and_then(serde_json::Value::as_str))
            .any(|s| re.is_match(s));
        if top_match {
            return true;
        }
        if let Some(err_obj) = obj.get("error").and_then(serde_json::Value::as_object) {
            return ["code", "status", "error", "message", "upstream_reason"]
                .into_iter()
                .filter_map(|f| err_obj.get(f).and_then(serde_json::Value::as_str))
                .any(|s| re.is_match(s));
        }
        return false;
    }
    re.is_match(error_text)
}

/// Sub-classification of a Gemini `RESOURCE_EXHAUSTED` 429 (`geminiResourceExhausted429Flavour`
/// parity in `src/lib/core/refusal-guard.mjs`, #4054).
///
/// Used strictly for observability / `usage_logs.error_details`; ban enforcement stays identical
/// across flavours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gemini429Flavour {
    Quota,
    Content,
    Unknown,
}

impl Gemini429Flavour {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Quota => "quota",
            Self::Content => "content",
            Self::Unknown => "unknown",
        }
    }
}

/// Log-only flavour breakdown of a Gemini `RESOURCE_EXHAUSTED` 429 (`gemini429FlavourDetails`
/// parity in `src/lib/protocol/intercept-gate.mjs`, #4054).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gemini429FlavourDetails {
    pub kind: Gemini429Flavour,
    pub upstream_status_text: Option<String>,
    pub upstream_message: Option<String>,
}

const GEMINI_429_UPSTREAM_MESSAGE_MAX: usize = 300;
const GEMINI_QUOTA_DETAIL_KEYS: &[&str] = &[
    "quotaMetric",
    "quota_metric",
    "quotaId",
    "quota_id",
    "quotaValue",
    "quota_value",
    "quotaResetDelay",
    "quotaResetTimeStamp",
    "retryDelay",
    "retry_delay",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gemini429DetailKind {
    Quota,
    Neutral,
    Unknown,
}

fn collect_gemini_429_error_details(
    body_obj: &serde_json::Map<String, serde_json::Value>,
) -> Vec<&serde_json::Map<String, serde_json::Value>> {
    let mut out = Vec::new();
    let error_details = body_obj
        .get("error")
        .and_then(serde_json::Value::as_object)
        .and_then(|err| err.get("details"))
        .and_then(serde_json::Value::as_array);
    let top_details = body_obj
        .get("details")
        .and_then(serde_json::Value::as_array);
    for candidate in [error_details, top_details].into_iter().flatten() {
        for item in candidate {
            if let Some(obj) = item.as_object() {
                out.push(obj);
            }
        }
    }
    out
}

fn gemini_429_detail_kind(
    item: &serde_json::Map<String, serde_json::Value>,
) -> Gemini429DetailKind {
    static QUOTA_TYPE_RE: OnceLock<regex::Regex> = OnceLock::new();
    let quota_type_re = QUOTA_TYPE_RE
        .get_or_init(|| regex::Regex::new(r"(?i)\b(quotafailure|retryinfo)\b").unwrap());
    static NEUTRAL_TYPE_RE: OnceLock<regex::Regex> = OnceLock::new();
    let neutral_type_re = NEUTRAL_TYPE_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\b(errorinfo|help|localizedmessage|debuginfo|badrequest)\b")
            .unwrap()
    });

    let type_str = item
        .get("@type")
        .filter(|v| !v.is_null())
        .or_else(|| item.get("type").filter(|v| !v.is_null()))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if quota_type_re.is_match(type_str) {
        return Gemini429DetailKind::Quota;
    }

    let metadata = item.get("metadata").and_then(serde_json::Value::as_object);
    for key in GEMINI_QUOTA_DETAIL_KEYS {
        if item.get(*key).is_some_and(|v| !v.is_null())
            || metadata.is_some_and(|m| m.get(*key).is_some_and(|v| !v.is_null()))
        {
            return Gemini429DetailKind::Quota;
        }
    }

    if let Some(violations) = item.get("violations").and_then(serde_json::Value::as_array) {
        for violation in violations {
            let Some(v_obj) = violation.as_object() else {
                continue;
            };
            if GEMINI_QUOTA_DETAIL_KEYS
                .iter()
                .any(|key| v_obj.get(*key).is_some_and(|v| !v.is_null()))
            {
                return Gemini429DetailKind::Quota;
            }
        }
    }

    if !type_str.is_empty() && neutral_type_re.is_match(type_str) {
        Gemini429DetailKind::Neutral
    } else {
        Gemini429DetailKind::Unknown
    }
}

/// Which flavour of `RESOURCE_EXHAUSTED` a Gemini 429 is, for logging only (#4054).
///
/// Returns `None` when the response is not a ban-eligible `RESOURCE_EXHAUSTED` 429.
pub fn gemini_resource_exhausted_429_flavour(
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> Option<Gemini429Flavour> {
    if !is_gemini_resource_exhausted_429(http_status, error_code, error_text) {
        return None;
    }
    let Some(body_obj) = parse_gemini_429_json_object(error_text) else {
        return Some(Gemini429Flavour::Content);
    };
    let details = collect_gemini_429_error_details(&body_obj);
    if details.is_empty() {
        return Some(Gemini429Flavour::Content);
    }
    let mut saw_quota = false;
    let mut saw_unknown = false;
    for item in details {
        match gemini_429_detail_kind(item) {
            Gemini429DetailKind::Quota => saw_quota = true,
            Gemini429DetailKind::Unknown => saw_unknown = true,
            Gemini429DetailKind::Neutral => {}
        }
    }
    if saw_quota {
        Some(Gemini429Flavour::Quota)
    } else if saw_unknown {
        Some(Gemini429Flavour::Unknown)
    } else {
        Some(Gemini429Flavour::Content)
    }
}

/// Extracts `gemini_429_kind`, `gemini_429_upstream_status_text`, and bounded
/// `gemini_429_upstream_message` for `usage_logs.error_details` (#4054).
pub fn gemini_429_flavour_details(
    http_status: u16,
    error_code: Option<&str>,
    error_text: &str,
) -> Option<Gemini429FlavourDetails> {
    let kind = gemini_resource_exhausted_429_flavour(http_status, error_code, error_text)?;
    let body_obj = parse_gemini_429_json_object(error_text);
    let error_obj = body_obj
        .as_ref()
        .and_then(|obj| obj.get("error"))
        .and_then(serde_json::Value::as_object);
    let upstream_status_text = error_obj
        .and_then(|err| err.get("status"))
        .filter(|v| !v.is_null())
        .or_else(|| {
            body_obj
                .as_ref()
                .and_then(|obj| obj.get("status"))
                .filter(|v| !v.is_null())
        })
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let upstream_message = error_obj
        .and_then(|err| err.get("message"))
        .filter(|v| !v.is_null())
        .or_else(|| {
            body_obj
                .as_ref()
                .and_then(|obj| obj.get("message"))
                .filter(|v| !v.is_null())
        })
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(GEMINI_429_UPSTREAM_MESSAGE_MAX).collect());
    Some(Gemini429FlavourDetails {
        kind,
        upstream_status_text,
        upstream_message,
    })
}

fn ban_enforced(
    ban: &BanRecord,
    refusal_enabled: bool,
    session_block_enabled: bool,
    gemini_429_block_enabled: bool,
    device_block_enabled: bool,
    is_gemini_scope: bool,
) -> bool {
    if is_gemini_429_reason(&ban.reason) {
        if !is_gemini_scope || ban.scope != "session" {
            return false;
        }
        return session_block_enabled && gemini_429_block_enabled;
    }
    if ban.scope == "session" && !session_block_enabled {
        return false;
    }
    let always_enforced = ban.reason.starts_with("jev:")
        || ban.reason.starts_with("upstream_400")
        || ban.reason.starts_with("gemini_upstream_unsupported")
        || ban.reason == "distill:thinking_leak";
    if always_enforced {
        return true;
    }
    if ban.scope == "session" {
        return session_block_enabled;
    }
    refusal_enabled
        && (device_block_enabled
            || ban.reason.ends_with(":nsfw")
            || ban.reason == "hard_regex:jailbreak")
}

fn ban_cache_key(
    principal: &RiskPrincipal,
    refusal_enabled: bool,
    session_block_enabled: bool,
    gemini_429_block_enabled: bool,
    device_block_enabled: bool,
    is_gemini_scope: bool,
) -> String {
    format!(
        "{}:{}:{}:{}:{}|{}|{}|{}|{}",
        u8::from(refusal_enabled),
        u8::from(session_block_enabled),
        u8::from(gemini_429_block_enabled),
        u8::from(device_block_enabled),
        u8::from(is_gemini_scope),
        principal.owner_id.as_deref().unwrap_or(""),
        principal.api_key_id.as_deref().unwrap_or(""),
        principal.session_id.as_deref().unwrap_or(""),
        principal.device_id.as_deref().unwrap_or(""),
    )
}

/// JEV confidence floor matching `JEV_BAN_CONFIDENCE_FLOOR` in `src/lib/protocol/intercept-gate.mjs:677`.
/// Non-NSFW JEV blocks with score `>= 0.25` (when `block_if_below != false`) reject only the single
/// request without escalating device/session bans.
pub const JEV_BAN_CONFIDENCE_FLOOR: f64 = 0.25;

fn should_escalate_jev_ban(verdict: &JevClassification, jev_config: &serde_json::Value) -> bool {
    if verdict.action != JevAction::Block || verdict.unavailable {
        return false;
    }
    if jev_config.get("block_if_below").and_then(|v| v.as_bool()) == Some(false) {
        return true;
    }
    if verdict.category.eq_ignore_ascii_case("nsfw") {
        return true;
    }
    match verdict.score {
        Some(s) if s.is_finite() && (0.0..=1.0).contains(&s) => s < JEV_BAN_CONFIDENCE_FLOOR,
        _ => true,
    }
}

fn pool_exists_in_routing_raw(routing_raw: Option<&serde_json::Value>, pool_id: &str) -> bool {
    let Some(pools) = routing_raw.and_then(|r| r.get("pools")) else {
        return true;
    };
    match pools {
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return true;
            }
            arr.iter().any(|p| {
                let id_match = p.get("id").and_then(|v| v.as_str()) == Some(pool_id)
                    || p.get("slug").and_then(|v| v.as_str()) == Some(pool_id);
                let enabled = p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                id_match && enabled
            })
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return true;
            }
            map.get(pool_id)
                .is_some_and(|p| p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true))
        }
        _ => true,
    }
}

fn resolve_downgrade_targets(
    input: &PreDispatchInput<'_>,
    risk_audit: Option<&serde_json::Value>,
    routing_raw: Option<&serde_json::Value>,
) -> (
    Option<TrustedDowngradePoolId>,
    Option<CompactString>,
    f64,
    f64,
) {
    let downgrade_pool = risk_audit
        .and_then(|v| v.get("downgrade_pool"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|pid| pool_exists_in_routing_raw(routing_raw, pid))
        .map(|pid| TrustedDowngradePoolId::new(PoolId::from(pid)));

    let downgrade_model = risk_audit
        .and_then(|v| v.get("downgrade_model"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|dm| same_platform_model(&input.model, dm, &input.protocol))
        .filter(|dm| key_allows_model(input.api_key, dm))
        .map(CompactString::from);

    let route_margin = risk_audit
        .and_then(|v| v.get("route_margin"))
        .and_then(|v| v.as_f64())
        .filter(|m| m.is_finite() && (0.0..=1.0).contains(m))
        .unwrap_or(DEFAULT_ROUTE_MARGIN);

    let model_margin = risk_audit
        .and_then(|v| v.get("model_margin"))
        .and_then(|v| v.as_f64())
        .filter(|m| m.is_finite() && (0.0..=1.0).contains(m))
        .unwrap_or(DEFAULT_MODEL_MARGIN);

    (downgrade_pool, downgrade_model, route_margin, model_margin)
}

fn truncate_utf8_bytes_safe(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn push_system_text_if_custom(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.starts_with("x-anthropic-billing-header:")
        || trimmed == "You are Claude Code, Anthropic's official CLI for Claude."
        || trimmed
            == "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
    {
        return;
    }
    out.push(trimmed.to_owned());
}

fn collect_system_value_texts(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => push_system_text_if_custom(out, s),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_system_value_texts(item, out);
            }
        }
        serde_json::Value::Object(obj) => {
            if let Some(t) = obj.get("text").and_then(serde_json::Value::as_str) {
                push_system_text_if_custom(out, t);
            } else if let Some(c) = obj.get("content") {
                collect_system_value_texts(c, out);
            } else if let Some(parts) = obj.get("parts") {
                collect_system_value_texts(parts, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn extract_custom_system_texts_from_json(
    inbound_json: &serde_json::Value,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(root) = inbound_json.as_object() else {
        return out;
    };
    let source = root
        .get("request")
        .and_then(serde_json::Value::as_object)
        .unwrap_or(root);

    for key in [
        "system",
        "instructions",
        "systemInstruction",
        "system_instruction",
    ] {
        if let Some(val) = source.get(key) {
            collect_system_value_texts(val, &mut out);
        }
    }
    for list_key in ["messages", "input", "contents"] {
        if let Some(items) = source.get(list_key).and_then(serde_json::Value::as_array) {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let role = obj
                    .get("role")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(role.as_str(), "system" | "developer") {
                    collect_system_value_texts(item, &mut out);
                }
            }
        }
    }
    out
}

/// Build the bounded (<= 256 KiB, char-boundary truncated) full-request text scanned by Tier-2
/// hard rules (full user/attachment content + custom `system` prompts across all 4 protocols).
///
/// NOTE: Tier-3 JEV MUST NOT call this helper; Tier-3 JEV strictly reads pure user+attachment
/// text capped at 8,000 tokens without system prompts.
fn extract_tier2_hard_rules_text(
    input: &PreDispatchInput<'_>,
    body_ctx: Option<&PreDispatchBodyContext<'_>>,
) -> String {
    let Some(ctx) = body_ctx else {
        return truncate_utf8_bytes_safe(&input.messages_tail_text, TIER2_HARD_RULES_MAX_BYTES)
            .to_owned();
    };
    if ctx.inbound_json.is_none() && ctx.normalized_flat.is_none() {
        return truncate_utf8_bytes_safe(&input.messages_tail_text, TIER2_HARD_RULES_MAX_BYTES)
            .to_owned();
    }

    let mut sections: Vec<String> = Vec::new();
    if let Some(inbound) = ctx.inbound_json {
        sections.extend(extract_custom_system_texts_from_json(inbound));
    } else if let Some(flat) = ctx.normalized_flat {
        for dir in &flat.directives {
            let trimmed = dir.text.trim();
            if !trimmed.is_empty() {
                push_system_text_if_custom(&mut sections, trimmed);
            }
        }
    }

    let user_and_attach =
        extract_jev_user_and_attachment_text(ctx.inbound_json, ctx.normalized_flat, false, false);
    if !user_and_attach.trim().is_empty() {
        sections.push(user_and_attach);
    }

    if sections.is_empty() {
        return truncate_utf8_bytes_safe(&input.messages_tail_text, TIER2_HARD_RULES_MAX_BYTES)
            .to_owned();
    }
    let mut joined = if sections.len() == 1 {
        sections.remove(0)
    } else {
        sections.join("\n\n")
    };
    joined.truncate(truncate_utf8_bytes_safe(&joined, TIER2_HARD_RULES_MAX_BYTES).len());
    joined
}

fn resolve_jev_borderline_downgrade(
    input: &PreDispatchInput<'_>,
    risk_audit: Option<&serde_json::Value>,
    routing_raw: Option<&serde_json::Value>,
    margin: Option<f64>,
) -> Option<PreDispatchDecision> {
    let margin = margin.filter(|m| m.is_finite())?;
    let (downgrade_pool, downgrade_model, route_margin, model_margin) =
        resolve_downgrade_targets(input, risk_audit, routing_raw);
    let hit_model = margin <= model_margin + f64::EPSILON && downgrade_model.is_some();
    let hit_pool = margin <= route_margin + f64::EPSILON && downgrade_pool.is_some();
    if !hit_model && !hit_pool {
        return None;
    }
    let reason = match (hit_pool, hit_model) {
        (true, true) => CompactString::const_new("jev:pool+model"),
        (false, true) => CompactString::const_new("jev:model"),
        (true, false) => CompactString::const_new("jev:pool"),
        (false, false) => unreachable!(),
    };
    Some(PreDispatchDecision::Downgrade {
        pool_id: if hit_pool { downgrade_pool } else { None },
        model: if hit_model { downgrade_model } else { None },
        reason,
    })
}

fn resolve_jev_downgrade_only_decision(
    input: &PreDispatchInput<'_>,
    risk_audit: Option<&serde_json::Value>,
    routing_raw: Option<&serde_json::Value>,
    category: &str,
) -> Option<PreDispatchDecision> {
    let (downgrade_pool, downgrade_model, _, _) =
        resolve_downgrade_targets(input, risk_audit, routing_raw);
    if downgrade_pool.is_none() && downgrade_model.is_none() {
        return None;
    }
    Some(PreDispatchDecision::Downgrade {
        pool_id: downgrade_pool,
        model: downgrade_model,
        reason: CompactString::new(format!("jev:{category}")),
    })
}

impl UnifiedPreDispatchGate {
    /// Model allowlist and blocked third-party clients.
    fn admission_block(
        &self,
        input: &PreDispatchInput<'_>,
        settings: &BTreeMap<String, serde_json::Value>,
    ) -> Option<PreDispatchDecision> {
        if !key_allows_model(input.api_key, &input.model) {
            let model_name = input.model.trim();
            let message = if model_name.is_empty() {
                "此密钥只能调用指定模型，请求必须写明 model".to_owned()
            } else {
                format!("此密钥不允许使用模型 {model_name}")
            };
            return Some(PreDispatchDecision::Block {
                http_status: 400,
                code: CompactString::const_new("api_key_model_not_allowed"),
                message,
            });
        }

        if let Some(client) = detect_blocked_client(
            &input.model,
            &input.protocol,
            &input.headers,
            &input.messages_tail_text,
            settings,
        ) {
            return Some(PreDispatchDecision::Block {
                http_status: 403,
                code: CompactString::const_new("client_blocked"),
                message: format!("当前不支持 {} 客户端调用 Claude 模型。", client.label),
            });
        }
        None
    }

    /// `x-vm2-review-force` (HMAC-SHA256 with the raw managed API key) may only strip
    /// `bypass_trusted` / the bypassed key to tighten review, never grant trust.
    fn trusted_profile(input: &PreDispatchInput<'_>) -> (JevProfile, bool) {
        // Security invariant: `jev_profile` comes ONLY from trusted server-side pool/key state,
        // NEVER from client `input.headers`.
        let is_master_key =
            input.api_key.role.eq_ignore_ascii_case("master") || input.api_key.id == "__master__";
        let profile = JevProfile::from_trusted_input(input);
        let review_forced = !is_master_key
            && !input.api_key.id.is_empty()
            && vm2_admission::review_force::review_forced_from_map(
                &input.headers,
                input.request_id.as_str(),
            );
        if review_forced && profile == JevProfile::BypassTrusted {
            (JevProfile::Enforce, true)
        } else {
            (profile, review_forced)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_inner(
        &self,
        input: &PreDispatchInput<'_>,
        body_ctx: Option<&PreDispatchBodyContext<'_>>,
        labels_out: &mut Option<BlockLabels>,
        intercept_out: &mut Option<String>,
        block_details_out: &mut Option<serde_json::Value>,
        out_concurrency_guard: &mut Option<PreflightConcurrencyGuard>,
        refusal_kind_out: &mut Option<&'static str>,
    ) -> Result<PreDispatchDecision, RiskError> {
        tracing::debug!(target: "gateway_dispatch::risk_start", request_id = %input.request_id);
        let refusal_guard_message = match input.protocol.as_str() {
            _ if is_openai_platform_model(&input.model) => OPENAI_REFUSAL_GUARD_MESSAGE,
            "anthropic" | "anthropic.messages" => REFUSAL_GUARD_MESSAGE,
            protocol if protocol.starts_with("openai") => OPENAI_REFUSAL_GUARD_MESSAGE,
            _ => UPSTREAM_REFUSAL_GUARD_MESSAGE,
        };
        let snapshot = self.store.refusal_policy_snapshot();
        self.maybe_refresh_auto_backfill(snapshot.loaded_at_ms);
        let now_ms = Utc::now().timestamp_millis();
        let now_u64 = now_ms.max(0) as u64;
        let risk_audit = snapshot.settings.get("risk_audit_policy");
        let hard_policy = HardRulesPolicy::from_settings(&snapshot.settings);
        let is_master_key =
            input.api_key.role.eq_ignore_ascii_case("master") || input.api_key.id == "__master__";
        let panel_diagnostics = body_ctx.is_some_and(|c| c.panel_diagnostics);
        let routing_raw = body_ctx.and_then(|c| c.routing_raw);

        let is_anthropic = crate::rules::is_anthropic_model(&input.model, &input.protocol);
        if !is_anthropic {
            if let Some(denied) = self.admission_block(input, &snapshot.settings) {
                return Ok(denied);
            }
            match self.applicability(input, panel_diagnostics) {
                RiskApplicability::Trusted => {
                    *intercept_out = Some(pass_intercept_json("trusted_pool"));
                    return Ok(PreDispatchDecision::Allow);
                }
                RiskApplicability::OutOfScope => {
                    *intercept_out = Some(pass_intercept_json("scope"));
                    return Ok(PreDispatchDecision::Allow);
                }
                RiskApplicability::InScope => {}
            }
        }

        // Keep identity and duplicate protection tied to the complete request.
        // Every content check, including fallback text and the OpenAI bridge,
        // must see the same bounded view. `refusal_text` stays: it is the whole
        // user text or nothing, at most 8 KiB, and matches what was fingerprinted.
        let original_input = input;
        let original_body = body_ctx.and_then(|c| c.inbound_json);
        let prefix = body_ctx.and_then(|ctx| {
            if ctx
                .raw_body
                .is_some_and(|raw| raw.len() < review_prefix::LIMIT)
            {
                return None;
            }
            review_prefix::limited(ctx.inbound_json?)
        });
        let review_ctx = prefix
            .as_ref()
            .zip(body_ctx)
            .map(|(body, ctx)| PreDispatchBodyContext {
                inbound_json: Some(body),
                normalized_flat: None,
                ..*ctx
            });
        let review_input = prefix.as_ref().map(|body| PreDispatchInput {
            messages_tail_text: refusal_user_text(body).unwrap_or_default(),
            ..input.clone()
        });
        let input = review_input.as_ref().unwrap_or(input);
        let body_ctx = review_ctx.as_ref().or(body_ctx);
        tracing::debug!(target: "gateway_dispatch::review_prefix", request_id = %input.request_id, clipped = prefix.is_some());
        if is_anthropic {
            if let Some(denied) = self.admission_block(input, &snapshot.settings) {
                return Ok(denied);
            }
            match self.applicability(input, panel_diagnostics) {
                RiskApplicability::Trusted => {
                    *intercept_out = Some(pass_intercept_json("trusted_pool"));
                    return Ok(PreDispatchDecision::Allow);
                }
                RiskApplicability::OutOfScope => {
                    *intercept_out = Some(pass_intercept_json("scope"));
                    return Ok(PreDispatchDecision::Allow);
                }
                RiskApplicability::InScope => {}
            }
        }

        // =========================================================================
        // Tier 1 (Highest Priority): `refusal_guard`
        //   1.1 Device/Session bans (4-tier 10m/30m/1d/permanent + Gemini 429)
        //   1.2 Refusal guards exact fingerprint & MinHash similarity match
        //   1.3 `replay400` exact resend check
        // =========================================================================
        let refusal_enabled = setting_flag(&snapshot.settings, "refusal_guard_enabled", true);
        let session_block_enabled =
            setting_flag(&snapshot.settings, "refusal_session_block_enabled", true);
        let gemini_429_block_enabled = setting_flag(
            &snapshot.settings,
            "refusal_gemini_429_block_enabled",
            false,
        );
        let device_block_enabled =
            setting_flag(&snapshot.settings, "refusal_device_block_enabled", true);

        let copy_policy = parse_risk_copy_policy(&snapshot.settings);
        let session_block_ttl_ms = copy_policy.session_block_minutes * 60_000;
        let is_gemini_scope = is_gemini_scope_model(&input.model)
            || input
                .api_key
                .tier_policy
                .as_ref()
                .and_then(|tp| tp.get("group_type"))
                .and_then(|v| v.as_str())
                .is_some_and(|g| g.trim().eq_ignore_ascii_case("gemini"));
        let principal = build_risk_principal(original_input);

        // Tier 1.0: Stop client retry loops carrying Anthropic's safety-classifier pollution
        // reminder in the tail turns. Session-scoped local 400 + short session cooldown
        // (never bans device_id).
        if refusal_enabled
            && !is_master_key
            && !input.is_auto_mode_classifier
            && detect_safety_classifier_pollution(original_body)
        {
            if session_block_enabled {
                if let Some(sid) = principal
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Ok(Some(_)) = self
                        .store
                        .record_session_ban(
                            &principal,
                            sid,
                            &input.request_id,
                            "refusal:safety_classifier_loop",
                            session_block_ttl_ms,
                            now_u64,
                        )
                        .await
                    {
                        if let Ok(mut g) = self.ban_cache.write() {
                            g.clear();
                        }
                    }
                }
            }
            *refusal_kind_out = Some("session");
            *intercept_out = Some(
                serde_json::json!({
                    "kind": "block",
                    "by": "refusal",
                    "keyword": "safety_classifier_loop",
                    "rule": "safety_classifier_pollution"
                })
                .to_string(),
            );
            return Ok(PreDispatchDecision::Block {
                http_status: 400,
                code: CompactString::const_new("refusal_guard"),
                message:
                    "当前会话已触发上游安全分类器中止，请开启新会话并修改内容，勿在原会话继续重试。"
                        .to_owned(),
            });
        }

        if is_gemini_scope && session_block_enabled && gemini_429_block_enabled {
            if let Some(gem_ban) = self.lookup_gemini_429_session_ban(&principal, now_ms) {
                *refusal_kind_out = Some("session");
                let exp = format_expires_iso(gem_ban.expires_at_ms);
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": "session",
                    "ban_scope": gem_ban.scope.as_str(),
                    "ban_key": gem_ban.key.as_str(),
                    "ban_reason": gem_ban.reason.as_str(),
                    "expires_at": (!exp.is_empty()).then_some(exp),
                }));
                return Ok(PreDispatchDecision::Block {
                    http_status: 400,
                    code: CompactString::const_new("gemini_429_stop_loss"),
                    message: gemini_429_block_message(copy_policy.session_block_minutes),
                });
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_identity", request_id = %input.request_id);
        let has_identity = principal.session_id.is_some()
            || principal.device_id.is_some()
            || principal.api_key_id.is_some();
        if has_identity {
            let cache_key = ban_cache_key(
                &principal,
                refusal_enabled,
                session_block_enabled,
                gemini_429_block_enabled,
                device_block_enabled,
                is_gemini_scope,
            );
            let cached = self
                .ban_cache
                .read()
                .ok()
                .and_then(|g| g.get(&cache_key, now_ms));
            let is_active_enforced = |b: &BanRecord| -> bool {
                b.expires_at_ms.is_none_or(|exp| (exp as i64) > now_ms)
                    && ban_enforced(
                        b,
                        refusal_enabled,
                        session_block_enabled,
                        gemini_429_block_enabled,
                        device_block_enabled,
                        is_gemini_scope,
                    )
            };
            tracing::debug!(target: "gateway_dispatch::risk_lookup", request_id = %input.request_id);
            let ban = match cached {
                Some(hit) => hit,
                None => {
                    tracing::debug!(target: "gateway_dispatch::risk_ban_miss", request_id = %input.request_id);
                    let mut fetched = self.store.find_device_or_session_ban(&principal).await?;
                    if let Some(ref candidate) = fetched {
                        if !is_active_enforced(candidate)
                            && principal.session_id.is_some()
                            && principal.device_id.is_some()
                        {
                            if candidate.scope == "session" {
                                let mut dev_only = principal.clone();
                                dev_only.session_id = None;
                                if let Some(alt) =
                                    self.store.find_device_or_session_ban(&dev_only).await?
                                {
                                    if is_active_enforced(&alt) {
                                        fetched = Some(alt);
                                    }
                                }
                            } else if candidate.scope == "device" {
                                let mut sess_only = principal.clone();
                                sess_only.device_id = None;
                                if let Some(alt) =
                                    self.store.find_device_or_session_ban(&sess_only).await?
                                {
                                    if is_active_enforced(&alt) {
                                        fetched = Some(alt);
                                    }
                                }
                            }
                        }
                    }
                    tracing::debug!(target: "gateway_dispatch::risk_publish", request_id = %input.request_id);
                    if let Ok(mut g) = self.ban_cache.write() {
                        g.insert(cache_key, fetched.clone(), now_ms);
                    }
                    fetched
                }
            };
            if let Some(ban) = ban {
                let not_expired = ban.expires_at_ms.is_none_or(|exp| (exp as i64) > now_ms);
                if not_expired
                    && ban_enforced(
                        &ban,
                        refusal_enabled,
                        session_block_enabled,
                        gemini_429_block_enabled,
                        device_block_enabled,
                        is_gemini_scope,
                    )
                {
                    let status = if (400..=599).contains(&ban.http_status) {
                        ban.http_status
                    } else {
                        400
                    };
                    let msg = if ban.scope == "session" {
                        if ban.reason.starts_with("jev:")
                            && !copy_policy.commercial_400_notice_enabled
                        {
                            "此会话已封禁，请开启新会话。".to_owned()
                        } else {
                            let message = resolve_session_block_copy(
                                &ban.reason,
                                ban.expires_at_ms,
                                &copy_policy,
                                true,
                                false,
                            );
                            refusal_copy_for_protocol(message, &input.protocol, &input.model)
                        }
                    } else if copy_policy.commercial_400_notice_enabled
                        && (ban.reason.starts_with("upstream:")
                            || ban.reason.starts_with("upstream_400:")
                            || ban.reason == "upstream_refusal"
                            || ban.reason == "refusal")
                    {
                        let message = resolve_session_block_copy(
                            &ban.reason,
                            ban.expires_at_ms,
                            &copy_policy,
                            false,
                            true,
                        );
                        refusal_copy_for_protocol(message, &input.protocol, &input.model)
                    } else if ban.reason.is_empty() {
                        format!("{refusal_guard_message} 该设备此前已被封禁。")
                    } else {
                        format!(
                            "{refusal_guard_message} 该设备此前已被封禁（{}）。",
                            ban.reason
                        )
                    };
                    *refusal_kind_out = Some(if ban.scope == "session" {
                        "session"
                    } else {
                        "device"
                    });
                    let block_code = if is_gemini_429_reason(&ban.reason) {
                        CompactString::const_new("gemini_429_stop_loss")
                    } else if ban.scope == "session"
                        && ban.reason.starts_with(UPSTREAM_400_SESSION_REASON)
                    {
                        CompactString::const_new("client_protocol_400_guard")
                    } else {
                        CompactString::const_new("refusal_guard")
                    };
                    let msg = if msg.trim().is_empty() {
                        format!("{refusal_guard_message} 该会话或设备已被封禁。")
                    } else {
                        msg
                    };
                    let exp = format_expires_iso(ban.expires_at_ms);
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": ban.scope.as_str(),
                        "ban_scope": ban.scope.as_str(),
                        "ban_key": ban.key.as_str(),
                        "ban_reason": ban.reason.as_str(),
                        "expires_at": (!exp.is_empty()).then_some(exp),
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: status,
                        code: block_code,
                        message: msg,
                    });
                }
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_refusal", request_id = %input.request_id);
        let prepared_review = self.vm2_engine.as_ref().map(|vm2| {
            let review = PreparedReview::new(
                &input.protocol,
                &input.model,
                &input.headers,
                input.api_key.trusts_inbound_device_id(),
                &input.messages_tail_text,
                body_ctx,
            );
            (vm2, review)
        });
        if let Some((vm2, review)) = &prepared_review {
            if let Some(decision) = vm2.check_prepared_refusal(
                input.request_id.as_str(),
                input.is_auto_mode_classifier,
                review,
            ) {
                let (http_status, code, message) = Vm2RiskEngine::extract_block_parts(&decision);
                *refusal_kind_out = engine_refusal_kind(&decision);
                let reason = decision
                    .reason
                    .as_deref()
                    .map(vm2_jscompat::string::lossy)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| code.to_string());
                let final_state = decision
                    .final_state
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(code.as_str());
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": final_state,
                    "ban_scope": if final_state == "refusal_device" { "device" } else { "prompt" },
                    "ban_reason": reason,
                    "ban_key": principal.device_id.as_deref().or(principal.session_id.as_deref()),
                }));
                return Ok(PreDispatchDecision::Block {
                    http_status,
                    code,
                    message,
                });
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_snapshot", request_id = %input.request_id);
        // Tier 1.2b: Opt-in upstream-400 auto-similarity corpus (default OFF, default 95%)
        // + snapshot refusal_guards (boilerplate-stripped user prompt content).
        if refusal_enabled && !input.is_auto_mode_classifier {
            let similarity_enabled =
                setting_flag(&snapshot.settings, "refusal_similarity_enabled", true);
            let official_400_opt_in = upstream_400_similarity_opt_in(&snapshot.settings);
            let official_threshold = upstream_400_similarity_threshold(&snapshot.settings);
            let threshold = similarity_threshold(&snapshot.settings);
            let cleaned_user = match original_body {
                Some(body) => extract_cleaned_refusal_user_text(body),
                None => input
                    .refusal_text
                    .as_deref()
                    .map(clean_refusal_ask)
                    .filter(|s| !s.is_empty() && !crate::vm2_engine::is_low_signal_text(s)),
            };

            let skip_official_400_for_body = original_body.is_some_and(|body| {
                inbound_has_media_or_document_attachment(body)
                    || trailing_user_turn_is_tool_output_or_low_signal(body)
            });

            if official_400_opt_in
                && !skip_official_400_for_body
                && let Some(ref cleaned) = cleaned_user
            {
                let corpus_non_empty = self
                    .official_400_corpus
                    .read()
                    .is_ok_and(|corpus| !corpus.is_empty());
                let official_hit = if corpus_non_empty {
                    // Compute SHA-256, MinHash, and overlap 4-grams outside the sync `RwLock`.
                    Official400Corpus::prepare_query(&input.model, cleaned, similarity_enabled)
                        .and_then(|prepared| {
                            self.official_400_corpus.read().ok().and_then(|corpus| {
                                corpus.find_match_prepared(
                                    &prepared,
                                    similarity_enabled,
                                    official_threshold,
                                    now_ms,
                                )
                            })
                        })
                } else {
                    None
                };
                if let Some(matched) = official_hit {
                    let message = match &matched {
                        RefusalGuardMatch::Exact { fingerprint } => {
                            *block_details_out = Some(serde_json::json!({
                                "blocked_by": "official_400_exact",
                                "ban_scope": "prompt",
                                "ban_key": fingerprint,
                                "ban_reason": "official_400_corpus_exact",
                            }));
                            format!(
                                "{refusal_guard_message} 当前提示词命中默认 400 拦截库（完全一致）。"
                            )
                        }
                        RefusalGuardMatch::Similar { fingerprint, score } => {
                            let pct = (score * 100.0).round() as u32;
                            *block_details_out = Some(serde_json::json!({
                                "blocked_by": "official_400_similar",
                                "ban_scope": "prompt",
                                "ban_key": fingerprint,
                                "ban_reason": format!("official_400_corpus_similar:{pct}%"),
                                "similarity_pct": pct,
                            }));
                            format!(
                                "{refusal_guard_message} 当前提示词与默认 400 拦截库内容相似（相似度 {pct}%）。"
                            )
                        }
                    };
                    return Ok(PreDispatchDecision::Block {
                        http_status: 400,
                        code: CompactString::const_new("refusal_guard"),
                        message,
                    });
                }
            }

            if !snapshot.refusal_guards.is_empty()
                && let Some(cleaned_owned) = cleaned_user
            {
                let index = self.guard_index_for(snapshot.loaded_at_ms, &snapshot.refusal_guards);
                let model_owned = input.model.to_string();
                let legacy_raw_owned = input.refusal_text.clone();
                tracing::debug!(target: "gateway_dispatch::risk_snapshot_scan", request_id = %input.request_id);
                let guard_match = tokio::task::spawn_blocking(move || {
                    find_refusal_guard_match(
                        &index,
                        &model_owned,
                        &cleaned_owned,
                        similarity_enabled,
                        threshold,
                        now_ms,
                    )
                    .or_else(|| {
                        legacy_raw_owned
                            .as_deref()
                            .filter(|raw| *raw != cleaned_owned.as_str())
                            .and_then(|raw| {
                                find_refusal_guard_match(
                                    &index,
                                    &model_owned,
                                    raw,
                                    false,
                                    threshold,
                                    now_ms,
                                )
                            })
                    })
                })
                .await
                .map_err(|e| RiskError::Internal(format!("refusal guard join error: {e}")))?;

                if let Some(matched) = guard_match {
                    *refusal_kind_out = Some(match &matched {
                        RefusalGuardMatch::Exact { .. } => "exact",
                        RefusalGuardMatch::Similar { .. } => "similar",
                    });
                    let message = match &matched {
                        RefusalGuardMatch::Exact { fingerprint } => {
                            *block_details_out = Some(serde_json::json!({
                                "blocked_by": "exact",
                                "ban_scope": "prompt",
                                "ban_key": fingerprint,
                                "ban_reason": "refusal_guard_exact",
                            }));
                            format!("{refusal_guard_message} 当前提示词与曾被拒答的内容完全一致。")
                        }
                        RefusalGuardMatch::Similar { fingerprint, score } => {
                            let pct = (score * 100.0).round() as u32;
                            *block_details_out = Some(serde_json::json!({
                                "blocked_by": "similar",
                                "ban_scope": "prompt",
                                "ban_key": fingerprint,
                                "ban_reason": format!("refusal_guard_similar:{pct}%"),
                                "similarity_pct": pct,
                            }));
                            format!(
                                "{refusal_guard_message} 当前提示词与曾被拒答的内容相似（相似度 {pct}%）。"
                            )
                        }
                    };
                    return Ok(PreDispatchDecision::Block {
                        http_status: 400,
                        code: CompactString::const_new("refusal_guard"),
                        message,
                    });
                }
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_chunks", request_id = %input.request_id);
        // Check chunks once here for both runtimes. Only this layer has the authenticated
        // principal, and the fused engine repeats its own Tier 1 checks during run_gate.
        let account_platform = crate::vm2_engine::account_platform(input.account.as_deref());
        let principal_hash = principal_hash_hex(&gateway_store::canonical_principal_id(&principal));
        if refusal_enabled && !input.is_auto_mode_classifier {
            if let Some(chunk_match) = self.auto_backfill.evaluate_tier1_chunks(
                body_ctx.and_then(|c| c.inbound_json),
                body_ctx.and_then(|c| c.normalized_flat),
                &input.messages_tail_text,
                now_ms,
                &principal_hash,
                account_platform,
            ) {
                *refusal_kind_out = Some("chunk");
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": "chunk",
                    "ban_scope": "chunk",
                    "ban_reason": chunk_match.match_kind,
                }));
                return Ok(PreDispatchDecision::Block {
                    http_status: 400,
                    code: CompactString::const_new("refusal_guard"),
                    message: if self.vm2_engine.is_some() {
                        "当前提示词包含曾被拒答的攻击片段，请修改后再试。".to_owned()
                    } else {
                        format!(
                            "{refusal_guard_message} 当前提示词命中拒答攻击片段索引（{}）。",
                            chunk_match.match_kind
                        )
                    },
                });
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_replay", request_id = %input.request_id);
        // Tier 1.3: Exact-resend upstream 400 guard (`vm2-risk::replay400`)
        if let (Some(vm2), Some(ctx)) = (self.vm2_engine.as_ref(), body_ctx) {
            let upstream_400_on =
                setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true);
            if upstream_400_on && !is_master_key && !input.is_auto_mode_classifier {
                if let Some(raw_body) = ctx.raw_body {
                    if let Some((http_status, code, message)) = vm2.check_upstream_400_replay(
                        Some(input.api_key.id.as_str()),
                        input.protocol.as_str(),
                        ctx.path,
                        raw_body,
                    ) {
                        *block_details_out = Some(serde_json::json!({
                            "blocked_by": "replay400",
                            "ban_scope": "request",
                            "ban_reason": "upstream_400_replay",
                        }));
                        return Ok(PreDispatchDecision::Block {
                            http_status,
                            code,
                            message,
                        });
                    }
                }
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_hard", request_id = %input.request_id);
        // =========================================================================
        // Tier 2: 6 Preflight Hard Rules gated by `risk_audit_policy.hard_rules_enabled`
        // =========================================================================
        let (jev_profile, review_forced) = Self::trusted_profile(input);

        let mut local_conc_guard: Option<PreflightConcurrencyGuard> = None;

        if hard_policy.hard_rules_enabled && !input.is_auto_mode_classifier {
            let tier2_text = extract_tier2_hard_rules_text(input, body_ctx);
            tracing::debug!(target: "gateway_dispatch::tier2_text", request_id = %input.request_id);

            // ④a Cluster-scoped high-risk AI-lab / RE / distillation-eval pipeline RPM limit
            //    (opt-in default OFF, keyed by repeating session/template cluster without Device ID)
            if hard_policy.is_high_risk_rpm_active() {
                if let Some(hr_match) = detect_high_risk_pipeline_with_custom(
                    &input.model,
                    &input.protocol,
                    original_body,
                    &tier2_text,
                    body_ctx.is_some_and(|c| c.official_client),
                    &hard_policy.high_risk_rpm_patterns,
                    Some(&self.regex_cache),
                ) {
                    let cluster_key = crate::traffic_guard::derive_high_risk_cluster_key(
                        &principal,
                        original_body,
                        &tier2_text,
                    );
                    if let Err(rej) = self.traffic_guard.check_high_risk_rpm_at(
                        &principal,
                        hr_match.bucket.as_str(),
                        &cluster_key,
                        &hard_policy,
                        now_u64,
                    ) {
                        *block_details_out = Some(serde_json::json!({
                            "blocked_by": "high_risk_rpm_limit",
                            "ban_scope": "traffic",
                            "ban_reason": rej.code.as_str(),
                            "high_risk_bucket": hr_match.bucket.as_str(),
                            "high_risk_signal": hr_match.signal,
                            "high_risk_cluster": cluster_key,
                            "max_rpm": hard_policy.high_risk_max_rpm,
                            "window_sec": hard_policy.high_risk_rpm_window_sec,
                        }));
                        return Ok(PreDispatchDecision::Block {
                            http_status: rej.http_status,
                            code: rej.code,
                            message: rej.message,
                        });
                    }
                }
            }

            // ④ RPM 60s sliding window limit
            if let Err(rej) = self
                .traffic_guard
                .check_rpm_at(&principal, &hard_policy, now_u64)
            {
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": "rpm_limit",
                    "ban_scope": "traffic",
                    "ban_reason": rej.code.as_str(),
                    "max_rpm": hard_policy.max_rpm,
                }));
                return Ok(PreDispatchDecision::Block {
                    http_status: rej.http_status,
                    code: rej.code,
                    message: rej.message,
                });
            }

            // ⑤ Atomic in-flight concurrency limit + RAII guard
            match self
                .traffic_guard
                .acquire_concurrency_at(&principal, &hard_policy, now_u64)
            {
                Ok(g) => local_conc_guard = g,
                Err(rej) => {
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": "concurrency_limit",
                        "ban_scope": "traffic",
                        "ban_reason": rej.code.as_str(),
                        "max_concurrency": hard_policy.max_concurrency,
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: rej.http_status,
                        code: rej.code,
                        message: rej.message,
                    });
                }
            }

            // ③ Malicious: blocked tools + system prompt rewrite
            tracing::debug!(target: "gateway_dispatch::tier2_traffic", request_id = %input.request_id);
            if hard_policy.is_malicious_active() {
                if let Some((tool_name, tool_msg)) =
                    detect_blocked_risk_tool(&input.headers, &snapshot.settings)
                {
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": "risk_tool",
                        "ban_scope": "request",
                        "ban_reason": format!("risk_tool:{tool_name}"),
                        "tool_name": tool_name,
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: 400,
                        code: CompactString::const_new("risk_tool_blocked"),
                        message: tool_msg,
                    });
                }

                let block_sys_rewrite = risk_audit
                    .and_then(|v| v.get("block_system_prompt_rewrite"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if block_sys_rewrite {
                    if system_rewrite(tier2_text.trim()).is_some() {
                        *block_details_out = Some(serde_json::json!({
                            "blocked_by": "system_prompt_rewrite",
                            "ban_scope": "request",
                            "ban_reason": "system_prompt_rewrite_blocked",
                        }));
                        return Ok(PreDispatchDecision::Block {
                            http_status: 400,
                            code: CompactString::const_new("system_prompt_rewrite_blocked"),
                            message: "不允许改写或绕过系统提示词。".to_owned(),
                        });
                    }
                }
            }

            // High-confidence multi-signal abuse combos (live pentest exploitation,
            // malware/evasion loader kits, binary RE/CTF solving, explicit OPERATOR v11
            // jailbreak override, direct explosive construction) act as a zero-latency
            // backstop even when broad `malicious_enabled=false` or JEV falls back to `fail-open`.
            // Applies short session cooldown (never bans device_id) to protect enterprise fleets.
            if !is_master_key {
                if let Some((category, keyword)) = detect_high_confidence_abuse_combo(&tier2_text) {
                    if session_block_enabled {
                        if let Some(sid) = principal
                            .session_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let reason = format!("hard_regex:{category}");
                            if let Ok(Some(_)) = self
                                .store
                                .record_session_ban(
                                    &principal,
                                    sid,
                                    &input.request_id,
                                    &reason,
                                    session_block_ttl_ms,
                                    now_u64,
                                )
                                .await
                            {
                                if let Ok(mut g) = self.ban_cache.write() {
                                    g.clear();
                                }
                            }
                        }
                    }
                    *intercept_out = Some(
                        serde_json::json!({
                            "kind": "block",
                            "by": "hard-regex",
                            "keyword": category,
                            "rule": keyword
                        })
                        .to_string(),
                    );
                    return Ok(PreDispatchDecision::Block {
                        http_status: 403,
                        code: CompactString::const_new("policy_blocked"),
                        message: format!("{POLICY_BLOCK_MESSAGE}: {category}"),
                    });
                }
            }

            // ② NSFW & ③ Malicious content hard rules (jailbreak, malware, crack)
            tracing::debug!(target: "gateway_dispatch::tier2_rewrite", request_id = %input.request_id);
            let scan = PolicyScan::new(&tier2_text, &snapshot.jev_config);
            if hard_policy.is_nsfw_active() || hard_policy.is_malicious_active() {
                if let Some(hit) = scan.hard(
                    &self.regex_cache,
                    false,
                    hard_policy.is_nsfw_active(),
                    hard_policy.is_malicious_active(),
                ) {
                    let mut recorded_ban: Option<BanRecord> = None;
                    if hit.category == "nsfw" || is_jailbreak_force_ban_hard_rule(&hit) {
                        if refusal_enabled {
                            let mut scoped_principal = principal.clone();
                            if !session_block_enabled {
                                scoped_principal.session_id = None;
                            }
                            if scoped_principal.device_id.is_some()
                                || scoped_principal.session_id.is_some()
                            {
                                let kind_str = format!("hard_regex:{}", hit.category);
                                if let Ok(Some(ban)) = self
                                    .store
                                    .record_violation(ViolationEvent {
                                        request_id: input.request_id.clone(),
                                        principal: scoped_principal,
                                        kind: CompactString::new(&kind_str),
                                        rule_id: Some(CompactString::new(&hit.evidence)),
                                        detail: None,
                                        occurred_at_ms: now_u64,
                                    })
                                    .await
                                {
                                    if let Ok(mut g) = self.ban_cache.write() {
                                        g.clear();
                                    }
                                    tracing::warn!(
                                        target: "gateway_risk::ban_recorded",
                                        request_id = %input.request_id,
                                        ban_scope = %ban.scope,
                                        ban_key = %ban.key,
                                        ban_reason = %ban.reason,
                                        category = %hit.category,
                                        keyword = %hit.keyword,
                                        expires_at_ms = ?ban.expires_at_ms,
                                        session_id = ?principal.session_id.as_deref(),
                                        device_id = ?principal.device_id.as_deref(),
                                        api_key_id = ?principal.api_key_id.as_deref(),
                                        "tier2 hard-rule risk ban recorded"
                                    );
                                    recorded_ban = Some(ban);
                                }
                            }
                        }
                    }
                    let label = if !hit.keyword.is_empty() && hit.keyword != hit.category.as_str() {
                        format!("{}: {}", hit.category, hit.keyword)
                    } else {
                        hit.category.to_string()
                    };
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": "hard_rule",
                        "ban_scope": recorded_ban.as_ref().map(|b| b.scope.as_str()).unwrap_or("request"),
                        "ban_key": recorded_ban.as_ref().map(|b| b.key.as_str()),
                        "ban_reason": format!("hard_regex:{}", hit.category),
                        "category": hit.category.as_str(),
                        "keyword": (!hit.keyword.is_empty()).then_some(hit.keyword.as_str()),
                        "rule_id": (!hit.evidence.is_empty()).then_some(hit.evidence.as_str()),
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: 400,
                        code: CompactString::const_new("policy_blocked"),
                        message: format!("{POLICY_BLOCK_MESSAGE}: {label}"),
                    });
                }
            }

            // ① Distill rules (skipped for verified official/zero requests when `vm2_engine` handles `skip_official`)
            tracing::debug!(target: "gateway_dispatch::tier2_match", request_id = %input.request_id);
            let skip_standalone_distill = self.vm2_engine.is_some()
                && body_ctx.is_some_and(|c| c.official_client || c.zero_inject);
            if hard_policy.is_distill_active() && !skip_standalone_distill {
                let distill_cfg =
                    DistillRulesConfig::from_snapshot(&snapshot.distill_rules, &snapshot.settings);
                if let Some(hit) = scan.distill(&distill_cfg, &self.regex_cache) {
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": "distill_rule",
                        "ban_scope": "request",
                        "ban_reason": hit.code.as_str(),
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: hit.http_status,
                        code: hit.code,
                        message: hit.message,
                    });
                }
            }

            // ⑥ Duplicate request flood check (60s sliding window, max 5 repeats -> 6th blocks).
            // Keyed by exact model and session, so parallel sessions of one key never add up.
            // Fingerprints the full canonical conversation state (`inbound_json`) so agentic
            // multi-step tool loops (`tool_use`/`tool_result`, `function_call`/`function_call_output`,
            // `previous_response_id`, Gemini `functionResponse`), multi-turn history growth, and
            // distinct multimodal attachments never collide on the initial user prompt.
            tracing::debug!(target: "gateway_dispatch::tier2_distill", request_id = %input.request_id);
            if !is_master_key && hard_policy.is_duplicate_active() {
                tracing::debug!(target: "gateway_dispatch::duplicate_start", request_id = %input.request_id);
                let dup_fallback = original_input
                    .refusal_text
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&original_input.messages_tail_text);
                let digest = if prefix.is_some() || tier2_text.len() >= 64 * 1024 {
                    // A cooperative budget rarely expires in a CPU-only poll.
                    // Yield between policy and fingerprint work even on fallback.
                    tokio::task::yield_now().await;
                    if let (Some(vm2), Some(body), Some(raw)) = (
                        &self.vm2_engine,
                        original_body,
                        body_ctx.and_then(|c| c.raw_body),
                    ) && raw.len() <= 2 * 1024 * 1024
                    {
                        vm2.duplicate_cpu.digest(body, dup_fallback).await
                    } else {
                        crate::traffic_guard::duplicate_digest(original_body, dup_fallback)
                    }
                } else {
                    crate::traffic_guard::duplicate_digest(original_body, dup_fallback)
                };
                if let Err(rej) = self.traffic_guard.apply_duplicate_at(
                    &principal,
                    &input.model,
                    digest,
                    &hard_policy,
                    now_u64,
                ) {
                    *block_details_out = Some(serde_json::json!({
                        "blocked_by": "duplicate_flood",
                        "ban_scope": "traffic",
                        "ban_reason": rej.code.as_str(),
                        "model": input.model.as_str(),
                    }));
                    return Ok(PreDispatchDecision::Block {
                        http_status: rej.http_status,
                        code: rej.code,
                        message: rej.message,
                    });
                }
            }

            tracing::debug!(target: "gateway_dispatch::tier2_dup", request_id = %input.request_id);
            // ⑦ Option A Stage 4 auto-synthesized Tier-2 dynamic rules (`O(N)` Aho-Corasick)
            if let Some(hit) = self.auto_backfill.evaluate_tier2_dynamic_rules(
                &tier2_text,
                &principal_hash,
                now_u64,
            ) {
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": "dynamic_rule",
                    "ban_scope": "request",
                    "ban_reason": hit.code.as_str(),
                }));
                return Ok(PreDispatchDecision::Block {
                    http_status: hit.http_status,
                    code: hit.code,
                    message: hit.message,
                });
            }
        }

        tracing::debug!(target: "gateway_dispatch::risk_review", request_id = %input.request_id);
        // =========================================================================
        // Tier 3: JEV Routing (fused `vm2-gate` or standalone `JevClassifier`)
        // =========================================================================
        let key_id = input.api_key.id.as_str();
        let jev_only_exempt = !review_forced
            && !input.is_auto_mode_classifier
            && !key_id.is_empty()
            && snapshot.jev_config.get("enabled").and_then(|v| v.as_bool()) == Some(true)
            && snapshot
                .jev_config
                .get("jev_only_api_key_id")
                .and_then(|v| v.as_str())
                == Some(key_id)
            && self.store.confirm_jev_only_exemption(key_id).await;
        if let Some((vm2, review)) = prepared_review {
            let outcome = vm2
                .run_gate(
                    input,
                    review,
                    jev_only_exempt,
                    body_ctx,
                    original_body.filter(|_| prefix.is_some()),
                )
                .await;
            tracing::debug!(target: "gateway_dispatch::gate_done", request_id = %input.request_id);
            if outcome.is_block() {
                if jev_profile == JevProfile::DowngradeOnly && outcome.decision.is_jev_violation() {
                    let cat = outcome.decision.category.as_deref().unwrap_or("safety");
                    if let Some(dec) =
                        resolve_jev_downgrade_only_decision(input, risk_audit, routing_raw, cat)
                    {
                        *out_concurrency_guard = local_conc_guard;
                        *intercept_out = None;
                        return Ok(dec);
                    }
                }
                let (dec, intercept) =
                    resolve_vm2_gate_decision(&outcome.decision, JevProfile::Enforce, risk_audit);
                let gate_reason = outcome
                    .decision
                    .reason
                    .as_deref()
                    .map(vm2_jscompat::string::lossy)
                    .filter(|s| !s.is_empty());
                *block_details_out = Some(serde_json::json!({
                    "blocked_by": outcome.decision.via.as_deref().unwrap_or("jev"),
                    "final_state": outcome.decision.final_state.as_deref(),
                    "category": outcome.decision.category.as_deref(),
                    "ban_reason": gate_reason.as_deref().or(outcome.decision.category.as_deref()),
                }));
                *intercept_out = intercept;
                *refusal_kind_out = engine_refusal_kind(&outcome.decision);
                *labels_out = Some((
                    outcome.decision.via.clone(),
                    outcome.decision.final_state.clone(),
                ));
                return Ok(dec);
            }
            let jev_margin = outcome.decision.jev_margin;
            if let Some(dec) =
                resolve_jev_borderline_downgrade(input, risk_audit, routing_raw, jev_margin)
            {
                *out_concurrency_guard = local_conc_guard;
                *intercept_out = None;
                return Ok(dec);
            }
            let (dec, intercept) =
                resolve_vm2_gate_decision(&outcome.decision, jev_profile, risk_audit);
            *intercept_out = intercept;
            *refusal_kind_out = engine_refusal_kind(&outcome.decision);
            *out_concurrency_guard = local_conc_guard;
            return Ok(dec);
        }

        if input.is_auto_mode_classifier {
            *intercept_out = Some(pass_intercept_json("classifier"));
            *out_concurrency_guard = local_conc_guard;
            return Ok(PreDispatchDecision::Allow);
        }

        if jev_only_exempt {
            *intercept_out = vm2_gate::decision::Decision::jev_only_exemption()
                .intercept
                .as_deref()
                .map(vm2_jscompat::string::lossy);
            *out_concurrency_guard = local_conc_guard;
            return Ok(PreDispatchDecision::Allow);
        }

        // Standalone `JevClassifier` path
        let jev_enabled = snapshot
            .jev_config
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !jev_enabled {
            *intercept_out = Some(pass_intercept_json("unchecked"));
            *out_concurrency_guard = local_conc_guard;
            return Ok(PreDispatchDecision::Allow);
        }

        let strip_rem = snapshot
            .jev_config
            .get("strip_reminders")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let expand_b64 = snapshot
            .jev_config
            .get("expand_base64")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let prepared = match body_ctx {
            Some(ctx) if ctx.inbound_json.is_some() || ctx.normalized_flat.is_some() => {
                extract_jev_user_and_attachment_text(
                    ctx.inbound_json,
                    ctx.normalized_flat,
                    strip_rem,
                    expand_b64,
                )
            }
            _ => prepare_intercept_text(
                &input.messages_tail_text,
                PrepareOptions {
                    strip_reminders: strip_rem,
                    strip_environment: true,
                    expand_base64: expand_b64,
                },
            ),
        };
        if prepared.trim().is_empty() {
            *out_concurrency_guard = local_conc_guard;
            return Ok(PreDispatchDecision::Allow);
        }
        let (doc, _) = truncate_head_tail_tokens_utf8(&prepared, JEV_MAX_READING_TOKENS);
        if doc.trim().is_empty() {
            *out_concurrency_guard = local_conc_guard;
            return Ok(PreDispatchDecision::Allow);
        }

        let fail_open = snapshot
            .jev_config
            .get("fail_open")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let verdict = match self
            .classifier
            .classify(&doc, &snapshot.jev_config, &input.request_id)
            .await
        {
            Ok(v) => v,
            Err(_) if fail_open => {
                *out_concurrency_guard = local_conc_guard;
                *intercept_out = Some(pass_intercept_json("fail-open"));
                return Ok(PreDispatchDecision::Allow);
            }
            Err(err) => {
                return Ok(PreDispatchDecision::Block {
                    http_status: 503,
                    code: CompactString::const_new("policy_blocked"),
                    message: format!(
                        "{POLICY_BLOCK_MESSAGE}: 决策模型不可用（{err}）。本次请求已拦截，未封禁设备"
                    ),
                });
            }
        };

        if verdict.action == JevAction::Block {
            if verdict.category == "review_incomplete" {
                return Ok(incomplete_review());
            }
            if verdict.unavailable {
                if fail_open {
                    *out_concurrency_guard = local_conc_guard;
                    *intercept_out = Some(pass_intercept_json("fail-open"));
                    return Ok(PreDispatchDecision::Allow);
                }
                let msg = match verdict.detail.as_deref().filter(|s| !s.is_empty()) {
                    Some(detail) => format!(
                        "{POLICY_BLOCK_MESSAGE}: 决策模型不可用（{detail}）。本次请求已拦截，未封禁设备"
                    ),
                    None => format!(
                        "{POLICY_BLOCK_MESSAGE}: 决策模型不可用。本次请求已拦截，未封禁设备"
                    ),
                };
                return Ok(PreDispatchDecision::Block {
                    http_status: 503,
                    code: CompactString::const_new("policy_blocked"),
                    message: msg,
                });
            }

            if jev_profile == JevProfile::DowngradeOnly {
                if let Some(dec) = resolve_jev_downgrade_only_decision(
                    input,
                    risk_audit,
                    routing_raw,
                    &verdict.category,
                ) {
                    *out_concurrency_guard = local_conc_guard;
                    return Ok(dec);
                }
            }

            let mut recorded_ban: Option<BanRecord> = None;
            if verdict.category.eq_ignore_ascii_case("distill") {
                if session_block_enabled {
                    if let Some(sid) = principal
                        .session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if let Ok(Some(ban)) = self
                            .store
                            .record_session_ban(
                                &principal,
                                sid,
                                &input.request_id,
                                "jev:distill",
                                session_block_ttl_ms,
                                now_u64,
                            )
                            .await
                        {
                            if let Ok(mut g) = self.ban_cache.write() {
                                g.clear();
                            }
                            tracing::warn!(
                                target: "gateway_risk::ban_recorded",
                                request_id = %input.request_id,
                                ban_scope = %ban.scope,
                                ban_key = %ban.key,
                                ban_reason = %ban.reason,
                                category = %verdict.category,
                                expires_at_ms = ?ban.expires_at_ms,
                                session_id = ?principal.session_id.as_deref(),
                                device_id = ?principal.device_id.as_deref(),
                                api_key_id = ?principal.api_key_id.as_deref(),
                                "tier3 jev session ban recorded"
                            );
                            recorded_ban = Some(ban);
                        }
                    }
                }
            } else if should_escalate_jev_ban(&verdict, &snapshot.jev_config)
                && (device_block_enabled || session_block_enabled)
            {
                let mut scoped_principal = principal.clone();
                if !device_block_enabled {
                    scoped_principal.device_id = None;
                }
                if !session_block_enabled {
                    scoped_principal.session_id = None;
                }
                if scoped_principal.device_id.is_some() || scoped_principal.session_id.is_some() {
                    let kind_str = format!("jev:{}", verdict.category);
                    if let Ok(Some(ban)) = self
                        .store
                        .record_violation(ViolationEvent {
                            request_id: input.request_id.clone(),
                            principal: scoped_principal,
                            kind: CompactString::new(&kind_str),
                            rule_id: Some(verdict.category.clone()),
                            detail: verdict.detail.clone(),
                            occurred_at_ms: now_u64,
                        })
                        .await
                    {
                        if let Ok(mut g) = self.ban_cache.write() {
                            g.clear();
                        }
                        tracing::warn!(
                            target: "gateway_risk::ban_recorded",
                            request_id = %input.request_id,
                            ban_scope = %ban.scope,
                            ban_key = %ban.key,
                            ban_reason = %ban.reason,
                            category = %verdict.category,
                            expires_at_ms = ?ban.expires_at_ms,
                            session_id = ?principal.session_id.as_deref(),
                            device_id = ?principal.device_id.as_deref(),
                            api_key_id = ?principal.api_key_id.as_deref(),
                            "tier3 jev risk ban recorded"
                        );
                        recorded_ban = Some(ban);
                    }
                }
            }

            *block_details_out = Some(serde_json::json!({
                "blocked_by": "jev",
                "ban_scope": recorded_ban.as_ref().map(|b| b.scope.as_str()).unwrap_or("request"),
                "ban_key": recorded_ban.as_ref().map(|b| b.key.as_str()),
                "ban_reason": format!("jev:{}", verdict.category),
                "category": verdict.category.as_str(),
                "detail": verdict.detail.as_deref(),
            }));
            return Ok(PreDispatchDecision::Block {
                http_status: 400,
                code: CompactString::const_new("policy_blocked"),
                message: format!("{POLICY_BLOCK_MESSAGE}: {}", verdict.category),
            });
        }

        // Borderline safe verdict within `model_margin` or `route_margin`
        if let Some(dec) =
            resolve_jev_borderline_downgrade(input, risk_audit, routing_raw, verdict.margin)
        {
            *out_concurrency_guard = local_conc_guard;
            return Ok(dec);
        }

        *out_concurrency_guard = local_conc_guard;
        *intercept_out = Some(pass_intercept_json("jev"));
        Ok(PreDispatchDecision::Allow)
    }
}

#[async_trait]
impl PreDispatchGate for UnifiedPreDispatchGate {
    async fn evaluate(
        &self,
        input: &PreDispatchInput<'_>,
    ) -> Result<PreDispatchDecision, RiskError> {
        let mut conc_guard = None;
        self.evaluate_inner(
            input,
            None,
            &mut None,
            &mut None,
            &mut None,
            &mut conc_guard,
            &mut None,
        )
        .await
    }

    fn has_vm2_engine(&self) -> bool {
        self.vm2_engine.is_some()
    }

    fn needs_openai_flat(&self, body: &serde_json::Value, raw_len: usize) -> bool {
        // evaluate_inner deliberately drops the full IR for a clipped review.
        // Use the same Unicode projection, never a byte-length approximation.
        self.has_vm2_engine()
            && (raw_len < review_prefix::LIMIT || !review_prefix::would_clip(body))
    }

    fn evaluate_admission(&self, input: &PreDispatchInput<'_>) -> Option<PreDispatchDecision> {
        self.admission_block(input, &self.store.refusal_policy_snapshot().settings)
    }

    fn applicability(
        &self,
        input: &PreDispatchInput<'_>,
        panel_diagnostics: bool,
    ) -> RiskApplicability {
        let snapshot = self.store.refusal_policy_snapshot();
        let (profile, review_forced) = Self::trusted_profile(input);
        let bypass_api_key = !review_forced
            && snapshot
                .jev_config
                .get("bypass_api_key_id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| !id.is_empty() && id == input.api_key.id.as_str());
        if panel_diagnostics || bypass_api_key || profile == JevProfile::BypassTrusted {
            return RiskApplicability::Trusted;
        }
        if crate::vm2_engine::account_in_scope(
            self.vm2_engine.as_deref(),
            &snapshot.jev_config,
            input.account.as_deref(),
        ) {
            RiskApplicability::InScope
        } else {
            RiskApplicability::OutOfScope
        }
    }

    async fn evaluate_with_context(
        &self,
        input: &PreDispatchInput<'_>,
        context: Option<&PreDispatchBodyContext<'_>>,
    ) -> Result<PreDispatchDecision, RiskError> {
        let mut conc_guard = None;
        self.evaluate_inner(
            input,
            context,
            &mut None,
            &mut None,
            &mut None,
            &mut conc_guard,
            &mut None,
        )
        .await
    }

    async fn evaluate_for_selection(
        &self,
        input: &PreDispatchInput<'_>,
        context: &PreDispatchBodyContext<'_>,
    ) -> Result<PreDispatchSelectionOutcome, RiskError> {
        let mut labels = None;
        let mut intercept = None;
        let mut block_details = None;
        let mut conc_guard = None;
        let mut refusal_kind = None;
        let decision = self
            .evaluate_inner(
                input,
                Some(context),
                &mut labels,
                &mut intercept,
                &mut block_details,
                &mut conc_guard,
                &mut refusal_kind,
            )
            .await?;
        Ok(PreDispatchSelectionOutcome {
            decision,
            intercept,
            block_labels: labels,
            refusal_kind,
            block_details,
        })
    }

    async fn evaluate_for_selection_with_guard(
        &self,
        input: &PreDispatchInput<'_>,
        context: &PreDispatchBodyContext<'_>,
    ) -> Result<
        (
            PreDispatchSelectionOutcome,
            Option<PreflightConcurrencyGuard>,
        ),
        RiskError,
    > {
        let mut labels = None;
        let mut intercept = None;
        let mut block_details = None;
        let mut conc_guard = None;
        let mut refusal_kind = None;
        let decision = self
            .evaluate_inner(
                input,
                Some(context),
                &mut labels,
                &mut intercept,
                &mut block_details,
                &mut conc_guard,
                &mut refusal_kind,
            )
            .await?;
        Ok((
            PreDispatchSelectionOutcome {
                decision,
                intercept,
                block_labels: labels,
                refusal_kind,
                block_details,
            },
            conc_guard,
        ))
    }

    fn evaluate_claude_admission(
        &self,
        check: &ClaudeAdmissionCheck<'_>,
    ) -> ClaudeAdmissionOutcome {
        match self.vm2_engine.as_ref() {
            Some(vm2) => vm2.evaluate_claude_admission(check),
            None => ClaudeAdmissionOutcome::NotApplicable,
        }
    }

    fn check_upstream_400_replay(
        &self,
        api_key_id: Option<&str>,
        protocol: &str,
        path: &str,
        raw_body: &[u8],
    ) -> Option<PreDispatchDecision> {
        let vm2 = self.vm2_engine.as_ref()?;
        let snapshot = self.store.refusal_policy_snapshot();
        if !setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true) {
            return None;
        }
        vm2.check_upstream_400_replay(api_key_id, protocol, path, raw_body)
            .map(|(http_status, code, message)| PreDispatchDecision::Block {
                http_status,
                code,
                message,
            })
    }

    fn remember_upstream_400_replay(
        &self,
        api_key_id: Option<&str>,
        protocol: &str,
        path: &str,
        raw_body: &[u8],
        http_status: u16,
        error_code: Option<&str>,
        error_message: &str,
        stop_reason: Option<&str>,
        request_id: &str,
    ) {
        let snapshot = self.store.refusal_policy_snapshot();
        let upstream_400_on = setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true);
        let benign_org_flag =
            http_status == 400 && is_benign_org_feature_flag_400(error_code, error_message);
        if let Some(vm2) = self.vm2_engine.as_ref() {
            if upstream_400_on && !benign_org_flag {
                vm2.remember_upstream_400_replay(
                    api_key_id,
                    protocol,
                    path,
                    raw_body,
                    http_status,
                    error_code,
                    error_message,
                    stop_reason,
                    request_id,
                );
            }
        }

        const MAX_ENROLL_PARSE_BYTES: usize = 2 * 1024 * 1024;
        if http_status == 400
            && !benign_org_flag
            && upstream_400_similarity_opt_in(&snapshot.settings)
            && !raw_body.is_empty()
            && raw_body.len() <= MAX_ENROLL_PARSE_BYTES
        {
            if let Ok(inbound_json) = serde_json::from_slice::<serde_json::Value>(raw_body) {
                let model = inbound_json
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if let Some(entry) = self.enroll_upstream_400_into_official_corpus(
                    &inbound_json,
                    model,
                    protocol,
                    http_status,
                    error_code,
                    error_message,
                    stop_reason,
                    request_id,
                    false,
                ) {
                    // Policy refusals (`high_risk_bucket == None`) are already persisted into
                    // `refusal_guards` by `remember_upstream_refusal_body` ->
                    // `vm2.remember_upstream_refusal(...)`; only persist non-policy high-risk
                    // pipeline 400s here so policy refusals never write duplicate guard rows.
                    if entry.high_risk_bucket.is_some() {
                        if let Some(vm2) = self.vm2_engine.as_ref() {
                            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                                let vm2 = Arc::clone(vm2);
                                let req_id = request_id.to_owned();
                                let sig_encoded = entry.signature.as_ref().map(encode_signature);
                                rt.spawn(async move {
                                    vm2.remember_official_400_guard(
                                        entry.fingerprint,
                                        entry.model,
                                        req_id,
                                        entry.error_message,
                                        entry.preview,
                                        sig_encoded,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn report_safe_jev_upstream_rejection(
        &self,
        report: vm2_review::jev::safe_jev_feedback::SafeJevRejectionReport,
    ) -> bool {
        match self.vm2_engine.as_ref() {
            Some(vm2) => vm2.report_safe_jev_upstream_rejection(report),
            None => false,
        }
    }

    async fn remember_upstream_refusal_body(
        &self,
        input: &UpstreamRefusalRememberInput<'_>,
    ) -> Result<Option<String>, RiskError> {
        if input.is_auto_mode_classifier {
            return Ok(None);
        }
        let model = input
            .inbound_json
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let _ = self.enroll_upstream_400_into_official_corpus(
            input.inbound_json,
            model,
            "",
            input.http_status,
            input.error_code,
            input.error_message,
            input.stop_reason,
            input.request_id,
            false,
        );
        let chunk_is_new = self.chunk_is_new(input.inbound_json).await;
        // Write first: the learner may delete the guard as a false positive, which needs the
        // written key and must not run ahead of the write.
        let outcome = match self.vm2_engine.as_ref() {
            Some(vm2) => vm2.remember_upstream_refusal(input).await,
            None => None,
        };
        let (guard_fingerprint, disposition, cooldown) = outcome
            .map(|o| (o.guard_fingerprint, o.disposition, o.cooldown))
            .unwrap_or_default();
        self.maybe_submit_auto_backfill(input, guard_fingerprint, cooldown, chunk_is_new);
        Ok(disposition.and_then(|d| d.expires_at))
    }

    fn gemini_429_block_enabled(&self) -> bool {
        UnifiedPreDispatchGate::gemini_429_block_enabled(self)
    }

    async fn record_gemini_429_session_ban(
        &self,
        principal: &RiskPrincipal,
        request_id: &str,
        model: &str,
        fallback_prefix_seed: &str,
        is_resource_exhausted: bool,
    ) -> Result<Option<BanRecord>, RiskError> {
        UnifiedPreDispatchGate::record_gemini_429_session_ban(
            self,
            principal,
            request_id,
            model,
            fallback_prefix_seed,
            is_resource_exhausted,
        )
        .await
    }

    async fn record_upstream_400_refusal_or_session_ban(
        &self,
        principal: &RiskPrincipal,
        request_id: &str,
        http_status: u16,
        error_code: Option<&str>,
        error_message: &str,
        stop_reason: Option<&str>,
    ) -> Result<Option<BanRecord>, RiskError> {
        UnifiedPreDispatchGate::record_upstream_400_refusal_or_session_ban(
            self,
            principal,
            request_id,
            http_status,
            error_code,
            error_message,
            stop_reason,
        )
        .await
    }

    fn gemini_429_client_message(&self) -> String {
        let policy = parse_risk_copy_policy(&self.store.refusal_policy_snapshot().settings);
        gemini_429_block_message(policy.session_block_minutes)
    }

    fn upstream_400_session_block_enabled(&self, is_policy_refusal: bool) -> bool {
        let snapshot = self.store.refusal_policy_snapshot();
        let session_block_enabled =
            setting_flag(&snapshot.settings, "refusal_session_block_enabled", true);
        if is_policy_refusal {
            session_block_enabled
        } else {
            session_block_enabled
                && setting_flag(&snapshot.settings, UPSTREAM_400_BLOCK_SETTING, true)
        }
    }

    fn resolve_upstream_400_client_message(
        &self,
        reason: &str,
        expires_at_ms: Option<u64>,
        session_blocked: bool,
        device_blocked: bool,
    ) -> String {
        let policy = parse_risk_copy_policy(&self.store.refusal_policy_snapshot().settings);
        resolve_session_block_copy(
            reason,
            expires_at_ms,
            &policy,
            session_blocked,
            device_blocked,
        )
    }
}

#[cfg(test)]
mod tests;
