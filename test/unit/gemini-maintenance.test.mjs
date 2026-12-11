import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { validateArtifactGrantResponse } from '../../src/lib/admin/artifact-grant.mjs'
import { createArtifactDownloadHandler } from '../../src/lib/admin/artifact-routes.mjs'
import { callGeminiMaintenance, createGeminiMaintenanceHandler } from '../../src/lib/gemini/maintenance.mjs'
import { createGeminiCragSubscription } from '../../src/lib/gemini/subscription.mjs'

const root = '/api/panel/gemini/maintenance'
const base = {
  available: true,
  install_dir: '/opt/vm2api',
  service: { installed: true, active: true },
  payload: {
    state: 'installed',
    version: '0.3.0-rc.2',
    cli_version: '1.5.9',
    activation_required: false,
    issue: null,
  },
  releases: [
    {
      id: 'payload-2026.11.20-gemini-0.3.0-rc.2',
      version: '0.3.0-rc.2',
      cli_version: '1.5.9',
      installed: true,
      compatible: true,
    },
  ],
  rollback: { available: false, version: null },
  checks: [{ id: 'runtime', state: 'pass', code: null }],
  job: null,
}
const running = {
  id: 'job-test',
  action: 'diagnose',
  status: 'running',
  phase: 'verifying',
  error_code: null,
  started_at: '2026-11-22T00:00:00Z',
  finished_at: null,
}
const agy = {
  version: '1.5.20',
  state: 'ok',
  patched: true,
  supported: true,
  default: false,
  supported_versions: ['1.5.27', '1.5.20'],
  default_version: '1.5.27',
  recommended_cli_version: '1.5.27',
}
const response = { setHeader() {} }
const json = (_res, status, body) => ({ status, body })

test('maintenance paths stay admin-only and browser input cannot become a host command', async () => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(authorizePanelRoute('GET', root, role).ok, role === 'admin')
    assert.equal(authorizePanelRoute('POST', root + '/jobs', role).ok, role === 'admin')
  }
  let called = 0
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (req) => req.body,
    getDownloadBroker: async () => ({ brokerUrl: 'https://dl.vm2api.org', token: 'CRAGD1.test.sig' }),
    callMaintenance: async () => {
      called++
      return base
    },
  })
  for (const body of [
    null,
    [],
    {},
    { action: 'shell' },
    { action: 'install', command: 'id' },
    { action: 'install', url: 'https://untrusted.invalid' },
    { action: 'repair', install_dir: '/tmp/other' },
    { action: 'update_native', release_id: '../other' },
  ]) {
    const result = await handler({ method: 'POST', body }, response, root + '/jobs')
    assert.equal(result.status, 400)
    assert.equal(result.body.error.code, 'gemini_maintenance_invalid_request')
  }
  assert.equal(called, 0)
})

test('a real maintenance socket receives only the fixed operation and returns safe job state', async () => {
  const directory = await mkdtemp(path.join(os.tmpdir(), 'gemini-maintenance-'))
  const socket = path.join(directory, 'control.sock')
  const previous = process.env.KIN_GEMINI_MAINTENANCE_SOCKET
  process.env.KIN_GEMINI_MAINTENANCE_SOCKET = socket
  const received = []
  const server = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      received.push([req.url, JSON.parse(Buffer.concat(chunks).toString())])
      res.statusCode = req.url === '/jobs' ? 202 : 200
      res.setHeader('Content-Type', 'application/json')
      res.end(
        JSON.stringify({
          ...base,
          job: req.url === '/jobs' ? { ...running, stdout: 'private child output' } : null,
          credentials: 'not an API field',
        }),
      )
    })
  })
  try {
    await new Promise((resolve, reject) => server.once('error', reject).listen(socket, resolve))
    const handler = createGeminiMaintenanceHandler({
      json,
      readBody: async (req, limit) => {
        assert.equal(limit, 2048)
        return req.body
      },
    })
    const status = await handler({ method: 'GET' }, response, root)
    assert.equal(status.status, 200)
    assert.deepEqual(status.body.data, base)
    const job = await handler({ method: 'POST', body: { action: 'diagnose' } }, response, root + '/jobs')
    assert.equal(job.status, 200)
    assert.deepEqual(job.body.data.job, running)
    assert.doesNotMatch(JSON.stringify(job), /private child output|credentials/)
    assert.deepEqual(received, [
      ['/status', {}],
      ['/jobs', { action: 'diagnose' }],
    ])
  } finally {
    if (previous === undefined) delete process.env.KIN_GEMINI_MAINTENANCE_SOCKET
    else process.env.KIN_GEMINI_MAINTENANCE_SOCKET = previous
    await new Promise((resolve) => server.close(resolve))
    await rm(directory, { recursive: true, force: true })
  }
})

test('status whitelists agy fields, nullable labels and legacy snapshots', async (t) => {
  const readStatus = (snapshot) =>
    createGeminiMaintenanceHandler({ json, callMaintenance: async () => snapshot })({ method: 'GET' }, response, root)

  const status = await readStatus({ ...base, agy: { ...agy, private_path: '/run/private' } })
  assert.equal(status.status, 200)
  assert.deepEqual(status.body.data.agy, agy)

  const unknown = { ...agy, version: null, state: 'missing', patched: null, supported: false }
  const missing = await readStatus({ ...base, agy: unknown })
  assert.equal(missing.status, 200)
  assert.deepEqual(missing.body.data.agy, unknown)

  const fixed = { ...agy, version: '1.5.27', default: true, recommended_cli_version: null }
  const defaultStatus = await readStatus({ ...base, agy: fixed })
  assert.equal(defaultStatus.status, 200)
  assert.deepEqual(defaultStatus.body.data.agy, fixed)

  const legacy = await readStatus(base)
  assert.equal(legacy.status, 200)
  assert.equal(Object.hasOwn(legacy.body.data, 'agy'), false)

  const invalid = [
    ['block type', null],
    ['version', { ...agy, version: '/private' }],
    ['state', { ...agy, state: 'unknown' }],
    ['patched', { ...agy, patched: 'true' }],
    ['supported', { ...agy, supported: 1 }],
    ['default', { ...agy, default: null }],
    ['supported_versions type', { ...agy, supported_versions: '1.5.27' }],
    ['supported_versions length', { ...agy, supported_versions: Array(9).fill('1.5.27') }],
    ['supported_versions element', { ...agy, supported_versions: ['1.5.27', '/private'] }],
    ['default_version', { ...agy, default_version: null }],
    ['recommended_cli_version', { ...agy, recommended_cli_version: '/private' }],
  ]
  for (const [field, value] of invalid) {
    await t.test(`rejects invalid agy ${field}`, async () => {
      const result = await readStatus({ ...base, agy: value })
      assert.equal(result.status, 503)
      assert.equal(result.body.error.code, 'gemini_maintenance_protocol_error')
    })
  }
})

test('missing helper is a bootstrap prerequisite, not a successful install job', async () => {
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (req) => req.body,
    getDownloadBroker: async () => ({ brokerUrl: 'https://dl.vm2api.org', token: 'CRAGD1.test.sig' }),
    callMaintenance: async () => {
      throw Object.assign(new Error('private socket path'), {
        code: 'gemini_maintenance_unavailable',
      })
    },
  })
  const status = await handler({ method: 'GET' }, response, root)
  assert.deepEqual(status, {
    status: 200,
    body: {
      ok: true,
      data: {
        available: false,
        bootstrap_required: true,
        code: 'gemini_maintenance_unavailable',
      },
    },
  })
  const job = await handler({ method: 'POST', body: { action: 'install' } }, response, root + '/jobs')
  assert.equal(job.status, 503)
  assert.equal(job.body.error.code, 'gemini_maintenance_unavailable')
  assert.doesNotMatch(JSON.stringify(job), /private socket path/)
})

test('busy and incompatible host operations preserve their failure rather than inventing completion', async () => {
  for (const code of ['gemini_maintenance_busy', 'gemini_cli_incompatible']) {
    const handler = createGeminiMaintenanceHandler({
      json,
      readBody: async (req) => req.body,
      getDownloadBroker: async () => ({ brokerUrl: 'https://dl.vm2api.org', token: 'CRAGD1.test.sig' }),
      callMaintenance: async () => {
        throw Object.assign(new Error('internal details'), {
          status: 409,
          code,
        })
      },
    })
    const result = await handler(
      {
        method: 'POST',
        body: { action: 'update_cli', release_id: base.releases[0].id },
      },
      response,
      root + '/jobs',
    )
    assert.equal(result.status, 409)
    assert.equal(result.body.error.code, code)
    assert.doesNotMatch(JSON.stringify(result), /internal details/)
  }
})

test('malformed host snapshots and oversized socket replies are rejected', async () => {
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async () => ({}),
    callMaintenance: async () => ({
      ...base,
      job: { ...running, phase: 'a secret token is not a phase' },
    }),
  })
  const result = await handler({ method: 'GET' }, response, root)
  assert.equal(result.status, 503)
  assert.equal(result.body.error.code, 'gemini_maintenance_protocol_error')
  const directory = await mkdtemp(path.join(os.tmpdir(), 'gemini-maintenance-limit-'))
  const socket = path.join(directory, 'control.sock')
  const previous = process.env.KIN_GEMINI_MAINTENANCE_SOCKET
  process.env.KIN_GEMINI_MAINTENANCE_SOCKET = socket
  const server = http.createServer((_req, res) => res.end(JSON.stringify({ data: 'x'.repeat(256 * 1024) })))
  try {
    await new Promise((resolve, reject) => server.once('error', reject).listen(socket, resolve))
    await assert.rejects(callGeminiMaintenance('status'), {
      code: 'gemini_maintenance_protocol_error',
    })
  } finally {
    if (previous === undefined) delete process.env.KIN_GEMINI_MAINTENANCE_SOCKET
    else process.env.KIN_GEMINI_MAINTENANCE_SOCKET = previous
    await new Promise((resolve) => server.close(resolve))
    await rm(directory, { recursive: true, force: true })
  }
})

test('permission and transient failures do not request a root bootstrap', async () => {
  for (const code of [
    'gemini_maintenance_denied',
    'gemini_maintenance_timeout',
    'gemini_maintenance_transport_error',
    'gemini_maintenance_unsupported_platform',
    'gemini_maintenance_invalid_socket',
  ]) {
    const handler = createGeminiMaintenanceHandler({
      json,
      readBody: async () => ({}),
      callMaintenance: async () => {
        throw Object.assign(new Error('private detail'), { code })
      },
    })
    const result = await handler({ method: 'GET' }, response, root)
    assert.deepEqual(result.body.data, {
      available: false,
      bootstrap_required: false,
      code,
    })
  }
})

test('remote release capability flag and install release_id pass through cleanly', async () => {
  const seen = []
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (req) => req.body,
    getDownloadBroker: async () => ({ brokerUrl: 'https://dl.vm2api.org', token: 'CRAGD1.test.sig' }),
    callMaintenance: async (op, body) => {
      seen.push([op, body])
      return { ...base, supports_remote_releases: true }
    },
  })
  const status = await handler({ method: 'GET' }, response, root)
  assert.equal(status.status, 200)
  assert.equal(status.body.data.supports_remote_releases, true)
  const install = await handler(
    {
      method: 'POST',
      body: {
        action: 'install',
        release_id: 'payload-2026.11.24-gemini-0.4.6',
      },
    },
    response,
    root + '/jobs',
  )
  assert.equal(install.status, 200)
  assert.deepEqual(seen, [
    ['status', {}],
    ['jobs', { action: 'install', release_id: 'payload-2026.11.24-gemini-0.4.6' }],
  ])
})

test('outdated or pre-versioned host maintenance bundles emit gemini_host_bundle_outdated warning (#2925)', async () => {
  const realHostChecks = [
    { id: 'platform', state: 'pass', code: null },
    { id: 'runtime_service', state: 'pass', code: null },
  ]

  // 1. Legacy host daemon (<1.5.120) that omits host_bundle_version
  const legacyHandler = createGeminiMaintenanceHandler({
    json,
    readBody: async () => ({}),
    controlPlaneVersion: '1.5.114',
    callMaintenance: async () => ({ ...base, checks: realHostChecks }),
  })
  const legacyRes = await legacyHandler({ method: 'GET' }, response, root)
  assert.equal(legacyRes.status, 200)
  assert.equal(legacyRes.body.data.host_bundle_version, null)
  assert.equal(legacyRes.body.data.control_plane_version, '1.5.114')
  assert.deepEqual(
    legacyRes.body.data.checks.find((c) => c.id === 'host_bundle'),
    {
      id: 'host_bundle',
      state: 'warning',
      code: 'gemini_host_bundle_outdated',
    },
  )

  // 2. Host daemon reporting older host_bundle_version (e.g. 1.5.094 vs control plane 1.5.114)
  const driftHandler = createGeminiMaintenanceHandler({
    json,
    readBody: async () => ({}),
    controlPlaneVersion: '1.5.114',
    callMaintenance: async () => ({
      ...base,
      checks: realHostChecks,
      host_bundle_version: '1.5.094',
      control_plane_version: '1.5.094',
    }),
  })
  const driftRes = await driftHandler({ method: 'GET' }, response, root)
  assert.equal(driftRes.body.data.host_bundle_version, '1.5.094')
  assert.equal(driftRes.body.data.control_plane_version, '1.5.114')
  assert.deepEqual(
    driftRes.body.data.checks.find((c) => c.id === 'host_bundle'),
    {
      id: 'host_bundle',
      state: 'warning',
      code: 'gemini_host_bundle_outdated',
    },
  )

  // 3. Aligned host bundle version (1.5.114 == 1.5.114) passes cleanly
  const alignedHandler = createGeminiMaintenanceHandler({
    json,
    readBody: async () => ({}),
    controlPlaneVersion: '1.5.114',
    callMaintenance: async () => ({
      ...base,
      checks: realHostChecks,
      host_bundle_version: '1.5.114',
      control_plane_version: '1.5.114',
    }),
  })
  const alignedRes = await alignedHandler({ method: 'GET' }, response, root)
  assert.deepEqual(
    alignedRes.body.data.checks.find((c) => c.id === 'host_bundle'),
    { id: 'host_bundle', state: 'pass', code: null },
  )
})

test('CRAGGemini install/update actions require cloud download authorization while local recovery stays open', async () => {
  const seen = []
  let brokerCalls = 0
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (req) => req.body,
    getDownloadBroker: async () => {
      brokerCalls++
      throw Object.assign(new Error('gemini_purchase_required'), {
        code: 'gemini_purchase_required',
        status: 403,
      })
    },
    callMaintenance: async (op, body) => {
      seen.push([op, body])
      return base
    },
  })
  for (const action of ['install', 'repair', 'update_cli', 'update_native']) {
    const denied = await handler({ method: 'POST', body: { action } }, response, root + '/jobs')
    assert.equal(denied.status, 403)
    assert.equal(denied.body.error.code, 'gemini_purchase_required')
  }
  assert.equal(brokerCalls, 4)
  assert.equal(seen.length, 0)
  for (const action of ['diagnose', 'recover', 'rollback']) {
    const allowed = await handler({ method: 'POST', body: { action } }, response, root + '/jobs')
    assert.equal(allowed.status, 200)
  }
  assert.equal(seen.length, 3)
  const switchAgy = { action: 'update_cli', cli_version: '1.5.27' }
  const allowed = await handler({ method: 'POST', body: switchAgy }, response, root + '/jobs')
  assert.equal(allowed.status, 200)
  assert.deepEqual(seen.at(-1), ['jobs', switchAgy])
  assert.equal(brokerCalls, 4)
})

test('cli_version only accepts a numeric dotted version on update_cli without release_id', async (t) => {
  const calls = []
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (req) => req.body,
    getDownloadBroker: async () => calls.push('broker'),
    callMaintenance: async () => {
      calls.push('daemon')
      return base
    },
  })
  const valid = { action: 'update_cli', cli_version: '1.5.27' }
  const invalid = [
    ['with release_id', { ...valid, release_id: 'valid-release' }],
    ['with another action', { ...valid, action: 'repair' }],
    ['as a non-string', { ...valid, cli_version: ['1.5.27'] }],
    ['with the wrong format', { ...valid, cli_version: '1.5.2727' }],
  ]
  for (const [reason, body] of invalid) {
    await t.test(`rejects cli_version ${reason}`, async () => {
      const result = await handler({ method: 'POST', body }, response, root + '/jobs')
      assert.equal(result.status, 400)
      assert.equal(result.body.error.code, 'gemini_maintenance_invalid_request')
    })
  }
  assert.deepEqual(calls, [])
})

test('a well-formed but unsupported cli_version preserves the daemon 400 and prefixed error', async () => {
  const body = { action: 'update_cli', cli_version: '1.5.29' }
  const handler = createGeminiMaintenanceHandler({
    json,
    readBody: async (_req, limit) => {
      assert.equal(limit, 2048)
      return body
    },
    callMaintenance: async (operation, request) => {
      assert.equal(operation, 'jobs')
      assert.deepEqual(request, body)
      throw Object.assign(new Error('invalid_cli_version'), {
        status: 400,
        code: 'gemini_maintenance_invalid_cli_version',
      })
    },
  })
  const result = await handler({ method: 'POST' }, response, root + '/jobs')
  assert.equal(result.status, 400)
  assert.equal(result.body.error.code, 'gemini_maintenance_invalid_cli_version')
})

test('validateArtifactGrantResponse enforces Ed25519 signature, product, TTL, and broker origin', () => {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519')
  const now = Math.floor(Date.now() / 1000)
  const hostId = 'a'.repeat(64)
  const signGrant = (claims, key = privateKey, brokerUrl = 'https://dl.vm2api.org') => {
    const raw = Buffer.from(JSON.stringify(claims))
    const sig = crypto.sign(null, Buffer.concat([Buffer.from('CRAGD1\0'), raw]), key)
    return {
      grant: `CRAGD1.${raw.toString('base64url')}.${sig.toString('base64url')}`,
      broker_url: brokerUrl,
      product: claims.product,
      arch: claims.arch,
      jti: claims.jti,
      issued_at: claims.iat,
      expires_at: claims.exp,
    }
  }
  const validClaims = {
    v: 1,
    product: 'craggemini',
    arch: 'linux-amd64',
    host_id: hostId,
    jti: 'grant_12345678',
    iat: now - 5,
    exp: now + 300,
    channels: ['stable'],
  }
  const verified = validateArtifactGrantResponse(signGrant(validClaims), {
    product: 'craggemini',
    hostId,
    publicKey,
    nowSec: now,
  })
  assert.equal(verified.claims.jti, 'grant_12345678')

  // Wrong signing key fails closed
  const wrongKey = crypto.generateKeyPairSync('ed25519').privateKey
  assert.throws(
    () =>
      validateArtifactGrantResponse(signGrant(validClaims, wrongKey), {
        product: 'craggemini',
        hostId,
        publicKey,
        nowSec: now,
      }),
    { code: 'artifact_grant_invalid' },
  )

  // Expired grant fails closed
  assert.throws(
    () =>
      validateArtifactGrantResponse(signGrant({ ...validClaims, iat: now - 400, exp: now - 1 }), {
        product: 'craggemini',
        hostId,
        publicKey,
        nowSec: now,
      }),
    { code: 'artifact_grant_invalid' },
  )

  // Untrusted broker origin fails closed
  assert.throws(
    () =>
      validateArtifactGrantResponse(signGrant(validClaims, privateKey, 'https://evil.example'), {
        product: 'craggemini',
        hostId,
        publicKey,
        nowSec: now,
      }),
    { code: 'artifact_grant_invalid' },
  )
})

test('artifact download routes gate CF catalog and signed link generation on admin role and active subscription', async () => {
  for (const role of ['user', 'super', 'admin']) {
    assert.equal(authorizePanelRoute('GET', '/api/panel/artifacts', role).ok, role === 'admin')
    assert.equal(authorizePanelRoute('GET', '/api/panel/artifacts/catalog', role).ok, role === 'admin')
    assert.equal(authorizePanelRoute('POST', '/api/panel/artifacts/link', role).ok, role === 'admin')
    assert.equal(authorizePanelRoute('POST', '/api/panel/artifacts/links', role).ok, role === 'admin')
  }

  let purchased = false
  const expiresAt = new Date(Date.now() + 300_000).toISOString()
  const handler = createArtifactDownloadHandler({
    projectRoot: '/tmp/unused',
    publicBaseUrl: 'http://127.0.0.1:8787',
    json,
    readBody: async (req) => req.body,
    getBroker: async () => {
      if (!purchased) {
        throw Object.assign(new Error('gemini_purchase_required'), {
          code: 'gemini_purchase_required',
          status: 403,
        })
      }
      return {
        brokerUrl: 'https://dl.vm2api.org',
        token: 'CRAGD1.ok.sig',
        expiresAt: Math.floor(Date.now() / 1000) + 300,
      }
    },
    listReleases: async () => {
      if (!purchased) {
        throw Object.assign(new Error('gemini_purchase_required'), {
          code: 'gemini_purchase_required',
          status: 403,
        })
      }
      return {
        product: 'craggemini',
        arch: 'linux-amd64',
        broker_url: 'https://dl.vm2api.org',
        releases: [
          {
            tag: 'payload-2026.12.04-gemini-0.6.14',
            version: '0.6.14',
            channel: 'stable',
            assets: { craggemini: { size: 1043088, sha256: '0'.repeat(64) } },
          },
          {
            tag: 'payload-2026.12.04-gemini-0.6.12',
            version: '0.6.12',
            channel: 'stable',
            assets: { craggemini: { size: 1043088, sha256: '1'.repeat(64) } },
          },
        ],
      }
    },
    createLink: async (_root, { tag, asset }) => {
      if (!purchased) {
        throw Object.assign(new Error('gemini_purchase_required'), {
          code: 'gemini_purchase_required',
          status: 403,
        })
      }
      return {
        tag,
        asset,
        url: `https://dl.vm2api.org/v1/signed/abc123.${'a'.repeat(64)}`,
        expires_at: expiresAt,
        size: 1043088,
        sha256: '0'.repeat(64),
      }
    },
    createBundleLinks: async (_root, { tag }) => ({
      product: 'craggemini',
      arch: 'linux-amd64',
      tag,
      expires_at: expiresAt,
      files: [
        'craggemini',
        'craggemini.payload.enc',
        'libagy_bridge.so',
        'crag-license-public.pem',
        'manifest.json',
      ].map((asset) => ({
        tag,
        asset,
        url: `https://dl.vm2api.org/v1/signed/abc123.${'b'.repeat(64)}`,
        expires_at: expiresAt,
        size: 1024,
        sha256: '0'.repeat(64),
      })),
    }),
  })

  const reqHeaders = { origin: 'http://127.0.0.1:8787', host: '127.0.0.1:8787' }
  const unpurchasedAccess = await handler(
    { method: 'GET', url: '/api/panel/artifacts' },
    response,
    '/api/panel/artifacts',
  )
  assert.equal(unpurchasedAccess.status, 200)
  assert.equal(unpurchasedAccess.body.data.products.craggemini.download_available, false)
  assert.equal(unpurchasedAccess.body.data.products.craggemini.code, 'gemini_purchase_required')

  const unpurchasedCatalog = await handler(
    { method: 'GET', url: '/api/panel/artifacts/catalog?product=craggemini' },
    response,
    '/api/panel/artifacts/catalog',
  )
  assert.equal(unpurchasedCatalog.status, 403)
  assert.equal(unpurchasedCatalog.body.error.code, 'gemini_purchase_required')

  const unpurchasedLink = await handler(
    {
      method: 'POST',
      headers: reqHeaders,
      body: { product: 'craggemini', tag: 'payload-2026.12.04-gemini-0.6.14', asset: 'craggemini' },
    },
    response,
    '/api/panel/artifacts/link',
  )
  assert.equal(unpurchasedLink.status, 403)

  // Activate purchase -> catalog & CF link generation unlock immediately
  purchased = true
  const purchasedAccess = await handler(
    { method: 'GET', url: '/api/panel/artifacts' },
    response,
    '/api/panel/artifacts',
  )
  assert.equal(purchasedAccess.body.data.products.craggemini.download_available, true)

  const purchasedCatalog = await handler(
    { method: 'GET', url: '/api/panel/artifacts/catalog?product=craggemini' },
    response,
    '/api/panel/artifacts/catalog',
  )
  assert.equal(purchasedCatalog.status, 200)
  assert.deepEqual(
    purchasedCatalog.body.data.releases.map((r) => r.version),
    ['0.6.14', '0.6.12'],
  )

  const single = await handler(
    {
      method: 'POST',
      headers: reqHeaders,
      body: { product: 'craggemini', tag: 'payload-2026.12.04-gemini-0.6.14', asset: 'manifest.json' },
    },
    response,
    '/api/panel/artifacts/link',
  )
  assert.equal(single.status, 200)
  assert.match(single.body.data.url, /^https:\/\/dl\.vm2api\.org\/v1\/signed\//)

  const bundle = await handler(
    {
      method: 'POST',
      headers: reqHeaders,
      body: { product: 'craggemini', tag: 'payload-2026.12.04-gemini-0.6.14' },
    },
    response,
    '/api/panel/artifacts/links',
  )
  assert.equal(bundle.status, 200)
  assert.equal(bundle.body.data.files.length, 5)
})

test('legacy redeemed hosts with old/damaged payload dir or placeholder credential still obtain CF artifact grants', async (t) => {
  const dir = await mkdtemp(path.join(os.tmpdir(), 'vm2api-legacy-grant-'))
  t.after(() => rm(dir, { recursive: true, force: true }))

  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519')
  const pubPem = publicKey.export({ type: 'spki', format: 'pem' }).toString()
  const pubRaw = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url')
  const issuerId = crypto.createHash('sha256').update(pubRaw).digest('hex')
  const pemSha = crypto.createHash('sha256').update(pubPem).digest('hex')
  const payloadKeyId = 'd'.repeat(64)

  // Seed deploy/payload.json with pinned issuer key AND an existing legacy 0.3.0 payload dir (no crag-license-public.pem).
  fs.mkdirSync(path.join(dir, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(dir, 'deploy', 'payload.json'),
    JSON.stringify({
      geminiPublicKeyPin: {
        'crag-license-public.pem': { sha256: pemSha },
        issuer_public_key_id: issuerId,
        issuer_public_key_pem: pubPem,
        payload_key_id: payloadKeyId,
      },
    }),
  )
  fs.mkdirSync(path.join(dir, 'share', 'gemini', 'current'), { recursive: true })
  fs.writeFileSync(
    path.join(dir, 'share', 'gemini', 'current', 'manifest.json'),
    JSON.stringify({ schema: 1, version: '0.3.0', platform: 'linux-amd64', files: [] }),
  )

  const signToken = (prefix, domain, claims) => {
    const raw = Buffer.from(JSON.stringify(claims))
    const sig = crypto.sign(null, Buffer.concat([Buffer.from(domain), raw]), privateKey)
    return `${prefix}.${raw.toString('base64url')}.${sig.toString('base64url')}`
  }

  const hostId = 'b'.repeat(64)
  const legacyCred = Buffer.alloc(32, 0x33).toString('base64url')
  const now = Math.floor(Date.now() / 1000)
  const entitlement = signToken('CRAGH2', 'CRAGH2\0', {
    version: 2,
    product: 'craggemini',
    host_id: hostId,
    revision: 1,
    issued_at: now - 60,
    expires_at: now + 86400,
    slot_limit: 10,
    roster: [],
  })

  // Case 1: Legacy redeemed host with old 0.3.0 payload dir + corrupted local entitlement.code + valid credential
  const dataDir1 = path.join(dir, 'data-legacy')
  fs.mkdirSync(path.join(dataDir1, 'crag-gemini-subscription', 'public'), { recursive: true })
  fs.mkdirSync(path.join(dataDir1, 'crag-gemini-subscription', 'private'), { recursive: true })
  fs.writeFileSync(path.join(dataDir1, 'crag-gemini-subscription', 'public', 'host_id'), `${hostId}\n`)
  fs.writeFileSync(path.join(dataDir1, 'crag-gemini-subscription', 'public', 'entitlement.code'), 'CRAGH2.corrupt\n')
  fs.writeFileSync(path.join(dataDir1, 'crag-gemini-subscription', 'private', 'credential'), `${legacyCred}\n`, {
    mode: 0o600,
  })

  const makeGrantPayload = (forHostId) => {
    const claims = {
      v: 1,
      product: 'craggemini',
      arch: 'linux-amd64',
      host_id: forHostId,
      jti: 'legacy-jti-1',
      iat: now,
      exp: now + 300,
      channels: ['stable'],
    }
    return {
      ok: true,
      data: {
        grant: signToken('CRAGD1', 'CRAGD1\0', claims),
        broker_url: 'https://dl.vm2api.org',
        product: 'craggemini',
        arch: 'linux-amd64',
        jti: claims.jti,
        issued_at: claims.iat,
        expires_at: claims.exp,
      },
    }
  }

  const subLegacy = createGeminiCragSubscription({
    projectRoot: dir,
    dataDir: dataDir1,
    origin: 'http://127.0.0.1:19991',
    fetchImpl: async (url, init) => {
      assert.equal(url, 'http://127.0.0.1:19991/v1/host-subscriptions/artifact-grant')
      assert.equal(init.headers.authorization, `Bearer ${legacyCred}`)
      return new Response(JSON.stringify(makeGrantPayload(hostId)), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    },
  })
  const grant1 = await subLegacy.requestArtifactGrant({ arch: 'linux-amd64' })
  assert.equal(grant1.product, 'craggemini')
  assert.equal(grant1.claims.host_id, hostId)

  // Case 2: Direct-credit placeholder host that already has a stale local credential and no entitlement.code
  const dataDir2 = path.join(dir, 'data-placeholder')
  fs.mkdirSync(path.join(dataDir2, 'crag-gemini-subscription', 'public'), { recursive: true })
  fs.mkdirSync(path.join(dataDir2, 'crag-gemini-subscription', 'private'), { recursive: true })
  fs.writeFileSync(path.join(dataDir2, 'crag-gemini-subscription', 'public', 'host_id'), `${hostId}\n`)
  fs.writeFileSync(path.join(dataDir2, 'crag-gemini-subscription', 'private', 'credential'), `${legacyCred}\n`, {
    mode: 0o600,
  })

  let recoveredCred = null
  const calls = []
  const subPlaceholder = createGeminiCragSubscription({
    projectRoot: dir,
    dataDir: dataDir2,
    origin: 'http://127.0.0.1:19992',
    fetchImpl: async (url, init) => {
      const action = url.split('/').pop()
      const auth = init.headers.authorization || null
      calls.push({ action, hasAuth: Boolean(auth) })
      if (action === 'artifact-grant') {
        if (!recoveredCred || auth !== `Bearer ${recoveredCred}`) {
          return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
            status: 403,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response(JSON.stringify(makeGrantPayload(hostId)), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      if (action === 'status') {
        if (auth) {
          return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
            status: 403,
            headers: { 'content-type': 'application/json' },
          })
        }
        return new Response(JSON.stringify({ ok: true, data: { entitlement } }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      if (action === 'recover') {
        recoveredCred = auth?.replace(/^Bearer\s+/, '') || null
        return new Response(JSON.stringify({ ok: true, data: { entitlement } }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        })
      }
      throw new Error(`unexpected call: ${action}`)
    },
  })
  const grant2 = await subPlaceholder.requestArtifactGrant({ arch: 'linux-amd64' })
  assert.equal(grant2.claims.host_id, hostId)
  assert.deepEqual(calls, [
    { action: 'artifact-grant', hasAuth: true },
    { action: 'status', hasAuth: false },
    { action: 'recover', hasAuth: true },
    { action: 'artifact-grant', hasAuth: true },
  ])
})
