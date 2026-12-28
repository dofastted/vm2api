import type { BillingItem } from '@/types/panel-billing'
import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { splitBilling } from './split'

function row(vm_id: string, cost: number): BillingItem {
  return {
    vm_id,
    requests: 1,
    ok: 1,
    fail: 0,
    tokens_in: 10,
    tokens_out: 5,
    cost_usd: cost,
  }
}

const vms = new Map<string, Vm>([
  ['vm-c', { id: 'vm-c', platform: 'anthropic' } as Vm],
  ['vm-g', { id: 'vm-g', platform: 'openai' } as Vm],
])

describe('billing platform split', () => {
  it('puts GPT slots under GPT and Claude slots under Claude', () => {
    const out = splitBilling([row('vm-c', 2), row('vm-g', 3)], 'vm', vms)
    expect(out.claude.cost_usd).toBe(2)
    expect(out.gpt.cost_usd).toBe(3)
  })

  it('does not count unknown slots as Claude', () => {
    const out = splitBilling([row('vm-gone', 7)], 'vm', new Map())
    expect(out.rows[0].kind).toBeNull()
    expect(out.claude.cost_usd).toBe(0)
    expect(out.gpt.cost_usd).toBe(0)
    expect(out.other.cost_usd).toBe(7)
  })

  it('does not split when grouped by key', () => {
    const out = splitBilling([row('vm-g', 3)], 'key', vms)
    expect(out.rows[0].kind).toBeNull()
  })

  it('classifies Gemini slots into the Gemini bucket with or without loaded inventory', () => {
    const geminiVm = {
      id: 'celly131417',
      gemini: { id: 'celly131417' },
    } as Vm
    const mapWithGemini = new Map<string, Vm>([
      ...vms,
      ['celly131417', geminiVm],
      ['gemini:celly131417', geminiVm],
    ])
    const geminiRow: BillingItem = {
      vm_id: 'gemini:celly131417',
      requests: 1600,
      ok: 1580,
      fail: 20,
      tokens_in: 500_000,
      tokens_out: 120_000,
      cost_usd: 18.75,
    }
    const loaded = splitBilling(
      [row('vm-c', 2), geminiRow],
      'vm',
      mapWithGemini
    )
    expect(loaded.rows[1].kind).toBe('gemini')
    expect(loaded.rows[1].vm?.id).toBe('celly131417')
    expect(loaded.gemini.requests).toBe(1600)
    expect(loaded.gemini.cost_usd).toBe(18.75)
    expect(loaded.claude.cost_usd).toBe(2)

    const unloaded = splitBilling([geminiRow], 'vm', new Map())
    expect(unloaded.rows[0].kind).toBe('gemini')
    expect(unloaded.gemini.requests).toBe(1600)
    expect(unloaded.gemini.cost_usd).toBe(18.75)
    expect(unloaded.claude.cost_usd).toBe(0)
  })
})
