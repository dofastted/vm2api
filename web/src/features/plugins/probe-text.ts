import type { PluginSlotState } from '@/types/panel-plugins'

/**
 * 后端存的是排查用的短语，这里翻成一句人话。格式对不上就原样返回：不丢内容，
 * 也不推断好坏——`tone` 只取后端的 `last_probe_result`，账号结论另看 status / restricted。
 */
export type ProbeTone = 'ok' | 'bad' | 'error' | 'none'

export type ProbeText = {
  tone: ProbeTone
  text: string
  sub: string
  /** 登录失效，自动检测恢复不了，要人工重新授权。 */
  login: boolean
  /** 从业务流量的响应特征判断的，不是主动探测。 */
  passive: boolean
  clip?: string
  /** [全文, 题名, 结果, 没有结果的原因] */
  quiz: RegExpMatchArray | null
  /** [全文, 判定, 模型回答] */
  heard: RegExpMatchArray | null
}

const TONE: Record<string, ProbeTone> = {
  normal: 'ok',
  degraded: 'bad',
  error: 'error',
}

/** `音频通过 · 糖果题答错 · …`；没有结果时题名后面带括号写原因。 */
const QUIZ_RE = /^音频通过 · (.+?)(通过|答错|未确定)(?:（(.+?)）)?(?= · |$)/
/** `200/听写错误 · 数字音频 · 听到「none」 · 输入 32 token · …` */
const HEARD_RE =
  /(?:^|^音频通过 · .+ · )200\/(听写正确|听写错误|音频已计入|音频被丢弃|无法判定) · [^·]+ · (?:听到|回复)「([\s\S]*)」 · 输入 /
const LOGIN_RE = /requires reauthorization|\bauth_dead\b/

function errorText(raw: string): string {
  if (LOGIN_RE.test(raw)) return '登录已失效'
  const http = raw.match(/^(BUSY\(|HTTP_)(\d+)(?:\)$|$|: ([\s\S]*))/)
  if (http) {
    if (http[1] === 'BUSY(') return `槽位繁忙（${http[2]}）`
    if (http[2] === '429' && !http[3]) return '限流（429）'
    return `请求返回 ${http[2]}${http[3] ? `：${http[3]}` : ''}`
  }
  if (/^incomplete SSE \(\d+ms\)$/.test(raw)) return '响应中途断开'
  if (/^200\/SSE_FAIL \(\d+ms\)$/.test(raw)) return '上游响应异常'
  if (/^(loopback \S+ timed out|aborted)$/.test(raw)) return '请求超时'
  return raw
}

function knownText(
  { last_probe_result: result, last_probe_detail: raw }: PluginSlotState,
  { passive, quiz, heard }: Pick<ProbeText, 'passive' | 'quiz' | 'heard'>
): string | null {
  if (passive) {
    if (result === 'normal') return '业务响应特征正常'
    return result === 'degraded' ? '业务响应带降级特征' : null
  }
  if (quiz) {
    if (quiz[2] === '通过') return `音频和${quiz[1]}都通过`
    if (quiz[2] === '答错') return `音频通过，${quiz[1]}答错`
    return `${quiz[1]}没有结果${quiz[3] ? `（${quiz[3]}）` : ''}`
  }
  if (heard) {
    const reply = heard[2] ? `，回答「${heard[2]}」` : '，没有回答'
    if (heard[1] === '听写正确') return '音频听写正确'
    if (heard[1] === '音频已计入') return '音频已正常接收'
    if (heard[1] === '音频被丢弃') return '音频被上游丢弃'
    if (heard[1] === '无法判定') return `回复无法判定${reply}`
    return `${/^none\W*$/i.test(heard[2]) ? '听不到音频' : '听错了'}${reply}`
  }
  return /^[24]00\/AUDIO_REJECT /.test(raw ?? '') ? '上游拒收音频' : null
}

export function probeText(slot: PluginSlotState): ProbeText {
  const raw = slot.last_probe_detail ?? ''
  const source = slot.detection_source
  const sig = slot.last_signals
  const parsed = {
    passive: Boolean(sig?.reason) && /^(WS |HTTP |上游)响应/.test(raw),
    clip: raw.match(/(?:数字|最简|自定义)音频(?= · |$| \()/)?.[0],
    quiz: raw.match(QUIZ_RE),
    heard: raw.match(HEARD_RE),
  }
  const idle = { ...parsed, tone: 'none' as const, login: false }
  if (!slot.last_probe_at) return { ...idle, text: '还没测过', sub: '' }
  const failed = slot.last_probe_result === 'error'
  const known = knownText(slot, parsed)
  const error = slot.last_error ?? raw
  const text = failed ? `没测成：${known ?? errorText(error)}` : known || raw
  if (source === 'manual_recover') {
    const sub = text && `恢复前：${text}`
    return { ...idle, text: '手动恢复后还没测过', sub }
  }
  const flag = sig?.safety_buffering_enabled
  const sub = parsed.passive
    ? [
        '业务流量',
        sig?.observed_top_p != null && `top_p ${sig.observed_top_p.toFixed(2)}`,
        flag != null && `安全缓冲标记 ${flag}`,
        sig?.reason?.includes('absent') && '缺少安全缓冲标记',
      ]
    : [
        source === 'passive'
          ? '业务流量'
          : /^audio_/.test(source ?? '')
            ? '主动探测'
            : source,
        parsed.clip,
      ]
  return {
    ...parsed,
    tone:
      failed || known ? (TONE[slot.last_probe_result ?? ''] ?? 'none') : 'none',
    text: text || '没有记录详情',
    sub: sub.filter(Boolean).join(' · '),
    login: failed && LOGIN_RE.test(error),
  }
}

const ACTION: Record<string, string> = {
  NO_ALT_PROXY: '没有可换的代理',
  'TRANSIENT_ERR (streak unchanged)': '不计入次数，结论不变',
  PASSIVE_OK: '正常，次数清零',
  'PASSIVE_OK (等待音频和答题双测)': '次数清零，等音频和答题都通过再恢复',
  AUTO_RECOVER: '已自动恢复调度',
  MANUAL_RECOVER: '已手动恢复调度',
}

/** 最近动作翻成人话；认不出的原样返回。 */
export function actionText(slot: PluginSlotState, threshold: number): string {
  const raw = slot.last_action
  if (!raw) return '还没有动作'
  const result = slot.last_probe_result
  const counted = `记 ${slot.consecutive_degraded}/${threshold} 次，${slot.restricted ? '继续受限' : '暂不处置'}`
  const limit =
    slot.restricted_at === slot.last_probe_at ? '转为受限' : '继续受限'
  if (/^RESTRICTED( \(passive\))?$/.test(raw)) return limit
  const main = raw.replace(/; RESTRICTED$/, '')
  let text = ACTION[main]
  if (main === '-' && result === 'normal') text = '正常，不用处理'
  else if (
    (main === '-' && result === 'degraded') ||
    /^PASSIVE_DEGRADED \(\d+\/\d+\)$/.test(main)
  ) {
    text = counted
  } else if (/^SWAPPED \(.*\)$/.test(main)) text = '已换代理，次数清零'
  else if (main.startsWith('SWAP_ERR: ')) {
    const code = main.slice(10)
    text = `换代理失败：${code === 'degraded_pool_changed' ? '选中的节点已不在专属代理池里，下次再选' : code}`
  }
  if (!text) return raw
  // 旧记录中受限账号再次被动命中时，last_action 可能仍是更早的动作。
  if (
    slot.restricted &&
    result === 'degraded' &&
    slot.detection_source === 'passive'
  ) {
    return counted
  }
  return main === raw ? text : `${text}，${limit}`
}

/** 准确时间 `12/25 03:11:55`（本地时区），不是今年的带年份。 */
export function fmtClock(value: string, now: number): string {
  const d = new Date(value)
  if (Number.isNaN(d.getTime())) return value
  const p = (n: number) => String(n).padStart(2, '0')
  const year = d.getFullYear()
  return `${year === new Date(now).getFullYear() ? '' : `${year}/`}${p(d.getMonth() + 1)}/${p(d.getDate())} ${d.toTimeString().slice(0, 8)}`
}
