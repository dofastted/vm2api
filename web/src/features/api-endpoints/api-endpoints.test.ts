import type { ApiEndpoint, ApiKeyEntry } from '@/types/panel-api-endpoints'
import type { ApiKeyItem } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import {
  channelHealth,
  checkConnection,
  countText,
  keyProxy,
  keyStatus,
  keyUsable,
  modelEntries,
  parseKeys,
  channelProxyChoices,
  type StatusContext,
} from './channel-model'
import { classifyFailure, rowReason, sentence } from './failures'
import {
  addKeys,
  type CallerSteps,
  createCaller,
  membersWith,
  createChannelBody,
  runLimited,
  waitForPanel,
} from './requests'
import { newForm, readDraft, writeDraft, writeResults } from './stored'

const proxies = [
  { id: 'px-a', label: 'A', status: 'dead' },
  { id: 'px-off', label: '停用的', status: 'dead', enabled: false },
  {
    id: 'px-probed-out',
    label: '探测没通',
    status: 'dead',
    enabled: false,
    last_error: 'x',
  },
  { id: 'px-local', label: '本机' },
]
const ep = (keys: Partial<ApiKeyEntry>[], extra: Partial<ApiEndpoint> = {}) =>
  ({
    id: 'ep_1',
    protocol: 'anthropic',
    name: '中转',
    models: [{ name: 'm', alias: 'm' }],
    api_key_entries: keys.map((k, i) => ({ id: `k${i}`, ...k })),
    ...extra,
  }) as ApiEndpoint
const ctx = (extra: Partial<StatusContext> = {}): StatusContext => ({
  proxies,
  results: {},
  testing: {},
  now: 1_000,
  ...extra,
})

describe('每把密钥的代理', () => {
  it('和真实请求同一条规则：先看 proxy_id，再看旧地址，都没有才是直连', () => {
    expect(keyProxy({}, proxies)).toEqual({ kind: 'direct' })
    expect(keyProxy({ proxy_id: 'px-local' }, proxies).kind).toBe('direct')
    expect(
      keyProxy({ proxy_id: 'px-local' }, [{ id: 'px-local', enabled: false }])
        .kind
    ).toBe('off')
    expect(
      keyProxy({ proxy_id: 'px-a', proxy_url: 'http://old' }, proxies)
    ).toEqual({ kind: 'proxy', id: 'px-a', label: 'A' })
    expect(keyProxy({ proxy_url: 'http://h:1' }, proxies)).toEqual({
      kind: 'custom',
      address: 'http://h:1',
    })
  })

  it('删除和停用的代理不能用；列表没读到时不说它被删了', () => {
    expect(keyProxy({ proxy_id: 'px-gone' }, proxies).kind).toBe('gone')
    expect(keyProxy({ proxy_id: 'px-off' }, proxies).kind).toBe('off')
    expect(keyProxy({ proxy_id: 'px-a' }, undefined).kind).toBe('unknown')
    expect(keyProxy({ proxy_id: 'px-probed-out' }, proxies).kind).toBe('proxy')
    const choices = channelProxyChoices(proxies)
    expect(
      choices
        .filter((p) => !p.reason)
        .map((p) => [p.id, p.row.status === 'dead'])
    ).toEqual([
      ['px-a', true],
      ['px-probed-out', true],
    ])
    expect(choices.find((p) => p.id === 'px-off')?.reason).toBe('已停用')
    expect(choices.some((p) => p.id === 'px-local')).toBe(false)
  })

  it('渠道走专属出口不受槽位名额影响', () => {
    const [choice] = channelProxyChoices([
      { id: 'full', bind_limit: 1, bound_vm_ids: ['vm'] },
    ])
    expect(choice.remaining).toBeNull()
    expect(choice.reason).toBeUndefined()
  })
})

describe('状态', () => {
  it('测试通过后还在冷却的，仍然写冷却', () => {
    const results = { k0: { ok: true, model: 'm', route: '直连', at: 1 } }
    const key = { id: 'k0', cooldown_until: 61_000 } as ApiKeyEntry
    expect(keyStatus(key, ctx({ results }))).toMatchObject({
      id: 'cool',
      until: 61_000,
    })
    expect(keyUsable(key, ctx({ results, now: 61_000 }))).toBe(true)
  })

  it('只坏一把不算渠道坏，全坏才要处理', () => {
    const one = ep([{ proxy_id: 'px-gone' }, {}])
    expect(countText(one, ctx())).toBe('2 把里 1 把可用')
    expect(channelHealth(one, ctx(), { hasCallers: true }).group).toBe('watch')
    const all = ep([{ proxy_id: 'px-gone' }, { proxy_id: 'px-off' }])
    expect(channelHealth(all, ctx(), { hasCallers: true })).toMatchObject({
      id: 'allbad',
      group: 'fix',
    })
    expect(channelHealth(ep([{}]), ctx(), {}).id).toBe('untested')
    expect(channelHealth(ep([{}]), ctx(), { hasCallers: false }).id).toBe(
      'nokey'
    )
  })
})

describe('输入', () => {
  it('一行一把，去掉空行和重复，指出坏的是第几行', () => {
    expect(parseKeys(' sk-1111 \r\n\nsk-1111\nsk-2222\nsk 3\n')).toEqual({
      list: ['sk-1111', 'sk-2222'],
      blank: 1,
      dup: 1,
      bad: [5],
    })
  })

  it.each(['0', '1025', '1.5', '', '1e2'])('并发上限不收 %j', (max) => {
    expect(checkConnection({ base_url: 'https://a', max }).max).toBeTruthy()
  })

  it('新建渠道时每把都写明代理，空的是直连；风控默认关、正文默认原样转发', () => {
    const body = createChannelBody(newForm(), ['sk-1', 'sk-2'], ['m'])
    expect(body).toMatchObject({
      kind: 'claude',
      auth_scheme: 'x_api_key',
      max_concurrency: 20,
      risk_review_enabled: false,
      body_policy: 'caller',
      api_key_entries: [
        { api_key: 'sk-1', proxy_id: '' },
        { api_key: 'sk-2', proxy_id: '' },
      ],
    })
    const openai = createChannelBody(newForm('openai'), ['sk-1'], ['m'])
    expect(openai).not.toHaveProperty('body_policy')
    expect(openai).not.toHaveProperty('risk_review_enabled')
  })

  it('改模型列表时留下的保持原样', () => {
    const kept = { name: 'up', alias: 'mine', image: true }
    expect(modelEntries({ models: [kept] }, ['mine', 'new'])).toEqual([
      kept,
      { name: 'new', alias: 'new' },
    ])
  })
})

describe('失败原因', () => {
  it.each([
    [{ status: 500, message: 'upstream 401' }, 'bad_key'],
    [{ status: 502, message: 'error sending request for url' }, 'unreachable'],
    [{ status: 400, message: 'Your credit balance is too low' }, 'limit'],
    [{ status: 429, message: 'slow' }, 'limit'],
    [{ status: 404, message: 'model x does not exist' }, 'bad_model'],
    [{ status: 409, code: 'proxy_disabled' }, 'proxy_off'],
    [{ message: '代理已删除' }, 'proxy_gone'],
  ])('认得出 %j', (input, kind) => {
    expect(classifyFailure(input).kind).toBe(kind)
  })

  it.each([
    [403, 'blocked by policy'],
    [500, 'boom'],
    [404, '404 page not found'],
  ])('认不出的 %i 原样显示，不猜成密钥不对', (status, message) => {
    expect(classifyFailure({ status, message })).toEqual({
      kind: 'other',
      status,
      raw: message,
    })
  })
})

it('行里的原因不重复「上游返回」', () => {
  expect(rowReason('other', { raw: '上游返回 502' })).toBe('上游返回 502')
  expect(rowReason('other', { raw: 'boom' })).toBe('返回的是：boom')
})

it('接在别的话前面时只有一个句号', () => {
  expect(sentence('等几秒再试。')).toBe('等几秒再试。')
  expect(sentence('Bad key.')).toBe('Bad key.')
  expect(sentence('upstream 500')).toBe('upstream 500。')
})

describe('分几步做的请求', () => {
  it('面板自己限速时等一下再发，不算上游的问题；别的错误马上报', async () => {
    const limited = new ApiError('Gateway rate limit exceeded.', 429, {
      code: 'gateway_rate_limit',
    })
    expect(classifyFailure(limited).kind).toBe('other')
    const wait = vi.fn(async () => {})
    const work = vi.fn().mockRejectedValueOnce(limited).mockResolvedValue('ok')
    await expect(waitForPanel(work, wait)).resolves.toBe('ok')
    expect(wait).toHaveBeenCalledTimes(1)

    const upstream = new ApiError('rate limit exceeded', 429)
    const other = vi.fn().mockRejectedValue(upstream)
    await expect(waitForPanel(other, wait)).rejects.toBe(upstream)
    expect(other).toHaveBeenCalledTimes(1)
    const always = vi.fn().mockRejectedValue(limited)
    await expect(waitForPanel(always, wait, 3)).rejects.toBe(limited)
    expect(always).toHaveBeenCalledTimes(3)
  })

  it('逐把添加中途失败，说明加了几把，后面的不再发', async () => {
    const add = vi
      .fn()
      .mockResolvedValueOnce({})
      .mockRejectedValueOnce(new Error('断了'))
    const r = await addKeys('ep_1', ['a', 'b', 'c'], '', add)
    expect(r).toMatchObject({ added: 1, error: new Error('断了') })
    expect(add).toHaveBeenCalledTimes(2)
  })

  it('建密钥失败后重试，接着用已经建好的池', async () => {
    const pools: SchedulerPool[] = []
    const keys: ApiKeyItem[] = []
    const createPool = vi.fn(async (body: Record<string, unknown>) => {
      const pool = { id: 'p1', enabled: true, ...body } as SchedulerPool
      pools.push(pool)
      return pool
    })
    const createKey = vi
      .fn<CallerSteps['createKey']>()
      .mockRejectedValueOnce(new ApiError('没写进去'))
      .mockResolvedValueOnce({ item: { id: 'key_1' }, key: 'sk-vm-x' })
    const steps: CallerSteps = {
      listPools: async () => pools,
      listKeys: async () => keys,
      createPool,
      createKey,
    }
    const input = { name: '我的', days: 30 }
    await expect(createCaller(ep([{}]), input, steps)).rejects.toThrow()
    const made = await createCaller(ep([{}]), input, steps)
    expect(made.id).toBe('key_1')
    expect(createPool).toHaveBeenCalledTimes(1)
    expect(createPool.mock.calls[0][0]).toMatchObject({
      system_prompt_mode: 'passthrough',
      prompt_mask_mode: 'off',
    })
    expect(createKey.mock.calls[1][0]).toMatchObject({
      name: '我的',
      expires_in_days: 30,
      allowed_pool_ids: ['p1'],
    })
  })

  it('加进已有的池时，去掉池里已经删掉的渠道，其他成员不动', () => {
    const member = (node_type: string, node_id: string) => ({
      node_type,
      node_id,
      enabled: true,
    })
    const pool = {
      id: 'p1',
      members: [
        member('claude_vm', 'vm-01'),
        member('api_endpoint', 'ep_gone'),
        member('api_endpoint', 'ep_old'),
      ],
    } as unknown as SchedulerPool
    const live = [{ id: 'ep_old' }, { id: 'ep_new' }] as ApiEndpoint[]
    expect(membersWith(pool, 'ep_new', live)?.map((m) => m.node_id)).toEqual([
      'vm-01',
      'ep_old',
      'ep_new',
    ])
    expect(membersWith(pool, 'ep_old', live)).toBeNull()
  })

  it('最多同时跑三个', async () => {
    let running = 0
    let peak = 0
    const done: number[] = []
    await runLimited([1, 2, 3, 4, 5, 6, 7], 3, async (n) => {
      peak = Math.max(peak, ++running)
      await new Promise((r) => setTimeout(r, 1))
      running--
      done.push(n)
    })
    expect(peak).toBe(3)
    expect(done.sort()).toEqual([1, 2, 3, 4, 5, 6, 7])
  })
})

describe('记在浏览器里的东西', () => {
  const store = new Map<string, string>()
  beforeEach(() => {
    store.clear()
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => store.set(k, v),
      removeItem: (k: string) => store.delete(k),
    })
  })

  it('不写上游原话，草稿能接着填', () => {
    writeResults({
      k0: {
        ok: false,
        kind: 'other',
        model: 'm',
        route: '直连',
        at: 1,
        raw: 'key sk-secret is bad',
        text: 'sk-secret',
      },
    })
    writeDraft({ ...newForm('openai'), base_url: 'https://relay' })
    expect([...store.values()].join()).not.toContain('sk-secret')
    expect(readDraft()).toMatchObject({
      protocol: 'openai',
      base_url: 'https://relay',
    })
  })
})
