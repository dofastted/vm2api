import {
  Suspense,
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
import { restoreDialogFocus } from './dialog-focus'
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
  open,
  onOpenChange,
  returnFocusRef,
  title,
  children,
  keepAlive,
  blocked,
  wide,
}: VmDialogProps & {
  title: string
  children: ReactNode
  keepAlive?: boolean
  blocked?: boolean
  wide?: boolean
}) {
  const [actions, setActions] = useState<HTMLDivElement | null>(null)
  const [pending, setPending] = useState(false)
  const content = useRef<HTMLDivElement>(null)
  useLayoutEffect(() => {
    if (pending && document.activeElement === document.body) {
      content.current?.focus({ preventScroll: true })
    }
  }, [pending])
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
          ref={content}
          aria-busy={pending}
          showCloseButton={false}
          className={cn(
            'flex flex-col gap-0 overflow-hidden p-0 text-sm wrap-anywhere outline-none',
            wide ? 'sm:max-w-2xl' : 'sm:max-w-xl'
          )}
          onClick={(event) => event.stopPropagation()}
          onOpenAutoFocus={(event) => {
            event.preventDefault()
            content.current?.focus({ preventScroll: true })
          }}
          onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
        >
          <DialogHeader className='shrink-0 gap-1 border-b p-4 text-start sm:px-6'>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription className='flex flex-wrap items-center gap-2'>
              <SlotIdentity
                vm={vm}
                compact
                className='[&>span:last-child]:whitespace-normal'
              />
              <code>{vm.id}</code>
            </DialogDescription>
          </DialogHeader>
          <div
            inert={pending}
            className='min-h-0 space-y-4 overflow-y-auto overscroll-contain p-4 sm:px-6'
          >
            {keepAlive ? session.outlet : body}
          </div>
          <DialogFooter className='shrink-0 flex-row flex-wrap items-center justify-end border-t p-4 pb-[max(1rem,env(safe-area-inset-bottom))] sm:px-6'>
            <Button
              variant='outline'
              disabled={pending}
              onClick={() => onOpenChange(false)}
            >
              关闭
            </Button>
            <div ref={setActions} className='contents' />
          </DialogFooter>
        </DialogContent>
      </Dialog>
      {keepAlive && session.panel}
    </VmDialogContext.Provider>
  )
}
