import { TranslationError } from './current-prompt.mjs'

// Only the current user prompt participates. Never restart the clock per chunk.
export function promptBudget(length, start, config, deadline = Infinity) {
  const [tier, attempt, total] =
    length <= 2000 ? ['short', 15000, 32000] : length <= 8000 ? ['medium', 30000, 65000] : ['long', 60000, 90000]
  const outer = config.prompt_window_ms || 0
  const end = Math.min(deadline, outer ? start + outer : Infinity)
  const cap = Number.isFinite(end) ? end - config.reply_reserve_ms : start + 25000
  return { tier, attempt, until: Math.min(start + total, cap), retries: Math.min(1, config.max_retries) }
}

export function remaining(budget) {
  const ms = Math.floor(budget.until - performance.now())
  if (ms < 1) throw new TranslationError('translation_timeout')
  return Math.min(ms, budget.attempt)
}

// Conservative output estimate. Cut only after sentence punctuation outside
// masked spans. Keep the whitespace at the join outside the provider request.
export function planPieces(text) {
  const pieces = []
  let from = 0
  let cost = 0
  let cut = 0
  let atCut = 0
  for (const m of text.matchAll(/⟦[^⟧]*⟧|./gsu)) {
    const token = m[0]
    cost += token.length > 2 ? token.length : /[\x00-\x7f]/.test(token) ? 0.5 : 1.5
    const end = m.index + token.length
    if (cost > 6144 || end - from > 64000) {
      if (cut <= from || pieces.length >= 3) throw new TranslationError('translation_input_too_large')
      const space = text.slice(cut).match(/^\s*/)[0]
      pieces.push({ text: text.slice(from, cut), space })
      from = cut + space.length
      cost -= atCut
      if (cost > 6144 || end - from > 64000) throw new TranslationError('translation_input_too_large')
    }
    if (/[。！？!?]$/u.test(token) || (token === '.' && /\s/.test(text[end] || ''))) {
      cut = end
      atCut = cost
    }
  }
  if (from < text.length) pieces.push({ text: text.slice(from), space: '' })
  return pieces
}

export async function translatePieces(pieces, budget, signal, request) {
  const cancel = new AbortController()
  const stop = signal ? AbortSignal.any([signal, cancel.signal]) : cancel.signal
  const outputs = []
  let cursor = 0
  async function worker() {
    while (cursor < pieces.length && !stop.aborted) {
      const index = cursor++
      const part = pieces[index]
      remaining(budget)
      const value = await request(part.text, stop)
      const markers = (s) => (s.match(/⟦[^⟧]+⟧/g) || []).join('')
      if (markers(value) !== markers(part.text)) throw new TranslationError('translation_invalid', 'translation_marker')
      if (pieces.length > 1) {
        const visible = value.replace(/⟦[^⟧]+⟧/g, '')
        const source = part.text.replace(/⟦[^⟧]+⟧/g, '')
        if (/\p{Script=Han}/u.test(source) && !/[a-z]/i.test(visible))
          throw new TranslationError('translation_invalid', 'translation_language')
        if (
          /(?:不要|禁止|不得|不许|勿|不能|不可|不允许)/.test(source) &&
          !/\b(?:not|never|avoid|without|forbid(?:den)?|prohibited|mustn['’]t|don['’]t|cannot|can['’]t|no)\b/i.test(
            visible,
          )
        )
          throw new TranslationError('translation_invalid', 'translation_negation')
      }
      outputs[index] = value + part.space
    }
  }
  const workers = Array.from({ length: Math.min(2, pieces.length) }, worker)
  try {
    await Promise.all(workers)
    if (signal?.aborted) throw new TranslationError('translation_cancelled')
    remaining(budget)
    // Providers trim each result. Restore English sentence spacing only at
    // an unspaced join, never next to a protected marker or a line break.
    for (let i = 1; i < outputs.length; i++) {
      if (/[.!?]$/.test(outputs[i - 1]) && /^[A-Za-z0-9]/.test(outputs[i])) outputs[i] = ' ' + outputs[i]
    }
    return outputs.join('')
  } catch (error) {
    cancel.abort()
    await Promise.allSettled(workers)
    throw error
  }
}
