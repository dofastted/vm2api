import { lazy, Suspense, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { ApiKeyItem } from '@/types/panel-keys'
import {
  ArrowRight,
  BarChart3,
  Copy,
  Eye,
  Network,
  Plus,
  RefreshCw,
  RotateCcw,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { fmtNum } from '@/lib/format'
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
import { Progress } from '@/components/ui/progress'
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
import { apiEndpointsQueryOptions } from '@/features/api-endpoints/queries'
import { meQueryOptions } from '@/features/auth/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import {
  SCHEDULER_POOLS_KEY,
  schedulerPoolsQueryOptions,
} from '@/features/pools/queries'
import { usersQueryOptions } from '@/features/users/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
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
import { KeyLimitsDialog } from './key-limits-dialog'
import type { KeyLimitsDraft } from './key-payload'
import { KeyRevealDialog, type RevealedKey } from './key-reveal-dialog'

// 统计弹窗带 recharts（约 100 KB gzip），只在点开时加载。
const KeyStatsDialog = lazy(() =>
  import('./key-stats-dialog').then((m) => ({ default: m.KeyStatsDialog }))
)

async function payload(
  draft: KeyLimitsDraft,
  mode: 'create' | 'edit',
  isAdmin: boolean
) {
  const session = sessionToken()
  const { keyLimitsPayload } = await import('./key-payload')
  if (session !== sessionToken())
    throw new Error('登录状态已改变，请重新打开密钥编辑器')
  return JSON.stringify(keyLimitsPayload(draft, mode, { isAdmin }))
}

export function KeysPage() {
  const qc = useQueryClient()
  const q = useQuery(apiKeysQueryOptions())
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const pools = useQuery({ ...schedulerPoolsQueryOptions(), enabled: isAdmin })
  const [createOpen, setCreateOpen] = useState(false)
  const [editId, setEditId] = useState('')
  const [startImage, setStartImage] = useState(false)
  const [disableId, setDisableId] = useState('')
  const [editSnapshot, setEditSnapshot] = useState<ApiKeyItem | null>(null)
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
  const dialogOpen = createOpen || !!editId
  // 密钥列表本身不展示单台 VM 名称，仅在打开创建/编辑绑定弹窗或密钥统计弹窗时按需拉取 VM 列表（§4.6 ⑤）。
  const vms = useQuery({
    ...vmsListQueryOptions(),
    enabled: dialogOpen || !!statsId,
  })
  const vmItems = vms.data?.items || []
  const channels = useQuery({
    ...apiEndpointsQueryOptions(),
    enabled: isAdmin && dialogOpen,
  })
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: isAdmin && dialogOpen,
  })
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: isAdmin && dialogOpen,
  })
  const keys = q.data?.keys || []
  const editing = editSnapshot
  const rotating = keys.find((k) => k.id === rotateId) || null
  const resetting = keys.find((k) => k.id === resetId) || null
  const refresh = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: apiKeysQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
      qc.invalidateQueries({ queryKey: ['panel', 'image-models'] }),
    ])

  const create = useMutation({
    mutationFn: async (draft: KeyLimitsDraft) => {
      return api<unknown>('/api/panel/api-keys', {
        method: 'POST',
        body: await payload(draft, 'create', isAdmin),
      })
    },
    onSuccess: async (data) => {
      const key = plaintextFromPayload(data)
      setCreateOpen(false)
      if (key) {
        setRevealed({ title: '已生成', name: draftName(data), key })
      } else {
        toast.success('已创建')
      }
      await refresh()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const edit = useMutation({
    mutationFn: async ({
      id,
      draft,
    }: {
      id: string
      draft: KeyLimitsDraft
    }) => {
      return api(`/api/panel/api-keys/${encodeURIComponent(id)}`, {
        method: 'PATCH',
        headers: draft.imageVersion
          ? { 'If-Match': `"${draft.imageVersion}"` }
          : undefined,
        body: await payload(draft, 'edit', isAdmin),
      })
    },
    onSuccess: async () => {
      toast.success('密钥已更新')
      setEditId('')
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
      if (key) setRevealed({ title: '已换新', name: draftName(data), key })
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

  const askConfirm = (
    set: (id: string) => void,
    id: string,
    el: HTMLElement | null
  ) => {
    confirmReturnFocusRef.current = el
    set(id)
  }

  return (
    <PageHeader
      title={VIEW_TITLES.keys}
      description='发给客户端的 sk-vm- 密钥。请求走这张密钥，不要把主控密钥写进环境变量。'
      extra={
        <Button
          onClick={() => {
            create.reset?.()
            setStartImage(false)
            setCreateOpen(true)
          }}
        >
          <Plus aria-hidden='true' />
          生成密钥
        </Button>
      }
    >
      {isAdmin ? (
        <div className='mb-4 flex flex-wrap items-center justify-between gap-3 rounded-xl border bg-card/70 px-4 py-3'>
          <div className='flex items-start gap-2.5'>
            <Network
              className='mt-0.5 size-4 shrink-0 text-primary'
              aria-hidden
            />
            <div>
              <div className='text-sm font-medium'>
                分组池管理已迁移至独立工作台
                {pools.data ? `（当前 ${pools.data.length} 个分组池）` : ''}
              </div>
              <p className='text-xs text-muted-foreground'>
                支持 Anthropic / OpenAI / Google / API
                全平台建池、权重等级编排、双级粘性与 Anthropic System Prompt
                隔离。在下方创建或编辑密钥可直接绑定默认池与允许池列表。
              </p>
            </div>
          </div>
          <Button asChild size='sm' variant='outline'>
            <Link to='/pools'>
              前往分组池
              <ArrowRight className='size-3.5' />
            </Link>
          </Button>
        </div>
      ) : null}
      <QueryGate
        loading={q.isLoading}
        error={q.error}
        onRetry={() => void q.refetch()}
        skeleton={<TableSkeleton rows={8} columns={8} />}
      >
        {keys.length === 0 ? (
          <EmptyState
            reason='尚无密钥。协议密钥只能调 /v1。'
            actionLabel='生成密钥'
            onAction={() => {
              create.reset()
              setStartImage(false)
              setCreateOpen(true)
            }}
          />
        ) : (
          <Table aria-label='API 密钥列表'>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>Key</TableHead>
                <TableHead>分类</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>额度</TableHead>
                <TableHead>限制</TableHead>
                <TableHead>过期</TableHead>
                <TableHead className='text-right'>
                  <span className='sr-only'>操作</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {keys.map((k) => (
                <KeyRow
                  key={k.id}
                  item={k}
                  busy={busyIds.has(k.id)}
                  copying={copyIds.has(k.id)}
                  rotating={rotate.isPending && rotate.variables === k.id}
                  onView={() => void openPlain(k, false)}
                  onCopy={() => void openPlain(k, true)}
                  onRotate={(el) => askConfirm(setRotateId, k.id, el)}
                  onEdit={() => {
                    edit.reset()
                    setEditSnapshot(k)
                    setEditId(k.id)
                  }}
                  onStats={(el) => {
                    statsReturnFocusRef.current = { el, closing: false }
                    setStatsId(k.id)
                  }}
                  onToggle={(el) => {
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
                  }}
                  onReset={(el) => askConfirm(setResetId, k.id, el)}
                  onDelete={(el) => askConfirm(setDelId, k.id, el)}
                />
              ))}
            </TableBody>
          </Table>
        )}
      </QueryGate>
      <KeyLimitsDialog
        mode='create'
        isAdmin={isAdmin}
        startImage={startImage}
        saveError={create.error}
        open={createOpen}
        onOpenChange={setCreateOpen}
        pending={create.isPending}
        vms={vmItems}
        vmsReady={vms.isSuccess && !vms.isFetching}
        vmsError={vms.isError}
        pools={isAdmin ? pools.data || [] : undefined}
        poolsLoading={pools.isPending}
        poolsError={pools.isError}
        channels={isAdmin ? channels.data?.items || [] : undefined}
        channelsLoading={channels.isPending}
        channelsError={channels.isError}
        users={isAdmin ? users.data?.items || [] : undefined}
        geminiEnvs={isAdmin ? gemini.data?.environments || [] : undefined}
        onSubmit={(draft) => create.mutate(draft)}
      />
      <KeyLimitsDialog
        mode='edit'
        isAdmin={isAdmin}
        saveError={edit.error}
        onReissue={() => {
          setEditId('')
          create.reset()
          setStartImage(editing?.key_mode !== 'image_only')
          setCreateOpen(true)
        }}
        open={!!editId}
        onOpenChange={(open) => {
          if (!open) setEditId('')
        }}
        initial={editing}
        vms={vmItems}
        vmsReady={vms.isSuccess && !vms.isFetching}
        vmsError={vms.isError}
        pools={isAdmin ? pools.data || [] : undefined}
        poolsLoading={pools.isPending}
        poolsError={pools.isError}
        channels={isAdmin ? channels.data?.items || [] : undefined}
        channelsLoading={channels.isPending}
        channelsError={channels.isError}
        users={isAdmin ? users.data?.items || [] : undefined}
        geminiEnvs={isAdmin ? gemini.data?.environments || [] : undefined}
        pending={edit.isPending}
        onSubmit={(draft) => {
          if (!editId) return
          edit.mutate({ id: editId, draft })
        }}
      />
      <KeyRevealDialog value={revealed} onClose={() => setRevealed(null)} />
      <ConfirmDialog
        open={!!disableId}
        onOpenChange={(open) => {
          if (!open && !toggle.isPending) setDisableId('')
        }}
        returnFocusRef={confirmReturnFocusRef}
        title={`停用密钥「${keys.find((k) => k.id === disableId)?.name || disableId}」`}
        desc='停用后使用该密钥的新请求将被拒绝。'
        confirmText='停用'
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
        desc={`${rotating?.name || rotateId} · 这条密钥建库时只留了哈希，明文取不回来。换新会立刻让旧值失效（客户端会收到 401），名称 / 分类 / 并发 / 额度 / 统计都保留。`}
        confirmText='换新'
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
        confirmText='删除'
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
    </PageHeader>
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

function RowIcon({ d }: { d: string }) {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth={2}
      strokeLinecap='round'
      strokeLinejoin='round'
      className='size-3.5 shrink-0'
      aria-hidden='true'
    >
      <path d={d} />
    </svg>
  )
}

function KeyRow({
  item,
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
}: {
  item: ApiKeyItem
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
}) {
  const moreRef = useRef<HTMLButtonElement>(null)
  const active = item.status !== 'disabled'
  const expiry = keyExpiryText(item)
  const pct = keyQuotaPct(item)
  const conc = Number(item.max_concurrency || 0)
  const rpm = Number(item.rpm || 0)
  const models = keyModelsText(item)
  const keyLabel = item.name || item.id
  return (
    <TableRow className={cn(keyIsDead(item) && 'bg-destructive/10')}>
      <TableCell>
        <div className='font-medium'>{item.name || 'default'}</div>
        <div className='text-xs text-muted-foreground'>
          {scopeText(item)}
          {' · '}
          {fmtNum(item.requests || 0)} 请求
          {item.inflight ? ` · ${item.inflight} 进行中` : ''}
        </div>
      </TableCell>
      <TableCell>
        <code className='font-mono text-xs'>{maskApiKeyItem(item)}</code>
      </TableCell>
      <TableCell>
        {item.category === 'api'
          ? 'API'
          : item.category === 'all'
            ? '全部'
            : 'OAuth'}
      </TableCell>
      <TableCell>
        <StatusMark tone={keyStatusTone(item)} />
      </TableCell>
      <TableCell className='min-w-[120px]'>
        <div className='text-xs'>{keyQuotaLabel(item)}</div>
        {pct != null ? (
          <Progress
            value={pct}
            aria-label={`${keyLabel} 额度使用率`}
            className='mt-1 h-1.5'
          />
        ) : null}
      </TableCell>
      <TableCell className='text-xs'>
        {conc ? `${conc} 并发` : '并发不限'} · {rpm ? `RPM ${rpm}` : 'RPM 不限'}
        <div
          className={cn(!models.title && 'text-muted-foreground')}
          title={models.title}
        >
          {models.text}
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

function scopeText(item: ApiKeyItem): string {
  if (item.key_mode === 'image_only')
    return `生图专属 · ${item.image_billing?.mode === 'actual' ? '实际价' : item.image_billing?.mode === 'per_request' ? '按次' : '按张'} · ${item.pool_binding_mode === 'all_resources' ? '全部可用资源' : `${item.allowed_pool_ids?.length ?? 0} 池`}`
  const defaultPool = item.default_pool_id || item.vm_pool_id
  const allowedCount = (item.allowed_pool_ids || []).length
  if (item.pool_binding_mode === 'strict_pool' || defaultPool) {
    const label =
      item.default_pool_name || item.vm_pool_name || defaultPool || '未指定'
    const extra = allowedCount > 1 ? ` +${allowedCount - 1} 池` : ''
    const modeTag =
      item.pool_binding_mode === 'strict_pool' ? '严格分组池' : '分组池'
    return `${modeTag} · ${label}${extra}`
  }
  if (item.group_type === 'gemini') {
    const envCount = item.allowed_gemini_envs?.length || 0
    return envCount > 0 ? `Gemini · ${envCount} 环境` : 'Gemini · CRAGGemini'
  }
  const count = item.allowed_vms?.length || 0
  const unpinnedMulti =
    count === 0 &&
    (item.category === 'all' || item.permission_tier === 'tenant')
  if (item.group_type === 'anthropic')
    return unpinnedMulti ? 'Anthropic' : `Anthropic · ${count} 台`
  if (item.group_type === 'openai')
    return unpinnedMulti ? 'OpenAI' : `OpenAI · ${count} 台`
  if (item.permission_tier === 'resource' && count > 0)
    return `资源级 · ${count} 台`
  return '全局'
}
