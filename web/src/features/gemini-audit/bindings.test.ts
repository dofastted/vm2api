import { QueryClient, QueryObserver } from '@tanstack/react-query'
import { describe, expect, it } from 'vitest'
import {
  MAX_BINDINGS_BODY_BYTES,
  bindingsBodyBytes,
  confirmedBindings,
  diffSavedBindings,
  findDuplicateTopLevelKey,
  parseBindingsDraft,
} from './bindings'
import { keepPreviousForSameAs } from './preview-as'

describe('parseBindingsDraft (P1-4)', () => {
  it.each([
    [
      'a value that is not an array',
      '{"alice":"key_demo"}',
      '必须是 Key ID 数组',
    ],
    ['a number key id', '{"alice":[1]}', '只能放字符串 Key ID'],
    ['a null value', '{"alice":null}', '必须是 Key ID 数组'],
    ['a null key id', '{"alice":[null]}', '只能放字符串 Key ID'],
    [
      'a nested object value',
      '{"alice":{"k":"key_demo"}}',
      '必须是 Key ID 数组',
    ],
    [
      'a nested object key id',
      '{"alice":[{"id":"key_demo"}]}',
      '只能放字符串 Key ID',
    ],
    ['an empty user name', '{"  ":["key_demo"]}', '客户用户名不能为空'],
    ['an empty key id', '{"alice":["  "]}', '空的 Key ID'],
    ['a malformed key id', '{"alice":["key demo"]}', '不合规'],
    ['a top-level array', '[["alice","key_demo"]]', '顶层必须是对象'],
    ['a top-level null', 'null', '顶层必须是对象'],
    ['a top-level number', '42', '顶层必须是对象'],
    ['duplicate names after trim', '{"alice":["a"]," alice ":["b"]}', '重复'],
    ['broken JSON', '{"alice":', 'JSON 格式不对'],
  ])('rejects %s', (_label, text, message) => {
    const r = parseBindingsDraft(text)
    expect(r.ok).toBe(false)
    if (!r.ok) expect(r.error).toContain(message)
  })

  it('trims names and key ids and drops duplicate keys, like the backend', () => {
    expect(
      parseBindingsDraft(
        '{" alice ":[" key_demo ","key_demo","k:1.x-y"],"bob":[]}'
      )
    ).toEqual({
      ok: true,
      bindings: { alice: ['key_demo', 'k:1.x-y'], bob: [] },
    })
    expect(parseBindingsDraft('{}')).toEqual({ ok: true, bindings: {} })
  })
})

// Round 2 P1-2：后端读请求体上限 64 KiB，按 UTF-8 字节数在提交前拦下。
describe('bindings body size cap (Round 2 P1-2)', () => {
  const mapOfBytes = (target: number) => {
    // {"bindings":{"u":["k…"]}} 的固定开销是 21 字节，剩下全给 Key ID 之外的用户名。
    const overhead = bindingsBodyBytes({ u: ['k'] }) - 2
    return { [`u${'x'.repeat(target - overhead - 2)}`]: ['k'] }
  }

  it('accepts a body of exactly 65,536 bytes', () => {
    const map = mapOfBytes(MAX_BINDINGS_BODY_BYTES)
    expect(bindingsBodyBytes(map)).toBe(65536)
    expect(parseBindingsDraft(JSON.stringify(map)).ok).toBe(true)
  })

  it('rejects 65,537 bytes and reports actual vs max', () => {
    const map = mapOfBytes(MAX_BINDINGS_BODY_BYTES + 1)
    expect(bindingsBodyBytes(map)).toBe(65537)
    const r = parseBindingsDraft(JSON.stringify(map))
    expect(r).toEqual({
      ok: false,
      error: expect.stringContaining(
        '提交内容 65537 字节，超过服务端上限 65536 字节'
      ),
    })
  })

  it('counts UTF-8 bytes, not characters', () => {
    // 22,000 个汉字 = 66,000 字节，字符数却远低于上限。
    const map = { ['客'.repeat(22000)]: ['key_1'] }
    expect(JSON.stringify({ bindings: map }).length).toBeLessThan(65536)
    const r = parseBindingsDraft(JSON.stringify(map))
    expect(r.ok).toBe(false)
  })

  it('measures the normalized map that is actually sent, not the raw text', () => {
    // 原文带大量缩进超过上限，规整后的请求体在上限内：放行。
    const map = { alice: ['key_1'] }
    const padded = `{${' '.repeat(70000)}"alice":["key_1"]}`
    expect(new TextEncoder().encode(padded).length).toBeGreaterThan(65536)
    expect(parseBindingsDraft(padded)).toEqual({ ok: true, bindings: map })
  })
})

// Round 2 P2-5：JSON.parse 会让重复字段静默覆盖，查重要在解析前做。
describe('findDuplicateTopLevelKey (Round 2 P2-5)', () => {
  it.each([
    ['{"alice":["key_1"],"alice":["key_2"]}', 'alice'],
    ['{"alice":[],"a\\u006cice":[]}', 'alice'],
    ['{"a\\"b":[],"a\\u0022b":[]}', 'a"b'],
    [' { "x" : [ "1" ] , "y":[], "x":[] } ', 'x'],
  ])('finds the duplicate in %s', (text, key) => {
    expect(findDuplicateTopLevelKey(text)).toBe(key)
    const r = parseBindingsDraft(text)
    expect(r.ok).toBe(false)
    if (!r.ok) expect(r.error).toContain(`「${key}」出现了不止一次`)
  })

  it.each([
    '{"a":["\\"b\\":"],"b":[]}',
    '{"a":["{\\"a\\":1}"],"b":["}"]}',
    '{"a":{"b":1,"b":2},"b":[]}',
    '{"a":[{"a":1}],"b":[[["a"]]]}',
    '{"alice":["x"],"Alice":["y"]}',
    '{}',
    '[]',
    '"alice"',
  ])('reports no false positive for %s', (text) => {
    expect(findDuplicateTopLevelKey(text)).toBeNull()
  })

  it.each(['{"a', '{"a\\', '{"a":["b', '{"a":[]}}"a"', '}', '\\', '"'])(
    'never throws or loops on malformed input %j',
    (text) => {
      expect(findDuplicateTopLevelKey(text)).toBeNull()
      expect(parseBindingsDraft(text).ok).toBe(false)
    }
  )
})

describe('diffSavedBindings (P1-4)', () => {
  it('is empty when the server kept exactly what was sent', () => {
    expect(
      diffSavedBindings({ alice: ['k1', 'k2'] }, { alice: ['k2', 'k1'] })
    ).toEqual([])
  })

  it('reports dropped users, dropped keys and unexpected extras', () => {
    expect(diffSavedBindings({ alice: ['key_demo'] }, {})).toEqual([
      '客户「alice」没有被保存',
    ])
    expect(
      diffSavedBindings({ alice: ['k1', 'k2'] }, { alice: ['k1', 'k3'], z: [] })
    ).toEqual([
      '「alice」的 Key「k2」被丢弃',
      '「alice」多出 Key「k3」',
      '服务端多出客户「z」',
    ])
    expect(diffSavedBindings({ alice: ['k1'] }, undefined)).toEqual([
      '客户「alice」没有被保存',
    ])
  })
})

describe('confirmedBindings (Round 5)', () => {
  const ok = {
    status: 'success',
    fetchStatus: 'idle',
    data: { bindings: { alice: ['k1'] } },
  }
  it('returns the table only for an idle, successful, well-formed read with no save in flight', () => {
    expect(confirmedBindings(ok, false)).toEqual({ alice: ['k1'] })
    expect(confirmedBindings({ ...ok, data: { bindings: {} } }, false)).toEqual(
      {}
    )
  })
  it.each([
    ['a save in flight', ok, true],
    ['a fetch in flight', { ...ok, fetchStatus: 'fetching' }, false],
    ['a fetch paused offline', { ...ok, fetchStatus: 'paused' }, false],
    ['an error', { ...ok, status: 'error' }, false],
    ['no data yet', { status: 'pending', fetchStatus: 'idle' }, false],
    ['no cache entry', undefined, false],
    ['missing bindings', { ...ok, data: {} }, false],
    ['malformed bindings', { ...ok, data: { bindings: { a: 'k' } } }, false],
  ])('is null with %s', (_, state, saving) => {
    expect(confirmedBindings(state, saving)).toBeNull()
  })
})

describe('keepPreviousForSameAs (P2-10)', () => {
  it('keeps placeholder data within one preview customer only', () => {
    const prevQuery = { queryKey: ['panel', 'gv', 'stats', '24h', 'alice'] }
    expect(keepPreviousForSameAs('alice')('A', prevQuery)).toBe('A')
    expect(keepPreviousForSameAs('bob')('A', prevQuery)).toBeUndefined()
    expect(keepPreviousForSameAs('')('A', prevQuery)).toBeUndefined()
    expect(keepPreviousForSameAs('alice')('A', undefined)).toBeUndefined()
  })

  it('does not show alice’s stats under bob while bob is loading (real QueryObserver)', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const opts = (range: string, as: string, fn: () => Promise<string>) => ({
      queryKey: ['panel', 'gv', 'stats', range, as] as const,
      queryFn: fn,
      placeholderData: keepPreviousForSameAs(as),
    })
    const observer = new QueryObserver<string>(
      client,
      opts('24h', 'alice', async () => 'session-alice')
    )
    const unsubscribe = observer.subscribe(() => {})
    await client.fetchQuery(opts('24h', 'alice', async () => 'session-alice'))
    expect(observer.getCurrentResult().data).toBe('session-alice')

    // 同一客户换时间范围：旧数据作为占位保留。
    observer.setOptions(opts('7d', 'alice', () => new Promise(() => {})))
    expect(observer.getCurrentResult().data).toBe('session-alice')
    expect(observer.getCurrentResult().isPlaceholderData).toBe(true)

    // 换客户：不再拿 alice 的记录占位。
    observer.setOptions(opts('7d', 'bob', () => new Promise(() => {})))
    expect(observer.getCurrentResult().data).toBeUndefined()
    expect(observer.getCurrentResult().isPlaceholderData).toBe(false)
    unsubscribe()
    client.clear()
  })
})
