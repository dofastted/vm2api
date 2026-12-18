import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ApiDemo } from './api-demo'
import { WelcomeClientSnippets } from './client-snippets'
import { WelcomeModuleGuide } from './module-guide'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ to, children }: { to: string; children: string }) => (
    <a href={to}>{children}</a>
  ),
}))

describe('API module guide', () => {
  it('points API to upstream channels and keeps client keys separate', () => {
    const html = renderToStaticMarkup(<WelcomeModuleGuide views={null} />)

    expect(html).toContain('href="/api"')
    expect(html).toContain('配置 Anthropic 与 OpenAI 的上游 API 渠道。')
    expect(html).toContain('客户端密钥本身在密钥页。')
    expect(html).not.toContain('href="/anthropic"')
    expect(html).not.toContain('直接调用 Anthropic Messages')
  })

  it('renders accessible Radix Tabs with tabpanel and external copy button in ApiDemo and WelcomeClientSnippets', () => {
    const demoHtml = renderToStaticMarkup(
      <ApiDemo baseUrl='https://gateway.example.com' />
    )
    expect(demoHtml).toContain('role="tablist"')
    expect(demoHtml).toContain('role="tab"')
    expect(demoHtml).toContain('role="tabpanel"')
    expect(demoHtml).toContain('aria-controls=')
    expect(demoHtml).not.toMatch(/role="tablist"[^>]*>.*复制 Messages curl/)

    const snippetsHtml = renderToStaticMarkup(
      <WelcomeClientSnippets baseUrl='https://gateway.example.com' />
    )
    expect(snippetsHtml).toContain('role="tablist"')
    expect(snippetsHtml).toContain('role="tabpanel"')
    expect(snippetsHtml).toContain('role="region"')
    expect(snippetsHtml).toContain('tabindex="0"')
    expect(snippetsHtml).toContain('（新窗口打开）')
  })
})
