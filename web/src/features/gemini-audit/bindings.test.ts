import { QueryClient, QueryObserver } from '@tanstack/react-query'
import { describe, expect, it } from 'vitest'
import { diffSavedBindings, parseBindingsDraft } from './bindings'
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
