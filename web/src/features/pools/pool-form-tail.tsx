import type { ComponentType, ReactNode, RefObject } from 'react'
import type {
  ClientSystemPolicy,
  IntraTierStrategy,
  PromptMaskMode,
  SchedulerPoolDraft,
  SessionOverflowPolicy,
  SystemPromptMode,
  SystemPromptPreset,
  ThinkingSignatureReplaceMode,
} from '@/types/panel-pools'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  ZeroInjectConfirmDialog,
  ZeroInjectNotice,
} from '@/features/system/zero-inject-warning'
import {
  CLIENT_SYSTEM_POLICY_LABELS,
  INTRA_TIER_STRATEGY_LABELS,
  MACHINE_TTL_MAX_SECONDS,
  MACHINE_TTL_MIN_SECONDS,
  POOL_LOCKED_DEFAULTS,
  PROMPT_MASK_MODE_LABELS,
  PROVIDER_SCOPE_LABELS,
  SESSION_OVERFLOW_POLICY_LABELS,
  SESSION_TTL_MAX_SECONDS,
  SESSION_TTL_MIN_SECONDS,
  SYSTEM_PROMPT_MAX_BYTES,
  SYSTEM_PROMPT_MODE_LABELS,
  SYSTEM_PROMPT_PRESET_LABELS,
  THINKING_SIGNATURE_REPLACE_MODE_LABELS,
} from './pool-rules'
import { TtlDurationInput } from './ttl-input'

const PROMPT_MODES: SystemPromptMode[] = [
  'official',
  'zero_inject',
  'override',
  'append',
  'passthrough',
  'inherit_global',
]
const PROMPT_PRESETS = ['official_full', 'official'] as const
const CLIENT_POLICIES = [
  'prepend_pool',
  'append_pool',
  'replace_client',
] as const
const MASK_MODES = ['inherit', 'on', 'off'] as const
const INTRA_STRATEGIES = [
  'inherit',
  'balanced',
  'fill',
  'cache_first',
  'ordered',
  'least_inflight_swrr',
] as const
const OVERFLOW_POLICIES = [
  'spill_immediately',
  'wait_then_spill',
  'strict',
] as const

type SelectFieldProps<T extends string> = {
  id: string
  label: string
  value: T
  disabled?: boolean
  options: readonly T[]
  labels: Record<T, string>
  onValueChange: (v: T) => void
  className?: string
}

type NumKey =
  | 'sort_order'
  | 'session_busy_wait_ms'
  | 'session_queue_max'
  | 'session_queue_timeout_ms'

export function PoolFormTail({
  mode,
  draft,
  pending,
  promptLocked,
  promptValidation,
  promptBytes,
  showPromptError,
  promptTextRef,
  lockIcon,
  SelectField,
  setPromptTouched,
  setDraft,
  numTexts,
  setNumTexts,
  numInputProps,
  parseClampedInt,
  zeroConfirmOpen,
  setZeroConfirmOpen,
  onZeroConfirm,
}: {
  mode: 'create' | 'edit'
  draft: SchedulerPoolDraft
  pending: boolean
  promptLocked: boolean
  promptValidation: { ok: boolean; message?: string }
  promptBytes: number
  showPromptError: boolean
  promptTextRef: RefObject<HTMLTextAreaElement | null>
  lockIcon: ReactNode
  SelectField: <T extends string>(props: SelectFieldProps<T>) => ReactNode
  setPromptTouched: (v: boolean) => void
  setDraft: (
    next:
      SchedulerPoolDraft | ((prev: SchedulerPoolDraft) => SchedulerPoolDraft)
  ) => void
  numTexts: Record<NumKey, string>
  setNumTexts: (
    fn: (prev: Record<NumKey, string>) => Record<NumKey, string>
  ) => void
  numInputProps: (key: NumKey) => {
    value: string
    onChange: (e: { target: { value: string } }) => void
    onBlur: () => void
  }
  parseClampedInt: (
    raw: string,
    spec: readonly [number, number, number]
  ) => number
  zeroConfirmOpen: boolean
  setZeroConfirmOpen: (open: boolean) => void
  onZeroConfirm: () => void
}) {
  const S = SelectField as ComponentType<SelectFieldProps<string>>

  return (
    <>
      <fieldset className='space-y-3 rounded-lg border p-3'>
        <legend className='text-xs font-medium'>System Prompt 策略</legend>
        {promptLocked ? (
          <div className='flex justify-end'>
            <Badge variant='outline' className='gap-1 text-muted-foreground'>
              {lockIcon}
              已锁定透传
            </Badge>
          </div>
        ) : null}
        {promptLocked ? (
          <div
            role='note'
            className='flex gap-3 rounded-lg border bg-card px-4 py-3 text-sm text-card-foreground'
          >
            {lockIcon}
            <div className='space-y-1'>
              <div className='font-medium tracking-tight'>
                OpenAI / Google 分组池不使用 System Prompt 注入（恒透传）
              </div>
              <div className='text-muted-foreground'>
                当前选择为 {PROVIDER_SCOPE_LABELS[draft.provider_scope]}
                ，后端强制锁定{' '}
                <code className='font-mono'>
                  system_prompt_mode = &apos;passthrough&apos;
                </code>
                ，不做池级 system 改写。
              </div>
            </div>
          </div>
        ) : (
          <div className='space-y-3'>
            {draft.provider_scope === 'mixed' ||
            draft.provider_scope === 'api' ? (
              <p className='text-xs text-muted-foreground'>
                提示：混合 / API 池的 System Prompt 策略仅对路由至 Anthropic
                节点的请求生效，OpenAI / Google 节点恒定原样透传。
              </p>
            ) : null}
            <div className='grid gap-3 max-md:grid-cols-[minmax(0,1fr)] sm:grid-cols-2'>
              <div className='space-y-1.5'>
                <S
                  id='pool-form-prompt-mode'
                  label='策略模式'
                  value={draft.system_prompt_mode}
                  disabled={pending}
                  options={PROMPT_MODES}
                  labels={SYSTEM_PROMPT_MODE_LABELS}
                  onValueChange={(v) =>
                    setDraft((prev) => ({
                      ...prev,
                      system_prompt_mode: v as SystemPromptMode,
                    }))
                  }
                />
                {draft.system_prompt_mode === 'inherit_global' ? (
                  <p className='text-[11px] text-muted-foreground'>
                    使用虚拟机/系统管理中的全局提示词版本；仅选显式池策略时才按本池配置覆写。
                  </p>
                ) : null}
              </div>
              {draft.system_prompt_mode === 'official' ? (
                <S
                  id='pool-form-prompt-preset'
                  label='官方预设'
                  value={draft.system_prompt_preset}
                  disabled={pending}
                  options={PROMPT_PRESETS}
                  labels={SYSTEM_PROMPT_PRESET_LABELS}
                  onValueChange={(v) =>
                    setDraft((prev) => ({
                      ...prev,
                      system_prompt_preset: v as SystemPromptPreset,
                    }))
                  }
                />
              ) : null}
              {draft.system_prompt_mode === 'override' ? (
                <S
                  id='pool-form-client-policy'
                  label='客户端 system 合并方式'
                  value={draft.client_system_policy}
                  disabled={pending}
                  options={CLIENT_POLICIES}
                  labels={CLIENT_SYSTEM_POLICY_LABELS}
                  onValueChange={(v) =>
                    setDraft((prev) => ({
                      ...prev,
                      client_system_policy: v as ClientSystemPolicy,
                    }))
                  }
                />
              ) : null}
              <S
                id='pool-form-prompt-mask'
                label='回包提示词遮蔽与计费扣除（池成员 > 池级 > 槽位 > /system 全局）'
                value={draft.prompt_mask_mode}
                disabled={pending}
                options={MASK_MODES}
                labels={PROMPT_MASK_MODE_LABELS}
                className='sm:col-span-2'
                onValueChange={(v) =>
                  setDraft((prev) => ({
                    ...prev,
                    prompt_mask_mode: v as PromptMaskMode,
                  }))
                }
              />
            </div>
            {draft.system_prompt_mode === 'zero_inject' ? (
              <div className='space-y-3'>
                <ZeroInjectNotice />
                <div className='space-y-1.5'>
                  <S
                    id='pool-form-thinking-sig-replace'
                    label='0 注入思考签名替换（thinking_signature_replace_mode）'
                    value={draft.thinking_signature_replace_mode}
                    disabled={pending}
                    options={MASK_MODES}
                    labels={THINKING_SIGNATURE_REPLACE_MODE_LABELS}
                    onValueChange={(v) =>
                      setDraft((prev) => ({
                        ...prev,
                        thinking_signature_replace_mode:
                          v as ThinkingSignatureReplaceMode,
                      }))
                    }
                  />
                  <p className='text-[11px] text-muted-foreground'>
                    仅在 0 注入模式下生效，复用全局「设置 → Anthropic →
                    思考指纹库」。选「本池开启」时即使全局开关关闭也会生效；选「本池关闭」时强制不替换。
                  </p>
                </div>
              </div>
            ) : null}
            {draft.system_prompt_mode === 'override' ||
            draft.system_prompt_mode === 'append' ? (
              <div className='space-y-1.5'>
                <div className='flex items-center justify-between text-xs'>
                  <Label htmlFor='pool-form-prompt-text'>提示词正文</Label>
                  <span
                    className={`font-mono tabular-nums ${
                      promptBytes > SYSTEM_PROMPT_MAX_BYTES
                        ? 'font-semibold text-destructive'
                        : 'text-muted-foreground'
                    }`}
                  >
                    {promptBytes.toLocaleString()} /{' '}
                    {SYSTEM_PROMPT_MAX_BYTES.toLocaleString()} B (64 KiB)
                  </span>
                </div>
                <Textarea
                  ref={promptTextRef}
                  id='pool-form-prompt-text'
                  rows={4}
                  className='[field-sizing:content] max-h-64 min-h-24 w-full'
                  disabled={pending}
                  aria-invalid={showPromptError ? 'true' : 'false'}
                  aria-describedby={
                    showPromptError && promptValidation.message
                      ? 'pool-form-prompt-error'
                      : undefined
                  }
                  placeholder='输入作用于本池 Anthropic 节点的 System Prompt 正文…'
                  value={draft.system_prompt_text}
                  onBlur={() => setPromptTouched(true)}
                  onChange={(e) =>
                    setDraft((prev) => ({
                      ...prev,
                      system_prompt_text: e.target.value,
                    }))
                  }
                />
                {showPromptError && promptValidation.message ? (
                  <p
                    id='pool-form-prompt-error'
                    className='text-xs text-destructive'
                  >
                    {promptValidation.message}
                  </p>
                ) : null}
              </div>
            ) : null}
          </div>
        )}
      </fieldset>

      <section className='space-y-3 rounded-lg border p-3'>
        <div className='text-sm font-medium'>
          粘性、溢出与成员独占参数（v4 锁定默认值）
        </div>
        <div className='grid gap-3 max-md:grid-cols-[minmax(0,1fr)] sm:grid-cols-2'>
          <div className='space-y-1.5 sm:col-span-2'>
            <Label htmlFor='pool-form-machine-ttl'>
              设备粘性 TTL（默认 7 天）
            </Label>
            <TtlDurationInput
              id='pool-form-machine-ttl'
              seconds={draft.machine_ttl_seconds}
              minSeconds={MACHINE_TTL_MIN_SECONDS}
              maxSeconds={MACHINE_TTL_MAX_SECONDS}
              preferredUnit='days'
              presets={[86400, 259200, 604800, 1209600, 2592000]}
              disabled={pending}
              onChange={(machine_ttl_seconds) =>
                setDraft((prev) => ({ ...prev, machine_ttl_seconds }))
              }
            />
          </div>
          <div className='space-y-1.5 sm:col-span-2'>
            <Label htmlFor='pool-form-session-ttl'>
              会话粘性 TTL（默认 24 小时）
            </Label>
            <TtlDurationInput
              id='pool-form-session-ttl'
              seconds={draft.session_ttl_seconds}
              minSeconds={SESSION_TTL_MIN_SECONDS}
              maxSeconds={SESSION_TTL_MAX_SECONDS}
              preferredUnit='hours'
              presets={[3600, 21600, 86400, 259200, 604800]}
              disabled={pending}
              onChange={(session_ttl_seconds) =>
                setDraft((prev) => ({ ...prev, session_ttl_seconds }))
              }
            />
          </div>
          <S
            id='pool-form-intra-strategy'
            label='同优先级调度策略'
            value={draft.intra_tier_strategy}
            disabled={pending}
            options={INTRA_STRATEGIES}
            labels={INTRA_TIER_STRATEGY_LABELS}
            onValueChange={(v) =>
              setDraft((prev) => ({
                ...prev,
                intra_tier_strategy: v as IntraTierStrategy,
              }))
            }
          />
          <div className='space-y-1.5 sm:col-span-2'>
            <Label htmlFor='pool-form-idle-first-window'>
              会话空闲窗口（秒，0–86400，0
              关闭）。空闲会话不占执行位；缓存优先策略下，新会话会先避开窗口内刚用过的账号
            </Label>
            <Input
              id='pool-form-idle-first-window'
              type='number'
              min={0}
              max={86400}
              step={1}
              disabled={pending}
              placeholder='留空跟随全局（默认 300 秒）'
              value={
                draft.unbound_idle_first_window_seconds == null
                  ? ''
                  : String(draft.unbound_idle_first_window_seconds)
              }
              onChange={(e) => {
                const raw = e.target.value.trim()
                setDraft((prev) => ({
                  ...prev,
                  unbound_idle_first_window_seconds:
                    raw === ''
                      ? null
                      : Math.min(
                          86400,
                          Math.max(0, Math.trunc(Number(raw) || 0))
                        ),
                }))
              }}
            />
          </div>
          <S
            id='pool-form-overflow'
            label='场景 C 单机占满溢出策略'
            value={draft.session_overflow_policy}
            disabled={pending}
            options={OVERFLOW_POLICIES}
            labels={SESSION_OVERFLOW_POLICY_LABELS}
            onValueChange={(v) => {
              const policy = v as SessionOverflowPolicy
              const nextBusy =
                policy === 'spill_immediately'
                  ? 0
                  : parseClampedInt(numTexts.session_busy_wait_ms, [
                      0,
                      30000,
                      POOL_LOCKED_DEFAULTS.session_busy_wait_ms,
                    ]) || POOL_LOCKED_DEFAULTS.session_busy_wait_ms
              setNumTexts((prev) => ({
                ...prev,
                session_busy_wait_ms: String(nextBusy),
              }))
              setDraft((prev) => ({
                ...prev,
                session_overflow_policy: policy,
                session_busy_wait_ms: nextBusy,
              }))
            }}
          />
          <div className='space-y-1.5'>
            <Label htmlFor='pool-form-busy-wait'>单机占满等待上限 (ms)</Label>
            <Input
              id='pool-form-busy-wait'
              type='number'
              min={0}
              max={30000}
              step={500}
              disabled={
                pending || draft.session_overflow_policy === 'spill_immediately'
              }
              {...numInputProps('session_busy_wait_ms')}
              value={
                draft.session_overflow_policy === 'spill_immediately'
                  ? '0'
                  : numTexts.session_busy_wait_ms
              }
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='pool-form-gate-max'>
              SessionGate 队列深度（默认{' '}
              {POOL_LOCKED_DEFAULTS.session_queue_max}）
            </Label>
            <Input
              id='pool-form-gate-max'
              type='number'
              min={1}
              max={128}
              disabled={pending}
              {...numInputProps('session_queue_max')}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='pool-form-gate-timeout'>
              SessionGate 等待超时 ms（默认{' '}
              {POOL_LOCKED_DEFAULTS.session_queue_timeout_ms}）
            </Label>
            <Input
              id='pool-form-gate-timeout'
              type='number'
              min={1000}
              max={300000}
              step={1000}
              disabled={pending}
              {...numInputProps('session_queue_timeout_ms')}
            />
          </div>
        </div>

        <div className='flex items-center justify-between gap-4 rounded-md border bg-muted/20 px-3 py-2.5'>
          <div>
            <Label htmlFor='pool-form-exclusive'>
              成员独占（exclusive_members）
            </Label>
            <p className='text-xs text-muted-foreground'>
              默认关闭（false），允许 Anthropic CRAG VM 跨不同 Prompt
              池复用并在添加时给出风控警告（D1）；开启后本池成员不可再加入其他池。
            </p>
          </div>
          <Switch
            id='pool-form-exclusive'
            checked={draft.exclusive_members}
            disabled={pending}
            onCheckedChange={(exclusive_members) =>
              setDraft((prev) => ({ ...prev, exclusive_members }))
            }
          />
        </div>

        <div className='flex items-center justify-between gap-4 rounded-md border bg-muted/20 px-3 py-2.5'>
          <div>
            <Label htmlFor='pool-form-enabled'>启用该分组池</Label>
            <p className='text-xs text-muted-foreground'>
              停用后绑定该池的严格密钥将 Fail-Closed 返回 403，不会放宽到全局。
            </p>
          </div>
          <Switch
            id='pool-form-enabled'
            checked={draft.enabled}
            disabled={pending}
            onCheckedChange={(enabled) =>
              setDraft((prev) => ({ ...prev, enabled }))
            }
          />
        </div>
      </section>

      <ZeroInjectConfirmDialog
        open={zeroConfirmOpen}
        onOpenChange={setZeroConfirmOpen}
        confirmLabel={
          mode === 'create' ? '已知晓风险，确认创建' : '已知晓风险，确认保存'
        }
        onConfirm={onZeroConfirm}
      />
    </>
  )
}
