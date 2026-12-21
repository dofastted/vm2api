import http from 'node:http'
import path from 'node:path'
import { cragGeminiCustomAgentProfileProblem, stripForeignTopLevelSystemKeys } from './inbound-system-policy.mjs'
import { GEMINI_LICENSE_MESSAGES } from './subscription.mjs'

const TOKEN_RE = /^[!-~]{24,4096}$/
const MODEL_RE = /^[a-z0-9][a-z0-9._-]{0,99}$/
const REQUEST_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/
const CONV_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/
const VALID_WIRE_PROTOCOLS = new Set(['raw', 'gemini', 'anthropic', 'openai-responses', 'openai-chat'])
export function isValidCustomAgentProfile(value) {
  return cragGeminiCustomAgentProfileProblem(value) === null
}
const PASSTHROUGH_CODEX_HEADERS = Object.freeze([
  'x-codex-turn-metadata',
  'x-codex-exclude-stream-fields',
  'x-craggemini-compact',
  'x-claude-code-compaction',
  'x-claude-code-request-class',
  'x-stainless-helper',
  'x-stainless-helper-method',
])
const MAX_PASSTHROUGH_HEADER_LEN = 4096
const MAX_ENVELOPE_BYTES = 64 * 1024 * 1024
const MAX_ERROR_BODY_BYTES = 64 * 1024
const DEFAULT_TARGET_TTL_MS = 30_000
const UNSUPPORTED_RETRY_MS = 5 * 60_000
const MAX_CACHED_TARGETS = 1024
export const MAX_QUOTA_RETRY_AFTER_MS = 30 * 86_400_000
const RETRY_WAIT_MS_RE = /\b(?:retry\s+requires|provider\s+requested)\s+(\d{1,9})\s*ms\s+wait\b/i
const RETRY_AFTER_MS_KV_RE = /\bretry-after-ms\s*=\s*(\d{1,9})\b/i
const RESETS_IN_DURATION_RE =
  /\b(?:resets?\s+in|reset\s+after)\s+([0-9]+(?:\.[0-9]+)?(?:ms|d|h|m|s)(?:\s*[0-9]+(?:\.[0-9]+)?(?:ms|d|h|m|s))*)/i
const DURATION_PART_RE = /([0-9]+(?:\.[0-9]+)?)(ms|d|h|m|s)/gi
const INDIVIDUAL_QUOTA_REACHED_RE = /\bindividual\s+quota\s+reached\b/i
const COOLDOWN_FAST_FAIL_RE = /\bis in active\s+[a-z0-9_-]+\s+cooldown\b/i

export function isIndividualQuotaReachedMessage(text) {
  return typeof text === 'string' && INDIVIDUAL_QUOTA_REACHED_RE.test(text)
}

export function isGeminiCooldownFastFailMessage(text) {
  return typeof text === 'string' && COOLDOWN_FAST_FAIL_RE.test(text)
}

export function parseRetryDurationMs(text) {
  if (typeof text !== 'string' || !text) return null
  const msMatch = RETRY_WAIT_MS_RE.exec(text) || RETRY_AFTER_MS_KV_RE.exec(text)
  if (msMatch) {
    const parsedMs = Number(msMatch[1])
    if (Number.isFinite(parsedMs) && parsedMs >= 1) {
      return Math.min(MAX_QUOTA_RETRY_AFTER_MS, Math.round(parsedMs))
    }
  }
  const durMatch = RESETS_IN_DURATION_RE.exec(text)
  const rawDur = durMatch ? durMatch[1] : text.trim()
  if (!durMatch && !/^(?:[0-9]+(?:\.[0-9]+)?(?:ms|d|h|m|s)\s*)+$/i.test(rawDur)) {
    return null
  }
  const UNIT_MS = { ms: 1, s: 1000, m: 60_000, h: 3_600_000, d: 86_400_000 }
  let totalMs = 0
  let matched = false
  DURATION_PART_RE.lastIndex = 0
  for (let m = DURATION_PART_RE.exec(rawDur); m; m = DURATION_PART_RE.exec(rawDur)) {
    matched = true
    const val = Number(m[1])
    const unit = UNIT_MS[m[2].toLowerCase()]
    if (!Number.isFinite(val) || !unit) return null
    totalMs += val * unit
  }
  if (!matched || !Number.isFinite(totalMs) || totalMs < 1) return null
  return Math.min(MAX_QUOTA_RETRY_AFTER_MS, Math.round(totalMs))
}

const ALLOWED_TOP_KEYS = new Set([
  'model',
  'contents',
  'systemInstruction',
  'system_instruction',
  'system_prompt_mode',
  'custom_agent_profile',
  'tools',
  'toolConfig',
  'tool_config',
  'generationConfig',
  'generation_config',
  'safetySettings',
  'safety_settings',
  'cachedContent',
  'cached_content',
  'conversation_id',
  'conversationId',
])

const ALLOWED_PART_KEYS = new Set([
  'text',
  'inlineData',
  'inline_data',
  'fileData',
  'file_data',
  'functionCall',
  'function_call',
  'functionResponse',
  'function_response',
  'thought',
  'thoughtSignature',
  'thought_signature',
  'executableCode',
  'codeExecutionResult',
])

const SUBSTANTIVE_PART_KEYS = new Set([
  'inlineData',
  'inline_data',
  'fileData',
  'file_data',
  'functionCall',
  'function_call',
  'functionResponse',
  'function_response',
])

const ALLOWED_TOOL_KEYS = new Set([
  'functionDeclarations',
  'function_declarations',
  'googleSearch',
  'google_search',
  'googleSearchRetrieval',
  'google_search_retrieval',
  'urlContext',
  'url_context',
])

const VALID_ASPECT_RATIOS = new Set([
  '1:1',
  '1:4',
  '4:1',
  '1:8',
  '8:1',
  '3:4',
  '4:3',
  '9:16',
  '16:9',
  '2:3',
  '3:2',
  '4:5',
  '5:4',
  '21:9',
])

const VALID_IMAGE_SIZES = new Set(['1K', '2K', '4K'])
const VALID_THINKING_LEVELS = new Set(['minimal', 'low', 'medium', 'high', 'xhigh', 'extra_high', 'none'])
// eslint-disable-next-line no-control-regex
const ILLEGAL_CTRL_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/

const LICENSE_ERROR_CODES = new Set([
  'license_required',
  'license_expired',
  'license_not_yet_valid',
  'license_invalid',
  'license_binding_mismatch',
  'license_payload_key_mismatch',
  'license_unconfigured',
  'license_format_superseded',
])

const TRANSPORT_FALLBACK_CODES = new Set([
  'ENOENT',
  'ECONNREFUSED',
  'EACCES',
  'EPERM',
  'ECONNRESET',
  'EPIPE',
  'ENOTDIR',
])
const PRE_CONNECT_FALLBACK_CODES = new Set(['ENOENT', 'ECONNREFUSED', 'EACCES', 'EPERM', 'ENOTDIR'])

/**
 * Prepare a Gemini request body for direct submission into CRAGGemini's
 * `/internal/v1/accounts/{id}/messages` or `/internal/v1/messages` Unix socket,
 * matching `scripts/gemini-host.py::_extract_native_turn_body` semantics.
 */
export function prepareDirectNativeTurnBody(
  model,
  bodyObj,
  { preserveThought = false, stripThoughtSignatures = false } = {},
) {
  if (!bodyObj || typeof bodyObj !== 'object' || Array.isArray(bodyObj)) return null
  for (const key of Object.keys(bodyObj)) {
    if (!ALLOWED_TOP_KEYS.has(key)) return null
  }
  const mode = bodyObj.system_prompt_mode
  if (mode !== undefined && mode !== null && mode !== 'official_full' && mode !== 'zero') {
    return null
  }
  const contents = bodyObj.contents
  if (!Array.isArray(contents) || contents.length === 0) return null

  let hasSubstantivePart = false
  const cleanedContents = []
  for (const entry of contents) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return null
    for (const k of Object.keys(entry)) {
      if (k !== 'role' && k !== 'parts') return null
    }
    if (entry.role !== undefined && entry.role !== null && entry.role !== 'user' && entry.role !== 'model') {
      return null
    }
    const parts = entry.parts
    if (!Array.isArray(parts) || parts.length === 0) return null
    const cleanedParts = []
    for (const part of parts) {
      if (!part || typeof part !== 'object' || Array.isArray(part)) return null
      const partKeys = Object.keys(part)
      if (partKeys.length === 0) return null
      for (const k of partKeys) {
        if (!ALLOWED_PART_KEYS.has(k)) return null
      }
      if ('text' in part) {
        const text = part.text
        if (typeof text !== 'string' || ILLEGAL_CTRL_RE.test(text)) return null
        if (text.trim() && part.thought !== true) hasSubstantivePart = true
      }
      if (!hasSubstantivePart) {
        for (const k of partKeys) {
          if (SUBSTANTIVE_PART_KEYS.has(k)) {
            hasSubstantivePart = true
            break
          }
        }
      }
      if (part.thought === true && (!preserveThought || stripThoughtSignatures)) continue
      const fd =
        part.fileData && typeof part.fileData === 'object' && !Array.isArray(part.fileData)
          ? part.fileData
          : part.file_data && typeof part.file_data === 'object' && !Array.isArray(part.file_data)
            ? part.file_data
            : null
      if (fd) {
        const mime = fd.mimeType || fd.mime_type || 'application/octet-stream'
        const uri = fd.fileUri || fd.file_uri || ''
        cleanedParts.push({ text: uri ? `[Attached ${mime}: ${uri}]` : `[Attached ${mime}]` })
        continue
      }
      const hasSigKey = 'thoughtSignature' in part || 'thought_signature' in part
      const hasDummySig =
        part.thoughtSignature === 'skip_thought_signature_validator' ||
        part.thought_signature === 'skip_thought_signature_validator'
      if ((stripThoughtSignatures && hasSigKey) || hasDummySig) {
        const cleanedPart = {}
        for (const [k, v] of Object.entries(part)) {
          if (
            (k === 'thoughtSignature' || k === 'thought_signature') &&
            (stripThoughtSignatures || v === 'skip_thought_signature_validator')
          ) {
            continue
          }
          cleanedPart[k] = v
        }
        if (Object.keys(cleanedPart).length > 0) cleanedParts.push(cleanedPart)
      } else {
        cleanedParts.push(part)
      }
    }
    if (cleanedParts.length > 0) {
      const cleanedEntry = { parts: cleanedParts }
      if (entry.role !== undefined && entry.role !== null) cleanedEntry.role = entry.role
      cleanedContents.push(cleanedEntry)
    }
  }
  if (!hasSubstantivePart || cleanedContents.length === 0) return null

  const forwarded = { model, contents: cleanedContents }

  const sysInst = bodyObj.systemInstruction !== undefined ? bodyObj.systemInstruction : bodyObj.system_instruction
  if (sysInst !== undefined && sysInst !== null) {
    forwarded.systemInstruction = sysInst
  }
  if (mode !== undefined && mode !== null) {
    forwarded.system_prompt_mode = mode
  }
  if (mode === 'zero' && isValidCustomAgentProfile(bodyObj.custom_agent_profile)) {
    forwarded.custom_agent_profile = bodyObj.custom_agent_profile.trim()
  }

  const rawToolCfg = bodyObj.toolConfig !== undefined ? bodyObj.toolConfig : bodyObj.tool_config
  const fcCfg =
    rawToolCfg && typeof rawToolCfg === 'object' && !Array.isArray(rawToolCfg)
      ? rawToolCfg.functionCallingConfig && typeof rawToolCfg.functionCallingConfig === 'object'
        ? rawToolCfg.functionCallingConfig
        : rawToolCfg.function_calling_config && typeof rawToolCfg.function_calling_config === 'object'
          ? rawToolCfg.function_calling_config
          : null
      : null
  const toolModeNone = Boolean(fcCfg && String(fcCfg.mode || '').toUpperCase() === 'NONE')

  if (!toolModeNone && Array.isArray(bodyObj.tools)) {
    const cleanedTools = []
    for (const t of bodyObj.tools) {
      if (!t || typeof t !== 'object' || Array.isArray(t)) continue
      const filtered = {}
      for (const [k, v] of Object.entries(t)) {
        if (ALLOWED_TOOL_KEYS.has(k)) filtered[k] = v
      }
      if (Object.keys(filtered).length > 0) cleanedTools.push(filtered)
    }
    if (cleanedTools.length > 0) {
      forwarded.tools = cleanedTools
      if (
        rawToolCfg &&
        typeof rawToolCfg === 'object' &&
        !Array.isArray(rawToolCfg) &&
        Object.keys(rawToolCfg).length > 0
      ) {
        forwarded.toolConfig = rawToolCfg
      }
    }
  }

  const rawGen = bodyObj.generationConfig !== undefined ? bodyObj.generationConfig : bodyObj.generation_config
  if (rawGen && typeof rawGen === 'object' && !Array.isArray(rawGen)) {
    const cleanedGen = {}
    const rawMods = rawGen.responseModalities !== undefined ? rawGen.responseModalities : rawGen.response_modalities
    if (Array.isArray(rawMods)) {
      const mods = rawMods
        .filter((m) => typeof m === 'string')
        .map((m) => m.toUpperCase())
        .filter((m) => m === 'TEXT' || m === 'IMAGE')
      if (mods.includes('IMAGE')) cleanedGen.responseModalities = mods
    }
    const rawImg = rawGen.imageConfig !== undefined ? rawGen.imageConfig : rawGen.image_config
    if (rawImg && typeof rawImg === 'object' && !Array.isArray(rawImg)) {
      const cleanImg = {}
      const ratio = rawImg.aspectRatio !== undefined ? rawImg.aspectRatio : rawImg.aspect_ratio
      if (typeof ratio === 'string' && VALID_ASPECT_RATIOS.has(ratio.trim())) {
        cleanImg.aspectRatio = ratio.trim()
      }
      const size = rawImg.imageSize !== undefined ? rawImg.imageSize : rawImg.image_size
      if (typeof size === 'string' && VALID_IMAGE_SIZES.has(size.trim().toUpperCase())) {
        cleanImg.imageSize = size.trim().toUpperCase()
      }
      if (Object.keys(cleanImg).length > 0) cleanedGen.imageConfig = cleanImg
    }
    const candCount = rawGen.candidateCount !== undefined ? rawGen.candidateCount : rawGen.candidate_count
    if (
      ('responseModalities' in cleanedGen || 'imageConfig' in cleanedGen) &&
      Number.isInteger(candCount) &&
      candCount >= 1 &&
      candCount <= 8
    ) {
      cleanedGen.candidateCount = candCount
    }
    const rawTc = rawGen.thinkingConfig !== undefined ? rawGen.thinkingConfig : rawGen.thinking_config
    if (rawTc && typeof rawTc === 'object' && !Array.isArray(rawTc)) {
      const cleanTc = {}
      const inc = rawTc.includeThoughts !== undefined ? rawTc.includeThoughts : rawTc.include_thoughts
      if (typeof inc === 'boolean') cleanTc.includeThoughts = inc
      const lvl = rawTc.thinkingLevel !== undefined ? rawTc.thinkingLevel : rawTc.thinking_level
      if (typeof lvl === 'string' && VALID_THINKING_LEVELS.has(lvl.trim().toLowerCase())) {
        cleanTc.thinkingLevel = lvl.trim().toLowerCase()
      }
      const budget = rawTc.thinkingBudget !== undefined ? rawTc.thinkingBudget : rawTc.thinking_budget
      if (Number.isInteger(budget) && budget >= -1 && budget <= 131072) {
        cleanTc.thinkingBudget = budget
      }
      if (Object.keys(cleanTc).length > 0) cleanedGen.thinkingConfig = cleanTc
    }
    if (Object.keys(cleanedGen).length > 0) forwarded.generationConfig = cleanedGen
  }

  const convId =
    typeof bodyObj.conversation_id === 'string' && bodyObj.conversation_id
      ? bodyObj.conversation_id
      : typeof bodyObj.conversationId === 'string' && bodyObj.conversationId
        ? bodyObj.conversationId
        : null
  if (convId && CONV_ID_RE.test(convId)) {
    forwarded.conversation_id = convId
  }

  return forwarded
}

export function buildDirectEnvelope({
  model,
  requestId,
  bodyObj,
  gatewayPolicy = null,
  restartResume = false,
  wireProtocol = null,
  conversationId = null,
  stripThoughtSignatures = false,
}) {
  if (
    typeof model !== 'string' ||
    !MODEL_RE.test(model) ||
    typeof requestId !== 'string' ||
    !REQUEST_ID_RE.test(requestId)
  ) {
    return null
  }
  if (wireProtocol != null && !VALID_WIRE_PROTOCOLS.has(wireProtocol)) {
    return null
  }
  let wireBody
  let mode
  const rawCustomAgentProfile =
    bodyObj && typeof bodyObj === 'object' && typeof bodyObj.custom_agent_profile === 'string'
      ? bodyObj.custom_agent_profile.trim()
      : null
  const customAgentProfile = isValidCustomAgentProfile(rawCustomAgentProfile) ? rawCustomAgentProfile : null
  if (wireProtocol === 'anthropic' || wireProtocol === 'openai-chat') {
    if (!bodyObj || typeof bodyObj !== 'object' || Array.isArray(bodyObj) || !Array.isArray(bodyObj.messages)) {
      return null
    }
    mode = bodyObj.system_prompt_mode
    if (mode !== undefined && mode !== null && mode !== 'official_full' && mode !== 'zero') {
      return null
    }
    wireBody = { ...bodyObj, model }
    delete wireBody.system_prompt_mode
    delete wireBody.custom_agent_profile
    stripForeignTopLevelSystemKeys(wireBody, wireProtocol)
    // The worker always streams (`envelope.stream` is true) and the public handler aggregates for
    // `stream:false` clients. Only an explicit false is lifted; other non-boolean values stay for the worker to reject.
    if (wireBody.stream === false) wireBody.stream = true
  } else if (wireProtocol === 'openai-responses') {
    if (
      !bodyObj ||
      typeof bodyObj !== 'object' ||
      Array.isArray(bodyObj) ||
      !(typeof bodyObj.input === 'string' || Array.isArray(bodyObj.input))
    ) {
      return null
    }
    mode = bodyObj.system_prompt_mode
    if (mode !== undefined && mode !== null && mode !== 'official_full' && mode !== 'zero') {
      return null
    }
    wireBody = { ...bodyObj, model }
    delete wireBody.system_prompt_mode
    delete wireBody.custom_agent_profile
    stripForeignTopLevelSystemKeys(wireBody, wireProtocol)
    if (wireBody.stream === false) wireBody.stream = true
  } else {
    const nativeBody = prepareDirectNativeTurnBody(model, bodyObj, {
      preserveThought: wireProtocol === 'gemini',
      stripThoughtSignatures,
    })
    if (!nativeBody) return null
    wireBody = nativeBody
    mode = nativeBody.system_prompt_mode
    if (mode !== undefined || Object.hasOwn(nativeBody, 'custom_agent_profile')) {
      wireBody = { ...nativeBody }
      delete wireBody.system_prompt_mode
      delete wireBody.custom_agent_profile
    }
  }
  const envelope = {
    request_id: requestId,
    stream: true,
    body: wireBody,
  }
  if (mode === 'zero') {
    envelope.system_prompt_mode = 'zero'
    if (customAgentProfile) {
      envelope.custom_agent_profile = customAgentProfile
    }
  }
  const convId = conversationId || wireBody.conversation_id || wireBody.conversationId
  if (typeof convId === 'string' && CONV_ID_RE.test(convId)) {
    envelope.conversation_id = convId
  }
  if (gatewayPolicy && typeof gatewayPolicy === 'object' && Object.keys(gatewayPolicy).length > 0) {
    envelope.gateway_policy = gatewayPolicy
  }
  if (restartResume === true) {
    envelope.restart_resume = true
  }
  return envelope
}

const UPSTREAM_403_REASON_TOKENS = [
  'TOS_VIOLATION',
  'ACCOUNT_SUSPENDED',
  'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT',
  'ACCOUNT_INELIGIBLE',
  'SUBSCRIPTION_REQUIRED',
  'INSUFFICIENT_TIER',
  'VALIDATION_REQUIRED',
  'UNSUPPORTED_CLIENT',
  'CLIENT_NOT_ALLOWED',
  'APP_VERSION_OUTDATED',
  'UNSUPPORTED_REGION',
  'LOCATION_NOT_SUPPORTED',
  'USER_LOCATION_UNSUPPORTED',
]
const PROXY_EDGE_403_RE = /<html|<!doctype|cloudflare|cf-ray|just a moment|\bproxy\b/i
const EMBEDDED_UPSTREAM_5XX_RE = /\b(?:http|status)[\s:=]+(520|521|522|523|524|529|503|504)\b/i
const TOS_DISABLED_TEXT_RE =
  /terms of service|service has been disabled in this account|违反服务条款|因违反服务条款已停用/i
const ACCOUNT_SUSPENDED_TEXT_RE = /\baccount\s+(?:has been\s+|is\s+)?(?:suspended|disabled|banned)\b/i

const GRPC_STATUS_TO_HTTP = Object.freeze({
  INVALID_ARGUMENT: 400,
  FAILED_PRECONDITION: 400,
  OUT_OF_RANGE: 400,
  UNAUTHENTICATED: 401,
  PERMISSION_DENIED: 403,
  NOT_FOUND: 404,
  ALREADY_EXISTS: 409,
  ABORTED: 409,
  RESOURCE_EXHAUSTED: 429,
  CANCELLED: 499,
  INTERNAL: 500,
  DATA_LOSS: 500,
  UNIMPLEMENTED: 501,
  UNAVAILABLE: 503,
  DEADLINE_EXCEEDED: 504,
})

const ERROR_TYPE_TO_HTTP = Object.freeze({
  invalid_request_error: 400,
  authentication_error: 401,
  permission_error: 403,
  not_found_error: 404,
  conflict_error: 409,
  request_too_large: 413,
  rate_limit_error: 429,
  insufficient_quota: 429,
  quota_error: 429,
  overloaded_error: 503,
  timeout_error: 504,
})

export const SESSION_CONFLICT_WORKER_CODES = new Set([
  'tool_continuation_aborted',
  'tool_continuation_expired',
  'gemini_session_conflict',
  'session_conflict',
  'tool_continuation_already_settled',
  'tool_continuation_in_flight',
  'no_suspended_turn',
  'duplicate_request',
  'session_busy',
])

export const WORKER_INVALID_REQUEST_CODES = new Set([
  'invalid_request',
  'invalid_json',
  'invalid_envelope',
  'invalid_wire_protocol',
  'body_read',
  'invalid_request_id',
  'invalid_model',
  'model_not_compatible',
  'invalid_stream',
  'unsupported_field',
  'unsupported_parameter',
  'invalid_system_prompt',
  'invalid_system_prompt_mode',
  'invalid_crag_prompt',
  'invalid_rules_config',
  'invalid_image_request',
  'invalid_web_request',
  'invalid_tools',
  'unsupported_tool',
  'invalid_messages',
  'empty_prompt',
  'unmatched_tool_result',
  'invalid_conversation',
  'invalid_conversation_id',
  'prompt_part_too_long',
  'context_length_exceeded',
  'invalid_media',
  'unsupported_media_type',
  'gemini_invalid_request',
])

export const LOCAL_WORKER_VALIDATION_CODES = new Set([
  ...[...WORKER_INVALID_REQUEST_CODES].filter((c) => c !== 'gemini_invalid_request'),
  'context_length_exceeded',
  'request_size',
  'unsupported_turn',
  'gemini_unsupported_turn',
  'conversation_not_found',
  'resume_not_found',
  'mcp_slot_not_found',
])

const LOCAL_PROXY_ERROR_CODES = new Set([
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'proxy_uncalibrated',
  'proxy_unreachable',
  'proxy_bridge_start_failed',
])

const LOCAL_HOST_ERROR_CODES = new Set([
  'gemini_host_protocol_error',
  'gemini_host_unavailable',
  'gemini_maintenance_draining',
])

export const WORKER_INVALID_OUTPUT_502_CODES = new Set([
  'empty_upstream_stream',
  'acp_executor_error',
  'acp_model_unspecified',
  'acp_turn_failed',
  'acp_process_failed',
  'acp_missing_session_id',
  'upstream_size',
  'malformed_function_call',
  'unexpected_tool_call',
  'too_many_tool_calls',
  'abnormal_finish_other',
  'gemini_inference_invalid_output',
])

export const WORKER_BUSY_503_CODES = new Set(['queue_full', 'input_busy', 'ring_full', 'gemini_operation_busy'])

export const WORKER_UNAVAILABLE_503_CODES = new Set([
  'acp_worker_draining',
  'memory_pressure',
  'native_unavailable',
  'kernel_stopping',
  'worker_channel_closed',
  'account_circuit_open',
  'account_pool_unavailable',
  'no_calibrated_accounts',
  'acp_spawn_failed',
  'acp_stdio_error',
  'acp_binary_unavailable',
  'acp_binary_digest_mismatch',
  'agy_binary_missing',
  'agy_binary_unconfigured',
  'slot_guard_error',
  'slot_handshake_failed',
  'slot_spawn_failed',
  'slot_shm_required',
  'slot_exe_digest_mismatch',
  'gemini_native_worker_unavailable',
])

export const WORKER_TIMEOUT_CODES = new Set([
  'first_byte_timeout',
  'turn_timeout',
  'idle_timeout',
  'queue_timeout',
  'body_timeout',
  'control_timeout',
  'upstream_timeout',
  'gemini_inference_timeout',
])

function validHttpErrorStatus(val) {
  return Number.isInteger(val) && val >= 400 && val <= 599 ? val : null
}

/**
 * Unwrap raw CRAGGemini or protocol-native nested JSON error payloads
 * (Gemini `google.rpc.Status`, Anthropic, OpenAI Chat/Responses).
 */
export function extractCragErrorFields(payload) {
  const obj = payload && typeof payload === 'object' && !Array.isArray(payload) ? payload : {}
  const nested =
    obj.error && typeof obj.error === 'object' && !Array.isArray(obj.error)
      ? obj.error
      : obj.response?.error && typeof obj.response.error === 'object' && !Array.isArray(obj.response.error)
        ? obj.response.error
        : null
  const upstreamObj =
    nested?.upstream && typeof nested.upstream === 'object' && !Array.isArray(nested.upstream)
      ? nested.upstream
      : obj.upstream && typeof obj.upstream === 'object' && !Array.isArray(obj.upstream)
        ? obj.upstream
        : null
  const details = Array.isArray(nested?.details) ? nested.details : Array.isArray(obj.details) ? obj.details : []
  const detailReasons = []
  let validationUrl =
    (typeof obj.validation_url === 'string' && obj.validation_url.trim()) ||
    (typeof nested?.validation_url === 'string' && nested.validation_url.trim()) ||
    (typeof upstreamObj?.validation_url === 'string' && upstreamObj.validation_url.trim()) ||
    null
  let appealUrl =
    (typeof obj.appeal_url === 'string' && obj.appeal_url.trim()) ||
    (typeof nested?.appeal_url === 'string' && nested.appeal_url.trim()) ||
    (typeof upstreamObj?.appeal_url === 'string' && upstreamObj.appeal_url.trim()) ||
    null
  let detailRetryable = null
  let detailFailoverable = null
  const parseOptionalBool = (val) => {
    if (typeof val === 'boolean') return val
    if (typeof val === 'string') {
      const lower = val.trim().toLowerCase()
      if (lower === 'true') return true
      if (lower === 'false') return false
    }
    return null
  }
  for (const item of details) {
    if (!item || typeof item !== 'object') continue
    if (typeof item.reason === 'string' && item.reason.trim()) {
      detailReasons.push(item.reason.trim())
    }
    if (item.metadata && typeof item.metadata === 'object') {
      if (detailRetryable == null) detailRetryable = parseOptionalBool(item.metadata.retryable)
      if (detailFailoverable == null) detailFailoverable = parseOptionalBool(item.metadata.failoverable)
      if (!appealUrl) {
        for (const key of ['appeal_url', 'appealUrl']) {
          const cand = item.metadata[key]
          if (typeof cand === 'string' && cand.trim()) {
            appealUrl = cand.trim()
            break
          }
        }
      }
      if (!validationUrl) {
        for (const key of ['validation_url', 'validationUrl', 'verification_url', 'verificationUrl', 'url']) {
          const cand = item.metadata[key]
          if (typeof cand === 'string' && cand.trim()) {
            validationUrl = cand.trim()
            break
          }
        }
      }
    }
    if (!validationUrl && !appealUrl && Array.isArray(item.links)) {
      for (const link of item.links) {
        if (link && typeof link === 'object' && typeof link.url === 'string' && link.url.trim()) {
          validationUrl = link.url.trim()
          break
        }
      }
    }
  }
  if (!validationUrl && appealUrl) validationUrl = appealUrl

  const rawCode =
    (typeof obj.code === 'string' && obj.code.trim()) ||
    (typeof nested?.code === 'string' && nested.code.trim()) ||
    detailReasons[0] ||
    '' ||
    null

  const message =
    (typeof obj.error === 'string' && obj.error.trim()) ||
    (typeof nested?.message === 'string' && nested.message.trim()) ||
    (typeof obj.message === 'string' && obj.message.trim()) ||
    (typeof nested?.error === 'string' && nested.error.trim()) ||
    undefined

  const grpcStatus =
    (typeof upstreamObj?.grpc_status === 'string' && upstreamObj.grpc_status.trim().toUpperCase()) ||
    (typeof nested?.status === 'string' && nested.status.trim().toUpperCase()) ||
    (typeof obj.status === 'string' && obj.status.trim().toUpperCase()) ||
    null
  const errorType =
    (typeof nested?.type === 'string' && nested.type.trim().toLowerCase()) ||
    (typeof obj.type === 'string' && obj.type.trim().toLowerCase()) ||
    null

  const isLocalWorker503Code =
    Boolean(rawCode) && (WORKER_BUSY_503_CODES.has(rawCode) || WORKER_UNAVAILABLE_503_CODES.has(rawCode))
  const inferredErrorTypeStatus =
    errorType && ERROR_TYPE_TO_HTTP[errorType]
      ? isLocalWorker503Code && ERROR_TYPE_TO_HTTP[errorType] === 529
        ? 503
        : ERROR_TYPE_TO_HTTP[errorType]
      : null

  const upstreamStatus =
    validHttpErrorStatus(upstreamObj?.http_status) ??
    validHttpErrorStatus(obj.upstream_status) ??
    validHttpErrorStatus(nested?.upstream_status) ??
    validHttpErrorStatus(nested?.code) ??
    validHttpErrorStatus(obj.status) ??
    (grpcStatus && GRPC_STATUS_TO_HTTP[grpcStatus]) ??
    inferredErrorTypeStatus ??
    null

  const explicitReason =
    (typeof upstreamObj?.reason === 'string' && upstreamObj.reason.trim()) ||
    (typeof obj.upstream_reason === 'string' && obj.upstream_reason.trim()) ||
    (typeof nested?.upstream_reason === 'string' && nested.upstream_reason.trim()) ||
    detailReasons[0] ||
    (typeof nested?.code === 'string' && nested.code.trim()) ||
    null

  const upstreamModel =
    (typeof upstreamObj?.model === 'string' && upstreamObj.model.trim()) ||
    (typeof nested?.model === 'string' && nested.model.trim()) ||
    (typeof obj.model === 'string' && obj.model.trim()) ||
    null

  const rawRetryMs = upstreamObj?.retry_after_ms ?? obj.retry_after_ms ?? nested?.retry_after_ms
  let retryAfterMs =
    Number.isInteger(rawRetryMs) && rawRetryMs >= 1 && rawRetryMs <= MAX_QUOTA_RETRY_AFTER_MS ? rawRetryMs : null
  if (retryAfterMs == null && typeof upstreamObj?.retry_after_raw === 'string' && upstreamObj.retry_after_raw.trim()) {
    const rawStr = upstreamObj.retry_after_raw.trim()
    const secMatch = /^(\d+(?:\.\d+)?)\s*s?$/i.exec(rawStr)
    if (secMatch) {
      const parsedMs = Math.round(Number(secMatch[1]) * 1000)
      if (Number.isFinite(parsedMs) && parsedMs >= 1 && parsedMs <= MAX_QUOTA_RETRY_AFTER_MS) {
        retryAfterMs = parsedMs
      }
    } else {
      retryAfterMs = parseRetryDurationMs(rawStr)
    }
  }
  if (retryAfterMs == null && typeof message === 'string' && message) {
    retryAfterMs = parseRetryDurationMs(message)
  }
  const workerCode =
    (typeof obj.worker_code === 'string' && obj.worker_code.trim()) ||
    (typeof nested?.worker_code === 'string' && nested.worker_code.trim()) ||
    null
  const upstreamCode =
    (typeof nested?.upstream_code === 'string' && nested.upstream_code.trim()) ||
    (typeof obj.upstream_code === 'string' && obj.upstream_code.trim()) ||
    null
  const cooldownFastFail =
    obj.cooldown_fast_fail === true ||
    nested?.cooldown_fast_fail === true ||
    [rawCode, workerCode, upstreamCode, errorType].some(
      (c) => typeof c === 'string' && c.trim().toLowerCase() === 'cooldown_fast_fail',
    ) ||
    isGeminiCooldownFastFailMessage(message)
  const nestedDetailsObj =
    nested?.details && typeof nested.details === 'object' && !Array.isArray(nested.details)
      ? nested.details
      : obj.details && typeof obj.details === 'object' && !Array.isArray(obj.details)
        ? obj.details
        : null

  const retryable =
    typeof obj.retryable === 'boolean'
      ? obj.retryable
      : typeof nested?.retryable === 'boolean'
        ? nested.retryable
        : typeof nestedDetailsObj?.retryable === 'boolean'
          ? nestedDetailsObj.retryable
          : detailRetryable

  const failoverable =
    typeof obj.failoverable === 'boolean'
      ? obj.failoverable
      : typeof nested?.failoverable === 'boolean'
        ? nested.failoverable
        : typeof nestedDetailsObj?.failoverable === 'boolean'
          ? nestedDetailsObj.failoverable
          : detailFailoverable

  const contentRejected =
    obj.content_rejected === true ||
    nested?.content_rejected === true ||
    rawCode === 'gemini_content_rejected' ||
    detailReasons.includes('gemini_content_rejected')

  return {
    code: rawCode,
    workerCode,
    message,
    upstreamStatus,
    upstreamReason: explicitReason,
    upstreamModel,
    detailReasons,
    grpcStatus,
    errorType,
    retryAfterMs,
    cooldownFastFail,
    contentRejected,
    retryable,
    failoverable,
    validationUrl,
    appealUrl,
  }
}

const GOOGLE_BAN_REASONS = ['ACCOUNT_SUSPENDED', 'GEMINI_ACCOUNT_SUSPENDED', 'TOS_VIOLATION']
const GOOGLE_CLIENT_TERMS_REASON = 'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT'

function payloadUpstreamReason(obj, extracted = null) {
  const info = extracted || extractCragErrorFields(obj)
  const nested =
    obj?.error && typeof obj.error === 'object' && !Array.isArray(obj.error)
      ? obj.error
      : obj?.response?.error && typeof obj.response.error === 'object' && !Array.isArray(obj.response.error)
        ? obj.response.error
        : null
  // Collect every structured reason first: an explicit ban code wins wherever it sits, and the
  // client-terms signal only stands alone when no ban code accompanies it.
  const reasons = [info.upstreamReason, nested?.reason, nested?.reasonCode, ...info.detailReasons, info.code]
    .filter((cand) => typeof cand === 'string' && cand.trim())
    .map((cand) => cand.trim().toUpperCase())
  const ban = GOOGLE_BAN_REASONS.find((r) => reasons.includes(r))
  if (ban) return ban
  if (reasons.includes(GOOGLE_CLIENT_TERMS_REASON)) return GOOGLE_CLIENT_TERMS_REASON
  const known = reasons.find((r) => UPSTREAM_403_REASON_TOKENS.includes(r))
  if (known) return known
  if (typeof info.upstreamReason === 'string' && info.upstreamReason.trim()) {
    return info.upstreamReason.trim().toUpperCase()
  }
  const texts = [
    typeof obj?.message === 'string' ? obj.message : '',
    typeof obj?.error === 'string' ? obj.error : '',
    info.message || '',
  ]
  for (const rawText of texts) {
    const val = rawText.trim()
    if (!val) continue
    const upper = val.toUpperCase()
    for (const token of UPSTREAM_403_REASON_TOKENS) {
      if (upper.includes(token)) return token
    }
  }
  return null
}

/**
 * Classify any upstream HTTP 403 error into a Gemini account/proxy failure code.
 * Shared SSOT between direct-client, scheduler SSE error frames, and /infer fallback.
 */
export function classifyUpstream403(obj, message, extracted = null) {
  const info = extracted || extractCragErrorFields(obj)
  const code = info.code
  const reason = payloadUpstreamReason(obj, info)
  const hay = `${typeof obj?.error === 'string' ? obj.error : ''} ${typeof obj?.message === 'string' ? obj.message : ''} ${message || info.message || ''}`

  if (code === 'gemini_auth_failed' || reason === 'AUTH_FAILED' || reason === 'GEMINI_AUTH_FAILED') {
    return { status: 403, code: 'gemini_auth_failed', reason: reason || 'AUTH_FAILED', proxyEdgeForbidden: false }
  }
  if (code === 'gemini_account_suspended' || reason === 'ACCOUNT_SUSPENDED' || reason === 'GEMINI_ACCOUNT_SUSPENDED') {
    return {
      status: 403,
      code: 'gemini_account_suspended',
      reason: reason || 'ACCOUNT_SUSPENDED',
      proxyEdgeForbidden: false,
    }
  }
  // Terms this client cannot present ("Terms of service ..." in the text): not a TOS violation.
  if (reason === 'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT') {
    return { status: 403, code: 'gemini_client_unsupported', reason, proxyEdgeForbidden: false }
  }
  const isTosText = TOS_DISABLED_TEXT_RE.test(hay)
  if (
    code === 'gemini_account_ineligible' ||
    reason === 'TOS_VIOLATION' ||
    reason === 'ACCOUNT_INELIGIBLE' ||
    reason === 'SUBSCRIPTION_REQUIRED' ||
    reason === 'INSUFFICIENT_TIER' ||
    isTosText
  ) {
    const resolvedReason =
      reason === 'TOS_VIOLATION' || isTosText
        ? 'TOS_VIOLATION'
        : reason === 'ACCOUNT_INELIGIBLE' || reason === 'SUBSCRIPTION_REQUIRED' || reason === 'INSUFFICIENT_TIER'
          ? reason
          : 'ACCOUNT_INELIGIBLE'
    return {
      status: 403,
      code: 'gemini_account_ineligible',
      reason: resolvedReason,
      proxyEdgeForbidden: false,
    }
  }
  if (code === 'gemini_account_verification_required' || reason === 'VALIDATION_REQUIRED') {
    return {
      status: 403,
      code: 'gemini_account_verification_required',
      reason: reason || 'VALIDATION_REQUIRED',
      proxyEdgeForbidden: false,
    }
  }
  if (
    code === 'gemini_client_unsupported' ||
    reason === 'UNSUPPORTED_CLIENT' ||
    reason === 'CLIENT_NOT_ALLOWED' ||
    reason === 'APP_VERSION_OUTDATED'
  ) {
    return {
      status: 403,
      code: 'gemini_client_unsupported',
      reason: reason || 'UNSUPPORTED_CLIENT',
      proxyEdgeForbidden: false,
    }
  }
  if (
    code === 'gemini_location_unsupported' ||
    reason === 'UNSUPPORTED_REGION' ||
    reason === 'LOCATION_NOT_SUPPORTED' ||
    reason === 'USER_LOCATION_UNSUPPORTED'
  ) {
    return {
      status: 403,
      code: 'gemini_location_unsupported',
      reason: reason || 'UNSUPPORTED_REGION',
      proxyEdgeForbidden: false,
    }
  }
  if (ACCOUNT_SUSPENDED_TEXT_RE.test(hay)) {
    return {
      status: 403,
      code: 'gemini_account_suspended',
      reason: reason || 'ACCOUNT_SUSPENDED',
      proxyEdgeForbidden: false,
    }
  }
  if (PROXY_EDGE_403_RE.test(hay)) {
    return {
      status: 502,
      code: 'gemini_proxy_error',
      reason: reason || 'PROXY_FORBIDDEN',
      proxyEdgeForbidden: true,
    }
  }
  return {
    status: 403,
    code: 'gemini_location_unsupported',
    reason: reason || info.grpcStatus || 'PERMISSION_DENIED',
    proxyEdgeForbidden: false,
  }
}

function mapEffective403(obj, message, makeErr, extracted = null) {
  const cls = classifyUpstream403(obj, message, extracted)
  const err = makeErr(
    cls.status,
    cls.code,
    cls.proxyEdgeForbidden ? message || 'Upstream proxy or edge rejected request (HTTP 403)' : message,
  )
  if (cls.proxyEdgeForbidden) {
    err.upstreamStatus = 403
    err.proxyEdgeForbidden = true
    err.localError = true
  }
  if (cls.reason) err.upstreamReason = cls.reason
  return err
}

/**
 * CRAGGemini's agy CLI budgets the replayed trajectory against the model input window before it
 * calls Google. When the history alone no longer fits, the budget left for messages drops to zero
 * and agy aborts the turn with
 *   "agent executor error: generating and executing: serializing trajectory:
 *    maxMessageTokens must be positive, got 0"
 * which reaches us as a generic 502. It is a context-window overflow of this request, identical on
 * every slot, so it must not fail over, trip circuits or count toward the scheduler poison guard.
 */
const GEMINI_CONTEXT_OVERFLOW_RE =
  /maxMessageTokens must be positive|serializing trajectory:.*(?:no messages fit|token budget|context length|context window|too many tokens)/i

/** Google-native wording so downstream gateways and clients recognize context overflow. */
export const GEMINI_CONTEXT_OVERFLOW_MESSAGE =
  'The input token count exceeds the maximum number of tokens allowed for this model. ' +
  'Compact or truncate the conversation history and retry.'

export const GEMINI_CONTEXT_OVERFLOW_REASON = 'context_length_exceeded'

export function isGeminiContextOverflowMessage(message) {
  return typeof message === 'string' && GEMINI_CONTEXT_OVERFLOW_RE.test(message)
}

function isGeminiContextOverflowPayload(extracted, message) {
  return (
    extracted.code === GEMINI_CONTEXT_OVERFLOW_REASON ||
    extracted.workerCode === GEMINI_CONTEXT_OVERFLOW_REASON ||
    extracted.detailReasons.includes(GEMINI_CONTEXT_OVERFLOW_REASON) ||
    isGeminiContextOverflowMessage(message)
  )
}

/**
 * CRAGGemini reports the `prompt_part_too_long` byte bounds as top-level `limit` / `actual`
 * (raw envelope) or inside a nested `error` object. Only a safe-integer pair is trusted.
 */
function promptPartBounds(payload) {
  const obj = payload && typeof payload === 'object' && !Array.isArray(payload) ? payload : {}
  const nested = obj.error && typeof obj.error === 'object' && !Array.isArray(obj.error) ? obj.error : {}
  for (const src of [obj, nested]) {
    if (Number.isSafeInteger(src.limit) && Number.isSafeInteger(src.actual)) {
      return { limit: src.limit, actual: src.actual }
    }
  }
  return null
}

/**
 * Map a CRAGGemini kernel JSON error response identically to
 * `scripts/gemini_host_native.py::_map_worker_error`.
 */
export function mapCragWorkerError(httpStatus, payload) {
  const obj = payload && typeof payload === 'object' ? payload : {}
  const extracted = extractCragErrorFields(obj)
  const code = extracted.code
  const message = extracted.message
  let upstream = extracted.upstreamStatus
  if (upstream == null && (httpStatus === 502 || httpStatus == null) && message) {
    const m = EMBEDDED_UPSTREAM_5XX_RE.exec(message)
    if (m) upstream = Number(m[1])
  }
  const makeErr = (status, errCode, errMsg) => {
    const err = new Error(errMsg || errCode)
    err.status = status
    err.code = errCode
    err.upstreamStatus = upstream ?? (Number.isInteger(httpStatus) ? httpStatus : status)
    if (extracted.workerCode || code) err.workerCode = extracted.workerCode || code
    if (extracted.upstreamReason) err.upstreamReason = extracted.upstreamReason
    if (extracted.grpcStatus) err.upstreamGrpcStatus = extracted.grpcStatus
    if (extracted.upstreamModel) err.upstreamModel = extracted.upstreamModel
    if (extracted.cooldownFastFail) err.cooldownFastFail = true
    if (extracted.retryAfterMs != null) {
      err.retryAfterMs = extracted.retryAfterMs
      err.retryAfter = Math.ceil(extracted.retryAfterMs / 1000)
    }
    if (extracted.validationUrl) err.validationUrl = extracted.validationUrl
    if (extracted.appealUrl) err.appealUrl = extracted.appealUrl
    if (typeof extracted.retryable === 'boolean') err.retryable = extracted.retryable
    if (typeof extracted.failoverable === 'boolean') err.failoverable = extracted.failoverable
    if (code === 'bridge_disconnected' && upstream == null) {
      err.bridgeDisconnected = true
      err.localError = true
    }
    if (code === 'prompt_part_too_long' || extracted.workerCode === 'prompt_part_too_long') {
      const bounds = promptPartBounds(obj)
      if (bounds) err.details = { reason: 'prompt_part_too_long', ...bounds }
    }
    return err
  }
  const markLocalError = (err) => {
    err.localError = true
    return err
  }
  const markNonRetryableRequestError = (err) => {
    if (typeof extracted.retryable !== 'boolean') err.retryable = false
    if (typeof extracted.failoverable !== 'boolean') err.failoverable = false
    err.tripCircuit = false
    return err
  }
  if (code && LICENSE_ERROR_CODES.has(code)) {
    return markLocalError(makeErr(403, code, message || GEMINI_LICENSE_MESSAGES[code] || code))
  }
  if (code === 'gemini_subscription_sync_pending') {
    return markLocalError(makeErr(503, code, message || GEMINI_LICENSE_MESSAGES[code] || code))
  }
  if (code && LOCAL_PROXY_ERROR_CODES.has(code)) {
    const proxyCode = code === 'gemini_proxy_unavailable' ? 'gemini_proxy_unavailable' : 'gemini_proxy_error'
    return markLocalError(makeErr(proxyCode === 'gemini_proxy_unavailable' ? 503 : 502, proxyCode, message))
  }
  if (code === 'gemini_maintenance_draining' || extracted.workerCode === 'gemini_maintenance_draining') {
    const err = markLocalError(
      makeErr(
        503,
        'gemini_maintenance_draining',
        message || 'Gemini host is restarting for maintenance; retry shortly.',
      ),
    )
    err.maintenanceDraining = true
    err.retryable = true
    err.failoverable = false
    err.tripCircuit = false
    return err
  }
  if (code && LOCAL_HOST_ERROR_CODES.has(code)) {
    return markLocalError(makeErr(code === 'gemini_host_unavailable' ? 503 : 502, code, message))
  }
  const effectiveStatus = upstream ?? httpStatus
  if (isGeminiContextOverflowPayload(extracted, message)) {
    // Request-side context overflow (legacy agy maxMessageTokens or craggemini 0.6.12
    // HTTP 400 context_length_exceeded); worker retry/failover hints do not apply.
    const err = makeErr(400, 'gemini_invalid_request', GEMINI_CONTEXT_OVERFLOW_MESSAGE)
    err.upstreamStatus = 400
    err.details = { reason: GEMINI_CONTEXT_OVERFLOW_REASON }
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    err.localError = true
    return err
  }
  if (code === 'unsupported_turn' || code === 'gemini_unsupported_turn') {
    return markLocalError(markNonRetryableRequestError(makeErr(400, 'gemini_unsupported_turn', message)))
  }
  if (code === 'request_size' || extracted.workerCode === 'request_size') {
    return markLocalError(markNonRetryableRequestError(makeErr(413, 'gemini_invalid_request', message)))
  }
  if (code && WORKER_INVALID_REQUEST_CODES.has(code)) {
    const err = markNonRetryableRequestError(makeErr(400, 'gemini_invalid_request', message))
    if (
      LOCAL_WORKER_VALIDATION_CODES.has(code) ||
      (extracted.workerCode && LOCAL_WORKER_VALIDATION_CODES.has(extracted.workerCode))
    ) {
      err.localError = true
    }
    return err
  }
  if (code === 'partial_output_nonretryable') {
    const err = makeErr(502, 'gemini_inference_invalid_output', message)
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    return err
  }
  if (code === 'acp_builtin_tool_denied') {
    const err = makeErr(502, 'gemini_inference_invalid_output', message)
    if (typeof extracted.retryable !== 'boolean') err.retryable = true
    err.failoverable = typeof extracted.failoverable === 'boolean' ? extracted.failoverable : false
    err.tripCircuit = false
    return err
  }
  if (code === 'acp_models_uninitialized') {
    const err = makeErr(502, 'gemini_inference_invalid_output', message)
    if (typeof extracted.retryable !== 'boolean') err.retryable = true
    if (typeof extracted.failoverable !== 'boolean') err.failoverable = true
    return err
  }
  if (code && WORKER_INVALID_OUTPUT_502_CODES.has(code)) {
    return makeErr(502, 'gemini_inference_invalid_output', message)
  }
  if (code && (WORKER_BUSY_503_CODES.has(code) || WORKER_UNAVAILABLE_503_CODES.has(code))) {
    const isBusy = WORKER_BUSY_503_CODES.has(code)
    const err = markLocalError(
      makeErr(503, isBusy ? 'gemini_operation_busy' : 'gemini_native_worker_unavailable', message),
    )
    if (code === 'acp_worker_draining' || code === 'kernel_stopping') {
      err.maintenanceDraining = true
    }
    if (typeof extracted.retryable !== 'boolean') err.retryable = false
    if (typeof extracted.failoverable !== 'boolean') err.failoverable = true
    if (isBusy || err.maintenanceDraining) err.tripCircuit = false
    return err
  }
  if ((code && WORKER_TIMEOUT_CODES.has(code)) || effectiveStatus === 504 || effectiveStatus === 408) {
    return makeErr(504, 'gemini_inference_timeout', message)
  }
  if (
    code === 'cancelled' ||
    code === 'caller_disconnected' ||
    code === 'gemini_inference_cancelled' ||
    extracted.detailReasons.includes('cancelled')
  ) {
    const err = makeErr(499, 'gemini_inference_cancelled', message)
    err.retryable = false
    err.failoverable = false
    err.tripCircuit = false
    return err
  }
  if (effectiveStatus === 429 || code === 'gemini_quota_exhausted' || code === 'gemini_content_rejected') {
    const contentRejected = extracted.contentRejected
    const err = makeErr(429, contentRejected ? 'gemini_content_rejected' : 'gemini_quota_exhausted', message)
    if (upstream == null) err.upstreamStatus = 429
    if (extracted.retryAfterMs != null) {
      err.retryAfterMs = extracted.retryAfterMs
      err.retryAfter = Math.ceil(extracted.retryAfterMs / 1000)
    }
    if (extracted.upstreamReason) {
      err.upstreamReason = extracted.upstreamReason
    }
    if (contentRejected) {
      err.contentRejected = true
      err.retryable = false
      err.failoverable = false
      err.tripCircuit = false
    } else if (extracted.cooldownFastFail) {
      // Worker rejected locally from its own active cooldown table before contacting Google.
      err.localError = true
      err.retryable = false
      err.failoverable = typeof extracted.failoverable === 'boolean' ? extracted.failoverable : true
      err.tripCircuit = false
    } else {
      // Google upstream 429 normally never fails over within the same request, except explicit
      // account-level `Individual quota reached` which requires switching accounts cleanly.
      const isIndividualQuota =
        isIndividualQuotaReachedMessage(message) || isIndividualQuotaReachedMessage(extracted.upstreamReason)
      err.retryable = false
      err.failoverable = isIndividualQuota
    }
    return err
  }
  if (
    (code && SESSION_CONFLICT_WORKER_CODES.has(code)) ||
    (effectiveStatus === 409 && (!code || code === 'ABORTED' || code === 'ALREADY_EXISTS' || code === 'conflict_error'))
  ) {
    const err = makeErr(409, 'gemini_session_conflict', message)
    err.tripCircuit = false
    return err
  }
  if (effectiveStatus === 409) {
    return makeErr(409, 'gemini_inference_failed', message || `Upstream HTTP 409 (${code})`)
  }
  if (
    effectiveStatus === 401 ||
    code === 'gemini_oauth_required' ||
    code === 'oauth_refresh_failed' ||
    code === 'unauthorized'
  ) {
    return makeErr(401, 'gemini_oauth_required', message)
  }
  if (
    effectiveStatus === 403 ||
    code === 'gemini_auth_failed' ||
    code === 'gemini_account_suspended' ||
    code === 'gemini_account_ineligible' ||
    code === 'gemini_account_verification_required' ||
    code === 'gemini_client_unsupported' ||
    code === 'gemini_location_unsupported' ||
    code === 'permission_denied' ||
    code === 'forbidden'
  ) {
    return mapEffective403(obj, message, makeErr, extracted)
  }
  if (code === 'conversation_not_found' || code === 'resume_not_found' || code === 'mcp_slot_not_found') {
    return markLocalError(markNonRetryableRequestError(makeErr(404, 'gemini_invalid_request', message)))
  }
  if (effectiveStatus === 404 || code === 'model_not_found' || code === 'gemini_model_unavailable') {
    return makeErr(404, 'gemini_model_unavailable', message)
  }
  if (effectiveStatus === 400 || effectiveStatus === 413 || effectiveStatus === 422) {
    return markNonRetryableRequestError(makeErr(effectiveStatus === 413 ? 413 : 400, 'gemini_invalid_request', message))
  }
  if (code === 'upstream_overloaded' || code === 'overloaded' || effectiveStatus === 529) {
    const err = makeErr(529, 'gemini_upstream_unavailable', message || 'Upstream overloaded. Please retry shortly.')
    if (upstream == null) err.upstreamStatus = 529
    if (extracted.retryAfterMs != null) {
      err.retryAfterMs = extracted.retryAfterMs
      err.retryAfter = Math.ceil(extracted.retryAfterMs / 1000)
    }
    return err
  }
  if (
    code === 'upstream_unavailable' ||
    code === 'gemini_upstream_unavailable' ||
    effectiveStatus === 503 ||
    /\bno capacity available\b/i.test(String(message || ''))
  ) {
    const err = makeErr(
      503,
      'gemini_upstream_unavailable',
      message || 'Gemini upstream service temporarily unavailable',
    )
    if (upstream == null) err.upstreamStatus = 503
    if (extracted.retryAfterMs != null) {
      err.retryAfterMs = extracted.retryAfterMs
      err.retryAfter = Math.ceil(extracted.retryAfterMs / 1000)
    }
    return err
  }
  const finalStatus = effectiveStatus >= 400 && effectiveStatus <= 599 ? effectiveStatus : 502
  return makeErr(finalStatus, 'gemini_inference_failed', message || `Upstream HTTP ${finalStatus}`)
}

export function targetSupportsWireProtocol(target, wireProtocol) {
  if (!target || typeof wireProtocol !== 'string' || !wireProtocol) return false
  const protoCaps = target.protocolCapabilities
  if (Array.isArray(protoCaps?.internal_wire_protocols)) {
    return protoCaps.internal_wire_protocols.includes(wireProtocol)
  }
  const caps = Array.isArray(target.capabilities) ? target.capabilities : []
  if (wireProtocol === 'anthropic') return caps.includes('internal_anthropic_wire_v1')
  if (wireProtocol === 'gemini') return caps.includes('internal_gemini_wire_v1')
  if (wireProtocol === 'openai-responses') return caps.includes('internal_openai_responses_wire_v1')
  if (wireProtocol === 'openai-chat') return caps.includes('internal_openai_chat_wire_v1')
  if (wireProtocol === 'raw') return true
  return false
}

export function targetSupportsProviderResult(target) {
  if (!target) return false
  if (target.protocolCapabilities?.provider_result_v2 === true) return true
  return Array.isArray(target.capabilities) && target.capabilities.includes('provider_result_v2')
}

export function targetSupportsAcpAdmission(target) {
  if (!target) return false
  if (target.protocolCapabilities?.acp_admission_v1 === true) return true
  return Array.isArray(target.capabilities) && target.capabilities.includes('acp_admission_v1')
}

export function targetSupportsAcpCustomAgent(target) {
  if (!target) return false
  if (target.protocolCapabilities?.acp_custom_agent_v1 === true) return true
  return Array.isArray(target.capabilities) && target.capabilities.includes('acp_custom_agent_v1')
}

export function targetSupportsErrorFailoverable(target) {
  if (!target) return false
  if (target.protocolCapabilities?.error_failoverable_v1 === true) return true
  return Array.isArray(target.capabilities) && target.capabilities.includes('error_failoverable_v1')
}

export function targetSupportsCleanAcpText(target) {
  if (!target || typeof target !== 'object') return false
  const protoCaps = target.protocolCapabilities
  if (Array.isArray(protoCaps?.internal_wire_protocols) && protoCaps.internal_wire_protocols.length > 0) {
    return true
  }
  const caps = Array.isArray(target.capabilities) ? target.capabilities : []
  return (
    caps.includes('internal_wire_protocol_v1') ||
    caps.includes('internal_anthropic_wire_v1') ||
    caps.includes('internal_gemini_wire_v1') ||
    caps.includes('internal_openai_responses_wire_v1') ||
    caps.includes('internal_openai_chat_wire_v1')
  )
}

export function normalizeTargetCapabilities(rawCaps, rawProtoCaps) {
  const capabilities = Array.isArray(rawCaps) ? rawCaps.filter((c) => typeof c === 'string' && c.trim()) : []
  const pc = rawProtoCaps && typeof rawProtoCaps === 'object' && !Array.isArray(rawProtoCaps) ? rawProtoCaps : {}
  const internalWireProtocols = Array.isArray(pc.internal_wire_protocols)
    ? pc.internal_wire_protocols.filter((p) => typeof p === 'string' && VALID_WIRE_PROTOCOLS.has(p))
    : []
  const extraAllowedBodyKeys = Array.isArray(pc.extra_allowed_body_keys)
    ? [
        ...new Set(pc.extra_allowed_body_keys.map((k) => (typeof k === 'string' ? k.trim() : '')).filter(Boolean)),
      ].slice(0, 64)
    : null
  const maxAcpPromptTextBytes =
    typeof pc.max_acp_prompt_text_bytes === 'number' &&
    Number.isInteger(pc.max_acp_prompt_text_bytes) &&
    pc.max_acp_prompt_text_bytes >= 16_384 &&
    pc.max_acp_prompt_text_bytes <= 4 * 1024 * 1024
      ? pc.max_acp_prompt_text_bytes
      : null
  const promptOverflowPolicy =
    pc.prompt_overflow_policy === 'truncate' || pc.prompt_overflow_policy === 'reject'
      ? pc.prompt_overflow_policy
      : null
  const extraProtoCaps = {}
  for (const [key, val] of Object.entries(pc)) {
    if (
      !key ||
      key === 'internal_wire_protocols' ||
      key === 'provider_result_v2' ||
      key === 'per_session_mcp' ||
      key === 'extra_allowed_body_keys' ||
      key === 'max_acp_prompt_text_bytes' ||
      key === 'prompt_overflow_policy' ||
      key === 'kernel_version' ||
      key === 'agy_version' ||
      key === 'min_agy_version' ||
      key === 'agy_version_compatible' ||
      key === 'acp_spec_sha256' ||
      key === '__proto__' ||
      key === 'constructor' ||
      key === 'prototype'
    ) {
      continue
    }
    if (
      typeof val === 'boolean' ||
      (typeof val === 'number' && Number.isFinite(val)) ||
      typeof val === 'string' ||
      Array.isArray(val) ||
      (val && typeof val === 'object')
    ) {
      extraProtoCaps[key] = val
    }
  }
  const protocolCapabilities = {
    ...extraProtoCaps,
    ...(internalWireProtocols.length ? { internal_wire_protocols: internalWireProtocols } : {}),
    ...(pc.provider_result_v2 === true ? { provider_result_v2: true } : {}),
    ...(pc.per_session_mcp === true ? { per_session_mcp: true } : {}),
    ...(pc.acp_admission_v1 === true ? { acp_admission_v1: true } : {}),
    ...(pc.acp_custom_agent_v1 === true || capabilities.includes('acp_custom_agent_v1')
      ? { acp_custom_agent_v1: true }
      : {}),
    ...(pc.error_failoverable_v1 === true ? { error_failoverable_v1: true } : {}),
    ...(pc.external_scheduler_ssot_v1 === true || capabilities.includes('external_scheduler_ssot_v1')
      ? { external_scheduler_ssot_v1: true }
      : {}),
    ...(typeof pc.kernel_version === 'string' && pc.kernel_version.trim()
      ? { kernel_version: pc.kernel_version.trim() }
      : {}),
    ...(typeof pc.agy_version === 'string' && pc.agy_version.trim() ? { agy_version: pc.agy_version.trim() } : {}),
    ...(typeof pc.min_agy_version === 'string' && pc.min_agy_version.trim()
      ? { min_agy_version: pc.min_agy_version.trim() }
      : {}),
    ...(typeof pc.agy_version_compatible === 'boolean' ? { agy_version_compatible: pc.agy_version_compatible } : {}),
    ...(typeof pc.acp_spec_sha256 === 'string' && /^[a-f0-9]{64}$/i.test(pc.acp_spec_sha256.trim())
      ? { acp_spec_sha256: pc.acp_spec_sha256.trim().toLowerCase() }
      : {}),
    ...(maxAcpPromptTextBytes != null ? { max_acp_prompt_text_bytes: maxAcpPromptTextBytes } : {}),
    ...(promptOverflowPolicy != null ? { prompt_overflow_policy: promptOverflowPolicy } : {}),
    ...(extraAllowedBodyKeys && extraAllowedBodyKeys.length ? { extra_allowed_body_keys: extraAllowedBodyKeys } : {}),
  }
  return { capabilities, protocolCapabilities }
}

export function resolveTargetAcpCapabilities(target) {
  const pc =
    target?.protocolCapabilities && typeof target.protocolCapabilities === 'object'
      ? target.protocolCapabilities
      : target?.protocol_capabilities && typeof target.protocol_capabilities === 'object'
        ? target.protocol_capabilities
        : null
  if (!pc) return null
  const out = {}
  if (typeof pc.kernel_version === 'string' && pc.kernel_version) out.kernel_version = pc.kernel_version
  if (typeof pc.agy_version === 'string' && pc.agy_version) out.agy_version = pc.agy_version
  if (typeof pc.min_agy_version === 'string' && pc.min_agy_version) out.min_agy_version = pc.min_agy_version
  if (typeof pc.agy_version_compatible === 'boolean') out.agy_version_compatible = pc.agy_version_compatible
  if (pc.external_scheduler_ssot_v1 === true) out.external_scheduler_ssot_v1 = true
  if (typeof pc.acp_spec_sha256 === 'string' && pc.acp_spec_sha256) out.acp_spec_sha256 = pc.acp_spec_sha256
  if (Number.isInteger(pc.max_acp_prompt_text_bytes)) out.max_acp_prompt_text_bytes = pc.max_acp_prompt_text_bytes
  if (pc.prompt_overflow_policy === 'truncate' || pc.prompt_overflow_policy === 'reject') {
    out.prompt_overflow_policy = pc.prompt_overflow_policy
  }
  if (Array.isArray(pc.extra_allowed_body_keys) && pc.extra_allowed_body_keys.length) {
    out.extra_allowed_body_keys = pc.extra_allowed_body_keys
  }
  return Object.keys(out).length ? out : null
}

function validTarget(raw) {
  if (!raw || raw.direct !== true) return null
  if (typeof raw.socket_path !== 'string' || !path.isAbsolute(raw.socket_path)) return null
  if (typeof raw.token !== 'string' || !TOKEN_RE.test(raw.token)) return null
  if (typeof raw.message_path !== 'string' || !raw.message_path.startsWith('/internal/')) return null
  const cancelPath =
    typeof raw.cancel_path === 'string' && raw.cancel_path.startsWith('/internal/')
      ? raw.cancel_path
      : raw.account_id
        ? `/internal/v1/accounts/${raw.account_id}/cancel`
        : '/internal/v1/cancel'
  const ttlMs =
    Number.isInteger(raw.ttl_ms) && raw.ttl_ms >= 1000 && raw.ttl_ms <= 120_000 ? raw.ttl_ms : DEFAULT_TARGET_TTL_MS
  const { capabilities, protocolCapabilities } = normalizeTargetCapabilities(
    raw.capabilities,
    raw.protocol_capabilities,
  )
  return {
    socketPath: raw.socket_path,
    token: raw.token,
    messagePath: raw.message_path,
    cancelPath,
    accountId: typeof raw.account_id === 'string' ? raw.account_id : null,
    epoch: typeof raw.epoch === 'string' ? raw.epoch : '',
    capabilities,
    protocolCapabilities,
    ttlMs,
  }
}

function readJsonErrorBody(res) {
  return new Promise((resolve) => {
    const chunks = []
    let total = 0
    res.on('data', (chunk) => {
      if (total < MAX_ERROR_BODY_BYTES) {
        const take = chunk.subarray(0, MAX_ERROR_BODY_BYTES - total)
        chunks.push(take)
        total += take.length
      }
    })
    res.on('end', () => {
      try {
        resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')))
      } catch {
        resolve({})
      }
    })
    res.on('error', () => resolve({}))
  })
}

/**
 * 1-hop direct Unix socket client (`Node -> CRAGGemini kernel.sock`) with
 * short-TTL target caching and transparent fail-closed fallback to Python `/infer`.
 */
export function createDirectCragClient({ callHost, now = () => Date.now() }) {
  const targets = new Map()
  const cancelAgent = new http.Agent({ keepAlive: true, maxSockets: 32, keepAliveMsecs: 15_000 })
  let unsupportedUntil = 0

  const invalidate = (envId = null) => {
    if (envId == null) {
      targets.clear()
    } else {
      targets.delete(envId)
    }
  }

  const resolveTarget = async ({
    id,
    proxyId,
    proxyUrl,
    proxySha256,
    egressOptions = null,
    requestIp = null,
    model,
  }) => {
    const ts = now()
    if (ts < unsupportedUntil) return null
    const egressKey = egressOptions && typeof egressOptions === 'object' ? JSON.stringify(egressOptions) : ''
    const requestIpKey = typeof requestIp === 'string' ? requestIp : ''
    const cached = targets.get(id)
    if (
      cached &&
      cached.expiresAt > ts &&
      cached.proxyId === proxyId &&
      cached.proxySha256 === (proxySha256 || '') &&
      (cached.egressKey || '') === egressKey &&
      (cached.requestIp || '') === requestIpKey
    ) {
      return cached.target
    }
    let response
    try {
      response = await callHost('infer-target', {
        id,
        proxy_id: proxyId,
        proxy_url: proxyUrl,
        ...(proxySha256 ? { proxy_sha256: proxySha256 } : {}),
        ...(egressOptions ? { egress_options: egressOptions } : {}),
        ...(requestIp ? { request_ip_address: requestIp } : {}),
        model,
      })
    } catch (err) {
      if (err?.code === 'gemini_maintenance_draining') {
        targets.delete(id)
        throw err
      }
      // Older Python hosts without /infer-target return 404 -> disable briefly & fall back cleanly.
      if (err?.status === 404 || err?.code === 'gemini_environment_not_found' || err?.code === 'not_found') {
        unsupportedUntil = now() + UNSUPPORTED_RETRY_MS
      }
      return null
    }
    const target = validTarget(response)
    if (!target) {
      targets.delete(id)
      return null
    }
    if (targets.size >= MAX_CACHED_TARGETS) targets.clear()
    targets.set(id, {
      target,
      proxyId,
      proxySha256: proxySha256 || '',
      egressKey,
      requestIp: requestIpKey,
      expiresAt: now() + target.ttlMs,
    })
    return target
  }

  const openDirectStream = (
    target,
    {
      model,
      requestId,
      bodyObj,
      gatewayPolicy = null,
      restartResume = false,
      wireProtocol = null,
      providerResult = false,
      sessionReset = false,
      sessionEphemeral = false,
      isCompact = false,
      isResponsesCompact = false,
      conversationId = null,
      passthroughHeaders = null,
      stripThoughtSignatures = false,
      signal,
      timeoutMs = 300_000,
    },
  ) => {
    const effectiveEphemeral = sessionEphemeral === true || isCompact === true || isResponsesCompact === true
    const effectiveConversationId = effectiveEphemeral ? null : conversationId
    const envelope = buildDirectEnvelope({
      model,
      requestId,
      bodyObj,
      gatewayPolicy,
      restartResume,
      wireProtocol,
      conversationId: effectiveConversationId,
      stripThoughtSignatures,
    })
    if (!envelope) {
      const err = new Error('The selected Gemini environment does not support the requested turn.')
      err.status = 400
      err.code = 'gemini_unsupported_turn'
      err.localError = true
      return Promise.resolve({ ok: false, fallback: false, error: err })
    }
    const bodyBuf = Buffer.from(JSON.stringify(envelope), 'utf8')
    if (bodyBuf.length > MAX_ENVELOPE_BYTES) {
      const err = new Error('Direct CRAGGemini request body exceeds size limit.')
      err.status = 413
      err.code = 'gemini_inference_output_limit'
      err.localError = true
      return Promise.resolve({ ok: false, fallback: false, error: err })
    }
    const headers = {
      Host: 'localhost',
      'X-Kin-Internal-Token': target.token,
      'Content-Type': 'application/json',
      'Content-Length': bodyBuf.length,
      Connection: 'close',
    }
    if (wireProtocol && VALID_WIRE_PROTOCOLS.has(wireProtocol)) {
      headers['X-Craggemini-Wire-Protocol'] = wireProtocol
    }
    if (providerResult === true) {
      headers['X-Craggemini-Provider-Result'] = '1'
    }
    if (sessionReset === true) {
      headers['X-Craggemini-Session-Reset'] = '1'
    }
    if (isCompact === true || isResponsesCompact === true) {
      headers['X-Craggemini-Compact'] = '1'
    }
    if (effectiveEphemeral) {
      headers['X-Craggemini-Session-Ephemeral'] = '1'
    } else if (typeof effectiveConversationId === 'string' && CONV_ID_RE.test(effectiveConversationId)) {
      headers['X-Craggemini-Conversation-Id'] = effectiveConversationId
    }
    if (passthroughHeaders && typeof passthroughHeaders === 'object') {
      for (const name of PASSTHROUGH_CODEX_HEADERS) {
        const rawVal = passthroughHeaders[name]
        if (typeof rawVal !== 'string') continue
        const cleanVal = rawVal.replace(/[\r\n\x00-\x1f\x7f]/g, '').trim()
        if (cleanVal && cleanVal.length <= MAX_PASSTHROUGH_HEADER_LEN) {
          headers[name] = cleanVal
        }
      }
    }
    if (signal?.aborted) {
      const err = new Error('The Gemini turn was cancelled.')
      err.status = 499
      err.code = 'gemini_inference_cancelled'
      return Promise.resolve({ ok: false, fallback: false, error: err })
    }
    return new Promise((resolve) => {
      let settled = false
      let socketConnected = false
      let timer = null
      let req = null
      const onAbort = () => {
        if (req && !req.destroyed) req.destroy()
        const err = new Error('The Gemini turn was cancelled.')
        err.status = 499
        err.code = 'gemini_inference_cancelled'
        finish({ ok: false, fallback: false, error: err })
      }
      const finish = (outcome) => {
        if (settled) return
        settled = true
        if (timer) {
          clearTimeout(timer)
          timer = null
        }
        if (signal) signal.removeEventListener('abort', onAbort)
        resolve(outcome)
      }
      const compactPath =
        isResponsesCompact === true &&
        typeof target.messagePath === 'string' &&
        target.messagePath.endsWith('/messages')
          ? `${target.messagePath.slice(0, -'/messages'.length)}/responses/compact`
          : null
      const dispatchPath = (reqPath, allowCompactFallback) => {
        req = http.request(
          {
            socketPath: target.socketPath,
            method: 'POST',
            path: reqPath,
            agent: false,
            headers,
          },
          async (res) => {
            const contentType = String(res.headers['content-type'] || '')
              .split(';')[0]
              .trim()
              .toLowerCase()
            if (res.statusCode === 200 && contentType === 'text/event-stream') {
              finish({ ok: true, res })
              return
            }
            // Rolling-upgrade fallback for older craggemini kernels lacking `/responses/compact`.
            if (allowCompactFallback && res.statusCode === 404) {
              res.resume()
              if (settled || signal?.aborted) return
              dispatchPath(target.messagePath, false)
              return
            }
            // Rotated token or account/route disappeared on shard -> fall back to Python /infer.
            if (res.statusCode === 401 || res.statusCode === 404) {
              res.resume()
              finish({ ok: false, fallback: true, mayHaveSubmitted: false })
              return
            }
            const payload = await readJsonErrorBody(res)
            const mapped = mapCragWorkerError(res.statusCode || 502, payload)
            finish({ ok: false, fallback: false, error: mapped })
          },
        )
        socketConnected = false
        // Attach a persistent 'error' handler immediately after http.request() so
        // destroying req on abort/timeout or post-response socket reset never escalates
        // into an uncaughtException (socket hang up).
        req.on('socket', (sock) => {
          if (sock.connecting === false) {
            socketConnected = true
          } else {
            sock.once('connect', () => {
              socketConnected = true
            })
          }
        })
        req.on('error', (err) => {
          if (settled) return
          if (signal?.aborted) {
            onAbort()
            return
          }
          const mayHaveSubmitted = socketConnected || !PRE_CONNECT_FALLBACK_CODES.has(err?.code)
          if (TRANSPORT_FALLBACK_CODES.has(err?.code)) {
            finish({ ok: false, fallback: true, mayHaveSubmitted })
            return
          }
          finish({ ok: false, fallback: true, mayHaveSubmitted })
        })
        req.end(bodyBuf)
      }
      timer = setTimeout(() => {
        if (req && !req.destroyed) req.destroy()
        const err = new Error('The Gemini turn timed out.')
        err.status = 504
        err.code = 'gemini_inference_timeout'
        finish({ ok: false, fallback: false, error: err })
      }, timeoutMs)
      if (signal) {
        if (signal.aborted) {
          onAbort()
          return
        }
        signal.addEventListener('abort', onAbort, { once: true })
      }
      dispatchPath(compactPath || target.messagePath, Boolean(compactPath))
    })
  }

  const submitDirectImages = ({ target, kind = 'generations', bodyObj, requestId, timeoutMs = 180_000, signal }) => {
    if (!target || !bodyObj || typeof bodyObj !== 'object' || Array.isArray(bodyObj)) {
      const err = new Error('Invalid direct Gemini images request.')
      err.status = 400
      err.code = 'gemini_invalid_request'
      err.localError = true
      return Promise.resolve({ ok: false, error: err })
    }
    const subpath = kind === 'edits' ? '/images/edits' : '/images/generations'
    const imagesPath =
      typeof target.messagePath === 'string' && target.messagePath.endsWith('/messages')
        ? `${target.messagePath.slice(0, -'/messages'.length)}${subpath}`
        : target.accountId
          ? `/internal/v1/accounts/${target.accountId}${subpath}`
          : `/internal/v1${subpath}`
    const payloadObj =
      typeof requestId === 'string' && requestId && bodyObj.request_id === undefined
        ? { ...bodyObj, request_id: requestId }
        : bodyObj
    const bodyBuf = Buffer.from(JSON.stringify(payloadObj), 'utf8')
    if (bodyBuf.length > MAX_ENVELOPE_BYTES) {
      const err = new Error('Direct CRAGGemini images request body exceeds size limit.')
      err.status = 413
      err.code = 'gemini_inference_output_limit'
      err.localError = true
      return Promise.resolve({ ok: false, error: err })
    }
    const headers = {
      Host: 'localhost',
      'X-Kin-Internal-Token': target.token,
      'Content-Type': 'application/json',
      'Content-Length': bodyBuf.length,
      Connection: 'close',
    }
    if (target.accountId) {
      headers['X-Account-Id'] = target.accountId
    }
    if (signal?.aborted) {
      const err = new Error('The Gemini image request was cancelled.')
      err.status = 499
      err.code = 'gemini_inference_cancelled'
      return Promise.resolve({ ok: false, error: err })
    }
    return new Promise((resolve) => {
      let settled = false
      let timer = null
      let req = null
      let activeRes = null
      const finish = (outcome) => {
        if (settled) return
        settled = true
        if (timer) {
          clearTimeout(timer)
          timer = null
        }
        if (signal) signal.removeEventListener('abort', onAbort)
        resolve(outcome)
      }
      const onAbort = () => {
        if (activeRes && !activeRes.destroyed) activeRes.destroy()
        if (req && !req.destroyed) req.destroy()
        const err = new Error('The Gemini image request was cancelled.')
        err.status = 499
        err.code = 'gemini_inference_cancelled'
        finish({ ok: false, error: err })
      }
      req = http.request(
        {
          socketPath: target.socketPath,
          method: 'POST',
          path: imagesPath,
          agent: false,
          headers,
        },
        async (res) => {
          activeRes = res
          const status = res.statusCode || 502
          if (status === 200) {
            const chunks = []
            let total = 0
            res.on('data', (chunk) => {
              const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
              total += buf.length
              if (total > MAX_ENVELOPE_BYTES) {
                res.destroy()
                const err = new Error('CRAGGemini images response exceeds maximum allowed size.')
                err.status = 502
                err.code = 'gemini_inference_output_limit'
                finish({ ok: false, status: 502, error: err })
                return
              }
              chunks.push(buf)
            })
            res.on('end', () => {
              if (settled) return
              try {
                const parsed = JSON.parse(Buffer.concat(chunks, total).toString('utf8'))
                const hasImage =
                  Array.isArray(parsed?.data) &&
                  parsed.data.some(
                    (row) =>
                      row &&
                      typeof row === 'object' &&
                      ((typeof row.b64_json === 'string' && row.b64_json.trim().length > 0) ||
                        (typeof row.url === 'string' && row.url.trim().length > 0)),
                  )
                if (!hasImage) {
                  const err = new Error('CRAGGemini images endpoint returned no image data.')
                  err.status = 502
                  err.code = 'gemini_inference_invalid_output'
                  err.failoverable = true
                  finish({ ok: false, status: 502, error: err })
                  return
                }
                finish({ ok: true, status: 200, body: parsed })
              } catch {
                const err = new Error('CRAGGemini images endpoint returned invalid JSON.')
                err.status = 502
                err.code = 'gemini_inference_failed'
                finish({ ok: false, status: 502, error: err })
              }
            })
            res.on('error', () => {
              const err = new Error('CRAGGemini images response stream interrupted.')
              err.status = 502
              err.code = 'gemini_upstream_unavailable'
              err.failoverable = true
              finish({ ok: false, status: 502, error: err })
            })
            return
          }
          const payload = await readJsonErrorBody(res)
          if (status === 401) {
            invalidate(target.accountId)
          }
          const errCode = payload?.error?.code || payload?.code || ''
          if (status === 404 && !errCode) {
            const err = new Error('The selected CRAGGemini worker does not support /images endpoints.')
            err.status = 503
            err.code = 'gemini_upstream_unavailable'
            err.failoverable = true
            finish({ ok: false, status: 404, error: err })
            return
          }
          const mapped = mapCragWorkerError(status, payload)
          finish({ ok: false, status, error: mapped })
        },
      )
      req.on('error', (err) => {
        if (settled) return
        if (signal?.aborted) {
          onAbort()
          return
        }
        invalidate(target.accountId)
        const mapped = new Error(`CRAGGemini images socket error: ${err?.code || err?.message || err}`)
        mapped.status = 503
        mapped.code = 'gemini_upstream_unavailable'
        mapped.failoverable = true
        finish({ ok: false, status: 503, error: mapped })
      })
      timer = setTimeout(() => {
        if (activeRes && !activeRes.destroyed) activeRes.destroy()
        if (req && !req.destroyed) req.destroy()
        const err = new Error('The Gemini image request timed out.')
        err.status = 504
        err.code = 'gemini_inference_timeout'
        finish({ ok: false, status: 504, error: err })
      }, timeoutMs)
      if (signal) {
        if (signal.aborted) {
          onAbort()
          return
        }
        signal.addEventListener('abort', onAbort, { once: true })
      }
      req.end(bodyBuf)
    })
  }

  const cancelDirectTurn = (target, requestId, { signal } = {}) => {
    if (!target || typeof requestId !== 'string' || !REQUEST_ID_RE.test(requestId)) {
      return Promise.resolve(false)
    }
    const payload = Buffer.from(JSON.stringify({ request_id: requestId }), 'utf8')
    return new Promise((resolve) => {
      const req = http.request(
        {
          socketPath: target.socketPath,
          method: 'POST',
          path: target.cancelPath,
          agent: cancelAgent,
          signal,
          timeout: 2000,
          headers: {
            Host: 'localhost',
            'X-Kin-Internal-Token': target.token,
            'Content-Type': 'application/json',
            'Content-Length': payload.length,
          },
        },
        async (res) => {
          const result = await readJsonErrorBody(res)
          resolve(res.statusCode === 200 && result?.cancelled === true)
        },
      )
      req.on('error', () => resolve(false))
      req.once('timeout', () => {
        req.destroy()
        resolve(false)
      })
      req.end(payload)
    })
  }

  const hasExternalSchedulerSsot = (envId = null) => {
    if (envId != null) {
      const entry = targets.get(envId)
      if (!entry?.target) return null
      return entry.target.protocolCapabilities?.external_scheduler_ssot_v1 === true
    }
    let sawAny = false
    for (const entry of targets.values()) {
      if (!entry?.target) continue
      sawAny = true
      if (entry.target.protocolCapabilities?.external_scheduler_ssot_v1 !== true) return false
    }
    return sawAny ? true : null
  }

  const close = () => {
    targets.clear()
    cancelAgent.destroy()
  }

  return {
    resolveTarget,
    openDirectStream,
    submitDirectImages,
    cancelDirectTurn,
    hasExternalSchedulerSsot,
    invalidate,
    close,
  }
}
