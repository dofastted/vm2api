import type { ReactElement } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { BladeCallout } from './vm-rack-blade'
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

type CalloutActionElement = ReactElement<{
  children?: unknown
  onClick?: (event: { currentTarget?: unknown }) => void
}>

function renderBladeCalloutAction(
  vm: Vm,
  state: 'dead' | 'vacant' | 'unprobed'
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const captured: { actionEl: CalloutActionElement | null } = { actionEl: null }
  function Probe() {
    const callout = BladeCallout({ vm, state }) as ReactElement<{
      action?: CalloutActionElement
    }>
    captured.actionEl = callout.props.action ?? null
    return callout
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <Probe />
    </QueryClientProvider>
  )
  return { html, actionEl: captured.actionEl }
}

describe('Gemini regular reauth direct entries on VM list views', () => {
  it('routes BladeCallout 重新授权 directly to openReauth for reauth_required OAuth Gemini slots', () => {
    const vm = makeGeminiVm({ auth_state: 'reauth_required' })
    const { html, actionEl } = renderBladeCalloutAction(vm, 'dead')
    expect(html).toContain('重新授权')
    expect(actionEl?.props.children).toBe('重新授权')

    actionEl?.props.onClick?.({ currentTarget: null })
    expect(harness.openReauth).toHaveBeenCalledWith(vm, null)
    expect(harness.openDetail).not.toHaveBeenCalled()
  })

  it('routes BladeCallout 去授权 to openReauth for vacant OAuth Gemini slots and openDetail for API Key slots', () => {
    const oauthVm = makeGeminiVm({
      auth_state: 'unverified',
      auth_method: 'oauth',
    })
    const oauthRes = renderBladeCalloutAction(oauthVm, 'vacant')
    expect(oauthRes.html).toContain('去授权')
    oauthRes.actionEl?.props.onClick?.({ currentTarget: null })
    expect(harness.openReauth).toHaveBeenCalledWith(oauthVm, null)
    expect(harness.openDetail).not.toHaveBeenCalled()

    harness.openReauth.mockReset()
    const apiKeyVm = makeGeminiVm({
      auth_state: 'unverified',
      auth_method: 'api_key',
    })
    const keyRes = renderBladeCalloutAction(apiKeyVm, 'vacant')
    expect(keyRes.html).toContain('配置密钥')
    keyRes.actionEl?.props.onClick?.({ currentTarget: null })
    expect(harness.openDetail).toHaveBeenCalledWith(apiKeyVm)
    expect(harness.openReauth).not.toHaveBeenCalled()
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
