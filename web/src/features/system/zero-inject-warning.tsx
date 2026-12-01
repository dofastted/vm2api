import { AlertTriangle } from 'lucide-react'
import { cn } from '@/lib/utils'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { buttonVariants } from '@/components/ui/button'

const ZERO_INJECT_NOTICE_TITLE = '说明事项'

const ZERO_INJECT_NOTICE_ITEMS = [
  '必须使用 Setup Token / Cookie 换票才能使用。',
  '开启 0 注入后封号率极高，请务必评估风险后再确认启用。',
] as const

export function ZeroInjectNotice({ className }: { className?: string }) {
  return (
    <div
      role='alert'
      data-testid='zero-inject-notice'
      className={cn(
        'rounded-xl border border-destructive/35 bg-destructive/5 px-3.5 py-3 text-xs leading-5',
        className
      )}
    >
      <div className='flex items-center gap-2 font-semibold text-destructive'>
        <AlertTriangle className='size-4 shrink-0' aria-hidden />
        <span>{ZERO_INJECT_NOTICE_TITLE}</span>
      </div>
      <ul className='mt-2 list-disc space-y-1 pl-5 text-foreground/90'>
        {ZERO_INJECT_NOTICE_ITEMS.map((item) => (
          <li key={item}>{item}</li>
        ))}
      </ul>
    </div>
  )
}

export function ZeroInjectConfirmDialog({
  open,
  onOpenChange,
  onConfirm,
  confirmLabel = '已知晓风险，确认开启',
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onConfirm: () => void
  confirmLabel?: string
}) {
  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent data-testid='zero-inject-confirm-dialog'>
        <AlertDialogHeader>
          <AlertDialogTitle className='flex items-center gap-2 text-destructive'>
            <AlertTriangle className='size-5 shrink-0' aria-hidden />
            <span>高风险警告：确认开启 0 注入？</span>
          </AlertDialogTitle>
          <AlertDialogDescription asChild>
            <div className='space-y-2.5 pt-1 text-sm text-foreground/90'>
              <p className='text-muted-foreground'>
                开启 0 注入前请确认你已了解以下限制与风险：
              </p>
              <ul className='list-disc space-y-1.5 rounded-lg border border-destructive/30 bg-destructive/5 py-2.5 pr-3 pl-7 text-xs leading-5 text-foreground'>
                {ZERO_INJECT_NOTICE_ITEMS.map((item) => (
                  <li key={item} className='font-medium'>
                    {item}
                  </li>
                ))}
              </ul>
            </div>
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel className='cursor-pointer'>取消</AlertDialogCancel>
          <AlertDialogAction
            className={cn(
              buttonVariants({ variant: 'destructive' }),
              'cursor-pointer'
            )}
            onClick={() => {
              onOpenChange(false)
              onConfirm()
            }}
          >
            {confirmLabel}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}
