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
/// Verified reads of a 1h-ephemeral prefix stay valid for the cache's own
/// lifetime; a 5-minute TTL would expire mid-pause and re-admit the next turn
/// as a cold request, forcing a cache-rewriting slot switch (#4388).
const TTL_1H_MS: u64 = 3_600_000;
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

// Plain, unescaped UTF-8 strings have exactly the same bytes in compact
// JSON. Reject a whole block on any control, quote or backslash. The
// high-bit mask keeps non-ASCII bytes from borrowing across lanes.
fn plain_json_text(bytes: &[u8]) -> bool {
    const ONE: u128 = u128::from_le_bytes([1; 16]);
    const HIGH: u128 = ONE * 128;
    let (words, tail) = bytes.as_chunks::<16>();
    for word in words {
        let v = u128::from_le_bytes(*word);
        let low = v & !HIGH;
        let below_space = !(low + ONE * 96);
        let quote = !((low ^ (ONE * 34)) + ONE * 127);
        let slash = !((low ^ (ONE * 92)) + ONE * 127);
        if (below_space | quote | slash) & !v & HIGH != 0 {
            return false;
        }
    }
    !tail.iter().any(|b| matches!(*b, 0..=31 | 34 | 92))
}

fn hash_message(hash: &mut Sha256, value: &Value, depth: u8) -> Option<()> {
    // Inspect only the shallow message/content/text layers. Delegate
    // escaping, numbers and arbitrary nested tool payloads to serde_json.
    match value {
        Value::String(s) if s.len() >= 1024 && plain_json_text(s.as_bytes()) => {
            hash.update(b"\"");
            hash.update(s.as_bytes());
            hash.update(b"\"");
        }
        Value::Object(map) if depth < 3 => {
            hash.update(b"{");
            for (i, (k, v)) in map.iter().enumerate() {
                if i != 0 {
                    hash.update(b",");
                }
                serde_json::to_writer(&mut *hash, k).ok()?;
                hash.update(b":");
                hash_message(hash, v, depth + 1)?;
            }
            hash.update(b"}");
        }
        Value::Array(items) if depth < 3 => {
            hash.update(b"[");
            for (i, v) in items.iter().enumerate() {
                if i != 0 {
                    hash.update(b",");
                }
                hash_message(hash, v, depth + 1)?;
            }
            hash.update(b"]");
        }
        _ => serde_json::to_writer(hash, value).ok()?,
    }
    Some(())
}

// Preserve the compact JSON tuple byte for byte. A growing conversation
// needs two prefix proofs, but only one serialization of its shared history.
fn prefixes(
    body: &Value,
    messages: &[Value],
    prior: Option<usize>,
) -> Option<(DigestKey, Option<DigestKey>)> {
    let mut hash = Sha256::new();
    hash.update(b"[");
    for name in [
        "tools",
        "system",
        "tool_choice",
        "thinking",
        "output_config",
        "cache_control",
    ] {
        serde_json::to_writer(&mut hash, &body.get(name)).ok()?;
        hash.update(b",");
    }
    hash.update(b"[");
    let close = |mut state: Sha256| -> DigestKey {
        state.update(b"]]");
        state.finalize().into()
    };
    let mut previous = None;
    for (i, message) in messages.iter().enumerate() {
        if prior == Some(i) {
            previous = Some(close(hash.clone()));
        }
        if i != 0 {
            hash.update(b",");
        }
        hash_message(&mut hash, message, 0)?;
    }
    Some((close(hash), previous))
}

/// Mirrors `effective_api_direct_cache_ttl`'s request scan: a `ttl: "1h"`
/// cache_control marker anywhere in tools/system/messages means the verified
/// read must live as long as the 1h cache, not the 5-minute default.
fn request_cache_ttl_ms(body: &Value, messages: &[Value]) -> u64 {
    let inspect = |cc: Option<&Value>| -> bool {
        cc.and_then(Value::as_object)
            .and_then(|obj| obj.get("ttl"))
            .and_then(Value::as_str)
            .is_some_and(|ttl| ttl.trim() == "1h")
    };
    let one_hour = ["tools", "system"].iter().any(|key| {
        body.get(*key)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|item| inspect(item.get("cache_control"))))
    }) || messages.iter().any(|msg| {
        inspect(msg.get("cache_control"))
            || msg
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| inspect(block.get("cache_control")))
                })
    });
    if one_hour { TTL_1H_MS } else { TTL_MS }
}

pub(super) struct QuotaTurn {
    scope: DigestKey,
    count: usize,
    prefix: DigestKey,
    threshold: u64,
    ttl_ms: u64,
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
        let prior = store
            .get(&scope)
            .and_then(|entry| entry.hit.map(|hit| hit.0));
        let (current, previous) = prefixes(body, &messages[..count], prior)?;
        let ttl_ms = request_cache_ttl_ms(body, &messages[..count]);
        // Re-read the watermark after hashing. A newer miss wins even if
        // the entry observed before serialization was a verified hit.
        let read = store.get(&scope).and_then(|entry| {
            let (n, expected, mut read) = entry.hit?;
            if n > count || now_ms < entry.started_ms || now_ms >= read.expires_at_ms {
                return None;
            }
            let actual = if n == count {
                current
            } else if prior == Some(n) {
                previous?
            } else {
                prefixes(body, &messages[..n], None)?.0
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
            ttl_ms,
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
            ttl_ms: self.ttl_ms,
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
    ttl_ms: u64,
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
                        expires_at_ms: self.started_ms.saturating_add(self.ttl_ms),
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
    fn message_hash_preserves_serde_bytes_across_lanes_and_nested_tools() {
        for i in 0..34 {
            for b in 0..=255u8 {
                let mut bytes = [b'a'; 36];
                bytes[i] = b;
                assert_eq!(plain_json_text(&bytes), !matches!(b, 0..=31 | 34 | 92));
            }
        }
        for suffix in ["\t", "\n", "\\", "\"", "\0", "😀", "中文", "!"] {
            let value = json!({"role":"user","content":[{"type":"text","text":format!("{}{suffix}", "ab中".repeat(1024))},{"tool":{"args":[1,null,true,1.25]}}]});
            let mut hash = Sha256::new();
            hash_message(&mut hash, &value, 0).unwrap();
            assert_eq!(DigestKey::from(hash.finalize()), digest(&value).unwrap());
        }
    }

    #[test]
    fn growing_prefix_matches_independent_json_tuple_proofs() {
        let body = json!({"system":["中文", "a\nb"], "tool_choice":null,
            "tools":[{"name":"x"}], "messages":[{"content":"a".repeat(400_000)},
                {"content":"[\\\"]"}, {"content":[{"id":"tool"}]}]});
        let messages = body["messages"].as_array().unwrap();
        let original = |n: usize| {
            digest(&(
                body.get("tools"),
                body.get("system"),
                body.get("tool_choice"),
                body.get("thinking"),
                body.get("output_config"),
                body.get("cache_control"),
                &messages[..n],
            ))
            .unwrap()
        };
        for n in 0..messages.len() {
            let (current, earlier) = prefixes(&body, messages, Some(n)).unwrap();
            assert_eq!(current, original(messages.len()));
            assert_eq!(earlier, Some(original(n)));
        }
    }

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

    #[test]
    fn one_hour_cache_marker_extends_verified_read_ttl_beyond_five_minutes() {
        // #4388: a 1h-ephemeral prefix survives pauses of 5-60 minutes; a
        // verified read must not expire at the 5-minute default and re-admit
        // the continuing turn as a cold request (forcing a cache rewrite).
        let store = Arc::new(QuotaReads::default());
        let body = json!({
            "system": [{"type":"text","text":"instructions","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "messages":[
                {"role":"user","content":"a".repeat(360_000)}, {"role":"assistant","content":"ok"},
                {"role":"user","content":"start"}
            ]
        });
        let turn = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 1).unwrap();
        assert!(turn.read.is_none());
        let hit = FlatUsage {
            input_tokens: Some(10),
            cache_read_input_tokens: Some(120_000),
            cache_creation_1h_tokens: Some(45),
            ..Default::default()
        };
        turn.dispatch(&store, &"claude_vm:v".into(), &"a".into(), 1)
            .finish(hit);
        let read = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 2)
            .unwrap()
            .read
            .unwrap();
        assert_eq!(read.expires_at_ms, 1 + TTL_1H_MS);
        // A pause past the old 5-minute default keeps the verified read alive.
        let after_pause = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 1 + TTL_MS + 60_000)
            .unwrap()
            .read;
        assert!(after_pause.is_some());
        // ...but not past the 1h cache lifetime.
        assert!(
            QuotaTurn::prepare(&store, &"scope", &body, 100_000, TTL_1H_MS + 2)
                .unwrap()
                .read
                .is_none()
        );
    }

    #[test]
    fn five_minute_default_ttl_applies_without_one_hour_marker() {
        let store = Arc::new(QuotaReads::default());
        let body = json!({"system":"instructions", "messages":[
            {"role":"user","content":"a".repeat(360_000)}, {"role":"assistant","content":"ok"},
            {"role":"user","content":"start"}
        ]});
        let turn = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 1).unwrap();
        let hit = FlatUsage {
            input_tokens: Some(10),
            cache_read_input_tokens: Some(120_000),
            cache_creation_5m_tokens: Some(45),
            ..Default::default()
        };
        turn.dispatch(&store, &"claude_vm:v".into(), &"a".into(), 1)
            .finish(hit);
        let read = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 2)
            .unwrap()
            .read
            .unwrap();
        assert_eq!(read.expires_at_ms, 1 + TTL_MS);
        assert!(
            QuotaTurn::prepare(&store, &"scope", &body, 100_000, TTL_MS + 2)
                .unwrap()
                .read
                .is_none()
        );
    }

    #[test]
    fn one_hour_marker_inside_message_blocks_is_detected() {
        // The 1h marker can also live on a content block of any prefix message,
        // not only on system/tools.
        let store = Arc::new(QuotaReads::default());
        let body = json!({"messages":[
            {"role":"user","content":[
                {"type":"text","text":"a".repeat(360_000),"cache_control":{"type":"ephemeral","ttl":"1h"}}
            ]},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":"start"}
        ]});
        let turn = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 1).unwrap();
        let hit = FlatUsage {
            input_tokens: Some(10),
            cache_read_input_tokens: Some(120_000),
            cache_creation_1h_tokens: Some(45),
            ..Default::default()
        };
        turn.dispatch(&store, &"claude_vm:v".into(), &"a".into(), 1)
            .finish(hit);
        let read = QuotaTurn::prepare(&store, &"scope", &body, 100_000, 2)
            .unwrap()
            .read
            .unwrap();
        assert_eq!(read.expires_at_ms, 1 + TTL_1H_MS);
    }
}
