import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { DirectLinkConfig } from './direct-link-config'
import { DockerTab } from './docker-tab'
import { MachineDetail } from './machine-detail'
import { MachineTable } from './machine-table'
import type { ClusterMachine } from './model'

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: () => ({ data: undefined, isLoading: false, isError: false }),
    useQueryClient: () => ({ invalidateQueries: () => {} }),
    useMutation: () => ({ mutate: () => {}, isPending: false }),
  }
})

describe('Docker probe wording', () => {
  it('keeps a pending health check distinct from unavailable Docker', () => {
    const pending = renderToStaticMarkup(
      <DockerTab
        node={
          {
            id: 'n1',
            platform: 'linux',
            link: { state: 'ready' },
            username: 'root',
          } as never
        }
      />
    )
    expect(pending).toContain('正在检测远端 Docker')
    expect(pending).not.toContain('远端 Docker 不可用')

    const failed = renderToStaticMarkup(
      <DockerTab
        node={
          {
            id: 'n1',
            platform: 'linux',
            link: { state: 'ready' },
            username: 'root',
            health: { docker: { ok: false, error: 'daemon down' } },
          } as never
        }
      />
    )
    expect(failed).toContain('远端 Docker 不可用：daemon down')
    expect(failed).not.toContain('正在检测远端 Docker')
  })

  it('renders ARIA cells, shadcn Tabs, and destructive-outline DirectLink close entry', () => {
    const machine: ClusterMachine = {
      id: 'local',
      name: 'control-host',
      address: '127.0.0.1',
      role: 'local',
      link: 'ok',
      tone: { key: 'ok', cls: 'ok', text: '正常', label: '正常' },
      linkSub: '本机',
      cpu: null,
      mem: null,
      memPressure: null,
      disk: null,
      slots: [],
      capacity: null,
      todayUsd: 0,
    }
    const tableHtml = renderToStaticMarkup(
      <MachineTable
        machines={[machine]}
        selectedId='local'
        onSelect={() => undefined}
      />
    )
    expect(tableHtml).toContain('role="region"')
    expect(tableHtml).toContain('role="cell"')
    expect(tableHtml).toContain('aria-pressed="true"')
    expect(tableHtml).not.toMatch(/role="row"[^>]*tabindex=/i)

    const detailHtml = renderToStaticMarkup(
      <MachineDetail
        machines={[machine]}
        selectedId='local'
        onSelect={() => undefined}
        poolNameOf={() => null}
        canManage
        localDetails={{ rows: [], summary: '', checkedAt: null }}
        localRefresh={{ pending: false, run: () => undefined }}
        onOpenNode={() => undefined}
        onRemove={() => undefined}
        onCreate={() => undefined}
        onMigrate={() => undefined}
      />
    )
    expect(detailHtml).toContain('role="tablist"')
    expect(detailHtml).toContain('role="tab"')
    expect(detailHtml).toContain('role="tabpanel"')

    const directHtml = renderToStaticMarkup(
      <DirectLinkConfig
        node={
          {
            id: 'n1',
            label: 'Node-1',
            host: '203.0.113.10',
            platform: 'linux',
            link: { state: 'ready' },
            direct_link: { address: '203.0.113.10', port: 7790, state: 'ok' },
          } as never
        }
      />
    )
    expect(directHtml).toContain('保存直连配置')
    expect(directHtml).toContain('关闭直连')
    expect(directHtml).toContain('border-destructive/45')
  })
})
