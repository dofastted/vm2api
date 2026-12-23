import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PanelCapabilities } from '@/extensions/types'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PanelCapabilitiesContext } from '@/features/auth/capabilities'
import { LogsPage } from '../index'
import {
  isNonModifierKey,
  pickConnectedFocusTarget,
  resolveRestoreFocusOnDetailClose,
  type DetailActivationEventLike,
} from './focus-restore'
import { LogDetailDialog, type DetailState } from './log-detail-dialog'

type HookHarness = {
  values: unknown[]
  cursor: number
  refs: Array<{ current: unknown }>
  refCursor: number
  effects: Array<{
    fn: () => void | (() => void)
    cleanup?: () => void
  }>
  effectCursor: number
}

type FakeListenerEntry = {
  fn: (event: unknown) => void
  capture: boolean
}

type FakeFocusable = HTMLElement & {
  isConnected: boolean
  focus: ReturnType<typeof vi.fn>
  matches: (selector: string) => boolean
  closest: (selector: string) => Element | null
}

const mockState = vi.hoisted(() => ({
  harness: null as HookHarness | null,
  onCloseAutoFocus: undefined as
    | ((event: {
        defaultPrevented: boolean
        preventDefault: () => void
      }) => void)
    | undefined,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useRef: (initial: unknown) => {
      const h = mockState.harness
      if (!h) return actual.useRef(initial)
      const idx = h.refCursor++
      h.refs[idx] ??= { current: initial }
      return h.refs[idx]
    },
    useState: (initial: unknown) => {
      const h = mockState.harness
      if (!h) return actual.useState(initial as never)
      const idx = h.cursor++
      if (idx >= h.values.length) {
        h.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.values[idx],
        (next: unknown) => {
          h.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(h.values[idx])
              : next
        },
      ]
    },
    useEffect: (fn: () => void | (() => void), deps?: readonly unknown[]) => {
      const h = mockState.harness
      if (!h) return actual.useEffect(fn, deps)
      const idx = h.effectCursor++
      if (idx >= h.effects.length) {
        h.effects[idx] = { fn }
      }
    },
  }
})

// Mirror Radix DialogContentModal (dist/index.mjs:194-197):
// if consumer does not call preventDefault(), Radix prevents default and calls triggerRef.current?.focus(),
// which is null when LogDetailDialog is rendered without Dialog.Trigger.
vi.mock('@radix-ui/react-dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@radix-ui/react-dialog')>()
  return {
    ...actual,
    Content: ({
      onCloseAutoFocus,
      children,
      ...rest
    }: {
      onCloseAutoFocus?: (event: {
        defaultPrevented: boolean
        preventDefault: () => void
      }) => void
      children?: ReactNode
    } & Record<string, unknown>) => {
      mockState.onCloseAutoFocus = (event) => {
        onCloseAutoFocus?.(event)
        if (!event.defaultPrevented) {
          event.preventDefault()
          const triggerRef = { current: null as HTMLElement | null }
          triggerRef.current?.focus()
        }
      }
      return (
        <div data-slot='dialog-content' {...rest}>
          {children}
        </div>
      )
    },
    Close: ({ children, ...rest }: { children?: ReactNode }) => (
      <button type='button' {...rest}>
        {children}
      </button>
    ),
  }
})

vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({
    open,
    children,
  }: {
    open?: boolean
    onOpenChange?: (open: boolean) => void
    children?: ReactNode
  }) => (open ? <div data-slot='dialog'>{children}</div> : null),
  DialogDescription: ({ children }: { children?: ReactNode }) => (
    <p>{children}</p>
  ),
  DialogHeader: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogOverlay: () => null,
  DialogPortal: ({ children }: { children?: ReactNode }) => <>{children}</>,
  DialogTitle: ({ children }: { children?: ReactNode }) => <h2>{children}</h2>,
}))

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  getRouteApi: () => ({ useNavigate: () => () => {}, useSearch: () => ({}) }),
}))

vi.mock('sonner', () => ({ toast: { error: vi.fn(), success: vi.fn() } }))

function createHarness(): HookHarness {
  return {
    values: [],
    cursor: 0,
    refs: [],
    refCursor: 0,
    effects: [],
    effectCursor: 0,
  }
}

function cleanupHarness(h: HookHarness | null) {
  if (!h) return
  for (const eff of h.effects) {
    eff.cleanup?.()
    eff.cleanup = undefined
  }
}

function makeFakeTarget() {
  const listeners = new Map<string, FakeListenerEntry[]>()
  return {
    addEventListener(
      type: string,
      fn: (event: unknown) => void,
      capture?: boolean | AddEventListenerOptions
    ) {
      const isCapture =
        typeof capture === 'boolean' ? capture : Boolean(capture?.capture)
      const list = listeners.get(type) ?? []
      list.push({ fn, capture: isCapture })
      listeners.set(type, list)
    },
    removeEventListener(
      type: string,
      fn: (event: unknown) => void,
      capture?: boolean | EventListenerOptions
    ) {
      const isCapture =
        typeof capture === 'boolean' ? capture : Boolean(capture?.capture)
      const list = listeners.get(type)
      if (!list) return
      const idx = list.findIndex(
        (entry) => entry.fn === fn && entry.capture === isCapture
      )
      if (idx >= 0) list.splice(idx, 1)
    },
    dispatch(type: string, event: Record<string, unknown> = {}) {
      let stopped = false
      const payload = {
        ...event,
        stopPropagation: () => {
          stopped = true
        },
      }
      const entries = [...(listeners.get(type) ?? [])]
      const captureEntries = entries.filter((entry) => entry.capture)
      const bubbleEntries = entries.filter((entry) => !entry.capture)
      for (const entry of captureEntries) {
        entry.fn(payload)
        if (stopped) return
      }
      for (const entry of bubbleEntries) {
        entry.fn(payload)
        if (stopped) return
      }
    },
    listenerCount(type: string, capture?: boolean) {
      const list = listeners.get(type) ?? []
      if (capture === undefined) return list.length
      return list.filter((entry) => entry.capture === capture).length
    },
  }
}

function makeFakeDocument(activeElement: Element | null) {
  return {
    ...makeFakeTarget(),
    activeElement,
    visibilityState: 'visible' as DocumentVisibilityState,
  }
}

function makeFocusable({
  isConnected = true,
  matches = () => false,
  anchor = null,
}: {
  isConnected?: boolean
  matches?: (selector: string) => boolean
  anchor?: Element | null
} = {}): FakeFocusable {
  return {
    isConnected,
    focus: vi.fn(),
    matches,
    closest: (selector: string) =>
      selector === '[data-logs-focus-anchor]' ? anchor : null,
  } as unknown as FakeFocusable
}

function makeRow(overrides: Partial<UsageLogRow> = {}): UsageLogRow {
  return {
    id: 'log_001',
    requestId: 'req_001',
    createdAt: '2026-12-23T04:00:00.000Z',
    userId: 'u-1',
    userName: 'alice',
    keyId: 'k-1',
    keyName: 'key-main',
    sessionId: 'sess-1',
    clientSessionId: null,
    inboundDeviceId: null,
    providerName: 'acct-1',
    accountId: 'acc-1',
    vmId: 'vm-1',
    vmName: 'slot-01',
    model: 'gemini-4-neon',
    originalModel: 'gemini-4-neon',
    actualResponseModel: null,
    modelMismatch: 0,
    endpoint: '/v1/messages',
    protocol: 'anthropic.messages',
    method: 'POST',
    statusCode: 200,
    logMode: 'normal',
    inputTokens: 100,
    outputTokens: 50,
    cacheCreationInputTokens: 0,
    cacheReadInputTokens: 0,
    cacheCreation5mInputTokens: 0,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: null,
    totalTokens: 150,
    costUsd: 0.01,
    actualCostUsd: 0.01,
    groupCostMultiplier: 1,
    costBreakdown: null,
    durationMs: 1000,
    firstByteMs: 200,
    ttftMs: 250,
    generationMs: 750,
    stopReason: 'end_turn',
    attemptCount: 1,
    finalState: 'verified',
    via: 'go-worker-pool',
    stream: true,
    hasTools: false,
    serviceTier: null,
    upstreamServiceTier: null,
    speed: null,
    context1mApplied: null,
    reasoningEffort: null,
    errorClass: null,
    errorLabel: null,
    errorOwner: null,
    errorCode: null,
    errorMessage: null,
    jevState: null,
    blockedBy: null,
    blockedReason: null,
    userAgent: null,
    clientIp: '127.0.0.1',
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [],
    ...overrides,
  }
}

function find(
  node: ReactNode,
  match: (el: ReactElement<Record<string, unknown>>) => boolean
): ReactElement<Record<string, unknown>> | undefined {
  if (!isValidElement<Record<string, unknown>>(node)) return undefined
  if (match(node)) return node
  for (const child of Children.toArray(node.props.children as ReactNode)) {
    const hit = find(child, match)
    if (hit) return hit
  }
  return undefined
}

const CAPS: PanelCapabilities = {
  readOnly: false,
  revealNode: false,
  canExport: false,
}

function renderLogsPage(h: HookHarness): ReactElement {
  mockState.harness = h
  h.cursor = 0
  h.refCursor = 0
  h.effectCursor = 0
  let tree: ReactElement | null = null
  function Probe() {
    tree = LogsPage() as ReactElement
    return null
  }
  renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <PanelCapabilitiesContext.Provider value={CAPS}>
        <Probe />
      </PanelCapabilitiesContext.Provider>
    </QueryClientProvider>
  )
  return tree!
}

function flushNewEffects(h: HookHarness) {
  for (const eff of h.effects) {
    if (!eff.cleanup) {
      const cleanup = eff.fn()
      if (typeof cleanup === 'function') eff.cleanup = cleanup
    }
  }
}

function renderDetailDialog(h: HookHarness, state: DetailState | null) {
  mockState.harness = h
  h.cursor = 0
  h.refCursor = 0
  h.effectCursor = 0
  renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <LogDetailDialog state={state} onClose={() => {}} />
    </QueryClientProvider>
  )
}

function closeAndRunAutoFocus(state: DetailState | null) {
  const h = createHarness()
  mockState.onCloseAutoFocus = undefined
  renderDetailDialog(h, state)
  const captured = mockState.onCloseAutoFocus as
    | ((event: {
        defaultPrevented: boolean
        preventDefault: () => void
      }) => void)
    | undefined
  expect(captured).toBeTypeOf('function')
  renderDetailDialog(h, null)

  const event = {
    defaultPrevented: false,
    preventDefault() {
      this.defaultPrevented = true
    },
  }
  captured?.(event)
  cleanupHarness(h)
  return { defaultPrevented: event.defaultPrevented }
}

beforeEach(() => {
  mockState.harness = null
  mockState.onCloseAutoFocus = undefined
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
})

afterEach(() => {
  cleanupHarness(mockState.harness)
  mockState.harness = null
  mockState.onCloseAutoFocus = undefined
  vi.unstubAllGlobals()
})

describe('resolveRestoreFocusOnDetailClose & pickConnectedFocusTarget', () => {
  it('classifies modifier keys properly', () => {
    for (const key of [
      'Shift',
      'Control',
      'Alt',
      'Meta',
      'AltGraph',
      'CapsLock',
      'NumLock',
      'ScrollLock',
    ]) {
      expect(isNonModifierKey(key)).toBe(false)
    }
    expect(isNonModifierKey('Enter')).toBe(true)
    expect(isNonModifierKey(' ')).toBe(true)
    expect(isNonModifierKey('Tab')).toBe(true)
  })

  it('prefers explicit activation event over stale input modality', () => {
    const falseTarget = makeFocusable({ matches: () => false })
    const trueTarget = makeFocusable({ matches: () => true })
    const throwingTarget = makeFocusable({
      matches: () => {
        throw new SyntaxError('invalid pseudo-class')
      },
    })

    // Held-mouse + non-modifier keydown + mouse click: pointer event wins.
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 1, pointerType: 'mouse' },
        lastInputModality: 'keyboard',
        target: trueTarget,
      })
    ).toBe(false)
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 1 },
        lastInputModality: 'keyboard',
        target: trueTarget,
      })
    ).toBe(false)
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { pointerType: 'touch' },
        lastInputModality: 'keyboard',
        target: trueTarget,
      })
    ).toBe(false)

    // Keyboard activation (detail: 0, pointerType: '') restores even when :focus-visible returns false or throws.
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 0, pointerType: '' },
        lastInputModality: 'keyboard',
        target: falseTarget,
      })
    ).toBe(true)
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 0, pointerType: '' },
        lastInputModality: 'keyboard',
        target: throwingTarget,
      })
    ).toBe(true)

    // Synthetic click (detail: 0) on a :focus-visible element restores even after stale pointer modality.
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 0, pointerType: '' },
        lastInputModality: 'pointer',
        target: trueTarget,
      })
    ).toBe(true)
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 0, pointerType: '' },
        lastInputModality: 'pointer',
        target: falseTarget,
      })
    ).toBe(false)

    // After blur clears modality to null, synthetic click fails open when :focus-visible throws.
    expect(
      resolveRestoreFocusOnDetailClose({
        event: { detail: 0, pointerType: '' },
        lastInputModality: null,
        target: throwingTarget,
      })
    ).toBe(true)
  })

  it('picks the first connected focusable target in priority order', () => {
    const disconnected = makeFocusable({ isConnected: false })
    const secondary = makeFocusable({ isConnected: true })
    const fallback = makeFocusable({ isConnected: true })

    expect(pickConnectedFocusTarget([disconnected, secondary, fallback])).toBe(
      secondary
    )
    expect(
      pickConnectedFocusTarget([
        disconnected,
        makeFocusable({ isConnected: false }),
        fallback,
      ])
    ).toBe(fallback)
    expect(pickConnectedFocusTarget([null, undefined, disconnected])).toBeNull()
  })
})

describe('LogDetailDialog onCloseAutoFocus', () => {
  it('explicitly prevents Radix null-trigger focus and focuses returnFocusEl with preventScroll', () => {
    const trigger = makeFocusable({ isConnected: true })
    const res = closeAndRunAutoFocus({
      row: makeRow(),
      restoreFocusOnClose: true,
      returnFocusEl: trigger,
    })
    expect(res.defaultPrevented).toBe(true)
    expect(trigger.focus).toHaveBeenCalledTimes(1)
    expect(trigger.focus).toHaveBeenCalledWith({ preventScroll: true })
  })

  it('falls back to secondaryReturnFocusEl then fallbackFocusEl when virtual row unmounts', () => {
    const unmountedRowBtn = makeFocusable({ isConnected: false })
    const popoverTrigger = makeFocusable({ isConnected: true })
    const viewAnchor = makeFocusable({ isConnected: true })

    closeAndRunAutoFocus({
      row: makeRow(),
      restoreFocusOnClose: true,
      returnFocusEl: unmountedRowBtn,
      secondaryReturnFocusEl: popoverTrigger,
      fallbackFocusEl: viewAnchor,
    })
    expect(unmountedRowBtn.focus).not.toHaveBeenCalled()
    expect(popoverTrigger.focus).toHaveBeenCalledTimes(1)
    expect(popoverTrigger.focus).toHaveBeenCalledWith({ preventScroll: true })
    expect(viewAnchor.focus).not.toHaveBeenCalled()

    const unmountedPopoverTrigger = makeFocusable({ isConnected: false })
    closeAndRunAutoFocus({
      row: makeRow(),
      restoreFocusOnClose: true,
      returnFocusEl: unmountedRowBtn,
      secondaryReturnFocusEl: unmountedPopoverTrigger,
      fallbackFocusEl: viewAnchor,
    })
    expect(unmountedPopoverTrigger.focus).not.toHaveBeenCalled()
    expect(viewAnchor.focus).toHaveBeenCalledTimes(1)
    expect(viewAnchor.focus).toHaveBeenCalledWith({ preventScroll: true })
  })

  it('focuses nothing when restoreFocusOnClose is explicitly false', () => {
    const trigger = makeFocusable({ isConnected: true })
    const anchor = makeFocusable({ isConnected: true })
    const res = closeAndRunAutoFocus({
      row: makeRow(),
      restoreFocusOnClose: false,
      returnFocusEl: trigger,
      fallbackFocusEl: anchor,
    })
    expect(res.defaultPrevented).toBe(true)
    expect(trigger.focus).not.toHaveBeenCalled()
    expect(anchor.focus).not.toHaveBeenCalled()
  })
})

describe('LogsPage openDetail wiring across normal and fullscreen views', () => {
  it('restores focus to trigger (and falls back to active view anchor) in normal and fullscreen views', () => {
    const normalAnchor = makeFocusable({ isConnected: true })
    const fullscreenAnchor = makeFocusable({ isConnected: true })
    const throwingTrigger = makeFocusable({
      isConnected: true,
      anchor: normalAnchor,
      matches: () => {
        throw new SyntaxError('unsupported :focus-visible')
      },
    })
    const fakeDoc = makeFakeDocument(throwingTrigger)
    const fakeWin = makeFakeTarget()
    vi.stubGlobal('document', fakeDoc)
    vi.stubGlobal('window', fakeWin)

    // Verify capture phase runs before bubble phase in fake target.
    const order: string[] = []
    const onCapture = (event: unknown) => {
      order.push('capture')
      ;(event as { stopPropagation?: () => void }).stopPropagation?.()
    }
    const onBubble = () => {
      order.push('bubble')
    }
    fakeDoc.addEventListener('keydown', onCapture, true)
    fakeDoc.addEventListener('keydown', onBubble, false)
    fakeDoc.dispatch('keydown', { key: 'Shift' })
    expect(order).toEqual(['capture'])
    fakeDoc.removeEventListener('keydown', onCapture, true)
    fakeDoc.removeEventListener('keydown', onBubble, false)

    const h = createHarness()
    let tree = renderLogsPage(h)
    flushNewEffects(h)
    expect(fakeDoc.listenerCount('keydown', true)).toBe(1)
    expect(fakeDoc.listenerCount('pointerdown', true)).toBe(1)
    expect(fakeDoc.listenerCount('mousedown', true)).toBe(1)
    expect(fakeDoc.listenerCount('touchstart', true)).toBe(1)
    // One from useLiveUsageLogs, one from LogsPage input modality reset.
    expect(fakeDoc.listenerCount('visibilitychange', false)).toBe(2)
    expect(fakeWin.listenerCount('blur', false)).toBe(1)

    const tableEl = find(
      tree,
      (el) => typeof el.props.onOpenDetail === 'function'
    )
    const onOpenDetail = tableEl?.props.onOpenDetail as (
      row: UsageLogRow,
      opts?: {
        event?: DetailActivationEventLike
        triggerEl?: HTMLElement | null
        secondaryReturnFocusEl?: HTMLElement | null
      }
    ) => void
    expect(onOpenDetail).toBeTypeOf('function')

    // Normal view keyboard open with :focus-visible throwing -> restores trigger.
    fakeDoc.dispatch('keydown', { key: 'Enter' })
    onOpenDetail(makeRow(), {
      event: { detail: 0, pointerType: '' },
      triggerEl: throwingTrigger,
    })
    renderLogsPage(h)
    tree = renderLogsPage(h)
    const normalDialogEl = find(
      tree,
      (el) => 'state' in el.props && typeof el.props.onClose === 'function'
    )
    const normalState = normalDialogEl?.props.state as DetailState
    expect(normalState.restoreFocusOnClose).toBe(true)
    expect(normalState.returnFocusEl).toBe(throwingTrigger)
    expect(normalState.fallbackFocusEl).toBe(normalAnchor)
    closeAndRunAutoFocus(normalState)
    expect(throwingTrigger.focus).toHaveBeenCalledTimes(1)
    expect(throwingTrigger.focus).toHaveBeenCalledWith({ preventScroll: true })

    // If normal row button unmounts, focus falls back to normalAnchor.
    throwingTrigger.isConnected = false
    closeAndRunAutoFocus(normalState)
    expect(normalAnchor.focus).toHaveBeenCalledTimes(1)
    expect(normalAnchor.focus).toHaveBeenCalledWith({ preventScroll: true })

    // Fullscreen view: opening from fullscreen trigger captures fullscreen anchor.
    const fsTrigger = makeFocusable({
      isConnected: true,
      anchor: fullscreenAnchor,
      matches: () => false,
    })
    fakeDoc.dispatch('keydown', { key: 'Enter' })
    onOpenDetail(makeRow({ id: 'log_fs' }), {
      event: { detail: 0, pointerType: '' },
      triggerEl: fsTrigger,
    })
    tree = renderLogsPage(h)
    const fsDialogEl = find(
      tree,
      (el) => 'state' in el.props && typeof el.props.onClose === 'function'
    )
    const fsState = fsDialogEl?.props.state as DetailState
    expect(fsState.restoreFocusOnClose).toBe(true)
    expect(fsState.fallbackFocusEl).toBe(fullscreenAnchor)
    fsTrigger.isConnected = false
    closeAndRunAutoFocus(fsState)
    expect(fullscreenAnchor.focus).toHaveBeenCalledTimes(1)
    expect(fullscreenAnchor.focus).toHaveBeenCalledWith({ preventScroll: true })

    cleanupHarness(h)
    expect(fakeDoc.listenerCount('keydown', true)).toBe(0)
    expect(fakeDoc.listenerCount('pointerdown', true)).toBe(0)
    expect(fakeDoc.listenerCount('mousedown', true)).toBe(0)
    expect(fakeDoc.listenerCount('touchstart', true)).toBe(0)
    expect(fakeDoc.listenerCount('visibilitychange', false)).toBe(0)
    expect(fakeWin.listenerCount('blur', false)).toBe(0)
  })

  it('prevents held-mouse + keydown from restoring focus and resets stale pointer modality on window blur', () => {
    const trigger = makeFocusable({
      isConnected: true,
      matches: () => {
        throw new SyntaxError('unsupported :focus-visible')
      },
    })
    const fakeDoc = makeFakeDocument(trigger)
    const fakeWin = makeFakeTarget()
    vi.stubGlobal('document', fakeDoc)
    vi.stubGlobal('window', fakeWin)

    const h = createHarness()
    let tree = renderLogsPage(h)
    flushNewEffects(h)

    const tableEl = find(
      tree,
      (el) => typeof el.props.onOpenDetail === 'function'
    )
    const onOpenDetail = tableEl?.props.onOpenDetail as (
      row: UsageLogRow,
      opts?: {
        event?: DetailActivationEventLike
        triggerEl?: HTMLElement | null
      }
    ) => void

    // Held mouse + non-modifier keydown + real mouse click -> pointer wins (no focus restore).
    fakeDoc.dispatch('pointerdown')
    fakeDoc.dispatch('keydown', { key: 'a' })
    onOpenDetail(makeRow({ id: 'log_mouse' }), {
      event: { detail: 1, pointerType: 'mouse' },
      triggerEl: trigger,
    })
    renderLogsPage(h)
    tree = renderLogsPage(h)
    const mouseDialogEl = find(
      tree,
      (el) => 'state' in el.props && typeof el.props.onClose === 'function'
    )
    const mouseState = mouseDialogEl?.props.state as DetailState
    expect(mouseState.restoreFocusOnClose).toBe(false)
    closeAndRunAutoFocus(mouseState)
    expect(trigger.focus).not.toHaveBeenCalled()

    // Stale pointer modality is cleared on window blur, so a later synthetic click restores focus.
    fakeDoc.dispatch('pointerdown')
    fakeWin.dispatch('blur')
    onOpenDetail(makeRow({ id: 'log_synth' }), {
      event: { detail: 0, pointerType: '' },
      triggerEl: trigger,
    })
    tree = renderLogsPage(h)
    const synthDialogEl = find(
      tree,
      (el) => 'state' in el.props && typeof el.props.onClose === 'function'
    )
    const synthState = synthDialogEl?.props.state as DetailState
    expect(synthState.restoreFocusOnClose).toBe(true)
    closeAndRunAutoFocus(synthState)
    expect(trigger.focus).toHaveBeenCalledTimes(1)
    expect(trigger.focus).toHaveBeenCalledWith({ preventScroll: true })

    cleanupHarness(h)
  })
})
