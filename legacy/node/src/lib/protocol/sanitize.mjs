import { mayRepairAutoModeReminder, repairAutoModeReminders } from './auto-mode-reminder.mjs'
import { isEmptyEffortValue } from './log-fields.mjs'
import { defaultMaxTokensForModel } from './model-policy.mjs'

/**
 * Sanitize Anthropic Messages body for official API.
 *
 * Credential forwarding: drop client-private and leftover OpenAI
 * keys, pass through unknown official fields such as output_config.
 */
const DROP_TOP = new Set([
  'caller_cwd',
  'settings',
  'claude_settings',
  'env',
  'user',
  'user_id',
  'extra_body',
  'extra_headers',
  'extra',
  'n',
  'presence_penalty',
  'frequency_penalty',
  'logit_bias',
  'logprobs',
  'top_logprobs',
  'functions',
  'function_call',
  'response_format',
  'seed',
  'parallel_tool_calls',
  'reasoning_effort',
  'max_completion_tokens',
  'max_output_tokens',
  'store',
  'modalities',
  'audio',
  'prediction',
  'stream_options',
  'tool_resources',
  'instructions',
  'input',
  'truncation',
  'include',
  'previous_response_id',
  'reasoning',
  'prompt',
  'suffix',
  'best_of',
  'echo',
  'workspace',
  'rewrite',
  'frequencyPenalty',
  'presencePenalty',
  'logitBias',
  'functionCall',
  'responseFormat',
  'maxCompletionTokens',
  'parallelToolCalls',
  'toolResources',
  'streamOptions',
  'previousResponseId',
  'reasoningEffort',
  'session',
  'machine_id',
  'device_id',
  'account_uuid',
  'web_search',
])

/** Copy official Anthropic fields; drop client junk / OpenAI leftovers. */
export function copyOfficialAnthropicFields(body) {
  const out = {}
  for (const [k, v] of Object.entries(body || {})) {
    if (v === undefined) continue
    if (DROP_TOP.has(k)) continue
    out[k] = v
  }
  return out
}

/** OpenAI response_format / Responses text.format → Anthropic output_config. */
export function openaiResponseFormatToOutputConfig(responseFormat) {
  if (!responseFormat || typeof responseFormat !== 'object') return null
  const type = String(responseFormat.type || '').toLowerCase()
  if (type === 'json_schema') {
    const wrapper =
      responseFormat.json_schema && typeof responseFormat.json_schema === 'object'
        ? responseFormat.json_schema
        : responseFormat
    const schema = wrapper.schema || wrapper
    if (!schema || typeof schema !== 'object') return null
    const format = { type: 'json_schema', schema }
    if (wrapper.name) format.name = wrapper.name
    if (wrapper.description) format.description = wrapper.description
    return { format }
  }
  if (type === 'json_object') {
    return { format: { type: 'json_schema', schema: { type: 'object' } } }
  }
  return null
}

/** Promote leftover OpenAI structured-output fields before they are dropped. */
export function applyStructuredOutput(out, source = {}) {
  if (!out || typeof out !== 'object') return out
  const config = out.output_config && typeof out.output_config === 'object' ? out.output_config : source.output_config
  if (config?.format) {
    out.output_config = config
    return out
  }
  const mapped =
    openaiResponseFormatToOutputConfig(source.response_format) ||
    openaiResponseFormatToOutputConfig(source.text?.format)
  if (mapped || config) out.output_config = { ...config, ...mapped }
  return out
}

/** OpenAI / client leftovers Anthropic TextBlock rejects as Extra inputs. */
const DROP_CONTENT_KEYS = new Set(['annotations'])
const SMALL_TEXT_TURN_CHARS = 4096

export function isSmallTextTurn(body) {
  if (body?.messages?.length !== 1 || body.tools?.length) return false
  const message = body.messages[0]
  if (message?.role !== 'user') return false
  const content = message.content
  const text =
    typeof content === 'string'
      ? content
      : Array.isArray(content) && content.length === 1 && content[0]?.type === 'text'
        ? content[0].text
        : null
  return typeof text === 'string' && text.length <= SMALL_TEXT_TURN_CHARS
}

/** Drop content-block fields the public Messages schema rejects (annotations, …). */
export function stripIllegalContentFields(content) {
  if (!Array.isArray(content)) return content
  return content.map((block) => stripIllegalContentBlock(block))
}

function stripIllegalContentBlock(block) {
  if (!block || typeof block !== 'object') return block
  let next = block
  for (const key of DROP_CONTENT_KEYS) {
    if (!Object.prototype.hasOwnProperty.call(next, key)) continue
    const { [key]: _drop, ...rest } = next
    next = rest
  }
  if (next.type === 'tool_result' && Array.isArray(next.content)) {
    const nested = stripIllegalContentFields(next.content)
    if (nested !== next.content) next = { ...next, content: nested }
  }
  return next
}

export function stripIllegalBodyContentFields(body) {
  if (!body || typeof body !== 'object') return body
  if (Array.isArray(body.system)) body.system = stripIllegalContentFields(body.system)
  if (Array.isArray(body.messages)) {
    body.messages = body.messages.map((message) => {
      if (!message || !Array.isArray(message.content)) return message
      return { ...message, content: stripIllegalContentFields(message.content) }
    })
  }
  return body
}

/** Hang cache_control on a text block. Bare strings have nowhere to put it. */
export function promoteContentToBlocks(content) {
  if (content == null) return content
  if (typeof content === 'string') return content ? [{ type: 'text', text: content }] : []
  if (!Array.isArray(content)) return content
  return content.map((part) => (typeof part === 'string' ? { type: 'text', text: part } : part))
}

export function promoteSystemToBlocks(system) {
  if (system == null || system === '') return system
  if (typeof system === 'string') return [{ type: 'text', text: system }]
  if (!Array.isArray(system)) return [canonicalSystemBlock(system, 'system')]
  return system.map((block) => (typeof block === 'string' ? { type: 'text', text: block } : block))
}

function canonicalSystemBlock(block, param) {
  if (typeof block === 'string') return { type: 'text', text: block }
  if ((block?.type === 'text' || block?.type === undefined) && typeof block?.text === 'string') {
    return block.type === 'text' ? block : { ...block, type: 'text' }
  }
  const code = 'invalid_system_block'
  const message = `${param}: must be a text block with a string text field`
  throw Object.assign(new Error(message), {
    status: 400,
    code,
    body: { type: 'error', error: { type: 'invalid_request_error', code, param, message } },
  })
}

/**
 * OpenAI chat / completions / responses collapse to strings; Anthropic keeps
 * blocks. Kernel restamp and applyCacheBreakpoints only hang markers on blocks,
 * so every inbound protocol must leave this shape before persona / hop.
 */
export function canonicalizeClaudeMessagesShape(body, { preserveContentShape = false } = {}) {
  if (!body || typeof body !== 'object') return body
  const out = { ...body }
  if (preserveContentShape) {
    if (Array.isArray(out.messages)) {
      out.messages = out.messages.map((message) => {
        if (!message || message.role === 'system' || typeof message.content !== 'string') return message
        return { ...message, content: [{ type: 'text', text: message.content }] }
      })
    }
    return out
  }
  if (out.system != null) out.system = promoteSystemToBlocks(out.system)
  if (Array.isArray(out.messages)) {
    out.messages = out.messages.map((message) => {
      if (!message || typeof message !== 'object') return message
      return { ...message, content: promoteContentToBlocks(message.content) }
    })
  }
  return out
}

export function reusableContentBlock(block) {
  if (!block || typeof block !== 'object' || typeof block.type !== 'string' || !block.type) return false
  for (const key of DROP_CONTENT_KEYS) {
    if (Object.hasOwn(block, key)) return false
  }
  return (
    block.type !== 'text' ||
    (typeof block.text === 'string' && !!block.text.trim() && !mayRepairAutoModeReminder(block.text))
  )
}

function reusableContent(content) {
  for (const block of content) {
    if (!reusableContentBlock(block)) return false
    if (block.type === 'tool_result' && Array.isArray(block.content) && !reusableContent(block.content)) return false
  }
  return true
}

function hasEmptyEffortKey(config) {
  return (
    config != null &&
    typeof config === 'object' &&
    !Array.isArray(config) &&
    Object.prototype.hasOwnProperty.call(config, 'effort') &&
    isEmptyEffortValue(config.effort)
  )
}

function withoutEmptyEffort(config) {
  if (!hasEmptyEffortKey(config)) return { value: config, changed: false }
  const next = { ...config }
  delete next.effort
  return { value: Object.keys(next).length ? next : undefined, changed: true }
}

/**
 * Treat empty / null / whitespace-only effort as omitted across top-level
 * output_config, CRAG effort aliases, and per-message output_config so every
 * downstream hop fills the model default instead of forwarding an empty value.
 */
export function stripEmptyEffort(body) {
  if (!body || typeof body !== 'object') return body
  let out = body
  const ensureCopy = () => {
    if (out === body) out = { ...body }
    return out
  }
  const topConfig = withoutEmptyEffort(body.output_config)
  if (topConfig.changed) {
    const target = ensureCopy()
    if (topConfig.value === undefined) delete target.output_config
    else target.output_config = topConfig.value
  }
  if (Object.prototype.hasOwnProperty.call(body, 'effort') && isEmptyEffortValue(body.effort)) {
    delete ensureCopy().effort
  }
  const cragOptions = withoutEmptyEffort(body.crag_options)
  if (cragOptions.changed) {
    const target = ensureCopy()
    if (cragOptions.value === undefined) delete target.crag_options
    else target.crag_options = cragOptions.value
  }
  if (Array.isArray(body.messages)) {
    let messagesChanged = false
    const messages = body.messages.map((message) => {
      if (!message || typeof message !== 'object') return message
      const msgConfig = withoutEmptyEffort(message.output_config)
      if (!msgConfig.changed) return message
      messagesChanged = true
      const next = { ...message }
      if (msgConfig.value === undefined) delete next.output_config
      else next.output_config = msgConfig.value
      return next
    })
    if (messagesChanged) ensureCopy().messages = messages
  }
  return out
}

export function canReuseCanonicalHistory(messages) {
  if (!Array.isArray(messages) || !messages.length) return false
  let previousRole = 'assistant'
  for (const message of messages) {
    const role = message?.role
    if ((role !== 'user' && role !== 'assistant') || role === previousRole) return false
    if (hasEmptyEffortKey(message.output_config)) return false
    if (!Array.isArray(message.content) || !message.content.length || !reusableContent(message.content)) return false
    previousRole = role
  }
  return true
}

export function sanitizeAnthropicBody(
  body,
  { preserveContentShape = false, onSystemBlock, reuseCanonicalHistory = false, preserveConsecutiveUser = false } = {},
) {
  if (!body || typeof body !== 'object') return body

  let out = copyOfficialAnthropicFields(body)
  applyStructuredOutput(out, body)
  out = stripEmptyEffort(out)

  if (!preserveContentShape && out.system != null && typeof out.system !== 'string') {
    const list = Array.isArray(out.system)
    out.system = (list ? out.system : [out.system]).map((value, index) => {
      const source = canonicalSystemBlock(value, list ? `system[${index}]` : 'system')
      const block = { type: 'text', text: source.text }
      if (source.citations !== undefined) block.citations = source.citations
      if (source.cache_control) block.cache_control = source.cache_control
      onSystemBlock?.(block, index)
      return block
    })
  }

  const reuseHistory =
    !preserveContentShape &&
    (typeof reuseCanonicalHistory === 'function'
      ? reuseCanonicalHistory(out.messages)
      : reuseCanonicalHistory && canReuseCanonicalHistory(out.messages))
  if (reuseHistory) {
    if (Array.isArray(out.system)) out.system = stripIllegalContentFields(out.system)
  } else {
    if (reuseCanonicalHistory && Array.isArray(out.messages)) {
      out.messages = out.messages.map((message) => (message && typeof message === 'object' ? { ...message } : message))
    }
    normalizeAnthropicMessages(out, { preserveConsecutiveUser })
    stripIllegalBodyContentFields(out)
  }
  out = ensureCompactionContextManagement(out)

  if (Array.isArray(out.tools) && out.tools.length === 0) delete out.tools
  // Do not overwrite caller max_tokens (thinking budget). Only fill if missing.
  if (!out.max_tokens) out.max_tokens = defaultMaxTokensForModel(out.model)
  normalizeStop(out)
  const normalized = reuseHistory ? out : canonicalizeClaudeMessagesShape(out, { preserveContentShape })
  if (reuseHistory && out.system != null) out.system = promoteSystemToBlocks(out.system)
  // A nonempty source string becomes the first block; lifted history only appends.
  if (!preserveContentShape && onSystemBlock && typeof body.system === 'string') {
    onSystemBlock(normalized.system?.[0], 0)
  }
  return normalized
}

/**
 * Messages repair before the Anthropic hop:
 *   - leading system / developer turns (before the first user) lift into top-level system
 *   - mid-conversation role:system after a user turn is kept when the model/beta allow it
 *   - unknown roles (admin, tool, function, …) become user
 *   - empty content is dropped
 *   - empty system / developer turns with `output_config.effort` stay in place on
 *     models that accept per-message effort (Opus 5.5 / 5, Sonnet 5.5, Haiku 5.5,
 *     Fable 5.1, Mythos 5.1). Lifting that value to top-level `output_config.effort`
 *     rewrites the cached prefix. Historical and trailing controls both stay;
 *     top-level effort is unchanged. Other models still drop the empty turn and
 *     copy only a trailing effort to the top-level field so they do not 400.
 *   - empty `clear_at` / no-control system turns are still dropped
 *   - consecutive same-role turns are merged (Anthropic requires alternation),
 *     except turns that still carry per-turn controls
 *   - the first remaining turn must be user, except a leading effort-only system
 *     control which the per-message effort beta allows as the first entry
 *   - a system turn that cannot be kept still contributes its effort the same way
 */
export function normalizeAnthropicMessages(
  body,
  { keepMidConversationSystem = true, preserveConsecutiveUser = false } = {},
) {
  if (!body || !Array.isArray(body.messages)) return body
  repairAutoModeReminders(body)

  const keepMessageEffort = modelSupportsPerMessageEffort(body.model)
  const systemParts = []
  const mapped = []
  let seenUser = false
  let liftedContentEffort = null
  let trailingEmptyEffort = null
  for (const message of body.messages) {
    if (!message || typeof message !== 'object') continue
    const role = String(message.role || '')
      .trim()
      .toLowerCase()
    const effort = messageOutputConfigEffort(message)
    if (role === 'system' || role === 'developer') {
      if (anthropicContentIsEmpty(message.content)) {
        if (keepMessageEffort && effort) {
          trailingEmptyEffort = null
          mapped.push(keptAnthropicMessage(message, 'system'))
          continue
        }
        if (effort) trailingEmptyEffort = effort
        continue
      }
      if (!seenUser && keepMidConversationSystem) {
        const split = splitLeadingSystemProtocolMessage(message)
        if (split.hasProtocolBlocks) {
          if (split.textBlocks.length) {
            appendLiftedSystemMessage(systemParts, mapped, { ...message, content: split.textBlocks })
          }
          if (effort) {
            liftedContentEffort = null
            trailingEmptyEffort = null
          }
          mapped.push(keptAnthropicMessage({ ...message, content: split.remainingBlocks }, 'system'))
          continue
        }
        if (message.clear_at != null) {
          if (effort) {
            liftedContentEffort = null
            trailingEmptyEffort = null
          }
          mapped.push(keptAnthropicMessage(message, 'system'))
          continue
        }
      }
      if (!seenUser || !keepMidConversationSystem) {
        appendLiftedSystemMessage(systemParts, mapped, message)
        if (effort) liftedContentEffort = effort
        continue
      }
      if (effort) {
        liftedContentEffort = null
        trailingEmptyEffort = null
      }
      mapped.push(keptAnthropicMessage(message, 'system'))
      continue
    }
    if (anthropicContentIsEmpty(message.content) && !messageHasTurnControls(message)) continue
    const nextRole = role === 'assistant' ? 'assistant' : 'user'
    if (nextRole === 'user') seenUser = true
    if (!keepMessageEffort) trailingEmptyEffort = null
    mapped.push(keptAnthropicMessage(message, nextRole))
  }

  const merged = mergeConsecutiveAnthropicMessages(mapped, { preserveConsecutiveUser })
  if (merged.length && merged[0].role !== 'user' && !isLeadingSystemControl(merged[0])) {
    merged.unshift({ role: 'user', content: '.' })
  }

  body.messages = merged
  if (messagesContainCompactionBlock(body.messages) && !hasCompactionStrategyEdit(body.context_management)) {
    body.context_management = ensureCompactionContextManagement(body).context_management
  }
  repairAutoModeReminders(body)
  if (systemParts.length) body.system = appendSystemParts(body.system, systemParts)
  if (!keepMessageEffort && (trailingEmptyEffort || liftedContentEffort)) {
    applyLiftedEffort(body, trailingEmptyEffort || liftedContentEffort)
  }
  return body
}

/**
 * Haiku / hops without mid-conversation-system: lift leftover role=system into top-level system.
 * Effort-only empty system turns stay when the model accepts per-message effort.
 * Other models drop them; a trailing one's effort is copied to top-level
 * `output_config.effort`; historical markers are not.
 */
export function liftMidConversationSystemMessages(body) {
  if (!body || !Array.isArray(body.messages)) return body
  return normalizeAnthropicMessages({ ...body, messages: body.messages.slice() }, { keepMidConversationSystem: false })
}

/**
 * Append lifted instructions to local output arrays without flattening blocks.
 * A leading system keeps its cache controls. For instructions lifted from the
 * middle of a conversation, keep their controls at the preceding history
 * boundary: moving a 5m control into system can put it before a message's 1h
 * control and make an otherwise valid request fail. Dedicated text anchors
 * preserve every control without overwriting existing markers or attaching one
 * to thinking. Instruction text still belongs to system, and tool results stay
 * first in the following user message. Empty per-turn controls remain untouched.
 */
export function appendLiftedSystemMessage(systemParts, messages, message) {
  const content = message.content
  const parts = Array.isArray(content) ? content : [content]
  const blocks = parts.flatMap((part) => {
    if (typeof part === 'string') return part ? [{ type: 'text', text: part }] : []
    if (!part || typeof part !== 'object' || typeof part.text !== 'string' || !part.text) return []
    if (part.type != null && !['text', 'input_text', 'output_text'].includes(part.type)) return []
    return [stripIllegalContentBlock({ ...part, type: 'text' })]
  })
  const previousIndex = messages.findLastIndex((item) => item.role === 'user' || item.role === 'assistant')
  const anchors = []
  for (const block of blocks) {
    if (previousIndex < 0 || !block.cache_control) {
      systemParts.push(block)
      continue
    }
    const { cache_control, ...instruction } = block
    systemParts.push(instruction)
    anchors.push({ type: 'text', text: '\u200b', cache_control })
  }
  if (anchors.length) {
    const previous = messages[previousIndex]
    messages[previousIndex] = { ...previous, content: [...asContentBlocks(previous.content), ...anchors] }
  }
}

function keptAnthropicMessage(message, role) {
  const next = { ...message, role }
  if (anthropicContentIsEmpty(next.content)) next.content = []
  return next
}

function messageOutputConfigEffort(message) {
  const effort = message?.output_config?.effort
  return typeof effort === 'string' && effort.trim() ? effort : null
}

const SYSTEM_PROTOCOL_CONTROL_BLOCK_TYPES = new Set(['tool_addition', 'tool_removal', 'tool_reference'])

function isSystemProtocolControlBlock(block) {
  return Boolean(block && typeof block === 'object' && SYSTEM_PROTOCOL_CONTROL_BLOCK_TYPES.has(block.type))
}

function isLiftableSystemTextBlock(part) {
  if (typeof part === 'string') return true
  if (!part || typeof part !== 'object') return false
  return (
    typeof part.text === 'string' && (part.type == null || ['text', 'input_text', 'output_text'].includes(part.type))
  )
}

function splitLeadingSystemProtocolMessage(message) {
  const content = message?.content
  if (!Array.isArray(content)) {
    return { hasProtocolBlocks: false, textBlocks: [], remainingBlocks: [] }
  }
  const textBlocks = []
  const remainingBlocks = []
  let hasProtocolBlocks = false
  for (const part of content) {
    if (part == null) continue
    if (isLiftableSystemTextBlock(part)) {
      textBlocks.push(part)
    } else {
      if (isSystemProtocolControlBlock(part)) hasProtocolBlocks = true
      remainingBlocks.push(part)
    }
  }
  return { hasProtocolBlocks, textBlocks, remainingBlocks }
}

function isEmptyEffortControl(message) {
  const role = String(message?.role || '')
    .trim()
    .toLowerCase()
  return (
    (role === 'system' || role === 'developer') &&
    anthropicContentIsEmpty(message?.content) &&
    !!messageOutputConfigEffort(message)
  )
}

function isLeadingSystemControl(message) {
  if (isEmptyEffortControl(message)) return true
  const role = String(message?.role || '')
    .trim()
    .toLowerCase()
  if (role !== 'system' && role !== 'developer') return false
  if (message?.clear_at != null && !anthropicContentIsEmpty(message?.content)) return true
  return Array.isArray(message?.content) && message.content.some(isSystemProtocolControlBlock)
}

/**
 * Claude API / Google Cloud per-message effort (beta mid-conversation-output-config-2026-07-01):
 * Fable 5.1, Mythos 5.1, Opus 5.5, Opus 5, Sonnet 5.5, Haiku 5.5.
 * Fable 5 and other models 400 if an empty system `output_config` is forwarded.
 */
function modelSupportsPerMessageEffort(modelId = '') {
  const id = String(modelId || '')
    .trim()
    .toLowerCase()
    .replace(/\[1m\]$/i, '')
  return /^claude-(?:(?:fable|mythos)-5[-.](?:1|2)|opus-5(?:[-.]5)?|(?:sonnet|haiku)-5[-.]5)(?:-|$)/.test(id)
}

function applyLiftedEffort(body, effort) {
  if (body.output_config && typeof body.output_config === 'object') {
    body.output_config = { ...body.output_config, effort }
    return
  }
  body.output_config = { effort }
}

/**
 * Drop content-less system / developer turns that survived an earlier pass.
 * Effort-only empty turns stay on models that accept per-message effort.
 * Other models keep the trailing-effort lift: a later user/assistant turn
 * discards the marker; a trailing one replaces top-level effort.
 */
export function dropEmptySystemControlTurns(body) {
  if (!body || !Array.isArray(body.messages)) return body
  const keepMessageEffort = modelSupportsPerMessageEffort(body.model)
  const messages = []
  let effort = null
  let changed = false
  for (const message of body.messages) {
    if (!message || typeof message !== 'object') {
      messages.push(message)
      continue
    }
    const role = String(message.role || '')
      .trim()
      .toLowerCase()
    if ((role === 'system' || role === 'developer') && anthropicContentIsEmpty(message.content)) {
      if (keepMessageEffort && messageOutputConfigEffort(message)) {
        effort = null
        messages.push(keptAnthropicMessage(message, 'system'))
        continue
      }
      changed = true
      const next = messageOutputConfigEffort(message)
      if (next) effort = next
      continue
    }
    if (role === 'user' || role === 'assistant') effort = null
    else if (messageOutputConfigEffort(message)) effort = null
    messages.push(message)
  }
  if (!changed) return body
  const out = { ...body, messages: mergeConsecutiveAnthropicMessages(messages) }
  if (!keepMessageEffort && effort) applyLiftedEffort(out, effort)
  return out
}

export const DEFAULT_COMPACTION_EDIT = Object.freeze({ type: 'compact_20260112' })

export function messagesContainCompactionBlock(messages) {
  if (!Array.isArray(messages)) return false
  for (const message of messages) {
    if (!Array.isArray(message?.content)) continue
    for (const block of message.content) {
      if (block && typeof block === 'object' && block.type === 'compaction') return true
    }
  }
  return false
}

export function hasCompactionStrategyEdit(contextManagement) {
  if (!contextManagement || typeof contextManagement !== 'object' || Array.isArray(contextManagement)) return false
  if (!Array.isArray(contextManagement.edits)) return false
  return contextManagement.edits.some(
    (edit) => edit && typeof edit === 'object' && typeof edit.type === 'string' && edit.type.startsWith('compact_'),
  )
}

/**
 * Anthropic rejects any request whose `messages[]` carry a `compaction` block
 * unless `context_management.edits` includes a matching `compact_*` strategy
 * (e.g. after prepending a synthetic `user` turn before a leading compacted
 * `assistant` turn). Preserves any existing `compact_*` strategy verbatim.
 */
export function ensureCompactionContextManagement(body) {
  if (!body || typeof body !== 'object') return body
  if (!messagesContainCompactionBlock(body.messages)) return body
  if (hasCompactionStrategyEdit(body.context_management)) return body
  const base =
    body.context_management && typeof body.context_management === 'object' && !Array.isArray(body.context_management)
      ? body.context_management
      : {}
  const existingEdits = Array.isArray(base.edits) ? base.edits : []
  return {
    ...body,
    context_management: {
      ...base,
      edits: [...existingEdits, { ...DEFAULT_COMPACTION_EDIT }],
    },
  }
}

/** `output_config` / `clear_at` are per-turn controls, not content. */
export function messageHasTurnControls(message) {
  if (!message || typeof message !== 'object') return false
  if (message.clear_at != null) return true
  return message.output_config != null && typeof message.output_config === 'object'
}

export function anthropicContentIsEmpty(content) {
  if (content == null) return true
  if (typeof content === 'string') return !content.trim()
  if (!Array.isArray(content)) return false
  if (!content.length) return true
  return content.every((block) => {
    if (typeof block === 'string') return !block.trim()
    if (!block || typeof block !== 'object') return true
    if (block.type === 'text' || block.type == null) return !String(block.text || '').trim()
    return false
  })
}

export function mergeConsecutiveAnthropicMessages(
  messages,
  { preserveConsecutiveUser = false, preserveConsecutiveSystem = false } = {},
) {
  const out = []
  for (const message of messages) {
    const last = out[out.length - 1]
    if (
      !last ||
      last.role !== message.role ||
      (preserveConsecutiveUser && message.role === 'user') ||
      (preserveConsecutiveSystem && (message.role === 'system' || message.role === 'developer')) ||
      messageHasTurnControls(last) ||
      messageHasTurnControls(message)
    ) {
      out.push({ ...message })
      continue
    }
    last.content = mergeAnthropicContent(last.content, message.content)
  }
  return out
}

function isDirectiveOnlySystemTurn(message) {
  if (!message || typeof message !== 'object') return false
  if (message.role !== 'system' && message.role !== 'developer') return false
  if (!anthropicContentIsEmpty(message.content) || message.clear_at != null) return false
  return (
    message.output_config != null &&
    typeof message.output_config === 'object' &&
    Object.keys(message.output_config).length > 0
  )
}

function isAssistantEndingInServerToolResult(message) {
  if (!message || typeof message !== 'object' || message.role !== 'assistant') return false
  if (!Array.isArray(message.content) || message.content.length === 0) return false
  const lastType = message.content[message.content.length - 1]?.type
  return typeof lastType === 'string' && lastType !== 'tool_result' && lastType.endsWith('_tool_result')
}

function mergeTwoNonDirectiveSystemTurns(left, right) {
  const merged = {
    ...left,
    role: 'system',
    content: mergeAnthropicContent(left.content, right.content),
  }
  if (left.clear_at != null || right.clear_at != null) {
    merged.clear_at =
      left.clear_at != null && right.clear_at != null
        ? Math.max(Number(left.clear_at), Number(right.clear_at))
        : (right.clear_at ?? left.clear_at)
  }
  const leftCfg = left.output_config && typeof left.output_config === 'object' ? left.output_config : null
  const rightCfg = right.output_config && typeof right.output_config === 'object' ? right.output_config : null
  if (leftCfg || rightCfg) {
    merged.output_config = { ...(leftCfg || {}), ...(rightCfg || {}) }
  }
  return merged
}

function pushOrMergeNonDirectiveSystemTurn(target, sysMsg) {
  const trailingDirectives = []
  while (target.length > 0 && isDirectiveOnlySystemTurn(target[target.length - 1])) {
    trailingDirectives.unshift(target.pop())
  }
  const prev = target[target.length - 1]
  if (prev && (prev.role === 'system' || prev.role === 'developer') && !isDirectiveOnlySystemTurn(prev)) {
    target[target.length - 1] = mergeTwoNonDirectiveSystemTurns(prev, sysMsg)
  } else {
    target.push({ ...sysMsg, role: 'system' })
  }
  for (const directive of trailingDirectives) target.push(directive)
}

/**
 * Dropping an empty thinking-only assistant turn after a mid-conversation
 * `role: "system"` turn (such as `# Environment`) would otherwise leave
 * `user -> system -> user`, which Anthropic rejects because non-directive
 * `role: "system"` must precede `assistant` or end `messages[]` (#3231).
 * Defer stranded non-directive system turns past the following user cluster
 * before merging adjacent same-role messages.
 */
export function reanchorStrandedSystemTurns(messages, options = {}) {
  if (!Array.isArray(messages) || messages.length === 0) return []
  if (!messages.some((m) => m?.role === 'system' || m?.role === 'developer')) {
    return mergeConsecutiveAnthropicMessages(messages, options)
  }
  const nextConversationRole = (fromIndex) => {
    for (let j = fromIndex; j < messages.length; j++) {
      const role = messages[j]?.role
      if (role === 'user' || role === 'assistant') return role
    }
    return null
  }
  const hasLaterUserTurn = (fromIndex) => {
    for (let j = fromIndex; j < messages.length; j++) {
      if (messages[j]?.role === 'user') return true
    }
    return false
  }
  const lastNonDirectiveTurn = (list) => {
    for (let j = list.length - 1; j >= 0; j--) {
      if (!isDirectiveOnlySystemTurn(list[j])) return list[j]
    }
    return null
  }

  const reanchored = []
  const deferredSystems = []
  for (let i = 0; i < messages.length; i++) {
    const msg = messages[i]
    if (isDirectiveOnlySystemTurn(msg)) {
      reanchored.push(msg)
      continue
    }
    if (msg?.role === 'system' || msg?.role === 'developer') {
      const anchor = lastNonDirectiveTurn(reanchored)
      const validPrev =
        anchor != null &&
        (anchor.role === 'user' ||
          anchor.role === 'system' ||
          anchor.role === 'developer' ||
          isAssistantEndingInServerToolResult(anchor))
      const nextRole = nextConversationRole(i + 1)
      const validNext = nextRole === null || nextRole === 'assistant'
      if ((!validPrev || !validNext) && hasLaterUserTurn(i + 1)) {
        deferredSystems.push(msg)
      } else {
        while (deferredSystems.length > 0) {
          pushOrMergeNonDirectiveSystemTurn(reanchored, deferredSystems.shift())
        }
        pushOrMergeNonDirectiveSystemTurn(reanchored, msg)
      }
      continue
    }
    if (msg?.role === 'user') {
      reanchored.push(msg)
      const nextRole = nextConversationRole(i + 1)
      if (deferredSystems.length > 0 && (nextRole === null || nextRole === 'assistant')) {
        while (deferredSystems.length > 0) {
          pushOrMergeNonDirectiveSystemTurn(reanchored, deferredSystems.shift())
        }
      }
      continue
    }
    reanchored.push(msg)
  }
  while (deferredSystems.length > 0) {
    pushOrMergeNonDirectiveSystemTurn(reanchored, deferredSystems.shift())
  }
  return mergeConsecutiveAnthropicMessages(reanchored, options)
}

function mergeAnthropicContent(left, right) {
  if (typeof left === 'string' && typeof right === 'string') return `${left}\n${right}`
  return [...asContentBlocks(left), ...asContentBlocks(right)]
}

function asContentBlocks(content) {
  if (content == null) return []
  if (typeof content === 'string') return content ? [{ type: 'text', text: content }] : []
  return Array.isArray(content) ? content : []
}

function appendSystemParts(existing, parts) {
  if (!parts.length) return existing
  if (existing == null || existing === '') return parts
  return [...promoteSystemToBlocks(existing), ...parts]
}

function normalizeStop(out) {
  if (out.stop_sequences) {
    delete out.stop
    return
  }
  if (out.stop == null) return
  out.stop_sequences = Array.isArray(out.stop) ? out.stop : [out.stop]
  delete out.stop
}
