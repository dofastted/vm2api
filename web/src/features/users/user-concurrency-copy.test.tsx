import type { ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'

const usersHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  items: [
    {
      id: 'u1',
      username: 'alice',
      role: 'user',
      concurrency: 0,
      two_factor: true,
    },
  ],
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
  pendingMutationIndex: null as number | null,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!usersHarness.hooks) return actual.useState(initial as never)
      const idx = usersHarness.hooks.cursor++
      if (idx >= usersHarness.hooks.values.length) {
        usersHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        usersHarness.hooks.values[idx],
        (next: unknown) => {
          usersHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  usersHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (usersHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: () => ({
      data: { items: usersHarness.items },
      isLoading: false,
    }),
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const idx = usersHarness.mutations.length
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      usersHarness.mutations.push({ options, mutateSpy })
      if (!usersHarness.hooks) return result
      return {
        ...result,
        isPending: usersHarness.pendingMutationIndex === idx,
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof usersHarness.confirmDialogs)[number]) => {
      usersHarness.confirmDialogs.push(props)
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
      usersHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

describe('user concurrency wording', () => {
  it('names the configured limit rather than a live count', async () => {
    vi.stubGlobal('localStorage', { getItem: () => '', setItem: () => {} })
    try {
      const { UsersPage } = await import('./index')
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <UsersPage />
        </QueryClientProvider>
      )
      expect(html).toContain('用户并发上限')
      expect(html).toContain('不限')
    } finally {
      vi.unstubAllGlobals()
    }
  })
})

describe('users destructive confirmations', () => {
  it('passes isLoading and prevents double submit/dismiss on reset 2FA and delete user ConfirmDialogs', async () => {
    vi.stubGlobal('localStorage', { getItem: () => '', setItem: () => {} })
    const resetSpy = vi
      .spyOn(apiModule, 'resetUserTwoFactorRequest')
      .mockResolvedValue({ ok: true } as never)
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const { UsersPage } = await import('./index')
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    usersHarness.hooks = { values: [], cursor: 0 }

    const renderPage = () => {
      usersHarness.hooks!.cursor = 0
      usersHarness.confirmDialogs.length = 0
      usersHarness.buttonClicks.length = 0
      usersHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <UsersPage />
        </QueryClientProvider>
      )
    }

    try {
      // 1. Reset 2FA confirmation + isLoading lock
      renderPage()
      usersHarness.buttonClicks.find((b) => b.label === '重置 2FA')?.onClick?.()
      expect(resetSpy).not.toHaveBeenCalled()

      renderPage()
      const twoFaDialog = usersHarness.confirmDialogs.find(
        (d) => d.title === '重置 alice 的两步验证'
      )
      expect(twoFaDialog?.open).toBe(true)
      twoFaDialog?.handleConfirm?.()
      expect(resetSpy).toHaveBeenCalledWith('u1')

      // UsersPage mutations: resetTwoFa=0, deleteUser=1
      usersHarness.pendingMutationIndex = 0
      resetSpy.mockClear()
      renderPage()
      const pendingTwoFa = usersHarness.confirmDialogs.find(
        (d) => d.title === '重置 alice 的两步验证'
      )
      expect(pendingTwoFa?.isLoading).toBe(true)
      expect(
        usersHarness.buttonClicks.find((b) => b.label === '重置' && b.disabled)
          ?.disabled
      ).toBe(true)
      pendingTwoFa?.handleConfirm?.()
      pendingTwoFa?.onOpenChange(false)
      expect(resetSpy).not.toHaveBeenCalled()
      // Still open while pending
      renderPage()
      expect(
        usersHarness.confirmDialogs.find(
          (d) => d.title === '重置 alice 的两步验证'
        )?.open
      ).toBe(true)

      // Close 2FA dialog cleanly then test delete user
      usersHarness.pendingMutationIndex = null
      renderPage()
      usersHarness.confirmDialogs
        .find((d) => d.title === '重置 alice 的两步验证')
        ?.onOpenChange(false)
      renderPage()
      usersHarness.buttonClicks.find((b) => b.label === '删除')?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      renderPage()
      const delDialog = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除 alice'
      )
      expect(delDialog?.open).toBe(true)
      delDialog?.handleConfirm?.()
      expect(apiSpy).toHaveBeenCalledWith('/api/panel/users/u1', {
        method: 'DELETE',
      })

      usersHarness.pendingMutationIndex = 1
      apiSpy.mockClear()
      renderPage()
      const pendingDel = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除 alice'
      )
      expect(pendingDel?.isLoading).toBe(true)
      expect(
        usersHarness.buttonClicks.find((b) => b.label === '删除' && b.disabled)
          ?.disabled
      ).toBe(true)
      pendingDel?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()
    } finally {
      usersHarness.hooks = null
      usersHarness.pendingMutationIndex = null
      resetSpy.mockRestore()
      apiSpy.mockRestore()
      vi.unstubAllGlobals()
      client.clear()
    }
  })
})
