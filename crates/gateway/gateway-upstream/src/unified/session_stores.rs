//! Session-scoped state stores (`PreviousResponseStore`, Gemini preset/tool continuation stores, outbound epoch & last message IDs).

use super::{
    AttemptDraft, BTreeMap, BTreeSet, CollectedFlatResponse, CompactString, DirectivePos,
    DirectiveRole, Duration, FlatBlock, FlatItem, FlatRole, FlatToolDef, FlatUsage,
    GeminiObservedToolCall, GeminiProviderResultMeta, HashMap, HashSet, Instant, Mutex,
    NormalizedFlatRequest, SystemDirective, TargetChannel, Value, VecDeque, WireProtocol,
    is_valid_gemini_conversation_id,
};

pub(super) const MAX_PREV_RESPONSES: usize = 2_048;

pub(super) const MAX_PREV_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

pub(super) const MAX_PREV_RESPONSE_ENTRY_BYTES: usize = 4 * 1024 * 1024;

pub(super) const MAX_PREV_RESPONSES_PER_SESSION: usize = 2;

pub(super) const PREV_RESPONSE_TTL: Duration = Duration::from_secs(30 * 60);

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn estimate_turn_bytes(
    directives: &[SystemDirective],
    items: &[FlatItem],
    tools: &[FlatToolDef],
    custom_tool_call_ids: &BTreeSet<String>,
    custom_tool_names: &BTreeSet<String>,
    namespaced_tools: &BTreeMap<String, (CompactString, String)>,
) -> usize {
    let mut cw = CountingWriter(0);
    let _ = serde_json::to_writer(
        &mut cw,
        &(
            directives,
            items,
            tools,
            custom_tool_call_ids,
            custom_tool_names,
            namespaced_tools,
        ),
    );
    cw.0.max(64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexResponseOwner {
    pub node_key: CompactString,
    pub account_id: Option<CompactString>,
    /// The exact ABI2 generation sent on the successful hop. Dedicated slots have no ABI2 account.
    pub kernel_account: Option<gateway_platform::codex_oauth::CodexKernelAccount>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseMetadata {
    pub api_key_id: CompactString,
    pub root_session_id: Option<CompactString>,
    pub codex_owner: Option<CodexResponseOwner>,
    pub input_audio: bool,
}

impl ResponseMetadata {
    pub fn matches_owner(
        &self,
        api_key_id: &str,
        account_for_vm: impl FnOnce(&str) -> Option<CompactString>,
    ) -> bool {
        if api_key_id.is_empty() || self.api_key_id != api_key_id {
            return false;
        }
        let Some(owner) = &self.codex_owner else {
            return true;
        };
        let Some(vm_id) = owner.node_key.strip_prefix("codex_vm:") else {
            return false;
        };
        account_for_vm(vm_id).is_some_and(|account| {
            !account.trim().is_empty() && owner.account_id.as_deref() == Some(account.trim())
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct StoredResponseTurn {
    metadata: ResponseMetadata,
    pub(super) directives: Vec<SystemDirective>,
    pub(super) items: Vec<FlatItem>,
    pub(super) tools: Vec<FlatToolDef>,
    pub(super) custom_tool_call_ids: BTreeSet<String>,
    pub(super) custom_tool_names: BTreeSet<String>,
    pub(super) namespaced_tools: BTreeMap<String, (CompactString, String)>,
    pub(super) estimated_bytes: usize,
    pub(super) stored_at: Instant,
}

#[derive(Debug)]
pub(super) struct PreviousResponseStoreState {
    pub(super) map: HashMap<String, StoredResponseTurn>,
    pub(super) order: VecDeque<String>,
    pub(super) session_turns: HashMap<CompactString, VecDeque<String>>,
    pub(super) session_roots: HashMap<String, (ResponseMetadata, Instant)>,
    pub(super) session_root_order: VecDeque<String>,
    pub(super) total_bytes: usize,
    pub(super) max_items: usize,
    pub(super) max_bytes: usize,
    pub(super) max_entry_bytes: usize,
    pub(super) max_per_session: usize,
}

impl Default for PreviousResponseStoreState {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            session_turns: HashMap::new(),
            session_roots: HashMap::new(),
            session_root_order: VecDeque::new(),
            total_bytes: 0,
            max_items: MAX_PREV_RESPONSES,
            max_bytes: MAX_PREV_RESPONSE_BYTES,
            max_entry_bytes: MAX_PREV_RESPONSE_ENTRY_BYTES,
            max_per_session: MAX_PREV_RESPONSES_PER_SESSION,
        }
    }
}

impl PreviousResponseStoreState {
    fn remove_id(&mut self, id: &str) -> bool {
        let Some(prev) = self.map.remove(id) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(prev.estimated_bytes);
        if let Some(sid) = prev.metadata.root_session_id.as_ref() {
            if let Some(queue) = self.session_turns.get_mut(sid) {
                if let Some(pos) = queue.iter().position(|x| x == id) {
                    queue.remove(pos);
                }
                if queue.is_empty() {
                    self.session_turns.remove(sid);
                }
            }
        }
        true
    }

    fn remove_session_root(&mut self, id: &str) -> bool {
        let removed = self.session_roots.remove(id).is_some();
        if removed {
            if let Some(pos) = self.session_root_order.iter().position(|x| x == id) {
                self.session_root_order.remove(pos);
            }
        }
        removed
    }

    fn record_metadata(&mut self, id: &str, metadata: &ResponseMetadata, now: Instant) {
        self.remove_session_root(id);
        if metadata.root_session_id.is_none() && metadata.codex_owner.is_none() {
            return;
        }
        while self.session_roots.len() >= self.max_items {
            let Some(oldest) = self.session_root_order.pop_front() else {
                break;
            };
            self.session_roots.remove(&oldest);
        }
        self.session_root_order.push_back(id.to_owned());
        self.session_roots
            .insert(id.to_owned(), (metadata.clone(), now));
    }

    fn prune_expired(&mut self, now: Instant) -> usize {
        let mut removed = 0usize;
        while let Some(front) = self.order.front() {
            match self.map.get(front) {
                None => {
                    self.order.pop_front();
                }
                Some(entry) if now.duration_since(entry.stored_at) > PREV_RESPONSE_TTL => {
                    let Some(oldest) = self.order.pop_front() else {
                        break;
                    };
                    if self.remove_id(&oldest) {
                        removed += 1;
                    }
                    if self
                        .session_roots
                        .get(&oldest)
                        .is_some_and(|(_, stored_at)| {
                            now.duration_since(*stored_at) > PREV_RESPONSE_TTL
                        })
                    {
                        self.remove_session_root(&oldest);
                    }
                }
                Some(_) => break,
            }
        }
        while let Some(front) = self.session_root_order.front() {
            match self.session_roots.get(front) {
                None => {
                    self.session_root_order.pop_front();
                }
                Some((_, stored_at)) if now.duration_since(*stored_at) > PREV_RESPONSE_TTL => {
                    let Some(oldest) = self.session_root_order.pop_front() else {
                        break;
                    };
                    if self.session_roots.remove(&oldest).is_some() {
                        removed += 1;
                    }
                }
                Some(_) => break,
            }
        }
        removed
    }
}

#[derive(Debug, Default)]
pub struct PreviousResponseStore {
    pub(super) inner: Mutex<PreviousResponseStoreState>,
}

impl PreviousResponseStore {
    pub const WS_WARMUP_PREFIX: &'static str = "resp_warmup_";

    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn with_limits(
        max_items: usize,
        max_bytes: usize,
        max_entry_bytes: usize,
        max_per_session: usize,
    ) -> Self {
        Self {
            inner: Mutex::new(PreviousResponseStoreState {
                max_items: max_items.max(1),
                max_bytes: max_bytes.max(64),
                max_entry_bytes: max_entry_bytes.max(64),
                max_per_session: max_per_session.max(1),
                ..PreviousResponseStoreState::default()
            }),
        }
    }

    pub fn prune_expired(&self) -> usize {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        guard.prune_expired(Instant::now())
    }

    pub fn contains_fresh(&self, response_id: &str) -> bool {
        let trimmed = response_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        let now = Instant::now();
        if let Some(entry) = guard.map.get(trimmed) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return true;
            }
        }
        guard.remove_id(trimmed);
        false
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.map.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.lock().map(|g| g.total_bytes).unwrap_or(0)
    }

    pub fn record(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
    ) {
        self.record_with_session(response_id, directives, items, None);
    }

    pub fn record_with_session(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
        root_session_id: Option<CompactString>,
    ) {
        self.record_turn(
            response_id,
            directives,
            items,
            Vec::new(),
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            root_session_id,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Stores full lossless Responses continuation context across turns"
    )]
    pub fn record_turn(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
        tools: Vec<FlatToolDef>,
        custom_tool_call_ids: BTreeSet<String>,
        custom_tool_names: BTreeSet<String>,
        namespaced_tools: BTreeMap<String, (CompactString, String)>,
        root_session_id: Option<CompactString>,
    ) {
        self.record_turn_with_metadata(
            response_id,
            directives,
            items,
            tools,
            custom_tool_call_ids,
            custom_tool_names,
            namespaced_tools,
            ResponseMetadata {
                root_session_id,
                ..Default::default()
            },
            true,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Store response ownership atomically with history"
    )]
    pub fn record_turn_with_metadata(
        &self,
        response_id: impl Into<String>,
        directives: Vec<SystemDirective>,
        items: Vec<FlatItem>,
        tools: Vec<FlatToolDef>,
        custom_tool_call_ids: BTreeSet<String>,
        custom_tool_names: BTreeSet<String>,
        namespaced_tools: BTreeMap<String, (CompactString, String)>,
        mut metadata: ResponseMetadata,
        history_complete: bool,
    ) {
        let id = response_id.into();
        if id.trim().is_empty() {
            return;
        }
        metadata.root_session_id = metadata.root_session_id.filter(|s| !s.trim().is_empty());
        // Local WS warmups have no upstream owner but can still contribute audio.
        metadata.input_audio |= items.iter().any(|item| {
            matches!(&item.block, FlatBlock::Media(media) if media.kind == gateway_ir::MediaKind::Audio)
        });
        let estimated_bytes = history_complete.then(|| {
            estimate_turn_bytes(
                &directives,
                &items,
                &tools,
                &custom_tool_call_ids,
                &custom_tool_names,
                &namespaced_tools,
            )
        });
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        guard.prune_expired(now);
        guard.record_metadata(&id, &metadata, now);
        if guard.remove_id(&id) {
            if let Some(pos) = guard.order.iter().position(|x| x == &id) {
                guard.order.remove(pos);
            }
        }

        // A delta following a raw upstream ID is never a complete replay snapshot.
        let Some(estimated_bytes) =
            estimated_bytes.filter(|n| *n <= guard.max_entry_bytes && *n <= guard.max_bytes)
        else {
            return;
        };
        if let Some(ref sid) = metadata.root_session_id {
            let max_per_session = guard.max_per_session;
            let mut to_evict: Vec<String> = Vec::new();
            if let Some(queue) = guard.session_turns.get_mut(sid) {
                while queue.len() >= max_per_session {
                    let Some(old_id) = queue.pop_front() else {
                        break;
                    };
                    to_evict.push(old_id);
                }
            }
            for old_id in to_evict {
                guard.remove_id(&old_id);
            }
        }

        while guard.map.len() >= guard.max_items
            || guard.total_bytes.saturating_add(estimated_bytes) > guard.max_bytes
        {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            guard.remove_id(&oldest);
        }

        if let Some(ref sid) = metadata.root_session_id {
            guard
                .session_turns
                .entry(sid.clone())
                .or_default()
                .push_back(id.clone());
        }
        guard.order.push_back(id.clone());
        guard.total_bytes = guard.total_bytes.saturating_add(estimated_bytes);
        guard.map.insert(
            id,
            StoredResponseTurn {
                metadata,
                directives,
                items,
                tools,
                custom_tool_call_ids,
                custom_tool_names,
                namespaced_tools,
                estimated_bytes,
                stored_at: now,
            },
        );
    }

    pub fn metadata(&self, response_id: &str) -> Option<ResponseMetadata> {
        let trimmed = response_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        if let Some((metadata, stored_at)) = guard.session_roots.get(trimmed) {
            if now.duration_since(*stored_at) <= PREV_RESPONSE_TTL {
                return Some(metadata.clone());
            }
            guard.remove_session_root(trimmed);
        }
        if let Some(entry) = guard.map.get(trimmed) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return Some(entry.metadata.clone());
            }
        }
        guard.remove_id(trimmed);
        None
    }

    pub fn has_codex_owner(&self, id: &str) -> bool {
        self.metadata(id)
            .is_some_and(|meta| meta.codex_owner.is_some())
    }

    pub fn lookup_session_root(&self, response_id: &str) -> Option<CompactString> {
        self.metadata(response_id)?.root_session_id
    }

    /// Returns any `image_generation`/`image_gen` tool `model` values cached on a non-expired
    /// previous Responses turn so continuation turns that omit `tools` still honor
    /// `gpt_model_policy.image_tools`.
    pub fn lookup_image_tool_models(&self, response_id: &str) -> Vec<String> {
        let trimmed = response_id.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        let now = Instant::now();
        if let Some(entry) = guard.map.get(trimmed) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return gateway_ir::collect_image_generation_tool_models_from_flat(&entry.tools);
            }
        }
        guard.remove_id(trimmed);
        Vec::new()
    }

    pub fn lookup(&self, response_id: &str) -> Option<(Vec<SystemDirective>, Vec<FlatItem>)> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        if let Some(entry) = guard.map.get(response_id) {
            if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                return Some((entry.directives.clone(), entry.items.clone()));
            }
        }
        guard.remove_id(response_id);
        None
    }

    /// Expands `req.passthrough.previous_response_id` in-place if cached in memory.
    pub fn expand_into_request(&self, req: &mut NormalizedFlatRequest) -> bool {
        self.expand_if(req, |_| true)
    }

    pub fn expand_if(
        &self,
        req: &mut NormalizedFlatRequest,
        accepts_metadata: impl FnOnce(&ResponseMetadata) -> bool,
    ) -> bool {
        let Some(prev_id) = req
            .passthrough
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return false;
        };
        let prev_turn = {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            let now = Instant::now();
            if let Some(entry) = guard.map.get(&prev_id) {
                if now.duration_since(entry.stored_at) <= PREV_RESPONSE_TTL {
                    accepts_metadata(&entry.metadata).then(|| entry.clone())
                } else {
                    guard.remove_id(&prev_id);
                    None
                }
            } else {
                None
            }
        };
        let Some(mut prev_turn) = prev_turn else {
            return false;
        };
        // Only the current input uses indices relative to the new turn. Move its
        // leading messages behind history before after_parse classifies them.
        let offset = prev_turn.items.len();
        let instructions = req
            .passthrough
            .extra_fields
            .get("responses_has_instructions");
        let prefix = if instructions == Some(&Value::Bool(true)) {
            req.directives
                .iter()
                .take_while(|d| is_leading_system(d))
                .count()
        } else {
            0
        };
        for dir in &mut req.directives[prefix..] {
            match &mut dir.position {
                DirectivePos::AfterItem(idx) => *idx += offset,
                DirectivePos::Leading if offset > 0 => {
                    dir.position = DirectivePos::AfterItem(offset - 1)
                }
                DirectivePos::Leading => {}
            }
        }
        // Only generate=false warmups retain a pending system prompt. An explicit
        // empty string overrides it just like a replacement prompt.
        let inherited_top_level =
            prev_turn.directives.iter().any(is_leading_system) && instructions.is_none();
        if prev_turn.directives.iter().any(is_leading_system) {
            if instructions.is_some() {
                prev_turn.directives.retain(|d| !is_leading_system(d));
            } else {
                req.passthrough
                    .extra_fields
                    .insert("responses_has_instructions".into(), Value::Bool(true));
            }
        }
        if offset == 0 && inherited_top_level {
            for dir in &mut req.directives[prefix..] {
                if is_leading_system(dir) {
                    dir.role_hint = DirectiveRole::Developer;
                }
            }
        }
        req.directives.splice(prefix..prefix, prev_turn.directives);
        if !req.passthrough.responses_explicit_tools && !prev_turn.tools.is_empty() {
            let mut merged = prev_turn.tools;
            for tool in std::mem::take(&mut req.tools) {
                if let Some(existing) = merged
                    .iter_mut()
                    .find(|existing| existing.name == tool.name)
                {
                    *existing = tool;
                } else {
                    merged.push(tool);
                }
            }
            req.tools = merged;
            req.facts.has_tools = !req.tools.is_empty();
        }
        req.passthrough
            .custom_tool_call_ids
            .extend(prev_turn.custom_tool_call_ids);
        req.passthrough
            .custom_tool_names
            .extend(prev_turn.custom_tool_names);
        for (qname, entry) in prev_turn.namespaced_tools {
            req.passthrough
                .namespaced_tools
                .entry(qname)
                .or_insert(entry);
        }
        prev_turn.items.append(&mut req.items);
        req.items = prev_turn.items;
        // Clear `previous_response_id` once materialized into full flat items so cross-protocol
        // targets (Anthropic / Gemini / Chat) receive the complete conversation without error.
        req.passthrough.previous_response_id = None;
        req.passthrough.responses_prev_expanded = true;
        req.after_parse();
        true
    }

    /// Expands `req.passthrough.previous_response_id` in-place if cached in memory, then
    /// guarantees `req.after_parse()` invariants are enforced on the resulting request.
    pub fn expand_and_finalize(&self, req: &mut NormalizedFlatRequest) -> bool {
        if self.expand_into_request(req) {
            return true;
        }
        req.after_parse();
        false
    }
}

pub(super) fn is_leading_system(dir: &SystemDirective) -> bool {
    dir.position == DirectivePos::Leading && dir.role_hint == DirectiveRole::System
}

// Completed turns carry input messages only. As in the Responses parser, mark
// input system messages as developer when sharing a prefix with instructions.
pub(super) fn response_history_directives(req: &NormalizedFlatRequest) -> Vec<SystemDirective> {
    let has_top = req
        .passthrough
        .extra_fields
        .get("responses_has_instructions")
        == Some(&Value::Bool(true));
    req.directives
        .iter()
        .filter(|d| !(has_top && is_leading_system(d)))
        .cloned()
        .map(|mut d| {
            if is_leading_system(&d) {
                d.role_hint = DirectiveRole::Developer;
            }
            d
        })
        .collect()
}

pub(super) fn collect_response_custom_call_ids(
    base_ids: &BTreeSet<String>,
    custom_tool_names: &BTreeSet<String>,
    collected: &CollectedFlatResponse,
) -> BTreeSet<String> {
    let mut out = base_ids.clone();
    for (idx, blk) in collected.blocks.iter().enumerate() {
        if let FlatBlock::ToolCall { call_id, name, .. } = blk {
            if !call_id.is_empty()
                && (collected.custom_tool_blocks.contains(&idx)
                    || custom_tool_names.contains(name.as_str()))
            {
                out.insert(call_id.clone());
            }
        }
    }
    out
}

pub(super) fn collect_response_namespaced_tools(
    base_map: &BTreeMap<String, (CompactString, String)>,
    collected: &CollectedFlatResponse,
) -> BTreeMap<String, (CompactString, String)> {
    let mut out = base_map.clone();
    for (idx, blk) in collected.blocks.iter().enumerate() {
        if let FlatBlock::ToolCall { name, .. } = blk {
            if let Some(ns) = collected.tool_namespaces.get(&idx) {
                let prefix = format!("{ns}__");
                let raw = name.strip_prefix(&prefix).unwrap_or(name).to_owned();
                if !name.trim().is_empty() && !raw.is_empty() {
                    out.entry(name.clone()).or_insert((ns.clone(), raw));
                }
            }
        }
    }
    out
}

pub(super) fn append_collected_blocks_to_items(items: &mut Vec<FlatItem>, blocks: &[FlatBlock]) {
    let next_turn = items.last().map(|i| i.turn_index + 1).unwrap_or(0);
    for b in blocks {
        items.push(FlatItem {
            turn_index: next_turn,
            role: FlatRole::Assistant,
            block: b.clone(),
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: b.has_readonly_asset(),
        });
    }
}

// ============================================================================
// Gemini Tool-Continuation Binding Store (`tool_call_id` & `conversation_id`)
// ============================================================================

pub(super) const GEMINI_TOOL_CONTINUATION_TTL: Duration = Duration::from_secs(30 * 60);

pub(super) const GEMINI_TOOL_CONTINUATION_MAX: usize = 2048;

pub(super) const GEMINI_SESSION_PRESET_TTL: Duration = Duration::from_secs(2 * 60 * 60);

pub(super) const GEMINI_SESSION_PRESET_MAX: usize = 4096;

pub(super) fn normalize_frozen_gemini_preset(raw: Option<&str>) -> CompactString {
    match raw
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace('_', "-")
        .as_str()
    {
        "zero" | "0" | "replace" | "zero-inject" | "0-inject" | "0inject" | "override" => {
            CompactString::const_new("zero")
        }
        _ => CompactString::const_new("official_full"),
    }
}

/// ACP capabilities (`acp_admission_v1` / `acp_custom_agent_v1`) negotiated with the target
/// CRAGGemini worker on a session's first zero-mode turn, frozen per `account_id`.
/// `caps: None` is itself a frozen decision (probe failed / worker declared nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiSessionAcp {
    pub account_id: CompactString,
    pub caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
}

#[derive(Clone, Debug)]
pub(super) struct StoredSessionPreset {
    pub(super) preset: CompactString,
    pub(super) acp: Option<GeminiSessionAcp>,
    pub(super) updated_at: Instant,
    pub(super) seq: u64,
}

#[derive(Default)]
pub(super) struct GeminiSessionPresetInner {
    pub(super) next_seq: u64,
    pub(super) entries: HashMap<String, StoredSessionPreset>,
    pub(super) order: VecDeque<(String, u64)>,
}

impl GeminiSessionPresetInner {
    pub(super) fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    pub(super) fn prune(&mut self, now: Instant) {
        while let Some((key, seq)) = self.order.front() {
            match self.entries.get(key) {
                None => {
                    self.order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    self.order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.updated_at) > GEMINI_SESSION_PRESET_TTL
                        || self.entries.len() > GEMINI_SESSION_PRESET_MAX =>
                {
                    let (k, _) = self.order.pop_front().unwrap();
                    self.entries.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    pub(super) fn get_fresh(
        &mut self,
        key: &str,
        now: Instant,
    ) -> Option<(CompactString, Option<GeminiSessionAcp>)> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|s| now.duration_since(s.updated_at) > GEMINI_SESSION_PRESET_TTL);
        if expired {
            self.entries.remove(key);
            return None;
        }
        let stored = self.entries.get(key)?;
        let (preset, acp) = (stored.preset.clone(), stored.acp.clone());
        let seq = self.bump_seq();
        self.entries.insert(
            key.to_owned(),
            StoredSessionPreset {
                preset: preset.clone(),
                acp: acp.clone(),
                updated_at: now,
                seq,
            },
        );
        self.order.push_back((key.to_owned(), seq));
        self.prune(now);
        Some((preset, acp))
    }

    /// Insert/refresh `key`. `acp: None` keeps any ACP decision already frozen on the entry.
    pub(super) fn upsert(
        &mut self,
        key: String,
        preset: CompactString,
        acp: Option<GeminiSessionAcp>,
        now: Instant,
    ) {
        let acp = acp.or_else(|| self.entries.get(&key).and_then(|e| e.acp.clone()));
        let seq = self.bump_seq();
        self.entries.insert(
            key.clone(),
            StoredSessionPreset {
                preset,
                acp,
                updated_at: now,
                seq,
            },
        );
        self.order.push_back((key, seq));
        self.prune(now);
    }
}

/// Per-session frozen CRAGGemini prompt preset (`"official_full"` vs `"zero"`).
/// Turn 1 freezes the active global preset so in-flight sessions keep their original mode
/// across multi-turn chats & tool continuations when the operator toggles the global mode,
/// while brand-new sessions pick up the latest global mode. The worker ACP capabilities
/// negotiated on the first zero-mode turn are frozen alongside ([`GeminiSessionAcp`]), so a
/// session never switches onto / off the custom agent mid-conversation when a later probe
/// succeeds, fails or the worker's capabilities change.
#[derive(Default)]
pub struct GeminiSessionPresetStore {
    pub(super) inner: Mutex<GeminiSessionPresetInner>,
}

impl GeminiSessionPresetStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve a previously frozen preset for `(session_key, conv_id)` or freeze `default_preset`.
    pub fn resolve_or_freeze(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        default_preset: Option<&str>,
    ) -> CompactString {
        let fallback = normalize_frozen_gemini_preset(default_preset);
        let sk = session_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("s:{s}"));
        let ck = conv_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("c:{s}"));
        if sk.is_none() && ck.is_none() {
            return fallback;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return fallback;
        };
        let now = Instant::now();
        let existing = ck
            .as_deref()
            .and_then(|k| guard.get_fresh(k, now))
            .or_else(|| sk.as_deref().and_then(|k| guard.get_fresh(k, now)));
        let (chosen, acp) = existing.unwrap_or((fallback, None));
        if let Some(k) = sk {
            guard.upsert(k, chosen.clone(), acp.clone(), now);
        }
        if let Some(k) = ck {
            guard.upsert(k, chosen.clone(), acp, now);
        }
        chosen
    }

    /// ACP decision frozen for `(session_key, conv_id)` on `account_id`, if any. The outer
    /// `None` means "not frozen yet" (negotiate with the worker); a session that moved to a
    /// different account/worker is treated as not frozen.
    pub fn frozen_acp(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        account_id: &str,
    ) -> Option<Option<crate::craggemini_client::WorkerAcpCapabilities>> {
        let guard = self.inner.lock().ok()?;
        let lookup = |prefix: &str, raw: Option<&str>| {
            let k = raw.map(str::trim).filter(|s| !s.is_empty())?;
            guard.entries.get(&format!("{prefix}{k}"))?.acp.clone()
        };
        lookup("c:", conv_id)
            .or_else(|| lookup("s:", session_key))
            .filter(|acp| acp.account_id == account_id)
            .map(|acp| acp.caps)
    }

    /// Freeze the first negotiated ACP decision for `(session_key, conv_id)` on `account_id`
    /// (first writer wins for the same account) and return the decision the session must use.
    pub fn freeze_acp(
        &self,
        session_key: Option<&str>,
        conv_id: Option<&str>,
        account_id: &str,
        caps: Option<crate::craggemini_client::WorkerAcpCapabilities>,
    ) -> Option<crate::craggemini_client::WorkerAcpCapabilities> {
        let keys: Vec<String> = [("s:", session_key), ("c:", conv_id)]
            .into_iter()
            .filter_map(|(prefix, raw)| {
                raw.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("{prefix}{s}"))
            })
            .collect();
        let Ok(mut guard) = self.inner.lock() else {
            return caps;
        };
        let now = Instant::now();
        let frozen = keys
            .iter()
            .find_map(|k| guard.entries.get(k).and_then(|e| e.acp.clone()))
            .filter(|acp| acp.account_id == account_id)
            .unwrap_or(GeminiSessionAcp {
                account_id: CompactString::new(account_id),
                caps,
            });
        for k in keys {
            let Some(preset) = guard.entries.get(&k).map(|e| e.preset.clone()) else {
                continue;
            };
            guard.upsert(k, preset, Some(frozen.clone()), now);
        }
        frozen.caps
    }

    /// Mirror a turn's frozen preset onto a newly reported upstream `conversation_id`.
    pub fn remember_conv_id(&self, conv_id: &str, preset: Option<&str>) {
        self.remember_conv_id_with_acp(conv_id, preset, None);
    }

    /// Mirror a turn's frozen preset and ACP decision onto an upstream `conversation_id`.
    pub fn remember_conv_id_with_acp(
        &self,
        conv_id: &str,
        preset: Option<&str>,
        acp: Option<GeminiSessionAcp>,
    ) {
        let trimmed = conv_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        guard.upsert(
            format!("c:{trimmed}"),
            normalize_frozen_gemini_preset(preset),
            acp,
            now,
        );
    }
}

/// Sticky tool-continuation binding recorded when CRAGGemini emits tool call(s)
/// with `awaiting_tool_results: true`. Lets subsequent zero-token local tool-drain
/// turns reuse the exact account/conversation and fold back into `parent_request_id`
/// (SSOT parity with `src/lib/gemini/scheduler.mjs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiToolContinuationEntry {
    pub account_id: CompactString,
    pub conversation_id: String,
    pub session_id: Option<CompactString>,
    pub parent_request_id: String,
    pub pending_tool_calls: Vec<GeminiObservedToolCall>,
    pub updated_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct StoredContinuation {
    pub(super) entry: GeminiToolContinuationEntry,
    pub(super) seq: u64,
}

#[derive(Default)]
pub(super) struct GeminiToolContinuationInner {
    pub(super) next_seq: u64,
    pub(super) by_call_id: HashMap<String, StoredContinuation>,
    pub(super) by_call_id_order: VecDeque<(String, u64)>,
    pub(super) by_conv_id: HashMap<String, StoredContinuation>,
    pub(super) by_conv_id_order: VecDeque<(String, u64)>,
}

impl GeminiToolContinuationInner {
    pub(super) fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    pub(super) fn prune_map(
        map: &mut HashMap<String, StoredContinuation>,
        order: &mut VecDeque<(String, u64)>,
        now: Instant,
    ) {
        while let Some((key, seq)) = order.front() {
            match map.get(key) {
                None => {
                    order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.entry.updated_at)
                        > GEMINI_TOOL_CONTINUATION_TTL
                        || map.len() > GEMINI_TOOL_CONTINUATION_MAX =>
                {
                    let (k, _) = order.pop_front().unwrap();
                    map.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    pub(super) fn upsert(
        map: &mut HashMap<String, StoredContinuation>,
        order: &mut VecDeque<(String, u64)>,
        key: String,
        entry: GeminiToolContinuationEntry,
        seq: u64,
        now: Instant,
    ) {
        map.insert(key.clone(), StoredContinuation { entry, seq });
        order.push_back((key, seq));
        Self::prune_map(map, order, now);
    }
}

#[derive(Default)]
pub struct GeminiToolContinuationStore {
    pub(super) inner: Mutex<GeminiToolContinuationInner>,
}

impl GeminiToolContinuationStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve_by_call_ids(&self, call_ids: &[String]) -> Option<GeminiToolContinuationEntry> {
        if call_ids.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        for raw in call_ids {
            let key = raw.trim();
            if key.is_empty() {
                continue;
            }
            let expired = guard.by_call_id.get(key).is_some_and(|s| {
                now.duration_since(s.entry.updated_at) > GEMINI_TOOL_CONTINUATION_TTL
            });
            if expired {
                guard.by_call_id.remove(key);
                continue;
            }
            if guard.by_call_id.contains_key(key) {
                let seq = guard.bump_seq();
                let mut entry = guard.by_call_id.get(key).unwrap().entry.clone();
                entry.updated_at = now;
                let entry_ret = entry.clone();
                let g = &mut *guard;
                GeminiToolContinuationInner::upsert(
                    &mut g.by_call_id,
                    &mut g.by_call_id_order,
                    key.to_owned(),
                    entry,
                    seq,
                    now,
                );
                return Some(entry_ret);
            }
        }
        None
    }

    pub fn resolve_by_conv_id(&self, conv_id: &str) -> Option<GeminiToolContinuationEntry> {
        let key = conv_id.trim();
        if !is_valid_gemini_conversation_id(key) {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        let expired = guard
            .by_conv_id
            .get(key)
            .is_some_and(|s| now.duration_since(s.entry.updated_at) > GEMINI_TOOL_CONTINUATION_TTL);
        if expired {
            guard.by_conv_id.remove(key);
            return None;
        }
        if guard.by_conv_id.contains_key(key) {
            let seq = guard.bump_seq();
            let mut entry = guard.by_conv_id.get(key).unwrap().entry.clone();
            entry.updated_at = now;
            let entry_ret = entry.clone();
            let g = &mut *guard;
            GeminiToolContinuationInner::upsert(
                &mut g.by_conv_id,
                &mut g.by_conv_id_order,
                key.to_owned(),
                entry,
                seq,
                now,
            );
            return Some(entry_ret);
        }
        None
    }

    pub fn record(
        &self,
        account_id: &str,
        conversation_id: &str,
        session_id: Option<&str>,
        parent_request_id: &str,
        tool_calls: &[GeminiObservedToolCall],
        consumed_call_ids: &[String],
    ) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        for consumed in consumed_call_ids {
            let key = consumed.trim();
            if !key.is_empty() {
                guard.by_call_id.remove(key);
            }
        }
        let acct = account_id.trim();
        let conv = conversation_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(conv) {
            return;
        }
        let now = Instant::now();
        if let Some(prev) = guard.by_conv_id.get(conv).cloned() {
            for prev_tc in &prev.entry.pending_tool_calls {
                let cid = prev_tc.call_id.trim();
                if !cid.is_empty() {
                    guard.by_call_id.remove(cid);
                }
                if let Some(raw_id) = prev_tc.raw_call_id.as_deref().map(str::trim) {
                    if !raw_id.is_empty() {
                        guard.by_call_id.remove(raw_id);
                    }
                }
            }
        }
        let entry = GeminiToolContinuationEntry {
            account_id: CompactString::from(acct),
            conversation_id: conv.to_owned(),
            session_id: session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(CompactString::from),
            parent_request_id: parent_request_id.trim().to_owned(),
            pending_tool_calls: tool_calls.to_vec(),
            updated_at: now,
        };
        let conv_seq = guard.bump_seq();
        {
            let g = &mut *guard;
            GeminiToolContinuationInner::upsert(
                &mut g.by_conv_id,
                &mut g.by_conv_id_order,
                conv.to_owned(),
                entry.clone(),
                conv_seq,
                now,
            );
        }
        for tc in tool_calls {
            let client_id = tc.call_id.trim();
            if !client_id.is_empty() {
                let seq = guard.bump_seq();
                let g = &mut *guard;
                GeminiToolContinuationInner::upsert(
                    &mut g.by_call_id,
                    &mut g.by_call_id_order,
                    client_id.to_owned(),
                    entry.clone(),
                    seq,
                    now,
                );
            }
            if let Some(raw_id) = tc.raw_call_id.as_deref().map(str::trim) {
                if !raw_id.is_empty() && raw_id != client_id {
                    let seq = guard.bump_seq();
                    let g = &mut *guard;
                    GeminiToolContinuationInner::upsert(
                        &mut g.by_call_id,
                        &mut g.by_call_id_order,
                        raw_id.to_owned(),
                        entry.clone(),
                        seq,
                        now,
                    );
                }
            }
        }
    }

    pub fn clear(&self, conversation_ids: &[&str], call_ids: &[String]) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        for id in call_ids {
            let key = id.trim();
            if !key.is_empty() {
                guard.by_call_id.remove(key);
            }
        }
        for cid in conversation_ids {
            let key = cid.trim();
            if !key.is_empty() {
                if let Some(prev) = guard.by_conv_id.remove(key) {
                    for prev_tc in &prev.entry.pending_tool_calls {
                        let c = prev_tc.call_id.trim();
                        if !c.is_empty() {
                            guard.by_call_id.remove(c);
                        }
                        if let Some(raw_id) = prev_tc.raw_call_id.as_deref().map(str::trim) {
                            if !raw_id.is_empty() {
                                guard.by_call_id.remove(raw_id);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Extracts trailing tool-result call IDs (after the last assistant/model turn) across all
/// 4 client wire protocols, plus `trailing_result_count` (> 0 even when a Gemini
/// `functionResponse` omits an explicit `id` so `by_conv_id` fallback still activates and
/// gateway-side ID restoration can verify the raw inbound batch size).
pub(super) fn extract_trailing_tool_result_call_ids(
    proto: WireProtocol,
    body: &Value,
) -> (Vec<String>, usize) {
    let mut rev_chunks: Vec<Vec<String>> = Vec::new();
    let mut trailing_result_count: usize = 0;

    match proto {
        WireProtocol::Anthropic => {
            if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                for msg in messages.iter().rev() {
                    if msg.get("role").and_then(Value::as_str) == Some("assistant") {
                        break;
                    }
                    let mut chunk = Vec::new();
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                                trailing_result_count += 1;
                                if let Some(id) = block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    chunk.push(id.to_owned());
                                }
                            }
                        }
                    }
                    if !chunk.is_empty() {
                        rev_chunks.push(chunk);
                    }
                }
            }
        }
        WireProtocol::OpenAiChat => {
            if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                for msg in messages.iter().rev() {
                    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                    if role == "assistant" {
                        break;
                    }
                    if role == "tool" {
                        trailing_result_count += 1;
                        if let Some(id) = msg
                            .get("tool_call_id")
                            .or_else(|| msg.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            rev_chunks.push(vec![id.to_owned()]);
                        }
                    }
                }
            }
        }
        WireProtocol::OpenAiResponses => {
            if let Some(input) = body.get("input").and_then(Value::as_array) {
                for item in input.iter().rev() {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    let item_role = item.get("role").and_then(Value::as_str).unwrap_or("");
                    if item_role == "assistant"
                        || item_type.ends_with("_call")
                        || item_type == "reasoning"
                    {
                        break;
                    }
                    if item_type.ends_with("_call_output") {
                        trailing_result_count += 1;
                        if let Some(id) = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            rev_chunks.push(vec![id.to_owned()]);
                        }
                    }
                }
            }
        }
        WireProtocol::Gemini => {
            if let Some(contents) = body.get("contents").and_then(Value::as_array) {
                for turn in contents.iter().rev() {
                    if turn.get("role").and_then(Value::as_str) == Some("model") {
                        break;
                    }
                    let mut chunk = Vec::new();
                    if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(fr) = part
                                .get("functionResponse")
                                .or_else(|| part.get("function_response"))
                                .and_then(Value::as_object)
                            {
                                trailing_result_count += 1;
                                if let Some(id) = fr
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    chunk.push(id.to_owned());
                                }
                            }
                        }
                    }
                    if !chunk.is_empty() {
                        rev_chunks.push(chunk);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for chunk in rev_chunks.into_iter().rev() {
        for id in chunk {
            if seen.insert(id.clone()) {
                out.push(id);
            }
        }
    }
    (out, trailing_result_count)
}

pub(super) fn is_idless_or_synthetic_gemini_call_id(call_id: &str) -> bool {
    let trimmed = call_id.trim();
    trimmed.is_empty() || gateway_proto::wire::gemini::is_synthetic_auto_call_id(trimmed)
}

pub(super) fn gemini_tool_names_match(candidate: &str, pending: &str) -> bool {
    let c = candidate.trim();
    let p = pending.trim();
    if c.is_empty() || p.is_empty() {
        return false;
    }
    c == p
        || gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(c)
            == gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(p)
}

/// Restores exact upstream CRAGGemini `call_id`s onto id-less trailing Gemini tool calls
/// and tool results when a client (e.g. New API / Google GenAI Go SDK) strips `functionCall.id`
/// and `functionResponse.id` on continuation turns.
///
/// Strictly fail-open (leaves `draft` untouched) unless ALL invariants hold:
/// - `inbound_continuation_call_ids` is empty (never masks partial-ID malformed batches),
/// - `trailing_result_count == binding.pending_tool_calls.len()` (never masks missing/extra
///   results or `flush_unpaired_calls` synthetic error stubs),
/// - every `pending_tool_call` carries a unique, non-empty, non-synthetic `raw_call_id` whose
///   `draft.id_map.to_upstream_tool_id` mapping is identity,
/// - every trailing `ToolResult` in `draft` is id-less or carries a synthetic `call_auto_*` ID,
/// - trailing `ToolResult`s (and their paired preceding `Assistant` `ToolCall`s, when synthetic)
///   match `binding.pending_tool_calls` 1:1 by tool name (FIFO for duplicate names, preserving
///   exact `call_auto_*` pairing across reordered results).
pub(crate) fn restore_gemini_idless_continuation_call_ids(
    draft: &mut AttemptDraft,
    binding: &GeminiToolContinuationEntry,
    inbound_continuation_call_ids: &[String],
    trailing_result_count: usize,
) -> Vec<String> {
    if !inbound_continuation_call_ids.is_empty()
        || binding.pending_tool_calls.is_empty()
        || trailing_result_count != binding.pending_tool_calls.len()
    {
        return Vec::new();
    }

    let mut pending_targets: Vec<(&str, &str)> =
        Vec::with_capacity(binding.pending_tool_calls.len());
    let mut seen_raw_ids: HashSet<&str> = HashSet::with_capacity(binding.pending_tool_calls.len());
    for tc in &binding.pending_tool_calls {
        let Some(raw_id) = tc.raw_call_id.as_deref().map(str::trim).filter(|s| {
            !s.is_empty() && !gateway_proto::wire::gemini::is_synthetic_auto_call_id(s)
        }) else {
            return Vec::new();
        };
        let name = tc.name.trim();
        if name.is_empty()
            || !seen_raw_ids.insert(raw_id)
            || draft.id_map.to_upstream_tool_id(raw_id) != raw_id
        {
            return Vec::new();
        }
        pending_targets.push((raw_id, name));
    }

    let items = draft.items();
    let Some(last_assistant_idx) = items
        .iter()
        .rposition(|item| item.role == FlatRole::Assistant)
    else {
        return Vec::new();
    };

    let mut trailing_result_indices: Vec<usize> = Vec::new();
    for (idx, item) in items.iter().enumerate().skip(last_assistant_idx + 1) {
        if let FlatBlock::ToolResult { call_id, .. } = &item.block {
            if !is_idless_or_synthetic_gemini_call_id(call_id) {
                return Vec::new();
            }
            trailing_result_indices.push(idx);
        }
    }
    if trailing_result_indices.len() != pending_targets.len() {
        return Vec::new();
    }

    let mut assistant_turn_start = last_assistant_idx;
    while assistant_turn_start > 0 && items[assistant_turn_start - 1].role == FlatRole::Assistant {
        assistant_turn_start -= 1;
    }
    let mut preceding_call_indices: Vec<usize> = Vec::new();
    for (idx, item) in items[assistant_turn_start..=last_assistant_idx]
        .iter()
        .enumerate()
    {
        if matches!(item.block, FlatBlock::ToolCall { .. }) {
            preceding_call_indices.push(assistant_turn_start + idx);
        }
    }

    let mut planned_edits: Vec<(usize, String)> =
        Vec::with_capacity(preceding_call_indices.len() + trailing_result_indices.len());
    let mut used_pending = vec![false; pending_targets.len()];

    let all_preceding_synthetic = !preceding_call_indices.is_empty()
        && preceding_call_indices.len() == pending_targets.len()
        && preceding_call_indices.iter().all(|&idx| {
            matches!(
                &items[idx].block,
                FlatBlock::ToolCall { call_id, .. }
                    if is_idless_or_synthetic_gemini_call_id(call_id)
            )
        });

    if all_preceding_synthetic {
        let mut synthetic_to_raw: HashMap<&str, (&str, &str)> =
            HashMap::with_capacity(preceding_call_indices.len());
        for &c_idx in &preceding_call_indices {
            let FlatBlock::ToolCall { call_id, name, .. } = &items[c_idx].block else {
                return Vec::new();
            };
            let Some(p_idx) = pending_targets
                .iter()
                .enumerate()
                .find(|&(i, (_, pname))| !used_pending[i] && name.trim() == *pname)
                .or_else(|| {
                    pending_targets.iter().enumerate().find(|&(i, (_, pname))| {
                        !used_pending[i] && gemini_tool_names_match(name, pname)
                    })
                })
                .map(|(i, _)| i)
            else {
                return Vec::new();
            };
            used_pending[p_idx] = true;
            let (raw_id, pname) = pending_targets[p_idx];
            let trimmed_cid = call_id.trim();
            if trimmed_cid.is_empty()
                || synthetic_to_raw
                    .insert(trimmed_cid, (raw_id, pname))
                    .is_some()
            {
                return Vec::new();
            }
            planned_edits.push((c_idx, raw_id.to_owned()));
        }

        let mut used_result_raw: HashSet<&str> =
            HashSet::with_capacity(trailing_result_indices.len());
        for &r_idx in &trailing_result_indices {
            let FlatBlock::ToolResult {
                call_id, tool_name, ..
            } = &items[r_idx].block
            else {
                return Vec::new();
            };
            let trimmed_cid = call_id.trim();
            let Some(&(raw_id, pname)) = synthetic_to_raw.get(trimmed_cid) else {
                return Vec::new();
            };
            if let Some(tname) = tool_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !gemini_tool_names_match(tname, pname) {
                    return Vec::new();
                }
            }
            if !used_result_raw.insert(raw_id) {
                return Vec::new();
            }
            planned_edits.push((r_idx, raw_id.to_owned()));
        }
    } else {
        if !preceding_call_indices.is_empty() {
            let preceding_real_ids_match = preceding_call_indices.len() == pending_targets.len()
                && preceding_call_indices
                    .iter()
                    .all(|&idx| match &items[idx].block {
                        FlatBlock::ToolCall { call_id, .. } => {
                            let c = call_id.trim();
                            seen_raw_ids.contains(c)
                                || seen_raw_ids.contains(draft.id_map.to_upstream_tool_id(c))
                        }
                        _ => false,
                    });
            if !preceding_real_ids_match {
                return Vec::new();
            }
        }
        for &r_idx in &trailing_result_indices {
            let FlatBlock::ToolResult { tool_name, .. } = &items[r_idx].block else {
                return Vec::new();
            };
            let Some(tname) = tool_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            let Some(p_idx) = pending_targets
                .iter()
                .enumerate()
                .find(|&(i, (_, pname))| !used_pending[i] && tname == *pname)
                .or_else(|| {
                    pending_targets.iter().enumerate().find(|&(i, (_, pname))| {
                        !used_pending[i] && gemini_tool_names_match(tname, pname)
                    })
                })
                .map(|(i, _)| i)
            else {
                return Vec::new();
            };
            used_pending[p_idx] = true;
            planned_edits.push((r_idx, pending_targets[p_idx].0.to_owned()));
        }
    }

    let restored_ids: Vec<String> = pending_targets
        .iter()
        .map(|(raw_id, _)| (*raw_id).to_owned())
        .collect();
    let items_mut = draft.items_mut();
    for (idx, raw_id) in planned_edits {
        match &mut items_mut[idx].block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                *call_id = raw_id;
            }
            _ => {}
        }
    }
    restored_ids
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum GeminiTurnLogAction {
    Normal,
    MergeIntoParent {
        parent_request_id: String,
        conversation_id: Option<String>,
        tools: Vec<String>,
    },
    SkipLog,
}

pub(super) fn clear_gemini_continuation_ids(
    store: &GeminiToolContinuationStore,
    reported_conv_id: Option<&str>,
    outbound_conv_id: Option<&str>,
    consumed_call_ids: &[String],
) {
    let mut conv_ids: Vec<&str> = Vec::with_capacity(2);
    if let Some(c) = reported_conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        conv_ids.push(c);
    }
    if let Some(c) = outbound_conv_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !conv_ids.contains(&c) {
            conv_ids.push(c);
        }
    }
    store.clear(&conv_ids, consumed_call_ids);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_gemini_tool_continuation(
    store: &GeminiToolContinuationStore,
    target_channel: TargetChannel,
    is_gemini_compact: bool,
    account_id: &str,
    request_id: &str,
    session_id: Option<&str>,
    outbound_conversation_id: Option<&str>,
    attempt_continuation_binding: Option<&GeminiToolContinuationEntry>,
    continuation_call_ids: &[String],
    has_trailing_tool_results: bool,
    provider_meta: Option<&GeminiProviderResultMeta>,
    observed_tool_calls: &[GeminiObservedToolCall],
    usage: &FlatUsage,
) -> GeminiTurnLogAction {
    if target_channel != TargetChannel::GeminiCrag || is_gemini_compact {
        return GeminiTurnLogAction::Normal;
    }

    let reported_conv_id = provider_meta
        .and_then(|m| m.conversation_id.as_deref())
        .map(str::trim)
        .filter(|s| is_valid_gemini_conversation_id(s))
        .or_else(|| {
            outbound_conversation_id
                .map(str::trim)
                .filter(|s| is_valid_gemini_conversation_id(s))
        });

    let effective_binding: Option<GeminiToolContinuationEntry> =
        attempt_continuation_binding.cloned().or_else(|| {
            if has_trailing_tool_results {
                reported_conv_id.and_then(|cid| store.resolve_by_conv_id(cid))
            } else {
                None
            }
        });

    let cache_creation = usage.cache_creation_input_tokens.unwrap_or(
        usage.cache_creation_5m_tokens.unwrap_or(0) + usage.cache_creation_1h_tokens.unwrap_or(0),
    );
    let total_used_tokens = usage.input_tokens.unwrap_or(0)
        + usage.output_tokens.unwrap_or(0)
        + usage.cache_read_input_tokens.unwrap_or(0)
        + cache_creation
        + usage.reasoning_tokens.unwrap_or(0);

    let awaiting_tool_results = provider_meta.is_some_and(|m| m.awaiting_tool_results);
    let explicit_local_tool_drain = provider_meta.is_some_and(|m| m.local_tool_drain);
    let has_provider_model_version = provider_meta
        .and_then(|m| m.provider_model_version.as_deref())
        .is_some_and(|s| !s.trim().is_empty());

    // Exact SSOT parity with `src/lib/gemini/scheduler.mjs:6562-6575` (#2435 included).
    let is_local_tool_drain = effective_binding
        .as_ref()
        .is_some_and(|b| b.account_id.as_str() == account_id)
        && awaiting_tool_results
        && !observed_tool_calls.is_empty()
        && total_used_tokens == 0
        && (explicit_local_tool_drain || !has_provider_model_version);

    let effective_parent_request_id = if is_local_tool_drain {
        effective_binding
            .as_ref()
            .map(|b| b.parent_request_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("")
    } else {
        request_id
    };

    if awaiting_tool_results && !observed_tool_calls.is_empty() {
        if let Some(conv_id) = reported_conv_id {
            let effective_sid = session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    effective_binding
                        .as_ref()
                        .and_then(|b| b.session_id.as_deref())
                });
            store.record(
                account_id,
                conv_id,
                effective_sid,
                effective_parent_request_id,
                observed_tool_calls,
                continuation_call_ids,
            );
        } else {
            clear_gemini_continuation_ids(
                store,
                reported_conv_id,
                outbound_conversation_id,
                continuation_call_ids,
            );
        }
    } else {
        clear_gemini_continuation_ids(
            store,
            reported_conv_id,
            outbound_conversation_id,
            continuation_call_ids,
        );
    }

    if !is_local_tool_drain {
        return GeminiTurnLogAction::Normal;
    }

    if effective_parent_request_id.is_empty() {
        return GeminiTurnLogAction::SkipLog;
    }

    let tools: Vec<String> = observed_tool_calls
        .iter()
        .filter_map(|tc| {
            let trimmed = tc.name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect();
    GeminiTurnLogAction::MergeIntoParent {
        parent_request_id: effective_parent_request_id.to_owned(),
        conversation_id: reported_conv_id.map(ToOwned::to_owned),
        tools,
    }
}

// ============================================================================
// Upstream Stream Abstraction & Non-Streaming JSON -> FlatStreamEvent Bridge
// ============================================================================

/// Compute the stable monotonic outbound session epoch generation for an acquired lease.
///
/// `scheduler-core` treats `reset_generation` as a one-shot watermark signal (`> 0` on the
/// first attempt after a fault/reset unbind, then `0` once committed at `sticky_generation`),
/// while `sticky_generation` stays monotonically pinned across all settled turns on the new
/// slot. Deriving the outbound epoch generation from
/// `sticky_generation.saturating_sub(1).max(reset_generation)` keeps `outbound_epoch` and
/// `X-Claude-Code-Session-Id` identical across `B1`, `B2`, and auxiliary follow-ups on the
/// switched slot, while keeping `0` on fresh `gen=1` sessions and bumping cleanly on every
/// switch or reset.
pub(super) fn resolve_stable_outbound_epoch_generation(
    sticky_generation: u64,
    reset_generation: u64,
) -> u64 {
    sticky_generation.saturating_sub(1).max(reset_generation)
}

pub(super) fn build_unified_outbound_epoch(
    stood_in: bool,
    slot_id: &str,
    account_id: &str,
    epoch_generation: u64,
) -> String {
    let prefix = if stood_in { "standin" } else { "vm" };
    if epoch_generation > 0 {
        format!("{prefix}:{slot_id}:{account_id}:rg{epoch_generation}")
    } else {
        format!("{prefix}:{slot_id}:{account_id}")
    }
}

pub(super) const MAX_SESSION_LAST_MESSAGE_IDS: usize = 8192;

pub(super) type SessionLastMsgIdMap =
    std::sync::Mutex<std::collections::HashMap<(String, String, String, String), String>>;

pub(super) static SESSION_LAST_MESSAGE_IDS: std::sync::OnceLock<SessionLastMsgIdMap> =
    std::sync::OnceLock::new();

pub(super) fn session_last_message_id_map() -> &'static SessionLastMsgIdMap {
    SESSION_LAST_MESSAGE_IDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(super) fn record_session_last_message_id(
    session_key: &str,
    account_id: &str,
    slot_id: &str,
    outbound_epoch: &str,
    message_id: &str,
) {
    let sk = session_key.trim();
    let epoch = outbound_epoch.trim();
    let mid = message_id.trim();
    if sk.is_empty() || epoch.is_empty() || mid.is_empty() || !mid.starts_with("msg_") {
        return;
    }
    if let Ok(mut guard) = session_last_message_id_map().lock() {
        if guard.len() >= MAX_SESSION_LAST_MESSAGE_IDS {
            let to_remove: Vec<_> = guard
                .keys()
                .take(MAX_SESSION_LAST_MESSAGE_IDS / 2)
                .cloned()
                .collect();
            for k in to_remove {
                guard.remove(&k);
            }
        }
        guard.insert(
            (
                sk.to_owned(),
                account_id.to_owned(),
                slot_id.to_owned(),
                epoch.to_owned(),
            ),
            mid.to_owned(),
        );
    }
}

pub(super) fn lookup_session_last_message_id(
    session_key: &str,
    account_id: &str,
    slot_id: &str,
    outbound_epoch: &str,
) -> Option<String> {
    let sk = session_key.trim();
    let epoch = outbound_epoch.trim();
    if sk.is_empty() || epoch.is_empty() {
        return None;
    }
    session_last_message_id_map().lock().ok().and_then(|guard| {
        guard
            .get(&(
                sk.to_owned(),
                account_id.to_owned(),
                slot_id.to_owned(),
                epoch.to_owned(),
            ))
            .cloned()
    })
}

#[cfg(test)]
mod prev_response_store_memory_tests {
    use super::*;

    fn make_text_item(text: &str) -> FlatItem {
        FlatItem::user_text(0, text)
    }

    #[test]
    fn enforces_per_session_frontier_cap_and_byte_budget() {
        let store = PreviousResponseStore::with_limits(64, 4_096, 2_048, 2);
        let sess_a = Some(CompactString::from("sess-a"));
        let sess_b = Some(CompactString::from("sess-b"));

        // 4 turns in sess-a must only retain the newest 2 turns (breaking O(T^2) hoarding).
        for idx in 1..=4 {
            store.record_with_session(
                format!("resp_a_{idx}"),
                Vec::new(),
                vec![make_text_item(&"a".repeat(200))],
                sess_a.clone(),
            );
        }
        assert!(!store.contains_fresh("resp_a_1"));
        assert!(!store.contains_fresh("resp_a_2"));
        assert!(store.contains_fresh("resp_a_3"));
        assert!(store.contains_fresh("resp_a_4"));

        // Oversized single entry must be rejected without evicting existing sessions.
        store.record_with_session(
            "resp_giant",
            Vec::new(),
            vec![make_text_item(&"z".repeat(3_000))],
            sess_b.clone(),
        );
        assert!(!store.contains_fresh("resp_giant"));
        assert!(store.contains_fresh("resp_a_4"));

        // Filling past max_bytes evicts oldest entries globally and keeps total_bytes <= max_bytes.
        for idx in 1..=8 {
            store.record_with_session(
                format!("resp_b_{idx}"),
                Vec::new(),
                vec![make_text_item(&"b".repeat(900))],
                Some(CompactString::from(format!("sess-other-{idx}"))),
            );
        }
        assert!(store.total_bytes() <= 4_096);
        assert!(!store.contains_fresh("resp_a_3"));
        assert!(store.contains_fresh("resp_b_8"));
    }

    #[test]
    fn oversized_turn_preserves_session_root_without_storing_payload() {
        use super::super::{HeaderMap, InboundEndpointKind, json};

        let parse_responses = |body: Value| {
            gateway_proto::convert::parse_inbound(
                &InboundEndpointKind::OpenAiResponsesHttp,
                &serde_json::to_vec(&body).unwrap(),
                &HeaderMap::new(),
            )
            .unwrap()
        };

        let store = PreviousResponseStore::with_limits(4, 4_096, 2_048, 2);
        let normal_sid = Some(CompactString::from("sess-normal"));
        let sticky_sid = Some(CompactString::from("sess-sticky"));

        store.record_with_session(
            "resp_normal",
            Vec::new(),
            vec![make_text_item(&"n".repeat(200))],
            normal_sid,
        );
        let bytes_before = store.total_bytes();

        // Turn exceeding `max_entry_bytes` drops full items but keeps lightweight id -> root_session_id.
        let seed_turn = parse_responses(json!({
            "model": "gpt-5.4",
            "instructions": "keep sticky",
            "input": "hello"
        }));
        store.record_with_session(
            "resp_oversized_1",
            seed_turn.directives,
            vec![make_text_item(&"z".repeat(3_000))],
            sticky_sid,
        );

        assert_eq!(
            store.lookup_session_root("resp_oversized_1").as_deref(),
            Some("sess-sticky")
        );
        assert!(!store.contains_fresh("resp_oversized_1"));
        assert!(store.lookup("resp_oversized_1").is_none());
        assert!(store.contains_fresh("resp_normal"));
        assert_eq!(store.total_bytes(), bytes_before);

        // Expansion failure matches missing/expired behavior: previous_response_id stays intact.
        let mut req_oversized = parse_responses(json!({
            "model": "gpt-5.4",
            "previous_response_id": "resp_oversized_1",
            "input": "follow-up"
        }));
        let mut req_missing = parse_responses(json!({
            "model": "gpt-5.4",
            "previous_response_id": "resp_never_seen",
            "input": "follow-up"
        }));
        assert!(!store.expand_and_finalize(&mut req_oversized));
        assert!(!store.expand_and_finalize(&mut req_missing));
        assert_eq!(
            req_oversized.passthrough.previous_response_id.as_deref(),
            Some("resp_oversized_1")
        );
        assert!(!req_oversized.passthrough.responses_prev_expanded);
        assert_eq!(req_oversized.items.len(), req_missing.items.len());
        assert_eq!(req_oversized.directives.len(), req_missing.directives.len());

        // Chained oversized turns collapse back to the same root session.
        let chained_root = store.lookup_session_root("resp_oversized_1");
        store.record_with_session(
            "resp_oversized_2",
            Vec::new(),
            vec![make_text_item(&"z".repeat(3_500))],
            chained_root,
        );
        assert_eq!(
            store.lookup_session_root("resp_oversized_2").as_deref(),
            Some("sess-sticky")
        );

        // Overwriting an existing normal turn with an oversized turn evicts its stale payload
        // while keeping the updated lightweight root_session_id mapping.
        store.record_with_session(
            "resp_normal",
            Vec::new(),
            vec![make_text_item(&"w".repeat(3_000))],
            Some(CompactString::from("sess-rebound")),
        );
        assert!(!store.contains_fresh("resp_normal"));
        assert!(store.lookup("resp_normal").is_none());
        assert_eq!(
            store.lookup_session_root("resp_normal").as_deref(),
            Some("sess-rebound")
        );
        assert_eq!(store.total_bytes(), 0);

        // Lightweight session_roots table itself stays bounded by max_items (4).
        for idx in 1..=6 {
            store.record_with_session(
                format!("resp_over_cap_{idx}"),
                Vec::new(),
                vec![make_text_item(&"x".repeat(3_000))],
                Some(CompactString::from(format!("sess-cap-{idx}"))),
            );
        }
        assert_eq!(store.lookup_session_root("resp_oversized_1"), None);
        assert_eq!(
            store.lookup_session_root("resp_over_cap_6").as_deref(),
            Some("sess-cap-6")
        );

        // Expired lightweight session_root entries are cleaned up by prune_expired / lookup.
        if let Some(expired_at) =
            Instant::now().checked_sub(PREV_RESPONSE_TTL + Duration::from_secs(1))
        {
            if let Some((_, ts)) = store
                .inner
                .lock()
                .unwrap()
                .session_roots
                .get_mut("resp_over_cap_3")
            {
                *ts = expired_at;
            }
            assert_eq!(store.prune_expired(), 1);
            assert_eq!(store.lookup_session_root("resp_over_cap_3"), None);
        }
    }
}
