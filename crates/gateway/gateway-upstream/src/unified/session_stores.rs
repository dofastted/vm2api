//! Session-scoped state stores (`PreviousResponseStore`, Gemini preset/tool continuation stores, outbound epoch & last message IDs).

use super::{
    Arc, AttemptDraft, BTreeMap, BTreeSet, CollectedFlatResponse, CompactString, DirectivePos,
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

pub(super) const MAX_SESSION_HOME_PATHS: usize = 8_192;

pub(super) const SESSION_HOME_PATH_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug)]
struct SessionHomePathEntry {
    state: Arc<gateway_ir::HomePathSessionState>,
    updated_at: Instant,
}

/// Bounded in-memory store of per-session + per-slot home-path unification bindings so
/// multi-turn and incremental (`previous_response_id`) requests keep identical 2-layer home
/// mappings and restore responses even when a follow-up delta carries no paths.
#[derive(Debug, Default)]
pub struct SessionHomePathStore {
    inner: Mutex<HashMap<String, SessionHomePathEntry>>,
}

impl SessionHomePathStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(
        &self,
        key: &str,
        target_slot_home: &str,
    ) -> Option<Arc<gateway_ir::HomePathSessionState>> {
        let trimmed = key.trim();
        if trimmed.is_empty() || target_slot_home.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        let entry = guard.get(trimmed)?;
        if now.duration_since(entry.updated_at) > SESSION_HOME_PATH_TTL {
            guard.remove(trimmed);
            return None;
        }
        if entry.state.target_slot_home != target_slot_home {
            return None;
        }
        Some(Arc::clone(&entry.state))
    }

    pub fn record(&self, key: String, state: gateway_ir::HomePathSessionState) {
        self.record_shared(key, Arc::new(state));
    }

    pub fn record_shared(&self, key: String, state: Arc<gateway_ir::HomePathSessionState>) {
        let trimmed = key.trim();
        if trimmed.is_empty() || state.target_slot_home.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        if !guard.contains_key(trimmed) && guard.len() >= MAX_SESSION_HOME_PATHS {
            guard.retain(|_, v| now.duration_since(v.updated_at) <= SESSION_HOME_PATH_TTL);
            if guard.len() >= MAX_SESSION_HOME_PATHS
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.updated_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            trimmed.to_owned(),
            SessionHomePathEntry {
                state,
                updated_at: now,
            },
        );
    }
}

#[derive(Clone, Debug)]
struct SessionBrandEntry {
    state: Arc<gateway_ir::BrandSessionState>,
    updated_at: Instant,
}

/// Bounded in-memory store of per-session + per-slot reversible brand aliasing state so
/// multi-turn conversations and prefix-cache hits keep identical numbered brand aliases and 100%
/// lossless response restoration.
#[derive(Debug, Default)]
pub struct SessionBrandStore {
    inner: Mutex<HashMap<String, SessionBrandEntry>>,
}

impl SessionBrandStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(&self, key: &str) -> Option<Arc<gateway_ir::BrandSessionState>> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let now = Instant::now();
        let entry = guard.get(trimmed)?;
        if now.duration_since(entry.updated_at) > SESSION_HOME_PATH_TTL {
            guard.remove(trimmed);
            return None;
        }
        Some(Arc::clone(&entry.state))
    }

    pub fn record_shared(&self, key: String, state: Arc<gateway_ir::BrandSessionState>) {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        if !guard.contains_key(trimmed) && guard.len() >= MAX_SESSION_HOME_PATHS {
            guard.retain(|_, v| now.duration_since(v.updated_at) <= SESSION_HOME_PATH_TTL);
            if guard.len() >= MAX_SESSION_HOME_PATHS
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.updated_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            trimmed.to_owned(),
            SessionBrandEntry {
                state,
                updated_at: now,
            },
        );
    }
}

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
    /// Root session of a child thread whose own key is `root_session_id`. Continuations that
    /// drop the child markers restore the child key, `subagent` source and this parent.
    pub subagent_parent: Option<CompactString>,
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
    // Per-session eviction and direct expiry can remove an entry in the middle
    // of the FIFO. Leaving its id behind both retains memory behind a fresh
    // head and makes a later insertion of that id inherit the old position.
    fn remove_id(&mut self, id: &str) -> bool {
        if !self.remove_turn(id) {
            return false;
        }
        if let Some(pos) = self.order.iter().rposition(|x| x == id) {
            self.order.remove(pos);
        }
        true
    }

    // FIFO consumers already popped the id and need no linear scan.
    fn remove_turn(&mut self, id: &str) -> bool {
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
                    if self.remove_turn(&oldest) {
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
        guard.remove_id(&id);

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
            guard.remove_turn(&oldest);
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
    /// Calls this live conversation already received results for. Some proxies merge those
    /// earlier results into the next batch, which CRAGGemini accepts.
    pub resolved_call_ids: Arc<HashSet<String>>,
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
        let mut resolved_call_ids = Arc::default();
        if let Some(prev) = guard.by_conv_id.get(conv).cloned() {
            resolved_call_ids = prev.entry.resolved_call_ids;
            let delivered = consumed_call_ids.iter().map(|id| id.trim()).filter(|id| {
                prev.entry
                    .pending_tool_calls
                    .iter()
                    .any(|tc| tool_call_has_id(tc, id))
            });
            Arc::make_mut(&mut resolved_call_ids).extend(delivered.map(str::to_owned));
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
            resolved_call_ids,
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

const CC_USER_INTERJECTION_MARKER: &str = "The user sent a new message while you were working";

// Clients re-attach their own wrapper blocks to every retry; counting them would disable the breaker.
fn is_new_user_text(text: &str) -> bool {
    text.contains(CC_USER_INTERJECTION_MARKER)
        || !gateway_risk::strip_sdk_wrapper_boilerplate(text).is_empty()
}

fn is_new_user_content(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => is_new_user_text(text),
        Some(Value::Array(blocks)) => blocks.iter().any(is_new_user_block),
        _ => false,
    }
}

fn is_new_user_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str).unwrap_or("") {
        "text" | "input_text" => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(is_new_user_text),
        "image" | "document" | "search_result" | "container_upload" | "image_url"
        | "input_audio" | "file" | "input_image" | "input_file" => true,
        _ => false,
    }
}

pub(super) fn trailing_turn_has_new_user_content(proto: WireProtocol, body: &Value) -> bool {
    let is_user = |v: &Value| v.get("role").and_then(Value::as_str) == Some("user");
    let entries = |key: &str| {
        body.get(key)
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .rev()
    };
    match proto {
        WireProtocol::Anthropic | WireProtocol::OpenAiChat => entries("messages")
            .take_while(|m| m.get("role").and_then(Value::as_str) != Some("assistant"))
            .any(|m| is_user(m) && is_new_user_content(m.get("content"))),
        WireProtocol::OpenAiResponses => entries("input")
            .take_while(|item| {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                item.get("role").and_then(Value::as_str) != Some("assistant")
                    && !item_type.ends_with("_call")
                    && item_type != "reasoning"
            })
            .any(|item| {
                (is_user(item) && is_new_user_content(item.get("content")))
                    || is_new_user_block(item)
            }),
        WireProtocol::Gemini => entries("contents")
            .take_while(|turn| turn.get("role").and_then(Value::as_str) != Some("model"))
            .filter_map(|turn| turn.get("parts").and_then(Value::as_array))
            .flatten()
            .any(|part| {
                ["inlineData", "inline_data", "fileData", "file_data"]
                    .iter()
                    .any(|key| part.get(key).is_some())
                    || part
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(is_new_user_text)
            }),
    }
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

#[derive(Clone, Debug)]
pub(super) enum GeminiToolContinuationStoreUpdate {
    Noop,
    Record {
        account_id: String,
        conversation_id: String,
        session_id: Option<String>,
        parent_request_id: String,
        tool_calls: Vec<GeminiObservedToolCall>,
        consumed_call_ids: Vec<String>,
    },
    Clear {
        conversation_ids: Vec<String>,
        consumed_call_ids: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub(super) struct GeminiToolContinuationPlan {
    pub(super) action: GeminiTurnLogAction,
    pub(super) store_update: GeminiToolContinuationStoreUpdate,
}

fn tool_call_has_id(tc: &GeminiObservedToolCall, id: &str) -> bool {
    tc.call_id.trim() == id || tc.raw_call_id.as_deref().map(str::trim) == Some(id)
}

/// Verifies whether an inbound trailing tool-result batch actually matches a
/// candidate `by_conv_id` continuation entry so unrelated tabs/branches sharing
/// the same `X-Session-Id` never bind to or fold into another turn's pending tools.
pub(super) fn continuation_binding_matches_inbound(
    binding: &GeminiToolContinuationEntry,
    continuation_call_ids: &[String],
    trailing_tool_result_count: usize,
) -> bool {
    if binding.pending_tool_calls.is_empty() || trailing_tool_result_count == 0 {
        return false;
    }
    if continuation_call_ids.is_empty() {
        return trailing_tool_result_count == binding.pending_tool_calls.len();
    }
    if trailing_tool_result_count != continuation_call_ids.len() {
        return false;
    }
    let mut used = vec![false; binding.pending_tool_calls.len()];
    for raw_cid in continuation_call_ids {
        let cid = raw_cid.trim();
        if cid.is_empty() {
            return false;
        }
        let pending = binding
            .pending_tool_calls
            .iter()
            .enumerate()
            .position(|(idx, tc)| !used[idx] && tool_call_has_id(tc, cid));
        match pending {
            Some(pos) => used[pos] = true,
            None if binding.resolved_call_ids.contains(cid) => {}
            None => return false,
        }
    }
    used.into_iter().all(|matched| matched)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DraftToolHistoryValidation {
    CleanNoTools,
    StrictlyPairedWithExplicitIds,
    ContainsIdlessOrSyntheticToolIds,
    UnresolvedPreviousResponseId,
    BrokenToolPairing,
}

impl DraftToolHistoryValidation {
    #[inline]
    pub(crate) fn is_self_consistent(self) -> bool {
        matches!(
            self,
            Self::CleanNoTools | Self::StrictlyPairedWithExplicitIds
        )
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CleanNoTools => "clean_no_tools",
            Self::StrictlyPairedWithExplicitIds => "strictly_paired",
            Self::ContainsIdlessOrSyntheticToolIds => "idless_or_synthetic",
            Self::UnresolvedPreviousResponseId => "unresolved_prev_resp",
            Self::BrokenToolPairing => "broken_pairing",
        }
    }
}

pub(crate) fn short_hash_12(raw: &str) -> String {
    use sha2::Digest;
    let digest = hex::encode(sha2::Sha256::digest(raw.as_bytes()));
    digest[..12].to_owned()
}

fn validate_raw_anthropic_tool_history(body: &Value) -> DraftToolHistoryValidation {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return DraftToolHistoryValidation::CleanNoTools;
    };
    let mut saw_tool = false;
    let mut pending_ids: HashSet<String> = HashSet::new();
    let mut cursor = 0usize;
    while cursor < messages.len() {
        let role = messages[cursor]
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("");
        let seg_start = cursor;
        while cursor < messages.len()
            && messages[cursor]
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                == role
        {
            cursor += 1;
        }
        match role {
            "assistant" => {
                if !pending_ids.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                for msg in &messages[seg_start..cursor] {
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("tool_use") => {
                                    saw_tool = true;
                                    let Some(id) = block
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    else {
                                        return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                                    };
                                    if is_idless_or_synthetic_gemini_call_id(id) {
                                        return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                                    }
                                    if block
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .is_none_or(str::is_empty)
                                    {
                                        return DraftToolHistoryValidation::BrokenToolPairing;
                                    }
                                    if !pending_ids.insert(id.to_owned()) {
                                        return DraftToolHistoryValidation::BrokenToolPairing;
                                    }
                                }
                                Some("tool_result") => {
                                    return DraftToolHistoryValidation::BrokenToolPairing;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "user" => {
                let mut result_count = 0usize;
                let mut seen_results: HashSet<String> = HashSet::new();
                for msg in &messages[seg_start..cursor] {
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("tool_result") => {
                                    saw_tool = true;
                                    result_count += 1;
                                    let Some(id) = block
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    else {
                                        return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                                    };
                                    if is_idless_or_synthetic_gemini_call_id(id) {
                                        return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                                    }
                                    if !seen_results.insert(id.to_owned())
                                        || !pending_ids.remove(id)
                                    {
                                        return DraftToolHistoryValidation::BrokenToolPairing;
                                    }
                                }
                                Some("tool_use") => {
                                    return DraftToolHistoryValidation::BrokenToolPairing;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !pending_ids.is_empty() || (result_count == 0 && !seen_results.is_empty()) {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
            }
            _ => {
                if !pending_ids.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                for msg in &messages[seg_start..cursor] {
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            if matches!(
                                block.get("type").and_then(Value::as_str),
                                Some("tool_use" | "tool_result")
                            ) {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                        }
                    }
                }
            }
        }
    }
    if !pending_ids.is_empty() {
        return DraftToolHistoryValidation::BrokenToolPairing;
    }
    if saw_tool {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

fn validate_raw_openai_chat_tool_history(body: &Value) -> DraftToolHistoryValidation {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return DraftToolHistoryValidation::CleanNoTools;
    };
    let mut saw_tool = false;
    let mut pending_ids: HashSet<String> = HashSet::new();
    let mut seen_results_in_batch: HashSet<String> = HashSet::new();
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {}
            "function" => return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds,
            "assistant" => {
                if !pending_ids.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                seen_results_in_batch.clear();
                if msg.get("function_call").is_some_and(|v| !v.is_null()) {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                }
                if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in tool_calls {
                        saw_tool = true;
                        let Some(id) = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                        };
                        if is_idless_or_synthetic_gemini_call_id(id) {
                            return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                        }
                        let name_ok = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| tc.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty());
                        if !name_ok || !pending_ids.insert(id.to_owned()) {
                            return DraftToolHistoryValidation::BrokenToolPairing;
                        }
                    }
                }
            }
            "tool" => {
                saw_tool = true;
                let Some(id) = msg
                    .get("tool_call_id")
                    .or_else(|| msg.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                };
                if is_idless_or_synthetic_gemini_call_id(id) {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                }
                if !seen_results_in_batch.insert(id.to_owned()) || !pending_ids.remove(id) {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
            }
            _ => {
                if !pending_ids.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                seen_results_in_batch.clear();
            }
        }
    }
    if !pending_ids.is_empty() {
        return DraftToolHistoryValidation::BrokenToolPairing;
    }
    if saw_tool {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

fn validate_raw_gemini_tool_history(body: &Value) -> DraftToolHistoryValidation {
    let Some(contents) = body.get("contents").and_then(Value::as_array) else {
        return DraftToolHistoryValidation::CleanNoTools;
    };
    let mut saw_tool = false;
    let mut pending_calls: HashMap<String, String> = HashMap::new();
    let mut cursor = 0usize;
    while cursor < contents.len() {
        let is_model = contents[cursor]
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r == "model");
        let seg_start = cursor;
        while cursor < contents.len()
            && contents[cursor]
                .get("role")
                .and_then(Value::as_str)
                .is_some_and(|r| r == "model")
                == is_model
        {
            cursor += 1;
        }
        if is_model {
            if !pending_calls.is_empty() {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
            for turn in &contents[seg_start..cursor] {
                if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(fc) = part
                            .get("functionCall")
                            .or_else(|| part.get("function_call"))
                        {
                            saw_tool = true;
                            let Some(id) = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            };
                            if is_idless_or_synthetic_gemini_call_id(id) {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            }
                            let Some(name) = fc
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            };
                            if pending_calls
                                .insert(id.to_owned(), name.to_owned())
                                .is_some()
                            {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                        }
                        if part
                            .get("functionResponse")
                            .or_else(|| part.get("function_response"))
                            .is_some()
                        {
                            return DraftToolHistoryValidation::BrokenToolPairing;
                        }
                    }
                }
            }
        } else {
            let mut seen_results: HashSet<String> = HashSet::new();
            for turn in &contents[seg_start..cursor] {
                if let Some(parts) = turn.get("parts").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(fr) = part
                            .get("functionResponse")
                            .or_else(|| part.get("function_response"))
                        {
                            saw_tool = true;
                            let Some(id) = fr
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            else {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            };
                            if is_idless_or_synthetic_gemini_call_id(id) {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            }
                            if !seen_results.insert(id.to_owned()) {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                            let Some(expected_name) = pending_calls.remove(id) else {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            };
                            if let Some(resp_name) = fr
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                if !gemini_tool_names_match(resp_name, &expected_name) {
                                    return DraftToolHistoryValidation::BrokenToolPairing;
                                }
                            }
                        }
                        if part
                            .get("functionCall")
                            .or_else(|| part.get("function_call"))
                            .is_some()
                        {
                            return DraftToolHistoryValidation::BrokenToolPairing;
                        }
                    }
                }
            }
            if !pending_calls.is_empty() {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
        }
    }
    if !pending_calls.is_empty() {
        return DraftToolHistoryValidation::BrokenToolPairing;
    }
    if saw_tool {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

fn validate_raw_openai_responses_tool_history(
    body: &Value,
    expanded_from_prev: bool,
    draft_items: &[FlatItem],
) -> DraftToolHistoryValidation {
    let Some(input) = body.get("input").and_then(Value::as_array) else {
        return DraftToolHistoryValidation::CleanNoTools;
    };
    let mut saw_tool = false;
    if expanded_from_prev {
        let draft_result_ids: HashSet<&str> = draft_items
            .iter()
            .filter_map(|item| match &item.block {
                FlatBlock::ToolResult {
                    call_id,
                    output_text,
                    ..
                } if output_text != "[tool_result unavailable]" => Some(call_id.trim()),
                _ => None,
            })
            .collect();
        for item in input {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(item_type, "function_call" | "custom_tool_call") {
                saw_tool = true;
                let Some(id) = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                };
                if is_idless_or_synthetic_gemini_call_id(id) {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                }
            } else if matches!(
                item_type,
                "function_call_output" | "custom_tool_call_output"
            ) {
                saw_tool = true;
                let Some(id) = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                };
                if is_idless_or_synthetic_gemini_call_id(id) {
                    return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                }
                if !draft_result_ids.contains(id) {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
            }
        }
        return if saw_tool {
            DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
        } else {
            DraftToolHistoryValidation::CleanNoTools
        };
    }

    let mut pending_ids: HashSet<String> = HashSet::new();
    let mut in_output_batch = false;
    let mut seen_outputs: HashSet<String> = HashSet::new();
    for item in input {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let item_role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if matches!(item_type, "function_call" | "custom_tool_call") {
            if in_output_batch && !pending_ids.is_empty() {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
            if in_output_batch {
                in_output_batch = false;
                seen_outputs.clear();
            }
            saw_tool = true;
            let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
            };
            if is_idless_or_synthetic_gemini_call_id(id) {
                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
            }
            if !pending_ids.insert(id.to_owned()) {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
        } else if matches!(
            item_type,
            "function_call_output" | "custom_tool_call_output"
        ) {
            in_output_batch = true;
            saw_tool = true;
            let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
            };
            if is_idless_or_synthetic_gemini_call_id(id) {
                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
            }
            if !seen_outputs.insert(id.to_owned()) || !pending_ids.remove(id) {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
        } else if item_type == "reasoning" || item_role == "assistant" {
            if in_output_batch {
                if !pending_ids.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                in_output_batch = false;
                seen_outputs.clear();
            }
        } else if item_role == "system" || item_role == "developer" {
            // Skip system/developer items
        } else {
            if !pending_ids.is_empty() {
                return DraftToolHistoryValidation::BrokenToolPairing;
            }
            in_output_batch = false;
            seen_outputs.clear();
        }
    }
    if !pending_ids.is_empty() {
        return DraftToolHistoryValidation::BrokenToolPairing;
    }
    if saw_tool {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

fn validate_flat_items_tool_history(items: &[FlatItem]) -> DraftToolHistoryValidation {
    let mut saw_tool = false;
    let mut pending_calls: HashMap<&str, &str> = HashMap::new();
    let mut cursor = 0usize;
    while cursor < items.len() {
        let seg_role = items[cursor].role;
        let seg_start = cursor;
        while cursor < items.len() && items[cursor].role == seg_role {
            cursor += 1;
        }
        match seg_role {
            FlatRole::Assistant => {
                if !pending_calls.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
                for item in &items[seg_start..cursor] {
                    match &item.block {
                        FlatBlock::ToolCall { call_id, name, .. } => {
                            saw_tool = true;
                            let cid = call_id.trim();
                            if is_idless_or_synthetic_gemini_call_id(cid) {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            }
                            if name.trim().is_empty()
                                || pending_calls.insert(cid, name.trim()).is_some()
                            {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                        }
                        FlatBlock::ToolResult { .. } => {
                            return DraftToolHistoryValidation::BrokenToolPairing;
                        }
                        _ => {}
                    }
                }
            }
            FlatRole::User => {
                let mut seen_results: HashSet<&str> = HashSet::new();
                for item in &items[seg_start..cursor] {
                    match &item.block {
                        FlatBlock::ToolResult {
                            call_id,
                            tool_name,
                            output_text,
                            ..
                        } => {
                            saw_tool = true;
                            if output_text == "[tool_result unavailable]" {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                            let cid = call_id.trim();
                            if is_idless_or_synthetic_gemini_call_id(cid) {
                                return DraftToolHistoryValidation::ContainsIdlessOrSyntheticToolIds;
                            }
                            if !seen_results.insert(cid) {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            }
                            let Some(expected_name) = pending_calls.remove(cid) else {
                                return DraftToolHistoryValidation::BrokenToolPairing;
                            };
                            if let Some(tname) = tool_name
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                if !gemini_tool_names_match(tname, expected_name) {
                                    return DraftToolHistoryValidation::BrokenToolPairing;
                                }
                            }
                        }
                        FlatBlock::ToolCall { .. } => {
                            return DraftToolHistoryValidation::BrokenToolPairing;
                        }
                        _ => {}
                    }
                }
                if !pending_calls.is_empty() {
                    return DraftToolHistoryValidation::BrokenToolPairing;
                }
            }
        }
    }
    if !pending_calls.is_empty() {
        return DraftToolHistoryValidation::BrokenToolPairing;
    }
    if saw_tool {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

/// Validates both raw inbound JSON (before `gateway-ir` `invariants.rs` repairs
/// missing/orphan tool results!) and post-expansion / post-sanitizer `AttemptDraft`
/// items so reactive 400 retry and branch isolation never mask genuinely broken
/// client tool histories or unresolved `previous_response_id` references.
pub(crate) fn validate_gemini_tool_history_strictly_paired(
    inbound_proto: WireProtocol,
    raw_body: Option<&Value>,
    draft: &AttemptDraft,
) -> DraftToolHistoryValidation {
    if draft
        .passthrough()
        .previous_response_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return DraftToolHistoryValidation::UnresolvedPreviousResponseId;
    }
    let raw_verdict = if let Some(body) = raw_body {
        match inbound_proto {
            WireProtocol::Anthropic => validate_raw_anthropic_tool_history(body),
            WireProtocol::OpenAiChat => validate_raw_openai_chat_tool_history(body),
            WireProtocol::Gemini => validate_raw_gemini_tool_history(body),
            WireProtocol::OpenAiResponses => validate_raw_openai_responses_tool_history(
                body,
                draft.passthrough().responses_prev_expanded,
                draft.items(),
            ),
        }
    } else {
        DraftToolHistoryValidation::CleanNoTools
    };
    if !raw_verdict.is_self_consistent() {
        return raw_verdict;
    }
    let flat_verdict = validate_flat_items_tool_history(draft.items());
    if !flat_verdict.is_self_consistent() {
        return flat_verdict;
    }
    if matches!(
        (raw_verdict, flat_verdict),
        (DraftToolHistoryValidation::StrictlyPairedWithExplicitIds, _)
            | (_, DraftToolHistoryValidation::StrictlyPairedWithExplicitIds)
    ) {
        DraftToolHistoryValidation::StrictlyPairedWithExplicitIds
    } else {
        DraftToolHistoryValidation::CleanNoTools
    }
}

// ============================================================================
// Gemini Conversation Lineage Store (Stateful Branch Isolation & Continuity)
// ============================================================================

pub(super) const GEMINI_CONVERSATION_LINEAGE_TTL: Duration = Duration::from_secs(60 * 60);

pub(super) const GEMINI_CONVERSATION_LINEAGE_MAX: usize = 4_096;

fn canonicalize_json_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonicalize_json_value(val));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json_value).collect()),
        other => other.clone(),
    }
}

fn canonicalize_json_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Ok(canon) = serde_json::to_string(&canonicalize_json_value(&parsed)) {
            return canon;
        }
    }
    trimmed.to_owned()
}

fn hash_len_prefixed(hasher: &mut sha2::Sha256, tag: &str, data: &str) {
    use sha2::Digest;
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((data.len() as u64).to_be_bytes());
    hasher.update(b":");
    hasher.update(data.as_bytes());
    hasher.update(b";");
}

/// Computes a canonical SHA-256 digest over contiguous role-merged non-thinking
/// substantive blocks (`Text`, `ToolCall`, `ToolResult`, `Media`, `InlineToolOp`)
/// so Turn N's settled head digest matches Turn N+1's `items[..=last_assistant_idx]`
/// prefix digest even when clients drop `Thinking` blocks or re-serialize JSON keys.
pub(crate) fn compute_gemini_items_lineage_digest(items: &[FlatItem]) -> Option<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut saw_substantive = false;
    let mut cursor = 0usize;
    while cursor < items.len() {
        let seg_role = items[cursor].role;
        let seg_start = cursor;
        while cursor < items.len() && items[cursor].role == seg_role {
            cursor += 1;
        }
        let mut pending_text = String::new();
        let mut role_emitted = false;
        let ensure_role = |h: &mut sha2::Sha256, emitted: &mut bool, saw: &mut bool| {
            if !*emitted {
                let role_tag = match seg_role {
                    FlatRole::User => "U",
                    FlatRole::Assistant => "A",
                };
                hash_len_prefixed(h, "R", role_tag);
                *emitted = true;
                *saw = true;
            }
        };
        let flush_text =
            |h: &mut sha2::Sha256, buf: &mut String, emitted: &mut bool, saw: &mut bool| {
                if !buf.is_empty() {
                    ensure_role(h, emitted, saw);
                    hash_len_prefixed(h, "T", buf);
                    buf.clear();
                }
            };
        for item in &items[seg_start..cursor] {
            match &item.block {
                FlatBlock::Thinking { .. } => {}
                FlatBlock::Text { text, .. } => {
                    if !text.is_empty() {
                        pending_text.push_str(text);
                    }
                }
                FlatBlock::ToolCall {
                    call_id,
                    name,
                    args_json,
                    ..
                } => {
                    flush_text(
                        &mut hasher,
                        &mut pending_text,
                        &mut role_emitted,
                        &mut saw_substantive,
                    );
                    ensure_role(&mut hasher, &mut role_emitted, &mut saw_substantive);
                    let norm_id = if is_idless_or_synthetic_gemini_call_id(call_id) {
                        ""
                    } else {
                        call_id.trim()
                    };
                    let norm_name =
                        gateway_proto::wire::gemini::strip_gemini_tool_transport_prefixes(
                            name.trim(),
                        );
                    let norm_args = canonicalize_json_str(args_json);
                    hash_len_prefixed(&mut hasher, "TC_ID", norm_id);
                    hash_len_prefixed(&mut hasher, "TC_NM", norm_name);
                    hash_len_prefixed(&mut hasher, "TC_AR", &norm_args);
                }
                FlatBlock::ToolResult {
                    call_id,
                    output_text,
                    is_error,
                    ..
                } => {
                    flush_text(
                        &mut hasher,
                        &mut pending_text,
                        &mut role_emitted,
                        &mut saw_substantive,
                    );
                    ensure_role(&mut hasher, &mut role_emitted, &mut saw_substantive);
                    let norm_id = if is_idless_or_synthetic_gemini_call_id(call_id) {
                        ""
                    } else {
                        call_id.trim()
                    };
                    let norm_out = canonicalize_json_str(output_text);
                    hash_len_prefixed(&mut hasher, "TR_ID", norm_id);
                    hash_len_prefixed(&mut hasher, "TR_ER", if *is_error { "1" } else { "0" });
                    hash_len_prefixed(&mut hasher, "TR_TX", &norm_out);
                }
                FlatBlock::Media(m) => {
                    flush_text(
                        &mut hasher,
                        &mut pending_text,
                        &mut role_emitted,
                        &mut saw_substantive,
                    );
                    ensure_role(&mut hasher, &mut role_emitted, &mut saw_substantive);
                    hash_len_prefixed(&mut hasher, "M_TY", m.media_type.as_str());
                    match &m.source {
                        gateway_ir::MediaSource::Base64 { data } => {
                            hash_len_prefixed(&mut hasher, "M_B64", data);
                        }
                        gateway_ir::MediaSource::Text { data } => {
                            hash_len_prefixed(&mut hasher, "M_TX", data);
                        }
                        gateway_ir::MediaSource::Url { url } => {
                            hash_len_prefixed(&mut hasher, "M_URL", url);
                        }
                        gateway_ir::MediaSource::FileId { file_id } => {
                            hash_len_prefixed(&mut hasher, "M_FID", file_id);
                        }
                    }
                }
                FlatBlock::InlineToolOp(_) => {
                    flush_text(
                        &mut hasher,
                        &mut pending_text,
                        &mut role_emitted,
                        &mut saw_substantive,
                    );
                    ensure_role(&mut hasher, &mut role_emitted, &mut saw_substantive);
                    hash_len_prefixed(&mut hasher, "IOP", "1");
                }
            }
        }
        flush_text(
            &mut hasher,
            &mut pending_text,
            &mut role_emitted,
            &mut saw_substantive,
        );
    }
    saw_substantive.then(|| hex::encode(hasher.finalize()))
}

pub(crate) fn compute_gemini_prefix_through_last_assistant_digest(
    items: &[FlatItem],
) -> Option<String> {
    let last_assistant_idx = items.iter().rposition(|item| {
        item.role == FlatRole::Assistant && !matches!(item.block, FlatBlock::Thinking { .. })
    })?;
    compute_gemini_items_lineage_digest(&items[..=last_assistant_idx])
}

/// Derives a deterministic isolated branch `conversation_id` (`cs_<24hex>`) that
/// satisfies `is_valid_gemini_conversation_id` without resetting shared `base_conv_id`.
pub(crate) fn derive_branched_gemini_conversation_id(
    base_conv_id: &str,
    branch_seed: &str,
    salt: u8,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"vm2_gem_branch_v1\0");
    hasher.update(base_conv_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(branch_seed.as_bytes());
    hasher.update(b"\0");
    hasher.update([salt]);
    let digest = hex::encode(hasher.finalize());
    format!("cs_{}", &digest[..24])
}

/// Derives a deterministic `call_<32hex>` ID scoped to an isolated branch `conversation_id`
/// so cold-seeded trailing tool batches never collide with a suspended sibling conversation's
/// `call_id` ownership table on the same CRAGGemini account.
pub(crate) fn derive_isolated_branch_tool_call_id(
    branch_conv_id: &str,
    orig_call_id: &str,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"vm2_gem_branch_tc_v1\0");
    hasher.update(branch_conv_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(orig_call_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("call_{}", &digest[..32])
}

/// Rewrites ONLY the trailing 1:1-paired `(Assistant ToolCall <-> User ToolResult)` batch
/// onto `branch_conv_id`-scoped `call_<32hex>` IDs without touching `draft.id_map`, so newly
/// emitted `functionCall`s in the branch response keep normal client-ID mapping.
///
/// Strictly fail-open (returns `0` and leaves `draft` untouched) unless the trailing batch
/// forms an exact bijection of unique, non-empty, non-synthetic call IDs.
pub(crate) fn isolate_trailing_branch_tool_call_ids(
    draft: &mut AttemptDraft,
    branch_conv_id: &str,
) -> usize {
    let branch = branch_conv_id.trim();
    if !is_valid_gemini_conversation_id(branch) {
        return 0;
    }
    let items = draft.items();
    let Some(last_assistant_idx) = items
        .iter()
        .rposition(|item| item.role == FlatRole::Assistant)
    else {
        return 0;
    };
    let mut asst_start = last_assistant_idx;
    while asst_start > 0 && items[asst_start - 1].role == FlatRole::Assistant {
        asst_start -= 1;
    }

    let mut call_edits: Vec<(usize, String)> = Vec::new();
    let mut call_set: HashSet<&str> = HashSet::new();
    for (offset, item) in items[asst_start..=last_assistant_idx].iter().enumerate() {
        if let FlatBlock::ToolCall { call_id, .. } = &item.block {
            let cid = call_id.trim();
            if is_idless_or_synthetic_gemini_call_id(cid) || !call_set.insert(cid) {
                return 0;
            }
            call_edits.push((asst_start + offset, cid.to_owned()));
        }
    }
    if call_edits.is_empty() {
        return 0;
    }

    let mut result_edits: Vec<(usize, String)> = Vec::new();
    let mut result_set: HashSet<&str> = HashSet::new();
    for (idx, item) in items.iter().enumerate().skip(last_assistant_idx + 1) {
        if let FlatBlock::ToolResult { call_id, .. } = &item.block {
            let cid = call_id.trim();
            if is_idless_or_synthetic_gemini_call_id(cid) || !result_set.insert(cid) {
                return 0;
            }
            result_edits.push((idx, cid.to_owned()));
        }
    }
    if call_edits.len() != result_edits.len() || call_set != result_set {
        return 0;
    }

    let isolated_count = call_edits.len();
    let items_mut = draft.items_mut();
    for (idx, orig) in call_edits.into_iter().chain(result_edits) {
        let isolated = derive_isolated_branch_tool_call_id(branch, &orig);
        match &mut items_mut[idx].block {
            FlatBlock::ToolCall { call_id, .. } | FlatBlock::ToolResult { call_id, .. } => {
                *call_id = isolated;
            }
            _ => {}
        }
    }
    isolated_count
}

pub(super) const GEMINI_LINEAGE_INFLIGHT_SAFETY_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug)]
pub(crate) struct GeminiLineageInflightGuard {
    inner: Arc<Mutex<GeminiConversationLineageInner>>,
    key: Option<(CompactString, String)>,
    seq: u64,
}

impl Drop for GeminiLineageInflightGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(leases) = guard.inflight_by_conv.get_mut(&key) {
                leases.retain(|&(s, _)| s != self.seq);
                if leases.is_empty() {
                    guard.inflight_by_conv.remove(&key);
                }
            }
        }
    }
}

pub(crate) struct GeminiLineageResolution {
    pub(crate) routed_conv_id: String,
    pub(crate) branched: bool,
    pub(crate) fresh_branch: bool,
    pub(crate) inflight_guard: Option<GeminiLineageInflightGuard>,
}

#[derive(Clone, Debug)]
struct StoredConvHead {
    base_conv_id: String,
    head_digest: Option<String>,
    pending_tool_calls: Vec<GeminiObservedToolCall>,
    conflicted: bool,
    updated_at: Instant,
    seq: u64,
}

#[derive(Clone, Debug)]
struct StoredPrefixRoute {
    active_conv_id: String,
    updated_at: Instant,
    seq: u64,
}

#[derive(Debug, Default)]
struct GeminiConversationLineageInner {
    next_seq: u64,
    head_by_conv: HashMap<(CompactString, String), StoredConvHead>,
    head_order: VecDeque<((CompactString, String), u64)>,
    route_by_prefix: HashMap<(CompactString, String, String), StoredPrefixRoute>,
    route_order: VecDeque<((CompactString, String, String), u64)>,
    inflight_by_conv: HashMap<(CompactString, String), Vec<(u64, Instant)>>,
}

impl GeminiConversationLineageInner {
    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn is_conv_inflight(&mut self, key: &(CompactString, String), now: Instant) -> bool {
        let Some(leases) = self.inflight_by_conv.get_mut(key) else {
            return false;
        };
        leases.retain(|&(_, started_at)| {
            now.duration_since(started_at) <= GEMINI_LINEAGE_INFLIGHT_SAFETY_TTL
        });
        if leases.is_empty() {
            self.inflight_by_conv.remove(key);
            false
        } else {
            true
        }
    }

    fn prune_heads(&mut self, now: Instant) {
        while let Some((key, seq)) = self.head_order.front() {
            match self.head_by_conv.get(key) {
                None => {
                    self.head_order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    self.head_order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.updated_at) > GEMINI_CONVERSATION_LINEAGE_TTL
                        || self.head_by_conv.len() > GEMINI_CONVERSATION_LINEAGE_MAX =>
                {
                    let (k, _) = self.head_order.pop_front().unwrap();
                    self.head_by_conv.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    fn prune_routes(&mut self, now: Instant) {
        while let Some((key, seq)) = self.route_order.front() {
            match self.route_by_prefix.get(key) {
                None => {
                    self.route_order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    self.route_order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.updated_at) > GEMINI_CONVERSATION_LINEAGE_TTL
                        || self.route_by_prefix.len() > GEMINI_CONVERSATION_LINEAGE_MAX =>
                {
                    let (k, _) = self.route_order.pop_front().unwrap();
                    self.route_by_prefix.remove(&k);
                }
                Some(_) => break,
            }
        }
    }

    fn upsert_head(
        &mut self,
        key: (CompactString, String),
        mut entry: StoredConvHead,
        now: Instant,
    ) {
        let seq = self.bump_seq();
        entry.updated_at = now;
        entry.seq = seq;
        self.head_by_conv.insert(key.clone(), entry);
        self.head_order.push_back((key, seq));
        self.prune_heads(now);
    }

    fn upsert_route(
        &mut self,
        key: (CompactString, String, String),
        active_conv_id: String,
        now: Instant,
    ) {
        let seq = self.bump_seq();
        self.route_by_prefix.insert(
            key.clone(),
            StoredPrefixRoute {
                active_conv_id,
                updated_at: now,
                seq,
            },
        );
        self.route_order.push_back((key, seq));
        self.prune_routes(now);
    }
}

fn reserve_inflight_locked(
    inner_arc: &Arc<Mutex<GeminiConversationLineageInner>>,
    guard: &mut GeminiConversationLineageInner,
    key: (CompactString, String),
    now: Instant,
) -> GeminiLineageInflightGuard {
    let seq = guard.bump_seq();
    guard
        .inflight_by_conv
        .entry(key.clone())
        .or_default()
        .push((seq, now));
    GeminiLineageInflightGuard {
        inner: Arc::clone(inner_arc),
        key: Some(key),
        seq,
    }
}

#[allow(clippy::too_many_arguments)]
fn allocate_unique_branch_conv_id(
    inner: &Arc<Mutex<GeminiConversationLineageInner>>,
    guard: &mut GeminiConversationLineageInner,
    acct: &CompactString,
    base: &str,
    full_digest: &str,
    salt: u8,
    avoid: Option<&str>,
    now: Instant,
) -> GeminiLineageResolution {
    for _ in 0..64 {
        let unique_seed = format!("{full_digest}:seq{}", guard.bump_seq());
        let cand = derive_branched_gemini_conversation_id(base, &unique_seed, salt);
        if avoid == Some(cand.as_str()) {
            continue;
        }
        let cand_key = (acct.clone(), cand.clone());
        if !guard.is_conv_inflight(&cand_key, now) && !guard.head_by_conv.contains_key(&cand_key) {
            let lease = reserve_inflight_locked(inner, guard, cand_key, now);
            return GeminiLineageResolution {
                routed_conv_id: cand,
                branched: true,
                fresh_branch: true,
                inflight_guard: Some(lease),
            };
        }
    }
    for _ in 0..16 {
        let cand = format!("cs_{}", &uuid::Uuid::new_v4().simple().to_string()[..24]);
        if avoid == Some(cand.as_str()) {
            continue;
        }
        let cand_key = (acct.clone(), cand.clone());
        if !guard.is_conv_inflight(&cand_key, now) && !guard.head_by_conv.contains_key(&cand_key) {
            let lease = reserve_inflight_locked(inner, guard, cand_key, now);
            return GeminiLineageResolution {
                routed_conv_id: cand,
                branched: true,
                fresh_branch: true,
                inflight_guard: Some(lease),
            };
        }
    }
    let sweep_limit = guard
        .head_by_conv
        .len()
        .saturating_add(guard.inflight_by_conv.len())
        .saturating_add(2);
    let raw_uuid = *uuid::Uuid::new_v4().as_bytes();
    let rand_suffix = u32::from_be_bytes([raw_uuid[0], raw_uuid[1], raw_uuid[2], raw_uuid[3]]);
    for _ in 0..sweep_limit {
        let cand = format!("cs_{:016x}{:08x}", guard.bump_seq(), rand_suffix);
        if avoid == Some(cand.as_str()) {
            continue;
        }
        let cand_key = (acct.clone(), cand.clone());
        if !guard.is_conv_inflight(&cand_key, now) && !guard.head_by_conv.contains_key(&cand_key) {
            let lease = reserve_inflight_locked(inner, guard, cand_key, now);
            return GeminiLineageResolution {
                routed_conv_id: cand,
                branched: true,
                fresh_branch: true,
                inflight_guard: Some(lease),
            };
        }
    }
    unreachable!(
        "pigeonhole sweep over head_by_conv + inflight_by_conv + 2 strictly distinct seq IDs must yield a free non-avoid candidate"
    )
}

#[derive(Default)]
pub struct GeminiConversationLineageStore {
    inner: Arc<Mutex<GeminiConversationLineageInner>>,
}

impl GeminiConversationLineageStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reserve_conv_inflight(
        &self,
        account_id: &str,
        conv_id: &str,
    ) -> Option<GeminiLineageInflightGuard> {
        let acct = CompactString::new(account_id.trim());
        let cid = conv_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(cid) {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let now = Instant::now();
        Some(reserve_inflight_locked(
            &self.inner,
            &mut guard,
            (acct, cid.to_owned()),
            now,
        ))
    }

    pub(crate) fn lookup_prefix_route_conv_id(
        &self,
        account_id: &str,
        base_conv_id: &str,
        shared_items: &[FlatItem],
    ) -> Option<String> {
        let acct = CompactString::new(account_id.trim());
        let base = base_conv_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(base) {
            return None;
        }
        let prefix_digest = compute_gemini_prefix_through_last_assistant_digest(shared_items)?;
        let mut guard = self.inner.lock().ok()?;
        let now = Instant::now();
        guard.prune_heads(now);
        guard.prune_routes(now);
        let route_key = (acct.clone(), base.to_owned(), prefix_digest);
        let active_conv_id = guard
            .route_by_prefix
            .get(&route_key)
            .map(|r| r.active_conv_id.clone())?;
        if guard
            .head_by_conv
            .get(&(acct, active_conv_id.clone()))
            .is_some_and(|h| h.conflicted)
        {
            return None;
        }
        Some(active_conv_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_conversation_id(
        &self,
        account_id: &str,
        base_conv_id: &str,
        shared_items: &[FlatItem],
        draft_self_consistent: bool,
        base_has_unmatched_pending_tools: bool,
        continuation_call_ids: &[String],
        trailing_tool_result_count: usize,
        force_branch_salt: Option<u8>,
        avoid_conv_id: Option<&str>,
    ) -> GeminiLineageResolution {
        let avoid = avoid_conv_id.map(str::trim).filter(|s| !s.is_empty());
        let head_pending_compatible = |h: &StoredConvHead| -> bool {
            if h.pending_tool_calls.is_empty() {
                return trailing_tool_result_count == 0;
            }
            if trailing_tool_result_count != h.pending_tool_calls.len() {
                return false;
            }
            if continuation_call_ids.is_empty() {
                return true;
            }
            if continuation_call_ids.len() != h.pending_tool_calls.len() {
                return false;
            }
            let mut used = vec![false; h.pending_tool_calls.len()];
            for raw_cid in continuation_call_ids {
                let cid = raw_cid.trim();
                if cid.is_empty() {
                    return false;
                }
                let Some(pos) = h
                    .pending_tool_calls
                    .iter()
                    .enumerate()
                    .position(|(idx, tc)| {
                        !used[idx]
                            && (tc.call_id.trim() == cid
                                || tc.raw_call_id.as_deref().map(str::trim) == Some(cid))
                    })
                else {
                    return false;
                };
                used[pos] = true;
            }
            true
        };
        let acct = CompactString::new(account_id.trim());
        let base = base_conv_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(base) {
            return GeminiLineageResolution {
                routed_conv_id: base.to_owned(),
                branched: false,
                fresh_branch: false,
                inflight_guard: None,
            };
        }
        let prefix_digest = compute_gemini_prefix_through_last_assistant_digest(shared_items);
        let full_digest = compute_gemini_items_lineage_digest(shared_items).unwrap_or_default();

        let Ok(mut guard) = self.inner.lock() else {
            return GeminiLineageResolution {
                routed_conv_id: base.to_owned(),
                branched: false,
                fresh_branch: false,
                inflight_guard: None,
            };
        };
        let now = Instant::now();
        guard.prune_heads(now);
        guard.prune_routes(now);

        if let Some(salt) = force_branch_salt {
            for s in salt..=salt.saturating_add(32) {
                let cand = derive_branched_gemini_conversation_id(base, &full_digest, s);
                if avoid == Some(cand.as_str()) {
                    continue;
                }
                let cand_key = (acct.clone(), cand.clone());
                let inflight = guard.is_conv_inflight(&cand_key, now);
                let is_fresh = !guard.head_by_conv.contains_key(&cand_key);
                let usable = !inflight
                    && match guard.head_by_conv.get(&cand_key) {
                        None => true,
                        Some(h) => {
                            !h.conflicted
                                && prefix_digest.is_some()
                                && h.head_digest.as_deref() == prefix_digest.as_deref()
                                && head_pending_compatible(h)
                        }
                    };
                if usable {
                    let lease = reserve_inflight_locked(&self.inner, &mut guard, cand_key, now);
                    return GeminiLineageResolution {
                        routed_conv_id: cand,
                        branched: true,
                        fresh_branch: is_fresh,
                        inflight_guard: Some(lease),
                    };
                }
            }
            return allocate_unique_branch_conv_id(
                &self.inner,
                &mut guard,
                &acct,
                base,
                &full_digest,
                salt,
                avoid,
                now,
            );
        }

        if let Some(ref pd) = prefix_digest {
            let route_key = (acct.clone(), base.to_owned(), pd.clone());
            if let Some(route) = guard.route_by_prefix.get(&route_key).cloned() {
                if avoid != Some(route.active_conv_id.as_str()) {
                    let head_key = (acct.clone(), route.active_conv_id.clone());
                    let inflight = guard.is_conv_inflight(&head_key, now);
                    let head_ok = !inflight
                        && guard.head_by_conv.get(&head_key).is_some_and(|h| {
                            !h.conflicted
                                && h.head_digest.as_deref() == Some(pd.as_str())
                                && head_pending_compatible(h)
                                && (route.active_conv_id != base
                                    || !base_has_unmatched_pending_tools)
                        });
                    if head_ok {
                        if let Some(existing_head) = guard.head_by_conv.get(&head_key).cloned() {
                            guard.upsert_head(head_key.clone(), existing_head, now);
                        }
                        let branched = route.active_conv_id != base;
                        guard.upsert_route(route_key, route.active_conv_id.clone(), now);
                        let lease = reserve_inflight_locked(&self.inner, &mut guard, head_key, now);
                        return GeminiLineageResolution {
                            routed_conv_id: route.active_conv_id,
                            branched,
                            fresh_branch: false,
                            inflight_guard: Some(lease),
                        };
                    }
                }
            }
        }

        let base_key = (acct.clone(), base.to_owned());
        let base_inflight = guard.is_conv_inflight(&base_key, now);
        let base_occupied_or_conflicted = base_has_unmatched_pending_tools
            || base_inflight
            || avoid == Some(base)
            || guard
                .head_by_conv
                .get(&base_key)
                .is_some_and(|h| h.conflicted || h.head_digest.is_some());

        if !base_occupied_or_conflicted {
            let lease = reserve_inflight_locked(&self.inner, &mut guard, base_key, now);
            return GeminiLineageResolution {
                routed_conv_id: base.to_owned(),
                branched: false,
                fresh_branch: false,
                inflight_guard: Some(lease),
            };
        }

        if !draft_self_consistent {
            return GeminiLineageResolution {
                routed_conv_id: base.to_owned(),
                branched: false,
                fresh_branch: false,
                inflight_guard: None,
            };
        }

        for s in 0..=32u8 {
            let cand = derive_branched_gemini_conversation_id(base, &full_digest, s);
            if avoid == Some(cand.as_str()) {
                continue;
            }
            let cand_key = (acct.clone(), cand.clone());
            let inflight = guard.is_conv_inflight(&cand_key, now);
            let is_fresh = !guard.head_by_conv.contains_key(&cand_key);
            let usable = !inflight
                && match guard.head_by_conv.get(&cand_key) {
                    None => true,
                    Some(h) => {
                        !h.conflicted
                            && prefix_digest.is_some()
                            && h.head_digest.as_deref() == prefix_digest.as_deref()
                            && head_pending_compatible(h)
                    }
                };
            if usable {
                let lease = reserve_inflight_locked(&self.inner, &mut guard, cand_key, now);
                return GeminiLineageResolution {
                    routed_conv_id: cand,
                    branched: true,
                    fresh_branch: is_fresh,
                    inflight_guard: Some(lease),
                };
            }
        }

        allocate_unique_branch_conv_id(
            &self.inner,
            &mut guard,
            &acct,
            base,
            &full_digest,
            0,
            avoid,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_settled_turn(
        &self,
        account_id: &str,
        base_conv_id: &str,
        active_conv_id: &str,
        base_items: &[FlatItem],
        response_blocks: &[FlatBlock],
        observed_tool_calls: &[GeminiObservedToolCall],
        awaiting_tool_results: bool,
    ) {
        let acct = CompactString::new(account_id.trim());
        let base = base_conv_id.trim();
        let active = active_conv_id.trim();
        if acct.is_empty()
            || !is_valid_gemini_conversation_id(base)
            || !is_valid_gemini_conversation_id(active)
        {
            return;
        }
        let mut full_items = base_items.to_vec();
        append_collected_blocks_to_items(&mut full_items, response_blocks);
        let Some(head_digest) = compute_gemini_items_lineage_digest(&full_items) else {
            return;
        };
        let pending_tool_calls: Vec<GeminiObservedToolCall> = if awaiting_tool_results {
            observed_tool_calls.to_vec()
        } else {
            Vec::new()
        };
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        guard.upsert_head(
            (acct.clone(), active.to_owned()),
            StoredConvHead {
                base_conv_id: base.to_owned(),
                head_digest: Some(head_digest.clone()),
                pending_tool_calls,
                conflicted: false,
                updated_at: now,
                seq: 0,
            },
            now,
        );
        guard.upsert_route((acct, base.to_owned(), head_digest), active.to_owned(), now);
    }

    pub(crate) fn mark_conv_conflicted(
        &self,
        account_id: &str,
        base_conv_id: &str,
        conflicted_conv_id: &str,
    ) {
        let acct = CompactString::new(account_id.trim());
        let base = base_conv_id.trim();
        let conflicted = conflicted_conv_id.trim();
        if acct.is_empty() || !is_valid_gemini_conversation_id(conflicted) {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        let key = (acct, conflicted.to_owned());
        let prev = guard.head_by_conv.get(&key).cloned();
        guard.upsert_head(
            key,
            StoredConvHead {
                base_conv_id: prev
                    .as_ref()
                    .map(|p| p.base_conv_id.clone())
                    .unwrap_or_else(|| base.to_owned()),
                head_digest: prev.and_then(|p| p.head_digest),
                pending_tool_calls: Vec::new(),
                conflicted: true,
                updated_at: now,
                seq: 0,
            },
            now,
        );
    }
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
pub(super) fn evaluate_gemini_tool_continuation(
    store: &GeminiToolContinuationStore,
    target_channel: TargetChannel,
    is_gemini_compact: bool,
    account_id: &str,
    request_id: &str,
    session_id: Option<&str>,
    outbound_conversation_id: Option<&str>,
    attempt_continuation_binding: Option<&GeminiToolContinuationEntry>,
    continuation_call_ids: &[String],
    trailing_tool_result_count: usize,
    has_trailing_tool_results: bool,
    provider_meta: Option<&GeminiProviderResultMeta>,
    observed_tool_calls: &[GeminiObservedToolCall],
    usage: &FlatUsage,
) -> GeminiToolContinuationPlan {
    if target_channel != TargetChannel::GeminiCrag || is_gemini_compact {
        return GeminiToolContinuationPlan {
            action: GeminiTurnLogAction::Normal,
            store_update: GeminiToolContinuationStoreUpdate::Noop,
        };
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
                reported_conv_id
                    .and_then(|cid| store.resolve_by_conv_id(cid))
                    .filter(|b| {
                        b.account_id.as_str() == account_id
                            && continuation_binding_matches_inbound(
                                b,
                                continuation_call_ids,
                                trailing_tool_result_count,
                            )
                    })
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

    let collect_clear_convs = || {
        let mut conv_ids: Vec<String> = Vec::with_capacity(2);
        if let Some(c) = reported_conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            conv_ids.push(c.to_owned());
        }
        if let Some(c) = outbound_conversation_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !conv_ids.iter().any(|existing| existing == c) {
                conv_ids.push(c.to_owned());
            }
        }
        conv_ids
    };

    let store_update = if awaiting_tool_results && !observed_tool_calls.is_empty() {
        if let Some(conv_id) = reported_conv_id {
            let effective_sid = session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    effective_binding
                        .as_ref()
                        .and_then(|b| b.session_id.as_deref())
                });
            GeminiToolContinuationStoreUpdate::Record {
                account_id: account_id.to_owned(),
                conversation_id: conv_id.to_owned(),
                session_id: effective_sid.map(ToOwned::to_owned),
                parent_request_id: effective_parent_request_id.to_owned(),
                tool_calls: observed_tool_calls.to_vec(),
                consumed_call_ids: continuation_call_ids.to_vec(),
            }
        } else {
            GeminiToolContinuationStoreUpdate::Clear {
                conversation_ids: collect_clear_convs(),
                consumed_call_ids: continuation_call_ids.to_vec(),
            }
        }
    } else {
        GeminiToolContinuationStoreUpdate::Clear {
            conversation_ids: collect_clear_convs(),
            consumed_call_ids: continuation_call_ids.to_vec(),
        }
    };

    let action = if !is_local_tool_drain {
        GeminiTurnLogAction::Normal
    } else if effective_parent_request_id.is_empty() {
        GeminiTurnLogAction::SkipLog
    } else {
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
    };

    GeminiToolContinuationPlan {
        action,
        store_update,
    }
}

pub(super) fn commit_gemini_tool_continuation(
    store: &GeminiToolContinuationStore,
    update: GeminiToolContinuationStoreUpdate,
) {
    match update {
        GeminiToolContinuationStoreUpdate::Noop => {}
        GeminiToolContinuationStoreUpdate::Record {
            account_id,
            conversation_id,
            session_id,
            parent_request_id,
            tool_calls,
            consumed_call_ids,
        } => {
            store.record(
                &account_id,
                &conversation_id,
                session_id.as_deref(),
                &parent_request_id,
                &tool_calls,
                &consumed_call_ids,
            );
        }
        GeminiToolContinuationStoreUpdate::Clear {
            conversation_ids,
            consumed_call_ids,
        } => {
            let conv_refs: Vec<&str> = conversation_ids.iter().map(String::as_str).collect();
            store.clear(&conv_refs, &consumed_call_ids);
        }
    }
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
    trailing_tool_result_count: usize,
    has_trailing_tool_results: bool,
    provider_meta: Option<&GeminiProviderResultMeta>,
    observed_tool_calls: &[GeminiObservedToolCall],
    usage: &FlatUsage,
) -> GeminiTurnLogAction {
    let plan = evaluate_gemini_tool_continuation(
        store,
        target_channel,
        is_gemini_compact,
        account_id,
        request_id,
        session_id,
        outbound_conversation_id,
        attempt_continuation_binding,
        continuation_call_ids,
        trailing_tool_result_count,
        has_trailing_tool_results,
        provider_meta,
        observed_tool_calls,
        usage,
    );
    commit_gemini_tool_continuation(store, plan.store_update);
    plan.action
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

const GEMINI_SYSTEM_PREFIX_AFFINITY_TTL: Duration = Duration::from_secs(30 * 60);
const GEMINI_SYSTEM_PREFIX_AFFINITY_MAX: usize = 4096;

#[derive(Clone, Debug)]
struct GeminiSystemPrefixEntry {
    session_id: CompactString,
    updated_at: Instant,
    seq: u64,
}

#[derive(Default)]
struct GeminiSystemPrefixAffinityInner {
    entries: HashMap<(CompactString, CompactString, CompactString), GeminiSystemPrefixEntry>,
    order: VecDeque<((CompactString, CompactString, CompactString), u64)>,
    next_seq: u64,
}

impl GeminiSystemPrefixAffinityInner {
    fn prune(&mut self, now: Instant, ttl: Duration, max_entries: usize) {
        while let Some((key, seq)) = self.order.front() {
            match self.entries.get(key) {
                None => {
                    self.order.pop_front();
                }
                Some(stored) if stored.seq != *seq => {
                    self.order.pop_front();
                }
                Some(stored)
                    if now.duration_since(stored.updated_at) > ttl
                        || self.entries.len() > max_entries =>
                {
                    let (k, _) = self.order.pop_front().unwrap();
                    self.entries.remove(&k);
                }
                Some(_) => break,
            }
        }
    }
}

/// Bounded in-memory affinity ledger mapping `(api_key_id, canonical_model, system_prefix_fp)`
/// to the most recently committed Gemini scheduler `session_id`.
///
/// Used as a secondary `legacy_session_id` sticky hint for rolling-window or varied-first-user
/// Gemini traffic that shares a long static `systemInstruction` (>= 2048 chars) without an
/// explicit caller session ID. Keeping distinct primary `session_id`s preserves concurrent
/// `SessionGate` parallelism while steering requests onto the warm Gemini account.
pub struct GeminiSystemPrefixAffinityStore {
    inner: Mutex<GeminiSystemPrefixAffinityInner>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for GeminiSystemPrefixAffinityStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GeminiSystemPrefixAffinityStore {
    pub fn new() -> Self {
        Self::with_limits(
            GEMINI_SYSTEM_PREFIX_AFFINITY_TTL,
            GEMINI_SYSTEM_PREFIX_AFFINITY_MAX,
        )
    }

    pub(crate) fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(GeminiSystemPrefixAffinityInner::default()),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn lookup(
        &self,
        api_key_id: &str,
        canonical_model: &str,
        system_prefix_fp: &str,
    ) -> Option<CompactString> {
        let key_id = api_key_id.trim();
        let model = canonical_model.trim();
        let fp = system_prefix_fp.trim();
        if key_id.is_empty() || model.is_empty() || fp.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().ok()?;
        let now = Instant::now();
        guard.prune(now, self.ttl, self.max_entries);
        let lookup_key = (
            CompactString::new(key_id),
            CompactString::new(model),
            CompactString::new(fp),
        );
        guard.entries.get(&lookup_key).and_then(|entry| {
            (now.duration_since(entry.updated_at) <= self.ttl).then(|| entry.session_id.clone())
        })
    }

    pub(crate) fn record(
        &self,
        api_key_id: &str,
        canonical_model: &str,
        system_prefix_fp: &str,
        session_id: &str,
    ) {
        let key_id = api_key_id.trim();
        let model = canonical_model.trim();
        let fp = system_prefix_fp.trim();
        let sid = session_id.trim();
        if key_id.is_empty() || model.is_empty() || fp.is_empty() || sid.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let seq = guard.next_seq;
        let key = (
            CompactString::new(key_id),
            CompactString::new(model),
            CompactString::new(fp),
        );
        guard.entries.insert(
            key.clone(),
            GeminiSystemPrefixEntry {
                session_id: CompactString::new(sid),
                updated_at: now,
                seq,
            },
        );
        guard.order.push_back((key, seq));
        guard.prune(now, self.ttl, self.max_entries);
    }
}

const NON_RESUMABLE_TOOL_ID_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_NON_RESUMABLE_TOOL_IDS: usize = 16_384;
const MAX_NON_RESUMABLE_TOOL_IDS_PER_TURN: usize = 64;
const TOOL_CONTINUATION_BREAKER_WINDOW: Duration = Duration::from_secs(5 * 60);
const TOOL_CONTINUATION_BREAKER_STRIKE_THRESHOLD: u32 = 2;
const MAX_TOOL_CONTINUATION_BREAKER_SESSIONS: usize = 4_096;

/// Why a client tool-continuation request (`messages` ending in `tool_result`) was short-circuited
/// locally before reaching CRAG / Anthropic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolContinuationBlockReason {
    NonResumableToolId { tool_use_id: String },
    SessionCircuitOpen { retry_after_sec: u64 },
}

#[derive(Clone, Debug)]
struct SessionContinuationStrike {
    strikes: u32,
    first_strike_at: Instant,
    blocked_until: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct BlockedToolId {
    stored_at: Instant,
    remaining_grace: u8,
}

#[derive(Debug)]
struct NonResumableToolContinuationState {
    blocked_tool_ids: HashMap<String, BlockedToolId>,
    tool_id_order: VecDeque<String>,
    session_strikes: HashMap<String, SessionContinuationStrike>,
    session_order: VecDeque<String>,
    tool_id_ttl: Duration,
    max_tool_ids: usize,
    breaker_window: Duration,
    max_sessions: usize,
}

impl Default for NonResumableToolContinuationState {
    fn default() -> Self {
        Self {
            blocked_tool_ids: HashMap::new(),
            tool_id_order: VecDeque::new(),
            session_strikes: HashMap::new(),
            session_order: VecDeque::new(),
            tool_id_ttl: NON_RESUMABLE_TOOL_ID_TTL,
            max_tool_ids: MAX_NON_RESUMABLE_TOOL_IDS,
            breaker_window: TOOL_CONTINUATION_BREAKER_WINDOW,
            max_sessions: MAX_TOOL_CONTINUATION_BREAKER_SESSIONS,
        }
    }
}

/// True when a `tool_use_id` carries enough random entropy (e.g. Anthropic `toolu_01...`,
/// OpenAI `call_<random24>`, UUIDs) that it will not collide across unrelated users sharing
/// the same relay API key. Short or sequential IDs (`call_1`, `toolu_1`, `tool_call_0001`)
/// return `false` and are therefore scoped to `(api_key_id, session_scope)`.
fn is_high_entropy_tool_id(id: &str) -> bool {
    if id.len() < 16 {
        return false;
    }
    let tail = id.rsplit_once('_').map_or(id, |(_, t)| t);
    if tail.len() < 10 || tail.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut seen = [false; 128];
    let mut distinct = 0u8;
    for b in tail.bytes() {
        if b.is_ascii() && !seen[b as usize] {
            seen[b as usize] = true;
            distinct = distinct.saturating_add(1);
            if distinct >= 6 {
                return true;
            }
        }
    }
    false
}

fn scoped_tool_id_key(
    api_key_id: &str,
    session_scope: Option<&str>,
    raw_id: &str,
) -> Option<String> {
    let id = raw_id.trim();
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    let key = api_key_id.trim();
    let tenant = if key.is_empty() { "anon" } else { key };
    if is_high_entropy_tool_id(id) {
        return Some(format!("{tenant}\0{id}"));
    }
    // Short / deterministic IDs (`call_1`, `toolu_1`) MUST be bound to a session scope so
    // unrelated users sharing a multi-user relay API key never block each other's tool calls.
    let scope = session_scope.map(str::trim).filter(|s| !s.is_empty())?;
    Some(format!("{tenant}\0s:{scope}\0{id}"))
}

impl NonResumableToolContinuationState {
    fn prune_expired(&mut self, now: Instant) {
        while let Some(front) = self.tool_id_order.front() {
            match self.blocked_tool_ids.get(front) {
                None => {
                    self.tool_id_order.pop_front();
                }
                Some(entry) if now.duration_since(entry.stored_at) > self.tool_id_ttl => {
                    if let Some(oldest) = self.tool_id_order.pop_front() {
                        self.blocked_tool_ids.remove(&oldest);
                    }
                }
                Some(_) => break,
            }
        }
        while let Some(front) = self.session_order.front() {
            match self.session_strikes.get(front) {
                None => {
                    self.session_order.pop_front();
                }
                Some(entry) => {
                    let window_expired =
                        now.duration_since(entry.first_strike_at) > self.breaker_window;
                    let block_expired = entry.blocked_until.is_none_or(|until| now >= until);
                    if window_expired && block_expired {
                        if let Some(oldest) = self.session_order.pop_front() {
                            self.session_strikes.remove(&oldest);
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    fn insert_tool_id(
        &mut self,
        api_key_id: &str,
        session_scope: Option<&str>,
        raw_id: &str,
        remaining_grace: u8,
        now: Instant,
    ) {
        let entry = BlockedToolId {
            stored_at: now,
            remaining_grace,
        };
        let Some(scoped_key) = scoped_tool_id_key(api_key_id, session_scope, raw_id) else {
            return;
        };
        if let Some(existing) = self.blocked_tool_ids.get_mut(&scoped_key) {
            *existing = entry;
            return;
        }
        while self.blocked_tool_ids.len() >= self.max_tool_ids {
            let Some(oldest) = self.tool_id_order.pop_front() else {
                break;
            };
            self.blocked_tool_ids.remove(&oldest);
        }
        self.tool_id_order.push_back(scoped_key.clone());
        self.blocked_tool_ids.insert(scoped_key, entry);
    }
}

/// Bounded in-memory circuit-breaker stopping client tool-continuation retry loops after an
/// upstream Claude refusal or a `"provider stop did not authorize tool continuation"`
/// HTTP 400 (Cloudify audit: 16/16 occurrences hit confirmed banned accounts).
#[derive(Debug, Default)]
pub struct NonResumableToolContinuationStore {
    inner: parking_lot::Mutex<NonResumableToolContinuationState>,
}

impl NonResumableToolContinuationStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn with_limits(
        tool_id_ttl: Duration,
        max_tool_ids: usize,
        breaker_window: Duration,
        max_sessions: usize,
    ) -> Self {
        Self {
            inner: parking_lot::Mutex::new(NonResumableToolContinuationState {
                tool_id_ttl,
                max_tool_ids: max_tool_ids.max(1),
                breaker_window,
                max_sessions: max_sessions.max(1),
                ..NonResumableToolContinuationState::default()
            }),
        }
    }

    /// Proactively records `tool_use` IDs emitted by a refused Claude turn.
    /// High-entropy IDs are scoped to `api_key_id`; short/deterministic IDs (`call_1`, `toolu_1`)
    /// are scoped to `(api_key_id, session_scope)` so shared multi-user relay API keys never
    /// collide across users.
    pub fn record_non_resumable_tool_ids<I, S>(
        &self,
        api_key_id: &str,
        session_scope: Option<&str>,
        remaining_grace: u8,
        tool_ids: I,
    ) where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut iter = tool_ids
            .into_iter()
            .take(MAX_NON_RESUMABLE_TOOL_IDS_PER_TURN)
            .peekable();
        if iter.peek().is_none() {
            return;
        }
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.prune_expired(now);
        for id in iter {
            state.insert_tool_id(api_key_id, session_scope, id.as_ref(), remaining_grace, now);
        }
    }

    /// Reactively records a `"provider stop did not authorize tool continuation"` HTTP 400:
    /// immediately blocks all trailing `tool_use_id`s from this request (scoped to `api_key_id`,
    /// plus `session_scope` for short/deterministic IDs) and tracks per-session strikes (opening
    /// a 5-minute session tool-continuation circuit breaker on the 2nd strike). Returns `true`
    /// when the session-level breaker is now open.
    pub fn record_unauthorized_continuation_400(
        &self,
        api_key_id: &str,
        session_scope: Option<&str>,
        trailing_tool_ids: &[String],
    ) -> bool {
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.prune_expired(now);
        for id in trailing_tool_ids
            .iter()
            .take(MAX_NON_RESUMABLE_TOOL_IDS_PER_TURN)
        {
            state.insert_tool_id(api_key_id, session_scope, id, 0, now);
        }
        let Some(scope) = session_scope.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let breaker_window = state.breaker_window;
        if let Some(entry) = state.session_strikes.get_mut(scope) {
            if now.duration_since(entry.first_strike_at) > breaker_window
                && entry.blocked_until.is_none_or(|u| now >= u)
            {
                entry.strikes = 1;
                entry.first_strike_at = now;
                entry.blocked_until = None;
            } else {
                entry.strikes = entry.strikes.saturating_add(1);
                if entry.strikes >= TOOL_CONTINUATION_BREAKER_STRIKE_THRESHOLD {
                    entry.blocked_until = Some(now + breaker_window);
                }
            }
            return entry.blocked_until.is_some_and(|u| u > now);
        }
        while state.session_strikes.len() >= state.max_sessions {
            let Some(oldest) = state.session_order.pop_front() else {
                break;
            };
            state.session_strikes.remove(&oldest);
        }
        let entry = SessionContinuationStrike {
            strikes: 1,
            first_strike_at: now,
            blocked_until: None,
        };
        state.session_order.push_back(scope.to_owned());
        state.session_strikes.insert(scope.to_owned(), entry);
        false
    }

    /// Checks whether an inbound Claude tool-continuation request (`has_trailing_tool_results`)
    /// must be rejected locally before reaching CRAG / Anthropic. Letting a request through uses
    /// up one grace of every recorded ID it carries, under the same lock.
    pub fn check_blocked(
        &self,
        api_key_id: &str,
        session_scope: Option<&str>,
        trailing_tool_ids: &[String],
    ) -> Option<ToolContinuationBlockReason> {
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.prune_expired(now);
        let mut recoverable_keys = Vec::new();
        for id in trailing_tool_ids {
            let trimmed = id.trim();
            if let Some(scoped_key) = scoped_tool_id_key(api_key_id, session_scope, trimmed)
                && let Some(entry) = state.blocked_tool_ids.get(&scoped_key)
                && now.duration_since(entry.stored_at) <= state.tool_id_ttl
            {
                if entry.remaining_grace == 0 {
                    return Some(ToolContinuationBlockReason::NonResumableToolId {
                        tool_use_id: trimmed.to_owned(),
                    });
                }
                recoverable_keys.push(scoped_key);
            }
        }
        if let Some(scope) = session_scope.map(str::trim).filter(|s| !s.is_empty())
            && let Some(entry) = state.session_strikes.get(scope)
            && let Some(until) = entry.blocked_until
            && until > now
        {
            let retry_after_sec = until.duration_since(now).as_secs().max(1);
            return Some(ToolContinuationBlockReason::SessionCircuitOpen { retry_after_sec });
        }
        for key in recoverable_keys {
            if let Some(entry) = state.blocked_tool_ids.get_mut(&key) {
                entry.remaining_grace = entry.remaining_grace.saturating_sub(1);
            }
        }
        None
    }
}

/// Scopes the tool-continuation circuit breaker to `(api_key_id, session_id)` without Device ID.
pub(crate) fn tool_continuation_session_scope(
    api_key_id: &str,
    effective_pre_session_id: Option<&str>,
    facts_session_key: Option<&str>,
) -> Option<String> {
    let sid = effective_pre_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| facts_session_key.map(str::trim).filter(|s| !s.is_empty()))?;
    let key = api_key_id.trim();
    if key.is_empty() {
        Some(sid.to_owned())
    } else {
        Some(format!("{key}:{sid}"))
    }
}

/// True when an upstream HTTP 4xx error indicates a non-authorized tool continuation
/// (e.g. CRAG `crag-runtime/src/runtime/tools.rs:1058` `"provider stop did not authorize tool continuation"`).
pub(crate) fn is_unauthorized_tool_continuation_error(
    status: u16,
    code: Option<&str>,
    message: &str,
) -> bool {
    if !matches!(status, 400 | 409 | 422) {
        return false;
    }
    if let Some(c) = code {
        let cl = c.trim().to_ascii_lowercase();
        if cl == "tool_continuation_not_authorized" || cl.contains("did_not_authorize_tool") {
            return true;
        }
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("did not authorize tool continuation")
        || lower.contains("tool continuation not authorized")
        || lower.contains("tool_continuation_not_authorized")
        || (lower.contains("tool") && lower.contains("not resumable"))
}

/// True when a Claude turn ended in a refusal; upstream accepts `tool_result` after any other stop.
pub(crate) fn stop_reason_denies_tool_continuation(
    stop_reason: Option<&str>,
    ended_as_refusal: bool,
) -> bool {
    if ended_as_refusal {
        return true;
    }
    stop_reason
        .and_then(|sr| sr.trim().split(':').next())
        .is_some_and(|kind| kind.eq_ignore_ascii_case("refusal"))
}

pub(crate) fn refusal_recovery_grace(
    stop_details_category: Option<&str>,
    has_incomplete_tool_use: bool,
) -> u8 {
    let recoverable = has_incomplete_tool_use
        || stop_details_category
            .is_some_and(|c| c.trim().eq_ignore_ascii_case("reasoning_extraction"));
    u8::from(recoverable)
}

#[cfg(test)]
mod non_resumable_tool_continuation_tests {
    use super::*;

    #[test]
    fn proactive_and_reactive_continuation_breaker_blocks_retries_without_locking_normal_turns() {
        let store = NonResumableToolContinuationStore::with_limits(
            Duration::from_secs(60),
            8,
            Duration::from_secs(60),
            4,
        );

        // Only a refusal denies continuation; normal stops and truncation never do.
        assert!(!stop_reason_denies_tool_continuation(
            Some("tool_use"),
            false
        ));
        assert!(!stop_reason_denies_tool_continuation(None, false));
        for stop in ["refusal", " Refusal ", "REFUSAL:cyber"] {
            assert!(
                stop_reason_denies_tool_continuation(Some(stop), false),
                "{stop}"
            );
        }
        for stop in [
            "end_turn",
            "max_tokens",
            "stop_sequence",
            "pause_turn",
            "refusals",
            "",
        ] {
            assert!(
                !stop_reason_denies_tool_continuation(Some(stop), false),
                "{stop}"
            );
        }
        assert!(stop_reason_denies_tool_continuation(Some("tool_use"), true));

        // Exact CRAG error classifier.
        assert!(is_unauthorized_tool_continuation_error(
            400,
            Some("invalid_request_error"),
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"provider stop did not authorize tool continuation"}}"#
        ));
        assert!(!is_unauthorized_tool_continuation_error(
            500,
            Some("internal_error"),
            "provider stop did not authorize tool continuation"
        ));
        assert!(!is_unauthorized_tool_continuation_error(
            400,
            Some("invalid_request_error"),
            "messages.0.content: field required"
        ));

        // Proactive capture blocks immediate retry with a short/deterministic tool_use_id ONLY
        // for the same `(api_key_id, session_scope)` — unrelated users sharing a multi-user relay
        // API key (`key1` with `sess2`) must NOT be blocked by `sess1`'s refused `"call_1"`.
        store.record_non_resumable_tool_ids("key1", Some("key1:sess1"), 0, ["call_1"]);
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess1"), &["call_1".to_owned()]),
            Some(ToolContinuationBlockReason::NonResumableToolId {
                tool_use_id: "call_1".to_owned()
            })
        );
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess2"), &["call_1".to_owned()]),
            None,
            "short deterministic tool IDs must be isolated per session on shared relay API keys"
        );
        assert_eq!(
            store.check_blocked("key2", Some("key2:sess1"), &["call_1".to_owned()]),
            None,
            "blocked tool_use_ids must be isolated per API key"
        );
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess1"), &["toolu_other_ok".to_owned()]),
            None
        );

        // Short/deterministic IDs without a session scope must NEVER poison an API key globally.
        store.record_non_resumable_tool_ids("key1", None, 0, ["call_9"]);
        assert_eq!(
            store.check_blocked("key1", None, &["call_9".to_owned()]),
            None
        );
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess2"), &["call_9".to_owned()]),
            None
        );

        // High-entropy random tool IDs block retries on the same API key even without session scope,
        // while staying strictly isolated from other API keys.
        let high_entropy_id = "toolu_01AbCdEfGhIjKlMnOpQrSt";
        store.record_non_resumable_tool_ids("key1", None, 0, [high_entropy_id]);
        assert_eq!(
            store.check_blocked("key1", None, &[high_entropy_id.to_owned()]),
            Some(ToolContinuationBlockReason::NonResumableToolId {
                tool_use_id: high_entropy_id.to_owned()
            })
        );
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess2"), &[high_entropy_id.to_owned()]),
            Some(ToolContinuationBlockReason::NonResumableToolId {
                tool_use_id: high_entropy_id.to_owned()
            })
        );
        assert_eq!(
            store.check_blocked("key2", Some("key2:sess2"), &[high_entropy_id.to_owned()]),
            None
        );

        // Reactive 400: 1st strike blocks those tool_use_ids immediately; 2nd strike opens session breaker.
        assert!(!store.record_unauthorized_continuation_400(
            "key1",
            Some("key1:sess_spam"),
            &["toolu_spam_1".to_owned()]
        ));
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess_spam"), &["toolu_spam_1".to_owned()]),
            Some(ToolContinuationBlockReason::NonResumableToolId {
                tool_use_id: "toolu_spam_1".to_owned()
            })
        );
        assert_eq!(
            store.check_blocked(
                "key1",
                Some("key1:sess_other"),
                &["toolu_spam_1".to_owned()]
            ),
            None,
            "reactive short tool_use_id must not leak across sessions on the same shared API key"
        );
        assert_eq!(
            store.check_blocked("key2", Some("key2:sess_spam"), &["toolu_spam_1".to_owned()]),
            None
        );
        assert!(store.record_unauthorized_continuation_400(
            "key1",
            Some("key1:sess_spam"),
            &["toolu_spam_2".to_owned()]
        ));
        assert!(matches!(
            store.check_blocked("key1", Some("key1:sess_spam"), &["toolu_mutated_3".to_owned()]),
            Some(ToolContinuationBlockReason::SessionCircuitOpen { retry_after_sec })
                if retry_after_sec >= 1
        ));
        // Other API key with same session ID is isolated.
        assert_eq!(
            store.check_blocked(
                "key2",
                Some("key2:sess_spam"),
                &["toolu_mutated_3".to_owned()]
            ),
            None
        );

        // Capacity bound evicts oldest tool_use_ids cleanly.
        for i in 0..12 {
            store.record_non_resumable_tool_ids(
                "key1",
                Some("key1:sess_cap"),
                0,
                [format!("toolu_cap_{i}")],
            );
        }
        assert_eq!(
            store.check_blocked("key1", Some("key1:sess_cap"), &["toolu_cap_0".to_owned()]),
            None
        );
        assert!(
            store
                .check_blocked("key1", Some("key1:sess_cap"), &["toolu_cap_11".to_owned()])
                .is_some()
        );
    }

    #[test]
    fn recoverable_refusal_passes_once_and_hard_refusal_never() {
        for (category, incomplete, grace) in [
            (Some("Reasoning_Extraction"), false, 1),
            (Some("cyber"), true, 1),
            (None, true, 1),
            (Some("cyber"), false, 0),
            (Some("cryptanalysis"), false, 0),
            (None, false, 0),
        ] {
            assert_eq!(
                refusal_recovery_grace(category, incomplete),
                grace,
                "{category:?} {incomplete}"
            );
        }

        let store = NonResumableToolContinuationStore::new();
        let scope = Some("k:s");
        let blocked = |ids: &[&str]| {
            let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
            store.check_blocked("k", scope, &ids)
        };
        let blocked_id = |id: &str| {
            Some(ToolContinuationBlockReason::NonResumableToolId {
                tool_use_id: id.to_owned(),
            })
        };

        store.record_non_resumable_tool_ids("k", scope, 1, ["soft_a", "soft_b"]);
        store.record_non_resumable_tool_ids("k", scope, 0, ["hard"]);
        assert_eq!(blocked(&["hard"]), blocked_id("hard"));
        assert_eq!(blocked(&["soft_a", "hard"]), blocked_id("hard"));
        assert_eq!(blocked(&["soft_a", "soft_b", "unrecorded"]), None);
        assert_eq!(blocked(&["soft_a"]), blocked_id("soft_a"));
        assert_eq!(blocked(&["soft_b"]), blocked_id("soft_b"));

        store.record_non_resumable_tool_ids("k", scope, 1, ["soft_c"]);
        store.record_unauthorized_continuation_400("k", scope, &["soft_c".to_owned()]);
        assert_eq!(blocked(&["soft_c"]), blocked_id("soft_c"));
    }

    #[test]
    fn new_user_content_is_told_apart_from_bare_tool_results() {
        use WireProtocol::{Anthropic, Gemini, OpenAiChat, OpenAiResponses};
        use serde_json::json;

        let anthropic = |tail: Value| {
            json!({"messages": [
                {"role": "user", "content": "earlier text must not count"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}]},
                {"role": "user", "content": tail},
            ]})
        };
        let result = json!({"type": "tool_result", "tool_use_id": "t", "content": "ok"});
        let text = |t: &str| json!([result, {"type": "text", "text": t}]);
        let chat = |tail: Value| {
            json!({"messages": [
                {"role": "user", "content": "earlier"},
                {"role": "assistant", "tool_calls": []},
                {"role": "tool", "tool_call_id": "t", "content": "ok"},
                tail,
            ]})
        };
        let responses = |tail: Value| {
            json!({"input": [
                {"role": "user", "content": "earlier"},
                {"type": "function_call", "call_id": "t"},
                {"type": "function_call_output", "call_id": "t", "output": "ok"},
                tail,
            ]})
        };
        let gemini = |tail: Value| {
            json!({"contents": [
                {"role": "user", "parts": [{"text": "earlier"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "f"}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "f", "response": {}}}, tail]},
            ]})
        };

        for (proto, body, expected) in [
            (Anthropic, anthropic(json!([result])), false),
            (Anthropic, anthropic(text("  \n")), false),
            (
                Anthropic,
                anthropic(text(
                    "<system-reminder>\ntodo list\n</system-reminder>\n<system-reminder>x</system-reminder>\n",
                )),
                false,
            ),
            (
                Anthropic,
                anthropic(text("<system-reminder>todo</system-reminder>\nstop, do X")),
                true,
            ),
            (
                Anthropic,
                anthropic(text(
                    "<environment_details>\nsrc/main.rs\n</environment_details>",
                )),
                false,
            ),
            (
                Anthropic,
                anthropic(text(
                    "stop\n<environment_details>\nx\n</environment_details>",
                )),
                true,
            ),
            (
                Anthropic,
                anthropic(text(
                    "<system-reminder>\nThe user sent a new message while you were working:\nstop\n</system-reminder>",
                )),
                true,
            ),
            (Anthropic, anthropic(text("stop, do X")), true),
            (Anthropic, anthropic(json!("plain string turn")), true),
            (
                Anthropic,
                anthropic(json!([result, {"type": "image", "source": {}}])),
                true,
            ),
            (
                Anthropic,
                anthropic(json!([result, {"type": "document", "source": {}}])),
                true,
            ),
            (
                OpenAiChat,
                chat(json!({"role": "tool", "tool_call_id": "u", "content": "ok"})),
                false,
            ),
            (
                OpenAiChat,
                chat(json!({"role": "user", "content": " "})),
                false,
            ),
            (
                OpenAiChat,
                chat(json!({"role": "system", "content": "injected"})),
                false,
            ),
            (
                OpenAiChat,
                chat(json!({"role": "user", "content": "stop"})),
                true,
            ),
            (
                OpenAiChat,
                chat(json!({"role": "user", "content": [{"type": "image_url", "image_url": {}}]})),
                true,
            ),
            (
                OpenAiResponses,
                responses(json!({"type": "function_call_output", "call_id": "u", "output": "ok"})),
                false,
            ),
            (
                OpenAiResponses,
                responses(
                    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "stop"}]}),
                ),
                true,
            ),
            (
                OpenAiResponses,
                responses(json!({"type": "input_text", "text": "stop"})),
                true,
            ),
            (
                OpenAiResponses,
                responses(json!({"type": "input_image", "image_url": "u"})),
                true,
            ),
            (Gemini, gemini(json!({"text": ""})), false),
            (Gemini, gemini(json!({"text": "stop"})), true),
            (Gemini, gemini(json!({"inlineData": {}})), true),
        ] {
            assert_eq!(
                trailing_turn_has_new_user_content(proto, &body),
                expected,
                "{proto:?} {body}"
            );
        }
    }
}

#[cfg(test)]
mod gemini_system_prefix_affinity_tests {
    use super::*;

    #[test]
    fn lookup_and_record_isolate_by_key_model_prefix_and_bound_capacity() {
        let store = GeminiSystemPrefixAffinityStore::with_limits(Duration::from_secs(60), 2);
        assert_eq!(store.lookup("key_1", "gemini-4-carbon", "fp_a"), None);

        store.record("key_1", "gemini-4-carbon", "fp_a", "sess_1");
        assert_eq!(
            store.lookup("key_1", "gemini-4-carbon", "fp_a").as_deref(),
            Some("sess_1")
        );
        assert_eq!(store.lookup("key_2", "gemini-4-carbon", "fp_a"), None);
        assert_eq!(store.lookup("key_1", "gemini-4-neon", "fp_a"), None);

        // Overwriting advances to the latest warm session ID without inflating capacity.
        store.record("key_1", "gemini-4-carbon", "fp_a", "sess_2");
        assert_eq!(
            store.lookup("key_1", "gemini-4-carbon", "fp_a").as_deref(),
            Some("sess_2")
        );

        // Exceeding max_entries (2) evicts the oldest entry.
        store.record("key_1", "gemini-4-carbon", "fp_b", "sess_b");
        store.record("key_1", "gemini-4-carbon", "fp_c", "sess_c");
        assert_eq!(store.lookup("key_1", "gemini-4-carbon", "fp_a"), None);
        assert_eq!(
            store.lookup("key_1", "gemini-4-carbon", "fp_b").as_deref(),
            Some("sess_b")
        );
        assert_eq!(
            store.lookup("key_1", "gemini-4-carbon", "fp_c").as_deref(),
            Some("sess_c")
        );
    }

    #[test]
    fn expired_entries_are_not_returned() {
        let store = GeminiSystemPrefixAffinityStore::with_limits(Duration::from_millis(5), 8);
        store.record("key_1", "gemini-4-carbon", "fp_a", "sess_old");
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(store.lookup("key_1", "gemini-4-carbon", "fp_a"), None);
    }
}

#[cfg(test)]
mod prev_response_store_memory_tests {
    use super::*;

    fn make_text_item(text: &str) -> FlatItem {
        FlatItem::user_text(0, text)
    }

    #[test]
    fn session_eviction_bounds_fifo_even_with_a_live_head() {
        let store = PreviousResponseStore::with_limits(8, 16384, 4096, 2);
        store.record("quiet", vec![], vec![make_text_item("anchor")]);
        for i in 0..256 {
            store.record_with_session(
                format!("busy-{i}"),
                vec![],
                vec![make_text_item("data")],
                Some("busy".into()),
            );
        }
        let guard = store.inner.lock().unwrap();
        assert_eq!(guard.map.len(), 3);
        assert_eq!(guard.order.len(), guard.map.len());
        assert_eq!(guard.order, ["quiet", "busy-254", "busy-255"]);
    }

    #[test]
    fn reused_response_id_keeps_its_new_fifo_position() {
        let store = PreviousResponseStore::with_limits(3, 16384, 4096, 1);
        let record = |id: &str, session: &str| {
            store.record_with_session(
                id,
                vec![],
                vec![make_text_item("data")],
                Some(session.into()),
            );
        };
        record("anchor", "quiet");
        record("reuse", "busy");
        record("first", "busy"); // evicts the original reuse entry
        record("reuse", "other");
        record("next", "next"); // evicts anchor
        record("last", "last"); // must evict first, not the reinserted reuse
        assert!(store.contains_fresh("reuse"));
        assert!(!store.contains_fresh("first"));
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
