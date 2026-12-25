import type { NotifyEfficiencyPayload } from '@/types/panel-routing'
import {
  Bar,
  BarChart,
  CartesianGrid,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts'
import { useIsMobile } from '@/hooks/use-mobile'

type Props = {
  series: NotifyEfficiencyPayload['series']
}

const LEGEND_ITEMS = [
  { key: 'sent', label: '已发送', color: 'var(--status-ok)' },
  { key: 'suppressed', label: '没有发', color: 'var(--status-none)' },
  { key: 'merged', label: '合并', color: 'var(--status-caution)' },
  { key: 'failed', label: '发送失败', color: 'var(--status-bad)' },
] as const

export default function NotifyEfficiencyChart({ series }: Props) {
  const isMobile = useIsMobile()
  if (!series.length) {
    return (
      <div className='flex h-[220px] items-center justify-center rounded-md border border-dashed text-xs text-muted-foreground'>
        这段时间没有数据
      </div>
    )
  }

  const totalSent = series.reduce((sum, item) => sum + item.sent, 0)
  const totalSuppressed = series.reduce((sum, item) => sum + item.suppressed, 0)
  const totalMerged = series.reduce((sum, item) => sum + item.merged, 0)
  const totalFailed = series.reduce((sum, item) => sum + item.failed, 0)

  return (
    <figure className='space-y-3'>
      <figcaption className='sr-only'>
        发送趋势图，共 {series.length} 个时段：已发送 {totalSent}，没有发{' '}
        {totalSuppressed}，合并 {totalMerged}，发送失败 {totalFailed}
      </figcaption>
      <div className='flex flex-wrap items-center gap-4 text-xs text-muted-foreground'>
        {LEGEND_ITEMS.map((item) => (
          <span key={item.key} className='inline-flex items-center gap-1.5'>
            <span
              className='inline-block h-2.5 w-2.5 rounded-xs'
              style={{ backgroundColor: item.color }}
              aria-hidden='true'
            />
            {item.label}
          </span>
        ))}
      </div>
      <div className='h-[220px] w-full' aria-hidden='true'>
        <ResponsiveContainer width='100%' height='100%'>
          <BarChart
            data={series}
            margin={{ top: 6, right: 8, left: -18, bottom: 0 }}
          >
            <CartesianGrid
              strokeDasharray='3 3'
              vertical={false}
              stroke='var(--border)'
              opacity={0.6}
            />
            <XAxis
              dataKey='label'
              tick={{
                fontSize: isMobile ? 12 : 11,
                fill: 'var(--muted-foreground)',
              }}
              tickLine={false}
              axisLine={false}
              minTickGap={16}
            />
            <YAxis
              allowDecimals={false}
              tick={{
                fontSize: isMobile ? 12 : 11,
                fill: 'var(--muted-foreground)',
              }}
              tickLine={false}
              axisLine={false}
            />
            <Tooltip
              cursor={{ fill: 'var(--muted)', opacity: 0.35 }}
              contentStyle={{
                backgroundColor: 'var(--popover)',
                borderColor: 'var(--border)',
                borderRadius: '0.5rem',
                fontSize: '12px',
                color: 'var(--popover-foreground)',
              }}
            />
            <Bar
              dataKey='sent'
              name='已发送'
              stackId='notify'
              fill='var(--status-ok)'
              radius={[0, 0, 0, 0]}
            />
            <Bar
              dataKey='suppressed'
              name='没有发'
              stackId='notify'
              fill='var(--status-none)'
            />
            <Bar
              dataKey='merged'
              name='合并'
              stackId='notify'
              fill='var(--status-caution)'
            />
            <Bar
              dataKey='failed'
              name='发送失败'
              stackId='notify'
              fill='var(--status-bad)'
              radius={[3, 3, 0, 0]}
            />
          </BarChart>
        </ResponsiveContainer>
      </div>
      <details className='text-xs text-muted-foreground'>
        <summary className='cursor-pointer select-none hover:text-foreground'>
          查看明细（{series.length} 个时段）
        </summary>
        <div className='mt-2 overflow-x-auto rounded-md border'>
          <table className='w-full text-xs'>
            <caption className='sr-only'>各时段发送明细</caption>
            <thead>
              <tr className='border-b bg-muted/35 text-muted-foreground'>
                <th scope='col' className='px-2.5 py-1.5 text-left font-medium'>
                  时段
                </th>
                <th
                  scope='col'
                  className='px-2.5 py-1.5 text-right font-medium'
                >
                  已发送
                </th>
                <th
                  scope='col'
                  className='px-2.5 py-1.5 text-right font-medium'
                >
                  没有发
                </th>
                <th
                  scope='col'
                  className='px-2.5 py-1.5 text-right font-medium'
                >
                  合并
                </th>
                <th
                  scope='col'
                  className='px-2.5 py-1.5 text-right font-medium'
                >
                  发送失败
                </th>
              </tr>
            </thead>
            <tbody className='divide-y tabular-nums'>
              {series.map((item) => (
                <tr key={item.label}>
                  <td className='px-2.5 py-1.5 font-medium text-foreground'>
                    {item.label}
                  </td>
                  <td className='px-2.5 py-1.5 text-right'>{item.sent}</td>
                  <td className='px-2.5 py-1.5 text-right'>
                    {item.suppressed}
                  </td>
                  <td className='px-2.5 py-1.5 text-right'>{item.merged}</td>
                  <td className='px-2.5 py-1.5 text-right'>{item.failed}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </details>
    </figure>
  )
}
