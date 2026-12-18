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
  skeleton,
  onRetry,
  children,
}: {
  loading: boolean
  error: unknown
  /**
   * 与本页结构匹配的骨架屏。不传则回落到通用两块灰条 ——
   * 那个默认值跟任何真实页面都不像，会造成「白屏 → 灰条 → 内容」三段跳，
   * 各页应传入 `components/page-skeletons.tsx` 里的原语组合。
   */
  skeleton?: React.ReactNode
  onRetry?: () => void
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
        <AlertDescription className='space-y-2'>
          <p>{errorMessage(error)}</p>
          {onRetry ? (
            <Button type='button' variant='outline' size='sm' onClick={onRetry}>
              重试
            </Button>
          ) : null}
        </AlertDescription>
      </Alert>
    )
  }
  return children
}

export function toastQueryError(error: unknown) {
  handleServerError(error)
}
