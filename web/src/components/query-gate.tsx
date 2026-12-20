import { ApiError } from '@/lib/api'
import { handleServerError } from '@/lib/handle-server-error'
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
  /**
   * 与本页结构匹配的骨架屏。不传则回落到通用两块灰条 ——
   * 那个默认值跟任何真实页面都不像，会造成「白屏 → 灰条 → 内容」三段跳，
   * 各页应传入 `components/page-skeletons.tsx` 里的原语组合。
   */
  skeleton?: React.ReactNode
  /** 保留旧数据（§4.3）：参数切换拉新数据时淡化旧内容，不退回骨架。 */
  isPlaceholderData?: boolean
  /** SWR 后台重验失败但仍有缓存（§4.5）：保留旧数据，顶部展示非 destructive 提示。 */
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

  if (!isPlaceholderData && !showStaleAlert) {
    return children
  }

  return (
    <div className='space-y-3'>
      {showStaleAlert ? (
        <Alert variant='default'>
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
    </div>
  )
}

export function toastQueryError(error: unknown) {
  handleServerError(error)
}
