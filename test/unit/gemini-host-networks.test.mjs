import { execFileSync } from 'node:child_process'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

test('Gemini networks remain independent beyond eight environments and recover legacy leases safely', () => {
  execFileSync('python3', ['-B', fileURLToPath(new URL('./gemini-host-networks.py', import.meta.url))], {
    timeout: 30_000,
    stdio: 'pipe',
  })
})
