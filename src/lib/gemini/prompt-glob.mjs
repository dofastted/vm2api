// AM-style, case-insensitive glob: * consumes any number of non-newline
// characters. A dynamic program gives leftmost/greedy matches without regex
// backtracking. Literal rules retain their original case-sensitive semantics.
export function globTokens(pattern) {
  const tokens = []
  for (let i = 0; i < pattern.length; i++) {
    const char = pattern[i]
    if (char === '\\' && i + 1 < pattern.length) {
      const escaped = pattern[++i]
      tokens.push({ n: '\n', r: '\r', t: '\t' }[escaped] ?? escaped)
    } else if (char === '*') {
      if (tokens.at(-1) !== null) tokens.push(null)
    } else tokens.push(char)
  }
  return tokens
}

export function decodeGlobReplacement(text) {
  return text.replace(/\\([nrt*\\])/g, (_all, char) => ({ n: '\n', r: '\r', t: '\t', '*': '*', '\\': '\\' })[char])
}

function consumeWork(budget, amount) {
  budget.work -= amount
  if (budget.work < 0) throw new RangeError('prompt_glob_budget')
}

function matchesInSegment(text, tokens, budget) {
  // Anchor misses still scan the input; account for them before returning.
  consumeWork(budget, text.length + tokens.length + 1)
  // Most lines do not contain the rule's literal anchor; avoid DP for them.
  const anchor = tokens
    .map((token) => token ?? '\0')
    .join('')
    .split('\0')
    .sort((a, b) => b.length - a.length)[0]
  const lower = text.toLowerCase()
  if (anchor && !lower.includes(anchor.toLowerCase())) return []
  consumeWork(budget, (text.length + 1) * tokens.length)
  let next = Int32Array.from({ length: text.length + 1 }, (_, i) => i)
  let current = new Int32Array(text.length + 1)
  for (let tokenIndex = tokens.length - 1; tokenIndex >= 0; tokenIndex--) {
    const token = tokens[tokenIndex]
    current.fill(-1)
    if (token === null) current[text.length] = next[text.length]
    for (let i = text.length - 1; i >= 0; i--) {
      current[i] =
        token === null
          ? Math.max(next[i], text[i] !== '\n' ? current[i + 1] : -1)
          : text[i].toLowerCase() === token.toLowerCase()
            ? next[i + 1]
            : -1
    }
    ;[next, current] = [current, next]
  }
  const matches = []
  for (let start = 0; start < text.length; ) {
    const end = next[start]
    if (end > start) {
      matches.push([start, end])
      if (matches.length > budget.matches) throw new RangeError('prompt_glob_budget')
      start = end
    } else start++
  }
  return matches
}

export function globMatches(text, pattern, budget) {
  // Includes tokenization and the full scan used to split lines.
  consumeWork(budget, text.length + pattern.length + 1)
  const tokens = globTokens(pattern)
  if (tokens.includes('\n')) return matchesInSegment(text, tokens, budget)
  const matches = []
  let offset = 0
  for (const line of text.split('\n')) {
    for (const [start, end] of matchesInSegment(line, tokens, budget)) {
      matches.push([offset + start, offset + end])
      if (matches.length > budget.matches) throw new RangeError('prompt_glob_budget')
    }
    offset += line.length + 1
  }
  return matches
}
