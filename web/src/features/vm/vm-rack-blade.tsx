import { memo, type CSSProperties, type ReactNode } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { Download, LifeBuoy, Link2, RefreshCw } from 'lucide-react'
import { fmtAgo, fmtNum, fmtUsd } from '@/lib/format'
import {
  geminiAccountStatus,
  geminiBusinessEvidenceValid,
  geminiEligibilityNotice,
  geminiEvidenceDetail,
  geminiInferenceErrorAction,
  geminiInferenceErrorLabel,
  geminiQuotaLabel,
} from '@/lib/gemini-account-status'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  claudeTier,
  credentialStatus,
  isRestrictedSchedule,
  poolStatus,
  restrictionBadgeText,
  restrictionCopy,
  seatTitle,
  vmFailedAt,
  vmManuallyOff,
} from '@/lib/vm-status'
import { vmTotalCost, vmTotalTokens } from '@/lib/vm-usage'
import { Checkbox } from '@/components/ui/checkbox'
import { StatusMark } from '@/components/status-mark'
import { GeminiMockBadge, SupplierBadge } from '@/features/afo/supplier-badge'
import { meQueryOptions } from '@/features/auth/queries'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import {
  GeminiInlineQuotaPanel,
  GeminiProjectChip,
} from '@/features/vm/gemini-account-quota'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import { CodexQuotaRetry } from '@/features/vm/openai-quota-actions'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import {
  VmCostLedger,
  VmQuotaActions,
  VmUsageWindows,
} from '@/features/vm/usage-windows'
import { VmAccountIdentity } from '@/features/vm/vm-account-identity'
import { VmActionMenu } from '@/features/vm/vm-action-menu'
import {
  isReadOnlyActions,
  useVmActions,
} from '@/features/vm/vm-actions-context'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  bladeState,
  rackCapacity,
  type BladeState,
} from '@/features/vm/vm-rack-model'

export type RackSize = 's' | 'm' | 'l'

const TIER_VARS: Record<string, CSSProperties> = {
  pro: {
    '--tc': 'var(--tier-pro-solid)',
    '--tf': 'var(--tier-pro-fg)',
  } as CSSProperties,
  max: {
    '--tc': 'var(--tier-max-solid)',
    '--tf': 'var(--tier-max-fg)',
  } as CSSProperties,
  codex: {
    '--tc': 'var(--tier-codex-solid)',
    '--tf': 'var(--tier-codex-fg)',
  } as CSSProperties,
  gemini: {
    '--tc': 'var(--tier-gemini-solid)',
    '--tf': 'var(--tier-gemini-fg)',
  } as CSSProperties,
}

/** 不可调度里需要换票的原因（其余走「恢复服务」）。 */
const CREDENTIAL_DEATH =
  /^(oauth_|no_credential$|credential_|organization_disabled$|account_missing$|account_disabled$)/

/** 等级只占左沿一截色标与徽标，不再整卡染色——机架是一块底，等级是标签。 */
export function tierStyle(vm: Vm): CSSProperties | undefined {
  const skin = tierVisual(vm)
  return TIER_VARS[skin.accent ?? skin.key]
}

export function TierBadge({ vm, className }: { vm: Vm; className?: string }) {
  const skin = tierVisual(vm)
  if (skin.key === 'none') return null
  return (
    <span
      className={cn(
        'inline-flex h-[18px] shrink-0 items-center rounded-[5px] px-1.5 text-[10px] leading-none font-bold tracking-[0.04em] uppercase',
        skin.badge,
        className
      )}
    >
      {claudeTier(vm).label}
    </span>
  )
}

export const BLADE_STATE_CLASS: Record<BladeState, string> = {
  live: 'bg-muted/50',
  unprobed: 'bg-muted/50',
  dead: 'bg-[color:color-mix(in_oklch,var(--status-bad-bg)_35%,var(--card))]',
  vacant: 'bg-transparent shadow-[inset_0_0_0_1px_var(--border)]',
}

export function CardOverlayTrigger({
  vmId,
  selected,
  selectable,
  onClick,
}: {
  vmId: string
  selected?: boolean
  selectable?: boolean
  onClick: (shiftKey: boolean) => void
}) {
  return (
    <button
      type='button'
      aria-label={
        selectable
          ? `${selected ? '取消勾选' : '勾选'} ${vmId}`
          : `查看 ${vmId} 详情`
      }
      aria-pressed={selectable ? selected : undefined}
      onClick={(e) => onClick(e.shiftKey)}
      className='absolute inset-0 z-0 cursor-pointer rounded-[inherit] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring'
    />
  )
}

/** 底栏右侧：调度开关 + 扩展菜单。点击不冒泡到卡片。 */
export function BladeControls({
  vm,
  className,
}: {
  vm: Vm
  className?: string
}) {
  const actions = useVmActions()
  return (
    <div
      className={cn(
        'relative z-[1] ms-auto flex shrink-0 items-center gap-0.5 pointer-coarse:gap-1.5',
        className
      )}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <SchedulableSwitch
        {...vmSchedulableProps(vm)}
        readOnly={isReadOnlyActions(actions)}
      />
      <VmActionMenu vm={vm} />
    </div>
  )
}

/**
 * Gemini 槽位状态。表格行（`inline`）只占一行，与普通槽的调度列等高；
 * 卡片里固定两行：总状态 + 模型/授权，最近推理或唯一一条警示。
 * 完整证据放在悬停提示里，不再逐条铺开。
 */
export function GeminiSlotStatus({
  vm,
  inline = false,
}: {
  vm: Vm
  inline?: boolean
}) {
  const environment = vm.gemini
  if (!environment) return null
  const status = geminiAccountStatus(environment, vm.unschedulable_text)
  const { authorization, blocker, inference, lastInference, modelsLabel } =
    status
  const notice = geminiEligibilityNotice(environment.account, lastInference)
  const failed =
    lastInference?.state === 'failed'
      ? geminiInferenceErrorLabel(
          lastInference.error_code,
          lastInference.upstream_reason
        )
      : null
  const failureAction =
    lastInference?.state === 'failed'
      ? geminiInferenceErrorAction(
          lastInference.error_code,
          lastInference.upstream_reason
        )
      : null
  const business = geminiBusinessEvidenceValid(environment)
    ? environment.last_business_success
    : null
  const at =
    business?.finished_at ??
    lastInference?.finished_at ??
    lastInference?.started_at
  const age = at ? fmtAgo(at) || at : ''
  const run = business
    ? ['业务', business.model, age].filter(Boolean).join(' · ')
    : lastInference
      ? [lastInference.model, age].filter(Boolean).join(' · ')
      : null
  // 只露出一条警示：阻断型资格提示优先，其次最近一次失败原因；参考性核验链接不覆盖正常状态。
  const blockingNotice = notice && !notice.advisory ? notice : null
  const warn = blockingNotice?.label ?? failed
  const aside = blocker ? authorization.text : modelsLabel
  const title = [
    status.tone.text,
    authorization.text,
    status.accountCheck,
    modelsLabel,
    blocker ??
      (environment.auth_state === 'authorized' ? '候选条件已满足' : null),
    environment.schedulable === false ? '已手动关闭调度' : null,
    environment.restriction?.text
      ? `当前受限：${environment.restriction.text}`
      : null,
    notice ? `${notice.label}：${notice.action}` : null,
    [inference.text, run, failed].filter(Boolean).join(' · '),
    failureAction,
    geminiEvidenceDetail(environment),
    geminiQuotaLabel(environment),
    environment.quota_status?.exhausted_models.join('、'),
    environment.quota_status?.checked_at
      ? `额度更新时间：${environment.quota_status.checked_at}`
      : null,
    environment.quota_status?.reset_at
      ? `最早已知额度恢复时间：${environment.quota_status.reset_at}`
      : null,
    '授权状态、模型列表与真实对话属于不同阶段校验；配额按账号已启用模型汇总，API Key 速率限制另计',
    '5H / 7D 优先展示 Google 官方共享配额窗口已用比例，缺失时按模型配额推算',
  ]
    .filter(Boolean)
    .join('\n')
  const note = (text: string, className?: string) => (
    <span
      className={cn(
        'min-w-0 truncate',
        warn && text === warn && 'text-[color:var(--status-caution)]',
        className
      )}
    >
      {text}
    </span>
  )
  if (inline) {
    return (
      <span
        className='flex min-w-0 items-center gap-[7px] text-[11.5px] text-muted-foreground'
        title={title}
      >
        <StatusMark tone={status.tone} className='font-semibold' />
        {note(warn ?? geminiQuotaLabel(environment) ?? run ?? aside)}
      </span>
    )
  }
  return (
    <span
      className='grid min-w-0 gap-1 text-xs text-muted-foreground'
      title={title}
    >
      {/* 放不下时整段换到被裁掉的第二行，窄卡只留状态，不截成半个字。 */}
      <span className='flex h-[22px] min-w-0 flex-wrap items-center gap-x-2 overflow-hidden'>
        <StatusMark variant='pill' tone={status.tone} />
        {note(aside, 'shrink-0')}
      </span>
      {note(warn ?? geminiQuotaLabel(environment) ?? run ?? inference.text)}
    </span>
  )
}

/** Claude 展示会话占位，GPT 和 Gemini 展示在途请求与并发上限。 */
export function VmSeats({
  vm,
  compact = false,
}: {
  vm: Vm
  compact?: boolean
}) {
  const capacity = rackCapacity(vm)
  if (!capacity) return null
  const { kind, used, max } = capacity
  if (used == null)
    return <span title='控制面在途请求数未知'>在途 —/{max}</span>
  const queued = Number(vm.queue_depth) || 0
  const codexSessionActive =
    Number(vm.sessions?.active ?? vm.session_active ?? 0) || 0
  const codexSessionMax =
    Number(vm.sessions?.max ?? vm.session_max ?? vm.max_sessions ?? 0) || 0
  const share = (n: number) => (max > 0 ? Math.min(100, (n / max) * 100) : 0)
  const active = share(used)
  return (
    <span
      className={cn(
        'inline-flex min-w-0 items-center overflow-hidden whitespace-nowrap',
        compact ? 'gap-1' : 'gap-1.5'
      )}
      title={
        kind === 'codex'
          ? `GPT 在途请求 ${used}/${max}（并发上限） · 会话占用 ${codexSessionActive}/${codexSessionMax > 0 ? codexSessionMax : '不限'}${queued ? ` · 排队 ${queued}` : ''}`
          : queued
            ? `${seatTitle(vm)}；排队 ${queued} = 粘住本机、等本机会话占位释放的请求数`
            : seatTitle(vm)
      }
    >
      {compact ? null : <span>{kind === 'claude' ? '会话占位' : '在途'}</span>}
      <span
        aria-hidden='true'
        className={cn(
          'relative h-1.5 shrink-0 overflow-hidden rounded-full track-recessed',
          compact ? (kind === 'codex' ? 'w-5' : 'w-7') : 'w-12'
        )}
      >
        <i
          className='absolute inset-y-0 left-0 bg-primary motion-safe:transition-[width] motion-safe:duration-300'
          style={{ width: `${active}%` }}
        />
      </span>
      <span className='shrink-0 tabular-nums'>
        <b
          className={cn(
            'font-semibold',
            max > 0 && used >= max
              ? 'text-[color:var(--status-caution)]'
              : 'text-foreground'
          )}
        >
          {used}
        </b>
        /{max}
      </span>
      {kind === 'codex' ? (
        <span
          className={cn(
            'min-w-0 truncate tabular-nums',
            codexSessionMax > 0 &&
              codexSessionActive >= codexSessionMax &&
              'text-[color:var(--status-caution)]'
          )}
        >
          会话 {codexSessionActive}/
          {codexSessionMax > 0 ? codexSessionMax : compact ? '∞' : '不限'}
        </span>
      ) : null}
      {queued ? (
        <span className='shrink-0 font-medium text-[color:var(--status-warn)] tabular-nums'>
          {compact ? `+${queued}` : `排队 ${queued}`}
        </span>
      ) : null}
    </span>
  )
}

function Callout({
  tone,
  title,
  children,
  action,
}: {
  tone: 'bad' | 'caution' | 'none'
  title: ReactNode
  children?: ReactNode
  action: ReactNode
}) {
  return (
    <div
      className={cn(
        'grid min-w-0 content-center gap-1.5 rounded-lg px-3.5 py-3 text-[12.5px]',
        tone === 'bad' &&
          'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
        tone === 'caution' &&
          'bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]',
        tone === 'none' &&
          'border border-dashed border-border text-muted-foreground'
      )}
    >
      <b className='font-semibold'>{title}</b>
      {children}
      <div
        className='relative z-[1]'
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
      >
        {action}
      </div>
    </div>
  )
}

function CalloutAction({
  icon,
  children,
  onClick,
}: {
  icon: ReactNode
  children: ReactNode
  onClick: React.MouseEventHandler<HTMLButtonElement>
}) {
  return (
    <button
      type='button'
      onClick={onClick}
      className='relative inline-flex h-[26px] items-center gap-1.5 rounded-md border border-current px-2.5 text-xs transition-colors hover:bg-[color:color-mix(in_oklch,currentColor_12%,transparent)] pointer-coarse:h-9 pointer-coarse:px-3 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 [&_svg]:size-3'
    >
      {icon}
      {children}
    </button>
  )
}

function lifeLine(vm: Vm, accounts?: UsageAccountRow[]) {
  const cost = vmTotalCost(vm, accounts)
  const tokens = vmTotalTokens(vm, accounts)
  if (!cost && !tokens) return null
  return (
    <span className='font-mono text-[11.5px] text-muted-foreground tabular-nums'>
      总计 {fmtUsd(cost, 2)} · {fmtNum(tokens)} tok
    </span>
  )
}

export function BladeCallout({
  vm,
  accounts,
  state,
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  state: BladeState
}) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const canCred = perms.credential
  // 只读客户：Gemini 卡片只看状态，不出现「重新授权 / 去授权 / 刷新并探测」。
  const readOnly = isReadOnlyActions(actions)
  if (vm.gemini) {
    const env = vm.gemini
    const status = geminiAccountStatus(env, vm.unschedulable_text)
    if (state === 'dead') {
      const title = status.blocker || status.authorization.text
      const needsReauth =
        env.auth_state === 'reauth_required' &&
        env.auth_method !== 'api_key' &&
        canCred
      const needsModels =
        env.auth_state === 'authorized' &&
        (env.models_discovered !== true || !env.models.length)
      return (
        <Callout
          tone='bad'
          title={title}
          action={
            readOnly ? null : (
              <CalloutAction
                icon={needsModels ? <Download /> : <Link2 />}
                onClick={(event) =>
                  needsReauth
                    ? actions.openReauth(vm, event.currentTarget)
                    : actions.openDetail(vm)
                }
              >
                {env.auth_state === 'reauth_required'
                  ? '重新授权'
                  : needsModels
                    ? '去拉取模型'
                    : '管理环境'}
              </CalloutAction>
            )
          }
        >
          {status.authorization.text !== title ? (
            <span className='truncate font-mono text-[11.5px] opacity-90'>
              {status.authorization.text}
            </span>
          ) : null}
          {vm.auto_stop?.state === 'pending' ||
          vm.auto_stop?.state === 'completed' ? (
            <AutoStopBadge
              vmId={vm.id}
              isGemini
              autoStop={vm.auto_stop}
              canCancel={Boolean(perms.power || perms.admin)}
              compact
            />
          ) : null}
          {lifeLine(vm, accounts)}
        </Callout>
      )
    }
    if (state === 'vacant') {
      const canOAuthReauth = env.auth_method !== 'api_key' && canCred
      return (
        <Callout
          tone='none'
          title={status.authorization.text}
          action={
            readOnly ? null : (
              <CalloutAction
                icon={<Link2 />}
                onClick={(event) =>
                  canOAuthReauth
                    ? actions.openReauth(vm, event.currentTarget)
                    : actions.openDetail(vm)
                }
              >
                {env.auth_method === 'api_key' ? '配置密钥' : '去授权'}
              </CalloutAction>
            )
          }
        >
          <span>完成授权并拉取模型后即可参与调度。</span>
        </Callout>
      )
    }
    return (
      <Callout
        tone='caution'
        title='额度未探测'
        action={
          readOnly ? null : (
            <CalloutAction
              icon={<RefreshCw />}
              onClick={() => actions.refreshToken(vm)}
            >
              刷新并探测
            </CalloutAction>
          )
        }
      >
        <span>未探测的槽不计入可用余量。</span>
        {lifeLine(vm, accounts)}
      </Callout>
    )
  }
  if (state === 'dead') {
    const failed = vmFailedAt(vm)
    const ago = failed ? fmtAgo(new Date(failed).toISOString()) : ''
    // 凭证类死因去重新授权；代理 / 启动 / 待确认等去「恢复服务」诊断。
    const fixByService =
      vm.schedule_state === 'unschedulable' &&
      !CREDENTIAL_DEATH.test(String(vm.unschedulable_reason || ''))
    const detail = vm.unschedulable_detail || {}
    const note = String(
      vm.refresh_error || detail.message || detail.raw || ''
    ).trim()
    return (
      <Callout
        tone='bad'
        title={`${credentialStatus(vm).text || '无效凭证'}${ago ? ` · ${ago}` : ''}`}
        action={
          fixByService ? (
            perms.power ? (
              <CalloutAction
                icon={<LifeBuoy />}
                onClick={(event) =>
                  actions.openRecovery(vm, event.currentTarget)
                }
              >
                恢复服务
              </CalloutAction>
            ) : null
          ) : canCred ? (
            <CalloutAction
              icon={<Link2 />}
              onClick={(event) => actions.openReauth(vm, event.currentTarget)}
            >
              重新授权
            </CalloutAction>
          ) : null
        }
      >
        {note ? (
          <span className='truncate font-mono text-[11.5px] opacity-90'>
            {note}
          </span>
        ) : null}
        {vm.auto_stop?.state === 'pending' ||
        vm.auto_stop?.state === 'completed' ? (
          <AutoStopBadge
            vmId={vm.id}
            autoStop={vm.auto_stop}
            canCancel={Boolean(perms.power || perms.admin)}
            compact
          />
        ) : null}
        {lifeLine(vm, accounts)}
      </Callout>
    )
  }
  if (state === 'vacant') {
    return (
      <Callout
        tone='none'
        title='未绑定账号'
        action={
          canCred ? (
            <CalloutAction
              icon={<Download />}
              onClick={(event) => actions.openReauth(vm, event.currentTarget)}
            >
              绑定凭证
            </CalloutAction>
          ) : null
        }
      >
        <span>绑定后进入探测，再按结果入池。</span>
      </Callout>
    )
  }
  return (
    <Callout
      tone='caution'
      title='额度未探测'
      action={
        canCred ? (
          isCodexVm(vm) ? (
            <CodexQuotaRetry vm={vm} />
          ) : (
            <CalloutAction
              icon={<RefreshCw />}
              onClick={() => actions.refreshToken(vm)}
            >
              刷新并探测
            </CalloutAction>
          )
        ) : null
      }
    >
      <span>未探测的槽不计入可用余量。</span>
      {lifeLine(vm, accounts)}
    </Callout>
  )
}

/**
 * 读数：额度窗口与成本账，和列表、弹窗同一套组件。卡够宽时左右并排，
 * 5H / 7D 逐行对齐；窄卡上下叠放。重置 / 查询按钮放在读数下方，不挤底栏。
 */
function BladeUsage({
  vm,
  accounts,
  now,
  theme = 'default',
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  now: number
  theme?: VmPageTheme
}) {
  const isGeminiApiKey = vm.gemini?.auth_method === 'api_key'
  const isGeminiOAuth = vm.gemini?.auth_method === 'oauth'
  return (
    <div className='@container grid min-w-0 content-start gap-2'>
      {isGeminiOAuth ? (
        <GeminiInlineQuotaPanel vm={vm} now={now} theme={theme} />
      ) : null}
      <div className='grid min-w-0 gap-x-3 gap-y-2 @min-[24rem]:grid-cols-[minmax(0,1fr)_auto]'>
        {isGeminiApiKey ? (
          <div className='grid min-w-0 content-center gap-1 text-xs text-muted-foreground'>
            <span className='font-medium text-foreground'>
              API Key 按量计费
            </span>
            <span>无 Antigravity 订阅窗口</span>
          </div>
        ) : (
          <VmUsageWindows vm={vm} now={now} quiet />
        )}
        <VmCostLedger
          vm={vm}
          accounts={accounts}
          className='border-t border-[color:var(--hairline)] pt-2 @min-[24rem]:border-s @min-[24rem]:border-t-0 @min-[24rem]:ps-3 @min-[24rem]:pt-0'
        />
      </div>
      <QuotaRow vm={vm} now={now} />
    </div>
  )
}

function QuotaRow({ vm, now }: { vm: Vm; now: number }) {
  return (
    <div
      className='relative z-[1] -ms-1.5'
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => e.stopPropagation()}
    >
      <VmQuotaActions vm={vm} now={now} />
    </div>
  )
}

export const VmBlade = memo(function VmBlade({
  vm,
  accounts,
  size,
  now,
  showSlotCode = true,
  theme = 'default',
  selected = false,
  onToggleSelect,
}: {
  vm: Vm
  accounts?: UsageAccountRow[]
  size: Exclude<RackSize, 's'>
  now: number
  showSlotCode?: boolean
  theme?: VmPageTheme
  selected?: boolean
  onToggleSelect?: (id: string, shiftKey: boolean) => void
}) {
  const actions = useVmActions()
  const qc = useQueryClient()
  const isAfoMode =
    actions.isAfoMode ??
    (() => {
      const me = qc.getQueryData?.(meQueryOptions().queryKey)
      return me?.backend_mode === 'afo' || me?.afo_mode?.enabled === true
    })()
  const state = bladeState(vm)
  const large = size === 'l'
  const isOps = theme === 'ops'
  const restricted = isRestrictedSchedule(vm)
  const restrictedLabel = restrictionBadgeText(vm)
  return (
    <article
      style={tierStyle(vm)}
      className={cn(
        'relative grid min-w-0 grid-cols-[minmax(0,1fr)] grid-rows-[auto_auto_1fr_auto] transition-[background-color,box-shadow,border-color] duration-150 ease-out',
        "before:absolute before:top-3 before:left-0 before:h-[18px] before:w-[3px] before:rounded-r-[2px] before:bg-[color:var(--tc,transparent)] before:content-['']",
        isOps
          ? 'rounded-[8px] border border-border bg-card hover:bg-[color:var(--ops-row-hover)]'
          : 'rounded-[10px] shadow-[inset_0_0_0_1px_var(--hairline)] hover:bg-muted hover:shadow-[inset_0_0_0_1px_var(--border)]',
        large
          ? 'gap-2.5 px-3 ps-3.5 pt-3 pb-2'
          : 'gap-2 px-2.5 ps-3 pt-2.5 pb-1.5',
        !isOps && BLADE_STATE_CLASS[state],
        isOps &&
          state === 'dead' &&
          'bg-[color:color-mix(in_oklch,var(--status-bad-bg)_28%,var(--card))]',
        vmManuallyOff(vm) && 'opacity-80',
        selected && 'bg-primary/[0.05] ring-2 ring-primary'
      )}
    >
      {/* 只读客户没有详情页，也不能批量勾选：整卡不做成「查看详情」按钮。 */}
      {onToggleSelect || !isReadOnlyActions(actions) ? (
        <CardOverlayTrigger
          vmId={vm.id}
          selected={selected}
          selectable={Boolean(onToggleSelect)}
          onClick={(shiftKey) =>
            onToggleSelect
              ? onToggleSelect(vm.id, shiftKey)
              : actions.openDetail(vm)
          }
        />
      ) : null}
      <div className='grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-2 gap-y-1'>
        <div
          className={cn(
            'min-w-0',
            onToggleSelect ? 'col-span-1' : 'col-span-2'
          )}
        >
          <VmAccountIdentity
            vm={vm}
            now={now}
            showSlotCode={showSlotCode}
            theme={theme}
          />
        </div>
        {onToggleSelect ? (
          <span className='relative z-[1] shrink-0 self-start pt-0.5'>
            <Checkbox
              checked={selected}
              aria-label={`选择 ${vm.name || vm.id}`}
              onClick={(e) => {
                e.stopPropagation()
                onToggleSelect(vm.id, e.shiftKey)
              }}
            />
          </span>
        ) : null}
        <div className='col-span-2 flex min-w-0 flex-wrap items-center gap-1.5 empty:hidden'>
          <OpenAiDegradationBadge vm={vm} compact />
          <GeminiMockBadge vm={vm} />
          <SupplierBadge
            vm={vm}
            showUntagged={isAfoMode}
            className='relative z-[1]'
            onClick={
              actions.openSupplierTag
                ? () => actions.openSupplierTag?.(vm)
                : undefined
            }
          />
        </div>
        {vm.gemini ? (
          <div className='col-span-2 min-w-0'>
            <GeminiSlotStatus vm={vm} />
          </div>
        ) : restricted && state !== 'dead' ? (
          <StatusMark
            variant='pill'
            className='col-span-2 justify-self-start'
            tone={{
              ...poolStatus(vm),
              cls: poolStatus(vm).cls === 'ok' ? 'caution' : poolStatus(vm).cls,
              label: `受限 · ${restrictedLabel || restrictionCopy(vm) || poolStatus(vm).text}`,
            }}
          />
        ) : null}
      </div>
      <div className='flex min-w-0 flex-wrap items-center gap-1.5'>
        <ProxyChip
          vm={vm}
          className='relative z-[1] min-w-0 justify-self-start'
        />
        {vm.gemini?.account?.project_id ? (
          <GeminiProjectChip
            projectId={vm.gemini.account.project_id}
            theme={theme}
          />
        ) : null}
      </div>
      {state === 'live' || (vm.gemini && state === 'unprobed') ? (
        <BladeUsage vm={vm} accounts={accounts} now={now} theme={theme} />
      ) : state === 'unprobed' ? (
        <div className='grid min-w-0 content-start gap-1.5'>
          <BladeCallout vm={vm} accounts={accounts} state={state} />
          <QuotaRow vm={vm} now={now} />
        </div>
      ) : (
        <BladeCallout vm={vm} accounts={accounts} state={state} />
      )}
      <div className='hairline-t flex min-h-9 min-w-0 items-center gap-2 pt-1.5 text-[11.5px] text-muted-foreground'>
        <VmSeats vm={vm} />
        <BladeControls vm={vm} />
      </div>
    </article>
  )
})
