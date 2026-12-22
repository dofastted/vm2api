import type { VmSummarySlotProps } from '@/extensions/types'
import { fmtNum, fmtUsd } from '@/lib/format'

export function ViewerSummary({ list }: VmSummarySlotProps) {
  const usage = list?.viewer_usage
  const total = usage ? usage.week_success + usage.week_errors : 0
  return (
    <>
      <div className='space-y-1 border-s ps-[8%]'>
        <span>我的 Key 今日消耗</span>
        <strong className='block text-xl'>
          {usage ? fmtUsd(usage.today_cost, 2) : '—'}
        </strong>
        <div>
          {usage
            ? `${fmtNum(usage.today_requests)} req · ${fmtNum(usage.today_tokens)} tok`
            : '网关未上报用量'}
        </div>
      </div>
      <div className='col-span-full space-y-1 border-t pt-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:border-s @min-[920px]/vms:border-t-0 @min-[920px]/vms:ps-[8%]'>
        <div>
          我的 Key 近 7 天消耗 {usage ? fmtUsd(usage.week_cost, 2) : '—'}
        </div>
        <div>我的 Key 近 7 天成败</div>
        <strong>
          {usage
            ? `${usage.week_success} 成 · ${usage.week_errors} 败`
            : '网关未上报成败'}
        </strong>
        {usage &&
          total > 0 &&
          ` · ${((usage.week_success / total) * 100).toFixed(1)}%`}
      </div>
    </>
  )
}
