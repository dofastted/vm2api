import {
  QueryClient,
  QueryClientProvider,
  keepPreviousData,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as useNowMod from '@/hooks/use-now'
import { AllowedModelsCard } from './allowed-models-card'
import { HealthScopePills } from './health-status-badges'
import { HealthAxis, VmRowDetail } from './vm-row-detail'
import { vmHealthQueryOptions } from './vm-stats-model'

describe('request health axis marks', () => {
  it('places seven-day marks by elapsed fractions of the rolling window', () => {
    const html = renderToStaticMarkup(<HealthAxis range='7d' />)
    expect(html).toContain('left:0%')
    expect(html).toContain('>7 天前<')
    expect(html).toContain('left:28.57142857142857%')
    expect(html).toContain('>5d<')
    expect(html).toContain('left:57.14285714285714%')
    expect(html).toContain('>3d<')
    expect(html).toContain('left:85.71428571428571%')
    expect(html).toContain('>1d<')
    expect(html).toContain('left:100%')
    expect(html).toContain('>现在<')
  })

  it('keeps previous data on vmHealthQueryOptions when switching 24h/7d', () => {
    expect(vmHealthQueryOptions('vm-01', '7d').placeholderData).toBe(
      keepPreviousData
    )
    expect(vmHealthQueryOptions('vm-01', '7d', true).queryKey).toEqual([
      'panel',
      'gemini',
      'vm-01',
      'health',
      '7d',
    ])
    expect(vmHealthQueryOptions('vm-01', '7d').queryKey).toEqual([
      'panel',
      'vm',
      'vm-01',
      'health',
      '7d',
    ])
  })

  it('renders error alert and retry button when model policy fails to load', async () => {
    const client = new QueryClient({
      defaultOptions: {
        queries: { retry: false, retryOnMount: false, staleTime: Infinity },
      },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    await client
      .fetchQuery({
        queryKey: ['panel', 'model-policy', 'anthropic'],
        queryFn: () => Promise.reject(new Error('model_catalog_unavailable')),
      })
      .catch(() => undefined)

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <AllowedModelsCard vm={{ id: 'vm-01', platform: 'anthropic' }} />
      </QueryClientProvider>
    )
    expect(html).toContain('模型矩阵加载失败：model_catalog_unavailable')
    expect(html).toContain('>重试<')
    expect(html).not.toContain('模型矩阵未加载')
  })

  it('does not mount HealthEvidenceDialog or start a row timer when closed with shared now', () => {
    const spy = vi.spyOn(useNowMod, 'useNow')
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <HealthScopePills
            now={1_700_000_000_000}
            vm={{
              id: 'vm-01',
              health_verdict: {
                credential: { kind: 'valid' },
                capacity: [],
                path: { kind: 'ok' },
                schedulability: { kind: 'blocked' },
                findings: [],
                quarantined: true,
              },
            }}
          />
        </QueryClientProvider>
      )
      expect(html).toContain('诊断')
      expect(spy).toHaveBeenCalledTimes(1)
      expect(spy).toHaveBeenCalledWith(30_000, false)
    } finally {
      spy.mockRestore()
    }
  })

  it('adds GPU-composited entrance animation class to VmRowDetail', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRowDetail
          id='vm-detail-vm-01'
          vm={{ id: 'vm-01' }}
          now={1_700_000_000_000}
          onOpenDetail={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('animate-vm-row-detail-in')
  })
})
