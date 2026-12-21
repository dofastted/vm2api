import { useEffect, useId, useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  ApiKeyItem,
  ImageBilling,
  ImagePolicy,
  ImagePoolBindingMode,
} from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import type { Price } from '@/types/panel-pricing'
import type { PanelUser } from '@/types/panel-users'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ProviderScopeBadge } from '@/features/pools/pool-badges'

type Candidate = {
  id: string
  display_name: string
  aliases: string[]
  snapshots: string[]
  provider: 'openai' | 'google'
  available: boolean
  reason: string | null
  actual_available: boolean
  actual_reason: string | null
  actual: { price_source: string; rates: Price } | null
  per_image_usd: number | null
  per_request_usd: number | null
  per_image_final_usd: number | null
  two_images_final_usd: number | null
  per_request_final_usd: number | null
  max_n: number
  stream: boolean
}
type Catalog = {
  purpose: 'image_only'
  groups: { id: number; name: string; rate_multiplier: number }[]
  rate_multiplier: number
  models: Candidate[]
}

const reasons: Record<string, string> = {
  model_disabled: '模型策略已停用',
  select_pool: '请先选择账号池',
  free_only: '仅有免费账号',
  image_pool_model_mismatch: '池内模型规则不匹配',
  no_eligible_pool: '没有符合归属和能力要求的可用账号',
  image_price_missing: '缺少完整价表',
  image_usage_not_supported: '部分节点未声明 image_usage_v1 用量能力',
}

const prices: Record<ImageBilling['mode'], string> = {
  per_image: '按成功交付张数',
  per_request: '按成功请求次数',
  actual: '按实际用量',
}

function parsePrice(raw: string) {
  const value = Number(raw)
  return value > 0 &&
    Number.isSafeInteger(Math.round(value * 1e8)) &&
    Math.round(value * 1e8) / 1e8 === value
    ? value
    : undefined
}

function reason(model: Candidate, actual: boolean) {
  if (model.available && (!actual || model.actual_available)) return ''
  return (
    reasons[(actual ? model.actual_reason : model.reason) || ''] || '当前不可用'
  )
}

function priceText(
  model: Candidate,
  mode: ImageBilling['mode'],
  multiplier: number,
  unit: string,
  custom: string
) {
  if (mode === 'actual') {
    const quote = model.actual
    if (!quote?.rates.image) return '缺少实际价'
    const rates = quote.rates
    return `${quote.price_source} · 每百万 token（USD）文本输入 ${rates.input} / 输出与思考 ${rates.output}，图片输入 ${quote.rates.image.input} / 输出 ${quote.rates.image.output}，文本缓存 ${rates.cache_read} / 图片缓存 ${quote.rates.image.cache_read}。按用量合计 × ${multiplier}`
  }
  const own = custom.trim() || unit.trim()
  const amount = own
    ? parsePrice(own)
    : mode === 'per_image'
      ? model.per_image_usd
      : model.per_request_usd
  if (!amount)
    return own ? '请输入正单价，最多八位小数' : '目录缺价，请填写单价'
  const source = custom.trim()
    ? '模型终价'
    : own
      ? '统一终价'
      : `目录价 $${amount} × ${multiplier}`
  const final = own
    ? amount
    : mode === 'per_image'
      ? model.per_image_final_usd
      : model.per_request_final_usd
  const example =
    mode === 'per_request'
      ? final
      : own
        ? Number((amount * 2).toFixed(8))
        : model.two_images_final_usd
  return `${source} · $${final}/${mode === 'per_image' ? '张' : '次'} · 成功交付 2 张扣 1 次额度，实扣 $${example}`
}

type Props = {
  initial?: ApiKeyItem | null
  pools?: SchedulerPool[]
  poolsLoading: boolean
  poolsError: boolean
  users?: PanelUser[]
  onPolicy: (policy: ImagePolicy | null) => void
}

export default function ImageKeyFields({
  initial,
  pools = [],
  poolsLoading,
  poolsError,
  users = [],
  onPolicy,
}: Props) {
  const uid = useId()
  const prior = initial?.image_billing
  const fixed = prior?.mode === 'actual' ? undefined : prior
  const [owner, setOwner] = useState(initial?.owner_id || '')
  const [group, setGroup] = useState(initial?.group_id ?? 1)
  const [binding, setBinding] = useState<ImagePoolBindingMode>(
    initial && initial.pool_binding_mode !== 'all_resources'
      ? 'strict_pool'
      : 'all_resources'
  )
  const all = binding === 'all_resources'
  const [ids, setIds] = useState(initial?.allowed_pool_ids ?? [])
  const [primary, setPrimary] = useState(initial?.default_pool_id || '')
  const [selected, setSelected] = useState(initial?.allowed_models ?? [])
  const [mode, setMode] = useState<ImageBilling['mode']>(
    prior?.mode ?? 'per_image'
  )
  const [unit, setUnit] = useState(String(fixed?.unit_price_usd ?? ''))
  const [custom, setCustom] = useState<Record<string, string>>(() =>
    Object.fromEntries(
      Object.entries(fixed?.model_prices_usd ?? {}).map(([id, price]) => [
        id,
        String(price),
      ])
    )
  )
  const tier = owner ? 'tenant' : 'platform'
  const params = new URLSearchParams({
    purpose: 'image_only',
    permission_tier: tier,
    group_id: String(group),
    pool_binding_mode: binding,
    pool_ids: all ? '' : [...ids].sort().join(','),
  })
  if (owner) params.set('owner_id', owner)
  const query = useQuery({
    queryKey: ['panel', 'image-models', params.toString()],
    queryFn: async ({ signal }) => {
      const result = await api<Catalog>(`/api/panel/models?${params}`, {
        signal,
      })
      if (
        result.purpose !== 'image_only' ||
        !Array.isArray(result.models) ||
        !Array.isArray(result.groups)
      )
        throw new Error('当前网关未提供生图候选，请检查集群版本')
      return result
    },
    retry: false,
    staleTime: 0,
    refetchOnWindowFocus: false,
  })
  const catalog = query.data
  const actual = mode === 'actual'
  const options = useMemo(
    () =>
      pools.filter(
        (p) =>
          ['openai', 'google', 'mixed'].includes(p.provider_scope) &&
          !p.id.startsWith('__virtual_')
      ),
    [pools]
  )
  const result = useMemo(() => {
    if (poolsError) return '账号池加载失败，请刷新后重试'
    if (poolsLoading || query.isFetching) return '正在核对模型和价格…'
    if (query.isError || !catalog)
      return query.error?.message || '无法读取生图候选'
    if (initial && !initial.image_config_version)
      return '配置版本缺失，请刷新密钥列表'
    if (
      !all &&
      ids.some((id) => !options.some((p) => p.id === id && p.enabled))
    )
      return '请移除已停用或失效的账号池'
    if (!all && !ids.includes(primary))
      return '请选择至少一个账号池并指定默认池'
    if (!selected.length) return '请选择允许调用的生图模型'
    if (unit.trim() && !parsePrice(unit))
      return '统一单价须为正数，最多八位小数'
    const overrides: Record<string, number> = {}
    for (const id of selected) {
      const model = catalog.models.find((m) => m.id === id)
      if (!model || reason(model, actual)) return `请检查 ${id} 的可用状态`
      if (actual) continue
      const value = custom[id]?.trim()
      if (value) {
        const price = parsePrice(value)
        if (!price) return `${id} 单价须为正数，最多八位小数`
        overrides[id] = price
      } else if (
        !unit.trim() &&
        !(mode === 'per_image' ? model.per_image_usd : model.per_request_usd)
      )
        return `请补充 ${model.display_name} 单价`
    }
    const billing: ImageBilling =
      mode === 'actual'
        ? { mode }
        : {
            mode,
            ...(unit.trim() ? { unit_price_usd: parsePrice(unit) } : {}),
            model_prices_usd: overrides,
          }
    return {
      key_mode: 'image_only',
      permission_tier: tier,
      owner_id: owner || null,
      group_id: group,
      pool_binding_mode: binding,
      allowed_pool_ids: all ? [] : ids,
      default_pool_id: all ? null : primary,
      allowed_models: selected,
      image_billing: billing,
    } satisfies ImagePolicy
  }, [
    poolsError,
    poolsLoading,
    query.isFetching,
    query.isError,
    query.error,
    catalog,
    initial,
    options,
    all,
    binding,
    ids,
    primary,
    selected,
    unit,
    custom,
    mode,
    actual,
    tier,
    owner,
    group,
  ])
  useEffect(() => {
    onPolicy(typeof result === 'string' ? null : result)
  }, [result, onPolicy])

  function togglePool(id: string, on: boolean) {
    const next = on ? [...ids, id] : ids.filter((p) => p !== id)
    setIds(next)
    if (!next.includes(primary)) setPrimary(next[0] || '')
  }
  function removeModel(id: string) {
    setSelected(selected.filter((x) => x !== id))
    setCustom((prev) => {
      const next = { ...prev }
      delete next[id]
      return next
    })
  }
  const label = 'flex min-h-7 items-center gap-2 pointer-coarse:min-h-11'
  const select = 'h-9 w-full rounded-md border bg-background px-2'
  return (
    <section className='space-y-4 text-sm'>
      <p className='text-muted-foreground'>
        仅支持所选模型的图片生成、编辑、单轮 Chat / Responses
        生图桥接、列模和自助查询。图片交付要求
        HTTP/1.1，禁止普通聊天和工具调用。
      </p>
      <div className='grid gap-3 sm:grid-cols-2'>
        <label>
          资源归属
          <select
            className={select}
            value={owner}
            onChange={(e) => setOwner(e.target.value)}
          >
            <option value=''>平台资源</option>
            {owner && !users.some((u) => u.id === owner && u.enabled) && (
              <option value={owner}>{owner} · 待核验</option>
            )}
            {users
              .filter((u) => u.enabled)
              .map((u) => (
                <option value={u.id} key={u.id}>
                  {u.username}
                </option>
              ))}
          </select>
        </label>
        <label>
          计费分组
          <select
            className={select}
            value={group}
            onChange={(e) => setGroup(Number(e.target.value))}
          >
            {!catalog?.groups.some((g) => g.id === group) && (
              <option value={group}>分组 {group}</option>
            )}
            {catalog?.groups.map((g) => (
              <option value={g.id} key={g.id}>
                {g.name} · {g.rate_multiplier}×
              </option>
            ))}
            {!catalog && group !== 1 && <option value={1}>默认分组</option>}
          </select>
        </label>
      </div>
      <fieldset className='flex flex-wrap gap-x-4'>
        <legend className='mb-1 font-medium'>可用资源</legend>
        {(
          [
            ['all_resources', '全部可用资源（含受限账号）'],
            ['strict_pool', '指定账号池'],
          ] as const
        ).map(([value, text]) => (
          <label className={label} key={value}>
            <input
              type='radio'
              name={`${uid}-binding`}
              checked={binding === value}
              onChange={() => setBinding(value)}
            />
            {text}
          </label>
        ))}
      </fieldset>
      {all ? (
        <p className='text-muted-foreground'>
          按模型自动选路：OpenAI 与 Gemini
          生图模型使用所有有额度的账号，无需先建账号池。
        </p>
      ) : (
        <fieldset className='space-y-1 rounded-lg border p-3'>
          <legend>严格账号池 · 按模型自动选路</legend>
          {!options.length && !poolsLoading && (
            <p>暂无可选的 OpenAI、Gemini 或混合池</p>
          )}
          {options.map((pool) => (
            <div
              className='flex flex-wrap items-center justify-between gap-2'
              key={pool.id}
            >
              <label className={label}>
                <input
                  type='checkbox'
                  checked={ids.includes(pool.id)}
                  disabled={!pool.enabled && !ids.includes(pool.id)}
                  onChange={(e) => togglePool(pool.id, e.target.checked)}
                />
                <span className='break-all'>
                  {pool.name}
                  {!pool.enabled ? ' · 已停用' : ''}
                </span>
                <ProviderScopeBadge scope={pool.provider_scope} />
              </label>
              {ids.includes(pool.id) && (
                <label className={label}>
                  <input
                    type='radio'
                    name={`${uid}-default`}
                    checked={primary === pool.id}
                    aria-label={`默认池 ${pool.name}`}
                    onChange={() => setPrimary(pool.id)}
                  />
                  默认池
                </label>
              )}
            </div>
          ))}
          {ids
            .filter((id) => !options.some((p) => p.id === id))
            .map((id) => (
              <Button
                key={id}
                variant='outline'
                type='button'
                onClick={() => togglePool(id, false)}
              >
                移除失效池 {id}
              </Button>
            ))}
        </fieldset>
      )}
      <fieldset className='flex flex-wrap gap-x-4'>
        <legend className='mb-1 font-medium'>计费方式</legend>
        {(['per_image', 'per_request', 'actual'] as const).map((value) => (
          <label className={label} key={value}>
            <input
              type='radio'
              name={`${uid}-billing`}
              checked={mode === value}
              onChange={() => {
                setMode(value)
                setUnit('')
                setCustom({})
              }}
            />
            {prices[value]}
          </label>
        ))}
      </fieldset>
      {actual ? (
        <p>
          仅按可核实的上游用量计费，取消不估算。GPT
          原生流式实际价仅支持单张，Gemini
          不支持流式，含缓存用量时需要覆盖缓存费率。
        </p>
      ) : (
        <div className='space-y-1'>
          <Label htmlFor={`${uid}-unit`}>
            统一终价（美元 / {mode === 'per_image' ? '张' : '次'}）
          </Label>
          <Input
            id={`${uid}-unit`}
            inputMode='decimal'
            value={unit}
            placeholder='留空继承目录价'
            onChange={(e) => setUnit(e.target.value)}
          />
          <p className='text-xs text-muted-foreground'>
            逐模型终价优先于统一终价。只有目录价和实际价应用分组倍率。
          </p>
        </div>
      )}
      {catalog &&
        (['openai', 'google'] as const).map((provider) => {
          const list = catalog.models.filter((m) => m.provider === provider)
          const batch = list.filter(
            (m) =>
              !reason(m, actual) &&
              (provider === 'google' || m.id.startsWith('gpt-image-2.6-'))
          )
          return (
            <fieldset key={provider} className='space-y-2'>
              <legend className='float-left py-2 font-semibold'>
                {provider === 'google' ? 'Gemini' : 'OpenAI'}
              </legend>
              <div className='text-right'>
                <Button
                  variant='outline'
                  size='sm'
                  type='button'
                  disabled={!batch.length}
                  onClick={() =>
                    setSelected([
                      ...new Set([...selected, ...batch.map((m) => m.id)]),
                    ])
                  }
                >
                  {provider === 'google' ? '选择 Nano Banana' : '选择 GPT 2.6'}
                </Button>
              </div>
              {list.map((m) => {
                const checked = selected.includes(m.id)
                const blocked = reason(m, actual)
                return (
                  <div className='space-y-1 rounded-md border p-3' key={m.id}>
                    <label className={label}>
                      <input
                        type='checkbox'
                        checked={checked}
                        disabled={!checked && !!blocked}
                        onChange={(e) =>
                          e.target.checked
                            ? setSelected([...selected, m.id])
                            : removeModel(m.id)
                        }
                      />
                      {m.display_name}
                    </label>
                    <p className='text-xs break-all text-muted-foreground'>
                      {[m.id, ...m.aliases, ...m.snapshots].join(' · ')}
                    </p>
                    <p className='text-xs'>
                      生成 / 编辑 · 最多 {m.max_n} 张 ·{' '}
                      {m.stream ? '支持流式' : '仅非流式'}
                    </p>
                    {blocked && (
                      <p className='text-xs text-destructive'>{blocked}</p>
                    )}
                    {checked && !actual && (
                      <Input
                        aria-label={`${m.display_name} 终价`}
                        inputMode='decimal'
                        value={custom[m.id] ?? ''}
                        placeholder='留空继承统一价或目录价'
                        onChange={(e) =>
                          setCustom({ ...custom, [m.id]: e.target.value })
                        }
                      />
                    )}
                    <p className='text-xs text-muted-foreground'>
                      {priceText(
                        m,
                        mode,
                        catalog.rate_multiplier,
                        unit,
                        custom[m.id] || ''
                      )}
                    </p>
                  </div>
                )
              })}
            </fieldset>
          )
        })}
      {catalog &&
        selected
          .filter((id) => !catalog.models.some((m) => m.id === id))
          .map((id) => (
            <Button
              key={id}
              type='button'
              variant='outline'
              onClick={() => removeModel(id)}
            >
              移除失效模型 {id}
            </Button>
          ))}
      <div role='status'>
        {typeof result === 'string'
          ? result
          : `生图专属 · ${all ? '全部可用资源' : `${ids.length} 个池`} · ${selected.length} 个模型 · ${prices[mode]}`}
      </div>
      {query.isError && (
        <Button
          type='button'
          variant='outline'
          onClick={() => void query.refetch()}
        >
          重新加载
        </Button>
      )}
    </section>
  )
}
