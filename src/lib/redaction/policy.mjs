/**
 * @deprecated (legacy; planned removal after v1.5.150)
 * Transitional Node redaction policy validation; scheduled for retirement with Node dataplane.
 */
export const REDACTION_WORD_LIMIT = 256
export const REDACTION_WORD_BYTES = 1024
export const REDACTION_WORDS_BYTES = 64 * 1024
export const REDACTION_RULE_LIMIT = 32
export const REDACTION_PREFIX_MIN = 3
export const REDACTION_PREFIX_MAX = 64
export const REDACTION_REGEX_MAX = 300

const ALLOWED_FIELDS = new Set(['enabled', 'secrets', 'personal', 'words', 'wordsAnyCase', 'rules', 'kinds', 'allow'])
const KIND_IDS = new Set(['ssn', 'passport', 'iban', 'birthday', 'mac', 'serial', 'home', 'userhost', 'ip', 'bucket'])

function defaultRedaction() {
  return {
    enabled: false,
    secrets: true,
    personal: true,
    words: [],
    wordsAnyCase: false,
    rules: [],
    kinds: {},
    allow: [],
  }
}

function fail(message) {
  const error = new Error(message)
  error.status = 400
  error.code = 'invalid_redaction_config'
  return error
}

function cleanWords(words, field) {
  if (!Array.isArray(words)) throw fail(`redaction.${field} must be a list`)
  const out = []
  const seen = new Set()
  let total = 0
  for (const raw of words) {
    if (typeof raw !== 'string') throw fail(`redaction.${field} entries must be strings`)
    const word = raw.trim()
    if (!word || seen.has(word)) continue
    const bytes = Buffer.byteLength(word)
    if (bytes > REDACTION_WORD_BYTES) throw fail(`redaction.${field} entry exceeds 1 KiB`)
    total += bytes
    if (total > REDACTION_WORDS_BYTES || out.length >= REDACTION_WORD_LIMIT)
      throw fail(`redaction.${field} exceeds its limit`)
    seen.add(word)
    out.push(word)
  }
  return out
}

function cleanKinds(kinds) {
  if (kinds == null) return {}
  if (typeof kinds !== 'object' || Array.isArray(kinds)) throw fail('redaction.kinds must be an object')
  const out = {}
  for (const [key, value] of Object.entries(kinds)) {
    if (!KIND_IDS.has(key)) throw fail(`unknown redaction kind ${key}`)
    if (typeof value !== 'boolean') throw fail(`redaction.kinds.${key} must be boolean`)
    out[key] = value
  }
  return out
}

function cleanRules(rules, { strict = false } = {}) {
  if (!Array.isArray(rules)) throw fail('redaction.rules must be a list')
  if (rules.length > REDACTION_RULE_LIMIT) throw fail(`redaction.rules exceeds ${REDACTION_RULE_LIMIT}`)
  return rules
    .map((rule, index) => {
      if (!rule || typeof rule !== 'object' || Array.isArray(rule)) throw fail('redaction.rules entry is invalid')
      const kind = rule.kind == null ? '' : String(rule.kind)
      const prefix = rule.prefix == null ? '' : String(rule.prefix).trim()
      const regex = rule.regex == null ? '' : String(rule.regex).trim()
      if (prefix && regex) throw fail('a redaction rule has a prefix or a regex, not both')
      if (!prefix && !regex) {
        if (strict) throw fail(`redaction.rules[${index}] requires a non-empty prefix or regex`)
        return null
      }
      if (strict && prefix) {
        const prefixBytes = Buffer.byteLength(prefix)
        if (prefixBytes < REDACTION_PREFIX_MIN || prefixBytes > REDACTION_PREFIX_MAX) {
          throw fail(`redaction.rules[${index}].prefix must be ${REDACTION_PREFIX_MIN}-${REDACTION_PREFIX_MAX} bytes`)
        }
      }
      if (strict && regex && Buffer.byteLength(regex) > REDACTION_REGEX_MAX) {
        throw fail(`redaction.rules[${index}].regex exceeds ${REDACTION_REGEX_MAX} bytes`)
      }
      return { kind, prefix, regex }
    })
    .filter(Boolean)
}

/**
 * Normalize a routing.redaction object. Missing means the default off policy.
 * Explicit garbage is rejected; it is not coerced to disabled.
 * Pass `{ strict: true }` on API writes to reject empty/oversized rules instead
 * of silently dropping blank entries (disk reads stay lenient for legacy files).
 */
export function normalizeRedaction(value, { strict = false } = {}) {
  if (value == null) return defaultRedaction()
  if (typeof value !== 'object' || Array.isArray(value)) throw fail('redaction must be an object')
  for (const key of Object.keys(value)) {
    if (!ALLOWED_FIELDS.has(key)) throw fail(`unknown redaction field ${key}`)
  }
  if (typeof value.enabled !== 'boolean') throw fail('redaction.enabled must be boolean')
  if (typeof value.secrets !== 'boolean') throw fail('redaction.secrets must be boolean')
  if (typeof value.personal !== 'boolean') throw fail('redaction.personal must be boolean')
  if (value.wordsAnyCase != null && typeof value.wordsAnyCase !== 'boolean')
    throw fail('redaction.wordsAnyCase must be boolean')
  const words = cleanWords(value.words || [], 'words')
  const rules = cleanRules(value.rules || [], { strict })
  const kinds = cleanKinds(value.kinds)
  const allow = cleanWords(value.allow || [], 'allow')
  if (value.enabled && !value.secrets && !value.personal && words.length === 0 && rules.length === 0) {
    throw fail('redaction.enabled requires secrets, personal, words, or rules')
  }
  return {
    enabled: value.enabled,
    secrets: value.secrets,
    personal: value.personal,
    words,
    wordsAnyCase: value.wordsAnyCase === true,
    rules,
    kinds,
    allow,
  }
}

/** PUT /api/panel/routing strict check for redaction patches. */
export function validateRedactionPatch(body = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return
  if (!Object.prototype.hasOwnProperty.call(body, 'redaction')) return
  normalizeRedaction(body.redaction, { strict: true })
}
