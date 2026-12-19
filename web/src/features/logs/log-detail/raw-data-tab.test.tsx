import { isValidElement, type ReactNode } from 'react'
import type { RequestLogItem } from '@/types/panel-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { RawDataTab } from './raw-data-tab'

const fixture = vi.hoisted(() => ({
  item: undefined as RequestLogItem | undefined,
  isError: false,
  error: null as Error | null,
  stateHarness: null as null | { values: unknown[]; cursor: number },
}))
vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const h = fixture.stateHarness
      if (!h) return actual.useState(initial as never)
      const i = h.cursor++
      if (i >= h.values.length) {
        h.values[i] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.values[i],
        (next: unknown) => {
          h.values[i] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(h.values[i])
              : next
        },
      ]
    },
  }
})
vi.mock('@tanstack/react-query', () => ({
  useQuery: () =>
    fixture.isError
      ? {
          data: fixture.item ? { item: fixture.item } : undefined,
          isLoading: false,
          isError: true,
          error: fixture.error,
        }
      : { data: { item: fixture.item }, isLoading: false, isError: false },
}))
vi.mock('../queries', () => ({ requestLogQueryOptions: () => ({}) }))

afterEach(() => {
  fixture.item = undefined
  fixture.isError = false
  fixture.error = null
  fixture.stateHarness = null
})

function findButtonByText(
  node: ReactNode,
  label: string
): (() => void) | undefined {
  if (!isValidElement<{ children?: ReactNode; onClick?: () => void }>(node)) {
    if (Array.isArray(node)) {
      for (const child of node) {
        const hit = findButtonByText(child, label)
        if (hit) return hit
      }
    }
    return undefined
  }
  const children = node.props.children
  if (
    typeof node.props.onClick === 'function' &&
    Array.isArray(children) &&
    children.includes(label)
  ) {
    return node.props.onClick
  }
  return findButtonByText(children, label)
}

function render(item: RequestLogItem) {
  fixture.item = item
  return renderToStaticMarkup(<RawDataTab requestId='test' logMode='debug' />)
}

describe('outbound request header provenance', () => {
  it('identifies CLI final headers and keeps the envelope separate', () => {
    const html = render({
      outbound_headers_source: 'cli_final',
      outbound_headers: { 'content-length': '1234' },
      worker_envelope_headers: { 'x-app': 'cli' },
    })
    expect(html).toContain('最终出站请求头')
    expect(html).toContain('1234')
    expect(html).toContain('槽位入站请求头（中间值）')
    expect(html).toContain('凭证已脱敏')
    expect(html).toContain('role="group" aria-label="原始数据分段"')
    expect(html).toContain('aria-pressed="true"')
    expect(html).toContain('aria-pressed="false"')
  })

  it('shows unavailable rather than presenting the envelope as final', () => {
    const html = render({
      outbound_headers_source: 'unavailable',
      outbound_headers: null,
      worker_envelope_headers: { 'x-app': 'cli' },
    })
    expect(html).toContain('未获取到最终出站请求头')
    expect(html).toContain('槽位入站请求头（中间值）')
  })

  it('does not retroactively relabel historical values as final', () => {
    const html = render({ outbound_headers: { 'x-app': 'cli' } })
    expect(html).toContain('历史记录未标注采集位置')
    expect(html).not.toContain('>最终出站请求头<')
  })

  it('toggles word wrap between whitespace-pre-wrap and whitespace-pre', () => {
    fixture.item = { inbound_body: { token: 'a'.repeat(120) } }
    const harness = { values: [] as unknown[], cursor: 0 }
    fixture.stateHarness = harness

    const treeOn = RawDataTab({ requestId: 'test', logMode: 'debug' })
    const htmlOn = renderToStaticMarkup(treeOn)
    expect(htmlOn).toContain('自动换行')
    expect(htmlOn).toContain('aria-pressed="true"')
    expect(htmlOn).toContain('data-word-wrap="true"')
    expect(htmlOn).toContain('whitespace-pre-wrap')
    expect(htmlOn).toContain('break-all')

    const toggle = findButtonByText(treeOn, '自动换行')
    expect(toggle).toBeTypeOf('function')
    toggle!()

    harness.cursor = 0
    const htmlOff = renderToStaticMarkup(
      RawDataTab({ requestId: 'test', logMode: 'debug' })
    )
    expect(htmlOff).toContain('aria-pressed="false"')
    expect(htmlOff).toContain('data-word-wrap="false"')
    expect(htmlOff).toContain('whitespace-pre"')
    expect(htmlOff).not.toContain('whitespace-pre-wrap')
  })

  it('renders error state instead of empty debug notice when detail query fails', () => {
    fixture.item = undefined
    fixture.isError = true
    fixture.error = new Error('request failed')
    const html = renderToStaticMarkup(
      <RawDataTab requestId='req_err' logMode='normal' />
    )
    expect(html).toContain('原始数据加载失败：request failed')
    expect(html).not.toContain('未开启 debug 采样')
  })

  it('keeps cached sections and copy button visible with refresh warning when background refresh fails', () => {
    fixture.item = {
      inbound_body: { prompt: 'cached payload' },
    }
    fixture.isError = true
    fixture.error = new Error('503 Service Unavailable')
    const html = renderToStaticMarkup(
      <RawDataTab requestId='req_cached_err' logMode='debug' />
    )
    expect(html).toContain(
      '原始数据刷新失败：503 Service Unavailable，当前显示缓存内容'
    )
    expect(html).toContain('入站请求体')
    expect(html).toContain('cached payload')
    expect(html).toContain('复制')
    expect(html).not.toContain('原始数据加载失败')
  })

  it('omits deprecated cache_continuity, cache_prefix, and classifier sections', () => {
    const html = render({
      inbound_body: { hello: 'world' },
      cache_continuity: { score: 1 },
      cache_prefix: { len: 10 },
      classifier: { kind: 'ok' },
    })
    expect(html).toContain('入站请求体')
    expect(html).not.toContain('缓存连续性')
    expect(html).not.toContain('缓存前缀')
    expect(html).not.toContain('分类器')
  })
})
