import {
  Suspense,
  lazy,
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react'
import { useMutation, useMutationState, useQuery } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type { VmProxySnap } from '@/types/panel-vm'
import { CheckSquare, Plus, Settings2 } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useVmIndex } from '@/hooks/use-vm-index'
import { Button } from '@/components/ui/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from '@/components/ui/sheet'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { maintenanceQueryOptions } from '@/features/settings/gemini-maintenance'
import { anthropicFailureText } from './proxy-anthropic'
import { ProxyBatchBar } from './proxy-batch-bar'
import { copyProxyAddresses, orderedSelectedProxies } from './proxy-batch-copy'
import { ProxyBatchDialog } from './proxy-batch-dialog'
import {
  canUseProxyBatch,
  summarizeProxyBatchImpact,
  probeProxyAnthropic,
  proxyBatchPermissions,
  toggleProxyRangeSelection,
  type ProxyBatchAction,
  type ProxyBatchSelection,
} from './proxy-batch-model'
import { ProxyBulkActions } from './proxy-bulk-actions'
import { ProxyEditDialog } from './proxy-edit-dialog'
import {
  geminiNotConfigured,
  proxyMatchesAccount,
  proxyInGeminiFilter,
  proxyPageGeminiSeats,
} from './proxy-gemini-seats'
import { bindVmDragCleanup, createProxyHover } from './proxy-hover'
import { ProxyImpact } from './proxy-impact'
import { ProxyImportPanel } from './proxy-import-panel'
import { ProxyList } from './proxy-list'
import { ProxyOverview } from './proxy-overview'
import {
  type ProxyRegionFilter,
  REGION_ANY,
  proxyInRegion,
  regionGroups,
  regionLabel,
} from './proxy-region'
import { ProxyRegionRail } from './proxy-region-rail'
import { bindOutcome } from './proxy-results'
import type { ProxyRowActions } from './proxy-row'
import { SeatCells } from './proxy-seats'
import {
  PROXY_SORT_DEFAULT_DIR,
  type ProxyFilter,
  type ProxySortKey,
  proxyBoundIds,
  proxyLabel,
  proxyInFilter,
  proxyIsControlLocal,
  proxyIsLocal,
  readPositive,
  sortedProxies,
} from './proxy-sort'
import { proxiesQueryOptions, useRefreshProxies } from './queries'

const LazyProxyManagePanel = lazy(() =>
  import('./proxy-manage-panel').then((m) => ({ default: m.ProxyManagePanel }))
)

const PROBE_KEY = ['panel', 'proxies', 'probe'] as const
const ANTHROPIC_KEY = ['panel', 'proxies', 'anthropic'] as const
const GEO_KEY = ['panel', 'proxies', 'geo'] as const
const COPY_KEY = ['panel', 'proxies', 'reveal'] as const
const TOGGLE_KEY = ['panel', 'proxies', 'toggle'] as const
const LS_RAIL_COLLAPSED = 'kin_proxy_region_rail_collapsed'

function readRailCollapsed(): boolean {
  try {
    return localStorage.getItem(LS_RAIL_COLLAPSED) === '1'
  } catch {
    return false
  }
}

function writeRailCollapsed(next: boolean) {
  try {
    localStorage.setItem(LS_RAIL_COLLAPSED, next ? '1' : '0')
  } catch {
    // 隐私模式 / 配额满：本次会话内仍按内存状态生效。
  }
}

/** 某类单条操作当前在哪些代理上进行中。支持多行同时转圈。 */
function usePendingIds(mutationKey: readonly string[]): Set<string> {
  const ids = useMutationState({
    filters: { mutationKey, status: 'pending' },
    select: (m) => {
      const v = m.state.variables
      if (typeof v === 'string') return v
      if (v && typeof v === 'object' && 'id' in v) return String(v.id)
      return ''
    },
  })
  return new Set(ids)
}

function firstOf(set: Set<string>): string {
  for (const id of set) return id
  return ''
}

export function ProxiesPage() {
  const me = useQuery(meQueryOptions())
  const tenant = me.data?.role === 'user'
  const px = useQuery({
    ...proxiesQueryOptions(),
    enabled: !!me.data && !tenant,
  })
  // 测通、测地理、启停、绑定、池设置都是管理员接口。租户不开放代理。
  const canManage = me.data?.role === 'admin'
  const canBatch = canUseProxyBatch(me.data?.role)
  const { list: vms } = useVmIndex()
  const refresh = useRefreshProxies()
  const [hover] = useState(createProxyHover)
  const [sortKey, setSortKey] = useState<ProxySortKey>('status')
  const [sortDir, setSortDir] = useState<'asc' | 'desc'>('asc')
  const [filter, setFilter] = useState<ProxyFilter>('all')
  const [query, setQuery] = useState('')
  const [region, setRegion] = useState<ProxyRegionFilter>(REGION_ANY)
  const [railCollapsed, setRailCollapsed] = useState(readRailCollapsed)
  // 关闭时只收 open，内容保持到滑出动画结束，不会在关的那一刻闪成另一个面板。
  const [drawer, setDrawer] = useState<{
    open: boolean
    kind: 'import' | 'settings'
  }>({ open: false, kind: 'import' })
  // 池设置改成草稿提交后，关闭抽屉会丢掉未保存的改动，所以要拦一下。
  const [settingsDirty, setSettingsDirty] = useState(false)
  const [discardOpen, setDiscardOpen] = useState(false)
  const [dragVm, setDragVm] = useState('')
  const [delId, setDelId] = useState('')
  const [disableId, setDisableId] = useState('')
  const [editId, setEditId] = useState('')
  const [unbindTarget, setUnbindTarget] = useState<{
    id: string
    vmId: string
  } | null>(null)
  const [batchMode, setBatchMode] = useState(false)
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set())
  const [selectAnchor, setSelectAnchor] = useState<string | null>(null)
  const [batchAction, setBatchAction] = useState<ProxyBatchAction | null>(null)
  const [locateRequest, setLocateRequest] = useState<{
    id: string
    seq: number
  } | null>(null)
  const [manageLoaded, setManageLoaded] = useState(false)
  useEffect(() => {
    if (drawer.open && drawer.kind === 'settings') setManageLoaded(true)
  }, [drawer.open, drawer.kind])
  useEffect(() => {
    if (!dragVm) return
    return bindVmDragCleanup(window, () => setDragVm(''))
  }, [dragVm])
  const deferredQuery = useDeferredValue(query.trim().toLowerCase())

  const list = useMemo(() => px.data?.proxies || [], [px.data?.proxies])
  const tot = px.data?.totals || {}
  const cfg = px.data?.config || {}
  // 回落序对齐 index.html:7756 的 proxyBindLimit()：totals 先于 config。
  const bindLimit = readPositive(
    tot,
    'bind_limit',
    readPositive(cfg, 'bind_limit', 5)
  )
  const probeMin = readPositive(cfg, 'probe_interval_min', 10)
  const total = Number(tot.total ?? list.length)
  const slotsUsed = Number(tot.slots_used ?? tot.bound ?? 0)
  const slotsCap = Number(tot.slots_cap ?? total * bindLimit)
  const [geminiFilter, setGeminiFilter] = useState(false)
  const [move, setMove] = useState<{ id: string; vmId: string } | null>(null)
  const geminiInventory = useQuery({
    ...geminiInventoryOptions(),
    enabled: canManage && (cfg.bind_limit != null || batchMode),
  })
  const geminiSeats = useMemo(
    () => proxyPageGeminiSeats(canManage, cfg.bind_limit, geminiInventory.data),
    [canManage, cfg.bind_limit, geminiInventory.data]
  )
  const inventory =
    geminiInventory.isSuccess &&
    !geminiInventory.isPlaceholderData &&
    !geminiInventory.data?.stale
      ? geminiInventory.data
      : undefined
  const checkInstallation =
    canBatch &&
    batchMode &&
    inventory?.available === false &&
    !inventory.environments?.length
  const maintenance = useQuery({
    ...maintenanceQueryOptions,
    enabled: checkInstallation,
  })
  const noGeminiHost =
    checkInstallation &&
    maintenance.isSuccess &&
    !maintenance.isFetching &&
    geminiNotConfigured(maintenance.data)
  const idleSeats = noGeminiHost ? undefined : inventory ? geminiSeats : null

  const geminiFilterSeats = geminiFilter ? geminiSeats : null
  const sorted = useMemo(
    () =>
      sortedProxies(
        list,
        sortKey,
        sortDir,
        geminiFilterSeats
          ? (p) => geminiFilterSeats.use.get(p.id || '')?.length ?? 0
          : undefined
      ),
    [list, sortKey, sortDir, geminiFilterSeats]
  )
  const vmById = useMemo(() => new Map(vms.map((v) => [v.id, v])), [vms])
  const ownerOf = useMemo(() => {
    const out = new Map<string, VmProxySnap>()
    for (const p of list) for (const id of proxyBoundIds(p)) out.set(id, p)
    return out
  }, [list])
  // 地区之外的全部筛选；地区栏的计数也按它算，所以单独留一个谓词。
  // 搜索严格遵循当前选中的筛选档（全部 / 有空位 / 已满 / 健康状态），不再强行藏掉已满、禁用或失效代理。
  const matchesOthers = useCallback(
    (p: VmProxySnap) =>
      (geminiFilterSeats
        ? proxyInGeminiFilter(p, filter, geminiFilterSeats)
        : proxyInFilter(p, filter, bindLimit)) &&
      proxyMatchesAccount(
        p,
        deferredQuery,
        (id) => vmById.get(id)?.name || '',
        geminiSeats
      ),
    [filter, bindLimit, deferredQuery, vmById, geminiSeats, geminiFilterSeats]
  )
  const matches = useCallback(
    (p: VmProxySnap) => proxyInRegion(p, region) && matchesOthers(p),
    [region, matchesOthers]
  )
  const rows = useMemo(() => sorted.filter(matches), [sorted, matches])
  const batchPerms = useMemo(
    () => proxyBatchPermissions(me.data?.role),
    [me.data?.role]
  )
  const proxyById = useMemo(
    () =>
      new Map(
        list.filter((p) => Boolean(p.id)).map((p) => [p.id as string, p])
      ),
    [list]
  )
  const liveSelectedIds = useMemo(() => {
    if (!selectedIds.size) return new Set<string>()
    const next = new Set<string>()
    for (const id of selectedIds) {
      if (proxyById.has(id)) next.add(id)
    }
    return next
  }, [selectedIds, proxyById])
  const selectedProxies = useMemo(() => {
    const out: VmProxySnap[] = []
    for (const id of liveSelectedIds) {
      const proxy = proxyById.get(id)
      if (proxy) out.push(proxy)
    }
    return out
  }, [liveSelectedIds, proxyById])
  const orderedVisibleIds = useMemo(
    () => rows.map((p) => p.id || '').filter(Boolean),
    [rows]
  )
  const visibleIdSet = useMemo(
    () => new Set(orderedVisibleIds),
    [orderedVisibleIds]
  )
  const hiddenSelectedCount = useMemo(() => {
    let n = 0
    for (const id of liveSelectedIds) {
      if (!visibleIdSet.has(id)) n += 1
    }
    return n
  }, [liveSelectedIds, visibleIdSet])
  const exitBatchMode = useCallback(() => {
    setBatchMode(false)
    setSelectedIds(new Set())
    setSelectAnchor(null)
    setBatchAction(null)
  }, [])
  const batchSelection: ProxyBatchSelection | undefined =
    canBatch && batchMode
      ? {
          selectedIds: liveSelectedIds,
          onToggle: (id, shiftKey = false) => {
            setSelectedIds((prev) =>
              toggleProxyRangeSelection(
                orderedVisibleIds,
                prev,
                id,
                selectAnchor,
                shiftKey
              )
            )
            setSelectAnchor(id)
          },
          onToggleMany: (ids, select) => {
            setSelectedIds((prev) => {
              const next = new Set(prev)
              for (const id of ids) {
                if (select) next.add(id)
                else next.delete(id)
              }
              return next
            })
          },
        }
      : undefined
  const regions = useMemo(
    () => regionGroups(list, bindLimit, matchesOthers, geminiFilterSeats),
    [list, bindLimit, matchesOthers, geminiFilterSeats]
  )
  const regionTotals = regions.reduce(
    (acc, g) => ({ count: acc.count + g.count, free: acc.free + g.free }),
    { count: 0, free: 0 }
  )
  const regionText = region.country
    ? [regionLabel(region.country), region.city].filter(Boolean).join(' · ')
    : ''
  const deleting = list.find((p) => p.id === delId)
  const impactOf = (p?: VmProxySnap | null) =>
    summarizeProxyBatchImpact(p ? [p] : [], geminiSeats, vmById)
  const unknown = (p?: VmProxySnap | null) =>
    !!p && !proxyIsLocal(p) && !geminiSeats

  const disabling = list.find((p) => p.id === disableId)
  const editing = list.find((p) => p.id === editId) || null

  const probeOne = useMutation({
    mutationKey: PROBE_KEY,
    mutationFn: (id: string) =>
      api(`/api/panel/proxies/${encodeURIComponent(id)}/probe`, {
        method: 'POST',
      }),
    onSuccess: async () => {
      toast.success('探测完成')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const anthropicOne = useMutation({
    mutationKey: ANTHROPIC_KEY,
    mutationFn: (id: string) => probeProxyAnthropic(id),
    onSuccess: async (data) => {
      const a = data.anthropic
      if (!a) toast.error('未返回检测结果')
      else if (a.ok) {
        toast.success(
          a.latency_ms != null
            ? `Anthropic 可达 ${a.latency_ms}ms`
            : 'Anthropic 可达'
        )
      } else toast.warning(`Anthropic 检测失败：${anthropicFailureText(a)}`)
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const geoOne = useMutation({
    mutationKey: GEO_KEY,
    mutationFn: (id: string) =>
      api<{ geo?: { timezone?: string | null; country?: string | null } }>(
        `/api/panel/proxies/${encodeURIComponent(id)}/geo`,
        { method: 'POST' }
      ),
    onSuccess: async (data) => {
      const where = [data.geo?.country, data.geo?.timezone]
        .filter(Boolean)
        .join(' · ')
      toast.success(where ? `出口位置 ${where}` : '已检测')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const remove = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/proxies/${encodeURIComponent(id)}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('已删除')
      setDelId('')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const setEnabled = useMutation({
    mutationKey: TOGGLE_KEY,
    mutationFn: ({ id, on }: { id: string; on: boolean }) =>
      api(
        `/api/panel/proxies/${encodeURIComponent(id)}/${on ? 'enable' : 'disable'}`,
        { method: 'POST' }
      ),
    onSuccess: async (_data, { on }) => {
      toast.success(on ? '已启用' : '已禁用')
      setDisableId('')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const bind = useMutation({
    mutationFn: ({ id, vmId }: { id: string; vmId: string }) =>
      api<{ worker?: { ok?: boolean; error?: unknown } | null }>(
        `/api/panel/proxies/${encodeURIComponent(id)}/bind`,
        {
          method: 'POST',
          body: JSON.stringify({ vm_id: vmId }),
        }
      ),
    onSuccess: async (data, { id, vmId }) => {
      const to = list.find((p) => p.id === id)
      const from = ownerOf.get(vmId)
      const name = vmById.get(vmId)?.name || vmId
      const out = bindOutcome(
        from && from.id !== id
          ? `${name} 已从 ${proxyLabel(from)} 换绑到 ${to ? proxyLabel(to) : id}`
          : `${name} 已绑定`,
        data?.worker
      )
      toast[out.level](out.text)
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const unbind = useMutation({
    mutationFn: ({ id, vmId }: { id: string; vmId: string }) =>
      api(`/api/panel/proxies/${encodeURIComponent(id)}/unbind`, {
        method: 'POST',
        body: JSON.stringify({ vm_id: vmId }),
      }),
    onSuccess: async () => {
      toast.success('已解绑')
      setUnbindTarget(null)
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  /**
   * 取回含账密的 SOCKS5 地址并写入剪贴板。
   *
   * URI 只在这个回调里存活，不进 state、不渲染 —— 复制到剪贴板与显示在页面上
   * 是两个风险级别，后者会进 DOM、DevTools 和截图。见 api-contract.md。
   */
  const copyUri = useMutation({
    mutationKey: COPY_KEY,
    mutationFn: (id: string) =>
      api<{ uri?: string }>(
        `/api/panel/proxies/${encodeURIComponent(id)}/reveal`,
        { method: 'POST' }
      ),
    onSuccess: async (data) => {
      const uri = data.uri || ''
      if (!uri) {
        toast.error('未取到地址')
        return
      }
      try {
        await navigator.clipboard.writeText(uri)
        toast.success('已复制 SOCKS5 地址（含账密）')
      } catch {
        // 剪贴板 API 需要安全上下文（HTTPS 或 localhost），失败要说明白，
        // 而不是静默什么都没发生。这里也不把 uri 兜底渲染出来。
        toast.error('浏览器拒绝了剪贴板写入，请检查是否在 HTTPS 下访问')
      }
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const copyBatch = useMutation({
    mutationFn: copyProxyAddresses,
    onSuccess: (count) =>
      toast.success(
        `已复制 ${count} 条代理地址（含账密），每行一条，可直接批量导入`
      ),
    onError: (error: Error) => toast.error(error.message),
  })

  const probing = usePendingIds(PROBE_KEY)
  const anthropicing = usePendingIds(ANTHROPIC_KEY)
  const geoing = usePendingIds(GEO_KEY)
  const copying = usePendingIds(COPY_KEY)
  const toggling = usePendingIds(TOGGLE_KEY)

  const probingId = firstOf(probing)
  const anthropicingId = firstOf(anthropicing)
  const geoingId = firstOf(geoing)
  const copyingId = firstOf(copying)
  const togglingId = firstOf(toggling)
  const bindingPending = bind.isPending || unbind.isPending
  const pending = useMemo(
    () => ({
      probe: probingId,
      anthropic: anthropicingId,
      geo: geoingId,
      copy: copyingId,
      toggle: togglingId,
      binding: bindingPending,
    }),
    [probingId, anthropicingId, geoingId, copyingId, togglingId, bindingPending]
  )

  const actionHandlersRef = useRef({
    copyUri,
    probeOne,
    anthropicOne,
    geoOne,
    setEnabled,
    bind,
    ownerOf,
  })
  actionHandlersRef.current = {
    copyUri,
    probeOne,
    anthropicOne,
    geoOne,
    setEnabled,
    bind,
    ownerOf,
  }

  const actions: ProxyRowActions = useMemo(
    () => ({
      onCopy: (id) => actionHandlersRef.current.copyUri.mutate(id),
      onEdit: setEditId,
      onDelete: setDelId,
      onVmDragChange: setDragVm,
      ...(canManage
        ? {
            onProbe: (id: string) =>
              actionHandlersRef.current.probeOne.mutate(id),
            onAnthropicProbe: (id: string) =>
              actionHandlersRef.current.anthropicOne.mutate(id),
            onGeo: (id: string) => actionHandlersRef.current.geoOne.mutate(id),
            onToggleEnabled: (item: VmProxySnap) => {
              if (!item.id) return
              if (item.enabled === false) {
                actionHandlersRef.current.setEnabled.mutate({
                  id: item.id,
                  on: true,
                })
              } else {
                setDisableId(item.id)
              }
            },
            onBind: (id: string, vmId: string) =>
              actionHandlersRef.current.ownerOf.has(vmId)
                ? setMove({ id, vmId })
                : actionHandlersRef.current.bind.mutate({ id, vmId }),
            onUnbind: (id: string, vmId: string) =>
              setUnbindTarget({ id, vmId }),
          }
        : {}),
    }),
    [canManage]
  )

  function changeSortKey(next: ProxySortKey) {
    setSortKey(next)
    setSortDir(PROXY_SORT_DEFAULT_DIR[next])
  }

  function sortBy(key: ProxySortKey) {
    if (key === sortKey) setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'))
    else changeSortKey(key)
  }

  const locateStateRef = useRef({ list, visibleIdSet })
  locateStateRef.current = { list, visibleIdSet }
  const locate = useCallback((id: string) => {
    const { list: allList, visibleIdSet: visibleIds } = locateStateRef.current
    const target = allList.find((p) => p.id === id)
    if (target && !visibleIds.has(id)) {
      setFilter('all')
      setQuery('')
      setRegion(REGION_ANY)
    }
    setLocateRequest((prev) => ({ id, seq: (prev?.seq ?? 0) + 1 }))
  }, [])

  if (tenant) {
    return (
      <PageHeader title={VIEW_TITLES.proxies}>
        <p className='text-sm text-muted-foreground'>
          当前账号只能查看虚拟机，不能管理代理。
        </p>
      </PageHeader>
    )
  }

  return (
    <PageHeader
      title={VIEW_TITLES.proxies}
      extra={
        <div className='grid grid-cols-2 items-center gap-2 sm:flex sm:flex-wrap'>
          {canManage ? (
            <>
              <ProxyBulkActions empty={!list.length} />
              <Button
                variant='outline'
                size='sm'
                onClick={() => setDrawer({ open: true, kind: 'settings' })}
              >
                <Settings2 aria-hidden='true' />
                代理池设置
              </Button>
            </>
          ) : null}
          <Button
            size='sm'
            onClick={() => setDrawer({ open: true, kind: 'import' })}
          >
            <Plus aria-hidden='true' />
            添加代理
          </Button>
        </div>
      }
    >
      <QueryGate
        loading={px.isLoading}
        error={px.error || (px.data?.error ? new Error(px.data.error) : null)}
        onRetry={() => void px.refetch()}
        skeleton={
          <div className='space-y-4'>
            <SectionSkeleton
              titleWidth='w-16'
              showDescription={false}
              rows={2}
            />
            <div className='grid gap-4 2xl:grid-cols-[208px_minmax(0,1fr)]'>
              <SectionSkeleton
                titleWidth='w-10'
                showDescription={false}
                rows={6}
              />
              <SectionSkeleton
                titleWidth='w-40'
                showDescription={false}
                rows={8}
              />
            </div>
          </div>
        }
      >
        <div className='space-y-4'>
          <ProxyOverview
            proxies={sorted}
            vms={vms}
            ownerOf={ownerOf}
            poolLimit={bindLimit}
            gemini={geminiSeats}
            slotsUsed={slotsUsed}
            slotsCap={slotsCap}
            probeMin={probeMin}
            filter={filter}
            onFilter={setFilter}
            regions={regions}
            region={region}
            onRegion={setRegion}
            hover={hover}
            visible={matches}
            onLocate={locate}
            onVmDragChange={setDragVm}
            canBind={canManage}
          />
          <div
            className={cn(
              'grid items-start gap-3 2xl:gap-4',
              railCollapsed
                ? '2xl:grid-cols-[60px_minmax(0,1fr)]'
                : '2xl:grid-cols-[208px_minmax(0,1fr)]'
            )}
          >
            <ProxyRegionRail
              groups={regions}
              value={region}
              onChange={setRegion}
              totalCount={regionTotals.count}
              totalFree={regionTotals.free}
              collapsed={railCollapsed}
              onCollapsedChange={(next) => {
                setRailCollapsed(next)
                writeRailCollapsed(next)
              }}
            />
            <ProxyList
              all={sorted}
              rows={rows}
              vms={vms}
              vmById={vmById}
              ownerOf={ownerOf}
              poolLimit={bindLimit}
              query={query}
              onQuery={setQuery}
              filter={filter}
              onFilter={setFilter}
              regionText={regionText}
              onClearRegion={() => setRegion(REGION_ANY)}
              sortKey={sortKey}
              sortDir={sortDir}
              onSort={sortBy}
              onSortKey={changeSortKey}
              onSortDir={() =>
                setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'))
              }
              hover={hover}
              dragVm={dragVm}
              pending={pending}
              actions={actions}
              locateRequest={locateRequest}
              toolbarAction={
                canBatch ? (
                  <Button
                    type='button'
                    size='sm'
                    variant={batchMode ? 'default' : 'outline'}
                    aria-pressed={batchMode}
                    className='h-8 gap-1.5 text-xs'
                    disabled={!list.length && !batchMode}
                    onClick={() => {
                      if (batchMode) exitBatchMode()
                      else setBatchMode(true)
                    }}
                  >
                    <CheckSquare className='size-3.5' aria-hidden='true' />
                    批量操作
                  </Button>
                ) : undefined
              }
              batchBar={
                canBatch && batchMode ? (
                  <ProxyBatchBar
                    gemini={idleSeats}
                    visibleProxies={rows}
                    selectedProxies={selectedProxies}
                    hiddenSelectedCount={hiddenSelectedCount}
                    perms={batchPerms}
                    onCopy={() =>
                      copyBatch.mutate(
                        orderedSelectedProxies(sorted, liveSelectedIds)
                      )
                    }
                    copying={copyBatch.isPending}
                    onSelectIds={(ids, mode) => {
                      if (mode === 'replace') {
                        setSelectedIds(new Set(ids))
                        setSelectAnchor(ids[ids.length - 1] ?? null)
                        return
                      }
                      const allIn =
                        ids.length > 0 &&
                        ids.every((id) => liveSelectedIds.has(id))
                      setSelectedIds((prev) => {
                        const next = new Set(prev)
                        for (const id of ids) {
                          if (allIn) next.delete(id)
                          else next.add(id)
                        }
                        return next
                      })
                    }}
                    onClear={() => {
                      setSelectedIds(new Set())
                      setSelectAnchor(null)
                    }}
                    onTrigger={(action) => setBatchAction(action)}
                    onExit={exitBatchMode}
                  />
                ) : undefined
              }
              selection={batchSelection}
              gemini={geminiSeats}
              geminiFilter={!!geminiFilterSeats}
              onGeminiFilter={setGeminiFilter}
            />
          </div>
        </div>
      </QueryGate>
      <Sheet
        open={drawer.open}
        onOpenChange={(open) => {
          if (open) return
          // 池设置是草稿提交：有未保存的改动就先问一句，别让滑出动画把改动带走。
          if (drawer.kind === 'settings' && settingsDirty) {
            setDiscardOpen(true)
            return
          }
          setDrawer((d) => ({ ...d, open: false }))
        }}
      >
        <SheetContent
          side='right'
          // 窄屏不再糊满整屏：留出可见的遮罩边，让「这是一层浮层」看得出来。
          // p-0 + flex 把滚动交给内容区，底部确认栏才能常驻可见。
          className='flex w-[88vw] max-w-[360px] flex-col gap-0 p-0 sm:max-w-[420px]'
        >
          <SheetHeader className='border-b'>
            <SheetTitle>
              {drawer.kind === 'settings' ? '代理池设置' : '添加代理'}
            </SheetTitle>
            <SheetDescription className='text-xs'>
              {drawer.kind === 'settings'
                ? '这些设置作用于整个代理池。想单独调一条代理，到那一行的「编辑」里改。'
                : '一行一条粘进来批量添加，或者加一条直接走本机 VPS 出口的代理。'}
            </SheetDescription>
          </SheetHeader>
          {drawer.kind === 'settings' ? (
            drawer.open || manageLoaded ? (
              <Suspense fallback={null}>
                <LazyProxyManagePanel
                  gemini={geminiSeats}
                  proxies={list}
                  bindLimit={bindLimit}
                  probeMin={probeMin}
                  dnsPrimary={String(cfg.dns_primary || 'auto')}
                  followProxyTimezone={cfg.follow_proxy_timezone !== false}
                  onDirtyChange={setSettingsDirty}
                  seatCells={SeatCells}
                />
              </Suspense>
            ) : null
          ) : (
            <div className='min-h-0 flex-1 overflow-y-auto p-4'>
              <ProxyImportPanel hasLocal={list.some(proxyIsControlLocal)} />
            </div>
          )}
        </SheetContent>
      </Sheet>
      <ConfirmDialog
        open={discardOpen}
        onOpenChange={(open) => !open && setDiscardOpen(false)}
        title='放弃未保存的改动？'
        desc='代理池设置里有改动还没保存，关掉就没了。'
        confirmText='放弃并关闭'
        cancelBtnText='继续编辑'
        destructive
        handleConfirm={() => {
          setDiscardOpen(false)
          setSettingsDirty(false)
          setDrawer((d) => ({ ...d, open: false }))
        }}
      />
      <ProxyEditDialog
        proxy={editing}
        impact={impactOf(editing)}
        unknown={unknown(editing)}
        onOpenChange={(open) => !open && setEditId('')}
      />
      <ConfirmDialog
        open={!!unbindTarget}
        onOpenChange={() => setUnbindTarget(null)}
        title='解绑代理'
        desc={`解绑后 ${
          vmById.get(unbindTarget?.vmId || '')?.name || unbindTarget?.vmId || ''
        } 将无法转发，确认？`}
        confirmText='解绑代理'
        cancelBtnText='取消'
        destructive
        isLoading={unbind.isPending}
        handleConfirm={() => {
          if (unbindTarget) unbind.mutate(unbindTarget)
        }}
      />
      <ConfirmDialog
        open={!!delId}
        onOpenChange={() => setDelId('')}
        title='删除代理'
        disabled={geminiInventory.isLoading || !deleting}
        desc={
          <ProxyImpact
            action='delete'
            impact={impactOf(deleting)}
            unknown={unknown(deleting)}
          />
        }
        confirmText='删除代理'
        cancelBtnText='取消'
        destructive
        isLoading={remove.isPending}
        handleConfirm={() => {
          if (delId) remove.mutate(delId)
        }}
      />
      <ConfirmDialog
        open={!!disableId}
        onOpenChange={() => setDisableId('')}
        title='禁用代理'
        disabled={geminiInventory.isLoading || !disabling}
        desc={
          <ProxyImpact
            action='disable'
            impact={impactOf(disabling)}
            unknown={unknown(disabling)}
          />
        }
        confirmText='禁用代理'
        cancelBtnText='取消'
        destructive
        isLoading={setEnabled.isPending}
        handleConfirm={() => {
          if (disableId) setEnabled.mutate({ id: disableId, on: false })
        }}
      />
      {move && (
        <ConfirmDialog
          open
          onOpenChange={(open) => {
            if (!open) setMove(null)
          }}
          title='确认更换代理'
          desc={`${vmById.get(move.vmId)?.name || move.vmId} 将从 ${ownerOf.get(move.vmId)?.label || ownerOf.get(move.vmId)?.id} 切换到 ${proxyById.get(move.id)?.label || move.id}，连接可能中断。`}
          confirmText='更换代理'
          handleConfirm={() => {
            bind.mutate(move)
            setMove(null)
          }}
        />
      )}
      <ProxyBatchDialog
        loadingInventory={geminiInventory.isLoading}
        gemini={geminiSeats}
        vmById={vmById}
        action={batchAction}
        selectedProxies={selectedProxies}
        onOpenChange={(open) => {
          if (!open) setBatchAction(null)
        }}
        onFinished={(succeededIds) => {
          if (!succeededIds.length) return
          setSelectedIds((prev) => {
            const next = new Set(prev)
            for (const id of succeededIds) next.delete(id)
            return next
          })
        }}
      />
    </PageHeader>
  )
}
