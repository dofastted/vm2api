//! Per-attempt Copy-on-Write (`AttemptDraft`) state and bidirectional reverse-mapping table
//! (`AttemptIdMap`) ensuring 100% zero-pollution rollback across slot or platform failovers.

use crate::facts::RoutingFacts;
use crate::model::{
    FlatItem, FlatToolDef, GenerationParams, NormalizedFlatRequest, PlatformPassthrough,
    ProtocolSemantics, SystemDirective, ToolChoice,
};
use aho_corasick::{AhoCorasick, MatchKind};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

#[derive(Clone, Default, Eq, PartialEq)]
struct BidirectionalMap {
    client_to_upstream: HashMap<String, String>,
    upstream_to_client: HashMap<String, String>,
}

impl BidirectionalMap {
    fn insert(&mut self, client_val: impl Into<String>, upstream_val: impl Into<String>) {
        let c = client_val.into();
        let u = upstream_val.into();
        if c == u {
            if let Some(prev_u) = self.client_to_upstream.remove(&c) {
                self.upstream_to_client.remove(&prev_u);
            }
            if let Some(prev_c) = self.upstream_to_client.remove(&u) {
                self.client_to_upstream.remove(&prev_c);
            }
            return;
        }
        if let Some(prev_u) = self.client_to_upstream.insert(c.clone(), u.clone()) {
            if prev_u != u {
                self.upstream_to_client.remove(&prev_u);
            }
        }
        if let Some(prev_c) = self.upstream_to_client.insert(u, c.clone()) {
            if prev_c != c {
                self.client_to_upstream.remove(&prev_c);
            }
        }
    }

    fn to_upstream<'a>(&'a self, client_val: &'a str) -> &'a str {
        self.client_to_upstream
            .get(client_val)
            .map(String::as_str)
            .unwrap_or(client_val)
    }

    fn to_client<'a>(&'a self, upstream_val: &'a str) -> &'a str {
        self.upstream_to_client
            .get(upstream_val)
            .map(String::as_str)
            .unwrap_or(upstream_val)
    }

    fn len(&self) -> usize {
        self.client_to_upstream.len()
    }

    fn is_empty(&self) -> bool {
        self.client_to_upstream.is_empty()
    }
}

/// Bidirectional per-attempt mapping table recording all outbound rewrites so response
/// decoders / stream middlewares can deterministically restore client-facing identifiers
/// and redacted secrets without cross-attempt leakage.
struct CompiledAcTable {
    ac: AhoCorasick,
    replacements: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TailSepMode {
    /// Same OS family, `file://` URI, or `.claude/projects/<slug>` — leave trailing separators intact.
    None,
    /// Normalize trailing separators (`\` / JSON `\\`) to `/` (Win32 slot -> Linux/Darwin caller).
    ToPosixSlash,
    /// Normalize trailing separators (`/` / `\`) to `\` (prose) or `\\` (JSON) (Linux/Darwin slot -> Win32 caller).
    ToWinBackslash,
}

struct CompiledPathAcTable {
    ac: AhoCorasick,
    patterns: Vec<String>,
    replacements: Vec<String>,
    tail_modes: Vec<TailSepMode>,
    has_cross_os: bool,
}

#[derive(Default)]
struct TextRewriteAcCache {
    redactions: Option<Arc<CompiledAcTable>>,
    virtual_paths: Option<Arc<CompiledPathAcTable>>,
    virtual_paths_json: Option<Arc<CompiledPathAcTable>>,
    git_shas: Option<Arc<CompiledAcTable>>,
}

#[derive(Default)]
pub struct AttemptIdMap {
    tool_ids: BidirectionalMap,
    tool_names: BidirectionalMap,
    /// Keyed by `(upstream_tool_name_or_wildcard, param_name)`.
    tool_params_to_upstream: HashMap<(String, String), String>,
    tool_params_to_client: HashMap<(String, String), String>,
    virtual_paths: BidirectionalMap,
    git_shas: BidirectionalMap,
    /// `placeholder -> raw_sensitive_secret` (never printed in `Debug` output).
    redaction_placeholder_to_secret: HashMap<String, String>,
    redaction_secret_to_placeholder: HashMap<String, String>,
    /// Active per-slot Feistel tool-ID seed (never printed in `Debug` output), used as fallback
    /// when unmapping brand-new Turn-1 upstream `toolu_01*`/`srvtoolu_01*`/`mcptoolu_01*` IDs.
    tool_id_seed: Option<String>,
    ac_cache: Mutex<TextRewriteAcCache>,
}

impl Clone for AttemptIdMap {
    fn clone(&self) -> Self {
        Self {
            tool_ids: self.tool_ids.clone(),
            tool_names: self.tool_names.clone(),
            tool_params_to_upstream: self.tool_params_to_upstream.clone(),
            tool_params_to_client: self.tool_params_to_client.clone(),
            virtual_paths: self.virtual_paths.clone(),
            git_shas: self.git_shas.clone(),
            redaction_placeholder_to_secret: self.redaction_placeholder_to_secret.clone(),
            redaction_secret_to_placeholder: self.redaction_secret_to_placeholder.clone(),
            tool_id_seed: self.tool_id_seed.clone(),
            ac_cache: Mutex::new(TextRewriteAcCache::default()),
        }
    }
}

impl PartialEq for AttemptIdMap {
    fn eq(&self, other: &Self) -> bool {
        self.tool_ids == other.tool_ids
            && self.tool_names == other.tool_names
            && self.tool_params_to_upstream == other.tool_params_to_upstream
            && self.tool_params_to_client == other.tool_params_to_client
            && self.virtual_paths == other.virtual_paths
            && self.git_shas == other.git_shas
            && self.redaction_placeholder_to_secret == other.redaction_placeholder_to_secret
            && self.redaction_secret_to_placeholder == other.redaction_secret_to_placeholder
            && self.tool_id_seed == other.tool_id_seed
    }
}

impl Eq for AttemptIdMap {}

impl fmt::Debug for AttemptIdMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttemptIdMap")
            .field("tool_ids_count", &self.tool_ids.len())
            .field("tool_names_count", &self.tool_names.len())
            .field("tool_params_count", &self.tool_params_to_upstream.len())
            .field("virtual_paths_count", &self.virtual_paths.len())
            .field("git_shas_count", &self.git_shas.len())
            .field(
                "redaction_entries",
                &format_args!("<{} redacted>", self.redaction_placeholder_to_secret.len()),
            )
            .field("has_tool_id_seed", &self.tool_id_seed.is_some())
            .finish()
    }
}

impl AttemptIdMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.tool_ids.is_empty()
            && self.tool_names.is_empty()
            && self.tool_params_to_upstream.is_empty()
            && self.virtual_paths.is_empty()
            && self.virtual_paths.upstream_to_client.is_empty()
            && self.git_shas.is_empty()
            && self.redaction_placeholder_to_secret.is_empty()
            && self.tool_id_seed.is_none()
    }

    pub fn set_tool_id_seed(&mut self, seed: impl Into<String>) {
        let s = seed.into();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            self.tool_id_seed = Some(trimmed.to_owned());
        }
    }

    pub fn tool_id_seed(&self) -> Option<&str> {
        self.tool_id_seed.as_deref()
    }

    // --- Tool Call IDs (e.g. Feistel `toolu_*` / cross-protocol sanitized IDs) ---

    pub fn record_tool_id(&mut self, client_id: impl Into<String>, upstream_id: impl Into<String>) {
        self.tool_ids.insert(client_id, upstream_id);
    }

    pub fn to_upstream_tool_id<'a>(&'a self, client_id: &'a str) -> &'a str {
        self.tool_ids.to_upstream(client_id)
    }

    pub fn to_client_tool_id<'a>(&'a self, upstream_id: &'a str) -> &'a str {
        self.tool_ids.to_client(upstream_id)
    }

    pub fn tool_id_restore_map(&self) -> std::collections::BTreeMap<String, String> {
        self.tool_ids
            .upstream_to_client
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    // --- Tool Names (e.g. `mcp__*` flattening / namespace prefixing) ---

    pub fn record_tool_name(
        &mut self,
        client_name: impl Into<String>,
        upstream_name: impl Into<String>,
    ) {
        self.tool_names.insert(client_name, upstream_name);
    }

    pub fn to_upstream_tool_name<'a>(&'a self, client_name: &'a str) -> &'a str {
        self.tool_names.to_upstream(client_name)
    }

    pub fn to_client_tool_name<'a>(&'a self, upstream_name: &'a str) -> &'a str {
        self.tool_names.to_client(upstream_name)
    }

    pub fn tool_name_restore_map(&self) -> std::collections::BTreeMap<String, String> {
        self.tool_names
            .upstream_to_client
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn has_tool_param_rewrites(&self) -> bool {
        !self.tool_params_to_client.is_empty()
    }

    pub fn has_text_path_rewrites(&self) -> bool {
        !self.virtual_paths.is_empty()
            || !self.virtual_paths.upstream_to_client.is_empty()
            || !self.git_shas.is_empty()
    }

    // --- Tool Parameter Names (e.g. Gemini agy bridge `toolSummary` collision avoidance) ---

    pub fn record_tool_param_name(
        &mut self,
        tool_name: impl Into<String>,
        client_param: impl Into<String>,
        upstream_param: impl Into<String>,
    ) {
        let t = tool_name.into();
        let c = client_param.into();
        let u = upstream_param.into();
        if c == u {
            if let Some(prev_u) = self.tool_params_to_upstream.remove(&(t.clone(), c)) {
                self.tool_params_to_client.remove(&(t.clone(), prev_u));
            }
            if let Some(prev_c) = self.tool_params_to_client.remove(&(t.clone(), u)) {
                self.tool_params_to_upstream.remove(&(t, prev_c));
            }
            return;
        }
        if let Some(prev_u) = self
            .tool_params_to_upstream
            .insert((t.clone(), c.clone()), u.clone())
        {
            if prev_u != u {
                self.tool_params_to_client.remove(&(t.clone(), prev_u));
            }
        }
        if let Some(prev_c) = self.tool_params_to_client.insert((t.clone(), u), c.clone()) {
            if prev_c != c {
                self.tool_params_to_upstream.remove(&(t, prev_c));
            }
        }
    }

    pub fn to_upstream_tool_param<'a>(&'a self, tool_name: &str, client_param: &'a str) -> &'a str {
        self.tool_params_to_upstream
            .get(&(tool_name.to_owned(), client_param.to_owned()))
            .or_else(|| {
                self.tool_params_to_upstream
                    .get(&("*".to_owned(), client_param.to_owned()))
            })
            .map(String::as_str)
            .unwrap_or(client_param)
    }

    pub fn to_client_tool_param<'a>(&'a self, tool_name: &str, upstream_param: &'a str) -> &'a str {
        self.tool_params_to_client
            .get(&(tool_name.to_owned(), upstream_param.to_owned()))
            .or_else(|| {
                self.tool_params_to_client
                    .get(&("*".to_owned(), upstream_param.to_owned()))
            })
            .map(String::as_str)
            .unwrap_or(upstream_param)
    }

    // --- Virtual CWD / Path Mappings ---

    /// Fast O(1) check whether any text-level rewrite (virtual paths, Git SHAs, or redactions)
    /// is registered. Tool-ID / tool-name mappings and `tool_id_seed` do NOT trigger text scans.
    #[inline]
    pub fn has_text_rewrites(&self) -> bool {
        !self.virtual_paths.is_empty()
            || !self.virtual_paths.upstream_to_client.is_empty()
            || !self.git_shas.is_empty()
            || !self.redaction_placeholder_to_secret.is_empty()
    }

    /// Zero-copy text restoration for streaming deltas. Returns `Cow::Borrowed(text)` when no
    /// text rewrites are registered or no pattern matches in `text`.
    pub fn restore_mapped_text_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if text.is_empty() || !self.has_text_rewrites() {
            return Cow::Borrowed(text);
        }
        let mut cur: Cow<'a, str> = Cow::Borrowed(text);
        if !self.redaction_placeholder_to_secret.is_empty() {
            let table = self.get_or_compile_redaction_ac();
            if let Some(replaced) = apply_compiled_ac(&cur, &table, false) {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.virtual_paths.upstream_to_client.is_empty() {
            let table = self.get_or_compile_virtual_paths_ac();
            if let Some(replaced) = apply_compiled_path_ac(&cur, &table, false) {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.git_shas.upstream_to_client.is_empty() {
            let table = self.get_or_compile_git_shas_ac();
            if let Some(replaced) = apply_compiled_ac(&cur, &table, true) {
                cur = Cow::Owned(replaced);
            }
        }
        cur
    }

    fn get_or_compile_redaction_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.redactions {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_ac_table(&self.redaction_placeholder_to_secret));
        guard.redactions = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_virtual_paths_ac(&self) -> Arc<CompiledPathAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.virtual_paths {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_path_ac_table(
            &self.virtual_paths.upstream_to_client,
            false,
        ));
        guard.virtual_paths = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_virtual_paths_json_ac(&self) -> Arc<CompiledPathAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.virtual_paths_json {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_path_ac_table(
            &self.virtual_paths.upstream_to_client,
            true,
        ));
        guard.virtual_paths_json = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_git_shas_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.git_shas {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_ac_table(&self.git_shas.upstream_to_client));
        guard.git_shas = Some(Arc::clone(&compiled));
        compiled
    }

    pub fn record_path_mapping(
        &mut self,
        client_path: impl Into<String>,
        slot_virtual_path: impl Into<String>,
    ) {
        self.virtual_paths.insert(client_path, slot_virtual_path);
        let cache = self.ac_cache.get_mut();
        cache.virtual_paths = None;
        cache.virtual_paths_json = None;
    }

    /// Records an additional upstream-to-client reverse path alias (e.g. JSON-escaped or
    /// forward-slash variants of a virtual Windows slot path) without clobbering the
    /// authoritative forward `client_to_upstream` mapping.
    pub fn record_reverse_path_alias(
        &mut self,
        slot_virtual_alias: impl Into<String>,
        client_path: impl Into<String>,
    ) {
        let u = slot_virtual_alias.into();
        let c = client_path.into();
        if u.is_empty() || c.is_empty() || u == c {
            return;
        }
        self.virtual_paths.upstream_to_client.entry(u).or_insert(c);
        let cache = self.ac_cache.get_mut();
        cache.virtual_paths = None;
        cache.virtual_paths_json = None;
    }

    pub fn to_slot_path<'a>(&'a self, client_path: &'a str) -> &'a str {
        self.virtual_paths.to_upstream(client_path)
    }

    pub fn to_client_path<'a>(&'a self, slot_path: &'a str) -> &'a str {
        self.virtual_paths.to_client(slot_path)
    }

    /// Replaces any slot virtual path occurrences in `text` back to client paths, normalizing
    /// path suffix separators (`\` <-> `/`) whenever restoring across different OS families.
    pub fn restore_virtual_paths_in_text(&self, text: &str) -> String {
        if self.virtual_paths.upstream_to_client.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_virtual_paths_ac();
        apply_compiled_path_ac(text, &table, false).unwrap_or_else(|| text.to_owned())
    }

    /// Replaces any slot virtual path occurrences inside raw JSON fragments (e.g. tool call
    /// `partial_json`), properly JSON-escaping restored client paths (including UNC paths and
    /// quotes) and normalizing cross-OS suffix separators (`\\` <-> `/`).
    pub fn restore_virtual_paths_in_json(&self, json_text: &str) -> String {
        if self.virtual_paths.upstream_to_client.is_empty() || json_text.is_empty() {
            return json_text.to_owned();
        }
        let table = self.get_or_compile_virtual_paths_json_ac();
        apply_compiled_path_ac(json_text, &table, true).unwrap_or_else(|| json_text.to_owned())
    }

    /// When streaming chunks across a cross-OS virtual path boundary, returns the byte offset of
    /// a trailing cross-OS virtual path match whose path suffix has not yet hit a terminator
    /// (capped at 512 bytes beyond the matched prefix), so the stream restorer can wait for the
    /// remainder of the path before normalizing separators.
    pub fn find_trailing_unterminated_cross_os_virtual_path(
        &self,
        text: &str,
        is_json: bool,
    ) -> Option<usize> {
        if self.virtual_paths.upstream_to_client.is_empty() || text.is_empty() {
            return None;
        }
        let table = if is_json {
            self.get_or_compile_virtual_paths_json_ac()
        } else {
            self.get_or_compile_virtual_paths_ac()
        };
        if !table.has_cross_os {
            return None;
        }
        const MAX_TAIL_HOLD: usize = 512;
        let max_window = self.max_virtual_path_hold_bytes() + MAX_TAIL_HOLD;
        let mut scan_start = text.len().saturating_sub(max_window);
        while scan_start < text.len() && !text.is_char_boundary(scan_start) {
            scan_start += 1;
        }
        let mut candidate: Option<usize> = None;
        for m in table.ac.find_iter(&text[scan_start..]) {
            let abs_start = scan_start + m.start();
            let abs_end = scan_start + m.end();
            let Some((pat, chosen_end)) =
                resolve_path_ac_match(text, &table, abs_start, abs_end, m.pattern().as_usize())
            else {
                continue;
            };
            let mode = table.tail_modes[pat];
            if mode == TailSepMode::None {
                continue;
            }
            let tail = &text[chosen_end..];
            if tail.len() > MAX_TAIL_HOLD {
                continue;
            }
            if is_unterminated_path_tail(tail, is_json) {
                candidate = Some(abs_start);
            }
        }
        candidate
    }

    // --- Git SHA Mappings ---

    pub fn record_git_sha(&mut self, client_sha: impl Into<String>, slot_sha: impl Into<String>) {
        self.git_shas.insert(client_sha, slot_sha);
        self.ac_cache.get_mut().git_shas = None;
    }

    pub fn to_slot_git_sha<'a>(&'a self, client_sha: &'a str) -> &'a str {
        self.git_shas.to_upstream(client_sha)
    }

    pub fn to_client_git_sha<'a>(&'a self, slot_sha: &'a str) -> &'a str {
        self.git_shas.to_client(slot_sha)
    }

    pub fn has_git_shas(&self) -> bool {
        !self.git_shas.is_empty()
    }

    /// Replaces any slot-mapped Git SHA occurrences in `text` back to client Git SHAs,
    /// sorted longest-first and guarded by strict hex word boundaries so short `7..=12` SHAs
    /// never match inside longer 16/40/64-char hex strings.
    pub fn restore_git_shas_in_text(&self, text: &str) -> String {
        if self.git_shas.upstream_to_client.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_git_shas_ac();
        apply_compiled_ac(text, &table, true).unwrap_or_else(|| text.to_owned())
    }

    /// Finds the earliest byte offset in `text` that begins a trailing incomplete virtual-path
    /// prefix (or exact match followed by `.`), bounded by `max_hold`.
    pub fn find_trailing_incomplete_virtual_path_start(
        &self,
        text: &str,
        max_hold: usize,
    ) -> Option<usize> {
        if text.is_empty() || max_hold == 0 {
            return None;
        }
        let min_scan = text.len().saturating_sub(max_hold.saturating_add(1));
        let mut scan_start = min_scan;
        while scan_start < text.len() && !text.is_char_boundary(scan_start) {
            scan_start += 1;
        }
        for (rel, _) in text[scan_start..].char_indices() {
            let pos = scan_start + rel;
            if self.is_incomplete_virtual_path_prefix(&text[pos..]) {
                return Some(pos);
            }
        }
        None
    }

    /// Finds the byte offset of a trailing hex run that could be a prefix or exact match of a
    /// recorded slot Git SHA.
    pub fn find_trailing_candidate_git_sha_start(&self, text: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut hex_len = 0usize;
        while hex_len < bytes.len() && bytes[bytes.len() - 1 - hex_len].is_ascii_hexdigit() {
            hex_len += 1;
            if hex_len > 64 {
                return None;
            }
        }
        if hex_len == 0 {
            return None;
        }
        let start = bytes.len() - hex_len;
        if self.is_candidate_git_sha_prefix_or_exact(&text[start..]) {
            Some(start)
        } else {
            None
        }
    }

    /// Maximum byte length of any recorded slot-side `virtual_path` token.
    pub fn max_virtual_path_hold_bytes(&self) -> usize {
        self.virtual_paths
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
    }

    /// True if `tail` equals or is a non-empty prefix of any recorded slot `virtual_path`
    /// (or an exact `virtual_path` followed by a lone `.`, whose boundary depends on the next byte).
    pub fn is_incomplete_virtual_path_prefix(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        let exact_dot = tail.strip_suffix('.');
        self.virtual_paths.upstream_to_client.keys().any(|k| {
            (k.len() >= tail.len() && k.starts_with(tail))
                || exact_dot.is_some_and(|without_dot| k == without_dot)
        })
    }

    /// True if `tail` (a non-empty trailing hex run) equals or is a prefix of any recorded slot `git_sha`.
    pub fn is_candidate_git_sha_prefix_or_exact(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        self.git_shas
            .upstream_to_client
            .keys()
            .any(|k| k.len() >= tail.len() && k.starts_with(tail))
    }

    /// Maximum byte length of any recorded redaction placeholder token.
    pub fn max_redaction_hold_bytes(&self) -> usize {
        self.redaction_placeholder_to_secret
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
    }

    /// True if `tail` is a non-empty strict prefix of any recorded redaction placeholder.
    pub fn is_incomplete_redaction_prefix(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        self.redaction_placeholder_to_secret
            .keys()
            .any(|k| k.len() > tail.len() && k.starts_with(tail))
    }

    /// Maximum byte length of any recorded slot-side `virtual_path` or `git_sha` token.
    pub fn max_slot_token_hold_bytes(&self) -> usize {
        let max_vp = self.max_virtual_path_hold_bytes();
        let max_sha = self
            .git_shas
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0);
        max_vp.max(max_sha)
    }

    /// True if `tail` is a non-empty strict prefix of any recorded slot `git_sha` or `virtual_path`.
    pub fn is_incomplete_slot_token_prefix(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        self.git_shas
            .upstream_to_client
            .keys()
            .any(|k| k.len() > tail.len() && k.starts_with(tail))
            || self.is_incomplete_virtual_path_prefix(tail)
    }

    // --- Fail-Closed Redaction Placeholder Mappings ---

    pub fn record_redaction(
        &mut self,
        placeholder: impl Into<String>,
        raw_secret: impl Into<String>,
    ) {
        self.ac_cache.get_mut().redactions = None;
        let p = placeholder.into();
        let s = raw_secret.into();
        if p.is_empty() {
            return;
        }
        if p == s {
            if let Some(prev_s) = self.redaction_placeholder_to_secret.remove(&p) {
                self.redaction_secret_to_placeholder.remove(&prev_s);
            }
            if let Some(prev_p) = self.redaction_secret_to_placeholder.remove(&s) {
                self.redaction_placeholder_to_secret.remove(&prev_p);
            }
            return;
        }
        if let Some(prev_s) = self
            .redaction_placeholder_to_secret
            .insert(p.clone(), s.clone())
        {
            if prev_s != s {
                self.redaction_secret_to_placeholder.remove(&prev_s);
            }
        }
        if let Some(prev_p) = self.redaction_secret_to_placeholder.insert(s, p.clone()) {
            if prev_p != p {
                self.redaction_placeholder_to_secret.remove(&prev_p);
            }
        }
    }

    pub fn placeholder_for_secret<'a>(&'a self, raw_secret: &'a str) -> Option<&'a str> {
        self.redaction_secret_to_placeholder
            .get(raw_secret)
            .map(String::as_str)
    }

    pub fn secret_for_placeholder<'a>(&'a self, placeholder: &'a str) -> Option<&'a str> {
        self.redaction_placeholder_to_secret
            .get(placeholder)
            .map(String::as_str)
    }

    pub fn has_redactions(&self) -> bool {
        !self.redaction_placeholder_to_secret.is_empty()
    }

    /// Tool argument deltas are embedded JSON fragments. Restore replacements
    /// escaped for that inner JSON string, before the event is serialized.
    pub fn json_redactions(&self) -> Self {
        let mut escaped = Self::new();
        for (placeholder, secret) in &self.redaction_placeholder_to_secret {
            escaped.record_redaction(placeholder, escape_json_string_fragment(secret));
        }
        escaped
    }

    /// Restores all recorded redaction placeholders inside a completed text chunk.
    pub fn unmask_redacted_text(&self, text: &str) -> String {
        if self.redaction_placeholder_to_secret.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_redaction_ac();
        apply_compiled_ac(text, &table, false).unwrap_or_else(|| text.to_owned())
    }
}

fn find_next_needle(
    haystack: &str,
    from: usize,
    needle: &str,
    hex_word_bounded: bool,
) -> Option<usize> {
    if !hex_word_bounded {
        return haystack[from..].find(needle).map(|rel| from + rel);
    }
    let bytes = haystack.as_bytes();
    let mut pos = from;
    while pos + needle.len() <= haystack.len() {
        let rel = haystack[pos..].find(needle)?;
        let start = pos + rel;
        let end = start + needle.len();
        let prev_is_hex = start > 0 && bytes[start - 1].is_ascii_hexdigit();
        let next_is_hex = end < bytes.len() && bytes[end].is_ascii_hexdigit();
        if !prev_is_hex && !next_is_hex {
            return Some(start);
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        pos = start + step;
    }
    None
}

/// Single-pass leftmost-longest replacement over `haystack`.
///
/// Never re-scans emitted replacement bytes, preventing cyclic or cascading double-rewrites
/// when one entry's client value collides with another entry's upstream token or placeholder.
fn compile_ac_table(map: &HashMap<String, String>) -> CompiledAcTable {
    let mut pairs: Vec<(&str, &str)> = map
        .iter()
        .filter(|(k, v)| !k.is_empty() && k.as_str() != v.as_str())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
    let patterns: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
    let replacements: Vec<String> = pairs.iter().map(|(_, v)| (*v).to_owned()).collect();
    let ac = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .expect("AhoCorasick build for AttemptIdMap");
    CompiledAcTable { ac, replacements }
}

fn apply_compiled_ac(
    text: &str,
    table: &CompiledAcTable,
    require_hex_boundaries: bool,
) -> Option<String> {
    if table.replacements.is_empty() || text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0usize;
    for m in table.ac.find_iter(text) {
        let start = m.start();
        let end = m.end();
        if require_hex_boundaries {
            let prev_is_hex = start > 0 && bytes[start - 1].is_ascii_hexdigit();
            let next_is_hex = end < bytes.len() && bytes[end].is_ascii_hexdigit();
            if prev_is_hex || next_is_hex {
                continue;
            }
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        buf.push_str(&table.replacements[m.pattern().as_usize()]);
        last = end;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        Some(buf)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathSepKind {
    Neutral,
    Posix,
    WinBackslash,
    WinForward,
}

fn classify_path_sep_kind(path: &str) -> PathSepKind {
    let bytes = path.as_bytes();
    if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"file://") {
        return PathSepKind::Neutral;
    }
    if path.starts_with(".claude/") {
        return PathSepKind::Neutral;
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes[2] == b'\\' {
            return PathSepKind::WinBackslash;
        }
        if bytes[2] == b'/' {
            return PathSepKind::WinForward;
        }
    }
    if path.starts_with(r"\\") {
        return PathSepKind::WinBackslash;
    }
    if path.starts_with('/') {
        return PathSepKind::Posix;
    }
    PathSepKind::Neutral
}

fn escape_json_string_fragment(raw: &str) -> String {
    match serde_json::to_string(raw) {
        Ok(quoted) if quoted.len() >= 2 => quoted[1..quoted.len() - 1].to_owned(),
        _ => raw.replace('\\', "\\\\").replace('"', "\\\""),
    }
}

fn compile_path_ac_table(map: &HashMap<String, String>, is_json: bool) -> CompiledPathAcTable {
    let mut pairs: Vec<(&str, &str)> = map
        .iter()
        .filter(|(k, v)| !k.is_empty() && k.as_str() != v.as_str())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
    let patterns: Vec<String> = pairs.iter().map(|(k, _)| (*k).to_owned()).collect();
    let mut replacements = Vec::with_capacity(pairs.len());
    let mut tail_modes = Vec::with_capacity(pairs.len());
    let mut has_cross_os = false;
    for &(slot_key, client_val) in &pairs {
        let mode = match (
            classify_path_sep_kind(slot_key),
            classify_path_sep_kind(client_val),
        ) {
            (PathSepKind::WinBackslash | PathSepKind::WinForward, PathSepKind::Posix) => {
                TailSepMode::ToPosixSlash
            }
            (PathSepKind::Posix, PathSepKind::WinBackslash) => TailSepMode::ToWinBackslash,
            _ => TailSepMode::None,
        };
        if mode != TailSepMode::None {
            has_cross_os = true;
        }
        tail_modes.push(mode);
        replacements.push(if is_json {
            escape_json_string_fragment(client_val)
        } else {
            client_val.to_owned()
        });
    }
    let ac = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .expect("AhoCorasick build for AttemptIdMap virtual_paths");
    CompiledPathAcTable {
        ac,
        patterns,
        replacements,
        tail_modes,
        has_cross_os,
    }
}

#[inline]
fn is_path_tail_terminator_byte(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b'<'
            | b'>'
            | b')'
            | b']'
            | b'}'
            | b','
            | b';'
            | b':'
    )
}

fn is_unterminated_path_tail(tail: &str, is_json: bool) -> bool {
    if tail.is_empty() {
        return true;
    }
    let bytes = tail.as_bytes();
    // Only hold if the tail immediately continues a path segment (starts with a path separator,
    // or a lone trailing `\` in JSON that might become `\\` in the next chunk).
    let starts_path = if is_json {
        bytes[0] == b'/' || (bytes[0] == b'\\' && (bytes.len() == 1 || bytes[1] == b'\\'))
    } else {
        bytes[0] == b'/' || bytes[0] == b'\\'
    };
    if !starts_path {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_terminator_byte(b) {
            return false;
        }
        if is_json && b == b'\\' {
            if i + 1 == bytes.len() {
                // Lone trailing `\` could be first byte of `\\` in the next chunk.
                return true;
            }
            if bytes[i + 1] == b'\\' {
                i += 2;
                continue;
            }
            // JSON escape sequence like `\n`, `\t`, `\"` terminates the path.
            return false;
        }
        i += 1;
    }
    true
}

fn append_normalized_path_tail(
    rest: &str,
    mode: TailSepMode,
    is_json: bool,
    out: &mut String,
) -> usize {
    if mode == TailSepMode::None || rest.is_empty() {
        return 0;
    }
    let bytes = rest.as_bytes();
    let starts_sep = if is_json {
        bytes[0] == b'/' || (bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
    } else {
        bytes[0] == b'/' || bytes[0] == b'\\'
    };
    if !starts_sep {
        return 0;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_terminator_byte(b) {
            break;
        }
        if is_json {
            if b == b'\\' {
                if bytes.get(i + 1) == Some(&b'\\') {
                    match mode {
                        TailSepMode::ToPosixSlash => out.push('/'),
                        TailSepMode::ToWinBackslash => out.push_str(r"\\"),
                        TailSepMode::None => out.push_str(r"\\"),
                    }
                    i += 2;
                    continue;
                }
                // Non-`\\` JSON escape (e.g. `\n`, `\t`, `\"`) ends the path tail.
                break;
            }
            if b == b'/' {
                match mode {
                    TailSepMode::ToPosixSlash => out.push('/'),
                    TailSepMode::ToWinBackslash => out.push_str(r"\\"),
                    TailSepMode::None => out.push('/'),
                }
                i += 1;
                continue;
            }
        } else if b == b'\\' || b == b'/' {
            match mode {
                TailSepMode::ToPosixSlash => out.push('/'),
                TailSepMode::ToWinBackslash => out.push('\\'),
                TailSepMode::None => out.push(b as char),
            }
            i += 1;
            continue;
        }
        let ch = rest[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    i
}

fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn boundary_after_ok(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_alphanumeric() || c == '_' || c == '-' => false,
        Some('.') => !chars
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-'),
        Some(_) => true,
    }
}

fn is_url_or_mid_word_before(before: &str, matched: &str) -> bool {
    let prev_byte = before.as_bytes().last().copied();
    if matched.len() >= 7 && matched.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        prev_byte.is_some_and(|b| b.is_ascii_alphanumeric())
    } else {
        prev_byte.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
            || ends_with_ignore_ascii_case(before, "http://")
            || ends_with_ignore_ascii_case(before, "https://")
            || ends_with_ignore_ascii_case(before, "ws://")
            || ends_with_ignore_ascii_case(before, "wss://")
    }
}

fn resolve_path_ac_match(
    text: &str,
    table: &CompiledPathAcTable,
    start: usize,
    end: usize,
    pat: usize,
) -> Option<(usize, usize)> {
    let before = &text[..start];
    let matched = &text[start..end];
    if is_url_or_mid_word_before(before, matched) {
        return None;
    }
    if boundary_after_ok(&text[end..]) {
        return Some((pat, end));
    }
    for alt_pat in (pat + 1)..table.patterns.len() {
        let shorter = table.patterns[alt_pat].as_str();
        if shorter.len() >= matched.len() || !matched.starts_with(shorter) {
            continue;
        }
        if is_url_or_mid_word_before(before, shorter) {
            continue;
        }
        let alt_end = start + shorter.len();
        if boundary_after_ok(&text[alt_end..]) {
            return Some((alt_pat, alt_end));
        }
    }
    None
}

fn apply_compiled_path_ac(
    text: &str,
    table: &CompiledPathAcTable,
    is_json: bool,
) -> Option<String> {
    if table.replacements.is_empty() || text.is_empty() {
        return None;
    }
    let mut out: Option<String> = None;
    let mut last = 0usize;
    for m in table.ac.find_iter(text) {
        let start = m.start();
        let end = m.end();
        if start < last {
            continue;
        }
        let Some((chosen_pat, chosen_end)) =
            resolve_path_ac_match(text, table, start, end, m.pattern().as_usize())
        else {
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        buf.push_str(&table.replacements[chosen_pat]);
        let consumed = append_normalized_path_tail(
            &text[chosen_end..],
            table.tail_modes[chosen_pat],
            is_json,
            buf,
        );
        last = chosen_end + consumed;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        Some(buf)
    } else {
        None
    }
}

#[allow(dead_code)]
fn replace_pairs_single_pass(
    haystack: &str,
    map: &HashMap<String, String>,
    hex_word_bounded: bool,
) -> String {
    if map.is_empty() || haystack.is_empty() {
        return haystack.to_owned();
    }
    let mut pairs: Vec<(&str, &str)> = map
        .iter()
        .filter(|(k, _)| {
            !k.is_empty() && k.len() <= haystack.len() && haystack.contains(k.as_str())
        })
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if pairs.is_empty() {
        return haystack.to_owned();
    }
    // Longest needle first so ties at the exact same byte offset always pick the longest prefix.
    pairs.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    let mut last_emit = 0usize;

    while cursor < haystack.len() {
        let mut best: Option<(usize, usize, &str)> = None;
        for &(needle, replacement) in &pairs {
            if cursor + needle.len() > haystack.len() {
                continue;
            }
            if let Some(start) = find_next_needle(haystack, cursor, needle, hex_word_bounded) {
                match best {
                    None => best = Some((start, needle.len(), replacement)),
                    Some((best_start, _, _)) if start < best_start => {
                        best = Some((start, needle.len(), replacement));
                    }
                    _ => {}
                }
            }
        }
        let Some((start, len, replacement)) = best else {
            break;
        };
        out.push_str(&haystack[last_emit..start]);
        out.push_str(replacement);
        cursor = start + len;
        last_emit = cursor;
    }

    if last_emit == 0 {
        return haystack.to_owned();
    }
    out.push_str(&haystack[last_emit..]);
    out
}

/// Copy-on-Write per-attempt draft derived in O(1) from `Arc<NormalizedFlatRequest>`.
///
/// Any mutation in `PlatformPreSanitizer`, `NativeRedactor`, or `Downgrade` model override
/// clones only the touched section into this draft, leaving the shared `Arc<NormalizedFlatRequest>`
/// 100% untouched for clean failover retries onto another slot or another platform.
#[derive(Clone, Debug)]
pub struct AttemptDraft {
    base: Arc<NormalizedFlatRequest>,
    effective_model_override: Option<String>,
    directives_override: Option<Vec<SystemDirective>>,
    items_override: Option<Vec<FlatItem>>,
    tools_override: Option<Vec<FlatToolDef>>,
    tool_choice_override: Option<ToolChoice>,
    params_override: Option<GenerationParams>,
    semantics_override: Option<ProtocolSemantics>,
    passthrough_override: Option<PlatformPassthrough>,
    pub preserve_thinking_signatures: bool,
    /// Optional minimum applied after the paid Anthropic API resolves its thinking budget.
    pub anthropic_output_floor: Option<u32>,
    /// Validated caller working directory detected from the inbound request BEFORE `# Environment`
    /// or `system[]` is stripped by downstream builders.
    pub detected_caller_cwd: Option<String>,
    /// Final outbound `caller_cwd` to pass to CRAG (`Some(virtual_cwd)` when bidirectional path
    /// virtualization rewrote a caller-supplied path, `Some(detected_caller_cwd)` when
    /// virtualization is inactive, or `None` when the caller did not supply a valid `pwd`).
    pub outbound_caller_cwd: Option<String>,
    /// True once the sanitizer has resolved `detected_caller_cwd` / `outbound_caller_cwd` for
    /// this attempt (distinguishing "resolved to None" from "sanitizer not yet run").
    pub caller_cwd_resolved: bool,
    /// True when `outbound_caller_cwd` was virtualized (either via explicit `ctx.virtual_cwd`
    /// or automatic cross-OS derivation `<effective_work_root>/<project_slug>`).
    pub caller_cwd_virtualized: bool,
    /// Client `# Memory` directory forwarded verbatim to a CRAG worker that reports
    /// `caller_paths_verbatim_v1` (vm2api#4806), which writes `# Memory` from it instead of a
    /// slot-derived path, so no reverse alias is needed. `None` for every other target.
    pub outbound_client_memory_dir: Option<String>,
    pub id_map: AttemptIdMap,
    /// Operator positions in the current directives. Read their text only after prefix
    /// replay and redaction. Internal provenance, never part of a wire payload.
    pub gateway_injected_system_indices: Vec<usize>,
}

impl AttemptDraft {
    /// Constructs a fresh, zero-allocation COW view over `base`.
    pub fn from_shared(base: Arc<NormalizedFlatRequest>) -> Self {
        Self {
            base,
            effective_model_override: None,
            directives_override: None,
            items_override: None,
            tools_override: None,
            tool_choice_override: None,
            params_override: None,
            semantics_override: None,
            passthrough_override: None,
            preserve_thinking_signatures: false,
            anthropic_output_floor: None,
            detected_caller_cwd: None,
            outbound_caller_cwd: None,
            caller_cwd_resolved: false,
            caller_cwd_virtualized: false,
            outbound_client_memory_dir: None,
            id_map: AttemptIdMap::new(),
            gateway_injected_system_indices: Vec::new(),
        }
    }

    /// Returns the underlying immutable `Arc<NormalizedFlatRequest>`.
    pub fn shared_base(&self) -> &Arc<NormalizedFlatRequest> {
        &self.base
    }

    /// True if no section has been Copy-on-Write cloned and `id_map` is empty.
    pub fn is_unmodified(&self) -> bool {
        self.effective_model_override.is_none()
            && self.directives_override.is_none()
            && self.items_override.is_none()
            && self.tools_override.is_none()
            && self.tool_choice_override.is_none()
            && self.params_override.is_none()
            && self.semantics_override.is_none()
            && self.passthrough_override.is_none()
            && !self.preserve_thinking_signatures
            && self.anthropic_output_floor.is_none()
            && self.id_map.is_empty()
    }

    pub fn facts(&self) -> &RoutingFacts {
        &self.base.facts
    }

    pub fn effective_model(&self) -> &str {
        self.effective_model_override
            .as_deref()
            .unwrap_or(self.base.facts.requested_model.as_str())
    }

    pub fn set_effective_model(&mut self, model: impl Into<String>) {
        self.effective_model_override = Some(model.into());
    }

    pub fn directives(&self) -> &[SystemDirective] {
        self.directives_override
            .as_deref()
            .unwrap_or(&self.base.directives)
    }

    pub fn directives_mut(&mut self) -> &mut Vec<SystemDirective> {
        self.directives_override
            .get_or_insert_with(|| self.base.directives.clone())
    }

    /// Keep operator provenance aligned when placement or pruning removes a directive.
    pub fn retain_directives_mut(&mut self, mut keep: impl FnMut(&mut SystemDirective) -> bool) {
        let mut indices = std::mem::take(&mut self.gateway_injected_system_indices);
        let mut old = 0;
        let mut new = 0;
        self.directives_mut().retain_mut(|dir| {
            let retained = keep(dir);
            if let Some(index) = indices.iter_mut().find(|i| **i == old) {
                *index = if retained { new } else { usize::MAX };
            }
            old += 1;
            new += usize::from(retained);
            retained
        });
        indices.retain(|i| *i != usize::MAX);
        self.gateway_injected_system_indices = indices;
    }

    pub fn items(&self) -> &[FlatItem] {
        self.items_override.as_deref().unwrap_or(&self.base.items)
    }

    pub fn items_mut(&mut self) -> &mut Vec<FlatItem> {
        self.items_override
            .get_or_insert_with(|| self.base.items.clone())
    }

    pub fn tools(&self) -> &[FlatToolDef] {
        self.tools_override.as_deref().unwrap_or(&self.base.tools)
    }

    pub fn tools_mut(&mut self) -> &mut Vec<FlatToolDef> {
        self.tools_override
            .get_or_insert_with(|| self.base.tools.clone())
    }

    pub fn tool_choice(&self) -> &ToolChoice {
        self.tool_choice_override
            .as_ref()
            .unwrap_or(&self.base.tool_choice)
    }

    pub fn tool_choice_mut(&mut self) -> &mut ToolChoice {
        self.tool_choice_override
            .get_or_insert_with(|| self.base.tool_choice.clone())
    }

    pub fn params(&self) -> &GenerationParams {
        self.params_override.as_ref().unwrap_or(&self.base.params)
    }

    pub fn params_mut(&mut self) -> &mut GenerationParams {
        self.params_override
            .get_or_insert_with(|| self.base.params.clone())
    }

    pub fn semantics(&self) -> &ProtocolSemantics {
        self.semantics_override
            .as_ref()
            .unwrap_or(&self.base.semantics)
    }

    pub fn semantics_mut(&mut self) -> &mut ProtocolSemantics {
        self.semantics_override
            .get_or_insert_with(|| self.base.semantics)
    }

    pub fn passthrough(&self) -> &PlatformPassthrough {
        self.passthrough_override
            .as_ref()
            .unwrap_or(&self.base.passthrough)
    }

    pub fn passthrough_mut(&mut self) -> &mut PlatformPassthrough {
        self.passthrough_override
            .get_or_insert_with(|| self.base.passthrough.clone())
    }

    /// Index of the first `FlatRole::Assistant` item in the current draft view.
    pub fn first_assistant_index(&self) -> Option<usize> {
        self.items()
            .iter()
            .position(|it| it.role == crate::model::FlatRole::Assistant)
    }
}

/// Incremental streaming restorer for virtual slot paths and masked Git SHAs across arbitrary
/// SSE delta chunk boundaries (including fragmented `input_json_delta` tool arguments and
/// cross-OS separator normalization).
#[derive(Clone, Debug, Default)]
pub struct StreamingPathAndShaRestorer {
    buf: String,
}

impl StreamingPathAndShaRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn push(&mut self, chunk: &str, id_map: &AttemptIdMap, is_json_args: bool) -> String {
        if chunk.is_empty() && self.buf.is_empty() {
            return String::new();
        }
        self.buf.push_str(chunk);

        let max_vp_hold = id_map.max_virtual_path_hold_bytes();
        if max_vp_hold > 0 {
            let vp_hold = id_map
                .find_trailing_incomplete_virtual_path_start(&self.buf, max_vp_hold)
                .into_iter()
                .chain(
                    id_map
                        .find_trailing_unterminated_cross_os_virtual_path(&self.buf, is_json_args),
                )
                .min();
            match vp_hold {
                Some(pos) if pos > 0 => {
                    let head = if is_json_args {
                        id_map.restore_virtual_paths_in_json(&self.buf[..pos])
                    } else {
                        id_map.restore_virtual_paths_in_text(&self.buf[..pos])
                    };
                    let tail = self.buf[pos..].to_owned();
                    self.buf.clear();
                    self.buf.push_str(&head);
                    self.buf.push_str(&tail);
                }
                Some(_) => {}
                None => {
                    self.buf = if is_json_args {
                        id_map.restore_virtual_paths_in_json(&self.buf)
                    } else {
                        id_map.restore_virtual_paths_in_text(&self.buf)
                    };
                }
            }
        }

        let mut hold_start: Option<usize> = None;
        let mut merge_hold = |cand: Option<usize>| {
            if let Some(pos) = cand {
                hold_start = Some(match hold_start {
                    Some(cur) => cur.min(pos),
                    None => pos,
                });
            }
        };

        if max_vp_hold > 0 {
            merge_hold(id_map.find_trailing_incomplete_virtual_path_start(&self.buf, max_vp_hold));
            merge_hold(
                id_map.find_trailing_unterminated_cross_os_virtual_path(&self.buf, is_json_args),
            );
        }
        if id_map.has_git_shas() {
            merge_hold(id_map.find_trailing_candidate_git_sha_start(&self.buf));
        }

        let (ready_raw, held_tail) = match hold_start {
            Some(pos) => (self.buf[..pos].to_owned(), self.buf[pos..].to_owned()),
            None => (std::mem::take(&mut self.buf), String::new()),
        };
        self.buf = held_tail;

        if ready_raw.is_empty() {
            return String::new();
        }
        id_map.restore_git_shas_in_text(&ready_raw)
    }

    pub fn flush(&mut self, id_map: &AttemptIdMap, is_json_args: bool) -> String {
        if self.buf.is_empty() {
            return String::new();
        }
        let raw = std::mem::take(&mut self.buf);
        let restored = if is_json_args {
            id_map.restore_virtual_paths_in_json(&raw)
        } else {
            id_map.restore_virtual_paths_in_text(&raw)
        };
        id_map.restore_git_shas_in_text(&restored)
    }
}
