import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { GeneralError } from './general-error'

vi.mock('@tanstack/react-router', () => ({
  useNavigate: () => vi.fn(),
  useRouter: () => ({ history: { go: vi.fn() } }),
}))

describe('GeneralError', () => {
  it('keeps application errors separate from asset recovery', () => {
    const html = renderToStaticMarkup(
      <GeneralError error={new Error('boom')} />
    )

    expect(html).toContain('<h1')
    expect(html).toContain('500')
    expect(html).toContain('加载失败')
    expect(html).not.toContain('刷新页面')
    expect(html).not.toContain('boom')
  })

  it('drops the status code for a failed page chunk and hides the asset URL', () => {
    const html = renderToStaticMarkup(
      <GeneralError
        error={
          new Error(
            'Failed to fetch dynamically imported module: https://panel.example/assets/risk-DQ8f.js'
          )
        }
      />
    )

    expect(html).not.toContain('500')
    expect(html).toContain('页面资源加载失败')
    expect(html).toContain('刷新页面')
    expect(html).not.toContain('Reload')
    expect(html).not.toContain('panel.example')
  })
})
