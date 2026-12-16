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

#[derive(Default)]
struct TextRewriteAcCache {
    redactions: Option<Arc<CompiledAcTable>>,
    virtual_paths: Option<Arc<CompiledAcTable>>,
    virtual_paths_json: Option<Arc<CompiledAcTable>>,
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
        !self.virtual_paths.is_empty() || !self.git_shas.is_empty()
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
            if let Some(replaced) = apply_compiled_ac(&cur, &table, false) {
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

    fn get_or_compile_virtual_paths_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.virtual_paths {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_ac_table(&self.virtual_paths.upstream_to_client));
        guard.virtual_paths = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_virtual_paths_json_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.virtual_paths_json {
            return Arc::clone(existing);
        }
        let escaped: HashMap<String, String> = self
            .virtual_paths
            .upstream_to_client
            .iter()
            .map(|(k, v)| {
                let v_json = if v.contains('\\') && !v.contains("\\\\") {
                    v.replace('\\', "\\\\")
                } else {
                    v.clone()
                };
                (k.clone(), v_json)
            })
            .collect();
        let compiled = Arc::new(compile_ac_table(&escaped));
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

    /// Replaces any slot virtual path occurrences in `text` back to client paths.
    pub fn restore_virtual_paths_in_text(&self, text: &str) -> String {
        if self.virtual_paths.upstream_to_client.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_virtual_paths_ac();
        apply_compiled_ac(text, &table, false).unwrap_or_else(|| text.to_owned())
    }

    /// Replaces any slot virtual path occurrences inside raw JSON fragments (e.g. tool call
    /// `partial_json`), escaping single backslashes in restored Windows client paths so the
    /// JSON string remains syntactically valid.
    pub fn restore_virtual_paths_in_json(&self, json_text: &str) -> String {
        if self.virtual_paths.upstream_to_client.is_empty() || json_text.is_empty() {
            return json_text.to_owned();
        }
        let table = self.get_or_compile_virtual_paths_json_ac();
        apply_compiled_ac(json_text, &table, false).unwrap_or_else(|| json_text.to_owned())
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

    /// Maximum byte length of any recorded slot-side `virtual_path` token.
    pub fn max_virtual_path_hold_bytes(&self) -> usize {
        self.virtual_paths
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
    }

    /// True if `tail` is a non-empty strict prefix of any recorded slot `virtual_path`.
    pub fn is_incomplete_virtual_path_prefix(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        self.virtual_paths
            .upstream_to_client
            .keys()
            .any(|k| k.len() > tail.len() && k.starts_with(tail))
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
    pub id_map: AttemptIdMap,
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
            detected_caller_cwd: None,
            outbound_caller_cwd: None,
            caller_cwd_resolved: false,
            caller_cwd_virtualized: false,
            id_map: AttemptIdMap::new(),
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
