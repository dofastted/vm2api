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
    {
      id: 'u2',
      username: 'bob',
      role: 'user',
      concurrency: 0,
      two_factor: false,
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
  inputs: [] as Array<{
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

vi.mock('@/components/ui/input', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/input')>()
  return {
    ...actual,
    Input: (props: React.ComponentProps<typeof actual.Input>) => {
      usersHarness.inputs.push({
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
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      usersHarness.mutations.push({ options, mutateSpy })
      if (!usersHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(usersHarness.pendingPredicate?.(options)),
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
      usersHarness.inputs.length = 0
      usersHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <UsersPage />
        </QueryClientProvider>
      )
    }

    const enterEvent = () => ({
      key: 'Enter',
      preventDefault: vi.fn(),
      nativeEvent: { isComposing: false },
      keyCode: 13,
    })

    const dialogSlice = (html: string) =>
      html.split('data-slot="alert-dialog-content"')[1] || ''

    try {
      // 1. Reset 2FA confirmation + isLoading lock
      renderPage()
      usersHarness.buttonClicks.find((b) => b.label === '重置 2FA')?.onClick?.()
      expect(resetSpy).not.toHaveBeenCalled()

      const twoFaHtml = renderPage()
      const twoFaDialog = usersHarness.confirmDialogs.find(
        (d) => d.title === '重置 alice 的两步验证'
      )
      expect(twoFaDialog?.open).toBe(true)
      expect(dialogSlice(twoFaHtml)).toContain('>重置 2FA<')
      twoFaDialog?.handleConfirm?.()
      expect(resetSpy).toHaveBeenCalledWith('u1')

      usersHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('resetUserTwoFactorRequest')
      resetSpy.mockClear()
      const pendingTwoFaHtml = renderPage()
      const pendingTwoFa = usersHarness.confirmDialogs.find(
        (d) => d.title === '重置 alice 的两步验证'
      )
      expect(pendingTwoFa?.isLoading).toBe(true)
      const twoFaBtns =
        dialogSlice(pendingTwoFaHtml).match(
          /<button\b[^>]*>[\s\S]*?<\/button>/g
        ) || []
      expect(twoFaBtns.find((b) => b.includes('>重置 2FA<'))).toContain(
        'disabled=""'
      )
      pendingTwoFa?.handleConfirm?.()
      pendingTwoFa?.onOpenChange(false)
      expect(resetSpy).not.toHaveBeenCalled()
      renderPage()
      expect(
        usersHarness.confirmDialogs.find(
          (d) => d.title === '重置 alice 的两步验证'
        )?.open
      ).toBe(true)

      // 2. Delete user requires ID gate (empty, wrong, cancel, switch target, match + Enter, isLoading, success clear)
      usersHarness.pendingPredicate = null
      renderPage()
      usersHarness.confirmDialogs
        .find((d) => d.title === '重置 alice 的两步验证')
        ?.onOpenChange(false)
      renderPage()
      usersHarness.buttonClicks.find((b) => b.label === '删除')?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      const delEmptyHtml = renderPage()
      const delDialogEmpty = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除用户 alice'
      )
      expect(delDialogEmpty?.open).toBe(true)
      expect(delDialogEmpty?.disabled).toBe(true)
      expect(delEmptyHtml).toContain('输入用户 ID')
      expect(dialogSlice(delEmptyHtml)).toContain('>删除用户<')
      delDialogEmpty?.handleConfirm?.()
      usersHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).not.toHaveBeenCalled()

      // Wrong ID -> disabled
      usersHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: 'wrong-user' } })
      renderPage()
      const delDialogWrong = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除用户 alice'
      )
      expect(delDialogWrong?.disabled).toBe(true)
      delDialogWrong?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()

      // Cancel clears input, switching to bob starts empty
      delDialogWrong?.onOpenChange(false)
      renderPage()
      usersHarness.buttonClicks
        .filter((b) => b.label === '删除')[1]
        ?.onClick?.()
      renderPage()
      expect(
        usersHarness.confirmDialogs.find((d) => d.title === '删除用户 bob')
          ?.open
      ).toBe(true)
      expect(
        usersHarness.inputs.find((i) => i.ariaLabel === '确认 ID')?.value
      ).toBe('')

      // Match bob's ID ('u2') -> enables confirm and triggers DELETE on Enter
      usersHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: ' u2 ' } })
      renderPage()
      const delDialogMatched = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除用户 bob'
      )
      expect(delDialogMatched?.disabled).toBe(false)
      usersHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).toHaveBeenCalledWith('/api/panel/users/u2', {
        method: 'DELETE',
      })

      // During isLoading, confirm button inside dialog is disabled and blocks re-entry/close
      usersHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('DELETE')
      apiSpy.mockClear()
      const pendingDelHtml = renderPage()
      const pendingDel = usersHarness.confirmDialogs.find(
        (d) => d.title === '删除用户 bob'
      )
      expect(pendingDel?.isLoading).toBe(true)
      const delBtns =
        dialogSlice(pendingDelHtml).match(
          /<button\b[^>]*>[\s\S]*?<\/button>/g
        ) || []
      expect(delBtns.find((b) => b.includes('>删除用户<'))).toContain(
        'disabled=""'
      )
      pendingDel?.handleConfirm?.()
      usersHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).not.toHaveBeenCalled()

      // Success closes dialog and clears input
      usersHarness.pendingPredicate = null
      const delMut = usersHarness.mutations.find((m) =>
        String(m.options.mutationFn).includes('DELETE')
      )
      await delMut?.options.onSuccess?.(
        { ok: true },
        'u2',
        undefined,
        {} as never
      )
      renderPage()
      expect(usersHarness.confirmDialogs.find((d) => d.open)).toBeUndefined()
    } finally {
      usersHarness.hooks = null
      usersHarness.pendingPredicate = null
      resetSpy.mockRestore()
      apiSpy.mockRestore()
      vi.unstubAllGlobals()
      client.clear()
    }
  })
})
