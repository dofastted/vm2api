// Only normalize a cardinal next to an explicit counter. Other digit runs are
// opaque: in particular, never parse a version, date or identifier as a float.
const small =
  'zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen'.split(
    ' ',
  )
const tens = 'twenty thirty forty fifty sixty seventy eighty ninety'.split(' ')
const han = '零一二三四五六七八九'
const cardinal = new Map([['两', 2]])
for (let i = 0; i < 100; i++) {
  const t = Math.floor(i / 10)
  const u = i % 10
  cardinal.set(t === 0 ? han[u] : (t === 1 ? '' : han[t]) + '十' + (u ? han[u] : ''), i)
  cardinal.set(i < 20 ? small[i] : tens[t - 2] + (u ? ' ' + small[u] : ''), i)
}
const token = new RegExp(
  '[0-9０-９]+(?:[.,][0-9０-９]+)*(?:[eE][+-]?[0-9]+)?|[零〇一二两三四五六七八九十百千万亿]+|\\b(?:' +
    tens.join('|') +
    ')(?:[ -](?:' +
    small.slice(1, 10).join('|') +
    '))?\\b|\\b(?:' +
    small.join('|') +
    ')\\b',
  'gi',
)
const units = [
  ['percent', /^(?:[%％]|percent\b)/],
  ['row', /^(?:行|(?:row|line)s?\b)/],
  ['time', /^(?:次(?!性)|(?:time|attempt|retr(?:y|ies))s?\b)/],
  ['second', /^(?:秒|(?:s|secs?|seconds?)\b)/],
  ['ms', /^(?:毫秒|(?:ms|milliseconds?)\b)/],
  ['minute', /^(?:分钟|(?:mins?|minutes?)\b)/],
  ['hour', /^(?:小时|(?:hrs?|hours?)\b)/],
  ['file', /^(?:个?\s*文件|files?\b)/],
  ['item', /^(?:个|(?:item|object|entry|entries|record|order)s?\b)/],
  ['size', /^(?:[kmgt]i?b)\b/],
]
function bound(left, right) {
  if (
    /(?:最多|不超过|不要超过|至多|上限|at most|up to|no more than|not exceed|maximum(?: of)?|<=|≤)\s*(?:重试|retry|为|是)?\s*$/.test(
      left,
    ) ||
    /^(?:以内|以下)/.test(right)
  )
    return 'max'
  if (
    /(?:至少|不少于|不低于|下限|at least|no fewer than|no less than|minimum(?: of)?|>=|≥)\s*(?:重试|retry|为|是)?\s*$/.test(
      left,
    ) ||
    /^以上/.test(right)
  )
    return 'min'
  if (/(?:超过|大于|more than|greater than|>)\s*$/.test(left)) return 'gt'
  if (/(?:小于|少于|less than|<)\s*$/.test(left)) return 'lt'
  return ''
}
function scan(text) {
  const records = []
  const original = text
  text = text.replace(/[A-Z]/g, (c) => c.toLowerCase())
  let previousEnd = 0
  for (const m of text.matchAll(token)) {
    const raw = m[0]
    const end = m.index + raw.length
    const left = text.slice(Math.max(previousEnd, m.index - 54), m.index)
    const right = text.slice(end, end + 48).trimStart()
    const numeric = /^[0-9０-９]/.test(raw)
    const range = records.length > 0 && /^\s*(?:到|至|to|through|[-–—~～])\s*$/.test(left)
    // The first endpoint may share the second endpoint's unit (二到三行).
    const endpoint = right.match(/^(?:到|至|to\b|through\b|[-–—~～])\s*/)?.[0]
    const next = endpoint && right.slice(endpoint.length)
    const second = next && new RegExp('^(?:' + token.source + ')', 'i').exec(next)
    const suffix = second ? next.slice(second[0].length).trimStart() : right
    const unitMatch = units.find(([, regex]) => regex.test(suffix))
    let unit = unitMatch?.[0] || ''
    if (unit === 'size') unit = suffix.match(unitMatch[1])[0]
    const normalized = raw.replace(/[０-９]/g, (c) => String(c.charCodeAt(0) - 65296))
    const literal = numeric ? /^(?:0|[1-9]\d?)$/.test(normalized) : cardinal.has(raw.replace('-', ' '))
    const identifier = /[a-z0-9_.$]$/.test(left) || (/^[a-z_]/.test(text.slice(end, end + 1)) && !unit)
    const composite = /(?:\b(?:hundred|thousand|million|point)(?: and)?|[点第])\s*$/.test(left)
    const count =
      !composite && literal && unit && !identifier && !/^(?:percent|ms|second|minute|hour|[kmgt]i?b)$/.test(unit)
    if (!numeric && !count && !(literal && ['ms', 'second', 'minute', 'hour', 'percent'].includes(unit))) continue
    const sign = range ? '' : left.match(/(?:[+\-−负正]|\bminus|\bplus|\bnegative|\bpositive)\s*$/)?.[0].trim() || ''
    const limit = bound(
      left.slice(0, sign ? left.lastIndexOf(sign) : left.length),
      right.replace(unitMatch?.[1] ?? /^$/, '').trimStart(),
    )
    const retry = unit === 'time' && (/(?:重试|retr(?:y|ies|ied|ying))/.test(left) || /^retr(?:y|ies)\b/.test(right))
    records.push({
      value: count
        ? String(numeric ? Number(normalized) : cardinal.get(raw.replace('-', ' ')))
        : original.slice(m.index, end),
      sign: sign.replace(/负|−|minus|negative/, '-').replace(/正|plus|positive/, '+'),
      unit: retry ? 'retry' : unit,
      bound: limit,
      range: range || !!second,
      strict: !count,
    })
    previousEnd = end
  }
  return records
}
export function compareQuantities(before, after) {
  const a = scan(before)
  const b = scan(after)
  const mismatch = (field, index) => ({ count: a.length, reason: 'translation_number_' + field, index })
  for (let i = 0; i < Math.min(a.length, b.length); i++) {
    for (const field of ['value', 'range', 'sign', 'unit', 'bound', 'strict']) {
      if (a[i][field] !== b[i][field]) return mismatch(field === 'strict' ? 'format' : field, i)
    }
  }
  if (a.length !== b.length) return mismatch(a.length > b.length ? 'missing' : 'added', Math.min(a.length, b.length))
  return { count: a.length }
}
