import { digest, segment } from './annotation.mjs'

// Transform the public copy only. Never translate tool inputs, thinking,
// signatures, citations, server tool results or the upstream accounting record.
export async function translateMessage(message, reply, signal) {
  if (!Array.isArray(message?.content)) return message
  if (reply?.append) return appendMessage(message, reply, signal)
  const content = []
  for (const block of message.content) {
    if (block?.type === 'text' && typeof block.text === 'string' && !block.citations?.length) {
      content.push({ ...block, text: await reply(block.text, signal) })
    } else content.push(block)
  }
  return { ...message, content }
}

// A word, URL or fenced code span can straddle many SSE events. Translate
// complete text blocks before protocol conversion. Keep the event order,
// indexes and framing, including streams without event: fields. Incomplete,
// oversized or unfamiliar blocks pass through byte-for-byte.
export function createReplyStream(reply, signal, emit) {
  if (reply?.append) return createAppendStream(reply, signal, emit)
  let lines = []
  let pieces = []
  let index = null
  let size = 0

  function flush() {
    const buffered = lines
    lines = []
    pieces = []
    index = null
    size = 0
    for (const line of buffered) emit(line)
  }

  async function push(line) {
    const raw = String(line)
    const trimmed = raw.trim()
    if (
      index === null &&
      !lines.length &&
      !/^event:\s*content_block_start$/.test(trimmed) &&
      !trimmed.startsWith('data:')
    ) {
      return emit(line)
    }
    lines.push(line)
    size += raw.length
    if (size > 512 * 1024 || lines.length > 8192 || signal?.aborted) return flush()
    if (!trimmed.startsWith('data:')) return
    let event
    try {
      event = JSON.parse(trimmed.slice(5))
    } catch {
      return flush()
    }
    if (index === null) {
      const block = event?.content_block
      if (
        event?.type !== 'content_block_start' ||
        !Number.isInteger(event.index) ||
        block?.type !== 'text' ||
        block.citations?.length
      )
        return flush()
      index = event.index
      if (block.text) pieces.push({ pos: lines.length - 1, event, field: block })
      return
    }
    if (event?.type === 'ping') return
    if (event?.index !== index) return flush()
    if (
      event.type === 'content_block_delta' &&
      event.delta?.type === 'text_delta' &&
      typeof event.delta.text === 'string'
    ) {
      pieces.push({ pos: lines.length - 1, event, field: event.delta })
      return
    }
    if (event.type === 'content_block_stop' && pieces.length) {
      const source = pieces.map((p) => p.field.text).join('')
      const translated = await reply(source, signal)
      if (translated !== source) {
        const chars = [...translated]
        for (const [i, piece] of pieces.entries()) {
          const { pos, event, field } = piece
          field.text = chars
            .slice(Math.floor((i * chars.length) / pieces.length), Math.floor(((i + 1) * chars.length) / pieces.length))
            .join('')
          const ending = String(lines[pos]).match(/\r?\n?$/)[0]
          lines[pos] = 'data: ' + JSON.stringify(event) + ending
        }
      }
    }
    flush()
  }
  return { push, flush }
}

const MAX_BLOCK = 512 * 1024

async function suffix(reply, text, signal) {
  if (!text || text.length >= MAX_BLOCK || signal?.aborted) return ''
  const translated = await reply(text, signal)
  return typeof translated === 'string' && translated.trim() && translated !== text
    ? segment('zh', translated, digest(text))
    : ''
}

// Bilingual copy: the echo block first, then every text block unchanged with
// its translation appended. Removing the segments restores the original.
async function appendMessage(message, reply, signal) {
  const content = reply.echo ? [{ type: 'text', text: reply.echo }] : []
  for (const block of message.content) {
    if (block?.type === 'text' && typeof block.text === 'string' && !block.citations?.length) {
      content.push({ ...block, text: block.text + (await suffix(reply, block.text, signal)) })
    } else content.push(block)
  }
  return { ...message, content }
}

// Bilingual stream: English deltas pass through immediately. The echo is an
// extra text block before the first upstream block (later indexes shift by
// one), and each text block gets its translation as a final text_delta just
// before content_block_stop. Unparseable lines and non-text blocks pass
// through unchanged apart from the index shift.
function createAppendStream(reply, signal, emit) {
  let shift = 0
  let injected = !reply.echo
  let named = false
  let held = null
  let block = null

  const ending = (line) => String(line).match(/\r?\n?$/)[0]
  function release() {
    if (held !== null) emit(held)
    held = null
  }
  function send(event, end) {
    if (named) emit('event: ' + event.type + end)
    emit('data: ' + JSON.stringify(event) + end)
    emit(end)
  }
  async function push(line) {
    const raw = String(line)
    const trimmed = raw.trim()
    if (/^event:/.test(trimmed)) {
      release()
      named = true
      held = line
      return
    }
    if (!trimmed.startsWith('data:')) {
      release()
      return emit(line)
    }
    let event
    try {
      event = JSON.parse(trimmed.slice(5))
    } catch {
      release()
      return emit(line)
    }
    const end = ending(line)
    if (!injected && event?.type === 'content_block_start' && Number.isInteger(event.index)) {
      injected = true
      const index = event.index
      const pending = held
      held = null
      send({ type: 'content_block_start', index, content_block: { type: 'text', text: '' } }, end)
      send({ type: 'content_block_delta', index, delta: { type: 'text_delta', text: reply.echo } }, end)
      send({ type: 'content_block_stop', index }, end)
      shift = 1
      held = pending
    }
    if (!Number.isInteger(event?.index)) {
      release()
      return emit(line)
    }
    event.index += shift
    const out = 'data: ' + JSON.stringify(event) + end
    if (event.type === 'content_block_start') {
      const b = event.content_block
      block = b?.type === 'text' && !b.citations?.length ? { index: event.index, text: b.text || '', ok: true } : null
    } else if (block && event.index === block.index && event.type === 'content_block_delta') {
      if (event.delta?.type === 'text_delta' && typeof event.delta.text === 'string') block.text += event.delta.text
      else block.ok = false
    } else if (block && event.index === block.index && event.type === 'content_block_stop') {
      const current = block
      block = null
      const tail = current.ok ? await suffix(reply, current.text, signal) : ''
      if (tail) {
        const pending = held
        held = null
        send({ type: 'content_block_delta', index: current.index, delta: { type: 'text_delta', text: tail } }, end)
        held = pending
      }
    }
    release()
    emit(out)
  }
  return { push, flush: release }
}
