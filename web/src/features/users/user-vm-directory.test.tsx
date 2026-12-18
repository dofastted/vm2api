import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { UserVmRow } from '@/types/panel-users'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  UserVmDirectory,
  UserVmRowsTable,
  VM_CHIP_LIMIT,
} from './user-vm-directory'

const vmTestMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  dialogs: [] as { onOpenChange?: (open: boolean) => void }[],
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: ((init: unknown) => {
      if (!vmTestMock.enabled) return actual.useState(init)
      const i = vmTestMock.cursor++
      if (!(i in vmTestMock.values)) {
        vmTestMock.values[i] =
          typeof init === 'function' ? (init as () => unknown)() : init
      }
      return [
        vmTestMock.values[i],
        (next: unknown) => {
          vmTestMock.values[i] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(vmTestMock.values[i])
              : next
        },
      ]
    }) as typeof actual.useState,
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    params,
  }: {
    children: ReactNode
    params?: { id?: string }
  }) => <a data-vm={params?.id}>{children}</a>,
  getRouteApi: () => ({}),
}))
vi.mock('@/lib/api', () => ({ api: vi.fn() }))
vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: ReactNode }) => <div>{children}</div>
  return {
    ...actual,
    Dialog: ({
      onOpenChange,
      children,
    }: {
      open?: boolean
      onOpenChange?: (open: boolean) => void
      children?: ReactNode
    }) => {
      if (vmTestMock.enabled) vmTestMock.dialogs.push({ onOpenChange })
      return <>{children}</>
    },
    DialogTrigger: ({ children }: { children?: ReactNode }) => <>{children}</>,
    DialogContent: Pass,
    DialogHeader: Pass,
    DialogTitle: Pass,
    DialogDescription: Pass,
  }
})

const vm = (id: string, extra: Record<string, unknown> = {}) => ({
  kind: 'vm' as const,
  id,
  name: id,
  has_token: true,
  schedulable: true,
  ...extra,
})

const rows: UserVmRow[] = [
  {
    user_id: 'u-alice',
    username: 'alice',
    role: 'user',
    enabled: true,
    vm_count: 2,
    vms: [vm('vm-a1'), vm('vm-a2', { schedulable: false })],
  },
  {
    user_id: 'u-carol',
    username: 'carol',
    role: 'user',
    enabled: false,
    vm_count: 0,
    vms: [],
  },
  {
    user_id: 'u-gone',
    username: null,
    missing_user: true,
    vm_count: 1,
    vms: [vm('vm-orphan')],
  },
  {
    user_id: '__platform__',
    username: null,
    platform: true,
    vm_count: 1,
    vms: [{ kind: 'gemini', id: 'env-1', name: 'env-1' }],
  },
]

function render(items: UserVmRow[]) {
  return renderToStaticMarkup(<UserVmRowsTable rows={items} />)
}

describe('user–VM directory rows', () => {
  it('renders exactly one table row per user', () => {
    const html = render(rows)
    expect(html.match(/ data-user-row="/g)?.length).toBe(rows.length)
  })

  it('lists every VM of a user in that user’s row, linked to its detail page', () => {
    const html = render(rows.slice(0, 1))
    expect(html).toContain('data-vm="vm-a1"')
    expect(html).toContain('data-vm="vm-a2"')
    expect(html).toContain('不可调度')
  })

  it('shows users without VMs, missing owners and the platform row', () => {
    const html = render(rows)
    expect(html).toContain('carol')
    expect(html).toContain('无')
    expect(html).toContain('已停用')
    expect(html).toContain('未知用户（u-gone）')
    expect(html).toContain('平台（无归属）')
  })

  it('renders Gemini environments without a VM detail link', () => {
    const html = render(rows.slice(3))
    expect(html).toContain('Gemini')
    expect(html).toContain('<button')
    expect(html).toContain('查看环境 ID')
    expect(html).not.toContain('data-vm="env-1"')
  })

  it('adds region landmark, caption, and scope="col" on directory table headers', () => {
    const html = render(rows.slice(0, 1))
    expect(html).toContain('role="region"')
    expect(html).toContain('tabindex="0"')
    expect(html).toContain('<caption')
    expect(html.match(/scope="col"/g)?.length).toBe(4)
  })

  it('collapses VMs past the chip limit behind a +N toggle', () => {
    const many = Array.from({ length: VM_CHIP_LIMIT + 5 }, (_, i) =>
      vm(`vm-${String(i).padStart(2, '0')}`)
    )
    const html = render([
      {
        user_id: 'u-big',
        username: 'big',
        role: 'user',
        enabled: true,
        vm_count: many.length,
        vms: many,
      },
    ])
    expect(html.match(/data-vm=/g)?.length).toBe(VM_CHIP_LIMIT)
    expect(html).toContain('+5')
    expect(html).toMatch(
      /<button[^>]*aria-label="\+5，展开其余虚拟机"[^>]*>.*<svg/s
    )
  })

  it('adds touch-clickable sibling info buttons on standard VMs, overflow-visible inner table, and focusable wrappers on disabled pagination', () => {
    const html = render(rows.slice(0, 1))
    expect(html).toContain('aria-label="查看 vm-a1 详情与状态"')
    expect(html).toContain('pointer-coarse:after:min-h-11')
    expect(html).toContain('</a><button')
    expect(html).not.toMatch(
      /<a[^>]*data-vm="vm-a1"[^>]*>(?:(?!<\/a>)[\s\S])*<button/
    )
    expect(html).toContain('overflow-visible')
    expect(html).not.toContain('打开虚拟机详情')

    vmTestMock.enabled = true
    vmTestMock.values = []
    try {
      const renderInteractive = (subset: UserVmRow[]) => {
        vmTestMock.cursor = 0
        vmTestMock.dialogs = []
        return render(subset)
      }
      renderInteractive(rows.slice(0, 1))
      vmTestMock.dialogs[0]?.onOpenChange?.(true)
      expect(renderInteractive(rows.slice(0, 1))).toContain('打开虚拟机详情')

      vmTestMock.values = []
      renderInteractive(rows.slice(3))
      vmTestMock.dialogs[0]?.onOpenChange?.(true)
      expect(renderInteractive(rows.slice(3))).toContain('环境 ID：env-1')
    } finally {
      vmTestMock.enabled = false
      vmTestMock.values = []
    }

    const qc = new QueryClient()
    const dirHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <UserVmDirectory page={1} size={20} q='' onChange={() => {}} />
      </QueryClientProvider>
    )
    expect(dirHtml).toMatch(
      /<span[^>]*tabindex="0"[^>]*><button[^>]*disabled=""[^>]*aria-label="上一页"/
    )
    expect(dirHtml).toMatch(
      /<span[^>]*tabindex="0"[^>]*><button[^>]*disabled=""[^>]*aria-label="下一页"/
    )
  })
})
