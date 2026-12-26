import type { Vm } from '@/types/panel-vm'
import { Check, ChevronRight, X } from 'lucide-react'
import { fmtUsd } from '@/lib/format'
import { useNow } from '@/hooks/use-now'
import {
  average,
  quotaLevel,
  windowLeft,
  type FleetSummary,
} from '@/features/vm/vm-brief-model'
import { LeftTrack } from '@/features/vm/vm-brief-parts'

/** 列表上面的整体情况：能用几台、哪些要处理、平均还剩多少额度、现在忙不忙。 */
export function VmSummary({
  vms,
  summary,
  showLoad,
  focused,
  onFocus,
}: {
  vms: Vm[]
  summary: FleetSummary
  showLoad: boolean
  /** 正在只看需关注的。 */
  focused: boolean
  onFocus: () => void
}) {
  const now = useNow()
  if (!vms.length) return null
  const { total, counts, broken, seats } = summary
  const load = [
    [
      '占位',
      `${seats.unknown ? '—' : seats.used}/${seats.unlimited ? '不限' : seats.max}`,
    ],
    ['请求中', summary.requesting],
    ['排队', summary.queued],
    ['今日费用', summary.cost == null ? '—' : fmtUsd(summary.cost, 2)],
  ] as const
  return (
    <section aria-label='整体情况' className='m-sum'>
      <div className='top'>
        <p>
          <b>
            {counts.normal}/{total}
          </b>{' '}
          台正常
        </p>
        {broken || counts.restricted ? (
          <button type='button' aria-pressed={focused} onClick={onFocus}>
            <span>
              {broken ? (
                <span data-state='unavailable'>{broken} 台需人工处理</span>
              ) : null}
              {counts.restricted ? (
                <span data-state='restricted'>
                  {counts.restricted} 台等待恢复
                </span>
              ) : null}
            </span>
            {focused ? <X aria-hidden /> : <ChevronRight aria-hidden />}
          </button>
        ) : (
          <span className='calm'>
            <Check aria-hidden />
            没有需要处理的槽位
          </span>
        )}
      </div>
      <div className='avg'>
        平均剩余
        <div className='m-pair'>
          {(['5h', '7d'] as const).map((key) => {
            const left = average(vms.map((vm) => windowLeft(vm, key, now)))
            return (
              <span key={key} className='m-q'>
                <span>{key.toUpperCase()}</span>
                {left == null ? (
                  <span>没有读数</span>
                ) : (
                  <>
                    <LeftTrack left={left} />
                    <b data-level={quotaLevel(left)}>{Math.round(left)}%</b>
                  </>
                )}
              </span>
            )
          })}
        </div>
      </div>
      {showLoad ? (
        <dl>
          {load.map(([label, value]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{value}</dd>
            </div>
          ))}
        </dl>
      ) : null}
    </section>
  )
}
