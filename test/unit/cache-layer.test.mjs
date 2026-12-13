import test from 'node:test'
import assert from 'node:assert/strict'
import {
  ALL_CACHE_PREFIXES,
  ApiKeyCache,
  BillingCache,
  ConcurrencyCache,
  DashboardCache,
  EntityCache,
  MultiTierCacheClient,
  SchedulerCache,
  createSnapshotCache,
  getCacheRuntime,
  initCacheRuntime,
  closeCacheRuntime,
  invalidateAllCaches,
  notifyDbTablesMutated,
  registerLocalCacheClearer,
} from '../../src/lib/cache/index.mjs'
import { SCHED_REV_KEY, SCHED_SNAPSHOT_KEY, SchedulerSnapshotCache } from '../../src/lib/cache/scheduler-cache.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { isRoutineApiKeyUsageUpdate, isRoutineRefusalHitUpdate } from '../../src/lib/db/pg/pg-sync-db.mjs'

/**
 * Deterministic in-memory mock Redis supporting pipelines, MULTI/EXEC, TTL/PTTL,
 * hashes, sets, sorted sets, TIME, and Lua scripts used by vm2api caches.
 */
function createMockRedis({ nowMs = () => Date.now() } = {}) {
  const store = new Map() // key -> { type: 'str'|'hash'|'set'|'zset', value, expiresAt: number }
  const ops = []

  function isExpired(entry) {
    return entry && entry.expiresAt > 0 && entry.expiresAt <= nowMs()
  }

  function getEntry(key) {
    const entry = store.get(key)
    if (!entry) return null
    if (isExpired(entry)) {
      store.delete(key)
      return null
    }
    return entry
  }

  const redis = {
    store,
    ops,
    async get(key) {
      ops.push(['get', key])
      const e = getEntry(key)
      return e && e.type === 'str' ? e.value : null
    },
    async mget(...keys) {
      ops.push(['mget', ...keys])
      return keys.map((k) => {
        const e = getEntry(k)
        return e && e.type === 'str' ? e.value : null
      })
    },
    async set(key, value, ...args) {
      ops.push(['set', key, value, ...args])
      let ttlMs = 0
      let nx = false
      for (let i = 0; i < args.length; i += 1) {
        const tok = String(args[i]).toUpperCase()
        if (tok === 'PX') ttlMs = Number(args[++i]) || 0
        else if (tok === 'EX') ttlMs = (Number(args[++i]) || 0) * 1000
        else if (tok === 'NX') nx = true
      }
      if (nx && getEntry(key)) return null
      store.set(key, { type: 'str', value: String(value), expiresAt: ttlMs > 0 ? nowMs() + ttlMs : 0 })
      return 'OK'
    },
    async pttl(key) {
      ops.push(['pttl', key])
      const e = getEntry(key)
      if (!e) return -2
      if (e.expiresAt <= 0) return -1
      return Math.max(1, e.expiresAt - nowMs())
    },
    async pexpire(key, ms) {
      ops.push(['pexpire', key, ms])
      const e = getEntry(key)
      if (!e) return 0
      e.expiresAt = nowMs() + Number(ms)
      return 1
    },
    async expire(key, sec) {
      return this.pexpire(key, Number(sec) * 1000)
    },
    async del(...keys) {
      ops.push(['del', ...keys])
      let removed = 0
      for (const k of keys) {
        if (store.delete(k)) removed += 1
      }
      return removed
    },
    async incr(key) {
      ops.push(['incr', key])
      const e = getEntry(key)
      const next = (e && e.type === 'str' ? Number(e.value) || 0 : 0) + 1
      store.set(key, { type: 'str', value: String(next), expiresAt: e?.expiresAt || 0 })
      return next
    },
    async decr(key) {
      ops.push(['decr', key])
      const e = getEntry(key)
      const next = (e && e.type === 'str' ? Number(e.value) || 0 : 0) - 1
      store.set(key, { type: 'str', value: String(next), expiresAt: e?.expiresAt || 0 })
      return next
    },
    async publish(ch, msg) {
      ops.push(['publish', ch, msg])
      return 1
    },
    async time() {
      const ms = nowMs()
      return [String(Math.floor(ms / 1000)), String((ms % 1000) * 1000)]
    },
    async zadd(key, score, member) {
      ops.push(['zadd', key, score, member])
      let e = getEntry(key)
      if (!e || e.type !== 'zset') {
        e = { type: 'zset', value: new Map(), expiresAt: 0 }
        store.set(key, e)
      }
      e.value.set(String(member), Number(score))
      return 1
    },
    async zrem(key, ...members) {
      ops.push(['zrem', key, ...members])
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return 0
      let n = 0
      for (const m of members) if (e.value.delete(String(m))) n += 1
      return n
    },
    async zcard(key) {
      const e = getEntry(key)
      return e && e.type === 'zset' ? e.value.size : 0
    },
    async zremrangebyscore(key, min, max) {
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return 0
      const lo = min === '-inf' ? -Infinity : Number(min)
      const hi = max === '+inf' ? Infinity : Number(max)
      let n = 0
      for (const [m, s] of e.value) {
        if (s >= lo && s <= hi) {
          e.value.delete(m)
          n += 1
        }
      }
      return n
    },
    async zrangebyscore(key, min, max, ...rest) {
      ops.push(['zrangebyscore', key, min, max, ...rest])
      const e = getEntry(key)
      if (!e || e.type !== 'zset') return []
      const lo = min === '-inf' ? -Infinity : Number(min)
      const hi = max === '+inf' ? Infinity : Number(max)
      let matched = [...e.value.entries()]
        .filter(([, s]) => s >= lo && s <= hi)
        .sort((a, b) => a[1] - b[1])
        .map(([m]) => m)
      if (String(rest[0] || '').toUpperCase() === 'LIMIT') {
        const offset = Math.max(0, Number(rest[1]) || 0)
        const count = Math.max(0, Number(rest[2]) || matched.length)
        matched = matched.slice(offset, offset + count)
      }
      return matched
    },
    async srandmember(key, count = 1) {
      ops.push(['srandmember', key, count])
      const e = getEntry(key)
      if (!e || e.type !== 'set') return []
      const out = []
      for (const member of e.value) {
        if (out.length >= count) break
        out.push(member)
      }
      return out
    },
    async sadd(key, ...members) {
      ops.push(['sadd', key, ...members])
      let e = getEntry(key)
      if (!e || e.type !== 'set') {
        e = { type: 'set', value: new Set(), expiresAt: 0 }
        store.set(key, e)
      }
      let added = 0
      for (const m of members) {
        if (!e.value.has(String(m))) {
          e.value.add(String(m))
          added += 1
        }
      }
      return added
    },
    async srem(key, ...members) {
      ops.push(['srem', key, ...members])
      const e = getEntry(key)
      if (!e || e.type !== 'set') return 0
      let removed = 0
      for (const m of members) {
        if (e.value.delete(String(m))) removed += 1
      }
      return removed
    },
    async spop(key, count = 1) {
      ops.push(['spop', key, count])
      const e = getEntry(key)
      if (!e || e.type !== 'set') return []
      const out = []
      for (const member of e.value) {
        if (out.length >= count) break
        out.push(member)
      }
      for (const m of out) e.value.delete(m)
      return out
    },
    async hgetall(key) {
      const e = getEntry(key)
      if (!e || e.type !== 'hash') return {}
      return Object.fromEntries(e.value.entries())
    },
    async eval(script, numKeys, ...rest) {
      ops.push(['eval', numKeys, ...rest.slice(0, numKeys)])
      const keys = rest.slice(0, numKeys)
      const args = rest.slice(numKeys)

      // Leader lock release
      if (script.includes("redis.call('GET', KEYS[1]) == ARGV[1]") && script.includes("redis.call('DEL'")) {
        const cur = await this.get(keys[0])
        if (cur === String(args[0])) {
          await this.del(keys[0])
          return 1
        }
        return 0
      }
      // Leader lock renew
      if (script.includes("redis.call('PEXPIRE', KEYS[1]") && !script.includes("redis.call('INCR', KEYS[1])")) {
        const cur = await this.get(keys[0])
        if (cur === String(args[0])) {
          await this.pexpire(keys[0], Number(args[1]))
          return 1
        }
        return 0
      }
      // Atomic per-key generation bump + DEL with prefix-epoch verification
      if (script.includes("redis.call('INCR', KEYS[1])") && script.includes("redis.call('DEL', KEYS[i])")) {
        const numDel = Number(args[1]) || 0
        const numEpoch = Math.max(0, keys.length - 1 - numDel)
        for (let i = 1; i <= numEpoch; i += 1) {
          const cur = (await this.get(keys[1 + numDel + i - 1])) ?? '0'
          if (String(cur) !== String(args[2 + i - 1])) return -1
        }
        const g = await this.incr(keys[0])
        await this.pexpire(keys[0], Number(args[0]))
        for (let i = 1; i <= numDel; i += 1) {
          if (keys[i]) await this.del(keys[i])
        }
        return g
      }
      // Atomic generation/epoch-guarded L2 backfill SET (supports optional NX and gen bump)
      if (script.includes("redis.call('GET', KEYS[i]) or '0'") && script.includes("redis.call('SET', KEYS[1]")) {
        for (let i = 1; i < keys.length; i += 1) {
          const cur = (await this.get(keys[i])) ?? '0'
          if (String(cur) !== String(args[i + 1])) return 0
        }
        if (script.includes("'NX'") && (await this.get(keys[0])) != null) return 0
        await this.set(keys[0], args[0], 'PX', Number(args[1]))
        if (script.includes("redis.call('INCR', KEYS[2])") && keys[1]) {
          await this.incr(keys[1])
          const genTtl = Math.max(Number(args[keys.length + 1]) || 3_600_000, Number(args[1]) || 0)
          await this.pexpire(keys[1], genTtl)
        }
        return 1
      }
      // Billing accumulate dirty usage (with _op: idempotency against delta & inflight hashes)
      if (
        script.includes('HINCRBYFLOAT') &&
        script.includes('SADD') &&
        script.includes("redis.call('HEXISTS', hashKey")
      ) {
        const [hashKey, dirtyKey, inflightKey] = keys
        let h = getEntry(hashKey)
        const opId = String(args[9] || '')
        const opPayload = String(args[10] || '')
        const opField = opId ? `_op:${opId}` : ''
        if (opId && h && h.type === 'hash' && h.value.has(opField)) {
          h.expiresAt = 0
          let s = getEntry(dirtyKey)
          if (!s || s.type !== 'set') {
            s = { type: 'set', value: new Set(), expiresAt: 0 }
            store.set(dirtyKey, s)
          }
          s.value.add(String(args[8]))
          s.expiresAt = 0
          return 2
        }
        if (opId && inflightKey) {
          const ih = getEntry(inflightKey)
          if (ih && ih.type === 'hash' && ih.value.has(opField)) return 2
        }
        if (!h || h.type !== 'hash') {
          h = { type: 'hash', value: new Map(), expiresAt: 0 }
          store.set(hashKey, h)
        }
        const fields = [
          'requests',
          'quota_requests_used',
          'tokens_in',
          'tokens_out',
          'cache_read_tokens',
          'cache_creation_tokens',
          'cost',
        ]
        for (let i = 0; i < fields.length; i += 1) {
          const delta = Number(args[i]) || 0
          if (delta !== 0) {
            const cur = Number(h.value.get(fields[i]) || 0)
            h.value.set(fields[i], String(cur + delta))
          }
        }
        const lastUsedAt = String(args[7] || '')
        if (lastUsedAt) {
          const prev = h.value.get('last_used_at') || ''
          if (!prev || lastUsedAt > prev) h.value.set('last_used_at', lastUsedAt)
        }
        if (opId && opPayload) {
          h.value.set(opField, opPayload)
        }
        h.expiresAt = 0
        let s = getEntry(dirtyKey)
        if (!s || s.type !== 'set') {
          s = { type: 'set', value: new Set(), expiresAt: 0 }
          store.set(dirtyKey, s)
        }
        s.value.add(String(args[8]))
        s.expiresAt = 0
        return 1
      }
      // Billing Phase-1 claim (deltaKey -> inflightKey under lease + _lease_gen with _op: HSETNX dedup)
      if (script.includes("redis.call('ZSCORE', inflightZset, keyId)")) {
        const [deltaKey, inflightKey, dirtyKey, inflightZsetKey] = keys
        const keyId = String(args[0])
        const curNow = Number(args[1]) || 0
        const leaseUntil = Number(args[2]) || 0
        const leaseGen = String(args[3] || leaseUntil)
        const z = getEntry(inflightZsetKey)
        if (z && z.type === 'zset') {
          const existingLease = z.value.get(keyId)
          if (existingLease !== undefined && existingLease > curNow) return []
        }
        const fields = [
          'requests',
          'quota_requests_used',
          'tokens_in',
          'tokens_out',
          'cache_read_tokens',
          'cache_creation_tokens',
          'cost',
        ]
        const parseLuaOp = (v) => {
          const parts = []
          let s = 0
          for (let k = 0; k < 7; k += 1) {
            const p = String(v).indexOf('|', s)
            if (p === -1) return null
            parts.push(String(v).slice(s, p))
            s = p + 1
          }
          parts.push(String(v).slice(s))
          return [...parts.slice(0, 7).map((x) => Number(x) || 0), parts[7] || '']
        }
        const readOpsRem = (entry) => {
          const tot = [0, 0, 0, 0, 0, 0, 0, '']
          const opList = []
          if (entry && entry.type === 'hash') {
            for (const [f, v] of entry.value.entries()) {
              if (f === '_lease_gen') continue
              if (f.startsWith('_op:')) {
                const p = parseLuaOp(v)
                if (p) opList.push([f, v, p])
              } else {
                const idx = fields.indexOf(f)
                if (idx !== -1) tot[idx] = Number(v) || 0
                else if (f === 'last_used_at') tot[7] = String(v || '')
              }
            }
          }
          const sum = [0, 0, 0, 0, 0, 0, 0]
          for (const [, , p] of opList) for (let k = 0; k < 7; k += 1) sum[k] += p[k]
          const rem = [
            Math.max(0, tot[0] - sum[0]),
            Math.max(0, tot[1] - sum[1]),
            Math.max(0, tot[2] - sum[2]),
            Math.max(0, tot[3] - sum[3]),
            Math.max(0, tot[4] - sum[4]),
            Math.max(0, tot[5] - sum[5]),
            tot[6] - sum[6] > 1e-9 ? tot[6] - sum[6] : 0,
            tot[7],
          ]
          return { opList, rem }
        }
        const hasUsageArr = (p) => p.slice(0, 6).some((x) => x > 0) || p[6] > 1e-9
        const fmtArr = (p) =>
          `${p
            .slice(0, 6)
            .map((x) => Math.round(x))
            .join('|')}|${p[6]}|${p[7] || ''}`
        const mergeOp = (dst, f, payload, p) => {
          if (dst.value.has(f)) return false
          dst.value.set(f, payload)
          for (let k = 0; k < 7; k += 1) {
            if (p[k] !== 0) dst.value.set(fields[k], String(Number(dst.value.get(fields[k]) || 0) + p[k]))
          }
          if (p[7]) {
            const prev = dst.value.get('last_used_at') || ''
            if (!prev || p[7] > prev) dst.value.set('last_used_at', p[7])
          }
          return true
        }
        const deltaEntry = getEntry(deltaKey)
        let inflightEntry = getEntry(inflightKey)
        if (!inflightEntry || inflightEntry.type !== 'hash') {
          inflightEntry = { type: 'hash', value: new Map(), expiresAt: 0 }
          store.set(inflightKey, inflightEntry)
        }
        const inflInit = readOpsRem(inflightEntry)
        if (hasUsageArr(inflInit.rem)) {
          const lf = `_op:legacy:${keyId}:inflight:${curNow}`
          if (!inflightEntry.value.has(lf)) inflightEntry.value.set(lf, fmtArr(inflInit.rem))
        }
        if (deltaEntry && deltaEntry.type === 'hash' && deltaEntry.value.size > 0) {
          const dParsed = readOpsRem(deltaEntry)
          for (const [f, v, p] of dParsed.opList) mergeOp(inflightEntry, f, v, p)
          if (hasUsageArr(dParsed.rem)) {
            mergeOp(inflightEntry, `_op:legacy:${keyId}:${leaseGen}`, fmtArr(dParsed.rem), dParsed.rem)
          }
          store.delete(deltaKey)
        }
        await this.srem(dirtyKey, keyId)
        inflightEntry.value.delete('_lease_gen')
        if (inflightEntry.value.size > 0) {
          inflightEntry.value.set('_lease_gen', leaseGen)
          inflightEntry.expiresAt = 0
          await this.zadd(inflightZsetKey, leaseUntil, keyId)
          const flat = []
          for (const [k, v] of inflightEntry.value.entries()) flat.push(k, v)
          return flat
        }
        store.delete(inflightKey)
        await this.zrem(inflightZsetKey, keyId)
        return []
      }
      // Billing Phase-2 post-commit ACK guarded by _lease_gen
      if (script.includes("redis.call('HGET', inflightKey, '_lease_gen')") && !script.includes('deltaKey')) {
        const [inflightKey, inflightZsetKey] = keys
        const keyId = String(args[0])
        const expectedGen = String(args[1] || '')
        const inflightEntry = getEntry(inflightKey)
        const curGen = inflightEntry && inflightEntry.type === 'hash' ? inflightEntry.value.get('_lease_gen') : null
        if (!curGen) return 0
        if (expectedGen && curGen !== expectedGen) return 0
        store.delete(inflightKey)
        await this.zrem(inflightZsetKey, keyId)
        return 1
      }
      // Billing reclaim inflight -> delta + dirty set (with _op: HSETNX dedup)
      if (
        script.includes('readHashOpsAndTotals(inflightKey)') &&
        script.includes("redis.call('SADD', dirtyKey, keyId)")
      ) {
        const [deltaKey, inflightKey, dirtyKey, inflightZsetKey] = keys
        const keyId = String(args[0])
        const expectedGen = String(args[1] || '')
        const guardNowMs = Number(args[2]) || 0
        const inflightEntry = getEntry(inflightKey)
        if (expectedGen) {
          const curGen = inflightEntry && inflightEntry.type === 'hash' ? inflightEntry.value.get('_lease_gen') : null
          if (curGen !== expectedGen) return 0
        } else if (guardNowMs > 0) {
          const z = getEntry(inflightZsetKey)
          const activeLease = z && z.type === 'zset' ? z.value.get(keyId) : undefined
          if (activeLease !== undefined && activeLease > guardNowMs) return 0
        }
        const fields = [
          'requests',
          'quota_requests_used',
          'tokens_in',
          'tokens_out',
          'cache_read_tokens',
          'cache_creation_tokens',
          'cost',
        ]
        const parseLuaOp = (v) => {
          const parts = []
          let s = 0
          for (let k = 0; k < 7; k += 1) {
            const p = String(v).indexOf('|', s)
            if (p === -1) return null
            parts.push(String(v).slice(s, p))
            s = p + 1
          }
          parts.push(String(v).slice(s))
          return [...parts.slice(0, 7).map((x) => Number(x) || 0), parts[7] || '']
        }
        const readOpsRem = (entry) => {
          const tot = [0, 0, 0, 0, 0, 0, 0, '']
          const opList = []
          if (entry && entry.type === 'hash') {
            for (const [f, v] of entry.value.entries()) {
              if (f === '_lease_gen') continue
              if (f.startsWith('_op:')) {
                const p = parseLuaOp(v)
                if (p) opList.push([f, v, p])
              } else {
                const idx = fields.indexOf(f)
                if (idx !== -1) tot[idx] = Number(v) || 0
                else if (f === 'last_used_at') tot[7] = String(v || '')
              }
            }
          }
          const sum = [0, 0, 0, 0, 0, 0, 0]
          for (const [, , p] of opList) for (let k = 0; k < 7; k += 1) sum[k] += p[k]
          const rem = [
            Math.max(0, tot[0] - sum[0]),
            Math.max(0, tot[1] - sum[1]),
            Math.max(0, tot[2] - sum[2]),
            Math.max(0, tot[3] - sum[3]),
            Math.max(0, tot[4] - sum[4]),
            Math.max(0, tot[5] - sum[5]),
            tot[6] - sum[6] > 1e-9 ? tot[6] - sum[6] : 0,
            tot[7],
          ]
          return { opList, rem }
        }
        const hasUsageArr = (p) => p.slice(0, 6).some((x) => x > 0) || p[6] > 1e-9
        const fmtArr = (p) =>
          `${p
            .slice(0, 6)
            .map((x) => Math.round(x))
            .join('|')}|${p[6]}|${p[7] || ''}`
        const mergeOp = (dst, f, payload, p) => {
          if (dst.value.has(f)) return false
          dst.value.set(f, payload)
          for (let k = 0; k < 7; k += 1) {
            if (p[k] !== 0) dst.value.set(fields[k], String(Number(dst.value.get(fields[k]) || 0) + p[k]))
          }
          if (p[7]) {
            const prev = dst.value.get('last_used_at') || ''
            if (!prev || p[7] > prev) dst.value.set('last_used_at', p[7])
          }
          return true
        }
        let hadVals = false
        let deltaEntry = getEntry(deltaKey)
        if (!deltaEntry || deltaEntry.type !== 'hash') {
          deltaEntry = { type: 'hash', value: new Map(), expiresAt: 0 }
          store.set(deltaKey, deltaEntry)
        }
        const dInit = readOpsRem(deltaEntry)
        if (hasUsageArr(dInit.rem)) {
          const lf = `_op:legacy:${keyId}:delta:${guardNowMs}`
          if (!deltaEntry.value.has(lf)) deltaEntry.value.set(lf, fmtArr(dInit.rem))
        }
        if (inflightEntry && inflightEntry.type === 'hash' && inflightEntry.value.size > 0) {
          const iParsed = readOpsRem(inflightEntry)
          for (const [f, v, p] of iParsed.opList) {
            hadVals = true
            mergeOp(deltaEntry, f, v, p)
          }
          if (hasUsageArr(iParsed.rem)) {
            hadVals = true
            const tag = expectedGen || `reclaim:${guardNowMs}`
            mergeOp(deltaEntry, `_op:legacy:${keyId}:${tag}`, fmtArr(iParsed.rem), iParsed.rem)
          }
          if (hadVals) {
            deltaEntry.expiresAt = 0
            await this.sadd(dirtyKey, keyId)
          }
        }
        store.delete(inflightKey)
        await this.zrem(inflightZsetKey, keyId)
        return hadVals ? 1 : 0
      }
      // Billing drain hash (legacy fallback)
      if (script.includes("redis.call('HGETALL', KEYS[1])")) {
        const e = getEntry(keys[0])
        if (!e || e.type !== 'hash') return []
        const flat = []
        for (const [k, v] of e.value.entries()) flat.push(k, v)
        store.delete(keys[0])
        return flat
      }
      // Billing deduct balance
      if (script.includes('tonumber(cur) - tonumber(ARGV[1])')) {
        const e = getEntry(keys[0])
        if (!e || e.type !== 'str') return null
        const next = Number(e.value) - Number(args[0])
        e.value = String(next)
        return String(next)
      }
      // Concurrency acquire/release/count
      if (script.includes('local maxSlots = tonumber(ARGV[2])')) {
        const nowSec = Math.floor(nowMs() / 1000)
        await this.zremrangebyscore(keys[0], '-inf', nowSec - Number(args[0]))
        const card = await this.zcard(keys[0])
        if (card < Number(args[1])) {
          await this.zadd(keys[0], nowSec, args[2])
          return 1
        }
        return 0
      }
      return null
    },
    pipeline() {
      const queue = []
      const pipe = {
        get: (k) => {
          queue.push(() => redis.get(k))
          return pipe
        },
        pttl: (k) => {
          queue.push(() => redis.pttl(k))
          return pipe
        },
        set: (k, v, ...a) => {
          queue.push(() => redis.set(k, v, ...a))
          return pipe
        },
        del: (...k) => {
          queue.push(() => redis.del(...k))
          return pipe
        },
        incr: (k) => {
          queue.push(() => redis.incr(k))
          return pipe
        },
        expire: (k, s) => {
          queue.push(() => redis.expire(k, s))
          return pipe
        },
        zrem: (k, ...m) => {
          queue.push(() => redis.zrem(k, ...m))
          return pipe
        },
        zremrangebyscore: (k, min, max) => {
          queue.push(() => redis.zremrangebyscore(k, min, max))
          return pipe
        },
        zcard: (k) => {
          queue.push(() => redis.zcard(k))
          return pipe
        },
        hgetall: (k) => {
          queue.push(() => redis.hgetall(k))
          return pipe
        },
        eval: (script, numKeys, ...rest) => {
          queue.push(() => redis.eval(script, numKeys, ...rest))
          return pipe
        },
        async exec() {
          const res = []
          for (const fn of queue) {
            try {
              res.push([null, await fn()])
            } catch (err) {
              res.push([err, null])
            }
          }
          return res
        },
      }
      return pipe
    },
    multi() {
      const mQueue = []
      const syncGet = (k) => {
        ops.push(['get', k])
        const e = getEntry(k)
        return e && e.type === 'str' ? e.value : null
      }
      const syncPttl = (k) => {
        ops.push(['pttl', k])
        const e = getEntry(k)
        if (!e) return -2
        if (e.expiresAt <= 0) return -1
        return Math.max(1, e.expiresAt - nowMs())
      }
      const tx = {
        get: (k) => {
          mQueue.push({ sync: true, fn: () => syncGet(k) })
          return tx
        },
        pttl: (k) => {
          mQueue.push({ sync: true, fn: () => syncPttl(k) })
          return tx
        },
        set: (k, v, ...a) => {
          mQueue.push({ sync: false, fn: () => redis.set(k, v, ...a) })
          return tx
        },
        del: (...k) => {
          mQueue.push({ sync: false, fn: () => redis.del(...k) })
          return tx
        },
        incr: (k) => {
          mQueue.push({ sync: false, fn: () => redis.incr(k) })
          return tx
        },
        expire: (k, s) => {
          mQueue.push({ sync: false, fn: () => redis.expire(k, s) })
          return tx
        },
        zrem: (k, ...m) => {
          mQueue.push({ sync: false, fn: () => redis.zrem(k, ...m) })
          return tx
        },
        zremrangebyscore: (k, min, max) => {
          mQueue.push({ sync: false, fn: () => redis.zremrangebyscore(k, min, max) })
          return tx
        },
        zcard: (k) => {
          mQueue.push({ sync: false, fn: () => redis.zcard(k) })
          return tx
        },
        hgetall: (k) => {
          mQueue.push({ sync: false, fn: () => redis.hgetall(k) })
          return tx
        },
        eval: (script, numKeys, ...rest) => {
          mQueue.push({ sync: false, fn: () => redis.eval(script, numKeys, ...rest) })
          return tx
        },
        async exec() {
          ops.push(['multi'])
          const res = []
          for (const item of mQueue) {
            try {
              res.push([null, item.sync ? item.fn() : await item.fn()])
            } catch (err) {
              res.push([err, null])
            }
          }
          return res
        },
      }
      return tx
    },
    async quit() {},
    disconnect() {},
  }
  return redis
}

function attachMockRedis(client, mockRedis) {
  client.redis = mockRedis
  client.redisReady = true
  client.redisSubReady = false
  return client
}

test('MultiTierCacheClient provides bounded L1 LRU, singleflight coalescing, and prefix invalidation', async () => {
  const client = new MultiTierCacheClient({
    redisConfig: null,
    cacheConfig: { disabled: false, l1MaxItems: 64, defaultTtlMs: 30_000 },
  })
  let loadCalls = 0
  const loader = async () => {
    loadCalls += 1
    await new Promise((r) => setTimeout(r, 15))
    return { answer: 42 }
  }

  // 5 concurrent misses coalesce into 1 loader call
  const results = await Promise.all(Array.from({ length: 5 }, () => client.getOrLoad('sf:key', loader)))
  assert.equal(loadCalls, 1)
  assert.equal(
    results.every((r) => r.answer === 42),
    true,
  )
  assert.equal(client.stats().singleflight_coalesced, 4)

  // Subsequent hit serves from L1 without calling loader
  const hit = await client.getOrLoad('sf:key', loader)
  assert.equal(hit.answer, 42)
  assert.equal(loadCalls, 1)

  // Prefix invalidation evicts entry
  await client.invalidate({ prefixes: ['sf:'] })
  const after = await client.get('sf:key')
  assert.equal(after.hit, false)
  await client.close()
})

test('MultiTierCacheClient Bug #1 fix: O(1) namespace epoch invalidates Redis L2 across instances without KEYS/SCAN', async () => {
  const sharedRedis = createMockRedis()
  const clientA = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const clientB = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)

  await clientA.set('dash:overview:k1', { v: 1 }, { ttlMs: 30_000 })
  await clientA.set('dash:stats:k2', { v: 2 }, { ttlMs: 30_000 })

  // Client B reads both from Redis L2
  assert.deepEqual((await clientB.get('dash:overview:k1')).value, { v: 1 })
  assert.deepEqual((await clientB.get('dash:stats:k2')).value, { v: 2 })

  // Client A invalidates ONLY `dash:overview:`
  await clientA.invalidate({ prefixes: ['dash:overview:'] })
  clientB.l1.clear() // Simulate cold/separate instance without Pub/Sub

  // L2 read of `dash:overview:k1` MUST miss immediately (epoch bumped), while `dash:stats:k2` still hits!
  assert.equal((await clientB.get('dash:overview:k1')).hit, false)
  const stillHit = await clientB.get('dash:stats:k2')
  assert.equal(stillHit.hit, true)
  assert.deepEqual(stillHit.value, { v: 2 })

  // Parent prefix `dash:` invalidates `dash:stats:k2` in L2 too
  await clientA.invalidate({ prefixes: ['dash:'] })
  clientB.l1.clear()
  assert.equal((await clientB.get('dash:stats:k2')).hit, false)

  // Subsequent writes under new epoch work normally across instances
  await clientA.set('dash:stats:k2', { v: 3 }, { ttlMs: 30_000 })
  const fresh = await clientB.get('dash:stats:k2')
  assert.equal(fresh.hit, true)
  assert.deepEqual(fresh.value, { v: 3 })

  await clientA.close()
  await clientB.close()
})

test('MultiTierCacheClient Bug #2 fix: L2 backfill uses remaining PTTL and self-heals corrupted JSON', async () => {
  let fakeNow = 1_700_000_000_000
  const sharedRedis = createMockRedis({ nowMs: () => fakeNow })
  const client = attachMockRedis(
    new MultiTierCacheClient({
      redisConfig: null,
      cacheConfig: { disabled: false, l1MaxItems: 64, defaultTtlMs: 60_000 },
    }),
    sharedRedis,
  )

  // Seed Redis key with 2500ms remaining TTL (much shorter than default 30_000ms L1 cap)
  await sharedRedis.set('vm2api:item:ttl', JSON.stringify({ ok: true }), 'PX', 2_500)

  const hit = await client.get('item:ttl')
  assert.equal(hit.hit, true)
  assert.equal(hit.tier, 'l2')
  assert.ok(hit.pttlMs <= 2_500 && hit.pttlMs > 0)

  // Verify L1 entry expires within remaining PTTL (~2500ms), NOT 30_000ms
  const l1Entry = client.l1.map.get('item:ttl')
  assert.ok(l1Entry)
  const l1Ttl = l1Entry.expiresAt - Date.now()
  assert.ok(l1Ttl <= 2_600, `expected L1 backfill TTL <= 2600ms, got ${l1Ttl}ms`)

  // Corrupted JSON in Redis is actively deleted and returns a clean miss
  await sharedRedis.set('vm2api:item:bad', '{not-valid-json', 'PX', 10_000)
  const badRes = await client.get('item:bad')
  assert.equal(badRes.hit, false)
  assert.equal(await sharedRedis.get('vm2api:item:bad'), null)

  // ±10% jitter produces TTL within [0.9 * base, 1.1 * base]
  for (let i = 0; i < 20; i += 1) {
    const t = client._applyJitter(10_000, 0, true)
    assert.ok(t >= 9_000 && t <= 11_000, `jittered TTL out of ±10% range: ${t}`)
  }

  await client.close()
})

test('MultiTierCacheClient getOrSetSWR returns stale immediately and coalesces background refresh', async () => {
  const client = new MultiTierCacheClient({
    redisConfig: null,
    cacheConfig: { disabled: false, l1MaxItems: 64, defaultTtlMs: 30_000 },
  })
  let calls = 0
  const loader = async () => {
    calls += 1
    await new Promise((r) => setTimeout(r, 10))
    return { gen: calls }
  }

  // Cold miss loads synchronously
  const v1 = await client.getOrSetSWR('dash:swr:1', loader, { freshTtlMs: 5_000, ttlMs: 30_000 })
  assert.deepEqual(v1, { gen: 1 })
  assert.equal(calls, 1)

  // Within fresh window -> direct return, 0 reload
  const v2 = await client.getOrSetSWR('dash:swr:1', loader, {
    freshTtlMs: 5_000,
    ttlMs: 30_000,
    now: Date.now() + 2_000,
  })
  assert.deepEqual(v2, { gen: 1 })
  assert.equal(calls, 1)

  // Past freshTtlMs (6s > 5s) but inside hard ttlMs (30s): 5 concurrent callers get stale v1 immediately
  // and trigger ONLY 1 background refresh!
  const staleNow = Date.now() + 6_000
  const staleBatch = await Promise.all(
    Array.from({ length: 5 }, () =>
      client.getOrSetSWR('dash:swr:1', loader, { freshTtlMs: 5_000, ttlMs: 30_000, now: staleNow }),
    ),
  )
  assert.ok(staleBatch.every((r) => r.gen === 1))

  // Wait for background refresh to finish
  await new Promise((r) => setTimeout(r, 30))
  assert.equal(calls, 2)

  // Next read serves freshly refreshed value gen=2
  const v3 = await client.getOrSetSWR('dash:swr:1', loader, { freshTtlMs: 5_000, ttlMs: 30_000 })
  assert.deepEqual(v3, { gen: 2 })
  assert.equal(client.stats().swr_refreshes, 1)

  await client.close()
})

test('createSnapshotCache provides bounded in-process LRU, singleflight, and SHA-256 ETag matching', async () => {
  const snap = createSnapshotCache({ maxEntries: 16, defaultTtlMs: 10_000 })
  const k1 = snap.buildKey('stats', { b: 2, a: 1 })
  const k2 = snap.buildKey('stats', { a: 1, b: 2 })
  assert.equal(k1, k2)

  let loads = 0
  const [r1, r2] = await Promise.all([
    snap.getOrLoad(k1, async () => {
      loads += 1
      await new Promise((r) => setTimeout(r, 10))
      return { total: 100 }
    }),
    snap.getOrLoad(k2, async () => {
      loads += 1
      return { total: 999 }
    }),
  ])
  assert.equal(loads, 1)
  assert.deepEqual(r1.value, { total: 100 })
  assert.equal(r1.etag, r2.etag)
  assert.equal(snap.matchesEtag(r1.etag, r1.etag), true)
  assert.equal(snap.matchesEtag(`W/${r1.etag}`, r1.etag), true)
  assert.equal(snap.matchesEtag('"other"', r1.etag), false)

  const hit = await snap.getOrLoad(k1, async () => ({ total: 555 }))
  assert.equal(hit.hit, true)
  assert.equal(hit.cacheStatus, 'hit')

  snap.invalidatePrefix('stats:')
  assert.equal(snap.get(k1).hit, false)
})

test('ApiKeyCache supports async L1+L2 get, L1-only bounded negative cache, version bump, and disabled-by-default outbox', async () => {
  const sharedRedis = createMockRedis()
  const pgQueries = []
  const fakePgPool = {
    async query(sql, params) {
      pgQueries.push({ sql, params })
      return { rows: [] }
    },
  }
  const client = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const cache = new ApiKeyCache(client, { ttlMs: 30_000, pgPool: fakePgPool })

  // Sync positive/negative backward compat
  cache.putSync('hash1', { id: 'key_1', status: 'active' })
  assert.deepEqual(cache.getSync('hash1'), { hit: true, value: { id: 'key_1', status: 'active' } })

  cache.putSync('missing_hash', null)
  assert.deepEqual(cache.getSync('missing_hash'), { hit: true, value: null })
  // Negative cache MUST NOT be written to Redis!
  assert.equal(await sharedRedis.get('vm2api:apikey:auth:missing_hash'), null)

  // Async get() coalesces misses, caches positive in L1+L2, negative ONLY in L1
  let missingLoads = 0
  const missRes = await cache.get('bad_key_hash', async () => {
    missingLoads += 1
    return null
  })
  assert.equal(missRes, null)
  assert.equal(await cache.get('bad_key_hash', async () => ({ id: 'should_not_run' })), null)
  assert.equal(missingLoads, 1)
  assert.equal(await sharedRedis.get('vm2api:apikey:auth:bad_key_hash'), null)

  let posLoads = 0
  const [a1, a2] = await Promise.all([
    cache.get('good_hash', async () => {
      posLoads += 1
      await new Promise((r) => setTimeout(r, 10))
      return { id: 'k_good', status: 'active' }
    }),
    cache.get('good_hash', async () => {
      posLoads += 1
      return { id: 'k_good', status: 'active' }
    }),
  ])
  assert.equal(posLoads, 1)
  assert.equal(a1.id, 'k_good')
  assert.equal(a2.id, 'k_good')

  // Version mismatch invalidates old Redis entry automatically
  const cacheV2 = new ApiKeyCache(client, { ttlMs: 30_000, version: 2 })
  client.l1.clear()
  const reloaded = await cacheV2.get('good_hash', async () => ({ id: 'k_good_v2', status: 'active' }))
  assert.equal(reloaded.id, 'k_good_v2')

  // invalidateHash evicts L1+L2 and does NOT write to auth_cache_invalidation_outbox by default
  await cache.invalidateHash('hash1', 'revoked')
  assert.deepEqual(cache.getSync('hash1'), { hit: false, value: null })
  assert.equal(pgQueries.length, 0)

  // Explicit opt-in enables outbox writes
  const outboxCache = new ApiKeyCache(client, { ttlMs: 30_000, pgPool: fakePgPool, enableOutbox: true })
  await outboxCache.invalidateHash('hash1', 'revoked')
  assert.equal(pgQueries.length, 1)
  assert.match(pgQueries[0].sql, /auth_cache_invalidation_outbox/)

  await client.close()
})

test('BillingCache caches balances, updates deterministically, and supports Dirty-Set Write-Behind (local + Redis)', async () => {
  // 1. Local fallback (no Redis)
  const client = new MultiTierCacheClient({ redisConfig: null })
  const billing = new BillingCache(client, { ttlMs: 60_000, jitterMs: 5_000 })

  let reads = 0
  const bal = await billing.getUserBalance('u1', async () => {
    reads += 1
    return 100
  })
  assert.equal(bal, 100)
  assert.equal(reads, 1)

  const afterDeduct = await billing.deductUserBalance('u1', 12.5)
  assert.equal(afterDeduct, 87.5)

  const cachedBal = await billing.getUserBalance('u1', async () => {
    reads += 1
    return 999
  })
  assert.equal(cachedBal, 87.5)
  assert.equal(reads, 1)

  const win1 = await billing.recordKeyWindowUsage('k1', '5h', 1.25, 3_600_000)
  const win2 = await billing.recordKeyWindowUsage('k1', '5h', 0.75, 3_600_000)
  assert.equal(win1, 1.25)
  assert.equal(win2, 2.0)

  // Dirty-Set write-behind in local fallback mode
  await billing.accumulateKeyUsage('k1', {
    requests: 1,
    tokens_in: 100,
    tokens_out: 50,
    cost: 0.25,
    last_used_at: '2026-11-28T10:00:00.000Z',
  })
  await billing.accumulateKeyUsage('k1', {
    requests: 2,
    tokens_in: 200,
    tokens_out: 80,
    cost: 0.5,
    last_used_at: '2026-11-28T10:01:00.000Z',
  })
  await billing.accumulateKeyUsage('k2', { requests: 1, cost: 0.1 })

  const popped = await billing.popDirtyKeyUsage(10)
  assert.equal(popped.length, 2)
  const k1Entry = popped.find((e) => e.keyId === 'k1')
  assert.equal(k1Entry.requests, 3)
  assert.equal(k1Entry.tokens_in, 300)
  assert.equal(k1Entry.tokens_out, 130)
  assert.ok(Math.abs(k1Entry.cost - 0.75) < 1e-9)
  assert.equal(k1Entry.last_used_at, '2026-11-28T10:01:00.000Z')
  assert.equal((await billing.popDirtyKeyUsage(10)).length, 0)

  // Failure readd merges additively with any new incoming delta
  await billing.accumulateKeyUsage('k1', { requests: 1, cost: 0.1 })
  await billing.readdDirtyKeyUsage([k1Entry])
  const rePopped = await billing.popDirtyKeyUsage(10)
  assert.equal(rePopped.length, 1)
  assert.equal(rePopped[0].requests, 4)
  assert.ok(Math.abs(rePopped[0].cost - 0.85) < 1e-9)
  await client.close()

  // 2. Redis mode Dirty-Set Write-Behind (atomic Lua HINCRBYFLOAT + SADD, SPOP + Pipeline drain)
  const sharedRedis = createMockRedis()
  const rClient = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const rBilling = new BillingCache(rClient)
  await rBilling.accumulateKeyUsage('rk1', {
    requests: 1,
    tokens_in: 50,
    cost: 0.15,
    last_used_at: '2026-11-28T12:00:00.000Z',
  })
  await rBilling.accumulateKeyUsage('rk1', {
    requests: 1,
    tokens_in: 70,
    cost: 0.35,
    last_used_at: '2026-11-28T12:05:00.000Z',
  })
  const rPopped = await rBilling.popDirtyKeyUsage(10)
  assert.equal(rPopped.length, 1)
  assert.equal(rPopped[0].requests, 2)
  assert.equal(rPopped[0].tokens_in, 120)
  assert.ok(Math.abs(rPopped[0].cost - 0.5) < 1e-9)
  assert.equal(rPopped[0].last_used_at, '2026-11-28T12:05:00.000Z')

  await rBilling.readdDirtyKeyUsage(rPopped)
  const rRePopped = await rBilling.popDirtyKeyUsage(10)
  assert.equal(rRePopped.length, 1)
  assert.equal(rRePopped[0].requests, 2)
  await rClient.close()
})

test('ConcurrencyCache enforces slot limits, batch counts, RPM buckets, and Sticky Sessions (local + Redis)', async () => {
  // Local fallback
  const client = new MultiTierCacheClient({ redisConfig: null })
  const conc = new ConcurrencyCache(client, { slotTtlSec: 30 })

  assert.equal(await conc.acquire('acct:1', 'req-a', 2), true)
  assert.equal(await conc.acquire('acct:1', 'req-b', 2), true)
  assert.equal(await conc.acquire('acct:1', 'req-c', 2), false)
  assert.equal(await conc.count('acct:1'), 2)

  await conc.release('acct:1', 'req-a')
  assert.equal(await conc.count('acct:1'), 1)
  assert.equal(await conc.acquire('acct:1', 'req-c', 2), true)

  // User-level concurrency + batch query
  assert.equal(await conc.acquireUser('u1', 'req-1', 2), true)
  assert.equal(await conc.acquireUser('u1', 'req-2', 2), true)
  assert.equal(await conc.acquireUser('u1', 'req-3', 2), false)
  const batch = await conc.getBatchConcurrency('user', ['u1', 'u2'])
  assert.equal(batch.get('u1'), 2)
  assert.equal(batch.get('u2'), 0)

  // Minute-bucket RPM enforcement
  const rpm1 = await conc.checkAndIncrRpm('key', 'k1', 2, 60)
  const rpm2 = await conc.checkAndIncrRpm('key', 'k1', 2, 60)
  const rpm3 = await conc.checkAndIncrRpm('key', 'k1', 2, 60)
  assert.equal(rpm1.allowed, true)
  assert.equal(rpm2.allowed, true)
  assert.equal(rpm3.allowed, false)
  assert.equal(await conc.getRpmCount('key', 'k1', 60), 2)

  // Sticky session helpers
  await conc.setSticky('g1:sessA', { accountId: 'acc1', vmId: 'vm1' }, { ttlMs: 30_000 })
  assert.deepEqual(await conc.getSticky('g1:sessA'), { accountId: 'acc1', vmId: 'vm1' })
  await conc.delSticky('g1:sessA')
  assert.equal(await conc.getSticky('g1:sessA'), null)
  await client.close()

  // Redis mode: Pipeline batch concurrency + MULTI/EXEC RPM + Sticky renewal
  const sharedRedis = createMockRedis()
  const rClient = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const rConc = new ConcurrencyCache(rClient, { slotTtlSec: 30 })

  await rConc.acquire('account:a1', 'r1', 3)
  await rConc.acquire('account:a1', 'r2', 3)
  await rConc.acquire('account:a2', 'r3', 3)
  const rBatch = await rConc.getBatchConcurrency('account', ['a1', 'a2', 'a3'])
  assert.equal(rBatch.get('a1'), 2)
  assert.equal(rBatch.get('a2'), 1)
  assert.equal(rBatch.get('a3'), 0)

  const rr1 = await rConc.checkAndIncrRpm('key', 'rk1', 2, 60)
  const rr2 = await rConc.checkAndIncrRpm('key', 'rk1', 2, 60)
  const rr3 = await rConc.checkAndIncrRpm('key', 'rk1', 2, 60)
  assert.equal(rr1.allowed, true)
  assert.equal(rr2.allowed, true)
  assert.equal(rr3.allowed, false)
  assert.equal(await rConc.getRpmCount('key', 'rk1', 60), 2)

  await rConc.setSticky('g1:sessB', 'acc_sticky_1', { ttlMs: 5_000 })
  assert.equal(await rConc.getSticky('g1:sessB', { renewTtlMs: 60_000 }), 'acc_sticky_1')
  const renewedTtl = await sharedRedis.pttl('vm2api:sticky:g1:sessB')
  assert.ok(renewedTtl > 10_000, `expected sticky TTL renewed to ~60s, got ${renewedTtl}ms`)
  await rConc.delSticky('g1:sessB')
  assert.equal(await rConc.getSticky('g1:sessB'), null)
  await rClient.close()
})

test('SchedulerCache disables outbox by default and DashboardCache supports SWR, namespaces, snapshotCache, and Leader Lock', async () => {
  const pgQueries = []
  const fakePgPool = {
    async query(sql, params) {
      pgQueries.push({ sql, params })
      return { rows: [] }
    },
  }
  const sharedRedis = createMockRedis()
  const client = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const sched = new SchedulerCache(client, { ttlMs: 30_000, pgPool: fakePgPool })
  const dash = new DashboardCache(client, { ttlMs: 30_000 })

  let builds = 0
  const v1 = sched.getOrBuildSync('pool', () => ({ n: ++builds }))
  const v2 = sched.getOrBuildSync('pool', () => ({ n: ++builds }))
  assert.equal(v1.n, 1)
  assert.equal(v2.n, 1)

  sched.bumpRevision({ eventType: 'accounts_updated' })
  const v3 = sched.getOrBuildSync('pool', () => ({ n: ++builds }))
  assert.equal(v3.n, 2)
  // Default outbox disabled -> zero PG writes!
  assert.equal(pgQueries.length, 0)

  // Dashboard getOrLoad + bypass + SWR + namespace invalidation
  let dashCalls = 0
  const d1 = await dash.getOrLoad('stats', { range: 'today' }, async () => ({ calls: ++dashCalls }))
  const d2 = await dash.getOrLoad('stats', { range: 'today' }, async () => ({ calls: ++dashCalls }))
  const d3 = await dash.getOrLoad('stats', { range: 'today' }, async () => ({ calls: ++dashCalls }), { bypass: true })
  assert.equal(d1.calls, 1)
  assert.equal(d2.calls, 1)
  assert.equal(d3.calls, 2)

  let panelCalls = 0
  let overviewCalls = 0
  await dash.getOrSetSWR('panel', { view: 'vms' }, async () => ({ c: ++panelCalls }), {
    freshTtlMs: 5_000,
    ttlMs: 20_000,
  })
  await dash.getOrSetSWR('overview', { tz: 'UTC' }, async () => ({ c: ++overviewCalls }), {
    freshTtlMs: 5_000,
    ttlMs: 20_000,
  })
  await dash.invalidateNamespace('panel')
  client.l1.clear()
  // panel invalidated across L1 & L2, overview untouched!
  const pReload = await dash.getOrSetSWR('panel', { view: 'vms' }, async () => ({ c: ++panelCalls }))
  const oStillCached = await dash.getOrSetSWR('overview', { tz: 'UTC' }, async () => ({ c: ++overviewCalls }))
  assert.equal(pReload.c, 2)
  assert.equal(oStillCached.c, 1)

  // Distributed leader lock (Redis SET NX PX + owner check release)
  const lock1 = await dash.acquireLeaderLock('dashboard-agg', 10_000)
  assert.equal(lock1.acquired, true)
  assert.ok(lock1.token)
  const lock2 = await dash.acquireLeaderLock('dashboard-agg', 10_000)
  assert.equal(lock2.acquired, false)
  // Wrong token cannot release
  assert.equal(await dash.releaseLeaderLock('dashboard-agg', 'wrong-token'), false)
  // Right token releases cleanly
  assert.equal(await dash.releaseLeaderLock('dashboard-agg', lock1.token), true)
  const lock3 = await dash.acquireLeaderLock('dashboard-agg', 10_000)
  assert.equal(lock3.acquired, true)
  await dash.releaseLeaderLock('dashboard-agg', lock3)

  await client.close()

  // Single-node leader lock without Redis acquires immediately
  const localClient = new MultiTierCacheClient({ redisConfig: null })
  const localDash = new DashboardCache(localClient)
  const localLock = await localDash.acquireLeaderLock('agg-local', 10_000)
  assert.equal(localLock.acquired, true)
  assert.equal(await localDash.releaseLeaderLock('agg-local', localLock.token), true)
  await localClient.close()
})

test('EntityCache caches panelUser, groupRateMultiplier, setting, poolAccess, vmOwner, and batched entityNames', async () => {
  const sharedRedis = createMockRedis()
  const client = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const entity = new EntityCache(client)

  // panelUser by username (case-insensitive) & id
  let userLoads = 0
  const u1 = await entity.getPanelUserByUsername('Alice', async () => {
    userLoads += 1
    return { id: 'u_1', username: 'Alice', status: 'active' }
  })
  const u2 = await entity.getPanelUserByUsername('alice', async () => {
    userLoads += 1
    return null
  })
  assert.equal(userLoads, 1)
  assert.equal(u1.id, 'u_1')
  assert.equal(u2.id, 'u_1')

  // groupRateMultiplier (including 0 for free groups across L1 + Redis L2, and safe default 1 for null/negative)
  assert.equal(await entity.getGroupRateMultiplier(1, async () => 1.5), 1.5)
  assert.equal(await entity.getGroupRateMultiplier('free_g', async () => 0), 0)
  // Simulate cold instance / L1 clear reading `0` back from Redis L2
  client.l1.clear()
  let zeroReloads = 0
  assert.equal(
    await entity.getGroupRateMultiplier('free_g', async () => {
      zeroReloads += 1
      return 9
    }),
    0,
  )
  assert.equal(zeroReloads, 0, 'rate_multiplier = 0 must hit Redis L2 without coercing to 1')
  assert.equal(
    entity.getGroupRateMultiplierSync('free_sync', () => 0),
    0,
  )
  assert.equal(
    entity.getGroupRateMultiplierSync('free_sync', () => 5),
    0,
  )
  assert.equal(await entity.getGroupRateMultiplier('null_g', async () => null), 1)
  assert.equal(await entity.getGroupRateMultiplier('neg_g', async () => -2), 1)
  assert.equal(
    await entity.getSetting('refusal_policy', async () => ({ strict: true })),
    await entity.getSetting('refusal_policy'),
  )
  assert.deepEqual(await entity.getPoolAccess('k1', async () => ({ pools: ['p1'] })), { pools: ['p1'] })
  assert.equal(await entity.getVmOwner('vm_1', async () => null), null) // caches null cleanly

  // Batched entityNames: L1 hit + L2 MGET hit + minimal DB backfill for missing only
  const fetchedBatches = []
  const names1 = await entity.getEntityNames('users', ['u1', 'u2'], async (missing) => {
    fetchedBatches.push(missing)
    return new Map(missing.map((id) => [id, `name_${id}`]))
  })
  assert.deepEqual(fetchedBatches, [['u1', 'u2']])
  assert.equal(names1.get('u1'), 'name_u1')
  assert.equal(names1.get('u2'), 'name_u2')

  // Clear L1 -> u2 comes from Redis L2 MGET, ONLY u3 hits batchLoader!
  client.l1.clear()
  const names2 = await entity.getEntityNames('users', ['u2', 'u3'], async (missing) => {
    fetchedBatches.push(missing)
    return { u3: 'name_u3' }
  })
  assert.deepEqual(fetchedBatches[1], ['u3'])
  assert.equal(names2.get('u2'), 'name_u2')
  assert.equal(names2.get('u3'), 'name_u3')

  // Targeted table invalidation evicts both L1 & L2
  await entity.invalidateNames('users')
  client.l1.clear()
  const names3 = await entity.getEntityNames('users', ['u2'], async (missing) => ({ u2: 'renamed_u2' }))
  assert.equal(names3.get('u2'), 'renamed_u2')

  await client.close()
})

test('isRoutineApiKeyUsageUpdate and onDbTablesMutated prevent L1 invalidation storms while mapping panel/entity tables', async () => {
  // Exact SQL from ApiKeysRepo._recordUsage
  const recordUsageSql = `
    UPDATE api_keys SET
      requests = requests + 1,
      quota_requests_used = quota_requests_used + 1,
      tokens_in = tokens_in + ?,
      tokens_out = tokens_out + ?,
      cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?,
      cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + ?,
      quota_used = quota_used + ?,
      usage_5h = ?, window_5h_start = ?,
      usage_1d = ?, window_1d_start = ?,
      usage_7d = ?, window_7d_start = ?,
      last_used_at = ?,
      updated_at = ?
    WHERE id = ?
  `
  assert.equal(isRoutineApiKeyUsageUpdate(recordUsageSql), true)
  assert.equal(isRoutineApiKeyUsageUpdate('UPDATE api_keys SET last_used_at = ? WHERE id = ?'), true)
  assert.equal(
    isRoutineApiKeyUsageUpdate(
      'UPDATE api_keys AS k SET requests = k.requests + v.r, quota_used = k.quota_used + v.c FROM (VALUES ($1, $2, $3)) AS v(id, r, c) WHERE k.id = v.id',
    ),
    true,
  )

  // Structural mutations MUST NOT be classified as routine usage updates
  assert.equal(
    isRoutineApiKeyUsageUpdate("UPDATE api_keys SET status = 'quota_exhausted', updated_at = ? WHERE id = ?"),
    false,
  )
  assert.equal(isRoutineApiKeyUsageUpdate('UPDATE api_keys SET name = ?, quota = ? WHERE id = ?'), false)
  assert.equal(isRoutineApiKeyUsageUpdate('INSERT INTO api_keys (id, name) VALUES (?, ?)'), false)
  assert.equal(isRoutineApiKeyUsageUpdate('DELETE FROM api_keys WHERE id = ?'), false)

  // Verify runtime routing: `api_keys:usage` keeps ApiKeyCache L1 warm, while `vms`/`settings`/`users` invalidate panel & entity caches
  await closeCacheRuntime()
  const rt = await initCacheRuntime({ redisConfig: null })
  try {
    rt.apiKeys.putSync('k_hot_hash', { id: 'k_hot', status: 'active' })
    rt.onDbTablesMutated(['api_keys:usage'])
    assert.equal(rt.apiKeys.getSync('k_hot_hash').hit, true, 'routine usage update must NOT nuke ApiKeyCache L1')

    // Structural api_keys mutation DOES invalidate ApiKeyCache
    rt.onDbTablesMutated(['api_keys'])
    assert.equal(rt.apiKeys.getSync('k_hot_hash').hit, false)

    // SQLite / explicit table mutation entry invalidates panel + entity namespaces
    let vmPanelCalls = 0
    await rt.dashboard.getOrSetSWR('panel', { page: 'vms' }, async () => ({ v: ++vmPanelCalls }))
    await rt.entity.getVmOwner('vm1', async () => 'owner1')
    notifyDbTablesMutated(['vms'])
    assert.equal((await rt.dashboard.getOrSetSWR('panel', { page: 'vms' }, async () => ({ v: ++vmPanelCalls }))).v, 2)
    assert.equal(await rt.entity.getVmOwner('vm1', async () => 'owner2'), 'owner2')

    // Settings mutation invalidates entity.setting and panel
    await rt.entity.getSetting('policy', async () => ({ a: 1 }))
    notifyDbTablesMutated('settings')
    assert.deepEqual(await rt.entity.getSetting('policy', async () => ({ a: 2 })), { a: 2 })

    // Risk ban tables invalidate risk:bans:session: and risk:bans:device: caches
    await rt.client.set('risk:bans:session:s1', { blocked: true }, { ttlMs: 15_000 })
    await rt.client.set('risk:bans:device:d1', { blocked: true }, { ttlMs: 15_000 })
    await rt.client.set('risk:guards:g1', { blocked: true }, { ttlMs: 15_000 })

    // Routine hit_count updates emit `<table>:hit` and MUST NOT nuke risk:bans:* or risk:guards:*
    assert.equal(
      isRoutineRefusalHitUpdate(
        'UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = ? WHERE device_id = ?',
      ),
      true,
    )
    assert.equal(
      isRoutineRefusalHitUpdate(
        'UPDATE refusal_session_blocks SET hit_count = hit_count + 1, last_seen_at = ? WHERE session_id = ?',
      ),
      true,
    )
    assert.equal(
      isRoutineRefusalHitUpdate(
        'UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = ? WHERE fingerprint = ?',
      ),
      true,
    )
    assert.equal(
      isRoutineRefusalHitUpdate(
        'UPDATE refusal_device_blocks SET expires_at = NULL, last_seen_at = ? WHERE device_id = ?',
      ),
      false,
    )
    assert.equal(isRoutineRefusalHitUpdate('DELETE FROM refusal_device_blocks WHERE device_id = ?'), false)
    assert.equal(
      isRoutineRefusalHitUpdate(
        'UPDATE refusal_device_blocks SET hit_count = hit_count + 1 WHERE device_id = ?; DELETE FROM refusal_device_blocks',
      ),
      false,
    )

    notifyDbTablesMutated(['refusal_device_blocks:hit', 'refusal_session_blocks:hit', 'refusal_guards:hit'])
    assert.equal(
      (await rt.client.get('risk:bans:session:s1')).hit,
      true,
      'session hit_count must not nuke risk:bans:session:',
    )
    assert.equal(
      (await rt.client.get('risk:bans:device:d1')).hit,
      true,
      'device hit_count must not nuke risk:bans:device:',
    )
    assert.equal((await rt.client.get('risk:guards:g1')).hit, true, 'guard hit_count must not nuke risk:guards:')

    notifyDbTablesMutated(['refusal_session_blocks'])
    assert.equal((await rt.client.get('risk:bans:session:s1')).hit, false)
    assert.equal((await rt.client.get('risk:bans:device:d1')).hit, true)
    notifyDbTablesMutated(['refusal_device_blocks'])
    assert.equal((await rt.client.get('risk:bans:device:d1')).hit, false)
    notifyDbTablesMutated(['refusal_guards'])
    assert.equal((await rt.client.get('risk:guards:g1')).hit, false)
  } finally {
    await closeCacheRuntime()
  }
})

test('invalidateAllCaches clears all domain prefixes, L2 epochs, dashboard.snapshotCache, liveLogs, and RefusalGuardsRepo snapshots', async () => {
  await closeCacheRuntime()
  const sharedRedis = createMockRedis()
  const rt = await initCacheRuntime({ redisConfig: null })
  attachMockRedis(rt.client, sharedRedis)

  const testDb = await openTestDatabase({ prefix: 'cache_inv_all' })
  const { db } = testDb
  let customClearCalls = 0
  const unregister = registerLocalCacheClearer(() => {
    customClearCalls += 1
  })

  try {
    // Seed every single domain prefix in L1 + mock Redis L2
    const samples = [
      ['apikey:auth:h1', { id: 'k1' }],
      ['billing:bal:u1', 42],
      ['sched:snap:pool1', { rev: 1 }],
      ['dash:panel:vms', { count: 3 }],
      ['entity:user:id:usr_dirty_only', { v: { id: 'usr_dirty_only', username: 'DirtyGhost' } }],
      ['risk:bans:session:s1', { blocked: true }],
      ['live:req:r1', { request_id: 'r1' }],
    ]
    for (const [k, v] of samples) {
      await rt.client.set(k, v, { ttlMs: 60_000 })
    }
    rt.apiKeys.putSync('missing_hash', null)
    rt.scheduler.getOrBuildSync('sched-local', () => ({ ok: true }))
    rt.dashboard.snapshotCache.set('panel:snap:1', { rows: [1, 2] }, 60_000)
    await rt.liveLogs.startRequest('req-live-clear', { started_at: Date.now(), session_id: 'sess-clear' })

    // Seed RefusalGuardsRepo in-process snapshot and then mutate DB directly underneath it
    const guards = new RefusalGuardsRepo(db)
    guards.remember({ fingerprint: 'fp_dirty_guard', model: 'claude-sonnet-4-6', preview: 'blocked' })
    assert.ok(guards.get('fp_dirty_guard'), 'guard snapshot must be warm before restore')
    db.prepare('DELETE FROM refusal_guards WHERE fingerprint = ?').run('fp_dirty_guard')
    assert.ok(guards.get('fp_dirty_guard'), 'without invalidation, stale in-process snapshot still returns old row')

    assert.equal(rt.dashboard.snapshotCache.get('panel:snap:1').hit, true)
    assert.equal(rt.liveLogs._localInflight.size, 1)
    assert.equal(rt.apiKeys.getSync('missing_hash').hit, true)
    assert.equal(rt.scheduler.snapshots.size, 1)

    await invalidateAllCaches()

    // Every single prefix must be evicted from both L1 and L2 (epochs bumped)
    for (const prefix of ALL_CACHE_PREFIXES) {
      const epochRaw = await sharedRedis.get(`vm2api:epoch:${prefix}`)
      assert.ok(Number(epochRaw) >= 1, `expected Redis epoch bumped for ${prefix}`)
    }
    for (const [k] of samples) {
      assert.equal(rt.client.getL1(k).hit, false, `L1 entry ${k} must be evicted`)
      assert.equal((await rt.client.get(k)).hit, false, `L2 entry ${k} must be invalidated via epoch bump`)
    }
    assert.equal(rt.dashboard.snapshotCache.get('panel:snap:1').hit, false)
    assert.equal(rt.liveLogs._localInflight.size, 0)
    assert.equal(rt.apiKeys.getSync('missing_hash').hit, false)
    assert.equal(rt.scheduler.snapshots.size, 0)
    assert.ok(customClearCalls >= 1, 'registered local cache clearer must run')
    assert.equal(
      guards.get('fp_dirty_guard'),
      null,
      'RefusalGuardsRepo snapshot must reload cleanly after invalidateAllCaches',
    )
  } finally {
    unregister()
    await testDb.close()
    await closeCacheRuntime()
  }
})

test('SchedulerSnapshotCache & SchedulerCache: L1 fresh hit, non-blocking SWR singleflight, Redis L2 rev sync, and invalidateAll', async () => {
  const sharedRedis = createMockRedis()
  const clientA = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const clientB = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const schedA = new SchedulerCache(clientA, { freshTtlMs: 2_000, staleTtlMs: 10_000 })
  const schedB = new SchedulerCache(clientB, { freshTtlMs: 2_000, staleTtlMs: 10_000 })

  let loadCount = 0
  let generation = 1
  const asyncLoader = async () => {
    loadCount += 1
    const gen = generation
    await new Promise((r) => setTimeout(r, 15))
    return {
      byAccountId: new Map([
        [
          'acc-1',
          {
            account: { account_id: 'acc-1', status: 'active', gen },
            state: { account_id: 'acc-1', vm_id: 'vm-1', status: 'ready' },
          },
        ],
      ]),
      byVmId: new Map([
        ['vm-1', { id: 'vm-1', status: 'running', claude: { account_uuid: 'acc-1', account_tier: 'max' } }],
      ]),
      authoritative: true,
    }
  }

  // 1. Cold start: 5 concurrent async callers coalesce into 1 DB load and populate Redis L2
  const coldResults = await Promise.all(Array.from({ length: 5 }, () => schedA.getSchedulingSnapshotAsync(asyncLoader)))
  assert.equal(loadCount, 1)
  assert.equal(coldResults[0].byAccountId.get('acc-1').account.gen, 1)
  assert.equal(coldResults[0].byAccountId.get('acc-1').runtime.status, 'ready')
  assert.equal(coldResults[0].byVmId.get('vm-1').id, 'vm-1')
  assert.ok(await sharedRedis.get(`vm2api:${SCHED_SNAPSHOT_KEY}`), 'snapshot must be persisted to Redis L2')

  // 2. Fresh window (< 2s): sync & async reads hit pure memory L1 with 0 DB and 0 Redis ops
  const opsBeforeFresh = sharedRedis.ops.length
  const syncHit = schedA.getSchedulingSnapshotSync(() => {
    throw new Error('syncLoader must not run during fresh L1 hit')
  })
  const asyncHit = await schedA.getSchedulingSnapshotAsync(() => {
    throw new Error('asyncLoader must not run during fresh L1 hit')
  })
  assert.equal(syncHit.byAccountId.get('acc-1').account.gen, 1)
  assert.equal(asyncHit.byAccountId.get('acc-1').account.gen, 1)
  assert.equal(sharedRedis.ops.length, opsBeforeFresh, 'fresh L1 hit must incur 0 Redis RTT')

  // 3. Second instance cold-starts directly from Redis L2 with 0 DB loader calls
  let instBLoads = 0
  const fromL2 = await schedB.getSchedulingSnapshotAsync(async () => {
    instBLoads += 1
    return asyncLoader()
  })
  assert.equal(instBLoads, 0, 'instance B must hydrate from Redis L2 without hitting DB')
  assert.equal(fromL2.byAccountId.get('acc-1').account.gen, 1)
  assert.equal(fromL2.byVmId.get('vm-1').id, 'vm-1')

  // 4. SWR grace window (2s <= age < 10s): returns stale snapshot immediately and coalesces 1 background refresh
  generation = 2
  const staleNow = Date.now() + 3_000
  const swrBatch = [
    schedA.getSchedulingSnapshotSync(
      () => {
        throw new Error('syncLoader must not block during SWR grace')
      },
      { now: staleNow, asyncRefresher: asyncLoader },
    ),
    ...(await Promise.all(
      Array.from({ length: 4 }, () => schedA.getSchedulingSnapshotAsync(asyncLoader, { now: staleNow })),
    )),
  ]
  assert.ok(
    swrBatch.every((s) => s.byAccountId.get('acc-1').account.gen === 1),
    'all callers during SWR window must immediately receive stale gen=1 without blocking',
  )
  await new Promise((r) => setTimeout(r, 35))
  assert.equal(loadCount, 2, 'concurrent SWR hits must coalesce into exactly 1 background refresh')
  const refreshed = schedA.getSchedulingSnapshotSync()
  assert.equal(refreshed.byAccountId.get('acc-1').account.gen, 2)

  // 5. bumpRevision() increments sched:rev, deletes sched:snapshot:v1, and invalidates local + cross-instance L2
  generation = 3
  schedA.bumpRevision({ eventType: 'accounts_updated' })
  await new Promise((r) => setTimeout(r, 10))
  assert.equal(schedA.getSchedulingSnapshotSync(), null, 'bumpRevision must synchronously clear L1 snapshot')
  assert.ok(Number(await sharedRedis.get(`vm2api:${SCHED_REV_KEY}`)) >= 1, 'sched:rev must be bumped in Redis')
  assert.equal(await sharedRedis.get(`vm2api:${SCHED_SNAPSHOT_KEY}`), null, 'sched:snapshot:v1 must be deleted')

  // Instance B clears local and reads -> sees bumped sched:rev and reloads fresh gen=3
  schedB.invalidateSchedulingSnapshot()
  const afterBumpB = await schedB.getSchedulingSnapshotAsync(asyncLoader)
  assert.equal(afterBumpB.byAccountId.get('acc-1').account.gen, 3)

  // 6. primeSchedulingSnapshot + invalidateAll synchronously clear all local snapshots
  schedA.getOrBuildSync('legacy-k', () => ({ ok: true }))
  schedA.primeSchedulingSnapshot({
    byAccountId: new Map([
      ['acc-p', { account: { account_id: 'acc-p' }, state: { account_id: 'acc-p', status: 'ready' } }],
    ]),
    byVmId: new Map(),
  })
  assert.equal(schedA.getSchedulingSnapshotSync().byAccountId.has('acc-p'), true)
  schedA.invalidateAll({ broadcast: false })
  assert.equal(schedA.snapshots.size, 0)
  assert.equal(schedA.getSchedulingSnapshotSync(), null)

  // 7. Standalone SchedulerSnapshotCache without Redis degrades cleanly to in-process L1 + invalidation
  const localOnly = new SchedulerSnapshotCache(null, { freshTtlMs: 2_000, staleTtlMs: 10_000 })
  let localLoads = 0
  const s1 = localOnly.getSchedulingSnapshotSync(() => {
    localLoads += 1
    return { byAccountId: new Map([['a', { account: { account_id: 'a' }, state: null }]]), byVmId: new Map() }
  })
  const s2 = localOnly.getSchedulingSnapshotSync(() => {
    localLoads += 1
    return { byAccountId: new Map(), byVmId: new Map() }
  })
  assert.equal(localLoads, 1)
  assert.equal(s1, s2)
  localOnly.invalidateSchedulingSnapshot()
  assert.equal(localOnly.getSchedulingSnapshotSync(), null)

  await clientA.close()
  await clientB.close()
})

test('cache runtime onInvalidate clears peer dashboard snapshotCache for dash:* sub-prefixes and dash: root', async () => {
  await closeCacheRuntime()
  const runtime = await initCacheRuntime({ redisConfig: null })
  try {
    const dash = runtime.dashboard
    let statsLoads = 0
    let overviewLoads = 0
    await dash.getOrLoadSnapshot('stats', { range: 'today' }, async () => ({ v: ++statsLoads }))
    await dash.getOrLoadSnapshot('stats-filtered', { owner: 'u1' }, async () => ({ v: ++statsLoads }))
    await dash.getOrLoadSnapshot('overview', { tz: 'UTC' }, async () => ({ v: ++overviewLoads }))

    // Simulate remote broadcast from another instance for dash:stats: and dash:stats-filtered:
    runtime.client._handleRemoteInvalidation(
      JSON.stringify({
        origin: 'remote-peer-node',
        keys: [],
        prefixes: ['dash:stats:', 'dash:stats-filtered:'],
      }),
    )

    const statsAfter = await dash.getOrLoadSnapshot('stats', { range: 'today' }, async () => ({ v: ++statsLoads }))
    assert.equal(statsAfter.hit, false, 'dash:stats: broadcast must evict peer stats snapshotCache entry')
    const filteredAfter = await dash.getOrLoadSnapshot('stats-filtered', { owner: 'u1' }, async () => ({
      v: ++statsLoads,
    }))
    assert.equal(filteredAfter.hit, false, 'dash:stats-filtered: broadcast must evict peer stats-filtered entry')
    const overviewAfter = await dash.getOrLoadSnapshot('overview', { tz: 'UTC' }, async () => ({
      v: ++overviewLoads,
    }))
    assert.equal(overviewAfter.hit, true, 'unrelated overview snapshot must remain cached')

    // Root dash: broadcast clears all snapshotCache entries
    runtime.client._handleRemoteInvalidation(
      JSON.stringify({
        origin: 'remote-peer-node',
        keys: [],
        prefixes: ['dash:'],
      }),
    )
    const overviewAfterRoot = await dash.getOrLoadSnapshot('overview', { tz: 'UTC' }, async () => ({
      v: ++overviewLoads,
    }))
    assert.equal(overviewAfterRoot.hit, false, 'dash: root broadcast must clear all peer snapshotCache entries')
  } finally {
    await closeCacheRuntime()
  }
})

test('DashboardCache namespace aliases include panel-totals, ops-window, and stats-filtered', async () => {
  const client = new MultiTierCacheClient({ redisConfig: null })
  const dash = new DashboardCache(client)
  const seenPrefixes = []
  client.onInvalidate((ev) => {
    if (Array.isArray(ev?.prefixes)) seenPrefixes.push(...ev.prefixes)
  })
  try {
    await dash.invalidateNamespace('stats')
    assert.ok(seenPrefixes.includes('dash:stats:'))
    assert.ok(seenPrefixes.includes('dash:stats-filtered:'))

    seenPrefixes.length = 0
    await dash.invalidateNamespace('panel')
    assert.ok(seenPrefixes.includes('dash:panel:'))
    assert.ok(seenPrefixes.includes('dash:panel-totals:'))
    assert.ok(seenPrefixes.includes('dash:ops-window:'))
  } finally {
    await client.close()
  }
})

test('MultiTierCacheClient evalLua uses EVALSHA with NOSCRIPT fallback and pgNotify reconnects after error/end', async () => {
  // 1. EVALSHA + NOSCRIPT fallback
  const evalshaCalls = []
  const evalCalls = []
  const loadedShas = new Set()
  const fakeRedis = {
    async evalsha(sha, numKeys, ...rest) {
      evalshaCalls.push(sha)
      if (!loadedShas.has(sha)) throw new Error('NOSCRIPT No matching script. Please use EVAL.')
      return `sha:${numKeys}:${rest.join(',')}`
    },
    async eval(script, numKeys, ...rest) {
      evalCalls.push(script)
      const sha = evalshaCalls[evalshaCalls.length - 1]
      if (sha) loadedShas.add(sha)
      return `eval:${numKeys}:${rest.join(',')}`
    },
    async quit() {},
    disconnect() {},
  }
  const luaClient = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), fakeRedis)
  try {
    const r1 = await luaClient.evalLua('return ARGV[1]', ['k1'], ['v1'])
    assert.match(r1, /^eval:1:vm2api:k1,v1$/)
    assert.equal(evalshaCalls.length, 1)
    assert.equal(evalCalls.length, 1)

    const r2 = await luaClient.evalLua('return ARGV[1]', ['k1'], ['v2'])
    assert.match(r2, /^sha:1:vm2api:k1,v2$/)
    assert.equal(evalshaCalls.length, 2)
    assert.equal(evalCalls.length, 1, 'second invocation must hit EVALSHA without resending script')
  } finally {
    await luaClient.close()
  }

  // 2. pgNotify error/end calls release(true) once and reconnects with backoff
  const clients = []
  const fakePool = {
    async connect() {
      const listeners = new Map()
      const c = {
        releasedArgs: [],
        on(ev, fn) {
          if (!listeners.has(ev)) listeners.set(ev, [])
          listeners.get(ev).push(fn)
        },
        emit(ev, arg) {
          for (const fn of listeners.get(ev) || []) fn(arg)
        },
        async query() {
          return { rows: [] }
        },
        release(destroy) {
          c.releasedArgs.push(destroy)
        },
      }
      clients.push(c)
      return c
    },
  }
  const pgClient = new MultiTierCacheClient({
    redisConfig: null,
    cacheConfig: { disabled: false, l1MaxItems: 64, defaultTtlMs: 30_000, pgNotifyRetryBaseMs: 20 },
  })
  try {
    await pgClient.connect({ pgPool: fakePool })
    assert.equal(clients.length, 1)
    assert.equal(pgClient.stats().mode, 'l1+pg_notify')

    // Populate L1 and register an invalidation listener before disconnect
    pgClient.setL1('apikey:stale', { status: 'active' }, 60_000)
    assert.equal(pgClient.getL1('apikey:stale').hit, true)
    const reconnectEvents = []
    pgClient.onInvalidate((ev) => reconnectEvents.push(ev))

    // Emit error followed by end: must call release(true) exactly once and schedule reconnect
    clients[0].emit('error', new Error('connection terminated'))
    clients[0].emit('end')
    assert.deepEqual(clients[0].releasedArgs, [true])
    assert.equal(pgClient.pgNotifyClient, null)

    await new Promise((r) => setTimeout(r, 80))
    assert.equal(clients.length, 2, 'pgNotify listener must reconnect automatically after disconnect')
    assert.equal(pgClient.pgNotifyClient, clients[1])
    assert.equal(pgClient.stats().mode, 'l1+pg_notify')
    assert.equal(
      pgClient.getL1('apikey:stale').hit,
      false,
      'pgNotify reconnect must clear stale L1 entries cached before disconnect',
    )
    assert.ok(
      reconnectEvents.some((ev) => ev.reason === 'pg_notify_reconnect' && ev.prefixes.includes('apikey:')),
      'pgNotify reconnect must notify domain cache invalidation listeners',
    )
  } finally {
    await pgClient.close()
  }

  // 3. Redis startup / subscriber partial failure schedules backoff retry and recovers to l1+redis
  let redisAttempt = 0
  const makeStubRedis = ({ failConnect = false, failSubConnect = false } = {}) => {
    const handlers = new Map()
    const inst = {
      disconnected: false,
      subscribed: [],
      on(ev, fn) {
        if (!handlers.has(ev)) handlers.set(ev, [])
        handlers.get(ev).push(fn)
      },
      async connect() {
        if (failConnect) throw new Error('ECONNREFUSED')
      },
      duplicate() {
        return makeStubRedis({ failConnect: failSubConnect })
      },
      async subscribe(ch) {
        inst.subscribed.push(ch)
        return 1
      },
      async quit() {
        inst.disconnected = true
      },
      disconnect() {
        inst.disconnected = true
      },
    }
    return inst
  }
  const recoverClient = new MultiTierCacheClient({
    redisConfig: { url: 'redis://127.0.0.1:6379/0', keyPrefix: 'test:' },
    cacheConfig: { disabled: false, l1MaxItems: 64, defaultTtlMs: 30_000, redisRetryBaseMs: 25, redisRetryMaxMs: 50 },
  })
  recoverClient._createRedisClient = () => {
    redisAttempt += 1
    // Attempt 1: main connect fails; Attempt 2: main succeeds but pubsub fails; Attempt 3: both succeed
    if (redisAttempt === 1) return makeStubRedis({ failConnect: true })
    if (redisAttempt === 2) return makeStubRedis({ failSubConnect: true })
    return makeStubRedis()
  }
  try {
    await recoverClient.connect({ pgPool: fakePool })
    assert.equal(recoverClient.hasRedis, false, 'initial failure degrades gracefully')
    assert.ok(recoverClient.pgNotifyClient, 'falls back to pgNotify while Redis is down')
    recoverClient.setL1('entity:stale_while_degraded', { v: 1 }, 60_000)

    await new Promise((r) => setTimeout(r, 220))
    assert.equal(redisAttempt, 3, 'must retry with backoff until both main and pubsub succeed')
    assert.equal(recoverClient.hasRedis, true)
    assert.equal(recoverClient.stats().mode, 'l1+redis')
    assert.equal(recoverClient.pgNotifyClient, null, 'must release fallback pgNotifyClient once Redis recovers')
    assert.equal(
      recoverClient.getL1('entity:stale_while_degraded').hit,
      false,
      'must clear L1 entries cached while degraded upon Redis recovery',
    )
  } finally {
    await recoverClient.close()
  }
})

test('BillingCache.popDirtyKeyUsage preserves deltas when claim response is lost and compensation also fails', async () => {
  // 1. Two-phase claim executes on Redis (delta moved to inflight), then network drops the response AND
  //    immediate reclaim also fails -> next pop after network recovery must still return the exact delta.
  let fakeNow = Date.now()
  const baseRedis = createMockRedis({ nowMs: () => fakeNow })
  let dropClaimResponse = false
  let failReclaim = false
  const flakyRedis = {
    ...baseRedis,
    pipeline() {
      const inner = baseRedis.pipeline()
      let isClaimPipe = false
      let isReclaimPipe = false
      return {
        ...inner,
        eval(script, numKeys, ...rest) {
          if (script.includes("redis.call('ZSCORE', inflightZset, keyId)")) isClaimPipe = true
          if (script.includes("redis.call('SADD', dirtyKey, keyId)")) isReclaimPipe = true
          inner.eval(script, numKeys, ...rest)
          return this
        },
        del(...k) {
          inner.del(...k)
          return this
        },
        zrem(k, ...m) {
          inner.zrem(k, ...m)
          return this
        },
        async exec() {
          if (isReclaimPipe && failReclaim) {
            throw new Error('redis still disconnected during reclaim')
          }
          // Execute Lua on Redis FIRST, then drop the response to simulate post-execution network loss
          const res = await inner.exec()
          if (isClaimPipe && dropClaimResponse) {
            throw new Error('socket closed after Redis executed claim')
          }
          return res
        },
      }
    },
  }

  const client = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), flakyRedis)
  const billing = new BillingCache(client, { inflightLeaseMs: 1_000 })
  try {
    await billing.accumulateKeyUsage('k1', { requests: 1, cost: 2.5 })

    // Simulate post-execution response loss + immediate reclaim failure
    dropClaimResponse = true
    failReclaim = true
    const first = await billing.popDirtyKeyUsage(100)
    assert.deepEqual(first, [])

    // Network recovers -> same instance reclaims via _pendingRecoverKeyIds and pops intact delta
    dropClaimResponse = false
    failReclaim = false
    const second = await billing.popDirtyKeyUsage(100)
    assert.equal(second.length, 1)
    assert.equal(second[0].keyId, 'k1')
    assert.equal(second[0].requests, 1)
    assert.ok(Math.abs(second[0].cost - 2.5) < 1e-9)

    // 2. Simulate full process crash (fresh BillingCache with empty _pendingRecoverKeyIds) ->
    //    once inflight lease expires, another instance reclaims from inflight_zset with zero loss.
    await billing.accumulateKeyUsage('k2', { requests: 3, cost: 4.25 })
    dropClaimResponse = true
    failReclaim = true
    assert.deepEqual(await billing.popDirtyKeyUsage(100), [])

    dropClaimResponse = false
    failReclaim = false
    const peerBilling = new BillingCache(client, { inflightLeaseMs: 1_000 })
    // Before lease expiry, peer must not duplicate-claim k2
    assert.deepEqual(await peerBilling.popDirtyKeyUsage(100), [])
    // After lease expires (advance clock by >1000ms), peer reclaims and pops k2 cleanly
    const origDateNow = Date.now
    try {
      Date.now = () => fakeNow + 2_000
      fakeNow += 2_000
      const recovered = await peerBilling.popDirtyKeyUsage(100)
      assert.equal(recovered.length, 1)
      assert.equal(recovered[0].keyId, 'k2')
      assert.equal(recovered[0].requests, 3)
      assert.ok(Math.abs(recovered[0].cost - 4.25) < 1e-9)
    } finally {
      Date.now = origDateNow
    }
  } finally {
    await client.close()
  }
})

test('BillingCache F05 claimDirtyKeyUsage keeps inflight until ackDirtyKeyUsage and rejects stale leaseGen ACK', async () => {
  let fakeNow = Date.now()
  const baseRedis = createMockRedis({ nowMs: () => fakeNow })
  const client = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), baseRedis)
  const billingA = new BillingCache(client, { inflightLeaseMs: 1_000 })
  const billingB = new BillingCache(client, { inflightLeaseMs: 1_000 })
  const origDateNow = Date.now
  try {
    Date.now = () => fakeNow
    await billingA.accumulateKeyUsage('k_f05', { requests: 2, cost: 3.5 })

    // 1. Phase 1 claim leaves inflight staging hash alive until post-commit ACK
    const batchA = await billingA.claimDirtyKeyUsage(100)
    assert.equal(batchA.entries.length, 1)
    assert.equal(batchA.redisClaims.length, 1)
    assert.equal(batchA.entries[0].requests, 2)
    assert.ok(Math.abs(batchA.entries[0].cost - 3.5) < 1e-9)
    const inflightKey = client.redisKey('billing:keyusage:inflight:k_f05')
    assert.ok(baseRedis.store.has(inflightKey), 'claim must NOT delete inflight hash before DB commit')

    // 2. Crash simulation before ACK + lease expiry -> worker B reclaims and claims new generation
    fakeNow += 2_000
    const batchB = await billingB.claimDirtyKeyUsage(100)
    assert.equal(batchB.entries.length, 1)
    assert.equal(batchB.entries[0].requests, 2)
    assert.notEqual(batchA.redisClaims[0].leaseGen, batchB.redisClaims[0].leaseGen)

    // 3. Slow worker A wakes up with stale leaseGen -> ACK & reclaim must return 0 and preserve B's inflight!
    assert.equal(await billingA.ackDirtyKeyUsage(batchA.redisClaims), 0)
    await billingA.reclaimDirtyKeyUsage(batchA.redisClaims)
    assert.ok(baseRedis.store.has(inflightKey), 'stale leaseGen must NOT clobber worker B inflight hash')
    assert.equal((await baseRedis.hgetall(inflightKey))._lease_gen, batchB.redisClaims[0].leaseGen)

    // 4. Worker B finishes PG commit and ACKs with matching leaseGen -> cleanly clears inflight
    assert.equal(await billingB.ackDirtyKeyUsage(batchB.redisClaims), 1)
    assert.equal(baseRedis.store.has(inflightKey), false)
    assert.deepEqual((await billingB.claimDirtyKeyUsage(100)).entries, [])

    // 5. DB failure reclaim rolls delta back without losing concurrent deltas
    await billingA.accumulateKeyUsage('k_f05_fail', { requests: 1, cost: 1.0 })
    const failedBatch = await billingA.claimDirtyKeyUsage(100)
    await billingA.accumulateKeyUsage('k_f05_fail', { requests: 4, cost: 2.0 })
    await billingA.reclaimDirtyKeyUsage(failedBatch.redisClaims)
    const retried = await billingA.claimDirtyKeyUsage(100)
    assert.equal(retried.entries.length, 1)
    assert.equal(retried.entries[0].requests, 5)
    assert.ok(Math.abs(retried.entries[0].cost - 3.0) < 1e-9)
    assert.equal(await billingA.ackDirtyKeyUsage(retried.redisClaims), 1)
  } finally {
    Date.now = origDateNow
    await client.close()
  }
})

test('vm_pools / vm_pool_members mutations drop cached account-pool access (key-scope vmpool:<id>)', async () => {
  await closeCacheRuntime()
  const rt = await initCacheRuntime({ redisConfig: null })
  try {
    for (const table of ['vm_pools', 'vm_pool_members']) {
      let loads = 0
      const key = `vmpool:p-${table}`
      const read = () => rt.entity.getPoolAccessSync(key, () => ({ id: key, version: ++loads }))
      assert.equal(read().version, 1)
      assert.equal(read().version, 1, 'second read is served from cache')
      notifyDbTablesMutated([table])
      await new Promise((resolve) => setImmediate(resolve))
      assert.equal(read().version, 2, `${table} change must reload pool access`)
    }
  } finally {
    await closeCacheRuntime()
  }
})

test('ApiKeyCache honors remote bypass_l2_keys / bypass_all_l2 and SET_IF_GEN_LUA blocks stale backfill', async () => {
  const sharedRedis = createMockRedis()
  const clientA = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  const clientB = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
  let dbVersion = 1
  const akB = new ApiKeyCache(clientB, { ttlMs: 30_000 })
  try {
    // 1. Seed Redis L2 with stale v1 via ApiKeyCache B
    const r1 = await akB.get('hash_byp_1', async () => ({ id: 'kb1', status: 'active', v: dbVersion }))
    assert.equal(r1.v, 1)
    dbVersion = 2

    // Simulate failed-DEL peer invalidation carrying bypass_l2_keys (L2 still has stale v1!)
    clientB._handleRemoteInvalidation(
      JSON.stringify({
        origin: clientA.instanceId,
        keys: ['apikey:auth:hash_byp_1'],
        prefixes: [],
        bypass_l2_keys: ['apikey:auth:hash_byp_1'],
      }),
    )
    const r2 = await akB.get('hash_byp_1', async () => ({ id: 'kb1', status: 'quota_exhausted', v: dbVersion }))
    assert.equal(r2.status, 'quota_exhausted')
    assert.equal(r2.v, 2, 'bypass_l2_keys must force DB loader instead of stale L2')

    // 2. bypass_all_l2 forces DB reload for any key
    clientB.l1.clear()
    await clientB.invalidate({ keys: ['apikey:auth:hash_byp_2'] })
    const akA = new ApiKeyCache(clientA, { ttlMs: 30_000 })
    await akA.get('hash_byp_2', async () => ({ id: 'kb2', status: 'active', v: 1 }))
    clientB._handleRemoteInvalidation(
      JSON.stringify({
        origin: clientA.instanceId,
        keys: [],
        prefixes: ['apikey:'],
        bypass_all_l2: true,
      }),
    )
    const r3 = await akB.get('hash_byp_2', async () => ({ id: 'kb2', status: 'disabled', v: 99 }))
    assert.equal(r3.v, 99)

    // 3. Concurrent exact-key or prefix invalidation rejects stale L2 backfill during slow DB load
    let releaseSlowLoader
    const slowLoadPromise = akB.get(
      'hash_race_gen',
      () =>
        new Promise((resolve) => {
          releaseSlowLoader = () => resolve({ id: 'kr1', status: 'active', stale: true })
        }),
    )
    await new Promise((r) => setImmediate(r))
    await akA.invalidateHash('hash_race_gen', 'revoked')
    releaseSlowLoader()
    await slowLoadPromise
    clientB.l1.clear()
    const freshAfterRace = await akB.get('hash_race_gen', async () => ({
      id: 'kr1',
      status: 'quota_exhausted',
      stale: false,
    }))
    assert.equal(freshAfterRace.stale, false, 'stale backfill after concurrent invalidation must never stick in L2')

    // 4. In-flight MultiTierCacheClient.get beaten by remote bypass_l2_keys/bypass_all_l2 must neither backfill L1 nor hit
    const raceKey = 'apikey:auth:hash_inflight_bypass'
    const raceVer = await clientA.readKeyVersion(raceKey, ['apikey:', 'apikey:auth:'])
    await clientA.set(
      raceKey,
      { v: 1, status: 'active' },
      { prefixes: ['apikey:', 'apikey:auth:'], expectedVersion: raceVer },
    )
    clientB.l1.clear()
    const origReadL2 = clientB._readL2WithPttl.bind(clientB)
    let releaseReadL2
    const readInflight = new Promise((resolve) => {
      releaseReadL2 = resolve
    })
    clientB._readL2WithPttl = async (rKey) => {
      const res = await origReadL2(rKey)
      await readInflight
      return res
    }
    const pendingGet = clientB.get(raceKey, { useL2: true, prefixes: ['apikey:', 'apikey:auth:'] })
    await new Promise((r) => setImmediate(r))
    clientB._handleRemoteInvalidation(
      JSON.stringify({
        origin: clientA.instanceId,
        keys: [raceKey],
        prefixes: [],
        bypass_l2_keys: [raceKey],
      }),
    )
    releaseReadL2()
    const inflightRes = await pendingGet
    assert.equal(inflightRes.hit, false, 'in-flight L2 read beaten by invalidation must miss')
    assert.equal(clientB.l1.get(raceKey).hit, false, 'in-flight L2 read beaten by invalidation must not poison L1')
    clientB._readL2WithPttl = origReadL2

    // While bypassed, ApiKeyCache must skip L1 positive/negative entries in both getSync() and get()
    akB.markL2Stale('hash_l1_byp')
    clientB.l1.set('apikey:auth:hash_l1_byp', { __v: akB._wrap({ id: 'old' }).__v, data: { id: 'old' } }, 30_000)
    // Put directly via _wrap into L1 to test valid-version L1 entry under active bypass
    clientB.l1.set('apikey:auth:hash_l1_byp', akB._wrap({ id: 'old_valid' }), 30_000)
    assert.equal(akB.getSync('hash_l1_byp').hit, false, 'getSync must fail closed when key L2 is bypassed')
    const bypassedGet = await akB.get('hash_l1_byp', async () => ({ id: 'fresh_db' }))
    assert.equal(bypassedGet.id, 'fresh_db', 'get must ignore L1 while bypass is active')

    // 5. Stale-epoch invalidate Lua returns -1 without deleting newer-epoch entry; invalidate() retries live epoch
    const epochKey = 'apikey:auth:hash_epoch_guard'
    await akA.get('hash_epoch_guard', async () => ({ id: 'ke1', status: 'active' }))
    const staleVer = await clientA.readKeyVersion(epochKey, ['apikey:', 'apikey:auth:'])
    // Advance prefix epoch via clientA prefix invalidation, then populate newer-epoch value
    await clientA.invalidate({ prefixes: ['apikey:'], broadcast: false })
    clientB.l1.clear()
    await akB.get('hash_epoch_guard', async () => ({ id: 'ke1', status: 'updated_v2' }))
    const curVer = await clientB.readKeyVersion(epochKey, ['apikey:', 'apikey:auth:'])
    const staleEvalRes = await sharedRedis.eval(
      await (async () => {
        // Call with stale expected epoch -> Lua must return -1 and preserve curVer.rKey
        return `
local numDel = tonumber(ARGV[2]) or 0
for i = 1, (#KEYS - 1 - numDel) do
  local cur = redis.call('GET', KEYS[1 + numDel + i]) or '0'
  if cur ~= ARGV[2 + i] then
    return -1
  end
end
local g = redis.call('INCR', KEYS[1])
redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[1]))
for i = 2, 1 + numDel do
  if KEYS[i] ~= '' then
    redis.call('DEL', KEYS[i])
  end
end
return g
`
      })(),
      1 + 1 + staleVer.versionKeys.slice(1).length,
      staleVer.versionKeys[0],
      curVer.rKey,
      ...staleVer.versionKeys.slice(1),
      '3600000',
      '1',
      ...staleVer.expectedVersions.slice(1),
    )
    assert.equal(staleEvalRes, -1, 'stale-epoch invalidate Lua must abort with -1')
    assert.ok(await sharedRedis.get(curVer.rKey), 'current-epoch Redis entry must survive stale-epoch invalidate')

    // 6. putSync must populate L1 only and never issue unguarded L2 Redis SET
    const rSetBefore = sharedRedis.set
    let unguardedL2Writes = 0
    sharedRedis.set = async (...args) => {
      if (String(args[0]).includes('hash_putsync_l1_only')) unguardedL2Writes += 1
      return rSetBefore.apply(sharedRedis, args)
    }
    akA.putSync('hash_putsync_l1_only', { id: 'kps1', status: 'active' })
    await new Promise((r) => setImmediate(r))
    sharedRedis.set = rSetBefore
    assert.equal(akA.getSync('hash_putsync_l1_only').hit, true)
    assert.equal(unguardedL2Writes, 0, 'putSync must not perform unguarded fire-and-forget L2 writes')

    // 7. Delayed readKeyVersion MGET must never roll back a newer local _epochs entry
    const clientC = attachMockRedis(new MultiTierCacheClient({ redisConfig: null }), sharedRedis)
    const akC = new ApiKeyCache(clientC, { ttlMs: 30_000 })
    try {
      const epKey = clientC._epochRedisKey('apikey:')
      await sharedRedis.set(epKey, '1')
      const origMget = clientC.redis.mget.bind(clientC.redis)
      let releaseDelayedMget
      const delayedGate = new Promise((r) => {
        releaseDelayedMget = r
      })
      clientC.redis.mget = async (...keys) => {
        const res = await origMget(...keys)
        await delayedGate
        return res
      }
      const delayedVerP = clientC.readKeyVersion('apikey:auth:delayed_mono', ['apikey:', 'apikey:auth:'])
      await new Promise((r) => setImmediate(r))
      clientC._handleRemoteInvalidation(
        JSON.stringify({
          origin: clientA.instanceId,
          keys: [],
          prefixes: ['apikey:'],
          epochs: { 'apikey:': 3 },
        }),
      )
      const peerSyncedAt7 = clientC._epochs.get('apikey:')?.syncedAt
      assert.ok(peerSyncedAt7 > 0, 'peer invalidation must set syncedAt')
      await sharedRedis.set(epKey, '3')
      releaseDelayedMget()
      const delayedVer = await delayedVerP
      clientC.redis.mget = origMget
      assert.ok(delayedVer)
      assert.equal(
        clientC._epochs.get('apikey:')?.epoch,
        3,
        'delayed MGET reply must not overwrite newer local epoch 3 with stale epoch 1',
      )
      assert.equal(
        clientC._epochs.get('apikey:')?.syncedAt,
        peerSyncedAt7,
        'delayed MGET reply must leave peer-installed syncedAt unchanged',
      )
      const resolvedAfter = await clientC.resolveRedisKey('apikey:auth:delayed_mono', ['apikey:', 'apikey:auth:'])
      assert.notEqual(resolvedAfter, delayedVer.rKey, 'lookup must resolve epoch 3, not stale epoch 1')

      // 8. Guarded set() must not expose unverified L1 while SET_IF_GEN_LUA is in flight
      const pendKey = 'apikey:auth:guarded_pending_l1'
      const pendVer = await clientC.readKeyVersion(pendKey, ['apikey:', 'apikey:auth:'])
      const origEvalPend = clientC.redis.eval.bind(clientC.redis)
      let releasePendingSet
      let forceRejectSet = false
      clientC.redis.eval = async (script, numKeys, ...rest) => {
        if (script.includes("redis.call('SET', KEYS[1]")) {
          await new Promise((r) => {
            releasePendingSet = r
          })
          if (forceRejectSet) return 0
        }
        return origEvalPend(script, numKeys, ...rest)
      }
      const rejectP = clientC.set(
        pendKey,
        { v: 'stale_pend' },
        {
          prefixes: ['apikey:', 'apikey:auth:'],
          expectedVersion: pendVer,
        },
      )
      await new Promise((r) => setImmediate(r))
      assert.equal(clientC.l1.get(pendKey).hit, false, 'L1 must remain empty while guarded SET is pending')
      forceRejectSet = true
      releasePendingSet()
      assert.equal(await rejectP, false)
      assert.equal(clientC.l1.get(pendKey).hit, false, 'L1 must remain empty after guarded SET rejection')

      forceRejectSet = false
      const invRaceVer = await clientC.readKeyVersion(pendKey, ['apikey:', 'apikey:auth:'])
      const invRaceP = clientC.set(
        pendKey,
        { v: 'race_inv_pend' },
        {
          prefixes: ['apikey:', 'apikey:auth:'],
          expectedVersion: invRaceVer,
        },
      )
      await new Promise((r) => setImmediate(r))
      await clientA.invalidate({ keys: [pendKey], extraPrefixes: ['apikey:', 'apikey:auth:'], broadcast: false })
      clientC._handleRemoteInvalidation(JSON.stringify({ origin: clientA.instanceId, keys: [pendKey], prefixes: [] }))
      releasePendingSet()
      assert.equal(await invRaceP, false, 'pre-eval invalidation during SET_IF_GEN_LUA must fail guarded set')
      assert.equal(clientC.l1.get(pendKey).hit, false, 'L1 must remain empty on concurrent invalidation')
      assert.equal(
        await sharedRedis.get(invRaceVer.rKey),
        null,
        'L2 entry must remain absent after SET_IF_GEN_LUA rejection',
      )

      // When SET_IF_GEN_LUA commits stale data alongside bypass_l2_keys, pending invalidation flushes on recovery read
      clientC.redis.eval = async (script, numKeys, ...rest) => {
        const res = await origEvalPend(script, numKeys, ...rest)
        if (script.includes("redis.call('SET', KEYS[1]")) {
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_l2_keys: [pendKey] }),
          )
        }
        return res
      }
      const bypassRaceVer = await clientC.readKeyVersion(pendKey, ['apikey:', 'apikey:auth:'])
      const bypassRaceOk = await clientC.set(
        pendKey,
        { v: 'bypass_race_pend' },
        {
          prefixes: ['apikey:', 'apikey:auth:'],
          expectedVersion: bypassRaceVer,
        },
      )
      clientC.redis.eval = origEvalPend
      assert.equal(bypassRaceOk, false, 'guarded set with concurrent bypass_l2_keys must return false')
      assert.equal(clientC.l1.get(pendKey).hit, false, 'L1 must remain empty on bypass race')
      assert.equal(clientC._pendingKeyInvalidations.has(pendKey), true, 'pending key invalidation must be recorded')
      clientC._l2SkipKeysUntil.delete(pendKey)
      assert.equal(
        (await clientC.get(pendKey, { prefixes: ['apikey:', 'apikey:auth:'] })).hit,
        false,
        'recovery get must flush pending key invalidation and miss stale Redis entry',
      )
      assert.equal(await sharedRedis.get(bypassRaceVer.rKey), null, 'recovery flush must remove stale L2 entry')
      assert.equal(clientC._pendingKeyInvalidations.has(pendKey), false)

      clientC.redis.eval = origEvalPend
      const okSetRes = await clientC.set(
        pendKey,
        { v: 'confirmed' },
        {
          prefixes: ['apikey:', 'apikey:auth:'],
          expectedVersion: await clientC.readKeyVersion(pendKey, ['apikey:', 'apikey:auth:']),
        },
      )
      assert.equal(okSetRes, true)
      assert.equal(clientC.l1.get(pendKey).hit, true, 'L1 is populated only after guarded SET confirmation')

      // 9. Drive clientC.invalidate() directly through -1 retry success AND 3-attempt exhaustion
      const retryKey = 'apikey:auth:inv_retry_ok'
      await akC.get('inv_retry_ok', async () => ({ id: 'kr_ok', status: 'active' }))
      let retryEvalCalls = 0
      const origEvalRetry = clientC.redis.eval.bind(clientC.redis)
      clientC.redis.eval = async (script, numKeys, ...rest) => {
        if (script.includes("redis.call('INCR', KEYS[1])") && script.includes("redis.call('DEL', KEYS[i])")) {
          retryEvalCalls += 1
          if (retryEvalCalls === 1) {
            await sharedRedis.incr(epKey)
            clientC.l1.clear()
            // Populate under the new bumped epoch before Lua checks expected_epochs -> triggers real -1
            const newVer = await clientC.readKeyVersion(retryKey, ['apikey:', 'apikey:auth:'])
            await origEvalRetry(
              `for i = 2, #KEYS do local cur = redis.call('GET', KEYS[i]) or '0'; if cur ~= ARGV[i + 1] then return 0 end end; redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2])); return 1`,
              1 + newVer.versionKeys.length,
              newVer.rKey,
              ...newVer.versionKeys,
              JSON.stringify({ __v: 1, data: { id: 'kr_ok', status: 'stale_new_epoch' } }),
              '30000',
              ...newVer.expectedVersions,
            )
          }
        }
        return origEvalRetry(script, numKeys, ...rest)
      }
      const resRetryOk = await clientC.invalidate({ keys: [retryKey], extraPrefixes: ['apikey:', 'apikey:auth:'] })
      clientC.redis.eval = origEvalRetry
      assert.equal(retryEvalCalls, 2, 'invalidate() must retry after -1 epoch mismatch and succeed on attempt 2')
      assert.equal(resRetryOk.l2Ok, true)
      assert.equal((await clientC.get(retryKey, { prefixes: ['apikey:', 'apikey:auth:'] })).hit, false)

      const exhaustKey = 'apikey:auth:inv_retry_exhaust'
      const emittedEvents = []
      clientC.onInvalidate((ev) => emittedEvents.push(ev))
      let exhaustEvalCalls = 0
      clientC.redis.eval = async (script, numKeys, ...rest) => {
        if (script.includes("redis.call('INCR', KEYS[1])") && script.includes("redis.call('DEL', KEYS[i])")) {
          exhaustEvalCalls += 1
          await sharedRedis.incr(epKey)
        }
        return origEvalRetry(script, numKeys, ...rest)
      }
      const resExhaust = await clientC.invalidate({ keys: [exhaustKey], extraPrefixes: ['apikey:', 'apikey:auth:'] })
      clientC.redis.eval = origEvalRetry
      assert.equal(exhaustEvalCalls, 3, 'invalidate() must stop after 3 -1 mismatches')
      assert.equal(resExhaust.l2Ok, false)
      assert.equal(akC.isL2Bypassed('inv_retry_exhaust'), true)
      assert.equal(
        emittedEvents.some((ev) => Array.isArray(ev.bypass_l2_keys) && ev.bypass_l2_keys.includes(exhaustKey)),
        true,
      )

      // 10. Delayed readKeyVersion MGET across epochless remote invalidation preserves syncedAt === 0
      await clientC.readKeyVersion('apikey:auth:epochless_seed', ['apikey:', 'apikey:auth:'])
      assert.ok((clientC._epochs.get('apikey:')?.syncedAt || 0) > 0)
      const origMget10 = clientC.redis.mget.bind(clientC.redis)
      let releaseMget10
      const gate10 = new Promise((r) => {
        releaseMget10 = r
      })
      clientC.redis.mget = async (...keys) => {
        const res = await origMget10(...keys)
        await gate10
        return res
      }
      const ver10P = clientC.readKeyVersion('apikey:auth:epochless_delay', ['apikey:', 'apikey:auth:'])
      await new Promise((r) => setImmediate(r))
      clientC._handleRemoteInvalidation(JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['apikey:'] }))
      releaseMget10()
      await ver10P
      clientC.redis.mget = origMget10
      assert.equal(
        clientC._epochs.get('apikey:')?.syncedAt,
        0,
        'delayed MGET across epochless remote invalidation must keep syncedAt === 0',
      )

      // 11a. Non-pending speculative bump reconciles to live Redis epoch after recovery
      await sharedRedis.set(epKey, '7')
      clientC._epochs.set('apikey:', {
        epoch: 7,
        confirmedEpoch: 7,
        speculativeEpoch: null,
        pendingRedisBump: false,
        syncedAt: Date.now(),
      })
      const specKey = 'apikey:auth:spec_recover_k'
      const specVer = await clientC.readKeyVersion(specKey, ['apikey:', 'apikey:auth:'])
      await clientC.set(specKey, { v: 7 }, { prefixes: ['apikey:', 'apikey:auth:'], expectedVersion: specVer })
      clientC.redisReady = false
      clientC.l1.clear()
      clientC._epochs.set('apikey:', {
        epoch: 8,
        confirmedEpoch: 7,
        speculativeEpoch: 8,
        pendingRedisBump: false,
        syncedAt: 0,
      })
      clientC.redisReady = true
      clientC._invalidateAllLocalAfterReconnect('redis_reconnect')
      const recSpec = await clientC.get(specKey, { prefixes: ['apikey:', 'apikey:auth:'] })
      assert.equal(clientC._epochs.get('apikey:')?.confirmedEpoch, 7)
      assert.equal(clientC._epochs.get('apikey:')?.epoch, 7)
      assert.equal(clientC._epochs.get('apikey:')?.speculativeEpoch, null)
      assert.equal(recSpec.hit, true)
      assert.equal(recSpec.value.v, 7)

      // 11b. Failed offline prefix invalidation (both dash: and apikey:) keeps L2 stale/pending and flushes INCR on reconnect
      const dashEpKey = clientC._epochRedisKey('dash:')
      await sharedRedis.set(dashEpKey, '7')
      clientC._epochs.set('dash:', {
        epoch: 7,
        confirmedEpoch: 7,
        speculativeEpoch: null,
        pendingRedisBump: false,
        syncedAt: Date.now(),
      })
      await clientC.set('dash:panel:1', { v: 'old_dash' }, { prefixes: ['dash:'] })
      clientC.l1.clear()
      assert.equal((await clientC.get('dash:panel:1', { prefixes: ['dash:'] })).value.v, 'old_dash')

      await akC.get('off_inv_k', async () => ({ id: 'old_auth', status: 'active' }))
      clientC.redisReady = false
      clientC.l1.clear()
      const dashInvRes = await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
      assert.equal(dashInvRes.l2Ok, false, 'offline prefix invalidation must report l2Ok: false when Redis configured')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, true)
      assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 7)
      assert.equal(clientC._epochs.get('dash:')?.speculativeEpoch, 8)

      const authInvRes = await clientC.invalidate({ prefixes: ['apikey:'], broadcast: false })
      assert.equal(authInvRes.l2Ok, false)
      assert.equal(akC.isL2Bypassed('off_inv_k'), true)
      assert.equal(clientC._epochs.get('apikey:')?.pendingRedisBump, true)

      clientC.redisReady = true
      clientC._invalidateAllLocalAfterReconnect('redis_reconnect')
      const dashAfterRec = await clientC.get('dash:panel:1', { prefixes: ['dash:'] })
      assert.equal(dashAfterRec.hit, false, 'old dashboard L2 entry must not be revived after reconnect')
      assert.equal(await sharedRedis.get(dashEpKey), '8')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)
      assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 8)

      let offLoaderCalls = 0
      const freshAuthAfterRec = await akC.get('off_inv_k', async () => {
        offLoaderCalls += 1
        return { id: 'old_auth', status: 'fresh_auth' }
      })
      assert.equal(offLoaderCalls, 1, 'offline-invalidated auth key must reload from DB instead of serving old L2')
      assert.equal(freshAuthAfterRec.status, 'fresh_auth')
      assert.equal(await sharedRedis.get(epKey), '8')
      assert.equal(clientC._epochs.get('apikey:')?.pendingRedisBump, false)

      // 11c. Delayed peer epoch notification must never roll back a confirmed epoch while speculative bump is active
      await sharedRedis.set(epKey, '6')
      const ep6Key = 'apikey:auth:late_peer_ep6'
      const ep6Ver = await clientA.readKeyVersion(ep6Key, ['apikey:', 'apikey:auth:'])
      await clientA.set(ep6Key, { v: 6 }, { prefixes: ['apikey:', 'apikey:auth:'], expectedVersion: ep6Ver })
      await sharedRedis.set(epKey, '7')
      clientC._epochs.set('apikey:', {
        epoch: 7,
        confirmedEpoch: 7,
        speculativeEpoch: null,
        pendingRedisBump: false,
        syncedAt: Date.now(),
      })
      clientC.redisReady = false
      await clientC.invalidate({ prefixes: ['apikey:'], broadcast: false })
      assert.equal(clientC._epochs.get('apikey:')?.confirmedEpoch, 7)
      assert.equal(clientC._epochs.get('apikey:')?.speculativeEpoch, 8)
      clientC.redisReady = true
      clientC._invalidateAllLocalAfterReconnect('redis_reconnect')
      clientC._handleRemoteInvalidation(
        JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['apikey:'], epochs: { 'apikey:': 6 } }),
      )
      assert.equal(clientC._epochs.get('apikey:')?.confirmedEpoch, 7, 'delayed epoch 6 must not roll back confirmed 7')
      const latePeerRead = await clientC.get(ep6Key, { prefixes: ['apikey:', 'apikey:auth:'] })
      assert.equal(latePeerRead.hit, false, 'post-recovery lookup must flush pending bump to 8 and never read epoch 6')

      // 12. Half-open Redis recovery during loader(), empty guard arrays, no-eval guarded set, and online null verBefore
      let luaSetCalls = 0
      const origEval12 = clientC.redis.eval.bind(clientC.redis)
      clientC.redis.eval = async (script, numKeys, ...rest) => {
        if (script.includes("redis.call('SET', KEYS[1]")) luaSetCalls += 1
        return origEval12(script, numKeys, ...rest)
      }
      clientC.redisReady = false
      const halfOpenRes = await akC.get('half_open_key', async () => {
        clientC.redisReady = true
        return { id: 'kho1', status: 'active' }
      })
      assert.equal(halfOpenRes.id, 'kho1')
      assert.equal(luaSetCalls, 0, 'half-open transition during loader must not run unguarded SET_IF_GEN_LUA')
      assert.equal(clientC.l1.get('apikey:auth:half_open_key').hit, false)
      assert.equal(akC.isL2Bypassed('half_open_key'), true)
      clientC.redis.eval = origEval12

      // Empty versionKeys / expectedVersions rejected when Redis is active
      const emptyGuardOk = await clientC.set(
        'apikey:auth:empty_guard_k',
        { v: 1 },
        {
          expectedVersion: {
            rKey: `${clientC.prefix}apikey:auth:empty_guard_k`,
            versionKeys: [],
            expectedVersions: [],
          },
        },
      )
      assert.equal(emptyGuardOk, false)
      assert.equal(clientC.l1.get('apikey:auth:empty_guard_k').hit, false)
      assert.equal(await sharedRedis.get(`${clientC.prefix}apikey:auth:empty_guard_k`), null)

      // Guarded set with missing redis.eval rejected cleanly instead of plain SET fallback
      const savedEval12 = clientC.redis.eval
      clientC.redis.eval = undefined
      const noEvalOk = await clientC.set(
        'apikey:auth:no_eval_guard_k',
        { v: 1 },
        { expectedGen: '0', expectedInvalidationEpoch: clientC._invalidationEpoch },
      )
      clientC.redis.eval = savedEval12
      assert.equal(noEvalOk, false)
      assert.equal(clientC.l1.get('apikey:auth:no_eval_guard_k').hit, false)

      // Online readKeyVersion returning null marks L2 stale and does not populate L1
      const origReadVer12 = clientC.readKeyVersion.bind(clientC)
      clientC.readKeyVersion = async () => null
      const nullVerRes = await akC.get('null_ver_online', async () => ({ id: 'knv1', status: 'active' }))
      clientC.readKeyVersion = origReadVer12
      assert.equal(nullVerRes.id, 'knv1')
      assert.equal(clientC.l1.get('apikey:auth:null_ver_online').hit, false)
      assert.equal(akC.isL2Bypassed('null_ver_online'), true)

      // 11d. Isolated exact-only bypass_l2_keys (no prefix bump) AND peer non-apikey prefix bypass_all_l2
      const dashExactKey = 'dash:r16_exact_only'
      const dashPeerKey = 'dash:r15_peer_widget'
      clientA._epochs.delete('dash:')
      clientC._epochs.delete('dash:')
      await sharedRedis.del(clientA._epochRedisKey('dash:'))
      const dashExactVer = await clientA.readKeyVersion(dashExactKey, ['dash:'])
      await clientA.set(dashExactKey, { v: 'stale_exact_only' }, { prefixes: ['dash:'], expectedVersion: dashExactVer })
      const exactPreHit = await clientC.get(dashExactKey, { prefixes: ['dash:'] })
      assert.equal(exactPreHit.hit, true)
      assert.equal(exactPreHit.tier, 'l2')
      clientC.l1.delete(dashExactKey)

      clientC._handleRemoteInvalidation(
        JSON.stringify({
          origin: clientA.instanceId,
          keys: [dashExactKey],
          prefixes: [],
          bypass_l2_keys: [dashExactKey],
          bypass_all_l2: false,
        }),
      )
      assert.ok(!clientC._epochs.get('dash:')?.pendingRedisBump, 'exact-only bypass must not set dash: pending')
      const exactWhileSkipped = await clientC.get(dashExactKey, { prefixes: ['dash:'] })
      assert.equal(exactWhileSkipped.hit, false, 'exact bypass_l2_keys without prefix bump must skip L2')
      clientC.setL1(dashExactKey, { v: 'repopulated_l1' }, 30_000)
      assert.equal(clientC.getL1(dashExactKey).hit, false, 'getL1 must honor exact skip marker')
      assert.equal(
        (await clientC.get(dashExactKey, { prefixes: ['dash:'] })).hit,
        false,
        'get must suppress repopulated L1 while exact skip marker is active',
      )
      const freshExactVer = await clientC.readKeyVersion(dashExactKey, ['dash:'])
      const exactRewritten = await clientC.set(
        dashExactKey,
        { v: 'fresh_exact' },
        { prefixes: ['dash:'], expectedVersion: freshExactVer },
      )
      assert.equal(exactRewritten, true)
      const exactAfterRewrite = await clientC.get(dashExactKey, { prefixes: ['dash:'] })
      assert.deepEqual(exactAfterRewrite.value, { v: 'fresh_exact' })

      const dashPeerVer = await clientA.readKeyVersion(dashPeerKey, ['dash:'])
      await clientA.set(dashPeerKey, { v: 'stale_dash' }, { prefixes: ['dash:'], expectedVersion: dashPeerVer })
      clientC.l1.set(dashPeerKey, { v: 'stale_dash' }, 30_000)
      clientC._handleRemoteInvalidation(
        JSON.stringify({
          origin: clientA.instanceId,
          keys: [],
          prefixes: ['dash:'],
          bypass_all_l2: true,
        }),
      )
      assert.equal(clientC.l1.get(dashPeerKey).hit, false)
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, true)
      const dashPeerRead = await clientC.get(dashPeerKey, { prefixes: ['dash:'] })
      assert.equal(dashPeerRead.hit, false, 'peer bypass_all_l2 must flush dash: epoch INCR before L2 read')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)

      // 11e. Second offline invalidation during paused INCR #1 preserves pendingRedisBump and flushes INCR #2
      await sharedRedis.set(clientC._epochRedisKey('dash:'), '9')
      await sharedRedis.set(clientC._epochRedisKey('apikey:'), '9')
      clientC._epochs.set('dash:', {
        epoch: 9,
        confirmedEpoch: 9,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: Date.now(),
      })
      clientC._epochs.set('apikey:', {
        epoch: 9,
        confirmedEpoch: 9,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: Date.now(),
      })

      clientC.redisReady = false
      await clientC.invalidate({ prefixes: ['dash:', 'apikey:'], broadcast: false })
      clientC.redisReady = true

      const origPipeline11e = clientC.redis.pipeline.bind(clientC.redis)
      let interceptOnce = true
      clientC.redis.pipeline = () => {
        const realPipe = origPipeline11e()
        if (!interceptOnce) return realPipe
        interceptOnce = false
        const origExec = realPipe.exec.bind(realPipe)
        realPipe.exec = async () => {
          const res = await origExec()
          clientC.redisReady = false
          await clientC.invalidate({ prefixes: ['dash:', 'apikey:'], broadcast: false })
          return res
        }
        return realPipe
      }
      let flushedAll
      try {
        flushedAll = await clientC._flushPendingPrefixBumps(['dash:', 'apikey:'])
      } finally {
        clientC.redis.pipeline = origPipeline11e
      }
      assert.equal(flushedAll, false, 'stale seq on INCR #1 completion must not report all bumps cleared')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, true)
      assert.equal(clientC._epochs.get('apikey:')?.pendingRedisBump, true)
      assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 10)
      assert.ok((clientC._epochs.get('dash:')?.speculativeEpoch || 0) >= 11)

      clientC.redisReady = true
      const staleDashAt10 = 'dash:race_r15_item'
      const verAt10 = await clientA.readKeyVersion(staleDashAt10, ['dash:'])
      await clientA.set(staleDashAt10, { v: 'stale_at_10' }, { prefixes: ['dash:'], expectedVersion: verAt10 })
      const raceRead = await clientC.get(staleDashAt10, { prefixes: ['dash:'] })
      assert.equal(raceRead.hit, false, 'next get must flush INCR #2 to epoch 11 and miss epoch-10 entry')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)
      assert.equal(await sharedRedis.get(clientC._epochRedisKey('dash:')), '11')
      const raceApikeyRead = await clientC.get('apikey:auth:race_r15_item', { prefixes: ['apikey:', 'apikey:auth:'] })
      assert.equal(raceApikeyRead.hit, false, 'apikey: get must flush its INCR #2 to epoch 11 as well')
      assert.equal(clientC._epochs.get('apikey:')?.pendingRedisBump, false)
      assert.equal(await sharedRedis.get(clientC._epochRedisKey('apikey:')), '11')

      // 11f. Exact-skip during in-flight get, partial payload.epochs sync reset, and reverse INCR completion order
      const inflightSkipKey = 'dash:r16_inflight_skip'
      const infSkipVer = await clientA.readKeyVersion(inflightSkipKey, ['dash:'])
      await clientA.set(inflightSkipKey, { v: 'stale_inf' }, { prefixes: ['dash:'], expectedVersion: infSkipVer })
      const preInfHit = await clientC.get(inflightSkipKey, { prefixes: ['dash:'] })
      assert.equal(preInfHit.hit, true)
      clientC.l1.delete(inflightSkipKey)

      const origFlush11f = clientC._flushPendingPrefixBumps.bind(clientC)
      let deliveredOnce = false
      clientC._flushPendingPrefixBumps = async (prefixesArg) => {
        const res = await origFlush11f(prefixesArg)
        if (!deliveredOnce) {
          deliveredOnce = true
          clientC._handleRemoteInvalidation(
            JSON.stringify({
              origin: clientA.instanceId,
              keys: [inflightSkipKey],
              prefixes: [],
              bypass_l2_keys: [inflightSkipKey],
              bypass_all_l2: false,
            }),
          )
        }
        return res
      }
      let infGetRes
      try {
        infGetRes = await clientC.get(inflightSkipKey, { prefixes: ['dash:'] })
      } finally {
        clientC._flushPendingPrefixBumps = origFlush11f
      }
      assert.equal(infGetRes.hit, false, 'in-flight exact bypass arriving during flush must miss')
      assert.equal(clientC.l1.get(inflightSkipKey).hit, false)

      // Partial payload.epochs must reset syncedAt for listed prefixes omitted from payload.epochs
      const partialKey = 'dash:r16_partial'
      await sharedRedis.set(clientC._epochRedisKey('entity:'), '1')
      await sharedRedis.set(clientC._epochRedisKey('dash:'), '1')
      const now11f = Date.now()
      clientC._epochs.set('entity:', {
        epoch: 1,
        confirmedEpoch: 1,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: now11f,
      })
      clientC._epochs.set('dash:', {
        epoch: 1,
        confirmedEpoch: 1,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: now11f,
      })
      clientA._epochs.set('dash:', {
        epoch: 1,
        confirmedEpoch: 1,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: now11f,
      })
      const partialVer = await clientA.readKeyVersion(partialKey, ['dash:'])
      await clientA.set(partialKey, { v: 'stale_partial' }, { prefixes: ['dash:'], expectedVersion: partialVer })
      const partialPre = await clientC.get(partialKey, { prefixes: ['dash:'] })
      assert.equal(partialPre.hit, true)
      clientC.l1.delete(partialKey)

      await sharedRedis.set(clientC._epochRedisKey('dash:'), '2')
      const prevSubReady = clientC.redisSubReady
      clientC.redisSubReady = true
      try {
        clientC._handleRemoteInvalidation(
          JSON.stringify({
            origin: clientA.instanceId,
            keys: [],
            prefixes: ['entity:', 'dash:'],
            epochs: { 'entity:': 2 },
          }),
        )
        assert.equal(clientC._epochs.get('entity:')?.confirmedEpoch, 2)
        assert.ok((clientC._epochs.get('entity:')?.syncedAt || 0) > 0)
        assert.equal(clientC._epochs.get('dash:')?.syncedAt, 0)
        const partialAfter = await clientC.get(partialKey, { prefixes: ['dash:'] })
        assert.equal(partialAfter.hit, false, 'omitted dash: prefix must resync epoch 2 and miss stale L2')
      } finally {
        clientC.redisSubReady = prevSubReady
      }

      // Late completion of older seq 1 after seq 2 already completed must not re-arm pendingRedisBump or evict L1
      await sharedRedis.set(clientC._epochRedisKey('dash:'), '19')
      clientC._epochs.set('dash:', {
        epoch: 19,
        confirmedEpoch: 19,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: Date.now(),
      })
      clientC.redisReady = false
      await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
      clientC.redisReady = true

      const origPipeRev = clientC.redis.pipeline.bind(clientC.redis)
      let revIntercepted = false
      clientC.redis.pipeline = () => {
        const realPipe = origPipeRev()
        if (revIntercepted) return realPipe
        revIntercepted = true
        const origExec = realPipe.exec.bind(realPipe)
        realPipe.exec = async () => {
          const res = await origExec()
          await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
          clientC.l1.set('dash:r16_rev', { v: 'fresh_rev' }, 30_000)
          return res
        }
        return realPipe
      }
      let revFlushed
      try {
        revFlushed = await clientC._flushPendingPrefixBumps(['dash:'])
      } finally {
        clientC.redis.pipeline = origPipeRev
      }
      assert.equal(revFlushed, true, 'late seq 1 completion after completed seq 2 must return true')
      assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)
      assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 21)
      assert.equal(clientC._epochs.get('dash:')?.speculativeEpoch, null)
      assert.deepEqual(clientC.l1.get('dash:r16_rev').value, { v: 'fresh_rev' })

      // Combined: late non-advancing seq 1 completion after partial-epoch syncedAt=0 must preserve syncedAt=0
      await sharedRedis.set(clientC._epochRedisKey('entity:'), '1')
      await sharedRedis.set(clientC._epochRedisKey('dash:'), '24')
      clientC._epochs.set('dash:', {
        epoch: 24,
        confirmedEpoch: 24,
        speculativeEpoch: null,
        pendingRedisBump: false,
        pendingBumpSeq: 0,
        syncedAt: Date.now(),
      })
      clientC.redisReady = false
      await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
      clientC.redisReady = true

      const comboSubPrev = clientC.redisSubReady
      const origPipeCombo = clientC.redis.pipeline.bind(clientC.redis)
      let comboIntercepted = false
      const comboKey = 'dash:r17_combo'
      clientC.redisSubReady = true
      try {
        clientC.redis.pipeline = () => {
          const realPipe = origPipeCombo()
          if (comboIntercepted) return realPipe
          comboIntercepted = true
          const origExec = realPipe.exec.bind(realPipe)
          realPipe.exec = async () => {
            const res = await origExec()
            await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
            const verAt26 = await clientA.readKeyVersion(comboKey, ['dash:'])
            await clientA.set(comboKey, { v: 'stale_at_26' }, { prefixes: ['dash:'], expectedVersion: verAt26 })
            await sharedRedis.set(clientC._epochRedisKey('dash:'), '27')
            clientC._handleRemoteInvalidation(
              JSON.stringify({
                origin: clientA.instanceId,
                keys: [],
                prefixes: ['entity:', 'dash:'],
                epochs: { 'entity:': 9 },
              }),
            )
            return res
          }
          return realPipe
        }
        const comboFlushed = await clientC._flushPendingPrefixBumps(['dash:'])
        assert.equal(comboFlushed, true)
        assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)
        assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 26)
        assert.equal(clientC._epochs.get('dash:')?.syncedAt, 0, 'late seq 1 must preserve syncedAt=0')
        const comboGet = await clientC.get(comboKey, { prefixes: ['dash:'] })
        assert.equal(comboGet.hit, false, 'combo get must resync epoch 27 via MGET and miss epoch-26 entry')
      } finally {
        clientC.redis.pipeline = origPipeCombo
        clientC.redisSubReady = comboSubPrev
      }

      // 11g. Failed epoch refresh MGET fails closed to L2 miss and does not backfill L1
      const mgetFailKey = 'dash:r17_mget_fail'
      const mgetFailVer = await clientA.readKeyVersion(mgetFailKey, ['dash:'])
      await clientA.set(mgetFailKey, { v: 'stale_mget_fail' }, { prefixes: ['dash:'], expectedVersion: mgetFailVer })
      const mgetPre = await clientC.get(mgetFailKey, { prefixes: ['dash:'] })
      assert.equal(mgetPre.hit, true)
      clientC.l1.delete(mgetFailKey)

      const dashEntry11g = clientC._epochs.get('dash:')
      if (dashEntry11g) dashEntry11g.syncedAt = 0
      const origMget11g = clientC.redis.mget.bind(clientC.redis)
      clientC.redis.mget = async () => {
        throw new Error('simulated MGET failure')
      }
      let mgetFailRes
      try {
        mgetFailRes = await clientC.get(mgetFailKey, { prefixes: ['dash:'] })
      } finally {
        clientC.redis.mget = origMget11g
      }
      assert.equal(mgetFailRes.hit, false, 'failed epoch refresh MGET must return miss instead of reading old epoch')
      assert.equal(mgetFailRes.tier, null)
      assert.equal(clientC.l1.get(mgetFailKey).hit, false)

      // 11f-same-seq: Concurrent flushes sharing same pendingBumpSeq: late Flush B after Flush A + partial invalidation preserves syncedAt=0
      const ssSubPrev = clientC.redisSubReady
      const origPipeSS = clientC.redis.pipeline.bind(clientC.redis)
      let ssIntercepted = false
      const ssKey = 'dash:r18_same_seq'
      clientC.redisSubReady = true
      try {
        await sharedRedis.set(clientC._epochRedisKey('entity:'), '1')
        await sharedRedis.set(clientC._epochRedisKey('dash:'), '30')
        clientC._epochs.set('dash:', {
          epoch: 30,
          confirmedEpoch: 30,
          speculativeEpoch: null,
          pendingRedisBump: false,
          pendingBumpSeq: 0,
          syncedAt: Date.now(),
        })
        clientC.redisReady = false
        await clientC.invalidate({ prefixes: ['dash:'], broadcast: false })
        clientC.redisReady = true

        clientC.redis.pipeline = () => {
          const realPipe = origPipeSS()
          if (ssIntercepted) return realPipe
          ssIntercepted = true
          const origExec = realPipe.exec.bind(realPipe)
          realPipe.exec = async () => {
            const res = await origExec()
            clientC.redis.pipeline = origPipeSS
            assert.equal(await clientC._flushPendingPrefixBumps(['dash:']), true)
            const verAt32 = await clientA.readKeyVersion(ssKey, ['dash:'])
            await clientA.set(ssKey, { v: 'stale_at_32' }, { prefixes: ['dash:'], expectedVersion: verAt32 })
            await sharedRedis.set(clientC._epochRedisKey('dash:'), '33')
            clientC._handleRemoteInvalidation(
              JSON.stringify({
                origin: clientA.instanceId,
                keys: [],
                prefixes: ['entity:', 'dash:'],
                epochs: { 'entity:': 12 },
              }),
            )
            return res
          }
          return realPipe
        }
        const ssFlushed = await clientC._flushPendingPrefixBumps(['dash:'])
        assert.equal(ssFlushed, true)
        assert.equal(clientC._epochs.get('dash:')?.pendingRedisBump, false)
        assert.equal(clientC._epochs.get('dash:')?.confirmedEpoch, 32)
        assert.equal(clientC._epochs.get('dash:')?.syncedAt, 0, 'late same-seq Flush B must preserve syncedAt=0')
        const ssGet = await clientC.get(ssKey, { prefixes: ['dash:'] })
        assert.equal(ssGet.hit, false, 'same-seq peer get must resync epoch 33 via MGET and miss epoch-32 entry')
      } finally {
        clientC.redis.pipeline = origPipeSS
        clientC.redisSubReady = ssSubPrev
      }

      // Coverage: failed epoch MGET fails closed on set, mget, evalLuaVersioned; invalidation mid-MGET or mid-eval aborts evalLuaVersioned
      const origEval11g = clientC.redis.eval.bind(clientC.redis)
      const origEvalsha11g =
        typeof clientC.redis.evalsha === 'function' ? clientC.redis.evalsha.bind(clientC.redis) : null
      const origMgetCov = clientC.redis.mget.bind(clientC.redis)
      const prevSub11g = clientC.redisSubReady
      let luaDispatchCount = 0
      try {
        clientC.redisSubReady = true
        const countEval = async (...args) => {
          luaDispatchCount += 1
          return origEval11g(...args)
        }
        clientC.redis.eval = countEval
        if (origEvalsha11g) {
          clientC.redis.evalsha = async (...args) => {
            luaDispatchCount += 1
            return origEvalsha11g(...args)
          }
        }

        const throwMgetOnce = () => {
          clientC.redis.mget = async () => {
            clientC.redis.mget = origMgetCov
            throw new Error('simulated MGET failure')
          }
        }
        const resetBreaker = () => {
          clientC._cbConsecutiveFailures = 0
          clientC._cbOpenUntil = 0
        }

        if (clientC._epochs.get('dash:')) clientC._epochs.get('dash:').syncedAt = 0
        throwMgetOnce()
        assert.equal(await clientC.set(mgetFailKey, { v: 'skip' }, { prefixes: ['dash:'] }), false)
        resetBreaker()

        if (clientC._epochs.get('dash:')) clientC._epochs.get('dash:').syncedAt = 0
        throwMgetOnce()
        assert.equal(await clientC.mget([mgetFailKey], { prefixes: ['dash:'] }), null)
        resetBreaker()

        await sharedRedis.set(clientC._epochRedisKey('billing:'), '1')
        clientC._epochs.set('billing:', {
          epoch: 1,
          confirmedEpoch: 1,
          speculativeEpoch: null,
          pendingRedisBump: false,
          pendingBumpSeq: 0,
          flushedGlobalBypassSeq: 0,
          syncedAt: 0,
        })
        throwMgetOnce()
        assert.equal(
          await clientC.evalLuaVersioned('return redis.call("GET", KEYS[1])', ['billing:bal:u_cov'], [], {
            prefixes: ['billing:', 'billing:bal:'],
          }),
          null,
        )
        assert.equal(luaDispatchCount, 0, 'evalLuaVersioned must not invoke Lua when epoch MGET fails')
        resetBreaker()

        // Invalidation overtaking evalLuaVersioned during epoch MGET must abort before dispatching Lua
        clientC._epochs.get('billing:').syncedAt = 0
        clientC.redis.mget = async (...keys) => {
          const res = await origMgetCov(...keys)
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['billing:'] }),
          )
          return res
        }
        assert.equal(
          await clientC.evalLuaVersioned('return 42', ['billing:bal:u_cov'], [], {
            prefixes: ['billing:', 'billing:bal:'],
          }),
          null,
        )
        assert.equal(luaDispatchCount, 0, 'evalLuaVersioned must abort when invalidation arrives during MGET')
        clientC.redis.mget = origMgetCov

        // Invalidation arriving during Lua execution must cause evalLuaVersioned to return null
        clientC.redis.eval = async (...args) => {
          luaDispatchCount += 1
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['billing:'] }),
          )
          return origEval11g(...args)
        }
        if (origEvalsha11g) {
          clientC.redis.evalsha = async (...args) => {
            luaDispatchCount += 1
            clientC._handleRemoteInvalidation(
              JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['billing:'] }),
            )
            return origEvalsha11g(...args)
          }
        }
        assert.equal(
          await clientC.evalLuaVersioned('return 42', ['billing:bal:u_cov'], [], {
            prefixes: ['billing:', 'billing:bal:'],
          }),
          null,
        )
        assert.ok(luaDispatchCount >= 1)
      } finally {
        clientC.redis.eval = origEval11g
        if (origEvalsha11g) clientC.redis.evalsha = origEvalsha11g
        clientC.redis.mget = origMgetCov
        clientC.redisSubReady = prevSub11g
        clientC._cbConsecutiveFailures = 0
        clientC._cbOpenUntil = 0
      }

      // 11h. Unguarded set during flush/skip, NOSCRIPT eval fallback guard, and BillingCache executed Lua totals
      const origFlushCount11h = clientC._flushPendingPrefixBumpsWithCount.bind(clientC)
      const origEval11h = clientC.redis.eval.bind(clientC.redis)
      const origEvalsha11h =
        typeof clientC.redis.evalsha === 'function' ? clientC.redis.evalsha.bind(clientC.redis) : null
      try {
        await sharedRedis.set(clientC._epochRedisKey('dash:'), '33')
        if (clientC._epochs.get('dash:')) clientC._epochs.get('dash:').syncedAt = Date.now()
        let flushIntercepted11h = false
        clientC._flushPendingPrefixBumpsWithCount = async (prefixesArg) => {
          const out = await origFlushCount11h(prefixesArg)
          if (!flushIntercepted11h) {
            flushIntercepted11h = true
            await sharedRedis.set(clientC._epochRedisKey('dash:'), '34')
            clientC._handleRemoteInvalidation(
              JSON.stringify({
                origin: clientA.instanceId,
                keys: [],
                prefixes: ['dash:'],
                epochs: { 'dash:': 34 },
              }),
            )
          }
          return out
        }
        const staleSetOk = await clientC.set('dash:r19_stale_set', { v: 'stale_r19' }, { prefixes: ['dash:'] })
        assert.equal(staleSetOk, false, 'unguarded set must abort when invalidation arrives during flush await')
        clientC._flushPendingPrefixBumpsWithCount = origFlushCount11h
        assert.equal(
          (await clientC.get('dash:r19_stale_set', { prefixes: ['dash:'] })).hit,
          false,
          'stale set must never land in the new epoch-34 namespace',
        )

        clientC._handleRemoteInvalidation(
          JSON.stringify({
            origin: clientA.instanceId,
            keys: ['dash:r19_exact_skip_set'],
            prefixes: [],
            bypass_l2_keys: ['dash:r19_exact_skip_set'],
          }),
        )
        assert.equal(
          await clientC.set('dash:r19_exact_skip_set', { v: 'skip' }, { prefixes: ['dash:'] }),
          false,
          'unguarded set must fail on exact-skipped key',
        )
        assert.equal((await clientC.get('dash:r19_exact_skip_set', { prefixes: ['dash:'] })).hit, false)

        // NOSCRIPT fallback must recheck guard before dispatching raw EVAL
        let evalFallbackCalls = 0
        clientC.redis.eval = async (...args) => {
          evalFallbackCalls += 1
          return origEval11h(...args)
        }
        clientC.redis.evalsha = async () => {
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['billing:'] }),
          )
          throw new Error('NOSCRIPT No matching script')
        }
        const noscriptMeta = await clientC.evalLuaVersioned('return 42', ['billing:bal:u_noscript'], [], {
          prefixes: ['billing:'],
          withMeta: true,
        })
        assert.deepEqual(noscriptMeta, { executed: false, value: null, staleL1: false, aborted: true })
        assert.equal(evalFallbackCalls, 0, 'NOSCRIPT fallback must not call redis.eval when guard aborted')

        // Restore eval/evalsha and test BillingCache mid-Lua unrelated invalidation preserves Redis total
        const mockBillingEval = async (script, numKeys, ...rest) => {
          const keys = rest.slice(0, numKeys)
          const args = rest.slice(numKeys)
          if (script.includes('(tonumber(cur) or 0) + delta')) {
            const next = (Number((await sharedRedis.get(keys[0])) || 0) || 0) + (Number(args[0]) || 0)
            await sharedRedis.set(keys[0], String(next), 'PX', Number(args[1]) || 60_000)
            return String(next)
          }
          if (script.includes('tonumber(cur) - tonumber(ARGV[1])')) {
            const curRaw = await sharedRedis.get(keys[0])
            if (curRaw == null) return null
            const parsed = Number(curRaw)
            if (!Number.isFinite(parsed)) return null
            const next = parsed - (Number(args[0]) || 0)
            await sharedRedis.set(keys[0], String(next), 'PX', Number(args[1]) || 60_000)
            return String(next)
          }
          return origEval11h(script, numKeys, ...rest)
        }
        clientC.redis.eval = mockBillingEval
        if (origEvalsha11h) clientC.redis.evalsha = origEvalsha11h
        else delete clientC.redis.evalsha

        const billingC = new BillingCache(clientC, { ttlMs: 60_000, jitterMs: 0 })
        assert.equal(await billingC.recordKeyWindowUsage('k_r19_win', '1h', 10, 60_000), 10)
        await billingC.setUserBalance('u_r19_bal', 50)
        clientC.l1.delete('billing:rl:k_r19_win:1h')
        clientC.l1.delete('billing:bal:u_r19_bal')

        const wrapLuaOnceWithEntityInv = () => {
          let fired = false
          clientC.redis.eval = async (...args) => {
            const res = await mockBillingEval(...args)
            if (!fired) {
              fired = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['entity:'] }),
              )
            }
            return res
          }
        }

        wrapLuaOnceWithEntityInv()
        const winTotal = await billingC.recordKeyWindowUsage('k_r19_win', '1h', 2, 60_000)
        assert.equal(winTotal, 12, 'executed window Lua must return Redis total instead of falling back to 0 + delta')
        assert.equal(clientC.l1.get('billing:rl:k_r19_win:1h').hit, false)

        wrapLuaOnceWithEntityInv()
        const balNext = await billingC.deductUserBalance('u_r19_bal', 5)
        assert.equal(balNext, 45, 'executed balance Lua must return Redis total despite unrelated mid-Lua invalidation')
        assert.equal(clientC.l1.get('billing:bal:u_r19_bal').hit, false)

        // 11i. Round-20/24: L1 write ownership, pure JSON + universal SET_IF_GEN_LUA, atomic MULTI/EXEC, persistent pending invalidations, FIFO prefix escalation, global bypass recovery, and evalLuaVersioned retry
        const origRedisSet11i = clientC.redis.set.bind(clientC.redis)
        const origFlush11i = clientC._flushPendingPrefixBumpsWithCount.bind(clientC)
        const origMget11i = clientC.redis.mget.bind(clientC.redis)
        const origReadL211i = clientC._readL2WithPttl.bind(clientC)
        const origPublish11i = clientC.redis.publish.bind(clientC.redis)
        try {
          // 1) Self-bump set A must not overwrite concurrent newer set B in L1
          clientC._markPrefixPendingLocal('dash:', true)
          let raceTriggered11i = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            const out = await origEval11h(script, numKeys, ...rest)
            if (
              !raceTriggered11i &&
              script.includes("redis.call('SET', KEYS[1]") &&
              String(rest[0] || '').includes('dash:r20_owner_race')
            ) {
              raceTriggered11i = true
              const okB = await clientC.set('dash:r20_owner_race', { v: 'newer_B' }, { prefixes: ['dash:'] })
              assert.equal(okB, true, 'concurrent set B must succeed')
            }
            return out
          }
          const okA = await clientC.set('dash:r20_owner_race', { v: 'older_A' }, { prefixes: ['dash:'] })
          clientC.redis.eval = mockBillingEval
          assert.equal(okA, true, 'set A must report success after its Redis SET')
          assert.deepEqual(
            clientC.getL1('dash:r20_owner_race'),
            { hit: true, value: { v: 'newer_B' }, expiresAt: clientC.getL1('dash:r20_owner_race').expiresAt },
            'set A self-bump restore must not overwrite newer write B in L1',
          )
          assert.equal(clientC._activeSetOwners.size, 0, '_activeSetOwners must drain to 0')

          // Solo self-bump restore still populates L1 when uncontested
          clientC._markPrefixPendingLocal('dash:', true)
          assert.equal(await clientC.set('dash:r20_solo_restore', { v: 'solo' }, { prefixes: ['dash:'] }), true)
          assert.equal(clientC.getL1('dash:r20_solo_restore').value?.v, 'solo')
          assert.equal(clientC._activeSetOwners.size, 0)

          // 2) Failed flush evicts own speculative L1 on global bypass without evicting newer writer's L1
          clientC._flushPendingPrefixBumpsWithCount = async () => {
            clientC._handleRemoteInvalidation(
              JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_all_l2: true }),
            )
            return { ok: false, selfEpochBumps: 0 }
          }
          assert.equal(await clientC.set('dash:r20_failed_flush', { v: 'rejected' }, { prefixes: ['dash:'] }), false)
          clientC._l2SkipAllUntil = 0
          assert.equal(
            clientC.l1.get('dash:r20_failed_flush').hit,
            false,
            'failed flush must evict own L1 on global bypass',
          )
          assert.equal(clientC.getL1('dash:r20_failed_flush').hit, false)

          clientC._flushPendingPrefixBumpsWithCount = async () => {
            clientC._handleRemoteInvalidation(
              JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_all_l2: true }),
            )
            clientC._l2SkipAllUntil = 0
            clientC.setL1('dash:r20_failed_flush_owned', { v: 'newer_B' }, 60_000)
            return { ok: false, selfEpochBumps: 0 }
          }
          assert.equal(
            await clientC.set('dash:r20_failed_flush_owned', { v: 'stale_A' }, { prefixes: ['dash:'] }),
            false,
          )
          assert.deepEqual(
            clientC.getL1('dash:r20_failed_flush_owned').value,
            { v: 'newer_B' },
            'failed flush cleanup must not delete newer writer L1 entry',
          )
          clientC._flushPendingPrefixBumpsWithCount = origFlush11i
          clientC._globalBypassSeq = 0
          for (const entry of clientC._epochs.values()) {
            entry.pendingRedisBump = false
            entry.speculativeEpoch = null
            entry.epoch = entry.confirmedEpoch
          }
          assert.equal(clientC._activeSetOwners.size, 0)

          // 3) evalLuaVersioned retries pre-dispatch unrelated epoch aborts (MGET and NOSCRIPT) without dropping delta
          assert.equal(await billingC.recordKeyWindowUsage('k_r20_retry', '1h', 10, 60_000), 10)
          if (clientC._epochs.get('billing:')) clientC._epochs.get('billing:').syncedAt = 0
          let mgetOnce11i = false
          clientC.redis.mget = async (...keys) => {
            const res = await origMget11i(...keys)
            if (!mgetOnce11i) {
              mgetOnce11i = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['entity:'] }),
              )
            }
            return res
          }
          const retryMgetTotal = await billingC.recordKeyWindowUsage('k_r20_retry', '1h', 3, 60_000)
          clientC.redis.mget = origMget11i
          assert.equal(retryMgetTotal, 13, 'transient unrelated invalidation during MGET must retry and return 13')

          let evalshaCall11i = 0
          let evalCall11i = 0
          clientC.redis.eval = async (...args) => {
            evalCall11i += 1
            return mockBillingEval(...args)
          }
          clientC.redis.evalsha = async () => {
            evalshaCall11i += 1
            if (evalshaCall11i === 1) {
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['entity:'] }),
              )
            }
            throw new Error('NOSCRIPT No matching script')
          }
          const retryNoscriptTotal = await billingC.recordKeyWindowUsage('k_r20_retry', '1h', 4, 60_000)
          assert.equal(
            retryNoscriptTotal,
            17,
            'transient unrelated invalidation before NOSCRIPT fallback must retry and return 17',
          )
          assert.equal(evalCall11i, 1, 'eval must run exactly once on retry after pre-fallback abort')

          // Active key skip during NOSCRIPT fallback must abort immediately with 0 retries
          let skipEvalshaCalls = 0
          let skipEvalCalls = 0
          clientC.redis.eval = async (...args) => {
            skipEvalCalls += 1
            return mockBillingEval(...args)
          }
          clientC.redis.evalsha = async () => {
            skipEvalshaCalls += 1
            clientC._handleRemoteInvalidation(
              JSON.stringify({
                origin: clientA.instanceId,
                keys: ['billing:rl:k_r20_skip:1h'],
                prefixes: [],
                bypass_l2_keys: ['billing:rl:k_r20_skip:1h'],
              }),
            )
            throw new Error('NOSCRIPT No matching script')
          }
          const skipOut = await clientC.evalLuaVersioned('return 42', ['billing:rl:k_r20_skip:1h'], [], {
            prefixes: ['billing:'],
            withMeta: true,
          })
          assert.deepEqual(skipOut, { executed: false, value: null, staleL1: false, aborted: true })
          assert.equal(skipEvalshaCalls, 1, 'active skip abort must not retry evalLuaVersioned')
          assert.equal(skipEvalCalls, 0)

          // 4) Round-24: universal SET_IF_GEN_LUA + pure JSON + zero post-SET DEL (newer B survives, identical B survives, pre-eval invalidate rejects A, no-eval fails closed)
          if (origEvalsha11h) clientC.redis.evalsha = origEvalsha11h
          else delete clientC.redis.evalsha
          clientC.redis.eval = origEval11h

          let postRaceFired = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            const out = await origEval11h(script, numKeys, ...rest)
            if (
              !postRaceFired &&
              script.includes("redis.call('SET', KEYS[1]") &&
              String(rest[0] || '').includes('dash:r21_post_set_race')
            ) {
              postRaceFired = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['entity:'] }),
              )
              const okB = await clientC.set('dash:r21_post_set_race', { v: 'newer_B' }, { prefixes: ['dash:'] })
              assert.equal(okB, true, 'concurrent newer set B must succeed')
            }
            return out
          }
          const postRaceOk = await clientC.set('dash:r21_post_set_race', { v: 'older_A' }, { prefixes: ['dash:'] })
          clientC.redis.eval = origEval11h
          assert.equal(postRaceOk, false)
          assert.deepEqual(clientC.getL1('dash:r21_post_set_race').value, { v: 'newer_B' })
          const postRaceRKey = await clientC.resolveRedisKey('dash:r21_post_set_race', ['dash:'])
          const postRaceRaw = await sharedRedis.get(postRaceRKey)
          assert.equal(postRaceRaw.startsWith('\x1evm2wt:'), false, 'Redis must hold pure JSON without envelope')
          assert.equal(postRaceRaw, JSON.stringify({ v: 'newer_B' }))

          // Identical-payload concurrent B survives in both L1 and Redis as pure JSON
          let postSameFired = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            const out = await origEval11h(script, numKeys, ...rest)
            if (
              !postSameFired &&
              script.includes("redis.call('SET', KEYS[1]") &&
              String(rest[0] || '').includes('dash:r21_post_set_same')
            ) {
              postSameFired = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: ['entity:'] }),
              )
              const okB = await clientC.set('dash:r21_post_set_same', { v: 'same' }, { prefixes: ['dash:'] })
              assert.equal(okB, true, 'identical-payload newer set B must succeed')
            }
            return out
          }
          assert.equal(await clientC.set('dash:r21_post_set_same', { v: 'same' }, { prefixes: ['dash:'] }), false)
          clientC.redis.eval = origEval11h
          assert.deepEqual(clientC.getL1('dash:r21_post_set_same').value, { v: 'same' })
          const postSameRKey = await clientC.resolveRedisKey('dash:r21_post_set_same', ['dash:'])
          const postSameRaw = await sharedRedis.get(postSameRKey)
          assert.equal(postSameRaw.startsWith('\x1evm2wt:'), false)
          assert.equal(postSameRaw, JSON.stringify({ v: 'same' }))

          // Pre-eval invalidation bumps gen key so SET_IF_GEN_LUA rejects stale write without any post-SET DEL
          const preEvalSoloKey = 'dash:r24_pre_eval_solo'
          const preEvalSoloRKey = await clientC.resolveRedisKey(preEvalSoloKey, ['dash:'])
          let preEvalSoloFired = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            if (
              !preEvalSoloFired &&
              script.includes("redis.call('SET', KEYS[1]") &&
              String(rest[0] || '').includes(preEvalSoloKey)
            ) {
              preEvalSoloFired = true
              await clientA.invalidate({ keys: [preEvalSoloKey], extraPrefixes: ['dash:'], broadcast: false })
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [preEvalSoloKey], prefixes: [] }),
              )
            }
            return origEval11h(script, numKeys, ...rest)
          }
          assert.equal(await clientC.set(preEvalSoloKey, { v: 'solo_stale' }, { prefixes: ['dash:'] }), false)
          clientC.redis.eval = origEval11h
          assert.equal(clientC.getL1(preEvalSoloKey).hit, false)
          assert.equal(await sharedRedis.get(preEvalSoloRKey), null)

          // Minimal mock without eval() fails closed on set() without writing to L2 or leaving stale L1
          const noEvalClient = new MultiTierCacheClient({ enablePubSub: false })
          try {
            const minStore = new Map()
            const minKey = 'dash:r24_no_eval'
            noEvalClient.redisReady = true
            noEvalClient.redisSubReady = true
            noEvalClient.redis = {
              mget: async (...ks) => ks.map((x) => minStore.get(x) ?? null),
              del: async (...ks) => ks.map((x) => minStore.delete(x)),
              set: async (x, v) => {
                minStore.set(x, v)
                return 'OK'
              },
            }
            assert.equal(await noEvalClient.set(minKey, 'A'), false)
            assert.equal(noEvalClient.getL1(minKey).hit, false)
            assert.equal(minStore.size, 0)
          } finally {
            await noEvalClient.close()
          }

          // 5) Round-21: active skip arriving during failing MGET reports aborted: true and blocks billing fallback
          const mgetSkipKey = 'billing:rl:k_r21_mget_skip:1h'
          if (clientC._epochs.get('billing:')) clientC._epochs.get('billing:').syncedAt = 0
          let mgetSkipOnce = false
          clientC.redis.mget = async (...keys) => {
            if (!mgetSkipOnce) {
              mgetSkipOnce = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_l2_keys: [mgetSkipKey] }),
              )
              throw new Error('MGET failed')
            }
            return origMget11i(...keys)
          }
          const mgetSkipMeta = await clientC.evalLuaVersioned('return 42', [mgetSkipKey], [], {
            prefixes: ['billing:'],
            withMeta: true,
          })
          assert.deepEqual(mgetSkipMeta, { executed: false, value: null, staleL1: false, aborted: true })

          clientC._l2SkipKeysUntil.delete(mgetSkipKey)
          clientC._pendingKeyInvalidations.delete(mgetSkipKey)
          clientC._cbConsecutiveFailures = 0
          clientC._cbOpenUntil = 0
          if (clientC._epochs.get('billing:')) clientC._epochs.get('billing:').syncedAt = 0
          mgetSkipOnce = false
          const billingSkipRes = await billingC.recordKeyWindowUsage('k_r21_mget_skip', '1h', 3, 60_000)
          clientC.redis.mget = origMget11i
          assert.equal(
            billingSkipRes,
            null,
            'billing must not fall back to 0 + delta when MGET fails alongside active skip',
          )
          assert.equal(clientC.l1.get(mgetSkipKey).hit, false, 'raw L1 must stay empty on active skip')

          clientC.redisReady = false
          const unavailSkipMeta = await clientC.evalLuaVersioned('return 42', [mgetSkipKey], [], {
            prefixes: ['billing:'],
            withMeta: true,
          })
          assert.deepEqual(unavailSkipMeta, { executed: false, value: null, staleL1: false, aborted: true })
          assert.equal(await billingC.recordKeyWindowUsage('k_r21_mget_skip', '1h', 3, 60_000), null)
          assert.equal(clientC.l1.get(mgetSkipKey).hit, false)

          // 6) Round-24: Cross-replica identical-bytes write B survives aborted A without envelope
          clientC.redisReady = true
          clientC.redis.eval = origEval11h
          const xrepKey = 'dash:r24_cross_replica'
          await clientA.get(xrepKey, { prefixes: ['dash:'] })
          await clientC.get(xrepKey, { prefixes: ['dash:'] })
          let xrepFired = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            const out = await origEval11h(script, numKeys, ...rest)
            if (!xrepFired && script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '').includes(xrepKey)) {
              xrepFired = true
              clientC._handleRemoteInvalidation(
                JSON.stringify({ origin: clientB.instanceId, keys: [], prefixes: ['entity:'] }),
              )
              assert.equal(await clientA.set(xrepKey, { v: 'same_xrep' }, { prefixes: ['dash:'] }), true)
            }
            return out
          }
          assert.equal(await clientC.set(xrepKey, { v: 'same_xrep' }, { prefixes: ['dash:'] }), false)
          clientC.redis.eval = origEval11h
          const xrepRKey = await clientA.resolveRedisKey(xrepKey, ['dash:'])
          assert.deepEqual(clientA.getL1(xrepKey).value, { v: 'same_xrep' })
          const xrepRaw = await sharedRedis.get(xrepRKey)
          assert.equal(
            xrepRaw,
            JSON.stringify({ v: 'same_xrep' }),
            'cross-replica identical-bytes write B must survive in pure JSON',
          )

          // 7) Round-24: Pure JSON BillingCache setUserBalance + deductUserBalance + concurrent invalidation
          clientC.redis.eval = mockBillingEval
          await billingC.setUserBalance('u_r24_bal', 100)
          const balKey = 'billing:bal:u_r24_bal'
          const balRKey = await clientC.resolveRedisKey(balKey, ['billing:', 'billing:bal:'])
          assert.equal(await sharedRedis.get(balRKey), '100', 'balance entry must be pure JSON without envelope')
          assert.equal(await billingC.deductUserBalance('u_r24_bal', 25), 75)
          assert.equal(await sharedRedis.get(balRKey), '75', 'DEDUCT_BALANCE_LUA must write pure numeric JSON')

          // Concurrent invalidate before SET_IF_GEN_LUA rejects stale setUserBalance
          let balRaceFired = false
          clientC.redis.eval = async (script, numKeys, ...rest) => {
            if (
              !balRaceFired &&
              script.includes("redis.call('SET', KEYS[1]") &&
              String(rest[0] || '').includes('billing:bal:u_r24_race')
            ) {
              balRaceFired = true
              await clientA.invalidate({
                keys: ['billing:bal:u_r24_race'],
                extraPrefixes: ['billing:', 'billing:bal:'],
                broadcast: false,
              })
            }
            return mockBillingEval(script, numKeys, ...rest)
          }
          await billingC.setUserBalance('u_r24_race', 999)
          clientC.redis.eval = origEval11h
          assert.equal(balRaceFired, true)
          assert.equal(
            clientC.getL1('billing:bal:u_r24_race').hit,
            false,
            'L1 must be cleared after SET_IF_GEN_LUA rejection',
          )
          const raceBalRKey = await clientC.resolveRedisKey('billing:bal:u_r24_race', ['billing:', 'billing:bal:'])
          assert.equal(await sharedRedis.get(raceBalRKey), null)
          assert.equal(
            (await clientC.get('billing:bal:u_r24_race', { prefixes: ['billing:', 'billing:bal:'] })).hit,
            false,
          )

          // 8) Round-24: _readL2WithPttl uses atomic MULTI/EXEC and respects PTTL cap
          const multiKey = 'dash:r24_atomic_multi'
          assert.equal(await clientA.set(multiKey, { v: 'atomic_ok' }, { ttlMs: 1200, prefixes: ['dash:'] }), true)
          const multiOpsBefore = sharedRedis.ops.length
          clientC.l1.delete(multiKey)
          const multiHit = await clientC.get(multiKey, { prefixes: ['dash:'], maxL1TtlMs: 30_000 })
          assert.equal(multiHit.hit, true)
          assert.deepEqual(multiHit.value, { v: 'atomic_ok' })
          const multiOps = sharedRedis.ops.slice(multiOpsBefore)
          assert.equal(
            multiOps.some((op) => op[0] === 'multi'),
            true,
            '_readL2WithPttl must execute inside MULTI/EXEC',
          )
          assert.ok(multiHit.pttlMs != null && multiHit.pttlMs <= 1200)

          // 9) Round-24: Persistent _pendingKeyInvalidations survives _l2SkipKeysUntil expiry + reconnect + offline recovery
          const pendR24Key = 'dash:r24_persist_pending'
          await clientA.set(pendR24Key, { v: 'stale_pend_r24' }, { prefixes: ['dash:'] })
          const pendR24RKey = await clientA.resolveRedisKey(pendR24Key, ['dash:'])
          assert.notEqual(await sharedRedis.get(pendR24RKey), null)
          clientC.setL1(pendR24Key, { v: 'stale_pend_r24' }, 60_000)
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_l2_keys: [pendR24Key] }),
          )
          // Simulate skip TTL expiry AND reconnect L1 flush while key is still pending invalidation
          clientC._l2SkipKeysUntil.delete(pendR24Key)
          clientC._invalidateAllLocalAfterReconnect('test_reconnect')
          assert.equal(clientC._pendingKeyInvalidations.has(pendR24Key), true)
          assert.equal(clientC.isKeySkipped(pendR24Key), true)
          assert.equal(clientC.getL1(pendR24Key).hit, false)

          // While Redis is unavailable, get / evalLuaVersioned / readKeyVersion must stay fail-closed
          clientC.redisReady = false
          assert.equal((await clientC.get(pendR24Key, { prefixes: ['dash:'] })).hit, false)
          const offlineLua = await clientC.evalLuaVersioned('return 1', [pendR24Key], [], {
            prefixes: ['dash:'],
            withMeta: true,
          })
          assert.deepEqual(offlineLua, { executed: false, value: null, staleL1: false, aborted: true })
          assert.equal(await clientC.readKeyVersion(pendR24Key, ['dash:']), null)

          // On recovery, get() flushes _pendingKeyInvalidations via INVALIDATE_KEY_WITH_GEN_LUA and deletes stale Redis value
          clientC.redisReady = true
          const recoveredGet = await clientC.get(pendR24Key, { prefixes: ['dash:'] })
          assert.equal(
            recoveredGet.hit,
            false,
            'recovery get must flush pending key invalidation and miss stale Redis entry',
          )
          assert.equal(await sharedRedis.get(pendR24RKey), null, 'recovery flush must delete stale Redis entry')
          assert.equal(clientC._pendingKeyInvalidations.has(pendR24Key), false)
          assert.equal(await clientC.set(pendR24Key, { v: 'fresh_after_r24' }, { prefixes: ['dash:'] }), true)
          assert.deepEqual((await clientC.get(pendR24Key, { prefixes: ['dash:'] })).value, { v: 'fresh_after_r24' })

          // 10) Round-24: 256-entry FIFO overflow in _pendingKeyInvalidations escalates oldest prefixed key's prefixes to pendingRedisBump
          const fifoEvictedKey = 'dash:r24_fifo_0'
          await clientA.set(fifoEvictedKey, { v: 'stale_fifo_0' }, { prefixes: ['dash:'] })
          const fifoEvictedRKey = await clientA.resolveRedisKey(fifoEvictedKey, ['dash:'])
          clientC._markKeyInvalidationPending(fifoEvictedKey, ['dash:'])
          for (let i = 1; i <= 256; i += 1) {
            clientC._markKeyInvalidationPending(`otherfifo:k_${i}`)
          }
          assert.equal(
            clientC._pendingKeyInvalidations.has(fifoEvictedKey),
            false,
            'oldest key must be evicted from 256-entry FIFO',
          )
          assert.equal(
            clientC._epochs.get('dash:')?.pendingRedisBump,
            true,
            'evicted key prefix must escalate to pendingRedisBump',
          )
          const fifoMiss = await clientC.get(fifoEvictedKey, { prefixes: ['dash:'] })
          assert.equal(
            fifoMiss.hit,
            false,
            'prefix epoch bump from FIFO escalation must fence stale epoch-0 Redis entry',
          )
          assert.notEqual(
            await sharedRedis.get(fifoEvictedRKey),
            null,
            'stale un-deleted old-epoch key becomes unreachable after epoch bump',
          )
          // Clean up test's extra pending entries for clean state
          clientC._pendingKeyInvalidations.clear()

          // 11) Round-24: Prefixless bypass_all_l2 sets _globalBypassSeq and survives skip expiry + reconnect for unseen custom prefix
          const customKey = 'customr24:item'
          await clientA.set(customKey, { v: 'stale_custom_r24' }, { prefixes: ['customr24:'] })
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_all_l2: true }),
          )
          assert.ok(clientC._globalBypassSeq > 0)
          // Simulate skip expiry + reconnect before customr24: has ever been seen on clientC
          clientC._l2SkipAllUntil = 0
          clientC._invalidateAllLocalAfterReconnect('test_global_bypass_reconnect')
          assert.equal(clientC.isKeySkipped(customKey), true)
          const customMiss = await clientC.get(customKey, { prefixes: ['customr24:'] })
          assert.equal(
            customMiss.hit,
            false,
            'global bypass must register unseen customr24: and bump its Redis epoch before reading L2',
          )
          assert.equal(Number((await sharedRedis.get('vm2api:epoch:customr24:')) || 0) >= 1, true)
          assert.equal(await clientC.set(customKey, { v: 'fresh_custom_r24' }, { prefixes: ['customr24:'] }), true)
          assert.deepEqual((await clientC.get(customKey, { prefixes: ['customr24:'] })).value, {
            v: 'fresh_custom_r24',
          })

          // 12) Round-25: Bare (prefixless) keys overflowing _pendingKeyInvalidations escalate __bare__ prefix
          // and survive skip TTL expiry + reconnect + offline gating
          const bareFifoKey = 'bare_r25_0'
          await clientA.set(bareFifoKey, { v: 'stale_bare_fifo' })
          const bareFifoRKey = await clientA.resolveRedisKey(bareFifoKey)
          for (let i = 0; i <= 256; i += 1) {
            clientC._handleRemoteInvalidation(
              JSON.stringify({
                origin: clientA.instanceId,
                keys: [`bare_r25_${i}`],
                prefixes: [],
                bypass_l2_keys: [`bare_r25_${i}`],
              }),
            )
          }
          assert.equal(clientC._pendingKeyInvalidations.has(bareFifoKey), false)
          assert.equal(clientC._epochs.get('__bare__')?.pendingRedisBump, true)
          clientC._l2SkipKeysUntil.delete(bareFifoKey)
          clientC._invalidateAllLocalAfterReconnect('bare_fifo_reconnect')
          assert.equal(clientC.isKeySkipped(bareFifoKey), true)
          clientC.redisReady = false
          assert.equal((await clientC.get(bareFifoKey)).hit, false)
          clientC.redisReady = true
          assert.equal((await clientC.get(bareFifoKey)).hit, false)
          assert.equal(Number((await sharedRedis.get('vm2api:epoch:__bare__')) || 0) >= 1, true)
          assert.notEqual(await sharedRedis.get(bareFifoRKey), null)
          assert.equal(await clientC.set(bareFifoKey, { v: 'fresh_bare_fifo' }), true)
          assert.deepEqual((await clientC.get(bareFifoKey)).value, { v: 'fresh_bare_fifo' })

          // Prefixless bypass_all_l2 also fences bare keys across skip expiry + reconnect via __bare__
          const bareGlobalKey = 'bare_r25_global'
          await clientA.set(bareGlobalKey, { v: 'stale_bare_global' })
          clientC._pendingKeyInvalidations.clear()
          clientC._handleRemoteInvalidation(
            JSON.stringify({ origin: clientA.instanceId, keys: [], prefixes: [], bypass_all_l2: true }),
          )
          clientC._l2SkipAllUntil = 0
          clientC._invalidateAllLocalAfterReconnect('bare_global_reconnect')
          assert.equal(clientC.isKeySkipped(bareGlobalKey), true)
          assert.equal((await clientC.get(bareGlobalKey)).hit, false)
          assert.equal(await clientC.set(bareGlobalKey, { v: 'fresh_bare_global' }), true)
          assert.deepEqual((await clientC.get(bareGlobalKey)).value, { v: 'fresh_bare_global' })
          clientC._globalBypassSeq = 0
          for (const e of clientC._epochs.values()) {
            e.pendingRedisBump = false
            e.speculativeEpoch = null
            e.epoch = e.confirmedEpoch
          }

          // 13) Round-25: Paused getOrLoad & getOrSetSWR (foreground + background SWR) reject stale loads after silent peer invalidate
          const loadKey = 'dash:r25_get_or_load'
          await clientC.get(loadKey, { prefixes: ['dash:'] })
          let enterLoad
          let releaseLoad
          const enteredLoad = new Promise((r) => {
            enterLoad = r
          })
          const gateLoad = new Promise((r) => {
            releaseLoad = r
          })
          const loadPromise = clientC.getOrLoad(
            loadKey,
            async () => {
              enterLoad()
              await gateLoad
              return { v: 'stale_loader_val' }
            },
            { prefixes: ['dash:'], ttlMs: 30_000 },
          )
          await enteredLoad
          // Peer invalidates WITHOUT notifying clientC yet
          await clientA.invalidate({ prefixes: ['dash:'], broadcast: false })
          releaseLoad()
          assert.deepEqual(await loadPromise, { v: 'stale_loader_val' })
          assert.equal(clientC.getL1(loadKey).hit, false, 'stale getOrLoad must not populate L1')
          assert.equal(
            (await clientA.get(loadKey, { prefixes: ['dash:'] })).hit,
            false,
            'stale getOrLoad must not pollute new-epoch Redis L2',
          )

          // Foreground getOrSetSWR (bypass: true) paused across silent peer invalidate
          const swrFgKey = 'dash:r25_swr_fg'
          let enterSwrFg
          let releaseSwrFg
          const enteredSwrFg = new Promise((r) => {
            enterSwrFg = r
          })
          const gateSwrFg = new Promise((r) => {
            releaseSwrFg = r
          })
          const swrFgP = clientC.getOrSetSWR(
            swrFgKey,
            async () => {
              enterSwrFg()
              await gateSwrFg
              return { v: 'stale_swr_fg' }
            },
            { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, bypass: true },
          )
          await enteredSwrFg
          await clientA.invalidate({ prefixes: ['dash:'], broadcast: false })
          releaseSwrFg()
          await swrFgP
          assert.equal(clientC.getL1(swrFgKey).hit, false, 'stale fg getOrSetSWR must not populate L1')
          assert.equal((await clientA.get(swrFgKey, { prefixes: ['dash:'] })).hit, false)

          // Background SWR refresh paused across silent peer invalidate
          const swrBgKey = 'dash:r25_swr_bg'
          await clientC.set(
            swrBgKey,
            { v: 'seed_swr_bg', ts: Date.now() - 5_000 },
            { prefixes: ['dash:'], ttlMs: 30_000 },
          )
          let enterSwrBg
          let releaseSwrBg
          const enteredSwrBg = new Promise((r) => {
            enterSwrBg = r
          })
          const gateSwrBg = new Promise((r) => {
            releaseSwrBg = r
          })
          const staleRet = await clientC.getOrSetSWR(
            swrBgKey,
            async () => {
              enterSwrBg()
              await gateSwrBg
              return { v: 'stale_swr_bg' }
            },
            { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, now: Date.now() },
          )
          assert.equal(staleRet, 'seed_swr_bg')
          await enteredSwrBg
          const bgRefreshPromise = clientC.swrRefreshing.get(swrBgKey)?.promise
          await clientA.invalidate({ prefixes: ['dash:'], broadcast: false })
          releaseSwrBg()
          await bgRefreshPromise
          assert.equal(
            (await clientA.get(swrBgKey, { prefixes: ['dash:'] })).hit,
            false,
            'stale background SWR refresh must not populate new-epoch Redis L2',
          )

          // 14) Round-25: PTTL === 0 and null/error PTTL skip L1 backfill while explicit PTTL === -1 keeps cap
          const pttlZeroKey = 'dash:r25_pttl_zero'
          const origMulti11i = sharedRedis.multi.bind(sharedRedis)
          await clientA.set(pttlZeroKey, { v: 'zero_pttl' }, { prefixes: ['dash:'], ttlMs: 30_000 })
          clientC.l1.delete(pttlZeroKey)
          sharedRedis.multi = () => ({
            get(k) {
              this._k = k
              return this
            },
            pttl() {
              return this
            },
            async exec() {
              return [
                [null, sharedRedis.store.get(this._k)?.value ?? null],
                [null, 0],
              ]
            },
          })
          const zeroHit = await clientC.get(pttlZeroKey, { prefixes: ['dash:'] })
          assert.equal(zeroHit.hit, true)
          assert.deepEqual(zeroHit.value, { v: 'zero_pttl' })
          assert.equal(zeroHit.pttlMs, null)
          assert.equal(clientC.getL1(pttlZeroKey).hit, false, 'PTTL === 0 must not backfill L1')

          // PTTL error in MULTI/EXEC also returns L2 hit without backfilling L1
          sharedRedis.multi = () => ({
            get(k) {
              this._k = k
              return this
            },
            pttl() {
              return this
            },
            async exec() {
              return [
                [null, sharedRedis.store.get(this._k)?.value ?? null],
                [new Error('pttl failed'), null],
              ]
            },
          })
          const errHit = await clientC.get(pttlZeroKey, { prefixes: ['dash:'] })
          assert.equal(errHit.hit, true)
          assert.equal(clientC.getL1(pttlZeroKey).hit, false, 'failed PTTL must not backfill L1')
          sharedRedis.multi = origMulti11i

          // Missing pttl() method in non-multi fallback also skips L1 backfill
          const noPttlClient = new MultiTierCacheClient({ enablePubSub: false })
          try {
            const npStore = new Map()
            npStore.set(`${noPttlClient.prefix}dash:r25_no_pttl`, JSON.stringify({ v: 'np' }))
            noPttlClient.redisReady = true
            noPttlClient.redis = {
              get: async (k) => npStore.get(k) ?? null,
              mget: async (...ks) => ks.map((k) => npStore.get(k) ?? null),
            }
            const npRes = await noPttlClient.get('dash:r25_no_pttl', { prefixes: ['dash:'] })
            assert.equal(npRes.hit, true)
            assert.equal(noPttlClient.getL1('dash:r25_no_pttl').hit, false, 'missing pttl() must not backfill L1')
          } finally {
            await noPttlClient.close()
          }

          // Explicit PERSIST (pttl === -1) still backfills L1 up to maxL1TtlMs
          const persistPttlKey = 'dash:r25_pttl_persist'
          const persistPttlRKey = await clientA.resolveRedisKey(persistPttlKey, ['dash:'])
          await sharedRedis.set(persistPttlRKey, JSON.stringify({ v: 'persist_ok' }))
          clientC.l1.delete(persistPttlKey)
          const persistHit = await clientC.get(persistPttlKey, { prefixes: ['dash:'], maxL1TtlMs: 2500 })
          assert.equal(persistHit.hit, true)
          assert.deepEqual(persistHit.value, { v: 'persist_ok' })
          assert.equal(persistHit.pttlMs, null)
          assert.equal(clientC.getL1(persistPttlKey).hit, true, 'explicit PERSIST (pttl === -1) must backfill L1')

          // 15) Round-26: Delayed L2 read must never overwrite a newer L1 write (`set`, `setL1`, or bounded write-seq eviction)
          const origMulti11iR26 = sharedRedis.multi.bind(sharedRedis)
          try {
            // 15a. Delayed L2 `MULTI GET+PTTL` ("old") vs concurrent `set("new")`
            const r26SetKey = 'dash:r26_delayed_l2_vs_set'
            await clientA.set(r26SetKey, 'old', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(r26SetKey)
            let releasePausedGet = null
            const pausedGetArrived = new Promise((resolve) => {
              sharedRedis.multi = () => ({
                get(k) {
                  this._k = k
                  return this
                },
                pttl() {
                  return this
                },
                async exec() {
                  const snapshotVal = sharedRedis.store.get(this._k)?.value ?? null
                  sharedRedis.multi = origMulti11iR26
                  await new Promise((r) => {
                    releasePausedGet = r
                    resolve()
                  })
                  return [
                    [null, snapshotVal],
                    [null, 30_000],
                  ]
                },
              })
            })
            const overlappingGetPromise = clientC.get(r26SetKey, { prefixes: ['dash:'] })
            await pausedGetArrived
            await clientC.set(r26SetKey, 'new', { prefixes: ['dash:'], ttlMs: 30_000 })
            releasePausedGet()
            const overlappingRes = await overlappingGetPromise
            assert.equal(overlappingRes.hit, true)
            assert.equal(overlappingRes.value, 'old')
            assert.equal(overlappingRes.tier, 'l2')
            const afterSetRes = await clientC.get(r26SetKey, { prefixes: ['dash:'] })
            assert.deepEqual(afterSetRes, { hit: true, value: 'new', tier: 'l1' })

            // 15b. Delayed L2 `MULTI GET+PTTL` ("old_l1") vs concurrent `setL1("new_l1")`
            const r26SetL1Key = 'dash:r26_delayed_l2_vs_setl1'
            await clientA.set(r26SetL1Key, 'old_l1', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(r26SetL1Key)
            let releasePausedL1Get = null
            const pausedL1GetArrived = new Promise((resolve) => {
              sharedRedis.multi = () => ({
                get(k) {
                  this._k = k
                  return this
                },
                pttl() {
                  return this
                },
                async exec() {
                  const snapshotVal = sharedRedis.store.get(this._k)?.value ?? null
                  sharedRedis.multi = origMulti11iR26
                  await new Promise((r) => {
                    releasePausedL1Get = r
                    resolve()
                  })
                  return [
                    [null, snapshotVal],
                    [null, 30_000],
                  ]
                },
              })
            })
            const overlappingL1Promise = clientC.get(r26SetL1Key, { prefixes: ['dash:'] })
            await pausedL1GetArrived
            clientC.setL1(r26SetL1Key, 'new_l1', 30_000)
            releasePausedL1Get()
            const overlappingL1Res = await overlappingL1Promise
            assert.equal(overlappingL1Res.hit, true)
            assert.equal(overlappingL1Res.value, 'old_l1')
            const afterSetL1Res = await clientC.get(r26SetL1Key, { prefixes: ['dash:'] })
            assert.deepEqual(afterSetL1Res, { hit: true, value: 'new_l1', tier: 'l1' })

            // 15c. Bounded `_l1KeyWriteSeq` eviction watermark still blocks stale L2 backfill + uncontested control
            const boundedClient = new MultiTierCacheClient({
              enablePubSub: false,
              cacheConfig: { ...clientA.cacheConfig, l1MaxItems: 64 },
            })
            try {
              const targetKey = 'dash:r26_bounded_target'
              let releaseBoundedGet = null
              const boundedArrived = new Promise((resolve) => {
                const fullKey = boundedClient._redisKey(targetKey)
                boundedClient.redisReady = true
                boundedClient.redis = {
                  get: async () => JSON.stringify('stale'),
                  pttl: async () => 30_000,
                  mget: async (...ks) => ks.map(() => '0'),
                  multi: () => ({
                    get() {
                      return this
                    },
                    pttl() {
                      return this
                    },
                    async exec() {
                      await new Promise((r) => {
                        releaseBoundedGet = r
                        resolve()
                      })
                      return [
                        [null, JSON.stringify('stale')],
                        [null, 30_000],
                      ]
                    },
                  }),
                  publish: async () => 0,
                  set: async () => 'OK',
                  del: async () => 1,
                }
                void fullKey
              })
              const snapBefore = boundedClient._snapshotL1KeyWrite(targetKey)
              const boundedGetPromise = boundedClient.get(targetKey, { prefixes: ['dash:'] })
              await boundedArrived
              boundedClient.setL1(targetKey, 'newer', 30_000)
              for (let i = 0; i < 80; i += 1) {
                boundedClient.setL1(`dash:r26_evict_${i}`, `v${i}`, 30_000)
              }
              assert.ok(boundedClient._l1KeyWriteSeq.size <= 64)
              assert.equal(boundedClient._isL1KeyWriteUnchanged(targetKey, snapBefore), false)
              releaseBoundedGet()
              const boundedGetRes = await boundedGetPromise
              assert.equal(boundedGetRes.hit, true)
              assert.equal(boundedGetRes.value, 'stale')
              assert.notEqual(boundedClient.getL1(targetKey).value, 'stale')

              // Uncontested control: normal get backfills L1 when no intervening write occurred
              boundedClient.redis.multi = () => ({
                get() {
                  return this
                },
                pttl() {
                  return this
                },
                async exec() {
                  return [
                    [null, JSON.stringify('ctrl_fresh')],
                    [null, 30_000],
                  ]
                },
              })
              const ctrlKey = 'dash:r26_ctrl_ok'
              const ctrlRes1 = await boundedClient.get(ctrlKey, { prefixes: ['dash:'] })
              assert.equal(ctrlRes1.hit, true)
              assert.equal(ctrlRes1.tier, 'l2')
              assert.equal(ctrlRes1.value, 'ctrl_fresh')
              const ctrlRes2 = await boundedClient.get(ctrlKey, { prefixes: ['dash:'] })
              assert.deepEqual(ctrlRes2, { hit: true, value: 'ctrl_fresh', tier: 'l1' })
            } finally {
              await boundedClient.close()
            }

            // 16) Round-27: Delayed SWR non-SWR read & corrupted-JSON read must never delete newer writes
            const makePausedMulti = () => {
              let release = null
              const arrived = new Promise((resolve) => {
                sharedRedis.multi = () => ({
                  get(k) {
                    this._k = k
                    return this
                  },
                  pttl() {
                    return this
                  },
                  async exec() {
                    const snapshotVal = sharedRedis.store.get(this._k)?.value ?? null
                    sharedRedis.multi = origMulti11iR26
                    await new Promise((r) => {
                      release = r
                      resolve()
                    })
                    return [
                      [null, snapshotVal],
                      [null, 30_000],
                    ]
                  },
                })
              })
              return { arrived, release: () => release() }
            }

            // 16a. Delayed getOrSetSWR reads non-SWR `'bad'` while concurrent `set(key, { v: 'new', ts })` completes
            const swrProtectKey = 'dash:r27_swr_concurrent_valid'
            const swrProtectRKey = await clientA.resolveRedisKey(swrProtectKey, ['dash:'])
            await clientA.set(swrProtectKey, 'bad', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(swrProtectKey)
            const pause16a = makePausedMulti()
            let loader16aCalls = 0
            const swr16aPromise = clientC.getOrSetSWR(
              swrProtectKey,
              async () => {
                loader16aCalls += 1
                return 'from-loader'
              },
              { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 15_000 },
            )
            await pause16a.arrived
            const newerSwrEnv = { v: 'new', ts: Date.now() }
            await clientC.set(swrProtectKey, newerSwrEnv, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause16a.release()
            const swr16aVal = await swr16aPromise
            assert.equal(swr16aVal, 'new')
            assert.equal(loader16aCalls, 0)
            assert.deepEqual(clientC.getL1(swrProtectKey).value, newerSwrEnv)
            assert.deepEqual(JSON.parse(await sharedRedis.get(swrProtectRKey)), newerSwrEnv)

            // 16b. Delayed getOrSetSWR reads non-SWR `'bad'` while concurrent `set(key, { raw: 'newer-non-swr' })` completes
            const swrNonKey = 'dash:r27_swr_concurrent_nonswr'
            const swrNonRKey = await clientA.resolveRedisKey(swrNonKey, ['dash:'])
            await clientA.set(swrNonKey, 'bad', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(swrNonKey)
            const pause16b = makePausedMulti()
            const swr16bPromise = clientC.getOrSetSWR(swrNonKey, async () => 'loader-should-not-overwrite', {
              prefixes: ['dash:'],
              ttlMs: 30_000,
              freshTtlMs: 15_000,
            })
            await pause16b.arrived
            const newerNonSwr = { raw: 'newer-non-swr' }
            await clientC.set(swrNonKey, newerNonSwr, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause16b.release()
            const swr16bVal = await swr16bPromise
            assert.equal(swr16bVal, 'loader-should-not-overwrite')
            assert.deepEqual(clientC.getL1(swrNonKey).value, newerNonSwr)
            assert.deepEqual(JSON.parse(await sharedRedis.get(swrNonRKey)), newerNonSwr)

            // 16c. Delayed getOrSetSWR reads `'bad'` while a peer overwrites Redis directly (with returning loader)
            const swrPeerKey = 'dash:r27_swr_peer_redis_write'
            const swrPeerRKey = await clientA.resolveRedisKey(swrPeerKey, ['dash:'])
            await clientA.set(swrPeerKey, 'bad', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(swrPeerKey)
            const pause16c = makePausedMulti()
            let loader16cCalls = 0
            const swr16cPromise = clientC.getOrSetSWR(
              swrPeerKey,
              async () => {
                loader16cCalls += 1
                return 'loader-overwrote'
              },
              {
                prefixes: ['dash:'],
                ttlMs: 30_000,
                freshTtlMs: 15_000,
              },
            )
            await pause16c.arrived
            const peerEnv = { v: 'peer-new', ts: Date.now() }
            await sharedRedis.set(swrPeerRKey, JSON.stringify(peerEnv), 'PX', 30_000)
            pause16c.release()
            const swr16cVal = await swr16cPromise
            assert.equal(swr16cVal, 'peer-new')
            assert.equal(loader16cCalls, 0)
            assert.deepEqual(clientC.getL1(swrPeerKey).value, peerEnv)
            assert.deepEqual(JSON.parse(await sharedRedis.get(swrPeerRKey)), peerEnv)

            // 16d. Delayed get() reads corrupted JSON `'{bad'` while concurrent write updates Redis to '{"ok":1}'
            const corruptProtectKey = 'dash:r27_corrupt_json_race'
            const corruptProtectRKey = await clientA.resolveRedisKey(corruptProtectKey, ['dash:'])
            await sharedRedis.set(corruptProtectRKey, '{bad', 'PX', 30_000)
            clientC.l1.delete(corruptProtectKey)
            const pause16d = makePausedMulti()
            const corrupt16dPromise = clientC.get(corruptProtectKey, { prefixes: ['dash:'] })
            await pause16d.arrived
            await clientC.set(corruptProtectKey, { ok: 1 }, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause16d.release()
            const corrupt16dRes = await corrupt16dPromise
            assert.equal(corrupt16dRes.hit, false)
            assert.deepEqual(JSON.parse(await sharedRedis.get(corruptProtectRKey)), { ok: 1 })
            assert.deepEqual(clientC.getL1(corruptProtectKey).value, { ok: 1 })

            // 16e. Control: uncontested non-SWR `'bad'` is still evicted and replaced by loader()
            const swrCtrlKey = 'dash:r27_swr_uncontested_heal'
            const swrCtrlRKey = await clientA.resolveRedisKey(swrCtrlKey, ['dash:'])
            await clientA.set(swrCtrlKey, 'bad', { prefixes: ['dash:'], ttlMs: 30_000 })
            clientC.l1.delete(swrCtrlKey)
            const healedVal = await clientC.getOrSetSWR(swrCtrlKey, async () => 'healed-ok', {
              prefixes: ['dash:'],
              ttlMs: 30_000,
              freshTtlMs: 15_000,
            })
            assert.equal(healedVal, 'healed-ok')
            assert.equal(clientC.getL1(swrCtrlKey).value.v, 'healed-ok')
            assert.equal(JSON.parse(await sharedRedis.get(swrCtrlRKey)).v, 'healed-ok')

            // 16f. Malformed JSON read in getOrSetSWR + concurrent local writer (valid SWR & non-SWR)
            const corruptSwrLocalKey = 'dash:r28_swr_corrupt_local_valid'
            const corruptSwrLocalRKey = await clientA.resolveRedisKey(corruptSwrLocalKey, ['dash:'])
            await sharedRedis.set(corruptSwrLocalRKey, '{bad', 'PX', 30_000)
            clientC.l1.delete(corruptSwrLocalKey)
            const pause16f1 = makePausedMulti()
            let loader16f1Calls = 0
            const p16f1 = clientC.getOrSetSWR(
              corruptSwrLocalKey,
              async () => {
                loader16f1Calls += 1
                return 'loader-should-not-run'
              },
              { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 15_000 },
            )
            await pause16f1.arrived
            const localValidEnv = { v: 'local-after-corrupt', ts: Date.now() }
            await clientC.set(corruptSwrLocalKey, localValidEnv, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause16f1.release()
            assert.equal(await p16f1, 'local-after-corrupt')
            assert.equal(loader16f1Calls, 0)
            assert.deepEqual(clientC.getL1(corruptSwrLocalKey).value, localValidEnv)
            assert.deepEqual(JSON.parse(await sharedRedis.get(corruptSwrLocalRKey)), localValidEnv)

            const corruptSwrLocalNonKey = 'dash:r28_swr_corrupt_local_nonswr'
            const corruptSwrLocalNonRKey = await clientA.resolveRedisKey(corruptSwrLocalNonKey, ['dash:'])
            await sharedRedis.set(corruptSwrLocalNonRKey, '{bad', 'PX', 30_000)
            clientC.l1.delete(corruptSwrLocalNonKey)
            const pause16f2 = makePausedMulti()
            const p16f2 = clientC.getOrSetSWR(corruptSwrLocalNonKey, async () => 'loader-fallback-val', {
              prefixes: ['dash:'],
              ttlMs: 30_000,
              freshTtlMs: 15_000,
            })
            await pause16f2.arrived
            const localNonSwrVal = { raw: 'local-non-swr' }
            await clientC.set(corruptSwrLocalNonKey, localNonSwrVal, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause16f2.release()
            assert.equal(await p16f2, 'loader-fallback-val')
            assert.deepEqual(clientC.getL1(corruptSwrLocalNonKey).value, localNonSwrVal)
            assert.deepEqual(JSON.parse(await sharedRedis.get(corruptSwrLocalNonRKey)), localNonSwrVal)

            // 16g. Malformed JSON read in getOrSetSWR + concurrent Redis peer writer (valid SWR & non-SWR)
            const corruptSwrPeerKey = 'dash:r28_swr_corrupt_peer_valid'
            const corruptSwrPeerRKey = await clientA.resolveRedisKey(corruptSwrPeerKey, ['dash:'])
            await sharedRedis.set(corruptSwrPeerRKey, '{bad', 'PX', 30_000)
            clientC.l1.delete(corruptSwrPeerKey)
            const pause16g1 = makePausedMulti()
            let loader16g1Calls = 0
            const p16g1 = clientC.getOrSetSWR(
              corruptSwrPeerKey,
              async () => {
                loader16g1Calls += 1
                return 'loader-should-not-run'
              },
              { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 15_000 },
            )
            await pause16g1.arrived
            const peerValidEnv = { v: 'peer-after-corrupt', ts: Date.now() }
            await sharedRedis.set(corruptSwrPeerRKey, JSON.stringify(peerValidEnv), 'PX', 30_000)
            pause16g1.release()
            assert.equal(await p16g1, 'peer-after-corrupt')
            assert.equal(loader16g1Calls, 0)
            assert.deepEqual(JSON.parse(await sharedRedis.get(corruptSwrPeerRKey)), peerValidEnv)

            const corruptSwrPeerNonKey = 'dash:r28_swr_corrupt_peer_nonswr'
            const corruptSwrPeerNonRKey = await clientA.resolveRedisKey(corruptSwrPeerNonKey, ['dash:'])
            await sharedRedis.set(corruptSwrPeerNonRKey, '{bad', 'PX', 30_000)
            clientC.l1.delete(corruptSwrPeerNonKey)
            const pause16g2 = makePausedMulti()
            const p16g2 = clientC.getOrSetSWR(corruptSwrPeerNonKey, async () => 'loader-fallback-val', {
              prefixes: ['dash:'],
              ttlMs: 30_000,
              freshTtlMs: 15_000,
            })
            await pause16g2.arrived
            const peerNonSwrVal = { raw: 'peer-non-swr' }
            await sharedRedis.set(corruptSwrPeerNonRKey, JSON.stringify(peerNonSwrVal), 'PX', 30_000)
            pause16g2.release()
            assert.equal(await p16g2, 'loader-fallback-val')
            assert.deepEqual(JSON.parse(await sharedRedis.get(corruptSwrPeerNonRKey)), peerNonSwrVal)

            // 16h. Concurrent write during loader() in getOrSetSWR and getOrLoad must not overwrite local or peer writes
            for (const mode of ['local', 'peer']) {
              const swrLoadRaceKey = `dash:r28_swr_loader_race_${mode}`
              const swrLoadRaceRKey = await clientA.resolveRedisKey(swrLoadRaceKey, ['dash:'])
              let releaseLoader = null
              let arrivedLoader = null
              const loaderStarted = new Promise((r) => {
                arrivedLoader = r
              })
              const swrLoadPromise = clientC.getOrSetSWR(
                swrLoadRaceKey,
                async () => {
                  arrivedLoader()
                  await new Promise((r) => {
                    releaseLoader = r
                  })
                  return 'stale-loader-swr'
                },
                { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 15_000 },
              )
              await loaderStarted
              const raceEnv = { v: `winner-swr-${mode}`, ts: Date.now() }
              if (mode === 'local') {
                await clientC.set(swrLoadRaceKey, raceEnv, { prefixes: ['dash:'], ttlMs: 30_000 })
              } else {
                await sharedRedis.set(swrLoadRaceRKey, JSON.stringify(raceEnv), 'PX', 30_000)
              }
              releaseLoader()
              assert.equal(await swrLoadPromise, 'stale-loader-swr')
              assert.deepEqual(JSON.parse(await sharedRedis.get(swrLoadRaceRKey)), raceEnv)
              if (mode === 'local') {
                assert.deepEqual(clientC.getL1(swrLoadRaceKey).value, raceEnv)
              } else {
                assert.equal(clientC.getL1(swrLoadRaceKey).hit, false)
              }

              const loadRaceKey = `dash:r28_getorload_race_${mode}`
              const loadRaceRKey = await clientA.resolveRedisKey(loadRaceKey, ['dash:'])
              let releaseLoad = null
              let arrivedLoad = null
              const loadStarted = new Promise((r) => {
                arrivedLoad = r
              })
              const loadPromise = clientC.getOrLoad(
                loadRaceKey,
                async () => {
                  arrivedLoad()
                  await new Promise((r) => {
                    releaseLoad = r
                  })
                  return 'stale-getorload'
                },
                { prefixes: ['dash:'], ttlMs: 30_000 },
              )
              await loadStarted
              const winnerVal = `winner-getorload-${mode}`
              if (mode === 'local') {
                await clientC.set(loadRaceKey, winnerVal, { prefixes: ['dash:'], ttlMs: 30_000 })
              } else {
                await sharedRedis.set(loadRaceRKey, JSON.stringify(winnerVal), 'PX', 30_000)
              }
              releaseLoad()
              assert.equal(await loadPromise, 'stale-getorload')
              assert.equal(JSON.parse(await sharedRedis.get(loadRaceRKey)), winnerVal)
              if (mode === 'local') {
                assert.equal(clientC.getL1(loadRaceKey).value, winnerVal)
              } else {
                assert.equal(clientC.getL1(loadRaceKey).hit, false)
              }
            }

            // 17) Round-28: mget() malformed-JSON self-heal uses compare-and-delete fenced by writeSeq
            const mgetBadKey = 'dash:r28_mget_corrupt_race'
            const mgetOkKey = 'dash:r28_mget_ok'
            const mgetBadRKey = await clientA.resolveRedisKey(mgetBadKey, ['dash:'])
            await sharedRedis.set(mgetBadRKey, '{bad-mget', 'PX', 30_000)
            await clientA.set(mgetOkKey, { ok: 2 }, { prefixes: ['dash:'], ttlMs: 30_000 })
            const origMgetR28 = clientC.redis.mget.bind(clientC.redis)
            let releaseMgetR28 = null
            const mgetArrivedR28 = new Promise((resolve) => {
              clientC.redis.mget = async (...rk) => {
                if (rk.some((k) => String(k).includes(':epoch:'))) {
                  return origMgetR28(...rk)
                }
                clientC.redis.mget = origMgetR28
                const rawVals = await origMgetR28(...rk)
                await new Promise((r) => {
                  releaseMgetR28 = r
                  resolve()
                })
                return rawVals
              }
            })
            const mgetPromise = clientC.mget([mgetBadKey, mgetOkKey], { prefixes: ['dash:'] })
            await mgetArrivedR28
            await sharedRedis.set(mgetBadRKey, JSON.stringify({ ok: 'newer' }), 'PX', 30_000)
            releaseMgetR28()
            const mgetVals = await mgetPromise
            assert.deepEqual(mgetVals, [null, { ok: 2 }])
            assert.deepEqual(
              JSON.parse(await sharedRedis.get(mgetBadRKey)),
              { ok: 'newer' },
              'delayed mget malformed-JSON heal must not delete newer Redis value',
            )

            // Uncontested mget malformed-JSON control still cleans up Redis
            const mgetCtrlKey = 'dash:r28_mget_corrupt_ctrl'
            const mgetCtrlRKey = await clientA.resolveRedisKey(mgetCtrlKey, ['dash:'])
            await sharedRedis.set(mgetCtrlRKey, '{bad-ctrl', 'PX', 30_000)
            const mgetCtrlVals = await clientC.mget([mgetCtrlKey], { prefixes: ['dash:'] })
            assert.deepEqual(mgetCtrlVals, [null])
            assert.equal(await sharedRedis.get(mgetCtrlRKey), null)

            // 18) Round-29: Read-time write fence on valid stale/expired SWR, L1-only miss races, and mget() post-heal invalidation
            // 18a. Superseded valid STALE SWR hit during L2 read -> re-reads winner, does not start stale bg refresh
            const r29StaleReadKey = 'dash:r29_swr_stale_superseded_read'
            const r29StaleReadRKey = await clientA.resolveRedisKey(r29StaleReadKey, ['dash:'])
            const nowR29 = Date.now()
            await clientA.set(
              r29StaleReadKey,
              { v: 'stale-v1', ts: nowR29 - 5_000 },
              { prefixes: ['dash:'], ttlMs: 30_000 },
            )
            clientC.l1.delete(r29StaleReadKey)
            const pause18a = makePausedMulti()
            let loader18aCalls = 0
            const p18a = clientC.getOrSetSWR(
              r29StaleReadKey,
              async () => {
                loader18aCalls += 1
                return 'stale-bg-overwrite'
              },
              { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, now: nowR29 },
            )
            await pause18a.arrived
            const winner18a = { v: 'winner-18a', ts: nowR29 }
            await clientC.set(r29StaleReadKey, winner18a, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause18a.release()
            assert.equal(await p18a, 'winner-18a')
            assert.equal(loader18aCalls, 0)
            assert.deepEqual(clientC.getL1(r29StaleReadKey).value, winner18a)
            assert.deepEqual(JSON.parse(await sharedRedis.get(r29StaleReadRKey)), winner18a)

            // 18b. Valid STALE SWR hit followed by concurrent set() while bg refresh runs -> read-time writeSeq blocks bg overwrite
            const r29StaleBgKey = 'dash:r29_swr_stale_bg_race'
            const r29StaleBgRKey = await clientA.resolveRedisKey(r29StaleBgKey, ['dash:'])
            await clientC.set(
              r29StaleBgKey,
              { v: 'stale-bg-v1', ts: nowR29 - 5_000 },
              { prefixes: ['dash:'], ttlMs: 30_000 },
            )
            let enter18b
            let release18b
            const entered18b = new Promise((r) => {
              enter18b = r
            })
            const gate18b = new Promise((r) => {
              release18b = r
            })
            const ret18b = await clientC.getOrSetSWR(
              r29StaleBgKey,
              async () => {
                enter18b()
                await gate18b
                return 'stale-bg-loser'
              },
              { prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, now: nowR29 },
            )
            assert.equal(ret18b, 'stale-bg-v1')
            await entered18b
            const bg18bPromise = clientC.swrRefreshing.get(r29StaleBgKey)?.promise
            const winner18b = { v: 'winner-18b', ts: nowR29 }
            await clientC.set(r29StaleBgKey, winner18b, { prefixes: ['dash:'], ttlMs: 30_000 })
            release18b()
            await bg18bPromise
            assert.deepEqual(clientC.getL1(r29StaleBgKey).value, winner18b)
            assert.deepEqual(JSON.parse(await sharedRedis.get(r29StaleBgRKey)), winner18b)

            // 18c. Superseded valid EXPIRED SWR hit during L2 read -> re-reads winner, skips expired foreground reload
            const r29ExpReadKey = 'dash:r29_swr_expired_superseded_read'
            const r29ExpReadRKey = await clientA.resolveRedisKey(r29ExpReadKey, ['dash:'])
            await clientA.set(
              r29ExpReadKey,
              { v: 'expired-v1', ts: nowR29 - 20_000 },
              { prefixes: ['dash:'], ttlMs: 30_000 },
            )
            clientC.l1.delete(r29ExpReadKey)
            const pause18c = makePausedMulti()
            let loader18cCalls = 0
            const p18c = clientC.getOrSetSWR(
              r29ExpReadKey,
              async () => {
                loader18cCalls += 1
                return 'expired-fg-overwrite'
              },
              { prefixes: ['dash:'], ttlMs: 10_000, freshTtlMs: 1_000, now: nowR29 },
            )
            await pause18c.arrived
            const winner18c = { v: 'winner-18c', ts: nowR29 }
            await clientC.set(r29ExpReadKey, winner18c, { prefixes: ['dash:'], ttlMs: 30_000 })
            pause18c.release()
            assert.equal(await p18c, 'winner-18c')
            assert.equal(loader18cCalls, 0)
            assert.deepEqual(clientC.getL1(r29ExpReadKey).value, winner18c)
            assert.deepEqual(JSON.parse(await sharedRedis.get(r29ExpReadRKey)), winner18c)

            // 18d. Valid EXPIRED SWR hit followed by concurrent set() while foreground loader() awaits -> read-time writeSeq blocks overwrite
            const r29ExpFgKey = 'dash:r29_swr_expired_fg_race'
            const r29ExpFgRKey = await clientA.resolveRedisKey(r29ExpFgKey, ['dash:'])
            await clientC.set(
              r29ExpFgKey,
              { v: 'expired-fg-v1', ts: nowR29 - 20_000 },
              { prefixes: ['dash:'], ttlMs: 30_000 },
            )
            let enter18d
            let release18d
            const entered18d = new Promise((r) => {
              enter18d = r
            })
            const gate18d = new Promise((r) => {
              release18d = r
            })
            const p18d = clientC.getOrSetSWR(
              r29ExpFgKey,
              async () => {
                enter18d()
                await gate18d
                return 'expired-fg-loser'
              },
              { prefixes: ['dash:'], ttlMs: 10_000, freshTtlMs: 1_000, now: nowR29 },
            )
            await entered18d
            const winner18d = { v: 'winner-18d', ts: nowR29 }
            await clientC.set(r29ExpFgKey, winner18d, { prefixes: ['dash:'], ttlMs: 30_000 })
            release18d()
            assert.equal(await p18d, 'expired-fg-loser')
            assert.deepEqual(clientC.getL1(r29ExpFgKey).value, winner18d)
            assert.deepEqual(JSON.parse(await sharedRedis.get(r29ExpFgRKey)), winner18d)

            // 18e. L1-only (useL2: false) miss race in getOrLoad and getOrSetSWR (both between read/loader and during loader)
            const origGetDetailed = clientC._getDetailed.bind(clientC)
            try {
              const l1LoadHookKey = 'dash:r29_l1_only_getorload_hook'
              let hookLoadFired = false
              clientC._getDetailed = async (k, o) => {
                const d = await origGetDetailed(k, o)
                if (!hookLoadFired && k === l1LoadHookKey) {
                  hookLoadFired = true
                  clientC._getDetailed = origGetDetailed
                  await clientC.set(l1LoadHookKey, 'winner-l1-load-hook', { useL2: false, ttlMs: 30_000 })
                }
                return d
              }
              let l1LoadHookCalls = 0
              const l1LoadHookRes = await clientC.getOrLoad(
                l1LoadHookKey,
                async () => {
                  l1LoadHookCalls += 1
                  return 'stale-l1-load'
                },
                { useL2: false, prefixes: ['dash:'], ttlMs: 30_000 },
              )
              assert.equal(l1LoadHookRes, 'winner-l1-load-hook')
              assert.equal(l1LoadHookCalls, 0)
              assert.equal(clientC.getL1(l1LoadHookKey).value, 'winner-l1-load-hook')

              const l1SwrHookKey = 'dash:r29_l1_only_swr_hook'
              let hookSwrFired = false
              clientC._getDetailed = async (k, o) => {
                const d = await origGetDetailed(k, o)
                if (!hookSwrFired && k === l1SwrHookKey) {
                  hookSwrFired = true
                  clientC._getDetailed = origGetDetailed
                  await clientC.set(
                    l1SwrHookKey,
                    { v: 'winner-l1-swr-hook', ts: nowR29 },
                    { useL2: false, ttlMs: 30_000 },
                  )
                }
                return d
              }
              let l1SwrHookCalls = 0
              const l1SwrHookRes = await clientC.getOrSetSWR(
                l1SwrHookKey,
                async () => {
                  l1SwrHookCalls += 1
                  return 'stale-l1-swr'
                },
                { useL2: false, prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, now: nowR29 },
              )
              assert.equal(l1SwrHookRes, 'winner-l1-swr-hook')
              assert.equal(l1SwrHookCalls, 0)
              assert.deepEqual(clientC.getL1(l1SwrHookKey).value, { v: 'winner-l1-swr-hook', ts: nowR29 })

              // Concurrent set({ useL2: false }) during awaiting loader() in getOrLoad and getOrSetSWR
              const l1LoadAwaitKey = 'dash:r29_l1_only_getorload_await'
              let enterL1Load
              let releaseL1Load
              const enteredL1Load = new Promise((r) => {
                enterL1Load = r
              })
              const gateL1Load = new Promise((r) => {
                releaseL1Load = r
              })
              const pL1Load = clientC.getOrLoad(
                l1LoadAwaitKey,
                async () => {
                  enterL1Load()
                  await gateL1Load
                  return 'stale-l1-load-await'
                },
                { useL2: false, prefixes: ['dash:'], ttlMs: 30_000 },
              )
              await enteredL1Load
              await clientC.set(l1LoadAwaitKey, 'winner-l1-load-await', { useL2: false, ttlMs: 30_000 })
              releaseL1Load()
              assert.equal(await pL1Load, 'stale-l1-load-await')
              assert.equal(clientC.getL1(l1LoadAwaitKey).value, 'winner-l1-load-await')

              const l1SwrAwaitKey = 'dash:r29_l1_only_swr_await'
              let enterL1Swr
              let releaseL1Swr
              const enteredL1Swr = new Promise((r) => {
                enterL1Swr = r
              })
              const gateL1Swr = new Promise((r) => {
                releaseL1Swr = r
              })
              const pL1Swr = clientC.getOrSetSWR(
                l1SwrAwaitKey,
                async () => {
                  enterL1Swr()
                  await gateL1Swr
                  return 'stale-l1-swr-await'
                },
                { useL2: false, prefixes: ['dash:'], ttlMs: 30_000, freshTtlMs: 1_000, now: nowR29 },
              )
              await enteredL1Swr
              const winnerL1SwrAwait = { v: 'winner-l1-swr-await', ts: nowR29 }
              await clientC.set(l1SwrAwaitKey, winnerL1SwrAwait, { useL2: false, ttlMs: 30_000 })
              releaseL1Swr()
              assert.equal(await pL1Swr, 'stale-l1-swr-await')
              assert.deepEqual(clientC.getL1(l1SwrAwaitKey).value, winnerL1SwrAwait)
            } finally {
              clientC._getDetailed = origGetDetailed
            }

            // 18f. Legitimate malformed SWR envelope present in BOTH L1 and L2 heals without self-blocking
            const malL1L2Key = 'dash:r29_malformed_l1_l2_ctrl'
            const malL1L2RKey = await clientA.resolveRedisKey(malL1L2Key, ['dash:'])
            await clientC.set(malL1L2Key, 'bad-ctrl', { prefixes: ['dash:'], ttlMs: 30_000 })
            assert.equal(clientC.getL1(malL1L2Key).value, 'bad-ctrl')
            const malL1L2Healed = await clientC.getOrSetSWR(malL1L2Key, async () => 'healed-l1-l2', {
              prefixes: ['dash:'],
              ttlMs: 30_000,
              freshTtlMs: 15_000,
            })
            assert.equal(malL1L2Healed, 'healed-l1-l2')
            assert.equal(clientC.getL1(malL1L2Key).value.v, 'healed-l1-l2')
            assert.equal(JSON.parse(await sharedRedis.get(malL1L2RKey)).v, 'healed-l1-l2')

            // 18g. mget() post-heal epoch invalidation, sibling write, and sibling skip guards
            const origDelIfEqR29 = clientC._deleteRedisIfValueEq.bind(clientC)
            try {
              const makePausedDel = () => {
                let release = null
                const arrived = new Promise((resolve) => {
                  clientC._deleteRedisIfValueEq = async (rk, rawVal) => {
                    clientC._deleteRedisIfValueEq = origDelIfEqR29
                    await new Promise((r) => {
                      release = r
                      resolve()
                    })
                    return origDelIfEqR29(rk, rawVal)
                  }
                })
                return { arrived, release: () => release() }
              }

              // Subcase A: epoch advances via invalidate() during heal -> mget() returns null
              const mgInvBad = 'dash:r29_mget_inv_bad'
              const mgInvSib = 'dash:r29_mget_inv_sib'
              const mgInvBadRKey = await clientA.resolveRedisKey(mgInvBad, ['dash:'])
              await sharedRedis.set(mgInvBadRKey, '{broken-a', 'PX', 30_000)
              await clientA.set(mgInvSib, 'old-sibling-a', { prefixes: ['dash:'], ttlMs: 30_000 })
              const p18gA = makePausedDel()
              const mgPromiseA = clientC.mget([mgInvBad, mgInvSib], { prefixes: ['dash:'] })
              await p18gA.arrived
              await clientC.invalidate({ keys: [mgInvSib], prefixes: ['dash:'], broadcast: false })
              p18gA.release()
              assert.equal(await mgPromiseA, null, 'mget must return null when epoch advances during corrupt heal')

              // Subcase B: sibling updated via set() during heal (epoch unchanged, writeSeq advances) -> sibling nulled
              const mgWriteBad = 'dash:r29_mget_write_bad'
              const mgWriteSib = 'dash:r29_mget_write_sib'
              const mgWriteBadRKey = await clientA.resolveRedisKey(mgWriteBad, ['dash:'])
              await sharedRedis.set(mgWriteBadRKey, '{broken-b', 'PX', 30_000)
              await clientA.set(mgWriteSib, 'old-sibling-b', { prefixes: ['dash:'], ttlMs: 30_000 })
              const p18gB = makePausedDel()
              const mgPromiseB = clientC.mget([mgWriteBad, mgWriteSib], { prefixes: ['dash:'] })
              await p18gB.arrived
              await clientC.set(mgWriteSib, 'new-sibling-b', { prefixes: ['dash:'], ttlMs: 30_000 })
              p18gB.release()
              assert.deepEqual(await mgPromiseB, [null, null], 'mget must null sibling written during corrupt heal')

              // Subcase C: sibling marked in _l2SkipKeysUntil during heal -> sibling nulled
              const mgSkipBad = 'dash:r29_mget_skip_bad'
              const mgSkipSib = 'dash:r29_mget_skip_sib'
              const mgSkipBadRKey = await clientA.resolveRedisKey(mgSkipBad, ['dash:'])
              await sharedRedis.set(mgSkipBadRKey, '{broken-c', 'PX', 30_000)
              await clientA.set(mgSkipSib, 'old-sibling-c', { prefixes: ['dash:'], ttlMs: 30_000 })
              const p18gC = makePausedDel()
              const mgPromiseC = clientC.mget([mgSkipBad, mgSkipSib], { prefixes: ['dash:'] })
              await p18gC.arrived
              clientC._l2SkipKeysUntil.set(mgSkipSib, Date.now() + 30_000)
              p18gC.release()
              assert.deepEqual(await mgPromiseC, [null, null], 'mget must null skipped sibling during corrupt heal')
              clientC._l2SkipKeysUntil.delete(mgSkipSib)
            } finally {
              clientC._deleteRedisIfValueEq = origDelIfEqR29
            }

            // 19) Round-30: Overlapping unguarded set() writers (same-instance & cross-replica) converge on winner B in both L1 and Redis
            // 19a. Same-instance write A paused during _readKeyVersionRaw while write B completes -> A aborts before dispatch
            const r30SameVerKey = 'dash:r30_same_readver_race'
            const r30SameVerRKey = await clientA.resolveRedisKey(r30SameVerKey, ['dash:'])
            const origReadVerRawR30 = clientC._readKeyVersionRaw.bind(clientC)
            const origEvalSpyR30 = clientC.redis.eval.bind(clientC.redis)
            let r30EvalDispatchedForA = false
            clientC.redis.eval = async (script, numKeys, ...rest) => {
              if (
                script.includes("redis.call('SET', KEYS[1]") &&
                String(rest[0] || '') === r30SameVerRKey &&
                rest.some((arg) => typeof arg === 'string' && arg.includes('old-A'))
              ) {
                r30EvalDispatchedForA = true
              }
              return origEvalSpyR30(script, numKeys, ...rest)
            }
            let releaseVerPause = null
            const arrivedVerPause = new Promise((resolve) => {
              clientC._readKeyVersionRaw = async (k, extra) => {
                if (k === r30SameVerKey) {
                  clientC._readKeyVersionRaw = origReadVerRawR30
                  const v = await origReadVerRawR30(k, extra)
                  await new Promise((r) => {
                    releaseVerPause = r
                    resolve()
                  })
                  return v
                }
                return origReadVerRawR30(k, extra)
              }
            })
            const p19aA = clientC.set(r30SameVerKey, { v: 'old-A' }, { prefixes: ['dash:'], ttlMs: 30_000 })
            await arrivedVerPause
            const p19aB = await clientC.set(r30SameVerKey, { v: 'winner-B' }, { prefixes: ['dash:'], ttlMs: 30_000 })
            assert.equal(p19aB, true)
            releaseVerPause()
            assert.equal(await p19aA, false, 'superseded same-instance writer A must abort')
            clientC._readKeyVersionRaw = origReadVerRawR30
            clientC.redis.eval = origEvalSpyR30
            assert.equal(r30EvalDispatchedForA, false, 'superseded writer A must not dispatch Redis SET_IF_GEN_LUA')
            assert.deepEqual(clientC.getL1(r30SameVerKey).value, { v: 'winner-B' })
            assert.deepEqual(JSON.parse(await sharedRedis.get(r30SameVerRKey)), { v: 'winner-B' })

            // 19b. Same-instance write A paused right before redis.eval executes while write B completes -> Lua gen mismatch rejects A
            const r30EvalPauseKey = 'dash:r30_same_eval_race'
            const r30EvalPauseRKey = await clientA.resolveRedisKey(r30EvalPauseKey, ['dash:'])
            let releaseEvalPause = null
            const arrivedEvalPause = new Promise((resolve) => {
              clientC.redis.eval = async (script, numKeys, ...rest) => {
                if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === r30EvalPauseRKey) {
                  clientC.redis.eval = origEvalSpyR30
                  await new Promise((r) => {
                    releaseEvalPause = r
                    resolve()
                  })
                }
                return origEvalSpyR30(script, numKeys, ...rest)
              }
            })
            const p19bA = clientC.set(r30EvalPauseKey, { v: 'old-eval-A' }, { prefixes: ['dash:'], ttlMs: 30_000 })
            await arrivedEvalPause
            assert.equal(
              await clientC.set(r30EvalPauseKey, { v: 'winner-eval-B' }, { prefixes: ['dash:'], ttlMs: 30_000 }),
              true,
            )
            releaseEvalPause()
            assert.equal(await p19bA, false)
            clientC.redis.eval = origEvalSpyR30
            assert.deepEqual(clientC.getL1(r30EvalPauseKey).value, { v: 'winner-eval-B' })
            assert.deepEqual(JSON.parse(await sharedRedis.get(r30EvalPauseRKey)), { v: 'winner-eval-B' })

            // 19c. Cross-replica overlapping writes: clientC write A paused during _readKeyVersionRaw while replica clientA write B completes
            const r30XrepKey = 'dash:r30_xrep_set_race'
            const r30XrepRKey = await clientA.resolveRedisKey(r30XrepKey, ['dash:'])
            let releaseXrepPause = null
            const arrivedXrepPause = new Promise((resolve) => {
              clientC._readKeyVersionRaw = async (k, extra) => {
                if (k === r30XrepKey) {
                  clientC._readKeyVersionRaw = origReadVerRawR30
                  const v = await origReadVerRawR30(k, extra)
                  await new Promise((r) => {
                    releaseXrepPause = r
                    resolve()
                  })
                  return v
                }
                return origReadVerRawR30(k, extra)
              }
            })
            const p19cA = clientC.set(r30XrepKey, { v: 'xrep-old-A' }, { prefixes: ['dash:'], ttlMs: 30_000 })
            await arrivedXrepPause
            assert.equal(
              await clientA.set(r30XrepKey, { v: 'xrep-winner-B' }, { prefixes: ['dash:'], ttlMs: 30_000 }),
              true,
            )
            releaseXrepPause()
            assert.equal(
              await p19cA,
              false,
              'cross-replica write A must fail SET_IF_GEN_LUA after replica B bumped key gen',
            )
            clientC._readKeyVersionRaw = origReadVerRawR30
            assert.equal(clientC.getL1(r30XrepKey).hit, false, 'clientC must evict unconfirmed L1 entry A')
            assert.deepEqual(clientA.getL1(r30XrepKey).value, { v: 'xrep-winner-B' })
            assert.deepEqual(JSON.parse(await sharedRedis.get(r30XrepRKey)), { v: 'xrep-winner-B' })
            assert.deepEqual((await clientC.get(r30XrepKey, { prefixes: ['dash:'] })).value, { v: 'xrep-winner-B' })

            // 19d. Two-replica losing CAS never exposes uncommitted value to L1 readers while CAS is pending
            const r31PendKey = 'dash:r31_losing_cas_l1_hidden'
            const r31PendRKey = await clientA.resolveRedisKey(r31PendKey, ['dash:'])
            const origEvalSpyR31 = clientC.redis.eval.bind(clientC.redis)
            let releaseEvalPendR31 = null
            const arrivedEvalPendR31 = new Promise((resolve) => {
              clientC.redis.eval = async (script, numKeys, ...rest) => {
                if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === r31PendRKey) {
                  clientC.redis.eval = origEvalSpyR31
                  await new Promise((r) => {
                    releaseEvalPendR31 = r
                    resolve()
                  })
                }
                return origEvalSpyR31(script, numKeys, ...rest)
              }
            })
            const losingSetP = clientC.set(r31PendKey, { v: 'loser-C' }, { prefixes: ['dash:'], ttlMs: 30_000 })
            await arrivedEvalPendR31
            assert.equal(await clientA.set(r31PendKey, { v: 'winner-A' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
            // While clientC's losing CAS is still pending, clientC must NOT expose 'loser-C' in L1 or get()
            assert.equal(
              clientC.getL1(r31PendKey).hit,
              false,
              'Redis-backed set must not publish uncommitted value to L1 while CAS is pending',
            )
            assert.deepEqual((await clientC.get(r31PendKey, { prefixes: ['dash:'] })).value, { v: 'winner-A' })
            releaseEvalPendR31()
            assert.equal(await losingSetP, false, 'losing replica C CAS must fail gen check')
            assert.deepEqual(JSON.parse(await sharedRedis.get(r31PendRKey)), { v: 'winner-A' })
            assert.deepEqual((await clientC.get(r31PendKey, { prefixes: ['dash:'] })).value, { v: 'winner-A' })

            // 19e. Warm-L1 superseded CAS success evicts stale pre-write L1 entry when newer owner B fails (both completion orders)
            for (const finishAFirst of [false, true]) {
              const warmKey = `dash:r32_warm_l1_race_${finishAFirst ? 'a_first' : 'b_first'}`
              const warmRKey = await clientA.resolveRedisKey(warmKey, ['dash:'])
              assert.equal(await clientC.set(warmKey, { v: 'v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
              assert.deepEqual(clientC.getL1(warmKey).value, { v: 'v0' })

              let evalCallCount = 0
              let releasePreEvalA = null
              let releasePostEvalA = null
              let releasePreEvalB = null
              const arrivedPreEvalA = new Promise((r) => {
                releasePreEvalA = { waitResolve: r }
              })
              const arrivedPostEvalA = new Promise((r) => {
                releasePostEvalA = { waitResolve: r }
              })
              const arrivedPreEvalB = new Promise((r) => {
                releasePreEvalB = { waitResolve: r }
              })
              let resumePreEvalA
              let resumePostEvalA
              let resumePreEvalB
              const origEval19e = clientC.redis.eval.bind(clientC.redis)
              clientC.redis.eval = async (script, numKeys, ...rest) => {
                if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === warmRKey) {
                  evalCallCount += 1
                  if (evalCallCount === 1) {
                    await new Promise((r) => {
                      resumePreEvalA = r
                      releasePreEvalA.waitResolve()
                    })
                    const out = await origEval19e(script, numKeys, ...rest)
                    await new Promise((r) => {
                      resumePostEvalA = r
                      releasePostEvalA.waitResolve()
                    })
                    return out
                  }
                  if (evalCallCount === 2) {
                    clientC.redis.eval = origEval19e
                    await new Promise((r) => {
                      resumePreEvalB = r
                      releasePreEvalB.waitResolve()
                    })
                    return origEval19e(script, numKeys, ...rest)
                  }
                }
                return origEval19e(script, numKeys, ...rest)
              }

              const pWarmA = clientC.set(warmKey, { v: 'vA' }, { prefixes: ['dash:'], ttlMs: 30_000 })
              await arrivedPreEvalA
              const pWarmB = clientC.set(warmKey, { v: 'vB_fail' }, { prefixes: ['dash:'], ttlMs: 30_000 })
              await arrivedPreEvalB
              resumePreEvalA()
              await arrivedPostEvalA

              if (finishAFirst) {
                resumePostEvalA()
                assert.equal(await pWarmA, true, 'writer A succeeded in Redis even after losing ownership')
                assert.equal(
                  clientC.getL1(warmKey).hit,
                  false,
                  'stale v0 L1 must be evicted when superseded A finishes first',
                )
                resumePreEvalB()
                assert.equal(await pWarmB, false, 'writer B CAS must fail gen check')
              } else {
                resumePreEvalB()
                assert.equal(await pWarmB, false, 'writer B CAS must fail gen check')
                resumePostEvalA()
                assert.equal(await pWarmA, true, 'writer A succeeded in Redis even after losing ownership')
              }
              clientC.redis.eval = origEval19e
              assert.equal(clientC.getL1(warmKey).hit, false, 'stale warm L1 entry v0 must be evicted')
              assert.equal(clientC._activeSetOwners.size, 0)
              assert.equal(clientC._activeSetCounts.size, 0)
              assert.deepEqual(JSON.parse(await sharedRedis.get(warmRKey)), { v: 'vA' })
              assert.deepEqual((await clientC.get(warmKey, { prefixes: ['dash:'] })).value, { v: 'vA' })
            }

            // 19f. Warm-L1 superseded CAS success does NOT evict a newer B publication already written to L1
            {
              const presKey = 'dash:r32_warm_l1_preserve_newer'
              const presRKey = await clientA.resolveRedisKey(presKey, ['dash:'])
              assert.equal(await clientC.set(presKey, { v: 'v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
              let releasePostEvalA = null
              const origEval19f = clientC.redis.eval.bind(clientC.redis)
              const arrivedPostEvalA = new Promise((resolve) => {
                clientC.redis.eval = async (script, numKeys, ...rest) => {
                  if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === presRKey) {
                    clientC.redis.eval = origEval19f
                    const out = await origEval19f(script, numKeys, ...rest)
                    await new Promise((r) => {
                      releasePostEvalA = r
                      resolve()
                    })
                    return out
                  }
                  return origEval19f(script, numKeys, ...rest)
                }
              })
              const pPresA = clientC.set(presKey, { v: 'vA' }, { prefixes: ['dash:'], ttlMs: 30_000 })
              await arrivedPostEvalA
              assert.equal(await clientC.set(presKey, { v: 'vB' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
              assert.deepEqual(clientC.getL1(presKey).value, { v: 'vB' })
              releasePostEvalA()
              assert.equal(await pPresA, true)
              assert.deepEqual(
                clientC.getL1(presKey).value,
                { v: 'vB' },
                'older A must not evict newer B L1 publication',
              )
              assert.equal(clientC._activeSetOwners.size, 0)
              assert.equal(clientC._activeSetCounts.size, 0)
            }

            // 19g. Ambiguous Redis eval error (Redis committed, client threw) evicts pre-write warm L1 entry
            //      while preserving any newer local write published before eval settled.
            {
              const ambKey = 'dash:r36_ambiguous_warm_l1'
              const ambRKey = await clientA.resolveRedisKey(ambKey, ['dash:'])
              assert.equal(await clientC.set(ambKey, { v: 'warm_v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
              assert.deepEqual(clientC.getL1(ambKey).value, { v: 'warm_v0' })

              const origEval19g = clientC.redis.eval.bind(clientC.redis)
              clientC.redis.eval = async (script, numKeys, ...rest) => {
                if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === ambRKey) {
                  clientC.redis.eval = origEval19g
                  await origEval19g(script, numKeys, ...rest)
                  throw new Error('simulated lost Redis ack')
                }
                return origEval19g(script, numKeys, ...rest)
              }
              assert.equal(
                await clientC.set(ambKey, { v: 'committed_v1' }, { prefixes: ['dash:'], ttlMs: 30_000 }),
                false,
              )
              assert.equal(
                clientC.getL1(ambKey).hit,
                false,
                'stale warm_v0 L1 entry must be evicted after ambiguous Redis write failure',
              )
              assert.deepEqual((await clientC.get(ambKey, { prefixes: ['dash:'] })).value, { v: 'committed_v1' })

              // Newer concurrent local write must be preserved if ambiguous eval catches afterward.
              const ambNewKey = 'dash:r36_ambiguous_preserve_newer'
              const ambNewRKey = await clientA.resolveRedisKey(ambNewKey, ['dash:'])
              assert.equal(await clientC.set(ambNewKey, { v: 'warm_v0' }, { prefixes: ['dash:'], ttlMs: 30_000 }), true)
              clientC.redis.eval = async (script, numKeys, ...rest) => {
                if (script.includes("redis.call('SET', KEYS[1]") && String(rest[0] || '') === ambNewRKey) {
                  clientC.redis.eval = origEval19g
                  clientC.setL1(ambNewKey, { v: 'newer_local_v2' }, 30_000)
                  throw new Error('simulated lost Redis ack after newer local write')
                }
                return origEval19g(script, numKeys, ...rest)
              }
              assert.equal(
                await clientC.set(ambNewKey, { v: 'stale_v1' }, { prefixes: ['dash:'], ttlMs: 30_000 }),
                false,
              )
              assert.deepEqual(
                clientC.getL1(ambNewKey).value,
                { v: 'newer_local_v2' },
                'ambiguous Redis catch must NOT evict newer local L1 entry',
              )
            }
          } finally {
            sharedRedis.multi = origMulti11iR26
          }
        } finally {
          clientC.redis.publish = origPublish11i
          clientC._readL2WithPttl = origReadL211i
          clientC.redis.set = origRedisSet11i
          clientC._flushPendingPrefixBumpsWithCount = origFlush11i
          clientC.redis.mget = origMget11i
          clientC.redisReady = true
          clientC._cbConsecutiveFailures = 0
          clientC._cbOpenUntil = 0
          clientC._l2SkipKeysUntil.clear()
          clientC._l2SkipAllUntil = 0
          clientC._pendingKeyInvalidations.clear()
          clientC._globalBypassSeq = 0
        }
      } finally {
        clientC._flushPendingPrefixBumpsWithCount = origFlushCount11h
        clientC.redis.eval = origEval11h
        if (origEvalsha11h) clientC.redis.evalsha = origEvalsha11h
        else delete clientC.redis.evalsha
      }
    } finally {
      await clientC.close()
    }
  } finally {
    await clientA.close()
    await clientB.close()
  }
})
