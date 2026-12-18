import type * as ReactQueryModule from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { OverviewPage } from './index'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

const mockQueryState = vi.hoisted(() => ({
  role: 'user' as 'admin' | 'super' | 'user',
  geminiEnvironments: [] as Array<Record<string, unknown>>,
  geminiCalls: [] as Array<{ enabled?: boolean; refetchInterval?: unknown }>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof ReactQueryModule>()
  return {
    ...actual,
    useQuery: (options?: {
      queryKey?: readonly unknown[]
      enabled?: boolean
      refetchInterval?: unknown
    }) => {
      const key = Array.isArray(options?.queryKey) ? options.queryKey : []
      if (key.includes('me')) {
        return {
          data: { user: 'u1', role: mockQueryState.role },
          isLoading: false,
          error: null,
        }
      }
      if (key.includes('gemini-environments')) {
        mockQueryState.geminiCalls.push({
          enabled: options?.enabled,
          refetchInterval: options?.refetchInterval,
        })
        if (options?.enabled === false) {
          return { data: undefined, isLoading: false, error: null }
        }
        return {
          data: {
            available: true,
            environments: mockQueryState.geminiEnvironments,
          },
          isLoading: false,
          error: null,
        }
      }
      return {
        data: {
          vms: [
            { id: 'a', has_token: true },
            { id: 'b', has_token: false },
          ],
          summary: {},
          totals: {},
          ops: {},
        },
        isLoading: false,
        error: null,
      }
    },
  }
})

describe('overview denominator wording', () => {
  it('names the different denominators beside the two ratios', () => {
    const html = renderToStaticMarkup(<OverviewPage />)
    expect(html).toContain('分母：有凭证的账号')
    expect(html).toContain('分母：全部虚拟机')
  })
})

describe('OverviewPage Google main-pool counter', () => {
  const sampleGeminiEnv = {
    id: 'gem-01',
    name: 'Gemini Env 01',
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    availability_state: 'available',
    restricted: false,
    kernel_version: '0.6.13',
    created_at: '2026-12-08T00:00:00Z',
    updated_at: '2026-12-08T00:00:00Z',
    models: [],
    account: null,
  }

  it('includes authorized Gemini environments for admins without high-frequency polling', () => {
    mockQueryState.role = 'admin'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('可用 1')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: true, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })

  it('does not query gemini-environments for super role', () => {
    mockQueryState.role = 'super'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('可用 0')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: false, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })
})
