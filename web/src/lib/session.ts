const LS_TOKEN = 'kin_console_token'
const LS_USER = 'kin_console_user'
const LS_BASE = 'kin_api_base'
const COOKIE = 'kin_panel_token'

export { LS_TOKEN, LS_USER, LS_BASE, COOKIE }

export function sameOriginPanel(host = location.hostname): boolean {
  return /^kin\.fkcodex\.com$/i.test(host || '')
}

export function apiBase(): string {
  const host = location.hostname || ''
  if (sameOriginPanel(host)) return ''
  const saved = (localStorage.getItem(LS_BASE) || '').replace(/\/$/, '')
  if (saved) return saved
  // No saved base: talk to the backend that served this page.
  return ''
}

export function setApiBase(base: string) {
  const trimmed = base.trim().replace(/\/$/, '')
  if (sameOriginPanel() || !trimmed) {
    localStorage.removeItem(LS_BASE)
    return
  }
  localStorage.setItem(LS_BASE, trimmed)
}

function clearClientCookie(name: string) {
  document.cookie = `${name}=; Path=/; Max-Age=0; SameSite=Lax`
}

export function sessionToken(): string {
  return (localStorage.getItem(LS_TOKEN) || '').trim()
}

export function hasSession(): boolean {
  return Boolean(sessionToken())
}

type PanelSessionExpiredListener = () => void
const panelSessionExpiredListeners = new Set<PanelSessionExpiredListener>()
let panelSessionExpiredHandled = false

type PanelSessionChangedListener = () => void
const panelSessionChangedListeners = new Set<PanelSessionChangedListener>()
let currentSessionEpoch = 0

function bumpSessionEpoch() {
  currentSessionEpoch += 1
  for (const listener of panelSessionChangedListeners) listener()
}

/** Monotonic counter incremented on every login, logout, or session change. */
export function sessionEpoch(): number {
  return currentSessionEpoch
}

/** Register handler invoked whenever the panel session token changes or clears. */
export function onPanelSessionChanged(listener: PanelSessionChangedListener) {
  panelSessionChangedListeners.add(listener)
  return () => panelSessionChangedListeners.delete(listener)
}

/** Register UI handler: toast + redirect after panel 401 (see panelFetch). */
export function onPanelSessionExpired(listener: PanelSessionExpiredListener) {
  panelSessionExpiredListeners.add(listener)
  return () => panelSessionExpiredListeners.delete(listener)
}

export function expirePanelSession() {
  if (panelSessionExpiredHandled) return
  panelSessionExpiredHandled = true
  clearSession()
  for (const listener of panelSessionExpiredListeners) listener()
}

export function setSession(token: string, user?: string) {
  const prev = sessionToken()
  const prevUser = storedUser()
  const next = token.trim()
  clearClientCookie(COOKIE)
  clearClientCookie('kin_console_token')
  if (token) {
    panelSessionExpiredHandled = false
    localStorage.setItem(LS_TOKEN, token)
  } else localStorage.removeItem(LS_TOKEN)
  if (user) localStorage.setItem(LS_USER, user)
  else if (user === '') localStorage.removeItem(LS_USER)
  if (prev !== next || (user !== undefined && prevUser !== user)) {
    bumpSessionEpoch()
  }
}

export function clearSession() {
  localStorage.removeItem(LS_TOKEN)
  localStorage.removeItem(LS_USER)
  clearClientCookie(COOKIE)
  clearClientCookie('kin_console_token')
  bumpSessionEpoch()
}

export function storedUser(): string {
  return localStorage.getItem(LS_USER) || ''
}
