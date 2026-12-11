// Proxies that belong to a user (owner_user_id) or arrive through the integration API are typed by
// outsiders, so this host must never dial them inside its own network: a probe would otherwise scan
// loopback / private ports (SSRF). Platform rows keep using loopback and private forwarders.
import dns from 'node:dns/promises'
import net from 'node:net'
import os from 'node:os'

const BLOCKED = new net.BlockList()
for (const [addr, prefix] of [
  ['0.0.0.0', 8],
  ['10.0.0.0', 8],
  ['100.64.0.0', 10],
  ['127.0.0.0', 8],
  ['169.254.0.0', 16],
  ['172.16.0.0', 12],
  ['192.0.0.0', 24],
  ['192.0.2.0', 24],
  ['192.88.99.0', 24],
  ['192.168.0.0', 16],
  ['198.18.0.0', 15],
  ['198.51.100.0', 24],
  ['203.0.113.0', 24],
  ['224.0.0.0', 4],
  ['240.0.0.0', 4],
]) {
  BLOCKED.addSubnet(addr, prefix, 'ipv4')
}
for (const [addr, prefix] of [
  ['::', 128],
  ['::1', 128],
  ['100::', 64],
  ['2001:db8::', 32],
  ['fc00::', 7],
  ['fe80::', 10],
  ['fec0::', 10],
  ['ff00::', 8],
]) {
  BLOCKED.addSubnet(addr, prefix, 'ipv6')
}

const BLOCKED_SUFFIXES = ['.localhost', '.local', '.internal', '.lan', '.home.arpa', '.localdomain']

/** Extra public addresses of our own (comma separated), on top of this host's interfaces. */
function ownAddresses() {
  const out = new Set()
  for (const a of String(process.env.KIN_PROXY_GUARD_OWN_ADDRESSES || '').split(',')) {
    const ip = parseIpLiteral(a)
    if (ip) out.add(ip)
  }
  for (const list of Object.values(os.networkInterfaces() || {})) {
    for (const i of list || []) out.add(String(i.address || '').toLowerCase())
  }
  return out
}

function parseInetPart(part) {
  if (part === '') return null
  let base = 10
  let digits = part
  if (/^0x/i.test(part)) {
    base = 16
    digits = part.slice(2)
    if (digits === '') return 0
    if (!/^[0-9a-f]+$/i.test(digits)) return null
  } else if (part.length > 1 && part[0] === '0') {
    base = 8
    digits = part.slice(1)
    if (!/^[0-7]+$/.test(digits)) return null
  } else if (!/^[0-9]+$/.test(digits)) {
    return null
  }
  const n = parseInt(digits, base)
  return Number.isSafeInteger(n) && n <= 0xffffffff ? n : null
}

/**
 * Reads host as an IP literal the way inet_aton and browsers do ("2130706433", "0x7f.1", "0177.0.0.1",
 * "127.1" are all 127.0.0.1). Returns the normalized address, or null for a name.
 */
export function parseIpLiteral(value) {
  let host = String(value || '')
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
    .replace(/\.$/, '')
  if (!host) return null
  if (net.isIPv6(host)) return host
  if (net.isIPv4(host)) return host
  const parts = host.split('.')
  if (parts.length > 4) return null
  const nums = parts.map(parseInetPart)
  if (nums.some((n) => n == null)) return null
  const last = nums.length - 1
  let v = 0
  for (let i = 0; i < last; i++) {
    if (nums[i] > 0xff) return null
    v += nums[i] * 2 ** (24 - 8 * i)
  }
  if (nums[last] >= 2 ** (8 * (4 - last))) return null
  v += nums[last]
  return [v >>> 24, (v >>> 16) & 0xff, (v >>> 8) & 0xff, v & 0xff].join('.')
}

/** IPv4 carried inside an IPv6 address (mapped, NAT64, 6to4, IPv4-compatible), or null. */
function embeddedV4(ip6) {
  const groups = expandV6(ip6)
  if (!groups) return null
  const v4 = (hi, lo) => [hi >> 8, hi & 0xff, lo >> 8, lo & 0xff].join('.')
  const zero = (from, to) => groups.slice(from, to).every((g) => g === 0)
  if (zero(0, 5) && (groups[5] === 0xffff || groups[5] === 0)) return v4(groups[6], groups[7])
  if (groups[0] === 0x64 && groups[1] === 0xff9b) return v4(groups[6], groups[7])
  if (groups[0] === 0x2002) return v4(groups[1], groups[2])
  return null
}

/** Eight 16-bit groups of a valid IPv6 literal (dotted IPv4 tail allowed). */
function expandV6(ip) {
  const groupsOf = (s) => {
    const out = []
    for (const p of s ? s.split(':') : []) {
      if (p.includes('.')) {
        const o = p.split('.').map(Number)
        out.push((o[0] << 8) | o[1], (o[2] << 8) | o[3])
      } else out.push(parseInt(p, 16))
    }
    return out
  }
  const halves = ip.split('::')
  const head = groupsOf(halves[0])
  const tail = halves.length > 1 ? groupsOf(halves[1]) : []
  const out = halves.length > 1 ? [...head, ...Array(8 - head.length - tail.length).fill(0), ...tail] : head
  return out.length === 8 ? out : null
}

/** True when ip (a literal) is internal, reserved, or one of our own addresses. */
export function isBlockedAddress(value) {
  const ip = parseIpLiteral(value)
  if (!ip) return true
  if (ip.includes('%')) return true
  if (net.isIPv4(ip)) return BLOCKED.check(ip, 'ipv4') || ownAddresses().has(ip)
  if (!net.isIPv6(ip)) return true
  if (BLOCKED.check(ip, 'ipv6')) return true
  const v4 = embeddedV4(ip)
  if (v4 && isBlockedAddress(v4)) return true
  return ownAddresses().has(ip)
}

/**
 * Checks a proxy host typed by an outsider. Resolves names and refuses when any address is internal.
 * Answers { ok: true, address } (dial this address, not the name: DNS rebinding) or
 * { ok: false, error: 'internal_target' | 'unresolvable' }.
 */
export async function resolveProxyTarget(host, { lookup = dns.lookup } = {}) {
  const name = String(host || '')
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
    .replace(/\.+$/, '')
  if (!name) return { ok: false, error: 'unresolvable' }
  if (name.includes('%')) return { ok: false, error: 'internal_target' }
  const literal = parseIpLiteral(name)
  if (literal)
    return isBlockedAddress(literal) ? { ok: false, error: 'internal_target' } : { ok: true, address: literal }
  if (name === 'localhost' || !name.includes('.') || BLOCKED_SUFFIXES.some((s) => name.endsWith(s))) {
    return { ok: false, error: 'internal_target' }
  }
  let addrs
  try {
    addrs = await lookup(name, { all: true, verbatim: true })
  } catch {
    return { ok: false, error: 'unresolvable' }
  }
  if (!Array.isArray(addrs) || !addrs.length) return { ok: false, error: 'unresolvable' }
  if (addrs.some((a) => isBlockedAddress(a.address))) return { ok: false, error: 'internal_target' }
  return { ok: true, address: addrs[0].address }
}

/** Rows whose target an outsider chose: anything owned by a user. */
export function proxyTargetGuarded(proxy) {
  return Boolean(proxy && String(proxy.owner_user_id || '').trim())
}

export const INTERNAL_TARGET_MESSAGE = '不能用内网地址做代理'
