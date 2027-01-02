import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
} from '@tanstack/react-query'
import type {
  PluginDetail,
  PluginSlotState,
  ThinkingSignaturePlugin,
} from '@/types/panel-plugins'
import type { ProxyPoolPayload } from '@/types/panel-proxy'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeAll, describe, expect, it, vi } from 'vitest'
import { ApiError, api } from '@/lib/api'
import { TooltipProvider } from '@/components/ui/tooltip'
import {
  matchingProxies,
  orderedProxies,
} from '@/features/proxies/proxy-choices'
import {
  changeDegradedPool,
  degradedPoolChange,
  degradedPoolChoices,
  importProbeTargets,
  importOutcome,
  importToDegradedPool,
  leavesNoneToAssign,
  setAllChecked,
} from './degraded-pool'
import { DegradedProxyPool } from './degraded-proxy-pool'
import { PluginsPage, readInitialPluginId } from './index'
import { probeText } from './probe-text'
import SlotDetail from './slot-detail'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

vi.mock('@/lib/api', async (load) => ({
  ...(await load<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))

// Server rendering runs no mutation: keep the options and call them directly.
const captured = vi.hoisted(() => ({
  mutations: [] as unknown[],
  toast: { success: vi.fn(), warning: vi.fn(), error: vi.fn(), info: vi.fn() },
}))
vi.mock('@tanstack/react-query', async (load) => {
  const actual = await load<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useMutation: (options: Parameters<typeof actual.useMutation>[0]) => {
      captured.mutations.push(options)
      return actual.useMutation(options)
    },
  }
})
vi.mock('sonner', async (load) => ({
  ...(await load<typeof import('sonner')>()),
  toast: captured.toast,
}))

// Server rendering has no click events. Mount the tab under assertion.
const mounted = vi.hoisted(() => ({ tabs: ['config'] }))
vi.mock('@/components/ui/tabs', async (load) => {
  const tabs = await load<typeof import('@/components/ui/tabs')>()
  return {
    ...tabs,
    TabsContent: (props: React.ComponentProps<typeof tabs.TabsContent>) => (
      <tabs.TabsContent
        {...props}
        forceMount={mounted.tabs.includes(props.value) || undefined}
      />
    ),
  }
})

function slot(over: Partial<PluginSlotState>): PluginSlotState {
  return {
    vm_id: 'vm',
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
    degraded_threshold: 3,
    ...over,
    vm_name: over.vm_id ?? 'vm',
  }
}

const cfg = {
  interval_sec: 900,
  model: 'gpt-6.3-astra',
  degraded_threshold: 3,
  max_busy_retries: 2,
  auto_switch_proxy: false,
  passive_detect_enabled: true,
  restrict_on_degraded: true,
  timeout_ms: 30_000,
  concurrency: 4,
}

const slots = [
  slot({
    vm_id: 'vm-ok',
    status: 'normal',
    consecutive_degraded: 2,
    last_probe_result: 'degraded',
    scheduled_eligible: false,
  }),
  slot({
    vm_id: 'vm-deg',
    status: 'degraded',
    consecutive_degraded: 3,
    scheduled_eligible: true,
    next_scheduled_probe_at: '2099-01-01T00:00:00.000Z',
  }),
  // Restricted + degraded 3/3 with image key explicitly usable.
  slot({
    vm_id: 'vm-res-deg',
    status: 'degraded',
    consecutive_degraded: 3,
    restricted: true,
    image_key_available: true,
    scheduled_eligible: true,
  }),
  // Restricted + probed normal + count cleared (proxy swapped), image key field missing.
  slot({
    vm_id: 'vm-res-zero',
    status: 'normal',
    consecutive_degraded: 0,
    restricted: true,
    scheduled_eligible: true,
  }),
  slot({ vm_id: 'vm-new', scheduled_eligible: true }),
]

const detail: PluginDetail = {
  id: 'openai-degraded',
  name: 'OpenAI 降级检测',
  description: 'desc',
  version: '1.0.0',
  category: 'monitor',
  builtin: true,
  enabled: true,
  running: false,
  config: cfg,
  default_config: cfg,
  last_run_at: null,
  last_run_summary: null,
  updated_at: null,
  next_scheduled_run_at: '2099-01-01T00:00:00.000Z',
  scheduled_target_count: 4,
  // Backend counts by probe status only: restricted slots are also in normal/degraded.
  stats: {
    total_slots: 5,
    running_slots: 5,
    normal: 2,
    degraded: 2,
    unknown: 1,
    with_error: 0,
    restricted: 2,
  },
  slots,
  runs: [],
}

function renderPage(plugin: PluginDetail = detail, pool?: ProxyPoolPayload) {
  const qc = new QueryClient()
  if (pool) qc.setQueryData(['panel', 'proxies'], pool)
  qc.setQueryData(['panel', 'plugins'], { plugins: [plugin] })
  qc.setQueryData(['panel', 'plugins', 'openai-degraded', 50], plugin)
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <TooltipProvider>
        <PluginsPage />
      </TooltipProvider>
    </QueryClientProvider>
  )
}

/** The slot list alone, without the panel above it. */
function listOf(html: string): string {
  const at = html.indexOf('data-slot="slot-list"')
  expect(at).toBeGreaterThan(0)
  return html.slice(at, html.indexOf('</ul>', at))
}

function detailOf(s: PluginSlotState): string {
  return renderToStaticMarkup(
    <SlotDetail
      slot={s}
      probe={probeText(s)}
      labels={{ state: null, weight: 'auto', proxy: 'px' }}
      clock={(value) => value}
      max={3}
      config={cfg}
      enabled
      now={0}
    />
  )
}

/** One row of the slot list, up to the next one. */
function rowOf(html: string, vmId: string): string {
  const hit = listOf(html)
    .split('<li data-slot-row=')
    .find((p) => p.includes(`data-vm="${vmId}"`))
  expect(hit, vmId).toBeDefined()
  return hit!
}

/** What a reader sees of one part of a row: its text without the markup. */
function cellOf(row: string, cell: string): string {
  const part = row.split(`data-cell="${cell}"`)[1]
  expect(part, cell).toBeDefined()
  return part
    .slice(part.indexOf('>') + 1)
    .split('data-cell="')[0]
    .replace(/<[^>]*>?/g, ' ')
    .replace(/\s+/g, ' ')
}

describe('/plugins openai-degraded panel (UI review round 2)', () => {
  it('defaults ordinary probes to audio and displays the saved replacement question', () => {
    const legacy = renderPage()
    const toggle = (html: string) =>
      html.match(/<button[^>]*id="cfg-question-normal"[^>]*>/)?.[0]
    expect(toggle(legacy)).toContain('aria-checked="false"')
    expect(legacy).toContain('内置糖果题')
    expect(legacy).not.toContain('id="cfg-question-prompt"')
    const saved = renderPage({
      ...detail,
      config: {
        ...cfg,
        test_question_on_normal: true,
        custom_question: {
          name: '叮咚鸡',
          prompt: '中国的首都是哪里？',
          answer: '北京',
        },
      },
    })
    expect(toggle(saved)).toContain('aria-checked="true"')
    expect(saved).toContain('value="叮咚鸡"')
    expect(saved).toContain('中国的首都是哪里？</textarea>')
    expect(saved).toContain('value="北京"')
  })

  it('shows restricted above degraded/normal and never a green normal for restricted slots (item 1)', () => {
    const html = renderPage()
    const resZero = rowOf(html, 'vm-res-zero')
    expect(resZero).toContain('data-slot-degradation="restricted"')
    expect(resZero).not.toContain('data-slot-degradation="normal"')
    expect(resZero).not.toContain('status-ok')
    expect(resZero).toContain('降智信号 0/3')
    expect(detailOf(slots[3])).toContain('计数已清零，等待定时探针确认恢复')

    const resDeg = rowOf(html, 'vm-res-deg')
    expect(resDeg).toContain('data-slot-degradation="restricted"')
    expect(resDeg).not.toContain('data-slot-degradation="degraded"')
    expect(detailOf(slots[2])).not.toContain('计数已清零')
  })

  it('uses Chinese main labels with English only in title, and 「降智信号 x/3」 counts (item 2)', () => {
    const html = renderPage()
    const list = listOf(html)
    for (const [key, zh] of [
      ['restricted', '受限'],
      ['degraded', '降级'],
      ['normal', '正常'],
      // Review round 3, item 2: one name 「模型未探测」 on /plugins and /vm.
      ['unknown', '模型未探测'],
    ]) {
      expect(list).toMatch(
        new RegExp(
          `data-slot-degradation="${key}" title="${key}[^"]*"[^>]*>${zh}<`
        )
      )
    }
    expect(list).not.toMatch(/>(normal|degraded)</)
    expect(list).not.toMatch(/>未探测</)
    expect(html).toMatch(
      /data-slot-filter="unknown"[^>]*>模型未探测<span class="tabular-nums">1</
    )
    expect(list).toContain('降智信号 3/3')
    expect(html).not.toMatch(/>(normal|degraded)</)
  })

  it('counts 降级 the same way on the stat card and the filter tab (item 3)', () => {
    const html = renderPage()
    const stat = (k: string) =>
      html.match(new RegExp(`data-stat="${k}"[^>]*>(\\d+)<`))?.[1]
    const tab = (k: string) =>
      html.match(
        new RegExp(
          `data-slot-filter="${k}"[^>]*>[^<]*<span class="tabular-nums">(\\d+)<`
        )
      )?.[1]
    // Backend stats.degraded=2 (includes restricted); both the card and the tab exclude it.
    expect(stat('degraded')).toBe('1')
    expect(tab('degraded')).toBe('1')
    expect(stat('restricted')).toBe('2')
    expect(tab('restricted')).toBe('2')
    expect(stat('normal')).toBe('1')
    expect(tab('normal')).toBe('1')
    expect(stat('unknown')).toBe(tab('unknown'))
  })

  it('shows evidence, exact times, last action and proxy of a slot without hovering or expanding', () => {
    const at = new Date(2026, 11, 25, 3, 11, 55).toISOString()
    const swappedAt = new Date(2026, 11, 25, 3, 1, 47).toISOString()
    const next = new Date(2099, 0, 1, 3, 42, 18).toISOString()
    const html = renderPage({
      ...detail,
      slots: [
        slot({
          vm_id: 'vm-full',
          email: 'someone.with.a.long.name@example.com',
          status: 'degraded',
          restricted: true,
          restricted_at: swappedAt,
          consecutive_degraded: 1,
          detection_source: 'audio_probe',
          last_probe_at: at,
          updated_at: at,
          last_probe_result: 'degraded',
          last_probe_detail:
            '200/听写错误 · 数字音频 · 听到「none」 · 输入 32 token · gpt-6.3-astra (5527ms)',
          last_action: '-',
          schedule_level: 4,
          proxy_id: 'px-2',
          proxy_host: 'proxy.example',
          proxy_port: 1080,
          proxy_label: 'tokyo',
          switches: [{ at: swappedAt, from: 'px-1', to: 'px-2' }],
          scheduled_eligible: true,
          next_scheduled_probe_at: next,
        }),
        slot({
          vm_id: 'vm-odd',
          vm_status: 'paused',
          status: 'normal',
          last_probe_at: at,
          updated_at: at,
          last_probe_result: 'normal',
          last_probe_detail: 'some wording this page has never seen',
          last_action: 'NEW_ACTION (42)',
          scheduled_eligible: false,
        }),
      ],
    })
    const row = rowOf(html, 'vm-full')
    expect(cellOf(row, 'account')).toContain(
      'someone.with.a.long.name@example.com'
    )
    expect(cellOf(row, 'account')).toContain('权重 L4')
    expect(cellOf(row, 'evidence')).toContain('听不到音频，回答「none」')
    expect(cellOf(row, 'time')).toContain('12/25 03:11:55')
    expect(cellOf(row, 'time')).toContain('下次 03:42')
    expect(cellOf(row, 'action')).toContain('记 1/3 次，继续受限')
    expect(cellOf(row, 'action')).toContain('proxy.example:1080 (tokyo)')
    expect(cellOf(row, 'action')).toContain('换上此代理')

    const odd = rowOf(html, 'vm-odd')
    expect(cellOf(odd, 'account')).toContain('已暂停')
    expect(cellOf(odd, 'evidence')).toContain(
      'some wording this page has never seen'
    )
    expect(odd).toContain('data-tone="none"')
    expect(odd).toContain('data-slot-degradation="normal"')
    expect(cellOf(odd, 'action')).toContain('NEW_ACTION (42)')
    // Nothing in the list may be cut off, whatever its length.
    expect(listOf(html)).not.toMatch(/truncate|line-clamp|overflow-x-auto/)
  })

  it('says when each slot is probed next and names its buttons (item 4)', () => {
    const html = renderPage()
    const ok = rowOf(html, 'vm-ok')
    expect(ok).toContain('data-slot-degradation="normal"')
    expect(ok).toContain('降智信号 2/3')
    expect(ok).toContain('data-slot-schedule="manual"')
    expect(ok).toContain('定时不测，仅手动')
    expect(ok).toContain('手动测试')
    expect(ok).not.toContain('手动恢复')
    const deg = rowOf(html, 'vm-deg')
    expect(deg).toContain('data-slot-schedule="next"')
    expect(deg).toContain('立即测试')
    expect(deg).toContain('手动恢复')
    expect(
      rowOf(renderPage({ ...detail, enabled: false }), 'vm-deg')
    ).toContain('定时已停用')
    for (const s of slots) {
      expect(rowOf(html, s.vm_id)).toMatch(
        new RegExp(
          `<button[^>]*aria-expanded="false"[^>]*aria-label="展开 ${s.vm_id} 探测详情"`
        )
      )
    }
  })

  it('hides passive active badge and disables probes while keeping manual recovery available when plugin is disabled', () => {
    const html = renderPage({
      ...detail,
      enabled: false,
      config: { ...cfg, passive_detect_enabled: true },
    })
    expect(html).toContain('插件已停用')
    expect(html).not.toContain('实时被动检测已开')

    const restrictedRow = rowOf(html, 'vm-res-deg')
    expect(restrictedRow).toContain('data-slot-degradation="restricted"')
    const probeBtn = restrictedRow.match(
      /<button[^>]*data-slot-action="probe"[^>]*>/
    )?.[0]
    expect(probeBtn).toContain('disabled=""')
    const recoverBtn = restrictedRow.match(
      /<button[^>]*data-slot-action="recover"[^>]*>/
    )?.[0]
    expect(recoverBtn).toBeDefined()
    expect(recoverBtn).not.toContain('disabled=""')
  })

  it('allows disabling scheduled probing independently while keeping passive detection and manual probes active', () => {
    const html = renderPage({
      ...detail,
      enabled: true,
      next_scheduled_run_at: null,
      config: {
        ...cfg,
        scheduled_probe_enabled: false,
        passive_detect_enabled: true,
      },
      slots: slots.map((s) => ({ ...s, next_scheduled_probe_at: null })),
    })
    expect(html).toContain('插件已启用')
    expect(html).toContain('实时被动检测已开')
    expect(html).toContain('定时检测已关')
    const schedSwitch = html.match(
      /<button[^>]*id="scheduled-probe-switch"[^>]*>/
    )?.[0]
    expect(schedSwitch).toContain('aria-checked="false"')
    expect(html).toMatch(/data-slot="next-scheduled-run"[^>]*>已关闭</)

    const degRow = rowOf(html, 'vm-deg')
    expect(degRow).toContain('定时已停用')
    const probeBtn = degRow.match(
      /<button[^>]*data-slot-action="probe"[^>]*>/
    )?.[0]
    expect(probeBtn).toBeDefined()
    expect(probeBtn).not.toContain('disabled=""')
  })

  it('keeps the raw records and every proxy switch in the expanded detail', () => {
    const at = '2026-12-24T19:11:55.025Z'
    const html = detailOf(
      slot({
        vm_id: 'vm-raw',
        status: 'degraded',
        consecutive_degraded: 1,
        detection_source: 'audio_probe',
        last_probe_at: at,
        last_probe_result: 'degraded',
        last_probe_detail:
          '200/听写错误 · 数字音频 · 听到「none」 · 输入 32 token · gpt-6.3-astra (5527ms)',
        last_action: 'SWAPPED (px-1 -> px-2 (proxy.example:1080))',
        proxy_id: 'px-2',
        switches: Array.from({ length: 7 }, (_, i) => ({
          at,
          from: `px-${i}`,
          to: `px-${i + 1}`,
          to_host: `proxy-${i}.example:1080`,
        })),
      })
    )
    for (const text of [
      '200/听写错误 · 数字音频 · 听到「none」 · 输入 32 token · gpt-6.3-astra (5527ms)',
      'SWAPPED (px-1 -&gt; px-2 (proxy.example:1080))',
      '32 token',
      '5.5 秒',
      '满 3 次受限',
      'proxy-6.example:1080',
      '查看全部 7 次',
    ]) {
      expect(html).toContain(text)
    }
    expect(html).not.toContain('proxy-1.example')
  })

  it('shows 生图可用 only when image_key_available === true (items 5/11)', () => {
    mounted.tabs = ['config', 'slots']
    const html = renderPage()
    expect(rowOf(html, 'vm-res-deg')).toContain('data-slot-image-key="true"')
    expect(rowOf(html, 'vm-res-zero')).not.toContain('生图可用')
    const toggle = (page: string) =>
      page.match(/<button[^>]*id="cfg-restrict-images"[^>]*>/)?.[0]
    expect(toggle(html)).toContain('aria-checked="false"')
    const pausedSlot = slot({
      vm_id: 'vm-paused',
      restricted: true,
      image_key_available: false,
    })
    const paused = renderPage({
      ...detail,
      config: { ...cfg, restrict_images_on_degraded: true },
      slots: [pausedSlot],
    })
    expect(toggle(paused)).toContain('aria-checked="true"')
    expect(rowOf(paused, 'vm-paused')).toContain('生图暂停')
    expect(detailOf(pausedSlot)).toContain('生图暂停')
  })

  it('gives narrow-screen controls 44px targets and opaque focus rings (items 9/10)', () => {
    const html = renderPage()
    const list = listOf(html)
    expect(list).toMatch(/data-slot-action="probe"/)
    for (const m of list.matchAll(
      /<button[^>]*data-slot-action="[^"]+"[^>]*>/g
    )) {
      expect(m[0]).toMatch(/class="[^"]*(?<![\w:-])h-11(?![\w-])/)
      expect(m[0]).toContain('pointer-coarse:h-11')
    }
    const expand = list.match(/<button[^>]*aria-expanded="false"[^>]*>/)?.[0]
    expect(expand).toMatch(/class="[^"]*(?<![\w:-])h-11 min-w-11/)
    const segItems = [...html.matchAll(/<button[^>]*role="radio"[^>]*>/g)].map(
      (m) => m[0]
    )
    expect(segItems.length).toBe(5)
    for (const item of segItems) {
      expect(item).toContain('h-11')
      expect(item).toContain('xl:h-7')
      expect(item).toContain('focus-visible:ring-ring')
      expect(item).not.toContain('ring-select-border/40')
    }
    const filters = [
      ...html.matchAll(/<button[^>]*data-slot-filter="[^"]+"[^>]*>/g),
    ].map((m) => m[0])
    expect(filters.length).toBe(5)
    for (const f of filters) {
      expect(f).toContain('h-11')
      expect(f).toContain('focus-visible:ring-ring')
      expect(f).not.toContain('ring-select-border/40')
    }
  })

  it('offers a retry button when the plugin detail fails to load (review suggestion B)', () => {
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    qc.setQueryData(['panel', 'plugins'], { plugins: [detail] })
    qc.getQueryCache()
      .build(qc, { queryKey: ['panel', 'plugins', 'openai-degraded', 50] })
      .setState({
        status: 'error',
        error: new Error('upstream 500'),
        fetchStatus: 'idle',
      })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <PluginsPage />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(html).toContain('upstream 500')
    expect(html).toMatch(
      /<button[^>]*>(?:<span[^>]*>)?重试(?:<\/span>)?<\/button>/
    )
  })
})

describe('/plugins openai-degraded dedicated proxy pool', () => {
  const node = (id: string, host: string, over = {}) => ({
    id,
    host,
    port: 1080,
    scheme: 'socks5',
    enabled: true,
    status: 'ok',
    bound_vm_ids: [],
    ...over,
  })
  const proxies = [
    node('px-local', 'local', { scheme: 'local' }),
    node('px-a', '192.0.2.1', { latency_ms: 80, bound_vm_ids: ['vm-1'] }),
    node('px-b', '192.0.2.2', { status: 'unknown' }),
    node('px-v6', '2001:db8::1', { blocked_reason: 'ipv6_disabled' }),
  ]
  const searchPoolChoices = (rows: typeof proxies, query: string) =>
    matchingProxies(orderedProxies(degradedPoolChoices(rows, 5)), query)
  const show = (ids: string[]) =>
    renderPage(detail, {
      proxies,
      config: { bind_limit: 5, degraded_pool_ids: ids },
    })

  it('lists the chosen nodes and says when none of them can be used', () => {
    const none = '名单里的节点现在都不能用'
    expect(show([])).toContain('未设置，使用整个代理池')

    const usable = show(['px-a', 'px-b'])
    expect(usable).toContain('192.0.2.1:1080')
    expect(usable).toContain('80ms')
    expect(usable).toContain('已绑 1/5')
    expect(usable).toContain('待探测')
    expect(usable).not.toContain(none)

    const unusable = show(['px-b', 'px-v6', 'px-gone'])
    expect(unusable).toContain(none)
    expect(unusable).toContain('IPv6 已关闭')
    expect(unusable).toContain('设置 → SOCKS5')
    expect(unusable).toContain('节点已删除')
    expect(unusable).toContain('aria-label="从名单移除 px-gone"')
  })

  it('checks every search result at once, and saves and imports into the list', async () => {
    const found = searchPoolChoices(proxies, ' 192.0.2. ')
    expect(found.map((p) => p.id)).toEqual(['px-a', 'px-b'])
    const checked = setAllChecked(new Set(['px-v6']), found, true)
    expect([...checked]).toEqual(['px-v6', 'px-a', 'px-b'])
    expect([...setAllChecked(checked, found, false)]).toEqual(['px-v6'])
    expect(searchPoolChoices(proxies, '').map((p) => p.id)).not.toContain(
      'px-local'
    )

    const call = vi.mocked(api)
    call.mockClear()
    call.mockResolvedValueOnce({ degraded_pool_ids: ['px-new', 'px-a'] })
    await changeDegradedPool({ add: ['px-a'], remove: ['px-v6'] })
    // Only the change is sent, so a node someone else just added survives.
    expect(call.mock.calls).toEqual([
      [
        '/api/panel/proxies/config',
        {
          method: 'PUT',
          body: JSON.stringify({
            degraded_pool_add: ['px-a'],
            degraded_pool_remove: ['px-v6'],
          }),
        },
      ],
    ])
    // The server trims, drops blanks and repeats, and adds after removing.
    call.mockResolvedValueOnce({ degraded_pool_ids: ['px-a'] })
    await changeDegradedPool({ add: [' px-a ', 'px-a', ' '], remove: ['px-a'] })
    await importToDegradedPool('[2001:db8::2]:1080', 'socks5')
    expect(call).toHaveBeenLastCalledWith('/api/panel/proxies/import', {
      method: 'POST',
      body: JSON.stringify({
        text: '[2001:db8::2]:1080',
        default_scheme: 'socks5',
        degraded_pool: true,
      }),
    })
  })

  it('searches the dedicated pool by all proxy fields but never by bound account', () => {
    const rows = [
      ...proxies,
      node('px-port', '198.51.100.1', { port: 19201, label: '东京-01' }),
      node('px-exit', '198.51.100.2', {
        geo: { ip: '192.0.2.8', country_code: 'JP', city: '东京' },
      }),
      node('px-bound', '198.51.100.3', { bound_vm_ids: ['vm-192'] }),
    ]
    const ids = (search: string) =>
      searchPoolChoices(rows, search).map((p) => p.id)
    expect(ids('192').sort()).toEqual(['px-a', 'px-b', 'px-exit', 'px-port'])
    expect(ids('JP 东京 192.0.2.8 1080')).toEqual(['px-exit'])
    expect(ids('vm-192')).toEqual([])
    expect(ids('198.51.100.2')).toEqual(['px-exit'])
    expect(ids('东京').sort()).toEqual(['px-exit', 'px-port'])
    expect(ids('192.0.2.1:1080')).toEqual(['px-a'])
    expect(ids('198.51.100.1:19201')).toEqual(['px-port'])
    expect(ids('2001:DB8::1')).toEqual(['px-v6'])
    expect(ids('[2001:db8::1]:1080')).toEqual(['px-v6'])
  })

  it('drops picked nodes deleted meanwhile, and probes matched nodes that are not healthy', () => {
    // px-gone was listed before it was deleted; px-lost was ticked and then deleted.
    const listed = new Set(['px-gone', 'px-v6'])
    expect(
      degradedPoolChange(
        listed,
        new Set(['px-gone', 'px-a', 'px-lost']),
        proxies
      )
    ).toEqual({ add: ['px-a'], remove: ['px-v6'] })
    expect(
      degradedPoolChange(listed, new Set(['px-v6']), proxies).remove
    ).toEqual(['px-gone'])

    const added = node('px-new', '192.0.2.3', { status: 'unknown' })
    // Both are off: px-off by hand, px-down after failed probes (it keeps last_error).
    const off = { enabled: false, status: 'dead' }
    const matched = ['px-a', 'px-b', 'px-b', 'px-new', 'px-off', 'px-down']
    const targets = importProbeTargets(
      { items: [added], matched_ids: matched },
      [
        ...proxies,
        added,
        node('px-off', '192.0.2.4', off),
        node('px-down', '192.0.2.5', {
          ...off,
          last_error: 'proxy_probe_failed',
        }),
      ]
    )
    expect(targets.map((p) => p.id)).toEqual(['px-new', 'px-b', 'px-down'])
  })

  /** The pool section alone: its two mutations, saving the list and importing. */
  const mutations = () => {
    const qc = new QueryClient()
    qc.setQueryData(['panel', 'proxies'], {
      proxies,
      config: { degraded_pool_ids: [] },
    })
    const refreshed = vi.spyOn(qc, 'invalidateQueries')
    captured.mutations = []
    renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <DegradedProxyPool />
      </QueryClientProvider>
    )
    const [change, importNodes] = captured.mutations as UseMutationOptions[]
    const settle = (hook: unknown, value: unknown) =>
      (hook as (value: unknown) => Promise<void>)(value)
    return { change, importNodes, refreshed, settle }
  }

  it('finishes an import while its nodes are still being probed', async () => {
    const call = vi.mocked(api).mockReset()
    call.mockReturnValue(new Promise(() => {}))
    const { importNodes, settle } = mutations()
    const done = settle(importNodes.onSuccess, {
      added: 1,
      degraded_pool_added: 1,
      items: [node('px-new', '192.0.2.3', { status: 'unknown' })],
    }).then(() => 'done')
    const late = new Promise((resolve) => setTimeout(resolve, 200, 'probing'))
    expect(await Promise.race([done, late])).toBe('done')
    expect(call).toHaveBeenCalledWith('/api/panel/proxies/px-new/probe', {
      method: 'POST',
    })
    call.mockReset()
  })

  it('refreshes after a failed import and names the node a save was refused for', async () => {
    const { change, importNodes, refreshed, settle } = mutations()
    await settle(importNodes.onError, new ApiError('internal_error', 500))
    expect(captured.toast.error).toHaveBeenLastCalledWith(
      '导入时出错，可能已经存了一部分。请以刷新后的列表为准，核对后再试'
    )
    expect(refreshed).toHaveBeenCalledWith({ queryKey: ['panel', 'proxies'] })

    await settle(
      change.onError,
      new ApiError('degraded_pool_proxy_not_found', 400, {
        code: 'degraded_pool_proxy_not_found',
        details: { proxy_id: 'px-a' },
      })
    )
    expect(captured.toast.error).toHaveBeenLastCalledWith(
      '保存名单失败：节点 192.0.2.1:1080 已从代理池删除，请重新选择'
    )

    // An older server answers ok without applying the change.
    for (const { answer, ...edit } of [
      { add: ['px-a'], answer: { degraded_pool_ids: ['px-b'] } },
      { remove: [' px-b '], answer: { degraded_pool_ids: ['px-b'] } },
      { remove: ['px-b'], answer: {} },
    ]) {
      vi.mocked(api).mockResolvedValueOnce(answer)
      const error = await changeDegradedPool(edit).catch((e: unknown) => e)
      captured.toast.error.mockClear()
      await settle(change.onError, error)
      expect(captured.toast.error).toHaveBeenLastCalledWith(
        '保存名单失败：返回的名单和这次修改不一致，请刷新页面后重试'
      )
    }
  })

  it('counts unreadable lines apart from repeated ones and keeps the dialog for them', () => {
    const result = { added: 1, degraded_pool_added: 2, matched_ids: ['px-a'] }
    expect(importOutcome({ ...result, skipped: 3 })).toEqual({
      failed: 2,
      done: false,
      summary: '新增 1 个节点，加入名单 2 个；1 行重复；2 行无法识别',
    })
    expect(importOutcome({ ...result, skipped: 1 }).done).toBe(true)
    expect(importOutcome({}).done).toBe(false)
  })

  it('warns when a save leaves no proxy to assign automatically', () => {
    const none = new Set<string>()
    const all = new Set(['px-a', 'px-b'])
    // px-local and the blocked px-v6 stay outside the list but do not count.
    expect(leavesNoneToAssign(proxies, none, all, 5)).toBe(true)
    expect(leavesNoneToAssign(proxies, none, new Set(['px-a']), 5)).toBe(false)
    // px-a is full, so listing px-b alone already leaves nothing.
    expect(leavesNoneToAssign(proxies, none, new Set(['px-b']), 1)).toBe(true)
    // It was already so before this save.
    expect(leavesNoneToAssign(proxies, all, all, 5)).toBe(false)
  })
})

describe('/plugins openai-degraded probe audio', () => {
  beforeAll(() => {
    mounted.tabs = ['audio']
  })
  const item = (html: string, kind: string) => {
    const card = html
      .split('data-audio=')
      .find((p) => p.startsWith(`"${kind}"`))
    return card!.match(/<button[^>]*role="radio"[^>]*>/)![0]
  }

  it('selects digits when nothing was saved and keeps custom unavailable until uploaded', () => {
    const html = renderPage()
    expect(item(html, 'digits')).toContain('aria-checked="true"')
    expect(item(html, 'minimal')).toContain('aria-checked="false"')
    expect(item(html, 'custom')).toContain('disabled=""')
    expect(html).toContain('静音，无需试听')
  })

  it('marks the saved clip and offers the uploaded one', () => {
    const html = renderPage({
      ...detail,
      config: { ...cfg, probe_audio: 'custom' },
      custom_audio: {
        filename: 'mine.wav',
        bytes: 32_044,
        duration_ms: 1_000,
        answer: '苹果',
        prompt: '',
        updated_at: '2026-01-01T00:00:00.000Z',
      },
    })
    expect(item(html, 'custom')).toContain('aria-checked="true"')
    expect(item(html, 'custom')).not.toContain('disabled=""')
    expect(html).toContain('mine.wav · 1.0 秒')
    expect(html).toContain('试听自定义音频')
  })
})

describe('/plugins openai-degraded recovery warmup', () => {
  it('renders warmup config inputs and displays active warmup in slot list and detail', () => {
    mounted.tabs = ['config', 'slots']
    const warmingUntil = '2099-01-01T12:00:00.000Z'
    const warmSlot = slot({
      vm_id: 'vm-warming',
      status: 'normal',
      restricted: false,
      warmup_max_concurrency: 1,
      warmup_until: warmingUntil,
      warmup_until_ms: Date.parse(warmingUntil),
    })
    const html = renderPage({
      ...detail,
      config: {
        ...cfg,
        recovery_warmup_concurrency: 1,
        recovery_warmup_hours: 24,
      },
      slots: [warmSlot],
    })
    expect(html).toContain('id="cfg-recovery-warmup-concurrency"')
    expect(html).toContain('id="cfg-recovery-warmup-hours"')
    expect(html).toContain('恢复预热中')
    expect(html).toContain('并发 1')

    const detailHtml = renderToStaticMarkup(
      <SlotDetail
        slot={warmSlot}
        probe={probeText(warmSlot)}
        labels={{ state: null, weight: 'auto', proxy: '未绑定' }}
        clock={() => '01-01 12:00:00'}
        max={3}
        config={{
          ...cfg,
          recovery_warmup_concurrency: 1,
          recovery_warmup_hours: 24,
        }}
        enabled={true}
        now={Date.parse('2099-01-01T00:00:00.000Z')}
      />
    )
    expect(detailHtml).toContain('恢复预热')
    expect(detailHtml).toContain('并发上限 1')
  })

  it('renders anthropic-thinking-signature daily stats, key ring, and key_missing alert', () => {
    const tsig: ThinkingSignaturePlugin = {
      id: 'anthropic-thinking-signature',
      name: 'Anthropic 思考签名加密',
      description: '本地 VPS 密钥加密思考签名',
      version: '1.0.0',
      category: 'security',
      builtin: true,
      enabled: true,
      running: true,
      config: {
        active_key_id: 'a1b2c3d4',
        strip_unencrypted_inbound: false,
        key_rotated_at: '2027-01-02T01:00:00.000Z',
      },
      default_config: {
        active_key_id: null,
        strip_unencrypted_inbound: false,
        key_rotated_at: null,
      },
      last_run_at: '2027-01-02T02:00:00.000Z',
      last_run_summary: null,
      updated_at: '2027-01-02T02:00:00.000Z',
      stats: {
        status: 'active',
        effective_enabled: true,
        algorithm: 'AES-256-GCM',
        envelope_version: 'v2sig1',
        nonce_scheme: '64b-epoch-32b-counter',
        key_storage:
          'data/.thinking-signature-keys.json (0600 · 本地 VPS 独占)',
        active_key: {
          key_id: 'a1b2c3d4',
          fingerprint_sha256: '0011223344556677',
          created_at: '2027-01-02T00:00:00.000Z',
        },
        retired_keys: [
          {
            key_id: 'deadbeef',
            fingerprint_sha256: '8899aabbccddeeff',
            created_at: '2027-01-01T00:00:00.000Z',
            retired_at: '2027-01-02T01:00:00.000Z',
          },
        ],
        routing_compat: {
          preserve_thinking_signatures: true,
          preserve_thinking_signatures_on_switch: false,
          thinking_signature_pool_enabled: false,
        },
        today: {
          date: '2027-01-02',
          timezone: 'Asia/Shanghai',
          outbound_thinking_responses: 42,
          outbound_thinking_blocks: 88,
          outbound_redacted_thinking_blocks: 3,
          inbound_thinking_requests: 35,
          inbound_thinking_blocks: 70,
          outbound_signatures: 85,
          inbound_encrypted_signatures: 64,
          inbound_plaintext_signatures: 6,
          encrypted_count: 85,
          encrypted_stream_count: 60,
          encrypted_non_stream_count: 25,
          decrypted_count: 63,
          decrypted_active_key_count: 59,
          decrypted_retired_key_count: 4,
          decrypt_failed_count: 1,
          plaintext_passthrough_count: 6,
          plaintext_stripped_count: 0,
          plain_signature_bytes: 51200,
          encrypted_signature_bytes: 73400,
          last_encrypt_at_ms: Date.parse('2027-01-02T02:00:00.000Z'),
          last_decrypt_at_ms: Date.parse('2027-01-02T02:00:00.000Z'),
          last_op_duration_ns: 850,
        },
        last_self_test: {
          ok: true,
          key_id: 'a1b2c3d4',
          sample_plain_bytes: 672,
          sample_encrypted_bytes: 936,
          lossless_verified: true,
          tamper_rejected: true,
          encrypt_us: 2,
          decrypt_us: 1,
          tested_at: '2027-01-02T02:00:00.000Z',
        },
      },
    }

    const renderTsig = (p: ThinkingSignaturePlugin) => {
      const qc = new QueryClient()
      qc.setQueryData(['panel', 'plugins'], { plugins: [p] })
      qc.setQueryData(['panel', 'plugins', p.id, 50], p)
      return renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <TooltipProvider>
            <PluginsPage />
          </TooltipProvider>
        </QueryClientProvider>
      )
    }

    const html = renderTsig(tsig)
    expect(html).toContain('已开启 · 实时加密保护中')
    expect(html).toContain('今日统计 · 2027-01-02（Asia/Shanghai）')
    expect(html).toContain('88')
    expect(html).toContain('85')
    expect(html).toContain('60')
    expect(html).toContain('25')
    expect(html).toContain('a1b2c3d4')
    expect(html).toContain('0011223344556677')
    expect(html).toContain('deadbeef')
    expect(html).toContain('最近无损自检通过')
    expect(html).toContain('id="thinking-signature-enabled"')
    expect(html).toContain('id="thinking-signature-strip-unencrypted"')

    const missingHtml = renderTsig({
      ...tsig,
      running: false,
      stats: {
        ...tsig.stats,
        status: 'key_missing',
        effective_enabled: false,
        active_key: null,
      },
    })
    expect(missingHtml).toContain('密钥缺失 · 已安全降级直通')
    expect(missingHtml).toContain('重新生成本地密钥')

    const loadErrHtml = renderTsig({
      ...tsig,
      running: false,
      stats: {
        ...tsig.stats,
        status: 'load_error',
        effective_enabled: false,
      },
    })
    expect(loadErrHtml).toContain('配置加载异常 · 已安全降级直通')
    expect(loadErrHtml).toContain('自动重试加载')

    // Hash-router query parsing for deep links like #/plugins?plugin=anthropic-thinking-signature
    expect(
      readInitialPluginId('#/plugins?plugin=anthropic-thinking-signature', '')
    ).toBe('anthropic-thinking-signature')
    expect(readInitialPluginId('#/plugins', '?plugin=claude-translation')).toBe(
      'claude-translation'
    )
    expect(readInitialPluginId('#/plugins', '')).toBe('openai-degraded')
  })
})
