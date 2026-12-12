// Transform the public copy only. Never translate tool inputs, thinking,
// signatures, citations, server tool results or the upstream accounting record.
export async function translateMessage(message, reply, signal) {
  if (!Array.isArray(message?.content)) return message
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
