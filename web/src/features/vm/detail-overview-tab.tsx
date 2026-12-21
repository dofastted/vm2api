import type {
  CredentialLifecycleSummary,
  Vm,
  VmBillingModelRow,
  VmDetailPayload,
  VmKernelSnapshot,
  VmProxySnap,
} from '@/types/panel-vm'
import type {
  ConcurrencyInfo,
  RpmInfo,
  VmCostSummary,
  WeeklySplitSummary,
} from '@/lib/fable-status'
import { fmtNum, fmtUsd } from '@/lib/format'
import { isCodexVm } from '@/lib/vm-kind'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { TabsContent } from '@/components/ui/tabs'
import { VmCostByModel } from '@/features/vm/detail-cost-by-model'
import { VmLifetimeMetric } from '@/features/vm/detail-section-primitives'
import { VmStatusBoard } from '@/features/vm/detail-status-board'
import type { VmTodayCounts } from '@/features/vm/detail-today'
import { VmPersonaEditor } from '@/features/vm/persona-editor'
import { codexWindowMode } from '@/features/vm/vm-rack-model'

type VmOverviewTabProps = {
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
  kernel?: VmKernelSnapshot | null
  acc: Record<string, unknown>
  proxy: VmProxySnap
  now: number
  cost: VmCostSummary
  split: WeeklySplitSummary | null
  conc: ConcurrencyInfo
  rpm: RpmInfo | null
  today: VmTodayCounts
  costByModel?: VmBillingModelRow[]
  billing?: VmDetailPayload['billing']
}

export function periodOf(
  billing: Record<string, unknown> | null | undefined,
  key: string
) {
  const row = billing?.[key]
  if (!row || typeof row !== 'object') return null
  const src = row as Record<string, unknown>
  return {
    requests: Number(src.requests) || 0,
    input: Number(src.input_tokens) || 0,
    output: Number(src.output_tokens) || 0,
    read: Number(src.cache_read_tokens) || 0,
    write: Number(src.cache_creation_tokens) || 0,
    cost: Number(src.total_cost) || 0,
  }
}

export function OpenaiWindowStats({
  billing,
  vm,
  lifecycle,
}: {
  billing?: Record<string, unknown> | null
  vm: Vm
  lifecycle?: CredentialLifecycleSummary | null
}) {
  const weeklyOnly = codexWindowMode(vm) === 'weekly_only'
  const windows = [
    { label: '7d', row: periodOf(billing, 'window_7d') },
    { label: '今日', row: periodOf(billing, 'today') },
  ]
  if (!weeklyOnly) {
    windows.unshift({ label: '5h', row: periodOf(billing, 'window_5h') })
  }
  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='text-sm'>计费窗口</CardTitle>
        <p className='text-xs text-muted-foreground'>
          官方价 · {weeklyOnly ? null : '5 小时、'}7 天、今日和全生命周期
        </p>
      </CardHeader>
      <CardContent
        className={
          weeklyOnly ? 'grid gap-3 sm:grid-cols-3' : 'grid gap-3 sm:grid-cols-4'
        }
      >
        {windows.map(({ label, row }) => (
          <div key={label} className='rounded-md border px-3 py-2'>
            <div className='text-xs text-muted-foreground'>{label}</div>
            {row ? (
              <>
                {' '}
                <div className='mt-1 text-lg font-semibold tabular-nums'>
                  {fmtUsd(row.cost, 2)}
                </div>
                <div className='mt-1 space-y-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
                  <div>{fmtNum(row.requests)} req</div>
                  <div>
                    入 {fmtNum(row.input)} · 出 {fmtNum(row.output)}
                  </div>
                  <div>
                    缓存 {fmtNum(row.read)} / {fmtNum(row.write)}
                  </div>
                </div>
              </>
            ) : (
              <div className='mt-1 text-sm text-muted-foreground'>未提供</div>
            )}
          </div>
        ))}
        <VmLifetimeMetric
          vm={vm}
          lifecycle={lifecycle}
          label='全生命周期'
          className='rounded-md border px-3 py-2'
        />
      </CardContent>
    </Card>
  )
}

export function VmOverviewTab(props: VmOverviewTabProps) {
  const { vm, lifecycle, kernel, costByModel, billing, ...board } = props
  return (
    <TabsContent value='overview' className='space-y-3 pt-3'>
      <VmStatusBoard
        vm={vm}
        lifecycle={lifecycle}
        kernel={kernel}
        billing={billing}
        {...board}
      />
      {isCodexVm(vm) ? (
        <OpenaiWindowStats vm={vm} lifecycle={lifecycle} billing={billing} />
      ) : null}
      <VmCostByModel rows={costByModel} />
      {isCodexVm(vm) ? null : <VmPersonaEditor id={vm.id} vm={vm} />}
    </TabsContent>
  )
}
