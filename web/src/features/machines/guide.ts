import type { Row } from './machine-list'
import {
  bytes,
  isBroken,
  jobOf,
  lowLevel,
  machineTone,
  nameOf,
  sshCommand,
  SYSTEMS,
} from './model'
import { at, imageName, LOOPBACK, parsePorts, webUrl } from './ports'
import type { MachineJob, MachineKind } from './queries'

/** 「怎么用」的一步。`copy` 是能直接复制走的命令或地址。 */
export type GuideStep = {
  icon: 'web' | 'plug' | 'terminal' | 'file' | 'user' | 'off'
  title: string
  text?: string
  copy?: string
  /** 刚建好时先不说，详情里才有。 */
  later?: boolean
}

export type Guide = {
  /** KVM 还不能登录：正在启动、超过 5 分钟没响应、还没读到。 */
  waiting: 'boot' | 'stuck' | 'unread' | null
  steps: GuideStep[]
  help: { q: string; a: string }[]
}

export function guideOf({ machine: m, host, usage }: Row): Guide {
  const name = nameOf(m)
  const kvm = m.kind === 'kvm'
  const image = kvm ? '' : m.image
  const nginx = imageName(image) === 'nginx'
  const ports = parsePorts(m.ports)
  const open = ports.filter((p) => p.ip !== LOOPBACK)
  const steps: GuideStep[] = []
  const help: Guide['help'] = []

  const ssh = sshCommand(m, usage, host.address)
  if (ssh) {
    steps.push(
      {
        icon: 'terminal',
        title: '在自己电脑的终端里运行这条命令',
        text: 'Windows 用 PowerShell。第一次会问 yes/no，输入 yes 再按回车。',
        copy: ssh,
      },
      {
        icon: 'user',
        title: `登录后你是用户 ${SYSTEMS.find((s) => s.id === m.os)?.user}`,
        text: '没有密码。要管理员权限时，在命令前面加 sudo。',
      }
    )
    help.push({
      q: '提示 Permission denied (publickey)？',
      a: '这台电脑的密钥和建机器时贴的公钥不是一对。换回当时那台电脑登录；找不到了就删掉重建一台。',
    })
  }
  for (const p of open) {
    const url = webUrl(image, p, host.address)
    steps.push({
      icon: url ? 'web' : 'plug',
      title: url
        ? '用浏览器打开'
        : `连接机器里的 ${p.guest} 端口${p.proto === 'udp' ? '（UDP）' : ''}`,
      copy: url ?? at(p.ip || host.address, p.host),
      text: nginx
        ? '看到「Welcome to nginx」就说明好了。'
        : kvm
          ? `先在虚拟机里把程序跑在 ${p.guest} 端口上，再打开。`
          : undefined,
    })
  }
  if (open.length) {
    help.push({
      q: '打不开？',
      a: `看看宿主机的防火墙和云服务商的安全组，有没有放行 ${open.map((p) => p.host).join('、')} 端口。`,
    })
  }
  for (const p of ports.filter((p) => p.ip === LOOPBACK)) {
    steps.push({
      icon: 'plug',
      title: `在宿主机上连 ${p.guest} 端口`,
      text: '只有宿主机自己能连，外面连不上。',
      copy: at(LOOPBACK, p.host),
    })
  }
  if (!kvm) {
    // 没读到配置时 ports 是 null，不能说成没开端口。
    if (m.ports?.length === 0) {
      steps.push({
        icon: 'off',
        title: '没开端口，外面连不上它',
        text: '端口建好后不能再加。要从外面访问，就删掉重建一台，建的时候开端口。',
      })
    }
    steps.push({
      icon: 'terminal',
      title: '进到机器里执行命令',
      text: '先登录宿主机，再运行这条。输入 exit 退出来。',
      copy: `docker exec -it ${name} sh`,
      later: ports.length > 0,
    })
    if (nginx) {
      steps.push({
        icon: 'file',
        title: '换成自己的网页',
        text: '在宿主机上，把网页文件拷进去。',
        copy: `docker cp ./index.html ${name}:/usr/share/nginx/html/`,
      })
    }
  }

  let waiting: Guide['waiting'] = null
  if (kvm && m.state === 'running' && !ssh) {
    waiting =
      usage?.ssh !== false
        ? 'unread'
        : machineTone(m, usage).text === '启动中'
          ? 'boot'
          : 'stuck'
  }
  return { waiting, steps, help }
}

export type Part = 'logs' | 'size' | 'info'

/** 一台机器有没有问题、先做什么。没有问题为 null。 */
export type Advice = {
  level: 'bad' | 'caution'
  text: string
  go: Part | 'delete'
}

export function adviceOf({ machine: m, job, usage }: Row): Advice | null {
  if (job?.status === 'running') return null
  if (job?.status === 'failed') {
    return { level: 'bad', text: `上次操作失败：${job.error}`, go: 'info' }
  }
  if (isBroken(m)) {
    return {
      level: 'caution',
      text: '创建时被中断了，不能开机。删掉后重新建一台。',
      go: 'delete',
    }
  }
  if (m.state === 'restarting') {
    return {
      level: 'bad',
      text: '程序一启动就退出，正在反复重启。',
      go: 'logs',
    }
  }
  if (job?.notice) return { level: 'caution', text: job.notice, go: 'info' }
  const tone = machineTone(m, usage)
  if (tone.cls === 'bad') {
    return {
      level: 'bad',
      text:
        m.state === 'exited'
          ? `${m.kind === 'kvm' ? '虚拟机' : '程序'}自己退出了（退出码 ${m.exit_code}）。`
          : `状态不对：${tone.text}。`,
      go: 'logs',
    }
  }
  if (tone.text === 'SSH 没响应') {
    return {
      level: 'caution',
      text: '开机超过 5 分钟，SSH 还没响应。',
      go: 'logs',
    }
  }
  if (tone.cls === 'caution' && m.state !== 'running') {
    return { level: 'caution', text: `${tone.text}。`, go: 'info' }
  }
  if (m.state === 'running' && m.memory && usage) {
    const free =
      m.kind === 'kvm'
        ? usage.free
        : usage.memory == null
          ? null
          : m.memory - usage.memory
    if (free != null && lowLevel({ total: m.memory, used: m.memory - free })) {
      return {
        level: 'caution',
        text: `内存只剩 ${bytes(Math.max(0, free), Math.floor)}，快用完了。`,
        go: 'size',
      }
    }
  }
  return null
}

/** 刚建的一台现在怎么样。任务做成后会消失，靠同一个 id 在列表里找到建好的机器。 */
export type Phase =
  | { at: 'running' | 'failed'; job: MachineJob }
  | { at: 'ready'; row: Row; notice: MachineJob | null }
  /** 已经归列表管了：关机了、没建完，或者没清理掉。 */
  | { at: 'listed' }
  | { at: 'missing' }

export function phaseOf(id: string, jobs: MachineJob[], rows: Row[]): Phase {
  const job = jobs.find((j) => j.id === id)
  const row = rows.find((r) => r.machine.machine_id === id)
  if (job?.status === 'running') return { at: 'running', job }
  if (job?.status === 'failed') {
    return row ? { at: 'listed' } : { at: 'failed', job }
  }
  if (!row) return { at: 'missing' }
  const notice = jobOf(jobs, row.machine)
  return row.machine.state === 'running' || notice?.id === id
    ? { at: 'ready', row, notice: notice?.id === id ? notice : null }
    : { at: 'listed' }
}

/**
 * 创建失败后先改哪里。后端只给一句话，没有错误码：只认得它现在会说的这几句，
 * 别的返回 null，由页面原样显示后端的话，不猜原因。
 */
export function fixOf(
  error: string
): { text: string; field?: 'port' | 'image' | 'name' } | null {
  if (/^宿主机端口 \d* ?已被占用/.test(error)) {
    return { text: '换一个从外面访问的端口再建。', field: 'port' }
  }
  if (error.startsWith('找不到镜像 ')) {
    return { text: '检查镜像的名称和标签，改对了再建。', field: 'image' }
  }
  if (/^名称「.*」已被/.test(error)) {
    return { text: '换个名称，或者留空自动起名。', field: 'name' }
  }
  if (/^(拉取镜像失败|下载不到官方校验文件|系统镜像下载中断)/.test(error)) {
    return {
      text: '可以先直接再建一次。还不行，就检查宿主机能不能访问外网。',
    }
  }
  return null
}

/** 不能建 KVM 时怎么办；不认得的原因为 null。 */
export function kvmFix(reason: string): string | null {
  if (reason.startsWith('KVM 虚拟机只支持 amd64 宿主机')) {
    return '这是处理器决定的，改不了。换一台 x86 的宿主机，或者改建 Docker 机器。'
  }
  if (reason.startsWith('这台宿主机没有 /dev/kvm')) {
    return '自己的服务器：在 BIOS 里打开 CPU 虚拟化（VT-x 或 AMD-V）。云服务器：要选支持嵌套虚拟化的机型。也可以改建 Docker 机器。'
  }
  return null
}

/** 创建分几段，每段对应后端会说的步骤（按开头认）。 */
const STAGES: Record<MachineKind, [string, RegExp][]> = {
  docker: [
    ['准备镜像', /^(准备中$|准备镜像 )/],
    ['创建机器', /^创建机器$/],
    ['启动', /^(启动机器|确认机器在运行)$/],
  ],
  kvm: [
    ['准备运行环境', /^(准备中|检查 KVM 运行环境)$|^构建 KVM 运行环境/],
    [
      '下载系统',
      /^(创建机器|读取官方校验文件|等另一台机器把系统镜像准备好)$|^(下载|核对(已下载|下载)的)系统镜像/,
    ],
    ['准备磁盘', /^准备虚拟机磁盘$/],
    ['启动', /^(启动机器|确认机器在运行)$/],
  ],
}

/** 走到哪一段；不认得这一步时为 null，页面只显示后端的原话。 */
export function stageOf(kind: MachineKind, step: string) {
  const now = STAGES[kind].findIndex(([, seen]) => seen.test(step))
  if (now < 0) return null
  const pct = step.match(/(\d+)%/)?.[1]
  return {
    names: STAGES[kind].map(([name]) => name),
    now,
    pct: pct ? Math.min(100, +pct) : null,
  }
}
