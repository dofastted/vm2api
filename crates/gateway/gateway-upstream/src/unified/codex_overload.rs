//! Attribute to the dispatch snapshot, never the final successful slot or a later binding.
use gateway_ir::TargetChannel;
use gateway_store::{
    ApiKeyAuthRecord, LogSink, PLATFORM_OWNER_SENTINEL, RequestAttemptRow, VmRuntimeRecord,
};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Only an opted-in Codex hop with a positive upstream receipt can produce an incident.
pub(super) struct CodexReceipt {
    account: compact_str::CompactString,
    owner: Option<compact_str::CompactString>,
}

#[derive(Clone, Debug)]
pub(super) struct CodexOverload {
    account_hash: String,
    code: &'static str,
}

impl CodexReceipt {
    pub(super) fn new(
        routing: &Value,
        channel: TargetChannel,
        headers: &HeaderMap,
        status: StatusCode,
        vm: Option<&VmRuntimeRecord>,
        key: &ApiKeyAuthRecord,
        diagnostics: bool,
    ) -> Option<Self> {
        if channel != TargetChannel::CodexOAuth
            || routing["notify"]["enabled"] != true
            || routing["notify"]["events"]["account_upstream_error_burst"] != true
            || status.as_u16() == 499
            || headers.get("x-kin-upstream-sent")?.as_bytes() != b"1"
        {
            return None;
        }
        // Do not substitute the slot ID, as ordinary request logs do for unbound slots.
        let vm = vm?;
        let account = vm.account_id.as_deref()?.trim();
        if account.is_empty() || account.starts_with("openai:tok:") || account.starts_with("tok:") {
            return None;
        }
        let owner = vm
            .owner_id
            .clone()
            .filter(|id| !id.is_empty())
            .or_else(|| key.resolve_scheduler_owner_scope(diagnostics).0)
            .filter(|id| id.as_str() != PLATFORM_OWNER_SENTINEL);
        Some(Self {
            account: account.into(),
            owner,
        })
    }

    pub(super) fn http_error(self, body: &[u8]) -> Option<CodexOverload> {
        // The HTTP classifier also infers overload from status or message. Only use the
        // original structured code here, before truncating the body for diagnostics.
        let value: Value = serde_json::from_slice(body).ok()?;
        let error = value
            .get("error")
            .filter(|v| !v.is_null())
            .or_else(|| value.pointer("/response/error"))?;
        self.error(
            error
                .get("code")
                .filter(|v| !v.is_null())
                .unwrap_or(&error["type"])
                .as_str()?,
        )
    }

    pub(super) fn error(self, code: &str) -> Option<CodexOverload> {
        let code = [
            "server_is_overloaded",
            "overloaded",
            "overloaded_error",
            "provider_overloaded",
        ]
        .into_iter()
        .find(|candidate| *candidate == code)?;
        // Same JSON tuple as recordCodexOverloadAttempt. A runtime may already supply
        // the canonical usage key instead of the bare ChatGPT account ID.
        let usage_id = if self.account.starts_with("openai:") {
            self.account.to_string()
        } else {
            format!("openai:{}", self.account)
        };
        let bytes = serde_json::to_vec(&("openai", self.owner.as_deref(), usage_id)).ok()?;
        Some(CodexOverload {
            account_hash: hex::encode(Sha256::digest(bytes)),
            code,
        })
    }
}

/// Decorate the existing attempt, never enqueue a second row for the same hop. Keep
/// normal log identities intact. With logging off emit only the notification receipt.
pub(super) fn enqueue_attempt(
    sink: &dyn LogSink,
    mut row: RequestAttemptRow,
    logging: bool,
    overload: Option<&CodexOverload>,
    upstream_body: Option<&str>,
) {
    if let Some(hit) = overload {
        if !logging {
            row = RequestAttemptRow {
                request_id: row.request_id,
                attempt_no: row.attempt_no,
                vm_id: row.vm_id,
                started_at: row.started_at,
                completed_at: row.completed_at,
                upstream_status: row.upstream_status,
                downstream_committed: row.downstream_committed,
                terminal_state: row.terminal_state,
                account_id: Some(hit.account_hash.clone()),
                error_code: Some(hit.code.to_owned()),
                ..Default::default()
            };
        }
        row.error_scope = Some("codex_upstream_overload".to_owned());
    } else if !logging {
        return;
    }
    if overload.is_some() || upstream_body.is_some() {
        let mut details = row
            .error_details_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        if let Some(hit) = overload {
            details["overload_account"] = Value::from(hit.account_hash.clone());
            details["upstream_code"] = Value::from(hit.code);
        }
        if let Some(body) = upstream_body.filter(|_| logging) {
            details["upstream_body"] = Value::from(body);
        }
        row.error_details_json = Some(details.to_string());
    }
    sink.enqueue_attempt(row);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_opt_in_codex_receipt_and_stable_identity() {
        let enabled =
            json!({"notify":{"enabled":true,"events":{"account_upstream_error_burst":true}}});
        let receipt =
            |cfg: &Value, channel, sent: Option<&'static str>, status, account: Option<&str>| {
                let mut headers = HeaderMap::new();
                if let Some(sent) = sent {
                    headers.insert("x-kin-upstream-sent", http::HeaderValue::from_static(sent));
                }
                let vm = VmRuntimeRecord {
                    account_id: account.map(Into::into),
                    ..Default::default()
                };
                CodexReceipt::new(
                    cfg,
                    channel,
                    &headers,
                    StatusCode::from_u16(status).unwrap(),
                    Some(&vm),
                    &ApiKeyAuthRecord::default(),
                    false,
                )
            };
        let codex = TargetChannel::CodexOAuth;
        let acct = Some("acct-test");
        for cfg in [
            json!({}),
            json!({"notify":{"enabled":true}}),
            json!({"notify":{"enabled":false,"events":{"account_upstream_error_burst":true}}}),
        ] {
            assert!(receipt(&cfg, codex, Some("1"), 503, acct).is_none());
        }
        for sent in [None, Some("0"), Some("unknown")] {
            assert!(receipt(&enabled, codex, sent, 503, acct).is_none());
        }
        for id in [
            None,
            Some(" "),
            Some("openai:tok:ephemeral"),
            Some("tok:ephemeral"),
        ] {
            assert!(receipt(&enabled, codex, Some("1"), 503, id).is_none());
        }
        assert!(receipt(&enabled, TargetChannel::GeminiCrag, Some("1"), 503, acct).is_none());
        assert!(receipt(&enabled, codex, Some("1"), 499, acct).is_none());
        let classify = |body: &[u8]| {
            receipt(&enabled, codex, Some("1"), 503, acct)
                .unwrap()
                .http_error(body)
        };
        assert!(classify(br#"{"error":{"message":"server_is_overloaded"}}"#).is_none());
        assert!(
            classify(br#"{"error":{"code":"insufficient_quota","type":"overloaded_error"}}"#)
                .is_none()
        );
        assert!(classify(br#"{"response":{"error":{"type":"overloaded_error"}}}"#).is_some());
    }
}
