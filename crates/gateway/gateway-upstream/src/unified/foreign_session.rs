//! Admission for Claude subscription VMs. Caller identity is independent of
//! outbound UUIDs, scheduler seats, the selected account and retry attempts.
use super::UnifiedRequestContext;
use gateway_ir::RoutingFacts;
use gateway_proto::health_probe::is_health_real_bypass;
use gateway_proto::session_identity::{
    canonical_tools_fingerprint, extract_first_user_anchor, static_system_fingerprint,
    unwrap_ws_response_envelope,
};
use gateway_store::{AuthStore, crypto::sha256_hex};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mode {
    #[default]
    Off,
    Observe,
    Enforce,
}

impl Mode {
    pub(super) fn resolve(routing: &Value, pool: Option<&str>) -> Self {
        match pool.or_else(|| routing.pointer("/pool/reject_foreign_session")?.as_str()) {
            Some("enforce") => Self::Enforce,
            Some("observe") => Self::Observe,
            _ => Self::Off,
        }
    }
}

fn is_compact_summary(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with(
        "This session is being continued from a previous conversation that ran out of context.",
    ) || (text.starts_with("<system-reminder")
        && text
            .split_once('>')
            .is_some_and(|(tag, _)| tag.contains("data-role=\"compact-summary\"")))
}

// Inspect message positions only. A tool declaration, system instructions or
// example JSON in user text are not evidence that the tool has run.
fn history_item(item: &Value) -> bool {
    if let Some(s) = item.as_str() {
        return is_compact_summary(s);
    }
    if item
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| {
            ["assistant", "model", "tool", "function"]
                .iter()
                .any(|r| role.eq_ignore_ascii_case(r))
        })
    {
        return true;
    }
    if matches!(
        item.get("type").and_then(Value::as_str),
        Some(
            "thinking"
                | "redacted_thinking"
                | "reasoning"
                | "tool_use"
                | "tool_result"
                | "server_tool_use"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
                | "compaction"
                | "compaction_summary"
                | "compactionSummary"
                | "output_text"
        )
    ) || item.get("functionCall").is_some()
        || item.get("functionResponse").is_some()
        || item
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(is_compact_summary)
    {
        return true;
    }
    ["content", "parts"]
        .iter()
        .filter_map(|k| item.get(*k))
        .any(|content| {
            content.as_array().map_or_else(
                || history_item(content),
                |parts| parts.iter().any(history_item),
            )
        })
}

fn has_history(body: &Value) -> bool {
    let (body, outer) = unwrap_ws_response_envelope(body);
    [Some(body), outer].into_iter().flatten().any(|obj| {
        obj.get("previous_response_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || ["messages", "input", "contents"]
                .iter()
                .filter_map(|k| obj.get(*k))
                .any(|items| {
                    items
                        .as_array()
                        .map_or_else(|| history_item(items), |a| a.iter().any(history_item))
                })
    })
}

fn identity(ctx: &UnifiedRequestContext, body: &Value, caller: Option<&str>) -> Option<String> {
    let owner = ctx
        .api_key
        .owner_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (scope, id) = owner.map_or(("key", ctx.api_key.id.as_str()), |id| ("user", id));
    if id.is_empty() {
        return None;
    }
    // Reuse the scheduler's normalized anchor even for a short initial user
    // turn. The scheduling key itself changes across keys, pools and probes.
    let material = match caller.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sid) => serde_json::json!([scope, id, "explicit", sid]),
        None => {
            let (eff, _) = unwrap_ws_response_envelope(body);
            let (_, first) = extract_first_user_anchor(body);
            if first.is_empty() {
                return None;
            }
            serde_json::json!([
                scope,
                id,
                "derived",
                static_system_fingerprint(eff),
                canonical_tools_fingerprint(eff),
                first
            ])
        }
    };
    Some(sha256_hex(material.to_string().as_bytes()))
}

const STORE_TIMEOUT: Duration = Duration::from_secs(2);

/// A ticket belongs to the successful attempt only. Never confirm a history
/// miss, even when observe mode allowed its response through.
#[derive(Debug)]
pub(super) struct Confirmation {
    digest: String,
    days: i32,
}

impl Confirmation {
    pub(super) async fn commit(&self, store: &dyn AuthStore) {
        if !matches!(
            tokio::time::timeout(
                STORE_TIMEOUT,
                store.confirm_claude_session(&self.digest, self.days)
            )
            .await,
            Ok(Ok(()))
        ) {
            // Do not replay a successful upstream call on a storage fault.
            tracing::warn!("Failed to persist Claude session trust");
        }
    }
}

#[derive(Debug)]
pub(super) enum Decision {
    Allow(Option<Confirmation>),
    Observe(&'static str),
    Reject,
    Unavailable,
}

pub(super) struct Check<'a> {
    pub ctx: &'a UnifiedRequestContext,
    pub facts: &'a RoutingFacts,
    pub body: &'a Value,
    pub routing: &'a Value,
    pub caller: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub is_auxiliary: bool,
}

impl Check<'_> {
    pub(super) async fn evaluate(&self, mode: Mode, store: &dyn AuthStore) -> Decision {
        if mode == Mode::Off {
            return Decision::Allow(None);
        }
        let days = match self
            .routing
            .pointer("/pool/foreign_session_retention_days")
            .and_then(Value::as_i64)
        {
            Some(n @ (7 | 30 | 90 | 180)) => n as i32,
            _ => 0,
        };
        let history = has_history(self.body);
        let official = self.facts.client_origin.is_verified_official_cc();
        let auxiliary = self.is_auxiliary;
        // Cached probes and warmups already short-circuit before scheduling.
        // A real user greeting ("hello", "你好") can match the loose probe
        // classifier, so only explicit probe traffic skips registration here.
        if !history && (auxiliary || is_health_real_bypass(&self.ctx.headers)) {
            return Decision::Allow(None);
        }

        let digest = identity(self.ctx, self.body, self.caller);
        if !history {
            return Decision::Allow(digest.map(|digest| Confirmation { digest, days }));
        }
        // Parent hints alone must never establish trust. Only verified Claude
        // Code subrequests may reuse an existing record in the same scope.
        let parent = self
            .parent
            .filter(|_| official)
            .and_then(|p| identity(self.ctx, self.body, Some(p)))
            .filter(|p| Some(p) != digest.as_ref());
        for key in digest.into_iter().chain(parent) {
            match tokio::time::timeout(STORE_TIMEOUT, store.claude_session_known(&key, days)).await
            {
                Ok(Ok(true)) => {
                    return Decision::Allow(
                        (!auxiliary).then_some(Confirmation { digest: key, days }),
                    );
                }
                Ok(Ok(false)) => (),
                _ => {
                    return if mode == Mode::Enforce {
                        Decision::Unavailable
                    } else {
                        Decision::Observe("lookup_failed")
                    };
                }
            }
        }
        if mode == Mode::Enforce {
            Decision::Reject
        } else {
            Decision::Observe("unknown_history")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_protocol_history_without_matching_tool_schemas_or_plain_text() {
        for body in [
            json!({"messages":[{"role":"user","content":"one"},{"role":"assistant","content":"two"}]}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","content":"done"}]}]}),
            json!({"input":[{"type":"function_call_output"}]}),
            json!({"contents":[{"role":"model","parts":[{"text":"hello"}]}]}),
            json!({"input":[{"type":"compaction"}]}),
            json!({"previous_response_id":"resp_123"}),
            json!({"messages":[{"role":"user","content":"This session is being continued from a previous conversation that ran out of context. Summary ..."}]}),
        ] {
            assert!(has_history(&body), "{body}");
        }
        for body in [
            json!({"tools":[{"type":"function","name":"tool_result"}],"messages":[{"role":"user","content":"What is assistant?"}]}),
            json!({"messages":[{"role":"user","content":"first"},{"role":"user","content":"second"}]}),
            json!({"input":"a fresh prompt"}),
        ] {
            assert!(!has_history(&body), "{body}");
        }
    }

    #[test]
    fn pool_overrides_default_to_inheritance() {
        assert_eq!(Mode::resolve(&json!({}), None), Mode::Off);
        let routing = json!({"pool":{"reject_foreign_session":"enforce"}});
        assert_eq!(Mode::resolve(&routing, None), Mode::Enforce);
        assert_eq!(Mode::resolve(&routing, Some("observe")), Mode::Observe);
        assert_eq!(Mode::resolve(&routing, Some("off")), Mode::Off);
    }
}
