import { execFileSync } from 'node:child_process'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')

test('native Gemini worker response parser and Unix-socket request client', { timeout: 15_000 }, () => {
  execFileSync('python3', [path.join(root, 'legacy/node/test/unit/gemini-host-native-smoke.py')], {
    cwd: root,
    stdio: 'pipe',
    timeout: 12_000,
  })
})

// Driven from here because nothing else runs it: CI's only Python discovery is
// `test/deploy -p test_native_cli.py`, and test:ci's standing set is 12 keywords
// that do not include this area. Without a driver the resident-eligibility cases
// pass on a developer's machine and never run again.
test('resident pre-warming skips accounts blocked by eligibility', { timeout: 15_000 }, () => {
  execFileSync('python3', ['-B', path.join(root, 'legacy/node/test/unit/gemini-host-resident.py')], {
    cwd: root,
    stdio: 'pipe',
    timeout: 12_000,
  })
})

test('re-auth worker refreshes outside host.lock, logs failures, and cleans up checking state', {
  timeout: 15_000,
}, () => {
  execFileSync('python3', ['-B', path.join(root, 'legacy/node/test/unit/gemini-reauth-worker.py')], {
    cwd: root,
    stdio: 'pipe',
    timeout: 12_000,
  })
})

test('Gemini host UMask=0077 self-heal, OAuth multi-client RT import, direct pull_models, and proxy plumbing', {
  timeout: 15_000,
}, () => {
  execFileSync('python3', ['-B', path.join(root, 'legacy/node/test/unit/gemini-host-import-models-proxy.py')], {
    cwd: root,
    stdio: 'pipe',
    timeout: 12_000,
  })
})

test('Python host infer strips controls at the actual raw and Gemini dispatch boundary', () => {
  execFileSync('python3', ['-B', path.join(root, 'legacy/node/test/unit/gemini-host-generation-config.py')], {
    cwd: root,
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: 10_000,
  })
})
