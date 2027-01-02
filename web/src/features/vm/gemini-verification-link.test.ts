import { createElement } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { validation_url } from '@/lib/gemini-test-fixtures'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { GeminiTestPanel } from '@/features/import/gemini-test-panel'
import { VmDrawerBody } from '@/features/vm/vm-drawer'

vi.mock('@/features/vm/vm-actions-context', () => ({
  useVmActions: () => ({}),
}))

describe('paid-tier verification link is an action, not an eligibility verdict', () => {
  it('does not elevate advisory verification links into caution warnings in the drawer or test views', () => {
    const environment: GeminiEnvironment = {
      id: 'fixture-env',
      name: 'Fixture',
      proxy_id: 'fixture-proxy',
      auth_method: 'oauth',
      auth_state: 'authorized',
      proxy_ready: true,
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.4.6',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-4-neon'],
      account: {
        state: 'ok',
        checked_at: '2026-11-25T01:00:00Z',
        email: 'paid@example.test',
        project_id: 'proj-1',
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        validation_url,
        quotas: [],
        credits: [],
      },
    }
    const drawerHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: new QueryClient() },
        createElement(VmDrawerBody, {
          vm: {
            id: 'vm-gemini',
            has_token: true,
            gemini: environment,
          } as Vm,
          now: Date.parse('2026-11-25T01:05:00Z'),
        })
      )
    )
    expect(drawerHtml).toContain('已发现 1 个模型')
    expect(drawerHtml).not.toContain('Google 返回了账号核验链接')
    const panelHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: new QueryClient() },
        createElement(GeminiTestPanel, { environment })
      )
    )
    expect(panelHtml).toContain(validation_url)
    expect(panelHtml).toContain('border-border bg-muted/40')
    expect(panelHtml).not.toContain('border-amber-500/40')
  })
})
