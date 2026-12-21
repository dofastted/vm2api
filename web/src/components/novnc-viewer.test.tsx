import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { type NoVncHandle, NoVncViewer } from './novnc-viewer'

const state = vi.hoisted(() => ({
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  effectDeps: [] as Array<readonly unknown[] | undefined>,
  rfb: null as null | {
    listeners: Map<string, (e: unknown) => void>
    sendKey: ReturnType<typeof vi.fn>
    clipboardPasteFrom: ReturnType<typeof vi.fn>
    focus: ReturnType<typeof vi.fn>
    disconnect: ReturnType<typeof vi.fn>
  },
}))

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useState: (initial: unknown) => {
    const index = state.cursor++
    if (index >= state.values.length) state.values[index] = initial
    return [
      state.values[index],
      (next: unknown) => {
        state.values[index] = next
      },
    ]
  },
  useRef: (initial: unknown) => {
    const index = state.refCursor++
    state.refs[index] ??= { current: initial }
    return state.refs[index]
  },
  useEffect: (effect: () => void | (() => void), deps?: readonly unknown[]) => {
    state.effects.push(effect)
    state.effectDeps.push(deps)
  },
}))

vi.mock('@novnc/novnc', () => ({
  default: class MockRFB {
    listeners = new Map<string, (e: unknown) => void>()
    scaleViewport = false
    resizeSession = false
    background = ''
    sendKey = vi.fn()
    clipboardPasteFrom = vi.fn()
    focus = vi.fn()
    disconnect = vi.fn()
    constructor() {
      state.rfb = this
    }
    addEventListener(type: string, fn: (e: unknown) => void) {
      this.listeners.set(type, fn)
    }
  },
}))

vi.mock('sonner', () => ({
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
}))

vi.mock('@/lib/api', () => ({
  api: vi.fn().mockResolvedValue({ ticket: 'ticket-1' }),
}))

vi.mock('@/lib/session', () => ({
  apiBase: () => 'https://panel.example',
}))

describe('NoVncViewer active-tab scoping and paste status', () => {
  const docListeners = new Map<string, (e: unknown) => void>()
  const hostListeners = new Map<string, (e: unknown) => void>()
  const writeText = vi.fn().mockResolvedValue(undefined)
  let cleanups: Array<void | (() => void)> = []

  const hostNode = {
    addEventListener: (type: string, fn: (e: unknown) => void) => {
      hostListeners.set(type, fn)
    },
    removeEventListener: (type: string) => {
      hostListeners.delete(type)
    },
  }

  function renderViewer(props: {
    active?: boolean
    handleRef?: { current: NoVncHandle | null }
    onClipboard?: (text: string) => void
    onPhase?: (phase: 'connecting' | 'open' | 'closed' | 'error') => void
  }) {
    state.cursor = 0
    state.refCursor = 0
    state.effects = []
    state.effectDeps = []
    state.refs[0] = { current: hostNode }
    return renderToStaticMarkup(
      <NoVncViewer
        ticketPath='/api/panel/vms/vm-1/desktop-ticket'
        socketPath='/api/panel/vms/vm-1/desktop/ws'
        {...props}
      />
    )
  }

  /** 画完的覆盖层上所有的「重新连接」按钮（hooks 已被替身接管，组件可以直接当函数调）。 */
  function reconnectButtons() {
    const out: Array<{ onClick?: () => void }> = []
    const walk = (node: unknown) => {
      if (!node || typeof node !== 'object') return
      if (Array.isArray(node)) {
        for (const child of node) walk(child)
        return
      }
      const element = node as {
        type?: unknown
        props?: Record<string, unknown>
      }
      if (element.type === Button)
        out.push(element.props as { onClick?: () => void })
      walk(element.props?.children)
    }
    // 当成一次渲染：游标从头数，副作用照 renderViewer 那样收集完再放回去，别重复登记
    state.cursor = 0
    state.refCursor = 0
    const effects = state.effects
    const effectDeps = state.effectDeps
    state.effects = []
    state.effectDeps = []
    walk(
      NoVncViewer({
        ticketPath: '/api/panel/vms/vm-1/desktop-ticket',
        socketPath: '/api/panel/vms/vm-1/desktop/ws',
      })
    )
    state.effects = effects
    state.effectDeps = effectDeps
    return out
  }

  beforeEach(() => {
    state.values = []
    state.refs = []
    state.rfb = null
    docListeners.clear()
    hostListeners.clear()
    cleanups = []
    vi.clearAllMocks()
    vi.stubGlobal('window', {
      isSecureContext: true,
      location: { origin: 'https://panel.example' },
      setTimeout: globalThis.setTimeout.bind(globalThis),
    })
    vi.stubGlobal('navigator', {
      platform: 'MacIntel',
      userAgent: 'Mozilla/5.0 (Macintosh)',
      clipboard: { writeText },
    })
    vi.stubGlobal('document', {
      hasFocus: () => true,
      getSelection: () => ({ toString: () => '' }),
      addEventListener: (type: string, fn: (e: unknown) => void) => {
        docListeners.set(type, fn)
      },
      removeEventListener: (type: string) => {
        docListeners.delete(type)
      },
    })
  })

  afterEach(() => {
    for (const cleanup of cleanups) cleanup?.()
    vi.unstubAllGlobals()
  })

  it('does not hijack document paste/copy or overwrite local clipboard when forceMount tab is inactive', async () => {
    const handleRef: { current: NoVncHandle | null } = { current: null }
    const onClipboard = vi.fn()
    renderViewer({ active: true, handleRef, onClipboard })
    cleanups = state.effects.map((effect) => effect())
    await Promise.resolve()
    await Promise.resolve()

    expect(state.rfb).not.toBeNull()
    expect(handleRef.current?.paste('before-connect')).toBe(false)

    // Switch away from Desktop tab BEFORE VNC finishes connecting: connect must not steal focus.
    renderViewer({ active: false, handleRef, onClipboard })
    state.effects[0]?.()
    state.rfb?.listeners.get('connect')?.({})
    expect(state.rfb?.focus).not.toHaveBeenCalled()

    // Hidden Desktop tab must not intercept paste on other tabs (e.g. Account / Terminal).
    const pastePrevent = vi.fn()
    docListeners.get('paste')?.({
      target: { tagName: 'DIV', isContentEditable: false },
      clipboardData: { getData: () => 'oauth-code-123' },
      preventDefault: pastePrevent,
    })
    expect(pastePrevent).not.toHaveBeenCalled()
    expect(state.rfb?.clipboardPasteFrom).not.toHaveBeenCalled()

    // Hidden Desktop ServerCutText updates preview state but does NOT overwrite local clipboard or toast.
    state.rfb?.listeners.get('clipboard')?.({ detail: { text: 'remote-x11' } })
    expect(onClipboard).toHaveBeenCalledWith('remote-x11')
    expect(writeText).not.toHaveBeenCalled()
    expect(toast.success).not.toHaveBeenCalled()

    // Hidden Desktop tab must not intercept Cmd+C on other tabs (e.g. xterm canvas).
    const copyPrevent = vi.fn()
    const setData = vi.fn()
    docListeners.get('copy')?.({
      target: { tagName: 'CANVAS', isContentEditable: false },
      clipboardData: { setData },
      preventDefault: copyPrevent,
    })
    expect(copyPrevent).not.toHaveBeenCalled()
    expect(setData).not.toHaveBeenCalled()

    // Switching back to active Desktop tab re-enables paste, copy, and live clipboard sync.
    renderViewer({ active: true, handleRef, onClipboard })
    state.effects[0]?.()

    docListeners.get('paste')?.({
      target: { tagName: 'DIV', isContentEditable: false },
      clipboardData: { getData: () => 'hello' },
      preventDefault: pastePrevent,
    })
    expect(pastePrevent).toHaveBeenCalledTimes(1)
    expect(state.rfb?.clipboardPasteFrom).toHaveBeenCalledWith('hello')

    docListeners.get('copy')?.({
      target: { tagName: 'DIV', isContentEditable: false },
      clipboardData: { setData },
      preventDefault: copyPrevent,
    })
    expect(copyPrevent).toHaveBeenCalledTimes(1)
    expect(setData).toHaveBeenCalledWith('text/plain', 'remote-x11')

    state.rfb?.listeners.get('clipboard')?.({ detail: { text: 'remote-next' } })
    await Promise.resolve()
    expect(writeText).toHaveBeenCalledWith('remote-next')
    expect(toast.success).toHaveBeenCalledWith('桌面剪贴板已同步到本机')
  })

  describe('first-connect retries', () => {
    // 连接副作用用 window.setTimeout 排重连；这里把回调收进来手动触发，不依赖真实计时。
    const timers: Array<() => void> = []
    const onPhase = vi.fn()
    let lastCleanup: (() => void) | undefined

    function stubTimers() {
      vi.stubGlobal('window', {
        isSecureContext: true,
        location: { origin: 'https://panel.example' },
        setTimeout: (fn: () => void) => {
          timers.push(fn)
          return timers.length
        },
        clearTimeout: vi.fn(),
      })
    }
    async function mount() {
      state.cursor = 0
      state.refCursor = 0
      state.effects = []
      state.refs[0] = { current: hostNode }
      renderToStaticMarkup(
        <NoVncViewer
          ticketPath='/api/panel/vms/vm-1/desktop-ticket'
          socketPath='/api/panel/vms/vm-1/desktop/ws'
          active={true}
          onPhase={onPhase}
        />
      )
      cleanups = state.effects.map((effect) => effect())
      lastCleanup = cleanups[cleanups.length - 1] as (() => void) | undefined
      await Promise.resolve()
      await Promise.resolve()
    }
    const settle = async () => {
      await Promise.resolve()
      await Promise.resolve()
    }
    const errors = () => onPhase.mock.calls.filter((c) => c[0] === 'error')

    beforeEach(() => {
      timers.length = 0
      onPhase.mockReset()
      stubTimers()
    })

    it('reconnects with a fresh ticket while the desktop is still starting', async () => {
      await mount()
      expect(state.rfb).not.toBeNull()
      const first = state.rfb

      // 伴生容器刚启动，VNC 套接字还没出现：对端在握手前直接关掉连接。
      first?.listeners.get('disconnect')?.({ detail: { clean: false } })
      expect(errors()).toEqual([])
      expect(onPhase).toHaveBeenLastCalledWith(
        'connecting',
        expect.stringContaining('第 2 次')
      )
      expect(timers).toHaveLength(1)

      timers[0]()
      await settle()
      expect(state.rfb).not.toBeNull()
      expect(state.rfb).not.toBe(first)
      state.rfb?.listeners.get('connect')?.({})
      expect(onPhase).toHaveBeenLastCalledWith('open', '')

      // 连上之后再断开不重连：沿用原来的「桌面不可用：连接中断」。
      state.rfb?.listeners.get('disconnect')?.({ detail: { clean: false } })
      expect(errors()).toEqual([['error', '连接中断']])
      expect(timers).toHaveLength(1)
    })

    it('gives up with a message that says it retried', async () => {
      await mount()
      for (let attempt = 0; attempt < 12; attempt++) {
        state.rfb?.listeners.get('disconnect')?.({ detail: { clean: false } })
        expect(errors()).toEqual([])
        expect(timers).toHaveLength(attempt + 1)
        timers[attempt]()
        await settle()
      }
      state.rfb?.listeners.get('disconnect')?.({ detail: { clean: false } })
      expect(errors()).toEqual([
        ['error', '连接中断（已自动重试 12 次，桌面容器仍未就绪）'],
      ])
      expect(timers).toHaveLength(12)
    })

    it('stops retrying once the viewer is closed', async () => {
      await mount()
      state.rfb?.listeners.get('disconnect')?.({ detail: { clean: false } })
      expect(timers).toHaveLength(1)
      lastCleanup?.()
      const closed = state.rfb
      timers[0]()
      await settle()
      expect(state.rfb).toBe(closed)
      expect(closed?.disconnect).toHaveBeenCalled()
    })
  })

  it('distinguishes sent vs fallback_clipboard paste outcomes for toolbar feedback', async () => {
    const handleRef: { current: NoVncHandle | null } = { current: null }
    renderViewer({ active: true, handleRef })
    cleanups = state.effects.map((effect) => effect())
    await Promise.resolve()
    await Promise.resolve()
    state.rfb?.listeners.get('connect')?.({})

    expect(handleRef.current?.paste('')).toBe(false)
    expect(handleRef.current?.paste('中文短文本')).toBe('sent')
    expect(toast.warning).not.toHaveBeenCalled()

    expect(handleRef.current?.paste('中'.repeat(1001))).toBe(
      'fallback_clipboard'
    )
    expect(toast.warning).toHaveBeenCalledTimes(1)
  })

  it('offers reconnect once the desktop dropped and asks for a fresh ticket on click', async () => {
    expect(renderViewer({})).not.toContain('重新连接')

    cleanups = state.effects.map((effect) => effect())
    await Promise.resolve()
    await Promise.resolve()
    const first = state.rfb
    first?.listeners.get('connect')?.({})
    expect(renderViewer({})).not.toContain('重新连接')

    // 连上之后对端把连接掐了（不是正常断开）：报错，并给出重连入口
    first?.listeners.get('disconnect')?.({ detail: { clean: false } })
    const failed = renderViewer({})
    expect(failed).toContain('桌面不可用：连接中断')
    expect(failed).toContain('重新连接')
    // 重连靠的是这个计数进了连接副作用的依赖项：点了之后依赖项变了，副作用才会重跑
    expect(state.effectDeps[1]).toContain(0)
    const [button] = reconnectButtons()
    button.onClick?.()
    renderViewer({})
    expect(state.effectDeps[1]).toContain(1)

    // 旧连接收掉，重新申请票据、新建连接
    for (const cleanup of cleanups) cleanup?.()
    expect(first?.disconnect).toHaveBeenCalledTimes(1)
    cleanups = state.effects.map((effect) => effect())
    // 新一轮连接刚起步时画面回到「正在连接」，上一轮的报错撤掉
    const connecting = renderViewer({})
    expect(connecting).toContain('正在连接桌面')
    expect(connecting).not.toContain('重新连接')
    expect(connecting).not.toContain('连接中断')
    await Promise.resolve()
    await Promise.resolve()
    expect(api).toHaveBeenCalledTimes(2)
    expect(state.rfb).not.toBe(first)

    state.rfb?.listeners.get('connect')?.({})
    expect(renderViewer({})).not.toContain('重新连接')
  })

  it('offers reconnect after a clean disconnect too', async () => {
    cleanups = state.effects.map((effect) => effect())
    await Promise.resolve()
    await Promise.resolve()
    state.rfb?.listeners.get('connect')?.({})
    state.rfb?.listeners.get('disconnect')?.({ detail: { clean: true } })
    const closed = renderViewer({})
    expect(closed).toContain('桌面已断开')
    expect(reconnectButtons()).toHaveLength(1)
  })
})
