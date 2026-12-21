import type { ComponentProps } from 'react'
import type { Vm } from '@/types/panel-vm'
import { ConfirmDialog } from '@/components/confirm-dialog'

export function VmConfirmDialog({
  vm,
  title,
  error,
  children,
  ...props
}: ComponentProps<typeof ConfirmDialog> & {
  title: string
  vm: Vm | null
  error?: Error | string | null
}) {
  return (
    <ConfirmDialog
      {...props}
      destructive
      className={
        vm?.gemini
          ? undefined
          : 'wrap-anywhere [&_[data-slot=alert-dialog-footer]]:flex-row [&_[data-slot=alert-dialog-footer]]:flex-wrap [&_[data-slot=alert-dialog-footer]]:justify-end [&_[data-slot=alert-dialog-footer]]:border-t [&_[data-slot=alert-dialog-footer]]:pt-4'
      }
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
