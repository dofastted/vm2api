import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ProxyAnthropicProbe, VmProxySnap } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ProxyBatchBar } from './proxy-batch-bar'
import { ProxyBatchDialog } from './proxy-batch-dialog'
import { proxyBatchPermissions } from './proxy-batch-model'
import { createProxyHover } from './proxy-hover'
import { ProxyList } from './proxy-list'
import {
  ANTHROPIC_TEXT_CLS,
  PROXY_ROW_GRID,
  PROXY_ROW_GRID_SELECT,
} from './proxy-row'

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
  anthropic: '',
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
    expect(html).toContain('测 Anthropic (2)')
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
    expect(nonAdminHtml).not.toContain('测 Anthropic')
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

type ElProps = {
  children?: ReactNode
  disabled?: boolean
  title?: string
  onClick?: () => void
}

function collect(node: ReactNode, out: ReactElement<ElProps>[] = []) {
  if (!node || typeof node !== 'object') return out
  if (Array.isArray(node)) {
    for (const child of node) collect(child, out)
    return out
  }
  const el = node as ReactElement<ElProps>
  out.push(el)
  collect(el.props?.children, out)
  return out
}

function textOf(node: ReactNode): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (!node || typeof node !== 'object') return ''
  if (Array.isArray(node)) return node.map(textOf).join('')
  return textOf((node as ReactElement<ElProps>).props?.children)
}

const SOCKS_ONLY = sampleProxies[1]
const nodeLocalRow: VmProxySnap = {
  id: 'px-local-n1',
  kind: 'local',
  scheme: 'local',
  host: 'local',
  node_id: 'n1',
  status: 'ok',
  enabled: true,
  bound_vm_ids: [],
}

function barTree(selected: VmProxySnap[], role = 'admin') {
  const onTrigger = vi.fn()
  const tree = ProxyBatchBar({
    visibleProxies: sampleProxies,
    selectedProxies: selected,
    hiddenSelectedCount: 0,
    perms: proxyBatchPermissions(role),
    onSelectIds: () => undefined,
    onClear: () => undefined,
    onTrigger,
    onExit: () => undefined,
  })
  const button = collect(tree).find(
    (el) =>
      typeof el.props?.onClick === 'function' &&
      textOf(el.props.children).includes('测 Anthropic')
  )
  return { button, onTrigger }
}

describe('Anthropic batch bar button', () => {
  it('fires onTrigger("anthropic") when enabled', () => {
    const { button, onTrigger } = barTree([SOCKS_ONLY])
    expect(button?.props.disabled).toBe(false)
    button?.props.onClick?.()
    expect(onTrigger).toHaveBeenCalledTimes(1)
    expect(onTrigger).toHaveBeenCalledWith('anthropic')
  })

  it('is disabled with a reason when nothing is selected or only node-local rows are', () => {
    for (const selected of [[], [nodeLocalRow]]) {
      const { button } = barTree(selected)
      expect(button?.props.disabled).toBe(true)
    }
    expect(barTree([nodeLocalRow]).button?.props.title).toContain('节点本机')
  })

  it('stays enabled for a mix and counts only the checkable rows', () => {
    const { button } = barTree([SOCKS_ONLY, nodeLocalRow])
    expect(button?.props.disabled).toBe(false)
    expect(textOf(button?.props.children)).toContain('测 Anthropic (1)')
  })

  it('is absent for non-admin roles', () => {
    expect(barTree([SOCKS_ONLY], 'super').button).toBeUndefined()
    expect(barTree([SOCKS_ONLY], 'user').button).toBeUndefined()
  })
})

vi.mock('@/components/ui/dialog', () => {
  const pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>
  return {
    Dialog: pass,
    DialogContent: pass,
    DialogDescription: pass,
    DialogFooter: pass,
    DialogHeader: pass,
    DialogTitle: pass,
  }
})

describe('Anthropic batch dialog (confirm phase)', () => {
  it('names the action, explains it is TLS-only and informational, and lists the skip reason', () => {
    const html = wrap(
      <ProxyBatchDialog
        action='anthropic'
        selectedProxies={[SOCKS_ONLY, nodeLocalRow]}
        onOpenChange={() => undefined}
        onFinished={() => undefined}
      />
    )
    expect(html).toContain('批量检测 Anthropic 连通性')
    expect(html).toContain('本次将对 1 条代理执行')
    expect(html).toContain('已自动跳过 1 条')
    expect(html).toContain('节点本机')
    expect(html).toContain('TLS 握手')
    expect(html).toContain('不影响代理的健康状态')
    expect(html).toContain('开始检测')
    expect(html).not.toContain('DELETE')
  })

  it('disables the confirm button when every selected row is skipped', () => {
    const html = wrap(
      <ProxyBatchDialog
        action='anthropic'
        selectedProxies={[nodeLocalRow]}
        onOpenChange={() => undefined}
        onFinished={() => undefined}
      />
    )
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*><span class="contents">开始检测<\/span><\/button>/
    )
  })
})

describe('Anthropic badge in the proxy list', () => {
  const ok = (latency: number): ProxyAnthropicProbe => ({
    ok: true,
    latency_ms: latency,
    code: null,
    error: null,
    mode: 'proxy',
    checked_at: '2026-12-03T10:00:00.000Z',
  })
  const rows: VmProxySnap[] = [
    { ...SOCKS_ONLY, id: 'px-fast', label: 'FAST', anthropic: ok(120) },
    { ...SOCKS_ONLY, id: 'px-slow', label: 'SLOW', anthropic: ok(800) },
    {
      ...SOCKS_ONLY,
      id: 'px-fail',
      label: 'FAIL',
      anthropic: {
        ok: false,
        latency_ms: null,
        code: 'tls_cert_invalid',
        error: null,
        mode: 'proxy',
        checked_at: '2026-12-03T10:00:00.000Z',
      },
    },
    { ...SOCKS_ONLY, id: 'px-idle', label: 'IDLE', anthropic: null },
    { ...nodeLocalRow, anthropic: ok(50) },
  ]
  const props = {
    all: rows,
    rows,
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
    hover: createProxyHover(),
    dragVm: '',
    pending: emptyPending,
    actions: noopActions,
  }
  const count = (html: string, needle: string) => html.split(needle).length - 1

  it('renders one badge per row in the right state, with a slow marker only past the threshold', () => {
    const html = wrap(<ProxyList {...props} />)
    expect(count(html, 'data-anthropic-state="ok"')).toBe(2)
    expect(count(html, 'data-anthropic-state="failed"')).toBe(1)
    expect(count(html, 'data-anthropic-state="idle"')).toBe(1)
    expect(count(html, 'data-anthropic-state="unsupported"')).toBe(1)
    expect(count(html, 'data-slow="true"')).toBe(1)
    expect(html).toContain('120ms')
    expect(html).toContain('800ms')
    expect(html).toContain('证书')
    expect(html).not.toContain('>50ms<')
  })

  it('paints success with the brand token, never a literal colour', () => {
    const html = wrap(<ProxyList {...props} />)
    expect(html).toContain('bg-brand-anthropic')
    expect(html).toContain('text-brand-anthropic-fg')
    expect(html).not.toMatch(/#[0-9a-fA-F]{6}/)
  })

  it('marks only the pending row busy and keeps its previous text', () => {
    const html = wrap(
      <ProxyList
        {...props}
        pending={{ ...emptyPending, anthropic: 'px-fast' }}
      />
    )
    expect(count(html, 'data-pending="true"')).toBe(1)
    const badge = html.match(
      /<span[^>]*data-pending="true"[^>]*>.*?<\/span><\/span>/s
    )
    expect(badge?.[0]).toContain('120ms')
    expect(badge?.[0]).toContain('检测中')
  })

  it('spins the row menu trigger of the row being checked, and only that row', () => {
    const html = wrap(
      <ProxyList
        {...props}
        pending={{ ...emptyPending, anthropic: 'px-slow' }}
      />
    )
    // 触发按钮上 aria-busy 与 aria-label 的先后随渲染顺序变，所以按标签整体判。
    const busyMenus = html
      .split('<li id="proxy-row-')
      .slice(1)
      .filter((row) =>
        (row.match(/<button[^>]*>/g) ?? []).some(
          (tag) =>
            tag.includes('aria-label="更多操作"') &&
            tag.includes('aria-busy="true"')
        )
      )
      .map((row) => row.slice(0, row.indexOf('"')))
    expect(busyMenus).toEqual(['px-slow'])
  })

  it('adds a header cell and a grid track together, at both widths', () => {
    const html = wrap(<ProxyList {...props} />)
    // 图标自带 <title>Anthropic</title>，所以认表头的 <span>。
    expect(html).toMatch(/<span[^>]*>Anthropic<\/span>/)
    const templates = (cls: string) =>
      [...cls.matchAll(/grid-cols-\[(.*?)\]/g)].map((m) => {
        let depth = 0
        let n = 1
        for (const ch of m[1]) {
          if (ch === '(') depth += 1
          else if (ch === ')') depth -= 1
          else if (ch === '_' && depth === 0) n += 1
        }
        return { n, cols: m[1].split('_') }
      })
    for (const [cls, n] of [
      [PROXY_ROW_GRID, 8],
      [PROXY_ROW_GRID_SELECT, 9],
    ] as const) {
      const [narrow, wide] = templates(cls)
      expect(narrow.n).toBe(n)
      expect(wide.n).toBe(n)
      // 只有 Anthropic 列在两档之间变宽，其余列保持不动。
      const diff = narrow.cols.flatMap((c, i) =>
        c === wide.cols[i] ? [] : [[c, wide.cols[i]]]
      )
      expect(diff).toEqual([['36px', '80px']])
    }
  })

  it('keeps the Anthropic header cell in the grid flow while its text is screen-reader only', () => {
    const html = wrap(<ProxyList {...props} />)
    // `sr-only` is absolutely positioned: as a direct grid child it would drop out of
    // the grid and shift every later header one track left (席位 wrapping at ~1180px).
    const tag = (html.match(/<span[^>]*data-anthropic-head[^>]*>/) ?? [''])[0]
    expect(tag).not.toBe('')
    expect(tag).not.toContain('sr-only')
    // The demoted text sits inside that in-flow cell, not beside it.
    expect(html).toMatch(
      new RegExp(
        `data-anthropic-head[^>]*>(?:(?!</span></span>).)*<span class="${ANTHROPIC_TEXT_CLS.replace(/[/@:]/g, '\\$&')}">Anthropic</span></span>`
      )
    )
  })

  it('shows the badge text in card layout and below @5xl only for screen readers', () => {
    const html = wrap(<ProxyList {...props} />)
    expect(ANTHROPIC_TEXT_CLS).toBe('@3xl/plist:@max-5xl/plist:sr-only')
    // 表头与徽章读数共用同一个降级类，宽屏与卡片排布不受影响。
    expect(
      html.split(`class="${ANTHROPIC_TEXT_CLS}"`).length - 1
    ).toBeGreaterThanOrEqual(1 + rows.length)
  })
})
