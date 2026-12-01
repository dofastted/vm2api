import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { JevUsagePanel } from './jev-usage'
import { usageMoney } from './jev-usage-format'
import { jevKeyStatusTone } from './model'
import { RiskStatus } from './status-panel'

const passReasonState = {
  isLoading: false,
  isError: false,
  data: undefined as unknown,
}

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey?: unknown[] }) =>
      options.queryKey?.[1] === 'protocol-entry'
        ? passReasonState
        : {
            data: { items: [], rows: [], more: false },
            isLoading: false,
            isError: false,
          },
  }
})

function renderStatus() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: Infinity } },
  })
  try {
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <RiskStatus
          onOpen={() => {}}
          onOpenSource={() => {}}
          onLocateRule={() => {}}
        />
      </QueryClientProvider>
    )
  } finally {
    client.clear()
  }
}

const counts = {
  requests: 1,
  successful: 0,
  input_tokens: 0,
  output_tokens: 0,
  unknown_usage_requests: 1,
  estimated_cost_nano_usd: 0,
  unknown_cost_requests: 1,
}
function markup(errors = 0, open = true) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: Infinity } },
  })
  client.setQueryData(['panel', 'jev-usage'], {
    pages: [
      {
        started_at: '2026-10-25T00:00:00.000Z',
        day: '2026-10-25',
        keys: [
          {
            number: 1,
            masked_key: 'demo********1234',
            key_fingerprint: 'abcdef123456',
            retired: false,
            requests: 1,
            successful: 0,
            estimated_cost_nano_usd: 0,
            unknown_cost_requests: 1,
            status: 'insufficient_balance',
            last_request_at: '2026-10-25T01:00:00.000Z',
            last_http_status: 402,
          },
        ],
        total: counts,
        today: counts,
        storage_errors_since_start: errors,
        rows: [
          {
            id: 'test-row',
            created_at: '2026-10-25T01:00:00.000Z',
            request_id: 'request-1',
            model: 'jev-1.14.0',
            key_fingerprint: 'abcdef123456',
            http_status: 402,
            outcome: 'http_error',
            duration_ms: 9,
            input_tokens: null,
            output_tokens: null,
            estimated_cost_nano_usd: null,
          },
        ],
        has_more: false,
        next_cursor: null,
      },
    ],
    pageParams: [null],
  })
  try {
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <JevUsagePanel defaultOpen={open} />
      </QueryClientProvider>
    )
  } finally {
    client.clear()
  }
}
describe('JEV usage display', () => {
  it('never formats missing cost as zero', () => {
    expect(usageMoney(null)).toBe('未知')
    expect(usageMoney(42000)).toBe('$0.00004200')
  })
  it('renders both summary and detail tables with masked keys and unknown usage for failed calls', () => {
    const html = markup()
    expect(html).not.toContain('abcdef123456')
    expect(html.match(/<table\b/g)).toHaveLength(2)
    expect(html.match(/demo\*{8}1234/g)).toHaveLength(2)
    expect(html).toContain('402')
    expect(html).toContain(jevKeyStatusTone('insufficient_balance').text)
    expect(html).not.toContain('余额暂不可查询')
    expect(html).toContain('未返回')
    expect(html).toContain('未知')
    expect(html).not.toContain('role="alert"')
  })
  it('folds by default while keeping summary meta in the trigger', () => {
    const html = markup(0, false)
    expect(html).toContain('JEV 使用记录')
    expect(html).not.toContain('<table')
    expect(html).not.toContain('abcdef123456')
  })
  it('renders an alert banner when storage errors occurred', () => {
    const html = markup(2)
    expect(html).toContain('role="alert"')
    expect(html).toContain('2')
  })
  it('renders paused and cooling states with remaining seconds', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    client.setQueryData(['panel', 'jev-usage'], {
      pages: [
        {
          started_at: '2026-10-25T00:00:00.000Z',
          day: '2026-10-25',
          keys: [
            {
              number: 1,
              masked_key: 'auth********1111',
              key_fingerprint: '111111111111',
              retired: true,
              paused_reason: 'auth',
              seconds_left: null,
              requests: 1,
              successful: 1,
              estimated_cost_nano_usd: 0,
              unknown_cost_requests: 0,
              status: 'paused',
              last_request_at: '2026-10-25T01:00:00.000Z',
              last_http_status: 200,
            },
            {
              number: 2,
              masked_key: 'cool********2222',
              key_fingerprint: '222222222222',
              retired: true,
              paused_reason: 'overloaded',
              seconds_left: 24,
              requests: 1,
              successful: 1,
              estimated_cost_nano_usd: 0,
              unknown_cost_requests: 0,
              status: 'cooling',
              last_request_at: '2026-10-25T01:00:00.000Z',
              last_http_status: 529,
            },
          ],
          total: counts,
          today: counts,
          storage_errors_since_start: 0,
          rows: [],
          has_more: false,
          next_cursor: null,
        },
      ],
      pageParams: [null],
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <JevUsagePanel defaultOpen />
        </QueryClientProvider>
      )
      expect(html).toContain(jevKeyStatusTone('paused').text)
      expect(html).toContain(
        jevKeyStatusTone('cooling', { seconds_left: 24 }).text
      )
      expect(html).toContain('529')
      expect(html).not.toContain(`>${jevKeyStatusTone('normal').text}`)
    } finally {
      client.clear()
    }
  })
})

describe('risk pass reason states', () => {
  it('keeps loading and failure distinct from a confirmed empty reason list', () => {
    passReasonState.isLoading = true
    passReasonState.isError = false
    passReasonState.data = undefined
    const loading = renderStatus()
    expect(loading).toMatch(/读取中|加载中/)
    expect(loading).not.toMatch(/暂无放行原因/)
    expect(loading).not.toMatch(/放行原因.*失败/)

    passReasonState.isLoading = false
    passReasonState.isError = true
    const failed = renderStatus()
    expect(failed).toMatch(/放行原因.*失败/)
    expect(failed).not.toMatch(/暂无放行原因/)

    passReasonState.isError = false
    passReasonState.data = { passes: [] }
    const empty = renderStatus()
    expect(empty).toMatch(/暂无放行原因/)
    expect(empty).not.toMatch(/放行原因.*失败/)
    expect(empty).not.toBe(loading)
    expect(empty).not.toBe(failed)
  })
})
