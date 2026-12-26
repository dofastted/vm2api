import { QueryClient } from '@tanstack/react-query'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api } from '@/lib/api'
import {
  previewCodexAccounts,
  removeLeftovers,
  retryRow,
  retryRowWithFile,
  startFileBatch,
  startOauthBatch,
  submitCallbacks,
  useCodexBatch,
  type CodexSource,
} from './codex-batch-store'

// 登录态在模块加载时就读 localStorage。
vi.hoisted(() =>
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
)
vi.mock('@/lib/api', async (original) => ({
  ...(await original<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))

type Item = { status: string; message?: string; email?: string }

/** 假后端：账号文件是 `{accounts:[{who, token}]}`，换票用 `code` 里的名字。 */
function fakePanel() {
  const slots = new Map<string, string | null>()
  const calls: { path: string; method: string; body: never }[] = []
  const state = { created: 0, room: 200, badImport: '' }
  const write = (id: string, who: string) => {
    if (who === state.badImport) throw new ApiError('换票失败', 502, 'x')
    if ([...slots].some(([vm, held]) => vm !== id && held === who)) {
      throw new ApiError(`账号已在槽位`, 409, 'account_exists')
    }
    slots.set(id, who)
    return { vm: { email: `${who}@x.io` } }
  }
  vi.mocked(api).mockImplementation(async (path, opts = {}) => {
    const method = opts.method ?? 'GET'
    const body = opts.body ? JSON.parse(String(opts.body)) : undefined
    calls.push({ path, method, body: body as never })
    const id = path.split('/')[4]?.split('?')[0] ?? ''
    if (path.includes('/batch/capacity')) {
      return { max: 200, available: state.room, message: '出口空位剩 1 个' }
    }
    if (path.endsWith('/batch/preview')) {
      const items = (body.files as CodexSource[]).flatMap(
        ({ text }, source): (Item & { source: number; pointer: string })[] => {
          try {
            const { accounts } = JSON.parse(text)
            return (accounts as { who: string }[]).map(({ who }, i) => ({
              source,
              pointer: `/accounts/${i}`,
              email: `${who}@x.io`,
              ...([...slots.values()].includes(who)
                ? { status: 'exists', message: '账号已在槽位 vm-1' }
                : { status: 'ready' }),
            }))
          } catch {
            const message = '不是合法 JSON'
            return [{ source, pointer: '', status: 'invalid', message }]
          }
        }
      )
      return { items }
    }
    if (path.endsWith('/create-options')) return {}
    if (path.endsWith('/vms/create')) {
      state.created += 1
      const vm = `vm-${state.created}`
      slots.set(vm, null)
      return { vm: { id: vm }, allocated_proxy: { id: 'px' } }
    }
    if (path.endsWith('/vms/import')) {
      return write(body.vm_id, body.auth_json.who)
    }
    if (path.endsWith('/generate-auth-url')) {
      return {
        auth_url: `https://login/${id}`,
        session_id: `session-${id}`,
        state: `state-${id}`,
        expires_at: Date.now() + 60_000,
      }
    }
    if (path.endsWith('/exchange-code')) {
      const params = new URL(body.code).searchParams
      expect(params.get('state')).toBe(`state-${id}`)
      return write(id, params.get('code') ?? '')
    }
    if (path.endsWith('/start')) return { boot: { rust_ok: true } }
    if (path.endsWith('/openai-quota/refresh')) return {}
    if (method === 'DELETE') return void slots.delete(id)
    const held = slots.get(id)
    if (held === 'siwc') return { vm: { has_token: false, siwc: {} } }
    return { vm: { has_token: Boolean(held) } }
  })
  return { slots, calls, state }
}

const file = (name: string, ...who: string[]): CodexSource => ({
  name,
  text: JSON.stringify({
    accounts: who.map((w) => ({ who: w, token: `rt-secret-${w}` })),
  }),
})

const rows = () => useCodexBatch.getState().rows
const settled = () =>
  vi.waitFor(() =>
    expect(rows().filter((row) => row.status === 'running')).toEqual([])
  )
const callback = (vm: string, who: string) =>
  `http://localhost:1455/auth/callback?code=${who}&state=state-${vm}`

describe('Codex 批量上号', () => {
  let client: QueryClient
  beforeEach(() => {
    client = new QueryClient()
    useCodexBatch.setState({ rows: [] })
  })

  it('三个文件坏一个：两个上线，坏的写明原因并能换文件单独重试', async () => {
    const panel = fakePanel()
    const preview = await previewCodexAccounts([
      file('a.json', 'a'),
      { name: 'bad.json', text: '{' },
      file('c.json', 'c'),
    ])
    await startFileBatch(client, preview, null)
    await settled()
    expect(rows().map((row) => [row.label, row.status, row.message])).toEqual([
      ['a@x.io', 'done', '已上线'],
      ['bad.json', 'failed', '不是合法 JSON'],
      ['c@x.io', 'done', '已上线'],
    ])
    expect(panel.state.created).toBe(2)
    expect(JSON.stringify(rows())).not.toContain('rt-secret')

    await retryRowWithFile(client, rows()[1], file('b.json', 'b'))
    expect(rows()[1]).toMatchObject({ label: 'b@x.io', status: 'done' })
    expect([...panel.slots.values()].sort()).toEqual(['a', 'b', 'c'])
  })

  it('写入失败的账号重试时沿用原来的槽', async () => {
    const panel = fakePanel()
    panel.state.badImport = 'b'
    const preview = await previewCodexAccounts([file('two.json', 'a', 'b')])
    await startFileBatch(client, preview, null)
    await settled()
    expect(rows().map((row) => row.status)).toEqual(['done', 'failed'])
    const { vmId } = rows()[1]
    panel.state.badImport = ''
    await retryRow(client, rows()[1])
    expect(rows()[1]).toMatchObject({ status: 'done', vmId })
    expect(panel.state.created).toBe(2)
  })

  it('乱序粘贴的回调按 state 进各自的槽，对不上的行只报行号', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, 3, 'px-1')
    await settled()
    const [first, second, third] = rows().map((row) => row.vmId ?? '')
    const problems = submitCallbacks(
      client,
      [
        callback(third, 'c'),
        '',
        callback(first, 'a'),
        callback('vm-unknown', 'secret-code'),
        callback(second, 'b'),
        callback(first, 'a'),
      ].join('\n')
    )
    await settled()
    expect(problems).toEqual([
      '第 4 行：找不到对应的授权链接',
      '第 6 行：重复或正在处理',
    ])
    expect(rows().map((row) => [row.label, row.status])).toEqual([
      ['a@x.io', 'done'],
      ['b@x.io', 'done'],
      ['c@x.io', 'done'],
    ])
    expect([first, second, third].map((id) => panel.slots.get(id))).toEqual([
      'a',
      'b',
      'c',
    ])
  })

  it('已有的账号跳过：文件不建槽，OAuth 换票后删掉空槽', async () => {
    const panel = fakePanel()
    panel.slots.set('vm-held', 'a')
    const preview = await previewCodexAccounts([file('a.json', 'a')])
    await startFileBatch(client, preview, null)
    await settled()
    expect(rows()[0]).toMatchObject({
      status: 'skipped',
      message: '账号已在槽位 vm-1',
    })
    expect(panel.state.created).toBe(0)

    await startOauthBatch(client, 1, null)
    await settled()
    submitCallbacks(client, callback(rows()[1].vmId ?? '', 'a'))
    await settled()
    expect(rows()[1]).toMatchObject({ status: 'skipped', vmId: undefined })
    expect([...panel.slots.keys()]).toEqual(['vm-held'])
  })

  it('容量不够时一个槽都不建', async () => {
    const panel = fakePanel()
    panel.state.room = 1
    await expect(startOauthBatch(client, 2, null)).rejects.toThrow(
      '容量不够：需要 2 个，只能再上 1 个（出口空位剩 1 个）'
    )
    expect(panel.state.created).toBe(0)
    expect(rows()).toEqual([])
  })

  it('清理空槽时保留其实已经写入凭据的槽', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, 2, null)
    await settled()
    const [kept, removed] = rows().map((row) => row.vmId ?? '')
    panel.slots.set(kept, 'a')
    await removeLeftovers(client)
    expect([...panel.slots.keys()]).toEqual([kept])
    expect(removed).not.toBe('')
    expect(rows()[0]).toMatchObject({ credentialed: true, vmId: kept })
  })

  it('清理空槽时保留中途用 SIWC 上号的槽', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, 2, null)
    await settled()
    const kept = rows()[0].vmId ?? ''
    panel.slots.set(kept, 'siwc')
    await removeLeftovers(client)
    expect([...panel.slots.keys()]).toEqual([kept])
  })
})
