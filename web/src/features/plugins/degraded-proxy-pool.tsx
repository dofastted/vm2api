import { memo, useCallback, useDeferredValue, useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { VmProxySnap } from '@/types/panel-vm'
import { AlertTriangle, Import, ListChecks, X } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import {
  partitionProxyBatchTargets,
  type ProxyBatchProgress,
  runProxyBatchOperation,
  summarizeProxyBatchOutcomes,
} from '@/features/proxies/proxy-batch-model'
import type { ProxyScheme } from '@/features/proxies/proxy-scheme'
import { ProxySchemeToggle } from '@/features/proxies/proxy-scheme-toggle'
import {
  proxyBindLimit,
  proxyBoundIds,
  proxyLabel,
} from '@/features/proxies/proxy-sort'
import {
  proxyFieldClass,
  proxyLatencyTone,
  proxyStatusTone,
} from '@/features/proxies/proxy-tone'
import {
  proxiesQueryOptions,
  useRefreshProxies,
} from '@/features/proxies/queries'
import {
  type DegradedPoolChange,
  canSwitchTo,
  changeDegradedPool,
  degradedPoolChange,
  degradedPoolEntries,
  degradedPoolIds,
  importOutcome,
  importProbeTargets,
  importToDegradedPool,
  leavesNoneToAssign,
  poolBindLimit,
  poolErrorText,
  searchPoolChoices,
  setAllChecked,
} from './degraded-pool'

/** 状态、延迟、已绑/上限，名单和选择框共用。 */
function ProxyFacts({ proxy, limit }: { proxy: VmProxySnap; limit: number }) {
  const tone = proxyStatusTone(proxy)
  return (
    <span className='flex shrink-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-xs tabular-nums'>
      <StatusMark
        tone={tone.key === 'unknown' ? { ...tone, text: '待探测' } : tone}
      />
      <span className={proxyFieldClass(proxyLatencyTone(proxy))}>
        {proxy.latency_ms != null ? `${proxy.latency_ms}ms` : '—'}
      </span>
      <span className='text-muted-foreground'>
        已绑 {proxyBoundIds(proxy).length}/{proxyBindLimit(proxy, limit)}
      </span>
    </span>
  )
}

const ChoiceRow = memo(function ChoiceRow({
  proxy,
  limit,
  checked,
  onToggle,
}: {
  proxy: VmProxySnap
  limit: number
  checked: boolean
  onToggle: (proxy: VmProxySnap, checked: boolean) => void
}) {
  return (
    <li>
      <label className='flex min-h-11 cursor-pointer items-center gap-3 px-3 py-2 hover:bg-muted/50'>
        <Checkbox
          checked={checked}
          onCheckedChange={(next) => onToggle(proxy, next === true)}
        />
        <span className='flex min-w-0 flex-1 flex-col gap-1 sm:flex-row sm:items-center sm:justify-between sm:gap-3'>
          <span className='field-host min-w-0 text-xs break-all'>
            {proxyLabel(proxy)}
          </span>
          <ProxyFacts proxy={proxy} limit={limit} />
        </span>
      </label>
    </li>
  )
})

function PickerForm({
  proxies,
  listed,
  limit,
  saving,
  onSave,
}: {
  proxies: VmProxySnap[]
  listed: string[]
  limit: number
  saving: boolean
  onSave: (change: DegradedPoolChange) => void
}) {
  // 打开时的名单；保存只提交相对它的增减。
  const [initial] = useState(() => new Set(listed))
  const [selected, setSelected] = useState<ReadonlySet<string>>(initial)
  const [search, setSearch] = useState('')
  const query = useDeferredValue(search)
  const rows = useMemo(
    () => searchPoolChoices(proxies, query),
    [proxies, query]
  )
  const allChecked =
    rows.length > 0 && rows.every((p) => selected.has(p.id || ''))
  const toggle = useCallback((proxy: VmProxySnap, checked: boolean) => {
    setSelected((cur) => setAllChecked(cur, [proxy], checked))
  }, [])
  const { add, remove } = degradedPoolChange(initial, selected, proxies)
  const noneLeft = leavesNoneToAssign(proxies, initial, selected, limit)

  return (
    <>
      <div className='flex flex-col gap-2 sm:flex-row sm:items-center'>
        <Input
          type='search'
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          placeholder='搜索地址或名称'
          aria-label='搜索代理节点'
        />
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={rows.length === 0 || query !== search}
          onClick={() =>
            setSelected((cur) => setAllChecked(cur, rows, !allChecked))
          }
        >
          {allChecked ? '取消' : '勾选'}全部 {rows.length} 个
          {query.trim() ? '搜索结果' : '节点'}
        </Button>
      </div>
      {rows.length ? (
        <ul className='max-h-[50dvh] divide-y overflow-y-auto overscroll-contain rounded-lg border'>
          {rows.map((proxy) => (
            <ChoiceRow
              key={proxy.id}
              proxy={proxy}
              limit={limit}
              checked={selected.has(proxy.id || '')}
              onToggle={toggle}
            />
          ))}
        </ul>
      ) : (
        <p className='rounded-lg border px-3 py-6 text-center text-sm text-muted-foreground'>
          {query.trim() ? '没有匹配的节点。' : '代理池里还没有可选的节点。'}
        </p>
      )}
      {noneLeft ? (
        <p
          role='alert'
          className='flex items-start gap-2 rounded-lg bg-caution-1 px-3 py-2 text-xs text-caution-5'
        >
          <AlertTriangle
            aria-hidden='true'
            className='mt-0.5 size-3.5 shrink-0'
          />
          保存后，名单外没有能自动分配的代理节点。新账号会分不到代理，或只能用本地代理。
        </p>
      ) : null}
      <DialogFooter className='items-center'>
        <span className='text-xs text-muted-foreground tabular-nums'>
          新加入 {add.length} 个，移除 {remove.length} 个
        </span>
        <Button
          type='button'
          size='sm'
          loading={saving}
          disabled={saving || add.length + remove.length === 0}
          onClick={() => onSave({ add, remove })}
        >
          {noneLeft ? '仍然保存' : '保存名单'}
        </Button>
      </DialogFooter>
    </>
  )
}

function ImportForm({
  importing,
  failed,
  onImport,
}: {
  importing: boolean
  /** 上次导入里无法识别的行数。 */
  failed: number
  onImport: (text: string, scheme: ProxyScheme) => void
}) {
  const [text, setText] = useState('')
  const [scheme, setScheme] = useState<ProxyScheme>('socks5')
  return (
    <>
      <div className='flex flex-wrap items-center gap-2'>
        <span className='text-xs text-muted-foreground'>
          没写前缀的按哪种算
        </span>
        <ProxySchemeToggle
          value={scheme}
          onChange={setScheme}
          disabled={importing}
          label='没写协议前缀的行按这个算'
        />
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor='degraded-pool-import'>代理列表，每行一个</Label>
        <Textarea
          id='degraded-pool-import'
          value={text}
          onChange={(e) => setText(e.target.value)}
          rows={8}
          spellCheck={false}
          autoComplete='off'
          placeholder={
            'host:port\nuser:pass@host:port\nhost:port:user:pass\n[2001:db8::1]:1080'
          }
          className='field-host min-h-40 resize-y text-xs leading-relaxed'
        />
        <p className='text-[11px] text-muted-foreground'>
          IPv6 地址要加方括号，写成 [地址]:端口，例如
          [2001:db8::1]:1080。代理池里已有的节点不会重复添加，会直接加入名单。
        </p>
        {failed ? (
          <p role='alert' className='text-xs text-caution-5'>
            {`有 ${failed} 行无法识别（# 开头的注释行也算），没有导入，其余的已处理。原文还在上面，改好后可以整段再导入一次。`}
          </p>
        ) : null}
      </div>
      <DialogFooter>
        <Button
          type='button'
          size='sm'
          loading={importing}
          disabled={importing || !text.trim()}
          onClick={() => onImport(text, scheme)}
        >
          导入并加入名单
        </Button>
      </DialogFooter>
    </>
  )
}

/** 降级检测的专属代理池：改动即时保存，不跟随下方的「保存配置」。 */
export function DegradedProxyPool() {
  const pool = useQuery(proxiesQueryOptions())
  const qc = useQueryClient()
  const refresh = useRefreshProxies()
  const [dialog, setDialog] = useState<'pick' | 'import' | null>(null)
  // 每批导入各探测各的；探测期间可以继续改名单或再导入。
  const [probes, setProbes] = useState<ReadonlyMap<symbol, ProxyBatchProgress>>(
    new Map()
  )
  const probeNodes = async (targets: VmProxySnap[]) => {
    const batch = Symbol('probe')
    const done = await runProxyBatchOperation({
      action: 'probe',
      targets,
      onProgress: (p) => setProbes((cur) => new Map(cur).set(batch, p)),
    })
    setProbes((cur) => new Map([...cur].filter(([key]) => key !== batch)))
    const { succeeded, failed } = summarizeProxyBatchOutcomes(done.outcomes)
    toast.info(`节点探测完成：${succeeded} 个正常，${failed} 个失败`)
    await refresh()
  }

  const change = useMutation({
    mutationFn: changeDegradedPool,
    onSuccess: async () => {
      setDialog(null)
      toast.success('专属代理池已更新')
      await refresh()
    },
    onError: async (error: Error) => {
      toast.error(poolErrorText('保存名单', error, pool.data?.proxies ?? []))
      await refresh()
    },
  })

  const importNodes = useMutation({
    mutationFn: (v: { text: string; scheme: ProxyScheme }) =>
      importToDegradedPool(v.text, v.scheme),
    onSuccess: async (data) => {
      const { done, summary } = importOutcome(data)
      if (done) {
        setDialog(null)
        toast.success(summary)
      } else toast.warning(summary)
      await refresh()
      const latest = qc.getQueryData(proxiesQueryOptions().queryKey)
      const { eligible } = partitionProxyBatchTargets(
        'probe',
        importProbeTargets(data, latest?.proxies ?? [])
      )
      if (eligible.length) void probeNodes(eligible)
    },
    onError: async (error: Error) => {
      toast.error(poolErrorText('导入', error, pool.data?.proxies ?? []))
      await refresh()
    },
  })

  const entries = degradedPoolEntries(pool.data)
  const limit = poolBindLimit(pool.data)
  const noneUsable =
    entries.length > 0 && !entries.some((e) => canSwitchTo(e.proxy, limit))
  const ipv6Off = entries.some(
    (e) => e.proxy?.blocked_reason === 'ipv6_disabled'
  )
  const busy = change.isPending || importNodes.isPending
  const running = [...probes.values()]
  const total = (key: 'completed' | 'total') =>
    running.reduce((sum, p) => sum + p[key], 0)

  return (
    <section
      aria-labelledby='degraded-pool-title'
      className='space-y-3 rounded-lg border px-3 py-2.5'
    >
      <div className='flex flex-col gap-2 sm:flex-row sm:items-start sm:justify-between'>
        <div className='space-y-0.5'>
          <h3 id='degraded-pool-title' className='text-sm font-medium'>
            专属代理池
          </h3>
          <p className='text-xs text-muted-foreground'>
            自动切换代理时只换到这里的节点，探测仍走账号当前的代理。名单里的节点不再自动分配给新账号，仍可手动绑定。改动立即生效，不用点「保存配置」。
          </p>
        </div>
        <div className='flex shrink-0 flex-wrap gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={!pool.data || busy}
            onClick={() => setDialog('pick')}
          >
            <ListChecks aria-hidden='true' />
            从代理池选择
          </Button>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={!pool.data || busy}
            onClick={() => {
              importNodes.reset()
              setDialog('import')
            }}
          >
            <Import aria-hidden='true' />
            导入新节点
          </Button>
        </div>
      </div>

      {!pool.data ? (
        <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
          {pool.isError ? (
            <>
              代理池读取失败：{pool.error.message}
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={() => void pool.refetch()}
              >
                重新读取
              </Button>
            </>
          ) : (
            '正在读取代理池…'
          )}
        </div>
      ) : entries.length === 0 ? (
        <p className='text-xs text-muted-foreground'>未设置，使用整个代理池</p>
      ) : (
        <>
          {noneUsable ? (
            <p
              role='alert'
              className='flex items-start gap-2 rounded-lg bg-caution-1 px-3 py-2 text-xs text-caution-5'
            >
              <AlertTriangle
                aria-hidden='true'
                className='mt-0.5 size-3.5 shrink-0'
              />
              名单里的节点现在都不能用。账号达到阈值时不会换代理，也不会改用整个代理池。
            </p>
          ) : null}
          {ipv6Off ? (
            <p className='text-xs text-muted-foreground'>
              标着「IPv6 已关闭」的节点不会被选中，到{' '}
              <Link
                to='/settings/$tab'
                params={{ tab: 'socks5' }}
                className='underline underline-offset-2'
              >
                设置 → SOCKS5
              </Link>{' '}
              打开「允许 IPv6」后才能用。
            </p>
          ) : null}
          <p className='text-xs text-muted-foreground tabular-nums'>
            已选 {entries.length} 个节点
          </p>
          <ul className='max-h-80 divide-y overflow-y-auto rounded-lg border'>
            {entries.map(({ id, proxy }) => (
              <li
                key={id}
                data-degraded-pool-row={id}
                className='flex items-center gap-2 py-1.5 ps-3 pe-1.5'
              >
                <div className='flex min-w-0 flex-1 flex-col gap-1 sm:flex-row sm:items-center sm:justify-between sm:gap-3'>
                  <span
                    className={cn(
                      'field-host min-w-0 text-xs break-all',
                      !proxy && 'text-muted-foreground'
                    )}
                  >
                    {proxy ? proxyLabel(proxy) : id}
                  </span>
                  {proxy ? (
                    <ProxyFacts proxy={proxy} limit={limit} />
                  ) : (
                    <span className='shrink-0 text-xs text-muted-foreground'>
                      节点已删除
                    </span>
                  )}
                </div>
                <Button
                  type='button'
                  size='icon'
                  variant='ghost'
                  disabled={busy}
                  aria-label={`从名单移除 ${proxy ? proxyLabel(proxy) : id}`}
                  onClick={() => change.mutate({ remove: [id] })}
                >
                  <X aria-hidden='true' />
                </Button>
              </li>
            ))}
          </ul>
        </>
      )}
      {running.length ? (
        <p role='status' className='text-xs text-muted-foreground tabular-nums'>
          正在探测节点 {total('completed')}/{total('total')}
        </p>
      ) : null}

      <Dialog
        open={dialog === 'pick'}
        onOpenChange={(open) => setDialog(open ? 'pick' : null)}
      >
        <DialogContent className='sm:max-w-2xl'>
          <DialogHeader>
            <DialogTitle>从代理池选择</DialogTitle>
            <DialogDescription>
              勾选达到降级阈值后可以换到的节点。本地代理不能选。
            </DialogDescription>
          </DialogHeader>
          <PickerForm
            proxies={pool.data?.proxies ?? []}
            listed={degradedPoolIds(pool.data)}
            limit={limit}
            saving={change.isPending}
            onSave={(v) => change.mutate(v)}
          />
        </DialogContent>
      </Dialog>
      <Dialog
        open={dialog === 'import'}
        onOpenChange={(open) => setDialog(open ? 'import' : null)}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>导入新节点</DialogTitle>
            <DialogDescription>
              节点会进入项目代理池并加入这份名单，然后自动探测，探测正常后才会被选中。
            </DialogDescription>
          </DialogHeader>
          <ImportForm
            importing={importNodes.isPending}
            failed={
              importNodes.data ? importOutcome(importNodes.data).failed : 0
            }
            onImport={(text, scheme) => importNodes.mutate({ text, scheme })}
          />
        </DialogContent>
      </Dialog>
    </section>
  )
}
