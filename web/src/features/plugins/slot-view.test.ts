import type { PluginSlotState } from '@/types/panel-plugins'
import { describe, expect, it } from 'vitest'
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
