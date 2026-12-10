//! Three-tier fail-closed SSOT loader & hot-reloadable registry for the Claude Code
//! wire protocol specification (`src/config/claude-code-spec.json`, synced byte-identically
//! with CRAG `crates/crag-runtime/src/protocol_spec.json`).
//!
//! Priority order (fail-closed with automatic fallback to next tier on missing/invalid file):
//!   1. Manual local override: `KIN_CLAUDE_CODE_SPEC_PATH` env var OR
//!      `<project_root>/data/claude-code-spec.override.json`
//!   2. Cloud CRAG-derived spec: `<project_root>/share/crag/kernels/v2/current-spec.json`
//!   3. Compiled embedded baseline: `include_str!("../../../../src/config/claude-code-spec.json")`
//!
//! Security guarantee: error messages and fallback warnings NEVER echo file contents.

use crate::crypto_util::{hex_encode_lower, sha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

pub const EMBEDDED_CLAUDE_CODE_SPEC_JSON: &str =
    include_str!("../../../../src/config/claude-code-spec.json");
pub const SPEC_OVERRIDE_ENV: &str = "KIN_CLAUDE_CODE_SPEC_PATH";
pub const OVERRIDE_SPEC_REL_PATH: &str = "data/claude-code-spec.override.json";
pub const CLOUD_SPEC_REL_PATH: &str = "share/crag/kernels/v2/protocol-spec.json";
pub const LEGACY_CLOUD_SPEC_REL_PATH: &str = "share/crag/kernels/v2/current-spec.json";
pub const MAX_SPEC_FILE_BYTES: u64 = 2 << 20; // 2 MiB hard upper bound

/// Hop-by-hop, credential, and gateway-internal headers that must NEVER be accepted
/// as caller-forwarded headers even if listed in a spec override.
pub const FORBIDDEN_INBOUND_FORWARD_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "host",
    "content-length",
    "connection",
    "accept-encoding",
    "transfer-encoding",
    "keep-alive",
    "proxy-connection",
    "upgrade",
    "cookie",
    "x-claude-code-upload-ahead",
    "x-kin-internal-token",
    "x-internal-token",
];

/// Baseline official server tool base names (paired with spec `provider_tool_names`
/// & `provider_execution_extra_names`).
const BASELINE_SERVER_TOOL_NAMES: &[&str] = &[
    "web_search",
    "web_fetch",
    "code_execution",
    "str_replace_based_edit_tool",
    "str_replace_editor",
    "bash",
    "computer",
    "memory",
    "advisor",
    "tool_search_tool_regex",
    "tool_search_tool_bm25",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecSourceTier {
    ManualOverride,
    CloudCrag,
    EmbeddedBaseline,
}

impl SpecSourceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManualOverride => "manual_override",
            Self::CloudCrag => "cloud_crag",
            Self::EmbeddedBaseline => "embedded_baseline",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VersionPolicy {
    pub min_supported_version: String,
    pub max_supported_version: String,
    pub clamp_above_ceiling: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpecSourceMeta {
    #[serde(default)]
    pub elf_sha256: Option<String>,
    #[serde(default)]
    pub build_date: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub bunfs_modules: Option<u64>,
    #[serde(default)]
    pub skills_count: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeaderSpec {
    pub inbound_forward_exact: BTreeSet<String>,
    pub inbound_forward_prefixes: Vec<String>,
    pub response_allow_exact: BTreeSet<String>,
    pub response_allow_prefixes: Vec<String>,
    pub wire_order: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WireDefaultsSpec {
    pub anthropic_version: String,
    pub stainless_package: String,
    pub stainless_runtime_version: String,
    pub static_headers: BTreeMap<String, String>,
    pub headers: HeaderSpec,
    pub billing_labels_order: Vec<String>,
    pub default_betas: BTreeMap<String, Vec<String>>,
    pub known_betas: BTreeSet<String>,
    pub captured_selectors: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConditionalFieldRule {
    #[serde(default)]
    pub required_beta: Option<String>,
    #[serde(default)]
    pub beta_default: Option<String>,
    #[serde(default)]
    pub beta_list: Option<String>,
    #[serde(default)]
    pub capability: Option<String>,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub legacy_fast_beta: Option<String>,
    #[serde(default)]
    pub forbid_legacy_haiku: bool,
    #[serde(default)]
    pub max_length: Option<usize>,
    #[serde(default)]
    pub on_unsupported: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TopLevelFieldsSpec {
    pub unknown_policy: String,
    pub core: BTreeSet<String>,
    pub conditional: BTreeMap<String, ConditionalFieldRule>,
    pub silent_strip: BTreeSet<String>,
    pub crag_internal: BTreeSet<String>,
    pub reject_unrepresentable: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NestedSchemasSpec {
    pub thinking_keys: BTreeSet<String>,
    pub tool_choice_keys: BTreeSet<String>,
    pub output_config_keys: BTreeSet<String>,
    pub context_management_keys: BTreeSet<String>,
    pub message_keys: BTreeSet<String>,
    pub cache_control_keys: BTreeSet<String>,
    pub custom_tool_keys: BTreeSet<String>,
    pub advisor_tool_keys: BTreeSet<String>,
    pub provider_tool_names: BTreeMap<String, String>,
    pub provider_execution_extra_names: BTreeSet<String>,
    pub provider_history_block_types: BTreeSet<String>,
    pub block_keys_by_type: BTreeMap<String, BTreeSet<String>>,
    pub inline_tool_keys_by_type: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolsSpec {
    pub native_tools_mode_default: String,
    pub official_tool_rewrite_policy: String,
    pub official_builtin_names: BTreeSet<String>,
    pub tool_field_betas: BTreeMap<String, String>,
    pub provider_tool_type_prefixes: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpecInvariants {
    #[serde(default)]
    pub max_cache_breakpoints: usize,
    #[serde(default)]
    pub cache_ttl_order: Vec<String>,
    #[serde(default)]
    pub mid_system_must_precede_assistant_or_end: bool,
    #[serde(default)]
    pub compaction_requires_compact_edit: bool,
    #[serde(default)]
    pub feature_beta_atomic_pairing: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelGroupsSpec {
    #[serde(default)]
    pub per_turn_models: BTreeSet<String>,
    #[serde(default)]
    pub mid_tool_change_models: BTreeSet<String>,
    #[serde(default)]
    pub mid_output_config_models: BTreeSet<String>,
    #[serde(default)]
    pub fast_mode_models: BTreeSet<String>,
    #[serde(default)]
    pub legacy_fast_mode_models: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelOutputTokensSpec {
    #[serde(default)]
    pub default: u64,
    #[serde(default)]
    pub upper: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelSpecEntry {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub knowledge_cutoff: Option<String>,
    #[serde(default)]
    pub pricing: String,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub max_output_tokens: ModelOutputTokensSpec,
    #[serde(default)]
    pub fallback_3p: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ClaudeCodeSpec {
    pub schema_version: u32,
    pub spec_revision: String,
    pub claude_version: String,
    pub sha256: String,
    pub version_policy: VersionPolicy,
    pub source: SpecSourceMeta,
    pub wire_defaults: WireDefaultsSpec,
    pub top_level_fields: TopLevelFieldsSpec,
    pub nested_schemas: NestedSchemasSpec,
    pub tools: ToolsSpec,
    pub invariants: SpecInvariants,
    pub per_family: BTreeMap<String, String>,
    pub model_groups: ModelGroupsSpec,
    pub models: Vec<ModelSpecEntry>,
    provider_tool_name_set: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct LoadedClaudeCodeSpec {
    pub spec: Arc<ClaudeCodeSpec>,
    pub source: SpecSourceTier,
    pub effective_path: Option<PathBuf>,
    pub fallback_warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpecReloadOutcome {
    pub effective_path: Option<PathBuf>,
    pub spec_revision: String,
    pub claude_version: String,
    pub spec_sha256: String,
    pub source_tier: SpecSourceTier,
    pub fallback_warnings: Vec<String>,
    #[serde(default)]
    pub explicit_override_failed: bool,
}

// --- Raw JSON deserialization types (strictly validated during load) ---

#[derive(Deserialize)]
struct RawClaudeCodeSpec {
    schema_version: u32,
    spec_revision: String,
    claude_version: String,
    version_policy: RawVersionPolicy,
    #[serde(default)]
    source: SpecSourceMeta,
    wire_defaults: RawWireDefaults,
    top_level_fields: RawTopLevelFields,
    nested_schemas: RawNestedSchemas,
    tools: RawToolsSpec,
    #[serde(default)]
    invariants: SpecInvariants,
    #[serde(default)]
    per_family: BTreeMap<String, String>,
    #[serde(default)]
    model_groups: RawModelGroups,
    #[serde(default)]
    models: Vec<ModelSpecEntry>,
}

#[derive(Deserialize)]
struct RawVersionPolicy {
    min_supported_version: String,
    max_supported_version: String,
    clamp_above_ceiling: bool,
}

#[derive(Deserialize)]
struct RawWireDefaults {
    anthropic_version: String,
    #[serde(default)]
    stainless_package: String,
    #[serde(default)]
    stainless_runtime_version: String,
    #[serde(default)]
    static_headers: BTreeMap<String, String>,
    headers: RawHeaderSpec,
    #[serde(default)]
    billing_labels_order: Vec<String>,
    #[serde(default)]
    default_betas: BTreeMap<String, Vec<String>>,
    known_betas: Vec<String>,
    #[serde(default)]
    captured_selectors: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct RawHeaderSpec {
    #[serde(default)]
    inbound_forward_exact: Vec<String>,
    #[serde(default)]
    inbound_forward_prefixes: Vec<String>,
    #[serde(default)]
    response_allow_exact: Vec<String>,
    #[serde(default)]
    response_allow_prefixes: Vec<String>,
    #[serde(default)]
    wire_order: Vec<String>,
}

#[derive(Deserialize)]
struct RawTopLevelFields {
    unknown_policy: String,
    core: Vec<String>,
    #[serde(default)]
    conditional: BTreeMap<String, ConditionalFieldRule>,
    #[serde(default)]
    silent_strip: Vec<String>,
    #[serde(default)]
    crag_internal: Vec<String>,
    #[serde(default)]
    reject_unrepresentable: Vec<String>,
}

#[derive(Deserialize)]
struct RawNestedSchemas {
    #[serde(default)]
    thinking_keys: Vec<String>,
    #[serde(default)]
    tool_choice_keys: Vec<String>,
    #[serde(default)]
    output_config_keys: Vec<String>,
    #[serde(default)]
    context_management_keys: Vec<String>,
    #[serde(default)]
    message_keys: Vec<String>,
    #[serde(default)]
    cache_control_keys: Vec<String>,
    custom_tool_keys: Vec<String>,
    #[serde(default)]
    advisor_tool_keys: Vec<String>,
    #[serde(default)]
    provider_tool_names: BTreeMap<String, String>,
    #[serde(default)]
    provider_execution_extra_names: Vec<String>,
    #[serde(default)]
    provider_history_block_types: Vec<String>,
    #[serde(default)]
    block_keys_by_type: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    inline_tool_keys_by_type: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct RawToolsSpec {
    native_tools_mode_default: String,
    official_tool_rewrite_policy: String,
    official_builtin_names: Vec<String>,
    tool_field_betas: BTreeMap<String, String>,
    provider_tool_type_prefixes: Vec<String>,
}

#[derive(Default, Deserialize)]
struct RawModelGroups {
    #[serde(default)]
    per_turn_models: Vec<String>,
    #[serde(default)]
    mid_tool_change_models: Vec<String>,
    #[serde(default)]
    mid_output_config_models: Vec<String>,
    #[serde(default)]
    fast_mode_models: Vec<String>,
    #[serde(default)]
    legacy_fast_mode_models: Vec<String>,
}

fn is_valid_semver_triplet(ver: &str) -> bool {
    let mut parts = ver.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && !c.is_empty()
        && a.bytes().all(|ch| ch.is_ascii_digit())
        && b.bytes().all(|ch| ch.is_ascii_digit())
        && c.bytes().all(|ch| ch.is_ascii_digit())
}

fn clean_set(items: Vec<String>, lowercase: bool) -> BTreeSet<String> {
    items
        .into_iter()
        .map(|s| {
            let trimmed = s.trim();
            if lowercase {
                trimmed.to_ascii_lowercase()
            } else {
                trimmed.to_owned()
            }
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn clean_vec(items: Vec<String>, lowercase: bool) -> Vec<String> {
    items
        .into_iter()
        .map(|s| {
            let trimmed = s.trim();
            if lowercase {
                trimmed.to_ascii_lowercase()
            } else {
                trimmed.to_owned()
            }
        })
        .filter(|s| !s.is_empty())
        .collect()
}

impl ClaudeCodeSpec {
    /// Parse and strictly validate a `claude-code-spec.json` payload.
    /// Returned errors NEVER include raw file content or raw field values.
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        let parsed: RawClaudeCodeSpec = serde_json::from_str(raw).map_err(|e| {
            format!(
                "invalid spec JSON ({:?} at line {}, column {})",
                e.classify(),
                e.line(),
                e.column()
            )
        })?;

        if parsed.schema_version != 1 {
            return Err("invalid spec: unsupported schema_version".to_owned());
        }

        let spec_revision = parsed.spec_revision.trim().to_owned();
        if spec_revision.is_empty() {
            return Err("invalid spec: missing or empty spec_revision".to_owned());
        }

        let claude_version = parsed.claude_version.trim().to_owned();
        if !is_valid_semver_triplet(&claude_version) {
            return Err("invalid spec: invalid claude_version".to_owned());
        }

        let min_supported = parsed
            .version_policy
            .min_supported_version
            .trim()
            .to_owned();
        let max_supported = parsed
            .version_policy
            .max_supported_version
            .trim()
            .to_owned();
        if !is_valid_semver_triplet(&min_supported) || !is_valid_semver_triplet(&max_supported) {
            return Err("invalid spec: invalid version_policy bounds".to_owned());
        }
        let version_policy = VersionPolicy {
            min_supported_version: min_supported,
            max_supported_version: max_supported,
            clamp_above_ceiling: parsed.version_policy.clamp_above_ceiling,
        };

        let anthropic_version = parsed.wire_defaults.anthropic_version.trim().to_owned();
        if anthropic_version.is_empty() {
            return Err("invalid spec: missing wire_defaults.anthropic_version".to_owned());
        }

        let known_betas = clean_set(parsed.wire_defaults.known_betas, false);
        if known_betas.is_empty() {
            return Err("invalid spec: wire_defaults.known_betas must not be empty".to_owned());
        }

        let mut static_headers = BTreeMap::new();
        for (k, v) in parsed.wire_defaults.static_headers {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if !key.is_empty()
                && !val.is_empty()
                && !val.contains('\r')
                && !val.contains('\n')
                && !FORBIDDEN_INBOUND_FORWARD_HEADERS.contains(&key.as_str())
            {
                static_headers.insert(key, val);
            }
        }

        let inbound_forward_exact: BTreeSet<String> = parsed
            .wire_defaults
            .headers
            .inbound_forward_exact
            .into_iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty() && !FORBIDDEN_INBOUND_FORWARD_HEADERS.contains(&h.as_str()))
            .collect();
        let inbound_forward_prefixes =
            clean_vec(parsed.wire_defaults.headers.inbound_forward_prefixes, true);
        let response_allow_exact =
            clean_set(parsed.wire_defaults.headers.response_allow_exact, true);
        let response_allow_prefixes =
            clean_vec(parsed.wire_defaults.headers.response_allow_prefixes, true);
        let wire_order = clean_vec(parsed.wire_defaults.headers.wire_order, false);
        if response_allow_exact.is_empty() && response_allow_prefixes.is_empty() {
            return Err("invalid spec: wire_defaults.headers response allowlist empty".to_owned());
        }

        let wire_defaults = WireDefaultsSpec {
            anthropic_version,
            stainless_package: parsed.wire_defaults.stainless_package.trim().to_owned(),
            stainless_runtime_version: parsed
                .wire_defaults
                .stainless_runtime_version
                .trim()
                .to_owned(),
            static_headers,
            headers: HeaderSpec {
                inbound_forward_exact,
                inbound_forward_prefixes,
                response_allow_exact,
                response_allow_prefixes,
                wire_order,
            },
            billing_labels_order: clean_vec(parsed.wire_defaults.billing_labels_order, false),
            default_betas: parsed.wire_defaults.default_betas,
            known_betas,
            captured_selectors: parsed.wire_defaults.captured_selectors,
        };

        let unknown_policy = parsed.top_level_fields.unknown_policy.trim().to_owned();
        if unknown_policy != "strip" && unknown_policy != "reject" {
            return Err(
                "invalid spec: top_level_fields.unknown_policy must be strip or reject".to_owned(),
            );
        }
        let core = clean_set(parsed.top_level_fields.core, false);
        if !core.contains("model") || !core.contains("messages") {
            return Err(
                "invalid spec: top_level_fields.core must contain model and messages".to_owned(),
            );
        }
        let top_level_fields = TopLevelFieldsSpec {
            unknown_policy,
            core,
            conditional: parsed.top_level_fields.conditional,
            silent_strip: clean_set(parsed.top_level_fields.silent_strip, false),
            crag_internal: clean_set(parsed.top_level_fields.crag_internal, false),
            reject_unrepresentable: clean_set(
                parsed.top_level_fields.reject_unrepresentable,
                false,
            ),
        };

        let custom_tool_keys = clean_set(parsed.nested_schemas.custom_tool_keys, false);
        if !custom_tool_keys.contains("name") || !custom_tool_keys.contains("input_schema") {
            return Err(
                "invalid spec: nested_schemas.custom_tool_keys must contain name and input_schema"
                    .to_owned(),
            );
        }

        let block_keys_by_type = parsed
            .nested_schemas
            .block_keys_by_type
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.trim().to_owned();
                (!key.is_empty()).then(|| (key, clean_set(v, false)))
            })
            .collect();
        let inline_tool_keys_by_type = parsed
            .nested_schemas
            .inline_tool_keys_by_type
            .into_iter()
            .filter_map(|(k, v)| {
                let key = k.trim().to_owned();
                (!key.is_empty()).then(|| (key, clean_set(v, false)))
            })
            .collect();

        let provider_tool_names: BTreeMap<String, String> = parsed
            .nested_schemas
            .provider_tool_names
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_owned();
                let v = v.trim().to_owned();
                (!k.is_empty() && !v.is_empty()).then_some((k, v))
            })
            .collect();
        let provider_execution_extra_names =
            clean_set(parsed.nested_schemas.provider_execution_extra_names, false);

        let mut provider_tool_name_set: BTreeSet<String> = BASELINE_SERVER_TOOL_NAMES
            .iter()
            .map(|&s| s.to_owned())
            .collect();
        for name in provider_tool_names.values() {
            provider_tool_name_set.insert(name.clone());
        }
        for name in &provider_execution_extra_names {
            provider_tool_name_set.insert(name.clone());
        }

        let nested_schemas = NestedSchemasSpec {
            thinking_keys: clean_set(parsed.nested_schemas.thinking_keys, false),
            tool_choice_keys: clean_set(parsed.nested_schemas.tool_choice_keys, false),
            output_config_keys: clean_set(parsed.nested_schemas.output_config_keys, false),
            context_management_keys: clean_set(
                parsed.nested_schemas.context_management_keys,
                false,
            ),
            message_keys: clean_set(parsed.nested_schemas.message_keys, false),
            cache_control_keys: clean_set(parsed.nested_schemas.cache_control_keys, false),
            custom_tool_keys,
            advisor_tool_keys: clean_set(parsed.nested_schemas.advisor_tool_keys, false),
            provider_tool_names,
            provider_execution_extra_names,
            provider_history_block_types: clean_set(
                parsed.nested_schemas.provider_history_block_types,
                false,
            ),
            block_keys_by_type,
            inline_tool_keys_by_type,
        };

        let native_tools_mode_default = parsed.tools.native_tools_mode_default.trim().to_owned();
        if native_tools_mode_default.is_empty() {
            return Err(
                "invalid spec: tools.native_tools_mode_default must not be empty".to_owned(),
            );
        }
        let official_tool_rewrite_policy =
            parsed.tools.official_tool_rewrite_policy.trim().to_owned();
        if official_tool_rewrite_policy.is_empty() {
            return Err(
                "invalid spec: tools.official_tool_rewrite_policy must not be empty".to_owned(),
            );
        }
        let official_builtin_names = clean_set(parsed.tools.official_builtin_names, false);
        if official_builtin_names.is_empty() {
            return Err("invalid spec: tools.official_builtin_names must not be empty".to_owned());
        }
        let tool_field_betas: BTreeMap<String, String> = parsed
            .tools
            .tool_field_betas
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_owned();
                let v = v.trim().to_owned();
                (!k.is_empty() && !v.is_empty()).then_some((k, v))
            })
            .collect();
        if tool_field_betas.is_empty() {
            return Err("invalid spec: tools.tool_field_betas must not be empty".to_owned());
        }
        let provider_tool_type_prefixes =
            clean_vec(parsed.tools.provider_tool_type_prefixes, false);
        if provider_tool_type_prefixes.is_empty() {
            return Err(
                "invalid spec: tools.provider_tool_type_prefixes must not be empty".to_owned(),
            );
        }

        let tools = ToolsSpec {
            native_tools_mode_default,
            official_tool_rewrite_policy,
            official_builtin_names,
            tool_field_betas,
            provider_tool_type_prefixes,
        };

        let normalized_lf = raw.replace("\r\n", "\n");
        let sha = hex_encode_lower(&sha256(normalized_lf.as_bytes()));

        Ok(Self {
            schema_version: parsed.schema_version,
            spec_revision,
            claude_version,
            sha256: sha,
            version_policy,
            source: parsed.source,
            wire_defaults,
            top_level_fields,
            nested_schemas,
            tools,
            invariants: parsed.invariants,
            per_family: parsed.per_family,
            model_groups: ModelGroupsSpec {
                per_turn_models: clean_set(parsed.model_groups.per_turn_models, false),
                mid_tool_change_models: clean_set(
                    parsed.model_groups.mid_tool_change_models,
                    false,
                ),
                mid_output_config_models: clean_set(
                    parsed.model_groups.mid_output_config_models,
                    false,
                ),
                fast_mode_models: clean_set(parsed.model_groups.fast_mode_models, false),
                legacy_fast_mode_models: clean_set(
                    parsed.model_groups.legacy_fast_mode_models,
                    false,
                ),
            },
            models: parsed.models,
            provider_tool_name_set,
        })
    }

    /// Read and strictly validate a spec file from disk with size & UTF-8 bounds.
    /// NEVER includes file contents in error messages.
    pub fn load_from_path(path: &Path) -> Result<Self, SpecFileLoadError> {
        let file = std::fs::File::open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SpecFileLoadError::NotFound
            } else {
                SpecFileLoadError::Invalid(format!("failed to open spec file ({:?})", e.kind()))
            }
        })?;
        let meta = file.metadata().map_err(|e| {
            SpecFileLoadError::Invalid(format!("failed to stat spec file ({:?})", e.kind()))
        })?;
        if !meta.is_file() {
            return Err(SpecFileLoadError::Invalid(
                "spec path is not a regular file".to_owned(),
            ));
        }
        if meta.len() > MAX_SPEC_FILE_BYTES {
            return Err(SpecFileLoadError::Invalid(format!(
                "spec file exceeds {MAX_SPEC_FILE_BYTES} bytes"
            )));
        }
        let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        file.take(MAX_SPEC_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| {
                SpecFileLoadError::Invalid(format!("failed to read spec file ({:?})", e.kind()))
            })?;
        if (buf.len() as u64) > MAX_SPEC_FILE_BYTES {
            return Err(SpecFileLoadError::Invalid(format!(
                "spec file exceeds {MAX_SPEC_FILE_BYTES} bytes"
            )));
        }
        let raw = String::from_utf8(buf)
            .map_err(|_| SpecFileLoadError::Invalid("spec file is not valid UTF-8".to_owned()))?;
        Self::parse_str(&raw).map_err(SpecFileLoadError::Invalid)
    }

    pub fn embedded() -> Self {
        Self::parse_str(EMBEDDED_CLAUDE_CODE_SPEC_JSON)
            .expect("embedded src/config/claude-code-spec.json must be valid")
    }

    pub fn is_official_builtin_tool(&self, name: &str) -> bool {
        self.tools.official_builtin_names.contains(name)
    }

    pub fn is_provider_tool_type(&self, tool_type: &str) -> bool {
        let ty = tool_type.trim();
        if ty.is_empty() || ty == "custom" || ty == "function" {
            return false;
        }
        if self.nested_schemas.provider_tool_names.contains_key(ty) {
            return true;
        }
        if ty == "str_replace_based_edit_tool" {
            return true;
        }
        self.tools
            .provider_tool_type_prefixes
            .iter()
            .any(|prefix| ty.starts_with(prefix.as_str()))
    }

    pub fn is_provider_tool_name(&self, name: &str) -> bool {
        self.provider_tool_name_set.contains(name.trim())
    }

    pub fn is_unrepresentable_top_level_field(&self, key: &str) -> bool {
        self.top_level_fields.reject_unrepresentable.contains(key)
    }

    pub fn is_allowed_top_level_field(&self, key: &str, allow_crag_internal: bool) -> bool {
        self.top_level_fields.core.contains(key)
            || self.top_level_fields.conditional.contains_key(key)
            || (allow_crag_internal && self.top_level_fields.crag_internal.contains(key))
    }

    pub fn is_silent_strip_top_level_field(&self, key: &str) -> bool {
        self.top_level_fields.silent_strip.contains(key)
    }

    pub fn default_native_tools_mode(&self) -> &str {
        &self.tools.native_tools_mode_default
    }

    pub fn passthrough_verified_direct_tools(&self) -> bool {
        self.tools.official_tool_rewrite_policy == "passthrough_verified_direct"
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpecFileLoadError {
    NotFound,
    Invalid(String),
}

#[derive(Clone, Debug)]
struct SpecTierConfig {
    project_root: Option<PathBuf>,
    explicit_override_path: Option<PathBuf>,
    explicit_cloud_path: Option<PathBuf>,
    read_env: bool,
}

impl SpecTierConfig {
    fn resolve_tier1(&self, one_shot_override: Option<&Path>) -> (Option<PathBuf>, bool) {
        if let Some(p) = one_shot_override {
            return (Some(p.to_path_buf()), true);
        }
        if let Some(ref p) = self.explicit_override_path {
            return (Some(p.clone()), true);
        }
        if self.read_env {
            if let Ok(env_val) = std::env::var(SPEC_OVERRIDE_ENV) {
                let trimmed = env_val.trim();
                if !trimmed.is_empty() {
                    return (Some(PathBuf::from(trimmed)), true);
                }
            }
        }
        (
            self.project_root
                .as_ref()
                .map(|root| root.join(OVERRIDE_SPEC_REL_PATH)),
            false,
        )
    }

    fn resolve_tier2_candidates(&self) -> Vec<PathBuf> {
        if let Some(ref p) = self.explicit_cloud_path {
            return vec![p.clone()];
        }
        let Some(ref root) = self.project_root else {
            return Vec::new();
        };
        vec![
            root.join(CLOUD_SPEC_REL_PATH),
            root.join(LEGACY_CLOUD_SPEC_REL_PATH),
        ]
    }
}

fn load_three_tier(
    cfg: &SpecTierConfig,
    one_shot_override: Option<&Path>,
    embedded: &Arc<ClaudeCodeSpec>,
) -> LoadedClaudeCodeSpec {
    let mut warnings: Vec<String> = Vec::new();

    // Tier 1: Manual override (KIN_CLAUDE_CODE_SPEC_PATH or <project_root>/data/claude-code-spec.override.json)
    let (tier1_path, tier1_explicit) = cfg.resolve_tier1(one_shot_override);
    if let Some(path) = tier1_path {
        match ClaudeCodeSpec::load_from_path(&path) {
            Ok(spec) => {
                return LoadedClaudeCodeSpec {
                    spec: Arc::new(spec),
                    source: SpecSourceTier::ManualOverride,
                    effective_path: Some(path),
                    fallback_warnings: warnings,
                };
            }
            Err(SpecFileLoadError::NotFound) => {
                if tier1_explicit {
                    tracing::warn!(
                        tier = "manual_override",
                        "explicit override spec path not found; falling back to next tier"
                    );
                    warnings.push(
                        "tier1_manual_override: file not found; falling back to next tier"
                            .to_owned(),
                    );
                }
            }
            Err(SpecFileLoadError::Invalid(reason)) => {
                tracing::warn!(
                    tier = "manual_override",
                    reason = %reason,
                    "manual override spec invalid; falling back fail-closed to next tier"
                );
                warnings.push(format!(
                    "tier1_manual_override: {reason}; falling back to next tier"
                ));
            }
        }
    }

    // Tier 2: Cloud CRAG-derived spec (`share/crag/kernels/v2/protocol-spec.json`,
    // with backward-compatible fallback to `share/crag/kernels/v2/current-spec.json`).
    for path in cfg.resolve_tier2_candidates() {
        match ClaudeCodeSpec::load_from_path(&path) {
            Ok(spec) => {
                return LoadedClaudeCodeSpec {
                    spec: Arc::new(spec),
                    source: SpecSourceTier::CloudCrag,
                    effective_path: Some(path),
                    fallback_warnings: warnings,
                };
            }
            Err(SpecFileLoadError::NotFound) => {}
            Err(SpecFileLoadError::Invalid(reason)) => {
                tracing::warn!(
                    tier = "cloud_crag",
                    reason = %reason,
                    "cloud CRAG spec invalid; falling back fail-closed to next candidate/embedded baseline"
                );
                warnings.push(format!(
                    "tier2_cloud_crag: {reason}; falling back to embedded baseline"
                ));
            }
        }
    }

    // Tier 3: Compiled embedded baseline
    LoadedClaudeCodeSpec {
        spec: Arc::clone(embedded),
        source: SpecSourceTier::EmbeddedBaseline,
        effective_path: None,
        fallback_warnings: warnings,
    }
}

/// Hot-reloadable 3-tier Claude Code protocol specification registry with atomic `Arc` swap.
/// Uses `std::sync::RwLock<Arc<LoadedClaudeCodeSpec>>` (zero extra deps / preserves `Cargo.lock`).
pub struct SpecRegistry {
    active: RwLock<Arc<LoadedClaudeCodeSpec>>,
    embedded: Arc<ClaudeCodeSpec>,
    config: RwLock<SpecTierConfig>,
}

impl std::fmt::Debug for SpecRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let cur = self.current();
        f.debug_struct("SpecRegistry")
            .field("source", &cur.source)
            .field("claude_version", &cur.spec.claude_version)
            .field("spec_revision", &cur.spec.spec_revision)
            .field("effective_path", &cur.effective_path)
            .finish()
    }
}

impl SpecRegistry {
    /// Construct a 3-tier registry rooted at `project_root` (checks `KIN_CLAUDE_CODE_SPEC_PATH`
    /// env var or `<project_root>/data/claude-code-spec.override.json` -> `<project_root>/share/crag/kernels/v2/current-spec.json`
    /// -> compiled embedded baseline).
    pub fn new(project_root: PathBuf) -> Self {
        let embedded = Arc::new(ClaudeCodeSpec::embedded());
        let cfg = SpecTierConfig {
            project_root: Some(project_root),
            explicit_override_path: None,
            explicit_cloud_path: None,
            read_env: true,
        };
        let initial = load_three_tier(&cfg, None, &embedded);
        Self {
            active: RwLock::new(Arc::new(initial)),
            embedded,
            config: RwLock::new(cfg),
        }
    }

    /// Construct a registry with explicit Tier 1 / Tier 2 paths (ignoring env vars; ideal for
    /// deterministic unit/integration tests).
    pub fn with_tier_paths(
        manual_override_path: Option<PathBuf>,
        cloud_spec_path: Option<PathBuf>,
    ) -> Self {
        let embedded = Arc::new(ClaudeCodeSpec::embedded());
        let cfg = SpecTierConfig {
            project_root: None,
            explicit_override_path: manual_override_path,
            explicit_cloud_path: cloud_spec_path,
            read_env: false,
        };
        let initial = load_three_tier(&cfg, None, &embedded);
        Self {
            active: RwLock::new(Arc::new(initial)),
            embedded,
            config: RwLock::new(cfg),
        }
    }

    /// Construct a registry initialized directly from the compiled embedded baseline
    /// (still respects `KIN_CLAUDE_CODE_SPEC_PATH` if set when `reload()` is called).
    pub fn embedded_default() -> Self {
        let embedded = Arc::new(ClaudeCodeSpec::embedded());
        let cfg = SpecTierConfig {
            project_root: None,
            explicit_override_path: None,
            explicit_cloud_path: None,
            read_env: true,
        };
        let initial = LoadedClaudeCodeSpec {
            spec: Arc::clone(&embedded),
            source: SpecSourceTier::EmbeddedBaseline,
            effective_path: None,
            fallback_warnings: Vec::new(),
        };
        Self {
            active: RwLock::new(Arc::new(initial)),
            embedded,
            config: RwLock::new(cfg),
        }
    }

    /// Snapshot of the currently active loaded spec + tier metadata.
    pub fn current(&self) -> Arc<LoadedClaudeCodeSpec> {
        Arc::clone(
            &self
                .active
                .read()
                .expect("spec registry active lock poisoned"),
        )
    }

    /// Convenience accessor returning just the active `Arc<ClaudeCodeSpec>`.
    pub fn spec(&self) -> Arc<ClaudeCodeSpec> {
        Arc::clone(&self.current().spec)
    }

    /// Returns the effective file path backing the active spec (`None` for embedded baseline).
    pub fn effective_path(&self) -> Option<PathBuf> {
        self.current().effective_path.clone()
    }

    /// Re-evaluate the 3-tier priority fail-closed and atomically swap the active spec.
    pub fn reload(&self) -> SpecReloadOutcome {
        self.reload_with_override_path(None)
    }

    /// Re-evaluate the 3-tier priority with an optional one-shot override path.
    /// When an explicit `override_path` is provided and fails to load/validate,
    /// preserves the currently active spec fail-closed and marks `explicit_override_failed = true`.
    pub fn reload_with_override_path(&self, override_path: Option<&Path>) -> SpecReloadOutcome {
        if let Some(explicit_path) = override_path {
            match ClaudeCodeSpec::load_from_path(explicit_path) {
                Ok(spec) => {
                    let loaded = LoadedClaudeCodeSpec {
                        spec: Arc::new(spec),
                        source: SpecSourceTier::ManualOverride,
                        effective_path: Some(explicit_path.to_path_buf()),
                        fallback_warnings: Vec::new(),
                    };
                    let outcome = SpecReloadOutcome {
                        effective_path: loaded.effective_path.clone(),
                        spec_revision: loaded.spec.spec_revision.clone(),
                        claude_version: loaded.spec.claude_version.clone(),
                        spec_sha256: loaded.spec.sha256.clone(),
                        source_tier: loaded.source,
                        fallback_warnings: Vec::new(),
                        explicit_override_failed: false,
                    };
                    *self
                        .active
                        .write()
                        .expect("spec registry active lock poisoned") = Arc::new(loaded);
                    return outcome;
                }
                Err(err) => {
                    let warning = match err {
                        SpecFileLoadError::NotFound => {
                            "tier1_manual_override: explicit override path not found; retaining active spec"
                                .to_owned()
                        }
                        SpecFileLoadError::Invalid(reason) => {
                            format!(
                                "tier1_manual_override: {reason}; retaining active spec"
                            )
                        }
                    };
                    tracing::warn!(
                        tier = "manual_override",
                        warning = %warning,
                        "explicit override spec reload rejected; keeping current active spec"
                    );
                    let cur = self.current();
                    return SpecReloadOutcome {
                        effective_path: cur.effective_path.clone(),
                        spec_revision: cur.spec.spec_revision.clone(),
                        claude_version: cur.spec.claude_version.clone(),
                        spec_sha256: cur.spec.sha256.clone(),
                        source_tier: cur.source,
                        fallback_warnings: vec![warning],
                        explicit_override_failed: true,
                    };
                }
            }
        }
        let cfg = self
            .config
            .read()
            .expect("spec registry config lock poisoned")
            .clone();
        let loaded = load_three_tier(&cfg, None, &self.embedded);
        let outcome = SpecReloadOutcome {
            effective_path: loaded.effective_path.clone(),
            spec_revision: loaded.spec.spec_revision.clone(),
            claude_version: loaded.spec.claude_version.clone(),
            spec_sha256: loaded.spec.sha256.clone(),
            source_tier: loaded.source,
            fallback_warnings: loaded.fallback_warnings.clone(),
            explicit_override_failed: false,
        };
        *self
            .active
            .write()
            .expect("spec registry active lock poisoned") = Arc::new(loaded);
        outcome
    }

    /// Configure/update `project_root` on an existing registry (e.g. `global_spec_registry()`)
    /// and immediately reload across the 3 tiers.
    pub fn set_project_root_and_reload(&self, project_root: PathBuf) -> SpecReloadOutcome {
        {
            let mut cfg = self
                .config
                .write()
                .expect("spec registry config lock poisoned");
            cfg.project_root = Some(project_root);
            cfg.explicit_override_path = None;
            cfg.explicit_cloud_path = None;
            cfg.read_env = true;
        }
        self.reload()
    }

    /// Atomically store a pre-built `LoadedClaudeCodeSpec` (useful for tests or controlled swaps).
    pub fn store_loaded(&self, loaded: LoadedClaudeCodeSpec) {
        *self
            .active
            .write()
            .expect("spec registry active lock poisoned") = Arc::new(loaded);
    }
}

static GLOBAL_SPEC_REGISTRY: LazyLock<Arc<SpecRegistry>> = LazyLock::new(|| {
    let embedded = Arc::new(ClaudeCodeSpec::embedded());
    let cfg = SpecTierConfig {
        project_root: None,
        explicit_override_path: None,
        explicit_cloud_path: None,
        read_env: true,
    };
    let initial = load_three_tier(&cfg, None, &embedded);
    Arc::new(SpecRegistry {
        active: RwLock::new(Arc::new(initial)),
        embedded,
        config: RwLock::new(cfg),
    })
});

/// Process-wide default `SpecRegistry` (callers without an explicit registry still read the live spec).
pub fn global_spec_registry() -> &'static Arc<SpecRegistry> {
    &GLOBAL_SPEC_REGISTRY
}

/// Lock-free read of the currently active process-wide `ClaudeCodeSpec`.
pub fn current_spec() -> Arc<ClaudeCodeSpec> {
    global_spec_registry().spec()
}

/// Lock-free read of the currently active process-wide `LoadedClaudeCodeSpec`.
pub fn current_loaded_spec() -> Arc<LoadedClaudeCodeSpec> {
    global_spec_registry().current()
}
