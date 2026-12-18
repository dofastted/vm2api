import {
  cloneElement,
  isValidElement,
  useId,
  useState,
  type ComponentProps,
  type KeyboardEvent,
} from 'react'
import { Check, ChevronDown, Copy, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'

export const COARSE_TARGET_CLASS =
  'relative pointer-coarse:after:content-[""] pointer-coarse:after:absolute pointer-coarse:after:left-1/2 pointer-coarse:after:top-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

export const RISK_TAB_TRIGGER_CLASS =
  'flex-none gap-1.5 border border-transparent px-2.5 py-1.5 text-xs data-[state=active]:border-select-border data-[state=active]:bg-select-surface data-[state=active]:shadow-none dark:data-[state=active]:border-select-border dark:data-[state=active]:bg-select-surface'

export function linesOf(text: string) {
  return text
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
}

export function LoadError({ error }: { error: unknown }) {
  return (
    <p className='p-4 text-sm text-destructive' role='alert'>
      {(error as Error).message}
    </p>
  )
}

export function LoadingPulse({ className }: { className?: string }) {
  return (
    <div
      className={cn(
        'h-40 animate-pulse bg-muted/40 motion-reduce:animate-none',
        className
      )}
      aria-busy='true'
    />
  )
}

export function nextRadioIndex(
  count: number,
  current: number,
  key: string
): number | null {
  if (count <= 0) return null
  if (key === 'ArrowRight' || key === 'ArrowDown') return (current + 1) % count
  if (key === 'ArrowLeft' || key === 'ArrowUp') {
    return (current - 1 + count) % count
  }
  if (key === 'Home') return 0
  return key === 'End' ? count - 1 : null
}

export function handleRovingRadioKeyDown(
  event: KeyboardEvent<HTMLElement>,
  count: number,
  current: number,
  onSelect: (index: number) => void
) {
  const next = nextRadioIndex(count, current, event.key)
  if (next === null) return
  event.preventDefault()
  onSelect(next)
  event.currentTarget.parentElement
    ?.querySelectorAll<HTMLButtonElement>('[role="radio"]')
    ?.[next]?.focus()
}

function SvgIcon({ className, d }: { className: string; d: string }) {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className={className}
    >
      <path d={d} />
    </svg>
  )
}

export function Trash2Icon() {
  return (
    <SvgIcon
      className='lucide lucide-trash2 size-3.5'
      d='M10 11v6M14 11v6M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6M3 6h18M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2'
    />
  )
}

export function PencilIcon() {
  return (
    <SvgIcon
      className='lucide lucide-pencil size-3.5'
      d='M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497zM15 5l4 4'
    />
  )
}

export function MoreDotsIcon() {
  return (
    <SvgIcon
      className='lucide lucide-ellipsis size-4'
      d='M12 12h.01M19 12h.01M5 12h.01'
    />
  )
}

export function ResetButton({
  label,
  className,
  onClick,
}: {
  label: string
  className?: string
  onClick: () => void
}) {
  return (
    <Button
      type='button'
      size='sm'
      variant='destructive-outline'
      className={cn('cursor-pointer', className)}
      onClick={onClick}
    >
      <RotateCcw aria-hidden='true' />
      {label}
    </Button>
  )
}

export function TrashButton({
  children,
  className,
  size = 'sm',
  ...props
}: ComponentProps<typeof Button>) {
  return (
    <Button
      type='button'
      size={size}
      variant='destructive-outline'
      className={cn('cursor-pointer', className)}
      {...props}
    >
      <Trash2Icon />
      {children}
    </Button>
  )
}

export type PendingRiskAction = {
  title: string
  desc: string
  confirmText: string
  run: () => void
}

export function ActionConfirm({
  action,
  onClose,
}: {
  action: PendingRiskAction | null
  onClose: () => void
}) {
  return (
    <ConfirmDialog
      open={action !== null}
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
      title={action?.title || ''}
      desc={action?.desc || ''}
      confirmText={action?.confirmText || '确认'}
      cancelBtnText='取消'
      destructive
      isLoading={false}
      handleConfirm={() => {
        action?.run()
        onClose()
      }}
    />
  )
}

export function NumericDraftInput({
  value,
  min,
  max,
  requireMinOnChange,
  integer,
  onCommit,
  ...props
}: Omit<
  ComponentProps<typeof Input>,
  'type' | 'value' | 'onChange' | 'onBlur'
> & {
  value: number | string
  min: number
  max?: number
  requireMinOnChange?: boolean
  integer?: 'floor' | 'round'
  onCommit: (next: number) => void
}) {
  const [draft, setDraft] = useState<string | null>(null)
  const norm = (n: number) =>
    integer === 'floor' ? Math.floor(n) : integer ? Math.round(n) : n
  return (
    <Input
      {...props}
      type='number'
      min={min}
      max={max}
      value={draft ?? String(value)}
      onChange={(e) => {
        const raw = e.target.value
        setDraft(raw)
        const num = raw.trim() ? Number(raw) : Number.NaN
        if (Number.isFinite(num) && (!requireMinOnChange || num >= min)) {
          onCommit(norm(num))
        }
      }}
      onBlur={() => {
        const num = draft?.trim() ? Number(draft) : Number.NaN
        if (Number.isFinite(num)) {
          const v = norm(num)
          onCommit(Math.max(min, max !== undefined ? Math.min(max, v) : v))
        }
        setDraft(null)
      }}
    />
  )
}

export function CopyIconButton({
  value,
  label,
  toastText,
}: {
  value: string
  label: string
  toastText?: string
}) {
  const [copied, setCopied] = useState(false)
  const tip = `复制${label}`
  const doneTip = `已复制${label}`
  const handleCopy = async () => {
    const { copyText } = await import('@/lib/clipboard')
    if (await copyText(value)) {
      setCopied(true)
      toast.success(toastText ?? doneTip)
      window.setTimeout(() => setCopied(false), 1500)
    } else {
      toast.error('复制失败')
    }
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button
          type='button'
          aria-label={tip}
          onClick={() => void handleCopy()}
          className={cn(
            'inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted-foreground transition-colors duration-150 hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
            COARSE_TARGET_CLASS
          )}
        >
          {copied ? (
            <Check
              className='size-3.5 text-[var(--status-ok)]'
              aria-hidden='true'
            />
          ) : (
            <Copy className='size-3' aria-hidden='true' />
          )}
        </button>
      </TooltipTrigger>
      <TooltipContent>{copied ? doneTip : tip}</TooltipContent>
    </Tooltip>
  )
}

export function Group({
  title,
  hint,
  action,
  children,
}: {
  title: string
  hint?: string
  action?: React.ReactNode
  children: React.ReactNode
}) {
  return (
    <section className='space-y-3'>
      <div className='flex items-end justify-between gap-3'>
        <div className='min-w-0 space-y-1'>
          <h3 className='text-sm font-medium'>{title}</h3>
          {hint ? (
            <p className='text-xs leading-5 text-muted-foreground'>{hint}</p>
          ) : null}
        </div>
        {action}
      </div>
      {children}
    </section>
  )
}

/** A bordered region of the audit page: list or editor under one heading. */
export function Panel({
  title,
  hint,
  action,
  children,
  className,
}: {
  title: string
  hint?: React.ReactNode
  action?: React.ReactNode
  children: React.ReactNode
  className?: string
}) {
  return (
    <section
      className={cn(
        'flex min-w-0 flex-col overflow-hidden rounded-xl border bg-card',
        className
      )}
    >
      <header className='flex flex-wrap items-center justify-between gap-x-3 gap-y-1.5 border-b border-[var(--hairline)] bg-muted/20 px-4 py-3'>
        <div className='min-w-0'>
          <h3 className='text-sm font-semibold tracking-[-0.01em]'>{title}</h3>
          {hint ? (
            <p className='mt-0.5 text-xs leading-5 text-muted-foreground'>
              {hint}
            </p>
          ) : null}
        </div>
        {action}
      </header>
      {children}
    </section>
  )
}

export function EmptyNotice({
  icon: Icon,
  message,
  action,
}: {
  icon?: React.ComponentType<{ className?: string; 'aria-hidden'?: boolean }>
  message: string
  action?: React.ReactNode
}) {
  return (
    <div className='flex flex-col items-center justify-center gap-2 px-4 py-8 text-center'>
      {Icon ? (
        <span className='flex size-8 items-center justify-center rounded-lg bg-muted/60 text-muted-foreground'>
          <Icon className='size-4' aria-hidden />
        </span>
      ) : null}
      <p className='text-sm text-muted-foreground'>{message}</p>
      {action}
    </div>
  )
}

/** Label sits in a fixed column so the inputs and their buttons line up. */
export function FieldLine({
  label,
  htmlFor,
  children,
}: {
  label: string
  htmlFor?: string
  children: React.ReactNode
}) {
  return (
    <div className='grid gap-2 sm:grid-cols-[4.5rem_minmax(0,1fr)] sm:items-center sm:gap-4'>
      <Label htmlFor={htmlFor} className='text-muted-foreground'>
        {label}
      </Label>
      {children}
    </div>
  )
}

export function ToggleList({ children }: { children: React.ReactNode }) {
  return (
    <div className='grid grid-cols-1 overflow-hidden rounded-xl border md:grid-cols-2 [&>*]:border-b [&>*:last-child]:border-b-0 md:[&>*:last-child:nth-child(odd)]:col-span-2 md:[&>*:last-child:nth-child(odd)]:border-e-0 md:[&>*:nth-child(odd)]:border-e md:[&>*:nth-last-child(2):nth-child(odd)]:border-b-0'>
      {children}
    </div>
  )
}

export function ToggleItem({
  label,
  desc,
  htmlFor,
  className,
  children,
}: {
  label: string
  desc?: string
  htmlFor?: string
  className?: string
  children: React.ReactNode
}) {
  const autoId = useId()
  const descId = desc ? `${autoId}-desc` : undefined
  const child = isValidElement<{ id?: string; 'aria-describedby'?: string }>(
    children
  )
    ? children
    : null
  const canLabel = child !== null && typeof child.type !== 'string'
  const resolvedId =
    htmlFor ?? child?.props.id ?? (canLabel ? autoId : undefined)
  const control =
    canLabel && child
      ? cloneElement(child, {
          id: resolvedId,
          'aria-describedby': child.props['aria-describedby'] ?? descId,
        })
      : children

  return (
    <div
      className={cn(
        'flex flex-wrap items-center justify-between gap-x-4 gap-y-2',
        className ?? 'px-4 py-3'
      )}
    >
      <div className='min-w-32 flex-1'>
        {resolvedId ? (
          <Label htmlFor={resolvedId} className='font-normal'>
            {label}
          </Label>
        ) : (
          <p className='text-sm'>{label}</p>
        )}
        {desc ? (
          <p id={descId} className='text-xs leading-5 text-muted-foreground'>
            {desc}
          </p>
        ) : null}
      </div>
      {control}
    </div>
  )
}

export function FoldStack({ children }: { children: React.ReactNode }) {
  return (
    <div className='divide-y overflow-hidden rounded-xl border'>{children}</div>
  )
}

/** Long rule editors stay closed until asked. The summary stays visible. */
export function Fold({
  title,
  meta,
  children,
  defaultOpen = false,
  flush = false,
}: {
  title: string
  meta?: string
  children: React.ReactNode
  defaultOpen?: boolean
  flush?: boolean
}) {
  return (
    <Collapsible
      defaultOpen={defaultOpen}
      className={flush ? '' : 'rounded-lg border'}
    >
      <CollapsibleTrigger className='flex w-full cursor-pointer items-center justify-between gap-3 px-4 py-3 text-left text-sm transition-colors duration-200 hover:bg-muted/40 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none data-[state=open]:[&_svg]:rotate-180'>
        <span>{title}</span>
        <span className='flex items-center gap-2 text-xs text-muted-foreground'>
          {meta}
          <ChevronDown
            className='size-4 transition-transform duration-200'
            aria-hidden='true'
          />
        </span>
      </CollapsibleTrigger>
      <CollapsibleContent className='border-t px-4 py-3'>
        {children}
      </CollapsibleContent>
    </Collapsible>
  )
}
