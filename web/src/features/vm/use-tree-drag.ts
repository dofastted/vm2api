import {
  useEffect,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from 'react'
import type { TreeMove } from './vm-tree-model'

/** 移动超过这么多像素才算拖动，否则还是点击。 */
const THRESHOLD = 6
/** 离屏幕上下边这么近时自动滚动。手机上下都有固定栏，要传大一些。 */
const EDGE = 72
/** 这些控件上按下不开始拖动。 */
const CONTROLS =
  'a, input, [role="switch"], [role="checkbox"], [data-slot-action], [aria-haspopup]'

type Drop = Pick<TreeMove, 'to' | 'side'>

/**
 * 方格和分支的拖动排序。用指针事件而不是 HTML5 拖放，触屏也能用：鼠标按住整块就能拖，
 * 触屏只认拖动柄，其余地方留给滚动。可拖的元素标 `data-drag-kind`、`data-drag-id`、
 * `data-drag-group`，只能落在同类同组的元素上。
 */
export function useTreeDrag(onMove: (move: TreeMove) => void, edge = EDGE) {
  const [drag, setDrag] = useState<{
    kind: TreeMove['kind']
    from: string
    drop: Drop | null
  } | null>(null)
  const stop = useRef<(() => void) | null>(null)
  useEffect(() => () => stop.current?.(), [])

  const onPointerDown = (e: ReactPointerEvent<HTMLElement>) => {
    const target = e.target as Element
    const source = target.closest<HTMLElement>('[data-drag-id]')
    if (e.button !== 0 || !source || !e.currentTarget.contains(source)) return
    const grip = target.closest('[data-drag-grip]')
    if (!grip && (e.pointerType !== 'mouse' || target.closest(CONTROLS))) return
    const kind = source.dataset.dragKind as TreeMove['kind']
    // 分支只能从标题那一行拖，方格之间的空白不算。
    if (kind === 'branch' && !target.closest('header')) return
    stop.current?.()
    const from = source.dataset.dragId ?? ''
    const group = source.dataset.dragGroup
    const { pointerId, clientX: startX, clientY: startY } = e
    let at = { x: startX, y: startY }
    let started = false
    let drop: Drop | null = null
    let frame = 0

    const locate = () => {
      const over = document
        .elementFromPoint(at.x, at.y)
        ?.closest<HTMLElement>(`[data-drag-kind="${kind}"]`)
      let next: Drop | null = null
      if (over && over !== source && over.dataset.dragGroup === group) {
        const box = over.getBoundingClientRect()
        const before =
          kind === 'tile'
            ? at.x < box.left + box.width / 2
            : at.y < box.top + box.height / 2
        next = {
          to: over.dataset.dragId ?? '',
          side: before ? 'before' : 'after',
        }
      }
      if (next?.to === drop?.to && next?.side === drop?.side) return
      drop = next
      setDrag({ kind, from, drop })
    }
    const scroll = () => {
      const step = at.y < edge ? -12 : at.y > window.innerHeight - edge ? 12 : 0
      if (step) {
        window.scrollBy(0, step)
        locate()
      }
      frame = requestAnimationFrame(scroll)
    }
    const move = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return
      at = { x: ev.clientX, y: ev.clientY }
      if (!started) {
        if (Math.hypot(at.x - startX, at.y - startY) < THRESHOLD) return
        started = true
        window.getSelection()?.removeAllRanges()
        setDrag({ kind, from, drop })
        frame = requestAnimationFrame(scroll)
      }
      ev.preventDefault()
      locate()
    }
    const end = () => {
      cancelAnimationFrame(frame)
      window.removeEventListener('pointermove', move)
      window.removeEventListener('pointerup', up)
      window.removeEventListener('pointercancel', cancel)
      window.removeEventListener('keydown', key, true)
      stop.current = null
      if (!started) return
      setDrag(null)
      // 松手后浏览器还会补一次 click，不能当成打开或收起。
      const swallow = (ev: Event) => {
        ev.preventDefault()
        ev.stopPropagation()
      }
      window.addEventListener('click', swallow, { capture: true, once: true })
      setTimeout(() => window.removeEventListener('click', swallow, true), 0)
    }
    const up = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return
      const done = drop
      end()
      if (done) onMove({ kind, from, ...done })
    }
    const cancel = (ev: PointerEvent) => {
      if (ev.pointerId === pointerId) end()
    }
    const key = (ev: KeyboardEvent) => {
      if (ev.key !== 'Escape' || !started) return
      ev.preventDefault()
      ev.stopPropagation()
      end()
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
    window.addEventListener('pointercancel', cancel)
    window.addEventListener('keydown', key, true)
    stop.current = end
  }
  return { drag, onPointerDown }
}
