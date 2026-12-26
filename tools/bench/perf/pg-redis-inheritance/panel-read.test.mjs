import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

function handler(path, name) {
  const file = new URL('../../../../crates/control-plane/' + path, import.meta.url)
  const source = readFileSync(file, 'utf8')
  const offset = source.indexOf('async fn ' + name + '(')
  assert.ok(offset >= 0)
  return source.slice(offset).split(/\n\s*(?:pub )?async fn /, 1)[0]
}

const keys = handler('vm2-store/src/repos/api_keys.rs', 'panel_keys')
const risk = handler('vm2-panel/src/handlers/risk.rs', 'aggregated_logs_get')

test('isolated psql mode rejects ambiguous or remote targets before any SQL', () => {
  const runner = fileURLToPath(new URL('./run.mjs', import.meta.url))
  for (const flags of [
    ['--pg-container', 'unused'],
    ['--base-url', 'http://example.invalid'],
    ['--pg-app-user', 'observer'],
  ]) {
    const child = spawnSync(
      process.execPath,
      [
        runner,
        '--pg-loopback-port',
        '5443',
        '--pg-db',
        'bench',
        '--pg-user',
        'observer',
        '--pg-app-user',
        'dedicated',
        ...flags,
      ],
      { encoding: 'utf8', timeout: 5000, env: { PATH: '' } },
    )
    assert.equal(child.status, 1)
    assert.match(child.stderr, /requires an isolated loopback network/)
  }
})

test('buffer keys once and return the hot lease before decoding', () => {
  assert.equal(keys.match(/\.query\(/g)?.length, 1)
  assert.match(keys, /\.await\?;[\s\S]+drop\(c\);[\s\S]+ApiKeyRecord::from_row/)
})

test('risk timing includes classification and covers zero matches', () => {
  assert.match(
    risk,
    /classify_risk_usage_row[\s\S]+target: "panel_read"[\s\S]+if candidates.is_empty\(\) \{\s+drop\(heavy\);/,
  )
})

test('both debug events use the same phase boundaries and only scalar metadata', () => {
  for (const source of [keys, risk]) {
    const event = source.match(/tracing::debug!\(\s*target: "panel_read",([\s\S]*?)"panel read phases"/)?.[1]
    assert.ok(event)
    assert.match(event, /pool_us = \(acquired - start\).as_micros/)
    assert.match(event, /query_us = \(fetched - acquired\).as_micros/)
    assert.match(event, /projection_us = (projection|fetched).elapsed\(\).as_micros/)
    for (const line of event.trim().split('\n')) {
      assert.match(line.trim(), /^(operation|single|rows|matched|pool_us|query_us|projection_us|projection_ok) = /)
    }
  }
})
