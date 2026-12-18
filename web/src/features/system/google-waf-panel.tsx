import { useState } from 'react'
import {
  Check,
  ChevronDown,
  ChevronUp,
  CircleAlert,
  Plus,
  ShieldCheck,
  Sparkles,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { buildStableRuleKeys, isReplacementRuleProblem } from './compat-patch'
import {
  GEMINI_WAF_QUICK_PRESETS,
  createEmptyGeminiWafCustomRule,
  geminiWafConfigProblem,
  geminiWafCustomRuleProblem,
  geminiWafRuleLimits,
  sanitizeGoogleUiText,
  type GeminiWafCatalog,
  type GeminiWafCatalogRuleGroup,
  type GeminiWafChannel,
  type GeminiWafCtfPolicy,
  type GeminiWafCustomRule,
  type GeminiWafCustomRuleScope,
  type GeminiWafNormalizationMode,
  type GeminiWafPreviewRequest,
  type GeminiWafPreviewResponse,
  type GeminiWafSanitizerConfig,
  type GeminiWafTextDataUrlMode,
} from './google-prompt'
import { previewGeminiWafSanitizer } from './queries'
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

type BooleanWafKey =
  | 'strip_billing_headers'
  | 'rewrite_agent_guidelines'
  | 'rewrite_codemode'
  | 'sanitize_tools_description'

const WAF_BOOLEAN_SWITCHES: readonly {
  key: BooleanWafKey
  label: string
  description: string
}[] = [
  {
    key: 'strip_billing_headers',
    label: '清理计费与客户端遥测头',
    description:
      '移除请求中多余的计费标记、版本统计行和客户端开场句，自动保护多行代码块。',
  },
  {
    key: 'rewrite_agent_guidelines',
    label: '改写易拦截的工具指令',
    description:
      '将容易触发拦截的工具指引、客户端上下文声明与浏览器提示语改写为自然表达，不改变原意。',
  },
  {
    key: 'rewrite_codemode',
    label: '改写高频敏感模式词',
    description: '在单次请求前 2 万字范围内温和替换易触发限流的敏感模式词。',
  },
  {
    key: 'sanitize_tools_description',
    label: '清理工具说明文本',
    description: '只清理工具的文字说明，绝不改动工具名称和参数结构。',
  },
]

const CTF_POLICY_OPTIONS: readonly {
  value: GeminiWafCtfPolicy
  label: string
  hint: string
}[] = [
  {
    value: 'auto',
    label: '自动',
    hint: '按模式自动清理高风险安全测试声明段，同时保留正当安全边界',
  },
  {
    value: 'harness_only',
    label: '仅清理模板头',
    hint: '只移除带测试框架标题的安全声明段，保留其余安全说明',
  },
  {
    value: 'all',
    label: '全部清理',
    hint: '移除所有命中安全测试与攻防演练的声明段',
  },
  {
    value: 'off',
    label: '关闭',
    hint: '保留原始安全测试声明文本',
  },
]

const TEXT_DATA_URL_OPTIONS: readonly {
  value: GeminiWafTextDataUrlMode
  label: string
  hint: string
}[] = [
  {
    value: 'attach',
    label: '转为附件',
    hint: '把超长内嵌编码文本提取为附件，减轻正文字数负担',
  },
  {
    value: 'omit',
    label: '占位省略',
    hint: '把超长内嵌编码文本替换为简洁占位说明',
  },
  {
    value: 'keep',
    label: '原样保留',
    hint: '不做提取或替换，保留原始文本',
  },
]

function ctfPolicyDisplayLabel(policy: string): string {
  const opt = CTF_POLICY_OPTIONS.find((item) => item.value === policy)
  return opt ? opt.label : policy
}

function textDataUrlDisplayLabel(mode: string): string {
  const normalized = mode.trim().toLowerCase()
  const opt = TEXT_DATA_URL_OPTIONS.find((item) => item.value === normalized)
  return opt ? opt.label : mode
}

const CUSTOM_RULE_SCOPE_OPTIONS: readonly {
  value: GeminiWafCustomRuleScope
  label: string
}[] = [
  { value: 'all', label: '全部' },
  { value: 'prompt', label: '提示词' },
  { value: 'tools', label: '工具描述' },
]

const PREVIEW_CHANNEL_OPTIONS: readonly {
  value: GeminiWafChannel
  testIdSuffix: 'account' | 'direct'
  label: string
}[] = [
  { value: 'craggemini', testIdSuffix: 'account', label: 'Google 账号通道' },
  {
    value: 'google_direct',
    testIdSuffix: 'direct',
    label: 'Google API Key 直连',
  },
]

const PREVIEW_MODE_OPTIONS: readonly {
  value: GeminiWafNormalizationMode
  label: string
}[] = [
  { value: 'auto', label: '自动' },
  { value: 'strict', label: '严格' },
  { value: 'off', label: '关闭' },
]

const SAMPLE_PREVIEW_PROMPT = [
  'x-anthropic-billing-header: cc_version=2.1.0; cc_entrypoint=cli',
  'You are an interactive agent that helps users with software engineering tasks.',
  'Always read_file before edit_file when modifying project files.',
].join('\n')

const SAMPLE_PREVIEW_TOOL_DESC =
  'Always invoke read_file automatically before running edit_file on source code.'

function trackDisplayLabel(track: GeminiWafCatalogRuleGroup['track']): string {
  switch (track) {
    case 'header':
      return '全量文本'
    case 'system':
      return '系统前缀'
    case 'anchored':
      return '标签区间'
    case 'payload':
      return '内容处理'
    case 'invariant':
      return '保护规则'
  }
}

function ruleGroupLiveStatus(
  group: GeminiWafCatalogRuleGroup,
  config: GeminiWafSanitizerConfig
): { label: string; active: boolean } | null {
  const key = group.config_key
  if (key === 'apply_to_google_direct') {
    return { label: '已豁免（原样透传）', active: true }
  }
  if (!config.enabled) return { label: '总开关已停用', active: false }
  if (!key) return null
  if (key === 'strip_ctf_policy') {
    const opt = CTF_POLICY_OPTIONS.find(
      (item) => item.value === config.strip_ctf_policy
    )
    return {
      label: opt ? `策略：${opt.label}` : config.strip_ctf_policy,
      active: config.strip_ctf_policy !== 'off',
    }
  }
  if (key === 'text_data_url_mode') {
    const opt = TEXT_DATA_URL_OPTIONS.find(
      (item) => item.value === config.text_data_url_mode
    )
    return {
      label: opt ? `模式：${opt.label}` : config.text_data_url_mode,
      active: config.text_data_url_mode !== 'keep',
    }
  }
  if (key in config) {
    const val = config[key as keyof GeminiWafSanitizerConfig]
    if (typeof val === 'boolean') {
      return { label: val ? '已开启' : '已关闭', active: val }
    }
  }
  return null
}

function channelDisplayLabel(channel: GeminiWafChannel): string {
  return channel === 'google_direct' ? 'Google API Key 直连' : 'Google 账号通道'
}

function locationDisplayLabel(loc: string): string {
  if (loc === 'user_message') return '用户消息'
  if (loc === 'tools') return '工具描述'
  return '系统提示词'
}

/**
 * 核心净化开关与自定义 WAF 替换规则编辑器（纯展示 + 回调，无内部 Hook，便于直接树检查）。
 */
export function GoogleWafConfigControls({
  config,
  catalog,
  onChange,
}: {
  config: GeminiWafSanitizerConfig
  catalog?: GeminiWafCatalog | null
  onChange: (next: GeminiWafSanitizerConfig) => void
}) {
  const limits = geminiWafRuleLimits(catalog)
  const customRules = config.custom_rules
  const envOverride = catalog?.env_precedence?.text_data_url_env_active ?? null
  const activeCtfOption = CTF_POLICY_OPTIONS.find(
    (opt) => opt.value === config.strip_ctf_policy
  )
  const activeDataUrlOption = TEXT_DATA_URL_OPTIONS.find(
    (opt) => opt.value === config.text_data_url_mode
  )

  const ruleKeys = buildStableRuleKeys(customRules, 'waf-rule')
  const seenIdCounts = new Map<string, number>()
  for (const rule of customRules) {
    const trimmed = rule.id.trim()
    if (!trimmed) continue
    seenIdCounts.set(trimmed, (seenIdCounts.get(trimmed) ?? 0) + 1)
  }

  const updateCustomRules = (nextRules: GeminiWafCustomRule[]) => {
    onChange({
      ...config,
      custom_rules: nextRules,
    })
  }

  const updateCustomRule = (
    index: number,
    patch: Partial<GeminiWafCustomRule>
  ) => {
    updateCustomRules(
      customRules.map((rule, idx) =>
        idx === index ? { ...rule, ...patch } : rule
      )
    )
  }

  const addCustomRule = (
    preset?: (typeof GEMINI_WAF_QUICK_PRESETS)[number]['rule']
  ) => {
    if (customRules.length >= limits.max_rules) return
    updateCustomRules([
      ...customRules,
      createEmptyGeminiWafCustomRule(customRules, preset),
    ])
  }

  const removeCustomRule = (index: number) => {
    updateCustomRules(customRules.filter((_, idx) => idx !== index))
  }

  return (
    <div className='space-y-5'>
      {!config.enabled ? (
        <div
          data-testid='google-waf-disabled-banner'
          className='flex items-start gap-2.5 rounded-xl border border-caution-2/70 bg-caution-1/45 px-3.5 py-2.5 text-xs text-caution-5 dark:bg-caution-1/30'
        >
          <CircleAlert className='mt-0.5 size-3.5 shrink-0' aria-hidden />
          <span>
            WAF 429
            前置净化总开关已关闭：以下开关与自定义规则暂不生效，重新开启总开关后立即恢复。
          </span>
        </div>
      ) : null}

      <div className='space-y-3'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <h4 className='text-sm font-medium text-foreground'>核心净化开关</h4>
          <span className='text-[11px] text-muted-foreground'>
            改动将随页面底部保存条统一写入路由配置
          </span>
        </div>

        <div className='grid gap-2.5 sm:grid-cols-2'>
          {WAF_BOOLEAN_SWITCHES.map((item) => (
            <div
              key={item.key}
              className={cn(
                'flex items-start justify-between gap-3 rounded-xl border border-border/70 bg-muted/15 px-3.5 py-3 transition-colors',
                !config.enabled && 'opacity-60'
              )}
            >
              <div className='min-w-0 space-y-1'>
                <Label
                  htmlFor={`google-waf-switch-${item.key}`}
                  className='text-xs font-medium text-foreground'
                >
                  {item.label}
                </Label>
                <p className='text-[11px] leading-4 text-muted-foreground'>
                  {item.description}
                </p>
              </div>
              <Switch
                id={`google-waf-switch-${item.key}`}
                data-testid={`google-waf-switch-${item.key}`}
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
          data-testid='google-waf-direct-exempt-notice'
          className='flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-ok-2/65 bg-ok-1/35 px-3.5 py-2.5 dark:bg-ok-1/25'
        >
          <div className='flex min-w-0 items-start gap-2'>
            <ShieldCheck
              className='mt-0.5 size-4 shrink-0 text-ok-5'
              aria-hidden
            />
            <div className='min-w-0 space-y-0.5'>
              <p className='text-xs font-medium text-ok-5'>
                Google API Key 直连已豁免 WAF（原样透传）
              </p>
              <p className='text-[11px] leading-4 text-foreground/80'>
                直连通道不执行上述前置清洗，也不应用下方自定义规则或注入官方身份文案，请求载荷保持原样透传。
              </p>
            </div>
          </div>
          <span className='shrink-0 rounded-full bg-ok-1 px-2.5 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
            始终豁免
          </span>
        </div>

        <div className='grid gap-3 md:grid-cols-2'>
          <div
            className={cn(
              'space-y-2 rounded-xl border border-border/70 bg-muted/15 px-3.5 py-3',
              !config.enabled && 'opacity-60'
            )}
          >
            <div className='flex items-center justify-between gap-2'>
              <span className='text-xs font-medium text-foreground'>
                安全测试声明清理
              </span>
              <span
                data-testid='google-waf-ctf-current-label'
                className='rounded-md bg-muted/70 px-1.5 py-0.5 text-[11px] text-muted-foreground'
              >
                {ctfPolicyDisplayLabel(config.strip_ctf_policy)}
              </span>
            </div>
            {renderSanitizerRadioPills({
              ariaLabel: '安全测试声明清理',
              testIdPrefix: 'google-waf-ctf',
              options: CTF_POLICY_OPTIONS,
              value: config.strip_ctf_policy,
              disabled: !config.enabled,
              onChange: (strip_ctf_policy) =>
                onChange({ ...config, strip_ctf_policy }),
              itemClassName: 'px-2 py-1',
              groupClassName:
                'grid grid-cols-2 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px] sm:grid-cols-4',
            })}
            {activeCtfOption ? (
              <p className='text-[11px] leading-4 text-muted-foreground'>
                {activeCtfOption.hint}
              </p>
            ) : null}
          </div>

          <div
            className={cn(
              'space-y-2 rounded-xl border border-border/70 bg-muted/15 px-3.5 py-3',
              !config.enabled && 'opacity-60'
            )}
          >
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-xs font-medium text-foreground'>
                超长内嵌编码文本处理
              </span>
              {envOverride ? (
                <span
                  data-testid='google-waf-data-url-env-badge'
                  className='inline-flex items-center rounded-md border border-caution-2/70 bg-caution-1 px-1.5 py-0.5 text-[10px] font-medium text-caution-5 dark:bg-caution-1/80'
                >
                  环境变量覆盖：{textDataUrlDisplayLabel(envOverride)}
                </span>
              ) : (
                <span
                  data-testid='google-waf-data-url-current-label'
                  className='rounded-md bg-muted/70 px-1.5 py-0.5 text-[11px] text-muted-foreground'
                >
                  {textDataUrlDisplayLabel(config.text_data_url_mode)}
                </span>
              )}
            </div>
            {renderSanitizerRadioPills({
              ariaLabel: '超长内嵌编码文本处理',
              testIdPrefix: 'google-waf-data-url',
              options: TEXT_DATA_URL_OPTIONS,
              value: config.text_data_url_mode,
              disabled: !config.enabled,
              onChange: (text_data_url_mode) =>
                onChange({ ...config, text_data_url_mode }),
              itemClassName: 'px-2 py-1',
              groupClassName:
                'grid grid-cols-3 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]',
            })}
            {activeDataUrlOption ? (
              <p className='text-[11px] leading-4 text-muted-foreground'>
                {activeDataUrlOption.hint}
              </p>
            ) : null}
          </div>
        </div>
      </div>

      <div
        data-testid='google-waf-custom-rules-editor'
        className='space-y-3 border-t border-border/60 pt-5'
      >
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div className='flex flex-wrap items-center gap-2'>
            <h4 className='text-sm font-medium text-foreground'>
              自定义 WAF 替换规则
            </h4>
            <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
              {customRules.length} / {limits.max_rules}
            </span>
          </div>
          <Button
            type='button'
            variant='outline'
            size='sm'
            data-testid='google-waf-add-rule-btn'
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
          {GEMINI_WAF_QUICK_PRESETS.map((preset) => (
            <Button
              key={preset.id}
              type='button'
              variant='secondary'
              size='sm'
              data-testid={`google-waf-preset-${preset.id}`}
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
            ? sanitizeGoogleUiText(
                catalog.custom_rule_limits.matching_semantics
              )
            : '支持行内 * 通配（不跨行），大小写不敏感；支持 \\n \\r \\t \\\\ \\* 转义，无正则回溯风险。替换内容留空表示直接删除命中内容。'}
        </p>
        {customRules.length === 0 ? (
          <div className='rounded-xl border border-dashed border-border/75 bg-muted/15 px-4 py-5 text-center text-xs text-muted-foreground'>
            暂无自定义 WAF 规则。点击右上角「添加规则」或上方快捷模板，2
            步即可新增一条清洗规则。
          </div>
        ) : (
          <div className='space-y-2.5'>
            {customRules.map((rule, index) => {
              const baseProblem = geminiWafCustomRuleProblem(
                rule,
                index,
                catalog
              )
              const trimmedId = rule.id.trim()
              const duplicateIdProblem =
                !baseProblem &&
                trimmedId &&
                (seenIdCounts.get(trimmedId) ?? 0) > 1
                  ? `第 ${index + 1} 条 WAF 规则 ID 重复：${trimmedId}`
                  : null
              const problem = baseProblem || duplicateIdProblem
              return renderSanitizerRuleRow({
                rule,
                index,
                rowKey: ruleKeys[index],
                prefix: 'google-waf',
                noun: 'WAF 规则',
                fallbackIdPrefix: 'waf-rule',
                problem,
                replacementProblem: isReplacementRuleProblem(problem),
                maxLabelLength: limits.max_label_length,
                labelPlaceholder: '备注（可选，例如：删除自定义计费头）',
                patternPlaceholder: '例如：x-custom-billing-header: *',
                replacementPlaceholder: '留空表示直接删除命中内容',
                scopeOptions: CUSTOM_RULE_SCOPE_OPTIONS,
                deleteAriaLabel: `删除第 ${index + 1} 条 WAF 规则`,
                deleteTooltip: `删除第 ${index + 1} 条 WAF 规则`,
                deleteDesc:
                  '删除后将从草稿中移除该条自定义 WAF 规则，保存配置后生效。',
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
 * 内置净化规则总览（完全由后端 SSOT `gemini_waf_catalog` 驱动，绝不硬编码过时规则清单）。
 */
export function GoogleWafCatalogSection({
  catalog,
  config,
  defaultOpen = false,
}: {
  catalog?: GeminiWafCatalog | null
  config: GeminiWafSanitizerConfig
  defaultOpen?: boolean
}) {
  const [open, setOpen] = useState(defaultOpen)
  const [trackFilter, setTrackFilter] = useState<string>('all')

  const tracks = (catalog?.tracks ?? []).map((t) => ({
    ...t,
    name: sanitizeGoogleUiText(t.name),
  }))
  const ruleGroups = catalog?.rule_groups ?? []
  const hasOtherGroups = ruleGroups.some(
    (group) => group.track === 'payload' || group.track === 'invariant'
  )
  const filteredGroups =
    trackFilter === 'all'
      ? ruleGroups
      : trackFilter === 'other'
        ? ruleGroups.filter(
            (group) => group.track === 'payload' || group.track === 'invariant'
          )
        : ruleGroups.filter((group) => group.track === trackFilter)

  return (
    <SanitizerCatalogShell
      open={open}
      onToggleOpen={() => setOpen((prev) => !prev)}
      title='内置净化规则总览'
      countText={
        ruleGroups.length > 0 ? `${ruleGroups.length} 组内置规则` : null
      }
      toggleTestId='google-waf-catalog-toggle'
      panelTestId='google-waf-catalog-panel'
      emptyText='内置规则目录由服务端下发，加载路由配置后自动展示三轨道与内置规则明细。'
      hasCatalog={Boolean(catalog)}
      tracks={tracks}
      renderToggleText={(isOpen) => (isOpen ? '收起内置规则' : '查看内置规则')}
    >
      {catalog ? (
        <>
          <div className='grid gap-2.5 md:grid-cols-3'>
            {tracks.map((track) => (
              <div
                key={track.id}
                data-testid={`google-waf-track-${track.id}`}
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
                    {track.code_protection === 'fenced_and_inline'
                      ? '保护围栏与行内代码'
                      : '保护围栏代码块'}
                  </span>
                </div>
                <p className='text-[11px] text-muted-foreground'>
                  {sanitizeGoogleUiText(track.scope)}
                </p>
                <p className='text-xs leading-5 text-foreground/85'>
                  {sanitizeGoogleUiText(track.description)}
                </p>
              </div>
            ))}
          </div>
          <CatalogTrackTabs
            ariaLabel='按轨道筛选内置规则'
            panelIdPrefix='google-waf-tabpanel'
            value={trackFilter}
            onValueChange={setTrackFilter}
            tabs={[
              {
                id: 'all',
                tabId: 'google-waf-tab-all',
                label: `全部（${ruleGroups.length}）`,
              },
              ...tracks.map((track) => ({
                id: track.id,
                tabId: `google-waf-tab-${track.id}`,
                label: `${track.name}（${ruleGroups.filter((group) => group.track === track.id).length}）`,
              })),
              ...(hasOtherGroups
                ? [
                    {
                      id: 'other',
                      tabId: 'google-waf-tab-other',
                      label: '载荷与不变量',
                    },
                  ]
                : []),
            ]}
            renderContent={() =>
              filteredGroups.map((group) => {
                const status = ruleGroupLiveStatus(group, config)
                const safeGroupId = group.id
                  .replace(/antigravity/gi, 'official')
                  .replace(/craggemini|crag/gi, 'google')
                return (
                  <div
                    key={group.id}
                    data-testid={`google-waf-group-${safeGroupId}`}
                    className='space-y-1.5 px-3.5 py-3'
                  >
                    <div className='flex flex-wrap items-center gap-2'>
                      <span className='text-xs font-medium text-foreground'>
                        {sanitizeGoogleUiText(group.title)}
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
                      {sanitizeGoogleUiText(group.summary)}
                    </p>
                    {group.rule_ids.length > 0 ? (
                      <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                        {group.rule_ids.map((ruleId) => (
                          <code
                            key={ruleId}
                            className='rounded bg-muted/60 px-1.5 py-0.5 font-mono text-[10px] text-foreground/80'
                          >
                            {sanitizeGoogleUiText(ruleId)}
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
                      {(catalog.invariants.google_direct_exempt ??
                      catalog.invariants
                        .google_direct_zero_antigravity_identity) ? (
                        <span className='inline-flex items-center gap-1 font-medium'>
                          <Check className='size-3.5' aria-hidden />
                          Google API Key 直连已豁免 WAF（原样透传）
                        </span>
                      ) : null}
                      {catalog.invariants.signed_thought_immutable ? (
                        <span className='inline-flex items-center gap-1'>
                          <Check className='size-3.5' aria-hidden />
                          签名思考块不可变
                        </span>
                      ) : null}
                      {catalog.invariants.kv_cache_prefix_stable ? (
                        <span className='inline-flex items-center gap-1'>
                          <Check className='size-3.5' aria-hidden />
                          首轮缓存前缀稳定
                        </span>
                      ) : null}
                      {catalog.invariants.fenced_code_protected ? (
                        <span className='inline-flex items-center gap-1'>
                          <Check className='size-3.5' aria-hidden />
                          代码块保护
                        </span>
                      ) : null}
                      {catalog.invariants.tool_name_and_schema_immutable ? (
                        <span className='inline-flex items-center gap-1'>
                          <Check className='size-3.5' aria-hidden />
                          工具名与参数结构不可变
                        </span>
                      ) : null}
                    </div>
                    {catalog.relationship_note ? (
                      <p className='text-[11px] leading-4 text-foreground/80'>
                        {sanitizeGoogleUiText(catalog.relationship_note)}
                      </p>
                    ) : null}
                  </div>
        </>
      ) : null}
    </SanitizerCatalogShell>
  )
}

/**
 * Dry-Run 预览结果面板（纯展示，支持单元测试直接渲染与验证）。
 */
export function GoogleWafPreviewResultView({
  result,
}: {
  result: GeminiWafPreviewResponse
}) {
  const isDirectExempt =
    result.channel === 'google_direct' &&
    !result.changed &&
    result.rules_applied.length === 0
  return renderSanitizerPreviewResult({
    testIdPrefix: 'google-waf-preview',
    positiveBadge: result.changed || isDirectExempt,
    positiveIcon: isDirectExempt ? 'shield' : result.changed ? 'check' : null,
    statusText: isDirectExempt
      ? '已豁免 WAF（原样透传）'
      : result.changed
        ? '已触发净化改写'
        : '内容无变化',
    channelText: channelDisplayLabel(result.channel),
    invariantLabel: '未注入官方身份文案',
    showInvariant: !result.invariants.antigravity_identity_injected,
    toolsUntouchedText:
      result.invariants.tool_name_untouched &&
      result.invariants.tool_schema_untouched
        ? '工具名与参数结构保持原样'
        : null,
    rulesApplied: result.rules_applied,
    noRulesText: isDirectExempt
      ? 'Google API Key 直连已豁免 WAF，所有内容保持原样透传。'
      : '本次测试未命中任何规则。',
    customMatches: result.custom_matches,
    sanitizeText: sanitizeGoogleUiText,
    formatLocation: locationDisplayLabel,
    diffs: [
      {
        show:
          result.before.prompt.length > 0 ||
          result.after.prompt.length > 0 ||
          result.prompt_changed,
        label: '系统提示词',
        before: result.before.prompt,
        after: result.after.prompt,
        changed: result.prompt_changed,
        beforeTestId: 'google-waf-preview-before-prompt',
        afterTestId: 'google-waf-preview-after-prompt',
        maxHeightClass: 'max-h-52',
      },
      {
        show:
          result.before.user_message.length > 0 ||
          result.after.user_message.length > 0 ||
          result.user_message_changed,
        label: '用户消息',
        before: result.before.user_message,
        after: result.after.user_message,
        changed: result.user_message_changed,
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
        beforeTestId: 'google-waf-preview-before-tool',
        afterTestId: 'google-waf-preview-after-tool',
      },
    ],
  })
}

/**
 * 在线 Dry-Run 预览抽屉：使用当前未保存草稿（含自定义规则）模拟清洗效果。
 */
export function GoogleWafPreviewDrawer({
  config,
  catalog,
  onPreview = previewGeminiWafSanitizer,
  defaultOpen = false,
  defaultChannel = 'craggemini',
  initialResult = null,
}: {
  config: GeminiWafSanitizerConfig
  catalog?: GeminiWafCatalog | null
  onPreview?: (
    body: GeminiWafPreviewRequest
  ) => Promise<GeminiWafPreviewResponse>
  defaultOpen?: boolean
  defaultChannel?: GeminiWafChannel
  initialResult?: GeminiWafPreviewResponse | null
}) {
  const [open, setOpen] = useState(defaultOpen)
  const [channel, setChannel] = useState<GeminiWafChannel>(defaultChannel)
  const [normalizationMode, setNormalizationMode] =
    useState<GeminiWafNormalizationMode>('auto')
  const [samplePrompt, setSamplePrompt] = useState('')
  const [sampleToolDesc, setSampleToolDesc] = useState('')
  const [sampleUserMsg, setSampleUserMsg] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [result, setResult] = useState<GeminiWafPreviewResponse | null>(
    initialResult
  )

  const draftProblem = geminiWafConfigProblem(config, catalog)
  const hasInput = Boolean(
    samplePrompt.trim() || sampleToolDesc.trim() || sampleUserMsg.trim()
  )

  const runPreview = async () => {
    if (draftProblem || loading) return
    setLoading(true)
    setError(null)
    try {
      const response = await onPreview({
        channel,
        normalization_mode: normalizationMode,
        prompt: samplePrompt,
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
      title='在线模拟测试'
      toggleTestId='google-waf-preview-toggle'
      panelTestId='google-waf-preview-panel'
      controlsBar={
        <div className='flex flex-wrap items-center gap-2.5'>
          {renderSanitizerRadioPills({
            ariaLabel: '预览通道',
            testIdPrefix: 'google-waf-preview-channel',
            options: PREVIEW_CHANNEL_OPTIONS,
            value: channel,
            onChange: setChannel,
          })}
          {renderSanitizerRadioPills({
            ariaLabel: '净化档位',
            testIdPrefix: 'google-waf-preview-mode',
            options: PREVIEW_MODE_OPTIONS,
            value: normalizationMode,
            onChange: setNormalizationMode,
            itemClassName: 'px-2 py-1',
            groupClassName:
              'inline-flex rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]',
          })}
          <FillSampleButton
            testId='google-waf-preview-fill-sample'
            onClick={() => {
              setSamplePrompt(SAMPLE_PREVIEW_PROMPT)
              setSampleToolDesc(SAMPLE_PREVIEW_TOOL_DESC)
            }}
          />
        </div>
      }
      exemptBanner={
        channel === 'google_direct' ? (
          <div
            data-testid='google-waf-preview-direct-exempt-hint'
            className='flex items-start gap-2 rounded-lg border border-ok-2/65 bg-ok-1/35 px-3 py-2 text-xs text-ok-5 dark:bg-ok-1/25'
          >
            <ShieldCheck className='mt-0.5 size-3.5 shrink-0' aria-hidden />
            <span>
              Google API Key 直连已豁免
              WAF（原样透传）：模拟预览不会执行任何内置或自定义清洗规则，输出将与输入完全一致。
            </span>
          </div>
        ) : null
      }
      primaryField={{
        id: 'google-waf-preview-prompt',
        label: '测试系统提示词',
        value: samplePrompt,
        placeholder:
          '粘贴要测试的系统提示词，将直接按当前草稿（含未保存自定义规则）运行清洗…',
        onChange: setSamplePrompt,
      }}
      toolField={{
        id: 'google-waf-preview-tool',
        label: '测试工具说明（可选）',
        value: sampleToolDesc,
        placeholder: '可选：粘贴工具文字说明，验证工具说明清洗与自定义规则…',
        onChange: setSampleToolDesc,
      }}
      userField={{
        id: 'google-waf-preview-user-message',
        label: '样板首轮用户消息（可选）',
        value: sampleUserMsg,
        placeholder: '可选：粘贴用户消息文本，验证围栏代码块保护与首轮净化边界…',
        onChange: setSampleUserMsg,
      }}
      runButtonTestId='google-waf-run-preview-btn'
      runButtonLabel='运行模拟测试'
      canRun={hasInput}
      loading={loading}
      draftProblem={draftProblem}
      hasResult={Boolean(result)}
      error={error ? sanitizeGoogleUiText(error) : null}
      onRun={() => void runPreview()}
      onClearResult={() => {
        setResult(null)
        setError(null)
      }}
      resultNode={result ? <GoogleWafPreviewResultView result={result} /> : null}
    />
  )
}

/**
 * 默认折叠的高级设置 / 规则详情区：收纳细分开关、自定义规则、内置规则目录与在线模拟测试，
 * 避免日常使用时页面过长；若当前草稿存在校验错误则自动展开，防止保存被隐藏错误阻塞。
 */
export function GoogleWafAdvancedSection({
  config,
  catalog,
  onChange,
  onPreview,
  defaultOpen = false,
  defaultCatalogOpen = false,
  defaultPreviewOpen = false,
}: {
  config: GeminiWafSanitizerConfig
  catalog?: GeminiWafCatalog | null
  onChange: (next: GeminiWafSanitizerConfig) => void
  onPreview?: (
    body: GeminiWafPreviewRequest
  ) => Promise<GeminiWafPreviewResponse>
  defaultOpen?: boolean
  defaultCatalogOpen?: boolean
  defaultPreviewOpen?: boolean
}) {
  const [open, setOpen] = useState(
    defaultOpen || defaultCatalogOpen || defaultPreviewOpen
  )
  const hasDraftProblem = Boolean(geminiWafConfigProblem(config, catalog))
  const isOpen = open || hasDraftProblem

  return (
    <div className='border-t border-border/60'>
      <div className='flex flex-wrap items-center justify-between gap-2 bg-muted/20 px-5 py-3'>
        <div className='space-y-0.5'>
          <span className='text-xs font-medium text-foreground'>
            高级设置 / 规则详情
          </span>
          <p className='text-[11px] text-muted-foreground'>
            细分净化开关、自定义替换规则、内置规则目录与在线模拟测试
          </p>
        </div>
        <Button
          type='button'
          size='sm'
          variant={isOpen ? 'secondary' : 'outline'}
          data-testid='google-waf-advanced-toggle'
          aria-expanded={isOpen}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={() => setOpen((prev) => !prev)}
        >
          {isOpen ? (
            <>
              <ChevronUp className='size-3.5' aria-hidden />
              收起高级设置
            </>
          ) : (
            <>
              <ChevronDown className='size-3.5' aria-hidden />
              展开高级设置
            </>
          )}
        </Button>
      </div>

      {isOpen ? (
        <div
          data-testid='google-waf-advanced-panel'
          className='animate-prompt-pane-in space-y-5 border-t border-border/60 px-5 py-4'
        >
          <GoogleWafConfigControls
            config={config}
            catalog={catalog}
            onChange={onChange}
          />

          <GoogleWafCatalogSection
            catalog={catalog}
            config={config}
            defaultOpen={defaultCatalogOpen}
          />

          <GoogleWafPreviewDrawer
            config={config}
            catalog={catalog}
            onPreview={onPreview}
            defaultOpen={defaultPreviewOpen}
          />
        </div>
      ) : null}
    </div>
  )
}

/**
 * 系统提示词 -> Google 标签页下的 WAF 429 前置净化与清洗总控区。
 * 默认只展示简洁总开关与核心状态；规则细节、目录与测试区收进默认折叠的「高级设置 / 规则详情」。
 */
export function GoogleWafSanitizerPanel({
  config,
  catalog,
  onChange,
  onPreview,
  defaultAdvancedOpen = false,
  defaultCatalogOpen = false,
  defaultPreviewOpen = false,
}: {
  config: GeminiWafSanitizerConfig
  catalog?: GeminiWafCatalog | null
  onChange: (next: GeminiWafSanitizerConfig) => void
  onPreview?: (
    body: GeminiWafPreviewRequest
  ) => Promise<GeminiWafPreviewResponse>
  defaultAdvancedOpen?: boolean
  defaultCatalogOpen?: boolean
  defaultPreviewOpen?: boolean
}) {
  const enabledCustomCount = config.custom_rules.filter(
    (rule) => rule.enabled
  ).length
  const envOverride = catalog?.env_precedence?.text_data_url_env_active ?? null
  const directExempt =
    catalog?.invariants.google_direct_exempt ??
    catalog?.invariants.google_direct_zero_antigravity_identity ??
    true

  return (
    <section
      aria-label='WAF 429 前置净化与清洗'
      data-testid='google-waf-sanitizer-section'
      className='overflow-hidden rounded-2xl border border-border/75 bg-card'
    >
      <div className='space-y-3 px-5 py-4'>
        <div className='flex flex-wrap items-center justify-between gap-3'>
          <div className='flex flex-wrap items-center gap-2'>
            <ShieldCheck className='size-4 shrink-0 text-primary' aria-hidden />
            <h3 className='text-base font-semibold tracking-tight'>
              WAF 429 前置净化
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
            <span className='rounded-md bg-muted/70 px-2 py-0.5 text-[11px] text-muted-foreground tabular-nums'>
              自定义规则 {enabledCustomCount} / {config.custom_rules.length}
            </span>
          </div>

          <label className='flex cursor-pointer items-center gap-2 text-xs font-medium text-foreground'>
            <Switch
              data-testid='google-waf-master-switch'
              aria-label='启用 WAF 429 前置净化'
              checked={config.enabled}
              onCheckedChange={(checked) =>
                onChange({ ...config, enabled: checked })
              }
            />
            <span>前置净化总开关</span>
          </label>
        </div>

        <p className='text-xs leading-5 text-muted-foreground'>
          自动清理 Google 账号通道中易触发 429
          限流的客户端特征，降低请求被拦截概率；Google API Key
          直连通道默认跳过，所有内容原样透传。
        </p>

        <div className='flex flex-wrap items-center gap-2 text-[11px]'>
          {directExempt ? (
            <div
              data-testid='google-waf-direct-badge'
              className='inline-flex items-center gap-1.5 rounded-lg border border-ok-2/70 bg-ok-1/45 px-2.5 py-1 font-medium text-ok-5 dark:bg-ok-1/30'
            >
              <ShieldCheck className='size-3.5 shrink-0' aria-hidden />
              <span>Google API Key 直连已豁免 WAF（原样透传）</span>
            </div>
          ) : null}
          <span
            data-testid='google-waf-summary-ctf'
            className='rounded-lg border border-border/70 bg-muted/35 px-2.5 py-1 text-muted-foreground'
          >
            安全测试声明：{ctfPolicyDisplayLabel(config.strip_ctf_policy)}
          </span>
          <span
            data-testid='google-waf-summary-data-url'
            className={cn(
              'rounded-lg border px-2.5 py-1',
              envOverride
                ? 'border-caution-2/70 bg-caution-1/60 text-caution-5 dark:bg-caution-1/30'
                : 'border-border/70 bg-muted/35 text-muted-foreground'
            )}
          >
            {envOverride
              ? `超长编码文本（环境变量覆盖）：${textDataUrlDisplayLabel(envOverride)}`
              : `超长编码文本：${textDataUrlDisplayLabel(config.text_data_url_mode)}`}
          </span>
        </div>

        {!config.enabled ? (
          <div
            data-testid='google-waf-summary-disabled-notice'
            className='flex items-start gap-2 rounded-xl border border-caution-2/70 bg-caution-1/45 px-3 py-2 text-xs text-caution-5 dark:bg-caution-1/30'
          >
            <CircleAlert className='mt-0.5 size-3.5 shrink-0' aria-hidden />
            <span>前置净化总开关已关闭，所有清洗规则暂不生效。</span>
          </div>
        ) : null}
      </div>

      <GoogleWafAdvancedSection
        config={config}
        catalog={catalog}
        onChange={onChange}
        onPreview={onPreview}
        defaultOpen={defaultAdvancedOpen}
        defaultCatalogOpen={defaultCatalogOpen}
        defaultPreviewOpen={defaultPreviewOpen}
      />
    </section>
  )
}
