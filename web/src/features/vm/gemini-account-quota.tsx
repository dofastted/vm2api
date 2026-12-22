import type { Vm } from '@/types/panel-vm'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import GeminiColor from '@lobehub/icons/es/Gemini/components/Color'
import { Coins, FolderKanban, Sparkles } from 'lucide-react'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import {
  formatGeminiCredits,
  remainingQuotaTone,
  summarizeGeminiQuotaFamilies,
  type GeminiQuotaFamilyKey,
  type RemainingTone,
} from '@/lib/gemini-quota-groups'
import { cn } from '@/lib/utils'

const REMAIN_BAR_COLOR: Record<RemainingTone, string> = {
  ok: 'var(--status-ok-solid)',
  warn: 'var(--status-caution-solid)',
  bad: 'var(--status-bad-solid)',
  unknown: 'var(--track)',
}

/**
 * 灰阶分层：
 * 健康态（>50%）退回中性前景色，避免满屏绿字噪声；仅在偏低/耗尽时上色加粗。
 */
function remainingTextClass(tone: RemainingTone): string {
  if (tone === 'bad') return 'font-bold text-[color:var(--status-bad)]'
  if (tone === 'warn') return 'font-semibold text-[color:var(--status-warn)]'
  if (tone === 'unknown') return 'font-normal text-[color:var(--text-tertiary)]'
  return 'font-medium text-foreground'
}

function BananaIcon({ className }: { className?: string }) {
  return (
    <svg
      viewBox='0 0 36 36'
      className={cn('size-3.5 shrink-0', className)}
      aria-hidden='true'
    >
      <path
        fill='#FFE8B6'
        d='M28 2c2.684-1.342 5 4 3 13-1.106 4.977-5 9-9 12s-11-1-7-5 8-7 10-13c1.304-3.912 1-6 3-7z'
      />
      <path fill='#FFD983' d='M31 8c0 3-1 9-4 13s-7 5-4 1 5-7 6-11 2-7 2-3z' />
      <path
        fill='#FFCC4D'
        d='M22 20c-.296.592 1.167-3.833-3-6-1.984-1.032-10 1-4 1 3 0 4 2 2 4-.291.292-.489.603-.622.912-.417.346-.873.709-1.378 1.088-2.263 1.697-5.84 4.227-10 7-3 2-4 3-4 4 0 3 9 3 14 1s10-7 10-7l4-4c-3-4-7-2-7-2z'
      />
      <path
        fill='#A6D388'
        d='M26 35h-4c-2 0-3 1-4 1s-2-2 0-2 4 0 5-1 5 2 3 2z'
      />
    </svg>
  )
}

function GeminiFamilyIcon({
  family,
  className,
}: {
  family: GeminiQuotaFamilyKey
  className?: string
}) {
  if (family === 'claude') {
    return (
      <ClaudeColor className={cn('size-3.5 shrink-0', className)} aria-hidden />
    )
  }
  if (family === 'gemini') {
    return (
      <GeminiColor className={cn('size-3.5 shrink-0', className)} aria-hidden />
    )
  }
  if (family === 'banana') {
    return <BananaIcon className={className} />
  }
  return (
    <Sparkles
      className={cn('size-3.5 shrink-0 text-muted-foreground', className)}
      aria-hidden
    />
  )
}

function fmtRemainingPct(pct: number | null): string {
  if (pct == null || !Number.isFinite(pct)) return '—'
  if (pct === 0 || pct === 100 || Math.abs(pct - Math.round(pct)) < 0.05) {
    return `${Math.round(pct)}%`
  }
  return `${pct.toFixed(1)}%`
}

function fmtResetBrief(resetAt: string | null, now: number): string {
  if (!resetAt) return ''
  return resetCountdown(resetAt, now) || fmtResetClock(resetAt) || ''
}

/** 剩余额度进度条：没有读数时只画空槽，不冒充 0%。 */
function RemainingBar({
  pct,
  tone,
}: {
  pct: number | null
  tone: RemainingTone
}) {
  const track =
    'track-recessed relative block h-[6px] w-full overflow-hidden rounded-full'
  if (pct == null) return <span aria-hidden='true' className={track} />

  const solid = REMAIN_BAR_COLOR[tone]
  const width = pct > 0 ? Math.min(100, Math.max(2.5, pct)) : 0
  return (
    <span
      role='meter'
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(pct)}
      className={track}
    >
      <i
        aria-hidden='true'
        className='absolute inset-y-0 left-0 rounded-full motion-safe:transition-[width] motion-safe:duration-300 motion-safe:ease-[cubic-bezier(0.16,1,0.3,1)]'
        style={{
          width: `${width}%`,
          backgroundImage: `linear-gradient(90deg, color-mix(in oklch, ${solid} 42%, transparent), ${solid})`,
        }}
      >
        {tone === 'bad' && pct <= 0 ? (
          <span className='absolute inset-0 meter-capped' aria-hidden='true' />
        ) : null}
      </i>
    </span>
  )
}

/** AI Credits 余额徽标（走主题 OKLCH 语义 token，绝不伪造 0）。 */
export function GeminiCreditsBadge({
  vm,
  compact = false,
  className,
}: {
  vm: Vm
  compact?: boolean
  className?: string
}) {
  const summary = formatGeminiCredits(vm.gemini?.account?.credits)
  if (!summary) return null
  return (
    <span
      data-gemini-credits={summary.display}
      title={summary.tooltip}
      className={cn(
        'inline-flex shrink-0 items-center gap-0.5 rounded-[4px] font-mono leading-[1.45] font-semibold tabular-nums',
        compact ? 'px-1 text-[10px]' : 'px-1.5 py-0.5 text-[10.5px]',
        summary.empty
          ? 'bg-muted text-[color:var(--text-tertiary)]'
          : 'bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]',
        className
      )}
    >
      <Coins
        className={cn(compact ? 'size-2.5' : 'size-3', 'shrink-0')}
        aria-hidden
      />
      <span>{summary.display}</span>
    </span>
  )
}

/** Google Project ID 芯片（与 SlotCodeBadge 视觉一致）。 */
function GeminiProjectChip({
  projectId,
  className,
}: {
  projectId?: string | null
  className?: string
}) {
  const trimmed = String(projectId || '').trim()
  if (!trimmed) return null
  return (
    <span
      data-gemini-project-id={trimmed}
      title={`Project ID: ${trimmed}`}
      className={cn(
        'inline-flex max-w-full min-w-0 items-center gap-1 rounded-[4px] border border-border/70 bg-muted/60 px-1.5 py-px font-mono text-[10.5px] leading-[1.4] text-muted-foreground',
        className
      )}
    >
      <FolderKanban className='size-3 shrink-0 opacity-70' aria-hidden />
      <span className='truncate'>{trimmed}</span>
    </span>
  )
}

/**
 * 列表单元格 / 小卡用的超紧凑模型系列余量条（Claude / Gemini / Banana）。
 * 遵循灰阶分层：正常余量用平静文字 + 细指示点/条，仅偏低/耗尽高亮。
 */
export function GeminiFamilyMiniStrip({
  vm,
  now,
  className,
}: {
  vm: Vm
  now: number
  className?: string
}) {
  const env = vm.gemini
  if (!env || env.auth_method !== 'oauth') return null
  const families = summarizeGeminiQuotaFamilies(env, now).filter(
    (f) => f.remainingPct != null
  )
  if (!families.length) return null
  return (
    <span
      data-gemini-family-strip
      className={cn('inline-flex shrink-0 items-center gap-1', className)}
    >
      {families.map((f) => {
        const tone = remainingQuotaTone(f.remainingPct)
        const reset = fmtResetBrief(f.resetAt, now)
        const tip = [
          `${f.label} 剩余 ${fmtRemainingPct(f.remainingPct)}`,
          f.totalModels > 0
            ? `可用 ${f.availableModels}/${f.totalModels}`
            : null,
          reset ? `重置 ${reset}` : null,
        ]
          .filter(Boolean)
          .join(' · ')
        return (
          <span
            key={f.key}
            title={tip}
            className='inline-flex items-center gap-1 rounded-[4px] bg-muted/55 px-1 py-px font-mono text-[10.5px] leading-[1.35] tabular-nums'
          >
            <GeminiFamilyIcon family={f.key} className='size-3' />
            <span className={remainingTextClass(tone)}>
              {fmtRemainingPct(f.remainingPct)}
            </span>
          </span>
        )
      })}
    </span>
  )
}

/** 抽屉里的 Google 模型系列余量明细。 */
export function GeminiRowDetailQuota({ vm, now }: { vm: Vm; now: number }) {
  const env = vm.gemini
  if (!env || env.auth_method !== 'oauth') return null
  if (env.quota_status?.snapshot_state === 'stale') {
    return (
      <p className='hairline-t mt-2.5 pt-2.5 text-xs text-muted-foreground'>
        额度快照已过期，待刷新
      </p>
    )
  }
  const families = summarizeGeminiQuotaFamilies(env, now)
  const credits = formatGeminiCredits(env.account?.credits)
  if (!families.length && !credits) return null

  return (
    <div data-gemini-row-quota className='hairline-t mt-2.5 space-y-2 pt-2.5'>
      <div className='flex flex-wrap items-center justify-between gap-2 text-[11px]'>
        <span className='font-medium text-muted-foreground'>
          模型系列余量（剩余比例）
        </span>
        <div className='flex items-center gap-1.5'>
          {env.account?.project_id ? (
            <GeminiProjectChip projectId={env.account.project_id} />
          ) : null}
          <GeminiCreditsBadge vm={vm} compact />
        </div>
      </div>
      {families.length > 0 ? (
        <div className='grid gap-1.5'>
          {families.map((family) => {
            const tone = remainingQuotaTone(family.remainingPct)
            const reset = fmtResetBrief(family.resetAt, now)
            return (
              <div
                key={family.key}
                className='rounded-lg bg-muted/35 px-2.5 py-1.5 shadow-[inset_0_0_0_1px_var(--hairline)]'
              >
                <div className='flex items-center justify-between gap-2 text-[11px]'>
                  <span className='inline-flex items-center gap-1.5 font-medium text-foreground'>
                    <GeminiFamilyIcon
                      family={family.key}
                      className='size-3.5'
                    />
                    <span>{family.label}</span>
                    {family.totalModels > 0 ? (
                      <span className='font-mono text-[10.5px] font-normal text-muted-foreground tabular-nums'>
                        {family.availableModels}/{family.totalModels}
                      </span>
                    ) : null}
                  </span>
                  <span className='inline-flex items-center gap-2 font-mono tabular-nums'>
                    {reset ? (
                      <span className='text-[10.5px] text-muted-foreground'>
                        重置 {reset}
                      </span>
                    ) : null}
                    <b className={remainingTextClass(tone)}>
                      {fmtRemainingPct(family.remainingPct)}
                    </b>
                  </span>
                </div>
                <div className='mt-1.5'>
                  <RemainingBar pct={family.remainingPct} tone={tone} />
                </div>
                {family.models.length > 0 ? (
                  <div className='mt-1.5 flex flex-wrap gap-1'>
                    {family.models.map((m) => {
                      const mtone = remainingQuotaTone(m.remainingPct)
                      return (
                        <span
                          key={m.id}
                          title={`${m.id} · 剩余 ${fmtRemainingPct(m.remainingPct)}${m.resetAt ? ` · 重置 ${fmtResetClock(m.resetAt) || m.resetAt}` : ''}`}
                          className='inline-flex items-center gap-1 rounded-[5px] bg-card px-1.5 py-0.5 font-mono text-[10px] tabular-nums shadow-[inset_0_0_0_1px_var(--hairline)]'
                        >
                          <span className='max-w-[140px] truncate text-muted-foreground'>
                            {m.shortName}
                          </span>
                          <span className={remainingTextClass(mtone)}>
                            {fmtRemainingPct(m.remainingPct)}
                          </span>
                        </span>
                      )
                    })}
                  </div>
                ) : null}
              </div>
            )
          })}
        </div>
      ) : null}
    </div>
  )
}
