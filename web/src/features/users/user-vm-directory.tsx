import { useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { PanelRole } from '@/types/panel-auth'
import type { UserVmEntry, UserVmRow } from '@/types/panel-users'
import type { Vm } from '@/types/panel-vm'
import {
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Info,
  Search,
} from 'lucide-react'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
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
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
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
}

function vmState(vm: UserVmEntry): { dot: string; label: string } {
  if (!vm.has_token) return { dot: 'bg-muted-foreground/40', label: '无凭证' }
  if (vm.schedulable === false)
    return { dot: 'bg-amber-500', label: '不可调度' }
  return { dot: 'bg-emerald-500', label: '可调度' }
}

function VmChip({ vm }: { vm: UserVmEntry }) {
  const [infoOpen, setInfoOpen] = useState(false)

  if (vm.kind === 'gemini') {
    const label = vm.name || vm.id
    return (
      <Dialog open={infoOpen} onOpenChange={setInfoOpen}>
        <DialogTrigger asChild>
          <button
            type='button'
            aria-expanded={infoOpen}
            aria-label={`Gemini ${label}，查看环境 ID`}
            className='relative inline-flex min-h-6 cursor-pointer items-center gap-1.5 rounded-md border px-1.5 py-0.5 text-xs hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
          >
            <span className='rounded bg-muted px-1 text-[10px] font-semibold text-muted-foreground'>
              Gemini
            </span>
            <span>{label}</span>
          </button>
        </DialogTrigger>
        {infoOpen ? (
          <DialogContent className='sm:max-w-xs'>
            <DialogHeader>
              <DialogTitle className='text-base'>{label}</DialogTitle>
              <DialogDescription>Gemini 环境标识</DialogDescription>
            </DialogHeader>
            <p className='font-mono text-xs break-all text-muted-foreground'>
              环境 ID：{vm.id}
            </p>
          </DialogContent>
        ) : null}
      </Dialog>
    )
  }
  const tier = tierVisual(vm as unknown as Vm)
  const state = vmState(vm)
  const label = vm.name || vm.id
  const tip = [vm.email, tier.key !== 'none' ? tier.label : null, state.label]
    .filter(Boolean)
    .join(' · ')
  return (
    <span className='inline-flex items-center rounded-md border text-xs'>
      <Tooltip>
        <TooltipTrigger asChild>
          <Link
            to='/vm/$id'
            params={{ id: vm.id }}
            className='relative inline-flex min-h-6 items-center gap-1.5 rounded-l-md px-1.5 py-0.5 hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
          >
            <span
              aria-hidden='true'
              className={cn('size-1.5 shrink-0 rounded-full', state.dot)}
            />
            <span>{label}</span>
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
            <span className='sr-only'>
              {state.label}
              {vm.email ? ` · ${vm.email}` : ''}
            </span>
          </Link>
        </TooltipTrigger>
        <TooltipContent>{tip}</TooltipContent>
      </Tooltip>
      <Dialog open={infoOpen} onOpenChange={setInfoOpen}>
        <DialogTrigger asChild>
          <button
            type='button'
            aria-expanded={infoOpen}
            aria-label={`查看 ${label} 详情与状态`}
            className='relative inline-flex min-h-6 min-w-6 cursor-pointer items-center justify-center rounded-r-md border-l px-1 text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
          >
            <Info className='size-3' aria-hidden='true' />
          </button>
        </DialogTrigger>
        {infoOpen ? (
          <DialogContent className='sm:max-w-xs'>
            <DialogHeader>
              <DialogTitle className='text-base'>{label}</DialogTitle>
              <DialogDescription>
                {[tier.key !== 'none' ? tier.label : null, state.label]
                  .filter(Boolean)
                  .join(' · ') || '—'}
              </DialogDescription>
            </DialogHeader>
            <div className='space-y-2 text-xs'>
              {vm.email ? (
                <p className='font-mono break-all text-muted-foreground'>
                  {vm.email}
                </p>
              ) : null}
              <Link
                to='/vm/$id'
                params={{ id: vm.id }}
                className='inline-block text-primary underline underline-offset-4'
              >
                打开虚拟机详情
              </Link>
            </div>
          </DialogContent>
        ) : null}
      </Dialog>
    </span>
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
          className='relative h-6 gap-0.5 px-1.5 text-xs pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
          aria-label={`+${hidden}，展开其余虚拟机`}
          onClick={() => setExpanded(true)}
        >
          <span>+{hidden}</span>
          <ChevronDown className='size-3' aria-hidden='true' />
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
    <div
      tabIndex={0}
      role='region'
      aria-label='用户与虚拟机列表'
      className='overflow-x-auto rounded-md border focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none [&_[data-slot=table-container]]:overflow-visible'
    >
      <Table>
        <caption className='sr-only'>用户与虚拟机列表</caption>
        <TableHeader>
          <TableRow>
            <TableHead scope='col' className='w-40'>
              用户
            </TableHead>
            <TableHead scope='col' className='w-32'>
              角色 / 状态
            </TableHead>
            <TableHead scope='col' className='w-24 text-end'>
              虚拟机数
            </TableHead>
            <TableHead scope='col'>虚拟机</TableHead>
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
        <search className='relative w-full max-w-xs'>
          <Search
            aria-hidden='true'
            className='absolute top-1/2 left-2 size-4 -translate-y-1/2 text-muted-foreground'
          />
          <Input
            type='search'
            autoCorrect='off'
            autoCapitalize='none'
            spellCheck={false}
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder='搜索用户名、虚拟机名或邮箱'
            aria-label='搜索用户与虚拟机'
            className='pl-8'
          />
        </search>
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
        <Tooltip>
          <TooltipTrigger asChild>
            <span
              tabIndex={page <= 1 ? 0 : undefined}
              className={cn('inline-flex', page <= 1 && 'cursor-not-allowed')}
            >
              <Button
                type='button'
                variant='outline'
                size='icon'
                className='size-8'
                aria-label='上一页'
                disabled={page <= 1}
                onClick={() => onChange({ page: page - 1 })}
              >
                <ChevronLeft aria-hidden='true' />
              </Button>
            </span>
          </TooltipTrigger>
          <TooltipContent>
            {page <= 1 ? '上一页（已是第一页）' : '上一页'}
          </TooltipContent>
        </Tooltip>
        <Tooltip>
          <TooltipTrigger asChild>
            <span
              tabIndex={page >= pages ? 0 : undefined}
              className={cn(
                'inline-flex',
                page >= pages && 'cursor-not-allowed'
              )}
            >
              <Button
                type='button'
                variant='outline'
                size='icon'
                className='size-8'
                aria-label='下一页'
                disabled={page >= pages}
                onClick={() => onChange({ page: page + 1 })}
              >
                <ChevronRight aria-hidden='true' />
              </Button>
            </span>
          </TooltipTrigger>
          <TooltipContent>
            {page >= pages ? '下一页（已是最后一页）' : '下一页'}
          </TooltipContent>
        </Tooltip>
      </div>
    </div>
  )
}
