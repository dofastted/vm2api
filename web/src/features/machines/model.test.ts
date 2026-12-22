import { createElement } from 'react'
import type { ClusterApiNode } from '@/types/panel-cluster'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { Resize } from './detail-dialog'
import { MachineList, type Row } from './machine-list'
import { left, nodeHost, splitCommand, tooBig, usageOf } from './model'
import { resizeMachine } from './queries'

vi.mock('@/lib/api', () => ({ api: vi.fn() }))

describe('用量如实显示', () => {
  const data = { ok: { cpu: 0.5, memory: 100 }, bad: null }

  it('单台读不到是 null，不和「还没读」混在一起', () => {
    expect(usageOf(data, false, 'ok')).toEqual({ cpu: 0.5, memory: 100 })
    expect(usageOf(data, false, 'bad')).toBeNull()
    expect(usageOf(data, false, 'new')).toBeUndefined()
    expect(usageOf(undefined, false, 'ok')).toBeUndefined()
    // 整台宿主机都读不到。
    expect(usageOf(undefined, true, 'ok')).toBeNull()
  })

  it('剩余量向下取整，读不到时不当成 0', () => {
    expect(left({ total: 4, used: 1.04 }, 1)).toBe(2.9)
    expect(left({ total: 4, used: 5 }, 1)).toBe(0)
    expect(left({ total: 4, used: null }, 1)).toBeNull()
  })
})

it('连不上或不支持的节点说明原因，也不显示旧数据', () => {
  const node = (over: object) =>
    ({
      id: 'node-1',
      label: 'n1',
      host: '192.0.2.1',
      platform: 'linux',
      link: { state: 'ready' },
      health: { docker: { ok: true }, host: { cpu_count: 4, cpu_pct: 50 } },
      ...over,
    }) as unknown as ClusterApiNode
  expect(nodeHost(node({}))).toMatchObject({
    blocked: null,
    cpu: { total: 4, used: 2 },
  })
  expect(nodeHost(node({ platform: 'darwin' })).blocked).toContain('macOS')
  const down = nodeHost(node({ link: { state: 'backoff' } }))
  expect(down.blocked).toContain('节点断开')
  expect(down.cpu).toBeNull()
})

it('启动命令按引号拆开，大小按宿主机总量挡住', () => {
  expect(splitCommand(`sh -c "echo 'a b'" ''`)).toEqual([
    'sh',
    '-c',
    `echo 'a b'`,
    '',
  ])
  const host = { cpu: { total: 2, used: 0 }, memory: null } as never
  expect(tooBig({ cpus: 4, memory_mb: 512 }, host)).toContain('只有 2 核')
  expect(tooBig({ cpus: 2, memory_mb: 512 }, host)).toBeNull()
})

describe('分得清「没读到」和「没设上限」', () => {
  const row = (machine: object, outdated: string | null = null) =>
    ({
      outdated,
      host: { id: 'local', name: '本机', address: '', cpu: null, memory: null },
      machine: {
        id: 'm1',
        kind: 'docker',
        name: 'web',
        image: 'nginx',
        state: 'running',
        cpus: null,
        memory: null,
        ports: null,
        ...machine,
      },
      job: undefined,
      usage: { cpu: 0.5, memory: 100 * 1024 ** 2 },
    }) as unknown as Row
  const noop = () => {}
  const list = (r: Row) =>
    renderToStaticMarkup(
      createElement(MachineList, {
        rows: [r],
        creating: [],
        showHost: false,
        onOpen: noop,
        onStart: noop,
        onStop: noop,
        onDismiss: noop,
      })
    )
  const resize = (r: Row) =>
    renderToStaticMarkup(
      createElement(Resize, { row: r, busy: false, onResize: noop })
    )
  const unread = row({ inspected: false })
  const unlimited = row({ inspected: true, ports: [] })

  it('列表', () => {
    expect(list(unlimited)).toContain('未设上限')
    expect(list(unread)).not.toContain('未设上限')
    expect(list(unread)).toContain('上限读不到')
  })

  it('没读到时不能改大小', () => {
    expect(resize(unread)).toContain('读不到')
    expect(resize(unread)).not.toContain('<button')
  })

  it('没设上限时不替用户选档位，也不能直接提交', () => {
    const html = resize(unlimited)
    expect(html).toContain('没设上限')
    expect(html).not.toContain('aria-checked="true"')
    expect(html).toMatch(
      /<button[^>]* disabled=""[^>]*>(<span[^>]*>)?改成这个大小/
    )
    // 设过上限的照常选中现在的大小。
    const set = resize(row({ inspected: true, cpus: 1, memory: 1024 ** 3 }))
    expect(set).toContain('aria-checked="true"')
  })

  it('显示的是旧数据时不能改大小，并说明原因', () => {
    // 不是整 MB：预填的大小和现在不同，按钮本来是可以点的。
    const limits = { inspected: true, cpus: 1, memory: 1024 ** 3 + 4096 }
    const button = /<button[^>]* disabled=""[^>]*>(<span[^>]*>)?改成这个大小/
    const html = resize(row(limits, '列表刷新失败：超时'))
    expect(html).toContain('列表刷新失败：超时')
    expect(html).toMatch(button)
    expect(resize(row(limits))).not.toMatch(button)
  })

  it('改大小时带上页面看到的大小', async () => {
    await resizeMachine(
      'local',
      { id: 'm1', cpus: 1, memory: null },
      { cpus: 2, memory_mb: 2048 }
    )
    const [path, init] = vi.mocked(api).mock.lastCall!
    expect(path).toBe('/api/panel/machines/local/m1/resize')
    expect(JSON.parse(init!.body as string)).toEqual({
      cpus: 2,
      memory_mb: 2048,
      current: { cpus: 1, memory: null },
    })
  })
})
