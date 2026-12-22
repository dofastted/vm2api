import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { VmDrawerBody } from './vm-drawer'

const healthState = vi.hoisted(() => ({
  current: null as null | Record<string, unknown>,
}))

vi.mock('./vm-actions-context', () => ({ useVmActions: () => ({}) }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return { ...actual, useQuery: () => healthState.current }
})

function renderDetail() {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <VmDrawerBody
        vm={{ id: 'vm-7' } as Vm}
        now={Date.parse('2026-11-21T00:00:00Z')}
      />
    </QueryClientProvider>
  )
}

describe('request health slot wording', () => {
  it('states active slot count and the seven-day slot width', () => {
    healthState.current = {
      data: {
        range: '24h',
        slot_min: 120,
        start: '2026-11-14T00:00:00Z',
        buckets: [[1, 0]],
        top_errors: [],
      },
      isPending: false,
      isError: false,
    }
    const html = renderDetail()
    expect(html).toContain('有请求的时间段')
    expect(html).toContain('1 段 · 每段 2 小时')
    expect(html).not.toContain('有请求时长')
  })
})
