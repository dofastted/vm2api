import type { Machine } from './queries'

export type Port = {
  ip: string
  host: string
  guest: string
  proto: 'tcp' | 'udp'
}

export const LOOPBACK = '127.0.0.1'

export function parsePort(line: string): Port | null {
  const m = line
    .trim()
    .match(
      /^(?:(\d{1,3}(?:\.\d{1,3}){3}):)?(\d{1,5}):(\d{1,5})(?:\/(tcp|udp))?$/
    )
  if (!m) return null
  const ok = (n: string) => +n >= 1 && +n <= 65535
  if (!ok(m[2]) || !ok(m[3])) return null
  return {
    ip: m[1] === '0.0.0.0' ? '' : (m[1] ?? ''),
    host: String(+m[2]),
    guest: String(+m[3]),
    proto: m[4] === 'udp' ? 'udp' : 'tcp',
  }
}

export const parsePorts = (lines: string[] | null) =>
  (lines ?? []).flatMap((l) => parsePort(l) ?? [])

export const portText = (p: Port) =>
  `${p.ip ? `${p.ip}:` : ''}${p.host}:${p.guest}${p.proto === 'udp' ? '/udp' : ''}`

export const at = (address: string, port: string | number) =>
  `${address.includes(':') && !address.startsWith('[') ? `[${address}]` : address}:${port}`

export type Taken = Pick<Port, 'ip' | 'host' | 'proto'> & {
  by: string
  up: boolean
}

export function takenPorts(machines: Machine[]): Taken[] {
  return machines.flatMap((m) => {
    const own = {
      by: m.name ?? m.id.slice(0, 12),
      up: ['running', 'restarting', 'paused'].includes(m.state),
    }
    return [
      ...parsePorts(m.ports),
      ...(m.ssh_port
        ? [{ ip: '', host: String(m.ssh_port), proto: 'tcp' as const }]
        : []),
    ].map(({ ip, host, proto }) => ({ ip, host, proto, ...own }))
  })
}

export function freeFrom(start: number, taken: { host: string }[]): string {
  const used = new Set(taken.map((t) => t.host))
  let n = start
  while (used.has(String(n)) && n < 65535) n++
  return String(n)
}

const KNOWN: Record<
  string,
  { guest: string; host: number; web?: boolean; local?: boolean }
> = {
  nginx: { guest: '80', host: 8080, web: true },
  httpd: { guest: '80', host: 8080, web: true },
  caddy: { guest: '80', host: 8080, web: true },
  redis: { guest: '6379', host: 6379, local: true },
}

export const imageName = (image: string) =>
  (image.trim().split('/').pop() ?? '').split(/[:@]/)[0].toLowerCase()

export function suggestPorts(image: string, taken: Taken[]): string {
  const k = KNOWN[imageName(image)]
  if (!k) return ''
  return portText({
    ip: k.local ? LOOPBACK : '',
    host: freeFrom(k.host, taken),
    guest: k.guest,
    proto: 'tcp',
  })
}

const WEB_PORTS = ['80', '443', '3000', '8000', '8080']

export function webUrl(image: string, p: Port, address: string): string | null {
  const web = KNOWN[imageName(image)]?.web || WEB_PORTS.includes(p.guest)
  if (!web || p.proto !== 'tcp') return null
  return `${p.guest === '443' ? 'https' : 'http'}://${at(p.ip || address, p.host)}`
}

export function portProblem(
  lines: string[],
  taken: Taken[],
  kvm: boolean
): string | null {
  const overlap = (a: Pick<Port, 'ip' | 'host' | 'proto'>, b: typeof a) =>
    a.host === b.host &&
    a.proto === b.proto &&
    (!a.ip || !b.ip || a.ip === b.ip)
  const seen: Port[] = []
  for (const line of lines) {
    const p = parsePort(line)
    if (!p) {
      return `端口「${line}」写得不对。两边都要填 1 到 65535 的数字。`
    }
    if (kvm && p.guest === '22' && p.proto === 'tcp') {
      return '22 端口已经留给 SSH 登录，不用再开。'
    }
    if (seen.some((s) => overlap(s, p))) return `端口 ${p.host} 写了两遍。`
    seen.push(p)
    const by = taken.find((t) => t.up && overlap(t, p))?.by
    if (by) {
      return `端口 ${p.host} 已经被「${by}」用了，换一个，比如 ${freeFrom(+p.host + 1, [...taken, ...seen])}。`
    }
  }
  return null
}
