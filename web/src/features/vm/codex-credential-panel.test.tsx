import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { CodexCredentialPanel } from './codex-credential-panel'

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
    }
  )
})
