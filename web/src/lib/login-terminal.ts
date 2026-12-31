export type LoginAuthProvider = 'claude' | 'gemini'

export function isGeminiOfficialLogin(
  officialLogin: boolean | undefined,
  provider: LoginAuthProvider
): boolean {
  return officialLogin === true && provider === 'gemini'
}

const AUTH_URL =
  /https:\/\/(?:claude\.com\/cai|claude\.ai|platform\.claude\.com)\/oauth\/authorize\?[^\s\p{Cc}<>"']+/gu
const GEMINI_AUTH_URL =
  /https:\/\/accounts\.google\.com\/o\/oauth2(?:\/v2)?\/auth\?[^\s\p{Cc}<>"']+/gu
// eslint-disable-next-line no-control-regex
const OSC8_LINK = /\x1b\]8;[^;\x07\x1b]*;([^\x07\x1b]+)(?:\x07|\x1b\\)/g
// eslint-disable-next-line no-control-regex
const ANSI_CSI = /\x1b\[[0-?]*[ -/]*[@-~]/g
const SHORT_AUTH_TOKEN = /^[A-Za-z0-9_-]{44,}$/
const CALLBACK_ORIGINS: Record<string, true> = {
  'https://platform.claude.com': true,
  'https://console.anthropic.com': true,
}
const CODE_PART = /^[A-Za-z0-9._~+/%=-]+$/
const URL_TAIL = 4096
export const OFFICIAL_LOGIN_MIN_ROWS = 200
export const GEMINI_AUTH_LINK_TIMEOUT_MS = 30_000

export function loginTerminalRows(
  rows: number,
  officialLogin: boolean | undefined,
  provider: LoginAuthProvider = 'claude'
): number {
  return isGeminiOfficialLogin(officialLogin, provider)
    ? Math.max(rows, OFFICIAL_LOGIN_MIN_ROWS)
    : rows
}

export function geminiAuthWaitMessage(
  connected: boolean,
  timedOut: boolean
): string {
  if (!connected) return '正在连接 agy CLI 授权终端…'
  if (timedOut) {
    return `agy CLI 已连接，但 ${GEMINI_AUTH_LINK_TIMEOUT_MS / 1000} 秒内没有输出 Google 授权链接。请点击“重启终端”生成新链接。`
  }
  return '正在等待 agy CLI 终端输出 Google 授权链接…'
}

function isAllowedAuthOriginPath(
  parsed: URL,
  provider: LoginAuthProvider = 'claude'
): boolean {
  if (parsed.username || parsed.password) return false
  if (provider === 'gemini') {
    return (
      parsed.origin === 'https://accounts.google.com' &&
      (parsed.pathname === '/o/oauth2/auth' ||
        parsed.pathname === '/o/oauth2/v2/auth')
    )
  }
  if (
    parsed.origin === 'https://claude.com' &&
    parsed.pathname === '/cai/oauth/authorize'
  ) {
    return true
  }
  return (
    (parsed.origin === 'https://claude.ai' ||
      parsed.origin === 'https://platform.claude.com') &&
    parsed.pathname === '/oauth/authorize'
  )
}

function isValidAuthUrl(
  candidate: string,
  provider: LoginAuthProvider = 'claude'
): boolean {
  if (!candidate || /[\s\p{Cc}<>"']/u.test(candidate)) return false
  let parsed: URL
  try {
    parsed = new URL(candidate)
  } catch {
    return false
  }
  if (!isAllowedAuthOriginPath(parsed, provider)) return false
  if (provider === 'gemini') {
    return Boolean(
      !parsed.hash &&
      parsed.searchParams.get('redirect_uri') ===
        'https://antigravity.google/oauth-callback' &&
      parsed.searchParams.get('response_type') === 'code' &&
      parsed.searchParams.get('state') &&
      parsed.searchParams.get('code_challenge')
    )
  }
  if (parsed.searchParams.get('state')) return true
  const firstToken = parsed.search.slice(1).split('&')[0] || ''
  return !firstToken.includes('=') && SHORT_AUTH_TOKEN.test(firstToken)
}

/** The manual authorize URL Claude or Gemini CLI prints or copies. */
export function loginAuthUrl(
  raw = '',
  complete = true,
  provider: LoginAuthProvider = 'claude'
): string {
  const text = raw.replace(/&\r?\n[ \t]*(?=[\w-]+=)/g, '&')
  let oscUrl = ''
  for (const match of text.matchAll(OSC8_LINK)) {
    const candidate = match[1]
    if (isValidAuthUrl(candidate, provider)) oscUrl = candidate
  }
  if (oscUrl) return oscUrl

  const plain = text
    .replace(ANSI_CSI, '')
    .replace(/&\r?\n[ \t]*(?=[\w-]+=)/g, '&')
  const pattern = provider === 'gemini' ? GEMINI_AUTH_URL : AUTH_URL
  let url = ''
  for (const match of plain.matchAll(pattern)) {
    // A WebSocket boundary is not a URL boundary. Wait for the next chunk.
    if (!complete && (match.index ?? 0) + match[0].length === plain.length)
      continue
    const candidate = match[0].replace(/[)\]}>.,]+$/, '')
    if (!isValidAuthUrl(candidate, provider)) continue
    url = candidate
  }
  return url
}

/** Normalize an authorization code or callback URL for Claude (`code#state`) or Gemini (`code`). */
export function loginAuthCode(
  raw = '',
  provider: LoginAuthProvider = 'claude'
): string {
  const text = raw.trim()
  if (provider === 'gemini') {
    if (!text) return ''
    if (/^https?:\/\//i.test(text)) {
      if (/[\s\p{Cc}]/u.test(text)) return ''
      let url: URL
      try {
        url = new URL(text)
      } catch {
        return ''
      }
      if (
        url.username ||
        url.password ||
        url.searchParams.has('error') ||
        url.searchParams.getAll('code').length !== 1
      ) {
        return ''
      }
      const code = url.searchParams.get('code')?.trim() || ''
      return code && code.length <= 2048 && CODE_PART.test(code) ? code : ''
    }
    if (text.includes('code=')) {
      const params = new URLSearchParams(
        text.includes('?') ? text.slice(text.indexOf('?') + 1) : text
      )
      if (!params.has('error') && params.getAll('code').length === 1) {
        const code = params.get('code')?.trim() || ''
        if (code && code.length <= 2048 && CODE_PART.test(code)) return code
      }
      return ''
    }
    return text.length >= 4 && text.length <= 2048 && CODE_PART.test(text)
      ? text
      : ''
  }
  let code: string | undefined | null
  let state: string | undefined | null
  if (/^https:\/\//i.test(text)) {
    if (/[\s\p{Cc}]/u.test(text)) return ''
    let url: URL
    try {
      url = new URL(text)
    } catch {
      return ''
    }
    if (
      !Object.prototype.hasOwnProperty.call(CALLBACK_ORIGINS, url.origin) ||
      url.pathname !== '/oauth/code/callback' ||
      url.username ||
      url.password ||
      url.hash ||
      url.searchParams.has('error') ||
      url.searchParams.getAll('code').length !== 1 ||
      url.searchParams.getAll('state').length !== 1
    ) {
      return ''
    }
    code = url.searchParams.get('code')
    state = url.searchParams.get('state')
  } else {
    const parts = text.split('#')
    if (parts.length !== 2) return ''
    code = parts[0]
    state = parts[1]
  }
  return code && state && CODE_PART.test(code) && CODE_PART.test(state)
    ? `${code}#${state}`
    : ''
}

/** Build one terminal frame for a pasted authorization code and its submit key. */
export function loginTerminalInput(raw = ''): string {
  const value = raw.replace(/[\r\n]+$/, '')
  return value ? `${value}\r` : ''
}

export type TerminalPastePlan =
  | { kind: 'gemini-frame'; input: string }
  | { kind: 'xterm-paste'; text: string; submit: '\r'; focus: boolean }

/** Keep Claude and ordinary terminals on xterm's bracketed-paste path. */
export function terminalPastePlan(
  raw: string,
  officialLogin: boolean | undefined,
  provider: LoginAuthProvider
): TerminalPastePlan | null {
  const value = String(raw || '')
  if (!value) return null
  if (isGeminiOfficialLogin(officialLogin, provider)) {
    const input = loginTerminalInput(value)
    return input ? { kind: 'gemini-frame', input } : null
  }
  return {
    kind: 'xterm-paste',
    text: value.replace(/[\r\n]+$/, ''),
    submit: '\r',
    focus: !officialLogin,
  }
}

/** Bound the amount of output held while waiting for a partial authorize URL. */
export function captureLoginAuthUrl(
  previous = '',
  chunk = '',
  provider: LoginAuthProvider = 'claude'
): { url: string; pending: string } {
  const text = previous + chunk
  return {
    url: loginAuthUrl(text, false, provider),
    pending: text.slice(-URL_TAIL),
  }
}

export type LoginCommit = {
  official_cc_bootstrap?: { scheduled?: boolean; reason?: string } | null
  environment?: Record<string, unknown> | null
}

type TerminalFrame =
  | { t: 'pong' }
  | { t: 'exit'; code?: number | null }
  | { t: 'error'; message: string }
  | { t: 'login'; result: LoginCommit }

/** Only an explicit successful login frame confirms a committed credential. */
export function parseTerminalFrame(raw: string): TerminalFrame | null {
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch {
    return null
  }
  if (!value || typeof value !== 'object' || !('t' in value)) return null
  if (value.t === 'pong') return { t: 'pong' }
  if (value.t === 'error') {
    return {
      t: 'error',
      message:
        'message' in value && typeof value.message === 'string' && value.message
          ? value.message
          : '终端错误',
    }
  }
  if (value.t === 'exit') {
    return {
      t: 'exit',
      code:
        'code' in value && typeof value.code === 'number' ? value.code : null,
    }
  }
  if (value.t !== 'login' || !('ok' in value) || value.ok !== true) return null
  const environment =
    'environment' in value &&
    value.environment &&
    typeof value.environment === 'object' &&
    !Array.isArray(value.environment)
      ? (value.environment as Record<string, unknown>)
      : undefined
  const bootstrap =
    'official_cc_bootstrap' in value ? value.official_cc_bootstrap : undefined
  if (bootstrap === null) {
    return {
      t: 'login',
      result: {
        official_cc_bootstrap: null,
        ...(environment !== undefined ? { environment } : {}),
      },
    }
  }
  if (!bootstrap || typeof bootstrap !== 'object') {
    return {
      t: 'login',
      result: environment !== undefined ? { environment } : {},
    }
  }
  return {
    t: 'login',
    result: {
      ...(environment !== undefined ? { environment } : {}),
      official_cc_bootstrap: {
        ...('scheduled' in bootstrap && typeof bootstrap.scheduled === 'boolean'
          ? { scheduled: bootstrap.scheduled }
          : {}),
        ...('reason' in bootstrap && typeof bootstrap.reason === 'string'
          ? { reason: bootstrap.reason }
          : {}),
      },
    },
  }
}

/** Format WebSocket close diagnostics without exposing raw protocol internals. */
export function formatTerminalCloseNote(
  event: { code?: number; reason?: string; wasClean?: boolean },
  officialLogin = false
): string {
  const code =
    typeof event.code === 'number' && event.code > 0 ? event.code : null
  const reason = typeof event.reason === 'string' ? event.reason.trim() : ''
  const detail =
    code !== null
      ? reason
        ? `code ${code}：${reason}`
        : `code ${code}`
      : reason
  if (officialLogin) {
    const base = event.wasClean ? '授权未确认' : '终端连接中断，请重新连接'
    return detail ? `${base}（${detail}）` : base
  }
  if (!event.wasClean) {
    return detail ? `终端连接中断（${detail}）` : '终端连接中断'
  }
  if (code !== null && code !== 1000) return detail
  return reason
}

export type ReconnectableSocket = {
  readyState: number
  close: () => void
  addEventListener?: (
    type: 'close',
    listener: () => void,
    options?: { once?: boolean }
  ) => void
  removeEventListener?: (type: 'close', listener: () => void) => void
}

const WS_CONNECTING = 0
const WS_OPEN = 1
const WS_CLOSING = 2
const WS_RECONNECT_CLOSE_TIMEOUT_MS = 1500

/**
 * Close an active/connecting terminal WebSocket and wait for its `close` event
 * (with a bounded timeout fallback) before advancing the terminal session.
 */
export function reconnectTerminalSocket({
  socket,
  isMounted,
  onBeforeReconnect,
  onReconnect,
  timeoutMs = WS_RECONNECT_CLOSE_TIMEOUT_MS,
}: {
  socket: ReconnectableSocket | null
  isMounted?: () => boolean
  onBeforeReconnect?: () => void
  onReconnect: () => void
  timeoutMs?: number
}): () => void {
  onBeforeReconnect?.()
  if (
    !socket ||
    (socket.readyState !== WS_CONNECTING &&
      socket.readyState !== WS_OPEN &&
      socket.readyState !== WS_CLOSING)
  ) {
    if (!isMounted || isMounted()) onReconnect()
    return () => {}
  }

  let settled = false
  let timer: ReturnType<typeof setTimeout> | null = null

  const cancel = () => {
    if (settled) return
    settled = true
    if (timer !== null) {
      clearTimeout(timer)
      timer = null
    }
    socket.removeEventListener?.('close', finish)
  }

  const finish = () => {
    if (settled) return
    cancel()
    if (!isMounted || isMounted()) onReconnect()
  }

  socket.addEventListener?.('close', finish, { once: true })
  timer = setTimeout(finish, timeoutMs)

  if (socket.readyState === WS_CONNECTING || socket.readyState === WS_OPEN) {
    try {
      socket.close()
    } catch {
      finish()
    }
  }

  return cancel
}
