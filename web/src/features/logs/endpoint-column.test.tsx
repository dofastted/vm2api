import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import {
  ENDPOINT_COLUMN_HINT,
  EndpointHeadLabel,
  HrEndpointCell,
} from './log-cells'
import {
  LOGS_COLUMN_ORDER,
  LOGS_COLUMN_SPECS,
  computeTableMinWidth,
} from './logs-display-prefs'

function cell(row: {
  endpoint: string | null
  method: string | null
  via: string | null
}) {
  return renderToStaticMarkup(
    <HrEndpointCell row={row} style={{ minWidth: 260 }} />
  )
}

describe('「端点」 column spec', () => {
  it('sits between 计费模型 and 思考强度 with the patched widths', () => {
    const i = LOGS_COLUMN_ORDER.indexOf('endpoint')
    expect(LOGS_COLUMN_ORDER[i - 1]).toBe('model')
    expect(LOGS_COLUMN_ORDER[i + 1]).toBe('reasoningEffort')
    expect(LOGS_COLUMN_SPECS.endpoint).toEqual({
      id: 'endpoint',
      label: '端点',
      minWidth: 260,
      defaultWidth: 300,
      maxWidth: 640,
      defaultFlex: 1,
    })
  })

  it('widens 缓存 / 成本 / 性能 so their numbers stop clipping', () => {
    expect(LOGS_COLUMN_SPECS.cache).toMatchObject({
      minWidth: 92,
      defaultWidth: 108,
      maxWidth: 280,
    })
    expect(LOGS_COLUMN_SPECS.cost).toMatchObject({
      minWidth: 104,
      defaultWidth: 112,
      maxWidth: 260,
    })
    expect(LOGS_COLUMN_SPECS.performance).toMatchObject({
      minWidth: 156,
      defaultWidth: 164,
      maxWidth: 320,
    })
  })

  it('places 状态 right after 时间 so failures are visible at 1280px without horizontal scroll', () => {
    expect(LOGS_COLUMN_ORDER[0]).toBe('time')
    expect(LOGS_COLUMN_ORDER[1]).toBe('status')
  })

  it('counts the endpoint column in the table min width', () => {
    expect(
      computeTableMinWidth(LOGS_COLUMN_ORDER) -
        computeTableMinWidth(LOGS_COLUMN_ORDER.filter((c) => c !== 'endpoint'))
    ).toBe(260)
  })
})

describe('HrEndpointCell', () => {
  it('renders the upper-cased method, the endpoint and the internal channel', () => {
    const html = cell({
      endpoint: '/v1/messages',
      method: 'post',
      via: 'go-worker-pool',
    })
    expect(html).toContain('data-col="endpoint"')
    expect(html).toContain('role="cell"')
    expect(html).toContain('style="min-width:260px"')
    expect(html).toContain('>POST</span>')
    expect(html).toContain('>/v1/messages</span>')
    expect(html).toContain('text-orange-700 dark:text-orange-300')
    expect(html).toContain('-webkit-line-clamp:2')
    expect(html).toContain('word-break:break-all')
    expect(html).toContain(
      '内部通道 <span class="font-mono">go-worker-pool</span>'
    )
    expect(html).toContain('title="POST /v1/messages\n内部通道 go-worker-pool"')
  })

  it('omits the method chip and the channel line when they are absent', () => {
    const html = cell({
      endpoint: '/v1beta/models/gemini-3-pro:streamGenerateContent',
      method: null,
      via: null,
    })
    expect(html).toContain(
      'title="/v1beta/models/gemini-3-pro:streamGenerateContent"'
    )
    expect(html).not.toContain('内部通道')
    expect(html).not.toContain('bg-muted px-1 font-mono font-semibold')
  })

  it('falls back to "-" when the row has no endpoint', () => {
    for (const endpoint of [null, '']) {
      const html = cell({ endpoint, method: 'POST', via: 'go-worker-pool' })
      expect(html).toContain(
        '<span class="logs-text-mono font-mono text-muted-foreground">-</span>'
      )
      expect(html).not.toContain('POST')
      expect(html).not.toContain('内部通道')
      expect(html).not.toContain('title=')
    }
  })
})

describe('「端点」 header', () => {
  it('explains the column and shows a ? badge', () => {
    expect(ENDPOINT_COLUMN_HINT).toBe(
      '端点就是这条请求发到号池的地址（请求方式 + 路径）。内部通道是号池内部转发这条请求用的线路。'
    )
    const html = renderToStaticMarkup(<EndpointHeadLabel />)
    expect(html).toContain('inline-flex cursor-help items-center gap-1')
    expect(html).toContain('端点')
    expect(html).toContain('>?</span>')
  })
})
