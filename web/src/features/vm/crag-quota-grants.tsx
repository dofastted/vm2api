import { dateTime, numberLabel } from './crag-runtime-counts'
import type { CragHostStatus } from './queries'

export function CragQuotaGrants({ status }: { status?: CragHostStatus }) {
  const grants = status?.quota_grants
  if (!grants || grants.length < 2) return null
  const soonest = grants[0]?.expires_at

  return (
    <div className='min-w-0 space-y-1.5'>
      <p className='text-xs text-muted-foreground'>
        共 {grants.length}{' '}
        段额度，各自独立计时。概况里的「到期」是下面最早的那一 段 ——
        它失效后可用槽位减少，其余额度不受影响。
      </p>
      <div className='min-w-0 overflow-x-auto'>
        <table className='w-full text-xs'>
          <thead>
            <tr className='text-muted-foreground'>
              <th className='pb-1.5 text-left font-medium'>来源</th>
              <th className='pb-1.5 text-right font-medium'>槽位</th>
              <th className='pb-1.5 text-right font-medium'>到期</th>
            </tr>
          </thead>
          <tbody className='tabular-nums'>
            {grants.map((grant, index) => {
              const date = new Date(grant.expires_at * 1000)
              const first = grant.expires_at === soonest
              return (
                <tr
                  key={`${grant.code_id ?? 'baseline'}-${grant.expires_at}-${index}`}
                  className='border-t border-border/50'
                >
                  <td className='py-1'>
                    {grant.code_id ? (
                      <span className='font-mono wrap-anywhere'>
                        {grant.code_id.slice(0, 8)}
                      </span>
                    ) : (
                      <span className='text-muted-foreground'>初始额度</span>
                    )}
                  </td>
                  <td className='py-1 text-right'>
                    {numberLabel(grant.slot_limit ?? 'unlimited')}
                  </td>
                  <td className='py-1 text-right'>
                    <time dateTime={date.toISOString()}>
                      {dateTime.format(date)}
                    </time>
                    {first ? (
                      <span className='text-muted-foreground'>{' · 最早'}</span>
                    ) : null}
                  </td>
                </tr>
              )
            })}
          </tbody>
        </table>
      </div>
    </div>
  )
}
