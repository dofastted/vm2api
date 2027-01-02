import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  type ClaudeTranslationConfig,
  type ClaudeTranslationPlugin,
  type ClaudeTranslationStats,
} from '@/types/panel-plugins'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, it } from 'vitest'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { ClaudeTranslationPanel } from './claude-translation'

const defaults: ClaudeTranslationConfig = {
  enabled: false,
  mode: 'zh-en',
  zh_style: 'default',
  custom_prompt: '',
  on_failure: 'forward',
  model: 'deepseek-flash',
  api_base: '',
  protocol: 'openai',
  rule_scope: 'global',
  rule_fallback: 'global',
  api_key_rules: {},
  account_rules: {},
  timeout_ms: 8000,
  adaptive_prompt: false,
  split_prompt: false,
  translate_replies: false,
  final_only: false,
  english_fallback: false,
  prompt_window_ms: 0,
  reply_reserve_ms: 15000,
  max_retries: 1,
  input_price: 0,
  output_price: 0,
  has_key: false,
  key_source: 'none',
  can_store: true,
}

const noTraffic: ClaudeTranslationStats = {
  translated: 0,
  degraded: 0,
  failed: 0,
  retries: 0,
  no_input: 0,
  tool_result: 0,
  english: 0,
  unchanged: 0,
  recalled: 0,
  input_tokens: 0,
  output_tokens: 0,
  cost: 0,
  errors: {},
  average_ms: 0,
  p95_ms: 0,
}

/** The plugin as `GET /api/panel/plugins/claude-translation` returns it. */
function plugin(patch: {
  enabled?: boolean
  config?: Partial<ClaudeTranslationConfig>
  stats?: Partial<ClaudeTranslationStats>
}): ClaudeTranslationPlugin {
  const enabled = patch.enabled ?? defaults.enabled
  return {
    id: 'claude-translation',
    name: 'Claude 语言转换',
    description: '翻译发往 Claude 槽位的本轮用户输入',
    version: '1.4.0',
    category: 'translation',
    builtin: true,
    enabled,
    running: false,
    config: { ...defaults, enabled, ...patch.config },
    default_config: defaults,
    last_run_at: null,
    last_run_summary: null,
    updated_at: null,
    stats: { ...noTraffic, ...patch.stats },
  }
}

function render(subject: ClaudeTranslationPlugin) {
  const client = new QueryClient()
  client.setQueryData(apiKeysQueryOptions().queryKey, {
    keys: [
      {
        id: 'key-one',
        name: 'Deploy key',
        key: 'raw-secret-that-must-not-render',
        key_prefix: 'sk-vm-example',
        key_suffix: '9876',
      },
    ],
  })
  client.setQueryData(vmsListQueryOptions().queryKey, {
    items: [
      { id: 'vm-tw', name: 'Taiwan' },
      { id: 'vm-codex', name: 'Codex slot', platform: 'openai' },
    ],
    pool_queue: undefined,
    main_pools: undefined,
    viewer_usage: null,
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <ClaudeTranslationPanel plugin={subject} />
    </QueryClientProvider>
  )
  client.clear()
  return html
}

it('shows activation, privacy, pricing and test controls with a saved key', () => {
  // #4058 "shows activation, privacy and pricing controls with no usable secret".
  const html = render(
    plugin({
      enabled: true,
      config: {
        model: 'deepseek-flash',
        timeout_ms: 5000,
        max_retries: 1,
        input_price: 1,
        output_price: 4,
        key_source: 'database',
        has_key: true,
      },
      stats: {
        translated: 12,
        failed: 1,
        unchanged: 2,
        no_input: 3,
        retries: 1,
        input_tokens: 100,
        output_tokens: 50,
        p95_ms: 21,
        average_ms: 15,
        cost: 0.0003,
        errors: { translation_invalid: 1 },
      },
    })
  )
  for (const text of [
    'deepseek-flash',
    '已加密保存',
    '已启用，先翻译再发给 Claude',
    '本轮待译文本会发送至 DeepSeek 官方 API',
    '翻译失败时',
    '按本轮长度调整等待时间',
    '单次尝试超时',
    '长文本按句分段',
    '翻译时间窗上限',
    '测试连接',
    '测试翻译',
    '保存翻译设置',
    '0.000300',
    'translation_invalid × 1',
    'aria-checked="true"',
  ]) {
    expect(html).toContain(text)
  }
  // The key box is masked and never holds the saved key.
  expect(html).toMatch(/data-masked="true"[^>]*value=""/)
})

it('stays off with an environment key, and the form is ready before the switch', () => {
  const html = render(plugin({ config: { key_source: 'environment' } }))
  expect(html).toContain('aria-checked="false"')
  expect(html).toContain('已停用，Claude 请求按原流程处理')
  expect(html).toContain('环境变量 DEEPSEEK_API_KEY')
  expect(html).toContain('留空保留现有密钥')
  expect(html).not.toContain('已加密保存')
})

it('sets a direction per Claude account and keeps rules of removed ones', () => {
  const html = render(
    plugin({
      enabled: true,
      config: {
        mode: 's2t',
        rule_scope: 'account',
        rule_fallback: 'off',
        account_rules: { 'vm-tw': 's2t', 'vm-gone': 'off' },
      },
    })
  )
  expect(html).toContain('Taiwan')
  expect(html).toContain('vm-gone')
  expect(html).toContain('已删除或不可见')
  expect(html).not.toContain('Codex slot')
  expect(html).not.toContain('Deploy key')
  // Only a script conversion is in use: no provider settings.
  expect(html).toContain('无需密钥')
  expect(html).not.toContain('DeepSeek 模型')
})

it('sets a direction per key, masked, with the provider a rule needs', () => {
  const html = render(
    plugin({
      config: {
        mode: 's2t',
        rule_scope: 'api_key',
        api_key_rules: { 'key-one': 'zh-en' },
      },
    })
  )
  expect(html).toContain('sk-vm-example…9876')
  expect(html).not.toContain('raw-secret-that-must-not-render')
  expect(html).not.toContain('Taiwan')
  expect(html).toContain('DeepSeek 模型')
  expect(html).toContain('翻译时间窗上限')
})

it('offers five directions and a local test without cloud controls', () => {
  const html = render(
    plugin({
      enabled: true,
      config: { mode: 's2t', key_source: 'database', has_key: true },
    })
  )
  for (const text of [
    'zh-en',
    'en-zh',
    'zh-zh',
    's2t',
    't2s',
    '当前方向不调用 DeepSeek',
    '无需密钥',
    '测试翻译',
    '保存翻译设置',
  ]) {
    expect(html).toContain(text)
  }
  for (const text of [
    'id="claude-translation-key"',
    '测试连接',
    'DeepSeek 模型',
    'DeepSeek 官方 API',
    'data-masked',
  ]) {
    expect(html).not.toContain(text)
  }
})

it('offers the adaptive budget only to the direction that has it', () => {
  const key = { key_source: 'environment', has_key: true } as const
  const zh = render(plugin({ enabled: true, config: key }))
  expect(zh).toContain('翻译时间窗上限')
  expect(zh).toContain('为 Claude 首次响应预留')
  const en = render(
    plugin({ enabled: true, config: { ...key, mode: 'en-zh' } })
  )
  expect(en).not.toContain('按本轮长度调整等待时间')
  expect(en).not.toContain('翻译时间窗上限')
  expect(en).toContain('测试连接')
})

it('says when the saved key can no longer be opened, and what it costs', () => {
  const locked = {
    key_source: 'database',
    has_key: true,
    key_locked: true,
  } as const
  const off = render(plugin({ config: locked }))
  expect(off).toContain('已保存，但无法解密')
  expect(off).toContain('重新填写 API Key 并保存即可恢复')
  expect(off).not.toContain('修复前，需要翻译的请求会被拒绝。')
  const on = render(plugin({ enabled: true, config: locked }))
  expect(on).toContain('修复前，需要翻译的请求会被拒绝。')
})

it('explains why a key cannot be saved without a database secret', () => {
  const html = render(plugin({ config: { can_store: false } }))
  expect(html).toContain('未配置数据库密钥（VM2API_DB_SECRET）')
  expect(html).toMatch(/data-masked="true"[^>]*disabled=""/)
})

it('offers the reply-translation switch only for the bilingual and script modes', () => {
  // zh-en: the bilingual transcript; s2t/t2s: the script modes with the English
  // fallback; en-zh: Claude already answers in Chinese, nothing to append.
  const zhEn = render(plugin({ enabled: true, config: { mode: 'zh-en' } }))
  expect(zhEn).toContain('回复翻译（双语转录）')
  expect(zhEn).toContain('只翻译最终答复')
  const finalSwitch = (html: string) =>
    html.match(/<button[^>]*id="claude-translation-final-only"[^>]*>/)?.[0]
  expect(finalSwitch(zhEn)).toContain(' disabled=')
  const final = render(
    plugin({
      enabled: true,
      config: { mode: 'zh-en', translate_replies: true, final_only: true },
    })
  )
  expect(finalSwitch(final)).toContain('aria-checked="true"')
  expect(finalSwitch(final)).not.toContain(' disabled=')
  expect(zhEn).not.toContain('简繁模式先译英文')

  const s2t = render(
    plugin({
      enabled: true,
      config: { mode: 's2t', translate_replies: true },
    })
  )
  expect(s2t).toContain('回复翻译（双语转录）')
  expect(s2t).toContain('简繁模式先译英文')

  const enZh = render(plugin({ enabled: true, config: { mode: 'en-zh' } }))
  expect(enZh).not.toContain('回复翻译（双语转录）')
  expect(enZh).not.toContain('只翻译最终答复')

  // A zh-zh rewrite has no English reply to append a Chinese copy to.
  const zhZh = render(plugin({ enabled: true, config: { mode: 'zh-zh' } }))
  expect(zhZh).not.toContain('回复翻译（双语转录）')
  expect(zhZh).not.toContain('只翻译最终答复')
})

it('按实际账号和 Key 方向显示回复选项，而不是只看全局方向', () => {
  const account = render(
    plugin({
      config: {
        mode: 'en-zh',
        rule_scope: 'account',
        rule_fallback: 'off',
        account_rules: { a: 's2t' },
      },
    })
  )
  expect(account).toContain('回复翻译（双语转录）')
  expect(account).toContain('简繁模式先译英文')
  const key = render(
    plugin({
      config: {
        mode: 'zh-en',
        rule_scope: 'api_key',
        rule_fallback: 'off',
        api_key_rules: { k: 'off' },
      },
    })
  )
  expect(key).not.toContain('回复翻译（双语转录）')
})

it('offers the Chinese style only where a translation ends up in Simplified Chinese', () => {
  const offers = (config: Partial<ClaudeTranslationConfig>) =>
    render(plugin({ enabled: true, config })).includes(
      'id="claude-translation-zh-style"'
    )
  const cases: Array<[boolean, Partial<ClaudeTranslationConfig>]> = [
    // The prompt half of en-zh and the reply half of zh-en are translated into Chinese.
    [true, { mode: 'en-zh' }],
    [true, { mode: 'zh-zh' }],
    [true, { mode: 'zh-zh', zh_style: 'sg_my' }],
    [true, { mode: 'zh-en', translate_replies: true }],
    // A rule can bring a direction into use even when the global mode does not.
    [
      true,
      {
        mode: 'zh-en',
        rule_scope: 'account',
        rule_fallback: 'off',
        account_rules: { a: 'en-zh' },
      },
    ],
    // s2t (reply direction T2s) converts into Simplified Chinese, so the style applies.
    [true, { mode: 's2t', translate_replies: true, english_fallback: true }],
    // Without reply translation, zh-en never produces Chinese.
    [false, { mode: 'zh-en' }],
    // The English fallback is only reachable through reply translation.
    [false, { mode: 's2t', english_fallback: true }],
    // A reply of s2t without the fallback is a plain local conversion.
    [false, { mode: 's2t', translate_replies: true }],
    // t2s (reply direction S2t) converts into Taiwan Traditional, whose vocabulary the
    // converter supplies itself.
    [false, { mode: 't2s', translate_replies: true, english_fallback: true }],
    // Rules can take en-zh out of production, but the preview still runs the global
    // direction, which needs the style selector.
    [
      true,
      {
        mode: 'en-zh',
        rule_scope: 'api_key',
        rule_fallback: 'off',
        api_key_rules: { k: 't2s' },
      },
    ],
  ]
  for (const [expected, config] of cases) {
    expect(offers(config)).toBe(expected)
  }
})

it('keeps an unstyled rewrite local and a styled one on the provider', () => {
  const plain = render(plugin({ enabled: true, config: { mode: 'zh-zh' } }))
  expect(plain).toContain('id="claude-translation-zh-style"')
  expect(plain).toContain('未选择地区用语时')
  expect(plain).not.toContain('DeepSeek 模型')
  expect(plain).not.toContain('id="claude-translation-custom-prompt"')
  expect(plain).not.toContain('回复翻译（双语转录）')

  const styled = render(
    plugin({
      enabled: true,
      config: { mode: 'zh-zh', zh_style: 'sg_my', key_source: 'environment' },
    })
  )
  expect(styled).toContain('新加坡 / 马来西亚')
  expect(styled).toContain('DeepSeek 模型')
  expect(styled).toContain('id="claude-translation-custom-prompt"')
  expect(styled).not.toContain('未选择地区用语时')
  expect(styled).not.toContain('回复翻译（双语转录）')

  // Production routes can bypass zh-zh, but the preview still runs the global direction.
  const previewOnly = render(
    plugin({
      enabled: true,
      config: {
        mode: 'zh-zh',
        rule_scope: 'account',
        rule_fallback: 'off',
        account_rules: { a: 's2t' },
      },
    })
  )
  expect(previewOnly).toContain('id="claude-translation-zh-style"')
  expect(previewOnly).toContain('未选择地区用语时')
  expect(previewOnly).not.toContain('id="claude-translation-custom-prompt"')
})

it('shows the operator prompt and its limit', () => {
  const html = render(
    plugin({
      enabled: true,
      config: { custom_prompt: '代码注释保持中文。' },
    })
  )
  expect(html).toContain('人工提示词')
  expect(html).toContain('代码注释保持中文。')
  expect(html).toContain('9 / 2000')
})
