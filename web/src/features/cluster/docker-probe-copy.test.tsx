import {
  createElement,
  type ButtonHTMLAttributes,
  type ElementType,
  type ReactNode,
} from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { DirectLinkConfig } from './direct-link-config'
import { DockerTab } from './docker-tab'
import { MachineDetail } from './machine-detail'
import { MachineTable } from './machine-table'
import type { ClusterMachine } from './model'
import {
  CLUSTER_NODES_KEY,
  dockerContainersQueryOptions,
  dockerInfoQueryOptions,
  jsonBody,
} from './queries'

const dockerQueries = {
  clusterNodesKey: CLUSTER_NODES_KEY,
  dockerInfoQueryOptions,
  dockerContainersQueryOptions,
  jsonBody,
}

const clusterMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
  alertDialog: undefined as
    | {
        open?: boolean
        onOpenChange?: (open: boolean) => void
        onEscapeKeyDown?: (e: { preventDefault: () => void }) => void
        cancelDisabled?: boolean
        cancelClick?: () => void
      }
    | undefined,
  menuItems: [] as Array<{
    text: string
    disabled?: boolean
    onSelect?: () => void
  }>,
  apiCalls: [] as Array<{ path: string; method?: string; body?: string }>,
  apiImpl: vi.fn(
    async (_path: string, _init?: RequestInit): Promise<unknown> => ({})
  ),
  toasts: [] as Array<{ kind: 'success' | 'error'; msg: string }>,
  dockerInfo: undefined as unknown,
  dockerContainers: undefined as unknown,
}))

vi.mock('sonner', () => ({
  toast: {
    success: (msg: string) => {
      if (clusterMock.enabled) clusterMock.toasts.push({ kind: 'success', msg })
    },
    error: (msg: string) => {
      if (clusterMock.enabled) clusterMock.toasts.push({ kind: 'error', msg })
    },
  },
}))

vi.mock('@/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/api')>()
  return {
    ...actual,
    api: (path: string, init?: RequestInit) => {
      if (clusterMock.enabled) {
        clusterMock.apiCalls.push({
          path,
          method: init?.method || 'GET',
          body: typeof init?.body === 'string' ? init.body : undefined,
        })
        return clusterMock.apiImpl(path, init)
      }
      return actual.api(path, init)
    },
  }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!clusterMock.enabled) return actual.useState(initial)
      const index = clusterMock.cursor++
      if (index >= clusterMock.values.length) {
        clusterMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        clusterMock.values[index],
        (next: unknown) => {
          clusterMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(clusterMock.values[index])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!clusterMock.enabled) return actual.useRef(initial)
      const index = clusterMock.refCursor++
      clusterMock.refs[index] ??= { current: initial }
      return clusterMock.refs[index]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!clusterMock.enabled) return actual.useEffect(effect)
    },
  }
})

function captureClusterControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (clusterMock.enabled && type === 'button') {
      clusterMock.buttons.push(props as ButtonHTMLAttributes<HTMLButtonElement>)
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureClusterControls(actual.jsx),
    jsxs: captureClusterControls(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureClusterControls(actual.jsxDEV),
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    onOpenChange,
    children,
  }: {
    open?: boolean
    onOpenChange?: (next: boolean) => void
    children?: ReactNode
  }) => {
    if (clusterMock.enabled) {
      clusterMock.alertDialog = {
        ...clusterMock.alertDialog,
        open,
        onOpenChange,
      }
    }
    return open
      ? createElement('div', { 'data-slot': 'alert-dialog' }, children)
      : null
  },
  AlertDialogContent: ({
    children,
    onEscapeKeyDown,
  }: {
    children?: ReactNode
    onEscapeKeyDown?: (e: { preventDefault: () => void }) => void
  }) => {
    if (clusterMock.enabled) {
      clusterMock.alertDialog = { ...clusterMock.alertDialog, onEscapeKeyDown }
    }
    return createElement('div', { role: 'alertdialog' }, children)
  },
  AlertDialogHeader: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) =>
    createElement('h2', null, children),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => {
    if (clusterMock.enabled) {
      clusterMock.alertDialog = {
        ...clusterMock.alertDialog,
        cancelDisabled: disabled,
        cancelClick: () => {
          if (!disabled) clusterMock.alertDialog?.onOpenChange?.(false)
        },
      }
    }
    return createElement('button', { type: 'button', disabled }, children)
  },
}))

vi.mock('@/components/ui/dropdown-menu', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/ui/dropdown-menu')>()
  return {
    ...actual,
    DropdownMenu: ({ children }: { children?: ReactNode }) =>
      createElement('div', { 'data-slot': 'dropdown-menu' }, children),
    DropdownMenuTrigger: ({ children }: { children?: ReactNode }) => children,
    DropdownMenuContent: ({ children }: { children?: ReactNode }) =>
      createElement('div', { role: 'menu' }, children),
    DropdownMenuSeparator: () => null,
    DropdownMenuItem: ({
      children,
      disabled,
      variant,
      onSelect,
    }: {
      children?: ReactNode
      disabled?: boolean
      variant?: string
      onSelect?: () => void
    }) => {
      if (clusterMock.enabled) {
        clusterMock.menuItems.push({
          text: renderToStaticMarkup(createElement('span', null, children)),
          disabled,
          onSelect,
        })
      }
      return createElement(
        'button',
        {
          type: 'button',
          role: 'menuitem',
          'data-variant': variant,
          disabled,
          onClick: onSelect,
        },
        children
      )
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts?: { queryKey?: readonly unknown[] }) => {
      if (!clusterMock.enabled) {
        return { data: undefined, isLoading: false, isError: false }
      }
      const key = opts?.queryKey || []
      if (key.includes('info')) {
        return { data: clusterMock.dockerInfo, isLoading: false, error: null }
      }
      if (key.includes('containers')) {
        return {
          data: clusterMock.dockerContainers,
          isLoading: false,
          error: null,
        }
      }
      return { data: { items: [] }, isLoading: false, error: null }
    },
    useQueryClient: () => ({ invalidateQueries: () => {} }),
    useMutation: (opts: {
      mutationFn: (arg?: unknown) => Promise<unknown>
      onSuccess?: (res: unknown) => void
      onError?: (err: Error) => void
    }) => {
      if (!clusterMock.enabled) return { mutate: () => {}, isPending: false }
      const idx = clusterMock.cursor++
      if (idx >= clusterMock.values.length) {
        clusterMock.values[idx] = false
      }
      const isPending = Boolean(clusterMock.values[idx])
      return {
        isPending,
        mutate: (arg?: unknown) => {
          clusterMock.values[idx] = true
          void Promise.resolve()
            .then(() => opts.mutationFn(arg))
            .then(
              (res) => {
                clusterMock.values[idx] = false
                opts.onSuccess?.(res)
              },
              (err) => {
                clusterMock.values[idx] = false
                opts.onError?.(
                  err instanceof Error ? err : new Error(String(err))
                )
              }
            )
        },
      }
    },
  }
})

describe('Docker probe wording', () => {
  it('keeps a pending health check distinct from unavailable Docker', () => {
    const pending = renderToStaticMarkup(
      <DockerTab
        queries={dockerQueries}
        node={
          {
            id: 'n1',
            platform: 'linux',
            link: { state: 'ready' },
            username: 'root',
          } as never
        }
      />
    )
    expect(pending).toContain('正在检测远端 Docker')
    expect(pending).not.toContain('远端 Docker 不可用')

    const failed = renderToStaticMarkup(
      <DockerTab
        queries={dockerQueries}
        node={
          {
            id: 'n1',
            platform: 'linux',
            link: { state: 'ready' },
            username: 'root',
            health: { docker: { ok: false, error: 'daemon down' } },
          } as never
        }
      />
    )
    expect(failed).toContain('远端 Docker 不可用：daemon down')
    expect(failed).not.toContain('正在检测远端 Docker')
  })

  it('renders ARIA cells, shadcn Tabs, and destructive-outline DirectLink close entry', () => {
    const machine: ClusterMachine = {
      id: 'local',
      name: 'control-host',
      address: '127.0.0.1',
      role: 'local',
      link: 'ok',
      tone: { key: 'ok', cls: 'ok', text: '正常', label: '正常' },
      linkSub: '本机',
      cpu: null,
      mem: null,
      memPressure: null,
      disk: null,
      slots: [],
      capacity: null,
      todayUsd: 0,
    }
    const tableHtml = renderToStaticMarkup(
      <MachineTable
        machines={[machine]}
        selectedId='local'
        onSelect={() => undefined}
      />
    )
    expect(tableHtml).toContain('role="region"')
    expect(tableHtml).toContain('role="cell"')
    expect(tableHtml).toContain('aria-pressed="true"')
    expect(tableHtml).not.toMatch(/role="row"[^>]*tabindex=/i)

    const detailHtml = renderToStaticMarkup(
      <MachineDetail
        machines={[machine]}
        selectedId='local'
        onSelect={() => undefined}
        poolNameOf={() => null}
        canManage
        localDetails={{ rows: [], summary: '', checkedAt: null }}
        localRefresh={{ pending: false, run: () => undefined }}
        onOpenNode={() => undefined}
        onRemove={() => undefined}
        onCreate={() => undefined}
        onMigrate={() => undefined}
      />
    )
    expect(detailHtml).toContain('role="tablist"')
    expect(detailHtml).toContain('role="tab"')
    expect(detailHtml).toContain('role="tabpanel"')

    const directHtml = renderToStaticMarkup(
      <DirectLinkConfig
        node={
          {
            id: 'n1',
            label: 'Node-1',
            host: '203.0.113.10',
            platform: 'linux',
            link: { state: 'ready' },
            direct_link: { address: '203.0.113.10', port: 7790, state: 'ok' },
          } as never
        }
      />
    )
    expect(directHtml).toContain('保存直连配置')
    expect(directHtml).toContain('关闭直连')
    expect(directHtml).toContain('border-destructive/45')
  })

  it('verifies DirectLink close confirmation: open, cancel, pending lock, error retention, and success close', async () => {
    clusterMock.enabled = true
    clusterMock.values = []
    clusterMock.refs = []
    clusterMock.apiCalls = []
    clusterMock.toasts = []

    const node = {
      id: 'n1',
      label: 'Node-1',
      host: '203.0.113.10',
      platform: 'linux',
      link: { state: 'ready' },
      direct_link: { address: '203.0.113.10', port: 7790, state: 'ok' },
    } as never

    const renderDirect = () => {
      clusterMock.cursor = 0
      clusterMock.refCursor = 0
      clusterMock.buttons = []
      clusterMock.alertDialog = undefined
      return renderToStaticMarkup(<DirectLinkConfig node={node} />)
    }
    const flush = async () => {
      for (let i = 0; i < 6; i++) await Promise.resolve()
    }
    const btnWithText = (text: string) =>
      clusterMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          text
        )
      )

    try {
      expect(renderDirect()).not.toContain('role="alertdialog"')

      // 1. 打开确认框但不发 DELETE
      btnWithText('关闭直连')?.onClick?.({} as never)
      const openedHtml = renderDirect()
      expect(openedHtml).toContain('role="alertdialog"')
      expect(openedHtml).toContain('关闭直连通道')
      expect(clusterMock.apiCalls).toHaveLength(0)

      // 2. 取消关闭确认框，依然零请求
      clusterMock.alertDialog?.cancelClick?.()
      expect(renderDirect()).not.toContain('role="alertdialog"')
      expect(clusterMock.apiCalls).toHaveLength(0)

      // 3. 重新打开并确认：进入 pending，屏蔽 Esc 与遮罩关闭，按钮锁定
      btnWithText('关闭直连')?.onClick?.({} as never)
      renderDirect()

      let rejectDel!: (e: Error) => void
      let resolveDel!: () => void
      clusterMock.apiImpl = vi
        .fn()
        .mockImplementationOnce(
          () =>
            new Promise((_res, rej) => {
              rejectDel = rej
            })
        )
        .mockImplementationOnce(
          () =>
            new Promise((res) => {
              resolveDel = () => res({})
            })
        )

      const dialogConfirmBtn = clusterMock.buttons
        .filter((b) =>
          renderToStaticMarkup(
            createElement('span', null, b.children)
          ).includes('关闭直连')
        )
        .pop()
      dialogConfirmBtn?.onClick?.({} as never)
      await Promise.resolve()

      const pendingHtml = renderDirect()
      expect(pendingHtml).toContain('role="alertdialog"')
      expect(clusterMock.apiCalls).toHaveLength(1)
      expect(clusterMock.apiCalls[0]?.method).toBe('DELETE')
      expect(clusterMock.alertDialog?.cancelDisabled).toBe(true)
      const escPrevent = vi.fn()
      clusterMock.alertDialog?.onEscapeKeyDown?.({ preventDefault: escPrevent })
      expect(escPrevent).toHaveBeenCalledTimes(1)
      clusterMock.alertDialog?.onOpenChange?.(false)
      expect(renderDirect()).toContain('role="alertdialog"')

      // 4. 失败后保留原确认框与错误提示，支持原地重试
      rejectDel(new Error('500 gate error'))
      await flush()
      const errHtml = renderDirect()
      expect(errHtml).toContain('role="alertdialog"')
      expect(clusterMock.toasts[clusterMock.toasts.length - 1]).toEqual({
        kind: 'error',
        msg: '500 gate error',
      })

      // 5. 重试成功后关闭确认框
      const retryConfirmBtn = clusterMock.buttons
        .filter((b) =>
          renderToStaticMarkup(
            createElement('span', null, b.children)
          ).includes('关闭直连')
        )
        .pop()
      retryConfirmBtn?.onClick?.({} as never)
      await Promise.resolve()
      resolveDel()
      await flush()
      expect(renderDirect()).not.toContain('role="alertdialog"')
      expect(clusterMock.toasts[clusterMock.toasts.length - 1]?.kind).toBe(
        'success'
      )
    } finally {
      clusterMock.enabled = false
      clusterMock.values = []
      clusterMock.refs = []
      clusterMock.apiCalls = []
      clusterMock.toasts = []
    }
  })

  it('requires confirm for Docker stop/restart, shows name & ID on remove, isolates pending per container, and toasts on success', async () => {
    clusterMock.enabled = true
    clusterMock.values = []
    clusterMock.refs = []
    clusterMock.apiCalls = []
    clusterMock.toasts = []
    clusterMock.dockerInfo = {
      version: '26.0',
      os: 'Debian',
      cpus: 4,
      mem_bytes: 8 * 1024 ** 3,
      running: 2,
      containers: 2,
    }
    clusterMock.dockerContainers = [
      {
        id: '1234567890abcdef',
        name: 'kin-01',
        vm_id: 'vm-01',
        role: 'vm',
        image: 'kin:latest',
        state: 'running',
        status: 'Up 1h',
        ports: [],
      },
      {
        id: 'fedcba9876543210',
        name: 'kin-02',
        vm_id: 'vm-02',
        role: 'vm',
        image: 'kin:latest',
        state: 'running',
        status: 'Up 1h',
        ports: [],
      },
    ]

    const node = {
      id: 'n1',
      platform: 'linux',
      link: { state: 'ready' },
      username: 'root',
      health: { docker: { ok: true } },
    } as never

    const renderDocker = () => {
      clusterMock.cursor = 0
      clusterMock.refCursor = 0
      clusterMock.buttons = []
      clusterMock.menuItems = []
      clusterMock.alertDialog = undefined
      return renderToStaticMarkup(
        <DockerTab node={node} queries={dockerQueries} />
      )
    }
    const flush = async () => {
      for (let i = 0; i < 6; i++) await Promise.resolve()
    }

    try {
      const baseHtml = renderDocker()
      expect(baseHtml).toContain('停止容器')
      expect(
        clusterMock.menuItems.some((m) => m.text.includes('重启容器'))
      ).toBe(true)
      expect(
        clusterMock.menuItems.some((m) => m.text.includes('删除容器'))
      ).toBe(true)

      // 重启与停止都必须先弹出确认框，不直接发 POST
      clusterMock.menuItems[0]?.onSelect?.()
      const restartConfirmHtml = renderDocker()
      expect(restartConfirmHtml).toContain('重启容器 · kin-01')
      expect(restartConfirmHtml).toContain('1234567890ab')
      expect(clusterMock.apiCalls).toHaveLength(0)

      clusterMock.alertDialog?.onOpenChange?.(false)
      renderDocker()

      // 删除确认显示容器名称与 12 位 ID
      clusterMock.menuItems[1]?.onSelect?.()
      const removeConfirmHtml = renderDocker()
      expect(removeConfirmHtml).toContain('删除容器 · kin-01')
      expect(removeConfirmHtml).toContain('1234567890ab')
      clusterMock.alertDialog?.onOpenChange?.(false)
      renderDocker()

      // 停止 kin-01：先开确认再发 POST，pending 期间 kin-02 不被锁住
      const stopBtn1 = clusterMock.buttons.find(
        (b) => b['aria-label'] === '停止容器 kin-01'
      )
      stopBtn1?.onClick?.({} as never)
      const stopConfirmHtml = renderDocker()
      expect(stopConfirmHtml).toContain('停止容器 · kin-01')
      expect(clusterMock.apiCalls).toHaveLength(0)

      let resolveStop!: () => void
      clusterMock.apiImpl = vi.fn(
        () =>
          new Promise((res) => {
            resolveStop = () => res({})
          })
      )
      const confirmBtn = clusterMock.buttons
        .filter((b) =>
          renderToStaticMarkup(
            createElement('span', null, b.children)
          ).includes('停止容器')
        )
        .pop()
      confirmBtn?.onClick?.({} as never)

      renderDocker()
      expect(clusterMock.apiCalls).toHaveLength(1)
      expect(clusterMock.apiCalls[0]?.path).toContain('1234567890abcdef/stop')
      expect(
        clusterMock.buttons.find((b) => b['aria-label'] === '停止容器 kin-01')
          ?.disabled
      ).toBe(true)
      expect(
        clusterMock.buttons.find((b) => b['aria-label'] === '停止容器 kin-02')
          ?.disabled
      ).toBe(false)

      resolveStop()
      await flush()
      renderDocker()
      expect(clusterMock.toasts[clusterMock.toasts.length - 1]).toEqual({
        kind: 'success',
        msg: '已停止容器「kin-01」',
      })
    } finally {
      clusterMock.enabled = false
      clusterMock.values = []
      clusterMock.refs = []
      clusterMock.apiCalls = []
      clusterMock.toasts = []
      clusterMock.dockerInfo = undefined
      clusterMock.dockerContainers = undefined
    }
  })
})
