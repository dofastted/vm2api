import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { TrafficOps } from './traffic-ops'

describe('overview SLA empty wording', () => {
  it('does not present a default perfect SLA when there are no requests', () => {
    const html = renderToStaticMarkup(
      <TrafficOps
        ops={{ requests: 0, success: 0, errors: 0, sla: 1, error_rate: 0 }}
      />
    )
    expect(html).toContain('所选时段无请求')
    expect(html).not.toContain('100.0%')
    expect(html).not.toContain('0.0%')
  })

  it('does not claim an unknown window has no requests', () => {
    const html = renderToStaticMarkup(<TrafficOps ops={undefined} />)
    expect(html).not.toContain('所选时段无请求')
  })

  it('keeps the measured rates when every request succeeded', () => {
    const html = renderToStaticMarkup(
      <TrafficOps
        ops={{ requests: 2, success: 2, errors: 0, sla: 1, error_rate: 0 }}
      />
    )
    expect(html).toContain('100.0%')
    expect(html).toContain('0.0%')
    expect(html).not.toContain('所选时段无请求')
  })

  it('renders model family table with semantic table, scope=col headers, and keyboard-scrollable region', () => {
    const html = renderToStaticMarkup(
      <TrafficOps
        showModels
        ops={{
          requests: 3,
          success: 3,
          errors: 0,
          by_model: [{ model: 'claude-sonnet-4-6', requests: 3, errors: 0 }],
        }}
      />
    )
    expect(html).toContain('<table')
    expect(html).toContain('<th scope="col"')
    expect(html).toContain('role="region"')
    expect(html).toContain('tabindex="0"')
    expect(html).toContain('Sonnet')
  })

  it('keeps the family table adding up to the window totals', () => {
    const html = renderToStaticMarkup(
      <TrafficOps
        showModels
        ops={{
          requests: 10,
          errors: 4,
          by_model: [
            { model: 'claude-sonnet-4-6', requests: 3, errors: 1 },
            { model: 'gpt-5', requests: 5, errors: 2 },
          ],
        }}
      />
    )
    const other = html.slice(html.indexOf('其他模型'))
    expect(other).toMatch(/^其他模型<\/th><td[^>]*>7<\/td><td[^>]*>3</)
  })
})
