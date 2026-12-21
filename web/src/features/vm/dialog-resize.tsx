import {
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent,
  type RefObject,
} from 'react'

/** 弹窗内容尺寸（CSS 像素） */
export type DialogSize = { width: number; height: number }
/** 记在本机的状态：上次手动调整后的尺寸，以及是否最大化 */
export type DialogResizeState = DialogSize & { maximized: boolean }

/** 弹窗与视口四边各留的空隙 */
const VIEWPORT_MARGIN = 16
/** 再小下去工具栏会被挤出去、画面没有高度 */
const MIN_SIZE: DialogSize = { width: 520, height: 480 }
const KEYBOARD_STEP = 32
/** 没有存档时宽度沿用弹窗自身的响应式宽度，高度占满可用高度 */
const DEFAULT_HEIGHT = '90dvh'

/** 夹到「不小于最小尺寸、不超出视口留边」；视口比最小尺寸还小时以视口为准 */
export function clampDialogSize(
  size: DialogSize,
  viewport: DialogSize
): DialogSize {
  return {
    width: Math.min(
      Math.max(size.width, MIN_SIZE.width),
      Math.max(viewport.width - VIEWPORT_MARGIN, 0)
    ),
    height: Math.min(
      Math.max(size.height, MIN_SIZE.height),
      Math.max(viewport.height - VIEWPORT_MARGIN, 0)
    ),
  }
}

/** 抓手贴在弹窗的行尾下角：左到右布局在右下，右到左布局在左下 */
const isRtl = (el: HTMLElement) => el.ownerDocument.dir === 'rtl'

function saveState(key: string, state: DialogResizeState) {
  try {
    localStorage.setItem(key, JSON.stringify(state))
  } catch {
    // 隐私模式 / 配额满：本次会话内仍生效
  }
}

/** 存档的宽松解析：宽高必须是正数；maximized 缺省或类型不对都按「未最大化」算 */
function parseSavedState(
  value: unknown
): (DialogSize & { maximized?: unknown }) | null {
  if (typeof value !== 'object' || value === null) return null
  const { width, height, maximized } = value as Partial<DialogResizeState>
  if (
    typeof width !== 'number' ||
    width <= 0 ||
    typeof height !== 'number' ||
    height <= 0
  )
    return null
  return { width, height, maximized }
}

/** 读出记住的状态；没有存档或存档损坏时返回 null（用默认尺寸），超出当前视口的部分夹回来。 */
export function readDialogResize(key: string): DialogResizeState | null {
  try {
    const raw = localStorage.getItem(key)
    if (!raw) return null
    const saved = parseSavedState(JSON.parse(raw))
    if (!saved) return null
    const viewport = { width: window.innerWidth, height: window.innerHeight }
    return {
      ...clampDialogSize(saved, viewport),
      maximized: saved.maximized === true,
    }
  } catch {
    // 存储被禁用或视口不可用：本次会话用默认尺寸
    return null
  }
}

/**
 * 让弹窗尺寸可调：右下角拖拽、标题栏「最大化/还原」，状态记在本机。
 * 没传 storageKey 时返回 null，弹窗保持原有行为。
 * 抓手离两边各留 6px：弹窗四角是圆角，贴死在角上的部分点不到，
 * 点穿了会落到遮罩上把弹窗关掉；留出这点距离也刚好避开页脚的「关闭」按钮。
 */
export function useDialogResize(
  storageKey: string | undefined,
  content: RefObject<HTMLElement | null>
) {
  const [state, setState] = useState<DialogResizeState | null>(() =>
    storageKey ? readDialogResize(storageKey) : null
  )
  // 最新状态的镜像：指针抬起、键盘微调时读写它，不依赖闭包里的旧渲染
  const latest = useRef(state)
  latest.current = state
  const drag = useRef<{
    pointerId: number
    x: number
    y: number
    size: DialogSize
    /** 拖动中算出的最新状态：指针抬起时渲染可能还没跟上，落盘以它为准 */
    next: DialogResizeState | null
  } | null>(null)
  if (!storageKey) return null

  const viewport = () => ({
    width: window.innerWidth,
    height: window.innerHeight,
  })
  const commit = (next: DialogResizeState) => {
    setState(next)
    latest.current = next
    saveState(storageKey, next)
  }

  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    const el = content.current
    if (!el || e.button !== 0) return
    e.currentTarget.setPointerCapture(e.pointerId)
    drag.current = {
      pointerId: e.pointerId,
      x: e.clientX,
      y: e.clientY,
      size: { width: el.offsetWidth, height: el.offsetHeight },
      next: null,
    }
  }
  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    const start = drag.current
    if (!start || start.pointerId !== e.pointerId) return
    // 右到左布局下抓手在左下角，向左拖才是变宽
    const dir = isRtl(e.currentTarget) ? -1 : 1
    const next = {
      ...clampDialogSize(
        {
          width: start.size.width + (e.clientX - start.x) * dir,
          height: start.size.height + (e.clientY - start.y),
        },
        viewport()
      ),
      maximized: false,
    }
    start.next = next
    setState(next)
  }
  const onPointerEnd = (e: PointerEvent<HTMLDivElement>) => {
    const start = drag.current
    if (!start || start.pointerId !== e.pointerId) return
    drag.current = null
    if (start.next) saveState(storageKey, start.next)
  }

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const horizontal = e.key === 'ArrowLeft' || e.key === 'ArrowRight'
    if (!horizontal && e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return
    e.preventDefault()
    const el = content.current
    const base =
      latest.current ??
      (el ? { width: el.offsetWidth, height: el.offsetHeight } : null)
    if (!base) return
    const grow = e.key === 'ArrowRight' || e.key === 'ArrowDown'
    const step = (grow ? 1 : -1) * (e.shiftKey ? 4 : 1) * KEYBOARD_STEP
    const size = clampDialogSize(
      {
        // 右到左布局下向左才是变宽
        width:
          base.width +
          (horizontal ? step * (isRtl(e.currentTarget) ? -1 : 1) : 0),
        height: base.height + (horizontal ? 0 : step),
      },
      viewport()
    )
    commit({ ...size, maximized: false })
  }

  const toggleMaximized = () => {
    // 最大化前的尺寸留在存档里，还原时回到它
    const el = content.current
    const current = latest.current
    const size =
      current ??
      (el ? { width: el.offsetWidth, height: el.offsetHeight } : null)
    if (size) commit({ ...size, maximized: !current?.maximized })
  }

  const style: CSSProperties = state?.maximized
    ? {
        width: '100vw',
        height: '100dvh',
        maxWidth: '100vw',
        maxHeight: '100dvh',
      }
    : state
      ? {
          width: state.width,
          height: state.height,
          maxWidth: 'calc(100vw - 1rem)',
          maxHeight: 'calc(100dvh - 1rem)',
        }
      : { height: DEFAULT_HEIGHT }

  return {
    state,
    style,
    toggleMaximized,
    grip: state?.maximized ? null : (
      <div
        role='separator'
        tabIndex={0}
        aria-label='调整弹窗大小'
        title='拖动或用方向键调整大小'
        className='absolute end-1.5 bottom-1.5 z-10 flex size-4 cursor-nwse-resize touch-none items-center justify-center text-muted-foreground/70 outline-none after:absolute after:inset-x-0 after:top-full after:h-2.5 hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 rtl:cursor-nesw-resize rtl:[&>svg]:-scale-x-100'
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerEnd}
        onPointerCancel={onPointerEnd}
        onKeyDown={onKeyDown}
      >
        <svg
          aria-hidden='true'
          viewBox='0 0 10 10'
          className='size-2.5'
          fill='none'
          stroke='currentColor'
          strokeWidth='1.5'
          strokeLinecap='round'
        >
          <path d='M9 1 1 9M9 5.5 5.5 9' />
        </svg>
      </div>
    ),
  }
}
