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
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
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
      keysHarness.mutations.push({ options, mutateSpy })
      if (!keysHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(keysHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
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
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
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
})

describe('keys destructive confirmations', () => {
  it('requires ConfirmDialog before resetting key quota and disables confirm while isLoading', () => {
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
      keysHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <KeysPage />
        </QueryClientProvider>
      )
    }

    try {
      renderPage()
      const resetTrigger = keysHarness.buttonClicks.find(
        (b) => b.label === '清零'
      )
      expect(resetTrigger).toBeDefined()
      resetTrigger?.onClick?.()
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
    } finally {
      keysHarness.hooks = null
      keysHarness.pendingPredicate = null
      apiSpy.mockRestore()
      client.clear()
    }
  })
})
