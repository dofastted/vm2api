import { isPromptTextPart, protectedPromptSpans } from './prompt-regions.mjs'
import { createHash } from 'node:crypto'

// Optional wire-layout compatibility. This is explicitly caller context in a
// user message, not a claim of system authority. Global operator instructions
// are added afterwards by the caller and remain in their system field.
const PREFIX = '<caller-system-context id="'
const onlyKeys = (value, keys) =>
  value && typeof value === 'object' && !Array.isArray(value) && Object.keys(value).every((key) => keys.includes(key))
function plainText(value, gemini = false) {
  if (typeof value === 'string') return value
  if (!Array.isArray(value)) return null
  const texts = []
  for (const part of value) {
    if (
      !onlyKeys(part, gemini ? ['text'] : ['type', 'text']) ||
      typeof part.text !== 'string' ||
      (!gemini && !['text', 'input_text'].includes(part.type))
    )
      return null
    texts.push(part.text)
  }
  return texts.join('\n\n')
}

// Inspect the original instruction structure as well as the cleaned body: deleting
// a block must not erase its metadata or its positional veto on migration.
function inspectCallerPrompt(body, protocol) {
  const blocked = (reason) => ({ reason })
  if (body.cachedContent || body.cached_content || body.cache_control) return blocked('bound_request_metadata')
  const collected = []
  let valid = true
  const collect = (value, role, gemini = false) => {
    if (value == null) return
    const text = plainText(value, gemini)
    if (text === null) valid = false
    else if (text.trim()) collected.push({ role, text: text.replaceAll('\r\n', '\n') })
  }
  let messages,
    field,
    prefixCount = 0
  if (protocol === 'gemini') {
    const system = body.systemInstruction
    if (typeof system === 'string') collect(system, 'system')
    else if (system != null) {
      if (!onlyKeys(system, ['role', 'parts'])) valid = false
      else collect(system.parts, 'system', true)
    }
    messages = body.contents
    field = 'contents'
  } else {
    if (protocol === 'anthropic') collect(body.system, 'system')
    if (protocol === 'openai-responses') collect(body.instructions, 'system')
    field = protocol === 'openai-responses' ? 'input' : 'messages'
    messages = typeof body[field] === 'string' ? [{ role: 'user', content: body[field] }] : body[field]
    if (!Array.isArray(messages)) return blocked('no_user_turn')
    for (const message of messages) {
      if (!['system', 'developer'].includes(message?.role)) break
      if (!onlyKeys(message, ['type', 'role', 'content']) || (message.type && message.type !== 'message')) valid = false
      collect(message.content, message.role)
      prefixCount++
    }
    // Later instructions have positional meaning; never hoist them into the first turn.
    if (messages.slice(prefixCount).some((item) => ['system', 'developer'].includes(item?.role)))
      return blocked('late_instruction')
  }
  if (!valid) return blocked('structured_metadata')
  return { collected, messages, field, prefixCount }
}

export function sideloadCallerPrompt(body, { protocol, mode = 'off', enabled = true, originalBody = body } = {}) {
  const skip = (reason) => ({ body, report: { mode, applied: false, reason }, charsDelta: 0 })
  if (!enabled || mode === 'off') return skip('disabled')
  const original = inspectCallerPrompt(originalBody, protocol)
  if (original.reason) return skip(original.reason)
  const source = originalBody === body ? original : inspectCallerPrompt(body, protocol)
  if (source.reason) return skip(source.reason)
  const { collected, messages, field, prefixCount } = source
  if (!collected.length) return skip('empty_system')
  const systemText = collected.map(({ text }) => text).join('\n\n')
  if (
    mode === 'auto' &&
    systemText.length <= 300 &&
    !/\b(rule|instruction|agent|tool|guideline|context)s?\b/i.test(systemText)
  )
    return skip('short_prompt')
  const first = messages?.[prefixCount]
  if (
    !first ||
    (first.role !== 'user' && !(protocol === 'gemini' && first.role == null)) ||
    (first.type && first.type !== 'message')
  )
    return skip('no_leading_user')
  if (!onlyKeys(first, ['role', 'type', 'content', 'parts'])) return skip('bound_user_metadata')
  const key = protocol === 'gemini' ? 'parts' : 'content'
  const parts = first[key]
  const contentParts = typeof parts === 'string' ? [{ type: 'text', text: parts }] : parts
  if (!Array.isArray(contentParts) || !contentParts.length) return skip('no_user_content')
  // Never insert between an assistant tool call and its results, or into a
  // turn whose exact bytes are signed / bound to cache metadata.
  if (
    contentParts.some(
      (part) =>
        part?.type === 'tool_result' ||
        part?.functionResponse ||
        part?.function_response ||
        part?.signature ||
        part?.thoughtSignature ||
        part?.thought_signature ||
        part?.cache_control,
    )
  )
    return skip('bound_user_content')
  const hash = createHash('sha256').update(JSON.stringify(collected)).digest('hex').slice(0, 24)
  const context = `${PREFIX}${hash}">\n${collected.map(({ role, text }) => `[Caller ${role} context]\n${text}`).join('\n\n')}\n</caller-system-context>`
  const existing = contentParts
    .filter((part) => isPromptTextPart(part, protocol === 'gemini'))
    .map((part) => part.text.replaceAll('\r\n', '\n'))
    .join('\n\n')
  // Match the whole expected context before looking for a closing tag: its
  // plain-text body can itself contain delimiter examples or nested carriers.
  const carriers = protectedPromptSpans(existing, true, { callerContext: true, expectedContext: context }).filter(
    ([, , kind]) => kind === 'context',
  )
  let remaining = ''
  let last = 0
  for (const [start, end] of carriers) {
    if (existing.slice(start, end) !== context) return skip('existing_context_differs')
    remaining += existing.slice(last, start)
    last = end
  }
  remaining += existing.slice(last)
  // Quoted or malformed carriers are not evidence that a system was moved.
  if (remaining.includes(PREFIX)) return skip('existing_context_differs')
  const duplicate = carriers.length > 0
  const textPart =
    protocol === 'gemini'
      ? { text: context }
      : { type: protocol === 'openai-responses' ? 'input_text' : 'text', text: context }
  const nextFirst = duplicate
    ? first
    : {
        ...first,
        [key]: typeof parts === 'string' ? `${context}\n\n${parts}` : [textPart, ...parts],
      }
  const out = { ...body, [field]: [nextFirst, ...messages.slice(prefixCount + 1)] }
  if (protocol === 'gemini') delete out.systemInstruction
  if (protocol === 'anthropic') delete out.system
  if (protocol === 'openai-responses') delete out.instructions
  return {
    body: out,
    report: { mode, applied: true, reason: duplicate ? 'already_present' : 'moved' },
    charsDelta: (duplicate ? 0 : context.length + (typeof parts === 'string' ? 2 : 0)) - systemText.length,
  }
}
