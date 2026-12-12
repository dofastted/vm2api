import { decryptString, encryptString, encryptionEnabled } from '../db/secure.mjs'
import { currentInput, preparePrompt, TranslationError } from './current-prompt.mjs'
import { requestDeepSeek } from './deepseek.mjs'

const setting = 'claude_translation'
const defaults = {
  enabled: false,
  model: 'deepseek-flash',
  timeout_ms: 5000,
  max_retries: 1,
  input_price: 0,
  output_price: 0,
}

function patchConfig(previous, patch, save) {
  const config = { ...previous }
  for (const k of Object.keys(defaults)) if (Object.hasOwn(patch, k)) config[k] = patch[k]
  if (
    typeof config.enabled !== 'boolean' ||
    typeof config.model !== 'string' ||
    !/^deepseek-[a-z0-9._-]{1,80}$/i.test(config.model) ||
    !Number.isInteger(config.timeout_ms) ||
    config.timeout_ms < 500 ||
    config.timeout_ms > 120000 ||
    !Number.isInteger(config.max_retries) ||
    config.max_retries < 0 ||
    config.max_retries > 2 ||
    [config.input_price, config.output_price].some((p) => !Number.isFinite(p) || p < 0 || p > 1000000)
  )
    throw new TranslationError('translation_bad_config')
  if (patch.clear_key === true) delete config.secret
  if (patch.api_key) {
    if (typeof patch.api_key !== 'string' || !/^[!-~]{8,512}$/.test(patch.api_key))
      throw new TranslationError('translation_bad_key')
    if (save) {
      if (!encryptionEnabled()) throw new TranslationError('translation_encryption_required')
      config.secret = encryptString(patch.api_key)
    }
  }
  return config
}

export function createTranslation(repo, { fetchImpl = globalThis.fetch, envKey = process.env.DEEPSEEK_API_KEY } = {}) {
  // Credentials alone must never opt a deployment into third-party processing.
  const stored = repo.get(setting, {})
  let config = { ...defaults, ...stored, enabled: stored?.enabled === true }
  const stats = {
    translated: 0,
    no_input: 0,
    tool_result: 0,
    english: 0,
    unchanged: 0,
    failed: 0,
    retries: 0,
    input_tokens: 0,
    output_tokens: 0,
    cost: 0,
    errors: {},
  }
  const latencies = []
  function publicConfig() {
    const { secret } = config
    const fields = Object.fromEntries(Object.keys(defaults).map((k) => [k, config[k]]))
    const sorted = latencies.slice().sort((a, b) => a - b)
    return {
      ...fields,
      has_key: !!(secret || envKey),
      key_source: secret ? 'database' : envKey ? 'environment' : 'none',
      can_store: encryptionEnabled(),
      stats: {
        ...stats,
        average_ms: Math.round(sorted.reduce((n, x) => n + x, 0) / (sorted.length || 1)),
        p95_ms: sorted[Math.ceil(sorted.length * 0.95) - 1] || 0,
      },
    }
  }
  function getKey(c) {
    if (!c.secret) return envKey
    if (!encryptionEnabled()) throw new TranslationError('translation_key_locked')
    try {
      return decryptString(c.secret)
    } catch {
      throw new TranslationError('translation_key_locked')
    }
  }
  function save(patch) {
    const next = patchConfig(config, patch, true)
    if (next.enabled && !getKey(next)) throw new TranslationError('translation_key_missing')
    repo.set(setting, next)
    config = next
    return publicConfig()
  }
  async function preview(patch) {
    const next = patchConfig(config, patch, false)
    const text = patch.action === 'connect' ? '继续' : patch.text
    if (typeof text !== 'string' || !text.trim() || text.length > 4000)
      throw new TranslationError('translation_bad_input')
    const request = preparePrompt({ messages: [{ role: 'user', content: text }] })
    if (request.skip) return { text, skipped: true }
    const out = await requestDeepSeek({
      config: next,
      key: patch.api_key || getKey(next),
      text: request.text,
      fetchImpl,
      meta: {},
    })
    return { text: request.restore(out).messages[0].content }
  }
  async function translate(body, { signal, inbound, protocol } = {}) {
    const c = config
    if (!c.enabled) return { body }
    const meta = { provider: 'deepseek', model: c.model, retry_count: 0, input_tokens: 0, output_tokens: 0 }
    const start = Date.now()
    try {
      const prompt = preparePrompt(body, inbound ? currentInput(inbound, protocol) : undefined, {
        answers: protocol === 'anthropic.messages',
      })
      if (prompt.skip) {
        meta.status = prompt.skip
        stats[prompt.skip]++
        return { body, meta }
      }
      const out = await requestDeepSeek({ config: c, key: getKey(c), text: prompt.text, fetchImpl, signal, meta })
      const translated = prompt.restore(out)
      meta.status = 'translated'
      stats.translated++
      return { body: translated, meta }
    } catch (error) {
      const e = error instanceof TranslationError ? error : new TranslationError()
      meta.status = 'failed'
      meta.code = e.code
      e.meta = meta
      stats.failed++
      stats.errors[e.code] = (stats.errors[e.code] || 0) + 1
      throw e
    } finally {
      meta.duration_ms = Date.now() - start
      if (['translated', 'failed'].includes(meta.status)) {
        latencies.push(meta.duration_ms)
        if (latencies.length > 1000) latencies.shift()
        stats.retries += meta.retry_count
        stats.input_tokens += meta.input_tokens
        stats.output_tokens += meta.output_tokens
        stats.cost += (meta.input_tokens * c.input_price + meta.output_tokens * c.output_price) / 1e6
      }
    }
  }
  return {
    get enabled() {
      return config.enabled
    },
    translate,
    publicConfig,
    save,
    preview,
  }
}
