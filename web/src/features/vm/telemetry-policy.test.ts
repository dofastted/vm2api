import type { CragTelemetryState, Vm, VmTelemetryState } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { slotState } from '@/features/settings/telemetry-slot-state'
import { parseUploadLine } from '@/features/settings/telemetry-upload-log'
import { telemetryLive } from './seed-settings'
import { telemetryEnabled, telemetrySeedFlags } from './telemetry-policy'
import {
  classifyCragTelemetry,
  telemetryPolicyConfirmed,
  telemetryStatusLabel,
} from './telemetry-status'

describe('telemetry reads one bit', () => {
  it('is on only when telemetry_disabled is false', () => {
    expect(telemetryEnabled({ telemetry_disabled: false })).toBe(true)
    expect(telemetryEnabled({ telemetry_disabled: true })).toBe(false)
    expect(telemetryEnabled({})).toBe(false)
    expect(telemetryEnabled(undefined)).toBe(false)
    expect(telemetryEnabled({ telemetry_disabled: 'false' })).toBe(false)
  })

  it('derives the other flags from that bit', () => {
    expect(telemetrySeedFlags(true)).toEqual({
      telemetry_disabled: false,
      disable_nonessential_traffic: true,
      do_not_track: false,
    })
    expect(telemetrySeedFlags(false)).toEqual({
      telemetry_disabled: true,
      disable_nonessential_traffic: false,
      do_not_track: true,
    })
  })
})

describe('native policy acknowledgment', () => {
  const observed = (partial: Partial<VmTelemetryState>): VmTelemetryState => ({
    enabled: false,
    state: 'disabled',
    pending_events: 0,
    last_upload_at: null,
    last_error: null,
    ...partial,
  })

  it('does not overwrite an observed disabled state with desired opt-in', () => {
    const view = telemetryLive(
      { seed_policy: { telemetry_disabled: false } },
      observed({})
    )
    expect(view.desired).toBe(true)
    expect(view.on).toBe(false)
    expect(view.confirmed).toBe(false)
    expect(view.tone).toBe('unknown')
  })

  it('requires native disabled state and an empty queue to confirm opt-out', () => {
    expect(telemetryPolicyConfirmed(undefined, false)).toBe(false)
    expect(
      telemetryPolicyConfirmed(observed({ pending_events: 3 }), false)
    ).toBe(false)
    expect(
      telemetryPolicyConfirmed(
        observed({ enabled: true, state: 'uploading' }),
        false
      )
    ).toBe(false)
    expect(telemetryPolicyConfirmed(observed({}), false)).toBe(true)
  })

  it('does not confuse an applied but credential-gated policy with actual upload', () => {
    const view = telemetryLive(
      { seed_policy: { telemetry_disabled: false } },
      observed({ enabled: true, state: 'waiting_credentials' })
    )
    expect(view.confirmed).toBe(true)
    expect(view.on).toBe(true)
    expect(
      telemetryPolicyConfirmed(observed({ state: 'unsupported' }), false)
    ).toBe(false)
  })

  it('shows CRAG policy acknowledgment and real upload verification states', () => {
    const legacyCrag: CragTelemetryState = {
      state: 'launch_policy',
      enabled: true,
      error: null,
      upload_confirmed: false,
    }
    expect(telemetryPolicyConfirmed(legacyCrag, true)).toBe(true)
    expect(telemetryStatusLabel(legacyCrag, true)).toContain('未验证上传')

    const waitingCrag: CragTelemetryState = {
      ...legacyCrag,
      upload_supported: true,
      last_upload_at: null,
      last_error: null,
    }
    expect(telemetryStatusLabel(waitingCrag, true)).toContain('等待首次上传')

    const verifiedCrag: CragTelemetryState = {
      ...waitingCrag,
      upload_confirmed: true,
      last_upload_at: '2026-11-26T00:05:00.000Z',
    }
    expect(telemetryStatusLabel(verifiedCrag, true)).toContain('已验证上传')

    const failedCrag: CragTelemetryState = {
      ...waitingCrag,
      upload_confirmed: false,
      last_error: 'http_403',
    }
    expect(telemetryStatusLabel(failedCrag, true)).toBe(
      'CRAG 上传失败 · http_403'
    )

    const vm: Vm = {
      id: 'vm-crag-01',
      status: 'running',
      resolved_dataplane: 'crag',
      seed_policy: { telemetry_disabled: false },
    }
    expect(
      slotState(vm, {
        data: { vm, kernel: { telemetry: verifiedCrag } },
        isPending: false,
        isError: false,
      }).live
    ).toBe('live')
    expect(
      slotState(vm, {
        data: { vm, kernel: { telemetry: failedCrag } },
        isPending: false,
        isError: false,
      }).live
    ).toBe('blocked')
    expect(
      slotState(vm, {
        data: { vm, kernel: { telemetry: waitingCrag } },
        isPending: false,
        isError: false,
      }).live
    ).toBe('policy')

    const disabled = { ...legacyCrag, enabled: false }
    expect(telemetryPolicyConfirmed(disabled, false)).toBe(true)
    expect(telemetryStatusLabel(disabled, false)).not.toContain('队列')
    const pending = { ...legacyCrag, enabled: null, error: '需要重启' }
    expect(telemetryPolicyConfirmed(pending, false)).toBe(false)
    expect(telemetryStatusLabel(pending, true)).toBe('需要重启')
  })

  it('distinguishes idle verified CRAG slots from stalled backlogs, audit write errors, and opt-out contradictions', () => {
    const now = Date.parse('2026-12-05T19:30:00.000Z')
    const vm: Vm = {
      id: 'vm-35',
      status: 'running',
      resolved_dataplane: 'crag',
      seed_policy: { telemetry_disabled: false },
    }
    const detailOf = (telemetry: CragTelemetryState) => ({
      data: { vm, kernel: { telemetry } },
      isPending: false,
      isError: false,
    })

    // 1. Idle slot: last upload 6 hours ago, 0 pending events, no errors -> still live (no false positive).
    const idleSlot: CragTelemetryState = {
      state: 'launch_policy',
      enabled: true,
      opted_out: false,
      error: null,
      upload_confirmed: true,
      upload_supported: true,
      last_upload_at: '2026-12-05T13:30:00.000Z',
      last_attempt_at: '2026-12-05T13:30:00.000Z',
      last_error: null,
      audit_write_error: null,
      pending_events: 0,
      sent_events_total: 12,
      failed_batches_total: 0,
      upload_interval_seconds: 600,
    }
    expect(classifyCragTelemetry(idleSlot, true, { now })).toEqual({
      kind: 'verified',
    })
    expect(slotState(vm, detailOf(idleSlot), { now }).live).toBe('live')
    expect(
      telemetryLive({ seed_policy: { telemetry_disabled: false } }, idleSlot, {
        now,
      }).tone
    ).toBe('on')

    // 2. Normal in-interval batching (pending > 0 within 2*600 + 120 = 1320s) -> still live.
    const batchingSlot: CragTelemetryState = {
      ...idleSlot,
      last_upload_at: '2026-12-05T19:20:00.000Z',
      pending_events: 4,
    }
    expect(classifyCragTelemetry(batchingSlot, true, { now })).toEqual({
      kind: 'verified',
    })
    expect(slotState(vm, detailOf(batchingSlot), { now }).live).toBe('live')

    // 3. Stalled backlog: pending > 0 and last upload > (2*600 + 120)s ago -> blocked, NOT false-green.
    const stalledSlot: CragTelemetryState = {
      ...idleSlot,
      last_upload_at: '2026-12-05T19:00:00.000Z',
      pending_events: 15,
    }
    expect(classifyCragTelemetry(stalledSlot, true, { now }).kind).toBe(
      'stalled_backlog'
    )
    expect(slotState(vm, detailOf(stalledSlot), { now }).live).toBe('blocked')
    expect(telemetryStatusLabel(stalledSlot, true, { now })).toBe(
      'CRAG 上传停滞 · 积压 15 条'
    )
    expect(
      telemetryLive(
        { seed_policy: { telemetry_disabled: false } },
        stalledSlot,
        { now }
      ).tone
    ).toBe('off')

    // Custom upload interval (60s -> stale threshold 240s = 4 min) respected via seed / opts.
    const shortIntervalStalled: CragTelemetryState = {
      ...idleSlot,
      upload_interval_seconds: null,
      last_upload_at: '2026-12-05T19:25:00.000Z',
      pending_events: 3,
    }
    expect(
      slotState(vm, detailOf(shortIntervalStalled), {
        now,
        uploadIntervalSeconds: 60,
      }).live
    ).toBe('blocked')
    expect(
      telemetryLive(
        {
          seed_policy: { telemetry_disabled: false },
          upload_interval_seconds: 60,
        },
        shortIntervalStalled,
        { now }
      ).tone
    ).toBe('off')

    // 4. Pending events with no upload_confirmed: before first attempt -> waiting (policy, not blocked, not green).
    const freshWaiting: CragTelemetryState = {
      ...idleSlot,
      upload_confirmed: false,
      last_upload_at: null,
      last_attempt_at: null,
      pending_events: 2,
    }
    expect(slotState(vm, detailOf(freshWaiting), { now }).live).toBe('policy')
    expect(telemetryStatusLabel(freshWaiting, true, { now })).toBe(
      'CRAG 已确认开启 · 等待首次上传（待发 2 条）'
    )
    expect(
      telemetryLive(
        { seed_policy: { telemetry_disabled: false } },
        freshWaiting,
        { now }
      ).tone
    ).toBe('unknown')

    // After an attempt still no confirmed upload while events pending -> stalled_backlog (blocked).
    const attemptedUnconfirmed: CragTelemetryState = {
      ...freshWaiting,
      last_attempt_at: '2026-12-05T19:29:00.000Z',
    }
    expect(slotState(vm, detailOf(attemptedUnconfirmed), { now }).live).toBe(
      'blocked'
    )

    // 5. audit_write_error breaks false-green even when upload_confirmed is true.
    const auditErrorSlot: CragTelemetryState = {
      ...idleSlot,
      last_upload_at: '2026-12-05T19:29:00.000Z',
      audit_write_error: 'permission_denied',
    }
    expect(slotState(vm, detailOf(auditErrorSlot), { now }).live).toBe(
      'blocked'
    )
    expect(telemetryStatusLabel(auditErrorSlot, true, { now })).toBe(
      'CRAG 日志写入异常 · permission_denied'
    )
    expect(
      telemetryLive(
        { seed_policy: { telemetry_disabled: false } },
        auditErrorSlot,
        { now }
      ).tone
    ).toBe('off')

    // 6. last_error breaks false-green even when upload_confirmed was previously true.
    const errorAfterSuccess: CragTelemetryState = {
      ...idleSlot,
      last_upload_at: '2026-12-05T19:29:00.000Z',
      last_error: 'telemetry_transport_failed',
    }
    expect(slotState(vm, detailOf(errorAfterSuccess), { now }).live).toBe(
      'blocked'
    )
    expect(telemetryStatusLabel(errorAfterSuccess, true, { now })).toBe(
      'CRAG 上传失败 · telemetry_transport_failed'
    )

    // 7. Unexpected opt-out contradiction (enabled === true && opted_out === true) -> blocked + unconfirmed.
    const optedOutContradiction: CragTelemetryState = {
      ...idleSlot,
      enabled: true,
      opted_out: true,
      upload_confirmed: false,
    }
    expect(telemetryPolicyConfirmed(optedOutContradiction, true)).toBe(false)
    expect(slotState(vm, detailOf(optedOutContradiction), { now }).live).toBe(
      'blocked'
    )
    expect(telemetryStatusLabel(optedOutContradiction, true, { now })).toBe(
      'CRAG 遥测被槽内设置禁用'
    )
    expect(
      telemetryLive(
        { seed_policy: { telemetry_disabled: false } },
        optedOutContradiction,
        { now }
      ).tone
    ).toBe('off')

    // Intentional disable (desired false, enabled false, opted_out true) -> off & confirmed.
    const disabledVm: Vm = {
      ...vm,
      seed_policy: { telemetry_disabled: true },
    }
    const disabledSlot: CragTelemetryState = {
      ...idleSlot,
      enabled: false,
      opted_out: true,
      upload_confirmed: false,
    }
    expect(telemetryPolicyConfirmed(disabledSlot, false)).toBe(true)
    expect(slotState(disabledVm, detailOf(disabledSlot), { now }).live).toBe(
      'off'
    )

    // CRAG 6.0.2 JSON log line with milliseconds and source:"crag" parses cleanly.
    const parsed = parseUploadLine(
      JSON.stringify({
        at: '2026-12-05T19:10:00.123Z',
        ok: true,
        events: 5,
        error: null,
        source: 'crag',
      })
    )
    expect(parsed).not.toBeNull()
    expect(parsed?.events).toBe(5)
    expect(parsed?.ok).toBe(true)
    expect(JSON.parse(parsed!.raw)).toEqual({
      at: '2026-12-05T19:10:00.123Z',
      ok: true,
      events: 5,
      error: null,
    })

    for (const bad of [
      { at: '2026-12-05T19:10:00+08:00', ok: true, events: 1, error: null },
      { at: '2026-12-05T19:10:00', ok: true, events: 1, error: null },
      { at: '2026-02-30T00:00:00Z', ok: true, events: 1, error: null },
      { at: '0001-02-29T10:00:00Z', ok: true, events: 1, error: null },
      { at: '1900-02-29T10:00:00Z', ok: true, events: 1, error: null },
      { at: '2026-12-05T19:10:00Z', ok: true, events: 1001, error: null },
      { at: '2026-12-05T19:10:00Z', ok: true, events: 1.5, error: null },
      { at: '2026-12-05T19:10:00Z', ok: false, events: 0, error: 'BAD_ERR' },
    ]) {
      expect(parseUploadLine(JSON.stringify(bad))).toBeNull()
    }
    for (const validAt of [
      '0099-12-05T19:10:00Z',
      '0000-02-29T10:00:00Z',
      '2000-02-29T10:00:00Z',
    ]) {
      const lowYearParsed = parseUploadLine(
        JSON.stringify({ at: validAt, ok: true, events: 1, error: null })
      )
      expect(lowYearParsed).not.toBeNull()
      expect(lowYearParsed?.at).toBe(Date.parse(validAt))
    }
    expect(
      parseUploadLine(
        JSON.stringify({
          at: '2026-12-05T19:10:00Z',
          ok: false,
          events: 0,
          error: 'rate_limit_429',
        })
      )?.error
    ).toBe('rate_limit_429')
  })
})
