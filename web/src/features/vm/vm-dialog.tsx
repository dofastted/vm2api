import {
  Suspense,
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from 'react'
import type { Vm } from '@/types/panel-vm'
import { Maximize2, Minimize2 } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { SlotIdentity } from '@/components/platform-chip'
import { keepFocusOnDisable, restoreDialogFocus } from './dialog-focus'
import { useDialogResize } from './dialog-resize'
import { useSessionPanel } from './use-session-panel'
import { VmDialogContext } from './vm-dialog-actions'

export type VmDialogProps = {
  vm: Vm
  open: boolean
  onOpenChange: (open: boolean) => void
  returnFocusRef?: RefObject<HTMLElement | null>
}

export function VmDialog({
  vm,
  description,
  onEscapeKeyDown,
  initialFocusRef,
  closeLabel = '关闭',
  closeDisabled = false,
  open,
  onOpenChange,
  returnFocusRef,
  title,
  children,
  keepAlive,
  blocked,
  wide,
  expanded,
  resizable,
}: Omit<VmDialogProps, 'vm'> &
  (
    { vm: Vm; description?: never } | { vm?: undefined; description: ReactNode }
  ) & {
    onEscapeKeyDown?: (event: KeyboardEvent) => void
    initialFocusRef?: RefObject<HTMLElement | null>
    closeLabel?: ReactNode
    closeDisabled?: boolean
    title: string
    children: ReactNode
    keepAlive?: boolean
    blocked?: boolean
    wide?: boolean
    expanded?: boolean
    /**
     * 传入本机存储键即开启尺寸可调：右下角拖拽、标题栏「最大化/还原」、记住尺寸。
     * 正文改为弹性填充（不再自身滚动），适合放需要尽量大显示区的面板。
     */
    resizable?: string
  }) {
  const [actions, setActions] = useState<HTMLDivElement | null>(null)
  const [pending, setPending] = useState(false)
  const content = useRef<HTMLDivElement>(null)
  const close = useRef<HTMLButtonElement>(null)
  const resize = useDialogResize(resizable, content)
  const attachContent = useCallback((dialog: HTMLDivElement | null) => {
    content.current = dialog
    if (!dialog) return
    const detach = keepFocusOnDisable(dialog, close)
    return () => {
      detach()
      content.current = null
    }
  }, [])
  const submittedFrom = useRef<HTMLElement | null>(null)
  useLayoutEffect(() => {
    const dialog = content.current
    if (!open || !dialog) {
      submittedFrom.current = null
      return
    }
    const active = document.activeElement
    if (pending) {
      // Chrome 可能在布局提交后才让已禁用的按钮失焦，先把焦点移到外壳。
      if (active !== document.body && !dialog.contains(active)) return
      if (document.querySelector('[role="alertdialog"][data-state="open"]'))
        return
      submittedFrom.current =
        active instanceof HTMLElement && dialog.contains(active) ? active : null
      dialog.focus({ preventScroll: true })
      return
    }
    const button = submittedFrom.current
    submittedFrom.current = null
    if (
      active === dialog &&
      button &&
      dialog.contains(button) &&
      !button.matches(':disabled')
    ) {
      button.focus({ preventScroll: true })
    }
  }, [open, pending])
  const body = (
    <Suspense fallback={<p role='status'>正在加载{title}…</p>}>
      {children}
    </Suspense>
  )
  const session = useSessionPanel(body)
  return (
    <VmDialogContext.Provider
      value={{ actions: blocked ? null : actions, setPending }}
    >
      <Dialog
        open={open}
        onOpenChange={(next) => !pending && onOpenChange(next)}
      >
        <DialogContent
          ref={attachContent}
          aria-busy={pending}
          showCloseButton={false}
          onEscapeKeyDown={onEscapeKeyDown}
          style={resize?.style}
          className={cn(
            'flex flex-col gap-0 overflow-hidden p-0 text-sm wrap-anywhere outline-none',
            expanded ? 'sm:max-w-4xl' : wide ? 'sm:max-w-2xl' : 'sm:max-w-xl',
            resize && 'transition-none',
            resize?.state?.maximized && 'rounded-none border-0'
          )}
          onClick={(event) => event.stopPropagation()}
          onKeyDown={(event) => {
            if (
              pending &&
              event.key === 'Tab' &&
              event.target === content.current
            )
              event.preventDefault()
          }}
          onOpenAutoFocus={(event) => {
            event.preventDefault()
            const target = initialFocusRef?.current ?? content.current
            target?.focus({ preventScroll: true })
          }}
          onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
        >
          <DialogHeader
            className={cn(
              'shrink-0 gap-1 border-b p-4 text-start sm:px-6',
              resize && 'flex-row items-start justify-between gap-3'
            )}
          >
            <div className='flex min-w-0 flex-col gap-1'>
              <DialogTitle>{title}</DialogTitle>
              <DialogDescription className='flex flex-wrap items-center gap-2'>
                {vm ? (
                  <>
                    <SlotIdentity
                      vm={vm}
                      compact
                      className='[&>span:last-child]:whitespace-normal'
                    />
                    <code>{vm.id}</code>
                  </>
                ) : (
                  description
                )}
              </DialogDescription>
            </div>
            {resize ? (
              <Button
                type='button'
                variant='ghost'
                size='icon'
                className='-me-2 -mt-1 size-8 shrink-0'
                aria-pressed={resize.state?.maximized}
                aria-label='最大化'
                title={resize.state?.maximized ? '还原' : '最大化'}
                onClick={resize.toggleMaximized}
              >
                {resize.state?.maximized ? <Minimize2 /> : <Maximize2 />}
              </Button>
            ) : null}
          </DialogHeader>
          <div
            inert={pending}
            className={cn(
              'min-h-0 overscroll-contain p-4 sm:px-6',
              resize
                ? 'flex flex-1 flex-col gap-3 overflow-hidden'
                : 'space-y-4 overflow-y-auto'
            )}
          >
            {keepAlive ? session.outlet : body}
          </div>
          <DialogFooter className='shrink-0 flex-row flex-wrap items-center justify-end border-t p-4 pb-[max(1rem,env(safe-area-inset-bottom))] sm:px-6'>
            <Button
              ref={close}
              variant='outline'
              disabled={pending || closeDisabled}
              onClick={() => onOpenChange(false)}
            >
              {closeLabel}
            </Button>
            <div ref={setActions} className='contents' />
          </DialogFooter>
          {resize?.grip}
        </DialogContent>
      </Dialog>
      {keepAlive && session.panel}
    </VmDialogContext.Provider>
  )
}
