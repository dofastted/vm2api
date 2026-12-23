import type { ReactNode } from 'react'
import {
  MutationObserver,
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  type UseMutationOptions,
} from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { setSession } from '@/lib/session'
import { vmDiagnoseQueryOptions } from './use-vm-recovery'
import { VmRecoveryDialog } from './vm-recovery-dialog'
import {
  firstRecoverFailure,
  hasDiagnosisChecks,
  type Diagnosis,
  type RecoverReport,
} from './vm-recovery-types'

const captured = vi.hoisted(() => ({
  mutation: null as UseMutationOptions<RecoverReport, Error, string> | null,
  success: vi.fn(),
  error: vi.fn(),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useMutation: (
      options: UseMutationOptions<RecoverReport, Error, string>
    ) => {
      captured.mutation = options
      return actual.useMutation(options)
    },
  }
})

vi.mock('sonner', () => ({
  toast: { success: captured.success, error: captured.error },
}))

// Render the dialog body without a DOM portal; keep the recovery component and
// React Query cache real so a partial post-recovery sample reaches its consumer.
vi.mock('@/components/ui/dialog', () => {
  const Element = ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  )
  return {
    Dialog: Element,
    DialogContent: Element,
    DialogDescription: Element,
    DialogFooter: Element,
    DialogHeader: Element,
    DialogTitle: Element,
  }
})

describe('recovery diagnosis rendering', () => {
  afterEach(() => {
    vi.unstubAllGlobals()
    vi.clearAllMocks()
  })

  it.each([{ ok: true }, { ok: false }, { ok: true, checks: null }])(
    'does not crash when reopening after a minimal Rust recovery diagnosis: %j',
    (diagnosis) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false, staleTime: Infinity } },
      })
      const vm = { id: 'vm-a', platform: 'openai', status: 'running' } as Vm
      // SlotRuntime::diagnose currently returns raw: { ok }. The recovery
      // mutation writes that value to this shared diagnosis cache.
      client.setQueryData(['panel', 'vm', vm.id, 'diagnose'], diagnosis)
      try {
        const html = renderToStaticMarkup(
          <QueryClientProvider client={client}>
            <VmRecoveryDialog vm={vm} open onOpenChange={() => {}} />
          </QueryClientProvider>
        )
        expect(html).toContain('恢复服务')
        expect(html).not.toContain('检查结果：')
        expect(html).toContain('诊断结果不完整')
      } finally {
        client.clear()
      }
    }
  )

  it.each([true, false])(
    'refreshes full checks without caching compact recovery diagnostics (ok=%s)',
    async (ok) => {
      const values = new Map<string, string>()
      vi.stubGlobal('location', {
        hostname: 'console.example',
        protocol: 'https:',
      })
      vi.stubGlobal('document', { cookie: '' })
      vi.stubGlobal('localStorage', {
        getItem: (key: string) => values.get(key) ?? null,
        setItem: (key: string, value: string) => values.set(key, value),
        removeItem: (key: string) => values.delete(key),
      })
      setSession('kin-panel-test-token')
      const vm = { id: 'vm-a', platform: 'openai', status: 'running' } as Vm
      const original: Diagnosis = {
        vm_id: vm.id,
        checked_at: '2026-12-23T00:00:00Z',
        ok: true,
        engine: 'codex',
        placement: 'local',
        first_failure: null,
        checks: [
          {
            id: 'kernel',
            label: '内核',
            status: 'ok',
            code: null,
            message: '内核在线',
          },
        ],
      }
      const fresh: Diagnosis = {
        ...original,
        checked_at: '2026-12-23T00:01:00Z',
      }
      const report: RecoverReport = {
        vm_id: vm.id,
        ok,
        duration_ms: 100,
        steps: [
          {
            id: 'start',
            label: '开机',
            ok,
            code: ok ? null : 'start_failed',
            message: ok ? '已开机' : '开机失败',
            ms: 100,
          },
        ],
        diagnosis: { ok },
      }
      const fetchMock = vi.fn(async (url: string) => {
        if (url.endsWith('/recover'))
          return Response.json({ ok: true, data: report })
        if (url.endsWith('/diagnose'))
          return Response.json({ ok: true, data: fresh })
        throw new Error('Unexpected API path')
      })
      vi.stubGlobal('fetch', fetchMock)
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false, staleTime: Infinity } },
      })
      const query = vmDiagnoseQueryOptions(vm.id)
      client.setQueryData(query.queryKey, original)
      const observer = new QueryObserver(client, query)
      const samples: unknown[] = []
      const unsubscribe = observer.subscribe((result) =>
        samples.push(result.data)
      )
      const render = () =>
        renderToStaticMarkup(
          <QueryClientProvider client={client}>
            <VmRecoveryDialog vm={vm} open onOpenChange={() => {}} />
          </QueryClientProvider>
        )
      try {
        expect(render()).toContain('内核在线')
        expect(captured.mutation).not.toBeNull()
        const mutation = new MutationObserver(client, captured.mutation!)
        await mutation.mutate(vm.id)
        expect(fetchMock.mock.calls.map(([url]) => url)).toEqual([
          '/api/panel/vms/vm-a/recover',
          '/api/panel/vms/vm-a/diagnose',
        ])
        expect(samples.length).toBeGreaterThan(0)
        expect(
          samples.every((sample) => hasDiagnosisChecks(sample as Diagnosis))
        ).toBe(true)
        expect(client.getQueryData(query.queryKey)).toEqual(fresh)
        expect(render()).toContain('内核在线')
        if (ok)
          expect(captured.success).toHaveBeenCalledWith('服务已恢复 · 100ms')
        else
          expect(captured.error).toHaveBeenCalledWith(
            '恢复失败：[start_failed] 开机失败'
          )
      } finally {
        unsubscribe()
        client.clear()
      }
    }
  )

  it('reports an incomplete failed recovery without dereferencing missing checks', () => {
    expect(
      firstRecoverFailure({
        vm_id: 'vm-a',
        ok: false,
        duration_ms: 1,
        steps: [],
        diagnosis: { ok: false },
      })
    ).toEqual({ code: null, message: '恢复未完成' })
  })
})
