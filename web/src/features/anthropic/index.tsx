import { useEffect, useId, useMemo, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type {
  ApiEndpoint,
  ApiEndpointsPayload,
} from '@/types/panel-api-endpoints'
import {
  Boxes,
  MoreHorizontal,
  Play,
  Plus,
  RefreshCw,
  Save,
  Trash2,
} from 'lucide-react'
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
import { Label } from '@/components/ui/label'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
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
  patchCachedApiEndpoint,
} from './endpoint-save'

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
  const [deleteId, setDeleteId] = useState<string | null>(null)
  const [openProxy, setOpenProxy] = useState<string | null>(null)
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

  function patchEndpoint(id: string, patch: Partial<EndpointDraft>) {
    setEndpoints((current) =>
      current.map((item) => {
        if (item.id !== id) return item
        const changedSource = (
          ['baseUrl', 'authScheme', 'apiKey', 'proxyId'] as const
        ).some((field) => field in patch && patch[field] !== item[field])
        return {
          ...item,
          ...(changedSource ? { fetchedModels: undefined } : {}),
          ...patch,
        }
      })
    )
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
        headers: { 'content-type': 'application/json' },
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
    onError: (error: Error) => toast.error(error.message),
  })

  const fetchModels = useMutation({
    mutationFn: (endpointId?: string) => {
      const endpoint = endpoints.find(
        (item) =>
          (!endpointId || item.id === endpointId) &&
          (item.apiKey.trim() || item.keyId)
      )
      if (!endpoint) throw new Error('先保存或填写一把密钥')
      const request = endpointModelRequest(endpoint)
      return api<ModelList>(request.path, {
        method: 'POST',
        body: JSON.stringify(request.body),
      }).then((data) => ({ data, endpoint, request }))
    },
    onSuccess: ({ data, endpoint, request }) => {
      const seen: Record<string, true> = {}
      const ids: string[] = []
      for (const item of data.models || []) {
        const id = (item.alias || item.name || item.id || '').trim()
        if (!id || seen[id]) continue
        seen[id] = true
        ids.push(id)
      }
      setEndpoints((current) =>
        current.map((row) => {
          if (
            row.id !== endpoint.id ||
            JSON.stringify(endpointModelRequest(row)) !==
              JSON.stringify(request)
          )
            return row
          return request.apply
            ? {
                ...row,
                savedModels: (data.item?.models || []).map(
                  (item) => item.alias || item.name
                ),
                fetchedModels: undefined,
              }
            : { ...row, fetchedModels: ids }
        })
      )
      if (!ids.length) toast.error('上游没有返回模型')
      else if (request.apply) toast.success(`已保存 ${ids.length} 个上游模型`)
      else toast.success(`获取到 ${ids.length} 个模型，保存渠道后生效`)
      if (request.apply)
        qc.invalidateQueries({ queryKey: apiEndpointsQueryOptions().queryKey })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const save = useMutation({
    mutationFn: async (item: EndpointDraft) => {
      const request = endpointSaveRequest(item, model)
      return api<{ item?: ApiEndpoint }>(request.path, {
        method: request.method,
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(request.body),
      })
    },
    onSuccess: async (data, item) => {
      const saved = data.item
      if (saved?.id) {
        const savedBodyPolicy = asBodyPolicy(
          saved.body_policy ?? item.bodyPolicy
        )
        setEndpoints((current) =>
          current.map((row) =>
            row.id === item.id
              ? {
                  ...row,
                  storedId: saved.id,
                  keyId: saved.api_key_entries?.[0]?.id || row.keyId,
                  keyEntries:
                    saved.api_key_entries as EndpointDraft['keyEntries'],
                  apiKey: '',
                  fetchedModels: undefined,
                  bodyPolicy: savedBodyPolicy,
                  savedModels: (saved.models || []).map(
                    (m) => m.alias || m.name
                  ),
                  stored: {
                    protocol: item.protocol,
                    riskReviewEnabled: item.riskReviewEnabled === true,
                    bodyPolicy: savedBodyPolicy,
                    baseUrl: item.baseUrl.trim() || defaultUrl,
                    authScheme: item.authScheme,
                    headers: row.stored?.headers,
                    proxyId: item.proxyId,
                  },
                }
              : row
          )
        )
        qc.setQueryData<ApiEndpointsPayload>(
          apiEndpointsQueryOptions().queryKey,
          (prev) => patchCachedApiEndpoint(prev, saved)
        )
      }
      toast.success('已接入 API 密钥路径')
      await qc.invalidateQueries({
        queryKey: apiEndpointsQueryOptions().queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const saveBodyPolicy = useMutation({
    mutationFn: async (vars: {
      id: string
      storedId: string
      next: BodyPolicy
      prev: BodyPolicy
    }) => {
      const request = endpointBodyPolicyRequest(vars.storedId, vars.next)
      return api<{ item?: ApiEndpoint }>(request.path, {
        method: request.method,
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(request.body),
      })
    },
    onSuccess: async (data, vars) => {
      const persisted = asBodyPolicy(data.item?.body_policy ?? vars.next)
      setEndpoints((current) =>
        current.map((row) =>
          row.id === vars.id
            ? {
                ...row,
                bodyPolicy: persisted,
                stored: row.stored
                  ? { ...row.stored, bodyPolicy: persisted }
                  : row.stored,
              }
            : row
        )
      )
      qc.setQueryData<ApiEndpointsPayload>(
        apiEndpointsQueryOptions().queryKey,
        (prev) =>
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
      await qc.invalidateQueries({
        queryKey: apiEndpointsQueryOptions().queryKey,
      })
    },
    onError: (error: Error, vars) => {
      setEndpoints((current) =>
        current.map((row) =>
          row.id === vars.id && asBodyPolicy(row.bodyPolicy) === vars.next
            ? { ...row, bodyPolicy: vars.prev }
            : row
        )
      )
      toast.error(error.message)
    },
  })

  const deleteTarget = endpoints.find((item) => item.id === deleteId)
  const busy =
    testing !== null ||
    save.isPending ||
    saveBodyPolicy.isPending ||
    fetchModels.isPending

  function parseMaxTokens(raw: string): number | null {
    const trimmed = raw.trim()
    if (!/^[1-9]\d*$/.test(trimmed)) return null
    const parsed = Number(trimmed)
    return Number.isSafeInteger(parsed) && parsed >= 1 ? parsed : null
  }

  function submitTest(index: number | null) {
    if (parseMaxTokens(maxTokens) == null) {
      setMaxTokensError('max_tokens 必须是正整数（≥ 1）')
      requestAnimationFrame(() => maxTokensRef.current?.focus())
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
      discardRow(item.id)
      setDeleteId(null)
      const queryKey = apiEndpointsQueryOptions().queryKey
      qc.setQueryData<ApiEndpointsPayload>(queryKey, (prev) =>
        prev
          ? { ...prev, items: prev.items?.filter((ep) => ep.id !== storedId) }
          : prev
      )
      toast.success('已删除 API 渠道')
      await qc.invalidateQueries({ queryKey })
    },
    onError: (error: Error) => toast.error(error.message),
  })

  return (
    <PageHeader
      title={VIEW_TITLES.api}
      description='配置上游 API 渠道。客户端密钥、调用日志和风险策略分别在密钥、日志和风险审计页。'
    >
      <QueryGate
        loading={
          stored.isPending ||
          stored.isLoading ||
          (!stored.data && !stored.error) ||
          (Boolean(stored.data) && !loaded)
        }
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
                disabled={
                  testing !== null || fetchModels.isPending || save.isPending
                }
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
          <div>
            <div className='mb-2 hidden grid-cols-[minmax(10rem,1.1fr)_8rem_minmax(0,1.4fr)_8rem_auto] gap-2 px-1 text-xs text-muted-foreground @2xl/content:grid'>
              <span>地址</span>
              <span>认证</span>
              <span>密钥</span>
              <span>代理</span>
              <span />
            </div>
            <div className='divide-y rounded-md border'>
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
                return (
                  <div key={item.id} className='px-2 py-2'>
                    <div className='grid items-end gap-2 @2xl/content:grid-cols-[minmax(10rem,1.1fr)_8rem_minmax(0,1.4fr)_8rem_auto] @2xl/content:items-center'>
                      <div className='space-y-1'>
                        <Label
                          htmlFor={`${uid}-url-${item.id}`}
                          className='text-xs text-muted-foreground @2xl/content:sr-only'
                        >
                          地址 {index + 1}
                        </Label>
                        <Input
                          id={`${uid}-url-${item.id}`}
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
                      <div className='space-y-1'>
                        <Label
                          htmlFor={`${uid}-auth-${item.id}`}
                          className='text-xs text-muted-foreground @2xl/content:sr-only'
                        >
                          认证 {index + 1}
                        </Label>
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
                            id={`${uid}-auth-${item.id}`}
                            className='w-full'
                            aria-label={`认证 ${index + 1}`}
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
                      <div className='space-y-1'>
                        <Label
                          htmlFor={`${uid}-key-${item.id}`}
                          className='text-xs text-muted-foreground @2xl/content:sr-only'
                        >
                          密钥 {index + 1}
                        </Label>
                        <Input
                          id={`${uid}-key-${item.id}`}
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
                      <div className='space-y-1'>
                        <Label
                          htmlFor={`${uid}-proxy-${item.id}`}
                          className='text-xs text-muted-foreground @2xl/content:sr-only'
                        >
                          代理 {index + 1}
                        </Label>
                        <Popover
                          open={openProxy === item.id}
                          onOpenChange={(open) =>
                            setOpenProxy(open ? item.id : null)
                          }
                        >
                          <PopoverTrigger asChild>
                            <Button
                              id={`${uid}-proxy-${item.id}`}
                              type='button'
                              variant='outline'
                              aria-label={`渠道 ${index + 1} 代理：${proxyName(item.proxyId)}`}
                              className='w-full justify-start font-normal'
                            >
                              <span className='truncate'>
                                {proxyName(item.proxyId)}
                              </span>
                            </Button>
                          </PopoverTrigger>
                          <PopoverContent
                            align='end'
                            className='grid max-h-72 gap-1 overflow-auto p-2'
                          >
                            <Button
                              type='button'
                              variant={
                                item.proxyId === DIRECT ? 'secondary' : 'ghost'
                              }
                              className='justify-start'
                              onClick={() => {
                                patchEndpoint(item.id, { proxyId: DIRECT })
                                setOpenProxy(null)
                              }}
                            >
                              直连
                            </Button>
                            {options.map((proxy) => (
                              <Button
                                key={proxy.id}
                                type='button'
                                variant={
                                  item.proxyId === proxy.id
                                    ? 'secondary'
                                    : 'ghost'
                                }
                                className='justify-start'
                                onClick={() => {
                                  patchEndpoint(item.id, {
                                    proxyId: proxy.id || DIRECT,
                                  })
                                  setOpenProxy(null)
                                }}
                              >
                                <span className='truncate'>
                                  {proxyLabel(proxy)}
                                </span>
                              </Button>
                            ))}
                          </PopoverContent>
                        </Popover>
                      </div>
                      <div className='flex items-center gap-1'>
                        <Button
                          type='button'
                          variant='outline'
                          size='sm'
                          aria-label={`测试渠道 ${index + 1}`}
                          loading={testing === index}
                          disabled={testing !== null}
                          onClick={() => submitTest(index)}
                        >
                          <Play className='size-3.5' aria-hidden='true' />
                          测试
                        </Button>
                        <Button
                          type='button'
                          variant='outline'
                          size='sm'
                          aria-label={`保存渠道 ${index + 1}`}
                          loading={
                            save.isPending && save.variables?.id === item.id
                          }
                          disabled={
                            (save.isPending &&
                              save.variables?.id === item.id) ||
                            (fetchModels.isPending &&
                              fetchModels.variables === item.id) ||
                            (!item.apiKey.trim() && !item.keyId)
                          }
                          onClick={() => save.mutate(item)}
                        >
                          <Save className='size-3.5' aria-hidden='true' />
                          保存
                        </Button>
                        <DropdownMenu>
                          <Tooltip>
                            <TooltipTrigger asChild>
                              <DropdownMenuTrigger asChild>
                                <Button
                                  type='button'
                                  variant='ghost'
                                  size='icon'
                                  aria-label={`更多操作 · 渠道 ${index + 1}`}
                                >
                                  <MoreHorizontal
                                    className='size-4'
                                    aria-hidden='true'
                                  />
                                </Button>
                              </DropdownMenuTrigger>
                            </TooltipTrigger>
                            <TooltipContent>更多操作</TooltipContent>
                          </Tooltip>
                          <DropdownMenuContent align='end'>
                            <DropdownMenuItem
                              disabled={
                                fetchModels.isPending ||
                                (!item.apiKey.trim() && !item.keyId)
                              }
                              onSelect={() => fetchModels.mutate(item.id)}
                            >
                              <Boxes className='size-4' aria-hidden='true' />
                              获取模型
                            </DropdownMenuItem>
                            <DropdownMenuSeparator />
                            <DropdownMenuItem
                              variant='destructive'
                              disabled={
                                busy ||
                                remove.isPending ||
                                (!item.storedId && endpoints.length === 1)
                              }
                              onSelect={() => {
                                if (item.storedId) setDeleteId(item.id)
                                else discardRow(item.id)
                              }}
                            >
                              <Trash2 className='size-4' aria-hidden='true' />
                              {item.storedId ? '删除渠道' : '移除地址'}
                            </DropdownMenuItem>
                          </DropdownMenuContent>
                        </DropdownMenu>
                      </div>
                    </div>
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
                      <div className='mt-3 flex items-start gap-3 px-1 pb-1'>
                        <Switch
                          id={`risk-review-${item.id}`}
                          aria-describedby={`risk-review-help-${item.id}`}
                          checked={item.riskReviewEnabled === true}
                          disabled={save.isPending}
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
                            默认关闭，修改后需保存。开启后，API Key 推理请求先按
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
                    ) : null}
                    {protocol === 'anthropic' ? (
                      <div className='mt-3 flex items-start gap-3 px-1 pb-1'>
                        <Switch
                          id={`body-policy-${item.id}`}
                          aria-describedby={`body-policy-help-${item.id}`}
                          checked={asBodyPolicy(item.bodyPolicy) === 'caller'}
                          disabled={
                            save.isPending ||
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
                              href='#/settings/protocol'
                              className='underline underline-offset-4'
                            >
                              协议
                            </a>
                            里配置的人设与 system
                            注入改写请求。只影响人设注入，不改变风控、配额、模型映射与预算下限。
                          </p>
                        </div>
                      </div>
                    ) : null}
                    {result ? (
                      <p
                        role='status'
                        aria-live='polite'
                        className={cn(
                          'mt-2 px-1 text-sm whitespace-pre-wrap',
                          result.ok ? 'text-foreground' : 'text-destructive'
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
              <Plus className='size-4' aria-hidden='true' />
              添加一个地址
            </Button>
          </div>

          <form
            noValidate
            className='space-y-3'
            onSubmit={(e) => {
              e.preventDefault()
              submitTest(null)
            }}
          >
            <div className='grid items-end gap-3 sm:grid-cols-[minmax(0,1fr)_8rem_auto]'>
              <div className='space-y-1.5'>
                <Label htmlFor={`${uid}-console-model`}>模型</Label>
                {models.length ? (
                  <Select value={model} onValueChange={setModel}>
                    <SelectTrigger
                      id={`${uid}-console-model`}
                      className='w-full'
                      aria-label='模型'
                    >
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
                    id={`${uid}-console-model`}
                    value={model}
                    onChange={(event) => setModel(event.target.value)}
                    placeholder='模型'
                    aria-label='模型'
                    spellCheck={false}
                  />
                )}
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor={`${uid}-console-max-tokens`}>max_tokens</Label>
                <Input
                  id={`${uid}-console-max-tokens`}
                  ref={maxTokensRef}
                  inputMode='numeric'
                  value={maxTokens}
                  aria-invalid={Boolean(maxTokensError)}
                  aria-describedby={
                    maxTokensError ? `${uid}-max-tokens-error` : undefined
                  }
                  onChange={(event) => {
                    const next = event.target.value
                    setMaxTokens(next)
                    if (maxTokensError && parseMaxTokens(next) != null) {
                      setMaxTokensError('')
                    }
                  }}
                  onBlur={() => {
                    setMaxTokensError(
                      parseMaxTokens(maxTokens) == null
                        ? 'max_tokens 必须是正整数（≥ 1）'
                        : ''
                    )
                  }}
                />
              </div>
              <Button
                type='button'
                variant='outline'
                loading={fetchModels.isPending && !fetchModels.variables}
                disabled={fetchModels.isPending}
                onClick={() => fetchModels.mutate(undefined)}
              >
                <RefreshCw className='size-4' aria-hidden='true' />
                获取模型
              </Button>
            </div>
            {maxTokensError ? (
              <p
                id={`${uid}-max-tokens-error`}
                role='alert'
                className='text-xs text-destructive'
              >
                {maxTokensError}
              </p>
            ) : null}
            <div className='space-y-1.5'>
              <Label htmlFor={`${uid}-console-message`}>消息</Label>
              <Textarea
                id={`${uid}-console-message`}
                rows={3}
                className='[field-sizing:content] max-h-60 min-h-20'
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
                <Play className='size-4' aria-hidden='true' />
                全部测试
              </Button>
            </div>
          </form>
        </div>
        <ConfirmDialog
          open={!!deleteTarget}
          onOpenChange={(open) => {
            if (!open && !remove.isPending) setDeleteId(null)
          }}
          title='删除 API 渠道？'
          desc={
            <div className='space-y-2'>
              <p className='break-all'>{deleteTarget?.stored?.baseUrl}</p>
              <p className='font-mono text-xs break-all'>
                {deleteTarget?.storedId}
              </p>
              <p>确认后立即删除此渠道及其上游密钥和模型配置，无法撤销。</p>
            </div>
          }
          destructive
          isLoading={remove.isPending}
          disabled={busy || !deleteTarget?.storedId}
          cancelBtnText='取消'
          confirmText='删除渠道'
          handleConfirm={() => {
            if (deleteTarget?.storedId && !busy && !remove.isPending)
              remove.mutate(deleteTarget)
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
