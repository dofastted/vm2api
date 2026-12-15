/**
 * Local unix socket that relays every connection to a unix socket on a
 * cluster node over the node's SSH link (`direct-streamlocal`).
 *
 * Two users:
 *   - docker bridge: <socketDir>/<node>/docker.sock → /var/run/docker.sock, so
 *     the host docker CLI can drive the remote daemon (DOCKER_HOST=unix://…).
 *   - slot relay: <socketDir>/<node>/slots/<vm>/kernel.sock → the remote slot's
 *     run/kernel.sock, so the unchanged unix-socket transport reaches a remote kernel.
 *
 * Unix socket + 0600 only; never a TCP port (a docker relay on TCP would hand
 * root on the VPS to anything that can reach it).
 */

import fs from 'node:fs'
import net from 'node:net'
import path from 'node:path'
import { connectUnixSocket } from './ssh-link.mjs'

export class SocketRelay {
  /**
   * `remotePath` may be an async function: slot relays resolve the node's HOME
   * on first use, so they can listen at boot before the SSH link is up.
   * `dialDirect` (slot relays on a node with a direct link) returns `{ sock, ready }`
   * from dialGate, or null to use the SSH link.
   * `docker` is set only by the Docker bridge owner; kernel/worker sockets
   * must never be opened through Docker's daemon-only dial-stdio transport.
   * `canBind` says whether this process may (re)bind `socketPath`. Blue/green: once a controller has
   * handed over, the path belongs to the new leader; rebinding it from the draining controller steals
   * the path, and when that process exits the file is left with no listener (ECONNREFUSED for every
   * docker/kernel call on that node until someone rebinds it).
   * @param {{ socketPath: string, remotePath: string|(() => Promise<string>), getClient: () => import('ssh2').Client|null, docker?: boolean, dialDirect?: () => Promise<{ sock: import('node:net').Socket, ready: Promise<unknown> }|null>, canBind?: () => boolean, logger?: Pick<Console, 'warn'> }} opts
   */
  constructor({
    socketPath,
    remotePath,
    getClient,
    docker = false,
    dialDirect = null,
    canBind = () => true,
    logger = console,
  }) {
    this.socketPath = socketPath
    this.remotePath = remotePath
    this.getClient = getClient
    this.docker = docker
    this.dialDirect = dialDirect
    this.canBind = canBind
    this.logger = logger
    this.server = null
    this.listening = false
    this.error = null
    this.active = new Set()
    this._boundIno = null
    this._bound = null
  }

  /**
   * Listening and the socket file at `socketPath` is still the one we bound. The inode number alone
   * is not enough: a peer that unlinks our file and binds its own often gets the freed inode number
   * back, so dev + ino + ctime identify the file.
   */
  alive() {
    if (!this.listening) return false
    try {
      return this._isOurs(fs.lstatSync(this.socketPath))
    } catch {
      return false
    }
  }

  _isOurs(st) {
    if (!st?.isSocket?.()) return false
    const b = this._bound
    if (!b) return this._boundIno == null || st.ino === this._boundIno
    return st.ino === b.ino && st.dev === b.dev && st.ctimeMs === b.ctimeMs
  }

  snapshot() {
    return {
      socket_path: this.socketPath,
      listening: this.listening,
      alive: this.alive(),
      error: this.error,
      active: this.active.size,
    }
  }

  async restart() {
    // A controller that handed over must not touch the path at all, not even stop() it.
    if (!this.canBind()) throw notLeaderError(this.socketPath)
    await this.stop()
    this.error = null
    await this.start()
  }

  async start() {
    try {
      await this._listen()
    } catch (err) {
      this.server = null
      this.error =
        err.code === 'ENOTSUP'
          ? `${err.message}（该文件系统不支持 unix socket，设置 VM2API_CLUSTER_SOCKET_DIR）`
          : err.message
      throw err
    }
  }

  async _listen() {
    if (this.server) return
    if (!this.canBind()) throw notLeaderError(this.socketPath)
    const dir = path.dirname(this.socketPath)
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
    fs.chmodSync(dir, 0o700)
    fs.rmSync(this.socketPath, { force: true })
    // Half-open: `docker exec`/attach hijack the connection and half-close their write side
    // after stdin EOF, then read output. Auto-ending here drops every byte of that output.
    const server = net.createServer({ allowHalfOpen: true }, (local) => this._relay(local))
    this.server = server
    await new Promise((resolve, reject) => {
      server.once('error', reject)
      const prevUmask = process.umask(0o077)
      try {
        server.listen(this.socketPath, () => {
          server.off('error', reject)
          resolve()
        })
      } finally {
        process.umask(prevUmask)
      }
    })
    if (this.server !== server) {
      server.unref?.()
      return
    }
    fs.chmodSync(this.socketPath, 0o600)
    try {
      const st = fs.lstatSync(this.socketPath)
      this._boundIno = st.ino
      this._bound = { ino: st.ino, dev: st.dev, ctimeMs: st.ctimeMs }
    } catch {
      this._boundIno = null
      this._bound = null
    }
    server.on('error', (err) => this.logger.warn(`[cluster] relay ${this.socketPath}: ${err.message}`))
    this.listening = true
  }

  async _relay(local) {
    this.active.add(local)
    local.once('close', () => this.active.delete(local))
    local.on('error', () => {})
    if (this.dialDirect) {
      const direct = await this.dialDirect().catch(() => null)
      if (direct && (await this._pipeDirect(local, direct))) return
    }
    if (local.destroyed) return
    const client = this.getClient()
    if (!client) {
      local.destroy()
      return
    }
    let remote
    // A dialer that hangs up while we wait for a bridge slot must not get a bridge opened for it.
    const abort = new AbortController()
    const onLocalClose = () => abort.abort()
    local.once('close', onLocalClose)
    try {
      const target = typeof this.remotePath === 'function' ? await this.remotePath() : this.remotePath
      remote = await connectUnixSocket(client, target, { docker: this.docker, long: true, signal: abort.signal })
    } catch {
      // A missing remote socket (kernel restarting) is the normal "not ready" answer;
      // the caller's health poll sees a reset, same as a local ECONNREFUSED.
      local.destroy()
      return
    } finally {
      local.off?.('close', onLocalClose)
    }
    if (local.destroyed) {
      remote.close()
      return
    }
    remote.on('error', () => local.destroy())
    // end(), not destroy(): destroy would drop output still queued behind the pipe.
    remote.on('close', () => local.end())
    local.on('close', () => remote.close())
    local.pipe(remote)
    remote.pipe(local)
  }

  /**
   * A rejected preface is safe to fall back from: no request bytes have crossed the gate.
   */
  async _pipeDirect(local, { sock, ready }) {
    if (local.destroyed) {
      sock.destroy()
      return true
    }
    const onLocalClose = () => sock.destroy()
    local.once('close', onLocalClose)
    try {
      await ready
    } catch {
      sock.destroy()
      return false
    } finally {
      local.off?.('close', onLocalClose)
    }
    if (local.destroyed) {
      sock.destroy()
      return true
    }
    if (sock.destroyed) return false
    local.once('close', () => sock.destroy())
    sock.on('error', () => local.destroy())
    sock.once('close', () => {
      if (!sock.readableEnded) local.destroy()
    })
    // pipe() forwards each half-close as end(); see the half-open note in _listen.
    local.pipe(sock)
    sock.pipe(local)
    return true
  }

  /**
   * unlink:false is for a controller that handed over: the path now belongs to the new leader, and
   * closing a listening unix server also unlinks its path in libuv. So leave the listener to die
   * with the process instead of closing it.
   */
  async stop({ unlink = true } = {}) {
    const server = this.server
    const wasListening = this.listening
    this.server = null
    this.listening = false
    for (const sock of this.active) sock.destroy()
    this.active.clear()
    if (!unlink) {
      server?.unref?.()
      return
    }
    const boundIno = this._boundIno
    const bound = this._bound
    this._boundIno = null
    this._bound = null
    if (!bound && boundIno == null) {
      // Never bound (a start denied to a non-leader, or a listen that failed): whatever is at the
      // path belongs to someone else, so never unlink it. Only a listener of ours that came up without
      // a recorded identity is closed.
      if (server && wasListening) await new Promise((resolve) => server.close(() => resolve()))
      else server?.unref?.()
      return
    }
    let current = null
    try {
      current = fs.lstatSync(this.socketPath)
    } catch {}
    const ours = (st) => {
      if (!st) return false
      if (bound) return st.ino === bound.ino && st.dev === bound.dev && st.ctimeMs === bound.ctimeMs
      return st.ino === boundIno
    }
    if (current && !ours(current)) {
      // Successor already bound a new inode at `socketPath`; `server.close()` in libuv
      // unlinks by filename, so leave the old fd unref'd without touching successor's socket.
      server?.unref?.()
      return
    }
    if (server) await new Promise((resolve) => server.close(() => resolve()))
    try {
      if (ours(fs.lstatSync(this.socketPath))) fs.rmSync(this.socketPath, { force: true })
    } catch {}
  }
}

function notLeaderError(socketPath) {
  const err = new Error(`not the leader controller; leaving ${socketPath} to the leader`)
  err.code = 'relay_not_leader'
  return err
}
