import type { ClusterApiNode } from '@/types/panel-cluster'
import { describe, expect, it } from 'vitest'
import { left, nodeHost, splitCommand, tooBig, usageOf } from './model'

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
