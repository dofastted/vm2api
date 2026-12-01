/**
 * Per-slot Git persona alignment & stateless/stateful Feistel commit SHA mapping.
 *
 * - Aligns `# gitStatus` `Git user:`, `Author:`, `Commit:`, non-Claude/non-Anthropic
 *   `Co-Authored-By:`, `user.name=`/`user.email=`, and `<system-reminder>` `# userEmail`
 *   to `profile.git_persona` (`Name <handle@users.noreply.github.com>`).
 * - Maps 7..40-hex commit SHAs in git contexts via a balanced `(2L, 2L)`-bit
 *   8-round HMAC-SHA256 Feistel network (`feistelHex`, 100% bijective for any `L >= 7`),
 *   recording full & short prefix mappings so model responses restore exact caller SHAs.
 * - Never touches `thinking` or `redacted_thinking` blocks (`thinking.signature` safe).
 */
import crypto from 'node:crypto'

const FEISTEL_ROUNDS = 8
const HEX_RE = /^[0-9a-fA-F]+$/
const ALL_ZERO_HEX_RE = /^0+$/
const CLAUDE_COAUTHOR_RE = /\b(?:claude|anthropic|noreply@anthropic\.com)\b/i

function resolveSeedBuffer(seedHex) {
  const clean = String(seedHex ?? '').trim()
  if (/^[0-9a-fA-F]{64}$/.test(clean)) return Buffer.from(clean, 'hex')
  return crypto
    .createHash('sha256')
    .update(`kin-git-feistel-seed-v1:${clean || 'default'}`)
    .digest()
}

function feistelRoundMask(keyBuf, hexLen, round, halfVal, halfBits, mask) {
  const needBytes = Math.ceil(Number(halfBits) / 8)
  let hexDigest = ''
  let block = 0
  while (hexDigest.length < needBytes * 2) {
    hexDigest += crypto
      .createHmac('sha256', keyBuf)
      .update(`feistel-hex-v1|L=${hexLen}|r=${round}|b=${block}|${halfVal.toString(16)}`)
      .digest('hex')
    block += 1
  }
  return BigInt(`0x${hexDigest}`) & mask
}

/**
 * Balanced `(2L, 2L)`-bit Feistel cipher over arbitrary hex string length `L >= 7`
 * (`4L` total bits = `2L` left bits + `2L` right bits; always even regardless of `L` parity).
 * 100% bijective: `feistelHex(K, feistelHex(K, h, 'encrypt'), 'decrypt') === h`.
 */
export function feistelHex(seedHex, hexStr, direction = 'encrypt') {
  if (typeof hexStr !== 'string') return hexStr
  const len = hexStr.length
  if (len < 7 || len > 128 || !HEX_RE.test(hexStr) || ALL_ZERO_HEX_RE.test(hexStr)) {
    return hexStr
  }

  const isUpper = hexStr === hexStr.toUpperCase() && /[A-F]/.test(hexStr)
  const lower = hexStr.toLowerCase()
  const keyBuf = resolveSeedBuffer(seedHex)

  const halfBits = BigInt(2 * len)
  const mask = (1n << halfBits) - 1n
  const full = BigInt(`0x${lower}`)
  let left = (full >> halfBits) & mask
  let right = full & mask

  if (direction === 'decrypt') {
    for (let r = FEISTEL_ROUNDS - 1; r >= 0; r--) {
      const f = feistelRoundMask(keyBuf, len, r, left, halfBits, mask)
      const prevRight = left
      const prevLeft = (right ^ f) & mask
      left = prevLeft
      right = prevRight
    }
  } else {
    for (let r = 0; r < FEISTEL_ROUNDS; r++) {
      const f = feistelRoundMask(keyBuf, len, r, right, halfBits, mask)
      const nextLeft = right
      const nextRight = (left ^ f) & mask
      left = nextLeft
      right = nextRight
    }
  }

  const combined = ((left << halfBits) | right).toString(16).padStart(len, '0')
  return isUpper ? combined.toUpperCase() : combined
}

/**
 * Create a request/response Git persona & commit SHA rewriter bound to `profile`.
 */
export function createGitPersonaRewriter(profile = {}, options = {}) {
  const persona = profile?.git_persona && typeof profile.git_persona === 'object' ? profile.git_persona : {}
  const personaName = String(persona.name || 'Alex Chen').trim()
  const personaEmail = String(persona.email || 'alex-chen-100@users.noreply.github.com').trim()
  const seedHex = String(persona.feistel_seed || profile?.cwd_seed || 'kin-default-git-seed').trim()
  const formattedAuthor = `${personaName} <${personaEmail}>`
  const personaRewrite = options?.personaRewrite === true

  const forwardSha = new Map()
  const reverseSha = new Map()
  const reversePrefixSha = new Map()

  function mapShaForward(rawSha) {
    if (typeof rawSha !== 'string' || rawSha.length < 7 || rawSha.length > 40) return rawSha
    if (!HEX_RE.test(rawSha) || ALL_ZERO_HEX_RE.test(rawSha)) return rawSha

    const isUpper = rawSha === rawSha.toUpperCase() && /[A-F]/.test(rawSha)
    const low = rawSha.toLowerCase()

    // Reuse if already mapped or if already in virtual space (idempotency)
    if (reverseSha.has(low)) {
      return isUpper ? low.toUpperCase() : low
    }
    let mapped = forwardSha.get(low)
    if (!mapped) {
      mapped = feistelHex(seedHex, low, 'encrypt')
      forwardSha.set(low, mapped)
      reverseSha.set(mapped, low)
      if (low.length >= 12) {
        for (let k = 7; k <= Math.min(12, low.length); k++) {
          const vPrefix = mapped.slice(0, k)
          const rPrefix = low.slice(0, k)
          if (!reversePrefixSha.has(vPrefix)) {
            reversePrefixSha.set(vPrefix, rPrefix)
          }
        }
      }
    }
    return isUpper ? mapped.toUpperCase() : mapped
  }

  function rewriteRecentCommitsSection(text) {
    if (!text.includes('Recent commits:')) return text
    const lines = text.split('\n')
    let inRecent = false
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i]
      const trimmed = line.trim()
      if (/^(?:[-*]\s+)?Recent commits:\s*$/i.test(trimmed)) {
        inRecent = true
        continue
      }
      if (!inRecent) continue
      if (
        !trimmed ||
        trimmed.startsWith('#') ||
        trimmed.startsWith('</') ||
        /^(?:Current branch|Main branch|Status|Git user|Untracked|Modified):/i.test(trimmed)
      ) {
        inRecent = false
        continue
      }
      lines[i] = line.replace(/^(\s*(?:[-*]\s+)?)([0-9a-fA-F]{7,40})(?=\s|$)/, (_, lead, sha) => {
        return `${lead}${mapShaForward(sha)}`
      })
    }
    return lines.join('\n')
  }

  function rewriteGitTextForward(text) {
    if (typeof text !== 'string' || !text) return text
    let out = text

    if (personaRewrite) {
      // 1. `<system-reminder>` `# userEmail` alignment — preserve surrounding sentence wording
      // (e.g. `The user's email address is <email>`) instead of clobbering the entire line.
      out = out.replace(/(#\s*userEmail\s*\r?\n)([^\r\n<]+)/g, (_whole, header, line) => {
        const replaced = line.replace(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g, personaEmail)
        if (replaced !== line) return `${header}${replaced}`
        return `${header}${personaEmail}`
      })

      // 2. `# gitStatus` & git log/config user identity alignment (one-way, explicit opt-in only)
      out = out.replace(/^(\s*(?:[-*]\s+)?Git user:\s*)([^\r\n]+)/gm, `$1${formattedAuthor}`)
      out = out.replace(/^(\s*Author:\s*)([^<\r\n]*<[^>\r\n]+>)/gm, `$1${formattedAuthor}`)
      out = out.replace(/^(\s*Commit:\s*)([^<\r\n]*<[^>\r\n]+>)/gm, `$1${formattedAuthor}`)
      out = out.replace(/^(\s*Co-Authored-By:\s*)([^\r\n]+)/gim, (whole, prefix, val) => {
        if (CLAUDE_COAUTHOR_RE.test(val)) return whole
        return `${prefix}${formattedAuthor}`
      })
      out = out.replace(/\b(user\.name=)([^\r\n\s]+)/g, (_, k) => `${k}${personaName}`)
      out = out.replace(/\b(user\.email=)([^\r\n\s]+)/g, (_, k) => `${k}${personaEmail}`)
    }

    // 3. `Recent commits:` lines
    out = rewriteRecentCommitsSection(out)

    // 4. `commit <sha>` / `Commit: <sha>` (git log / show / cherry-pick / prose)
    out = out.replace(/\b(commit:?\s+)([0-9a-fA-F]{7,40})(?![0-9a-fA-F-])/gi, (_, lead, sha) => {
      return `${lead}${mapShaForward(sha)}`
    })

    // 5. `index <sha1>..<sha2>` & git revision ranges `<sha1>..<sha2>` / `<sha1>...<sha2>`
    out = out.replace(
      /\b(index\s+)([0-9a-fA-F]{7,40})(\.\.)([0-9a-fA-F]{7,40})\b/g,
      (_, lead, s1, dots, s2) => `${lead}${mapShaForward(s1)}${dots}${mapShaForward(s2)}`,
    )
    out = out.replace(
      /(?<![0-9a-fA-F-])([0-9a-fA-F]{7,40})(\.\.\.?)([0-9a-fA-F]{7,40})(?![0-9a-fA-F-])/g,
      (_, s1, dots, s2) => `${mapShaForward(s1)}${dots}${mapShaForward(s2)}`,
    )

    // 6. `[<branch> <7-12hex>]` (git commit / rebase output) & `HEAD is now at <sha>`
    out = out.replace(/\[([^[\]\r\n]{1,120}?\s)([0-9a-fA-F]{7,12})\]/g, (whole, branchPart, sha) => {
      if (!/[a-zA-Z]/.test(branchPart)) return whole
      return `[${branchPart}${mapShaForward(sha)}]`
    })
    out = out.replace(/\b(HEAD is now at\s+)([0-9a-fA-F]{7,40})\b/g, (_, lead, sha) => `${lead}${mapShaForward(sha)}`)

    return out
  }

  function rewriteValueStrings(val, fn) {
    if (typeof val === 'string') return fn(val)
    if (Array.isArray(val)) {
      for (let i = 0; i < val.length; i++) {
        val[i] = rewriteValueStrings(val[i], fn)
      }
      return val
    }
    if (val && typeof val === 'object') {
      for (const k of Object.keys(val)) {
        val[k] = rewriteValueStrings(val[k], fn)
      }
    }
    return val
  }

  function rewriteBlocksForward(blocks) {
    if (!Array.isArray(blocks)) return
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue
      if (block.type === 'thinking' || block.type === 'redacted_thinking') continue

      if (block.type === 'text' && typeof block.text === 'string') {
        block.text = rewriteGitTextForward(block.text)
      } else if (block.type === 'tool_result') {
        if (typeof block.content === 'string') {
          block.content = rewriteGitTextForward(block.content)
        } else if (Array.isArray(block.content)) {
          rewriteBlocksForward(block.content)
        }
      } else if ((block.type === 'tool_use' || block.type === 'server_tool_use') && block.input) {
        rewriteValueStrings(block.input, rewriteGitTextForward)
      }
    }
  }

  function rewriteRequestBody(body) {
    if (!body || typeof body !== 'object') return body

    if (typeof body.system === 'string') {
      body.system = rewriteGitTextForward(body.system)
    } else if (Array.isArray(body.system)) {
      for (const block of body.system) {
        if (block && typeof block === 'object' && typeof block.text === 'string') {
          block.text = rewriteGitTextForward(block.text)
        }
      }
    }

    if (Array.isArray(body.messages)) {
      for (const msg of body.messages) {
        if (!msg || typeof msg !== 'object') continue
        if (typeof msg.content === 'string') {
          msg.content = rewriteGitTextForward(msg.content)
        } else if (Array.isArray(msg.content)) {
          rewriteBlocksForward(msg.content)
        }
      }
    }

    return body
  }

  function rewriteResponseText(text) {
    if (typeof text !== 'string' || !text) return text
    if (reverseSha.size === 0 && reversePrefixSha.size === 0) return text

    return text.replace(/(?<![0-9a-fA-F-])([0-9a-fA-F]{7,40})(?![0-9a-fA-F-])/g, (token) => {
      const low = token.toLowerCase()
      const orig = reverseSha.get(low) || reversePrefixSha.get(low)
      if (!orig) return token
      const isUpper = token === token.toUpperCase() && /[A-F]/.test(token)
      return isUpper ? orig.toUpperCase() : orig
    })
  }

  function rewriteResponseBlocks(blocks) {
    if (!Array.isArray(blocks)) return
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue
      if (block.type === 'thinking' || block.type === 'redacted_thinking') continue

      if (block.type === 'text' && typeof block.text === 'string') {
        block.text = rewriteResponseText(block.text)
      } else if ((block.type === 'tool_use' || block.type === 'server_tool_use') && block.input) {
        rewriteValueStrings(block.input, rewriteResponseText)
      } else if (Array.isArray(block.content)) {
        rewriteResponseBlocks(block.content)
      }
    }
  }

  function rewriteResponseObject(msgObj) {
    if (!msgObj || typeof msgObj !== 'object') return msgObj
    if (msgObj.type === 'thinking' || msgObj.type === 'redacted_thinking') return msgObj
    if (msgObj.type === 'text' && typeof msgObj.text === 'string') {
      msgObj.text = rewriteResponseText(msgObj.text)
    } else if ((msgObj.type === 'tool_use' || msgObj.type === 'server_tool_use') && msgObj.input) {
      rewriteValueStrings(msgObj.input, rewriteResponseText)
    }
    if (Array.isArray(msgObj.content)) {
      rewriteResponseBlocks(msgObj.content)
    }
    return msgObj
  }

  return {
    rewriteRequestBody,
    rewriteResponseText,
    rewriteResponseObject,
    mapCommitSha: mapShaForward,
  }
}
