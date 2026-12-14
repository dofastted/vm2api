import { decryptString, encryptString, encryptionEnabled } from '../db/secure.mjs'
import { currentInput, preparePrompt, TranslationError } from './current-prompt.mjs'
import { requestDeepSeek } from './deepseek.mjs'
import { convertScript } from './chinese.mjs'

const reverse = { 'zh-en': 'en-zh', 'en-zh': 'zh-en', s2t: 't2s', t2s: 's2t' }
const local = (mode) => mode === 's2t' || mode === 't2s'
const setting = 'claude_translation'
const failurePolicies = ['forward', 'reject']
// Operator or client faults stay closed; translation quality and availability
// faults degrade to the original prompt under the forward policy.
const closedCodes = new Set([
  'translation_bad_config',
  'translation_bad_key',
  'translation_key_missing',
  'translation_key_locked',
  'translation_encryption_required',
  'translation_auth',
  'translation_cancelled',
])
const defaults = {
  enabled: false,
  mode: 'zh-en',
  translate_replies: false,
  english_fallback: false,
  model: 'deepseek-flash',
  timeout_ms: 8000,
  max_retries: 1,
  // forward: send the original prompt when translation degrades; reject: 503.
  on_failure: 'forward',
  input_price: 0,
  output_price: 0,
}

function patchConfig(previous, patch, save) {
  const config = { ...previous }
  for (const k of Object.keys(defaults)) if (Object.hasOwn(patch, k)) config[k] = patch[k]
  if (
    typeof config.mode !== 'string' ||
    !Object.hasOwn(reverse, config.mode) ||
    typeof config.translate_replies !== 'boolean' ||
    typeof config.english_fallback !== 'boolean' ||
    !failurePolicies.includes(config.on_failure) ||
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

export function createTranslation(
  repo,
  {
    fetchImpl = globalThis.fetch,
    envKey = process.env.DEEPSEEK_API_KEY,
    validator = process.env.VM2API_TRANSLATION_VALIDATOR ?? 'shadow',
    canaryKeyId = process.env.VM2API_TRANSLATION_CANARY_KEY_ID,
  } = {},
) {
  // Credentials alone must never opt a deployment into third-party processing.
  const stored = repo.get(setting, {})
  let config = { ...defaults, ...stored, enabled: stored?.enabled === true }
  if (typeof config.mode !== 'string' || !Object.hasOwn(reverse, config.mode)) config.enabled = false
  config.translate_replies = config.translate_replies === true
  config.english_fallback = config.english_fallback === true
  if (!failurePolicies.includes(config.on_failure)) config.on_failure = defaults.on_failure
  const stats = {
    replies: 0,
    reply_fallbacks: 0,
    translated: 0,
    no_input: 0,
    tool_result: 0,
    english: 0,
    unchanged: 0,
    failed: 0,
    degraded: 0,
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
    if (next.enabled && (!local(next.mode) || (next.translate_replies && next.english_fallback)) && !getKey(next))
      throw new TranslationError('translation_key_missing')
    repo.set(setting, next)
    config = next
    return publicConfig()
  }
  const message = (text) => ({ messages: [{ role: 'user', content: text }] })
  function metadata(c, mode) {
    return {
      mode,
      provider: local(mode) ? 'opencc' : 'deepseek',
      model: local(mode) ? null : c.model,
      retry_count: 0,
      input_tokens: 0,
      output_tokens: 0,
    }
  }
  async function convert(prompt, c, mode, meta, { signal, reply, key, script = 'Hans' } = {}) {
    let out
    if (local(mode)) {
      out = await convertScript(prompt.text, mode === 's2t' ? 'Hant' : 'Hans', signal)
    } else {
      out = await requestDeepSeek({
        config: c,
        mode,
        reply,
        key: key || getKey(c),
        text: prompt.text,
        fetchImpl,
        signal,
        meta,
      })
      if (mode === 'en-zh') out = await convertScript(out, script, signal)
    }
    return prompt.restore(out, meta)
  }
  async function preview(patch) {
    const next = patchConfig(config, patch, false)
    const mode = patch.action === 'connect' ? 'zh-en' : next.mode
    const text = patch.action === 'connect' ? '继续' : patch.text
    if (typeof text !== 'string' || !text.trim() || text.length > 4000)
      throw new TranslationError('translation_bad_input')
    const prompt = preparePrompt(message(text), undefined, { mode })
    if (prompt.skip) return { text, skipped: true }
    const result = await convert(prompt, next, mode, {}, { key: patch.api_key })
    return { text: result.messages[0].content }
  }
  function account(c, meta, start) {
    meta.duration_ms = Date.now() - start
    latencies.push(meta.duration_ms)
    if (latencies.length > 1000) latencies.shift()
    stats.retries += meta.retry_count
    stats.input_tokens += meta.input_tokens
    stats.output_tokens += meta.output_tokens
    stats.cost += (meta.input_tokens * c.input_price + meta.output_tokens * c.output_price) / 1e6
  }
  // Bind the reverse direction to this request. A settings change while Claude
  // generates the response cannot opt an in-flight local request into cloud use.
  function replyTranslator(c, requestMeta) {
    if (!c.translate_replies) return undefined
    const summary = (requestMeta.reply = {
      attempts: 0,
      translated: 0,
      fallbacks: 0,
      bypassed: 0,
      retries: 0,
      duration_ms: 0,
    })
    let remaining = 8
    return async (text, signal) => {
      if (!text || signal?.aborted) return text
      if (!remaining) {
        summary.bypassed++
        stats.reply_fallbacks++
        return text
      }
      let mode = reverse[c.mode]
      const start = Date.now()
      let meta
      try {
        const body = message(text)
        const script = mode === 's2t' ? 'Hant' : 'Hans'
        let prompt
        if (local(mode) && c.english_fallback) {
          const fallback = preparePrompt(body, undefined, { mode: 'en-zh', reply: true })
          if (!fallback.skip) {
            mode = 'en-zh'
            prompt = fallback
          }
        }
        prompt ??= preparePrompt(body, undefined, { mode, reply: true })
        if (prompt.skip) return text
        meta = metadata(c, mode)
        meta.validator = local(mode) || requestMeta.validator === 'legacy' ? 'legacy' : 'shadow'
        summary.attempts++
        remaining--
        const translated = await convert(prompt, c, mode, meta, { signal, reply: true, script })
        summary.translated++
        stats.replies++
        return translated.messages[0].content
      } catch (error) {
        if (meta) summary.fallbacks++
        else summary.bypassed++
        summary.reason = error instanceof TranslationError ? error.reason : 'translation_unknown'
        // The upstream answer is already committed. Never retry Claude or lose
        // a tool call because translation was unavailable.
        remaining = 0
        stats.reply_fallbacks++
        return text
      } finally {
        if (meta) {
          account(c, meta, start)
          summary.retries += meta.retry_count
          summary.duration_ms += meta.duration_ms
          if (meta.numbers) {
            const n = meta.numbers
            const total = (summary.numbers ??= { count: 0, legacy: true, candidate: true })
            total.count += n.count
            total.legacy &&= n.legacy
            total.candidate &&= n.candidate
            if (total.first === undefined && (n.reason || !n.legacy))
              Object.assign(total, { first: summary.attempts - 1, detail: n })
          }
        }
      }
    }
  }
  async function translate(body, { signal, inbound, protocol, managedKeyId, onMeta } = {}) {
    const c = config
    if (!c.enabled) return { body }
    const meta = metadata(c, c.mode)
    const selected =
      validator === 'v2' ||
      (validator === 'canary' && managedKeyId != null && !!canaryKeyId && String(managedKeyId) === canaryKeyId)
    meta.validator =
      validator === 'legacy' || local(c.mode) ? 'legacy' : selected && c.mode === 'zh-en' ? 'v2' : 'shadow'
    meta.status = 'pending'
    onMeta?.(meta)
    const reply = replyTranslator(c, meta)
    const start = Date.now()
    try {
      const prompt = preparePrompt(body, inbound ? currentInput(inbound, protocol) : undefined, {
        answers: protocol === 'anthropic.messages',
        mode: c.mode,
      })
      if (prompt.skip) {
        meta.status = prompt.skip
        stats[prompt.skip]++
        return { body, meta, reply }
      }
      const translated = await convert(prompt, c, c.mode, meta, { signal })
      meta.status = 'translated'
      stats.translated++
      return { body: translated, meta, reply }
    } catch (error) {
      const e = error instanceof TranslationError ? error : new TranslationError()
      meta.code = e.code
      meta.reason = e.reason
      stats.errors[e.code] = (stats.errors[e.code] || 0) + 1
      if (c.on_failure === 'forward' && !closedCodes.has(e.code)) {
        // Claude reads the original language; skip reply translation so a
        // degraded provider cannot also stall the response stream.
        meta.status = 'degraded'
        stats.degraded++
        return { body, meta }
      }
      meta.status = 'failed'
      e.meta = meta
      stats.failed++
      throw e
    } finally {
      if (['translated', 'failed', 'degraded'].includes(meta.status)) account(c, meta, start)
      else meta.duration_ms = Date.now() - start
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
