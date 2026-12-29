import {
  lazy,
  Suspense,
  useRef,
  useState,
  type ComponentType,
  type ReactNode,
} from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type { ApiKeyItem } from '@/types/panel-keys'
import {
  BarChart3,
  Copy,
  Eye,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { fmtNum, fmtUsd } from '@/lib/format'
import { sessionToken } from '@/lib/session'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import { Progress } from '@/components/ui/progress'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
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
import { ConfirmDialog } from '@/components/confirm-dialog'
import { EmptyState } from '@/components/empty-state'
import { PageHeader } from '@/components/page-header'
import { TableSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { SCHEDULER_POOLS_KEY } from '@/features/pools/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { quotaLevel } from '@/features/vm/vm-brief-model'
import {
  keyExpiryText,
  keyIsDead,
  keyModelsText,
  keyQuotaLabel,
  keyQuotaPct,
  keyStatusTone,
  maskApiKeyItem,
  plaintextFromPayload,
} from './key-format'
import { ICON, KeyPlatformIcon, RowIcon } from './key-icons'
import type { KeyDraft } from './key-payload'
import { KeyRevealDialog, type RevealedKey } from './key-reveal-dialog'
import { KEY_PLATFORM_LABELS, keyScopeView } from './key-scope'

// 统计弹窗带 recharts（约 100 KB gzip），只在点开时加载。
const KeyStatsDialog = lazy(() =>
  import('./key-stats-dialog').then((m) => ({ default: m.KeyStatsDialog }))
)

// 编辑窗口只在点开时加载。
const KeyLimitsDialog = lazy(() =>
  import('./key-limits-dialog').then((m) => ({ default: m.KeyLimitsDialog }))
)

type Editor = {
  /** 每次打开换一个，让窗口重新挂载，不留上次的草稿。 */
  seq: number
  open: boolean
  /** 打开时的快照；null = 创建。 */
  item: ApiKeyItem | null
  image: boolean
  name: string
}

type ScopeFilter = 'any' | 'all' | 'scoped' | 'image' | 'legacy'
const SCOPE_FILTERS: [ScopeFilter, string][] = [
  ['any', '所有范围'],
  ['all', '全部可用'],
  ['scoped', '指定范围'],
  ['image', '生图专属'],
  ['legacy', '旧配置'],
]

function filterKind(k: ApiKeyItem, isAdmin: boolean): ScopeFilter | 'unknown' {
  const view = keyScopeView(k, isAdmin)
  if (view.kind === 'scope') return view.all ? 'all' : 'scoped'
  return view.kind
}

async function payload(
  draft: KeyDraft,
  initial: ApiKeyItem | null,
  isAdmin: boolean
) {
  const session = sessionToken()
  const { keyPayload } = await import('./key-payload')
  if (session !== sessionToken())
    throw new Error('登录状态已改变，请重新打开密钥编辑器')
  return JSON.stringify(keyPayload(draft, { isAdmin, initial }))
}

/** 一把密钥能做的操作。表格行和手机面板用的是同一份。 */
export type KeyActions = {
  busy: boolean
  copying: boolean
  rotating: boolean
  onView: () => void
  onCopy: () => void
  onRotate: (trigger: HTMLElement | null) => void
  onEdit: () => void
  onStats: (trigger: HTMLElement | null) => void
  onToggle: (trigger: HTMLElement | null) => void
  onReset: (trigger: HTMLElement | null) => void
  onDelete: (trigger: HTMLElement | null) => void
}

export type KeysView = {
  loading: boolean
  error: Error | null
  onRetry: () => void
  isAdmin: boolean
  /** 还没筛选时有几把。 */
  total: number
  shown: ApiKeyItem[]
  search: string
  onSearch: (search: string) => void
  filter: ScopeFilter
  onFilter: (filter: ScopeFilter) => void
  onCreate: (image?: boolean) => void
  actionsFor: (item: ApiKeyItem) => KeyActions
}

/** `view` 换掉整页的排版，数据、操作和弹窗不变。 */
export function KeysPage({
  view: View,
}: { view?: ComponentType<KeysView> } = {}) {
  const qc = useQueryClient()
  const q = useQuery(apiKeysQueryOptions())
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const [editor, setEditor] = useState<Editor | null>(null)
  const [search, setSearch] = useState('')
  const [filter, setFilter] = useState<ScopeFilter>('any')
  const [disableId, setDisableId] = useState('')
  const [statsId, setStatsId] = useState('')
  // 首次打开后保持挂载，关闭动画照常播放。
  const [statsOpened, setStatsOpened] = useState(false)
  if (statsId && !statsOpened) setStatsOpened(true)
  const [rotateId, setRotateId] = useState('')
  const [revealed, setRevealed] = useState<RevealedKey | null>(null)
  const [resetId, setResetId] = useState('')
  const [delId, setDelId] = useState('')
  const [busyIds, setBusyIds] = useState<Set<string>>(() => new Set())
  const [copyIds, setCopyIds] = useState<Set<string>>(() => new Set())
  const confirmReturnFocusRef = useRef<HTMLElement | null>(null)
  const statsReturnFocusRef = useRef<{
    el: HTMLElement | null
    closing: boolean
  }>({
    el: null,
    closing: false,
  })
  const handleStatsCloseAutoFocus = (event: Event) => {
    event.preventDefault()
    const { el, closing } = statsReturnFocusRef.current
    if (!closing) return
    if (el?.isConnected) el.focus({ preventScroll: true })
    statsReturnFocusRef.current = { el: null, closing: false }
  }

  const setRowFlag = (
    set: React.Dispatch<React.SetStateAction<Set<string>>>,
    id: string,
    on: boolean
  ) =>
    set((prev) => {
      if (prev.has(id) === on) return prev
      const next = new Set(prev)
      if (on) next.add(id)
      else next.delete(id)
      return next
    })
  // 密钥列表本身不展示单台 VM 名称，仅在编辑密钥或打开统计弹窗时按需拉取 VM 列表。
  const vms = useQuery({
    ...vmsListQueryOptions(),
    enabled: !!statsId || !!editor?.open,
  })
  const vmItems = vms.data?.items || []
  const keys = q.data?.keys || []
  const needle = search.trim().toLowerCase()
  const shown = keys.filter(
    (k) =>
      (k.name || k.id).toLowerCase().includes(needle) &&
      (filter === 'any' || filterKind(k, isAdmin) === filter)
  )
  const rotating = keys.find((k) => k.id === rotateId) || null
  const resetting = keys.find((k) => k.id === resetId) || null
  const refresh = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: apiKeysQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
      qc.invalidateQueries({ queryKey: ['panel', 'image-models'] }),
    ])

  const closeEditor = () => setEditor((e) => e && { ...e, open: false })

  const create = useMutation({
    mutationFn: async (draft: KeyDraft) => {
      return api<unknown>('/api/panel/api-keys', {
        method: 'POST',
        body: await payload(draft, null, isAdmin),
      })
    },
    onSuccess: async (data) => {
      const key = plaintextFromPayload(data)
      closeEditor()
      if (key) {
        setRevealed({ title: '密钥已创建', name: draftName(data), key })
      } else {
        toast.success('已创建')
      }
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const edit = useMutation({
    mutationFn: async ({
      item,
      draft,
    }: {
      item: ApiKeyItem
      draft: KeyDraft
    }) => {
      return api(`/api/panel/api-keys/${encodeURIComponent(item.id)}`, {
        method: 'PATCH',
        headers: draft.imageVersion
          ? { 'If-Match': `"${draft.imageVersion}"` }
          : undefined,
        body: await payload(draft, item, isAdmin),
      })
    },
    onSuccess: async () => {
      toast.success('密钥已保存')
      closeEditor()
      await refresh()
    },
    onError: (error: Error) => {
      toast.error(error.message)
      if ('code' in error && error.code === 'image_config_conflict')
        void refresh()
    },
  })

  const toggle = useMutation({
    mutationFn: ({
      id,
      enable,
      version,
    }: {
      id: string
      enable: boolean
      version?: string
    }) =>
      api(`/api/panel/api-keys/${encodeURIComponent(id)}`, {
        method: 'PATCH',
        headers: version ? { 'If-Match': `"${version}"` } : undefined,
        body: JSON.stringify({ status: enable ? 'active' : 'disabled' }),
      }),
    onSuccess: async (_data, vars) => {
      setDisableId('')
      toast.success(vars.enable ? '已启用' : '已停用')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: (_d, _e, vars) => setRowFlag(setBusyIds, vars.id, false),
  })

  const resetQuota = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/api-keys/${encodeURIComponent(id)}/reset-quota`, {
        method: 'POST',
      }),
    onSuccess: async () => {
      toast.success('额度已清零')
      setResetId('')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: (_d, _e, id) => setRowFlag(setBusyIds, id, false),
  })

  const reveal = useMutation({
    mutationFn: (id: string) =>
      api<unknown>(`/api/panel/api-keys/${encodeURIComponent(id)}/reveal`, {
        method: 'POST',
      }),
    onError: (error: Error) => toast.error(error.message),
  })

  const rotate = useMutation({
    mutationFn: (id: string) =>
      api<unknown>(`/api/panel/api-keys/${encodeURIComponent(id)}/rotate`, {
        method: 'POST',
      }),
    onSuccess: async (data) => {
      const key = plaintextFromPayload(data)
      setRotateId('')
      if (key) setRevealed({ title: '密钥已换新', name: draftName(data), key })
      else toast.success('已换新')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: (_d, _e, id) => setRowFlag(setBusyIds, id, false),
  })

  const remove = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/api-keys/${encodeURIComponent(id)}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('已删除')
      setDelId('')
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: (_d, _e, id) => setRowFlag(setBusyIds, id, false),
  })

  async function openPlain(k: ApiKeyItem, copy: boolean) {
    setRowFlag(setBusyIds, k.id, true)
    if (copy) setRowFlag(setCopyIds, k.id, true)
    try {
      const key = plaintextFromPayload(await reveal.mutateAsync(k.id))
      if (!key) {
        toast.error('无法还原明文 · 请换新')
        return
      }
      if (copy && (await copyText(key))) {
        toast.success('已复制明文密钥，请妥善保存')
        return
      }
      setRevealed({
        title: copy ? '复制密钥' : '查看密钥',
        name: k.name,
        id: k.id,
        key,
      })
      if (copy) {
        toast.warning('浏览器拦截了自动复制，请在弹层中点「复制」或手动选中')
      }
    } catch {
      /* onError 已 toast */
    } finally {
      setRowFlag(setBusyIds, k.id, false)
      if (copy) setRowFlag(setCopyIds, k.id, false)
    }
  }

  const openEditor = (next: Partial<Editor> = {}) => {
    create.reset()
    edit.reset()
    setEditor((e) => ({
      item: null,
      image: false,
      name: '',
      ...next,
      open: true,
      seq: (e?.seq ?? 0) + 1,
    }))
  }

  const askConfirm = (
    set: (id: string) => void,
    id: string,
    el: HTMLElement | null
  ) => {
    confirmReturnFocusRef.current = el
    set(id)
  }

  const actionsFor = (k: ApiKeyItem): KeyActions => ({
    busy: busyIds.has(k.id),
    copying: copyIds.has(k.id),
    rotating: rotate.isPending && rotate.variables === k.id,
    onView: () => void openPlain(k, false),
    onCopy: () => void openPlain(k, true),
    onRotate: (el) => askConfirm(setRotateId, k.id, el),
    onEdit: () => openEditor({ item: k }),
    onStats: (el) => {
      statsReturnFocusRef.current = { el, closing: false }
      setStatsId(k.id)
    },
    onToggle: (el) => {
      if (k.status !== 'disabled') {
        askConfirm(setDisableId, k.id, el)
        return
      }
      setRowFlag(setBusyIds, k.id, true)
      toggle.mutate({
        id: k.id,
        enable: true,
        version: k.image_config_version,
      })
    },
    onReset: (el) => askConfirm(setResetId, k.id, el),
    onDelete: (el) => askConfirm(setDelId, k.id, el),
  })

  const dialogs = (
    <>
      {editor ? (
        <Suspense
          fallback={
            <Dialog
              open={editor.open}
              onOpenChange={(open) => {
                if (!open) closeEditor()
              }}
            >
              <DialogContent aria-busy='true' className='sm:max-w-2xl'>
                <DialogTitle>
                  {editor.item ? '编辑密钥' : '创建密钥'}
                </DialogTitle>
                <Skeleton className='h-64 w-full' />
              </DialogContent>
            </Dialog>
          }
        >
          <KeyLimitsDialog
            key={editor.seq}
            open={editor.open}
            onOpenChange={(open) => {
              if (!open) closeEditor()
            }}
            initial={editor.item}
            startImage={editor.image}
            startName={editor.name}
            isAdmin={isAdmin}
            defaultConcurrency={q.data?.default_key_concurrency}
            pending={create.isPending || edit.isPending}
            saveError={editor.item ? edit.error : create.error}
            vms={vmItems}
            vmsReady={!vms.isPending && !vms.isError}
            vmsError={vms.isError}
            onRetryVms={() => void vms.refetch()}
            onSubmit={(draft) =>
              editor.item
                ? edit.mutate({ item: editor.item, draft })
                : create.mutate(draft)
            }
            onReissue={(name) =>
              openEditor({
                image: editor.item?.key_mode !== 'image_only',
                name,
              })
            }
          />
        </Suspense>
      ) : null}
      <KeyRevealDialog value={revealed} onClose={() => setRevealed(null)} />
      <ConfirmDialog
        open={!!disableId}
        onOpenChange={(open) => {
          if (!open && !toggle.isPending) setDisableId('')
        }}
        returnFocusRef={confirmReturnFocusRef}
        title={`停用密钥「${keys.find((k) => k.id === disableId)?.name || disableId}」`}
        desc='停用后使用该密钥的新请求将被拒绝。'
        confirmText='停用密钥'
        destructive
        isLoading={toggle.isPending}
        handleConfirm={() => {
          if (disableId && !toggle.isPending) {
            setRowFlag(setBusyIds, disableId, true)
            toggle.mutate({ id: disableId, enable: false })
          }
        }}
      />
      {statsOpened ? (
        <Suspense
          fallback={
            <Dialog
              open={!!statsId}
              onOpenChange={(open) => {
                if (!open) {
                  statsReturnFocusRef.current.closing = true
                  setStatsId('')
                }
              }}
            >
              <DialogContent
                aria-busy='true'
                onCloseAutoFocus={handleStatsCloseAutoFocus}
              >
                <DialogTitle className='sr-only'>密钥统计</DialogTitle>
                <Skeleton className='h-64 w-full' />
              </DialogContent>
            </Dialog>
          }
        >
          <KeyStatsDialog
            item={keys.find((k) => k.id === statsId) || null}
            vms={vmItems}
            vmsLoading={Boolean(statsId) && vms.isPending && !vms.data}
            onOpenChange={(open) => {
              if (!open) {
                statsReturnFocusRef.current.closing = true
                setStatsId('')
              }
            }}
            onCloseAutoFocus={handleStatsCloseAutoFocus}
          />
        </Suspense>
      ) : null}
      <ConfirmDialog
        open={!!rotateId}
        onOpenChange={(open) => {
          if (!open && !rotate.isPending) setRotateId('')
        }}
        returnFocusRef={confirmReturnFocusRef}
        title='换新密钥'
        desc={`换新「${rotating?.name || rotateId}」后，旧密钥立即失效，正在使用它的客户端会收到 401。范围、额度和统计都保留。`}
        confirmText='换新密钥'
        cancelBtnText='取消'
        isLoading={rotate.isPending}
        handleConfirm={() => {
          if (rotateId && !rotate.isPending) {
            setRowFlag(setBusyIds, rotateId, true)
            rotate.mutate(rotateId)
          }
        }}
      />
      <ConfirmDialog
        open={!!resetId}
        onOpenChange={(open) => {
          if (!open && !resetQuota.isPending) setResetId('')
        }}
        returnFocusRef={confirmReturnFocusRef}
        title='清零密钥配额'
        desc={
          resetId
            ? `将清零密钥「${resetting?.name || resetId}」的已用请求数与已用额度统计，操作不可撤销；此前额度耗尽的密钥可能恢复可用。`
            : ''
        }
        confirmText='清零配额'
        cancelBtnText='取消'
        destructive
        isLoading={resetQuota.isPending}
        handleConfirm={() => {
          if (resetId && !resetQuota.isPending) {
            setRowFlag(setBusyIds, resetId, true)
            resetQuota.mutate(resetId)
          }
        }}
      />
      <ConfirmDialog
        open={!!delId}
        onOpenChange={(open) => {
          if (!open && !remove.isPending) setDelId('')
        }}
        returnFocusRef={confirmReturnFocusRef}
        title='删除密钥'
        desc='删除后立即失效，客户端再用该 key 将收到 401。'
        confirmText='删除密钥'
        cancelBtnText='取消'
        destructive
        isLoading={remove.isPending}
        handleConfirm={() => {
          if (delId && !remove.isPending) {
            setRowFlag(setBusyIds, delId, true)
            remove.mutate(delId)
          }
        }}
      />
    </>
  )

  const view: KeysView = {
    loading: q.isLoading,
    error: q.error,
    onRetry: () => void q.refetch(),
    isAdmin,
    total: keys.length,
    shown,
    search,
    onSearch: setSearch,
    filter,
    onFilter: setFilter,
    onCreate: (image = false) => openEditor({ image }),
    actionsFor,
  }
  if (View) {
    return (
      <>
        <View {...view} />
        {dialogs}
      </>
    )
  }

  return (
    <PageHeader
      title={VIEW_TITLES.keys}
      description={KEYS_DESCRIPTION}
      extra={
        <>
          {isAdmin ? (
            <Button
              variant='outline'
              onClick={() => openEditor({ image: true })}
            >
              <RowIcon d={ICON.image} className='size-4' />
              创建生图密钥
            </Button>
          ) : null}
          <Button onClick={() => openEditor()}>
            <Plus aria-hidden='true' />
            创建密钥
          </Button>
        </>
      }
    >
      <KeyResults view={view}>
        <div className='overflow-hidden rounded-xl border bg-card'>
          <Table aria-label='API 密钥列表'>
            <TableHeader>
              <TableRow>
                <TableHead className='ps-3'>名称</TableHead>
                <TableHead>能用什么</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>额度</TableHead>
                <TableHead>有效期</TableHead>
                <TableHead className='text-right'>
                  <span className='sr-only'>操作</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {shown.map((k) => (
                <KeyRow
                  key={k.id}
                  item={k}
                  isAdmin={isAdmin}
                  {...actionsFor(k)}
                />
              ))}
            </TableBody>
          </Table>
        </div>
      </KeyResults>
      {dialogs}
    </PageHeader>
  )
}

export const KEYS_DESCRIPTION =
  '客户端使用 sk-vm- 密钥，勿将主控密钥写入环境变量。'

export function KeyResults({
  view,
  mobile,
  children,
}: {
  view: KeysView
  mobile?: boolean
  children: ReactNode
}) {
  const {
    loading,
    error,
    onRetry,
    total,
    shown,
    search,
    onSearch,
    filter,
    onFilter,
    onCreate,
  } = view
  return (
    <QueryGate
      loading={loading}
      error={error}
      onRetry={onRetry}
      skeleton={<TableSkeleton rows={8} columns={mobile ? 1 : 6} />}
    >
      {total ? (
        <search aria-label='筛选密钥' className={mobile ? 'm-stick' : 'mb-3'}>
          <div className='flex gap-2'>
            <label className='relative flex min-w-0 flex-1 items-center md:max-w-70'>
              <Search
                aria-hidden
                className='pointer-events-none absolute start-3 size-4 text-muted-foreground'
              />
              <Input
                type='search'
                aria-label='搜索密钥'
                placeholder='搜索名称'
                className='ps-9 max-md:h-11'
                value={search}
                onChange={(e) => onSearch(e.target.value)}
              />
            </label>
            <Select
              value={filter}
              onValueChange={(v) => onFilter(v as ScopeFilter)}
            >
              <SelectTrigger
                aria-label='按可用范围筛选'
                className='max-md:data-[size=default]:h-11 md:w-32'
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SCOPE_FILTERS.map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
        </search>
      ) : null}
      {shown.length ? (
        children
      ) : total ? (
        <EmptyState
          reason='没有符合条件的密钥。'
          actionLabel='清除筛选条件'
          onAction={() => {
            onSearch('')
            onFilter('any')
          }}
        />
      ) : (
        <EmptyState
          reason='还没有密钥。客户端用密钥调用本项目的模型，填个名称就能创建。'
          actionLabel='创建密钥'
          onAction={() => onCreate()}
        />
      )}
    </QueryGate>
  )
}

/** 两端都以剩余量画条，避免额度用完反而显示满格。 */
export function KeyQuota({ item }: { item: ApiKeyItem }) {
  const used = keyQuotaPct(item)
  if (used == null)
    return (
      <span className='text-xs text-muted-foreground'>
        {keyQuotaLabel(item)}
      </span>
    )
  const left = 100 - used
  const level = quotaLevel(left)
  const requests = Number(item.quota_requests || 0)
  const usd = Number(item.quota_usd || 0)
  const parts = [
    usd ? fmtUsd(Math.max(0, usd - Number(item.quota_usd_used || 0)), 2) : null,
    requests
      ? `${fmtNum(Math.max(0, requests - Number(item.quota_used || 0)))} 次`
      : null,
  ].filter(Boolean)
  return (
    <span className='flex flex-wrap items-center gap-2 text-[13px] tabular-nums'>
      <Progress
        value={left}
        aria-label={`${item.name || item.id} 剩余额度`}
        className='min-w-12 flex-1 bg-[var(--track)]'
        indicatorClassName={
          level === 'out'
            ? 'bg-[var(--status-bad-solid)]'
            : level === 'low'
              ? 'bg-[var(--status-warn-solid)]'
              : 'bg-[var(--status-ok-solid)]'
        }
      />
      <b
        className={cn(
          'font-semibold',
          level === 'out'
            ? 'text-[var(--status-bad)]'
            : level === 'low' && 'text-[var(--status-warn)]'
        )}
      >
        剩 {parts.join('、')}
      </b>
    </span>
  )
}

function draftName(payload: unknown): string | undefined {
  if (!payload || typeof payload !== 'object') return undefined
  const rec = payload as Record<string, unknown>
  if (typeof rec.name === 'string') return rec.name
  const item = rec.item
  if (item && typeof item === 'object') {
    const name = (item as Record<string, unknown>).name
    if (typeof name === 'string') return name
  }
  return undefined
}

function KeyRow({
  item,
  isAdmin,
  busy,
  copying,
  rotating,
  onView,
  onCopy,
  onRotate,
  onEdit,
  onStats,
  onToggle,
  onReset,
  onDelete,
}: { item: ApiKeyItem; isAdmin: boolean } & KeyActions) {
  const moreRef = useRef<HTMLButtonElement>(null)
  const active = item.status !== 'disabled'
  const expiry = keyExpiryText(item)
  const conc = Number(item.max_concurrency || 0)
  const rpm = Number(item.rpm || 0)
  const models = keyModelsText(item)
  const keyLabel = item.name || item.id
  return (
    <TableRow className={cn(keyIsDead(item) && 'bg-muted/50')}>
      <TableCell className='ps-3 whitespace-normal'>
        <div className='font-medium break-words'>{item.name || 'default'}</div>
        <code className='font-mono text-xs text-muted-foreground'>
          {maskApiKeyItem(item)}
        </code>
      </TableCell>
      <TableCell className='whitespace-normal'>
        <ScopeTags item={item} isAdmin={isAdmin} />
        <div
          className='mt-1 text-xs text-muted-foreground'
          title={models.title}
        >
          {[
            conc ? `${conc} 并发` : '并发不限',
            rpm ? `RPM ${rpm}` : 'RPM 不限',
            item.key_mode === 'image_only' ? '' : models.text,
          ]
            .filter(Boolean)
            .join(' · ')}
        </div>
      </TableCell>
      <TableCell>
        <StatusMark tone={keyStatusTone(item)} />
      </TableCell>
      <TableCell className='min-w-40'>
        <KeyQuota item={item} />
        {item.quota_requests || item.quota_usd ? (
          <div className='text-xs tabular-nums'>已用 {keyQuotaLabel(item)}</div>
        ) : null}
        <div className='mt-0.5 text-xs text-muted-foreground tabular-nums'>
          {fmtNum(item.requests || 0)} 请求
          {item.inflight ? ` · ${item.inflight} 进行中` : ''}
        </div>
      </TableCell>
      <TableCell
        className={cn('text-xs', expiry.expired && 'text-destructive')}
      >
        {expiry.text}
      </TableCell>
      <TableCell className='text-right'>
        <div className='inline-flex items-center justify-end gap-1'>
          {item.revealable ? (
            <Button
              size='sm'
              variant='ghost'
              aria-label={`复制密钥 ${keyLabel}`}
              loading={copying}
              disabled={busy}
              onClick={onCopy}
            >
              <Copy className='size-3.5' aria-hidden='true' />
              复制
            </Button>
          ) : (
            <Button
              size='sm'
              variant='ghost'
              aria-label={`换新密钥 ${keyLabel}`}
              loading={rotating}
              disabled={busy}
              onClick={(e) => onRotate(e.currentTarget)}
            >
              <RefreshCw className='size-3.5' aria-hidden='true' />
              换新
            </Button>
          )}
          <Button
            size='sm'
            variant='ghost'
            aria-label={`编辑密钥 ${keyLabel}`}
            disabled={busy}
            onClick={onEdit}
          >
            <RowIcon d='M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z' />
            编辑
          </Button>
          <DropdownMenu>
            <Tooltip>
              <TooltipTrigger asChild>
                <DropdownMenuTrigger asChild>
                  <Button
                    ref={moreRef}
                    size='icon'
                    variant='ghost'
                    className='size-8'
                    aria-label={`更多操作 ${keyLabel}`}
                    disabled={busy}
                  >
                    <RowIcon d='M5 12h.01M12 12h.01M19 12h.01' />
                  </Button>
                </DropdownMenuTrigger>
              </TooltipTrigger>
              <TooltipContent>更多操作</TooltipContent>
            </Tooltip>
            <DropdownMenuContent align='end'>
              {item.revealable ? (
                <DropdownMenuItem
                  aria-label={`查看密钥 ${keyLabel}`}
                  disabled={busy}
                  onSelect={onView}
                >
                  <Eye aria-hidden='true' />
                  查看密钥
                </DropdownMenuItem>
              ) : null}
              {item.revealable ? (
                <DropdownMenuItem
                  aria-label={`换新密钥 ${keyLabel}`}
                  disabled={busy}
                  onSelect={() => onRotate(moreRef.current)}
                >
                  <RefreshCw aria-hidden='true' />
                  换新密钥
                </DropdownMenuItem>
              ) : null}
              <DropdownMenuItem
                aria-label={`查看统计 ${keyLabel}`}
                disabled={busy}
                onSelect={() => onStats(moreRef.current)}
              >
                <BarChart3 aria-hidden='true' />
                统计
              </DropdownMenuItem>
              <DropdownMenuItem
                aria-label={`${active ? '停用' : '启用'}密钥 ${keyLabel}`}
                disabled={busy}
                onSelect={() => onToggle(moreRef.current)}
              >
                <RowIcon d='M12 2v10M18.4 6.6a9 9 0 1 1-12.77.04' />
                {active ? '停用' : '启用'}
              </DropdownMenuItem>
              <DropdownMenuSeparator />
              <DropdownMenuItem
                variant='destructive'
                aria-label={`清零密钥 ${keyLabel} 配额`}
                disabled={busy}
                onSelect={() => onReset(moreRef.current)}
              >
                <RotateCcw aria-hidden='true' />
                清零配额
              </DropdownMenuItem>
              <DropdownMenuItem
                variant='destructive'
                aria-label={`删除密钥 ${keyLabel}`}
                disabled={busy}
                onSelect={() => onDelete(moreRef.current)}
              >
                <Trash2 aria-hidden='true' />
                删除密钥
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </TableCell>
    </TableRow>
  )
}

const TAG =
  'inline-flex min-h-6 max-w-full items-center gap-1 rounded-md border px-2 text-xs font-medium'

export function ScopeTags({
  item,
  isAdmin,
}: {
  item: ApiKeyItem
  isAdmin: boolean
}) {
  const view = keyScopeView(item, isAdmin)
  if (view.kind === 'unknown')
    return (
      <span className='text-xs text-muted-foreground'>范围暂时读不出来</span>
    )
  if (view.kind === 'image')
    return (
      <div className='flex flex-wrap items-center gap-1.5 text-xs'>
        <span className={cn(TAG, 'bg-card')}>
          <RowIcon d={ICON.image} />
          生图专属
        </span>
        {item.allowed_models?.length ?? 0} 个模型 ·{' '}
        {item.pool_binding_mode === 'all_resources'
          ? '全部可用账号'
          : `${item.allowed_pool_ids?.length ?? 0} 个分组池`}{' '}
        ·{' '}
        {item.image_billing?.mode === 'actual'
          ? '实际价'
          : item.image_billing?.mode === 'per_request'
            ? '按次'
            : '按张'}
      </div>
    )
  if (view.kind === 'legacy')
    return (
      <div className='flex flex-wrap items-center gap-1.5 text-xs'>
        <span
          className={cn(
            TAG,
            'border-(--status-caution)/40 bg-(--status-caution-bg) text-(--status-caution)'
          )}
        >
          旧配置
        </span>
        {view.text}
      </div>
    )
  if (
    !view.all &&
    !view.platforms.length &&
    !view.pools.length &&
    !view.vms.length
  )
    return (
      <span className='text-xs text-(--status-caution)'>
        没有可用资源，请求都会被拒绝
      </span>
    )
  return (
    <div className='flex flex-wrap items-center gap-1.5'>
      {view.all ? (
        <span
          className={cn(
            TAG,
            'border-transparent bg-accent text-accent-foreground'
          )}
        >
          全部可用
        </span>
      ) : null}
      {view.platforms.map((p) => (
        <span key={p} className={cn(TAG, 'bg-card')}>
          <KeyPlatformIcon platform={p} className='size-3.5 shrink-0' />
          {KEY_PLATFORM_LABELS[p]} 全部
        </span>
      ))}
      {view.pools.map((p) => (
        <span key={p.id} className={cn(TAG, 'border-dashed bg-card')}>
          <span className='truncate'>{p.name}</span>
        </span>
      ))}
      {view.vms.length ? (
        <span className={cn(TAG, 'border-dashed bg-card')}>
          {view.vms.length} 个 VM 槽位
        </span>
      ) : null}
      {view.hasChannels ? (
        <span className='text-xs text-muted-foreground'>含 API 渠道</span>
      ) : null}
    </div>
  )
}
