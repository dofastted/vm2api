import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, test, vi } from 'vitest'
import { GeminiEnvironments } from './gemini-environments'
import {
  geminiBatchProxyIds,
  geminiProxyHasSeat,
  geminiSeats,
  geminiSeatsOf,
  type GeminiProxy,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: ReactNode }) => <a>{children}</a>,
}))

// Radix Select renders its items only while open; a plain stand-in shows them in static markup.
vi.mock('@/components/ui/select', () => {
  type P = { children?: ReactNode; value?: string; placeholder?: string }
  return {
    Select: ({ children }: P) => <div>{children}</div>,
    SelectTrigger: ({ children }: P) => <div>{children}</div>,
    SelectValue: ({ placeholder }: P) => <span>{placeholder}</span>,
    SelectContent: ({ children }: P) => <div>{children}</div>,
    SelectItem: ({ children, value }: P) => (
      <div data-item={value}>{children}</div>
    ),
  }
})

function row(id: string): GeminiProxy {
  return {
    id,
    label: id,
    enabled: true,
    status: 'ok',
    kind: 'socks5',
    address_family: 4,
  }
}

const env = (id: string, proxy_id: string) => ({ id, name: id, proxy_id })

test('seats count the environments on each row; the one already there keeps its row', () => {
  const seats = geminiSeats(1, [env('gemini-a', 'px-full')])
  expect(seats).not.toBeNull()
  expect(geminiProxyHasSeat('px-full', seats)).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-b')).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-a')).toBe(true)
  expect(geminiProxyHasSeat('px-free', seats)).toBe(true)
  expect(geminiSeatsOf('px-full', seats!)).toEqual({
    ids: ['gemini-a'],
    used: 1,
    limit: 1,
    free: 0,
  })
  expect(
    geminiProxyHasSeat('px-full', geminiSeats(2, [env('gemini-a', 'px-full')]))
  ).toBe(true)
})

test('without a reported cap (older server) or inventory, nothing is filtered', () => {
  expect(geminiSeats(undefined, [env('gemini-a', 'px-full')])).toBeNull()
  expect(geminiSeats(null, [])).toBeNull()
  expect(geminiSeats(1, undefined)).toBeNull()
  expect(geminiSeats(0, [])).toBeNull()
  expect(geminiProxyHasSeat('px-full', null)).toBe(true)
})

test('batch import gives each account its own seat, chosen row first, and marks the rest null', () => {
  const rows = [row('px-1'), row('px-2'), row('px-3')]
  const empty = geminiSeats(1, [])
  expect(geminiBatchProxyIds('px-2', rows, 3, empty)).toEqual([
    'px-2',
    'px-1',
    'px-3',
  ])
  expect(geminiBatchProxyIds('px-1', rows, 5, empty)).toEqual([
    'px-1',
    'px-2',
    'px-3',
    null,
    null,
  ])
  expect(geminiBatchProxyIds('px-1', rows, 3, geminiSeats(2, []))).toEqual([
    'px-1',
    'px-1',
    'px-2',
  ])
  // A row that is already full is skipped.
  expect(
    geminiBatchProxyIds(
      'px-1',
      rows,
      2,
      geminiSeats(1, [env('gemini-x', 'px-2')])
    )
  ).toEqual(['px-1', 'px-3'])
  // Unknown seats: every account on the chosen row, as before.
  expect(geminiBatchProxyIds('px-1', rows, 3, null)).toEqual([
    'px-1',
    'px-1',
    'px-1',
  ])
})

function client(
  proxies: GeminiProxy[],
  environments: { id: string; name: string; proxy_id: string }[],
  /** null = an older server that does not report the cap */
  bindLimitGemini: number | null = 1
) {
  const c = new QueryClient()
  c.setQueryData(['panel', 'me'], { role: 'admin' })
  c.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    environments: environments.map((e) => ({
      ...e,
      auth_method: 'oauth',
      auth_state: 'authorized',
      models: [],
    })),
  })
  c.setQueryData(['panel', 'gemini-egress-options'], {
    proxies,
    ...(bindLimitGemini != null
      ? { config: { bind_limit_gemini: bindLimitGemini } }
      : {}),
  })
  return c
}

function renderCreateForm(c: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <GeminiEnvironments />
    </QueryClientProvider>
  )
}

test('the create form only offers rows with a free Gemini seat', () => {
  const html = renderCreateForm(
    client([row('px-full'), row('px-free')], [env('gemini-a', 'px-full')])
  )
  expect(html).toContain('<option value="px-free">px-free</option>')
  expect(html).not.toContain('value="px-full"')
  expect(html).not.toContain('Gemini 环境名额都已占用')

  const allTaken = renderCreateForm(
    client([row('px-full')], [env('gemini-a', 'px-full')])
  )
  expect(allTaken).not.toContain('value="px-full"')
  expect(allTaken).toContain('每条代理的 Gemini 环境名额都已占用（每条 1 个）。')

  // An older server without the cap keeps every row and shows no seat note.
  const oldServer = renderCreateForm(
    client([row('px-full'), row('px-free')], [env('gemini-a', 'px-full')], null)
  )
  expect(oldServer).toContain('value="px-full"')
  expect(oldServer).not.toContain('Gemini 环境名额都已占用')
})

const me = {
  id: 'gemini-me',
  name: 'Gemini Me',
  proxy_id: 'px-mine',
  proxy_ready: true,
  auth_method: 'oauth' as const,
  auth_state: 'authorized' as const,
  runtime_ready: true,
  billing_ready: true,
  kernel_version: '0.0.0-test',
  created_at: null,
  updated_at: null,
  schedulable: true,
  models_discovered: false,
  models: [],
  account: null,
}

test('the change-proxy picker only offers other rows with a free Gemini seat', () => {
  const environments = [
    env('gemini-me', 'px-mine'),
    env('gemini-other', 'px-full'),
  ]
  const html = renderToStaticMarkup(
    <QueryClientProvider
      client={client(
        [row('px-mine'), row('px-full'), row('px-free')],
        environments
      )}
    >
      <GeminiProxyPanel
        environment={me}
        active
        seats={geminiSeats(1, environments)}
      />
    </QueryClientProvider>
  )
  expect(html).toContain('<div data-item="px-free">px-free</div>')
  expect(html).not.toContain('data-item="px-full"')
  // The row it already uses is the bound one, not a candidate.
  expect(html).not.toContain('data-item="px-mine"')
})

test('the change-proxy picker says so when every other row is taken', () => {
  const environments = [
    env('gemini-me', 'px-mine'),
    env('gemini-other', 'px-full'),
  ]
  const html = renderToStaticMarkup(
    <QueryClientProvider
      client={client([row('px-mine'), row('px-full')], environments)}
    >
      <GeminiProxyPanel
        environment={me}
        active
        seats={geminiSeats(1, environments)}
      />
    </QueryClientProvider>
  )
  expect(html).not.toContain('data-item="px-full"')
  expect(html).toContain('每条代理的 Gemini 环境名额都已占用（每条 1 个）。')
  // Without seats (older server) the other row is offered as before.
  const unknown = renderToStaticMarkup(
    <QueryClientProvider
      client={client([row('px-mine'), row('px-full')], environments, null)}
    >
      <GeminiProxyPanel environment={me} active seats={null} />
    </QueryClientProvider>
  )
  expect(unknown).toContain('data-item="px-full"')
})
