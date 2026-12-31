use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, FlatItem, NormalizedFlatRequest};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTranslationScope<'a> {
    pub claude_slot: bool,
    pub anthropic_inbound: bool,
    pub api_key_id: Option<&'a str>,
    pub account_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTranslationBudget {
    pub deadline: Instant,
    pub total_ms: u64,
}

pub type RedactionFilter<'a> = Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>;

pub type OwnedFilter = std::sync::Arc<dyn for<'a> Fn(&'a str) -> bool + Send + Sync>;

#[derive(Clone)]
pub enum PromptTranslation {
    /// Plugin is off, or current turn needed no translation.
    Untouched,
    /// Items changed; derived request facts are stale until `after_parse()` runs.
    Changed,
    ChangedWithReply {
        /// Feeds one text block; returns the appended segment.
        translator: Arc<dyn ReplyInjection>,
    },
    /// Tool turn needs reply translation only; must not re-run `after_parse()`.
    ReplyOnly { translator: Arc<dyn ReplyInjection> },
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
            // Translators compare equal only by pointer identity.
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

#[async_trait]
pub trait ReplyInjection: Send + Sync {
    fn final_only(&self) -> bool {
        false
    }

    fn echo(&self) -> String;
    async fn translate(&self, text: &str, cancelled: bool) -> String;
    fn segment(&self, shown: &str, translated: &str) -> String;
}

#[async_trait]
pub trait PromptTranslator: Send + Sync {
    fn enabled(&self) -> bool;
    /// Failover onto an account with a different direction must restart from the original request.
    fn direction(&self, scope: PromptTranslationScope<'_>) -> Option<&'static str>;
    async fn translate(
        &self,
        items: &mut [FlatItem],
        scope: PromptTranslationScope<'_>,
        budget: PromptTranslationBudget,
        redaction: RedactionFilter<'_>,
        reply_filter: Option<OwnedFilter>,
    ) -> PromptTranslation;
}

pub(crate) fn prompt_direction(
    translator: Option<&Arc<dyn PromptTranslator>>,
    scope: PromptTranslationScope<'_>,
) -> Option<&'static str> {
    translator
        .filter(|_| scope.claude_slot)
        .and_then(|translator| translator.direction(scope))
}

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
            if let Some(blocks) = redaction
                && blocks("anything")
            {
                return PromptTranslation::Rejected {
                    code: "translation_redaction_blocked",
                    reason: "translation_redaction_blocked",
                };
            }
            if self.outcome == PromptTranslation::Changed
                && let Some(FlatItem {
                    role: FlatRole::User,
                    block: FlatBlock::Text { text, .. },
                    ..
                }) = items.last_mut()
            {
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
        translate_prompt(None, &mut req, claude, budget(), None, None)
            .await
            .unwrap();
        translate_prompt(Some(&translator), &mut req, claude, budget(), None, None)
            .await
            .unwrap();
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
        let blocks = |_: &str| true;
        let error = translate_prompt(Some(&on), &mut req, claude, budget(), Some(&blocks), None)
            .await
            .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.code.as_str(), "translation_redaction_blocked");
        assert_eq!(text_of(&req.items[2]), "继续");
    }
}
