import { useMemo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { ProviderScope } from '@/types/panel-pools'
import { ChevronRight, Cpu, Plus, X } from 'lucide-react'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { modelPolicyQueryOptions } from '@/features/models/queries'
import {
  classifyAnthropicModelTier,
  detectPoolModelPreset,
  normalizePoolAllowedModelsList,
  POOL_MODEL_TOKEN_ANTHROPIC_LEGACY,
  POOL_MODEL_TOKEN_ANTHROPIC_NEW,
} from './pool-rules'

type PoolModelSelectorProps = {
  value: string[]
  onChange: (next: string[]) => void
  providerScope: ProviderScope
  disabled?: boolean
  className?: string
}

type CatalogModelItem = {
  id: string
  label: string
  tier: 'new' | 'legacy' | null
}

export function PoolModelSelector({
  value,
  onChange,
  providerScope,
  disabled = false,
  className,
}: PoolModelSelectorProps) {
  const normalized = useMemo(
    () => normalizePoolAllowedModelsList(value),
    [value]
  )
  const preset = useMemo(() => detectPoolModelPreset(normalized), [normalized])
  // 按产品需求，默认不展开全部模型清单，仅展示一键预设按钮
  const [showCustom, setShowCustom] = useState(false)
  const [search, setSearch] = useState('')
  const [manualId, setManualId] = useState('')

  const showAnthropicTiers =
    providerScope === 'anthropic' ||
    providerScope === 'mixed' ||
    providerScope === 'api'

  const anthropicPolicyQ = useQuery({
    ...modelPolicyQueryOptions('anthropic'),
    enabled: showCustom && showAnthropicTiers,
  })
  const openaiPolicyQ = useQuery({
    ...modelPolicyQueryOptions('openai'),
    enabled:
      showCustom &&
      (providerScope === 'openai' ||
        providerScope === 'mixed' ||
        providerScope === 'api'),
  })
  const geminiPolicyQ = useQuery({
    ...modelPolicyQueryOptions('google'),
    enabled:
      showCustom &&
      (providerScope === 'google' ||
        providerScope === 'mixed' ||
        providerScope === 'api'),
  })

  const catalogItems = useMemo<CatalogModelItem[]>(() => {
    const out: CatalogModelItem[] = []
    const seen = new Set<string>()
    const collectFrom = (
      modelsMap:
        | Record<
            string,
            { enabled?: boolean; display_name?: string; sort?: number }
          >
        | undefined,
      isAnthropic: boolean
    ) => {
      if (!modelsMap) return
      const entries = Object.entries(modelsMap)
        .filter(([, cfg]) => cfg && cfg.enabled !== false)
        .sort(
          ([aId, aCfg], [bId, bCfg]) =>
            (Number(aCfg.sort) || 999) - (Number(bCfg.sort) || 999) ||
            aId.localeCompare(bId)
        )
      for (const [id, cfg] of entries) {
        if (id === 'auto') continue
        const key = id.toLowerCase()
        if (seen.has(key)) continue
        seen.add(key)
        out.push({
          id,
          label: cfg.display_name || id,
          tier: isAnthropic ? classifyAnthropicModelTier(id) : null,
        })
      }
    }
    collectFrom(anthropicPolicyQ.data?.policy?.models, true)
    collectFrom(openaiPolicyQ.data?.policy?.models, false)
    collectFrom(geminiPolicyQ.data?.policy?.models, false)
    return out
  }, [
    anthropicPolicyQ.data?.policy?.models,
    openaiPolicyQ.data?.policy?.models,
    geminiPolicyQ.data?.policy?.models,
  ])

  const filteredCatalog = useMemo(() => {
    const q = search.trim().toLowerCase()
    if (!q) return catalogItems
    return catalogItems.filter(
      (item) =>
        item.id.toLowerCase().includes(q) ||
        item.label.toLowerCase().includes(q)
    )
  }, [catalogItems, search])

  const selectedCustomIds = useMemo(
    () =>
      normalized.filter(
        (id) =>
          id !== POOL_MODEL_TOKEN_ANTHROPIC_NEW &&
          id !== POOL_MODEL_TOKEN_ANTHROPIC_LEGACY
      ),
    [normalized]
  )

  const toggleExplicitModel = (id: string) => {
    if (disabled) return
    const explicitOnly = normalized.filter(
      (item) =>
        item !== POOL_MODEL_TOKEN_ANTHROPIC_NEW &&
        item !== POOL_MODEL_TOKEN_ANTHROPIC_LEGACY
    )
    const exists = explicitOnly.some(
      (item) => item.toLowerCase() === id.toLowerCase()
    )
    const next = exists
      ? explicitOnly.filter((item) => item.toLowerCase() !== id.toLowerCase())
      : [...explicitOnly, id]
    onChange(normalizePoolAllowedModelsList(next))
  }

  const addManualModel = () => {
    if (disabled) return
    const trimmed = manualId.trim()
    if (!trimmed) return
    const explicitOnly = normalized.filter(
      (item) =>
        item !== POOL_MODEL_TOKEN_ANTHROPIC_NEW &&
        item !== POOL_MODEL_TOKEN_ANTHROPIC_LEGACY
    )
    if (!explicitOnly.some((x) => x.toLowerCase() === trimmed.toLowerCase())) {
      onChange(normalizePoolAllowedModelsList([...explicitOnly, trimmed]))
    }
    setManualId('')
  }

  return (
    <fieldset
      className={cn('space-y-2.5 rounded-lg border bg-card/50 p-3', className)}
    >
      <legend className='flex items-center gap-1.5 text-xs font-medium'>
        <Cpu className='size-3.5 text-muted-foreground' aria-hidden='true' />
        可用模型范围（一键分层）
      </legend>

      <div className='flex flex-wrap items-center justify-between gap-1.5'>
        <div className='flex flex-wrap gap-1.5'>
          <Button
            type='button'
            size='sm'
            disabled={disabled}
            aria-pressed={preset === 'all'}
            variant='outline'
            className={cn(
              'h-7 text-xs',
              preset === 'all' &&
                'border-primary bg-primary/10 text-primary hover:bg-primary/15 hover:text-primary'
            )}
            onClick={() => onChange([])}
          >
            全部模型（不限）
          </Button>
          {showAnthropicTiers ? (
            <>
              <Button
                type='button'
                size='sm'
                disabled={disabled}
                aria-pressed={preset === 'anthropic_new'}
                variant='outline'
                className={cn(
                  'h-7 text-xs',
                  preset === 'anthropic_new' &&
                    'border-primary bg-primary/10 text-primary hover:bg-primary/15 hover:text-primary'
                )}
                onClick={() => onChange([POOL_MODEL_TOKEN_ANTHROPIC_NEW])}
              >
                Anthropic 新模型 (5-5 及以上)
              </Button>
              <Button
                type='button'
                size='sm'
                disabled={disabled}
                aria-pressed={preset === 'anthropic_legacy'}
                variant='outline'
                className={cn(
                  'h-7 text-xs',
                  preset === 'anthropic_legacy' &&
                    'border-primary bg-primary/10 text-primary hover:bg-primary/15 hover:text-primary'
                )}
                onClick={() => onChange([POOL_MODEL_TOKEN_ANTHROPIC_LEGACY])}
              >
                Anthropic 旧模型 (5-5 以前)
              </Button>
            </>
          ) : null}
        </div>
        <Button
          type='button'
          variant='ghost'
          size='sm'
          aria-expanded={showCustom}
          className='h-6 gap-1 px-2 text-[11px] text-muted-foreground'
          onClick={() => setShowCustom((prev) => !prev)}
        >
          <ChevronRight
            className={cn(
              'size-3 transition-transform',
              showCustom && 'rotate-90'
            )}
            aria-hidden='true'
          />
          指定具体模型（可选）
        </Button>
      </div>

      <p className='text-[11px] leading-relaxed text-muted-foreground'>
        {preset === 'all'
          ? '当前允许本池成员支持的所有模型；适合通用综合池。'
          : preset === 'anthropic_new'
            ? '仅放行 Claude 5-5 及以上版本模型（如 claude-sonnet-5-5、claude-opus-5-5），拦截 5-5 以前旧模型及非 Anthropic 模型。'
            : preset === 'anthropic_legacy'
              ? '仅放行 5-5 以前旧版本 Claude 模型（如 Haiku 4.5、Sonnet 4.6、Opus 4.6、Opus 5、Fable 5 等），拦截 5-5 及以上新模型；常与「0注入」组合隔离旧模型流量。'
              : `当前为自定义模型白名单（共 ${normalized.length} 项）：仅放行列表内模型。`}
      </p>

      {selectedCustomIds.length > 0 ? (
        <div className='flex flex-wrap gap-2.5 gap-y-2 pt-0.5 pointer-coarse:gap-3.5 pointer-coarse:gap-y-3'>
          {selectedCustomIds.map((id) => (
            <Badge
              key={id}
              variant='secondary'
              className='h-6 gap-1 overflow-visible py-0 ps-2 pe-0.5 font-mono text-[11px] max-md:h-11 max-md:ps-3'
            >
              {id}
              {!disabled ? (
                <Tooltip>
                  <TooltipTrigger asChild>
                    <button
                      type='button'
                      aria-label={`移除模型 ${id}`}
                      className='relative inline-flex size-6 cursor-pointer items-center justify-center rounded-xs text-muted-foreground transition-colors hover:text-destructive pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
                      onClick={() => toggleExplicitModel(id)}
                    >
                      <X className='size-3' aria-hidden='true' />
                    </button>
                  </TooltipTrigger>
                  <TooltipContent>移除模型</TooltipContent>
                </Tooltip>
              ) : null}
            </Badge>
          ))}
        </div>
      ) : null}

      {showCustom ? (
        <div className='space-y-2 border-t pt-2.5'>
          <div className='flex flex-wrap gap-1.5'>
            <Input
              value={manualId}
              disabled={disabled}
              aria-label='手动添加模型 ID'
              placeholder='手动添加模型 ID（如 claude-sonnet-4-6）'
              className='h-7 flex-1 font-mono text-xs'
              onChange={(e) => setManualId(e.target.value)}
              onKeyDown={(event) => {
                if (consumeSubmitEnter(event)) {
                  addManualModel()
                }
              }}
            />
            <Button
              type='button'
              size='sm'
              variant='secondary'
              className='h-7 text-xs'
              disabled={disabled || !manualId.trim()}
              onClick={addManualModel}
            >
              <Plus className='size-3' aria-hidden='true' />
              添加模型
            </Button>
          </div>

          <Input
            type='search'
            aria-label='筛选目录模型'
            value={search}
            placeholder='筛选目录模型…'
            className='h-7 text-xs'
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(event) => {
              if (
                event.key === 'Enter' &&
                !event.nativeEvent.isComposing &&
                event.keyCode !== 229
              ) {
                event.preventDefault()
              }
            }}
          />

          <div className='max-h-40 space-y-1 overflow-y-auto pr-1'>
            {filteredCatalog.length === 0 ? (
              <div className='py-2 text-center text-[11px] text-muted-foreground'>
                暂无匹配目录模型（可直接上方手动输入添加）
              </div>
            ) : (
              filteredCatalog.map((item) => {
                const checked = selectedCustomIds.some(
                  (id) => id.toLowerCase() === item.id.toLowerCase()
                )
                return (
                  <label
                    key={item.id}
                    className='flex cursor-pointer items-center justify-between gap-2 rounded px-1.5 py-1 text-xs hover:bg-muted/50'
                  >
                    <span className='flex min-w-0 items-center gap-2'>
                      <Checkbox
                        checked={checked}
                        disabled={disabled}
                        onCheckedChange={() => toggleExplicitModel(item.id)}
                      />
                      <span className='truncate font-mono text-[11px]'>
                        {item.id}
                      </span>
                    </span>
                    {item.tier === 'new' ? (
                      <Badge
                        variant='outline'
                        className='shrink-0 px-1.5 py-0 text-[10px] text-blue-700 dark:text-blue-300'
                      >
                        新 5-5+
                      </Badge>
                    ) : item.tier === 'legacy' ? (
                      <Badge
                        variant='outline'
                        className='shrink-0 px-1.5 py-0 text-[10px] text-amber-700 dark:text-amber-300'
                      >
                        旧 &lt;5-5
                      </Badge>
                    ) : null}
                  </label>
                )
              })
            )}
          </div>
        </div>
      ) : null}
    </fieldset>
  )
}
