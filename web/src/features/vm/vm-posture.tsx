import { useMemo, type ReactNode } from 'react'
import type { Vm } from '@/types/panel-vm'
import { ArrowRight, Check, Layers, X } from 'lucide-react'
import { credTypeOf } from '@/lib/cred-type'
import { fmtUsd } from '@/lib/format'
import { fmtHealthPct, healthSummary } from '@/lib/vm-health'
import { claudeTier } from '@/lib/vm-status'
import { sumVmLifetimeUsage } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { DEGRADATION_LABEL, degradationKey } from './openai-degradation-state'
import {
  average,
  fleetSummary,
  quotaLevel,
  slotQuota,
  windowLeft,
  type FleetSummary,
} from './vm-brief-model'
import { LeftTrack, RATE_FG, StateMark } from './vm-brief-parts'
import { PLATFORM_LABELS, VM_PLATFORMS, type VmPlatform } from './vm-platform'
import {
  codexWindowEvidence,
  needsAttention,
  VM_STATES,
  vmListState,
  type VmListState,
  type VmZoneFilter,
} from './vm-rack-model'
import { matchesKind, type VmKindFilter } from './vm-table'
import { VendorIcon } from './vm-vendor-icon'

const STATES = Object.keys(VM_STATES) as VmListState[]
export const POOLS = {
  claude: 'anthropic',
  gpt: 'openai',
  gemini: 'google',
} as const
const PLATFORM_COLOR: Record<VmPlatform, string> = {
  claude: 'var(--brand-anthropic)',
  gpt: 'var(--chart-1)',
  gemini: 'var(--chart-2)',
}
/** 分布条里不代表状态的几档，由深到浅。 */
const NEUTRALS = [
  'var(--muted-foreground)',
  'var(--text-tertiary)',
  'color-mix(in srgb, var(--text-tertiary) 55%, var(--background))',
  'var(--input)',
]

const count = (n: number) => n.toLocaleString('en-US')
const percent = (n: number | null) => (n == null ? '—' : `${Math.round(n)}%`)

// ---------- 平台分段 ----------

export function VmPlatformTabs({
  vms,
  kind,
  showGoogle,
  onChange,
}: {
  vms: Vm[]
  kind: VmKindFilter
  /** Google 只对管理员开放。 */
  showGoogle: boolean
  onChange: (next: VmKindFilter) => void
}) {
  const tabs = useMemo(
    () =>
      (['all', ...VM_PLATFORMS] as const)
        .filter((key) => key !== 'gemini' || showGoogle)
        .map((key) => {
          const items = vms.filter((vm) => matchesKind(vm, key))
          const counts = { normal: 0, restricted: 0, unavailable: 0 }
          for (const vm of items) counts[vmListState(vm)] += 1
          return {
            key,
            counts,
            total: items.length,
            attention: items.filter(needsAttention).length,
          }
        }),
    [vms, showGoogle]
  )
  return (
    <div role='group' aria-label='平台' className='ve-tabs'>
      {tabs.map(({ key, counts, total, attention }) => {
        const label = key === 'all' ? '全部' : PLATFORM_LABELS[key]
        return (
          <button
            key={key}
            type='button'
            data-vm-platform={key}
            aria-pressed={kind === key}
            aria-label={`${label}，${total} 台，${STATES.map((state) => `${counts[state]} 台${VM_STATES[state].label}`).join('，')}`}
            className='ve-tab'
            onClick={() => {
              if (kind !== key) onChange(key)
            }}
          >
            {key === 'all' ? (
              <Layers aria-hidden className='size-4' />
            ) : (
              <VendorIcon pool={POOLS[key]} />
            )}
            <span className='nm ve-ell'>{label}</span>
            <span className='ct'>{total}</span>
            <span className='at'>
              <span>{counts.normal} 台正常</span>
              <span>{attention ? `${attention} 台需关注` : '无异常'}</span>
            </span>
            <span className='ve-cmp'>
              {STATES.map((state) =>
                counts[state] ? (
                  <i
                    key={state}
                    className={`ve-fill ${state}`}
                    style={{ flex: counts[state] }}
                  />
                ) : null
              )}
            </span>
          </button>
        )
      })}
    </div>
  )
}

// ---------- 平台专属汇总 ----------

type Part = { label: string; value: number; color: string }

function Distribution({
  parts,
  format = String,
}: {
  parts: Part[]
  format?: (value: number) => string
}) {
  return (
    <>
      <div aria-hidden className='ve-dist'>
        {parts.map((part) =>
          part.value > 0 ? (
            <i
              key={part.label}
              style={{ flex: part.value, background: part.color }}
            />
          ) : null
        )}
      </div>
      <div className='ve-lg'>
        {parts.map((part) => (
          <span key={part.label}>
            <i aria-hidden style={{ background: part.color }} />
            {part.label} <b>{format(part.value)}</b>
          </span>
        ))}
      </div>
    </>
  )
}

function Section({ title, note }: { title: string; note: ReactNode }) {
  return (
    <div className='ve-sh'>
      <h2>{title}</h2>
      <span>{note}</span>
    </div>
  )
}

function tierColor(label: string): string {
  if (label === 'Max 20x') return 'var(--tier-max-fg)'
  if (label.startsWith('Max'))
    return 'color-mix(in srgb, var(--tier-max-fg) 52%, var(--background))'
  if (label === 'Pro') return 'var(--tier-pro-fg)'
  if (label.startsWith('Team')) return NEUTRALS[0]
  return label === 'API Key' ? NEUTRALS[3] : NEUTRALS[2]
}

function ClaudeProfile({ vms, now }: { vms: Vm[]; now: number }) {
  const tiers = new Map<string, number>()
  let cards: number | null = null
  let warming = 0
  for (const vm of vms) {
    const label =
      credTypeOf(vm) === 'apikey'
        ? 'API Key'
        : vm.has_token
          ? claudeTier(vm).text
          : '无凭证'
    tiers.set(label, (tiers.get(label) ?? 0) + 1)
    const available = vm.claude_reset_credits?.available_count
    if (available != null) cards = (cards ?? 0) + available
    if (vm.warmup) warming += 1
  }
  const fable = average(vms.map((vm) => windowLeft(vm, 'fable', now)))
  return (
    <>
      <Section title='订阅分布' note={`${vms.length} 台`} />
      <Distribution
        parts={Array.from(tiers, ([label, value]) => ({
          label,
          value,
          color: tierColor(label),
        })).sort((a, b) => b.value - a.value)}
      />
      <dl className='ve-kv ve-split'>
        <div>
          <dt>可用重置卡</dt>
          <dd>
            {cards == null ? (
              <small>未查询</small>
            ) : (
              <>
                {cards} <small>张</small>
              </>
            )}
          </dd>
        </div>
        <div>
          <dt>Fable 周剩余</dt>
          <dd>
            {percent(fable)} <small>平均</small>
          </dd>
        </div>
        <div>
          <dt>预热中</dt>
          <dd>
            {warming} <small>台</small>
          </dd>
        </div>
      </dl>
    </>
  )
}

function OpenAiProfile({ vms }: { vms: Vm[] }) {
  const windows = { standard: 0, weekly_only: 0, custom: 0, unconfirmed: 0 }
  const states = { normal: 0, degraded: 0, restricted: 0, unknown: 0 }
  for (const vm of vms) {
    windows[vm.has_token ? codexWindowEvidence(vm) : 'unconfirmed'] += 1
    states[degradationKey(vm.openai_degradation ?? null)] += 1
  }
  return (
    <>
      <Section title='额度窗口' note={`${vms.length} 台`} />
      <Distribution
        parts={[
          { label: '双窗口', value: windows.standard, color: NEUTRALS[0] },
          {
            label: '仅周额度',
            value: windows.weekly_only,
            color: PLATFORM_COLOR.gpt,
          },
          { label: '自定义', value: windows.custom, color: NEUTRALS[1] },
          { label: '未确认', value: windows.unconfirmed, color: NEUTRALS[3] },
        ]}
      />
      <div className='ve-split'>
        <Section title='降级检测' note='连续命中达到阈值才判为降级' />
        <Distribution
          parts={[
            {
              label: DEGRADATION_LABEL.normal,
              value: states.normal,
              color: 'var(--status-ok-solid)',
            },
            {
              label: DEGRADATION_LABEL.degraded,
              value: states.degraded,
              color:
                'color-mix(in srgb, var(--status-warn-solid) 48%, var(--background))',
            },
            {
              label: DEGRADATION_LABEL.restricted,
              value: states.restricted,
              color: 'var(--status-warn-solid)',
            },
            {
              label: DEGRADATION_LABEL.unknown,
              value: states.unknown,
              color: NEUTRALS[3],
            },
          ]}
        />
      </div>
    </>
  )
}

function GoogleProfile({ vms, now }: { vms: Vm[]; now: number }) {
  const families = new Map<string, number[]>()
  let read = 0
  let metered = 0
  for (const vm of vms) {
    const quota = slotQuota(vm, now)
    if (quota.kind === 'text') {
      if (quota.reason === 'metered') metered += 1
      continue
    }
    if (!quota.items.some((item) => item.left != null)) continue
    read += 1
    for (const { label, left } of quota.items) {
      if (left == null) continue
      families.set(label, [...(families.get(label) ?? []), left])
    }
  }
  return (
    <>
      <Section title='额度探测' note='未知的以实际请求为准' />
      <Distribution
        parts={[
          { label: '有读数', value: read, color: NEUTRALS[0] },
          {
            label: '额度未知',
            value: vms.length - read - metered,
            color: NEUTRALS[2],
          },
          { label: '按量计费', value: metered, color: PLATFORM_COLOR.gemini },
        ]}
      />
      {families.size ? (
        <div className='ve-split'>
          <Section title='各系列平均剩余' note={`${read} 台有读数`} />
          <div className='ve-qs'>
            {Array.from(families, ([label, values]) => {
              const left = average(values) ?? 0
              return (
                <div key={label} className='ve-mt'>
                  <div className='a'>
                    <span>{label}</span>
                    <b data-level={quotaLevel(left)}>{percent(left)}</b>
                  </div>
                  <LeftTrack left={left} />
                </div>
              )
            })}
          </div>
        </div>
      ) : null}
    </>
  )
}

function PlatformLevels({
  vms,
  now,
  showGoogle,
  onPlatform,
}: {
  vms: Vm[]
  now: number
  showGoogle: boolean
  onPlatform: (next: VmPlatform) => void
}) {
  const level = (left: number | null) =>
    left == null ? (
      <span className='ve-3'>—</span>
    ) : (
      <div className='ve-level'>
        <LeftTrack left={left} />
        <b data-level={quotaLevel(left)}>{percent(left)}</b>
      </div>
    )
  return (
    <>
      <Section title='平台水位' note='平均剩余，只算有读数的账号' />
      <div className='ve-levels'>
        <span className='hd'>平台</span>
        <span className='hd'>成功率</span>
        <span className='hd'>5H 剩余</span>
        <span className='hd'>7D 剩余</span>
        {VM_PLATFORMS.filter((key) => key !== 'gemini' || showGoogle).map(
          (key) => {
            const items = vms.filter((vm) => matchesKind(vm, key))
            const health = healthSummary(fleetSummary(items).health)
            return [
              <button key={key} type='button' onClick={() => onPlatform(key)}>
                <VendorIcon pool={POOLS[key]} />
                {PLATFORM_LABELS[key]}
              </button>,
              <b key={`${key}-ok`} className={RATE_FG[health.tone]}>
                {fmtHealthPct(health.pct)}
              </b>,
              <div key={`${key}-5h`}>
                {level(average(items.map((vm) => windowLeft(vm, '5h', now))))}
              </div>,
              <div key={`${key}-7d`}>
                {level(average(items.map((vm) => windowLeft(vm, '7d', now))))}
              </div>,
            ]
          }
        )}
      </div>
    </>
  )
}

// ---------- 态势带 ----------

type PostureProps = {
  /** 已按平台和供应商筛过、还没按状态筛的槽位。 */
  vms: Vm[]
  kind: VmKindFilter
  filter: VmZoneFilter
  showGoogle: boolean
  onFilter: (next: VmZoneFilter) => void
  onPlatform: (next: VmPlatform) => void
  /** 扩展插槽（`slots.vmSummary`）：传了就替换请求与费用那一块。 */
  summary?: ReactNode
}

function Trend({ health }: { health: FleetSummary['health'] }) {
  const values = (health ?? []).map(([ok, err]) => ok + err)
  const peak = Math.max(1, ...values)
  const line = values
    .map((n, i) => `${(i * 300) / 47},${48 - (44 * n) / peak}`)
    .join(' ')
  return (
    <svg
      viewBox='0 0 300 50'
      preserveAspectRatio='none'
      aria-hidden
      className='ve-trend'
    >
      <path
        d='M0 48H300'
        stroke='var(--input)'
        vectorEffect='non-scaling-stroke'
      />
      {line ? (
        <>
          <polygon
            points={`0,48 ${line} 300,48`}
            fill='color-mix(in srgb, var(--status-ok-solid) 15%, transparent)'
          />
          <polyline
            points={line}
            fill='none'
            stroke='var(--status-ok-solid)'
            strokeWidth='2'
            strokeLinejoin='round'
            vectorEffect='non-scaling-stroke'
          />
        </>
      ) : null}
    </svg>
  )
}

function FocusButton({
  summary,
  active,
  onFilter,
}: {
  summary: FleetSummary
  active: boolean
  onFilter: (next: VmZoneFilter) => void
}) {
  const { broken, counts } = summary
  if (!broken && !counts.restricted && !active) {
    return (
      <span className='ve-focus' data-calm=''>
        <Check aria-hidden />
        没有需要处理的槽位
      </span>
    )
  }
  return (
    <button
      type='button'
      aria-pressed={active}
      className='ve-focus'
      onClick={() => onFilter(active ? 'all' : 'focus')}
    >
      {active ? (
        '正在聚焦处理，点此看全部'
      ) : (
        <>
          {[
            broken ? `${broken} 台需人工处理` : null,
            counts.restricted ? `${counts.restricted} 台等待恢复` : null,
          ]
            .filter(Boolean)
            .join('，')}
          <b>聚焦处理</b>
        </>
      )}
      {active ? <X aria-hidden /> : <ArrowRight aria-hidden />}
    </button>
  )
}

/** 简明巡检的三段态势：调度状态、平台指标、请求与费用。 */
export function VmPosture({
  vms,
  kind,
  filter,
  showGoogle,
  onFilter,
  onPlatform,
  summary: slot,
}: PostureProps) {
  const now = useNow()
  const summary = useMemo(() => fleetSummary(vms), [vms])
  const costs = useMemo(
    () =>
      VM_PLATFORMS.flatMap((key) => {
        const { cost } = fleetSummary(vms.filter((vm) => matchesKind(vm, key)))
        return cost == null
          ? []
          : [
              {
                label: PLATFORM_LABELS[key],
                value: cost,
                color: PLATFORM_COLOR[key],
              },
            ]
      }),
    [vms]
  )
  const lifetime = useMemo(() => sumVmLifetimeUsage(vms).cost, [vms])
  const { counts, total } = summary
  const health = healthSummary(summary.health)
  const dim = STATES.some((state) => state === filter)
  return (
    <div className='ve-pos'>
      <section aria-label='调度状态'>
        <p className='ve-say'>
          {kind === 'all' ? '' : `${PLATFORM_LABELS[kind]} `}
          {total} 台槽位，
          {STATES.map((state, i) => (
            <span key={state}>
              <button
                type='button'
                className={state}
                aria-pressed={filter === state}
                onClick={() => onFilter(filter === state ? 'all' : state)}
              >
                <b>{counts[state]}</b> 台{VM_STATES[state].label}
              </button>
              {i === STATES.length - 1 ? '。' : '，'}
            </span>
          ))}
        </p>
        <div aria-hidden className='ve-prop' data-dim={dim ? '' : undefined}>
          {STATES.map((state) =>
            counts[state] ? (
              <i
                key={state}
                className={`ve-fill ${state}`}
                data-on={filter === state ? '' : undefined}
                style={{ flex: counts[state] }}
              />
            ) : null
          )}
        </div>
        <FocusButton
          summary={summary}
          active={filter === 'focus'}
          onFilter={onFilter}
        />
      </section>
      <section aria-label='平台指标'>
        {kind === 'claude' ? (
          <ClaudeProfile vms={vms} now={now} />
        ) : kind === 'gpt' ? (
          <OpenAiProfile vms={vms} />
        ) : kind === 'gemini' ? (
          <GoogleProfile vms={vms} now={now} />
        ) : (
          <PlatformLevels
            vms={vms}
            now={now}
            showGoogle={showGoogle}
            onPlatform={onPlatform}
          />
        )}
      </section>
      {slot !== undefined ? (
        slot
      ) : (
        <section aria-label='请求与费用'>
          <Section
            title='近 24 小时请求'
            note={
              <>
                成功率{' '}
                <b className={RATE_FG[health.tone]}>
                  {fmtHealthPct(health.pct)}
                </b>
              </>
            }
          />
          <div className='ve-big'>
            {summary.health ? count(health.req) : '—'}
            <small>
              {summary.health
                ? `次，失败 ${count(health.err)}`
                : '暂无请求数据'}
            </small>
          </div>
          <Trend health={summary.health} />
          <div className='ve-axis'>
            <span>24 小时前</span>
            <span>12 小时前</span>
            <span>现在</span>
          </div>
          <div className='ve-split'>
            <div className='ve-sh'>
              <span title='北京时间'>今日费用</span>
              <span
                className='ve-life'
                title='全周期总消耗：各槽位凭证累计，同一账号只算一次'
              >
                全周期 {fmtUsd(lifetime, 2)}
              </span>
              <b>{summary.cost == null ? '—' : fmtUsd(summary.cost, 2)}</b>
            </div>
            {kind === 'all' && costs.length ? (
              <Distribution
                parts={costs}
                format={(value) => fmtUsd(value, 2)}
              />
            ) : null}
          </div>
        </section>
      )}
    </div>
  )
}

/** 详细运维的单行 KPI 带，左侧是同一组状态筛选。 */
export function VmKpiBand({
  vms,
  kind,
  filter,
  onFilter,
  summary: slot,
}: Pick<PostureProps, 'vms' | 'kind' | 'filter' | 'onFilter' | 'summary'>) {
  const now = useNow()
  const summary = useMemo(() => fleetSummary(vms), [vms])
  const health = healthSummary(summary.health)
  const { seats } = summary
  const segments: [VmZoneFilter, string, number][] = [
    ['all', '全部', summary.total],
    ...STATES.map((state): [VmZoneFilter, string, number] => [
      state,
      VM_STATES[state].label,
      summary.counts[state],
    ]),
  ]
  // 「聚焦处理」在简明巡检里打开；带着它切过来时也要看得见、能取消。
  if (filter === 'focus') {
    segments.push([
      'focus',
      '需关注',
      summary.broken + summary.counts.restricted,
    ])
  }
  const own: [string, ReactNode, string?][] =
    kind === 'claude'
      ? [
          [
            'Fable 平均剩余',
            percent(average(vms.map((vm) => windowLeft(vm, 'fable', now)))),
          ],
        ]
      : kind === 'gpt'
        ? [
            [
              '降级受限',
              vms.filter((vm) => vm.openai_degradation?.restricted).length,
              '台',
            ],
          ]
        : kind === 'gemini'
          ? [
              [
                '额度未知',
                vms.filter((vm) => {
                  const quota = slotQuota(vm, now)
                  return quota.kind === 'text' && quota.reason === 'unknown'
                }).length,
                '台',
              ],
            ]
          : []
  const items: [string, ReactNode, string?][] = [
    [
      '24h 请求',
      summary.health ? count(health.req) : '—',
      fmtHealthPct(health.pct),
    ],
    ['今日费用', summary.cost == null ? '—' : fmtUsd(summary.cost, 2)],
    [
      '5H 平均剩余',
      percent(average(vms.map((vm) => windowLeft(vm, '5h', now)))),
    ],
    [
      '7D 平均剩余',
      percent(average(vms.map((vm) => windowLeft(vm, '7d', now)))),
    ],
    [
      '占位',
      seats.unknown ? '—' : seats.used,
      `/ ${seats.unlimited ? '不限' : seats.max}`,
    ],
    ['请求中', summary.requesting],
    ['槽内排队', summary.queued],
    ...own,
  ]
  return (
    <div className='ve-kpi'>
      <div role='group' aria-label='按状态筛选' className='ve-seg'>
        {segments.map(([key, label, n]) => (
          <button
            key={key}
            type='button'
            aria-pressed={filter === key}
            onClick={() => onFilter(filter === key ? 'all' : key)}
          >
            {key in VM_STATES ? <StateMark state={key as VmListState} /> : null}
            {label} <b>{n}</b>
          </button>
        ))}
      </div>
      {slot !== undefined ? (
        slot
      ) : (
        <dl>
          {items.map(([label, value, note]) => (
            <div key={label}>
              <dt>{label}</dt>
              <dd>
                {value}
                {note ? <small> {note}</small> : null}
              </dd>
            </div>
          ))}
        </dl>
      )}
    </div>
  )
}
