import { useQueryClient } from '@tanstack/react-query'
import { useNavigate, useRouter } from '@tanstack/react-router'
import { ApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { meQueryOptions } from '@/features/auth/queries'
import { routeErrorKind } from '@/features/errors/error-kind'

export function AuthenticatedError({
  error,
  reset,
}: {
  error: unknown
  reset: () => void
}) {
  const queryClient = useQueryClient()
  const router = useRouter()
  const navigate = useNavigate()

  const isAsset = routeErrorKind(error) === 'asset'

  const message = isAsset
    ? '页面版本可能已更新，刷新页面后即可加载最新资源。'
    : error instanceof ApiError || error instanceof Error
      ? error.message
      : '加载页面或校验登录状态失败'

  const handleRetry = async () => {
    if (isAsset) {
      window.location.reload()
      return
    }
    queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
    reset()
    await router.invalidate({ forcePending: true })
  }

  return (
    <main
      id='main-content'
      tabIndex={-1}
      className='mx-auto flex min-h-[60vh] w-full max-w-2xl items-center justify-center px-4 py-8'
    >
      <div
        role='alert'
        className='w-full space-y-3 rounded-xl border border-destructive/30 bg-card p-6 text-card-foreground shadow-sm'
      >
        <h1 className='text-lg font-semibold text-destructive'>
          {isAsset ? '页面资源加载失败' : '加载失败'}
        </h1>
        <p className='text-sm text-muted-foreground'>{message}</p>
        <div className='flex flex-wrap gap-2 pt-1'>
          <Button
            type='button'
            variant='default'
            size='sm'
            onClick={() => void handleRetry()}
          >
            {isAsset ? '刷新页面' : '重试'}
          </Button>
          <Button
            type='button'
            variant='outline'
            size='sm'
            onClick={() => void navigate({ to: '/login' })}
          >
            返回登录
          </Button>
        </div>
      </div>
    </main>
  )
}
