import { describe, expect, it } from 'vitest'
import { ApiError } from '@/lib/api'
import {
  cragCredentialRecoveryFaults,
  cragSubscriptionErrors,
  describeClaimOrRedeemAuthForbidden,
  describeCragCreditSyncFailure,
  describeCragOrderActivationFailure,
  describeRebuildIdentityFailure,
} from './crag-subscription-errors'

const faults = Object.values(cragCredentialRecoveryFaults)

describe('cragCredentialRecoveryFaults', () => {
  it('tells the three causes apart', () => {
    expect(new Set(faults).size).toBe(faults.length)
    // The collision case is the one the operator can actually investigate, so
    // it has to name what to look at rather than just reporting a refusal.
    expect(cragCredentialRecoveryFaults.host_id_collision).toContain(
      '/etc/machine-id'
    )
  })

  it('promises no action that does not exist yet', () => {
    // Per the convention in this file: never mention a user action that is not
    // there. Unbinding and migrating to a replacement host are not implemented,
    // so pointing at them would send the operator looking for a missing button.
    for (const text of faults) {
      expect(text).not.toMatch(/迁移|注销|解绑/)
    }
  })

  it('does not restate a code the error table already covers', () => {
    // One message per situation, in one place. `auth_forbidden` states that the
    // credential was refused; these explain why self-recovery did not fix it.
    for (const text of faults) {
      expect(Object.values(cragSubscriptionErrors)).not.toContain(text)
    }
  })

  it('keeps to the two slot names the panel uses', () => {
    // The panel exposes exactly two numbers -- 充值可用槽位 and 使用中的槽位.
    // A third alias for either is how four names for one quantity happened before.
    for (const text of faults) {
      expect(text).not.toMatch(/剩余可用槽位|剩余可绑定槽位|订阅槽位额度/)
    }
  })

  it('gives non-circular order-preservation guidance when automatic activation hits auth_forbidden', () => {
    for (const recovery of [
      'not_activated',
      'host_id_collision',
      'failed',
    ] as const) {
      const text = describeCragOrderActivationFailure({
        errorCode: 'auth_forbidden',
        recovery,
        isAdmin: true,
      })
      expect(text).toContain('order_id')
      expect(text).toContain('device_uuid')
      expect(text).toContain('crag-shop-private/receipt.key')
      expect(text).not.toContain('请先完成兑换')
    }
  })

  it('tells buyers of a direct credit to retry here, without naming a target slot', () => {
    for (const errorCode of [
      undefined,
      'crag_subscription_authority_unavailable',
      'crag_subscription_sync_pending',
      'auth_forbidden',
      'constructor',
    ]) {
      const text = describeCragCreditSyncFailure({ errorCode })
      expect(text).toContain('付款和订单都已保留')
      expect(text).toContain('不要重复购买')
      expect(text).not.toMatch(/目标槽|已停止|native code/)
    }
  })

  it('guides operators to rebuild identity and then claim by order id on collision or not_activated', () => {
    for (const key of ['host_id_collision', 'not_activated'] as const) {
      expect(cragCredentialRecoveryFaults[key]).toContain('重建本机标识')
      expect(cragCredentialRecoveryFaults[key]).toContain('凭订单号取回')
    }
  })

  it('explains rebuild-identity failures with specific causes and next click steps instead of raw codes', () => {
    const cases: Array<[unknown, string, string]> = [
      [
        new ApiError('crag_subscription_storage_unavailable', 503, {
          code: 'crag_subscription_storage_unavailable',
        }),
        '数据目录',
        '重建本机标识',
      ],
      [
        new ApiError('crag_subscription_host_identity_unavailable', 503, {
          code: 'crag_subscription_host_identity_unavailable',
        }),
        'machine-id',
        '重建本机标识',
      ],
      [
        new ApiError('crag_subscription_origin_denied', 403, {
          code: 'crag_subscription_origin_denied',
        }),
        '来源校验',
        '重建本机标识',
      ],
      [
        new ApiError('crag_subscription_busy', 409, {
          code: 'crag_subscription_busy',
        }),
        '正在执行',
        '重建本机标识',
      ],
      [
        new ApiError('crag_subscription_failed', 500, {
          code: 'crag_subscription_failed',
        }),
        'HTTP 500',
        '授权与内核文件',
      ],
      [new Error('network boom'), 'network boom', '重建本机标识'],
    ]
    for (const [error, expectedCause, expectedNext] of cases) {
      const text = describeRebuildIdentityFailure(error, 'crag-v2')
      expect(text).toContain(expectedCause)
      expect(text).toContain(expectedNext)
      expect(text).not.toBe('crag_subscription_failed')
      expect(text).not.toContain('兑换尚未确认')
    }
  })

  it('explains claim and redeem auth_forbidden with clear next click guidance', () => {
    const reqId = '6945109e-80be-4d23-9793-68ba195765ce'
    const claimText = describeClaimOrRedeemAuthForbidden(
      new ApiError('auth_forbidden', 403, {
        code: 'auth_forbidden',
        details: { recovery: 'not_activated', authority_request_id: reqId },
      }),
      'claim',
      'crag-v2'
    )
    expect(claimText).toContain('重建本机标识')
    expect(claimText).toContain('凭订单号取回')
    expect(claimText).toContain(reqId)

    const geminiClaimText = describeClaimOrRedeemAuthForbidden(
      new ApiError('auth_forbidden', 403, {
        code: 'auth_forbidden',
        details: { recovery: 'host_id_collision' },
      }),
      'claim',
      'craggemini'
    )
    expect(geminiClaimText).toContain('CRAG Gemini')
    expect(geminiClaimText).toContain('重建本机标识')
    expect(geminiClaimText).toContain('凭订单号取回')
  })
})
