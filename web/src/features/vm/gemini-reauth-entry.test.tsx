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

vi.mock('./vm-actions-context', () => ({
  useVmActions: () => ({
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
  }),
}))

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
