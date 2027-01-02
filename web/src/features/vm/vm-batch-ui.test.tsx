import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { TooltipProvider } from '@/components/ui/tooltip'
import {
  clearVmRestriction,
  recoverCopy,
  restrictionTitle,
} from './clear-restriction'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { VmBatchBar } from './vm-batch-bar'
import { batchActionPermissions } from './vm-batch-selection'
import { VmBriefList } from './vm-brief-list'
import { groupSlots, slotAction } from './vm-brief-model'
import { VmTable } from './vm-list-table'
import { DEFAULT_COL_ORDER } from './vm-table-columns'

vi.mock('./vm-actions-context', () => ({ useVmActions: () => ({}) }))
vi.mock('@/lib/api', () => ({ api: vi.fn() }))
vi.mock('./vm-action-menu', () => ({ VmActionMenu: () => null }))
vi.mock('./vm-owner-line', () => ({ VmRentedMark: () => null }))
vi.mock('./vm-perms', () => ({
  useVmPerms: () => ({ admin: true, power: true, credential: true }),
}))

const sampleVms: Vm[] = [
  {
    id: 'vm-01',
    name: 'Alpha',
    has_token: true,
    schedule_state: 'on',
    cooldown_until: Date.now() + 60_000,
    cooldown_reason: 'rate_limit',
  },
  {
    id: 'vm-02',
    name: 'Beta',
    has_token: false,
    schedulable: false,
    schedule_state: 'unschedulable',
    unschedulable_reason: 'oauth_revoked',
  },
]

function wrap(node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>
  )
}

describe('VM batch UI components', () => {
  it('recovers kernel faults before clearing cooldown and circuit, without rebooting ordinary cooldowns', async () => {
    const request = vi.mocked(api)
    request.mockReset()
    request.mockResolvedValue({ ok: true })
    await clearVmRestriction({
      id: 'vm/fault',
      restriction_reason: 'kernel_faulted',
      circuit: {
        state: 'open',
        failures: 3,
        threshold: 3,
        open_until: Date.now() + 60_000,
        open_ms: 60_000,
      },
    })
    expect(request.mock.calls.map(([url]) => url)).toEqual([
      '/api/panel/vms/vm%2Ffault/recover',
      '/api/panel/vms/vm%2Ffault/cooldown/clear',
      '/api/panel/vms/vm%2Ffault/circuit/reset',
    ])
    expect(
      request.mock.calls.every(([, init]) => init?.method === 'POST')
    ).toBe(true)
    request.mockClear()
    await clearVmRestriction({
      id: 'vm-cool',
      cooldown_until: Date.now() + 60_000,
    })
    expect(request.mock.calls.map(([url]) => url)).toEqual([
      '/api/panel/vms/vm-cool/cooldown/clear',
    ])
    request.mockClear()
    request.mockRejectedValueOnce(new Error('recover failed'))
    await expect(
      clearVmRestriction({
        id: 'vm-fail',
        restriction_reason: 'kernel_faulted',
      })
    ).rejects.toThrow('recover failed')
    expect(request).toHaveBeenCalledTimes(1)
    request.mockClear()
    request.mockResolvedValueOnce({
      ok: false,
      steps: [{ ok: false, message: 'watchdog reset failed' }],
    })
    await expect(
      clearVmRestriction({
        id: 'vm-fail',
        restriction_reason: 'kernel_faulted',
      })
    ).rejects.toThrow('watchdog reset failed')
    expect(request).toHaveBeenCalledTimes(1)
  })

  it('renders admin vs non-admin batch bar actions and counts', () => {
    const adminHtml = wrap(
      <VmBatchBar
        visibleVms={sampleVms}
        selectedVms={[sampleVms[0]]}
        hiddenSelectedCount={1}
        perms={batchActionPermissions('admin')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(adminHtml).toContain('已选 1 台')
    expect(adminHtml).toContain('含 1 台不在当前筛选')
    expect(adminHtml).toContain('勾选受限 (1)')
    expect(adminHtml).toContain('勾选异常 (1)')
    expect(adminHtml).toContain('恢复状态 (1)')
    expect(adminHtml).toContain('关闭调度 (1)')
    expect(adminHtml).toContain('重置槽位 (1)')
    expect(adminHtml).toContain('删除 (1)')
    expect(adminHtml).toContain('hidden h-4 sm:block')
    expect(adminHtml).toContain('sm:ms-auto')
    expect(adminHtml).not.toContain('class="ms-auto')

    const userHtml = wrap(
      <VmBatchBar
        visibleVms={sampleVms}
        selectedVms={[sampleVms[0]]}
        hiddenSelectedCount={0}
        perms={batchActionPermissions('user')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(userHtml).toContain('恢复状态 (1)')
    expect(userHtml).toContain('关闭调度 (1)')
    expect(userHtml).not.toContain('重置槽位')
    expect(userHtml).not.toContain('删除 (')
  })

  it('分页时区分本页与全部筛选结果，并提示其他页已选多少', () => {
    const html = wrap(
      <VmBatchBar
        visibleVms={sampleVms}
        pageIds={['vm-02']}
        selectedVms={[sampleVms[0]]}
        hiddenSelectedCount={0}
        perms={batchActionPermissions('admin')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(html).toContain('本页 0 台，其他页 1 台')
    expect(html).toContain('全选本页 (1)')
    expect(html).toContain('全选全部筛选结果 (2)')
  })

  it('两种模式都只在批量勾选时出现勾选框', () => {
    const selection = {
      selectedIds: new Set(['vm-01']),
      onToggle: () => undefined,
      onToggleMany: () => undefined,
    }
    const table = (picking: boolean) =>
      wrap(
        <VmTable
          vms={sampleVms}
          columns={{
            order: [...DEFAULT_COL_ORDER],
            hidden: [],
            firstWidth: null,
            widths: {},
            setOrder: () => undefined,
            setHidden: () => undefined,
            setFirstWidth: () => undefined,
            setWidth: () => undefined,
            changed: false,
            reset: () => undefined,
          }}
          sort={[]}
          onSortChange={() => undefined}
          onPageChange={() => undefined}
          onOpen={() => undefined}
          selection={picking ? selection : undefined}
        />
      )
    expect(table(false)).not.toContain('role="checkbox"')
    const batchTable = table(true)
    expect(batchTable).toContain('aria-label="全选当前列表槽位"')
    expect(batchTable).toContain('aria-label="选择 Alpha"')
    expect(batchTable).toContain('aria-selected="true"')

    const list = (picking: boolean, pin = false) =>
      wrap(
        <VmBriefList
          groups={groupSlots(sampleVms, pin)}
          showSlotCode
          openId={null}
          onOpen={() => undefined}
          selection={picking ? selection : undefined}
        />
      )
    expect(list(false)).not.toContain('role="checkbox"')
    const batchList = list(true)
    expect(batchList).toContain('aria-label="选择 Alpha"')
    expect(batchList).toContain('aria-label="全选当前列表槽位"')
    expect(list(true, true)).toContain('aria-label="选择受限组"')
    expect(list(true, true)).toContain('aria-label="选择不可用组"')
    expect(batchList.match(/data-selected=""/g)).toHaveLength(1)
  })

  it('treats account_missing and account_disabled unschedulable reasons as credential reauth', () => {
    for (const reason of ['account_missing', 'account_disabled']) {
      expect(
        slotAction({
          id: `vm-${reason}`,
          has_token: true,
          schedulable: false,
          schedule_state: 'unschedulable',
          unschedulable_reason: reason,
        })
      ).toEqual({ kind: 'reauth', label: '重新授权' })
    }
  })

  it('maps kernel_faulted and restriction_text fallbacks in restrictionTitle', () => {
    expect(
      restrictionTitle({
        id: 'vm-kernel',
        schedule_state: 'restricted',
        restriction_reason: 'kernel_faulted',
        restriction_text: '内核故障',
      })
    ).toBe('内核故障')
    expect(
      restrictionTitle({
        id: 'vm-kernel-fallback',
        schedule_state: 'restricted',
        restriction_reason: 'kernel_faulted',
      })
    ).toBe('内核故障：自动恢复预算已耗尽')
    expect(
      restrictionTitle({
        id: 'vm-restricted-text',
        schedule_state: 'restricted',
        restriction_text: '代理受限中',
      })
    ).toBe('代理受限中')
  })

  it('says 解除受限 for degradation-restricted accounts and keeps the cooldown copy otherwise', () => {
    const degraded: Vm['openai_degradation'] = {
      status: 'degraded',
      consecutive_degraded: 3,
      restricted: true,
    }
    const only = recoverCopy({ id: 'codex-1', openai_degradation: degraded })
    expect(only.title).toBe('解除受限')
    expect(only.confirmText).toBe('解除受限')
    expect(only.done).toBe('已解除受限')
    expect(only.desc).toContain('重新接普通请求')
    expect(only.desc).toContain('再次受限')
    expect(only.desc).not.toContain('冷却')

    const badge = (vm: Vm) =>
      renderToStaticMarkup(
        <TooltipProvider>
          <OpenAiDegradationBadge vm={vm} compact />
        </TooltipProvider>
      )
    const vm: Vm = {
      id: 'codex-1',
      platform: 'openai',
      openai_degradation: degraded,
    }
    expect(badge(vm)).not.toContain('生图暂停')
    const paused = {
      ...vm,
      openai_degradation: { ...degraded, image_key_available: false },
    }
    expect(badge(paused)).toContain('生图暂停')
    expect(recoverCopy(paused).desc).toContain('已暂停文本和生图请求')

    const withCooldown = recoverCopy({
      id: 'codex-2',
      openai_degradation: degraded,
      cooldown_until: Date.now() + 60_000,
    })
    expect(withCooldown.title).toBe('解除受限')
    expect(withCooldown.desc).toContain('冷却 / 熔断也会一并清除')
    expect(withCooldown.done).toBe('已解除受限，并清除冷却 / 熔断')

    const withCircuit = recoverCopy({
      id: 'codex-3',
      openai_degradation: degraded,
      circuit: {
        state: 'open',
        failures: 3,
        threshold: 3,
        open_until: Date.now() + 60_000,
        open_ms: 60_000,
      },
    })
    expect(withCircuit.desc).toContain('冷却 / 熔断也会一并清除')

    const cooled = recoverCopy({
      id: 'codex-4',
      cooldown_until: Date.now() + 60_000,
      openai_degradation: { ...degraded, restricted: false },
    })
    expect(cooled).toEqual({
      title: '清除冷却 / 熔断',
      desc: '清除 codex-4 冷却或熔断限制并恢复调度。',
      confirmText: '确认清除',
      done: '已清除冷却 / 熔断并刷新状态',
    })

    expect(
      recoverCopy({
        id: 'gem-1',
        gemini: {} as NonNullable<Vm['gemini']>,
        openai_degradation: degraded,
      })
    ).toMatchObject({ title: '立即复测模型', confirmText: '立即复测' })
  })
})
