import { type ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { VmDetailBody, VmDetailPage } from './detail-page'
import { VmListPage } from './list-page'
import {
  officialCcBootstrapQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
} from './queries'

const recordedQueries = vi.hoisted(
  () =>
    [] as Array<{ queryKey?: readonly unknown[]; refetchInterval?: unknown }>
)

const detailHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    confirmText?: ReactNode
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
    ariaLabel?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
  }>,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  pendingPredicate: null as
    | null
    | ((
        options: UseMutationOptions<unknown, Error, unknown, unknown>
      ) => boolean),
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!detailHarness.hooks) return actual.useState(initial as never)
      const idx = detailHarness.hooks.cursor++
      if (idx >= detailHarness.hooks.values.length) {
        detailHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        detailHarness.hooks.values[idx],
        (next: unknown) => {
          detailHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  detailHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (detailHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: ((opts: {
      queryKey?: readonly unknown[]
      refetchInterval?: unknown
    }) => {
      recordedQueries.push(opts)
      return actual.useQuery(opts as never)
    }) as typeof actual.useQuery,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      detailHarness.mutations.push({ options, mutateSpy })
      if (!detailHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(detailHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof detailHarness.confirmDialogs)[number]) => {
      detailHarness.confirmDialogs.push(props)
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
  AlertDialogTrigger: ({ children }: { children?: ReactNode }) => (
    <>{children}</>
  ),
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
  AlertDialogAction: ({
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
      detailHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@/components/ui/input', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/input')>()
  return {
    ...actual,
    Input: (props: React.ComponentProps<typeof actual.Input>) => {
      detailHarness.inputs.push({
        ariaLabel: props['aria-label'],
        value: props.value,
        onChange: props.onChange as unknown as
          ((e: { target: { value: string } }) => void) | undefined,
      })
      return actual.Input(props)
    },
  }
})

vi.mock('@/lib/api', () => ({ api: vi.fn(), isApiError: () => false }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
  useParams: () => ({ id: 'vm-01' }),
}))
vi.mock('@/features/vm/create-vm-dialog', () => ({
  CreateVmDialog: () => null,
}))
vi.mock('@/features/vm/use-pool-seat-stream', () => ({
  usePoolSeatStream: () => undefined,
}))
vi.mock('@/features/vm/use-vm-test-chat', () => ({
  useVmTestChat: () => ({}),
}))
vi.mock('@/components/ui/select', () => ({
  Select: ({ children }: { children?: ReactNode }) => <>{children}</>,
  SelectTrigger: ({ children }: { children?: ReactNode }) => (
    <button type='button'>{children}</button>
  ),
  SelectValue: () => null,
  SelectContent: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  SelectItem: ({ children }: { children?: ReactNode }) => (
    <div role='option'>{children}</div>
  ),
}))

describe('VM today sort wording and query convergence', () => {
  beforeEach(() => {
    recordedQueries.length = 0
  })

  it('names the Shanghai-calendar sort as Beijing time and does not poll /usage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [
        {
          id: 'vm-01',
          today_tokens: 1500,
          today_input_tokens: 100,
          today_cache_read_tokens: 900,
          today_cache_creation_tokens: 200,
        },
      ],
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )

    expect(html).toContain('今日花费 · 北京时间')
    expect(html).not.toContain('>今日花费<')
    expect(html).toContain('全周期总消耗')
    expect(html).not.toContain('7 天窗口费用')
    expect(html).not.toContain('7D 费用')
    expect(client.getQueryCache().find({ queryKey: ['panel', 'usage'] })).toBe(
      undefined
    )
  })

  it('uses non-polling vms list instead of dashboard polling on VmDetailPage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailPage />
      </QueryClientProvider>
    )

    expect(
      client.getQueryCache().find({ queryKey: ['panel', 'dashboard'] })
    ).toBe(undefined)
    const vmsQuery = client.getQueryCache().find({ queryKey: ['panel', 'vms'] })
    expect(vmsQuery).toBeDefined()
    expect(vmsQuery?.observers[0]?.options.refetchInterval).toBeUndefined()
  })

  it('polls VmDetailBody seed tab queries at 4s instead of 2s', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='seed' onTabChange={() => {}} />
      </QueryClientProvider>
    )

    const findQuery = (key: readonly unknown[]) =>
      recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(key)
      )

    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(4_000)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(4_000)
    expect(
      findQuery(vmSeedUploadLogQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(false)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)
  })

  it('unifies official-cc-bootstrap queryKey under panel/vm/:id/official-cc', () => {
    expect(officialCcBootstrapQueryOptions('vm-01').queryKey).toEqual([
      'panel',
      'vm',
      'vm-01',
      'official-cc',
    ])
  })

  // #4052 (@dumplin233): the desktop tab follows the server's capability, so a
  // Docker-backed GPT slot can host a companion. A GPT slot on host runtime —
  // and an older server that sends no `desktop_supported` at all — must keep
  // the tab hidden rather than offering an entry that 409s `no_container`.
  it('shows the desktop tab for a GPT slot only when the server reports support', () => {
    const renderTabs = (detail: Record<string, unknown>) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      client.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-01', name: 'slot-01' }],
      })
      client.setQueryData(['panel', 'vm', 'vm-01'], detail)
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }
    const gpt = { id: 'vm-01', name: 'slot-01', platform: 'openai' }

    // Docker-backed GPT slot, server says supported -> tab is offered.
    expect(renderTabs({ vm: gpt, desktop_supported: true })).toContain('桌面')
    // Host-runtime GPT slot, server says unsupported -> no tab.
    expect(renderTabs({ vm: gpt, desktop_supported: false })).not.toContain(
      '桌面'
    )
    // Older server omits the field -> fall back to the pre-#4052 rule.
    expect(renderTabs({ vm: gpt })).not.toContain('桌面')
    expect(
      renderTabs({
        vm: { id: 'vm-01', name: 'slot-01', platform: 'anthropic' },
      })
    ).toContain('桌面')
  })

  it('requires typing the slot ID before deleting from VmDetailBody and disables confirm while isLoading', () => {
    const apiMock = vi.mocked(api)
    apiMock.mockReset()
    apiMock.mockResolvedValue({ ok: true })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })
    detailHarness.hooks = { values: [], cursor: 0 }

    const renderOps = () => {
      detailHarness.hooks!.cursor = 0
      detailHarness.confirmDialogs.length = 0
      detailHarness.buttonClicks.length = 0
      detailHarness.inputs.length = 0
      detailHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='ops' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }

    try {
      renderOps()
      const deleteTrigger = detailHarness.buttonClicks.find(
        (b) => b.label === '删除此实例'
      )
      expect(deleteTrigger).toBeDefined()
      deleteTrigger?.onClick?.()
      expect(apiMock).not.toHaveBeenCalled()

      renderOps()
      const dialogBeforeId = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
      )
      expect(dialogBeforeId?.open).toBe(true)
      expect(dialogBeforeId?.disabled).toBe(true)
      dialogBeforeId?.handleConfirm?.()
      expect(apiMock).not.toHaveBeenCalled()

      // Typing a mismatched ID keeps confirm disabled
      const idInput = detailHarness.inputs.find(
        (i) => i.ariaLabel === '确认 ID'
      )
      expect(idInput).toBeDefined()
      idInput?.onChange?.({ target: { value: 'wrong-id' } })
      renderOps()
      expect(
        detailHarness.confirmDialogs.find((d) => d.title === '删除 vm-01')
          ?.disabled
      ).toBe(true)

      // Typing the exact slot ID enables confirm and triggers DELETE on confirm
      detailHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: 'vm-01' } })
      renderOps()
      const dialogAfterId = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
      )
      expect(dialogAfterId?.confirmText).toBe('删除槽位')
      expect(dialogAfterId?.disabled).toBe(false)
      dialogAfterId?.handleConfirm?.()
      expect(apiMock).toHaveBeenCalledWith('/api/panel/vms/vm-01', {
        method: 'DELETE',
      })

      detailHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('vmDeletePath')
      apiMock.mockClear()
      const pendingHtml = renderOps()
      const pendingDialog = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
      )
      expect(pendingDialog?.isLoading).toBe(true)
      const dialogHtml =
        pendingHtml.split('data-slot="alert-dialog-content"')[1] ?? ''
      expect(dialogHtml).toContain('disabled=""')
      expect(dialogHtml).toContain('删除槽位')
      pendingDialog?.handleConfirm?.()
      expect(apiMock).not.toHaveBeenCalled()
    } finally {
      detailHarness.hooks = null
      detailHarness.pendingPredicate = null
      client.clear()
    }
  })
})
