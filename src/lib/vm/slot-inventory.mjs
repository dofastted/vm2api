/**
 * Read-only slot inventory: orphaned resources and dead slots.
 *
 * `buildInventory(snapshot)` is a pure function: it takes everything a collector
 * read (slot files, DB rows, docker listings, Gemini environments, CRAG intent
 * files) and returns orphans and dead slots. It never touches the filesystem,
 * the database, docker or the network, so the same checks back the CLI
 * (`scripts/slot-inventory.mjs`) and the panel endpoint.
 *
 * Check ids: A* proxies/egress, B* runtime/files,
 * C* CRAG, D* scheduler/pool state, E* DB mirror, F* slot health, G* images.
 */

export const INVENTORY_VERSION = 1

/** Terminal death reasons, mirrored from dead-slot-reaper TERMINAL_DEATH_REASONS. */
export const TERMINAL_REASONS = Object.freeze({
  anthropic: new Set(['oauth_revoked', 'oauth_invalid_grant', 'organization_disabled', 'oauth_no_refresh']),
  openai: new Set(['oauth_revoked', 'organization_disabled']),
  gemini: new Set(['reauth_required', 'account_suspended', 'account_tos_disabled', 'permanent_ban']),
})

/** Account-level evidence (design §3.2): everything else terminal is token-level. */
const ACCOUNT_LEVEL = new Set(['organization_disabled', 'account_suspended', 'account_tos_disabled', 'permanent_ban'])

export const CHECKS = Object.freeze({
  A1: '代理绑定指向不存在的槽',
  A2: '本机 egress 容器的代理已无人绑定',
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
  A2_full: 'iptables / bridge / 运行目录残留：另跑 `node scripts/egress-maintenance.mjs verify`',
  B4: 'force 删槽留在节点上的残留要等退役流水线记录 deferred_remote 后才能单独列出（现在归入 B1）',
  C2: 'watchdog / kernelFaults 只在控制面进程内存里，需要进程内接口',
  E2: 'Rust 调度器没有列节点的接口（engine.rs 只增不删），等 forget-node 接口',
  F4: 'Gemini 换代理清封要看事件流，盘点只列当前状态',
  H1: '归档目录还没有',
})

/** Names under vms/ that are not slots (vm-file RESERVED_VM_IDS + the shared codex run dir). */
const RESERVED_NAMES = new Set(['active', 'create', 'create-options', 'import', 'package', 'run'])

const HOUR = 3600_000
const DAY = 24 * HOUR

const str = (v) => (v == null ? '' : String(v))
const ms = (v) => {
  if (v == null || v === '') return null
  if (typeof v === 'number') return v > 1e12 ? v : v * 1000
  const t = Date.parse(v)
  return Number.isFinite(t) ? t : null
}

/** docker's human size ("1.59GB", "512MB") → bytes; null when unparseable. */
export function parseSize(v) {
  const m = /^([\d.]+)\s*([kmgt]?b)$/i.exec(str(v).trim())
  if (!m) return null
  const mult = { b: 1, kb: 1e3, mb: 1e6, gb: 1e9, tb: 1e12 }[m[2].toLowerCase()]
  return Math.round(Number(m[1]) * mult)
}

/** `proxies.bound_vm_id` is a single id or a JSON array of ids. */
export function parseBoundIds(raw) {
  if (raw == null) return []
  if (Array.isArray(raw)) return raw.map(str).filter(Boolean)
  const s = String(raw).trim()
  if (!s) return []
  if (s.startsWith('[')) {
    try {
      const arr = JSON.parse(s)
      return Array.isArray(arr) ? arr.map(str).filter(Boolean) : []
    } catch {
      return []
    }
  }
  return [s]
}

export function vmProvider(vm) {
  const kind = str(vm?.kind || vm?.platform || vm?.provider).toLowerCase()
  if (kind === 'codex' || kind === 'openai' || vm?.codex) return 'openai'
  return 'anthropic'
}

function vmEmail(vm) {
  return vm?.claude?.email || vm?.codex?.email || vm?.email || null
}

function vmHasCredential(vm) {
  const c = vm?.claude || vm?.codex || {}
  return Boolean(c.has_access || c.has_refresh || vm?.has_token || vm?.has_refresh)
}

/** Runtimes with no docker container of their own (host codex, macOS native). */
function hasContainer(vm) {
  const type = str(vm?.runtime?.type || vm?.runtime_type).toLowerCase()
  return !['host', 'native', 'macos', 'host-codex'].includes(type)
}

function isStoppedOnPurpose(vm) {
  const status = str(vm?.status).toLowerCase()
  return (
    ['stopped', 'disabled'].includes(status) || vm?.runtime?.stopped === true || vm?.auto_stop?.state === 'completed'
  )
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

  const vms = Array.isArray(s.vms) ? s.vms : []
  const vmById = new Map(vms.map((v) => [v.id, v]))
  const geminiEnvs = Array.isArray(s.gemini?.environments) ? s.gemini.environments : null
  const geminiIds = new Set((geminiEnvs || []).map((e) => e.id))
  const known = (id) => vmById.has(id) || geminiIds.has(id)
  const has = (key) => s[key] !== undefined && s[key] !== null
  const skip = (checks, why) => checks.forEach((c) => mark(c, `skipped: ${why}`))

  // ---- A1 / A3 / F3 proxies
  const boundBy = new Map() // proxy id -> vm ids
  if (has('proxies')) {
    mark('A1', 'ok')
    mark('A3', 'ok')
    for (const p of s.proxies) {
      if (p.deleted_at) continue
      const ids = parseBoundIds(p.bound_vm_id)
      boundBy.set(p.id, ids)
      const missing = ids.filter((id) => !known(id) && !(geminiEnvs === null && id.startsWith('gemini-')))
      if (missing.length) {
        add('A1', p.id, {
          missing_vm_ids: missing,
          still_bound: ids.filter((id) => !missing.includes(id)),
          label: p.label || null,
          exit_ip: p.geo_ip || null,
        })
      }
      const enabled = p.enabled === true || p.enabled === 1 || p.enabled === '1'
      if (!ids.length && enabled && str(p.status) !== 'dead' && !p.retired_for) {
        add('A3', p.id, {
          owner_user_id: p.owner_user_id || null,
          platform_pool: !p.owner_user_id,
          exit_ip: p.geo_ip || null,
          label: p.label || null,
          status: p.status || null,
        })
      }
    }
  } else skip(['A1', 'A3'], 'no proxies')

  // ---- containers: B1 / B2 / A2 / F3 / G1
  const hosts = Array.isArray(s.hosts) ? s.hosts : null
  if (hosts) {
    mark('B1', 'ok')
    mark('B2', 'ok')
    mark('A2', 'ok')
    mark('F3', 'ok')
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
          if (!known(vmId))
            add('B1', vmId, { host: h.id, container: c.name, state: c.state, role: 'slot', image: c.image })
        } else if (egressVm) {
          if (!known(egressVm)) add('B1', egressVm, { host: h.id, container: c.name, state: c.state, role: 'egress' })
          else {
            const vm = vmById.get(egressVm)
            if (vm && isStoppedOnPurpose(vm) && str(c.state) === 'running')
              add('F3', egressVm, { host: h.id, container: c.name })
          }
        } else if (egressProxy && has('proxies')) {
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
    // G1 images: only kin images no container on that host references.
    mark('G1', 'ok')
    for (const h of hosts) {
      if (h.error || !Array.isArray(h.images)) continue
      const used = new Set((h.containers || []).flatMap((c) => [c.image, c.image_id]).filter(Boolean))
      for (const img of h.images) {
        const ref = img.repository && img.tag ? `${img.repository}:${img.tag}` : null
        if (!/kin|vm2api|crag/i.test(str(img.repository))) continue
        if (used.has(img.id) || (ref && used.has(ref))) continue
        add('G1', img.id, {
          host: h.id,
          kind: /\/vm2api[:@]|\/vm2api$/.test(str(img.repository)) ? 'control_plane' : 'slot',
          ref,
          size: img.size || null,
          bytes: parseSize(img.size),
          created: img.created || null,
        })
      }
    }
  } else skip(['A2', 'B1', 'B2', 'F3', 'G1'], 'no docker listing')

  // ---- B3 slot dirs vs records
  if (Array.isArray(s.vmDirs)) {
    mark('B3', 'ok')
    const dirs = new Set(s.vmDirs)
    for (const d of dirs) if (!vmById.has(d) && !RESERVED_NAMES.has(d)) add('B3', d, { kind: 'dir_without_record' })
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
        add('C1', d.vm_id || null, { scope, kind: 'deferred_release', slot_exists: known(d.vm_id), entry: d })
    }
  } else skip(['C1'], 'no crag files')

  // ---- D1 / D2 scheduler + pool state
  if (s.db) {
    mark('D1', 'ok')
    mark('D2', 'ok')
    mark('E1', 'ok')
    const d = s.db
    const nodeKnown = (type, id) =>
      type === 'gemini_env' ? geminiEnvs === null || geminiIds.has(id) || geminiIds.has(`gemini-${id}`) : vmById.has(id)
    const tally = new Map()
    const bump = (table, id, extra) => {
      const key = `${table}:${id}`
      if (!tally.has(key)) tally.set(key, { table, id, rows: 0, ...extra })
      tally.get(key).rows++
    }
    for (const r of d.vm_pool_members || [])
      if (!vmById.has(r.vm_id)) bump('vm_pool_members', r.vm_id, { pool_id: r.pool_id })
    for (const r of d.scheduler_pool_members || [])
      if (!nodeKnown(r.node_type, r.node_id))
        bump('scheduler_pool_members', r.node_id, { node_type: r.node_type, pool_id: r.pool_id })
    for (const r of d.scheduler_node_penalties || [])
      if (!nodeKnown(r.node_type, r.node_id)) bump('scheduler_node_penalties', r.node_id, { node_type: r.node_type })
    for (const r of d.scheduler_sticky_bindings || [])
      if (!nodeKnown(r.node_type, r.node_id)) bump('scheduler_sticky_bindings', r.node_id, { node_type: r.node_type })
    for (const r of d.sticky_sessions || []) if (r.vm_id && !vmById.has(r.vm_id)) bump('sticky_sessions', r.vm_id)
    for (const r of d.accounts || [])
      if (r.vm_id && !known(r.vm_id)) bump('accounts', r.vm_id, { last_used_at: r.last_used_at || null })
    for (const r of d.account_runtime || []) if (r.vm_id && !known(r.vm_id)) bump('account_runtime', r.vm_id)
    for (const r of d.slot_identities || []) {
      const active = r.active === true || r.active === 1 || r.active === '1'
      const raw = r.raw_id || r.slot_id
      if (active && !known(raw) && !known(r.slot_id) && !known(str(r.slot_id).replace(/^gemini:/, '')))
        bump('slot_identities(active)', raw, { provider: r.provider, slot_code: r.slot_code })
    }
    for (const t of tally.values()) add('D1', t.id, t)

    const memberCount = new Map()
    // Only members that still exist count: a pool holding nothing but orphans is empty.
    for (const r of d.vm_pool_members || [])
      if (vmById.has(r.vm_id)) memberCount.set(r.pool_id, (memberCount.get(r.pool_id) || 0) + 1)
    for (const r of d.scheduler_pool_members || [])
      if (nodeKnown(r.node_type, r.node_id)) memberCount.set(r.pool_id, (memberCount.get(r.pool_id) || 0) + 1)
    const anyMember = new Set([...(d.vm_pool_members || []), ...(d.scheduler_pool_members || [])].map((r) => r.pool_id))
    const pools = new Map()
    for (const p of [...(d.vm_pools || []), ...(d.scheduler_pools || [])]) pools.set(p.id, p)
    const boundPools = new Set((d.api_key_pool_bindings || []).map((b) => b.pool_id))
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

    // E1 DB mirror vs files
    const dbIds = new Set((d.vms || []).map((r) => r.id))
    for (const r of d.vms || [])
      if (!vmById.has(r.id))
        add('E1', r.id, {
          kind: 'db_row_without_file',
          status: r.status || null,
          email: r.email || null,
          risk: '重启 reconcile 会把它复活',
        })
    for (const vm of vms) if (!dbIds.has(vm.id)) add('E1', vm.id, { kind: 'file_without_db_row' })
  } else skip(['D1', 'D2', 'E1'], 'no db')

  // ---- D3 tags / test schedule / active pointer
  {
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
  }

  // ---- F1 / F2 slot health (Claude / Codex)
  const dead = []
  mark('F1', 'ok')
  mark('F2', 'ok')
  const lastUsed = new Map((s.db?.accounts || []).filter((a) => a.vm_id).map((a) => [a.vm_id, a.last_used_at || null]))
  const pools = new Map()
  for (const r of s.db?.vm_pool_members || []) {
    if (!pools.has(r.vm_id)) pools.set(r.vm_id, [])
    pools.get(r.vm_id).push(r.pool_id)
  }
  for (const vm of vms) {
    const provider = vmProvider(vm)
    const created = ms(vm.created_at)
    const age = created == null ? null : now - created
    const reason = str(vm.unschedulable?.reason) || null
    const since = ms(vm.unschedulable?.at) ?? ms(vm.auto_stop?.detected_at) ?? null
    const base = slotSummary(vm, {
      provider,
      pools: pools.get(vm.id) || [],
      proxy_id: vm.proxy?.id || vm.proxy_id || null,
      last_used_at: lastUsed.get(vm.id) || null,
      supplier: s.supplierTags?.[`vm:${vm.id}`] || null,
    })
    if (!vmHasCredential(vm) && age != null && age > 2 * HOUR) {
      add('F1', vm.id, { ...base, kind: 'no_credential', age_hours: Math.round(age / HOUR) })
      continue
    }
    if (!vm.proxy?.id && !vm.proxy_id && age != null && age > 2 * HOUR && provider === 'anthropic') {
      add('F1', vm.id, { ...base, kind: 'no_proxy', age_hours: Math.round(age / HOUR) })
    }
    const terminal = reason && TERMINAL_REASONS[provider]?.has(reason)
    const refreshErr = str(vm.claude?.refresh_error || vm.refresh_error)
    let cls = null
    if (terminal) cls = ACCOUNT_LEVEL.has(reason) ? 'dead_account' : 'dead_token'
    else if (vm.auto_stop?.state === 'completed') cls = 'auto_stopped'
    else if (reason && since != null && now - since > DAY) cls = 'unknown_unschedulable_24h'
    if (!cls) continue
    const entry = {
      ...base,
      class: cls,
      reason,
      refresh_error: refreshErr || null,
      since: since ? new Date(since).toISOString() : null,
      days: since ? Math.round(((now - since) / DAY) * 10) / 10 : null,
      auto_stop: vm.auto_stop?.state || null,
      schedule_off: vm.schedule_off === true,
    }
    dead.push(entry)
    add('F2', vm.id, entry)
  }

  // ---- F2 Gemini
  if (geminiEnvs) {
    for (const e of geminiEnvs) {
      const pref = s.gemini?.prefs?.[e.id] || {}
      const reason = str(pref.unschedulable?.reason || e.unschedulable_reason || e.unschedulable?.reason) || null
      const accountState = str(e.account?.state)
      const terminal = reason && TERMINAL_REASONS.gemini.has(reason)
      let cls = null
      if (terminal) cls = ACCOUNT_LEVEL.has(reason) ? 'dead_account' : 'dead_token'
      else if ((e.auto_stop || pref.auto_stop)?.state === 'completed') cls = 'auto_stopped'
      else if (str(e.status) === 'disabled' && accountState === 'error') cls = 'disabled_account_error'
      if (!cls) continue
      const since = ms(pref.unschedulable?.at) ?? ms(e.updated_at)
      const entry = {
        id: e.id,
        provider: 'gemini',
        slot_code: e.slot_code || null,
        email: e.email || null,
        status: e.status || null,
        owner_user_id: e.owner_user_id || null,
        supplier: e.supplier_name || e.supplier_id || null,
        proxy_id: e.proxy_id || null,
        class: cls,
        reason,
        account_state: accountState || null,
        unavailable_reasons: e.unavailable_reasons || [],
        since: since ? new Date(since).toISOString() : null,
        days: since ? Math.round(((now - since) / DAY) * 10) / 10 : null,
        last_inference: e.last_inference || null,
        requests: e.usage?.requests ?? null,
      }
      dead.push(entry)
      add('F2', e.id, entry)
    }
  } else mark('F2_gemini', 'skipped: no gemini environments')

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
      proxies: has('proxies') ? s.proxies.length : null,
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
