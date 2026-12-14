// Retain only text decisions. Never replay a pre-redaction request over a
// legitimate protocol transformation, image, tool result, or cache directive.
function textOf(b) {
  return typeof b === 'string' ? b : b?.type === 'text' ? b.text : undefined
}
function fields(message) {
  const content = message?.content
  return Array.isArray(content) ? content : [content]
}
export function outboundCheck(before, chosen) {
  if (!Array.isArray(chosen?.messages)) return
  const messages = chosen.messages.map((m, i) => ({
    role: m.role,
    text: fields(m).map(textOf),
    source: fields(before.messages?.[i]).map(textOf),
  }))
  const tail = messages.at(-1)
  return (body) => {
    if (!Array.isArray(body?.messages)) return body
    let list = body.messages
    // Only a provable duplicate of the newly appended user turn can be removed.
    if (
      tail?.role === 'user' &&
      tail.text.length === 1 &&
      tail.text[0] &&
      list.length === messages.length + 1 &&
      list.at(-1)?.role === 'user' &&
      list.at(-2)?.role === 'user' &&
      [list.at(-1), list.at(-2)].every(
        (m) => fields(m).length === 1 && [tail.text[0], tail.source[0]].includes(textOf(fields(m)[0])),
      ) &&
      JSON.stringify(list.slice(0, -1)) === JSON.stringify(chosen.messages)
    )
      list = list.slice(0, -1)
    if (list.length !== messages.length) return list === body.messages ? body : { ...body, messages: list }
    let changed = list !== body.messages
    const checked = list.map((message, i) => {
      const { role, text, source } = messages[i]
      if (role !== 'user' || message.role !== role || fields(message).length !== text.length) return message
      let restored = false
      const content = fields(message).map((b, j) => {
        if (!text[j] || text[j] === source[j] || !source[j] || textOf(b) !== source[j]) return b
        restored = changed = true
        return typeof b === 'string' ? text[j] : { ...b, text: text[j] }
      })
      return restored ? { ...message, content: Array.isArray(message.content) ? content : content[0] } : message
    })
    return changed ? { ...body, messages: checked } : body
  }
}

// Take the snapshot after legitimate attempt-specific transformations. The
// transport gets its own copy on every attempt, including internal retries.
export function promptSnapshot(body) {
  const final = structuredClone({
    messages: body.messages,
    ...(Object.hasOwn(body, 'system') ? { system: body.system } : {}),
  })
  return (attempt) => ({ ...attempt, ...structuredClone(final) })
}
