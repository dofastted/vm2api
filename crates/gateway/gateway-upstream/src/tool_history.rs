//! Only successful subscription turns establish a baseline. Pending turns live
//! inside the same bounded store so resizing or disabling also evicts them.
use gateway_ir::{AttemptDraft, FlatBlock, FlatItem, TargetChannel, ThinkingMode};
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

// The flat representation drops provider-specific fields such as cache breakpoints.
// Compare the original envelopes as well, blanking only the exact result texts
// whose content and position are checked separately against the flat prefix.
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
        let text = if value.is_array() {
            if value.as_array()?.len() != 1 || value[0]["type"] != "text" {
                return None;
            }
            &mut value[0]["text"]
        } else {
            value
        };
        if text.as_str()? != outputs.next()? {
            return None;
        }
        *text = Value::Null;
        Some(())
    };
    for msg in &mut prefix {
        if msg["role"] == "tool" {
            clear(msg.get_mut("content")?)?;
        } else if msg["type"] == "function_call_output" {
            clear(msg.get_mut("output")?)?;
        } else if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks.iter_mut().filter(|v| v["type"] == "tool_result") {
                clear(block.get_mut("content")?)?;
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
    let bytes =
        serde_json::to_vec(&(&raw["system"], &raw["instructions"], &raw["tools"], &prefix)).ok()?;
    Some((prefix.len(), digest(&bytes)))
}

struct Snapshot {
    header: Fingerprint,
    envelope: (usize, Fingerprint),
    history: Fingerprint,
    length: usize,
    results: Vec<(usize, Box<str>)>,
    bytes: usize,
}

impl Snapshot {
    fn capture(header: Fingerprint, items: &[FlatItem], raw: &Value) -> Option<Self> {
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
                return None;
            }
            bytes += output_text.len() + 96;
            if bytes > SESSION_LIMIT {
                return None;
            }
            results.push((index, output_text.as_str().into()));
        }
        if results.is_empty() {
            return None;
        }
        let history = digest(&serde_json::to_vec(items).ok()?);
        Some(Self {
            header,
            envelope: envelope(raw, items, None)?,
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
        if self.header != header || draft.items().len() < self.length || draft.facts().has_media {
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
        if !serde_json::to_vec(&items[..self.length]).is_ok_and(|raw| digest(&raw) == self.history)
        {
            return false;
        }
        // Serialized UTF-8 bytes conservatively bound text tokens. Reserve the
        // native builder's output ceiling and room for kernel prompt framing.
        let output = draft.params().max_tokens.unwrap_or(0).max(128000) as usize;
        let Ok(encoded) = serde_json::to_vec(&(
            draft.directives(),
            draft.tools(),
            &items,
            draft.params(),
            draft.passthrough(),
        )) else {
            return false;
        };
        if encoded.len() + output + 16384 > window {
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
    pending: Option<Arc<Snapshot>>,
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
            entry
                .committed
                .iter()
                .chain(entry.pending.iter())
                .map(|s| s.bytes)
                .sum::<usize>()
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
    pub(crate) fn commit(self) {
        let mut store = self.store.lock();
        if let Some(entry) = store.entries.get_mut(&self.key)
            && entry.generation == self.generation
            && entry.created.elapsed() < TTL
        {
            entry.committed = entry.pending.take();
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
        || draft.facts().has_media
    {
        return None;
    }
    let session = session.filter(|s| !s.trim().is_empty())?;
    let key = digest(&serde_json::to_vec(&(key_id, session)).ok()?);
    let window = context_window(draft.effective_model())?;
    let header = digest(
        &serde_json::to_vec(&(
            draft.effective_model(),
            draft.directives(),
            draft.tools(),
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
    ticket.restored = previous
        .as_ref()
        .is_some_and(|s| s.restore(header, draft, window, raw));
    let snapshot = Snapshot::capture(header, draft.items(), raw);
    if let Some(snapshot) = snapshot {
        let mut cache = store.lock();
        if let Some(entry) = cache.entries.get_mut(&key)
            && entry.generation == generation
        {
            if snapshot.bytes + entry.committed.as_ref().map_or(0, |s| s.bytes) <= SESSION_LIMIT {
                entry.pending = Some(Arc::new(snapshot));
            }
            cache.trim();
        }
    }
    Some(ticket)
}

/// Apply the configured floor before the native builder derives thinking.
pub(crate) fn apply_minimum(draft: &mut AttemptDraft, channel: TargetChannel, config: &Value) {
    if !matches!(
        channel,
        TargetChannel::CcNativeCrag
            | TargetChannel::CcNativeShm
            | TargetChannel::ApiDirect(gateway_ir::WireProtocol::Anthropic)
    ) || config["enabled"] == false
    {
        return;
    }
    let Some(mut limit) = draft.params().max_tokens else {
        return;
    };
    let gap = config["value"].as_u64().unwrap_or(128).clamp(1, 4096) as u32;
    if config["mode"] != "preserve" {
        limit = limit.max(gap);
    }
    if let ThinkingMode::Enabled {
        budget_tokens: Some(budget),
        ..
    } = draft.params().thinking
    {
        let budget = budget.max(1024);
        if limit <= budget {
            limit = budget.saturating_add(gap);
        }
    }
    draft.params_mut().max_tokens = Some(limit);
    draft.anthropic_token_gap = Some(gap);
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
            .commit();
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
        let mut changed_raw = body(CLEARED, true);
        changed_raw["messages"][2]["content"][0]["cache_control"]["ttl"] = json!("1h");
        assert!(
            !super::begin(
                &store,
                &mut changed,
                channel,
                "key",
                Some("s"),
                &changed_raw
            )
            .unwrap()
            .restored
        );
        changed.items_mut()[0].block = FlatBlock::text("edited");
        assert!(
            !begin(&store, &mut changed, channel, "key", Some("s"))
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
                &Value::Null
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
        assert!(Snapshot::capture([0; 32], &oversized, &Value::Null).is_none());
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
            .commit();
        }
        assert_eq!(store.lock().entries.len(), 65);
        configure(16);
        assert!(store.lock().entries.len() < 64);
        store.lock().configure(&json!({}));
        assert!(store.lock().entries.is_empty());
    }

    #[test]
    fn anthropic_minimum_only_changes_anthropic_generation() {
        for (channel, expected) in [
            (TargetChannel::CcNativeCrag, 128),
            (
                TargetChannel::ApiDirect(gateway_ir::WireProtocol::Anthropic),
                128,
            ),
            (TargetChannel::CodexOAuth, 12),
            (TargetChannel::GeminiCrag, 12),
        ] {
            let mut draft = turn("result", false);
            apply_minimum(&mut draft, channel, &json!({"enabled":false}));
            assert_eq!(draft.params().max_tokens, Some(12));
            apply_minimum(&mut draft, channel, &json!({"mode":"preserve"}));
            assert_eq!(draft.params().max_tokens, Some(12));
            apply_minimum(&mut draft, channel, &json!({"mode":"floor"}));
            assert_eq!(draft.params().max_tokens, Some(expected));
            draft.params_mut().thinking = ThinkingMode::Enabled {
                budget_tokens: Some(2048),
                display: None,
            };
            apply_minimum(&mut draft, channel, &json!({"mode":"preserve","value":200}));
            assert_eq!(
                draft.params().max_tokens,
                Some(if expected == 128 { 2248 } else { 12 })
            );
        }
    }
}
