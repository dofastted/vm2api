// The entrypoint takes the data-dir lock before it replaces any shared binary (kin-gateway holds it for its life).
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'

const root = path.resolve(import.meta.dirname, '../..')

test('a second controller on the same data directory exits 75 before touching shared files', {
  skip: process.platform !== 'linux' && 'needs flock',
}, async (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-owner-'))
  fs.mkdirSync(path.join(project, 'data'))
  const holder = spawn('flock', ['-n', path.join(project, 'data'), 'sh', '-c', 'echo held; exec sleep 30'], {
    stdio: ['ignore', 'pipe', 'inherit'],
    detached: true,
  })
  t.after(() => {
    process.kill(-holder.pid, 'SIGKILL')
    fs.rmSync(project, { recursive: true, force: true })
  })
  await new Promise((resolve) => holder.stdout.once('data', resolve))
  const boot = spawnSync('sh', ['scripts/docker-entrypoint.sh'], {
    cwd: root,
    env: { ...process.env, KIN_PROJECT_ROOT: project },
    encoding: 'utf8',
    timeout: 3000,
  })
  assert.equal(boot.status, 75, boot.stderr)
  assert.match(boot.stderr, /vm2api_control_plane_already_running/)
  assert.equal(fs.existsSync(path.join(project, 'bin')), false)
})
