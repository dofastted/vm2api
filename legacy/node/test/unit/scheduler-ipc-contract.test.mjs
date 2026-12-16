import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const contract = JSON.parse(fs.readFileSync(path.join(here, '../../../../contracts/scheduler-ipc.json'), 'utf8'))
const CLIENT_FILES = ['src/lib/transport/scheduler-client.mjs', 'src/lib/cache/index.mjs']

/** Source of the files that talk to the scheduler socket, without whole-line comments. */
function clientSource() {
  return CLIENT_FILES.map((rel) => fs.readFileSync(path.join(here, '../..', rel), 'utf8'))
    .join('\n')
    .split('\n')
    .filter((line) => !/^\s*(\/\/|\/\*|\*)/.test(line))
    .join('\n')
}

/** Every `/internal/v1/...` path literal the client files contain (query strings and ${} cut off). */
export function literalPaths(source) {
  return new Set(
    [...source.matchAll(/'(\/internal\/v1\/[a-z0-9/_-]+)|`(\/internal\/v1\/[a-z0-9/_-]+)/g)].map((m) => m[1] || m[2]),
  )
}

/**
 * `METHOD path` for every call the client files make, from the shapes they use:
 * `#requestWithReconnect('POST', '/internal/v1/...'` / `#rawRequest(...)`, `http.request({ path: '/internal/v1/...', method: 'POST' })`
 * (either order), and the event stream, which builds its path in a template literal and
 * connects with `#buildConnectionOptions(endpointPath, 'GET', ...)`.
 */
export function methodPaths(source) {
  const out = new Set()
  for (const m of source.matchAll(
    /#(?:requestWithReconnect|rawRequest)\(\s*'([A-Z]+)',\s*'(\/internal\/v1\/[a-z0-9/_-]+)'/g,
  ))
    out.add(`${m[1]} ${m[2]}`)
  for (const m of source.matchAll(/path:\s*'(\/internal\/v1\/[a-z0-9/_-]+)',\s*method:\s*'([A-Z]+)'/g))
    out.add(`${m[2]} ${m[1]}`)
  for (const m of source.matchAll(/method:\s*'([A-Z]+)',\s*path:\s*'(\/internal\/v1\/[a-z0-9/_-]+)'/g))
    out.add(`${m[1]} ${m[2]}`)
  const events = source.match(
    /endpointPath = `(\/internal\/v1\/events)\$\{qs\}`[\s\S]*?#buildConnectionOptions\(endpointPath, '([A-Z]+)'/,
  )
  if (events) out.add(`${events[2]} ${events[1]}`)
  return out
}

test('every internal path the Node client files use is in the manifest', () => {
  const declared = new Set(contract.endpoints.map((e) => e.path))
  const unknown = [...literalPaths(clientSource())].filter((p) => !declared.has(p))
  assert.deepEqual(unknown, [], 'a path the client calls that contracts/scheduler-ipc.json does not declare')
})

test('node_client in the manifest says exactly which method+path pairs the Node client files call', () => {
  const used = [...methodPaths(clientSource())].sort()
  const said = contract.endpoints
    .filter((e) => e.node_client)
    .map((e) => `${e.method} ${e.path}`)
    .sort()
  assert.deepEqual(used, said)
  assert.ok(said.length >= 15, `only ${said.length} endpoints marked as used by Node`)
})

test('the scanners see what they claim to see', () => {
  const src = `
    // '/internal/v1/commented/out'
    this.#rawRequest('GET', '/internal/v1/health', null)
    await this.#requestWithReconnect(
      'POST', '/internal/v1/schedule/acquire', body)
    const endpointPath = \`/internal/v1/events\${qs}\`
  `
  assert.deepEqual(
    [
      ...literalPaths(
        src
          .split('\n')
          .filter((l) => !/^\s*\/\//.test(l))
          .join('\n'),
      ),
    ].sort(),
    ['/internal/v1/events', '/internal/v1/health', '/internal/v1/schedule/acquire'],
  )
  const forms = `
    this.#rawRequest('GET', '/internal/v1/health', null)
    await this.#requestWithReconnect(
      'POST', '/internal/v1/schedule/acquire', body)
    http.request({ socketPath, path: '/internal/v1/cache/invalidate', method: 'POST', headers })
    http.request({ socketPath, method: 'DELETE', path: '/internal/v1/sticky' })
    const endpointPath = \`/internal/v1/events\${qs}\`
    reqOpts = this.#buildConnectionOptions(endpointPath, 'GET', headers, {})
  `
  assert.deepEqual([...methodPaths(forms)].sort(), [
    'DELETE /internal/v1/sticky',
    'GET /internal/v1/events',
    'GET /internal/v1/health',
    'POST /internal/v1/cache/invalidate',
    'POST /internal/v1/schedule/acquire',
  ])
})
