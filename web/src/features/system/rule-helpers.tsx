import { Suspense, lazy, useState, type ReactNode } from 'react'
import { RotateCcw, Trash2 } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'

const TIP_CLASS =
  'pointer-events-none absolute -top-8 left-1/2 z-50 -translate-x-1/2 rounded-md bg-foreground px-2 py-1 text-[11px] whitespace-nowrap text-background opacity-0 shadow-xs transition-opacity group-focus-within/tip:opacity-100 group-hover/tip:opacity-100'

export function RuleMoveButton({
  ariaLabel,
  boundaryLabel,
  tooltipText,
  disabled,
  icon,
  onClick,
}: {
  ariaLabel: string
  boundaryLabel: string
  tooltipText: string
  disabled: boolean
  icon: ReactNode
  onClick: () => void
}) {
  return (
    <span className='group/tip relative inline-flex'>
      <span
        tabIndex={disabled ? 0 : undefined}
        role={disabled ? 'note' : undefined}
        title={tooltipText}
        aria-label={disabled ? boundaryLabel : undefined}
        className={cn(
          'inline-flex rounded-md',
          disabled &&
            'cursor-not-allowed focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
        )}
      >
        <Button
          type='button'
          variant='outline'
          size='icon'
          aria-label={ariaLabel}
          disabled={disabled}
          className='size-6'
          onClick={onClick}
        >
          {icon}
        </Button>
      </span>
      <span role='tooltip' className={TIP_CLASS}>
        {tooltipText}
      </span>
    </span>
  )
}

const LazyConfirmDialog = lazy(() =>
  import('@/components/confirm-dialog').then((m) => ({
    default: m.ConfirmDialog,
  }))
)

export function ConfirmRuleDeleteButton({
  testId,
  ariaLabel,
  tooltipText,
  dialogTitle,
  dialogDescription,
  confirmText = '删除规则',
  buttonClassName = 'size-7',
  iconClassName = 'size-3.5',
  onConfirm,
}: {
  testId?: string
  ariaLabel: string
  tooltipText: string
  dialogTitle: string
  dialogDescription: string
  confirmText?: string
  buttonClassName?: string
  iconClassName?: string
  onConfirm: () => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <span className='group/tip relative inline-flex'>
        <Button
          type='button'
          variant='destructive-outline'
          size='icon'
          data-testid={testId}
          aria-label={ariaLabel}
          title={tooltipText}
          className={buttonClassName}
          onClick={() => setOpen(true)}
        >
          <Trash2 className={iconClassName} aria-hidden />
        </Button>
        <span
          role='tooltip'
          className='pointer-events-none absolute -top-8 left-1/2 z-50 -translate-x-1/2 rounded-md bg-foreground px-2 py-1 text-[11px] whitespace-nowrap text-background opacity-0 shadow-xs transition-opacity group-focus-within/tip:opacity-100 group-hover/tip:opacity-100'
        >
          {tooltipText}
        </span>
      </span>
      {open ? (
        <Suspense fallback={null}>
          <LazyConfirmDialog
            open={open}
            onOpenChange={setOpen}
            title={dialogTitle}
            desc={dialogDescription}
            confirmText={confirmText}
            destructive
            handleConfirm={() => {
              onConfirm()
              setOpen(false)
            }}
          />
        </Suspense>
      ) : null}
    </>
  )
}

export function ConfirmClearPromptButton({
  onConfirm,
}: {
  onConfirm: () => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button
        type='button'
        variant='destructive-outline'
        size='sm'
        data-testid='google-clear-global-prompt-btn'
        className='h-7 gap-1 px-2 text-xs'
        onClick={() => setOpen(true)}
      >
        <RotateCcw className='size-3' aria-hidden />
        清空全局提示词
      </Button>
      {open ? (
        <Suspense fallback={null}>
          <LazyConfirmDialog
            open={open}
            onOpenChange={setOpen}
            title='清空 Google 全局系统提示词？'
            desc='将清空当前草稿中的全局系统提示词内容，保存路由配置前可点击撤销修改恢复。'
            confirmText='清空全局提示词'
            destructive
            handleConfirm={() => {
              onConfirm()
              setOpen(false)
            }}
          />
        </Suspense>
      ) : null}
    </>
  )
}
