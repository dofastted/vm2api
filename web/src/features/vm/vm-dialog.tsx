import {
  Suspense,
  useCallback,
  useContext,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from 'react'
import type { Vm } from '@/types/panel-vm'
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
import { useSessionPanel } from './use-session-panel'
import { VmWritesContext } from './vm-confirm-dialog'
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
  trackWrites,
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
    trackWrites?: boolean
  }) {
  const [actions, setActions] = useState<HTMLDivElement | null>(null)
  const [submitting, setPending] = useState(false)
  const writes = useContext(VmWritesContext)
  const pending =
    submitting || Boolean(trackWrites && vm && writes.includes(vm.id))
  const content = useRef<HTMLDivElement>(null)
  const close = useRef<HTMLButtonElement>(null)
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
          className={cn(
            'flex flex-col gap-0 overflow-hidden p-0 text-sm wrap-anywhere outline-none',
            expanded ? 'sm:max-w-4xl' : wide ? 'sm:max-w-2xl' : 'sm:max-w-xl'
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
          <DialogHeader className='shrink-0 gap-1 border-b p-4 text-start sm:px-6'>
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
          </DialogHeader>
          <div
            inert={pending}
            className='min-h-0 space-y-4 overflow-y-auto overscroll-contain p-4 sm:px-6'
          >
            {keepAlive ? session.outlet : body}
          </div>
          <DialogFooter className='max-h-[40dvh] shrink-0 flex-row flex-wrap items-center justify-end overflow-y-auto border-t p-4 pb-[max(1rem,env(safe-area-inset-bottom))] sm:px-6'>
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
        </DialogContent>
      </Dialog>
      {keepAlive && session.panel}
    </VmDialogContext.Provider>
  )
}
