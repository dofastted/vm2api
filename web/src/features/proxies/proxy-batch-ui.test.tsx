import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ProxyAnthropicProbe, VmProxySnap } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as popover from '@/components/ui/popover'
import { geminiSeats } from '@/features/import/gemini-operations'
import { CreateExitField } from '@/features/vm/create-exit-field'
import { PROXY_RANDOM } from './account-proxy'
import { ProxyBatchBar } from './proxy-batch-bar'
import { ProxyBatchDialog } from './proxy-batch-dialog'
import { proxyBatchPermissions } from './proxy-batch-model'
import { ProxyEditDialog } from './proxy-edit-dialog'
import { proxyMatchesAccount } from './proxy-gemini-seats'
import {
  bindVmDragCleanup,
  createProxyHover,
  findLocateTargetIndex,
  PROXY_DESKTOP_ROW_HEIGHT,
  scheduleLocateRequest,
} from './proxy-hover'
import { ProxyList } from './proxy-list'
import {
  ANTHROPIC_TEXT_CLS,
  PROXY_ROW_GRID,
  PROXY_ROW_GRID_SELECT,
  ProxyDetail,
} from './proxy-row'
import { VmChip } from './vm-chip'

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    to,
    className,
  }: {
    children?: ReactNode
    to?: string
    className?: string
  }) => (
    <a href={String(to || '#')} className={className}>
      {children}
    </a>
  ),
}))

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

it('shows the chosen exit, region, health and remaining shared seats in a single trigger', () => {
  const selected = {
    ...sampleProxies[1],
    geo: { country_code: 'US', city: '波士顿' },
    bound_vm_ids: ['one', 'two'],
  }
  const html = wrap(
    <CreateExitField
      remote={false}
      exit={{
        visible: true,
        value: 'px-us-1',
        proxyId: 'px-us-1',
        options: [
          selected,
          ...Array.from({ length: 12 }, (_, i) => ({ id: `other-${i}` })),
        ],
        setValue: vi.fn(),
        poolLimit: 5,
        labelOpts: {},
      }}
    />
  )
  expect(html).toContain('aria-expanded="false"')
  expect(html).not.toContain('<input')
  expect(html).not.toContain('other-')
  for (const text of ['US-East-01', '波士顿', '连通', '还能绑 3 个'])
    expect(html).toContain(text)
})

it.each([
  ['pending', '正在加载代理…', []],
  ['error', '代理加载失败', []],
  ['error', '代理加载失败', [sampleProxies[1]]],
  ['success', '无可用外部代理，不会直连', []],
] as const)(
  'disables random selection with the pool state in the menu (%s, %s)',
  (status, reason, rows) => {
    const portal = vi
      .spyOn(popover, 'PopoverContent')
      .mockImplementation(({ children }) => <>{children}</>)
    try {
      const html = wrap(
        <CreateExitField
          remote={false}
          exit={{
            visible: true,
            status,
            value: PROXY_RANDOM,
            proxyId: null,
            options: [...rows],
            setValue: vi.fn(),
            poolLimit: 5,
            labelOpts: {},
          }}
        />
      )
      const action = html.split('aria-label="出口方式"')[1].split('</div>')[0]
      expect(action).toContain('随机代理')
      expect(action).toContain('aria-disabled="true"')
      expect(action).toContain(reason)
      if (status !== 'success') expect(html).not.toContain('无可用外部代理')
    } finally {
      portal.mockRestore()
    }
  }
)

describe('Proxy batch UI components', () => {
  it.each([false, true])(
    'shows a searchable disabled reference in expanded details (active sibling: %s)',
    (active) => {
      const proxy = sampleProxies[1]
      const gemini = geminiSeats(2, [
        {
          id: 'env-a',
          name: 'Old account',
          proxy_id: proxy.id,
          auth_state: 'disabled',
        },
        ...(active
          ? [{ id: 'env-b', name: 'Active account', proxy_id: proxy.id }]
          : []),
      ])!
      expect(proxyMatchesAccount(proxy, 'old account', () => '', gemini)).toBe(
        true
      )
      expect(gemini.use.get(proxy.id!) ?? []).toEqual(active ? ['env-b'] : [])
      const html = wrap(
        <ProxyDetail
          id='detail'
          proxy={proxy}
          gemini={gemini}
          vms={[]}
          vmById={new Map()}
          ownerOf={new Map()}
          ids={[]}
          free={2}
          bindable
          dead={false}
          local={false}
          error=''
          pending={emptyPending}
          actions={noopActions}
        />
      )
      expect(html).toContain('Old account')
      expect(html).toContain('已停用，不占名额')
      expect(html.includes('Active account')).toBe(active)
    }
  )

  it('shows only exportable count and disables copy while pending or local-only', () => {
    const render = (selected: VmProxySnap[], copying = false) =>
      wrap(
        <ProxyBatchBar
          visibleProxies={sampleProxies}
          selectedProxies={selected}
          hiddenSelectedCount={0}
          perms={proxyBatchPermissions('admin')}
          onSelectIds={() => undefined}
          onClear={() => undefined}
          onTrigger={() => undefined}
          onExit={() => undefined}
          onCopy={() => undefined}
          copying={copying}
        />
      )
    const copyButton = (html: string, label = '复制地址') =>
      html
        .match(/<button\b[^>]*>[\s\S]*?<\/button>/g)
        ?.find((button) => button.includes(label))
    expect(copyButton(render(sampleProxies))).toContain('复制地址 (2)')
    expect(copyButton(render(sampleProxies))).not.toContain('disabled=""')
    expect(copyButton(render([sampleProxies[0]]))).toContain('disabled=""')
    expect(copyButton(render(sampleProxies, true), '复制中…')).toContain(
      'disabled=""'
    )
  })

  it('explains why idle selection skips rows with unknown Gemini usage', () => {
    const bar = (gemini?: ReturnType<typeof geminiSeats>) =>
      wrap(
        <ProxyBatchBar
          gemini={gemini}
          visibleProxies={sampleProxies}
          selectedProxies={[]}
          hiddenSelectedCount={0}
          perms={proxyBatchPermissions('admin')}
          onSelectIds={vi.fn()}
          onClear={vi.fn()}
          onTrigger={vi.fn()}
          onExit={vi.fn()}
        />
      )
    expect(bar(null)).toContain('Gemini 绑定情况未知')
    expect(bar(null)).toContain('勾选空闲 (0)')
    expect(bar()).toContain('勾选空闲 (2)')
    expect(bar(geminiSeats(1, []))).not.toContain('Gemini 绑定情况未知')
    expect(
      bar(
        geminiSeats(1, [
          { id: 'env-b', proxy_id: 'px-us-1', auth_state: 'disabled' },
        ])
      )
    ).toContain('勾选空闲 (1)')
  })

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
    expect(html).toContain('删除代理 (2)')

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
    expect(nonAdminHtml).not.toContain('删除代理 (')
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

const v6Row: VmProxySnap = {
  ...SOCKS_ONLY,
  id: 'px-v6',
  label: 'V6',
  blocked_reason: 'ipv6_disabled',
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

  it('is disabled with a reason when nothing is selected or only policy-blocked rows are', () => {
    for (const selected of [[], [v6Row]]) {
      const { button } = barTree(selected)
      expect(button?.props.disabled).toBe(true)
    }
    expect(barTree([v6Row]).button?.props.title).toContain('策略限制')
    expect(barTree([v6Row]).button?.props.title).not.toContain('节点')
    expect(barTree([]).button?.props.title).toContain('请先选择')
  })

  it('is enabled for a node-local row alone, and counts it with the other checkable rows', () => {
    const alone = barTree([nodeLocalRow]).button
    expect(alone?.props.disabled).toBe(false)
    expect(textOf(alone?.props.children)).toContain('测 Anthropic (1)')

    const { button } = barTree([SOCKS_ONLY, nodeLocalRow, v6Row])
    expect(button?.props.disabled).toBe(false)
    expect(textOf(button?.props.children)).toContain('测 Anthropic (2)')
    expect(button?.props.title).not.toContain('节点本机')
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

describe('proxy impact', () => {
  it.each(['disable', 'delete'] as const)(
    'includes Gemini before %s',
    (action) => {
      const seats = geminiSeats(2, [
        { id: 'shared-id', name: 'Gemini Alpha', proxy_id: 'mixed' },
        { id: 'env-only', name: 'Gemini Beta', proxy_id: 'only' },
        { id: 'other', name: 'Out of scope', proxy_id: 'outside' },
      ])
      const html = wrap(
        <ProxyBatchDialog
          action={action}
          gemini={seats}
          selectedProxies={[
            {
              id: 'mixed',
              enabled: true,
              bound_vm_ids: ['shared-id', 'vm-b'],
              bound_codex_vm_ids: ['vm-b'],
            },
            { id: 'only', enabled: true },
          ]}
          onOpenChange={() => undefined}
          onFinished={() => undefined}
        />
      )
      expect(html).toContain('影响 4 个账号')
      for (const name of [
        'Claude · shared-id',
        'Codex · vm-b',
        'Gemini · Gemini Alpha',
        'Gemini · Gemini Beta',
      ])
        expect(html).toContain(name)
      expect(html).not.toContain('Out of scope')
    }
  )
})

describe('Anthropic batch dialog (confirm phase)', () => {
  it('names the action, explains it is TLS-only and informational, and lists the skip reason', () => {
    const html = wrap(
      <ProxyBatchDialog
        action='anthropic'
        selectedProxies={[SOCKS_ONLY, nodeLocalRow, v6Row]}
        onOpenChange={() => undefined}
        onFinished={() => undefined}
      />
    )
    expect(html).toContain('批量检测 Anthropic 连通性')
    expect(html).toContain('本次将对 2 条代理执行')
    expect(html).toContain('已自动跳过 1 条')
    expect(html).toContain('IPv6 出口已关闭')
    expect(html).not.toContain('暂不支持检测')
    expect(html).toContain('TLS 握手')
    expect(html).toContain('不影响代理的健康状态')
    expect(html).toContain('开始检测')
    expect(html).not.toContain('DELETE')
  })

  it('disables the confirm button when every selected row is skipped', () => {
    const html = wrap(
      <ProxyBatchDialog
        action='anthropic'
        selectedProxies={[v6Row]}
        onOpenChange={() => undefined}
        onFinished={() => undefined}
      />
    )
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*><span class="contents">开始检测<\/span><\/button>/
    )
  })
})

describe('Anthropic action in the expanded row detail', () => {
  const detail = (proxy: VmProxySnap, pendingId = '') =>
    wrap(
      <ProxyDetail
        id='proxy-detail-x'
        proxy={proxy}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        ids={[]}
        free={5}
        bindable
        dead={false}
        local={proxy.kind === 'local'}
        error=''
        pending={{ ...emptyPending, anthropic: pendingId }}
        actions={{ ...noopActions, onAnthropicProbe: () => undefined }}
      />
    )
  const buttonTag = (html: string) =>
    html
      .split('<button')
      .slice(1)
      .map((chunk) => chunk.slice(0, chunk.indexOf('</button>')))
      .find((chunk) => chunk.includes('测 Anthropic'))
      ?.split('>')[0] ?? ''

  it('enables the button for an ordinary proxy and for a node-local row', () => {
    for (const proxy of [SOCKS_ONLY, nodeLocalRow]) {
      const tag = buttonTag(detail(proxy))
      expect(tag).not.toBe('')
      expect(tag).not.toMatch(/ disabled=/)
    }
  })

  it('disables it only for a policy-blocked row', () => {
    expect(buttonTag(detail(v6Row))).toMatch(/ disabled=/)
  })

  it('spins the button while that row is being checked', () => {
    expect(buttonTag(detail(SOCKS_ONLY, SOCKS_ONLY.id))).toContain(
      'aria-busy="true"'
    )
    expect(buttonTag(detail(SOCKS_ONLY, 'px-other'))).not.toMatch(/aria-busy/)
  })

  it('states the result without any "not supported" wording for a node-local row', () => {
    const html = detail({
      ...nodeLocalRow,
      anthropic: {
        ok: false,
        latency_ms: null,
        code: 'node_egress_unavailable',
        error: null,
        mode: 'proxy',
        checked_at: '2026-12-03T10:00:00.000Z',
      },
    })
    expect(html).toContain('节点出口转发')
    expect(html).not.toContain('暂不支持')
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
    { ...SOCKS_ONLY, id: 'px-slow', label: 'SLOW', anthropic: ok(1500) },
    { ...SOCKS_ONLY, id: 'px-edge', label: 'EDGE', anthropic: ok(1000) },
    { ...SOCKS_ONLY, id: 'px-mid', label: 'MID', anthropic: ok(490) },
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
    { ...v6Row, anthropic: ok(60) },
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

  it('renders one badge per row in the right state, with a slow marker only past 1000ms', () => {
    const html = wrap(<ProxyList {...props} />)
    expect(count(html, 'data-anthropic-state="ok"')).toBe(5)
    expect(count(html, 'data-anthropic-state="failed"')).toBe(1)
    expect(count(html, 'data-anthropic-state="idle"')).toBe(1)
    expect(count(html, 'data-anthropic-state="unsupported"')).toBe(1)
    expect(count(html, 'data-slow="true"')).toBe(1)
    expect(html).toContain('120ms')
    expect(html).toContain('1500ms')
    expect(html).toContain('1000ms')
    expect(html).toContain('490ms')
    expect(html).toContain('证书')
    expect(html).toContain('>50ms<')
    expect(html).not.toContain('>60ms<')
    expect(count(html, '暂不支持检测：')).toBe(1)
    expect(count(html, '连通性：暂不支持，')).toBe(1)
    expect(html).toContain('暂不支持检测：IPv6 出口已关闭')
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
    const busyMenus = html
      .split('<li id="proxy-row-')
      .slice(1)
      .filter((row) =>
        (row.match(/<button[^>]*>/g) ?? []).some(
          (tag) =>
            tag.includes('aria-label="更多操作 SLOW"') &&
            tag.includes('aria-busy="true"')
        )
      )
      .map((row) => row.slice(0, row.indexOf('"')))
    expect(busyMenus).toEqual(['px-slow'])
  })

  it('adds a header cell and a grid track together, at both widths', () => {
    const html = wrap(<ProxyList {...props} />)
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
      const diff = narrow.cols.flatMap((c, i) =>
        c === wide.cols[i] ? [] : [[c, wide.cols[i]]]
      )
      expect(diff).toEqual([['36px', '80px']])
      expect(narrow.cols.some((c) => c === 'auto')).toBe(false)
      expect(wide.cols.some((c) => c === 'auto')).toBe(false)
    }
  })

  it('keeps the Anthropic header cell in the grid flow while its text is screen-reader only', () => {
    const html = wrap(<ProxyList {...props} />)
    const tag = (html.match(/<span[^>]*data-anthropic-head[^>]*>/) ?? [''])[0]
    expect(tag).not.toBe('')
    expect(tag).not.toContain('sr-only')
    expect(html).toMatch(
      new RegExp(
        `data-anthropic-head[^>]*>(?:(?!</span></span>).)*<span class="${ANTHROPIC_TEXT_CLS.replace(/[/@:]/g, '\\$&')}">Anthropic</span></span>`
      )
    )
  })

  it('shows the badge text in card layout and below @5xl only for screen readers', () => {
    const html = wrap(<ProxyList {...props} />)
    expect(ANTHROPIC_TEXT_CLS).toBe('@3xl/plist:@max-5xl/plist:sr-only')
    expect(
      html.split(`class="${ANTHROPIC_TEXT_CLS}"`).length - 1
    ).toBeGreaterThanOrEqual(1 + rows.length)
  })

  it('exposes ARIA table roles and proxy-named row action labels', () => {
    const html = wrap(
      <ProxyList
        {...props}
        actions={{ ...noopActions, onProbe: () => undefined }}
      />
    )
    expect(html).toContain('role="table"')
    expect(html).toContain('role="rowgroup"')
    expect(html).toContain('role="columnheader"')
    expect(html).toContain('role="cell"')
    expect(html).toContain('aria-label="测通 FAST"')
    expect(html).toContain('aria-label="更多操作 FAST"')
  })
})

describe('Round-2 proxy UX and a11y fixes', () => {
  it('renders VmChip unbind button with destructive-outline, spacing, Unlink icon, and non-clipping chip cell', () => {
    const chipHtml = wrap(
      <VmChip
        vmId='vm-1'
        tone='none'
        onUnbind={() => undefined}
        onDragChange={() => undefined}
      />
    )
    expect(chipHtml).toContain('aria-label="解绑 vm-1"')
    expect(chipHtml).toContain('border-destructive/45')
    expect(chipHtml).toContain('pointer-coarse:ms-3')
    expect(chipHtml).toContain('m18.84 12.25')

    const listHtml = wrap(
      <ProxyList
        all={[{ ...SOCKS_ONLY, bound_vm_ids: ['vm-1'] }]}
        rows={[{ ...SOCKS_ONLY, bound_vm_ids: ['vm-1'] }]}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={() => undefined}
        filter='all'
        onFilter={() => undefined}
        regionText=''
        onClearRegion={() => undefined}
        sortKey='status'
        sortDir='asc'
        onSort={() => undefined}
        onSortKey={() => undefined}
        onSortDir={() => undefined}
        hover={createProxyHover()}
        dragVm=''
        pending={emptyPending}
        actions={noopActions}
        selection={{
          selectedIds: new Set(),
          onToggle: () => undefined,
        }}
      />
    )
    const rowTags = [...listHtml.matchAll(/<div role="row"[^>]*>/g)].map(
      (m) => m[0]
    )
    expect(rowTags.length).toBeGreaterThanOrEqual(2)
    for (const tag of rowTags) expect(tag).not.toContain('cursor-pointer')
    expect(rowTags[1]).toContain('pointer-coarse:min-h-12')
    expect(listHtml).not.toContain('aria-controls="proxy-detail-')
    const cells = [...listHtml.matchAll(/<div role="cell"[^>]*>/g)].map(
      (m) => m[0]
    )
    const chipCell = cells[cells.length - 2] ?? ''
    expect(chipCell).not.toContain('overflow-hidden')
    expect(chipCell).toContain('flex-wrap')
    expect(chipCell).toContain('pointer-coarse:gap-5')

    const multiVms = [1, 2, 3, 4].map((n) => ({
      id: `vm-${n}`,
      name: `long-slot-name-${n}`,
    })) as never[]
    const multiListHtml = wrap(
      <ProxyList
        all={[{ ...SOCKS_ONLY, bound_vm_ids: ['vm-1', 'vm-2', 'vm-3'] }]}
        rows={[{ ...SOCKS_ONLY, bound_vm_ids: ['vm-1', 'vm-2', 'vm-3'] }]}
        vms={multiVms}
        vmById={new Map(multiVms.map((v: { id: string }) => [v.id, v]))}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={() => undefined}
        filter='all'
        onFilter={() => undefined}
        regionText=''
        onClearRegion={() => undefined}
        sortKey='status'
        sortDir='asc'
        onSort={() => undefined}
        onSortKey={() => undefined}
        onSortDir={() => undefined}
        hover={createProxyHover()}
        dragVm=''
        pending={emptyPending}
        actions={noopActions}
        selection={{
          selectedIds: new Set(),
          onToggle: () => undefined,
        }}
      />
    )
    expect(multiListHtml).toContain('aria-label="解绑 long-slot-name-1"')
    expect(multiListHtml).toContain('aria-label="解绑 long-slot-name-2"')
    expect(multiListHtml).toContain('aria-label="还有 1 台，展开查看"')
    expect(multiListHtml).toContain('aria-label="绑定槽位，空 2"')
    expect(multiListHtml).toContain('pointer-coarse:min-w-11')
  })

  it('makes policy-blocked probes keyboard-focusable, caps ProxyDetail primary buttons, and uses destructive disable styling', () => {
    const blockedDetail = wrap(
      <ProxyDetail
        id='proxy-detail-blocked'
        proxy={v6Row}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        ids={[]}
        free={5}
        bindable
        dead={false}
        local={false}
        error=''
        pending={emptyPending}
        actions={{ ...noopActions, onAnthropicProbe: () => undefined }}
      />
    )
    expect(blockedDetail).toMatch(
      /<span[^>]*tabindex="0"[^>]*>[\s\S]*?<button[^>]*disabled=""[^>]*>[\s\S]*?测 Anthropic/
    )
    const blockedList = wrap(
      <ProxyList
        all={[v6Row]}
        rows={[v6Row]}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={() => undefined}
        filter='all'
        onFilter={() => undefined}
        regionText=''
        onClearRegion={() => undefined}
        sortKey='status'
        sortDir='asc'
        onSort={() => undefined}
        onSortKey={() => undefined}
        onSortDir={() => undefined}
        hover={createProxyHover()}
        dragVm=''
        pending={emptyPending}
        actions={{ ...noopActions, onProbe: () => undefined }}
      />
    )
    expect(blockedList).toMatch(
      /<span[^>]*tabindex="0"[^>]*>[\s\S]*?<button[^>]*disabled=""[^>]*aria-label="测通 V6"/
    )

    const socksDetail = wrap(
      <ProxyDetail
        id='proxy-detail-ok'
        proxy={SOCKS_ONLY}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        ids={[]}
        free={5}
        bindable
        dead={false}
        local={false}
        error=''
        pending={emptyPending}
        actions={{ ...noopActions, onAnthropicProbe: () => undefined }}
      />
    )
    expect(socksDetail).toContain('测 Anthropic')
    expect(socksDetail).toContain('更多')
    expect(socksDetail).not.toContain('删除代理')
    expect(socksDetail).not.toContain('编辑信息')

    const barHtml = wrap(
      <ProxyBatchBar
        visibleProxies={sampleProxies}
        selectedProxies={[sampleProxies[1]]}
        hiddenSelectedCount={0}
        perms={proxyBatchPermissions('admin')}
        onSelectIds={() => undefined}
        onClear={() => undefined}
        onTrigger={() => undefined}
        onExit={() => undefined}
      />
    )
    expect(barHtml).toContain('清空已选')
    const disableBtn = barHtml
      .match(/<button\b[^>]*>[\s\S]*?<\/button>/g)
      ?.find((b) => b.includes('禁用 ('))
    expect(disableBtn).toContain('border-destructive/45')

    const editHtml = wrap(
      <ProxyEditDialog
        proxy={sampleProxies[1]}
        onOpenChange={() => undefined}
      />
    )
    expect(editHtml).toContain('编辑代理')
    expect(editHtml).toContain('保存修改')
  })

  it('virtualizes large proxy lists instead of mounting all 1000 rows into DOM', () => {
    const many: VmProxySnap[] = Array.from({ length: 1000 }, (_, i) => ({
      id: `px-scale-${String(i).padStart(4, '0')}`,
      label: `US-${i}`,
      host: `198.51.${Math.floor(i / 250)}.${(i % 250) + 1}`,
      port: 1080,
      status: 'ok',
      enabled: true,
      bound_vm_ids: [],
    }))
    const html = wrap(
      <ProxyList
        all={many}
        rows={many}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={() => undefined}
        filter='all'
        onFilter={() => undefined}
        regionText=''
        onClearRegion={() => undefined}
        sortKey='status'
        sortDir='asc'
        onSort={() => undefined}
        onSortKey={() => undefined}
        onSortDir={() => undefined}
        hover={createProxyHover()}
        dragVm=''
        pending={emptyPending}
        actions={noopActions}
      />
    )
    const mountedRows = html.match(/id="proxy-row-px-scale-/g)?.length ?? 0
    expect(mountedRows).toBeGreaterThan(0)
    expect(mountedRows).toBeLessThan(80)
    expect(html).toContain('1000 条')
    expect(html).toContain(
      'role="table" aria-label="代理列表" aria-rowcount="1001"'
    )
    expect(html).toContain('role="row" aria-rowindex="1"')
    expect(html).toContain('role="row" aria-rowindex="2"')
    expect(html).toContain('role="row" aria-rowindex="3"')

    const small = many.slice(0, 12)
    const smallHtml = wrap(
      <ProxyList
        all={small}
        rows={small}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={() => undefined}
        filter='all'
        onFilter={() => undefined}
        regionText=''
        onClearRegion={() => undefined}
        sortKey='status'
        sortDir='asc'
        onSort={() => undefined}
        onSortKey={() => undefined}
        onSortDir={() => undefined}
        hover={createProxyHover()}
        dragVm=''
        pending={emptyPending}
        actions={noopActions}
      />
    )
    expect(smallHtml.match(/id="proxy-row-px-scale-/g)?.length).toBe(12)
    expect(smallHtml).toContain('aria-rowcount="13"')
    expect(smallHtml).toContain('aria-rowindex="13"')
  })

  it('waits for deferred rows, survives canceled rAF, and deduplicates only after scrolling runs', () => {
    const handledSeq = { current: 0 }
    const req = { id: 'px-target', seq: 1 }
    const filtered: VmProxySnap[] = [{ id: 'px-other' } as VmProxySnap]
    const full: VmProxySnap[] = [
      { id: 'px-other' } as VmProxySnap,
      { id: 'px-target' } as VmProxySnap,
    ]
    const frames = new Map<number, () => void>()
    let nextFrameId = 1
    const scheduleFrame = (cb: () => void) => {
      const id = nextFrameId++
      frames.set(id, cb)
      return id
    }
    const cancelFrame = (id: number) => {
      frames.delete(id)
    }
    const onLocate = vi.fn()

    expect(findLocateTargetIndex(req, filtered, handledSeq.current)).toBe(-1)
    expect(
      scheduleLocateRequest(
        req,
        filtered,
        handledSeq,
        onLocate,
        scheduleFrame,
        cancelFrame
      )
    ).toBeUndefined()
    expect(handledSeq.current).toBe(0)

    const cancelFirst = scheduleLocateRequest(
      req,
      full,
      handledSeq,
      onLocate,
      scheduleFrame,
      cancelFrame
    )
    expect(cancelFirst).toBeTypeOf('function')
    expect(handledSeq.current).toBe(0)
    cancelFirst?.()
    expect(frames.size).toBe(0)
    expect(onLocate).not.toHaveBeenCalled()

    const cancelSecond = scheduleLocateRequest(
      req,
      full,
      handledSeq,
      onLocate,
      scheduleFrame,
      cancelFrame
    )
    expect(cancelSecond).toBeTypeOf('function')
    expect(handledSeq.current).toBe(0)
    for (const cb of Array.from(frames.values())) cb()
    expect(onLocate).toHaveBeenCalledTimes(1)
    expect(onLocate).toHaveBeenCalledWith(1, 'px-target')
    expect(handledSeq.current).toBe(1)

    expect(
      scheduleLocateRequest(
        req,
        full,
        handledSeq,
        onLocate,
        scheduleFrame,
        cancelFrame
      )
    ).toBeUndefined()
    expect(onLocate).toHaveBeenCalledTimes(1)
    expect(PROXY_DESKTOP_ROW_HEIGHT).toBeGreaterThanOrEqual(52)
  })

  it('clears dragged VM on dragend, drop, Escape, and button-released pointermove', () => {
    const listeners = new Map<string, Set<(e: Event) => void>>()
    const target = {
      addEventListener: (type: string, fn: (e: Event) => void) => {
        const set = listeners.get(type) ?? new Set()
        set.add(fn)
        listeners.set(type, set)
      },
      removeEventListener: (type: string, fn: (e: Event) => void) => {
        listeners.get(type)?.delete(fn)
      },
    }
    const emit = (type: string, init: Record<string, unknown> = {}) => {
      for (const fn of listeners.get(type) ?? []) fn(init as unknown as Event)
    }
    const onClear = vi.fn()
    const detach = bindVmDragCleanup(target, onClear)

    emit('pointermove', { buttons: 1 })
    emit('keydown', { key: 'a' })
    expect(onClear).not.toHaveBeenCalled()

    emit('pointermove', { buttons: 0 })
    emit('keydown', { key: 'Escape' })
    emit('dragend')
    emit('drop')
    expect(onClear).toHaveBeenCalledTimes(4)

    detach()
    emit('dragend')
    expect(onClear).toHaveBeenCalledTimes(4)
  })
})
