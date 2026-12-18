import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ErrorCollection } from '@/types/panel-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ErrorCollectionPanel } from './error-collection-panel'
import { LogsPage } from './index'

const state = {
  isLoading: false,
  isError: false,
  data: undefined as unknown,
  search: {} as Record<string, unknown>,
  queriedKeys: [] as Array<readonly unknown[]>,
}
vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return {
    ...actual,
    getRouteApi: () => ({
      useNavigate: () => () => {},
      useSearch: () => state.search,
    }),
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: Parameters<typeof actual.useQuery>[0]) => {
      state.queriedKeys.push(options.queryKey)
      return options.queryKey[1] === 'request-logs-stats'
        ? state
        : actual.useQuery(options)
    },
  }
})

beforeEach(() => {
  state.search = {}
  state.queriedKeys = []
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
})

describe('log error collection missing wording', () => {
  it('shows a failed first stats load without exposing a confirmed empty collection', () => {
    state.isError = true
    state.data = undefined
    const failed = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(failed).toContain('错误统计加载失败')

    state.isError = false
    state.data = {
      window: { error_collection: { by_class: [], ingress_hits: [] } },
    }
    state.queriedKeys = []
    const empty = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(empty).not.toContain('错误统计加载失败')
    expect(empty).not.toContain('错误集合')
    expect(empty).not.toContain('应用筛选')
    expect(state.queriedKeys.some((key) => key[2] === 'filter-options')).toBe(
      false
    )

    state.search = { model: 'claude' }
    state.queriedKeys = []
    const filtered = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(filtered).toContain('应用筛选')
    expect(state.queriedKeys.some((key) => key[2] === 'filter-options')).toBe(
      true
    )
  })
})

const SAMPLE_COLLECTION: ErrorCollection = {
  by_class: [
    { id: 'quota', label: '触发限流', owner: 'provider', count: 12 },
    { id: 'auth', label: '鉴权失败', owner: 'client', count: 5 },
  ],
  by_code: [
    {
      error_class: 'quota',
      error_label: '触发限流',
      error_owner: 'provider',
      error_code: 'rate_limit_exceeded',
      count: 12,
      last_message: 'upstream overloaded',
      last_model: 'claude-sonnet-4-20250514',
      last_vm_code: 'vm-a-01',
      last_vm_id: 'vm-1',
    },
  ],
  ingress_hits: [],
}

describe('ErrorCollectionPanel default collapsed behavior', () => {
  it('defaults to collapsed when kin_logs_errors_open is unset and renders summary bar without error rows', () => {
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={['auth']}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('错误集合')
    expect(html).toContain('触发限流')
    expect(html).toContain('12')
    expect(html).toContain('已屏蔽 1 类')
    expect(html).not.toContain('rate_limit_exceeded')
    expect(html).not.toContain('upstream overloaded')
  })

  it('falls back to collapsed when localStorage access throws', () => {
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('storage disabled')
      },
      setItem: () => {},
    })
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="false"')
    expect(html).not.toContain('rate_limit_exceeded')
  })

  it('expands when kin_logs_errors_open is "1" in localStorage', () => {
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '1' : null),
      setItem: () => {},
    })
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="true"')
    expect(html).toContain('rate_limit_exceeded')
    expect(html).toContain('upstream overloaded')
  })

  it('respects explicit defaultOpen prop over localStorage', () => {
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '0' : null),
      setItem: () => {},
    })
    const expanded = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        defaultOpen
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(expanded).toContain('aria-expanded="true"')
    expect(expanded).toContain('rate_limit_exceeded')

    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '1' : null),
      setItem: () => {},
    })
    const collapsed = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        defaultOpen={false}
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(collapsed).toContain('aria-expanded="false"')
    expect(collapsed).not.toContain('rate_limit_exceeded')
  })
})
