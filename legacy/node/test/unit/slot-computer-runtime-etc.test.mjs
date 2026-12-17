import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { describe, it } from 'node:test'
import { ensureDockerSlotPasswdFiles } from '../../src/lib/identity/slot-computer.mjs'

describe('Docker runtime-etc mount file recovery', () => {
  it('replaces stale runtime-etc directories with passwd and group files', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-runtime-etc-'))
    try {
      const runtimeEtc = path.join(root, 'vms', 'vm-01', 'kvm', 'fingerprint', 'runtime-etc')
      fs.mkdirSync(path.join(runtimeEtc, 'passwd'), { recursive: true })
      fs.mkdirSync(path.join(runtimeEtc, 'group'), { recursive: true })
      fs.writeFileSync(path.join(runtimeEtc, 'passwd', 'stale'), 'stale')
      fs.writeFileSync(path.join(runtimeEtc, 'group', 'stale'), 'stale')

      const result = ensureDockerSlotPasswdFiles(
        root,
        {
          id: 'vm-01',
          fingerprint: { username: 'claudeuser' },
        },
        {
          uid: 10001,
          gid: 987,
          basePasswd: 'root:x:0:0:root:/root:/bin/bash\n',
          baseGroup: 'root:x:0:\n',
        },
      )

      assert.equal(result.username, 'claudeuser')
      assert.equal(fs.statSync(result.passwdPath).isFile(), true)
      assert.equal(fs.statSync(result.groupPath).isFile(), true)
      assert.match(fs.readFileSync(result.passwdPath, 'utf8'), /claudeuser:x:10001:987:/)
      assert.match(fs.readFileSync(result.groupPath, 'utf8'), /claudeuser:x:987:/)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })
})
