import http from 'node:http'

const DEFAULT_TIMEOUT_MS = 30_000

function request({
  socketPath,
  capability,
  method,
  path,
  principal,
  session,
  policy,
  body,
  codec,
  maxBodyBytes,
  timeoutMs = DEFAULT_TIMEOUT_MS,
}) {
  return new Promise((resolve, reject) => {
    let settled = false
    const doneResolve = (value) => {
      if (settled) return
      settled = true
      resolve(value)
    }
    const doneReject = (error) => {
      if (settled) return
      settled = true
      reject(error)
    }
    const failUnavailable = (error) => {
      const wrapped = new Error('redaction_unavailable')
      wrapped.status = 503
      wrapped.code = 'redaction_unavailable'
      wrapped.cause = error
      doneReject(wrapped)
    }

    const req = http.request(
      {
        socketPath,
        method,
        path,
        headers: {
          'x-kin-redact-capability': capability,
          'x-kin-redact-principal': principal || '',
          'x-kin-redact-session': session || '',
          'x-kin-redact-policy': Buffer.from(JSON.stringify(policy || {}), 'utf8').toString('base64'),
          'x-kin-redact-codec': codec || 'text',
          ...(maxBodyBytes == null ? {} : { 'x-kin-redact-max-body-bytes': String(maxBodyBytes) }),
          'content-type': 'application/octet-stream',
        },
      },
      (res) => {
        const chunks = []
        res.on('data', (chunk) => chunks.push(chunk))
        res.on('error', failUnavailable)
        res.on('aborted', () => failUnavailable(new Error('redaction_response_aborted')))
        res.on('end', () => {
          const payload = Buffer.concat(chunks)
          if (res.statusCode >= 200 && res.statusCode < 300) {
            doneResolve({ status: res.statusCode, body: payload.toString('utf8') })
            return
          }
          const text = payload.toString('utf8').trim()
          let fault
          try {
            fault = JSON.parse(text)?.error
          } catch {}
          const error = new Error(fault?.message || text || 'redaction_unavailable')
          error.status = res.statusCode
          error.code = fault?.code || text || 'redaction_unavailable'
          if (fault?.details) error.details = fault.details
          doneReject(error)
        })
      },
    )
    if (Number.isFinite(timeoutMs) && timeoutMs > 0) {
      req.setTimeout(timeoutMs, () => {
        req.destroy(new Error('redaction_timeout'))
      })
    }
    req.on('error', failUnavailable)
    if (body != null) req.write(body)
    req.end()
  })
}

export function createRedactionClient({ socketPath, capability, timeoutMs = DEFAULT_TIMEOUT_MS }) {
  return {
    health() {
      return request({ socketPath, capability, method: 'GET', path: '/health', body: '', timeoutMs })
    },
    mask({ principal, session, policy, body, maxBodyBytes }) {
      return request({
        socketPath,
        capability,
        method: 'POST',
        path: '/v1/mask',
        principal,
        session,
        policy,
        body,
        maxBodyBytes,
        codec: 'json',
        timeoutMs,
      })
    },
    restore({ principal, session, policy, body, codec = 'json', maxBodyBytes }) {
      return request({
        socketPath,
        capability,
        method: 'POST',
        path: '/v1/restore',
        principal,
        session,
        policy,
        body,
        maxBodyBytes,
        codec,
        timeoutMs,
      })
    },
    validate({ policy }) {
      return request({
        socketPath,
        capability,
        method: 'POST',
        path: '/v1/validate',
        policy,
        body: '',
        timeoutMs,
      })
    },
  }
}
