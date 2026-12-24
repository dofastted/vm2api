import {
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { X } from 'lucide-react'
import { cn } from '@/lib/utils'

/** 往下拖过这么多就关，往上拖过这么多就展开。 */
const CLOSE_AT = 90
const EXPAND_AT = -40

/**
 * 从下方升起的面板。拖动条和标题行都能往下拉来关闭；关闭一律走 `onOpenChange`，
 * 调用方用 `useCloseGuard` 拦下时面板会弹回原位。
 *
 * `peek` 用在全景图上：只占下半屏，不盖住也不锁住上面的内容，可以往上拉到全高。
 */
export function BottomSheet({
  open,
  onOpenChange,
  peek = false,
  expanded = false,
  onExpandedChange,
  title,
  description,
  tools,
  footer,
  className,
  onCloseAutoFocus,
  children,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  peek?: boolean
  expanded?: boolean
  onExpandedChange?: (expanded: boolean) => void
  title: ReactNode
  description?: ReactNode
  /** 关闭按钮左边的按钮。 */
  tools?: ReactNode
  footer?: ReactNode
  className?: string
  onCloseAutoFocus?: (e: Event) => void
  children: ReactNode
}) {
  const ref = useRef<HTMLDivElement>(null)
  const startY = useRef<number | null>(null)
  const [dragging, setDragging] = useState(false)
  const shift = (y: number) =>
    ref.current?.style.setProperty('--drag', `${Math.max(0, y)}px`)

  const onPointerDown = (e: ReactPointerEvent<HTMLElement>) => {
    if (e.button !== 0) return
    if ((e.target as Element).closest('button, a, input')) return
    startY.current = e.clientY
    e.currentTarget.setPointerCapture(e.pointerId)
    setDragging(true)
  }
  const onPointerMove = (e: ReactPointerEvent<HTMLElement>) => {
    if (startY.current != null) shift(e.clientY - startY.current)
  }
  const release = (e: ReactPointerEvent<HTMLElement>, cancelled = false) => {
    if (startY.current == null) return
    const moved = cancelled ? 0 : e.clientY - startY.current
    startY.current = null
    setDragging(false)
    if (moved <= CLOSE_AT) {
      shift(0)
      if (moved < EXPAND_AT) onExpandedChange?.(true)
      return
    }
    onOpenChange(false)
    // 真关上了就从手指松开的位置接着滑走；被拦下的弹回去。
    requestAnimationFrame(() => {
      if (ref.current?.dataset.state === 'open') shift(0)
    })
  }

  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange} modal={!peek}>
      <Dialog.Portal>
        {peek ? null : <Dialog.Overlay className='m-shade' />}
        <Dialog.Content
          ref={ref}
          data-peek={peek && !expanded ? '' : undefined}
          data-dragging={dragging ? '' : undefined}
          className={cn('vm-ed m-sheet', className)}
          {...(description ? {} : { 'aria-describedby': undefined })}
          // 聚焦面板本身，免得一打开就停在某个按钮上。
          onOpenAutoFocus={(e) => {
            e.preventDefault()
            ref.current?.focus({ preventScroll: true })
          }}
          onCloseAutoFocus={onCloseAutoFocus}
          onInteractOutside={(e) => {
            if (peek) e.preventDefault()
          }}
        >
          <header
            onPointerDown={onPointerDown}
            onPointerMove={onPointerMove}
            onPointerUp={release}
            onPointerCancel={(e) => release(e, true)}
          >
            <i aria-hidden className='grab' />
            <div className='min-w-0 flex-1'>
              <Dialog.Title>{title}</Dialog.Title>
              {description ? (
                <Dialog.Description>{description}</Dialog.Description>
              ) : null}
            </div>
            {tools}
            <Dialog.Close className='m-x' aria-label='关闭'>
              <X aria-hidden />
            </Dialog.Close>
          </header>
          {children}
          {footer ? <footer>{footer}</footer> : null}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  )
}
