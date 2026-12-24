import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PluginDetailResponse } from '@/types/panel-plugins'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, it } from 'vitest'
import { pluginDetailQueryOptions } from './queries'
import { SlotTranslationNotice } from './slot-translation-notice'

function render(vmId: string, enabled: boolean, rule_scope: string) {
  const client = new QueryClient()
  client.setQueryData(pluginDetailQueryOptions('claude-translation').queryKey, {
    id: 'claude-translation',
    enabled,
    config: {
      mode: 'zh-en',
      rule_scope,
      rule_fallback: 'global',
      account_rules: { 'vm-tw': 's2t', 'vm-off': 'off' },
    },
  } as unknown as PluginDetailResponse)
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <SlotTranslationNotice vmId={vmId} />
    </QueryClientProvider>
  )
}

it('names the rule a new account in the slot would inherit', () => {
  expect(render('vm-tw', true, 'account')).toContain('简体中文 → 繁體中文')
  expect(render('vm-off', true, 'account')).toContain('不翻译')
  expect(render('vm-new', true, 'account')).toContain(
    '沿用全局方向（中文 → 英文）'
  )
})

it('stays silent while no account rule is in force', () => {
  expect(render('vm-tw', false, 'account')).toBe('')
  expect(render('vm-tw', true, 'global')).toBe('')
  expect(render('vm-tw', true, 'api_key')).toBe('')
})
