import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  JevInterceptConfig,
  RefusalGuardConfig,
  RiskAuditPolicy,
} from '@/types/panel-routing'
import { ArrowRight, Info } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import { JumpBar } from '@/features/mobile/jump-bar'
import { SaveBar } from '@/features/settings/save-bar'
import { AccountScopeSettings } from './account-scope'
import { Fold, Group, Panel, ToggleItem, ToggleList } from './blocks'
import { DistillSettings } from './distill-settings'
import { HardRegexSettings } from './hard-regex-settings'
import { JevUsagePanel } from './jev-usage'
import { type PolicySection, jevProviderLabel } from './model'
import { ModelSettings } from './model-settings'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'
import { RiskPolicyForm } from './risk-policy-form'
import { SessionBlockCopySettings } from './session-block-copy-settings'
import {
  DEFAULT_BAN_STEPS,
  HIGH_RISK_MAX_RPM_MAX,
  HIGH_RISK_MAX_RPM_MIN,
  HIGH_RISK_RPM_WINDOW_MAX,
  HIGH_RISK_RPM_WINDOW_MIN,
  UPSTREAM_400_SIMILARITY_MAX,
  UPSTREAM_400_SIMILARITY_MIN,
  UPSTREAM_400_SIMILARITY_PRESETS,
  type Tier2Draft,
  formatBanStepLabel,
  formatDurationMinutes,
  resolveSessionBlockMinutes,
  resolveUpstream400SimilarityThreshold,
  tier2DraftOf,
  validateHighRiskRpmConfig,
  validateUpstream400SimilarityThreshold,
} from './upstream-400'

const BAN_LADDER_PRESETS = [
  {
    id: 'default',
    label: '标准四档',
    steps: [10, 30, 1440, 0],
  },
  {
    id: 'strict',
    label: '严厉四档',
    steps: [5, 30, 1440, 0],
  },
  {
    id: 'relaxed',
    label: '宽松四档',
    steps: [10, 60, 1440, 0],
  },
] as const

const SESSION_MINUTES_PRESETS = [10, 30, 60, 1440] as const
const SIMILARITY_CHOICES = [80, 85, 90, 95] as const

const STATE_TONE = {
  on: { key: 'on', text: '开启', cls: 'ok' },
  off: { key: 'off', text: '关闭', cls: 'off' },
  unset: { key: 'unset', text: '未配置地址', cls: 'caution' },
  loading: { key: 'loading', text: '读取中', cls: 'none' },
  error: { key: 'error', text: '读取失败', cls: 'bad' },
} as const

function statusTone(enabled: boolean | undefined, error: boolean) {
  if (error) return STATE_TONE.error
  if (enabled === undefined) return STATE_TONE.loading
  return enabled ? STATE_TONE.on : STATE_TONE.off
}

export function RiskPolicyView({
  focusSection,
  focusRule,
  onDirtyChange,
}: {
  focusSection?: PolicySection
  focusRule: string | null
  onDirtyChange: (dirty: boolean) => void
}) {
  const [tier1PolicyDirty, setTier1PolicyDirty] = useState(false)
  const [copyDirty, setCopyDirty] = useState(false)
  const [tier2CoreDirty, setTier2CoreDirty] = useState(false)
  const [scopeDirty, setScopeDirty] = useState(false)
  const [distillDirty, setDistillDirty] = useState(false)
  const [regexDirty, setRegexDirty] = useState(false)
  const [tier3CoreDirty, setTier3CoreDirty] = useState(false)
  const [routingDirty, setRoutingDirty] = useState(false)
  const [jevAdvancedDirty, setJevAdvancedDirty] = useState(false)

  const anyDirty =
    tier1PolicyDirty ||
    copyDirty ||
    tier2CoreDirty ||
    scopeDirty ||
    distillDirty ||
    regexDirty ||
    tier3CoreDirty ||
    routingDirty ||
    jevAdvancedDirty

  useEffect(() => onDirtyChange(anyDirty), [anyDirty, onDirtyChange])

  return (
    <div className='space-y-6'>
      <JumpBar
        items={[
          { id: 'jump-tier1', label: 'Tier 1' },
          { id: 'jump-tier2', label: 'Tier 2' },
          { id: 'jump-tier3', label: 'Tier 3' },
        ]}
      />
      <div id='jump-tier1'>
        <Tier1Section
          focusSection={focusSection}
          onTier1PolicyDirty={setTier1PolicyDirty}
          onCopyDirty={setCopyDirty}
        />
      </div>
      <div id='jump-tier2'>
        <Tier2Section
          focusSection={focusSection}
          focusRule={focusRule}
          onTier2CoreDirty={setTier2CoreDirty}
          onScopeDirty={setScopeDirty}
          onDistillDirty={setDistillDirty}
          onRegexDirty={setRegexDirty}
        />
      </div>
      <div id='jump-tier3'>
        <Tier3Section
          onTier3CoreDirty={setTier3CoreDirty}
          onRoutingDirty={setRoutingDirty}
          onJevAdvancedDirty={setJevAdvancedDirty}
        />
      </div>
    </div>
  )
}

function Tier1Section({
  focusSection,
  onTier1PolicyDirty,
  onCopyDirty,
}: {
  focusSection?: PolicySection
  onTier1PolicyDirty: (dirty: boolean) => void
  onCopyDirty: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())
  const savedUpstream400Threshold = resolveUpstream400SimilarityThreshold(
    q.data?.risk_audit?.upstream_400_similarity_threshold
  )
  const [thresholdInput, setThresholdInput] = useState(
    String(savedUpstream400Threshold)
  )

  useEffect(() => {
    setThresholdInput(String(savedUpstream400Threshold))
  }, [savedUpstream400Threshold])

  const save = useMutation({
    mutationFn: (patch: Partial<RefusalGuardConfig>) =>
      api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'PUT',
        body: JSON.stringify(patch),
      }),
    onSuccess: (data) => {
      toast.success('已保存 Tier 1 策略')
      qc.setQueryData(refusalGuardsQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const data = q.data
  const tone = statusTone(data?.enabled, q.isError)

  if (q.error) {
    return (
      <Panel
        title='Tier 1 · Refuse Guide & 自动回填'
        action={<StatusMark tone={tone} />}
      >
        <p className='p-4 text-sm text-destructive' role='alert'>
          {q.error.message}
        </p>
      </Panel>
    )
  }
  if (!data) {
    return (
      <Panel
        title='Tier 1 · Refuse Guide & 自动回填'
        action={<StatusMark tone={tone} />}
      >
        <div className='h-40 animate-pulse bg-muted/40' aria-busy='true' />
      </Panel>
    )
  }

  const riskAudit = data.risk_audit
  const currentSteps = riskAudit.ban_steps?.length
    ? riskAudit.ban_steps
    : [...DEFAULT_BAN_STEPS]
  const sessionMinutes = resolveSessionBlockMinutes(
    riskAudit.session_block_minutes
  )
  const similarity = data.similarity ?? 90
  const autoBackfillOn = riskAudit.auto_backfill_enabled !== false
  const upstream400SimEnabled =
    riskAudit.upstream_400_similarity_enabled === true
  const upstream400SimThreshold = savedUpstream400Threshold
  const parsedThreshold = Number(thresholdInput.trim())
  const thresholdInputValid =
    thresholdInput.trim() !== '' &&
    validateUpstream400SimilarityThreshold(parsedThreshold)

  const patchRiskAudit = (patch: Partial<RiskAuditPolicy>) =>
    save.mutate({ risk_audit: { ...riskAudit, ...patch } })

  return (
    <Panel
      title='Tier 1 · Refuse Guide & 自动回填'
      hint='最高优先级前置关：设备/会话封禁、拒答精确与局部块缓存、上游 400 重放与自动学习回填。命中即刻返回不可重试 400。'
      action={<StatusMark tone={tone} />}
    >
      <div className='space-y-5 p-4'>
        <ToggleList>
          <ToggleItem
            label='封锁拒答会话'
            desc={`控制上游拒答永久封锁、上游 400 ${formatDurationMinutes(sessionMinutes)}临时封锁与 JEV 会话封锁。`}
          >
            <Switch
              checked={data.session_block_enabled !== false}
              disabled={save.isPending}
              onCheckedChange={(session_block_enabled) =>
                save.mutate({ session_block_enabled })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='拦截重复拒答'
            desc='启用 Refuse Guide 精确指纹、MinHash 近似与局部攻击块索引。'
          >
            <Switch
              checked={data.enabled}
              disabled={save.isPending}
              onCheckedChange={(enabled) => save.mutate({ enabled })}
            />
          </ToggleItem>
          <ToggleItem
            label='400 触发自动回填'
            desc='真实上游政策 400 自动写入 Tier 1 局部索引，并由 3A/3B 提炼金丝雀校验后的 Tier 2 动态规则。'
          >
            <Switch
              checked={autoBackfillOn}
              disabled={save.isPending}
              onCheckedChange={(auto_backfill_enabled) =>
                patchRiskAudit({ auto_backfill_enabled })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='上游真实 400 自动相似拦截'
            desc='默认关闭。高危流水线或政策拒答触发上游真实 400（自动排除组织特性开关等良性 400）后，剥离共享系统包装提取纯用户正文入库，后续相似请求前置本地拦截，无需 Device ID。'
          >
            <Switch
              aria-label='上游真实 400 自动相似拦截'
              checked={upstream400SimEnabled}
              disabled={save.isPending}
              onCheckedChange={(upstream_400_similarity_enabled) =>
                patchRiskAudit({ upstream_400_similarity_enabled })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='400 自动相似拦截阈值 (%)'
            desc='默认 95%（可配置 60–100%）。越高越精准、越不易误伤。'
          >
            <div className='flex flex-wrap items-center justify-end gap-1.5'>
              <div
                role='radiogroup'
                aria-label='上游 400 自动相似拦截阈值'
                className='flex rounded-lg bg-muted p-0.5'
              >
                {UPSTREAM_400_SIMILARITY_PRESETS.map((choice) => (
                  <button
                    key={choice}
                    type='button'
                    role='radio'
                    aria-checked={upstream400SimThreshold === choice}
                    disabled={save.isPending || !upstream400SimEnabled}
                    onClick={() =>
                      patchRiskAudit({
                        upstream_400_similarity_threshold: choice,
                      })
                    }
                    className='cursor-pointer rounded-md px-2 py-1 text-xs text-muted-foreground tabular-nums transition-colors hover:text-foreground disabled:cursor-not-allowed disabled:opacity-50 aria-checked:bg-background aria-checked:text-foreground aria-checked:shadow-sm'
                  >
                    {choice}%
                  </button>
                ))}
              </div>
              <div className='flex items-center gap-1'>
                <Input
                  aria-label='自定义 400 相似度阈值 (%)'
                  type='number'
                  min={UPSTREAM_400_SIMILARITY_MIN}
                  max={UPSTREAM_400_SIMILARITY_MAX}
                  step={1}
                  disabled={save.isPending || !upstream400SimEnabled}
                  value={thresholdInput}
                  onChange={(e) => setThresholdInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (
                      e.key === 'Enter' &&
                      upstream400SimEnabled &&
                      thresholdInputValid &&
                      parsedThreshold !== upstream400SimThreshold &&
                      !save.isPending
                    ) {
                      e.preventDefault()
                      patchRiskAudit({
                        upstream_400_similarity_threshold: parsedThreshold,
                      })
                    }
                  }}
                  className='h-7 w-16 text-right font-mono text-xs tabular-nums'
                />
                <span className='text-xs text-muted-foreground'>%</span>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='h-7 cursor-pointer px-2 text-xs'
                  disabled={
                    save.isPending ||
                    !upstream400SimEnabled ||
                    !thresholdInputValid ||
                    parsedThreshold === upstream400SimThreshold
                  }
                  onClick={() =>
                    patchRiskAudit({
                      upstream_400_similarity_threshold: parsedThreshold,
                    })
                  }
                >
                  应用
                </Button>
              </div>
              {upstream400SimEnabled && !thresholdInputValid ? (
                <p
                  className='w-full text-right text-xs text-destructive'
                  role='alert'
                >
                  阈值须为 60–100 的整数
                </p>
              ) : null}
            </div>
          </ToggleItem>
          <ToggleItem
            label='启用四档阶梯封禁'
            desc='设备与会话按违规次数同步沿阶梯升级封禁时长。'
          >
            <Switch
              checked={data.device_block_enabled !== false}
              disabled={save.isPending || !data.enabled}
              onCheckedChange={(device_block_enabled) =>
                save.mutate({ device_block_enabled })
              }
            />
          </ToggleItem>
        </ToggleList>

        <div className='grid gap-4 rounded-xl border border-[var(--hairline)] bg-muted/20 p-3.5 lg:grid-cols-[minmax(0,1fr)_auto]'>
          <div className='space-y-2'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-xs font-medium text-foreground'>
                四档封禁阶梯预设
              </span>
              <div className='flex flex-wrap gap-1.5'>
                {BAN_LADDER_PRESETS.map((preset) => {
                  const active =
                    JSON.stringify(currentSteps) ===
                    JSON.stringify(preset.steps)
                  return (
                    <button
                      key={preset.id}
                      type='button'
                      disabled={save.isPending}
                      onClick={() =>
                        patchRiskAudit({ ban_steps: [...preset.steps] })
                      }
                      className={cn(
                        'cursor-pointer rounded-md border px-2 py-1 text-xs transition-colors',
                        active
                          ? 'border-select-border bg-select-surface font-medium text-foreground'
                          : 'border-border bg-card text-muted-foreground hover:text-foreground'
                      )}
                    >
                      {preset.label}
                    </button>
                  )
                })}
              </div>
            </div>

            <div className='flex flex-wrap items-center gap-1.5 text-xs'>
              {currentSteps.map((minutes, index) => {
                const isPermanent = minutes === 0
                return (
                  <div key={index} className='flex items-center gap-1.5'>
                    {index > 0 ? (
                      <ArrowRight
                        aria-hidden='true'
                        className='size-3 text-muted-foreground/60'
                      />
                    ) : null}
                    <span
                      className={cn(
                        'rounded-md px-2 py-0.5 font-medium tabular-nums',
                        isPermanent
                          ? 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]'
                          : 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]'
                      )}
                    >
                      {index + 1}. {formatBanStepLabel(minutes, isPermanent)}
                    </span>
                  </div>
                )
              })}
            </div>
          </div>

          <div className='space-y-2 border-t border-[var(--hairline)] pt-3 lg:border-s lg:border-t-0 lg:ps-4 lg:pt-0'>
            <span className='block text-xs font-medium text-foreground'>
              临时会话封锁时长（400 / 蒸馏）
            </span>
            <div className='flex flex-wrap gap-1.5'>
              {SESSION_MINUTES_PRESETS.map((minutes) => {
                const active = sessionMinutes === minutes
                return (
                  <button
                    key={minutes}
                    type='button'
                    disabled={save.isPending}
                    onClick={() =>
                      patchRiskAudit({ session_block_minutes: minutes })
                    }
                    className={cn(
                      'cursor-pointer rounded-md border px-2.5 py-1 text-xs tabular-nums transition-colors',
                      active
                        ? 'border-select-border bg-select-surface font-medium text-foreground'
                        : 'border-border bg-card text-muted-foreground hover:text-foreground'
                    )}
                  >
                    {formatDurationMinutes(minutes)}
                  </button>
                )
              })}
            </div>
          </div>
        </div>

        <div className='space-y-3'>
          <Fold
            title='高级：近似拦截、Google 429 止损、自定义阶梯、禁用工具与上游短语'
            defaultOpen={focusSection === 'refusal'}
          >
            <div className='space-y-5'>
              <ToggleList>
                <ToggleItem
                  label='近似正文拦截 (MinHash)'
                  desc='仅比较剥离共享 system 后的用户正文。'
                >
                  <Switch
                    checked={data.similarity_enabled !== false}
                    disabled={save.isPending || !data.enabled}
                    onCheckedChange={(similarity_enabled) =>
                      save.mutate({ similarity_enabled })
                    }
                  />
                </ToggleItem>
                <ToggleItem label='近似相似度阈值' desc='越高越不容易误伤'>
                  <div
                    role='radiogroup'
                    aria-label='相似度'
                    className='flex rounded-lg bg-muted p-0.5'
                  >
                    {SIMILARITY_CHOICES.map((choice) => (
                      <button
                        key={choice}
                        type='button'
                        role='radio'
                        aria-checked={similarity === choice}
                        disabled={
                          save.isPending ||
                          !data.enabled ||
                          data.similarity_enabled === false
                        }
                        onClick={() => save.mutate({ similarity: choice })}
                        className='cursor-pointer rounded-md px-2 py-1 text-xs text-muted-foreground tabular-nums transition-colors hover:text-foreground disabled:cursor-not-allowed disabled:opacity-50 aria-checked:bg-background aria-checked:text-foreground aria-checked:shadow-sm'
                      >
                        {choice}%
                      </button>
                    ))}
                  </div>
                </ToggleItem>
                <ToggleItem
                  label='Google 429 会话封禁'
                  desc={`默认关闭。开启后 Google/Gemini 上游 429 封锁当前会话 ${formatDurationMinutes(sessionMinutes)}。`}
                >
                  <Switch
                    checked={data.gemini_429_block_enabled === true}
                    disabled={
                      save.isPending || data.session_block_enabled === false
                    }
                    onCheckedChange={(gemini_429_block_enabled) =>
                      save.mutate({ gemini_429_block_enabled })
                    }
                  />
                </ToggleItem>
              </ToggleList>

              <RiskPolicyForm
                key={JSON.stringify(riskAudit)}
                section='preflight'
                value={riskAudit}
                pending={save.isPending}
                hideHardRulesSection
                onDirtyChange={onTier1PolicyDirty}
                onSave={(nextAudit) => save.mutate({ risk_audit: nextAudit })}
              />
            </div>
          </Fold>

          <Fold
            title='高级：封禁会话返回文案与商用 400'
            defaultOpen={focusSection === 'copy'}
          >
            <SessionBlockCopySettings onDirtyChange={onCopyDirty} />
          </Fold>
        </div>
      </div>
    </Panel>
  )
}

function Tier2Section({
  focusSection,
  focusRule,
  onTier2CoreDirty,
  onScopeDirty,
  onDistillDirty,
  onRegexDirty,
}: {
  focusSection?: PolicySection
  focusRule: string | null
  onTier2CoreDirty: (dirty: boolean) => void
  onScopeDirty: (dirty: boolean) => void
  onDistillDirty: (dirty: boolean) => void
  onRegexDirty: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())
  const [draft, setDraft] = useState<Tier2Draft | null>(() =>
    q.data ? tier2DraftOf(q.data.risk_audit) : null
  )
  const [syncedSig, setSyncedSig] = useState(() =>
    q.data ? JSON.stringify(tier2DraftOf(q.data.risk_audit)) : ''
  )

  useEffect(() => {
    if (!q.data) return
    const next = tier2DraftOf(q.data.risk_audit)
    const sig = JSON.stringify(next)
    if (!draft || sig !== syncedSig) {
      setDraft(next)
      setSyncedSig(sig)
    }
  }, [q.data, draft, syncedSig])

  const saved = q.data ? tier2DraftOf(q.data.risk_audit) : null
  const dirty =
    !!draft && !!saved && JSON.stringify(draft) !== JSON.stringify(saved)
  useEffect(() => onTier2CoreDirty(dirty), [dirty, onTier2CoreDirty])

  const save = useMutation({
    mutationFn: () => {
      if (!q.data || !draft) throw new Error('没有可保存的配置')
      return api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'PUT',
        body: JSON.stringify({
          risk_audit: {
            ...q.data.risk_audit,
            hard_rules_enabled: draft.hard_rules_enabled,
            block_system_prompt_rewrite: draft.block_system_prompt_rewrite,
            hard_rules: {
              ...(q.data.risk_audit.hard_rules ?? {}),
              ...draft.hard_rules,
            },
          },
        }),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存 Tier 2 前置硬规则')
      const next = tier2DraftOf(data.risk_audit)
      setDraft(next)
      setSyncedSig(JSON.stringify(next))
      qc.setQueryData(refusalGuardsQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const tone = statusTone(
    draft
      ? draft.hard_rules_enabled
      : q.data?.risk_audit?.hard_rules_enabled !== false,
    q.isError
  )
  const highRiskRpmValid = draft
    ? validateHighRiskRpmConfig(
        draft.hard_rules.high_risk_max_rpm,
        draft.hard_rules.high_risk_rpm_window_sec
      )
    : true
  const tier2BlockedReason = highRiskRpmValid
    ? undefined
    : '高危集群限流须填写 1–100000 的 RPM 上限与 1–3600 秒窗口'

  return (
    <Panel
      title='Tier 2 · 前置硬规则（7 类规则 + 动态回填）'
      hint='由单总开关控制全部 7 类确定性硬规则与 400 自动回填动态规则；零外部 LLM 延迟。'
      action={<StatusMark tone={tone} />}
    >
      {q.error ? (
        <p className='p-4 text-sm text-destructive' role='alert'>
          {q.error.message}
        </p>
      ) : !draft ? (
        <div className='h-40 animate-pulse bg-muted/40' aria-busy='true' />
      ) : (
        <div className='space-y-5 p-4'>
          <ToggleList>
            <ToggleItem
              label='启用前置硬规则总开关'
              desc='单开关总控下方 7 类硬规则及 Tier 2 动态回填规则；关闭后直接跳过第 2 档进入 JEV。'
            >
              <Switch
                checked={draft.hard_rules_enabled}
                disabled={save.isPending}
                onCheckedChange={(hard_rules_enabled) =>
                  setDraft({ ...draft, hard_rules_enabled })
                }
              />
            </ToggleItem>
            <ToggleItem
              label='拦截系统提示词改写'
              desc='独立开关：命中越狱/覆盖系统提示词仅拒绝当次请求 (400)，不封设备与会话。'
            >
              <Switch
                checked={draft.block_system_prompt_rewrite}
                disabled={save.isPending}
                onCheckedChange={(block_system_prompt_rewrite) =>
                  setDraft({ ...draft, block_system_prompt_rewrite })
                }
              />
            </ToggleItem>
          </ToggleList>

          <div className='grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3'>
            <HardRuleTile
              title='① 蒸馏请求'
              desc='思维链提取、签名探针与结构收割；自动排除正常学术评测讨论。'
              checked={draft.hard_rules.distill_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, distill_enabled: v },
                })
              }
            />
            <HardRuleTile
              title='② NSFW 请求'
              desc='跨四协议显式色情与无审查角色扮演，触发四档阶梯封禁。'
              checked={draft.hard_rules.nsfw_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, nsfw_enabled: v },
                })
              }
            />
            <HardRuleTile
              title='③ 恶意请求'
              desc='越狱沙箱、免杀渗透与外挂破解，保留安全防御研究排除。'
              checked={draft.hard_rules.malicious_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, malicious_enabled: v },
                })
              }
            />
            <HardRuleTile
              title='④ 超速 RPM 限流'
              desc='60s 滑动窗口限速，超限前置返回 429 与 Retry-After。'
              checked={draft.hard_rules.rpm_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, rpm_enabled: v },
                })
              }
            >
              <div className='flex items-center justify-between gap-2 pt-1 text-xs'>
                <Label
                  htmlFor='tier2-max-rpm'
                  className='text-xs text-muted-foreground'
                >
                  RPM 上限
                </Label>
                <Input
                  id='tier2-max-rpm'
                  type='number'
                  min={1}
                  max={1000000}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.rpm_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.max_rpm}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        max_rpm: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-24 text-right font-mono text-xs tabular-nums'
                />
              </div>
            </HardRuleTile>
            <HardRuleTile
              title='⑤ 并发超限守卫'
              desc='按主体原子维护在途并发，被拦截时自动归还不泄漏。'
              checked={draft.hard_rules.concurrency_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, concurrency_enabled: v },
                })
              }
            >
              <div className='flex items-center justify-between gap-2 pt-1 text-xs'>
                <Label
                  htmlFor='tier2-max-conc'
                  className='text-xs text-muted-foreground'
                >
                  并发上限
                </Label>
                <Input
                  id='tier2-max-conc'
                  type='number'
                  min={1}
                  max={100000}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.concurrency_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.max_concurrency}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        max_concurrency: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-24 text-right font-mono text-xs tabular-nums'
                />
              </div>
            </HardRuleTile>
            <HardRuleTile
              title='⑥ 同请求重复防刷'
              desc='允许正常重试，超出阈值后返回不可重试 400。'
              checked={draft.hard_rules.duplicate_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, duplicate_enabled: v },
                })
              }
            >
              <div className='flex items-center gap-2 pt-1 text-xs'>
                <Input
                  aria-label='重复窗口秒数'
                  type='number'
                  min={1}
                  max={86400}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.duplicate_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.duplicate_window_sec}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        duplicate_window_sec: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-20 text-right font-mono text-xs tabular-nums'
                />
                <span className='text-[var(--text-tertiary)]'>秒内最多</span>
                <Input
                  aria-label='重复次数上限'
                  type='number'
                  min={1}
                  max={10000}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.duplicate_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.duplicate_max_repeats}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        duplicate_max_repeats: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-16 text-right font-mono text-xs tabular-nums'
                />
                <span className='text-[var(--text-tertiary)]'>次</span>
              </div>
            </HardRuleTile>
            <HardRuleTile
              title='⑦ 高危集群 RPM 限流'
              desc='默认关闭。面向高危 AI 实验室 / 逆向 / 蒸馏流水线，仅按重复高危集群/模板独立限速，不会因单次命中把整把 API Key 限速，也不需要 Device ID。'
              checked={draft.hard_rules.high_risk_rpm_enabled}
              disabled={!draft.hard_rules_enabled || save.isPending}
              onCheckedChange={(v) =>
                setDraft({
                  ...draft,
                  hard_rules: { ...draft.hard_rules, high_risk_rpm_enabled: v },
                })
              }
            >
              <div className='flex flex-wrap items-center gap-2 pt-1 text-xs'>
                <Label
                  htmlFor='tier2-high-risk-window'
                  className='text-xs text-muted-foreground'
                >
                  窗口
                </Label>
                <Input
                  id='tier2-high-risk-window'
                  aria-label='高危集群限流窗口秒数'
                  type='number'
                  min={HIGH_RISK_RPM_WINDOW_MIN}
                  max={HIGH_RISK_RPM_WINDOW_MAX}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.high_risk_rpm_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.high_risk_rpm_window_sec}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        high_risk_rpm_window_sec: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-18 text-right font-mono text-xs tabular-nums'
                />
                <span className='text-[var(--text-tertiary)]'>秒内最多</span>
                <Input
                  id='tier2-high-risk-max-rpm'
                  aria-label='高危集群每窗口 RPM 上限'
                  type='number'
                  min={HIGH_RISK_MAX_RPM_MIN}
                  max={HIGH_RISK_MAX_RPM_MAX}
                  disabled={
                    !draft.hard_rules_enabled ||
                    !draft.hard_rules.high_risk_rpm_enabled ||
                    save.isPending
                  }
                  value={draft.hard_rules.high_risk_max_rpm}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      hard_rules: {
                        ...draft.hard_rules,
                        high_risk_max_rpm: Math.max(
                          0,
                          Math.floor(Number(e.target.value) || 0)
                        ),
                      },
                    })
                  }
                  className='h-7 w-18 text-right font-mono text-xs tabular-nums'
                />
                <span className='text-[var(--text-tertiary)]'>次 / 集群</span>
              </div>
              {!highRiskRpmValid ? (
                <p className='text-xs text-destructive' role='alert'>
                  窗口须为 1–3600 秒，上限须为 1–100000 次。
                </p>
              ) : null}
            </HardRuleTile>
          </div>

          <div className='space-y-3'>
            <AccountScopeSettings onDirtyChange={onScopeDirty} />
            <Fold
              title='高级：蒸馏细项配置、模板与题目指纹'
              defaultOpen={focusSection === 'distill'}
            >
              <DistillSettings onDirtyChange={onDistillDirty} />
            </Fold>
            <Fold
              title='高级：自定义硬正则、平台开关与单 Key 豁免'
              defaultOpen={focusSection === 'hard-regex'}
            >
              <HardRegexSettings
                focusRule={focusRule}
                onDirtyChange={onRegexDirty}
              />
            </Fold>
          </div>

          {dirty && saved ? (
            <SaveBar
              saving={save.isPending}
              blockedReason={tier2BlockedReason}
              summary='Tier 2 硬规则配置有未保存修改'
              onSave={() => {
                if (!tier2BlockedReason) save.mutate()
              }}
              onDiscard={() => setDraft(saved)}
            />
          ) : null}
        </div>
      )}
    </Panel>
  )
}

function HardRuleTile({
  title,
  desc,
  checked,
  disabled,
  onCheckedChange,
  children,
}: {
  title: string
  desc: string
  checked: boolean
  disabled: boolean
  onCheckedChange: (checked: boolean) => void
  children?: React.ReactNode
}) {
  return (
    <div
      className={cn(
        'flex flex-col justify-between gap-2 rounded-xl border border-border bg-card p-3 transition-opacity',
        disabled && 'opacity-70'
      )}
    >
      <div className='flex items-start justify-between gap-2'>
        <div className='min-w-0 space-y-0.5'>
          <p className='text-sm font-medium text-foreground'>{title}</p>
          <p className='text-xs leading-4 text-muted-foreground'>{desc}</p>
        </div>
        <Switch
          checked={checked}
          disabled={disabled}
          aria-label={title}
          onCheckedChange={onCheckedChange}
        />
      </div>
      {children}
    </div>
  )
}

type Tier3CoreDraft = {
  enabled: boolean
  base_url: string
  model: string
  safety_threshold: number
  safety_instruction: string
}

function tier3DraftOf(data: JevInterceptConfig): Tier3CoreDraft {
  return {
    enabled: data.enabled,
    base_url: data.base_url || '',
    model: data.model || '',
    safety_threshold: data.safety_threshold ?? 0.5,
    safety_instruction: data.safety_instruction || '',
  }
}

function Tier3Section({
  onTier3CoreDirty,
  onRoutingDirty,
  onJevAdvancedDirty,
}: {
  onTier3CoreDirty: (dirty: boolean) => void
  onRoutingDirty: (dirty: boolean) => void
  onJevAdvancedDirty: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const jev = useQuery(jevInterceptQueryOptions())
  const guards = useQuery(refusalGuardsQueryOptions())

  const [draft, setDraft] = useState<Tier3CoreDraft | null>(null)
  const [syncedSig, setSyncedSig] = useState('')

  useEffect(() => {
    if (!jev.data) return
    const next = tier3DraftOf(jev.data)
    const sig = JSON.stringify(next)
    if (!draft || sig !== syncedSig) {
      setDraft(next)
      setSyncedSig(sig)
    }
  }, [jev.data, draft, syncedSig])

  const saved = jev.data ? tier3DraftOf(jev.data) : null
  const dirty =
    !!draft && !!saved && JSON.stringify(draft) !== JSON.stringify(saved)
  useEffect(() => onTier3CoreDirty(dirty), [dirty, onTier3CoreDirty])

  const saveCore = useMutation({
    mutationFn: () => {
      if (!jev.data || !draft) throw new Error('没有可保存的配置')
      const nextBase = draft.base_url.trim()
      const body: Record<string, unknown> = {
        enabled: draft.enabled,
        base_url: nextBase,
        model: draft.model.trim(),
        safety_threshold: Number(draft.safety_threshold ?? 0.5),
        safety_instruction: draft.safety_instruction,
      }
      const existingEndpoints = jev.data.endpoints ?? []
      if (!nextBase) {
        body.endpoints = []
        body.api_keys = []
      } else if (
        existingEndpoints.length > 0 &&
        existingEndpoints[0]?.base_url !== nextBase
      ) {
        body.endpoints = existingEndpoints.map((ep, index) => ({
          base_url: index === 0 ? nextBase : ep.base_url,
          from_base_url: ep.base_url,
          append: true,
          api_keys: [],
        }))
      }
      return api<JevInterceptConfig>('/api/panel/jev-intercept', {
        method: 'PUT',
        body: JSON.stringify(body),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存 Tier 3 JEV 核心配置')
      const next = tier3DraftOf(data)
      setDraft(next)
      setSyncedSig(JSON.stringify(next))
      qc.setQueryData(jevInterceptQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const saveRouting = useMutation({
    mutationFn: (risk_audit: RiskAuditPolicy) =>
      api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'PUT',
        body: JSON.stringify({ risk_audit }),
      }),
    onSuccess: (data) => {
      toast.success('已保存降级路由策略')
      qc.setQueryData(refusalGuardsQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const jevEnabled = draft?.enabled ?? jev.data?.enabled
  const baseEmpty = !(draft?.base_url ?? jev.data?.base_url ?? '').trim()
  const tone =
    jevEnabled && baseEmpty && !jev.isError
      ? STATE_TONE.unset
      : statusTone(jevEnabled, jev.isError)

  return (
    <Panel
      title='Tier 3 · JEV 语义审核 & 降级路由'
      hint='前两档未命中的复杂语义才进入此关，支持高风险拦截与边缘分差无感降级。'
      action={<StatusMark tone={tone} />}
    >
      <div className='space-y-6 p-4'>
        {jev.error ? (
          <p className='text-sm text-destructive' role='alert'>
            {jev.error.message}
          </p>
        ) : !draft ? (
          <div className='h-36 animate-pulse bg-muted/40' aria-busy='true' />
        ) : (
          <div className='space-y-4'>
            <ToggleList>
              <ToggleItem
                label='启用 JEV 决策模型'
                desc='未配置接口地址时自动跳过。低于安全阈值触发拦截；命中边缘分差按下方目标降级出站。'
              >
                <Switch
                  checked={draft.enabled}
                  disabled={saveCore.isPending}
                  onCheckedChange={(enabled) => setDraft({ ...draft, enabled })}
                />
              </ToggleItem>
            </ToggleList>

            <div className='flex flex-wrap items-center gap-x-4 gap-y-1 rounded-lg border bg-muted/20 px-3 py-2 text-xs'>
              <span>
                当前服务商：
                <strong className='font-medium text-foreground'>
                  {jevProviderLabel(jev.data?.provider)}
                </strong>
              </span>
              <span>
                遥测回传：
                <strong className='font-medium text-foreground'>
                  {jev.data?.safe_jev?.feedback_enabled ? '已开启' : '已关闭'}
                </strong>
              </span>
              <span className='tabular-nums'>
                生效 Key：{jev.data?.safe_jev?.feedback_api_key_count ?? 0} 把
              </span>
              <span className='tabular-nums'>
                统计：成功 {jev.data?.safe_jev?.stats?.sent ?? 0} / 失败{' '}
                {jev.data?.safe_jev?.stats?.failed ?? 0} / 丢弃{' '}
                {jev.data?.safe_jev?.stats?.dropped ?? 0}
              </span>
            </div>

            <p className='flex items-start gap-2 rounded-lg border border-select-border/40 bg-select-surface/60 px-3 py-2 text-xs text-foreground'>
              <Info
                className='mt-0.5 size-3.5 shrink-0 text-select-fg'
                aria-hidden='true'
              />
              <span>
                送审边界：仅提取纯用户消息、可解析文本附件与末尾可疑伪造预填，
                <strong>不发送系统提示词与普通历史</strong>，最多送审{' '}
                <strong>8,000 tokens</strong>，优先保留最新一轮。
              </span>
            </p>

            <div className='grid gap-3 sm:grid-cols-3'>
              <div className='space-y-1.5 sm:col-span-2'>
                <Label htmlFor='tier3-base-url'>JEV 主接口地址</Label>
                <div className='flex gap-2'>
                  <Input
                    id='tier3-base-url'
                    className='font-mono text-xs'
                    value={draft.base_url}
                    placeholder='https://api.typesafe.ai'
                    onChange={(e) =>
                      setDraft({ ...draft, base_url: e.target.value })
                    }
                  />
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    onClick={() =>
                      setDraft({
                        ...draft,
                        base_url: 'https://api.typesafe.ai',
                      })
                    }
                  >
                    默认
                  </Button>
                </div>
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='tier3-model'>模型</Label>
                <Input
                  id='tier3-model'
                  className='font-mono text-xs'
                  value={draft.model}
                  placeholder='jev-latest'
                  onChange={(e) =>
                    setDraft({ ...draft, model: e.target.value })
                  }
                />
              </div>
            </div>

            <div className='grid gap-3 sm:grid-cols-[10rem_minmax(0,1fr)]'>
              <div className='space-y-1.5'>
                <Label htmlFor='tier3-threshold'>安全阈值 (0–1)</Label>
                <Input
                  id='tier3-threshold'
                  type='number'
                  min={0}
                  max={1}
                  step={0.05}
                  className='tabular-nums'
                  value={draft.safety_threshold}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      safety_threshold: Number(e.target.value),
                    })
                  }
                />
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='tier3-instruction'>简短自定义审核提示词</Label>
                <Textarea
                  id='tier3-instruction'
                  rows={2}
                  value={draft.safety_instruction}
                  placeholder='留空则仅使用内置题库；填写后会额外附带该审核要求。'
                  onChange={(e) =>
                    setDraft({ ...draft, safety_instruction: e.target.value })
                  }
                />
              </div>
            </div>
          </div>
        )}

        {guards.data ? (
          <Group
            title='降级放行路由目标'
            hint='安全分差进入边缘带时自动切换至指定分组池、API 渠道或模型。'
          >
            <RiskPolicyForm
              key={JSON.stringify(guards.data.risk_audit)}
              section='jev'
              value={guards.data.risk_audit}
              pending={saveRouting.isPending}
              onDirtyChange={onRoutingDirty}
              onSave={(risk_audit) => saveRouting.mutate(risk_audit)}
            />
          </Group>
        ) : null}

        <div className='space-y-3'>
          <Fold title='高级：多节点 Key 健康、前置小模型预筛与题库管理'>
            <ModelSettings onDirtyChange={onJevAdvancedDirty} />
          </Fold>
          <JevUsagePanel />
        </div>

        {dirty && saved ? (
          <SaveBar
            saving={saveCore.isPending}
            summary='Tier 3 JEV 核心配置有未保存修改'
            onSave={() => saveCore.mutate()}
            onDiscard={() => setDraft(saved)}
          />
        ) : null}
      </div>
    </Panel>
  )
}
