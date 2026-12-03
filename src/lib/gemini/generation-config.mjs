/** Supported native Gemini sampling/length controls. No implicit output budget. */
export function nativeGeminiGenerationControls(config) {
  if (config == null) return {}
  const invalid = (field) => {
    const error = new Error(`Invalid Gemini generationConfig.${field}`)
    error.status = 400
    error.code = 'gemini_invalid_request'
    error.localError = true
    throw error
  }
  if (typeof config !== 'object' || Array.isArray(config)) invalid('type')
  const out = {}
  for (const [key, snake, valid] of [
    ['maxOutputTokens', 'max_output_tokens', (v) => Number.isSafeInteger(v) && v > 0],
    ['temperature', 'temperature', (v) => typeof v === 'number' && Number.isFinite(v) && v >= 0 && v <= 2],
    ['topP', 'top_p', (v) => typeof v === 'number' && Number.isFinite(v) && v >= 0 && v <= 1],
    ['topK', 'top_k', (v) => Number.isSafeInteger(v) && v > 0],
    [
      'stopSequences',
      'stop_sequences',
      (v) => Array.isArray(v) && v.every((s) => typeof s === 'string' && s.length > 0),
    ],
  ]) {
    const value = config[key] !== undefined ? config[key] : config[snake]
    // ProtoJSON null leaves a field unset; zero is still an explicit value.
    if (value == null) continue
    if (!valid(value)) invalid(key)
    // An empty repeated field also requests nothing, including at admission.
    if (key === 'stopSequences' && value.length === 0) continue
    out[key] = Array.isArray(value) ? [...value] : value
  }
  return out
}
