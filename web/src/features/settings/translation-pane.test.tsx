import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, it } from 'vitest'
import { TranslationPane } from './translation-pane'

it('shows activation, privacy, pricing and test controls with no usable secret', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'claude-translation'], {
    enabled: true,
    model: 'deepseek-flash',
    timeout_ms: 5000,
    max_retries: 1,
    input_price: 1,
    output_price: 4,
    can_store: true,
    key_source: 'database',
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
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <TranslationPane />
    </QueryClientProvider>
  )
  for (const t of [
    'deepseek-flash',
    '已加密保存',
    '按本轮长度调整等待时间',
    '固定模式单次超时',
    '长提示按句分段',
    '测试连接',
    '测试翻译',
    '保存翻译设置',
    'DeepSeek 官方 API',
    '0.000300',
    'translation_invalid',
    'aria-checked="true"',
  ])
    expect(html).toContain(t)
  expect(html).toMatch(/data-masked="true"[^>]*value=""/)
  client.clear()
})

it('keeps optional translation controls collapsed when disabled, even with a configured key', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'claude-translation'], {
    enabled: false,
    key_source: 'environment',
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <TranslationPane />
    </QueryClientProvider>
  )
  expect(html).toContain('aria-checked="false"')
  expect(html).toContain('已关闭，Claude 请求按原流程处理')
  expect(html).not.toContain('测试连接')
  expect(html).not.toContain('data-masked="true"')
  client.clear()
})

it('offers four directions, local preview and separate reply consent without cloud controls', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'claude-translation'], {
    enabled: true,
    mode: 's2t',
    translate_replies: true,
    english_fallback: false,
    key_source: 'database',
    stats: { errors: {} },
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <TranslationPane />
    </QueryClientProvider>
  )
  for (const value of [
    'zh-en',
    'en-zh',
    's2t',
    't2s',
    '本地 OpenCC',
    '反向转换',
    '英文回复',
    '无需密钥',
    '测试翻译',
    '保存翻译设置',
  ]) {
    expect(html).toContain(value)
  }
  for (const value of ['API Key', '测试连接', 'DeepSeek 模型'])
    expect(html).not.toContain(value)
  client.clear()
})
