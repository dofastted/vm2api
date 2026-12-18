import { Children, Fragment, cloneElement, isValidElement, useId } from 'react'
import { ChevronDown } from 'lucide-react'
import { cn } from '@/lib/utils'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Label } from '@/components/ui/label'

export function Trash2Icon() {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-trash2 size-3.5'
    >
      <path d='M10 11v6' />
      <path d='M14 11v6' />
      <path d='M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6' />
      <path d='M3 6h18' />
      <path d='M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2' />
    </svg>
  )
}

export function PencilIcon() {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-pencil size-3.5'
    >
      <path d='M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z' />
      <path d='m15 5 4 4' />
    </svg>
  )
}

export function MoreDotsIcon() {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-ellipsis size-4'
    >
      <circle cx='12' cy='12' r='1' />
      <circle cx='19' cy='12' r='1' />
      <circle cx='5' cy='12' r='1' />
    </svg>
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

const LABELABLE_TAGS = new Set(['input', 'select', 'textarea', 'button'])

export function ToggleItem({
  label,
  desc,
  htmlFor,
  children,
}: {
  label: string
  desc?: string
  htmlFor?: string
  children: React.ReactNode
}) {
  const autoId = useId()
  const descId = desc ? `${autoId}-desc` : undefined
  const onlyChild =
    Children.count(children) === 1 &&
    isValidElement<{
      id?: string
      role?: string
      'aria-describedby'?: string
    }>(children)
      ? children
      : null
  const canLabel =
    onlyChild !== null &&
    onlyChild.type !== Fragment &&
    (typeof onlyChild.type !== 'string' ||
      LABELABLE_TAGS.has(onlyChild.type) ||
      Boolean(onlyChild.props.role))
  const resolvedId =
    htmlFor ?? onlyChild?.props.id ?? (canLabel ? autoId : undefined)
  const control =
    canLabel && onlyChild
      ? cloneElement(onlyChild, {
          id: resolvedId,
          ...(descId && !onlyChild.props['aria-describedby']
            ? { 'aria-describedby': descId }
            : {}),
        })
      : children

  return (
    <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-2 px-4 py-3'>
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
