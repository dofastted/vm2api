import { unsignedToolCallId } from './gemini-convert.mjs'

/**
 * Translate explicit Responses history for the next target. The caller keeps the
 * original history, so returning to a provider can still replay its own state.
 * Unknown content and previous_response_id continue through normal validation.
 */
const geminiId = /^rs_gemini_(?:[a-f0-9]{20}|[a-f0-9]{24})$/
const oldGeminiId = /^rs_(?:[a-f0-9]{20}|[a-f0-9]{24})$/

function portableAgentMessage(item) {
  const parts = typeof item.content === 'string' ? [item.content] : item.content
  if (!Array.isArray(parts)) return item
  const content = []
  for (const part of parts) {
    const text =
      typeof part === 'string'
        ? part
        : ['input_text', 'output_text', 'text'].includes(part?.type)
          ? part.text
          : undefined
    if (typeof text !== 'string') return item
    content.push({ type: 'output_text', text })
  }
  return { type: 'message', role: 'assistant', content }
}

export function normalizeResponsesReplay(body, target) {
  if (!Array.isArray(body?.input)) return body
  let changed = false
  const input = []
  for (const item of body.input) {
    if (!item || typeof item !== 'object') {
      input.push(item)
      continue
    }
    if (item.type === 'reasoning' && typeof item.encrypted_content === 'string') {
      const id = item.id
      // Legacy Gemini IDs are ambiguous. Keep them on *both* routes. An
      // unlabelled signature is also supported by the native Gemini converter.
      if (
        (target === 'gpt' && geminiId.test(id)) ||
        (target === 'gemini' &&
          typeof id === 'string' &&
          id.startsWith('rs_') &&
          !geminiId.test(id) &&
          !oldGeminiId.test(id))
      ) {
        changed = true
        continue
      }
    }
    let normalized = item
    for (const field of ['content', 'output']) {
      const parts = item[field]
      if (!Array.isArray(parts) || !parts.some((part) => part?.type === 'encrypted_content')) continue
      const visible = parts.filter((part) => part?.type !== 'encrypted_content')
      // An opaque-only tool result isn't evidence that the tool succeeded.
      if (field === 'output' && !visible.length) continue
      normalized = { ...normalized, [field]: visible }
    }
    if (normalized.type === 'agent_message') normalized = portableAgentMessage(normalized)
    if (
      target === 'gpt' &&
      typeof item.call_id === 'string' &&
      item.call_id.includes('__ts') &&
      /(?:_call|_output)$/.test(item.type)
    ) {
      const { id, signature } = unsignedToolCallId(item.call_id)
      if (signature) normalized = { ...normalized, call_id: id }
    }
    changed ||= normalized !== item
    input.push(normalized)
  }
  return changed ? { ...body, input } : body
}
