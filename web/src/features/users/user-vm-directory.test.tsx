import type { ReactNode } from 'react'
import type { UserVmRow } from '@/types/panel-users'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { UserVmRowsTable, VM_CHIP_LIMIT } from './user-vm-directory'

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
  })
})
