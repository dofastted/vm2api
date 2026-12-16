/**
 * End-to-end reachability check: proxy -> api.anthropic.com:443 -> TLS handshake.
 *
 * Purely informational. It never touches the pool's health fields; ProxyPool
 * keeps the answer in memory next to (not inside) the health verdict. The
 * handshake is the whole check: no HTTP request is sent and no credential of
 * ours leaves the machine.
 *
 * Why not reuse `_socksProbe` / `_httpProbe`: those name an IPv4 literal as the
 * CONNECT target. Here the proxy has to resolve the hostname itself (SOCKS5
 * ATYP 0x03, the `socks5h` behaviour), and the server certificate is verified,
 * because an unverified "handshake succeeded" only proves that *something*
 * answered on 443.
 */
import net from 'node:net'
import tls from 'node:tls'
import { normalizeSocksHost } from './socks-address.mjs'

export const ANTHROPIC_PROBE_TARGET = Object.freeze({ host: 'api.anthropic.com', port: 443 })
export const ANTHROPIC_PROBE_DEFAULT_TIMEOUT_MS = 8000

/** Certificate-chain / hostname verification failures: the peer is not who it claims to be. */
const CERT_ERROR_CODE =
  /^(?:ERR_TLS_CERT_ALTNAME_INVALID|UNABLE_TO_(?:GET|VERIFY|DECRYPT|DECODE)\w*|CERT_\w+|DEPTH_ZERO_SELF_SIGNED_CERT|SELF_SIGNED_CERT_IN_CHAIN|INVALID_CA|PATH_LENGTH_EXCEEDED|INVALID_PURPOSE|HOSTNAME_MISMATCH)$/

/** A proxy's CONNECT reply is a status line plus a few headers; anything larger is not one. */
const MAX_HTTP_HEAD_BYTES = 16 * 1024

function detailOf(value) {
  return String(value?.message || value || '').slice(0, 200)
}

/**
 * One probe run: a single deadline, every socket it opens tracked so that it
 * is destroyed (and unregistered from the pool's cancellation registry) on the
 * first verdict.
 */
function createAttempt({ mode, timeoutMs, registerSocket }) {
  const started = Date.now()
  const tracked = []
  let phase = 'connect'
  let settled = false
  let resolveResult
  const done = new Promise((resolve) => {
    resolveResult = resolve
  })
  let timer = null
  const settle = (result) => {
    if (settled) return
    settled = true
    clearTimeout(timer)
    // Newest first: a TLSSocket must go before the socket it wraps.
    for (const { socket, release } of tracked.toReversed()) {
      release()
      try {
        socket.destroy()
      } catch {
        /* already gone */
      }
    }
    resolveResult({ mode, ...result })
  }
  const fail = (code, error = null) =>
    settle({ ok: false, latency_ms: null, code, error: error ? detailOf(error) : null })
  const succeed = () => settle({ ok: true, latency_ms: Date.now() - started, code: null, error: null })
  timer = setTimeout(
    () =>
      fail(phase === 'tls' ? 'tls_timeout' : 'timeout', phase === 'tls' ? 'tls_handshake_timeout' : 'connect_timeout'),
    timeoutMs,
  )
  return {
    done,
    fail,
    succeed,
    setPhase: (next) => {
      phase = next
    },
    phase: () => phase,
    track(socket) {
      const release = registerSocket?.(socket)
      tracked.push({ socket, release: typeof release === 'function' ? release : () => {} })
      return socket
    },
  }
}

function tlsErrorVerdict(err) {
  const code = String(err?.code || '')
  return [CERT_ERROR_CODE.test(code) ? 'tls_cert_invalid' : 'tls_failed', `${code} ${detailOf(err)}`.trim()]
}

/**
 * Start the handshake on an open tunnel. `servername` doubles as the hostname
 * the certificate must match; `rejectUnauthorized` is fixed here on purpose.
 */
function handshake(attempt, socket, target, ca) {
  attempt.setPhase('tls')
  const secure = attempt.track(
    tls.connect({
      ...(ca ? { ca } : {}),
      socket,
      servername: target.host,
      rejectUnauthorized: true,
    }),
  )
  secure.once('secureConnect', () => attempt.succeed())
  secure.once('error', (err) => attempt.fail(...tlsErrorVerdict(err)))
  secure.once('close', () => attempt.fail('tls_failed', 'closed_before_handshake'))
}

function socksTunnel(attempt, socket, proxy, target, onTunnel) {
  const user = Buffer.from(String(proxy.username || ''), 'utf8')
  const pass = Buffer.from(String(proxy.password || ''), 'utf8')
  const domain = Buffer.from(target.host, 'utf8')
  let phase = 'greeting'
  let buf = Buffer.alloc(0)

  const sendConnect = () => {
    phase = 'connect'
    const port = Buffer.alloc(2)
    port.writeUInt16BE(target.port)
    socket.write(Buffer.concat([Buffer.from([0x05, 0x01, 0x00, 0x03, domain.length]), domain, port]))
  }

  socket.on('connect', () => socket.write(Buffer.from([0x05, 0x02, 0x00, 0x02])))
  const onData = (chunk) => {
    buf = Buffer.concat([buf, chunk])
    if (phase === 'greeting') {
      if (buf.length < 2) return
      if (buf[0] !== 0x05) return attempt.fail('not_socks5', 'first_byte_not_0x05')
      const method = buf[1]
      buf = buf.subarray(2)
      // 0xff = no acceptable method: the proxy wants an authentication we did not offer.
      if (method === 0xff) return attempt.fail('proxy_auth_failed', 'no_acceptable_auth_method')
      if (method === 0x02) {
        if (!user.length && !pass.length) return attempt.fail('proxy_auth_required', 'proxy_requires_credentials')
        if (user.length > 255 || pass.length > 255) return attempt.fail('proxy_auth_failed', 'credentials_too_long')
        phase = 'auth'
        socket.write(Buffer.concat([Buffer.from([0x01, user.length]), user, Buffer.from([pass.length]), pass]))
        return
      }
      if (method !== 0x00) return attempt.fail('not_socks5', `unexpected_method_0x${method.toString(16)}`)
      sendConnect()
      return
    }
    if (phase === 'auth') {
      if (buf.length < 2) return
      const accepted = buf[0] === 0x01 && buf[1] === 0x00
      buf = buf.subarray(2)
      if (!accepted) return attempt.fail('proxy_auth_failed', 'credentials_rejected')
      sendConnect()
      return
    }
    if (phase === 'connect') {
      if (buf.length < 4) return
      if (buf[0] !== 0x05) return attempt.fail('not_socks5', 'connect_reply_not_socks5')
      if (buf[1] !== 0x00) return attempt.fail('target_unreachable', `socks_rep=0x${buf[1].toString(16)}`)
      const atyp = buf[3]
      const need = atyp === 0x01 ? 10 : atyp === 0x04 ? 22 : atyp === 0x03 ? 7 + (buf[4] ?? 0) : -1
      if (need < 0) return attempt.fail('not_socks5', `unexpected_atyp_0x${atyp.toString(16)}`)
      // The whole bound address has to be consumed before TLS owns the stream.
      if (buf.length < need) return
      socket.off('data', onData)
      onTunnel()
    }
  }
  socket.on('data', onData)
}

function httpTunnel(attempt, socket, proxy, target, onTunnel) {
  let buf = Buffer.alloc(0)
  socket.on('connect', () => {
    const authority = `${target.host}:${target.port}`
    const lines = [`CONNECT ${authority} HTTP/1.1`, `Host: ${authority}`]
    if (proxy.username) {
      const token = Buffer.from(`${proxy.username}:${proxy.password || ''}`, 'utf8').toString('base64')
      lines.push(`Proxy-Authorization: Basic ${token}`)
    }
    socket.write(`${lines.join('\r\n')}\r\n\r\n`)
  })
  const onData = (chunk) => {
    buf = Buffer.concat([buf, chunk])
    const eol = buf.indexOf('\r\n')
    if (eol < 0) {
      if (buf.length > 4096) attempt.fail('not_http_proxy', 'no_status_line')
      return
    }
    const m = /^HTTP\/1\.[01] (\d{3})/.exec(buf.subarray(0, eol).toString('latin1'))
    if (!m) return attempt.fail('not_http_proxy', 'not_a_status_line')
    const status = Number(m[1])
    if (status === 407) {
      return proxy.username
        ? attempt.fail('proxy_auth_failed', 'http_407')
        : attempt.fail('proxy_auth_required', 'http_407')
    }
    if (status < 200 || status >= 300) return attempt.fail('target_unreachable', `http_${status}`)
    // A 2xx reply carries headers; TLS must start after the blank line, not inside them.
    if (buf.indexOf('\r\n\r\n') < 0) {
      if (buf.length > MAX_HTTP_HEAD_BYTES) attempt.fail('not_http_proxy', 'response_head_too_large')
      return
    }
    socket.off('data', onData)
    onTunnel()
  }
  socket.on('data', onData)
}

/**
 * Probe `target` through `proxy` (`scheme: 'socks5' | 'http'`). Resolves, never
 * rejects, with `{ ok, latency_ms, code, error, mode: 'proxy' }`.
 *
 * `ca` exists so a test can trust its own certificate authority; verification
 * itself is not configurable. `registerSocket(socket)` returns an unregister
 * function, letting the pool tear a probe down when policy flips mid-flight.
 */
export function probeAnthropicThroughProxy(
  proxy,
  { target = ANTHROPIC_PROBE_TARGET, timeoutMs = ANTHROPIC_PROBE_DEFAULT_TIMEOUT_MS, ca, registerSocket } = {},
) {
  const attempt = createAttempt({ mode: 'proxy', timeoutMs, registerSocket })
  try {
    const host = normalizeSocksHost(proxy?.host)
    if (!host) {
      attempt.fail('proxy_connect_failed', 'invalid_proxy_host')
      return attempt.done
    }
    if (Buffer.byteLength(target.host, 'utf8') > 255) {
      attempt.fail('target_unreachable', 'target_host_too_long')
      return attempt.done
    }
    const socket = attempt.track(net.connect({ host, port: proxy.port }))
    // Evidence-based classification: only bytes that are not the expected
    // protocol say "wrong port"; a bare close is just a failed connection.
    const onTrouble = (err) =>
      attempt.phase() === 'tls'
        ? attempt.fail('tls_failed', err || 'connection_closed')
        : attempt.fail('proxy_connect_failed', err || 'connection_closed')
    socket.on('error', onTrouble)
    socket.on('close', () => onTrouble(null))
    const onTunnel = () => handshake(attempt, socket, target, ca)
    if (proxy.scheme === 'http') httpTunnel(attempt, socket, proxy, target, onTunnel)
    else socksTunnel(attempt, socket, proxy, target, onTunnel)
  } catch (err) {
    attempt.fail('proxy_connect_failed', err)
  }
  return attempt.done
}

/**
 * Same handshake without a proxy: the control plane's own row leaves through
 * the host's default route. Resolves `{ ..., mode: 'direct' }`.
 */
export function probeAnthropicDirect({
  target = ANTHROPIC_PROBE_TARGET,
  timeoutMs = ANTHROPIC_PROBE_DEFAULT_TIMEOUT_MS,
  ca,
} = {}) {
  const attempt = createAttempt({ mode: 'direct', timeoutMs })
  try {
    const secure = attempt.track(
      tls.connect({
        ...(ca ? { ca } : {}),
        host: target.host,
        port: target.port,
        servername: target.host,
        rejectUnauthorized: true,
      }),
    )
    // `connect` is the TCP leg; from here on a stall is a handshake stall.
    secure.once('connect', () => attempt.setPhase('tls'))
    secure.once('secureConnect', () => attempt.succeed())
    secure.once('error', (err) =>
      attempt.phase() === 'tls' ? attempt.fail(...tlsErrorVerdict(err)) : attempt.fail('target_unreachable', err),
    )
    secure.once('close', () =>
      attempt.phase() === 'tls'
        ? attempt.fail('tls_failed', 'closed_before_handshake')
        : attempt.fail('target_unreachable', 'connection_closed'),
    )
  } catch (err) {
    attempt.fail('target_unreachable', err)
  }
  return attempt.done
}
