import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'

test('VERSION is the only application release version source', () => {
  const root = path.resolve(import.meta.dirname, '../..')
  const version = fs.readFileSync(path.join(root, 'VERSION'), 'utf8').trim()
  const pkg = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8'))
  const lock = JSON.parse(fs.readFileSync(path.join(root, 'package-lock.json'), 'utf8'))
  const compose = fs.readFileSync(path.join(root, 'docker-compose.yml'), 'utf8')
  const vite = fs.readFileSync(path.join(root, 'web', 'vite.config.ts'), 'utf8')

  assert.match(version, /^\d+\.\d+\.\d+$/)
  assert.equal(Object.hasOwn(pkg, 'version'), false)
  assert.equal(Object.hasOwn(lock, 'version'), false)
  assert.equal(Object.hasOwn(lock.packages[''], 'version'), false)
  assert.doesNotMatch(compose, /image:\s*vm2api:[^\s]+/)
  assert.doesNotMatch(vite, /__APP_VERSION__|readFileSync/)
})
