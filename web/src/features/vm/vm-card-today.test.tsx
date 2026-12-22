import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { VmDrawerBody } from './vm-drawer'

vi.mock('./vm-actions-context', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-actions-context')>()),
  useVmActions: () => ({ readOnly: false }),
  useOptionalVmActions: () => ({ readOnly: false }),
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
const vm = { id: 'vm-01', today_cost: 1.25, today_requests: 3 } as Vm

function renderDrawer(slot: Vm) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  client.setQueryData(['panel', 'vm', 'vm-01', 'health', '24h'], {
    range: '24h',
    slot_min: 30,
    start: '2026-11-21T00:00:00.000Z',
    buckets: [[1, 0]],
    top_errors: [],
  })
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <VmDrawerBody vm={slot} now={0} />
    </QueryClientProvider>
  )
}

describe('抽屉里的成本口径', () => {
  it('names Shanghai-calendar spend as Beijing time', () => {
    const html = renderDrawer(vm)
    expect(html).toContain('今日 · 北京时间')
    expect(html).toContain('$1.25')
    expect(html).toContain('近 7 天')
    expect(html).toContain('7 天额度窗口')
    expect(html).toContain('7 天额度窗口 · 成功 / 失败')
    expect(html).toContain('每请求 · 7 天额度窗口')
    expect(html).not.toContain('>7D</button>')
    expect(html).not.toContain('7D 成功 / 失败')
    expect(html).not.toContain('每请求 · 7D')
    expect(html).toContain('有请求的时间段')
    expect(html).toContain('1 段 · 每段 30 分钟')
    expect(html).not.toContain('有请求时长')
  })

  it('shows account lifetime cost and tokens next to the seven-day window', () => {
    const html = renderDrawer({
      ...vm,
      lifetime_usage: { cost: 72.3, tokens: 950 },
    })
    expect(html).toMatch(
      /账号总计<\/td><td>[^<]*<\/td><td>950<\/td><td>\$72\.30</
    )
    expect(html).toContain('7 天额度窗口')
  })
})
