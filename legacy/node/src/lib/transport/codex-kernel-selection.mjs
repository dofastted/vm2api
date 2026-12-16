import fs from 'node:fs'
import path from 'node:path'
import { randomUUID } from 'node:crypto'

export const codexAsset = 'kin-codex-kernel'
const digestPattern = /^[a-f0-9]{64}$/

export function isCodexDigest(value) {
  return typeof value === 'string' && digestPattern.test(value)
}

export function codexMaintenanceDir(root) {
  return path.resolve(process.env.KIN_DATA_DIR || path.join(root, 'data'), 'codex-kernels')
}

export function codexMaintenanceSupported(root, bundled) {
  return (
    process.platform === 'linux' &&
    process.arch === 'x64' &&
    Boolean(bundled) &&
    path.resolve(bundled) === path.resolve(root, 'bin', codexAsset)
  )
}

export function installedCodexPath(root, id) {
  return id == null ? null : path.join(codexMaintenanceDir(root), id, codexAsset)
}

export function writeCodexSelection(root, state) {
  const dir = codexMaintenanceDir(root)
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  const temp = path.join(dir, `selection-${randomUUID()}.tmp`)
  try {
    fs.writeFileSync(temp, JSON.stringify(state), { flag: 'wx', mode: 0o600 })
    fs.renameSync(temp, path.join(dir, 'selection.json'))
  } finally {
    fs.rmSync(temp, { force: true })
  }
}

export function selectedCodexKernel(bundled, digest) {
  const empty = { bin: bundled, bundle: null, active: null, previous: null, controller: null }
  if (!bundled) return empty
  const root = path.dirname(path.dirname(path.resolve(bundled)))
  if (!codexMaintenanceSupported(root, bundled)) return empty
  try {
    const controller = fs.readFileSync(path.join(root, 'VERSION'), 'utf8').trim()
    const bundle = digest(bundled)
    const base = { ...empty, controller, bundle }
    if (!isCodexDigest(bundle) || !controller) return base
    let selection
    try {
      selection = JSON.parse(fs.readFileSync(path.join(codexMaintenanceDir(root), 'selection.json'), 'utf8'))
    } catch {
      return base
    }
    if (selection.controller !== controller || selection.bundle !== bundle) return base
    const validId = (id) => {
      if (!isCodexDigest(id) || id === bundle) return null
      const candidate = installedCodexPath(root, id)
      try {
        fs.accessSync(candidate, fs.constants.X_OK)
        return digest(candidate) === id ? id : null
      } catch {
        return null
      }
    }
    const active = validId(selection.active)
    return {
      ...base,
      active,
      previous: validId(selection.previous),
      bin: active ? installedCodexPath(root, active) : bundled,
    }
  } catch {
    return empty
  }
}
