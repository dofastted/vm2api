const LS_TOKEN = 'kin_console_token'
const LS_USER = 'kin_console_user'
const LS_BASE = 'kin_api_base'
const LS_SESSION_SYNC = 'kin_panel_session_sync'
const COOKIE = 'kin_panel_token'
const PANEL_SESSION_CHANNEL = 'kin_panel_session'

export {
  LS_TOKEN,
  LS_USER,
  LS_BASE,
  LS_SESSION_SYNC,
  COOKIE,
  PANEL_SESSION_CHANNEL,
}

export type PanelSessionEventType = 'login' | 'logout' | 'expired' | 'changed'

/**
 * Cross-tab broadcast payload. Intentionally restricted to event type and
 * monotonic epoch — never carries bearer tokens or user metadata.
 */
export type PanelSessionSyncMessage = {
  type: PanelSessionEventType
  epoch: number
}

export type PanelSessionChangeEvent = {
  type: PanelSessionEventType
  epoch: number
  source: 'local' | 'remote'
}

export type PanelSessionBroadcastChannel = {
  onmessage: ((event: { data: unknown }) => void) | null
  postMessage: (message: unknown) => void
  close: () => void
}

export type PanelSessionStorageEvent = {
  key: string | null
  newValue: string | null
}

export type PanelSessionStorageTarget = {
  addEventListener: (
    type: 'storage',
    listener: (event: PanelSessionStorageEvent) => void
  ) => void
  removeEventListener: (
    type: 'storage',
    listener: (event: PanelSessionStorageEvent) => void
  ) => void
}

export type PanelSessionControllerOptions = {
  channelName?: string
  createBroadcastChannel?: (name: string) => PanelSessionBroadcastChannel | null
  storageEventTarget?: PanelSessionStorageTarget | null
}

export type PanelSessionController = {
  sessionEpoch: () => number
  onPanelSessionChanged: (
    listener: (event: PanelSessionChangeEvent) => void
  ) => () => boolean
  onPanelSessionExpired: (listener: () => void) => () => boolean
  expirePanelSession: () => void
  setSession: (token: string, user?: string) => void
  clearSession: (type?: PanelSessionEventType) => void
  startSync: () => void
  stopSync: () => void
}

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

export function storedUser(): string {
  return localStorage.getItem(LS_USER) || ''
}

function isValidSessionEventType(
  value: unknown
): value is PanelSessionEventType {
  return (
    value === 'login' ||
    value === 'logout' ||
    value === 'expired' ||
    value === 'changed'
  )
}

function parseSyncMessage(raw: unknown): PanelSessionSyncMessage | null {
  if (!raw || typeof raw !== 'object') return null
  const record = raw as Record<string, unknown>
  if (
    !isValidSessionEventType(record.type) ||
    typeof record.epoch !== 'number' ||
    !Number.isFinite(record.epoch)
  ) {
    return null
  }
  return { type: record.type, epoch: record.epoch }
}

function defaultCreateBroadcastChannel(
  name: string
): PanelSessionBroadcastChannel | null {
  if (typeof BroadcastChannel !== 'function') return null
  try {
    return new BroadcastChannel(name) as unknown as PanelSessionBroadcastChannel
  } catch {
    return null
  }
}

function defaultStorageEventTarget(): PanelSessionStorageTarget | null {
  if (
    typeof window === 'undefined' ||
    typeof window.addEventListener !== 'function' ||
    typeof window.removeEventListener !== 'function'
  ) {
    return null
  }
  return window as unknown as PanelSessionStorageTarget
}

export function createPanelSessionController(
  options: PanelSessionControllerOptions = {}
): PanelSessionController {
  const channelName = options.channelName ?? PANEL_SESSION_CHANNEL
  const createChannel =
    options.createBroadcastChannel ?? defaultCreateBroadcastChannel
  const resolveStorageTarget = () =>
    options.storageEventTarget !== undefined
      ? options.storageEventTarget
      : defaultStorageEventTarget()

  const panelSessionExpiredListeners = new Set<() => void>()
  const panelSessionChangedListeners = new Set<
    (event: PanelSessionChangeEvent) => void
  >()
  let panelSessionExpiredHandled = false
  let currentSessionEpoch = 0

  let syncStarted = false
  let transportMode: 'none' | 'broadcast-channel' | 'storage' = 'none'
  let activeChannel: PanelSessionBroadcastChannel | null = null
  let activeStorageTarget: PanelSessionStorageTarget | null = null
  let activeStorageListener:
    ((event: PanelSessionStorageEvent) => void) | null = null

  function emitSessionChanged(event: PanelSessionChangeEvent) {
    for (const listener of panelSessionChangedListeners) listener(event)
  }

  function handleRemoteMessage(msg: PanelSessionSyncMessage) {
    currentSessionEpoch = Math.max(currentSessionEpoch + 1, msg.epoch)
    if (msg.type === 'login') {
      panelSessionExpiredHandled = false
    }
    emitSessionChanged({
      type: msg.type,
      epoch: currentSessionEpoch,
      source: 'remote',
    })
  }

  function startSync() {
    if (syncStarted) return
    syncStarted = true

    const channel = createChannel(channelName)
    if (channel) {
      activeChannel = channel
      transportMode = 'broadcast-channel'
      channel.onmessage = (event) => {
        const msg = parseSyncMessage(event?.data)
        if (msg) handleRemoteMessage(msg)
      }
      return
    }

    transportMode = 'storage'
    const target = resolveStorageTarget()
    if (!target) return
    activeStorageTarget = target
    activeStorageListener = (event) => {
      if (event.key === LS_SESSION_SYNC && event.newValue) {
        try {
          const parsed: unknown = JSON.parse(event.newValue)
          const msg = parseSyncMessage(parsed)
          if (msg) handleRemoteMessage(msg)
        } catch {
          // Ignore malformed storage payloads from external scripts.
        }
        return
      }
      if (event.key === null) {
        handleRemoteMessage({
          type: 'logout',
          epoch: currentSessionEpoch + 1,
        })
      }
    }
    target.addEventListener('storage', activeStorageListener)
  }

  function stopSync() {
    if (activeChannel) {
      try {
        activeChannel.onmessage = null
        activeChannel.close()
      } catch {
        // Ignore close errors in mock/sandbox environments.
      }
      activeChannel = null
    }
    if (activeStorageTarget && activeStorageListener) {
      try {
        activeStorageTarget.removeEventListener(
          'storage',
          activeStorageListener
        )
      } catch {
        // Ignore cleanup errors.
      }
    }
    activeStorageTarget = null
    activeStorageListener = null
    syncStarted = false
    transportMode = 'none'
  }

  function writeStorageSyncPayload(payload: PanelSessionSyncMessage) {
    try {
      if (typeof localStorage !== 'undefined') {
        localStorage.setItem(LS_SESSION_SYNC, JSON.stringify(payload))
      }
    } catch {
      // Ignore storage quota or private-mode failures.
    }
  }

  function broadcastSessionChange(type: PanelSessionEventType, epoch: number) {
    const payload: PanelSessionSyncMessage = { type, epoch }
    if (syncStarted) {
      if (transportMode === 'broadcast-channel' && activeChannel) {
        try {
          activeChannel.postMessage(payload)
        } catch {
          // Fall back to storage if channel posting fails unexpectedly.
          writeStorageSyncPayload(payload)
        }
        return
      }
      if (transportMode === 'storage') {
        writeStorageSyncPayload(payload)
      }
      return
    }

    // One-shot broadcast when startSync() has not been called yet, without
    // leaving a lingering BroadcastChannel handle open in Node/test realms.
    const transient = createChannel(channelName)
    if (transient) {
      try {
        transient.postMessage(payload)
      } catch {
        // Ignore post errors.
      } finally {
        try {
          transient.close()
        } catch {
          // Ignore close errors.
        }
      }
      return
    }
    if (resolveStorageTarget()) {
      writeStorageSyncPayload(payload)
    }
  }

  function bumpSessionEpoch(type: PanelSessionEventType) {
    currentSessionEpoch += 1
    broadcastSessionChange(type, currentSessionEpoch)
    emitSessionChanged({
      type,
      epoch: currentSessionEpoch,
      source: 'local',
    })
  }

  function clearSession(type: PanelSessionEventType = 'logout') {
    localStorage.removeItem(LS_TOKEN)
    localStorage.removeItem(LS_USER)
    clearClientCookie(COOKIE)
    clearClientCookie('kin_console_token')
    bumpSessionEpoch(type)
  }

  return {
    sessionEpoch: () => currentSessionEpoch,
    onPanelSessionChanged: (listener) => {
      panelSessionChangedListeners.add(listener)
      return () => panelSessionChangedListeners.delete(listener)
    },
    onPanelSessionExpired: (listener) => {
      panelSessionExpiredListeners.add(listener)
      return () => panelSessionExpiredListeners.delete(listener)
    },
    expirePanelSession: () => {
      if (panelSessionExpiredHandled) return
      panelSessionExpiredHandled = true
      clearSession('expired')
      for (const listener of panelSessionExpiredListeners) listener()
    },
    setSession: (token: string, user?: string) => {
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
        bumpSessionEpoch(next ? 'login' : 'logout')
      }
    },
    clearSession,
    startSync,
    stopSync,
  }
}

export const defaultPanelSessionController = createPanelSessionController()

/** Monotonic counter incremented on every login, logout, or session change. */
export function sessionEpoch(): number {
  return defaultPanelSessionController.sessionEpoch()
}

/** Register handler invoked whenever the panel session token changes or clears. */
export function onPanelSessionChanged(
  listener: (event: PanelSessionChangeEvent) => void
) {
  return defaultPanelSessionController.onPanelSessionChanged(listener)
}

/** Register UI handler: toast + redirect after panel 401 (see panelFetch). */
export function onPanelSessionExpired(listener: () => void) {
  return defaultPanelSessionController.onPanelSessionExpired(listener)
}

export function expirePanelSession() {
  defaultPanelSessionController.expirePanelSession()
}

export function setSession(token: string, user?: string) {
  defaultPanelSessionController.setSession(token, user)
}

export function clearSession() {
  defaultPanelSessionController.clearSession()
}

export function startPanelSessionSync() {
  defaultPanelSessionController.startSync()
}

export function stopPanelSessionSync() {
  defaultPanelSessionController.stopSync()
}
