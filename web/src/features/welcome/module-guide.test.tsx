import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ApiDemo } from './api-demo'
import { WelcomeChecklist } from './checklist'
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
    expect(html).toContain('用自己的 API Key 接 Anthropic、OpenAI 和 Gemini。')
    expect(html).toContain('调用密钥本身在密钥页管理。')
    expect(html).not.toContain('href="/anthropic"')
    expect(html).not.toContain('直接调用 Anthropic Messages')
  })

  it('explains the machines page and only links it when the user can open it', () => {
    const html = renderToStaticMarkup(<WelcomeModuleGuide views={null} />)
    expect(html).toContain('href="/machines"')
    expect(html).toContain('自己用的 Docker 容器和 KVM 虚拟机')

    const limited = renderToStaticMarkup(
      <WelcomeModuleGuide views={['cluster']} />
    )
    expect(limited).toContain('href="/cluster"')
    expect(limited).not.toContain('href="/machines"')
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
    expect(snippetsHtml).not.toContain('claude-sonnet-5')
  })

  it('offers a direct jump to client snippets on the unfinished first_request checklist step', () => {
    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <WelcomeChecklist
          views={null}
          payload={{
            user: 'admin',
            role: 'admin',
            status: 'pending',
            updated_at: null,
            needs_welcome: true,
            base_url: 'https://gateway.example.com',
            profile: null,
            guide_used: false,
            done_count: 5,
            total: 6,
            steps: [
              { id: 'admin_password', done: true },
              { id: 'egress', done: true },
              { id: 'slot_account', done: true },
              { id: 'schedulable', done: true },
              { id: 'api_key', done: true },
              { id: 'first_request', done: false },
            ],
          }}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('查看接入命令')
  })
})
