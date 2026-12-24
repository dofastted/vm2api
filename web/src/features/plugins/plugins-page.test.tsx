import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PluginDetail, PluginSlotState } from '@/types/panel-plugins'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeAll, describe, expect, it, vi } from 'vitest'
import { TooltipProvider } from '@/components/ui/tooltip'
import { PluginsPage } from './index'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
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
    scheduled_eligible: false,
  }),
  slot({
    vm_id: 'vm-deg',
    status: 'degraded',
    consecutive_degraded: 2,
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

function renderPage(plugin: PluginDetail = detail) {
  const qc = new QueryClient()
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

/** Slice the desktop table (xl+) so card + table duplicates don't double-count. */
function tableOf(html: string): string {
  const at = html.indexOf('hidden overflow-x-auto xl:block')
  expect(at).toBeGreaterThan(0)
  return html.slice(at)
}

function cardsOf(html: string): string {
  const a = html.indexOf('data-slot="slot-cards"')
  const b = html.indexOf('hidden overflow-x-auto xl:block')
  expect(a).toBeGreaterThan(0)
  return html.slice(a, b)
}

function rowOf(section: string, vmId: string, attr: string): string {
  const parts = section.split(attr)
  const hit = parts.find((p) => p.includes(`>${vmId}<`))
  expect(hit, vmId).toBeDefined()
  return hit!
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
    const table = tableOf(renderPage())
    const resZero = rowOf(table, 'vm-res-zero', 'data-slot-row=')
    expect(resZero).toContain('data-slot-degradation="restricted"')
    expect(resZero).not.toContain('data-slot-degradation="normal"')
    expect(resZero).not.toContain('status-ok')
    expect(resZero).toContain('计数已清零，等待定时探针确认恢复')

    const resDeg = rowOf(table, 'vm-res-deg', 'data-slot-row=')
    expect(resDeg).toContain('data-slot-degradation="restricted"')
    expect(resDeg).not.toContain('data-slot-degradation="degraded"')
    expect(resDeg).not.toContain('计数已清零')
  })

  it('uses Chinese main labels with English only in title, and 「降智信号 x/3」 counts (item 2)', () => {
    const html = renderPage()
    const table = tableOf(html)
    for (const [key, zh] of [
      ['restricted', '受限'],
      ['degraded', '降级'],
      ['normal', '正常'],
      // Review round 3, item 2: one name 「模型未探测」 on /plugins and /vm.
      ['unknown', '模型未探测'],
    ]) {
      expect(table).toMatch(
        new RegExp(
          `data-slot-degradation="${key}" title="${key}[^"]*"[^>]*>${zh}<`
        )
      )
    }
    expect(table).not.toMatch(/>(normal|degraded)</)
    expect(table).not.toMatch(/>未探测</)
    expect(html).toMatch(
      /data-slot-filter="unknown"[^>]*>模型未探测<span class="tabular-nums">1</
    )
    expect(table).toContain('降智信号 3/3')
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

  it('puts 定时 and 操作 right after the signal column, and renders slot cards below xl (item 4)', () => {
    const html = renderPage()
    const heads = [...tableOf(html).matchAll(/<th[^>]*>([^<]+)<\/th>/g)].map(
      (m) => m[1]
    )
    expect(heads.slice(0, 5)).toEqual([
      '槽位',
      '状态',
      '降智信号',
      '定时',
      '操作',
    ])

    const cards = cardsOf(html)
    expect(html).toContain('class="divide-y xl:hidden" data-slot="slot-cards"')
    const okCard = rowOf(cards, 'vm-ok', 'data-slot-card=')
    expect(okCard).toContain('data-slot-schedule="manual"')
    expect(okCard).toContain('手动测试')
    const degCard = rowOf(cards, 'vm-deg', 'data-slot-card=')
    expect(degCard).toContain('data-slot-schedule="next"')
  })

  it('shows 生图可用 only when image_key_available === true (items 5/11)', () => {
    const table = tableOf(renderPage())
    expect(rowOf(table, 'vm-res-deg', 'data-slot-row=')).toContain(
      'data-slot-image-key="true"'
    )
    expect(rowOf(table, 'vm-res-zero', 'data-slot-row=')).not.toContain(
      '生图可用'
    )
  })

  it('gives narrow-screen controls 44px targets and opaque focus rings (items 9/10)', () => {
    const html = renderPage()
    const cards = cardsOf(html)
    expect(cards).toMatch(/data-slot-action="probe"/)
    for (const m of cards.matchAll(
      /<button[^>]*data-slot-action="[^"]+"[^>]*>/g
    )) {
      expect(m[0]).toContain('h-11')
    }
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
