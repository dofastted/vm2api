// Retain both finished and in-flight Responses items for a terminal snapshot.
// Callers supply sanitized items and already-clipped text; this collector never
// restores raw provider content over a local output limit.
export function createResponsesOutputCollector() {
  const byIndex = new Map()
  const byId = new Map()
  const byCallId = new Map()
  const entries = []
  const copy = (value) => structuredClone(value)
  const itemId = (value) => (typeof value === 'string' && value.length > 0 ? value : null)
  const indexOf = (value) => {
    if (value == null) return null
    if (!Number.isSafeInteger(value) || value < 0) throw new Error('Invalid Responses output index')
    return value
  }

  const locate = (outputIndex, id, create = false) => {
    const index = indexOf(outputIndex)
    id = itemId(id)
    const indexed = index == null ? null : byIndex.get(index)
    const identified = id == null ? null : byId.get(id)
    if (indexed && identified && indexed !== identified) throw new Error('Conflicting Responses item identity')
    let entry = indexed || identified
    if (entry) {
      if ((entry.id && id && entry.id !== id) || (entry.index != null && index != null && entry.index !== index)) {
        throw new Error('Conflicting Responses item identity')
      }
    } else {
      if (!create || (index == null && id == null)) return null
      entry = {
        item: null,
        index: null,
        id: null,
        done: false,
        textDone: new Set(),
        touchedText: new Set(),
        fields: new Set(),
        fieldsDone: new Set(),
      }
      entries.push(entry)
    }
    if (index != null) {
      entry.index = index
      byIndex.set(index, entry)
    }
    if (id != null) {
      entry.id = id
      byId.set(id, entry)
    }
    return entry
  }

  return {
    record(item, outputIndex, done = false) {
      if (!item || typeof item !== 'object' || Array.isArray(item)) throw new Error('Invalid Responses output item')
      const entry = locate(outputIndex, item.id, true)
      if (!entry) return false
      if (entry.item?.type && item.type && entry.item.type !== item.type)
        throw new Error('Conflicting Responses item type')
      if (entry.item?.call_id && item.call_id && entry.item.call_id !== item.call_id)
        throw new Error('Conflicting Responses tool call identity')
      const callId = itemId(item.call_id)
      if (callId && byCallId.has(callId) && byCallId.get(callId) !== entry)
        throw new Error('Conflicting Responses tool call identity')
      if (callId) byCallId.set(callId, entry)
      for (const field of ['name', 'namespace']) {
        if (entry.item?.[field] && item[field] && entry.item[field] !== item[field])
          throw new Error('Conflicting Responses tool identity')
      }
      if (entry.done && !done) return copy(entry.item)
      const incoming = copy(item)
      if (done || !entry.item) {
        entry.item = { ...entry.item, ...incoming }
      } else {
        const previous = entry.item
        entry.item = { ...previous, ...incoming }
        // An added snapshot can arrive after deltas. Its empty initial fields
        // must not erase content already received for the same item.
        for (const field of entry.fields) entry.item[field] = previous[field]
        if (entry.touchedText.size) {
          const content = [...(incoming.content || previous.content || [])]
          for (const index of entry.touchedText) content[index] = previous.content[index]
          entry.item.content = content
        }
      }
      if (entry.id) entry.item.id = entry.id
      entry.done ||= done
      return copy(entry.item)
    },

    text(payload, clippedText, done = false) {
      if (typeof clippedText !== 'string') throw new Error('Invalid Responses text fragment')
      let entry = locate(payload?.output_index, payload?.item_id)
      // Index-only deltas without an added item lack enough information to
      // retain a real message id. Let the caller's existing fallback handle it.
      if (!entry && !itemId(payload?.item_id)) return false
      entry ||= locate(payload?.output_index, payload.item_id, true)
      if (!entry.item) entry.item = { id: entry.id, type: 'message', role: 'assistant', content: [] }
      if (entry.item.type !== 'message') throw new Error('Responses text targeted a non-message item')
      const index = indexOf(payload?.content_index) ?? 0
      if (entry.done || (!done && entry.textDone.has(index))) return true
      const content = [...(entry.item.content || [])]
      const part = content[index]
      if (part && part.type !== 'output_text') throw new Error('Responses text targeted a non-text content part')
      content[index] = {
        ...part,
        type: 'output_text',
        text: done ? clippedText : (part?.text || '') + clippedText,
        annotations: part?.annotations || [],
      }
      entry.item = { ...entry.item, content }
      entry.touchedText.add(index)
      if (done) entry.textDone.add(index)
      return true
    },

    arguments(payload, field, piece, done = false) {
      if (!['arguments', 'input'].includes(field) || typeof piece !== 'string')
        throw new Error('Invalid Responses tool fragment')
      const entry = locate(payload?.output_index, payload?.item_id)
      if (!entry?.item) return null
      const expectedType = field === 'arguments' ? 'function_call' : 'custom_tool_call'
      if (entry.item.type !== expectedType) throw new Error('Responses arguments targeted an incompatible item')
      if (!entry.done && (done || !entry.fieldsDone.has(field))) {
        entry.item = { ...entry.item, [field]: done ? piece : (entry.item[field] || '') + piece }
        entry.fields.add(field)
        if (done) entry.fieldsDone.add(field)
      }
      return copy(entry.item)
    },

    result() {
      return entries
        .filter((entry) => entry.item)
        .slice()
        .sort((a, b) => (a.index ?? Number.MAX_SAFE_INTEGER) - (b.index ?? Number.MAX_SAFE_INTEGER))
        .map((entry) => copy(entry.item))
    },
  }
}
