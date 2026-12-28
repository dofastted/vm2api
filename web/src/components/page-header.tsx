import { useEffect, type ReactNode } from 'react'
import { Main } from '@/components/layout/main'

type PageHeaderProps = {
  title: string
  description?: string
  children?: ReactNode
  extra?: ReactNode
  fluid?: boolean
  className?: string
}

export function PageHeader({
  title,
  description,
  children,
  extra,
  fluid,
  className,
}: PageHeaderProps) {
  useEffect(() => {
    if (typeof document !== 'undefined' && title) {
      document.title = `${title} · vm2api`
    }
  }, [title])

  return (
    <Main fluid={fluid} className={className}>
      <div className='mb-4 flex min-w-0 flex-wrap items-center justify-between gap-2'>
        <div className='max-w-full min-w-0'>
          <h1 className='text-lg font-semibold text-balance break-words'>
            {title}
          </h1>
          {description ? (
            <p className='mt-1 text-sm break-words text-muted-foreground'>
              {description}
            </p>
          ) : null}
        </div>
        {extra ? (
          <div className='flex max-w-full min-w-0 flex-wrap items-center gap-2'>
            {extra}
          </div>
        ) : null}
      </div>
      {children}
    </Main>
  )
}
