import type {
  CredentialLifecycleAggregate,
  CredentialLifecycleSummary,
} from '@/types/panel-vm'
import { fmtExpiresAt, fmtMs, fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { formatLifecycleDuration } from '@/lib/vm-usage'
import {
  lifecycleActorLabel,
  lifecycleEndReasonLabel,
  lifecycleLoadSourceLabel,
  lifecycleStatusMeta,
  resolveActiveLifecycleHealth,
} from '@/features/lifecycles/labels'

function successRateText(req: number, ok: number): string {
  if (!req || req <= 0) return '—'
  return `${((ok / req) * 100).toFixed(1)}%`
}

function endDetailTooltip(
  item: CredentialLifecycleSummary
): string | undefined {
  const parts: string[] = []
  if (item.end_reason)
    parts.push(`原因：${lifecycleEndReasonLabel(item.end_reason)}`)
  if (item.end_detail) parts.push(`详情：${item.end_detail}`)
  if (item.actor) parts.push(`操作人：${lifecycleActorLabel(item.actor)}`)
  return parts.length > 0 ? parts.join('\n') : undefined
}

/** Tier 2：紧凑单行摘要，用于列表展开区成本卡和槽位详情弹窗。 */
export function CredentialLifecycleStrip({
  lifecycle,
  className,
}: {
  lifecycle?: CredentialLifecycleSummary | null
  className?: string
}) {
  if (!lifecycle) return null
  const meta = lifecycleStatusMeta(lifecycle.status)
  const reqs = Number(lifecycle.requests || 0)
  const ok = Number(lifecycle.success_requests || 0)
  const refreshCount = Number(lifecycle.refresh_count || 0)
  const refreshFail = Number(lifecycle.refresh_fail_count || 0)
  const loadSource = lifecycleLoadSourceLabel(lifecycle.load_source)
  const detailTip = endDetailTooltip(lifecycle)

  return (
    <div
      data-credential-lifecycle-strip
      className={cn(
        'flex flex-wrap items-center gap-x-2.5 gap-y-1 border-t border-[color:var(--hairline)] pt-2 text-[11px] text-muted-foreground',
        className
      )}
    >
      <span
        className={cn(
          'rounded-[4px] px-1.5 py-0.5 text-[10px] leading-none font-semibold',
          meta.cls
        )}
        title={detailTip}
      >
        当前凭证 · {meta.label}
      </span>
      {loadSource ? (
        <span className='rounded bg-muted/70 px-1 py-0.5 text-[10px] leading-none text-muted-foreground'>
          {loadSource}
        </span>
      ) : null}
      {lifecycle.end_reason && lifecycle.status !== 'active' ? (
        <span
          className='max-w-[180px] truncate text-[color:var(--status-bad)]'
          title={detailTip}
        >
          {lifecycleEndReasonLabel(lifecycle.end_reason)}
        </span>
      ) : null}
      {lifecycle.loaded_at ? (
        <span className='tabular-nums'>
          加载于 {fmtExpiresAt(lifecycle.loaded_at)}
        </span>
      ) : null}
      {lifecycle.active_ms != null ? (
        <span className='tabular-nums'>
          活跃 {formatLifecycleDuration(lifecycle.active_ms)}
        </span>
      ) : null}
      <span className='tabular-nums'>
        {fmtNum(reqs)} 请求
        {reqs > 0 ? ` (${successRateText(reqs, ok)})` : ''}
        {Number(lifecycle.billed_requests || 0) > 0
          ? ` · 计费 ${fmtNum(Number(lifecycle.billed_requests || 0))}`
          : ''}
      </span>
      <span className='tabular-nums'>
        累计消耗{' '}
        {fmtUsd(Number(lifecycle.actual_cost ?? lifecycle.total_cost ?? 0), 2)}
      </span>
      {refreshCount > 0 ? (
        <span className='tabular-nums'>
          刷新 {refreshCount}次
          {refreshFail > 0 ? (
            <span className='text-[color:var(--status-bad)]'>
              （失败 {refreshFail}）
            </span>
          ) : null}
        </span>
      ) : null}
    </div>
  )
}

/**
 * Tier 3：完整凭证全生命周期统计面板。
 * 复用于统计弹窗（VmStatsDialog）、账号详情页（VmAccountTab）、Gemini 环境分析区和账号生命周期页详情抽屉。
 */
export function CredentialLifecyclePanel({
  lifecycle: currentLifecycle,
  aggregate,
  history,
  compact = false,
  className,
}: {
  lifecycle?: CredentialLifecycleSummary | null
  aggregate?: CredentialLifecycleAggregate | null
  history?: CredentialLifecycleSummary[] | null
  compact?: boolean
  className?: string
}) {
  const allHist = history?.filter(Boolean) ?? []
  const promoted =
    !currentLifecycle &&
    (allHist[0]?.status === 'revoked' || allHist[0]?.status === 'banned')
      ? allHist[0]
      : null
  const lifecycle = currentLifecycle ?? promoted
  const hist = promoted ? allHist.slice(1) : allHist
  if (!lifecycle && hist.length === 0) return null

  const meta = lifecycle ? lifecycleStatusMeta(lifecycle.status) : null
  const loadSource = lifecycle
    ? lifecycleLoadSourceLabel(lifecycle.load_source)
    : ''
  const actorLabel = lifecycle?.actor
    ? lifecycleActorLabel(lifecycle.actor)
    : ''
  const reqs = Number(lifecycle?.requests || 0)
  const succ = Number(lifecycle?.success_requests || 0)
  const errs = Number(lifecycle?.error_requests || 0)
  const billedReqs = Number(lifecycle?.billed_requests || 0)
  const inTok = Number(lifecycle?.input_tokens || 0)
  const outTok = Number(lifecycle?.output_tokens || 0)
  const readTok = Number(lifecycle?.cache_read_tokens || 0)
  const writeTok = Number(lifecycle?.cache_creation_tokens || 0)
  const totalTok = Number(lifecycle?.total_tokens || 0)
  const totalCost = Number(lifecycle?.total_cost || 0)
  const actualCost =
    lifecycle?.actual_cost != null ? Number(lifecycle.actual_cost) : null

  const errorChips = lifecycle
    ? (
        [
          ['429 限流', lifecycle.status_429_count],
          ['401 鉴权', lifecycle.status_401_count],
          ['403 拒绝', lifecycle.status_403_count],
          ['5xx 上游', lifecycle.status_5xx_count],
          ['529 过载', lifecycle.status_529_count],
          ['尝试错误', lifecycle.attempt_errors],
        ] as const
      ).filter(([, n]) => Number(n || 0) > 0)
    : []

  const refreshCount = Number(lifecycle?.refresh_count || 0)
  const refreshFail = Number(lifecycle?.refresh_fail_count || 0)
  const isTerminalDead =
    lifecycle?.status === 'revoked' || lifecycle?.status === 'banned'

  const activeHealth = lifecycle
    ? resolveActiveLifecycleHealth(lifecycle)
    : { reasonKey: null, reasonLabel: null, detail: null }

  return (
    <section
      data-credential-lifecycle-panel
      aria-label='凭证全生命周期统计'
      className={cn(
        'rounded-xl border border-border/70 bg-card/80',
        compact ? 'space-y-2.5 p-3' : 'space-y-3 p-3.5',
        className
      )}
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <h3 className='text-sm font-semibold'>
            {currentLifecycle
              ? '当前凭证全生命周期'
              : promoted
                ? '上一个凭证全生命周期'
                : '凭证历史'}
          </h3>
          {meta ? (
            <span
              className={cn(
                'rounded-[5px] px-1.5 py-0.5 text-[11px] leading-none font-semibold',
                meta.cls
              )}
            >
              {meta.label}
            </span>
          ) : null}
          {lifecycle?.slot_code ? (
            <span className='rounded border border-border/70 bg-muted/60 px-1.5 py-0.5 font-mono text-[11px] leading-none text-muted-foreground tabular-nums'>
              {lifecycle.slot_code}
            </span>
          ) : null}
          {loadSource ? (
            <span
              className='rounded border border-border/60 bg-muted/40 px-1.5 py-0.5 text-[11px] leading-none text-muted-foreground'
              title={`导入来源：${lifecycle?.load_source}`}
            >
              {loadSource}
            </span>
          ) : null}
          {actorLabel ? (
            <span className='text-[11px] text-muted-foreground'>
              操作人：{actorLabel}
            </span>
          ) : null}
        </div>
        {lifecycle?.loaded_at ? (
          <span className='text-xs text-muted-foreground tabular-nums'>
            加载于 {fmtExpiresAt(lifecycle.loaded_at)}
            {lifecycle.last_used_at
              ? ` · 最近使用 ${fmtExpiresAt(lifecycle.last_used_at)}`
              : ''}
          </span>
        ) : null}
      </div>

      {lifecycle && (lifecycle.end_reason || lifecycle.end_detail) ? (
        <div
          className={cn(
            'rounded-lg border px-2.5 py-1.5 text-xs',
            isTerminalDead
              ? 'border-[color:var(--status-bad)]/30 bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
              : 'border-border/60 bg-muted/35 text-muted-foreground'
          )}
          title={endDetailTooltip(lifecycle)}
        >
          <div className='flex flex-wrap items-center gap-x-2 gap-y-0.5'>
            <span className='font-medium'>
              结束原因：{lifecycleEndReasonLabel(lifecycle.end_reason)}
            </span>
            {lifecycle.ended_at ? (
              <span className='text-[11px] tabular-nums opacity-85'>
                · 结束于 {fmtExpiresAt(lifecycle.ended_at)}
              </span>
            ) : null}
          </div>
          {lifecycle.end_detail ? (
            <div className='mt-0.5 font-mono text-[11px] break-all opacity-90'>
              {lifecycle.end_detail}
            </div>
          ) : null}
        </div>
      ) : lifecycle && (activeHealth.reasonLabel || activeHealth.detail) ? (
        <div
          className={cn(
            'rounded-lg border px-2.5 py-1.5 text-xs',
            lifecycle.current_availability === 'unavailable'
              ? 'border-[color:var(--status-bad)]/30 bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
              : 'border-border/60 bg-muted/35 text-muted-foreground'
          )}
        >
          <div className='font-medium'>
            当前状态：{activeHealth.reasonLabel || '当前异常'}
          </div>
          {activeHealth.detail ? (
            <div className='mt-0.5 font-mono text-[11px] break-all opacity-90'>
              {activeHealth.detail}
            </div>
          ) : null}
        </div>
      ) : null}

      {lifecycle ? (
        <>
          <div className='grid grid-cols-2 gap-2.5 lg:grid-cols-4'>
            <div className='rounded-lg border border-border/50 bg-muted/30 px-2.5 py-2'>
              <div className='text-[11px] text-muted-foreground'>活跃时长</div>
              <div className='mt-0.5 font-mono text-sm font-semibold tabular-nums'>
                {formatLifecycleDuration(lifecycle.active_ms)}
              </div>
              <div className='mt-0.5 truncate text-[11px] text-muted-foreground tabular-nums'>
                {lifecycle.total_ms != null
                  ? `总存续 ${formatLifecycleDuration(lifecycle.total_ms)}`
                  : lifecycle.first_used_at
                    ? `首用 ${fmtExpiresAt(lifecycle.first_used_at)}`
                    : '尚未产生请求'}
              </div>
            </div>

            <div className='rounded-lg border border-border/50 bg-muted/30 px-2.5 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                累计请求 · 成功率
              </div>
              <div className='mt-0.5 flex items-baseline gap-1.5 font-mono text-sm font-semibold tabular-nums'>
                <span>{fmtNum(reqs)}</span>
                <span className='text-xs font-medium text-muted-foreground'>
                  {successRateText(reqs, succ)}
                </span>
              </div>
              <div className='mt-0.5 truncate text-[11px] text-muted-foreground tabular-nums'>
                {billedReqs > 0 ? (
                  <>
                    计费{' '}
                    <span className='font-medium text-foreground'>
                      {fmtNum(billedReqs)}
                    </span>{' '}
                    ·{' '}
                  </>
                ) : null}
                成功{' '}
                <span className='text-[color:var(--status-ok)]'>
                  {fmtNum(succ)}
                </span>{' '}
                / 失败{' '}
                <span
                  className={
                    errs > 0 ? 'text-[color:var(--status-bad)]' : undefined
                  }
                >
                  {fmtNum(errs)}
                </span>
              </div>
            </div>

            <div className='rounded-lg border border-border/50 bg-muted/30 px-2.5 py-2'>
              <div className='text-[11px] text-muted-foreground'>累计实扣</div>
              <div className='mt-0.5 font-mono text-sm font-semibold tabular-nums'>
                {fmtUsd(actualCost ?? totalCost, 2)}
              </div>
              <div className='mt-0.5 truncate text-[11px] text-muted-foreground tabular-nums'>
                {actualCost != null && Math.abs(actualCost - totalCost) > 0.005
                  ? `基础价 ${fmtUsd(totalCost, 2)}`
                  : reqs > 0 && Number(lifecycle.avg_duration_ms) > 0
                    ? `均值 ${fmtMs(lifecycle.avg_duration_ms)}${Number(lifecycle.avg_ttft_ms) > 0 ? ` · TTFT ${fmtMs(lifecycle.avg_ttft_ms)}` : ''}`
                    : '按网关记录'}
              </div>
            </div>

            <div className='rounded-lg border border-border/50 bg-muted/30 px-2.5 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                累计 Token
              </div>
              <div className='mt-0.5 font-mono text-sm font-semibold tabular-nums'>
                {fmtNum(totalTok)}
              </div>
              <div
                className='mt-0.5 truncate font-mono text-[11px] text-muted-foreground tabular-nums'
                title={`输入 ${fmtNum(inTok)} · 输出 ${fmtNum(outTok)} · 缓存读 ${fmtNum(readTok)} · 缓存写 ${fmtNum(writeTok)}`}
              >
                ↑{fmtNum(inTok)} ↓{fmtNum(outTok)}
                {readTok || writeTok
                  ? ` · 读${fmtNum(readTok)} 写${fmtNum(writeTok)}`
                  : ''}
              </div>
            </div>
          </div>

          {errorChips.length > 0 || refreshCount > 0 || refreshFail > 0 ? (
            <div className='flex flex-wrap items-center gap-x-3 gap-y-1.5 text-xs text-muted-foreground'>
              {errorChips.map(([label, count]) => (
                <span
                  key={label}
                  className='inline-flex items-center gap-1 rounded border border-[color:var(--status-bad)]/25 bg-[color:var(--status-bad-bg)] px-1.5 py-0.5 font-mono text-[11px] text-[color:var(--status-bad)] tabular-nums'
                >
                  {label} {fmtNum(Number(count))}
                </span>
              ))}
              {refreshCount > 0 || refreshFail > 0 ? (
                <span className='tabular-nums'>
                  令牌刷新 {refreshCount} 次
                  {refreshFail > 0 ? (
                    <span className='text-[color:var(--status-bad)]'>
                      （失败 {refreshFail} 次）
                    </span>
                  ) : null}
                  {lifecycle.last_refreshed_at
                    ? ` · 最近 ${fmtExpiresAt(lifecycle.last_refreshed_at)}`
                    : ''}
                </span>
              ) : null}
            </div>
          ) : null}
        </>
      ) : null}

      {aggregate && aggregate.lifecycles_count > 1 ? (
        <div className='rounded-lg border border-border/60 bg-muted/35 px-2.5 py-1.5 text-xs text-muted-foreground tabular-nums'>
          同凭证跨槽位合计（共 {aggregate.lifecycles_count} 段生命周期）：
          <span className='font-mono font-medium text-foreground'>
            {' '}
            {fmtNum(aggregate.requests)} 请求
          </span>
          {Number(aggregate.billed_requests || 0) > 0 ? (
            <>
              {' '}
              （计费{' '}
              <span className='font-mono font-medium text-foreground'>
                {fmtNum(Number(aggregate.billed_requests || 0))}
              </span>
              ）
            </>
          ) : null}{' '}
          ·{' '}
          <span className='font-mono font-medium text-foreground'>
            {fmtNum(aggregate.total_tokens)} tok
          </span>{' '}
          ·{' '}
          <span className='font-mono font-medium text-foreground'>
            {fmtUsd(aggregate.actual_cost ?? aggregate.total_cost, 2)}
          </span>
          {aggregate.active_ms != null
            ? ` · 累计活跃 ${formatLifecycleDuration(aggregate.active_ms)}`
            : ''}
        </div>
      ) : null}

      {hist.length > 0 ? (
        <details className='border-t border-[color:var(--hairline)] pt-2'>
          <summary className='cursor-pointer text-xs font-medium text-muted-foreground hover:text-foreground'>
            历史凭证统计（{hist.length}）
          </summary>
          <div className='mt-2 overflow-x-auto'>
            <table className='m-cards w-full text-xs'>
              <thead>
                <tr className='border-b text-[11px] text-muted-foreground'>
                  <th className='py-1 pr-2 text-left font-medium'>
                    凭证 / 邮箱
                  </th>
                  <th className='py-1 pr-2 text-left font-medium'>状态</th>
                  <th className='py-1 pr-2 text-left font-medium'>起止时间</th>
                  <th className='py-1 pr-2 text-left font-medium'>结束原因</th>
                  <th className='py-1 pr-2 text-right font-medium'>请求</th>
                  <th className='py-1 pr-2 text-right font-medium'>Token</th>
                  <th className='py-1 pr-2 text-right font-medium'>费用</th>
                  <th className='py-1 text-right font-medium'>活跃</th>
                </tr>
              </thead>
              <tbody className='divide-y divide-[color:var(--hairline)] font-mono tabular-nums'>
                {hist.map((item) => {
                  const itemReq = Number(item.requests || 0)
                  const itemOk = Number(item.success_requests || 0)
                  const itemMeta = lifecycleStatusMeta(item.status)
                  const itemTip = endDetailTooltip(item)

                  return (
                    <tr key={item.lifecycle_id}>
                      <td
                        data-m='head'
                        className='max-w-[160px] truncate py-1.5 pr-2 font-sans max-md:text-wrap'
                        title={item.email || item.credential_key}
                      >
                        {item.email || item.credential_key}
                      </td>
                      <td
                        data-m='end'
                        className='py-1.5 pr-2 font-sans whitespace-nowrap'
                      >
                        <span
                          className={cn(
                            'rounded-[4px] px-1.5 py-0.5 text-[10px] leading-none font-semibold',
                            itemMeta.cls
                          )}
                        >
                          {itemMeta.label}
                        </span>
                      </td>
                      <td
                        data-m='full'
                        data-label='起止时间'
                        className='py-1.5 pr-2 text-[11px] whitespace-nowrap text-muted-foreground'
                      >
                        {item.loaded_at ? fmtExpiresAt(item.loaded_at) : '—'}
                        {item.ended_at
                          ? ` ~ ${fmtExpiresAt(item.ended_at)}`
                          : ''}
                      </td>
                      <td
                        data-label='结束原因'
                        className='max-w-[160px] truncate py-1.5 pr-2 font-sans text-muted-foreground'
                        title={itemTip}
                      >
                        {lifecycleEndReasonLabel(item.end_reason)}
                      </td>
                      <td
                        data-label='请求'
                        className='py-1.5 pr-2 text-right whitespace-nowrap'
                        title={
                          item.billed_requests != null
                            ? `总请求 ${fmtNum(itemReq)} · 计费请求（含免费）${fmtNum(item.billed_requests)} · 未计费 ${fmtNum(item.unbilled_requests ?? 0)}`
                            : undefined
                        }
                      >
                        <div>
                          {fmtNum(itemReq)}
                          {itemReq > 0 ? (
                            <span className='ml-1 text-[10.5px] text-muted-foreground'>
                              ({successRateText(itemReq, itemOk)})
                            </span>
                          ) : null}
                        </div>
                        {Number(item.billed_requests || 0) > 0 ? (
                          <div className='text-[10px] text-muted-foreground'>
                            计费 {fmtNum(Number(item.billed_requests || 0))}
                          </div>
                        ) : null}
                      </td>
                      <td
                        data-label='Token'
                        className='py-1.5 pr-2 text-right whitespace-nowrap text-muted-foreground'
                      >
                        {fmtNum(item.total_tokens)}
                      </td>
                      <td
                        data-label='费用'
                        className='py-1.5 pr-2 text-right font-medium whitespace-nowrap'
                      >
                        {fmtUsd(item.actual_cost ?? item.total_cost, 2)}
                      </td>
                      <td
                        data-label='活跃'
                        className='py-1.5 text-right whitespace-nowrap text-muted-foreground'
                      >
                        {formatLifecycleDuration(item.active_ms)}
                      </td>
                    </tr>
                  )
                })}
              </tbody>
            </table>
          </div>
        </details>
      ) : null}
    </section>
  )
}
