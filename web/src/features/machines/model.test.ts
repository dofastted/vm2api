import { createElement } from 'react'
import type { ClusterApiNode } from '@/types/panel-cluster'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { Resize } from './detail-dialog'
import { fixOf, phaseOf, stageOf } from './guide'
import { HostBand, type Row } from './machine-list'
import {
  DEFAULT_SIZE,
  left,
  machineTone,
  nodeHost,
  sizeOf,
  sizeProblem,
  splitCommand,
  sshCommand,
  usageOf,
} from './model'
import {
  portProblem,
  suggestPorts,
  takenPorts,
  webUrl,
  parsePort,
} from './ports'
import { resizeMachine, type Machine, type MachineJob } from './queries'
import { checkKey, isPrivateKey, lastKey, rememberKey } from './ssh-key'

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
  expect(sizeProblem({ cpus: 4, memory_mb: 512 }, host)).toContain('只有 2 核')
  expect(sizeProblem({ cpus: 2, memory_mb: 512 }, host)).toBeNull()
})

it('SSH 有响应之前不给登录命令，也不说可以登录', () => {
  const now = Date.parse('2026-01-01T00:10:00Z')
  const vm = {
    machine_id: 'abcdef012345',
    kind: 'kvm',
    os: 'debian-12',
    state: 'running',
    ssh_port: 12200,
    started_at: '2026-01-01T00:09:00Z',
  } as Machine
  const usage = (ssh: boolean | null) => ({ cpu: 0, memory: 1, ssh })
  const seen = (ssh: boolean | null, m = vm) => [
    machineTone(m, usage(ssh), now).text,
    sshCommand(m, usage(ssh), '192.0.2.1'),
  ]
  // 端口会被后来的机器重用，主机密钥按机器记，不按端口记。
  expect(seen(true)).toEqual([
    '可登录',
    'ssh -p 12200 debian@192.0.2.1 -o HostKeyAlias=abcdef012345',
  ])
  expect(seen(false)).toEqual(['启动中', null])
  expect(seen(null)).toEqual(['运行中', null])
  const old = { ...vm, started_at: '2026-01-01T00:00:00Z' }
  expect(seen(false, old)).toEqual(['SSH 没响应', null])
  expect(seen(true, { ...vm, state: 'exited', exit_code: 0 })).toEqual([
    '已关机',
    null,
  ])
})

it('KVM 的大小要连 QEMU 自己的内存一起放得下', () => {
  const GiB = 1024 ** 3
  const host = {
    cpu: { total: 4, used: 0 },
    memory: { total: 2 * GiB, used: 0 },
    disk: { total: 50 * GiB, used: 0 },
  } as never
  const vm = { cpus: 1, memory_mb: 1024, disk_gb: 20 }
  expect(sizeProblem(vm, host)).toBeNull()
  expect(sizeProblem({ ...vm, memory_mb: 2048 }, host)).toContain('内存')
  expect(sizeProblem({ cpus: 1, memory_mb: 2048 }, host)).toBeNull()
  expect(sizeProblem({ ...vm, cpus: 1.5 }, host)).toContain('整数')
  expect(sizeProblem({ ...vm, disk_gb: 60 }, host)).toContain('磁盘')
  expect(sizeOf(DEFAULT_SIZE, 'docker')).not.toHaveProperty('disk_gb')
  expect(sizeOf({ ...DEFAULT_SIZE, diskGb: '' }, 'kvm')).toBeNull()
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
      createElement(HostBand, {
        host: r.host,
        rows: [r],
        loading: false,
        error: null,
        onOpen: noop,
        onStart: noop,
        onStop: noop,
        onDelete: noop,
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
    // KVM 还要带上磁盘。
    const vm = { id: 'm2', cpus: 1, memory: 1024 ** 3, disk_gb: 20 }
    await resizeMachine('local', vm, { cpus: 2, memory_mb: 2048, disk_gb: 30 })
    const sent = JSON.parse(vi.mocked(api).mock.lastCall![1]!.body as string)
    expect(sent.current).toEqual({ cpus: 1, memory: 1024 ** 3, disk_gb: 20 })
  })
})

describe('SSH 公钥', () => {
  // 手工拼的假公钥：内容全是 0，不对应任何真实密钥。
  const field = (text: string) =>
    `\0\0${String.fromCharCode(text.length >> 8, text.length & 255)}${text}`
  const ed = `ssh-ed25519 ${btoa(field('ssh-ed25519') + field('\0'.repeat(32)))} me@laptop`
  const rsa = `ssh-rsa ${btoa(field('ssh-rsa') + field('\x01\0\x01') + field('\0'.repeat(257)))} me@pc`
  const state = (text: string) => checkKey(text).state

  it('完整的公钥能用，断成几行或 PuTTY 格式的先接好', () => {
    expect(checkKey(`  ${ed}\n`)).toMatchObject({ state: 'ok', key: ed })
    expect(state(rsa)).toBe('ok')
    expect(checkKey(`${rsa.slice(0, 107)}\n${rsa.slice(107)}`)).toMatchObject({
      state: 'ok',
      key: rsa,
    })
    const data = ed.split(' ')[1]
    expect(
      checkKey(
        `---- BEGIN SSH2 PUBLIC KEY ----\nComment: "my-key"\n${data.slice(0, 40)}\n${data.slice(40)}\n---- END SSH2 PUBLIC KEY ----`
      )
    ).toMatchObject({ state: 'ok', key: `ssh-ed25519 ${data} my-key` })
  })

  it('没复制全、贴错内容的不能用：后端会收下截断的，但建好登不上', () => {
    for (const text of [
      ed.slice(0, 50),
      ed.slice(0, 60),
      'ssh-ed25519',
      '~/.ssh/id_ed25519.pub',
      'cat ~/.ssh/id_ed25519.pub',
      ed.split(' ')[1],
      `${ed}\n${rsa}`,
    ]) {
      expect(state(text), text).toBe('bad')
    }
  })

  it('私钥一律认出来，也不会写进浏览器', () => {
    const body = 'A'.repeat(60)
    const store = new Map<string, string>()
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => store.set(k, v),
    })
    for (const text of [
      '-----BEGIN OPENSSH PRIVATE KEY-----',
      `-----BEGIN RSA PRIVATE KEY-----\n${body}`,
      'PuTTY-User-Key-File-3: ssh-ed25519',
      `b3BlbnNzaC1rZXktdjEA${body}`,
      `MIIEpAIBAAKCAQEA${body}`,
      `MC4CAQAwBQYDK2VwBCIEIA${body}`,
      `${ed}\n-----BEGIN OPENSSH PRIVATE KEY-----`,
    ]) {
      expect(isPrivateKey(text), text).toBe(true)
      expect(state(text), text).toBe('private')
      rememberKey(text)
    }
    expect(store.size).toBe(0)
    rememberKey(ed)
    expect(lastKey()).toBe(ed)
    vi.unstubAllGlobals()
  })

  it('断行的 RSA 公钥里碰巧有一行像 PEM 正文，不当成私钥', () => {
    // 换掉的几个字都在模数里，还是一条完整的公钥。
    const wrapped = `${rsa.slice(0, 150)}\nMII${rsa.slice(153)}`
    expect(wrapped).toMatch(/^MII/m)
    expect(isPrivateKey(wrapped)).toBe(false)
    expect(state(wrapped)).toBe('ok')
  })
})

describe('端口', () => {
  const machine = (over: Partial<Machine>) =>
    ({
      id: 'x',
      name: 'blog',
      state: 'running',
      ports: null,
      ...over,
    }) as Machine
  const taken = takenPorts([
    machine({ ports: ['8080:80/tcp', '5353:53/udp'] }),
    machine({ name: 'db', ports: ['127.0.0.1:6379:6379/tcp'] }),
    machine({ name: 'off', state: 'exited', ports: ['8081:80/tcp'] }),
    machine({ name: 'vm', ssh_port: 12200 }),
  ])
  const problem = (line: string, kvm = false) =>
    portProblem(line.split('\n'), taken, kvm)

  it('默认端口避开已经写过的，关着的机器的也避开', () => {
    expect(suggestPorts('nginx:1.27', taken)).toBe('8082:80')
    expect(suggestPorts('docker.io/library/redis:8', [])).toBe(
      '127.0.0.1:6379:6379'
    )
    expect(suggestPorts('debian:12', taken)).toBe('')
  })

  it('只有真的会撞上才拦', () => {
    expect(problem('8080:80')).toContain('「blog」')
    expect(problem('8080:80')).toContain('8082')
    expect(problem('127.0.0.1:8080:80')).toContain('「blog」')
    expect(problem('12200:80')).toContain('「vm」')
    // 协议不同、网卡不同、对方关着：都能建。
    expect(problem('8080:80/udp')).toBeNull()
    expect(problem('5353:53')).toBeNull()
    expect(problem('192.0.2.1:6379:6379')).toBeNull()
    expect(problem('8081:80')).toBeNull()
  })

  it('写错、写重和 KVM 的 22 端口', () => {
    expect(problem('80')).toContain('写得不对')
    expect(problem('0:80')).toContain('写得不对')
    expect(problem('9000:80\n9000:81')).toContain('写了两遍')
    expect(problem('9000:22')).toBeNull()
    expect(problem('9000:22', true)).toContain('SSH')
  })

  it('网址：IPv6 加方括号，443 用 https，UDP 不给网址', () => {
    const url = (line: string, host: string) =>
      webUrl('nginx', parsePort(line)!, host)
    expect(url('8080:80', '192.0.2.1')).toBe('http://192.0.2.1:8080')
    expect(url('8443:443', '2001:db8::1')).toBe('https://[2001:db8::1]:8443')
    expect(url('8080:80/udp', '192.0.2.1')).toBeNull()
  })
})

describe('创建的进度和结果', () => {
  const job = (over: Partial<MachineJob>) =>
    ({
      id: 'j1',
      machine: null,
      action: 'create',
      status: 'running',
      notice: null,
      ...over,
    }) as MachineJob
  const row = (state: string) =>
    ({ machine: { id: 'c1', machine_id: 'j1', state } }) as Row

  it('任务消失后按同一个 id 找机器；没建完的不说成建好了', () => {
    expect(phaseOf('j1', [job({})], []).at).toBe('running')
    expect(phaseOf('j1', [job({ status: 'failed' })], []).at).toBe('failed')
    expect(phaseOf('j1', [], [row('running')]).at).toBe('ready')
    expect(phaseOf('j1', [], []).at).toBe('missing')
    // 面板重启后任务丢了，留下没建完的；没清理掉的失败也归列表管。
    expect(phaseOf('j1', [], [row('created')]).at).toBe('listed')
    expect(
      phaseOf('j1', [job({ status: 'failed' })], [row('created')]).at
    ).toBe('listed')
    // 建好但马上退出：后端留了提醒，要显示出来。
    const done = job({ status: 'done', machine: 'c1', notice: '退出了' })
    expect(phaseOf('j1', [done], [row('exited')])).toMatchObject({
      at: 'ready',
      notice: done,
    })
  })

  it('认得后端现在会说的话，不认得的不猜', () => {
    expect(fixOf('宿主机端口 8080 已被占用，换一个再试')?.field).toBe('port')
    expect(fixOf('找不到镜像 ngnix，检查名称和标签是否写对')?.field).toBe(
      'image'
    )
    expect(fixOf('名称「web」已被这台宿主机上的其他容器使用')?.field).toBe(
      'name'
    )
    expect(fixOf('no space left on device')).toBeNull()
    expect(stageOf('docker', '准备镜像 启动机器/创建:1')?.now).toBe(0)
    expect(stageOf('kvm', '下载系统镜像 52%（共 325 MB）')).toMatchObject({
      now: 1,
      pct: 52,
    })
    expect(stageOf('kvm', '等另一台机器把系统镜像准备好')?.now).toBe(1)
    expect(stageOf('kvm', '启动机器')?.now).toBe(3)
    expect(stageOf('docker', '以后新加的一步')).toBeNull()
  })
})
