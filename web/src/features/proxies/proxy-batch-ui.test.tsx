import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ProxyBatchBar } from './proxy-batch-bar'
import { proxyBatchPermissions } from './proxy-batch-model'
import { createProxyHover } from './proxy-hover'
import { ProxyList } from './proxy-list'

vi.mock('./proxy-hover', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./proxy-hover')>()
  return {
    ...actual,
    useProxyHovered: () => false,
  }
})

const sampleProxies: VmProxySnap[] = [
  {
    id: 'px-local',
    kind: 'local',
    scheme: 'local',
    host: 'local',
    status: 'ok',
    enabled: true,
    bound_vm_ids: ['vm-1'],
  },
  {
    id: 'px-us-1',
    label: 'US-East-01',
    host: '198.51.100.10',
    port: 1080,
    status: 'ok',
    enabled: true,
    bound_vm_ids: [],
  },
  {
    id: 'px-jp-dead',
    label: 'JP-Dead-02',
    host: '198.51.100.20',
    port: 1080,
    status: 'dead',
    enabled: false,
    last_error: 'ETIMEDOUT',
    bound_vm_ids: [],
  },
]

function wrap(node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>
  )
}

const noopActions = {
  onCopy: () => undefined,
  onEdit: () => undefined,
  onDelete: () => undefined,
  onVmDragChange: () => undefined,
  onProbe: () => undefined,
  onGeo: () => undefined,
  onToggleEnabled: () => undefined,
  onBind: () => undefined,
  onUnbind: () => undefined,
}

const emptyPending = {
  probe: '',
  geo: '',
  copy: '',
  toggle: '',
  binding: false,
}

describe('Proxy batch UI components', () => {
  it('renders admin batch bar counts, quick-select buttons, and action buttons', () => {
    const html = wrap(
      <ProxyBatchBar
        visibleProxies={sampleProxies}
        selectedProxies={[sampleProxies[1], sampleProxies[2]]}
        hiddenSelectedCount={1}
        perms={proxyBatchPermissions('admin')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(html).toContain('已选 2 条')
    expect(html).toContain('含 1 条不在当前筛选')
    expect(html).toContain('全选当前 (3)')
    expect(html).toContain('勾选失败/失效 (1)')
    expect(html).toContain('勾选空闲 (2)')
    expect(html).toContain('测通 (2)')
    expect(html).toContain('测地理 (2)')
    expect(html).toContain('启用 (1)')
    expect(html).toContain('禁用 (1)')
    expect(html).toContain('删除 (2)')

    const nonAdminHtml = wrap(
      <ProxyBatchBar
        visibleProxies={sampleProxies}
        selectedProxies={[sampleProxies[1]]}
        hiddenSelectedCount={0}
        perms={proxyBatchPermissions('super')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(nonAdminHtml).not.toContain('删除 (')
    expect(nonAdminHtml).not.toContain('测通 (')
  })

  it('renders checkboxes in ProxyList only when selection mode is active', () => {
    const hover = createProxyHover()
    const baseProps = {
      all: sampleProxies,
      rows: sampleProxies,
      vms: [],
      vmById: new Map(),
      ownerOf: new Map(),
      poolLimit: 5,
      query: '',
      onQuery: () => undefined,
      filter: 'all' as const,
      onFilter: () => undefined,
      regionText: '',
      onClearRegion: () => undefined,
      sortKey: 'status' as const,
      sortDir: 'asc' as const,
      onSort: () => undefined,
      onSortKey: () => undefined,
      onSortDir: () => undefined,
      hover,
      dragVm: '',
      pending: emptyPending,
      actions: noopActions,
    }

    const defaultHtml = wrap(<ProxyList {...baseProps} />)
    expect(defaultHtml).not.toContain('role="checkbox"')
    expect(defaultHtml).not.toContain('data-selected="true"')

    const batchHtml = wrap(
      <ProxyList
        {...baseProps}
        selection={{
          selectedIds: new Set(['px-us-1']),
          onToggle: () => undefined,
          onToggleMany: () => undefined,
        }}
      />
    )
    expect(batchHtml).toContain('aria-label="全选当前列表代理"')
    expect(batchHtml).toContain('aria-label="选择 US-East-01"')
    expect(batchHtml).toContain('data-selected="true"')
  })
})
