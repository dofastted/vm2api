/**
 * Read-only slot inventory: orphaned resources and dead slots.
 *
 * `buildInventory(snapshot)` is a pure function: it takes everything a collector
 * read (slot files, DB rows, docker listings, Gemini environments, CRAG intent
 * files, egress residue) and returns orphans and dead slots. It never touches the
 * filesystem, the database, docker or the network, so the same checks back the CLI
 * (`scripts/slot-inventory.mjs`) and the panel endpoint.
 *
 * Anything the collector could not read is `null` in the snapshot, and every check
 * that depends on it is reported as skipped instead of turning the gap into orphans.
 *
 * Check ids: A* proxies/egress, B* runtime/files,
 * C* CRAG, D* scheduler/pool state, E* DB mirror, F* slot health, G* images.
 */
import { hasCredentialPresence } from '../oauth/oauth-credentials.mjs'
import { deathLifecycleStatusOf } from './dead-slot-reaper.mjs'
import { parseBoundVmIds } from './proxy-pool.mjs'
import { isHostRuntime, usesHostCodexRuntime } from './runtime-kind.mjs'
import { normalizeVmKind } from './vm-kind.mjs'

export const INVENTORY_VERSION = 2

/** Account-level evidence (design §3.2): everything else terminal is token-level. */
/** Scheduler node types that name a slot; others (api_endpoint, …) live in their own registries. */
const VM_NODE_TYPES = new Set(['claude_vm', 'codex_vm'])

export const CHECKS = Object.freeze({
  A1: '代理绑定指向不存在的槽',
  A2: '本机 egress 容器的代理已无人绑定',
  A2_full: '已删代理留下的 egress 网络 / 运行目录 / iptables / 网桥',
  A3: '未绑定、会被自动分配的代理（出口 IP 可能曾被占用）',
  B1: '容器没有对应的槽记录',
  B2: '槽记录在，运行容器不在（且不是已停机）',
  B3: '槽目录与槽记录不成对',
  C1: 'CRAG 订阅意图 / 延迟释放记录',
  D1: '号池 / 调度状态指向不存在的槽',
  D2: '池成员指向作废或空池',
  D3: '标签 / 测试计划 / 活动指针指向不存在的槽',
  E1: '数据库 vms 行与槽文件不一致',
  F1: '半成品槽',
  F2: '死号与长期不可用的槽',
  F3: '已停机槽的 egress 仍在跑',
  G1: '节点上没有容器引用的镜像',
})

/** Checks that need in-process state the read-only inventory cannot see. */
export const NOT_COVERED = Object.freeze({
  B4: 'force 删槽留在节点上的残留要等退役流水线记录 deferred_remote 后才能单独列出（现在归入 B1）',
  C2: 'watchdog / kernelFaults 只在控制面进程内存里，需要进程内接口',
  E2: 'Rust 调度器没有列节点的接口（engine.rs 只增不删），等 forget-node 接口',
  F4: 'Gemini 换代理清封要看事件流，盘点只列当前状态',
})

const HOUR = 3600_000
const DAY = 24 * HOUR

const str = (v) => (v == null ? '' : String(v))
const truthy = (v) => v === true || v === 1 || v === '1' || v === 't'
const ms = (v) => {
  if (v == null || v === '') return null
  if (typeof v === 'number') return v > 1e12 ? v : v * 1000
  if (/^\d+$/.test(v)) return ms(Number(v)) // BIGINT columns come back from pg as strings
  const t = Date.parse(v)
  return Number.isFinite(t) ? t : null
}

export function vmProvider(vm) {
  return normalizeVmKind(vm).platform
}

function vmEmail(vm) {
  return vm?.claude?.email || vm?.codex?.email || vm?.email || null
}

function vmHasCredential(vm) {
  return hasCredentialPresence(vm?.claude || {}) || hasCredentialPresence(vm?.codex || {}) || Boolean(vm?.has_token)
}

/** Host Codex and host runtimes run no container of their own. */
function hasContainer(vm) {
  return !isHostRuntime(vm) && !usesHostCodexRuntime(vm)
}

function isStoppedOnPurpose(vm) {
  const status = str(vm?.status).toLowerCase()
  return (
    ['stopped', 'disabled'].includes(status) || vm?.runtime?.stopped === true || vm?.auto_stop?.state === 'completed'
  )
}

/** One classification for Claude, Codex and Gemini (design §3.1). */
function deathClass(provider, reason, { autoStopped = false, since = null, now, extra = null } = {}) {
  const ended = reason ? deathLifecycleStatusOf(provider, reason) : null
  if (ended) return ended === 'banned' ? 'dead_account' : 'dead_token'
  if (autoStopped) return 'auto_stopped'
  if (extra) return extra
  if (reason && since != null && now - since > DAY) return 'unknown_unschedulable_24h'
  return null
}

function slotSummary(vm, extra = {}) {
  return {
    id: vm.id,
    slot_code: vm.slot_code || null,
    email: vmEmail(vm),
    status: vm.status || null,
    node: vm.node_id || 'local',
    owner_user_id: vm.owner_user_id || null,
    note: vm.note || null,
    ...extra,
  }
}

/** Docker lists images by full id, containers by name, short id or full id: compare on the bare hex. */
const imageKey = (v) => str(v).replace(/^sha256:/, '')

/**
 * @param {object} s snapshot (see scripts/slot-inventory.mjs collectSnapshot)
 * @param {{ now?: number }} [opts]
 */
export function buildInventory(s, { now = Date.now() } = {}) {
  const items = []
  const coverage = {}
  const add = (check, id, detail = {}) => items.push({ check, id: id == null ? null : String(id), ...detail })
  const mark = (check, value) => {
    if (!(check in coverage)) coverage[check] = value
  }
  const skip = (checks, why) => checks.forEach((c) => mark(c, `skipped: ${why}`))

  const vms = Array.isArray(s.vms) ? s.vms : []
  const vmById = new Map(vms.map((v) => [v.id, v]))
  const geminiEnvs = Array.isArray(s.gemini?.environments) ? s.gemini.environments : null
  const geminiIds = new Set((geminiEnvs || []).map((e) => e.id))
  /** true / false, or null when the id is Gemini-shaped and the Gemini list was not read. */
  const known = (id, provider = null) => {
    if (vmById.has(id) || geminiIds.has(id)) return true
    const gemini = provider === 'gemini' || str(id).startsWith('gemini')
    return gemini && geminiEnvs === null ? null : false
  }
  const db = s.db || null
  const table = (name) => (db && Array.isArray(db[name]) ? db[name] : null)
  const proxies = table('proxies')

  // ---- A1 / A3 proxies
  const boundBy = new Map() // proxy id -> vm ids
  if (proxies) {
    mark('A1', 'ok')
    mark('A3', 'ok')
    for (const p of proxies) {
      if (p.deleted_at) continue
      const ids = parseBoundVmIds(p.bound_vm_id)
      boundBy.set(p.id, ids)
      const missing = ids.filter((id) => known(id) === false)
      if (missing.length) {
        add('A1', p.id, {
          missing_vm_ids: missing,
          still_bound: ids.filter((id) => !missing.includes(id)),
          label: p.label || null,
          exit_ip: p.geo_ip || null,
        })
      }
      if (!ids.length && truthy(p.enabled) && str(p.status) !== 'dead' && !p.retired_for) {
        add('A3', p.id, {
          owner_user_id: p.owner_user_id || null,
          platform_pool: !p.owner_user_id,
          exit_ip: p.geo_ip || null,
          label: p.label || null,
          status: p.status || null,
        })
      }
    }
  } else skip(['A1', 'A3'], 'proxies not read')

  // ---- A2_full egress residue of deleted proxies (egress-residue scanResidue)
  if (s.egressResidue) {
    const r = s.egressResidue
    mark('A2_full', r.unavailable?.length ? `partial: unreadable ${r.unavailable.join(',')}` : 'ok')
    for (const it of r.items || [])
      add('A2_full', it.name || it.key || null, { kind: it.kind, reason: it.reason || null })
  } else skip(['A2_full'], 'egress residue not scanned')

  // ---- containers: B1 / B2 / A2 / F3 / G1
  const hosts = Array.isArray(s.hosts) ? s.hosts : null
  if (hosts) {
    mark('B1', 'ok')
    mark('B2', 'ok')
    mark('F3', 'ok')
    mark('G1', 'ok')
    if (proxies) mark('A2', 'ok')
    else skip(['A2'], 'proxies not read')
    const slotContainers = new Map() // vm id -> [{host, name, state}]
    for (const h of hosts) {
      if (h.error) {
        add('B1', null, { host: h.id, error: `无法读取: ${h.error}` })
        continue
      }
      for (const c of h.containers || []) {
        const vmId = c.labels?.['kin.vm.id'] || null
        const egressVm = c.labels?.['kin.egress.vm'] || null
        const egressProxy = c.labels?.['kin.egress.proxy'] || null
        if (vmId) {
          if (!slotContainers.has(vmId)) slotContainers.set(vmId, [])
          slotContainers.get(vmId).push({ host: h.id, name: c.name, state: c.state })
          if (known(vmId) === false)
            add('B1', vmId, { host: h.id, container: c.name, state: c.state, role: 'slot', image: c.image })
        } else if (egressVm) {
          if (known(egressVm) === false)
            add('B1', egressVm, { host: h.id, container: c.name, state: c.state, role: 'egress' })
          else {
            const vm = vmById.get(egressVm)
            if (vm && isStoppedOnPurpose(vm) && str(c.state) === 'running')
              add('F3', egressVm, { host: h.id, container: c.name })
          }
        } else if (egressProxy && proxies) {
          const ids = boundBy.get(egressProxy)
          if (ids === undefined)
            add('A2', egressProxy, { host: h.id, container: c.name, state: c.state, reason: '代理行不存在' })
          else if (!ids.length)
            add('A2', egressProxy, { host: h.id, container: c.name, state: c.state, reason: '代理无人绑定' })
          else if (str(c.state) === 'running') {
            const live = ids.map((id) => vmById.get(id)).filter(Boolean)
            if (live.length && live.every(isStoppedOnPurpose))
              add('F3', egressProxy, { host: h.id, container: c.name, vm_ids: ids })
          }
        }
      }
    }
    const hostIds = new Set(hosts.filter((h) => !h.error).map((h) => h.id))
    for (const vm of vms) {
      if (!hasContainer(vm) || isStoppedOnPurpose(vm)) continue
      const host = vm.node_id || 'local'
      if (!hostIds.has(host)) continue
      const found = (slotContainers.get(vm.id) || []).filter((c) => c.host === host)
      if (!found.length) add('B2', vm.id, slotSummary(vm, { expected_host: host }))
    }
    // G1 images: kin images no container on that host uses, other than the base images new slots build from.
    const baseImages = new Set(s.baseImages || [])
    for (const h of hosts) {
      if (h.error || !Array.isArray(h.images)) continue
      const used = new Set((h.containers || []).flatMap((c) => [c.image, imageKey(c.image_id)]).filter(Boolean))
      for (const img of h.images) {
        const tags = img.tags || []
        if (!tags.some((t) => /kin|vm2api|crag/i.test(t))) continue
        if (used.has(imageKey(img.id)) || tags.some((t) => used.has(t) || baseImages.has(t))) continue
        add('G1', img.id, {
          host: h.id,
          kind: tags.some((t) => /\/vm2api:/.test(t)) ? 'control_plane' : 'slot',
          ref: tags[0] || null,
          bytes: img.bytes ?? null,
          created: img.created || null,
        })
      }
    }
  } else skip(['A2', 'B1', 'B2', 'F3', 'G1'], 'no docker listing')

  // ---- B3 slot dirs vs records (the collector already drops reserved names)
  if (Array.isArray(s.vmDirs)) {
    mark('B3', 'ok')
    const dirs = new Set(s.vmDirs)
    for (const d of dirs) if (!vmById.has(d)) add('B3', d, { kind: 'dir_without_record' })
    for (const vm of vms) if (!dirs.has(vm.id)) add('B3', vm.id, { kind: 'record_without_dir', ...slotSummary(vm) })
    for (const c of s.chatFiles || []) if (!vmById.has(c)) add('B3', c, { kind: 'chat_without_record' })
  } else skip(['B3'], 'no vm dir listing')

  // ---- C1 CRAG intents
  if (s.crag) {
    mark('C1', 'ok')
    for (const [scope, st] of Object.entries(s.crag)) {
      if (!st) continue
      if (st.roster_intent)
        add('C1', st.roster_intent.vm_id || null, {
          scope,
          kind: 'roster_intent',
          blocks_host: true,
          intent: st.roster_intent,
        })
      if (st.redeem_intent) add('C1', null, { scope, kind: 'redeem_intent', blocks_host: true })
      if (st.sync_pending) add('C1', null, { scope, kind: 'sync_pending', blocks_host: true })
      for (const d of st.deferred_releases || [])
        add('C1', d.vm_id || null, {
          scope,
          kind: 'deferred_release',
          slot_exists: known(d.vm_id, scope === 'gemini' ? 'gemini' : null),
          entry: d,
        })
    }
  } else skip(['C1'], 'no crag files')

  // ---- D1 / D2 / E1 scheduler + pool state + DB mirror
  if (db) {
    const unread = (names) => names.filter((n) => table(n) === null)
    /** Slot-typed node ids are checked; Gemini only when its list was read; other types are not slots. */
    const nodeKnown = (type, id) => {
      if (VM_NODE_TYPES.has(type)) return vmById.has(id)
      if (type === 'gemini_env') return geminiEnvs === null || geminiIds.has(id) || geminiIds.has(`gemini-${id}`)
      return true
    }
    const node = (r, extra) => !nodeKnown(r.node_type, r.node_id) && [r.node_id, { node_type: r.node_type, ...extra }]
    /** table → row → [slot id, extra, label] when the row points at a slot that is gone. Expired sticky rows are filtered in SQL. */
    const d1Rules = {
      vm_pool_members: (r) => !vmById.has(r.vm_id) && [r.vm_id, { pool_id: r.pool_id }],
      scheduler_pool_members: (r) => node(r, { pool_id: r.pool_id }),
      scheduler_node_penalties: (r) => node(r),
      scheduler_sticky_bindings: (r) => node(r),
      sticky_sessions: (r) => r.vm_id && !vmById.has(r.vm_id) && [r.vm_id],
      accounts: (r) => r.vm_id && known(r.vm_id) === false && [r.vm_id, { last_used_at: r.last_used_at || null }],
      account_runtime: (r) => r.vm_id && known(r.vm_id) === false && [r.vm_id],
      slot_identities: (r) => {
        if (!truthy(r.active)) return null
        const raw = r.raw_id || r.slot_id
        const provider = str(r.provider) === 'gemini' ? 'gemini' : null
        const states = [raw, r.slot_id, str(r.slot_id).replace(/^gemini:/, '')].map((id) => known(id, provider))
        if (states.includes(true) || states.includes(null)) return null
        return [raw, { provider: r.provider, slot_code: r.slot_code }, 'slot_identities(active)']
      },
    }
    const d1Tables = Object.keys(d1Rules)
    const d1Missing = unread(d1Tables)
    mark('D1', d1Missing.length ? `partial: unread ${d1Missing.join(',')}` : 'ok')
    const tally = new Map()
    for (const [tbl, rule] of Object.entries(d1Rules)) {
      for (const r of table(tbl) || []) {
        const hit = rule(r)
        if (!hit) continue
        const [id, extra, label = tbl] = hit
        const key = `${label}:${id}`
        if (!tally.has(key)) tally.set(key, { table: label, id, rows: 0, ...extra })
        tally.get(key).rows++
      }
    }
    for (const t of tally.values()) add('D1', t.id, t)

    const d2Missing = unread(['vm_pools', 'scheduler_pools', 'vm_pool_members', 'scheduler_pool_members'])
    if (d2Missing.length) skip(['D2'], `unread ${d2Missing.join(',')}`)
    else {
      mark('D2', 'ok')
      const memberCount = new Map()
      // Only members that still exist count: a pool holding nothing but orphans is empty.
      for (const r of table('vm_pool_members'))
        if (vmById.has(r.vm_id)) memberCount.set(r.pool_id, (memberCount.get(r.pool_id) || 0) + 1)
      for (const r of table('scheduler_pool_members'))
        if (nodeKnown(r.node_type, r.node_id)) memberCount.set(r.pool_id, (memberCount.get(r.pool_id) || 0) + 1)
      const anyMember = new Set([...table('vm_pool_members'), ...table('scheduler_pool_members')].map((r) => r.pool_id))
      const pools = new Map([...table('vm_pools'), ...table('scheduler_pools')].map((p) => [p.id, p]))
      const boundPools = new Set((table('api_key_pool_bindings') || []).map((b) => b.pool_id))
      for (const p of pools.values()) {
        const n = memberCount.get(p.id) || 0
        const enabled = !(p.enabled === false || p.enabled === 0 || p.enabled === '0')
        if (!n || !enabled)
          add('D2', p.id, {
            name: p.name || null,
            members: n,
            orphan_members: anyMember.has(p.id) && !n,
            enabled,
            api_key_bound: boundPools.has(p.id),
          })
      }
      for (const poolId of anyMember)
        if (!pools.has(poolId)) add('D2', poolId, { members: memberCount.get(poolId) || 0, kind: 'pool_missing' })
    }

    if (table('vms')) {
      mark('E1', 'ok')
      const dbIds = new Set(table('vms').map((r) => r.id))
      for (const r of table('vms'))
        if (!vmById.has(r.id))
          add('E1', r.id, {
            kind: 'db_row_without_file',
            status: r.status || null,
            email: r.email || null,
            risk: '重启 reconcile 会把它复活',
          })
      for (const vm of vms) if (!dbIds.has(vm.id)) add('E1', vm.id, { kind: 'file_without_db_row' })
    } else skip(['E1'], 'vms not read')
  } else skip(['D1', 'D2', 'E1'], 'no db')

  // ---- D3 tags / test schedule / active pointer
  if (db && db.settings) {
    mark('D3', 'ok')
    for (const key of Object.keys(s.supplierTags || {})) {
      const m = /^(vm|gemini):(.+)$/.exec(key)
      if (!m) continue
      const [, kind, id] = m
      if (kind === 'vm' ? !vmById.has(id) : geminiEnvs !== null && !geminiIds.has(id))
        add('D3', id, { kind: `supplier_tag:${kind}`, supplier: s.supplierTags[key], supplier_owned: true })
    }
    for (const id of s.testSchedules || []) if (!vmById.has(id)) add('D3', id, { kind: 'test_schedule' })
    for (const [where, id] of Object.entries(s.activeVm || {}))
      if (id && !vmById.has(id)) add('D3', id, { kind: `active_vm:${where}` })
    for (const [id, pref] of Object.entries(s.gemini?.prefs || {})) {
      if (geminiEnvs !== null && !geminiIds.has(id) && pref && Object.keys(pref).length)
        add('D3', id, { kind: 'gemini_slot_prefs' })
    }
  } else skip(['D3'], 'settings not read')

  // ---- F1 / F2 slot health
  const dead = []
  mark('F1', 'ok')
  mark('F2', 'ok')
  const lastUsed = new Map(
    (table('accounts') || []).filter((a) => a.vm_id).map((a) => [a.vm_id, a.last_used_at || null]),
  )
  const poolsOf = new Map()
  for (const r of table('vm_pool_members') || []) {
    if (!poolsOf.has(r.vm_id)) poolsOf.set(r.vm_id, [])
    poolsOf.get(r.vm_id).push(r.pool_id)
  }
  // Claude/Codex slots and Gemini environments go through one classification.
  const health = vms.map((vm) => ({
    base: slotSummary(vm, {
      provider: vmProvider(vm),
      pools: poolsOf.get(vm.id) || [],
      proxy_id: vm.proxy?.id || vm.proxy_id || null,
      last_used_at: lastUsed.get(vm.id) || null,
      supplier: s.supplierTags?.[`vm:${vm.id}`] || null,
    }),
    vm,
    reason: str(vm.unschedulable?.reason) || null,
    since: ms(vm.unschedulable?.at) ?? ms(vm.auto_stop?.detected_at),
    autoStopped: vm.auto_stop?.state === 'completed',
    extra: {
      refresh_error: str(vm.claude?.refresh_error || vm.refresh_error) || null,
      auto_stop: vm.auto_stop?.state || null,
      schedule_off: vm.schedule_off === true,
    },
  }))
  if (!geminiEnvs) mark('F2_gemini', 'skipped: gemini environments not read')
  for (const e of geminiEnvs || []) {
    const pref = s.gemini?.prefs?.[e.id] || {}
    const accountState = str(e.account?.state) || null
    health.push({
      base: {
        ...slotSummary(e, { provider: 'gemini', proxy_id: e.proxy_id || null }),
        // The host list nests these; same fallbacks as the panel's Gemini view.
        email: e.email || e.account?.email || e.account?.principal_email || null,
        slot_code: pref.slot_code || e.slot_code || null,
      },
      reason: str(pref.unschedulable?.reason || e.unschedulable_reason || e.unschedulable?.reason) || null,
      since: ms(pref.unschedulable?.at) ?? ms(e.updated_at),
      autoStopped: (e.auto_stop || pref.auto_stop)?.state === 'completed',
      other: str(e.status) === 'disabled' && accountState === 'error' ? 'disabled_account_error' : null,
      extra: { supplier: s.supplierTags?.[`gemini:${e.id}`] || null, account_state: accountState },
    })
  }
  for (const h of health) {
    const { base, vm, reason, since } = h
    const created = vm ? ms(vm.created_at) : null
    const stale = created != null && now - created > 2 * HOUR
    if (vm && stale && !vmHasCredential(vm)) {
      add('F1', vm.id, { ...base, kind: 'no_credential', age_hours: Math.round((now - created) / HOUR) })
      continue
    }
    if (vm && stale && base.provider === 'anthropic' && !base.proxy_id) {
      add('F1', vm.id, { ...base, kind: 'no_proxy', age_hours: Math.round((now - created) / HOUR) })
    }
    const cls = deathClass(base.provider, reason, { autoStopped: h.autoStopped, since, now, extra: h.other })
    if (!cls) continue
    const entry = {
      ...base,
      ...h.extra,
      class: cls,
      reason,
      since: since ? new Date(since).toISOString() : null,
      days: since ? Math.round(((now - since) / DAY) * 10) / 10 : null,
    }
    dead.push(entry)
    add('F2', base.id, entry)
  }

  const summary = {}
  for (const it of items) summary[it.check] = (summary[it.check] || 0) + 1
  const deadByClass = {}
  for (const d of dead) {
    const k = `${d.provider}:${d.class}`
    deadByClass[k] = (deadByClass[k] || 0) + 1
  }
  return {
    version: INVENTORY_VERSION,
    generated_at: new Date(now).toISOString(),
    totals: {
      vms: vms.length,
      gemini_environments: geminiEnvs ? geminiEnvs.length : null,
      proxies: proxies ? proxies.length : null,
      hosts: hosts
        ? hosts.map((h) => ({ id: h.id, containers: h.containers?.length ?? null, error: h.error || null }))
        : null,
    },
    coverage,
    not_covered: NOT_COVERED,
    summary,
    dead_by_class: deadByClass,
    items,
    dead,
  }
}

/** Markdown for operators: counts, then up to `sample` rows per check. */
export function renderInventoryMarkdown(report, { sample = 5 } = {}) {
  const lines = []
  lines.push(`# 槽位盘点（只读）${report.generated_at}`)
  lines.push('')
  const t = report.totals
  lines.push(`Claude/Codex 槽 ${t.vms}；Gemini 环境 ${t.gemini_environments ?? '未读'}；代理 ${t.proxies ?? '未读'}`)
  if (t.hosts)
    lines.push(`主机：${t.hosts.map((h) => `${h.id}(${h.error ? '读取失败' : `${h.containers} 容器`})`).join('，')}`)
  lines.push('')
  lines.push('| 检查 | 含义 | 数量 | 覆盖 |')
  lines.push('|---|---|---|---|')
  for (const [k, title] of Object.entries(CHECKS))
    lines.push(`| ${k} | ${title} | ${report.summary[k] || 0} | ${report.coverage[k] || '—'} |`)
  lines.push('')
  lines.push(
    '死号分类：' +
      (Object.entries(report.dead_by_class)
        .map(([k, v]) => `${k}=${v}`)
        .join('，') || '无'),
  )
  lines.push('')
  for (const k of Object.keys(CHECKS)) {
    const rows = report.items.filter((i) => i.check === k)
    if (!rows.length) continue
    lines.push(`## ${k} ${CHECKS[k]}（${rows.length}）`)
    for (const r of rows.slice(0, sample)) {
      const { check, ...rest } = r
      lines.push('- `' + JSON.stringify(rest).slice(0, 400) + '`')
    }
    if (rows.length > sample) lines.push(`- ……另有 ${rows.length - sample} 条`)
    lines.push('')
  }
  lines.push('## 未覆盖')
  for (const [k, v] of Object.entries(report.not_covered)) lines.push(`- ${k}：${v}`)
  return lines.join('\n')
}
