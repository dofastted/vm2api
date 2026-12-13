/**
 * Convert OpenAI Chat/Completions (and optional Anthropic) bodies to Codex Responses.
 * Native openai.responses bodies pass through after identity strip.
 * Request/usage shapes follow codex-proxy-rs (system→developer, extract_usage).
 */
import { extractOpenaiUsage, openaiAnthropicUsageFromExtract, openaiChatUsageFromExtract } from './openai-usage.mjs'
import { resolveGptFastAlias } from './gpt-model-policy.mjs'
import { buildAnthropicSseError } from './stream-truncation.mjs'
import { claudeStopReasonToOpenAIFinish } from './convert.mjs'
import { firstNonEmptyEffort } from './log-fields.mjs'

const IDENTITY_KEYS = [
  'base_url',
  'custom_base_url',
  'endpoint',
  'hostname',
  'api_key',
  'authorization',
  'client_metadata',
]

export function stripCodexIdentity(body = {}) {
  if (!body || typeof body !== 'object') return {}
  const next = { ...body }
  for (const key of IDENTITY_KEYS) delete next[key]
  if (next.metadata && typeof next.metadata === 'object') {
    const metadata = { ...next.metadata }
    delete metadata.user_id
    delete metadata.device_id
    delete metadata.installation_id
    next.metadata = metadata
  }
  return next
}

function normalizeFastAliasBody(body = {}) {
  if (!body || typeof body !== 'object') return { ok: true, body }
  const fast = resolveGptFastAlias(body.model)
  if (fast.kind === 'unavailable') {
    return { ok: false, code: fast.reason === 'base_disabled' ? 'model_disabled' : 'model_fast_unavailable' }
  }
  if (fast.kind !== 'fast') return { ok: true, body }
  const model = String(body.model || '').trim()
  const parts = model.split('/').filter(Boolean)
  if (parts.length) parts[parts.length - 1] = fast.base
  return { ok: true, body: { ...body, model: parts.join('/'), service_tier: fast.service_tier } }
}

function textParts(content) {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return content?.text || ''
  return content
    .map((part) => {
      if (typeof part === 'string') return part
      if (part?.type === 'text' || part?.type === 'input_text' || part?.type === 'output_text') return part.text || ''
      return ''
    })
    .filter(Boolean)
    .join('\n')
}

function imageUrlOf(part) {
  if (typeof part?.image_url === 'string') return part.image_url
  if (typeof part?.image_url?.url === 'string') return part.image_url.url
  if (typeof part?.url === 'string') return part.url
  const source = part?.source
  if (source && typeof source === 'object') {
    if (source.type === 'base64' && typeof source.data === 'string' && typeof source.media_type === 'string') {
      return `data:${source.media_type};base64,${source.data}`
    }
    if (source.type === 'url' && typeof source.url === 'string') return source.url
  }
  return ''
}

/** Responses accepts inline audio as `input_audio` with base64 `data` + `wav`/`mp3` `format`. */
export const CODEX_AUDIO_FORMATS = Object.freeze(['wav', 'mp3'])

/**
 * Chat `input_audio` → Responses `input_audio`. Chat carries `{ data, format }`;
 * some clients send a `data:audio/wav;base64,…` URL, whose MIME names the format.
 */
function audioPartOf(part) {
  const audio = part?.input_audio && typeof part.input_audio === 'object' ? part.input_audio : part
  const raw = typeof audio?.data === 'string' ? audio.data.trim() : ''
  if (!raw) return null
  let data = raw
  let format = typeof audio?.format === 'string' ? audio.format.trim().toLowerCase() : ''
  const dataUrl = /^data:audio\/([a-z0-9.+-]+);base64,(.*)$/is.exec(raw)
  if (dataUrl) {
    if (!format) format = dataUrl[1].toLowerCase()
    data = dataUrl[2].trim()
  }
  if (format.startsWith('audio/')) format = format.slice('audio/'.length)
  if (format === 'mpeg' || format === 'mpga') format = 'mp3'
  if (format === 'x-wav' || format === 'wave') format = 'wav'
  if (!data) return null
  return { type: 'input_audio', input_audio: { data, format: format || 'wav' } }
}

function userContentParts(content) {
  if (typeof content === 'string') return content ? [{ type: 'input_text', text: content }] : []
  if (!Array.isArray(content)) {
    const text = content?.text || ''
    return text ? [{ type: 'input_text', text }] : []
  }
  const parts = []
  for (const part of content) {
    if (typeof part === 'string') {
      if (part) parts.push({ type: 'input_text', text: part })
      continue
    }
    if (!part || typeof part !== 'object') continue
    if (part.type === 'image_url' || part.type === 'image' || part.type === 'input_image') {
      const url = imageUrlOf(part)
      if (url) parts.push({ type: 'input_image', image_url: url })
      continue
    }
    if (part.type === 'input_audio' || part.type === 'audio') {
      // Keep the audio in conversation order; validation happens in `codexAudioRejection`.
      const audio = audioPartOf(part)
      if (audio) parts.push(audio)
      continue
    }
    const text = part.text || ''
    if (text) parts.push({ type: 'input_text', text })
  }
  return parts
}

/**
 * Audio that cannot be forwarded must fail loudly instead of being dropped.
 * Returns the rejection code for the first offending inbound Chat audio part, or ''.
 */
export function codexAudioRejection(body = {}) {
  const messages = Array.isArray(body?.messages) ? body.messages : []
  for (const message of messages) {
    if (!Array.isArray(message?.content)) continue
    for (const part of message.content) {
      if (!part || typeof part !== 'object') continue
      if (part.type !== 'input_audio' && part.type !== 'audio') continue
      const audio = audioPartOf(part)
      if (!audio) return 'invalid_audio_input'
      if (!CODEX_AUDIO_FORMATS.includes(audio.input_audio.format)) return 'unsupported_audio_format'
    }
  }
  return ''
}

function toolArguments(call) {
  const raw = call?.function?.arguments ?? call?.arguments ?? '{}'
  return typeof raw === 'string' ? raw : JSON.stringify(raw ?? {})
}

/**
 * Chat message → Responses items. Tool-only assistant turns stay function_call items, not empty text.
 *
 * Two consumers: the Codex path (`chatToCodexResponses` below) and the
 * api-endpoints path (`claudeToOpenAIResponsesRequest` in ../pool/api-openai.mjs,
 * which reaches here after claude→chat normalization). Changes to the
 * `call_id` fallbacks or the empty-content drop affect both.
 */
export function chatMessageToItems(message) {
  if (!message || typeof message !== 'object') return []
  if (message.role === 'tool') {
    const output = typeof message.content === 'string' ? message.content : textParts(message.content)
    return [
      {
        type: 'function_call_output',
        call_id: message.tool_call_id || message.id || 'call_unknown',
        output: output || '',
      },
    ]
  }
  if (message.role === 'assistant') {
    const items = []
    const text = textParts(message.content)
    if (text) {
      items.push({
        type: 'message',
        role: 'assistant',
        content: [{ type: 'output_text', text }],
      })
    }
    for (const call of message.tool_calls || []) {
      const name = call?.function?.name || call?.name
      if (!name) continue
      items.push({
        type: 'function_call',
        call_id: call.id || call.call_id || `call_${name}`,
        name,
        arguments: toolArguments(call),
      })
    }
    return items
  }
  const role = message.role === 'system' || message.role === 'developer' ? 'developer' : 'user'
  const parts = userContentParts(message.content)
  if (!parts.length) return []
  return [{ type: 'message', role, content: parts }]
}

const RESPONSES_CHOICE_MODES = new Set(['none', 'auto', 'required'])

/** Responses requires tool_choice.name at the top level. Chat nests it under function.name. */
export function responsesToolChoice(choice) {
  if (choice == null || choice === false || choice === '') return undefined
  if (typeof choice === 'string') {
    const mode = choice.trim().toLowerCase()
    if (mode === 'any') return 'required'
    if (RESPONSES_CHOICE_MODES.has(mode)) return mode
    return undefined
  }
  if (typeof choice !== 'object' || Array.isArray(choice)) return undefined

  const type = String(choice.type || '').toLowerCase()
  const name = String(choice.name || choice.function?.name || '').trim()

  if (type === 'none' || type === 'auto' || type === 'required') return type
  if (type === 'any') return 'required'

  if (type === 'allowed_tools') {
    const tools = (Array.isArray(choice.tools) ? choice.tools : [])
      .map((tool) => {
        if (!tool || typeof tool !== 'object') return null
        const toolName = String(tool.name || tool.function?.name || '').trim()
        if (tool.type === 'function' || tool.function) {
          return toolName
            ? { type: 'function', name: toolName, ...(tool.namespace ? { namespace: tool.namespace } : {}) }
            : null
        }
        return tool
      })
      .filter(Boolean)
    const mode = String(choice.mode || 'auto').toLowerCase() === 'required' ? 'required' : 'auto'
    return tools.length ? { type: 'allowed_tools', mode, tools } : mode
  }

  if (type === 'function' || type === 'tool' || type === 'custom') {
    if (!name) return type === 'custom' ? undefined : 'required'
    return {
      type: type === 'tool' ? 'function' : type,
      name,
      ...(choice.namespace ? { namespace: choice.namespace } : {}),
    }
  }

  if (type === 'mcp') {
    if (!choice.server_label) return name ? { type: 'function', name } : undefined
    const out = { type: 'mcp', server_label: choice.server_label }
    if (name) out.name = name
    return out
  }

  if (name && !choice.name) return { type: type || 'function', name }
  return choice
}

function toolsToCodex(tools) {
  if (!Array.isArray(tools) || !tools.length) return undefined
  return tools.map((tool) => {
    if (tool?.type === 'function' && tool.function) {
      return {
        type: 'function',
        name: tool.function.name,
        description: tool.function.description || '',
        parameters: tool.function.parameters || { type: 'object', properties: {} },
        ...(typeof tool.function.strict === 'boolean' && { strict: tool.function.strict }),
      }
    }
    if (tool?.name) {
      return {
        type: 'function',
        name: tool.name,
        description: tool.description || '',
        parameters: tool.input_schema || tool.parameters || { type: 'object', properties: {} },
        ...(typeof tool.strict === 'boolean' && { strict: tool.strict }),
      }
    }
    return tool
  })
}

export function codexCompatibleFunctionTools(tools) {
  if (!Array.isArray(tools)) return null
  let changed = false
  const compatible = tools.map((tool) => {
    if (tool?.type !== 'function' || tool.strict !== undefined) return tool
    const { function: nested, ...flat } = tool
    const definition = nested || tool
    if (definition.strict !== undefined || typeof definition.name !== 'string' || !definition.parameters) return tool
    changed = true
    // Codex honors strict only on the flat Responses function definition.
    return { ...flat, ...nested, type: 'function', strict: false }
  })
  return changed ? compatible : null
}

export function chatToCodexResponses(body = {}) {
  const messages = Array.isArray(body.messages) ? body.messages : []
  const input = messages.flatMap(chatMessageToItems)
  const out = {
    model: body.model,
    input,
    stream: body.stream !== false,
    store: false,
  }
  const tools = toolsToCodex(body.tools)
  if (tools) out.tools = tools
  const choice = responsesToolChoice(body.tool_choice)
  if (choice) out.tool_choice = choice
  if (body.reasoning) out.reasoning = body.reasoning
  if (body.reasoning_effort) out.reasoning_effort = body.reasoning_effort
  if (body.max_tokens || body.max_completion_tokens) {
    out.max_output_tokens = body.max_tokens || body.max_completion_tokens
  }
  if (body.prompt_cache_key) out.prompt_cache_key = body.prompt_cache_key
  if (body.service_tier != null) out.service_tier = body.service_tier
  return out
}

export function completionsToCodexResponses(body = {}) {
  const prompt = Array.isArray(body.prompt) ? body.prompt.join('\n') : String(body.prompt || '')
  const out = {
    model: body.model,
    input: codexTextInput(prompt),
    stream: body.stream !== false,
    store: false,
  }
  if (body.reasoning) out.reasoning = body.reasoning
  if (body.reasoning_effort) out.reasoning_effort = body.reasoning_effort
  if (body.prompt_cache_key) out.prompt_cache_key = body.prompt_cache_key
  if (body.service_tier != null) out.service_tier = body.service_tier
  return out
}

/** Official Codex Responses user turn. ChatGPT Codex rejects string `input`. */
export function codexTextInput(text) {
  return [
    {
      type: 'message',
      role: 'user',
      content: [{ type: 'input_text', text: String(text || '') }],
    },
  ]
}

export const CODEX_REASONING_EFFORTS = Object.freeze(['none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'])
export const DEFAULT_CODEX_REASONING_EFFORT = 'medium'

export function normalizeCodexReasoningEffort(raw) {
  const effort = String(raw || '')
    .trim()
    .toLowerCase()
  if (!effort || effort === 'none' || effort === 'off') return ''
  if (CODEX_REASONING_EFFORTS.includes(effort)) return effort
  return DEFAULT_CODEX_REASONING_EFFORT
}

/**
 * Official Codex sends the persistent tier as `reasoning.effort: "disabled"`.
 * It is a wire level, not an omission: unlike `none` / `off` the field stays on
 * the request, so native Responses must pass it through instead of clamping it
 * to the default. Only the native dialect qualifies; converted dialects have no
 * persistent tier to preserve.
 */
export const CODEX_PERSISTENT_REASONING_EFFORT = 'disabled'

export function isCodexPersistentEffort(raw) {
  return typeof raw === 'string' && raw.trim().toLowerCase() === CODEX_PERSISTENT_REASONING_EFFORT
}

function stripUnsupportedCodexFields(body = {}, nativeResponses = false) {
  const next = { ...body }
  // Official Codex wire uses `priority`. Public API alias `fast` is rejected upstream.
  if (typeof next.service_tier === 'string' && next.service_tier.trim().toLowerCase() === 'fast') {
    next.service_tier = 'priority'
  }
  delete next.max_output_tokens
  delete next.max_completion_tokens
  delete next.max_tokens
  delete next.temperature
  delete next.prompt_cache_retention
  // Only `reasoning.effort` carries the persistent tier, matching the Rust Responses parser.
  const effort =
    nativeResponses && isCodexPersistentEffort(next.reasoning?.effort)
      ? CODEX_PERSISTENT_REASONING_EFFORT
      : normalizeCodexReasoningEffort(firstNonEmptyEffort(next.reasoning?.effort, next.reasoning_effort))
  delete next.reasoning_effort
  if (effort) {
    next.reasoning = {
      ...(next.reasoning && typeof next.reasoning === 'object' ? next.reasoning : {}),
      effort,
    }
  } else {
    delete next.reasoning
  }
  if (next.tool_choice != null) {
    const choice = responsesToolChoice(next.tool_choice)
    if (choice) next.tool_choice = choice
    else delete next.tool_choice
  }
  if (Array.isArray(next.input)) {
    next.input = next.input.map((item) => {
      if (item && typeof item === 'object' && item.type === 'message' && item.role === 'system') {
        return { ...item, role: 'developer' }
      }
      return item
    })
  }
  return next
}

export function normalizeCodexResponsesInput(body = {}) {
  const next = { ...body }
  if (typeof next.input === 'string') next.input = codexTextInput(next.input)
  else if (!Array.isArray(next.input) && Array.isArray(next.messages)) {
    return stripUnsupportedCodexFields(chatToCodexResponses(next))
  }
  return stripUnsupportedCodexFields(next, true)
}

function anthropicMessageToChat(message) {
  if (!Array.isArray(message?.content)) return [message]
  const messages = []
  let content = []
  // Flush at each tool boundary so mixed text and parallel tool results keep their order.
  const flush = () => {
    if (content.length) messages.push({ ...message, content })
    content = []
  }
  for (const block of message.content) {
    if (message.role === 'assistant' && block?.type === 'tool_use') {
      flush()
      messages.push({
        role: 'assistant',
        tool_calls: [
          {
            id: block.id,
            type: 'function',
            function: { name: block.name, arguments: JSON.stringify(block.input ?? {}) },
          },
        ],
      })
      continue
    }
    if (message.role === 'user' && block?.type === 'tool_result') {
      flush()
      messages.push({ role: 'tool', tool_call_id: block.tool_use_id, content: block.content })
      continue
    }
    content.push(block)
  }
  flush()
  return messages
}

export function anthropicToCodexResponses(body = {}) {
  const messages = Array.isArray(body.messages) ? body.messages.flatMap(anthropicMessageToChat) : []
  const system = body.system == null || body.system === '' ? [] : [{ role: 'system', content: body.system }]
  return chatToCodexResponses({
    model: body.model,
    messages: [...system, ...messages],
    tools: body.tools,
    tool_choice: body.tool_choice,
    stream: body.stream,
    max_tokens: body.max_tokens,
  })
}

export function toCodexResponses(protocol, body, convert = {}) {
  const stripped = stripCodexIdentity(body)
  const fast = normalizeFastAliasBody(stripped)
  if (!fast.ok) return fast
  const normalized = fast.body
  if (protocol === 'openai.responses') {
    return {
      ok: true,
      body: normalizeCodexResponsesInput(normalized),
      converted: typeof normalized.input === 'string',
    }
  }
  if (protocol === 'openai.chat' && convert.chat_to_codex !== false) {
    // Unforwardable audio is a locatable 400, never a silently truncated 200.
    const audioReject = codexAudioRejection(normalized)
    if (audioReject) {
      return {
        ok: false,
        code: audioReject,
        message:
          audioReject === 'unsupported_audio_format'
            ? `input_audio.format must be one of ${CODEX_AUDIO_FORMATS.join(', ')}`
            : 'input_audio requires base64 data',
      }
    }
    return { ok: true, body: stripUnsupportedCodexFields(chatToCodexResponses(normalized)), converted: true }
  }
  if (protocol === 'openai.completions' && convert.completions_to_codex !== false) {
    return { ok: true, body: stripUnsupportedCodexFields(completionsToCodexResponses(normalized)), converted: true }
  }
  if (protocol === 'anthropic.messages' && convert.anthropic_to_codex === true) {
    return { ok: true, body: stripUnsupportedCodexFields(anthropicToCodexResponses(normalized)), converted: true }
  }
  return { ok: false, code: 'protocol_not_allowed' }
}

export function createChatSseState(id = 'codex') {
  return { id, seq: 0, tools: new Map(), sawTool: false, finished: false }
}

function chatChunk(id, delta, finish, extra = {}) {
  return `data: ${JSON.stringify({
    id,
    object: 'chat.completion.chunk',
    choices: [{ index: 0, delta, finish_reason: finish ?? null }],
    ...extra,
  })}\n\n`
}

function bindTool(state, keys, fields = {}) {
  const names = keys.filter((key) => key != null && key !== '').map(String)
  const existing = names.map((key) => state.tools.get(key)).find(Boolean)
  const slot = existing || { index: state.seq++, id: '', name: '', header: false, args: '' }
  if (fields.id) slot.id = fields.id
  if (fields.name) slot.name = fields.name
  for (const key of names) state.tools.set(key, slot)
  state.sawTool = true
  return slot
}

function toolHeaderDelta(slot) {
  if (slot.header) return null
  slot.header = true
  return {
    index: slot.index,
    id: slot.id,
    type: 'function',
    function: { name: slot.name, arguments: '' },
  }
}

function toolDoneDeltas(slot, full) {
  const calls = []
  const header = toolHeaderDelta(slot)
  if (header) calls.push(header)
  if (typeof full !== 'string' || full === slot.args) return calls
  if (!full.startsWith(slot.args)) {
    const error = new Error('Upstream tool arguments disagree with the streamed prefix')
    error.code = 'tool_arguments_mismatch'
    throw error
  }
  const piece = full.slice(slot.args.length)
  slot.args = full
  if (piece) calls.push({ index: slot.index, function: { arguments: piece } })
  return calls
}

function incompleteStopReason(response) {
  if (response?.status !== 'incomplete') return null
  const reason = response.incomplete_details?.reason
  if (reason === 'max_output_tokens') return 'max_tokens'
  if (reason === 'content_filter') return 'refusal'
  return null
}

function responsesSseError(event) {
  if (event.type !== 'response.failed' && event.type !== 'error') return null
  return (
    event.error || event.response?.error || { type: 'upstream_error', message: 'Upstream returned a Responses error' }
  )
}

export function responsesSseToChatChunk(line, id = 'codex', state = null) {
  const session = state || createChatSseState(id)
  if (session.finished) return null
  const parsed = parseSseData(line)
  if (parsed.skip) return null
  if (parsed.done) {
    session.finished = true
    return 'data: [DONE]\n\n'
  }
  const event = parsed.event || {}
  const type = event.type || ''
  const error = responsesSseError(event)
  if (error) {
    session.finished = true
    return `data: ${JSON.stringify({ error })}\n\ndata: [DONE]\n\n`
  }
  if (
    (type === 'response.output_item.added' || type === 'response.output_item.done') &&
    (event.item?.type === 'function_call' || event.item?.type === 'custom_tool_call')
  ) {
    const item = event.item
    const slot = bindTool(session, [event.output_index, event.item_id, item.call_id, item.id], {
      id: item.call_id || item.id,
      name: item.name,
    })
    const calls = toolDoneDeltas(slot, item.arguments ?? item.input)
    return calls.length ? chatChunk(session.id, { tool_calls: calls }) : null
  }
  if (type === 'response.function_call_arguments.delta' || type === 'response.custom_tool_call_input.delta') {
    const slot = bindTool(session, [event.output_index, event.item_id])
    const calls = []
    const header = toolHeaderDelta(slot)
    if (header) calls.push(header)
    if (typeof event.delta === 'string' && event.delta) {
      slot.args += event.delta
      calls.push({ index: slot.index, function: { arguments: event.delta } })
    }
    return calls.length ? chatChunk(session.id, { tool_calls: calls }) : null
  }
  if (type === 'response.function_call_arguments.done' || type === 'response.custom_tool_call_input.done') {
    const slot = bindTool(session, [event.output_index, event.item_id], { name: event.name })
    const calls = toolDoneDeltas(slot, event.arguments ?? event.input)
    return calls.length ? chatChunk(session.id, { tool_calls: calls }) : null
  }
  if (type.startsWith('response.reasoning_') && typeof event.delta === 'string' && event.delta) {
    return chatChunk(session.id, { reasoning_content: event.delta })
  }
  if (
    type === 'response.output_text.delta' ||
    (typeof event.delta === 'string' && event.delta && type !== 'response.completed' && type !== 'response.done')
  ) {
    return chatChunk(session.id, { content: event.delta || event.text || '' })
  }
  if (type === 'response.completed' || type === 'response.done' || type === 'response.incomplete') {
    const calls = []
    for (const [index, item] of (event.response?.output || []).entries()) {
      if (item?.type !== 'function_call' && item?.type !== 'custom_tool_call') continue
      const slot = bindTool(session, [index, item.call_id, item.id], { id: item.call_id || item.id, name: item.name })
      calls.push(...toolDoneDeltas(slot, item.arguments ?? item.input))
    }
    const usage = openaiChatUsageFromExtract(extractOpenaiUsage(event.response?.usage || event.usage))
    const repaired = calls.length ? chatChunk(session.id, { tool_calls: calls }) : ''
    const stop = incompleteStopReason(event.response)
    const finish = stop ? claudeStopReasonToOpenAIFinish(stop) : session.sawTool ? 'tool_calls' : 'stop'
    session.finished = true
    return `${repaired}${chatChunk(session.id, {}, finish, usage ? { usage } : {})}data: [DONE]\n\n`
  }
  return null
}

function parseSseData(line) {
  const trimmed = String(line || '').trim()
  if (!trimmed.startsWith('data:')) return { skip: true }
  const data = trimmed.slice(5).trim()
  if (!data || data === '[DONE]') return { done: true }
  try {
    return { event: JSON.parse(data) }
  } catch {
    return { skip: true }
  }
}

/**
 * kin-codex-kernel labels every Responses SSE frame `event: response`. OpenAI names each
 * frame after its payload (`event: response.created`, `event: response.output_text.delta`,
 * ...), and relays such as claude-code-hub classify frames by that name, so a kernel stream
 * reads to them as one with no content and no completion. Returns a per-stream mapper from
 * one raw kernel line to the text to write: the kernel's event line is held and re-emitted
 * as `event: <data.type>` in front of its data line ('' while held).
 */
export function createResponsesSseEventNamer() {
  let held = null
  return (line) => {
    const raw = String(line ?? '')
    if (raw.startsWith('event:')) {
      held = raw
      return ''
    }
    if (!raw.startsWith('data:')) return `${raw}\n`
    const type = parseSseData(raw).event?.type
    const name = typeof type === 'string' && type ? `event: ${type}` : held
    held = null
    return name ? `${name}\n${raw}\n` : `${raw}\n`
  }
}

function outputTextFromCodex(body = {}) {
  const resp = body.response && typeof body.response === 'object' ? body.response : body
  const chunks = []
  const walk = (node) => {
    if (!node) return
    if (typeof node === 'string') {
      chunks.push(node)
      return
    }
    if (Array.isArray(node)) {
      for (const item of node) walk(item)
      return
    }
    if (typeof node !== 'object') return
    if (typeof node.text === 'string') chunks.push(node.text)
    if (typeof node.output_text === 'string') chunks.push(node.output_text)
    walk(node.content)
    walk(node.output)
  }
  walk(resp.output)
  if (!chunks.length && typeof resp.output_text === 'string') chunks.push(resp.output_text)
  return chunks.join('')
}

export function createAnthropicSseState() {
  return { ...createChatSseState('msg_codex'), started: false, model: '', text: '', textIndex: null }
}

function anthropicEvent(type, payload) {
  return `event: ${type}\ndata: ${JSON.stringify({ type, ...payload })}\n\n`
}

export function responsesSseToAnthropicEvents(line, state = createAnthropicSseState()) {
  const parsed = parseSseData(line)
  if (parsed.skip || state.finished) return null
  const event = parsed.event || {}
  const type = event.type || ''
  const error = responsesSseError(event)
  if (error) {
    state.finished = true
    return buildAnthropicSseError(error)
  }
  if (event.response?.id) state.id = event.response.id
  if (event.response?.model) state.model = event.response.model
  const frames = []
  const ensureStart = () => {
    if (state.started) return
    state.started = true
    frames.push(
      anthropicEvent('message_start', {
        message: {
          id: state.id,
          type: 'message',
          role: 'assistant',
          model: state.model || 'gpt',
          content: [],
          stop_reason: null,
          usage: { input_tokens: 0, output_tokens: 0 },
        },
      }),
    )
  }
  const emitTool = (slot, calls) => {
    ensureStart()
    for (const call of calls) {
      if (call.type === 'function') {
        frames.push(
          anthropicEvent('content_block_start', {
            index: slot.index,
            content_block: { type: 'tool_use', id: slot.id, name: slot.name, input: {} },
          }),
        )
        if (slot.custom)
          frames.push(
            anthropicEvent('content_block_delta', {
              index: slot.index,
              delta: { type: 'input_json_delta', partial_json: '{"input":"' },
            }),
          )
      } else {
        const piece = call.function.arguments
        frames.push(
          anthropicEvent('content_block_delta', {
            index: slot.index,
            delta: { type: 'input_json_delta', partial_json: slot.custom ? JSON.stringify(piece).slice(1, -1) : piece },
          }),
        )
      }
    }
  }
  const closeTool = (slot) => {
    if (slot.closed) return
    if (slot.custom)
      frames.push(
        anthropicEvent('content_block_delta', {
          index: slot.index,
          delta: { type: 'input_json_delta', partial_json: '"}' },
        }),
      )
    frames.push(anthropicEvent('content_block_stop', { index: slot.index }))
    slot.closed = true
  }
  const fullItem = (item, index) => {
    if (item?.type !== 'function_call' && item?.type !== 'custom_tool_call') return
    const slot = bindTool(state, [index, item.call_id, item.id], { id: item.call_id || item.id, name: item.name })
    slot.custom = item.type === 'custom_tool_call'
    emitTool(slot, toolDoneDeltas(slot, item.arguments ?? item.input))
    closeTool(slot)
  }
  if (
    (type === 'response.output_item.added' || type === 'response.output_item.done') &&
    (event.item?.type === 'function_call' || event.item?.type === 'custom_tool_call')
  ) {
    const item = event.item
    const slot = bindTool(state, [event.output_index, event.item_id, item.call_id, item.id], {
      id: item.call_id || item.id,
      name: item.name,
    })
    slot.custom = item.type === 'custom_tool_call'
    emitTool(slot, toolDoneDeltas(slot, item.arguments ?? item.input))
    if (type === 'response.output_item.done') closeTool(slot)
    return frames.join('') || null
  }
  if (type === 'response.function_call_arguments.delta' || type === 'response.custom_tool_call_input.delta') {
    const slot = bindTool(state, [event.output_index, event.item_id])
    slot.custom = type === 'response.custom_tool_call_input.delta'
    const calls = []
    const header = toolHeaderDelta(slot)
    if (header) calls.push(header)
    if (typeof event.delta === 'string' && event.delta) {
      slot.args += event.delta
      calls.push({ index: slot.index, function: { arguments: event.delta } })
    }
    emitTool(slot, calls)
    return frames.join('') || null
  }
  if (type === 'response.function_call_arguments.done' || type === 'response.custom_tool_call_input.done') {
    const slot = bindTool(state, [event.output_index, event.item_id], { name: event.name })
    slot.custom = type === 'response.custom_tool_call_input.done'
    emitTool(slot, toolDoneDeltas(slot, event.arguments ?? event.input))
    closeTool(slot)
    return frames.join('') || null
  }
  if (type === 'response.output_text.delta' || (type.startsWith('response.reasoning_') && event.delta)) {
    const content = event.delta || event.text || ''
    if (!content) return null
    ensureStart()
    if (state.textIndex == null) {
      state.textIndex = state.seq++
      frames.push(
        anthropicEvent('content_block_start', { index: state.textIndex, content_block: { type: 'text', text: '' } }),
      )
    }
    state.text += content
    frames.push(
      anthropicEvent('content_block_delta', { index: state.textIndex, delta: { type: 'text_delta', text: content } }),
    )
    return frames.join('')
  }
  if (type === 'response.completed' || type === 'response.done' || type === 'response.incomplete' || parsed.done) {
    ensureStart()
    for (const [index, item] of (event.response?.output || []).entries()) fullItem(item, index)
    for (const slot of new Set(state.tools.values())) closeTool(slot)
    if (state.textIndex != null) frames.push(anthropicEvent('content_block_stop', { index: state.textIndex }))
    frames.push(
      anthropicEvent('message_delta', {
        delta: { stop_reason: incompleteStopReason(event.response) || (state.sawTool ? 'tool_use' : 'end_turn') },
        usage: openaiAnthropicUsageFromExtract(extractOpenaiUsage(event.response?.usage || event.usage)),
      }),
    )
    frames.push(anthropicEvent('message_stop', {}))
    state.finished = true
    return frames.join('')
  }
  return null
}

export function assembleCodexBodyFromSse(chunks = [], fallback = {}) {
  let response = fallback.response || fallback
  let usage = response.usage || {}
  const state = createChatSseState()
  const deltas = []
  let output = response.output || []
  for (const line of chunks) {
    const event = parseSseData(line).event
    if (!event) continue
    if (event.response) response = { ...response, ...event.response }
    if (event.response?.usage || event.usage) usage = event.response?.usage || event.usage
    if (event.type === 'response.output_text.delta') deltas.push(event.delta || '')
    const item = event.item
    if (
      (event.type === 'response.output_item.added' || event.type === 'response.output_item.done') &&
      (item?.type === 'function_call' || item?.type === 'custom_tool_call')
    ) {
      const slot = bindTool(state, [event.output_index, event.item_id, item.call_id, item.id], {
        id: item.call_id || item.id,
        name: item.name,
      })
      slot.type = item.type
      slot.itemId = item.id
      toolDoneDeltas(slot, item.arguments ?? item.input)
    } else if (
      event.type === 'response.function_call_arguments.delta' ||
      event.type === 'response.custom_tool_call_input.delta'
    ) {
      const slot = bindTool(state, [event.output_index, event.item_id])
      slot.type = event.type === 'response.custom_tool_call_input.delta' ? 'custom_tool_call' : 'function_call'
      slot.args += event.delta || ''
    } else if (
      event.type === 'response.function_call_arguments.done' ||
      event.type === 'response.custom_tool_call_input.done'
    ) {
      const slot = bindTool(state, [event.output_index, event.item_id], { name: event.name })
      slot.type = event.type === 'response.custom_tool_call_input.done' ? 'custom_tool_call' : 'function_call'
      toolDoneDeltas(slot, event.arguments ?? event.input)
    }
    if (event.response?.output) output = event.response.output
  }
  const tools = [...new Set(state.tools.values())].map((slot) => ({
    type: slot.type,
    ...(slot.itemId ? { id: slot.itemId } : {}),
    call_id: slot.id,
    name: slot.name,
    [slot.type === 'custom_tool_call' ? 'input' : 'arguments']: slot.args,
  }))
  // Complete output is authoritative; only repair tools absent from it.
  const known = new Set(
    output
      .filter((item) => item?.type === 'function_call' || item?.type === 'custom_tool_call')
      .map((item) => item.call_id || item.id),
  )
  output = [...output, ...tools.filter((item) => !known.has(item.call_id || item.id))]
  if (!output.some((item) => item?.type === 'message' || item?.content?.length)) {
    const text = deltas.length ? deltas.join('') : outputTextFromCodex(response)
    if (text || !output.length)
      output.unshift({ type: 'message', role: 'assistant', content: [{ type: 'output_text', text }] })
  }
  return { ...response, output, usage }
}

/** Conversion errors a client should see as a structured 502, not a crash. */
export function isToolArgumentsError(error) {
  return error?.code === 'tool_arguments_mismatch' || error?.code === 'tool_arguments_invalid'
}

function toolUseInput(item) {
  if (item.type === 'custom_tool_call') return { input: item.input || '' }
  const args = item.arguments
  if (args && typeof args === 'object' && !Array.isArray(args)) return args
  let parsed = null
  try {
    parsed = JSON.parse(args || '{}')
  } catch {}
  if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) return parsed
  const error = new Error(`Codex tool ${item.name || item.call_id || ''} arguments are not a JSON object`)
  error.code = 'tool_arguments_invalid'
  throw error
}

export function codexBodyToAnthropicMessage(body = {}, model = '') {
  const resp = body?.response && typeof body.response === 'object' ? body.response : body
  const content = []
  for (const item of resp.output || []) {
    if (item.type === 'function_call' || item.type === 'custom_tool_call') {
      content.push({ type: 'tool_use', id: item.call_id || item.id, name: item.name, input: toolUseInput(item) })
    } else {
      for (const block of item.content || []) {
        if (block.type === 'output_text' || block.type === 'text')
          content.push({ type: 'text', text: block.text || '' })
      }
    }
  }
  if (!content.length) content.push({ type: 'text', text: outputTextFromCodex(resp) })
  return {
    id: resp?.id || 'msg_codex',
    type: 'message',
    role: 'assistant',
    model: resp?.model || model || 'gpt',
    content,
    stop_reason:
      incompleteStopReason(resp) || (content.some((block) => block.type === 'tool_use') ? 'tool_use' : 'end_turn'),
    usage: openaiAnthropicUsageFromExtract(extractOpenaiUsage(resp?.usage || body?.usage || {})),
  }
}
