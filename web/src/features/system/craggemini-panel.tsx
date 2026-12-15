import { useEffect, useState } from 'react'
import {
  ArrowDown,
  ArrowUp,
  Check,
  Copy,
  Filter,
  Layers,
  Plus,
  RotateCcw,
  ShieldCheck,
  Sparkles,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { PREVIEW_CALLER_SYSTEM, estimateTokens } from '@/lib/persona-template'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  CRAGGEMINI_RULE_MAX_COUNT,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT,
  CRAGGEMINI_SYSTEM_PROMPT_TAG_RE,
  DEFAULT_GEMINI_WAF_CONFIG,
  applyCragGeminiPreviewRules,
  buildGoogleRawJsonPayload,
  canonicalizeCragGeminiSystemPromptTagInput,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundModeFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiRuleProblem,
  cragGeminiSystemPlacementFromCompat,
  cragGeminiSystemPromptRulesFromCompat,
  cragGeminiSystemPromptTagFromCompat,
  createEmptyCragGeminiRule,
  isReservedCragGeminiSystemPromptTag,
  type CragGeminiInboundSystemMode,
  type CragGeminiPersona,
  type CragGeminiSystemPlacement,
  type CragGeminiSystemPromptRule,
  type GeminiWafCatalog,
  type GeminiWafPreviewRequest,
  type GeminiWafPreviewResponse,
  type GeminiWafSanitizerConfig,
} from './google-prompt'
import { GoogleWafSanitizerPanel } from './google-waf-panel'
import { RawJsonDisclosure } from './raw-json-panel'
import { SlidingTabs } from './sliding-tabs'

type Compat = Record<string, unknown>

const GOOGLE_MODE_OPTIONS: readonly {
  value: CragGeminiPersona
  label: string
  description: string
}[] = [
  {
    value: 'official_full',
    label: '官方提示词',
    description: '保留官方基础提示词，追加全局与调用方 system',
  },
  {
    value: 'zero',
    label: '0注入',
    description:
      '不注入官方提示词；全部系统提示词经 WAF 清洗后写入 custom agent 系统提示词',
  },
]

const INBOUND_MODE_OPTIONS: readonly {
  value: CragGeminiInboundSystemMode
  label: string
  shortLabel: string
  description: string
}[] = [
  {
    value: 'default',
    label: '默认保留',
    shortLabel: '默认',
    description: '保留各 CLI 请求传入的用户系统提示词，交由下方落位通道处理。',
  },
  {
    value: 'strict_pure',
    label: '严格纯净模式',
    shortLabel: '严格纯净',
    description:
      '纯净剥离所有 CLI 入站系统提示词（仅保留 Google 基础策略或全局提示词），同时覆盖落位通道。',
  },
  {
    value: 'keyword_replace',
    label: '关键字匹配替换/移除',
    shortLabel: '关键字过滤',
    description:
      '按规则改写或移除命中内容后保留，仅作用于请求的 system 提示词，不影响用户或工具消息。',
  },
]

const SYSTEM_PLACEMENT_OPTIONS: readonly {
  value: CragGeminiSystemPlacement
  label: string
  shortLabel: string
  description: string
}[] = [
  {
    value: 'contents',
    label: '首条用户消息内嵌（contents · 默认）',
    shortLabel: 'contents 内嵌',
    description:
      '默认策略：经 WAF 净化后以内嵌 <system_prompt>（可自定义标签）放入首条用户消息前部，保持官方 systemInstruction 纯净；首轮超 190 KB 或 compact 自动回退 .systemPrompt.append。',
  },
  {
    value: 'system_prompt_append',
    label: '系统提示词追加（.systemPrompt.append）',
    shortLabel: '.systemPrompt.append',
    description:
      '写入 .systemPrompt.append，兼容旧行为且支持最大 4 MB；全局系统提示词与调用方 system 均保留在系统提示词槽位。',
  },
]

type GoogleLayer = {
  id: string
  label: string
  placement: string
  tone: string
  text: string
  highlighted?: boolean
}

function GooglePromptPreview({
  mode,
  globalPrompt,
  inboundMode,
  placement,
  rules,
  systemPromptTag,
}: {
  mode: CragGeminiPersona
  globalPrompt: string
  inboundMode: CragGeminiInboundSystemMode
  placement: CragGeminiSystemPlacement
  rules: readonly CragGeminiSystemPromptRule[]
  systemPromptTag: string
}) {
  const [withCaller, setWithCaller] = useState(true)
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(false), 1600)
    return () => window.clearTimeout(timer)
  }, [copied])

  const isZero = mode === 'zero'
  const effectiveInboundMode: CragGeminiInboundSystemMode = isZero
    ? 'default'
    : inboundMode
  const trimmedGlobal = globalPrompt.trim()
  const layers: GoogleLayer[] = []
  const effectiveContents =
    !isZero &&
    effectiveInboundMode !== 'strict_pure' &&
    placement === 'contents'

  if (mode === 'official_full') {
    layers.push({
      id: 'google_official',
      label: '官方提示词',
      placement: effectiveContents
        ? 'systemInstruction · 锁定原样'
        : 'system · 锁定原样',
      tone: 'bg-ok-1 text-ok-5 border-ok-2/60 dark:bg-ok-1/70',
      text: '保留 Google 官方系统提示词与工作区规则原样出站。',
    })
  }
  if (trimmedGlobal) {
    layers.push({
      id: 'google_global',
      label: '全局系统提示词',
      placement: isZero
        ? 'custom agent 系统提示词 · 前置（WAF 后）'
        : effectiveContents
          ? '.systemPrompt.append · 全局保留'
          : 'system · 追加',
      tone: 'bg-select-surface text-select-fg border-select-border/40',
      text: globalPrompt,
    })
  }
  const filteredCaller =
    effectiveInboundMode === 'keyword_replace'
      ? applyCragGeminiPreviewRules(PREVIEW_CALLER_SYSTEM, rules)
      : PREVIEW_CALLER_SYSTEM
  const callerRemovedByRules =
    withCaller &&
    effectiveInboundMode === 'keyword_replace' &&
    filteredCaller.trim() === ''

  if (
    withCaller &&
    effectiveInboundMode !== 'strict_pure' &&
    !callerRemovedByRules
  ) {
    layers.push({
      id: 'caller_system',
      label: '调用方提示词',
      placement: isZero
        ? 'custom agent 系统提示词 · 直通（WAF 后）'
        : effectiveContents
          ? effectiveInboundMode === 'keyword_replace'
            ? 'contents[0] · 首条用户消息前部（规则过滤 + WAF 后）'
            : 'contents[0] · 首条用户消息前部（WAF 后）'
          : effectiveInboundMode === 'keyword_replace'
            ? 'system · 规则过滤（仅作用于 system）'
            : 'system · 追加',
      tone: 'bg-caution-1 text-caution-5 border-caution-2/60 dark:bg-caution-1/75',
      text: effectiveContents
        ? `<${systemPromptTag}>\n${filteredCaller}\n</${systemPromptTag}>`
        : filteredCaller,
      highlighted: true,
    })
  }

  const plain = layers.map((layer) => layer.text).join('\n\n')
  const totalTokens = estimateTokens(plain)
  const inboundOption = INBOUND_MODE_OPTIONS.find(
    (opt) => opt.value === effectiveInboundMode
  )
  const enabledRuleCount = rules.filter((r) => r.enabled).length

  return (
    <div className='flex flex-col overflow-hidden rounded-2xl border border-border/75 bg-card'>
      <div className='space-y-3 border-b border-border/60 px-5 py-4'>
        <div className='flex flex-wrap items-center gap-2'>
          <Layers className='size-4 text-primary' aria-hidden />
          <h3 className='text-base font-semibold tracking-tight'>出站预览</h3>
          <Badge variant='secondary' className='font-normal'>
            {mode === 'zero' ? '0注入' : '官方提示词'}
          </Badge>
          {effectiveInboundMode !== 'default' && inboundOption ? (
            <Badge variant='outline' className='font-normal'>
              {inboundOption.shortLabel}
            </Badge>
          ) : null}
          {effectiveContents ? (
            <Badge
              variant='outline'
              data-testid='google-placement-preview-badge'
              className='font-normal'
            >
              contents 内嵌
            </Badge>
          ) : null}
          <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
            {layers.length} 层
          </span>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
            aria-label='复制 Google 提示词预览'
            disabled={!plain}
            onClick={() => {
              void navigator.clipboard.writeText(plain)
              setCopied(true)
              toast.success('已复制')
            }}
          >
            {copied ? (
              <Check className='size-3.5 text-primary' aria-hidden />
            ) : (
              <Copy className='size-3.5' aria-hidden />
            )}
            {copied ? '已复制' : '复制预览'}
          </Button>
        </div>

        <div className='flex items-center justify-end'>
          <label className='flex cursor-pointer items-center gap-2 text-xs text-muted-foreground'>
            <Switch
              aria-label='显示调用方示例（仅预览）'
              checked={withCaller}
              onCheckedChange={setWithCaller}
            />
            <span>调用方示例</span>
          </label>
        </div>
      </div>

      <div className='min-h-60 flex-1 space-y-4 px-5 py-4'>
        {isZero ? (
          <div
            data-testid='google-zero-callout'
            className='animate-prompt-pane-in rounded-xl border border-ok-2/70 bg-ok-1/45 px-4 py-3 dark:bg-ok-1/30'
          >
            <div className='flex items-center gap-2 text-sm font-medium text-ok-5'>
              <ShieldCheck className='size-4 shrink-0' aria-hidden />
              <span>0注入直通模式</span>
            </div>
            <p className='mt-1.5 text-xs leading-5 text-foreground/85'>
              所有系统提示词均经 WAF 清洗去除第三方厂牌身份后，直接写入 custom
              agent 系统提示词字段。
            </p>
            <div className='mt-2.5 grid gap-2 text-xs sm:grid-cols-3'>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  官方基座
                </span>
                <span className='font-medium text-foreground'>
                  0注入（已关闭）
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  全局提示词
                </span>
                <span className='font-medium text-foreground'>
                  {trimmedGlobal ? '已配置（custom agent）' : '未配置'}
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  业务 system
                </span>
                <span className='font-medium text-foreground'>
                  经 WAF 清洗直入 custom agent
                </span>
              </div>
            </div>
          </div>
        ) : null}

        {effectiveInboundMode === 'strict_pure' ? (
          <div
            data-testid='google-strict-pure-callout'
            className='animate-prompt-pane-in flex items-start gap-2.5 rounded-xl border border-primary/25 bg-primary/5 px-3.5 py-2.5 text-xs text-foreground/90'
          >
            <Sparkles
              className='mt-0.5 size-3.5 shrink-0 text-primary'
              aria-hidden
            />
            <span>
              严格纯净模式已开启：所有 CLI
              入站系统提示词将被直接移除，不会改写用户消息。
              {placement === 'contents'
                ? `（已配置的 contents 落位通道当前被严格纯净模式覆盖，不会生成空的 <${systemPromptTag}> 块。）`
                : ''}
            </span>
          </div>
        ) : null}

        {effectiveContents ? (
          <div
            data-testid='google-contents-placement-callout'
            className='animate-prompt-pane-in flex items-start gap-2.5 rounded-xl border border-select-border/40 bg-select-surface/40 px-3.5 py-2.5 text-xs text-foreground/90'
          >
            <Layers
              className='mt-0.5 size-3.5 shrink-0 text-select-fg'
              aria-hidden
            />
            <span>
              落位通道已设为 contents：全局系统提示词保留在{' '}
              <code>.systemPrompt.append</code>
              ；调用方 system 经策略与 WAF 净化后，若非空则包裹为{' '}
              <code>&lt;{systemPromptTag}&gt;</code>{' '}
              独立块放入首条用户消息前部，保持官方{' '}
              <code>systemInstruction</code> 纯净（首轮超 190 KB 或 compact
              请求自动回退 <code>.systemPrompt.append</code>）。
            </span>
          </div>
        ) : null}

        {effectiveInboundMode === 'keyword_replace' ? (
          <div
            data-testid='google-keyword-replace-callout'
            className='animate-prompt-pane-in flex items-start gap-2.5 rounded-xl border border-border/70 bg-muted/40 px-3.5 py-2.5 text-xs text-muted-foreground'
          >
            <Filter
              className='mt-0.5 size-3.5 shrink-0 text-primary'
              aria-hidden
            />
            <span>
              关键字过滤已开启（{enabledRuleCount} / {rules.length}{' '}
              条启用）：按顺序仅对请求的 system
              提示词执行替换/移除，不影响用户、助手与工具消息。
              {callerRemovedByRules
                ? ' 当前示例调用方 system 已被规则清空。'
                : ''}
            </span>
          </div>
        ) : null}

        {layers.length ? (
          <ol
            key={`${mode}-${effectiveInboundMode}-${effectiveContents ? 'contents' : 'system'}`}
            className='space-y-3'
          >
            {layers.map((layer, index) => (
              <li
                key={layer.id}
                className='animate-prompt-layer-in relative flex gap-3'
                style={{ animationDelay: `${Math.min(index * 30, 120)}ms` }}
              >
                <div className='relative flex flex-col items-center pt-2.5'>
                  <span className='z-10 flex size-6 shrink-0 items-center justify-center rounded-full border border-border/80 bg-card font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
                    {index + 1}
                  </span>
                  {index < layers.length - 1 ? (
                    <span
                      aria-hidden
                      className='mt-1.5 w-px flex-1 bg-border/65'
                    />
                  ) : null}
                </div>
                <div className='min-w-0 flex-1 overflow-hidden rounded-xl border border-border/70 bg-card'>
                  <div className='flex flex-wrap items-center gap-2 border-b border-border/50 bg-muted/25 px-3.5 py-2'>
                    <span
                      className={cn(
                        'inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium',
                        layer.tone
                      )}
                    >
                      {layer.label}
                    </span>
                    <span className='font-mono text-[11px] text-muted-foreground'>
                      {layer.placement}
                    </span>
                  </div>
                  <pre className='px-3.5 py-3 font-mono text-xs leading-6 break-words whitespace-pre-wrap text-foreground/90'>
                    {layer.highlighted ? (
                      <mark className='rounded-sm bg-primary/12 px-0.5 text-foreground ring-1 ring-primary/25'>
                        {layer.text}
                      </mark>
                    ) : (
                      layer.text
                    )}
                  </pre>
                </div>
              </li>
            ))}
          </ol>
        ) : (
          <div className='rounded-xl border border-dashed border-border/70 px-4 py-6 text-center text-xs text-muted-foreground'>
            {isZero
              ? '全局与调用方提示词均为空，出站将向 custom agent 系统提示词发送空串。'
              : effectiveInboundMode === 'strict_pure'
                ? '严格纯净模式下入站系统提示词已移除，且未配置全局提示词，出站将发送空系统提示词。'
                : '全局与调用方提示词均为空，出站将发送空系统提示词。'}
          </div>
        )}
      </div>

      <div className='space-y-3 border-t border-border/60 bg-muted/20 px-5 py-3.5'>
        {mode !== 'zero' ? (
          <RawJsonDisclosure
            mode={mode}
            buildPayload={() =>
              buildGoogleRawJsonPayload(
                mode,
                globalPrompt,
                withCaller,
                inboundMode,
                rules,
                placement,
                systemPromptTag
              )
            }
          />
        ) : null}
        <div className='flex items-center justify-between font-mono text-[11px] text-muted-foreground tabular-nums'>
          <span>共 {layers.length} 层</span>
          <span>
            {plain.length} 字符 · ≈{totalTokens} tok
          </span>
        </div>
      </div>
    </div>
  )
}

export function CragGeminiPanel({
  compat,
  onChange,
  wafConfig,
  wafCatalog,
  onWafConfigChange,
  onPreviewWaf,
}: {
  compat: Compat
  onChange: (next: Compat) => void
  wafConfig?: GeminiWafSanitizerConfig
  wafCatalog?: GeminiWafCatalog | null
  onWafConfigChange?: (next: GeminiWafSanitizerConfig) => void
  onPreviewWaf?: (
    body: GeminiWafPreviewRequest
  ) => Promise<GeminiWafPreviewResponse>
}) {
  const active = cragGeminiPersonaFromCompat(compat)
  const isZero = active === 'zero'
  const globalPrompt = cragGeminiGlobalPromptFromCompat(compat)
  const inboundMode = cragGeminiInboundModeFromCompat(compat)
  const placement = cragGeminiSystemPlacementFromCompat(compat)
  const placementOverridden = inboundMode === 'strict_pure'
  const systemPromptTag = cragGeminiSystemPromptTagFromCompat(compat)
  // Raw draft so the field can show an in-progress/invalid value with inline feedback instead of
  // silently snapping back to the normalized tag on every keystroke.
  const systemPromptTagDraft =
    typeof compat?.craggemini_system_prompt_tag === 'string'
      ? (compat.craggemini_system_prompt_tag as string)
      : ''
  const systemPromptTagCandidate =
    canonicalizeCragGeminiSystemPromptTagInput(systemPromptTagDraft)
  const systemPromptTagProblem = !systemPromptTagCandidate
    ? null
    : !CRAGGEMINI_SYSTEM_PROMPT_TAG_RE.test(systemPromptTagCandidate)
      ? '标签需字母开头，仅含字母、数字、下划线或连字符，最长 64 字符'
      : isReservedCragGeminiSystemPromptTag(systemPromptTagCandidate)
        ? '该标签为宿主保留标签，请换一个名称'
        : null
  const rules = cragGeminiSystemPromptRulesFromCompat(compat)
  const overLimit = globalPrompt.length > CRAGGEMINI_SYSTEM_PROMPT_MAX

  const updateRules = (nextRules: CragGeminiSystemPromptRule[]) => {
    onChange({
      ...compat,
      craggemini_system_prompt_rules: nextRules,
    })
  }

  const updateRule = (
    index: number,
    patch: Partial<CragGeminiSystemPromptRule>
  ) => {
    const next = rules.map((rule, i) => {
      if (i !== index) return rule
      const merged: CragGeminiSystemPromptRule = { ...rule, ...patch }
      if (merged.action === 'remove') merged.replacement = ''
      return merged
    })
    updateRules(next)
  }

  const addRule = () => {
    if (rules.length >= CRAGGEMINI_RULE_MAX_COUNT) return
    updateRules([...rules, createEmptyCragGeminiRule(rules)])
  }

  const removeRule = (index: number) => {
    updateRules(rules.filter((_, i) => i !== index))
  }

  const moveRule = (index: number, delta: -1 | 1) => {
    const target = index + delta
    if (target < 0 || target >= rules.length) return
    const next = [...rules]
    const [moved] = next.splice(index, 1)
    next.splice(target, 0, moved)
    updateRules(next)
  }

  const modeTabs = GOOGLE_MODE_OPTIONS.map((option) => ({
    value: option.value,
    label: option.label,
    description: option.description,
    badge:
      option.value === active ? (
        <span className='inline-flex items-center gap-1 rounded-full bg-ok-1 px-2 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
          <Check className='size-2.5' aria-hidden />
          生效中
        </span>
      ) : null,
  }))

  return (
    <div className='space-y-5'>
      <SlidingTabs
        variant='cards'
        ariaLabel='Google 系统提示词模式'
        items={modeTabs}
        value={active}
        onChange={(nextMode) =>
          onChange({ ...compat, craggemini_persona_preset: nextMode })
        }
        className='grid-cols-1 sm:grid-cols-2'
      />

      <div className='grid items-start gap-5 xl:grid-cols-[minmax(0,25.5rem)_minmax(0,1fr)]'>
        <aside aria-label='Google 提示词配置' className='min-w-0'>
          <div className='overflow-hidden rounded-2xl border border-border/75 bg-card'>
            <div className='flex items-center justify-between gap-2 border-b border-border/60 px-5 py-4'>
              <h3 className='text-base font-semibold tracking-tight'>
                {active === 'zero' ? '0注入' : '官方提示词'}
              </h3>
              <span className='rounded-full bg-ok-1 px-2.5 py-0.5 text-[11px] font-medium text-ok-5 dark:bg-ok-1/80'>
                当前生效
              </span>
            </div>

            <div
              key={active}
              className='animate-prompt-pane-in space-y-5 px-5 py-4'
            >
              <div className='space-y-2'>
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <Label
                    htmlFor='google-global-system-prompt'
                    className='text-sm font-medium'
                  >
                    全局系统提示词（可选）
                  </Label>
                  <div className='flex items-center gap-2'>
                    <span
                      className={cn(
                        'font-mono text-xs tabular-nums',
                        overLimit ? 'text-destructive' : 'text-muted-foreground'
                      )}
                    >
                      {globalPrompt.length} / {CRAGGEMINI_SYSTEM_PROMPT_MAX}
                    </span>
                    {globalPrompt ? (
                      <Button
                        type='button'
                        variant='ghost'
                        size='sm'
                        className='h-7 gap-1 px-2 text-xs'
                        onClick={() =>
                          onChange({ ...compat, craggemini_system_prompt: '' })
                        }
                      >
                        <RotateCcw className='size-3' aria-hidden />
                        清空
                      </Button>
                    ) : null}
                  </div>
                </div>
                <Textarea
                  id='google-global-system-prompt'
                  rows={5}
                  value={globalPrompt}
                  aria-invalid={overLimit || undefined}
                  placeholder={
                    active === 'official_full'
                      ? '留空仅保留 Google 官方提示词并追加调用方 system；填写后将与调用方 system 一并追加。'
                      : '留空则直接发送经 WAF 清洗后的调用方 system；填写后将与调用方 system 一并经 WAF 清洗写入 custom agent 系统提示词。'
                  }
                  onChange={(e) =>
                    onChange({
                      ...compat,
                      craggemini_system_prompt: e.target.value,
                    })
                  }
                  className='font-mono text-xs leading-6'
                />
                {overLimit ? (
                  <p className='text-xs text-destructive'>
                    Google 全局系统提示词超过 {CRAGGEMINI_SYSTEM_PROMPT_MAX}{' '}
                    字符
                  </p>
                ) : null}
              </div>

              {!isZero ? (
                <div className='space-y-3 border-t border-border/60 pt-4'>
                  <div className='space-y-1'>
                    <div className='flex flex-wrap items-center justify-between gap-2'>
                      <Label className='text-sm font-medium'>
                        入站系统提示词模式（内容策略）
                      </Label>
                      <Badge
                        variant='secondary'
                        className='text-[10px] font-normal'
                      >
                        内容处理
                      </Badge>
                    </div>
                    <p className='text-xs text-muted-foreground'>
                      决定进入 Google 账号模型的 CLI 入站 system
                      提示词如何保留、改写或剥离。
                    </p>
                  </div>

                  <div
                    role='radiogroup'
                    aria-label='入站系统提示词模式'
                    className='space-y-2'
                  >
                    {INBOUND_MODE_OPTIONS.map((option) => {
                      const selected = inboundMode === option.value
                      return (
                        <button
                          key={option.value}
                          type='button'
                          role='radio'
                          aria-checked={selected}
                          data-testid={`google-inbound-mode-${option.value}`}
                          onClick={() =>
                            onChange({
                              ...compat,
                              craggemini_inbound_system_mode: option.value,
                            })
                          }
                          className={cn(
                            'w-full rounded-xl border px-3.5 py-2.5 text-left transition-colors',
                            selected
                              ? 'border-primary/60 bg-primary/5 text-foreground'
                              : 'border-border/70 bg-card text-muted-foreground hover:border-border hover:text-foreground'
                          )}
                        >
                          <div className='flex items-center justify-between gap-2'>
                            <span className='text-xs font-medium text-foreground'>
                              {option.label}
                            </span>
                            {selected ? (
                              <span className='inline-flex items-center gap-1 rounded-full bg-ok-1 px-2 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
                                <Check className='size-2.5' aria-hidden />
                                已选
                              </span>
                            ) : null}
                          </div>
                          <p className='mt-1 text-[11px] leading-4 text-muted-foreground'>
                            {option.description}
                          </p>
                        </button>
                      )
                    })}
                  </div>

                  {inboundMode === 'keyword_replace' ? (
                    <div
                      data-testid='google-rules-editor'
                      className='space-y-3 rounded-xl border border-border/70 bg-muted/20 p-3.5'
                    >
                      <div className='flex flex-wrap items-center justify-between gap-2'>
                        <div className='flex items-center gap-2'>
                          <span className='text-xs font-medium text-foreground'>
                            替换 / 移除规则
                          </span>
                          <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
                            {rules.length} / {CRAGGEMINI_RULE_MAX_COUNT}
                          </span>
                        </div>
                        <Button
                          type='button'
                          variant='outline'
                          size='sm'
                          data-testid='google-add-rule-btn'
                          disabled={rules.length >= CRAGGEMINI_RULE_MAX_COUNT}
                          className='h-7 gap-1 px-2.5 text-xs'
                          onClick={addRule}
                        >
                          <Plus className='size-3.5' aria-hidden />
                          添加规则
                        </Button>
                      </div>

                      <p className='text-[11px] leading-4 text-muted-foreground'>
                        仅生效于请求的 system
                        提示词，按从上到下顺序执行，不影响用户、助手或工具消息。
                      </p>

                      {rules.length === 0 ? (
                        <div className='rounded-lg border border-dashed border-border/70 bg-card/60 px-3 py-4 text-center text-xs text-muted-foreground'>
                          暂无规则。点击「添加规则」配置关键字或正则匹配。
                        </div>
                      ) : (
                        <div className='space-y-2.5'>
                          {rules.map((rule, index) => {
                            const problem = cragGeminiRuleProblem(rule, index)
                            return (
                              <div
                                key={`${rule.id}-${index}`}
                                data-testid={`google-rule-row-${index}`}
                                className={cn(
                                  'space-y-2.5 rounded-xl border bg-card p-3',
                                  problem
                                    ? 'border-destructive/60'
                                    : 'border-border/70'
                                )}
                              >
                                <div className='flex items-center justify-between gap-2'>
                                  <div className='flex items-center gap-2'>
                                    <span className='font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
                                      #{index + 1}
                                    </span>
                                    <label className='flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground'>
                                      <Switch
                                        aria-label={`启用第 ${index + 1} 条规则`}
                                        checked={rule.enabled}
                                        onCheckedChange={(checked) =>
                                          updateRule(index, {
                                            enabled: checked,
                                          })
                                        }
                                      />
                                      <span>
                                        {rule.enabled ? '启用' : '停用'}
                                      </span>
                                    </label>
                                  </div>
                                  <div className='flex items-center gap-1'>
                                    <Button
                                      type='button'
                                      variant='outline'
                                      size='icon'
                                      aria-label={`上移第 ${index + 1} 条规则`}
                                      disabled={index === 0}
                                      className='size-6'
                                      onClick={() => moveRule(index, -1)}
                                    >
                                      <ArrowUp className='size-3' aria-hidden />
                                    </Button>
                                    <Button
                                      type='button'
                                      variant='outline'
                                      size='icon'
                                      aria-label={`下移第 ${index + 1} 条规则`}
                                      disabled={index === rules.length - 1}
                                      className='size-6'
                                      onClick={() => moveRule(index, 1)}
                                    >
                                      <ArrowDown
                                        className='size-3'
                                        aria-hidden
                                      />
                                    </Button>
                                    <Button
                                      type='button'
                                      variant='outline'
                                      size='icon'
                                      aria-label={`删除第 ${index + 1} 条规则`}
                                      className='size-6 text-destructive hover:text-destructive'
                                      onClick={() => removeRule(index)}
                                    >
                                      <Trash2 className='size-3' aria-hidden />
                                    </Button>
                                  </div>
                                </div>

                                <Input
                                  value={rule.pattern}
                                  aria-label={`第 ${index + 1} 条规则匹配内容`}
                                  aria-invalid={problem ? true : undefined}
                                  placeholder={
                                    rule.match_type === 'regex'
                                      ? '输入正则表达式，例如 Claude\\s+Code'
                                      : '输入要匹配的关键字'
                                  }
                                  onChange={(e) =>
                                    updateRule(index, {
                                      pattern: e.target.value,
                                    })
                                  }
                                  className='h-8 font-mono text-xs'
                                />

                                <div className='flex flex-wrap items-center gap-2'>
                                  <div
                                    className='inline-flex rounded-lg border border-border/70 bg-muted/30 p-0.5 text-[11px]'
                                    role='group'
                                    aria-label={`第 ${index + 1} 条规则匹配方式`}
                                  >
                                    <button
                                      type='button'
                                      onClick={() =>
                                        updateRule(index, {
                                          match_type: 'literal',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors',
                                        rule.match_type === 'literal'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      关键字
                                    </button>
                                    <button
                                      type='button'
                                      onClick={() =>
                                        updateRule(index, {
                                          match_type: 'regex',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors',
                                        rule.match_type === 'regex'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      正则
                                    </button>
                                  </div>

                                  <div
                                    className='inline-flex rounded-lg border border-border/70 bg-muted/30 p-0.5 text-[11px]'
                                    role='group'
                                    aria-label={`第 ${index + 1} 条规则动作`}
                                  >
                                    <button
                                      type='button'
                                      onClick={() =>
                                        updateRule(index, {
                                          action: 'remove',
                                          replacement: '',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors',
                                        rule.action === 'remove'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      移除
                                    </button>
                                    <button
                                      type='button'
                                      onClick={() =>
                                        updateRule(index, { action: 'replace' })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors',
                                        rule.action === 'replace'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      替换
                                    </button>
                                  </div>

                                  <label className='ml-auto flex cursor-pointer items-center gap-1.5 text-[11px] text-muted-foreground'>
                                    <Switch
                                      aria-label={`第 ${index + 1} 条规则区分大小写`}
                                      checked={rule.case_sensitive}
                                      onCheckedChange={(checked) =>
                                        updateRule(index, {
                                          case_sensitive: checked,
                                        })
                                      }
                                    />
                                    <span>区分大小写</span>
                                  </label>
                                </div>

                                {rule.action === 'replace' ? (
                                  <Input
                                    value={rule.replacement}
                                    aria-label={`第 ${index + 1} 条规则替换内容`}
                                    placeholder='替换为（留空等同移除）'
                                    onChange={(e) =>
                                      updateRule(index, {
                                        replacement: e.target.value,
                                      })
                                    }
                                    className='h-8 font-mono text-xs'
                                  />
                                ) : null}

                                {problem ? (
                                  <p className='text-[11px] text-destructive'>
                                    {problem}
                                  </p>
                                ) : null}
                              </div>
                            )
                          })}
                        </div>
                      )}
                    </div>
                  ) : null}
                </div>
              ) : null}

              {!isZero ? (
                <div className='space-y-3 border-t border-border/60 pt-4'>
                  <div className='space-y-1'>
                    <div className='flex flex-wrap items-center justify-between gap-2'>
                      <Label className='text-sm font-medium'>
                        入站系统提示词落位通道
                      </Label>
                      <Badge
                        variant={placementOverridden ? 'outline' : 'secondary'}
                        data-testid='google-placement-status-badge'
                        className='text-[10px] font-normal'
                      >
                        {placementOverridden
                          ? '已被严格纯净覆盖'
                          : placement === 'contents'
                            ? 'contents 内嵌'
                            : '.systemPrompt.append'}
                      </Badge>
                    </div>
                    <p className='text-xs text-muted-foreground'>
                      控制保留或过滤后的调用方 system
                      最终写入系统槽位还是首条用户消息前部；与上方内容策略正交。
                    </p>
                  </div>

                  {placementOverridden ? (
                    <div
                      data-testid='google-placement-overridden-notice'
                      className='rounded-xl border border-caution-2/70 bg-caution-1/40 px-3.5 py-2.5 text-[11px] leading-5 text-caution-5 dark:bg-caution-1/25'
                    >
                      当前内容策略为「严格纯净模式」，调用方入站 system
                      已完全剥离，落位通道暂不生效（已保留配置「
                      {placement === 'contents'
                        ? '首条用户消息内嵌（contents）'
                        : '系统提示词追加（.systemPrompt.append）'}
                      」，切回保留或过滤模式后立即恢复）。
                    </div>
                  ) : null}

                  <div
                    role='radiogroup'
                    aria-label='入站系统提示词落位通道'
                    aria-disabled={placementOverridden || undefined}
                    className='space-y-2'
                  >
                    {SYSTEM_PLACEMENT_OPTIONS.map((option) => {
                      const selected = placement === option.value
                      return (
                        <button
                          key={option.value}
                          type='button'
                          role='radio'
                          aria-checked={selected}
                          aria-disabled={placementOverridden || undefined}
                          disabled={placementOverridden}
                          data-testid={`google-system-placement-${option.value}`}
                          onClick={() => {
                            if (placementOverridden) return
                            onChange({
                              ...compat,
                              craggemini_system_placement: option.value,
                            })
                          }}
                          className={cn(
                            'w-full rounded-xl border px-3.5 py-2.5 text-left transition-colors',
                            placementOverridden &&
                              'cursor-not-allowed opacity-60',
                            selected
                              ? 'border-primary/60 bg-primary/5 text-foreground'
                              : 'border-border/70 bg-card text-muted-foreground hover:border-border hover:text-foreground'
                          )}
                        >
                          <div className='flex items-center justify-between gap-2'>
                            <span className='text-xs font-medium text-foreground'>
                              {option.label}
                            </span>
                            {selected ? (
                              <span
                                className={cn(
                                  'inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium',
                                  placementOverridden
                                    ? 'bg-muted text-muted-foreground'
                                    : 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
                                )}
                              >
                                <Check className='size-2.5' aria-hidden />
                                {placementOverridden
                                  ? '已保留 · 已覆盖'
                                  : '已选'}
                              </span>
                            ) : null}
                          </div>
                          <p className='mt-1 text-[11px] leading-4 text-muted-foreground'>
                            {option.description}
                          </p>
                        </button>
                      )
                    })}
                  </div>

                  <div className='space-y-2 border-t border-border/60 pt-3.5'>
                    <Label
                      htmlFor='google-system-prompt-tag'
                      className='text-xs font-medium text-foreground'
                    >
                      系统提示词包装标签
                    </Label>
                    <Input
                      id='google-system-prompt-tag'
                      data-testid='google-system-prompt-tag-input'
                      value={systemPromptTagDraft}
                      placeholder={CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT}
                      aria-invalid={systemPromptTagProblem ? true : undefined}
                      aria-describedby='google-system-prompt-tag-hint'
                      onChange={(e) =>
                        onChange({
                          ...compat,
                          craggemini_system_prompt_tag: e.target.value,
                        })
                      }
                      className={cn(
                        'font-mono text-xs',
                        systemPromptTagProblem && 'border-danger-3'
                      )}
                    />
                    {systemPromptTagProblem ? (
                      <p
                        data-testid='google-system-prompt-tag-problem'
                        className='text-danger-5 text-[11px] leading-4'
                      >
                        {systemPromptTagProblem}
                      </p>
                    ) : null}
                    <p
                      id='google-system-prompt-tag-hint'
                      className='text-[11px] leading-4 text-muted-foreground'
                    >
                      contents 落位时包裹调用方 system 的 XML 标签，当前生效：
                      <code
                        className='font-mono'
                        data-testid='google-system-prompt-tag-effective'
                      >
                        &lt;{systemPromptTag}&gt;
                      </code>
                      。可填 <code className='font-mono'>system_prompt</code> 或{' '}
                      <code className='font-mono'>&lt;system_prompt&gt;</code>
                      ；需字母开头，仅含字母、数字、下划线或连字符，最长 64
                      字符，且不能与平台内部保留的结构化标签重名（重名会被拒绝保存）。留空按默认{' '}
                      <code className='font-mono'>system_prompt</code> 处理。
                    </p>
                  </div>
                </div>
              ) : null}

              <div className='space-y-2 border-t border-border/60 pt-4 text-xs leading-5 text-muted-foreground'>
                <p>
                  {isZero
                    ? '零注入模式不注入 Google 官方系统提示词；全局系统提示词与调用方传入的 system / systemInstruction / instructions / developer 消息经 WAF 清洗去除其他厂牌身份识别后，全部写入 custom agent 系统提示词。'
                    : inboundMode === 'strict_pure'
                      ? '当前启用严格纯净模式：所有调用方传入的 system / systemInstruction / developer 消息均被剥离，仅保留官方基础策略或全局系统提示词。'
                      : placement === 'contents'
                        ? `保留 Google 官方系统提示词（systemInstruction）纯净；全局提示词留在 .systemPrompt.append，调用方 system 经 WAF 净化后以内嵌 <${systemPromptTag}> 放入首条用户消息前部（超 190 KB 或 compact 自动回退 .systemPrompt.append）。`
                        : '保留 Google 官方系统提示词不作改动；调用方传入的 system / systemInstruction 经安全清洗后追加到末尾。'}
                </p>
                <p>
                  统一汇总请求中的 system、systemInstruction、instructions 与
                  system/developer 消息。
                </p>
              </div>
            </div>
          </div>
        </aside>

        <section
          aria-label='Google 出站预览'
          className='min-w-0 xl:sticky xl:top-20'
        >
          <GooglePromptPreview
            mode={active}
            globalPrompt={globalPrompt}
            inboundMode={inboundMode}
            placement={placement}
            rules={rules}
            systemPromptTag={systemPromptTag}
          />
        </section>
      </div>

      <GoogleWafSanitizerPanel
        config={wafConfig ?? DEFAULT_GEMINI_WAF_CONFIG}
        catalog={wafCatalog}
        onChange={onWafConfigChange ?? (() => {})}
        onPreview={onPreviewWaf}
      />
    </div>
  )
}
