import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { VmRowDetail } from './vm-row-detail'

const harness = vi.hoisted(() => ({
  openDetail: vi.fn(),
  openReauth: vi.fn(),
  buttons: [] as Array<{
    label: string
    onClick?: (event: {
      stopPropagation?: () => void
      currentTarget?: unknown
    }) => void
  }>,
}))

vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  const textOf = (node: unknown): string => {
    if (typeof node === 'string' || typeof node === 'number')
      return String(node)
    if (Array.isArray(node)) return node.map(textOf).join('')
    if (node && typeof node === 'object' && 'props' in node) {
      return textOf(
        (node as { props?: { children?: unknown } }).props?.children
      )
    }
    return ''
  }
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      harness.buttons.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as unknown as
          | ((event: {
              stopPropagation?: () => void
              currentTarget?: unknown
            }) => void)
          | undefined,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('./vm-actions-context', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./vm-actions-context')>()
  const actions = () => ({
    readOnly: false,
    openDetail: harness.openDetail,
    openReauth: harness.openReauth,
    openTest: vi.fn(),
    openStats: vi.fn(),
    openRecovery: vi.fn(),
    refreshToken: vi.fn(),
    recover: vi.fn(),
    recoverAllowed: true,
    refreshingId: null,
    recoveringId: null,
    isAdmin: true,
    perms: {
      admin: true,
      credential: true,
      power: true,
      proxy: true,
      remove: true,
      test: true,
      usageQuery: true,
    },
  })
  return { ...actual, useVmActions: actions, useOptionalVmActions: actions }
})

function makeGeminiVm(overrides: Partial<NonNullable<Vm['gemini']>> = {}): Vm {
  return {
    id: 'gemini-reauth-slot',
    name: 'tom@yibisuo.com',
    status: 'running',
    auth_mode: 'oauth',
    slot_platform: 'gemini',
    gemini: {
      id: 'gemini-reauth-slot',
      name: 'tom@yibisuo.com',
      proxy_id: 'px-1',
      proxy_ready: true,
      auth_state: 'reauth_required',
      auth_method: 'oauth',
      runtime_ready: false,
      billing_ready: false,
      kernel_version: '0.6.1',
      created_at: '2026-12-01T00:00:00Z',
      updated_at: '2026-12-20T00:00:00Z',
      models: [],
      account: {
        state: 'reauth_required',
        checked_at: '2026-12-20T00:00:00Z',
        email: 'tom@yibisuo.com',
        project_id: 'proj-1',
        region: null,
        plan: 'Google Workspace',
        plan_id: 'ws-gemini-teams-premium-tier',
        expires_at: null,
        quotas: [],
        credits: [],
      },
      ...overrides,
    },
  }
}

afterEach(() => {
  harness.openDetail.mockReset()
  harness.openReauth.mockReset()
  harness.buttons.length = 0
})

describe('Gemini regular reauth direct entries on VM list views', () => {
  it.each(['oauth', 'api_key'] as const)(
    'routes an unverified %s environment to the correct authorization entry',
    (auth_method) => {
      const vm = makeGeminiVm({
        auth_method,
        auth_state: 'unverified',
        account: null,
      })
      const client = new QueryClient()
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmRowDetail
            id='unverified'
            vm={vm}
            now={Date.now()}
            onOpenDetail={() => harness.openDetail(vm)}
          />
        </QueryClientProvider>
      )
      const authorize = harness.buttons.find(
        (button) => button.label === '去授权'
      )
      if (auth_method === 'oauth') {
        expect(html).toContain('竖线 = 时间进度')
        authorize?.onClick?.({ currentTarget: null })
        expect(harness.openReauth).toHaveBeenCalledWith(vm, null)
        expect(harness.openDetail).not.toHaveBeenCalled()
        return
      }
      expect(authorize).toBeUndefined()
      expect(html).toContain('API Key 按量计费')
      expect(html).not.toContain('竖线 = 时间进度')
      harness.buttons
        .find((button) => button.label.includes('打开完整详情'))
        ?.onClick?.({})
      expect(harness.openDetail).toHaveBeenCalledWith(vm)
      expect(harness.openReauth).not.toHaveBeenCalled()
    }
  )

  it('keeps disabled environments unschedulable and shows pending and completed automatic stops', () => {
    const client = new QueryClient()
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    const vm = makeGeminiVm({ auth_state: 'disabled' })
    const now = Date.now()
    const show = (state: 'pending' | 'completed') =>
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmRowDetail
            id='auto-stop'
            vm={{
              ...vm,
              inflight: 1,
              queue_depth: 0,
              seats_used: 1,
              seats_max: 8,
              schedule_level: 4,
              auto_stop: {
                state,
                reason: 'quota',
                detected_at: new Date(now).toISOString(),
                due_at: new Date(now + 90000).toISOString(),
                remaining_sec: 90,
                stopped_at:
                  state === 'completed' ? new Date(now).toISOString() : null,
                cancelled_at: null,
                attempts: 0,
                last_error: null,
              },
            }}
            now={now}
            onOpenDetail={() => undefined}
          />
        </QueryClientProvider>
      )
    const pending = show('pending')
    expect(pending).toMatch(/<button[^>]*role="switch"[^>]*disabled/)
    expect(pending).toContain('2 分钟后自动停用')
    expect(pending).toContain('data-row-detail-account-status')
    expect(pending).toContain('并发 1 / 8')
    expect(pending).toContain('排队 0')
    expect(pending).toContain('调度等级 P4')
    expect(show('completed')).toContain('已自动停用')
  })
  it('shows a direct 重新授权 button in VmRowDetail quick summary for reauth_required Gemini slots', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const vm = makeGeminiVm({ auth_state: 'reauth_required' })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmRowDetail
          id='row-detail-gemini-reauth'
          vm={vm}
          now={Date.parse('2026-12-20T12:00:00Z')}
          onOpenDetail={() => harness.openDetail(vm)}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('重新授权')
    const reauthBtn = harness.buttons.find((b) => b.label === '重新授权')
    expect(reauthBtn).toBeDefined()
    reauthBtn?.onClick?.({ currentTarget: null })
    expect(harness.openReauth).toHaveBeenCalledWith(vm, null)
  })
})
