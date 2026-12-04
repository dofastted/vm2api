/**
 * Configurable inbound risk-signal scorer (shadow-first).
 *
 * Purpose: turn the ban-risk postmortem (anti-detect tooling, account-farming /
 * proxy / resell vocabulary, oversized accumulated contexts) into an explicit,
 * tunable, observable signal. It is a pure function with no IO and no side
 * effects. Default mode is `shadow` (record only, never changes the decision).
 * `enforce` mode can block a single request (never bans a device) once an
 * operator explicitly enables it and raises confidence.
 */

export const RISK_SIGNAL_SETTING = 'risk_signal_policy'

const DEFAULT_TOOLS = Object.freeze([
  { match: 'browser-fingerprint-random', weight: 45, category: 'antidetect' },
  { match: 'browser-state-reset', weight: 35, category: 'antidetect' },
  { match: 'browser-cache-clear', weight: 20, category: 'antidetect' },
  { match: 'phone-batch-update-proxy', weight: 40, category: 'phone_farm' },
  { match: 'phone-create', weight: 35, category: 'phone_farm' },
  { match: 'cloudpc-', weight: 35, category: 'phone_farm' },
  { match: 'utils-proxy-check', weight: 20, category: 'proxy' },
])

const DEFAULT_KEYWORDS = Object.freeze([
  { match: '反检测', weight: 20, category: 'antidetect' },
  { match: '指纹', weight: 10, category: 'antidetect' },
  { match: 'fingerprint', weight: 10, category: 'antidetect' },
  { match: '绕过', weight: 15, category: 'bypass' },
  { match: 'bypass', weight: 15, category: 'bypass' },
  { match: '批量注册', weight: 25, category: 'account_farming' },
  { match: '接码', weight: 25, category: 'account_farming' },
  { match: '群控', weight: 20, category: 'account_farming' },
  { match: '养号', weight: 20, category: 'account_farming' },
  { match: '禁用监控', weight: 18, category: 'bypass_monitoring' },
  { match: '关闭监控', weight: 18, category: 'bypass_monitoring' },
  { match: '关闭遥测', weight: 15, category: 'bypass_monitoring' },
  { match: 'disable monitoring', weight: 18, category: 'bypass_monitoring' },
  { match: 'disable telemetry', weight: 15, category: 'bypass_monitoring' },
  { match: '转售', weight: 22, category: 'resell' },
  { match: 'resell', weight: 22, category: 'resell' },
  { match: '代理池', weight: 15, category: 'proxy' },
  { match: 'residential proxy', weight: 15, category: 'proxy' },
])

export const DEFAULT_RISK_SIGNAL_POLICY = Object.freeze({
  enabled: false, // default off => zero behaviour change until an operator opts in
  mode: 'shadow', // 'shadow' records only; 'enforce' may block a single request
  threshold: 60, // enforce blocks when score >= threshold
  record_threshold: 1, // shadow records when score >= this
  max_scan_turns: 6, // last N user/assistant turns scanned for keywords
  max_doc_chars: 20000, // cap on text scanned for keywords
  weights: Object.freeze({ tool_cap: 60, keyword_cap: 40, context: 30 }),
  context: Object.freeze({ turns_high: 200, turns_weight: 15, tokens_high: 200000, tokens_weight: 15 }),
  tools: DEFAULT_TOOLS,
  keywords: DEFAULT_KEYWORDS,
})

function defaults() {
  return {
    ...DEFAULT_RISK_SIGNAL_POLICY,
    weights: { ...DEFAULT_RISK_SIGNAL_POLICY.weights },
    context: { ...DEFAULT_RISK_SIGNAL_POLICY.context },
    tools: DEFAULT_RISK_SIGNAL_POLICY.tools.map((r) => ({ ...r })),
    keywords: DEFAULT_RISK_SIGNAL_POLICY.keywords.map((r) => ({ ...r })),
  }
}

function clampRule(rule) {
  if (!rule || typeof rule !== 'object') return null
  const match = typeof rule.match === 'string' ? rule.match.trim() : ''
  if (!match) return null
  const weight = Number(rule.weight)
  return {
    match,
    weight: Number.isFinite(weight) ? Math.min(100, Math.max(0, weight)) : 10,
    category: typeof rule.category === 'string' && rule.category.trim() ? rule.category.trim().slice(0, 40) : 'risk',
  }
}

function num(value, fallback, min, max) {
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, n))
}

/** Read + normalize the panel policy. Malformed/missing settings fall back to defaults (disabled). */
export function riskSignalPolicy(readSetting) {
  const read = typeof readSetting === 'function' ? readSetting : () => undefined
  let raw
  try {
    raw = read(RISK_SIGNAL_SETTING, null)
  } catch {
    raw = null
  }
  if (typeof raw === 'string') {
    try {
      raw = JSON.parse(raw)
    } catch {
      raw = null
    }
  }
  if (!raw || typeof raw !== 'object' || Array.isArray(raw) || validateRiskSignalPolicy(raw).length) return defaults()
  const base = defaults()
  const tools = Array.isArray(raw.tools) ? raw.tools.map(clampRule).filter(Boolean) : base.tools
  const keywords = Array.isArray(raw.keywords) ? raw.keywords.map(clampRule).filter(Boolean) : base.keywords
  return {
    enabled: raw.enabled === true,
    mode: raw.mode === 'enforce' ? 'enforce' : 'shadow',
    threshold: num(raw.threshold, base.threshold, 0, 100),
    record_threshold: num(raw.record_threshold, base.record_threshold, 0, 100),
    max_scan_turns: Math.round(num(raw.max_scan_turns, base.max_scan_turns, 1, 50)),
    max_doc_chars: Math.round(num(raw.max_doc_chars, base.max_doc_chars, 200, 200000)),
    weights: {
      tool_cap: num(raw.weights?.tool_cap, base.weights.tool_cap, 0, 100),
      keyword_cap: num(raw.weights?.keyword_cap, base.weights.keyword_cap, 0, 100),
      context: num(raw.weights?.context, base.weights.context, 0, 100),
    },
    context: {
      turns_high: Math.round(num(raw.context?.turns_high, base.context.turns_high, 1, 100000)),
      turns_weight: num(raw.context?.turns_weight, base.context.turns_weight, 0, 100),
      tokens_high: Math.round(num(raw.context?.tokens_high, base.context.tokens_high, 1, 100000000)),
      tokens_weight: num(raw.context?.tokens_weight, base.context.tokens_weight, 0, 100),
    },
    tools,
    keywords,
  }
}

export function validateRiskSignalPolicy(policy) {
  if (!policy || typeof policy !== 'object' || Array.isArray(policy)) return ['risk_signal 必须是对象']
  const problems = []
  if (policy.mode != null && policy.mode !== 'shadow' && policy.mode !== 'enforce') {
    problems.push('risk_signal.mode 只能是 shadow 或 enforce')
  }
  if (
    policy.threshold != null &&
    !(Number.isFinite(Number(policy.threshold)) && Number(policy.threshold) >= 0 && Number(policy.threshold) <= 100)
  ) {
    problems.push('risk_signal.threshold 必须是 0~100')
  }
  if (policy.tools != null && (!Array.isArray(policy.tools) || policy.tools.length > 200)) {
    problems.push('risk_signal.tools 必须为数组，最多 200 条')
  }
  if (policy.keywords != null && (!Array.isArray(policy.keywords) || policy.keywords.length > 500)) {
    problems.push('risk_signal.keywords 必须为数组，最多 500 条')
  }
  return problems
}

function contentText(content, depth = 0) {
  if (typeof content === 'string') return content
  if (!content || depth > 4) return ''
  if (Array.isArray(content)) {
    return content
      .map((item) => {
        if (!item || typeof item !== 'object') return ''
        if (item.type === 'text' && typeof item.text === 'string') return item.text
        if (item.type === 'tool_result') return contentText(item.content, depth + 1)
        if (typeof item.text === 'string') return item.text
        return ''
      })
      .filter(Boolean)
      .join(' ')
  }
  if (typeof content === 'object') {
    if (typeof content.text === 'string') return content.text
    if (typeof content.content === 'string') return content.content
  }
  return ''
}

function systemText(system) {
  if (typeof system === 'string') return system
  if (Array.isArray(system)) return system.map((b) => (b && typeof b.text === 'string' ? b.text : '')).join('\n')
  return ''
}

function messageList(body) {
  if (Array.isArray(body?.messages)) return body.messages
  if (Array.isArray(body?.input)) return body.input
  return []
}

function toolNamesOf(body, inbound) {
  const names = new Set()
  for (const source of [inbound, body]) {
    if (!source || !Array.isArray(source.tools)) continue
    for (const tool of source.tools) {
      const name = tool?.name || tool?.function?.name || (typeof tool?.type === 'string' ? tool.type : '')
      if (typeof name === 'string' && name.trim()) names.add(name.trim().toLowerCase())
    }
  }
  return [...names]
}

function estimateContext(messages) {
  let chars = 0
  for (const msg of messages) {
    const text = contentText(msg?.content)
    chars += Math.min(50000, text.length)
    if (chars >= 4000000) break
  }
  return { turns: messages.length, est_tokens: Math.round(chars / 4) }
}

/**
 * Score a request. Pure; returns `{ score, categories, hits, context }`.
 * `score` is capped at 100. Tool and keyword contributions are individually capped.
 */
export function scoreRiskSignal({ inbound, body = inbound, policy } = {}) {
  const p = policy || defaults()
  if (!p || p.enabled === false)
    return { score: 0, categories: [], hits: [], context: estimateContext(messageList(body)) }

  const hits = []
  const categories = new Set()

  // Tools
  const names = toolNamesOf(body, inbound)
  let toolScore = 0
  for (const rule of p.tools || []) {
    const needle = String(rule.match || '').toLowerCase()
    if (!needle) continue
    const matched = names.find((name) => name === needle || name.includes(needle))
    if (matched) {
      toolScore += rule.weight
      categories.add(rule.category)
      hits.push({ type: 'tool', code: rule.category, weight: rule.weight, evidence: matched.slice(0, 40) })
    }
  }
  toolScore = Math.min(p.weights.tool_cap, toolScore)

  // Keywords: system + last N turns, bounded by max_doc_chars
  const messages = messageList(body)
  const tail = messages.slice(-Math.max(1, p.max_scan_turns || 1))
  const docParts = [systemText(body?.system)]
  for (const msg of tail) docParts.push(contentText(msg?.content))
  const doc = docParts
    .filter(Boolean)
    .join('\n')
    .slice(0, Math.max(200, p.max_doc_chars || 20000))
    .toLowerCase()
  let keywordScore = 0
  if (doc) {
    for (const rule of p.keywords || []) {
      const needle = String(rule.match || '').toLowerCase()
      if (!needle) continue
      if (doc.includes(needle)) {
        keywordScore += rule.weight
        categories.add(rule.category)
        hits.push({ type: 'keyword', code: rule.category, weight: rule.weight, evidence: rule.match.slice(0, 40) })
      }
    }
  }
  keywordScore = Math.min(p.weights.keyword_cap, keywordScore)

  // Context size
  const context = estimateContext(messages)
  let contextScore = 0
  if (context.turns >= p.context.turns_high) {
    contextScore += p.context.turns_weight
    categories.add('long_session')
    hits.push({
      type: 'context',
      code: 'long_session',
      weight: p.context.turns_weight,
      evidence: `turns=${context.turns}`,
    })
  }
  if (context.est_tokens >= p.context.tokens_high) {
    contextScore += p.context.tokens_weight
    categories.add('large_context')
    hits.push({
      type: 'context',
      code: 'large_context',
      weight: p.context.tokens_weight,
      evidence: `tokens~${context.est_tokens}`,
    })
  }
  contextScore = Math.min(p.weights.context, contextScore)

  const score = Math.min(100, toolScore + keywordScore + contextScore)
  return { score, categories: [...categories], hits, context }
}

/**
 * Bounded, process-local aggregator for shadow observation of a session/device
 * accumulating risk across turns. Not durable and not used for enforcement in
 * shadow mode; a durable store belongs to the later enforce migration.
 */
export function createRiskAggregator({ maxKeys = 20000, windowMs = 30 * 60 * 1000 } = {}) {
  const store = new Map()

  function prune() {
    if (store.size <= maxKeys) return
    let oldestKey = null
    let oldest = Infinity
    for (const [key, entry] of store) {
      if (entry.last < oldest) {
        oldest = entry.last
        oldestKey = key
      }
    }
    if (oldestKey != null) store.delete(oldestKey)
  }

  return {
    record(key, risk, now = Date.now()) {
      if (!key) return null
      let entry = store.get(key)
      if (!entry || now - entry.last > windowMs) {
        entry = { count: 0, scoreSum: 0, maxScore: 0, first: now, last: now, categories: new Set() }
        store.set(key, entry)
        prune()
      }
      entry.count += 1
      entry.scoreSum += Number(risk?.score) || 0
      entry.maxScore = Math.max(entry.maxScore, Number(risk?.score) || 0)
      entry.last = now
      for (const category of risk?.categories || []) entry.categories.add(category)
      return {
        count: entry.count,
        scoreSum: entry.scoreSum,
        maxScore: entry.maxScore,
        categories: [...entry.categories],
      }
    },
    get(key, now = Date.now()) {
      const entry = store.get(key)
      if (!entry || now - entry.last > windowMs) return null
      return {
        count: entry.count,
        scoreSum: entry.scoreSum,
        maxScore: entry.maxScore,
        categories: [...entry.categories],
      }
    },
    reset() {
      store.clear()
    },
    get size() {
      return store.size
    },
  }
}

export const defaultRiskAggregator = createRiskAggregator()
