import type { ReactElement, ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import {
  CardGridSkeleton,
  ChartSkeleton,
  TableSkeleton,
} from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  createFileRoute: () => (options: unknown) => ({ options }),
  redirect: (options: unknown) => ({ isRedirect: true, options }),
  Outlet: () => <main>outlet</main>,
  useNavigate: () => vi.fn(),
  useRouterState: () => false,
}))

vi.mock('@/components/layout/authenticated-layout', () => ({
  AuthenticatedLayout: ({ children }: { children?: ReactNode }) => (
    <div data-shell='authenticated-layout'>{children}</div>
  ),
}))

describe('page-skeletons primitives (§4.2)', () => {
  it('renders ChartSkeleton with metric tabs, 4 horizontal gridlines, and 5 x-axis ticks', () => {
    const html = renderToStaticMarkup(<ChartSkeleton height={240} />)
    expect(html).toContain('data-slot="chart-skeleton"')
    expect(html).toContain('data-slot="skeleton"')
    expect(html.match(/data-chart-tab-skeleton/g)).toHaveLength(3)
    expect(html.match(/data-chart-gridline/g)).toHaveLength(4)
    expect(html.match(/data-chart-xtick/g)).toHaveLength(5)

    const bodyOnly = renderToStaticMarkup(
      <ChartSkeleton height={280} showTabs={false} />
    )
    expect(bodyOnly).not.toContain('data-chart-tab-skeleton')
    expect(bodyOnly.match(/data-chart-gridline/g)).toHaveLength(4)
    expect(bodyOnly.match(/data-chart-xtick/g)).toHaveLength(5)
  })

  it('renders table and card grid skeletons with matching counts', () => {
    const tableHtml = renderToStaticMarkup(
      <TableSkeleton rows={5} columns={4} />
    )
    // 4 header cells + 5*4 body cells = 24 skeleton cells
    expect(tableHtml.match(/data-slot="skeleton"/g)).toHaveLength(24)

    const cardsHtml = renderToStaticMarkup(<CardGridSkeleton cards={4} />)
    expect(cardsHtml.match(/data-slot="skeleton"/g)).toHaveLength(12)
  })
})

describe('QueryGate skeleton, placeholder, and SWR rules (§4.2, §4.3, §4.5)', () => {
  it('shows the provided skeleton while loading and hides it once data arrives', () => {
    const loadingHtml = renderToStaticMarkup(
      <QueryGate
        loading={true}
        error={null}
        skeleton={<TableSkeleton rows={3} columns={3} />}
      >
        <div>真实表格内容</div>
      </QueryGate>
    )
    expect(loadingHtml).toContain('data-slot="skeleton"')
    expect(loadingHtml).not.toContain('真实表格内容')

    const loadedHtml = renderToStaticMarkup(
      <QueryGate
        loading={false}
        error={null}
        skeleton={<TableSkeleton rows={3} columns={3} />}
      >
        <div>真实表格内容</div>
      </QueryGate>
    )
    expect(loadedHtml).toContain('真实表格内容')
    expect(loadedHtml).not.toContain('data-slot="skeleton"')
  })

  it('keeps previous data visible with dimmed opacity and updating hint when isPlaceholderData is true', () => {
    const html = renderToStaticMarkup(
      <QueryGate
        loading={false}
        error={null}
        isPlaceholderData={true}
        skeleton={<TableSkeleton rows={3} columns={3} />}
      >
        <div>旧筛选数据</div>
      </QueryGate>
    )
    expect(html).toContain('旧筛选数据')
    expect(html).toContain('opacity-60')
    expect(html).toContain('更新中…')
    expect(html).not.toContain('data-slot="skeleton"')
  })

  it('keeps cached data visible with a non-destructive stale alert when background revalidation fails', () => {
    const html = renderToStaticMarkup(
      <QueryGate
        loading={false}
        error={null}
        staleError={new Error('upstream timeout')}
      >
        <div>缓存数据</div>
      </QueryGate>
    )
    expect(html).toContain('缓存数据')
    expect(html).toContain('数据可能已过期 · 重试中')
    expect(html).not.toContain('text-destructive')

    const auth401Html = renderToStaticMarkup(
      <QueryGate
        loading={false}
        error={null}
        staleError={new ApiError('unauthorized', 401)}
      >
        <div>缓存数据</div>
      </QueryGate>
    )
    expect(auth401Html).toContain('缓存数据')
    expect(auth401Html).not.toContain('数据可能已过期')
  })

  it('keeps the content in the same place when the stale alert comes and goes', () => {
    const content = <div>打开的抽屉</div>
    const place = (staleError: unknown) => {
      const gate = QueryGate({
        loading: false,
        error: null,
        staleError,
        children: content,
      }) as ReactElement<{ children: ReactNode[] }>
      return [gate.type, gate.props.children.indexOf(content)]
    }
    expect(place(new Error('upstream timeout'))).toEqual(place(null))
  })
})

describe('_authenticated route pending shell (§4.4, P2⑥, perf)', () => {
  it('keeps pendingMinMs=0 (no artificial 200ms hold) and preserves real AuthenticatedLayout in pendingComponent', async () => {
    const { Route } = await import('@/routes/_authenticated/route')
    const opts = Route.options as {
      pendingMs?: number
      pendingMinMs?: number
      pendingComponent?: () => ReactNode
    }
    expect(opts.pendingMs).toBe(150)
    expect(opts.pendingMinMs).toBe(0)

    const Pending = opts.pendingComponent!
    const html = renderToStaticMarkup(<Pending />)
    expect(html).toContain('data-shell="authenticated-layout"')
    expect(html).not.toContain('data-shell="authenticated-pending-shell"')
    expect(html).toContain('<main')
    expect(html).toContain('aria-busy="true"')
    expect(html).toContain('data-slot="skeleton"')
  })
})
