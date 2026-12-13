/**
 * Move one Claude slot between inference dataplanes (`crag` <-> `wrap`) without
 * losing its account, its exit IP, or its device identity.
 *
 *   node scripts/slot-dataplane-switch.mjs plan   --vm=vm-a-170 --to=wrap
 *   node scripts/slot-dataplane-switch.mjs run    --vm=vm-a-170 --to=wrap --persona=zero --apply
 *   node scripts/slot-dataplane-switch.mjs run    --vm=vm-a-170 --resume --apply
 *   node scripts/slot-dataplane-switch.mjs verify --vm=vm-a-170
 *   node scripts/slot-dataplane-switch.mjs reattach --vm=vm-a-170 --apply
 *   node scripts/slot-dataplane-switch.mjs abort  --vm=vm-a-170
 *
 *   --vm=ID         slot id (cf-...) or slot_code (vm-a-170); required
 *   --to=PLANE      wrap | crag (omit with --resume)
 *   --persona=NAME  zero | official | official_full | custom (default: keep)
 *   --apply         actually change production; without it every step is a dry run
 *   --resume        continue a run that stopped halfway, from the state file
 *   --from-step=ID  re-enter at one step (implies --resume)
 *   --reattach      put the slot back into its pools at the end of `run`
 *   --base=URL      panel base url (default PUBLIC_HOST:PORT from .env)
 *   --key=KEY       panel master key (default VM2API_API_KEY from .env)
 *   --root=PATH     install directory (default /opt/vm2api)
 *   --json          machine-readable output
 *
 * Two routes, picked by the slot's OS kernel:
 *
 *   in-place  `POST /api/panel/dataplane` restarts the slot's kernel on the new
 *             dataplane. Keeps the container, the credential, the proxy and the
 *             device identity. Works for debian-12 / ubuntu-24.04 slots.
 *   rebuild   `crag-debian13` slots are refused in place (`crag_debian13_crag_only`),
 *             so the slot is destroyed and recreated on `debian-12`. Create always
 *             redraws mac / smbios / disk_serial (`resolveMachineSpec`), so this
 *             tool writes the old `machine` and `fingerprint` back into
 *             `vms/<id>.json` while the guest is still down — a slot that changes
 *             device identity under the same account is a known ban pattern.
 *
 * Every step is idempotent and recorded in `data/slot-switch/<vm_id>/state.json`,
 * so an interrupted run resumes instead of restarting. The slot is taken out of
 * every pool and marked unschedulable before anything is touched, and is only put
 * back by `reattach` (or `run --reattach`).
 *
 * Credential material is read, held in memory and posted to the panel; it is never
 * printed, logged or passed on a command line.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const argv = process.argv.slice(2)
const ACTIONS = ['plan', 'run', 'status', 'verify', 'reattach', 'abort']
const action = argv.find((a) => !a.startsWith('-')) || 'plan'
const flag = (name) => argv.includes(`--${name}`)
const value = (name) => argv.find((a) => a.startsWith(`--${name}=`))?.slice(name.length + 3)

const ROOT = value('root') || process.env.KIN_PROJECT_ROOT || '/opt/vm2api'
const APPLY = flag('apply')
const AS_JSON = flag('json')
const RESUME = flag('resume') || value('from-step') != null
const FROM_STEP = value('from-step') || null
const WANT_REATTACH = flag('reattach')
const VM_ARG = value('vm') || value('id') || ''

const WRAP_ALIASES = new Set(['wrap', 'cli-node', 'cli_node', 'native-messages', 'nativemessages'])
const CRAG_ALIASES = new Set(['crag', 'official-cli', 'official-cc', 'claude-code'])
const PERSONAS = new Set(['zero', 'official', 'official_full', 'custom'])
/** Kernels that `applySlotPolicyWithRuntime` refuses to move off `crag`. */
const CRAG_ONLY_KERNEL = /^crag-/
/** What a rebuilt CRAG slot becomes. `wrap` needs a plain OS image. */
const REBUILD_KERNEL = 'debian-12'

function die(message, extra = {}) {
  if (AS_JSON) console.log(JSON.stringify({ ok: false, error: message, ...extra }, null, 2))
  else console.error(`错误：${message}`)
  process.exit(1)
}

function normalizePlane(raw) {
  const v = String(raw || '')
    .trim()
    .toLowerCase()
  if (WRAP_ALIASES.has(v)) return 'wrap'
  if (CRAG_ALIASES.has(v)) return 'crag'
  return null
}

// ---------------------------------------------------------------- panel client

function readEnvFile() {
  const out = {}
  try {
    for (const line of fs.readFileSync(path.join(ROOT, '.env'), 'utf8').split('\n')) {
      const m = /^([A-Z0-9_]+)=(.*)$/.exec(line.trim())
      if (m) out[m[1]] = m[2]
    }
  } catch {}
  return out
}

const env = readEnvFile()
const PANEL_KEY = value('key') || process.env.VM2API_API_KEY || env.VM2API_API_KEY || env.KIN_API_KEY || ''
const PANEL_BASE =
  value('base') ||
  process.env.VM2API_PANEL_BASE ||
  `http://${env.PUBLIC_HOST || process.env.PUBLIC_HOST || '127.0.0.1'}:${env.PORT || process.env.PORT || 8787}`

async function panel(method, route, body = null, { timeoutMs = 120_000, expect = null } = {}) {
  if (!PANEL_KEY) die('没有面板 master key：用 --key= 或在 .env 配 VM2API_API_KEY')
  const ac = new AbortController()
  const timer = setTimeout(() => ac.abort(), timeoutMs)
  try {
    const res = await fetch(`${PANEL_BASE}${route}`, {
      method,
      headers: {
        authorization: `Bearer ${PANEL_KEY}`,
        ...(body ? { 'content-type': 'application/json' } : {}),
      },
      body: body ? JSON.stringify(body) : undefined,
      signal: ac.signal,
    })
    const text = await res.text()
    let parsed = null
    try {
      parsed = JSON.parse(text)
    } catch {}
    const out = { status: res.status, body: parsed, text: parsed ? null : text.slice(0, 400) }
    if (expect && !expect.includes(res.status)) {
      const msg = parsed?.error?.message || parsed?.error?.code || out.text || ''
      throw Object.assign(new Error(`${method} ${route} -> ${res.status} ${msg}`), { panel: out })
    }
    return out
  } finally {
    clearTimeout(timer)
  }
}

const data = (res) => res.body?.data ?? res.body

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

async function waitFor(label, probe, { timeoutMs = 600_000, intervalMs = 5_000 } = {}) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const hit = await probe()
    if (hit) return hit
    if (Date.now() > deadline) throw new Error(`等待超时：${label}`)
    await sleep(intervalMs)
  }
}

// ------------------------------------------------------------------ slot state

const vmPath = (id) => path.join(ROOT, 'vms', `${id}.json`)

function readSlotFile(id) {
  try {
    return JSON.parse(fs.readFileSync(vmPath(id), 'utf8'))
  } catch {
    return null
  }
}

async function resolveSlot(arg) {
  if (!arg) die('缺少 --vm=<槽 id 或 slot_code>')
  const direct = readSlotFile(arg)
  if (direct) return direct
  const res = await panel('GET', '/api/panel/vms?limit=500', null, { expect: [200] })
  const rows = data(res)?.vms || data(res)?.items || []
  const hit = rows.find((v) => v.slot_code === arg || v.id === arg || v.name === arg)
  if (!hit) die(`找不到槽 ${arg}`)
  return readSlotFile(hit.id) || hit
}

async function panelVm(id) {
  const res = await panel('GET', `/api/panel/vms/${id}`, null, { expect: [200, 404] })
  return res.status === 200 ? data(res)?.vm || null : null
}

async function poolsHolding(id) {
  const res = await panel('GET', '/api/panel/vm-pools', null, { expect: [200] })
  const pools = data(res)?.pools || data(res) || []
  return pools
    .filter((p) => Array.isArray(p.vm_ids) && p.vm_ids.includes(id))
    .map((p) => ({ id: p.id, name: p.name || null, vm_ids: p.vm_ids.slice() }))
}

// --------------------------------------------------------------- state machine

const stateDir = (id) => path.join(ROOT, 'data', 'slot-switch', id)
const statePath = (id) => path.join(stateDir(id), 'state.json')

function loadState(id) {
  try {
    return JSON.parse(fs.readFileSync(statePath(id), 'utf8'))
  } catch {
    return null
  }
}

function saveState(state) {
  if (!APPLY) return state
  fs.mkdirSync(stateDir(state.vm_id), { recursive: true })
  const tmp = `${statePath(state.vm_id)}.tmp`
  fs.writeFileSync(tmp, JSON.stringify(state, null, 2), { mode: 0o600 })
  fs.renameSync(tmp, statePath(state.vm_id))
  return state
}

function stepDone(state, id, detail = {}) {
  state.steps[id] = { status: 'done', at: new Date().toISOString(), ...detail }
  saveState(state)
}

function isDone(state, id) {
  return state.steps[id]?.status === 'done'
}

// ------------------------------------------------------------------- the steps

const log = []
function say(line) {
  log.push(line)
  if (!AS_JSON) console.log(line)
}

/** Build (or reload) the plan for this slot. Never writes anything. */
async function buildPlan(slot, { to, persona }) {
  const id = slot.id
  const live = (await panelVm(id)) || slot
  const currentPlane = normalizePlane(slot.dataplane) || 'crag'
  const target = to || (currentPlane === 'crag' ? 'wrap' : 'crag')
  const kernel = String(slot.kernel || '')
  const needsRebuild = target !== 'crag' && CRAG_ONLY_KERNEL.test(kernel)
  const pools = await poolsHolding(id)
  return {
    vm_id: id,
    slot_code: slot.slot_code || null,
    account_email: live.email || slot.claude?.email || null,
    from: currentPlane,
    to: target,
    persona: persona || slot.persona_preset || null,
    route: needsRebuild ? 'rebuild' : 'in-place',
    kernel,
    rebuild_kernel: needsRebuild ? REBUILD_KERNEL : null,
    runtime_type: slot.runtime?.type || slot.runtime_type || null,
    node_id: slot.node_id || slot.runtime?.node_id || null,
    proxy_id: slot.proxy?.id || live.proxy_id || null,
    supplier_id: live.supplier_id || live.supplier?.supplier_id || null,
    pools,
    created_at: new Date().toISOString(),
    steps: {},
  }
}

async function stepDetach(state) {
  const id = state.vm_id
  if (isDone(state, 'detach')) return
  for (const pool of state.pools) {
    const rest = pool.vm_ids.filter((v) => v !== id)
    say(`  号池 ${pool.id}（${pool.name || '-'}）: 移出，剩 ${rest.length} 个成员`)
    if (APPLY) await panel('PATCH', `/api/panel/vm-pools/${pool.id}`, { vm_ids: rest }, { expect: [200] })
  }
  say('  停调度 POST /api/panel/vms/<id>/schedulable {"schedulable":false}')
  if (APPLY) await panel('POST', `/api/panel/vms/${id}/schedulable`, { schedulable: false }, { expect: [200] })
  if (APPLY) {
    await waitFor(
      '在途请求清零',
      async () => {
        const vm = await panelVm(id)
        return !vm || Number(vm.inflight || 0) === 0
      },
      { timeoutMs: 300_000, intervalMs: 3_000 },
    )
    say('  在途请求已清零')
  }
  stepDone(state, 'detach', { pools: state.pools.map((p) => p.id) })
}

function credentialSourcePath(id) {
  return path.join(ROOT, 'vms', id, 'cli-home', '.claude', 'credentials.json')
}

async function stepBackup(state) {
  const id = state.vm_id
  if (isDone(state, 'backup')) return
  const dir = stateDir(id)
  const credSrc = credentialSourcePath(id)
  const slotSrc = vmPath(id)
  if (!fs.existsSync(credSrc)) throw new Error(`凭据文件不存在：${credSrc}`)
  say(`  备份 credentials.json 与槽 json 到 ${dir}（0600，不打印 token）`)
  if (APPLY) {
    fs.mkdirSync(dir, { recursive: true })
    fs.copyFileSync(credSrc, path.join(dir, 'credentials.json'))
    fs.chmodSync(path.join(dir, 'credentials.json'), 0o600)
    fs.copyFileSync(slotSrc, path.join(dir, 'slot.json'))
    fs.chmodSync(path.join(dir, 'slot.json'), 0o600)
  }
  const slot = readSlotFile(id)
  stepDone(state, 'backup', {
    dir,
    machine: slot?.machine || null,
    fingerprint: slot?.fingerprint || null,
    seed_policy: slot?.seed_policy || null,
    name: slot?.name || null,
    note: slot?.note || null,
    timezone: slot?.timezone || null,
    locale: slot?.locale || null,
    weight: slot?.policy?.weight ?? null,
  })
}

async function stepInPlace(state) {
  const id = state.vm_id
  if (isDone(state, 'switch')) return
  // `ids` is mandatory: POST /api/panel/dataplane treats a missing ids array as
  // `all: true` and re-kernels the whole fleet.
  say(`  切数据面 POST /api/panel/dataplane {"ids":["${id}"],"dataplane":"${state.to}","restart":true}`)
  if (APPLY) {
    const res = await panel(
      'POST',
      '/api/panel/dataplane',
      { ids: [id], dataplane: state.to, restart: true },
      { expect: [200], timeoutMs: 600_000 },
    )
    const report = data(res)
    if (report?.ok === false) throw new Error(`切数据面失败：${JSON.stringify(report).slice(0, 300)}`)
  }
  stepDone(state, 'switch', { route: 'in-place' })
}

async function stepDestroy(state) {
  const id = state.vm_id
  if (isDone(state, 'destroy')) return
  say(`  删除槽 DELETE /api/panel/vms/${id}（只解绑代理，不删代理，出口 IP 保住）`)
  if (APPLY) {
    await panel('DELETE', `/api/panel/vms/${id}`, null, { expect: [200, 404], timeoutMs: 600_000 })
    // Remote KVM retirement (lock -> drain -> archive -> destroy_and_release)
    // takes minutes; the record file disappearing is the only done signal.
    await waitFor('槽记录消失', () => !fs.existsSync(vmPath(id)), { timeoutMs: 900_000, intervalMs: 5_000 })
    say('  槽记录已消失')
  }
  stepDone(state, 'destroy')
}

async function stepCreate(state) {
  const id = state.vm_id
  if (isDone(state, 'create')) return
  const back = state.steps.backup || {}
  const body = {
    id,
    kernel: state.rebuild_kernel || state.kernel,
    dataplane: state.to,
    start: false,
    ...(state.runtime_type ? { runtime_type: state.runtime_type } : {}),
    ...(state.node_id ? { node_id: state.node_id } : {}),
    ...(state.proxy_id ? { proxy_id: state.proxy_id } : {}),
    ...(back.name ? { name: back.name } : {}),
    ...(back.note ? { note: back.note } : {}),
    ...(back.timezone ? { timezone: back.timezone } : {}),
    ...(back.locale ? { locale: back.locale } : {}),
    ...(back.weight != null ? { weight: back.weight } : {}),
    ...(back.machine
      ? {
          machine: {
            ...(back.machine.memory ? { memory: back.machine.memory } : {}),
            ...(back.machine.vcpus ? { vcpus: back.machine.vcpus } : {}),
            ...(back.machine.disk_gb ? { disk_gb: back.machine.disk_gb } : {}),
          },
        }
      : {}),
  }
  say(`  建槽 POST /api/panel/vms/create kernel=${body.kernel} dataplane=${body.dataplane} start=false`)
  if (APPLY) {
    const res = await panel('POST', '/api/panel/vms/create', body, { expect: [200, 201, 409, 503], timeoutMs: 900_000 })
    if (res.status >= 400) {
      // `placement_preflight_failed` answers 409 but the record is often already
      // written; a blind retry then answers `vm id exists`. Trust the file.
      if (!fs.existsSync(vmPath(id))) {
        throw new Error(`建槽失败且没有留下记录：${res.status} ${JSON.stringify(res.body).slice(0, 300)}`)
      }
      say(`  建槽返回 ${res.status}（${data(res)?.error?.code || res.body?.error?.code || '-'}），但槽记录已写出，继续`)
    }
  }
  stepDone(state, 'create', { body: { ...body, proxy_id: body.proxy_id || null } })
}

/**
 * Put the device identity back. `resolveMachineSpec` always redraws mac / smbios
 * / disk_serial, and a fresh slot also draws a new CC `fingerprint`; both must be
 * the old ones before the guest boots. `ensureSlotSmbios` only fills gaps, so
 * this write is not undone later.
 */
async function stepFingerprint(state) {
  const id = state.vm_id
  if (isDone(state, 'fingerprint')) return
  const back = state.steps.backup || {}
  if (!back.machine && !back.fingerprint) {
    say('  没有备份到 machine / fingerprint，跳过（新槽会用新指纹）')
    stepDone(state, 'fingerprint', { restored: false })
    return
  }
  const slot = readSlotFile(id)
  if (APPLY && !slot) throw new Error('槽记录不存在，无法回填指纹')
  if (APPLY && slot.status === 'running') {
    throw new Error('槽已在运行，回填指纹必须在启动前做；先 POST /api/panel/vms/<id>/stop')
  }
  const restore = {}
  if (back.machine) {
    restore.machine = {
      ...(slot?.machine || {}),
      mac: back.machine.mac,
      smbios: back.machine.smbios,
      disk_serial: back.machine.disk_serial,
    }
  }
  if (back.fingerprint) restore.fingerprint = back.fingerprint
  if (back.seed_policy) restore.seed_policy = back.seed_policy
  say(`  回填设备指纹 mac/smbios/disk_serial${back.fingerprint ? ' + fingerprint' : ''} 到 vms/${id}.json`)
  if (APPLY) {
    const next = { ...slot, ...restore, updated_at: new Date().toISOString() }
    const tmp = `${vmPath(id)}.tmp-${crypto.randomUUID().slice(0, 8)}`
    fs.writeFileSync(tmp, JSON.stringify(next, null, 2), { mode: 0o600 })
    fs.renameSync(tmp, vmPath(id))
  }
  stepDone(state, 'fingerprint', { restored: true })
}

async function stepPolicy(state) {
  const id = state.vm_id
  if (isDone(state, 'policy')) return
  const patch = { dataplane: state.to }
  if (state.persona) patch.persona_preset = state.persona
  say(`  PATCH /api/panel/vms/${id} ${JSON.stringify(patch)}`)
  if (APPLY) await panel('PATCH', `/api/panel/vms/${id}`, patch, { expect: [200], timeoutMs: 600_000 })
  stepDone(state, 'policy', { patch })
}

async function stepBindProxy(state) {
  const id = state.vm_id
  if (isDone(state, 'proxy')) return
  if (!state.proxy_id) {
    say('  原来没有绑定代理，跳过')
    stepDone(state, 'proxy', { bound: false })
    return
  }
  const vm = await panelVm(id)
  if (vm?.proxy_id === state.proxy_id) {
    say(`  代理 ${state.proxy_id} 已经绑着，跳过`)
    stepDone(state, 'proxy', { bound: true, already: true })
    return
  }
  say(`  绑回原代理 POST /api/panel/proxies/${state.proxy_id}/bind {"vm_id":"${id}"}（出口 IP 不变）`)
  if (APPLY) {
    await panel(
      'POST',
      `/api/panel/proxies/${state.proxy_id}/bind`,
      { vm_id: id },
      { expect: [200], timeoutMs: 300_000 },
    )
  }
  stepDone(state, 'proxy', { bound: true })
}

async function stepStart(state) {
  const id = state.vm_id
  if (isDone(state, 'start')) return
  say(`  启动 POST /api/panel/vms/${id}/start`)
  if (APPLY) {
    await panel('POST', `/api/panel/vms/${id}/start`, {}, { expect: [200, 409], timeoutMs: 900_000 })
    await waitFor(
      '内核在线',
      async () => {
        const res = await panel('GET', `/api/panel/vms/${id}/diagnose`, null, { expect: [200, 404] })
        const checks = data(res)?.checks || []
        return checks.find((c) => c.id === 'kernel')?.status === 'ok'
      },
      { timeoutMs: 600_000, intervalMs: 5_000 },
    )
    say('  推理内核在线')
  }
  stepDone(state, 'start')
}

async function stepCredential(state) {
  const id = state.vm_id
  if (isDone(state, 'credential')) return
  const vm = await panelVm(id)
  if (vm?.has_token && vm?.account_uuid) {
    say('  槽里已有可用凭证，跳过导入')
    stepDone(state, 'credential', { imported: false })
    return
  }
  const file = path.join(stateDir(id), 'credentials.json')
  if (!APPLY) {
    say(`  导入凭据 POST /api/panel/vms/import（从 ${file} 就地构造，token 不落终端）`)
    stepDone(state, 'credential', { imported: true })
    return
  }
  if (!fs.existsSync(file)) throw new Error(`凭据备份不存在：${file}`)
  const doc = JSON.parse(fs.readFileSync(file, 'utf8'))
  const oauth = doc.claudeAiOauth || doc
  const body = { vm_id: id }
  if (oauth.accessToken || oauth.access_token) body.access_token = oauth.accessToken || oauth.access_token
  if (oauth.refreshToken || oauth.refresh_token) body.refresh_token = oauth.refreshToken || oauth.refresh_token
  if (!body.access_token && !body.refresh_token) throw new Error('备份里既没有 accessToken 也没有 refreshToken')
  say('  导入凭据 POST /api/panel/vms/import（token 只在内存里，不打印）')
  await panel('POST', '/api/panel/vms/import', body, { expect: [200], timeoutMs: 300_000 })
  stepDone(state, 'credential', { imported: true })
}

async function stepSupplier(state) {
  const id = state.vm_id
  if (isDone(state, 'supplier')) return
  if (!state.supplier_id) {
    say('  原来没有供应商标签，跳过（注意：没标签的槽 heyroute 不会调度）')
    stepDone(state, 'supplier', { tagged: false })
    return
  }
  const vm = await panelVm(id)
  if ((vm?.supplier_id || null) === state.supplier_id) {
    say(`  供应商标签已是 ${state.supplier_id}，跳过`)
    stepDone(state, 'supplier', { tagged: true, already: true })
    return
  }
  say(`  打回供应商标签 PATCH /api/panel/vms/${id}/supplier {"supplier_id":"${state.supplier_id}"}`)
  if (APPLY) {
    await panel('PATCH', `/api/panel/vms/${id}/supplier`, { supplier_id: state.supplier_id }, { expect: [200] })
  }
  stepDone(state, 'supplier', { tagged: true })
}

// ----------------------------------------------------------------- verification

/**
 * Injection is only visible upstream: the caller's own usage is short-circuited by
 * the integration read cache. Send one request with no system and no tools, then
 * read `actualInputTokens` out of the panel's usage log.
 */
async function verifyInjection(id, { prompt = 'Say OK' } = {}) {
  const before = Date.now()
  const chat = await panel(
    'POST',
    `/api/panel/vms/${id}/test-chat`,
    { model: 'claude-sonnet-5-5', message: prompt, max_tokens: 256 },
    { expect: [200], timeoutMs: 300_000 },
  )
  const result = data(chat) || {}
  const out = {
    ok: result.ok === true,
    status: result.status ?? null,
    error: result.error?.message || result.text || null,
    dataplane: result.dataplane || null,
    actual_input_tokens: null,
  }
  if (!out.ok) return out
  for (let i = 0; i < 12; i += 1) {
    await sleep(2_500)
    const res = await panel('GET', `/api/panel/usage-logs?limit=20&vm_id=${id}`, null, { expect: [200] })
    const rows = data(res)?.logs || data(res)?.items || data(res)?.rows || []
    const hit = rows.find(
      (r) =>
        (r.vm_id === id || r.vmId === id) && new Date(r.created_at || r.createdAt || 0).getTime() >= before - 5_000,
    )
    const tokens = hit?.actualInputTokens ?? hit?.actual_input_tokens
    if (tokens != null) {
      out.actual_input_tokens = Number(tokens)
      out.request_id = hit.request_id || hit.requestId || null
      break
    }
  }
  return out
}

// ------------------------------------------------------------------- the driver

const REBUILD_STEPS = [
  ['detach', stepDetach],
  ['backup', stepBackup],
  ['destroy', stepDestroy],
  ['create', stepCreate],
  ['fingerprint', stepFingerprint],
  ['policy', stepPolicy],
  ['proxy', stepBindProxy],
  ['start', stepStart],
  ['credential', stepCredential],
  ['supplier', stepSupplier],
]

const IN_PLACE_STEPS = [
  ['detach', stepDetach],
  ['backup', stepBackup],
  ['switch', stepInPlace],
  ['policy', stepPolicy],
  ['start', stepStart],
  ['credential', stepCredential],
  ['supplier', stepSupplier],
]

function renderPlan(state) {
  const steps = (state.route === 'rebuild' ? REBUILD_STEPS : IN_PLACE_STEPS).map(([id]) => id)
  say(`槽 ${state.slot_code || state.vm_id}（${state.vm_id}）${state.account_email || ''}`)
  say(`  数据面 ${state.from} → ${state.to}，persona ${state.persona || '继承'}`)
  say(`  路线 ${state.route}（kernel=${state.kernel}${state.rebuild_kernel ? ` → ${state.rebuild_kernel}` : ''}）`)
  say(`  代理 ${state.proxy_id || '无'}，节点 ${state.node_id || '本机'}，供应商 ${state.supplier_id || '无'}`)
  say(`  号池 ${state.pools.length ? state.pools.map((p) => `${p.id}(${p.name || '-'})`).join('、') : '不在任何池里'}`)
  say(`  步骤 ${steps.join(' → ')}`)
  if (state.route === 'rebuild') {
    say('  注意：rebuild 会删容器重建，几分钟不可用；设备指纹靠备份回填，别跳过 fingerprint 步')
  }
}

async function runSwitch(state) {
  const steps = state.route === 'rebuild' ? REBUILD_STEPS : IN_PLACE_STEPS
  let started = FROM_STEP == null
  for (const [id, fn] of steps) {
    if (!started) {
      if (id !== FROM_STEP) continue
      started = true
      delete state.steps[id]
      saveState(state)
    }
    if (isDone(state, id)) {
      say(`[${id}] 已完成，跳过`)
      continue
    }
    say(`[${id}]`)
    await fn(state)
  }
  if (!started) throw new Error(`--from-step=${FROM_STEP} 不是这条路线的步骤`)
}

async function reattach(state) {
  const id = state.vm_id
  say(`[reattach] 开调度 POST /api/panel/vms/${id}/schedulable {"schedulable":true}`)
  if (APPLY) await panel('POST', `/api/panel/vms/${id}/schedulable`, { schedulable: true }, { expect: [200] })
  for (const pool of state.pools) {
    const res = await panel('GET', '/api/panel/vm-pools', null, { expect: [200] })
    const live = (data(res)?.pools || data(res) || []).find((p) => p.id === pool.id)
    if (!live) {
      say(`  号池 ${pool.id} 已不存在，跳过`)
      continue
    }
    const next = live.vm_ids.includes(id) ? live.vm_ids : [...live.vm_ids, id]
    say(`  号池 ${pool.id}（${pool.name || '-'}）: 加回，共 ${next.length} 个成员`)
    if (APPLY) await panel('PATCH', `/api/panel/vm-pools/${pool.id}`, { vm_ids: next }, { expect: [200] })
  }
  stepDone(state, 'reattach')
}

async function main() {
  if (!ACTIONS.includes(action)) die(`未知动作 ${action}，可用：${ACTIONS.join(' / ')}`)

  const slot = await resolveSlot(VM_ARG)
  const id = slot.id
  const saved = loadState(id)

  if (action === 'status') {
    const live = await panelVm(id)
    const out = {
      vm_id: id,
      slot_code: live?.slot_code || slot.slot_code || null,
      dataplane: live?.dataplane || slot.dataplane || null,
      resolved_dataplane: live?.resolved_dataplane || null,
      persona_preset: live?.persona_preset || slot.persona_preset || null,
      kernel: live?.kernel || slot.kernel || null,
      schedulable: live?.schedulable ?? null,
      proxy_id: live?.proxy_id || null,
      supplier_id: live?.supplier_id || null,
      pools: (await poolsHolding(id)).map((p) => p.id),
      state: saved ? { route: saved.route, to: saved.to, steps: saved.steps } : null,
    }
    console.log(JSON.stringify(out, null, 2))
    return
  }

  if (action === 'verify') {
    const out = await verifyInjection(id)
    const verdict =
      out.actual_input_tokens == null
        ? '读不到 actualInputTokens'
        : out.actual_input_tokens <= 64
          ? '真零注入'
          : out.actual_input_tokens < 1000
            ? '少量注入'
            : '仍有大额注入（CRAG 内置工具约 3.4k）'
    if (AS_JSON) console.log(JSON.stringify({ ...out, verdict }, null, 2))
    else {
      console.log(`测试请求 ok=${out.ok} status=${out.status} dataplane=${out.dataplane}`)
      if (out.error) console.log(`  错误：${out.error}`)
      console.log(`  actualInputTokens=${out.actual_input_tokens ?? '-'} → ${verdict}`)
    }
    if (!out.ok) process.exitCode = 1
    return
  }

  if (action === 'abort') {
    if (!saved) die('没有进行中的切换状态')
    say(`清掉状态文件 ${statePath(id)}（备份目录保留）`)
    if (APPLY) fs.rmSync(statePath(id), { force: true })
    if (!APPLY) say('（未加 --apply，什么都没改）')
    return
  }

  if (action === 'reattach') {
    if (!saved) die('没有切换状态，不知道该加回哪些池；用面板手工加')
    await reattach(saved)
    if (!APPLY) say('（未加 --apply，以上都是演练）')
    return
  }

  const to = value('to') ? normalizePlane(value('to')) : null
  if (value('to') && !to) die('--to 只能是 wrap 或 crag')
  const persona = value('persona') || null
  if (persona && !PERSONAS.has(persona)) die(`--persona 只能是 ${[...PERSONAS].join(' / ')}`)

  let state = RESUME && saved ? saved : await buildPlan(slot, { to, persona })
  if (RESUME && !saved) die('没有可续跑的状态文件')
  if (!RESUME && saved && action === 'run') {
    die(`已有进行中的切换状态 ${statePath(id)}；续跑加 --resume，放弃用 abort --apply`)
  }
  if (!RESUME && !to) die('缺少 --to=wrap|crag')
  if (state.from === state.to && !RESUME) {
    say(`槽已经在 ${state.to} 数据面上，只会对齐 persona / 标签`)
  }

  renderPlan(state)

  if (action === 'plan') {
    if (AS_JSON) console.log(JSON.stringify(state, null, 2))
    return
  }

  if (!APPLY) say('--- 以下为演练，加 --apply 才会真的改生产 ---')
  saveState(state)
  await runSwitch(state)
  if (WANT_REATTACH) await reattach(state)
  else say('[reattach] 未加 --reattach：槽仍停调度、不在任何池里。先 verify，再 reattach --apply')

  const check = APPLY ? await verifyInjection(id) : null
  if (check) {
    say(`[verify] ok=${check.ok} status=${check.status} actualInputTokens=${check.actual_input_tokens ?? '-'}`)
    if (!check.ok) say(`[verify] 错误：${check.error}`)
  }
  if (AS_JSON) console.log(JSON.stringify({ ok: true, state, verify: check, log }, null, 2))
}

main().catch((error) => {
  const detail = error?.panel ? ` ${JSON.stringify(error.panel).slice(0, 400)}` : ''
  die(`${String(error?.message || error)}${detail}`)
})
