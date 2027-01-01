import { useEffect, useId, useMemo, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type {
  ClientSystemPolicy,
  PromptMaskMode,
  SchedulerPool,
  ServiceTierPolicy,
  SystemPromptMode,
  SystemPromptPreset,
  ThinkingSignatureReplaceMode,
} from '@/types/panel-pools'
import {
  AlertTriangle,
  Info,
  Lock,
  Save,
  ShieldCheck,
  ShieldOff,
  Sparkles,
  Zap,
} from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Progress } from '@/components/ui/progress'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import {
  ZeroInjectConfirmDialog,
  ZeroInjectNotice,
} from '@/features/system/zero-inject-warning'
import { updateSchedulerPool } from './api'
import { PoolModelSelector } from './pool-model-selector'
import {
  CLIENT_SYSTEM_POLICY_LABELS,
  isPromptLockedProvider,
  NODE_TYPE_LABELS,
  PROMPT_MASK_MODE_LABELS,
  normalizePoolAllowedModelsList,
  normalizePoolPromptPreset,
  normalizePromptMaskMode,
  normalizeServiceTierPolicy,
  normalizeThinkingSignatureReplaceMode,
  PROVIDER_SCOPE_LABELS,
  SERVICE_TIER_POLICY_LABELS,
  shouldResetPoolDraft,
  SYSTEM_PROMPT_MAX_BYTES,
  SYSTEM_PROMPT_PRESET_LABELS,
  THINKING_SIGNATURE_REPLACE_MODE_LABELS,
  utf8ByteLength,
  validatePoolPromptPolicy,
} from './pool-rules'
import { SCHEDULER_POOLS_KEY, schedulerPoolDetailKey } from './queries'

type PromptSnapshot = {
  mode: SystemPromptMode
  preset: SystemPromptPreset
  text: string
  clientPolicy: ClientSystemPolicy
  promptMaskMode: PromptMaskMode
  thinkingSignatureReplaceMode: ThinkingSignatureReplaceMode
  serviceTierPolicy: ServiceTierPolicy
  allowedModels: string[]
}

function promptSnapshotFromPool(
  pool: SchedulerPool,
  locked: boolean
): PromptSnapshot {
  const mode = locked ? 'passthrough' : pool.system_prompt_mode
  const isOpenAi = pool.provider_scope === 'openai'
  return {
    mode,
    preset: normalizePoolPromptPreset(pool.system_prompt_preset),
    text: locked ? '' : pool.system_prompt_text || '',
    clientPolicy: pool.client_system_policy || 'prepend_pool',
    promptMaskMode: locked
      ? 'off'
      : normalizePromptMaskMode(pool.prompt_mask_mode),
    thinkingSignatureReplaceMode:
      locked || mode !== 'zero_inject'
        ? 'inherit'
        : normalizeThinkingSignatureReplaceMode(
            pool.thinking_signature_replace_mode
          ),
    serviceTierPolicy: isOpenAi
      ? normalizeServiceTierPolicy(pool.service_tier_policy)
      : 'follow_client',
    allowedModels: normalizePoolAllowedModelsList(pool.allowed_models),
  }
}

const MODE_CARDS: Array<{
  mode: SystemPromptMode
  title: string
  subtitle: string
  detail: string
  highlight?: 'official' | 'zero'
}> = [
  {
    mode: 'official',
    title: '官方提示词',
    subtitle: 'official · 统一官方人设注入',
    detail:
      '对本池 Anthropic 节点按所选官方预设注入（official_full 完整官方提示词 / official 默认仅身份），cli-node 与 CRAG 语义统一。',
    highlight: 'official',
  },
  {
    mode: 'zero_inject',
    title: '0注入',
    subtitle: 'zero_inject · 不注入系统块，原样透传业务 system',
    detail:
      '剥离全部内置系统提示词与官方身份块，原样保留调用方业务 system。必须使用 Setup Token / Cookie 换票，且封号率极高。',
    highlight: 'zero',
  },
  {
    mode: 'override',
    title: '自定义覆写',
    subtitle: 'override · 池级自定义正文',
    detail:
      '使用下方自定义正文覆盖内置人设，并按 client_system_policy 决定与客户端 system 的合并顺序。',
  },
  {
    mode: 'append',
    title: '尾部追加',
    subtitle: 'append · 保 Prompt Cache 前缀',
    detail:
      '恒定在原有/客户端 system 末尾追加自定义文本块，最大程度保留前缀缓存命中。',
  },
  {
    mode: 'passthrough',
    title: '原样透传',
    subtitle: 'passthrough · 不追加不剥离',
    detail: '不对请求 system 做池级改写，交由上游或内核默认行为处理。',
  },
  {
    mode: 'inherit_global',
    title: '继承全局',
    subtitle: 'inherit_global · 跟随 /system 全局默认',
    detail: '无池级显式覆盖，回落至全局「system提示词」页面配置。',
  },
]

export function PoolPromptTab({
  pool,
  onDirtyChange,
}: {
  pool: SchedulerPool
  onDirtyChange?: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const radioGroupName = useId()
  const locked = isPromptLockedProvider(pool.provider_scope)

  const [baseline, setBaseline] = useState<PromptSnapshot>(() =>
    promptSnapshotFromPool(pool, locked)
  )
  const [mode, setMode] = useState<SystemPromptMode>(() => baseline.mode)
  const [preset, setPreset] = useState<SystemPromptPreset>(
    () => baseline.preset
  )
  const [text, setText] = useState(() => baseline.text)
  const [clientPolicy, setClientPolicy] = useState<ClientSystemPolicy>(
    () => baseline.clientPolicy
  )
  const [promptMaskMode, setPromptMaskMode] = useState<PromptMaskMode>(
    () => baseline.promptMaskMode
  )
  const [thinkingSignatureReplaceMode, setThinkingSignatureReplaceMode] =
    useState<ThinkingSignatureReplaceMode>(
      () => baseline.thinkingSignatureReplaceMode
    )
  const [serviceTierPolicy, setServiceTierPolicy] = useState<ServiceTierPolicy>(
    () => baseline.serviceTierPolicy
  )
  const [allowedModels, setAllowedModels] = useState<string[]>(
    () => baseline.allowedModels
  )
  const [zeroConfirmOpen, setZeroConfirmOpen] = useState(false)

  const isOpenAi = pool.provider_scope === 'openai'
  const allowedModelsDirty =
    allowedModels.join('\0') !== baseline.allowedModels.join('\0')
  const serviceTierDirty =
    isOpenAi && serviceTierPolicy !== baseline.serviceTierPolicy

  const effectiveThinkingSigMode: ThinkingSignatureReplaceMode =
    mode === 'zero_inject' ? thinkingSignatureReplaceMode : 'inherit'

  const dirty = locked
    ? allowedModelsDirty || serviceTierDirty
    : allowedModelsDirty ||
      mode !== baseline.mode ||
      preset !== baseline.preset ||
      promptMaskMode !== baseline.promptMaskMode ||
      effectiveThinkingSigMode !== baseline.thinkingSignatureReplaceMode ||
      (mode === 'override' || mode === 'append'
        ? text !== baseline.text
        : false) ||
      (mode === 'override' && clientPolicy !== baseline.clientPolicy)

  const syncedPoolId = useRef(pool.id)
  useEffect(() => {
    if (
      !shouldResetPoolDraft({
        dirty,
        syncedPoolId: syncedPoolId.current,
        nextPoolId: pool.id,
      })
    ) {
      return
    }
    syncedPoolId.current = pool.id
    const next = promptSnapshotFromPool(pool, locked)
    setBaseline(next)
    setMode(next.mode)
    setPreset(next.preset)
    setText(next.text)
    setClientPolicy(next.clientPolicy)
    setPromptMaskMode(next.promptMaskMode)
    setThinkingSignatureReplaceMode(next.thinkingSignatureReplaceMode)
    setServiceTierPolicy(next.serviceTierPolicy)
    setAllowedModels(next.allowedModels)
  }, [pool, locked, dirty])

  useEffect(() => {
    onDirtyChange?.(dirty)
  }, [dirty, onDirtyChange])

  useEffect(() => {
    return () => onDirtyChange?.(false)
  }, [onDirtyChange])

  const bytes = utf8ByteLength(text)
  const bytePct = Math.min(
    100,
    Math.round((bytes / SYSTEM_PROMPT_MAX_BYTES) * 100)
  )
  const validation = validatePoolPromptPolicy({
    provider_scope: pool.provider_scope,
    system_prompt_mode: mode,
    system_prompt_text: text,
  })

  const saveMut = useMutation({
    mutationFn: (submitted: PromptSnapshot) =>
      updateSchedulerPool(pool.id, {
        allowed_models: submitted.allowedModels,
        ...(isOpenAi
          ? { service_tier_policy: submitted.serviceTierPolicy }
          : {}),
        ...(locked
          ? {}
          : {
              system_prompt_mode: submitted.mode,
              system_prompt_preset: submitted.preset,
              system_prompt_text:
                submitted.mode === 'override' || submitted.mode === 'append'
                  ? submitted.text
                  : '',
              client_system_policy: submitted.clientPolicy,
              prompt_mask_mode: submitted.promptMaskMode,
              thinking_signature_replace_mode:
                submitted.mode === 'zero_inject'
                  ? submitted.thinkingSignatureReplaceMode
                  : 'inherit',
            }),
      }),
    onSuccess: async (savedPool, submitted) => {
      toast.success('池级模型与提示词策略已保存并热生效')
      const next =
        savedPool?.id === pool.id
          ? promptSnapshotFromPool(savedPool, locked)
          : submitted
      syncedPoolId.current = pool.id
      setBaseline(submitted)
      setText((prev) => (prev === submitted.text ? next.text : prev))
      setAllowedModels((prev) =>
        prev.join('\0') === submitted.allowedModels.join('\0')
          ? next.allowedModels
          : prev
      )
      setServiceTierPolicy((prev) =>
        prev === submitted.serviceTierPolicy ? next.serviceTierPolicy : prev
      )
      if (savedPool?.id === pool.id) {
        qc.setQueryData(schedulerPoolDetailKey(pool.id), savedPool)
      }
      await Promise.all([
        qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
        qc.invalidateQueries({
          queryKey: schedulerPoolDetailKey(pool.id),
        }),
      ])
    },
    onError: (err: Error) => toast.error(err.message),
  })

  const buildSnapshot = (): PromptSnapshot => ({
    mode: locked ? 'passthrough' : mode,
    preset,
    text: locked ? '' : mode === 'override' || mode === 'append' ? text : '',
    clientPolicy,
    promptMaskMode: locked ? 'off' : promptMaskMode,
    thinkingSignatureReplaceMode:
      locked || mode !== 'zero_inject'
        ? 'inherit'
        : thinkingSignatureReplaceMode,
    serviceTierPolicy: isOpenAi ? serviceTierPolicy : 'follow_client',
    allowedModels: [...allowedModels],
  })

  const { anthropicMembers, nonAnthropicMembers } = useMemo(() => {
    const members = (pool.members || []).filter((m) => m.enabled !== false)
    const anth = members.filter(
      (m) =>
        m.node_type === 'claude_vm' ||
        (m.node_type === 'api_endpoint' &&
          (m.protocol === 'anthropic' || m.provider === 'anthropic'))
    )
    const other = members.filter((m) => !anth.includes(m))
    return { anthropicMembers: anth, nonAnthropicMembers: other }
  }, [pool.members])

  if (locked) {
    return (
      <div className='space-y-4'>
        <PoolModelSelector
          value={allowedModels}
          onChange={setAllowedModels}
          providerScope={pool.provider_scope}
          disabled={saveMut.isPending}
        />
        {isOpenAi ? (
          <div className='space-y-3 rounded-lg border bg-card p-4'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <Label
                htmlFor='pool-service-tier-policy'
                className='flex items-center gap-1.5 text-sm font-medium'
              >
                <Zap className='size-4 text-amber-500' />
                推理速度（service_tier）
              </Label>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {serviceTierPolicy}
              </Badge>
            </div>
            <Select
              value={serviceTierPolicy}
              onValueChange={(v) =>
                setServiceTierPolicy(normalizeServiceTierPolicy(v))
              }
              disabled={saveMut.isPending}
            >
              <SelectTrigger
                id='pool-service-tier-policy'
                className='w-full sm:w-72'
              >
                <SelectValue
                  placeholder={SERVICE_TIER_POLICY_LABELS[serviceTierPolicy]}
                />
              </SelectTrigger>
              <SelectContent>
                {(
                  Object.keys(SERVICE_TIER_POLICY_LABELS) as ServiceTierPolicy[]
                ).map((policy) => (
                  <SelectItem key={policy} value={policy}>
                    {SERVICE_TIER_POLICY_LABELS[policy]}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <p className='text-xs text-muted-foreground'>
              控制本 OpenAI / Codex 分组池的出站{' '}
              <code className='font-mono'>service_tier</code>
              ：HTTP 流式、非流式及 WebSocket 每次{' '}
              <code className='font-mono'>response.create</code>{' '}
              均执行同一策略；跨池溢出/重试按最终命中的池重新判断。保存后对新请求热生效，已有生成不中断；如客户端保持长连接，新帧将自动生效。
            </p>
            {serviceTierPolicy === 'force_fast' ? (
              <Alert className='border-amber-300 bg-amber-50/70 dark:border-amber-800 dark:bg-amber-950/30'>
                <AlertTriangle className='size-4 text-amber-600' />
                <AlertTitle>强制 Fast 会消耗更多账号额度与积分</AlertTitle>
                <AlertDescription className='pt-1 text-xs'>
                  <p>
                    开启后，即使客户端未指定 Fast 或传入{' '}
                    <code className='font-mono'>default</code> /{' '}
                    <code className='font-mono'>auto</code> /{' '}
                    <code className='font-mono'>flex</code>
                    ，网关也会对支持的模型与端点统一写入{' '}
                    <code className='font-mono'>
                      service_tier: &quot;priority&quot;
                    </code>
                    ，会显著加快配额与积分消耗（通常约 2×）。模型或端点不支持
                    Fast 时会自动回退到标准档并记入请求日志。
                  </p>
                </AlertDescription>
              </Alert>
            ) : serviceTierPolicy === 'force_standard' ? (
              <Alert className='border-border bg-muted/40'>
                <Info className='size-4' />
                <AlertTitle>强制 Standard（标准档）</AlertTitle>
                <AlertDescription className='pt-1 text-xs'>
                  <p>
                    即使客户端显式传入{' '}
                    <code className='font-mono'>priority</code> /{' '}
                    <code className='font-mono'>fast</code> 或使用{' '}
                    <code className='font-mono'>-fast</code>{' '}
                    别名，也会按基模型和标准档出站与计价，便于控制额度消耗。
                  </p>
                </AlertDescription>
              </Alert>
            ) : null}
          </div>
        ) : null}
        <Alert className='border-border bg-muted/40'>
          <Lock className='size-4' />
          <AlertTitle>
            OpenAI / Google 分组池不使用 System Prompt 注入（恒透传）
          </AlertTitle>
          <AlertDescription className='space-y-1.5 pt-1'>
            <p>
              当前分组池 Provider 为{' '}
              <strong>{PROVIDER_SCOPE_LABELS[pool.provider_scope]}</strong>
              。按照架构锁定规范，池级 System Prompt 注入严格仅限 Anthropic
              平台；本池后端强制锁定{' '}
              <code className='font-mono'>
                system_prompt_mode = &apos;passthrough&apos;
              </code>
              ，所有请求保持原生透传，专注权重等级、双级粘性与密钥池隔离调度。
            </p>
          </AlertDescription>
        </Alert>
        <div className='flex items-center justify-end gap-2'>
          <Button
            type='button'
            size='sm'
            disabled={!dirty || saveMut.isPending}
            loading={saveMut.isPending}
            onClick={() => saveMut.mutate(buildSnapshot())}
          >
            <Save className='size-3.5' />
            保存模型策略
          </Button>
        </div>
      </div>
    )
  }

  return (
    <div className='space-y-5'>
      <PoolModelSelector
        value={allowedModels}
        onChange={setAllowedModels}
        providerScope={pool.provider_scope}
        disabled={saveMut.isPending}
      />

      {pool.provider_scope === 'mixed' || pool.provider_scope === 'api' ? (
        <Alert>
          <Info className='size-4' />
          <AlertTitle>仅对池内 Anthropic 节点生效</AlertTitle>
          <AlertDescription>
            当前为 {PROVIDER_SCOPE_LABELS[pool.provider_scope]} 分组池：下列
            System Prompt 策略仅对路由至 Anthropic 节点（Claude VM 或 Anthropic
            协议 API 渠道）的请求生效；落到 OpenAI / Google
            节点的请求恒定原样透传。
          </AlertDescription>
        </Alert>
      ) : null}

      <fieldset className='space-y-2.5'>
        <legend className='text-sm font-semibold'>
          选择 Anthropic 池级 System Prompt 策略（6 选 1）
        </legend>
        <div
          role='radiogroup'
          aria-label='System Prompt 策略模式'
          className='grid gap-3 sm:grid-cols-2 lg:grid-cols-3'
        >
          {MODE_CARDS.map((card) => {
            const active = mode === card.mode
            const itemId = `${radioGroupName}-prompt-mode-${card.mode}`
            return (
              <label
                key={card.mode}
                htmlFor={itemId}
                className={cn(
                  'relative flex cursor-pointer flex-col gap-1.5 rounded-xl border p-3.5 text-left transition-all has-focus-visible:border-ring has-focus-visible:ring-[3px] has-focus-visible:ring-ring/50',
                  active
                    ? card.highlight === 'official'
                      ? 'border-emerald-500 bg-emerald-500/10 ring-1 ring-emerald-500/40'
                      : card.highlight === 'zero'
                        ? 'border-amber-500 bg-amber-500/10 ring-1 ring-amber-500/40'
                        : 'border-primary bg-primary/5 ring-1 ring-primary/30'
                    : 'border-border bg-card hover:border-primary/40 hover:bg-muted/30'
                )}
              >
                <input
                  type='radio'
                  name={radioGroupName}
                  id={itemId}
                  value={card.mode}
                  checked={active}
                  onChange={() => setMode(card.mode)}
                  className='sr-only'
                />
                <div className='flex items-center justify-between gap-2'>
                  <span className='inline-flex items-center gap-1.5 text-sm font-semibold'>
                    {card.highlight === 'official' ? (
                      <ShieldCheck
                        className='size-4 text-emerald-600 dark:text-emerald-400'
                        aria-hidden='true'
                      />
                    ) : card.highlight === 'zero' ? (
                      <ShieldOff
                        className='size-4 text-amber-600 dark:text-amber-400'
                        aria-hidden='true'
                      />
                    ) : card.mode === 'override' ? (
                      <Sparkles
                        className='size-4 text-purple-600 dark:text-purple-400'
                        aria-hidden='true'
                      />
                    ) : null}
                    {card.title}
                  </span>
                  {active ? (
                    <Badge variant='default' className='text-[10px]'>
                      当前选中
                    </Badge>
                  ) : null}
                </div>
                <span className='font-mono text-[11px] text-muted-foreground'>
                  {card.subtitle}
                </span>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {card.detail}
                </p>
              </label>
            )
          })}
        </div>
      </fieldset>

      {mode === 'zero_inject' ? (
        <div className='space-y-3'>
          <ZeroInjectNotice />
          <section className='space-y-3 rounded-xl border bg-card p-4'>
            <div className='space-y-1'>
              <Label htmlFor='pool-zero-inject-thinking-sig-select'>
                0 注入思考签名替换（thinking_signature_replace_mode）
              </Label>
              <p className='text-xs text-muted-foreground'>
                仅在 0 注入模式下生效，复用「设置 → Anthropic →
                思考指纹库」中的指纹。选「本池开启」时即使全局开关关闭也会随机替换入站思考签名；选「本池关闭」时强制不替换；默认「跟随全局」。
              </p>
            </div>
            <Select
              value={thinkingSignatureReplaceMode}
              disabled={saveMut.isPending}
              onValueChange={(v) =>
                setThinkingSignatureReplaceMode(
                  v as ThinkingSignatureReplaceMode
                )
              }
            >
              <SelectTrigger
                id='pool-zero-inject-thinking-sig-select'
                className='max-w-md'
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {(['inherit', 'on', 'off'] as const).map((m) => (
                  <SelectItem key={m} value={m}>
                    {THINKING_SIGNATURE_REPLACE_MODE_LABELS[m]}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </section>
        </div>
      ) : null}

      {mode === 'official' ? (
        <section className='space-y-2 rounded-xl border bg-card p-4'>
          <Label htmlFor='prompt-preset-select'>
            官方人设预设（system_prompt_preset）
          </Label>
          <Select
            value={preset}
            onValueChange={(v) => setPreset(v as SystemPromptPreset)}
          >
            <SelectTrigger id='prompt-preset-select' className='max-w-sm'>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {(['official_full', 'official'] as const).map((p) => (
                <SelectItem key={p} value={p}>
                  {SYSTEM_PROMPT_PRESET_LABELS[p]}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <p className='text-xs text-muted-foreground'>
            统一作用于本池内的 cli-node、CRAG 与 Anthropic API 节点：
            official_full 注入完整官方提示词；official
            默认仅含计费头与官方身份句（可按 /system 开关按需扩展）。
          </p>
        </section>
      ) : null}

      {mode === 'override' || mode === 'append' ? (
        <section className='space-y-4 rounded-xl border bg-card p-4'>
          <div className='space-y-2'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <Label htmlFor='prompt-body-textarea'>
                {mode === 'override' ? '自定义覆写正文' : '尾部追加正文'}
              </Label>
              <span
                className={cn(
                  'font-mono text-xs tabular-nums',
                  bytes > SYSTEM_PROMPT_MAX_BYTES
                    ? 'font-semibold text-destructive'
                    : bytes > SYSTEM_PROMPT_MAX_BYTES * 0.85
                      ? 'text-[color:var(--status-warn)]'
                      : 'text-muted-foreground'
                )}
              >
                {bytes.toLocaleString()} /{' '}
                {SYSTEM_PROMPT_MAX_BYTES.toLocaleString()} 字节（{bytePct}% · 64
                KiB 上限）
              </span>
            </div>
            <Progress
              value={bytePct}
              aria-label='提示词字节配额'
              aria-valuetext={`${bytes.toLocaleString()} / ${SYSTEM_PROMPT_MAX_BYTES.toLocaleString()} 字节（${bytePct}%）`}
              className='h-1.5'
            />
            <Textarea
              id='prompt-body-textarea'
              rows={8}
              value={text}
              onChange={(e) => setText(e.target.value)}
              aria-invalid={!validation.ok ? 'true' : 'false'}
              aria-describedby={
                !validation.ok && validation.message
                  ? 'prompt-body-error'
                  : undefined
              }
              placeholder={
                mode === 'override'
                  ? '输入用于覆盖内置人设的完整 System Prompt 正文…'
                  : '输入追加在客户端 system 尾部的约束/说明文本…'
              }
              className='[field-sizing:content] max-h-96 min-h-40 w-full font-mono text-xs leading-5'
            />
            {!validation.ok && validation.message ? (
              <p
                id='prompt-body-error'
                role='alert'
                className='text-xs text-destructive'
              >
                {validation.message}
              </p>
            ) : null}
          </div>

          {mode === 'override' ? (
            <fieldset className='space-y-2 border-t pt-3'>
              <legend className='text-xs font-semibold'>
                客户端自带 system 合并策略（仅 override 模式显示）
              </legend>
              <div
                role='radiogroup'
                aria-label='客户端 system 合并策略'
                className='grid gap-2 sm:grid-cols-3'
              >
                {(
                  ['prepend_pool', 'append_pool', 'replace_client'] as const
                ).map((pol) => {
                  const selected = clientPolicy === pol
                  const polId = `${radioGroupName}-client-${pol}`
                  return (
                    <label
                      key={pol}
                      htmlFor={polId}
                      className={cn(
                        'relative cursor-pointer rounded-lg border px-3 py-2 text-left text-xs transition-colors has-focus-visible:border-ring has-focus-visible:ring-[3px] has-focus-visible:ring-ring/50',
                        selected
                          ? 'border-primary bg-primary/5 font-medium text-foreground'
                          : 'border-border bg-background text-muted-foreground hover:border-primary/40'
                      )}
                    >
                      <input
                        type='radio'
                        name={`${radioGroupName}-client`}
                        id={polId}
                        value={pol}
                        checked={selected}
                        onChange={() => setClientPolicy(pol)}
                        className='sr-only'
                      />
                      {CLIENT_SYSTEM_POLICY_LABELS[pol]}
                    </label>
                  )
                })}
              </div>
            </fieldset>
          ) : (
            <p className='text-xs text-muted-foreground'>
              尾部追加模式恒定在原有/客户端 system 末尾追加文本块，最大程度保留
              Prompt Cache 前缀字节命中。
            </p>
          )}
        </section>
      ) : null}

      <section className='space-y-3 rounded-xl border bg-card p-4'>
        <div className='space-y-1'>
          <Label htmlFor='pool-prompt-mask-select'>
            回包提示词遮蔽与注入 Token 扣除（prompt_mask_mode）
          </Label>
          <p className='text-xs text-muted-foreground'>
            优先级：官方 Claude Code 透传豁免 &gt; 池成员覆盖 &gt; 池策略 &gt;
            单槽覆盖 &gt; /system
            全局开关。开启后隐藏回传中的系统提示词片段并扣除注入 Token 计费。
          </p>
        </div>
        <Select
          value={promptMaskMode}
          disabled={saveMut.isPending}
          onValueChange={(v) => setPromptMaskMode(v as PromptMaskMode)}
        >
          <SelectTrigger id='pool-prompt-mask-select' className='max-w-md'>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {(['inherit', 'on', 'off'] as const).map((m) => (
              <SelectItem key={m} value={m}>
                {PROMPT_MASK_MODE_LABELS[m]}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </section>

      <section className='space-y-2 rounded-xl border bg-muted/20 p-4'>
        <div className='flex items-center justify-between gap-2'>
          <h4 className='text-xs font-semibold'>生效 Anthropic 成员预览</h4>
          <span className='text-xs text-muted-foreground tabular-nums'>
            共 {anthropicMembers.length} 个启用中的 Anthropic 节点受此策略影响
          </span>
        </div>
        {anthropicMembers.length === 0 ? (
          <p className='text-xs text-muted-foreground'>
            本池尚未添加启用中的 Anthropic 节点（Claude VM 或 Anthropic API
            渠道）。
          </p>
        ) : (
          <div className='flex flex-wrap gap-1.5'>
            {anthropicMembers.map((m) => (
              <Badge
                key={`${m.node_type}:${m.node_id}`}
                variant='secondary'
                className='font-mono text-xs'
              >
                {m.name || m.node_id}
              </Badge>
            ))}
          </div>
        )}
        {nonAnthropicMembers.length > 0 ? (
          <p className='text-[11px] text-muted-foreground'>
            池内另有 {nonAnthropicMembers.length} 个非 Anthropic 节点（
            {nonAnthropicMembers
              .slice(0, 5)
              .map(
                (m) =>
                  `${m.name || m.node_id} [${NODE_TYPE_LABELS[m.node_type]}]`
              )
              .join('、')}
            {nonAnthropicMembers.length > 5 ? '…' : ''}
            ），这些节点始终原样透传，不受本页策略影响。
          </p>
        ) : null}
      </section>

      <div className='flex items-center justify-end gap-2'>
        <Button
          type='button'
          size='sm'
          disabled={!dirty || !validation.ok || saveMut.isPending}
          loading={saveMut.isPending}
          onClick={() => {
            if (mode === 'zero_inject') {
              setZeroConfirmOpen(true)
              return
            }
            saveMut.mutate(buildSnapshot())
          }}
        >
          <Save className='size-3.5' />
          保存模型与 Prompt 策略
        </Button>
      </div>

      <ZeroInjectConfirmDialog
        open={zeroConfirmOpen}
        onOpenChange={setZeroConfirmOpen}
        confirmLabel='已知晓风险，确认保存'
        onConfirm={() => saveMut.mutate(buildSnapshot())}
      />
    </div>
  )
}
