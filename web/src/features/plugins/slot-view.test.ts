import type { PluginSlotState } from '@/types/panel-plugins'
import { describe, expect, it } from 'vitest'
import { actionText, fmtClock, probeText } from './probe-text'
import {
  countSlotGroups,
  filterSlots,
  intervalChoice,
  intervalError,
  slotGroup,
} from './slot-view'

function slot(over: Partial<PluginSlotState>): PluginSlotState {
  return {
    vm_id: 'vm',
    vm_name: 'vm',
    email: null,
    vm_status: 'running',
    schedulable: true,
    proxy_id: null,
    proxy_host: null,
    proxy_port: null,
    proxy_label: null,
    schedule_level: null,
    plan_type: null,
    status: 'unknown',
    consecutive_degraded: 0,
    last_probe_at: null,
    last_probe_result: null,
    last_probe_detail: null,
    last_error: null,
    last_error_at: null,
    last_model: null,
    last_action: null,
    tried_proxies: [],
    switches: [],
    updated_at: null,
    ...over,
  }
}

describe('openai-degraded slot view', () => {
  const slots = [
    slot({ vm_id: 'vm-a-normal', status: 'normal' }),
    slot({ vm_id: 'vm-b-unknown' }),
    slot({ vm_id: 'vm-c-deg1', status: 'degraded', consecutive_degraded: 1 }),
    // Passive normal keeps the restriction: grouped as restricted, not normal.
    slot({ vm_id: 'vm-d-res', status: 'normal', restricted: true }),
    slot({ vm_id: 'vm-e-deg2', status: 'degraded', consecutive_degraded: 2 }),
  ]

  it('puts restricted and degraded slots first and filters by group', () => {
    expect(slotGroup(slots[3])).toBe('restricted')
    expect(filterSlots(slots, 'all').map((s) => s.vm_id)).toEqual([
      'vm-d-res',
      'vm-e-deg2',
      'vm-c-deg1',
      'vm-b-unknown',
      'vm-a-normal',
    ])
    expect(filterSlots(slots, 'normal').map((s) => s.vm_id)).toEqual([
      'vm-a-normal',
    ])
    expect(countSlotGroups(slots)).toEqual({
      all: 5,
      restricted: 1,
      degraded: 2,
      unknown: 1,
      normal: 1,
    })
  })

  it('maps interval presets and validates the custom 60–86400s range', () => {
    expect(intervalChoice(300)).toBe('300')
    expect(intervalChoice(3600)).toBe('3600')
    expect(intervalChoice(7200)).toBe('custom')
    expect(intervalError('60')).toBeNull()
    expect(intervalError('86400')).toBeNull()
    expect(intervalError('59')).not.toBeNull()
    expect(intervalError('86401')).not.toBeNull()
    expect(intervalError('90.5')).not.toBeNull()
    expect(intervalError('')).not.toBeNull()
  })
})

const AT = '2026-12-24T19:11:55.025Z'
const EARLIER = '2026-12-24T08:26:52.815Z'

/** A finished probe as the backend stores it. */
function probed(
  result: PluginSlotState['last_probe_result'],
  detail: string,
  over: Partial<PluginSlotState> = {}
) {
  return slot({
    status: result === 'normal' ? 'normal' : 'degraded',
    last_probe_at: AT,
    updated_at: AT,
    last_probe_result: result,
    last_probe_detail: detail,
    detection_source: 'audio_probe',
    ...over,
  })
}

const passive = (
  result: 'normal' | 'degraded',
  detail: string,
  signals: PluginSlotState['last_signals']
) =>
  probed(result, detail, {
    detection_source: 'passive',
    last_signals: signals,
  })

describe('probe evidence in plain words', () => {
  const heard = (verdict: string, reply: string, clip = '数字音频') =>
    `200/${verdict} · ${clip} · ${clip === '最简音频' ? '回复' : '听到'}「${reply}」 · 输入 32 token · gpt-6.3-astra (3248ms)`

  it.each<[PluginSlotState, string, string, string]>([
    [
      probed('degraded', heard('听写错误', 'none')),
      'bad',
      '听不到音频，回答「none」',
      '主动探测 · 数字音频',
    ],
    [
      probed('degraded', heard('听写错误', '743')),
      'bad',
      '听错了，回答「743」',
      '主动探测 · 数字音频',
    ],
    [
      probed('degraded', heard('听写错误', '')),
      'bad',
      '听错了，没有回答',
      '主动探测 · 数字音频',
    ],
    [
      probed('normal', heard('听写正确', '苹果', '自定义音频')),
      'ok',
      '音频听写正确',
      '主动探测 · 自定义音频',
    ],
    [
      probed('normal', heard('音频已计入', 'OK', '最简音频')),
      'ok',
      '音频已正常接收',
      '主动探测 · 最简音频',
    ],
    [
      probed('degraded', heard('音频被丢弃', 'OK', '最简音频')),
      'bad',
      '音频被上游丢弃',
      '主动探测 · 最简音频',
    ],
    [
      probed('degraded', '400/AUDIO_REJECT · 数字音频 (812ms)'),
      'bad',
      '上游拒收音频',
      '主动探测 · 数字音频',
    ],
    [
      probed('normal', '音频通过 · 糖果题通过', {
        detection_source: 'audio_question',
      }),
      'ok',
      '音频和糖果题都通过',
      '主动探测',
    ],
    [
      probed(
        'degraded',
        `音频通过 · 叮咚鸡答错 · ${heard('听写正确', '742')}`,
        { detection_source: 'audio_question' }
      ),
      'bad',
      '音频通过，叮咚鸡答错',
      '主动探测 · 数字音频',
    ],
    [
      passive('normal', 'WS 响应返回 top_p=1.00 (正常 astra 指纹)', {
        reason: 'top_p_1_0',
        observed_top_p: 1,
      }),
      'ok',
      '业务响应特征正常',
      '业务流量 · top_p 1.00',
    ],
    [
      passive(
        'degraded',
        'HTTP 响应缺少 x-codex-safety-buffering-enabled 且 top_p=0.98 (命中 luna 降级双信号)',
        {
          reason: 'safety_buffering_absent_and_top_p_098',
          observed_top_p: 0.98,
        }
      ),
      'bad',
      '业务响应带降级特征',
      '业务流量 · top_p 0.98 · 缺少安全缓冲标记',
    ],
  ])('reads a verdict: %#', (s, tone, text, sub) => {
    expect(probeText(s)).toMatchObject({ tone, text, sub, login: false })
  })

  it.each([
    ['BUSY(503)', '没测成：槽位繁忙（503）'],
    ['HTTP_429', '没测成：限流（429）'],
    ['HTTP_502', '没测成：请求返回 502'],
    ['HTTP_400: bad model', '没测成：请求返回 400：bad model'],
    ['incomplete SSE (900ms)', '没测成：响应中途断开'],
    ['200/SSE_FAIL (900ms)', '没测成：上游响应异常'],
    ['loopback /v1/responses timed out', '没测成：请求超时'],
    [
      '音频通过 · 糖果题未确定（超时或请求失败）',
      '没测成：糖果题没有结果（超时或请求失败）',
    ],
    [heard('无法判定', 'OK', '最简音频'), '没测成：回复无法判定，回答「OK」'],
    [
      'tunnel closed: 自定义音频不存在',
      '没测成：tunnel closed: 自定义音频不存在',
    ],
  ])('says a failed probe decided nothing: %s', (error, text) => {
    const s = probed('error', `${error} · 数字音频`, { last_error: error })
    expect(probeText(s)).toMatchObject({ tone: 'error', text, login: false })
  })

  it('points a dead login to re-authorization', () => {
    const error =
      'HTTP_401: account vm-1 requires reauthorization · authentication_error · auth_dead'
    expect(
      probeText(probed('error', `${error} · 数字音频`, { last_error: error }))
    ).toMatchObject({ text: '没测成：登录已失效', login: true })
    const other = 'HTTP_401: invalid internal key'
    expect(
      probeText(probed('error', other, { last_error: other }))
    ).toMatchObject({
      text: '没测成：请求返回 401：invalid internal key',
      login: false,
    })
  })

  it('shows unknown wording in full without guessing a verdict from it', () => {
    for (const result of ['normal', 'degraded'] as const) {
      for (const detail of [
        '200/OK (120ms) 新格式：正常或降级都可能',
        '说明里提到 200/听写错误 · 数字音频 · 听到「none」 · 输入 32 token',
      ]) {
        expect(probeText(probed(result, detail))).toMatchObject({
          tone: 'none',
          text: detail,
        })
      }
    }
    // A known reason code does not vouch for a sentence it did not come with.
    expect(
      probeText(passive('normal', '新的被动说明', { reason: 'top_p_1_0' }))
    ).toMatchObject({ tone: 'none', text: '新的被动说明', sub: '业务流量' })
  })

  it('tells never probed and recovered by hand apart', () => {
    expect(probeText(slot({}))).toMatchObject({
      tone: 'none',
      text: '还没测过',
    })
    expect(
      probeText(
        probed('degraded', heard('听写错误', 'none'), {
          detection_source: 'manual_recover',
        })
      )
    ).toMatchObject({
      tone: 'none',
      text: '手动恢复后还没测过',
      sub: '恢复前：听不到音频，回答「none」',
    })
  })
})

describe('last action in plain words', () => {
  const action = (last_action: string | null, over: Partial<PluginSlotState>) =>
    actionText(probed('degraded', 'x', { last_action, ...over }), 3)
  const restricted = { restricted: true, restricted_at: EARLIER }

  it.each<[string | null, Partial<PluginSlotState>, string]>([
    [null, {}, '还没有动作'],
    ['-', { last_probe_result: 'normal' }, '正常，不用处理'],
    ['-', { consecutive_degraded: 1 }, '记 1/3 次，暂不处置'],
    ['-', { consecutive_degraded: 1, ...restricted }, '记 1/3 次，继续受限'],
    [
      'PASSIVE_DEGRADED (2/3)',
      { consecutive_degraded: 2 },
      '记 2/3 次，暂不处置',
    ],
    [
      'TRANSIENT_ERR (streak unchanged)',
      { last_probe_result: 'error' },
      '不计入次数，结论不变',
    ],
    ['PASSIVE_OK', { last_probe_result: 'normal' }, '正常，次数清零'],
    [
      'PASSIVE_OK (等待音频和答题双测)',
      { last_probe_result: 'normal' },
      '次数清零，等音频和答题都通过再恢复',
    ],
    ['AUTO_RECOVER', { last_probe_result: 'normal' }, '已自动恢复调度'],
    ['MANUAL_RECOVER', {}, '已手动恢复调度'],
    [
      'RESTRICTED (passive)',
      { restricted: true, restricted_at: AT },
      '转为受限',
    ],
    ['SWAPPED (px-a -> px-b (h:1/label))', {}, '已换代理，次数清零'],
    [
      'SWAPPED (px-a -> px-b (h:1)); RESTRICTED',
      restricted,
      '已换代理，次数清零，继续受限',
    ],
    [
      'NO_ALT_PROXY; RESTRICTED',
      { restricted: true, restricted_at: AT },
      '没有可换的代理，转为受限',
    ],
    [
      'SWAP_ERR: bind limit; RESTRICTED',
      restricted,
      '换代理失败：bind limit，继续受限',
    ],
    [
      'SWAP_ERR: degraded_pool_changed',
      {},
      '换代理失败：选中的节点已不在专属代理池里，下次再选',
    ],
    ['NEW_ACTION (42)', {}, 'NEW_ACTION (42)'],
    ['NEW_ACTION; RESTRICTED', restricted, 'NEW_ACTION; RESTRICTED'],
  ])('%s', (raw, over, text) => {
    expect(action(raw, over)).toBe(text)
  })

  it('counts a passive hit on a restricted slot, whose stored action is an older one', () => {
    expect(
      action('SWAPPED (px-a -> px-b (h:1)); RESTRICTED', {
        ...restricted,
        detection_source: 'passive',
        consecutive_degraded: 1,
      })
    ).toBe('记 1/3 次，继续受限')
  })

  it('writes the exact local time, with the year only when it is another one', () => {
    const at = new Date(2026, 11, 25, 3, 1, 5).toISOString()
    expect(fmtClock(at, Date.parse(at))).toBe('12/25 03:01:05')
    expect(fmtClock(at, new Date(2027, 0, 9).getTime())).toBe(
      '2026/12/25 03:01:05'
    )
    expect(fmtClock('soon', 0)).toBe('soon')
  })
})
