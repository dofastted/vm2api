import type { ReactNode } from 'react'
import { cn } from '@/lib/utils'
import { Card } from '@/components/ui/card'

export function PanelCard({
  title,
  meta,
  action,
  className,
  children,
}: {
  title: ReactNode
  meta?: ReactNode
  action?: ReactNode
  className?: string
  children: ReactNode
}) {
  return (
    <Card className={cn('gap-0 overflow-hidden py-0 shadow-none', className)}>
      <div className='flex min-h-11 flex-wrap items-center justify-between gap-x-3 gap-y-1 border-b px-4 py-2'>
        <div className='flex items-baseline gap-2'>
          <h3 className='text-[13px] font-semibold'>{title}</h3>
          {meta ? (
            <span className='text-[11px] text-muted-foreground'>{meta}</span>
          ) : null}
        </div>
        {action}
      </div>
      {children}
    </Card>
  )
}

export function StatCell({
  label,
  value,
  hint,
  valueClassName,
}: {
  label: string
  value: React.ReactNode
  hint?: string
  valueClassName?: string
}) {
  return (
    <div className='min-w-0 bg-card px-4 py-3'>
      <div className='text-[11.5px] text-muted-foreground'>{label}</div>
      <div
        className={cn(
          'mt-0.5 text-[20px] leading-tight font-semibold tracking-tight tabular-nums',
          valueClassName
        )}
      >
        {value}
      </div>
      {hint ? (
        <div className='mt-0.5 truncate text-[11px] text-muted-foreground max-md:whitespace-normal'>
          {hint}
        </div>
      ) : null}
    </div>
  )
}
