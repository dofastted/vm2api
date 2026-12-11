import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test, { after } from 'node:test'
import { WebSocket } from 'ws'
import { callGeminiHost, createGeminiPanelHandler, createGeminiTerminal } from '../../src/lib/gemini/routes.mjs'

import { Readable } from 'node:stream'
import { createGeminiMockPanelHandler, GeminiMockStore, pickAutoGeminiProxyId } from '../../src/lib/afo/gemini-mock.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
const testComputersDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-routes-panel-'))
after(() => fs.rmSync(testComputersDir, { recursive: true, force: true }))

const root = '/api/panel/gemini'
const baseEnv = {
  id: 'gemini-route-fix',
  proxy_id: 'px-platform',
  name: 'Route Fix Env',
  auth_state: 'authorized',
  auth_method: 'oauth',
}

function makePanel({ proxies = [], callHost, owners = new Map(), testChatLoopback = null }) {
  const response = { setHeader() {} }
  const proxyPool = () => ({
    snapshot: ({ ownerUserId = null } = {}) => ({
      proxies: proxies.filter((p) => {
        const pOwner = p.owner_user_id || null
        return ownerUserId ? pOwner === ownerUserId : !pOwner
      }),
    }),
    getProxyByIdWithAuth: (id) => {
      const hit = proxies.find((p) => p.id === id)
      return hit ? { ...hit, url: hit.url } : null
    },
  })
  const geminiOwnersRepo = {
    getOwner: (id) => owners.get(id) ?? null,
    setOwner: (id, owner) => owners.set(id, owner),
    remove: (id) => owners.delete(id),
  }
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    computersDir: testComputersDir,
    proxyPool,
    geminiOwnersRepo,
    callHost,
    testChatLoopback,
  })
  return (method, pathname, body) => panel({ method, pathname, body }, response, pathname)
}

test('POST /environments forwards Format 1 & Format 2 metadata (oauth_client_key, is_gcp_tos, project_id) and multi-account index', async () => {
  const calls = []
  const run = makePanel({
    proxies: [
      {
        id: 'px-platform',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'http://user:pass@proxy.example.com:8080',
        domain_forward: true,
        dns_disable_svcb_https: true,
      },
    ],
    callHost: (operation, payload) => {
      calls.push({ operation, payload })
      return { ...baseEnv, proxy_id: payload.proxy_id, name: payload.name }
    },
  })

  // Format 1: bare array `[{ email, refresh_token }]`
  const r1 = await run('POST', `${root}/environments`, {
    name: 'fmt1',
    proxy_id: 'px-platform',
    oauth_account: [{ email: 'u1@gmail.com', refresh_token: '1//06M_Format1Token_abc' }],
  })
  assert.equal(r1.status, 200)
  assert.deepEqual(calls.at(-1).payload.oauth_account, {
    refresh_token: '1//06M_Format1Token_abc',
    principal_email: 'u1@gmail.com',
  })
  assert.equal(calls.at(-1).payload.proxy_url, 'http://user:pass@proxy.example.com:8080')
  assert.deepEqual(calls.at(-1).payload.egress_options, {
    domain_forward: true,
    dns_empty_types: [64, 65],
  })

  // Format 2: `{ schema_version: 2, accounts: [{ email, refresh_token, oauth_client_key, is_gcp_tos, project_id }] }`
  const r2 = await run('POST', `${root}/environments`, {
    name: 'fmt2',
    proxy_id: 'px-platform',
    oauth_account: {
      schema_version: 2,
      accounts: [
        {
          email: 'u2@gmail.com',
          refresh_token: '1//06Q_Format2Token_xyz',
          oauth_client_key: 'antigravity_enterprise',
          is_gcp_tos: false,
          project_id: 'aicode-consumers',
        },
        {
          email: 'u3@gmail.com',
          refresh_token: '1//06R_SecondAccount_999',
          oauth_client_key: 'consumer',
          is_gcp_tos: true,
          project_id: 'proj-second',
        },
      ],
    },
  })
  assert.equal(r2.status, 200)
  assert.deepEqual(calls.at(-1).payload.oauth_account, {
    refresh_token: '1//06Q_Format2Token_xyz',
    oauth_client_key: 'antigravity_enterprise',
    is_gcp_tos: false,
    principal_email: 'u2@gmail.com',
    project_id: 'aicode-consumers',
  })

  // Multi-account explicit `oauth_account_index: 1`
  const r3 = await run('POST', `${root}/environments`, {
    name: 'fmt2-second',
    proxy_id: 'px-platform',
    oauth_account_index: 1,
    oauth_account: {
      schema_version: 2,
      accounts: [
        { email: 'u2@gmail.com', refresh_token: '1//06Q_Format2Token_xyz' },
        {
          email: 'u3@gmail.com',
          refresh_token: '1//06R_SecondAccount_999',
          oauth_client_key: 'consumer',
          is_gcp_tos: true,
          project_id: 'proj-second',
        },
      ],
    },
  })
  assert.equal(r3.status, 200)
  assert.deepEqual(calls.at(-1).payload.oauth_account, {
    refresh_token: '1//06R_SecondAccount_999',
    oauth_client_key: 'consumer',
    is_gcp_tos: true,
    principal_email: 'u3@gmail.com',
    project_id: 'proj-second',
  })
})

test('PUT /environments/:id/proxy forwards egress_options and enforces tenant proxy ownership consistently', async () => {
  const calls = []
  const owners = new Map([['gemini-tenant-env', 'user-42']])
  const run = makePanel({
    owners,
    proxies: [
      {
        id: 'px-platform',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'socks5://198.51.100.10:1080',
      },
      {
        id: 'px-tenant-http',
        enabled: true,
        status: 'ok',
        owner_user_id: 'user-42',
        url: 'http://tenant:secret@us.proxy.example.com:8080',
        domain_forward: true,
        dns_disable_svcb_https: true,
      },
      {
        id: 'px-other-tenant',
        enabled: true,
        status: 'ok',
        owner_user_id: 'user-99',
        url: 'socks5://198.51.100.99:1080',
      },
    ],
    callHost: (operation, payload) => {
      calls.push({ operation, payload })
      if (operation === 'get') {
        return { ...baseEnv, id: payload.id, proxy_id: 'px-platform' }
      }
      return { ...baseEnv, id: payload.id, proxy_id: payload.proxy_id }
    },
  })

  // Tenant-owned env can bind its own HTTP + domain proxy and forwards egress_options
  const okRebind = await run('PUT', `${root}/environments/gemini-tenant-env/proxy`, {
    proxy_id: 'px-tenant-http',
  })
  assert.equal(okRebind.status, 200)
  const bindCall = calls.find((c) => c.operation === 'proxy-bind')
  assert.ok(bindCall)
  assert.deepEqual(bindCall.payload, {
    id: 'gemini-tenant-env',
    previous_proxy_id: 'px-platform',
    proxy_id: 'px-tenant-http',
    proxy_url: 'http://tenant:secret@us.proxy.example.com:8080',
    egress_options: {
      domain_forward: true,
      dns_empty_types: [64, 65],
    },
  })

  // Tenant-owned env cannot bind another tenant's proxy
  const otherTenant = await run('PUT', `${root}/environments/gemini-tenant-env/proxy`, {
    proxy_id: 'px-other-tenant',
  })
  assert.equal(otherTenant.status, 409)
  assert.equal(otherTenant.body.error.code, 'gemini_proxy_unavailable')

  // Platform env cannot bind a tenant's proxy
  const platformUsingTenant = await run('PUT', `${root}/environments/gemini-route-fix/proxy`, {
    proxy_id: 'px-tenant-http',
  })
  assert.equal(platformUsingTenant.status, 409)
  assert.equal(platformUsingTenant.body.error.code, 'gemini_proxy_unavailable')
})

test('POST /environments/:id/models returns call_models/models and preserves structured 401/403/409/429 errors from control.sock', async () => {
  // 1. Direct callHost mock returning call_models
  const runModels = makePanel({
    proxies: [
      {
        id: 'px-platform',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'socks5://198.51.100.10:1080',
      },
    ],
    callHost: (operation) => {
      if (operation === 'get') return baseEnv
      return {
        ...baseEnv,
        call_models: ['gemini-4-neon', 'gemini-3.8-flash', 'gemini-2.5-pro', 'tab_flash_lite_preview'],
      }
    },
  })
  const okModels = await runModels('POST', `${root}/environments/${baseEnv.id}/models`)
  assert.equal(okModels.status, 200)
  assert.deepEqual(okModels.body.data.models, ['gemini-4-neon', 'gemini-3.8-flash'])
  assert.deepEqual(okModels.body.data.call_models, ['gemini-4-neon', 'gemini-3.8-flash'])
  assert.equal(okModels.body.data.models_discovered, true)

  // 2. Real UDS socket test (on Linux x64) verifying hostRequest status/code propagation
  if (process.platform === 'linux' && process.arch === 'x64') {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-gemini-sock-'))
    const sockPath = path.join(tmpDir, 'control.sock')
    let nextModelsError = { status: 403, body: { code: 'gemini_location_unsupported' } }
    const server = http.createServer((req, res) => {
      req.resume()
      req.on('end', () => {
        if (req.url === '/get') {
          res.writeHead(200, { 'Content-Type': 'application/json' })
          res.end(JSON.stringify(baseEnv))
          return
        }
        res.writeHead(nextModelsError.status, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify(nextModelsError.body))
      })
    })
    await new Promise((resolve) => server.listen(sockPath, resolve))
    const prevSock = process.env.KIN_GEMINI_HOST_SOCKET
    process.env.KIN_GEMINI_HOST_SOCKET = sockPath
    try {
      const runViaSocket = makePanel({
        proxies: [
          {
            id: 'px-platform',
            enabled: true,
            status: 'ok',
            owner_user_id: null,
            url: 'socks5://198.51.100.10:1080',
          },
        ],
        callHost: callGeminiHost,
      })

      // 401 without code -> mapped to gemini_oauth_required (409), NOT 502/503
      nextModelsError = { status: 401, body: {} }
      const r401 = await runViaSocket('POST', `${root}/environments/${baseEnv.id}/models`)
      assert.equal(r401.status, 409)
      assert.equal(r401.body.error.code, 'gemini_oauth_required')

      // 403 known code -> preserved as 403
      nextModelsError = { status: 403, body: { code: 'gemini_location_unsupported' } }
      const r403 = await runViaSocket('POST', `${root}/environments/${baseEnv.id}/models`)
      assert.equal(r403.status, 403)
      assert.equal(r403.body.error.code, 'gemini_location_unsupported')

      // 403 without code -> mapped to gemini_account_ineligible (403) instead of 502/503
      nextModelsError = { status: 403, body: {} }
      const r403Bare = await runViaSocket('POST', `${root}/environments/${baseEnv.id}/models`)
      assert.equal(r403Bare.status, 403)
      assert.equal(r403Bare.body.error.code, 'gemini_account_ineligible')

      // 409 known code -> preserved as 409
      nextModelsError = { status: 409, body: { code: 'gemini_oauth_required' } }
      const r409 = await runViaSocket('POST', `${root}/environments/${baseEnv.id}/models`)
      assert.equal(r409.status, 409)
      assert.equal(r409.body.error.code, 'gemini_oauth_required')

      // 429 known code -> preserved as 429
      nextModelsError = { status: 429, body: { code: 'gemini_quota_exhausted' } }
      const r429 = await runViaSocket('POST', `${root}/environments/${baseEnv.id}/models`)
      assert.equal(r429.status, 429)
      assert.equal(r429.body.error.code, 'gemini_quota_exhausted')
    } finally {
      if (prevSock === undefined) delete process.env.KIN_GEMINI_HOST_SOCKET
      else process.env.KIN_GEMINI_HOST_SOCKET = prevSock
      await new Promise((resolve) => server.close(resolve))
      fs.rmSync(tmpDir, { recursive: true, force: true })
    }
  }
})

test('panel test-chat status and environment view surface actual sanitized upstream 403 details and appeal link', async () => {
  const proxyUrl = 'http://user:pass@proxy.example.com:8080'
  const { createHash } = await import('node:crypto')
  const proxySha = createHash('sha256').update(proxyUrl).digest('hex')
  const run = makePanel({
    proxies: [
      {
        id: 'px-platform',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: proxyUrl,
      },
    ],
    testChatLoopback: {
      baseUrl: 'http://127.0.0.1:8787',
      apiKey: 'test-master-key',
      fetchImpl: async () =>
        new Response(
          JSON.stringify({
            error: {
              code: 403,
              status: 'PERMISSION_DENIED',
              message:
                'This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product. Bearer secret-tok-123',
              details: [
                {
                  '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
                  reason: 'gemini_account_ineligible',
                  metadata: {
                    upstream_reason: 'TOS_VIOLATION',
                    validation_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
                  },
                },
              ],
            },
          }),
          { status: 403, headers: { 'content-type': 'application/json' } },
        ),
    },
    callHost: async (operation) => {
      if (operation === 'get') {
        return {
          ...baseEnv,
          models_discovered: true,
          models: ['gemini-4-neon'],
        }
      }
      if (operation === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              ...baseEnv,
              account: {
                state: 'ok',
                checked_at: '2026-11-30T09:01:42Z',
                email: 'ylx184685@gmail.com',
                project_id: 'aicode-consumers',
                region: null,
                plan: 'Google AI Pro',
                plan_id: 'g1-pro-tier',
                expires_at: null,
                eligibility: 'ineligible',
                upstream_reason: 'TOS_VIOLATION',
                error_code: 'gemini_account_ineligible',
                error_message: 'This service has been disabled in this account for violation of Terms of Service.',
                appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
                quotas: [],
                credits: [],
              },
              last_inference_proxy_sha256: proxySha,
              last_inference: {
                state: 'failed',
                model: 'gemini-4-hydrogen-high',
                started_at: '2026-11-30T09:01:42Z',
                finished_at: '2026-11-30T09:01:43Z',
                error_code: 'gemini_account_ineligible',
                error_detail: 'This service has been disabled in this account for violation of Terms of Service.',
                upstream_reason: 'TOS_VIOLATION',
                appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
              },
            },
          ],
        }
      }
      throw new Error(`unexpected direct host op: ${operation}`)
    },
  })

  const startRes = await run('POST', `${root}/environments/${baseEnv.id}/test-chat`, {
    model: 'gemini-4-neon',
    prompt: 'hello',
  })
  assert.equal(startRes.status, 200)
  const rid = startRes.body.data.run_id
  let statusRes = null
  for (let i = 0; i < 40; i++) {
    statusRes = await run('GET', `${root}/environments/${baseEnv.id}/test-chat/${rid}`)
    if (statusRes.body?.data?.state !== 'running') break
    await new Promise((r) => setTimeout(r, 10))
  }
  assert.equal(statusRes.status, 200)
  const snap = statusRes.body.data
  assert.equal(snap.state, 'failed')
  assert.equal(snap.error.code, 'gemini_account_ineligible')
  assert.equal(snap.error.upstream_reason, 'TOS_VIOLATION')
  assert.match(snap.error.message, /违反服务条款/)
  assert.match(snap.error.detail, /violation of Terms of Service/)
  assert.doesNotMatch(snap.error.detail, /secret-tok-123/)
  assert.equal(snap.error.appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
  assert.equal(snap.error.validation_url, undefined)

  const listRes = await run('GET', root)
  assert.equal(listRes.status, 200)
  const env = listRes.body.data.environments[0]
  assert.equal(env.account.plan_id, 'g1-pro-tier')
  assert.equal(env.account.upstream_reason, 'TOS_VIOLATION')
  assert.equal(env.account.appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
  assert.equal(env.account.validation_url, undefined)
  assert.equal(env.last_inference.upstream_reason, 'TOS_VIOLATION')
  assert.match(env.last_inference.error_detail, /violation of Terms of Service/)
  assert.equal(env.last_inference.appeal_url, 'https://forms.gle/hGzM9MEUv2azZsrb9')
})

test('Gemini config telemetry toggle, per-account tri-state override, Strategy 2A proxy rotation, and fingerprint reset', async () => {
  const tmpComputers = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-routes-identity-'))
  try {
    const settingsData = new Map()
    const settingsRepo = {
      get: (k, fb) => (settingsData.has(k) ? settingsData.get(k) : fb),
      set: (k, v) => settingsData.set(k, v),
    }
    const { createGeminiSlotPrefs } = await import('../../src/lib/gemini/slot-prefs.mjs')
    const { createUnifiedComputerIdentity, syncUnifiedIdentityNetwork, readComputerProfile } = await import(
      '../../src/lib/identity/unified-identity.mjs'
    )
    const slotPrefs = createGeminiSlotPrefs({ settingsRepo })

    // Use real native bin/kin-computer if present on host, otherwise deterministic stub
    const nativeBin = '/mnt/x/vm2api/bin/kin-computer'
    const prevBin = process.env.KIN_COMPUTER_BIN
    const hasNative = fs.existsSync(nativeBin)
    if (hasNative) process.env.KIN_COMPUTER_BIN = nativeBin
    try {
      const detectGeoCalls = []
      const proxies = [
        {
          id: 'px-us-ny',
          enabled: true,
          status: 'ok',
          owner_user_id: null,
          url: 'socks5h://198.51.100.10:1080',
          // geo intentionally absent initially so auto detectGeo triggers
        },
        {
          id: 'px-us-la',
          enabled: true,
          status: 'ok',
          owner_user_id: null,
          url: 'socks5h://198.51.100.20:1080',
          geo: {
            ip: '198.51.100.20',
            country: 'United States',
            country_code: 'US',
            region: 'California',
            city: 'Los Angeles',
            timezone: 'America/Los_Angeles',
          },
        },
      ]

      const hostStore = new Map()
      const hostCalls = []
      const stubIdentityFactory = hasNative
        ? null
        : {
            createUnifiedComputerIdentity: ({
              envId,
              boundIp,
              requestIp,
              proxyGeo,
              fingerprintRev = 1,
              telemetryEnabled = true,
              telemetryMode = 'inherit',
              account = {},
            }) => {
              const hex = `${fingerprintRev}`.padStart(2, '0')
              const profile = {
                schema_version: 1,
                platform: 'windows',
                env_id: envId,
                seed_id: `${envId}:${boundIp || 'noip'}:v${fingerprintRev}`,
                fingerprint_rev: fingerprintRev,
                egress: {
                  bound_ip: boundIp || null,
                  request_ip_address: requestIp || boundIp || null,
                  use_client_ip_as_quota_user: true,
                  block_in_embargoed_countries: false,
                  geo: {
                    country: proxyGeo?.country || 'United States',
                    iso3166: proxyGeo?.country_code || 'US',
                    region: proxyGeo?.region || 'New York',
                    city: proxyGeo?.city || 'New York',
                    timezone: proxyGeo?.timezone || 'America/New_York',
                    locale: 'en-US',
                    source: proxyGeo ? 'proxy_geo' : 'fallback_random',
                  },
                },
                device: {
                  hostname: `DESKTOP-WIN${hex}A`,
                  mac_address: `00:1a:2b:3c:4d:${hex}`,
                  machine_id: `${hex.repeat(16)}`,
                  hardware_uuid: `11111111-1111-4111-8111-1111111111${hex}`,
                  hardware_identifier: `22222222-2222-4222-8222-2222222222${hex}`,
                  device_fingerprint: `${hex.repeat(32)}`,
                  installation_id: `33333333-3333-4333-8333-3333333333${hex}`,
                  clearcut_device_id: `33333333-3333-4333-8333-3333333333${hex}`,
                  source_profile: 'dell-optiplex-win11',
                },
                account: {
                  principal_email: account.principal_email || null,
                  oauth_client_id: account.oauth_client_id || null,
                  tos_accepted: account.tos_accepted ?? null,
                  is_gcp_tos: account.is_gcp_tos ?? null,
                  has_firebase_id_token: Boolean(account.has_firebase_id_token),
                },
                telemetry: {
                  enabled: Boolean(telemetryEnabled),
                  mode: telemetryMode,
                  clearcut_per_device_sampling: true,
                },
              }
              return {
                profile,
                computerDir: path.join(tmpComputers, envId),
                systemFiles: {
                  hostname: profile.device.hostname,
                  machine_id: profile.device.machine_id,
                  timezone: profile.egress.geo.timezone,
                  locale: 'en_US.UTF-8',
                  dmi: { sys_vendor: 'Dell Inc.' },
                  hardware: { en0_mac: profile.device.mac_address },
                },
              }
            },
            syncUnifiedIdentityNetwork,
            readComputerProfile,
          }

      const response = { setHeader() {} }
      const panel = createGeminiPanelHandler({
        json: (_res, status, body) => ({ status, body }),
        readBody: async (req) => req.body,
        geminiSlotPrefs: slotPrefs,
        computersDir: tmpComputers,
        ...(stubIdentityFactory ? { identityFactory: stubIdentityFactory } : {}),
        proxyPool: () => ({
          snapshot: () => ({ proxies }),
          getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
          detectGeo: async (id) => {
            detectGeoCalls.push(id)
            if (id === 'px-us-ny') {
              const geo = {
                ip: '198.51.100.10',
                country: 'United States',
                country_code: 'US',
                region: 'New York',
                city: 'New York',
                timezone: 'America/New_York',
              }
              proxies[0].geo = geo
              return { ok: true, geo }
            }
            return { ok: false }
          },
        }),
        callHost: (operation, payload) => {
          hostCalls.push({ operation, payload })
          if (operation === 'create') {
            const id = payload.id || `gemini-${'a'.repeat(24)}`
            const env = {
              id,
              name: payload.name,
              proxy_id: payload.proxy_id,
              auth_state: 'authorized',
              auth_method: 'oauth',
              computer_profile: payload.computer_profile,
              telemetry_enabled: payload.telemetry_enabled ?? true,
              account: {
                state: 'ok',
                email: 'acct@example.test',
                principal_email: 'acct@example.test',
                oauth_client_id: '12345.apps.googleusercontent.com',
                tos_accepted: true,
                is_gcp_tos: false,
                has_firebase_id_token: Boolean(payload.oauth_account?.firebase_id_token),
              },
            }
            hostStore.set(id, env)
            return env
          }
          if (operation === 'list') {
            return { payload_state: 'installed', environments: [...hostStore.values()] }
          }
          if (operation === 'get') {
            return hostStore.get(payload.id)
          }
          if (operation === 'proxy-bind') {
            const env = hostStore.get(payload.id)
            const updated = {
              ...env,
              proxy_id: payload.proxy_id,
              ...(payload.computer_profile ? { computer_profile: payload.computer_profile } : {}),
            }
            hostStore.set(payload.id, updated)
            return updated
          }
          if (operation === 'fingerprint-reset') {
            const env = hostStore.get(payload.id)
            const updated = {
              ...env,
              computer_profile: payload.computer_profile,
            }
            hostStore.set(payload.id, updated)
            return updated
          }
          if (operation === 'telemetry-set') {
            if (Array.isArray(payload.updates)) {
              for (const item of payload.updates) {
                const env = hostStore.get(item.id)
                if (env) env.telemetry_enabled = item.telemetry_enabled
              }
              return { updated: payload.updates.map((u) => u.id) }
            }
            const env = hostStore.get(payload.id)
            env.telemetry_enabled = payload.telemetry_enabled
            return env
          }
          if (operation === 'authorize') {
            return {
              url: 'https://accounts.google.com/o/oauth2/auth?client_id=test&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&code_challenge=abc123&code_challenge_method=S256&state=abc',
              attempt_id: 'a'.repeat(32),
            }
          }
          return {}
        },
      })
      const run = (method, pathname, body) => panel({ method, pathname, body }, response, pathname)

      // 1. Default global config: telemetry_enabled = true
      const cfg0 = await run('GET', `${root}/config`)
      assert.equal(cfg0.status, 200)
      assert.equal(cfg0.body.telemetry_enabled, true)
      assert.equal(cfg0.body.data.telemetry_enabled, true)
      assert.equal(cfg0.body.default_platform, 'windows')
      assert.deepEqual(cfg0.body.fallback_geos, ['New York', 'Los Angeles', 'Oregon'])

      // 2. Create env1 (inherit global telemetry) -> auto-detects Geo for px-us-ny & builds native Windows identity
      const c1 = await run('POST', `${root}/environments`, {
        name: 'win-inherit',
        proxy_id: 'px-us-ny',
        oauth_account: {
          refresh_token: '1//06UnifiedToken_abc123',
          principal_email: 'acct@example.test',
          oauth_client_id: '12345.apps.googleusercontent.com',
          tos_accepted: true,
          firebase_id_token: 'eyJhbGciOiJSUzI1NiJ9.real_payload_data.real_sig',
        },
      })
      assert.equal(c1.status, 200)
      assert.deepEqual(detectGeoCalls, ['px-us-ny'])
      const env1 = c1.body.data
      assert.equal(env1.telemetry_enabled, null)
      assert.equal(env1.effective_telemetry_enabled, true)
      assert.equal(env1.computer_profile.platform, 'windows')
      assert.equal(env1.computer_profile.egress.bound_ip, '198.51.100.10')
      assert.equal(env1.computer_profile.egress.geo.timezone, 'America/New_York')
      assert.equal(env1.computer_profile.account.has_firebase_id_token, true)
      assert.doesNotMatch(JSON.stringify(env1), /real_payload_data/)
      const origHwUuid = env1.computer_profile.device.hardware_uuid
      const origInstallId = env1.computer_profile.device.installation_id
      const origMac = env1.computer_profile.device.mac_address
      assert.ok(origHwUuid && origInstallId && origMac)

      // 3. Create env2 with explicit telemetry_enabled = false
      const c2 = await run('POST', `${root}/environments`, {
        name: 'win-off',
        proxy_id: 'px-us-la',
        telemetry_enabled: false,
      })
      assert.equal(c2.status, 200)
      const env2 = c2.body.data
      assert.equal(env2.telemetry_enabled, false)
      assert.equal(env2.effective_telemetry_enabled, false)

      // 4. PATCH global config telemetry_enabled = false -> only inherited env1 is pushed via telemetry-set!
      hostCalls.length = 0
      const cfg1 = await run('PATCH', `${root}/config`, { telemetry_enabled: false })
      assert.equal(cfg1.status, 200)
      assert.equal(cfg1.body.telemetry_enabled, false)
      const telBatch = hostCalls.find((c) => c.operation === 'telemetry-set')
      assert.ok(telBatch)
      assert.deepEqual(telBatch.payload.updates, [{ id: env1.id, telemetry_enabled: false, telemetry_mode: 'inherit' }])

      // 5. Override env1 telemetry_enabled = true via PATCH /environments/:id
      const p1 = await run('PATCH', `${root}/environments/${env1.id}`, { telemetry_enabled: true })
      assert.equal(p1.status, 200)
      assert.equal(p1.body.data.telemetry_enabled, true)
      assert.equal(p1.body.data.effective_telemetry_enabled, true)

      // 6. Strategy 2A proxy rotation (PUT /environments/:id/proxy -> px-us-la): updates IP/Geo/TZ, keeps hardware & installation_id!
      const rebound = await run('PUT', `${root}/environments/${env1.id}/proxy`, { proxy_id: 'px-us-la' })
      assert.equal(rebound.status, 200)
      assert.equal(rebound.body.data.computer_profile.egress.request_ip_address, '198.51.100.20')
      assert.equal(rebound.body.data.computer_profile.egress.geo.timezone, 'America/Los_Angeles')
      assert.equal(rebound.body.data.computer_profile.device.hardware_uuid, origHwUuid)
      assert.equal(rebound.body.data.computer_profile.device.mac_address, origMac)
      assert.equal(rebound.body.data.computer_profile.device.installation_id, origInstallId)

      // 7. Explicit fingerprint reset -> increments fingerprint_rev & changes hardware + installation_id!
      const resetRes = await run('POST', `${root}/environments/${env1.id}/fingerprint/reset`, {})
      assert.equal(resetRes.status, 200)
      assert.equal(resetRes.body.data.computer_profile.fingerprint_rev, 2)
      assert.notEqual(resetRes.body.data.computer_profile.device.installation_id, origInstallId)
      assert.notEqual(resetRes.body.data.computer_profile.device.hardware_uuid, origHwUuid)

      // 8. Terminal login start carries bound request_ip_address
      hostCalls.length = 0
      const termForIp = createGeminiTerminal({
        proxyPool: () => ({
          snapshot: () => ({ proxies }),
          getProxyByIdWithAuth: (id) => {
            const found = proxies.find((p) => p.id === id)
            return found ? { url: found.url } : null
          },
        }),
        callHost: (operation, payload) => {
          hostCalls.push({ operation, payload })
          if (operation === 'get') return hostStore.get(env1.id)
          if (operation === 'terminal-start') return { ok: true }
          if (operation === 'terminal-io') return { data: '', closed: true }
          return {}
        },
      })
      const ipTicket = await termForIp.issueTicket(env1.id, { login: true })
      const ipServer = http.createServer()
      ipServer.on('upgrade', (req, socket, head) => {
        if (!termForIp.handleUpgrade(req, socket, head)) socket.destroy()
      })
      await new Promise((resolve) => ipServer.listen(0, '127.0.0.1', resolve))
      try {
        const ws = new WebSocket(
          `ws://127.0.0.1:${ipServer.address().port}${root}/environments/${env1.id}/terminal/ws?ticket=${ipTicket.ticket}&cols=80&rows=24`,
        )
        await new Promise((resolve, reject) => {
          ws.on('close', resolve)
          ws.on('error', reject)
        })
      } finally {
        await termForIp.close()
        await new Promise((resolve) => ipServer.close(resolve))
      }
      const startCall = hostCalls.find((c) => c.operation === 'terminal-start')
      assert.equal(startCall.payload.login, true)
      assert.equal(startCall.payload.request_ip_address, '198.51.100.20')
    } finally {
      if (prevBin === undefined) delete process.env.KIN_COMPUTER_BIN
      else process.env.KIN_COMPUTER_BIN = prevBin
    }
  } finally {
    fs.rmSync(tmpComputers, { recursive: true, force: true })
  }
})

test('Gemini 3-region US geo fallback when detectGeo fails, PATCH Strategy 2A proxy swap, and infer-target request_ip_address', async () => {
  const tmpComputers = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-routes-fallback-'))
  try {
    const { geminiProxyIpFor } = await import('../../src/lib/gemini/routes.mjs')
    const { createDirectCragClient } = await import('../../src/lib/gemini/direct-client.mjs')
    const { createUnifiedComputerIdentity, syncUnifiedIdentityNetwork, readComputerProfile } = await import(
      '../../src/lib/identity/unified-identity.mjs'
    )
    const nativeBin = '/mnt/x/vm2api/bin/kin-computer'
    const prevBin = process.env.KIN_COMPUTER_BIN
    const hasNative = fs.existsSync(nativeBin)
    if (hasNative) process.env.KIN_COMPUTER_BIN = nativeBin
    try {
      const proxies = [
        {
          id: 'px-nogeo',
          enabled: true,
          status: 'ok',
          owner_user_id: null,
          url: 'socks5h://203.0.113.10:1080',
        },
        {
          id: 'px-or',
          enabled: true,
          status: 'ok',
          owner_user_id: null,
          url: 'socks5h://203.0.113.30:1080',
          geo: {
            ip: '203.0.113.30',
            country: 'United States',
            country_code: 'US',
            region: 'Oregon',
            city: 'Portland',
            timezone: 'America/Los_Angeles',
          },
        },
      ]
      const pool = {
        snapshot: () => ({ proxies }),
        getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
        detectGeo: async () => {
          throw new Error('geo probe offline')
        },
      }
      assert.equal(geminiProxyIpFor(pool, 'px-nogeo'), null)
      assert.equal(geminiProxyIpFor(pool, 'px-or'), '203.0.113.30')

      const hostStore = new Map()
      const panel = createGeminiPanelHandler({
        json: (res, status, body) => ({ status, body }),
        readBody: async (req) => req.body,
        proxyPool: () => pool,
        computersDir: tmpComputers,
        ...(hasNative
          ? {
              identityFactory: { createUnifiedComputerIdentity, syncUnifiedIdentityNetwork, readComputerProfile },
            }
          : {}),
        callHost: async (operation, payload) => {
          if (operation === 'create') {
            const env = {
              ...baseEnv,
              id: payload.id || 'gemini-fb-1',
              name: payload.name,
              proxy_id: payload.proxy_id,
              ...(payload.computer_profile ? { computer_profile: payload.computer_profile } : {}),
              ...(typeof payload.telemetry_enabled === 'boolean'
                ? { telemetry_enabled: payload.telemetry_enabled }
                : {}),
            }
            hostStore.set(env.id, env)
            return env
          }
          if (operation === 'get') return hostStore.get(payload.id)
          if (operation === 'proxy-bind') {
            const env = hostStore.get(payload.id)
            const updated = {
              ...env,
              proxy_id: payload.proxy_id,
              ...(payload.computer_profile ? { computer_profile: payload.computer_profile } : {}),
            }
            hostStore.set(env.id, updated)
            return updated
          }
          return {}
        },
      })
      const run = (method, pathname, body) => panel({ method, pathname, body }, { setHeader() {} }, pathname)

      if (hasNative) {
        const created = await run('POST', `${root}/environments`, { name: 'fb-env', proxy_id: 'px-nogeo' })
        assert.equal(created.status, 200)
        const env = created.body.data
        assert.equal(env.computer_profile.egress.geo.source, 'fallback_random')
        assert.equal(env.computer_profile.egress.geo.iso3166, 'US')
        assert.ok(['New York', 'California', 'Oregon'].includes(env.computer_profile.egress.geo.region))
        const origInstallId = env.computer_profile.device.installation_id
        const origHwUuid = env.computer_profile.device.hardware_uuid

        // PATCH proxy_id applies Strategy 2A: updates IP/Geo/TZ while keeping hardware + installation_id
        const patched = await run('PATCH', `${root}/environments/${env.id}`, { proxy_id: 'px-or' })
        assert.equal(patched.status, 200)
        assert.equal(patched.body.data.computer_profile.egress.request_ip_address, '203.0.113.30')
        assert.equal(patched.body.data.computer_profile.egress.geo.region, 'Oregon')
        assert.equal(patched.body.data.computer_profile.device.installation_id, origInstallId)
        assert.equal(patched.body.data.computer_profile.device.hardware_uuid, origHwUuid)
      }

      // Direct client resolveTarget forwards request_ip_address and invalidates cache on IP change
      const inferTargetPayloads = []
      const directClient = createDirectCragClient({
        callHost: async (op, payload) => {
          if (op === 'infer-target') {
            inferTargetPayloads.push(payload)
            return {
              direct: true,
              socket_path: '/tmp/fake-crag.sock',
              token: 'a'.repeat(32),
              message_path: '/internal/v1/messages',
              ttl_ms: 60_000,
            }
          }
          return {}
        },
      })
      await directClient.resolveTarget({
        id: 'gemini-direct-1',
        proxyId: 'px-or',
        proxyUrl: 'socks5h://203.0.113.30:1080',
        proxySha256: 'abc',
        requestIp: '203.0.113.30',
        model: 'gemini-3-pro',
      })
      // Same IP hits cache
      await directClient.resolveTarget({
        id: 'gemini-direct-1',
        proxyId: 'px-or',
        proxyUrl: 'socks5h://203.0.113.30:1080',
        proxySha256: 'abc',
        requestIp: '203.0.113.30',
        model: 'gemini-3-pro',
      })
      assert.equal(inferTargetPayloads.length, 1)
      assert.equal(inferTargetPayloads[0].request_ip_address, '203.0.113.30')

      // Changed IP re-resolves infer-target with the new IP
      await directClient.resolveTarget({
        id: 'gemini-direct-1',
        proxyId: 'px-or',
        proxyUrl: 'socks5h://203.0.113.30:1080',
        proxySha256: 'abc',
        requestIp: '203.0.113.99',
        model: 'gemini-3-pro',
      })
      assert.equal(inferTargetPayloads.length, 2)
      assert.equal(inferTargetPayloads[1].request_ip_address, '203.0.113.99')
    } finally {
      if (prevBin === undefined) delete process.env.KIN_COMPUTER_BIN
      else process.env.KIN_COMPUTER_BIN = prevBin
    }
  } finally {
    fs.rmSync(tmpComputers, { recursive: true, force: true })
  }
})

test('Gemini panel integrates slotRegistry g-XX carry across replacement import and exposes lifecycle detail', async (t) => {
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')
  const { createCredentialLifecycleTracker } = await import('../../src/lib/stats/credential-lifecycle-tracker.mjs')
  const pg = await openTestDatabase({ global: true, prefix: 'gemini_lc' })
  const db = pg.db
  t.after(async () => {
    await pg.close()
  })
  const slotRegistry = createSlotIdentityRegistry({ db })
  const lifecycleTracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })

  const envMap = new Map([
    [
      'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
      {
        id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
        name: 'First Gem',
        proxy_id: 'px-platform',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models: ['gemini-2.5-pro'],
        account: { state: 'ok', email: 'gem1@gmail.com', project_id: 'proj-1' },
        created_at: '2026-01-01T00:00:00Z',
        updated_at: '2026-01-01T00:00:00Z',
      },
    ],
  ])

  const response = {
    headers: new Map(),
    setHeader(k, v) {
      this.headers.set(k, v)
    },
  }
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool: () => ({
      snapshot: () => ({
        proxies: [
          { id: 'px-platform', enabled: true, status: 'ok', owner_user_id: null, url: 'socks5h://203.0.113.10:1080' },
        ],
      }),
      getProxyById: (id) =>
        id === 'px-platform'
          ? { id: 'px-platform', enabled: true, status: 'ok', owner_user_id: null, url: 'socks5h://203.0.113.10:1080' }
          : null,
      getProxyByIdWithAuth: (id) =>
        id === 'px-platform'
          ? { id: 'px-platform', enabled: true, status: 'ok', owner_user_id: null, url: 'socks5h://203.0.113.10:1080' }
          : null,
    }),
    slotRegistry,
    lifecycleTracker,
    requestLog: { billingStats: () => ({ accounts: [] }) },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [...envMap.values()] }
      if (op === 'get') return envMap.get(payload.id)
      if (op === 'create') {
        const nextId = 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb'
        const created = {
          id: nextId,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_state: 'authorized',
          auth_method: 'oauth',
          models: ['gemini-2.5-pro'],
          account: { state: 'ok', email: 'gem2@gmail.com', project_id: 'proj-2' },
          created_at: '2026-01-02T00:00:00Z',
          updated_at: '2026-01-02T00:00:00Z',
        }
        envMap.set(nextId, created)
        return created
      }
      if (op === 'delete') {
        envMap.delete(payload.id)
        return { deleted: true }
      }
      return {}
    },
  })
  const run = (method, pathname, body) => panel({ method, pathname, body }, response, pathname)

  // 1. GET list backfills g-01 + lifecycle + top-level email
  const listed = await run('GET', root)
  assert.equal(listed.status, 200)
  const first = listed.body.data.environments[0]
  assert.equal(first.slot_code, 'g-01')
  assert.equal(first.slot_seq, 1)
  assert.equal(first.email, 'gem1@gmail.com')
  assert.equal(first.credential_lifecycle.slot_code, 'g-01')

  // 2. GET detail + /stats include aggregate + history
  const detail = await run('GET', `${root}/environments/gemini-aaaaaaaaaaaaaaaaaaaaaaaa`)
  assert.equal(detail.status, 200)
  assert.equal(detail.body.data.slot_code, 'g-01')
  assert.ok(detail.body.data.credential_aggregate)
  assert.deepEqual(detail.body.data.credential_history, [])

  const stats = await run('GET', `${root}/environments/gemini-aaaaaaaaaaaaaaaaaaaaaaaa/stats`)
  assert.equal(stats.status, 200)
  assert.equal(stats.body.data.credential_lifecycle.slot_code, 'g-01')

  // 3. POST /import replacement preserves g-01 on new physical ID and migrates lifecycle
  const replaced = await run('POST', `${root}/environments/gemini-aaaaaaaaaaaaaaaaaaaaaaaa/import`, {
    oauth_account: [{ email: 'gem2@gmail.com', refresh_token: '1//06ReplacementGemToken_abc' }],
  })
  assert.equal(replaced.status, 200)
  assert.equal(replaced.body.data.id, 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb')
  assert.equal(replaced.body.data.slot_code, 'g-01')
  assert.equal(replaced.body.data.email, 'gem2@gmail.com')
  assert.equal(slotRegistry.getByRawId('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').active, false)
  assert.equal(slotRegistry.getByRawId('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').slot_code, 'g-01')

  // 4. DELETE ends lifecycle as deleted and marks slot inactive
  const deleted = await run('DELETE', `${root}/environments/gemini-bbbbbbbbbbbbbbbbbbbbbbbb`)
  assert.equal(deleted.status, 200)
  assert.equal(slotRegistry.getByRawId('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').active, false)
  assert.equal(lifecycleTracker.getSlotLifecycleSummary('gemini:gemini-bbbbbbbbbbbbbbbbbbbbbbbb'), null)
})

test('Gemini real-host create/import fail closed without kin-computer, roll back dropped host profile, and backfill legacy env on proxy rebind', async () => {
  const tmpComputers = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-routes-strict-id-'))
  const prevBin = process.env.KIN_COMPUTER_BIN
  try {
    const proxies = [
      {
        id: 'px-us-1',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'socks5://198.51.100.31:1080',
        geo: {
          ip: '198.51.100.31',
          country: 'United States',
          country_code: 'US',
          region: 'New York',
          city: 'New York',
          timezone: 'America/New_York',
        },
      },
      {
        id: 'px-us-2',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'socks5://198.51.100.32:1080',
        geo: {
          ip: '198.51.100.32',
          country: 'United States',
          country_code: 'US',
          region: 'California',
          city: 'Los Angeles',
          timezone: 'America/Los_Angeles',
        },
      },
    ]
    const makePool = () => () => ({
      snapshot: ({ ownerUserId = null } = {}) => ({
        proxies: proxies.filter((p) => (ownerUserId ? p.owner_user_id === ownerUserId : !p.owner_user_id)),
      }),
      getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
    })
    const response = { setHeader() {} }

    // 1. Missing kin-computer binary with requireComputerProfile=true -> fail closed with 503 gemini_computer_unavailable
    process.env.KIN_COMPUTER_BIN = path.join(tmpComputers, 'missing-kin-computer')
    let hostCreateCalls = 0
    const missingBinPanel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      proxyPool: makePool(),
      computersDir: tmpComputers,
      requireComputerProfile: true,
      callHost: (op) => {
        if (op === 'create') hostCreateCalls++
        if (op === 'get') return { ...baseEnv, id: 'gemini-legacy-1', proxy_id: 'px-us-1' }
        return {}
      },
    })
    const createNoBin = await missingBinPanel(
      { method: 'POST', pathname: `${root}/environments`, body: { name: 'no-bin', proxy_id: 'px-us-1' } },
      response,
      `${root}/environments`,
    )
    assert.equal(createNoBin.status, 503)
    assert.equal(createNoBin.body.error.code, 'gemini_computer_unavailable')
    assert.equal(hostCreateCalls, 0)

    const importNoBin = await missingBinPanel(
      {
        method: 'POST',
        pathname: `${root}/environments/gemini-legacy-1/import`,
        body: { oauth_account: '1//06MissingBinToken_123456' },
      },
      response,
      `${root}/environments/gemini-legacy-1/import`,
    )
    assert.equal(importNoBin.status, 503)
    assert.equal(importNoBin.body.error.code, 'gemini_computer_unavailable')
    assert.equal(hostCreateCalls, 0)

    // 2. kin-computer create error maps cleanly to 503 gemini_computer_create_failed (not gemini_host_unavailable)
    const failCreatePanel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      proxyPool: makePool(),
      computersDir: tmpComputers,
      requireComputerProfile: true,
      identityFactory: {
        createUnifiedComputerIdentity: () => {
          const e = new Error('kin-computer exited 1')
          e.code = 'computer_create_failed'
          throw e
        },
      },
      callHost: () => {
        throw new Error('host must not be called on identity failure')
      },
    })
    const failedCreate = await failCreatePanel(
      { method: 'POST', pathname: `${root}/environments`, body: { name: 'fail-id', proxy_id: 'px-us-1' } },
      response,
      `${root}/environments`,
    )
    assert.equal(failedCreate.status, 503)
    assert.equal(failedCreate.body.error.code, 'gemini_computer_create_failed')

    // 3. Host drops computer_profile on create -> rollback via delete + 503 gemini_host_protocol_error
    const deletedIds = []
    let createdId = null
    const droppedProfilePanel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      proxyPool: makePool(),
      computersDir: tmpComputers,
      requireComputerProfile: true,
      identityFactory: {
        createUnifiedComputerIdentity: ({ envId, outDir }) => {
          fs.mkdirSync(outDir, { recursive: true })
          return {
            profile: {
              schema_version: 1,
              platform: 'windows',
              fingerprint_rev: 1,
              egress: {
                bound_ip: '198.51.100.31',
                request_ip_address: '198.51.100.31',
                geo: { timezone: 'America/New_York', locale: 'en-US' },
              },
              device: {
                hostname: 'DESKTOP-TEST1',
                machine_id: 'a'.repeat(32),
                hardware_uuid: '11111111-1111-4111-8111-111111111111',
                installation_id: '22222222-2222-4222-8222-222222222222',
                timezone: 'America/New_York',
                locale: 'en-US',
              },
              account: {},
              telemetry: { enabled: true, mode: 'inherit', clearcut_per_device_sampling: true },
            },
            systemFiles: {
              hostname: 'DESKTOP-TEST1',
              machine_id: 'a'.repeat(32),
              timezone: 'America/New_York',
              locale: 'en_US.UTF-8',
              dmi: { sys_vendor: 'Dell' },
              hardware: { mac: '02:11:22:33:44:55' },
            },
            computerDir: outDir,
            profilePath: path.join(outDir, 'computer-profile.json'),
            created: true,
          }
        },
      },
      callHost: (op, payload) => {
        if (op === 'create') {
          createdId = payload.id
          return { ...baseEnv, id: payload.id, proxy_id: payload.proxy_id }
        }
        if (op === 'delete') {
          deletedIds.push(payload.id)
          return { deleted: true }
        }
        return {}
      },
    })
    const droppedRes = await droppedProfilePanel(
      { method: 'POST', pathname: `${root}/environments`, body: { name: 'dropped', proxy_id: 'px-us-1' } },
      response,
      `${root}/environments`,
    )
    assert.equal(droppedRes.status, 503)
    assert.equal(droppedRes.body.error.code, 'gemini_host_protocol_error')
    assert.deepEqual(deletedIds, [createdId])
    assert.equal(fs.existsSync(path.join(tmpComputers, createdId)), false)

    // 4. Legacy profile-less env gets full computer_profile + system_files backfilled on PUT /proxy when requireComputerProfile=true
    const bindCalls = []
    const legacyRebindPanel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      proxyPool: makePool(),
      computersDir: tmpComputers,
      requireComputerProfile: true,
      identityFactory: {
        createUnifiedComputerIdentity: ({ envId, boundIp, proxyGeo, account }) => ({
          profile: {
            schema_version: 1,
            platform: 'windows',
            env_id: envId,
            fingerprint_rev: 1,
            egress: {
              bound_ip: boundIp,
              request_ip_address: boundIp,
              geo: { timezone: proxyGeo.timezone, locale: 'en-US' },
            },
            device: {
              hostname: 'DESKTOP-LEGACY',
              machine_id: 'b'.repeat(32),
              hardware_uuid: '33333333-3333-4333-8333-333333333333',
              installation_id: '44444444-4444-4444-8444-444444444444',
              timezone: proxyGeo.timezone,
              locale: 'en-US',
            },
            account: { principal_email: account?.email || null },
            telemetry: { enabled: true, mode: 'inherit', clearcut_per_device_sampling: true },
          },
          systemFiles: {
            hostname: 'DESKTOP-LEGACY',
            machine_id: 'b'.repeat(32),
            timezone: proxyGeo.timezone,
            locale: 'en_US.UTF-8',
            dmi: { sys_vendor: 'HP' },
            hardware: { mac: '02:aa:bb:cc:dd:ee' },
          },
        }),
        readComputerProfile: () => null,
      },
      callHost: (op, payload) => {
        if (op === 'get') {
          return { ...baseEnv, id: 'gemini-legacy-rebind', proxy_id: 'px-us-1', account: { email: 'legacy@gmail.com' } }
        }
        if (op === 'proxy-bind') {
          bindCalls.push(payload)
          return { ...baseEnv, id: payload.id, proxy_id: payload.proxy_id, computer_profile: payload.computer_profile }
        }
        return {}
      },
    })
    const rebindRes = await legacyRebindPanel(
      { method: 'PUT', pathname: `${root}/environments/gemini-legacy-rebind/proxy`, body: { proxy_id: 'px-us-2' } },
      response,
      `${root}/environments/gemini-legacy-rebind/proxy`,
    )
    assert.equal(rebindRes.status, 200)
    assert.equal(bindCalls.length, 1)
    assert.equal(bindCalls[0].computer_profile.device.hostname, 'DESKTOP-LEGACY')
    assert.equal(bindCalls[0].computer_profile.egress.request_ip_address, '198.51.100.32')
    assert.equal(bindCalls[0].system_files.dmi.sys_vendor, 'HP')
    assert.equal(rebindRes.body.data.computer_profile.device.installation_id, '44444444-4444-4444-8444-444444444444')

    // 5. Legacy profile-less env rebind via PATCH /:id and PUT /:id/proxy fails closed (503) without host mutation when kin-computer is missing
    process.env.KIN_COMPUTER_BIN = path.join(tmpComputers, 'missing-kin-computer')
    const missingRebindOps = []
    const missingLegacyRebindPanel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      proxyPool: makePool(),
      computersDir: tmpComputers,
      requireComputerProfile: true,
      callHost: (op, payload) => {
        if (op === 'get') {
          return {
            ...baseEnv,
            id: 'gemini-legacy-missing',
            proxy_id: 'px-us-1',
            account: { email: 'legacy@gmail.com' },
          }
        }
        missingRebindOps.push({ op, payload })
        return {}
      },
    })
    const missingPutRes = await missingLegacyRebindPanel(
      { method: 'PUT', pathname: `${root}/environments/gemini-legacy-missing/proxy`, body: { proxy_id: 'px-us-2' } },
      response,
      `${root}/environments/gemini-legacy-missing/proxy`,
    )
    assert.equal(missingPutRes.status, 503)
    assert.equal(missingPutRes.body.error.code, 'gemini_computer_unavailable')
    assert.equal(missingRebindOps.length, 0)

    const missingPatchRes = await missingLegacyRebindPanel(
      { method: 'PATCH', pathname: `${root}/environments/gemini-legacy-missing`, body: { proxy_id: 'px-us-2' } },
      response,
      `${root}/environments/gemini-legacy-missing`,
    )
    assert.equal(missingPatchRes.status, 503)
    assert.equal(missingPatchRes.body.error.code, 'gemini_computer_unavailable')
    assert.equal(missingRebindOps.length, 0)
  } finally {
    if (prevBin === undefined) delete process.env.KIN_COMPUTER_BIN
    else process.env.KIN_COMPUTER_BIN = prevBin
    fs.rmSync(tmpComputers, { recursive: true, force: true })
  }
})

test('pickAutoGeminiProxyId isolates 10 Gemini accounts onto distinct proxies and distinct egress IPs', () => {
  const proxies = []
  for (let i = 1; i <= 12; i++) {
    proxies.push({
      id: `px-${String(i).padStart(2, '0')}`,
      enabled: true,
      kind: 'socks5',
      status: 'ok',
      owner_user_id: null,
      bound_vm_ids: [],
      // Proxies 02 and 12 intentionally share an egress IP to verify IP deduplication.
      geo_ip: i === 12 ? '198.51.100.2' : `198.51.100.${i}`,
    })
  }
  const pool = { snapshot: () => ({ proxies }) }

  const usedProxyCounts = new Map()
  const assignedIds = []
  const assignedIps = new Set()

  for (let i = 0; i < 10; i++) {
    const picked = pickAutoGeminiProxyId(pool, { usedProxyCounts })
    assert.ok(picked, `allocation #${i + 1} should find a proxy`)
    assert.equal(usedProxyCounts.has(picked), false, `proxy ${picked} must not be reused`)
    const proxyObj = proxies.find((p) => p.id === picked)
    assert.equal(assignedIps.has(proxyObj.geo_ip), false, `egress IP ${proxyObj.geo_ip} must not collide`)
    assignedIds.push(picked)
    assignedIps.add(proxyObj.geo_ip)
    usedProxyCounts.set(picked, 1)
  }

  assert.equal(new Set(assignedIds).size, 10)
  assert.equal(assignedIps.size, 10)

  // With 10 used + 1 colliding-IP proxy (px-12 shares px-02's IP), one unique proxy remains (px-11),
  // after which requireUnique must return null instead of picking the colliding-IP proxy.
  const eleventh = pickAutoGeminiProxyId(pool, { usedProxyCounts, requireUnique: true })
  assert.equal(eleventh, 'px-11')
  usedProxyCounts.set(eleventh, 1)
  assert.equal(pickAutoGeminiProxyId(pool, { usedProxyCounts, requireUnique: true }), null)
})

test('POST /api/panel/gemini/environments enforces fail-closed unique proxy/IP allocation and reserves across concurrent creates', async (t) => {
  const pg = await openTestDatabase({ global: true, prefix: 'gemini_px_uniq' })
  t.after(() => pg.close())
  const offlineGeo = async () => ({ ok: false, error: 'offline' })
  const pool = new ProxyPool({ db: pg.db, geoLookup: offlineGeo, geoV6Lookup: offlineGeo })
  pool.state = {
    config: { bind_limit: 5, ipv6_enabled: false },
    proxies: [
      {
        id: 'px-u1',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.11',
        port: 1080,
        url: 'socks5://198.51.100.11:1080',
        geo_ip: '198.51.100.11',
      },
      {
        id: 'px-u2',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.12',
        port: 1080,
        url: 'socks5://198.51.100.12:1080',
        geo_ip: '198.51.100.12',
      },
      {
        // Same egress IP as px-u1 -> must be rejected by fail-closed unique allocation.
        id: 'px-u3-dup-ip',
        enabled: true,
        kind: 'socks5',
        status: 'ok',
        owner_user_id: null,
        bind_limit: 5,
        bound_vm_ids: [],
        scheme: 'socks5',
        host: '198.51.100.11',
        port: 1081,
        url: 'socks5://198.51.100.11:1081',
        geo_ip: '198.51.100.11',
      },
    ],
  }

  const hostEnvs = []
  let envSeq = 0
  const handler = createGeminiPanelHandler({
    proxyPool: () => pool,
    json: (res, code, body) => {
      res.statusCode = code
      res.body = body
      return true
    },
    readBody: async (req) => {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      return JSON.parse(Buffer.concat(chunks).toString('utf8'))
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [...hostEnvs] }
      if (op === 'create') {
        // Yield across a timer so concurrent POST /environments overlap in list -> create.
        await new Promise((r) => setTimeout(r, 25))
        const env = {
          id: `gem-env-${++envSeq}`,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_method: 'oauth',
          auth_state: 'unverified',
          models: [],
        }
        hostEnvs.push(env)
        return env
      }
      throw new Error(`unexpected op ${op}`)
    },
  })

  const postCreate = async (bodyObj) => {
    const payloadBuf = Buffer.from(JSON.stringify(bodyObj), 'utf8')
    const req = Object.assign(Readable.from([payloadBuf]), {
      method: 'POST',
      url: '/api/panel/gemini/environments',
      headers: { 'content-type': 'application/json', 'content-length': String(payloadBuf.length) },
    })
    const res = {
      statusCode: 200,
      body: null,
      setHeader() {},
    }
    await handler(req, res, '/api/panel/gemini/environments')
    return { status: res.statusCode, body: res.body }
  }
  // 1. Two concurrent creates must reserve distinct proxies across list -> create without colliding.
  const [r1, r2] = await Promise.all([
    postCreate({ name: 'acc-1', auto_allocate_proxy: true }),
    postCreate({ name: 'acc-2', auto_allocate_proxy: true }),
  ])
  assert.equal(r1.status, 200, JSON.stringify(r1))
  assert.equal(r2.status, 200, JSON.stringify(r2))
  const assigned = [r1.body.data.proxy_id, r2.body.data.proxy_id].sort()
  assert.deepEqual(assigned, ['px-u1', 'px-u2'])

  // 2. Third create sees only duplicate-IP px-u3-dup-ip left -> must fail closed with 409 gemini_no_unique_proxy.
  const r3 = await postCreate({ name: 'acc-3', auto_allocate_proxy: true })
  assert.equal(r3.status, 409)
  assert.equal(r3.body?.error?.code || r3.body?.code, 'gemini_no_unique_proxy')
})

test('Gemini panel GET uses canonical gemini: slotId (0 raw-id misses), guards SWR stale write-back, cancels deferred sync on DELETE, and re-reads lifecycle on first backfill', async () => {
  const resolvedIds = []
  const syncedIds = []
  const slotMap = new Map([
    ['gemini:env-g1', { slot_id: 'gemini:env-g1', raw_id: 'env-g1', slot_code: 'G1', slot_seq: 1 }],
  ])
  const slotRegistry = {
    resolveSlotIdentity(id) {
      resolvedIds.push(id)
      return slotMap.get(id) || null
    },
    backfillSlots({ geminiEnvs = [] } = {}) {
      for (const e of geminiEnvs) {
        slotMap.set(`gemini:${e.id}`, { slot_id: `gemini:${e.id}`, raw_id: e.id, slot_code: 'G2', slot_seq: 2 })
      }
    },
    ensureSlot({ rawId }) {
      syncedIds.push(rawId)
      const existing = slotMap.get(`gemini:${rawId}`)
      if (existing) return existing
      const created = { slot_id: `gemini:${rawId}`, raw_id: rawId, slot_code: 'G2', slot_seq: 2 }
      slotMap.set(`gemini:${rawId}`, created)
      return created
    },
  }
  const lcBackfilled = new Set(['gemini:env-g1'])
  const lifecycleTracker = {
    getSlotLifecycleSummary: (slotId) =>
      lcBackfilled.has(slotId) ? { slot_id: slotId, email: 'g1@example.com' } : null,
    backfillExistingSlots({ geminiEnvs = [] } = {}) {
      for (const e of geminiEnvs) lcBackfilled.add(`gemini:${e.id}`)
    },
    getSlotLifecycleDetailAsync: async (slotId) =>
      lcBackfilled.has(slotId)
        ? { credential_lifecycle: { slot_id: slotId }, credential_aggregate: null, credential_history: [] }
        : null,
  }

  let holdNextList = false
  let returnFreshList = false
  let resolveSlowList = null
  const mkEnv = (id, email = `${id}@example.com`) => ({
    ...baseEnv,
    id,
    name: id,
    email,
    models: [],
  })
  const handler = createGeminiPanelHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
      return true
    },
    readBody: async () => ({}),
    inventorySwrMs: 5_000,
    computersDir: testComputersDir,
    slotRegistry,
    lifecycleTracker,
    callHost: async (op, params) => {
      if (op === 'list') {
        if (holdNextList) {
          holdNextList = false
          return new Promise((r) => (resolveSlowList = r))
        }
        if (returnFreshList) {
          return { payload_state: 'installed', environments: [mkEnv('env-fresh')] }
        }
        return { payload_state: 'installed', environments: [mkEnv('env-g1', 'g1@example.com')] }
      }
      if (op === 'get') return mkEnv(params.id)
      if (op === 'delete') return { deleted: true }
      return {}
    },
  })
  const mkRes = () => ({
    statusCode: null,
    body: null,
    headers: {},
    setHeader(k, v) {
      this.headers[k] = v
    },
    writeHead(code, hdrs = {}) {
      this.statusCode = code
      Object.assign(this.headers, hdrs)
    },
    end() {},
  })

  // 1. Steady-state GET must query canonical `gemini:env-g1` (never bare `env-g1`)
  const r1 = mkRes()
  await handler({ method: 'GET', url: root, headers: {} }, r1, root)
  assert.equal(r1.statusCode, 200)
  assert.equal(r1.body.data.available, true, JSON.stringify(r1.body))
  assert.ok(r1.headers.ETag)
  assert.ok(resolvedIds.length >= 2)
  assert.ok(
    resolvedIds.every((id) => id === 'gemini:env-g1'),
    `expected only canonical gemini: slot ids, got ${JSON.stringify(resolvedIds)}`,
  )

  // Conditional 304 hit + derived ETag non-collision for pipe characters
  const r1NotMod = mkRes()
  await handler({ method: 'GET', url: root, headers: { 'if-none-match': r1.headers.ETag } }, r1NotMod, root)
  assert.equal(r1NotMod.statusCode, 304)
  const rf1 = mkRes()
  const rf2 = mkRes()
  await handler({ method: 'GET', url: `${root}?owner_user_id=a|1&supplier_id=b`, headers: {} }, rf1, root)
  await handler({ method: 'GET', url: `${root}?owner_user_id=a&supplier_id=1|b`, headers: {} }, rf2, root)
  assert.notEqual(rf1.headers.ETag, rf2.headers.ETag)

  // 2. DELETE cancels pending deferredSyncEnvs for env-g1 before setImmediate fires
  syncedIds.length = 0
  await handler(
    { method: 'DELETE', url: `${root}/environments/env-g1`, headers: {} },
    mkRes(),
    `${root}/environments/env-g1`,
  )
  await new Promise((r) => setImmediate(r))
  assert.equal(syncedIds.includes('env-g1'), false, 'deleted env must not be synced by deferred setImmediate')

  // 3. Stale write-back guard: slow GET invalidated by DELETE must NOT overwrite inventoryCache
  holdNextList = true
  returnFreshList = true
  const slowRes = mkRes()
  const slowGet = handler({ method: 'GET', url: root, headers: {} }, slowRes, root)
  await new Promise((r) => setTimeout(r, 10))
  await handler(
    { method: 'DELETE', url: `${root}/environments/env-old`, headers: {} },
    mkRes(),
    `${root}/environments/env-old`,
  )
  assert.equal(typeof resolveSlowList, 'function', 'slow GET must have entered callHost(list)')
  resolveSlowList({ payload_state: 'installed', environments: [mkEnv('env-stale')] })
  await slowGet
  const freshRes = mkRes()
  await handler({ method: 'GET', url: root, headers: {} }, freshRes, root)
  assert.deepEqual(
    freshRes.body.data.environments.map((e) => e.id),
    ['env-fresh'],
    'stale in-flight inventory load invalidated by mutation must not populate inventoryCache',
  )

  // 3b. Stale write-back guard: slow GET superseded by ?refresh=1 bypass must NOT overwrite inventoryCache
  await handler(
    { method: 'DELETE', url: `${root}/environments/env-clear`, headers: {} },
    mkRes(),
    `${root}/environments/env-clear`,
  )
  holdNextList = true
  returnFreshList = true
  resolveSlowList = null
  const slowBypassGet = handler({ method: 'GET', url: root, headers: {} }, mkRes(), root)
  await new Promise((r) => setTimeout(r, 10))
  const refreshRes = mkRes()
  await handler({ method: 'GET', url: `${root}?refresh=1`, headers: {} }, refreshRes, root)
  assert.deepEqual(
    refreshRes.body.data.environments.map((e) => e.id),
    ['env-fresh'],
  )
  resolveSlowList({ payload_state: 'installed', environments: [mkEnv('env-stale-bypass')] })
  await slowBypassGet
  const cachedAfterRefresh = mkRes()
  await handler({ method: 'GET', url: root, headers: {} }, cachedAfterRefresh, root)
  assert.deepEqual(
    cachedAfterRefresh.body.data.environments.map((e) => e.id),
    ['env-fresh'],
    'stale in-flight inventory load superseded by ?refresh=1 must not overwrite inventoryCache',
  )

  // 4. First-time GET /environments/:id on unbackfilled env re-reads lifecycle detail after backfill
  const detailRes = mkRes()
  await handler(
    { method: 'GET', url: `${root}/environments/env-new-lc`, headers: {} },
    detailRes,
    `${root}/environments/env-new-lc`,
  )
  assert.equal(detailRes.statusCode, 200)
  assert.equal(
    detailRes.body.data.credential_lifecycle?.slot_id,
    'gemini:env-new-lc',
    'GET /environments/:id must return backfilled lifecycle detail on first read',
  )
})

test('Gemini panel inventoryCache re-projects live slotPrefs (#3245), owner, and supplier mutations without extra UDS list hops or false 304s', async () => {
  const root = '/api/panel/gemini'
  const { createGeminiSlotPrefs } = await import('../../src/lib/gemini/slot-prefs.mjs')
  const slotPrefs = createGeminiSlotPrefs()
  const owners = new Map()
  const suppliers = new Map()
  let listCalls = 0
  const handler = createGeminiPanelHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
      return true
    },
    readBody: async () => ({}),
    inventorySwrMs: 10_000,
    geminiSlotPrefs: slotPrefs,
    geminiOwnersRepo: {
      getOwner: (id) => owners.get(id) ?? null,
      setOwner: (id, owner) => (owner ? owners.set(id, owner) : owners.delete(id)),
      remove: (id) => owners.delete(id),
    },
    supplierTagStore: {
      get: (_kind, id) => suppliers.get(id) ?? null,
      set: (_kind, id, tag) => suppliers.set(id, tag),
    },
    callHost: async (op) => {
      if (op === 'list') {
        listCalls += 1
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-live-1',
              name: 'Live1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              runtime_ready: true,
              models_discovered: true,
              models: ['gemini-2.5-pro'],
              account: { state: 'ok', email: 'live1@gmail.com', quotas: [], quota_groups: [] },
            },
          ],
        }
      }
      return {}
    },
  })
  const mkRes = () => ({
    statusCode: null,
    body: null,
    headers: {},
    setHeader(k, v) {
      this.headers[k] = v
    },
    writeHead(code, hdrs = {}) {
      this.statusCode = code
      Object.assign(this.headers, hdrs)
    },
    end() {},
  })

  // 1. Prime cache + filtered empty query ETag
  const rBase = mkRes()
  await handler({ method: 'GET', url: root, headers: {} }, rBase, root)
  assert.equal(rBase.statusCode, 200)
  assert.equal(listCalls, 1)
  assert.equal(rBase.body.data.environments[0].google_account_status, 'online')

  const rFilteredBefore = mkRes()
  await handler(
    { method: 'GET', url: `${root}?owner_user_id=u-9&supplier_id=sup-9`, headers: {} },
    rFilteredBefore,
    root,
  )
  assert.equal(rFilteredBefore.statusCode, 200)
  assert.equal(rFilteredBefore.body.data.environments.length, 0)
  assert.equal(listCalls, 1, 'filtered read must hit SWR cache without UDS list hop')

  // 2. Runtime #3245 inference marks slot verification_required via slotPrefs:
  //    conditional GET with prior ETag MUST return 200 (never false 304) and still 0 extra UDS list hops!
  slotPrefs.markUnschedulable('env-live-1', 'verification_required', 'Verify your account', {
    upstream_reason: 'VALIDATION_REQUIRED',
    validation_url: 'https://accounts.google.com/signin/continue',
  })
  const rAfterVerify = mkRes()
  await handler({ method: 'GET', url: root, headers: { 'if-none-match': rBase.headers.ETag } }, rAfterVerify, root)
  assert.equal(rAfterVerify.statusCode, 200, 'runtime slotPrefs change must bust ETag instead of returning false 304')
  assert.equal(rAfterVerify.body.data.environments[0].google_account_status, 'verification_required')
  assert.equal(rAfterVerify.body.data.environments[0].validation_url, 'https://accounts.google.com/signin/continue')
  assert.equal(listCalls, 1, 'overlay re-projection must not trigger extra callHost(list)')

  // 3. External owner + supplier assignment: conditional filtered GET with prior ETag MUST return 200
  //    with updated owner_user_id & supplier fields embedded on the environment object!
  owners.set('env-live-1', 'u-9')
  suppliers.set('env-live-1', {
    supplier_id: 'sup-9',
    supplier_name: 'Supplier Nine',
    external_source: 'manual',
  })
  const rFilteredAfter = mkRes()
  await handler(
    {
      method: 'GET',
      url: `${root}?owner_user_id=u-9&supplier_id=sup-9`,
      headers: { 'if-none-match': rFilteredBefore.headers.ETag },
    },
    rFilteredAfter,
    root,
  )
  assert.equal(rFilteredAfter.statusCode, 200, 'filtered GET must not return false 304 after owner/supplier mutation')
  assert.equal(rFilteredAfter.body.data.environments.length, 1)
  assert.equal(rFilteredAfter.body.data.environments[0].owner_user_id, 'u-9')
  assert.equal(rFilteredAfter.body.data.environments[0].supplier_id, 'sup-9')
  assert.equal(rFilteredAfter.body.data.environments[0].supplier_name, 'Supplier Nine')
  assert.equal(listCalls, 1)

  // 4. Subsequent steady-state poll with the new ETag returns 304 Not Modified
  const rSteady304 = mkRes()
  await handler(
    {
      method: 'GET',
      url: `${root}?owner_user_id=u-9&supplier_id=sup-9`,
      headers: { 'if-none-match': rFilteredAfter.headers.ETag },
    },
    rSteady304,
    root,
  )
  assert.equal(rSteady304.statusCode, 304)
  assert.equal(listCalls, 1)
})

test('Gemini panel inventoryCache re-projects only the environments whose overlay row changed, and matches a full recompute', async () => {
  const root = '/api/panel/gemini'
  const { createGeminiSlotPrefs } = await import('../../src/lib/gemini/slot-prefs.mjs')
  const slotPrefs = createGeminiSlotPrefs()
  const owners = new Map()
  const inflight = new Map()
  let listCalls = 0
  let proxyUrl = 'socks5://198.51.100.41:1080'
  const proxyPool = {
    snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok', owner_user_id: null }] }),
    getProxyByIdWithAuth: () => ({ url: proxyUrl }),
  }
  const mkEnv = (id) => ({
    id,
    name: id,
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    models_discovered: true,
    models: ['gemini-2.5-pro'],
    account: { state: 'ok', email: `${id}@gmail.com`, quotas: [], quota_groups: [] },
  })
  const handler = createGeminiPanelHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
      return true
    },
    readBody: async () => ({}),
    inventorySwrMs: 10_000,
    now: () => 1_000,
    proxyPool,
    geminiSlotPrefs: slotPrefs,
    geminiOwnersRepo: { getOwner: (id) => owners.get(id) ?? null },
    geminiScheduler: { inflightOf: (id) => inflight.get(id) ?? null },
    callHost: async (op) => {
      if (op !== 'list') return {}
      listCalls += 1
      return { payload_state: 'installed', environments: [mkEnv('env-a'), mkEnv('env-b')] }
    },
  })
  const get = async (suffix = '') => {
    const res = { statusCode: null, body: null, headers: {}, setHeader() {}, writeHead() {}, end() {} }
    await handler({ method: 'GET', url: `${root}${suffix}`, headers: {} }, res, root)
    assert.equal(res.statusCode, 200)
    return res.body.data.environments
  }

  const first = await get()
  assert.deepEqual(
    first.map((e) => e.id),
    ['env-a', 'env-b'],
  )

  // One environment's live inflight moves: only that view is rebuilt, the other is the very same object.
  inflight.set('env-a', 3)
  const afterInflight = await get()
  assert.notEqual(afterInflight[0], first[0], 'env-a overlay row changed, so its view is rebuilt')
  assert.equal(afterInflight[0].inflight, 3)
  assert.equal(afterInflight[1], first[1], 'env-b overlay row is unchanged, so its view is reused')

  // An owner change on env-b rebuilds env-b only, and the new owner shows up in it.
  owners.set('env-b', 'u-b')
  const afterOwner = await get()
  assert.equal(afterOwner[0], afterInflight[0])
  assert.notEqual(afterOwner[1], afterInflight[1])
  assert.equal(afterOwner[1].owner_user_id, 'u-b')

  // The global part of the stamp (telemetry switch) invalidates every reused view.
  slotPrefs.patchConfig({ telemetry_enabled: false })
  const afterGlobal = await get()
  assert.notEqual(afterGlobal[0], afterOwner[0])
  assert.notEqual(afterGlobal[1], afterOwner[1])
  // A changed proxy endpoint (same proxy id) is part of every bound environment's row.
  proxyUrl = 'socks5://198.51.100.42:1080'
  const afterProxy = await get()
  assert.notEqual(afterProxy[0], afterGlobal[0])
  assert.notEqual(afterProxy[1], afterGlobal[1])
  assert.equal(listCalls, 1, 'overlay re-projection never goes back to the host')

  // The incrementally rebuilt inventory equals a from-scratch projection of the same state.
  const cached = await get()
  const recomputed = await get('?refresh=1')
  assert.equal(listCalls, 2)
  assert.deepEqual(cached, recomputed)
})

test('AFO/panel RT import routes honor bound proxy/settings, accept top-level RT/raw_json, fail closed on invalid proxy_id, and roll back proxy-bind on authorize-rt failure', async () => {
  const proxies = [
    {
      id: 'px-bound-fail',
      enabled: true,
      status: 'fail',
      owner_user_id: null,
      domain_forward: true,
      url: 'socks5://198.51.100.41:1080',
      geo: {
        country: 'United States',
        country_code: 'US',
        region: 'Texas',
        city: 'Dallas',
        timezone: 'America/Chicago',
      },
    },
    {
      id: 'px-alt-ok',
      enabled: true,
      status: 'ok',
      owner_user_id: null,
      url: 'http://user:pass@198.51.100.42:8080',
      geo: {
        country: 'United States',
        country_code: 'US',
        region: 'Virginia',
        city: 'Ashburn',
        timezone: 'America/New_York',
      },
    },
  ]
  const hostCalls = []
  let failAuthorizeRt = false
  let failNextCreate = false
  const envMap = new Map([
    [
      'gemini-existing-1',
      {
        id: 'gemini-existing-1',
        name: 'Existing VM',
        proxy_id: 'px-bound-fail',
        auth_state: 'reauth_required',
        auth_method: 'oauth',
        models: ['gemini-2.5-pro'],
        computer_profile: {
          schema_version: 1,
          platform: 'windows',
          fingerprint_rev: 1,
          egress: {
            bound_ip: '198.51.100.41',
            request_ip_address: '198.51.100.41',
            geo: { country: 'United States', iso3166: 'US', timezone: 'America/Chicago', locale: 'en-US' },
          },
          device: {
            hostname: 'DESKTOP-EXIST1',
            machine_id: 'b'.repeat(32),
            hardware_uuid: '11111111-1111-4111-8111-111111111111',
            installation_id: '22222222-2222-4222-8222-222222222222',
          },
          account: {},
          telemetry: { enabled: true },
        },
        account: { state: 'reauth_required', email: 'old@example.test' },
      },
    ],
  ])
  const recordedIdentities = []
  const syncedNetworks = []
  const response = { setHeader() {} }
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    computersDir: testComputersDir,
    requireComputerProfile: true,
    afoBackendModeStore: {
      getConfig: () => ({ enabled: true, allow_platform_proxy_fallback: true }),
    },
    identityFactory: {
      createUnifiedComputerIdentity: (params) => {
        recordedIdentities.push(params)
        return {
          profile: {
            schema_version: 1,
            platform: params.platform || 'windows',
            fingerprint_rev: params.fingerprintRev || 1,
            egress: {
              bound_ip: params.boundIp || null,
              request_ip_address: params.requestIp || null,
              geo: params.explicitGeo || params.proxyGeo || null,
            },
            device: {
              hostname: 'DESKTOP-NEW1',
              machine_id: 'c'.repeat(32),
              hardware_uuid: '33333333-3333-4333-8333-333333333333',
              installation_id: '44444444-4444-4444-8444-444444444444',
            },
            account: params.account || {},
            telemetry: { enabled: params.telemetryEnabled !== false },
          },
          systemFiles: { hostname: 'DESKTOP-NEW1', machine_id: 'c'.repeat(32) },
        }
      },
      syncUnifiedIdentityNetwork: (params) => {
        syncedNetworks.push(params)
        return {
          profile: {
            ...params.existingProfile,
            egress: {
              ...(params.existingProfile?.egress || {}),
              request_ip_address: params.requestIp || null,
              geo: params.explicitGeo || params.proxyGeo || params.existingProfile?.egress?.geo || null,
            },
          },
          systemFiles: { timezone: params.proxyGeo?.timezone || 'America/New_York' },
        }
      },
    },
    proxyPool: () => ({
      snapshot: () => ({ proxies, config: { bind_limit_gemini: 1 } }),
      getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
    }),
    callHost: async (op, payload) => {
      hostCalls.push({ op, payload })
      if (op === 'list') return { payload_state: 'installed', environments: [...envMap.values()] }
      if (op === 'get') return envMap.get(payload.id)
      if (op === 'create') {
        if (failNextCreate) {
          failNextCreate = false
          throw Object.assign(new Error('rate limited on import create'), {
            code: 'gemini_quota_exhausted',
            status: 429,
          })
        }
        const next = {
          id: payload.id || 'gemini-created-top',
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_state: 'authorized',
          auth_method: 'oauth',
          computer_profile: payload.computer_profile,
          models: ['gemini-3-pro'],
          account: { state: 'ok', email: 'top@example.test' },
        }
        envMap.set(next.id, next)
        return next
      }
      if (op === 'delete') {
        envMap.delete(payload.id)
        return { deleted: true }
      }
      if (op === 'proxy-bind') {
        const cur = envMap.get(payload.id)
        if (cur) cur.proxy_id = payload.proxy_id
        return cur
      }
      if (op === 'authorize-rt') {
        if (failAuthorizeRt) {
          throw Object.assign(new Error('rate limited'), { code: 'gemini_quota_exhausted', status: 429 })
        }
        const cur = envMap.get(payload.id)
        if (payload.proxy_id) cur.proxy_id = payload.proxy_id
        if (payload.computer_profile) cur.computer_profile = payload.computer_profile
        cur.auth_state = 'authorized'
        cur.account = { state: 'ok', email: 'reauthed@example.test' }
        return cur
      }
      return {}
    },
  })
  const run = (method, pathname, body) => panel({ method, pathname, body }, response, pathname)

  // 1. POST /environments accepts top-level refresh_token (without oauth_account wrapper) and forwards proxy_url
  const createTop = await run('POST', `${root}/environments`, {
    name: 'top-rt-env',
    proxy_id: 'px-alt-ok',
    refresh_token: '1//06TopLevelCreateRt_123456',
  })
  assert.equal(createTop.status, 200, JSON.stringify(createTop.body))
  const createCall = hostCalls.find((c) => c.op === 'create')
  assert.equal(createCall.payload.proxy_id, 'px-alt-ok')
  assert.equal(createCall.payload.proxy_url, 'http://user:pass@198.51.100.42:8080')
  assert.equal(createCall.payload.oauth_account?.refresh_token, '1//06TopLevelCreateRt_123456')

  // 2. POST /environments rejects explicit invalid proxy_id (including non-string in AFO mode)
  //    fail-closed with 400 gemini_invalid_proxy_id BEFORE any host list/auto-allocation call
  hostCalls.length = 0
  const createBadProxy = await run('POST', `${root}/environments`, {
    name: 'bad-proxy-env',
    proxy_id: 'bad proxy id!',
    rt: '1//06BadProxyRt_123456',
  })
  assert.equal(createBadProxy.status, 400)
  assert.equal(createBadProxy.body.error.code, 'gemini_invalid_proxy_id')
  const createNumProxy = await run('POST', `${root}/environments`, {
    name: 'num-proxy-env',
    proxy_id: 12345,
    rt: '1//06NumProxyRt_123456',
  })
  assert.equal(createNumProxy.status, 400)
  assert.equal(createNumProxy.body.error.code, 'gemini_invalid_proxy_id')
  assert.equal(hostCalls.length, 0, 'invalid proxy_id must fail before callHost(list)/auto-allocate')

  // 3. POST /:id/import rejects explicit invalid proxy_id fail-closed
  const importBadProxy = await run('POST', `${root}/environments/gemini-existing-1/import`, {
    proxy_id: 'bad proxy id!',
    rt: '1//06BadImportProxyRt_123456',
  })
  assert.equal(importBadProxy.status, 400)
  assert.equal(importBadProxy.body.error.code, 'gemini_invalid_proxy_id')

  // 4. POST /:id/import with raw_json onto existing bound proxy (even while status='fail') succeeds,
  //    routes through socks5h:// + domain_forward egress_options, and preserves existing egress IP, geo & platform
  envMap.get('gemini-existing-1').computer_profile.platform = 'linux'
  hostCalls.length = 0
  recordedIdentities.length = 0
  const importSameProxy = await run('POST', `${root}/environments/gemini-existing-1/import`, {
    raw_json: JSON.stringify({ rt: '1//06RawJsonSameProxy_123456', email: 'same@example.test' }),
  })
  assert.equal(importSameProxy.status, 200, JSON.stringify(importSameProxy.body))
  const importCreateCall = hostCalls.find((c) => c.op === 'create')
  assert.equal(importCreateCall.payload.proxy_id, 'px-bound-fail')
  assert.equal(importCreateCall.payload.proxy_url, 'socks5h://198.51.100.41:1080')
  assert.equal(importCreateCall.payload.egress_options?.domain_forward, true)
  assert.equal(importCreateCall.payload.oauth_account?.refresh_token, '1//06RawJsonSameProxy_123456')
  assert.equal(recordedIdentities[0].platform, 'linux')
  assert.equal(recordedIdentities[0].boundIp, '198.51.100.41')
  assert.equal(recordedIdentities[0].explicitGeo?.timezone, 'America/Chicago')
  const replacementId = importSameProxy.body.data.id

  // 4b. Failed POST /:id/import onto a new proxy_id must release pendingGeminiSeats (no seat leak!)
  envMap.delete(createTop.body.data.id)
  failNextCreate = true
  const importSeatFail = await run('POST', `${root}/environments/${replacementId}/import`, {
    proxy_id: 'px-alt-ok',
    rt: '1//06SeatFailRt_123456',
  })
  assert.equal(importSeatFail.status, 429)
  assert.equal(importSeatFail.body.error.code, 'gemini_quota_exhausted')
  // Immediately retrying onto the same bind_limit_gemini=1 proxy must succeed (seat was released)
  const importSeatRetry = await run('POST', `${root}/environments/${replacementId}/import`, {
    proxy_id: 'px-alt-ok',
    rt: '1//06SeatRetryRt_123456',
  })
  assert.equal(importSeatRetry.status, 200, JSON.stringify(importSeatRetry.body))
  const activeId = importSeatRetry.body.data.id
  // Restore px-bound-fail on activeId for steps 5-6
  envMap.get(activeId).proxy_id = 'px-bound-fail'
  envMap.get(activeId).computer_profile.egress.request_ip_address = '198.51.100.41'
  envMap.get(activeId).computer_profile.egress.bound_ip = '198.51.100.41'

  // 5. PUT /:id/authorization recognizes top-level rt alias and forwards proxy_url, egress_options & request_ip_address
  hostCalls.length = 0
  const reauthOk = await run('PUT', `${root}/environments/${activeId}/authorization`, {
    rt: '1//06TopLevelReauthRt_123456',
  })
  assert.equal(reauthOk.status, 200, JSON.stringify(reauthOk.body))
  const rtCall = hostCalls.find((c) => c.op === 'authorize-rt')
  assert.equal(rtCall.payload.proxy_id, 'px-bound-fail')
  assert.equal(rtCall.payload.proxy_url, 'socks5h://198.51.100.41:1080')
  assert.equal(rtCall.payload.egress_options?.domain_forward, true)
  assert.equal(rtCall.payload.request_ip_address, '198.51.100.41')
  assert.equal(rtCall.payload.oauth_account?.refresh_token, '1//06TopLevelReauthRt_123456')

  // 6. PUT /:id/authorization with optional proxy_id is atomic: zero pre-bind proxy-bind calls,
  //    passes previous_proxy_id + synced computer_profile directly to authorize-rt, leaves env untouched on 429,
  //    and releases pending seat so retry succeeds.
  hostCalls.length = 0
  syncedNetworks.length = 0
  failAuthorizeRt = true
  const reauthFail = await run('PUT', `${root}/environments/${activeId}/authorization`, {
    proxy_id: 'px-alt-ok',
    refreshToken: '1//06CamelReauthFail_123456',
  })
  assert.equal(reauthFail.status, 429)
  assert.equal(reauthFail.body.error.code, 'gemini_quota_exhausted')
  assert.equal(
    hostCalls.filter((c) => c.op === 'proxy-bind').length,
    0,
    'must not call destructive proxy-bind before authorize-rt validates RT',
  )
  const failedRtCall = hostCalls.find((c) => c.op === 'authorize-rt')
  assert.equal(failedRtCall.payload.previous_proxy_id, 'px-bound-fail')
  assert.equal(failedRtCall.payload.proxy_id, 'px-alt-ok')
  assert.equal(failedRtCall.payload.computer_profile?.egress?.geo?.timezone, 'America/New_York')
  assert.equal(envMap.get(activeId).proxy_id, 'px-bound-fail')
  assert.equal(envMap.get(activeId).account.email, 'reauthed@example.test')

  // Retry succeeds atomically and updates proxy_id + synced computer_profile
  failAuthorizeRt = false
  const reauthSwitchOk = await run('PUT', `${root}/environments/${activeId}/authorization`, {
    proxy_id: 'px-alt-ok',
    refreshToken: '1//06CamelReauthSwitchOk_123456',
  })
  assert.equal(reauthSwitchOk.status, 200, JSON.stringify(reauthSwitchOk.body))
  assert.equal(envMap.get(activeId).proxy_id, 'px-alt-ok')
  assert.equal(envMap.get(activeId).computer_profile.egress.geo.timezone, 'America/New_York')

  // 7. AFO mock handler parity: accepts top-level rt / raw_json and rejects invalid proxy_id fail-closed
  const mem = new Map()
  const mockStore = new GeminiMockStore({
    settings: {
      get: (k, fb = null) => (mem.has(k) ? structuredClone(mem.get(k)) : fb),
      set: (k, v) => {
        mem.set(k, structuredClone(v))
        return v
      },
    },
  })
  const mockPanel = createGeminiMockPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    mockStore,
    proxyPool: () => ({
      snapshot: () => ({ proxies: [proxies[1]] }),
      getProxyByIdWithAuth: (id) => (id === proxies[1].id ? proxies[1] : null),
    }),
  })
  const mockCreate = await mockPanel(
    {
      method: 'POST',
      pathname: `${root}/environments`,
      body: { name: 'mock-rt-env', rt: '1//06MockTopRt_123456', email: 'mock@example.test' },
    },
    response,
    `${root}/environments`,
  )
  assert.equal(mockCreate.status, 200, JSON.stringify(mockCreate.body))
  assert.equal(mockCreate.body.data.auth_state, 'authorized')
  const mockEnvId = mockCreate.body.data.id
  const mockReauth = await mockPanel(
    {
      method: 'PUT',
      pathname: `${root}/environments/${mockEnvId}/authorization`,
      body: { raw_json: JSON.stringify({ rt: '1//06MockReauthRt_654321', email: 'mock2@example.test' }) },
    },
    response,
    `${root}/environments/${mockEnvId}/authorization`,
  )
  assert.equal(mockReauth.status, 200, JSON.stringify(mockReauth.body))
  assert.equal(mockReauth.body.data.account.email, 'mock2@example.test')
  const mockBadProxy = await mockPanel(
    {
      method: 'POST',
      pathname: `${root}/environments/${mockEnvId}/import`,
      body: { proxy_id: 'bad proxy!', rt: '1//06MockBadProxy_123456' },
    },
    response,
    `${root}/environments/${mockEnvId}/import`,
  )
  assert.equal(mockBadProxy.status, 400)
  assert.equal(mockBadProxy.body.error.code, 'gemini_invalid_proxy_id')
})

test('PUT /:id/authorization proxy switch does not mutate on-disk computerDir on failure and commits on success', async () => {
  const realComputersDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-reauth-atomic-disk-'))
  try {
    const envId = 'gemini-disk-atomic-1'
    const envDir = path.join(realComputersDir, envId)
    const etcDir = path.join(envDir, 'system', 'etc')
    const dmiDir = path.join(envDir, 'system', 'dmi', 'id')
    fs.mkdirSync(etcDir, { recursive: true })
    fs.mkdirSync(dmiDir, { recursive: true })
    fs.writeFileSync(path.join(etcDir, 'hostname'), 'DESKTOP-DISK01\n', 'utf8')
    fs.writeFileSync(path.join(etcDir, 'machine-id'), `${'d'.repeat(32)}\n`, 'utf8')
    fs.writeFileSync(path.join(etcDir, 'timezone'), 'America/Chicago\n', 'utf8')
    fs.writeFileSync(path.join(dmiDir, 'product_name'), 'Latitude 5540\n', 'utf8')

    const initialProfile = {
      schema_version: 1,
      platform: 'windows',
      env_id: envId,
      seed_id: `${envId}:198.51.100.41:v1`,
      fingerprint_rev: 1,
      egress: {
        bound_ip: '198.51.100.41',
        request_ip_address: '198.51.100.41',
        geo: {
          country: 'United States',
          iso3166: 'US',
          region: 'Illinois',
          region_code: 'IL',
          city: 'Chicago',
          timezone: 'America/Chicago',
          locale: 'en-US',
          source: 'proxy_geo',
        },
      },
      device: {
        hostname: 'DESKTOP-DISK01',
        machine_id: 'd'.repeat(32),
        hardware_uuid: '11111111-1111-4111-8111-111111111111',
        installation_id: '22222222-2222-4222-8222-222222222222',
        timezone: 'America/Chicago',
        locale: 'en-US',
        posix_locale: 'en_US.UTF-8',
      },
      account: {},
      telemetry: { enabled: true },
    }
    const profilePath = path.join(envDir, 'computer-profile.json')
    fs.writeFileSync(profilePath, `${JSON.stringify(initialProfile, null, 2)}\n`, 'utf8')

    const proxies = [
      {
        id: 'px-old',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'socks5://198.51.100.41:1080',
        geo: {
          country: 'United States',
          iso3166: 'US',
          region: 'Illinois',
          city: 'Chicago',
          timezone: 'America/Chicago',
          ip: '198.51.100.41',
        },
      },
      {
        id: 'px-new',
        enabled: true,
        status: 'ok',
        owner_user_id: null,
        url: 'http://user:pass@198.51.100.88:8080',
        geo: {
          country: 'United States',
          iso3166: 'US',
          region: 'New York',
          city: 'New York',
          timezone: 'America/New_York',
          ip: '198.51.100.88',
        },
      },
      {
        id: 'px-dead',
        enabled: true,
        status: 'dead',
        owner_user_id: null,
        url: 'socks5://198.51.100.99:1080',
      },
    ]

    let envState = {
      id: envId,
      name: 'Disk Atomic Env',
      proxy_id: 'px-old',
      auth_state: 'reauth_required',
      auth_method: 'oauth',
      computer_profile: structuredClone(initialProfile),
      account: { state: 'reauth_required', email: 'old@example.test' },
    }
    let failNextAuthorizeRt = true
    const sentPayloads = []
    const response = { setHeader() {} }
    const panel = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      computersDir: realComputersDir,
      identityFactory: {
        createUnifiedComputerIdentity: (params) => ({
          profile: {
            schema_version: 1,
            platform: params.platform || 'windows',
            env_id: params.envId,
            egress: {
              bound_ip: params.boundIp || null,
              request_ip_address: params.requestIp || null,
              geo: params.proxyGeo || null,
            },
            device: { installation_id: '33333333-3333-4333-8333-333333333333' },
          },
          systemFiles: {
            hostname: 'DESKTOP-WIN01',
            timezone: params.proxyGeo?.timezone || 'America/New_York',
          },
        }),
      },
      proxyPool: () => ({
        snapshot: () => ({ proxies, config: { bind_limit_gemini: 2 } }),
        getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
      }),
      callHost: async (op, payload) => {
        sentPayloads.push({ op, payload })
        if (op === 'list') return { payload_state: 'installed', environments: [envState] }
        if (op === 'get') return envState
        if (op === 'complete') return { ...envState, auth_state: 'authorized' }
        if (op === 'create') {
          return {
            id: payload.id || 'gemini-created-win-1',
            name: payload.name,
            proxy_id: payload.proxy_id,
            auth_method: 'oauth',
            auth_state: 'authorized',
            computer_profile: payload.computer_profile,
            account: { state: 'ok', email: 'win-create@example.test' },
          }
        }
        if (op === 'authorize-rt') {
          if (failNextAuthorizeRt) {
            throw Object.assign(new Error('429 rate limited'), { code: 'gemini_quota_exhausted', status: 429 })
          }
          envState = {
            ...envState,
            proxy_id: payload.proxy_id,
            computer_profile: payload.computer_profile || envState.computer_profile,
            auth_state: 'authorized',
            account: { state: 'ok', email: 'switched@example.test' },
          }
          return envState
        }
        return {}
      },
    })
    const run = (method, pathname, body) => panel({ method, pathname, body }, response, pathname)

    // 1. Failed authorize-rt (429) sends target computer_profile + read-only system_files (with dmi & new tz),
    //    but MUST NOT mutate computer-profile.json or system/etc/timezone on disk!
    const failed = await run('PUT', `${root}/environments/${envId}/authorization`, {
      proxy_id: 'px-new',
      rt: '1//06DiskAtomicFailRt_123456',
    })
    assert.equal(failed.status, 429)
    assert.equal(failed.body.error.code, 'gemini_quota_exhausted')
    const rtPayload = sentPayloads.find((c) => c.op === 'authorize-rt')?.payload
    assert.equal(rtPayload.computer_profile?.egress?.request_ip_address, '198.51.100.88')
    assert.equal(rtPayload.computer_profile?.egress?.geo?.timezone, 'America/New_York')
    assert.equal(rtPayload.system_files?.timezone, 'America/New_York')
    assert.equal(rtPayload.system_files?.dmi?.product_name, 'Latitude 5540')

    const diskProfileAfterFail = JSON.parse(fs.readFileSync(profilePath, 'utf8'))
    assert.equal(diskProfileAfterFail.egress.request_ip_address, '198.51.100.41')
    assert.equal(diskProfileAfterFail.egress.geo.timezone, 'America/Chicago')
    assert.equal(fs.readFileSync(path.join(etcDir, 'timezone'), 'utf8').trim(), 'America/Chicago')

    // 2. Subsequent successful authorize-rt DOES commit the new IP/geo/timezone to disk!
    failNextAuthorizeRt = false
    const succeeded = await run('PUT', `${root}/environments/${envId}/authorization`, {
      proxy_id: 'px-new',
      rt: '1//06DiskAtomicOkRt_123456',
    })
    assert.equal(succeeded.status, 200, JSON.stringify(succeeded.body))
    const diskProfileAfterOk = JSON.parse(fs.readFileSync(profilePath, 'utf8'))
    assert.equal(diskProfileAfterOk.egress.request_ip_address, '198.51.100.88')
    assert.equal(diskProfileAfterOk.egress.geo.timezone, 'America/New_York')
    assert.equal(diskProfileAfterOk.device.installation_id, initialProfile.device.installation_id)
    assert.equal(fs.readFileSync(path.join(etcDir, 'timezone'), 'utf8').trim(), 'America/New_York')

    // 3. Terminal login ticket fails closed when bound proxy is dead, and old POST /authorization is retired
    envState = { ...envState, proxy_id: 'px-dead' }
    const deadTerm = createGeminiTerminal({
      proxyPool: () => ({
        snapshot: () => ({ proxies: Object.values(proxies) }),
        getProxyByIdWithAuth: (id) => (proxies[id]?.status === 'ok' ? { url: proxies[id].url } : null),
      }),
      callHost: async () => envState,
    })
    await assert.rejects(() => deadTerm.issueTicket(envId, { login: true }), { code: 'gemini_proxy_unavailable' })
    await deadTerm.close()
    assert.equal((await run('POST', `${root}/environments/${envId}/authorization`)).status, 404)

    // 4. PUT /:id/authorization is now exclusively RT/JSON reauth and rejects blank raw_json/refresh_token
    envState = { ...envState, proxy_id: 'px-new' }
    const blankRt = await run('PUT', `${root}/environments/${envId}/authorization`, {
      attempt_id: 'a1b2c3d4e5f60718',
      code: '4/0AX4XfWhCodeExchangeTest12345',
      raw_json: '',
      refresh_token: '   ',
    })
    assert.equal(blankRt.status, 400, JSON.stringify(blankRt.body))
    assert.equal(blankRt.body.error.code, 'gemini_oauth_import_invalid')

    // 5. POST /environments with top-level platform='windows' + refresh_token succeeds (OS platform
    //    does NOT collide with provider filtering) and builds a Windows profile.
    const winCreate = await run('POST', `${root}/environments`, {
      name: 'Win TopLevel RT',
      proxy_id: 'px-new',
      platform: 'windows',
      refresh_token: '1//06WinCreateTopLevelRt_123456',
    })
    assert.equal(winCreate.status, 200, JSON.stringify(winCreate.body))
    const createPayload = sentPayloads.find((c) => c.op === 'create')?.payload
    assert.equal(createPayload?.oauth_account?.refresh_token, '1//06WinCreateTopLevelRt_123456')
    assert.equal(createPayload?.computer_profile?.platform, 'windows')

    // 6. PUT /:id/proxy does NOT mutate on-disk computerDir when host proxy-bind fails, and commits on success!
    let failProxyBind = true
    const panelProxyAtomic = createGeminiPanelHandler({
      json: (_res, status, body) => ({ status, body }),
      readBody: async (req) => req.body,
      computersDir: realComputersDir,
      proxyPool: () => ({
        snapshot: () => ({ proxies, config: { bind_limit_gemini: 2 } }),
        getProxyByIdWithAuth: (id) => proxies.find((p) => p.id === id) || null,
      }),
      callHost: async (op, payload) => {
        if (op === 'list') return { payload_state: 'installed', environments: [envState] }
        if (op === 'get') return envState
        if (op === 'proxy-bind') {
          if (failProxyBind) {
            throw Object.assign(new Error('busy'), { code: 'gemini_operation_busy', status: 409 })
          }
          envState = {
            ...envState,
            proxy_id: payload.proxy_id,
            computer_profile: payload.computer_profile || envState.computer_profile,
          }
          return envState
        }
        return {}
      },
    })
    const runProxyAtomic = (method, pathname, body) => panelProxyAtomic({ method, pathname, body }, response, pathname)
    const failedBind = await runProxyAtomic('PUT', `${root}/environments/${envId}/proxy`, { proxy_id: 'px-old' })
    assert.equal(failedBind.status, 409)
    // Disk must still hold px-new (America/New_York), NOT px-old (America/Chicago)
    assert.equal(JSON.parse(fs.readFileSync(profilePath, 'utf8')).egress.geo.timezone, 'America/New_York')
    assert.equal(fs.readFileSync(path.join(etcDir, 'timezone'), 'utf8').trim(), 'America/New_York')

    failProxyBind = false
    const okBind = await runProxyAtomic('PUT', `${root}/environments/${envId}/proxy`, { proxy_id: 'px-old' })
    assert.equal(okBind.status, 200, JSON.stringify(okBind.body))
    assert.equal(JSON.parse(fs.readFileSync(profilePath, 'utf8')).egress.geo.timezone, 'America/Chicago')
    assert.equal(fs.readFileSync(path.join(etcDir, 'timezone'), 'utf8').trim(), 'America/Chicago')
  } finally {
    fs.rmSync(realComputersDir, { recursive: true, force: true })
  }
})

test('GET /environments/:id/package exports stateless v2 for OAuth, API Key, and unverified envs (admin only)', async (t) => {
  const cDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-pkg-exp-'))
  t.after(() => fs.rmSync(cDir, { recursive: true, force: true }))
  const envId = 'gemini-aabbccddeeff001122334455'
  const envComp = path.join(cDir, envId)
  fs.mkdirSync(path.join(envComp, 'system', 'etc'), { recursive: true })
  fs.mkdirSync(path.join(envComp, 'system', 'dmi', 'id'), { recursive: true })
  fs.writeFileSync(
    path.join(envComp, 'computer-profile.json'),
    JSON.stringify({
      schema_version: 1,
      provider: 'gemini',
      platform: 'windows',
      env_id: envId,
      seed_id: `${envId}:198.51.100.9:v1`,
      egress: { bound_ip: '198.51.100.9', request_ip_address: '198.51.100.9', geo: { timezone: 'America/New_York' } },
      device: {
        hostname: 'DESKTOP-GEM01',
        installation_id: '11111111-2222-4333-8444-555555555555',
        machine_id: 'a'.repeat(32),
      },
    }),
  )
  fs.writeFileSync(path.join(envComp, 'identity.json'), JSON.stringify({ vm_id: envId, hostname: 'DESKTOP-GEM01' }))
  fs.writeFileSync(path.join(envComp, 'system', 'etc', 'hostname'), 'DESKTOP-GEM01\n')
  fs.writeFileSync(path.join(envComp, 'system', 'dmi', 'id', 'product_name'), 'ThinkPad X1\n')

  const headers = {}
  const makeRes = () => ({
    setHeader(k, v) {
      headers[k.toLowerCase()] = v
    },
  })
  let mode = 'oauth'
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    computersDir: cDir,
    proxyPool: () => ({
      snapshot: () => ({ proxies: [] }),
      getProxyByIdWithAuth: () => ({
        id: 'px-gem-1',
        scheme: 'http',
        host: '198.51.100.9',
        port: 8080,
        username: 'gu',
        password: 'gp',
        label: 'gem-exit',
        domain_forward: true,
        dns_disable_svcb_https: true,
      }),
      labelOf: () => 'gem-exit',
    }),
    callHost: (op) => {
      if (op === 'get') {
        return {
          id: envId,
          name: 'g-01',
          proxy_id: 'px-gem-1',
          auth_method: mode === 'api_key' ? 'api_key' : 'oauth',
          auth_state: mode === 'unverified' ? 'unverified' : 'authorized',
          max_concurrency: 5,
          account: { email: 'gem@example.com', project_id: 'proj-gem' },
        }
      }
      if (op === 'credential-json') {
        if (mode === 'unverified') {
          const err = new Error('not found')
          err.code = 'gemini_credential_not_found'
          throw err
        }
        if (mode === 'api_key') {
          return { id: envId, auth_method: 'api_key', format: 'api_key', api_key: 'AIzaSyExportedKey123456789' }
        }
        return {
          id: envId,
          auth_method: 'oauth',
          format: 'oauth_import',
          has_refresh_token: true,
          credential: {
            email: 'gem@example.com',
            refresh_token: '1//06ExportedRefreshToken_abc',
            project_id: 'proj-gem',
            oauth_client_id: 'client-123.apps.googleusercontent.com',
            tos_accepted: true,
          },
        }
      }
      return {}
    },
  })

  // Non-admin rejected with 403
  const denied = await panel({ method: 'GET', panelRole: 'user' }, makeRes(), `${root}/environments/${envId}/package`)
  assert.equal(denied.status, 403)

  // OAuth export
  const rOauth = await panel({ method: 'GET', panelRole: 'admin' }, makeRes(), `${root}/environments/${envId}/package`)
  assert.equal(rOauth.status, 200)
  assert.equal(headers['cache-control'], 'no-store')
  assert.equal(headers['x-content-type-options'], 'nosniff')
  const pkg = rOauth.body.data
  assert.equal(pkg.type, 'vm2api-vm-package')
  assert.equal(pkg.version, 2)
  assert.equal(pkg.stateless, true)
  assert.equal(pkg.vm.id, undefined)
  assert.equal(pkg.vm.name, null) // auto slot code g-01 stripped
  assert.equal(pkg.vm.platform, 'gemini')
  assert.equal(pkg.proxy.id, undefined)
  assert.equal(pkg.proxy.kind, 'http')
  assert.equal(pkg.proxy.password, 'gp')
  assert.equal(pkg.proxy.domain_forward, true)
  assert.equal(pkg.environment.computer_profile.env_id, undefined)
  assert.equal(pkg.environment.computer_profile.seed_id, undefined)
  assert.equal(pkg.environment.computer_profile.device.installation_id, '11111111-2222-4333-8444-555555555555')
  assert.equal(pkg.environment.identity_json.vm_id, undefined)
  assert.equal(pkg.environment.system_files.dmi.product_name, 'ThinkPad X1')
  assert.equal(pkg.credential.auth_method, 'oauth')
  assert.equal(pkg.credential.data.refresh_token, '1//06ExportedRefreshToken_abc')

  // API Key export
  mode = 'api_key'
  const rKey = await panel({ method: 'GET', panelRole: 'admin' }, makeRes(), `${root}/environments/${envId}/package`)
  assert.equal(rKey.status, 200)
  assert.equal(rKey.body.data.credential.auth_method, 'api_key')
  assert.equal(rKey.body.data.credential.api_key, 'AIzaSyExportedKey123456789')

  // Unverified export tolerates missing credential
  mode = 'unverified'
  const rUnv = await panel({ method: 'GET', panelRole: 'admin' }, makeRes(), `${root}/environments/${envId}/package`)
  assert.equal(rUnv.status, 200)
  assert.equal(rUnv.body.data.credential, null)
})

test('POST /package restores Gemini fingerprint, inline proxy, sequential g-01/g-02, overrides, and rolls back on failure', async (t) => {
  const cDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-pkg-imp-'))
  t.after(() => fs.rmSync(cDir, { recursive: true, force: true }))
  const { db, close } = await openTestDatabase({ prefix: 'gem_pkg_imp' })
  const pool = new ProxyPool({ db })
  pool.detectGeo = async (pid) => {
    const row = pool.getProxyByIdWithAuth(pid)
    return {
      ok: true,
      geo: {
        ip: row?.host || '198.51.100.21',
        timezone: 'America/Los_Angeles',
        country: 'US',
        country_code: 'US',
      },
    }
  }
  t.after(async () => {
    pool.stopScheduler()
    await close()
  })

  let seq = 0
  const slots = new Map()
  const slotRegistry = {
    ensureSlot({ rawId }) {
      if (!slots.has(rawId)) {
        seq += 1
        slots.set(rawId, { slot_code: `g-${String(seq).padStart(2, '0')}`, slot_seq: seq })
      }
      return slots.get(rawId)
    },
    resolveSlotIdentity: (rawId) => slots.get(rawId) || null,
    syncSlotMetadata() {},
  }

  const hostCreates = []
  let failCreate = false
  const envs = []
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    computersDir: cDir,
    proxyPool: () => pool,
    slotRegistry,
    callHost: (op, payload) => {
      if (op === 'list') return { environments: envs }
      if (op === 'create') {
        if (failCreate) {
          const err = new Error('boom')
          err.code = 'gemini_egress_setup_failed'
          err.status = 503
          throw err
        }
        hostCreates.push(payload)
        const env = {
          id: payload.id,
          name: payload.name,
          proxy_id: payload.proxy_id,
          auth_method: payload.auth_method || 'oauth',
          auth_state: payload.oauth_account || payload.api_key ? 'authorized' : 'unverified',
          computer_profile: payload.computer_profile,
          account: { email: payload.oauth_account?.principal_email || null },
        }
        envs.push(env)
        return env
      }
      return {}
    },
  })

  const makeGemPkg = (hostIp) => ({
    type: 'vm2api-vm-package',
    version: 2,
    stateless: true,
    vm: {
      name: null,
      platform: 'gemini',
      family: 'gemini',
      auth_method: 'oauth',
      max_concurrency: 4,
      schedulable: true,
      policy: { weight: 3, schedule_level: 2 },
    },
    account: {
      email: 'import@gmail.com',
      principal_email: 'import@gmail.com',
      oauth_client_id: 'cid-1.apps.googleusercontent.com',
      tos_accepted: true,
    },
    proxy: {
      kind: 'socks5',
      host: hostIp,
      port: 1080,
      username: 'u',
      password: 'p',
      label: 'inline-gem',
      domain_forward: true,
      dns_disable_svcb_https: true,
    },
    environment: {
      runtime_type: 'host',
      computer_profile: {
        schema_version: 1,
        provider: 'gemini',
        platform: 'windows',
        egress: { bound_ip: '203.0.113.5', geo: { timezone: 'America/Los_Angeles', locale: 'en-US' } },
        device: {
          hostname: 'DESKTOP-ORIG',
          installation_id: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee',
          machine_id: 'f'.repeat(32),
        },
      },
      system_files: {
        hostname: 'DESKTOP-ORIG',
        machine_id: 'f'.repeat(32),
        dmi: { product_name: 'XPS 15' },
      },
    },
    credential: {
      platform: 'gemini',
      auth_method: 'oauth',
      data: {
        email: 'import@gmail.com',
        refresh_token: '1//06ImportGemToken_12345',
      },
    },
  })

  const r1 = await panel(
    { method: 'POST', panelRole: 'admin', body: makeGemPkg('198.51.100.21') },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(r1.status, 201, JSON.stringify(r1.body))
  assert.equal(r1.body.data.platform, 'gemini')
  assert.equal(r1.body.data.fingerprint_preserved, true)
  assert.equal(r1.body.data.proxy_created, true)
  assert.equal(r1.body.data.environment.slot_code, 'g-01')
  assert.equal(hostCreates[0].computer_profile.device.installation_id, 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee')
  assert.equal(hostCreates[0].system_files.dmi.product_name, 'XPS 15')
  assert.equal(hostCreates[0].oauth_account.oauth_client_id, 'cid-1.apps.googleusercontent.com')
  assert.equal(hostCreates[0].oauth_account.tos_accepted, true)
  assert.deepEqual(hostCreates[0].egress_options, { domain_forward: true, dns_empty_types: [64, 65] })

  // Second import with proxy_id override assigns sequential g-02
  const overridePx = pool.ensureSocks({ scheme: 'http', host: '198.51.100.22', port: 8080 })
  const r2 = await panel(
    {
      method: 'POST',
      panelRole: 'admin',
      body: { package: { ...makeGemPkg('198.51.100.21'), proxy: null }, proxy_id: overridePx.proxy.id },
    },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(r2.status, 201, JSON.stringify(r2.body))
  assert.equal(r2.body.data.environment.slot_code, 'g-02')
  assert.equal(r2.body.data.proxy_created, false)

  // Anti-cases: loopback & local proxy rejected without leaking proxy rows
  const countBefore = pool.snapshot().proxies.length
  const rLoop = await panel(
    { method: 'POST', panelRole: 'admin', body: makeGemPkg('127.0.0.1') },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rLoop.status, 400)
  assert.equal(pool.snapshot().proxies.length, countBefore)

  const rLocal = await panel(
    { method: 'POST', panelRole: 'admin', body: { ...makeGemPkg('198.51.100.23'), proxy: { kind: 'local' } } },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rLocal.status, 400)

  // Rollback computerDir & created proxy when callHost('create') fails
  const dirsBefore = fs.readdirSync(cDir)
  failCreate = true
  const rFail = await panel(
    { method: 'POST', panelRole: 'admin', body: makeGemPkg('198.51.100.29') },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rFail.status, 503)
  assert.deepEqual(fs.readdirSync(cDir), dirsBefore)
  assert.equal(pool.snapshot().proxies.length, countBefore)

  // auto_allocate_proxy: true overrides inline proxy and picks a free pool row (sequential g-03)
  failCreate = false
  const autoPx = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.44', port: 1080 })
  pool.update(autoPx.proxy.id, {
    geo_ip: '198.51.100.44',
    geo_timezone: 'America/New_York',
    geo_country: 'US',
    geo_country_code: 'US',
  })
  const countBeforeAuto = pool.snapshot().proxies.length
  const rAuto = await panel(
    {
      method: 'POST',
      panelRole: 'admin',
      body: {
        package: {
          ...makeGemPkg('198.51.100.99'),
          vm: { ...makeGemPkg('198.51.100.99').vm, name: 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb' },
        },
        auto_allocate_proxy: true,
      },
    },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rAuto.status, 201, JSON.stringify(rAuto.body))
  assert.equal(rAuto.body.data.proxy_created, false)
  assert.equal(rAuto.body.data.environment.proxy_id, autoPx.proxy.id)
  assert.equal(rAuto.body.data.environment.slot_code, 'g-03')
  assert.equal(rAuto.body.data.environment.name, 'g-03')
  assert.equal(pool.snapshot().proxies.length, countBeforeAuto)

  // Explicit proxy_id / auto_allocate_proxy skips invalid/local package.proxy; unoverridden envelope fails closed
  const rBadEnvNoOverride = await panel(
    {
      method: 'POST',
      panelRole: 'admin',
      body: { package: { ...makeGemPkg('198.51.100.21'), proxy: { kind: 'ftp', host: 'bad' } } },
    },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rBadEnvNoOverride.status, 400)

  const overridePx2 = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.45', port: 1080 })
  const rOverrideLocal = await panel(
    {
      method: 'POST',
      panelRole: 'admin',
      body: {
        package: { ...makeGemPkg('198.51.100.21'), proxy: { kind: 'local' } },
        proxy_id: overridePx2.proxy.id,
      },
    },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rOverrideLocal.status, 201, JSON.stringify(rOverrideLocal.body))
  assert.equal(rOverrideLocal.body.data.environment.proxy_id, overridePx2.proxy.id)

  const autoPx2 = pool.ensureSocks({ scheme: 'socks5', host: '198.51.100.46', port: 1080 })
  pool.update(autoPx2.proxy.id, { geo_ip: '198.51.100.46', geo_timezone: 'America/Los_Angeles' })
  const rAutoBadProxy = await panel(
    {
      method: 'POST',
      panelRole: 'admin',
      body: {
        package: { ...makeGemPkg('198.51.100.21'), proxy: { kind: 'ftp', host: 'bad', port: -1 } },
        auto_allocate_proxy: true,
      },
    },
    { setHeader() {} },
    `${root}/package`,
  )
  assert.equal(rAutoBadProxy.status, 201, JSON.stringify(rAutoBadProxy.body))
  assert.equal(rAutoBadProxy.body.data.environment.proxy_id, autoPx2.proxy.id)
})

async function authorizeThroughProxy(proxyFlags) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-gemini-dnsfwd-'))
  const sockPath = path.join(tmpDir, 'control.sock')
  const seen = []
  const server = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      let body = {}
      try {
        body = JSON.parse(Buffer.concat(chunks).toString() || '{}')
      } catch {}
      seen.push({ op: req.url.replace(/^\//, ''), body })
      res.writeHead(200, { 'Content-Type': 'application/json' })
      if (req.url === '/terminal-start') {
        res.end(JSON.stringify({ ok: true }))
        return
      }
      if (req.url === '/terminal-io') {
        res.end(JSON.stringify({ data: '', closed: true }))
        return
      }
      if (req.url === '/terminal-stop') {
        res.end(JSON.stringify({}))
        return
      }
      res.end(JSON.stringify({ ...baseEnv, id: 'gemini-dns-only', proxy_id: 'px-dns-only', name: 'dns-only' }))
    })
  })
  await new Promise((resolve) => server.listen(sockPath, resolve))
  const prevSock = process.env.KIN_GEMINI_HOST_SOCKET
  process.env.KIN_GEMINI_HOST_SOCKET = sockPath
  try {
    const proxyDef = {
      id: 'px-dns-only',
      enabled: true,
      status: 'ok',
      owner_user_id: null,
      url: 'socks5://user:pass@203.0.113.10:1080',
      domain_forward: false,
      dns_disable_svcb_https: true,
      ...proxyFlags,
    }
    const term = createGeminiTerminal({
      proxyPool: () => ({
        snapshot: () => ({ proxies: [proxyDef] }),
        getProxyByIdWithAuth: (id) => (id === proxyDef.id ? proxyDef : null),
      }),
      callHost: callGeminiHost,
    })
    const issued = await term.issueTicket('gemini-dns-only', { login: true })
    assert.equal(issued.login, true)
    const wsServer = http.createServer()
    wsServer.on('upgrade', (req, socket, head) => {
      if (!term.handleUpgrade(req, socket, head)) socket.destroy()
    })
    await new Promise((resolve) => wsServer.listen(0, '127.0.0.1', resolve))
    try {
      const ws = new WebSocket(
        `ws://127.0.0.1:${wsServer.address().port}/api/panel/gemini/environments/gemini-dns-only/terminal/ws?ticket=${issued.ticket}&cols=80&rows=24`,
      )
      await new Promise((resolve, reject) => {
        ws.on('close', resolve)
        ws.on('error', reject)
      })
    } finally {
      await term.close()
      await new Promise((resolve) => wsServer.close(resolve))
    }

    return seen.find((c) => c.op === 'terminal-start')
  } finally {
    if (prevSock === undefined) delete process.env.KIN_GEMINI_HOST_SOCKET
    else process.env.KIN_GEMINI_HOST_SOCKET = prevSock
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(tmpDir, { recursive: true, force: true })
  }
}

test('authorize forces domain_forward when the proxy asks for DNS overrides', async () => {
  // The host rejects dns_empty_types / dns_upstream without domain_forward (503,
  // surfaced as gemini_authorization_unavailable), and every proxy row with
  // dns_disable_svcb_https=true contributes dns_empty_types, so authorize has to
  // promote domain_forward even when the row itself has it off.
  const authCall = await authorizeThroughProxy({})
  assert.deepEqual(authCall.body.egress_options, {
    domain_forward: true,
    dns_empty_types: [64, 65],
  })
})

test('authorize leaves a proxy without any DNS override alone, and keeps an explicit domain_forward', async () => {
  const plain = await authorizeThroughProxy({ dns_disable_svcb_https: false })
  assert.equal(plain.body.egress_options, undefined, 'no DNS override means domain_forward is not forced on')
  const forwarded = await authorizeThroughProxy({ dns_disable_svcb_https: false, domain_forward: true })
  assert.deepEqual(forwarded.body.egress_options, { domain_forward: true })
})
