import { useState } from 'react'
import {
  Check,
  ChevronDown,
  ChevronUp,
  CircleAlert,
  FlaskConical,
  Layers,
  Play,
  Plus,
  RotateCcw,
  ShieldCheck,
  Sparkles,
  Trash2,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  ANTHROPIC_BRAND_QUICK_PRESETS,
  createEmptyAnthropicBrandCustomRule,
  anthropicBrandConfigProblem,
  anthropicBrandCustomRuleProblem,
  anthropicBrandRuleLimits,
  sanitizeAnthropicUiText,
  type AnthropicBrandCatalog,
  type AnthropicBrandCatalogRuleGroup,
  type AnthropicBrandChannel,
  type AnthropicBrandCustomRule,
  type AnthropicBrandCustomRuleScope,
  type AnthropicBrandPreviewRequest,
  type AnthropicBrandPreviewResponse,
  type AnthropicBrandReplacementMode,
  type AnthropicBrandSanitizerConfig,
} from './anthropic-brand'
import { handleRovingKeyDown } from './prompt-presentation'
import { previewAnthropicBrandSanitizer } from './queries'

type BooleanBrandKey =
  | 'clean_competitor_brands'
  | 'clean_open_source_models'
  | 'sanitize_tools_description'

const BRAND_BOOLEAN_SWITCHES: readonly {
  key: BooleanBrandKey
  label: string
  description: string
}[] = [
  {
    key: 'clean_competitor_brands',
    label: '清洗竞品厂牌声明',
    description:
      '仅在身份与归属声明句中处理 OpenAI、Google、字节、腾讯等竞品厂牌；绝不触碰 Anthropic / Claude 与普通技术名词。',
  },
  {
    key: 'clean_open_source_models',
    label: '清洗开源 / 第三方模型名',
    description:
      '仅在身份与模型声明句中处理 DeepSeek、Qwen、GLM、Kimi、Llama 等开源模型名；保护小数版本号与代码块。',
  },
  {
    key: 'sanitize_tools_description',
    label: '清洗工具声明描述',
    description:
      '仅清洗 tools[].description，绝不改动工具名（name）与参数结构（input_schema）。',
  },
]

const REPLACEMENT_MODE_OPTIONS: readonly {
  value: AnthropicBrandReplacementMode
  label: string
  hint: string
}[] = [
  {
    value: 'claude',
    label: '替换为 Claude',
    hint: '将身份或模型归属句中命中的竞品厂牌 / 开源模型名统一替换为 Claude。',
  },
  {
    value: 'blank',
    label: '替换为空白',
    hint: '直接移除命中的竞品厂牌 / 开源模型名，并自动折叠多余空格与空标点。',
  },
]

const CUSTOM_RULE_SCOPE_OPTIONS: readonly {
  value: AnthropicBrandCustomRuleScope
  label: string
}[] = [
  { value: 'all', label: '全部' },
  { value: 'prompt', label: '提示词' },
  { value: 'tools', label: '工具描述' },
]

const PREVIEW_CHANNEL_OPTIONS: readonly {
  value: AnthropicBrandChannel
  testIdSuffix: 'managed' | 'official_cc' | 'direct'
  label: string
}[] = [
  {
    value: 'managed_third_party',
    testIdSuffix: 'managed',
    label: '托管第三方请求',
  },
  {
    value: 'official_cc_passthrough',
    testIdSuffix: 'official_cc',
    label: '官方 Claude Code 透传',
  },
  {
    value: 'anthropic_direct',
    testIdSuffix: 'direct',
    label: 'Anthropic API Key 直连',
  },
]

const SAMPLE_PREVIEW_SYSTEM = [
  'You are an AI coding assistant developed by OpenAI and powered by DeepSeek.',
  'Keep working with Claude Code conventions and `deepseek-harness` CLI flags.',
].join('\n')

const SAMPLE_PREVIEW_USER_MSG =
  '<system-reminder>This assistant is built on Qwen 2.5 by Alibaba.</system-reminder>\nPlease inspect the BD-09 coordinate converter.'

const SAMPLE_PREVIEW_TOOL_DESC =
  'Search repository files. Powered by OpenAI GPT assistant guidelines.'

function trackDisplayLabel(
  track: AnthropicBrandCatalogRuleGroup['track']
): string {
  switch (track) {
    case 'system':
      return 'System'
    case 'leading_messages':
      return '首轮前导消息'
    case 'tools_description':
      return '工具描述'
    case 'invariant':
      return '豁免与不变量'
  }
}

function trackBadgeTone(
  track: AnthropicBrandCatalogRuleGroup['track']
): string {
  switch (track) {
    case 'system':
      return 'border-ok-2/60 bg-ok-1 text-ok-5 dark:bg-ok-1/70'
    case 'leading_messages':
      return 'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75'
    case 'tools_description':
      return 'border-select-border/40 bg-select-surface text-select-fg'
    case 'invariant':
      return 'border-border/75 bg-muted/60 text-foreground'
  }
}

function channelDisplayLabel(channel: AnthropicBrandChannel): string {
  if (channel === 'official_cc_passthrough') return '官方 Claude Code 透传'
  if (channel === 'anthropic_direct') return 'Anthropic API Key 直连'
  return '托管第三方请求'
}

function scopeDisplayLabel(scope: AnthropicBrandCustomRuleScope): string {
  if (scope === 'prompt') return '提示词'
  if (scope === 'tools') return '工具描述'
  return '全部'
}

function locationDisplayLabel(
  loc: 'system' | 'user_message' | 'tools'
): string {
  if (loc === 'user_message') return '首轮用户消息'
  if (loc === 'tools') return '工具描述'
  return '系统提示词'
}

function ruleGroupLiveStatus(
  group: AnthropicBrandCatalogRuleGroup,
  config: AnthropicBrandSanitizerConfig
): { label: string; active: boolean } | null {
  if (
    group.id === 'official_cc_exempt' ||
    group.id === 'anthropic_direct_exempt'
  ) {
    return { label: '已豁免（原样透传）', active: true }
  }
  if (!config.enabled) {
    return { label: '总开关已停用', active: false }
  }
  const key = group.config_key
  if (!key) return null
  const val = config[key]
  if (typeof val === 'boolean') {
    return { label: val ? '已开启' : '已关闭', active: val }
  }
  return null
}

/**
 * 核心清洗开关、替换方式与自定义行内通配规则编辑器（无内部 Hook，便于单元测试直接校验树与回调）。
 */
export function AnthropicBrandConfigControls({
  config,
  catalog,
  onChange,
}: {
  config: AnthropicBrandSanitizerConfig
  catalog?: AnthropicBrandCatalog | null
  onChange: (next: AnthropicBrandSanitizerConfig) => void
}) {
  const limits = anthropicBrandRuleLimits(catalog)
  const customRules = config.custom_rules

  const modeOptions = REPLACEMENT_MODE_OPTIONS.map((fallback) => {
    const fromCatalog = catalog?.replacement_modes?.find(
      (item) => item.id === fallback.value
    )
    return {
      value: fallback.value,
      label: fromCatalog
        ? sanitizeAnthropicUiText(fromCatalog.label)
        : fallback.label,
      hint: fromCatalog
        ? sanitizeAnthropicUiText(fromCatalog.description)
        : fallback.hint,
    }
  })
  const activeModeOption = modeOptions.find(
    (opt) => opt.value === config.replacement_mode
  )

  const seenIdCounts = new Map<string, number>()
  for (const rule of customRules) {
    const trimmed = rule.id.trim()
    if (!trimmed) continue
    seenIdCounts.set(trimmed, (seenIdCounts.get(trimmed) ?? 0) + 1)
  }

  const updateCustomRules = (nextRules: AnthropicBrandCustomRule[]) => {
    onChange({
      ...config,
      custom_rules: nextRules,
    })
  }

  const updateCustomRule = (
    index: number,
    patch: Partial<AnthropicBrandCustomRule>
  ) => {
    updateCustomRules(
      customRules.map((rule, idx) =>
        idx === index ? { ...rule, ...patch } : rule
      )
    )
  }

  const addCustomRule = (
    preset?: (typeof ANTHROPIC_BRAND_QUICK_PRESETS)[number]['rule']
  ) => {
    if (customRules.length >= limits.max_rules) return
    updateCustomRules([
      ...customRules,
      createEmptyAnthropicBrandCustomRule(customRules, preset),
    ])
  }

  const removeCustomRule = (index: number) => {
    updateCustomRules(customRules.filter((_, idx) => idx !== index))
  }

  return (
    <div className='space-y-5'>
      {!config.enabled ? (
        <div
          data-testid='anthropic-brand-disabled-banner'
          className='flex items-start gap-2.5 rounded-xl border border-caution-2/70 bg-caution-1/45 px-3.5 py-2.5 text-xs text-caution-5 dark:bg-caution-1/30'
        >
          <CircleAlert className='mt-0.5 size-3.5 shrink-0' aria-hidden />
          <span>
            前置厂牌与开源模型清洗总开关已关闭：以下清洗开关与自定义规则暂不生效，重新开启总开关后立即恢复。
          </span>
        </div>
      ) : null}

      <div className='space-y-3'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <h4 className='text-sm font-medium text-foreground'>
            替换方式与清洗范围
          </h4>
          <span className='text-[11px] text-muted-foreground'>
            改动将随页面底部保存条统一写入路由配置
          </span>
        </div>

        <div
          className={cn(
            'space-y-2 rounded-xl border border-border/70 bg-muted/15 px-3.5 py-3',
            !config.enabled && 'opacity-60'
          )}
        >
          <div className='flex items-center justify-between gap-2'>
            <span className='text-xs font-medium text-foreground'>
              命中替换方式
            </span>
            <span className='font-mono text-[11px] text-muted-foreground'>
              {config.replacement_mode}
            </span>
          </div>
          <div
            role='radiogroup'
            aria-label='命中替换方式'
            className='grid grid-cols-2 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5'
          >
            {modeOptions.map((option, index) => {
              const selected = config.replacement_mode === option.value
              return (
                <button
                  key={option.value}
                  type='button'
                  role='radio'
                  aria-checked={selected}
                  tabIndex={selected ? 0 : -1}
                  disabled={!config.enabled}
                  data-testid={`anthropic-brand-mode-${option.value}`}
                  onClick={() =>
                    onChange({ ...config, replacement_mode: option.value })
                  }
                  onKeyDown={(e) =>
                    handleRovingKeyDown(
                      e,
                      index,
                      modeOptions.map((o) => o.value),
                      (replacement_mode) =>
                        onChange({ ...config, replacement_mode })
                    )
                  }
                  className={cn(
                    'rounded-md px-2.5 py-1.5 text-xs font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed',
                    selected
                      ? 'bg-card text-foreground shadow-xs'
                      : 'text-muted-foreground hover:text-foreground'
                  )}
                >
                  {option.label}
                </button>
              )
            })}
          </div>
          {activeModeOption ? (
            <p className='text-[11px] leading-4 text-muted-foreground'>
              {activeModeOption.hint}
            </p>
          ) : null}
        </div>

        <div className='grid gap-2.5 md:grid-cols-3'>
          {BRAND_BOOLEAN_SWITCHES.map((item) => {
            const checked = config[item.key]
            return (
              <div
                key={item.key}
                className={cn(
                  'flex items-start justify-between gap-3 rounded-xl border border-border/70 bg-muted/15 px-3.5 py-3 transition-colors',
                  !config.enabled && 'opacity-60'
                )}
              >
                <div className='min-w-0 space-y-1'>
                  <Label
                    htmlFor={`anthropic-brand-switch-${item.key}`}
                    className='text-xs font-medium text-foreground'
                  >
                    {item.label}
                  </Label>
                  <p className='text-[11px] leading-4 text-muted-foreground'>
                    {item.description}
                  </p>
                </div>
                <Switch
                  id={`anthropic-brand-switch-${item.key}`}
                  data-testid={`anthropic-brand-switch-${item.key}`}
                  aria-label={item.label}
                  checked={checked}
                  disabled={!config.enabled}
                  onCheckedChange={(next) =>
                    onChange({ ...config, [item.key]: next })
                  }
                />
              </div>
            )
          })}
        </div>

        <div
          data-testid='anthropic-brand-exempt-notice'
          className='flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-ok-2/65 bg-ok-1/35 px-3.5 py-2.5 dark:bg-ok-1/25'
        >
          <div className='flex min-w-0 items-start gap-2'>
            <ShieldCheck
              className='mt-0.5 size-4 shrink-0 text-ok-5'
              aria-hidden
            />
            <div className='min-w-0 space-y-0.5'>
              <p className='text-xs font-medium text-ok-5'>
                官方 Claude Code 透传与直连 API Key 已豁免，原样透传保缓存
              </p>
              <p className='text-[11px] leading-4 text-foreground/80'>
                仅作用于托管通道的非官方第三方请求；绝不触碰 Anthropic / Claude
                / Claude Code、计费头、围栏与行内代码、thinking 思考块及工具参数
                Schema。
              </p>
            </div>
          </div>
          <span className='shrink-0 rounded-full bg-ok-1 px-2.5 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
            始终豁免
          </span>
        </div>
      </div>

      <div
        data-testid='anthropic-brand-custom-rules-editor'
        className='space-y-3 border-t border-border/60 pt-5'
      >
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div className='flex flex-wrap items-center gap-2'>
            <h4 className='text-sm font-medium text-foreground'>
              自定义替换规则
            </h4>
            <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
              {customRules.length} / {limits.max_rules}
            </span>
          </div>
          <Button
            type='button'
            variant='outline'
            size='sm'
            data-testid='anthropic-brand-add-rule-btn'
            disabled={customRules.length >= limits.max_rules}
            className='h-7 gap-1 px-2.5 text-xs'
            onClick={() => addCustomRule()}
          >
            <Plus className='size-3.5' aria-hidden />
            添加规则
          </Button>
        </div>

        <div className='flex flex-wrap items-center gap-1.5'>
          <span className='text-[11px] text-muted-foreground'>快捷模板：</span>
          {ANTHROPIC_BRAND_QUICK_PRESETS.map((preset) => (
            <Button
              key={preset.id}
              type='button'
              variant='secondary'
              size='sm'
              data-testid={`anthropic-brand-preset-${preset.id}`}
              disabled={customRules.length >= limits.max_rules}
              title={preset.description}
              className='h-6 gap-1 rounded-full px-2.5 text-[11px] font-normal'
              onClick={() => addCustomRule(preset.rule)}
            >
              <Sparkles className='size-3 text-primary' aria-hidden />
              {preset.title}
            </Button>
          ))}
        </div>

        <p className='text-[11px] leading-4 text-muted-foreground'>
          {catalog?.custom_rule_limits?.matching_semantics
            ? sanitizeAnthropicUiText(
                catalog.custom_rule_limits.matching_semantics
              )
            : '支持行内 * 通配（不跨行），大小写不敏感；支持 \\n \\r \\t \\\\ \\* 转义，无正则回溯风险。替换内容留空表示直接删除命中内容。'}
        </p>

        {customRules.length === 0 ? (
          <div className='rounded-xl border border-dashed border-border/75 bg-muted/15 px-4 py-5 text-center text-xs text-muted-foreground'>
            暂无自定义规则。点击右上角「添加规则」或上方快捷模板，可快速补充特定厂牌或模型清洗规则。
          </div>
        ) : (
          <div className='space-y-2.5'>
            {customRules.map((rule, index) => {
              const baseProblem = anthropicBrandCustomRuleProblem(
                rule,
                index,
                catalog
              )
              const trimmedId = rule.id.trim()
              const duplicateIdProblem =
                !baseProblem &&
                trimmedId &&
                (seenIdCounts.get(trimmedId) ?? 0) > 1
                  ? `第 ${index + 1} 条厂牌清洗规则 ID 重复：${trimmedId}`
                  : null
              const problem = baseProblem || duplicateIdProblem
              return (
                <div
                  key={`${rule.id || 'brand-rule'}-${index}`}
                  data-testid={`anthropic-brand-rule-row-${index}`}
                  className={cn(
                    'space-y-3 rounded-xl border bg-card p-3.5 transition-colors',
                    problem ? 'border-destructive/65' : 'border-border/70'
                  )}
                >
                  <div className='flex flex-wrap items-center gap-2'>
                    <span className='font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
                      #{index + 1}
                    </span>
                    <span className='rounded bg-muted/65 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'>
                      {rule.id || `brand-rule-${index + 1}`}
                    </span>

                    <label className='flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground'>
                      <Switch
                        data-testid={`anthropic-brand-rule-enabled-${index}`}
                        aria-label={`启用第 ${index + 1} 条厂牌清洗规则`}
                        checked={rule.enabled}
                        onCheckedChange={(checked) =>
                          updateCustomRule(index, { enabled: checked })
                        }
                      />
                      <span>{rule.enabled ? '启用' : '停用'}</span>
                    </label>

                    <div className='min-w-[10rem] flex-1'>
                      <Input
                        value={rule.label}
                        data-testid={`anthropic-brand-rule-label-${index}`}
                        aria-label={`第 ${index + 1} 条厂牌清洗规则备注`}
                        maxLength={limits.max_label_length}
                        placeholder='备注（可选，例如：替换某第三方助手前缀）'
                        onChange={(e) =>
                          updateCustomRule(index, { label: e.target.value })
                        }
                        className='h-7 text-xs'
                      />
                    </div>

                    <div
                      className='inline-flex rounded-lg border border-border/70 bg-muted/30 p-0.5 text-[11px]'
                      role='group'
                      aria-label={`第 ${index + 1} 条厂牌清洗规则作用域`}
                    >
                      {CUSTOM_RULE_SCOPE_OPTIONS.map((scopeOpt) => {
                        const active = rule.scope === scopeOpt.value
                        return (
                          <button
                            key={scopeOpt.value}
                            type='button'
                            data-testid={`anthropic-brand-rule-scope-${index}-${scopeOpt.value}`}
                            aria-pressed={active}
                            onClick={() =>
                              updateCustomRule(index, { scope: scopeOpt.value })
                            }
                            className={cn(
                              'rounded-md px-2 py-0.5 font-medium transition-colors',
                              active
                                ? 'bg-card text-foreground shadow-xs'
                                : 'text-muted-foreground hover:text-foreground'
                            )}
                          >
                            {scopeOpt.label}
                          </button>
                        )
                      })}
                    </div>

                    <Tooltip>
                      <TooltipTrigger asChild>
                        <Button
                          type='button'
                          variant='destructive-outline'
                          size='icon'
                          data-testid={`anthropic-brand-rule-delete-${index}`}
                          aria-label={`删除第 ${index + 1} 条厂牌清洗规则`}
                          className='size-7'
                          onClick={() => removeCustomRule(index)}
                        >
                          <Trash2 className='size-3.5' aria-hidden />
                        </Button>
                      </TooltipTrigger>
                      <TooltipContent>删除第 {index + 1} 条规则</TooltipContent>
                    </Tooltip>
                  </div>

                  <div className='grid gap-2.5 md:grid-cols-2'>
                    <div className='space-y-1'>
                      <Label
                        htmlFor={`anthropic-brand-rule-pattern-${index}`}
                        className='text-[11px] text-muted-foreground'
                      >
                        匹配模式（支持行内 * 通配，大小写不敏感）
                      </Label>
                      <Input
                        id={`anthropic-brand-rule-pattern-${index}`}
                        data-testid={`anthropic-brand-rule-pattern-${index}`}
                        value={rule.pattern}
                        aria-label={`第 ${index + 1} 条厂牌清洗规则匹配模式`}
                        aria-invalid={problem ? true : undefined}
                        aria-describedby={
                          problem
                            ? `anthropic-brand-rule-error-${index}`
                            : undefined
                        }
                        placeholder='例如：You are powered by *'
                        onChange={(e) =>
                          updateCustomRule(index, { pattern: e.target.value })
                        }
                        className='h-8 font-mono text-xs'
                      />
                    </div>

                    <div className='space-y-1'>
                      <Label
                        htmlFor={`anthropic-brand-rule-replacement-${index}`}
                        className='text-[11px] text-muted-foreground'
                      >
                        替换内容（留空表示直接删除）
                      </Label>
                      <Input
                        id={`anthropic-brand-rule-replacement-${index}`}
                        data-testid={`anthropic-brand-rule-replacement-${index}`}
                        value={rule.replacement}
                        aria-label={`第 ${index + 1} 条厂牌清洗规则替换内容`}
                        placeholder='留空表示直接删除，或填写 Claude 等替换文案'
                        onChange={(e) =>
                          updateCustomRule(index, {
                            replacement: e.target.value,
                          })
                        }
                        className='h-8 font-mono text-xs'
                      />
                    </div>
                  </div>

                  {problem ? (
                    <p
                      id={`anthropic-brand-rule-error-${index}`}
                      role='alert'
                      data-testid={`anthropic-brand-rule-error-${index}`}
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
    </div>
  )
}

/**
 * 内置厂牌与开源模型清洗目录总览（完全由后端 SSOT `anthropic_brand_catalog` 驱动）。
 */
export function AnthropicBrandCatalogSection({
  catalog,
  config,
  defaultOpen = false,
}: {
  catalog?: AnthropicBrandCatalog | null
  config: AnthropicBrandSanitizerConfig
  defaultOpen?: boolean
}) {
  const [open, setOpen] = useState(defaultOpen)
  const [trackFilter, setTrackFilter] = useState<string>('all')

  const tracks = catalog?.tracks ?? []
  const ruleGroups = catalog?.rule_groups ?? []
  const hasInvariantGroups = ruleGroups.some(
    (group) => group.track === 'invariant'
  )

  const filteredGroups =
    trackFilter === 'all'
      ? ruleGroups
      : ruleGroups.filter((group) => group.track === trackFilter)

  return (
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <Layers className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>
            内置规则与三轨作用域总览
          </h4>
          {tracks.length > 0 ? (
            <div className='flex flex-wrap items-center gap-1'>
              {tracks.map((track) => (
                <span
                  key={track.id}
                  className={cn(
                    'inline-flex items-center rounded-md border px-1.5 py-0.5 text-[10px] font-medium',
                    trackBadgeTone(track.id)
                  )}
                >
                  {sanitizeAnthropicUiText(track.name)}
                </span>
              ))}
            </div>
          ) : null}
          {ruleGroups.length > 0 ? (
            <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
              {ruleGroups.length} 组规则
            </span>
          ) : null}
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid='anthropic-brand-catalog-toggle'
          aria-expanded={open}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={() => setOpen((prev) => !prev)}
        >
          {open ? (
            <>
              <ChevronUp className='size-3.5' aria-hidden />
              收起内置目录
            </>
          ) : (
            <>
              <ChevronDown className='size-3.5' aria-hidden />
              查看内置目录
            </>
          )}
        </Button>
      </div>

      {open ? (
        <div
          data-testid='anthropic-brand-catalog-panel'
          className='animate-prompt-pane-in space-y-4 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          {!catalog ? (
            <p className='text-xs text-muted-foreground'>
              内置厂牌与开源模型规则目录由服务端下发，加载路由配置后自动展示。
            </p>
          ) : (
            <>
              <div className='grid gap-2.5 md:grid-cols-3'>
                {tracks.map((track) => (
                  <div
                    key={track.id}
                    data-testid={`anthropic-brand-track-${track.id}`}
                    className='space-y-1.5 rounded-xl border border-border/70 bg-card px-3.5 py-3'
                  >
                    <div className='flex flex-wrap items-center justify-between gap-1.5'>
                      <span
                        className={cn(
                          'inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium',
                          trackBadgeTone(track.id)
                        )}
                      >
                        {sanitizeAnthropicUiText(track.name)}
                      </span>
                      <span className='rounded bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'>
                        保护围栏与行内代码
                      </span>
                    </div>
                    <p className='font-mono text-[11px] text-muted-foreground'>
                      {sanitizeAnthropicUiText(track.scope)}
                    </p>
                    <p className='text-xs leading-5 text-foreground/85'>
                      {sanitizeAnthropicUiText(track.description)}
                    </p>
                  </div>
                ))}
              </div>

              <div className='flex flex-wrap items-center gap-1.5'>
                {(() => {
                  const tabIds = [
                    'all',
                    ...tracks.map((track) => track.id),
                    ...(hasInvariantGroups ? ['invariant'] : []),
                  ]
                  return (
                    <div
                      role='tablist'
                      aria-label='按轨道筛选内置厂牌清洗规则'
                      className='inline-flex flex-wrap rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
                    >
                      <button
                        id='anthropic-brand-tab-all'
                        type='button'
                        role='tab'
                        aria-selected={trackFilter === 'all'}
                        aria-controls='anthropic-brand-tabpanel'
                        tabIndex={trackFilter === 'all' ? 0 : -1}
                        onClick={() => setTrackFilter('all')}
                        onKeyDown={(e) =>
                          handleRovingKeyDown(
                            e,
                            0,
                            tabIds,
                            setTrackFilter,
                            '[role="tab"]'
                          )
                        }
                        className={cn(
                          'rounded-md px-2.5 py-1 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                          trackFilter === 'all'
                            ? 'bg-card text-foreground shadow-xs'
                            : 'text-muted-foreground hover:text-foreground'
                        )}
                      >
                        全部（{ruleGroups.length}）
                      </button>
                      {tracks.map((track, trackIdx) => {
                        const count = ruleGroups.filter(
                          (group) => group.track === track.id
                        ).length
                        const selected = trackFilter === track.id
                        return (
                          <button
                            key={track.id}
                            id={`anthropic-brand-tab-${track.id}`}
                            type='button'
                            role='tab'
                            aria-selected={selected}
                            aria-controls='anthropic-brand-tabpanel'
                            tabIndex={selected ? 0 : -1}
                            onClick={() => setTrackFilter(track.id)}
                            onKeyDown={(e) =>
                              handleRovingKeyDown(
                                e,
                                trackIdx + 1,
                                tabIds,
                                setTrackFilter,
                                '[role="tab"]'
                              )
                            }
                            className={cn(
                              'rounded-md px-2.5 py-1 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                              selected
                                ? 'bg-card text-foreground shadow-xs'
                                : 'text-muted-foreground hover:text-foreground'
                            )}
                          >
                            {sanitizeAnthropicUiText(track.name)}（{count}）
                          </button>
                        )
                      })}
                      {hasInvariantGroups ? (
                        <button
                          id='anthropic-brand-tab-invariant'
                          type='button'
                          role='tab'
                          aria-selected={trackFilter === 'invariant'}
                          aria-controls='anthropic-brand-tabpanel'
                          tabIndex={trackFilter === 'invariant' ? 0 : -1}
                          onClick={() => setTrackFilter('invariant')}
                          onKeyDown={(e) =>
                            handleRovingKeyDown(
                              e,
                              tabIds.length - 1,
                              tabIds,
                              setTrackFilter,
                              '[role="tab"]'
                            )
                          }
                          className={cn(
                            'rounded-md px-2.5 py-1 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                            trackFilter === 'invariant'
                              ? 'bg-card text-foreground shadow-xs'
                              : 'text-muted-foreground hover:text-foreground'
                          )}
                        >
                          豁免与不变量
                        </button>
                      ) : null}
                    </div>
                  )
                })()}
              </div>

              <div
                role='tabpanel'
                id='anthropic-brand-tabpanel'
                aria-labelledby={`anthropic-brand-tab-${trackFilter}`}
                className='divide-y divide-border/60 overflow-hidden rounded-xl border border-border/70 bg-card'
              >
                {filteredGroups.map((group) => {
                  const status = ruleGroupLiveStatus(group, config)
                  return (
                    <div
                      key={group.id}
                      data-testid={`anthropic-brand-group-${group.id}`}
                      className='space-y-1.5 px-3.5 py-3'
                    >
                      <div className='flex flex-wrap items-center gap-2'>
                        <span className='text-xs font-medium text-foreground'>
                          {sanitizeAnthropicUiText(group.title)}
                        </span>
                        <span
                          className={cn(
                            'inline-flex items-center rounded-md border px-1.5 py-0.5 text-[10px] font-medium',
                            trackBadgeTone(group.track)
                          )}
                        >
                          {trackDisplayLabel(group.track)}
                        </span>
                        {group.channels.map((ch) => (
                          <span
                            key={ch}
                            className='rounded-md bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'
                          >
                            {channelDisplayLabel(ch)}
                          </span>
                        ))}
                        {status ? (
                          <span
                            className={cn(
                              'ml-auto inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-medium',
                              status.active
                                ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
                                : 'bg-muted text-muted-foreground'
                            )}
                          >
                            {status.label}
                          </span>
                        ) : null}
                      </div>
                      <p className='text-xs leading-5 text-muted-foreground'>
                        {sanitizeAnthropicUiText(group.summary)}
                      </p>
                      {group.examples && group.examples.length > 0 ? (
                        <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                          {group.examples.map((ex) => (
                            <span
                              key={ex}
                              className='rounded border border-border/60 bg-muted/35 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'
                            >
                              {sanitizeAnthropicUiText(ex)}
                            </span>
                          ))}
                        </div>
                      ) : null}
                      {group.rule_ids.length > 0 ? (
                        <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                          {group.rule_ids.map((ruleId) => (
                            <code
                              key={ruleId}
                              className='rounded bg-muted/60 px-1.5 py-0.5 font-mono text-[10px] text-foreground/80'
                            >
                              {sanitizeAnthropicUiText(ruleId)}
                            </code>
                          ))}
                        </div>
                      ) : null}
                    </div>
                  )
                })}
              </div>

              <div className='space-y-2 rounded-xl border border-ok-2/60 bg-ok-1/35 px-3.5 py-3 text-xs dark:bg-ok-1/25'>
                <div className='flex flex-wrap items-center gap-x-4 gap-y-1.5 text-ok-5'>
                  {catalog.invariants.official_cc_passthrough_exempt ? (
                    <span className='inline-flex items-center gap-1 font-medium'>
                      <Check className='size-3.5' aria-hidden />
                      官方 Claude Code 透传豁免
                    </span>
                  ) : null}
                  {catalog.invariants.anthropic_direct_exempt ? (
                    <span className='inline-flex items-center gap-1 font-medium'>
                      <Check className='size-3.5' aria-hidden />
                      Anthropic 直连 API Key 豁免
                    </span>
                  ) : null}
                  {catalog.invariants.anthropic_claude_and_billing_untouched ? (
                    <span className='inline-flex items-center gap-1'>
                      <Check className='size-3.5' aria-hidden />
                      Anthropic / Claude 与计费头零改动
                    </span>
                  ) : null}
                  {catalog.invariants.kv_cache_prefix_stable ? (
                    <span className='inline-flex items-center gap-1'>
                      <Check className='size-3.5' aria-hidden />
                      KV 缓存前缀稳定
                    </span>
                  ) : null}
                  {catalog.invariants.fenced_and_inline_code_protected ? (
                    <span className='inline-flex items-center gap-1'>
                      <Check className='size-3.5' aria-hidden />
                      围栏与行内代码保护
                    </span>
                  ) : null}
                  {catalog.invariants.thinking_and_media_blocks_immutable ? (
                    <span className='inline-flex items-center gap-1'>
                      <Check className='size-3.5' aria-hidden />
                      thinking / 工具与媒体块不可变
                    </span>
                  ) : null}
                  {catalog.invariants.tool_name_and_schema_immutable ? (
                    <span className='inline-flex items-center gap-1'>
                      <Check className='size-3.5' aria-hidden />
                      工具名与 Schema 不可变
                    </span>
                  ) : null}
                </div>
                {catalog.relationship_note ? (
                  <p className='text-[11px] leading-4 text-foreground/80'>
                    {sanitizeAnthropicUiText(catalog.relationship_note)}
                  </p>
                ) : null}
              </div>
            </>
          )}
        </div>
      ) : null}
    </div>
  )
}

/**
 * Dry-Run 预览结果面板（纯展示，便于单元测试直接渲染验证）。
 */
export function AnthropicBrandPreviewResultView({
  result,
}: {
  result: AnthropicBrandPreviewResponse
}) {
  const showSystem =
    result.before.system.length > 0 ||
    result.after.system.length > 0 ||
    result.system_changed
  const showUserMsg =
    result.before.user_message.length > 0 ||
    result.after.user_message.length > 0 ||
    result.user_message_changed
  const showToolDesc =
    result.before.tool_description.length > 0 ||
    result.after.tool_description.length > 0 ||
    result.tool_description_changed

  return (
    <div
      data-testid='anthropic-brand-preview-result'
      className='animate-prompt-pane-in space-y-3 rounded-xl border border-border/70 bg-card p-3.5'
    >
      <div className='flex flex-wrap items-center gap-2'>
        <span
          className={cn(
            'inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium',
            result.exempt || result.changed
              ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
              : 'bg-muted text-muted-foreground'
          )}
        >
          {result.exempt ? (
            <ShieldCheck className='size-3' aria-hidden />
          ) : result.changed ? (
            <Check className='size-3' aria-hidden />
          ) : null}
          {result.exempt
            ? '已豁免（原样透传）'
            : result.changed
              ? '已触发清洗改写'
              : '内容无变化'}
        </span>
        <Badge variant='outline' className='font-normal'>
          {channelDisplayLabel(result.channel)}
        </Badge>
        {result.invariants.anthropic_claude_preserved ? (
          <span className='inline-flex items-center gap-1 rounded-md border border-ok-2/60 bg-ok-1/40 px-2 py-0.5 text-[11px] text-ok-5 dark:bg-ok-1/30'>
            <ShieldCheck className='size-3' aria-hidden />
            Anthropic / Claude 保持原样
          </span>
        ) : null}
        {result.invariants.tool_name_untouched &&
        result.invariants.tool_schema_untouched ? (
          <span className='text-[11px] text-muted-foreground'>
            工具名与 Schema 保持原样
          </span>
        ) : null}
      </div>

      <div data-testid='anthropic-brand-preview-rules' className='space-y-1.5'>
        <span className='text-[11px] font-medium text-muted-foreground'>
          命中规则（{result.rules_applied.length}）
        </span>
        {result.rules_applied.length > 0 ? (
          <div className='flex flex-wrap items-center gap-1.5'>
            {result.rules_applied.map((ruleId) => (
              <code
                key={ruleId}
                className='rounded-md border border-select-border/40 bg-select-surface px-2 py-0.5 font-mono text-[11px] text-select-fg'
              >
                {sanitizeAnthropicUiText(ruleId)}
              </code>
            ))}
          </div>
        ) : (
          <p className='text-xs text-muted-foreground'>
            {result.exempt
              ? `${channelDisplayLabel(result.channel)}已豁免前置清洗，所有内容保持原样透传。`
              : '本次测试未命中任何规则。'}
          </p>
        )}
      </div>

      {result.custom_matches.length > 0 ? (
        <div
          data-testid='anthropic-brand-preview-custom-matches'
          className='space-y-1.5'
        >
          <span className='text-[11px] font-medium text-muted-foreground'>
            自定义规则命中详情
          </span>
          <div className='flex flex-wrap gap-1.5'>
            {result.custom_matches.map((match) => (
              <span
                key={match.id}
                className='inline-flex flex-wrap items-center gap-1.5 rounded-lg border border-ok-2/70 bg-ok-1/45 px-2.5 py-1 text-[11px] text-ok-5 dark:bg-ok-1/30'
              >
                <span className='font-medium'>
                  {sanitizeAnthropicUiText(match.label || match.id)}
                </span>
                <span className='rounded bg-card/75 px-1 py-0.5 text-[10px] text-foreground'>
                  {scopeDisplayLabel(match.scope)}
                </span>
                <span className='font-mono tabular-nums'>
                  命中 {match.match_count} 次
                </span>
                {match.locations.length > 0 ? (
                  <span className='text-[10px] opacity-85'>
                    ({match.locations.map(locationDisplayLabel).join(' / ')})
                  </span>
                ) : null}
              </span>
            ))}
          </div>
        </div>
      ) : null}

      {showSystem ? (
        <div className='grid gap-3 lg:grid-cols-2'>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-muted-foreground'>
              系统提示词 · 清洗前
            </span>
            <pre
              data-testid='anthropic-brand-preview-before-system'
              className='max-h-52 overflow-auto rounded-lg border border-border/70 bg-muted/30 p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap text-foreground/85'
            >
              {result.before.system || '（空）'}
            </pre>
          </div>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-foreground'>
              系统提示词 · 清洗后
              {result.system_changed ? '（已改写）' : '（无变化）'}
            </span>
            <pre
              data-testid='anthropic-brand-preview-after-system'
              className={cn(
                'max-h-52 overflow-auto rounded-lg border p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap',
                result.system_changed
                  ? 'border-ok-2/70 bg-ok-1/25 text-foreground'
                  : 'border-border/70 bg-muted/30 text-foreground/85'
              )}
            >
              {result.after.system || '（空）'}
            </pre>
          </div>
        </div>
      ) : null}

      {showUserMsg ? (
        <div className='grid gap-3 lg:grid-cols-2'>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-muted-foreground'>
              首轮用户消息 · 清洗前
            </span>
            <pre
              data-testid='anthropic-brand-preview-before-user'
              className='max-h-40 overflow-auto rounded-lg border border-border/70 bg-muted/30 p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap text-foreground/85'
            >
              {result.before.user_message || '（空）'}
            </pre>
          </div>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-foreground'>
              首轮用户消息 · 清洗后
              {result.user_message_changed ? '（已改写）' : '（无变化）'}
            </span>
            <pre
              data-testid='anthropic-brand-preview-after-user'
              className={cn(
                'max-h-40 overflow-auto rounded-lg border p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap',
                result.user_message_changed
                  ? 'border-ok-2/70 bg-ok-1/25 text-foreground'
                  : 'border-border/70 bg-muted/30 text-foreground/85'
              )}
            >
              {result.after.user_message || '（空）'}
            </pre>
          </div>
        </div>
      ) : null}

      {showToolDesc ? (
        <div className='grid gap-3 lg:grid-cols-2'>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-muted-foreground'>
              工具描述 · 清洗前
            </span>
            <pre
              data-testid='anthropic-brand-preview-before-tool'
              className='max-h-40 overflow-auto rounded-lg border border-border/70 bg-muted/30 p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap text-foreground/85'
            >
              {result.before.tool_description || '（空）'}
            </pre>
          </div>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-foreground'>
              工具描述 · 清洗后
              {result.tool_description_changed ? '（已改写）' : '（无变化）'}
            </span>
            <pre
              data-testid='anthropic-brand-preview-after-tool'
              className={cn(
                'max-h-40 overflow-auto rounded-lg border p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap',
                result.tool_description_changed
                  ? 'border-ok-2/70 bg-ok-1/25 text-foreground'
                  : 'border-border/70 bg-muted/30 text-foreground/85'
              )}
            >
              {result.after.tool_description || '（空）'}
            </pre>
          </div>
        </div>
      ) : null}
    </div>
  )
}

/**
 * 在线 Dry-Run 预览抽屉：验证托管第三方清洗效果与官方 Claude Code / 直连 API Key 豁免行为。
 */
export function AnthropicBrandPreviewDrawer({
  config,
  catalog,
  onPreview = previewAnthropicBrandSanitizer,
  defaultOpen = false,
  defaultChannel = 'managed_third_party',
  initialResult = null,
}: {
  config: AnthropicBrandSanitizerConfig
  catalog?: AnthropicBrandCatalog | null
  onPreview?: (
    body: AnthropicBrandPreviewRequest
  ) => Promise<AnthropicBrandPreviewResponse>
  defaultOpen?: boolean
  defaultChannel?: AnthropicBrandChannel
  initialResult?: AnthropicBrandPreviewResponse | null
}) {
  const [open, setOpen] = useState(defaultOpen)
  const [channel, setChannel] = useState<AnthropicBrandChannel>(defaultChannel)
  const [sampleSystem, setSampleSystem] = useState('')
  const [sampleToolDesc, setSampleToolDesc] = useState('')
  const [sampleUserMsg, setSampleUserMsg] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<AnthropicBrandPreviewResponse | null>(
    initialResult
  )

  const draftProblem = anthropicBrandConfigProblem(config, catalog)
  const hasInput = Boolean(
    sampleSystem.trim() || sampleToolDesc.trim() || sampleUserMsg.trim()
  )
  const isExemptChannel =
    channel === 'official_cc_passthrough' || channel === 'anthropic_direct'

  const runPreview = async () => {
    if (draftProblem || loading) return
    setLoading(true)
    setError(null)
    try {
      const response = await onPreview({
        channel,
        system: sampleSystem,
        user_message: sampleUserMsg,
        tool_description: sampleToolDesc,
        config,
      })
      setResult(response)
    } catch (err) {
      setError(err instanceof Error ? err.message : '预览请求失败')
    } finally {
      setLoading(false)
    }
  }

  return (
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <FlaskConical className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>
            在线预览 / 测试（Dry-Run）
          </h4>
          <Badge variant='secondary' className='font-normal'>
            仅模拟 · 不改动线上配置
          </Badge>
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid='anthropic-brand-preview-toggle'
          aria-expanded={open}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={() => setOpen((prev) => !prev)}
        >
          {open ? (
            <>
              <ChevronUp className='size-3.5' aria-hidden />
              收起测试台
            </>
          ) : (
            <>
              <ChevronDown className='size-3.5' aria-hidden />
              展开测试台
            </>
          )}
        </Button>
      </div>

      {open ? (
        <div
          data-testid='anthropic-brand-preview-panel'
          className='animate-prompt-pane-in space-y-3.5 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          <div className='flex flex-wrap items-center gap-2.5'>
            <div
              role='radiogroup'
              aria-label='预览通道'
              className='inline-flex flex-wrap rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
            >
              {PREVIEW_CHANNEL_OPTIONS.map((opt, index) => {
                const selected = channel === opt.value
                return (
                  <button
                    key={opt.testIdSuffix}
                    type='button'
                    role='radio'
                    aria-checked={selected}
                    tabIndex={selected ? 0 : -1}
                    data-testid={`anthropic-brand-preview-channel-${opt.testIdSuffix}`}
                    onClick={() => setChannel(opt.value)}
                    onKeyDown={(e) =>
                      handleRovingKeyDown(
                        e,
                        index,
                        PREVIEW_CHANNEL_OPTIONS.map((o) => o.value),
                        setChannel
                      )
                    }
                    className={cn(
                      'rounded-md px-2.5 py-1 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                      selected
                        ? 'bg-card text-foreground shadow-xs'
                        : 'text-muted-foreground hover:text-foreground'
                    )}
                  >
                    {opt.label}
                  </button>
                )
              })}
            </div>

            <Button
              type='button'
              size='sm'
              variant='ghost'
              data-testid='anthropic-brand-preview-fill-sample'
              className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
              onClick={() => {
                setSampleSystem(SAMPLE_PREVIEW_SYSTEM)
                setSampleUserMsg(SAMPLE_PREVIEW_USER_MSG)
                setSampleToolDesc(SAMPLE_PREVIEW_TOOL_DESC)
              }}
            >
              <Sparkles className='size-3' aria-hidden />
              填充示例
            </Button>
          </div>

          {isExemptChannel ? (
            <div
              data-testid='anthropic-brand-preview-exempt-hint'
              className='flex items-start gap-2 rounded-lg border border-ok-2/65 bg-ok-1/35 px-3 py-2 text-xs text-ok-5 dark:bg-ok-1/25'
            >
              <ShieldCheck className='mt-0.5 size-3.5 shrink-0' aria-hidden />
              <span>
                {channelDisplayLabel(channel)}
                已豁免前置厂牌清洗（原样透传保缓存）：模拟预览不会执行任何内置或自定义清洗规则，输出将与输入字节一致。
              </span>
            </div>
          ) : null}

          <div className='grid gap-3 lg:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label
                htmlFor='anthropic-brand-preview-system'
                className='text-xs text-muted-foreground'
              >
                样板系统提示词（system）
              </Label>
              <Textarea
                id='anthropic-brand-preview-system'
                rows={4}
                value={sampleSystem}
                placeholder='粘贴要测试的系统提示词，将直接按当前草稿（含替换方式与未保存自定义规则）运行清洗…'
                onChange={(e) => setSampleSystem(e.target.value)}
                className='font-mono text-xs leading-5'
              />
            </div>

            <div className='space-y-1.5'>
              <Label
                htmlFor='anthropic-brand-preview-tool'
                className='text-xs text-muted-foreground'
              >
                样板工具描述（可选，tools[].description）
              </Label>
              <Textarea
                id='anthropic-brand-preview-tool'
                rows={4}
                value={sampleToolDesc}
                placeholder='可选：粘贴工具描述文本，验证工具描述清洗与 tools 作用域规则…'
                onChange={(e) => setSampleToolDesc(e.target.value)}
                className='font-mono text-xs leading-5'
              />
            </div>
          </div>

          <div className='space-y-1.5'>
            <Label
              htmlFor='anthropic-brand-preview-user'
              className='text-xs text-muted-foreground'
            >
              样板首轮用户消息（可选，仅锚定标签内生效）
            </Label>
            <Textarea
              id='anthropic-brand-preview-user'
              rows={2}
              value={sampleUserMsg}
              placeholder='可选：粘贴包含 <system-reminder> / <identity> 标签的首轮用户消息，验证标签外正文原样保留…'
              onChange={(e) => setSampleUserMsg(e.target.value)}
              className='font-mono text-xs leading-5'
            />
          </div>

          <div className='flex flex-wrap items-center gap-2.5'>
            <Button
              type='button'
              size='sm'
              data-testid='anthropic-brand-run-preview-btn'
              disabled={!hasInput || Boolean(draftProblem) || loading}
              loading={loading}
              className='h-8 gap-1.5 px-3 text-xs'
              onClick={() => void runPreview()}
            >
              <Play className='size-3.5' aria-hidden />
              运行 Dry-Run 预览
            </Button>

            {result ? (
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='h-8 gap-1 px-2 text-xs text-muted-foreground'
                onClick={() => {
                  setResult(null)
                  setError(null)
                }}
              >
                <RotateCcw className='size-3' aria-hidden />
                清空结果
              </Button>
            ) : null}

            {draftProblem ? (
              <span className='text-xs text-destructive'>
                请先修正规则校验错误再预览：{draftProblem}
              </span>
            ) : (
              <span className='text-[11px] text-muted-foreground'>
                直接使用当前表单草稿（含未保存自定义规则）运行模拟。
              </span>
            )}
          </div>

          {error ? (
            <div
              role='alert'
              className='flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
            >
              <CircleAlert className='mt-0.5 size-3.5 shrink-0' aria-hidden />
              <span>{sanitizeAnthropicUiText(error)}</span>
            </div>
          ) : null}

          {result ? <AnthropicBrandPreviewResultView result={result} /> : null}
        </div>
      ) : null}
    </div>
  )
}

/**
 * 系统提示词 -> Anthropic（Claude）标签页下的前置厂牌与开源模型清洗总控区。
 */
export function AnthropicBrandSanitizerPanel({
  config,
  catalog,
  onChange,
  onPreview,
  defaultCatalogOpen = false,
  defaultPreviewOpen = false,
}: {
  config: AnthropicBrandSanitizerConfig
  catalog?: AnthropicBrandCatalog | null
  onChange: (next: AnthropicBrandSanitizerConfig) => void
  onPreview?: (
    body: AnthropicBrandPreviewRequest
  ) => Promise<AnthropicBrandPreviewResponse>
  defaultCatalogOpen?: boolean
  defaultPreviewOpen?: boolean
}) {
  const enabledCustomCount = config.custom_rules.filter(
    (rule) => rule.enabled
  ).length
  const officialCcExempt =
    catalog?.invariants.official_cc_passthrough_exempt ?? true
  const directExempt = catalog?.invariants.anthropic_direct_exempt ?? true

  return (
    <section
      aria-label='前置厂牌与开源模型清洗'
      data-testid='anthropic-brand-sanitizer-section'
      className='overflow-hidden rounded-2xl border border-border/75 bg-card'
    >
      <div className='space-y-3 border-b border-border/60 px-5 py-4'>
        <div className='flex flex-wrap items-center justify-between gap-3'>
          <div className='flex flex-wrap items-center gap-2'>
            <ShieldCheck className='size-4 shrink-0 text-primary' aria-hidden />
            <h3 className='text-base font-semibold tracking-tight'>
              前置厂牌与开源模型清洗
            </h3>
            <span
              className={cn(
                'rounded-full px-2.5 py-0.5 text-[11px] font-medium',
                config.enabled
                  ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
                  : 'bg-muted text-muted-foreground'
              )}
            >
              {config.enabled ? '已启用' : '已停用'}
            </span>
            <Badge variant='secondary' className='font-normal'>
              {config.replacement_mode === 'blank'
                ? '替换为空白'
                : '替换为 Claude'}
            </Badge>
            <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
              自定义 {enabledCustomCount} / {config.custom_rules.length}
            </span>
          </div>

          <label className='flex cursor-pointer items-center gap-2 text-xs font-medium text-foreground'>
            <Switch
              data-testid='anthropic-brand-master-switch'
              aria-label='启用前置厂牌与开源模型清洗'
              checked={config.enabled}
              onCheckedChange={(checked) =>
                onChange({ ...config, enabled: checked })
              }
            />
            <span>前置清洗总开关</span>
          </label>
        </div>

        <div
          data-testid='anthropic-brand-exempt-badges'
          className='flex flex-wrap items-center gap-2'
        >
          {officialCcExempt ? (
            <div className='inline-flex items-center gap-1.5 rounded-lg border border-ok-2/70 bg-ok-1/45 px-2.5 py-1 text-[11px] font-medium text-ok-5 dark:bg-ok-1/30'>
              <ShieldCheck className='size-3.5 shrink-0' aria-hidden />
              <span>官方 Claude Code 透传已豁免（原样透传保 1h 缓存）</span>
            </div>
          ) : null}
          {directExempt ? (
            <div className='inline-flex items-center gap-1.5 rounded-lg border border-ok-2/70 bg-ok-1/45 px-2.5 py-1 text-[11px] font-medium text-ok-5 dark:bg-ok-1/30'>
              <ShieldCheck className='size-3.5 shrink-0' aria-hidden />
              <span>Anthropic 直连 API Key 已豁免（原样透传）</span>
            </div>
          ) : null}
          <span className='text-xs text-muted-foreground'>
            仅针对非官方第三方请求中的竞品厂牌与开源模型声明执行替换为 Claude
            或空白，绝不改动 Anthropic / Claude 与计费头。
          </span>
        </div>
      </div>

      <div className='space-y-5 px-5 py-4'>
        <AnthropicBrandConfigControls
          config={config}
          catalog={catalog}
          onChange={onChange}
        />

        <AnthropicBrandCatalogSection
          catalog={catalog}
          config={config}
          defaultOpen={defaultCatalogOpen}
        />

        <AnthropicBrandPreviewDrawer
          config={config}
          catalog={catalog}
          onPreview={onPreview}
          defaultOpen={defaultPreviewOpen}
        />
      </div>
    </section>
  )
}
