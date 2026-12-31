import { type ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { shanghaiDay } from '../vm/vm-stats-model'
import { KeysPage } from './index'
import { KeyRevealDialog } from './key-reveal-dialog'
import { KeyStatsDialog } from './key-stats-dialog'
import { keyStatsQueryOptions } from './queries'

const keysHarness = vi.hoisted(() => ({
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
  menuItems: [] as Array<{
    label: string
    ariaLabel?: string
    onSelect?: () => void
    disabled?: boolean
    variant?: string
  }>,
  buttonClicks: [] as Array<{
    label: string
    ariaLabel?: string
    onClick?: () => void
    disabled?: boolean
    loading?: boolean
  }>,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  pendingPredicate: null as
    | null
    | ((opts: UseMutationOptions<unknown, Error, unknown, unknown>) => boolean),
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!keysHarness.hooks) return actual.useState(initial as never)
      const idx = keysHarness.hooks.cursor++
      if (idx >= keysHarness.hooks.values.length) {
        keysHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        keysHarness.hooks.values[idx],
        (next: unknown) => {
          keysHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  keysHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (keysHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      const mutateAsyncSpy = vi.fn(async (vars: unknown) => {
        try {
          return await options.mutationFn?.(vars, {} as never)
        } finally {
          await options.onSettled?.(
            undefined,
            null,
            vars,
            undefined,
            {} as never
          )
        }
      })
      keysHarness.mutations.push({ options, mutateSpy })
      if (!keysHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(keysHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
        mutateAsync: mutateAsyncSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof keysHarness.confirmDialogs)[number]) => {
      keysHarness.confirmDialogs.push(props)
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
      keysHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        ariaLabel: props['aria-label'],
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
        loading: props.loading,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@/components/ui/dropdown-menu', () => {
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
    DropdownMenu: ({ children }: { children?: ReactNode }) => <>{children}</>,
    DropdownMenuTrigger: ({ children }: { children?: ReactNode }) => (
      <>{children}</>
    ),
    DropdownMenuContent: ({ children }: { children?: ReactNode }) => (
      <div>{children}</div>
    ),
    DropdownMenuSeparator: () => <hr />,
    DropdownMenuItem: ({
      children,
      onSelect,
      disabled,
      variant,
      'aria-label': ariaLabel,
    }: {
      children?: ReactNode
      onSelect?: () => void
      disabled?: boolean
      variant?: string
      'aria-label'?: string
    }) => {
      keysHarness.menuItems.push({
        label: textOf(children).trim(),
        ariaLabel,
        onSelect,
        disabled,
        variant,
      })
      return (
        <button type='button' disabled={disabled} aria-label={ariaLabel}>
          {children}
        </button>
      )
    },
  }
})

vi.mock('@/components/ui/dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/components/ui/dialog')>()),
  DialogContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

async function render(requests: number, errors: number) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const usage = {
    days: 30,
    since: null,
    history: [
      {
        day: shanghaiDay(Date.now()),
        requests,
        errors,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        total_cost: 0,
        duration_ms_sum: 0,
        duration_n: 0,
      },
    ],
    models: [],
    endpoints: [],
    vms: [],
  }
  await client.prefetchQuery({
    ...keyStatsQueryOptions('key-1'),
    queryFn: async () => ({ usage_stats: usage }),
  })
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <KeyStatsDialog
        item={{ id: 'key-1', name: 'Key' } as never}
        vms={[]}
        onOpenChange={() => undefined}
      />
    </QueryClientProvider>
  )
}

describe('key zero request wording', () => {
  it('renders the production key dialog states', async () => {
    expect(await render(0, 0)).toContain('此期间无请求')
    expect(await render(3, 0)).toContain('全部成功')
    expect(await render(3, 1)).toContain('含 1 次失败')
  })

  it('shows ready-to-copy client commands with the created key in KeyRevealDialog', () => {
    vi.stubGlobal('location', { origin: 'https://gw.example.test' })
    keysHarness.hooks = { values: [], cursor: 0 }
    const renderReveal = (tab: 'claude' | 'codex' | 'curl') => {
      keysHarness.hooks!.values = [tab, false]
      keysHarness.hooks!.cursor = 0
      return renderToStaticMarkup(
        <KeyRevealDialog
          value={{
            title: '密钥已创建',
            name: '办公机',
            key: 'sk-vm-ready-key-1234',
          }}
          onClose={() => undefined}
        />
      )
    }
    try {
      const claudeHtml = renderReveal('claude')
      expect(claudeHtml).toContain('立即接入')
      expect(claudeHtml).toContain('ANTHROPIC_BASE_URL=https://gw.example.test')
      expect(claudeHtml).toContain('ANTHROPIC_AUTH_TOKEN=sk-vm-ready-key-1234')
      expect(claudeHtml).toContain('复制接入命令')
      expect(claudeHtml).toContain('去日志看请求')

      const codexHtml = renderReveal('codex')
      expect(codexHtml).toContain('~/.codex/config.toml')
      expect(codexHtml).toContain('model_provider = &quot;vm2api&quot;')
      expect(codexHtml).toContain(
        'base_url = &quot;https://gw.example.test/v1&quot;'
      )
      expect(codexHtml).toContain('env_key = &quot;VM2API_KEY&quot;')
      expect(codexHtml).toContain('wire_api = &quot;responses&quot;')
      expect(codexHtml).toContain('export VM2API_KEY=sk-vm-ready-key-1234')

      const curlHtml = renderReveal('curl')
      expect(curlHtml).toContain('Authorization: Bearer sk-vm-ready-key-1234')
      expect(curlHtml).toContain(
        '&quot;model&quot;: &quot;claude-sonnet-5&quot;'
      )
    } finally {
      keysHarness.hooks = null
      vi.unstubAllGlobals()
    }
  })
})

describe('keys destructive confirmations', () => {
  it('requires ConfirmDialog before resetting key quota and disables confirm while isLoading', async () => {
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'api-keys'], {
      keys: [
        {
          id: 'key-1',
          name: 'Prod Key',
          status: 'active',
          category: 'all',
          requests: 12,
          revealable: true,
        },
        {
          id: 'key-2',
          name: 'Staging Key',
          status: 'active',
          category: 'all',
          requests: 3,
          revealable: true,
        },
        {
          id: 'key-3',
          name: 'Backup Key',
          status: 'active',
          category: 'all',
          requests: 5,
          revealable: false,
        },
      ],
    })
    client.setQueryData(['panel', 'vms'], { items: [] })
    client.setQueryData(['panel', 'scheduler-pools'], [])
    keysHarness.hooks = { values: [], cursor: 0 }

    const renderPage = () => {
      keysHarness.hooks!.cursor = 0
      keysHarness.confirmDialogs.length = 0
      keysHarness.buttonClicks.length = 0
      keysHarness.menuItems.length = 0
      keysHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <KeysPage />
        </QueryClientProvider>
      )
    }

    try {
      const initialHtml = renderPage()
      expect(initialHtml).toContain('aria-label="API 密钥列表"')
      expect(initialHtml).toContain('<span class="sr-only">操作</span>')
      expect(initialHtml).toContain('aria-label="复制密钥 Prod Key"')
      expect(initialHtml).toContain('aria-label="编辑密钥 Prod Key"')
      expect(initialHtml).toContain('aria-label="更多操作 Prod Key"')
      expect(initialHtml).toContain('aria-label="换新密钥 Backup Key"')

      const resetTrigger = keysHarness.menuItems.find(
        (m) => m.ariaLabel === '清零密钥 Prod Key 配额'
      )
      expect(resetTrigger).toBeDefined()
      expect(resetTrigger?.variant).toBe('destructive')
      resetTrigger?.onSelect?.()
      expect(apiSpy).not.toHaveBeenCalled()

      const openHtml = renderPage()
      const resetDialog = keysHarness.confirmDialogs.find(
        (d) => d.title === '清零密钥配额'
      )
      expect(resetDialog?.open).toBe(true)
      expect(String(resetDialog?.desc)).toContain('Prod Key')
      expect(String(resetDialog?.desc)).toContain('恢复可用')
      expect(String(resetDialog?.desc)).not.toContain('重新计费')
      expect(openHtml).toContain('清零密钥配额')
      expect(
        openHtml.split('data-slot="alert-dialog-content"')[1] || ''
      ).toContain('>清零配额<')

      resetDialog?.handleConfirm?.()
      expect(apiSpy).toHaveBeenCalledWith(
        '/api/panel/api-keys/key-1/reset-quota',
        { method: 'POST' }
      )

      keysHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('reset-quota')
      apiSpy.mockClear()
      const pendingHtml = renderPage()
      const pendingDialog = keysHarness.confirmDialogs.find(
        (d) => d.title === '清零密钥配额'
      )
      expect(pendingDialog?.isLoading).toBe(true)
      const dialogBtns =
        (pendingHtml.split('data-slot="alert-dialog-content"')[1] || '').match(
          /<button\b[^>]*>[\s\S]*?<\/button>/g
        ) || []
      expect(dialogBtns.find((b) => b.includes('>清零配额<'))).toContain(
        'disabled=""'
      )
      pendingDialog?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()

      // Per-row pending on key-1 (reset-quota) keeps key-1 locked while key-3 remains enabled
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Prod Key'
        )?.disabled
      ).toBe(true)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Backup Key'
        )?.disabled
      ).toBe(false)

      // Settle key-1 reset-quota normally, then test concurrent key-1 + key-2 copy with out-of-order completion
      keysHarness.pendingPredicate = null
      const resetMut = keysHarness.mutations.find((m) =>
        String(m.options.mutationFn).includes('reset-quota')
      )
      await resetMut?.options.onSuccess?.(
        { ok: true },
        'key-1',
        undefined,
        {} as never
      )
      resetMut?.options.onSettled?.(
        { ok: true },
        null,
        'key-1',
        undefined,
        {} as never
      )
      renderPage()

      const deferred = () => {
        let resolve!: (v: unknown) => void
        const promise = new Promise((r) => {
          resolve = r
        })
        return { promise, resolve }
      }
      const d1 = deferred()
      const d2 = deferred()
      apiSpy.mockImplementation((url: string) => {
        if (url.includes('key-1/reveal')) return d1.promise as never
        if (url.includes('key-2/reveal')) return d2.promise as never
        return Promise.resolve({ ok: true }) as never
      })

      // Trigger concurrent copy on key-1 (A) and key-2 (B) while key-3 (C) stays idle
      keysHarness.buttonClicks
        .find((b) => b.ariaLabel === '复制密钥 Prod Key')
        ?.onClick?.()
      keysHarness.buttonClicks
        .find((b) => b.ariaLabel === '复制密钥 Staging Key')
        ?.onClick?.()
      renderPage()

      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Prod Key'
        )?.disabled
      ).toBe(true)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '复制密钥 Prod Key'
        )?.loading
      ).toBe(true)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Staging Key'
        )?.disabled
      ).toBe(true)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Backup Key'
        )?.disabled
      ).toBe(false)

      // Complete B (key-2) BEFORE A (key-1): B unlocks, C stays unlocked, A stays locked
      d2.resolve({ key: 'sk-vm-staging' })
      await new Promise((r) => setTimeout(r, 0))
      await new Promise((r) => setTimeout(r, 0))
      renderPage()

      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Staging Key'
        )?.disabled
      ).toBe(false)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Backup Key'
        )?.disabled
      ).toBe(false)
      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Prod Key'
        )?.disabled
      ).toBe(true)

      // Complete A (key-1): A unlocks
      d1.resolve({ key: 'sk-vm-prod' })
      await new Promise((r) => setTimeout(r, 0))
      await new Promise((r) => setTimeout(r, 0))
      renderPage()

      expect(
        keysHarness.buttonClicks.find(
          (b) => b.ariaLabel === '编辑密钥 Prod Key'
        )?.disabled
      ).toBe(false)
    } finally {
      keysHarness.hooks = null
      keysHarness.pendingPredicate = null
      apiSpy.mockRestore()
      client.clear()
    }
  })
})
