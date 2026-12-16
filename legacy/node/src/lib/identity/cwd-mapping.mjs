/**
 * Bidirectional 3-OS working directory, home, slug, `CLAUDE.md`, `ls -l`, and
 * `# Environment` / `<env>` mapper with chunk-safe SSE streaming reverse rewriter.
 *
 * Covers all 8 path/slug syntaxes bidirectionally:
 *   1. Native OS paths (`/Users/...`, `C:\Users\...`, `/home/...`, `X:\proj`)
 *   2. Forward-slash Windows paths (`C:/Users/...`, `X:/proj`)
 *   3. JSON double-escaped Windows paths (`C:\\Users\\...`, `X:\\proj`) in JSON/`partial_json`
 *   4. `file://` URIs (`file:///Users/...`, `file:///C:/Users/...`)
 *   5. `~/...` and `~\...` tilde workspace/config paths
 *   6. Native CC `kI()` project slugs (`-Users-...`, `C--Users-...`, `-home-...`) & `# Memory` dirs
 *   7. `CLAUDE.md` Managed / User / Project / AutoMem paths across `darwin` / `win32` / `linux`
 *   8. Shell `cd <dir>` commands & terminal prompt anchors (`user@host:...`, `PS C:\...>`)
 *
 * Safeguards:
 *   - Never touches `thinking` or `redacted_thinking` blocks (`thinking.signature` intact).
 *   - Never corrupts `http://` / `https://` / `ws://` / `wss://` URLs.
 *   - Preserves system roots (`/usr`, `/bin`, `/sbin`, `/lib`, `/var`, `/dev`, `/proc`,
 *     `/etc` except `/etc/claude-code`, `/tmp` unless caller CWD is inside `/tmp/...`, `C:\Windows`).
 *   - Deterministic & idempotent across Turn 1..N (100% prompt-cache prefix stability).
 */
import { nativeCcProjectSlug } from './slot-machine-profile.mjs'

const MANAGED_CLAUDE_DIRS = Object.freeze({
  darwin: '/Library/Application Support/ClaudeCode',
  win32: 'C:\\Program Files\\ClaudeCode',
  linux: '/etc/claude-code',
})

const SYSTEM_LS_OWNERS = new Set([
  'daemon',
  'bin',
  'sys',
  'nobody',
  'nogroup',
  'www-data',
  'messagebus',
  'systemd-network',
  'systemd-resolve',
])

const USE_BLOCK_TYPES = new Set(['tool_use', 'server_tool_use', 'mcp_tool_use'])
const LS_LONG_LINE_RE = /^([bcdlps-][rwxstST-]{9}[+@.]?\s+\d+\s+)(\S+)(\s+)(\S+)(\s+)/gm
const MAX_SSE_HOLD_CHARS = 512
const MAX_CALLER_CWD_BYTES = 512
const INTERNAL_PROBE_CWD_MARKERS = Object.freeze([
  'crag-selfprobe-',
  'shm-w',
  'shm-egress-',
  'shm-sess-',
  '/run/kin/work',
  '.crag-sessions',
  '/var/lib/kin-slot',
])
const CALLER_CWD_HTML_ENTITY_RE = /&(?:#[0-9]+|#x[0-9a-f]+|[a-z][a-z0-9]*);/i
const CALLER_CWD_FORBIDDEN_CHAR_RE = /[<>\p{Cc}\p{Zl}\p{Zp}]/u
const CALLER_CWD_TAG_RE = /<cwd>[ \t]*\r?\n?[ \t]*([^\r\n<]+?)[ \t]*\r?\n?[ \t]*<\/cwd>/gi
const CALLER_CWD_PRIMARY_RE = /^[ \t]*(?:[-*][ \t]*)?Primary working directory:[ \t]*([^\r\n<]+)\r?$/gim
const CALLER_CWD_CURRENT_RE = /^[ \t]*(?:[-*][ \t]*)?Current working directory:[ \t]*([^\r\n<]+)\r?$/gim
const CALLER_CWD_WORKING_RE = /^[ \t]*(?:[-*][ \t]*)?Working directory:[ \t]*([^\r\n<]+)\r?$/gim

function isInternalProbeOrSandboxCwd(normalized) {
  const lowerFwd = normalized.replace(/\\/g, '/').toLowerCase()
  return INTERNAL_PROBE_CWD_MARKERS.some((marker) => lowerFwd.includes(marker))
}

/**
 * Single-source-of-truth caller working directory validator (1:1 parity with Rust
 * `gateway_ir::validate_caller_cwd` and CRAG `validate_caller_cwd`).
 */
export function validateCallerCwd(raw) {
  if (typeof raw !== 'string') return null
  const cwd = raw.replace(/^ +| +$/g, '')
  if (!cwd || !cwd.isWellFormed() || Buffer.byteLength(cwd) > MAX_CALLER_CWD_BYTES) return null
  if (CALLER_CWD_FORBIDDEN_CHAR_RE.test(cwd) || CALLER_CWD_HTML_ENTITY_RE.test(cwd)) return null

  let normalized = null
  if (cwd.startsWith('/')) {
    normalized = cwd.replace(/[/\\]+$/, '') || '/'
  } else if (/^[a-z]:[\\/]/i.test(cwd)) {
    const tail = cwd.slice(2)
    if (/["|*?:]/.test(tail)) return null
    const trimmedTail = tail.replace(/[/\\]+$/, '')
    normalized = trimmedTail ? `${cwd.slice(0, 2)}${trimmedTail}` : `${cwd.slice(0, 2)}${cwd[2]}`
  } else {
    const unc = cwd.match(/^\\\\([^\\/]+)[\\/]([^\\/]+)/)
    if (!unc || unc.slice(1).some((part) => ['', '.', '..'].includes(part.replace(/^ +| +$/g, '')))) {
      return null
    }
    if (/["|*?:]/.test(cwd)) return null
    normalized = cwd.replace(/[/\\]+$/, '')
  }

  if (!normalized || isInternalProbeOrSandboxCwd(normalized)) return null
  return normalized
}

function escapeRegExp(str) {
  return String(str).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function isWindowsStylePath(p) {
  return /^[A-Za-z]:[/\\]/.test(String(p || ''))
}

function trimTrailingSep(p) {
  const s = String(p || '').trim()
  if (!s) return ''
  if (/^[A-Za-z]:[/\\]$/.test(s)) return `${s[0].toUpperCase()}:\\`
  if (s === '/') return '/'
  return s.replace(/[/\\]+$/, '')
}

function normalizePathSep(p, sep) {
  const s = trimTrailingSep(p)
  if (!s) return ''
  if (sep === '\\') {
    const out = s.replace(/\//g, '\\')
    return /^[a-z]:\\/.test(out) ? `${out[0].toUpperCase()}${out.slice(1)}` : out
  }
  return s.replace(/\\/g, '/')
}

function toForwardSlash(p) {
  return String(p || '').replace(/\\/g, '/')
}

function toJsonEscapedWin(p) {
  return String(p || '').replace(/\\/g, '\\\\')
}

function toFileUri(p) {
  const fwd = toForwardSlash(trimTrailingSep(p))
  if (!fwd) return ''
  if (/^[A-Za-z]:\//.test(fwd)) return `file:///${fwd[0].toUpperCase()}${fwd.slice(1)}`
  if (fwd.startsWith('/')) return `file://${fwd}`
  return `file:///${fwd}`
}

/** Legacy `vm2api` slug variant (dots/underscores preserved, leading `-`) for inbound compatibility. */
function legacyProjectSlug(projectPath) {
  const cleaned = String(projectPath || '')
    .trim()
    .replace(/\\/g, '/')
    .replace(/\/+$/, '')
  if (!cleaned) return ''
  const slug = cleaned.replace(/[^A-Za-z0-9._-]+/g, '-').replace(/-+/g, '-')
  return slug.startsWith('-') ? slug : `-${slug}`
}

function inferHomeFromCwd(cwd) {
  const s = String(cwd || '').trim()
  if (!s) return ''
  let m = s.match(/^(\/Users\/[^/]+)(?:\/|$)/)
  if (m) return m[1]
  m = s.match(/^(\/home\/[^/]+)(?:\/|$)/)
  if (m) return m[1]
  m = s.match(/^([A-Za-z]:[/\\]Users[/\\][^/\\]+)(?:[/\\]|$)/i)
  if (m) return normalizePathSep(m[1], '\\')
  m = s.match(/^(\/root)(?:\/|$)/)
  if (m) return '/root'
  return ''
}

function extractBasename(p) {
  const trimmed = trimTrailingSep(p)
  if (!trimmed || trimmed === '/' || /^[A-Za-z]:\\?$/.test(trimmed)) return ''
  const parts = trimmed.split(/[/\\]/).filter(Boolean)
  const last = parts[parts.length - 1] || ''
  return last.replace(/[^A-Za-z0-9._-]/g, '-') || 'workspace'
}

function collectTextFromBody(body) {
  const chunks = []
  if (!body || typeof body !== 'object') return chunks
  if (typeof body.system === 'string') {
    chunks.push({ zone: 'system', text: body.system })
  } else if (Array.isArray(body.system)) {
    for (const b of body.system) {
      if (b && typeof b === 'object' && typeof b.text === 'string') {
        chunks.push({ zone: 'system', text: b.text })
      }
    }
  }
  if (Array.isArray(body.messages)) {
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (typeof msg.content === 'string') {
        chunks.push({ zone: msg.role || 'user', text: msg.content })
      } else if (Array.isArray(msg.content)) {
        for (const b of msg.content) {
          if (!b || typeof b !== 'object') continue
          if (b.type === 'text' && typeof b.text === 'string') {
            chunks.push({ zone: msg.role || 'user', text: b.text })
          }
        }
      }
    }
  }
  return chunks
}

function pushBlockTexts(content, out) {
  if (typeof content === 'string') {
    if (content) out.push(content)
  } else if (Array.isArray(content)) {
    for (const b of content) {
      if (typeof b === 'string') {
        if (b) out.push(b)
      } else if (b && typeof b === 'object' && typeof b.text === 'string' && (!b.type || b.type === 'text')) {
        if (b.text) out.push(b.text)
      }
    }
  }
}

function collectCwdCandidateTexts(body) {
  const texts = []
  if (!body || typeof body !== 'object') return texts
  pushBlockTexts(body.system, texts)
  if (Array.isArray(body.messages)) {
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (msg.role === 'system' || msg.role === 'developer') {
        pushBlockTexts(msg.content, texts)
      }
    }
    for (const msg of body.messages) {
      if (!msg || typeof msg !== 'object') continue
      if (msg.role === 'assistant') break
      if (msg.role !== 'system' && msg.role !== 'developer') {
        pushBlockTexts(msg.content, texts)
      }
    }
  }
  return texts
}

function extractCallerCwdFromTexts(texts) {
  const patterns = [CALLER_CWD_TAG_RE, CALLER_CWD_PRIMARY_RE, CALLER_CWD_CURRENT_RE, CALLER_CWD_WORKING_RE]
  for (const re of patterns) {
    for (const text of texts) {
      re.lastIndex = 0
      let match = re.exec(text)
      while (match !== null) {
        const valid = validateCallerCwd(match[1])
        if (valid) return valid
        match = re.exec(text)
      }
    }
  }
  return null
}

function detectCallerFactsFromBody(body, explicitCallerCwd = '') {
  const detectedCwd = detectCallerCwdFromBody(body, explicitCallerCwd) || ''
  let detectedHome = ''

  const texts = collectTextFromBody(body)
  for (const { text } of texts) {
    if (!detectedHome) {
      const memMatch = text.match(
        /((?:[A-Za-z]:[/\\]|\/)[^\r\n"'`<>]+?)[/\\]\.claude[/\\]projects[/\\][^/\\\r\n"'`<>]+[/\\]memory[/\\]?/,
      )
      if (memMatch) detectedHome = trimTrailingSep(memMatch[1])
    }
    if (!detectedHome) {
      const claudeDirMatch = text.match(
        /(?:^|[\s"'`(=])((?:[A-Za-z]:[/\\]Users[/\\][^/\\\s"'`<>|*?]+|\/Users\/[^/\s"'`<>|*?]+|\/home\/[^/\s"'`<>|*?]+|\/root))[/\\]\.claude(?:[/\\]|\.json\b)/,
      )
      if (claudeDirMatch) {
        const candidate = trimTrailingSep(claudeDirMatch[1])
        if (candidate && candidate !== detectedCwd) {
          detectedHome = candidate
        }
      }
    }
    if (!detectedHome && detectedCwd && !inferHomeFromCwd(detectedCwd)) {
      const anyHomeMatch = text.match(
        /(?:^|[\s"'`(=])([A-Za-z]:[/\\]Users[/\\][^/\\\s"'`<>|*?]+|\/Users\/[^/\s"'`<>|*?]+|\/home\/[^/\s"'`<>|*?]+)(?=[/\\\s"'`):,;]|$)/,
      )
      if (anyHomeMatch) {
        const candidate = trimTrailingSep(anyHomeMatch[1])
        if (candidate && candidate !== detectedCwd) {
          detectedHome = candidate
        }
      }
    }
  }

  return { detectedCwd, detectedHome }
}

/** Extract caller working directory from an inbound body before system dedup strips `# Environment`. */
export function detectCallerCwdFromBody(body, explicitCallerCwd = '') {
  if (typeof explicitCallerCwd === 'string' && explicitCallerCwd.trim()) {
    return validateCallerCwd(explicitCallerCwd)
  }
  return extractCallerCwdFromTexts(collectCwdCandidateTexts(body))
}

function isProtectedSystemPath(candidatePath, callerCwdFwd) {
  const fwd = toForwardSlash(candidatePath)
  if (!fwd) return false
  if (/^[A-Za-z]:\/Windows(?:\/|$)/i.test(fwd)) return true
  if (/^\/(?:usr|bin|sbin|lib|lib64|dev|proc|sys|var)(?:\/|$)/.test(fwd)) return true
  if (/^\/etc(?:\/|$)/.test(fwd) && !/^\/etc\/claude-code(?:\/|$)/.test(fwd)) return true
  if (/^\/tmp(?:\/|$)/.test(fwd)) {
    if (
      callerCwdFwd &&
      /^\/tmp\/.+/.test(callerCwdFwd) &&
      (fwd === callerCwdFwd || fwd.startsWith(`${callerCwdFwd}/`))
    ) {
      return false
    }
    return true
  }
  return false
}

function isUrlPrefixAt(text, matchStart, prevContext = '') {
  const before =
    matchStart >= 10
      ? text.slice(matchStart - 10, matchStart)
      : `${prevContext ? prevContext.slice(-(10 - matchStart)) : ''}${text.slice(0, matchStart)}`
  if (!before) return false
  const prev = before[before.length - 1]
  // e.g. `https://example.com/Users/...` -> char before `/Users` is `m`
  if (/[A-Za-z0-9_.-]/.test(prev)) return true
  // e.g. `https:///Users/...` or `http:///...` (not `file://`)
  if (/(?:https?|wss?):\/+$/.test(before.toLowerCase())) return true
  return false
}

function convertSubpathSeparators(subpath, targetSep, isJsonString = false) {
  if (!subpath) return ''
  if (isJsonString) {
    // Normalize `\\` or `/` inside JSON string literal subpath
    const unified = subpath.replace(/\\\\/g, '/')
    if (targetSep === '\\') return unified.replace(/\//g, '\\\\')
    return unified
  }
  if (targetSep === '\\') return subpath.replace(/\//g, '\\')
  return subpath.replace(/\\/g, '/')
}

/**
 * Replace `sourcePrefix` + optional subpath (`/...` or `\...` or `\\...`) in `text`
 * with `targetPrefix` + separator-converted subpath, respecting URL & word boundaries.
 */
function replaceRootWithSubpath(text, rule, { isJsonString = false, callerCwdFwd = '', prevContext = '' } = {}) {
  const { source, target, targetSep, allowSubpath, posixLeadingSlash } = rule
  if (!source || source === target || !text.includes(source)) return text

  const escaped = escapeRegExp(source)
  const subPattern = allowSubpath
    ? isJsonString
      ? '((?:(?:\\\\\\\\|/)(?:[^\\s"\'`<>|*?()[\\]{},;\\\\]|\\\\\\\\)*)?)'
      : '((?:[/\\\\][^\\s"\'`<>|*?()[\\]{},;:]*)?)'
    : '()'

  const re = new RegExp(`${escaped}${subPattern}(?![A-Za-z0-9._-])`, 'g')
  return text.replace(re, (whole, subpath = '', offset) => {
    if (posixLeadingSlash && isUrlPrefixAt(text, offset, prevContext)) {
      return whole
    }
    const rawCandidate = `${source}${subpath || ''}`
    if (rule.checkSystemGuard && isProtectedSystemPath(rawCandidate, callerCwdFwd)) {
      return whole
    }

    // Trim trailing sentence punctuation (`.` at end of sentence) from subpath
    let cleanSub = subpath || ''
    let trailingPunct = ''
    if (cleanSub && /[.,]$/.test(cleanSub)) {
      const m = cleanSub.match(/([.,]+)$/)
      if (m) {
        trailingPunct = m[1]
        cleanSub = cleanSub.slice(0, -trailingPunct.length)
      }
    }

    const convertedSub = convertSubpathSeparators(cleanSub, targetSep, isJsonString)
    return `${target}${convertedSub}${trailingPunct}`
  })
}

/**
 * Create a stateful/idempotent 3-OS CWD & environment mapper for `profile`.
 */
export function createCwdMapper(profile = {}, options = {}) {
  const osFamily = profile.os_family === 'darwin' || profile.os_family === 'win32' ? profile.os_family : 'linux'
  const virtSep = osFamily === 'win32' ? '\\' : '/'
  const virtualHome = normalizePathSep(
    profile.machine_home ||
      (osFamily === 'darwin'
        ? `/Users/${profile.username || 'alexchen'}`
        : osFamily === 'win32'
          ? `C:\\Users\\${profile.username || 'alexchen'}`
          : `/home/${profile.username || 'alexchen'}`),
    virtSep,
  )
  const virtualWorkRoot = normalizePathSep(profile.work_root || `${virtualHome}${virtSep}work`, virtSep)
  const virtualManagedDir = MANAGED_CLAUDE_DIRS[osFamily]
  const lsOwner = String(profile.ls_owner || profile.username || 'alexchen')
  const lsGroup = String(profile.ls_group || (osFamily === 'darwin' ? 'staff' : lsOwner))
  const virtUser = String(profile.username || lsOwner)
  const virtHost = String(profile.hostname || 'workstation')
  const personaRewrite = options?.personaRewrite === true

  let state = null
  let callerPromptHost = 'localhost'

  function ensureMappingState(body = null, explicitCallerCwd = '') {
    const { detectedCwd, detectedHome } = detectCallerFactsFromBody(body, explicitCallerCwd || options.callerCwd || '')

    const rawCwd = detectedCwd || state?.rawCwd || ''
    const rawHome =
      detectedHome || inferHomeFromCwd(rawCwd) || trimTrailingSep(options.callerHome || '') || state?.rawHome || ''

    // Ignore if already pointing at virtualCwd / virtualHome on repeated pass (idempotency)
    const rawCwdNormFwd = toForwardSlash(rawCwd)
    if (
      state &&
      ((!rawCwd && !rawHome) ||
        rawCwdNormFwd === toForwardSlash(state.virtualCwd) ||
        rawCwdNormFwd === toForwardSlash(state.virtualHome))
    ) {
      return state
    }

    if (state && state.rawCwd === rawCwd && state.rawHome === rawHome) {
      return state
    }

    const callerIsWin = isWindowsStylePath(rawCwd || rawHome)
    const callerSep = callerIsWin ? '\\' : '/'
    const callerCwd = rawCwd ? normalizePathSep(rawCwd, callerSep) : ''
    const callerHome = rawHome ? normalizePathSep(rawHome, callerSep) : ''
    const callerCwdFwd = toForwardSlash(callerCwd)
    const callerHomeFwd = toForwardSlash(callerHome)
    const callerUser = callerHome ? extractBasename(callerHome) : ''
    const callerManagedDir = callerIsWin
      ? MANAGED_CLAUDE_DIRS.win32
      : callerHomeFwd.startsWith('/Users/')
        ? MANAGED_CLAUDE_DIRS.darwin
        : MANAGED_CLAUDE_DIRS.linux

    let virtualCwd = `${virtualWorkRoot}${virtSep}workspace`
    if (callerCwd) {
      const virtualWorkRootFwd = toForwardSlash(virtualWorkRoot)
      if (callerHome && toForwardSlash(callerCwd) === toForwardSlash(callerHome)) {
        virtualCwd = virtualHome
      } else if (callerCwdFwd === virtualWorkRootFwd || callerCwdFwd.startsWith(`${virtualWorkRootFwd}/`)) {
        virtualCwd = normalizePathSep(callerCwd, virtSep)
      } else {
        const proj = extractBasename(callerCwd) || 'workspace'
        virtualCwd = `${virtualWorkRoot}${virtSep}${proj}`
      }
    }

    const virtualSlug = nativeCcProjectSlug(virtualCwd)
    const virtualHomeSlug = nativeCcProjectSlug(virtualHome)
    const callerSlug = callerCwd ? nativeCcProjectSlug(callerCwd) : ''
    const callerSlugFwd = callerCwd && callerIsWin ? nativeCcProjectSlug(callerCwdFwd) : ''
    const callerLegacySlug = callerCwd ? legacyProjectSlug(callerCwd) : ''
    const callerHomeSlug = callerHome ? nativeCcProjectSlug(callerHome) : ''

    const virtualMemoryBase = `${virtualHome}${virtSep}.claude${virtSep}projects${virtSep}${virtualSlug}${virtSep}memory`
    const virtualMemoryDir = `${virtualMemoryBase}${virtSep}`
    const callerMemoryBases = []
    if (callerHome && callerSlug) {
      callerMemoryBases.push(
        `${callerHome}${callerSep}.claude${callerSep}projects${callerSep}${callerSlug}${callerSep}memory`,
      )
      if (callerLegacySlug && callerLegacySlug !== callerSlug) {
        callerMemoryBases.push(
          `${callerHome}${callerSep}.claude${callerSep}projects${callerSep}${callerLegacySlug}${callerSep}memory`,
        )
      }
    }

    // Relative tilde workspace (`~/projects/app` <-> `~/work/app` / `~\work\app`)
    let callerTildeRel = ''
    let virtualTildeRel = ''
    if (callerCwd && callerHome && callerCwdFwd !== callerHomeFwd && callerCwdFwd.startsWith(`${callerHomeFwd}/`)) {
      callerTildeRel = callerCwdFwd.slice(callerHomeFwd.length + 1)
      virtualTildeRel = toForwardSlash(virtualCwd).slice(toForwardSlash(virtualHome).length + 1)
    }

    const forwardRules = []
    const reverseTextRules = []
    const reverseJsonRules = []

    const addRootPair = (realRoot, virtRoot, { checkSystemGuard = false } = {}) => {
      if (!realRoot || !virtRoot) return
      const realFwd = toForwardSlash(realRoot)
      const virtFwd = toForwardSlash(virtRoot)
      if (realFwd === virtFwd && realRoot === virtRoot) return

      // 4. `file://` URIs (always forward-slash inside URI)
      const realUri = toFileUri(realRoot)
      const virtUri = toFileUri(virtRoot)
      if (realUri && virtUri && realUri !== virtUri) {
        forwardRules.push({
          source: realUri,
          target: virtUri,
          targetSep: '/',
          allowSubpath: true,
          posixLeadingSlash: false,
        })
        reverseTextRules.push({
          source: virtUri,
          target: realUri,
          targetSep: '/',
          allowSubpath: true,
          posixLeadingSlash: false,
        })
        reverseJsonRules.push({
          source: virtUri,
          target: realUri,
          targetSep: '/',
          allowSubpath: true,
          posixLeadingSlash: false,
        })
      }

      // 3. JSON double-escaped Windows paths (`C:\\Users\\...`)
      const realJson =
        callerIsWin || isWindowsStylePath(realRoot) ? toJsonEscapedWin(normalizePathSep(realRoot, '\\')) : realRoot
      const virtJson =
        osFamily === 'win32' || isWindowsStylePath(virtRoot)
          ? toJsonEscapedWin(normalizePathSep(virtRoot, '\\'))
          : virtRoot
      if (callerIsWin || isWindowsStylePath(realRoot)) {
        forwardRules.push({
          source: realJson,
          target: osFamily === 'win32' ? virtJson : virtRoot,
          targetSep: virtSep,
          allowSubpath: true,
          posixLeadingSlash: false,
          jsonSource: true,
        })
      }
      reverseJsonRules.push({
        source: virtJson,
        target: realRoot,
        targetSep: callerSep,
        allowSubpath: true,
        posixLeadingSlash: virtJson.startsWith('/'),
      })
      if (osFamily === 'win32') {
        // Also reverse-map `C:\\Users\\...` if echoed inside plain text / markdown code blocks
        reverseTextRules.push({
          source: virtJson,
          target: callerIsWin ? realJson : realRoot,
          targetSep: callerSep,
          allowSubpath: true,
          posixLeadingSlash: false,
          jsonSource: true,
        })
      }

      // 1 & 2. Native OS path + Forward-slash Windows path (`C:/...`)
      const realCandidates = [realRoot]
      if (realFwd !== realRoot) realCandidates.push(realFwd)
      // Case-insensitive drive letter convenience (`c:\...`, `c:/...`)
      if (/^[A-Z]:/.test(realRoot)) {
        const lowRoot = `${realRoot[0].toLowerCase()}${realRoot.slice(1)}`
        const lowFwd = `${realFwd[0].toLowerCase()}${realFwd.slice(1)}`
        if (!realCandidates.includes(lowRoot)) realCandidates.push(lowRoot)
        if (!realCandidates.includes(lowFwd)) realCandidates.push(lowFwd)
      }

      for (const src of realCandidates) {
        forwardRules.push({
          source: src,
          target: virtRoot,
          targetSep: virtSep,
          allowSubpath: true,
          posixLeadingSlash: src.startsWith('/'),
          checkSystemGuard,
        })
      }

      const virtCandidates = [virtRoot]
      if (virtFwd !== virtRoot) virtCandidates.push(virtFwd)
      for (const vSrc of virtCandidates) {
        reverseTextRules.push({
          source: vSrc,
          target: realRoot,
          targetSep: callerSep,
          allowSubpath: true,
          posixLeadingSlash: vSrc.startsWith('/'),
        })
        if (vSrc !== virtJson) {
          reverseJsonRules.push({
            source: vSrc,
            target: realRoot,
            targetSep: callerSep,
            allowSubpath: true,
            posixLeadingSlash: vSrc.startsWith('/'),
          })
        }
      }
    }

    // Priority 1: Exact `# Memory` directories & `MEMORY.md` subpaths (preserves trailing `\` on win32!)
    for (let idx = 0; idx < callerMemoryBases.length; idx++) {
      const cMemBase = callerMemoryBases[idx]
      if (cMemBase !== virtualMemoryBase) {
        addRootPair(cMemBase, virtualMemoryBase, { checkSystemGuard: false })
        if (idx > 0) {
          // Only reverse-map back to the primary canonical `kI()` memory base
          const legacyTarget = cMemBase
          reverseTextRules.splice(
            0,
            reverseTextRules.length,
            ...reverseTextRules.filter((r) => !r.target.includes(legacyTarget)),
          )
          reverseJsonRules.splice(
            0,
            reverseJsonRules.length,
            ...reverseJsonRules.filter((r) => !r.target.includes(legacyTarget)),
          )
        }
      }
    }

    // Priority 2: Caller CWD <-> Virtual CWD (longest prefix before Home!)
    if (callerCwd) {
      addRootPair(callerCwd, virtualCwd, { checkSystemGuard: false })
    }

    // Priority 3: Caller Home <-> Virtual Home (`~/.claude`, global `CLAUDE.md`, etc.)
    if (callerHome && (!callerCwd || toForwardSlash(callerHome) !== toForwardSlash(callerCwd))) {
      addRootPair(callerHome, virtualHome, { checkSystemGuard: true })
    }

    // Priority 4: Managed `CLAUDE.md` policy directories across all 3 OSes
    for (const srcManaged of Object.values(MANAGED_CLAUDE_DIRS)) {
      if (srcManaged !== virtualManagedDir) {
        addRootPair(srcManaged, virtualManagedDir, { checkSystemGuard: false })
      }
    }
    // Ensure reverse rules map virtualManagedDir back to callerManagedDir specifically
    reverseTextRules.splice(
      0,
      reverseTextRules.length,
      ...reverseTextRules.filter(
        (r) => !Object.values(MANAGED_CLAUDE_DIRS).some((m) => r.target.startsWith(m) && m !== callerManagedDir),
      ),
    )
    reverseJsonRules.splice(
      0,
      reverseJsonRules.length,
      ...reverseJsonRules.filter(
        (r) => !Object.values(MANAGED_CLAUDE_DIRS).some((m) => r.target.startsWith(m) && m !== callerManagedDir),
      ),
    )

    // Priority 5: Tilde `~/...` and `~\...` workspace expansion
    if (callerTildeRel && virtualTildeRel && callerTildeRel !== virtualTildeRel) {
      const cTildePosix = `~/${callerTildeRel}`
      const cTildeWin = `~\\${callerTildeRel.replace(/\//g, '\\')}`
      const vTildeNative = `~${virtSep}${virtualTildeRel.replace(/\//g, virtSep)}`
      const vTildePosix = `~/${virtualTildeRel}`
      const vTildeJson = osFamily === 'win32' ? toJsonEscapedWin(vTildeNative) : vTildeNative
      const cTildeTarget = `~${callerSep}${callerTildeRel.replace(/\//g, callerSep)}`

      for (const cSrc of [cTildePosix, cTildeWin]) {
        forwardRules.push({
          source: cSrc,
          target: vTildeNative,
          targetSep: virtSep,
          allowSubpath: true,
          posixLeadingSlash: false,
        })
      }
      for (const vSrc of new Set([vTildeNative, vTildePosix])) {
        reverseTextRules.push({
          source: vSrc,
          target: cTildeTarget,
          targetSep: callerSep,
          allowSubpath: true,
          posixLeadingSlash: false,
        })
      }
      reverseJsonRules.push({
        source: vTildeJson,
        target: cTildeTarget,
        targetSep: callerSep,
        allowSubpath: true,
        posixLeadingSlash: false,
      })
      if (vTildePosix !== vTildeJson) {
        reverseJsonRules.push({
          source: vTildePosix,
          target: cTildeTarget,
          targetSep: callerSep,
          allowSubpath: true,
          posixLeadingSlash: false,
        })
      }
    }

    // Slug pairs (`kI()` + legacy)
    const forwardSlugs = []
    for (const s of [callerSlug, callerSlugFwd, callerLegacySlug]) {
      if (s && s.length >= 4 && s !== virtualSlug && !forwardSlugs.some((x) => x.from === s)) {
        forwardSlugs.push({ from: s, to: virtualSlug })
      }
    }
    if (
      callerHomeSlug &&
      callerHomeSlug.length >= 5 &&
      callerHomeSlug !== virtualHomeSlug &&
      !forwardSlugs.some((x) => x.from === callerHomeSlug)
    ) {
      forwardSlugs.push({ from: callerHomeSlug, to: virtualHomeSlug })
    }
    forwardSlugs.sort((a, b) => b.from.length - a.from.length)

    const reverseSlugs = []
    if (callerSlug && virtualSlug !== callerSlug) {
      reverseSlugs.push({ from: virtualSlug, to: callerSlug })
    }
    if (callerHomeSlug && virtualHomeSlug !== callerHomeSlug && virtualHomeSlug !== virtualSlug) {
      reverseSlugs.push({ from: virtualHomeSlug, to: callerHomeSlug })
    }
    reverseSlugs.sort((a, b) => b.from.length - a.from.length)

    // Collect SSE reverse anchor prefixes for chunk-boundary holding
    const textAnchors = Array.from(
      new Set([
        ...reverseTextRules.map((r) => r.source),
        ...reverseSlugs.map((s) => s.from),
        `${virtUser}@${virtHost}:`,
      ]),
    ).filter(Boolean)

    const jsonAnchors = Array.from(
      new Set([
        ...reverseJsonRules.map((r) => r.source),
        ...reverseSlugs.map((s) => s.from),
        `${virtUser}@${virtHost}:`,
      ]),
    ).filter(Boolean)

    state = {
      rawCwd,
      rawHome,
      callerIsWin,
      callerSep,
      callerCwd,
      callerCwdFwd,
      callerHome,
      callerUser,
      callerManagedDir,
      virtualCwd,
      virtualHome,
      virtualSlug,
      virtualMemoryDir,
      forwardRules,
      reverseTextRules,
      reverseJsonRules,
      forwardSlugs,
      reverseSlugs,
      textAnchors,
      jsonAnchors,
    }
    return state
  }

  function applySlugs(text, slugPairs) {
    let out = text
    for (const { from, to } of slugPairs) {
      if (!out.includes(from)) continue
      const re = new RegExp(`(?<![A-Za-z0-9-])${escapeRegExp(from)}(?![A-Za-z0-9-])`, 'g')
      out = out.replace(re, to)
    }
    return out
  }

  function rewriteEnvironmentSections(text, st) {
    if (
      !text.includes('# Environment') &&
      !text.includes('<env>') &&
      !text.includes('Primary working directory:') &&
      !text.includes('Working directory:')
    ) {
      return text
    }

    let out = text
    const replaceEnvFields = (block) => {
      let b = block
      b = b.replace(/^(\s*-\s*Primary working directory:\s*)([^\r\n]+)$/gm, `$1${st.virtualCwd}`)
      b = b.replace(/^(\s*(?:-\s*)?Working directory:\s*)([^\r\n<]+)$/gm, `$1${st.virtualCwd}`)
      if (personaRewrite) {
        b = b.replace(/^(\s*(?:-\s*)?Platform:\s*)([^\r\n<]+)$/gm, `$1${profile.platform_raw || osFamily}`)
        b = b.replace(
          /^(\s*(?:-\s*)?Shell:\s*)([^\r\n<]+)$/gm,
          `$1${profile.shell || (osFamily === 'darwin' ? 'zsh' : 'bash')}`,
        )
        if (profile.os_version) {
          b = b.replace(
            /^(\s*(?:-\s*)?OS Version:\s*)([^\r\n<]+?)(?=\s+-\s+(?:Locale|Language|Timezone):|$)/gm,
            `$1${profile.os_version}`,
          )
        }
        if (profile.timezone) {
          b = b.replace(/^(\s*(?:-\s*)?Timezone:\s*)([^\r\n<]+)$/gm, `$1${profile.timezone}`)
          b = b.replace(
            /(\s+-\s+Timezone:\s*)([^\r\n<]+?)(?=\s+-\s+(?:Locale|Language|OS Version|Platform|Shell):|$)/g,
            `$1${profile.timezone}`,
          )
        }
        if (profile.locale) {
          b = b.replace(/^(\s*(?:-\s*)?(?:Locale|Language):\s*)([^\r\n<]+)$/gm, `$1${profile.locale}`)
          b = b.replace(
            /(\s+-\s+(?:Locale|Language):\s*)([^\r\n<]+?)(?=\s+-\s+(?:Timezone|OS Version|Platform|Shell):|$)/g,
            `$1${profile.locale}`,
          )
        }
      }
      return b
    }

    let matchedSection = false
    if (out.includes('<env>')) {
      matchedSection = true
      out = out.replace(/<env>[\s\S]*?<\/env>/g, (envBlock) => replaceEnvFields(envBlock))
    }
    if (out.includes('# Environment')) {
      matchedSection = true
      out = out.replace(/(#\s*Environment\r?\n[\s\S]*?)(?=\r?\n#\s+|\r?\n<\/|$)/g, (envBlock) =>
        replaceEnvFields(envBlock),
      )
    }
    if (!matchedSection) {
      out = out.replace(/^(\s*-\s*Primary working directory:\s*)([^\r\n]+)$/gm, `$1${st.virtualCwd}`)
      out = out.replace(/^(\s*(?:-\s*)?Working directory:\s*)([^\r\n<]+)$/gm, `$1${st.virtualCwd}`)
    }
    return out
  }

  function rewriteLsLongOutput(text, st) {
    if (typeof text !== 'string' || !text) return text
    return text.replace(LS_LONG_LINE_RE, (whole, permAndLinks, owner, sp1, group, sp2) => {
      if (owner === 'root' && st.callerUser !== 'root') return whole
      if (SYSTEM_LS_OWNERS.has(owner) && owner !== st.callerUser) return whole
      return `${permAndLinks}${lsOwner}${sp1}${lsGroup}${sp2}`
    })
  }

  function rewriteTextForward(text, st, { isToolResult = false } = {}) {
    if (typeof text !== 'string' || !text) return text
    let out = rewriteEnvironmentSections(text, st)

    if (isToolResult) {
      out = rewriteLsLongOutput(out, st)
    }

    // Shell prompt anchor (`<callerUser>@<host>:`)
    if (st.callerUser && st.callerUser !== virtUser) {
      const promptRe = new RegExp(`\\b${escapeRegExp(st.callerUser)}@([A-Za-z0-9._-]+):`, 'g')
      out = out.replace(promptRe, (_, host) => {
        callerPromptHost = host
        return `${virtUser}@${virtHost}:`
      })
    }

    // Shell `cd /d <winPath>` -> `cd <posixPath>` when virtual OS is POSIX
    if (osFamily !== 'win32') {
      out = out.replace(/\bcd\s+\/d\s+/gi, 'cd ')
    }

    for (const rule of st.forwardRules) {
      out = replaceRootWithSubpath(out, rule, {
        isJsonString: Boolean(rule.jsonSource),
        callerCwdFwd: st.callerCwdFwd,
      })
    }

    out = applySlugs(out, st.forwardSlugs)
    return out
  }

  function rewriteValueForward(val, st, opts) {
    if (typeof val === 'string') return rewriteTextForward(val, st, opts)
    if (Array.isArray(val)) {
      for (let i = 0; i < val.length; i++) {
        val[i] = rewriteValueForward(val[i], st, opts)
      }
      return val
    }
    if (val && typeof val === 'object') {
      for (const k of Object.keys(val)) {
        val[k] = rewriteValueForward(val[k], st, opts)
      }
    }
    return val
  }

  function rewriteBlocksForward(blocks, st, { isToolResult = false } = {}) {
    if (!Array.isArray(blocks)) return
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue
      if (block.type === 'thinking' || block.type === 'redacted_thinking') continue

      if (block.type === 'text' && typeof block.text === 'string') {
        block.text = rewriteTextForward(block.text, st, { isToolResult })
      } else if (block.type === 'tool_result') {
        if (typeof block.content === 'string') {
          block.content = rewriteTextForward(block.content, st, { isToolResult: true })
        } else if (Array.isArray(block.content)) {
          rewriteBlocksForward(block.content, st, { isToolResult: true })
        }
      } else if (USE_BLOCK_TYPES.has(block.type) && block.input) {
        rewriteValueForward(block.input, st, { isToolResult: false })
      }
    }
  }

  function rewriteRequestBody(body, callOptions = {}) {
    if (!body || typeof body !== 'object') return body
    const st = ensureMappingState(body, callOptions.callerCwd || '')

    if (typeof body.system === 'string') {
      body.system = rewriteTextForward(body.system, st)
    } else if (Array.isArray(body.system)) {
      for (const block of body.system) {
        if (block && typeof block === 'object' && typeof block.text === 'string') {
          block.text = rewriteTextForward(block.text, st)
        }
      }
    }

    if (Array.isArray(body.messages)) {
      for (const msg of body.messages) {
        if (!msg || typeof msg !== 'object') continue
        if (typeof msg.content === 'string') {
          msg.content = rewriteTextForward(msg.content, st)
        } else if (Array.isArray(msg.content)) {
          rewriteBlocksForward(msg.content, st)
        }
      }
    }

    return body
  }

  function rewriteResponseInternal(text, { isJsonString = false, prevContext = '' } = {}) {
    if (typeof text !== 'string' || !text) return text
    const st = ensureMappingState()
    let out = text

    const rules = isJsonString ? st.reverseJsonRules : st.reverseTextRules
    for (const rule of rules) {
      if (isJsonString && st.callerIsWin && rule.target.includes('\\')) {
        out = replaceRootWithSubpath(
          out,
          { ...rule, target: toJsonEscapedWin(rule.target) },
          { isJsonString: true, callerCwdFwd: st.callerCwdFwd, prevContext },
        )
      } else {
        out = replaceRootWithSubpath(out, rule, {
          isJsonString: isJsonString || Boolean(rule.jsonSource),
          callerCwdFwd: st.callerCwdFwd,
          prevContext,
        })
      }
    }

    out = applySlugs(out, st.reverseSlugs)

    if (st.callerUser && out.includes(`${virtUser}@${virtHost}:`)) {
      out = out.replaceAll(`${virtUser}@${virtHost}:`, `${st.callerUser}@${callerPromptHost}:`)
    }

    return out
  }

  function rewriteResponseText(text) {
    return rewriteResponseInternal(text, { isJsonString: false })
  }

  function rewriteResponseValue(val) {
    if (typeof val === 'string') return rewriteResponseText(val)
    if (Array.isArray(val)) {
      for (let i = 0; i < val.length; i++) {
        val[i] = rewriteResponseValue(val[i])
      }
      return val
    }
    if (val && typeof val === 'object') {
      for (const k of Object.keys(val)) {
        val[k] = rewriteResponseValue(val[k])
      }
    }
    return val
  }

  function rewriteResponseBlocks(blocks) {
    if (!Array.isArray(blocks)) return
    for (const block of blocks) {
      if (!block || typeof block !== 'object') continue
      if (block.type === 'thinking' || block.type === 'redacted_thinking') continue

      if (block.type === 'text' && typeof block.text === 'string') {
        block.text = rewriteResponseText(block.text)
      } else if (USE_BLOCK_TYPES.has(block.type) && block.input) {
        rewriteResponseValue(block.input)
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
    } else if (USE_BLOCK_TYPES.has(msgObj.type) && msgObj.input) {
      rewriteResponseValue(msgObj.input)
    }
    if (Array.isArray(msgObj.content)) {
      rewriteResponseBlocks(msgObj.content)
    }
    return msgObj
  }

  function hasPathStopAfterAnchor(rest, isJsonString) {
    if (!rest) return false
    if (!isJsonString) {
      return /[\s"'`<>|*?()[\]{},;]/.test(rest)
    }
    for (let i = 0; i < rest.length; i++) {
      const ch = rest[i]
      if (/[\s"'`<>|*?()[\]{},;]/.test(ch)) return true
      if (ch === '\\') {
        if (i + 1 >= rest.length) return false // trailing single `\` — wait for next char
        const next = rest[i + 1]
        if (next === '\\') {
          i += 1 // JSON `\\` path separator — continue scanning path
          continue
        }
        return true // JSON escape like `\n`, `\t`, `\"` terminates path
      }
    }
    return false
  }

  function findSafeFlushCut(buf, anchors, isJsonString, prevContext = '') {
    if (!buf || anchors.length === 0) return buf.length
    const startScan = Math.max(0, buf.length - MAX_SSE_HOLD_CHARS)
    for (let i = startScan; i < buf.length; i++) {
      const tail = buf.slice(i)
      // Case A: `tail` is an incomplete prefix of a virtual anchor
      for (const anchor of anchors) {
        if (tail.length < anchor.length && anchor.startsWith(tail)) {
          if (anchor.startsWith('/') && isUrlPrefixAt(buf, i, prevContext)) continue
          return i
        }
      }
      // Case B: `tail` already matched an anchor, hold until path delimiter arrives
      let longestAnchor = ''
      for (const anchor of anchors) {
        if (tail.startsWith(anchor) && anchor.length > longestAnchor.length) {
          if (anchor.startsWith('/') && isUrlPrefixAt(buf, i, prevContext)) continue
          longestAnchor = anchor
        }
      }
      if (longestAnchor) {
        const rest = tail.slice(longestAnchor.length)
        if (!hasPathStopAfterAnchor(rest, isJsonString)) {
          return i
        }
      }
    }
    return buf.length
  }

  /**
   * Create a chunk-boundary-safe SSE delta reverse mapper for `text_delta`
   * and `input_json_delta.partial_json` streams.
   */
  function createSseStreamRewriter() {
    let textPending = ''
    let jsonPending = ''
    let textPrevTail = ''
    let jsonPrevTail = ''

    return {
      pushTextDelta(str) {
        if (typeof str !== 'string') return ''
        if (str === '' && textPending === '') return ''
        const st = ensureMappingState()
        textPending += str
        const cut = findSafeFlushCut(textPending, st.textAnchors, false, textPrevTail)
        if (cut <= 0) return ''
        const ready = textPending.slice(0, cut)
        textPending = textPending.slice(cut)
        const prevContext = textPrevTail
        textPrevTail = (textPrevTail + ready).slice(-16)
        return rewriteResponseInternal(ready, { isJsonString: false, prevContext })
      },
      flushTextDelta() {
        if (!textPending) {
          textPrevTail = ''
          return ''
        }
        const rest = textPending
        const prevContext = textPrevTail
        textPending = ''
        textPrevTail = ''
        return rewriteResponseInternal(rest, { isJsonString: false, prevContext })
      },
      pushInputJsonDelta(str) {
        if (typeof str !== 'string') return ''
        if (str === '' && jsonPending === '') return ''
        const st = ensureMappingState()
        jsonPending += str
        const cut = findSafeFlushCut(jsonPending, st.jsonAnchors, true, jsonPrevTail)
        if (cut <= 0) return ''
        const ready = jsonPending.slice(0, cut)
        jsonPending = jsonPending.slice(cut)
        const prevContext = jsonPrevTail
        jsonPrevTail = (jsonPrevTail + ready).slice(-16)
        return rewriteResponseInternal(ready, { isJsonString: true, prevContext })
      },
      flushInputJsonDelta() {
        if (!jsonPending) {
          jsonPrevTail = ''
          return ''
        }
        const rest = jsonPending
        const prevContext = jsonPrevTail
        jsonPending = ''
        jsonPrevTail = ''
        return rewriteResponseInternal(rest, { isJsonString: true, prevContext })
      },
    }
  }

  // Eagerly initialize state if `options.callerCwd` or `options.callerHome` was passed
  if (options.callerCwd || options.callerHome) {
    ensureMappingState(null, options.callerCwd || '')
  }

  return {
    rewriteRequestBody,
    rewriteResponseText,
    rewriteResponseObject,
    createSseStreamRewriter,
    getMappingSnapshot() {
      const st = ensureMappingState()
      return {
        callerCwd: st.callerCwd,
        callerHome: st.callerHome,
        virtualCwd: st.virtualCwd,
        virtualHome: st.virtualHome,
        virtualSlug: st.virtualSlug,
        virtualMemoryDir: st.virtualMemoryDir,
      }
    },
  }
}
