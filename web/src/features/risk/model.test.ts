import type { UsageLogRow } from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import {
  PASS_REASONS,
  evidenceOf,
  jevKeyStatusTone,
  riskSearch,
  stageViaFilter,
} from './model'
import { formatBanReasonLabel } from './upstream-400'

describe('risk audit navigation', () => {
  it.each(['distill', 'hard-regex', 'refusal'])(
    'opens the matching preflight rule from a legacy %s link',
    (rule) => {
      expect(riskSearch({ view: rule })).toEqual({ view: 'preflight', rule })
    }
  )

  it('keeps explicit JEV, copy, and preflight deep links', () => {
    expect(riskSearch({ view: 'jev', rule: 'refusal' })).toEqual({
      view: 'jev',
    })
    expect(riskSearch({ view: 'copy', rule: 'refusal' })).toEqual({
      view: 'copy',
    })
    expect(riskSearch({ view: 'preflight', rule: 'refusal' })).toEqual({
      view: 'preflight',
      rule: 'refusal',
    })
  })

  it('defaults to status for previous overview links and unrecognized pages', () => {
    for (const view of [undefined, 'all', 'pass', 'status', 'invalid']) {
      expect(riskSearch({ view, rule: 'refusal' })).toEqual({ view: 'status' })
    }
    expect(riskSearch({ view: 'preflight', rule: 'invalid' })).toEqual({
      view: 'preflight',
      rule: 'distill',
    })
  })

  it('maps refusal_session labels and server-side via filters', () => {
    expect(stageViaFilter('jev')).toBe('jev')
    expect(stageViaFilter('distill')).toBe('distill-detect')
    expect(stageViaFilter('refusal')).toBe('refusal-guard')
    expect(stageViaFilter('all')).toBeUndefined()
    expect(
      evidenceOf({
        via: 'refusal-guard',
        finalState: 'refusal_session',
      } as UsageLogRow)
    ).toBe('封禁会话')
  })

  it('formats fine-grained upstream refusal and 400 ban reasons cleanly', () => {
    expect(formatBanReasonLabel('upstream:flagged_session')).toContain(
      'Flag Session'
    )
    expect(formatBanReasonLabel('upstream:api_error_refusal')).toContain(
      'API Error Refusal'
    )
    expect(formatBanReasonLabel('upstream:unable_to_respond')).toContain(
      'Unable to Respond'
    )
    expect(formatBanReasonLabel('upstream_400:third_party_client')).toContain(
      '第三方客户端计费拒绝'
    )
  })

  it('covers classifier, trusted, and jev-downgrade pass reasons and unified key status tones', () => {
    expect(PASS_REASONS).toHaveProperty('classifier')
    expect(PASS_REASONS).toHaveProperty('trusted')
    expect(PASS_REASONS).toHaveProperty('jev-downgrade')

    expect(jevKeyStatusTone('cooling', { seconds_left: 15 })).toMatchObject({
      key: 'warn',
      cls: 'warn',
      text: expect.stringContaining('15'),
    })
    expect(jevKeyStatusTone('normal').key).toBe('ok')
    expect(jevKeyStatusTone('nonexistent').key).toBe('caution')
  })
})
