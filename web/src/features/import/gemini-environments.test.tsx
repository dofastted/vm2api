import type { ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import type { AccountImportAuthUrlResponse } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, onTestFinished, test, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { ApiError } from '@/lib/api'
import { setSession } from '@/lib/session'
import * as loginGuard from '@/features/auth/pending-login'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import {
  GOOGLE_AI_PLAN_STATUS_KEY,
  patchGeminiConfig,
} from '@/features/settings/queries'
import { geminiSlot } from '@/features/vm/gemini-slot'
import {
  GeminiBasicPrefs,
  GeminiEnvironments,
  GeminiLogin,
  GeminiOperationError,
  GeminiReauthPanel,
  type GeminiEnvironment,
  type GeminiInventory,
} from './gemini-environments'
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
  formatGeminiPlatform,
  shortFingerprintValue,
} from './gemini-identity-section'
import {
  buildGeminiCredentialFilename,
  defaultGeminiEnvName,
  ensureGeminiOAuthImport,
  fetchGeminiCredentialJson,
  GEMINI_AUTH_POLL_MS,
  GEMINI_NORMAL_POLL_MS,
  geminiInventoryRefetchInterval,
  geminiProxyAddress,
  geminiProxyOptionLabel,
  geminiProxyOptions,
  geminiSeats,
  importGeminiProxyText,
  isGeminiProxy,
  parseGeminiProxyHint,
  probeGeminiEnvironmentUsage,
  reauthorizeGeminiWithRt,
  unwrapGeminiEnvironment,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'

const geminiHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
  }>,
  inputs: [] as Array<{
    id?: string
    disabled?: boolean
    ariaLabel?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
    onKeyDown?: (e: {
      key: string
      preventDefault: () => void
      nativeEvent: { isComposing: boolean }
      keyCode: number
    }) => void
  }>,
  deletePending: null as string | null,
  queries: [] as Array<{ queryKey?: readonly unknown[]; enabled?: boolean }>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!geminiHarness.hooks) return actual.useState(initial as never)
      const idx = geminiHarness.hooks.cursor++
      if (idx >= geminiHarness.hooks.values.length) {
        geminiHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        geminiHarness.hooks.values[idx],
        (next: unknown) => {
          geminiHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  geminiHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (geminiHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@/components/ui/popover', async (load) => ({
  ...(await load<typeof import('@/components/ui/popover')>()),
  PopoverContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

vi.mock('@/components/ui/input', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/input')>()
  return {
    ...actual,
    Input: (props: React.ComponentProps<typeof actual.Input>) => {
      geminiHarness.inputs.push({
        id: props.id,
        disabled: props.disabled,
        ariaLabel: props['aria-label'],
        value: props.value,
        onChange: props.onChange as unknown as (e: {
          target: { value: string }
        }) => void,
        onKeyDown: props.onKeyDown as unknown as (e: {
          key: string
          preventDefault: () => void
          nativeEvent: { isComposing: boolean }
          keyCode: number
        }) => void,
      })
      return actual.Input(props)
    },
  }
})

const routerSearch = vi.hoisted(() => ({
  tab: undefined as string | undefined,
}))

vi.mock('@tanstack/react-router', () => ({
  useNavigate: () => vi.fn(),
  Link: ({ children }: { children: string }) => <a>{children}</a>,
  useSearch: ({
    select,
  }: {
    select?: (s: { tab?: string }) => unknown
  } = {}) => (select ? select({ tab: routerSearch.tab }) : routerSearch),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: ((
      options: { queryKey?: readonly unknown[]; enabled?: boolean },
      qc?: QueryClient
    ) => {
      geminiHarness.queries.push({
        queryKey: options?.queryKey,
        enabled: options?.enabled,
      })
      return (
        actual.useQuery as (opts: unknown, client?: QueryClient) => unknown
      )(options, qc)
    }) as typeof actual.useQuery,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      if (!geminiHarness.hooks) return result
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      return {
        ...result,
        isPending: Boolean(geminiHarness.deletePending),
        variables: geminiHarness.deletePending
          ? { type: 'delete', id: geminiHarness.deletePending }
          : undefined,
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof geminiHarness.confirmDialogs)[number]) => {
      geminiHarness.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    children,
  }: {
    open?: boolean
    children?: ReactNode
  }) => (open ? <div data-slot='alert-dialog'>{children}</div> : null),
  AlertDialogContent: ({ children }: { children?: ReactNode }) => (
    <div data-slot='alert-dialog-content'>{children}</div>
  ),
  AlertDialogHeader: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) => (
    <h2>{children}</h2>
  ),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => (
    <button type='button' disabled={disabled}>
      {children}
    </button>
  ),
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
      geminiHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

function showGemini(
  available: boolean,
  view: 'import' | 'vm' = 'import',
  kind: 'oauth' | 'api_key' = 'oauth',
  status: Partial<GeminiInventory> = {},
  role: 'admin' | 'user' = 'user'
) {
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role })
  client.setQueryData(['panel', 'gemini-environments'], {
    available,
    payload_state: 'awaiting_redemption',
    release_activated: false,
    ...status,
    environments: [
      {
        id: 'gemini-one',
        name: '宿主环境',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: kind,
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.3.0-rc.1',
        models: ['gemini-3.1-pro'],
        account:
          kind === 'api_key'
            ? { state: 'ok', quotas: [], credits: [] }
            : {
                email: 'fixture@example.test',
                state: 'partial',
                project_id: 'fixture-project',
                plan: 'Google AI Pro',
                quotas: [{ model: 'gemini-3.1-pro', remaining_fraction: 0 }],
                quota_groups: [
                  {
                    name: 'Gemini Pro',
                    windows: [
                      {
                        id: 'gemini-5h',
                        period: '5h',
                        remaining_fraction: 0.25,
                        reset_at: '2030-01-01T05:00:00Z',
                      },
                      {
                        id: 'gemini-weekly',
                        period: 'weekly',
                        remaining_fraction: null,
                      },
                    ],
                  },
                ],
                credits: [{ type: 'AI', amount: '0' }],
              },
      },
    ],
  })
  client.setQueryData(['panel', 'proxies'], {
    proxies: [
      {
        id: 'px-one',
        label: '允许的平台代理',
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
      },
      {
        id: 'px-tenant',
        label: '租户代理',
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
        owner_user_id: 'tenant',
      },
      {
        id: 'px-direct',
        label: '宿主直连',
        enabled: true,
        status: 'ok',
        kind: 'local',
      },
    ],
  })
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments
        environmentId={view === 'vm' ? 'gemini-one' : undefined}
      />
    </QueryClientProvider>
  )
}

test('Gemini shows the socket failure without claiming the service is disabled', () => {
  const asAdmin = showGemini(
    false,
    'import',
    'oauth',
    { host_message: '控制面无权访问 Gemini 控制 socket' },
    'admin'
  )
  expect(asAdmin).toContain('控制面无权访问 Gemini 控制 socket')
  expect(asAdmin).toContain('设置 › Google › 宿主')
  expect(asAdmin).not.toContain('创建 Gemini 环境')
  expect(asAdmin).not.toContain('启动 Google 授权终端并开始导入')

  const asUser = showGemini(
    false,
    'import',
    'oauth',
    { host_message: '控制面无权访问 Gemini 控制 socket' },
    'user'
  )
  expect(asUser).toContain('控制面无权访问 Gemini 控制 socket')
  expect(asUser).toContain('请管理员到「设置 › Google › 宿主」处理。')
  expect(asUser).not.toContain('创建 Gemini 环境')
  expect(asUser).not.toContain('启动 Google 授权终端并开始导入')
})

test('VM details distinguish missing Antigravity files from OAuth host prerequisites', async () => {
  const html = showGemini(true, 'vm', 'oauth', {
    payload_state: 'not_configured',
    payload_issue: 'gemini_payload_incomplete',
    oauth_runtime_issue: 'gemini_egress_unavailable',
  })
  expect(html).toContain('Antigravity 签名载荷不完整')
  expect(html).toContain('宿主缺少可用的 kin-egress')
  expect(html).toContain('Antigravity 额度与使用分析')

  const missingAgyHtml = showGemini(true, 'vm', 'oauth', {
    payload_state: 'not_configured',
    payload_issue: 'gemini_agy_missing',
  })
  expect(missingAgyHtml).toContain('缺少 Antigravity CLI（agy）')

  const apparmorHtml = showGemini(true, 'vm', 'oauth', {
    payload_state: 'installed',
    release_activated: true,
    oauth_runtime_issue: 'gemini_sandbox_apparmor_restricted',
  })
  expect(apparmorHtml).toContain('AppArmor 限制了非特权 user namespace')

  const sandboxHtml = showGemini(true, 'vm', 'oauth', {
    payload_state: 'installed',
    release_activated: true,
    oauth_runtime_issue: 'gemini_sandbox_unavailable',
  })
  expect(sandboxHtml).toContain('宿主机非特权沙箱（bwrap）不可用')

  const planStatus: Partial<GeminiInventory> = {
    payload_state: 'installed',
    release_activated: true,
  }
  showGemini(true, 'vm', 'oauth', planStatus, 'admin')
  await vi.dynamicImportSettled()
  expect(showGemini(true, 'vm', 'oauth', planStatus, 'admin')).toContain(
    '未绑定官方 OAuth'
  )
  expect(showGemini(true, 'vm', 'oauth', planStatus, 'user')).not.toContain(
    '未绑定官方 OAuth'
  )
})

test('Gemini import renders streamlined 2-choice OAuth / RT-JSON flow without API key or clutter', () => {
  const html = showGemini(true)
  expect(html).toContain('不创建虚拟机')
  expect(html).toContain('兑换当前版本的 CRAGGemini 内核')
  expect(html).toContain('配置或选择出口代理')
  expect(html).toContain('粘贴代理配置')
  expect(html).toContain('导入并选用')
  expect(html).toContain('启动 Google 授权终端并开始导入')
  expect(html).toContain('Google 授权')
  expect(html).toContain('使用 RT 或者 JSON 格式导入')
  expect(html.match(/name="gemini-auth-method"/g)).toHaveLength(2)
  expect(html).not.toContain('Gemini API Key')
  expect(html).not.toContain('gemini-api-key')
  expect(html).not.toContain('导入 Gemini API Key')
  expect(html).toContain('允许的平台代理')
  expect(html).not.toContain('租户代理')
  expect(html).not.toContain('宿主直连')
  expect(html).not.toContain('fixture@example.test')
  expect(html).not.toContain('gemini-name')
  expect(html).not.toContain('环境名称')
  expect(html).not.toContain('Clearcut 遥测')
  expect(html).not.toContain('设备指纹与 Clearcut 遥测')
  expect(html).not.toContain('重置硬件指纹')
  expect(html).not.toContain('重置指纹')
  expect(html).not.toContain('重置环境')
})

test('VM page renders Gemini inventory and measured data without treating the host as a VM slot', () => {
  const html = showGemini(true, 'vm')
  expect(html).toContain('Gemini 宿主环境')
  expect(html).toContain('fixture@example.test')
  expect(html).toContain('fixture-project')
  expect(html).toContain('Google AI Pro')
  expect(html).toContain('gemini-3.1-pro')
  expect(html).toContain('0%')
  expect(html).toContain('AI: 0')
  expect(html).toContain('部分数据未返回')
  expect(html).toContain('刷新数据')
  expect(html).not.toContain('创建 Gemini 环境')
})

test('VM details separate official pool utilization, absent values and unavailable local usage', () => {
  const html = showGemini(true, 'vm')
  expect(html).toContain('Antigravity 额度与使用分析')
  expect(html).toContain('Gemini Pro')
  expect(html).toContain('5 小时')
  expect(html).toContain('已用 75% · 剩余 25%')
  expect(html).toContain('每周')
  expect(html).toContain('未提供比例')
  expect(html).toContain('已用 100% · 剩余 0%')
  expect(html).toContain('本地逐回合用量尚不可用')
})

test('retired Gemini API key environment can only be inspected, exported and deleted', () => {
  const html = showGemini(true, 'vm', 'api_key', {}, 'admin')
  expect(html).toContain('已停用，请改用 API 渠道')
  expect(html).toContain('导出完整包')
  expect(html).toContain('删除')
  expect(html).not.toContain('刷新数据')
  expect(html).not.toContain('下载原始 JSON')
  expect(html).not.toContain('已用 0%')
})

test('CRAGGemini subscription mode renders subscription status and seat bind/release controls', () => {
  const unboundClient = new QueryClient()
  unboundClient.setQueryData(['panel', 'me'], { role: 'admin' })
  unboundClient.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    payload_mode: 'crag_subscription',
    release_activated: true,
    crag_subscription: {
      configured: true,
      active: true,
      product: 'craggemini',
      host_id: 'host-1',
      sync_pending: false,
      version: 2,
      revision: 2,
      issued_at: 1_800_000_000,
      expires_at: 1_803_000_000,
      slot_limit: 2,
      used_slots: 1,
      available_slots: 1,
      reclaim_supported: true,
    },
    environments: [
      {
        id: 'gemini-unbound',
        name: '未绑席位',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.3.0',
        models: ['gemini-3-flash'],
        models_discovered: true,
        crag_license: {
          product: 'craggemini',
          status: 'unlicensed',
          valid: false,
          seat_required: true,
          code: 'license_required',
        },
        account: null,
      },
      {
        id: 'gemini-bound',
        name: '已绑席位',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.3.0',
        models: ['gemini-3-flash'],
        models_discovered: true,
        crag_license: {
          product: 'craggemini',
          status: 'valid',
          valid: true,
          seat_required: true,
          scope: 'host',
          seat: 1,
        },
        account: null,
      },
    ],
  })
  const unboundHtml = renderToStaticMarkup(
    <QueryClientProvider client={unboundClient}>
      <GeminiEnvironments environmentId='gemini-unbound' />
    </QueryClientProvider>
  )
  expect(unboundHtml).toContain('CRAGGemini 宿主订阅已激活')
  expect(unboundHtml).toContain('未绑定 CRAGGemini 订阅授权名额')
  expect(unboundHtml).toContain('绑定 CRAG 授权名额')

  const boundHtml = renderToStaticMarkup(
    <QueryClientProvider client={unboundClient}>
      <GeminiEnvironments environmentId='gemini-bound' />
    </QueryClientProvider>
  )
  expect(boundHtml).toContain('已绑定授权名额 #1')
  expect(boundHtml).toContain('释放 CRAG 授权名额')

  const syncPendingClient = new QueryClient()
  syncPendingClient.setQueryData(['panel', 'me'], { role: 'admin' })
  syncPendingClient.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    payload_mode: 'crag_subscription',
    release_activated: true,
    crag_subscription: {
      configured: true,
      active: false,
      product: 'craggemini',
      host_id: 'host-1',
      sync_pending: true,
      version: 2,
      revision: 2,
      issued_at: 1_800_000_000,
      expires_at: 1_803_000_000,
      slot_limit: 2,
      used_slots: 1,
      available_slots: 0,
      reclaim_supported: true,
    },
    environments: [
      {
        id: 'gemini-mismatch',
        name: '载荷换签',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.4.10',
        models: ['gemini-3-flash'],
        models_discovered: true,
        crag_license: {
          product: 'craggemini',
          status: 'invalid',
          valid: false,
          seat_required: true,
          code: 'license_payload_key_mismatch',
        },
        account: null,
      },
    ],
  })
  const syncPendingHtml = renderToStaticMarkup(
    <QueryClientProvider client={syncPendingClient}>
      <GeminiEnvironments environmentId='gemini-mismatch' />
    </QueryClientProvider>
  )
  expect(syncPendingHtml).toContain('CRAGGemini 宿主订阅正在同步上次变更')
  expect(syncPendingHtml).toContain('继续同步订阅')
  expect(syncPendingHtml).toContain('CRAGGemini 许可与当前载荷版本不匹配')
  expect(syncPendingHtml).toContain('重新绑定 CRAG 授权名额')
  expect(syncPendingHtml).not.toContain('CRAGGemini 宿主订阅未激活')
})

test('CRAG host resource exhaustion does not offer seat rebind', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    payload_mode: 'crag_subscription',
    release_activated: true,
    crag_subscription: {
      configured: true,
      active: true,
      product: 'craggemini',
      host_id: 'host-1',
      sync_pending: false,
      version: 2,
      revision: 2,
      issued_at: 1_800_000_000,
      expires_at: 1_803_000_000,
      slot_limit: 2,
      used_slots: 1,
      available_slots: 1,
      reclaim_supported: true,
    },
    environments: [
      {
        id: 'gemini-emfile',
        name: 'FD 耗尽',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.4.10',
        models: ['gemini-3-flash'],
        models_discovered: true,
        crag_license: {
          product: 'craggemini',
          status: 'host_resource_exhausted',
          valid: false,
          seat_required: true,
          code: 'gemini_host_resource_exhausted',
        },
        account: null,
      },
    ],
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-emfile' />
    </QueryClientProvider>
  )
  expect(html).toContain('宿主机文件描述符耗尽')
  expect(html).not.toContain('重新绑定 CRAG 授权名额')
  expect(html).not.toContain('绑定 CRAG 授权名额')
})

test('GeminiLogin exposes terminal OAuth instructions, backfill code form, and copyable link alongside open action', () => {
  const url =
    'https://accounts.google.com/o/oauth2/auth?redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&code_challenge_method=S256&state=s1&code_challenge=c1'
  const html = renderToStaticMarkup(
    <GeminiLogin
      environmentId='gemini-one'
      oauthAvailable
      proxyReady
      initialAuthUrl={url}
    />
  )
  expect(html).toContain('Google 授权链接')
  expect(html).toContain('复制链接')
  expect(html).toContain('打开 Google 授权页')
  expect(html).toContain('readOnly=""')
  expect(html).toContain('accounts.google.com/o/oauth2/auth')
  expect(html).toContain('target="_blank"')
  expect(html).toContain('rel="noreferrer"')
  expect(html).toContain('回填授权码')
  expect(html).toContain('Google 授权进度')
  expect(html).toContain('data-gemini-login-step="2"')
  expect(html).not.toContain('aria-current="step"')
  expect(html).toMatch(/role="status"[^>]*aria-label="Google 授权进度"/)
  expect(html).toContain('打开链接登录')
  expect(html).not.toContain('3. 粘贴回调链接或授权码')
  expect(html).toContain('使用此环境绑定代理的浏览器')
  expect(html).toContain('agy')
  expect(html).toContain('<details')
  expect(html).not.toMatch(/<details[^>]* open/)
  expect(html).toContain('查看终端')
  expect(html).toMatch(
    /<textarea[^>]*readonly=""[^>]*>https:\/\/accounts\.google\.com/i
  )
  expect(html.indexOf('打开 Google 授权页')).toBeLessThan(
    html.indexOf('查看终端')
  )
})

test('GeminiOperationError renders remediation guidance and maintenance link for host launch failures', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  const authLaunchHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiOperationError
        error={
          new ApiError(
            'Gemini 宿主服务在线，但 Google 授权流程未能启动，请检查宿主服务日志与绑定代理的出口连通性',
            503,
            'gemini_authorization_unavailable'
          )
        }
      />
    </QueryClientProvider>
  )
  expect(authLaunchHtml).toContain('未能拉起授权进程')
  expect(authLaunchHtml).toContain('设置 › Google › 宿主')

  const apiKeyHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiOperationError
        error={
          new ApiError(
            'Google 未接受该 Gemini API Key，请检查密钥和项目权限',
            400,
            'gemini_api_key_rejected'
          )
        }
      />
    </QueryClientProvider>
  )
  expect(apiKeyHtml).toContain('Google AI Studio 核对 API Key 有效性')
  expect(apiKeyHtml).not.toContain('设置 › Google › 宿主')
})

test('geminiProxyOptionLabel displays IP/host, distinct exit IP, region, latency, and falls back safely', () => {
  const base = {
    enabled: true,
    status: 'ok',
    kind: 'socks5',
    address_family: 4,
  }
  expect(geminiProxyAddress({ host: '45.67.89.10', port: 1080 })).toBe(
    '45.67.89.10:1080'
  )
  expect(geminiProxyAddress({ host: '2001:db8::1', port: 1080 })).toBe(
    '[2001:db8::1]:1080'
  )
  expect(geminiProxyAddress({})).toBeNull()

  expect(
    geminiProxyOptionLabel({
      ...base,
      id: 'px-4a07ab03',
      label: null,
      host: '45.67.89.10',
      port: 1080,
    })
  ).toBe('45.67.89.10:1080 · px-4a07ab03')

  expect(
    geminiProxyOptionLabel({
      ...base,
      id: 'px-4a07ab03',
      label: null,
      host: '45.67.89.10',
      port: 1080,
      geo: { ip: '45.67.89.10', country_code: 'US' },
      latency_ms: 82,
    })
  ).toBe('45.67.89.10:1080 · US · 82ms · px-4a07ab03')

  expect(
    geminiProxyOptionLabel({
      ...base,
      id: 'px-relay',
      label: '美国住宅',
      host: 'us.relay.example',
      port: 10800,
      geo: { ip: '203.0.113.45', country_code: 'US' },
      latency_ms: 115,
    })
  ).toBe(
    '美国住宅 · us.relay.example:10800 · 出口 203.0.113.45 · US · 115ms · px-relay'
  )

  expect(
    geminiProxyOptionLabel({
      ...base,
      id: 'px-bare',
    })
  ).toBe('px-bare')
})

test('Gemini import selector and proxy panel render proxy IP and exit IP for unlabeled proxies', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    environments: [
      {
        id: 'gemini-ip',
        name: 'Gemini IP',
        proxy_id: 'px-4a07ab03',
        proxy_ready: true,
        auth_method: 'oauth',
        auth_state: 'authorized',
        schedulable: true,
        models_discovered: false,
        models: [],
      },
    ],
  })
  client.setQueryData(['panel', 'proxies'], {
    proxies: [
      {
        id: 'px-4a07ab03',
        label: null,
        host: '45.67.89.10',
        port: 1080,
        geo: { ip: '203.0.113.45', country_code: 'US' },
        latency_ms: 68,
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
      },
      {
        id: 'px-a49903b0',
        label: null,
        host: '198.51.100.22',
        port: 1080,
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
      },
    ],
  })

  const importHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments />
    </QueryClientProvider>
  )
  expect(importHtml).toContain(
    '45.67.89.10:1080 · 出口 203.0.113.45 · US · 68ms · px-4a07ab03'
  )
  expect(importHtml).toContain('198.51.100.22:1080 · px-a49903b0')

  const vmHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-ip' />
    </QueryClientProvider>
  )
  expect(vmHtml).toContain(
    '45.67.89.10:1080 · 出口 203.0.113.45 · US · 68ms · px-4a07ab03'
  )

  const proxyPanelHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiProxyPanel
        environment={{
          id: 'gemini-ip',
          name: 'Gemini IP',
          proxy_id: 'px-4a07ab03',
          proxy_ready: true,
          auth_method: 'oauth',
          auth_state: 'authorized',
          runtime_ready: true,
          billing_ready: true,
          kernel_version: '0.4.7',
          created_at: null,
          updated_at: null,
          schedulable: true,
          models_discovered: false,
          models: [],
          account: null,
        }}
        active
      />
    </QueryClientProvider>
  )
  expect(proxyPanelHtml).toContain('代理地址')
  expect(proxyPanelHtml).toContain('45.67.89.10:1080')
  expect(proxyPanelHtml).toContain('出口 IP')
  expect(proxyPanelHtml).toContain('203.0.113.45')
})

test('isGeminiProxy accepts HTTP and domain proxies while rejecting local and IPv6', () => {
  expect(
    isGeminiProxy({
      id: 'px-socks4',
      enabled: true,
      kind: 'socks5',
      address_family: 4,
      status: 'ok',
    })
  ).toBe(true)
  expect(
    isGeminiProxy({
      id: 'px-http',
      enabled: true,
      kind: 'http',
      address_family: 4,
      status: 'ok',
    })
  ).toBe(true)
  expect(
    isGeminiProxy({
      id: 'px-domain',
      enabled: true,
      kind: 'socks5',
      address_family: null,
      status: 'ok',
    })
  ).toBe(true)
  expect(
    isGeminiProxy({
      id: 'px-v6',
      enabled: true,
      kind: 'socks5',
      address_family: 6,
      status: 'ok',
    })
  ).toBe(false)
  expect(
    isGeminiProxy({
      id: 'px-local',
      enabled: true,
      kind: 'local',
      address_family: null,
      status: 'ok',
    })
  ).toBe(false)
  expect(
    isGeminiProxy({
      id: 'px-fail',
      enabled: true,
      kind: 'http',
      address_family: 4,
      status: 'fail',
    })
  ).toBe(false)
  expect(
    isGeminiProxy(
      {
        id: 'px-fail',
        enabled: true,
        kind: 'http',
        address_family: 4,
        status: 'fail',
      },
      { allowFail: true }
    )
  ).toBe(true)
  const tenantProxy = {
    id: 'px-tenant-1',
    enabled: true,
    kind: 'http',
    address_family: null,
    status: 'ok',
    owner_user_id: 'tenant-a',
  }
  expect(isGeminiProxy(tenantProxy)).toBe(false)
  expect(isGeminiProxy(tenantProxy, { ownerUserId: 'tenant-a' })).toBe(true)
  expect(isGeminiProxy(tenantProxy, { ownerUserId: 'tenant-b' })).toBe(false)
  expect(
    isGeminiProxy(
      {
        id: 'px-platform-1',
        enabled: true,
        kind: 'socks5h',
        address_family: 4,
        status: 'ok',
        owner_user_id: null,
      },
      { ownerUserId: 'tenant-a' }
    )
  ).toBe(true)
})

test('GeminiProxyPanel displays SOCKS5 / HTTP copy and allows tenant-owned proxies for tenant environments', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'proxies'], {
    proxies: [
      {
        id: 'px-tenant-bound',
        label: '租户已绑 HTTP',
        host: 'us.tenant.example',
        port: 8080,
        enabled: true,
        status: 'ok',
        kind: 'http',
        address_family: null,
        owner_user_id: 'tenant-a',
      },
      {
        id: 'px-tenant-alt',
        label: '租户备选代理',
        host: '198.51.100.44',
        port: 1080,
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
        owner_user_id: 'tenant-a',
      },
      {
        id: 'px-other-tenant',
        label: '其他租户代理',
        host: '198.51.100.55',
        port: 1080,
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
        owner_user_id: 'tenant-b',
      },
    ],
  })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiProxyPanel
        environment={{
          id: 'gemini-tenant',
          name: 'Tenant Env',
          proxy_id: 'px-tenant-bound',
          owner_user_id: 'tenant-a',
          proxy_ready: true,
          auth_method: 'oauth',
          auth_state: 'authorized',
          runtime_ready: true,
          billing_ready: false,
          kernel_version: '0.5.3',
          created_at: null,
          updated_at: null,
          models: [],
          account: null,
        }}
        active
      />
    </QueryClientProvider>
  )
  expect(html).toContain('绑定的出口代理（SOCKS5 / HTTP）')
  expect(html).not.toContain('IPv4 SOCKS5')
  expect(html).toContain('us.tenant.example:8080')
  expect(html).toContain('可用')
  expect(html).not.toContain('不可用')
  expect(html).toContain('可用代理（平台 / 租户）')
  expect(html).not.toContain('其他租户代理')
})

test('Gemini identity formatters handle platform, geo source badges, deduplicated locations, and short codes', () => {
  expect(formatGeminiPlatform('windows')).toBe('Windows')
  expect(formatGeminiPlatform(undefined)).toBe('Windows')
  expect(formatGeminiPlatform('linux')).toBe('Linux')
  expect(formatGeminiPlatform('darwin')).toBe('macOS')

  expect(classifyGeoSource('fallback_random')).toEqual({
    kind: 'fallback',
    label: '兜底',
  })
  expect(classifyGeoSource('proxy_geo')).toEqual({
    kind: 'measured',
    label: '实测',
  })
  expect(classifyGeoSource('explicit')).toEqual({
    kind: 'explicit',
    label: '指定',
  })
  expect(classifyGeoSource(null)).toBeNull()

  expect(
    formatGeminiGeoLocation({
      city: 'New York',
      region: 'New York',
      iso3166: 'US',
      country: 'United States',
    })
  ).toBe('New York · US')
  expect(
    formatGeminiGeoLocation({
      city: 'Los Angeles',
      region: 'California',
      iso3166: 'US',
    })
  ).toBe('Los Angeles, California · US')
  expect(formatGeminiGeoLocation(null)).toBe('—')

  const installId = '550e8400-e29b-41d4-a716-446655440000'
  expect(shortFingerprintValue(installId)).toBe('550e8400…0000')
  expect(shortFingerprintValue('short-id')).toBe('short-id')
  expect(shortFingerprintValue('')).toBe('—')

  const envStub = { id: 'gemini-a' } as GeminiEnvironment
  expect(unwrapGeminiEnvironment(envStub)).toBe(envStub)
  expect(unwrapGeminiEnvironment({ ok: true, environment: envStub })).toBe(
    envStub
  )
  expect(
    unwrapGeminiEnvironment({
      ok: true,
      id: 'gemini-a',
      source: 'agy_usage',
      environment: envStub,
      probe: { ok: true },
    })
  ).toBe(envStub)
  expect(
    unwrapGeminiEnvironment({
      ok: true,
      id: 'gemini-a',
      environment: null,
    })
  ).toBeNull()
  expect(
    unwrapGeminiEnvironment({
      ok: true,
      id: 'gemini-a',
      source: 'agy_usage',
      probe: { ok: true },
    })
  ).toBeNull()
  expect(unwrapGeminiEnvironment({ ok: true })).toBeNull()
})

test('Gemini config and usage API helpers match frozen backend routes and payloads', async () => {
  const storage = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
    clear: () => storage.clear(),
  })
  setSession('test-panel-token')
  const fetchSpy = vi.spyOn(globalThis, 'fetch').mockImplementation(
    async () =>
      new Response(JSON.stringify({ ok: true, telemetry_enabled: false }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
  )
  try {
    await patchGeminiConfig(false)
    expect(fetchSpy).toHaveBeenLastCalledWith(
      '/api/panel/gemini/config',
      expect.objectContaining({
        method: 'PATCH',
        body: JSON.stringify({ telemetry_enabled: false }),
      })
    )

    await probeGeminiEnvironmentUsage('gemini-1')
    expect(fetchSpy).toHaveBeenLastCalledWith(
      '/api/panel/gemini/environments/gemini-1/usage',
      expect.objectContaining({
        method: 'POST',
      })
    )
  } finally {
    fetchSpy.mockRestore()
    vi.unstubAllGlobals()
  }
})

test('OAuth concurrency can be raised from 1 and restored through account preferences', () => {
  const client = new QueryClient()
  const environment = {
    id: 'gemini-sim',
    name: 'Gemini',
    auth_method: 'oauth',
    max_concurrency: 1,
  } as GeminiEnvironment
  const api = vi.spyOn(apiModule, 'api').mockResolvedValue(environment)
  geminiHarness.hooks = { values: [], cursor: 0 }
  onTestFinished(() => {
    geminiHarness.hooks = null
    api.mockRestore()
    client.clear()
  })
  const render = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.inputs.length = 0
    geminiHarness.buttonClicks.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiBasicPrefs environment={environment} busy={false} />
      </QueryClientProvider>
    )
    return geminiHarness.inputs.find(
      (input) => input.id === 'gemini-pref-conc-gemini-sim'
    )!
  }
  for (const limit of [4, 1]) {
    geminiHarness.hooks.values = []
    expect(geminiSlot(environment).seats_max).toBe(environment.max_concurrency)
    const input = render()
    expect(input.disabled).toBe(false)
    expect(input.value).toBe(String(environment.max_concurrency))
    input.onChange!({ target: { value: String(limit) } })
    expect(render().value).toBe(String(limit))
    geminiHarness.buttonClicks.find((b) => b.label === '保存配置')!.onClick!()
    expect(api).toHaveBeenLastCalledWith(
      '/api/panel/gemini/environments/gemini-sim/prefs',
      expect.objectContaining({
        method: 'PATCH',
        body: expect.stringContaining(`"max_concurrency":${limit}`),
      })
    )
    environment.max_concurrency = limit
  }
})

test('Gemini detail omits identity/telemetry/reset/diagnostic walls while keeping core account controls', () => {
  const fullInstallId = '9f86d081-884c-4d65-9a2f-e0123456789a'
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    release_activated: true,
    environments: [
      {
        id: 'gemini-win',
        name: 'Win 实测环境',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: true,
        billing_ready: true,
        kernel_version: '0.5.5',
        created_at: '2026-12-01T00:00:00Z',
        updated_at: '2026-12-02T00:00:00Z',
        models_discovered: true,
        models: ['gemini-2.5-pro'],
        telemetry_enabled: true,
        effective_telemetry_enabled: true,
        computer_profile: {
          platform: 'windows',
          fingerprint_rev: 2,
          egress: {
            bound_ip: '198.51.100.77',
            request_ip_address: '198.51.100.77',
            geo: {
              country: 'United States',
              iso3166: 'US',
              region: 'California',
              city: 'Los Angeles',
              timezone: 'America/Los_Angeles',
              source: 'proxy_geo',
            },
          },
          device: {
            hostname: 'DESKTOP-7K2M9QA',
            mac_address: '00:1B:44:11:3A:B7',
            hardware_identifier: 'hw-abc1234567890xyz',
            device_fingerprint: 'fp-9876543210abcdef1234',
            installation_id: fullInstallId,
            source_profile: 'dell-optiplex-win11',
          },
        },
        account: {
          state: 'ok',
          checked_at: '2026-12-02T00:00:00Z',
          email: 'win@example.test',
          project_id: 'proj-win',
          region: 'US',
          plan: 'Google AI Pro',
          expires_at: null,
          quotas: [],
          credits: [],
        },
      },
    ],
  })
  client.setQueryData(['panel', 'proxies'], {
    proxies: [
      {
        id: 'px-one',
        label: '允许的平台代理',
        host: '45.67.89.10',
        port: 1080,
        enabled: true,
        status: 'ok',
        kind: 'socks5',
        address_family: 4,
      },
    ],
  })

  const detailHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-win' />
    </QueryClientProvider>
  )
  expect(detailHtml).toContain('win@example.test')
  expect(detailHtml).toContain('45.67.89.10:1080')
  expect(detailHtml).toContain('gemini-2.5-pro')
  expect(detailHtml).toContain('探测额度 (agy /usage)')
  expect(detailHtml).toContain('基础与调度配置')
  expect(detailHtml).toContain('Win 实测环境')

  expect(detailHtml).not.toContain('设备指纹与 Clearcut 遥测')
  expect(detailHtml).not.toContain('单账号 Clearcut 遥测')
  expect(detailHtml).not.toContain('遥测生效')
  expect(detailHtml).not.toContain('DESKTOP-7K2M9QA')
  expect(detailHtml).not.toContain('9f86d081…789a')
  expect(detailHtml).not.toContain('重置硬件指纹')
  expect(detailHtml).not.toContain('重置指纹')
  expect(detailHtml).not.toContain('重置环境')
  expect(detailHtml).not.toContain('公共 API 端到端验证')
  expect(detailHtml).not.toContain('逐回合结算数据')
  expect(detailHtml).not.toContain('环境 ID')
  expect(detailHtml).not.toContain('创建 / 更新')
  expect(detailHtml).not.toContain('状态含义')
  expect(detailHtml).not.toContain('0.5.5')
})

test('Gemini import helpers generate default names, parse proxy hints, import/dedupe proxies, and retry OAuth idempotently', async () => {
  expect(defaultGeminiEnvName(null, 'custom@example.com')).toBe(
    'custom@example.com'
  )
  const auto = defaultGeminiEnvName({
    id: 'px-1',
    label: '美国节点',
    host: '1.2.3.4',
    port: 1080,
  })
  expect(auto.startsWith('gemini-美国节点-')).toBe(true)
  expect(auto.length).toBeLessThanOrEqual(80)

  expect(parseGeminiProxyHint('socks5://u:p@1.2.3.4:1080')).toEqual({
    host: '1.2.3.4',
    port: '1080',
  })
  expect(parseGeminiProxyHint('http://proxy.example:8080')).toEqual({
    host: 'proxy.example',
    port: '8080',
  })
  expect(parseGeminiProxyHint('198.51.100.2:1080:user:pass')).toEqual({
    host: '198.51.100.2',
    port: '1080',
  })

  const storage = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
    clear: () => storage.clear(),
  })
  setSession('tok-admin')

  const calls: Array<{ url: string; method: string; body?: unknown }> = []
  const proxy1 = {
    id: 'px-new',
    host: '203.0.113.10',
    port: 1080,
    enabled: true,
    kind: 'socks5',
    address_family: 4,
    status: 'unknown',
  }
  const proxy2 = {
    id: 'px-alt',
    host: '203.0.113.20',
    port: 1080,
    enabled: true,
    kind: 'http',
    address_family: 4,
    status: 'ok',
  }
  let duplicateMode = false

  const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
    const method = init?.method || 'GET'
    const parsedBody = init?.body ? JSON.parse(String(init.body)) : undefined
    calls.push({ url, method, body: parsedBody })

    if (url === '/api/panel/proxies/import' && method === 'POST') {
      return new Response(
        JSON.stringify({
          ok: true,
          data: duplicateMode
            ? {
                added: 0,
                skipped: 1,
                items: [],
                skip_details: [
                  { line: '203.0.113.10:1080', reason: 'duplicate' },
                ],
              }
            : { added: 1, skipped: 0, items: [proxy1], skip_details: [] },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    }
    if (url === '/api/panel/proxies' && method === 'GET') {
      return new Response(
        JSON.stringify({ ok: true, data: { proxies: [proxy1, proxy2] } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    }
    if (url === '/api/panel/gemini/environments' && method === 'POST') {
      return new Response(
        JSON.stringify({
          ok: true,
          data: {
            id: 'gemini-created-1',
            name: parsedBody.name,
            proxy_id: parsedBody.proxy_id,
            auth_method: 'oauth',
            auth_state: 'unverified',
            runtime_ready: false,
            billing_ready: false,
            kernel_version: '0.6.0',
            created_at: null,
            updated_at: null,
            models: [],
            account: null,
          },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    }
    if (
      url === '/api/panel/gemini/environments/gemini-created-1/proxy' &&
      method === 'PUT'
    ) {
      return new Response(
        JSON.stringify({
          ok: true,
          data: {
            id: 'gemini-created-1',
            name: 'rebound',
            proxy_id: parsedBody.proxy_id,
            auth_method: 'oauth',
            auth_state: 'unverified',
            runtime_ready: false,
            billing_ready: false,
            kernel_version: '0.6.0',
            created_at: null,
            updated_at: null,
            models: [],
            account: null,
          },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    }
    return new Response(
      JSON.stringify({ ok: false, error: { message: 'unexpected' } }),
      {
        status: 500,
      }
    )
  })
  vi.stubGlobal('fetch', fetchMock)

  try {
    const client = new QueryClient()
    client.setQueryData(['panel', 'gemini-environments'], {
      available: true,
      payload_state: 'installed',
      environments: [],
    })

    const fresh = await importGeminiProxyText({
      client,
      text: '203.0.113.10:1080:user:pass',
    })
    expect(fresh.reused).toBe(false)
    expect(fresh.proxy.id).toBe('px-new')
    expect(calls[0]).toEqual({
      url: '/api/panel/proxies/import',
      method: 'POST',
      body: { text: '203.0.113.10:1080:user:pass' },
    })

    duplicateMode = true
    const dup = await importGeminiProxyText({
      client,
      text: '203.0.113.10:1080:user:pass',
      seats: geminiSeats(1, []),
    })
    expect(dup.reused).toBe(true)
    expect(dup.proxy.id).toBe('px-new')

    await expect(
      importGeminiProxyText({
        client,
        text: '203.0.113.10:1080:user:pass',
        seats: geminiSeats(1, [{ id: 'gemini-existing', proxy_id: 'px-new' }]),
      })
    ).rejects.toThrow('Gemini 环境名额已满')

    let draft: { id: string; proxyId: string } | null = null
    const first = await ensureGeminiOAuthImport({
      client,
      proxy: proxy1,
      draft,
      onDraft: (next) => {
        draft = next
      },
    })
    expect(first).toEqual({
      environmentId: 'gemini-created-1',
      proxyId: 'px-new',
    })
    expect(draft).toEqual({ id: 'gemini-created-1', proxyId: 'px-new' })
    expect(
      calls.some((c) => c.url.endsWith('/authorization')),
      'the OAuth import must not call the removed authorization endpoint'
    ).toBe(false)

    const createCall = calls.find(
      (c) => c.url === '/api/panel/gemini/environments' && c.method === 'POST'
    )
    expect(createCall?.body).toMatchObject({
      proxy_id: 'px-new',
      auth_method: 'oauth',
      telemetry_enabled: null,
    })
    expect(
      typeof (createCall?.body as { name?: string })?.name === 'string' &&
        (createCall?.body as { name: string }).name.length > 0
    ).toBe(true)

    await ensureGeminiOAuthImport({
      client,
      proxy: proxy1,
      draft,
      onDraft: (next) => {
        draft = next
      },
    })
    expect(
      calls.filter(
        (c) =>
          (c.url === '/api/panel/gemini/environments' && c.method === 'POST') ||
          c.method === 'PUT'
      )
    ).toHaveLength(1)

    const retry = await ensureGeminiOAuthImport({
      client,
      proxy: proxy2,
      draft,
      onDraft: (next) => {
        draft = next
      },
    })
    expect(retry.environmentId).toBe('gemini-created-1')
    expect(retry.proxyId).toBe('px-alt')
    expect(
      calls.filter(
        (c) => c.url === '/api/panel/gemini/environments' && c.method === 'POST'
      )
    ).toHaveLength(1)
    expect(
      calls.filter(
        (c) =>
          c.url === '/api/panel/gemini/environments/gemini-created-1/proxy' &&
          c.method === 'PUT'
      )
    ).toHaveLength(1)
  } finally {
    vi.unstubAllGlobals()
  }
})

test('EnvironmentData defensively folds Google tiered models and accepts model_efforts while preserving ag- third-party models', () => {
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  client.setQueryData(['panel', 'gemini', 'config'], {
    ok: true,
    telemetry_enabled: false,
    default_platform: 'windows',
  })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    release_activated: true,
    environments: [
      {
        id: 'gemini-folded',
        name: '抽象模型环境',
        proxy_id: 'px-one',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: true,
        billing_ready: true,
        kernel_version: '0.5.6',
        models_discovered: true,
        models: [
          'gemini-4-neon-low',
          'gemini-4-neon-high',
          'gemini-3-flash-low',
          'gemini-3-flash-high',
          'claude-sonnet-4-6-high',
        ],
        model_efforts: {
          'gemini-4-neon': {
            supported_efforts: ['low', 'medium', 'high'],
            default_effort: 'low',
          },
          'gemini-3-flash': {
            supported_efforts: ['minimal', 'low', 'medium', 'high'],
            default_effort: 'low',
          },
        },
        account: {
          state: 'ok',
          checked_at: '2026-12-01T00:00:00Z',
          email: 'folded@example.test',
          project_id: 'proj-1',
          region: null,
          plan: 'Google AI Ultra',
          expires_at: null,
          model_catalog: [
            {
              id: 'claude-sonnet-4-6-high',
              provider: 'anthropic',
              quota_group: '3p',
            },
          ],
          quotas: [],
          credits: [],
        },
      },
    ],
  })

  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-folded' />
    </QueryClientProvider>
  )
  expect(html).toContain('Google Gemini（2）：')
  expect(html).toContain('gemini-4-neon、gemini-3-flash')
  expect(html).not.toContain('gemini-4-neon-high')
  expect(html).not.toContain('gemini-3-flash-high')
  expect(html).toContain('anti-claude-sonnet-4-6')
  expect(html).not.toContain('anti-claude-sonnet-4-6-high')

  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    release_activated: true,
    environments: [
      {
        id: 'gemini-folded-quota',
        name: 'Folded Quota',
        proxy_id: 'proxy-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: true,
        billing_ready: true,
        kernel_version: '0.6.1',
        created_at: '2026-12-01T00:00:00Z',
        updated_at: '2026-12-01T00:00:00Z',
        models_discovered: true,
        models: [
          'gemini-4-neon-high',
          'gemini-4-neon-low',
          'gemini-3-flash',
          'claude-sonnet-4-6-high',
        ],
        account: {
          state: 'ok',
          checked_at: '2026-12-01T00:00:00Z',
          email: 'folded-quota@example.test',
          project_id: 'proj-1',
          region: null,
          plan: 'Google AI Ultra',
          expires_at: null,
          model_catalog: [
            {
              id: 'claude-sonnet-4-6-high',
              provider: 'anthropic',
              quota_group: '3p',
            },
          ],
          quotas: [
            {
              model: 'gemini-4-neon-high',
              remaining_fraction: 0,
              reset_at: '2030-01-01T05:00:00Z',
            },
            {
              model: 'gemini-3-flash',
              remaining_fraction: 0.8,
              reset_at: '2030-01-01T05:00:00Z',
            },
          ],
          credits: [],
        },
        quota_status: {
          state: 'partial',
          snapshot_state: 'fresh',
          checked_at: '2026-12-01T00:00:00Z',
          exhausted_models: ['gemini-4-neon'],
          reset_at: '2030-01-01T05:00:00Z',
        },
      },
    ],
  })
  const quotaHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-folded-quota' />
    </QueryClientProvider>
  )
  expect(quotaHtml).toContain('按模型查看（可用 2/3）')
  expect(quotaHtml).toContain('Google Gemini（1/2）：')
  expect(quotaHtml).toContain('gemini-4-neon（已耗尽）')
  expect(quotaHtml).toContain('已耗尽')
  expect(quotaHtml).toContain('同级权重（1–100）')
  expect(quotaHtml).not.toContain('gemini-4-neon-high')
})

test('VM Gemini detail renders raw JSON download + RT reauth panel and calls exact backend contracts', async () => {
  const oauthHtml = showGemini(true, 'vm', 'oauth', {}, 'admin')
  expect(oauthHtml).toContain('下载原始 JSON')
  const apiKeyHtml = showGemini(true, 'vm', 'api_key', {}, 'admin')
  expect(apiKeyHtml).not.toContain('下载原始 JSON')

  const reauthHtml = renderToStaticMarkup(
    <GeminiReauthPanel
      environmentId='gemini-one'
      oauthAvailable
      proxyReady
      busy={false}
      submittingRt={false}
      onLoggedIn={() => {}}
      onSubmitRt={() => {}}
    />
  )
  expect(reauthHtml).toContain('RT / JSON 登录')
  expect(reauthHtml).toContain('agy CLI 终端授权')
  expect(reauthHtml).toContain('选择 JSON 文件')
  expect(reauthHtml).toContain('使用 RT 重新授权')

  const reauthOauthHtml = renderToStaticMarkup(
    <GeminiReauthPanel
      environmentId='gemini-two'
      oauthAvailable
      proxyReady
      busy={false}
      submittingRt={false}
      defaultMode='oauth'
      onLoggedIn={() => {}}
      onSubmitRt={() => {}}
    />
  )
  expect(reauthOauthHtml).toContain('data-gemini-cli-login=""')
  expect(reauthOauthHtml).toContain('gemini-code-gemini-two')

  expect(buildGeminiCredentialFilename('g-01', 'gemini-abc')).toBe(
    'gemini-g-01-credential.json'
  )
  expect(buildGeminiCredentialFilename(null, 'gemini-abc')).toBe(
    'gemini-abc-credential.json'
  )

  const storage = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
    clear: () => storage.clear(),
  })
  setSession('tok-admin')
  const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
    return new Response(
      JSON.stringify({
        ok: true,
        data: {
          id: 'gemini-one',
          slot_code: 'g-01',
          auth_method: 'oauth',
          format: 'antigravity_oauth_token',
          has_refresh_token: true,
          credential: { token: { refresh_token: '1//06TestToken' } },
          url,
          method: init?.method,
        },
      }),
      { status: 200, headers: { 'Content-Type': 'application/json' } }
    )
  })
  vi.stubGlobal('fetch', fetchMock)
  try {
    await fetchGeminiCredentialJson('gemini-one')
    await reauthorizeGeminiWithRt('gemini-one', {
      refresh_token: '1//06TestToken',
    })
    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(String(fetchMock.mock.calls[0]?.[0])).toBe(
      '/api/panel/gemini/environments/gemini-one/credential-json'
    )
    expect(fetchMock.mock.calls[0]?.[1]?.cache).toBe('no-store')
    expect(String(fetchMock.mock.calls[1]?.[0])).toBe(
      '/api/panel/gemini/environments/gemini-one/authorization'
    )
    expect(fetchMock.mock.calls[1]?.[1]?.method).toBe('PUT')
    expect(JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body))).toEqual({
      mode: 'refresh_token',
      oauth_account: { refresh_token: '1//06TestToken' },
    })
  } finally {
    vi.unstubAllGlobals()
  }
})

test('GeminiEnvironments delete action uses ConfirmDialog with ID gate, cancel, target reset, and isLoading lock', () => {
  const apiSpy = vi
    .spyOn(apiModule, 'api')
    .mockResolvedValue({ ok: true } as never)
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  const makeEnv = (id: string, name: string) => ({
    id,
    name,
    proxy_id: 'px-one',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.3.0-rc.1',
    models: [],
    account: {
      email: `${id}@example.test`,
      state: 'ok',
      quotas: [],
      credits: [],
    },
  })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    release_activated: true,
    environments: [
      makeEnv('gemini-one', '宿主环境'),
      makeEnv('gemini-two', '宿主环境二'),
    ],
  })
  geminiHarness.hooks = { values: [], cursor: 0 }

  const renderVmView = (envId = 'gemini-one') => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.confirmDialogs.length = 0
    geminiHarness.buttonClicks.length = 0
    geminiHarness.inputs.length = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiEnvironments environmentId={envId} />
      </QueryClientProvider>
    )
  }

  const enterEvent = () => ({
    key: 'Enter',
    preventDefault: vi.fn(),
    nativeEvent: { isComposing: false },
    keyCode: 13,
  })

  try {
    renderVmView()
    const deleteBtn = geminiHarness.buttonClicks.find((b) => b.label === '删除')
    expect(deleteBtn).toBeDefined()
    deleteBtn?.onClick?.()
    expect(apiSpy).not.toHaveBeenCalled()

    const openHtml = renderVmView()
    const dialog =
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
    expect(dialog?.open).toBe(true)
    expect(dialog?.title).toBe('删除 Gemini 环境 宿主环境')
    expect(dialog?.disabled).toBe(true)
    expect(openHtml).toContain('取消')
    expect(openHtml).toContain('输入环境 ID')
    expect(
      openHtml.split('data-slot="alert-dialog-content"')[1] || ''
    ).toContain('>删除环境<')
    dialog?.handleConfirm?.()
    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onKeyDown?.(enterEvent())
    expect(apiSpy).not.toHaveBeenCalled()

    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onChange?.({ target: { value: 'wrong-env' } })
    renderVmView()
    const wrongDialog =
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
    expect(wrongDialog?.disabled).toBe(true)
    wrongDialog?.handleConfirm?.()
    expect(apiSpy).not.toHaveBeenCalled()

    wrongDialog?.onOpenChange(false)
    renderVmView()
    expect(
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
        ?.open
    ).toBe(false)
    expect(apiSpy).not.toHaveBeenCalled()

    renderVmView('gemini-two')
    geminiHarness.buttonClicks.find((b) => b.label === '删除')?.onClick?.()
    renderVmView('gemini-two')
    expect(
      geminiHarness.inputs.find((i) => i.ariaLabel === '确认 ID')?.value
    ).toBe('')

    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onChange?.({ target: { value: ' gemini-two ' } })
    renderVmView('gemini-two')
    const matchedDialog =
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
    expect(matchedDialog?.disabled).toBe(false)
    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onKeyDown?.(enterEvent())
    expect(apiSpy).toHaveBeenCalledWith(
      '/api/panel/gemini/environments/gemini-two',
      { method: 'DELETE' }
    )

    geminiHarness.deletePending = 'gemini-two'
    apiSpy.mockClear()
    const pendingHtml = renderVmView('gemini-two')
    const pendingDialog =
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
    expect(pendingDialog?.isLoading).toBe(true)
    const dialogBtns =
      (pendingHtml.split('data-slot="alert-dialog-content"')[1] || '').match(
        /<button\b[^>]*>[\s\S]*?<\/button>/g
      ) || []
    expect(dialogBtns.find((b) => b.includes('>删除环境<'))).toContain(
      'disabled=""'
    )
    pendingDialog?.handleConfirm?.()
    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onKeyDown?.(enterEvent())
    expect(apiSpy).not.toHaveBeenCalled()
  } finally {
    geminiHarness.hooks = null
    geminiHarness.deletePending = null
    apiSpy.mockRestore()
    client.clear()
  }
})

test('unifies geminiProxyOptions onto panel/proxies cache key and avoids 1.5s polling for running inference on >50 accounts', () => {
  expect(geminiProxyOptions.queryKey).toEqual(proxiesQueryOptions().queryKey)

  const makeEnvs = (
    count: number,
    overrides?: Partial<GeminiEnvironment>
  ): GeminiEnvironment[] =>
    Array.from({ length: count }, (_, idx) => ({
      id: `gem-${idx + 1}`,
      name: `Gem ${idx + 1}`,
      proxy_id: `px-${idx + 1}`,
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.6.14',
      created_at: null,
      updated_at: null,
      models: ['gemini-3.1-pro'],
      account: null,
      ...(idx === 0 ? overrides : {}),
    }))

  expect(
    geminiInventoryRefetchInterval('success', {
      available: true,
      environments: makeEnvs(60, {
        last_inference: {
          state: 'running',
          model: 'gemini-3.1-pro',
          started_at: '2026-12-19T00:00:00Z',
          finished_at: null,
          error_code: null,
        },
      }),
    })
  ).toBe(GEMINI_NORMAL_POLL_MS)

  expect(
    geminiInventoryRefetchInterval('success', {
      available: true,
      environments: makeEnvs(10, {
        last_inference: {
          state: 'running',
          model: 'gemini-3.1-pro',
          started_at: '2026-12-19T00:00:00Z',
          finished_at: null,
          error_code: null,
        },
      }),
    })
  ).toBe(GEMINI_NORMAL_POLL_MS)

  expect(
    geminiInventoryRefetchInterval('success', {
      available: true,
      environments: makeEnvs(60, { auth_state: 'authorizing' }),
    })
  ).toBe(GEMINI_AUTH_POLL_MS)

  expect(
    geminiInventoryRefetchInterval('success', {
      available: false,
      environments: [],
    })
  ).toBe(false)
  expect(
    geminiInventoryRefetchInterval('success', {
      available: false,
      host_error: 'gemini_host_timeout',
      environments: [],
    })
  ).toBe(GEMINI_NORMAL_POLL_MS)
})

test('Claude starts with the current account and proxy, keeping manual settings separate', async () => {
  const { AccountImportFlow } = await import('./account-import-flow')
  const client = new QueryClient()
  client.setQueryData(['panel', 'proxies'], { proxies: [] })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <AccountImportFlow mode='claude' />
    </QueryClientProvider>
  )
  expect(html).toContain('Claude 导入进度')
  expect(html).toContain('代理和规格')
  expect(html).toContain('粘贴添加代理')
  expect(html).toContain('生成 Claude 授权链接')
  expect(html).not.toContain('手动输入配置')
  client.clear()
})

test('import guards only the active login and releases expired or failed attempts', async () => {
  const { AccountImportFlow } = await import('./account-import-flow')
  const { INITIAL_ACCOUNT_IMPORT_FORM } = await import('./account-import-model')
  const client = new QueryClient()
  const pending = vi.spyOn(loginGuard, 'usePendingLogin')
  const render = (values: unknown[], node: ReactNode) => {
    pending.mockClear()
    geminiHarness.hooks = { values, cursor: 0 }
    renderToStaticMarkup(
      <QueryClientProvider client={client}>{node}</QueryClientProvider>
    )
    expect(pending).toHaveBeenCalledTimes(1)
    return pending.mock.calls[0][0]
  }
  try {
    const gemini = (
      <GeminiLogin environmentId='gemini-one' oauthAvailable proxyReady />
    )
    const connected = ['', '', null, null, true]
    expect(render(connected.slice(), gemini)).toBe(true)
    expect(render(['https://example.test/login'], gemini)).toBe(true)
    expect(render([...connected, false, false, false, true], gemini)).toBe(
      false
    )
    expect(
      render([...connected, false, false, false, false, 'failed'], gemini)
    ).toBe(false)
    expect(render([...connected, false, true], gemini)).toBe(false)
    const claude = <AccountImportFlow mode='claude' />
    const session: AccountImportAuthUrlResponse = {
      auth_url: 'https://example.test/login',
      platform: 'anthropic',
      draft_scope_id: 'draft-example',
      session_id: 'example',
      expires_at: Date.now() + 60000,
    }
    const form = INITIAL_ACCOUNT_IMPORT_FORM
    expect(render([form], claude)).toBe(false)
    expect(render([form, session], claude)).toBe(true)
    expect(
      render(
        [form, session],
        <AccountImportFlow mode='claude' active={false} />
      )
    ).toBe(false)
    const expired = { ...session, expires_at: Date.now() - 1 }
    expect(render([form, expired], claude)).toBe(false)
    const draft = { profile: {}, expires_at: Date.now() + 60000 }
    expect(render([{ ...form, draft }, expired], claude)).toBe(true)
    expect(
      render([{ ...form, draft: { ...draft, expires_at: 1 } }, session], claude)
    ).toBe(false)
  } finally {
    pending.mockRestore()
    geminiHarness.hooks = null
    client.clear()
  }
})

test('ImportPage keeps the member entry limited to package and onboard for admin links', async () => {
  const { ImportPage } = await import('./index')
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'user' })
  try {
    for (const tab of [
      undefined,
      'claude',
      'manual',
      'account',
      'codex',
      'siwc',
      'gemini',
    ]) {
      routerSearch.tab = tab
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ImportPage />
        </QueryClientProvider>
      )
      expect(html).toContain('按步骤建槽')
      expect(html).toContain('导入 JSON 包')
      expect(html).not.toMatch(
        /手动配置|Claude 导入进度|ChatGPT 登录|Gemini 宿主环境|高级参数/
      )
    }
  } finally {
    client.clear()
    routerSearch.tab = undefined
  }
})

test('ImportPage on /import?tab=gemini does not fetch /api/panel/dashboard or mount OnboardFlow', async () => {
  const { ImportPage } = await import('./index')
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const dashboardQueries = () =>
    geminiHarness.queries.filter(
      (q) =>
        Array.isArray(q.queryKey) &&
        q.queryKey[0] === 'panel' &&
        q.queryKey[1] === 'dashboard'
    )
  try {
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'dashboard'], { vms: [] })
    for (const tab of ['gemini', 'onboard', undefined]) {
      routerSearch.tab = tab
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ImportPage />
        </QueryClientProvider>
      )
    }
    await vi.dynamicImportSettled()

    geminiHarness.queries = []
    routerSearch.tab = 'gemini'
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'gemini-environments'], {
      available: true,
      payload_state: 'installed',
      environments: [],
    })
    client.setQueryData(['panel', 'proxies'], { proxies: [] })
    const geminiHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ImportPage />
      </QueryClientProvider>
    )
    expect(geminiHtml).toContain('Gemini 宿主环境')
    expect(geminiHtml).not.toContain('将要创建')
    expect(dashboardQueries()).toHaveLength(1)
    expect(dashboardQueries()[0]?.enabled).toBe(false)

    geminiHarness.queries = []
    const coldClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    renderToStaticMarkup(
      <QueryClientProvider client={coldClient}>
        <ImportPage />
      </QueryClientProvider>
    )
    expect(dashboardQueries()).toHaveLength(1)
    expect(dashboardQueries()[0]?.enabled).toBe(false)

    geminiHarness.queries = []
    routerSearch.tab = undefined
    const defaultHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ImportPage />
      </QueryClientProvider>
    )
    for (const label of [
      'Claude',
      'Codex',
      'Gemini',
      '更多方式',
      '按步骤建槽',
      '手动配置',
      '高级参数',
      '导入 JSON 包',
    ])
      expect(defaultHtml).toContain(label)
    expect(defaultHtml).not.toContain('ChatGPT 批量 (SIWC)')
    expect(defaultHtml).not.toContain('账号来源与目标')
    expect(dashboardQueries()[0]?.enabled).toBe(false)

    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.queries = []
    routerSearch.tab = 'onboard'
    client.setQueryData(['panel', 'dashboard'], { vms: [] })
    const renderSticky = () => {
      geminiHarness.hooks!.cursor = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ImportPage />
        </QueryClientProvider>
      )
    }
    const firstOnboardHtml = renderSticky()
    expect(dashboardQueries().length).toBeGreaterThanOrEqual(1)
    expect(dashboardQueries()[0]?.enabled).toBe(true)
    expect(firstOnboardHtml).toContain('将要创建')
    geminiHarness.hooks.values[0] = { spec: undefined }
    routerSearch.tab = 'gemini'
    geminiHarness.queries = []
    const switchedToGeminiHtml = renderSticky()
    expect(switchedToGeminiHtml).toContain('Gemini 宿主环境')
    expect(switchedToGeminiHtml).toContain('将要创建')
    expect(switchedToGeminiHtml).toMatch(/<div hidden="">.*将要创建/s)
    expect(dashboardQueries()[0]?.enabled).toBe(true)
  } finally {
    geminiHarness.hooks = null
    routerSearch.tab = undefined
    geminiHarness.queries = []
    client.clear()
  }
})

test('importGeminiProxyText handles cached panel/proxies payload with undefined proxies field', async () => {
  const client = new QueryClient()
  client.setQueryData(proxiesQueryOptions().queryKey, { error: 'stale' })
  const newProxy = {
    id: 'px-new-safe',
    label: 'New',
    host: '203.0.113.10',
    port: 1080,
    enabled: true,
    kind: 'socks5',
    address_family: 4,
    status: 'ok',
  }
  const apiSpy = vi.spyOn(apiModule, 'api').mockImplementation((path) => {
    if (path === '/api/panel/proxies/import') {
      return Promise.resolve({ added: 1, items: [newProxy] }) as never
    }
    return Promise.reject(new Error('pool refresh unavailable')) as never
  })
  try {
    const result = await importGeminiProxyText({
      client,
      text: 'socks5://203.0.113.10:1080',
    })
    expect(result.proxy.id).toBe('px-new-safe')
    expect(
      client.getQueryData<{ proxies?: Array<{ id: string }> }>(
        geminiProxyOptions.queryKey
      )?.proxies
    ).toEqual([newProxy])
  } finally {
    apiSpy.mockRestore()
    client.clear()
  }
})

test('Gemini environment dialog exposes regular reauth and bridges from unconfigured Google AI Plan card', () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    release_activated: true,
    environments: [
      {
        id: 'gemini-reauth-1',
        name: 'tom@yibisuo.com',
        proxy_id: 'px-one',
        proxy_ready: true,
        auth_state: 'reauth_required',
        auth_method: 'oauth',
        runtime_ready: false,
        billing_ready: false,
        kernel_version: '0.6.1',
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
      },
    ],
  })
  client.setQueryData(GOOGLE_AI_PLAN_STATUS_KEY, {
    ok: true,
    runtime: 'rust',
    config: {
      enabled: false,
      default_transport: 'craggemini',
      base_url: 'https://generativelanguage.googleapis.com/v1beta',
      oauth_client_id: '',
      oauth_client_secret: '',
      oauth_client_configured: false,
      using_default_oauth_client: false,
      has_custom_oauth_secret: false,
      user_agent: 'pi/0.68.0',
      custom_headers: {},
      system_prompt_mode: 'passthrough',
      system_prompt_text: '',
      header_timeout_ms: 180_000,
      stream_idle_timeout_ms: 180_000,
      oauth_timeout_ms: 600_000,
    },
    ready_account_count: 0,
    accounts: {
      'gemini-reauth-1': {
        credential: {
          bound: false,
          ready: false,
          reauth_required: false,
          has_dpop_key: false,
        },
        transport_mode: 'craggemini',
        effective_transport: 'craggemini',
        standalone: false,
      },
    },
    standalone_environments: [],
  })

  const directHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiEnvironments environmentId='gemini-reauth-1' initialReauthOpen />
    </QueryClientProvider>
  )
  expect(directHtml).toContain('data-gemini-reauth-panel=""')
  expect(directHtml).toContain('data-gemini-cli-login=""')
  expect(directHtml).toContain('RT / JSON 登录')
  expect(directHtml).toContain('agy CLI 终端授权')
  expect(directHtml).not.toContain('>Google 授权<')

  geminiHarness.hooks = { values: [], cursor: 0 }
  const renderDetail = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.buttonClicks.length = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiEnvironments environmentId='gemini-reauth-1' />
      </QueryClientProvider>
    )
  }
  try {
    const initialHtml = renderDetail()
    expect(initialHtml).not.toContain('data-gemini-reauth-panel=""')
    const reauthButtons = geminiHarness.buttonClicks.filter(
      (b) => b.label === '重新授权'
    )
    expect(reauthButtons).toHaveLength(1)
    expect(initialHtml).toContain('data-google-ai-plan-oauth-unconfigured=""')
    expect(initialHtml).toContain(
      'Google AI Plan OAuth 未配置（仅用于独立 Google AI Plan 模式，不影响常规 Antigravity / craggemini 授权）'
    )
    const goRegularBtn = geminiHarness.buttonClicks.find(
      (b) => b.label === '前往常规重新授权'
    )
    expect(goRegularBtn).toBeDefined()
    goRegularBtn?.onClick?.()

    const afterRegularHtml = renderDetail()
    expect(afterRegularHtml).toContain('data-gemini-reauth-panel=""')
    expect(afterRegularHtml).toContain('RT / JSON 登录')
    expect(afterRegularHtml).toContain('agy CLI 终端授权')
  } finally {
    geminiHarness.hooks = null
  }

  geminiHarness.hooks = { values: [], cursor: 0 }
  try {
    renderDetail()
    const headerReauth = geminiHarness.buttonClicks.find(
      (b) => b.label === '重新授权'
    )
    expect(headerReauth).toBeDefined()
    headerReauth?.onClick?.()
    const reopenedHtml = renderDetail()
    expect(reopenedHtml).toContain('data-gemini-reauth-panel=""')
    expect(reopenedHtml).toContain('RT / JSON 登录')
    expect(reopenedHtml).toContain('agy CLI 终端授权')
  } finally {
    geminiHarness.hooks = null
    client.clear()
  }
})
