import { useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { PanelRole } from '@/types/panel-auth'
import type { UserVmEntry, UserVmRow } from '@/types/panel-users'
import type { Vm } from '@/types/panel-vm'
import { ChevronLeft, ChevronRight, Search } from 'lucide-react'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { TableSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { userVmDirectoryQueryOptions } from '@/features/users/queries'
import { USER_VM_PAGE_SIZES } from '@/features/users/user-vm-search'

/** VMs shown before a row collapses the rest behind `+N`. */
export const VM_CHIP_LIMIT = 20

const ROLE_LABELS: Record<PanelRole, string> = {
  admin: '管理员',
  super: '运维',
  user: '租户',
  gemini_viewer: 'Gemini 只读客户',
}

function vmState(vm: UserVmEntry): { dot: string; label: string } {
  if (!vm.has_token) return { dot: 'bg-muted-foreground/40', label: '无凭证' }
  if (vm.schedulable === false)
    return { dot: 'bg-amber-500', label: '不可调度' }
  return { dot: 'bg-emerald-500', label: '可调度' }
}

function VmChip({ vm }: { vm: UserVmEntry }) {
  if (vm.kind === 'gemini') {
    return (
      <span
        title={`Gemini 环境 ${vm.id}`}
        className='inline-flex items-center gap-1.5 rounded-md border px-1.5 py-0.5 text-xs'
      >
        <span className='rounded bg-muted px-1 text-[10px] font-semibold text-muted-foreground'>
          Gemini
        </span>
        {vm.name || vm.id}
      </span>
    )
  }
  const tier = tierVisual(vm as unknown as Vm)
  const state = vmState(vm)
  const title = [vm.email, tier.key !== 'none' ? tier.label : null, state.label]
    .filter(Boolean)
    .join(' · ')
  return (
    <Link
      to='/vm/$id'
      params={{ id: vm.id }}
      title={title}
      className='inline-flex items-center gap-1.5 rounded-md border px-1.5 py-0.5 text-xs hover:bg-muted'
    >
      <span
        aria-hidden='true'
        className={cn('size-1.5 shrink-0 rounded-full', state.dot)}
      />
      <span>{vm.name || vm.id}</span>
      {tier.key !== 'none' ? (
        <span
          className={cn(
            'rounded px-1 text-[10px] leading-4 font-semibold',
            tier.badge
          )}
        >
          {tier.label}
        </span>
      ) : null}
      <span className='sr-only'>{state.label}</span>
    </Link>
  )
}

function VmChips({ vms }: { vms: UserVmEntry[] }) {
  const [expanded, setExpanded] = useState(false)
  if (!vms.length) return <span className='text-muted-foreground'>无</span>
  const shown = expanded ? vms : vms.slice(0, VM_CHIP_LIMIT)
  const hidden = vms.length - shown.length
  return (
    <div className='flex flex-wrap items-center gap-1'>
      {shown.map((vm) => (
        <VmChip key={`${vm.kind}:${vm.id}`} vm={vm} />
      ))}
      {hidden > 0 ? (
        <Button
          type='button'
          variant='ghost'
          size='sm'
          className='h-6 px-1.5 text-xs'
          onClick={() => setExpanded(true)}
        >
          +{hidden}
        </Button>
      ) : null}
    </div>
  )
}

function UserCell({ row }: { row: UserVmRow }) {
  if (row.platform) return <span className='font-medium'>平台（无归属）</span>
  if (row.missing_user) {
    return (
      <span className='text-muted-foreground'>未知用户（{row.user_id}）</span>
    )
  }
  return <span className='font-medium'>{row.username}</span>
}

function RoleCell({ row }: { row: UserVmRow }) {
  if (row.platform || row.missing_user || !row.role) {
    return <span className='text-muted-foreground'>—</span>
  }
  return (
    <div className='flex items-center gap-1.5'>
      <span>{ROLE_LABELS[row.role] ?? row.role}</span>
      {row.enabled === false ? <Badge variant='secondary'>已停用</Badge> : null}
    </div>
  )
}

/** One row per user; that user's VMs sit side by side in the last cell. */
export function UserVmRowsTable({ rows }: { rows: UserVmRow[] }) {
  return (
    <div className='overflow-x-auto rounded-md border'>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead className='w-40'>用户</TableHead>
            <TableHead className='w-32'>角色 / 状态</TableHead>
            <TableHead className='w-24 text-end'>虚拟机数</TableHead>
            <TableHead>虚拟机</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.length ? (
            rows.map((row) => (
              <TableRow key={row.user_id} data-user-row={row.user_id}>
                <TableCell className='align-top'>
                  <UserCell row={row} />
                </TableCell>
                <TableCell className='align-top'>
                  <RoleCell row={row} />
                </TableCell>
                <TableCell className='text-end align-top tabular-nums'>
                  {row.vm_count}
                </TableCell>
                <TableCell className='align-top'>
                  <VmChips vms={row.vms} />
                </TableCell>
              </TableRow>
            ))
          ) : (
            <TableRow>
              <TableCell
                colSpan={4}
                className='text-center text-muted-foreground'
              >
                没有匹配的用户
              </TableCell>
            </TableRow>
          )}
        </TableBody>
      </Table>
    </div>
  )
}

const SEARCH_DEBOUNCE_MS = 300

export function UserVmDirectory({
  page,
  size,
  q,
  onChange,
}: {
  page: number
  size: number
  q: string
  onChange: (next: { page?: number; size?: number; q?: string }) => void
}) {
  const query = useQuery(userVmDirectoryQueryOptions({ page, size, q }))
  const [text, setText] = useState(q)
  useEffect(() => setText(q), [q])
  useEffect(() => {
    if (text.trim() === q) return
    const timer = setTimeout(
      () => onChange({ q: text.trim(), page: 1 }),
      SEARCH_DEBOUNCE_MS
    )
    return () => clearTimeout(timer)
  }, [text, q, onChange])

  const data = query.data
  const total = data?.total ?? 0
  const pages = Math.max(1, Math.ceil(total / size))

  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center gap-2'>
        <div className='relative w-full max-w-xs'>
          <Search className='absolute top-1/2 left-2 size-4 -translate-y-1/2 text-muted-foreground' />
          <Input
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder='搜索用户名、虚拟机名或邮箱'
            aria-label='搜索用户与虚拟机'
            className='pl-8'
          />
        </div>
        <span className='text-sm text-muted-foreground tabular-nums'>
          共 {total} 个用户 · {data?.total_vms ?? 0} 台虚拟机
        </span>
      </div>
      <QueryGate
        loading={query.isLoading}
        error={query.error}
        skeleton={<TableSkeleton rows={8} columns={4} />}
      >
        <UserVmRowsTable rows={data?.items || []} />
      </QueryGate>
      <div className='flex flex-wrap items-center justify-end gap-2 text-sm'>
        <span className='text-muted-foreground'>每页</span>
        <Select
          value={String(size)}
          onValueChange={(v) => onChange({ size: Number(v), page: 1 })}
        >
          <SelectTrigger className='h-8 w-20' aria-label='每页用户数'>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {USER_VM_PAGE_SIZES.map((n) => (
              <SelectItem key={n} value={String(n)}>
                {n}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <span className='tabular-nums'>
          第 {Math.min(page, pages)} / {pages} 页
        </span>
        <Button
          variant='outline'
          size='icon'
          className='size-8'
          aria-label='上一页'
          disabled={page <= 1}
          onClick={() => onChange({ page: page - 1 })}
        >
          <ChevronLeft />
        </Button>
        <Button
          variant='outline'
          size='icon'
          className='size-8'
          aria-label='下一页'
          disabled={page >= pages}
          onClick={() => onChange({ page: page + 1 })}
        >
          <ChevronRight />
        </Button>
      </div>
    </div>
  )
}
