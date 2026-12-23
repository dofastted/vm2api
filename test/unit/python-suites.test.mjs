// Python suites that no other test drives. Without this file CI never runs them.
import { execFileSync } from 'node:child_process'
import path from 'node:path'
import test from 'node:test'

const root = path.resolve(import.meta.dirname, '../..')
const suites = [
  'fetch-default-gemini-pins.py',
  'gemini-account-and-auto-provision.py',
  'gemini-agy-patch.py',
  'gemini-host-evidence.py',
  'gemini-host-license-align.py',
  'gemini-host-license-resource.py',
  'gemini-host-onboarding.py',
  'gemini-host-shards.py',
  'gemini-maintenance-egress.py',
  'gemini-maintenance-force-update.py',
  'gemini-maintenance-remote.py',
  'gemini-unix-connection-pool.py',
  'gemini-verification.py',
]

for (const name of suites) {
  test(name, { skip: process.platform !== 'linux' && 'needs /proc', timeout: 90_000 }, () => {
    execFileSync('python3', ['-B', path.join(root, 'test/unit', name)], { cwd: root, stdio: 'pipe', timeout: 80_000 })
  })
}
