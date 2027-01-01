import { useNavigate, useRouter } from '@tanstack/react-router'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { routeErrorKind } from './error-kind'

type GeneralErrorProps = {
  className?: string
  minimal?: boolean
  error?: unknown
  onRetry?: () => void
}

export function GeneralError({
  className,
  minimal,
  error,
  onRetry,
}: GeneralErrorProps) {
  const navigate = useNavigate()
  const { history } = useRouter()
  const asset = routeErrorKind(error) === 'asset'
  return (
    <main
      id='main-content'
      tabIndex={-1}
      className={cn(
        'mx-auto flex min-h-[60vh] w-full max-w-2xl items-center justify-center px-4 py-8',
        className
      )}
    >
      <div
        role='alert'
        className='w-full space-y-3 rounded-xl border border-destructive/30 bg-card p-6 text-card-foreground shadow-sm'
      >
        <h1 className='text-lg font-semibold text-destructive'>
          {asset
            ? '页面资源加载失败'
            : onRetry || minimal
              ? '加载失败'
              : '500 · 页面加载失败'}
        </h1>
        <p className='text-sm text-muted-foreground'>
          {asset
            ? '请检查网络连接。若仍无法打开，请保存当前工作后刷新页面。'
            : onRetry && error instanceof Error
              ? error.message
              : '请稍后重试，或返回上一页。'}
        </p>
        {!minimal && (
          <div className='flex flex-wrap gap-2 pt-1'>
            {asset ? (
              <Button size='sm' onClick={() => window.location.reload()}>
                刷新页面
              </Button>
            ) : onRetry ? (
              <Button size='sm' onClick={onRetry}>
                重试
              </Button>
            ) : (
              <Button size='sm' onClick={() => navigate({ to: '/overview' })}>
                返回首页
              </Button>
            )}
            <Button
              size='sm'
              variant='outline'
              onClick={() =>
                onRetry && !asset ? navigate({ to: '/login' }) : history.go(-1)
              }
            >
              {onRetry && !asset ? '返回登录' : '返回上一页'}
            </Button>
          </div>
        )}
      </div>
    </main>
  )
}
