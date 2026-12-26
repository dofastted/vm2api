import {
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { X } from 'lucide-react'
import { cn } from '@/lib/utils'

/** 往下拖过这么多就关。 */
const CLOSE_AT = 90

/**
 * 从下方升起的面板。拖动条和标题行都能往下拉来关闭；关闭一律走 `onOpenChange`，
 * 调用方用 `useCloseGuard` 拦下时面板会弹回原位。
 */
export function BottomSheet({
  open,
  onOpenChange,
  title,
  description,
  footer,
  className,
  onCloseAutoFocus,
  children,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  title: ReactNode
  description?: ReactNode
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
      return
    }
    onOpenChange(false)
    // 真关上了就从手指松开的位置接着滑走；被拦下的弹回去。
    requestAnimationFrame(() => {
      if (ref.current?.dataset.state === 'open') shift(0)
    })
  }

  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <Dialog.Portal>
        <Dialog.Overlay className='m-shade' />
        <Dialog.Content
          ref={ref}
          data-dragging={dragging ? '' : undefined}
          className={cn('vm-ed m-sheet', className)}
          {...(description ? {} : { 'aria-describedby': undefined })}
          // 聚焦面板本身，免得一打开就停在某个按钮上。
          onOpenAutoFocus={(e) => {
            e.preventDefault()
            ref.current?.focus({ preventScroll: true })
          }}
          onCloseAutoFocus={onCloseAutoFocus}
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
