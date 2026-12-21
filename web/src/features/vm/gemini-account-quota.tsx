import { useState, type CSSProperties, type MouseEvent } from 'react'
import type { Vm } from '@/types/panel-vm'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import GeminiColor from '@lobehub/icons/es/Gemini/components/Color'
import { ChevronDown, Coins, FolderKanban, Sparkles } from 'lucide-react'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { isGeminiQuotaUnprobeable } from '@/lib/gemini-account-status'
import {
  formatGeminiCredits,
  remainingQuotaTone,
  summarizeGeminiQuotaFamilies,
  type GeminiQuotaFamilyKey,
  type GeminiQuotaFamilySummary,
  type RemainingTone,
} from '@/lib/gemini-quota-groups'
import { cn } from '@/lib/utils'
import { METRIC_ROW } from '@/features/vm/usage-windows'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'

const REMAIN_BAR_COLOR: Record<RemainingTone, string> = {
  ok: 'var(--status-ok-solid)',
  warn: 'var(--status-caution-solid)',
  bad: 'var(--status-bad-solid)',
  unknown: 'var(--track)',
}

/**
 * 与 vm2api 分诊面和 style-2 灰阶分层一致：
 * 健康态（>50%）退回中性前景色，避免满屏绿字噪声；仅在偏低/耗尽时上色加粗。
 */
function remainingTextClass(tone: RemainingTone, quiet = true): string {
  if (tone === 'bad') return 'font-bold text-[color:var(--status-bad)]'
  if (tone === 'warn') return 'font-semibold text-[color:var(--status-warn)]'
  if (tone === 'unknown') return 'font-normal text-[color:var(--text-tertiary)]'
  return quiet
    ? 'font-medium text-foreground'
    : 'font-semibold text-[color:var(--status-ok)]'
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

export function GeminiFamilyIcon({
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

/**
 * 剩余额度进度条：
 * - `default` 风格：复用 `track-recessed` 凹槽 + 同色相 42%→100% 方向渐变（与 `UsageMeter` 一致）；
 * - `ops` 风格：复用 `style-2` 4px 扁平圆角纯色条。
 */
function RemainingBar({
  pct,
  tone,
  theme = 'default',
  size = 'sm',
}: {
  pct: number | null
  tone: RemainingTone
  theme?: VmPageTheme
  size?: 'xs' | 'sm' | 'md'
}) {
  const isOps = theme === 'ops'
  const heightCls =
    size === 'xs'
      ? 'h-1'
      : size === 'md'
        ? isOps
          ? 'h-1.5'
          : 'h-[6px]'
        : isOps
          ? 'h-1'
          : 'h-[5px]'

  if (pct == null) {
    return (
      <span
        aria-hidden='true'
        className={cn(
          'relative block w-full overflow-hidden rounded-full',
          heightCls,
          isOps
            ? 'bg-[repeating-linear-gradient(135deg,var(--track)_0_3px,transparent_3px_6px)]'
            : 'track-recessed'
        )}
      />
    )
  }

  const solid = REMAIN_BAR_COLOR[tone]
  const width = pct > 0 ? Math.min(100, Math.max(2.5, pct)) : 0
  return (
    <span
      role='meter'
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(pct)}
      className={cn(
        'relative block w-full overflow-hidden rounded-full',
        heightCls,
        isOps ? 'bg-[color:var(--track)]' : 'track-recessed'
      )}
    >
      <i
        aria-hidden='true'
        className='absolute inset-y-0 left-0 rounded-full motion-safe:transition-[width] motion-safe:duration-300 motion-safe:ease-[cubic-bezier(0.16,1,0.3,1)]'
        style={
          isOps
            ? { width: `${width}%`, backgroundColor: solid }
            : {
                width: `${width}%`,
                backgroundImage: `linear-gradient(90deg, color-mix(in oklch, ${solid} 42%, transparent), ${solid})`,
              }
        }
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
  theme = 'default',
  className,
}: {
  vm: Vm
  compact?: boolean
  theme?: VmPageTheme
  className?: string
}) {
  const summary = formatGeminiCredits(vm.gemini?.account?.credits)
  if (!summary) return null
  const isOps = theme === 'ops'
  return (
    <span
      data-gemini-credits={summary.display}
      data-ui-style={theme}
      title={summary.tooltip}
      className={cn(
        'inline-flex shrink-0 items-center gap-0.5 font-mono leading-[1.45] font-semibold tabular-nums',
        isOps ? 'rounded-[3px]' : 'rounded-[4px]',
        compact ? 'px-1 text-[10px]' : 'px-1.5 py-0.5 text-[10.5px]',
        summary.empty
          ? 'bg-muted text-[color:var(--text-tertiary)]'
          : isOps
            ? 'border border-[color:var(--hairline)] bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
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

/** Google Project ID 芯片（与 SlotCodeBadge / style-2 .px 视觉一致）。 */
export function GeminiProjectChip({
  projectId,
  theme = 'default',
  className,
}: {
  projectId?: string | null
  theme?: VmPageTheme
  className?: string
}) {
  const trimmed = String(projectId || '').trim()
  if (!trimmed) return null
  const isOps = theme === 'ops'
  return (
    <span
      data-gemini-project-id={trimmed}
      data-ui-style={theme}
      title={`Project ID: ${trimmed}`}
      className={cn(
        'inline-flex max-w-full min-w-0 items-center gap-1 font-mono text-[10.5px] leading-[1.4] text-muted-foreground',
        isOps
          ? 'rounded-[3px] border border-[color:var(--hairline)] bg-muted/60 px-1.5 py-px'
          : 'rounded-[4px] border border-border/70 bg-muted/60 px-1.5 py-px',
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
  theme = 'default',
  className,
}: {
  vm: Vm
  now: number
  theme?: VmPageTheme
  className?: string
}) {
  const env = vm.gemini
  if (!env || env.auth_method !== 'oauth') return null
  const families = summarizeGeminiQuotaFamilies(env, now).filter(
    (f) => f.remainingPct != null
  )
  if (!families.length) return null
  const isOps = theme === 'ops'
  return (
    <span
      data-gemini-family-strip
      data-ui-style={theme}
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
        const usedPct =
          f.remainingPct == null
            ? 0
            : Math.min(100, Math.max(0, Math.round(100 - f.remainingPct)))
        const heatToneCls =
          tone === 'bad'
            ? 'vm-heat-q-bad'
            : tone === 'warn'
              ? 'vm-heat-q-warn'
              : ''
        return (
          <span
            key={f.key}
            title={tip}
            style={isOps ? ({ '--p': usedPct } as CSSProperties) : undefined}
            className={cn(
              isOps
                ? cn(
                    'vm-heat-q h-[20px] shrink-0 px-1.5 pb-[2px] text-[10.5px]',
                    heatToneCls
                  )
                : 'inline-flex items-center gap-1 rounded-[4px] bg-muted/55 px-1 py-px font-mono text-[10.5px] leading-[1.35] tabular-nums'
            )}
          >
            <GeminiFamilyIcon family={f.key} className='size-3' />
            <span
              className={
                isOps
                  ? 'font-bold text-foreground'
                  : remainingTextClass(tone, true)
              }
            >
              {fmtRemainingPct(f.remainingPct)}
            </span>
            {isOps ? (
              <span className='vm-heat-q-bar' aria-hidden='true'>
                <i />
              </span>
            ) : null}
          </span>
        )
      })}
    </span>
  )
}

/**
 * 方案 3（热力卡片矩阵）微卡第 3 行用的 Google/Gemini 模型族热力块。
 * 规则：热度底色随已消耗比例（100 - remainingPct）加深，文本展示直观剩余百分比与重置倒计时；
 * 未探测 / 未知快照走斜纹槽（诚实展示，绝不伪装成 0% 或 100%）。
 */
export function GeminiHeatQuotaRow({ vm, now }: { vm: Vm; now: number }) {
  const env = vm.gemini
  if (!env) return null

  if (env.auth_method === 'api_key') {
    const modelCount = env.models_discovered ? (env.models?.length ?? 0) : null
    return (
      <div
        data-gemini-heat-quota
        className='vm-heat-q vm-heat-q-na h-[22px] justify-between'
        title='API Key 按量计费，无订阅额度窗口'
      >
        <span className='font-sans text-[10px] font-medium text-muted-foreground'>
          API Key · 按量计费
        </span>
        <span className='text-[10.5px] text-[color:var(--text-tertiary)]'>
          {modelCount != null ? `${modelCount} 模型` : '无订阅窗口'}
        </span>
      </div>
    )
  }

  const families = summarizeGeminiQuotaFamilies(env, now)
  const knownFamilies = families.filter((f) => f.remainingPct != null)
  if (!knownFamilies.length) {
    if (isGeminiQuotaUnprobeable(env)) {
      return (
        <div
          data-gemini-heat-quota
          className='vm-heat-q vm-heat-q-na h-[22px] justify-between'
          title='该计划不支持前置额度探测，额度可用性按实际请求上游返回判定'
        >
          <span className='font-sans text-[10px] font-medium text-muted-foreground'>
            配额
          </span>
          <span className='font-sans text-[10.5px] text-[color:var(--text-tertiary)]'>
            按实际请求判定
          </span>
        </div>
      )
    }
    const state = env.quota_status?.state
    const label =
      state === 'exhausted'
        ? '额度已耗尽'
        : state === 'unknown'
          ? '配额未探测'
          : '等待配额同步'
    return (
      <div
        data-gemini-heat-quota
        className='vm-heat-q vm-heat-q-un h-[22px] justify-between'
        title='尚未同步到模型分项配额快照；点击卡片可展开详情或触发刷新'
      >
        <span className='font-sans text-[10px] font-semibold text-muted-foreground'>
          配额
        </span>
        <span className='font-sans text-[10.5px] text-muted-foreground'>
          — {label}
        </span>
      </div>
    )
  }

  const colsClass =
    knownFamilies.length === 1
      ? 'grid-cols-1'
      : knownFamilies.length === 2
        ? 'grid-cols-2'
        : knownFamilies.length === 3
          ? 'grid-cols-3'
          : 'grid-cols-2 sm:grid-cols-4'

  return (
    <div data-gemini-heat-quota className={cn('grid gap-1', colsClass)}>
      {knownFamilies.map((f) => {
        const pct = f.remainingPct ?? 0
        const usedPct = Math.min(100, Math.max(0, Math.round(100 - pct)))
        const tone = remainingQuotaTone(pct)
        const reset = fmtResetBrief(f.resetAt, now)
        const heatToneCls =
          tone === 'bad'
            ? 'vm-heat-q-bad'
            : tone === 'warn'
              ? 'vm-heat-q-warn'
              : ''
        const tip = [
          `${f.label} 剩余 ${fmtRemainingPct(pct)}（已用 ${usedPct}%）`,
          f.totalModels > 0
            ? `可用 ${f.availableModels}/${f.totalModels}`
            : null,
          reset ? `重置 ${reset}` : null,
        ]
          .filter(Boolean)
          .join(' · ')
        return (
          <div
            key={f.key}
            title={tip}
            data-gemini-heat-family={f.key}
            style={{ '--p': usedPct } as CSSProperties}
            className={cn('vm-heat-q h-[22px]', heatToneCls)}
          >
            <GeminiFamilyIcon family={f.key} className='size-3 shrink-0' />
            <span className='truncate font-sans text-[9.5px] font-semibold text-foreground/85'>
              {f.label}
            </span>
            <span className='shrink-0 font-bold text-foreground'>
              {fmtRemainingPct(pct)}
            </span>
            {reset ? (
              <span className='ml-auto min-w-0 truncate text-[10px] font-medium text-foreground/80'>
                {reset}
              </span>
            ) : null}
            <span className='vm-heat-q-bar' aria-hidden='true'>
              <i />
            </span>
          </div>
        )
      })}
    </div>
  )
}

function FamilySummaryRow({
  family,
  now,
  theme,
}: {
  family: GeminiQuotaFamilySummary
  now: number
  theme: VmPageTheme
}) {
  const tone = remainingQuotaTone(family.remainingPct)
  const pctText = fmtRemainingPct(family.remainingPct)
  const reset = fmtResetBrief(family.resetAt, now)
  const resetClock = family.resetAt ? fmtResetClock(family.resetAt) : null
  const tip = [
    `${family.label} 剩余 ${pctText}`,
    family.totalModels > 0
      ? `可用 ${family.availableModels}/${family.totalModels} 模型`
      : null,
    resetClock ? `重置时间 ${resetClock}` : reset ? `重置 ${reset}` : null,
  ]
    .filter(Boolean)
    .join(' · ')

  return (
    <div
      data-gemini-family-row={family.key}
      title={tip}
      className='grid gap-0.5'
    >
      <div
        className={cn(
          'grid grid-cols-[14px_3.25rem_minmax(2.5rem,1fr)_2.5rem_minmax(2.75rem,auto)] items-center gap-x-1.5',
          METRIC_ROW
        )}
      >
        <GeminiFamilyIcon family={family.key} className='size-3.5' />
        <span className='truncate text-xs font-medium text-muted-foreground'>
          {family.label}
        </span>
        <RemainingBar pct={family.remainingPct} tone={tone} theme={theme} />
        <span
          className={cn(
            'text-right font-mono text-xs tabular-nums',
            remainingTextClass(tone, true)
          )}
        >
          {pctText}
        </span>
        <span
          className={cn(
            'truncate text-right font-mono text-[11px] tabular-nums',
            tone === 'bad'
              ? 'font-medium text-[color:var(--status-bad)]'
              : 'text-muted-foreground'
          )}
          title={resetClock ? `重置于 ${resetClock}` : undefined}
        >
          {reset || ''}
        </span>
      </div>
      {family.exhaustedModels > 0 && family.totalModels > 0 ? (
        <span className='pl-[1.25rem] font-mono text-[10px] leading-tight text-[color:var(--status-warn)] tabular-nums'>
          {family.exhaustedModels}/{family.totalModels} 模型已耗尽
        </span>
      ) : null}
    </div>
  )
}

/**
 * 网格 M/L 卡片内嵌的 Google 模型系列余量面板：
 * - 复用 `UsageWindows` 的 `METRIC_ROW` 行高与对齐网格，同时原生适配 `default` 与 `ops` 两种主题；
 * - 按 Claude / Gemini / Banana（+ 其他）展示剩余进度条、剩余%与重置倒计时，点击可就地展开逐模型明细。
 */
export function GeminiInlineQuotaPanel({
  vm,
  now,
  theme = 'default',
  className,
}: {
  vm: Vm
  now: number
  theme?: VmPageTheme
  className?: string
}) {
  const [expanded, setExpanded] = useState(false)
  const env = vm.gemini
  if (!env || env.auth_method !== 'oauth') return null
  const families = summarizeGeminiQuotaFamilies(env, now)
  if (!families.length) return null

  const allModels = families.flatMap((f) =>
    f.models.map((m) => ({ family: f.key, model: m }))
  )
  const canExpand = allModels.length > 0
  const isOps = theme === 'ops'

  const onToggle = (e: MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation()
    if (canExpand) setExpanded((v) => !v)
  }

  return (
    <div
      data-gemini-inline-quota
      data-ui-style={theme}
      className={cn(
        'overflow-hidden',
        isOps
          ? 'rounded-[6px] border border-[color:var(--hairline)] bg-[color:var(--ops-drawer-bg)]'
          : 'rounded-[8px] bg-card/75 shadow-[inset_0_0_0_1px_var(--hairline)]',
        className
      )}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <button
        type='button'
        aria-expanded={canExpand ? expanded : undefined}
        disabled={!canExpand}
        onClick={onToggle}
        className={cn(
          'flex w-full items-center gap-1.5 px-2 py-1.5 text-left transition-colors',
          canExpand &&
            (isOps
              ? 'cursor-pointer hover:bg-[color:var(--ops-row-hover)]'
              : 'cursor-pointer hover:bg-muted/50')
        )}
      >
        <div className='grid min-w-0 flex-1 gap-1'>
          {families.map((family) => (
            <FamilySummaryRow
              key={family.key}
              family={family}
              now={now}
              theme={theme}
            />
          ))}
        </div>
        {canExpand ? (
          <ChevronDown
            className={cn(
              'size-3.5 shrink-0 text-[color:var(--text-tertiary)] transition-transform duration-150 motion-reduce:transition-none',
              expanded && 'rotate-180'
            )}
            aria-hidden
          />
        ) : null}
      </button>
      {expanded && canExpand ? (
        <div
          data-gemini-inline-quota-detail
          className={cn(
            'max-h-44 space-y-1 overflow-y-auto px-2 py-1.5',
            isOps
              ? 'border-t border-[color:var(--hairline)] bg-card/80'
              : 'hairline-t bg-muted/35'
          )}
        >
          {allModels.map(({ family, model }) => {
            const tone = remainingQuotaTone(model.remainingPct)
            const reset = fmtResetBrief(model.resetAt, now)
            return (
              <div
                key={`${family}:${model.id}`}
                title={`${model.id}${reset ? ` · 重置 ${reset}` : ''}`}
                className='grid grid-cols-[12px_minmax(0,1fr)_44px_2.5rem] items-center gap-x-1.5 py-0.5 text-[11px]'
              >
                <GeminiFamilyIcon family={family} className='size-3' />
                <span className='truncate font-mono text-muted-foreground'>
                  {model.shortName}
                </span>
                <RemainingBar
                  pct={model.remainingPct}
                  tone={tone}
                  theme={theme}
                  size='xs'
                />
                <span
                  className={cn(
                    'text-right font-mono tabular-nums',
                    remainingTextClass(tone, true)
                  )}
                >
                  {fmtRemainingPct(model.remainingPct)}
                </span>
              </div>
            )
          })}
        </div>
      ) : null}
    </div>
  )
}

/**
 * 列表行展开区（VmRowDetail）里的 Google 模型系列余量明细块，适配 default 与 ops 两套 UI 风格。
 */
export function GeminiRowDetailQuota({
  vm,
  now,
  theme = 'default',
}: {
  vm: Vm
  now: number
  theme?: VmPageTheme
}) {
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
  const isOps = theme === 'ops'

  return (
    <div
      data-gemini-row-quota
      data-ui-style={theme}
      className={cn(
        'mt-2.5 space-y-2 pt-2.5',
        isOps ? 'border-t border-[color:var(--hairline)]' : 'hairline-t'
      )}
    >
      <div className='flex flex-wrap items-center justify-between gap-2 text-[11px]'>
        <span className='font-medium text-muted-foreground'>
          模型系列余量（剩余比例）
        </span>
        <div className='flex items-center gap-1.5'>
          {env.account?.project_id ? (
            <GeminiProjectChip
              projectId={env.account.project_id}
              theme={theme}
            />
          ) : null}
          <GeminiCreditsBadge vm={vm} compact theme={theme} />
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
                className={cn(
                  'px-2.5 py-1.5',
                  isOps
                    ? 'rounded-[6px] border border-[color:var(--hairline)] bg-[color:var(--ops-drawer-bg)]'
                    : 'rounded-lg bg-muted/35 shadow-[inset_0_0_0_1px_var(--hairline)]'
                )}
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
                    <b className={remainingTextClass(tone, true)}>
                      {fmtRemainingPct(family.remainingPct)}
                    </b>
                  </span>
                </div>
                <div className='mt-1.5'>
                  <RemainingBar
                    pct={family.remainingPct}
                    tone={tone}
                    theme={theme}
                    size='md'
                  />
                </div>
                {family.models.length > 0 ? (
                  <div className='mt-1.5 flex flex-wrap gap-1'>
                    {family.models.map((m) => {
                      const mtone = remainingQuotaTone(m.remainingPct)
                      return (
                        <span
                          key={m.id}
                          title={`${m.id} · 剩余 ${fmtRemainingPct(m.remainingPct)}${m.resetAt ? ` · 重置 ${fmtResetClock(m.resetAt) || m.resetAt}` : ''}`}
                          className={cn(
                            'inline-flex items-center gap-1 bg-card px-1.5 py-0.5 font-mono text-[10px] tabular-nums',
                            isOps
                              ? 'rounded-[3px] border border-[color:var(--hairline)]'
                              : 'rounded-[5px] shadow-[inset_0_0_0_1px_var(--hairline)]'
                          )}
                        >
                          <span className='max-w-[140px] truncate text-muted-foreground'>
                            {m.shortName}
                          </span>
                          <span className={remainingTextClass(mtone, true)}>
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
