import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { readFileSync } from 'node:fs'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { GeminiListNotice } from './gemini-list-notice'
import { allowedAction } from './vm-brief-model'
import { SlotActionButton } from './vm-brief-parts'
import { VmDrawerHead } from './vm-drawer'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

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

const PERMS = { credential: true, power: true }

/** 列表行里那颗主按钮；权限不够时 `allowedAction` 会退回调度开关。 */
function clickRowAction(vm: Vm): string | undefined {
  const action = allowedAction(vm, PERMS)
  if (action.kind === 'switch') throw new Error('没有主按钮')
  renderToStaticMarkup(
    <SlotActionButton vm={vm} action={action} onOpen={vi.fn()} />
  )
  const button = harness.buttons[harness.buttons.length - 1]
  button?.onClick?.({ currentTarget: null })
  return button?.label
}

describe('Gemini regular reauth direct entries on VM list views', () => {
  it('routes the row action 重新授权 directly to openReauth for reauth_required OAuth Gemini slots', () => {
    const vm = makeGeminiVm({
      auth_state: 'reauth_required',
      account_health: { status: 'reauth_required' },
    })
    expect(clickRowAction(vm)).toBe('重新授权')
    expect(harness.openReauth).toHaveBeenCalledWith(vm, null)
    expect(harness.openDetail).not.toHaveBeenCalled()
  })

  it('routes 去授权 to openReauth for vacant OAuth Gemini slots and openDetail for retired API Key slots', () => {
    const oauthVm = makeGeminiVm({
      auth_state: 'unverified',
      auth_method: 'oauth',
    })
    expect(clickRowAction(oauthVm)).toBe('去授权')
    expect(harness.openReauth).toHaveBeenCalledWith(oauthVm, null)
    expect(harness.openDetail).not.toHaveBeenCalled()

    harness.openReauth.mockReset()
    const apiKeyVm = makeGeminiVm({
      auth_state: 'unverified',
      auth_method: 'api_key',
    })
    expect(clickRowAction(apiKeyVm)).toBe('管理环境')
    expect(harness.openDetail).toHaveBeenCalledWith(apiKeyVm)
    expect(harness.openReauth).not.toHaveBeenCalled()
  })

  it('没有凭证权限的人看不到重新授权，退回调度开关', () => {
    expect(
      allowedAction(makeGeminiVm(), { credential: false, power: true })
    ).toEqual({ kind: 'switch' })
  })

  it('shows a direct 重新授权 button at the top of the drawer for reauth_required Gemini slots', () => {
    const vm = makeGeminiVm({
      auth_state: 'reauth_required',
      account_health: { status: 'reauth_required' },
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmDrawerHead
          vm={vm}
          now={Date.parse('2026-12-20T12:00:00Z')}
          onOpen={vi.fn()}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('重新授权')
    const reauthBtn = harness.buttons.find((b) => b.label === '重新授权')
    expect(reauthBtn).toBeDefined()
    reauthBtn?.onClick?.({ currentTarget: null })
    expect(harness.openReauth).toHaveBeenCalledWith(vm, null)
  })

  it('explains Gemini maintenance notice accurately by state without overstating impact and keeps .ve-head wrappable', () => {
    const qc = new QueryClient()
    qc.setQueryData(['panel', 'me'], { role: 'admin', user: 'admin' })
    const renderNotice = (
      props: Partial<React.ComponentProps<typeof GeminiListNotice>> = {}
    ) =>
      renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <GeminiListNotice
            kind='all'
            isAdmin
            failed={false}
            inventory={undefined}
            needsMaintenance
            {...props}
          />
        </QueryClientProvider>
      )

    const optionalHtml = renderNotice({
      inventory: {
        available: true,
        payload_state: 'installed',
        environments: [],
      },
    })
    expect(optionalHtml).toContain('Google 宿主组件有待维护或更新项')
    expect(optionalHtml).not.toContain('部分 Gemini 操作受限')
    expect(optionalHtml).toContain('设置 › Google › 宿主')

    const failedHtml = renderNotice({ failed: true })
    expect(failedHtml).toContain('读取 Gemini 环境失败')
    expect(failedHtml).toContain('设置 › Google › 宿主')

    const missingAgyHtml = renderNotice({
      inventory: {
        available: true,
        payload_state: 'invalid',
        payload_issue: 'gemini_agy_missing',
        environments: [],
      },
    })
    expect(missingAgyHtml).toContain('缺少 Antigravity CLI（agy）')

    const unavailableHtml = renderNotice({
      inventory: {
        available: false,
        host_message: '宿主维护服务未启动。',
        environments: [],
      },
    })
    expect(unavailableHtml).toContain('宿主维护服务未启动')

    const css = readFileSync(
      new URL('./vm-editorial.css', import.meta.url),
      'utf8'
    )
    expect(css).toMatch(/\.ve-head\s*\{[^}]*flex-wrap:\s*wrap/s)
  })
})
