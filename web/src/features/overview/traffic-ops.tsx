import type { OpsModelRow, OpsWindow } from '@/types/panel-overview'
import { fmtMs, fmtNum, fmtRate } from '@/lib/format'
import { cacheHitPct, fmtHitPct } from '@/lib/vm-usage'
import { PanelCard, StatCell } from '@/features/overview/panel-card'

type OpsTone = 'ok' | 'warn' | 'bad' | 'neutral'

function slaTone(sla: number | undefined): OpsTone {
  if (sla == null) return 'neutral'
  const p = sla * 100
  if (p < 90) return 'bad'
  if (p < 99) return 'warn'
  return 'ok'
}

function errTone(rate: number | undefined): OpsTone {
  if (rate == null) return 'neutral'
  const p = rate * 100
  if (p >= 10) return 'bad'
  if (p >= 5) return 'warn'
  return 'ok'
}

function ttftTone(p95: number | null | undefined): OpsTone {
  if (p95 == null) return 'neutral'
  if (p95 >= 8000) return 'bad'
  if (p95 >= 4000) return 'warn'
  return 'neutral'
}

const TONE_TEXT: Record<OpsTone, string> = {
  ok: 'text-[color:var(--status-ok)]',
  warn: 'text-[color:var(--status-warn)]',
  bad: 'text-[color:var(--status-bad)]',
  neutral: '',
}

const MODEL_FAMILIES = [
  { id: 'opus', label: 'Opus' },
  { id: 'sonnet', label: 'Sonnet' },
  { id: 'haiku', label: 'Haiku' },
  { id: 'fable', label: 'Fable' },
] as const

function modelFamilyOf(id: string | undefined): string {
  const s = String(id || '').toLowerCase()
  if (s.includes('haiku')) return 'haiku'
  if (s.includes('opus')) return 'opus'
  if (s.includes('fable') || s.includes('mythos')) return 'fable'
  if (s.includes('sonnet')) return 'sonnet'
  return 'other'
}

/**
 * 按模型家族聚合 `by_model`。「其他模型」取窗口总数减去各家族，表内合计因此等于
 * 窗口总数（后端只返回请求最多的 12 个模型，不能直接相加）。
 */
function opsModelFamilyRows(
  byModel: OpsModelRow[],
  total: { requests: number; errors: number }
): {
  model: string
  requests: number
  errors: number
  avg_first_token_ms: number | null
  avg_duration_ms: number | null
}[] {
  const bag: Record<
    string,
    {
      requests: number
      errors: number
      ttftSum: number
      ttftN: number
      durSum: number
      durN: number
    }
  > = Object.fromEntries(
    MODEL_FAMILIES.map((f) => [
      f.id,
      { requests: 0, errors: 0, ttftSum: 0, ttftN: 0, durSum: 0, durN: 0 },
    ])
  )
  for (const row of byModel || []) {
    const key = modelFamilyOf(row.model)
    const b = bag[key]
    if (!b) continue
    const n = Number(row.requests || 0)
    b.requests += n
    b.errors += Number(row.errors || 0)
    if (row.avg_first_token_ms != null) {
      const samples = Number(row.ttft_samples || n) || 0
      b.ttftSum += Number(row.avg_first_token_ms) * samples
      b.ttftN += samples
    }
    if (row.avg_duration_ms != null) {
      b.durSum += Number(row.avg_duration_ms) * n
      b.durN += n
    }
  }
  const rows: ReturnType<typeof opsModelFamilyRows> = MODEL_FAMILIES.map(
    (f) => {
      const b = bag[f.id]
      return {
        model: f.label,
        requests: b.requests,
        errors: b.errors,
        avg_first_token_ms: b.ttftN ? Math.round(b.ttftSum / b.ttftN) : null,
        avg_duration_ms: b.durN ? Math.round(b.durSum / b.durN) : null,
      }
    }
  )
  const rest = (key: 'requests' | 'errors') =>
    Math.max(0, total[key] - rows.reduce((n, r) => n + r[key], 0))
  if (rest('requests') > 0)
    rows.push({
      model: '其他模型',
      requests: rest('requests'),
      errors: rest('errors'),
      avg_first_token_ms: null,
      avg_duration_ms: null,
    })
  return rows
}

/** 近 1 小时服务质量与模型分布。`ops` 为空表示后端查询失败。 */
export function TrafficOps({
  ops,
  showModels = false,
}: {
  ops: OpsWindow | null | undefined
  showModels?: boolean
}) {
  if (!ops) {
    return (
      <p className='rounded-lg border border-dashed p-6 text-center text-sm text-muted-foreground'>
        近 1 小时统计暂不可用
      </p>
    )
  }
  const o = ops
  const sla = o.sla != null ? o.sla * 100 : null
  const err = o.error_rate != null ? o.error_rate * 100 : null
  const ttft = o.ttft || {}
  const dur = o.duration || {}
  const models = showModels
    ? opsModelFamilyRows(o.by_model || [], {
        requests: o.requests || 0,
        errors: o.errors || 0,
      })
    : []
  const streamPct = o.requests
    ? (((o.stream_requests || 0) / o.requests) * 100).toFixed(0)
    : null
  const hitPct =
    o.cache_hit_rate != null
      ? o.cache_hit_rate * 100
      : cacheHitPct(
          o.input_tokens,
          o.cache_read_tokens,
          o.cache_creation_tokens
        )
  const sticky = o.sticky || {}
  const stickyPct = sticky.rate != null ? sticky.rate * 100 : null

  const hasRequests = o.requests != null && o.requests > 0
  const noRequests = o.requests === 0
  const cells: {
    label: string
    value: string
    hint?: string
    tone?: OpsTone
  }[] = [
    {
      label: '成功率',
      value: !hasRequests || sla == null ? '—' : `${sla.toFixed(1)}%`,
      hint: hasRequests
        ? `${fmtNum(o.success || 0)} / ${fmtNum(o.requests || 0)} · 错 ${fmtNum(o.errors || 0)}`
        : noRequests
          ? '所选时段无请求'
          : undefined,
      tone: hasRequests ? slaTone(o.sla) : undefined,
    },
    {
      label: '错误率',
      value: !hasRequests || err == null ? '—' : `${err.toFixed(1)}%`,
      hint: hasRequests
        ? `429 ${fmtNum(o.status_429 || 0)} · 503 ${fmtNum(o.status_503 || 0)} · 529 ${fmtNum(o.status_529 || 0)}`
        : noRequests
          ? '所选时段无请求'
          : undefined,
      tone: hasRequests ? errTone(o.error_rate) : undefined,
    },
    {
      label: '首字 p50',
      value: fmtMs(ttft.p50_ms),
      hint: `avg ${fmtMs(ttft.avg_ms)} · ${fmtNum(ttft.samples || 0)} 样本`,
      tone: ttftTone(ttft.p95_ms),
    },
    {
      label: '首字 p95',
      value: fmtMs(ttft.p95_ms),
      hint: `p99 ${fmtMs(ttft.p99_ms)} · 最大 ${fmtMs(ttft.max_ms)}`,
      tone: ttftTone(ttft.p95_ms),
    },
    {
      label: '耗时 p50',
      value: fmtMs(dur.p50_ms),
      hint: `p95 ${fmtMs(dur.p95_ms)} · avg ${fmtMs(dur.avg_ms)}`,
    },
    {
      label: '平均 QPS',
      value: fmtRate(o.qps?.avg),
      hint: `最近有请求的分钟 ${fmtRate(o.qps?.current)} · 分钟峰值 ${fmtRate(o.qps?.peak)}`,
    },
    {
      label: '平均 TPS',
      value: fmtRate(o.tps?.avg, 1),
      hint: `入 ${fmtNum(o.input_tokens || 0)} / 出 ${fmtNum(o.output_tokens || 0)} · TPS 另计缓存读写`,
    },
    {
      label: '流式占比',
      value: streamPct == null ? '—' : `${streamPct}%`,
      hint: `流式 ${fmtNum(o.stream_requests || 0)}`,
    },
    {
      label: '缓存命中',
      value: hitPct == null ? '—' : fmtHitPct(hitPct),
      hint: `读 ${fmtNum(o.cache_read_tokens || 0)} · 写 ${fmtNum(o.cache_creation_tokens || 0)}`,
    },
    {
      label: '粘性调度',
      value: stickyPct == null ? '—' : fmtHitPct(stickyPct),
      hint: o.sticky
        ? `会话命中 ${fmtNum(sticky.hits || 0)} / ${fmtNum(sticky.selections || 0)} 次选号，含重试`
        : undefined,
    },
  ]

  return (
    <div className='space-y-3'>
      <PanelCard title='服务质量' meta='近 1 小时'>
        {/* 10 格：2 列与 5 列都整除，避免 gap-px 网格尾行漏底色。 */}
        <div className='grid grid-cols-2 gap-px bg-border/60 xl:grid-cols-5'>
          {cells.map((c) => (
            <StatCell
              key={c.label}
              label={c.label}
              value={c.value}
              hint={c.hint}
              valueClassName={TONE_TEXT[c.tone || 'neutral']}
            />
          ))}
        </div>
      </PanelCard>
      {models.length ? (
        <PanelCard title='模型家族' meta='近 1 小时'>
          <div
            tabIndex={0}
            role='region'
            aria-label='模型家族统计表'
            className='overflow-x-auto focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none focus-visible:ring-inset'
          >
            <table className='w-full min-w-[420px] caption-bottom text-xs max-md:min-w-0'>
              <caption className='sr-only'>
                近 1 小时各模型家族请求、错误与延迟统计
              </caption>
              <thead>
                <tr className='h-8 border-b bg-muted/30 text-[11px] font-medium text-muted-foreground/80'>
                  <th
                    scope='col'
                    className='px-4 text-left font-medium whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                  >
                    模型家族
                  </th>
                  <th
                    scope='col'
                    className='px-4 text-right font-medium whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                  >
                    请求
                  </th>
                  <th
                    scope='col'
                    className='px-4 text-right font-medium whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                  >
                    错误
                  </th>
                  <th
                    scope='col'
                    className='px-4 text-right font-medium whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                  >
                    首字 avg
                  </th>
                  <th
                    scope='col'
                    className='px-4 text-right font-medium whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                  >
                    耗时 avg
                  </th>
                </tr>
              </thead>
              <tbody>
                {models.map((m) => (
                  <tr key={m.model} className='h-9 border-t'>
                    <th
                      scope='row'
                      className='px-4 text-left font-mono font-normal whitespace-nowrap max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                    >
                      {m.model}
                    </th>
                    <td className='px-4 text-right whitespace-nowrap tabular-nums max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'>
                      {fmtNum(m.requests)}
                    </td>
                    <td
                      className='px-4 text-right whitespace-nowrap tabular-nums max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'
                      style={
                        m.errors ? { color: 'var(--status-bad)' } : undefined
                      }
                    >
                      {fmtNum(m.errors)}
                    </td>
                    <td className='px-4 text-right whitespace-nowrap tabular-nums max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'>
                      {fmtMs(m.avg_first_token_ms)}
                    </td>
                    <td className='px-4 text-right whitespace-nowrap tabular-nums max-md:px-1.5 max-md:first:ps-4 max-md:last:pe-4'>
                      {fmtMs(m.avg_duration_ms)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </PanelCard>
      ) : null}
    </div>
  )
}
