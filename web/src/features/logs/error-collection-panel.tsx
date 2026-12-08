import { useState } from 'react'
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
        className='cursor-pointer font-medium pointer-coarse:py-0.5'
        title={`只看${label}`}
      >
        {label} {count}
      </button>
      <button
        type='button'
        onClick={() => onToggleMute(id)}
        className='relative cursor-pointer rounded-full opacity-60 transition-opacity hover:opacity-100 pointer-coarse:-mr-1 pointer-coarse:p-1.5 pointer-coarse:opacity-90 pointer-coarse:after:absolute pointer-coarse:after:-inset-2'
        title={muted ? '取消屏蔽' : '屏蔽这一类'}
        aria-label={muted ? `取消屏蔽${label}` : `屏蔽${label}`}
      >
        {muted ? <Eye className='size-3' /> : <EyeOff className='size-3' />}
      </button>
    </span>
  )
}

function IngressHitsTable({ hits }: { hits: IngressHit[] }) {
  return (
    <div className='overflow-hidden rounded-lg border border-border/60'>
      <div className='border-b border-border/60 bg-muted/30 px-3 py-1.5 text-xs font-medium text-muted-foreground'>
        入站鉴权失败来源（按 Key + IP 分组，前 40）
      </div>
      <div className='overflow-x-auto overscroll-y-auto'>
        <div className='min-w-[560px]'>
          <div className='flex h-7 items-center border-b border-border/60 px-3 text-[11px] font-medium text-muted-foreground/80'>
            <div className='min-w-[160px] flex-[2] truncate'>
              入站 Key（已掩码）
            </div>
            <div className='min-w-[110px] flex-1 truncate px-1.5'>IP</div>
            <div className='min-w-[110px] flex-1 truncate px-1.5'>错误码</div>
            <div className='min-w-[60px] flex-[0.6] truncate px-1.5 text-right'>
              次数
            </div>
            <div className='min-w-[80px] flex-1 truncate px-1.5 text-right'>
              最近
            </div>
          </div>
          {hits.map((hit, i) => (
            <div
              key={`${maskPresentedKey(hit.api_key_presented)}-${hit.ip}-${i}`}
              className='flex h-9 items-center border-b border-border/40 px-3 text-xs last:border-b-0'
            >
              {/* 明文不可回显：只渲染掩码结果，不设 title、不提供复制。 */}
              <div className='min-w-[160px] flex-[2] truncate font-mono'>
                {maskPresentedKey(hit.api_key_presented)}
              </div>
              <div className='min-w-[110px] flex-1 truncate px-1.5 font-mono text-muted-foreground'>
                {hit.ip || '—'}
              </div>
              <div className='min-w-[110px] flex-1 truncate px-1.5 text-muted-foreground'>
                {hit.error_code || '—'}
              </div>
              <div className='min-w-[60px] flex-[0.6] truncate px-1.5 text-right font-mono'>
                {hit.count}
              </div>
              <div className='min-w-[80px] flex-1 truncate px-1.5 text-right font-mono text-muted-foreground'>
                {hit.last_ts
                  ? new Date(hit.last_ts).toTimeString().slice(0, 8)
                  : '—'}
              </div>
            </div>
          ))}
        </div>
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
      <div className='overflow-x-auto overscroll-y-auto'>
        <div className='min-w-[460px]'>
          <div className='flex h-7 items-center border-b border-border/60 bg-muted/30 px-3 text-[11px] font-medium text-muted-foreground/80'>
            <div className='min-w-[80px] flex-1 truncate'>归类</div>
            <div className='min-w-[130px] flex-[1.4] truncate px-1.5'>
              错误码
            </div>
            <div className='min-w-[56px] flex-[0.5] truncate px-1.5 text-right'>
              次数
            </div>
            <div className='min-w-[160px] flex-[2.5] truncate px-1.5'>最近</div>
          </div>
          {codes.map((row) => (
            <div
              key={`${row.error_class}:${row.error_code}`}
              role='button'
              tabIndex={0}
              onClick={() => onSelectClass(row.error_class)}
              onKeyDown={(event) => {
                if (event.target !== event.currentTarget) return
                if (event.key === 'Enter' || event.key === ' ') {
                  event.preventDefault()
                  onSelectClass(row.error_class)
                }
              }}
              className='flex h-9 w-full cursor-pointer items-center border-b border-border/40 px-3 text-left text-xs transition-colors last:border-b-0 hover:bg-accent/50'
            >
              <div className='min-w-[80px] flex-1 truncate'>
                {row.error_label || row.error_class}
              </div>
              <div className='min-w-[130px] flex-[1.4] truncate px-1.5 font-mono'>
                {row.error_code || '—'}
              </div>
              <div className='min-w-[56px] flex-[0.5] truncate px-1.5 text-right font-mono'>
                {row.count}
              </div>
              <div className='flex min-w-[160px] flex-[2.5] items-center gap-1.5 overflow-hidden px-1.5 text-muted-foreground'>
                {row.last_vm_code ? (
                  onSelectVm && row.last_vm_id ? (
                    <button
                      type='button'
                      onClick={(event) => {
                        event.stopPropagation()
                        onSelectVm(row.last_vm_id!)
                      }}
                      title={`点击按槽位 ${row.last_vm_code} 筛选日志`}
                      className='shrink-0 cursor-pointer rounded border border-border/70 bg-muted/60 px-1 py-px font-mono text-[10.5px] leading-[1.4] text-foreground transition-colors hover:border-primary/50 hover:text-primary'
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
            </div>
          ))}
        </div>
      </div>
    </div>
  )
}

export function ErrorCollectionPanel({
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
}
