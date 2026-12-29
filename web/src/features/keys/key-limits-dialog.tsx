import {
  lazy,
  Suspense,
  useEffect,
  useId,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { keepPreviousData, useQuery } from '@tanstack/react-query'
import type {
  ApiKeyItem,
  ImagePolicy,
  KeyPlatform,
  KeyScope,
} from '@/types/panel-keys'
import type { Vm } from '@/types/panel-vm'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm, platformLabel, slotDisplayTitle } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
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
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { usersQueryOptions } from '@/features/users/queries'
import { keyExpiryText } from './key-format'
import { ICON, KeyPlatformIcon, RowIcon } from './key-icons'
import {
  keyDraftOf,
  parseModelList,
  scopeKey,
  type KeyDraft,
} from './key-payload'
import { KeyPoolPicker } from './key-pool-picker'
import {
  convertedScope,
  KEY_PLATFORM_LABELS,
  KEY_PLATFORMS,
  keyScopeView,
  scopeChangeText,
  scopeIsEmpty,
  scopeSentence,
} from './key-scope'
import { keyVmOptions } from './key-vm-selection'
import { keyGroupsQueryOptions, keyScopePreviewQueryOptions } from './queries'

const ImageKeyFields = lazy(() => import('./image-key-fields'))

const CONCURRENCY = [0, 1, 2, 4, 8, 16, 20, 32, 64]
const REQUESTS = [0, 1000, 5000, 10000, 50000, 100000]
const RPM = [0, 30, 60, 120, 300, 600]
const DAYS = [30, 7, 90, 365, 0]
/** 连续点选合并成一次预览请求。 */
const PREVIEW_DELAY_MS = 200

const AMOUNT_FIELDS = [
  'quota_usd',
  'rate_limit_5h',
  'rate_limit_1d',
  'rate_limit_7d',
] as const
type AmountField = (typeof AMOUNT_FIELDS)[number]
const WINDOWS: [AmountField, string][] = [
  ['rate_limit_5h', '每 5 小时'],
  ['rate_limit_1d', '每 1 天'],
  ['rate_limit_7d', '每 7 天'],
]
export const AMOUNT_ERROR = '金额要填 0 或更大的数字，留空表示不限'

/** 留空 = 不限（0）；写错时返回 null，不能悄悄变成不限。 */
export function parseAmount(raw: string): number | null {
  const text = raw.trim()
  if (!text) return 0
  const value = Number(text)
  return Number.isFinite(value) && value >= 0 ? value : null
}

function withCurrent(options: number[], current: number): number[] {
  return options.includes(current)
    ? options
    : [...options, current].sort((a, b) => a - b)
}

export type KeyLimitsDialogProps = {
  open: boolean
  onOpenChange: (open: boolean) => void
  /** 有值 = 编辑。每次打开由调用方换 key 重新挂载，所以只读一次。 */
  initial?: ApiKeyItem | null
  startImage?: boolean
  startName?: string
  isAdmin: boolean
  defaultConcurrency?: number
  pending: boolean
  saveError?: Error | null
  onSubmit: (draft: KeyDraft) => void
  vms?: Vm[]
  vmsReady?: boolean
  vmsError?: boolean
  onRetryVms?: () => void
  /** 更换用途并新建，沿用当前名称。 */
  onReissue?: (name: string) => void
}

export function KeyLimitsDialog({
  open,
  onOpenChange,
  initial = null,
  startImage = false,
  startName = '',
  isAdmin,
  defaultConcurrency,
  pending,
  saveError,
  onSubmit,
  vms = [],
  vmsReady = false,
  vmsError = false,
  onRetryVms,
  onReissue,
}: KeyLimitsDialogProps) {
  const uid = useId()
  const image = initial ? initial.key_mode === 'image_only' : startImage
  const [start] = useState(() => {
    const draft = keyDraftOf(initial, isAdmin)
    if (!initial) draft.name = startName
    const amounts = Object.fromEntries(
      AMOUNT_FIELDS.map((f) => [f, draft[f] ? String(draft[f]) : ''])
    ) as Record<AmountField, string>
    return { draft, amounts }
  })
  const [draft, setDraft] = useState(start.draft)
  const [amounts, setAmounts] = useState(start.amounts)
  /** 字符串 = 还不能保存的原因。 */
  const [policy, setPolicy] = useState<ImagePolicy | string>(
    '正在加载生图模型…'
  )
  const [imageTouched, setImageTouched] = useState(false)
  const [more, setMore] = useState(false)
  const [error, setError] = useState<{ field: string; text: string } | null>(
    null
  )
  const [leaving, setLeaving] = useState<null | 'close' | 'reissue'>(null)
  const submitting = useRef(false)
  useEffect(() => {
    if (!pending) submitting.current = false
  }, [pending, saveError])

  const scope = draft.scope
  const [settled, setSettled] = useState(scope)
  useEffect(() => {
    const timer = setTimeout(() => setSettled(scope), PREVIEW_DELAY_MS)
    return () => clearTimeout(timer)
  }, [scope])

  const view = initial ? keyScopeView(initial, isAdmin) : null
  // 后端不允许普通用户改动带分组池或 Google 的范围。
  const locked =
    !isAdmin &&
    !!initial &&
    (!!initial.scope_summary?.pool_ids.length ||
      !!initial.scope_summary?.platforms?.includes('google'))
  const pinning = draft.vmPin !== undefined
  const editable = !image && !locked && !pinning && scope !== null
  const [vmSearch, setVmSearch] = useState('')
  const vmOptions = pinning
    ? keyVmOptions(vms, isAdmin, scope?.owner_id ?? null)
    : []
  const selectedVm = vmOptions.find(
    ({ pin }) => pin.id === draft.vmPin?.id && pin.group === draft.vmPin.group
  )
  const vmBlocked = pinning && (vmsError || !vmsReady || !selectedVm)

  const pools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: open && isAdmin,
  })
  const users = useQuery({ ...usersQueryOptions(), enabled: open && isAdmin })
  const groups = useQuery({
    ...keyGroupsQueryOptions(),
    enabled: open && isAdmin && !image && more,
  })
  const preview = useQuery({
    ...keyScopePreviewQueryOptions(
      settled ?? convertedScope(initial ?? { id: '' }),
      initial?.id
    ),
    enabled: open && editable && settled !== null,
    placeholderData: keepPreviousData,
  })
  // 只有和当前选择对得上的结果才用来说明范围，旧结果不算。
  const fresh =
    settled === scope && !preview.isPlaceholderData && !preview.isError
      ? preview.data
      : undefined

  const scopeChanged = scopeKey(scope) !== scopeKey(start.draft.scope)
  const converting = view?.kind === 'legacy' && scope !== null
  // 改动已有密钥的范围时，先让人看到增减再允许保存。
  const awaitingChange =
    !!initial && editable && scopeChanged && !scopeIsEmpty(scope) && !fresh
  const dirty =
    JSON.stringify([draft, amounts]) !==
      JSON.stringify([start.draft, start.amounts]) || imageTouched
  const conflict =
    !!saveError &&
    'code' in saveError &&
    saveError.code === 'image_config_conflict'

  const patch = (next: Partial<KeyDraft>) => {
    setError(null)
    setDraft((d) => ({ ...d, ...next }))
  }
  const patchScope = (next: Partial<KeyScope>) => {
    setError(null)
    setDraft((d) => (d.scope ? { ...d, scope: { ...d.scope, ...next } } : d))
  }
  const poolName = (id: string) =>
    pools.data?.find((p) => p.id === id)?.name ||
    initial?.scope_summary?.pools?.find((p) => p.id === id)?.name ||
    id
  const userName = (id: string) =>
    users.data?.items?.find((u) => u.id === id)?.username || id

  const listedVms = vms.filter((vm) => {
    if (!scope) return false
    if (vm.gemini) return false
    const platform: KeyPlatform = isCodexVm(vm) ? 'openai' : 'anthropic'
    if (scope.platforms.length && !scope.platforms.includes(platform)) {
      return false
    }
    if (scope.owner_id && vm.owner_user_id !== scope.owner_id) return false
    return true
  })
  const listedVmIds = new Set(listedVms.map((vm) => vm.id))
  const selectedVms = scope?.allowed_vms ?? []
  const staleVms = selectedVms.filter((id) => !listedVmIds.has(id))

  function fail(field: string, text: string) {
    setError({ field, text })
    if (field === 'quota_usd' || field.startsWith('rate_limit')) setMore(true)
    if (typeof requestAnimationFrame === 'function')
      requestAnimationFrame(() =>
        document.getElementById(`${uid}-${field}`)?.focus()
      )
  }
  const errorProps = (field: string) =>
    error?.field === field
      ? { 'aria-invalid': true, 'aria-describedby': `${uid}-error` }
      : undefined
  const errorText = (...fields: string[]) =>
    error && fields.includes(error.field) ? (
      <p
        id={`${uid}-error`}
        role='alert'
        className='mt-1.5 text-xs text-destructive'
      >
        {error.text}
      </p>
    ) : null

  function leave(how: 'close' | 'reissue') {
    if (pending) return
    if (dirty) setLeaving(how)
    else finish(how)
  }
  function finish(how: 'close' | 'reissue') {
    setLeaving(null)
    if (how === 'reissue') onReissue?.(draft.name)
    else onOpenChange(false)
  }

  function submit() {
    if (
      pending ||
      submitting.current ||
      conflict ||
      awaitingChange ||
      vmBlocked
    )
      return
    if (initial && !dirty) {
      onOpenChange(false)
      return
    }
    if (!draft.name.trim()) {
      fail('name', '请填写名称，方便以后辨认。')
      return
    }
    if (editable && scopeIsEmpty(scope)) {
      fail(
        'scope',
        `请至少选一个平台${isAdmin ? '或分组池' : ''}，或改选「全部可用」。`
      )
      return
    }
    const values = {} as Record<AmountField, number>
    for (const field of AMOUNT_FIELDS) {
      const value = parseAmount(amounts[field])
      if (value === null) {
        fail(field, AMOUNT_ERROR)
        return
      }
      values[field] = value
    }
    if (image && typeof policy === 'string') return
    setError(null)
    submitting.current = true
    onSubmit({
      ...draft,
      ...values,
      ...(image && typeof policy !== 'string' ? { image: policy } : {}),
    })
  }

  const number = (
    field: 'quota_requests' | 'rpm',
    label: string,
    options: number[]
  ) => (
    <Pick
      id={`${uid}-${field}`}
      label={label}
      value={String(draft[field])}
      onChange={(v) => patch({ [field]: Number(v) })}
      options={withCurrent(options, draft[field]).map((n) => [
        String(n),
        n ? `${fmtNum(n)} 次` : '不限',
      ])}
    />
  )
  const amount = (field: AmountField, label: string) => (
    <div className='space-y-1.5'>
      <Label htmlFor={`${uid}-${field}`}>{label}</Label>
      <Input
        id={`${uid}-${field}`}
        inputMode='decimal'
        placeholder='不限'
        className='tabular-nums'
        value={amounts[field]}
        {...errorProps(field)}
        onChange={(e) => {
          setError(null)
          setAmounts((a) => ({ ...a, [field]: e.target.value }))
        }}
      />
      {errorText(field)}
    </div>
  )

  const sentence = pinning
    ? selectedVm && !vmsError
      ? {
          tone: 'ok' as const,
          text: `仅可使用 ${selectedVm.label}。`,
        }
      : {
          tone: 'warn' as const,
          text: draft.vmPin
            ? '无法确认已选 VM，请重新加载或选择。'
            : '请先勾选可用 VM。',
        }
    : locked
      ? {
          tone: 'ok' as const,
          text: '范围由管理员设置，保存其他设置不会改变它。',
        }
      : image
        ? typeof policy === 'string'
          ? { tone: 'warn' as const, text: policy }
          : {
              tone: 'ok' as const,
              text: `只能用 ${policy.allowed_models.length} 个生图模型，资源来自${policy.pool_binding_mode === 'all_resources' ? '全部可用账号' : `${policy.allowed_pool_ids.length} 个分组池`}。不能聊天。`,
            }
        : scope
          ? scopeSentence(scope, {
              isAdmin,
              poolName,
              ownerName: scope.owner_id ? userName(scope.owner_id) : undefined,
              preview: fresh,
            })
          : {
              tone: 'ok' as const,
              text: '范围保持不变，只保存其他设置。',
            }
  const changeText =
    initial && editable && scopeChanged && !scopeIsEmpty(scope) && fresh
      ? fresh.change
        ? scopeChangeText(fresh.change)
          ? `保存后比现在${scopeChangeText(fresh.change)}。`
          : '保存后能用的账号和渠道和现在一样。'
        : '暂时算不出保存后的增减。'
      : ''
  const windows = WINDOWS.filter(([f]) => parseAmount(amounts[f])).length
  const usd = parseAmount(amounts.quota_usd)
  const models = parseModelList(draft.allowed_models).length
  const moreText = [
    draft.expires_in_days === null
      ? initial?.expires_at
        ? `有效期 ${keyExpiryText(initial).text}`
        : '永不过期'
      : draft.expires_in_days
        ? `${draft.expires_in_days} 天后过期`
        : '永不过期',
    usd
      ? `上限 ${fmtUsd(usd)}`
      : draft.quota_requests
        ? `上限 ${fmtNum(draft.quota_requests)} 次`
        : '额度不限',
    draft.max_concurrency === null
      ? '默认并发'
      : draft.max_concurrency
        ? `并发 ${draft.max_concurrency}`
        : '并发不限',
    draft.rpm ? `每分钟 ${fmtNum(draft.rpm)} 次` : '',
    windows ? `${windows} 个时段上限` : '',
    image ? '' : models ? `限 ${models} 个模型` : '模型不限',
    draft.device_id_trust === 'untrusted' ? '中转' : '',
    scope?.owner_id ? `归属 ${userName(scope.owner_id)}` : '',
  ]
    .filter(Boolean)
    .join(' · ')

  const group = draft.group_id ?? initial?.group_id ?? 1
  const groupList = groups.data ?? []
  const ownerId = scope?.owner_id ?? initial?.owner_id ?? ''
  const owners = (users.data?.items ?? []).filter(
    (u) => u.enabled || u.id === ownerId
  )
  const title = initial ? '编辑密钥' : image ? '创建生图密钥' : '创建密钥'

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) leave('close')
      }}
    >
      <DialogContent className='flex max-h-[90dvh] flex-col gap-0 overflow-hidden p-0 max-sm:h-dvh max-sm:max-h-dvh max-sm:max-w-none max-sm:rounded-none max-sm:border-0 sm:max-w-2xl'>
        <DialogHeader className='px-4 pt-4 pb-3 text-start sm:px-6 sm:pt-5'>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription className='sr-only'>
            设置密钥的名称、能用的资源、额度和限速
          </DialogDescription>
        </DialogHeader>
        <form
          noValidate
          autoComplete='off'
          className='flex min-h-0 flex-1 flex-col'
          onSubmit={(e) => {
            e.preventDefault()
            submit()
          }}
        >
          <div className='min-h-0 flex-1 space-y-6 overflow-y-auto overscroll-contain px-4 pt-1 pb-5 sm:px-6'>
            <div className='space-y-1.5'>
              <Label htmlFor={`${uid}-name`}>名称</Label>
              <Input
                id={`${uid}-name`}
                required
                maxLength={100}
                value={draft.name}
                placeholder={image ? '例如：海报生成' : '例如：办公电脑'}
                {...errorProps('name')}
                onChange={(e) => patch({ name: e.target.value })}
              />
              {errorText('name')}
            </div>

            {image ? (
              <div
                onChange={() => setImageTouched(true)}
                onClick={(e) => {
                  if ((e.target as HTMLElement).closest('button'))
                    setImageTouched(true)
                }}
              >
                <Suspense fallback={<Skeleton className='h-48 w-full' />}>
                  <ImageKeyFields
                    initial={initial}
                    pools={pools.data}
                    poolsLoading={pools.isPending}
                    poolsError={pools.isError}
                    users={users.data?.items}
                    onPolicy={setPolicy}
                  />
                </Suspense>
              </div>
            ) : !scope || locked ? (
              <section className='space-y-2'>
                <h3 className='text-sm font-semibold'>能用什么</h3>
                <div className='space-y-2 rounded-lg border border-(--status-caution)/40 bg-(--status-caution-bg) p-3 text-sm'>
                  {locked ? (
                    <p>这把密钥的范围由管理员设置，你可以改其他设置。</p>
                  ) : view?.kind === 'legacy' ? (
                    <>
                      <p className='font-medium'>旧配置：{view.text}</p>
                      <p className='text-xs'>
                        {view.why}只改其他设置时，权限保持不变。
                      </p>
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        onClick={() =>
                          patch({ scope: convertedScope(initial!) })
                        }
                      >
                        改用新规则
                      </Button>
                    </>
                  ) : (
                    <p>
                      范围暂时读不出来，请稍后刷新再改。其他设置可以照常保存。
                    </p>
                  )}
                </div>
              </section>
            ) : (
              <section className='space-y-4'>
                <div className='space-y-2'>
                  <div className='flex flex-wrap items-center justify-between gap-2'>
                    <h3 className='text-sm font-semibold'>能用什么</h3>
                    {converting ? (
                      <Button
                        type='button'
                        size='sm'
                        variant='ghost'
                        onClick={() => patch({ scope: null })}
                      >
                        恢复旧配置
                      </Button>
                    ) : null}
                  </div>
                  {converting && view.kind === 'legacy' ? (
                    <p className='text-xs text-(--status-caution)'>
                      原来是旧配置：{view.text}。{view.why}
                    </p>
                  ) : null}
                  <ChoiceTiles<KeyScope['access_mode'] | 'vm'>
                    label='能用什么'
                    className={initial ? undefined : 'sm:grid-cols-3'}
                    value={pinning ? 'vm' : scope.access_mode}
                    onChange={(access_mode) => {
                      if (access_mode === 'vm') {
                        setVmSearch('')
                        patch({ vmPin: null })
                        return
                      }
                      patch({
                        vmPin: undefined,
                        scope: {
                          ...scope,
                          access_mode,
                          ...(access_mode === 'all'
                            ? { platforms: [], allowed_vms: [] }
                            : {}),
                        },
                      })
                    }}
                    choices={[
                      {
                        value: 'all',
                        title: '全部可用',
                        detail: isAdmin
                          ? '全部账号，含以后新增的；不含 API 渠道'
                          : '全部 Anthropic 和 OpenAI 账号，含以后新增的',
                      },
                      {
                        value: 'scoped',
                        title: '指定范围',
                        detail: isAdmin
                          ? '按平台选，也可以只选分组池'
                          : '按平台选',
                      },
                      ...(initial
                        ? []
                        : [
                            {
                              value: 'vm' as const,
                              title: '可用 VM',
                              detail: '按单台 VM 限制（OAuth 槽位）',
                            },
                          ]),
                    ]}
                  />
                </div>

                {pinning ? (
                  <fieldset className='space-y-2'>
                    <legend className='mb-2 text-sm font-medium'>
                      可用 VM（已选 {selectedVm ? 1 : 0} / {vmOptions.length}）
                    </legend>
                    {vmsError ? (
                      <div
                        role='alert'
                        className='flex items-center gap-2 text-sm'
                      >
                        可用 VM 加载失败
                        <Button
                          type='button'
                          variant='outline'
                          size='sm'
                          onClick={onRetryVms}
                        >
                          重新加载
                        </Button>
                      </div>
                    ) : !vmsReady ? (
                      <p role='status' className='text-sm'>
                        正在加载可用 VM 列表…
                      </p>
                    ) : !vmOptions.length ? (
                      <p className='text-sm text-muted-foreground'>
                        当前归属下没有可用 VM。
                        {isAdmin ? '可在下方更多设置中更换资源归属。' : ''}
                      </p>
                    ) : (
                      <>
                        <Input
                          type='search'
                          aria-label='搜索可用 VM'
                          placeholder='搜索编号、邮箱或名称'
                          value={vmSearch}
                          onChange={(e) => setVmSearch(e.target.value)}
                        />
                        <div className='max-h-52 overflow-y-auto overscroll-contain rounded-md border p-1'>
                          {vmOptions
                            .filter(({ label }) =>
                              label
                                .toLowerCase()
                                .includes(vmSearch.trim().toLowerCase())
                            )
                            .map(({ pin, label }) => (
                              <label
                                key={pin.id}
                                className='flex cursor-pointer items-center gap-2 rounded px-2 py-2 text-sm break-all hover:bg-muted has-checked:bg-select-surface'
                              >
                                <input
                                  type='radio'
                                  name={`${uid}-vm`}
                                  value={pin.id}
                                  checked={selectedVm?.pin.id === pin.id}
                                  onChange={() => patch({ vmPin: pin })}
                                />
                                {label}
                              </label>
                            ))}
                          <p className='hidden p-2 text-sm text-muted-foreground only:block'>
                            没有匹配的 VM
                          </p>
                        </div>
                      </>
                    )}
                  </fieldset>
                ) : scope.access_mode === 'scoped' ? (
                  <fieldset
                    id={`${uid}-scope`}
                    tabIndex={-1}
                    className='outline-none motion-safe:animate-in motion-safe:duration-200 motion-safe:fade-in-0'
                    {...errorProps('scope')}
                  >
                    <legend className='mb-2 text-sm font-medium'>
                      平台
                      <span className='font-normal text-muted-foreground'>
                        （可多选，选中即可用该平台全部账号）
                      </span>
                    </legend>
                    <div className='grid gap-2 sm:grid-cols-3'>
                      {KEY_PLATFORMS.filter(
                        (p) => isAdmin || p !== 'google'
                      ).map((p) => (
                        <PlatformTile
                          key={p}
                          platform={p}
                          count={preview.data?.platforms[p]}
                          loading={preview.isPending}
                          checked={scope.platforms.includes(p)}
                          onChange={(on) => {
                            const platforms = KEY_PLATFORMS.filter((x) =>
                              x === p ? on : scope.platforms.includes(x)
                            )
                            patchScope({
                              platforms,
                              allowed_vms: (scope.allowed_vms ?? []).filter(
                                (id) => {
                                  const vm = vms.find((item) => item.id === id)
                                  return (
                                    !vm ||
                                    !platforms.length ||
                                    platforms.includes(
                                      isCodexVm(vm) ? 'openai' : 'anthropic'
                                    )
                                  )
                                }
                              ),
                            })
                          }}
                        />
                      ))}
                    </div>
                  </fieldset>
                ) : null}

                {isAdmin && !pinning ? (
                  <KeyPoolPicker
                    pools={pools.data}
                    loading={pools.isPending}
                    failed={pools.isError}
                    onRetry={() => void pools.refetch()}
                    selected={scope.allowed_pool_ids}
                    poolName={poolName}
                    counts={fresh?.pools}
                    onChange={(ids) =>
                      patchScope({
                        allowed_pool_ids: ids,
                        ...(scope.default_pool_id &&
                        !ids.includes(scope.default_pool_id)
                          ? { default_pool_id: null }
                          : {}),
                      })
                    }
                  />
                ) : null}
                {!pinning ? (
                  <VmScopePicker
                    uid={uid}
                    listed={listedVms}
                    selected={selectedVms}
                    stale={staleVms}
                    ready={vmsReady}
                    failed={vmsError}
                    onChange={(ids) => patchScope({ allowed_vms: ids })}
                  />
                ) : null}
                {errorText('scope')}
              </section>
            )}

            <Collapsible
              open={more}
              onOpenChange={setMore}
              className='rounded-lg border bg-card'
            >
              <CollapsibleTrigger className='flex w-full items-center justify-between gap-3 rounded-lg px-3 py-2.5 text-start outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'>
                <span className='min-w-0'>
                  <span className='block text-sm font-medium'>更多设置</span>
                  <span className='block text-xs text-muted-foreground'>
                    {moreText}
                  </span>
                </span>
                <RowIcon
                  d={ICON.down}
                  className={cn(
                    'size-4 shrink-0 transition-transform duration-200 motion-reduce:transition-none',
                    more && 'rotate-180'
                  )}
                />
              </CollapsibleTrigger>
              <CollapsibleContent className='space-y-5 px-3 pt-1 pb-4'>
                <Group title='额度与有效期'>
                  <Pick
                    id={`${uid}-days`}
                    label='有效期'
                    value={
                      draft.expires_in_days === null
                        ? 'keep'
                        : String(draft.expires_in_days)
                    }
                    onChange={(v) =>
                      patch({
                        expires_in_days: v === 'keep' ? null : Number(v),
                      })
                    }
                    options={[
                      ...(initial
                        ? [
                            [
                              'keep',
                              `保持不变（${keyExpiryText(initial).text}）`,
                            ] as [string, string],
                          ]
                        : []),
                      ...DAYS.map((n): [string, string] => [
                        String(n),
                        n ? `${initial ? '从今天起 ' : ''}${n} 天` : '永不过期',
                      ]),
                    ]}
                  />
                  {amount('quota_usd', '总金额上限（美元）')}
                  {number('quota_requests', '总请求次数', REQUESTS)}
                  {isAdmin && !image ? (
                    <Pick
                      id={`${uid}-group`}
                      label='计费分组'
                      value={String(group)}
                      disabled={!groups.data}
                      hint={
                        groups.isError
                          ? '分组列表没有加载出来，暂时不能修改。'
                          : undefined
                      }
                      onChange={(v) => patch({ group_id: Number(v) })}
                      options={[
                        ...(groupList.some((g) => g.id === group)
                          ? []
                          : [
                              [String(group), `分组 ${group}`] as [
                                string,
                                string,
                              ],
                            ]),
                        ...groupList.map((g): [string, string] => [
                          String(g.id),
                          `${g.name}（${g.rate_multiplier}×）`,
                        ]),
                      ]}
                    />
                  ) : null}
                </Group>

                <Group title='速率'>
                  <Pick
                    id={`${uid}-concurrency`}
                    label='同时进行的请求'
                    value={
                      draft.max_concurrency === null
                        ? 'default'
                        : String(draft.max_concurrency)
                    }
                    onChange={(v) =>
                      patch({
                        max_concurrency: v === 'default' ? null : Number(v),
                      })
                    }
                    options={[
                      ...(initial
                        ? []
                        : [
                            [
                              'default',
                              defaultConcurrency == null
                                ? '跟随系统默认'
                                : `跟随系统默认（${defaultConcurrency || '不限'}）`,
                            ] as [string, string],
                          ]),
                      ...withCurrent(
                        CONCURRENCY,
                        draft.max_concurrency ?? 0
                      ).map((n): [string, string] => [
                        String(n),
                        n ? `${n} 个` : '不限',
                      ]),
                    ]}
                  />
                  {number('rpm', '每分钟请求', RPM)}
                  <fieldset className='sm:col-span-2'>
                    <legend className='mb-2 text-sm font-medium'>
                      时段金额上限（美元）
                    </legend>
                    <div className='grid gap-3 sm:grid-cols-3'>
                      {WINDOWS.map(([field, label]) => (
                        <div key={field}>{amount(field, label)}</div>
                      ))}
                    </div>
                  </fieldset>
                </Group>

                {image ? null : (
                  <Group title='模型与客户端'>
                    <div className='space-y-1.5 sm:col-span-2'>
                      <Label htmlFor={`${uid}-models`}>只允许这些模型</Label>
                      <Input
                        id={`${uid}-models`}
                        value={draft.allowed_models}
                        placeholder='留空表示不限'
                        aria-describedby={`${uid}-models-hint`}
                        onChange={(e) =>
                          patch({ allowed_models: e.target.value })
                        }
                      />
                      <p
                        id={`${uid}-models-hint`}
                        className='text-xs text-muted-foreground'
                      >
                        填客户端请求里写的模型名，用逗号分隔；名单外的模型返回
                        400。
                      </p>
                    </div>
                    {isAdmin && !pinning && scope?.allowed_pool_ids.length ? (
                      <Pick
                        id={`${uid}-priority`}
                        label='先用哪个分组池'
                        hint='只影响先后，不影响能用什么。'
                        value={scope.default_pool_id ?? 'none'}
                        onChange={(v) =>
                          patchScope({
                            default_pool_id: v === 'none' ? null : v,
                          })
                        }
                        options={[
                          ['none', '不指定（先账号，后 API 渠道）'],
                          ...scope.allowed_pool_ids.map(
                            (id): [string, string] => [id, poolName(id)]
                          ),
                        ]}
                      />
                    ) : null}
                    {isAdmin ? (
                      <label className='flex min-h-6 cursor-pointer items-start gap-2 text-sm sm:col-span-2 pointer-coarse:min-h-11'>
                        <input
                          type='checkbox'
                          className='mt-0.5 size-4 shrink-0'
                          checked={draft.device_id_trust === 'untrusted'}
                          onChange={(e) =>
                            patch({
                              device_id_trust: e.target.checked
                                ? 'untrusted'
                                : 'trusted',
                            })
                          }
                        />
                        <span>
                          用于中转，不信任客户端上报的设备 ID
                          <span className='block text-xs text-muted-foreground'>
                            多个终端用户共用这把密钥时勾选：不按设备封禁，会话封禁、拒答指纹和相似拦截照常。
                          </span>
                        </span>
                      </label>
                    ) : null}
                  </Group>
                )}

                {isAdmin && !image ? (
                  <Group title='归属'>
                    <Pick
                      id={`${uid}-owner`}
                      label='资源归属'
                      hint={
                        !scope
                          ? '改用新规则后才能更换归属。'
                          : users.isError
                            ? '用户列表没有加载出来，暂时不能修改。'
                            : '密钥只能用归属方名下的资源。'
                      }
                      disabled={!scope || !users.data}
                      value={ownerId || 'platform'}
                      onChange={(v) => {
                        if (pinning) patch({ vmPin: null })
                        patchScope({ owner_id: v === 'platform' ? null : v })
                      }}
                      options={[
                        ['platform', '平台资源'],
                        ...(ownerId && !owners.some((u) => u.id === ownerId)
                          ? [[ownerId, ownerId] as [string, string]]
                          : []),
                        ...owners.map((u): [string, string] => [
                          u.id,
                          u.username,
                        ]),
                      ]}
                    />
                  </Group>
                ) : null}

                {isAdmin && initial && onReissue ? (
                  <Group title='用途'>
                    <div className='flex flex-wrap items-center gap-3 text-sm sm:col-span-2'>
                      {image ? '生图专属密钥' : '普通密钥'}
                      ，创建后不能直接更换。
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        disabled={pending}
                        onClick={() => leave('reissue')}
                      >
                        更换用途并新建
                      </Button>
                    </div>
                  </Group>
                ) : null}
              </CollapsibleContent>
            </Collapsible>
          </div>

          <div className='space-y-3 border-t bg-card px-4 pt-3 pb-[max(0.875rem,env(safe-area-inset-bottom))] sm:px-6'>
            <div role='status' className='flex items-start gap-2 text-sm'>
              {sentence.tone === 'ok' ? (
                <RowIcon
                  d={ICON.ok}
                  className='mt-0.5 size-4 shrink-0 text-(--status-ok)'
                />
              ) : (
                <RowIcon
                  d={ICON.warn}
                  className='mt-0.5 size-4 shrink-0 text-(--status-caution)'
                />
              )}
              <div className='min-w-0 break-words'>
                {sentence.text}
                {changeText ? (
                  <span className='block text-xs text-(--status-caution)'>
                    {changeText}
                  </span>
                ) : null}
                {editable && preview.isError ? (
                  <span className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                    资源数量没有加载出来
                    {awaitingChange ? '，看到增减后才能保存' : ''}。
                    <Button
                      type='button'
                      size='sm'
                      variant='ghost'
                      onClick={() => void preview.refetch()}
                    >
                      重新加载数量
                    </Button>
                  </span>
                ) : awaitingChange ? (
                  <span className='block text-xs text-muted-foreground'>
                    正在核对保存后的增减…
                  </span>
                ) : null}
              </div>
            </div>
            {saveError ? (
              <p
                role='alert'
                className='rounded-md border border-destructive/40 px-3 py-2 text-sm text-destructive'
              >
                没有保存成功：{saveError.message}
              </p>
            ) : null}
            <DialogFooter>
              <Button
                type='button'
                variant='outline'
                disabled={pending}
                onClick={() => leave('close')}
              >
                取消
              </Button>
              <Button
                type='submit'
                loading={pending}
                disabled={
                  pending ||
                  conflict ||
                  awaitingChange ||
                  vmBlocked ||
                  (image && typeof policy === 'string')
                }
              >
                {initial ? '保存密钥' : title}
              </Button>
            </DialogFooter>
          </div>
        </form>
        <ConfirmDialog
          open={leaving !== null}
          onOpenChange={(next) => {
            if (!next) setLeaving(null)
          }}
          title='放弃未保存的修改？'
          desc='关闭后，刚才填的内容不会保留。'
          confirmText='放弃修改'
          cancelBtnText='继续编辑'
          destructive
          handleConfirm={() => {
            if (leaving) finish(leaving)
          }}
        />
      </DialogContent>
    </Dialog>
  )
}

function Group({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className='space-y-3 border-t pt-3'>
      <h3 className='text-sm font-semibold'>{title}</h3>
      <div className='grid gap-3 sm:grid-cols-2'>{children}</div>
    </section>
  )
}

function Pick({
  id,
  label,
  value,
  options,
  onChange,
  disabled,
  hint,
}: {
  id: string
  label: string
  value: string
  options: [value: string, label: string][]
  onChange: (value: string) => void
  disabled?: boolean
  hint?: string
}) {
  return (
    <div className='min-w-0 space-y-1.5'>
      <Label htmlFor={id}>{label}</Label>
      <Select value={value} onValueChange={onChange} disabled={disabled}>
        <SelectTrigger
          id={id}
          className='w-full'
          aria-describedby={hint ? `${id}-hint` : undefined}
        >
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {options.map(([v, text]) => (
            <SelectItem key={v} value={v}>
              {text}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {hint ? (
        <p id={`${id}-hint`} className='text-xs text-muted-foreground'>
          {hint}
        </p>
      ) : null}
    </div>
  )
}

function PlatformTile({
  platform,
  count,
  loading,
  checked,
  onChange,
}: {
  platform: KeyPlatform
  count: number | null | undefined
  loading: boolean
  checked: boolean
  onChange: (on: boolean) => void
}) {
  return (
    <label className='relative flex min-h-11 cursor-pointer flex-col gap-0.5 rounded-lg border bg-card py-2.5 ps-3 pe-9 hover:border-select-border/60 has-[:checked]:border-select-border has-[:checked]:bg-select-surface has-[:focus-visible]:ring-[3px] has-[:focus-visible]:ring-select-border/40'>
      <input
        type='checkbox'
        className='sr-only'
        checked={checked}
        onChange={(e) => onChange(e.target.checked)}
      />
      <span
        className={cn(
          'flex items-center gap-2 text-sm font-medium',
          checked && 'text-select-fg'
        )}
      >
        <KeyPlatformIcon platform={platform} className='size-4' />
        {KEY_PLATFORM_LABELS[platform]}
      </span>
      <span className='text-xs text-muted-foreground tabular-nums'>
        {count != null ? `${count} 个账号` : loading ? '正在统计…' : '账号数 —'}
      </span>
      <span
        aria-hidden='true'
        className={cn(
          'absolute top-3 right-3 inline-flex size-4 items-center justify-center rounded border',
          checked
            ? 'border-select-solid bg-select-solid text-select-solid-fg'
            : 'border-muted-foreground/60'
        )}
      >
        {checked ? <RowIcon d={ICON.check} className='size-3' /> : null}
      </span>
    </label>
  )
}

function VmScopePicker({
  uid,
  listed,
  selected,
  stale,
  ready,
  failed,
  onChange,
}: {
  uid: string
  listed: Vm[]
  selected: string[]
  stale: string[]
  ready: boolean
  failed: boolean
  onChange: (ids: string[]) => void
}) {
  const toggle = (id: string, checked: boolean) =>
    onChange(
      checked
        ? [...new Set([...selected, id])]
        : selected.filter((value) => value !== id)
    )
  return (
    <fieldset className='space-y-1.5 sm:col-span-2'>
      <div className='flex items-center justify-between gap-2'>
        <legend className='text-sm font-medium'>绑定 VM 槽位</legend>
        {listed.length > 0 && ready ? (
          <div className='flex items-center gap-2 text-xs'>
            <button
              type='button'
              className='text-primary hover:underline'
              onClick={() =>
                onChange([
                  ...new Set([...selected, ...listed.map((vm) => vm.id)]),
                ])
              }
            >
              全选
            </button>
            <button
              type='button'
              className='text-muted-foreground hover:underline'
              onClick={() => onChange([])}
            >
              清空
            </button>
          </div>
        ) : null}
      </div>
      <p className='text-xs text-muted-foreground'>
        留空时沿用上方选择的范围，勾选后只允许使用选中的 VM。
      </p>
      <div className='max-h-48 space-y-1 overflow-y-auto rounded-md border p-2'>
        {!ready && !failed ? (
          <div className='space-y-1.5 py-1' role='status' aria-busy='true'>
            <Skeleton className='h-5 w-full' />
            <Skeleton className='h-5 w-4/5' />
          </div>
        ) : failed && listed.length === 0 ? (
          <p className='text-xs text-destructive'>VM 列表加载失败</p>
        ) : listed.length === 0 ? (
          <p className='text-xs text-muted-foreground'>当前范围没有可选 VM</p>
        ) : (
          listed.map((vm) => {
            const id = `${uid}-vm-${vm.id}`
            return (
              <label
                key={vm.id}
                htmlFor={id}
                className='flex min-h-7 cursor-pointer items-center gap-2 text-sm'
              >
                <input
                  id={id}
                  type='checkbox'
                  className='size-3.5'
                  checked={selected.includes(vm.id)}
                  disabled={!ready}
                  onChange={(event) => toggle(vm.id, event.target.checked)}
                />
                <span className='truncate'>{slotDisplayTitle(vm)}</span>
                <span className='text-xs text-muted-foreground'>
                  {platformLabel(vm)}
                </span>
              </label>
            )
          })
        )}
        {stale.length ? (
          <p className='pt-1 text-xs text-muted-foreground'>
            当前列表中找不到已选槽位：{stale.join(', ')}
          </p>
        ) : null}
      </div>
    </fieldset>
  )
}
