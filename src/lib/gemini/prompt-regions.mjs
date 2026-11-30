import { createHash } from 'node:crypto'

// Shared boundaries for native and converted requests. Ordinary user prose is
// never inferred to be an instruction unless the operator enables leading mode.
// Older contexts already carry a digest of the original ordered role/text
// blocks. Validate candidate endings against it instead of interpreting literal
// XML examples as framing. This also works when the current system has changed.
function historicalContextEnd(text, opening, contentStart) {
  const id = /^<caller-system-context id="([a-f0-9]{24})">$/.exec(opening)?.[1]
  const closing = '</caller-system-context>'
  const firstEnd = text.indexOf(closing, contentStart)
  if (!id) return firstEnd < 0 ? text.length : firstEnd + closing.length
  // Keep ambiguous/unverifiable history intact, with bounded verification work.
  let work = 4_000_000
  let candidates = 0
  let checks = 512
  for (let end = firstEnd; end >= 0; end = text.indexOf(closing, end + closing.length)) {
    work -= end - contentStart
    if (++candidates > 128 || checks <= 0 || work < 0) break
    const payload = text.slice(contentStart, end).replaceAll('\r\n', '\n')
    const header = /^\n\[Caller (system|developer) context\]\n/.exec(payload)
    if (!header || !payload.endsWith('\n')) continue
    const body = payload.slice(header[0].length, -1)
    const matches = (value) => {
      if (--checks < 0 || work < 0) return false
      const serialized = JSON.stringify(value)
      work -= serialized.length
      return work >= 0 && createHash('sha256').update(serialized).digest('hex').slice(0, 24) === id
    }
    // Try the entire body first. A marker can be either a real role boundary
    // or a literal example; only the digest can distinguish those meanings.
    if (matches([{ role: header[1], text: body }])) return end + closing.length
    const markers = [...body.matchAll(/\n\n\[Caller (system|developer) context\]\n/g)]
    if (!markers.length || markers.length > 32) continue
    const blocks = []
    const verifyPartition = (index, last, role) => {
      if (checks <= 0 || work < 0) return false
      if (index === markers.length) return matches([...blocks, { role, text: body.slice(last) }])
      const marker = markers[index]
      blocks.push({ role, text: body.slice(last, marker.index) })
      const found = verifyPartition(index + 1, marker.index + marker[0].length, marker[1])
      blocks.pop()
      return found || verifyPartition(index + 1, last, role)
    }
    if (verifyPartition(0, 0, header[1])) return end + closing.length
  }
  return text.length
}

export function protectedPromptSpans(text, inline = true, { callerContext = false, expectedContext } = {}) {
  const spans = []
  // Scan code and caller contexts together: whichever opens first owns its
  // entire contents. Tags in examples and fences inside a context are opaque.
  const re = callerContext
    ? /<caller-system-context id="[^"\n]*">|`{3,}|~{3,}|`+/g
    : inline
      ? /(`{3,}|~{3,}|`+)/g
      : /(`{3,}|~{3,})/g
  for (let match; (match = re.exec(text)); ) {
    const delimiter = match[0]
    const start = match.index
    if (delimiter.startsWith('<')) {
      const stop =
        expectedContext && text.startsWith(expectedContext, start)
          ? start + expectedContext.length
          : historicalContextEnd(text, delimiter, re.lastIndex)
      spans.push([start, stop, 'context'])
      re.lastIndex = stop
      continue
    }
    if (!inline && delimiter.length < 3) continue
    const end = text.indexOf(delimiter, re.lastIndex)
    // An unfinished fence protects the remainder too. Inline code cannot span lines.
    if (delimiter.length < 3 && (end < 0 || text.slice(re.lastIndex, end).includes('\n'))) continue
    const stop = end < 0 ? text.length : end + delimiter.length
    spans.push([start, stop, 'code'])
    re.lastIndex = stop
  }
  return spans
}

// Match on the complete source so ^/$ keep their real line boundaries, then
// reject matches overlapping code. The region index lets stateful rewrites
// reset across protected spans without losing those boundaries.
export function replacePromptProse(text, pattern, replacement) {
  const spans = protectedPromptSpans(text)
  let region = 0
  return text.replace(pattern, (...args) => {
    const offset = args[args.length - 2]
    while (region < spans.length && spans[region][1] <= offset) region++
    if (region < spans.length && spans[region][0] < offset + args[0].length) return args[0]
    return replacement(args.slice(0, -2), region)
  })
}

export function mapPromptProse(text, transform, inline = true) {
  let last = 0
  let result = ''
  for (const [start, end] of protectedPromptSpans(text, inline)) {
    result += transform(text.slice(last, start)) + text.slice(start, end)
    last = end
  }
  return result + transform(text.slice(last))
}

export function mapInstructionRegions(text, transform) {
  const spans = protectedPromptSpans(text, true, { callerContext: true })
  const tags = /<(\/?)([a-z][a-z0-9_-]*(?:\s+instructions)?)(\s[^>]*|)>/gi
  const stack = []
  const regions = []
  let code = 0
  for (const match of text.matchAll(tags)) {
    while (code < spans.length && spans[code][1] <= match.index) code++
    if (code < spans.length && spans[code][0] <= match.index) continue
    const name = match[2].toLowerCase()
    if (
      !/^(?:system[\w-]*|identity[\w-]*|instructions|user_instructions|permissions\s+instructions|environment_details|agent_instructions|caller-system-context)$/.test(
        name,
      )
    )
      continue
    if (!match[1]) {
      if (!match[0].endsWith('/>')) stack.push({ name, start: match.index, inner: match.index + match[0].length })
    } else if (stack.length) {
      const top = stack[stack.length - 1]
      if (top.name !== name) continue
      stack.pop()
      if (!stack.length && name !== 'caller-system-context') regions.push([top.inner, match.index])
    }
  }
  let last = 0
  let result = ''
  for (const [start, end] of regions) {
    result += text.slice(last, start) + transform(text.slice(start, end))
    last = end
  }
  return result + text.slice(last)
}

export function isPromptTextPart(part, gemini = false) {
  return (
    !!part &&
    typeof part.text === 'string' &&
    !part.signature &&
    !part.thought &&
    !part.thoughtSignature &&
    !part.thought_signature &&
    !part.inlineData &&
    !part.inline_data &&
    !part.fileData &&
    !part.file_data &&
    !part.functionCall &&
    !part.functionResponse &&
    !part.function_call &&
    !part.function_response &&
    ((gemini && part.type == null) || ['text', 'input_text'].includes(part.type))
  )
}

// Freeze at the first assistant/model (or non-message Responses item). The
// last text part of the last opening user turn is always the actual question.
export function leadingPromptParts(messages, gemini = false) {
  const candidates = []
  if (!Array.isArray(messages)) return new Set()
  for (const [index, message] of messages.entries()) {
    if (
      !message ||
      message.role === 'assistant' ||
      message.role === 'model' ||
      (message.type && message.type !== 'message')
    )
      break
    if (message.role !== 'user' && !(gemini && message.role == null)) continue
    if (message.cache_control || message.signature) continue
    const value = gemini ? message.parts : message.content
    // A tool result or signed turn is not an opening injection prefix.
    if (
      Array.isArray(value) &&
      value.some(
        (p) =>
          p?.type === 'tool_result' ||
          p?.functionResponse ||
          p?.function_response ||
          p?.signature ||
          p?.thoughtSignature ||
          p?.thought_signature ||
          p?.cache_control,
      )
    )
      break
    if (typeof value === 'string') candidates.push(`${index}:0`)
    else if (Array.isArray(value))
      value.forEach((part, i) => {
        if (isPromptTextPart(part, gemini)) candidates.push(`${index}:${i}`)
      })
  }
  candidates.pop()
  return new Set(candidates)
}
