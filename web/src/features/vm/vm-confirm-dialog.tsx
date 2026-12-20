import { createContext } from 'react'
import type { Vm } from '@/types/panel-vm'
import { ConfirmDialog } from '@/components/confirm-dialog'

export const vmConfirmClass =
  'wrap-anywhere [&_[data-slot=alert-dialog-footer]]:flex-row [&_[data-slot=alert-dialog-footer]]:flex-wrap [&_[data-slot=alert-dialog-footer]]:justify-end [&_[data-slot=alert-dialog-footer]]:border-t [&_[data-slot=alert-dialog-footer]]:pt-4'

export function VmConfirmDialog({
  vm,
  title,
  error,
  children,
  ...props
}: React.ComponentProps<typeof ConfirmDialog> & {
  title: string
  vm: Vm | null
  error?: Error | string | null
}) {
  return (
    <ConfirmDialog
      {...props}
      destructive={props.destructive ?? true}
      className={vm?.gemini ? undefined : vmConfirmClass}
      title={vm && !vm.gemini ? `${title} ${vm.id}` : title}
    >
      {children}
      {error && (
        <p role='alert' className='text-sm text-destructive'>
          {typeof error === 'string' ? error : error.message}
        </p>
      )}
    </ConfirmDialog>
  )
}

export const VmWritesContext = createContext<readonly string[]>([])
