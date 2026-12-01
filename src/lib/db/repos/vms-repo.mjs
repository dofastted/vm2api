/**
 * vms repository — VM records + OAuth credential mirror.
 *
 * The `vms/*.json` files remain the runtime metadata surface.
 * Live OAuth secrets stay in the slot worker credentials.json.
 * This table mirrors identity / expiry / presence flags only.
 */

import { getDb } from '../database.mjs'
import { SettingsRepo } from './settings-repo.mjs'
import { maybeEncrypt, maybeDecrypt, encryptionEnabled } from '../secure.mjs'
import { hasAccessPresence, hasRefreshPresence, stripCredentialSecrets } from '../../oauth/oauth-credentials.mjs'
import { normalizeOwnerId, vmOriginOf } from '../../admin/resource-owner.mjs'
import { isCodexVm } from '../../vm/vm-kind.mjs'

const ACTIVE_VM_KEY = 'active_vm'
const LIVE_VM_COLUMNS = `id, name, status, schedulable, email, account_uuid, org_uuid,
  oauth_expires_at, oauth_source, proxy_id, claude_code_version, timezone, locale,
  owner_user_id, origin, vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at`

function stripCodexSecrets(codex) {
  if (!codex || typeof codex !== 'object') return codex
  const hasAccess = Boolean(codex.has_access || codex.access_token)
  const hasRefresh = Boolean(codex.has_refresh || codex.refresh_token)
  const next = { ...codex, has_access: hasAccess, has_refresh: hasRefresh }
  delete next.access_token
  delete next.refresh_token
  delete next.id_token
  return next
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
  const safeVm = {
    ...vm,
    claude: safeClaude,
    ...(safeCodex !== undefined ? { codex: safeCodex } : {}),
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
    file_mtime_ms: mtimeMs != null ? Math.floor(mtimeMs) : null,
    synced_at: now,
    created_at: vm.created_at ?? now,
    updated_at: now,
  }
}

export class VmsRepo {
  constructor(db = getDb()) {
    this.db = db
    this.settings = new SettingsRepo(db)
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

  /** Mirror a parsed vm.json object into the table. */
  upsertFromVmJson(vm, { mtimeMs = null } = {}) {
    if (!vm?.id) return null
    const p = buildSafeVmRowParams(vm, mtimeMs, new Date().toISOString())
    this._upsert.run(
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
    )
    return this.get(vm.id)
  }

  /** Returns decoded VM mirror metadata + parsed vm.json (token columns are never read or persisted). */
  get(id) {
    return this._decode(this._get.get(id))
  }

  list() {
    return this._list.all().map((r) => this._decode(r))
  }

  ids() {
    return this.db
      .prepare('SELECT id FROM vms ORDER BY id')
      .all()
      .map((r) => r.id)
  }

  remove(id) {
    return this._remove.run(id).changes > 0
  }

  count() {
    return this.db.prepare('SELECT COUNT(*) c FROM vms').get().c
  }

  getActiveVmId() {
    return this.settings.get(ACTIVE_VM_KEY, null)
  }

  setActiveVmId(id) {
    this.settings.set(ACTIVE_VM_KEY, id)
  }

  clearActiveVmId() {
    this.settings.remove(ACTIVE_VM_KEY)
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
      schedulable: !!row.schedulable,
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
      encrypted: !!row.encrypted,
      file_mtime_ms: row.file_mtime_ms,
      synced_at: row.synced_at,
      created_at: row.created_at,
      updated_at: row.updated_at,
      vm,
    }
  }
}
