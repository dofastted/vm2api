import { type ReactNode, useEffect, useId, useState } from 'react'
import { ChevronDown } from 'lucide-react'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  type CatalogMode,
  type ModelPolicy,
  type PolicyDefaults,
  context1mWhitelist,
  isCatalogMode,
} from './policy'

type Props = {
  pol: ModelPolicy
  onCatalogMode: (mode: CatalogMode) => void
  onDefaults: (patch: Partial<PolicyDefaults>) => void
}

export function ModelAdvanced({ pol, onCatalogMode, onDefaults }: Props) {
  const uid = useId()
  const defs = pol.defaults || {}
  const mode = isCatalogMode(pol.catalog_mode)
    ? pol.catalog_mode
    : 'worker_intersect_policy'
  const whitelistText = context1mWhitelist(pol).join('\n')
  const fallbackVal = defs.thinking_fallback_budget ?? 4096
  const maxTokensVal = defs.max_tokens ?? 16384
  const [fallbackRaw, setFallbackRaw] = useState(String(fallbackVal))
  const [maxTokensRaw, setMaxTokensRaw] = useState(String(maxTokensVal))

  useEffect(() => {
    setFallbackRaw(String(fallbackVal))
  }, [fallbackVal])

  useEffect(() => {
    setMaxTokensRaw(String(maxTokensVal))
  }, [maxTokensVal])

  return (
    <Collapsible className='mt-4 rounded-lg border border-border/70 bg-card'>
      <CollapsibleTrigger className='flex w-full cursor-pointer items-center justify-between px-3 py-2.5 text-left text-sm font-medium transition-colors duration-200 hover:bg-muted/40 data-[state=open]:[&_svg]:rotate-180'>
        <span>高级：目录模式 · 默认参数</span>
        <ChevronDown
          className='size-4 text-muted-foreground transition-transform duration-200 motion-reduce:transition-none'
          aria-hidden='true'
        />
      </CollapsibleTrigger>
      <CollapsibleContent className='space-y-3 border-t border-border/40 px-3 py-3 text-sm'>
        <Row label='目录模式' htmlFor={`${uid}-catalog-mode`}>
          <Select
            value={mode}
            onValueChange={(v) => {
              if (isCatalogMode(v)) onCatalogMode(v)
            }}
          >
            <SelectTrigger id={`${uid}-catalog-mode`} className='h-8 w-[260px]'>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value='worker_intersect_policy'>
                Worker ∩ 策略（推荐）
              </SelectItem>
              <SelectItem value='worker_only'>仅 Worker 目录</SelectItem>
              <SelectItem value='policy_only'>仅策略矩阵</SelectItem>
            </SelectContent>
          </Select>
        </Row>
        <Row label='过滤 1M beta' htmlFor={`${uid}-strip-1m`}>
          <div className='flex items-center gap-2'>
            <Switch
              id={`${uid}-strip-1m`}
              checked={defs.strip_context_1m !== false}
              onCheckedChange={(on) => onDefaults({ strip_context_1m: on })}
              aria-label='过滤 1M beta'
            />
            <span className='text-xs text-muted-foreground'>
              {defs.strip_context_1m !== false ? '已开启' : '已关闭'}
            </span>
          </div>
        </Row>
        <div className='space-y-1'>
          <Label htmlFor={`${uid}-whitelist`}>未入库通配</Label>
          <Textarea
            id={`${uid}-whitelist`}
            className='min-h-[72px] font-mono text-xs'
            rows={3}
            value={whitelistText}
            placeholder='只兜底未设开关的新 id'
            onChange={(e) =>
              onDefaults({
                context_1m_whitelist: e.target.value
                  .split(/[\n,]+/)
                  .map((s) => s.trim())
                  .filter(Boolean),
              })
            }
          />
          <p className='text-xs text-muted-foreground'>
            行内「透传 / 剥离」优先。通配只覆盖未设开关的 dated id，例如
            claude-sonnet-5-日期。不要把 Fable / Opus 写进来。
          </p>
        </div>
        <Row label='规范化 thinking' htmlFor={`${uid}-normalize-thinking`}>
          <div className='flex items-center gap-2'>
            <Switch
              id={`${uid}-normalize-thinking`}
              checked={defs.normalize_thinking !== false}
              onCheckedChange={(on) => onDefaults({ normalize_thinking: on })}
              aria-label='规范化 thinking'
            />
            <span className='text-xs text-muted-foreground'>
              {defs.normalize_thinking !== false ? '已开启' : '已关闭'}
            </span>
          </div>
        </Row>
        <Row label='fallback budget' htmlFor={`${uid}-fallback-budget`}>
          <Input
            id={`${uid}-fallback-budget`}
            className='h-8 w-[140px]'
            type='number'
            min={0}
            value={fallbackRaw}
            onChange={(e) => {
              const next = e.target.value
              setFallbackRaw(next)
              if (next.trim() === '') return
              const parsed = Number(next)
              if (Number.isFinite(parsed) && parsed >= 0) {
                onDefaults({ thinking_fallback_budget: parsed })
              }
            }}
            onBlur={() => {
              const parsed = Number(fallbackRaw)
              const clamped =
                fallbackRaw.trim() === '' ||
                !Number.isFinite(parsed) ||
                parsed < 0
                  ? 0
                  : parsed
              setFallbackRaw(String(clamped))
              if (clamped !== fallbackVal) {
                onDefaults({ thinking_fallback_budget: clamped })
              }
            }}
          />
        </Row>
        <Row label='默认 max_tokens' htmlFor={`${uid}-max-tokens`}>
          <Input
            id={`${uid}-max-tokens`}
            className='h-8 w-[140px]'
            type='number'
            min={0}
            value={maxTokensRaw}
            onChange={(e) => {
              const next = e.target.value
              setMaxTokensRaw(next)
              if (next.trim() === '') return
              const parsed = Number(next)
              if (Number.isFinite(parsed) && parsed >= 0) {
                onDefaults({ max_tokens: parsed })
              }
            }}
            onBlur={() => {
              const parsed = Number(maxTokensRaw)
              const clamped =
                maxTokensRaw.trim() === '' ||
                !Number.isFinite(parsed) ||
                parsed < 0
                  ? 0
                  : parsed
              setMaxTokensRaw(String(clamped))
              if (clamped !== maxTokensVal) {
                onDefaults({ max_tokens: clamped })
              }
            }}
          />
        </Row>
      </CollapsibleContent>
    </Collapsible>
  )
}

function Row({
  label,
  htmlFor,
  children,
}: {
  label: string
  htmlFor?: string
  children: ReactNode
}) {
  return (
    <div className='flex flex-wrap items-center gap-3'>
      {htmlFor ? (
        <Label
          htmlFor={htmlFor}
          className='w-32 shrink-0 text-sm font-normal text-muted-foreground'
        >
          {label}
        </Label>
      ) : (
        <span className='w-32 shrink-0 text-muted-foreground'>{label}</span>
      )}
      {children}
    </div>
  )
}
