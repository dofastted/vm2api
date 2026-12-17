import { consumeClaudeSSEData } from '../protocol/convert.mjs'
import { parseUserId } from './identity-rewrite.mjs'

const fields = [
  ['session_id', 'sessionId', 'x-claude-code-session-id', 'x-session-id'],
  ['device_id', 'deviceId', 'x-device-id'],
  ['account_uuid', 'accountUuid'],
  ['parent_session_id', 'parentSessionId', 'x-claude-code-parent-session-id', 'x-parent-session-id'],
  ['root_session_id', 'rootSessionId', 'x-claude-code-root-session-id'],
]
const present = (value) => typeof value === 'string' && value.trim() !== ''
const object = (value) => value && typeof value === 'object' && !Array.isArray(value)

// Never consult the sticky binding or the selected slot for caller-facing values.
export function captureCcIdentity(body, headers) {
  const meta = body?.metadata
  let raw = meta?.user_id
  if (typeof raw === 'string' && raw.trimStart().startsWith('{')) {
    try {
      raw = JSON.parse(raw)
    } catch {
      raw = null // Not a structured identity.
    }
  }
  const uid = parseUserId(raw)
  const original = {}
  const headerValues = new Map()
  for (const [key, alias, ...names] of fields) {
    const value = [
      uid?.[key],
      meta?.[key],
      meta?.[alias],
      body?.[key],
      body?.[alias],
      ...names.map((h) => headers[h]),
    ].find(present)
    original[key] =
      value ?? (key === 'device_id' && present(headers['x-kin-device-id']) ? headers['x-kin-device-id'] : undefined)
    if (
      key === 'account_uuid' &&
      (raw?.account_uuid === '' || raw?.accountUuid === '' || (typeof raw === 'string' && uid?.account_uuid === ''))
    )
      original[key] = ''
    for (const name of names) headerValues.set(name, present(headers[name]) ? headers[name] : original[key])
  }

  function restoreFields(source) {
    if (!object(source)) return source
    let out = source
    for (const [key, alias] of fields) {
      for (const name of [key, alias]) {
        if (typeof source[name] !== 'string' || source[name] === original[key]) continue
        if (out === source) out = { ...source }
        if (original[key] == null) delete out[name]
        else out[name] = original[key]
      }
    }
    return out
  }

  function restoreUserId(value) {
    if (object(value)) return restoreFields(value)
    if (typeof value !== 'string') return value
    if (value.trimStart().startsWith('{')) {
      let parsed
      try {
        parsed = JSON.parse(value)
      } catch {
        return value // Opaque, not a structured CC identity.
      }
      const restored = restoreFields(parsed)
      return restored === parsed ? value : JSON.stringify(restored)
    }
    if (!parseUserId(value)) return value
    return `user_${original.device_id ?? ''}_account_${original.account_uuid ?? ''}_session_${original.session_id ?? ''}`
  }

  function message(source) {
    const out = restoreFields(source)
    if (!object(source?.metadata)) return out
    let metadata = restoreFields(source.metadata)
    const userId = restoreUserId(metadata.user_id)
    if (userId !== metadata.user_id) metadata = { ...metadata, user_id: userId }
    return metadata === source.metadata ? out : { ...out, metadata }
  }

  function responseHeaders(res, upstream) {
    if (res.headersSent || !upstream) return
    for (const key of Object.keys(upstream)) {
      const name = key.toLowerCase()
      const value = headerValues.get(name)
      if (value && /^[\x20-\x7e]+$/.test(value)) res.setHeader(name, value)
    }
  }

  function line(raw, state = {}) {
    if (typeof raw !== 'string') return raw
    if (raw.startsWith('event:')) {
      state.kind = raw.slice(6).trim()
      state.dataBuf = ''
      return raw
    }
    if (!raw) {
      state.kind = ''
      state.dataBuf = ''
      return raw
    }
    if (raw.startsWith(':') || state.kind?.startsWith('content_block_') || state.kind === 'ping') return raw
    const fragmented = Boolean(state.dataBuf)
    if (!fragmented && (!raw.startsWith('data:') || !raw.slice(5).trimStart().startsWith('{'))) return raw
    // The transport already splits UTF-8 lines. Hold an incomplete JSON data
    // record only within this attempt; never forward a partial identity.
    const event = consumeClaudeSSEData(raw, state)
    if (!event) {
      if (state.dataBuf.length > 64 * 1024 * 1024) throw new Error('CC SSE frame exceeds buffer limit')
      return null
    }
    const kind = event.type || state.kind
    if (fragmented) raw = `data: ${JSON.stringify(event)}`
    if (!['message_start', 'message_delta', 'message_stop', 'error'].includes(kind)) return raw
    const key = kind === 'message_start' ? 'message' : kind === 'message_delta' ? 'delta' : 'error'
    const restored = message(event)
    const nested = message(event[key])
    if (restored === event && nested === event[key]) return raw
    return `data: ${JSON.stringify({ ...restored, [key]: nested })}`
  }

  return { message, responseHeaders, line }
}
