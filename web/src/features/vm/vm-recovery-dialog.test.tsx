import type { ReactElement, ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
} from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { vmDiagnoseQueryOptions } from './use-vm-recovery'
import type { Diagnosis } from './vm-recovery-types'

const apiMock = vi.fn()
const toastSuccess = vi.fn()
const toastError = vi.fn()

vi.mock('@/lib/api', async () => {
  const actual = await vi.importActual<typeof import('@/lib/api')>('@/lib/api')
  return {
    ...actual,
    api: (...args: unknown[]) => apiMock(...args),
  }
})

vi.mock('sonner', () => ({
  toast: {
    success: (...args: unknown[]) => toastSuccess(...args),
    error: (...args: unknown[]) => toastError(...args),
  },
}))

vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({ open, children }: { open: boolean; children: ReactNode }) =>
    open ? <div data-testid='dialog'>{children}</div> : null,
  DialogContent: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogDescription: ({ children }: { children: ReactNode }) => (
    <p>{children}</p>
  ),
  DialogFooter: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogHeader: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
}))

afterEach(() => {
  apiMock.mockReset()
  toastSuccess.mockReset()
  toastError.mockReset()
  vi.resetModules()
  vi.doUnmock('react')
  vi.doUnmock('@tanstack/react-query')
})

function findButtonByText(
  node: ReactNode,
  label: string
): ReactElement<{ onClick?: () => void }> {
  const stack: ReactNode[] = [node]
  while (stack.length > 0) {
    const cur = stack.pop()
    if (!cur || typeof cur !== 'object') continue
    if (Array.isArray(cur)) {
      stack.push(...cur)
      continue
    }
    const el = cur as ReactElement<Record<string, unknown>>
    if (
      typeof el.props?.onClick === 'function' &&
      JSON.stringify(el.props?.children).includes(label)
    ) {
      return el as ReactElement<{ onClick?: () => void }>
    }
    if (el.props?.children) stack.push(el.props.children as ReactNode)
  }
  throw new Error(`button not found: ${label}`)
}

async function setupDialogHarness() {
  vi.resetModules()
  const actualReact = await vi.importActual<typeof import('react')>('react')
  const actualQuery = await vi.importActual<
    typeof import('@tanstack/react-query')
  >('@tanstack/react-query')

  let reportState: unknown = null
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false },
      mutations: { retry: false },
    },
  })

  let mutationFnRef: ((id: string) => Promise<unknown>) | null = null
  let onSuccessRef: ((data: unknown) => Promise<void> | void) | null = null

  vi.doMock('react', () => ({
    ...actualReact,
    useState: (initial: unknown) => {
      if (reportState === null && initial !== null) reportState = initial
      return [
        reportState,
        (next: unknown) => {
          reportState =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(reportState)
              : next
        },
      ] as const
    },
    useEffect: () => {},
  }))

  vi.doMock('@tanstack/react-query', () => ({
    ...actualQuery,
    useQueryClient: () => client,
    useQuery: (opts: { queryKey: readonly unknown[] }) => ({
      data: client.getQueryData(opts.queryKey),
      isLoading: false,
      isFetching: false,
      isError: false,
      error: null,
      refetch: () => client.fetchQuery(opts as never),
    }),
    useMutation: (opts: {
      mutationFn: (id: string) => Promise<unknown>
      onSuccess?: (data: unknown) => Promise<void> | void
    }) => {
      mutationFnRef = opts.mutationFn
      onSuccessRef = opts.onSuccess ?? null
      return {
        isPending: false,
        mutate: (id: string) => {
          void (async () => {
            const res = await mutationFnRef!(id)
            if (onSuccessRef) await onSuccessRef(res)
          })()
        },
      }
    },
  }))

  const { VmRecoveryDialog } = await import('./vm-recovery-dialog')
  const vm = { id: 'vm-01', name: 'Slot 01', platform: 'openai' } as Vm

  return {
    client,
    vm,
    renderTree: () =>
      VmRecoveryDialog({
        vm,
        open: true,
        onOpenChange: vi.fn(),
      }),
    renderHtml: () =>
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmRecoveryDialog vm={vm} open onOpenChange={vi.fn()} />
        </QueryClientProvider>
      ),
  }
}

describe('VmRecoveryDialog', () => {
  it('renders without crashing and refetches diagnose when /recover returns a summary diagnosis without checks', async () => {
    const h = await setupDialogHarness()
    const initialDiagnosis: Diagnosis = {
      vm_id: 'vm-01',
      checked_at: '2026-12-23T00:00:00.000Z',
      ok: false,
      engine: 'codex',
      placement: 'local',
      first_failure: 'kernel',
      checks: [
        {
          id: 'kernel',
          label: '内核',
          status: 'error',
          code: 'codex_account_unregistered',
          message: '共享 Codex 内核未注册该槽位',
        },
      ],
    }
    const refreshedDiagnosis: Diagnosis = {
      vm_id: 'vm-01',
      checked_at: '2026-12-23T00:00:02.000Z',
      ok: true,
      engine: 'codex',
      placement: 'local',
      first_failure: null,
      checks: [
        {
          id: 'identity',
          label: '槽位身份',
          status: 'ok',
          code: null,
          message: '宿主机 Codex 身份已初始化',
        },
        {
          id: 'kernel',
          label: '内核',
          status: 'ok',
          code: null,
          message: '内核在线',
        },
      ],
    }

    h.client.setQueryData(
      vmDiagnoseQueryOptions('vm-01').queryKey,
      initialDiagnosis
    )

    apiMock.mockImplementation((path: string) => {
      if (path === '/api/panel/vms/vm-01/recover') {
        return Promise.resolve({
          vm_id: 'vm-01',
          ok: true,
          duration_ms: 1532,
          steps: [
            {
              id: 'stop',
              label: '关机',
              ok: true,
              code: null,
              message: '已关机',
              ms: 12,
            },
            {
              id: 'start',
              label: '开机',
              ok: true,
              code: null,
              message: '已开机，内核就绪',
              ms: 1520,
            },
          ],
          diagnosis: {
            ok: true,
            first_failure: null,
          },
        })
      }
      if (path === '/api/panel/vms/vm-01/diagnose') {
        return Promise.resolve(refreshedDiagnosis)
      }
      return Promise.resolve({})
    })

    const observer = new QueryObserver(
      h.client,
      vmDiagnoseQueryOptions('vm-01')
    )
    const unsubscribe = observer.subscribe(() => {})

    try {
      findButtonByText(h.renderTree(), '恢复服务（关机→开机）').props.onClick!()
      await vi.waitFor(() =>
        expect(toastSuccess).toHaveBeenCalledWith('服务已恢复 · 1532ms')
      )

      const cached = h.client.getQueryData<Diagnosis>(
        vmDiagnoseQueryOptions('vm-01').queryKey
      )
      expect(Array.isArray(cached?.checks)).toBe(true)
      expect(cached?.ok).toBe(true)

      const html = h.renderHtml()
      expect(html).toContain('1532ms')
      expect(html).toContain('已开机，内核就绪')
      expect(html).toContain('内核在线')
    } finally {
      unsubscribe()
    }
  })

  it('stores full diagnosis directly in query cache when /recover returns checks', async () => {
    const h = await setupDialogHarness()
    const fullDiagnosis: Diagnosis = {
      vm_id: 'vm-01',
      checked_at: '2026-12-23T00:00:03.000Z',
      ok: true,
      engine: 'codex',
      placement: 'local',
      first_failure: null,
      checks: [
        {
          id: 'record',
          label: '槽位状态',
          status: 'ok',
          code: null,
          message: '记录为运行中',
        },
        {
          id: 'kernel',
          label: '内核',
          status: 'ok',
          code: null,
          message: '内核在线',
        },
      ],
    }

    apiMock.mockImplementation((path: string) => {
      if (path === '/api/panel/vms/vm-01/recover') {
        return Promise.resolve({
          vm_id: 'vm-01',
          ok: true,
          duration_ms: 480,
          steps: [
            {
              id: 'start',
              label: '开机',
              ok: true,
              code: null,
              message: '已开机，内核就绪',
              ms: 480,
            },
          ],
          diagnosis: fullDiagnosis,
        })
      }
      return Promise.resolve({})
    })

    findButtonByText(h.renderTree(), '恢复服务（关机→开机）').props.onClick!()
    await vi.waitFor(() =>
      expect(toastSuccess).toHaveBeenCalledWith('服务已恢复 · 480ms')
    )

    expect(
      apiMock.mock.calls.some(([p]) => p === '/api/panel/vms/vm-01/diagnose')
    ).toBe(false)
    expect(
      h.client.getQueryData(vmDiagnoseQueryOptions('vm-01').queryKey)
    ).toEqual(fullDiagnosis)

    const html = h.renderHtml()
    expect(html).toContain('记录为运行中')
    expect(html).toContain('480ms')
  })
})
