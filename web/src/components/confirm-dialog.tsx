import { useEffect, useRef } from 'react'
import { cn } from '@/lib/utils'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'

type ConfirmDialogProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  title: React.ReactNode
  disabled?: boolean
  desc: React.JSX.Element | string
  cancelBtnText?: string
  confirmText?: React.ReactNode
  destructive?: boolean
  isLoading?: boolean
  className?: string
  children?: React.ReactNode
} & (
  | { form: string; handleConfirm?: undefined }
  | { form?: undefined; handleConfirm: () => void }
)

export function ConfirmDialog(props: ConfirmDialogProps) {
  const {
    open,
    onOpenChange,
    title,
    desc,
    children,
    className,
    confirmText,
    cancelBtnText,
    destructive,
    isLoading,
    disabled = false,
    form,
    handleConfirm,
  } = props

  const contentRef = useRef<HTMLDivElement>(null)
  const restoreFocusRef = useRef<HTMLElement | null>(null)

  useEffect(() => {
    if (!open || !isLoading) return
    const content = contentRef.current
    if (!content || typeof document === 'undefined') return
    const active = document.activeElement
    const activeDisabled =
      active !== null &&
      'matches' in active &&
      typeof active.matches === 'function' &&
      active.matches(':disabled')
    if (!content.contains(active) || activeDisabled) {
      content.focus({ preventScroll: true })
    }
  }, [open, isLoading])

  const handleOpenChange = (nextOpen: boolean) => {
    if (isLoading && !nextOpen) return
    onOpenChange(nextOpen)
  }

  return (
    <AlertDialog open={open} onOpenChange={handleOpenChange}>
      <AlertDialogContent
        ref={contentRef}
        tabIndex={-1}
        className={cn('outline-none', className)}
        onOpenAutoFocus={(event) => {
          if (typeof document !== 'undefined') {
            const active = document.activeElement
            restoreFocusRef.current =
              active instanceof HTMLElement &&
              active !== document.body &&
              !contentRef.current?.contains(active)
                ? active
                : null
          }
          if (isLoading) {
            event.preventDefault()
            contentRef.current?.focus({ preventScroll: true })
          }
        }}
        onCloseAutoFocus={(event) => {
          event.preventDefault()
          const target = restoreFocusRef.current
          restoreFocusRef.current = null
          if (target && target !== document.body && target.isConnected) {
            target.focus({ preventScroll: true })
          }
        }}
        onEscapeKeyDown={(event) => {
          if (isLoading) event.preventDefault()
        }}
      >
        <AlertDialogHeader className='text-start'>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div>{desc}</div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        {children}
        <AlertDialogFooter>
          <AlertDialogCancel disabled={isLoading}>
            {cancelBtnText ?? '取消'}
          </AlertDialogCancel>
          <Button
            type={form ? 'submit' : 'button'}
            form={form}
            onClick={handleConfirm}
            variant={destructive ? 'destructive' : 'default'}
            loading={Boolean(isLoading)}
            disabled={disabled || isLoading}
          >
            {confirmText ?? '确认'}
          </Button>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}
