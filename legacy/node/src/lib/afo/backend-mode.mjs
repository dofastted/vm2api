/**
 * AFO Backend Mode configuration SSOT (`afo` | `standalone`).
 *
 * Persists runtime overrides under SettingsRepo key `afo_backend_mode` so SQLite
 * and PostgreSQL behave identically with zero schema migrations. Environment
 * variables take precedence over stored settings and are reported in `env_locked`.
 */

import fs from 'node:fs'
import path from 'node:path'
import { getDb, isDbOpen } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import {
  CUSTOM_OS_DEFAULT_KERNEL,
  CUSTOM_OS_EROFS_FILENAME,
  resolveHostCragDebian13OsDir,
  resolveKvmKernelAssets,
} from '../vm/custom-os-runtime.mjs'
import { probeLocalKvm } from '../vm/kvm-host.mjs'
import { normalizeOsKernel } from '../vm/os-catalog.mjs'

export const AFO_BACKEND_MODE_KEY = 'afo_backend_mode'
export const BACKEND_MODES = Object.freeze(['standalone', 'afo'])
export const ANTHROPIC_RUNTIMES = Object.freeze(['auto', 'kvm', 'docker'])

function envBool(raw) {
  if (raw == null || String(raw).trim() === '') return null
  const v = String(raw).trim().toLowerCase()
  if (['1', 'true', 'yes', 'on'].includes(v)) return true
  if (['0', 'false', 'no', 'off'].includes(v)) return false
  return null
}

function normalizeMode(raw) {
  if (raw == null || String(raw).trim() === '') return null
  const v = String(raw).trim().toLowerCase()
  if (v === 'afo' || v === 'standalone') return v
  return null
}

function normalizeRuntime(raw) {
  if (raw == null || String(raw).trim() === '') return null
  const v = String(raw).trim().toLowerCase()
  if (v === 'auto' || v === 'kvm' || v === 'docker') return v
  return null
}

function normalizePanelUrl(raw) {
  if (raw === null || raw === '') return null
  if (typeof raw !== 'string') return undefined
  const trimmed = raw.trim()
  if (!trimmed) return null
  if (trimmed.length > 512) return undefined
  try {
    const parsed = new URL(trimmed)
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return undefined
    if (parsed.username || parsed.password) return undefined
    return parsed.href.replace(/\/+$/, '')
  } catch {
    return undefined
  }
}

function normalizeKernelOption(raw) {
  if (raw === null || raw === '') return null
  if (typeof raw !== 'string') return undefined
  const normalized = normalizeOsKernel(raw)
  return normalized || undefined
}

function isNonEmptyFile(filePath, { existsSync = fs.existsSync, statSync = fs.statSync } = {}) {
  try {
    if (!existsSync(filePath)) return false
    const st = statSync(filePath)
    return st.isFile() && st.size > 0
  } catch {
    return false
  }
}

/**
 * Verify local `crag-debian13` KVM EROFS artifacts exist (erofs + kernel + initrd).
 */
export function hasCragDebian13ErofsAssets(
  projectRoot = '',
  { existsSync = fs.existsSync, statSync = fs.statSync, env = process.env } = {},
) {
  const dir = resolveHostCragDebian13OsDir(projectRoot, { env })
  if (!dir) return false
  const kernelAssets = resolveKvmKernelAssets(dir, { env })
  return [CUSTOM_OS_EROFS_FILENAME, kernelAssets.kernelFilename, kernelAssets.initrdFilename].every((file) =>
    isNonEmptyFile(path.join(dir, file), { existsSync, statSync }),
  )
}

export function hasLocalKvmDevice({ accessSync = fs.accessSync } = {}) {
  try {
    accessSync('/dev/kvm', fs.constants.R_OK | fs.constants.W_OK)
    return true
  } catch {
    return false
  }
}

/**
 * Resolve effective runtime for Anthropic VM creation when `runtime_type` is omitted.
 *
 * In `auto` mode, only selects `kvm` when targeting the local host (`!nodeId`),
 * `share/os/crag-debian13` EROFS/kernel/initrd assets are present, and `probeLocalKvm`
 * reports `ok: true`. Intentionally does NOT check for `qemu-system-x86_64` inside
 * the control-plane container because QEMU runs inside the sibling
 * `ghcr.io/dofastted/kin-kvm-debian:13` runner container.
 */
export async function resolveDefaultAnthropicRuntime({
  projectRoot = '',
  routing = null,
  nodeId = null,
  configuredRuntime = 'auto',
  probeKvm = probeLocalKvm,
  existsSync = fs.existsSync,
  statSync = fs.statSync,
  accessSync = fs.accessSync,
  env = process.env,
} = {}) {
  const mode = normalizeRuntime(configuredRuntime) || 'auto'
  if (mode === 'kvm' || mode === 'docker') return mode
  if (nodeId) return 'docker'
  if (!hasCragDebian13ErofsAssets(projectRoot, { existsSync, statSync, env })) return 'docker'
  if (typeof probeKvm === 'function') {
    try {
      const probed = await probeKvm({ routing })
      if (!probed?.ok) return 'docker'
      return 'kvm'
    } catch {
      return 'docker'
    }
  }
  return hasLocalKvmDevice({ accessSync }) ? 'kvm' : 'docker'
}

export class AfoBackendModeStore {
  constructor({ db = null, settings = null, env = process.env } = {}) {
    this._db = db || null
    this._settings = settings || null
    this.env = env || process.env
    this._memory = null
  }

  _repo() {
    if (this._settings) return this._settings
    if (this._db) return new SettingsRepo(this._db)
    if (isDbOpen()) return new SettingsRepo(getDb())
    return null
  }

  _readStored() {
    const repo = this._repo()
    if (!repo) return this._memory && typeof this._memory === 'object' ? { ...this._memory } : {}
    try {
      const raw = repo.get(AFO_BACKEND_MODE_KEY, null)
      return raw && typeof raw === 'object' && !Array.isArray(raw) ? { ...raw } : {}
    } catch {
      return this._memory && typeof this._memory === 'object' ? { ...this._memory } : {}
    }
  }

  _writeStored(next) {
    this._memory = { ...next }
    const repo = this._repo()
    if (repo) repo.set(AFO_BACKEND_MODE_KEY, next)
  }

  getConfig() {
    const stored = this._readStored()
    const envLocked = []

    const envMode = normalizeMode(this.env?.VM2API_BACKEND_MODE)
    if (envMode) envLocked.push('mode')
    const mode = envMode || normalizeMode(stored.mode) || 'standalone'
    const enabled = mode === 'afo'

    const envPanelRaw = this.env?.VM2API_AFO_PANEL_URL
    const hasEnvPanel = envPanelRaw != null && String(envPanelRaw).trim() !== ''
    const envPanelUrl = hasEnvPanel ? normalizePanelUrl(String(envPanelRaw)) : null
    if (hasEnvPanel && envPanelUrl !== undefined) envLocked.push('panel_url')
    const storedPanelUrl = normalizePanelUrl(stored.panel_url ?? stored.afo_panel_url ?? null)
    const panelUrl = hasEnvPanel && envPanelUrl !== undefined ? envPanelUrl : (storedPanelUrl ?? null)

    const envKernelRaw = this.env?.VM2API_AFO_DEFAULT_ANTHROPIC_KERNEL
    const hasEnvKernel = envKernelRaw != null && String(envKernelRaw).trim() !== ''
    const envKernel = hasEnvKernel ? normalizeKernelOption(String(envKernelRaw)) : null
    if (hasEnvKernel && envKernel) envLocked.push('default_anthropic_kernel')
    const storedKernel = normalizeKernelOption(stored.default_anthropic_kernel ?? null)
    const defaultAnthropicKernel =
      (hasEnvKernel && envKernel ? envKernel : storedKernel) || (enabled ? CUSTOM_OS_DEFAULT_KERNEL : null)

    const envRuntime = normalizeRuntime(this.env?.VM2API_AFO_DEFAULT_ANTHROPIC_RUNTIME)
    if (envRuntime) envLocked.push('default_anthropic_runtime')
    const defaultAnthropicRuntime = envRuntime || normalizeRuntime(stored.default_anthropic_runtime) || 'auto'

    const envProxyFallback = envBool(this.env?.VM2API_AFO_ALLOW_PLATFORM_PROXY_FALLBACK)
    if (envProxyFallback !== null) envLocked.push('allow_platform_proxy_fallback')
    const allowPlatformProxyFallback =
      envProxyFallback !== null
        ? envProxyFallback
        : typeof stored.allow_platform_proxy_fallback === 'boolean'
          ? stored.allow_platform_proxy_fallback
          : enabled

    const envAutoBindCrag = envBool(this.env?.VM2API_AFO_AUTO_BIND_CRAG_SUBSCRIPTION)
    if (envAutoBindCrag !== null) envLocked.push('auto_bind_crag_subscription')
    const autoBindCragSubscription =
      envAutoBindCrag !== null
        ? envAutoBindCrag
        : typeof stored.auto_bind_crag_subscription === 'boolean'
          ? stored.auto_bind_crag_subscription
          : enabled

    const envExternalOwners = envBool(this.env?.VM2API_AFO_ALLOW_EXTERNAL_OWNER_IDS)
    if (envExternalOwners !== null) envLocked.push('allow_external_owner_ids')
    const allowExternalOwnerIds =
      envExternalOwners !== null
        ? envExternalOwners
        : typeof stored.allow_external_owner_ids === 'boolean'
          ? stored.allow_external_owner_ids
          : enabled

    const envGeminiMock = envBool(this.env?.VM2API_AFO_GEMINI_MOCK)
    if (envGeminiMock !== null) envLocked.push('gemini_mock')
    const geminiMock =
      envGeminiMock !== null ? envGeminiMock : typeof stored.gemini_mock === 'boolean' ? stored.gemini_mock : false

    return {
      mode,
      enabled,
      panel_url: panelUrl,
      afo_panel_url: panelUrl,
      default_anthropic_kernel: defaultAnthropicKernel,
      default_anthropic_runtime: defaultAnthropicRuntime,
      allow_platform_proxy_fallback: allowPlatformProxyFallback,
      auto_bind_crag_subscription: autoBindCragSubscription,
      allow_external_owner_ids: allowExternalOwnerIds,
      gemini_mock: enabled && geminiMock,
      gemini_mock_configured: geminiMock,
      env_locked: envLocked,
      capabilities: {
        crag_debian13_default: enabled && defaultAnthropicKernel === CUSTOM_OS_DEFAULT_KERNEL,
        supplier_tags: true,
        gemini_import: true,
        gemini_mock: enabled && geminiMock,
        auto_bind_crag_subscription: autoBindCragSubscription,
        platform_proxy_fallback: allowPlatformProxyFallback,
        external_owner_ids: allowExternalOwnerIds,
      },
    }
  }

  getView() {
    const cfg = this.getConfig()
    return {
      backend_mode: cfg.mode,
      afo_mode: cfg,
    }
  }

  updateConfig(patch = {}) {
    if (!patch || typeof patch !== 'object' || Array.isArray(patch)) {
      throw Object.assign(new Error('config patch must be a JSON object'), {
        status: 400,
        code: 'invalid_afo_mode_config',
      })
    }
    const current = this.getConfig()
    const locked = new Set(current.env_locked)
    const stored = this._readStored()
    const next = { ...stored }

    const assertNotLocked = (key, incomingVal, currentVal) => {
      if (locked.has(key) && incomingVal !== currentVal) {
        throw Object.assign(new Error(`setting '${key}' is locked by environment variable`), {
          status: 409,
          code: 'afo_mode_env_locked',
        })
      }
    }

    if (Object.hasOwn(patch, 'mode') || Object.hasOwn(patch, 'backend_mode')) {
      const rawMode = Object.hasOwn(patch, 'mode') ? patch.mode : patch.backend_mode
      const parsed = normalizeMode(rawMode)
      if (!parsed) {
        throw Object.assign(new Error("mode must be 'afo' or 'standalone'"), {
          status: 400,
          code: 'invalid_afo_mode_config',
        })
      }
      assertNotLocked('mode', parsed, current.mode)
      next.mode = parsed
    }

    if (Object.hasOwn(patch, 'panel_url') || Object.hasOwn(patch, 'afo_panel_url')) {
      const rawUrl = Object.hasOwn(patch, 'panel_url') ? patch.panel_url : patch.afo_panel_url
      const parsed = normalizePanelUrl(rawUrl)
      if (parsed === undefined) {
        throw Object.assign(new Error('panel_url must be a valid http(s) URL or null'), {
          status: 400,
          code: 'invalid_afo_mode_config',
        })
      }
      assertNotLocked('panel_url', parsed, current.panel_url)
      next.panel_url = parsed
      delete next.afo_panel_url
    }

    if (Object.hasOwn(patch, 'default_anthropic_kernel')) {
      const parsed = normalizeKernelOption(patch.default_anthropic_kernel)
      if (parsed === undefined) {
        throw Object.assign(new Error('default_anthropic_kernel must be a supported OS kernel or null'), {
          status: 400,
          code: 'invalid_afo_mode_config',
        })
      }
      assertNotLocked('default_anthropic_kernel', parsed, current.default_anthropic_kernel)
      if (parsed === null) delete next.default_anthropic_kernel
      else next.default_anthropic_kernel = parsed
    }

    if (Object.hasOwn(patch, 'default_anthropic_runtime')) {
      const parsed = normalizeRuntime(patch.default_anthropic_runtime)
      if (!parsed) {
        throw Object.assign(new Error("default_anthropic_runtime must be 'auto', 'kvm', or 'docker'"), {
          status: 400,
          code: 'invalid_afo_mode_config',
        })
      }
      assertNotLocked('default_anthropic_runtime', parsed, current.default_anthropic_runtime)
      next.default_anthropic_runtime = parsed
    }

    for (const boolKey of [
      'allow_platform_proxy_fallback',
      'auto_bind_crag_subscription',
      'allow_external_owner_ids',
      'gemini_mock',
    ]) {
      if (!Object.hasOwn(patch, boolKey)) continue
      const currentVal = boolKey === 'gemini_mock' ? current.gemini_mock_configured : current[boolKey]
      if (patch[boolKey] === null) {
        assertNotLocked(boolKey, null, currentVal)
        delete next[boolKey]
        continue
      }
      if (typeof patch[boolKey] !== 'boolean') {
        throw Object.assign(new Error(`${boolKey} must be a boolean or null`), {
          status: 400,
          code: 'invalid_afo_mode_config',
        })
      }
      assertNotLocked(boolKey, patch[boolKey], currentVal)
      next[boolKey] = patch[boolKey]
    }

    next.updated_at = new Date().toISOString()
    this._writeStored(next)
    return this.getView()
  }
}
