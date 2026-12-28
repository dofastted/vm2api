import { Link } from '@tanstack/react-router'
import type { ErrorCollection } from '@/types/panel-logs'
import { fmtNum } from '@/lib/format'
import { resolveMutedClasses } from '@/lib/log-mute'
import { ERROR_CLASS_TONE } from '@/lib/log-tone'
import { Button } from '@/components/ui/button'
import { EmptyState } from '@/components/empty-state'
import { PanelCard } from '@/features/overview/panel-card'

function toneStyle(id: string): React.CSSProperties {
  const tone = ERROR_CLASS_TONE[id] || 'bad'
  return {
    color: `var(--status-${tone})`,
    backgroundColor: `var(--status-${tone}-bg)`,
    borderColor: `var(--status-${tone})`,
  }
}

/** 后端只归类窗口内最近的这么多条错误（`window_stats` 的 `LIMIT`）。 */
const COLLECTION_LIMIT = 2000

/**
 * 近 1 小时的错误归类。含限流、鉴权等不影响成功率的错误，所以总数会大于「服务质量」里的
 * 错误数。分类 chip 跳到日志页，带上同一时间起点和 `error_class`。
 */
export function ErrorCollectionSummary({
  collection,
  serverMuted,
  since,
}: {
  collection: ErrorCollection | null | undefined
  serverMuted?: string[]
  /** 窗口起点，毫秒。 */
  since?: number
}) {
  const bag = collection ?? null
  const classes = bag?.by_class || []
  const muted = new Set(resolveMutedClasses(serverMuted))
  const visible = classes.filter((c) => !muted.has(c.id))
  const hidden = classes.filter((c) => muted.has(c.id))
  const visibleTotal = visible.reduce((n, c) => n + (Number(c.count) || 0), 0)
  const mutedTotal = hidden.reduce((n, c) => n + (Number(c.count) || 0), 0)

  return (
    <PanelCard
      title='错误集合'
      meta={
        <span className='tabular-nums'>
          近 1 小时
          {visibleTotal ? ` · ${fmtNum(visibleTotal)} 条，含限流与鉴权` : null}
          {mutedTotal ? ` · 已屏蔽 ${fmtNum(mutedTotal)} 条` : null}
          {(bag?.total ?? 0) >= COLLECTION_LIMIT
            ? ` · 只归类最近 ${COLLECTION_LIMIT} 条`
            : null}
        </span>
      }
      action={
        <Button variant='outline' size='sm' asChild>
          <Link to='/logs' search={{ failedOnly: true, startTime: since }}>
            查看错误日志
          </Link>
        </Button>
      }
    >
      <div className='px-4 py-3'>
        {bag == null ? (
          <EmptyState reason='错误统计暂不可用' />
        ) : !visible.length && !hidden.length ? (
          <EmptyState reason='该窗口无错误' />
        ) : (
          <div className='flex flex-wrap gap-2'>
            {visible.length ? (
              visible.map((c) => (
                <Link
                  key={c.id}
                  to='/logs'
                  search={{
                    error_class: c.id,
                    failedOnly: true,
                    startTime: since,
                  }}
                  className='inline-flex items-center gap-2 rounded-full border px-2.5 py-1 text-xs transition-opacity hover:opacity-80 max-md:min-h-11 max-md:px-4'
                  style={toneStyle(c.id)}
                  title={`只看${c.label}`}
                >
                  <b className='font-semibold'>{c.label}</b>
                  <span className='tabular-nums'>{fmtNum(c.count)}</span>
                  <em className='text-[10px] not-italic opacity-70 max-md:opacity-100'>
                    {c.owner === 'provider'
                      ? '上游'
                      : c.owner === 'client'
                        ? '客户端'
                        : '平台'}
                  </em>
                </Link>
              ))
            ) : (
              <span className='text-xs text-muted-foreground'>
                本摘要中的错误均来自已屏蔽的错误类
              </span>
            )}
          </div>
        )}
      </div>
    </PanelCard>
  )
}
