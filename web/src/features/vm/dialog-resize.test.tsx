import type { ComponentProps, ReactElement, ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  clampDialogSize,
  readDialogResize,
  useDialogResize,
} from './dialog-resize'
import { VmDialog } from './vm-dialog'

// 与 novnc-viewer.test 同一套手法：桩掉 useState/useRef，把 hook 的状态握在手里，
// 渲染一次就拿到当次渲染的事件处理器。
const state = vi.hoisted(() => ({
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
}))
const resetHooks = () => {
  state.values = []
  state.refs = []
  state.cursor = 0
  state.refCursor = 0
}

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useState: (initial: unknown) => {
    const index = state.cursor++
    if (index >= state.values.length) {
      state.values[index] =
        typeof initial === 'function' ? (initial as () => unknown)() : initial
    }
    return [
      state.values[index],
      (next: unknown) => {
        state.values[index] =
          typeof next === 'function'
            ? (next as (prev: unknown) => unknown)(state.values[index])
            : next
      },
    ]
  },
  useRef: (initial: unknown) => {
    const index = state.refCursor++
    state.refs[index] ??= { current: initial }
    return state.refs[index]
  },
}))

// SSR 没有 Portal 宿主，把弹窗内容直接摊在标记里
vi.mock('@radix-ui/react-dialog', () => ({
  Root: ({ children }: { children: ReactNode }) => <>{children}</>,
  Portal: ({ children }: { children: ReactNode }) => <>{children}</>,
  Overlay: () => null,
  Content: ({ children, ref, ...props }: ComponentProps<'div'>) => (
    <div ref={ref} role='dialog' {...props}>
      {children}
    </div>
  ),
  Title: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  Description: ({ children }: { children: ReactNode }) => <p>{children}</p>,
}))

const KEY = 'kin.vm.desktop-dialog-size'
const screen = (width: number, height: number) => ({ width, height })
const windowOf = (size: { width: number; height: number }) => ({
  innerWidth: size.width,
  innerHeight: size.height,
})
const saved = (value: unknown) => ({ getItem: () => JSON.stringify(value) })
const stored = (raw: string) => ({ getItem: () => raw })
const DESKTOP = screen(1440, 900)

type Resize = NonNullable<ReturnType<typeof useDialogResize>>
type GripProps = {
  onPointerDown: (event: unknown) => void
  onPointerMove: (event: unknown) => void
  onPointerUp: (event: unknown) => void
  onKeyDown: (event: unknown) => void
}

const capturedRef: { current: Resize | null } = { current: null }
function Probe({
  storageKey,
  content,
  onRender,
}: {
  storageKey?: string
  content: unknown
  onRender: (resize: Resize | null) => void
}) {
  onRender(useDialogResize(storageKey, { current: content } as never))
  return null
}
/** 渲染一次 hook 并交出当次渲染的结果；事件处理器挂在返回的抓手元素上 */
function renderResize({
  content = null,
  storageKey,
}: { content?: unknown; storageKey?: string | null } = {}) {
  // 同一实例重新渲染：hook 状态与 ref 都延续上一次
  state.cursor = 0
  state.refCursor = 0
  renderToStaticMarkup(
    <Probe
      storageKey={storageKey === null ? undefined : (storageKey ?? KEY)}
      content={content}
      onRender={(resize) => {
        capturedRef.current = resize
      }}
    />
  )
  return capturedRef.current
}
const gripOf = (resize: Resize | null) =>
  resize?.grip as unknown as ReactElement<GripProps> | null

/** 每次调用都当作重新打开弹窗（hook 状态归零后重新读存档） */
function renderDialog(resizable?: string) {
  resetHooks()
  return renderToStaticMarkup(
    <VmDialog
      title='浏览器桌面'
      description='vm-01'
      open
      onOpenChange={() => {}}
      resizable={resizable}
    >
      <p>正文</p>
    </VmDialog>
  )
}

describe('clampDialogSize', () => {
  it('keeps sizes inside the minimum and the viewport margin', () => {
    expect(clampDialogSize({ width: 1200, height: 800 }, DESKTOP)).toEqual({
      width: 1200,
      height: 800,
    })
    expect(clampDialogSize({ width: 100, height: 100 }, DESKTOP)).toEqual({
      width: 520,
      height: 480,
    })
    expect(clampDialogSize({ width: 4000, height: 3000 }, DESKTOP)).toEqual({
      width: 1424,
      height: 884,
    })
  })

  it('follows the viewport when it is smaller than the minimum', () => {
    expect(
      clampDialogSize({ width: 1200, height: 800 }, screen(400, 300))
    ).toEqual({ width: 384, height: 284 })
    expect(clampDialogSize({ width: 1200, height: 800 }, screen(0, 0))).toEqual(
      { width: 0, height: 0 }
    )
  })
})

describe('readDialogResize', () => {
  beforeEach(() => {
    vi.stubGlobal('window', windowOf(DESKTOP))
    vi.stubGlobal('localStorage', saved(null))
  })

  it('returns null when nothing is remembered or storage is unavailable', () => {
    expect(readDialogResize(KEY)).toBeNull()
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('blocked')
      },
    })
    expect(readDialogResize(KEY)).toBeNull()
    vi.unstubAllGlobals()
    expect(readDialogResize(KEY)).toBeNull()
  })

  it('reads the remembered size and clamps it to the current viewport', () => {
    vi.stubGlobal(
      'localStorage',
      saved({ width: 1100, height: 700, maximized: true })
    )
    vi.stubGlobal('window', windowOf(screen(1920, 1600)))
    expect(readDialogResize(KEY)).toEqual({
      width: 1100,
      height: 700,
      maximized: true,
    })

    // 换到更小的屏幕后打开：尺寸夹回视口内，最大化状态照旧
    vi.stubGlobal('window', windowOf(screen(800, 600)))
    expect(readDialogResize(KEY)).toEqual({
      width: 784,
      height: 584,
      maximized: true,
    })
  })

  it('ignores corrupted records', () => {
    for (const raw of [
      'not json',
      'null',
      '[]',
      JSON.stringify({ width: '1100', height: 700 }),
      JSON.stringify({ width: 1100, height: -1 }),
      JSON.stringify({ width: 1100 }),
    ]) {
      vi.stubGlobal('localStorage', stored(raw))
      expect(readDialogResize(KEY), raw).toBeNull()
    }
  })

  it('treats a missing or malformed maximized flag as not maximized', () => {
    vi.stubGlobal('localStorage', saved({ width: 1100, height: 700 }))
    expect(readDialogResize(KEY)).toEqual({
      width: 1100,
      height: 700,
      maximized: false,
    })
  })
})

describe('useDialogResize pointer and keyboard resizing', () => {
  const setItem = vi.fn()
  const content = { offsetWidth: 896, offsetHeight: 810 }
  const target = { setPointerCapture: vi.fn(), ownerDocument: { dir: 'ltr' } }
  const pointer = (x: number, y: number, pointerId = 1) => ({
    pointerId,
    clientX: x,
    clientY: y,
    button: 0,
    currentTarget: target,
  })
  const reRender = () => renderResize({ content })

  beforeEach(() => {
    resetHooks()
    capturedRef.current = null
    setItem.mockReset()
    target.setPointerCapture.mockReset()
    target.ownerDocument = { dir: 'ltr' }
    vi.stubGlobal('window', windowOf(screen(1920, 1600)))
    vi.stubGlobal('localStorage', { getItem: () => null, setItem })
  })

  it('is off without a storage key', () => {
    expect(renderResize({ storageKey: null })).toBeNull()
  })

  it('starts at the default size and remembers the dragged size on release', () => {
    const resize = reRender()!
    expect(resize.state).toBeNull()
    expect(resize.style).toEqual({ height: '90dvh' })

    const grip = gripOf(resize)!
    grip.props.onPointerDown(pointer(100, 100))
    expect(target.setPointerCapture).toHaveBeenCalledWith(1)

    // 拖动过程中只更新尺寸，不落盘
    grip.props.onPointerMove(pointer(400, 500))
    expect(setItem).not.toHaveBeenCalled()
    const dragged = reRender()!
    expect(dragged.state).toEqual({
      width: 1196,
      height: 1210,
      maximized: false,
    })
    expect(dragged.style).toMatchObject({ width: 1196, height: 1210 })

    grip.props.onPointerUp(pointer(400, 500))
    expect(setItem).toHaveBeenCalledWith(
      KEY,
      JSON.stringify({ width: 1196, height: 1210, maximized: false })
    )
  })

  it('remembers the last dragged size even when the render has not caught up', () => {
    const grip = gripOf(reRender())!
    grip.props.onPointerDown(pointer(100, 100))
    grip.props.onPointerMove(pointer(300, 300))
    grip.props.onPointerMove(pointer(420, 260))
    // 两次移动之间没有重新渲染：落盘仍以最后一次移动为准
    grip.props.onPointerUp(pointer(420, 260))
    expect(setItem).toHaveBeenCalledWith(
      KEY,
      JSON.stringify({ width: 1216, height: 970, maximized: false })
    )
    // 松开后的移动不再改动尺寸
    grip.props.onPointerMove(pointer(600, 600))
    expect(reRender()!.state).toEqual({
      width: 1216,
      height: 970,
      maximized: false,
    })
  })

  it('clamps a drag to the viewport and ignores moves from another pointer', () => {
    const grip = gripOf(reRender())!
    grip.props.onPointerDown(pointer(0, 0))
    grip.props.onPointerMove(pointer(5000, 5000))
    expect(reRender()!.state).toEqual({
      width: 1904,
      height: 1584,
      maximized: false,
    })

    grip.props.onPointerMove(pointer(1, 1, 2))
    expect(reRender()!.state).toMatchObject({ width: 1904, height: 1584 })
  })

  it('grows leftwards when the layout is right-to-left', () => {
    target.ownerDocument = { dir: 'rtl' }
    const grip = gripOf(reRender())!
    grip.props.onPointerDown(pointer(100, 100))
    grip.props.onPointerMove(pointer(50, 100))
    expect(reRender()!.state).toMatchObject({ width: 946, height: 810 })
  })

  it('resizes with arrow keys and remembers each step', () => {
    const grip = gripOf(reRender())!
    const key = (name: string, shiftKey = false) => {
      const preventDefault = vi.fn()
      grip.props.onKeyDown({
        key: name,
        shiftKey,
        preventDefault,
        currentTarget: target,
      })
      return preventDefault
    }

    expect(key('ArrowRight')).toHaveBeenCalledTimes(1)
    expect(key('ArrowDown', true)).toHaveBeenCalledTimes(1)
    expect(key('Enter')).not.toHaveBeenCalled()
    expect(reRender()!.state).toEqual({
      width: 928,
      height: 938,
      maximized: false,
    })
    expect(setItem).toHaveBeenNthCalledWith(
      1,
      KEY,
      JSON.stringify({ width: 928, height: 810, maximized: false })
    )
    expect(setItem).toHaveBeenNthCalledWith(
      2,
      KEY,
      JSON.stringify({ width: 928, height: 938, maximized: false })
    )

    // 缩到下限就停住
    for (let i = 0; i < 10; i++) key('ArrowUp', true)
    expect(reRender()!.state).toMatchObject({ width: 928, height: 480 })
  })

  it('maximizes with the pre-maximize size kept, then restores it', () => {
    reRender()!.toggleMaximized()
    expect(setItem).toHaveBeenCalledWith(
      KEY,
      JSON.stringify({ width: 896, height: 810, maximized: true })
    )

    const maximized = reRender()!
    expect(maximized.grip).toBeNull()
    expect(maximized.style).toEqual({
      width: '100vw',
      height: '100dvh',
      maxWidth: '100vw',
      maxHeight: '100dvh',
    })

    maximized.toggleMaximized()
    const restored = reRender()!
    expect(restored.state).toEqual({
      width: 896,
      height: 810,
      maximized: false,
    })
    expect(restored.style).toMatchObject({ width: 896, height: 810 })
  })
})

describe('VmDialog resizable shell', () => {
  beforeEach(() => {
    vi.stubGlobal('window', windowOf(DESKTOP))
    vi.stubGlobal('localStorage', saved(null))
  })

  it('keeps the scrolling body and plain header when resizing is off', () => {
    const html = renderDialog()
    expect(html).not.toContain('调整弹窗大小')
    expect(html).not.toContain('aria-label="最大化"')
    expect(html).not.toContain('style=')
    expect(html).toContain(
      'class="min-h-0 overscroll-contain p-4 sm:px-6 space-y-4 overflow-y-auto"'
    )
  })

  it('fills the available height and shows the grip and maximize control when on', () => {
    const html = renderDialog(KEY)
    expect(html).toContain('style="height:90dvh"')
    expect(html).toContain('aria-label="调整弹窗大小"')
    expect(html).toContain('aria-label="最大化"')
    expect(html).not.toContain('aria-pressed="true"')
    expect(html).toContain(
      'class="min-h-0 overscroll-contain p-4 sm:px-6 flex flex-1 flex-col gap-3 overflow-hidden"'
    )
    // 尺寸跟着指针走，不能被弹窗自带的过渡动画拖慢
    expect(html).toMatch(/class="[^"]*transition-none/)
  })

  it('applies the remembered size and hides the grip while maximized', () => {
    vi.stubGlobal(
      'localStorage',
      saved({ width: 1200, height: 800, maximized: false })
    )
    expect(renderDialog(KEY)).toContain(
      'style="width:1200px;height:800px;max-width:calc(100vw - 1rem);max-height:calc(100dvh - 1rem)"'
    )

    vi.stubGlobal(
      'localStorage',
      saved({ width: 1200, height: 800, maximized: true })
    )
    const html = renderDialog(KEY)
    expect(html).toContain('aria-pressed="true"')
    expect(html).toContain('title="还原"')
    expect(html).toContain('width:100vw')
    expect(html).toMatch(/class="[^"]*rounded-none border-0"/)
    expect(html).not.toContain('调整弹窗大小')
  })
})
