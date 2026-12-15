/**
 * Full-scene evidence for problem requests only.
 *
 * Normal successful requests are not archived. The store keeps:
 * - `refusal`: the complete (redacted) request body of every upstream refusal;
 * - `auth_event`: the request that hit a credential revocation / auth failure;
 * - `session_snapshot`: one rolling "last complete request" per session, so the
 *   context that preceded a later refusal or account ban still exists. Because
 *   Claude Code resends the whole conversation each turn, one body is the full
 *   scene (system prompt, CLAUDE.md, skills, tools, history, tool results).
 *
 * Snapshots are coalesced in memory and flushed on a timer, so the steady-state
 * cost is at most one gzip file per active session per flush interval. A
 * refusal flushes and holds its session's snapshot as the pre-refusal baseline.
 *
 * An account event (revoked / 401 / ban) pins all of that account's evidence
 * from the last `pin_window_days` for `pin_days` (30–90). Pinned rows are never
 * removed by retention or byte-budget cleanup; an operator unpins them after
 * the investigation.
 *
 * Bodies are stored as gzip files under `<dataDir>/evidence/<day>/`; the DB
 * only keeps metadata (`evidence_files`). Bodies come from the inbound request
 * (what the client sent); gateway identity rewrites are not included.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import zlib from 'node:zlib'
import { promisify } from 'node:util'
import { redactSecrets } from '../core/security.mjs'
import { getDb } from '../db/database.mjs'
import {
  EVIDENCE_KIND_AUTH_EVENT,
  EVIDENCE_KIND_REFUSAL,
  EVIDENCE_KIND_SESSION_SNAPSHOT,
  EvidenceFilesRepo,
} from '../db/repos/evidence-files-repo.mjs'
import { redactImagePayloads } from './request-log.mjs'

const gzip = promisify(zlib.gzip)
const gunzip = promisify(zlib.gunzip)

export const EVIDENCE_PIN_DAYS_MIN = 30
export const EVIDENCE_PIN_DAYS_MAX = 90
const DEFAULTS = Object.freeze({
  enabled: true,
  pin_days: 60,
  pin_window_days: 7,
  refusal_retain_days: 30,
  snapshot_retain_days: 7,
  max_body_mb: 64,
  max_total_mb: 10240,
  snapshot_flush_ms: 60_000,
  max_pending_mb: 128,
})

// Refusals replayed by the gateway itself never reached the model; only the
// original upstream refusal carries new Claude-visible content.
const GATEWAY_REPLAY_BLOCKED_BY = new Set(['exact', 'similar', 'device', 'session'])
const GATEWAY_LOCAL_REFUSAL_CODES = new Set([
  'policy_blocked',
  'risk_tool_blocked',
  'system_prompt_rewrite_blocked',
  'distill_blocked',
])
const AUTH_EVENT_RE =
  /token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|account (?:has been )?(?:disabled|suspended|banned)|organization (?:has been )?disabled/i
const ACCOUNT_END_REASON_RE = /revoked|invalid_grant|banned|suspend|permission|authentication/i

function clampInt(value, min, max, fallback) {
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.trunc(n)))
}

export function isRustDataplaneEvidenceOwned(env = process.env) {
  if (String(env?.KIN_GATEWAY_EMBEDDED || '').trim() !== '1') return false
  const forceNode = String(env?.KIN_EVIDENCE_NODE_CAPTURE || '')
    .trim()
    .toLowerCase()
  if (forceNode === '1' || forceNode === 'true') return false
  const rawPlatforms = String(env?.KIN_RUST_DATAPLANE_PLATFORMS || '')
    .trim()
    .toLowerCase()
  if (rawPlatforms) {
    if (rawPlatforms === 'all' || rawPlatforms === '*') return true
    if (['off', 'none', '0', 'false'].includes(rawPlatforms)) return false
    let anthropic = false
    let codex = false
    let gemini = false
    let api = false
    for (const tok of rawPlatforms.split(',')) {
      const t = tok.trim()
      if (t === 'all' || t === '*') return true
      if (t === 'anthropic' || t === 'claude' || t === 'cc') anthropic = true
      else if (t === 'codex' || t === 'openai') codex = true
      else if (t === 'gemini' || t === 'google') gemini = true
      else if (t === 'api' || t === 'api_direct' || t === 'direct') api = true
    }
    return anthropic && codex && gemini && api
  }
  const mode = String(env?.KIN_RUST_DATAPLANE_MODE || '')
    .trim()
    .toLowerCase()
  return mode === 'all' || mode === '*'
}

export function normalizeEvidenceConfig(raw = {}, env = process.env) {
  const src = raw && typeof raw === 'object' ? raw : {}
  const envEnabled = env?.KIN_EVIDENCE_ENABLED
  let enabled = src.enabled ?? DEFAULTS.enabled
  if (envEnabled === '0' || envEnabled === 'false') enabled = false
  if (envEnabled === '1' || envEnabled === 'true') enabled = true
  return {
    enabled: enabled !== false,
    pin_days: clampInt(src.pin_days, EVIDENCE_PIN_DAYS_MIN, EVIDENCE_PIN_DAYS_MAX, DEFAULTS.pin_days),
    pin_window_days: clampInt(src.pin_window_days, 1, 30, DEFAULTS.pin_window_days),
    refusal_retain_days: clampInt(src.refusal_retain_days, 1, 365, DEFAULTS.refusal_retain_days),
    snapshot_retain_days: clampInt(src.snapshot_retain_days, 1, 30, DEFAULTS.snapshot_retain_days),
    max_body_mb: clampInt(src.max_body_mb, 1, 512, DEFAULTS.max_body_mb),
    max_total_mb: clampInt(src.max_total_mb, 64, 1_048_576, DEFAULTS.max_total_mb),
    snapshot_flush_ms: clampInt(src.snapshot_flush_ms, 1000, 3_600_000, DEFAULTS.snapshot_flush_ms),
    max_pending_mb: clampInt(src.max_pending_mb, 16, 8192, DEFAULTS.max_pending_mb),
  }
}

function parseDetails(raw) {
  if (!raw) return null
  if (typeof raw === 'object') return raw
  try {
    return JSON.parse(raw)
  } catch {
    return null
  }
}

function accountOf(summary) {
  return summary?.final_account_id || summary?.account_id || null
}

function sessionOf(summary) {
  return summary?.session_id || summary?.outbound_session_id || null
}

/** Upstream refusal that the model actually evaluated (not a gateway replay). */
export function isUpstreamRefusal(summary) {
  if (!summary) return false
  if (GATEWAY_LOCAL_REFUSAL_CODES.has(summary.error_code)) return false
  const isRefusal = summary.error_class === 'refusal' || summary.error_code === 'refusal_guard'
  if (!isRefusal) return false
  const blockedBy = parseDetails(summary.error_details)?.blocked_by
  return !GATEWAY_REPLAY_BLOCKED_BY.has(blockedBy)
}

/** Credential revocation / account-level auth failure from upstream. */
export function isAccountAuthEvent(summary) {
  if (!summary || !accountOf(summary)) return false
  const status = Number(summary.status) || 0
  if (status !== 401 && status !== 403) return false
  // Only upstream account-level verdicts; an expiring token or a slot without a
  // credential is routine and must not pin evidence.
  const text = `${summary.error_code || ''} ${summary.upstream_type || ''} ${summary.error_message || ''}`
  return AUTH_EVENT_RE.test(text)
}

export function isAccountEndReason(reason) {
  return ACCOUNT_END_REASON_RE.test(String(reason || ''))
}

function isSuccess(summary) {
  const status = Number(summary?.status) || 0
  return status >= 200 && status < 300 && !summary.error_code
}

/**
 * Serialize with the same redaction as debug logs. Bodies over `maxChars`
 * drop the oldest messages first: the newest turns and tool results are the
 * part most likely to explain a refusal, so they are always kept.
 */
function stripUnpairedEdgeSurrogates(str) {
  if (!str) return ''
  let start = 0
  let end = str.length
  const first = str.charCodeAt(0)
  if (first >= 0xdc00 && first <= 0xdfff) start += 1
  if (end > start) {
    const last = str.charCodeAt(end - 1)
    if (last >= 0xd800 && last <= 0xdbff) end -= 1
  }
  return start === 0 && end === str.length ? str : str.slice(start, end)
}

export function serializeEvidenceBody(body, maxChars) {
  const redacted = redactImagePayloads(body)
  let raw = redactSecrets(redacted)
  if (raw.length <= maxChars) return { raw, trim: null }
  const messages = Array.isArray(redacted?.messages) ? redacted.messages : null
  if (!messages || messages.length < 2) {
    const tail = stripUnpairedEdgeSurrogates(raw.slice(Math.max(0, raw.length - maxChars)))
    return {
      raw: JSON.stringify({ _truncated: true, _chars: raw.length, tail }),
      trim: { mode: 'tail', original_chars: raw.length },
    }
  }
  // One pass over per-message sizes instead of re-serializing the whole body
  // per step: a 64 MB body is stringified at most three times.
  const sizes = messages.map((m) => JSON.stringify(m).length + 1)
  let estimate = raw.length
  let dropped = 0
  while (dropped < messages.length - 1 && estimate > maxChars) {
    estimate -= sizes[dropped]
    dropped += 1
  }
  const candidate = redactSecrets({ ...redacted, messages: messages.slice(dropped) })
  const best = {
    raw:
      candidate.length <= maxChars
        ? candidate
        : JSON.stringify({
            _truncated: true,
            _chars: candidate.length,
            tail: stripUnpairedEdgeSurrogates(candidate.slice(Math.max(0, candidate.length - maxChars))),
          }),
    dropped,
  }
  return {
    raw: best.raw,
    trim: { mode: 'drop_oldest_messages', dropped_messages: best.dropped, original_chars: raw.length },
  }
}

export class EvidenceStore {
  constructor({
    dataDir,
    db = null,
    pgPool = null,
    config = {},
    now = () => Date.now(),
    env = process.env,
    forceNodeCapture = false,
  } = {}) {
    this.root = path.join(dataDir || path.join(process.cwd(), 'data'), 'evidence')
    this._db = db
    this._pgPool = pgPool
    this._repo = null
    this._now = now
    this._env = env
    this._forceNodeCapture = Boolean(forceNodeCapture)
    this.config = normalizeEvidenceConfig(config, this._env)
    /** @type {Map<string, {summary: object, body: object, chars: number}>} */
    this._pending = new Map()
    this._pendingChars = 0
    this._timer = null
    this._chain = Promise.resolve()
    this._stats = { written: 0, failed: 0, dropped_pending: 0, pinned: 0 }
  }

  get repo() {
    if (!this._repo) this._repo = new EvidenceFilesRepo(this._db || getDb(), { pgPool: this._pgPool })
    return this._repo
  }

  setConfig(raw = {}) {
    this.config = normalizeEvidenceConfig({ ...this.config, ...raw }, this._env)
    if (this.captureEnabled()) {
      this.start()
    } else {
      this.stop()
      this._clearPending()
    }
  }

  captureEnabled() {
    if (this.config.enabled !== true) return false
    if (!this._forceNodeCapture && isRustDataplaneEvidenceOwned(this._env)) return false
    return true
  }

  stats() {
    return { ...this._stats, pending_sessions: this._pending.size, pending_chars: this._pendingChars }
  }

  start() {
    this.stop()
    if (!this.captureEnabled()) return
    this._timer = setInterval(() => {
      this.flushPending().catch(() => {})
    }, this.config.snapshot_flush_ms)
    this._timer.unref?.()
  }

  stop() {
    if (this._timer) clearInterval(this._timer)
    this._timer = null
  }

  async close() {
    this.stop()
    await this.flushPending()
    await this._chain
  }

  _nowIso() {
    return new Date(this._now()).toISOString()
  }

  _serialize(fn) {
    const next = this._chain.then(fn, fn)
    this._chain = next.catch(() => {})
    return next
  }

  /** Callers on the request path never await; a failed write must not become an unhandled rejection. */
  _handled(promise) {
    promise.catch((err) => {
      this._stats.failed += 1
      console.warn('[evidence] capture failed:', err?.message || err)
    })
    return promise
  }

  _clearPending() {
    this._pending.clear()
    this._pendingChars = 0
  }

  /**
   * Called by `RequestLogStore.finish` with the final summary row and the
   * inbound body (null when the request never parsed one). Never throws.
   */
  onRequestFinished({ summary, inboundBody = null } = {}) {
    if (!this.captureEnabled() || !summary) return null
    try {
      if (isUpstreamRefusal(summary)) {
        return this._handled(this._serialize(() => this._recordRefusal(summary, inboundBody)))
      }
      if (isAccountAuthEvent(summary)) {
        return this._handled(
          this._serialize(async () => {
            if (inboundBody) await this._write(EVIDENCE_KIND_AUTH_EVENT, summary, inboundBody)
            await this._pinUnlocked({
              accountId: accountOf(summary),
              vmId: summary.vm_id || null,
              reason: `auth_event:${summary.error_code || summary.status}`,
            })
          }),
        )
      }
      if (inboundBody && isSuccess(summary)) this._stageSnapshot(summary, inboundBody)
    } catch {
      this._stats.failed += 1
    }
    return null
  }

  _stageSnapshot(summary, body) {
    const session = sessionOf(summary)
    if (!session) return
    const chars =
      Number(summary.input_tokens || 0) +
      Number(summary.cache_read_tokens || 0) +
      Number(summary.cache_creation_tokens || 0)
    const prev = this._pending.get(session)
    if (prev) this._pendingChars -= prev.chars
    this._pending.set(session, { summary, body, chars: Math.max(1, chars * 4) })
    this._pendingChars += Math.max(1, chars * 4)
    const cap = this.config.max_pending_mb * 1024 * 1024
    while (this._pendingChars > cap && this._pending.size > 1) {
      const [oldest, entry] = this._pending.entries().next().value
      this._pending.delete(oldest)
      this._pendingChars -= entry.chars
      this._stats.dropped_pending += 1
    }
  }

  _takePending(filter) {
    const out = []
    for (const [session, entry] of this._pending) {
      if (filter && !filter(entry.summary, session)) continue
      this._pending.delete(session)
      this._pendingChars -= entry.chars
      out.push(entry)
    }
    return out
  }

  /** Persist staged snapshots (optionally only those matching a session/account/vm). */
  flushPending({ sessionKey = null, accountId = null, vmId = null } = {}) {
    const filter =
      sessionKey || accountId || vmId
        ? (s, session) =>
            (sessionKey && session === sessionKey) ||
            (accountId && accountOf(s) === accountId) ||
            (vmId && s.vm_id === vmId)
        : null
    const entries = this._takePending(filter)
    if (!entries.length) return this._serialize(() => 0)
    return this._serialize(() => this._writeSnapshots(entries))
  }

  async _writeSnapshots(entries) {
    let n = 0
    for (const { summary, body } of entries) {
      try {
        const session = sessionOf(summary)
        const previous = await this.repo.findReplaceableSnapshotAsync(session, this._nowIso())
        const written = await this._write(EVIDENCE_KIND_SESSION_SNAPSHOT, summary, body)
        // Re-checked at delete time: a pin or hold placed during the write wins.
        if (written && previous) await this._removeRowAsync(previous, { onlyIfReplaceable: true })
        if (written) n += 1
      } catch (err) {
        this._stats.failed += 1
        console.warn('[evidence] snapshot write failed:', err?.message || err)
      }
    }
    return n
  }

  async _recordRefusal(summary, body) {
    const session = sessionOf(summary)
    if (session) {
      const staged = this._takePending((_s, key) => key === session)
      await this._writeSnapshots(staged)
      await this.repo.holdSessionSnapshotsAsync(session)
    }
    if (body) return this._write(EVIDENCE_KIND_REFUSAL, summary, body)
    return null
  }

  async _write(kind, summary, body) {
    const nowIso = this._nowIso()
    const evidenceId = `ev_${crypto.randomUUID()}`
    const day = nowIso.slice(0, 10)
    const rel = path.join(day, `${evidenceId}.json.gz`)
    const abs = path.join(this.root, rel)
    try {
      const { raw: bodyRaw, trim } = serializeEvidenceBody(body, this.config.max_body_mb * 1024 * 1024)
      const record = `{"schema":1,"evidence_id":${JSON.stringify(evidenceId)},"kind":${JSON.stringify(kind)},"captured_at":${JSON.stringify(nowIso)},"body_source":"inbound","trim":${JSON.stringify(trim)},"summary":${redactSecrets(summary)},"body":${bodyRaw}}`
      const sha256 = crypto.createHash('sha256').update(record).digest('hex')
      const gz = await gzip(record)
      await fs.promises.mkdir(path.dirname(abs), { recursive: true })
      await fs.promises.writeFile(abs, gz, { mode: 0o600 })
      try {
        await this.repo.insertAsync({
          evidence_id: evidenceId,
          kind,
          request_id: summary.request_id || summary.id || evidenceId,
          account_id: accountOf(summary),
          vm_id: summary.vm_id || null,
          session_key: sessionOf(summary),
          status: Number(summary.status) || null,
          error_code: summary.error_code || null,
          error_class: summary.error_class || null,
          path: rel,
          sha256,
          bytes: gz.length,
          raw_bytes: Buffer.byteLength(record),
          hold: false,
          created_at: nowIso,
        })
      } catch (err) {
        await fs.promises.rm(abs, { force: true })
        throw err
      }
      this._stats.written += 1
      return evidenceId
    } catch (err) {
      this._stats.failed += 1
      console.warn('[evidence] write failed:', err?.message || err)
      return null
    }
  }

  _resolveContainedPath(relPath) {
    if (typeof relPath !== 'string' || !relPath.trim() || path.isAbsolute(relPath)) {
      throw new Error('invalid evidence relative path')
    }
    const rootAbs = path.resolve(this.root)
    const abs = path.resolve(rootAbs, relPath)
    if (!abs.startsWith(rootAbs + path.sep)) {
      throw new Error('evidence path escapes evidence root')
    }
    return abs
  }

  /** Delete the row first; the file goes only if the row did (never a row without its file). */
  _removeRow(row, { onlyIfReplaceable = false } = {}) {
    let deleted = 0
    try {
      deleted = onlyIfReplaceable
        ? this.repo.deleteIfReplaceable(row.evidence_id, this._nowIso())
        : this.repo.deleteIfUnpinned(row.evidence_id, this._nowIso())
    } catch (err) {
      console.warn('[evidence] delete failed:', err?.message || err)
      return 0
    }
    if (deleted > 0) {
      try {
        const abs = this._resolveContainedPath(row.path)
        if (!fs.lstatSync(abs).isSymbolicLink()) {
          fs.rmSync(abs, { force: true })
        }
      } catch {}
    }
    return deleted
  }

  async _removeRowAsync(row, { onlyIfReplaceable = false } = {}) {
    let deleted = 0
    try {
      deleted = onlyIfReplaceable
        ? await this.repo.deleteIfReplaceableAsync(row.evidence_id, this._nowIso())
        : await this.repo.deleteIfUnpinnedAsync(row.evidence_id, this._nowIso())
    } catch (err) {
      console.warn('[evidence] delete failed:', err?.message || err)
      return 0
    }
    if (deleted > 0) {
      try {
        const abs = this._resolveContainedPath(row.path)
        const st = await fs.promises.lstat(abs)
        if (!st.isSymbolicLink()) {
          await fs.promises.rm(abs, { force: true })
        }
      } catch {}
    }
    return deleted
  }

  /**
   * Pin every evidence row of an account / slot from the last `pin_window_days`
   * for `pin_days`, after flushing its staged snapshots so the latest complete
   * request of each session is included.
   */
  pinForAccountEvent({ accountId = null, vmId = null, reason = 'account_event' } = {}) {
    if (!accountId && !vmId) return Promise.resolve(0)
    return this._serialize(() => this._pinUnlocked({ accountId, vmId, reason }))
  }

  async _pinUnlocked({ accountId, vmId, reason }) {
    const staged = this._takePending((s) => (accountId && accountOf(s) === accountId) || (vmId && s.vm_id === vmId))
    await this._writeSnapshots(staged)
    const nowMs = this._now()
    const nowIso = new Date(nowMs).toISOString()
    const pinned = await this.repo.pinForAccountEventAsync({
      accountId,
      vmId,
      sinceIso: new Date(nowMs - this.config.pin_window_days * 86_400_000).toISOString(),
      untilIso: new Date(nowMs + this.config.pin_days * 86_400_000).toISOString(),
      reason: String(reason || 'account_event').slice(0, 200),
      nowIso,
    })
    this._stats.pinned += pinned
    // Logged even when nothing matched, so a pin that silently missed is visible.
    console.warn(
      `[evidence] pinned ${pinned} evidence file(s) for ${this.config.pin_days}d account=${accountId || '-'} vm=${vmId || '-'} reason=${reason}`,
    )
    return pinned
  }

  pin(evidenceId, { reason = 'manual', days = null } = {}) {
    const nowMs = this._now()
    const pinDays = clampInt(
      days ?? this.config.pin_days,
      EVIDENCE_PIN_DAYS_MIN,
      EVIDENCE_PIN_DAYS_MAX,
      this.config.pin_days,
    )
    return this.repo.pinOne(evidenceId, {
      untilIso: new Date(nowMs + pinDays * 86_400_000).toISOString(),
      reason,
      nowIso: new Date(nowMs).toISOString(),
    })
  }

  async pinAsync(evidenceId, { reason = 'manual', days = null } = {}) {
    const nowMs = this._now()
    const pinDays = clampInt(
      days ?? this.config.pin_days,
      EVIDENCE_PIN_DAYS_MIN,
      EVIDENCE_PIN_DAYS_MAX,
      this.config.pin_days,
    )
    return this.repo.pinOneAsync(evidenceId, {
      untilIso: new Date(nowMs + pinDays * 86_400_000).toISOString(),
      reason,
      nowIso: new Date(nowMs).toISOString(),
    })
  }

  unpin({ evidenceId = null, accountId = null, vmId = null, by = null } = {}) {
    return this.repo.unpin({ evidenceId, accountId, vmId, by, nowIso: this._nowIso() })
  }

  async unpinAsync({ evidenceId = null, accountId = null, vmId = null, by = null } = {}) {
    return this.repo.unpinAsync({ evidenceId, accountId, vmId, by, nowIso: this._nowIso() })
  }

  list(filters = {}) {
    return this.repo.list({ ...filters, nowIso: this._nowIso() })
  }

  async listAsync(filters = {}) {
    return this.repo.listAsync({ ...filters, nowIso: this._nowIso() })
  }

  /** Read and integrity-check one evidence record. */
  async read(evidenceId) {
    const row = await this.repo.getAsync(evidenceId)
    if (!row) return null
    const abs = this._resolveContainedPath(row.path)
    const st = await fs.promises.lstat(abs)
    if (st.isSymbolicLink() || !st.isFile()) {
      throw new Error('evidence target must be a regular file')
    }
    const gz = await fs.promises.readFile(abs)
    const maxOutputLength = Math.max(this.config.max_body_mb * 4, 128) * 1024 * 1024
    const text = (await gunzip(gz, { maxOutputLength })).toString('utf8')
    const sha256 = crypto.createHash('sha256').update(text).digest('hex')
    return { meta: row, integrity_ok: sha256 === row.sha256, record: JSON.parse(text) }
  }
  /** Remove expired unpinned evidence, then enforce the byte budget. Pinned rows are never removed. */
  cleanup() {
    const nowMs = this._now()
    const nowIso = new Date(nowMs).toISOString()
    let removed = 0
    try {
      const expired = this.repo.listExpired({
        refusalCutoffIso: new Date(nowMs - this.config.refusal_retain_days * 86_400_000).toISOString(),
        snapshotCutoffIso: new Date(nowMs - this.config.snapshot_retain_days * 86_400_000).toISOString(),
        nowIso,
      })
      for (const row of expired) {
        removed += this._removeRow(row)
      }
      const budget = this.config.max_total_mb * 1024 * 1024
      let total = this.repo.totalBytes()
      if (total > budget) {
        for (const row of this.repo.listUnpinnedOldest({ nowIso })) {
          if (total <= budget) break
          if (this._removeRow(row) > 0) {
            total -= row.bytes
            removed += 1
          }
        }
      }
    } catch (err) {
      console.warn('[evidence] cleanup failed:', err?.message || err)
    }
    return removed
  }

  async cleanupAsync() {
    const nowMs = this._now()
    const nowIso = new Date(nowMs).toISOString()
    let removed = 0
    try {
      const expired = await this.repo.listExpiredAsync({
        refusalCutoffIso: new Date(nowMs - this.config.refusal_retain_days * 86_400_000).toISOString(),
        snapshotCutoffIso: new Date(nowMs - this.config.snapshot_retain_days * 86_400_000).toISOString(),
        nowIso,
      })
      for (const row of expired) {
        removed += await this._removeRowAsync(row)
      }
      const budget = this.config.max_total_mb * 1024 * 1024
      let total = await this.repo.totalBytesAsync()
      if (total > budget) {
        for (const row of await this.repo.listUnpinnedOldestAsync({ nowIso })) {
          if (total <= budget) break
          if ((await this._removeRowAsync(row)) > 0) {
            total -= row.bytes
            removed += 1
          }
        }
      }
    } catch (err) {
      console.warn('[evidence] cleanup failed:', err?.message || err)
    }
    return removed
  }
}
