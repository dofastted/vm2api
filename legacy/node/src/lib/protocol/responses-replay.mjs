// Opt-in cross-provider replay filter for gateway-marked Gemini reasoning items.
// Never infer the provider from an ordinary rs_* ID; legacy IDs from both providers overlap.
const enabled = () => process.env.KIN_GEMINI_MARKED_REASONING_REPLAY === '1'
const markedId = /^rs_gemini_(?:[0-9a-f]{20}|[0-9a-f]{24})$/
const knownFields = new Set(['type', 'id', 'status', 'encrypted_content', 'summary', 'content'])

export function geminiResponsesReasoningId(suffix) {
  return enabled() ? `rs_gemini_${suffix}` : `rs_${suffix}`
}

function gatewayMarkedGeminiReasoningItem(item) {
  return (
    item?.type === 'reasoning' &&
    typeof item.id === 'string' &&
    markedId.test(item.id) &&
    (item.status == null || item.status === 'completed') &&
    Object.keys(item).every((key) => knownFields.has(key))
  )
}

export function codexViewOfResponsesHistory(body) {
  if (!enabled() || !Array.isArray(body?.input) || !body.input.some(gatewayMarkedGeminiReasoningItem)) return body
  return { ...body, input: body.input.filter((item) => !gatewayMarkedGeminiReasoningItem(item)) }
}
