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
use std::collections::{HashMap, HashSet};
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

struct CompiledProjectSlugAcTable {
    ac: AhoCorasick,
    patterns: Vec<String>,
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
    pattern_json_depth: Vec<usize>,
    has_cross_os: bool,
    depth: usize,
}

const MAX_JSON_ESCAPE_DEPTH: usize = 3;
type PathTables = [[Option<Arc<CompiledPathAcTable>>; 2]; MAX_JSON_ESCAPE_DEPTH + 1];

#[derive(Default)]
struct TextRewriteAcCache {
    redactions: Option<Arc<CompiledAcTable>>,
    virtual_paths: PathTables,
    project_slug_prefixes: Option<Arc<CompiledProjectSlugAcTable>>,
    tool_dirs: Option<Arc<CompiledAcTable>>,
    brand_aliases: Option<Arc<CompiledAcTable>>,
    git_shas: Option<Arc<CompiledAcTable>>,
}

impl TextRewriteAcCache {
    fn clear_virtual_paths(&mut self) {
        self.virtual_paths = PathTables::default();
    }
}

pub fn tool_prefers_win_forward_slash(tool_name: &str) -> bool {
    tool_name.trim().eq_ignore_ascii_case("bash")
}

#[derive(Default)]
pub struct AttemptIdMap {
    tool_ids: BidirectionalMap,
    tool_names: BidirectionalMap,
    /// Keyed by `(upstream_tool_name_or_wildcard, param_name)`.
    tool_params_to_upstream: HashMap<(String, String), String>,
    tool_params_to_client: HashMap<(String, String), String>,
    virtual_paths: BidirectionalMap,
    /// Slot virtual paths whose client-side separator style is explicitly forward-slash
    /// (e.g. `D:/work` or Git Bash `Shell: bash` Windows drives where `client_path` is bare `D:`).
    virtual_path_forward_slash_slots: HashSet<String>,
    /// Reversible `.claude/projects/<home_slug>` prefix mappings (e.g. `.claude/projects/-home-user`
    /// -> `.claude/projects/-Users-alice`), applied after `virtual_paths` so project/memory slugs
    /// under mapped roots restore even when the exact full slug never appeared inbound.
    project_slug_prefixes: BidirectionalMap,
    /// Reversible third-party tool directory segment mappings (e.g. `.claude/ext/d1` <-> `.cursor`),
    /// applied right after home/drive/WSL path restoration so cross-OS tails are also restored.
    tool_dir_aliases: BidirectionalMap,
    /// Session-scoped reversible brand aliases (e.g. `Claude Code Profile-1` <-> `DeepSeek`).
    brand_aliases: BidirectionalMap,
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
            virtual_path_forward_slash_slots: self.virtual_path_forward_slash_slots.clone(),
            project_slug_prefixes: self.project_slug_prefixes.clone(),
            tool_dir_aliases: self.tool_dir_aliases.clone(),
            brand_aliases: self.brand_aliases.clone(),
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
            && self.virtual_path_forward_slash_slots == other.virtual_path_forward_slash_slots
            && self.project_slug_prefixes == other.project_slug_prefixes
            && self.tool_dir_aliases == other.tool_dir_aliases
            && self.brand_aliases == other.brand_aliases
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
            .field(
                "project_slug_prefixes_count",
                &self.project_slug_prefixes.len(),
            )
            .field("tool_dir_aliases_count", &self.tool_dir_aliases.len())
            .field("brand_aliases_count", &self.brand_aliases.len())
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
            && self.project_slug_prefixes.is_empty()
            && self.project_slug_prefixes.upstream_to_client.is_empty()
            && self.tool_dir_aliases.is_empty()
            && self.tool_dir_aliases.upstream_to_client.is_empty()
            && self.brand_aliases.is_empty()
            && self.brand_aliases.upstream_to_client.is_empty()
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
            || !self.project_slug_prefixes.is_empty()
            || !self.project_slug_prefixes.upstream_to_client.is_empty()
            || !self.tool_dir_aliases.is_empty()
            || !self.tool_dir_aliases.upstream_to_client.is_empty()
            || !self.brand_aliases.is_empty()
            || !self.brand_aliases.upstream_to_client.is_empty()
            || !self.git_shas.is_empty()
    }

    // --- Tool Parameter Names (e.g. Gemini agy bridge `toolSummary` collision avoidance) ---

    #[cfg(test)]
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

    /// Fast O(1) check whether any text-level rewrite (virtual paths, tool dirs, brand aliases,
    /// Git SHAs, or redactions) is registered. Tool-ID / tool-name mappings and `tool_id_seed` do
    /// NOT trigger text scans.
    #[inline]
    pub fn has_text_rewrites(&self) -> bool {
        !self.virtual_paths.is_empty()
            || !self.virtual_paths.upstream_to_client.is_empty()
            || !self.project_slug_prefixes.is_empty()
            || !self.project_slug_prefixes.upstream_to_client.is_empty()
            || !self.tool_dir_aliases.is_empty()
            || !self.tool_dir_aliases.upstream_to_client.is_empty()
            || !self.brand_aliases.is_empty()
            || !self.brand_aliases.upstream_to_client.is_empty()
            || !self.git_shas.is_empty()
            || !self.redaction_placeholder_to_secret.is_empty()
    }

    /// Zero-copy text restoration for streaming deltas. Returns `Cow::Borrowed(text)` when no
    /// text rewrites are registered or no pattern matches in `text`.
    pub fn restore_mapped_text_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.restore_mapped_text_cow_with_json_detection(text, false)
    }

    /// Zero-copy restoration for model text responses. Embedded JSON string values use JSON
    /// escaping for restored Windows separators while ordinary prose keeps its original form.
    pub fn restore_mapped_text_cow_for_response<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.restore_mapped_text_cow_with_json_detection(text, true)
    }

    fn restore_mapped_text_cow_with_json_detection<'a>(
        &self,
        text: &'a str,
        detect_embedded_json: bool,
    ) -> Cow<'a, str> {
        if text.is_empty() || !self.has_text_rewrites() {
            return Cow::Borrowed(text);
        }
        let mut cur: Cow<'a, str> = Cow::Borrowed(text);
        if !self.redaction_placeholder_to_secret.is_empty() {
            let table = self.get_or_compile_redaction_ac();
            if let Some(replaced) = apply_compiled_ac(&cur, &table, ReplacementContext::Text) {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.virtual_paths.upstream_to_client.is_empty()
            || !self.project_slug_prefixes.upstream_to_client.is_empty()
        {
            let replaced = if detect_embedded_json {
                self.restore_virtual_paths_in_response_text(&cur)
            } else {
                let (mut next, protected_spans) =
                    if !self.virtual_paths.upstream_to_client.is_empty() {
                        let table = self.get_or_compile_virtual_paths_ac_with_style(0, false);
                        let (replaced, spans) =
                            apply_compiled_path_ac_with_prefix_and_spans("", &cur, &table);
                        (replaced.unwrap_or_else(|| cur.to_string()), spans)
                    } else {
                        (cur.to_string(), Vec::new())
                    };
                if !self.project_slug_prefixes.upstream_to_client.is_empty() {
                    let table = self.get_or_compile_project_slug_prefixes_ac();
                    if let Some(slug_replaced) = apply_compiled_project_slug_prefix_ac(
                        "",
                        &next,
                        &table,
                        false,
                        &protected_spans,
                    ) {
                        next = slug_replaced;
                    }
                }
                next
            };
            if replaced != cur {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.tool_dir_aliases.upstream_to_client.is_empty() {
            let table = self.get_or_compile_tool_dirs_ac();
            if let Some(replaced) = apply_compiled_tool_dir_ac(&cur, &table, 0, false) {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.git_shas.upstream_to_client.is_empty() {
            let table = self.get_or_compile_git_shas_ac();
            if let Some(replaced) = apply_compiled_ac(&cur, &table, ReplacementContext::GitSha) {
                cur = Cow::Owned(replaced);
            }
        }
        if !self.brand_aliases.upstream_to_client.is_empty() {
            let table = self.get_or_compile_brand_aliases_ac();
            if let Some(replaced) = apply_compiled_brand_ac(&cur, &table, false) {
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

    fn get_or_compile_virtual_paths_ac_with_style(
        &self,
        depth: usize,
        force_win_forward_slash: bool,
    ) -> Arc<CompiledPathAcTable> {
        let mut guard = self.ac_cache.lock();
        let slot = &mut guard.virtual_paths[depth][usize::from(force_win_forward_slash)];
        if let Some(ref existing) = *slot {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_path_ac_table(
            &self.virtual_paths.upstream_to_client,
            &self.virtual_path_forward_slash_slots,
            depth,
            force_win_forward_slash,
        ));
        *slot = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_project_slug_prefixes_ac(&self) -> Arc<CompiledProjectSlugAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.project_slug_prefixes {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_project_slug_ac_table(
            &self.project_slug_prefixes.upstream_to_client,
        ));
        guard.project_slug_prefixes = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_tool_dirs_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.tool_dirs {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_ac_table(&self.tool_dir_aliases.upstream_to_client));
        guard.tool_dirs = Some(Arc::clone(&compiled));
        compiled
    }

    fn get_or_compile_brand_aliases_ac(&self) -> Arc<CompiledAcTable> {
        let mut guard = self.ac_cache.lock();
        if let Some(ref existing) = guard.brand_aliases {
            return Arc::clone(existing);
        }
        let compiled = Arc::new(compile_ac_table(&self.brand_aliases.upstream_to_client));
        guard.brand_aliases = Some(Arc::clone(&compiled));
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

    /// Records a reversible `.claude/projects/<root_slug>` prefix mapping (e.g.
    /// `"-Users-alice"` <-> `"-home-user"`, `"C--Users-alice"` <-> `"-home-user"`, or
    /// `"D-"` <-> `"-home-user-drives-d"`), registering POSIX and nested JSON-escaped backslash
    /// forms so unrecorded child/worktree memory slugs restore cleanly.
    pub fn record_project_slug_prefix(
        &mut self,
        client_root_slug: impl Into<String>,
        slot_root_slug: impl Into<String>,
    ) {
        let c = client_root_slug.into();
        let u = slot_root_slug.into();
        if c.is_empty()
            || u.is_empty()
            || c == u
            || c.contains(['/', '\\'])
            || u.contains(['/', '\\'])
        {
            return;
        }
        self.project_slug_prefixes.insert(
            format!(".claude/projects/{c}"),
            format!(".claude/projects/{u}"),
        );
        self.insert_project_slug_prefix_backslash_aliases(&c, &u);
        self.ac_cache.get_mut().project_slug_prefixes = None;
    }

    /// Records a reverse-only `.claude/projects/<slot_root_slug>` prefix alias (e.g. lowercase
    /// Windows drive letter `c--Users-slot` -> `-Users-alice`) without clobbering the forward map.
    pub fn record_project_slug_prefix_alias(
        &mut self,
        slot_root_slug: impl Into<String>,
        client_root_slug: impl Into<String>,
    ) {
        let u = slot_root_slug.into();
        let c = client_root_slug.into();
        if c.is_empty()
            || u.is_empty()
            || c == u
            || c.contains(['/', '\\'])
            || u.contains(['/', '\\'])
        {
            return;
        }
        self.project_slug_prefixes
            .upstream_to_client
            .entry(format!(".claude/projects/{u}"))
            .or_insert_with(|| format!(".claude/projects/{c}"));
        self.insert_project_slug_prefix_backslash_aliases(&c, &u);
        self.ac_cache.get_mut().project_slug_prefixes = None;
    }

    fn insert_project_slug_prefix_backslash_aliases(
        &mut self,
        client_root_slug: &str,
        slot_root_slug: &str,
    ) {
        for depth in 0..=MAX_JSON_ESCAPE_DEPTH {
            let bs = "\\".repeat(1usize << depth);
            self.project_slug_prefixes
                .upstream_to_client
                .entry(format!(".claude{bs}projects{bs}{slot_root_slug}"))
                .or_insert_with(|| format!(".claude{bs}projects{bs}{client_root_slug}"));
        }
    }

    /// Records a bidirectional third-party tool directory segment mapping (e.g. `.cursor` <->
    /// `.claude/ext/d1`, `.gemini/antigravity` <-> `.claude/ext/d2`), automatically registering
    /// POSIX, Windows backslash, and JSON double-backslash reverse aliases.
    pub fn record_tool_dir_mapping(
        &mut self,
        client_dir: impl Into<String>,
        slot_dir: impl Into<String>,
    ) {
        let c = client_dir.into();
        let u = slot_dir.into();
        if c.is_empty() || u.is_empty() || c == u {
            return;
        }
        let c_posix = c.replace('\\', "/");
        let u_posix = u.replace('\\', "/");
        self.tool_dir_aliases
            .insert(c_posix.clone(), u_posix.clone());
        let u_bs = u_posix.replace('/', "\\");
        let c_bs = c_posix.replace('/', "\\");
        if u_bs != u_posix {
            self.tool_dir_aliases
                .upstream_to_client
                .entry(u_bs.clone())
                .or_insert_with(|| c_bs.clone());
        }
        let u_json_bs = u_bs.replace('\\', "\\\\");
        if u_json_bs != u_bs && u_json_bs != u_posix {
            self.tool_dir_aliases
                .upstream_to_client
                .entry(u_json_bs)
                .or_insert(c_bs);
        }
        self.ac_cache.get_mut().tool_dirs = None;
    }

    pub fn has_tool_dir_aliases(&self) -> bool {
        !self.tool_dir_aliases.upstream_to_client.is_empty()
    }

    // --- Reversible Brand Aliases ---

    pub fn record_brand_alias(
        &mut self,
        original_brand: impl Into<String>,
        outbound_alias: impl Into<String>,
    ) {
        let orig = original_brand.into();
        let alias = outbound_alias.into();
        if orig.is_empty() || alias.is_empty() || orig == alias {
            return;
        }
        self.brand_aliases.insert(orig, alias);
        self.ac_cache.get_mut().brand_aliases = None;
    }

    pub fn has_brand_aliases(&self) -> bool {
        !self.brand_aliases.upstream_to_client.is_empty()
    }

    pub fn alias_for_brand<'a>(&'a self, original_brand: &'a str) -> Option<&'a str> {
        self.brand_aliases
            .client_to_upstream
            .get(original_brand)
            .map(String::as_str)
    }

    pub fn brand_for_alias<'a>(&'a self, outbound_alias: &'a str) -> Option<&'a str> {
        self.brand_aliases
            .upstream_to_client
            .get(outbound_alias)
            .map(String::as_str)
    }

    pub fn restore_brand_aliases_in_text(&self, text: &str) -> String {
        if self.brand_aliases.upstream_to_client.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_brand_aliases_ac();
        apply_compiled_brand_ac(text, &table, false).unwrap_or_else(|| text.to_owned())
    }

    pub fn restore_brand_aliases_in_json(&self, json_text: &str) -> String {
        if self.brand_aliases.upstream_to_client.is_empty() || json_text.is_empty() {
            return json_text.to_owned();
        }
        let table = self.get_or_compile_brand_aliases_ac();
        apply_compiled_brand_ac(json_text, &table, true).unwrap_or_else(|| json_text.to_owned())
    }

    pub fn max_brand_alias_hold_bytes(&self) -> usize {
        self.brand_aliases
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0)
    }

    /// Finds the earliest byte offset in `text` starting a trailing candidate brand alias
    /// (prefix or exact match at chunk end, so longer aliases like `Claude Code Profile-1`
    /// or trailing word characters are resolved cleanly before emitting).
    pub fn find_trailing_incomplete_brand_alias_start(&self, text: &str) -> Option<usize> {
        let max_hold = self.max_brand_alias_hold_bytes();
        if text.is_empty() || max_hold == 0 {
            return None;
        }
        let mut scan_start = text.len().saturating_sub(max_hold);
        while scan_start < text.len() && !text.is_char_boundary(scan_start) {
            scan_start += 1;
        }
        for (rel, _) in text[scan_start..].char_indices() {
            let cand = scan_start + rel;
            if !brand_boundary_before_ok(&text[..cand]) {
                continue;
            }
            let tail = &text[cand..];
            if self
                .brand_aliases
                .upstream_to_client
                .keys()
                .any(|k| k.len() >= tail.len() && k.starts_with(tail))
            {
                return Some(cand);
            }
        }
        None
    }

    pub fn record_path_mapping(
        &mut self,
        client_path: impl Into<String>,
        slot_virtual_path: impl Into<String>,
    ) {
        self.virtual_paths.insert(client_path, slot_virtual_path);
        self.ac_cache.get_mut().clear_virtual_paths();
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
        self.ac_cache.get_mut().clear_virtual_paths();
    }

    /// Marks `slot_virtual_path` as restoring to forward-slash separators even when its mapped
    /// client root is a bare 2-character Windows drive (`D:`), preserving forward-slash / Git Bash
    /// paths like `D:/work/repo`.
    pub fn mark_virtual_path_forward_slash(&mut self, slot_virtual_path: impl Into<String>) {
        let u = slot_virtual_path.into();
        if u.is_empty() {
            return;
        }
        self.virtual_path_forward_slash_slots.insert(u);
        self.ac_cache.get_mut().clear_virtual_paths();
    }

    #[cfg(test)]
    pub(crate) fn cached_virtual_path_tables(&self) -> (bool, bool, bool, bool) {
        let guard = self.ac_cache.lock();
        (
            guard.virtual_paths[0][0].is_some(),
            guard.virtual_paths[0][1].is_some(),
            guard.virtual_paths[1][0].is_some(),
            guard.virtual_paths[1][1].is_some(),
        )
    }

    #[cfg(test)]
    pub fn to_slot_path<'a>(&'a self, client_path: &'a str) -> &'a str {
        self.virtual_paths.to_upstream(client_path)
    }

    pub fn to_client_path<'a>(&'a self, slot_path: &'a str) -> &'a str {
        self.virtual_paths.to_client(slot_path)
    }

    pub fn restore_virtual_paths_in_text(&self, text: &str) -> String {
        self.restore_virtual_paths_in_text_with_prefix_and_style("", text, false)
    }

    pub fn restore_virtual_paths_in_text_with_style(
        &self,
        text: &str,
        force_win_forward_slash: bool,
    ) -> String {
        if !force_win_forward_slash && text.contains(['{', '[']) {
            return self.restore_virtual_paths_in_response_text(text);
        }
        self.restore_virtual_paths_in_text_with_prefix_and_style("", text, force_win_forward_slash)
    }

    pub fn restore_virtual_paths_in_text_with_prefix(
        &self,
        prev_context: &str,
        text: &str,
    ) -> String {
        self.restore_virtual_paths_in_text_with_prefix_and_style(prev_context, text, false)
    }

    pub fn restore_virtual_paths_in_text_with_prefix_and_style(
        &self,
        prev_context: &str,
        text: &str,
        force_win_forward_slash: bool,
    ) -> String {
        self.restore_paths_at_depth(prev_context, text, 0, force_win_forward_slash)
    }

    fn restore_paths_at_depth(
        &self,
        prev_context: &str,
        text: &str,
        depth: usize,
        force_win_forward_slash: bool,
    ) -> String {
        if (self.virtual_paths.upstream_to_client.is_empty()
            && self.project_slug_prefixes.upstream_to_client.is_empty()
            && self.tool_dir_aliases.upstream_to_client.is_empty())
            || text.is_empty()
        {
            return text.to_owned();
        }
        let (mut cur, protected_spans) = if !self.virtual_paths.upstream_to_client.is_empty() {
            let table =
                self.get_or_compile_virtual_paths_ac_with_style(depth, force_win_forward_slash);
            let (replaced, spans) =
                apply_compiled_path_ac_with_prefix_and_spans(prev_context, text, &table);
            (replaced.unwrap_or_else(|| text.to_owned()), spans)
        } else {
            (text.to_owned(), Vec::new())
        };
        if !self.project_slug_prefixes.upstream_to_client.is_empty() {
            let table = self.get_or_compile_project_slug_prefixes_ac();
            if let Some(replaced) = apply_compiled_project_slug_prefix_ac(
                prev_context,
                &cur,
                &table,
                depth > 0,
                &protected_spans,
            ) {
                cur = replaced;
            }
        }
        if !self.tool_dir_aliases.upstream_to_client.is_empty() {
            let table = self.get_or_compile_tool_dirs_ac();
            if let Some(replaced) =
                apply_compiled_tool_dir_ac(&cur, &table, depth, force_win_forward_slash)
            {
                cur = replaced;
            }
        }
        cur
    }

    fn restore_virtual_paths_in_response_text(&self, text: &str) -> String {
        let mut restorer = ResponseTextPathRestorer::new();
        let mut restored = restorer.push(text, self);
        restored.push_str(&restorer.flush(self));
        restored
    }

    pub fn restore_virtual_paths_in_json(&self, json_text: &str) -> String {
        self.restore_virtual_paths_in_json_with_prefix_and_style("", json_text, false)
    }

    pub fn restore_virtual_paths_in_json_with_style(
        &self,
        json_text: &str,
        force_win_forward_slash: bool,
    ) -> String {
        self.restore_virtual_paths_in_json_with_prefix_and_style(
            "",
            json_text,
            force_win_forward_slash,
        )
    }

    pub fn restore_virtual_paths_in_json_with_prefix(
        &self,
        prev_context: &str,
        json_text: &str,
    ) -> String {
        self.restore_virtual_paths_in_json_with_prefix_and_style(prev_context, json_text, false)
    }

    pub fn restore_virtual_paths_in_json_with_prefix_and_style(
        &self,
        prev_context: &str,
        json_text: &str,
        force_win_forward_slash: bool,
    ) -> String {
        if !json_text.contains('\\')
            || (self.virtual_paths.upstream_to_client.is_empty()
                && self.project_slug_prefixes.upstream_to_client.is_empty()
                && self.tool_dir_aliases.upstream_to_client.is_empty())
        {
            return self.restore_paths_at_depth(
                prev_context,
                json_text,
                1,
                force_win_forward_slash,
            );
        }
        let mut restorer = JsonPathStreamRestorer::default();
        restorer.prev_context.push_str(prev_context);
        let mut restored = restorer.push(json_text, self, force_win_forward_slash);
        restored.push_str(&restorer.flush(self, force_win_forward_slash));
        restored
    }

    pub fn find_trailing_unterminated_cross_os_virtual_path(
        &self,
        text: &str,
        is_json: bool,
    ) -> Option<usize> {
        self.find_trailing_unterminated_cross_os_virtual_path_with_prefix_and_style(
            "", text, is_json, false,
        )
    }

    pub fn find_trailing_unterminated_cross_os_virtual_path_with_prefix(
        &self,
        prev_context: &str,
        text: &str,
        is_json: bool,
    ) -> Option<usize> {
        self.find_trailing_unterminated_cross_os_virtual_path_with_prefix_and_style(
            prev_context,
            text,
            is_json,
            false,
        )
    }

    pub fn find_trailing_unterminated_cross_os_virtual_path_with_prefix_and_style(
        &self,
        prev_context: &str,
        text: &str,
        is_json: bool,
        force_win_forward_slash: bool,
    ) -> Option<usize> {
        self.unterminated_path_at_depth(
            prev_context,
            text,
            usize::from(is_json),
            force_win_forward_slash,
        )
    }

    fn unterminated_path_at_depth(
        &self,
        prev_context: &str,
        text: &str,
        depth: usize,
        force_win_forward_slash: bool,
    ) -> Option<usize> {
        if self.virtual_paths.upstream_to_client.is_empty() || text.is_empty() {
            return None;
        }
        let table = self.get_or_compile_virtual_paths_ac_with_style(depth, force_win_forward_slash);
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
            let Some((pat, chosen_end)) = resolve_path_ac_match_with_prefix(
                prev_context,
                text,
                &table,
                abs_start,
                abs_end,
                m.pattern().as_usize(),
                depth > 0,
            ) else {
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
            let depth = depth.max(table.pattern_json_depth[pat]);
            if is_unterminated_path_tail(tail, depth) {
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
        apply_compiled_ac(text, &table, ReplacementContext::GitSha)
            .unwrap_or_else(|| text.to_owned())
    }

    /// Finds the earliest byte offset in `text` that begins a trailing incomplete virtual-path
    /// prefix (or exact match followed by `.`), bounded by `max_hold`.
    ///
    /// Never returns a split offset strictly inside an earlier complete virtual-path match (for
    /// example splitting `"file:///home/techacc/"` at `"/home/techacc/"` when a longer
    /// `"/home/techacc/.claude/..."` key exists without a matching `"file://"` alias); instead it
    /// backs up to the enclosing match's start so the full match stays intact until resolved.
    pub fn find_trailing_incomplete_virtual_path_start(
        &self,
        text: &str,
        max_hold: usize,
    ) -> Option<usize> {
        if text.is_empty() || max_hold == 0 {
            return None;
        }
        let bytes = text.as_bytes();
        let last = bytes[bytes.len() - 1];
        let window = bytes.len().min(max_hold.saturating_add(1));
        let mut longest = 0;
        for (key, allow_dot) in self
            .virtual_paths
            .upstream_to_client
            .keys()
            .map(|k| (k, true))
            .chain(
                self.project_slug_prefixes
                    .upstream_to_client
                    .keys()
                    .map(|k| (k, true)),
            )
            .chain(
                self.tool_dir_aliases
                    .upstream_to_client
                    .keys()
                    .map(|k| (k, false)),
            )
        {
            let key = key.as_bytes();
            if allow_dot
                && last == b'.'
                && key.len() < window
                && bytes[..bytes.len() - 1].ends_with(key)
            {
                longest = longest.max(key.len() + 1);
                continue;
            }
            for end in (longest..key.len().min(window)).rev() {
                if key[end] == last && bytes.ends_with(&key[..=end]) {
                    longest = end + 1;
                    break;
                }
            }
        }
        if longest == 0 {
            return None;
        }
        let mut pos = bytes.len() - longest;
        let max_backtrack_hold = max_hold.saturating_mul(2).saturating_add(2);
        while pos > 0 {
            let prev_pos = pos;
            let boundary_ambiguous_at_pos = bytes[pos..]
                .first()
                .is_some_and(|&b| b == b'.' || b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            let mut ac_start = pos.saturating_sub(max_hold);
            while ac_start < pos && !text.is_char_boundary(ac_start) {
                ac_start += 1;
            }
            let should_backup = |abs_start: usize, abs_end: usize| -> bool {
                let needs_backup =
                    abs_end > prev_pos || (abs_end == prev_pos && boundary_ambiguous_at_pos);
                needs_backup && bytes.len() - abs_start <= max_backtrack_hold
            };
            if !self.virtual_paths.upstream_to_client.is_empty() {
                let table = self.get_or_compile_virtual_paths_ac_with_style(0, false);
                for m in table.ac.find_iter(&text[ac_start..]) {
                    let abs_start = ac_start + m.start();
                    let abs_end = ac_start + m.end();
                    if abs_start >= pos {
                        break;
                    }
                    if should_backup(abs_start, abs_end) {
                        pos = abs_start;
                        break;
                    }
                }
            }
            if pos == prev_pos && !self.project_slug_prefixes.upstream_to_client.is_empty() {
                let table = self.get_or_compile_project_slug_prefixes_ac();
                for m in table.ac.find_iter(&text[ac_start..]) {
                    let abs_start = ac_start + m.start();
                    let abs_end = ac_start + m.end();
                    if abs_start >= pos {
                        break;
                    }
                    if should_backup(abs_start, abs_end) {
                        pos = abs_start;
                        break;
                    }
                }
            }
            if pos == prev_pos && !self.tool_dir_aliases.upstream_to_client.is_empty() {
                let table = self.get_or_compile_tool_dirs_ac();
                for m in table.ac.find_iter(&text[ac_start..]) {
                    let abs_start = ac_start + m.start();
                    let abs_end = ac_start + m.end();
                    if abs_start >= pos {
                        break;
                    }
                    if should_backup(abs_start, abs_end) {
                        pos = abs_start;
                        break;
                    }
                }
            }
            if pos == prev_pos {
                break;
            }
        }
        Some(pos)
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

    /// Maximum byte length of any recorded slot-side `virtual_path`, `project_slug_prefix`, or
    /// `tool_dir` token.
    pub fn max_virtual_path_hold_bytes(&self) -> usize {
        let vp = self
            .virtual_paths
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0);
        let psp = self
            .project_slug_prefixes
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0);
        let td = self
            .tool_dir_aliases
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0);
        vp.max(psp).max(td)
    }

    /// True if `tail` equals or is a non-empty prefix of any recorded slot `virtual_path`,
    /// `project_slug_prefix`, or `tool_dir` alias (or an exact `virtual_path` /
    /// `project_slug_prefix` followed by a lone `.`, whose boundary depends on the next byte).
    pub fn is_incomplete_virtual_path_prefix(&self, tail: &str) -> bool {
        if tail.is_empty() {
            return false;
        }
        let exact_dot = tail.strip_suffix('.');
        self.virtual_paths.upstream_to_client.keys().any(|k| {
            (k.len() >= tail.len() && k.starts_with(tail))
                || exact_dot.is_some_and(|without_dot| k == without_dot)
        }) || self
            .project_slug_prefixes
            .upstream_to_client
            .keys()
            .any(|k| {
                (k.len() >= tail.len() && k.starts_with(tail))
                    || exact_dot.is_some_and(|without_dot| k == without_dot)
            })
            || self
                .tool_dir_aliases
                .upstream_to_client
                .keys()
                .any(|k| k.len() >= tail.len() && k.starts_with(tail))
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

    /// Maximum byte length of any recorded slot-side `virtual_path`, `tool_dir`, `git_sha`, or
    /// `brand_alias` token.
    pub fn max_slot_token_hold_bytes(&self) -> usize {
        let max_vp = self.max_virtual_path_hold_bytes();
        let max_sha = self
            .git_shas
            .upstream_to_client
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(0);
        let max_brand = self.max_brand_alias_hold_bytes();
        max_vp.max(max_sha).max(max_brand)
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

    /// Restore tokens in a streamed JSON string without escaping surrounding syntax.
    pub fn unmask_redacted_json_fragment(&self, text: &str) -> String {
        if !self.has_redactions() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_redaction_ac();
        apply_compiled_ac(text, &table, ReplacementContext::JsonString)
            .unwrap_or_else(|| text.to_owned())
    }

    /// Restores all recorded redaction placeholders inside a completed text chunk.
    pub fn unmask_redacted_text(&self, text: &str) -> String {
        if self.redaction_placeholder_to_secret.is_empty() || text.is_empty() {
            return text.to_owned();
        }
        let table = self.get_or_compile_redaction_ac();
        apply_compiled_ac(text, &table, ReplacementContext::Text).unwrap_or_else(|| text.to_owned())
    }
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

enum ReplacementContext {
    Text,
    GitSha,
    JsonString,
}

fn apply_compiled_ac(
    text: &str,
    table: &CompiledAcTable,
    context: ReplacementContext,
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
        if matches!(context, ReplacementContext::GitSha) {
            let prev_is_hex = start > 0 && bytes[start - 1].is_ascii_hexdigit();
            let next_is_hex = end < bytes.len() && bytes[end].is_ascii_hexdigit();
            if prev_is_hex || next_is_hex {
                continue;
            }
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        let replacement = &table.replacements[m.pattern().as_usize()];
        if matches!(context, ReplacementContext::JsonString) {
            buf.push_str(&escape_json_string_fragment(replacement));
        } else {
            buf.push_str(replacement);
        }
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
        return PathSepKind::Posix;
    }
    if path.starts_with(r".claude\") {
        return PathSepKind::WinBackslash;
    }
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return PathSepKind::WinBackslash;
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

fn escape_path(mut path: Cow<'_, str>, depth: usize) -> String {
    for _ in 0..depth {
        path = Cow::Owned(escape_json_string_fragment(&path));
    }
    path.into_owned()
}

fn json_escape_depth_of_win_path(path: &str) -> usize {
    let b = path.as_bytes();
    let bs_start = if b.len() >= 4 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        2
    } else if path.starts_with(r"\\") {
        0
    } else if path.starts_with(r".claude\") {
        ".claude".len()
    } else {
        return 0;
    };
    let mut run = 0usize;
    while bs_start + run < b.len() && b[bs_start + run] == b'\\' {
        run += 1;
    }
    let base = if bs_start == 0 { 2 } else { 1 };
    if run >= base * 8 {
        3
    } else if run >= base * 4 {
        2
    } else if run >= base * 2 {
        1
    } else {
        0
    }
}

fn is_json_escaped_win_path(path: &str) -> bool {
    json_escape_depth_of_win_path(path) > 0
}

fn brand_boundary_before_ok(before: &str) -> bool {
    before
        .as_bytes()
        .last()
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'/' | b'\\'))
}

fn brand_boundary_after_ok(after: &str) -> bool {
    after
        .as_bytes()
        .first()
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'-'))
}

fn apply_compiled_brand_ac(text: &str, table: &CompiledAcTable, is_json: bool) -> Option<String> {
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
        if !brand_boundary_before_ok(&text[..start]) || !brand_boundary_after_ok(&text[end..]) {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        let replacement = &table.replacements[m.pattern().as_usize()];
        if is_json {
            buf.push_str(&escape_json_string_fragment(replacement));
        } else {
            buf.push_str(replacement);
        }
        last = end;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        Some(buf)
    } else {
        None
    }
}

fn compile_project_slug_ac_table(map: &HashMap<String, String>) -> CompiledProjectSlugAcTable {
    let mut pairs: Vec<(&str, &str)> = map
        .iter()
        .filter(|(k, v)| !k.is_empty() && k.as_str() != v.as_str())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
    let patterns: Vec<String> = pairs.iter().map(|(k, _)| (*k).to_owned()).collect();
    let replacements: Vec<String> = pairs.iter().map(|(_, v)| (*v).to_owned()).collect();
    let ac = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .expect("AhoCorasick build for AttemptIdMap project_slug_prefixes");
    CompiledProjectSlugAcTable {
        ac,
        patterns,
        replacements,
    }
}

fn project_slug_prefix_boundary_before_ok(
    prev_context: &str,
    local_before: &str,
    is_json: bool,
) -> bool {
    let before: Cow<'_, str> =
        if prev_context.is_empty() || slice_has_token_delimiter(local_before, is_json) {
            Cow::Borrowed(local_before)
        } else {
            let mut combined = String::with_capacity(prev_context.len() + local_before.len());
            combined.push_str(prev_context);
            combined.push_str(local_before);
            Cow::Owned(combined)
        };
    if ends_with_unicode_delimiter_escape(&before) || ends_with_json_whitespace_escape(&before) {
        return true;
    }
    if before_starts_remote_url(&before) {
        return false;
    }
    before
        .as_bytes()
        .last()
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'-' | b'.'))
}

fn project_slug_prefix_boundary_after_ok(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some('-') => true,
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => false,
        Some('.') => !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        Some(_) => true,
    }
}

fn apply_compiled_project_slug_prefix_ac(
    prev_context: &str,
    text: &str,
    table: &CompiledProjectSlugAcTable,
    is_json: bool,
    protected_spans: &[std::ops::Range<usize>],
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
        let pat = m.pattern().as_usize();
        let matched = &text[start..end];
        let pat_is_json = is_json || is_json_escaped_win_path(matched);
        if !project_slug_prefix_boundary_before_ok(prev_context, &text[..start], pat_is_json) {
            continue;
        }
        let resolved = if project_slug_prefix_boundary_after_ok(&text[end..]) {
            Some((pat, end))
        } else {
            let mut fallback = None;
            for alt_pat in (pat + 1)..table.patterns.len() {
                let shorter = table.patterns[alt_pat].as_str();
                if shorter.len() >= matched.len() || !matched.starts_with(shorter) {
                    continue;
                }
                let alt_end = start + shorter.len();
                if project_slug_prefix_boundary_after_ok(&text[alt_end..]) {
                    fallback = Some((alt_pat, alt_end));
                    break;
                }
            }
            fallback
        };
        let Some((chosen_pat, chosen_end)) = resolved else {
            continue;
        };
        if protected_spans
            .iter()
            .any(|span| start < span.end && chosen_end > span.start)
        {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        buf.push_str(&table.replacements[chosen_pat]);
        last = chosen_end;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        Some(buf)
    } else {
        None
    }
}

fn tool_dir_boundary_before_ok(before: &str) -> bool {
    if ends_with_unicode_delimiter_escape(before) || ends_with_json_whitespace_escape(before) {
        return true;
    }
    before
        .as_bytes()
        .last()
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'-' | b'.'))
}

fn apply_compiled_tool_dir_ac(
    text: &str,
    table: &CompiledAcTable,
    depth: usize,
    force_win_forward_slash: bool,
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
        if !tool_dir_boundary_before_ok(&text[..start]) || !boundary_after_ok(&text[end..]) {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        let raw_replacement = &table.replacements[m.pattern().as_usize()];
        let replacement: Cow<'_, str> = if force_win_forward_slash && raw_replacement.contains('\\')
        {
            Cow::Owned(raw_replacement.replace('\\', "/"))
        } else {
            Cow::Borrowed(raw_replacement.as_str())
        };
        let matched = &text[start..end];
        if depth > 0 || matched.contains(r"\\") {
            buf.push_str(&escape_path(replacement, depth.max(1)));
        } else {
            buf.push_str(&replacement);
        }
        last = end;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        Some(buf)
    } else {
        None
    }
}

/// True iff `before` ends with a JSON/HTML Unicode escape for a delimiter character
/// (`\u003c` `<`, `\u003e` `>`, `\u0022` `"`, `\u0027` `'`, `\u0026` `&`, `\u0028` `(`,
/// `\u0029` `)`, `\u0060` `` ` ``, `\u0020` ` `, `\u000a` `\n`, `\u000d` `\r`, `\u0009` `\t`).
#[inline]
fn is_unicode_delimiter_escape_bytes(bytes: &[u8]) -> bool {
    if bytes.len() != 6 || bytes[0] != b'\\' || !matches!(bytes[1], b'u' | b'U') {
        return false;
    }
    let hex = &bytes[2..6];
    matches!(
        [
            hex[0].to_ascii_lowercase(),
            hex[1].to_ascii_lowercase(),
            hex[2].to_ascii_lowercase(),
            hex[3].to_ascii_lowercase(),
        ],
        [b'0', b'0', b'3', b'c']
            | [b'0', b'0', b'3', b'e']
            | [b'0', b'0', b'2', b'2']
            | [b'0', b'0', b'2', b'7']
            | [b'0', b'0', b'2', b'6']
            | [b'0', b'0', b'2', b'8']
            | [b'0', b'0', b'2', b'9']
            | [b'0', b'0', b'6', b'0']
            | [b'0', b'0', b'2', b'0']
            | [b'0', b'0', b'0', b'a']
            | [b'0', b'0', b'0', b'd']
            | [b'0', b'0', b'0', b'9']
    )
}

pub fn ends_with_unicode_delimiter_escape(before: &str) -> bool {
    let b = before.as_bytes();
    if b.len() < 6 {
        return false;
    }
    is_unicode_delimiter_escape_bytes(&b[b.len() - 6..])
}

/// True iff `s` starts with a JSON/HTML Unicode escape for a delimiter character.
pub fn starts_with_unicode_delimiter_escape(s: &str) -> bool {
    let b = s.as_bytes();
    b.get(..6).is_some_and(is_unicode_delimiter_escape_bytes)
        || (b.first() == Some(&b'\\') && b.get(1..7).is_some_and(is_unicode_delimiter_escape_bytes))
}

fn ends_with_json_whitespace_escape(before: &str) -> bool {
    let b = before.as_bytes();
    let Some(&last) = b.last() else {
        return false;
    };
    if !matches!(last, b'n' | b'r' | b't') || b.len() < 2 {
        return false;
    }
    let mut bs = 0usize;
    let mut i = b.len() - 1;
    while i > 0 && b[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs % 2 == 1
}

fn ends_with_json_newline_escape(before: &str) -> bool {
    let b = before.as_bytes();
    let Some(&last) = b.last() else {
        return false;
    };
    if !matches!(last, b'n' | b'r') || b.len() < 2 {
        return false;
    }
    let mut bs = 0usize;
    let mut i = b.len() - 1;
    while i > 0 && b[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs % 2 == 1
}

/// True iff `before` ends with a lone unified-diff deletion marker `-` at column 0 of a line
/// (start of string, immediately after `\n`/`\r`, or in JSON immediately after `"` or `\n`/`\r`).
/// Compound identifiers (`my-app-`), flags (`--`), and mid-line ` -` all return `false`.
fn ends_with_line_start_diff_minus(before: &str, is_json: bool) -> bool {
    let Some(prefix) = before.strip_suffix('-') else {
        return false;
    };
    prefix.is_empty()
        || prefix.ends_with('\n')
        || prefix.ends_with('\r')
        || ends_with_json_newline_escape(prefix)
        || (is_json && prefix.ends_with('"'))
}

fn compile_path_ac_table(
    map: &HashMap<String, String>,
    forward_slash_slots: &HashSet<String>,
    depth: usize,
    force_win_forward_slash: bool,
) -> CompiledPathAcTable {
    let mut pairs: Vec<(&str, &str)> = map
        .iter()
        .filter(|(k, v)| !k.is_empty() && k.as_str() != v.as_str())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
    let patterns: Vec<String> = pairs.iter().map(|(k, _)| (*k).to_owned()).collect();
    let mut replacements = Vec::with_capacity(pairs.len());
    let mut tail_modes = Vec::with_capacity(pairs.len());
    let mut pattern_json_depth = Vec::with_capacity(pairs.len());
    let mut has_cross_os = false;
    for &(slot_key, client_val) in &pairs {
        let raw_client_kind = classify_path_sep_kind(client_val);
        let use_win_forward = raw_client_kind == PathSepKind::WinBackslash
            && (force_win_forward_slash || forward_slash_slots.contains(slot_key));
        let client_kind = if use_win_forward {
            PathSepKind::WinForward
        } else {
            raw_client_kind
        };
        let normalized_client: Cow<'_, str> = if use_win_forward && client_val.contains('\\') {
            Cow::Owned(client_val.replace('\\', "/"))
        } else {
            Cow::Borrowed(client_val)
        };
        let mode = match (classify_path_sep_kind(slot_key), client_kind) {
            (PathSepKind::WinBackslash | PathSepKind::WinForward, PathSepKind::Posix)
            | (PathSepKind::WinBackslash, PathSepKind::WinForward) => TailSepMode::ToPosixSlash,
            (PathSepKind::Posix | PathSepKind::WinForward, PathSepKind::WinBackslash) => {
                TailSepMode::ToWinBackslash
            }
            _ => TailSepMode::None,
        };
        if mode != TailSepMode::None {
            has_cross_os = true;
        }
        let pat_depth = json_escape_depth_of_win_path(slot_key);
        tail_modes.push(mode);
        pattern_json_depth.push(pat_depth);
        replacements.push(escape_path(normalized_client, depth.max(pat_depth)));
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
        pattern_json_depth,
        has_cross_os,
        depth,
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

#[inline]
fn is_cjk_path_terminator(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '「'
            | '」'
            | '『'
            | '』'
    )
}

/// True iff `bytes` begins with a literal `\n`/`\r`/`\t` escape immediately followed by another
/// path root (`/` or `<drive>:\` / `<drive>:/`), e.g. `r"/home/techacc/a.rs\n/home/techacc/b.rs"`.
/// Real Windows directory names like `\notes\a.rs` or `\new\b.rs` return `false`.
#[inline]
fn starts_with_literal_ws_escape_before_path_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 3 || bytes[0] != b'\\' || !matches!(bytes[1], b'n' | b'r' | b't') {
        return false;
    }
    let next = bytes[2];
    next == b'/'
        || (next.is_ascii_alphabetic()
            && bytes.get(3) == Some(&b':')
            && matches!(bytes.get(4), Some(b'/' | b'\\')))
}

fn is_unterminated_path_tail(tail: &str, depth: usize) -> bool {
    if tail.is_empty() {
        return true;
    }
    let bytes = tail.as_bytes();
    if !matches!(bytes[0], b'/' | b'\\') {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_terminator_byte(b) {
            return false;
        }
        if b >= 0x80 {
            let ch = tail[i..].chars().next().unwrap();
            if is_cjk_path_terminator(ch) {
                return false;
            }
            i += ch.len_utf8();
            continue;
        }
        if depth > 0 && b == b'\\' {
            let end = (i + (1 << depth)).min(bytes.len());
            if !bytes[i..end].iter().all(|&byte| byte == b'\\') {
                return false;
            }
            i = end;
            continue;
        }
        if b == b'\\' && starts_with_literal_ws_escape_before_path_bytes(&bytes[i..]) {
            return false;
        }
        i += 1;
    }
    true
}

fn append_normalized_path_tail(
    rest: &str,
    mode: TailSepMode,
    depth: usize,
    out: &mut String,
) -> usize {
    if mode == TailSepMode::None || rest.is_empty() {
        return 0;
    }
    let bytes = rest.as_bytes();
    if !matches!(bytes[0], b'/' | b'\\') {
        return 0;
    }
    let backslash = &r"\\\\\\\\"[..1 << depth];
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_terminator_byte(b) {
            break;
        }
        if b >= 0x80 {
            let ch = rest[i..].chars().next().unwrap();
            if is_cjk_path_terminator(ch) {
                break;
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'\\' || b == b'/' {
            if b == b'\\'
                && (!bytes[i..].starts_with(backslash.as_bytes())
                    || (depth == 0 && starts_with_literal_ws_escape_before_path_bytes(&bytes[i..])))
            {
                break;
            }
            if mode == TailSepMode::ToPosixSlash {
                out.push('/');
            } else {
                out.push_str(backslash);
            }
            i += if b == b'/' { 1 } else { backslash.len() };
            continue;
        }
        out.push(b as char);
        i += 1;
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
        Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => false,
        Some('.') => !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        Some(_) => true,
    }
}

fn starts_with_local_path_root(s: &str) -> bool {
    let b = s.as_bytes();
    b.is_empty()
        || matches!(b[0], b'/' | b'\\')
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

fn remote_url_active_paren_depth(after_scheme: &str) -> Option<usize> {
    let mut in_path_or_query = false;
    let mut paren_depth = 0usize;
    for (i, ch) in after_scheme.char_indices() {
        match ch {
            '/' | '?' | '#' => in_path_or_query = true,
            '(' => {
                if in_path_or_query {
                    paren_depth += 1;
                } else {
                    return None;
                }
            }
            ')' => {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else {
                    return None;
                }
            }
            ',' | ';' => {
                if !in_path_or_query || starts_with_local_path_root(&after_scheme[i + 1..]) {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(paren_depth)
}

fn active_remote_scheme_paren_depth(token: &str) -> Option<usize> {
    const REMOTE_SCHEMES: &[&str] = &[
        "http://", "https://", "ws://", "wss://", "ftp://", "ssh://", "s3://", "gs://", "oss://",
        "cos://",
    ];
    let bytes = token.as_bytes();
    let mut best: Option<(usize, usize)> = None;
    for scheme in REMOTE_SCHEMES {
        let sb = scheme.as_bytes();
        if bytes.len() < sb.len() {
            continue;
        }
        for (i, w) in bytes.windows(sb.len()).enumerate() {
            if w.eq_ignore_ascii_case(sb)
                && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'))
                && let Some(depth) = remote_url_active_paren_depth(&token[i + sb.len()..])
                && best.is_none_or(|(best_idx, _)| i > best_idx)
            {
                best = Some((i, depth));
            }
        }
    }
    best.map(|(_, depth)| depth)
}

fn active_remote_url_paren_depth_before(before: &str) -> Option<usize> {
    let mut token_start = 0usize;
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_whitespace()
            || matches!(ch, '"' | '\'' | '`' | '<' | '>' | '{' | '}')
            || is_cjk_path_terminator(ch)
        {
            token_start = idx + ch.len_utf8();
            break;
        }
        if ends_with_unicode_delimiter_escape(&before[..idx + ch.len_utf8()]) {
            token_start = idx + ch.len_utf8();
            break;
        }
        if matches!(ch, 'n' | 'r' | 't') && ends_with_json_whitespace_escape(&before[..idx + 1]) {
            token_start = idx + 1;
            break;
        }
    }
    active_remote_scheme_paren_depth(&before[token_start..])
}

fn before_starts_remote_url(before: &str) -> bool {
    active_remote_url_paren_depth_before(before).is_some()
}

#[inline]
fn is_disallowed_before_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/' | b'\\')
}

fn is_valid_before_for_file_scheme(before: &str, is_json: bool) -> bool {
    if ends_with_unicode_delimiter_escape(before) {
        return true;
    }
    if ends_with_json_whitespace_escape(before) {
        return true;
    }
    if before_starts_remote_url(before) {
        return false;
    }
    if ends_with_line_start_diff_minus(before, is_json) {
        return true;
    }
    before
        .as_bytes()
        .last()
        .is_none_or(|&b| !is_disallowed_before_byte(b))
}

fn ends_with_double_bs_whitespace_escape(before: &str) -> bool {
    let b = before.as_bytes();
    let Some(&last) = b.last() else {
        return false;
    };
    if !matches!(last, b'n' | b'r' | b't') || b.len() < 3 {
        return false;
    }
    let mut bs = 0usize;
    let mut i = b.len() - 1;
    while i > 0 && b[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs == 2 && (i == 0 || b[i - 1] != b':')
}

fn ends_with_standalone_at(before: &str, is_json: bool) -> bool {
    let b = before.as_bytes();
    if b.len() < 2 || !b[b.len() - 2..].eq_ignore_ascii_case(b"at") {
        return false;
    }
    if before_starts_remote_url(before) {
        return false;
    }
    is_valid_before_for_file_scheme(&before[..before.len() - 2], is_json)
}

fn is_url_or_mid_word_before(
    before: &str,
    matched: &str,
    replacement: &str,
    is_json: bool,
) -> bool {
    if ends_with_unicode_delimiter_escape(before) {
        return false;
    }
    if ends_with_json_whitespace_escape(before) {
        return false;
    }
    if before_starts_remote_url(before) {
        return true;
    }
    if ends_with_line_start_diff_minus(before, is_json) {
        return false;
    }
    let prev_byte = before.as_bytes().last().copied();
    if matched.len() >= 7 && matched.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        return prev_byte.is_some_and(is_disallowed_before_byte);
    }
    if matched.starts_with(".claude/") || matched.starts_with(r".claude\") {
        return prev_byte
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    }
    let is_bare_drive = matched.len() == 2
        && matched.as_bytes()[0].is_ascii_alphabetic()
        && matched.as_bytes()[1] == b':';
    if !is_bare_drive
        && (ends_with_standalone_at(before, is_json)
            || ends_with_double_bs_whitespace_escape(before))
    {
        return false;
    }
    if prev_byte == Some(b'/') {
        if matched.starts_with('/')
            && replacement.starts_with('/')
            && ends_with_ignore_ascii_case(before, "file://")
        {
            let prefix = &before[..before.len() - 7];
            return !is_valid_before_for_file_scheme(prefix, is_json);
        }
        if !matched.starts_with('/')
            && !replacement.starts_with('/')
            && !replacement.contains('\\')
            && ends_with_ignore_ascii_case(before, "file:///")
        {
            let prefix = &before[..before.len() - 8];
            return !is_valid_before_for_file_scheme(prefix, is_json);
        }
        return true;
    }
    prev_byte.is_some_and(is_disallowed_before_byte)
}

fn slice_has_token_delimiter(s: &str, _is_json: bool) -> bool {
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace()
            || matches!(ch, '"' | '\'' | '`' | '<' | '>' | '{' | '}')
            || is_cjk_path_terminator(ch)
        {
            return true;
        }
        if ends_with_unicode_delimiter_escape(&s[..idx + ch.len_utf8()]) {
            return true;
        }
        if matches!(ch, 'n' | 'r' | 't')
            && (ends_with_json_whitespace_escape(&s[..idx + 1])
                || ends_with_double_bs_whitespace_escape(&s[..idx + 1]))
        {
            return true;
        }
    }
    false
}

/// Updates the bounded preceding-token context carried across streaming chunks so URL and
/// prefix boundary guards stay exact across arbitrary chunk splits.
pub fn advance_stream_boundary_context(ctx: &mut String, emitted: &str, _is_json: bool) {
    if emitted.is_empty() {
        return;
    }
    let mut last_delim: Option<(usize, &'static str)> = None;
    for (idx, ch) in emitted.char_indices().rev() {
        if ch.is_whitespace()
            || matches!(ch, '"' | '\'' | '`' | '<' | '>' | '{' | '}')
            || is_cjk_path_terminator(ch)
        {
            let marker = if matches!(ch, '\n' | '\r') {
                "\n"
            } else if ch == '"' {
                "\""
            } else {
                " "
            };
            last_delim = Some((idx + ch.len_utf8(), marker));
            break;
        }
        if matches!(ch, 'n' | 'r' | 't')
            && (ends_with_json_whitespace_escape(&emitted[..idx + 1])
                || ends_with_double_bs_whitespace_escape(&emitted[..idx + 1]))
        {
            let marker = if ch == 't' { " " } else { "\n" };
            last_delim = Some((idx + 1, marker));
            break;
        }
    }
    if let Some((pos, marker)) = last_delim {
        ctx.clear();
        ctx.push_str(marker);
        ctx.push_str(&emitted[pos..]);
    } else {
        let old_len = ctx.len();
        ctx.push_str(emitted);
        if old_len > 0
            && matches!(emitted.as_bytes()[0], b'n' | b'r' | b't')
            && (ends_with_json_whitespace_escape(&ctx[..old_len + 1])
                || ends_with_double_bs_whitespace_escape(&ctx[..old_len + 1]))
        {
            let marker = if emitted.as_bytes()[0] == b't' {
                " "
            } else {
                "\n"
            };
            let rest = emitted[1..].to_owned();
            ctx.clear();
            ctx.push_str(marker);
            ctx.push_str(&rest);
        }
    }
    const MAX_CTX: usize = 256;
    if ctx.len() > MAX_CTX {
        let mut tail_start = ctx.len() - 32;
        while tail_start < ctx.len() && !ctx.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        let tail = ctx[tail_start..].to_owned();
        let prefix_remote_parens = active_remote_url_paren_depth_before(&ctx[..tail_start]);
        let straddled_remote = prefix_remote_parens.is_none()
            && before_starts_remote_url(ctx)
            && !before_starts_remote_url(&tail);
        ctx.clear();
        if let Some(open_parens) = prefix_remote_parens {
            ctx.push_str("https://x/");
            for _ in 0..open_parens.min(16) {
                ctx.push('(');
            }
        } else if straddled_remote {
            ctx.push_str("https://x/");
        } else {
            ctx.push(' ');
        }
        ctx.push_str(&tail);
    }
}

fn resolve_path_ac_match_with_prefix(
    prev_context: &str,
    text: &str,
    table: &CompiledPathAcTable,
    start: usize,
    end: usize,
    pat: usize,
    is_json: bool,
) -> Option<(usize, usize)> {
    let local_before = &text[..start];
    let matched = &text[start..end];
    let pat_is_json = is_json || table.pattern_json_depth[pat] > 0;
    let before: Cow<'_, str> =
        if prev_context.is_empty() || slice_has_token_delimiter(local_before, pat_is_json) {
            Cow::Borrowed(local_before)
        } else {
            let mut combined = String::with_capacity(prev_context.len() + local_before.len());
            combined.push_str(prev_context);
            combined.push_str(local_before);
            Cow::Owned(combined)
        };
    if is_url_or_mid_word_before(&before, matched, &table.replacements[pat], pat_is_json) {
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
        let alt_is_json = is_json || table.pattern_json_depth[alt_pat] > 0;
        let alt_before: Cow<'_, str> = if alt_is_json == pat_is_json {
            Cow::Borrowed(before.as_ref())
        } else if prev_context.is_empty() || slice_has_token_delimiter(local_before, alt_is_json) {
            Cow::Borrowed(local_before)
        } else {
            let mut combined = String::with_capacity(prev_context.len() + local_before.len());
            combined.push_str(prev_context);
            combined.push_str(local_before);
            Cow::Owned(combined)
        };
        if is_url_or_mid_word_before(
            &alt_before,
            shorter,
            &table.replacements[alt_pat],
            alt_is_json,
        ) {
            continue;
        }
        let alt_end = start + shorter.len();
        if boundary_after_ok(&text[alt_end..]) {
            return Some((alt_pat, alt_end));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EmbeddedJsonSegmentKind {
    Plain,
    Json { boundary: bool },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EmbeddedJsonSegment {
    text: String,
    kind: EmbeddedJsonSegmentKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonObjectState {
    KeyOrEnd,
    KeyRequired,
    Colon,
    Value,
    CommaOrEnd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonArrayState {
    ValueOrEnd,
    ValueRequired,
    CommaOrEnd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonNumberState {
    Minus,
    Zero,
    Integer,
    FractionDot,
    Fraction,
    ExponentStart,
    ExponentSign,
    Exponent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonToken {
    String {
        key: bool,
        escaped: bool,
        unicode_remaining: u8,
    },
    Number(JsonNumberState),
    Literal {
        expected: &'static [u8],
        position: usize,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonByteStatus {
    Valid,
    Complete,
    Invalid,
}

#[derive(Clone, Debug, Default)]
struct JsonPrefixState {
    stack: Vec<JsonFrame>,
    token: Option<JsonToken>,
    root_done: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonFrame {
    Object(JsonObjectState),
    Array(JsonArrayState),
}

impl JsonPrefixState {
    fn begin(root: u8) -> Option<Self> {
        let mut state = Self::default();
        match root {
            b'{' => state
                .stack
                .push(JsonFrame::Object(JsonObjectState::KeyOrEnd)),
            b'[' => state
                .stack
                .push(JsonFrame::Array(JsonArrayState::ValueOrEnd)),
            _ => return None,
        }
        Some(state)
    }

    fn consume(&mut self, byte: u8) -> JsonByteStatus {
        if self.token.is_some() {
            return self.consume_token(byte);
        }
        self.consume_structure(byte)
    }

    fn consume_token(&mut self, byte: u8) -> JsonByteStatus {
        let Some(token) = self.token.take() else {
            return JsonByteStatus::Invalid;
        };
        match token {
            JsonToken::String {
                key,
                mut escaped,
                mut unicode_remaining,
            } => {
                if unicode_remaining > 0 {
                    if !byte.is_ascii_hexdigit() {
                        return JsonByteStatus::Invalid;
                    }
                    unicode_remaining -= 1;
                    if unicode_remaining == 0 {
                        escaped = false;
                    }
                    self.token = Some(JsonToken::String {
                        key,
                        escaped,
                        unicode_remaining,
                    });
                    return JsonByteStatus::Valid;
                }
                if escaped {
                    match byte {
                        b'u' => unicode_remaining = 4,
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            escaped = false;
                        }
                        _ => return JsonByteStatus::Invalid,
                    }
                    self.token = Some(JsonToken::String {
                        key,
                        escaped,
                        unicode_remaining,
                    });
                    return JsonByteStatus::Valid;
                }
                match byte {
                    b'\\' => {
                        self.token = Some(JsonToken::String {
                            key,
                            escaped: true,
                            unicode_remaining: 0,
                        });
                        JsonByteStatus::Valid
                    }
                    b'"' => {
                        if key {
                            let Some(JsonFrame::Object(state)) = self.stack.last_mut() else {
                                return JsonByteStatus::Invalid;
                            };
                            *state = JsonObjectState::Colon;
                        } else {
                            self.complete_value();
                        }
                        self.status_after_value()
                    }
                    b if b < 0x20 => JsonByteStatus::Invalid,
                    _ => {
                        self.token = Some(JsonToken::String {
                            key,
                            escaped: false,
                            unicode_remaining: 0,
                        });
                        JsonByteStatus::Valid
                    }
                }
            }
            JsonToken::Number(mut state) => match state {
                JsonNumberState::Minus => {
                    if byte == b'0' {
                        self.token = Some(JsonToken::Number(JsonNumberState::Zero));
                        JsonByteStatus::Valid
                    } else if (b'1'..=b'9').contains(&byte) {
                        self.token = Some(JsonToken::Number(JsonNumberState::Integer));
                        JsonByteStatus::Valid
                    } else {
                        JsonByteStatus::Invalid
                    }
                }
                JsonNumberState::Zero => match byte {
                    b'.' => {
                        state = JsonNumberState::FractionDot;
                        self.token = Some(JsonToken::Number(state));
                        JsonByteStatus::Valid
                    }
                    b'e' | b'E' => {
                        state = JsonNumberState::ExponentStart;
                        self.token = Some(JsonToken::Number(state));
                        JsonByteStatus::Valid
                    }
                    b if is_json_value_delimiter(b) => {
                        self.complete_value();
                        self.consume_structure(byte)
                    }
                    _ => JsonByteStatus::Invalid,
                },
                JsonNumberState::Integer => match byte {
                    b'0'..=b'9' => {
                        self.token = Some(JsonToken::Number(state));
                        JsonByteStatus::Valid
                    }
                    b'.' => {
                        self.token = Some(JsonToken::Number(JsonNumberState::FractionDot));
                        JsonByteStatus::Valid
                    }
                    b'e' | b'E' => {
                        self.token = Some(JsonToken::Number(JsonNumberState::ExponentStart));
                        JsonByteStatus::Valid
                    }
                    b if is_json_value_delimiter(b) => {
                        self.complete_value();
                        self.consume_structure(byte)
                    }
                    _ => JsonByteStatus::Invalid,
                },
                JsonNumberState::FractionDot => {
                    if byte.is_ascii_digit() {
                        self.token = Some(JsonToken::Number(JsonNumberState::Fraction));
                        JsonByteStatus::Valid
                    } else {
                        JsonByteStatus::Invalid
                    }
                }
                JsonNumberState::Fraction => match byte {
                    b'0'..=b'9' => {
                        self.token = Some(JsonToken::Number(state));
                        JsonByteStatus::Valid
                    }
                    b'e' | b'E' => {
                        self.token = Some(JsonToken::Number(JsonNumberState::ExponentStart));
                        JsonByteStatus::Valid
                    }
                    b if is_json_value_delimiter(b) => {
                        self.complete_value();
                        self.consume_structure(byte)
                    }
                    _ => JsonByteStatus::Invalid,
                },
                JsonNumberState::ExponentStart => match byte {
                    b'+' | b'-' => {
                        self.token = Some(JsonToken::Number(JsonNumberState::ExponentSign));
                        JsonByteStatus::Valid
                    }
                    b'0'..=b'9' => {
                        self.token = Some(JsonToken::Number(JsonNumberState::Exponent));
                        JsonByteStatus::Valid
                    }
                    _ => JsonByteStatus::Invalid,
                },
                JsonNumberState::ExponentSign => {
                    if byte.is_ascii_digit() {
                        self.token = Some(JsonToken::Number(JsonNumberState::Exponent));
                        JsonByteStatus::Valid
                    } else {
                        JsonByteStatus::Invalid
                    }
                }
                JsonNumberState::Exponent => match byte {
                    b'0'..=b'9' => {
                        self.token = Some(JsonToken::Number(state));
                        JsonByteStatus::Valid
                    }
                    b if is_json_value_delimiter(b) => {
                        self.complete_value();
                        self.consume_structure(byte)
                    }
                    _ => JsonByteStatus::Invalid,
                },
            },
            JsonToken::Literal {
                expected,
                mut position,
            } => {
                if expected.get(position).copied() != Some(byte) {
                    return JsonByteStatus::Invalid;
                }
                position += 1;
                if position == expected.len() {
                    self.complete_value();
                    self.status_after_value()
                } else {
                    self.token = Some(JsonToken::Literal { expected, position });
                    JsonByteStatus::Valid
                }
            }
        }
    }

    fn consume_structure(&mut self, byte: u8) -> JsonByteStatus {
        if self.root_done {
            return JsonByteStatus::Complete;
        }
        if is_json_whitespace(byte) {
            return JsonByteStatus::Valid;
        }
        let Some(frame) = self.stack.last().copied() else {
            return JsonByteStatus::Invalid;
        };
        match frame {
            JsonFrame::Object(state) => match state {
                JsonObjectState::KeyOrEnd => match byte {
                    b'"' => self.start_string(true),
                    b'}' => self.close_container(true),
                    _ => JsonByteStatus::Invalid,
                },
                JsonObjectState::KeyRequired => {
                    if byte == b'"' {
                        self.start_string(true)
                    } else {
                        JsonByteStatus::Invalid
                    }
                }
                JsonObjectState::Colon => {
                    if byte == b':' {
                        let Some(JsonFrame::Object(state)) = self.stack.last_mut() else {
                            return JsonByteStatus::Invalid;
                        };
                        *state = JsonObjectState::Value;
                        JsonByteStatus::Valid
                    } else {
                        JsonByteStatus::Invalid
                    }
                }
                JsonObjectState::Value => self.start_value(byte),
                JsonObjectState::CommaOrEnd => match byte {
                    b',' => {
                        let Some(JsonFrame::Object(state)) = self.stack.last_mut() else {
                            return JsonByteStatus::Invalid;
                        };
                        *state = JsonObjectState::KeyRequired;
                        JsonByteStatus::Valid
                    }
                    b'}' => self.close_container(true),
                    _ => JsonByteStatus::Invalid,
                },
            },
            JsonFrame::Array(state) => match state {
                JsonArrayState::ValueOrEnd => {
                    if byte == b']' {
                        self.close_container(false)
                    } else {
                        self.start_value(byte)
                    }
                }
                JsonArrayState::ValueRequired => self.start_value(byte),
                JsonArrayState::CommaOrEnd => match byte {
                    b',' => {
                        let Some(JsonFrame::Array(state)) = self.stack.last_mut() else {
                            return JsonByteStatus::Invalid;
                        };
                        *state = JsonArrayState::ValueRequired;
                        JsonByteStatus::Valid
                    }
                    b']' => self.close_container(false),
                    _ => JsonByteStatus::Invalid,
                },
            },
        }
    }

    fn start_string(&mut self, key: bool) -> JsonByteStatus {
        self.token = Some(JsonToken::String {
            key,
            escaped: false,
            unicode_remaining: 0,
        });
        JsonByteStatus::Valid
    }

    fn start_value(&mut self, byte: u8) -> JsonByteStatus {
        match byte {
            b'"' => self.start_string(false),
            b'{' => {
                self.stack
                    .push(JsonFrame::Object(JsonObjectState::KeyOrEnd));
                JsonByteStatus::Valid
            }
            b'[' => {
                self.stack
                    .push(JsonFrame::Array(JsonArrayState::ValueOrEnd));
                JsonByteStatus::Valid
            }
            b'-' => {
                self.token = Some(JsonToken::Number(JsonNumberState::Minus));
                JsonByteStatus::Valid
            }
            b'0' => {
                self.token = Some(JsonToken::Number(JsonNumberState::Zero));
                JsonByteStatus::Valid
            }
            b'1'..=b'9' => {
                self.token = Some(JsonToken::Number(JsonNumberState::Integer));
                JsonByteStatus::Valid
            }
            b't' => {
                self.token = Some(JsonToken::Literal {
                    expected: b"true",
                    position: 1,
                });
                JsonByteStatus::Valid
            }
            b'f' => {
                self.token = Some(JsonToken::Literal {
                    expected: b"false",
                    position: 1,
                });
                JsonByteStatus::Valid
            }
            b'n' => {
                self.token = Some(JsonToken::Literal {
                    expected: b"null",
                    position: 1,
                });
                JsonByteStatus::Valid
            }
            _ => JsonByteStatus::Invalid,
        }
    }

    fn complete_value(&mut self) {
        let Some(frame) = self.stack.last_mut() else {
            self.root_done = true;
            return;
        };
        match frame {
            JsonFrame::Object(state) => *state = JsonObjectState::CommaOrEnd,
            JsonFrame::Array(state) => *state = JsonArrayState::CommaOrEnd,
        }
    }

    fn close_container(&mut self, object: bool) -> JsonByteStatus {
        let Some(frame) = self.stack.pop() else {
            return JsonByteStatus::Invalid;
        };
        if matches!(
            (object, frame),
            (true, JsonFrame::Object(_)) | (false, JsonFrame::Array(_))
        ) {
            self.complete_value();
            self.status_after_value()
        } else {
            JsonByteStatus::Invalid
        }
    }

    fn status_after_value(&self) -> JsonByteStatus {
        if self.root_done || self.stack.is_empty() {
            JsonByteStatus::Complete
        } else {
            JsonByteStatus::Valid
        }
    }

    fn candidate_is_unambiguous(&self) -> bool {
        if matches!(self.token, Some(JsonToken::String { .. })) {
            return true;
        }
        if self.root_done || self.stack.len() > 1 {
            return true;
        }
        matches!(
            self.stack.last(),
            Some(JsonFrame::Object(JsonObjectState::CommaOrEnd))
                | Some(JsonFrame::Array(JsonArrayState::CommaOrEnd))
        )
    }
}

fn is_json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_json_value_delimiter(byte: u8) -> bool {
    is_json_whitespace(byte) || matches!(byte, b',' | b'}' | b']')
}

/// Advances a strict JSON-prefix parser one byte at a time. Valid prefixes are emitted as JSON
/// immediately, while malformed candidates switch to ordinary text at the first invalid byte.
#[derive(Clone, Debug, Default)]
struct EmbeddedJsonSegmentScanner {
    json: Option<JsonPrefixState>,
    candidate_plain: Vec<u8>,
    json_prefix: Vec<u8>,
    json_committed: bool,
    processed_bytes: usize,
}

const MAX_JSON_PREFIX_HOLD_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OrderedSegmentKind {
    Plain,
    Json,
}

#[derive(Clone, Debug, Default)]
struct OrderedSegmentBuilder {
    kind: Option<OrderedSegmentKind>,
    bytes: Vec<u8>,
}

impl OrderedSegmentBuilder {
    fn push_bytes(
        &mut self,
        segments: &mut Vec<EmbeddedJsonSegment>,
        kind: OrderedSegmentKind,
        bytes: &[u8],
    ) {
        if bytes.is_empty() {
            return;
        }
        if self.kind != Some(kind) {
            self.flush(segments, false);
            self.kind = Some(kind);
        }
        self.bytes.extend_from_slice(bytes);
    }

    fn push_byte(
        &mut self,
        segments: &mut Vec<EmbeddedJsonSegment>,
        kind: OrderedSegmentKind,
        byte: u8,
    ) {
        self.push_bytes(segments, kind, std::slice::from_ref(&byte));
    }

    fn flush(&mut self, segments: &mut Vec<EmbeddedJsonSegment>, json_boundary: bool) {
        let Some(kind) = self.kind.take() else {
            return;
        };
        match kind {
            OrderedSegmentKind::Plain => {
                push_embedded_segment(segments, &mut self.bytes, EmbeddedJsonSegmentKind::Plain);
            }
            OrderedSegmentKind::Json => {
                let text = String::from_utf8(std::mem::take(&mut self.bytes))
                    .expect("response text is valid UTF-8");
                if !text.is_empty() || json_boundary {
                    segments.push(EmbeddedJsonSegment {
                        text,
                        kind: EmbeddedJsonSegmentKind::Json {
                            boundary: json_boundary,
                        },
                    });
                }
            }
        }
    }

    fn flush_json_boundary(&mut self, segments: &mut Vec<EmbeddedJsonSegment>) {
        if self.kind == Some(OrderedSegmentKind::Json) {
            self.flush(segments, true);
            return;
        }
        self.flush(segments, false);
        segments.push(EmbeddedJsonSegment {
            text: String::new(),
            kind: EmbeddedJsonSegmentKind::Json { boundary: true },
        });
    }

    fn take_plain_tail(
        &mut self,
        segments: &mut Vec<EmbeddedJsonSegment>,
        max_bytes: usize,
    ) -> Vec<u8> {
        if self.kind != Some(OrderedSegmentKind::Plain) {
            return Vec::new();
        }
        let keep = self.bytes.len().min(max_bytes);
        let mut split = self.bytes.len() - keep;
        while split > 0 && std::str::from_utf8(&self.bytes[..split]).is_err() {
            split -= 1;
        }
        let tail = self.bytes.split_off(split);
        self.flush(segments, false);
        tail
    }
}

impl EmbeddedJsonSegmentScanner {
    fn push(&mut self, text: &str) -> Vec<EmbeddedJsonSegment> {
        self.processed_bytes += text.len();
        self.scan(text.as_bytes())
    }

    fn finish(&mut self) -> Vec<EmbeddedJsonSegment> {
        if self.json.is_some() && !self.json_committed {
            self.json = None;
            self.json_committed = false;
            self.candidate_plain
                .extend(std::mem::take(&mut self.json_prefix));
            return vec![EmbeddedJsonSegment {
                text: String::from_utf8(std::mem::take(&mut self.candidate_plain))
                    .expect("response text is valid UTF-8"),
                kind: EmbeddedJsonSegmentKind::Plain,
            }];
        }
        if self.json.take().is_some() {
            self.json_committed = false;
            vec![EmbeddedJsonSegment {
                text: String::new(),
                kind: EmbeddedJsonSegmentKind::Json { boundary: true },
            }]
        } else {
            Vec::new()
        }
    }

    #[cfg(test)]
    fn processed_bytes(&self) -> usize {
        self.processed_bytes
    }

    fn is_active(&self) -> bool {
        self.json.is_some()
    }

    fn scan(&mut self, bytes: &[u8]) -> Vec<EmbeddedJsonSegment> {
        let mut segments = Vec::new();
        let mut ordered = OrderedSegmentBuilder::default();
        let mut offset = 0;
        while offset < bytes.len() {
            if self.json_committed
                && matches!(
                    self.json.as_ref().and_then(|p| p.token),
                    Some(JsonToken::String { escaped: false, .. })
                )
            {
                let start = offset;
                while offset < bytes.len() && !matches!(bytes[offset], 0..=31 | b'"' | b'\\') {
                    offset += 1;
                }
                ordered.push_bytes(
                    &mut segments,
                    OrderedSegmentKind::Json,
                    &bytes[start..offset],
                );
                if offset == bytes.len() {
                    break;
                }
            }
            let byte = bytes[offset];
            offset += 1;
            let mut next_byte = Some(byte);
            while let Some(byte) = next_byte.take() {
                if self.json.is_some() {
                    let status = self
                        .json
                        .as_mut()
                        .expect("JSON parser exists while scanning a candidate")
                        .consume(byte);
                    match status {
                        JsonByteStatus::Valid => {
                            if self.json_committed {
                                ordered.push_byte(&mut segments, OrderedSegmentKind::Json, byte);
                            } else if self
                                .json
                                .as_ref()
                                .is_some_and(JsonPrefixState::candidate_is_unambiguous)
                            {
                                self.json_prefix.push(byte);
                                ordered.push_bytes(
                                    &mut segments,
                                    OrderedSegmentKind::Plain,
                                    &std::mem::take(&mut self.candidate_plain),
                                );
                                ordered.push_bytes(
                                    &mut segments,
                                    OrderedSegmentKind::Json,
                                    &std::mem::take(&mut self.json_prefix),
                                );
                                self.json_committed = true;
                            } else if !self.json_prefix.is_empty() {
                                self.json_prefix.push(byte);
                                if self.json_prefix.len() >= MAX_JSON_PREFIX_HOLD_BYTES {
                                    self.candidate_plain
                                        .extend(std::mem::take(&mut self.json_prefix));
                                    ordered.push_bytes(
                                        &mut segments,
                                        OrderedSegmentKind::Plain,
                                        &std::mem::take(&mut self.candidate_plain),
                                    );
                                }
                            } else {
                                ordered.push_byte(&mut segments, OrderedSegmentKind::Plain, byte);
                            }
                        }
                        JsonByteStatus::Complete => {
                            if self.json_committed {
                                ordered.push_byte(&mut segments, OrderedSegmentKind::Json, byte);
                                ordered.flush_json_boundary(&mut segments);
                            } else {
                                self.json_prefix.push(byte);
                                self.candidate_plain
                                    .extend(std::mem::take(&mut self.json_prefix));
                                ordered.push_bytes(
                                    &mut segments,
                                    OrderedSegmentKind::Plain,
                                    &std::mem::take(&mut self.candidate_plain),
                                );
                            }
                            self.json = None;
                            self.json_committed = false;
                        }
                        JsonByteStatus::Invalid => {
                            if self.json_committed {
                                ordered.flush_json_boundary(&mut segments);
                                self.json = None;
                                self.json_committed = false;
                                if matches!(byte, b'{' | b'[') {
                                    next_byte = Some(byte);
                                } else {
                                    ordered.push_byte(
                                        &mut segments,
                                        OrderedSegmentKind::Plain,
                                        byte,
                                    );
                                }
                            } else {
                                self.json = None;
                                self.json_committed = false;
                                self.candidate_plain
                                    .extend(std::mem::take(&mut self.json_prefix));
                                if matches!(byte, b'{' | b'[') {
                                    ordered.push_bytes(
                                        &mut segments,
                                        OrderedSegmentKind::Plain,
                                        &std::mem::take(&mut self.candidate_plain),
                                    );
                                    self.candidate_plain.extend(ordered.take_plain_tail(
                                        &mut segments,
                                        MAX_JSON_PREFIX_HOLD_BYTES,
                                    ));
                                    self.json = JsonPrefixState::begin(byte);
                                    self.json_prefix.push(byte);
                                    self.json_committed = false;
                                } else {
                                    self.candidate_plain.push(byte);
                                    ordered.push_bytes(
                                        &mut segments,
                                        OrderedSegmentKind::Plain,
                                        &std::mem::take(&mut self.candidate_plain),
                                    );
                                }
                            }
                        }
                    }
                    continue;
                }

                if matches!(byte, b'{' | b'[') {
                    self.candidate_plain
                        .extend(ordered.take_plain_tail(&mut segments, MAX_JSON_PREFIX_HOLD_BYTES));
                    self.json = JsonPrefixState::begin(byte);
                    self.json_prefix.push(byte);
                    self.json_committed = false;
                } else {
                    ordered.push_byte(&mut segments, OrderedSegmentKind::Plain, byte);
                }
            }
        }
        ordered.flush(&mut segments, false);
        segments
    }
}

fn push_embedded_segment(
    segments: &mut Vec<EmbeddedJsonSegment>,
    bytes: &mut Vec<u8>,
    kind: EmbeddedJsonSegmentKind,
) {
    if bytes.is_empty() {
        return;
    }
    let text = String::from_utf8(std::mem::take(bytes)).expect("response text is valid UTF-8");
    segments.push(EmbeddedJsonSegment { text, kind });
}

fn apply_compiled_path_ac_with_prefix_and_spans(
    prev_context: &str,
    text: &str,
    table: &CompiledPathAcTable,
) -> (Option<String>, Vec<std::ops::Range<usize>>) {
    if table.replacements.is_empty() || text.is_empty() {
        return (None, Vec::new());
    }
    let mut out: Option<String> = None;
    let mut protected_spans = Vec::new();
    let mut last = 0usize;
    for m in table.ac.find_iter(text) {
        let start = m.start();
        let end = m.end();
        if start < last {
            continue;
        }
        let Some((chosen_pat, chosen_end)) = resolve_path_ac_match_with_prefix(
            prev_context,
            text,
            table,
            start,
            end,
            m.pattern().as_usize(),
            table.depth > 0,
        ) else {
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[last..start]);
        let pat_depth = table.pattern_json_depth[chosen_pat];
        let rep_start = buf.len();
        buf.push_str(&table.replacements[chosen_pat]);
        let rep_end = buf.len();
        protected_spans.push(rep_start..rep_end);
        let consumed = append_normalized_path_tail(
            &text[chosen_end..],
            table.tail_modes[chosen_pat],
            table.depth.max(pat_depth),
            buf,
        );
        last = chosen_end + consumed;
    }
    if let Some(mut buf) = out {
        buf.push_str(&text[last..]);
        (Some(buf), protected_spans)
    } else {
        (None, Vec::new())
    }
}

/// Kind of unified path root carried across incremental turns on a VM/KVM slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum HomePathBindingKind {
    /// Two-layer user home directory (`C:\Users\admin`, `/Users/admin`, `/home/admin`,
    /// `/mnt/c/Users/admin`, `\\wsl.localhost\<distro>\home\admin`, etc.).
    Home,
    /// Non-Users Windows drive root (`D:`, `X:`) or WSL single-letter mount (`/mnt/x`).
    Drive,
    /// Non-home WSL UNC distro root (`\\wsl.localhost\<distro>`, `\\wsl$\<distro>`).
    WslRoot,
}

/// One deterministic caller-to-slot root path binding carried across turns of a session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HomePathBindingRecord {
    pub kind: HomePathBindingKind,
    pub canonical_key: String,
    pub client_native: String,
    pub client_uses_backslash: bool,
    pub slot_native: String,
    pub file_uri_pair: Option<(String, String)>,
}

/// Opaque handle to a session-cached compiled forward `AhoCorasick` automaton owned by
/// `gateway-sanitize::home_path_unify`, kept outside `PartialEq` / `Debug` so `HomePathSessionState`
/// remains cheaply cloneable and comparable across turns.
#[derive(Clone, Default)]
pub struct CachedForwardAcSlot {
    inner: Arc<Mutex<Option<Arc<dyn std::any::Any + Send + Sync>>>>,
}

impl CachedForwardAcSlot {
    pub fn get(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.inner.lock().clone()
    }

    pub fn set(&self, val: Arc<dyn std::any::Any + Send + Sync>) {
        *self.inner.lock() = Some(val);
    }

    pub fn clear(&self) {
        *self.inner.lock() = None;
    }
}

impl fmt::Debug for CachedForwardAcSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CachedForwardAcSlot")
    }
}

impl PartialEq for CachedForwardAcSlot {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CachedForwardAcSlot {}

/// Session-scoped home-path unification state for incremental / multi-turn requests on a
/// specific VM/KVM slot.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HomePathSessionState {
    pub target_slot_home: String,
    pub bindings: Vec<HomePathBindingRecord>,
    pub slug_pairs: Vec<(String, String)>,
    pub tool_dir_pairs: Vec<(String, String)>,
    pub forward_ac_cache: CachedForwardAcSlot,
    /// Locked session-level decision for recognizing bare single-letter Windows drive roots
    /// (`D:\...`, `D:/...`): `Some(true)` for Windows/WSL/Git Bash sessions, `Some(false)` for
    /// confirmed non-Windows sessions, `None` when not yet determined.
    pub bare_win_drives_policy: Option<bool>,
}

/// Session-scoped reversible brand aliasing state carried across turns on a VM/KVM slot.
///
/// - Every distinct third-party brand maps to a numbered `"Claude Code Profile-<N>"` alias.
/// - The `claude_code_reserved` field remains for compatibility with existing in-memory session
///   state and records whether the inbound session contained the native `"Claude Code"` phrase.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrandSessionState {
    pub claude_code_reserved: bool,
    pub pairs: Vec<(String, String)>,
    pub next_profile_index: usize,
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
    /// Client `# Memory` directory detected from the inbound directives BEFORE prefix-cache
    /// fast-skip temporarily parks cached directives.
    pub detected_client_memory_dir: Option<String>,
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
    /// Optional session-scoped home-path unification bindings seeded from prior turns on the
    /// same `(api_key, slot_id, reset_generation, session)` for incremental turn consistency.
    pub home_path_seed: Option<Arc<HomePathSessionState>>,
    /// Updated session-scoped home-path unification bindings produced by this attempt's
    /// sanitizer (committed to `SessionHomePathStore` only after upstream acceptance).
    pub home_path_result: Option<HomePathSessionState>,
    /// True when `home_path_unify` mutated at least one text slice in this attempt draft
    /// (including `# Environment` `Platform:` alignment without path bindings).
    pub home_path_rewrote_text: bool,
    /// Optional session-scoped reversible brand aliasing state seeded from prior turns.
    pub brand_seed: Option<Arc<BrandSessionState>>,
    /// Updated session-scoped brand aliasing state produced by this attempt's sanitizer
    /// (committed to `SessionBrandStore` only after upstream acceptance).
    pub brand_result: Option<BrandSessionState>,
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
            detected_client_memory_dir: None,
            outbound_caller_cwd: None,
            caller_cwd_resolved: false,
            caller_cwd_virtualized: false,
            outbound_client_memory_dir: None,
            home_path_seed: None,
            home_path_result: None,
            home_path_rewrote_text: false,
            brand_seed: None,
            brand_result: None,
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
            && !self.home_path_rewrote_text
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

    #[cfg(test)]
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

#[derive(Clone, Debug, Default)]
struct NestedJson {
    layer: Option<Box<JsonLayer>>,
    escaped: bool,
    unicode_remaining: u8,
    unicode: u16,
}

#[derive(Clone, Debug)]
struct JsonLayer {
    parser: JsonPrefixState,
    nested: NestedJson,
}

impl NestedJson {
    fn idle(&self) -> bool {
        self.layer.is_none() && !self.escaped && self.unicode_remaining == 0
    }

    fn scan_from(&mut self, chunk: &str) -> usize {
        if self.layer.is_some() || self.unicode_remaining > 0 || chunk.is_empty() {
            return 0;
        }
        let mut start = 0;
        if self.escaped {
            if chunk.starts_with('u') || !chunk.is_char_boundary(1) {
                return 0;
            }
            self.escaped = false;
            start = 1;
        }
        let slash = chunk[start..].find('\\').map_or(chunk.len(), |i| start + i);
        let tail = chunk[start..slash]
            .rfind('"')
            .map_or(start, |i| start + i + 1);
        let rest = &chunk[tail..];
        let mut end = if rest.contains("\\u") {
            slash - tail
        } else {
            rest.len()
        };
        for opener in ['{', '['] {
            for (i, _) in rest[..end].match_indices(opener) {
                let after = &rest[i + 1..];
                if !after.starts_with('"') && !after.starts_with("{\"") {
                    end = i;
                    break;
                }
            }
        }
        if end == rest.len() && rest.ends_with('\\') {
            self.escaped = rest.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1;
        }
        tail + end
    }

    fn consume(&mut self, byte: u8, depth: usize) -> Option<usize> {
        let decoded = if self.unicode_remaining > 0 {
            let Some(digit) = (byte as char).to_digit(16) else {
                *self = Self::default();
                return Some(depth);
            };
            self.unicode = (self.unicode << 4) | digit as u16;
            self.unicode_remaining -= 1;
            if self.unicode_remaining > 0 {
                return None;
            }
            u8::try_from(self.unicode).unwrap_or(0xff)
        } else if std::mem::take(&mut self.escaped) {
            match byte {
                b'u' => {
                    self.unicode_remaining = 4;
                    self.unicode = 0;
                    return None;
                }
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'b' => 8,
                b'f' => 12,
                _ => byte,
            }
        } else {
            match byte {
                b'"' => {
                    self.layer = None;
                    return Some(depth);
                }
                b'\\' => {
                    self.escaped = true;
                    return None;
                }
                _ => byte,
            }
        };
        if let Some(layer) = &mut self.layer {
            let in_value = matches!(
                layer.parser.token,
                Some(JsonToken::String { key: false, .. })
            );
            match layer.parser.consume(decoded) {
                JsonByteStatus::Valid => {
                    if !matches!(layer.parser.token, Some(JsonToken::String { .. })) {
                        layer.nested = Self::default();
                        return Some(depth);
                    }
                    if in_value && depth + 1 < MAX_JSON_ESCAPE_DEPTH {
                        return layer.nested.consume(decoded, depth + 1);
                    }
                    return Some(depth + 1);
                }
                JsonByteStatus::Complete => {
                    self.layer = None;
                    return Some(depth);
                }
                JsonByteStatus::Invalid => self.layer = None,
            }
        }
        if matches!(decoded, b'{' | b'[')
            && let Some(parser) = JsonPrefixState::begin(decoded)
        {
            self.layer = Some(Box::new(JsonLayer {
                parser,
                nested: Self::default(),
            }));
        }
        Some(depth)
    }
}

#[derive(Clone, Debug, Default)]
pub struct JsonPathStreamRestorer {
    buf: String,
    prev_context: String,
    nested: NestedJson,
    depth: usize,
}

impl JsonPathStreamRestorer {
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.nested.idle()
    }

    pub fn pending_starts_with_non_hex(&self) -> bool {
        self.buf
            .as_bytes()
            .first()
            .is_some_and(|b| !b.is_ascii_hexdigit())
    }

    pub fn push(&mut self, chunk: &str, id_map: &AttemptIdMap, forward: bool) -> String {
        let max_hold = id_map.max_virtual_path_hold_bytes();
        if max_hold == 0 {
            return chunk.to_owned();
        }
        let mut start = 0;
        let mut out = String::new();
        self.depth = self.depth.max(1);
        let scan_from = self.nested.scan_from(chunk);
        for (i, byte) in chunk.bytes().enumerate().skip(scan_from) {
            let Some(depth) = self.nested.consume(byte, 1) else {
                continue;
            };
            if depth != self.depth {
                self.buf.push_str(&chunk[start..i]);
                out.push_str(&self.emit(id_map, forward));
                start = i;
                self.depth = depth;
            }
        }
        self.buf.push_str(&chunk[start..]);
        let ready = self.drain(id_map, forward, max_hold);
        if out.is_empty() {
            return ready;
        }
        out.push_str(&ready);
        out
    }

    pub fn flush(&mut self, id_map: &AttemptIdMap, forward: bool) -> String {
        self.nested = NestedJson::default();
        let restored = self.emit(id_map, forward);
        self.depth = 1;
        self.prev_context.clear();
        restored
    }

    fn emit(&mut self, id_map: &AttemptIdMap, forward: bool) -> String {
        if self.buf.is_empty() {
            return String::new();
        }
        let restored =
            id_map.restore_paths_at_depth(&self.prev_context, &self.buf, self.depth, forward);
        self.buf.clear();
        advance_stream_boundary_context(&mut self.prev_context, &restored, true);
        restored
    }

    fn drain(&mut self, id_map: &AttemptIdMap, forward: bool, max_vp_hold: usize) -> String {
        let Some(&last) = self.buf.as_bytes().last() else {
            return String::new();
        };
        let prefix = id_map.find_trailing_incomplete_virtual_path_start(&self.buf, max_vp_hold);
        let vp_hold = if is_path_tail_terminator_byte(last) {
            prefix
        } else {
            prefix
                .into_iter()
                .chain(id_map.unterminated_path_at_depth(
                    &self.prev_context,
                    &self.buf,
                    self.depth,
                    forward,
                ))
                .min()
        };
        match vp_hold {
            Some(0) => String::new(),
            Some(pos) => {
                let restored = id_map.restore_paths_at_depth(
                    &self.prev_context,
                    &self.buf[..pos],
                    self.depth,
                    forward,
                );
                self.buf.drain(..pos);
                advance_stream_boundary_context(&mut self.prev_context, &restored, true);
                restored
            }
            None => self.emit(id_map, forward),
        }
    }
}

/// Incremental response-text path restorer shared by the regular SSE and redaction paths.
#[derive(Clone, Debug, Default)]
pub struct ResponseTextPathRestorer {
    scanner: EmbeddedJsonSegmentScanner,
    buf: String,
    prev_context: String,
    json_paths: JsonPathStreamRestorer,
}

impl ResponseTextPathRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        !self.scanner.is_active() && self.buf.is_empty() && self.json_paths.is_empty()
    }

    pub fn push(&mut self, chunk: &str, id_map: &AttemptIdMap) -> String {
        if id_map.virtual_paths.upstream_to_client.is_empty()
            && id_map.project_slug_prefixes.upstream_to_client.is_empty()
        {
            self.buf.push_str(chunk);
            return self.drain_path_buffer(id_map);
        }
        let segments = self.scanner.push(chunk);
        self.restore_segments(segments, id_map)
    }

    pub fn flush(&mut self, id_map: &AttemptIdMap) -> String {
        if id_map.virtual_paths.upstream_to_client.is_empty()
            && id_map.project_slug_prefixes.upstream_to_client.is_empty()
        {
            return self.flush_path_buffer(id_map);
        }
        let segments = self.scanner.finish();
        let mut restored = self.restore_segments(segments, id_map);
        restored.push_str(&self.json_paths.flush(id_map, false));
        restored.push_str(&self.flush_path_buffer(id_map));
        restored
    }

    #[cfg(test)]
    pub(crate) fn processed_bytes(&self) -> usize {
        self.scanner.processed_bytes()
    }

    fn restore_segments(
        &mut self,
        segments: Vec<EmbeddedJsonSegment>,
        id_map: &AttemptIdMap,
    ) -> String {
        let mut restored = String::new();
        for segment in segments {
            match segment.kind {
                EmbeddedJsonSegmentKind::Plain => {
                    self.buf.push_str(&segment.text);
                    restored.push_str(&self.drain_path_buffer(id_map));
                }
                EmbeddedJsonSegmentKind::Json { boundary } => {
                    restored.push_str(&self.flush_path_buffer(id_map));
                    restored.push_str(&self.json_paths.push(&segment.text, id_map, false));
                    if boundary {
                        restored.push_str(&self.json_paths.flush(id_map, false));
                    }
                }
            }
        }
        restored
    }

    fn drain_path_buffer(&mut self, id_map: &AttemptIdMap) -> String {
        let max_vp_hold = id_map.max_virtual_path_hold_bytes();
        if max_vp_hold == 0 {
            let raw = std::mem::take(&mut self.buf);
            if raw.is_empty() {
                return String::new();
            }
            let restored =
                id_map.restore_virtual_paths_in_text_with_prefix(&self.prev_context, &raw);
            advance_stream_boundary_context(&mut self.prev_context, &restored, false);
            return restored;
        }
        let vp_hold = id_map
            .find_trailing_incomplete_virtual_path_start(&self.buf, max_vp_hold)
            .into_iter()
            .chain(
                id_map.find_trailing_unterminated_cross_os_virtual_path_with_prefix(
                    &self.prev_context,
                    &self.buf,
                    false,
                ),
            )
            .min();
        let ready_raw = match vp_hold {
            Some(0) => String::new(),
            Some(pos) => {
                let head = self.buf[..pos].to_owned();
                let tail = self.buf[pos..].to_owned();
                self.buf = tail;
                head
            }
            None => std::mem::take(&mut self.buf),
        };
        if ready_raw.is_empty() {
            return String::new();
        }
        let restored =
            id_map.restore_virtual_paths_in_text_with_prefix(&self.prev_context, &ready_raw);
        advance_stream_boundary_context(&mut self.prev_context, &restored, false);
        restored
    }

    fn flush_path_buffer(&mut self, id_map: &AttemptIdMap) -> String {
        let raw = std::mem::take(&mut self.buf);
        if raw.is_empty() {
            return String::new();
        }
        let restored = id_map.restore_virtual_paths_in_text_with_prefix(&self.prev_context, &raw);
        advance_stream_boundary_context(&mut self.prev_context, &restored, false);
        restored
    }
}

/// Incremental streaming restorer for virtual slot paths, tool directories, masked Git SHAs,
/// and reversible brand aliases across arbitrary SSE delta chunk boundaries (including fragmented
/// `input_json_delta` tool arguments and cross-OS separator normalization).
#[derive(Clone, Debug, Default)]
pub struct StreamingPathAndShaRestorer {
    args: JsonPathStreamRestorer,
    sha_buf: String,
    brand_buf: String,
    response_paths: ResponseTextPathRestorer,
}

impl StreamingPathAndShaRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
            && self.sha_buf.is_empty()
            && self.brand_buf.is_empty()
            && self.response_paths.is_empty()
    }

    pub fn push(&mut self, chunk: &str, id_map: &AttemptIdMap, is_json_args: bool) -> String {
        self.push_with_win_forward_slash(chunk, id_map, is_json_args, false)
    }

    pub fn push_with_win_forward_slash(
        &mut self,
        chunk: &str,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if chunk.is_empty() && self.is_empty() {
            return String::new();
        }
        let vp_restored = if is_json_args {
            self.args.push(chunk, id_map, force_win_forward_slash)
        } else {
            self.response_paths.push(chunk, id_map)
        };

        // Stage 2 (Git SHAs): strictly downstream of virtual paths in its own `sha_buf`.
        let sha_restored = if !id_map.has_git_shas() && self.sha_buf.is_empty() {
            vp_restored
        } else {
            self.sha_buf.push_str(&vp_restored);
            if self.sha_buf.is_empty() {
                String::new()
            } else {
                let next_is_non_hex = self.args.pending_starts_with_non_hex();
                let sha_hold = if next_is_non_hex {
                    None
                } else {
                    id_map.find_trailing_candidate_git_sha_start(&self.sha_buf)
                };
                let ready_sha = match sha_hold {
                    Some(0) => String::new(),
                    Some(pos) => {
                        let head = self.sha_buf[..pos].to_owned();
                        let tail = self.sha_buf[pos..].to_owned();
                        self.sha_buf = tail;
                        head
                    }
                    None => std::mem::take(&mut self.sha_buf),
                };
                if ready_sha.is_empty() {
                    String::new()
                } else {
                    id_map.restore_git_shas_in_text(&ready_sha)
                }
            }
        };

        // Stage 3 (Reversible brand aliases): strictly downstream in its own `brand_buf`.
        if !id_map.has_brand_aliases() && self.brand_buf.is_empty() {
            return sha_restored;
        }
        self.brand_buf.push_str(&sha_restored);
        if self.brand_buf.is_empty() {
            return String::new();
        }
        let brand_hold = if id_map.has_brand_aliases() {
            id_map.find_trailing_incomplete_brand_alias_start(&self.brand_buf)
        } else {
            None
        };
        let ready_brand = match brand_hold {
            Some(0) => return String::new(),
            Some(pos) => {
                let head = self.brand_buf[..pos].to_owned();
                let tail = self.brand_buf[pos..].to_owned();
                self.brand_buf = tail;
                head
            }
            None => std::mem::take(&mut self.brand_buf),
        };
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&ready_brand)
        } else {
            id_map.restore_brand_aliases_in_text(&ready_brand)
        }
    }

    pub fn flush(&mut self, id_map: &AttemptIdMap, is_json_args: bool) -> String {
        self.flush_with_win_forward_slash(id_map, is_json_args, false)
    }

    pub fn flush_with_win_forward_slash(
        &mut self,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if self.is_empty() {
            self.args.prev_context.clear();
            return String::new();
        }
        let vp_restored = if is_json_args {
            self.args.flush(id_map, force_win_forward_slash)
        } else {
            self.response_paths.flush(id_map)
        };
        self.sha_buf.push_str(&vp_restored);
        let final_sha_in = std::mem::take(&mut self.sha_buf);
        let final_sha = id_map.restore_git_shas_in_text(&final_sha_in);
        self.brand_buf.push_str(&final_sha);
        let final_brand = std::mem::take(&mut self.brand_buf);
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&final_brand)
        } else {
            id_map.restore_brand_aliases_in_text(&final_brand)
        }
    }
}
