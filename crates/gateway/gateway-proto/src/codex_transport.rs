//! Shared `/v1/responses` WebSocket and Codex upstream transport resolution.
//!
//! Single source of truth consumed by `gateway-bin` (WS upgrade/session/supervisor) and
//! `gateway-upstream` (per-hop `CodexKernelOptions`).

use serde_json::Value;

fn unwrap_routing_root(routing_raw: &Value) -> &Value {
    routing_raw
        .get("routing")
        .filter(|v| v.is_object())
        .unwrap_or(routing_raw)
}

/// Returns whether `/v1/responses` WebSocket is enabled.
///
/// Post-migration (`vendors` object present), only `vendors.openai.scheduler.websocket_enabled`
/// governs `/v1/responses` WebSocket (default `true` when omitted).
/// Pre-migration configs fall back to `websocket.enabled && codex.websocket.enabled`.
pub fn is_responses_websocket_enabled(routing_raw: &Value) -> bool {
    let root = unwrap_routing_root(routing_raw);
    if root.get("vendors").is_some_and(Value::is_object) {
        return root
            .pointer("/vendors/openai/scheduler/websocket_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    }
    let ws_ok = root
        .get("websocket")
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    let codex_ws_ok = root
        .get("codex")
        .and_then(|c| c.get("websocket"))
        .and_then(|w| w.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    ws_ok && codex_ws_ok
}

/// Resolves Codex upstream transport (`"http"` or `"prefer_websocket"`).
pub fn resolve_codex_upstream_transport(routing_raw: &Value) -> &'static str {
    if !is_responses_websocket_enabled(routing_raw) {
        return "http";
    }
    let root = unwrap_routing_root(routing_raw);
    let explicit_http = root
        .get("codex")
        .and_then(|c| c.get("upstream_transport"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("http"));
    if explicit_http {
        "http"
    } else {
        "prefer_websocket"
    }
}

/// Returns `true` when Codex upstream transport resolves to HTTP.
pub fn codex_upstream_transport_is_http(routing_raw: &Value) -> bool {
    resolve_codex_upstream_transport(routing_raw) == "http"
}

/// Returns `true` when `codex.workspace_privacy.enabled` is on (default off).
pub fn is_codex_workspace_privacy_enabled(routing_raw: &Value) -> bool {
    unwrap_routing_root(routing_raw)
        .pointer("/codex/workspace_privacy/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn post_migration_reads_only_openai_websocket_enabled() {
        let routing = json!({
            "vendors": {
                "anthropic": { "scheduler": { "websocket_enabled": true } },
                "openai": { "scheduler": { "websocket_enabled": false } },
                "google": { "scheduler": { "websocket_enabled": true } }
            },
            "websocket": { "enabled": true },
            "codex": { "websocket": { "enabled": true }, "upstream_transport": "prefer_websocket" }
        });
        assert!(!is_responses_websocket_enabled(&routing));
        assert_eq!(resolve_codex_upstream_transport(&routing), "http");
        assert!(codex_upstream_transport_is_http(&routing));

        let openai_on = json!({
            "vendors": {
                "anthropic": { "scheduler": { "websocket_enabled": false } },
                "openai": { "scheduler": { "websocket_enabled": true } },
                "google": { "scheduler": { "websocket_enabled": false } }
            },
            "codex": { "upstream_transport": "prefer_websocket" }
        });
        assert!(is_responses_websocket_enabled(&openai_on));
        assert_eq!(
            resolve_codex_upstream_transport(&openai_on),
            "prefer_websocket"
        );
        assert!(!codex_upstream_transport_is_http(&openai_on));

        let explicit_http = json!({
            "vendors": {
                "openai": { "scheduler": { "websocket_enabled": true } }
            },
            "codex": { "upstream_transport": "http" }
        });
        assert!(is_responses_websocket_enabled(&explicit_http));
        assert_eq!(resolve_codex_upstream_transport(&explicit_http), "http");
    }

    #[test]
    fn workspace_privacy_is_off_unless_explicitly_enabled() {
        for (routing, enabled) in [
            (json!({}), false),
            (json!({"codex": {"workspace_privacy": {}}}), false),
            (
                json!({"codex": {"workspace_privacy": {"enabled": "true"}}}),
                false,
            ),
            (
                json!({"codex": {"workspace_privacy": {"enabled": true}}}),
                true,
            ),
            (
                json!({"routing": {"codex": {"workspace_privacy": {"enabled": true}}}}),
                true,
            ),
        ] {
            assert_eq!(is_codex_workspace_privacy_enabled(&routing), enabled);
        }
    }

    #[test]
    fn pre_migration_falls_back_to_legacy_flags() {
        assert!(is_responses_websocket_enabled(&json!({})));
        assert!(!is_responses_websocket_enabled(&json!({
            "websocket": { "enabled": false }
        })));
        assert!(!is_responses_websocket_enabled(&json!({
            "codex": { "websocket": { "enabled": false } }
        })));
        assert_eq!(
            resolve_codex_upstream_transport(&json!({
                "codex": { "upstream_transport": "http" }
            })),
            "http"
        );
    }
}
