import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { LogDetailDialog } from './log-detail/log-detail-dialog'
import { LogsFullscreen } from './logs-fullscreen'
import { ProviderChainPopover } from './provider-chain-popover'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))

vi.mock('@radix-ui/react-dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@radix-ui/react-dialog')>()
  return {
    ...actual,
    Root: ({ open, children }: { open?: boolean; children?: ReactNode }) =>
      open ? <div data-mock-dialog-root='true'>{children}</div> : null,
    Portal: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Overlay: ({ className }: { className?: string }) => (
      <div data-mock-dialog-overlay='true' className={className} />
    ),
    Content: ({
      className,
      children,
    }: {
      className?: string
      children?: ReactNode
    }) => (
      <div data-mock-dialog-content='true' className={className}>
        {children}
      </div>
    ),
    Title: ({ children }: { children?: ReactNode }) => <h2>{children}</h2>,
    Description: ({ children }: { children?: ReactNode }) => <p>{children}</p>,
    Close: ({ children }: { children?: ReactNode }) => (
      <button type='button'>{children}</button>
    ),
  }
})

vi.mock('@radix-ui/react-popover', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@radix-ui/react-popover')>()
  return {
    ...actual,
    Root: ({ children }: { children?: ReactNode }) => <div>{children}</div>,
    Trigger: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Portal: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Content: ({
      className,
      children,
    }: {
      className?: string
      children?: ReactNode
    }) => (
      <div data-mock-popover-content='true' className={className}>
        {children}
      </div>
    ),
  }
})

vi.mock('@radix-ui/react-tooltip', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@radix-ui/react-tooltip')>()
  return {
    ...actual,
    Provider: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Root: ({ children }: { children?: ReactNode }) => <div>{children}</div>,
    Trigger: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Portal: ({ children }: { children?: ReactNode }) => <>{children}</>,
    Content: ({
      className,
      children,
    }: {
      className?: string
      children?: ReactNode
    }) => (
      <div data-mock-tooltip-content='true' className={className}>
        {children}
      </div>
    ),
    Arrow: ({ className }: { className?: string }) => (
      <span data-mock-tooltip-arrow='true' className={className} />
    ),
  }
})

function extractZIndex(classList: string): number {
  const matches = [
    ...classList.matchAll(/(?:^|\s)z-(?:\[(\d+)\]|(\d+))(?=\s|$)/g),
  ]
  expect(matches.length).toBeGreaterThan(0)
  const last = matches[matches.length - 1]
  return Number(last[1] ?? last[2])
}

function classForAttr(html: string, marker: string): string {
  const tagRegex = new RegExp(`<[^>]*${marker}[^>]*>`)
  const tagMatch = html.match(tagRegex)
  expect(tagMatch, `expected element matching ${marker}`).not.toBeNull()
  const classMatch = tagMatch![0].match(/class="([^"]+)"/)
  expect(classMatch, `expected class attribute on ${marker}`).not.toBeNull()
  return classMatch![1]
}

function sampleRow(overrides: Partial<UsageLogRow> = {}): UsageLogRow {
  return {
    id: 'log_1',
    requestId: 'req_1',
    createdAt: '2026-12-25T10:00:00.000Z',
    userId: null,
    userName: null,
    keyId: null,
    keyName: null,
    sessionId: 'sess_1',
    clientSessionId: null,
    inboundDeviceId: null,
    upstreamStatus: 200,
    providerName: 'acct@example.com',
    accountId: 'acc_1',
    vmId: 'vm-1',
    vmName: 'vm-a-01',
    vmCode: 'vm-a-01',
    model: 'claude-sonnet-4-6',
    originalModel: 'claude-sonnet-4-6',
    actualResponseModel: null,
    modelMismatch: 0,
    endpoint: '/v1/messages',
    protocol: 'anthropic.messages',
    method: 'POST',
    statusCode: 200,
    logMode: 'normal',
    inputTokens: 100,
    outputTokens: 50,
    cacheCreationInputTokens: 8310,
    cacheReadInputTokens: 410420,
    cacheCreation5mInputTokens: 8310,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: '5m',
    totalTokens: 418880,
    costUsd: 0.17,
    actualCostUsd: 0.17,
    groupCostMultiplier: 1,
    costBreakdown: null,
    durationMs: 10170,
    firstByteMs: 3810,
    ttftMs: 3810,
    generationMs: 6360,
    stopReason: 'end_turn',
    attemptCount: 2,
    finalState: 'verified',
    via: 'rust-kernel',
    stream: true,
    hasTools: false,
    serviceTier: null,
    upstreamServiceTier: null,
    speed: null,
    context1mApplied: null,
    reasoningEffort: 'max',
    errorClass: null,
    errorLabel: null,
    errorOwner: null,
    errorCode: null,
    errorMessage: null,
    jevState: null,
    blockedBy: null,
    blockedReason: null,
    userAgent: null,
    clientIp: null,
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [
      {
        attemptNumber: 1,
        vmId: 'vm-1',
        vmName: 'vm-a-01',
        vmCode: 'vm-a-01',
        accountId: 'acc_1',
        providerName: 'acct@example.com',
        model: 'claude-sonnet-4-6',
        selectionReason: 'roundrobin',
        upstreamStatus: 429,
        errorScope: 'provider',
        terminalState: 'retryable_error',
        action: 'retry',
        downstreamCommitted: false,
        waitMs: 10,
        queueWaitMs: 0,
        schedulingMs: 10,
        ttftMs: null,
        latencyMs: 200,
        startedAt: '2026-12-25T10:00:00.000Z',
        completedAt: '2026-12-25T10:00:00.200Z',
      },
      {
        attemptNumber: 2,
        vmId: 'vm-2',
        vmName: 'vm-a-02',
        vmCode: 'vm-a-02',
        accountId: 'acc_2',
        providerName: 'acct2@example.com',
        model: 'claude-sonnet-4-6',
        selectionReason: 'failover',
        upstreamStatus: 200,
        errorScope: null,
        terminalState: 'verified',
        action: null,
        downstreamCommitted: true,
        waitMs: 5,
        queueWaitMs: 0,
        schedulingMs: 5,
        ttftMs: 3810,
        latencyMs: 9970,
        startedAt: '2026-12-25T10:00:00.200Z',
        completedAt: '2026-12-25T10:00:10.170Z',
      },
    ],
    ...overrides,
  }
}

describe('logs overlay z-index stacking hierarchy', () => {
  it('stacks TooltipContent above LogDetailDialog (and its overlay) and stacks ProviderChainPopover above LogsFullscreen', () => {
    const queryClient = new QueryClient()

    const fullscreenHtml = renderToStaticMarkup(
      <QueryClientProvider client={queryClient}>
        <LogsFullscreen
          open
          title='日志'
          filters={{}}
          onOpenDetail={() => {}}
          onExit={() => {}}
        />
      </QueryClientProvider>
    )
    const fullscreenZ = extractZIndex(
      classForAttr(fullscreenHtml, 'data-mock-dialog-content="true"')
    )

    const chainPopoverHtml = renderToStaticMarkup(
      <ProviderChainPopover row={sampleRow()} onChainItemClick={() => {}} />
    )
    const chainPopoverZ = extractZIndex(
      classForAttr(chainPopoverHtml, 'data-mock-popover-content="true"')
    )

    const detailHtml = renderToStaticMarkup(
      <QueryClientProvider client={queryClient}>
        <LogDetailDialog state={{ row: sampleRow() }} onClose={() => {}} />
      </QueryClientProvider>
    )
    const detailOverlayZ = extractZIndex(
      classForAttr(detailHtml, 'data-mock-dialog-overlay="true"')
    )
    const detailContentZ = extractZIndex(
      classForAttr(detailHtml, 'data-mock-dialog-content="true"')
    )
    const detailTooltipZ = extractZIndex(
      classForAttr(detailHtml, 'data-mock-tooltip-content="true"')
    )
    const detailTooltipArrowZ = extractZIndex(
      classForAttr(detailHtml, 'data-mock-tooltip-arrow="true"')
    )

    expect(detailHtml).toContain(
      '缓存读取 / 输入侧总量（输入 + 缓存读 + 缓存写）'
    )
    expect(chainPopoverZ).toBeGreaterThan(fullscreenZ)
    expect(detailOverlayZ).toBeGreaterThan(chainPopoverZ)
    expect(detailContentZ).toBeGreaterThan(chainPopoverZ)
    expect(detailTooltipZ).toBeGreaterThan(detailOverlayZ)
    expect(detailTooltipZ).toBeGreaterThan(detailContentZ)
    expect(detailTooltipArrowZ).toBeGreaterThan(detailContentZ)
  })

  it('allows caller className to override TooltipContent z-index cleanly', () => {
    const html = renderToStaticMarkup(
      <Tooltip>
        <TooltipTrigger>trigger</TooltipTrigger>
        <TooltipContent className='z-[120]'>override</TooltipContent>
      </Tooltip>
    )
    const classes = classForAttr(html, 'data-mock-tooltip-content="true"')
    expect(classes).toContain('z-[120]')
    expect(classes).not.toContain('z-[100]')
  })
})
