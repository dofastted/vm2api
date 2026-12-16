//! Short-lived proof of a large upstream cache read. Never store prompt text.
use super::estimate_value_tokens;
use compact_str::CompactString;
use gateway_ir::FlatUsage;
use parking_lot::Mutex;
use scheduler_proto::VerifiedQuotaRead;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const TTL_MS: u64 = 300_000;
const CAPACITY: usize = 8192;
type DigestKey = [u8; 32];

#[derive(Clone)]
struct Entry {
    scope: DigestKey,
    started_ms: u64,
    // Keep a miss as a watermark so a slower, older hit cannot resurrect it.
    hit: Option<(usize, DigestKey, VerifiedQuotaRead)>,
}

// Fixed-size, direct-mapped cache. A collision can only lose a discount.
#[derive(Default)]
pub(crate) struct QuotaReads(Mutex<Vec<Option<Entry>>>);

impl QuotaReads {
    fn index(scope: &DigestKey) -> usize {
        usize::from(u16::from_le_bytes([scope[0], scope[1]])) % CAPACITY
    }

    fn get(&self, scope: &DigestKey) -> Option<Entry> {
        self.0
            .lock()
            .get(Self::index(scope))?
            .as_ref()
            .filter(|e| &e.scope == scope)
            .cloned()
    }

    fn put(&self, entry: Entry) {
        let mut slots = self.0.lock();
        if slots.is_empty() {
            slots.resize_with(CAPACITY, || None);
        }
        let slot = &mut slots[Self::index(&entry.scope)];
        if slot.as_ref().is_some_and(|old| {
            old.started_ms > entry.started_ms
                || (old.started_ms == entry.started_ms && old.hit.is_none())
        }) {
            return;
        }
        *slot = Some(entry);
    }
}

fn digest(value: &impl serde::Serialize) -> Option<DigestKey> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, value).ok()?;
    Some(hash.finalize().into())
}

fn prefix(body: &Value, messages: &[Value]) -> Option<DigestKey> {
    digest(&(
        body.get("tools"),
        body.get("system"),
        body.get("tool_choice"),
        body.get("thinking"),
        body.get("output_config"),
        body.get("cache_control"),
        messages,
    ))
}

pub(super) struct QuotaTurn {
    scope: DigestKey,
    count: usize,
    prefix: DigestKey,
    threshold: u64,
    pub(super) read: Option<VerifiedQuotaRead>,
}

impl QuotaTurn {
    pub(super) fn prepare(
        store: &QuotaReads,
        scope: &impl serde::Serialize,
        body: &Value,
        threshold: u64,
        now_ms: u64,
    ) -> Option<Self> {
        let messages = body.get("messages")?.as_array()?;
        let count = messages.len().checked_sub(1)?;
        if count == 0 || !messages[..count].iter().any(|m| m["role"] == "assistant") {
            return None;
        }
        let scope = digest(scope)?;
        // Recount the prior final message: clients can move its cache marker.
        let current = prefix(body, &messages[..count])?;
        let read = store.get(&scope).and_then(|entry| {
            let (n, expected, mut read) = entry.hit?;
            if n > count || now_ms < entry.started_ms || now_ms >= read.expires_at_ms {
                return None;
            }
            let actual = if n == count {
                current
            } else {
                prefix(body, &messages[..n])?
            };
            if expected != actual {
                return None;
            }
            read.uncached_tokens = messages[n..].iter().fold(read.uncached_tokens, |total, m| {
                total.saturating_add(estimate_value_tokens(m))
            });
            (read.uncached_tokens < threshold).then_some(read)
        });
        Some(Self {
            scope,
            count,
            prefix: current,
            threshold,
            read,
        })
    }

    pub(super) fn dispatch(
        &self,
        store: &Arc<QuotaReads>,
        node_key: &CompactString,
        account_id: &CompactString,
        started_ms: u64,
    ) -> PendingRead {
        PendingRead {
            store: Arc::clone(store),
            scope: self.scope,
            count: self.count,
            prefix: self.prefix,
            threshold: self.threshold,
            node_key: node_key.clone(),
            account_id: account_id.clone(),
            started_ms,
        }
    }
}

/// Dropping this without a verified completion (including partial SSE) leaves
/// the preceding verified read intact, without refreshing its lifetime.
pub(super) struct PendingRead {
    store: Arc<QuotaReads>,
    scope: DigestKey,
    count: usize,
    prefix: DigestKey,
    threshold: u64,
    node_key: CompactString,
    account_id: CompactString,
    started_ms: u64,
}

impl PendingRead {
    pub(super) fn finish(self, usage: FlatUsage) {
        let writes = usage.cache_creation_input_tokens.unwrap_or_default().max(
            usage
                .cache_creation_5m_tokens
                .unwrap_or_default()
                .saturating_add(usage.cache_creation_1h_tokens.unwrap_or_default()),
        );
        let hit = usage.input_tokens.and_then(|input| {
            let uncached_tokens = input.saturating_add(writes);
            (usage.cache_read_input_tokens? >= self.threshold && uncached_tokens < self.threshold)
                .then_some((
                    self.count,
                    self.prefix,
                    VerifiedQuotaRead {
                        node_key: self.node_key,
                        account_id: self.account_id,
                        expires_at_ms: self.started_ms.saturating_add(TTL_MS),
                        uncached_tokens,
                    },
                ))
        });
        self.store.put(Entry {
            scope: self.scope,
            started_ms: self.started_ms,
            hit,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interrupted_turn_preserves_only_the_last_verified_prefix_until_expiry() {
        let store = Arc::new(QuotaReads::default());
        let body = json!({"system":"instructions", "messages":[
            {"role":"user","content":"a".repeat(360_000)}, {"role":"assistant","content":"ok"},
            {"role":"user","content":"start"}
        ]});
        let prepare =
            |body: &Value, now| QuotaTurn::prepare(&store, &"scope", body, 100_000, now).unwrap();
        let turn = prepare(&body, 1);
        assert!(turn.read.is_none());
        let dispatch =
            |turn: &QuotaTurn, at| turn.dispatch(&store, &"claude_vm:v".into(), &"a".into(), at);
        let hit = FlatUsage {
            input_tokens: Some(10),
            cache_read_input_tokens: Some(120_000),
            cache_creation_5m_tokens: Some(45),
            ..Default::default()
        };
        dispatch(&turn, 1).finish(hit);
        let mut next = body.clone();
        next["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":"ok"}),
            json!({"role":"user","content":"continue"}),
        ]);
        let follow = prepare(&next, 2);
        drop(dispatch(&follow, 3));
        let read = prepare(&next, TTL_MS).read.unwrap();
        assert_eq!(read.expires_at_ms, TTL_MS + 1);
        assert_eq!(
            read.uncached_tokens,
            55 + next["messages"].as_array().unwrap()[2..]
                .iter()
                .map(estimate_value_tokens)
                .sum::<u64>()
        );
        assert!(prepare(&next, TTL_MS + 1).read.is_none());
        assert!(
            QuotaTurn::prepare(&store, &"another-key", &next, 100_000, 4)
                .unwrap()
                .read
                .is_none()
        );
        for field in [
            "system",
            "tools",
            "tool_choice",
            "thinking",
            "output_config",
        ] {
            let mut changed = next.clone();
            changed[field] = json!("changed");
            assert!(prepare(&changed, 4).read.is_none());
        }
        next["messages"][4]["content"] = json!("长".repeat(100_000));
        assert!(prepare(&next, 4).read.is_none());
        dispatch(&turn, 7).finish(FlatUsage::default());
        dispatch(&turn, 6).finish(hit);
        assert!(prepare(&body, 8).read.is_none());
        dispatch(&turn, 9).finish(FlatUsage {
            cache_creation_input_tokens: Some(100_000),
            ..hit
        });
        assert!(prepare(&body, 10).read.is_none());
    }
}
