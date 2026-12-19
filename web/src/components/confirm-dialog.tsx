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
  initialFocusRef?: React.RefObject<HTMLElement | null>
  returnFocusRef?: React.RefObject<HTMLElement | null>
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
    initialFocusRef,
    returnFocusRef,
  } = props

  const contentRef = useRef<HTMLDivElement>(null)
  const restoreFocusRef = useRef<HTMLElement | null>(null)
  const explicitReturnFocusRef =
    useRef<React.RefObject<HTMLElement | null> | null>(null)
  const fallbackFocusRef = useRef<HTMLElement[]>([])

  const focusContentIfLost = () => {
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
  }

  useEffect(() => {
    if (!open || !isLoading) return
    focusContentIfLost()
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
          explicitReturnFocusRef.current = returnFocusRef ?? null
          if (typeof document !== 'undefined') {
            const active = document.activeElement
            const trigger =
              active instanceof HTMLElement &&
              active !== document.body &&
              !contentRef.current?.contains(active)
                ? active
                : null
            restoreFocusRef.current = trigger
            fallbackFocusRef.current = collectAdjacentFocusables(trigger)
          } else {
            restoreFocusRef.current = null
            fallbackFocusRef.current = []
          }
          if (isLoading) {
            event.preventDefault()
            contentRef.current?.focus({ preventScroll: true })
          } else if (initialFocusRef?.current) {
            event.preventDefault()
            initialFocusRef.current.focus({ preventScroll: true })
          }
        }}
        onCloseAutoFocus={(event) => {
          event.preventDefault()
          const target = resolveReturnFocusTarget(
            explicitReturnFocusRef.current?.current,
            restoreFocusRef.current,
            fallbackFocusRef.current
          )
          explicitReturnFocusRef.current = null
          restoreFocusRef.current = null
          fallbackFocusRef.current = []
          if (target) {
            target.focus({ preventScroll: true })
          }
        }}
        onEscapeKeyDown={(event) => {
          if (isLoading) event.preventDefault()
        }}
        onMouseDown={(event) => {
          if (!isLoading) return
          const target = event.target as HTMLElement | null
          if (
            target?.closest?.(
              'input:not(:disabled),textarea:not(:disabled),select:not(:disabled)'
            )
          ) {
            return
          }
          event.preventDefault()
          focusContentIfLost()
        }}
        onBlur={(event) => {
          if (!open || !isLoading) return
          const content = contentRef.current
          if (!content) return
          const next = event.relatedTarget as Node | null
          if (next && content.contains(next)) return
          if (
            typeof document !== 'undefined' &&
            typeof document.hasFocus === 'function' &&
            !document.hasFocus()
          ) {
            return
          }
          content.focus({ preventScroll: true })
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

const FOCUSABLE_SELECTOR =
  'button,a[href],input,select,textarea,[tabindex]:not([tabindex="-1"])'

function isFocusableTarget(
  el: HTMLElement | null | undefined
): el is HTMLElement {
  if (!el?.isConnected) return false
  if (typeof document !== 'undefined' && el === document.body) return false
  if (
    (el as { disabled?: boolean }).disabled ||
    (typeof el.getAttribute === 'function' &&
      el.getAttribute('aria-disabled') === 'true')
  ) {
    return false
  }
  if (
    typeof el.getClientRects === 'function' &&
    el.getClientRects().length === 0
  )
    return false
  if (
    typeof getComputedStyle === 'function' &&
    getComputedStyle(el).visibility === 'hidden'
  ) {
    return false
  }
  return true
}

function collectAdjacentFocusables(active: HTMLElement | null): HTMLElement[] {
  if (
    !active ||
    typeof document === 'undefined' ||
    typeof document.querySelectorAll !== 'function'
  ) {
    return []
  }
  const all = Array.from(
    document.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)
  )
  const idx = all.indexOf(active)
  if (idx < 0) return []
  return [
    ...all.slice(idx + 1, idx + 8),
    ...all.slice(Math.max(0, idx - 8), idx).reverse(),
  ]
}

function resolveReturnFocusTarget(
  explicit: HTMLElement | null | undefined,
  trigger: HTMLElement | null,
  fallbacks: HTMLElement[]
): HTMLElement | null {
  if (isFocusableTarget(explicit)) return explicit
  if (isFocusableTarget(trigger)) return trigger
  for (const el of fallbacks) {
    if (isFocusableTarget(el)) return el
  }
  if (typeof document !== 'undefined') {
    const main =
      (typeof document.getElementById === 'function'
        ? document.getElementById('main-content')
        : null) ??
      (typeof document.querySelector === 'function'
        ? document.querySelector('main')
        : null)
    if (main instanceof HTMLElement && main.isConnected) return main
  }
  return null
}
