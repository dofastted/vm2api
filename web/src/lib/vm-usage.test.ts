import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  credentialLifecycleTooltip,
  formatLifecycleDuration,
  isLeftoverUsageRow,
  sumVmLifetimeUsage,
  usageAccountForVm,
  vmTotalCost,
  vmTotalRequests,
  vmTotalTokens,
} from '@/lib/vm-usage'
import { vmCostLedger } from './vm-usage'

describe('fleet lifetime usage', () => {
  it('counts independent lifecycles once each and dedupes account fallbacks separately', () => {
    const account: Vm = {
      id: 'fallback',
      account_uuid: 'shared',
      lifetime_usage: { cost: 30, tokens: 300 },
    }
    const credential: Vm = {
      ...account,
      id: 'credential',
      credential_lifecycle: {
        lifecycle_id: 'lc-1',
        credential_key: 'shared',
        provider: 'anthropic',
        status: 'active',
        loaded_at: null,
        requests: 1,
        success_requests: 1,
        error_requests: 0,
        total_cost: 5,
        total_tokens: 50,
      },
    }
    const lifecycle = credential.credential_lifecycle!
    const codex: Vm = {
      id: 'codex-1',
      platform: 'openai',
      org_uuid: 'shared',
      lifetime_usage: { cost: 20, tokens: 200 },
    }
    const vms = [
      account,
      { ...account, id: 'fallback-copy' },
      credential,
      { ...credential, id: 'credential-copy' },
      {
        ...credential,
        id: 'another',
        credential_lifecycle: { ...lifecycle, lifecycle_id: 'lc-2' },
      },
      {
        ...credential,
        id: 'empty',
        credential_lifecycle: {
          ...lifecycle,
          lifecycle_id: 'empty',
          requests: 0,
          total_cost: 0,
          total_tokens: 0,
        },
      },
      codex,
      { ...codex, id: 'codex-2' },
      { id: 'retained', total_cost: 2, total_tokens: 20 },
    ]
    expect(sumVmLifetimeUsage(vms)).toEqual({ cost: 62, tokens: 620 })
    expect(sumVmLifetimeUsage([...vms].reverse())).toEqual({
      cost: 62,
      tokens: 620,
    })
  })
})

describe('GPT vm-id usage rows are live when the slot has no uuid', () => {
  const vm = {
    id: 'vm-codex-01',
    email: 'lemeryvorhees@gmail.com',
    platform: 'openai',
  } as Vm
  const row = {
    account_id: 'vm-codex-01',
    vm_id: 'vm-codex-01',
    total_cost: 139.87,
    today_cost: 24.86,
    window_5h_cost: 0.43,
    window_7d_cost: 139.87,
  }

  it('does not treat a GPT vm-id row as leftover', () => {
    expect(isLeftoverUsageRow(row, vm)).toBe(false)
  })

  it('joins the row so the VM page can show spend', () => {
    expect(usageAccountForVm(vm, [row])?.total_cost).toBe(139.87)
    expect(vmTotalCost(vm, [row])).toBe(139.87)
  })

  it('uses the current account lifetime even when the slot history is higher', () => {
    expect(
      vmTotalCost({ ...vm, lifetime_usage: { cost: 0, tokens: 0 } }, [row])
    ).toBe(0)
    expect(
      vmTotalCost({ ...vm, lifetime_usage: { cost: 300, tokens: 500 } }, [row])
    ).toBe(300)
  })

  it('still drops a reused Claude slot leftover', () => {
    const claude = { id: 'vm-02', account_uuid: 'new-uuid' } as Vm
    const leftover = {
      account_id: 'vm-02',
      vm_id: 'vm-02',
      total_cost: 0,
      today_cost: 0,
    }
    expect(isLeftoverUsageRow(leftover, claude)).toBe(true)
    expect(usageAccountForVm(claude, [leftover])).toBeNull()
  })
})

describe('vm cost ledger labels', () => {
  it('keeps recovered Codex lifecycle spend separate from shared organization and slot history', () => {
    const member = (id: string, cost: number, tokens: number) =>
      ({
        id,
        platform: 'openai',
        org_uuid: 'shared-org',
        total_cost: 999,
        lifetime_usage: { cost, tokens, requests: 49 },
        credential_lifecycle: {
          lifecycle_id: `${id}-json`,
          credential_key: 'openai:shared-org',
          provider: 'openai',
          usage_source: 'retained_logs',
          requests: 49,
          total_cost: cost,
          total_tokens: tokens,
        },
      }) as Vm
    const a = member('slot-a', 13, 350)
    const b = member('slot-b', 20.5, 700)
    expect(vmCostLedger(a)[2]).toMatchObject({ cost: 13, tokens: 350 })
    expect(vmCostLedger(b)[2]).toMatchObject({ cost: 20.5, tokens: 700 })
    expect(vmCostLedger(a)[2].note).toContain('含保留日志补算')
    expect(sumVmLifetimeUsage([a, b])).toEqual({ cost: 33.5, tokens: 1050 })
    const swapped = member('swapped', 0, 0)
    expect(vmTotalCost(swapped)).toBe(0)
  })

  it('names an archived account total and a retained-log fallback separately', () => {
    const archived = vmCostLedger({
      id: 'vm-1',
      total_cost: 4,
      total_tokens: 9,
      lifetime_usage: { cost: 12, tokens: 30 },
    } as never)
    expect(archived[2]).toMatchObject({
      label: '账号总计',
      note: '账号总计',
      cost: 12,
      tokens: 30,
    })

    const retained = vmCostLedger(
      { id: 'vm-2', total_cost: 7, total_tokens: 11 } as never,
      [{ account_id: 'vm-2', vm_id: 'vm-2', total_cost: 19, total_tokens: 41 }]
    )
    expect(retained[2]).toMatchObject({
      label: '日志合计',
      note: '保留日志合计',
      cost: 19,
      tokens: 41,
    })
    // 可见标签本身必须能区分两种口径：`note` 走 `title`，触屏无悬停、
    // 这两处又是不可聚焦的 `<td>`/`<span>`，不能让它承载唯一的区分。
    expect(retained[2].label).not.toBe(archived[2].label)
  })

  it('prefers credential_lifecycle for cost/tokens/requests and labels ledger as 凭证累计', () => {
    const lcVm = {
      id: 'vm-a-01',
      total_cost: 4,
      total_tokens: 9,
      lifetime_usage: { cost: 12, tokens: 30, requests: 2 },
      credential_lifecycle: {
        lifecycle_id: 'lc-1',
        credential_key: 'anthropic:uuid-1',
        provider: 'anthropic',
        status: 'active',
        loaded_at: '2026-11-20T08:00:00Z',
        active_ms: 90_000_000,
        requests: 42,
        success_requests: 40,
        error_requests: 2,
        total_tokens: 120_000,
        total_cost: 18.5,
      },
    } as Vm

    expect(vmTotalCost(lcVm)).toBe(18.5)
    expect(vmTotalTokens(lcVm)).toBe(120_000)
    expect(vmTotalRequests(lcVm)).toBe(42)
    expect(formatLifecycleDuration(90_000_000)).toBe('1天1时')
    expect(formatLifecycleDuration(45_000)).toBe('45秒')
    expect(credentialLifecycleTooltip(lcVm.credential_lifecycle)).toContain(
      '42 请求 (成功率 95.2%)'
    )
    const ledger = vmCostLedger(lcVm)
    expect(ledger[2]).toMatchObject({
      label: '凭证累计',
      cost: 18.5,
      tokens: 120_000,
    })
    expect(ledger[2].note).toContain('凭证全生命周期统计')
  })

  it('falls back to lifetime_usage when credential_lifecycle has zero usage and merges Gemini account rows', () => {
    const geminiVm = {
      id: 'celly131417',
      gemini: { id: 'celly131417' },
      requests: 1600,
      total_cost: 24.5,
      total_tokens: 900_000,
      lifetime_usage: { cost: 24.5, tokens: 900_000, requests: 1600 },
      credential_lifecycle: {
        lifecycle_id: 'lc-g-empty',
        credential_key: 'gemini:email:celly131417@gmail.com',
        provider: 'gemini',
        status: 'active',
        loaded_at: '2026-11-20T08:00:00Z',
        requests: 0,
        success_requests: 0,
        error_requests: 0,
        total_tokens: 0,
        total_cost: 0,
      },
    } as Vm

    expect(vmTotalRequests(geminiVm)).toBe(1600)
    expect(vmTotalCost(geminiVm)).toBe(24.5)
    expect(vmTotalTokens(geminiVm)).toBe(900_000)
    expect(vmCostLedger(geminiVm)[2].label).toBe('账号总计')

    // Newly swapped credential with both zero stays zero.
    const swapped = {
      ...geminiVm,
      lifetime_usage: { cost: 0, tokens: 0, requests: 0 },
    } as Vm
    expect(vmTotalRequests(swapped)).toBe(0)
    expect(vmTotalCost(swapped)).toBe(0)

    const merged = usageAccountForVm(geminiVm, [
      {
        account_id: 'celly131417',
        vm_id: 'celly131417',
        requests: 1200,
        total_cost: 18,
        total_tokens: 700_000,
        window_7d_requests: 1200,
        window_7d_cost: 18,
      },
      {
        account_id: 'gemini:email:celly131417@gmail.com',
        vm_id: 'gemini:celly131417',
        requests: 400,
        total_cost: 6.5,
        total_tokens: 200_000,
        window_7d_requests: 400,
        window_7d_cost: 6.5,
      },
    ])
    expect(merged?.requests).toBe(1600)
    expect(merged?.total_cost).toBe(24.5)
    expect(merged?.window_7d_requests).toBe(1600)
    expect(merged?.window_7d_cost).toBe(24.5)
  })
})
