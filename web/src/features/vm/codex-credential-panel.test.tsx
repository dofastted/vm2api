import type { Vm } from '@/types/panel-vm'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { CodexCredentialPanel } from './codex-credential-panel'
import { OpenaiQuotaActions } from './openai-quota-actions'
import { slotQuota } from './vm-brief-model'

type Mutation = {
  mutationFn: () => Promise<unknown>
  onSuccess: (data: object) => Promise<void>
}
const mocks = vi.hoisted(() => ({
  invalidateQueries: vi.fn(),
  mutations: [] as Mutation[],
}))
vi.mock('@tanstack/react-query', async (original) => ({
  ...(await original<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({ invalidateQueries: mocks.invalidateQueries }),
  useMutation: (options: Mutation) => {
    mocks.mutations.push(options)
    return { isPending: false, mutate: vi.fn() }
  },
}))
vi.mock('sonner', () => ({
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn() },
}))
vi.mock('@/lib/api', async (original) => ({
  ...(await original<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))
const vm = { id: 'slot-1', platform: 'openai', has_token: true } as Vm
const committed = vi.fn()
describe('GPT quota after login', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mocks.mutations.length = 0
    renderToStaticMarkup(
      <CodexCredentialPanel vm={vm} onCommitted={committed} />
    )
    expect(api).not.toHaveBeenCalled()
  })
  it.each([0, 2])(
    'probes after file import or OAuth exchange (%i) and accepts zero',
    async (index) => {
      const windows = [{ id: '7d', used_percent: 0 }]
      vi.mocked(api).mockResolvedValue({ windows })
      await mocks.mutations[index].onSuccess({})
      expect(api).toHaveBeenCalledTimes(1)
      expect(api).toHaveBeenCalledWith(
        '/api/panel/vms/slot-1/openai-quota/refresh',
        expect.objectContaining({ method: 'POST' })
      )
      expect(mocks.invalidateQueries).toHaveBeenCalledTimes(3)
      expect(toast.warning).not.toHaveBeenCalled()
      expect(committed).toHaveBeenCalledTimes(1)
      expect(
        slotQuota({ ...vm, codex_usage: { windows } } as Vm, 0)
      ).toMatchObject({ items: [{ key: '7d', left: 100, note: null }] })
    }
  )
  it.each(['empty', 'timeout'])(
    'keeps the login after %s and never fabricates usage',
    async (problem) => {
      if (problem === 'empty') vi.mocked(api).mockResolvedValue({ windows: [] })
      else vi.mocked(api).mockRejectedValue(new Error('timeout'))
      await mocks.mutations[2].onSuccess({})
      expect(committed).toHaveBeenCalledTimes(1)
      expect(toast.warning).toHaveBeenCalledTimes(1)
      expect(mocks.invalidateQueries).toHaveBeenCalledTimes(3)
      expect(slotQuota(vm, 0)).toMatchObject({
        items: [
          { key: '5h', left: null, note: '未探测' },
          { key: '7d', left: null, note: '未探测' },
        ],
      })
    }
  )
})

vi.mock('@/features/vm/vm-perms', () => ({
  useVmPerms: () => ({ credential: true }),
}))
vi.mock('@/features/vm/vm-actions-context', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-actions-context')>()),
  useVmActions: () => ({ readOnly: false, refreshToken: vi.fn() }),
}))
it('offers a quota-only retry for an unprobed GPT slot', async () => {
  vi.clearAllMocks()
  mocks.mutations.length = 0
  const stream = await renderToReadableStream(
    <OpenaiQuotaActions vm={vm} compact now={0} />
  )
  await stream.allReady
  const html = await new Response(stream).text()
  expect(html).toContain('刷新额度')
  expect(html).not.toContain('刷新并探测')
  vi.mocked(api).mockResolvedValue({})
  await mocks.mutations[0].mutationFn()
  expect(api).toHaveBeenCalledWith(
    '/api/panel/vms/slot-1/openai-quota/refresh',
    { method: 'POST' }
  )
})
