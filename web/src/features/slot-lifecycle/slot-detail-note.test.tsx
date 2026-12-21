import type { ReactElement, ReactNode } from 'react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { SlotDetail } from './slot-detail'

// 直接调用 SlotDetail 组件函数：useState 按调用顺序存在这里，跨「渲染」保留，
// 和真实 React 一样在 id 变化时走渲染期重置。
const h = vi.hoisted(() => ({
  states: [] as unknown[],
  cursor: 0,
  mutation: null as null | {
    mutationFn: (v: unknown) => Promise<unknown>
  },
}))
vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const i = h.cursor++
      if (i >= h.states.length) h.states[i] = initial
      return [
        h.states[i],
        (next: unknown) => {
          h.states[i] = next
        },
      ]
    },
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useQuery: (opts: { queryKey: readonly unknown[] }) => ({
    data: {
      id: opts.queryKey[3],
      name: null,
      slot_code: null,
      email: null,
      schedule_off: false,
      unschedulable: null,
      auto_stop: null,
      class: 'healthy',
      lifecycle: { state: 'active', since: null },
      availability: { available: true, reasons: [], unavailable_since: null },
    },
    isError: false,
  }),
  useMutation: (options: { mutationFn: (v: unknown) => Promise<unknown> }) => {
    h.mutation = options
    return {
      isPending: false,
      mutate: (v: unknown) => void options.mutationFn(v),
    }
  },
}))
const apiMock = vi.hoisted(() => vi.fn(() => Promise.resolve({})))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: apiMock,
}))

type El = ReactElement<Record<string, unknown> & { children?: ReactNode }>
function find(node: ReactNode, pred: (el: El) => boolean, out: El[] = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const c of node) find(c, pred, out)
    return out
  }
  const el = node as El
  if (pred(el)) out.push(el)
  find(el.props?.children, pred, out)
  return out
}
function render(id: string | null) {
  h.cursor = 0
  // 换槽时组件在渲染期自己 setState 再渲染一次（React 的做法），这里照做。
  let tree = SlotDetail({ id, onClose: () => {} }) as ReactNode
  h.cursor = 0
  tree = SlotDetail({ id, onClose: () => {} }) as ReactNode
  return tree
}
function typeNote(tree: ReactNode, value: string) {
  ;(
    find(tree, (el) => el.type === Textarea)[0].props.onChange as (e: {
      target: { value: string }
    }) => void
  )({ target: { value } })
}
function noteValue(tree: ReactNode) {
  return find(tree, (el) => el.type === Textarea)[0].props.value
}
function clickQuarantine(tree: ReactNode) {
  const btn = find(
    tree,
    (el) => el.type === Button && el.props.children === '隔离'
  )[0]
  ;(btn.props.onClick as () => void)()
}

beforeEach(() => {
  h.states = []
  apiMock.mockClear()
})

describe('SlotDetail quarantine note (P2-8)', () => {
  it('does not carry slot A’s note into slot B’s quarantine request', () => {
    typeNote(render('slot-A'), 'note-for-slot-A')
    expect(noteValue(render('slot-A'))).toBe('note-for-slot-A')

    const b = render('slot-B')
    expect(noteValue(b)).toBe('')
    clickQuarantine(b)
    expect(apiMock).toHaveBeenCalledWith(
      '/api/panel/lifecycle/slots/slot-B/quarantine',
      { method: 'POST', body: JSON.stringify({}) }
    )
  })

  it('clears the note when the sheet closes and reopens on the same slot', () => {
    typeNote(render('slot-A'), 'draft')
    render(null)
    const again = render('slot-A')
    expect(noteValue(again)).toBe('')
  })

  it('still sends the note typed for the current slot', () => {
    typeNote(render('slot-A'), 'keep me')
    clickQuarantine(render('slot-A'))
    expect(apiMock).toHaveBeenCalledWith(
      '/api/panel/lifecycle/slots/slot-A/quarantine',
      { method: 'POST', body: JSON.stringify({ note: 'keep me' }) }
    )
  })
})
