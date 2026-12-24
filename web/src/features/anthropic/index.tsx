import {
  type ReactNode,
  Suspense,
  lazy,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type {
  ApiEndpoint,
  ApiEndpointsPayload,
} from '@/types/panel-api-endpoints'
import { toast } from 'sonner'
import { ApiError, api } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { apiEndpointsQueryOptions } from '@/features/api-endpoints/queries'
import { proxyLabel } from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import {
  applyConsoleResults,
  type ConsoleResult,
  type KeyResult,
  endpointHasTestableKey,
} from './console-results'
import {
  type AuthScheme,
  API_DEFAULTS,
  DEFAULT_MAX_CONCURRENCY,
  MAX_CONCURRENCY_ERR,
  type ApiProtocol,
  type BodyPolicy,
  DIRECT,
  type EndpointDraft,
  activeKeyCooldowns,
  asBodyPolicy,
  draftFromStored,
  endpointBodyPolicyRequest,
  endpointDeleteRequest,
  removeEndpointRow,
  endpointModelRequest,
  endpointSaveRequest,
  parseMaxConcurrency,
  patchCachedApiEndpoint,
} from './endpoint-save'

const ProxyPopover = lazy(() => import('./proxy-popover'))

const MAX_TOKENS_ERR = 'max_tokens 必须是正整数（≥ 1）'
const SPIN_D =
  'M3 12a9 9 0 0 1 15-6.7L21 8M21 3v5h-5M21 12a9 9 0 0 1-15 6.7L3 16M8 16H3v5'

function MiniIcon({ d, cls = 'size-4' }: { d: string; cls?: string }) {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className={cls}
      aria-hidden='true'
    >
      <path d={d} />
    </svg>
  )
}

function Tip({
  text,
  wrap = true,
  children,
}: {
  text?: string
  wrap?: boolean
  children: ReactNode
}) {
  return text ? (
    <Tooltip>
      <TooltipTrigger asChild>
        {wrap ? (
          <span tabIndex={0} className='inline-flex cursor-not-allowed'>
            {children}
          </span>
        ) : (
          children
        )}
      </TooltipTrigger>
      <TooltipContent>{text}</TooltipContent>
    </Tooltip>
  ) : (
    children
  )
}

const SR_LBL = 'mb-1 block text-xs text-muted-foreground @2xl/content:sr-only'
const FORM_LBL = 'mb-1 block text-sm leading-none font-medium'
const EP_GRID =
  'grid gap-2 @2xl/content:grid-cols-[minmax(10rem,1.1fr)_8rem_minmax(0,1.4fr)_8rem_auto]'
const POST_HDR = { 'content-type': 'application/json' }
const onErr = (e: Error) => toast.error(e.message)

function focusLater(el?: HTMLElement | null) {
  if (el?.isConnected && typeof requestAnimationFrame === 'function')
    requestAnimationFrame(() => el.focus())
}

type ModelList = {
  models?: { id?: string; name?: string; alias?: string }[]
  item?: { models?: { name: string; alias: string }[] }
}

function freshEndpoint(protocol: ApiProtocol = 'anthropic'): EndpointDraft {
  return {
    id: randomUUID(),
    protocol,
    riskReviewEnabled: false,
    bodyPolicy: 'caller',
    maxConcurrency: DEFAULT_MAX_CONCURRENCY,
    ...API_DEFAULTS[protocol],
    apiKey: '',
    proxyId: DIRECT,
  }
}

function buildInitialEndpoints(items?: ApiEndpoint[]): EndpointDraft[] {
  const rows = (items || []).map(draftFromStored)
  for (const kind of ['anthropic', 'openai', 'gemini'] as const) {
    if (!rows.some((item) => item.protocol === kind))
      rows.push(freshEndpoint(kind))
  }
  return rows
}

export function AnthropicConsolePage() {
  const qc = useQueryClient()
  const proxies = useQuery(proxiesQueryOptions())
  const stored = useQuery(apiEndpointsQueryOptions())
  const options = (proxies.data?.proxies || []).filter((item) => item.id)
  const [loaded, setLoaded] = useState(() => Boolean(stored.data))
  const retryFocusRef = useRef(false)
  const firstInputRef = useRef<HTMLInputElement>(null)
  const [protocol, setProtocol] = useState<ApiProtocol>('anthropic')
  const [allEndpoints, setEndpoints] = useState<EndpointDraft[]>(() =>
    stored.data
      ? buildInitialEndpoints(stored.data.items)
      : [
          freshEndpoint('anthropic'),
          freshEndpoint('openai'),
          freshEndpoint('gemini'),
        ]
  )
  const endpoints = useMemo(
    () => allEndpoints.filter((item) => item.protocol === protocol),
    [allEndpoints, protocol]
  )
  const defaultUrl = API_DEFAULTS[protocol].baseUrl
  const [removeId, setRemoveId] = useState<string | null>(null)
  const [inFlight, setInFlight] = useState<string[]>([])
  const inFlightRef = useRef(new Set<string>())
  const moreTriggerRefs = useRef<Record<string, HTMLButtonElement | null>>({})
  const confirmReturnFocusRef = useRef<HTMLElement | null>(null)
  const [openProxy, setOpenProxy] = useState<string | null>(null)
  const epKey = apiEndpointsQueryOptions().queryKey
  const [selectedModel, setModel] = useState('')
  const models = useMemo(
    () => [
      ...new Set(
        endpoints
          .flatMap((endpoint) => [
            ...(endpoint.savedModels || []),
            ...(endpoint.fetchedModels || []),
          ])
          .map((name) => name.trim())
          .filter(Boolean)
      ),
    ],
    [endpoints]
  )
  const model =
    models.length && !models.includes(selectedModel) ? models[0] : selectedModel
  const uid = useId()
  const maxTokensRef = useRef<HTMLInputElement>(null)
  const [maxTokens, setMaxTokens] = useState('256')
  const [maxTokensError, setMaxTokensError] = useState('')
  const [message, setMessage] = useState('Hi')
  const [testing, setTesting] = useState<number | 'all' | null>(null)
  const [results, setResults] = useState<Record<string, KeyResult>>({})
  const [now, setNow] = useState(() => Date.now())
  const hasActiveCooldown = useMemo(() => {
    const storedById = new Map(
      (stored.data?.items || []).map((ep) => [ep.id, ep.api_key_entries])
    )
    return endpoints.some(
      (item) =>
        activeKeyCooldowns(
          (item.storedId ? storedById.get(item.storedId) : undefined) ??
            item.keyEntries,
          now
        ).length > 0
    )
  }, [endpoints, now, stored.data])
  useEffect(() => {
    if (!hasActiveCooldown) return
    const timer = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(timer)
  }, [hasActiveCooldown])
  useEffect(() => {
    if (loaded || !stored.data) return
    setEndpoints(buildInitialEndpoints(stored.data.items))
    setLoaded(true)
  }, [loaded, stored.data])

  useEffect(() => {
    if (!retryFocusRef.current || !loaded || stored.error) return
    retryFocusRef.current = false
    firstInputRef.current?.focus()
  }, [loaded, stored.error])

  function mapRow(id: string, fn: (row: EndpointDraft) => EndpointDraft) {
    setEndpoints((c) => c.map((r) => (r.id === id ? fn(r) : r)))
  }

  function syncEps() {
    return qc.invalidateQueries({ queryKey: epKey })
  }

  function patchEndpoint(id: string, patch: Partial<EndpointDraft>) {
    mapRow(id, (item) => {
      const changed = (
        ['baseUrl', 'authScheme', 'apiKey', 'proxyId'] as const
      ).some((f) => f in patch && patch[f] !== item[f])
      return {
        ...item,
        ...(changed ? { fetchedModels: undefined } : {}),
        ...patch,
      }
    })
  }

  function proxyName(id: string) {
    if (id === DIRECT) return '直连'
    const found = options.find((item) => item.id === id)
    return found ? proxyLabel(found) : '代理不可用'
  }

  function storeResults(data: ConsoleResult, index: number | null) {
    setResults((current) =>
      applyConsoleResults(
        endpoints,
        (row) => endpointHasTestableKey(endpoints[row]),
        current,
        data,
        index
      )
    )
  }

  const send = useMutation({
    mutationFn: (index: number | null) =>
      api<ConsoleResult>('/api/panel/api/messages', {
        method: 'POST',
        headers: POST_HDR,
        body: JSON.stringify({
          model: model.trim(),
          max_tokens: Number(maxTokens),
          message,
          keys: endpoints.map((item) => ({
            protocol,
            base_url: item.baseUrl.trim() || defaultUrl,
            auth_scheme: item.authScheme,
            api_key: item.apiKey.trim(),
            key_id: item.apiKey.trim() ? '' : item.keyId || '',
            proxy_id: item.proxyId === DIRECT ? '' : item.proxyId,
          })),
          ...(index == null ? {} : { key_index: index }),
        }),
      }),
    onMutate: (index) => setTesting(index == null ? 'all' : index),
    onSettled: () => setTesting(null),
    onSuccess: (data, index) => {
      storeResults(data, index)
      if (data.ok === false)
        toast.error(data.error || `上游返回 ${data.status || ''}`)
    },
    onError: onErr,
  })

  function markFlight(keys: string[], active: boolean) {
    keys.forEach((k) =>
      active ? inFlightRef.current.add(k) : inFlightRef.current.delete(k)
    )
    setInFlight([...inFlightRef.current])
  }

  const fetchModels = useMutation({
    mutationFn: ({
      endpoint,
    }: {
      endpoint: EndpointDraft
      bottom: boolean
    }) => {
      const request = endpointModelRequest(endpoint)
      return api<ModelList>(request.path, {
        method: 'POST',
        body: JSON.stringify(request.body),
      }).then((data) => ({ data, endpoint, request }))
    },
    onSettled: (_d, _e, v) =>
      markFlight(
        v.bottom ? [`f:${v.endpoint.id}`, 'fb'] : [`f:${v.endpoint.id}`],
        false
      ),
    onSuccess: ({ data, endpoint, request }) => {
      const ids = [
        ...new Set(
          (data.models || [])
            .map((m) => (m.alias || m.name || m.id || '').trim())
            .filter(Boolean)
        ),
      ]
      mapRow(endpoint.id, (row) =>
        JSON.stringify(endpointModelRequest(row)) !== JSON.stringify(request)
          ? row
          : request.apply
            ? {
                ...row,
                savedModels: (data.item?.models || []).map(
                  (m) => m.alias || m.name
                ),
                fetchedModels: undefined,
              }
            : { ...row, fetchedModels: ids }
      )
      if (!ids.length) toast.error('上游没有返回模型')
      else if (request.apply) toast.success(`已保存 ${ids.length} 个上游模型`)
      else toast.success(`获取到 ${ids.length} 个模型，保存渠道后生效`)
      if (request.apply) syncEps()
    },
    onError: onErr,
  })
  const save = useMutation({
    mutationFn: (item: EndpointDraft) => {
      const request = endpointSaveRequest(item, model)
      return api<{ item?: ApiEndpoint }>(request.path, {
        method: request.method,
        headers: POST_HDR,
        body: JSON.stringify(request.body),
      })
    },
    onSettled: (_d, _e, item) => markFlight([`s:${item.id}`], false),
    onSuccess: async (data, item) => {
      const saved = data.item
      if (saved?.id) {
        const savedBodyPolicy = asBodyPolicy(
          saved.body_policy ?? item.bodyPolicy
        )
        const savedMaxConcurrency = String(
          saved.max_concurrency ?? item.maxConcurrency
        )
        mapRow(item.id, (row) => ({
          ...row,
          storedId: saved.id,
          keyId: saved.api_key_entries?.[0]?.id || row.keyId,
          keyEntries: saved.api_key_entries as EndpointDraft['keyEntries'],
          apiKey: '',
          fetchedModels: undefined,
          bodyPolicy: savedBodyPolicy,
          maxConcurrency: savedMaxConcurrency,
          savedModels: (saved.models || []).map((m) => m.alias || m.name),
          stored: {
            protocol: item.protocol,
            riskReviewEnabled: item.riskReviewEnabled === true,
            bodyPolicy: savedBodyPolicy,
            maxConcurrency: savedMaxConcurrency,
            baseUrl: item.baseUrl.trim() || defaultUrl,
            authScheme: item.authScheme,
            headers: row.stored?.headers,
            proxyId: item.proxyId,
          },
        }))
        qc.setQueryData<ApiEndpointsPayload>(epKey, (prev) =>
          patchCachedApiEndpoint(prev, saved)
        )
      }
      toast.success('已接入 API 密钥路径')
      await syncEps()
    },
    onError: onErr,
  })

  const saveBodyPolicy = useMutation({
    mutationFn: (vars: {
      id: string
      storedId: string
      next: BodyPolicy
      prev: BodyPolicy
    }) => {
      const request = endpointBodyPolicyRequest(vars.storedId, vars.next)
      return api<{ item?: ApiEndpoint }>(request.path, {
        method: request.method,
        headers: POST_HDR,
        body: JSON.stringify(request.body),
      })
    },
    onSuccess: async (data, vars) => {
      const persisted = asBodyPolicy(data.item?.body_policy ?? vars.next)
      mapRow(vars.id, (row) => ({
        ...row,
        bodyPolicy: persisted,
        stored: row.stored
          ? { ...row.stored, bodyPolicy: persisted }
          : row.stored,
      }))
      qc.setQueryData<ApiEndpointsPayload>(epKey, (prev) =>
        data.item
          ? patchCachedApiEndpoint(prev, data.item)
          : prev
            ? {
                ...prev,
                items: prev.items?.map((entry) =>
                  entry.id === vars.storedId
                    ? { ...entry, body_policy: persisted }
                    : entry
                ),
              }
            : prev
      )
      toast.success(
        persisted === 'caller'
          ? '已开启转发调用方原始正文'
          : '已关闭转发原始正文，改用项目人设注入'
      )
      await syncEps()
    },
    onError: (error: Error, vars) => {
      mapRow(vars.id, (row) =>
        asBodyPolicy(row.bodyPolicy) === vars.next
          ? { ...row, bodyPolicy: vars.prev }
          : row
      )
      onErr(error)
    },
  })

  function parseMaxTokens(raw: string): number | null {
    const t = raw.trim()
    const n = Number(t)
    return /^[1-9]\d*$/.test(t) && Number.isSafeInteger(n) ? n : null
  }

  function submitTest(index: number | null) {
    if (parseMaxTokens(maxTokens) == null) {
      setMaxTokensError(MAX_TOKENS_ERR)
      focusLater(maxTokensRef.current)
      return
    }
    setMaxTokensError('')
    send.mutate(index)
  }

  function discardRow(id: string) {
    setEndpoints((current) => removeEndpointRow(current, id, freshEndpoint))
    setResults((current) => {
      const next = { ...current }
      delete next[id]
      return next
    })
  }

  const remove = useMutation({
    mutationFn: async (item: EndpointDraft) => {
      const request = endpointDeleteRequest(item)
      if (!request) throw new Error('未找到已保存的渠道')
      const result = await api<{ deleted?: string }>(request.path, {
        method: request.method,
      })
      if (result?.deleted !== request.storedId)
        throw new Error('未收到渠道删除确认，请刷新后核对')
      return request.storedId
    },
    onSuccess: async (storedId, item) => {
      confirmReturnFocusRef.current = firstInputRef.current
      discardRow(item.id)
      setRemoveId(null)
      qc.setQueryData<ApiEndpointsPayload>(epKey, (prev) =>
        prev
          ? { ...prev, items: prev.items?.filter((ep) => ep.id !== storedId) }
          : prev
      )
      toast.success('已删除 API 渠道')
      await syncEps()
    },
    onError: onErr,
  })

  const dialogEndpoint = endpoints.find((item) => item.id === removeId)
  const isDiscard = !dialogEndpoint?.storedId
  const busy =
    testing !== null ||
    inFlight.length > 0 ||
    saveBodyPolicy.isPending ||
    remove.isPending
  const rowLockReason = (id: string, hasKey: boolean) =>
    inFlight.includes(`s:${id}`)
      ? '保存中'
      : inFlight.includes(`f:${id}`)
        ? '获取中'
        : hasKey
          ? ''
          : '缺密钥'
  const bottomFetchTarget = endpoints.find(endpointHasTestableKey)
  const bottomFetchReason = inFlight.includes('fb')
    ? '获取中'
    : bottomFetchTarget
      ? rowLockReason(bottomFetchTarget.id, true)
      : '缺密钥'

  function startRowAction(kind: 'save' | 'fetch', target?: EndpointDraft) {
    const endpoint = target ?? bottomFetchTarget
    if (!endpoint) {
      toast.error('先保存或填写一把密钥')
      return
    }
    const bottom = !target && kind === 'fetch'
    if (
      inFlightRef.current.has(`s:${endpoint.id}`) ||
      inFlightRef.current.has(`f:${endpoint.id}`) ||
      (bottom && inFlightRef.current.has('fb')) ||
      !endpointHasTestableKey(endpoint)
    )
      return
    if (kind === 'save') {
      markFlight([`s:${endpoint.id}`], true)
      save.mutate(endpoint)
      return
    }
    markFlight(bottom ? [`f:${endpoint.id}`, 'fb'] : [`f:${endpoint.id}`], true)
    fetchModels.mutate({ endpoint, bottom })
  }

  return (
    <PageHeader
      title={VIEW_TITLES.api}
      description='配置上游 API 渠道。客户端密钥、调用日志和风险策略分别在密钥、日志和风险审计页。'
    >
      <QueryGate
        loading={!loaded && !stored.error}
        error={stored.error}
        skeleton={
          <div aria-busy='true' className='space-y-3'>
            <Skeleton className='h-9 w-64' />
            <Skeleton className='h-48 w-full rounded-md' />
          </div>
        }
      >
        <div className='mx-auto grid max-w-5xl gap-6'>
          <div
            className='flex flex-wrap gap-2'
            role='group'
            aria-label='API 协议'
          >
            {(['anthropic', 'openai', 'gemini'] as const).map((kind) => (
              <Button
                key={kind}
                variant={protocol === kind ? 'secondary' : 'outline'}
                disabled={busy}
                title={busy ? '请求进行中，暂不可切换' : undefined}
                aria-pressed={protocol === kind}
                onClick={() => {
                  setProtocol(kind)
                  setModel('')
                }}
              >
                {kind}
              </Button>
            ))}
          </div>
          <div role='table' aria-label='API 渠道列表'>
            <div
              role='rowgroup'
              className='sr-only @2xl/content:not-sr-only @2xl/content:mb-2'
            >
              <div
                role='row'
                className={`${EP_GRID} px-1 text-xs text-muted-foreground`}
              >
                {['地址', '认证', '密钥', '代理', '操作'].map((h) => (
                  <span key={h} role='columnheader'>
                    {h}
                  </span>
                ))}
              </div>
            </div>
            <div role='none' className='divide-y rounded-md border'>
              {endpoints.map((item, index) => {
                const result = results[item.id]
                const custom = item.baseUrl.trim() !== defaultUrl
                const storedEndpoint = item.storedId
                  ? (stored.data?.items || []).find(
                      (ep) => ep.id === item.storedId
                    )
                  : undefined
                const cooldowns = activeKeyCooldowns(
                  storedEndpoint?.api_key_entries ?? item.keyEntries,
                  now
                )
                const rowSaving = inFlight.includes(`s:${item.id}`)
                const rowFetching = inFlight.includes(`f:${item.id}`)
                const hasRowKey = endpointHasTestableKey(item)
                const rowBlockReason = rowLockReason(item.id, hasRowKey)
                const removeDisabled =
                  rowSaving ||
                  rowFetching ||
                  remove.isPending ||
                  (!item.storedId && endpoints.length === 1)
                const hasExtraContent =
                  cooldowns.length > 0 ||
                  protocol === 'anthropic' ||
                  Boolean(result)
                const capText = item.maxConcurrency ?? DEFAULT_MAX_CONCURRENCY
                const capInvalid = parseMaxConcurrency(capText) == null
                return (
                  <div key={item.id} role='rowgroup' className='px-2 py-2'>
                    <div
                      role='row'
                      className={`${EP_GRID} items-end @2xl/content:items-center`}
                    >
                      <div role='cell'>
                        <label htmlFor={`url-${item.id}`} className={SR_LBL}>
                          地址 {index + 1}
                        </label>
                        <Input
                          id={`url-${item.id}`}
                          ref={index === 0 ? firstInputRef : undefined}
                          value={item.baseUrl}
                          onChange={(event) =>
                            patchEndpoint(item.id, {
                              baseUrl: event.target.value,
                            })
                          }
                          aria-label={`地址 ${index + 1}`}
                          spellCheck={false}
                          className={cn(
                            custom ? 'text-foreground' : 'text-muted-foreground'
                          )}
                        />
                      </div>
                      <div role='cell'>
                        <label htmlFor={`auth-${item.id}`} className={SR_LBL}>
                          认证 {index + 1}
                        </label>
                        <Select
                          value={item.authScheme}
                          disabled={protocol === 'openai'}
                          onValueChange={(value) =>
                            patchEndpoint(item.id, {
                              authScheme: value as AuthScheme,
                            })
                          }
                        >
                          <SelectTrigger
                            id={`auth-${item.id}`}
                            className='w-full'
                          >
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            {protocol === 'gemini' ? (
                              <SelectItem value='x_goog_api_key'>
                                x-goog-api-key
                              </SelectItem>
                            ) : null}
                            <SelectItem value='x_api_key'>x-api-key</SelectItem>
                            <SelectItem value='authorization_bearer'>
                              Bearer
                            </SelectItem>
                          </SelectContent>
                        </Select>
                      </div>
                      <div role='cell'>
                        <label htmlFor={`key-${item.id}`} className={SR_LBL}>
                          密钥 {index + 1}
                        </label>
                        <Input
                          id={`key-${item.id}`}
                          type='password'
                          autoComplete='off'
                          value={item.apiKey}
                          onChange={(event) =>
                            patchEndpoint(item.id, {
                              apiKey: event.target.value,
                            })
                          }
                          placeholder={
                            protocol === 'gemini'
                              ? 'AIza… / sk-vm-…'
                              : protocol === 'openai'
                                ? 'sk-…'
                                : 'sk-ant-…'
                          }
                          aria-label={`密钥 ${index + 1}`}
                        />
                      </div>
                      <div role='cell'>
                        <label htmlFor={`proxy-${item.id}`} className={SR_LBL}>
                          代理 {index + 1}
                        </label>
                        {(() => {
                          const pId = `proxy-${item.id}`
                          const pLabel = `渠道 ${index + 1} 代理：${proxyName(item.proxyId)}`
                          const trigger = (
                            <Button
                              id={pId}
                              type='button'
                              variant='outline'
                              aria-label={pLabel}
                              className='w-full justify-start font-normal'
                              onClick={() => setOpenProxy(item.id)}
                            >
                              <span className='truncate'>
                                {proxyName(item.proxyId)}
                              </span>
                            </Button>
                          )
                          return openProxy === item.id ? (
                            <Suspense fallback={trigger}>
                              <ProxyPopover
                                id={pId}
                                label={pLabel}
                                proxyId={item.proxyId}
                                proxyTitle={proxyName(item.proxyId)}
                                directId={DIRECT}
                                options={options}
                                onOpenChange={(open) => {
                                  if (!open) {
                                    setOpenProxy(null)
                                    focusLater(document.getElementById(pId))
                                  }
                                }}
                                onSelect={(nextProxyId) => {
                                  patchEndpoint(item.id, {
                                    proxyId: nextProxyId,
                                  })
                                  setOpenProxy(null)
                                  focusLater(document.getElementById(pId))
                                }}
                              />
                            </Suspense>
                          ) : (
                            trigger
                          )
                        })()}
                      </div>
                      <div role='cell' className='flex items-center gap-1'>
                        <Button
                          type='button'
                          variant='outline'
                          size='sm'
                          aria-label={`测试渠道 ${index + 1}`}
                          loading={testing === index}
                          disabled={testing !== null}
                          onClick={() => submitTest(index)}
                        >
                          <MiniIcon
                            d='M22 2 11 13M22 2l-7 20-4-9-9-4Z'
                            cls='size-3.5'
                          />
                          测试
                        </Button>
                        <Tip text={rowBlockReason}>
                          <Button
                            type='button'
                            variant='outline'
                            size='sm'
                            aria-label={`保存渠道 ${index + 1}`}
                            loading={rowSaving}
                            disabled={Boolean(rowBlockReason)}
                            onClick={() => startRowAction('save', item)}
                          >
                            <MiniIcon d='M20 6 9 17l-5-5' cls='size-3.5' />
                            保存
                          </Button>
                        </Tip>
                        <DropdownMenu>
                          <Tip
                            wrap={false}
                            text={rowFetching ? '正在获取模型…' : '更多操作'}
                          >
                            <DropdownMenuTrigger asChild>
                              <Button
                                ref={(el) => {
                                  moreTriggerRefs.current[item.id] = el
                                }}
                                type='button'
                                variant='ghost'
                                size='icon'
                                aria-label={`更多操作 · 渠道 ${index + 1}`}
                                aria-busy={rowFetching || undefined}
                              >
                                {rowFetching ? (
                                  <>
                                    <MiniIcon
                                      d={SPIN_D}
                                      cls='size-4 animate-spin'
                                    />
                                    <span className='sr-only'>
                                      正在获取渠道 {index + 1} 模型
                                    </span>
                                  </>
                                ) : (
                                  <MiniIcon d='M5 12h.01M12 12h.01M19 12h.01' />
                                )}
                              </Button>
                            </DropdownMenuTrigger>
                          </Tip>
                          <DropdownMenuContent align='end'>
                            <DropdownMenuItem
                              aria-label={`获取渠道 ${index + 1} 模型`}
                              disabled={Boolean(rowBlockReason)}
                              onSelect={() => startRowAction('fetch', item)}
                            >
                              <MiniIcon d='M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16ZM3.3 7l8.7 5 8.7-5M12 22V12' />
                              {rowFetching
                                ? '获取模型中…'
                                : rowBlockReason
                                  ? `获取渠道模型（${rowBlockReason}）`
                                  : '获取渠道模型'}
                            </DropdownMenuItem>
                            <DropdownMenuSeparator />
                            <DropdownMenuItem
                              variant='destructive'
                              aria-label={
                                item.storedId
                                  ? `删除渠道 ${index + 1}`
                                  : `移除未保存渠道 ${index + 1}`
                              }
                              disabled={removeDisabled}
                              onSelect={() => {
                                confirmReturnFocusRef.current =
                                  moreTriggerRefs.current[item.id] ?? null
                                setRemoveId(item.id)
                              }}
                            >
                              <MiniIcon d='M3 6h18M8 6V4h8v2M6 6v14h12V6' />
                              {item.storedId ? '删除渠道' : '移除未保存地址'}
                            </DropdownMenuItem>
                          </DropdownMenuContent>
                        </DropdownMenu>
                      </div>
                    </div>
                    <div role='row'>
                      <div
                        role='cell'
                        aria-colspan={5}
                        className='mt-3 flex items-start gap-3 px-1 pb-1'
                      >
                        <Input
                          id={`cap-${item.id}`}
                          inputMode='numeric'
                          value={capText}
                          disabled={rowSaving || rowFetching}
                          onChange={(event) =>
                            patchEndpoint(item.id, {
                              maxConcurrency: event.target.value,
                            })
                          }
                          aria-label={`并发上限 ${index + 1}`}
                          aria-invalid={capInvalid}
                          aria-describedby={`cap-help-${item.id}`}
                          className='w-20 shrink-0'
                        />
                        <div className='grid gap-1 text-sm'>
                          <label htmlFor={`cap-${item.id}`}>并发上限</label>
                          <p
                            id={`cap-help-${item.id}`}
                            className={cn(
                              'text-xs',
                              capInvalid
                                ? 'text-destructive'
                                : 'text-muted-foreground'
                            )}
                          >
                            {capInvalid
                              ? MAX_CONCURRENCY_ERR
                              : '此渠道同时进行的请求和会话数，默认 20，修改后需保存。'}
                          </p>
                        </div>
                      </div>
                    </div>
                    {hasExtraContent ? (
                      <div role='row'>
                        <div role='cell' aria-colspan={5}>
                          {cooldowns.length ? (
                            <div
                              className='mt-2 flex flex-wrap gap-1.5 px-1'
                              data-testid='api-key-cooldowns'
                            >
                              {cooldowns.map((cool, idx) => (
                                <Badge
                                  key={cool.keyId || `${item.id}-cool-${idx}`}
                                  variant='outline'
                                  className='border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-300'
                                  title={new Date(cool.untilMs).toISOString()}
                                >
                                  {cool.label}
                                </Badge>
                              ))}
                            </div>
                          ) : null}
                          {protocol === 'anthropic' ? (
                            <>
                              <div className='mt-3 flex items-start gap-3 px-1 pb-1 max-md:mt-4'>
                                <Switch
                                  id={`risk-review-${item.id}`}
                                  aria-describedby={`risk-review-help-${item.id}`}
                                  checked={item.riskReviewEnabled === true}
                                  disabled={rowSaving || rowFetching}
                                  onCheckedChange={(checked) =>
                                    patchEndpoint(item.id, {
                                      riskReviewEnabled: checked,
                                    })
                                  }
                                />
                                <div className='grid gap-1 text-sm'>
                                  <label htmlFor={`risk-review-${item.id}`}>
                                    风控前置审查
                                  </label>
                                  <p
                                    id={`risk-review-help-${item.id}`}
                                    className='text-xs text-muted-foreground'
                                  >
                                    默认关闭，修改后需保存。开启后，API Key
                                    推理请求先按
                                    <a
                                      href='#/risk'
                                      className='underline underline-offset-4'
                                    >
                                      风险审计
                                    </a>
                                    中启用的规则与决策模型审查，通过后再调用此端点；不影响本页连通性测试。
                                  </p>
                                </div>
                              </div>
                              <div className='mt-3 flex items-start gap-3 px-1 pb-1'>
                                <Switch
                                  id={`body-policy-${item.id}`}
                                  aria-describedby={`body-policy-help-${item.id}`}
                                  checked={
                                    asBodyPolicy(item.bodyPolicy) === 'caller'
                                  }
                                  disabled={
                                    rowSaving ||
                                    rowFetching ||
                                    (saveBodyPolicy.isPending &&
                                      saveBodyPolicy.variables?.id === item.id)
                                  }
                                  onCheckedChange={(checked) => {
                                    const next: BodyPolicy = checked
                                      ? 'caller'
                                      : 'persona'
                                    const prev = asBodyPolicy(item.bodyPolicy)
                                    patchEndpoint(item.id, { bodyPolicy: next })
                                    if (item.storedId) {
                                      saveBodyPolicy.mutate({
                                        id: item.id,
                                        storedId: item.storedId,
                                        next,
                                        prev,
                                      })
                                    }
                                  }}
                                />
                                <div className='grid gap-1 text-sm'>
                                  <label htmlFor={`body-policy-${item.id}`}>
                                    转发调用方原始正文
                                  </label>
                                  <p
                                    id={`body-policy-help-${item.id}`}
                                    className='text-xs text-muted-foreground'
                                  >
                                    默认开启，已保存地址点击切换即保存（新地址随保存生效）。开启时直接转发调用方原始正文，保留自带的
                                    system、计费标记与工具身份；关闭时按
                                    <a
                                      href='#/settings/anthropic-access'
                                      className='underline underline-offset-4'
                                    >
                                      设置 › Anthropic › 接入
                                    </a>
                                    里配置的人设与 system
                                    注入改写请求。只影响人设注入，不改变风控、配额、模型映射与预算下限。
                                  </p>
                                </div>
                              </div>
                            </>
                          ) : null}
                          {result ? (
                            <p
                              role='status'
                              aria-live='polite'
                              className={cn(
                                'mt-2 px-1 text-sm whitespace-pre-wrap',
                                result.ok
                                  ? 'text-foreground'
                                  : 'text-destructive'
                              )}
                            >
                              {result.ok ? '可用' : '不可用'} · HTTP{' '}
                              {result.status || 0}
                              {result.proxy ? ' · 经代理' : ' · 直连'}
                              {result.error || result.text
                                ? `\n${result.error || result.text}`
                                : ''}
                            </p>
                          ) : null}
                        </div>
                      </div>
                    ) : null}
                  </div>
                )
              })}
            </div>
            <Button
              type='button'
              variant='ghost'
              className='mt-1 px-2'
              onClick={() =>
                setEndpoints((current) => [...current, freshEndpoint(protocol)])
              }
            >
              <MiniIcon d='M5 12h14M12 5v14' />
              添加一个地址
            </Button>
          </div>

          <form
            noValidate
            autoComplete='off'
            className='space-y-3'
            onSubmit={(e) => {
              e.preventDefault()
              submitTest(null)
            }}
          >
            <div className='grid items-end gap-3 sm:grid-cols-[minmax(0,1fr)_8rem_auto]'>
              <div>
                <label htmlFor={`${uid}m`} className={FORM_LBL}>
                  模型
                </label>
                {models.length ? (
                  <Select value={model} onValueChange={setModel}>
                    <SelectTrigger id={`${uid}m`} className='w-full'>
                      <SelectValue placeholder='选择模型' />
                    </SelectTrigger>
                    <SelectContent>
                      {models.map((id) => (
                        <SelectItem key={id} value={id}>
                          {id}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                ) : (
                  <Input
                    id={`${uid}m`}
                    value={model}
                    onChange={(event) => setModel(event.target.value)}
                    placeholder='模型'
                    spellCheck={false}
                  />
                )}
              </div>
              <div>
                <label htmlFor={`${uid}t`} className={FORM_LBL}>
                  max_tokens
                </label>
                <Input
                  id={`${uid}t`}
                  ref={maxTokensRef}
                  inputMode='numeric'
                  value={maxTokens}
                  aria-invalid={Boolean(maxTokensError)}
                  aria-describedby={maxTokensError ? `${uid}e` : undefined}
                  onChange={(event) => {
                    const next = event.target.value
                    setMaxTokens(next)
                    if (maxTokensError && parseMaxTokens(next) != null) {
                      setMaxTokensError('')
                    }
                  }}
                  onBlur={() => {
                    setMaxTokensError(
                      parseMaxTokens(maxTokens) == null ? MAX_TOKENS_ERR : ''
                    )
                  }}
                />
              </div>
              <Tip text={bottomFetchReason}>
                <Button
                  type='button'
                  variant='outline'
                  loading={inFlight.includes('fb')}
                  disabled={Boolean(bottomFetchReason)}
                  onClick={() => startRowAction('fetch')}
                >
                  <MiniIcon d={SPIN_D} />
                  获取模型
                </Button>
              </Tip>
            </div>
            {maxTokensError ? (
              <p
                id={`${uid}e`}
                role='alert'
                className='text-xs text-destructive'
              >
                {maxTokensError}
              </p>
            ) : null}
            <div>
              <label htmlFor={`${uid}g`} className={FORM_LBL}>
                消息
              </label>
              <Textarea
                id={`${uid}g`}
                rows={3}
                value={message}
                onChange={(event) => setMessage(event.target.value)}
              />
            </div>
            <div>
              <Button
                type='submit'
                variant='default'
                loading={testing === 'all'}
                disabled={testing !== null}
              >
                <MiniIcon d='M22 2 11 13M22 2l-7 20-4-9-9-4Z' />
                全部测试
              </Button>
            </div>
          </form>
        </div>
        <ConfirmDialog
          open={Boolean(dialogEndpoint)}
          returnFocusRef={confirmReturnFocusRef}
          onOpenChange={(open) => {
            if (!open && !remove.isPending) setRemoveId(null)
          }}
          title={isDiscard ? '移除未保存渠道？' : '删除 API 渠道？'}
          desc={
            <p className='break-all'>
              {dialogEndpoint?.stored?.baseUrl ||
                dialogEndpoint?.baseUrl ||
                defaultUrl}
              {dialogEndpoint?.storedId ? ` (${dialogEndpoint.storedId})` : ''}
              ：
              {isDiscard
                ? '确认后丢弃此未保存草稿。'
                : '确认后立即删除此渠道及其密钥与模型配置，无法撤销。'}
            </p>
          }
          destructive
          isLoading={remove.isPending}
          disabled={
            busy || !dialogEndpoint || (isDiscard && endpoints.length === 1)
          }
          cancelBtnText='取消'
          confirmText={isDiscard ? '移除未保存地址' : '删除渠道'}
          handleConfirm={() => {
            if (!dialogEndpoint || busy) return
            if (!isDiscard) {
              if (dialogEndpoint.storedId) remove.mutate(dialogEndpoint)
              return
            }
            confirmReturnFocusRef.current = firstInputRef.current
            discardRow(dialogEndpoint.id)
            setRemoveId(null)
          }}
        />
      </QueryGate>
      {stored.error &&
      !(stored.error instanceof ApiError && stored.error.status === 401) ? (
        <div className='mt-3'>
          <Button
            type='button'
            variant='outline'
            size='sm'
            onClick={() => {
              retryFocusRef.current = true
              void stored.refetch?.()
            }}
          >
            重试
          </Button>
        </div>
      ) : null}
    </PageHeader>
  )
}
