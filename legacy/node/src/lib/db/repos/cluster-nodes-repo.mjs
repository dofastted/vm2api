/**
 * cluster_nodes repository — SSH-reachable VPS nodes.
 * Passwords are encrypted at rest via maybeEncrypt. Key-mode nodes store only the
 * unencrypted literal `agent:<id>` in `private_key` with `passphrase` NULL; any other
 * stored key material is never loaded or decrypted and reads back as `privateKey: null`
 * with `keyRebindRequired: true`, so the connector fails closed until an admin rebinds.
 * Credentials never leave through `list()` / `get()`; only `getSecrets()` returns them.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { maybeDecrypt, maybeEncrypt } from '../secure.mjs'
import { isAgentRef } from '../../cluster/ssh-agent-ref.mjs'

const PUBLIC_COLUMNS = [
  'id',
  'label',
  'host',
  'port',
  'username',
  'auth_type',
  'host_key_alg',
  'host_key_sha256',
  'jump_node_id',
  'created_at',
  'updated_at',
]

const CREATOR_COLUMNS = ['created_by_user_id', 'created_by_username', 'created_by_source']
const INSERT_COLUMNS = [
  'id',
  'label',
  'host',
  'port',
  'username',
  'auth_type',
  'password',
  'private_key',
  'passphrase',
  'host_key_alg',
  'host_key_sha256',
  'jump_node_id',
  'created_at',
  'updated_at',
  ...CREATOR_COLUMNS,
]

function invalidCredentials(message) {
  return Object.assign(new TypeError(message), { code: 'invalid_node_credentials' })
}

/** Write boundary: password mode carries no key; key mode carries only `agent:<id>` and no passphrase. */
function credentialColumns(node) {
  const privateKey = node.private_key ?? null
  const passphrase = node.passphrase ?? null
  if (passphrase !== null) throw invalidCredentials('cluster node passphrase must be NULL')
  if (node.auth_type === 'password') {
    if (privateKey !== null) throw invalidCredentials('password-mode cluster node must not carry a private key')
    return { password: maybeEncrypt(node.password ?? null), private_key: null, passphrase: null }
  }
  if (node.auth_type === 'key') {
    if (!isAgentRef(privateKey)) throw invalidCredentials('key-mode cluster node requires an agent:<id> reference')
    if (node.password != null) throw invalidCredentials('key-mode cluster node must not carry a password')
    return { password: null, private_key: privateKey, passphrase: null }
  }
  throw invalidCredentials('cluster node auth_type must be key or password')
}

/** Read boundary: only a literal agent reference is returned; anything else is not decrypted. */
function secretsOf(row) {
  const privateKey = isAgentRef(row.private_key) ? row.private_key : null
  return {
    password: row.auth_type === 'password' ? maybeDecrypt(row.password) : null,
    privateKey,
    passphrase: null,
    keyRebindRequired: row.auth_type === 'key' && privateKey === null,
  }
}

const SECRET_COLUMNS = `auth_type,
  CASE WHEN auth_type = 'password' THEN password END AS password,
  CASE WHEN auth_type = 'key' AND substr(private_key, 1, 6) = 'agent:'
    AND length(private_key) BETWEEN 7 AND 54 THEN private_key END AS private_key`

function nodeInsertValues(node, now) {
  const creds = credentialColumns(node)
  return [
    node.id,
    node.label,
    node.host,
    node.port,
    node.username,
    node.auth_type,
    creds.password,
    creds.private_key,
    creds.passphrase,
    node.host_key_alg,
    node.host_key_sha256,
    node.jump_node_id ?? null,
    now,
    now,
    node.created_by?.user_id ?? null,
    node.created_by?.username ?? null,
    node.created_by?.source ?? null,
  ]
}

function withCreator({ created_by_user_id, created_by_username, created_by_source, ...node }) {
  const created_by = created_by_source
    ? { source: created_by_source, user_id: created_by_user_id, username: created_by_username }
    : null
  return { ...node, created_by }
}

function nextUpdatedAt(expectedUpdatedAt) {
  const previousMs = Date.parse(expectedUpdatedAt)
  if (!Number.isFinite(previousMs)) return null
  return new Date(Math.max(Date.now(), previousMs + 1)).toISOString()
}

export class ClusterNodesRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this._list = db.prepare(`SELECT ${PUBLIC_COLUMNS.join(', ')} FROM cluster_nodes ORDER BY created_at, id`)
    this._get = db.prepare(`SELECT ${PUBLIC_COLUMNS.join(', ')} FROM cluster_nodes WHERE id = ?`)
    this._secrets = db.prepare(`SELECT ${SECRET_COLUMNS} FROM cluster_nodes WHERE id = ?`)
    this._findEndpoint = db.prepare('SELECT id FROM cluster_nodes WHERE host = ? AND port = ? AND username = ?')
    this._dependents = db.prepare('SELECT id FROM cluster_nodes WHERE jump_node_id = ?')
    this._insert = db.prepare(`
      INSERT INTO cluster_nodes (${INSERT_COLUMNS.join(', ')})
      VALUES (${INSERT_COLUMNS.map(() => '?').join(', ')})
    `)
    this._update = db.prepare(`
      UPDATE cluster_nodes SET label = ?, host = ?, port = ?, username = ?, auth_type = ?,
        password = ?, private_key = ?, passphrase = ?, updated_at = ?
      WHERE id = ? AND updated_at = ?
      RETURNING ${PUBLIC_COLUMNS.join(', ')}
    `)
    this._updateLabel = db.prepare(`
      UPDATE cluster_nodes SET label = ?, updated_at = ?
      WHERE id = ? AND updated_at = ?
      RETURNING ${PUBLIC_COLUMNS.join(', ')}
    `)
    this._remove = db.prepare('DELETE FROM cluster_nodes WHERE id = ?')
    this._stmts = new Map()
    this._directLinksCache = null
    this._directLinksCacheGen = 0
  }

  invalidateDirectLinksCache() {
    this._directLinksCacheGen += 1
    this._directLinksCache = null
  }

  _loadDirectLinksCacheSync() {
    if (this._directLinksCache) return this._directLinksCache
    const rows = this._stmt('SELECT node_id, address, port, token, cert_sha256 FROM cluster_node_direct_links').all()
    const map = new Map()
    for (const row of rows) {
      map.set(row.node_id, {
        address: row.address,
        port: row.port,
        token: maybeDecrypt(row.token),
        certSha256: row.cert_sha256 || null,
      })
    }
    this._directLinksCache = map
    return map
  }

  async _loadDirectLinksCacheAsync(pgPool) {
    if (this._directLinksCache) return this._directLinksCache
    const gen = this._directLinksCacheGen
    const { rows } = await pgPool.query(
      'SELECT node_id, address, port, token, cert_sha256 FROM cluster_node_direct_links',
    )
    const map = new Map()
    for (const row of rows) {
      map.set(row.node_id, {
        address: row.address,
        port: row.port,
        token: maybeDecrypt(row.token),
        certSha256: row.cert_sha256 || null,
      })
    }
    if (this._directLinksCacheGen === gen) {
      this._directLinksCache = map
    }
    return map
  }

  list({ includeCreatedBy = false } = {}) {
    if (!includeCreatedBy) return this._list.all().map((row) => ({ ...row }))
    const cols = [...PUBLIC_COLUMNS, ...CREATOR_COLUMNS]
    return this._stmt(`SELECT ${cols.join(', ')} FROM cluster_nodes ORDER BY created_at, id`)
      .all()
      .map(withCreator)
  }

  get(id) {
    const row = this._get.get(id)
    return row ? { ...row } : null
  }

  findByEndpoint(host, port, username) {
    return this._findEndpoint.get(host, port, username)?.id || null
  }

  dependentsOf(id) {
    return this._dependents.all(id).map((row) => row.id)
  }

  getSecrets(id) {
    const row = this._secrets.get(id)
    if (!row) return null
    return secretsOf(row)
  }

  insert(node, now = new Date().toISOString()) {
    this._insert.run(...nodeInsertValues(node, now))
    return this.get(node.id)
  }

  /** Replace normalized connection fields only if the caller's version is still current. */
  update(id, node, expectedUpdatedAt) {
    const creds = credentialColumns(node)
    const now = nextUpdatedAt(expectedUpdatedAt)
    if (!now) return null
    const row = this._update.get(
      node.label,
      node.host,
      node.port,
      node.username,
      node.auth_type,
      creds.password,
      creds.private_key,
      creds.passphrase,
      now,
      id,
      expectedUpdatedAt,
    )
    return row ? { ...row } : null
  }

  /** Rename without reading, decrypting or rewriting stored credentials. */
  updateLabel(id, label, expectedUpdatedAt) {
    const now = nextUpdatedAt(expectedUpdatedAt)
    if (!now) return null
    const row = this._updateLabel.get(label, now, id, expectedUpdatedAt)
    return row ? { ...row } : null
  }

  remove(id) {
    const removed = this._remove.run(id).changes > 0
    if (removed) this.invalidateDirectLinksCache()
    return removed
  }

  // Prepared on first use: callers that only load 026 (older fixtures) never touch this table.
  _stmt(sql) {
    let stmt = this._stmts.get(sql)
    if (!stmt) {
      stmt = this.db.prepare(sql)
      this._stmts.set(sql, stmt)
    }
    return stmt
  }

  /** 'linux' or 'darwin'; null when the node is gone. Detected over SSH, never taken from the form. */
  platform(id) {
    return this._stmt('SELECT platform FROM cluster_nodes WHERE id = ?').get(id)?.platform ?? null
  }

  /** Not a connection edit: leaves updated_at alone so a pending node edit does not conflict. */
  setPlatform(id, platform) {
    return this._stmt('UPDATE cluster_nodes SET platform = ? WHERE id = ?').run(platform, id).changes > 0
  }

  /** node_id → { address, port }; the gate token stays out of listings. */
  directLinks() {
    const cache = this._loadDirectLinksCacheSync()
    const out = new Map()
    for (const [nodeId, entry] of cache) {
      out.set(nodeId, { address: entry.address, port: entry.port })
    }
    return out
  }

  getDirectLink(id) {
    const entry = this._loadDirectLinksCacheSync().get(id)
    return entry ? { ...entry } : null
  }

  setDirectLink(id, { address, port, token }, now = new Date().toISOString()) {
    this._stmt(`
      INSERT INTO cluster_node_direct_links (node_id, address, port, token, updated_at) VALUES (?, ?, ?, ?, ?)
      ON CONFLICT(node_id) DO UPDATE SET address = excluded.address, port = excluded.port,
        token = excluded.token, updated_at = excluded.updated_at
    `).run(id, address, port, maybeEncrypt(token), now)
    this.invalidateDirectLinksCache()
  }

  /** The pin follows the node's gate, not the address: an address edit keeps it. */
  setDirectLinkCert(id, certSha256) {
    this._stmt('UPDATE cluster_node_direct_links SET cert_sha256 = ? WHERE node_id = ?').run(certSha256, id)
    this.invalidateDirectLinksCache()
  }

  clearDirectLink(id) {
    const removed = this._stmt('DELETE FROM cluster_node_direct_links WHERE node_id = ?').run(id).changes > 0
    this.invalidateDirectLinksCache()
    return removed
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async listAsync({ includePlatform = false, includeCreatedBy = false } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      const rows = this.list({ includeCreatedBy })
      if (!includePlatform) return rows
      return rows.map((row) => {
        let platform = null
        try {
          platform = this.platform(row.id)
        } catch {}
        return { ...row, platform }
      })
    }
    const cols = [...PUBLIC_COLUMNS]
    if (includePlatform) cols.push('platform')
    if (includeCreatedBy) cols.push(...CREATOR_COLUMNS)
    const { rows } = await pgPool.query(`SELECT ${cols.join(', ')} FROM cluster_nodes ORDER BY created_at, id`)
    return rows.map((row) => {
      const node = includeCreatedBy ? withCreator(row) : { ...row }
      if (includePlatform) node.platform = row.platform ?? null
      return node
    })
  }

  async getAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(id)
    const { rows } = await pgPool.query(`SELECT ${PUBLIC_COLUMNS.join(', ')} FROM cluster_nodes WHERE id = $1`, [id])
    return rows[0] ? { ...rows[0] } : null
  }

  async findByEndpointAsync(host, port, username) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.findByEndpoint(host, port, username)
    const { rows } = await pgPool.query(
      'SELECT id FROM cluster_nodes WHERE host = $1 AND port = $2 AND username = $3',
      [host, port, username],
    )
    return rows[0]?.id || null
  }

  async dependentsOfAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.dependentsOf(id)
    const { rows } = await pgPool.query('SELECT id FROM cluster_nodes WHERE jump_node_id = $1', [id])
    return rows.map((row) => row.id)
  }

  async getSecretsAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getSecrets(id)
    const { rows } = await pgPool.query(`SELECT ${SECRET_COLUMNS} FROM cluster_nodes WHERE id = $1`, [id])
    const row = rows[0]
    if (!row) return null
    return secretsOf(row)
  }

  async insertAsync(node, now = new Date().toISOString()) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert(node, now)
    const { rows } = await pgPool.query(
      `INSERT INTO cluster_nodes (${INSERT_COLUMNS.join(', ')})
       VALUES (${INSERT_COLUMNS.map((_, index) => '$' + (index + 1)).join(', ')})
       RETURNING ${PUBLIC_COLUMNS.join(', ')}`,
      nodeInsertValues(node, now),
    )
    notifyPrimaryTablesMutated(this.db, ['cluster_nodes'])
    return rows[0] ? { ...rows[0] } : null
  }

  async updateAsync(id, node, expectedUpdatedAt) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(id, node, expectedUpdatedAt)
    const creds = credentialColumns(node)
    const now = nextUpdatedAt(expectedUpdatedAt)
    if (!now) return null
    const { rows } = await pgPool.query(
      `UPDATE cluster_nodes SET label = $1, host = $2, port = $3, username = $4, auth_type = $5,
         password = $6, private_key = $7, passphrase = $8, updated_at = $9
       WHERE id = $10 AND updated_at = $11
       RETURNING ${PUBLIC_COLUMNS.join(', ')}`,
      [
        node.label,
        node.host,
        node.port,
        node.username,
        node.auth_type,
        creds.password,
        creds.private_key,
        creds.passphrase,
        now,
        id,
        expectedUpdatedAt,
      ],
    )
    if (rows[0]) notifyPrimaryTablesMutated(this.db, ['cluster_nodes'])
    return rows[0] ? { ...rows[0] } : null
  }

  async updateLabelAsync(id, label, expectedUpdatedAt) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateLabel(id, label, expectedUpdatedAt)
    const now = nextUpdatedAt(expectedUpdatedAt)
    if (!now) return null
    const { rows } = await pgPool.query(
      `UPDATE cluster_nodes SET label = $1, updated_at = $2
       WHERE id = $3 AND updated_at = $4
       RETURNING ${PUBLIC_COLUMNS.join(', ')}`,
      [label, now, id, expectedUpdatedAt],
    )
    if (rows[0]) notifyPrimaryTablesMutated(this.db, ['cluster_nodes'])
    return rows[0] ? { ...rows[0] } : null
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const res = await pgPool.query('DELETE FROM cluster_nodes WHERE id = $1', [id])
    const removed = (res.rowCount || 0) > 0
    if (removed) {
      this.invalidateDirectLinksCache()
      notifyPrimaryTablesMutated(this.db, ['cluster_nodes'])
    }
    return removed
  }

  async platformAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.platform(id)
    const { rows } = await pgPool.query('SELECT platform FROM cluster_nodes WHERE id = $1', [id])
    return rows[0]?.platform ?? null
  }

  async setPlatformAsync(id, platform) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setPlatform(id, platform)
    const res = await pgPool.query('UPDATE cluster_nodes SET platform = $1 WHERE id = $2', [platform, id])
    const changed = (res.rowCount || 0) > 0
    if (changed) notifyPrimaryTablesMutated(this.db, ['cluster_nodes'])
    return changed
  }

  async directLinksAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.directLinks()
    const cache = await this._loadDirectLinksCacheAsync(pgPool)
    const out = new Map()
    for (const [nodeId, entry] of cache) {
      out.set(nodeId, { address: entry.address, port: entry.port })
    }
    return out
  }

  async getDirectLinkAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getDirectLink(id)
    const entry = (await this._loadDirectLinksCacheAsync(pgPool)).get(id)
    return entry ? { ...entry } : null
  }

  async setDirectLinkAsync(id, { address, port, token }, now = new Date().toISOString()) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setDirectLink(id, { address, port, token }, now)
    await pgPool.query(
      `INSERT INTO cluster_node_direct_links (node_id, address, port, token, updated_at)
       VALUES ($1, $2, $3, $4, $5)
       ON CONFLICT(node_id) DO UPDATE SET address = excluded.address, port = excluded.port,
         token = excluded.token, updated_at = excluded.updated_at`,
      [id, address, port, maybeEncrypt(token), now],
    )
    this.invalidateDirectLinksCache()
    notifyPrimaryTablesMutated(this.db, ['cluster_node_direct_links'])
  }

  async setDirectLinkCertAsync(id, certSha256) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setDirectLinkCert(id, certSha256)
    await pgPool.query('UPDATE cluster_node_direct_links SET cert_sha256 = $1 WHERE node_id = $2', [certSha256, id])
    this.invalidateDirectLinksCache()
    notifyPrimaryTablesMutated(this.db, ['cluster_node_direct_links'])
  }

  async clearDirectLinkAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.clearDirectLink(id)
    const res = await pgPool.query('DELETE FROM cluster_node_direct_links WHERE node_id = $1', [id])
    const removed = (res.rowCount || 0) > 0
    this.invalidateDirectLinksCache()
    if (removed) notifyPrimaryTablesMutated(this.db, ['cluster_node_direct_links'])
    return removed
  }
}
