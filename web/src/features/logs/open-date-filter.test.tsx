import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ActiveFiltersDisplay } from './filters/active-filters-display'
import { IdentityFilters } from './filters/identity-filters'
import { TimeFilters } from './filters/time-filters'
import { UsageLogsFilters } from './filters/usage-logs-filters'
import { usageLogSessionSuggestionsQueryOptions } from './queries'

const mobileState = vi.hoisted(() => ({ isMobile: false }))

vi.mock('@/lib/api', () => ({ api: vi.fn() }))
vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => mobileState.isMobile,
}))
vi.mock('@/components/ui/popover', () => ({
  Popover: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  PopoverTrigger: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  PopoverAnchor: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  PopoverContent: ({
    children,
    className,
  }: {
    children?: React.ReactNode
    className?: string
  }) => (
    <div data-slot='popover-content' className={className}>
      {children}
    </div>
  ),
}))
vi.mock('@/components/ui/calendar', () => ({
  Calendar: ({ numberOfMonths }: { numberOfMonths?: number }) => (
    <div data-slot='calendar' data-months={numberOfMonths} />
  ),
}))

beforeEach(() => {
  mobileState.isMobile = false
})

const START = Date.parse('2026-11-21T09:15:30')
const END = Date.parse('2026-11-21T17:45:01')

function active(filters: { startTime?: number; endTime?: number }) {
  return renderToStaticMarkup(
    <ActiveFiltersDisplay
      isAdmin={false}
      filters={filters}
      options={undefined}
      onRemove={() => {}}
      onClearAll={() => {}}
    />
  )
}

describe('one-sided log date filters', () => {
  it('shows the local start boundary to the second', () => {
    const html = active({ startTime: START })
    expect(html).toContain('起始时间')
    expect(html).toContain('2026-11-21 09:15:30')
  })

  it('shows the inclusive local end boundary to the second', () => {
    const html = active({ endTime: END })
    expect(html).toContain('截止时间')
    expect(html).toContain('2026-11-21 17:45:00')
    expect(html).not.toContain('17:45:01')
  })

  it.each([
    [{ startTime: START }, '1'],
    [{ endTime: END }, '1'],
    [{}, undefined],
  ])('counts only the time section for %j', (filters, count) => {
    const html = renderToStaticMarkup(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <UsageLogsFilters
          isAdmin={false}
          filters={filters}
          onApply={() => {}}
          onReset={() => {}}
        />
      </QueryClientProvider>
    )
    const start = html.indexOf('时间范围</h3>')
    const section = html.slice(start, html.indexOf('</button>', start))
    const badge = section.match(/data-slot="badge"[^>]*>(\d+)<\/span>/)
    expect(badge?.[1]).toBe(count)
  })

  it('switches date range calendar to single month on mobile and wraps quick buttons', () => {
    mobileState.isMobile = false
    const desktopHtml = renderToStaticMarkup(
      <TimeFilters filters={{}} onChange={() => {}} />
    )
    expect(desktopHtml).toContain('data-months="2"')

    mobileState.isMobile = true
    const mobileHtml = renderToStaticMarkup(
      <TimeFilters filters={{}} onChange={() => {}} />
    )
    expect(mobileHtml).toContain('data-months="1"')
    expect(mobileHtml).toContain('flex-wrap')
    expect(mobileHtml).toContain('sm:min-w-[200px]')
    expect(mobileHtml).toContain('max-w-[calc(100vw-2rem)]')
  })

  it('shows error state instead of empty label when session suggestions fail', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const query = client.getQueryCache().build(client, {
      queryKey: usageLogSessionSuggestionsQueryOptions('').queryKey,
    })
    query.setState({
      status: 'error',
      error: new Error('suggestions down'),
      fetchStatus: 'idle',
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <IdentityFilters
          isAdmin={false}
          filters={{ sessionId: 'ab' }}
          options={undefined}
          optionsLoading={false}
          onChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('Session 建议加载失败：suggestions down')
    expect(html).not.toContain('未找到匹配的 Session ID')
  })
})
