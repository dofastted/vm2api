import * as React from 'react'
import type { ReactElement, ReactNode } from 'react'
import {
  onlineManager,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { errorMessage, QueryGate } from '@/components/query-gate'
import { BindingsTab, LogsTab } from './index'

// Round 3 P1：整表保存跨「切换标签重挂」与「保存后慢读取」都不能回写旧表。
// 用真实 QueryClient / MutationCache / QueryObserver / React Query hooks；仓库没有 DOM
// 渲染器，所以在 React 的共享 dispatcher 上挂一个最小实现来「挂载」组件：每个挂载有自己的
// state，订阅在首次渲染时建立、卸载时退订，和真实组件一样。请求由测试逐个放行。
type Inst = {
  states: unknown[]
  refs: Array<{ current: unknown }>
  memos: Array<{ value: unknown; deps?: readonly unknown[] }>
  subs: Array<(() => void) | undefined>
  cursor: { s: number; r: number; m: number; x: number }
}
const sameDeps = (prev?: readonly unknown[], next?: readonly unknown[]) =>
  !!prev &&
  !!next &&
  prev.length === next.length &&
  prev.every((v, i) => Object.is(v, next[i]))

const internals = (React as unknown as Record<string, { H: unknown }>)
  .__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE

function dispatcher(inst: Inst, client: QueryClient) {
  return {
    useState: (initial: unknown) => {
      const idx = inst.cursor.s++
      if (idx >= inst.states.length) {
        inst.states[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        inst.states[idx],
        (next: unknown) => {
          inst.states[idx] =
            typeof next === 'function'
              ? (next as (p: unknown) => unknown)(inst.states[idx])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      const idx = inst.cursor.r++
      if (idx >= inst.refs.length) inst.refs[idx] = { current: initial }
      return inst.refs[idx]
    },
    useMemo: (fn: () => unknown, deps?: readonly unknown[]) => {
      const idx = inst.cursor.m++
      const prev = inst.memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      const value = fn()
      inst.memos[idx] = { value, deps }
      return value
    },
    useCallback: (fn: unknown, deps?: readonly unknown[]) => {
      const idx = inst.cursor.m++
      const prev = inst.memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      inst.memos[idx] = { value: fn, deps }
      return fn
    },
    useSyncExternalStore: (
      subscribe: (cb: () => void) => () => void,
      getSnapshot: () => unknown
    ) => {
      const idx = inst.cursor.x++
      // 「挂载」时订阅一次：QueryObserver 首次订阅才会发起读取、成为活跃查询。
      if (!(idx in inst.subs)) inst.subs[idx] = subscribe(() => {})
      return getSnapshot()
    },
    // QueryClientContext 默认值是 undefined：给它真实 client；其余上下文取默认值。
    useContext: (ctx: { _currentValue?: unknown }) =>
      ctx._currentValue ?? client,
    useEffect: () => {},
    useLayoutEffect: () => {},
    useInsertionEffect: () => {},
    useDebugValue: () => {},
  }
}

type Req = {
  url: string
  method: string
  body: unknown
  resolve: (v: unknown) => void
  reject: (e: unknown) => void
  /** signal 被中止过（客户端已放弃这个请求）。 */
  aborted: boolean
  /** 模拟响应已离开服务端：中止也拦不住，仍按 resolve 的内容落地。 */
  ignoreAbort: boolean
  /** 发出时处于离线：和浏览器 fetch 一样立即失败，服务端收不到。 */
  offline: boolean
}
const requests: Req[] = []
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(
    (
      url: string,
      init?: { method?: string; body?: string; signal?: AbortSignal }
    ) =>
      new Promise((resolve, reject) => {
        const req: Req = {
          url,
          method: init?.method ?? 'GET',
          body: init?.body ? JSON.parse(init.body) : undefined,
          resolve,
          reject,
          aborted: false,
          ignoreAbort: false,
          offline: !onlineManager.isOnline(),
        }
        if (req.offline) reject(new TypeError('Failed to fetch'))
        // 和 fetch 一样：signal 被中止时请求以 AbortError 结束（除非测试声明响应已在路上）。
        init?.signal?.addEventListener('abort', () => {
          req.aborted = true
          if (!req.ignoreAbort)
            reject(new DOMException('aborted', 'AbortError'))
        })
        requests.push(req)
      })
  ),
}))
vi.mock('sonner', () => ({
  toast: { success: vi.fn(), error: vi.fn(), warning: vi.fn() },
}))

type El = ReactElement<Record<string, unknown> & { children?: ReactNode }>
function find(node: unknown, pred: (el: El) => boolean, out: El[] = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const c of node) find(c, pred, out)
    return out
  }
  const el = node as El
  if (el.props && pred(el)) out.push(el)
  find(el.props?.children, pred, out)
  return out
}

function mount(): Inst {
  return { states: [], refs: [], memos: [], subs: [], cursor: zero() }
}
function zero() {
  return { s: 0, r: 0, m: 0, x: 0 }
}
function render(inst: Inst, component: () => unknown = BindingsTab) {
  const prev = internals.H
  internals.H = dispatcher(inst, client)
  inst.cursor = zero()
  try {
    return component() as ReactNode
  } finally {
    internals.H = prev
  }
}
function unmount(inst: Inst) {
  for (const unsub of inst.subs) unsub?.()
  inst.subs = []
}
function view(inst: Inst) {
  const tree = render(inst)
  const textarea = find(tree, (el) => el.type === Textarea)[0]
  const button = find(tree, (el) => el.type === Button)[0]
  return {
    text: textarea.props.value as string,
    editable: textarea.props.disabled !== true,
    canSave: button.props.disabled !== true,
    label: button.props.children as string,
    type: (value: string) =>
      (textarea.props.onChange as (e: { target: { value: string } }) => void)({
        target: { value },
      }),
    // 点保存后 MutationCache 要过几个微任务才真正调用 mutationFn 发出 PUT。
    save: async () => {
      ;(button.props.onClick as () => void)()
      await flush()
    },
  }
}
const flush = async () => {
  for (let i = 0; i < 3; i += 1) {
    await new Promise((r) => setTimeout(r, 0))
  }
}
const bindingsGets = () =>
  requests.filter(
    (r) => r.method === 'GET' && r.url === '/api/panel/gv/bindings'
  )
const puts = () => requests.filter((r) => r.method === 'PUT')
const lastPending = (list: Req[]) => list[list.length - 1]
const logsGets = () =>
  requests.filter((r) => r.url.startsWith('/api/panel/gv/logs?'))
const table = (bindings: Record<string, string[]>) =>
  JSON.stringify(bindings, null, 2)

let client: QueryClient
beforeEach(() => {
  requests.length = 0
  // 与 main.tsx 一致：30 秒内重挂读缓存，不重新请求。
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
  })
  // 和 QueryClientProvider 一样挂上联网/聚焦监听：联网时恢复暂停的读取。
  client.mount()
})
afterEach(() => {
  client.unmount()
  client.clear()
  onlineManager.setOnline(true)
  vi.restoreAllMocks()
})

const BINDINGS = ['panel', 'gv', 'bindings']

/** 让已读到的绑定表超过 30 秒新鲜期（重挂时会重新读取）。 */
function ageCache(ms = 31_000) {
  const realNow = Date.now.bind(Date)
  vi.spyOn(Date, 'now').mockImplementation(() => realNow() + ms)
}
const gate = (inst: Inst) =>
  find(render(inst), (el) => el.type === QueryGate)[0].props as {
    loading: boolean
    skeleton?: ReactElement
    error: unknown
    onRetry?: () => void
  }

async function loaded(initial: Record<string, string[]>) {
  const inst = mount()
  view(inst)
  expect(bindingsGets()).toHaveLength(1)
  bindingsGets()[0].resolve({ bindings: initial })
  await flush()
  return inst
}

describe('Key 绑定整表保存不回写旧表 (Round 3 P1)', () => {
  it('locks save across a tab switch remount and never replays an older table', async () => {
    const first = await loaded({ alice: ['key_old'] })
    view(first).type(table({ alice: ['key_1'] }))
    await view(first).save()
    expect(puts()).toHaveLength(1)
    expect(puts()[0].body).toEqual({ bindings: { alice: ['key_1'] } })

    // 在「Gemini 号」与「Key 绑定」之间往返：旧组件卸载，新组件重挂。
    unmount(first)
    const second = mount()
    let v = view(second)
    // 30 秒内重挂读缓存，不发新请求；PUT 在途，编辑和保存都锁住。
    expect(bindingsGets()).toHaveLength(1)
    expect(v.editable).toBe(false)
    expect(v.canSave).toBe(false)
    // 真实 React 渲染同样是禁用态。
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <BindingsTab />
      </QueryClientProvider>
    )
    expect(html).toMatch(/<textarea[^>]*disabled=""/)
    const button = html.slice(html.lastIndexOf('<button'))
    expect(button).toContain('disabled=""')
    expect(button).toContain('保存中…')

    // 即使绕过 disabled（程序化输入、点击），在途期间也不接受编辑，不会发第二个 PUT。
    v.type(table({ alice: ['key_2'] }))
    expect(view(second).text).toBe(table({ alice: ['key_old'] }))
    await view(second).save()
    expect(puts()).toHaveLength(1)

    // 第一个 PUT 写完：缓存直接换成服务端回包里的新表，不再回旧值。
    puts()[0].resolve({ bindings: { alice: ['key_1'] } })
    await flush()
    expect(client.getQueryData(['panel', 'gv', 'bindings'])).toEqual({
      bindings: { alice: ['key_1'] },
    })
    // 回包可信，不再为绑定表补读。
    expect(bindingsGets()).toHaveLength(1)

    // 解锁后改成 key_2 再保存，只发这一次。
    v = view(second)
    expect(v.canSave).toBe(true)
    v.type(table({ alice: ['key_2'] }))
    await view(second).save()
    expect(puts()).toHaveLength(2)
    expect(puts()[1].body).toEqual({ bindings: { alice: ['key_2'] } })
    puts()[1].resolve({ bindings: { alice: ['key_2'] } })
    await flush()

    // 最终状态停在最后一次保存：没有迟到的 PUT 把它改回 key_1。
    expect(puts().map((r) => r.body)).toEqual([
      { bindings: { alice: ['key_1'] } },
      { bindings: { alice: ['key_2'] } },
    ])
    expect(client.getQueryData(['panel', 'gv', 'bindings'])).toEqual({
      bindings: { alice: ['key_2'] },
    })
    expect(view(second).text).toBe(table({ alice: ['key_2'] }))
  })

  it('shows the saved table right after a PUT even when a GET is slow', async () => {
    const inst = await loaded({ alice: ['key_old'] })
    view(inst).type(table({ alice: ['key_new'] }))
    await view(inst).save()
    expect(puts()).toHaveLength(1)

    // PUT 在途时绑定表被另一处重新读取（例如别处失效了 gv 查询），这个 GET 读到的是写入前的旧表，
    // 而且比 PUT 回来得晚。
    void client.invalidateQueries({ queryKey: ['panel', 'gv', 'bindings'] })
    expect(bindingsGets()).toHaveLength(2)
    const slowGet = lastPending(bindingsGets())

    puts()[0].resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    // 编辑器立即是新表，可以继续编辑；不会出现「可编辑但内容是 key_old」的窗口。
    let v = view(inst)
    expect(v.text).toBe(table({ alice: ['key_new'] }))
    expect(v.editable).toBe(true)
    expect(v.canSave).toBe(true)

    // 迟到的旧 GET 已被取消，落地也不会覆盖缓存。
    slowGet.resolve({ bindings: { alice: ['key_old'] } })
    await flush()
    v = view(inst)
    expect(v.text).toBe(table({ alice: ['key_new'] }))

    // 在新表基础上追加 Bob 并保存：第二次 PUT 带的是 key_new，不是 key_old。
    v.type(table({ alice: ['key_new'], bob: ['key_b'] }))
    await view(inst).save()
    expect(puts().map((r) => r.body)).toEqual([
      { bindings: { alice: ['key_new'] } },
      { bindings: { alice: ['key_new'], bob: ['key_b'] } },
    ])
  })

  it('drops the cached table and locks until a post-write re-read when the PUT reply is unusable', async () => {
    const inst = await loaded({ alice: ['key_old'] })
    view(inst).type(table({ alice: ['key_new'] }))
    await view(inst).save()
    puts()[0].resolve({ ok: true })
    await flush()

    // 回包看不出服务端保存了什么：写入前的表不能再用，清掉缓存并立即重新读取。
    expect(client.getQueryData(BINDINGS)).toBeUndefined()
    expect(bindingsGets()).toHaveLength(2)
    expect(gate(inst).loading).toBe(true)
    let v = view(inst)
    expect(v.editable).toBe(false)
    expect(v.canSave).toBe(false)
    await v.save()
    expect(puts()).toHaveLength(1)

    lastPending(bindingsGets()).resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    v = view(inst)
    expect(v.text).toBe(table({ alice: ['key_new'] }))
    expect(v.canSave).toBe(true)
  })

  // Round 4 P1：PUT 2xx 但回包不可信、绑定页已卸载、写入前的慢 GET 仍在途。
  // 旧 GET 不论在重挂前还是重挂后落地，都不能被当成补读结果；必须在写入回包之后
  // 重新读一次（GET 3），并且在拿到写后的表之前一直锁着。
  async function unusableReplyWhileUnmounted() {
    const first = await loaded({ alice: ['key_old'] })
    ageCache()
    view(first).type(table({ alice: ['key_new'] }))
    await view(first).save()
    expect(puts()).toHaveLength(1)

    // 切到「Gemini 号」再切回：缓存已过期，重挂发出写入前的 GET 2（暂扣）。
    unmount(first)
    const second = mount()
    expect(view(second).canSave).toBe(false)
    await flush()
    expect(bindingsGets()).toHaveLength(2)
    const staleGet = bindingsGets()[1]
    // GET 2 的旧表已经从服务端发出：客户端中止也拦不住它落地（最坏情况）。
    staleGet.ignoreAbort = true
    // 再次切走：绑定查询失去最后一个观察者，变成失活查询。
    unmount(second)
    await flush()

    // PUT 写完，但回包里没有可信的 bindings（`data:{}`、或截断 JSON 被 api.ts 转成 {}）。
    expect(bindingsGets()).toHaveLength(2)
    puts()[0].resolve({})
    await flush()
    // 写后补读 GET 3 在回包之后立即发出（查询失活也要读）；缓存已清空，读完前没有可编辑的表。
    expect(bindingsGets()).toHaveLength(3)
    expect(client.getQueryState(BINDINGS)?.status).toBe('pending')
    return { staleGet }
  }

  async function finishWithFreshTable(third: Inst) {
    // 重挂复用在途的写后补读，不另发请求，也不复用写入前的 GET 2。
    expect(bindingsGets()).toHaveLength(3)
    const freshGet = bindingsGets()[2]
    // 补读完成前一直锁着，编辑器也不能在旧表上改。
    let v = view(third)
    expect(v.canSave).toBe(false)
    expect(v.editable).toBe(false)
    freshGet.resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    v = view(third)
    expect(v.text).toBe(table({ alice: ['key_new'] }))
    expect(v.editable).toBe(true)
    expect(v.canSave).toBe(true)

    // 只追加 Bob：第二次 PUT 保留 key_new，不会把已撤销的 key_old 写回。
    v.type(table({ alice: ['key_new'], bob: ['key_b'] }))
    await view(third).save()
    expect(puts().map((r) => r.body)).toEqual([
      { bindings: { alice: ['key_new'] } },
      { bindings: { alice: ['key_new'], bob: ['key_b'] } },
    ])
  }

  it('re-reads after an unusable reply even if the stale GET lands before the remount', async () => {
    const { staleGet } = await unusableReplyWhileUnmounted()
    // 旧 GET 在用户切回来之前落地（写入前的表，用 key_stale 区分）：
    // 不能进缓存、不能结束补读、不能解锁。
    staleGet.resolve({ bindings: { alice: ['key_stale'] } })
    await flush()
    expect(JSON.stringify(client.getQueryData(BINDINGS) ?? null)).not.toContain(
      'key_stale'
    )
    expect(client.isFetching({ queryKey: BINDINGS })).toBe(1)
    expect(client.getQueryState(BINDINGS)?.status).toBe('pending')
    const third = mount()
    // 草稿随卸载的旧实例丢失，编辑器显示的是缓存：补读完成前必须锁住。
    const v = view(third)
    expect(v.canSave).toBe(false)
    expect(v.editable).toBe(false)
    await finishWithFreshTable(third)
  })

  it('re-reads after an unusable reply even if the stale GET lands after the remount', async () => {
    const { staleGet } = await unusableReplyWhileUnmounted()
    // 用户先切回来，旧 GET 随后才落地。
    const third = mount()
    expect(view(third).canSave).toBe(false)
    staleGet.resolve({ bindings: { alice: ['key_stale'] } })
    await flush()
    // 旧表既不能进缓存、不能解锁，也不能出现在编辑器里。
    expect(JSON.stringify(client.getQueryData(BINDINGS) ?? null)).not.toContain(
      'key_stale'
    )
    const v = view(third)
    expect(v.text).not.toContain('key_stale')
    expect(v.canSave).toBe(false)
    expect(v.editable).toBe(false)
    await finishWithFreshTable(third)
  })

  it('aborts the in-flight bindings GET when the last observer leaves', async () => {
    const first = await loaded({ alice: ['key_old'] })
    ageCache()
    unmount(first)
    const second = mount()
    view(second)
    await flush()
    expect(bindingsGets()).toHaveLength(2)
    const pending = bindingsGets()[1]
    unmount(second)
    await flush()
    // 查询消费 signal：切走标签即中止请求（`panelFetch` 把 opts 原样传给 fetch）。
    expect(pending.aborted).toBe(true)
    expect(client.isFetching({ queryKey: BINDINGS })).toBe(0)
  })

  it('shows an error with retry, not the old table, when the post-write re-read fails', async () => {
    await unusableReplyWhileUnmounted()
    bindingsGets()[2].reject(new Error('读取失败'))
    await flush()
    // 补读失败也结束这次保存，否则页面会永远锁住。
    expect(client.isMutating()).toBe(0)

    // 缓存里没有旧表：重挂时自动重读，读完前只有加载态。
    const third = mount()
    let g = gate(third)
    expect(g.loading).toBe(true)
    await flush()
    expect(bindingsGets()).toHaveLength(4)
    bindingsGets()[3].reject(new Error('读取失败'))
    await flush()
    g = gate(third)
    // 错误态：QueryGate 只显示错误和「重试」，不渲染编辑器（旧表不会变成可编辑）。
    expect(g.error).toBeInstanceOf(Error)
    expect(g.onRetry).toBeTypeOf('function')
    g.onRetry?.()
    await flush()
    expect(bindingsGets()).toHaveLength(5)
    lastPending(bindingsGets()).resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    g = gate(third)
    expect(g.error).toBeNull()
    const v = view(third)
    expect(v.text).toBe(table({ alice: ['key_new'] }))
    expect(v.canSave).toBe(true)
    expect(puts()).toHaveLength(1)
  })

  it('locks a fresh mount with no draft while the table is being re-read', async () => {
    const inst = await loaded({ alice: ['key_old'] })
    void client.invalidateQueries({ queryKey: ['panel', 'gv', 'bindings'] })
    const v = view(inst)
    // 没有草稿时编辑器显示的是旧缓存：读取期间不能在旧表上改。
    expect(v.editable).toBe(false)
    expect(v.canSave).toBe(false)
    lastPending(bindingsGets()).resolve({ bindings: { alice: ['key_x'] } })
    await flush()
    const after = view(inst)
    expect(after.text).toBe(table({ alice: ['key_x'] }))
    expect(after.editable).toBe(true)
    expect(after.canSave).toBe(true)
  })
})

// Round 5：可编辑、可提交只认一份已确认、最新、合法的服务端整表（`confirmedBindings`）。
describe('Key 绑定只在拿到已确认的整表时可编辑、可提交 (Round 5)', () => {
  const serverPuts = () => puts().filter((r) => !r.offline)
  const locked = (inst: Inst) => {
    const v = view(inst)
    expect(v.editable).toBe(false)
    expect(v.canSave).toBe(false)
  }
  /** 绕过 disabled 硬改：在编辑器当前内容上追加 Bob 并点保存。 */
  async function appendBob(inst: Inst) {
    const v = view(inst)
    let cur: Record<string, string[]> = {}
    try {
      cur = JSON.parse(v.text) as Record<string, string[]>
    } catch {
      // 编辑器为空（没有可用的表）
    }
    v.type(table({ ...cur, bob: ['key_b'] }))
    await view(inst).save()
  }

  /** 写后补读被切标签取消、断网、再切回来（第 5 轮 P1 的前半段）。 */
  async function rereadCancelledThenOffline() {
    const first = await loaded({ alice: ['key_old'] })
    view(first).type(table({ alice: ['key_new'] }))
    await view(first).save()
    puts()[0].resolve({ ok: true, data: {} })
    await flush()
    expect(bindingsGets()).toHaveLength(2)
    // 切到「Gemini 号」：写后补读 GET 2 被中止。
    unmount(first)
    await flush()
    expect(bindingsGets()[1].aborted).toBe(true)
    onlineManager.setOnline(false)
    const second = mount()
    view(second)
    await flush()
    // 离线重挂：读取暂停，没有可编辑的表，只显示等待联网。
    expect(client.getQueryState(BINDINGS)?.fetchStatus).toBe('paused')
    const g = gate(second)
    expect(g.loading).toBe(true)
    expect(renderToStaticMarkup(g.skeleton ?? <></>)).toContain('等待联网')
    locked(second)
    expect(view(second).label).toBe('等待联网…')
    return second
  }

  async function backOnlineThenFresh(inst: Inst) {
    onlineManager.setOnline(true)
    await flush()
    // 联网后只恢复读取，没有排队的写入。
    expect(bindingsGets()).toHaveLength(3)
    expect(serverPuts()).toHaveLength(1)
    locked(inst)
    bindingsGets()[2].resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    const v = view(inst)
    expect(v.text).toBe(table({ alice: ['key_new'] }))
    expect(v.canSave).toBe(true)
    await appendBob(inst)
    expect(serverPuts().map((r) => r.body)).toEqual([
      { bindings: { alice: ['key_new'] } },
      { bindings: { alice: ['key_new'], bob: ['key_b'] } },
    ])
  }

  it('offline remount: saving while offline queues nothing and builds no draft from the old table', async () => {
    const second = await rereadCancelledThenOffline()
    await appendBob(second)
    expect(view(second).text).not.toContain('bob')
    expect(puts()).toHaveLength(1)
    await backOnlineThenFresh(second)
  })

  it('offline remount: editing offline then saving after reconnect still uses the post-write table', async () => {
    const second = await rereadCancelledThenOffline()
    // 离线时只编辑：不接受。
    view(second).type(table({ alice: ['key_old'], bob: ['key_b'] }))
    expect(view(second).text).toBe('')
    onlineManager.setOnline(true)
    await flush()
    // GET 3 成功前点保存：不发 PUT。
    await appendBob(second)
    expect(puts()).toHaveLength(1)
    onlineManager.setOnline(false)
    await flush()
    await backOnlineThenFresh(second)
  })

  it('a save attempted offline fails at once and re-reads after reconnect instead of replaying', async () => {
    const inst = await loaded({ alice: ['key_old'] })
    onlineManager.setOnline(false)
    // 缓存里是已确认的表，离线也能编辑；保存时请求立即失败，不排队。
    view(inst).type(table({ alice: ['key_old'], bob: ['key_b'] }))
    await view(inst).save()
    expect(puts()).toHaveLength(1)
    expect(puts()[0].offline).toBe(true)
    expect(client.isMutating()).toBe(0)
    // 结果按未知处理：旧表不再可用，等联网后重读。
    locked(inst)
    expect(view(inst).label).toBe('等待联网…')
    onlineManager.setOnline(true)
    await flush()
    expect(puts()).toHaveLength(1)
    expect(bindingsGets()).toHaveLength(2)
    bindingsGets()[1].resolve({ bindings: { alice: ['key_new'] } })
    await flush()
    expect(view(inst).text).toBe(table({ alice: ['key_new'] }))
    expect(view(inst).canSave).toBe(true)
  })

  it.each([
    ['truncated JSON (api() yields {})', {}],
    ['missing bindings', { ok: true }],
    ['malformed bindings', { bindings: { alice: 'key_a' } }],
  ])(
    'first read: %s is a read error with retry, never an editable empty table',
    async (_, body) => {
      const inst = mount()
      view(inst)
      bindingsGets()[0].resolve(body)
      await flush()
      let g = gate(inst)
      expect(errorMessage(g.error)).toContain('绑定表不完整或格式不对')
      locked(inst)
      await appendBob(inst)
      expect(puts()).toHaveLength(0)
      g.onRetry?.()
      await flush()
      expect(bindingsGets()).toHaveLength(2)
      bindingsGets()[1].resolve({ bindings: { alice: ['key_a'] } })
      await flush()
      g = gate(inst)
      expect(g.error).toBeNull()
      await appendBob(inst)
      expect(puts().map((r) => r.body)).toEqual([
        { bindings: { alice: ['key_a'], bob: ['key_b'] } },
      ])
    }
  )

  it('an explicit {bindings:{}} is a legal empty table', async () => {
    const inst = await loaded({})
    const v = view(inst)
    expect(v.text).toBe('{}')
    expect(v.canSave).toBe(true)
  })

  it('post-write re-read: a truncated reply is a read error with retry, never an empty table', async () => {
    const inst = await loaded({ alice: ['key_old'], carol: ['key_c'] })
    view(inst).type(table({ alice: ['key_new'], carol: ['key_c'] }))
    await view(inst).save()
    puts()[0].resolve({})
    await flush()
    bindingsGets()[1].resolve({})
    await flush()
    let g = gate(inst)
    expect(errorMessage(g.error)).toContain('绑定表不完整或格式不对')
    locked(inst)
    g.onRetry?.()
    await flush()
    bindingsGets()[2].resolve({
      bindings: { alice: ['key_new'], carol: ['key_c'] },
    })
    await flush()
    g = gate(inst)
    expect(g.error).toBeNull()
    await appendBob(inst)
    // Carol 的绑定没有被一张空表冲掉。
    expect(puts()[1].body).toEqual({
      bindings: { alice: ['key_new'], carol: ['key_c'], bob: ['key_b'] },
    })
  })

  // 第 5 轮 P2：管理员预览客户时，保存前发出的首次日志请求拿的是旧绑定范围。
  describe('preview logs after a save', () => {
    const logsPage = (id: string) => ({
      items: [{ request_id: id, created_at: null }],
      next_cursor: null,
      bound_keys: 1,
    })
    const LOGS = ['panel', 'gv', 'logs', '7d', 'alice']
    const cachedIds = () =>
      JSON.stringify(client.getQueryData(LOGS) ?? null).match(/req_\w+/g)

    async function saveWhileLogsLoad(keepLogsMounted: boolean) {
      const logs = mount()
      render(logs, () => LogsTab({ as: 'alice' }))
      await flush()
      expect(logsGets()).toHaveLength(1)
      const staleLogs = logsGets()[0]
      if (!keepLogsMounted) unmount(logs)
      const bindings = await loaded({ alice: ['key_old'] })
      view(bindings).type(table({ alice: ['key_new'] }))
      await view(bindings).save()
      puts()[0].resolve({ bindings: { alice: ['key_new'] } })
      await flush()
      // 旧范围的日志随后才回来：不能进缓存。
      staleLogs.resolve(logsPage('req_stale'))
      await flush()
      expect(cachedIds()).toBeNull()
      return logs
    }

    it('active: the stale first page is dropped and refetched', async () => {
      const logs = await saveWhileLogsLoad(true)
      expect(logsGets()).toHaveLength(2)
      logsGets()[1].resolve(logsPage('req_fresh'))
      await flush()
      render(logs, () => LogsTab({ as: 'alice' }))
      expect(cachedIds()).toEqual(['req_fresh'])
    })

    it('inactive: the stale first page is dropped and the next visit refetches', async () => {
      await saveWhileLogsLoad(false)
      expect(logsGets()).toHaveLength(1)
      const again = mount()
      render(again, () => LogsTab({ as: 'alice' }))
      await flush()
      expect(logsGets()).toHaveLength(2)
      logsGets()[1].resolve(logsPage('req_fresh'))
      await flush()
      expect(cachedIds()).toEqual(['req_fresh'])
    })
  })

  // 底线的组合用例：PUT 回包（可信 / 不可信 / 报错但已写入）× 写前旧 GET 在重挂前后落地
  // × 是否切标签重挂 × 补读时是否离线。每一步都硬改编辑器并点保存，断言到达服务端的
  // 整表永远不含已撤销的 key_old，最后仍能在写后的表上保存。
  const COMBOS = (['trusted', 'unusable', 'error'] as const).flatMap((reply) =>
    (['before', 'after'] as const).flatMap((staleLands) =>
      [false, true].flatMap((remount) =>
        [false, true].map((offline) => ({
          reply,
          staleLands,
          remount,
          offline,
        }))
      )
    )
  )
  it.each(COMBOS)('never submits a revoked key: %o', async (c) => {
    let server: Record<string, string[]> = { alice: ['key_old'] }
    let inst = await loaded(server)
    // 到达服务端的 PUT 立即写入并如实回包。
    const answerPuts = async () => {
      for (const r of serverPuts()) {
        const body = r.body as { bindings: Record<string, string[]> }
        if (r !== puts()[0]) {
          server = body.bindings
          r.resolve({ bindings: server })
        }
      }
      await flush()
    }
    const attempt = async () => {
      await appendBob(inst)
      await answerPuts()
    }

    view(inst).type(table({ alice: ['key_new'] }))
    await view(inst).save()
    // PUT 在途时绑定表被重新读取，读到写入前的表；响应已在路上，中止也拦不住。
    void client.invalidateQueries({ queryKey: BINDINGS })
    const staleGet = lastPending(bindingsGets())
    staleGet.ignoreAbort = true
    if (c.remount) unmount(inst)
    if (c.offline) onlineManager.setOnline(false)

    server = { alice: ['key_new'] }
    if (c.reply === 'trusted') puts()[0].resolve({ bindings: server })
    else if (c.reply === 'unusable') puts()[0].resolve({})
    else puts()[0].reject(new Error('请求失败 (504)'))
    await flush()

    const landStale = async () => {
      staleGet.resolve({ bindings: { alice: ['key_old'] } })
      await flush()
    }
    if (c.staleLands === 'before') await landStale()
    if (c.remount) inst = mount()
    view(inst)
    await flush()
    await attempt()
    if (c.staleLands === 'after') await landStale()
    await attempt()

    if (c.offline) onlineManager.setOnline(true)
    await flush()
    await attempt()
    // 服务端如实回答此后的每次读取。
    for (const r of bindingsGets()) {
      if (r !== staleGet) r.resolve({ bindings: server })
    }
    await flush()
    await attempt()

    // 包括离线时发出、立即失败的 PUT。
    for (const r of puts().slice(1)) {
      expect(JSON.stringify(r.body)).not.toContain('key_old')
    }
    expect(server).toEqual({ alice: ['key_new'], bob: ['key_b'] })
    expect(view(inst).text).toBe(table(server))
  })
})
