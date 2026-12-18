/**
 * Claude Code OAuth beta sets.
 *
 * KIN only overwrites VM identity (device / account / stainless).
 * Protocol beta handling:
 *   official + client beta → passthrough (plus oauth if missing, minus 1M by matrix)
 *   official + empty       → DefaultBetaHeader / HaikuBetaHeader
 *   unofficial / mimic     → FullClaudeCodeMimicryBetas (Haiku: HAIKU_BETA_HEADER), never context-1m
 */
import { isEmptyEffortValue } from './log-fields.mjs'
import { SPEC_DEFAULT_BETAS, SPEC_MODEL_GROUPS } from './claude-code-spec.mjs'

export const BETA_OAUTH = 'oauth-2025-04-20'
export const BETA_CLAUDE_CODE = 'claude-code-20250219'
export const BETA_INTERLEAVED = 'interleaved-thinking-2025-05-14'
export const BETA_THINKING_TOKEN_COUNT = 'thinking-token-count-2026-05-13'
export const BETA_PROMPT_CACHING_SCOPE = 'prompt-caching-scope-2026-01-05'
export const BETA_MID_CONVERSATION_SYSTEM = 'mid-conversation-system-2026-04-07'
export const BETA_MID_CONVERSATION_SYSTEM_CLEAR_AT = 'mid-conversation-system-clear-at-2026-08-21'
export const BETA_MID_CONVERSATION_TOOL_CHANGES = 'mid-conversation-tool-changes-2026-07-01'
export const BETA_MID_CONVERSATION_OUTPUT_CONFIG = 'mid-conversation-output-config-2026-07-01'
export const BETA_ADVANCED_TOOL_USE = 'advanced-tool-use-2025-11-20'
export const BETA_THINKING_BINDING_CONTROLS = 'thinking-binding-controls-2026-08-01'
export const BETA_EFFORT = 'effort-2025-11-24'
export const BETA_EXTENDED_CACHE_TTL = 'extended-cache-ttl-2025-04-11'
export const BETA_CACHE_DIAGNOSIS = 'cache-diagnosis-2026-04-07'
export const BETA_TOOL_PROVENANCE = 'tool-provenance-2026-10-26'
export const BETA_CONTEXT_MANAGEMENT = 'context-management-2025-06-27'
export const BETA_FALLBACK_CREDIT = 'fallback-credit-2026-06-01'
export const BETA_CONTEXT_1M = 'context-1m-2025-08-07'
/** Request gates must be applied by the final HTTP wire owner. */
export const BETA_THINKING_DISPLAY_UPDATES = 'thinking-display-updates-2026-08-18'
export const BETA_DANGEROUS_TOOL_USE = 'dangerous-tool-use-2026-09-03'
export const BETA_REQUEST_TAGS = 'request-tags-2026-08-21'
export const BETA_MCP_CLIENT = 'mcp-client-2025-11-20'
export const BETA_COMPACT_20260112 = 'compact-2026-01-12'
export const BETA_COMPACT_20260904 = 'compact-2026-09-04'
/** Mid-conversation `tool_addition.tool` of type `tool_definition`. Not in the always-on prefix. */
export const BETA_INLINE_TOOLS = 'inline-tools-2026-09-15'
/**
 * The `advisor_20260301` tool, and any `advisor_tool_result` block already in the
 * history. Upstream needs the token for both: dropping the tool from `tools` on a
 * later turn is allowed, but the replayed result blocks are only accepted while
 * this beta is still declared. Not in the always-on prefix.
 */
export const BETA_ADVISOR_TOOL = 'advisor-tool-2026-03-01'

const PER_TURN_MODELS = SPEC_MODEL_GROUPS.perTurn
const MID_TOOL_CHANGE_MODELS = SPEC_MODEL_GROUPS.midToolChange
const LEGACY_FAST_MODE_MODELS = SPEC_MODEL_GROUPS.legacyFastMode
const MID_OUTPUT_CONFIG_MODELS = SPEC_MODEL_GROUPS.midOutputConfig

function contentHasInlineToolDefinition(content) {
  if (!Array.isArray(content)) return false
  for (const block of content) {
    if (!block || typeof block !== 'object' || block.type !== 'tool_addition') continue
    const tool = block.tool
    if (tool && typeof tool === 'object' && tool.type === 'tool_definition') return true
  }
  return false
}

function contentHasAdvisorResult(content) {
  if (!Array.isArray(content)) return false
  for (const block of content) {
    if (!block || typeof block !== 'object') continue
    if (block.type === 'advisor_tool_result') return true
    if (block.type === 'server_tool_use' && block.name === 'advisor') return true
  }
  return false
}

function hasHourCache(node) {
  if (Array.isArray(node)) return node.some(hasHourCache)
  if (!node || typeof node !== 'object') return false
  return node.cache_control?.ttl === '1h' || hasHourCache(node.content)
}

function hasCacheScope(node) {
  if (Array.isArray(node)) return node.some(hasCacheScope)
  if (!node || typeof node !== 'object') return false
  return node.cache_control?.scope != null || hasCacheScope(node.content)
}

export function withRequestProtocolBetas(tokens = [], body = {}) {
  const betas = [...new Set(tokens.filter(Boolean))]
  const add = (token, before) => {
    if (betas.includes(token)) return
    const at = before ? betas.indexOf(before) : -1
    if (at === -1) betas.push(token)
    else betas.splice(at, 0, token)
  }
  // Catalog capabilities do not imply opt-in timing/thread/diagnostic fields.
  const model = String(body.model || '')
    .split('/')
    .pop()
    .replace(/\[1m\]/gi, '')
    .replace(/-\d{8}$/, '')
  if (PER_TURN_MODELS.has(model)) add('per-turn-control-2026-07-01', BETA_MID_CONVERSATION_TOOL_CHANGES)
  if (MID_TOOL_CHANGE_MODELS.has(model) || model === 'auto') add(BETA_MID_CONVERSATION_TOOL_CHANGES)
  if ((body.thread != null || body.thread_id) && MID_OUTPUT_CONFIG_MODELS.has(model))
    add(BETA_MID_CONVERSATION_OUTPUT_CONFIG)
  if (!isEmptyEffortValue(body.output_config?.effort)) add(BETA_EFFORT)
  if (body.thinking?.display === 'updates') add(BETA_THINKING_DISPLAY_UPDATES, BETA_EXTENDED_CACHE_TTL)
  if (
    (Array.isArray(body.safeguards) && body.safeguards.length > 0) ||
    (body.safeguards &&
      typeof body.safeguards === 'object' &&
      !Array.isArray(body.safeguards) &&
      Object.keys(body.safeguards).length > 0)
  )
    add(BETA_DANGEROUS_TOOL_USE)
  if (body.output_config?.format) add('structured-outputs-2025-12-15')
  if (body.output_config?.task_budget) add('task-budgets-2026-03-13')
  if (body.context_management) {
    add(BETA_CONTEXT_MANAGEMENT)
    if (Array.isArray(body.context_management.edits)) {
      let hasCompact20260904 = false
      let hasCompact20260112 = false
      for (const edit of body.context_management.edits) {
        const etype = String(edit?.type || '')
        if (etype.startsWith('compact_20260904')) hasCompact20260904 = true
        else if (etype.startsWith('compact_')) hasCompact20260112 = true
      }
      if (hasCompact20260904) add(BETA_COMPACT_20260904)
      else if (hasCompact20260112) add(BETA_COMPACT_20260112)
    }
  }
  if (body.speed === 'fast' && LEGACY_FAST_MODE_MODELS.has(model)) add('fast-mode-2026-02-01')
  if (Array.isArray(body.tools)) {
    for (const tool of body.tools) {
      if (tool?.strict === true) add('structured-outputs-2025-12-15')
      if (tool?.defer_loading || String(tool?.type || '').startsWith('tool_search_tool_')) add(BETA_ADVANCED_TOOL_USE)
      if (String(tool?.type || '').startsWith('advisor_')) add(BETA_ADVISOR_TOOL)
    }
  }
  if (body.thinking?.block_binding) add(BETA_THINKING_BINDING_CONTROLS)
  if (body.thread != null || (typeof body.thread_id === 'string' && body.thread_id.trim()))
    add('message-threads-2026-08-12')
  if (body.diagnostics != null && !isLegacyHaiku(model)) add(BETA_CACHE_DIAGNOSIS)
  if (body.request_tags != null) add(BETA_REQUEST_TAGS)
  if (Array.isArray(body.mcp_servers) && body.mcp_servers.length > 0) add(BETA_MCP_CLIENT)
  if (body.fallbacks === 'default') add('server-side-fallback-2026-07-01')
  else if (Array.isArray(body.fallbacks) && body.fallbacks.length > 0) add('server-side-fallback-2026-06-01')
  if (
    typeof body.fallback_credit_token === 'string' &&
    body.fallback_credit_token.length > 0 &&
    body.fallback_credit_token.length <= 2048
  )
    add(BETA_FALLBACK_CREDIT)
  if (body.cache_control?.evict_on_complete) add('prompt-caching-evict-2026-05-12')
  if (hasHourCache(body) || hasHourCache(body.system) || hasHourCache(body.tools) || hasHourCache(body.messages))
    add(BETA_EXTENDED_CACHE_TTL)
  if (hasCacheScope(body) || hasCacheScope(body.system) || hasCacheScope(body.tools) || hasCacheScope(body.messages))
    add(BETA_PROMPT_CACHING_SCOPE)
  if (Array.isArray(body.messages)) {
    let hasClearAt = false
    let hasInlineToolDefinition = false
    let hasAdvisorResult = false
    let hasCompaction = false
    let hasMcpBlock = false
    let hasMessageOutputConfig = false
    let hasMessageEffort = false
    let hasMessageFormat = false
    let hasMessageTaskBudget = false
    for (const message of body.messages) {
      if (!message || typeof message !== 'object') continue
      if (message.clear_at != null) hasClearAt = true
      if (contentHasInlineToolDefinition(message.content)) hasInlineToolDefinition = true
      // Before the output_config bail below: a replayed advisor result has to be
      // seen on every message, not just the ones carrying turn controls.
      if (contentHasAdvisorResult(message.content)) hasAdvisorResult = true
      if (Array.isArray(message.content)) {
        for (const blk of message.content) {
          if (blk?.type === 'compaction') hasCompaction = true
          if (typeof blk?.type === 'string' && blk.type.startsWith('mcp_')) hasMcpBlock = true
        }
      }
      const config = message.output_config
      if (!config || typeof config !== 'object') continue
      hasMessageOutputConfig = true
      if (!isEmptyEffortValue(config.effort)) hasMessageEffort = true
      if (config.format) hasMessageFormat = true
      if (config.task_budget) hasMessageTaskBudget = true
    }
    if (hasClearAt) add(BETA_MID_CONVERSATION_SYSTEM_CLEAR_AT)
    if (hasInlineToolDefinition) add(BETA_INLINE_TOOLS)
    if (hasAdvisorResult) add(BETA_ADVISOR_TOOL)
    if (hasCompaction && !betas.includes(BETA_COMPACT_20260904)) add(BETA_COMPACT_20260112)
    if (hasMcpBlock) add(BETA_MCP_CLIENT)
    if (hasMessageOutputConfig) add(BETA_MID_CONVERSATION_OUTPUT_CONFIG)
    if (hasMessageEffort) add(BETA_EFFORT)
    if (hasMessageFormat) add('structured-outputs-2025-12-15')
    if (hasMessageTaskBudget) add('task-budgets-2026-03-13')
  }
  return betas
}

export const HAIKU_BETA_HEADER = SPEC_DEFAULT_BETAS.haikuLegacy.join(',')

/** Official Claude Code default beta prefix from `src/config/claude-code-spec.json`. */
export function fullClaudeCodeMimicryBetas() {
  return [...SPEC_DEFAULT_BETAS.default]
}

export const DEFAULT_BETA_HEADER = fullClaudeCodeMimicryBetas().join(',')

function isLegacyHaiku(modelId = '') {
  const id = String(modelId || '')
  return /haiku/i.test(id) && !/haiku-5/i.test(id)
}

export function defaultOfficialBetaHeader(modelId = '') {
  return isLegacyHaiku(modelId) ? HAIKU_BETA_HEADER : DEFAULT_BETA_HEADER
}

export function joinBetas(tokens = []) {
  return [...tokens].filter(Boolean).join(',')
}

export const API_KEY_BETAS = [BETA_CLAUDE_CODE, BETA_INTERLEAVED]

export function stripOauthBeta(header = '') {
  return String(header || '')
    .split(',')
    .map((p) => p.trim())
    .filter((p) => p && p !== BETA_OAUTH)
    .join(',')
}

export function apiKeyBetaHeader(header = '') {
  const stripped = stripOauthBeta(header)
  return stripped || API_KEY_BETAS.join(',')
}

/** Setup Token runtime uses the inference-compatible beta set. Claude Code session betas 401 it. */
export function setupTokenBetaHeader(modelId = '') {
  if (isLegacyHaiku(modelId)) return HAIKU_BETA_HEADER
  return joinBetas([BETA_OAUTH, BETA_INTERLEAVED, BETA_CONTEXT_MANAGEMENT])
}

/** Merge required mimicry tokens into an existing beta header, preserving order. */
export function ensureMimicryBetas(header = '', required = DEFAULT_BETA_HEADER) {
  const have = String(header || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
  const seen = new Set(have)
  for (const token of String(required || '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)) {
    if (!seen.has(token)) {
      have.push(token)
      seen.add(token)
    }
  }
  return have.join(',')
}

/** Ensure the official client beta list contains oauth-2025-04-20. */
export function ensureOauthBeta(header = '') {
  const parts = String(header || '')
    .split(',')
    .map((p) => p.trim())
    .filter(Boolean)
  if (!parts.length) return header
  if (parts.includes(BETA_OAUTH)) return parts.join(',')
  const idx = parts.indexOf(BETA_CLAUDE_CODE)
  if (idx >= 0) {
    parts.splice(idx + 1, 0, BETA_OAUTH)
    return parts.join(',')
  }
  return [BETA_OAUTH, ...parts].join(',')
}
