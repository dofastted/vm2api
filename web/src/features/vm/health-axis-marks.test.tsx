import {
  QueryClient,
  QueryClientProvider,
  keepPreviousData,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { AllowedModelsCard } from './allowed-models-card'
import { vmHealthQueryOptions } from './queries'
import { HealthAxis } from './vm-row-detail'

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
})
