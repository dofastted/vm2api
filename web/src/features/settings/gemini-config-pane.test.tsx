import type {
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { GeminiConfigPane } from './gemini-config-pane'
import { SETTINGS_NAV_GROUPS, SETTINGS_TABS, settingsTabId } from './navigation'

const slotFixture = vi.hoisted(() => ({ unknown: false }))
const configFixture = vi.hoisted(() => ({
  telemetry_enabled: true,
  default_platform: 'windows',
  fallback_geos: ['New York', 'Los Angeles', 'Oregon'],
}))

type ReactQuery = {
  useQueryClient: typeof useQueryClient
  useMutation: typeof useMutation
  useQuery: typeof useQuery
}

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    className,
    hash,
  }: {
    children: React.ReactNode
    className?: string
    hash?: string
  }) => (
    <a className={className} data-hash={hash}>
      {children}
    </a>
  ),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...((await importOriginal()) as ReactQuery),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useMutation: () => ({ isPending: false, mutate: vi.fn() }),
  useQuery: (options?: { queryKey?: readonly unknown[] }) => {
    const key = Array.isArray(options?.queryKey) ? options.queryKey : []
    if (key.includes('config')) {
      return {
        data: {
          ok: true,
          telemetry_enabled: configFixture.telemetry_enabled,
          default_platform: configFixture.default_platform,
          fallback_geos: configFixture.fallback_geos,
        },
        isFetching: false,
        isError: false,
        refetch: vi.fn(),
      }
    }
    return {
      data: {
        available: true,
        mode: 'sharded',
        accounts_per_daemon: 50,
        daemon_fault_isolation: true,
        planned_shards: 2,
        authorized_oauth_accounts: 55,
        total_accounts: 55,
        total_active_slots: slotFixture.unknown ? null : 6,
        total_idle_slots: slotFixture.unknown ? null : 12,
        shm_ring_stats: {
          requests_total: 120,
          responses_total: 480,
          request_bytes_total: 2 * 1024 * 1024,
          response_bytes_total: 8 * 1024 * 1024,
          crc_errors_total: 0,
          backpressure_waits_total: 1,
        },
        shards: [
          {
            shard_id: 'shard-0',
            kind: 'shard',
            alive: true,
            ready: true,
            pid: 12345,
            capacity: 50,
            account_count: 50,
            account_ids: [],
            active_slots: slotFixture.unknown ? null : 5,
            idle_slots: 10,
            total_slots: 15,
            circuit_open_accounts: 0,
            shm_enabled: true,
            shm_ring_stats: null,
            fault_isolated: false,
            restart_count: 0,
          },
        ],
      },
      isFetching: false,
      refetch: vi.fn(),
    }
  },
}))

describe('settings Gemini entry & scheduling config pane', () => {
  it('registers Gemini scheduling tab under 调度 while keeping Gemini 维护 under 运维', () => {
    expect(settingsTabId('gemini-config')).toBe('gemini-config')
    expect(settingsTabId('gemini')).toBe('gemini')
    const scheduling = SETTINGS_NAV_GROUPS.find((g) => g.label === '调度')
    const ops = SETTINGS_NAV_GROUPS.find((g) => g.label === '运维')
    expect(scheduling?.items.some((item) => item.id === 'gemini-config')).toBe(
      true
    )
    expect(ops?.items.some((item) => item.id === 'gemini')).toBe(true)
    expect(SETTINGS_TABS.find(([id]) => id === 'gemini-config')?.[1]).toBe(
      'Gemini'
    )
    expect(SETTINGS_TABS.find(([id]) => id === 'gemini')?.[1]).toBe(
      'Gemini 维护'
    )
  })

  it('renders live sharded CRAGGemini daemon status, performance tiers, and scheduling options', () => {
    const html = renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: true,
          pool: { strategy: 'balanced', accounts_per_daemon: 50 },
          sticky: { enabled: true, ttl_seconds: 3600 },
          shm: { require_shm: true, request_mb: 4, response_mb: 16 },
        }}
        onChange={vi.fn()}
      />
    )

    expect(html).toContain('CRAGGemini 守护进程与运行状态')
    expect(html).toContain('身份指纹与 Clearcut 遥测')
    expect(html).toContain('Clearcut 遥测')
    expect(html).toContain(
      '基于每账号独立原生 Windows 电脑指纹与 installation_id 聚合，可在单个账号单独覆写'
    )
    expect(html).toContain('全局开启')
    expect(html).toContain('Windows')
    expect(html).toContain('New York · Los Angeles · Oregon')
    expect(html).toContain('分片接管 · 50/进程')
    expect(html).toContain('shard-0')
    expect(html).toContain('入口与协议准入')
    expect(html).toContain('官方 Gemini 请求体透传')
    expect(html).toContain('调度策略与粘性会话')
    expect(html).toContain('单 CRAGGemini 多账号接管与并发')
    expect(html).toContain('单账号默认会话上限')
    expect(html).toContain('502 自动打入不可调度')
    expect(html).toContain('账号定时状态检查间隔')
    expect(html).toContain('资格警告定时探测间隔')
    expect(html).toContain('CRAGGemini 性能配置')
    expect(html).toContain('aria-label="CRAGGemini 性能配置"')
    expect(html).toContain('>初<')
    expect(html).toContain('>中<')
    expect(html).toContain('>高<')
    expect(html).not.toContain('AGYSHM02')
    expect(html).not.toContain('memfd')
    expect(html).not.toContain('强制启用共享内存数据面')
    expect(html).toContain('故障切号与熔断保护')
    expect(html).toContain('50 (推荐)')
  })

  it('selects low / medium / high performance radio based on shm buffer sizes', () => {
    const selectedTitleFor = (request_mb: number, response_mb: number) => {
      const html = renderToStaticMarkup(
        <GeminiConfigPane
          value={{
            enabled: true,
            shm: { require_shm: true, request_mb, response_mb },
          }}
          onChange={vi.fn()}
        />
      )
      const groupStart = html.indexOf('aria-label="CRAGGemini 性能配置"')
      const groupHtml = html.slice(groupStart)
      const match = groupHtml.match(
        /role="radio" aria-checked="true"[\s\S]*?<span class="text-sm font-semibold">([^<]+)<\/span>/
      )
      return match?.[1]
    }

    expect(selectedTitleFor(2, 8)).toBe('初')
    expect(selectedTitleFor(4, 16)).toBe('中')
    expect(selectedTitleFor(16, 64)).toBe('高')
    expect(selectedTitleFor(1, 4)).toBe('初')
    expect(selectedTitleFor(8, 32)).toBe('高')
  })

  it('aligns disabled 403 copy, sticky ttl=0 wording, and maintenance section hash', () => {
    const html = renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: false,
          sticky: { enabled: true, ttl_seconds: 0 },
        }}
        onChange={vi.fn()}
      />
    )
    expect(html).toContain('返回 403（gemini_disabled）')
    expect(html).not.toContain('返回 503')
    expect(html).toContain('设为 0 时不保留跨请求粘性绑定')
    expect(html).toContain('>不保留<')
    expect(html).toContain('data-hash="gemini-maintenance"')
  })
})

it('renders missing daemon busy and idle counts as unknown', () => {
  slotFixture.unknown = true
  try {
    const html = renderToStaticMarkup(
      <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
    )
    expect(html).toContain('— / —')
    expect(html).not.toContain('>0 / 0<')
  } finally {
    slotFixture.unknown = false
  }
})

it('reflects global Clearcut telemetry disabled state in Gemini config pane', () => {
  configFixture.telemetry_enabled = false
  try {
    const html = renderToStaticMarkup(
      <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
    )
    expect(html).toContain('全局关闭')
    expect(html).toContain('aria-label="全局 Clearcut 遥测"')
    expect(html).toContain('data-state="unchecked"')
  } finally {
    configFixture.telemetry_enabled = true
  }
})
