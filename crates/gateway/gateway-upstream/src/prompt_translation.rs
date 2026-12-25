//! Data-plane hook of the optional `claude-translation` plugin.
//!
//! The gateway knows only this trait. The plugin lives in its own crate, stays off until an
//! administrator switches it on, and is attached by the binary. With nothing attached, or while
//! the plugin is disabled, a request is not looked at.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, FlatItem, NormalizedFlatRequest};

/// Which traffic the plugin is asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTranslationScope<'a> {
    /// The request is bound for a managed Claude Code slot: the only upstream the plugin serves.
    pub claude_slot: bool,
    /// Only the Anthropic protocol carries typed `AskUserQuestion` answers.
    pub anthropic_inbound: bool,
    /// Opaque internal ID of the inbound API key. Never the presented credential.
    pub api_key_id: Option<&'a str>,
    /// ID of the slot, and so of the Claude account, that serves the attempt.
    pub account_id: Option<&'a str>,
}

/// The gateway's time for the request being translated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTranslationBudget {
    /// When the gateway gives up on the request.
    pub deadline: Instant,
    /// The time the gateway allowed from receiving the request to `deadline`.
    pub total_ms: u64,
}

/// The slot's data boundary, when its native redaction is on: answers `true` when `text`
/// carries content the deployment's redactor would mask, meaning it may not be sent to the
/// third-party translation provider. `None` when the slot's redaction is off.
pub type RedactionFilter<'a> = Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>;

/// The same boundary in the owned form the reply side needs: the stream task keeps its handle
/// past the call, so the borrowed [`RedactionFilter`] cannot cross. Structurally identical to
/// the plugin's own owned alias — the binary hands the same closure to both.
pub type OwnedFilter = std::sync::Arc<dyn for<'a> Fn(&'a str) -> bool + Send + Sync>;

/// What the plugin did with a request.
#[derive(Clone)]
pub enum PromptTranslation {
    /// The plugin is off, or the current turn needed no translation.
    Untouched,
    /// Items were rewritten; the request's derived facts are stale until `after_parse()` runs.
    Changed,
    /// The request was rewritten and its response is to carry a bilingual transcript: the
    /// append-translator of #4058's reply side. The gateway runs it over the answer's text
    /// blocks (streaming and non-streaming) after the answer is committed; the first byte
    /// of the English answer never waits on it.
    ChangedWithReply {
        /// Feeds one text block; returns the appended segment (see the trait below).
        translator: Arc<dyn ReplyInjection>,
    },
    /// 工具回合无需改写请求，但最终答复仍需翻译。不能因此重跑 `after_parse()`。
    ReplyOnly { translator: Arc<dyn ReplyInjection> },
    /// The plugin is configured to fail closed: the request must not be forwarded.
    Rejected {
        code: &'static str,
        reason: &'static str,
    },
}

impl PromptTranslation {
    pub(crate) fn into_reply(self) -> Option<Arc<dyn ReplyInjection>> {
        match self {
            Self::ChangedWithReply { translator } | Self::ReplyOnly { translator } => {
                Some(translator)
            }
            Self::Untouched | Self::Changed | Self::Rejected { .. } => None,
        }
    }
}

impl std::fmt::Debug for PromptTranslation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Untouched => f.write_str("Untouched"),
            Self::Changed => f.write_str("Changed"),
            Self::ChangedWithReply { .. } => f.write_str("ChangedWithReply"),
            Self::ReplyOnly { .. } => f.write_str("ReplyOnly"),
            Self::Rejected { code, reason } => f
                .debug_struct("Rejected")
                .field("code", code)
                .field("reason", reason)
                .finish(),
        }
    }
}

impl PartialEq for PromptTranslation {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Untouched, Self::Untouched) => true,
            (Self::Changed, Self::Changed) => true,
            // Two translators are the same request's only if they are the same object.
            (
                Self::ChangedWithReply { translator: a },
                Self::ChangedWithReply { translator: b },
            )
            | (Self::ReplyOnly { translator: a }, Self::ReplyOnly { translator: b }) => {
                Arc::ptr_eq(a, b)
            }
            (Self::Rejected { code: a, .. }, Self::Rejected { code: b, .. }) => a == b,
            _ => false,
        }
    }
}

impl Eq for PromptTranslation {}

/// The response side of the `claude-translation` plugin, as the gateway sees it. The
/// implementation (the plugin crate) owns the provider, the per-request attempt budget and
/// the echo block; the gateway owns where in the answer the injection runs.
#[async_trait]
pub trait ReplyInjection: Send + Sync {
    /// 默认延续逐块翻译；仅最终轮模式需等到确认正常结束。
    fn final_only(&self) -> bool {
        false
    }

    /// The echo block to inject ahead of the first upstream block; empty when there is
    /// none. Asked once, before the stream starts.
    fn echo(&self) -> String;
    /// The translation of one English text block, or an empty string when the block passes
    /// through unchanged. The implementation bounds itself and returns empty on failure,
    /// timeout or cancellation; dropping the future aborts the provider call.
    async fn translate(&self, text: &str, cancelled: bool) -> String;
    /// The verified segment (#4058's annotation format, implementation-defined) that carries
    /// `translated` behind `shown`. Both are the exact text the client receives: the next
    /// request verifies the segment against what the client stored.
    fn segment(&self, shown: &str, translated: &str) -> String;
}

/// The `claude-translation` plugin, as the gateway sees it.
#[async_trait]
pub trait PromptTranslator: Send + Sync {
    /// Whether requests are translated at all. Answered from a snapshot; nothing is locked.
    fn enabled(&self) -> bool;
    /// The direction `scope` is translated in, `None` for no translation. A failover onto an
    /// account with another direction has to start over from the original request.
    fn direction(&self, scope: PromptTranslationScope<'_>) -> Option<&'static str>;
    /// Rewrite the current user turn of `items` in place. History, tool calls, tool results and
    /// read-only assets are the plugin's to leave alone. `redaction` is the slot's data
    /// boundary: text it rejects may not leave to the provider.
    async fn translate(
        &self,
        items: &mut [FlatItem],
        scope: PromptTranslationScope<'_>,
        budget: PromptTranslationBudget,
        redaction: RedactionFilter<'_>,
        // The same boundary in an owned form, for the reply side the outcome carries: the
        // stream task outlives this call. `None` when the slot's redaction is off.
        reply_filter: Option<OwnedFilter>,
    ) -> PromptTranslation;
}

/// The direction in force for an attempt, `None` when the request goes out as typed.
pub(crate) fn prompt_direction(
    translator: Option<&Arc<dyn PromptTranslator>>,
    scope: PromptTranslationScope<'_>,
) -> Option<&'static str> {
    translator
        .filter(|_| scope.claude_slot)
        .and_then(|translator| translator.direction(scope))
}

/// Step 2b: let the plugin rewrite the current user turn of an already normalised request.
pub(crate) async fn translate_prompt(
    translator: Option<&Arc<dyn PromptTranslator>>,
    parsed: &mut NormalizedFlatRequest,
    scope: PromptTranslationScope<'_>,
    budget: PromptTranslationBudget,
    redaction: RedactionFilter<'_>,
    reply_filter: Option<OwnedFilter>,
) -> Result<PromptTranslation, CanonicalStreamError> {
    let (Some(translator), true) = (translator, scope.claude_slot) else {
        return Ok(PromptTranslation::Untouched);
    };
    if !translator.enabled() {
        return Ok(PromptTranslation::Untouched);
    }
    let outcome = translator
        .translate(&mut parsed.items, scope, budget, redaction, reply_filter)
        .await;
    // The items changed under the repairs and facts `after_parse()` derived from them.
    if matches!(
        outcome,
        PromptTranslation::Changed | PromptTranslation::ChangedWithReply { .. }
    ) {
        parsed.after_parse();
    }
    if let PromptTranslation::Rejected { code, reason } = &outcome {
        return Err(CanonicalStreamError {
            code: CompactString::from(*code),
            message: format!("claude-translation plugin rejected the request: {code} ({reason})"),
            status: 503,
            retryable: false,
            is_context_length_exceeded: false,
        });
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{FlatBlock, FlatRole};

    struct Recorder {
        enabled: bool,
        outcome: PromptTranslation,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl PromptTranslator for Recorder {
        fn enabled(&self) -> bool {
            self.enabled
        }

        fn direction(&self, scope: PromptTranslationScope<'_>) -> Option<&'static str> {
            match scope.account_id {
                Some("tw") => Some("s2t"),
                _ => self.enabled.then_some("zh-en"),
            }
        }

        async fn translate(
            &self,
            items: &mut [FlatItem],
            _scope: PromptTranslationScope<'_>,
            _budget: PromptTranslationBudget,
            redaction: RedactionFilter<'_>,
            _reply_filter: Option<OwnedFilter>,
        ) -> PromptTranslation {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // A real plugin asks before text leaves to the provider.
            if let Some(blocks) = redaction
                && blocks("anything")
            {
                return PromptTranslation::Rejected {
                    code: "translation_redaction_blocked",
                    reason: "translation_redaction_blocked",
                };
            }
            // The fake plugin translates the current turn only, like the real one.
            if self.outcome == PromptTranslation::Changed
                && let Some(FlatItem {
                    role: FlatRole::User,
                    block: FlatBlock::Text { text, .. },
                    ..
                }) = items.last_mut()
            {
                // The placeholder is something a translation may carry into a turn.
                *text = "Continue [undefined]".to_owned();
            }
            self.outcome.clone()
        }
    }

    fn request() -> NormalizedFlatRequest {
        let mut req = NormalizedFlatRequest {
            items: vec![
                FlatItem::user_text(0, "历史需求"),
                FlatItem::assistant_text(1, "历史回复"),
                FlatItem::user_text(2, "继续"),
            ],
            ..Default::default()
        };
        req.after_parse();
        req
    }

    fn text_of(item: &FlatItem) -> &str {
        let FlatBlock::Text { text, .. } = &item.block else {
            panic!("a text block");
        };
        text
    }

    fn budget() -> PromptTranslationBudget {
        PromptTranslationBudget {
            deadline: Instant::now() + std::time::Duration::from_secs(10),
            total_ms: 10_000,
        }
    }

    #[test]
    fn the_direction_follows_the_account_and_only_claude_slots_have_one() {
        let translator: Arc<dyn PromptTranslator> = Arc::new(Recorder {
            enabled: true,
            outcome: PromptTranslation::Untouched,
            calls: Arc::default(),
        });
        let scope = |claude_slot, account_id| PromptTranslationScope {
            claude_slot,
            anthropic_inbound: true,
            api_key_id: None,
            account_id: Some(account_id),
        };
        let direction = |scope| prompt_direction(Some(&translator), scope);
        assert_eq!(direction(scope(true, "tw")), Some("s2t"));
        assert_eq!(direction(scope(true, "us")), Some("zh-en"));
        assert_eq!(direction(scope(false, "tw")), None);
        assert_eq!(prompt_direction(None, scope(true, "tw")), None);
    }

    #[tokio::test]
    async fn nothing_is_called_for_other_upstreams_or_while_the_plugin_is_off() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let translator: Arc<dyn PromptTranslator> = Arc::new(Recorder {
            enabled: false,
            outcome: PromptTranslation::Changed,
            calls: Arc::clone(&calls),
        });
        let mut req = request();
        let claude = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: true,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        // No plugin attached.
        translate_prompt(None, &mut req, claude, budget(), None, None)
            .await
            .unwrap();
        // Plugin attached but switched off.
        translate_prompt(Some(&translator), &mut req, claude, budget(), None, None)
            .await
            .unwrap();
        // Switched on, but the request goes to a Codex slot.
        let on: Arc<dyn PromptTranslator> = Arc::new(Recorder {
            enabled: true,
            outcome: PromptTranslation::Changed,
            calls: Arc::clone(&calls),
        });
        translate_prompt(
            Some(&on),
            &mut req,
            PromptTranslationScope {
                claude_slot: false,
                anthropic_inbound: false,
                api_key_id: Some("key-1"),
                account_id: Some("slot-1"),
            },
            budget(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(text_of(&req.items[2]), "继续");
    }

    #[tokio::test]
    async fn reply_only_forwards_the_same_handle_without_reparsing() {
        struct Reply;

        #[async_trait]
        impl ReplyInjection for Reply {
            fn echo(&self) -> String {
                panic!("准备请求时不应读取回显")
            }

            async fn translate(&self, _: &str, _: bool) -> String {
                panic!("准备请求时不应翻译回复")
            }

            fn segment(&self, _: &str, _: &str) -> String {
                panic!("准备请求时不应生成展示段")
            }
        }

        let reply: Arc<dyn ReplyInjection> = Arc::new(Reply);
        let plugin: Arc<dyn PromptTranslator> = Arc::new(Recorder {
            enabled: true,
            outcome: PromptTranslation::ReplyOnly {
                translator: Arc::clone(&reply),
            },
            calls: Arc::default(),
        });
        let mut req = request();
        // 仅用作重跑探针：after_parse() 会清除消息块上的 global 标记。
        req.items[0].cache_scope = Some("global".into());
        let original = req.clone();
        let outcome = translate_prompt(
            Some(&plugin),
            &mut req,
            PromptTranslationScope {
                claude_slot: true,
                anthropic_inbound: true,
                api_key_id: Some("key-1"),
                account_id: Some("slot-1"),
            },
            budget(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(req, original);
        assert!(Arc::ptr_eq(&outcome.into_reply().unwrap(), &reply));
    }

    #[tokio::test]
    async fn a_translation_rewrites_only_what_the_plugin_touched_and_a_rejection_is_a_503() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let on = |outcome| -> Arc<dyn PromptTranslator> {
            Arc::new(Recorder {
                enabled: true,
                outcome,
                calls: Arc::clone(&calls),
            })
        };
        let claude = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: true,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        let mut req = request();
        translate_prompt(
            Some(&on(PromptTranslation::Untouched)),
            &mut req,
            claude,
            budget(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(text_of(&req.items[2]), "继续");
        translate_prompt(
            Some(&on(PromptTranslation::Changed)),
            &mut req,
            claude,
            budget(),
            None,
            None,
        )
        .await
        .unwrap();
        // The rewritten items went through the request's invariants again: the placeholder is
        // scrubbed exactly as it would have been on the way in. History is not touched.
        assert_eq!(text_of(&req.items[2]), "Continue ");
        assert_eq!(text_of(&req.items[0]), "历史需求");
        let error = translate_prompt(
            Some(&on(PromptTranslation::Rejected {
                code: "translation_auth",
                reason: "translation_auth",
            })),
            &mut req,
            claude,
            budget(),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.code.as_str(), "translation_auth");
        assert!(!error.retryable);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_slot_redaction_boundary_that_blocks_keeps_the_request_original() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let on: Arc<dyn PromptTranslator> = Arc::new(Recorder {
            enabled: true,
            outcome: PromptTranslation::Changed,
            calls: Arc::clone(&calls),
        });
        let claude = PromptTranslationScope {
            claude_slot: true,
            anthropic_inbound: true,
            api_key_id: Some("key-1"),
            account_id: Some("slot-1"),
        };
        let mut req = request();
        // The slot's redactor would mask something in the outbound text: nothing leaves, the
        // request continues in its original language.
        let blocks = |_: &str| true;
        let error = translate_prompt(Some(&on), &mut req, claude, budget(), Some(&blocks), None)
            .await
            .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.code.as_str(), "translation_redaction_blocked");
        assert_eq!(text_of(&req.items[2]), "继续");
    }
}
