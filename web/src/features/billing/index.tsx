import { useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import { fmtNum, fmtUsd } from '@/lib/format'
import { useVmIndex } from '@/hooks/use-vm-index'
import { Button } from '@/components/ui/button'
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { EmptyState } from '@/components/empty-state'
import { PageHeader } from '@/components/page-header'
import { TableSkeleton } from '@/components/page-skeletons'
import { SlotIdentity } from '@/components/platform-chip'
import { QueryGate } from '@/components/query-gate'
import { StatCard } from '@/components/stat-card'
import { meQueryOptions } from '@/features/auth/queries'
import { billingQueryOptions } from '@/features/billing/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { CragShopLink } from '@/features/vm/crag-license-editor'
import { geminiSlot } from '@/features/vm/gemini-slot'
import { type BillingPlatform, emptyTotals, splitBilling } from './split'

type PlatformFilter = 'all' | 'other' | BillingPlatform

export function BillingPage() {
  const [groupBy, setGroupBy] = useState<'vm' | 'key'>('vm')
  const [platform, setPlatform] = useState<PlatformFilter>('all')
  const q = useQuery(billingQueryOptions(groupBy))
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin' || me.data?.role === 'super'
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: isAdmin,
    retry: false,
  })
  const { vms: baseVms } = useVmIndex()
  const vms = useMemo(() => {
    const envs =
      gemini.data?.available && Array.isArray(gemini.data?.environments)
        ? gemini.data.environments
        : []
    if (!envs.length) return baseVms
    const map = new Map(baseVms instanceof Map ? baseVms : [])
    for (const env of envs) {
      const slot = geminiSlot(env, gemini.data)
      map.set(slot.id, slot)
      map.set(`gemini:${slot.id}`, slot)
    }
    return map
  }, [baseVms, gemini.data])
  const items = useMemo(() => q.data?.items || [], [q.data?.items])

  const split = useMemo(
    () => splitBilling(items, groupBy, vms),
    [groupBy, items, vms]
  )

  const visible = split.rows.filter((item) => {
    if (groupBy !== 'vm' || platform === 'all') return true
    return (item.kind ?? 'other') === platform
  })
  const totals =
    groupBy === 'vm' && platform !== 'all'
      ? platform === 'codex'
        ? split.gpt
        : platform === 'gemini'
          ? split.gemini
          : platform === 'other'
            ? split.other
            : split.claude
      : q.data?.totals || emptyTotals()

  return (
    <PageHeader
      title={VIEW_TITLES.billing}
      description='当前日志保留窗口内的请求、成功、失败和费用。保留时间在设置的日志保留页调整。'
      extra={
        <div className='flex flex-wrap items-center gap-2'>
          <CragShopLink />
          <div
            role='group'
            aria-label='统计分组'
            className='flex flex-wrap gap-1.5'
          >
            <Button
              size='sm'
              variant={groupBy === 'vm' ? 'default' : 'outline'}
              aria-pressed={groupBy === 'vm'}
              onClick={() => setGroupBy('vm')}
            >
              按虚拟机
            </Button>
            <Button
              size='sm'
              variant={groupBy === 'key' ? 'default' : 'outline'}
              aria-pressed={groupBy === 'key'}
              onClick={() => {
                setGroupBy('key')
                setPlatform('all')
              }}
            >
              按密钥
            </Button>
          </div>
          {groupBy === 'vm' ? (
            <div
              role='group'
              aria-label='平台筛选'
              className='flex flex-wrap gap-1.5'
            >
              {(
                [
                  ['all', '全部'],
                  ['claude', 'Claude'],
                  ['codex', 'GPT'],
                  ['gemini', 'Gemini'],
                  ['other', 'API / 其他'],
                ] as const
              ).map(([value, label]) => {
                const active = platform === value
                return (
                  <Button
                    key={value}
                    size='sm'
                    variant={active ? 'secondary' : 'outline'}
                    aria-pressed={active}
                    className={
                      active
                        ? 'border border-primary/40 bg-primary/10 text-primary hover:bg-primary/15'
                        : undefined
                    }
                    onClick={() => setPlatform(value)}
                  >
                    {label}
                  </Button>
                )
              })}
            </div>
          ) : null}
        </div>
      }
    >
      <QueryGate
        loading={q.isLoading}
        error={q.error}
        skeleton={<TableSkeleton rows={8} columns={6} />}
      >
        <section aria-label='当前筛选汇总'>
          <h2 className='mb-2 text-sm font-medium'>当前筛选汇总</h2>
          <div className='mb-4 grid grid-cols-2 gap-3 xl:grid-cols-4 max-sm:[&_[data-slot=card-content]]:px-4'>
            <StatCard label='请求' value={fmtNum(totals.requests || 0)} />
            <StatCard label='成功' value={fmtNum(totals.ok || 0)} />
            <StatCard label='失败' value={fmtNum(totals.fail || 0)} />
            <StatCard label='费用' value={fmtUsd(totals.cost_usd || 0)} />
          </div>
        </section>
        {groupBy === 'vm' ? (
          <section className='mb-4' aria-label='平台费用对比'>
            <h2 className='mb-2 text-sm font-medium'>
              平台费用对比（不受平台筛选影响）
            </h2>
            <div className='grid grid-cols-2 gap-3 xl:grid-cols-4 max-sm:[&_[data-slot=card-content]]:px-4'>
              <StatCard
                label='Claude 费用'
                value={fmtUsd(split.claude.cost_usd)}
                hint={`${fmtNum(split.claude.requests)} 请求`}
              />
              <StatCard
                label='GPT 费用'
                value={fmtUsd(split.gpt.cost_usd)}
                hint={`${fmtNum(split.gpt.requests)} 请求`}
              />
              <StatCard
                label='Gemini 费用'
                value={fmtUsd(split.gemini.cost_usd)}
                hint={`${fmtNum(split.gemini.requests)} 请求`}
              />
              <StatCard
                label='API / 其他费用'
                value={fmtUsd(split.other.cost_usd)}
                hint={`${fmtNum(split.other.requests)} 请求，含未识别槽位`}
              />
            </div>
          </section>
        ) : null}
        {visible.length === 0 ? (
          <EmptyState
            reason={
              groupBy === 'vm' && platform !== 'all'
                ? '当前筛选未显示计费明细'
                : '暂无计费数据'
            }
          />
        ) : (
          <>
            <ul
              aria-label={
                groupBy === 'vm' ? '按虚拟机计费明细' : '按密钥计费明细'
              }
              className='space-y-2 md:hidden'
            >
              {visible.map((item, index) => {
                const id =
                  groupBy === 'vm' ? item.row.vm_id : item.row.api_key_id
                return (
                  <li
                    key={`${id || 'none'}-${index}`}
                    className='space-y-2 rounded-lg border bg-card p-3 text-sm'
                  >
                    <div className='flex items-center justify-between gap-2'>
                      <span className='min-w-0 font-medium'>
                        {groupBy === 'vm' && id ? (
                          item.kind === 'gemini' || id.startsWith('gemini:') ? (
                            <Link
                              to='/vm'
                              className='m-tap -my-2.5 min-w-0 hover:underline'
                            >
                              <SlotIdentity vm={item.vm} vmId={id} />
                            </Link>
                          ) : (
                            <Link
                              to='/vm/$id'
                              params={{ id }}
                              className='m-tap -my-2.5 min-w-0 hover:underline'
                            >
                              <SlotIdentity vm={item.vm} vmId={id} />
                            </Link>
                          )
                        ) : (
                          id || '—'
                        )}
                      </span>
                      <span className='shrink-0 font-semibold tabular-nums'>
                        {fmtUsd(item.row.cost_usd)}
                      </span>
                    </div>
                    <dl className='grid grid-cols-3 gap-x-3 gap-y-1.5 text-xs tabular-nums'>
                      <div>
                        <dt className='text-muted-foreground'>请求</dt>
                        <dd>{fmtNum(item.row.requests)}</dd>
                      </div>
                      <div>
                        <dt className='text-muted-foreground'>成功 / 失败</dt>
                        <dd>
                          {fmtNum(item.row.ok)} / {fmtNum(item.row.fail)}
                        </dd>
                      </div>
                      <div>
                        <dt className='text-muted-foreground'>输入 / 输出</dt>
                        <dd>
                          {fmtNum(item.row.tokens_in)} /{' '}
                          {fmtNum(item.row.tokens_out)}
                        </dd>
                      </div>
                    </dl>
                  </li>
                )
              })}
            </ul>
            <div className='hidden md:block'>
              <Table>
                <TableCaption className='sr-only'>
                  {groupBy === 'vm' ? '按虚拟机计费明细' : '按密钥计费明细'}
                </TableCaption>
                <TableHeader>
                  <TableRow>
                    <TableHead scope='col'>
                      {groupBy === 'vm' ? '账号' : '密钥'}
                    </TableHead>
                    <TableHead scope='col'>请求</TableHead>
                    <TableHead scope='col'>成功</TableHead>
                    <TableHead scope='col'>失败</TableHead>
                    <TableHead scope='col'>输入 token</TableHead>
                    <TableHead scope='col'>输出 token</TableHead>
                    <TableHead scope='col'>费用</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {visible.map((item, index) => {
                    const id =
                      groupBy === 'vm' ? item.row.vm_id : item.row.api_key_id
                    return (
                      <TableRow key={`${id || 'none'}-${index}`}>
                        <TableCell>
                          {groupBy === 'vm' && id ? (
                            item.kind === 'gemini' ||
                            id.startsWith('gemini:') ? (
                              <Link
                                to='/vm'
                                className='inline-flex min-w-0 hover:underline'
                              >
                                <SlotIdentity vm={item.vm} vmId={id} />
                              </Link>
                            ) : (
                              <Link
                                to='/vm/$id'
                                params={{ id }}
                                className='inline-flex min-w-0 hover:underline'
                              >
                                <SlotIdentity vm={item.vm} vmId={id} />
                              </Link>
                            )
                          ) : (
                            id || '—'
                          )}
                        </TableCell>
                        <TableCell>{fmtNum(item.row.requests)}</TableCell>
                        <TableCell>{fmtNum(item.row.ok)}</TableCell>
                        <TableCell>{fmtNum(item.row.fail)}</TableCell>
                        <TableCell>{fmtNum(item.row.tokens_in)}</TableCell>
                        <TableCell>{fmtNum(item.row.tokens_out)}</TableCell>
                        <TableCell>{fmtUsd(item.row.cost_usd)}</TableCell>
                      </TableRow>
                    )
                  })}
                </TableBody>
              </Table>
            </div>
          </>
        )}
      </QueryGate>
    </PageHeader>
  )
}
