/**
 * SOCKS5 Proxy Pool (SQLite-backed)
 * - Bulk import
 * - 1 proxy ↔ up to N VMs (`config.bind_limit`, default 5)
 * - Auto-assign a proxy with remaining capacity on VM create
 * - Health probe every 5/10/30/60 min
 * - On failure: disable proxy + disable bound VM scheduling
 *
 * Persistence: `proxies` table + `settings.proxy_pool_config`.
 * Working set stays in memory (probe loop mutates it); save() writes through.
 */
import { EventEmitter } from 'node:events'
import net from 'node:net'
import crypto from 'node:crypto'
import tls from 'node:tls'
import { resolveStoreDb } from '../db/database.mjs'
import { ProxiesRepo, proxyColumnValues } from '../db/repos/proxies-repo.mjs'
import { canBindProxyToVm, normalizeOwnerId, proxyOwnerId, vmOwnerId } from '../admin/resource-owner.mjs'
import { validTimezone } from '../core/timezone.mjs'
import { lookupProxyGeo, lookupProxyGeoV6 } from './proxy-geo.mjs'
import {
  DNS_PRIMARY_AUTO,
  DNS_UPSTREAMS,
  LOCAL_EGRESS_ID,
  isLocalEgressId,
  isLocalEgressProxy,
  localEgressIdForNode,
  localEgressNodeId,
  validDnsPrimary,
} from './egress.mjs'
import { normalizeSocksHost, socksEndpoint, socksProxyUrl, socksProxyFamily } from './socks-address.mjs'
import { proxyBlockedReason } from './proxy-policy.mjs'
import { ANTHROPIC_PROBE_TARGET, probeAnthropicDirect, probeAnthropicThroughProxy } from './proxy-anthropic-probe.mjs'
import { canRevealClusterNodes, annotatePublicLocalProxy } from './local-proxy-nodes.mjs'

export const MAX_VMS_PER_PROXY = 5
export const BIND_LIMIT_MIN = 1
export const BIND_LIMIT_MAX = 32
/** Gemini environments per proxy row (`config.bind_limit_gemini`); same range as `bind_limit`. */
export const GEMINI_BIND_LIMIT_DEFAULT = 1
export const PROXY_LABEL_MAX = 64
// Local forwarder rows (127.0.0.1 -> sing-box) are probed one at a time: in parallel, the other probes' SOCKS/TLS
// handshakes ran on the same event loop while one proxy's round trip was being timed, and that wait was counted as
// its latency (the panel showed similar links as 250 -> 1300 ms stairs).
const PROBE_BATCH_CONCURRENCY = 1
/** Greeting-only remote SOCKS checks share the event loop; stagger avoids pile-ups. */
const PROBE_REMOTE_STAGGER_MS = 400
/** The scheduled Anthropic refresh re-checks a row once its answer is this old. */
export const ANTHROPIC_AUTO_MAX_AGE_MS = 30 * 60_000
/** Batch size for incremental persistence during detectGeoAll(). */
const GEO_SAVE_BATCH_SIZE = 50

function encodeProxyRow(p) {
  return {
    ...p,
    bound_vm_id: encodeBoundVmIds(boundVmIdsOf(p)),
    retired_for: p.retired_for ? JSON.stringify(p.retired_for) : null,
  }
}

/**
 * `retired_for` (JSON): the accounts whose slots were retired while bound to this exit, one entry
 * per account. A row written by an older build may hold no column or a single object.
 */
function parseRetiredFor(value) {
  if (!value) return null
  let v = value
  if (typeof v !== 'object') {
    try {
      v = JSON.parse(String(v))
    } catch {
      return null
    }
  }
  const list = (Array.isArray(v) ? v : [v]).filter((e) => e && typeof e === 'object')
  return list.length ? list : null
}

/**
 * An exit that served a retired account is never auto-allocated to a new slot. It is still probed and
 * recovered like any other, so the same account can be bound to it again when it comes back.
 */
export function proxyRetiredFor(p) {
  return parseRetiredFor(p?.retired_for)
}

const retiredAccountKey = (e) => `${e.provider || ''}:${e.account_uuid || String(e.email || '').toLowerCase()}`

function sameRowValues(a, b) {
  if (!a || !b || a.length !== b.length) return false
  for (let i = 0; i < a.length; i += 1) {
    if (!Object.is(a[i], b[i])) return false
  }
  return true
}

export function isRemoteSocksProbeRow(proxy) {
  if (!proxy || isLocalEgressProxy(proxy) || proxy.scheme === 'http') return false
  const host = normalizeSocksHost(proxy.host)
  return !!host && !isLocalForwarderHost(host)
}

const DEFAULT_CONFIG = {
  probe_interval_min: 10, // 5 | 10 | 30 | 60
  probe_timeout_ms: 8000,
  max_failures: 2, // consecutive failures before disable
  // Boot storms (kernel restores, link dialing, bin pushes) starve the very
  // first probe rounds; a failure there describes the storm, not the proxy.
  // Failures inside this window count and surface as 'fail' but cannot cross
  // into dead + cascading slot disable. 0 restores the old verdict.
  boot_grace_min: 10,
  enabled: true,
  disconnect_on_error: false, // experimental: stop slot + tear SOCKS on runtime errors
  geo_timeout_ms: 8000,
  // Bind a proxy -> the slot adopts that exit node's timezone unless the
  // operator pinned one by hand (vm.timezone_source === 'manual').
  follow_proxy_timezone: true,
  bind_limit: MAX_VMS_PER_PROXY,
  // Gemini environments per row. Their use is counted from the Gemini host's own environment
  // list and never stored on the row, so `bind_limit` and `bound_vm_ids` stay Claude-only.
  bind_limit_gemini: GEMINI_BIND_LIMIT_DEFAULT,
  // Transparent-egress DNS tried first; the other built-ins remain as fallback.
  dns_primary: DNS_PRIMARY_AUTO,
  dns_disable_svcb_https: false,
  ipv6_enabled: false,
}

/**
 * A row on the loopback or a private address is a local forwarder (sing-box /
 * clash / 3proxy on this host). Its listener only proves the forwarder is up:
 * the node behind it is only as alive as an application reply through it.
 * Require a real TLS handshake first, then retry with framed DNS over TCP for
 * exits that block TLS or 1.1.1.1. SOCKS CONNECT alone is not enough because
 * sing-box's mixed inbound uses a lazy upstream connection.
 */
const FORWARDER_CONNECT_TARGETS = Object.freeze([
  Object.freeze({ host: '1.1.1.1', port: 443, kind: 'tls', servername: 'one.one.one.one' }),
  Object.freeze({ host: '8.8.8.8', port: 53, kind: 'dns' }),
])

const HTTP_PROBE_TARGET = Object.freeze({ host: '1.1.1.1', port: 443 })

function forwarderDnsQuery() {
  const id = crypto.randomInt(0, 0x10000)
  const labels = ['example', 'com']
  const name = Buffer.concat([
    ...labels.map((label) => Buffer.from([label.length, ...Buffer.from(label)])),
    Buffer.from([0]),
  ])
  const query = Buffer.alloc(12 + name.length + 4)
  query.writeUInt16BE(id, 0)
  query.writeUInt16BE(0x0100, 2)
  query.writeUInt16BE(1, 4)
  name.copy(query, 12)
  query.writeUInt16BE(1, 12 + name.length)
  query.writeUInt16BE(1, 14 + name.length)
  return query
}

export function isLocalForwarderHost(value) {
  const host = String(value || '')
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
  if (!host) return false
  if (host === 'localhost' || host === '::1' || host === '::' || host === '0.0.0.0') return true
  const v4 = host.startsWith('::ffff:') ? host.slice(7) : host
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(v4)
  if (m) {
    const a = Number(m[1])
    const b = Number(m[2])
    if (a === 0 || a === 127 || a === 10) return true
    if (a === 172 && b >= 16 && b <= 31) return true
    if (a === 192 && b === 168) return true
    if (a === 169 && b === 254) return true
    return false
  }
  // Unique-local fc00::/7 and link-local fe80::/10
  if (/^f[cd][0-9a-f]{0,2}:/.test(host)) return true
  if (/^fe[89ab][0-9a-f]?:/.test(host)) return true
  return false
}

export function clampBindLimit(value, fallback = MAX_VMS_PER_PROXY) {
  const n = Number(value)
  if (!Number.isInteger(n)) return fallback
  return Math.min(BIND_LIMIT_MAX, Math.max(BIND_LIMIT_MIN, n))
}

export function parseBoundVmIds(value) {
  if (Array.isArray(value)) return normalizeVmIds(value)
  if (value && typeof value === 'object' && Array.isArray(value.ids)) return normalizeVmIds(value.ids)
  if (value == null || value === '') return []
  const raw = String(value).trim()
  if (!raw) return []
  if (raw.startsWith('[')) {
    try {
      return normalizeVmIds(JSON.parse(raw))
    } catch {
      return []
    }
  }
  if (raw.includes(',')) return normalizeVmIds(raw.split(','))
  return normalizeVmIds([raw])
}

export function encodeBoundVmIds(ids) {
  const next = parseBoundVmIds(ids)
  if (!next.length) return null
  if (next.length === 1) return next[0]
  return JSON.stringify(next)
}

function normalizeVmIds(list, limit = BIND_LIMIT_MAX) {
  const out = []
  const seen = new Set()
  const cap = clampBindLimit(limit, BIND_LIMIT_MAX)
  for (const item of list || []) {
    const id = String(item || '').trim()
    if (!id || seen.has(id)) continue
    seen.add(id)
    out.push(id)
    if (out.length >= cap) break
  }
  return out
}

export function boundVmIdsOf(proxy) {
  if (!proxy) return []
  if (Array.isArray(proxy.bound_vm_ids) && proxy.bound_vm_ids.length) {
    return parseBoundVmIds(proxy.bound_vm_ids)
  }
  return parseBoundVmIds(proxy.bound_vm_id)
}

export function proxyHasVm(proxy, vmId) {
  if (!proxy || !vmId) return false
  return boundVmIdsOf(proxy).includes(String(vmId))
}

/**
 * Flat `geo_*` columns -> one nested object, or null when the row was never
 * resolved. A failed lookup still returns an object (carrying `error`) so the
 * panel can tell "detection failed" from "not detected yet".
 */
export function proxyGeoOf(proxy) {
  if (!proxy) return null
  if (!proxy.geo_checked_at && !proxy.geo_ip && !proxy.geo_error) return null
  return {
    ip: proxy.geo_ip || null,
    country: proxy.geo_country || null,
    country_code: proxy.geo_country_code || null,
    region: proxy.geo_region || null,
    city: proxy.geo_city || null,
    isp: proxy.geo_isp || null,
    timezone: proxy.geo_timezone || null,
    checked_at: proxy.geo_checked_at || null,
    error: proxy.geo_error || null,
  }
}

export function proxyGeoV6Of(proxy) {
  if (!proxy) return null
  if (!proxy.geo_v6_checked_at && !proxy.geo_v6_ip && !proxy.geo_v6_error) return null
  return {
    ip: proxy.geo_v6_ip || null,
    country: proxy.geo_v6_country || null,
    country_code: proxy.geo_v6_country_code || null,
    region: proxy.geo_v6_region || null,
    city: proxy.geo_v6_city || null,
    isp: proxy.geo_v6_isp || null,
    timezone: proxy.geo_v6_timezone || null,
    checked_at: proxy.geo_v6_checked_at || null,
    error: proxy.geo_v6_error || null,
  }
}

function setBoundVmIds(proxy, ids) {
  const next = parseBoundVmIds(ids)
  proxy.bound_vm_ids = next
  proxy.bound_vm_id = next[0] || null
  return next
}

function hydrateProxy(proxy) {
  if (!proxy) return proxy
  const ids = parseBoundVmIds(proxy.bound_vm_ids?.length ? proxy.bound_vm_ids : proxy.bound_vm_id)
  return {
    ...proxy,
    host: normalizeSocksHost(proxy.host) || proxy.host,
    bound_vm_ids: ids,
    bound_vm_id: ids[0] || null,
    retired_for: parseRetiredFor(proxy.retired_for),
  }
}

function uid(prefix = 'px') {
  return `${prefix}-${crypto.randomBytes(4).toString('hex')}`
}

/** Timeouts (`timeout`, `egress_timeout：…`, `egress_tls_timeout：…`) are what a starved, freshly booted machine produces on its own. */
function bootStormShaped(error) {
  return /^(?:[a-z_]+_)?timeout(?:：|$)/.test(String(error || ''))
}

function isSocksPort(value) {
  const port = Number(value)
  return Number.isInteger(port) && port >= 1 && port <= 65535
}

function looksLikeHost(value) {
  const host = String(value || '').trim()
  if (!host || /^\d+$/.test(host)) return false
  return true
}

function localEgressRecord(nodeId = null) {
  return {
    id: localEgressIdForNode(nodeId),
    scheme: 'local',
    kind: 'local',
    host: 'local',
    port: 0,
    username: null,
    password: null,
    raw: 'local',
    enabled: true,
    status: 'ok',
    bound_vm_ids: [],
    created_at: new Date().toISOString(),
  }
}

/** Upstream proxy protocols a pool row can speak; anything else is rejected, not coerced. */
export function proxyScheme(value) {
  const s = String(value ?? '')
    .trim()
    .toLowerCase()
    .replace(/:\/*$/, '')
  if (!s || s === 'socks5' || s === 'socks5h' || s === 'socks') return 'socks5'
  if (s === 'http') return 'http'
  return null
}

function socks5Record({ host, port, username = null, password = null, raw = '', scheme = 'socks5' }) {
  scheme = proxyScheme(scheme)
  if (!scheme) return null
  host = normalizeSocksHost(host)
  if (!looksLikeHost(host) || !isSocksPort(port)) return null
  const user = username == null || username === '' ? null : String(username)
  const pass = user == null ? null : password == null ? '' : String(password)
  return {
    scheme,
    host: String(host).trim(),
    port: Number(port),
    username: user,
    password: pass,
    raw: String(raw || socksEndpoint(host, port)),
  }
}

/** Structured host / port / username / password import. */
export function parseSocks5Fields(fields = {}) {
  return socks5Record({
    host: fields.host,
    port: fields.port,
    username: fields.username ?? fields.user,
    password: fields.password ?? fields.pass,
    raw: fields.raw,
    scheme: fields.scheme ?? fields.protocol ?? fields.type,
  })
}

/** Parse line forms:
 *  socks5://user:pass@host:port
 *  socks5h://user:pass@host:port
 *  http://user:pass@host:port   (HTTP CONNECT proxy)
 *  user:pass@host:port
 *  host:port
 *  host:port:user:pass
 *  user:pass:host:port
 *
 * `defaultScheme` only applies to forms without an explicit `scheme://` prefix.
 */
export function parseSocks5Line(line, defaultScheme = 'socks5') {
  let raw = String(line || '').trim()
  if (!raw || raw.startsWith('#')) return null
  raw = raw.replace(/^['"]|['"]$/g, '').trim()
  try {
    if (/^socks5h?:\/\//i.test(raw)) {
      const u = new URL(raw.replace(/^socks5h:\/\//i, 'socks5://'))
      return socks5Record({
        host: u.hostname,
        port: u.port || 1080,
        username: u.username ? decodeURIComponent(u.username) : null,
        password: u.password ? decodeURIComponent(u.password) : null,
        raw,
      })
    }
    if (/^http:\/\//i.test(raw)) {
      const u = new URL(raw)
      // Only an authority: a path/query here means a pasted page URL, not a proxy.
      if ((u.pathname && u.pathname !== '/') || u.search || u.hash) return null
      return socks5Record({
        scheme: 'http',
        host: u.hostname,
        // WHATWG URL drops :80 for http, so an empty port is the scheme default.
        port: u.port || 80,
        username: u.username ? decodeURIComponent(u.username) : null,
        password: u.password ? decodeURIComponent(u.password) : null,
        raw,
      })
    }
    // https:// would mean TLS to the proxy itself, which no egress path speaks.
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(raw)) return null
    const at = raw.lastIndexOf('@')
    if (at > 0) {
      const cred = raw.slice(0, at)
      const hostPort = raw.slice(at + 1)
      const match = hostPort.match(/^(\[[^\]]+\]|[^:]+):(\d+)$/)
      if (match) {
        const [, host, port] = match
        const colon = cred.indexOf(':')
        return socks5Record({
          scheme: defaultScheme,
          host,
          port,
          username: colon >= 0 ? cred.slice(0, colon) : cred,
          password: colon >= 0 ? cred.slice(colon + 1) : '',
          raw,
        })
      }
      return null
    }
    if (raw.includes('[') || raw.includes(']')) {
      const match = raw.match(/^\[([^\]]+)\]:(\d+)(?::([^:]*)(?::(.*))?)?$/)
      if (!match || !net.isIPv6(match[1])) return null
      return socks5Record({
        scheme: defaultScheme,
        host: match[1],
        port: match[2],
        username: match[3],
        password: match[4],
        raw,
      })
    }
    // A colon-delimited IPv6 endpoint has no unambiguous port boundary.
    if (net.isIPv6(raw) || net.isIPv6(raw.slice(0, raw.lastIndexOf(':')))) return null
    const parts = raw.split(':')
    if (parts.length === 2) {
      return socks5Record({ scheme: defaultScheme, host: parts[0], port: parts[1], raw })
    }
    if (parts.length === 3 && looksLikeHost(parts[0]) && isSocksPort(parts[1])) {
      return socks5Record({
        scheme: defaultScheme,
        host: parts[0],
        port: parts[1],
        username: parts[2],
        password: '',
        raw,
      })
    }
    if (parts.length >= 4 && looksLikeHost(parts[0]) && isSocksPort(parts[1])) {
      return socks5Record({
        scheme: defaultScheme,
        host: parts[0],
        port: parts[1],
        username: parts[2],
        password: parts.slice(3).join(':'),
        raw,
      })
    }
    if (parts.length >= 4 && isSocksPort(parts[parts.length - 1]) && looksLikeHost(parts[parts.length - 2])) {
      return socks5Record({
        scheme: defaultScheme,
        host: parts[parts.length - 2],
        port: parts[parts.length - 1],
        username: parts[0],
        password: parts.slice(1, parts.length - 2).join(':'),
        raw,
      })
    }
  } catch {
    return null
  }
  return null
}

/** Emits 'change' whenever proxy health or bindings may have moved (panel live stream). */
export class ProxyPool extends EventEmitter {
  constructor({
    dataDir,
    db,
    onDisableVm,
    onDisconnectVm,
    onEnableVm,
    egressCheck,
    repairEgress,
    usesHostEgress = () => true,
    geoLookup,
    geoV6Lookup,
    vmNodeOf,
    localExitUrl,
    localExitHealth,
    // Test seam for the api.anthropic.com check: a stand-in target and the CA
    // that signs its certificate. Production passes neither, so the target is
    // api.anthropic.com:443 and verification uses the system trust store.
    anthropicProbe = {},
    pgPool = null,
  } = {}) {
    super()
    // One listener per open panel stream.
    this.setMaxListeners(100)
    this.db = resolveStoreDb({ db, dataDir })
    this._pgPool = pgPool || null
    this.repo = new ProxiesRepo(this.db, this._pgPool ? { pgPool: this._pgPool } : undefined)
    this.onDisableVm = onDisableVm // (vmId, reason, proxyId) => void
    this.onDisconnectVm = onDisconnectVm // (vmId, reason, proxyId) => void — experimental tear-down
    this.onEnableVm = onEnableVm // (vmId, reason, proxyId) => void
    this.egressCheck = egressCheck
    this.repairEgress = repairEgress
    this.usesHostEgress = usesHostEgress
    // Injectable so geo detection is testable without leaving the machine.
    this.geoLookup = geoLookup || lookupProxyGeo
    this.geoV6Lookup = geoV6Lookup || lookupProxyGeoV6
    // Per-node local egress: which node a slot runs on, and how to reach / check that node's own route.
    this.vmNodeOf = vmNodeOf // (vmId) => nodeId | null
    this.localExitUrl = localExitUrl // (nodeId) => SOCKS url through the node
    this.localExitHealth = localExitHealth // (nodeId) => { ok, latency_ms, error }
    this.state = { config: { ...DEFAULT_CONFIG }, proxies: [] }
    this._timer = null
    this._probing = false
    // A restored process re-litigates proxy health from a cold, busy machine:
    // probe failures right after boot are boot-storm evidence, not proxy death.
    this._bootAt = Date.now()
    this._activeProbes = new WeakMap()
    this._probeSockets = new Map()
    // api.anthropic.com reachability: informational, in memory, never saved.
    // Kept out of the proxy rows so no health code path can read or write it.
    this._anthropicTarget = anthropicProbe.target || ANTHROPIC_PROBE_TARGET
    this._anthropicCa = anthropicProbe.ca
    this._anthropicResults = new Map()
    this._activeAnthropicProbes = new Map()
    this._anthropicSweeping = false
    // Node exits are not pool rows: px-local's geo is the control plane's, a node slot leaves elsewhere.
    this._exitGeo = new Map()
    this._byId = new Map()
    this._byVmId = new Map()
    this._persistedRows = new Map()
    this._persistedConfigKey = null
    this._baselineEpoch = 0
    this._pgSaveChain = Promise.resolve()
    this._pgSaveDirty = false
    this._pgSaveScheduled = false
    this._pgSaveGeneration = 0
    this._pgDirtyRetained = false
    this.load()
  }

  _rebuildIndexes() {
    this._byId.clear()
    this._byVmId.clear()
    for (const p of this.state.proxies) {
      if (!p?.id) continue
      this._byId.set(p.id, p)
      for (const vmId of boundVmIdsOf(p)) {
        if (!this._byVmId.has(vmId)) this._byVmId.set(vmId, p)
      }
    }
  }

  _indexProxy(p, prevVmIds = null) {
    if (!p?.id) return
    if (prevVmIds) {
      for (const vmId of prevVmIds) {
        if (this._byVmId.get(vmId)?.id === p.id) this._byVmId.delete(vmId)
      }
    }
    this._byId.set(p.id, p)
    for (const vmId of boundVmIdsOf(p)) {
      this._byVmId.set(vmId, p)
    }
  }

  _unindexProxy(p) {
    if (!p?.id) return
    this._byId.delete(p.id)
    for (const vmId of boundVmIdsOf(p)) {
      if (this._byVmId.get(vmId)?.id === p.id) this._byVmId.delete(vmId)
    }
  }

  _setBoundVmIds(p, ids) {
    const prev = boundVmIdsOf(p)
    const next = setBoundVmIds(p, ids)
    this._indexProxy(p, prev)
    return next
  }

  _rawById(proxyId) {
    if (!proxyId) return null
    const id = String(proxyId)
    const hit = this._byId.get(id)
    if (hit && hit.id === id) return hit
    if (this._byId.size !== this.state.proxies.length) {
      this._rebuildIndexes()
      return this._byId.get(id) || null
    }
    return null
  }

  _rawByVmId(vmId) {
    if (!vmId) return null
    const id = String(vmId)
    const hit = this._byVmId.get(id)
    if (hit && this._byId.get(hit.id) === hit && proxyHasVm(hit, id)) return hit
    if (hit || this._byId.size !== this.state.proxies.length) {
      this._rebuildIndexes()
      const refreshed = this._byVmId.get(id)
      if (refreshed && proxyHasVm(refreshed, id)) return refreshed
    }
    return null
  }

  /** O(1) redacted lookup by proxy id (returns public view, never plaintext credentials). */
  getById(proxyId) {
    const p = this._rawById(proxyId)
    return p ? this.publicProxy(p) : null
  }

  /** O(1) redacted lookup of the proxy bound to `vmId` (returns public view, never plaintext credentials). */
  findByVmId(vmId) {
    const p = this._rawByVmId(vmId)
    return p ? this.publicProxy(p) : null
  }

  /** O(1) copy of the effective pool config without snapshotting every proxy row. */
  getConfig() {
    return {
      ...this.state.config,
      bind_limit: this.bindLimit(),
      bind_limit_gemini: this.bindLimitFor('gemini'),
    }
  }

  _resetPersistedBaseline() {
    this._baselineEpoch += 1
    this._persistedConfigKey = JSON.stringify({ ...this.state.config })
    this._persistedRows.clear()
    for (const p of this.state.proxies) {
      if (!p?.id) continue
      this._persistedRows.set(p.id, proxyColumnValues(encodeProxyRow(p)))
    }
    this._pgSaveDirty = false
    this._pgDirtyRetained = false
    this._rebuildIndexes()
  }

  _computePgDiff() {
    const configSnap = { ...this.state.config }
    const configKey = JSON.stringify(configSnap)
    const configChanged = configKey !== this._persistedConfigKey
    const liveIds = new Set()
    const upserts = []
    const upsertVals = []
    for (const p of this.state.proxies) {
      if (!p?.id) continue
      liveIds.add(p.id)
      const encoded = encodeProxyRow(p)
      const vals = proxyColumnValues(encoded)
      if (!sameRowValues(this._persistedRows.get(p.id), vals)) {
        upserts.push(encoded)
        upsertVals.push(vals)
      }
    }
    const deleteIds = []
    for (const id of this._persistedRows.keys()) {
      if (!liveIds.has(id)) deleteIds.push(id)
    }
    return { configSnap, configKey, configChanged, upserts, upsertVals, deleteIds }
  }

  _schedulePgFlush(repoRef) {
    if (this._pgSaveScheduled) return
    this._pgSaveScheduled = true
    this._pgSaveChain = this._pgSaveChain
      .then(() => this._flushPgDiff(repoRef))
      .catch((err) => {
        console.warn('[proxy-pool] async PG save failed:', err?.message || err)
      })
  }

  async _flushPgDiff(repoRef) {
    let failed = false
    let startedGen = this._pgSaveGeneration
    let baselineEpoch = this._baselineEpoch
    try {
      while (this._pgSaveDirty) {
        startedGen = this._pgSaveGeneration
        baselineEpoch = this._baselineEpoch
        this._pgSaveDirty = false
        if (this.repo !== repoRef || this._baselineEpoch !== baselineEpoch) return
        const { configSnap, configKey, configChanged, upserts, upsertVals, deleteIds } = this._computePgDiff()
        if (!configChanged && !upserts.length && !deleteIds.length) {
          this._pgDirtyRetained = false
          continue
        }
        if (configChanged) {
          await repoRef.setConfigAsync(configSnap)
          if (this.repo !== repoRef || this._baselineEpoch !== baselineEpoch) return
          this._persistedConfigKey = configKey
        }
        if (deleteIds.length) {
          await repoRef.deleteByIdsAsync(deleteIds)
          if (this.repo !== repoRef || this._baselineEpoch !== baselineEpoch) return
          for (const id of deleteIds) this._persistedRows.delete(id)
        }
        if (upserts.length) {
          await repoRef.upsertManyAsync(upserts)
          if (this.repo !== repoRef || this._baselineEpoch !== baselineEpoch) return
          for (let i = 0; i < upserts.length; i += 1) {
            this._persistedRows.set(upserts[i].id, upsertVals[i])
          }
        }
        this._pgDirtyRetained = false
      }
    } catch (err) {
      failed = true
      if (this.repo === repoRef && this._baselineEpoch === baselineEpoch) {
        this._pgDirtyRetained = true
        if (this._pgSaveGeneration === startedGen) this._pgSaveDirty = false
      }
      throw err
    } finally {
      this._pgSaveScheduled = false
      if (this.repo === repoRef && this._pgSaveDirty && (!failed || this._pgSaveGeneration !== startedGen)) {
        this._schedulePgFlush(repoRef)
      }
    }
  }

  /** Re-read working set from DB (startup + post-restore). */
  load() {
    try {
      this.state.config = { ...DEFAULT_CONFIG, ...(this.repo.getConfig({}) || {}) }
      this.state.proxies = this.repo.loadAll().map(hydrateProxy)
      this._resetPersistedBaseline()
    } catch {
      this.state = { config: { ...DEFAULT_CONFIG }, proxies: [] }
      this._baselineEpoch += 1
      this._persistedRows.clear()
      this._persistedConfigKey = null
      this._pgSaveDirty = false
      this._pgDirtyRetained = false
      this._rebuildIndexes()
    }
    // Rows may have been rewritten underneath us (restore, rebind): old answers are stale.
    this._anthropicResults?.clear()
  }

  async loadAsync() {
    try {
      const [cfg, rows] = await Promise.all([this.repo.getConfigAsync({}), this.repo.loadAllAsync()])
      this.state.config = { ...DEFAULT_CONFIG, ...(cfg || {}) }
      this.state.proxies = rows.map(hydrateProxy)
      this._resetPersistedBaseline()
    } catch {
      this.state = { config: { ...DEFAULT_CONFIG }, proxies: [] }
      this._baselineEpoch += 1
      this._persistedRows.clear()
      this._persistedConfigKey = null
      this._pgSaveDirty = false
      this._pgDirtyRetained = false
      this._rebuildIndexes()
    }
    this._anthropicResults?.clear()
  }

  reload() {
    this.load()
  }

  /** Re-bind to a fresh DB connection (after backup restore) and re-read. */
  rebind(db, { pgPool = null } = {}) {
    this.db = db
    this.repo = new ProxiesRepo(db, pgPool ? { pgPool } : undefined)
    this._pgSaveDirty = false
    this._pgDirtyRetained = false
    this.load()
  }

  save() {
    // Batched rewrites (local-row migration) persist once at the end.
    if (this._saveDeferred) {
      this._savePending = true
      return
    }
    if (typeof this.repo?._resolvePgPool === 'function' && this.repo._resolvePgPool()) {
      this._pgSaveDirty = true
      this._pgSaveGeneration += 1
      this._schedulePgFlush(this.repo)
      this.emit('change')
      return
    }
    const configSnap = { ...this.state.config }
    const proxiesSnap = this.state.proxies.map(encodeProxyRow)
    this.repo.setConfig(configSnap)
    this.repo.replaceAll(proxiesSnap)
    this._resetPersistedBaseline()
    this.emit('change')
  }

  /** Wait for any in-flight async PostgreSQL persistence to finish (shutdown / tests). */
  async flush() {
    for (;;) {
      const pending = this._pgSaveChain
      await pending
      if (this._pgSaveChain === pending) return
    }
  }

  /**
   * Live health per bound VM for the panel stream: what a VM row shows next to
   * its SOCKS5 chip, refreshed on every probe instead of the list poll.
   */
  liveStatusByVm() {
    const out = {}
    for (const p of this.state.proxies) {
      const view = {
        id: p.id,
        status: p.status ?? null,
        enabled: p.enabled ?? null,
        blocked_reason: proxyBlockedReason(p, this.state.config.ipv6_enabled) || null,
        latency_ms: p.latency_ms ?? null,
        last_error: p.last_error || null,
        last_probe_at: p.last_probe_at || null,
      }
      for (const vmId of boundVmIdsOf(p)) out[vmId] = view
    }
    return out
  }

  bindLimit() {
    return clampBindLimit(this.state.config?.bind_limit, MAX_VMS_PER_PROXY)
  }

  /** Per-row cap for one kind of user: `gemini` reads `bind_limit_gemini`, anything else `bind_limit`. */
  bindLimitFor(kind) {
    if (kind === 'gemini') return clampBindLimit(this.state.config?.bind_limit_gemini, GEMINI_BIND_LIMIT_DEFAULT)
    return this.bindLimit()
  }

  snapshot({ ownerUserId = undefined } = {}) {
    const limit = this.bindLimit()
    const owner = ownerUserId === undefined ? undefined : normalizeOwnerId(ownerUserId)
    const proxies =
      ownerUserId === undefined ? this.state.proxies : this.state.proxies.filter((p) => proxyOwnerId(p) === owner)
    const available = proxies.filter((p) => !proxyBlockedReason(p, this.state.config.ipv6_enabled))
    const unused = available.filter((p) => p.enabled && boundVmIdsOf(p).length === 0 && p.status !== 'dead').length
    const open = available.filter((p) => p.enabled && p.status !== 'dead' && boundVmIdsOf(p).length < limit).length
    const bound = proxies.filter((p) => boundVmIdsOf(p).length > 0).length
    const dead = proxies.filter((p) => !p.enabled || p.status === 'dead').length
    const ok = available.filter((p) => p.enabled && p.status === 'ok').length
    const slotsUsed = proxies.reduce((n, p) => n + boundVmIdsOf(p).length, 0)
    return {
      config: { ...this.state.config, bind_limit: limit, bind_limit_gemini: this.bindLimitFor('gemini') },
      totals: {
        total: proxies.length,
        free: unused,
        open,
        bound,
        ok,
        dead,
        blocked: proxies.length - available.length,
        probing: this._probing,
        slots_used: slotsUsed,
        slots_cap: proxies.length * limit,
        bind_limit: limit,
      },
      proxies: proxies.map((p) => this.publicProxy(p)),
    }
  }

  /**
   * Panel-facing snapshot. Quota is still the shared px-local row; this only
   * attaches per-node bound groups for admin and redacts node names / other
   * tenants' VM ids for `user`.
   */
  panelSnapshot({ role = 'admin', ownerUserId = undefined, vms = [], nodes = [] } = {}) {
    const reveal = canRevealClusterNodes(role)
    const owner = role === 'user' ? normalizeOwnerId(ownerUserId) : undefined
    const snap = this.snapshot({
      ownerUserId: role === 'user' ? (owner ?? '__missing_tenant_id__') : undefined,
    })
    const vmList = Array.isArray(vms) ? vms : []
    const nodeList = Array.isArray(nodes) ? nodes : []
    const ownerVmIds = owner ? new Set(vmList.filter((vm) => vmOwnerId(vm) === owner).map((vm) => String(vm.id))) : null
    if (owner) {
      const shown = new Set(snap.proxies.map((p) => p.id))
      const locals = this.state.proxies.filter(
        (p) => isLocalEgressProxy(p) && !shown.has(p.id) && boundVmIdsOf(p).some((id) => ownerVmIds.has(String(id))),
      )
      snap.proxies.unshift(...locals.map((p) => this.publicProxy(p)))
    }
    snap.proxies = snap.proxies
      .map((p) => annotatePublicLocalProxy(p, { reveal, nodes: nodeList, ownerVmIds }))
      .filter(Boolean)
    return snap
  }

  publicProxy(p) {
    const ids = boundVmIdsOf(p)
    const limit = this.bindLimit()
    const blocked = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    return {
      id: p.id,
      host: p.host,
      port: p.port,
      label: p.label || null,
      has_auth: !!(p.username || p.password),
      status: p.status, // unknown | ok | fail | dead
      enabled: p.enabled,
      blocked_reason: blocked,
      address_family: socksProxyFamily(p) || null,
      owner_user_id: proxyOwnerId(p),
      bound_vm_id: ids[0] || null,
      bound_vm_ids: ids,
      bound_count: ids.length,
      bind_limit: limit,
      consecutive_failures: p.consecutive_failures || 0,
      latency_ms: p.latency_ms ?? null,
      last_probe_at: p.last_probe_at || null,
      last_error: p.last_error || null,
      retired_for: proxyRetiredFor(p),
      created_at: p.created_at,
      kind: isLocalEgressProxy(p) ? 'local' : p.scheme || 'socks5',
      node_id: isLocalEgressProxy(p) ? localEgressNodeId(p.id) : undefined,
      scheme: isLocalEgressProxy(p) ? 'local' : p.scheme || 'socks5',
      domain_forward: !!p.domain_forward,
      dns_disable_svcb_https: !!p.dns_disable_svcb_https,
      geo: proxyGeoOf(p),
      geo_v6: proxyGeoV6Of(p),
      anthropic: this._anthropicResultOf(p),
    }
  }

  /** The control plane's local row (`px-local`). */
  ensureLocal() {
    return this.ensureLocalForNode(null)
  }

  /** One local row per VPS: `px-local` for the control plane, `px-local-<nodeId>` per node. */
  ensureLocalForNode(nodeId = null) {
    const id = localEgressIdForNode(nodeId)
    const existing = this._rawById(id)
    if (existing) return { ok: true, created: false, proxy: this.publicProxy(existing) }
    const proxy = localEgressRecord(nodeId)
    const after = this.state.proxies.reduce((at, p, i) => (isLocalEgressProxy(p) ? i + 1 : at), 0)
    this.state.proxies.splice(after, 0, proxy)
    this._indexProxy(proxy)
    this.save()
    return { ok: true, created: true, proxy: this.publicProxy(proxy) }
  }

  /**
   * Keep node local rows in step with the cluster: a row per node once local
   * egress is in use, and drop rows of removed nodes that hold no slot.
   */
  syncLocalNodes(nodeIds = []) {
    if (!this.state.proxies.some((p) => p.id === LOCAL_EGRESS_ID)) return { created: [], removed: [] }
    const wanted = new Set(nodeIds.map((id) => localEgressIdForNode(id)).filter((id) => id !== LOCAL_EGRESS_ID))
    const created = []
    for (const id of wanted) {
      if (this.state.proxies.some((p) => p.id === id)) continue
      this.ensureLocalForNode(localEgressNodeId(id))
      created.push(id)
    }
    const removed = this.state.proxies
      .filter((p) => localEgressNodeId(p.id) && !wanted.has(p.id) && !boundVmIdsOf(p).length)
      .map((p) => p.id)
    if (removed.length) {
      const removedSet = new Set(removed)
      this.state.proxies = this.state.proxies.filter((p) => !removedSet.has(p.id))
      for (const id of removed) {
        this._byId.delete(id)
        this._anthropicResults.delete(id)
      }
      this.save()
    }
    if (created.length || removed.length) this.emit('change')
    return { created, removed }
  }

  _vmNodeOrUndefined(vmId) {
    try {
      return this.vmNodeOf?.(vmId)
    } catch {
      return undefined
    }
  }

  /** Re-probe one node's local row (its SSH link just changed state). */
  async probeLocalNode(nodeId) {
    const p = this.state.proxies.find((x) => x.id === localEgressIdForNode(nodeId) && localEgressNodeId(x.id))
    // An operator-disabled row stays out of automatic probes, as in probeAll.
    if (!p || !p.enabled) return null
    const result = await this._probeAndApply(p)
    this.save()
    return result
  }

  /** The local row a slot must use: its own node's, else the control plane's. */
  localTargetForVm(vmId) {
    return localEgressIdForNode(this._vmNodeOrUndefined(vmId) || null)
  }

  /**
   * Which local row a request for `proxyId` lands on when the slot runs on
   * `nodeId` (null = control plane). The generic px-local resolves to the
   * slot's own VPS; another machine's local row is refused.
   */
  resolveLocalTarget(proxyId, nodeId) {
    const target = localEgressIdForNode(nodeId || null)
    if (proxyId !== target && proxyId !== LOCAL_EGRESS_ID) {
      return { ok: false, error: 'local_proxy_node_mismatch', expected: target }
    }
    const targetNode = localEgressNodeId(target)
    if (targetNode) this.ensureLocalForNode(targetNode)
    return { ok: true, id: target }
  }

  /**
   * Move slots off a local row that is not their own VPS's (the shared
   * px-local before per-node rows). Returns the moves so the caller can
   * rewrite each slot's recorded proxy.
   */
  adoptNodeLocalBindings() {
    const moves = []
    this._rebuildIndexes()
    this._saveDeferred = true
    try {
      this._adoptNodeLocalBindings(moves)
    } finally {
      this._saveDeferred = false
      if (this._savePending) {
        this._savePending = false
        this.save()
      }
    }
    return moves
  }

  _adoptNodeLocalBindings(moves) {
    for (const p of this.state.proxies.filter((x) => isLocalEgressProxy(x))) {
      for (const vmId of boundVmIdsOf(p)) {
        // `undefined` = the slot no longer exists; leave stale ids where they are.
        if (this.vmNodeOf && this._vmNodeOrUndefined(vmId) === undefined) continue
        const target = this.localTargetForVm(vmId)
        if (target === p.id) continue
        const bound = this.bind(target, vmId, { force: true })
        if (bound.ok) moves.push({ vm_id: vmId, from: p.id, to: target })
      }
    }
  }

  _findSocksRow(parsed) {
    const key = (p) => JSON.stringify([p.scheme || 'socks5', p.host, p.port, p.username || '', p.password || ''])
    const wanted = key(parsed)
    return this.state.proxies.find((p) => key(p) === wanted) || null
  }

  /** Public view of the SOCKS row with these credentials, or null. Never creates. */
  findSocks(fields = {}) {
    const parsed = parseSocks5Fields(fields)
    const found = parsed ? this._findSocksRow(parsed) : null
    return found ? this.publicProxy(found) : null
  }

  /**
   * Return the SOCKS row with this host/port/username/password, creating it
   * when absent. Same credentials must not allocate a second id.
   */
  ensureSocks(fields = {}, { ownerUserId = null, label = null } = {}) {
    const parsed = parseSocks5Fields(fields)
    if (!parsed) return { ok: false, error: 'invalid_proxy' }
    const found = this._findSocksRow(parsed)
    if (found) return { ok: true, created: false, proxy: this._withAuth(found) }
    const imported = this.importParsed([parsed], { ownerUserId })
    const id = imported.items[0]?.id
    const row = this.state.proxies.find((p) => p.id === id)
    if (!row) return { ok: false, error: 'proxy_import_failed' }
    const name = label == null ? '' : String(label).trim().slice(0, 80)
    if (name) {
      row.label = name
      this.save()
    }
    return { ok: true, created: true, proxy: this._withAuth(row) }
  }

  importLines(text, extra = {}) {
    // Protocol for rows that do not name one themselves (bare host:port, fields
    // without scheme). Callers validate it; an unknown value falls back to SOCKS5.
    const defaultScheme = proxyScheme(extra.defaultScheme) || 'socks5'
    const parsed = []
    for (const line of String(text || '').split(/\r?\n/)) {
      if (!String(line || '').trim()) continue
      parsed.push(parseSocks5Line(line, defaultScheme) || { __invalid: String(line).trim() })
    }
    const fields = extra.fields || extra.proxies || extra.entries || []
    for (const item of Array.isArray(fields) ? fields : [fields]) {
      if (!item || typeof item !== 'object') continue
      parsed.push(
        parseSocks5Fields({ ...item, scheme: item.scheme ?? item.protocol ?? item.type ?? defaultScheme }) || {
          __invalid: `${item.host || ''}:${item.port || ''}`,
        },
      )
    }
    if (extra.host || extra.port) {
      parsed.push(
        parseSocks5Fields({ ...extra, scheme: extra.scheme ?? defaultScheme }) || {
          __invalid: `${extra.host || ''}:${extra.port || ''}`,
        },
      )
    }
    return this.importParsed(parsed, extra)
  }

  importParsed(records = [], extra = {}) {
    const added = []
    const skipped = []
    // Credentials can select distinct proxies at the same endpoint. Encode a
    // tuple so colons inside credentials cannot collide with field separators.
    const proxyKey = (p) => JSON.stringify([p.scheme || 'socks5', p.host, p.port, p.username || '', p.password || ''])
    const existing = new Set(this.state.proxies.map(proxyKey))
    for (const parsed of records) {
      if (!parsed || parsed.__invalid || !parsed.host || !parsed.port) {
        const label = parsed?.__invalid || ''
        if (label)
          skipped.push({
            line: label,
            reason: 'parse_failed',
            message:
              'Invalid proxy endpoint; use socks5://, http:// or host:port (IPv6 requires [host]:port or socks5h://[host]:port)',
          })
        continue
      }
      const key = proxyKey(parsed)
      if (existing.has(key)) {
        skipped.push({ line: socksEndpoint(parsed.host, parsed.port), reason: 'duplicate' })
        continue
      }
      existing.add(key)
      const proxy = {
        id: uid('px'),
        scheme: parsed.scheme || 'socks5',
        host: parsed.host,
        port: parsed.port,
        username: parsed.username,
        password: parsed.password,
        raw: parsed.raw,
        status: 'unknown',
        enabled: true,
        owner_user_id: normalizeOwnerId(extra.ownerUserId || extra.owner_user_id),
        bound_vm_id: null,
        bound_vm_ids: [],
        consecutive_failures: 0,
        latency_ms: null,
        last_probe_at: null,
        last_error: null,
        created_at: new Date().toISOString(),
        // The pool key is the default for rows added later: without this a
        // pool set to block SVCB/HTTPS would silently stop applying to
        // anything imported after the switch was turned on.
        dns_disable_svcb_https: this.state.config.dns_disable_svcb_https === true,
      }
      this.state.proxies.push(proxy)
      this._indexProxy(proxy)
      added.push(this.publicProxy(proxy))
    }
    this.save()
    return { added: added.length, skipped: skipped.length, items: added, skip_details: skipped.slice(0, 20) }
  }

  /**
   * Restore pool↔VM binding after start/restart.
   * Prefer an existing bind, then the VM's last proxy id, then a free allocate
   * under the same ownership options as `allocateForVm`.
   */
  ensureBoundToVm(vmId, preferredId = null, allocation = {}) {
    if (!vmId) return null
    if (this.state.proxies.some((p) => proxyHasVm(p, vmId) && proxyBlockedReason(p, this.state.config.ipv6_enabled)))
      return null
    const existing = this.getProxyForVm(vmId)
    if (existing) return existing
    if (preferredId) {
      const preferred = this.state.proxies.find((p) => p.id === preferredId)
      if (proxyBlockedReason(preferred, this.state.config.ipv6_enabled)) return null
      const bound = this.bind(preferredId, vmId)
      if (bound.ok) return this.getProxyForVm(vmId)
    }
    return this.allocateForVm(vmId, allocation)
  }

  /** Allocate one healthy proxy with remaining capacity and bind to vmId */
  allocateForVm(vmId, { ownerUserId = null, role = 'admin', allowPlatformFallback = false } = {}) {
    if (!vmId) return null
    if (this.state.proxies.some((p) => proxyHasVm(p, vmId) && proxyBlockedReason(p, this.state.config.ipv6_enabled)))
      return null
    const existing = this.state.proxies.find(
      (p) => p.enabled && !proxyBlockedReason(p, this.state.config.ipv6_enabled) && proxyHasVm(p, vmId),
    )
    if (existing) return this.publicProxy(existing)

    const limit = this.bindLimit()
    const owner = normalizeOwnerId(ownerUserId)
    const localTarget = this.localTargetForVm(vmId)
    if (localTarget !== LOCAL_EGRESS_ID && this.state.proxies.some((p) => p.id === LOCAL_EGRESS_ID)) {
      this.ensureLocalForNode(localEgressNodeId(localTarget))
    }
    const eligible = (p) => {
      if (isLocalEgressProxy(p) && p.id !== localTarget) return false
      if (!p.enabled || p.status === 'dead' || p.status === 'fail') return false
      if (proxyBlockedReason(p, this.state.config.ipv6_enabled)) return false
      if (boundVmIdsOf(p).length >= limit) return false
      if (proxyRetiredFor(p)) return false
      return true
    }
    let candidates = this.state.proxies.filter((p) => eligible(p) && proxyOwnerId(p) === owner)
    if (candidates.length === 0 && owner && allowPlatformFallback) {
      candidates = this.state.proxies.filter((p) => eligible(p) && proxyOwnerId(p) === null)
    }
    candidates.sort((a, b) => {
      const score = (x) => (x.status === 'ok' ? 0 : x.status === 'unknown' ? 1 : 2)
      if (score(a) !== score(b)) return score(a) - score(b)
      return boundVmIdsOf(a).length - boundVmIdsOf(b).length
    })
    const pick = candidates[0]
    if (!pick) return null
    const bound = this.bind(pick.id, vmId, { role })
    return bound.ok ? bound.proxy : null
  }

  bind(proxyId, vmId, { force = false } = {}) {
    const vm = String(vmId || '').trim()
    if (isLocalEgressId(proxyId) && vm) {
      // Local egress is the slot's own VPS route: a generic px-local request lands
      // on the slot's node row; another machine's local row is refused.
      const resolved = this.resolveLocalTarget(proxyId, this._vmNodeOrUndefined(vm) || null)
      if (!resolved.ok) return resolved
      proxyId = resolved.id
    }
    const p = this._rawById(proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    // Migration moves a slot onto its node row even while that row is marked down.
    if (!force && (!p.enabled || p.status === 'dead')) return { ok: false, error: 'proxy_disabled' }
    const blocked = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    if (blocked) return { ok: false, error: blocked }
    if (!vm) return { ok: false, error: 'vm_id_required' }
    for (const x of this.state.proxies) {
      if (x.id === proxyId) continue
      const ids = boundVmIdsOf(x)
      if (ids.includes(vm))
        this._setBoundVmIds(
          x,
          ids.filter((id) => id !== vm),
        )
    }
    const ids = boundVmIdsOf(p)
    if (ids.includes(vm)) {
      this._indexProxy(p)
      this.save()
      return { ok: true, proxy: this.publicProxy(p) }
    }
    const limit = this.bindLimit()
    if (!force && ids.length >= limit) {
      return { ok: false, error: 'proxy_bind_limit', max: limit, bound_vm_ids: ids }
    }
    this._setBoundVmIds(p, [...ids, vm])
    this.save()
    return { ok: true, proxy: this.publicProxy(p) }
  }

  unbind(proxyId, vmId = null) {
    const p = this._rawById(proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    const ids = boundVmIdsOf(p)
    const target = vmId == null || vmId === '' ? null : String(vmId).trim()
    const removed = target ? ids.filter((id) => id === target) : ids.slice()
    this._setBoundVmIds(p, target ? ids.filter((id) => id !== target) : [])
    this.save()
    return { ok: true, proxy: this.publicProxy(p), unbound_vm_ids: removed }
  }

  unbindVm(vmId) {
    const vm = String(vmId || '').trim()
    if (!vm) return
    for (const p of this.state.proxies) {
      const ids = boundVmIdsOf(p)
      if (ids.includes(vm))
        this._setBoundVmIds(
          p,
          ids.filter((id) => id !== vm),
        )
    }
    this.save()
  }

  /**
   * Reserve this exit for the account whose slot was retired (docs/slot-lifecycle-design.zh.md §4.4). A slot that
   * never logged in has no account to protect: nothing is recorded and the exit stays allocatable.
   */
  markRetired(proxyId, entry = {}) {
    if (!entry.email && !entry.account_uuid) return { ok: true, skipped: 'no_account' }
    const p = this._rawById(proxyId)
    if (!p || isLocalEgressProxy(p)) return { ok: false, error: p ? 'local_egress' : 'proxy_not_found' }
    const next = { ...entry, at: entry.at || new Date().toISOString() }
    const list = (parseRetiredFor(p.retired_for) || []).filter((e) => retiredAccountKey(e) !== retiredAccountKey(next))
    p.retired_for = [...list, next]
    this.save()
    return { ok: true, proxy: this.publicProxy(p) }
  }

  /** Wait for the async PG write-through and report whether it actually landed. */
  async flushConfirmed() {
    await this.flush()
    if (this._pgDirtyRetained) return { ok: false, error: 'proxy pool PG write failed; will retry' }
    return { ok: true }
  }

  setEnabled(proxyId, enabled) {
    const index = this.state.proxies.findIndex((x) => x.id === proxyId)
    if (index < 0) return { ok: false, error: 'proxy_not_found' }
    // A result from before an explicit operator action must not undo that action.
    const p = { ...this.state.proxies[index], enabled: !!enabled }
    this.state.proxies[index] = p
    this._indexProxy(p)
    if (!enabled) {
      p.status = 'dead'
      p.last_error = null
      this._cascadeDisableVm(p, 'proxy_manually_disabled')
    } else {
      p.status = 'unknown'
      p.consecutive_failures = 0
      p.last_error = null
    }
    this.save()
    return { ok: true, proxy: this.publicProxy(p) }
  }

  remove(proxyId) {
    const idx = this.state.proxies.findIndex((x) => x.id === proxyId)
    if (idx < 0) return { ok: false, error: 'proxy_not_found' }
    const [p] = this.state.proxies.splice(idx, 1)
    this._unindexProxy(p)
    this._anthropicResults.delete(p.id)
    this.save()
    return { ok: true, removed: this.publicProxy(p) }
  }

  /**
   * Edit one proxy in place. `label` is display-only: a label-only patch skips
   * endpoint validation and reports `connection_changed: false` so the caller
   * can leave bound workers alone. Only keys present in `patch` are touched, so the
   * caller can clear credentials (`username: ''`) without having to resend host
   * and port. Absent key = leave alone; empty string = clear.
   *
   * The merged record goes through socks5Record() so this shares the exact
   * validation and normalization the import path uses. `scheme` (socks5 / http)
   * counts as a connection field: switching it changes how bound slots dial out.
   */
  update(proxyId, patch = {}) {
    const p = this.state.proxies.find((x) => x.id === proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    const has = (k) => Object.prototype.hasOwnProperty.call(patch, k)
    const connection = ['scheme', 'host', 'port', 'username', 'password'].some(has)
    if (!connection && !has('label') && !has('domain_forward') && !has('dns_disable_svcb_https')) {
      return { ok: false, error: 'no_editable_fields' }
    }
    let label = p.label || null
    if (has('label')) {
      if (patch.label != null && typeof patch.label !== 'string') return { ok: false, error: 'invalid_label' }
      label = String(patch.label || '').trim() || null
      if (label && label.length > PROXY_LABEL_MAX) return { ok: false, error: 'label_too_long', max: PROXY_LABEL_MAX }
    }
    let domainForward = !!p.domain_forward
    if (has('domain_forward')) {
      if (typeof patch.domain_forward !== 'boolean') return { ok: false, error: 'invalid_domain_forward' }
      if (patch.domain_forward && isLocalEgressProxy(p)) return { ok: false, error: 'domain_forward_unsupported' }
      domainForward = patch.domain_forward
    }
    const domainChanged = domainForward !== !!p.domain_forward
    // The DNS override is written into the helper's egress.json, and a local
    // row has no helper of its own — accepting it there would store a switch
    // nothing reads. Same shape as domain_forward above.
    let dnsDisable = !!p.dns_disable_svcb_https
    if (has('dns_disable_svcb_https')) {
      if (typeof patch.dns_disable_svcb_https !== 'boolean') {
        return { ok: false, error: 'invalid_dns_disable_svcb_https' }
      }
      if (patch.dns_disable_svcb_https && isLocalEgressProxy(p)) {
        return { ok: false, error: 'dns_disable_svcb_https_unsupported' }
      }
      dnsDisable = patch.dns_disable_svcb_https
    }
    const dnsDisableChanged = dnsDisable !== !!p.dns_disable_svcb_https
    if (!connection) {
      p.label = label
      p.domain_forward = domainForward
      p.dns_disable_svcb_https = dnsDisable
      this.save()
      return {
        ok: true,
        proxy: this.publicProxy(p),
        connection_changed: false,
        domain_forward_changed: domainChanged,
        dns_disable_svcb_https_changed: dnsDisableChanged,
      }
    }
    let scheme = p.scheme || 'socks5'
    if (has('scheme')) {
      if (isLocalEgressProxy(p)) return { ok: false, error: 'scheme_unsupported' }
      scheme = proxyScheme(patch.scheme)
      if (!scheme) return { ok: false, error: 'invalid_scheme' }
    }
    const username = has('username') ? patch.username : p.username
    // SOCKS5 has no password-only auth: socks5Record() drops the password
    // whenever the username is empty. Setting one without the other would
    // therefore report ok while storing nothing — reject instead of no-op'ing.
    if (has('password') && patch.password !== '' && (username == null || username === '')) {
      return { ok: false, error: 'password_without_username' }
    }
    const next = socks5Record({
      scheme,
      host: has('host') ? patch.host : p.host,
      port: has('port') ? patch.port : p.port,
      username,
      // Clearing the username drops the password with it — socks5Record()
      // nulls the password whenever the username is empty, so mirror that here
      // rather than carrying over a password that can no longer be sent.
      password: has('password') ? patch.password : username ? p.password : null,
    })
    if (!next) return { ok: false, error: 'invalid_proxy' }
    const updated = {
      ...p,
      scheme: next.scheme,
      host: next.host,
      port: next.port,
      username: next.username,
      password: next.password,
    }
    // Imported rows keep the original line in `raw`, which for a
    // socks5://user:pass@host form means a plaintext password sitting in the
    // store. Rewrite it to host:port so editing also cleans that up.
    updated.raw = socksEndpoint(next.host, next.port)
    updated.label = label
    updated.domain_forward = domainForward
    updated.dns_disable_svcb_https = dnsDisable
    this.state.proxies[this.state.proxies.indexOf(p)] = updated
    this._indexProxy(updated)
    this.save()
    return {
      ok: true,
      proxy: this.publicProxy(updated),
      connection_changed: true,
      domain_forward_changed: domainChanged,
      dns_disable_svcb_https_changed: dnsDisableChanged,
    }
  }

  /**
   * Core of the bulk apply, without a save.
   *
   * `updateConfig()` already saves once at the end, so it uses this directly
   * rather than `setDnsDisableSvcbHttpsAll()` — two writes for one request
   * would be the only difference.
   */
  _applyDnsDisableSvcbHttps(value) {
    const changed = []
    let eligible = 0
    for (const p of this.state.proxies) {
      if (isLocalEgressProxy(p)) continue
      eligible += 1
      if (!!p.dns_disable_svcb_https === value) continue
      p.dns_disable_svcb_https = value
      changed.push(p.id)
    }
    this.state.config.dns_disable_svcb_https = value
    return { changed, eligible }
  }

  /**
   * Set the SVCB/HTTPS DNS override on every proxy that can carry it.
   *
   * The pool-level key is no longer what a helper reads at start — it is the
   * initial value for proxies added later, and the record of this bulk intent.
   * Local rows are skipped: they have no kin-egress helper of their own, which
   * is the same reason `update()` rejects the field for them.
   *
   * Returns the ids actually flipped so the caller reloads only those helpers
   * rather than every bound proxy in the pool.
   */
  setDnsDisableSvcbHttpsAll(value) {
    if (typeof value !== 'boolean') return { ok: false, error: 'invalid_dns_disable_svcb_https' }
    const applied = this._applyDnsDisableSvcbHttps(value)
    this.save()
    return { ok: true, value, ...applied }
  }

  updateConfig(patch = {}) {
    const allowed = [5, 10, 30, 60]
    if (Object.hasOwn(patch, 'dns_disable_svcb_https') && typeof patch.dns_disable_svcb_https !== 'boolean') {
      return { ok: false, error: 'invalid_dns_disable_svcb_https' }
    }
    if (patch.ipv6_enabled != null && typeof patch.ipv6_enabled !== 'boolean') {
      return { ok: false, error: 'invalid_ipv6_enabled' }
    }
    if (patch.bind_limit_gemini != null) {
      const n = Number(patch.bind_limit_gemini)
      if (!Number.isInteger(n) || n < BIND_LIMIT_MIN || n > BIND_LIMIT_MAX) {
        return { ok: false, error: 'invalid_bind_limit_gemini', min: BIND_LIMIT_MIN, max: BIND_LIMIT_MAX }
      }
    }
    if (patch.dns_primary != null && !validDnsPrimary(patch.dns_primary)) {
      return {
        ok: false,
        error: 'invalid_dns_primary',
        message:
          'dns_primary must be auto, a built-in DNS upstream, or a valid https:// URL with a valid host and port, without userinfo, fragment, whitespace, backslash, or raw comma',
        allowed: [DNS_PRIMARY_AUTO, ...DNS_UPSTREAMS],
      }
    }
    if (patch.dns_primary != null) this.state.config.dns_primary = patch.dns_primary
    // The pool-level switch is now a bulk action over the rows: a helper reads
    // the value off its own proxy, so writing only the config key would store
    // an intent nothing acts on. The flipped ids go back to the caller so it
    // reloads just those helpers.
    let dnsDisableChanged = []
    if (patch.dns_disable_svcb_https != null) {
      dnsDisableChanged = this._applyDnsDisableSvcbHttps(patch.dns_disable_svcb_https).changed
    }
    if (patch.probe_interval_min != null) {
      const n = Number(patch.probe_interval_min)
      if (!allowed.includes(n)) {
        return { ok: false, error: 'invalid_interval', allowed }
      }
      this.state.config.probe_interval_min = n
    }
    if (patch.probe_timeout_ms != null) {
      this.state.config.probe_timeout_ms = Math.max(1000, Number(patch.probe_timeout_ms) || 8000)
    }
    if (patch.geo_timeout_ms != null) {
      this.state.config.geo_timeout_ms = Math.max(1000, Number(patch.geo_timeout_ms) || 8000)
    }
    if (patch.follow_proxy_timezone != null) {
      this.state.config.follow_proxy_timezone = !!patch.follow_proxy_timezone
    }
    if (patch.max_failures != null) {
      this.state.config.max_failures = Math.max(1, Number(patch.max_failures) || 2)
    }
    if (patch.boot_grace_min != null) {
      const n = Number(patch.boot_grace_min)
      if (!Number.isFinite(n) || n < 0 || n > 120) {
        return { ok: false, error: 'invalid_boot_grace_min', min: 0, max: 120 }
      }
      this.state.config.boot_grace_min = n
    }
    if (patch.enabled != null) this.state.config.enabled = !!patch.enabled
    if (patch.disconnect_on_error != null) this.state.config.disconnect_on_error = !!patch.disconnect_on_error
    if (patch.bind_limit != null) {
      const n = Number(patch.bind_limit)
      if (!Number.isInteger(n) || n < BIND_LIMIT_MIN || n > BIND_LIMIT_MAX) {
        return { ok: false, error: 'invalid_bind_limit', min: BIND_LIMIT_MIN, max: BIND_LIMIT_MAX }
      }
      this.state.config.bind_limit = n
    }
    if (patch.bind_limit_gemini != null) this.state.config.bind_limit_gemini = Number(patch.bind_limit_gemini)
    if (patch.ipv6_enabled != null) this.state.config.ipv6_enabled = patch.ipv6_enabled
    this.save()
    if (patch.ipv6_enabled === false) {
      for (const [socket, proxy] of this._probeSockets) {
        if (socksProxyFamily(proxy) === 6) socket.destroy()
      }
    }
    this.restartScheduler()
    return { ok: true, config: this.state.config, dns_disable_svcb_https_changed: dnsDisableChanged }
  }

  disconnectOnErrorEnabled() {
    return !!this.state.config.disconnect_on_error
  }

  /**
   * Runtime SOCKS5 failure from a live request.
   * When disconnect_on_error is off this is a no-op (existing cooldown/failover stays).
   */
  reportRuntimeFailure(vmId, error = 'runtime_socks_failure') {
    if (!this.disconnectOnErrorEnabled()) {
      return { ok: true, skipped: true, reason: 'disconnect_on_error_disabled' }
    }
    if (!vmId) return { ok: false, error: 'vm_id_required' }
    const p = this.state.proxies.find((x) => proxyHasVm(x, vmId))
    if (!p) return { ok: false, error: 'no_bound_proxy' }
    const blocked = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    if (blocked) return { ok: true, skipped: true, reason: blocked }
    this._applyProbeResult(
      p,
      {
        ok: false,
        latency_ms: p.latency_ms ?? null,
        error: String(error || 'runtime_socks_failure'),
      },
      { cascade: false },
    )
    this._cascadeDisconnectVm(p, `proxy_disconnect:${p.last_error || error}`)
    this.save()
    return { ok: true, skipped: false, proxy: this.publicProxy(p) }
  }

  _cascadeDisconnectVm(proxy, reason) {
    const cb = this.onDisconnectVm || this.onDisableVm
    if (typeof cb !== 'function') return
    for (const vmId of boundVmIdsOf(proxy)) {
      try {
        cb(vmId, reason, proxy.id)
      } catch {
        /* ignore */
      }
    }
  }

  _cascadeDisableVm(proxy, reason, vmIds = boundVmIdsOf(proxy)) {
    if (typeof this.onDisableVm !== 'function') return
    for (const vmId of vmIds) {
      try {
        this.onDisableVm(vmId, reason, proxy.id)
      } catch {
        /* ignore */
      }
    }
  }

  _cascadeEnableVm(proxy, reason, vmIds = boundVmIdsOf(proxy)) {
    if (typeof this.onEnableVm !== 'function') return
    for (const vmId of vmIds) {
      try {
        this.onEnableVm(vmId, reason, proxy.id)
      } catch {
        /* ignore */
      }
    }
  }

  _hostEgressVmIds(proxy) {
    return boundVmIdsOf(proxy).filter((vmId) => this.usesHostEgress(vmId, proxy.id))
  }

  /**
   * SOCKS5 method-selection probe. TCP connect alone is not healthy:
   * an HTTP port that accepts the socket and never answers 0x05 is a failure.
   */
  async probeOne(proxy, stillCurrent = () => true) {
    const blocked = proxyBlockedReason(proxy, this.state.config.ipv6_enabled)
    if (blocked) return { ok: false, scope: 'policy', error: blocked, latency_ms: null }
    if (isLocalEgressProxy(proxy)) {
      const nodeId = localEgressNodeId(proxy.id)
      // Control plane: host default route. A down kin-egress is not "no proxy".
      if (!nodeId || typeof this.localExitHealth !== 'function') {
        return { ok: true, scope: 'local', mode: 'direct', latency_ms: 0 }
      }
      // A node row is as reachable as the node's own link.
      try {
        const h = (await this.localExitHealth(nodeId)) || {}
        // Link still coming up: no verdict yet, keep the row as it was.
        if (h.pending) return { ok: false, scope: 'pending', error: h.error || 'node_link_pending', latency_ms: null }
        return h.ok
          ? { ok: true, scope: 'node', mode: 'direct', latency_ms: h.latency_ms ?? null }
          : { ok: false, scope: 'node', error: h.error || 'node_unreachable', latency_ms: null }
      } catch (err) {
        return { ok: false, scope: 'node', error: String(err?.message || err), latency_ms: null }
      }
    }
    const socks = await this._probeSocks(proxy)
    if (socks.scope === 'policy') return socks
    if (!socks.ok) return { ...socks, scope: 'socks' }
    // Remote slots and host Codex use their own dataplane, not this host helper.
    if (!stillCurrent()) return { ok: false, scope: 'pending', error: 'probe_superseded', latency_ms: null }
    if (proxy.enabled === false && proxy.status === 'dead' && !proxy.last_error) return { ...socks, scope: 'socks' }
    if (!this._hostEgressVmIds(proxy).length) return { ...socks, scope: 'socks' }
    if (typeof this.egressCheck !== 'function') return { ...socks, scope: 'socks' }
    let eg = await this.egressCheck(proxy)
    if (!eg?.ok && !eg?.pending && typeof this.repairEgress === 'function') {
      try {
        await this.repairEgress(proxy, () => stillCurrent() && this._hostEgressVmIds(proxy).length > 0)
      } catch {
        /* keep egress failure */
      }
      if (!stillCurrent()) return { ok: false, scope: 'pending', error: 'probe_superseded', latency_ms: null }
      if (!this._hostEgressVmIds(proxy).length) return { ...socks, scope: 'socks' }
      eg = await this.egressCheck(proxy)
    }
    if (eg?.pending) return { ok: false, scope: 'pending', latency_ms: socks.latency_ms, error: eg.reason }
    if (eg?.ok) return { ...socks, scope: 'socks' }
    return {
      ok: false,
      scope: 'egress',
      socks_ok: true,
      latency_ms: socks.latency_ms,
      error: eg?.reason || 'egress_down',
    }
  }

  async _probeSocks(proxy) {
    const blocked = proxyBlockedReason(proxy, this.state.config.ipv6_enabled)
    if (blocked) return { ok: false, scope: 'policy', error: blocked, latency_ms: null }
    const host = normalizeSocksHost(proxy.host)
    if (!host) return { ok: false, error: 'invalid_proxy_host', latency_ms: null }
    const timeout = this.state.config.probe_timeout_ms || 8000
    if (proxy.scheme === 'http') return this._httpProbe(proxy, host, timeout)
    // Remote SOCKS endpoints *are* the proxy, so the greeting is the whole
    // check. A local forwarder only owns its listener: the node behind it is
    // only as alive as an application reply through it, and only then does the
    // measured round trip describe the tunnel instead of loopback.
    const targets = isLocalForwarderHost(host) ? FORWARDER_CONNECT_TARGETS : [null]
    // Split the operator's total probe budget across targets so a blocked
    // first destination cannot consume the whole timeout before the fallback.
    const attemptTimeout = targets.length > 1 ? Math.max(1, Math.floor(timeout / targets.length)) : timeout
    let last = null
    for (const target of targets) {
      last = await this._socksProbe(proxy, host, attemptTimeout, target)
      if (last.ok) return last
      // Auth and protocol failures answer the same for every target; only a
      // refused/unreachable destination is worth retrying elsewhere.
      if (!last.retryable) break
    }
    return last
  }

  _socksProbe(proxy, host, timeout, target = null) {
    return new Promise((resolve) => {
      const socket = net.connect({ host, port: proxy.port })
      this._probeSockets.set(socket, proxy)
      const started = Date.now()
      let activeSocket = socket
      let done = false
      let connected = false
      let greeted = false
      let phase = 'greeting'
      let buf = Buffer.alloc(0)
      let dnsId = 0
      const finish = (ok, error, extra = {}) => {
        if (done) return
        done = true
        this._probeSockets.delete(socket)
        try {
          activeSocket.destroy()
        } catch {
          /* */
        }
        if (activeSocket !== socket) {
          try {
            socket.destroy()
          } catch {
            /* */
          }
        }
        const reason = proxyBlockedReason(proxy, this.state.config.ipv6_enabled)
        if (reason) {
          resolve({ ok: false, scope: 'policy', error: reason, latency_ms: null })
          return
        }
        if (ok) {
          resolve({ ok: true, latency_ms: Date.now() - started, error: null })
          return
        }
        resolve({ ok: false, scope: 'socks', error: error || null, latency_ms: null, ...extra })
      }
      const notSocks = () => (connected && !greeted ? 'not_socks5：请填写 SOCKS5 端口' : null)
      const startConnect = () => {
        if (!target) {
          finish(true, null)
          return
        }
        phase = 'connect'
        const port = Buffer.alloc(2)
        port.writeUInt16BE(target.port)
        const ip = Buffer.from(target.host.split('.').map((n) => Number(n) & 0xff))
        socket.write(Buffer.concat([Buffer.from([0x05, 0x01, 0x00, 0x01]), ip, port]))
      }
      const startDnsProbe = () => {
        phase = 'dns'
        buf = Buffer.alloc(0)
        const query = forwarderDnsQuery()
        dnsId = query.readUInt16BE(0)
        const frame = Buffer.alloc(2 + query.length)
        frame.writeUInt16BE(query.length, 0)
        query.copy(frame, 2)
        socket.write(frame)
      }
      const startTlsProbe = () => {
        phase = 'tls'
        socket.removeAllListeners('data')
        socket.removeAllListeners('connect')
        socket.removeAllListeners('timeout')
        socket.removeAllListeners('error')
        socket.removeAllListeners('close')
        socket.setTimeout(0)
        try {
          const secure = tls.connect({
            socket,
            servername: target.servername,
            // Liveness only: the exit may terminate TLS with any certificate.
            rejectUnauthorized: false,
          })
          activeSocket = secure
          secure.setTimeout(timeout, () =>
            finish(false, 'egress_tls_timeout：经代理 TLS 握手超时', { retryable: true }),
          )
          secure.once('secureConnect', () => finish(true, null))
          secure.once('error', (err) =>
            finish(false, `egress_tls_failed：经代理 TLS 握手失败 (${String(err?.message || err)})`, {
              retryable: true,
            }),
          )
          secure.once('close', () => {
            if (!done) finish(false, 'egress_tls_closed：代理在 TLS 握手前断开', { retryable: true })
          })
          socket.once('error', (err) =>
            finish(false, `egress_tls_failed：经代理 TLS 握手失败 (${String(err?.message || err)})`, {
              retryable: true,
            }),
          )
          socket.once('close', () => {
            if (!done) finish(false, 'egress_tls_closed：代理在 TLS 握手前断开', { retryable: true })
          })
        } catch (err) {
          finish(false, `egress_tls_failed：经代理 TLS 握手失败 (${String(err?.message || err)})`, {
            retryable: true,
          })
        }
      }
      const startApplicationProbe = () => {
        if (!target) return finish(true, null)
        if (target.kind === 'tls') return startTlsProbe()
        if (target.kind === 'dns') return startDnsProbe()
        finish(true, null)
      }

      socket.setTimeout(timeout)
      socket.on('connect', () => {
        connected = true
        socket.write(Buffer.from([0x05, 0x02, 0x00, 0x02]))
      })
      socket.on('data', (data) => {
        buf = Buffer.concat([buf, data])
        if (phase === 'greeting') {
          if (buf.length < 2) return
          greeted = true
          if (buf[0] !== 0x05) return finish(false, 'not_socks5：请填写 SOCKS5 端口')
          const method = buf[1]
          buf = buf.subarray(2)
          // 0xff means "no acceptable method": wrong credentials, not health.
          if (method === 0xff) return finish(false, 'proxy_auth_unsupported：代理不接受提供的认证方式')
          if (method === 0x02) {
            const user = Buffer.from(String(proxy.username || ''), 'utf8')
            const pass = Buffer.from(String(proxy.password || ''), 'utf8')
            if (!user.length && !pass.length) return finish(false, 'proxy_auth_required：代理要求用户名密码')
            if (user.length > 255 || pass.length > 255) return finish(false, 'proxy_auth_too_long')
            phase = 'auth'
            socket.write(Buffer.concat([Buffer.from([0x01, user.length]), user, Buffer.from([pass.length]), pass]))
            return
          }
          if (method !== 0x00) return finish(false, 'not_socks5：请填写 SOCKS5 端口')
          startConnect()
          return
        }
        if (phase === 'auth') {
          if (buf.length < 2) return
          const accepted = buf[0] === 0x01 && buf[1] === 0x00
          buf = buf.subarray(2)
          if (!accepted) return finish(false, 'proxy_auth_failed：代理拒绝用户名密码')
          startConnect()
          return
        }
        if (phase === 'connect') {
          if (buf.length < 4) return
          if (buf[0] !== 0x05) return finish(false, 'not_socks5：请填写 SOCKS5 端口')
          if (buf[1] !== 0x00) {
            const code = buf[1]
            return finish(false, `egress_unreachable：代理无法连接检测目标 (rep=0x${code.toString(16)})`, {
              retryable: true,
              reply: code,
            })
          }
          const atyp = buf[3]
          const need = atyp === 0x01 ? 10 : atyp === 0x04 ? 22 : atyp === 0x03 ? 7 + (buf[4] ?? 0) : -1
          // Consume the whole bound address so a trailing reply cannot be
          // mistaken for a later phase.
          if (need < 0) return finish(false, 'not_socks5：请填写 SOCKS5 端口')
          if (buf.length < need) return
          startApplicationProbe()
          return
        }
        if (phase === 'dns') {
          if (buf.length < 2) return
          const need = 2 + buf.readUInt16BE(0)
          if (buf.length < need) return
          const response = buf.subarray(2, need)
          if (response.length < 12 || response.readUInt16BE(0) !== dnsId || (response[2] & 0x80) === 0) {
            return finish(false, 'egress_dns_invalid：经代理 DNS 响应无效', { retryable: true })
          }
          finish(true, null)
        }
      })
      socket.on('timeout', () =>
        finish(
          false,
          notSocks() ||
            (phase === 'connect'
              ? 'egress_timeout：经代理连接检测目标超时'
              : phase === 'dns'
                ? 'egress_dns_timeout：经代理 DNS 探测超时'
                : 'timeout'),
          phase === 'dns' ? { retryable: true } : {},
        ),
      )
      socket.on('error', (e) =>
        finish(false, notSocks() || String(e.message || e), phase === 'dns' ? { retryable: true } : {}),
      )
      socket.on('close', () => {
        if (!done) finish(false, notSocks() || 'connection_closed', phase === 'dns' ? { retryable: true } : {})
      })
    })
  }

  /**
   * HTTP proxies have no greeting, so a CONNECT tunnel is the smallest check
   * that proves the port speaks HTTP proxy and accepts the credentials.
   */
  _httpProbe(proxy, host, timeout) {
    const target = HTTP_PROBE_TARGET
    return new Promise((resolve) => {
      const socket = net.connect({ host, port: proxy.port })
      this._probeSockets.set(socket, proxy)
      const started = Date.now()
      let done = false
      let buf = Buffer.alloc(0)
      const finish = (ok, error) => {
        if (done) return
        done = true
        this._probeSockets.delete(socket)
        socket.destroy()
        const reason = proxyBlockedReason(proxy, this.state.config.ipv6_enabled)
        if (reason) return resolve({ ok: false, scope: 'policy', error: reason, latency_ms: null })
        if (ok) return resolve({ ok: true, latency_ms: Date.now() - started, error: null })
        resolve({ ok: false, scope: 'socks', error, latency_ms: null })
      }
      socket.setTimeout(timeout)
      socket.on('connect', () => {
        const authority = `${target.host}:${target.port}`
        const lines = [`CONNECT ${authority} HTTP/1.1`, `Host: ${authority}`]
        if (proxy.username) {
          const token = Buffer.from(`${proxy.username}:${proxy.password || ''}`, 'utf8').toString('base64')
          lines.push(`Proxy-Authorization: Basic ${token}`)
        }
        socket.write(`${lines.join('\r\n')}\r\n\r\n`)
      })
      socket.on('data', (data) => {
        buf = Buffer.concat([buf, data])
        const eol = buf.indexOf('\r\n')
        if (eol < 0) {
          if (buf.length > 4096) finish(false, 'not_http_proxy：请填写 HTTP 代理端口')
          return
        }
        const m = /^HTTP\/1\.[01] (\d{3})/.exec(buf.subarray(0, eol).toString('latin1'))
        if (!m) return finish(false, 'not_http_proxy：请填写 HTTP 代理端口')
        const code = Number(m[1])
        if (code >= 200 && code < 300) return finish(true, null)
        if (code === 407) {
          return finish(
            false,
            proxy.username ? 'proxy_auth_failed：代理拒绝用户名密码' : 'proxy_auth_required：代理要求用户名密码',
          )
        }
        finish(false, `egress_unreachable：代理无法连接检测目标 (http ${code})`)
      })
      socket.on('timeout', () => finish(false, 'timeout'))
      socket.on('error', (e) => finish(false, String(e?.message || e)))
      // Bytes that never formed a status line came from something other than an HTTP proxy.
      socket.on('close', () => finish(false, buf.length ? 'not_http_proxy：请填写 HTTP 代理端口' : 'connection_closed'))
    })
  }

  _probeAndApply(proxy) {
    const pending = this._activeProbes.get(proxy)
    if (pending) return pending
    const isCurrent = () => this.state.proxies.includes(proxy)
    const run = (async () => {
      let result
      try {
        result = await this.probeOne(proxy, isCurrent)
      } catch {
        // An internal check failure is not evidence that the SOCKS exit is down.
        result = { ok: false, scope: 'pending', error: 'proxy_probe_internal_error', latency_ms: null }
        console.warn(`[proxy-probe] ${proxy.id}: ${result.error}`)
      }
      if (!isCurrent()) return { ok: false, scope: 'pending', error: 'probe_superseded', latency_ms: null }
      this._applyProbeResult(proxy, result)
      return result
    })().finally(() => this._activeProbes.delete(proxy))
    this._activeProbes.set(proxy, run)
    return run
  }

  async probeById(proxyId) {
    const p = this.state.proxies.find((x) => x.id === proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    const result = await this._probeAndApply(p)
    this.save()
    const current = this.state.proxies.find((x) => x.id === proxyId)
    return { ok: true, proxy: this.publicProxy(current || p), probe: result }
  }

  /**
   * Is `api.anthropic.com:443` reachable through this proxy? Informational only:
   * the answer lives in `_anthropicResults`, is never saved, and nothing here
   * touches status / consecutive_failures / last_error / latency_ms or the VM
   * cascade, so a failing answer cannot take a proxy (or its slots) offline.
   *
   * Resolves `{ ok: false, error: 'proxy_not_found' }`, or `{ ok: true, proxy,
   * anthropic }` where a refused policy is `anthropic.scope === 'policy'` and a
   * failed check is `anthropic.ok === false` with a stable `code`.
   */
  async probeAnthropicById(proxyId) {
    const p = this.state.proxies.find((x) => x.id === proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    const anthropic = await this._probeAnthropicOnce(p)
    const current = this.state.proxies.find((x) => x.id === proxyId)
    return { ok: true, proxy: this.publicProxy(current || p), anthropic }
  }

  _anthropicEndpointKey(p) {
    // Everything that changes which exit is dialed or who it is dialed as. A node's
    // local row is identified by its own constant scheme/host/port, so where the
    // node's exit currently listens does not invalidate its answer: the row is the
    // same row, and the next check simply goes to wherever the exit is now.
    return [
      p.scheme || 'socks5',
      normalizeSocksHost(p.host) || p.host,
      p.port,
      p.username || '',
      p.password || '',
    ].join('|')
  }

  /** The stored answer, or null when there is none for the proxy as it is configured now. */
  _anthropicResultOf(p) {
    const hit = this._anthropicResults.get(p.id)
    if (!hit || hit.endpoint !== this._anthropicEndpointKey(p)) return null
    const { endpoint: _endpoint, ...view } = hit
    return view
  }

  /**
   * `{ proxy }` for the SOCKS front that exits through `nodeId`, or `{ error }`
   * (a short code, never the URL: it carries the front's secret).
   */
  async _nodeExitProxy(nodeId) {
    const unavailable = (error = 'node_egress_unavailable') => ({ error })
    try {
      // A missing `localExitUrl` throws a TypeError here and lands in the catch like any other refusal.
      const proxy = parseSocks5Line(await this.localExitUrl(nodeId))
      return proxy ? { proxy } : unavailable()
    } catch (err) {
      return unavailable(typeof err?.code === 'string' && err.code ? err.code : undefined)
    }
  }

  _probeAnthropicOnce(p) {
    const pending = this._activeAnthropicProbes.get(p)
    if (pending) return pending
    const run = this._runAnthropicProbe(p).finally(() => this._activeAnthropicProbes.delete(p))
    this._activeAnthropicProbes.set(p, run)
    return run
  }

  async _runAnthropicProbe(p) {
    const blocked = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    if (blocked) return { ok: false, scope: 'policy', error: blocked, latency_ms: null }
    const timeoutMs = this.state.config.probe_timeout_ms || 8000
    const target = this._anthropicTarget
    const endpoint = this._anthropicEndpointKey(p)
    // Same cancellation registry as the health probes: closing IPv6 destroys these sockets.
    const registerSocket = (socket) => {
      this._probeSockets.set(socket, p)
      return () => this._probeSockets.delete(socket)
    }
    const through = (exit) =>
      probeAnthropicThroughProxy(exit, { target, timeoutMs, ca: this._anthropicCa, registerSocket })
    let result
    if (isLocalEgressProxy(p)) {
      const nodeId = localEgressNodeId(p.id)
      if (!nodeId) {
        // The control plane's own row leaves through this host's default route.
        result = await probeAnthropicDirect({ target, timeoutMs, ca: this._anthropicCa })
      } else {
        // A node's row leaves through that node, so the check goes out the node's
        // own exit, the same SOCKS front the geo lookup uses. There is no fallback
        // to this host's route: that would answer for the wrong machine.
        const exit = await this._nodeExitProxy(nodeId)
        result = exit.proxy
          ? await through(exit.proxy)
          : { ok: false, latency_ms: null, code: 'node_egress_unavailable', error: exit.error, mode: 'proxy' }
      }
    } else {
      result = await through({ ...p, host: normalizeSocksHost(p.host) })
    }
    // A policy flip while the check was in flight is the operator's decision,
    // not evidence about the proxy: answer policy and remember nothing.
    const reason = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    if (reason) return { ok: false, scope: 'policy', error: reason, latency_ms: null }
    // The row was edited or removed mid-flight: the answer belongs to a proxy that no longer exists.
    const stillThere = this.state.proxies.includes(p) && this._anthropicEndpointKey(p) === endpoint
    const answer = { ...result, checked_at: new Date().toISOString() }
    if (!stillThere) return answer
    this._anthropicResults.set(p.id, { ...answer, endpoint })
    this.emit('change')
    return answer
  }

  /**
   * Answers are kept in memory and used to be refreshed by hand only, so after
   * every restart the Anthropic column showed "—" on every row.
   * Re-check, one row at a time, every enabled row whose answer is missing or
   * older than `maxAgeMs`. Same informational probe as the manual button (one TLS
   * handshake, nothing sent); it never touches health or slots.
   */
  async probeAnthropicStale({ maxAgeMs = ANTHROPIC_AUTO_MAX_AGE_MS, now = Date.now } = {}) {
    if (this._anthropicSweeping) return { ok: false, error: 'probe_in_progress' }
    this._anthropicSweeping = true
    let probed = 0
    try {
      for (const p of [...this.state.proxies]) {
        if (!this.state.proxies.includes(p)) continue
        if (!p.enabled || proxyBlockedReason(p, this.state.config.ipv6_enabled)) continue
        const prior = this._anthropicResultOf(p)
        const at = Date.parse(prior?.checked_at || '')
        if (Number.isFinite(at) && now() - at < maxAgeMs) continue
        if (probed > 0) await new Promise((resolve) => setTimeout(resolve, PROBE_REMOTE_STAGGER_MS))
        await this._probeAnthropicOnce(p).catch(() => null)
        probed++
      }
      return { ok: true, probed }
    } finally {
      this._anthropicSweeping = false
    }
  }

  async probeAll({ onlyEnabled = true } = {}) {
    if (this._probing) return { ok: false, error: 'probe_in_progress' }
    this._probing = true
    const results = []
    try {
      const list = this.state.proxies.filter((p) => {
        if (proxyBlockedReason(p, this.state.config.ipv6_enabled)) return false
        if (!onlyEnabled) return true
        if (p.enabled) return true
        return p.status === 'fail' || (p.status === 'dead' && p.last_error)
      })
      const indexed = list.map((p, index) => ({ p, index }))
      const remote = indexed.filter(({ p }) => isRemoteSocksProbeRow(p))
      const local = indexed.filter(({ p }) => !isRemoteSocksProbeRow(p))
      const applyOne = async ({ p, index }) => {
        const result = await this._probeAndApply(p)
        results[index] = { id: p.id, ...result, status: p.status, enabled: p.enabled }
      }
      let next = 0
      await Promise.all(
        Array.from({ length: Math.min(PROBE_BATCH_CONCURRENCY, local.length) }, async () => {
          while (next < local.length) {
            const slot = local[next++]
            await applyOne(slot)
          }
        }),
      )
      for (let i = 0; i < remote.length; i++) {
        if (i > 0) await new Promise((resolve) => setTimeout(resolve, PROBE_REMOTE_STAGGER_MS))
        await applyOne(remote[i])
      }
      this.save()
      return { ok: true, total: results.length, results }
    } finally {
      this._probing = false
    }
  }

  /** Config switch for "a freshly bound slot adopts its proxy's timezone". */
  followProxyTimezoneEnabled() {
    return this.state.config?.follow_proxy_timezone !== false
  }

  /**
   * Resolve one proxy's exit-node location through the proxy itself.
   * `force` re-queries a row that already has a location; without it a cached
   * hit is returned untouched so bind-time detection stays cheap.
   */
  async detectGeo(proxyId, { force = false, save = true, onDirty = null } = {}) {
    const p = this._rawById(proxyId)
    if (!p) return { ok: false, error: 'proxy_not_found' }
    const blocked = proxyBlockedReason(p, this.state.config.ipv6_enabled)
    if (blocked) return { ok: false, error: blocked, proxy: this.publicProxy(p) }
    const v4Cached = !force && p.geo_checked_at && p.geo_ip
    const v6Cached = !force && p.geo_v6_checked_at
    if (v4Cached && v6Cached) {
      return {
        ok: true,
        cached: true,
        proxy: this.publicProxy(p),
        geo: proxyGeoOf(p),
        geo_v6: proxyGeoV6Of(p),
      }
    }
    // Control-plane local egress has no SOCKS URL: the lookup leaves over the
    // host default route. A node row looks up through that node's own route.
    let url = this._withAuth(p).url
    const nodeId = isLocalEgressProxy(p) ? localEgressNodeId(p.id) : null
    if (isLocalEgressProxy(p)) url = ''
    if (nodeId) {
      if (typeof this.localExitUrl !== 'function') return { ok: false, error: 'node_egress_unavailable' }
      try {
        url = await this.localExitUrl(nodeId)
      } catch (err) {
        return { ok: false, error: err?.code || 'node_egress_unavailable', proxy: this.publicProxy(p) }
      }
    }
    const timeoutMs = this.state.config?.geo_timeout_ms
    let v4Result = v4Cached ? { ok: true } : await this.geoLookup(url, { timeoutMs })
    if (!v4Cached) this._applyGeoResult(p, v4Result)
    let v6Result = v6Cached ? { ok: true } : await this.geoV6Lookup(url, { timeoutMs })
    if (!v6Cached) this._applyGeoV6Result(p, v6Result)
    if (save) this.save()
    else onDirty?.()
    const pub = this.publicProxy(p)
    if (!v4Result?.ok) {
      return {
        ok: false,
        error: v4Result?.error || 'geo_lookup_failed',
        proxy: pub,
        geo: proxyGeoOf(p),
        geo_v6: proxyGeoV6Of(p),
      }
    }
    return {
      ok: true,
      cached: v4Cached && v6Cached,
      proxy: pub,
      geo: proxyGeoOf(p),
      geo_v6: proxyGeoV6Of(p),
    }
  }

  async detectGeoAll({ onlyEnabled = true, force = false } = {}) {
    const list = this.state.proxies.filter((p) => (onlyEnabled ? p.enabled : true))
    const results = []
    let dirtySinceSave = 0
    try {
      for (const p of list) {
        let mutated = false
        const result = await this.detectGeo(p.id, {
          force,
          save: false,
          onDirty: () => {
            mutated = true
          },
        })
        if (mutated) {
          dirtySinceSave += 1
          if (dirtySinceSave >= GEO_SAVE_BATCH_SIZE) {
            dirtySinceSave = 0
            this.save()
          }
        }
        results.push({
          id: p.id,
          ok: !!result.ok,
          cached: !!result.cached,
          error: result.ok ? null : result.error || null,
          geo: result.geo ?? null,
          geo_v6: result.geo_v6 ?? null,
        })
      }
    } finally {
      if (dirtySinceSave > 0) this.save()
    }
    return { ok: true, total: results.length, results }
  }

  _applyGeoResult(p, result) {
    p.geo_checked_at = new Date().toISOString()
    if (!result?.ok) {
      // Keep the previous location: a transient lookup failure should not blank
      // out a known exit node the slot timezone may already follow.
      p.geo_error = String(result?.error || 'geo_lookup_failed').slice(0, 200)
      return
    }
    const geo = result.geo || {}
    p.geo_error = null
    p.geo_ip = geo.ip || null
    p.geo_country = geo.country || null
    p.geo_country_code = geo.country_code || null
    p.geo_region = geo.region || null
    p.geo_city = geo.city || null
    p.geo_isp = geo.isp || null
    p.geo_timezone = validTimezone(geo.timezone) || null
  }

  _applyGeoV6Result(p, result) {
    p.geo_v6_checked_at = new Date().toISOString()
    if (!result?.ok) {
      p.geo_v6_error = String(result?.error || 'geo_ipv6_lookup_failed').slice(0, 200)
      return
    }
    const geo = result.geo || {}
    p.geo_v6_error = null
    p.geo_v6_ip = geo.ip || null
    p.geo_v6_country = geo.country || null
    p.geo_v6_country_code = geo.country_code || null
    p.geo_v6_region = geo.region || null
    p.geo_v6_city = geo.city || null
    p.geo_v6_isp = geo.isp || null
    p.geo_v6_timezone = validTimezone(geo.timezone) || null
  }

  /**
   * Location of an exit that is not a pool row (a node slot on local egress,
   * looked up through that node's forwarder). Cached per key for the process;
   * failures are not cached so the next bind retries.
   */
  async exitGeo(key, url, { detect = true, force = false } = {}) {
    const hit = this._exitGeo.get(key)
    if (hit && !force) return { ok: true, cached: true, geo: hit }
    if (!detect) return { ok: false, error: 'exit_geo_unknown' }
    const result = await this.geoLookup(url, { timeoutMs: this.state.config?.geo_timeout_ms })
    if (!result?.ok) return { ok: false, error: result?.error || 'geo_lookup_failed' }
    const geo = result.geo || {}
    this._exitGeo.set(key, geo)
    return { ok: true, cached: false, geo }
  }

  /** Detected IANA zone of one proxy, '' when unknown. */
  proxyTimezone(proxyId) {
    const p = this._rawById(proxyId)
    return p ? validTimezone(p.geo_timezone) : ''
  }

  /** Detected IANA zone of whatever proxy currently serves this VM, '' when unknown. */
  timezoneForVm(vmId) {
    const p = this._rawByVmId(vmId)
    return p ? validTimezone(p.geo_timezone) : ''
  }

  _applyProbeResultInner(p, result, { cascade = true } = {}) {
    // Disabled by policy is not a failed probe and must not damage health/history.
    if (result.scope === 'policy' || proxyBlockedReason(p, this.state.config.ipv6_enabled)) return
    if (result.scope === 'pending') return
    // A manual disable has no probe error; keep it distinct from an automatic quarantine.
    if (!p.enabled && p.status === 'dead' && !p.last_error) return
    p.last_probe_at = new Date().toISOString()
    p.latency_ms = result.latency_ms
    // SSH only measures the control-plane route; it cannot park or resume the slot's exit.
    if (result.scope === 'node') {
      if (!p.enabled) return
      p.status = result.ok ? 'ok' : 'fail'
      p.last_error = result.ok ? null : result.error || 'node_unreachable'
      return
    }
    if (result.ok || result.scope === 'egress') {
      const resume =
        /egress_down|proxy_probe_failed/.test(String(p.last_error || '')) ||
        p.status === 'fail' ||
        (p.status === 'dead' && !!p.last_error)
      p.status = 'ok'
      p.consecutive_failures = 0
      p.last_error = result.scope === 'egress' ? `egress_down:${result.error || 'down'}` : null
      if (resume && !p.enabled) p.enabled = true
      if (cascade && p.enabled) {
        // Slot records can retain a hold even after the pool row became healthy.
        const vmIds = boundVmIdsOf(p)
        const affected = result.scope === 'egress' ? this._hostEgressVmIds(p) : []
        if (affected.length) this._cascadeDisableVm(p, p.last_error, affected)
        this._cascadeEnableVm(
          p,
          'proxy_recovered',
          vmIds.filter((id) => !affected.includes(id)),
        )
      }
      return
    }
    p.consecutive_failures = (p.consecutive_failures || 0) + 1
    p.last_error = result.error || 'probe_failed'
    p.status = 'fail'
    const maxFail = this.state.config.max_failures || 2
    if (this._bootGraceActive() && bootStormShaped(p.last_error)) {
      // Boot storm: kernel restores and bin pushes are still hogging the wire,
      // so a timeout here says nothing about the proxy. Keep the row 'fail'
      // (visible, counted) but never let the streak cross into dead + cascade.
      // A half-streak persisted by the previous process rides the same clamp:
      // its evidence predates a restart this process cannot vouch for.
      // Hard answers (refused, auth, not a proxy) are not storm evidence and
      // keep the normal verdict, so a proxy that died during the restart is
      // still parked. A crash loop keeps reopening the window for timeouts only.
      p.consecutive_failures = Math.min(p.consecutive_failures, maxFail - 1)
      return
    }
    if (p.consecutive_failures >= maxFail) {
      p.enabled = false
      p.status = 'dead'
      if (cascade) this._cascadeDisableVm(p, `proxy_probe_failed:${p.last_error}`)
    }
  }

  /** True while the process is younger than `boot_grace_min`. */
  _bootGraceActive(now = Date.now()) {
    const min = Number(this.state.config.boot_grace_min)
    if (!Number.isFinite(min) || min <= 0) return false
    return now - this._bootAt < min * 60_000
  }

  _applyProbeResult(p, result, opts = {}) {
    this._applyProbeResultInner(p, result, opts)
    this.emit('change')
  }

  startScheduler() {
    this.stopScheduler()
    if (!this.state.config.enabled) return
    const min = this.state.config.probe_interval_min || 10
    const ms = min * 60 * 1000
    // Health first; the informational Anthropic refresh follows it, never overlapping it.
    const tick = () =>
      this.probeAll({ onlyEnabled: true })
        .catch(() => {})
        .then(() => this.probeAnthropicStale())
        .catch(() => {})
    void tick()
    this._timer = setInterval(tick, ms)
    this._timer.unref?.()
  }

  stopScheduler() {
    if (this._timer) {
      clearInterval(this._timer)
      this._timer = null
    }
  }

  restartScheduler() {
    this.startScheduler()
  }

  /** For upstream: get socks URL for a VM */
  getProxyForVm(vmId) {
    const p = this._rawByVmId(vmId)
    if (!p || !p.enabled || p.status === 'dead' || proxyBlockedReason(p, this.state.config.ipv6_enabled)) {
      return null
    }
    return this._withAuth(p)
  }

  /**
   * Look one up by id, credentials included, WITHOUT the enabled/status filter
   * getProxyForVm() applies — an operator editing or copying a proxy needs it to
   * work on the disabled and dead ones too, which are exactly the rows they are
   * most likely to be fixing.
   *
   * The `WithAuth` suffix is deliberate: the return value carries a plaintext
   * password, so it must never be handed to a panel response untouched. Only
   * `POST /api/panel/proxies/:id/reveal` may surface it, and only as a URI.
   */
  /** Display name only — safe for panel responses, unlike getProxyByIdWithAuth(). */
  labelOf(proxyId) {
    return this._rawById(proxyId)?.label || null
  }

  getProxyByIdWithAuth(proxyId) {
    const p = this._rawById(proxyId)
    if (!p) return null
    return this._withAuth(p)
  }

  _withAuth(p) {
    if (isLocalEgressProxy(p)) {
      return {
        id: p.id || LOCAL_EGRESS_ID,
        url: '',
        host: 'local',
        port: 0,
        scheme: 'local',
        kind: 'local',
        username: null,
        password: null,
      }
    }
    return {
      id: p.id,
      url: socksProxyUrl(p, 'socks5'),
      scheme: p.scheme || 'socks5',
      host: p.host,
      port: p.port,
      username: p.username || null,
      password: p.password == null ? null : p.password,
      // startProxyEgress reads this to write kin-egress domain_forward; without
      // it the toggle is stored but every helper keeps forwarding IP literals.
      domain_forward: p.domain_forward === true,
      // Same contract for the DNS override: startProxyEgress derives
      // `dns_empty_types` from this row, so leaving it out of the trimmed shape
      // would store the switch and start every helper without it.
      dns_disable_svcb_https: p.dns_disable_svcb_https === true,
    }
  }
}
