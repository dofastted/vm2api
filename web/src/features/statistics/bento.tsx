import type { ComponentPropsWithoutRef, ReactNode, Ref } from 'react'
import { cn } from '@/lib/utils'

export function BentoGrid({
  children,
  className,
  ...props
}: ComponentPropsWithoutRef<'div'> & {
  children: ReactNode
}) {
  return (
    <div
      {...props}
      className={cn(
        'grid gap-4 md:gap-6',
        'grid-cols-1 sm:grid-cols-2 lg:grid-cols-4',
        'auto-rows-[minmax(140px,auto)]',
        'max-md:auto-rows-auto max-md:grid-cols-2 max-md:gap-3',
        className
      )}
    >
      {children}
    </div>
  )
}

export function BentoCard({
  children,
  className,
  ref,
  ...props
}: ComponentPropsWithoutRef<'div'> & {
  children: ReactNode
  ref?: Ref<HTMLDivElement>
}) {
  return (
    <div
      ref={ref}
      {...props}
      className={cn(
        'relative overflow-hidden rounded-2xl',
        'bg-card/60 dark:bg-[rgba(20,20,23,0.5)]',
        'backdrop-blur-lg',
        'border border-border/50 dark:border-white/[0.08]',
        'shadow-sm',
        'p-4 md:p-5',
        'before:pointer-events-none before:absolute before:inset-0 before:z-[1] before:bg-gradient-to-b before:from-white/[0.02] before:to-transparent',
        'transition-all duration-300 ease-out',
        'group',
        className
      )}
    >
      <div className='relative z-10 flex h-full flex-col'>{children}</div>
    </div>
  )
}
