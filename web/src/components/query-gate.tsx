import { ApiError } from '@/lib/api'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'

export function errorMessage(error: unknown): string {
  if (error instanceof ApiError) return error.message
  if (error instanceof Error) return error.message
  return '加载失败'
}

export function QueryGate({
  loading,
  error,
  onRetry,
  skeleton,
  isPlaceholderData = false,
  staleError,
  updatingLabel = '更新中…',
  children,
}: {
  loading: boolean
  error: unknown
  onRetry?: () => void
  skeleton?: React.ReactNode
  isPlaceholderData?: boolean
  staleError?: unknown
  updatingLabel?: string
  children: React.ReactNode
}) {
  if (loading) {
    if (skeleton) return skeleton
    return (
      <div className='space-y-3'>
        <Skeleton className='h-24 w-full' />
        <Skeleton className='h-64 w-full' />
      </div>
    )
  }
  if (error) {
    if (error instanceof ApiError && error.status === 401) return null
    return (
      <Alert variant='destructive'>
        <AlertTitle>加载失败</AlertTitle>
        <AlertDescription className='flex w-full flex-wrap items-center justify-between gap-2'>
          <span>{errorMessage(error)}</span>
          {onRetry ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='shrink-0'
              onClick={onRetry}
            >
              重试
            </Button>
          ) : null}
        </AlertDescription>
      </Alert>
    )
  }
  const showStaleAlert =
    Boolean(staleError) &&
    !(staleError instanceof ApiError && staleError.status === 401)

  return (
    <>
      {showStaleAlert ? (
        <Alert variant='default' className='mb-3'>
          <AlertDescription className='flex w-full flex-wrap items-center justify-between gap-2 text-xs'>
            <span>数据可能已过期 · 重试中</span>
            {onRetry ? (
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-7 shrink-0 text-xs'
                onClick={onRetry}
              >
                重试
              </Button>
            ) : null}
          </AlertDescription>
        </Alert>
      ) : null}
      {isPlaceholderData ? (
        <div
          data-placeholder='true'
          aria-busy='true'
          className='relative opacity-60 transition-opacity duration-150 motion-reduce:transition-none'
        >
          <span
            role='status'
            aria-live='polite'
            className='mb-2 inline-block text-xs text-muted-foreground'
          >
            {updatingLabel}
          </span>
          {children}
        </div>
      ) : (
        children
      )}
    </>
  )
}
