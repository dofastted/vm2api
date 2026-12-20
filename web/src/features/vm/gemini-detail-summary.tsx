import { useQuery } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { ChartColumn } from 'lucide-react'
import { resetCountdown } from '@/lib/fable-status'
import {
  geminiAuthorizationLabel,
  geminiInferenceLabel,
  geminiQuotaLabel,
  isGeminiQuotaUnprobeable,
} from '@/lib/gemini-account-status'
import { poolStatus } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { buildVmRecentEvents, fmtClock } from './detail-events'
import { SevenDayRequestsCard, QuotaRing, RecentEvents } from './detail-visuals'
import { geminiCapacity } from './gemini-slot'
import {
  geminiSampleTime,
  geminiSharedWindows,
  vmStatsDetailQueryOptions,
} from './vm-stats-model'

export function GeminiMetrics({
  env,
  now,
  stale,
  onQuota,
  onStats,
}: {
  env: GeminiEnvironment
  now: number
  stale: boolean
  onQuota: () => void
  onStats: (trigger: HTMLElement) => void
}) {
  const stats = useQuery(vmStatsDetailQueryOptions(env.id, true))
  const windows = geminiSharedWindows(env, now, stale)
  const sampled = geminiSampleTime(env)
  const oauth = env.auth_method === 'oauth'
  const unknown = env.quota_status?.snapshot_state === 'unknown'
  const unprobeable = isGeminiQuotaUnprobeable(env)
  return (
    <div className='grid grid-cols-1 gap-4 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.18fr)]'>
      <section className='min-w-0 rounded-xl border bg-card p-5'>
        <div className='mb-4 flex min-h-8 items-center justify-between gap-2'>
          <h2 className='text-[17px] font-semibold'>
            {oauth ? '共享额度' : 'Gemini API Key'}
          </h2>
          <Button
            size='sm'
            variant='ghost'
            className='text-xs text-[color:var(--select-fg)]'
            onClick={onQuota}
          >
            <ChartColumn aria-hidden />
            查看明细
          </Button>
        </div>
        {oauth ? (
          unprobeable && !stale ? (
            <div className='space-y-3'>
              <p className='text-sm text-muted-foreground'>
                该计划不支持前置额度探测，额度可用性按实际请求上游返回（如
                429）判定。
              </p>
              <div className='flex flex-wrap items-center justify-between gap-2 border-t pt-3.5 text-[13px]'>
                <span>
                  AI Credits{' '}
                  {env.account?.credits
                    ?.map((c) =>
                      c.type === 'AI' ? c.amount : `${c.type}: ${c.amount}`
                    )
                    .join('、') || '未提供'}
                </span>
                <span className='text-xs text-muted-foreground'>
                  {sampled > 0
                    ? `最近检查 ${fmtClock(sampled)}`
                    : '按实际请求判定'}
                </span>
              </div>
            </div>
          ) : (
            <>
              <div className='my-3 grid grid-cols-2 items-start text-center'>
                {windows.map((w, i) => {
                  const reset = resetCountdown(w.reset, now)
                  return (
                    <QuotaRing
                      key={i}
                      label={i ? '7 天已用' : '5 小时已用'}
                      pct={w.pct}
                      note={stale ? '待刷新' : null}
                      subLabel={
                        stale
                          ? '快照已过期'
                          : reset
                            ? `${reset}后重置`
                            : '重置时间未提供'
                      }
                      className={
                        i
                          ? 'border-l border-[color:var(--hairline)]'
                          : undefined
                      }
                    />
                  )
                })}
              </div>
              <div className='mt-4 flex flex-wrap items-center justify-between gap-2 border-t pt-3.5 text-[13px]'>
                <span>
                  AI Credits{' '}
                  {(!unknown &&
                    !stale &&
                    env.account?.credits
                      ?.map((c) =>
                        c.type === 'AI' ? c.amount : `${c.type}: ${c.amount}`
                      )
                      .join('、')) ||
                    '未提供'}
                </span>
                <span className='text-xs text-muted-foreground'>
                  {sampled > 0
                    ? `最近采样 ${fmtClock(sampled)}`
                    : '采样时间未提供'}
                </span>
              </div>
            </>
          )
        ) : (
          <p className='text-sm text-muted-foreground'>
            Gemini API Key 不提供 Antigravity 订阅额度。
          </p>
        )}
      </section>
      <div className='grid min-w-0 gap-2'>
        <SevenDayRequestsCard
          detail={stats.data}
          now={now}
          onOpenStats={onStats}
        />
        {stats.isError ? (
          <p role='alert'>
            统计读取失败{' '}
            <Button
              variant='outline'
              size='sm'
              onClick={() => void stats.refetch()}
            >
              重试
            </Button>
          </p>
        ) : null}
      </div>
    </div>
  )
}

export function GeminiOverview({
  vm,
  env,
  stale,
  onAccount,
  onReauth,
  reauthLabel,
}: {
  vm: Vm
  env: GeminiEnvironment
  stale: boolean
  onAccount: () => void
  onReauth?: React.MouseEventHandler<HTMLButtonElement>
  reauthLabel?: string
}) {
  // 账号检查可能只读取了缓存，不能替代上游额度的采样时间。
  const events = buildVmRecentEvents({
    vm: { ...vm, last_probe: undefined },
    lifecycle: env.credential_lifecycle,
  })
  const sampled = geminiSampleTime(env)
  if (
    env.auth_method === 'oauth' &&
    env.quota_status?.snapshot_state !== 'unknown' &&
    sampled > 0
  )
    events.push({
      id: 'quota',
      kind: 'quota',
      tone: stale ? 'caution' : 'info',
      title: '额度采样记录',
      detail: stale ? '快照已过期' : geminiQuotaLabel(env) || '共享额度',
      timeMs: sampled,
      timeText: fmtClock(sampled),
    })
  const last = env.last_inference
  const time = Date.parse(last?.finished_at || last?.started_at || '')
  if (last && time > 0)
    events.push({
      id: 'inference',
      kind: 'test',
      tone: last.state === 'failed' ? 'bad' : 'info',
      title: geminiInferenceLabel(env),
      detail: last.model,
      timeMs: time,
      timeText: fmtClock(time),
    })
  events.sort((a, b) => b.timeMs - a.timeMs)
  const usage = `在途请求 ${geminiCapacity(vm)} · 排队 ${vm.queue_depth ?? '—'}`
  const checks = [
    [
      '账号凭据',
      env.account?.email || env.email || '账号未提供',
      geminiAuthorizationLabel(env),
    ],
    [
      '调度容量',
      usage,
      stale ? '待刷新' : geminiQuotaLabel(env) || poolStatus(vm).text,
    ],
    [
      '请求链路',
      env.crag_license?.valid && env.crag_license.seat
        ? `CRAGGemini · 名额 #${env.crag_license.seat}`
        : 'CRAGGemini',
      env.runtime_ready == null
        ? '未知'
        : env.runtime_ready
          ? '运行时就绪'
          : '运行时未就绪',
    ],
  ]
  return (
    <div className='grid grid-cols-1 gap-4 lg:grid-cols-2'>
      <section className='min-w-0 rounded-xl border bg-card p-5'>
        <div className='mb-2 flex min-h-8 items-center justify-between gap-2'>
          <h2 className='text-[17px] font-semibold'>健康检查</h2>
          <div className='flex items-center gap-1.5'>
            {onReauth ? (
              <Button variant='outline' size='sm' onClick={onReauth}>
                {reauthLabel || '重新授权'}
              </Button>
            ) : null}
            <Button variant='ghost' size='sm' onClick={onAccount}>
              查看账号
            </Button>
          </div>
        </div>
        <dl className='divide-y'>
          {checks.map(([name, detail, status]) => (
            <div
              key={name}
              className='flex flex-wrap items-center justify-between gap-2 py-3 text-sm'
            >
              <dt className='min-w-0 font-medium'>
                {name}
                <span className='mt-1 block text-xs text-muted-foreground'>
                  {detail}
                </span>
              </dt>
              <dd className='text-xs'>{status}</dd>
            </div>
          ))}
        </dl>
      </section>
      <section className='min-w-0 rounded-xl border bg-card p-5'>
        <h2 className='mb-4 min-h-8 text-[17px] font-semibold'>近期事件</h2>
        <RecentEvents events={events} />
      </section>
    </div>
  )
}
