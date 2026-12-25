#!/usr/bin/env node
/**
 * Generate, sync, and verify the Claude Code protocol SSOT spec (`config/claude-code-spec.json`)
 * directly from unpacked reverse-engineering & live outbound capture artifacts
 * (e.g. `D:\cc-artifacts-reverse\products\2.1.321`).
 *
 * Usage:
 *   # Regenerate vm2api spec from a capture directory and sync byte-identical copy into crag-standalone:
 *   node tools/spec/sync-claude-code-spec.mjs \
 *     --capture-dir D:\cc-artifacts-reverse\products\2.1.321 \
 *     --sync-crag X:\crag-standalone\src\v2\protocol_spec.json
 *
 *   # Validate spec schema & optional cross-repo SHA-256 parity (CI-safe, no capture dir required):
 *   node tools/spec/sync-claude-code-spec.mjs --check \
 *     [--crag-spec X:\crag-standalone\src\v2\protocol_spec.json]
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)
const REPO_ROOT = path.resolve(__dirname, '../..')
const DEFAULT_OUT_PATH = path.join(REPO_ROOT, 'config', 'claude-code-spec.json')

const SCHEMA_VERSION = 1

/**
 * Full 2.1.321 `fDs` billing header label order (VERIFY.md + EXPERIENCE.md).
 * Default `hello` captures emit a subset; conditional labels append in this exact order.
 */
const DEFAULT_BILLING_LABELS_ORDER = [
  'cc_version',
  'cc_entrypoint',
  'cch',
  'cc_workload',
  'cc_is_subagent',
  'cc_prev_req',
  'cc_prompt_id',
  'cc_turn_origin',
  'cc_prompt_index',
  'cc_turn_index',
  'cc_gateway',
  'cc_project',
  'cc_project_src',
  'cc_prev_msg',
  'cc_prev_prompt_index',
  'cc_prev_turn_index',
  'cc_dispatch_entrypoint',
]

/**
 * Conditional / registered Claude Code betas present in 2.1.303–2.1.321 BunFS
 * registries (see `products/2.1.310/BETA-FIELDS.md` and `products/2.1.321/VERIFY.md`)
 * that do not appear in a minimal `hello` capture unless their feature triggers.
 */
const CONDITIONAL_REGISTERED_BETAS = [
  'advisor-tool-2026-03-01',
  'afk-mode-2026-01-31',
  'auto-mode-classifier-2026-07-16',
  'cache-keepalive-2026-09-03',
  'ccr-byoc-2025-07-29',
  'claude-code-side-query-2026-09-29',
  'compact-2026-01-12',
  'compact-2026-09-04',
  'context-1m-2025-08-07',
  'context-hint-2026-04-09',
  'dangerous-tool-use-2026-09-03',
  'environments-2025-11-01',
  'fallback-credit-2026-06-01',
  'fast-mode-2026-02-01',
  'files-api-2025-04-14',
  'inline-tools-2026-09-15',
  'mcp-client-2025-11-20',
  'mcp-servers-2025-12-04',
  'message-threads-2026-08-12',
  'mid-conversation-output-config-2026-07-01',
  'program-use-case-ids-2026-09-17',
  'prompt-caching-evict-2026-05-12',
  'redact-thinking-2026-02-12',
  'request-tags-2026-08-21',
  'server-side-fallback-2026-06-01',
  'server-side-fallback-2026-07-01',
  'structured-outputs-2025-12-15',
  'task-budgets-2026-03-13',
  'thinking-display-updates-2026-08-18',
  'thinking-resumption-2026-07-17',
  'timing-2026-09-09',
  'tool-search-tool-2025-10-19',
  'web-search-2025-03-05',
]

const TOP_LEVEL_FIELDS = {
  unknown_policy: 'strip',
  core: [
    'model',
    'messages',
    'system',
    'tools',
    'tool_choice',
    'max_tokens',
    'temperature',
    'top_p',
    'top_k',
    'stop_sequences',
    'thinking',
    'output_config',
    'context_management',
    'stream',
  ],
  conditional: {
    safeguards: {
      required_beta: 'dangerous-tool-use-2026-09-03',
      capability: 'request_safeguards',
      on_unsupported: 'strip',
    },
    speed: {
      values: ['standard', 'fast'],
      capability: 'request_speed',
      legacy_fast_beta: 'fast-mode-2026-02-01',
      on_unsupported: 'strip',
    },
    thread: {
      required_beta: 'message-threads-2026-08-12',
      capability: 'message_threads_beta',
      on_unsupported: 'strip',
    },
    thread_id: {
      required_beta: 'message-threads-2026-08-12',
      capability: 'message_threads_beta',
      on_unsupported: 'strip',
    },
    service_tier: {
      values: ['auto', 'standard_only'],
      capability: 'request_service_tier',
      on_unsupported: 'strip_auto_reject_standard_only',
    },
    diagnostics: {
      required_beta: 'cache-diagnosis-2026-04-07',
      capability: 'headless_claude_bridge_v1',
      forbid_legacy_haiku: true,
      on_unsupported: 'strip',
    },
    fallbacks: {
      beta_default: 'server-side-fallback-2026-07-01',
      beta_list: 'server-side-fallback-2026-06-01',
      capability: 'headless_claude_bridge_v1',
      on_unsupported: 'strip',
    },
    fallback_credit_token: {
      required_beta: 'fallback-credit-2026-06-01',
      capability: 'headless_claude_bridge_v1',
      max_length: 2048,
      on_unsupported: 'strip',
    },
    request_tags: {
      required_beta: 'request-tags-2026-08-21',
      capability: 'headless_claude_bridge_v1',
      on_unsupported: 'strip',
    },
    mcp_servers: {
      required_beta: 'mcp-client-2025-11-20',
      capability: 'headless_claude_bridge_v1',
      on_unsupported: 'strip',
    },
    container: {
      capability: 'headless_claude_bridge_v1',
      on_unsupported: 'strip',
    },
    inference_geo: {
      capability: 'headless_claude_bridge_v1',
      on_unsupported: 'strip',
    },
    cache_control: {
      on_unsupported: 'strip',
    },
  },
  silent_strip: [
    'metadata',
    'betas',
    'auto_compact_window',
    'caller_cwd',
    'user',
    'store',
    'stream_options',
    'gateway_policy',
    'request_context',
    'kin_outbound_shape',
    'request_id',
    'delivery_mode',
    'prompt_spec',
  ],
  crag_internal: [
    'crag_prompt',
    'crag_prompt_spec',
    'crag_options',
    'crag_model',
    'crag_persona_preset',
    'crag_prompt_version',
    'crag_env',
    'cache_ttl',
    'cacheTtl',
    'session_slots',
    'effort',
  ],
  reject_unrepresentable: [
    'seed',
    'logprobs',
    'top_logprobs',
    'logit_bias',
    'presence_penalty',
    'frequency_penalty',
    'audio',
    'prediction',
  ],
}

const NESTED_SCHEMAS = {
  thinking_keys: ['type', 'budget_tokens', 'display', 'block_binding'],
  tool_choice_keys: ['type', 'name', 'disable_parallel_tool_use'],
  output_config_keys: ['effort', 'format', 'task_budget'],
  context_management_keys: ['edits'],
  message_keys: ['role', 'content', 'output_config', 'clear_at'],
  cache_control_keys: ['type', 'ttl', 'scope', 'evict_on_complete'],
  custom_tool_keys: [
    'type',
    'name',
    'description',
    'input_schema',
    'strict',
    'eager_input_streaming',
    'defer_loading',
    'cache_control',
  ],
  advisor_tool_keys: ['type', 'name', 'model', 'max_uses', 'max_tokens', 'caching', 'defer_loading', 'cache_control'],
  provider_tool_names: {
    web_search_20250305: 'web_search',
    web_search_20260209: 'web_search',
    web_fetch_20250910: 'web_fetch',
    web_fetch_20260209: 'web_fetch',
    code_execution_20250522: 'code_execution',
    code_execution_20250825: 'code_execution',
    code_execution_20260120: 'code_execution',
    code_execution_20260521: 'code_execution',
    tool_search_tool_regex_20251119: 'tool_search_tool_regex',
    tool_search_tool_bm25_20251119: 'tool_search_tool_bm25',
  },
  provider_execution_extra_names: ['bash_code_execution', 'text_editor_code_execution'],
  provider_history_block_types: [
    'server_tool_use',
    'web_search_tool_result',
    'web_fetch_tool_result',
    'code_execution_tool_result',
    'bash_code_execution_tool_result',
    'text_editor_code_execution_tool_result',
    'tool_search_tool_result',
    'container_upload',
    'advisor_tool_result',
    'advisor_redacted_result',
  ],
  block_keys_by_type: {
    text: ['type', 'text', 'citations', 'cache_control'],
    image: ['type', 'source', 'cache_control'],
    document: ['type', 'source', 'title', 'context', 'citations', 'cache_control'],
    tool_use: ['type', 'id', 'name', 'input', 'caller', 'extension', 'cache_control'],
    tool_result: ['type', 'tool_use_id', 'content', 'is_error', 'cache_control'],
    thinking: ['type', 'thinking', 'signature'],
    redacted_thinking: ['type', 'data'],
    compaction: ['type', 'content', 'encrypted_content', 'cache_control'],
    search_result: ['type', 'source', 'title', 'content', 'citations', 'cache_control'],
    mcp_tool_use: ['type', 'id', 'name', 'server_name', 'input', 'cache_control'],
    mcp_tool_result: ['type', 'tool_use_id', 'content', 'is_error', 'cache_control'],
    tool_reference: ['type', 'tool_name', 'cache_control'],
    tool_addition: ['type', 'tool', 'cache_control'],
    tool_removal: ['type', 'tool', 'cache_control'],
  },
  inline_tool_keys_by_type: {
    tool_reference: ['type', 'name'],
    tool_definition: ['type', 'definition'],
  },
}

const INVARIANTS = {
  max_cache_breakpoints: 4,
  cache_ttl_order: ['1h', '5m'],
  mid_system_must_precede_assistant_or_end: true,
  compaction_requires_compact_edit: true,
  feature_beta_atomic_pairing: true,
}

function sha256Hex(text) {
  return crypto.createHash('sha256').update(text, 'utf8').digest('hex')
}

function parseVerifyMd(verifyText) {
  const match = (re) => {
    const m = verifyText.match(re)
    return m ? m[1].trim() : null
  }
  const elfBetasLine = match(/Beta strings present in this ELF[^:]*:\s*([^\n]+)/i) || ''
  const elfAddedBetas = [...elfBetasLine.matchAll(/`([a-z0-9-]+)`/gi)].map((m) => m[1])
  return {
    claude_version: match(/- release:\s*`([^`]+)`/i),
    build_date: match(/- manifest build date:\s*`([^`]+)`/i),
    commit: match(/- manifest commit:\s*`([^`]+)`/i),
    platform: match(/- platform:\s*`([^`]+)`/i) || 'linux-x64',
    elf_sha256: match(/- manifest SHA-256:\s*`([0-9a-f]{64})`/i),
    bunfs_modules: Number(match(/- BunFS modules:\s*`(\d+)`/i)) || null,
    skills_count: Number(match(/- extracted `SKILL\*` modules:\s*`(\d+)`/i)) || null,
    elf_added_betas: elfAddedBetas,
  }
}

function parseCapabilitiesString(raw) {
  if (Array.isArray(raw)) return raw.filter((v) => typeof v === 'string' && v.trim())
  if (typeof raw !== 'string' || !raw.trim()) return []
  return [...raw.matchAll(/"([^"]+)"/g)].map((m) => m[1])
}

function parseMaxOutputTokens(raw) {
  if (raw && typeof raw === 'object' && Number.isFinite(raw.default) && Number.isFinite(raw.upper)) {
    return { default: raw.default, upper: raw.upper }
  }
  if (typeof raw !== 'string') return null
  const def = raw.match(/default\s*:\s*(\d+)/i)
  const upper = raw.match(/upper\s*:\s*(\d+)/i)
  if (!def && !upper) return null
  return {
    default: def ? Number(def[1]) : Number(upper[1]),
    upper: upper ? Number(upper[1]) : Number(def[1]),
  }
}

function parseCatalog(catalogJson, bySelector = {}) {
  const root = Array.isArray(catalogJson) ? catalogJson[0] : catalogJson
  const rawList = Array.isArray(root?.entries) ? root.entries : Array.isArray(root?.models) ? root.models : null
  if (!rawList) {
    throw new Error('catalog.json missing entries[]/models[] array')
  }
  const models = []
  for (const raw of rawList) {
    if (!raw || typeof raw.id !== 'string') continue
    const maxOutput = parseMaxOutputTokens(raw.max_output_tokens)
    // Filter out non-inference signing/design artifact IDs that carry neither pricing nor output limits.
    if (!maxOutput && !raw.pricing && !raw.display_name) continue
    const capabilities = parseCapabilitiesString(raw.capabilities)
    models.push({
      id: raw.id,
      display_name: raw.display_name ?? null,
      knowledge_cutoff: raw.knowledge_cutoff ?? null,
      pricing: raw.pricing ?? null,
      default_effort: raw.object_bounded === false ? null : (raw.default_effort ?? null),
      max_output_tokens: maxOutput,
      fallback_3p: raw.fallback_3p ?? null,
      capabilities,
    })
  }
  const perFamily = { ...(root?.per_family || {}) }
  for (const family of ['opus', 'sonnet', 'haiku', 'fable']) {
    if (!perFamily[family] && typeof bySelector[family]?.model === 'string') {
      perFamily[family] = bySelector[family].model
    }
  }
  return {
    per_family: perFamily,
    models,
  }
}

function deriveModelGroups(models) {
  const hasCap = (m, cap) => Array.isArray(m.capabilities) && m.capabilities.includes(cap)
  const perTurn = models.filter((m) => hasCap(m, 'per_turn_effort')).map((m) => m.id)
  const midToolChange = models.filter((m) => hasCap(m, 'mid_conv_tool_change')).map((m) => m.id)
  // Models supporting mid-conversation output_config (thread / per-turn effort).
  const midOutputConfigSet = new Set([
    ...perTurn,
    ...models.filter((m) => /^claude-(?:opus-5|mythos-5-1)$/.test(m.id)).map((m) => m.id),
  ])
  const fastMode = models.filter((m) => hasCap(m, 'fast_mode')).map((m) => m.id)
  // `fast-mode-2026-02-01` research-preview beta applies ONLY to Opus 4.8 and Opus 5.0
  // (Opus 5.5, Fable 5.2, Mythos 5.2 use GA `speed: "fast"` without the beta header).
  const legacyFastMode = fastMode.filter((id) => id === 'claude-opus-4-8' || id === 'claude-opus-5')
  return {
    per_turn_models: perTurn,
    mid_tool_change_models: midToolChange,
    mid_output_config_models: [...midOutputConfigSet],
    fast_mode_models: fastMode,
    legacy_fast_mode_models: legacyFastMode,
  }
}

export function buildClaudeCodeSpecFromCaptureDir(captureDir) {
  const verifyPath = path.join(captureDir, 'VERIFY.md')
  const outboundPath = path.join(captureDir, 'outbound-summary.json')
  const catalogPath = path.join(captureDir, 'catalog.json')

  for (const p of [verifyPath, outboundPath, catalogPath]) {
    if (!fs.existsSync(p)) {
      throw new Error(`Required capture artifact missing: ${p}`)
    }
  }

  const verify = parseVerifyMd(fs.readFileSync(verifyPath, 'utf8'))
  const outbound = JSON.parse(fs.readFileSync(outboundPath, 'utf8'))
  const captures = Array.isArray(outbound.captures) ? outbound.captures : []
  const bySelector = Object.fromEntries(captures.map((c) => [c.selector, c]))
  const catalog = parseCatalog(JSON.parse(fs.readFileSync(catalogPath, 'utf8')), bySelector)
  const primary = bySelector.fable || bySelector.opus || bySelector.sonnet || captures[0]
  if (!primary) {
    throw new Error('outbound-summary.json has no captures')
  }

  const claudeVersion =
    verify.claude_version ||
    String(primary.cc_version || '')
      .split('.')
      .slice(0, 3)
      .join('.')
  if (!claudeVersion) {
    throw new Error('Could not determine claude_version from VERIFY.md or outbound-summary.json')
  }

  const defaultBetas = Array.isArray(primary.beta) ? [...primary.beta] : []
  const haiku55Betas = Array.isArray(bySelector.haiku?.beta) ? [...bySelector.haiku.beta] : [...defaultBetas]
  const autoBetas = Array.isArray(bySelector.auto?.beta)
    ? [...bySelector.auto.beta]
    : defaultBetas.filter((b) => b !== 'per-turn-control-2026-07-01')
  const haikuLegacyBetas = ['oauth-2025-04-20', 'interleaved-thinking-2025-05-14']

  const knownBetasSet = new Set([
    ...defaultBetas,
    ...haiku55Betas,
    ...autoBetas,
    ...haikuLegacyBetas,
    ...verify.elf_added_betas,
    ...CONDITIONAL_REGISTERED_BETAS,
  ])

  const capturedSelectors = Object.fromEntries(
    captures.map((c) => [
      c.selector,
      {
        model: c.model,
        max_tokens: c.max_tokens,
        effort: c.effort ?? null,
        beta_count: Array.isArray(c.beta) ? c.beta.length : 0,
        cc_version: c.cc_version ?? null,
        cch: c.cch ?? null,
      },
    ]),
  )

  return {
    schema_version: SCHEMA_VERSION,
    claude_version: claudeVersion,
    source: {
      elf_sha256: verify.elf_sha256,
      build_date: verify.build_date,
      commit: verify.commit,
      platform: verify.platform,
      bunfs_modules: verify.bunfs_modules,
      skills_count: verify.skills_count,
    },
    wire_defaults: {
      anthropic_version: primary.anthropic_version || '2023-06-01',
      stainless_package: primary.stainless_package || null,
      stainless_runtime_version: primary.stainless_runtime_version || null,
      static_headers: {
        ...(primary.sandy_plover != null ? { 'x-claude-code-sandy-plover': String(primary.sandy_plover) } : {}),
      },
      billing_labels_order: DEFAULT_BILLING_LABELS_ORDER,
      default_betas: {
        default: defaultBetas,
        haiku_5_5: haiku55Betas,
        haiku_legacy: haikuLegacyBetas,
        auto: autoBetas,
      },
      known_betas: [...knownBetasSet].sort(),
      captured_selectors: capturedSelectors,
    },
    top_level_fields: TOP_LEVEL_FIELDS,
    nested_schemas: NESTED_SCHEMAS,
    invariants: INVARIANTS,
    per_family: catalog.per_family,
    model_groups: deriveModelGroups(catalog.models),
    models: catalog.models,
  }
}

export function validateClaudeCodeSpec(spec) {
  const errors = []
  if (!spec || typeof spec !== 'object') return ['spec must be a JSON object']
  if (spec.schema_version !== SCHEMA_VERSION) errors.push(`schema_version must be ${SCHEMA_VERSION}`)
  if (typeof spec.claude_version !== 'string' || !/^\d+\.\d+\.\d+/.test(spec.claude_version)) {
    errors.push(`invalid claude_version: ${spec.claude_version}`)
  }
  const wd = spec.wire_defaults
  if (!wd?.default_betas?.default?.length) errors.push('wire_defaults.default_betas.default must be non-empty')
  if (!wd?.default_betas?.haiku_legacy?.length)
    errors.push('wire_defaults.default_betas.haiku_legacy must be non-empty')
  if (!wd?.known_betas?.length) errors.push('wire_defaults.known_betas must be non-empty')
  const known = new Set(wd?.known_betas || [])
  for (const beta of wd?.default_betas?.default || []) {
    if (!known.has(beta)) errors.push(`default beta missing from known_betas: ${beta}`)
  }
  const tlf = spec.top_level_fields
  if (!Array.isArray(tlf?.core) || !tlf.core.includes('model') || !tlf.core.includes('messages')) {
    errors.push('top_level_fields.core must include model and messages')
  }
  if (!tlf?.conditional || typeof tlf.conditional !== 'object') {
    errors.push('top_level_fields.conditional must be an object')
  } else {
    for (const [key, rule] of Object.entries(tlf.conditional)) {
      if (rule.required_beta && !known.has(rule.required_beta)) {
        errors.push(`conditional.${key}.required_beta "${rule.required_beta}" missing from known_betas`)
      }
    }
  }
  if (!Array.isArray(spec.models) || spec.models.length === 0) {
    errors.push('models[] must be non-empty')
  }
  return errors
}

function parseArgs(argv) {
  const opts = {
    captureDir: null,
    outPath: DEFAULT_OUT_PATH,
    syncCrag: null,
    cragSpec: null,
    check: false,
  }
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--check') opts.check = true
    else if (arg === '--capture-dir') opts.captureDir = argv[++i]
    else if (arg.startsWith('--capture-dir=')) opts.captureDir = arg.slice('--capture-dir='.length)
    else if (arg === '--out') opts.outPath = path.resolve(argv[++i])
    else if (arg.startsWith('--out=')) opts.outPath = path.resolve(arg.slice('--out='.length))
    else if (arg === '--sync-crag') opts.syncCrag = path.resolve(argv[++i])
    else if (arg.startsWith('--sync-crag=')) opts.syncCrag = path.resolve(arg.slice('--sync-crag='.length))
    else if (arg === '--crag-spec') opts.cragSpec = path.resolve(argv[++i])
    else if (arg.startsWith('--crag-spec=')) opts.cragSpec = path.resolve(arg.slice('--crag-spec='.length))
    else if (arg === '-h' || arg === '--help') {
      console.log(
        'Usage: node tools/spec/sync-claude-code-spec.mjs [--capture-dir <dir>] [--out <file>] [--sync-crag <file>] [--check] [--crag-spec <file>]',
      )
      process.exit(0)
    } else {
      throw new Error(`Unknown argument: ${arg}`)
    }
  }
  return opts
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  if (opts.check) {
    const raw = fs.readFileSync(opts.outPath, 'utf8').replace(/\r\n/g, '\n')
    const spec = JSON.parse(raw)
    const errors = validateClaudeCodeSpec(spec)
    if (errors.length) {
      console.error(`[sync-claude-code-spec] INVALID ${opts.outPath}:\n- ${errors.join('\n- ')}`)
      process.exit(1)
    }
    const sha = sha256Hex(raw)
    if (opts.cragSpec) {
      const cragRaw = fs.readFileSync(opts.cragSpec, 'utf8').replace(/\r\n/g, '\n')
      const cragSha = sha256Hex(cragRaw)
      if (sha !== cragSha) {
        console.error(`[sync-claude-code-spec] DRIFT: vm2api (${sha.slice(0, 12)}) != crag (${cragSha.slice(0, 12)})`)
        process.exit(1)
      }
      console.log(
        `[sync-claude-code-spec] OK version=${spec.claude_version} models=${spec.models.length} sha256=${sha.slice(0, 16)} (vm2api == crag)`,
      )
      return
    }
    console.log(
      `[sync-claude-code-spec] OK version=${spec.claude_version} models=${spec.models.length} sha256=${sha.slice(0, 16)}`,
    )
    return
  }

  const captureDir =
    opts.captureDir ||
    (fs.existsSync('D:\\cc-artifacts-reverse\\products\\2.1.321')
      ? 'D:\\cc-artifacts-reverse\\products\\2.1.321'
      : '/mnt/d/cc-artifacts-reverse/products/2.1.321')

  const spec = buildClaudeCodeSpecFromCaptureDir(captureDir)
  const errors = validateClaudeCodeSpec(spec)
  if (errors.length) {
    throw new Error(`Generated spec failed validation:\n- ${errors.join('\n- ')}`)
  }
  const serialized = `${JSON.stringify(spec, null, 2)}\n`
  fs.mkdirSync(path.dirname(opts.outPath), { recursive: true })
  fs.writeFileSync(opts.outPath, serialized, 'utf8')
  const sha = sha256Hex(serialized)
  console.log(
    `[sync-claude-code-spec] wrote ${opts.outPath} (version=${spec.claude_version}, models=${spec.models.length}, known_betas=${spec.wire_defaults.known_betas.length}, sha256=${sha.slice(0, 16)})`,
  )
  if (opts.syncCrag) {
    fs.mkdirSync(path.dirname(opts.syncCrag), { recursive: true })
    fs.writeFileSync(opts.syncCrag, serialized, 'utf8')
    console.log(`[sync-claude-code-spec] synced byte-identical copy -> ${opts.syncCrag}`)
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
  main()
}
