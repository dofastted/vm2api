import test from 'node:test'
import assert from 'node:assert/strict'
import { isBindWildcardHost, resolvePublicBaseUrl, resolvePublicHost, loadConfig } from '../../src/lib/core/config.mjs'

test('isBindWildcardHost rejects listen wildcards', () => {
  assert.equal(isBindWildcardHost('0.0.0.0'), true)
  assert.equal(isBindWildcardHost('::'), true)
  assert.equal(isBindWildcardHost('[::]'), true)
  assert.equal(isBindWildcardHost('127.0.0.1'), false)
  assert.equal(isBindWildcardHost('api.example.com'), false)
})

test('HOST=0.0.0.0 without PUBLIC_* does not yield 0.0.0.0 base_url', () => {
  const env = {
    HOST: '0.0.0.0',
    PORT: '8787',
  }
  assert.equal(resolvePublicHost(env), null)
  assert.equal(resolvePublicBaseUrl(env, 8787), null)
})

test('PUBLIC_BASE_URL wins and strips trailing slash', () => {
  const env = {
    HOST: '0.0.0.0',
    PUBLIC_BASE_URL: 'https://gateway.example/',
  }
  assert.equal(resolvePublicBaseUrl(env, 8787), 'https://gateway.example')
})

test('PUBLIC_HOST builds http URL with port; https omits default port suffix', () => {
  const env = { HOST: '0.0.0.0', PUBLIC_HOST: '127.0.0.1', PORT: '8787' }
  assert.equal(resolvePublicHost(env), '127.0.0.1')
  assert.equal(resolvePublicBaseUrl(env, 8787), 'http://127.0.0.1:8787')

  const tls = { ...env, PUBLIC_SCHEME: 'https', PUBLIC_HOST: 'gateway.example' }
  assert.equal(resolvePublicBaseUrl(tls, 8787), 'https://gateway.example')
})

test('loadConfig keeps bind host separate from public base_url', () => {
  const saved = {
    VM2API_API_KEY: process.env.VM2API_API_KEY,
    KIN_API_KEY: process.env.KIN_API_KEY,
    HOST: process.env.HOST,
    PUBLIC_HOST: process.env.PUBLIC_HOST,
    PUBLIC_BASE_URL: process.env.PUBLIC_BASE_URL,
    PUBLIC_SCHEME: process.env.PUBLIC_SCHEME,
    PORT: process.env.PORT,
  }
  try {
    process.env.VM2API_API_KEY = 'unit-test-public-url-key'
    delete process.env.KIN_API_KEY
    process.env.HOST = '0.0.0.0'
    process.env.PORT = '8787'
    delete process.env.PUBLIC_HOST
    delete process.env.PUBLIC_BASE_URL
    delete process.env.PUBLIC_SCHEME
    const cfg = loadConfig()
    assert.equal(cfg.host, '0.0.0.0')
    assert.equal(cfg.public_host, null)
    assert.equal(cfg.base_url, null)
  } finally {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
  }
})

test('embedded mode uses KIN_GATEWAY_LISTEN_PORT for public base_url instead of internal PORT', () => {
  const embeddedEnv = {
    KIN_GATEWAY_EMBEDDED: '1',
    KIN_GATEWAY_LISTEN_PORT: '8787',
    HOST: '127.0.0.1',
    PORT: '8788',
    PUBLIC_HOST: 'gateway.example',
    PUBLIC_SCHEME: 'http',
  }
  assert.equal(resolvePublicBaseUrl(embeddedEnv), 'http://gateway.example:8787')

  const saved = {
    VM2API_API_KEY: process.env.VM2API_API_KEY,
    KIN_GATEWAY_EMBEDDED: process.env.KIN_GATEWAY_EMBEDDED,
    KIN_GATEWAY_LISTEN_PORT: process.env.KIN_GATEWAY_LISTEN_PORT,
    HOST: process.env.HOST,
    PORT: process.env.PORT,
    PUBLIC_HOST: process.env.PUBLIC_HOST,
    PUBLIC_BASE_URL: process.env.PUBLIC_BASE_URL,
    PUBLIC_SCHEME: process.env.PUBLIC_SCHEME,
  }
  try {
    process.env.VM2API_API_KEY = 'unit-test-embedded-public-url-key'
    process.env.KIN_GATEWAY_EMBEDDED = '1'
    process.env.KIN_GATEWAY_LISTEN_PORT = '8787'
    process.env.HOST = '127.0.0.1'
    process.env.PORT = '8788'
    process.env.PUBLIC_HOST = 'gateway.example'
    process.env.PUBLIC_SCHEME = 'http'
    delete process.env.PUBLIC_BASE_URL
    const cfg = loadConfig()
    assert.equal(cfg.port, 8788)
    assert.equal(cfg.base_url, 'http://gateway.example:8787')
  } finally {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
  }
})
