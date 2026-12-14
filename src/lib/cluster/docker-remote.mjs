/**
 * Docker Engine HTTP API over a stream connector. Remote nodes use an SSH
 * `direct-streamlocal` channel to /var/run/docker.sock (no dockerd TCP, no agent
 * on the VPS: permissions are the SSH user's docker group); the control plane's
 * own daemon uses the local unix socket through the same code.
 */

import http from 'node:http'
import net from 'node:net'
import { ClusterError, connectUnixSocket, DOCKER_SOCKET_PATH } from './ssh-link.mjs'

export { DOCKER_SOCKET_PATH }
const MAX_RESPONSE_BYTES = 8 << 20

/** @typedef {() => Promise<import('node:stream').Duplex>} DockerConnector */

/**
 * @param {{ signal?: AbortSignal, long?: boolean }} [opts] passed to the bridge slot queue
 * @returns {DockerConnector}
 */
export function sshDocker(client, opts = {}) {
  return (callOpts) => connectUnixSocket(client, DOCKER_SOCKET_PATH, { ...opts, ...callOpts, docker: true })
}

/** @returns {DockerConnector} */
export function localDocker(socketPath = DOCKER_SOCKET_PATH) {
  return () =>
    new Promise((resolve, reject) => {
      const sock = net.connect(socketPath)
      sock.once('connect', () => resolve(sock))
      sock.once('error', (err) =>
        reject(new ClusterError(502, 'docker_unavailable', `本机 ${socketPath} 不可用：${err.message}`)),
      )
    })
}

/**
 * @param {DockerConnector} connect
 * @returns {Promise<{ status: number, headers: Record<string, string|string[]|undefined>, body: Buffer }>}
 */
export async function dockerRequest(
  connect,
  { method = 'GET', path, body, stream: bodyStream, contentType, timeoutMs = 30_000, onChunk } = {},
) {
  const stream = await connect()
  const payload = body === undefined ? null : Buffer.from(JSON.stringify(body))
  // One-shot agent: `agent: false` makes Node ignore `createConnection` and dial TCP.
  const agent = new http.Agent({ keepAlive: false })
  agent.createConnection = () => stream
  return new Promise((resolve, reject) => {
    let settled = false
    const finish = (fn, value) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      fn(value)
    }
    const req = http.request({
      method,
      path,
      host: 'docker',
      agent,
      headers: {
        ...(payload ? { 'content-type': 'application/json', 'content-length': payload.length } : {}),
        ...(bodyStream ? { 'content-type': contentType || 'application/octet-stream' } : {}),
      },
    })
    const timer = setTimeout(() => {
      req.destroy(new ClusterError(504, 'docker_timeout', `Docker API 超时：${method} ${path}`))
    }, timeoutMs)
    req.on('error', (err) => {
      stream.destroy?.()
      stream.close?.()
      finish(
        reject,
        err instanceof ClusterError
          ? err
          : new ClusterError(502, 'docker_io_failed', `Docker API 失败：${err.message}`),
      )
    })
    req.on('response', (res) => {
      const chunks = []
      let size = 0
      res.on('data', (chunk) => {
        if (onChunk) onChunk(chunk)
        if (size >= MAX_RESPONSE_BYTES) return
        size += chunk.length
        chunks.push(chunk)
      })
      res.on('end', () => {
        // Done with this one-shot connection: close it rather than wait for the daemon to.
        stream.destroy?.()
        finish(resolve, { status: res.statusCode || 0, headers: res.headers, body: Buffer.concat(chunks) })
      })
      res.on('error', (err) => {
        stream.destroy?.()
        finish(reject, new ClusterError(502, 'docker_io_failed', `Docker API 读取失败：${err.message}`))
      })
      res.once('close', () => {
        if (!settled && !res.complete) {
          stream.destroy?.()
          finish(reject, new ClusterError(502, 'docker_io_failed', `Docker API 连接提前关闭：${method} ${path}`))
        }
      })
    })
    if (bodyStream) {
      bodyStream.on('error', (err) =>
        req.destroy(new ClusterError(502, 'docker_io_failed', `上传失败：${err.message}`)),
      )
      bodyStream.pipe(req)
    } else {
      req.end(payload || undefined)
    }
  })
}

function dockerMessage(res) {
  const text = res.body.toString('utf8')
  try {
    return JSON.parse(text).message || text
  } catch {
    return text || `HTTP ${res.status}`
  }
}

export async function dockerJson(connect, opts, okStatuses = [200]) {
  const res = await dockerRequest(connect, opts)
  if (!okStatuses.includes(res.status)) {
    const status = res.status === 404 ? 404 : res.status === 409 ? 409 : 502
    throw new ClusterError(status, 'docker_api_error', dockerMessage(res))
  }
  if (!res.body.length) return null
  return JSON.parse(res.body.toString('utf8'))
}

/** Bound new short operations, including SSH channel creation (dockerRequest's
 * own timer starts after connect). A late connection must never send a request.
 */
export async function withDockerDeadline(connect, operation, timeoutMs = 15_000) {
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) throw new RangeError('invalid Docker deadline')
  const timeout = new ClusterError(504, 'docker_timeout', 'Docker API 操作超时（含连接建立）')
  const streams = new Set()
  let active = true
  let timer
  const scopedConnect = async () => {
    if (!active) throw timeout
    const stream = await connect()
    if (!active) {
      stream.destroy()
      throw timeout
    }
    streams.add(stream)
    stream.once('close', () => streams.delete(stream))
    return stream
  }
  try {
    return await Promise.race([
      new Promise((_, reject) => {
        timer = setTimeout(() => {
          active = false
          reject(timeout)
          for (const stream of streams) stream.destroy()
        }, timeoutMs)
      }),
      Promise.resolve().then(() => operation(scopedConnect)),
    ])
  } finally {
    active = false
    clearTimeout(timer)
    for (const stream of streams) stream.destroy()
  }
}

/** Update only the two memory limits; callers still verify HostConfig/cgroup. */
export async function updateContainerMemory(connect, id, { memory, memorySwap }, { timeoutMs = 15_000 } = {}) {
  if (!Number.isSafeInteger(memory) || memory <= 0 || !Number.isSafeInteger(memorySwap) || memorySwap < -1) {
    throw new ClusterError(400, 'invalid_memory', 'Docker 内存上限不合法')
  }
  return withDockerDeadline(
    connect,
    async (scopedConnect) => {
      const result = await dockerJson(scopedConnect, {
        method: 'POST',
        path: `${containerPath(id)}/update`,
        body: { Memory: memory, MemorySwap: memorySwap },
        timeoutMs,
      })
      return { warnings: Array.isArray(result?.Warnings) ? result.Warnings : [] }
    },
    timeoutMs,
  )
}

/** Live `docker update --pids-limit`; the cgroup pids.max follows without a restart. */
export async function updateContainerPids(connect, id, pidsLimit, { timeoutMs = 15_000 } = {}) {
  if (!Number.isSafeInteger(pidsLimit) || pidsLimit <= 0) {
    throw new ClusterError(400, 'invalid_pids_limit', 'Docker pids 上限不合法')
  }
  return withDockerDeadline(
    connect,
    async (scopedConnect) => {
      const result = await dockerJson(scopedConnect, {
        method: 'POST',
        path: `${containerPath(id)}/update`,
        body: { PidsLimit: pidsLimit },
        timeoutMs,
      })
      return { warnings: Array.isArray(result?.Warnings) ? result.Warnings : [] }
    },
    timeoutMs,
  )
}

function captureDockerOutput(buf, maxOutputBytes) {
  const stdout = []
  const stderr = []
  let off = 0
  let size = 0
  while (off < buf.length) {
    if (off + 8 > buf.length || ![1, 2].includes(buf[off]) || buf.subarray(off + 1, off + 4).some((v) => v !== 0)) {
      throw new ClusterError(502, 'docker_exec_invalid_output', 'Docker exec 输出帧不完整或不合法')
    }
    const length = buf.readUInt32BE(off + 4)
    if (off + 8 + length > buf.length) {
      throw new ClusterError(502, 'docker_exec_invalid_output', 'Docker exec 输出帧不完整或不合法')
    }
    size += length
    if (size > maxOutputBytes) throw new ClusterError(502, 'docker_exec_output_limit', 'Docker exec 输出超过上限')
    ;(buf[off] === 2 ? stderr : stdout).push(buf.subarray(off + 8, off + 8 + length))
    off += 8 + length
  }
  // Decode once per stream: UTF-8 characters can cross Docker frame boundaries.
  return { stdout: Buffer.concat(stdout).toString('utf8'), stderr: Buffer.concat(stderr).toString('utf8') }
}

/** Finite non-TTY commands only. Closing a timed-out stream is not a process kill. */
export async function execCapture(connect, id, cmd, { user, timeoutMs = 10_000, maxOutputBytes = 65_536 } = {}) {
  if (!Number.isSafeInteger(maxOutputBytes) || maxOutputBytes <= 0 || maxOutputBytes > MAX_RESPONSE_BYTES / 2 - 8) {
    throw new RangeError('invalid Docker exec output limit')
  }
  return withDockerDeadline(
    connect,
    async (scopedConnect) => {
      const created = await dockerJson(
        scopedConnect,
        {
          method: 'POST',
          path: `${containerPath(id)}/exec`,
          body: { Cmd: cmd, Tty: false, AttachStdout: true, AttachStderr: true, ...(user ? { User: user } : {}) },
          timeoutMs,
        },
        [201],
      )
      let wireBytes = 0
      let overflow = false
      let startStream
      const startConnect = async () => (startStream = await scopedConnect())
      let res
      try {
        res = await dockerRequest(startConnect, {
          method: 'POST',
          path: `${execPath(created.Id)}/start`,
          body: { Detach: false, Tty: false },
          timeoutMs,
          onChunk: (chunk) => {
            wireBytes += chunk.length
            // Bound framing overhead too, including a stream of empty frames.
            if (wireBytes > maxOutputBytes * 2 + 8) {
              overflow = true
              startStream.destroy()
            }
          },
        })
      } catch (error) {
        if (!overflow) throw error
      }
      if (overflow) throw new ClusterError(502, 'docker_exec_output_limit', 'Docker exec 输出超过上限')
      if (res.status !== 200) {
        throw new ClusterError(
          res.status === 404 ? 404 : res.status === 409 ? 409 : 502,
          'docker_api_error',
          dockerMessage(res),
        )
      }
      const output = captureDockerOutput(res.body, maxOutputBytes)
      const inspected = await inspectExec(scopedConnect, created.Id, { timeoutMs })
      if (inspected?.Running !== false || !Number.isInteger(inspected.ExitCode) || inspected.ExitCode < 0) {
        throw new ClusterError(502, 'docker_exec_unverified', '无法确认 Docker exec 已结束及退出码')
      }
      return { ...output, exitCode: inspected.ExitCode }
    },
    timeoutMs,
  )
}

/**
 * Split Docker's multiplexed log stream (non-TTY containers):
 * 8-byte header [stream, 0, 0, 0, size uint32 BE] + payload.
 * A trailing partial frame is dropped: it only happens when the read was cut.
 */
export function demuxDockerLog(buf) {
  const out = []
  let off = 0
  while (off + 8 <= buf.length) {
    const kind = buf[off]
    const size = buf.readUInt32BE(off + 4)
    if (kind > 2 || buf[off + 1] !== 0 || buf[off + 2] !== 0 || buf[off + 3] !== 0) break
    if (off + 8 + size > buf.length) break
    out.push({ stream: kind === 2 ? 'stderr' : 'stdout', text: buf.subarray(off + 8, off + 8 + size).toString('utf8') })
    off += 8 + size
  }
  return out
}

/** `nginx` → `nginx:latest`; keeps explicit tags, digests and registry ports. */
export function normalizeImageRef(image) {
  const ref = String(image || '').trim()
  if (ref.includes('@')) return ref
  const lastSlash = ref.lastIndexOf('/')
  return ref.slice(lastSlash + 1).includes(':') ? ref : `${ref}:latest`
}

const IMAGE_RE = /^[a-z0-9][a-z0-9._\-/:@]{0,254}$/i
const NAME_RE = /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,62}$/
const ENV_KEY_RE = /^[A-Za-z_][A-Za-z0-9_]*$/
const RESTART = new Set(['no', 'always', 'unless-stopped', 'on-failure'])

/**
 * Validate the panel's create-container form into an Engine API body.
 * @returns {{ name: string|null, image: string, body: object }}
 */
export function buildCreateSpec(input = {}) {
  const image = String(input.image || '').trim()
  if (!IMAGE_RE.test(image)) throw new ClusterError(400, 'invalid_image', '镜像名不合法')
  const name = input.name ? String(input.name).trim() : ''
  if (name && !NAME_RE.test(name)) throw new ClusterError(400, 'invalid_name', '容器名只能用字母数字和 _ . -')
  const restart = String(input.restart || 'unless-stopped')
  if (!RESTART.has(restart)) throw new ClusterError(400, 'invalid_restart', '重启策略不合法')

  const exposed = {}
  const bindings = {}
  for (const raw of input.ports || []) {
    const m = /^(?:(\d{1,3}(?:\.\d{1,3}){3}):)?(\d{1,5}):(\d{1,5})(?:\/(tcp|udp))?$/.exec(String(raw).trim())
    const hostPort = m ? Number(m[2]) : 0
    const containerPort = m ? Number(m[3]) : 0
    if (!m || hostPort < 1 || hostPort > 65535 || containerPort < 1 || containerPort > 65535) {
      throw new ClusterError(400, 'invalid_port', `端口映射不合法：${raw}（格式 主机端口:容器端口[/tcp|udp]）`)
    }
    const key = `${containerPort}/${m[4] || 'tcp'}`
    exposed[key] = {}
    bindings[key] = [...(bindings[key] || []), { HostIp: m[1] || '', HostPort: String(hostPort) }]
  }

  const env = []
  for (const raw of input.env || []) {
    const line = String(raw)
    const eq = line.indexOf('=')
    if (eq < 1 || !ENV_KEY_RE.test(line.slice(0, eq))) {
      throw new ClusterError(400, 'invalid_env', `环境变量不合法：${line}（格式 KEY=value）`)
    }
    env.push(line)
  }

  const cmd = Array.isArray(input.cmd) ? input.cmd.map(String).filter(Boolean) : []

  return {
    name: name || null,
    image: normalizeImageRef(image),
    body: {
      Image: normalizeImageRef(image),
      ...(env.length ? { Env: env } : {}),
      ...(cmd.length ? { Cmd: cmd } : {}),
      ExposedPorts: exposed,
      Labels: { 'vm2api.cluster': '1' },
      HostConfig: {
        PortBindings: bindings,
        RestartPolicy: { Name: restart },
      },
    },
  }
}

function containerView(c) {
  return {
    id: c.Id,
    name: String(c.Names?.[0] || '').replace(/^\//, ''),
    image: c.Image,
    state: c.State,
    status: c.Status,
    created_at: c.Created ? new Date(c.Created * 1000).toISOString() : null,
    ports: (c.Ports || [])
      .filter((p) => p.PublicPort)
      .map(
        (p) =>
          `${p.IP && p.IP !== '0.0.0.0' && p.IP !== '::' ? `${p.IP}:` : ''}${p.PublicPort}:${p.PrivatePort}/${p.Type}`,
      )
      .filter((v, i, all) => all.indexOf(v) === i),
    managed: c.Labels?.['vm2api.cluster'] === '1',
    // A slot and its exit share this id: kin-02 (slot) / kin-02-egress (egress).
    vm_id: c.Labels?.['kin.vm.id'] || c.Labels?.['kin.egress.vm'] || null,
    role: c.Labels?.['kin.vm.id'] ? 'slot' : c.Labels?.['kin.egress'] === '1' ? 'egress' : null,
  }
}

const CONTAINER_ID_RE = /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$/

function containerPath(id) {
  if (!CONTAINER_ID_RE.test(String(id || ''))) throw new ClusterError(400, 'invalid_container', '容器 ID 不合法')
  return `/containers/${encodeURIComponent(id)}`
}

export async function dockerPing(connect) {
  const res = await dockerRequest(connect, { path: '/_ping', timeoutMs: 10_000 })
  if (res.status !== 200) throw new ClusterError(502, 'docker_unavailable', dockerMessage(res))
  return true
}

export async function dockerInfo(connect) {
  const [v, info] = await Promise.all([
    dockerJson(connect, { path: '/version', timeoutMs: 10_000 }),
    dockerJson(connect, { path: '/info', timeoutMs: 15_000 }),
  ])
  return {
    version: v?.Version || null,
    api_version: v?.ApiVersion || null,
    os: info?.OperatingSystem || null,
    arch: info?.Architecture || null,
    cpus: info?.NCPU ?? null,
    mem_bytes: info?.MemTotal ?? null,
    root_dir: info?.DockerRootDir ?? null,
    containers: info?.Containers ?? null,
    running: info?.ContainersRunning ?? null,
    images: info?.Images ?? null,
  }
}

export async function listContainers(connect) {
  const rows = await dockerJson(connect, { path: '/containers/json?all=1' })
  return (rows || []).map(containerView)
}

export async function pullImage(connect, image, { onLog } = {}) {
  let streamError = null
  let tail = ''
  const res = await dockerRequest(connect, {
    method: 'POST',
    path: `/images/create?fromImage=${encodeURIComponent(image)}`,
    timeoutMs: 10 * 60_000,
    onChunk: (chunk) => {
      tail = (tail + chunk.toString('utf8')).slice(-65536)
      const lines = tail.split('\n')
      tail = lines.pop() || ''
      for (const line of lines) {
        if (!line.trim()) continue
        try {
          const evt = JSON.parse(line)
          if (evt.error) streamError = evt.error
          const text = evt.status || evt.error
          if (text && onLog) onLog(String(text))
        } catch {}
      }
    },
  })
  if (res.status !== 200) throw new ClusterError(502, 'docker_pull_failed', dockerMessage(res))
  if (streamError) throw new ClusterError(502, 'docker_pull_failed', `拉取镜像失败：${streamError}`)
}

/** Use the image already on the node. Pull from the registry only when it is absent. */
export async function ensureImage(connect, ref, { onLog } = {}) {
  if (await imagePresent(connect, ref)) return 'present'
  await pullImage(connect, ref, { onLog })
  if (!(await imagePresent(connect, ref))) {
    throw new ClusterError(502, 'docker_pull_failed', `节点拉取后仍没有镜像 ${ref}`)
  }
  return 'pulled'
}

export async function createAndStartContainer(connect, input) {
  const spec = buildCreateSpec(input)
  const createPath = `/containers/create${spec.name ? `?name=${encodeURIComponent(spec.name)}` : ''}`
  let res = await dockerRequest(connect, { method: 'POST', path: createPath, body: spec.body })
  if (res.status === 404) {
    await pullImage(connect, spec.image)
    res = await dockerRequest(connect, { method: 'POST', path: createPath, body: spec.body })
  }
  if (res.status !== 201) {
    throw new ClusterError(res.status === 409 ? 409 : 502, 'docker_create_failed', dockerMessage(res))
  }
  const { Id: id } = JSON.parse(res.body.toString('utf8'))
  await containerAction(connect, id, 'start')
  return { id, name: spec.name, image: spec.image }
}

export async function containerAction(connect, id, action, { t } = {}) {
  if (!['start', 'stop', 'restart'].includes(action)) {
    throw new ClusterError(400, 'invalid_action', '不支持的容器操作')
  }
  // 304 = already in the requested state; treat as success.
  const q = action === 'stop' && Number.isFinite(Number(t)) ? `?t=${Math.max(0, Number(t))}` : ''
  await dockerJson(
    connect,
    { method: 'POST', path: `${containerPath(id)}/${action}${q}`, timeoutMs: 60_000 },
    [204, 304],
  )
}

/** Send a signal (e.g. HUP for a config reload) to a running container. */
export async function signalContainer(connect, id, signal) {
  if (!/^[A-Z0-9]+$/.test(String(signal || ''))) throw new ClusterError(400, 'invalid_signal', '信号名不合法')
  await dockerJson(
    connect,
    { method: 'POST', path: `${containerPath(id)}/kill?signal=${signal}`, timeoutMs: 30_000 },
    [204],
  )
}

export async function removeContainer(connect, id) {
  await dockerJson(connect, { method: 'DELETE', path: `${containerPath(id)}?force=1&v=1`, timeoutMs: 60_000 }, [204])
}

/** Preserve the container object for a rollback instead of deleting it. */
export async function renameContainer(connect, id, name) {
  if (!NAME_RE.test(String(name || ''))) throw new ClusterError(400, 'invalid_name', '容器名不合法')
  await dockerJson(
    connect,
    { method: 'POST', path: `${containerPath(id)}/rename?name=${encodeURIComponent(name)}`, timeoutMs: 30_000 },
    [204],
  )
}

export async function containerLogs(connect, id, { tail = 200, tty = null } = {}) {
  const n = Math.min(5000, Math.max(1, Number.parseInt(tail, 10) || 200))
  const isTty =
    typeof tty === 'boolean' ? tty : !!(await dockerJson(connect, { path: `${containerPath(id)}/json` }))?.Config?.Tty
  const res = await dockerRequest(connect, {
    path: `${containerPath(id)}/logs?stdout=1&stderr=1&timestamps=1&tail=${n}`,
  })
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  const lines = isTty ? [{ stream: 'stdout', text: res.body.toString('utf8') }] : demuxDockerLog(res.body)
  return { tty: isTty, lines }
}

/** Container JSON or null when it does not exist. */
export async function inspectContainerOrNull(connect, id) {
  const res = await dockerRequest(connect, { path: `${containerPath(id)}/json`, timeoutMs: 15_000 })
  if (res.status === 404) return null
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  return JSON.parse(res.body.toString('utf8'))
}

/** Create from a full Engine API body (callers own validation). Returns the container id. */
export async function createContainerRaw(connect, name, body) {
  const res = await dockerRequest(connect, {
    method: 'POST',
    path: `/containers/create?name=${encodeURIComponent(name)}`,
    body,
    timeoutMs: 60_000,
  })
  if (res.status !== 201) {
    throw new ClusterError(res.status === 409 ? 409 : 502, 'docker_create_failed', dockerMessage(res))
  }
  return JSON.parse(res.body.toString('utf8')).Id
}

/** `docker exec -d`: fire and forget, the exit code is not observed. */
export async function execDetached(connect, id, cmd, { user } = {}) {
  const created = await dockerJson(
    connect,
    {
      method: 'POST',
      path: `${containerPath(id)}/exec`,
      body: { Cmd: cmd, AttachStdout: false, AttachStderr: false, ...(user ? { User: user } : {}) },
    },
    [201],
  )
  await dockerJson(connect, { method: 'POST', path: `/exec/${created.Id}/start`, body: { Detach: true } }, [200])
}

const EXEC_ID_RE = /^[a-f0-9]{64}$/

function execPath(execId) {
  if (!EXEC_ID_RE.test(String(execId || ''))) throw new ClusterError(400, 'invalid_exec', 'exec ID 不合法')
  return `/exec/${execId}`
}

/**
 * `docker exec -it` over the Engine API. The start call is hijacked
 * (`Upgrade: tcp`); with Tty the stream is raw, no 8-byte frame headers.
 * @returns {Promise<{ execId: string, stream: import('node:stream').Duplex }>}
 */
/** POST /exec/:id/start with an HTTP upgrade; resolves the raw hijacked stream. */
async function hijackExecStart(connect, execId, startBody) {
  const start = `${execPath(execId)}/start`
  const socket = await connect({ long: true })
  const payload = Buffer.from(JSON.stringify(startBody))
  const agent = new http.Agent({ keepAlive: false })
  agent.createConnection = () => socket
  const stream = await new Promise((resolve, reject) => {
    let settled = false
    const finish = (fn, value) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      fn(value)
    }
    const req = http.request({
      method: 'POST',
      path: start,
      host: 'docker',
      agent,
      headers: {
        'content-type': 'application/json',
        'content-length': payload.length,
        connection: 'Upgrade',
        upgrade: 'tcp',
      },
    })
    const timer = setTimeout(() => {
      req.destroy(new ClusterError(504, 'docker_timeout', `Docker API 超时：POST ${start}`))
    }, 30_000)
    req.on('upgrade', (_res, raw, head) => {
      if (head?.length) raw.unshift(head)
      finish(resolve, raw)
    })
    // Only a refusal answers without 101 (no such exec, container stopped).
    req.on('response', (res) => {
      const chunks = []
      res.on('data', (chunk) => chunks.push(chunk))
      res.on('end', () => {
        socket.destroy()
        const status = res.statusCode === 404 || res.statusCode === 409 ? res.statusCode : 502
        finish(
          reject,
          new ClusterError(
            status,
            'docker_exec_failed',
            dockerMessage({ status: res.statusCode, body: Buffer.concat(chunks) }),
          ),
        )
      })
      res.on('error', (err) => {
        socket.destroy()
        finish(reject, new ClusterError(502, 'docker_io_failed', `Docker API 读取失败：${err.message}`))
      })
      res.once('close', () => {
        if (!settled && !res.complete) {
          socket.destroy()
          finish(reject, new ClusterError(502, 'docker_io_failed', `Docker API 连接提前关闭：POST ${start}`))
        }
      })
    })
    req.on('error', (err) => {
      socket.destroy()
      finish(
        reject,
        err instanceof ClusterError
          ? err
          : new ClusterError(502, 'docker_io_failed', `Docker API 失败：${err.message}`),
      )
    })
    req.end(payload)
  })
  return stream
}

export async function openExecTty(connect, id, { cmd, env = [], user, workingDir, cols = 80, rows = 24 } = {}) {
  const created = await dockerJson(
    connect,
    {
      method: 'POST',
      path: `${containerPath(id)}/exec`,
      body: {
        Cmd: cmd,
        Env: env,
        Tty: true,
        AttachStdin: true,
        AttachStdout: true,
        AttachStderr: true,
        ...(user ? { User: user } : {}),
        ...(workingDir ? { WorkingDir: workingDir } : {}),
      },
    },
    [201],
  )
  const stream = await hijackExecStart(connect, created.Id, { Detach: false, Tty: true, ConsoleSize: [rows, cols] })
  return { execId: created.Id, stream }
}

/**
 * Binary-safe exec: no TTY, so no line discipline rewrites bytes (a TTY turns
 * 0x03 into SIGINT and CR into LF). Docker multiplexes stdout/stderr in 8-byte
 * framed records when Tty is false; `onStdout` receives the demuxed stdout bytes,
 * stdin is written raw to `stream`. Used by the slot desktop to pipe RFB.
 */
export async function openExecStream(connect, id, { cmd, env = [], user, onStdout, onStderr } = {}) {
  const created = await dockerJson(
    connect,
    {
      method: 'POST',
      path: `${containerPath(id)}/exec`,
      body: {
        Cmd: cmd,
        Env: env,
        Tty: false,
        AttachStdin: true,
        AttachStdout: true,
        AttachStderr: true,
        ...(user ? { User: user } : {}),
      },
    },
    [201],
  )
  const stream = await hijackExecStart(connect, created.Id, { Detach: false, Tty: false })
  const decode = createDockerFrameDecoder((type, chunk) => {
    if (type === 2) onStderr?.(chunk)
    else onStdout?.(chunk)
  })
  stream.on('data', decode)
  return { execId: created.Id, stream }
}

/**
 * Decoder for Docker's multiplexed attach stream: [type, 0, 0, 0, size(u32 BE)]
 * followed by `size` payload bytes. Frames may straddle chunk boundaries.
 * @param {(type: number, payload: Buffer) => void} onFrame
 */
export function createDockerFrameDecoder(onFrame) {
  let pending = Buffer.alloc(0)
  return (chunk) => {
    pending = pending.length ? Buffer.concat([pending, chunk]) : chunk
    while (pending.length >= 8) {
      const size = pending.readUInt32BE(4)
      if (pending.length < 8 + size) break
      const type = pending[0]
      const payload = pending.subarray(8, 8 + size)
      pending = pending.subarray(8 + size)
      if (size > 0) onFrame(type, payload)
    }
  }
}

export async function resizeExec(connect, execId, { cols, rows }) {
  await dockerJson(connect, { method: 'POST', path: `${execPath(execId)}/resize?h=${rows}&w=${cols}` }, [200, 201])
}

export async function inspectExec(connect, execId, { timeoutMs = 10_000 } = {}) {
  return dockerJson(connect, { path: `${execPath(execId)}/json`, timeoutMs })
}

export async function imagePresent(connect, ref) {
  const res = await dockerRequest(connect, { path: `/images/${encodeURIComponent(ref)}/json`, timeoutMs: 15_000 })
  if (res.status === 404) return false
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  return true
}

/** Local image id (`sha256:…`) for a ref, or null when the engine does not have it. */
export async function imageIdOrNull(connect, ref) {
  const res = await dockerRequest(connect, { path: `/images/${encodeURIComponent(ref)}/json`, timeoutMs: 15_000 })
  if (res.status === 404) return null
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  return JSON.parse(res.body.toString('utf8')).Id || null
}

/** Every image on the engine (repo tags included); the caller filters. */
export async function listImages(connect) {
  return dockerJson(connect, { path: '/images/json', timeoutMs: 30_000 })
}

/**
 * Untag one image reference without force. False when the engine refuses (409: a container,
 * even a stopped one, still uses it) or the tag is already gone.
 */
export async function removeImageTag(connect, ref) {
  const res = await dockerRequest(connect, {
    method: 'DELETE',
    path: `/images/${encodeURIComponent(ref)}`,
    timeoutMs: 60_000,
  })
  if (res.status === 200) return true
  if (res.status === 404 || res.status === 409) return false
  throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
}

/** Prune only untagged images that are not referenced by any container. */
export async function pruneDanglingImages(connect) {
  const filters = encodeURIComponent(JSON.stringify({ dangling: ['true'] }))
  try {
    const res = await dockerRequest(connect, {
      method: 'POST',
      path: `/images/prune?filters=${filters}`,
      timeoutMs: 60_000,
    })
    if (res.status !== 200) {
      return { deleted: 0, spaceReclaimed: 0, error: `HTTP ${res.status}: ${dockerMessage(res)}` }
    }
    const result = JSON.parse(res.body.toString('utf8') || '{}')
    return {
      deleted: Array.isArray(result.ImagesDeleted) ? result.ImagesDeleted.length : 0,
      spaceReclaimed: Number.isFinite(result.SpaceReclaimed) ? result.SpaceReclaimed : 0,
      error: null,
    }
  } catch (err) {
    return { deleted: 0, spaceReclaimed: 0, error: err.message || String(err) }
  }
}

/** Remove a named volume; a missing volume is not an error. */
export async function removeVolume(connect, name) {
  const res = await dockerRequest(connect, {
    method: 'DELETE',
    path: `/volumes/${encodeURIComponent(name)}?force=1`,
    timeoutMs: 30_000,
  })
  if (res.status === 204 || res.status === 404) return
  throw new ClusterError(502, 'docker_volume_remove_failed', dockerMessage(res))
}

/** Inspect a named volume; null when it does not exist. */
export async function inspectVolumeOrNull(connect, name) {
  const res = await dockerRequest(connect, { path: `/volumes/${encodeURIComponent(name)}`, timeoutMs: 15_000 })
  if (res.status === 404) return null
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  return JSON.parse(res.body.toString('utf8'))
}

/** Create a named volume. Idempotent: an existing name is left untouched. */
export async function ensureVolume(connect, name, labels = {}) {
  const res = await dockerRequest(connect, {
    method: 'POST',
    path: '/volumes/create',
    body: { Name: name, Labels: labels },
    timeoutMs: 30_000,
  })
  if (res.status !== 201) throw new ClusterError(502, 'docker_volume_create_failed', dockerMessage(res))
  return JSON.parse(res.body.toString('utf8'))
}

export async function inspectNetworkOrNull(connect, name) {
  const res = await dockerRequest(connect, { path: `/networks/${encodeURIComponent(name)}`, timeoutMs: 15_000 })
  if (res.status === 404) return null
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  return JSON.parse(res.body.toString('utf8'))
}

/** Every network on the node, IPAM included, so subnet allocation can see what is taken. */
export async function listNetworks(connect) {
  const res = await dockerRequest(connect, { path: '/networks', timeoutMs: 20_000 })
  if (res.status !== 200) throw new ClusterError(502, 'docker_api_error', dockerMessage(res))
  const parsed = JSON.parse(res.body.toString('utf8'))
  return Array.isArray(parsed) ? parsed : []
}

export async function createNetwork(connect, body) {
  const res = await dockerRequest(connect, { method: 'POST', path: '/networks/create', body, timeoutMs: 30_000 })
  // 409: a concurrent create won; the caller re-inspects.
  if (res.status !== 201 && res.status !== 409) {
    throw new ClusterError(502, 'docker_network_failed', dockerMessage(res))
  }
}

export async function removeNetwork(connect, name) {
  const res = await dockerRequest(connect, { method: 'DELETE', path: `/networks/${encodeURIComponent(name)}` })
  // 404: already gone. 403/409: a container joined meanwhile; it keeps the network.
  if (res.status === 204 || res.status === 404 || res.status === 403 || res.status === 409) return
  throw new ClusterError(502, 'docker_network_failed', dockerMessage(res))
}

/** Detach a container so its static IP / aliases are free for a replacement join. */
export async function disconnectContainerFromNetwork(connect, network, container) {
  await dockerJson(
    connect,
    {
      method: 'POST',
      path: `/networks/${encodeURIComponent(network)}/disconnect`,
      body: { Container: container },
      timeoutMs: 30_000,
    },
    [200, 204, 404],
  )
}

/** Re-attach a container with the endpoint it had before a failed migration rollback. */
export async function connectContainerToNetwork(connect, network, container, endpointConfig = {}) {
  await dockerJson(
    connect,
    {
      method: 'POST',
      path: `/networks/${encodeURIComponent(network)}/connect`,
      body: { Container: container, EndpointConfig: endpointConfig },
      timeoutMs: 30_000,
    },
    [200, 204],
  )
}

/**
 * POST /build with a (gzip) tar context stream. Progress is NDJSON; a failure
 * after the 200 header only shows up as an `error` line.
 */
export async function buildImage(connect, { tag, context, onLog, timeoutMs = 30 * 60_000 }) {
  let streamError = null
  let tail = ''
  const res = await dockerRequest(connect, {
    method: 'POST',
    path: `/build?t=${encodeURIComponent(tag)}&rm=1&forcerm=1`,
    stream: context,
    contentType: 'application/x-tar',
    timeoutMs,
    onChunk: (chunk) => {
      tail = (tail + chunk.toString('utf8')).slice(-65536)
      const lines = tail.split('\n')
      tail = lines.pop() || ''
      for (const line of lines) {
        if (!line.trim()) continue
        try {
          const evt = JSON.parse(line)
          if (evt.error) streamError = evt.error
          const text = evt.stream || evt.status || evt.error
          if (text && onLog) onLog(String(text))
        } catch {}
      }
    },
  })
  if (res.status !== 200) throw new ClusterError(502, 'docker_build_failed', dockerMessage(res))
  if (streamError) throw new ClusterError(502, 'docker_build_failed', `构建失败：${streamError}`)
}
