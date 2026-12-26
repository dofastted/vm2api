use crate::unified::InboundEndpointKind;
use compact_str::CompactString;
use gateway_ir::CanonicalStreamError;
use http::HeaderMap;
use scheduler_proto::ModelFamily;
use serde_json::Value;

fn contains_ascii_case_insensitive(haystack: &str, needle: &[u8]) -> bool {
    let h = haystack.as_bytes();
    if needle.is_empty() || h.len() < needle.len() {
        return false;
    }
    (0..=(h.len() - needle.len())).any(|i| h[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

fn is_claude_code_ua(ua: &str) -> bool {
    contains_ascii_case_insensitive(ua, b"claude-cli")
        || contains_ascii_case_insensitive(ua, b"claude-code")
        || contains_ascii_case_insensitive(ua, b"anthropic-ai/sdk")
}

fn is_openai_sdk_ua(ua: &str) -> bool {
    contains_ascii_case_insensitive(ua, b"openai/")
        || contains_ascii_case_insensitive(ua, b"openai-node")
        || contains_ascii_case_insensitive(ua, b"openai-python")
        || contains_ascii_case_insensitive(ua, b"chatgpt-user")
}

fn is_official_codex_originator(orig: &str) -> bool {
    orig.eq_ignore_ascii_case("codex")
        || orig.eq_ignore_ascii_case("codex_cli_rs")
        || orig.eq_ignore_ascii_case("codex_exec")
        || orig.eq_ignore_ascii_case("codex_vscode")
}

fn is_word_or_hyphen(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Matches `/(?:^|[^\w-])codex(?:_cli_rs|_cli|_exec|_vscode)?(?:\/|\s|$)/i` without regex allocation.
fn is_official_codex_ua(ua: &str) -> bool {
    let b = ua.as_bytes();
    if b.len() < 5 {
        return false;
    }
    for i in 0..=(b.len() - 5) {
        if !b[i..i + 5].eq_ignore_ascii_case(b"codex") {
            continue;
        }
        if i > 0 && is_word_or_hyphen(b[i - 1]) {
            continue;
        }
        let rest = &b[i + 5..];
        let mut step = 0usize;
        for suffix in [
            &b"_cli_rs"[..],
            &b"_vscode"[..],
            &b"_exec"[..],
            &b"_cli"[..],
        ] {
            if rest.len() >= suffix.len() && rest[..suffix.len()].eq_ignore_ascii_case(suffix) {
                step = suffix.len();
                break;
            }
        }
        let tail = &rest[step..];
        if tail.is_empty() || tail[0] == b'/' || tail[0].is_ascii_whitespace() {
            return true;
        }
    }
    false
}

fn unwrap_routing_root(routing_raw: &Value) -> &Value {
    routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw)
}

fn non_empty_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Classify a Codex caller into `claude_code`, `official_codex`, `openai_compatible`, or `unknown`.
/// Mirrors `classifyCodexClient` in `src/lib/protocol/codex-restriction.mjs:11-33`.
pub fn classify_codex_client(headers: &HeaderMap, raw_body: &[u8], protocol: &str) -> &'static str {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if is_claude_code_ua(ua) {
        return "claude_code";
    }
    let originator = headers
        .get("originator")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if is_official_codex_ua(ua)
        || is_official_codex_originator(originator)
        || non_empty_header(headers, "x-codex-installation-id").is_some()
        || non_empty_header(headers, "session-id").is_some()
    {
        return "official_codex";
    }
    if is_openai_sdk_ua(ua)
        || non_empty_header(headers, "openai-beta").is_some()
        || protocol.starts_with("openai.")
    {
        return "openai_compatible";
    }
    if let Ok(parsed) = serde_json::from_slice::<Value>(raw_body) {
        if parsed.get("messages").is_some_and(Value::is_array)
            || parsed.get("input").is_some_and(|v| !v.is_null())
        {
            return "openai_compatible";
        }
    }
    "unknown"
}

fn default_codex_client_policy(kind: &str) -> &'static str {
    match kind {
        "claude_code" => "reject",
        _ => "allow",
    }
}

fn evaluate_gemini_routing_gate(
    endpoint_kind: &InboundEndpointKind,
    routing_root: &Value,
) -> Result<(), CanonicalStreamError> {
    let gemini = routing_root.get("gemini");
    let enabled = gemini
        .and_then(|g| g.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("gemini_disabled"),
            message: "Gemini routing is disabled.".to_owned(),
            status: 403,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    let protocol = endpoint_kind.log_protocol();
    let entry = gemini
        .and_then(|g| g.get("protocols"))
        .and_then(|p| p.get(protocol));

    let mode_ok = match entry.and_then(|e| e.get("mode")).and_then(Value::as_str) {
        Some(m) => matches!(m, "native" | "convert"),
        None => true,
    };
    let entry_enabled = entry
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if !mode_ok || !entry_enabled {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("gemini_protocol_disabled"),
            message: format!("Gemini protocol entry '{protocol}' is disabled."),
            status: 403,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    Ok(())
}

/// Single source of truth for whether `openai.chat` / `openai.completions` may convert to Codex.
/// Prefers `codex.convert.{chat_to_codex, completions_to_codex}` (edited by Web UI) and falls back
/// to legacy `codex.protocols[protocol]` only when the corresponding `convert` boolean is absent.
pub(crate) fn codex_conversion_enabled(routing_raw: &Value, protocol: &str) -> bool {
    let root = unwrap_routing_root(routing_raw);
    let key = match protocol {
        "openai.chat" => "chat_to_codex",
        "openai.completions" => "completions_to_codex",
        _ => return true,
    };
    let codex = root.get("codex");
    if let Some(enabled) = codex
        .and_then(|c| c.get("convert"))
        .and_then(|cv| cv.get(key))
        .and_then(Value::as_bool)
    {
        return enabled;
    }
    let entry = codex
        .and_then(|c| c.get("protocols"))
        .and_then(|p| p.get(protocol));
    let mode_ok = match entry.and_then(|e| e.get("mode")).and_then(Value::as_str) {
        Some(m) => matches!(m, "native" | "convert"),
        None => true,
    };
    let entry_enabled = entry
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    mode_ok && entry_enabled
}

fn evaluate_codex_routing_gate(
    protocol: &str,
    headers: &HeaderMap,
    raw_body: &[u8],
    routing_root: &Value,
) -> Result<(), CanonicalStreamError> {
    let codex = routing_root.get("codex");
    let enabled = codex
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("codex_disabled"),
            message: format!("protocol '{protocol}' is not allowed on the Codex hop"),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    // `anthropic.messages` is always allowed on the Codex hop; `openai.responses` honors
    // `codex.protocols["openai.responses"]`; `openai.chat` / `openai.completions` use
    // `codex_conversion_enabled` (`codex.convert.*` SSOT with legacy `codex.protocols.*` fallback).
    let proto_allowed = match protocol {
        "anthropic.messages" | "openai.chat" | "openai.completions" => true,
        "openai.responses" => {
            let entry = codex
                .and_then(|c| c.get("protocols"))
                .and_then(|p| p.get(protocol));
            let mode_ok = match entry.and_then(|e| e.get("mode")).and_then(Value::as_str) {
                Some(m) => matches!(m, "native" | "convert"),
                None => true,
            };
            let entry_enabled = entry
                .and_then(|e| e.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            mode_ok && entry_enabled
        }
        _ => false,
    };
    if !proto_allowed {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("protocol_not_allowed"),
            message: format!("protocol '{protocol}' is not allowed on the Codex hop"),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    let kind = classify_codex_client(headers, raw_body, protocol);
    let client_policy = codex
        .and_then(|c| c.get("clients"))
        .and_then(|cl| cl.get(kind))
        .and_then(Value::as_str)
        .unwrap_or_else(|| default_codex_client_policy(kind));
    if client_policy != "allow" {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("client_not_allowed"),
            message: format!("client '{kind}' is not allowed on the Codex hop"),
            status: 403,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    if matches!(protocol, "openai.chat" | "openai.completions")
        && !codex_conversion_enabled(routing_root, protocol)
    {
        return Err(CanonicalStreamError {
            code: CompactString::const_new("protocol_not_allowed"),
            message: "request could not be converted to Codex Responses".to_owned(),
            status: 400,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }

    Ok(())
}

/// Enforce live `routing.codex.{enabled, protocols, convert, clients}` and
/// `routing.gemini.{enabled, protocols}` policy gates on the unified Rust dataplane,
/// matching Node `handle-codex.mjs:860-904`, `codex-restriction.mjs:11-44`,
/// `handle-protocol.mjs:2604-2627`, and `gemini/routes.mjs:7054`.
pub fn evaluate_platform_routing_gates(
    model_family: ModelFamily,
    endpoint_kind: &InboundEndpointKind,
    origin_pool_id: &str,
    panel_diagnostics: bool,
    headers: &HeaderMap,
    raw_body: &[u8],
    routing_raw: &Value,
) -> Result<(), CanonicalStreamError> {
    if panel_diagnostics || origin_pool_id == "__virtual_api__" {
        return Ok(());
    }
    if endpoint_kind.is_count_tokens()
        && *endpoint_kind != InboundEndpointKind::AnthropicCountTokens
    {
        return Ok(());
    }

    let root = unwrap_routing_root(routing_raw);
    match model_family {
        ModelFamily::Gemini => evaluate_gemini_routing_gate(endpoint_kind, root),
        ModelFamily::Openai => {
            evaluate_codex_routing_gate(endpoint_kind.log_protocol(), headers, raw_body, root)
        }
        ModelFamily::Claude | ModelFamily::Other => Ok(()),
    }
}

pub(crate) fn is_codex_completion(ctx: &crate::UnifiedRequestContext, family: ModelFamily) -> bool {
    family == ModelFamily::Openai && matches!(ctx.path.as_str(), "/completions" | "/v1/completions")
}

pub(crate) fn request_gate(
    ctx: &crate::UnifiedRequestContext,
    family: ModelFamily,
    pool: &str,
    diagnostic: bool,
    routing: &Value,
) -> Result<(), CanonicalStreamError> {
    if is_codex_completion(ctx, family) {
        return evaluate_codex_routing_gate(
            "openai.completions",
            &ctx.headers,
            &ctx.raw_body,
            unwrap_routing_root(routing),
        );
    }
    evaluate_platform_routing_gates(
        family,
        &ctx.endpoint_kind,
        pool,
        diagnostic,
        &ctx.headers,
        &ctx.raw_body,
        routing,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use serde_json::json;
    #[test]
    fn completions_and_chat_choose_independent_codex_converters() {
        for enabled in [false, true] {
            let routing = json!({"codex":{"convert":{"completions_to_codex":enabled,"chat_to_codex":!enabled}}});
            for (protocol, allowed) in [("openai.completions", enabled), ("openai.chat", !enabled)]
            {
                let result =
                    evaluate_codex_routing_gate(protocol, &HeaderMap::new(), b"{}", &routing);
                assert_eq!(result.is_ok(), allowed);
                if let Err(err) = result {
                    assert_eq!(err.status, 400);
                    assert_eq!(err.code, "protocol_not_allowed");
                }
            }
            for family in [ModelFamily::Claude, ModelFamily::Gemini] {
                assert!(
                    evaluate_platform_routing_gates(
                        family,
                        &InboundEndpointKind::OpenAiChatCompletions,
                        "test",
                        false,
                        &HeaderMap::new(),
                        b"{}",
                        &routing
                    )
                    .is_ok()
                );
            }
        }
    }

    #[test]
    fn codex_routing_gates_enforce_enabled_protocols_convert_and_client_restrictions() {
        let mut cc_headers = HeaderMap::new();
        cc_headers.insert(
            "user-agent",
            HeaderValue::from_static("claude-cli/2.1.337 (external, cli)"),
        );
        let body = br#"{"model":"gpt-5.4","messages":[{"role":"user","content":"hi"}]}"#;

        // 1. Default routing rejects Claude Code UA on Codex (`clients.claude_code = "reject"`).
        let err = evaluate_platform_routing_gates(
            ModelFamily::Openai,
            &InboundEndpointKind::AnthropicMessages,
            "__virtual_codex__",
            false,
            &cc_headers,
            body,
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "client_not_allowed");
        assert!(err.message.contains("claude_code"));

        // 2. Allowing `claude_code` permits `/v1/messages` -> Codex conversion.
        let allow_cc = json!({
            "codex": { "clients": { "claude_code": "allow" } }
        });
        assert!(
            evaluate_platform_routing_gates(
                ModelFamily::Openai,
                &InboundEndpointKind::AnthropicMessages,
                "__virtual_codex__",
                false,
                &cc_headers,
                body,
                &allow_cc,
            )
            .is_ok()
        );

        // 3. `codex.enabled = false` rejects with 400 `codex_disabled`.
        let disabled = json!({ "codex": { "enabled": false } });
        let err = evaluate_platform_routing_gates(
            ModelFamily::Openai,
            &InboundEndpointKind::OpenAiResponsesHttp,
            "__virtual_codex__",
            false,
            &HeaderMap::new(),
            br#"{"model":"gpt-5.4","input":"hi"}"#,
            &disabled,
        )
        .unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "codex_disabled");

        // 4. Disabling `openai.chat` protocol or `convert.chat_to_codex` rejects with 400 `protocol_not_allowed`.
        let chat_disabled = json!({
            "codex": {
                "protocols": { "openai.chat": { "mode": "reject", "enabled": false } }
            }
        });
        let err = evaluate_platform_routing_gates(
            ModelFamily::Openai,
            &InboundEndpointKind::OpenAiChatCompletions,
            "__virtual_codex__",
            false,
            &HeaderMap::new(),
            body,
            &chat_disabled,
        )
        .unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "protocol_not_allowed");

        let convert_off = json!({
            "codex": { "convert": { "chat_to_codex": false } }
        });
        let err = evaluate_platform_routing_gates(
            ModelFamily::Openai,
            &InboundEndpointKind::OpenAiChatCompletions,
            "__virtual_codex__",
            false,
            &HeaderMap::new(),
            body,
            &convert_off,
        )
        .unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "protocol_not_allowed");

        // `codex.convert.*` is authoritative when both `convert` and legacy `protocols` are present.
        let convert_wins = json!({
            "codex": {
                "protocols": { "openai.chat": { "mode": "reject", "enabled": false } },
                "convert": { "chat_to_codex": true }
            }
        });
        assert!(
            evaluate_platform_routing_gates(
                ModelFamily::Openai,
                &InboundEndpointKind::OpenAiChatCompletions,
                "__virtual_codex__",
                false,
                &HeaderMap::new(),
                body,
                &convert_wins,
            )
            .is_ok()
        );

        // 5. `__virtual_api__` and `panel_diagnostics` bypass Codex OAuth gates.
        assert!(
            evaluate_platform_routing_gates(
                ModelFamily::Openai,
                &InboundEndpointKind::OpenAiResponsesHttp,
                "__virtual_api__",
                false,
                &cc_headers,
                body,
                &disabled,
            )
            .is_ok()
        );
        assert!(
            evaluate_platform_routing_gates(
                ModelFamily::Openai,
                &InboundEndpointKind::OpenAiResponsesHttp,
                "__virtual_codex__",
                true,
                &cc_headers,
                body,
                &disabled,
            )
            .is_ok()
        );
    }

    #[test]
    fn gemini_routing_gates_enforce_enabled_and_per_protocol_switches() {
        let body = br#"{"model":"gemini-2.5-pro","messages":[{"role":"user","content":"hi"}]}"#;

        let gem_disabled = json!({ "gemini": { "enabled": false } });
        let err = evaluate_platform_routing_gates(
            ModelFamily::Gemini,
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/gemini-2.5-pro:generateContent".to_owned(),
            },
            "__virtual_gemini__",
            false,
            &HeaderMap::new(),
            body,
            &gem_disabled,
        )
        .unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "gemini_disabled");

        let proto_disabled = json!({
            "gemini": {
                "enabled": true,
                "protocols": {
                    "openai.chat": { "mode": "convert", "enabled": false },
                    "anthropic.messages": { "mode": "reject", "enabled": true }
                }
            }
        });
        let err_chat = evaluate_platform_routing_gates(
            ModelFamily::Gemini,
            &InboundEndpointKind::OpenAiChatCompletions,
            "__virtual_gemini__",
            false,
            &HeaderMap::new(),
            body,
            &proto_disabled,
        )
        .unwrap_err();
        assert_eq!(err_chat.status, 403);
        assert_eq!(err_chat.code, "gemini_protocol_disabled");

        let err_anth = evaluate_platform_routing_gates(
            ModelFamily::Gemini,
            &InboundEndpointKind::AnthropicMessages,
            "__virtual_gemini__",
            false,
            &HeaderMap::new(),
            body,
            &proto_disabled,
        )
        .unwrap_err();
        assert_eq!(err_anth.status, 403);
        assert_eq!(err_anth.code, "gemini_protocol_disabled");

        // `openai.responses` remains enabled by default.
        assert!(
            evaluate_platform_routing_gates(
                ModelFamily::Gemini,
                &InboundEndpointKind::OpenAiResponsesHttp,
                "__virtual_gemini__",
                false,
                &HeaderMap::new(),
                br#"{"model":"gemini-2.5-pro","input":"hi"}"#,
                &proto_disabled,
            )
            .is_ok()
        );
    }
}
