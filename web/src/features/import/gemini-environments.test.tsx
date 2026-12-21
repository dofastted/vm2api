import { Children, isValidElement, type ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { Route as GeminiRoute } from '@/routes/_authenticated/vm/gemini/$id/route'
import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { expect, onTestFinished, test, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { ApiError } from '@/lib/api'
import { setSession } from '@/lib/session'
import { SupplierTagDialog } from '@/features/afo/supplier-tag-dialog'
import { GeminiRedeemDialog } from '@/features/billing/gemini-redeem-dialog'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import {
  GOOGLE_AI_PLAN_STATUS_KEY,
  GoogleAiPlanAccountCard,
} from '@/features/settings/google-ai-plan-section'
import { patchGeminiConfig } from '@/features/settings/queries'
import { GeminiDetail } from '@/features/vm/gemini-detail-page'
import { geminiSlot } from '@/features/vm/gemini-slot'
import {
  reauthorizeGeminiWithRt,
  useGeminiWrites,
} from '@/features/vm/use-gemini-writes'
import { EnvironmentData, GeminiBasicPrefs } from './gemini-account-panels'
import {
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
  resolveEffectiveTelemetry,
  resolveTelemetryOverride,
  shortFingerprintValue,
} from './gemini-identity-section'
import {
  buildGeminiCredentialFilename,
  defaultGeminiEnvName,
  ensureGeminiOAuthImport,
  fetchGeminiCredentialJson,
  GEMINI_AUTH_POLL_MS,
  GEMINI_LARGE_POOL_POLL_MS,
  GEMINI_NORMAL_POLL_MS,
  GeminiWriteContext,
  type BeginGeminiWrite,
  geminiInventoryRefetchInterval,
  geminiProxyAddress,
  geminiProxyOptionLabel,
  geminiProxyOptions,
  geminiSeats,
  importGeminiProxyText,
  isGeminiProxy,
  parseGeminiProxyHint,
  patchGeminiEnvironmentTelemetry,
  probeGeminiEnvironmentUsage,
  resetGeminiEnvironmentFingerprint,
  unwrapGeminiEnvironment,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'
import { useGeminiTestChat } from './use-gemini-test-chat'

const geminiHarness = vi.hoisted(() => ({
  renderDialogs: false,
  keepReauth: false,
  terminal: vi.fn(),
  mountTestChat: false,
  submitForm: undefined as
    undefined | ((event: { preventDefault: () => void }) => void),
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
    onClick?: (event?: { currentTarget: HTMLElement }) => void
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

vi.mock('@/components/ws-terminal-lazy', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/ws-terminal-lazy')>()
  return {
    ...actual,
    WsTerminal: (props: React.ComponentProps<typeof actual.WsTerminal>) => {
      if (!geminiHarness.keepReauth) return <actual.WsTerminal {...props} />
      geminiHarness.terminal(props)
      return null
    },
  }
})

// SSR 没有保活容器，授权成功回归用例还需检查关窗后仍挂载的隐藏会话。
vi.mock('@/features/vm/vm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/features/vm/vm-dialog')>()
  return {
    ...actual,
    VmDialog: (props: React.ComponentProps<typeof actual.VmDialog>) => {
      if (geminiHarness.renderDialogs && props.keepAlive) {
        if (
          !props.open &&
          !(geminiHarness.keepReauth && props.title === '重新授权')
        )
          return null
        // 新挂载的会话不能继承顺序模拟器中后续兄弟节点的 useState。
        const hooks = geminiHarness.hooks
        if (hooks) hooks.values.length = hooks.cursor
        return <actual.VmDialog {...props} keepAlive={false} />
      }
      return <actual.VmDialog {...props} />
    },
  }
})

// SSR 没有页脚 Portal 容器，将打开的弹窗操作直接挂在正文中。
vi.mock('@/features/vm/vm-dialog-actions', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/features/vm/vm-dialog-actions')>()
  return {
    ...actual,
    VmDialogActions: (
      props: React.ComponentProps<typeof actual.VmDialogActions>
    ) =>
      geminiHarness.renderDialogs ? (
        props.children
      ) : (
        <actual.VmDialogActions {...props} />
      ),
  }
})

vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  return {
    ...actual,
    DialogContent: (
      props: React.ComponentProps<typeof actual.DialogContent>
    ) => {
      if (!geminiHarness.renderDialogs)
        return <actual.DialogContent {...props} />
      function captureForm(child: ReactNode) {
        if (
          isValidElement<{
            children?: ReactNode
            onSubmit?: typeof geminiHarness.submitForm
          }>(child)
        ) {
          if (child.type === 'form')
            geminiHarness.submitForm = child.props.onSubmit
          else Children.forEach(child.props.children, captureForm)
        }
      }
      Children.forEach(props.children, captureForm)
      return <div>{props.children}</div>
    },
  }
})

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
      if (geminiHarness.hooks) {
        if (geminiHarness.mountTestChat && deps?.length === 0) effect()
        return
      }
      return actual.useEffect(effect, deps)
    },
  }
})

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

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  useNavigate: () => vi.fn(),
  useBlocker: () => ({ status: 'idle' }),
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
      const mutateSpy = vi.fn(
        (vars: unknown, callbacks?: Parameters<typeof result.mutate>[1]) => {
          if (!options.mutationFn) return
          if (!options.onMutate) return options.mutationFn(vars, {} as never)
          const context = options.onMutate(vars, {} as never)
          return options.mutationFn(vars, {} as never).then(
            async (data) => {
              await options.onSettled?.(data, null, vars, context, {} as never)
              if (geminiHarness.keepReauth)
                callbacks?.onSuccess?.(data, vars, context, {} as never)
            },
            (error) =>
              options.onSettled?.(undefined, error, vars, context, {} as never)
          )
        }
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

// 在服务端渲染时也遍历菜单项，沿用按钮的点击与禁用状态检查。
vi.mock('@/components/ui/dropdown-menu', async () => {
  const { Button } = await import('@/components/ui/button')
  const Group = ({ children }: { children: ReactNode }) => <>{children}</>
  return {
    DropdownMenu: Group,
    DropdownMenuTrigger: Group,
    DropdownMenuContent: Group,
    DropdownMenuSeparator: () => null,
    DropdownMenuItem: ({
      children,
      onSelect,
      disabled,
    }: {
      children: ReactNode
      onSelect: () => void
      disabled?: boolean
    }) => (
      <Button disabled={disabled} onClick={onSelect}>
        {children}
      </Button>
    ),
  }
})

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

test('Gemini host route guards every entry before loading inventory', () => {
  expect(GeminiRoute.options.component).toBeDefined()
  const queryClient = new QueryClient()
  const guard = () =>
    GeminiRoute.options.beforeLoad!({ context: { queryClient } } as never)
  for (const role of [undefined, 'super', 'user']) {
    queryClient.setQueryData(['panel', 'me'], { role })
    expect(guard).toThrow(
      expect.objectContaining({
        options: expect.objectContaining({ to: '/vm', replace: true }),
      })
    )
    expect(
      queryClient.getQueryData(['panel', 'gemini-environments'])
    ).toBeUndefined()
  }
  queryClient.setQueryData(['panel', 'me'], { role: 'admin' })
  expect(guard).not.toThrow()
  const validate = GeminiRoute.options.validateSearch!
  if (typeof validate !== 'function') throw new Error('缺少 Gemini 入口校验')
  for (const action of ['test', 'proxy', 'reauth'])
    expect(validate({ action })).toEqual({ action })
  expect(validate({ action: 'delete' })).toEqual({})
  queryClient.clear()
})

function showGemini(
  available: boolean,
  view: 'import' | 'vm' = 'import',
  kind: 'oauth' | 'api_key' = 'oauth',
  status: Partial<GeminiInventory> = {},
  role: 'admin' | 'user' = view === 'vm' ? 'admin' : 'user',
  supported: boolean | null = true
) {
  const client = new QueryClient()
  if (supported !== null)
    client.setQueryData(GOOGLE_AI_PLAN_STATUS_KEY, { supported })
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
      {view === 'vm' ? (
        <GeminiDetail id='gemini-one' />
      ) : (
        <GeminiEnvironments />
      )}
    </QueryClientProvider>
  )
}

test('Gemini shows the socket failure without claiming the service is disabled', () => {
  // 补救手段已从「自己敲 systemctl」改成指向集中运维入口（`GeminiMaintenanceLink`），
  // 所以这里断言的是那个入口而不是旧的命令文案。两条分支都要钉住：管理员拿到可点的
  // 链接，普通用户拿到「找管理员」的说明——后者此前没有任何测试覆盖。
  const asAdmin = showGemini(
    false,
    'import',
    'oauth',
    { host_message: '控制面无权访问 Gemini 控制 socket' },
    'admin'
  )
  expect(asAdmin).toContain('控制面无权访问 Gemini 控制 socket')
  expect(asAdmin).toContain('设置 → Gemini 维护：诊断与维护')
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
  expect(asUser).toContain('请联系管理员在「设置 → Gemini 维护」诊断与维护。')
  expect(asUser).not.toContain('创建 Gemini 环境')
  expect(asUser).not.toContain('启动 Google 授权终端并开始导入')
})

test('VM details distinguish missing Antigravity files from OAuth host prerequisites', () => {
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

  // 官方 Google AI Plan 账号卡只给管理员，且仍挂在环境详情里。
  const planStatus: Partial<GeminiInventory> = {
    payload_state: 'installed',
    release_activated: true,
  }
  expect(
    showGemini(true, 'vm', 'oauth', planStatus, 'admin', null)
  ).not.toContain('编辑转发链路')
  expect(
    showGemini(true, 'vm', 'oauth', planStatus, 'admin', false)
  ).not.toContain('编辑转发链路')
  geminiHarness.hooks = { values: [], cursor: 0 }
  try {
    geminiHarness.buttonClicks.length = 0
    const first = showGemini(true, 'vm', 'oauth', planStatus, 'admin')
    expect(first).not.toContain('未绑定官方 OAuth')
    const plan = geminiHarness.buttonClicks.find(
      (b) => b.label === '编辑转发链路'
    )
    expect(plan).toBeDefined()
    plan?.onClick?.()
    geminiHarness.hooks.cursor = 0
    geminiHarness.renderDialogs = true
    expect(showGemini(true, 'vm', 'oauth', planStatus, 'admin')).toContain(
      '未绑定官方 OAuth'
    )
  } finally {
    geminiHarness.renderDialogs = false
    geminiHarness.hooks = null
  }
  geminiHarness.queries.length = 0
  const user = showGemini(true, 'vm', 'oauth', planStatus, 'user')
  expect(user).not.toContain('编辑转发链路')
  expect(user).not.toContain('fixture@example.test')
  expect(
    geminiHarness.queries.find((q) =>
      q.queryKey?.includes('gemini-environments')
    )?.enabled
  ).toBe(false)
  expect(showGemini(true, 'vm', 'oauth', planStatus, 'user')).not.toContain(
    '未绑定官方 OAuth'
  )
})

test.each([
  ['编辑名称与调度', '保存配置', 'gemini-pref-weight-gemini-one'],
  ['更换代理', '测通', '选择 SOCKS5 / HTTP 代理'],
  ['重新授权', '使用 RT 重新授权', '选择重新授权 JSON 文件'],
])(
  'opens the %s session on demand without submitting',
  (entry, action, field) => {
    const api = vi.spyOn(apiModule, 'api')
    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.renderDialogs = true
    const render = () => {
      geminiHarness.hooks!.cursor = 0
      geminiHarness.buttonClicks.length = 0
      return showGemini(true, 'vm', 'oauth', {
        payload_state: 'installed',
        release_activated: true,
      })
    }
    try {
      expect(render()).not.toContain(field)
      const trigger = geminiHarness.buttonClicks.find((b) => b.label === entry)
      expect(trigger?.onClick).toBeDefined()
      trigger!.onClick!({ currentTarget: {} as HTMLElement })
      const html = render()
      expect(html).toContain(field)
      expect(html).toContain(action)
      expect(api).not.toHaveBeenCalled()
    } finally {
      api.mockRestore()
      geminiHarness.renderDialogs = false
      geminiHarness.hooks = null
    }
  }
)

test('only Gemini detail protects a removed supplier and suspends redemption during sync', () => {
  const client = new QueryClient()
  const patch = vi.spyOn(apiModule, 'api').mockResolvedValue({})
  const vendor = { supplier_id: 'v1', supplier_name: 'first' }
  const renderSupplier = (
    supplier: typeof vendor | null,
    preserveDraft: boolean
  ) => {
    geminiHarness.inputs.length = 0
    geminiHarness.buttonClicks.length = 0
    geminiHarness.confirmDialogs.length = 0
    geminiHarness.hooks!.cursor = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <SupplierTagDialog
          vm={{ id: 'env', supplier }}
          open
          onOpenChange={vi.fn()}
          preserveDraft={preserveDraft}
        />
      </QueryClientProvider>
    )
  }
  geminiHarness.renderDialogs = true
  try {
    for (const preserve of [false, true]) {
      geminiHarness.hooks = { values: [], cursor: 0 }
      expect(renderSupplier(vendor, preserve)).toContain('保存标记')
      if (!preserve) {
        geminiHarness.buttonClicks.find((b) => b.label === '清除标记')!
          .onClick!()
        expect(geminiHarness.confirmDialogs).toHaveLength(0)
        expect(patch).toHaveBeenCalledWith('/api/panel/vms/env/supplier', {
          method: 'PATCH',
          body: JSON.stringify({ supplier: null }),
        })
        patch.mockClear()
      }
      expect(renderSupplier(null, preserve)).not.toContain('重新创建标记')
      renderSupplier(vendor, preserve)
      geminiHarness.inputs.find((input) => input.value === 'first')!.onChange!({
        target: { value: 'local' },
      })
      const removed = renderSupplier(null, preserve)
      if (preserve) {
        expect(removed).toContain('value="local"')
        expect(removed).toContain('value="v1"')
        expect(removed).toContain('原供应商标记已被删除')
        expect(removed).toContain('重新创建标记')
        expect(removed).not.toContain('保存标记')
      } else {
        expect(removed).not.toContain('重新创建标记')
        expect(removed).toContain('保存标记')
      }
    }
    geminiHarness.hooks = { values: [], cursor: 0 }
    renderSupplier(vendor, true)
    geminiHarness.buttonClicks.find((b) => b.label === '清除标记')!.onClick!({
      currentTarget: {} as HTMLElement,
    })
    expect(renderSupplier(vendor, true)).toContain('供应商标记 v1')
    expect(geminiHarness.confirmDialogs[0]).toMatchObject({
      open: true,
      disabled: false,
    })
    geminiHarness.deletePending = 'env'
    renderSupplier(vendor, true)
    expect(geminiHarness.confirmDialogs[0]).toMatchObject({
      open: true,
      isLoading: true,
    })
    geminiHarness.deletePending = null
    for (const changed of [null, { ...vendor, supplier_id: 'v2' }]) {
      renderSupplier(changed, true)
      expect(geminiHarness.confirmDialogs[0].disabled).toBe(true)
      geminiHarness.confirmDialogs[0].handleConfirm!()
      expect(patch).not.toHaveBeenCalled()
    }
    geminiHarness.hooks = null
    const renderRedeem = (syncPending?: boolean) =>
      renderToStaticMarkup(
        <GeminiRedeemDialog
          triggerLabel='续费入口'
          onRedeemed={vi.fn()}
          syncPending={syncPending}
        />
      )
    expect(renderRedeem()).toContain('续费入口')
    expect(renderRedeem()).not.toContain('同步完成后可继续兑换')
    const pending = renderRedeem(true)
    expect(pending).not.toContain('续费入口')
    expect(pending).toContain('同步完成后可继续兑换')
  } finally {
    patch.mockRestore()
    geminiHarness.hooks = null
    geminiHarness.deletePending = null
    geminiHarness.renderDialogs = false
    client.clear()
  }
})

function WriteBoundary({
  children,
  pending,
}: {
  children: ReactNode
  pending?: (value: boolean) => void
}) {
  const writes = useGeminiWrites('env')
  const begin: BeginGeminiWrite = (action) => {
    pending?.(true)
    const finish = writes.begin(action)
    return (result, detached) => {
      pending?.(false)
      finish(result, detached)
    }
  }
  return (
    <GeminiWriteContext.Provider value={begin}>
      {children}
    </GeminiWriteContext.Provider>
  )
}

test('account expiry rejects stale clear targets, locks reentry and reports detached PATCH outcomes', async () => {
  const api = vi
    .spyOn(apiModule, 'api')
    .mockRejectedValueOnce(new ApiError('conflict', 409))
    .mockResolvedValueOnce({ ok: true })
    .mockResolvedValueOnce({ ok: true })
  const failure = vi.spyOn(toast, 'error')
  const success = vi.spyOn(toast, 'success')
  const pending = vi.fn()
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  const environment: GeminiEnvironment = {
    id: 'env',
    name: 'Gemini',
    proxy_id: 'px',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: null,
    created_at: null,
    updated_at: null,
    auth_state: 'authorized',
    auth_method: 'oauth',
    subscription_expires_at: '2030-01-15',
    subscription_expires_source: 'manual',
    models: [],
    account: null,
  }
  geminiHarness.renderDialogs = true
  geminiHarness.hooks = { values: [], cursor: 0 }
  const render = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.buttonClicks.length = 0
    geminiHarness.inputs.length = 0
    geminiHarness.confirmDialogs.length = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <WriteBoundary pending={pending}>
          <EnvironmentData environment={{ ...environment }} />
        </WriteBoundary>
      </QueryClientProvider>
    )
  }
  const click = (label: string) =>
    geminiHarness.buttonClicks.find((button) => button.label === label)!
      .onClick!()
  try {
    render()
    click('修改')
    render()
    click('清除手工日期')
    expect(render()).toContain('2030-01-15')
    expect(geminiHarness.confirmDialogs[0].open).toBe(true)
    environment.subscription_expires_at = '2033-10-22'
    render()
    expect(geminiHarness.confirmDialogs[0].open).toBe(false)
    geminiHarness.confirmDialogs[0].handleConfirm!()
    expect(api).not.toHaveBeenCalled()
    click('清除手工日期')
    render()
    expect(geminiHarness.confirmDialogs[0].desc).toContain('2033-10-22')
    environment.subscription_expires_source = 'oauth'
    render()
    expect(geminiHarness.confirmDialogs[0].open).toBe(false)
    geminiHarness.confirmDialogs[0].handleConfirm!()
    expect(api).not.toHaveBeenCalled()
    environment.subscription_expires_source = 'manual'
    render()
    click('清除手工日期')
    render()
    geminiHarness.confirmDialogs[0].handleConfirm!()
    geminiHarness.confirmDialogs[0].handleConfirm!()
    expect(pending.mock.calls).toEqual([[true]])
    await vi.waitFor(() =>
      expect(failure).toHaveBeenCalledWith(
        'Gemini 环境 env · 清除手工订阅到期日期失败，请核对状态后重试。'
      )
    )
    geminiHarness.confirmDialogs[0].onOpenChange(false)
    geminiHarness.inputs[0].onChange!({ target: { value: '2034-04-03' } })
    render()
    click('保存')
    click('保存')
    await vi.waitFor(() =>
      expect(success).toHaveBeenCalledWith(
        'Gemini 环境 env · 保存订阅到期日期成功。'
      )
    )
    environment.subscription_expires_at = null
    environment.subscription_expires_source = null
    expect(render()).toContain('手工日期已被清除')
    click('重新设置到期日期')
    click('重新设置到期日期')
    await vi.waitFor(() =>
      expect(success).toHaveBeenCalledWith(
        'Gemini 环境 env · 重新设置订阅到期日期成功。'
      )
    )
    expect(pending.mock.calls).toEqual([
      [true],
      [false],
      [true],
      [false],
      [true],
      [false],
    ])
    expect(api.mock.calls).toEqual(
      [null, '2034-04-03', '2034-04-03'].map((subscription_expires_at) => [
        '/api/panel/gemini/environments/env',
        { method: 'PATCH', body: JSON.stringify({ subscription_expires_at }) },
      ])
    )
  } finally {
    geminiHarness.hooks = null
    geminiHarness.renderDialogs = false
    client.clear()
    failure.mockRestore()
    success.mockRestore()
    api.mockRestore()
  }
})

test('pending auto-stop in account data locks duplicate cancellation and distinguishes changed plans', async () => {
  const api = vi
    .spyOn(apiModule, 'cancelGeminiAutoStop')
    .mockResolvedValueOnce({ cancelled: false, auto_stop: null })
    .mockRejectedValueOnce(new ApiError('conflict', 409))
    .mockResolvedValueOnce({ cancelled: true, auto_stop: null })
  const info = vi.spyOn(toast, 'info')
  const error = vi.spyOn(toast, 'error')
  const success = vi.spyOn(toast, 'success')
  const pending = vi.fn()
  const client = new QueryClient()
  client.setQueryData(['panel', 'me'], { role: 'admin' })
  geminiHarness.hooks = { values: [], cursor: 0 }
  geminiHarness.buttonClicks.length = 0
  try {
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <WriteBoundary pending={pending}>
          <EnvironmentData
            environment={{
              id: 'env',
              name: 'Gemini',
              proxy_id: 'px',
              runtime_ready: true,
              billing_ready: true,
              kernel_version: null,
              created_at: null,
              updated_at: null,
              auth_state: 'authorized',
              auth_method: 'oauth',
              models: [],
              account: null,
              auto_stop: {
                state: 'pending',
                reason: 'quota',
                detected_at: '2030-01-10',
                due_at: '2030-01-11',
                remaining_sec: 120,
                stopped_at: null,
                cancelled_at: null,
                attempts: 0,
                last_error: null,
              },
            }}
          />
        </WriteBoundary>
      </QueryClientProvider>
    )
    const cancel = geminiHarness.buttonClicks.find(
      (button) => button.label === '取消自动停用'
    )!.onClick!
    cancel()
    cancel()
    expect(api).toHaveBeenCalledTimes(1)
    expect(api).toHaveBeenCalledWith('env')
    await vi.waitFor(() =>
      expect(info).toHaveBeenCalledWith(
        'Gemini 环境 env · 取消自动停用时计划已变更，已同步最新状态。'
      )
    )
    cancel()
    await vi.waitFor(() =>
      expect(error).toHaveBeenCalledWith(
        'Gemini 环境 env · 取消自动停用失败，请核对状态后重试。'
      )
    )
    cancel()
    await vi.waitFor(() =>
      expect(success).toHaveBeenCalledWith(
        'Gemini 环境 env · 取消自动停用成功。'
      )
    )
    expect(pending.mock.calls).toEqual([
      [true],
      [false],
      [true],
      [false],
      [true],
      [false],
    ])
  } finally {
    geminiHarness.hooks = null
    client.clear()
    info.mockRestore()
    error.mockRestore()
    success.mockRestore()
    api.mockRestore()
  }
})

test('Gemini redemption reports pending until settlement and preserves failed input for retry', async () => {
  const dialog = vi.spyOn(await import('@/features/vm/vm-dialog'), 'VmDialog')
  onTestFinished(() => {
    dialog.mockRestore()
  })
  const api = vi
    .spyOn(apiModule, 'api')
    .mockRejectedValueOnce(new Error('offline'))
    .mockResolvedValueOnce({ active: true, slot_limit: 9 })
  const pending = vi.fn()
  const redeemed = vi.fn()
  // 服务端渲染没有挂载输入节点，覆盖响应到达时弹窗已卸载的通知路径。
  const lateFailure = vi.spyOn(toast, 'error')
  const lateSuccess = vi.spyOn(toast, 'success')
  geminiHarness.hooks = { values: [], cursor: 0 }
  geminiHarness.renderDialogs = true
  const render = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.inputs.length = 0
    geminiHarness.buttonClicks.length = 0
    geminiHarness.submitForm = undefined
    return renderToStaticMarkup(
      <WriteBoundary pending={pending}>
        <GeminiRedeemDialog mode='crag_subscription' onRedeemed={redeemed} />
      </WriteBoundary>
    )
  }
  try {
    render()
    geminiHarness.inputs[0].onChange!({ target: { value: 'sample' } })
    render()
    const submit = () => geminiHarness.submitForm!({ preventDefault: vi.fn() })
    submit()
    submit()
    expect(api).toHaveBeenCalledTimes(1)
    expect(pending.mock.calls).toEqual([[true]])
    expect(render()).toContain('正在验签并兑换')
    expect(dialog.mock.lastCall?.[0].closeDisabled).toBe(true)
    expect(
      geminiHarness.buttonClicks.find((b) => b.label === '取消')?.disabled
    ).toBe(true)
    await vi.waitFor(() =>
      expect(pending.mock.calls).toEqual([[true], [false]])
    )
    expect(render()).toContain('无法确认兑换结果')
    expect(dialog.mock.lastCall?.[0].closeDisabled).toBe(false)
    expect(geminiHarness.inputs[0].value).toBe('sample')
    expect(redeemed).not.toHaveBeenCalled()
    expect(lateFailure).toHaveBeenCalledWith(
      'Gemini 环境 env · CRAGGemini 兑换未成功，请核对宿主订阅状态后重试。'
    )
    submit()
    expect(pending).toHaveBeenLastCalledWith(true)
    await vi.waitFor(() => expect(redeemed).toHaveBeenCalledOnce())
    expect(pending).toHaveBeenLastCalledWith(false)
    expect(render()).toContain('已激活（授权额度 9')
    expect(lateSuccess).toHaveBeenCalledWith(
      'Gemini 环境 env · CRAGGemini 兑换成功。'
    )
  } finally {
    geminiHarness.hooks = null
    geminiHarness.renderDialogs = false
    geminiHarness.submitForm = undefined
    api.mockRestore()
    lateFailure.mockRestore()
    lateSuccess.mockRestore()
  }
})

function renderRedeemForHost(hostId: string, onRedeemed = vi.fn()) {
  geminiHarness.hooks!.cursor = 0
  geminiHarness.buttonClicks.length = 0
  geminiHarness.inputs.length = 0
  geminiHarness.confirmDialogs.length = 0
  geminiHarness.submitForm = undefined
  return renderToStaticMarkup(
    <GeminiRedeemDialog
      mode='crag_subscription'
      hostId={hostId}
      onRedeemed={onRedeemed}
    />
  )
}

test.each(['inventory first', 'receipt first'])(
  'immediate redemption after rebuilding uses the host in the receipt (%s)',
  async (order) => {
    const redeemed = vi.fn()
    let resolveRedeem!: (data: unknown) => void
    const api = vi
      .spyOn(apiModule, 'api')
      .mockRejectedValueOnce(
        new ApiError('collision', 403, {
          code: 'auth_forbidden',
          details: { recovery: 'host_id_collision' },
        })
      )
      .mockResolvedValueOnce({ host_id: 'hostB' })
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveRedeem = resolve
          })
      )
    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.renderDialogs = true
    const render = (id: string) => renderRedeemForHost(id, redeemed)
    try {
      render('hostA')
      geminiHarness.inputs[0].onChange!({ target: { value: 'sample' } })
      render('hostA')
      geminiHarness.submitForm!({ preventDefault: vi.fn() })
      await vi.waitFor(() => expect(render('hostA')).toContain('重建设备标识'))
      geminiHarness.buttonClicks.find((b) => b.label === '重建设备标识')!
        .onClick!()
      render('hostA')
      geminiHarness.confirmDialogs[0].handleConfirm!()
      await vi.waitFor(() => expect(redeemed).toHaveBeenCalledOnce())
      expect(render('hostA')).toContain('已为本机重建')
      expect(geminiHarness.inputs[0].value).toBe('sample')
      const submit = geminiHarness.submitForm!
      submit({ preventDefault: vi.fn() })
      if (order === 'inventory first') {
        expect(render('hostB')).toContain('正在验签并兑换')
      }
      resolveRedeem({
        host_id: 'hostB',
        active: true,
        slot_limit: 7,
        used_slots: 1,
        available_slots: 6,
      })
      await vi.waitFor(() => expect(redeemed).toHaveBeenCalledTimes(2))
      if (order === 'receipt first') {
        const awaitingInventory = render('hostA')
        expect(awaitingInventory).toContain('兑换已成功。该结果属于宿主 hostB')
        expect(awaitingInventory).not.toMatch(
          /hostA|原宿主|可用授权名额 6|绑定授权名额/
        )
      }
      const html = render('hostB')
      expect(html).toContain('兑换已成功。该结果属于宿主 hostB')
      expect(html).toContain('已激活（授权额度 7，可用授权名额 6）')
      expect(html).not.toMatch(/hostA|原宿主|重新提交|sample/)
      expect(geminiHarness.submitForm).toBeUndefined()
      submit({ preventDefault: vi.fn() })
      expect(api.mock.calls.map(([path]) => path)).toEqual([
        '/api/panel/gemini/crag-subscription/redeem',
        '/api/panel/gemini/crag-subscription/rebuild-identity',
        '/api/panel/gemini/crag-subscription/redeem',
      ])
    } finally {
      geminiHarness.hooks = null
      geminiHarness.renderDialogs = false
      geminiHarness.submitForm = undefined
      api.mockRestore()
    }
  }
)

test.each([
  ['before response', 'host1'],
  ['before done', 'host1'],
  ['before response', undefined],
  ['before done', '   '],
])(
  'a host change %s keeps redemption success but removes obsolete quota and binding guidance (receipt ID %j)',
  async (timing, responseHost) => {
    const redeemed = vi.fn()
    let resolveRedeem!: (data: unknown) => void
    const api = vi.spyOn(apiModule, 'api').mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveRedeem = resolve
        })
    )
    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.renderDialogs = true
    try {
      renderRedeemForHost('host1', redeemed)
      geminiHarness.inputs[0].onChange!({ target: { value: 'sample' } })
      renderRedeemForHost('host1', redeemed)
      const submit = geminiHarness.submitForm!
      submit({ preventDefault: vi.fn() })
      if (timing === 'before response') {
        expect(renderRedeemForHost('host2', redeemed)).toContain(
          '正在验签并兑换'
        )
      }
      resolveRedeem({
        host_id: responseHost,
        active: true,
        slot_limit: 7,
        available_slots: 6,
      })
      await vi.waitFor(() => expect(redeemed).toHaveBeenCalledOnce())
      if (timing === 'before done') {
        expect(renderRedeemForHost('host1', redeemed)).toContain(
          '可用授权名额 6'
        )
      }
      const html = renderRedeemForHost('host2', redeemed)
      expect(html).toContain('兑换已成功。该结果属于原宿主 host1')
      expect(html).not.toMatch(
        /已激活|授权额度 7|可用授权名额 6|绑定授权名额|重新提交|sample/
      )
      expect(html).toContain('完成')
      expect(geminiHarness.inputs).toHaveLength(0)
      expect(geminiHarness.submitForm).toBeUndefined()
      submit({ preventDefault: vi.fn() })
      expect(api.mock.calls.map(([path]) => path)).toEqual([
        '/api/panel/gemini/crag-subscription/redeem',
      ])
    } finally {
      geminiHarness.hooks = null
      geminiHarness.renderDialogs = false
      geminiHarness.submitForm = undefined
      api.mockRestore()
    }
  }
)

test.each(['before response', 'before confirmation', 'during confirmation'])(
  'a host change %s invalidates the original redemption conflict',
  async (timing) => {
    let rejectRedeem!: (error: Error) => void
    const api = vi.spyOn(apiModule, 'api').mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          rejectRedeem = reject
        })
    )
    const conflict = new ApiError('collision', 403, {
      code: 'auth_forbidden',
      details: { recovery: 'host_id_collision' },
    })
    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.renderDialogs = true
    const render = renderRedeemForHost
    const rebuild = () =>
      geminiHarness.buttonClicks.find((b) => b.label === '重建设备标识')
    try {
      render('host1')
      geminiHarness.inputs[0].onChange!({ target: { value: 'sample' } })
      render('host1')
      geminiHarness.submitForm!({ preventDefault: vi.fn() })
      if (timing === 'before response') {
        expect(render('host2')).toContain('正在验签并兑换')
      }
      rejectRedeem(conflict)
      await Promise.resolve()
      if (timing !== 'before response') {
        expect(render('host1')).toContain('设备标识与其他主机冲突')
        expect(rebuild()).toBeDefined()
        if (timing === 'during confirmation') {
          rebuild()!.onClick!()
          render('host1')
          expect(geminiHarness.confirmDialogs[0].open).toBe(true)
        }
      }
      const html = render('host2')
      expect(html).toContain('宿主已变化，请重新提交兑换码')
      expect(html).not.toContain('设备标识与其他主机冲突')
      expect(geminiHarness.inputs[0].value).toBe('sample')
      expect(rebuild()).toBeUndefined()
      const confirm = geminiHarness.confirmDialogs[0]
      expect(confirm.open).toBe(false)
      expect(confirm.disabled).toBe(true)
      confirm.handleConfirm!()
      expect(api.mock.calls.map(([path]) => path)).toEqual([
        '/api/panel/gemini/crag-subscription/redeem',
      ])
    } finally {
      geminiHarness.hooks = null
      geminiHarness.renderDialogs = false
      geminiHarness.submitForm = undefined
      api.mockRestore()
    }
  }
)

test('detached supplier clear and identity rebuild report the original environment and result', async () => {
  const api = vi
    .spyOn(apiModule, 'api')
    .mockRejectedValueOnce(new ApiError('conflict', 409))
    .mockRejectedValueOnce(
      new ApiError('collision', 403, {
        code: 'auth_forbidden',
        details: { recovery: 'host_id_collision' },
      })
    )
    .mockRejectedValueOnce(new ApiError('conflict', 409))
    .mockResolvedValueOnce({ ok: true })
  const failure = vi.spyOn(toast, 'error')
  const success = vi.spyOn(toast, 'success')
  const client = new QueryClient()
  geminiHarness.hooks = { values: [], cursor: 0 }
  geminiHarness.renderDialogs = true
  const render = (child: ReactNode) => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.buttonClicks.length = 0
    geminiHarness.inputs.length = 0
    geminiHarness.confirmDialogs.length = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <WriteBoundary>{child}</WriteBoundary>
      </QueryClientProvider>
    )
  }
  try {
    const tag = (
      <SupplierTagDialog
        vm={{ id: 'env', supplier: { supplier_id: 'v1' } }}
        open
        preserveDraft
        onOpenChange={vi.fn()}
      />
    )
    render(tag)
    geminiHarness.buttonClicks.find((b) => b.label === '清除标记')!.onClick!({
      currentTarget: {} as HTMLElement,
    })
    render(tag)
    geminiHarness.confirmDialogs[0].handleConfirm!()
    await vi.waitFor(() =>
      expect(failure).toHaveBeenCalledWith(
        'Gemini 环境 env · 清除供应商标记失败，请核对状态后重试。'
      )
    )
    geminiHarness.hooks = { values: [], cursor: 0 }
    const redeem = (
      <GeminiRedeemDialog mode='crag_subscription' onRedeemed={vi.fn()} />
    )
    render(redeem)
    geminiHarness.inputs[0].onChange!({ target: { value: 'sample' } })
    render(redeem)
    geminiHarness.submitForm!({ preventDefault: vi.fn() })
    await vi.waitFor(() => expect(render(redeem)).toContain('重建设备标识'))
    geminiHarness.buttonClicks.find((b) => b.label === '重建设备标识')!
      .onClick!()
    render(redeem)
    expect(geminiHarness.confirmDialogs[0].open).toBe(true)
    geminiHarness.confirmDialogs[0].handleConfirm!()
    await vi.waitFor(() =>
      expect(failure).toHaveBeenCalledWith(
        'Gemini 环境 env · 重建设备标识失败，请核对状态后重试。'
      )
    )
    render(redeem)
    geminiHarness.confirmDialogs[0].handleConfirm!()
    await vi.waitFor(() =>
      expect(success).toHaveBeenCalledWith(
        'Gemini 环境 env · 重建设备标识成功，请重新提交兑换码。'
      )
    )
    expect(api.mock.calls.slice(2).map(([path]) => path)).toEqual(
      Array(2).fill('/api/panel/gemini/crag-subscription/rebuild-identity')
    )
  } finally {
    geminiHarness.hooks = null
    geminiHarness.renderDialogs = false
    geminiHarness.submitForm = undefined
    client.clear()
    api.mockRestore()
    failure.mockRestore()
    success.mockRestore()
  }
})

test.each([false, true])(
  'official account and test chat use optional write tracking (%s)',
  async (tracked) => {
    const client = new QueryClient()
    client.setQueryData(GOOGLE_AI_PLAN_STATUS_KEY, { supported: true })
    const finish = vi.fn()
    const begin = vi.fn(() => finish)
    const tracker = tracked ? begin : undefined
    const api = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValueOnce({ ok: true, session: {} })
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValueOnce({ run_id: 'test' })
      .mockResolvedValueOnce({ state: 'completed', text: 'OK' })
      .mockRejectedValueOnce(new Error('offline'))
    geminiHarness.buttonClicks.length = 0
    geminiHarness.hooks = { values: [], cursor: 0 }
    const capture =
      vi.fn<(chat: ReturnType<typeof useGeminiTestChat>) => void>()
    function Chat() {
      capture(useGeminiTestChat('/env', tracker))
      return null
    }
    try {
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <GoogleAiPlanAccountCard envId='env' beginWrite={tracker} />
        </QueryClientProvider>
      )
      const start = geminiHarness.buttonClicks.find(
        (b) => b.label === '开始 Google AI Plan 授权'
      )!.onClick!
      await start()
      await start()
      geminiHarness.mountTestChat = true
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <Chat />
        </QueryClientProvider>
      )
      const chat = capture.mock.calls[0][0]
      const input = { model: 'gemini-3-flash', prompt: 'hello' }
      chat.start(input)
      await vi.waitFor(() => expect(api).toHaveBeenCalledTimes(4))
      chat.start(input)
      await vi.waitFor(() => expect(api).toHaveBeenCalledTimes(5))
      expect(
        api.mock.calls.map(([path, options]) => [path, options?.method])
      ).toEqual([
        [
          '/api/panel/gemini/google-ai-plan/environments/env/oauth/start',
          'POST',
        ],
        [
          '/api/panel/gemini/google-ai-plan/environments/env/oauth/start',
          'POST',
        ],
        ['/env/test-chat', 'POST'],
        ['/env/test-chat/test', undefined],
        ['/env/test-chat', 'POST'],
      ])
      expect(begin.mock.calls).toEqual(
        tracked
          ? [
              ['生成官方 OAuth 授权链接'],
              ['生成官方 OAuth 授权链接'],
              ['连通性测试'],
              ['连通性测试'],
            ]
          : []
      )
      expect(finish.mock.calls.map(([result]) => result)).toEqual(
        tracked ? ['success', 'error', 'success', 'error'] : []
      )
    } finally {
      geminiHarness.hooks = null
      geminiHarness.mountTestChat = false
      api.mockRestore()
      client.clear()
    }
  }
)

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
  const html = showGemini(true, 'vm', 'oauth', {
    payload_state: 'installed',
    release_activated: true,
  })
  expect(html).toContain('测试连接')
  const unbound = {
    payload_state: 'installed',
    release_activated: true,
    payload_mode: 'crag_subscription',
  } as const
  expect(showGemini(true, 'vm', 'oauth', unbound)).not.toContain('测试连接')
  expect(showGemini(true, 'vm', 'api_key', unbound)).toContain('测试连接')
  expect(showGemini(true, 'vm')).not.toContain('测试连接')
  expect(html).toContain('近 7 天请求')
  expect(html).toContain('共享额度')
  expect(html).toContain('健康检查')
  expect(html).toContain('近期事件')
  expect(html).toContain('网络与调度')
  expect(html).toContain('账号与授权')
  expect(html).not.toContain('role="dialog"')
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

test('Gemini API key does not claim to expose Antigravity subscription quota', () => {
  const html = showGemini(true, 'vm', 'api_key')
  expect(html).toContain('Gemini API Key 不提供 Antigravity 订阅额度')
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
      <GeminiDetail id='gemini-unbound' />
    </QueryClientProvider>
  )
  expect(unboundHtml).toContain('CRAGGemini 宿主订阅已激活')
  expect(unboundHtml).toContain('未绑定 CRAGGemini 订阅授权名额')
  expect(unboundHtml).toContain('绑定 CRAG 授权名额')

  const boundHtml = renderToStaticMarkup(
    <QueryClientProvider client={unboundClient}>
      <GeminiDetail id='gemini-bound' />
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
      <GeminiDetail id='gemini-mismatch' />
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
      <GeminiDetail id='gemini-emfile' />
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
  expect(html).toContain('agy')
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
  expect(authLaunchHtml).toContain('设置 → Gemini 维护：诊断与维护')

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
  expect(apiKeyHtml).not.toContain('设置 → Gemini 维护：诊断与维护')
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

  // Unlabeled direct IPv4 proxy shows IP:port instead of bare px-xxxx
  expect(
    geminiProxyOptionLabel({
      ...base,
      id: 'px-4a07ab03',
      label: null,
      host: '45.67.89.10',
      port: 1080,
    })
  ).toBe('45.67.89.10:1080 · px-4a07ab03')

  // Direct IPv4 with matching geo.ip avoids duplicating IP while showing region and latency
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

  // Relay/domain proxy shows both host:port and probed exit IP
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

  // Minimal fallback without host never emits ?:?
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
      <GeminiDetail id='gemini-ip' />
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
  // Tenant proxy ownership mirrors backend routes.mjs (`proxyFor`):
  // - Platform env rejects tenant proxy; tenant env accepts platform + own tenant proxy, rejects other tenant.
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

  expect(resolveTelemetryOverride(undefined)).toBeNull()
  expect(resolveTelemetryOverride(null)).toBeNull()
  expect(resolveTelemetryOverride(true)).toBe(true)
  expect(resolveTelemetryOverride(false)).toBe(false)

  expect(resolveEffectiveTelemetry({ telemetry_enabled: null }, false)).toBe(
    false
  )
  expect(
    resolveEffectiveTelemetry(
      { telemetry_enabled: null, effective_telemetry_enabled: true },
      false
    )
  ).toBe(true)
  expect(resolveEffectiveTelemetry({ telemetry_enabled: false }, true)).toBe(
    false
  )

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

test('Gemini telemetry & fingerprint API helpers match frozen backend routes and payloads', async () => {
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

    await patchGeminiEnvironmentTelemetry('gemini-1', null)
    expect(fetchSpy).toHaveBeenLastCalledWith(
      '/api/panel/gemini/environments/gemini-1',
      expect.objectContaining({
        method: 'PATCH',
        body: JSON.stringify({ telemetry_enabled: null }),
      })
    )

    await resetGeminiEnvironmentFingerprint('gemini-1')
    expect(fetchSpy).toHaveBeenLastCalledWith(
      '/api/panel/gemini/environments/gemini-1/fingerprint/reset',
      expect.objectContaining({
        method: 'POST',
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
  geminiHarness.renderDialogs = true
  geminiHarness.hooks = { values: [], cursor: 0 }
  onTestFinished(() => {
    geminiHarness.hooks = null
    geminiHarness.renderDialogs = false
    api.mockRestore()
    client.clear()
  })
  const render = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.inputs.length = 0
    geminiHarness.buttonClicks.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiBasicPrefs
          environment={environment}
          busy={false}
          onDirtyChange={vi.fn()}
          onSaved={vi.fn()}
        />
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
      <GeminiDetail id='gemini-win' />
    </QueryClientProvider>
  )
  // Core account & action controls remain available
  expect(detailHtml).toContain('win@example.test')
  expect(detailHtml).toContain('45.67.89.10:1080')
  expect(detailHtml).toContain('gemini-2.5-pro')
  expect(detailHtml).toContain('探测额度 (agy /usage)')
  expect(detailHtml).toContain('基础与调度配置')
  expect(detailHtml).toContain('Win 实测环境')

  // Identity, telemetry, reset, and noisy internal diagnostic rows are removed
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

    // 1. Fresh proxy import never sends bind_vm_id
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

    // 2. Duplicate proxy looks up existing row in /api/panel/proxies and checks seats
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

    // 3. Direct OAuth flow: creates env with default name & telemetry_enabled=null
    //    and hands back the draft (the login itself runs in the agy CLI terminal),
    //    reuses it for the same proxy, rebinds when the proxy changes, never double-creates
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

    // Same proxy again -> reuses the draft: no second create, no rebind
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

    // Retry after switching proxy -> rebinds existing env instead of POST /environments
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
      <GeminiDetail id='gemini-folded' />
    </QueryClientProvider>
  )
  expect(html).toContain('Google Gemini（2）：')
  expect(html).not.toContain('gemini-4-neon、gemini-3-flash')
  expect(html.match(/>gemini-4-neon</g)).toHaveLength(1)
  expect(html.match(/>gemini-3-flash</g)).toHaveLength(1)
  expect(html).not.toContain('gemini-4-neon-high')
  expect(html).not.toContain('gemini-3-flash-high')
  expect(html).toContain('anti-claude-sonnet-4-6')
  expect(html).not.toContain('anti-claude-sonnet-4-6-high')

  // AntigravityUsage per-model quota view folds Google tiered models and reflects exhaustion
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
      <GeminiDetail id='gemini-folded-quota' />
    </QueryClientProvider>
  )
  expect(quotaHtml).toContain('按模型查看（可用 1/3）')
  expect(quotaHtml).toContain('未上报额度')
  expect(quotaHtml).not.toContain('可用 2/3')
  expect(quotaHtml).toContain('Google Gemini（1/2）：')
  expect(quotaHtml).toMatch(
    />gemini-4-neon<[^]*?已耗尽[^]*?已用 100% · 剩余 0%/
  )
  expect(quotaHtml).toContain('已耗尽')
  expect(quotaHtml).toContain('同级权重（1–100）')
  expect(quotaHtml).not.toContain('gemini-4-neon-high')

  const inventory = client.getQueryData<GeminiInventory>([
    'panel',
    'gemini-environments',
  ])!
  const env = inventory.environments[0]
  const renderQuota = (state: 'fresh' | 'stale' | 'unknown') => {
    client.setQueryData(['panel', 'gemini-environments'], {
      ...inventory,
      environments: [
        {
          ...env,
          quota_status: { ...env.quota_status, snapshot_state: state },
          account: {
            ...env.account,
            quotas: [
              ...env.account!.quotas,
              { model: 'claude-sonnet-4-6-high', remaining_fraction: 0.75 },
            ],
          },
        },
      ],
    })
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiDetail id={env.id} />
      </QueryClientProvider>
    )
  }
  const fresh = renderQuota('fresh')
  expect(fresh).toContain('按模型查看（可用 2/3）')
  expect(fresh).toContain('已用 25% · 剩余 75%')
  // 只有模型分项时，两个共享窗口均不得代填。
  expect(
    fresh
      .slice(fresh.indexOf('共享额度'), fresh.indexOf('AI Credits'))
      .match(/>未提供</g)
  ).toHaveLength(2)
  const stale = renderQuota('stale')
  expect(stale).toContain('快照已过期')
  expect(stale).not.toContain('按模型查看（可用')
  expect(stale).toContain('最近采样')
  const unknown = renderQuota('unknown')
  expect(unknown).not.toContain('已用 25%')
  expect(unknown).not.toContain('按模型查看（可用')
})

test('VM Gemini detail renders raw JSON download + RT reauth panel and calls exact backend contracts', async () => {
  // 1. OAuth VM view exposes 下载原始 JSON button; API Key view hides it
  const oauthHtml = showGemini(true, 'vm', 'oauth', {}, 'admin')
  expect(oauthHtml).toContain('下载原始 JSON')
  const apiKeyHtml = showGemini(true, 'vm', 'api_key', {}, 'admin')
  expect(apiKeyHtml).not.toContain('下载原始 JSON')

  // 2. GeminiReauthPanel renders both RT/JSON login & OAuth browser tabs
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
  const pending = renderToStaticMarkup(
    <GeminiReauthPanel
      environmentId='gemini-one'
      oauthAvailable
      proxyReady
      busy
      submittingRt
      onLoggedIn={() => {}}
      onSubmitRt={() => {}}
    />
  )
  expect(pending.match(/role="tab"[^>]*disabled=""/g)).toHaveLength(2)
  expect(pending).toMatch(/type="file"[^>]*disabled=""/)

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

  // 3. Filename helper sanitizes slot code / id cleanly
  expect(buildGeminiCredentialFilename('g-01', 'gemini-abc')).toBe(
    'gemini-g-01-credential.json'
  )
  expect(buildGeminiCredentialFilename(null, 'gemini-abc')).toBe(
    'gemini-abc-credential.json'
  )

  // 4. API helpers target exact backend routes with no-store & mode=refresh_token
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

test('GeminiDetail delete action uses ConfirmDialog with ID gate, cancel, target reset, and isLoading lock', () => {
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
        <GeminiDetail id={envId} />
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
    const deleteBtn = geminiHarness.buttonClicks.find(
      (b) => b.label === '删除环境'
    )
    expect(deleteBtn).toBeDefined()
    deleteBtn?.onClick?.()
    expect(apiSpy).not.toHaveBeenCalled()

    // Empty input -> disabled & Enter/confirm blocked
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

    // Wrong input -> stays disabled
    geminiHarness.inputs
      .find((i) => i.ariaLabel === '确认 ID')
      ?.onChange?.({ target: { value: 'wrong-env' } })
    renderVmView()
    const wrongDialog =
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
    expect(wrongDialog?.disabled).toBe(true)
    wrongDialog?.handleConfirm?.()
    expect(apiSpy).not.toHaveBeenCalled()

    // Cancel / Esc closes and clears input
    wrongDialog?.onOpenChange(false)
    renderVmView()
    expect(
      geminiHarness.confirmDialogs[geminiHarness.confirmDialogs.length - 1]
        ?.open
    ).toBe(false)
    expect(apiSpy).not.toHaveBeenCalled()

    // Switch target clears previous input
    renderVmView('gemini-two')
    geminiHarness.buttonClicks.find((b) => b.label === '删除环境')?.onClick?.()
    renderVmView('gemini-two')
    expect(
      geminiHarness.inputs.find((i) => i.ariaLabel === '确认 ID')?.value
    ).toBe('')

    // Matching ID enables confirm and calls DELETE via Enter and confirm button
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

    // During isLoading, confirm button inside dialog is disabled and ignores re-entry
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

  // 60 accounts with 1 running inference must NOT bombard /api/panel/gemini at 1.5s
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
  ).toBe(GEMINI_LARGE_POOL_POLL_MS)

  // <=50 accounts with running inference stays at normal 5s polling (not 1.5s)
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

  // Short-lived interactive auth_state === 'authorizing' keeps 1.5s fast polling
  expect(
    geminiInventoryRefetchInterval('success', {
      available: true,
      environments: makeEnvs(60, { auth_state: 'authorizing' }),
    })
  ).toBe(GEMINI_AUTH_POLL_MS)

  // Unavailable host stops polling unless error is transient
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
    // 1) Admin entering /import?tab=gemini: dashboard query is disabled and OnboardFlow is not mounted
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

    // 2) Cold entry to /import?tab=gemini before me resolves also keeps dashboard disabled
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

    // 3) Default onboard tab enables dashboard query and latches sticky forceMount
    geminiHarness.queries = []
    routerSearch.tab = undefined
    const onboardHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ImportPage />
      </QueryClientProvider>
    )
    expect(dashboardQueries().length).toBeGreaterThanOrEqual(1)
    expect(dashboardQueries()[0]?.enabled).toBe(true)
    expect(onboardHtml).toContain('上线一台')

    // 4) Switching away from onboard -> gemini preserves mounted OnboardFlow (PR #3416)
    geminiHarness.hooks = { values: [], cursor: 0 }
    geminiHarness.queries = []
    routerSearch.tab = undefined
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
    expect(firstOnboardHtml).toContain('将要创建')
    // Simulate user switching tab from onboard -> gemini (selected state is hook slot 0, onboardVisited is hook slot 1)
    geminiHarness.hooks.values[0] = { requested: undefined, tab: 'gemini' }
    geminiHarness.queries = []
    const switchedToGeminiHtml = renderSticky()
    // OnboardFlow remains forceMounted inside the hidden inactive tab panel while Gemini tab renders
    expect(switchedToGeminiHtml).toContain('Gemini 宿主环境')
    expect(switchedToGeminiHtml).toContain('将要创建')
    expect(switchedToGeminiHtml).toContain('data-[state=inactive]:hidden')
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

function reauthClient() {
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

  return client
}

test('GeminiDetail exposes prominent regular reauth entry for reauth_required environments and bridges from unconfigured Google AI Plan card', () => {
  const client = reauthClient()
  geminiHarness.renderDialogs = true
  onTestFinished(() => {
    geminiHarness.renderDialogs = false
    client.clear()
  })
  // 1) Direct action='reauth' opens GeminiReauthPanel immediately on agy CLI OAuth mode
  const directHtml = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <GeminiDetail id='gemini-reauth-1' action='reauth' />
    </QueryClientProvider>
  )
  expect(directHtml).toContain('data-gemini-reauth-banner=""')
  expect(directHtml).toContain('data-gemini-reauth-panel=""')
  expect(directHtml).toContain('data-gemini-cli-login=""')
  expect(directHtml).toContain('RT / JSON 登录')
  expect(directHtml).toContain('agy CLI 终端授权')
  expect(directHtml).not.toContain('>Google 授权<')

  // 2) Normal detail entry (without ?action=reauth) still exposes prominent 重新授权 CTA and opens panel on click
  geminiHarness.hooks = { values: [], cursor: 0 }
  const renderDetail = () => {
    geminiHarness.hooks!.cursor = 0
    geminiHarness.buttonClicks.length = 0
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiDetail id='gemini-reauth-1' />
      </QueryClientProvider>
    )
  }
  try {
    const initialHtml = renderDetail()
    expect(initialHtml).toContain('data-gemini-reauth-banner=""')
    const reauthButtons = geminiHarness.buttonClicks.filter(
      (b) => b.label === '重新授权'
    )
    // Header primary CTA + Overview health card CTA + Account tab CTA
    expect(reauthButtons.length).toBeGreaterThanOrEqual(3)

    // Opening 编辑转发链路 shows unconfigured Google AI Plan warning + regular reauth shortcut
    const planTrigger = geminiHarness.buttonClicks.find(
      (b) => b.label === '编辑转发链路'
    )
    expect(planTrigger).toBeDefined()
    planTrigger?.onClick?.()
    const withPlanHtml = renderDetail()
    expect(withPlanHtml).toContain('data-google-ai-plan-oauth-unconfigured=""')
    expect(withPlanHtml).toContain(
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

  // 3) Clicking header 重新授权 directly from default view opens GeminiReauthPanel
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
  }
})

test.each(['503', 'reauth_required', 'authorized'] as const)(
  'RT success retires the kept login terminal when inventory returns %s',
  async (status) => {
    const client = reauthClient()
    const key = ['panel', 'gemini-environments']
    const inventory = client.getQueryData<GeminiInventory>(key)!
    const authorized = {
      ...inventory.environments[0],
      auth_state: 'authorized',
    }
    const api = vi.spyOn(apiModule, 'api').mockResolvedValueOnce(authorized)
    if (status === '503') api.mockRejectedValueOnce(new Error('503'))
    else
      api.mockResolvedValueOnce(
        status === 'authorized'
          ? { ...inventory, environments: [authorized] }
          : inventory
      )
    // SSR 没有活跃观察者，强制执行本次库存刷新。
    const invalidate = client.invalidateQueries.bind(client)
    vi.spyOn(client, 'invalidateQueries').mockImplementation((filters) =>
      invalidate({ ...filters, refetchType: 'all' })
    )
    const panel = vi.spyOn(
      await import('./gemini-environments'),
      'GeminiReauthPanel'
    )
    const terminal = geminiHarness.terminal.mockClear()
    geminiHarness.renderDialogs = true
    geminiHarness.keepReauth = true
    geminiHarness.hooks = { values: [], cursor: 0 }
    const render = () => {
      geminiHarness.hooks!.cursor = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <GeminiDetail id='gemini-reauth-1' action='reauth' />
        </QueryClientProvider>
      )
    }
    try {
      expect(render()).toContain('data-gemini-cli-login')
      expect(terminal).toHaveBeenCalledOnce()
      expect(terminal.mock.calls[0][0]).toMatchObject({
        officialLogin: true,
        ticketPath:
          '/api/panel/gemini/environments/gemini-reauth-1/terminal-ticket',
        socketPath:
          '/api/panel/gemini/environments/gemini-reauth-1/terminal/ws',
      })
      panel.mock.calls[0][0].onSubmitRt({ refresh_token: '1//06TestToken' })
      await vi.waitFor(() => expect(api).toHaveBeenCalledTimes(2))
      expect(api.mock.calls[0][1]?.method).toBe('PUT')
      expect(api.mock.calls[1][0]).toBe('/api/panel/gemini')
      expect(client.getQueryState(key)?.status).toBe(
        status === '503' ? 'error' : 'success'
      )
      expect(
        client.getQueryData<GeminiInventory>(key)?.environments[0].auth_state
      ).toBe(status === 'authorized' ? 'authorized' : 'reauth_required')
      expect(render()).not.toContain('data-gemini-reauth-panel')
      client.setQueryData(key, { ...inventory, environments: [authorized] })
      expect(render()).not.toContain('data-gemini-reauth-panel')
      expect(panel).toHaveBeenCalledOnce()
      expect(terminal).toHaveBeenCalledOnce()
    } finally {
      geminiHarness.hooks = null
      geminiHarness.keepReauth = false
      geminiHarness.renderDialogs = false
      panel.mockRestore()
      api.mockRestore()
      client.clear()
    }
  }
)
