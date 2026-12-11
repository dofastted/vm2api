import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import { getPurchasedArtifactBroker } from '../admin/artifact-download.mjs'

const ROOT = '/api/panel/gemini/maintenance'
const ACTIONS = new Set(['diagnose', 'install', 'repair', 'recover', 'update_cli', 'update_native', 'rollback'])
const MAX_RESPONSE = 256 * 1024
const failure = (code, status = 503) => Object.assign(new Error(code), { code, status })
const codeOf = (value) => (typeof value === 'string' && /^gemini_[a-z0-9_]{1,80}$/.test(value) ? value : null)
const RELEASE_VERSION_RE = /^(\d{1,9})\.(\d{1,9})\.(\d{1,9})(?:-rc\.(\d{1,9}))?$/

function normalizeReleaseVersion(value) {
  if (typeof value !== 'string') return null
  const trimmed = value.trim().replace(/^v/, '')
  return RELEASE_VERSION_RE.test(trimmed) ? trimmed : null
}

function compareReleaseVersion(left, right) {
  const a = RELEASE_VERSION_RE.exec(left || '')
  const b = RELEASE_VERSION_RE.exec(right || '')
  if (!a || !b) return null
  const tupleA = [Number(a[1]), Number(a[2]), Number(a[3]), a[4] ? 0 : 1, a[4] ? Number(a[4]) : 0]
  const tupleB = [Number(b[1]), Number(b[2]), Number(b[3]), b[4] ? 0 : 1, b[4] ? Number(b[4]) : 0]
  for (let i = 0; i < tupleA.length; i++) {
    if (tupleA[i] !== tupleB[i]) return tupleA[i] < tupleB[i] ? -1 : 1
  }
  return 0
}

function readDefaultControlPlaneVersion() {
  try {
    return normalizeReleaseVersion(fs.readFileSync(new URL('../../../VERSION', import.meta.url), 'utf8'))
  } catch {
    return null
  }
}

const DEFAULT_CONTROL_PLANE_VERSION = readDefaultControlPlaneVersion()
export function callGeminiMaintenance(operation, body = {}) {
  const socketPath = process.env.KIN_GEMINI_MAINTENANCE_SOCKET || '/run/vm2api-gemini-maintenance/control.sock'
  if (process.platform !== 'linux' || process.arch !== 'x64') throw failure('gemini_maintenance_unsupported_platform')
  if (!path.isAbsolute(socketPath)) throw failure('gemini_maintenance_invalid_socket')
  const bytes = JSON.stringify(body)
  return new Promise((resolve, reject) => {
    const request = http.request(
      {
        socketPath,
        path: '/' + operation,
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          'Content-Length': Buffer.byteLength(bytes),
        },
        signal: AbortSignal.timeout(8000),
      },
      async (response) => {
        try {
          const chunks = []
          let size = 0
          for await (const chunk of response) {
            size += chunk.length
            if (size > MAX_RESPONSE) throw failure('gemini_maintenance_protocol_error')
            chunks.push(chunk)
          }
          let result
          try {
            result = JSON.parse(Buffer.concat(chunks).toString('utf8'))
          } catch {
            throw failure('gemini_maintenance_protocol_error')
          }
          if (response.statusCode !== 200 && !(operation === 'jobs' && response.statusCode === 202)) {
            throw failure(
              codeOf(result?.code) || 'gemini_maintenance_failed',
              [400, 403, 409, 503].includes(response.statusCode) ? response.statusCode : 503,
            )
          }
          resolve(result)
        } catch (error) {
          response.destroy()
          reject(error)
        }
      },
    )
    request.on('error', (error) => {
      const code =
        error?.code === 'ABORT_ERR'
          ? 'gemini_maintenance_timeout'
          : ['EACCES', 'EPERM'].includes(error?.code)
            ? 'gemini_maintenance_denied'
            : ['ENOENT', 'ECONNREFUSED'].includes(error?.code)
              ? 'gemini_maintenance_unavailable'
              : 'gemini_maintenance_transport_error'
      reject(failure(code))
    })
    request.end(bytes)
  })
}

function snapshotView(raw, { controlPlaneVersion = null } = {}) {
  if (
    raw?.available !== true ||
    typeof raw?.service?.installed !== 'boolean' ||
    typeof raw?.service?.active !== 'boolean' ||
    !raw?.payload ||
    !Array.isArray(raw.releases) ||
    !Array.isArray(raw.checks) ||
    !raw.rollback ||
    raw.releases.length > 64 ||
    raw.checks.length > 64
  ) {
    throw failure('gemini_maintenance_protocol_error')
  }
  const label = (value) => (typeof value === 'string' && /^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$/.test(value) ? value : null)
  const timestamp = (value) =>
    typeof value === 'string' && value.length <= 64 && Number.isFinite(Date.parse(value)) ? value : null
  const rawAgy = raw.agy
  let agy
  if (rawAgy !== undefined) {
    if (
      !rawAgy ||
      (rawAgy.version !== null && !label(rawAgy.version)) ||
      !['ok', 'unpatched', 'unsupported', 'missing', 'not_executable'].includes(rawAgy.state) ||
      (rawAgy.patched !== null && typeof rawAgy.patched !== 'boolean') ||
      typeof rawAgy.supported !== 'boolean' ||
      typeof rawAgy.default !== 'boolean' ||
      !Array.isArray(rawAgy.supported_versions) ||
      rawAgy.supported_versions.length > 8 ||
      !rawAgy.supported_versions.every((version) => label(version)) ||
      !label(rawAgy.default_version) ||
      (rawAgy.recommended_cli_version !== null && !label(rawAgy.recommended_cli_version))
    )
      throw failure('gemini_maintenance_protocol_error')
    agy = {
      version: rawAgy.version,
      state: rawAgy.state,
      patched: rawAgy.patched,
      supported: rawAgy.supported,
      default: rawAgy.default,
      supported_versions: rawAgy.supported_versions,
      default_version: rawAgy.default_version,
      recommended_cli_version: rawAgy.recommended_cli_version,
    }
  }
  let job = null
  if (raw.job != null) {
    if (
      !label(raw.job.id) ||
      !ACTIONS.has(raw.job.action) ||
      !['running', 'completed', 'failed'].includes(raw.job.status) ||
      !label(raw.job.phase) ||
      !timestamp(raw.job.started_at)
    )
      throw failure('gemini_maintenance_protocol_error')
    job = {
      id: raw.job.id,
      action: raw.job.action,
      status: raw.job.status,
      phase: raw.job.phase,
      error_code: codeOf(raw.job.error_code),
      started_at: raw.job.started_at,
      finished_at: timestamp(raw.job.finished_at),
    }
  }
  return {
    available: true,
    install_dir:
      typeof raw.install_dir === 'string' && /^\/[A-Za-z0-9._/-]{1,240}$/.test(raw.install_dir)
        ? raw.install_dir
        : null,
    service: { installed: raw.service.installed, active: raw.service.active },
    payload: {
      state: label(raw.payload.state) || 'unknown',
      version: label(raw.payload.version),
      cli_version: label(raw.payload.cli_version),
      activation_required: raw.payload.activation_required === true,
      issue: codeOf(raw.payload.issue),
    },
    ...(agy ? { agy } : {}),
    releases: raw.releases.map((release) => {
      if (!label(release.id) || !label(release.version) || !label(release.cli_version))
        throw failure('gemini_maintenance_protocol_error')
      return {
        id: release.id,
        version: release.version,
        cli_version: release.cli_version,
        installed: release.installed === true,
        compatible: release.compatible === true,
      }
    }),
    rollback: {
      available: raw.rollback.available === true,
      version: label(raw.rollback.version),
    },
    checks: (() => {
      const mapped = raw.checks.map((check) => {
        if (!label(check.id) || !['pass', 'fail', 'warning'].includes(check.state))
          throw failure('gemini_maintenance_protocol_error')
        return { id: check.id, state: check.state, code: codeOf(check.code) }
      })
      const hostBundleVer = normalizeReleaseVersion(raw.host_bundle_version)
      const effectiveControlVer =
        normalizeReleaseVersion(controlPlaneVersion) || normalizeReleaseVersion(raw.control_plane_version)
      if (hostBundleVer && effectiveControlVer) {
        const outdated = compareReleaseVersion(hostBundleVer, effectiveControlVer) < 0
        const idx = mapped.findIndex((item) => item.id === 'host_bundle')
        const nextCheck = {
          id: 'host_bundle',
          state: outdated ? 'warning' : 'pass',
          code: outdated ? 'gemini_host_bundle_outdated' : null,
        }
        if (idx >= 0) {
          if (outdated || mapped[idx].state === 'pass') mapped[idx] = nextCheck
        } else {
          mapped.push(nextCheck)
        }
      } else if (
        !hostBundleVer &&
        effectiveControlVer &&
        mapped.some((item) => item.id === 'runtime_service') &&
        !mapped.some((item) => item.id === 'host_bundle')
      ) {
        mapped.push({
          id: 'host_bundle',
          state: 'warning',
          code: 'gemini_host_bundle_outdated',
        })
      }
      return mapped
    })(),
    job,
    ...(raw.supports_remote_releases === true ? { supports_remote_releases: true } : {}),
    ...(() => {
      const hostBundleVer = normalizeReleaseVersion(raw.host_bundle_version)
      const rawControlVer = normalizeReleaseVersion(raw.control_plane_version)
      const effectiveControlVer = normalizeReleaseVersion(controlPlaneVersion) || rawControlVer
      const legacyHostDetected =
        !hostBundleVer && Boolean(effectiveControlVer) && raw.checks.some((item) => item?.id === 'runtime_service')
      return {
        ...(hostBundleVer
          ? { host_bundle_version: hostBundleVer }
          : legacyHostDetected
            ? { host_bundle_version: null }
            : {}),
        ...(hostBundleVer || rawControlVer || legacyHostDetected ? { control_plane_version: effectiveControlVer } : {}),
      }
    })(),
  }
}

export function createGeminiMaintenanceHandler({
  json,
  readBody,
  callMaintenance = callGeminiMaintenance,
  controlPlaneVersion = DEFAULT_CONTROL_PLANE_VERSION,
  projectRoot,
  subscription,
  getDownloadBroker = getPurchasedArtifactBroker,
}) {
  return async (req, res, pathname) => {
    res.setHeader('Cache-Control', 'no-store')
    const ok = (data) => json(res, 200, { ok: true, data })
    const fail = (status, code) => json(res, status, { ok: false, error: { code, message: code } })
    const statusRequest = req.method === 'GET' && pathname === ROOT
    try {
      if (statusRequest)
        return ok(
          snapshotView(await callMaintenance('status', {}), {
            controlPlaneVersion,
          }),
        )
      if (pathname !== `${ROOT}/jobs`) return fail(404, 'not_found')
      if (req.method !== 'POST') return fail(405, 'method_not_allowed')
      const body = await readBody(req, 2048)
      if (
        !body ||
        Array.isArray(body) ||
        typeof body !== 'object' ||
        Object.keys(body).some((key) => !['action', 'release_id', 'cli_version'].includes(key)) ||
        !ACTIONS.has(body.action) ||
        (body.release_id !== undefined &&
          (typeof body.release_id !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$/.test(body.release_id))) ||
        (body.cli_version !== undefined &&
          (body.action !== 'update_cli' ||
            body.release_id !== undefined ||
            typeof body.cli_version !== 'string' ||
            !/^\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(body.cli_version)))
      )
        return fail(400, 'gemini_maintenance_invalid_request')
      if (
        body.cli_version === undefined &&
        ['install', 'repair', 'update_cli', 'update_native'].includes(body.action)
      ) {
        try {
          await getDownloadBroker(projectRoot, 'craggemini', { subscription })
        } catch (error) {
          if (error?.status === 403 || /purchase_required/.test(error?.code || '')) {
            throw failure('gemini_purchase_required', 403)
          }
          throw failure('gemini_maintenance_download_unavailable', 503)
        }
      }
      return ok(
        snapshotView(await callMaintenance('jobs', body), {
          controlPlaneVersion,
        }),
      )
    } catch (error) {
      const code = codeOf(error?.code) || 'gemini_maintenance_failed'
      if (
        statusRequest &&
        [
          'gemini_maintenance_unavailable',
          'gemini_maintenance_denied',
          'gemini_maintenance_timeout',
          'gemini_maintenance_transport_error',
          'gemini_maintenance_unsupported_platform',
          'gemini_maintenance_invalid_socket',
        ].includes(code)
      )
        return ok({
          available: false,
          bootstrap_required: code === 'gemini_maintenance_unavailable',
          code,
        })
      return fail(error?.status === 413 ? 413 : [400, 403, 409].includes(error?.status) ? error.status : 503, code)
    }
  }
}
