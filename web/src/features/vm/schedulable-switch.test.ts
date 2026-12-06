import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { vmSchedulableProps } from './schedulable-switch'

const vm = (over: Partial<Vm>): Vm => ({ id: 'vm-01', ...over })

describe('vmSchedulableProps', () => {
  it('受限 (legacy schedule_state or Rust two-state restricted flag) still reads as 调度开', () => {
    const legacy = vmSchedulableProps(
      vm({
        schedule_state: 'restricted',
        schedulable: false,
        restriction_reason: 'maintenance',
      })
    )
    expect(legacy.schedulable).toBe(true)
    expect(legacy.scheduleState).toBe('restricted')

    const twoState = vmSchedulableProps(
      vm({
        schedule_state: 'on',
        availability_state: 'available',
        restricted: true,
        restrict_reasons: ['quota_gate_reached'],
      })
    )
    expect(twoState.schedulable).toBe(true)
    expect(twoState.scheduleState).toBe('on')
    expect(twoState.restricted).toBe(true)
    expect(twoState.restrictionLabel).toBe('额度触线')
  })

  it('不可调度 and 调度关 read as off', () => {
    const bad = vmSchedulableProps(
      vm({
        schedule_state: 'unschedulable',
        schedulable: false,
        unschedulable_text: '代理失配',
      })
    )
    expect(bad.schedulable).toBe(false)
    expect(bad.unschedulableText).toBe('代理失配')
    expect(vmSchedulableProps(vm({ schedule_state: 'off' })).schedulable).toBe(
      false
    )
    expect(vmSchedulableProps(vm({ schedule_state: 'on' })).schedulable).toBe(
      true
    )
  })
})
