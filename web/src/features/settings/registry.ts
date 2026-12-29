/**
 * 设置登记表：每项设置属于哪个厂牌、叫什么、对应接口哪个字段、允许填多少。
 * 页面、改动计数、保存请求都从这里取，字段以 docs/vendor-routing.md 为准。
 * 这里不写默认值：接口没有返回的字段，页面照实显示「没有读到」。
 */
import {
  Activity,
  Archive,
  BellRing,
  Forward,
  Gauge,
  HardDrive,
  Info,
  Link2,
  MessageSquare,
  Network,
  RadioTower,
  ScrollText,
  Server,
  ShieldCheck,
  Wrench,
  type LucideIcon,
} from 'lucide-react'
import { validTimezone } from '@/lib/timezone'
import { sessionLimitMax } from './quota-values'

export type VendorId = 'anthropic' | 'openai' | 'google'
export type ScopeId = VendorId | 'system'

export const VENDOR_IDS: readonly VendorId[] = ['anthropic', 'openai', 'google']
export const SCOPE_LABELS: Record<ScopeId, string> = {
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
  system: '系统',
}

/** 需要专门界面的设置或操作，由 slots.tsx 按名字渲染。 */
export type SlotId =
  | 'redaction-rules'
  | 'brand-rules'
  | 'waf-rules'
  | 'foreign-session-pools'
  | 'thinking-signatures'
  | 'thinking-signature-accounts'
  | 'probe-models'
  | 'cache-models'
  | 'usage-accounts'
  | 'quota-accounts'
  | 'outbound-profile'
  | 'client-releases'
  | 'telemetry-instances'
  | 'forward-accounts'
  | 'forward-endpoints'
  | 'notify-channels'
  | 'backup-records'
  | 'about'

type RowBase = {
  label: string
  path: string
  /** 一句话说明改了会怎样；名称能说清的不写。 */
  hint?: string
  /** 上级开关或选项的 path；数组表示任一开启/保留即可，全关时本项不可改。 */
  needs?: string | readonly string[]
  /** 接口原始值与页面取值不同形时的互转。 */
  read?: (raw: unknown) => unknown
  write?: (value: unknown) => unknown
}

export type SwitchRow = RowBase & {
  t: 'switch'
  onValue?: unknown
  offValue?: unknown
  /** 关闭前要先确认。 */
  confirmOff?: 'waf'
}
export type NumRow = RowBase & {
  t: 'num'
  unit: string
  /** 显示值 × scale = 接口原始值。min / max / gap 都是显示值。 */
  scale: number
  min: number
  max: number
  /** 允许填 0，否则至少填 gap。 */
  gap?: number
  /** 允许留空，接口存 null，页面显示这几个字。 */
  empty?: string
  /** 「一次请求最多用几个账号」的 path，超过时提示实际能换几次。 */
  cappedBy?: string
  /** 另有一个会变的上限，在 routing 的这个位置。 */
  maxAt?: string
  /** 接口本身存小数。 */
  decimal?: boolean
  /** 表格里的一格。 */
  cell?: boolean
}
export type DurationRow = RowBase & {
  t: 'dur'
  /** 单位都是秒。 */
  min: number
  max: number
}
export type ChoiceRow = RowBase & {
  t: 'choice'
  options: readonly (readonly [
    value: string | number | boolean | null,
    label: string,
  ])[]
  /** 选中后显示的一句话。 */
  say?: Record<string, string>
}
export type TextRow = RowBase & {
  t: 'text'
  required?: boolean
  maxLength?: number
  placeholder?: string
  /** 接口只回「有没有配置」，这里是那个标志的 path。 */
  secretFlag?: string
  secret?: boolean
  /** 接口会回显遮住密码的值，显示成输入框里的提示。 */
  echo?: boolean
  /** 移除已保存的值时要交的字段；这时本项的值是 null。 */
  clearWith?: string
  check?: (text: string) => string | null
  /** 能保存但要提醒的情况。 */
  warn?: (text: string) => string | null
}
export type LinesRow = RowBase & {
  t: 'lines'
  required?: boolean
  check?: (lines: string[]) => string | null
}
export type TableRow = RowBase & {
  t: 'table'
  kind: 'capacity' | 'tiers' | 'daily'
  head: readonly string[]
  body: readonly { label: string; cells: readonly NumRow[] }[]
}
export type SlotRow = RowBase & {
  t: 'slot'
  slot: SlotId
  /** 有这个字时先显示按钮，点开再加载。 */
  action?: string
  /** 名单为空时的意思。 */
  all?: string
}
export type SettingRow =
  | SwitchRow
  | NumRow
  | DurationRow
  | ChoiceRow
  | TextRow
  | LinesRow
  | TableRow
  | SlotRow

export type SettingGroup = {
  title: string
  note?: string
  rows: readonly SettingRow[]
}
export type SettingPage = {
  id: string
  label: string
  icon: LucideIcon
  basic: readonly SettingGroup[]
  more: readonly SettingGroup[]
  /** 页面标题旁的实际状态，以及只在这一页出现的操作区。 */
  status?: 'redaction' | 'host'
  panel?: 'probe' | 'host'
}
export type SettingScope = {
  id: ScopeId
  label: string
  pages: readonly SettingPage[]
}

type Opt<T extends SettingRow> = Partial<Omit<T, 't' | 'label' | 'path'>>
type Falsy = false | null | undefined

export const S = (
  label: string,
  path: string,
  o: Opt<SwitchRow> = {}
): SwitchRow => ({
  t: 'switch',
  label,
  path,
  ...o,
})
export const N = (
  label: string,
  path: string,
  unit: string,
  min: number,
  max: number,
  o: Opt<NumRow> = {}
): NumRow => ({ t: 'num', label, path, unit, min, max, scale: 1, ...o })
/** 接口存毫秒、页面填秒；min / max 按接口的毫秒写。 */
const SEC = (
  label: string,
  path: string,
  minMs: number,
  maxMs: number,
  o: Opt<NumRow> = {}
): NumRow =>
  N(label, path, '秒', minMs / 1000, maxMs / 1000, { scale: 1000, ...o })
const PCT = (
  label: string,
  path: string,
  min: number,
  max: number,
  o: Opt<NumRow> = {}
): NumRow => N(label, path, '%', min, max, { scale: 0.01, ...o })
const D = (
  label: string,
  path: string,
  min: number,
  max: number,
  o: Opt<DurationRow> = {}
): DurationRow => ({ t: 'dur', label, path, min, max, ...o })
export const C = (
  label: string,
  path: string,
  options: ChoiceRow['options'],
  o: Opt<ChoiceRow> = {}
): ChoiceRow => ({ t: 'choice', label, path, options, ...o })
export const T = (
  label: string,
  path: string,
  o: Opt<TextRow> = {}
): TextRow => ({
  t: 'text',
  label,
  path,
  ...o,
})
export const L = (
  label: string,
  path: string,
  o: Opt<LinesRow> = {}
): LinesRow => ({
  t: 'lines',
  label,
  path,
  ...o,
})
const X = (
  label: string,
  path: string,
  slot: SlotId,
  o: Opt<SlotRow> = {}
): SlotRow => ({ t: 'slot', label, path, slot, ...o })
export const G = (
  title: string,
  rows: readonly (SettingRow | Falsy)[],
  note?: string
): SettingGroup => ({
  title,
  note,
  rows: rows.filter((row): row is SettingRow => Boolean(row)),
})
const groups = (list: readonly (SettingGroup | Falsy)[]): SettingGroup[] =>
  list.filter((group): group is SettingGroup => Boolean(group))

/* ---------- 套餐容量 ---------- */

/** 画哪些套餐、哪些列由接口返回决定，这里只有名称和先后。 */
const CAPACITY_PREFIX: Record<VendorId, string> = {
  anthropic: 'anthropic_',
  openai: 'openai_',
  google: 'gemini_',
}
const CAPACITY_FIELDS: Record<string, string> = {
  max_concurrency: '并发',
  session_slots: '会话位',
  max_sessions: '会话位',
  max_subagents_per_session: '每会话子代理',
  sticky_overflow: '老会话可超出',
  ws_warm_target: '每账号 WS 预热数',
}
const CAPACITY_PLANS: Record<string, string> = {
  anthropic_pro: 'Pro',
  anthropic_max: 'Max 5x',
  anthropic_ultra: 'Max 20x',
  anthropic_team_premium: 'Team Premium',
  openai_plus: 'Plus / Business',
  openai_pro_lite: 'Pro Lite（$100）',
  openai_pro: 'Pro（$200）',
  openai_pro_ultra: 'Pro Ultra（$500）',
  openai_business_premium: 'Business Premium',
  gemini_starter: 'Starter',
  gemini_pro: 'Pro',
  gemini_ultra_100: 'Ultra（$100）',
  gemini_ultra_200: 'Ultra（$200）',
  gemini_teams_premium: 'Teams Premium',
}

export const CAPACITY_ROOT = 'capacity_defaults'

export type CapacityTable = Record<string, Record<string, unknown>>

/** 从接口的整张表里取这一家的全部行，字段原样保留。 */
export function capacityRows(table: unknown, v: VendorId): CapacityTable {
  return Object.fromEntries(
    Object.entries(isRecord(table) ? table : {}).filter(
      (entry): entry is [string, Record<string, unknown>] =>
        entry[0].startsWith(CAPACITY_PREFIX[v]) && isRecord(entry[1])
    )
  )
}

/** 与后端 capacity::validate 一致。 */
function capacityRange(plan: string, field: string): [number, number] {
  if (field === 'ws_warm_target') return [0, 128]
  if (field === 'sticky_overflow') {
    return [0, sessionLimitMax(plan.startsWith(CAPACITY_PREFIX.openai))]
  }
  if (field === 'max_subagents_per_session') return [0, 20]
  if (field === 'session_slots') return [1, 20]
  if (field === 'max_concurrency' && plan.startsWith('gemini_')) return [1, 64]
  return [1, 256]
}

function capacityCell(plan: string, field: string): NumRow {
  return N(
    `${CAPACITY_PLANS[plan] ?? plan} ${CAPACITY_FIELDS[field] ?? field}`,
    `${CAPACITY_ROOT}.${plan}.${field}`,
    '',
    ...capacityRange(plan, field),
    { cell: true }
  )
}

/** 不认识的行和字段没有名称可用，不画，保存时仍原样带回。 */
export function capacityView(rows: CapacityTable): {
  head: string[]
  body: TableRow['body']
  overflow: boolean
} {
  const fields = Object.keys(CAPACITY_FIELDS).filter((field) =>
    Object.values(rows).some((row) => field in row)
  )
  return {
    head: fields.map((field) => CAPACITY_FIELDS[field]),
    body: Object.keys(CAPACITY_PLANS)
      .filter((plan) => plan in rows)
      .map((plan) => ({
        label: CAPACITY_PLANS[plan],
        cells: fields.map((field) => capacityCell(plan, field)),
      })),
    overflow: fields.includes('sticky_overflow'),
  }
}

const CAPACITY_TABLE: TableRow = {
  t: 'table',
  kind: 'capacity',
  label: '套餐容量',
  path: CAPACITY_ROOT,
  head: [],
  body: [],
}

const TIERS_TABLE: TableRow = {
  t: 'table',
  kind: 'tiers',
  label: '用量上限',
  path: 'tiers',
  head: ['5 小时', '每周', '每分钟请求（0 不限）'],
  body: (
    [
      ['default', '默认'],
      ['pro', 'Pro'],
      ['max', 'Max'],
    ] as const
  ).map(([tier, label]) => ({
    label,
    cells: [
      PCT(`${label} 5 小时`, `tiers.${tier}.limit_5h`, 30, 100, { cell: true }),
      PCT(`${label} 每周`, `tiers.${tier}.limit_7d`, 30, 100, { cell: true }),
      N(`${label} 每分钟请求`, `tiers.${tier}.max_rpm`, '次', 0, 100000, {
        cell: true,
      }),
    ],
  })),
}

const DAILY_GATE = 'quota.daily_session_gate'
const DAILY_TABLE: TableRow = {
  t: 'table',
  kind: 'daily',
  label: '新会话上限',
  path: DAILY_GATE,
  needs: `${DAILY_GATE}.enabled`,
  head: ['每日（0 不限）', '每小时（0 不限）'],
  body: (
    [
      ['default', '默认'],
      ['pro', 'Pro'],
      ['max_5x', 'Max 5x'],
      ['max_20x', 'Max 20x'],
      ['team', 'Team'],
      ['enterprise', 'Enterprise'],
    ] as const
  ).map(([tier, label]) => ({
    label,
    cells: [
      N(
        `${label} 每日新会话`,
        `${DAILY_GATE}.tier_limits.${tier}`,
        '个',
        0,
        100000,
        { cell: true }
      ),
      N(
        `${label} 每小时新会话`,
        `${DAILY_GATE}.hourly_tier_limits.${tier}`,
        '个',
        0,
        100000,
        { cell: true }
      ),
    ],
  })),
}

/* ---------- 调度 ---------- */

function scheduler(v: VendorId): SettingPage {
  const p = (key: string) => `vendors.${v}.scheduler.${key}`
  const a = v === 'anthropic'
  const o = v === 'openai'
  const g = v === 'google'
  return {
    id: 'scheduler',
    label: '调度',
    icon: Gauge,
    basic: groups([
      G('选号', [
        C(
          '分配策略',
          p('strategy'),
          [
            ['balanced', '平衡'],
            ['fill', '填充'],
            ['cache_first', '缓存优先'],
          ],
          {
            say: {
              balanced: '请求平摊给各个账号。',
              fill: '先用满一个账号，再用下一个。',
              cache_first: g
                ? '优先选有缓存的账号（宿主分片内按平衡运行）。'
                : '优先选有缓存的账号。',
            },
          }
        ),
        N('最多换号', p('max_account_switches'), '次', 0, 20, {
          cappedBy: p('max_accounts_per_request'),
        }),
      ]),
      G(
        '排队',
        [
          N('排队上限', p('queue_max'), '个', g ? 0 : 1, g ? 64 : 999),
          SEC('最长等待', p('queue_timeout_ms'), g ? 100 : 0, 600000),
        ],
        a ? '自定义分组池优先使用池自身设置。' : undefined
      ),
      G(
        '套餐容量',
        [CAPACITY_TABLE],
        `单独改过的账号保留自己的上限。${a ? '内核只开「会话位 + 老会话可超出」个槽，并发设得更高不会生效。' : ''}`
      ),
      a &&
        G(
          '用量上限',
          [
            TIERS_TABLE,
            X('单独设置过的账号', '@quota-accounts', 'quota-accounts', {
              action: '查看',
            }),
          ],
          '用到这个比例就停止派单。'
        ),
      o &&
        G(
          '用量上限',
          [
            PCT('5 小时用量', 'codex.quota.limit_5h', 30, 100),
            PCT('每周用量', 'codex.quota.limit_7d', 30, 100),
            N('每分钟请求', 'codex.quota.max_rpm', '次', 0, 1000000, {
              hint: '0 不限。',
            }),
          ],
          '用到这个比例就停止派单。'
        ),
    ]),
    more: groups([
      G('账号', [
        !o && S('快重置的账号先用', p('reset_priority')),
        N(
          '主会话上限',
          p('max_primary_sessions'),
          '个',
          1,
          sessionLimitMax(o),
          {
            empty: o ? '不限' : '按套餐',
          }
        ),
        !a &&
          N(
            '每会话子代理上限',
            p('max_subagents_per_session'),
            '个',
            0,
            sessionLimitMax(o),
            { empty: '不限' }
          ),
        o &&
          N('单账号并发上限', p('account_max_concurrency'), '个', 1, 1024, {
            empty: '不限',
          }),
        o &&
          N('单账号会话上限', 'codex.quota.max_sessions', '个', 0, 256, {
            hint: '0 不限。老会话可多进几个，见套餐容量的「老会话可超出」。',
          }),
        o &&
          N(
            '每日新会话上限',
            'codex.quota.daily_session_limit',
            '个',
            0,
            100000,
            { hint: '0 不限。' }
          ),
        o &&
          N('每日生图上限', 'codex.quota.daily_image_limit', '张', 0, 100000, {
            hint: '每个账号每天最多生成多少张，0 不限。到上限后只停生图，对话不受影响。',
          }),
        o &&
          PCT('只接老会话的起点', 'codex.quota.new_session_ratio', 0, 100, {
            gap: 30,
            hint: '用量到这里后不再接新会话，0 关闭。',
          }),
        C('凭据异常的账号', p('credential_health'), [
          ['enforce', '停用'],
          ['shadow', '只记录'],
          ['off', '忽略'],
        ]),
      ]),
      G('重试', [
        N(
          '一次请求最多用几个账号',
          p('max_accounts_per_request'),
          '个',
          1,
          16,
          { hint: '含第一个账号。' }
        ),
        N('最多尝试', p('max_total_attempts'), '次', 1, 100),
        SEC('重试总时限', p('total_retry_deadline_ms'), 1, 3600000),
        N('同一账号重试', p('max_same_account_retries'), '次', 0, 100),
        N('重试间隔', p('same_account_retry_delay_ms'), '毫秒', 0, 600000),
        SEC(
          '超过多久不再重试同一账号',
          p('same_account_retry_max_hop_ms'),
          0,
          3600000,
          { hint: '按上一次耗时算，0 不重试同一账号。' }
        ),
        !g && S('先在原账号上重试', p('keep_session_home')),
        !g &&
          N(
            '原账号忙时，隔多久再试',
            p('home_slot_busy_retry_ms'),
            '毫秒',
            0,
            600000
          ),
        !g &&
          SEC(
            '原账号忙时，最多等',
            p('home_slot_busy_max_wait_ms'),
            0,
            3600000,
            { hint: '0 等到请求截止。' }
          ),
      ]),
      G('超时与保活', [
        SEC('等首字', p('first_byte_timeout_ms'), 100, 3600000),
        SEC('输出中断', p('stream_idle_timeout_ms'), g ? 100 : 30000, 3600000, {
          hint: '这么久没有新内容就断开。',
        }),
        SEC('排队多久后开始保活', p('queue_keepalive_delay_ms'), 0, 90000),
        SEC('输出时保活间隔', p('stream_keepalive_ms'), 0, 3600000, {
          hint: '0 关闭。',
        }),
        N('取消后等用量回报', p('cancel_drain_timeout_ms'), '毫秒', 0, 5000),
      ]),
      (o || a) &&
        G('连接', [
          o &&
            S('WebSocket', p('websocket_enabled'), {
              hint: '关闭后全部走 HTTP。',
            }),
          o &&
            C(
              '上游连接',
              'codex.upstream_transport',
              [
                ['prefer_websocket', '优先 WebSocket'],
                ['http', '只用 HTTP'],
              ],
              { needs: p('websocket_enabled') }
            ),
          a && S('工具参数边生成边下发', p('eager_tool_streaming')),
          a &&
            C('输出方式', p('delivery_mode'), [
              ['realtime', '实时'],
              ['verified', '校验后'],
            ]),
        ]),
      a &&
        G('用量保护', [
          S('5 小时上限生效', 'quota.block_on_5h'),
          S('每周上限生效', 'quota.block_on_7d'),
          PCT('老会话用量可超出', 'quota.gate_overshoot', 0, 10),
          S('不把额度用到底', 'quota.exhaustion_guard'),
          PCT('到此不接新会话', 'quota.exhaustion_guard_new_session', 50, 99, {
            needs: 'quota.exhaustion_guard',
          }),
          PCT('到此完全停用', 'quota.exhaustion_guard_stop', 50, 100, {
            needs: 'quota.exhaustion_guard',
          }),
          PCT('离上限多近算快到', 'quota.critical_band', 0, 15, {
            hint: '到这一段后，新会话优先给其他账号。',
          }),
          S('快到上限时拦大请求', 'quota.guard_large_cold'),
          N(
            '多大算大请求',
            'quota.large_cold_uncached_tokens',
            '千 token',
            20,
            500,
            { scale: 1000, needs: 'quota.guard_large_cold' }
          ),
        ]),
      a &&
        G('Fable', [
          S('只派给 Max、Team Premium 和 API Key', p('fable_requires_max')),
          S('单独计算每周上限', p('fable_7d_gate')),
          S('和其他模型分开每周额度', 'quota.weekly_split.enabled'),
          PCT('Fable 占比', 'quota.weekly_split.fable_share', 0, 100, {
            needs: 'quota.weekly_split.enabled',
          }),
        ]),
      a &&
        G('新会话上限', [
          S('限制新会话数', `${DAILY_GATE}.enabled`),
          T('每日重置时区', `${DAILY_GATE}.reset_timezone`, {
            required: true,
            needs: `${DAILY_GATE}.enabled`,
            check: (text) =>
              validTimezone(text) === text
                ? null
                : '请填时区名，例如 Asia/Shanghai',
          }),
          DAILY_TABLE,
        ]),
      a &&
        G('实例', [
          S('提前预热', 'inference.prewarm_enabled'),
          C(
            '构建并发',
            'inference.mode_b_builder_profile',
            [
              ['auto', '自动'],
              ['eco', '单路'],
              ['balanced', '均衡'],
              ['performance', '高'],
            ],
            { hint: '越高越快，占用越多内存。' }
          ),
          N('构建并发上限', 'inference.mode_b_max_builders', '路', 1, 20, {
            empty: '自动',
          }),
        ]),
    ]),
  }
}

/* ---------- 会话 ---------- */

export const FOREIGN_SESSION_PATH =
  'vendors.anthropic.session.reject_foreign_session'
export const FOREIGN_SESSION_MODES = [
  ['off', '关闭'],
  ['observe', '观察'],
  ['enforce', '拒绝'],
] as const

function session(v: VendorId): SettingPage {
  const p = (key: string) => `vendors.${v}.session.${key}`
  const s = (key: string) => `vendors.${v}.scheduler.${key}`
  const a = v === 'anthropic'
  const g = v === 'google'
  return {
    id: 'session',
    label: '会话',
    icon: MessageSquare,
    basic: groups([
      G('会话保持', [
        S('同一会话回到原账号', p('enabled')),
        D('保持时长', p('session_ttl_seconds'), g ? 0 : 60, 604800, {
          needs: p('enabled'),
          hint:
            v === 'openai'
              ? '每次实际请求重新计时，心跳和预热不续期。保存后同步热连接保留时长，关闭会话保持后不再延长。'
              : undefined,
        }),
        C('原账号忙时', p('session_overflow_policy'), [
          ['wait_then_spill', '等一会再换'],
          ['spill_immediately', '立即换号'],
          ['strict', '不换号'],
        ]),
      ]),
      a &&
        G('思考签名', [
          C(
            '入站请求思考签名',
            'compatibility.preserve_thinking_signatures',
            [
              [true, '不剥离'],
              [false, '剥离'],
            ],
            {
              read: (raw) => raw === true,
              say: {
                true: '正常请求保留历史思考签名。',
                false: '正常请求剥离历史思考签名。',
              },
            }
          ),
          C(
            '切换槽位思考签名',
            'compatibility.preserve_thinking_signatures_on_switch',
            [
              [true, '不剥离'],
              [false, '剥离'],
            ],
            {
              read: (raw) => (raw == null ? false : raw),
              say: {
                true: '切换槽位或换号时保留历史思考签名。',
                false: '切换槽位或换号时剥离历史思考签名，避免跨账号报错。',
              },
            }
          ),
          S('随机替换思考签名', 'anthropic.thinking_signature_pool.enabled', {
            read: (raw) => raw === true,
            hint: '开启后，每次入站 Anthropic 请求携带的思考签名都会从下方思考指纹库随机替换；未携带思考签名的请求不会主动添加。',
          }),
          X(
            '思考指纹库',
            'anthropic.thinking_signature_pool.signatures',
            'thinking-signatures',
            {
              read: (raw) => (Array.isArray(raw) ? raw : []),
              all: '还没有指纹',
              hint: '支持导入 JSON 文件或粘贴文本识别单个指纹块添加；一条对话包含多个签名时会分别随机替换。',
            }
          ),
          X(
            '生效账号',
            'anthropic.thinking_signature_pool.account_ids',
            'thinking-signature-accounts',
            {
              needs: 'anthropic.thinking_signature_pool.enabled',
              read: (raw) => (Array.isArray(raw) ? raw : []),
              all: '全部账号',
              hint: '不选时对全部 Anthropic 账号生效；勾选后仅对指定账号执行思考签名随机替换。',
            }
          ),
          S('签名报错时自动修复', s('signature_repair'), {
            needs: [
              'compatibility.preserve_thinking_signatures',
              'compatibility.preserve_thinking_signatures_on_switch',
              'anthropic.thinking_signature_pool.enabled',
            ],
            hint: '保留或随机替换签名触发上游报错时，清理出错的历史后重试一次。',
          }),
        ]),
      g &&
        G('思考签名', [
          S(
            '保留历史思考签名',
            'compatibility.craggemini_preserve_thought_signatures',
            { hint: '仅对 CRAGGemini 链路生效。' }
          ),
        ]),
      a &&
        G('缓存', [
          C(
            '提示词缓存时长',
            'compatibility.cache_ttl',
            [
              ['5m', '5 分钟'],
              ['1h', '1 小时'],
            ],
            { hint: '只影响新会话。' }
          ),
        ]),
    ]),
    more: groups([
      G('会话保持', [
        S('同一设备回到原账号', p('machine_enabled')),
        D('设备保持时长', p('machine_ttl_seconds'), 60, 2592000, {
          needs: p('machine_enabled'),
        }),
        SEC('原账号忙时最多等', p('session_busy_wait_ms'), 0, 30000),
        S('换号后以新账号为准', p('session_affinity_first')),
        S('原账号不支持该模型时，只临时借用', p('keep_pin_on_model_gate')),
      ]),
      G('会话排队', [
        N('每会话排队上限', p('session_queue_max'), '个', 1, 128),
        SEC('最长等待', p('session_queue_timeout_ms'), 1000, 300000),
        S('无会话标识的请求也排队', p('gate_derived_sessions')),
        v === 'openai' &&
          S('同一会话允许并行', p('skip_session_gate'), {
            hint: '续接上一条回复的请求仍会串行。',
          }),
      ]),
      G('变慢时换号', [
        S('原账号变慢或出错多时换号', p('sticky_escape_enabled')),
        SEC('首字慢于', p('sticky_escape_ttft_ms'), 0, 3600000, {
          needs: p('sticky_escape_enabled'),
        }),
        PCT('错误率高于', p('sticky_escape_error_rate'), 0, 100, {
          needs: p('sticky_escape_enabled'),
        }),
        SEC('换过后多久内不再换', p('sticky_escape_cooldown_ms'), 0, 3600000, {
          needs: p('sticky_escape_enabled'),
        }),
      ]),
      !g &&
        G('身份', [
          C(
            '发给上游的会话标识',
            p('outbound_session'),
            [
              ['rebuild', '重新生成'],
              ['passthrough', '用客户端的'],
            ],
            a
              ? {
                  hint: '托管 CRAG/SHM 槽位始终重新生成；仅直连/非托管路径按客户端透传。',
                }
              : undefined
          ),
          v === 'openai' &&
            S('按 API Key 隔离会话标识', 'codex.session_isolation_by_key', {
              hint: '不同 Key 传相同会话标识时互不共用；打开后已有会话的缓存会重建一次。',
            }),
        ]),
      a &&
        G('外来会话', [
          C('全局处理策略', FOREIGN_SESSION_PATH, FOREIGN_SESSION_MODES, {
            say: {
              off: '不检查、不登记，保留已有的信任记录。首次开启建议先观察。',
              observe:
                '放行并标记未验证的历史。查询失败时也放行，原因会单独记录。',
              enforce:
                '未验证的历史会被拒绝（400），用户需新建会话或执行 /clear。查询失败时返回 503，可稍后重试。',
            },
          }),
          C(
            '信任记录保留时间',
            p('foreign_session_retention_days'),
            [
              [7, '7 天'],
              [30, '30 天'],
              [90, '90 天'],
              [180, '180 天'],
              [0, '永久'],
            ],
            {
              hint: '所有分组池共用。从最近一次成功登记或续聊算起，缩短期限可能让旧会话立即过期。',
            }
          ),
          X('分组池策略', '@foreign-session-pools', 'foreign-session-pools'),
        ]),
      a &&
        G('实例', [
          N(
            '空闲多久回收',
            'inference.session_idle_ttl_seconds',
            '秒',
            1,
            86400
          ),
        ]),
    ]),
  }
}

/* ---------- 脱敏 ---------- */

/** 契约：接口返回空的 kinds 就是用这一组；提交时整组一起交。 */
export const REDACTION_KINDS: readonly (readonly [
  key: string,
  label: string,
  on: boolean,
])[] = [
  ['ssn', '社会安全号', true],
  ['passport', '护照号', true],
  ['iban', '银行账号', true],
  ['birthday', '生日', true],
  ['mac', 'MAC 地址', true],
  ['serial', '序列号', true],
  ['home', '家目录用户名', false],
  ['userhost', '用户和计算机名', false],
  ['ip', '公网 IP', false],
  ['bucket', '云存储桶', false],
]

function redaction(v: VendorId): SettingPage {
  const p = (key: string) => `vendors.${v}.redaction.${key}`
  const on = p('enabled')
  const brand = (key: string) => `anthropic.brand_sanitizer.${key}`
  const waf = (key: string) => `gemini.waf_sanitizer.${key}`
  const byBrand = { needs: brand('enabled') }
  const byWaf = { needs: waf('enabled') }
  return {
    id: 'redaction',
    label: '脱敏',
    icon: ShieldCheck,
    status: 'redaction',
    basic: groups([
      G('内容脱敏', [
        S('发给上游前替换敏感内容', on, { hint: '回复时自动还原。' }),
        S('密钥和密码', p('secrets'), { needs: on }),
        S('个人信息', p('personal'), { needs: on }),
      ]),
      v === 'anthropic' &&
        G('品牌清洗', [
          S('清理其他厂牌和模型名', brand('enabled'), {
            read: (raw) => raw === true,
            hint: '默认关闭。仅在选择 Anthropic 模型且进入 Anthropic 托管槽位时生效，不触及 OpenAI / Gemini 路由。',
          }),
          S(
            '第三方品牌提示词清洗替换为 Claude Code',
            'anthropic.third_party_system_prompt_scrub',
            {
              read: (raw) => raw === true,
              hint: '默认关闭。类似 WAF 品牌字段清理：严格仅在选择 Anthropic 模型且命中 Anthropic 托管槽位时生效，将第三方编程客户端系统提示词清洗并替换为官方 Claude Code。',
            }
          ),
        ]),
      v === 'google' &&
        G('Google 清洗', [
          S('清理容易被拦截的内容', waf('enabled'), {
            confirmOff: 'waf',
            hint: '关闭后，Google 订阅账号无法使用。',
          }),
        ]),
    ]),
    more: groups([
      G(
        '个人信息类别',
        REDACTION_KINDS.map(([key, label, fallback]) =>
          S(label, p(`kinds.${key}`), {
            needs: p('personal'),
            read: (raw) => (raw === undefined ? fallback : raw),
          })
        )
      ),
      G('自定义', [
        L('要替换的词', p('words'), {
          hint: '一行一个。',
          needs: on,
          check: textListProblem,
        }),
        S('忽略大小写', p('wordsAnyCase'), { needs: on }),
        X('匹配规则', p('rules'), 'redaction-rules', { needs: on }),
        L('不替换的内容', p('allow'), {
          hint: '一行一个。',
          needs: on,
          check: textListProblem,
        }),
      ]),
      v === 'anthropic' &&
        G('品牌清洗', [
          C(
            '命中后',
            brand('replacement_mode'),
            [
              ['claude', '换成 Claude'],
              ['blank', '删除'],
            ],
            byBrand
          ),
          S('其他厂牌', brand('clean_competitor_brands'), byBrand),
          S('开源和第三方模型名', brand('clean_open_source_models'), byBrand),
          S('工具说明', brand('sanitize_tools_description'), byBrand),
          X('自定义规则', brand('custom_rules'), 'brand-rules', byBrand),
        ]),
      v === 'google' &&
        G('Google 清洗', [
          S('计费和客户端标记', waf('strip_billing_headers'), byWaf),
          S('容易被拦截的工具指令', waf('rewrite_agent_guidelines'), byWaf),
          S('敏感模式词', waf('rewrite_codemode'), byWaf),
          S('工具说明', waf('sanitize_tools_description'), byWaf),
          C(
            '安全测试声明',
            waf('strip_ctf_policy'),
            [
              ['auto', '自动清理'],
              ['harness_only', '只清模板头'],
              ['all', '全部清理'],
              ['off', '保留'],
            ],
            byWaf
          ),
          C(
            '超长编码文本',
            waf('text_data_url_mode'),
            [
              ['attach', '转为附件'],
              ['omit', '省略'],
              ['keep', '保留'],
            ],
            byWaf
          ),
          X('自定义规则', waf('custom_rules'), 'waf-rules', byWaf),
        ]),
    ]),
  }
}

/* ---------- 接入 ---------- */

const c = (key: string) => `compatibility.${key}`
const vg = (key: string) => `compatibility.client_version_gate.${key}`

function semverProblem(text: string): string | null {
  const trimmed = text.trim()
  if (!trimmed) return null
  return /^v?\d+\.\d+\.\d+(?:[-+][^\s]*)?$/i.test(trimmed)
    ? null
    : '请输入合法语义版本号（例如 2.1.357）'
}

const ACCESS_ANTHROPIC: SettingPage = {
  id: 'access',
  label: '接入',
  icon: Link2,
  basic: [
    G('谁能用', [
      C(
        '客户端准入',
        c('claude_client_policy'),
        [
          ['off', '全部允许'],
          ['claude_code', '只允许 Claude Code'],
          ['claude_code_or_omp', 'Claude Code 或 OMP'],
        ],
        {
          hint: '限制后，不符合要求的客户端会收到 403。',
        }
      ),
      S('识别中转来的 Claude Code', c('detect_proxied_official_cc')),
    ]),
    G('请求', [
      S('统一家目录路径', c('home_path_unify'), {
        hint: '发给托管槽位前将客户端的 macOS、Linux、Windows 和 WSL 家目录路径映射为目标槽位主目录，回复时自动还原。对 Anthropic、Codex、CRAGGemini 托管槽位生效，付费 API 直连与官方转发不受影响。',
      }),
    ]),
    G('回复', [
      C('隐藏的思考过程', c('thinking_display'), [
        ['summarized', '返回摘要'],
        ['passthrough', '按客户端要求'],
      ]),
    ]),
  ],
  more: [
    G('谁能用', [
      S('拦截 OpenClaw', c('blocked_clients.openclaw')),
      S('拦截 T3 Code', c('blocked_clients.t3_code')),
      S('开放 token 计数接口', c('count_tokens')),
    ]),
    G('客户端版本门禁', [
      X('官方最新 Release 状态', '@client_releases', 'client-releases', {
        action: '查看',
      }),
      S('启用客户端最新 Release 检测', vg('enabled'), {
        hint: '开启后按官方最新 release 检查 Claude CLI / Claude Desktop 版本，不依赖「只允许 Claude Code」。',
      }),
      C(
        '执行模式',
        vg('mode'),
        [
          ['shadow', 'Shadow 观测'],
          ['enforce', '强制拒答 (403)'],
        ],
        {
          needs: vg('enabled'),
          hint: 'Stable 渠道可能落后于 Latest，允许落后的补丁数仅适用于同一主、次版本。建议先用 Shadow 观察命中情况，调整宽限期和补丁数后再开启强制拒答（403）。',
        }
      ),
      N('新版本发布宽限期', vg('grace_minutes'), '分钟', 0, 1440, {
        needs: vg('enabled'),
        hint: '官方刚发新版时，宽限期内继续放行上一版本；设为 0 则立刻要求最新版。',
      }),
      S('检测 Claude CLI 家族', vg('claude_cli.enabled'), {
        needs: vg('enabled'),
        hint: '覆盖独立 CLI 及 IDE/外挂内嵌 CLI，并交叉校验账单头版本号以防改 UA 绕过。',
      }),
      N(
        'IDE/外挂内嵌 CLI 允许落后 Patch 数',
        vg('claude_cli.max_embedded_patch_lag'),
        'patch',
        0,
        500,
        {
          needs: vg('claude_cli.enabled'),
          hint: '适用于 claude-vscode、t3-code、orca、sdk 等内嵌客户端（设为 0 则与独立 CLI 一样严格最新）。',
        }
      ),
      T('Claude CLI 兜底/最低版本', vg('claude_cli.min_version'), {
        needs: vg('claude_cli.enabled'),
        placeholder: '例如 2.1.357',
        check: semverProblem,
        hint: '上游拉取失败时的静态兜底语义版本号；留空则拉取失败时 fail-open 放行。',
      }),
      S('检测 Claude Desktop', vg('claude_desktop.enabled'), {
        needs: vg('enabled'),
        hint: '带版本号或 Electron UA 的请求校验 Desktop 最新版；无头 claude-desktop-3p / local-agent 按下方内嵌 CLI 策略校验。',
      }),
      C(
        '无头 Desktop 内嵌 CLI 策略',
        vg('claude_desktop.embedded_cli_policy'),
        [
          ['lag', '允许落后 N 个 patch'],
          ['latest', '严格等于最新 CLI'],
          ['min_version', '手动最低版本'],
          ['off', '跳过无头 Desktop'],
        ],
        {
          needs: vg('claude_desktop.enabled'),
          hint: '无头 Claude Desktop 推理请求只携带内嵌 claude-cli 版本且常滞后独立 CLI 若干小版本。',
        }
      ),
      N(
        '无头 Desktop 允许落后 CLI Patch 数',
        vg('claude_desktop.max_cli_patch_lag'),
        'patch',
        0,
        500,
        {
          needs: vg('claude_desktop.enabled'),
          hint: '仅在「允许落后 N 个 patch」策略下生效。',
        }
      ),
      T(
        '无头 Desktop 最低内嵌 CLI 版本',
        vg('claude_desktop.min_embedded_cli'),
        {
          needs: vg('claude_desktop.enabled'),
          placeholder: '例如 2.1.355',
          check: semverProblem,
          hint: '仅在「手动最低版本」策略下生效。',
        }
      ),
      S(
        'Desktop 登录连接探针同时校验版本',
        vg('claude_desktop.gate_connection_probe'),
        {
          needs: vg('claude_desktop.enabled'),
          hint: '开启后，版本过旧的 Claude Desktop 连接探针也会直接 403 提示升级。',
        }
      ),
      S('拒绝无法识别版本号的客户端', vg('reject_unknown_version'), {
        needs: vg('enabled'),
        hint: '默认关闭：仅拦截识别为 Claude CLI / Desktop 的过旧请求；开启后未带版本号的第三方客户端也会被拒答。',
      }),
    ]),
    G('请求', [
      S('保留 Claude Code 自带提示词', c('official_cc_passthrough')),
      N(
        '本地上下文上限',
        'anthropic.max_context_tokens',
        'token',
        0,
        100000000,
        {
          read: (raw) => (raw === undefined ? 1000000 : raw),
          hint: '超过该阈值在转发给 Anthropic 前本地返回 400；默认 1000000，填 0 关闭本地拦截。',
        }
      ),
      C('自动压缩窗口', c('auto_compact_window'), [
        [null, '按模型'],
        [200000, '200K'],
        [500000, '500K'],
        [1000000, '1M'],
      ]),
      C('客户端标识', c('cc_entrypoint'), [
        ['cli', 'cli'],
        ['sdk-cli', 'sdk-cli'],
      ]),
      S('补全计费校验', c('cch_enabled')),
      X('当前出站身份', '@outbound', 'outbound-profile', { action: '查看' }),
    ]),
    G('工具调用历史', [
      S('保护被裁剪的工具调用历史', c('preserve_pruned_tool_results'), {
        hint: '客户端删掉旧的工具结果时自动补回，避免缓存失效。',
      }),
      C(
        '历史缓存上限',
        c('tool_result_prune_cache_mib'),
        [
          [16, '16 MiB'],
          [32, '32 MiB'],
          [64, '64 MiB'],
          [128, '128 MiB'],
        ],
        { needs: c('preserve_pruned_tool_results') }
      ),
    ]),
    G('输出上限', [
      // 两个字段一起决定有没有在抬高，合成一个开关。
      S('修正过小的输出上限', c('min_max_tokens'), {
        hint: '请求的输出上限低于下面的数值时抬高。只影响付费 API 渠道。',
        read: (raw) =>
          isRecord(raw) ? raw.enabled === true && raw.mode === 'floor' : raw,
        write: (on) =>
          on ? { enabled: true, mode: 'floor' } : { enabled: false },
      }),
      N('最少输出', c('min_max_tokens.value'), 'token', 1, 4096, {
        needs: c('min_max_tokens'),
      }),
    ]),
    G('登录验证码', [
      T('解码服务地址', 'oauth.captcha_solver.base_url', {
        placeholder: 'https://solver.example',
        check: solverUrlProblem,
      }),
      T('解码服务密钥', 'oauth.captcha_solver.client_key', {
        secret: true,
        secretFlag: 'oauth.captcha_solver.client_key_set',
      }),
    ]),
  ],
}

const byCodex = { needs: 'codex.enabled' }
const allow = { ...byCodex, onValue: 'allow', offValue: 'reject' }
/** 每成功一次扣多少，对应开关关闭时不可改。 */
const mediaPrice = (
  label: string,
  key: string,
  media: string,
  hint?: string
): NumRow =>
  N(label, `codex.media_prices.${key}`, '美元/次', 0, 1000, {
    decimal: true,
    needs: `codex.media.${media}`,
    hint,
  })
const ACCESS_OPENAI: SettingPage = {
  id: 'access',
  label: '接入',
  icon: Link2,
  basic: [
    G('谁能用', [
      S('开放 OpenAI 模型', 'codex.enabled'),
      S('Codex 客户端', 'codex.clients.official_codex', allow),
      S('OpenAI 兼容客户端', 'codex.clients.openai_compatible', allow),
      S('Claude Code', 'codex.clients.claude_code', allow),
    ]),
    G('媒体', [
      S('视频', 'codex.media.video', {
        ...byCodex,
        hint: '关闭后不能再上传和分析视频，正在上传的可以收尾。',
      }),
      S('语音通话', 'codex.media.live', {
        ...byCodex,
        hint: '关闭后不能再发起通话，进行中的可以继续和挂断。',
      }),
      S('Sound', 'codex.media.sound', {
        ...byCodex,
        hint: '生成和续写音频，只用付费账号，会消耗账号额度。关闭后不能再调用。',
      }),
      mediaPrice(
        '看视频单价',
        'video_view',
        'video',
        '模型每取一段画面或声音算一次。填 0 不扣钱，仍计入请求数。'
      ),
      mediaPrice(
        '语音通话单价',
        'live_call',
        'live',
        '每接通一次算一次，与通话时长无关。'
      ),
      mediaPrice(
        'Sound 生成单价',
        'sound_generate',
        'sound',
        '每成功一次算一次，与时长无关。查询结果不收费。'
      ),
      mediaPrice('Sound 续写单价', 'sound_extend', 'sound'),
    ]),
  ],
  more: [
    G('接口', [
      S('Responses', 'codex.protocols.openai.responses', byCodex),
      S('Chat Completions', 'codex.convert.chat_to_codex', byCodex),
      S('Completions', 'codex.convert.completions_to_codex', byCodex),
    ]),
    G('客户端标识', [
      T('Codex 版本', 'codex.catalog_client_version', {
        required: true,
        hint: 'auto 跟随官方最新版。',
        check: (text) =>
          /^(auto|v?\d+\.\d+\.\d+)$/i.test(text)
            ? null
            : '请填 auto 或版本号，例如 0.180.0',
      }),
      T('User-Agent', 'codex.user_agent', {
        required: true,
        hint: '手填后不再随升级更新。',
        warn: oldCodexAgent,
      }),
    ]),
  ],
}

const CODEX_CLIENT_VERSION = '0.180.0'

/** 手填的版本低于内置版本时提醒。 */
function oldCodexAgent(text: string): string | null {
  const version =
    /\bcodex[^\s/]*\/v?(\d+\.\d+\.\d+)\b/i.exec(text)?.[1] ??
    /\/v?(\d+\.\d+\.\d+)(?=$|[\s);,/+-])/i.exec(text)?.[1]
  return version &&
    version.localeCompare(CODEX_CLIENT_VERSION, 'en', { numeric: true }) < 0
    ? `${version} 比当前版本旧，填 auto 可跟随升级。`
    : null
}

const gs = (key: string) => `vendors.google.scheduler.${key}`
const byGemini = { needs: 'gemini.enabled' }
const ACCESS_GOOGLE: SettingPage = {
  id: 'access',
  label: '接入',
  icon: Link2,
  basic: [
    G('谁能用', [
      S('开放 Google 模型', 'gemini.enabled', {
        hint: '不影响独立接入点 /v1/google-ai-plan/*。',
      }),
    ]),
    G('请求', [
      S('默认联网搜索', 'gemini.default_google_search', {
        hint: '仅对 CRAGGemini 链路生效。',
      }),
    ]),
  ],
  more: [
    G('接口', [
      S('Gemini', 'gemini.protocols.google.gemini', byGemini),
      S('Anthropic Messages', 'gemini.protocols.anthropic.messages', byGemini),
      S('OpenAI Chat', 'gemini.protocols.openai.chat', byGemini),
      S('OpenAI Responses', 'gemini.protocols.openai.responses', byGemini),
      S('Gemini 会话', 'gemini.protocols.google.gemini.session', byGemini),
      S('Gemini 请求原样转发', 'gemini.official_passthrough'),
    ]),
    G('请求', [
      C(
        '官方提示词',
        'compatibility.craggemini_persona_preset',
        [
          ['official_full', '注入'],
          ['zero', '不注入'],
        ],
        {
          hint: '与「系统提示词 › Google」同步；更多选项请前往系统提示词页调整。',
          read: (raw) => {
            if (typeof raw !== 'string') return undefined
            const norm = raw.trim().toLowerCase().replace(/_/g, '-')
            return norm === 'zero' ||
              norm === '0' ||
              norm === 'replace' ||
              norm === '0-inject' ||
              norm === '0inject' ||
              norm === 'zero-inject'
              ? 'zero'
              : 'official_full'
          },
        }
      ),
      C(
        '会话准入协商',
        gs('acp_spec'),
        [
          ['auto', '自动'],
          ['on', '开'],
          ['off', '关'],
        ],
        {
          read: (raw) => {
            if (!isRecord(raw)) return undefined
            if (raw.acp_admission_v1 === true) return 'on'
            return raw.acp_admission_v1 === false ? 'off' : 'auto'
          },
          write: (value) =>
            value === 'auto' ? {} : { acp_admission_v1: value === 'on' },
        }
      ),
      S('补全官方客户端的附带请求', gs('attach_native_side_requests'), {
        hint: '关闭后，请求里要求了才能用云端搜索和生图。',
      }),
      S('拦截附带请求', gs('intercept_side_requests')),
      L('拦截名单', gs('side_request_block_list'), {
        hint: '一行一个路径。',
        needs: gs('intercept_side_requests'),
        check: sideRequestProblem,
      }),
    ]),
  ],
}

const utf8 = new TextEncoder()
export const byteLength = (text: string) => utf8.encode(text).length

/** 与后端脱敏策略的上限一致：256 条、单条 1024 字节、合计 64 KiB。 */
function textListProblem(lines: string[]): string | null {
  if (lines.length > 256) return `最多 256 条，现在有 ${lines.length} 条`
  const long = lines.find((line) => byteLength(line) > 1024)
  if (long) return `这一条太长：${long.slice(0, 20)}…`
  const total = lines.reduce((sum, line) => sum + byteLength(line), 0)
  return total > 64 * 1024 ? '内容太多，合计不能超过 64 KiB' : null
}

function solverUrlProblem(text: string): string | null {
  if (!text) return null
  const url = URL.canParse(text) ? new URL(text) : null
  return url &&
    /^https?:$/.test(url.protocol) &&
    !url.username &&
    !url.password &&
    !/[?#]/.test(text)
    ? null
    : '请填 http(s) 地址，不带账号和参数'
}

/** 契约：最多 64 条、不重复、以 / 开头、不超过 256 字符，不能含空白或 /internal。 */
function sideRequestProblem(lines: string[]): string | null {
  if (lines.length > 64) return '最多 64 条'
  if (new Set(lines).size !== lines.length) return '有重复的路径'
  const bad = lines.find(
    (line) =>
      !line.startsWith('/') ||
      line.length > 256 ||
      /[\s\p{Cc}]/u.test(line) ||
      line === '/internal' ||
      line.startsWith('/internal/')
  )
  return bad ? `这条路径不能用：${bad.slice(0, 60)}` : null
}

const ACCESS: Record<VendorId, SettingPage> = {
  anthropic: ACCESS_ANTHROPIC,
  openai: ACCESS_OPENAI,
  google: ACCESS_GOOGLE,
}

/* ---------- 探测 ---------- */

function probe(v: VendorId): SettingPage {
  const p = (key: string) => `health_probe.${v}.${key}`
  const g = v === 'google'
  const on = { needs: p('enabled') }
  const answer = p('cache_default.enabled')
  return {
    id: 'probe',
    label: '探测',
    icon: Activity,
    panel: 'probe',
    basic: groups([
      G('健康探测', [
        S('探测并缓存结果', p('enabled'), {
          hint: '客户端的探测请求直接用缓存回答。',
        }),
        X('主动探测哪些模型', p('models'), 'probe-models', on),
        S('没有探测结果时用默认回答', answer),
      ]),
      v === 'anthropic' &&
        G('省额度', [
          S('直接回答预热请求', p('intercept_warmup'), {
            hint: '预热和标题生成不消耗账号额度。',
          }),
        ]),
    ]),
    more: [
      G('探测方式', [
        S('定时自动探测', p('realtime_probe'), {
          ...on,
          hint: '关闭后只能手动探测。',
        }),
        N('探测间隔', p('interval_sec'), '秒', g ? 60 : 30, 86400, {
          needs: p('realtime_probe'),
        }),
        N('结果有效期', p('cache_ttl_sec'), '秒', g ? 60 : 30, 172800),
        S('启动或打开时先探测一次', p('run_on_start'), {
          needs: p('realtime_probe'),
        }),
        S('探测全部模型', p('all_models')),
        !g && S('每个账号都探测', p('probe_all_slots')),
      ]),
      G('应答', [
        S('直接回答探测请求', p('intercept_unofficial'), {
          hint: '关闭后，探测请求会占用账号。',
        }),
        X('哪些模型的请求用探测结果回答', p('cache_models'), 'cache-models', {
          all: '全部模型',
          needs: p('intercept_unofficial'),
          hint: '打开默认回答后，不受这里限制。',
        }),
        !g &&
          S('没有可用账号时直接报错', p('fail_closed'), {
            needs: p('intercept_unofficial'),
          }),
        g &&
          S('直接回答预热请求', p('intercept_warmup'), {
            hint: '只对 Anthropic Messages 接口生效，不消耗账号额度。',
          }),
      ]),
      G('默认回答', [
        S('有探测结果时优先用', p('cache_default.prefer_live_snapshot'), {
          needs: answer,
        }),
        T('普通探测回答', p('cache_default.text'), {
          required: true,
          maxLength: 200,
          needs: answer,
        }),
        T('Ping 回答', p('cache_default.pong_text'), {
          required: true,
          maxLength: 200,
          needs: answer,
        }),
        N(
          '输入 token',
          p('cache_default.usage.input_tokens'),
          '个',
          0,
          100000,
          { needs: answer }
        ),
        N(
          '输出 token',
          p('cache_default.usage.output_tokens'),
          '个',
          0,
          100000,
          { needs: answer }
        ),
        T('请求没写模型时，返回的模型名', p('cache_model'), {
          placeholder: '用备用模型名',
          maxLength: 120,
          needs: answer,
        }),
        T('备用模型名', p('cache_default.model_fallback'), {
          required: true,
          maxLength: 120,
          needs: answer,
        }),
      ]),
      G('怎样算探测请求', [
        S('识别“请回复 pong”这类句子', p('match.instructional_probes')),
        N('最多输出', p('match.max_tokens'), 'token', 1, 4096),
        N('最多字数', p('match.max_prompt_chars'), '字', 1, 512),
        L('关键词', p('match.prompts'), {
          required: true,
          hint: '一行一个。',
        }),
        S('带系统提示词的不算', p('match.require_no_system')),
        S('带工具的不算', p('match.require_no_tools')),
        S('多轮对话不算', p('match.require_single_user')),
        S(
          g ? '跳过官方 Claude Code 流量' : '官方 Claude Code 的请求不算',
          p('match.skip_official'),
          {
            hint:
              v === 'openai'
                ? '仅对 Claude Code 请求生效。'
                : g
                  ? '仅针对 Claude Code 客户端请求生效。'
                  : undefined,
          }
        ),
        S('没写输出上限的也算', p('match.allow_missing_max_tokens')),
        S('sub2api 的账号测试也算', p('match.sub2api_account_test'), {
          hint: v === 'openai' ? 'Responses 接口不适用。' : undefined,
        }),
        T('只识别这些客户端', p('match.ua_regex'), {
          placeholder: '不限',
          maxLength: 200,
          hint: '按 User-Agent 匹配，支持正则。',
        }),
      ]),
    ],
  }
}

/* ---------- 遥测 ---------- */

const TELEMETRY: Record<VendorId, SettingPage> = {
  anthropic: {
    id: 'telemetry',
    label: '遥测',
    icon: RadioTower,
    basic: [
      G('遥测', [
        S('新实例默认开启', 'telemetry.default_enabled', {
          hint: '打开时，现有实例也会一起开启。',
        }),
        X('各实例开关', '@instances', 'telemetry-instances', {
          action: '管理',
        }),
      ]),
    ],
    more: [
      G('上传', [
        N('上传间隔', 'telemetry.upload_interval_seconds', '分钟', 1, 1440, {
          scale: 60,
          hint: '仅对非 CRAG 实例生效；CRAG 原生 TUI 遥测遵循客户端自身节奏。',
        }),
        C('上传记录保留', 'telemetry.audit_retention_days', [
          [1, '1 天'],
          [7, '7 天'],
          [30, '30 天'],
        ]),
        S('关闭非必要流量', 'telemetry.disable_nonessential_traffic', {
          hint: '打开后，Claude Code 里的 /usage 不可用。',
        }),
      ]),
    ],
  },
  openai: {
    id: 'telemetry',
    label: '遥测',
    icon: RadioTower,
    basic: [
      G('遥测', [
        S('上报运行环境', 'codex.analytics.enabled', {
          hint: '每个会话上报一次系统和版本。',
        }),
        S('清理工作区元数据', 'codex.workspace_privacy.enabled', {
          hint: '不上报仓库路径、Git 远端和提交号。仅清理工作区元数据，不隐藏对话正文与工具参数中的路径。',
        }),
        S('请求带安装标识', 'codex.client_features.enabled'),
      ]),
    ],
    more: [],
  },
  google: {
    id: 'telemetry',
    label: '遥测',
    icon: RadioTower,
    basic: [
      G('遥测', [
        S('上报客户端遥测', '@gemini.telemetry_enabled', {
          hint: '单个账号可以另外设置。',
        }),
      ]),
    ],
    more: [],
  },
}

/* ---------- 厂牌专属 ---------- */

const cc = (key: string) => `official_cc.${key}`
const INIT: SettingPage = {
  id: 'init',
  label: '初装',
  icon: Wrench,
  basic: [
    G('初装', [
      S('授权后自动初装', cc('enabled')),
      T('试跑提示词', cc('hello_prompt'), { required: true, maxLength: 200 }),
    ]),
  ],
  more: [
    G('过程', [
      S('先清空旧状态', cc('wipe')),
      S('完成后写入实例配置', cc('apply_seed')),
      S('使用实例的设备标识', cc('reconcile_fingerprint')),
      S('同步遥测开关', cc('sync_telemetry')),
    ]),
    G('资源', [
      SEC('超时', cc('timeout_ms'), 30000, 900000),
      C('内存', cc('memory'), [
        ['250m', '250 MB'],
        ['500m', '500 MB'],
        ['512m', '512 MB'],
        ['1g', '1 GB'],
        ['2g', '2 GB'],
        ['4g', '4 GB'],
        ['8g', '8 GB'],
      ]),
    ]),
  ],
}

const fw = (key: string) => `@forward.${key}`
const FORWARD: SettingPage = {
  id: 'forward',
  label: '官方转发',
  icon: Forward,
  basic: [
    G('官方转发', [
      S('通过 Google 官方接口转发', fw('enabled')),
      C(
        '默认走哪条路',
        fw('default_transport'),
        [
          ['craggemini', '本地宿主'],
          ['google_ai_plan', '官方接口'],
          ['auto_fallback', '官方优先'],
        ],
        { needs: fw('enabled') }
      ),
      X('转发账号', '@forward-accounts', 'forward-accounts', {
        action: '管理',
      }),
      X('接入地址', '@forward-endpoints', 'forward-endpoints', {
        action: '查看',
      }),
    ]),
  ],
  more: [
    G('连接', [
      T('接口地址', fw('base_url'), { placeholder: '官方地址' }),
      T('User-Agent', fw('user_agent'), { placeholder: 'pi/0.68.0' }),
      T('OAuth Client ID', fw('oauth_client_id'), {
        placeholder: '未配置（可用环境变量注入）',
      }),
      T('OAuth Client Secret', fw('oauth_client_secret'), {
        placeholder: '未配置（可用环境变量注入）',
        secret: true,
      }),
      L('自定义请求头', fw('custom_headers'), {
        hint: '一行一个，写成「名称: 值」。',
        read: headersToLines,
        write: linesToHeaders,
        check: (lines) =>
          lines.every((line) => /^[^\s:]+:\s*\S/.test(line))
            ? null
            : '每行要写成「名称: 值」',
      }),
    ]),
    G('提示词', [
      C('系统提示词', fw('system_prompt_mode'), [
        ['passthrough', '原样'],
        ['prepend', '加在前面'],
        ['append', '加在后面'],
        ['override', '替换'],
      ]),
      L('要加或替换的内容', fw('system_prompt_text'), {
        read: (raw) =>
          typeof raw === 'string' ? (raw ? raw.split('\n') : []) : raw,
        write: (value) => (value as string[]).join('\n'),
      }),
    ]),
    G('超时', [
      SEC('等响应', fw('header_timeout_ms'), 5000, 600000, {
        empty: '跟随调度',
        hint: '留空时跟随「调度 › 等首字」。',
      }),
      SEC('输出中断', fw('stream_idle_timeout_ms'), 10000, 3600000, {
        empty: '跟随调度',
        hint: '留空时跟随「调度 › 输出中断」。',
      }),
      SEC('授权等待', fw('oauth_timeout_ms'), 30000, 900000),
    ]),
  ],
}

/** 性能档位在接口里是三个数一起存。 */
const SHM_TIERS: Record<string, Record<string, unknown>> = {
  low: { require_shm: true, request_mb: 2, response_mb: 8 },
  medium: { require_shm: true, request_mb: 16, response_mb: 16 },
  high: { require_shm: true, request_mb: 16, response_mb: 64 },
}

const gp = (key: string) => `gemini.pool.${key}`
const HOST: SettingPage = {
  id: 'host',
  label: '宿主',
  icon: Server,
  status: 'host',
  panel: 'host',
  basic: [
    G('运行', [
      C(
        '性能档位',
        'gemini.shm',
        [
          ['low', '低'],
          ['medium', '中'],
          ['high', '高'],
        ],
        {
          say: {
            low: '占内存最少（缓冲区大小需重启分片进程生效）。',
            medium: '适合多数情况（缓冲区大小需重启分片进程生效）。',
            high: '适合高并发和长输出（缓冲区大小需重启分片进程生效）。',
          },
          read: (raw) => {
            if (!isRecord(raw)) return undefined
            const hit = Object.entries(SHM_TIERS).find(([, tier]) =>
              Object.entries(tier).every(([key, value]) => raw[key] === value)
            )
            return hit ? hit[0] : 'custom'
          },
          write: (tier) => SHM_TIERS[String(tier)],
        }
      ),
      N('每个进程管几个账号', gp('accounts_per_daemon'), '个', 1, 256, {
        hint: '分片模式下修改后需点击「重新分配账号」生效。',
      }),
    ]),
  ],
  more: [
    G('进程', [
      S('进程出错时单独重启', gp('daemon_fault_isolation')),
      N('每个账号常驻位置', gp('min_warm_slots'), '个', 0, 16, {
        hint: '不会超过对应账号的实际并发上限。',
      }),
      N('空闲多久回收', gp('session_idle_ttl_secs'), '秒', 0, 86400, {
        gap: 10,
        hint: '0 不回收。',
      }),
      SEC('单轮总时限', gp('timeout_ms'), 0, 3600000, {
        gap: 0.1,
        hint: '0 使用系统上限；重启分片进程后生效。',
      }),
      SEC('工具调用时限', gp('mcp_tool_timeout_ms'), 100, 3600000, {
        hint: '重启分片进程后生效。',
      }),
    ]),
    G('故障保护', [
      N('连续失败几次停用账号', gp('circuit_failure_threshold'), '次', 0, 20, {
        hint: '0 关闭。',
      }),
      SEC('停用多久', gp('circuit_open_ms'), 1000, 600000),
    ]),
    G('额度查询', [
      N('刷新账号资料', gp('account_check_interval_secs'), '秒', 0, 3600, {
        gap: 60,
        hint: '0 关闭。',
      }),
      N('查询剩余额度', gp('usage_probe_interval_secs'), '秒', 0, 3600, {
        gap: 15,
        hint: '0 关闭。',
      }),
      X('查询哪些账号', gp('usage_probe_account_ids'), 'usage-accounts', {
        all: '全部账号',
      }),
      N('同时查询', gp('usage_probe_concurrency'), '个', 1, 8),
      SEC('查询超时', gp('usage_probe_timeout_ms'), 5000, 60000),
    ]),
  ],
}

/* ---------- 系统 ---------- */

const SYSTEM: readonly SettingPage[] = [
  {
    id: 'request-size',
    label: '请求体上限',
    icon: HardDrive,
    basic: [
      G('请求体', [
        N('单次请求最大', 'failover.max_request_mib', 'MiB', 8, 128, {
          maxAt: 'max_body_mib',
          hint: '三家共用。',
        }),
      ]),
    ],
    more: [],
  },
  {
    id: 'socks5',
    label: 'SOCKS5',
    icon: Network,
    basic: [
      G('代理出口', [
        S('允许 IPv6', '@proxies.ipv6_enabled', {
          hint: '关闭会断开正在用的 IPv6 出口。',
        }),
      ]),
    ],
    more: [],
  },
  {
    id: 'notify',
    label: '通知',
    icon: BellRing,
    basic: [
      G('通知', [
        S('启用通知', 'notify.enabled'),
        N('可用账号少于', 'notify.min_available', '个', 1, 1000),
        X('渠道、事件与报告', 'notify.channels', 'notify-channels', {
          action: '管理',
        }),
      ]),
    ],
    more: [
      G('防打扰', [
        N('持续多久才通知', 'notify.anti_noise.debounce_sec', '秒', 0, 3600),
        N('同一问题间隔', 'notify.cooldown_sec', '秒', 30, 86400),
        N(
          '合并多久内的通知',
          'notify.anti_noise.aggregate_window_sec',
          '秒',
          0,
          600
        ),
        N('检查间隔', 'notify.interval_sec', '秒', 15, 86400),
      ]),
    ],
  },
  {
    id: 'logs',
    label: '日志保留',
    icon: ScrollText,
    basic: [
      G('详细日志（热层）', [
        C('记录内容', 'logging.mode', [
          ['normal', '只记摘要'],
          ['debug', '记完整内容'],
        ]),
        N('详细请求日志保留', 'logging.retain_days', '天', 1, 90, {
          hint: '默认 7 天（常用 7 / 3 / 1 天）；槽位历史与计费统计永久保留不受影响。',
        }),
        N('Debug 报文保留', 'logging.debug_retain_days', '天', 1, 90, {
          maxAt: 'logging.retain_days',
          hint: '默认 3 天（常用 7 / 3 / 1 天），不能超过详细请求日志保留天数。',
        }),
        N('路由尝试明细保留', 'logging.attempts_retain_days', '天', 1, 90, {
          maxAt: 'logging.retain_days',
          hint: '默认 3 天（常用 7 / 3 / 1 天），记录每次切号/重试跳数。',
        }),
      ]),
      G(
        '30 天清洗归档（冷层）',
        [
          S('启用清洗归档', 'logging.archive_enabled', {
            hint: '详细日志清理前，先按端抽样清洗入冷表（含免费请求），仅供排查、不参与计费与聚合。',
          }),
          N('归档保留', 'logging.archive_retain_days', '天', 7, 365, {
            needs: 'logging.archive_enabled',
            hint: '默认 30 天，不低于详细请求日志保留天数。',
          }),
          N('每端保留行数', 'logging.archive_rows_per_scope', '行', 10, 2000, {
            needs: 'logging.archive_enabled',
            hint: '默认约 100 行，跨 30 天按天均衡裁剪并优先保留异常请求。',
          }),
          C(
            '归档分组口径',
            'logging.archive_scope',
            [
              ['user', '按用户（默认）'],
              ['api_key', '按 API Key'],
              ['slot', '按槽位'],
              ['user_and_slot', '用户 + 槽位'],
            ],
            { needs: 'logging.archive_enabled' }
          ),
        ],
        '热日志超期前先切片清洗进冷表，未清洗的切片不会被提前删除。'
      ),
      G(
        '证据文件',
        [
          N('拒绝和认证事件保留', 'evidence.refusal_retain_days', '天', 1, 365),
          N('会话快照保留', 'evidence.snapshot_retain_days', '天', 1, 30, {
            hint: '默认不再新增快照，拒绝或认证事件之前的正常请求也不会留下会话快照。已有快照中，发生过拒绝的会话按上一项的天数保留。',
          }),
          N('总量上限', 'evidence.max_total_mb', 'MiB', 64, 1048576),
        ],
        '超过天数或总量后，从最旧的开始删；已固定的不删。'
      ),
    ],
    more: [
      G('Debug 与审计细项', [
        N('每条最多', 'logging.debug_body_chars', '字', 1000, 500000, {
          empty: '自动',
        }),
        N('Debug 总大小上限', 'logging.max_mb', 'MiB', 0, 102400, {
          hint: '0 不限。',
        }),
        N('通知与风控审计保留', 'logging.audit_retain_days', '天', 1, 365, {
          hint: '默认 7 天，统一清理通知投递、JEV 用量事件与已送达同步队列。',
        }),
      ]),
    ],
  },
  {
    id: 'backup',
    label: '备份',
    icon: Archive,
    basic: [
      G('自动备份', [
        S('自动备份', '@backup.enabled'),
        N('间隔', '@backup.interval_hours', '小时', 1, 720),
        N('保留', '@backup.retention', '份', 1, 100),
        X('备份记录', '@backup-records', 'backup-records', {
          action: '查看',
        }),
      ]),
    ],
    more: [],
  },
  {
    id: 'about',
    label: '关于',
    icon: Info,
    basic: [G('版本', [X('版本与更新', '@about', 'about')])],
    more: [],
  },
]

export const SCOPES: readonly SettingScope[] = [
  ...VENDOR_IDS.map((v) => ({
    id: v,
    label: SCOPE_LABELS[v],
    pages: [
      scheduler(v),
      session(v),
      redaction(v),
      ACCESS[v],
      probe(v),
      TELEMETRY[v],
      ...(v === 'anthropic' ? [INIT] : v === 'google' ? [FORWARD, HOST] : []),
    ],
  })),
  { id: 'system', label: SCOPE_LABELS.system, pages: SYSTEM },
]

/** 展开表格，得到能单独修改的每一项。 */
export function leafRows(page: SettingPage): SettingRow[] {
  return [...page.basic, ...page.more].flatMap((group) =>
    group.rows.flatMap((row): SettingRow[] =>
      row.t === 'table' ? row.body.flatMap((line) => [...line.cells]) : [row]
    )
  )
}

const ROW_INDEX = new Map<string, SettingRow>(
  SCOPES.flatMap((scope) =>
    scope.pages.flatMap((page) =>
      leafRows(page).map((row) => [`${scope.id}|${row.path}`, row] as const)
    )
  )
)

const EXTRA_PATHS: Record<ScopeId, Set<string>> = {
  anthropic: new Set(),
  openai: new Set(),
  google: new Set(),
  system: new Set(),
}

/** 按需加载的界面里才有的设置，加载时补进来。 */
export function addRows(scope: ScopeId, rows: readonly SettingRow[]) {
  for (const row of rows) {
    ROW_INDEX.set(`${scope}|${row.path}`, row)
    EXTRA_PATHS[scope].add(row.path)
  }
}

export function extraPaths(scope: ScopeId): ReadonlySet<string> {
  return EXTRA_PATHS[scope]
}

export function findRow(scope: ScopeId, path: string): SettingRow | undefined {
  const [root, plan, field] = path.split('.')
  if (root === CAPACITY_ROOT && plan && field) {
    return scope !== 'system' && plan.startsWith(CAPACITY_PREFIX[scope])
      ? capacityCell(plan, field)
      : undefined
  }
  return ROW_INDEX.get(`${scope}|${path}`)
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function headersToLines(raw: unknown): unknown {
  return isRecord(raw)
    ? Object.entries(raw).map(([name, value]) => `${name}: ${String(value)}`)
    : raw
}

function linesToHeaders(value: unknown): Record<string, string> {
  return Object.fromEntries(
    (value as string[]).map((line) => {
      const at = line.indexOf(':')
      return [line.slice(0, at).trim(), line.slice(at + 1).trim()]
    })
  )
}
