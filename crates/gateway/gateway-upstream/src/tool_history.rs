//! Only successful subscription turns establish a baseline. Pending turns live
//! inside the same bounded store so resizing or disabling also evicts them.
use gateway_ir::{AttemptDraft, FlatBlock, FlatItem, FlatUsage, TargetChannel};
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

const MIB: usize = 1 << 20;
const SESSION_LIMIT: usize = 2 * MIB;
const RESULT_LIMIT: usize = 256 * 1024;
const TTL: Duration = Duration::from_secs(3600);
const CLEARED: &str = "[Old tool result content cleared]";
const MIDDLE: &str = "\n\n[... tool result middle pruned ...]\n\n";
type Fingerprint = [u8; 32];

fn digest(value: &[u8]) -> Fingerprint {
    Sha256::digest(value).into()
}

fn pruned(current: &str, original: &str) -> bool {
    if current == CLEARED {
        return true;
    }
    let Some((head, tail)) = current.split_once(MIDDLE) else {
        return false;
    };
    original.starts_with(head)
        && original.ends_with(tail)
        && head.chars().count() == 4096
        && tail.chars().count() == 1024
        && original.chars().count() > 8192
}

// Compare markers only at protocol-defined positions. In particular, a tool
// argument named `cache_control` is user data and must still match exactly.
fn remove_marker(block: &mut Value) {
    if let Some(map) = block.as_object_mut() {
        map.remove("cache_control");
        map.remove("cache_ttl");
    }
}

fn history_digest(items: &[FlatItem]) -> Option<Fingerprint> {
    let mut hash = Sha256::new();
    for item in items {
        let mut item = item.clone();
        item.cache_ttl = None;
        item.cache_scope = None;
        serde_json::to_writer(&mut hash, &item).ok()?;
    }
    Some(hash.finalize().into())
}

// Fingerprint the original message structure before restoration. The second
// digest checks every normalized block, including the recovered tool text.
fn envelope(
    raw: &Value,
    items: &[FlatItem],
    length: Option<usize>,
) -> Option<(usize, Fingerprint)> {
    let messages = raw
        .get("messages")
        .or_else(|| raw.get("input"))
        .or_else(|| raw.get("contents"))?
        .as_array()?;
    let mut prefix = messages.get(..length.unwrap_or(messages.len()))?.to_vec();
    let mut outputs = items.iter().filter_map(|item| match &item.block {
        FlatBlock::ToolResult { output_text, .. } => Some(output_text.as_str()),
        _ => None,
    });
    let mut clear = |value: &mut Value| -> Option<()> {
        let expected = outputs.next()?;
        let text = if value.is_array() {
            if value.as_array()?.len() != 1 || value[0]["type"] != "text" {
                return Some(());
            }
            &mut value[0]["text"]
        } else {
            value
        };
        if text.as_str() == Some(expected) {
            *text = Value::Null;
        }
        Some(())
    };
    for msg in &mut prefix {
        remove_marker(msg);
        if msg["role"] == "tool" {
            clear(msg.get_mut("content")?)?;
        } else if msg["type"] == "function_call_output" {
            clear(msg.get_mut("output")?)?;
        } else if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks {
                remove_marker(block);
                if block["type"] == "tool_result" {
                    clear(block.get_mut("content")?)?;
                }
            }
        } else if let Some(parts) = msg.get_mut("parts").and_then(Value::as_array_mut) {
            for part in parts
                .iter_mut()
                .filter(|v| v.get("functionResponse").is_some())
            {
                clear(part.pointer_mut("/functionResponse/response/output")?)?;
            }
        }
    }
    if outputs.next().is_some() {
        return None;
    }
    let mut header = serde_json::Map::new();
    for (key, value) in raw.as_object()? {
        if matches!(
            key.as_str(),
            "messages"
                | "contents"
                | "input"
                | "max_tokens"
                | "stream"
                | "metadata"
                | "cache_control"
                | "cache_ttl"
        ) {
            continue;
        }
        let mut value = value.clone();
        if matches!(key.as_str(), "tools" | "system")
            && let Some(blocks) = value.as_array_mut()
        {
            blocks.iter_mut().for_each(remove_marker);
        }
        header.insert(key.clone(), value);
    }
    let bytes = serde_json::to_vec(&(header, &prefix)).ok()?;
    Some((prefix.len(), digest(&bytes)))
}

struct Snapshot {
    header: Fingerprint,
    envelope: (usize, Fingerprint),
    history: Fingerprint,
    length: usize,
    results: Vec<(usize, Arc<str>)>,
    previous_tokens: u64,
    shared_bytes: usize,
    bytes: usize,
}

impl Snapshot {
    fn capture(
        header: Fingerprint,
        items: &[FlatItem],
        envelope: Option<(usize, Fingerprint)>,
        previous: Option<&Self>,
    ) -> Option<Self> {
        let mut shared_bytes = 0;
        let mut results = Vec::new();
        let mut bytes = 512;
        for (index, item) in items.iter().enumerate() {
            let FlatBlock::ToolResult {
                output_text,
                attachments,
                ..
            } = &item.block
            else {
                continue;
            };
            if !attachments.is_empty()
                || output_text.is_empty()
                || output_text.len() > RESULT_LIMIT
                || output_text == CLEARED
                || output_text.contains(MIDDLE)
            {
                continue;
            }
            bytes += output_text.len() + 96;
            if bytes > SESSION_LIMIT {
                return None;
            }
            let retained = previous.and_then(|old| {
                let pos = old.results.binary_search_by_key(&index, |(i, _)| *i).ok()?;
                let text = &old.results[pos].1;
                (text.as_ref() == output_text).then(|| text.clone())
            });
            let text = if let Some(text) = retained {
                shared_bytes += text.len();
                text
            } else {
                Arc::from(output_text.as_str())
            };
            results.push((index, text));
        }
        if results.is_empty() {
            return None;
        }
        let history = history_digest(items)?;
        Some(Self {
            header,
            envelope: envelope?,
            previous_tokens: 0,
            shared_bytes,
            history,
            length: items.len(),
            results,
            bytes,
        })
    }

    fn restore(
        &self,
        header: Fingerprint,
        draft: &mut AttemptDraft,
        window: usize,
        raw: &Value,
    ) -> bool {
        if self.header != header || draft.items().len() < self.length {
            return false;
        }
        let mut restored = None;
        for (index, text) in &self.results {
            if let FlatBlock::ToolResult { output_text, .. } = &draft.items()[*index].block
                && pruned(output_text, text)
            {
                let items = restored.get_or_insert_with(|| draft.items().to_vec());
                if let FlatBlock::ToolResult { output_text, .. } = &mut items[*index].block {
                    *output_text = text.to_string();
                }
            }
        }
        let Some(items) = restored else { return false };
        if envelope(raw, &draft.items()[..self.length], Some(self.envelope.0))
            != Some(self.envelope)
        {
            return false;
        }
        if history_digest(&items[..self.length]) != Some(self.history) {
            return false;
        }
        // The last upstream usage already prices old images and documents.
        // Only new expanded content has no safe text-byte upper bound.
        let tail = &items[self.length..];
        if tail.iter().any(|item| match &item.block {
            FlatBlock::Media(_) | FlatBlock::InlineToolOp(_) => true,
            FlatBlock::ToolResult { attachments, .. } => !attachments.is_empty(),
            _ => false,
        }) {
            return false;
        }
        let output = draft
            .params()
            .max_tokens
            .filter(|&n| n > 0)
            .unwrap_or_else(|| gateway_platform::cc_native::native_output_baseline(draft));
        let Ok(added) = serde_json::to_vec(tail) else {
            return false;
        };
        let required = self
            .previous_tokens
            .saturating_add(added.len() as u64)
            .saturating_add(u64::from(output) + 16_384);
        if self.previous_tokens == 0 || required > window as u64 {
            return false;
        }
        *draft.items_mut() = items;
        true
    }
}

struct Entry {
    created: Instant,
    generation: u64,
    committed: Option<Arc<Snapshot>>,
    pending: Option<Snapshot>,
}

#[derive(Default)]
pub(crate) struct History {
    limit: usize,
    generation: u64,
    entries: HashMap<Fingerprint, Entry>,
}

impl History {
    pub(crate) fn configure(&mut self, routing: &Value) {
        let cfg = &routing["compatibility"];
        self.limit = if cfg["preserve_pruned_tool_results"] == true {
            match cfg["tool_result_prune_cache_mib"].as_f64() {
                Some(n) if [16., 32., 64., 128.].contains(&n) => n as usize * MIB,
                _ => 32 * MIB,
            }
        } else {
            0
        };
        self.trim();
    }

    fn trim(&mut self) {
        self.entries
            .retain(|_, entry| entry.created.elapsed() < TTL);
        let size = |entry: &Entry| {
            entry.committed.as_ref().map_or(0, |s| s.bytes)
                + entry
                    .pending
                    .as_ref()
                    .map_or(0, |s| s.bytes - s.shared_bytes)
        };
        let mut bytes = self.entries.values().map(size).sum::<usize>();
        while bytes > self.limit || self.entries.len() > 128 {
            let Some((&key, entry)) = self.entries.iter().min_by_key(|(_, e)| e.created) else {
                break;
            };
            bytes -= size(entry);
            self.entries.remove(&key);
        }
    }
}

pub(crate) struct Pending {
    store: Arc<Mutex<History>>,
    key: Fingerprint,
    generation: u64,
    pub(crate) restored: bool,
}

impl Pending {
    pub(crate) fn commit(self, usage: FlatUsage) {
        let mut store = self.store.lock();
        if let Some(entry) = store.entries.get_mut(&self.key)
            && entry.generation == self.generation
            && entry.created.elapsed() < TTL
        {
            let input = usage
                .input_tokens
                .unwrap_or_default()
                .saturating_add(usage.cache_read_input_tokens.unwrap_or_default())
                .saturating_add(usage.cache_creation_input_tokens.unwrap_or_default());
            entry.committed = entry
                .pending
                .take()
                .filter(|_| input > 0)
                .map(|mut snapshot| {
                    snapshot.previous_tokens =
                        input.saturating_add(usage.output_tokens.unwrap_or_default());
                    Arc::new(snapshot)
                });
            entry.created = Instant::now();
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut store = self.store.lock();
        if let Some(entry) = store.entries.get_mut(&self.key)
            && entry.generation == self.generation
        {
            entry.pending = None;
            if entry.committed.is_none() {
                store.entries.remove(&self.key);
            }
        }
    }
}

fn context_window(model: &str) -> Option<usize> {
    static MODELS: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!(
            "../../../control-plane/vm2-sched-helpers/src/dataplane/model_policy_seed.json"
        ))
        .expect("model policy seed")
    });
    let models = &MODELS["models"];
    let model = model.trim_end_matches("[1m]");
    let entry = models.get(model).or_else(|| {
        models.as_object()?.values().find(|m| {
            m["aliases"]
                .as_array()
                .is_some_and(|a| a.iter().any(|alias| alias == model))
        })
    })?;
    Some(entry["capabilities"]["context_window"].as_u64()? as usize)
}

pub(crate) fn begin(
    store: &Arc<Mutex<History>>,
    draft: &mut AttemptDraft,
    channel: TargetChannel,
    key_id: &str,
    session: Option<&str>,
    raw: &Value,
) -> Option<Pending> {
    if !matches!(
        channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    ) || key_id.is_empty()
        || draft.semantics().is_count_tokens
        || draft.items().len() > 8192
    {
        return None;
    }
    let session = session.filter(|s| !s.trim().is_empty())?;
    let key = digest(&serde_json::to_vec(&(key_id, session)).ok()?);
    let window = context_window(draft.effective_model())?;
    let header = digest(
        &serde_json::to_vec(&(
            draft.effective_model(),
            draft.tool_choice(),
            draft.facts().inbound_proto,
        ))
        .ok()?,
    );
    let (generation, previous) = {
        let mut cache = store.lock();
        if cache.limit == 0 {
            return None;
        }
        cache.trim();
        cache.generation = cache.generation.wrapping_add(1);
        let generation = cache.generation;
        let entry = cache.entries.entry(key).or_insert_with(|| Entry {
            created: Instant::now(),
            generation,
            committed: None,
            pending: None,
        });
        entry.generation = generation;
        entry.pending = None;
        (generation, entry.committed.clone())
    };
    let mut ticket = Pending {
        store: store.clone(),
        key,
        generation,
        restored: false,
    };
    let original_envelope = envelope(raw, draft.items(), None);
    ticket.restored = previous
        .as_ref()
        .is_some_and(|s| s.restore(header, draft, window, raw));
    let snapshot = Snapshot::capture(
        header,
        draft.items(),
        original_envelope,
        previous.as_deref(),
    );
    if let Some(mut snapshot) = snapshot {
        let mut cache = store.lock();
        if let Some(entry) = cache.entries.get_mut(&key)
            && entry.generation == generation
        {
            if snapshot.bytes - snapshot.shared_bytes
                + entry.committed.as_ref().map_or(0, |s| s.bytes)
                > SESSION_LIMIT
            {
                entry.committed = None;
                snapshot.shared_bytes = 0;
            }
            entry.pending = Some(snapshot);
            cache.trim();
        }
    }
    Some(ticket)
}

/// Only paid Anthropic endpoints allow the caller to set the upstream limit.
pub(crate) fn apply_minimum(draft: &mut AttemptDraft, channel: TargetChannel, config: &Value) {
    if !matches!(
        channel,
        TargetChannel::ApiDirect(gateway_ir::WireProtocol::Anthropic)
    ) || config["enabled"] == false
    {
        return;
    }
    if config["mode"] != "preserve" && draft.params().max_tokens.is_some() {
        draft.anthropic_output_floor =
            Some(config["value"].as_f64().unwrap_or(128.).clamp(1., 4096.) as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::SlotContext;
    use gateway_platform::cc_native::CcNativeBuilder;
    use gateway_proto::convert::{InboundEndpointKind, parse_inbound_normalized};
    use serde_json::json;

    fn body(output: &str, tail: bool) -> Value {
        let mut body = json!({"model":"claude-sonnet-5-5","max_tokens":12,"messages":[
            {"role":"user","content":"Read the local result"},
            {"role":"assistant","content":[{"type":"tool_use","id":"toolu_a","name":"read","input":{"file":"example"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_a","content":output,"cache_control":{"type":"ephemeral"}}]}
        ]});
        if tail {
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":"Read"}),
                json!({"role":"user","content":"Now summarize"}),
            ]);
        }
        body
    }

    fn turn(output: &str, tail: bool) -> AttemptDraft {
        let body = body(output, tail);
        let flat = parse_inbound_normalized(
            &InboundEndpointKind::AnthropicMessages,
            &serde_json::to_vec(&body).unwrap(),
            &http::HeaderMap::new(),
        )
        .unwrap();
        AttemptDraft::from_shared(Arc::new(flat))
    }

    fn begin(
        store: &Arc<Mutex<History>>,
        draft: &mut AttemptDraft,
        channel: TargetChannel,
        key: &str,
        session: Option<&str>,
    ) -> Option<Pending> {
        let FlatBlock::ToolResult { output_text, .. } = &draft.items()[2].block else {
            unreachable!()
        };
        let raw = body(output_text, draft.items().len() > 3);
        super::begin(store, draft, channel, key, session, &raw)
    }

    fn wire(draft: &AttemptDraft) -> Vec<u8> {
        let slot = SlotContext::new(TargetChannel::CcNativeCrag, "fixture");
        let body = CcNativeBuilder::new()
            .fill_with_options(draft, &slot, &Default::default())
            .unwrap()
            .payload;
        serde_json::to_vec(&body.messages[..3]).unwrap()
    }

    #[test]
    fn successful_history_restores_only_exact_pruned_prefixes() {
        let store = Arc::new(Mutex::new(History::default()));
        let channel = TargetChannel::CcNativeCrag;
        let original = "a".repeat(10000);
        let middle = format!("{}{MIDDLE}{}", "a".repeat(4096), "a".repeat(1024));
        let mut first = turn(&original, false);
        let baseline = wire(&first);
        assert!(begin(&store, &mut first, channel, "key", Some("s")).is_none());
        store
            .lock()
            .configure(&json!({"compatibility":{"preserve_pruned_tool_results":true}}));
        drop(begin(&store, &mut first, channel, "key", Some("s")));
        assert!(store.lock().entries.is_empty());
        begin(&store, &mut first, channel, "key", Some("s"))
            .unwrap()
            .commit(FlatUsage {
                input_tokens: Some(2500),
                output_tokens: Some(12),
                ..Default::default()
            });
        for text in [CLEARED, middle.as_str()] {
            let mut next = turn(text, true);
            let before = wire(&next);
            let ticket = begin(&store, &mut next, channel, "key", Some("s")).unwrap();
            assert!(ticket.restored);
            let restored = wire(&next);
            let offset = baseline
                .iter()
                .zip(&before)
                .position(|(a, b)| a != b)
                .unwrap();
            assert!(baseline == restored);
            assert!(String::from_utf8_lossy(&restored).contains("cache_control"));
            use gateway_sanitize::{
                PlatformPreSanitizer,
                redactor::{LiteralRedactionRule, NativeRedactor},
            };
            let mut slot = SlotContext::new(channel, "fixture");
            slot.redaction_enabled = true;
            let redactor = NativeRedactor::with_literal_rules(vec![LiteralRedactionRule {
                label: "TOOL".into(),
                secret: "a".repeat(100),
            }]);
            redactor.sanitize(&mut next, &slot).unwrap();
            assert!(!String::from_utf8_lossy(&wire(&next)).contains(&"a".repeat(100)));
            println!(
                "history_bytes={} first_difference={} restored_equal=true cache_control_equal=true",
                baseline.len(),
                offset
            );
        }
        for (key, session) in [("other", Some("s")), ("key", Some("other")), ("key", None)] {
            assert!(
                !begin(&store, &mut turn(CLEARED, true), channel, key, session)
                    .is_some_and(|t| t.restored)
            );
        }
        for other in [
            TargetChannel::GeminiCrag,
            TargetChannel::CodexOAuth,
            TargetChannel::ApiDirect(gateway_ir::WireProtocol::Anthropic),
        ] {
            assert!(begin(&store, &mut turn(CLEARED, true), other, "key", Some("s")).is_none());
        }
        let mut changed = turn(CLEARED, true);
        changed.items_mut()[0].block = FlatBlock::text("edited");
        assert!(
            !begin(&store, &mut changed, channel, "key", Some("s"))
                .unwrap()
                .restored
        );
        let mut missing = turn(CLEARED, true);
        missing.params_mut().max_tokens = None;
        assert!(
            begin(&store, &mut missing, channel, "key", Some("s"))
                .unwrap()
                .restored
        );
        let mut long = turn(CLEARED, true);
        long.params_mut().max_tokens = Some(1_000_000);
        assert!(
            !begin(&store, &mut long, channel, "key", Some("s"))
                .unwrap()
                .restored
        );
        assert!(
            !begin(
                &store,
                &mut turn("[unknown]", true),
                channel,
                "key",
                Some("s")
            )
            .unwrap()
            .restored
        );
        assert!(
            Snapshot::capture(
                [0; 32],
                turn(&"x".repeat(RESULT_LIMIT + 1), false).items(),
                Some((0, [0; 32])),
                None
            )
            .is_none()
        );
        let large = turn(&"x".repeat(RESULT_LIMIT), false);
        let oversized = large
            .items()
            .iter()
            .cycle()
            .take(27)
            .cloned()
            .collect::<Vec<_>>();
        assert!(Snapshot::capture([0; 32], &oversized, Some((0, [0; 32])), None).is_none());
    }

    #[test]
    fn five_turns_keep_the_successful_prefix_with_moving_breakpoints_and_an_empty_result() {
        let store = Arc::new(Mutex::new(History::default()));
        store
            .lock()
            .configure(&json!({"compatibility":{"preserve_pruned_tool_results":true}}));
        let mut request = body(&"a".repeat(10000), false);
        request["model"] = json!("claude-haiku-5-5");
        let mut prior = Vec::new();
        for round in 1..=5 {
            let messages = request["messages"].as_array_mut().unwrap();
            for msg in messages.iter_mut() {
                if let Some(block) = msg["content"].get_mut(0) {
                    remove_marker(block);
                }
            }
            if round == 2 {
                messages.extend([
                    json!({"role":"assistant","content":[{"type":"tool_use","id":"toolu_empty","name":"read","input":{}}]}),
                    json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_empty","content":""}]}),
                ]);
            } else if round >= 3 {
                messages[2]["content"][0]["content"] = json!(CLEARED);
                messages.extend([
                    json!({"role":"assistant","content":[{"type":"text","text":"OK"}]}),
                    json!({"role":"user","content":[{"type":"text","text":format!("Next {round}")}]}),
                ]);
            }
            for msg in messages.iter_mut().rev().take(2) {
                msg["content"][0]["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
            }
            let flat = parse_inbound_normalized(
                &InboundEndpointKind::AnthropicMessages,
                &serde_json::to_vec(&request).unwrap(),
                &http::HeaderMap::new(),
            )
            .unwrap();
            let mut draft = AttemptDraft::from_shared(Arc::new(flat));
            let ticket = super::begin(
                &store,
                &mut draft,
                TargetChannel::CcNativeCrag,
                "key",
                Some("s"),
                &request,
            )
            .unwrap();
            assert_eq!(ticket.restored, round >= 3, "round {round}");
            assert_eq!(
                history_digest(&draft.items()[..prior.len()]),
                history_digest(&prior)
            );
            prior = draft.items().to_vec();
            ticket.commit(FlatUsage {
                input_tokens: Some(3000),
                output_tokens: Some(16),
                ..Default::default()
            });
        }
    }

    #[test]
    fn resizing_evicts_confirmed_and_pending_tool_results_immediately() {
        let store = Arc::new(Mutex::new(History::default()));
        let configure = |mib| {
            store.lock().configure(&json!({"compatibility":{"preserve_pruned_tool_results":true,"tool_result_prune_cache_mib":mib}}))
        };
        configure(32);
        let mut request = turn(&"a".repeat(RESULT_LIMIT), false);
        for i in 0..65 {
            begin(
                &store,
                &mut request,
                TargetChannel::CcNativeCrag,
                "key",
                Some(&i.to_string()),
            )
            .unwrap()
            .commit(FlatUsage {
                input_tokens: Some(2500),
                output_tokens: Some(12),
                ..Default::default()
            });
        }
        assert_eq!(store.lock().entries.len(), 65);
        configure(16);
        assert!(store.lock().entries.len() < 64);
        store.lock().configure(&json!({}));
        assert!(store.lock().entries.is_empty());
    }

    #[test]
    fn anthropic_minimum_only_changes_paid_anthropic_generation() {
        use gateway_ir::{ThinkingMode, WireProtocol};
        use gateway_platform::{PlatformBuilder, api_direct::AnthropicApiDirectBuilder};
        let paid = TargetChannel::ApiDirect(WireProtocol::Anthropic);
        let output = |limit, thinking, config: Value| {
            let mut request = body("result", false);
            request["model"] = json!("claude-sonnet-4-6");
            request["messages"] = json!([{"role":"user","content":"Hello"}]);
            let flat = parse_inbound_normalized(
                &InboundEndpointKind::AnthropicMessages,
                &serde_json::to_vec(&request).unwrap(),
                &http::HeaderMap::new(),
            )
            .unwrap();
            let mut draft = AttemptDraft::from_shared(Arc::new(flat));
            draft.params_mut().max_tokens = Some(limit);
            if thinking {
                draft.params_mut().thinking = ThinkingMode::Enabled {
                    budget_tokens: Some(8192),
                    display: None,
                };
            }
            apply_minimum(&mut draft, paid, &config);
            AnthropicApiDirectBuilder::default()
                .fill(&draft, &SlotContext::new(paid, "fixture"))
                .unwrap()
                .payload
                .max_tokens
        };
        assert_eq!(output(12, false, json!({"enabled":false})), 12);
        assert_eq!(output(12, false, json!({"mode":"preserve"})), 12);
        assert_eq!(output(12, false, json!({"mode":"floor"})), 128);
        let disabled = output(4096, true, json!({"enabled":false}));
        assert_eq!(disabled, 12288);
        for mode in ["floor", "preserve"] {
            assert!(output(4096, true, json!({"mode":mode})) >= disabled);
            assert_eq!(output(512, true, json!({"mode":mode,"value":4096})), 12288);
        }
        for channel in [
            TargetChannel::CcNativeCrag,
            TargetChannel::CcNativeShm,
            TargetChannel::CodexOAuth,
            TargetChannel::GeminiCrag,
        ] {
            let mut draft = turn("result", false);
            apply_minimum(&mut draft, channel, &json!({"mode":"floor"}));
            assert!(draft.anthropic_output_floor.is_none());
            assert_eq!(draft.params().max_tokens, Some(12));
        }
    }
}
