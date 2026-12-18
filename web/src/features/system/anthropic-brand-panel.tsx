import { useState } from 'react'
import { Check, CircleAlert, Plus, ShieldCheck, Sparkles } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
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
import { buildStableRuleKeys, isReplacementRuleProblem } from './compat-patch'
import { previewAnthropicBrandSanitizer } from './queries'
import {
  FillSampleButton,
  SanitizerCatalogShell,
  SanitizerPreviewDrawerShell,
  renderSanitizerPreviewResult,
  renderSanitizerRadioPills,
  renderSanitizerRuleRow,
  sanitizerTrackTone,
} from './rule-helpers'

import CatalogTrackTabs from './catalog-tabs'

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
  if (!config.enabled) return { label: '总开关已停用', active: false }
  const key = group.config_key
  if (!key) return null
  const val = config[key]
  if (typeof val === 'boolean') {
    return { label: val ? '已开启' : '已关闭', active: val }
  }
  return null
}

function channelDisplayLabel(channel: AnthropicBrandChannel): string {
  if (channel === 'official_cc_passthrough') return '官方 Claude Code 透传'
  if (channel === 'anthropic_direct') return 'Anthropic API Key 直连'
  return '托管第三方请求'
}

function locationDisplayLabel(loc: string): string {
  if (loc === 'user_message') return '首轮用户消息'
  if (loc === 'tools') return '工具描述'
  return '系统提示词'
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

  const ruleKeys = buildStableRuleKeys(customRules, 'brand-rule')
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
          {renderSanitizerRadioPills({
            ariaLabel: '命中替换方式',
            testIdPrefix: 'anthropic-brand-mode',
            options: modeOptions,
            value: config.replacement_mode,
            disabled: !config.enabled,
            onChange: (replacement_mode) =>
              onChange({ ...config, replacement_mode }),
            itemClassName: 'px-2.5 py-1.5 text-xs',
            groupClassName:
              'grid grid-cols-2 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5',
          })}
          {activeModeOption ? (
            <p className='text-[11px] leading-4 text-muted-foreground'>
              {activeModeOption.hint}
            </p>
          ) : null}
        </div>

        <div className='grid gap-2.5 md:grid-cols-3'>
          {BRAND_BOOLEAN_SWITCHES.map((item) => (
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
                checked={config[item.key]}
                disabled={!config.enabled}
                onCheckedChange={(next) =>
                  onChange({ ...config, [item.key]: next })
                }
              />
            </div>
          ))}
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
              return renderSanitizerRuleRow({
                rule,
                index,
                rowKey: ruleKeys[index],
                prefix: 'anthropic-brand',
                noun: '厂牌清洗规则',
                fallbackIdPrefix: 'brand-rule',
                problem,
                replacementProblem: isReplacementRuleProblem(problem),
                maxLabelLength: limits.max_label_length,
                labelPlaceholder: '备注（可选，例如：替换某第三方助手前缀）',
                patternPlaceholder: '例如：You are powered by *',
                replacementPlaceholder: '留空表示直接删除，或填写 Claude 等替换文案',
                scopeOptions: CUSTOM_RULE_SCOPE_OPTIONS,
                deleteTooltip: `删除第 ${index + 1} 条规则`,
                deleteDesc: '删除后将从草稿中移除该条厂牌清洗规则，保存配置后生效。',
                onUpdate: (patch) => updateCustomRule(index, patch),
                onRemove: () => removeCustomRule(index),
              })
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

  const tracks = (catalog?.tracks ?? []).map((t) => ({
    ...t,
    name: sanitizeAnthropicUiText(t.name),
  }))
  const ruleGroups = catalog?.rule_groups ?? []
  const hasInvariantGroups = ruleGroups.some(
    (group) => group.track === 'invariant'
  )
  const filteredGroups =
    trackFilter === 'all'
      ? ruleGroups
      : ruleGroups.filter((group) => group.track === trackFilter)

  return (
    <SanitizerCatalogShell
      open={open}
      onToggleOpen={() => setOpen((prev) => !prev)}
      title='内置规则与三轨作用域总览'
      countText={ruleGroups.length > 0 ? `${ruleGroups.length} 组规则` : null}
      toggleTestId='anthropic-brand-catalog-toggle'
      panelTestId='anthropic-brand-catalog-panel'
      emptyText='内置厂牌与开源模型规则目录由服务端下发，加载路由配置后自动展示。'
      hasCatalog={Boolean(catalog)}
      tracks={tracks}
      renderToggleText={(isOpen) => (isOpen ? '收起内置目录' : '查看内置目录')}
    >
      {catalog ? (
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
                      sanitizerTrackTone(track.id)
                    )}
                  >
                    {track.name}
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
          <CatalogTrackTabs
            ariaLabel='按轨道筛选内置厂牌清洗规则'
            panelIdPrefix='anthropic-brand-tabpanel'
            value={trackFilter}
            onValueChange={setTrackFilter}
            tabs={[
              {
                id: 'all',
                tabId: 'anthropic-brand-tab-all',
                label: `全部（${ruleGroups.length}）`,
              },
              ...tracks.map((track) => ({
                id: track.id,
                tabId: `anthropic-brand-tab-${track.id}`,
                label: `${track.name}（${ruleGroups.filter((group) => group.track === track.id).length}）`,
              })),
              ...(hasInvariantGroups
                ? [
                    {
                      id: 'invariant',
                      tabId: 'anthropic-brand-tab-invariant',
                      label: '豁免与不变量',
                    },
                  ]
                : []),
            ]}
            renderContent={() =>
              filteredGroups.map((group) => {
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
                          sanitizerTrackTone(group.track)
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
              })
            }
          />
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
                      {catalog.invariants
                        .anthropic_claude_and_billing_untouched ? (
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
                      {catalog.invariants
                        .thinking_and_media_blocks_immutable ? (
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
      ) : null}
    </SanitizerCatalogShell>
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
  return renderSanitizerPreviewResult({
    testIdPrefix: 'anthropic-brand-preview',
    positiveBadge: result.exempt || result.changed,
    positiveIcon: result.exempt ? 'shield' : result.changed ? 'check' : null,
    statusText: result.exempt
      ? '已豁免（原样透传）'
      : result.changed
        ? '已触发清洗改写'
        : '内容无变化',
    channelText: channelDisplayLabel(result.channel),
    invariantLabel: 'Anthropic / Claude 保持原样',
    showInvariant: result.invariants.anthropic_claude_preserved,
    toolsUntouchedText:
      result.invariants.tool_name_untouched &&
      result.invariants.tool_schema_untouched
        ? '工具名与 Schema 保持原样'
        : null,
    rulesApplied: result.rules_applied,
    noRulesText: result.exempt
      ? `${channelDisplayLabel(result.channel)}已豁免前置清洗，所有内容保持原样透传。`
      : '本次测试未命中任何规则。',
    customMatches: result.custom_matches,
    sanitizeText: sanitizeAnthropicUiText,
    formatLocation: locationDisplayLabel,
    diffs: [
      {
        show:
          result.before.system.length > 0 ||
          result.after.system.length > 0 ||
          result.system_changed,
        label: '系统提示词',
        before: result.before.system,
        after: result.after.system,
        changed: result.system_changed,
        beforeTestId: 'anthropic-brand-preview-before-system',
        afterTestId: 'anthropic-brand-preview-after-system',
        maxHeightClass: 'max-h-52',
      },
      {
        show:
          result.before.user_message.length > 0 ||
          result.after.user_message.length > 0 ||
          result.user_message_changed,
        label: '首轮用户消息',
        before: result.before.user_message,
        after: result.after.user_message,
        changed: result.user_message_changed,
        beforeTestId: 'anthropic-brand-preview-before-user',
        afterTestId: 'anthropic-brand-preview-after-user',
      },
      {
        show:
          result.before.tool_description.length > 0 ||
          result.after.tool_description.length > 0 ||
          result.tool_description_changed,
        label: '工具描述',
        before: result.before.tool_description,
        after: result.after.tool_description,
        changed: result.tool_description_changed,
        beforeTestId: 'anthropic-brand-preview-before-tool',
        afterTestId: 'anthropic-brand-preview-after-tool',
      },
    ],
  })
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
    <SanitizerPreviewDrawerShell
      open={open}
      onToggleOpen={() => setOpen((prev) => !prev)}
      title='在线预览 / 测试（Dry-Run）'
      toggleTestId='anthropic-brand-preview-toggle'
      panelTestId='anthropic-brand-preview-panel'
      controlsBar={
        <div className='flex flex-wrap items-center gap-2.5'>
          {renderSanitizerRadioPills({
            ariaLabel: '预览通道',
            testIdPrefix: 'anthropic-brand-preview-channel',
            options: PREVIEW_CHANNEL_OPTIONS,
            value: channel,
            onChange: setChannel,
          })}
          <FillSampleButton
            testId='anthropic-brand-preview-fill-sample'
            onClick={() => {
              setSampleSystem(SAMPLE_PREVIEW_SYSTEM)
              setSampleUserMsg(SAMPLE_PREVIEW_USER_MSG)
              setSampleToolDesc(SAMPLE_PREVIEW_TOOL_DESC)
            }}
          />
        </div>
      }
      exemptBanner={
        isExemptChannel ? (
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
        ) : null
      }
      primaryField={{
        id: 'anthropic-brand-preview-system',
        label: '样板系统提示词（system）',
        value: sampleSystem,
        placeholder:
          '粘贴要测试的系统提示词，将直接按当前草稿（含替换方式与未保存自定义规则）运行清洗…',
        onChange: setSampleSystem,
      }}
      toolField={{
        id: 'anthropic-brand-preview-tool',
        label: '样板工具描述（可选，tools[].description）',
        value: sampleToolDesc,
        placeholder:
          '可选：粘贴工具描述文本，验证工具描述清洗与 tools 作用域规则…',
        onChange: setSampleToolDesc,
      }}
      userField={{
        id: 'anthropic-brand-preview-user',
        label: '样板首轮用户消息（可选，仅锚定标签内生效）',
        value: sampleUserMsg,
        placeholder:
          '可选：粘贴包含 <system-reminder> / <identity> 标签的首轮用户消息，验证标签外正文原样保留…',
        onChange: setSampleUserMsg,
      }}
      runButtonTestId='anthropic-brand-run-preview-btn'
      runButtonLabel='运行 Dry-Run 预览'
      canRun={hasInput}
      loading={loading}
      draftProblem={draftProblem}
      hasResult={Boolean(result)}
      error={error ? sanitizeAnthropicUiText(error) : null}
      onRun={() => void runPreview()}
      onClearResult={() => {
        setResult(null)
        setError(null)
      }}
      resultNode={
        result ? <AnthropicBrandPreviewResultView result={result} /> : null
      }
    />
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
