import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { LiveStatusBadge } from './live-status-badge'

vi.mock('@/components/ui/tooltip', () => ({
  Tooltip: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  TooltipTrigger: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  TooltipContent: ({ children }: { children?: React.ReactNode }) => (
    <div data-slot='tooltip-content'>{children}</div>
  ),
}))

describe('LiveStatusBadge', () => {
  it('renders Chinese copy for all four connection states', () => {
    const liveHtml = renderToStaticMarkup(<LiveStatusBadge status='live' />)
    expect(liveHtml).toContain('实时')
    expect(liveHtml).toContain('animate-ping')

    const reconnectingHtml = renderToStaticMarkup(
      <LiveStatusBadge status='reconnecting' />
    )
    expect(reconnectingHtml).toContain('重连中…')
    expect(reconnectingHtml).toContain('aria-disabled="true"')

    const pausedWithCountHtml = renderToStaticMarkup(
      <LiveStatusBadge status='paused' pendingCount={7} />
    )
    expect(pausedWithCountHtml).toContain('已暂停 · 7 条待插入')

    const pollingHtml = renderToStaticMarkup(
      <LiveStatusBadge status='polling' />
    )
    expect(pollingHtml).toContain('轮询中 · 每 5 秒')
    expect(pollingHtml).toContain('aria-disabled="true"')
  })

  it('omits the pending count suffix when paused with 0 pending rows', () => {
    const html = renderToStaticMarkup(
      <LiveStatusBadge status='paused' pendingCount={0} />
    )
    expect(html).toContain('已暂停')
    expect(html).not.toContain('条待插入')
    expect(html).toContain('点击恢复实时插入')
    expect(html).not.toContain('data-pause-reason=')
  })

  it('renders specific tooltip copy and data-pause-reason for every pauseReason', () => {
    const cases = [
      ['manual', '已手动暂停，点击恢复实时插入'],
      ['multi-page', '已加载多页历史，点击回到顶部并恢复实时插入'],
      ['scrolled', '已向下滚动浏览，点击回到顶部并恢复实时插入'],
      ['detail', '正在查看日志详情，关闭后自动恢复'],
      ['selection', '已选中日志文本，取消选中或点击恢复实时插入'],
      ['focus', '键盘聚焦在日志表中，移出焦点或点击恢复实时插入'],
    ] as const
    for (const [reason, copy] of cases) {
      const html = renderToStaticMarkup(
        <LiveStatusBadge status='paused' pauseReason={reason} />
      )
      expect(html).toContain(`data-pause-reason="${reason}"`)
      expect(html).toContain(copy)
    }
  })

  it('appends the high-frequency suffix when live and bursting', () => {
    const html = renderToStaticMarkup(
      <LiveStatusBadge status='live' bursting />
    )
    expect(html).toContain('实时')
    expect(html).toContain('· 高频')
    expect(html).toContain('每秒新增过多，已暂停逐行插入，点击提示合并')
  })

  it('hides status text label visually on mobile while keeping indicator and count', () => {
    const html = renderToStaticMarkup(
      <LiveStatusBadge status='paused' pendingCount={12} isMobile />
    )
    expect(html).toContain('12')
    expect(html).toContain('sr-only')
  })

  it('renders custom pollIntervalMs in polling label and tooltip', () => {
    const html = renderToStaticMarkup(
      <LiveStatusBadge status='polling' pollIntervalMs={3000} />
    )
    expect(html).toContain('轮询中 · 每 3 秒')
    expect(html).toContain('实时流不可用，已自动回退为每 3 秒轮询')
    expect(html).not.toContain('每 5 秒')
  })
})
