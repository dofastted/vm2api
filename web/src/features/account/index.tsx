import { useQuery } from '@tanstack/react-query'
import { useAuthStore } from '@/stores/auth-store'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { twoFactorQueryOptions } from './queries'
import { TwoFactorPane } from './two-factor-pane'

export function AccountPage() {
  const user = useAuthStore((s) => s.user) || ''
  const { data, isPending, error, refetch } = useQuery(twoFactorQueryOptions())
  return (
    <PageHeader
      title='账号安全'
      description={user ? `当前账号：${user}` : '当前登录账号的登录鉴权设置'}
    >
      <div className='max-w-2xl'>
        <QueryGate
          loading={isPending}
          error={error}
          onRetry={() => void refetch()}
        >
          {data ? <TwoFactorPane status={data} /> : null}
        </QueryGate>
      </div>
    </PageHeader>
  )
}
