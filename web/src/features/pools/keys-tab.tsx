import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { ApiKeyItem, KeyScope } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import { KeyRound, Plus, Unlink } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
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
import { Label } from '@/components/ui/label'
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
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { keyStatusTone, maskApiKeyItem } from '@/features/keys/key-format'
import {
  convertedScope,
  keyScopeOf,
  keyScopeView,
  resourceCountText,
  scopeChangeText,
  scopeIsEmpty,
} from '@/features/keys/key-scope'
import {
  apiKeysQueryOptions,
  keyScopePreviewQueryOptions,
} from '@/features/keys/queries'
import { SCHEDULER_POOLS_KEY, schedulerPoolDetailKey } from './queries'

function keyAllowedPoolIds(item: ApiKeyItem): string[] {
  const set = new Set<string>(item.allowed_pool_ids || [])
  const def = item.default_pool_id || item.vm_pool_id
  if (def) set.add(def)
  return [...set]
}

const keyUrl = (id: string) => `/api/panel/api-keys/${encodeURIComponent(id)}`

/** 旧密钥如果和新规则完全一致，先原样转过去（范围不变），之后都按新规则增减。 */
async function convertIfLegacy(key: ApiKeyItem) {
  if (key.scope_summary?.kind !== 'legacy') return
  await api(keyUrl(key.id), {
    method: 'PATCH',
    body: JSON.stringify(convertedScope(key)),
  })
}

export function PoolKeysTab({ pool }: { pool: SchedulerPool }) {
  const qc = useQueryClient()
  const keysQ = useQuery(apiKeysQueryOptions())
  const allKeys = useMemo(() => keysQ.data?.keys || [], [keysQ.data?.keys])

  const [bindOpen, setBindOpen] = useState(false)
  const [selectedKeyId, setSelectedKeyId] = useState('')
  const [asDefault, setAsDefault] = useState(false)
  const [unbindTarget, setUnbindTarget] = useState<
    (typeof boundKeys)[number] | null
  >(null)

  const boundKeys = useMemo(() => {
    const byId = new Map<
      string,
      {
        id: string
        name: string
        masked: string
        status: string
        isDefault: boolean
        maxConcurrency: number
        rpm: number
        item?: ApiKeyItem
      }
    >()

    for (const k of pool.bound_keys || []) {
      byId.set(k.api_key_id, {
        id: k.api_key_id,
        name: k.name || k.api_key_id,
        masked: k.key_prefix || k.api_key_id,
        status: k.status || 'active',
        isDefault: Boolean(k.is_default),
        maxConcurrency: Number(k.max_concurrency || 0),
        rpm: Number(k.rpm || 0),
      })
    }

    for (const item of allKeys) {
      const def = item.default_pool_id || item.vm_pool_id
      const allowed = keyAllowedPoolIds(item)
      if (def === pool.id || allowed.includes(pool.id)) {
        byId.set(item.id, {
          id: item.id,
          name: item.name || 'default',
          masked: maskApiKeyItem(item),
          status: item.status || 'active',
          isDefault: def === pool.id,
          maxConcurrency: Number(item.max_concurrency || 0),
          rpm: Number(item.rpm || 0),
          item,
        })
      }
    }

    return [...byId.values()]
  }, [pool.bound_keys, pool.id, allKeys])

  const unboundKeys = useMemo(() => {
    const boundIds = new Set(boundKeys.map((k) => k.id))
    return allKeys.filter(
      (k) => k.key_mode !== 'image_only' && !boundIds.has(k.id)
    )
  }, [allKeys, boundKeys])
  // 旧配置要先在密钥页改用新规则，否则绑定会悄悄改变它原来的范围。
  const bindable = unboundKeys.filter((k) => keyScopeOf(k))
  const legacyCount = unboundKeys.length - bindable.length

  const bindKey = bindable.find((k) => k.id === selectedKeyId)
  const bindFrom = bindKey ? keyScopeOf(bindKey) : null
  const bindScope: KeyScope | null = bindFrom && {
    ...bindFrom,
    allowed_pool_ids: [...bindFrom.allowed_pool_ids, pool.id],
    default_pool_id: asDefault ? pool.id : bindFrom.default_pool_id,
  }
  const bindImpact = useScopeImpact(bindOpen, bindKey, bindScope)

  const unbindKey = unbindTarget?.item
  const unbindFrom = unbindKey ? keyScopeOf(unbindKey) : null
  const unbindScope: KeyScope | null = unbindFrom && {
    ...unbindFrom,
    allowed_pool_ids: unbindFrom.allowed_pool_ids.filter(
      (id) => id !== pool.id
    ),
    default_pool_id:
      unbindFrom.default_pool_id === pool.id
        ? null
        : unbindFrom.default_pool_id,
  }
  const unbindImpact = useScopeImpact(!!unbindTarget, unbindKey, unbindScope)

  const invalidateAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: apiKeysQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
      qc.invalidateQueries({ queryKey: schedulerPoolDetailKey(pool.id) }),
    ])
  }

  const bindMut = useMutation({
    mutationFn: async () => {
      if (!bindKey) throw new Error('请选择要绑定的 API 密钥')
      await convertIfLegacy(bindKey)
      return api(`/api/panel/pools/${encodeURIComponent(pool.id)}/keys`, {
        method: 'POST',
        body: JSON.stringify({ api_key_id: bindKey.id, is_default: asDefault }),
      })
    },
    onSuccess: async () => {
      toast.success('已绑定 API 密钥到本分组池')
      setBindOpen(false)
      setSelectedKeyId('')
      await invalidateAll()
    },
    onError: (err: Error) => toast.error(err.message),
  })

  const unbindMut = useMutation({
    mutationFn: async (key: ApiKeyItem) => {
      if (keyScopeOf(key)) await convertIfLegacy(key)
      return api(
        `/api/panel/pools/${encodeURIComponent(pool.id)}/keys/${encodeURIComponent(key.id)}`,
        { method: 'DELETE' }
      )
    },
    onSuccess: async () => {
      toast.success('已解绑密钥')
      setUnbindTarget(null)
      await invalidateAll()
    },
    onError: (err: Error) => toast.error(err.message),
  })

  return (
    <div className='space-y-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div>
          <h3 className='text-sm font-semibold'>绑定 API 密钥</h3>
          <p className='text-xs text-muted-foreground'>
            这些密钥能用「{pool.name}」里的账号和 API 渠道。
          </p>
        </div>
        <div className='flex items-center gap-2'>
          <Button asChild size='sm' variant='outline'>
            <Link to='/keys'>前往密钥管理</Link>
          </Button>
          <Button
            size='sm'
            onClick={() => {
              setSelectedKeyId('')
              setAsDefault(false)
              setBindOpen(true)
            }}
            disabled={unboundKeys.length === 0}
          >
            <Plus className='size-3.5' aria-hidden='true' />
            绑定密钥
          </Button>
        </div>
      </div>

      {boundKeys.length === 0 ? (
        <div className='rounded-xl border border-dashed p-8 text-center text-sm text-muted-foreground'>
          <KeyRound
            className='mx-auto mb-2 size-6 opacity-50'
            aria-hidden='true'
          />
          暂无 API 密钥绑定到此分组池。
        </div>
      ) : (
        <div className='rounded-xl border bg-card'>
          <Table aria-label='绑定 API 密钥列表' className='m-cards'>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>Key 前缀</TableHead>
                <TableHead>使用顺序</TableHead>
                <TableHead>范围规则</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>限制</TableHead>
                <TableHead className='text-right'>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {boundKeys.map((row) => (
                <TableRow key={row.id}>
                  <TableCell data-m='head' className='font-medium'>
                    {row.name}
                  </TableCell>
                  <TableCell
                    data-m='full'
                    data-label='Key 前缀'
                    className='font-mono text-xs'
                  >
                    {row.masked}
                  </TableCell>
                  <TableCell data-label='使用顺序'>
                    <Badge variant={row.isDefault ? 'default' : 'outline'}>
                      {row.isDefault ? '优先使用' : '按默认顺序'}
                    </Badge>
                  </TableCell>
                  <TableCell data-label='范围规则'>
                    {!row.item ? (
                      '—'
                    ) : keyScopeView(row.item).kind === 'legacy' ? (
                      <Badge
                        variant='outline'
                        className='border-(--status-caution)/40 bg-(--status-caution-bg) text-(--status-caution)'
                      >
                        旧配置
                      </Badge>
                    ) : (
                      '新规则'
                    )}
                  </TableCell>
                  <TableCell data-m='end'>
                    {row.item ? (
                      <StatusMark tone={keyStatusTone(row.item)} />
                    ) : (
                      <Badge variant='outline'>{row.status}</Badge>
                    )}
                  </TableCell>
                  <TableCell
                    data-label='限制'
                    className='text-xs text-muted-foreground'
                  >
                    {row.maxConcurrency
                      ? `${row.maxConcurrency} 并发`
                      : '并发不限'}{' '}
                    · {row.rpm ? `RPM ${row.rpm}` : 'RPM 不限'}
                  </TableCell>
                  <TableCell data-m='full' className='text-right'>
                    {allKeys.some(
                      (k) => k.id === row.id && k.key_mode === 'image_only'
                    ) ? (
                      <Link className='text-primary underline' to='/keys'>
                        生图专属 · 前往密钥编辑
                      </Link>
                    ) : (
                      <Button
                        size='sm'
                        variant='destructive-outline'
                        aria-label={`解绑 ${row.name || row.id}`}
                        disabled={unbindMut.isPending || !row.item}
                        onClick={() => setUnbindTarget(row)}
                      >
                        <Unlink className='size-3.5' aria-hidden='true' />
                        解绑
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}

      <Dialog open={bindOpen} onOpenChange={setBindOpen}>
        <DialogContent className='sm:max-w-md'>
          <DialogHeader>
            <DialogTitle>绑定 API 密钥到「{pool.name}」</DialogTitle>
            <DialogDescription>
              密钥原有的范围不变，再加上本池里的账号和 API 渠道。
            </DialogDescription>
          </DialogHeader>
          <div className='space-y-4'>
            <div className='space-y-1.5'>
              <Label htmlFor='bind-key-select'>选择密钥</Label>
              <Select value={selectedKeyId} onValueChange={setSelectedKeyId}>
                <SelectTrigger id='bind-key-select'>
                  <SelectValue placeholder='选择一个 API 密钥' />
                </SelectTrigger>
                <SelectContent>
                  {bindable.map((k) => (
                    <SelectItem key={k.id} value={k.id}>
                      {k.name || k.id} · {maskApiKeyItem(k)}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            {legacyCount > 0 ? (
              <p className='text-xs text-muted-foreground'>
                另有 {legacyCount} 把旧配置密钥没有列出，请先到
                <Link className='text-primary underline' to='/keys'>
                  密钥页
                </Link>
                点「改用新规则」。
              </p>
            ) : null}
            <label className='flex cursor-pointer items-center gap-2 text-xs'>
              <Checkbox
                checked={asDefault}
                onCheckedChange={(v) => setAsDefault(v === true)}
              />
              优先使用本池，不够用时再用其他资源
            </label>
            {bindKey ? (
              <ScopeImpact
                name={bindKey.name || bindKey.id}
                impact={bindImpact}
              />
            ) : null}
          </div>
          <DialogFooter>
            <Button
              type='button'
              variant='outline'
              onClick={() => setBindOpen(false)}
            >
              取消
            </Button>
            <Button
              type='button'
              disabled={!bindImpact.ready || bindMut.isPending}
              loading={bindMut.isPending}
              onClick={() => bindMut.mutate()}
            >
              绑定密钥
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <ConfirmDialog
        open={!!unbindTarget}
        onOpenChange={(open) => {
          if (!open && !unbindMut.isPending) setUnbindTarget(null)
        }}
        title={
          unbindTarget
            ? `解绑密钥「${unbindTarget.name || unbindTarget.id}」`
            : ''
        }
        desc={
          unbindKey ? (
            unbindScope ? (
              <ScopeImpact
                name={unbindKey.name || unbindKey.id}
                impact={unbindImpact}
                empty={scopeIsEmpty(unbindScope)}
              />
            ) : (
              legacyUnbindText(unbindKey, pool)
            )
          ) : (
            ''
          )
        }
        disabled={!!unbindScope && !unbindImpact.ready}
        confirmText='解绑密钥'
        cancelBtnText='取消'
        destructive
        isLoading={unbindMut.isPending}
        handleConfirm={() => {
          if (unbindKey && !unbindMut.isPending) {
            unbindMut.mutate(unbindKey)
          }
        }}
      />
    </div>
  )
}

/** 操作前由后端算出这把密钥会多什么、少什么。 */
function useScopeImpact(
  open: boolean,
  key: ApiKeyItem | undefined,
  scope: KeyScope | null
) {
  const active = open && !!key && !!scope
  const query = useQuery({
    ...keyScopePreviewQueryOptions(
      scope ?? convertedScope({ id: '' }),
      key?.id
    ),
    enabled: active,
  })
  return {
    ready: active && !!query.data && !query.isError,
    data: query.data,
    failed: query.isError,
    retry: () => void query.refetch(),
  }
}

function ScopeImpact({
  name,
  impact,
  empty = false,
}: {
  name: string
  impact: ReturnType<typeof useScopeImpact>
  empty?: boolean
}) {
  const { data } = impact
  return (
    <div role='status' className='space-y-1 rounded-lg border p-3 text-sm'>
      <p className='font-medium'>受影响的密钥：{name}</p>
      {impact.failed ? (
        <div className='flex flex-wrap items-center gap-2'>
          影响范围没有加载出来，看到变化后才能继续。
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={impact.retry}
          >
            重新加载影响范围
          </Button>
        </div>
      ) : !data ? (
        <p>正在核对会多什么、少什么…</p>
      ) : (
        <p>
          {data.change
            ? scopeChangeText(data.change)
              ? `比现在${scopeChangeText(data.change)}。`
              : '能用的账号和渠道和现在一样。'
            : '暂时算不出增减。'}
          {empty
            ? ''
            : `操作后：${resourceCountText(data.account_count, data.channel_count)}。`}
        </p>
      )}
      {empty ? (
        <p className='text-destructive'>
          这是它唯一的资源来源，解绑后所有请求都会被拒绝，直到重新选择范围。
        </p>
      ) : null}
    </div>
  )
}

/** 旧配置仍按旧规则解绑，后果照实写。 */
function legacyUnbindText(key: ApiKeyItem, pool: SchedulerPool): string {
  const name = key.name || key.id
  if (key.scope_summary?.conversion?.reason === 'no_resources')
    return `受影响的密钥：${name}（旧配置）。它现在的请求都会被拒绝，解绑后仍然如此。`
  const rest = keyAllowedPoolIds(key).filter((id) => id !== pool.id).length
  if (rest)
    return `受影响的密钥：${name}（旧配置）。它不能再用「${pool.name}」，其余 ${rest} 个分组池仍按旧规则使用。`
  return key.pool_binding_mode === 'strict_pool'
    ? `受影响的密钥：${name}（旧配置）。「${pool.name}」是它唯一的分组池，解绑后所有请求都会被拒绝，直到重新选择范围。`
    : `受影响的密钥：${name}（旧配置）。「${pool.name}」是它唯一的分组池，解绑后不再受分组池限制，会按旧的平台范围放行，可能比现在更大。想精确控制，请先到密钥页改用新规则。`
}
