import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { clearVmRestriction, restrictionTitle } from './clear-restriction'
import { VmBatchBar } from './vm-batch-bar'
import { batchActionPermissions } from './vm-batch-selection'
import { VmTable } from './vm-list-table'
import { VmRack } from './vm-rack'

vi.mock('./vm-actions-context', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-actions-context')>()),
  useVmActions: () => ({ readOnly: false }),
  useOptionalVmActions: () => ({ readOnly: false }),
}))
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

  it('renders checkboxes in VmTable and VmRack only when selection mode is active', () => {
    const defaultTable = wrap(<VmTable vms={sampleVms} />)
    expect(defaultTable).not.toContain('role="checkbox"')

    const selection = {
      selectedIds: new Set(['vm-01']),
      onToggle: () => undefined,
      onToggleMany: () => undefined,
    }
    const batchTable = wrap(<VmTable vms={sampleVms} selection={selection} />)
    expect(batchTable).toContain('aria-label="全选当前列表槽位"')
    expect(batchTable).toContain('aria-label="选择 Alpha"')
    expect(batchTable).toContain('aria-selected="true"')

    const defaultRackL = wrap(<VmRack vms={sampleVms} filter='all' size='l' />)
    expect(defaultRackL).not.toContain('role="checkbox"')

    for (const size of ['l', 's'] as const) {
      const batchRack = wrap(
        <VmRack
          vms={sampleVms}
          filter='all'
          size={size}
          selection={selection}
        />
      )
      expect(batchRack).toContain('role="checkbox"')
      expect(batchRack).toContain('aria-label="选择 Alpha"')
      expect(batchRack).toContain('取消本区')
    }
  })

  it('treats account_missing and account_disabled unschedulable reasons as credential reauth', () => {
    for (const reason of ['account_missing', 'account_disabled']) {
      const html = wrap(
        <VmRack
          vms={[
            {
              id: `vm-${reason}`,
              name: reason,
              has_token: true,
              schedulable: false,
              schedule_state: 'unschedulable',
              unschedulable_reason: reason,
            },
          ]}
          filter='all'
          size='l'
        />
      )
      expect(html).toContain('重新授权')
      expect(html).not.toContain('恢复服务')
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
})
