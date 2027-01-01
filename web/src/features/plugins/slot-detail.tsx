import { useState, type ReactNode } from 'react'
import type {
  OpenAiDegradedConfig,
  PluginSlotState,
} from '@/types/panel-plugins'
import { fmtAgo, fmtIn } from '@/lib/format'
import { Button } from '@/components/ui/button'
import {
  RESTRICTED_CLEARED_TEXT,
  activeRecoveryWarmup,
} from '@/features/vm/openai-degradation-state'
import type { ProbeText } from './probe-text'

const TRANSPORT: Record<string, string> = {
  'ws-reused': 'WebSocket（复用连接）',
  'ws-new': 'WebSocket（新连接）',
}
const RECENT_SWITCHES = 5

type Fact = [label: string, value: string | null | undefined | false]

/** 这次探测的技术细节；解析不出的项不列，原文在「原始记录」里。 */
function probeFacts(slot: PluginSlotState, probe: ProbeText): Fact[] {
  const { clip, quiz, heard } = probe
  const raw = slot.last_probe_detail ?? ''
  const sig = slot.last_signals
  if (sig && probe.passive) {
    const flag = sig.safety_buffering_enabled
    return [
      ['方式', '业务流量被动检测'],
      ['top_p', sig.observed_top_p?.toFixed(2)],
      ['安全缓冲标记', flag == null ? '响应里没有' : String(flag)],
      ['更快的模型', sig.safety_buffering_faster_model],
      ['请求模型', sig.model ?? slot.last_model],
      ['返回模型', sig.response_model],
      ['连接', sig.transport && (TRANSPORT[sig.transport] ?? sig.transport)],
    ]
  }
  const ms = raw.match(/\((\d+)ms\)$/)?.[1]
  const tokens = raw.match(/」 · 输入 (\d+) token/)?.[1]
  return [
    ['方式', quiz ? '音频加答题' : clip && '音频探针'],
    ['音频', clip === '数字音频' ? '数字音频，应听到 742' : clip],
    ['模型回答', heard && (heard[2] ? `「${heard[2]}」` : '空')],
    [quiz?.[1] ?? '', quiz && `${quiz[2]}${quiz[3] ? `（${quiz[3]}）` : ''}`],
    ['输入', tokens && `${tokens} token`],
    ['耗时', ms && `${(Number(ms) / 1000).toFixed(1)} 秒`],
    ['模型', raw.match(/ token · (\S+) \(\d+ms\)$/)?.[1] ?? slot.last_model],
  ]
}

/** 满阈值后做什么。被动检测只会受限，换代理只在主动探测时发生。 */
function policyText(config: OpenAiDegradedConfig, max: number): string {
  const { restrict_on_degraded: restrict, auto_switch_proxy: swap } = config
  if (restrict) {
    return `满 ${max} 次受限${swap ? '，主动探测时同时换代理' : ''}`
  }
  return swap ? `主动探测满 ${max} 次换代理` : `满 ${max} 次也只记录`
}

function Section({
  title,
  className,
  children,
}: {
  title: string
  className?: string
  children: ReactNode
}) {
  return (
    <section className={className}>
      <h3 className='mb-2 text-xs font-semibold'>{title}</h3>
      <dl className='grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1.5'>
        {children}
      </dl>
    </section>
  )
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className='text-muted-foreground'>{label}</dt>
      <dd className='min-w-0 [overflow-wrap:anywhere] tabular-nums'>
        {children}
      </dd>
    </>
  )
}

/** 展开时才下载；解析和文案由列表算好传进来，避免共用模块拆成多一次首屏请求。 */
export default function SlotDetail({
  slot,
  probe,
  labels,
  clock,
  max,
  config,
  enabled,
  now,
}: {
  slot: PluginSlotState
  probe: ProbeText
  labels: { state: string | null; weight: string; proxy: string }
  /** 准确时间的写法，和列表一致。 */
  clock: (value: string) => string
  max: number
  config: OpenAiDegradedConfig
  enabled: boolean
  now: number
}) {
  const [all, setAll] = useState(false)
  const history = [...slot.switches].reverse()
  const { state } = labels
  const next = slot.next_scheduled_probe_at
  const { restricted } = slot
  const warmup = activeRecoveryWarmup(slot, now)
  const at = (value: string) => `${clock(value)}，${fmtAgo(value, now)}`
  const raws: Fact[] = [
    ['探测', slot.last_probe_detail],
    ['错误', slot.last_error !== slot.last_probe_detail && slot.last_error],
    ['动作', slot.last_action],
  ]
  return (
    <div
      className='@container/detail text-xs leading-[18px]'
      data-slot='slot-detail'
    >
      <div className='grid gap-x-8 gap-y-5 @2xl/detail:grid-cols-2 @4xl/detail:grid-cols-[1fr_1.15fr_1.15fr]'>
        <Section title='这次探测'>
          <Row label='时间'>
            {slot.last_probe_at ? at(slot.last_probe_at) : '还没测过'}
          </Row>
          {slot.last_probe_at
            ? probeFacts(slot, probe).map(([label, value]) =>
                value ? (
                  <Row key={label} label={label}>
                    {value}
                  </Row>
                ) : null
              )
            : null}
        </Section>
        <Section title='处置和恢复'>
          <Row label='降智信号'>
            连续 {slot.consecutive_degraded} 次，{policyText(config, max)}
            {restricted && slot.consecutive_degraded === 0 ? (
              <span className='block text-muted-foreground'>
                {RESTRICTED_CLEARED_TEXT}
              </span>
            ) : null}
          </Row>
          {restricted ? (
            <Row label='受限'>
              {slot.restricted_at ? at(slot.restricted_at) : '是'}
              <span className='block text-muted-foreground'>
                文本暂停
                {slot.image_key_available != null &&
                  (slot.image_key_available ? '，生图可用' : '，生图暂停')}
              </span>
            </Row>
          ) : null}
          {warmup ? (
            <Row label='恢复预热'>
              并发上限 {warmup.maxConcurrency}，剩余 {warmup.remainingLabel}
              <span className='block text-muted-foreground'>
                至 {clock(warmup.until)}
                ，不改写槽位并发配置；到期自动恢复，期间再次降智将清除窗口
              </span>
            </Row>
          ) : null}
          <Row label='怎样恢复'>
            {probe.login
              ? '先重新授权，再点「立即测试」'
              : restricted || slot.status === 'degraded'
                ? '同一轮通过音频和答题后自动恢复'
                : '不需要恢复'}
          </Row>
          <Row label='下次定时'>
            {!slot.scheduled_eligible
              ? state
                ? `账号${state}，不参加定时检测`
                : '正常账号不参加定时检测'
              : enabled && (config.scheduled_probe_enabled ?? true) && next
                ? `${clock(next)}，${fmtIn(next, now)}`
                : '定时检测已停用'}
          </Row>
          <Row label='权重'>{labels.weight}</Row>
        </Section>
        <Section
          title='代理'
          className='@2xl/detail:col-span-2 @4xl/detail:col-span-1'
        >
          <Row label='当前'>
            <span className='field-host'>{labels.proxy}</span>
            {slot.proxy_host && slot.proxy_id ? (
              <span className='field-host block text-muted-foreground'>
                {slot.proxy_id}
              </span>
            ) : null}
          </Row>
          {slot.tried_proxies.length > 1 ? (
            <Row label='试过'>最近 {slot.tried_proxies.length} 个</Row>
          ) : null}
          <Row label='自动切换'>
            {history.length ? `最近 ${history.length} 次` : '没有切换过'}
            <ol className='mt-1.5 space-y-1.5 empty:hidden'>
              {history.slice(0, all ? undefined : RECENT_SWITCHES).map((s) => (
                <li key={s.at + s.to}>
                  {clock(s.at)}
                  <span className='field-host block text-muted-foreground'>
                    换到 {s.to_host || s.to}
                    {s.to_label ? ` (${s.to_label})` : ''}
                  </span>
                </li>
              ))}
            </ol>
            {history.length > RECENT_SWITCHES ? (
              <Button
                size='sm'
                variant='ghost'
                className='mt-1.5 -ml-2.5 h-7 text-xs'
                aria-expanded={all}
                onClick={() => setAll(!all)}
              >
                {all
                  ? `只看最近 ${RECENT_SWITCHES} 次`
                  : `查看全部 ${history.length} 次`}
              </Button>
            ) : null}
          </Row>
        </Section>
      </div>
      {raws.some(([, value]) => value) ? (
        <Section title='原始记录' className='mt-5 border-t pt-3'>
          {raws.map(([label, value]) =>
            value ? (
              <Row key={label} label={label}>
                <span className='field-host whitespace-pre-wrap'>{value}</span>
              </Row>
            ) : null
          )}
        </Section>
      ) : null}
    </div>
  )
}
