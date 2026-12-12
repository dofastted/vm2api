import fs from 'node:fs'
import path from 'node:path'
import { randomUUID } from 'node:crypto'
import { Readable, Transform } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { handoverRole, isOverlap } from '../core/handover.mjs'
import {
  codexAsset,
  codexMaintenanceSupported,
  installedCodexPath,
  isCodexDigest,
  selectedCodexKernel,
  writeCodexSelection,
} from '../transport/codex-kernel-selection.mjs'
import {
  bundledCodexKernelPath,
  codexKernelBinDigest,
  getCodexKernelMode,
  getSharedCodexKernelInfo,
  probeCodexKernel,
} from '../transport/codex-kernel-supervisor.mjs'

const CATALOG = 'https://raw.githubusercontent.com/dofastted/vm2api/main/src/lib/admin/codex-kernel-updates.json'
const shipped = JSON.parse(fs.readFileSync(new URL('./codex-kernel-updates.json', import.meta.url), 'utf8'))
const RELEASE = 'https://github.com/dofastted/vm2api/releases/download/'
const MAX_ASSET = 64 * 1024 * 1024
const MAX_CATALOG = 128 * 1024
const releaseTag = /^payload-[\d.]+-[a-z0-9][a-z0-9.-]{0,90}$/
const versionTag = /^\d{1,6}\.\d{1,6}\.\d{1,6}$/
const pending = new Set()

function exclusive() {
  return handoverRole() === 'leader' && !isOverlap()
}

function failure(status, code, message) {
  return Object.assign(new Error(message), { status, code })
}

function limiter(max) {
  let length = 0
  return new Transform({
    transform(chunk, _encoding, callback) {
      length += chunk.length
      if (length > max) callback(new Error('Codex kernel response exceeds size limit'))
      else callback(null, chunk)
    },
  })
}

function requireBody(response) {
  if (!response.ok || !response.body) throw new Error('Codex kernel download unavailable')
  return Readable.fromWeb(response.body)
}

export function eligibleCodexReleases(document, { controller, bundle, active }) {
  if (document?.schema !== 1 || !Array.isArray(document.releases)) throw new Error('Invalid Codex kernel catalog')
  const seen = new Set()
  return document.releases.flatMap((item) => {
    if (
      item?.controller !== controller ||
      item?.bundle !== bundle ||
      item?.platform !== 'linux-amd64' ||
      item?.abi !== 2 ||
      !isCodexDigest(item.sha256) ||
      item.sha256 === bundle ||
      item.sha256 === active ||
      seen.has(item.sha256) ||
      typeof item.tag !== 'string' ||
      !releaseTag.test(item.tag) ||
      typeof item.version !== 'string' ||
      !versionTag.test(item.version) ||
      !Number.isSafeInteger(item.size) ||
      item.size < 1 ||
      item.size > MAX_ASSET
    )
      return []
    seen.add(item.sha256)
    const { sha256, size, tag, version } = item
    return [{ sha256, size, tag, version }]
  })
}

export function createCodexKernelMaintenance({
  fetchImpl = globalThis.fetch,
  bundledPath = bundledCodexKernelPath,
  probe = probeCodexKernel,
} = {}) {
  function state(root) {
    const bundled = bundledPath()
    return {
      ...selectedCodexKernel(bundled, codexKernelBinDigest),
      supported: codexMaintenanceSupported(root, bundled) && getCodexKernelMode() === 'shared',
    }
  }

  function status(root) {
    const { supported, bundle, active, previous } = state(root)
    const { running, abi, binDigest } = getSharedCodexKernelInfo({ projectRoot: root })
    const versions = {}
    for (const id of [bundle, active, previous, binDigest]) {
      if (!isCodexDigest(id)) continue
      const known = shipped.releases.find((entry) => entry.sha256 === id)
      if (known) versions[id] = known.version
      else {
        try {
          const version = fs.readFileSync(installedCodexPath(root, id) + '.version', 'utf8')
          if (versionTag.test(version)) versions[id] = version
        } catch {}
      }
    }
    return {
      versions,
      supported,
      bundle,
      active: active ?? bundle,
      previous,
      running: running ? binDigest : null,
      abi: running ? abi : null,
      busy: !exclusive() || pending.has(root),
    }
  }

  async function releases(current) {
    if (!current.supported || !current.bundle) return []
    try {
      const response = await fetchImpl(CATALOG, { redirect: 'error', signal: AbortSignal.timeout(10_000) })
      if (response.status === 404) return eligibleCodexReleases(shipped, current)
      const chunks = []
      await pipeline(requireBody(response), limiter(MAX_CATALOG), async (source) => {
        for await (const chunk of source) chunks.push(chunk)
      })
      return eligibleCodexReleases(JSON.parse(Buffer.concat(chunks).toString('utf8')), current)
    } catch {
      throw failure(502, 'codex_catalog_unavailable', '暂时无法读取 Codex 内核兼容目录')
    }
  }

  async function select(root, { action, expected, sha256 } = {}) {
    if (
      !['install', 'rollback'].includes(action) ||
      !isCodexDigest(expected) ||
      (action === 'install' && !isCodexDigest(sha256))
    ) {
      throw failure(400, 'codex_kernel_invalid', '请选择有效的 Codex 内核版本')
    }
    const checkExclusive = () => {
      if (!exclusive()) throw failure(409, 'codex_kernel_busy', '控制器正在交接，请稍后重试')
    }
    if (pending.has(root)) throw failure(409, 'codex_kernel_busy', '已有 Codex 内核维护操作')
    checkExclusive()
    const before = state(root)
    if (!before.supported || !before.bundle || !before.controller) {
      throw failure(409, 'codex_kernel_unsupported', '当前部署不支持独立维护 Codex 内核')
    }
    if ((before.active ?? before.bundle) !== expected) {
      throw failure(409, 'codex_kernel_changed', '已选择的内核版本发生变化，请刷新后重试')
    }
    pending.add(root)
    try {
      let next = before.previous
      if (action === 'install') {
        const item = (await releases(before)).find((entry) => entry.sha256 === sha256)
        if (!item) throw failure(409, 'codex_kernel_incompatible', '该版本未声明与当前应用兼容')
        const bin = installedCodexPath(root, item.sha256)
        fs.mkdirSync(path.dirname(bin), { recursive: true, mode: 0o700 })
        const temp = path.join(path.dirname(bin), `candidate-${randomUUID()}`)
        try {
          const response = await fetchImpl(`${RELEASE}${item.tag}/${codexAsset}`, {
            signal: AbortSignal.timeout(45_000),
          })
          await pipeline(
            requireBody(response),
            limiter(item.size),
            fs.createWriteStream(temp, { flags: 'wx', mode: 0o700 }),
          )
          if (fs.statSync(temp).size !== item.size || codexKernelBinDigest(temp) !== item.sha256) {
            throw new Error('Codex kernel digest mismatch')
          }
          if (!(await probe(temp))) throw new Error('Codex kernel failed local ABI probe')
          fs.renameSync(temp, bin)
          fs.writeFileSync(bin + '.version', item.version, { mode: 0o600 })
          next = item.sha256
        } catch {
          throw failure(502, 'codex_kernel_validation_failed', '下载或本地校验失败，当前内核未切换')
        } finally {
          fs.rmSync(temp, { force: true })
        }
      } else if (!before.active && !before.previous) {
        throw failure(409, 'codex_kernel_no_previous', '没有可回退的 Codex 内核')
      }

      checkExclusive()
      const after = state(root)
      if (
        after.controller !== before.controller ||
        after.bundle !== before.bundle ||
        after.active !== before.active ||
        after.previous !== before.previous
      ) {
        throw failure(409, 'codex_kernel_changed', '已选择的内核版本发生变化，请刷新后重试')
      }
      writeCodexSelection(root, {
        controller: before.controller,
        bundle: before.bundle,
        active: next,
        previous: action === 'install' ? before.active : null,
      })
    } finally {
      pending.delete(root)
    }
    return status(root)
  }

  return { status, releases: (root) => releases(state(root)), select }
}
