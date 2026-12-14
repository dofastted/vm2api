import { typedAnswers } from './current-prompt.mjs'
import { createHash } from 'node:crypto'

// Bilingual transcript annotations.
//
// The client stores every assistant text block byte-for-byte and resends it.
// vm2api therefore keeps the Chinese a human reads inside the transcript and
// projects the English Claude produced back out on the next request, with no
// server-side state:
//
//   segment = "\n\n〔vm2api:<kind>:<len>:<sum>[:<src>]〕" + payload
//
// <len> is the payload length in UTF-16 code units, <sum> binds kind, src and
// payload, and <src> (echo only) is the digest of the original user text the
// English replaces. A segment is removed only when every field verifies, so
// removal restores the exact original bytes. Anything else passes through.

const HEADER = /\n\n〔vm2api:(en|zh):(\d{1,6}):([0-9a-f]{12})(?::([0-9a-f]{12}))?〕/g
const MAX_PAYLOAD = 256000

export const digest = (text) => createHash('sha256').update(text).digest('hex').slice(0, 12)
const checksum = (kind, src, payload) => digest(`${kind}:${src}:${payload}`)
// A header inside a payload would still be skipped by length, but keep the
// visible text unambiguous for humans and other tools.
const clean = (text) => String(text).replaceAll('〔vm2api:', '〔vm2api ')

export function segment(kind, text, src = '') {
  const payload = '\n' + clean(text)
  if (payload.length > MAX_PAYLOAD) return ''
  return `\n\n〔vm2api:${kind}:${payload.length}:${checksum(kind, src, payload)}${src ? ':' + src : ''}〕${payload}`
}

// Remove verified segments. Returns the original text and any echoed English.
export function strip(text) {
  if (typeof text !== 'string' || !text.includes('〔vm2api:')) return { text, found: 0, echoes: [] }
  const out = []
  const echoes = []
  let found = 0
  let from = 0
  HEADER.lastIndex = 0
  for (let m = HEADER.exec(text); m; m = HEADER.exec(text)) {
    const [header, kind, len, sum, src = ''] = m
    const start = m.index + header.length
    const end = start + Number(len)
    const payload = text.slice(start, end)
    if (
      end > text.length ||
      checksum(kind, src, payload) !== sum ||
      (kind === 'en' && (!src || m.index !== from)) ||
      (kind === 'zh' && (end !== text.length || (src && src !== digest(text.slice(0, m.index))))) ||
      !payload.startsWith('\n')
    ) {
      HEADER.lastIndex = m.index + 1
      continue
    }
    out.push(text.slice(from, m.index))
    if (kind === 'en') echoes.push({ src, text: payload.slice(1) })
    found++
    from = end
    HEADER.lastIndex = end
  }
  if (!found) return { text, found: 0, echoes: [] }
  out.push(text.slice(from))
  return { text: out.join(''), found, echoes }
}

function stripAssistant(message) {
  if (typeof message.content === 'string') {
    const r = strip(message.content)
    return r.found && !r.echoes.length && r.text ? { message: { ...message, content: r.text }, ...r } : null
  }
  if (!Array.isArray(message.content)) return null
  let found = 0
  const echoes = []
  const content = []
  let firstEcho = null
  for (const block of message.content) {
    if (block?.type !== 'text' || typeof block.text !== 'string') {
      content.push(block)
      continue
    }
    // An exact duplicate immediately after a verified display block is
    // redundant. Identical user turns and ordinary text blocks are unrelated.
    if (!content.length && firstEcho === block.text) {
      found++
      continue
    }
    const r = strip(block.text)
    if (!r.found || (r.echoes.length && (content.length || found || r.text))) {
      content.push(block)
      continue
    }
    if (r.echoes.length) firstEcho = block.text
    found += r.found
    echoes.push(...r.echoes)
    // An injected echo block disappears entirely.
    if (r.text) content.push({ ...block, text: r.text })
  }
  if (!found || !content.length) return null
  return { message: { ...message, content }, found, echoes }
}

// Bind the slot as well as the text. Normalize a string and a single text
// block to the same address because Claude Code can alternate between them.
function slots(message, previous) {
  const content = typeof message.content === 'string' ? [message.content] : message.content
  if (!Array.isArray(content)) return []
  const list = []
  for (const [i, b] of content.entries()) {
    const value = typeof b === 'string' ? b : b?.type === 'text' ? b.text : null
    if (typeof value === 'string') list.push({ i, path: ['text', i], value })
  }
  for (const a of typedAnswers({ messages: [previous, message] })) {
    list.push({
      i: a.index,
      path: ['answer', a.index, content[a.index].tool_use_id, a.field === a.result, a.key],
      value: a.value,
      answer: a,
    })
  }
  return list
}

const binding = (slot) => digest(JSON.stringify([slot.path, slot.value]))

function replaceUser(message, echoes, previous) {
  const fields = slots(message, previous)
  const bySource = new Map()
  for (const e of echoes) bySource.set(e.src, bySource.has(e.src) ? null : e.text)
  const legacy = new Set()
  const ambiguous = new Set()
  for (const slot of fields) {
    const key = digest(slot.value)
    if (legacy.has(key)) ambiguous.add(key)
    legacy.add(key)
  }
  const single = typeof message.content === 'string'
  const content = single ? [message.content] : message.content.slice()
  let replaced = 0
  for (const slot of fields) {
    const { i, answer } = slot
    const old = digest(slot.value)
    const text = bySource.get(binding(slot)) ?? (!answer && !ambiguous.has(old) && bySource.get(old))
    if (!text) continue
    if (answer) {
      answer.field[answer.key] = text
      content[i] = { ...content[i], content: JSON.stringify(answer.result) }
    } else content[i] = typeof content[i] === 'string' ? text : { ...content[i], text }
    replaced++
  }
  return replaced ? { message: { ...message, content: single ? content[0] : content }, replaced } : null
}

// Project a Claude-format request onto the language Claude worked in: strip
// annotations from assistant turns, and replace each user text whose digest
// matches an echo in the immediately following assistant turn.
export function project(body) {
  const messages = body?.messages
  if (!Array.isArray(messages) || !JSON.stringify(messages).includes('〔vm2api:'))
    return { body, segments: 0, prompts: 0 }
  const next = messages.slice()
  let segments = 0
  let prompts = 0
  for (let i = 0; i < next.length; i++) {
    if (next[i]?.role !== 'assistant') continue
    const r = stripAssistant(next[i])
    if (!r) continue
    next[i] = r.message
    segments += r.found
    const prev = next[i - 1]
    if (r.echoes.length && prev?.role === 'user') {
      const u = replaceUser(prev, r.echoes, next[i - 2])
      if (u) {
        next[i - 1] = u.message
        prompts += u.replaced
      }
    }
  }
  if (!segments) return { body, segments: 0, prompts: 0 }
  return { body: { ...body, messages: next }, segments, prompts }
}

// Build the echo block for the translated current prompt: one segment per
// text block that translation changed, keyed by the digest of the original.
export function echoText(before, after) {
  const a = before?.messages?.at(-1)
  const b = after?.messages?.at(-1)
  if (a?.role !== 'user' || b?.role !== 'user') return ''
  const previous = before.messages.at(-2)
  const from = slots(a, previous)
  const to = slots(b, previous)
  if (from.length !== to.length) return ''
  return from
    .map((slot, i) =>
      slot.value !== to[i].value && JSON.stringify(slot.path) === JSON.stringify(to[i].path)
        ? segment('en', to[i].value, binding(slot))
        : '',
    )
    .join('')
}

const REMINDER = /<system-reminder>[\s\S]*?<\/system-reminder>/g
const FOREIGN = /(?=[^\x00-\x7f])\p{L}/u

// Language of the last prompt the human typed, ignoring tool results and
// injected reminders. Used to keep reply translation on through tool loops
// and off for clients that already send English (e.g. a client translator).
export function lastPromptForeign(body) {
  const messages = body?.messages
  if (!Array.isArray(messages)) return false
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i]
    if (m?.role !== 'user') continue
    const parts =
      typeof m.content === 'string'
        ? [m.content]
        : Array.isArray(m.content)
          ? m.content.filter((b) => b?.type === 'text' && typeof b.text === 'string').map((b) => b.text)
          : []
    const prose = parts.join('\n').replace(REMINDER, '').trim()
    if (prose) return FOREIGN.test(prose)
  }
  return false
}
