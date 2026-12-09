/**
 * vms repository — VM records + OAuth credential mirror.
 *
 * The `vms/*.json` files remain the runtime metadata surface.
 * Live OAuth secrets stay in the slot worker credentials.json.
 * This table mirrors identity / expiry / presence flags only.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { SettingsRepo } from './settings-repo.mjs'
import { maybeEncrypt, maybeDecrypt, encryptionEnabled } from '../secure.mjs'
import { hasAccessPresence, hasRefreshPresence, stripCredentialSecrets } from '../../oauth/oauth-credentials.mjs'
import { normalizeOwnerId, vmOriginOf } from '../../admin/resource-owner.mjs'
import { isCodexVm } from '../../vm/vm-kind.mjs'

const ACTIVE_VM_KEY = 'active_vm'
const LIVE_VM_COLUMNS = `id, name, status, schedulable, email, account_uuid, org_uuid,
  oauth_expires_at, oauth_source, proxy_id, claude_code_version, timezone, locale,
  owner_user_id, origin, vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at`

const CODEX_SECRET_KEYS = new Set([
  'access_token',
  'refresh_token',
  'id_token',
  'accessToken',
  'refreshToken',
  'idToken',
  'OPENAI_API_KEY',
  'openai_api_key',
  'api_key',
  'apiKey',
])
const PROTOTYPE_KEYS = new Set(['__proto__', 'constructor', 'prototype'])
const MAX_SANITIZE_DEPTH = 16

function nonEmptySecret(val) {
  return typeof val === 'string' && val.trim().length > 0
}

function sanitizeCodexNode(val, flags, active, depth) {
  if (depth > MAX_SANITIZE_DEPTH) return null
  if (val == null || typeof val !== 'object') return val
  if (active.has(val)) return null
  active.add(val)
  try {
    if (Array.isArray(val)) {
      return val.map((item) => sanitizeCodexNode(item, flags, active, depth + 1))
    }
    const out = {}
    for (const [k, v] of Object.entries(val)) {
      if (PROTOTYPE_KEYS.has(k)) continue
      if (k === 'access_token' || k === 'accessToken') {
        if (nonEmptySecret(v)) flags.hasAccess = true
        continue
      }
      if (k === 'refresh_token' || k === 'refreshToken') {
        if (nonEmptySecret(v)) flags.hasRefresh = true
        continue
      }
      if (CODEX_SECRET_KEYS.has(k)) continue
      out[k] = sanitizeCodexNode(v, flags, active, depth + 1)
    }
    return out
  } finally {
    active.delete(val)
  }
}

function stripCodexSecrets(codex) {
  if (!codex || typeof codex !== 'object' || Array.isArray(codex)) return codex
  const flags = {
    hasAccess: Boolean(codex.has_access),
    hasRefresh: Boolean(codex.has_refresh),
  }
  const sanitized = sanitizeCodexNode(codex, flags, new Set(), 0)
  return {
    ...sanitized,
    has_access: flags.hasAccess,
    has_refresh: flags.hasRefresh,
  }
}

function normalizeMtimeMs(val) {
  if (val == null || val === '' || typeof val === 'boolean') return null
  const n = Number(val)
  return Number.isFinite(n) ? Math.floor(n) : null
}

/**
 * SSOT safe column/blob builder for `vms` table mirror (used by both `VmsRepo`
 * and async `vm-db-sync.mjs`). Never persists raw OAuth tokens into DB columns.
 */
export function buildSafeVmRowParams(vm, mtimeMs = null, now = new Date().toISOString()) {
  const c = vm.claude || {}
  const safeClaude = stripCredentialSecrets({
    ...c,
    has_access: hasAccessPresence(c),
    has_refresh: hasRefreshPresence(c),
  })
  const codex = isCodexVm(vm)
  const safeCodex = vm.codex && typeof vm.codex === 'object' ? stripCodexSecrets(vm.codex) : vm.codex
  const safeVm = stripCredentialSecrets({
    ...vm,
    claude: safeClaude,
    ...(safeCodex !== undefined ? { codex: safeCodex } : {}),
  })
  for (const k of CODEX_SECRET_KEYS) {
    delete safeVm[k]
  }
  const enc = encryptionEnabled()
  const email = codex ? safeCodex?.email || vm.email || null : (safeClaude.email ?? null)
  const accountUuid = codex ? null : (safeClaude.account_uuid ?? null)
  const orgUuid = codex ? safeCodex?.chatgpt_account_id || null : (safeClaude.org_uuid ?? null)
  const expiresRaw = codex ? (safeCodex?.expires_at ?? vm.expires_at) : c.expires_at
  const oauthSource = codex ? 'codex-credentials' : (safeClaude.source ?? null)
  return {
    id: String(vm.id),
    name: vm.name ?? null,
    status: vm.status ?? null,
    schedulable: vm.schedulable === false ? 0 : 1,
    email,
    account_uuid: accountUuid,
    org_uuid: orgUuid,
    oauth_expires_at: expiresRaw != null && expiresRaw !== '' ? String(expiresRaw) : null,
    oauth_source: oauthSource,
    proxy_id: vm.proxy?.id ?? null,
    claude_code_version: vm.claude_code_version ?? null,
    timezone: vm.timezone ?? null,
    locale: vm.locale ?? null,
    owner_user_id: normalizeOwnerId(vm.owner_user_id),
    origin: vmOriginOf(vm),
    vm_json: enc ? maybeEncrypt(JSON.stringify(safeVm)) : JSON.stringify(safeVm),
    encrypted: enc ? 1 : 0,
    file_mtime_ms: normalizeMtimeMs(mtimeMs),
    synced_at: now,
    created_at: vm.created_at ?? now,
    updated_at: now,
  }
}

const PG_UPSERT_SQL = `
  INSERT INTO vms (
    id, name, status, schedulable, email, account_uuid, org_uuid,
    oauth_expires_at, oauth_source,
    proxy_id, claude_code_version, timezone, locale,
    owner_user_id, origin,
    vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at
  ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21)
  ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name, status = EXCLUDED.status, schedulable = EXCLUDED.schedulable,
    email = EXCLUDED.email, account_uuid = EXCLUDED.account_uuid, org_uuid = EXCLUDED.org_uuid,
    oauth_expires_at = EXCLUDED.oauth_expires_at,
    oauth_source = EXCLUDED.oauth_source, proxy_id = EXCLUDED.proxy_id,
    claude_code_version = EXCLUDED.claude_code_version, timezone = EXCLUDED.timezone,
    locale = EXCLUDED.locale, owner_user_id = EXCLUDED.owner_user_id, origin = EXCLUDED.origin,
    vm_json = EXCLUDED.vm_json, encrypted = EXCLUDED.encrypted,
    file_mtime_ms = EXCLUDED.file_mtime_ms, synced_at = EXCLUDED.synced_at,
    updated_at = EXCLUDED.updated_at
  RETURNING ${LIVE_VM_COLUMNS}
`

function vmParamArray(p) {
  return [
    p.id,
    p.name,
    p.status,
    p.schedulable,
    p.email,
    p.account_uuid,
    p.org_uuid,
    p.oauth_expires_at,
    p.oauth_source,
    p.proxy_id,
    p.claude_code_version,
    p.timezone,
    p.locale,
    p.owner_user_id,
    p.origin,
    p.vm_json,
    p.encrypted,
    p.file_mtime_ms,
    p.synced_at,
    p.created_at,
    p.updated_at,
  ]
}

export class VmsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this.settings = new SettingsRepo(db, { pgPool })
    this._get = db.prepare(`SELECT ${LIVE_VM_COLUMNS} FROM vms WHERE id = ?`)
    this._list = db.prepare(`SELECT ${LIVE_VM_COLUMNS} FROM vms ORDER BY id`)
    this._remove = db.prepare('DELETE FROM vms WHERE id = ?')
    this._upsert = db.prepare(`
      INSERT INTO vms (
        id, name, status, schedulable, email, account_uuid, org_uuid,
        oauth_expires_at, oauth_source,
        proxy_id, claude_code_version, timezone, locale,
        owner_user_id, origin,
        vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(id) DO UPDATE SET
        name = excluded.name, status = excluded.status, schedulable = excluded.schedulable,
        email = excluded.email, account_uuid = excluded.account_uuid, org_uuid = excluded.org_uuid,
        oauth_expires_at = excluded.oauth_expires_at,
        oauth_source = excluded.oauth_source, proxy_id = excluded.proxy_id,
        claude_code_version = excluded.claude_code_version, timezone = excluded.timezone,
        locale = excluded.locale, owner_user_id = excluded.owner_user_id, origin = excluded.origin,
        vm_json = excluded.vm_json, encrypted = excluded.encrypted,
        file_mtime_ms = excluded.file_mtime_ms, synced_at = excluded.synced_at,
        updated_at = excluded.updated_at
    `)
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  /** Mirror a parsed vm.json object into the table. */
  upsertFromVmJson(vm, { mtimeMs = null } = {}) {
    if (!vm?.id) return null
    const p = buildSafeVmRowParams(vm, mtimeMs, new Date().toISOString())
    this._upsert.run(...vmParamArray(p))
    notifyPrimaryTablesMutated(this.db, ['vms'])
    return this.get(vm.id)
  }

  async upsertFromVmJsonAsync(vm, { mtimeMs = null } = {}) {
    if (!vm?.id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.upsertFromVmJson(vm, { mtimeMs })
    const p = buildSafeVmRowParams(vm, mtimeMs, new Date().toISOString())
    const res = await pgPool.query(PG_UPSERT_SQL, vmParamArray(p))
    notifyPrimaryTablesMutated(this.db, ['vms'])
    return this._decode(res?.rows?.[0] || null)
  }

  /** Returns decoded VM mirror metadata + parsed vm.json (token columns are never read or persisted). */
  get(id) {
    return this._decode(this._get.get(id))
  }

  async getAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(id)
    const res = await pgPool.query(`SELECT ${LIVE_VM_COLUMNS} FROM vms WHERE id = $1`, [id])
    return this._decode(res?.rows?.[0] || null)
  }

  list() {
    return this._list.all().map((r) => this._decode(r))
  }

  async listAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list()
    const res = await pgPool.query(`SELECT ${LIVE_VM_COLUMNS} FROM vms ORDER BY id`)
    return (res?.rows || []).map((r) => this._decode(r))
  }

  ids() {
    return this.db
      .prepare('SELECT id FROM vms ORDER BY id')
      .all()
      .map((r) => r.id)
  }

  async idsAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.ids()
    const res = await pgPool.query('SELECT id FROM vms ORDER BY id')
    return (res?.rows || []).map((r) => r.id)
  }

  remove(id) {
    const removed = this._remove.run(id).changes > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['vms'])
    return removed
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const res = await pgPool.query('DELETE FROM vms WHERE id = $1', [id])
    const removed = (res?.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['vms'])
    return removed
  }

  count() {
    return Number(this.db.prepare('SELECT COUNT(*) c FROM vms').get()?.c || 0)
  }

  async countAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.count()
    const res = await pgPool.query('SELECT COUNT(*)::int AS c FROM vms')
    return Number(res?.rows?.[0]?.c || 0)
  }

  getActiveVmId() {
    return this.settings.get(ACTIVE_VM_KEY, null)
  }

  async getActiveVmIdAsync() {
    return this.settings.getAsync(ACTIVE_VM_KEY, null)
  }

  setActiveVmId(id) {
    this.settings.set(ACTIVE_VM_KEY, id)
  }

  async setActiveVmIdAsync(id) {
    await this.settings.setAsync(ACTIVE_VM_KEY, id)
  }

  clearActiveVmId() {
    this.settings.remove(ACTIVE_VM_KEY)
  }

  async clearActiveVmIdAsync() {
    await this.settings.removeAsync(ACTIVE_VM_KEY)
  }

  _decode(row) {
    if (!row) return null
    let vm = null
    try {
      vm = JSON.parse(maybeDecrypt(row.vm_json))
    } catch {
      vm = null
    }
    return {
      id: row.id,
      name: row.name,
      status: row.status,
      schedulable: Boolean(row.schedulable) && String(row.schedulable) !== '0',
      email: row.email,
      account_uuid: row.account_uuid,
      org_uuid: row.org_uuid,
      // Compatibility shape: legacy token columns remain NULL in schema and are never read/decrypted.
      access_token: null,
      refresh_token: null,
      session_key: null,
      oauth_expires_at: row.oauth_expires_at,
      oauth_source: row.oauth_source,
      proxy_id: row.proxy_id,
      claude_code_version: row.claude_code_version,
      timezone: row.timezone,
      locale: row.locale,
      owner_user_id: row.owner_user_id ?? null,
      origin: row.origin ?? null,
      encrypted: row.encrypted === true || Number(row.encrypted) === 1,
      file_mtime_ms: normalizeMtimeMs(row.file_mtime_ms),
      synced_at: row.synced_at,
      created_at: row.created_at,
      updated_at: row.updated_at,
      vm,
    }
  }
}
