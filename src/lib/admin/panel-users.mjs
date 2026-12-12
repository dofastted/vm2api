/**
 * Panel operator accounts: scrypt passwords + admin/super/user roles.
 *
 * Env KIN_ADMIN_USER / KIN_ADMIN_PASSWORD seed the first admin when missing.
 * After that, the database hash is the source of truth (panel can change it).
 */

import crypto from 'node:crypto'
import { resolveStoreDb } from '../db/database.mjs'
import { UsersRepo } from '../db/repos/users-repo.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { notifyPrimaryTablesMutated } from '../db/pg/repo-helper.mjs'
import { clampVmCreateQuota } from './resource-owner.mjs'
import { reclaimAssignedVms } from '../vm/vm-registry.mjs'
import { disableTwoFactor, disableTwoFactorAsync } from '../core/panel-2fa.mjs'
import {
  LEGACY_INSECURE_PANEL_ADMIN_PASSWORD,
  isInsecurePanelAdminPassword,
} from '../core/panel-credentials.mjs'

export const PANEL_ROLES = ['admin', 'super', 'user']

const SCRYPT_N = 16384
const SCRYPT_R = 8
const SCRYPT_P = 1
const KEYLEN = 32
const USERNAME_RE = /^[a-zA-Z][a-zA-Z0-9._-]{1,31}$/
// users.concurrency caps the summed inflight requests of all of a user's keys (api-keys canAccept); 0 = no cap.
const USER_CONCURRENCY_MIN = 0
const USER_CONCURRENCY_MAX = 1000

function nowIso() {
  return new Date().toISOString()
}

function isUniqueViolation(err) {
  if (!err) return false
  if (err.code === '23505') return true
  return /duplicate key value violates unique constraint|UNIQUE constraint failed/i.test(String(err.message || ''))
}

function usernameExistsError() {
  const err = new Error('用户名已存在')
  err.code = 'username_exists'
  return err
}

export function normalizeUsername(username) {
  return String(username || '').trim()
}

export function normalizeRole(role) {
  const r = String(role || '')
    .trim()
    .toLowerCase()
  if (r === 'viewer' || r === 'readonly' || r === '普通') return 'user'
  if (r === '管理员') return 'admin'
  return r
}

export function isPanelRole(role) {
  return PANEL_ROLES.includes(normalizeRole(role))
}

export function hashPassword(password) {
  const salt = crypto.randomBytes(16)
  const hash = crypto.scryptSync(String(password), salt, KEYLEN, {
    N: SCRYPT_N,
    r: SCRYPT_R,
    p: SCRYPT_P,
  })
  return `scrypt$${SCRYPT_N}$${SCRYPT_R}$${SCRYPT_P}$${salt.toString('hex')}$${hash.toString('hex')}`
}

export function verifyPassword(password, stored) {
  const parts = String(stored || '').split('$')
  if (parts[0] !== 'scrypt' || parts.length !== 6) return false
  const N = Number(parts[1])
  const r = Number(parts[2])
  const p = Number(parts[3])
  if (!Number.isFinite(N) || !Number.isFinite(r) || !Number.isFinite(p)) return false
  try {
    const salt = Buffer.from(parts[4], 'hex')
    const expected = Buffer.from(parts[5], 'hex')
    if (!salt.length || !expected.length) return false
    const actual = crypto.scryptSync(String(password), salt, expected.length, { N, r, p })
    return actual.length === expected.length && crypto.timingSafeEqual(actual, expected)
  } catch {
    return false
  }
}

function rotateLegacyAdminPassword(rec, password) {
  if (rec?.role !== 'admin') return null
  if (!verifyPassword(LEGACY_INSECURE_PANEL_ADMIN_PASSWORD, rec.password_hash)) return null
  return { ...rec, password_hash: hashPassword(password), updated_at: nowIso() }
}

function assertUsername(username) {
  const name = normalizeUsername(username)
  if (!USERNAME_RE.test(name)) {
    const err = new Error('用户名为 2–32 位，需字母开头，仅字母数字 . _ -')
    err.code = 'invalid_username'
    throw err
  }
  return name
}

function assertPassword(password) {
  const pass = String(password ?? '')
  if (pass.length < 8) {
    const err = new Error('密码至少 8 位')
    err.code = 'invalid_password'
    throw err
  }
  if (pass.length > 128) {
    const err = new Error('密码过长')
    err.code = 'invalid_password'
    throw err
  }
  return pass
}

function assertConcurrency(value) {
  if (!Number.isInteger(value) || value < USER_CONCURRENCY_MIN || value > USER_CONCURRENCY_MAX) {
    const err = new Error(`并发须为 ${USER_CONCURRENCY_MIN}–${USER_CONCURRENCY_MAX} 的整数（0 表示不限）`)
    err.code = 'invalid_concurrency'
    throw err
  }
  return value
}

function assertRole(role) {
  const r = normalizeRole(role)
  if (!isPanelRole(r)) {
    const err = new Error('角色必须是 admin / super / user')
    err.code = 'invalid_role'
    throw err
  }
  return r
}

export function publicUserView(rec) {
  if (!rec) return null
  return {
    id: rec.id,
    username: rec.username,
    role: rec.role,
    enabled: rec.enabled !== false,
    vm_create_quota: clampVmCreateQuota(rec.vm_create_quota, 0),
    concurrency: Number(rec.concurrency) || 0,
    created_at: rec.created_at,
    updated_at: rec.updated_at,
    last_login_at: rec.last_login_at || null,
  }
}

export class PanelUserStore {
  constructor({ dataDir, db, projectRoot = null, pgPool = null } = {}) {
    this.db = resolveStoreDb({ db, dataDir })
    this._pgPool = pgPool || null
    this.repo = new UsersRepo(this.db, this._pgPool ? { pgPool: this._pgPool } : undefined)
    this.projectRoot = projectRoot
  }

  rebind(db, { pgPool = this._pgPool } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this.repo = new UsersRepo(db, this._pgPool ? { pgPool: this._pgPool } : undefined)
    getCacheRuntime()
      .entity.invalidateUsers()
      .catch(() => {})
    notifyPrimaryTablesMutated(db, ['users'])
  }

  list() {
    return this.repo.list().map(publicUserView)
  }

  async listAsync() {
    return (await this.repo.listAsync()).map(publicUserView)
  }

  getById(id) {
    return this.repo.getById(id)
  }

  getByIdAsync(id) {
    return this.repo.getByIdAsync(id)
  }

  getByUsername(username) {
    return this.repo.getByUsername(username)
  }

  getByUsernameAsync(username) {
    return this.repo.getByUsernameAsync(username)
  }

  countEnabledAdmins() {
    return this.repo.countEnabledRole('admin')
  }

  countEnabledAdminsAsync() {
    return this.repo.countEnabledRoleAsync('admin')
  }

  bootstrapFromEnv({ username, password } = {}) {
    const name = normalizeUsername(username)
    if (!name || !password || isInsecurePanelAdminPassword(password)) return null
    const existing = this.repo.getByUsername(name)
    if (existing) {
      const rotated = rotateLegacyAdminPassword(existing, password)
      return publicUserView(rotated ? this.repo.update(rotated) : existing)
    }
    // Import the already accepted env credential; new passwords still go through assertPassword.
    try {
      return publicUserView(
        this.repo.insert({
          id: crypto.randomUUID(),
          username: assertUsername(name),
          password_hash: hashPassword(password),
          role: 'admin',
          enabled: true,
          vm_create_quota: 0,
          created_at: nowIso(),
          updated_at: nowIso(),
          last_login_at: null,
        }),
      )
    } catch (err) {
      if (isUniqueViolation(err)) {
        const raced = this.repo.getByUsername(name)
        if (raced) {
          const rotated = rotateLegacyAdminPassword(raced, password)
          return publicUserView(rotated ? this.repo.update(rotated) : raced)
        }
      }
      throw err
    }
  }

  async bootstrapFromEnvAsync({ username, password } = {}) {
    const name = normalizeUsername(username)
    if (!name || !password || isInsecurePanelAdminPassword(password)) return null
    const existing = await this.repo.getByUsernameAsync(name)
    if (existing) {
      const rotated = rotateLegacyAdminPassword(existing, password)
      return publicUserView(rotated ? await this.repo.updateAsync(rotated) : existing)
    }
    try {
      return publicUserView(
        await this.repo.insertAsync({
          id: crypto.randomUUID(),
          username: assertUsername(name),
          password_hash: hashPassword(password),
          role: 'admin',
          enabled: true,
          vm_create_quota: 0,
          created_at: nowIso(),
          updated_at: nowIso(),
          last_login_at: null,
        }),
      )
    } catch (err) {
      if (isUniqueViolation(err)) {
        const raced = await this.repo.getByUsernameAsync(name)
        if (raced) {
          const rotated = rotateLegacyAdminPassword(raced, password)
          return publicUserView(rotated ? await this.repo.updateAsync(rotated) : raced)
        }
      }
      throw err
    }
  }

  authenticate(username, password) {
    const rec = this.repo.getByUsername(username)
    if (!rec || rec.enabled === false) return null
    if (!verifyPassword(password, rec.password_hash)) return null
    const touched = this.repo.touchLastLogin(rec.id, nowIso())
    if (!touched || touched.enabled === false) return null
    return publicUserView(touched)
  }

  async authenticateAsync(username, password) {
    const rec = await this.repo.getByUsernameAsync(username)
    if (!rec || rec.enabled === false) return null
    if (!verifyPassword(password, rec.password_hash)) return null
    const touched = await this.repo.touchLastLoginAsync(rec.id, nowIso())
    if (!touched || touched.enabled === false) return null
    return publicUserView(touched)
  }

  create({ username, password, role = 'user', enabled = true, vm_create_quota = 0, concurrency } = {}) {
    const name = assertUsername(username)
    if (this.repo.getByUsername(name)) {
      throw usernameExistsError()
    }
    const limit = concurrency == null ? null : assertConcurrency(concurrency)
    const rec = {
      id: crypto.randomUUID(),
      username: name,
      password_hash: hashPassword(assertPassword(password)),
      role: assertRole(role),
      enabled: enabled !== false,
      vm_create_quota: clampVmCreateQuota(vm_create_quota, 0),
      concurrency: limit,
      created_at: nowIso(),
      updated_at: nowIso(),
      last_login_at: null,
    }
    try {
      return this.repo.insert(rec)
    } catch (err) {
      if (isUniqueViolation(err)) throw usernameExistsError()
      throw err
    }
  }

  async createAsync({ username, password, role = 'user', enabled = true, vm_create_quota = 0, concurrency } = {}) {
    const name = assertUsername(username)
    if (await this.repo.getByUsernameAsync(name)) {
      throw usernameExistsError()
    }
    const limit = concurrency == null ? null : assertConcurrency(concurrency)
    const rec = {
      id: crypto.randomUUID(),
      username: name,
      password_hash: hashPassword(assertPassword(password)),
      role: assertRole(role),
      enabled: enabled !== false,
      vm_create_quota: clampVmCreateQuota(vm_create_quota, 0),
      concurrency: limit,
      created_at: nowIso(),
      updated_at: nowIso(),
      last_login_at: null,
    }
    try {
      return await this.repo.insertAsync(rec)
    } catch (err) {
      if (isUniqueViolation(err)) throw usernameExistsError()
      throw err
    }
  }

  _buildUpdatedUser(rec, patch, { actorId = null, enabledAdmins = 0 } = {}) {
    const next = { ...rec }
    if (patch.role != null) {
      const role = assertRole(patch.role)
      if (rec.role === 'admin' && role !== 'admin' && enabledAdmins <= 1) {
        const err = new Error('不能取消最后一个管理员')
        err.code = 'last_admin'
        throw err
      }
      next.role = role
    }
    if (patch.enabled != null) {
      const enabled = !!patch.enabled
      if (rec.role === 'admin' && rec.enabled && !enabled && enabledAdmins <= 1) {
        const err = new Error('不能停用最后一个管理员')
        err.code = 'last_admin'
        throw err
      }
      if (actorId && actorId === rec.id && !enabled) {
        const err = new Error('不能停用当前登录账号')
        err.code = 'self_disable'
        throw err
      }
      next.enabled = enabled
    }
    if (patch.password != null && String(patch.password) !== '') {
      next.password_hash = hashPassword(assertPassword(patch.password))
    }
    if (patch.vm_create_quota != null) {
      next.vm_create_quota = clampVmCreateQuota(patch.vm_create_quota, rec.vm_create_quota || 0)
    }
    if (patch.concurrency != null) {
      next.concurrency = assertConcurrency(patch.concurrency)
    }
    next.updated_at = nowIso()
    return next
  }

  update(id, patch = {}, { actorId = null } = {}) {
    const rec = this.repo.getById(id)
    if (!rec) return null
    const needsAdminCount =
      (patch.role != null && rec.role === 'admin') || (patch.enabled != null && rec.role === 'admin' && rec.enabled)
    const enabledAdmins = needsAdminCount ? this.countEnabledAdmins() : 2
    const next = this._buildUpdatedUser(rec, patch, { actorId, enabledAdmins })
    return this.repo.update(next)
  }

  async updateAsync(id, patch = {}, { actorId = null } = {}) {
    const rec = await this.repo.getByIdAsync(id)
    if (!rec) return null
    const needsAdminCount =
      (patch.role != null && rec.role === 'admin') || (patch.enabled != null && rec.role === 'admin' && rec.enabled)
    const enabledAdmins = needsAdminCount ? await this.countEnabledAdminsAsync() : 2
    const next = this._buildUpdatedUser(rec, patch, { actorId, enabledAdmins })
    return this.repo.updateAsync(next)
  }

  remove(id, { actorId = null } = {}) {
    const rec = this.repo.getById(id)
    if (!rec) return false
    if (actorId && actorId === rec.id) {
      const err = new Error('不能删除当前登录账号')
      err.code = 'self_delete'
      throw err
    }
    if (rec.role === 'admin' && rec.enabled && this.countEnabledAdmins() <= 1) {
      const err = new Error('不能删除最后一个管理员')
      err.code = 'last_admin'
      throw err
    }
    // Validate deletion first; a failed slot write must leave the user available for retry.
    if (this.projectRoot) reclaimAssignedVms(this.projectRoot, new Set([rec.id]))
    const removed = this.repo.remove(id)
    if (removed) disableTwoFactor(rec.username, { db: this.db })
    return removed
  }

  async removeAsync(id, { actorId = null } = {}) {
    const rec = await this.repo.getByIdAsync(id)
    if (!rec) return false
    if (actorId && actorId === rec.id) {
      const err = new Error('不能删除当前登录账号')
      err.code = 'self_delete'
      throw err
    }
    if (rec.role === 'admin' && rec.enabled && (await this.countEnabledAdminsAsync()) <= 1) {
      const err = new Error('不能删除最后一个管理员')
      err.code = 'last_admin'
      throw err
    }
    if (this.projectRoot) reclaimAssignedVms(this.projectRoot, new Set([rec.id]))
    const removed = await this.repo.removeAsync(id)
    if (removed) await disableTwoFactorAsync(rec.username, { db: this.db, pgPool: this._pgPool })
    return removed
  }
}
