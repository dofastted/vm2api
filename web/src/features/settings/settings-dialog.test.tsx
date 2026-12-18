import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import useDialogState from '@/hooks/use-dialog-state'
import { OpenaiQuotaSection } from './openai-quota-section'
import { PoolPane } from './pool-pane'
import { QuotaTierPane } from './quota-tier-pane'
import { StickyPane } from './sticky-pane'

vi.mock('@/hooks/use-dialog-state')
vi.mock('@tanstack/react-router', () => ({ Link: () => null }))
// Render portal content inline so these checks exercise the actual dialog markup.
vi.mock('@radix-ui/react-dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@radix-ui/react-dialog')>()),
  Portal: ({ children }: { children: ReactNode }) => children,
}))

function renderDialog(kind: string, pane: ReactNode) {
  vi.mocked(useDialogState).mockReturnValueOnce([kind, vi.fn()])
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{pane}</QueryClientProvider>
  )
  const footer = html.slice(html.lastIndexOf('data-slot="dialog-footer"'))
  return { html, footer }
}

describe('settings dialogs', () => {
  it('keeps account limits first and scrolls the body independently of the footer', () => {
    const { html, footer } = renderDialog(
      'retry',
      <PoolPane
        pool={{}}
        failover={{}}
        inference={{}}
        onPoolChange={vi.fn()}
        onFailoverChange={vi.fn()}
        onInferenceChange={vi.fn()}
      />
    )
    const body =
      html.match(
        /<div role="region"[^>]+><fieldset[^>]*>.*?<\/fieldset><\/div>/
      )?.[0] ?? ''
    expect(body).toMatch(/tabindex="0"/i)
    expect(body).toMatch(/overflow-y-auto[^>]*><fieldset/)
    expect(body).not.toContain('应用到草稿')
    expect(
      [...body.matchAll(/id="(failover-[^"]+)"/g)].slice(0, 2).map((m) => m[1])
    ).toEqual(['failover-accounts', 'failover-switches'])
    expect(body).toContain('failover-same-hop')
    expect(footer).toContain('应用到草稿')
  })

  it('locks editing and closing during save', () => {
    const { html, footer } = renderDialog(
      'binding',
      <StickyPane value={{}} saving onChange={vi.fn()} />
    )
    expect(html).toMatch(/<fieldset[^>]*disabled/)
    expect(html).not.toContain('data-slot="dialog-close"')
    expect(footer.match(/<button[^>]*disabled/g)).toHaveLength(2)
  })

  it('keeps the account list read-only', () => {
    const { footer } = renderDialog(
      'details',
      <OpenaiQuotaSection quota={{}} onChange={vi.fn()} />
    )
    expect(footer).toContain('关闭')
    expect(footer).not.toContain('应用到草稿')
  })

  it('prevents applying an invalid Claude quota', () => {
    const { footer } = renderDialog(
      'gates',
      <QuotaTierPane
        tiers={{}}
        quota={{
          exhaustion_guard_new_session: 0.95,
          exhaustion_guard_stop: 0.85,
        }}
        onChange={vi.fn()}
        onQuotaChange={vi.fn()}
      />
    )
    expect(footer).toMatch(/<button[^>]*disabled[^>]*>.*?应用到草稿/)
  })
})
