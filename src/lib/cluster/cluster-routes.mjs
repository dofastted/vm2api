/**
 * /api/panel/cluster/* — HTTP routes (auth + ACL already enforced by the
 * panel handler) and the terminal WebSocket (auth by one-time ticket, because
 * browsers cannot put Authorization on a WebSocket handshake).
 */

import { WebSocketServer } from 'ws'
import { panelIdentity } from '../admin/panel-acl.mjs'
import {
  containerAction,
  containerLogs,
  createAndStartContainer,
  dockerInfo,
  listContainers,
  removeContainer,
} from './docker-remote.mjs'
import { preflightNode, slotImageJob, startSlotImageBuild } from './placement.mjs'
import { ClusterError } from './ssh-link.mjs'
import { runtimeKind } from '../vm/runtime-kind.mjs'

function kernelOf(value) {
  const kernel = String(value || '').trim()
  if (!/^[a-z0-9.-]{1,32}$/.test(kernel)) throw new ClusterError(400, 'invalid_kernel', '缺少或非法的 kernel')
  return kernel
}

const PREFIX = '/api/panel/cluster'
const NODE_RE = /^\/api\/panel\/cluster\/nodes\/([a-z0-9-]{1,64})(\/.*)?$/
const SHELL_RE = /^\/api\/panel\/cluster\/nodes\/([a-z0-9-]{1,64})\/shell$/
const MAX_BODY = 64 * 1024
const READ_CACHE_FRESH_MS = 3_000
const READ_CACHE_STALE_MS = 6_000
const TTY_CACHE_TTL_MS = 10 * 60_000
const TTY_CACHE_MAX_ENTRIES = 512

function clampInt(v, lo, hi, dflt) {
  const n = Number.parseInt(v, 10)
  if (!Number.isFinite(n)) return dflt
  return Math.min(hi, Math.max(lo, n))
}

function creatorFromRequest(req) {
  const { source, user } = panelIdentity(req)
  if (source === 'master_key') return { source, user_id: null, username: null }
  return user ? { source, user_id: req.panelUserId ?? null, username: user } : null
}

export function createClusterRoutes({ manager, json, readBody, ok, cacheTtlMs = READ_CACHE_FRESH_MS }) {
  const freshMs = Math.max(0, Number(cacheTtlMs) || 0)
  const staleMs = freshMs > 0 ? Math.max(freshMs * 2, READ_CACHE_STALE_MS) : 0
  const readCache = new Map() // key -> { at, value }
  const readInflight = new Map() // key -> Promise
  const readBg = new Set() // key
  const containerTtyCache = new Map() // `${nodeId}\0${cid}` -> { tty, expiresAt }
  let readCacheEpoch = 0

  function invalidateReadCache(prefix = '') {
    readCacheEpoch += 1
    if (!prefix) {
      readCache.clear()
      readInflight.clear()
      return
    }
    for (const k of [...readCache.keys()]) {
      if (k.startsWith(prefix)) readCache.delete(k)
    }
    for (const k of [...readInflight.keys()]) {
      if (k.startsWith(prefix)) readInflight.delete(k)
    }
  }

  function invalidateNodeCaches(nodeId) {
    invalidateReadCache('nodes')
    invalidateReadCache(`docker:${nodeId}:`)
    const ttyPrefix = `${nodeId}\0`
    for (const k of [...containerTtyCache.keys()]) {
      if (k.startsWith(ttyPrefix)) containerTtyCache.delete(k)
    }
  }

  async function cachedRead(key, loader, { bypass = false } = {}) {
    if (freshMs <= 0) return loader()
    const now = Date.now()
    if (!bypass) {
      const hit = readCache.get(key)
      if (hit) {
        const age = Math.max(0, now - hit.at)
        if (age <= freshMs) return hit.value
        if (age <= staleMs) {
          if (!readBg.has(key)) {
            const bgEpoch = readCacheEpoch
            readBg.add(key)
            Promise.resolve()
              .then(() => loader())
              .then((value) => {
                if (bgEpoch === readCacheEpoch) readCache.set(key, { at: Date.now(), value })
              })
              .catch(() => {})
              .finally(() => readBg.delete(key))
          }
          return hit.value
        }
      }
      const existing = readInflight.get(key)
      if (existing) return existing
    } else {
      readCacheEpoch += 1
      readInflight.delete(key)
    }
    const startEpoch = readCacheEpoch
    const run = Promise.resolve()
      .then(() => loader())
      .then((value) => {
        if (startEpoch === readCacheEpoch) readCache.set(key, { at: Date.now(), value })
        return value
      })
      .finally(() => {
        if (readInflight.get(key) === run) readInflight.delete(key)
      })
    if (!bypass) readInflight.set(key, run)
    return run
  }

  function getCachedTty(nodeId, cid) {
    const key = `${nodeId}\0${cid}`
    const entry = containerTtyCache.get(key)
    if (!entry) return null
    if (entry.expiresAt <= Date.now()) {
      containerTtyCache.delete(key)
      return null
    }
    return entry.tty
  }

  function setCachedTty(nodeId, cid, tty) {
    const key = `${nodeId}\0${cid}`
    if (containerTtyCache.has(key)) {
      containerTtyCache.delete(key)
    } else if (containerTtyCache.size >= TTY_CACHE_MAX_ENTRIES) {
      const oldest = containerTtyCache.keys().next().value
      if (oldest !== undefined) containerTtyCache.delete(oldest)
    }
    containerTtyCache.set(key, { tty: Boolean(tty), expiresAt: Date.now() + TTY_CACHE_TTL_MS })
  }

  function fail(res, err) {
    const status = err instanceof ClusterError ? err.status : 500
    const code = err instanceof ClusterError ? err.code : 'cluster_error'
    return json(res, status, { ok: false, error: { type: 'cluster', code, message: err.message || String(err) } })
  }

  async function route(req, res, url) {
    const p = url.pathname
    const m = req.method

    const bypass = url.searchParams.get('refresh') === '1'
    if (p === `${PREFIX}/nodes` && m === 'GET') {
      const includeCreatedBy = url.searchParams.get('include_created_by') === '1'
      if (includeCreatedBy && panelIdentity(req).role !== 'admin') {
        throw new ClusterError(403, 'forbidden', '只有管理员可以查看 VPS 添加人')
      }
      const items = await cachedRead(
        includeCreatedBy ? 'nodes:list:creators' : 'nodes:list',
        () =>
          typeof manager.listAsync === 'function'
            ? manager.listAsync({ includeCreatedBy })
            : manager.list({ includeCreatedBy }),
        { bypass },
      )
      return json(res, 200, ok({ items }))
    }
    if (p === `${PREFIX}/local` && m === 'GET') {
      return json(res, 200, ok(await manager.localStatus({ refresh: bypass })))
    }
    if (p === `${PREFIX}/nodes` && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      const created = manager.add(body, creatorFromRequest(req))
      invalidateReadCache('nodes')
      return json(res, 201, ok(created))
    }
    if (p === `${PREFIX}/nodes/probe` && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      return json(res, 200, ok(await manager.probe(body)))
    }

    const nm = NODE_RE.exec(p)
    if (!nm) return false
    const id = nm[1]
    const sub = nm[2] || ''

    if (sub === '' && m === 'GET') return json(res, 200, ok(manager.get(id)))
    if (sub === '' && m === 'PATCH') {
      const body = await readBody(req, MAX_BODY)
      const updated = await manager.update(id, body)
      invalidateNodeCaches(id)
      return json(res, 200, ok(updated))
    }
    if (sub === '/probe' && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      return json(res, 200, ok(await manager.probeUpdate(id, body)))
    }
    if (sub === '' && m === 'DELETE') {
      await manager.remove(id)
      invalidateNodeCaches(id)
      return json(res, 200, ok({ id }))
    }
    if (sub === '/reconnect' && m === 'POST') {
      const out = manager.reconnect(id)
      invalidateNodeCaches(id)
      return json(res, 200, ok(out))
    }
    if (sub === '/direct-link' && m === 'PUT') {
      const body = await readBody(req, MAX_BODY)
      const out = await manager.setDirectLink(id, body)
      invalidateReadCache('nodes')
      return json(res, 200, ok(out))
    }
    if (sub === '/direct-link' && m === 'DELETE') {
      const out = await manager.clearDirectLink(id)
      invalidateReadCache('nodes')
      return json(res, 200, ok(out))
    }
    if (sub === '/shell-ticket' && m === 'POST') return json(res, 200, ok(manager.issueShellTicket(id)))

    if (sub === '/docker/info' && m === 'GET') {
      const info = await cachedRead(`docker:${id}:info`, () => dockerInfo(manager.docker(id)), { bypass })
      return json(res, 200, ok(info))
    }
    if (sub === '/preflight' && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      return json(
        res,
        200,
        ok(
          await preflightNode(id, {
            kernel: kernelOf(body.kernel),
            runtime: runtimeKind({ runtime_type: body.runtime_type }),
          }),
        ),
      )
    }
    if (sub === '/slot-image' && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      manager.get(id)
      return json(
        res,
        202,
        ok(
          startSlotImageBuild(id, kernelOf(body.kernel), { runtime: runtimeKind({ runtime_type: body.runtime_type }) }),
        ),
      )
    }
    if (sub === '/slot-image' && m === 'GET') {
      manager.get(id)
      return json(
        res,
        200,
        ok(slotImageJob(id, kernelOf(url.searchParams.get('kernel')), url.searchParams.get('runtime_type'))),
      )
    }
    if (sub === '/docker/install' && m === 'POST') return json(res, 202, ok(manager.startDockerInstall(id)))
    if (sub === '/docker/install' && m === 'GET') return json(res, 200, ok(manager.get(id).install))
    if (sub === '/docker/containers' && m === 'GET') {
      const items = await cachedRead(`docker:${id}:containers`, () => listContainers(manager.docker(id)), { bypass })
      return json(res, 200, ok({ items }))
    }
    if (sub === '/docker/containers' && m === 'POST') {
      const body = await readBody(req, MAX_BODY)
      const created = await createAndStartContainer(manager.docker(id), body)
      invalidateReadCache(`docker:${id}:`)
      return json(res, 201, ok(created))
    }

    const cm = /^\/docker\/containers\/([^/]+)(?:\/(start|stop|restart|logs))?$/.exec(sub)
    if (cm) {
      let cid
      try {
        cid = decodeURIComponent(cm[1])
      } catch {
        throw new ClusterError(400, 'invalid_container', '容器 ID 不合法')
      }
      const action = cm[2]
      if (!action && m === 'DELETE') {
        await removeContainer(manager.docker(id), cid)
        containerTtyCache.delete(`${id}\0${cid}`)
        invalidateReadCache(`docker:${id}:`)
        return json(res, 200, ok({ id: cid }))
      }
      if (action === 'logs' && m === 'GET') {
        const tail = clampInt(url.searchParams.get('tail'), 1, 5000, 200)
        const cachedTty = bypass ? null : getCachedTty(id, cid)
        let resLogs
        try {
          resLogs = await containerLogs(manager.docker(id), cid, { tail, tty: cachedTty })
        } catch (err) {
          if (cachedTty !== null) containerTtyCache.delete(`${id}\0${cid}`)
          throw err
        }
        if (cachedTty === null) setCachedTty(id, cid, resLogs.tty)
        return json(res, 200, ok(resLogs))
      }
      if (action && action !== 'logs' && m === 'POST') {
        await containerAction(manager.docker(id), cid, action)
        invalidateReadCache(`docker:${id}:`)
        return json(res, 200, ok({ id: cid, action }))
      }
    }
    return false
  }

  async function handle(req, res, url) {
    if (!url.pathname.startsWith(`${PREFIX}/`)) return false
    try {
      const handled = await route(req, res, url)
      if (handled === false)
        return json(res, 404, { ok: false, error: { type: 'cluster', code: 'not_found', message: 'not found' } })
      return true
    } catch (err) {
      if (!(err instanceof ClusterError) && err?.status) {
        return json(res, err.status, {
          ok: false,
          error: { type: 'cluster', code: 'bad_request', message: err.message },
        })
      }
      return fail(res, err)
    }
  }

  const wss = new WebSocketServer({ noServer: true, maxPayload: 1 << 20 })

  function rejectUpgrade(socket, status, text) {
    socket.write(`HTTP/1.1 ${status} ${text}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`)
    socket.destroy()
  }

  /** @returns {boolean} whether this upgrade belonged to the cluster shell */
  function handleUpgrade(req, socket, head) {
    let url
    try {
      url = new URL(req.url || '/', 'http://local')
    } catch {
      return false
    }
    const sm = SHELL_RE.exec(url.pathname)
    if (!sm) return false
    const id = sm[1]
    if (!manager.consumeShellTicket(url.searchParams.get('ticket') || '', id)) {
      rejectUpgrade(socket, 401, 'Unauthorized')
      return true
    }
    const cols = clampInt(url.searchParams.get('cols'), 10, 500, 80)
    const rows = clampInt(url.searchParams.get('rows'), 5, 200, 24)
    wss.handleUpgrade(req, socket, head, (ws) => attachShell(ws, id, { cols, rows }))
    return true
  }

  async function attachShell(ws, id, size) {
    // Listen before the channel opens: input/resize sent during the SSH round
    // trip would otherwise be dropped (ws does not buffer unhandled messages).
    const pending = []
    let stream = null
    let closed = false
    const apply = (msg) => {
      if (msg?.t === 'd' && typeof msg.d === 'string') stream.write(msg.d)
      else if (msg?.t === 'r') stream.setWindow(clampInt(msg.r, 5, 200, 24), clampInt(msg.c, 10, 500, 80), 0, 0)
    }
    ws.on('message', (raw, isBinary) => {
      if (isBinary) return
      let msg
      try {
        msg = JSON.parse(raw.toString('utf8'))
      } catch {
        return
      }
      if (stream) apply(msg)
      else if (pending.length < 256) pending.push(msg)
    })
    const onWsDone = () => {
      closed = true
      stream?.close()
    }
    ws.on('close', onWsDone)
    ws.on('error', onWsDone)
    try {
      stream = await manager.openShell(id, size)
    } catch (err) {
      if (ws.readyState === ws.OPEN) ws.send(JSON.stringify({ t: 'error', message: err.message }))
      ws.close(1011)
      return
    }
    if (closed) {
      stream.close()
      return
    }
    stream.on('error', (err) => {
      if (ws.readyState === ws.OPEN)
        ws.send(JSON.stringify({ t: 'error', message: err?.message || 'shell stream error' }))
      ws.close(1011)
    })
    stream.on('data', (chunk) => ws.readyState === ws.OPEN && ws.send(chunk))
    stream.stderr?.on('data', (chunk) => ws.readyState === ws.OPEN && ws.send(chunk))
    stream.on('exit', (code) => ws.readyState === ws.OPEN && ws.send(JSON.stringify({ t: 'exit', code })))
    stream.on('close', () => ws.close(1000))
    for (const msg of pending.splice(0)) apply(msg)
  }

  return { handle, handleUpgrade }
}
