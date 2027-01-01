import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { KeyStatsDialog } from './key-stats-dialog'

const state = { isLoading: false, isError: false, data: undefined as unknown }
vi.mock('./queries', () => ({
  keyStatsQueryOptions: () => ({
    queryKey: ['key-stats'],
    queryFn: async () => state.data,
  }),
}))
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return { ...actual, useQuery: () => state }
})
vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: React.ReactNode }) => <>{children}</>
  return { ...actual, DialogContent: Pass }
})

describe('key stats error wording', () => {
  it('renders a failed first load separately from an empty result', () => {
    state.isLoading = false
    state.isError = true
    state.data = undefined
    const failed = renderToStaticMarkup(
      <KeyStatsDialog
        item={{ id: 'key', group_type: 'openai' } as never}
        vms={[]}
        onOpenChange={() => {}}
      />
    )
    expect(failed).toContain('密钥统计加载失败')
    expect(failed).not.toContain('暂无统计数据')

    state.isError = false
    state.data = { usage_stats: null }
    const empty = renderToStaticMarkup(
      <KeyStatsDialog
        item={{ id: 'key', group_type: 'openai' } as never}
        vms={[]}
        onOpenChange={() => {}}
      />
    )
    expect(empty).toContain('暂无统计数据')
    expect(empty).not.toContain('密钥统计加载失败')
  })
})

it('shows missing dispatch evidence without offering a decision for an uncertain owner', async () => {
  const { QuotaEntry } = await import('./quota-reconciliation')
  const render = (state: 'pending' | 'uncertain') =>
    renderToStaticMarkup(
      <QuotaEntry
        item={{
          state,
          op_id: 'req:sample',
          api_key_id: 'example',
          key_name: 'Example',
          request_id: 'request-1',
          dispatched_at: '2027-01-01T00:00:00Z',
          model: null,
          slot: null,
        }}
        onChoose={() => {}}
      />
    )
  const uncertain = render('uncertain')
  expect(uncertain).toContain('还不能确定')
  expect(uncertain).toContain('查不到')
  expect(uncertain).not.toContain('<button')
  const pending = render('pending')
  expect(pending).toContain('上游没执行')
  expect(pending).toContain('上游已执行')
  expect(pending).toContain('不补扣')
})
