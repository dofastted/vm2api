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
import { handleRovingKeyDown } from './prompt-presentation'
import { previewGeminiWafSanitizer } from './queries'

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

function trackBadgeTone(track: GeminiWafCatalogRuleGroup['track']): string {
  switch (track) {
    case 'header':
      return 'border-select-border/40 bg-select-surface text-select-fg'
    case 'system':
      return 'border-ok-2/60 bg-ok-1 text-ok-5 dark:bg-ok-1/70'
    case 'anchored':
      return 'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75'
    case 'payload':
      return 'border-warn-2/60 bg-warn-1 text-warn-5 dark:bg-warn-1/75'
    case 'invariant':
      return 'border-border/75 bg-muted/60 text-foreground'
  }
}

function channelDisplayLabel(channel: GeminiWafChannel): string {
  return channel === 'google_direct' ? 'Google API Key 直连' : 'Google 账号通道'
}

function scopeDisplayLabel(scope: GeminiWafCustomRuleScope): string {
  if (scope === 'prompt') return '提示词'
  if (scope === 'tools') return '工具描述'
  return '全部'
}

function locationDisplayLabel(
  loc: 'prompt' | 'user_message' | 'tools'
): string {
  if (loc === 'user_message') return '用户消息'
  if (loc === 'tools') return '工具描述'
  return '系统提示词'
}

function ruleGroupLiveStatus(
  group: GeminiWafCatalogRuleGroup,
  config: GeminiWafSanitizerConfig
): { label: string; active: boolean } | null {
  const key = group.config_key
  if (key === 'apply_to_google_direct') {
    return { label: '已豁免（原样透传）', active: true }
  }
  if (!config.enabled) {
    return { label: '总开关已停用', active: false }
  }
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
          {WAF_BOOLEAN_SWITCHES.map((item) => {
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
            <div
              role='radiogroup'
              aria-label='安全测试声明清理'
              className='grid grid-cols-2 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5 sm:grid-cols-4'
            >
              {CTF_POLICY_OPTIONS.map((option, index) => {
                const selected = config.strip_ctf_policy === option.value
                return (
                  <button
                    key={option.value}
                    type='button'
                    role='radio'
                    aria-checked={selected}
                    tabIndex={selected ? 0 : -1}
                    disabled={!config.enabled}
                    data-testid={`google-waf-ctf-${option.value}`}
                    onClick={() =>
                      onChange({ ...config, strip_ctf_policy: option.value })
                    }
                    onKeyDown={(e) =>
                      handleRovingKeyDown(
                        e,
                        index,
                        CTF_POLICY_OPTIONS.map((o) => o.value),
                        (strip_ctf_policy) =>
                          onChange({ ...config, strip_ctf_policy })
                      )
                    }
                    className={cn(
                      'rounded-md px-2 py-1 text-[11px] font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed',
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
            <div
              role='radiogroup'
              aria-label='超长内嵌编码文本处理'
              className='grid grid-cols-3 gap-1 rounded-lg border border-border/70 bg-muted/35 p-0.5'
            >
              {TEXT_DATA_URL_OPTIONS.map((option, index) => {
                const selected = config.text_data_url_mode === option.value
                return (
                  <button
                    key={option.value}
                    type='button'
                    role='radio'
                    aria-checked={selected}
                    tabIndex={selected ? 0 : -1}
                    disabled={!config.enabled}
                    data-testid={`google-waf-data-url-${option.value}`}
                    onClick={() =>
                      onChange({ ...config, text_data_url_mode: option.value })
                    }
                    onKeyDown={(e) =>
                      handleRovingKeyDown(
                        e,
                        index,
                        TEXT_DATA_URL_OPTIONS.map((o) => o.value),
                        (text_data_url_mode) =>
                          onChange({ ...config, text_data_url_mode })
                      )
                    }
                    className={cn(
                      'rounded-md px-2 py-1 text-[11px] font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed',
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
              return (
                <div
                  key={`${rule.id || 'rule'}-${index}`}
                  data-testid={`google-waf-rule-row-${index}`}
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
                      {rule.id || `waf-rule-${index + 1}`}
                    </span>

                    <label className='flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground'>
                      <Switch
                        data-testid={`google-waf-rule-enabled-${index}`}
                        aria-label={`启用第 ${index + 1} 条 WAF 规则`}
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
                        data-testid={`google-waf-rule-label-${index}`}
                        aria-label={`第 ${index + 1} 条 WAF 规则备注`}
                        maxLength={limits.max_label_length}
                        placeholder='备注（可选，例如：删除自定义计费头）'
                        onChange={(e) =>
                          updateCustomRule(index, { label: e.target.value })
                        }
                        className='h-7 text-xs'
                      />
                    </div>

                    <div
                      className='inline-flex rounded-lg border border-border/70 bg-muted/30 p-0.5 text-[11px]'
                      role='group'
                      aria-label={`第 ${index + 1} 条 WAF 规则作用域`}
                    >
                      {CUSTOM_RULE_SCOPE_OPTIONS.map((scopeOpt) => {
                        const active = rule.scope === scopeOpt.value
                        return (
                          <button
                            key={scopeOpt.value}
                            type='button'
                            data-testid={`google-waf-rule-scope-${index}-${scopeOpt.value}`}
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
                          data-testid={`google-waf-rule-delete-${index}`}
                          aria-label={`删除第 ${index + 1} 条 WAF 规则`}
                          className='size-7'
                          onClick={() => removeCustomRule(index)}
                        >
                          <Trash2 className='size-3.5' aria-hidden />
                        </Button>
                      </TooltipTrigger>
                      <TooltipContent>
                        删除第 {index + 1} 条 WAF 规则
                      </TooltipContent>
                    </Tooltip>
                  </div>

                  <div className='grid gap-2.5 md:grid-cols-2'>
                    <div className='space-y-1'>
                      <Label
                        htmlFor={`google-waf-rule-pattern-${index}`}
                        className='text-[11px] text-muted-foreground'
                      >
                        匹配模式（支持行内 * 通配，大小写不敏感）
                      </Label>
                      <Input
                        id={`google-waf-rule-pattern-${index}`}
                        data-testid={`google-waf-rule-pattern-${index}`}
                        value={rule.pattern}
                        aria-label={`第 ${index + 1} 条 WAF 规则匹配模式`}
                        aria-invalid={problem ? true : undefined}
                        aria-describedby={
                          problem ? `google-waf-rule-error-${index}` : undefined
                        }
                        placeholder='例如：x-custom-billing-header: *'
                        onChange={(e) =>
                          updateCustomRule(index, { pattern: e.target.value })
                        }
                        className='h-8 font-mono text-xs'
                      />
                    </div>

                    <div className='space-y-1'>
                      <Label
                        htmlFor={`google-waf-rule-replacement-${index}`}
                        className='text-[11px] text-muted-foreground'
                      >
                        替换内容（留空表示直接删除）
                      </Label>
                      <Input
                        id={`google-waf-rule-replacement-${index}`}
                        data-testid={`google-waf-rule-replacement-${index}`}
                        value={rule.replacement}
                        aria-label={`第 ${index + 1} 条 WAF 规则替换内容`}
                        placeholder='留空表示直接删除命中内容'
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
                      id={`google-waf-rule-error-${index}`}
                      role='alert'
                      data-testid={`google-waf-rule-error-${index}`}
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

  const tracks = catalog?.tracks ?? []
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
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <Layers className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>
            内置净化规则总览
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
                  {sanitizeGoogleUiText(track.name)}
                </span>
              ))}
            </div>
          ) : null}
          {ruleGroups.length > 0 ? (
            <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
              {ruleGroups.length} 组内置规则
            </span>
          ) : null}
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid='google-waf-catalog-toggle'
          aria-expanded={open}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={() => setOpen((prev) => !prev)}
        >
          {open ? (
            <>
              <ChevronUp className='size-3.5' aria-hidden />
              收起内置规则
            </>
          ) : (
            <>
              <ChevronDown className='size-3.5' aria-hidden />
              查看内置规则
            </>
          )}
        </Button>
      </div>

      {open ? (
        <div
          data-testid='google-waf-catalog-panel'
          className='animate-prompt-pane-in space-y-4 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          {!catalog ? (
            <p className='text-xs text-muted-foreground'>
              内置规则目录由服务端下发，加载路由配置后自动展示三轨道与内置规则明细。
            </p>
          ) : (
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
                          trackBadgeTone(track.id)
                        )}
                      >
                        {sanitizeGoogleUiText(track.name)}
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

              <div className='flex flex-wrap items-center gap-1.5'>
                {(() => {
                  const tabIds = [
                    'all',
                    ...tracks.map((track) => track.id),
                    ...(hasOtherGroups ? ['other'] : []),
                  ]
                  return (
                    <div
                      role='tablist'
                      aria-label='按轨道筛选内置规则'
                      className='inline-flex flex-wrap rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
                    >
                      <button
                        id='google-waf-tab-all'
                        type='button'
                        role='tab'
                        aria-selected={trackFilter === 'all'}
                        aria-controls='google-waf-tabpanel'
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
                            id={`google-waf-tab-${track.id}`}
                            type='button'
                            role='tab'
                            aria-selected={selected}
                            aria-controls='google-waf-tabpanel'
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
                            {sanitizeGoogleUiText(track.name)}（{count}）
                          </button>
                        )
                      })}
                      {hasOtherGroups ? (
                        <button
                          id='google-waf-tab-other'
                          type='button'
                          role='tab'
                          aria-selected={trackFilter === 'other'}
                          aria-controls='google-waf-tabpanel'
                          tabIndex={trackFilter === 'other' ? 0 : -1}
                          onClick={() => setTrackFilter('other')}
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
                            trackFilter === 'other'
                              ? 'bg-card text-foreground shadow-xs'
                              : 'text-muted-foreground hover:text-foreground'
                          )}
                        >
                          载荷与不变量
                        </button>
                      ) : null}
                    </div>
                  )
                })()}
              </div>

              <div
                role='tabpanel'
                id='google-waf-tabpanel'
                aria-labelledby={`google-waf-tab-${trackFilter}`}
                className='divide-y divide-border/60 overflow-hidden rounded-xl border border-border/70 bg-card'
              >
                {filteredGroups.map((group) => {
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
                })}
              </div>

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
          )}
        </div>
      ) : null}
    </div>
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
  const showPrompt =
    result.before.prompt.length > 0 ||
    result.after.prompt.length > 0 ||
    result.prompt_changed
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
      data-testid='google-waf-preview-result'
      className='animate-prompt-pane-in space-y-3 rounded-xl border border-border/70 bg-card p-3.5'
    >
      <div className='flex flex-wrap items-center gap-2'>
        <span
          className={cn(
            'inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium',
            result.changed || isDirectExempt
              ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
              : 'bg-muted text-muted-foreground'
          )}
        >
          {isDirectExempt ? (
            <ShieldCheck className='size-3' aria-hidden />
          ) : result.changed ? (
            <Check className='size-3' aria-hidden />
          ) : null}
          {isDirectExempt
            ? '已豁免 WAF（原样透传）'
            : result.changed
              ? '已触发净化改写'
              : '内容无变化'}
        </span>
        <Badge variant='outline' className='font-normal'>
          {channelDisplayLabel(result.channel)}
        </Badge>
        {!result.invariants.antigravity_identity_injected ? (
          <span className='inline-flex items-center gap-1 rounded-md border border-ok-2/60 bg-ok-1/40 px-2 py-0.5 text-[11px] text-ok-5 dark:bg-ok-1/30'>
            <ShieldCheck className='size-3' aria-hidden />
            未注入官方身份文案
          </span>
        ) : null}
        {result.invariants.tool_name_untouched &&
        result.invariants.tool_schema_untouched ? (
          <span className='text-[11px] text-muted-foreground'>
            工具名与参数结构保持原样
          </span>
        ) : null}
      </div>

      <div data-testid='google-waf-preview-rules' className='space-y-1.5'>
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
                {sanitizeGoogleUiText(ruleId)}
              </code>
            ))}
          </div>
        ) : (
          <p className='text-xs text-muted-foreground'>
            {isDirectExempt
              ? 'Google API Key 直连已豁免 WAF，所有内容保持原样透传。'
              : '本次测试未命中任何规则。'}
          </p>
        )}
      </div>

      {result.custom_matches.length > 0 ? (
        <div
          data-testid='google-waf-preview-custom-matches'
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
                  {sanitizeGoogleUiText(match.label || match.id)}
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

      {showPrompt ? (
        <div className='grid gap-3 lg:grid-cols-2'>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-muted-foreground'>
              系统提示词 · 清洗前
            </span>
            <pre
              data-testid='google-waf-preview-before-prompt'
              className='max-h-52 overflow-auto rounded-lg border border-border/70 bg-muted/30 p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap text-foreground/85'
            >
              {result.before.prompt || '（空）'}
            </pre>
          </div>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-foreground'>
              系统提示词 · 清洗后
              {result.prompt_changed ? '（已改写）' : '（无变化）'}
            </span>
            <pre
              data-testid='google-waf-preview-after-prompt'
              className={cn(
                'max-h-52 overflow-auto rounded-lg border p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap',
                result.prompt_changed
                  ? 'border-ok-2/70 bg-ok-1/25 text-foreground'
                  : 'border-border/70 bg-muted/30 text-foreground/85'
              )}
            >
              {result.after.prompt || '（空）'}
            </pre>
          </div>
        </div>
      ) : null}

      {showUserMsg ? (
        <div className='grid gap-3 lg:grid-cols-2'>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-muted-foreground'>
              用户消息 · 清洗前
            </span>
            <pre className='max-h-40 overflow-auto rounded-lg border border-border/70 bg-muted/30 p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap text-foreground/85'>
              {result.before.user_message || '（空）'}
            </pre>
          </div>
          <div className='space-y-1'>
            <span className='text-[11px] font-medium text-foreground'>
              用户消息 · 清洗后
              {result.user_message_changed ? '（已改写）' : '（无变化）'}
            </span>
            <pre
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
              data-testid='google-waf-preview-before-tool'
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
              data-testid='google-waf-preview-after-tool'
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
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <FlaskConical className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>在线模拟测试</h4>
          <Badge variant='secondary' className='font-normal'>
            仅模拟 · 不改动线上配置
          </Badge>
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid='google-waf-preview-toggle'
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
          data-testid='google-waf-preview-panel'
          className='animate-prompt-pane-in space-y-3.5 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          <div className='flex flex-wrap items-center gap-2.5'>
            <div
              role='radiogroup'
              aria-label='预览通道'
              className='inline-flex rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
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
                    data-testid={`google-waf-preview-channel-${opt.testIdSuffix}`}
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

            <div
              role='radiogroup'
              aria-label='净化档位'
              className='inline-flex rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
            >
              {PREVIEW_MODE_OPTIONS.map((opt, index) => {
                const selected = normalizationMode === opt.value
                return (
                  <button
                    key={opt.value}
                    type='button'
                    role='radio'
                    aria-checked={selected}
                    tabIndex={selected ? 0 : -1}
                    data-testid={`google-waf-preview-mode-${opt.value}`}
                    onClick={() => setNormalizationMode(opt.value)}
                    onKeyDown={(e) =>
                      handleRovingKeyDown(
                        e,
                        index,
                        PREVIEW_MODE_OPTIONS.map((o) => o.value),
                        setNormalizationMode
                      )
                    }
                    className={cn(
                      'rounded-md px-2 py-1 font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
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
              data-testid='google-waf-preview-fill-sample'
              className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
              onClick={() => {
                setSamplePrompt(SAMPLE_PREVIEW_PROMPT)
                setSampleToolDesc(SAMPLE_PREVIEW_TOOL_DESC)
              }}
            >
              <Sparkles className='size-3' aria-hidden />
              填充示例
            </Button>
          </div>

          {channel === 'google_direct' ? (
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
          ) : null}

          <div className='grid gap-3 lg:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label
                htmlFor='google-waf-preview-prompt'
                className='text-xs text-muted-foreground'
              >
                测试系统提示词
              </Label>
              <Textarea
                id='google-waf-preview-prompt'
                rows={4}
                value={samplePrompt}
                placeholder='粘贴要测试的系统提示词，将直接按当前草稿（含未保存自定义规则）运行清洗…'
                onChange={(e) => setSamplePrompt(e.target.value)}
                className='font-mono text-xs leading-5'
              />
            </div>

            <div className='space-y-1.5'>
              <Label
                htmlFor='google-waf-preview-tool'
                className='text-xs text-muted-foreground'
              >
                测试工具说明（可选）
              </Label>
              <Textarea
                id='google-waf-preview-tool'
                rows={4}
                value={sampleToolDesc}
                placeholder='可选：粘贴工具文字说明，验证工具说明清洗与自定义规则…'
                onChange={(e) => setSampleToolDesc(e.target.value)}
                className='font-mono text-xs leading-5'
              />
            </div>
          </div>

          <div className='space-y-1.5'>
            <Label
              htmlFor='google-waf-preview-user-message'
              className='text-xs text-muted-foreground'
            >
              样板首轮用户消息（可选）
            </Label>
            <Textarea
              id='google-waf-preview-user-message'
              rows={2}
              value={sampleUserMsg}
              placeholder='可选：粘贴用户消息文本，验证围栏代码块保护与首轮净化边界…'
              onChange={(e) => setSampleUserMsg(e.target.value)}
              className='font-mono text-xs leading-5'
            />
          </div>

          <div className='flex flex-wrap items-center gap-2.5'>
            <Button
              type='button'
              size='sm'
              data-testid='google-waf-run-preview-btn'
              disabled={!hasInput || Boolean(draftProblem) || loading}
              loading={loading}
              className='h-8 gap-1.5 px-3 text-xs'
              onClick={() => void runPreview()}
            >
              <Play className='size-3.5' aria-hidden />
              运行模拟测试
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
              <span>{sanitizeGoogleUiText(error)}</span>
            </div>
          ) : null}

          {result ? <GoogleWafPreviewResultView result={result} /> : null}
        </div>
      ) : null}
    </div>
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
