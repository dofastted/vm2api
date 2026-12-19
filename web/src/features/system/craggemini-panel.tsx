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
} from 'lucide-react'
import { toast } from 'sonner'
import { estimateTokens } from '@/lib/persona-template'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { buildStableRuleKeys, isReplacementRuleProblem } from './compat-patch'
import {
  CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT,
  CRAGGEMINI_RULE_MAX_COUNT,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  CRAGGEMINI_SYSTEM_PROMPT_TAG_DEFAULT,
  CRAGGEMINI_SYSTEM_PROMPT_TAG_RE,
  DEFAULT_GEMINI_WAF_CONFIG,
  GOOGLE_PREVIEW_CALLER_SYSTEM,
  applyCragGeminiPreviewRules,
  buildGoogleRawJsonPayload,
  canonicalizeCragGeminiSystemPromptTagInput,
  cragGeminiCustomAgentProfileFromCompat,
  cragGeminiCustomAgentProfileProblemMessage,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundModeFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiRuleProblem,
  cragGeminiSystemPlacementFromCompat,
  cragGeminiSystemPromptRulesFromCompat,
  cragGeminiSystemPromptTagFromCompat,
  cragGeminiUsageMaskEnabled,
  createEmptyCragGeminiRule,
  isReservedCragGeminiSystemPromptTag,
  setCragGeminiPersona,
  setCragGeminiUsageMask,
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
import { handleRovingKeyDown } from './prompt-presentation'
import { RawJsonDisclosure } from './raw-json-panel'
import {
  ConfirmClearPromptButton,
  ConfirmRuleDeleteButton,
  RuleMoveButton,
} from './rule-helpers'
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
    description:
      '保留 Google 官方系统提示词，并按下方规则处理全局与调用方提示词',
  },
  {
    value: 'zero',
    label: '零注入',
    description: '不注入官方提示词，所有系统提示词经第三方身份清洗后直接下发',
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
    description: '按下方位置保留调用方提供的系统提示词。',
  },
  {
    value: 'strict_pure',
    label: '严格纯净',
    shortLabel: '严格纯净',
    description: '移除调用方系统提示词，仅保留 Google 官方提示词和全局提示词。',
  },
  {
    value: 'keyword_replace',
    label: '关键字过滤',
    shortLabel: '关键字过滤',
    description: '按规则替换或移除匹配内容，仅影响调用方系统提示词。',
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
    label: '首条用户消息内嵌（推荐）',
    shortLabel: '首条用户消息内嵌',
    description:
      '把调用方提示词放在首条用户消息前，保护官方系统提示词；内容过长或触发压缩时自动调整位置。',
  },
  {
    value: 'system_prompt_append',
    label: '系统提示词区追加',
    shortLabel: '系统提示词区追加',
    description: '追加在系统提示词末尾，适合超大上下文。',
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
  maskEnabled,
  globalPrompt,
  inboundMode,
  placement,
  rules,
  systemPromptTag,
  customAgentProfile,
}: {
  mode: CragGeminiPersona
  maskEnabled: boolean
  globalPrompt: string
  inboundMode: CragGeminiInboundSystemMode
  placement: CragGeminiSystemPlacement
  rules: readonly CragGeminiSystemPromptRule[]
  systemPromptTag: string
  customAgentProfile: string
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
      placement: '系统提示词区 · 原样保留',
      tone: 'bg-ok-1 text-ok-5 border-ok-2/60 dark:bg-ok-1/70',
      text: '保留 Google 官方系统提示词与工作区规则原样出站。',
    })
  }
  if (trimmedGlobal) {
    layers.push({
      id: 'google_global',
      label: '全局系统提示词',
      placement: isZero
        ? '系统提示词区 · 前置（已清洗）'
        : '系统提示词区 · 追加',
      tone: 'bg-select-surface text-select-fg border-select-border/40',
      text: globalPrompt,
    })
  }
  const filteredCaller =
    effectiveInboundMode === 'keyword_replace'
      ? applyCragGeminiPreviewRules(GOOGLE_PREVIEW_CALLER_SYSTEM, rules)
      : GOOGLE_PREVIEW_CALLER_SYSTEM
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
        ? '系统提示词区 · 直通（已清洗）'
        : effectiveContents
          ? effectiveInboundMode === 'keyword_replace'
            ? '首条用户消息前部 · 过滤并清洗'
            : '首条用户消息前部 · 已清洗'
          : effectiveInboundMode === 'keyword_replace'
            ? '系统提示词区 · 过滤并清洗'
            : '系统提示词区 · 追加并清洗',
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
            {mode === 'zero' ? '零注入' : '官方提示词'}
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
              首条消息内嵌
            </Badge>
          ) : null}
          <span className='rounded-md bg-muted/70 px-2 py-0.5 text-[11px] text-muted-foreground tabular-nums'>
            共 {layers.length} 段
          </span>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
            aria-label='复制 Google 提示词预览'
            disabled={!plain}
            onClick={() => {
              void import('@/lib/clipboard')
                .then(({ copyText }) => copyText(plain))
                .then((ok) => {
                  if (ok) {
                    setCopied(true)
                    toast.success('已复制')
                  } else {
                    toast.error('复制失败，请手动复制')
                  }
                })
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
              <span>零注入</span>
            </div>
            <p className='mt-1.5 text-xs leading-5 text-foreground/85'>
              所有系统提示词先清理第三方身份信息，再直接发送。
            </p>
            <div className='mt-2.5 grid gap-2 text-xs sm:grid-cols-2 lg:grid-cols-4'>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  官方基座
                </span>
                <span className='font-medium text-foreground'>已关闭</span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  自定义 Agent
                </span>
                <span
                  data-testid='google-zero-preview-agent-name'
                  className='block truncate font-mono font-medium text-foreground'
                  title={customAgentProfile}
                >
                  {customAgentProfile}
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  全局提示词
                </span>
                <span className='font-medium text-foreground'>
                  {trimmedGlobal ? '已配置' : '未配置'}
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  第三方身份清洗
                </span>
                <span className='font-medium text-foreground'>强制开启</span>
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
              严格纯净已开启：调用方系统提示词不会发送，已保留全局与官方提示词。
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
              调用方提示词经规则过滤和安全清理后放在首条用户消息前，保护 Google
              官方系统提示词；内容过长或触发压缩时自动调整位置。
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
              条启用）：按顺序仅对调用方系统提示词执行替换或移除，不影响用户、助手与工具消息。
              {callerRemovedByRules ? ' 当前调用方提示词已被规则清空。' : ''}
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
                    {maskEnabled && layer.id === 'google_global' ? (
                      <Badge variant='secondary'>回包遮罩 · 扣除计费</Badge>
                    ) : null}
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
              ? '没有可发送的系统提示词内容。'
              : effectiveInboundMode === 'strict_pure'
                ? '调用方系统提示词已移除，且未配置全局提示词。'
                : '没有可发送的系统提示词内容。'}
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
        <div className='flex items-center justify-between text-[11px] text-muted-foreground tabular-nums'>
          <span>共 {layers.length} 段</span>
          <span>
            共 {plain.length} 字 · 约 {totalTokens} 词元
          </span>
        </div>
      </div>
    </div>
  )
}

export function CragGeminiPanel({
  compat,
  server,
  onChange,
  wafConfig,
  wafCatalog,
  onWafConfigChange,
  onPreviewWaf,
}: {
  compat: Compat
  server?: Compat
  onChange: (next: Compat) => void
  wafConfig?: GeminiWafSanitizerConfig
  wafCatalog?: GeminiWafCatalog | null
  onWafConfigChange?: (next: GeminiWafSanitizerConfig) => void
  onPreviewWaf?: (
    body: GeminiWafPreviewRequest
  ) => Promise<GeminiWafPreviewResponse>
}) {
  const active = cragGeminiPersonaFromCompat(compat)
  const maskEnabled = cragGeminiUsageMaskEnabled(compat, active)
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
  const customAgentProfile = cragGeminiCustomAgentProfileFromCompat(compat)
  const customAgentProfileDraft =
    typeof compat?.craggemini_custom_agent_profile === 'string'
      ? (compat.craggemini_custom_agent_profile as string)
      : ''
  const customAgentProfileProblem = cragGeminiCustomAgentProfileProblemMessage(
    customAgentProfileDraft
  )
  const showCustomAgentReset =
    Boolean(customAgentProfileProblem) ||
    (customAgentProfileDraft.trim() !== '' &&
      customAgentProfileDraft.trim() !==
        CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT)
  const rules = cragGeminiSystemPromptRulesFromCompat(compat)
  const ruleKeys = buildStableRuleKeys(rules, 'google-rule')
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
        idPrefix='google-mode'
        ariaLabel='Google 系统提示词模式'
        items={modeTabs}
        value={active}
        onChange={(nextMode) =>
          onChange(setCragGeminiPersona(compat, nextMode, server))
        }
        className='grid-cols-1 sm:grid-cols-2'
      />

      <div
        role='tabpanel'
        id={`google-mode-panel-${active}`}
        aria-labelledby={`google-mode-tab-${active}`}
        className='grid items-start gap-5 xl:grid-cols-[minmax(0,25.5rem)_minmax(0,1fr)]'
      >
        <aside aria-label='Google 提示词配置' className='min-w-0'>
          <div className='overflow-hidden rounded-2xl border border-border/75 bg-card'>
            <div className='flex items-center justify-between gap-2 border-b border-border/60 px-5 py-4'>
              <h3 className='text-base font-semibold tracking-tight'>
                {active === 'zero' ? '零注入' : '官方提示词'}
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
                      <ConfirmClearPromptButton
                        onConfirm={() =>
                          onChange({ ...compat, craggemini_system_prompt: '' })
                        }
                      />
                    ) : null}
                  </div>
                </div>
                <Textarea
                  id='google-global-system-prompt'
                  rows={5}
                  value={globalPrompt}
                  aria-invalid={overLimit || undefined}
                  aria-describedby={
                    overLimit ? 'google-global-system-prompt-error' : undefined
                  }
                  placeholder={
                    active === 'official_full'
                      ? '留空时保留 Google 官方提示词；填写后按下方规则处理全局与调用方提示词。'
                      : '填写后与调用方系统提示词合并，并清理第三方身份信息后发送。'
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
                  <p
                    id='google-global-system-prompt-error'
                    role='alert'
                    className='text-xs text-destructive'
                  >
                    Google 全局系统提示词超过 {CRAGGEMINI_SYSTEM_PROMPT_MAX}{' '}
                    字符
                  </p>
                ) : null}
              </div>

              {isZero ? (
                <div
                  data-testid='google-custom-agent-profile-section'
                  className='space-y-2 border-t border-border/60 pt-4'
                >
                  <div className='flex flex-wrap items-center justify-between gap-2'>
                    <Label
                      htmlFor='google-custom-agent-profile'
                      className='text-sm font-medium'
                    >
                      自定义 Agent 名称
                    </Label>
                    {showCustomAgentReset ? (
                      <Button
                        type='button'
                        variant='ghost'
                        size='sm'
                        data-testid='google-custom-agent-profile-reset'
                        className='h-7 gap-1 px-2 text-xs'
                        onClick={() =>
                          onChange({
                            ...compat,
                            craggemini_custom_agent_profile: '',
                          })
                        }
                      >
                        <RotateCcw className='size-3' aria-hidden />
                        恢复默认
                      </Button>
                    ) : null}
                  </div>
                  <Input
                    id='google-custom-agent-profile'
                    data-testid='google-custom-agent-profile-input'
                    value={customAgentProfileDraft}
                    placeholder={CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT}
                    aria-invalid={customAgentProfileProblem ? true : undefined}
                    aria-describedby={
                      customAgentProfileProblem
                        ? 'google-custom-agent-profile-problem google-custom-agent-profile-hint'
                        : 'google-custom-agent-profile-hint'
                    }
                    onChange={(e) =>
                      onChange({
                        ...compat,
                        craggemini_custom_agent_profile: e.target.value,
                      })
                    }
                    className={cn(
                      'font-mono text-xs',
                      customAgentProfileProblem && 'border-danger-3'
                    )}
                  />
                  {customAgentProfileProblem ? (
                    <p
                      id='google-custom-agent-profile-problem'
                      role='alert'
                      data-testid='google-custom-agent-profile-problem'
                      className='text-danger-5 text-[11px] leading-4'
                    >
                      {customAgentProfileProblem}
                    </p>
                  ) : null}
                  <p
                    id='google-custom-agent-profile-hint'
                    className='text-[11px] leading-4 text-muted-foreground'
                  >
                    当前生效：
                    <code
                      className='font-mono'
                      data-testid='google-custom-agent-profile-effective'
                    >
                      {customAgentProfile}
                    </code>
                    （清空即恢复默认 {CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT}
                    ）。自定义 Agent
                    名称仅在零注入模式使用，与官方提示词内嵌模式的「提示词包装标签」互不影响。
                  </p>
                </div>
              ) : null}

              {!isZero ? (
                <div className='space-y-3 border-t border-border/60 pt-4'>
                  <div className='space-y-1'>
                    <div className='flex flex-wrap items-center justify-between gap-2'>
                      <Label className='text-sm font-medium'>
                        调用方系统提示词处理
                      </Label>
                      <Badge
                        variant='secondary'
                        className='text-[10px] font-normal'
                      >
                        内容处理
                      </Badge>
                    </div>
                    <p className='text-xs text-muted-foreground'>
                      设置如何保留、过滤或移除调用方提供的系统提示词。
                    </p>
                  </div>

                  <div
                    role='radiogroup'
                    aria-label='调用方系统提示词处理'
                    className='space-y-2'
                  >
                    {INBOUND_MODE_OPTIONS.map((option, index) => {
                      const selected = inboundMode === option.value
                      return (
                        <button
                          key={option.value}
                          type='button'
                          role='radio'
                          aria-checked={selected}
                          tabIndex={selected ? 0 : -1}
                          data-testid={`google-inbound-mode-${option.value}`}
                          onClick={() =>
                            onChange({
                              ...compat,
                              craggemini_inbound_system_mode: option.value,
                            })
                          }
                          onKeyDown={(e) =>
                            handleRovingKeyDown(
                              e,
                              index,
                              INBOUND_MODE_OPTIONS.map((o) => o.value),
                              (value) =>
                                onChange({
                                  ...compat,
                                  craggemini_inbound_system_mode: value,
                                })
                            )
                          }
                          className={cn(
                            'w-full rounded-xl border px-3.5 py-2.5 text-left transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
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
                        仅对调用方系统提示词生效，按从上到下顺序执行，不影响用户、助手或工具消息。
                      </p>

                      {rules.length === 0 ? (
                        <div className='rounded-lg border border-dashed border-border/70 bg-card/60 px-3 py-4 text-center text-xs text-muted-foreground'>
                          暂无规则。点击「添加规则」配置关键字或正则匹配。
                        </div>
                      ) : (
                        <div className='space-y-2.5'>
                          {rules.map((rule, index) => {
                            const problem = cragGeminiRuleProblem(rule, index)
                            const replacementProblem =
                              isReplacementRuleProblem(problem)
                            const isFirst = index === 0
                            const isLast = index === rules.length - 1
                            return (
                              <div
                                key={ruleKeys[index]}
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
                                    <RuleMoveButton
                                      ariaLabel={`上移第 ${index + 1} 条规则`}
                                      boundaryLabel={`上移第 ${index + 1} 条规则（已是第一条，无法上移）`}
                                      tooltipText={
                                        isFirst
                                          ? '已是第一条，无法上移'
                                          : '上移'
                                      }
                                      disabled={isFirst}
                                      icon={
                                        <ArrowUp
                                          className='size-3'
                                          aria-hidden
                                        />
                                      }
                                      onClick={() => moveRule(index, -1)}
                                    />
                                    <RuleMoveButton
                                      ariaLabel={`下移第 ${index + 1} 条规则`}
                                      boundaryLabel={`下移第 ${index + 1} 条规则（已是最后一条，无法下移）`}
                                      tooltipText={
                                        isLast
                                          ? '已是最后一条，无法下移'
                                          : '下移'
                                      }
                                      disabled={isLast}
                                      icon={
                                        <ArrowDown
                                          className='size-3'
                                          aria-hidden
                                        />
                                      }
                                      onClick={() => moveRule(index, 1)}
                                    />
                                    <ConfirmRuleDeleteButton
                                      ariaLabel={`删除第 ${index + 1} 条规则`}
                                      tooltipText={`删除第 ${index + 1} 条规则`}
                                      dialogTitle={`删除第 ${index + 1} 条规则？`}
                                      dialogDescription='删除后将从草稿中移除该条调用方系统提示词规则，保存配置后生效。'
                                      buttonClassName='size-6'
                                      iconClassName='size-3'
                                      onConfirm={() => removeRule(index)}
                                    />
                                  </div>
                                </div>

                                <Input
                                  value={rule.pattern}
                                  aria-label={`第 ${index + 1} 条规则匹配内容`}
                                  aria-invalid={
                                    problem && !replacementProblem
                                      ? true
                                      : undefined
                                  }
                                  aria-describedby={
                                    problem && !replacementProblem
                                      ? `google-rule-problem-${index}`
                                      : undefined
                                  }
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
                                      aria-pressed={
                                        rule.match_type === 'literal'
                                      }
                                      onClick={() =>
                                        updateRule(index, {
                                          match_type: 'literal',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                                        rule.match_type === 'literal'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      关键字
                                    </button>
                                    <button
                                      type='button'
                                      aria-pressed={rule.match_type === 'regex'}
                                      onClick={() =>
                                        updateRule(index, {
                                          match_type: 'regex',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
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
                                      aria-pressed={rule.action === 'remove'}
                                      onClick={() =>
                                        updateRule(index, {
                                          action: 'remove',
                                          replacement: '',
                                        })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                                        rule.action === 'remove'
                                          ? 'bg-card text-foreground shadow-xs'
                                          : 'text-muted-foreground hover:text-foreground'
                                      )}
                                    >
                                      移除
                                    </button>
                                    <button
                                      type='button'
                                      aria-pressed={rule.action === 'replace'}
                                      onClick={() =>
                                        updateRule(index, { action: 'replace' })
                                      }
                                      className={cn(
                                        'rounded-md px-2 py-0.5 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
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
                                    aria-invalid={
                                      replacementProblem ? true : undefined
                                    }
                                    aria-describedby={
                                      replacementProblem
                                        ? `google-rule-problem-${index}`
                                        : undefined
                                    }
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
                                  <p
                                    id={`google-rule-problem-${index}`}
                                    role='alert'
                                    className='text-[11px] text-destructive'
                                  >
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
                        系统提示词注入位置
                      </Label>
                      <Badge
                        variant={placementOverridden ? 'outline' : 'secondary'}
                        data-testid='google-placement-status-badge'
                        className='text-[10px] font-normal'
                      >
                        {placementOverridden
                          ? '已被严格纯净覆盖'
                          : placement === 'contents'
                            ? '首条用户消息内嵌'
                            : '系统提示词区追加'}
                      </Badge>
                    </div>
                    <p className='text-xs text-muted-foreground'>
                      选择调用方系统提示词的放置位置。
                    </p>
                  </div>

                  {placementOverridden ? (
                    <div
                      data-testid='google-placement-overridden-notice'
                      className='rounded-xl border border-caution-2/70 bg-caution-1/40 px-3.5 py-2.5 text-[11px] leading-5 text-caution-5 dark:bg-caution-1/25'
                    >
                      当前已选择「严格纯净」，此位置暂不生效（已保留「
                      {placement === 'contents'
                        ? '首条用户消息内嵌'
                        : '系统提示词区追加'}
                      」；切换处理方式后恢复）。
                    </div>
                  ) : null}

                  <div
                    role='radiogroup'
                    aria-label='系统提示词注入位置'
                    aria-disabled={placementOverridden || undefined}
                    className='space-y-2'
                  >
                    {SYSTEM_PLACEMENT_OPTIONS.map((option, index) => {
                      const selected = placement === option.value
                      return (
                        <button
                          key={option.value}
                          type='button'
                          role='radio'
                          aria-checked={selected}
                          tabIndex={selected ? 0 : -1}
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
                          onKeyDown={(e) => {
                            if (placementOverridden) return
                            handleRovingKeyDown(
                              e,
                              index,
                              SYSTEM_PLACEMENT_OPTIONS.map((o) => o.value),
                              (value) =>
                                onChange({
                                  ...compat,
                                  craggemini_system_placement: value,
                                })
                            )
                          }}
                          className={cn(
                            'w-full rounded-xl border px-3.5 py-2.5 text-left transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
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

                  {placement === 'contents' && !placementOverridden ? (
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
                        aria-describedby={
                          systemPromptTagProblem
                            ? 'google-system-prompt-tag-problem google-system-prompt-tag-hint'
                            : 'google-system-prompt-tag-hint'
                        }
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
                          id='google-system-prompt-tag-problem'
                          role='alert'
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
                        设置调用方提示词外层标签，默认使用{' '}
                        <code
                          className='font-mono'
                          data-testid='google-system-prompt-tag-effective'
                        >
                          &lt;{systemPromptTag}&gt;
                        </code>
                        （仅在官方提示词内嵌模式使用，零注入模式请配置「自定义
                        Agent 名称」）。
                      </p>
                    </div>
                  ) : null}
                </div>
              ) : null}

              <div className='flex items-start gap-3 border-t border-border/60 pt-4'>
                <div className='min-w-0 flex-1'>
                  <label
                    htmlFor={`google-usage-passthrough-${active}`}
                    className='text-sm font-medium'
                  >
                    打开隐藏system提示词回传,同时扣除计费
                  </label>
                  <p
                    id='google-usage-mask-hint'
                    className='pt-0.5 text-xs leading-5 text-muted-foreground'
                  >
                    仅对当前档位生效。隐藏回包中网关注入的全局和账号池提示词，从用量和计费中扣除估算词元。调用方提示词按原用量计费。
                  </p>
                </div>
                <Switch
                  id={`google-usage-passthrough-${active}`}
                  aria-describedby='google-usage-mask-hint'
                  checked={maskEnabled}
                  onCheckedChange={(enabled) =>
                    onChange(
                      setCragGeminiUsageMask(compat, active, enabled, server)
                    )
                  }
                />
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
            maskEnabled={maskEnabled}
            globalPrompt={globalPrompt}
            inboundMode={inboundMode}
            placement={placement}
            rules={rules}
            systemPromptTag={systemPromptTag}
            customAgentProfile={customAgentProfile}
          />
        </section>
      </div>

      <GoogleWafSanitizerPanel
        config={wafConfig ?? DEFAULT_GEMINI_WAF_CONFIG}
        catalog={wafCatalog}
        onChange={onWafConfigChange ?? (() => {})}
        onPreview={onPreviewWaf}
      />

      {GOOGLE_MODE_OPTIONS.filter((opt) => opt.value !== active).map((opt) => (
        <div
          key={opt.value}
          role='tabpanel'
          id={`google-mode-panel-${opt.value}`}
          aria-labelledby={`google-mode-tab-${opt.value}`}
          hidden
        />
      ))}
    </div>
  )
}
