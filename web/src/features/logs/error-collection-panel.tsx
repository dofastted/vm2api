import { memo, useState } from 'react'
import type {
  ErrorCodeBucket,
  ErrorCollection,
  IngressHit,
} from '@/types/panel-logs'
import { ChevronDown, EyeOff, Eye } from 'lucide-react'
import { fmtNum } from '@/lib/format'
import { maskPresentedKey } from '@/lib/log-mute'
import { ERROR_CLASS_TONE } from '@/lib/log-tone'
import { cn } from '@/lib/utils'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { LOG_FOCUS_RING } from './log-cells'

const LS_OPEN = 'kin_logs_errors_open'

function readInitialOpen(defaultOpen?: boolean): boolean {
  if (defaultOpen !== undefined) return defaultOpen
  try {
    return localStorage.getItem(LS_OPEN) === '1'
  } catch {
    return false
  }
}

/** 走 :root 的 --status-* 设计 token，不自造颜色（quality-guidelines）。 */
function toneStyle(id: string): React.CSSProperties {
  const tone = ERROR_CLASS_TONE[id] || 'bad'
  return {
    color: `var(--status-${tone})`,
    backgroundColor: `var(--status-${tone}-bg)`,
    borderColor: `var(--status-${tone})`,
  }
}

function ClassChip({
  id,
  label,
  count,
  muted,
  active,
  onToggleMute,
  onSelect,
}: {
  id: string
  label: string
  count: number
  muted: boolean
  active: boolean
  onToggleMute: (id: string) => void
  onSelect: (id: string) => void
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-xs',
        muted && 'border-border/60 bg-muted/40 text-muted-foreground',
        active && 'ring-2 ring-primary/40'
      )}
      style={muted ? undefined : toneStyle(id)}
    >
      <button
        type='button'
        onClick={() => onSelect(id)}
        className='min-h-6 cursor-pointer rounded-full font-medium pointer-coarse:py-0.5'
        title={`只看${label}`}
      >
        {label} {count}
      </button>
      <button
        type='button'
        onClick={() => onToggleMute(id)}
        className={`relative -my-0.5 -mr-1 inline-flex size-6 cursor-pointer items-center justify-center rounded-full opacity-60 transition-opacity hover:opacity-100 pointer-coarse:opacity-90 pointer-coarse:after:absolute pointer-coarse:after:-inset-2.5 ${LOG_FOCUS_RING}`}
        aria-label={muted ? `取消屏蔽${label}` : `屏蔽${label}`}
      >
        {muted ? (
          <Eye className='size-3' aria-hidden='true' />
        ) : (
          <EyeOff className='size-3' aria-hidden='true' />
        )}
      </button>
    </span>
  )
}

const REGION_CLASS = `overflow-x-auto focus-visible:ring-inset ${LOG_FOCUS_RING}`

function IngressHitsTable({ hits }: { hits: IngressHit[] }) {
  return (
    <div className='overflow-hidden rounded-lg border border-border/60'>
      <div className='border-b border-border/60 bg-muted/30 px-3 py-1.5 text-xs font-medium text-muted-foreground'>
        入站鉴权失败来源（按 Key + IP 分组，前 40）
      </div>
      <div
        tabIndex={0}
        role='region'
        aria-label='入站鉴权失败来源表'
        className={REGION_CLASS}
      >
        <table className='w-full min-w-[560px] text-xs'>
          <thead>
            <tr className='h-7 border-b border-border/60 text-[11px] font-medium text-muted-foreground/80'>
              <th scope='col' className='px-3 text-left'>
                入站 Key（已掩码）
              </th>
              <th scope='col' className='px-1.5 text-left'>
                IP
              </th>
              <th scope='col' className='px-1.5 text-left'>
                错误码
              </th>
              <th scope='col' className='px-1.5 text-right'>
                次数
              </th>
              <th scope='col' className='px-3 text-right'>
                最近
              </th>
            </tr>
          </thead>
          <tbody>
            {hits.map((hit, i) => (
              <tr
                key={`${maskPresentedKey(hit.api_key_presented)}-${hit.ip}-${i}`}
                className='h-9 border-b border-border/40 last:border-b-0'
              >
                {/* 明文不可回显：只渲染掩码结果，不设 title、不提供复制。 */}
                <td className='max-w-[220px] truncate px-3 font-mono'>
                  {maskPresentedKey(hit.api_key_presented)}
                </td>
                <td className='px-1.5 font-mono whitespace-nowrap text-muted-foreground'>
                  {hit.ip || '—'}
                </td>
                <td className='px-1.5 whitespace-nowrap text-muted-foreground'>
                  {hit.error_code || '—'}
                </td>
                <td className='px-1.5 text-right font-mono tabular-nums'>
                  {hit.count}
                </td>
                <td className='px-3 text-right font-mono whitespace-nowrap text-muted-foreground tabular-nums'>
                  {hit.last_ts
                    ? new Date(hit.last_ts).toTimeString().slice(0, 8)
                    : '—'}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  )
}

/**
 * 错误码明细。屏蔽的类整行隐掉，除非正在下钻它 ——
 * 「点已屏蔽的 chip 看明细」这条路径靠的就是这个例外。
 */
function ByCodeTable({
  codes,
  onSelectClass,
  onSelectVm,
}: {
  codes: ErrorCodeBucket[]
  onSelectClass: (id: string) => void
  onSelectVm?: (vmId: string) => void
}) {
  return (
    <div className='overflow-hidden rounded-lg border border-border/60'>
      <div
        tabIndex={0}
        role='region'
        aria-label='错误码明细表'
        className={REGION_CLASS}
      >
        <table className='w-full min-w-[420px] text-xs'>
          <thead>
            <tr className='h-7 border-b border-border/60 bg-muted/30 text-[11px] font-medium text-muted-foreground/80'>
              <th scope='col' className='px-3 text-left'>
                归类
              </th>
              <th scope='col' className='px-1.5 text-left'>
                错误码
              </th>
              <th scope='col' className='px-1.5 text-right'>
                次数
              </th>
              <th scope='col' className='px-3 text-left'>
                最近
              </th>
            </tr>
          </thead>
          <tbody>
            {codes.map((row) => {
              const classLabel = row.error_label || row.error_class
              return (
                <tr
                  key={`${row.error_class}:${row.error_code}`}
                  className='h-9 border-b border-border/40 last:border-b-0 hover:bg-accent/50'
                >
                  <td className='px-3 whitespace-nowrap'>
                    <button
                      type='button'
                      onClick={() => onSelectClass(row.error_class)}
                      className={`inline-flex min-h-6 cursor-pointer items-center rounded-xs text-left font-medium hover:underline ${LOG_FOCUS_RING}`}
                    >
                      {classLabel}
                    </button>
                  </td>
                  <td className='px-1.5 font-mono whitespace-nowrap'>
                    {row.error_code || '—'}
                  </td>
                  <td className='px-1.5 text-right font-mono tabular-nums'>
                    {row.count}
                  </td>
                  <td className='max-w-[320px] px-3 text-muted-foreground'>
                    <div className='flex items-center gap-1.5 overflow-hidden'>
                      {row.last_vm_code ? (
                        onSelectVm && row.last_vm_id ? (
                          <button
                            type='button'
                            onClick={() => onSelectVm(row.last_vm_id!)}
                            title={`点击按槽位 ${row.last_vm_code} 筛选日志`}
                            className={`relative inline-flex min-h-6 shrink-0 cursor-pointer items-center rounded border border-border/70 bg-muted/60 px-1.5 py-px font-mono text-[10.5px] leading-[1.4] text-foreground transition-colors hover:border-primary/50 hover:text-primary pointer-coarse:after:absolute pointer-coarse:after:-inset-2 ${LOG_FOCUS_RING}`}
                          >
                            {row.last_vm_code}
                          </button>
                        ) : (
                          <span className='shrink-0 rounded border border-border/70 bg-muted/60 px-1 py-px font-mono text-[10.5px] leading-[1.4] text-foreground'>
                            {row.last_vm_code}
                          </span>
                        )
                      ) : null}
                      <span className='min-w-0 truncate'>
                        {row.last_message || '—'}
                        {row.last_model
                          ? ` · ${String(row.last_model).replace(/-\d{8}$/, '')}`
                          : ''}
                      </span>
                    </div>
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

export const ErrorCollectionPanel = memo(function ErrorCollectionPanel({
  collection,
  muted,
  activeClass,
  defaultOpen,
  onToggleMute,
  onSelectClass,
  onSelectVm,
}: {
  collection: ErrorCollection
  muted: string[]
  activeClass: string
  defaultOpen?: boolean
  onToggleMute: (id: string) => void
  onSelectClass: (id: string) => void
  onSelectVm?: (vmId: string) => void
}) {
  // 默认收起（标题行保留分类摘要）；用户的展开偏好跨会话保留。
  const [open, setOpen] = useState(() => readInitialOpen(defaultOpen))
  const byClass = collection.by_class || []
  const hits = collection.ingress_hits || []
  if (!byClass.length && !hits.length) return null

  const visible = byClass.filter((c) => !muted.includes(c.id))
  const hidden = byClass.filter((c) => muted.includes(c.id))
  const codes = (collection.by_code || []).filter(
    (row) => !muted.includes(row.error_class) || activeClass === row.error_class
  )
  // ingress_hits 不受屏蔽影响（后端直接查 DB），所以 auth 被屏蔽时
  // 仍能靠这张表追查攻击来源 —— 这正是屏蔽 auth 后它存在的意义。
  const showHits =
    hits.length > 0 && (muted.includes('auth') || activeClass === 'auth')
  const visibleTotal = visible.reduce((n, c) => n + (Number(c.count) || 0), 0)

  function handleOpenChange(next: boolean) {
    setOpen(next)
    try {
      localStorage.setItem(LS_OPEN, next ? '1' : '0')
    } catch {
      // ignore storage errors
    }
  }

  return (
    <Collapsible
      open={open}
      onOpenChange={handleOpenChange}
      className='rounded-lg border border-border/60 bg-card'
    >
      <CollapsibleTrigger asChild>
        <button
          type='button'
          className='flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-xs text-muted-foreground transition-colors select-none hover:text-foreground'
        >
          <span>错误集合</span>
          {visibleTotal > 0 ? (
            <span className='font-semibold text-foreground tabular-nums'>
              {fmtNum(visibleTotal)}
            </span>
          ) : null}
          {!open ? (
            // 折叠态在标题行保留分类摘要 —— 折叠是省空间，不是藏异常。
            <span className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5'>
              {visible.map((c) => (
                <span
                  key={c.id}
                  className='whitespace-nowrap tabular-nums'
                  style={{
                    color: `var(--status-${ERROR_CLASS_TONE[c.id] || 'bad'})`,
                  }}
                >
                  {c.label || c.id} {fmtNum(c.count)}
                </span>
              ))}
              {hidden.length ? (
                <span className='whitespace-nowrap'>
                  已屏蔽 {hidden.length} 类
                </span>
              ) : null}
            </span>
          ) : null}
          <ChevronDown
            className={cn(
              'ml-auto size-3.5 shrink-0 text-muted-foreground/50 transition-transform duration-200',
              open && 'rotate-180'
            )}
          />
        </button>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className='space-y-2 px-3 pb-3'>
          <div className='flex flex-wrap items-center gap-1.5'>
            {visible.map((c) => (
              <ClassChip
                key={c.id}
                id={c.id}
                label={c.label || c.id}
                count={c.count}
                muted={false}
                active={activeClass === c.id}
                onToggleMute={onToggleMute}
                onSelect={onSelectClass}
              />
            ))}
            {visible.length === 0 && hidden.length > 0 ? (
              <span className='text-xs text-muted-foreground'>
                最近记录都是已屏蔽错误。点右侧「已屏蔽」里的类可查看明细。
              </span>
            ) : null}
          </div>
          {hidden.length ? (
            <div className='flex flex-wrap items-center gap-1.5 border-t border-border/40 pt-2'>
              <span className='text-xs text-muted-foreground'>已屏蔽</span>
              {hidden.map((c) => (
                <ClassChip
                  key={c.id}
                  id={c.id}
                  label={c.label || c.id}
                  count={c.count}
                  muted
                  active={activeClass === c.id}
                  onToggleMute={onToggleMute}
                  onSelect={onSelectClass}
                />
              ))}
            </div>
          ) : null}
          {codes.length ? (
            <div className='pt-1'>
              <ByCodeTable
                codes={codes}
                onSelectClass={onSelectClass}
                onSelectVm={onSelectVm}
              />
            </div>
          ) : null}
          {showHits ? (
            <div className='pt-1'>
              <IngressHitsTable hits={hits} />
            </div>
          ) : null}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
})
