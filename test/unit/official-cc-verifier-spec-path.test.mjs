import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

test('official Claude Code tool names follow KIN_CLAUDE_CODE_SPEC_PATH, like the rest of the protocol layer', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cc-spec-path-'))
  try {
    const spec = JSON.parse(fs.readFileSync(path.join(root, 'src/config/claude-code-spec.json'), 'utf8'))
    spec.tools = { ...(spec.tools || {}), official_builtin_names: [...(spec.tools?.official_builtin_names || []), 'ZzSpecPathProbe'] }
    const specPath = path.join(dir, 'claude-code-spec.json')
    fs.writeFileSync(specPath, JSON.stringify(spec))
    const probe = [
      "const v = await import('./src/lib/identity/official-cc-verifier.mjs')",
      "const s = await import('./src/lib/protocol/claude-code-spec.mjs')",
      "console.log(JSON.stringify({ verifier: v.OFFICIAL_CLAUDE_CODE_TOOL_NAMES.has('ZzSpecPathProbe'), spec: s.CLAUDE_CODE_SPEC_PATH }))",
    ].join('\n')
    const r = spawnSync(process.execPath, ['--input-type=module', '-e', probe], {
      cwd: root,
      env: { ...process.env, KIN_CLAUDE_CODE_SPEC_PATH: specPath },
      encoding: 'utf8',
    })
    assert.equal(r.status, 0, r.stderr)
    const out = JSON.parse(r.stdout.trim().split('\n').pop())
    assert.equal(out.spec, specPath)
    assert.equal(out.verifier, true)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
