// Converts Chinese between Simplified and Traditional (Taiwan) script on this machine, words as
// well as characters (软件 ↔ 軟體, 信息 ↔ 資訊), with OpenCC's dictionaries in ./opencc and the
// software terms in ./terms/ITPhrases.txt, which take precedence over them.
// Each step replaces the longest dictionary entry starting at each position, as OpenCC does.
// A software term, once replaced, is locked: later steps would otherwise convert it again
// (OpenCC's Taiwan step turns 文件 into 檔案, right for a file but not for a document).
import { readFileSync } from 'node:fs'

const read = (path) =>
  readFileSync(new URL(path, import.meta.url), 'utf8')
    .split('\n')
    .filter((l) => l && !l.startsWith('#'))

// One OpenCC dictionary: "from\tto [alternatives]" per line. Reversed, each `to` maps back to `from`.
function load(name, reverse = false) {
  const map = new Map()
  for (const line of read('./opencc/' + name + '.txt')) {
    const [from, to] = line.split('\t')
    if (!from || !to) continue
    if (!reverse) map.set(from, to.split(' ')[0])
    else for (const t of to.split(' ')) if (!map.has(t)) map.set(t, from)
  }
  return map
}

// The software terms toward one script: "simplified\ttaiwan[\ts2t|t2s]", the first line winning
function loadTerms(script) {
  const map = new Map()
  for (const line of read('./terms/ITPhrases.txt')) {
    const [hans, hant, only] = line.split('\t')
    if (!hans || !hant) continue
    if (script === 'Hant' && only !== 't2s' && !map.has(hans)) map.set(hans, hant)
    if (script === 'Hans' && only !== 's2t' && !map.has(hant)) map.set(hant, hans)
  }
  return map
}

// One conversion step: the dictionaries merged, earlier ones winning
function step(...maps) {
  const map = new Map()
  let longest = 1
  for (const m of maps) {
    for (const [k, v] of m) {
      if (map.has(k)) continue
      map.set(k, v)
      longest = Math.max(longest, [...k].length)
    }
  }
  return { map, longest, lock: null }
}

// The same, with what `terms` replaces kept from later steps
const locking = (terms, ...maps) => ({ ...step(terms, ...maps), lock: terms })

// Converts the text's unlocked pieces: [{ text, locked }] in, the same out
function run({ map, longest, lock }, pieces) {
  const out = []
  for (const piece of pieces) {
    if (piece.locked) {
      out.push(piece)
      continue
    }
    const chars = [...piece.text]
    let text = ''
    for (let i = 0; i < chars.length; ) {
      let n = Math.min(longest, chars.length - i)
      for (; n > 1; n--) if (map.has(chars.slice(i, i + n).join(''))) break
      const key = chars.slice(i, i + n).join('')
      if (lock?.has(key)) {
        if (text) out.push({ text, locked: false })
        out.push({ text: map.get(key), locked: true })
        text = ''
      } else {
        text += map.get(key) ?? key
      }
      i += n
    }
    if (text) out.push({ text, locked: false })
  }
  return out
}

// Loaded on first use: about 1 MB of dictionaries
let chains = null
function loadChains() {
  if (!chains) {
    const normalize = step(load('CJK_Compatibility_Ideographs'))
    chains = {
      // OpenCC s2twp: Simplified → Traditional, then Taiwan wording and variants
      Hant: [
        normalize,
        locking(loadTerms('Hant'), load('STPhrases'), load('STCharacters')),
        step(load('TWPhrases'), load('TWVariantsPhrases'), load('TWVariants')),
      ],
      // OpenCC tw2sp: Taiwan wording and variants back, then Traditional → Simplified
      Hans: [
        normalize,
        locking(loadTerms('Hans'), load('TWPhrasesRev'), load('TWVariantsRevPhrases'), load('TWVariants', true)),
        step(load('TSPhrases'), load('TSCharacters')),
      ],
    }
  }
  return chains
}

// Text converted to the given script, Hans or Hant
export function convertChinese(text, script) {
  const chain = loadChains()[script]
  if (!chain) throw new Error('No conversion to script ' + script)
  return chain
    .reduce((pieces, s) => run(s, pieces), [{ text, locked: false }])
    .map((p) => p.text)
    .join('')
}
