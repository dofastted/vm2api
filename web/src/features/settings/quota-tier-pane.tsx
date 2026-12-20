import { useState, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  DailySessionTierKey,
  QuotaTierKey,
  QuotaTierPolicy,
} from '@/types/panel-vm'
import {
  ChevronDown,
  ChevronRight,
  Clock3,
  Gauge,
  HardDrive,
  Info,
  MessageSquare,
  ServerCog,
} from 'lucide-react'
import { validTimezone, zoneNowLabel } from '@/lib/timezone'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { vmsListQueryOptions } from '@/features/vm/queries'
import {
  CONC_STEPS,
  RPM_STEPS,
  withCurrent,
} from '@/features/vm/scheduling-steps'
import { TimezonePicker } from '@/features/vm/timezone-picker'
import {
  PlatformAccountList,
  QuotaSummary,
  RatioSetting,
} from './quota-controls'
import {
  DAILY_SESSION_LIMIT_MAX,
  DAILY_SESSION_STEPS,
  HOURLY_SESSION_STEPS,
  DAILY_SESSION_TIER_META,
  type Obj,
  dailySessionGateError,
  formatDailySessionGateSummary,
  formatRpm,
  normalizeDailySessionGate,
  numberOf,
  recordOf,
} from './quota-values'
import { exhaustionGuardOrderError } from './routing-draft'
import {
  ChipGroup,
  PaneSection,
  SliderSetting,
  StepperSetting,
  handleRovingKeyDown,
} from './scheduler-controls'
import { SettingsDialog } from './settings-dialog'
import { useSettingsDialog } from './use-settings-dialog'

type DialogKind = 'gates' | 'concurrency' | 'rpm' | 'daily_sessions' | 'details'

const TIERS: { key: QuotaTierKey; label: string; hint: string }[] = [
  { key: 'default', label: '默认', hint: '未知套餐或没有凭证的账号' },
  { key: 'pro', label: 'Pro', hint: '普通 Claude 账号' },
  { key: 'max', label: 'Max', hint: 'Fable 可用的账号' },
]

const TIER_DEFAULTS: Record<
  QuotaTierKey,
  {
    max_concurrency: number
    max_rpm: number
    limit_5h: number
    limit_7d: number
  }
> = {
  default: { max_concurrency: 2, max_rpm: 0, limit_5h: 0.85, limit_7d: 0.8 },
  pro: { max_concurrency: 2, max_rpm: 0, limit_5h: 0.85, limit_7d: 0.8 },
  max: { max_concurrency: 4, max_rpm: 0, limit_5h: 0.95, limit_7d: 0.95 },
}

const REQUEST_BODY_DEFAULT_MIB = 32

function cloneTiers(
  source: Record<string, QuotaTierPolicy>
): Record<QuotaTierKey, QuotaTierPolicy> {
  return Object.fromEntries(
    TIERS.map(({ key }) => [key, { ...(source[key] || {}) }])
  ) as Record<QuotaTierKey, QuotaTierPolicy>
}

function cloneQuotaDraft(source: Obj): Obj {
  const rawGate = recordOf(source.daily_session_gate)
  const normalized = normalizeDailySessionGate(rawGate)
  return {
    ...source,
    ...(source.weekly_split && typeof source.weekly_split === 'object'
      ? { weekly_split: { ...recordOf(source.weekly_split) } }
      : {}),
    daily_session_gate: {
      enabled: normalized.enabled,
      reset_timezone:
        typeof rawGate.reset_timezone === 'string'
          ? rawGate.reset_timezone
          : normalized.reset_timezone,
      tier_limits: { ...normalized.tier_limits },
      hourly_tier_limits: { ...normalized.hourly_tier_limits },
    },
  }
}

function ratioValue(
  policy: QuotaTierPolicy,
  key: 'limit_5h' | 'limit_7d',
  fallback: number
) {
  return numberOf(policy[key], fallback) * 100
}

function tierSummary(
  tiers: Record<string, QuotaTierPolicy>,
  format: (policy: QuotaTierPolicy, key: QuotaTierKey) => string
) {
  return TIERS.map(
    ({ key, label }) => `${label} ${format(tiers[key] || {}, key)}`
  ).join(' · ')
}

function TierTabs({
  idPrefix,
  tier,
  onTier,
  children,
}: {
  idPrefix: string
  tier: QuotaTierKey
  onTier: (next: QuotaTierKey) => void
  children: ReactNode
}) {
  const selectedIndex = TIERS.findIndex((item) => item.key === tier)
  return (
    <div className='space-y-4'>
      <div className='space-y-2'>
        <div className='text-xs font-medium'>Claude 账号层级</div>
        <div
          className='flex flex-wrap gap-2'
          role='tablist'
          aria-label='Claude 账号层级'
        >
          {TIERS.map((item, index) => {
            const active = item.key === tier
            return (
              <Button
                key={item.key}
                id={`${idPrefix}-tab-${item.key}`}
                type='button'
                size='sm'
                variant={active ? 'default' : 'outline'}
                role='tab'
                aria-selected={active}
                tabIndex={active ? 0 : -1}
                className='min-h-11'
                onClick={() => onTier(item.key)}
                onKeyDown={(event) =>
                  handleRovingKeyDown(
                    event,
                    TIERS,
                    selectedIndex >= 0 ? selectedIndex : index,
                    (next) => onTier(next.key),
                    false
                  )
                }
              >
                {item.label}
              </Button>
            )
          })}
        </div>
        <p className='text-xs text-muted-foreground'>
          {TIERS.find((item) => item.key === tier)?.hint}
        </p>
      </div>
      <div
        role='tabpanel'
        aria-labelledby={`${idPrefix}-tab-${tier}`}
        className='space-y-4'
      >
        {children}
      </div>
    </div>
  )
}

function ClaudeGates({
  tier,
  tiers,
  quota,
  weeklyExpanded,
  onTier,
  onTierChange,
  onQuotaChange,
  onWeeklyExpanded,
}: {
  tier: QuotaTierKey
  tiers: Record<QuotaTierKey, QuotaTierPolicy>
  quota: Obj
  weeklyExpanded: boolean
  onTier: (next: QuotaTierKey) => void
  onTierChange: (patch: QuotaTierPolicy) => void
  onQuotaChange: (patch: Obj) => void
  onWeeklyExpanded: (next: boolean) => void
}) {
  const policy = tiers[tier] || {}
  const fallback = TIER_DEFAULTS[tier]
  const weekly = recordOf(quota.weekly_split)
  const exhaustionError = exhaustionGuardOrderError(quota)
  return (
    <div className='space-y-4'>
      <TierTabs idPrefix='claude-gates' tier={tier} onTier={onTier}>
        <div className='grid gap-4 sm:grid-cols-2'>
          <RatioSetting
            id={`claude-${tier}-5h`}
            label='5h 闸线'
            value={numberOf(policy.limit_5h, fallback.limit_5h)}
            fallback={fallback.limit_5h}
            onChange={(value) => onTierChange({ limit_5h: value })}
          />
          <RatioSetting
            id={`claude-${tier}-7d`}
            label='7d 闸线'
            value={numberOf(policy.limit_7d, fallback.limit_7d)}
            fallback={fallback.limit_7d}
            onChange={(value) => onTierChange({ limit_7d: value })}
          />
        </div>
      </TierTabs>
      <div className='grid gap-3 sm:grid-cols-2'>
        <div className='flex items-center justify-between gap-4 rounded-lg border p-3'>
          <Label htmlFor='claude-block-5h'>5h 闸生效</Label>
          <Switch
            id='claude-block-5h'
            checked={quota.block_on_5h !== false}
            onCheckedChange={(block_on_5h) => onQuotaChange({ block_on_5h })}
          />
        </div>
        <div className='flex items-center justify-between gap-4 rounded-lg border p-3'>
          <Label htmlFor='claude-block-7d'>7d 闸生效</Label>
          <Switch
            id='claude-block-7d'
            checked={quota.block_on_7d !== false}
            onCheckedChange={(block_on_7d) => onQuotaChange({ block_on_7d })}
          />
        </div>
      </div>
      <div
        className='space-y-3 rounded-lg border p-3'
        aria-describedby={
          exhaustionError ? 'claude-exhaustion-error' : undefined
        }
      >
        <div className='flex items-center justify-between gap-4'>
          <div>
            <Label htmlFor='claude-exhaustion-guard'>额度耗尽保护</Label>
            <p className='text-xs text-muted-foreground'>
              不把账号的 5h / 周额度用到底（用尽时有额外风险）。取 5h
              与周用量较高者：到「不接新对话」线后只让已绑在该账号上的老会话继续（保住缓存），新对话去别的账号；到「完全停用」线后该账号不再接任何请求，直到窗口重置。关闭时，已被上游判为用尽（rejected）的窗口仍会停用到重置。
            </p>
          </div>
          <Switch
            id='claude-exhaustion-guard'
            checked={quota.exhaustion_guard === true}
            onCheckedChange={(exhaustion_guard) =>
              onQuotaChange({ exhaustion_guard })
            }
          />
        </div>
        <SliderSetting
          id='claude-exhaustion-new-session'
          label='不接新对话'
          desc='5h 或周用量达到此值，只保留老的缓存会话。'
          value={Math.round(
            numberOf(quota.exhaustion_guard_new_session, 0.85) * 100
          )}
          min={50}
          max={99}
          step={1}
          format={(value) => `${value}%`}
          fallback={85}
          presets={[80, 85, 90]}
          onChange={(value) =>
            onQuotaChange({ exhaustion_guard_new_session: value / 100 })
          }
        />
        <SliderSetting
          id='claude-exhaustion-stop'
          label='完全停用'
          desc='5h 或周用量达到此值，该账号不再接任何请求，直到窗口重置。'
          value={Math.round(numberOf(quota.exhaustion_guard_stop, 0.95) * 100)}
          min={50}
          max={100}
          step={1}
          format={(value) => `${value}%`}
          fallback={95}
          presets={[90, 95, 98]}
          onChange={(value) =>
            onQuotaChange({ exhaustion_guard_stop: value / 100 })
          }
        />
        {exhaustionError ? (
          <p
            id='claude-exhaustion-error'
            aria-live='polite'
            className='text-xs text-destructive'
          >
            {exhaustionError}
          </p>
        ) : null}
      </div>
      <div className='space-y-3 rounded-lg border p-3'>
        <SliderSetting
          id='claude-gate-overshoot'
          label='闸线超出量'
          desc='已建立的活跃会话允许额外超出配额闸线继续运行此比例，之后切到其他可用账号；从「闸线 − 临界带宽」起不再优先接入新会话，且同一账号一次只执行一个请求。设为 0% 表示到达闸线立即切换。'
          value={Math.round(numberOf(quota.gate_overshoot, 0.05) * 100)}
          min={0}
          max={10}
          step={1}
          format={(value) => `${value}%`}
          fallback={5}
          presets={[0, 3, 5]}
          onChange={(value) => onQuotaChange({ gate_overshoot: value / 100 })}
        />
      </div>
      <div className='space-y-3 rounded-lg border p-3'>
        <div className='flex items-center justify-between gap-4'>
          <div>
            <Label htmlFor='claude-guard-large-cold'>
              临界区大额冷请求保护
            </Label>
            <p className='text-xs text-muted-foreground'>
              用量进入闸线下最后几个百分点时，评估本请求规模。缓存命中与最终输出无法精确预知，这是尽力保护，不保证绝对不超过闸线，也不会截短上下文或下调
              max_tokens。
            </p>
          </div>
          <Switch
            id='claude-guard-large-cold'
            checked={quota.guard_large_cold !== false}
            onCheckedChange={(guard_large_cold) =>
              onQuotaChange({ guard_large_cold })
            }
          />
        </div>
        <SliderSetting
          id='claude-critical-band'
          label='临界带宽'
          desc='闸线下这一段与超出量一起构成临近闸线区：不再优先给新会话开会话占位，并按单笔冷缓存风险判断。'
          value={Math.round(numberOf(quota.critical_band, 0.05) * 100)}
          min={0}
          max={15}
          step={1}
          format={(value) => `${value}%`}
          fallback={5}
          presets={[0, 3, 5, 10]}
          onChange={(value) => onQuotaChange({ critical_band: value / 100 })}
        />
        <StepperSetting
          id='claude-large-cold-tokens'
          label='大额冷缓存阈值'
          desc='预估未命中缓存的输入 token 达到此值视为大额。冷请求算整段 prompt，已确认热前缀只算最后一条 user，不含 max_tokens。默认 10 万：高于普通一轮，低于现场 50 万缓存写入样本。'
          value={Math.round(
            numberOf(quota.large_cold_uncached_tokens, 100000) / 1000
          )}
          min={20}
          max={500}
          step={10}
          unit='k'
          fallback={100}
          onChange={(value) =>
            onQuotaChange({
              large_cold_uncached_tokens: Math.round(value) * 1000,
            })
          }
        />
      </div>
      <div className='rounded-lg border'>
        <button
          type='button'
          className='flex min-h-11 w-full items-center justify-between gap-3 px-3 py-2 text-left'
          aria-expanded={weeklyExpanded}
          onClick={() => onWeeklyExpanded(!weeklyExpanded)}
        >
          <span>
            <span className='block text-sm font-medium'>实验：周仓拆分</span>
            <span className='block text-xs text-muted-foreground'>
              在 Fable 和常规模型之间分配周额度，仅 Claude 可用。
            </span>
          </span>
          {weeklyExpanded ? (
            <ChevronDown className='size-4 shrink-0' aria-hidden />
          ) : (
            <ChevronRight className='size-4 shrink-0' aria-hidden />
          )}
        </button>
        {weeklyExpanded ? (
          <div className='space-y-3 border-t px-3 py-3'>
            <div className='flex items-center justify-between gap-4'>
              <div>
                <Label htmlFor='claude-weekly-split-enabled'>
                  启用周仓拆分
                </Label>
                <p className='text-xs text-muted-foreground'>
                  Fable 占周额度的 x，常规模型占 1−x；0% 表示不允许 Fable，100%
                  表示只允许 Fable。
                </p>
              </div>
              <Switch
                id='claude-weekly-split-enabled'
                checked={weekly.enabled === true}
                onCheckedChange={(enabled) =>
                  onQuotaChange({
                    weekly_split: { ...weekly, enabled },
                  })
                }
              />
            </div>
            <SliderSetting
              id='claude-weekly-fable-share'
              label='Fable 份额'
              value={numberOf(weekly.fable_share, 0.5) * 100}
              min={0}
              max={100}
              step={5}
              format={(value) => `${value}%`}
              fallback={50}
              presets={[25, 50, 75]}
              onChange={(value) =>
                onQuotaChange({
                  weekly_split: { ...weekly, fable_share: value / 100 },
                })
              }
            />
          </div>
        ) : null}
      </div>
    </div>
  )
}

function ClaudeConcurrency({
  tier,
  tiers,
  onTier,
  onChange,
}: {
  tier: QuotaTierKey
  tiers: Record<QuotaTierKey, QuotaTierPolicy>
  onTier: (next: QuotaTierKey) => void
  onChange: (patch: QuotaTierPolicy) => void
}) {
  const policy = tiers[tier] || {}
  const value = numberOf(
    policy.max_concurrency,
    TIER_DEFAULTS[tier].max_concurrency
  )
  return (
    <TierTabs idPrefix='claude-concurrency' tier={tier} onTier={onTier}>
      <StepperSetting
        id={`claude-${tier}-concurrency`}
        label='同时请求数'
        desc='每个账号的在飞请求数；Claude 分档至少保留 1 个。'
        value={value}
        min={1}
        max={256}
        fallback={TIER_DEFAULTS[tier].max_concurrency}
        onChange={(max_concurrency) => onChange({ max_concurrency })}
      />
      <ChipGroup
        label='同时请求数常用值'
        value={value}
        options={withCurrent(
          CONC_STEPS.filter(([next]) => next > 0),
          value
        )}
        onChange={(max_concurrency) => onChange({ max_concurrency })}
      />
    </TierTabs>
  )
}

function ClaudeRpm({
  tier,
  tiers,
  onTier,
  onChange,
}: {
  tier: QuotaTierKey
  tiers: Record<QuotaTierKey, QuotaTierPolicy>
  onTier: (next: QuotaTierKey) => void
  onChange: (patch: QuotaTierPolicy) => void
}) {
  const policy = tiers[tier] || {}
  const value = numberOf(policy.max_rpm, TIER_DEFAULTS[tier].max_rpm)
  return (
    <TierTabs idPrefix='claude-rpm' tier={tier} onTier={onTier}>
      <StepperSetting
        id={`claude-${tier}-rpm`}
        label='请求速率'
        desc='每个账号每分钟启动数；0 = 不限。'
        value={value}
        min={0}
        max={1000000}
        unit='RPM'
        fallback={TIER_DEFAULTS[tier].max_rpm}
        onChange={(max_rpm) => onChange({ max_rpm })}
      />
      <ChipGroup
        label='Claude RPM 常用值'
        value={value}
        options={withCurrent(RPM_STEPS, value)}
        onChange={(max_rpm) => onChange({ max_rpm })}
      />
    </TierTabs>
  )
}

function ClaudeDailySessionGate({
  quota,
  onGateChange,
}: {
  quota: Obj
  onGateChange: (next: Obj) => void
}) {
  const rawGate = recordOf(quota.daily_session_gate)
  const normalized = normalizeDailySessionGate(rawGate)
  const enabled = rawGate.enabled === true
  const tzValue =
    typeof rawGate.reset_timezone === 'string'
      ? rawGate.reset_timezone
      : normalized.reset_timezone
  const tzValid = Boolean(validTimezone(tzValue))
  const tzNow = tzValid ? zoneNowLabel(tzValue) : ''
  const gateError = dailySessionGateError(quota)

  const patchGate = (patch: Obj) =>
    onGateChange({
      enabled,
      reset_timezone: tzValue,
      tier_limits: { ...normalized.tier_limits },
      hourly_tier_limits: { ...normalized.hourly_tier_limits },
      ...patch,
    })

  const setTierLimit = (key: DailySessionTierKey, next: number) =>
    patchGate({
      tier_limits: {
        ...normalized.tier_limits,
        [key]: Math.min(DAILY_SESSION_LIMIT_MAX, Math.max(0, Math.round(next))),
      },
    })

  const setHourlyLimit = (key: DailySessionTierKey, next: number) =>
    patchGate({
      hourly_tier_limits: {
        ...normalized.hourly_tier_limits,
        [key]: Math.min(DAILY_SESSION_LIMIT_MAX, Math.max(0, Math.round(next))),
      },
    })

  return (
    <div className='space-y-4'>
      <div className='flex items-center justify-between gap-4 rounded-lg border p-3'>
        <div className='min-w-0 space-y-0.5'>
          <Label htmlFor='claude-daily-session-enabled'>
            启用每日新会话闸门
          </Label>
          <p className='text-xs leading-5 text-muted-foreground'>
            按自然日（可再叠加滚动 1 小时）限制单个 Anthropic / Claude
            账号新建主会话的数量。任一上限触顶后仅拦截新会话落入该账号（子代理的新会话同样计入），既有会话的续接继续放行；日上限跨日恢复，小时上限在最早一个会话满
            60 分钟后逐个释放。
          </p>
        </div>
        <Switch
          id='claude-daily-session-enabled'
          aria-label='启用每日新会话闸门'
          checked={enabled}
          onCheckedChange={(next) => patchGate({ enabled: next })}
        />
      </div>

      <div
        className='space-y-2 rounded-lg border p-3'
        aria-describedby={!tzValid ? 'claude-daily-tz-error' : undefined}
      >
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div className='space-y-0.5'>
            <Label>自然日重置时区</Label>
            <p className='text-xs leading-5 text-muted-foreground'>
              每日 00:00 按此时区重置计数；默认 UTC，可改为 Asia/Shanghai 或任意
              IANA 时区。
            </p>
          </div>
          {tzNow ? (
            <span className='rounded-md bg-muted px-2 py-0.5 text-xs text-muted-foreground tabular-nums'>
              当前 {tzNow}
            </span>
          ) : null}
        </div>
        <TimezonePicker
          value={tzValue}
          className='w-full sm:w-64'
          onChange={(reset_timezone) => patchGate({ reset_timezone })}
        />
        {!tzValid ? (
          <p
            id='claude-daily-tz-error'
            aria-live='polite'
            className='text-xs text-destructive'
          >
            重置时区无效，请填写合法的 IANA 时区名称（例如 UTC、Asia/Shanghai）
          </p>
        ) : null}
      </div>

      <div
        className='rounded-lg border'
        aria-describedby={
          gateError && tzValid ? 'claude-daily-gate-error' : undefined
        }
      >
        <div className='border-b px-3 py-2.5'>
          <div className='text-sm font-medium'>
            按账号等级配置每日 / 每小时上限
          </div>
          <p className='text-xs leading-5 text-muted-foreground'>
            0 表示该等级不限（不会回落到「默认」）；每小时按滚动 60
            分钟计数，两个上限同时生效。单实例可在 VM
            调度弹窗单独覆盖每日上限。
            {!enabled ? ' 当前总开关未启用，可先预设各等级上限再开启。' : ''}
          </p>
        </div>
        <div className='divide-y'>
          {DAILY_SESSION_TIER_META.map((item) => {
            const value = normalized.tier_limits[item.key]
            const hourly = normalized.hourly_tier_limits[item.key]
            return (
              <div key={item.key} className='space-y-2 px-3 py-3'>
                <StepperSetting
                  id={`claude-daily-session-${item.key}`}
                  label={`${item.label} · 每日`}
                  desc={item.hint}
                  value={value}
                  min={0}
                  max={DAILY_SESSION_LIMIT_MAX}
                  unit='个'
                  fallback={0}
                  onChange={(next) => setTierLimit(item.key, next)}
                />
                <ChipGroup
                  label={`${item.label}每日新会话常用值`}
                  value={value}
                  options={withCurrent(DAILY_SESSION_STEPS, value)}
                  onChange={(next) => setTierLimit(item.key, next)}
                />
                <StepperSetting
                  id={`claude-hourly-session-${item.key}`}
                  label={`${item.label} · 每小时`}
                  desc='滚动 60 分钟内新建会话数'
                  value={hourly}
                  min={0}
                  max={DAILY_SESSION_LIMIT_MAX}
                  unit='个'
                  fallback={0}
                  onChange={(next) => setHourlyLimit(item.key, next)}
                />
                <ChipGroup
                  label={`${item.label}每小时新会话常用值`}
                  value={hourly}
                  options={withCurrent(HOURLY_SESSION_STEPS, hourly)}
                  onChange={(next) => setHourlyLimit(item.key, next)}
                />
              </div>
            )
          })}
        </div>
      </div>

      {gateError && tzValid ? (
        <p
          id='claude-daily-gate-error'
          aria-live='polite'
          className='text-xs text-destructive'
        >
          {gateError}
        </p>
      ) : null}
    </div>
  )
}

export function RequestSizePane({
  failover,
  maxBodyMib,
  onFailoverChange,
  saving,
}: {
  failover: Obj
  maxBodyMib?: number
  onFailoverChange: (patch: Obj) => void
  saving?: boolean
}) {
  const configuredMib = numberOf(
    failover.max_request_mib,
    REQUEST_BODY_DEFAULT_MIB
  )
  const ceilingMib =
    typeof maxBodyMib === 'number' &&
    Number.isFinite(maxBodyMib) &&
    maxBodyMib > 0
      ? Math.floor(maxBodyMib)
      : null
  const sliderMax =
    ceilingMib != null ? Math.min(128, Math.max(8, ceilingMib)) : 128
  const bodyPresets = [32, 64, 128]
    .filter((value) => value < sliderMax)
    .concat(sliderMax)
  const exceedsCeiling = ceilingMib != null && configuredMib > ceilingMib
  const ingressMib = Math.min(configuredMib, ceilingMib ?? configuredMib)
  return (
    <PaneSection
      icon={HardDrive}
      title='请求体上限'
      desc='Claude 与 GPT 共用，Gemini 使用独立的宿主限制。图片和工具写入的大文件都计入请求体，超过上限返回 413。保存后 Claude 实例在无进行中请求时重载 kernel，GPT 实例的 codex-kernel 在下次空闲请求时应用新上限。'
    >
      <fieldset disabled={saving} className='min-w-0 border-0 p-0'>
        <legend className='sr-only'>请求体上限设置</legend>
        <SliderSetting
          id='quota-max-request'
          label='允许的最大请求体'
          value={configuredMib}
          min={8}
          max={sliderMax}
          step={8}
          format={(value) => `${value} MiB`}
          fallback={Math.min(REQUEST_BODY_DEFAULT_MIB, sliderMax)}
          presets={bodyPresets}
          onChange={(value) =>
            onFailoverChange({
              max_request_mib: Math.min(
                sliderMax,
                Math.max(8, Math.round(value))
              ),
            })
          }
        >
          {exceedsCeiling ? (
            <p role='alert' className='text-xs text-destructive'>
              当前配置值（{configuredMib} MiB）高于进程 KIN_MAX_BODY 上限（
              {ceilingMib} MiB），入站实际封顶为 {ceilingMib}{' '}
              MiB；需提高环境变量 KIN_MAX_BODY 并重启控制面才能生效。
            </p>
          ) : ceilingMib != null ? (
            <p className='text-xs text-muted-foreground'>
              当前进程 KIN_MAX_BODY 有效上限为 {ceilingMib} MiB
              {ceilingMib < 128 ? '（滑块已按进程上限封顶）' : ''}。
            </p>
          ) : null}
          {ingressMib > 64 && (
            <p className='text-xs text-muted-foreground'>
              Claude CRAG 的 SHM 传输上限为 64 MiB。GPT 不受此限制。
            </p>
          )}
        </SliderSetting>
      </fieldset>
    </PaneSection>
  )
}

export function QuotaTierPane({
  tiers,
  quota,
  onChange,
  onQuotaChange,
  saving = false,
  pending = false,
  pendingCards,
}: {
  tiers: Record<string, QuotaTierPolicy>
  quota: Obj
  onChange: (tier: QuotaTierKey, patch: QuotaTierPolicy) => void
  onQuotaChange: (patch: Obj) => void
  saving?: boolean
  pending?: boolean
  pendingCards?: Partial<
    Record<'gates' | 'concurrency' | 'rpm' | 'dailySessions', boolean>
  >
}) {
  const [tier, setTier] = useState<QuotaTierKey>('default')
  const [draftTiers, setDraftTiers] = useState<
    Record<QuotaTierKey, QuotaTierPolicy>
  >(cloneTiers(tiers))
  const [draftQuota, setDraftQuota] = useState<Obj>(() =>
    cloneQuotaDraft(quota)
  )
  const [weeklyExpanded, setWeeklyExpanded] = useState(false)

  const { dialog, openDialog, dialogProps } = useSettingsDialog<DialogKind>(
    saving,
    () => {
      setDraftTiers(cloneTiers(tiers))
      setDraftQuota(cloneQuotaDraft(quota))
      setTier('default')
      setWeeklyExpanded(false)
    }
  )
  const list = useQuery(
    vmsListQueryOptions(dialog === 'details' ? 5000 : undefined)
  )
  const gatesOrderError = exhaustionGuardOrderError(draftQuota)
  const dailySessionError = dailySessionGateError(draftQuota)
  const apply = () => {
    if (!dialog || dialog === 'details' || saving) return
    if (dialog === 'gates') {
      if (gatesOrderError) return
      TIERS.forEach(({ key }) => {
        const policy = draftTiers[key] || {}
        onChange(key, {
          limit_5h: numberOf(policy.limit_5h, TIER_DEFAULTS[key].limit_5h),
          limit_7d: numberOf(policy.limit_7d, TIER_DEFAULTS[key].limit_7d),
        })
      })
      const weekly = recordOf(draftQuota.weekly_split)
      onQuotaChange({
        block_on_5h: draftQuota.block_on_5h !== false,
        block_on_7d: draftQuota.block_on_7d !== false,
        guard_large_cold: draftQuota.guard_large_cold !== false,
        exhaustion_guard: draftQuota.exhaustion_guard === true,
        exhaustion_guard_new_session: Math.min(
          0.99,
          Math.max(0.5, numberOf(draftQuota.exhaustion_guard_new_session, 0.85))
        ),
        exhaustion_guard_stop: Math.min(
          1,
          Math.max(0.5, numberOf(draftQuota.exhaustion_guard_stop, 0.95))
        ),
        critical_band: Math.min(
          0.15,
          Math.max(0, numberOf(draftQuota.critical_band, 0.05))
        ),
        gate_overshoot: Math.min(
          0.1,
          Math.max(0, numberOf(draftQuota.gate_overshoot, 0.05))
        ),
        large_cold_uncached_tokens: Math.min(
          500000,
          Math.max(
            20000,
            Math.round(numberOf(draftQuota.large_cold_uncached_tokens, 100000))
          )
        ),
        weekly_split: {
          ...weekly,
          enabled: weekly.enabled === true,
          fable_share: numberOf(weekly.fable_share, 0.5),
        },
      })
    } else if (dialog === 'concurrency') {
      TIERS.forEach(({ key }) => {
        const policy = draftTiers[key] || {}
        onChange(key, {
          max_concurrency: numberOf(
            policy.max_concurrency,
            TIER_DEFAULTS[key].max_concurrency
          ),
        })
      })
    } else if (dialog === 'rpm') {
      TIERS.forEach(({ key }) => {
        const policy = draftTiers[key] || {}
        onChange(key, {
          max_rpm: numberOf(policy.max_rpm, TIER_DEFAULTS[key].max_rpm),
        })
      })
    } else if (dialog === 'daily_sessions') {
      if (dailySessionError) return
      onQuotaChange({
        daily_session_gate: normalizeDailySessionGate(
          draftQuota.daily_session_gate
        ),
      })
    }
  }

  const claudeItems = (list.data?.items || []).filter((vm) => !isCodexVm(vm))
  const title =
    dialog === 'gates'
      ? '配额闸线'
      : dialog === 'concurrency'
        ? '同时请求数'
        : dialog === 'rpm'
          ? '请求速率'
          : dialog === 'daily_sessions'
            ? '每日新会话闸门'
            : '生效账号与当前实例覆盖'

  return (
    <div className='space-y-4'>
      <PaneSection
        icon={Gauge}
        title='Claude 配额'
        desc={`${claudeItems.length} 个账号。GPT 配额在 OpenAI 页。`}
      >
        <div className='grid grid-cols-1 gap-3 lg:grid-cols-2 xl:grid-cols-4'>
          <QuotaSummary
            icon={Clock3}
            title='配额闸线'
            value={tierSummary(tiers, (policy, key) => {
              const fallback = TIER_DEFAULTS[key]
              return `${Math.round(ratioValue(policy, 'limit_5h', fallback.limit_5h))}% / ${Math.round(ratioValue(policy, 'limit_7d', fallback.limit_7d))}%`
            })}
            desc='5h / 7d，本地软闸'
            pending={pendingCards ? !!pendingCards.gates : pending}
            disabled={saving}
            onClick={openDialog('gates')}
          />
          <QuotaSummary
            icon={ServerCog}
            title='同时请求数'
            value={tierSummary(
              tiers,
              (policy, key) =>
                `${numberOf(policy.max_concurrency, TIER_DEFAULTS[key].max_concurrency)}`
            )}
            desc='每个账号的在飞请求数'
            pending={pendingCards ? !!pendingCards.concurrency : pending}
            disabled={saving}
            onClick={openDialog('concurrency')}
          />
          <QuotaSummary
            icon={Gauge}
            title='请求速率'
            value={tierSummary(tiers, (policy, key) =>
              formatRpm(numberOf(policy.max_rpm, TIER_DEFAULTS[key].max_rpm))
            )}
            desc='满后排队，不切号；0 = 不限'
            pending={pendingCards ? !!pendingCards.rpm : pending}
            disabled={saving}
            onClick={openDialog('rpm')}
          />
          <QuotaSummary
            icon={MessageSquare}
            title='每日新会话闸门'
            value={formatDailySessionGateSummary(quota.daily_session_gate)}
            desc='按账号等级限制 Anthropic 单实例每日新建主会话数；0 = 不限'
            pending={pendingCards ? !!pendingCards.dailySessions : pending}
            disabled={saving}
            onClick={openDialog('daily_sessions')}
          />
        </div>
        <Button
          type='button'
          variant='ghost'
          disabled={saving}
          className='mt-3 h-auto min-h-11 w-full items-start justify-start gap-2 px-2 py-3 text-left whitespace-normal'
          onClick={openDialog('details')}
        >
          <Info className='size-4 text-muted-foreground' aria-hidden />
          <span className='min-w-0 flex-1'>
            <span className='block text-sm font-medium'>
              生效账号与当前实例覆盖
            </span>
            <span className='block text-xs font-normal text-muted-foreground'>
              查看账号来源、运行状态，并直达单实例调度配置（单实例独立覆写请在「VM
              管理」详情弹窗调整）。
            </span>
          </span>
        </Button>
      </PaneSection>

      <SettingsDialog
        {...dialogProps}
        title={title}
        className={
          dialog === 'gates' || dialog === 'daily_sessions'
            ? 'h-[90dvh]'
            : undefined
        }
        applyDisabled={
          (dialog === 'gates' && !!gatesOrderError) ||
          (dialog === 'daily_sessions' && !!dailySessionError)
        }
        onApply={dialog === 'details' ? undefined : apply}
      >
        {dialog === 'gates' ? (
          <ClaudeGates
            tier={tier}
            tiers={draftTiers}
            quota={draftQuota}
            weeklyExpanded={weeklyExpanded}
            onTier={setTier}
            onTierChange={(patch) =>
              setDraftTiers((current) => ({
                ...current,
                [tier]: { ...current[tier], ...patch },
              }))
            }
            onQuotaChange={(patch) =>
              setDraftQuota((current) => ({
                ...current,
                ...patch,
              }))
            }
            onWeeklyExpanded={setWeeklyExpanded}
          />
        ) : null}
        {dialog === 'concurrency' ? (
          <ClaudeConcurrency
            tier={tier}
            tiers={draftTiers}
            onTier={setTier}
            onChange={(patch) =>
              setDraftTiers((current) => ({
                ...current,
                [tier]: { ...current[tier], ...patch },
              }))
            }
          />
        ) : null}
        {dialog === 'rpm' ? (
          <ClaudeRpm
            tier={tier}
            tiers={draftTiers}
            onTier={setTier}
            onChange={(patch) =>
              setDraftTiers((current) => ({
                ...current,
                [tier]: { ...current[tier], ...patch },
              }))
            }
          />
        ) : null}
        {dialog === 'daily_sessions' ? (
          <ClaudeDailySessionGate
            quota={draftQuota}
            onGateChange={(daily_session_gate) =>
              setDraftQuota((current) => ({
                ...current,
                daily_session_gate,
              }))
            }
          />
        ) : null}
        {dialog === 'details' ? (
          <PlatformAccountList
            platform='claude'
            items={claudeItems}
            loading={list.isLoading}
            error={list.error}
          />
        ) : null}
      </SettingsDialog>
    </div>
  )
}
