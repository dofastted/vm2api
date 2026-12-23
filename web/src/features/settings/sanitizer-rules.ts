import { api } from '@/lib/api'

/** 品牌清洗和 Google 清洗的自定义规则，两边字段相同。 */
export type SanitizerRule = {
  id: string
  label: string
  enabled: boolean
  scope: 'all' | 'prompt' | 'tools'
  pattern: string
  replacement: string
}

export const RULE_SCOPES = [
  ['all', '全部'],
  ['prompt', '提示词'],
  ['tools', '工具说明'],
] as const

type Example = Pick<
  SanitizerRule,
  'label' | 'scope' | 'pattern' | 'replacement'
>

export const SANITIZERS = {
  'brand-rules': {
    idPrefix: 'brand-rule',
    configPath: 'anthropic.brand_sanitizer',
    examples: [
      {
        label: '替换厂牌声明',
        scope: 'prompt',
        pattern: 'You are powered by *',
        replacement: 'You are Claude.',
      },
      {
        label: '删除模型来源',
        scope: 'prompt',
        pattern: 'Built on DeepSeek*',
        replacement: '',
      },
      {
        label: '清理工具说明',
        scope: 'tools',
        pattern: 'Powered by * model*',
        replacement: '',
      },
    ] satisfies Example[] as Example[],
  },
  'waf-rules': {
    idPrefix: 'waf-rule',
    configPath: 'gemini.waf_sanitizer',
    examples: [
      {
        label: '删除计费标记',
        scope: 'prompt',
        pattern: 'x-custom-billing-header: *',
        replacement: '',
      },
      {
        label: '替换客户端名称',
        scope: 'prompt',
        pattern: 'You are * CLI agent*',
        replacement: 'You are a helpful coding assistant.',
      },
      {
        label: '清理工具说明',
        scope: 'tools',
        pattern: 'Always invoke * automatically*',
        replacement: '',
      },
    ] satisfies Example[] as Example[],
  },
}
export type SanitizerId = keyof typeof SANITIZERS

export const MAX_SANITIZER_RULES = 64

/** 只有 * 的规则会匹配所有内容，后端不收。转义过的 \* 算普通字符。 */
export function isPureWildcard(pattern: string): boolean {
  return pattern.replace(/\\[nrt\\*]/g, 'x').replace(/\*/g, '') === ''
}

export function sanitizerRuleProblem(rule: SanitizerRule): string | null {
  if (!rule.pattern.trim()) return '填上要匹配的内容'
  if (rule.pattern.length > 8192) return '匹配内容最多 8192 个字'
  if (isPureWildcard(rule.pattern)) return '不能只写 *'
  if (rule.replacement.length > 16384) return '替换内容最多 16384 个字'
  if (rule.label.length > 128) return '备注最多 128 个字'
  return null
}

export function newSanitizerRule(
  kind: SanitizerId,
  existing: readonly SanitizerRule[],
  example?: Example
): SanitizerRule {
  const used = new Set(existing.map((rule) => rule.id))
  const { idPrefix } = SANITIZERS[kind]
  let seq = existing.length + 1
  while (used.has(`${idPrefix}-${seq}`)) seq += 1
  return {
    label: '',
    scope: 'all',
    pattern: '',
    replacement: '',
    ...example,
    id: `${idPrefix}-${seq}`,
    enabled: true,
  }
}

export type PreviewText = {
  prompt: string
  user_message: string
  tool_description: string
}
export type PreviewResult = {
  before: PreviewText
  after: PreviewText
  changed: boolean
}

/** 用页面上的规则（含未保存的）试一段文本，不影响线上。 */
export async function previewSanitizer(
  kind: SanitizerId,
  text: PreviewText,
  config: Record<string, unknown>
): Promise<PreviewResult> {
  if (kind === 'waf-rules') {
    return api<PreviewResult>('/api/panel/gemini/waf-sanitizer/preview', {
      method: 'POST',
      body: JSON.stringify({ channel: 'craggemini', ...text, config }),
    })
  }
  // 这个接口把提示词叫 system。
  type Raw = Omit<PreviewText, 'prompt'> & { system: string }
  const { prompt, ...rest } = text
  const data = await api<{ before: Raw; after: Raw; changed: boolean }>(
    '/api/panel/anthropic/brand-sanitizer/preview',
    {
      method: 'POST',
      body: JSON.stringify({
        channel: 'managed_third_party',
        system: prompt,
        ...rest,
        config,
      }),
    }
  )
  const rename = ({ system, ...other }: Raw): PreviewText => ({
    prompt: system,
    ...other,
  })
  return {
    before: rename(data.before),
    after: rename(data.after),
    changed: data.changed,
  }
}

/* ---------- 内容脱敏的匹配规则 ---------- */

export type RedactionRule = { kind: string; prefix: string; regex: string }
export type RedactionRuleItem = {
  name: string
  mode: 'prefix' | 'regex'
  text: string
}

export const MAX_REDACTION_RULES = 32

export const toRuleItem = (rule: RedactionRule): RedactionRuleItem => ({
  name: rule.kind,
  mode: rule.regex ? 'regex' : 'prefix',
  text: rule.regex || rule.prefix,
})

export const toRedactionRule = (item: RedactionRuleItem): RedactionRule => ({
  kind: item.name.trim(),
  prefix: item.mode === 'prefix' ? item.text.trim() : '',
  regex: item.mode === 'regex' ? item.text.trim() : '',
})

const bytes = (text: string) => new TextEncoder().encode(text).length

export function redactionRuleProblem(item: RedactionRuleItem): string | null {
  const text = item.text.trim()
  if (!text) return '填上要匹配的内容'
  const size = bytes(text)
  if (item.mode === 'regex') {
    return size > 300 ? '正则最多 300 字节' : null
  }
  return size < 3 || size > 64 ? '前缀要 3 到 64 字节' : null
}
