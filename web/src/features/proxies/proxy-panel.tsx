import { useId } from 'react'
import { cn } from '@/lib/utils'

export function ProxyPanel({
  title,
  meta,
  plain = false,
  className,
  children,
}: {
  title: string
  meta?: React.ReactNode
  plain?: boolean
  className?: string
  children: React.ReactNode
}) {
  const id = useId()
  return (
    <section
      aria-labelledby={id}
      className={cn(!plain && 'rounded-xl border bg-card p-4', className)}
    >
      <div
        className={cn(
          'mb-3 flex items-center justify-between gap-2',
          plain && !meta && 'sr-only'
        )}
      >
        <h3
          id={id}
          className={cn(
            'text-sm font-semibold tracking-[-0.01em]',
            plain && 'sr-only'
          )}
        >
          {title}
        </h3>
        {meta}
      </div>
      {children}
    </section>
  )
}
