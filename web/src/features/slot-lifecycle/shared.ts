/** docs/slot-lifecycle-design.zh.md §2 / §6.1 */
export type LifecycleState =
  'active' | 'degraded' | 'quarantined' | 'retiring' | 'archived'

export type Recheck = {
  due_at?: string
  done_at?: string
  method?: string
  result?: string
  death_level?: string
  detail?: string | null
}

export type SlotLifecycle = {
  state: LifecycleState
  since: string | null
  reason?: string
  class?: string
  recheck?: Recheck | null
  heal?: { attempts: number; stopped: string | null; last_at: string | null }
  manual?: { by: string; at: string; note: string | null }
  migrated?: boolean
  /** Set when a person must look (e.g. 'flapping': released twice within a day). */
  review?: string
  retire?: { step: string; done: string[]; attempts: number }
}

export type Evidence = {
  at: string
  source: string
  code?: string | null
  reasons?: string[]
  detail?: string | null
  since?: string | null
}

export type SlotRow = {
  id: string
  name: string | null
  slot_code: string | null
  provider: 'anthropic' | 'openai'
  email: string | null
  status: string | null
  schedule_off: boolean
  unschedulable: { reason: string; at: string | null } | null
  hold: { reason: string } | null
  auto_stop: { state: string; due_at: string | null } | null
  lifecycle: SlotLifecycle
  class: string
  /** 「当前可用」, apart from 「调度开关」 (schedule_off). */
  availability: {
    available: boolean
    reasons: string[]
    unavailable_since: string | null
  }
  evidence?: Evidence[]
}

export type JudgeStats = {
  rechecks: number
  false_death: number
  breaker: {
    tripped: boolean
    at?: string
    count?: number
    limit?: number
  } | null
  last_tick: {
    at: string
    classes: Record<string, number>
    checks?: number
  } | null
  heal_stopped: { id: string; stopped: string }[]
}

export type SlotsResponse = {
  items: SlotRow[]
  counts: {
    states: Record<string, number>
    classes: Record<string, number>
    on_but_unavailable: number
  }
  judge: JudgeStats
}

export type ArchivedRow = {
  slot_id: string
  archived_at: string | null
  email: string | null
  slot_code: string | null
  source: string | null
  actor: string | null
  missing: string[]
  deferred_remote: { node_id: string; destroyed_at?: string } | null
}

export type ReconcileItem = {
  check: string
  id?: string
  kind?: string
  table?: string
  host?: string
  confirmed?: boolean
  fixable?: boolean
  fixed?: boolean
  fix_error?: string
}

export type ReconcileReport = {
  at?: string
  items: ReconcileItem[]
  coverage?: Record<string, string>
  reconcile?: {
    at: string
    autofix: Record<string, boolean>
    fixed: Record<string, number> | null
    fixes_skipped: string | null
    rounds?: number
    fixed_total?: Record<string, number>
  }
}

export const STATE_META: Record<
  LifecycleState,
  { label: string; tone: string }
> = {
  active: { label: '正常', tone: 'text-emerald-600 dark:text-emerald-400' },
  degraded: { label: '降级', tone: 'text-amber-600 dark:text-amber-400' },
  quarantined: { label: '已隔离', tone: 'text-red-600 dark:text-red-400' },
  retiring: { label: '退役中', tone: 'text-violet-600 dark:text-violet-400' },
  archived: { label: '已归档', tone: 'text-muted-foreground' },
}

export const CLASS_LABELS: Record<string, string> = {
  healthy: '正常',
  terminal: '官方判死',
  control_lock: '控制面锁死',
  proxy: '代理异常',
  runtime: '内核/进程',
  quota: '额度',
  quota_long: '额度长期用尽',
  no_credential: '无凭据',
  unknown: '未知',
  manual: '人工隔离',
  refresh_failing: '刷新持续失败',
  unavailable: '开着但用不了',
}

export const CHECK_LABELS: Record<string, string> = {
  A1: '代理绑着已删的槽',
  A2: '没人绑的出口还在跑',
  A2_full: '已删代理的残留',
  B1: '槽目录没有记录',
  B3: '记录没有槽目录',
  B4: '强删的远端槽未清',
  C1: 'CRAG 席位残留',
  C2: '看门狗记着已删的槽',
  D1: '库里残留行',
  D3: '测试计划/当前槽指向已删的槽',
  E1: '库里有行没文件',
  E2: '调度器里多出的节点',
  H1: '归档超限或过期',
}

export const STATES: (LifecycleState | 'all')[] = [
  'all',
  'active',
  'degraded',
  'quarantined',
  'retiring',
]

export function errMessage(e: unknown) {
  return e instanceof Error ? e.message : String(e)
}
