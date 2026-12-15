//! `gateway-platform` — Strongly-typed native outbound struct fillers (`PlatformBuilder`),
//! symmetric upstream event decoders (`UpstreamEventDecoder`), and TTL-bounded feature
//! downgrade memory (`UnfitFeatureCache`, default 30m TTL).

pub mod api_direct;
pub mod cc_native;
pub mod codex_oauth;
pub mod gemini_native;
pub mod google_interactions;

use compact_str::CompactString;
use dashmap::DashMap;
use gateway_ir::{AttemptDraft, FlatStreamEvent, SlotContext};
use http::HeaderMap;
use serde::Serialize;
use serde_json::Value;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Default TTL for [`UnfitFeatureCache`] entries (30 minutes, preventing permanent downgrade).
pub const DEFAULT_UNFIT_FEATURE_TTL: Duration = Duration::from_secs(30 * 60);

/// Default capacity ceiling for [`UnfitFeatureCache`] to bound memory growth.
pub const DEFAULT_UNFIT_CACHE_MAX_ENTRIES: usize = 8_192;

#[derive(Debug, Error)]
pub enum BuildError {
    #[error("invalid draft for target platform: {0}")]
    InvalidDraft(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("platform builder not yet implemented: {0}")]
    Unimplemented(&'static str),
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("invalid upstream JSON frame: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("malformed upstream stream frame: {0}")]
    MalformedFrame(String),
    #[error("upstream decoder not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Strongly-typed outbound request produced by [`PlatformBuilder::fill`].
#[derive(Clone, Debug)]
pub struct OutboundRequest<P> {
    pub payload: P,
    pub headers: HeaderMap,
    pub endpoint_path: CompactString,
    /// Optional kernel UDS envelope metadata (e.g. `crag_prompt_spec` v1, `kin-codex-kernel`
    /// `account{ref,env_generation}`, or `CRAGGemini` `system_prompt_mode`).
    pub transport_envelope: Option<Value>,
}

/// Step 4 strongly-typed platform filler (maps a clean [`AttemptDraft`] 1:1 into native structs).
pub trait PlatformBuilder: Send + Sync {
    type NativePayload: Serialize + Send + Sync;

    fn builder_name(&self) -> &'static str;

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError>;
}

/// Step 5 upstream SSE / UDS event decoder (converts vendor stream frames into 17 canonical
/// [`FlatStreamEvent`]s).
pub trait UpstreamEventDecoder: Send {
    fn decoder_name(&self) -> &'static str;

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError>;

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        let _ = out;
        Ok(())
    }
}

/// Distinguishes retryable unknown-field / strict-schema capabilities (eligible for TTL caching)
/// from caller value errors (which must be forwarded directly without poisoning the cache).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum UnfitFeatureKey {
    /// Upstream rejected an unknown parameter or beta field for `(target_scope, model)`.
    UnsupportedField {
        target_scope: CompactString,
        model: CompactString,
        field_name: CompactString,
    },
    /// Codex / Responses upstream returned 400 `Unsatisfiable schema` -> retry with `strict: false`.
    UnsatisfiableToolSchema {
        target_scope: CompactString,
        tool_signature_hash: CompactString,
    },
    /// Account/slot rejected a specific beta header/capability.
    RejectedBeta {
        target_scope: CompactString,
        beta_token: CompactString,
    },
}

/// Thread-safe, TTL-expiring capability downgrade memory (default 30m TTL).
#[derive(Debug)]
pub struct UnfitFeatureCache {
    ttl: Duration,
    max_entries: usize,
    entries: DashMap<UnfitFeatureKey, Instant>,
}

impl Default for UnfitFeatureCache {
    fn default() -> Self {
        Self::new(DEFAULT_UNFIT_FEATURE_TTL)
    }
}

impl UnfitFeatureCache {
    pub fn new(ttl: Duration) -> Self {
        Self::with_capacity(ttl, DEFAULT_UNFIT_CACHE_MAX_ENTRIES)
    }

    pub fn with_capacity(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(16),
            entries: DashMap::new(),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Marks `key` as unfit until `now + self.ttl`.
    pub fn mark_unfit_at(&self, key: UnfitFeatureKey, now: Instant) {
        if self.entries.len() >= self.max_entries {
            self.evict_expired_at(now);
            if self.entries.len() >= self.max_entries {
                if let Some(first_key) = self.entries.iter().next().map(|r| r.key().clone()) {
                    self.entries.remove(&first_key);
                }
            }
        }
        self.entries.insert(key, now + self.ttl);
    }

    pub fn mark_unfit(&self, key: UnfitFeatureKey) {
        self.mark_unfit_at(key, Instant::now());
    }

    /// Returns true if `key` is currently marked unfit and has not expired as of `now`.
    pub fn is_unfit_at(&self, key: &UnfitFeatureKey, now: Instant) -> bool {
        if let Some(entry) = self.entries.get(key) {
            if *entry.value() > now {
                return true;
            }
            drop(entry);
            self.entries.remove_if(key, |_, exp| *exp <= now);
        }
        false
    }

    pub fn is_unfit(&self, key: &UnfitFeatureKey) -> bool {
        self.is_unfit_at(key, Instant::now())
    }

    pub fn evict_expired_at(&self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, expires_at| *expires_at > now);
        before.saturating_sub(self.entries.len())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfit_feature_cache_honors_30m_ttl_and_expires_cleanly() {
        let cache = UnfitFeatureCache::default();
        assert_eq!(cache.ttl(), Duration::from_secs(30 * 60));

        let t0 = Instant::now();
        let key = UnfitFeatureKey::UnsupportedField {
            target_scope: CompactString::const_new("codex_vm"),
            model: CompactString::const_new("gpt-5.2-codex"),
            field_name: CompactString::const_new("reasoning_effort"),
        };

        cache.mark_unfit_at(key.clone(), t0);
        assert!(cache.is_unfit_at(&key, t0 + Duration::from_secs(29 * 60 + 59)));
        assert!(!cache.is_unfit_at(&key, t0 + Duration::from_secs(30 * 60)));
        assert!(cache.is_empty());
    }

    #[test]
    fn cc_native_payload_locks_exact_11_top_level_keys_order() {
        use crate::cc_native::CcNativeMessagesPayload;
        use serde_json::json;

        let payload = CcNativeMessagesPayload {
            model: "claude-sonnet-4-6".to_owned(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            system: Some(vec![json!({"type": "text", "text": "sys"})]),
            tools: Some(vec![]),
            metadata: Some(json!({"user_id": "{}"})),
            max_tokens: 16384,
            thinking: Some(json!({"type": "adaptive"})),
            context_management: Some(json!({})),
            output_config: Some(json!({"effort": "medium"})),
            diagnostics: Some(json!({})),
            stream: true,
            ..Default::default()
        };

        let raw_json = serde_json::to_string(&payload).unwrap();
        let expected_order = [
            "\"model\":",
            "\"messages\":",
            "\"system\":",
            "\"tools\":",
            "\"metadata\":",
            "\"max_tokens\":",
            "\"thinking\":",
            "\"context_management\":",
            "\"output_config\":",
            "\"diagnostics\":",
            "\"stream\":",
        ];
        let mut prev_pos = 0usize;
        for (i, marker) in expected_order.iter().enumerate() {
            let pos = raw_json
                .find(marker)
                .unwrap_or_else(|| panic!("missing key #{i} ({marker}) in {raw_json}"));
            assert!(
                pos >= prev_pos,
                "key {marker} serialized out of 2.1.337 wire order in {raw_json}"
            );
            prev_pos = pos;
        }
    }

    #[test]
    fn c2_codex_oauth_vs_openai_api_direct_payloads_stay_physically_distinct() {
        use crate::api_direct::OpenAiApiDirectPayload;
        use crate::codex_oauth::CodexOAuthPayload;
        use serde_json::json;

        let codex = CodexOAuthPayload {
            model: "gpt-5.2-codex".to_owned(),
            instructions: Some("inst".to_owned()),
            input: vec![json!({"type": "message", "role": "user", "content": []})],
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning: None,
            text: None,
            service_tier: Some("priority".to_owned()),
            prompt_cache_key: None,
            include: vec![],
            store: false,
            stream: true,
        };
        let codex_str = serde_json::to_string(&codex).unwrap();
        assert!(!codex_str.contains("temperature"));
        assert!(!codex_str.contains("max_tokens"));

        let direct = OpenAiApiDirectPayload::Responses {
            model: "gpt-5.2".to_owned(),
            instructions: None,
            input: vec![],
            tools: vec![],
            tool_choice: None,
            temperature: Some(0.4),
            top_p: Some(0.9),
            max_output_tokens: Some(4096),
            reasoning: None,
            stream: false,
        };
        let direct_str = serde_json::to_string(&direct).unwrap();
        assert!(direct_str.contains("\"temperature\":0.4"));
        assert!(direct_str.contains("\"max_output_tokens\":4096"));
        assert!(direct_str.contains("\"stream\":false"));
    }
}
