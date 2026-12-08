import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

// Host entitlements require persistent local storage with no group-writable parents.
export function createCragTestRoot(prefix) {
  let parent = os.tmpdir()
  if (process.platform === 'linux' && fs.statfsSync(parent).type === 0x01021994) parent = '/var/tmp'
  const root = fs.mkdtempSync(path.join(parent, prefix))
  fs.mkdirSync(path.join(root, 'src', 'data'), { recursive: true, mode: 0o755 })
  return root
}
