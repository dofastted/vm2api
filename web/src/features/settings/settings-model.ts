/**
 * 设置页的数据规则：怎么从接口取值、改了哪些、请求里放什么、保存后到底生效没有。
 * 不依赖 React，全部可以直接测试。
 */
import {
  CAPACITY_ROOT,
  REDACTION_KINDS,
  capacityRows,
  findRow,
  isRecord,
  type CapacityTable,
  type ChoiceRow,
  type DurationRow,
  type NumRow,
  type ScopeId,
  type SettingRow,
  type SwitchRow,
  type VendorId,
} from './registry'

export type Obj = Record<string, unknown>

/** 不在 routing 里的设置各有自己的接口，path 以 @ 开头。 */
export type OwnSource = 'gemini' | 'forward' | 'proxies' | 'backup'
export type ServerDocs = {
  routing: Obj | undefined
} & Partial<Record<OwnSource, Obj | undefined>>

/** 改动按「厂牌 → 路径 → 新值」存，厂牌之间互不影响。 */
export type Draft = Partial<Record<ScopeId, Record<string, unknown>>>
/** 填错的输入。有 text 的不进改动，只保留用户打的字。 */
export type FieldProblem = { text?: string; message: string }
export type Invalid = Partial<Record<ScopeId, Record<string, FieldProblem>>>

export function sameValue(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((item, i) => sameValue(item, b[i]))
  }
  if (isRecord(a) && isRecord(b)) {
    const keys = new Set([...Object.keys(a), ...Object.keys(b)])
    return [...keys].every((key) => sameValue(a[key], b[key]))
  }
  return false
}

/** 接口里的位置。协议名本身带点，不能直接按点拆。 */
export function pathKeys(path: string): string[] {
  const protocol = /^(.*\.protocols)\.(.+)$/.exec(path)
  return protocol
    ? [...protocol[1].split('.'), protocol[2], 'enabled']
    : path.split('.')
}

export function getIn(source: unknown, keys: readonly string[]): unknown {
  return keys.reduce<unknown>(
    (node, key) => (isRecord(node) ? node[key] : undefined),
    source
  )
}

function setIn(target: Obj, keys: readonly string[], value: unknown) {
  let node = target
  for (const key of keys.slice(0, -1)) {
    if (!isRecord(node[key])) node[key] = {}
    node = node[key] as Obj
  }
  const last = keys[keys.length - 1]
  const old = node[last]
  // 整体和其中一项都改了时，两边都要留下。
  node[last] = isRecord(old) && isRecord(value) ? { ...old, ...value } : value
}

function ownSource(path: string): { source: OwnSource; key: string } | null {
  const match = /^@(gemini|forward|proxies|backup)\.(.+)$/.exec(path)
  return match ? { source: match[1] as OwnSource, key: match[2] } : null
}

/** path 是不是这一块里的某一项。 */
export function isUnder(path: string, prefix: string): boolean {
  return path.startsWith(`${prefix}.`)
}

/** 这一项由哪个请求保存。 */
export function requestKind(path: string): 'routing' | 'capacity' | OwnSource {
  if (isCapacity(path)) return 'capacity'
  return ownSource(path)?.source ?? 'routing'
}

/** 接口里的当前值；undefined 表示没有读到。 */
export function serverValue(
  docs: ServerDocs,
  scope: ScopeId,
  path: string
): unknown {
  const own = ownSource(path)
  if (own ? !isRecord(docs[own.source]) : !isRecord(docs.routing)) {
    return undefined
  }
  const raw = own
    ? docs[own.source]?.[own.key]
    : getIn(docs.routing, pathKeys(path))
  const row = findRow(scope, path)
  // 分类开关为空对象有约定含义，整块都没读到时仍要算没有读到。
  if (raw === undefined && path.includes('.redaction.kinds.')) {
    const kinds = getIn(docs.routing, pathKeys(path).slice(0, -1))
    if (!isRecord(kinds)) return undefined
  }
  return row?.read ? row.read(raw) : raw
}

export function currentValue(
  docs: ServerDocs,
  draft: Draft,
  scope: ScopeId,
  path: string
): unknown {
  const changed = draft[scope]
  return changed && path in changed
    ? changed[path]
    : serverValue(docs, scope, path)
}

/** 改回原值就不再算改动。 */
export function withChange(
  draft: Draft,
  docs: ServerDocs,
  scope: ScopeId,
  path: string,
  value: unknown
): Draft {
  const next = { ...draft[scope] }
  if (sameValue(value, serverValue(docs, scope, path))) delete next[path]
  else next[path] = value
  return { ...draft, [scope]: next }
}

/** 服务器的值更新后，去掉已经和服务器一致的改动。 */
export function pruneDraft(draft: Draft, docs: ServerDocs): Draft {
  let changed = false
  const next: Draft = {}
  for (const scope of Object.keys(draft) as ScopeId[]) {
    const kept = Object.entries(draft[scope] ?? {}).filter(
      ([path, value]) => !sameValue(value, serverValue(docs, scope, path))
    )
    if (kept.length !== Object.keys(draft[scope] ?? {}).length) changed = true
    next[scope] = Object.fromEntries(kept)
  }
  return changed ? next : draft
}

/** 保存成功的几项移出改动；保存期间又改过的留下。 */
export function withoutSaved(
  draft: Draft,
  scope: ScopeId,
  saved: Record<string, unknown>
): Draft {
  return {
    ...draft,
    [scope]: Object.fromEntries(
      Object.entries(draft[scope] ?? {}).filter(
        ([path, value]) => !(path in saved && sameValue(value, saved[path]))
      )
    ),
  }
}

export function isOn(row: SwitchRow, value: unknown): boolean {
  return row.onValue === undefined ? value === true : value === row.onValue
}

export function switchValue(row: SwitchRow, on: boolean): unknown {
  if (row.onValue === undefined) return on
  return on ? row.onValue : row.offValue
}

type ParentRow = SwitchRow | ChoiceRow

export type ClosedParent = {
  path: string
  label: string
  hint: string
}

function isParentRow(row: SettingRow | undefined): row is ParentRow {
  return row?.t === 'switch' || row?.t === 'choice'
}

function isParentOpen(row: ParentRow, value: unknown): boolean {
  if (value === undefined) return true
  return row.t === 'switch' ? isOn(row, value) : value === true
}

function closedFor(parents: readonly ParentRow[]): ClosedParent {
  const choices = parents.filter(
    (item): item is ChoiceRow => item.t === 'choice'
  )
  const switches = parents.filter(
    (item): item is SwitchRow => item.t === 'switch'
  )
  const formatNames = (items: readonly ParentRow[]) =>
    items.map((item) => `「${item.label}」`).join('或')
  const choiceLabels = choices.length
    ? new Set(
        choices.map(
          (item) => item.options.find(([option]) => option === true)?.[1]
        )
      )
    : null
  const choiceLabel =
    choiceLabels?.size === 1 ? [...choiceLabels][0] : undefined
  let hint: string
  if (choices.length && switches.length && choiceLabel) {
    hint = `先将${formatNames(choices)}设为${choiceLabel}，或打开${formatNames(switches)}。`
  } else if (choices.length === parents.length && choiceLabel) {
    hint = `先将${formatNames(parents)}设为${choiceLabel}。`
  } else {
    hint = `先打开${formatNames(parents)}。`
  }
  return {
    path: parents.map((item) => item.path).join('|'),
    label: parents.map((item) => item.label).join('、'),
    hint,
  }
}

/** 最上层那个关着的上级开关/选项；满足条件返回 null。 */
export function closedParent(
  docs: ServerDocs,
  draft: Draft,
  scope: ScopeId,
  row: SettingRow
): ClosedParent | null {
  if (!row.needs) return null
  if (typeof row.needs === 'string') {
    const parent = findRow(scope, row.needs)
    if (!isParentRow(parent)) return null
    const above = closedParent(docs, draft, scope, parent)
    if (above) return above
    const value = currentValue(docs, draft, scope, parent.path)
    return isParentOpen(parent, value) ? null : closedFor([parent])
  }
  const parents = row.needs
    .map((path) => findRow(scope, path))
    .filter(isParentRow)
  if (!parents.length) return null
  const anyOpen = parents.some(
    (parent) =>
      !closedParent(docs, draft, scope, parent) &&
      isParentOpen(parent, currentValue(docs, draft, scope, parent.path))
  )
  return anyOpen ? null : closedFor(parents)
}

/* ---------- 数字 ---------- */

/** 去掉乘除产生的浮点尾巴。 */
export function tidy(n: number): number {
  return Math.round(n * 1e6) / 1e6
}

export function rangeText(min: number, max: number, gap?: number): string {
  return gap ? `0，或 ${gap} 到 ${tidy(max)}` : `${tidy(min)} 到 ${tidy(max)}`
}

export type Parsed =
  { ok: true; value: number | null } | { ok: false; message: string }

/** 把输入框里的字变成接口的值。scale 是「显示值 × scale = 接口值」。 */
export function parseNumber(
  text: string,
  row: NumRow | DurationRow,
  scale: number
): Parsed {
  const trimmed = text.trim()
  if (trimmed === '' && row.t === 'num' && row.empty) {
    return { ok: true, value: null }
  }
  const [min, max] =
    row.t === 'dur' ? [row.min / scale, row.max / scale] : [row.min, row.max]
  const gap = row.t === 'num' ? row.gap : undefined
  const shown = Number(trimmed)
  const message = `请填 ${rangeText(min, max, gap)}`
  if (trimmed === '' || !Number.isFinite(shown)) return { ok: false, message }
  if (shown < min - 1e-9 || shown > max + 1e-9) return { ok: false, message }
  if (gap && shown > 0 && shown < gap) return { ok: false, message }
  const value = tidy(shown * scale)
  // 除了比例和标明小数的，其余接口字段都是整数。
  const whole = scale !== 0.01 && !(row.t === 'num' && row.decimal)
  if (whole && !Number.isInteger(value)) {
    return {
      ok: false,
      message: scale === 1 ? '请填整数' : '小数位太多',
    }
  }
  return { ok: true, value }
}

export const DURATION_UNITS = [
  [1, '秒'],
  [60, '分钟'],
  [3600, '小时'],
  [86400, '天'],
] as const

export function durationUnit(seconds: unknown): number {
  if (typeof seconds !== 'number' || seconds <= 0) return 1
  return [86400, 3600, 60].find((unit) => seconds % unit === 0) ?? 1
}

/** 在「查看改动」和保存结果里显示的值。 */
export function displayValue(row: SettingRow, value: unknown): string {
  if (value === undefined) return '没有读到'
  switch (row.t) {
    case 'switch':
      return isOn(row, value) ? '开' : '关'
    case 'num': {
      if (value === null) return row.empty ?? '未填'
      const shown = tidy(Number(value) / row.scale)
      return row.unit === '%' ? `${shown}%` : `${shown} ${row.unit}`.trim()
    }
    case 'dur': {
      const unit = durationUnit(value)
      const label = DURATION_UNITS.find(([size]) => size === unit)?.[1]
      return `${tidy(Number(value) / unit)} ${label}`
    }
    case 'choice':
      return (
        row.options.find(([option]) => option === value)?.[1] ??
        (value === 'custom' ? '自定义' : String(value))
      )
    case 'text':
      if (value === null) return '移除'
      if (row.secret || row.echo) return value ? '已填写' : '未填写'
      return value ? String(value) : '未填写'
    default:
      return Array.isArray(value)
        ? value.length
          ? `${value.length} 项`
          : 'all' in row && row.all
            ? row.all
            : '无'
        : '已修改'
  }
}

/* ---------- 套餐容量 ---------- */

export type CapacityPresetId = 'standard' | 'high_concurrency'

/** Preview for a fully inherited account. Overrides and shared proxy usage are account-specific. */
export function planWarmHint(path: string, read: (key: string) => unknown) {
  if (!path.endsWith('.ws_warm_target')) return
  const target = read(path)
  if (typeof target !== 'number') return
  if (target === 0) return '关闭主动预热'
  if (
    read('vendors.openai.scheduler.websocket_enabled') === false ||
    read('codex.upstream_transport') === 'http'
  ) {
    return '上限 0 · 只用 HTTP'
  }
  const limits = [
    [path.replace(/ws_warm_target$/, 'max_concurrency'), '套餐并发'],
    ['codex.quota.max_sessions', '账号会话'],
    ['vendors.openai.scheduler.max_primary_sessions', '主会话'],
    ['vendors.openai.scheduler.account_max_concurrency', '账号并发'],
    ['codex.ws_limits.idle_limit', '空闲连接'],
  ]
  let limit = target
  let reason = ''
  for (const [key, label] of limits) {
    const value = read(key)
    if (typeof value === 'number' && value > 0 && value < limit) {
      limit = value
      reason = label
    }
  }
  return reason ? `上限 ${limit} · ${reason}` : undefined
}

/** 切换并发预设时保留预热目标和老会话余量。 */
const presetPart = (table: CapacityTable | null) =>
  table &&
  Object.fromEntries(
    Object.entries(table).map(
      ([plan, { sticky_overflow: _, ws_warm_target: _warm, ...row }]) => [
        plan,
        row,
      ]
    )
  )

const isCapacity = (path: string) => path.startsWith(`${CAPACITY_ROOT}.`)

/** 接口返回的整家数据，draft 有改动的格子换成新值。 */
export function capacityTable(
  docs: ServerDocs,
  v: VendorId,
  draft: Draft = {}
): CapacityTable {
  const rows = capacityRows(docs.routing?.[CAPACITY_ROOT], v)
  return Object.fromEntries(
    Object.entries(rows).map(([plan, row]) => [
      plan,
      Object.fromEntries(
        Object.keys(row).map((field) => [
          field,
          currentValue(docs, draft, v, `${CAPACITY_ROOT}.${plan}.${field}`),
        ])
      ),
    ])
  )
}

export function presetTable(
  docs: ServerDocs,
  v: VendorId,
  preset: CapacityPresetId
): CapacityTable | null {
  const table = getIn(docs.routing, ['capacity_presets', v, preset])
  return isRecord(table) ? (table as CapacityTable) : null
}

/** 当前数值对应哪一套；对不上就是自定义。数值由接口给，这里只做比较。 */
export function currentPreset(
  docs: ServerDocs,
  draft: Draft,
  v: VendorId
): CapacityPresetId | 'custom' {
  const now = presetPart(capacityTable(docs, v, draft))
  const hit = (['standard', 'high_concurrency'] as const).find((preset) =>
    sameValue(presetPart(presetTable(docs, v, preset)), now)
  )
  return hit ?? 'custom'
}

export function withPreset(
  draft: Draft,
  docs: ServerDocs,
  v: VendorId,
  preset: CapacityPresetId
): Draft {
  let next = draft
  for (const [plan, row] of Object.entries(
    presetPart(presetTable(docs, v, preset)) ?? {}
  )) {
    for (const [field, value] of Object.entries(row)) {
      const path = `${CAPACITY_ROOT}.${plan}.${field}`
      next = withChange(next, docs, v, path, value)
    }
  }
  return next
}

/** 一家的容量横条共用一个刻度，才能互相比较。 */
export function capacityScale(
  docs: ServerDocs,
  draft: Draft,
  v: VendorId
): number {
  return Math.max(
    1,
    ...[
      capacityTable(docs, v, draft),
      presetTable(docs, v, 'high_concurrency') ?? {},
    ]
      .flatMap((table) => Object.values(table))
      .flatMap((plan) => Object.values(plan))
      .filter((n): n is number => typeof n === 'number')
  )
}

/* ---------- 保存 ---------- */

/** 接口整个替换的小对象：改其中一项也要把整个对象交回去。 */
const WHOLE_OBJECTS = [
  /^quota\.weekly_split$/,
  /^codex\.protocols\.openai\.responses$/,
]

export type SaveRequests = {
  routing: Obj | null
  capacity: Obj | null
  own: Partial<Record<OwnSource, Obj>>
}

/** 只放这个范围里改过的设置，其他厂牌不会出现在请求里。 */
export function buildRequests(
  docs: ServerDocs,
  draft: Draft,
  scope: ScopeId
): SaveRequests {
  const body: Obj = {}
  const own: SaveRequests['own'] = {}
  let capacity: Obj | null = null
  for (const [path, value] of Object.entries(draft[scope] ?? {})) {
    if (isCapacity(path)) {
      const v = scope as VendorId
      capacity ??= {
        capacity_action: 'save',
        capacity_vendor: v,
        capacity_defaults: capacityTable(docs, v, draft),
        expected_defaults: capacityTable(docs, v),
      }
      continue
    }
    const row = findRow(scope, path)
    if (value === null && row?.t === 'text' && row.clearWith) {
      setIn(body, pathKeys(row.clearWith), true)
      continue
    }
    const raw = row?.write ? row.write(value) : value
    const target = ownSource(path)
    if (target) {
      own[target.source] = { ...own[target.source], [target.key]: raw }
      continue
    }
    const keys = pathKeys(path)
    const parentPath = path.startsWith('codex.protocols.')
      ? path
      : path.slice(0, path.lastIndexOf('.'))
    if (WHOLE_OBJECTS.some((pattern) => pattern.test(parentPath))) {
      const parent = keys.slice(0, -1)
      if (getIn(body, parent) === undefined) {
        setIn(body, parent, { ...(getIn(docs.routing, parent) as Obj) })
      }
    }
    if (path.includes('.redaction.kinds.')) {
      const parent = keys.slice(0, -1)
      if (getIn(body, parent) === undefined) {
        setIn(
          body,
          parent,
          Object.fromEntries(
            REDACTION_KINDS.map(([kind]) => [
              kind,
              currentValue(docs, draft, scope, [...parent, kind].join('.')),
            ])
          )
        )
      }
    }
    setIn(body, keys, raw)
    // 入口以前被设成「拒绝」时，打开要同时换回能用的模式。
    if (path.startsWith('gemini.protocols.') && raw === true) {
      const entry = keys.slice(0, -1)
      if (getIn(docs.routing, [...entry, 'mode']) === 'reject') {
        const native = entry[entry.length - 1].startsWith('google.')
        setIn(body, [...entry, 'mode'], native ? 'native' : 'convert')
      }
    }
  }
  const solver = getIn(body, ['oauth', 'captcha_solver'])
  if (isRecord(solver) && solver.base_url === '' && !solver.client_key) {
    delete solver.client_key
    solver.clear_client_key = true
  }
  return { routing: Object.keys(body).length ? body : null, capacity, own }
}

/** 几项设置之间的约束，返回要显示的原因和对应的 path。 */
export function crossFieldProblem(
  docs: ServerDocs,
  draft: Draft,
  scope: ScopeId
): { path: string; message: string } | null {
  const changed = draft[scope] ?? {}
  const get = (path: string) => currentValue(docs, draft, scope, path)
  const touched = (prefix: string) =>
    Object.keys(changed).some((path) => path.startsWith(prefix))

  if (scope !== 'system' && touched(`vendors.${scope}.redaction.`)) {
    const p = (key: string) => `vendors.${scope}.redaction.${key}`
    const filled = (key: string) => {
      const list = get(p(key))
      return Array.isArray(list) && list.length > 0
    }
    if (
      get(p('enabled')) === true &&
      get(p('secrets')) === false &&
      get(p('personal')) === false &&
      !filled('words') &&
      !filled('rules')
    ) {
      return {
        path: p('enabled'),
        message: '至少选一类要替换的内容。',
      }
    }
  }
  if (touched('quota.exhaustion_guard')) {
    const soft = get('quota.exhaustion_guard_new_session')
    const hard = get('quota.exhaustion_guard_stop')
    if (typeof soft === 'number' && typeof hard === 'number' && soft > hard) {
      return {
        path: 'quota.exhaustion_guard_stop',
        message: '不能低于「到此不接新会话」。',
      }
    }
  }
  if (touched('logging.')) {
    const keep = get('logging.retain_days')
    const debug = get('logging.debug_retain_days')
    if (typeof keep === 'number' && typeof debug === 'number' && debug > keep) {
      return {
        path: 'logging.debug_retain_days',
        message: `不能比日志保留的 ${keep} 天更长。`,
      }
    }
    const attempts = get('logging.attempts_retain_days')
    if (
      typeof keep === 'number' &&
      typeof attempts === 'number' &&
      attempts > keep
    ) {
      return {
        path: 'logging.attempts_retain_days',
        message: `不能比日志保留的 ${keep} 天更长。`,
      }
    }
    const archiveDays = get('logging.archive_retain_days')
    if (
      typeof keep === 'number' &&
      typeof archiveDays === 'number' &&
      archiveDays < keep
    ) {
      return {
        path: 'logging.archive_retain_days',
        message: `不能短于详细日志保留的 ${keep} 天。`,
      }
    }
  }
  if (touched('gemini.pool.min_warm_slots')) {
    const warm = get('gemini.pool.min_warm_slots')
    const geminiCapacities = Object.values(
      capacityRows(docs.routing?.[CAPACITY_ROOT], 'google')
    )
      .map((row) => row.max_concurrency)
      .filter((n): n is number => typeof n === 'number')
    const maxConc = geminiCapacities.length
      ? Math.max(...geminiCapacities)
      : undefined
    if (
      typeof warm === 'number' &&
      typeof maxConc === 'number' &&
      warm > maxConc
    ) {
      return {
        path: 'gemini.pool.min_warm_slots',
        message: `不能超过套餐最大并发 ${maxConc}。`,
      }
    }
  }
  if (touched('oauth.captcha_solver.')) {
    const url = String(get('oauth.captcha_solver.base_url') ?? '')
    const keySet =
      Boolean(changed['oauth.captcha_solver.client_key']) ||
      getIn(docs.routing, ['oauth', 'captcha_solver', 'client_key_set']) ===
        true
    if (url && !keySet) {
      return {
        path: 'oauth.captcha_solver.client_key',
        message: '地址和密钥要一起填。',
      }
    }
    if (!url && changed['oauth.captcha_solver.client_key']) {
      return {
        path: 'oauth.captcha_solver.base_url',
        message: '地址和密钥要一起填。',
      }
    }
  }
  return null
}

/* ---------- 保存后的真实结果 ---------- */

type GeminiSync = {
  ok?: boolean
  shards_updated?: number
  shards_total?: number
  code?: string
}
export type CapacityStats = {
  ws_warm_status?: 'applied' | 'failed' | 'unsupported' | 'not_running'
  updated: number
  skipped: number
  failed: number
  /** 只有 Google 返回。 */
  gemini_synced?: boolean
}
/** PUT 的回执。gemini_sync、kernel_persona、telemetry_sync 在 GET 里没有。 */
export type RoutingReceipt = Obj & {
  applied?: boolean
  ws_warm_reload?: {
    status: 'applied' | 'unsupported' | 'not_running' | 'failed'
    effective?: {
      warm_target: number
      sticky_ttl_ms: number
      warm_account_limit: number
    }
  }
  routing_version?: number | null
  gemini_sync?: GeminiSync | null
  kernel_persona?: { updated?: number; skipped?: number } | null
  telemetry_sync?: { updated?: number; failed?: string[] } | null
  capacity_stats?: CapacityStats
}

export type Mismatch = { path: string; live: unknown }
export type SaveOutcome =
  /** 接口确认网关已经在用。 */
  | { kind: 'applied'; version: number | null; notes: string[] }
  /** 存下了，但网关还在用原来的值。 */
  | { kind: 'stale'; mismatches: Mismatch[]; notes: string[] }
  /** Google 有进程没有更新。 */
  | { kind: 'partial'; updated?: number; total?: number; notes: string[] }
  /** 这几项走的接口不返回生效状态，只能说已保存。 */
  | { kind: 'saved'; notes: string[] }

/** 一次请求交了哪些设置，以及它自己的回执。 */
export type SavedPart = {
  submitted: Record<string, unknown>
  receipt: RoutingReceipt
}

/** 只看接口回了什么：没有明确说生效，就不能说已生效。 */
export function saveOutcome(
  scope: ScopeId,
  parts: readonly SavedPart[],
  ownNotes: readonly string[] = []
): SaveOutcome {
  const notes = [...ownNotes]
  if (!parts.length) return { kind: 'saved', notes }
  let partial: Extract<SaveOutcome, { kind: 'partial' }> | null = null
  let applied = true
  const mismatches: Mismatch[] = []
  for (const { submitted, receipt } of parts) {
    const skipped = Number(receipt.kernel_persona?.skipped ?? 0)
    if (skipped > 0) notes.push(`${skipped} 个实例没有同步。`)
    const failed = receipt.telemetry_sync?.failed ?? []
    if (failed.length) {
      notes.push(`${failed.length} 个实例的遥测没有更新：${failed.join('、')}`)
    }
    if (
      scope === 'openai' &&
      (receipt.capacity_stats || Object.keys(submitted).some(isCapacity)) &&
      receipt.capacity_stats?.ws_warm_status !== 'applied'
    ) {
      partial ??= { kind: 'partial', notes }
      const status = receipt.capacity_stats?.ws_warm_status
      notes.push(
        status === 'unsupported'
          ? '请升级共享内核后重新同步账号预热上限。'
          : status === 'not_running'
            ? '共享内核未运行，账号预热上限将在注册时读取。'
            : '账号预热上限未确认，请重新同步。'
      )
    }
    const warm = receipt.ws_warm_reload
    if (
      scope === 'openai' &&
      (warm ||
        Object.keys(submitted).some(
          (path) =>
            path.startsWith('vendors.openai.session.') ||
            [
              'codex.upstream_transport',
              'codex.quota.max_sessions',
              'vendors.openai.scheduler.websocket_enabled',
              'vendors.openai.scheduler.max_primary_sessions',
              'vendors.openai.scheduler.account_max_concurrency',
            ].includes(path)
        ))
    ) {
      if (warm?.status !== 'applied' || warm.effective?.warm_target !== 0) {
        partial ??= { kind: 'partial', notes }
        if (warm?.status === 'unsupported')
          notes.push(
            '当前内核不支持热更新。请使用支持此功能的共享内核，再重新同步。'
          )
        else if (warm?.status === 'not_running')
          notes.push('共享内核未运行。下次启动会读取已保存的设置。')
        else notes.push('未确认共享内核已更新。请检查内核状态后重新同步。')
      }
    }
    const sync = receipt.gemini_sync
    if (
      scope === 'google' &&
      (sync?.ok === false || receipt.capacity_stats?.gemini_synced === false)
    ) {
      partial ??= {
        kind: 'partial',
        updated: sync?.shards_updated,
        total: sync?.shards_total,
        notes,
      }
    }
    if (receipt.applied !== true) applied = false
    for (const [path, value] of Object.entries(submitted)) {
      const row = findRow(scope, path)
      // 密钥不回显，只看 applied。
      if (!row || (row.t === 'text' && (row.secret || row.echo))) continue
      const live = serverValue({ routing: receipt }, scope, path)
      if (sameValue(live, value)) continue
      if (receipt.applied === true) {
        // 网关已经用上，只是后端把填的值改成了别的。
        notes.push(`「${row.label}」实际是 ${displayValue(row, live)}。`)
      } else mismatches.push({ path, live })
    }
  }
  if (partial) return partial
  if (!applied) return { kind: 'stale', mismatches, notes }
  const last = parts[parts.length - 1].receipt
  return { kind: 'applied', version: last.routing_version ?? null, notes }
}
