import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { beforeEach, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { ProxyChip } from './proxy-chip'

type Probe = {
  mutationFn: () => Promise<unknown>
  onSuccess: (result: unknown, vars: undefined, toastId: number) => void
}
const state = vi.hoisted(() => ({
  probe: null as Probe | null,
  refresh: vi.fn(),
}))
vi.mock('@tanstack/react-query', () => ({
  useMutation: (opts: Probe) => {
    state.probe = opts
    return { isPending: false }
  },
  useQuery: () => ({ data: { role: 'admin' } }),
}))
vi.mock('@/features/auth/queries', () => ({ meQueryOptions: () => ({}) }))
vi.mock('@/features/proxies/queries', () => ({
  useRefreshProxies: () => state.refresh,
}))
vi.mock('@/features/proxies/use-vps-ip', () => ({
  useLocalProxyLabelOpts: () => ({}),
}))
vi.mock('@/lib/api', () => ({ api: vi.fn() }))
vi.mock('sonner', () => ({
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
}))

beforeEach(() => {
  vi.clearAllMocks()
  const vm = {
    id: 'vm-test',
    proxy: { id: 'px-test', host: '192.0.2.2', port: 1080, status: 'ok' },
  } as Vm
  renderToStaticMarkup(<ProxyChip vm={vm} />)
})
it('displays the measured exit instead of the proxy endpoint', async () => {
  vi.mocked(api).mockResolvedValue({
    geo: { ip: '192.0.2.19', city: 'Example' },
  })
  const result = await state.probe!.mutationFn()
  expect(api).toHaveBeenCalledWith('/api/panel/vms/vm-test/exit-probe', {
    method: 'POST',
  })
  state.probe!.onSuccess(result, undefined, 1)
  expect(toast.success).toHaveBeenCalledWith('出口 192.0.2.19 · Example', {
    id: 1,
  })
  expect(state.refresh).toHaveBeenCalledOnce()
})
it('does not report a latency-only response as a successful exit lookup', () => {
  state.probe!.onSuccess(
    { ok: true, probe: { ok: true, probe: { ok: true, latency_ms: 140 } } },
    undefined,
    2
  )
  expect(toast.success).not.toHaveBeenCalled()
  expect(toast.error).toHaveBeenCalledWith(expect.stringContaining('出口 IP'), {
    id: 2,
  })
})

it('labels a previous reading and never reuses it across bindings', () => {
  const vm = {
    id: 'vm-test',
    proxy: {
      id: 'px-test',
      host: '192.0.2.2',
      port: 1080,
      status: 'ok',
      geo: { ip: '192.0.2.19', checked_at: '2026-01-01T00:00:00Z' },
    },
  } as Vm
  renderToStaticMarkup(<ProxyChip vm={vm} />)
  state.probe!.onSuccess({ ok: true, proxy_id: 'px-test' }, undefined, 3)
  expect(toast.warning).toHaveBeenCalledWith(
    expect.stringContaining('上次记录为 192.0.2.19'),
    { id: 3 }
  )
  state.probe!.onSuccess({ ok: true, proxy_id: 'px-other' }, undefined, 4)
  expect(toast.warning).toHaveBeenCalledTimes(1)
  expect(toast.error).toHaveBeenCalledOnce()
  expect(toast.success).not.toHaveBeenCalled()
})
it('rejects an address retained alongside a failed lookup', () => {
  state.probe!.onSuccess(
    { geo: { ip: '192.0.2.19', error: 'timeout' } },
    undefined,
    5
  )
  expect(toast.success).not.toHaveBeenCalled()
  expect(toast.error).toHaveBeenCalledOnce()
})
