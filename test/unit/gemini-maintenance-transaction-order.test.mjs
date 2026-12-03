import { execFileSync } from 'node:child_process'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

test('normal Gemini update and rollback stop and clean before replacing live files', () => {
  execFileSync(
    'python3',
    ['-B', fileURLToPath(new URL('./gemini-maintenance-transaction-order.py', import.meta.url))],
    {
      timeout: 30_000,
      stdio: 'pipe',
    },
  )
})
