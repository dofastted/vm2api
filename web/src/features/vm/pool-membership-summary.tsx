import type { poolMembershipStats } from './vm-tree-model'

export function PoolMembershipSummary({
  stats,
}: {
  stats: ReturnType<typeof poolMembershipStats>
}) {
  return (
    <dl
      aria-label='当前筛选的分组统计'
      className='flex flex-wrap items-center gap-x-5 gap-y-1 rounded-lg border bg-muted/40 px-3 py-2 text-xs text-foreground tabular-nums'
    >
      {[
        ['分组成员', stats.members, '每加入一个池计一次，不含未分组账号'],
        ['独立账号', stats.unique, '按槽位去重，包含未分组账号'],
        ['跨池账号', stats.shared, '属于两个或更多池的账号，每个只计一次'],
      ].map(([label, value, description]) => (
        <div
          key={label}
          className='flex items-baseline gap-1.5'
          title={String(description)}
        >
          <dt className='text-muted-foreground'>{label}</dt>
          <dd className='text-base font-semibold'>{value}</dd>
        </div>
      ))}
    </dl>
  )
}
