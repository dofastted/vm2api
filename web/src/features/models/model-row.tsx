import { useId, useRef } from 'react'
import type { PolicyPrice } from '@/types/panel-pricing'
import { BadgeDollarSign, Gauge, SlidersHorizontal } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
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
import { Textarea } from '@/components/ui/textarea'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { EditorRow, Fact, Metric, Panel } from './model-parts'
import { PresetDiff } from './model-preset'
import {
  OpenaiCapabilityFacts,
  OpenaiCardMetrics,
  OpenaiPriceFacts,
} from './openai-model-parts'
import {
  type ModelEntry,
  type ModelParams,
  type ModelPlatform,
  type ModelPolicy,
  type Pass1mMode,
  DEFAULT_GEMINI_EFFORT,
  catalogFacts,
  contextWindowLabel,
  fastAliasState,
  geminiDefaultEffort,
  geminiSupportedEfforts,
  geminiSupportsEffort,
  passContext1mEffective,
  passContext1mMode,
  preferredGeminiDefaultEffort,
  sortGeminiEfforts,
  thinkingPolicyLabel,
} from './policy'
import {
  fmtBaseRates,
  fmtOpenaiRates,
  fmtPerM,
  priceSourceLabel,
  priceSourceVariant,
  tiersSummary,
} from './price-display'

type Props = {
  model: ModelEntry
  preset?: Omit<ModelEntry, 'id'>
  live: boolean
  pol: ModelPolicy
  pricing?: PolicyPrice | null
  open: boolean
  platform: ModelPlatform
  onToggleOpen: () => void
  onToggleEnabled: (on: boolean) => void
  onModel: (fn: (rec: Omit<ModelEntry, 'id'>) => void) => void
  onParam: (key: keyof ModelParams, value: string | number) => void
  onPass1m: (mode: Pass1mMode) => void
}

export function ModelRow({
  model,
  preset,
  live,
  pol,
  pricing,
  open,
  platform,
  onToggleOpen,
  onToggleEnabled,
  onModel,
  onParam,
  onPass1m,
}: Props) {
  const uid = useId()
  const configBtnRef = useRef<HTMLButtonElement>(null)
  const on = model.enabled !== false
  const win = contextWindowLabel(model)
  const caps = model.capabilities || {}
  const params = model.params || {}
  const defs = pol.defaults || {}
  const mode = passContext1mMode(model)
  const effective = passContext1mEffective(model, pol)
  const inheritHit = mode === 'inherit' && effective
  const drop = (model.betas?.drop || []).join(', ') || '—'
  const onEnabled = params.on_enabled || 'passthrough'
  const fallback =
    params.thinking_fallback_budget != null
      ? params.thinking_fallback_budget
      : defs.thinking_fallback_budget || 4096
  const displayName = model.display_name || model.id
  const price = pricing?.effective ?? null
  const priceSource = pricing?.source ?? null
  // GPT rows show upstream catalog facts; Google rows show Gemini default thinking effort & slot scope.
  const claude = platform === 'anthropic'
  const openai = platform === 'openai'
  const google = platform === 'google'
  const facts = openai ? catalogFacts(model) : null
  const fast =
    !openai || /-fast$/i.test(model.id) ? null : fastAliasState(model)
  const googleSupportedEfforts = google ? geminiSupportedEfforts(model) : []
  const googleSupportsEffort = google && geminiSupportsEffort(model)
  const googleDefaultEffort = google ? geminiDefaultEffort(model) : ''
  const googleRecommendedEffort = google
    ? preferredGeminiDefaultEffort(googleSupportedEfforts)
    : DEFAULT_GEMINI_EFFORT
  const googleEffortOptions = google
    ? sortGeminiEfforts([
        ...googleSupportedEfforts,
        ...(googleDefaultEffort && googleDefaultEffort !== 'off'
          ? [googleDefaultEffort]
          : []),
      ])
    : []
  const googleDefaultEffortLabel =
    googleDefaultEffort === 'off'
      ? '关闭'
      : googleSupportsEffort
        ? googleDefaultEffort
        : '不支持'
  const googleMaxTokensDefault =
    params.max_tokens_default ?? params.default_max_tokens ?? 16384
  const googleMaxTokensCap = params.max_tokens_cap ?? 65536

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (next !== open) onToggleOpen()
      }}
    >
      <div
        className={cn(
          'group rounded-xl border border-border/70 bg-card p-3 text-sm shadow-sm transition-[border-color,box-shadow,transform,background-color] duration-200 hover:-translate-y-0.5 hover:border-primary/35 hover:bg-muted/15 hover:shadow-md motion-reduce:transition-none motion-reduce:hover:translate-y-0',
          !on && 'opacity-65'
        )}
      >
        <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_auto]'>
          <div className='min-w-0 space-y-3'>
            <div className='flex items-start gap-3'>
              <div className='mt-0.5 grid size-9 shrink-0 place-items-center rounded-lg bg-muted/70 ring-1 ring-border/60'>
                <ModelVendorIcon modelId={model.id} className='size-5' />
              </div>
              <div className='min-w-0 flex-1'>
                <div className='flex flex-wrap items-center gap-2'>
                  <h3 className='truncate text-base font-semibold tracking-tight'>
                    {displayName}
                  </h3>
                  <Badge variant={live ? 'default' : 'secondary'}>
                    {live ? '对外' : '隐藏'}
                  </Badge>
                  {google &&
                  (model.id.startsWith('anti-') ||
                    model.id.startsWith('ag-')) ? (
                    <Badge variant='outline'>Antigravity 3P</Badge>
                  ) : null}
                  {on ? null : <Badge variant='outline'>停用</Badge>}
                </div>
                <p className='mt-1 truncate font-mono text-[11px] text-muted-foreground'>
                  {model.id}
                </p>
                <div className='mt-1.5 flex flex-wrap items-center gap-1.5'>
                  <span className='font-mono text-xs tabular-nums'>
                    {openai ? fmtOpenaiRates(price) : fmtBaseRates(price)}
                  </span>
                  <span className='text-[10px] text-muted-foreground'>
                    每 1M
                  </span>
                  <Badge variant={priceSourceVariant(priceSource)}>
                    {priceSourceLabel(priceSource)}
                  </Badge>
                </div>
              </div>
            </div>

            {facts ? (
              <OpenaiCardMetrics facts={facts} />
            ) : google ? (
              <div className='grid gap-2 text-xs max-md:grid-cols-2 sm:grid-cols-4'>
                <Metric label='上下文' value={win.text} strong />
                <Metric label='输出上限' value={formatK(googleMaxTokensCap)} />
                <Metric
                  label='支持思考等级'
                  value={
                    googleSupportedEfforts.length
                      ? googleSupportedEfforts.join(' / ')
                      : '不支持'
                  }
                />
                <Metric label='缺省 effort' value={googleDefaultEffortLabel} />
              </div>
            ) : (
              <div className='grid gap-2 text-xs max-md:grid-cols-2 sm:grid-cols-3'>
                <Metric
                  label='上下文'
                  value={win.native1m ? `${win.text} 能力` : win.text}
                  strong
                />
                <Metric
                  label='输出上限'
                  value={`${formatK(params.max_tokens_cap ?? 64000)}`}
                />
                <Metric label='Thinking' value={thinkingPolicyLabel(model)} />
                <Metric
                  label='缺省 effort'
                  value={
                    caps.supports_effort
                      ? params.default_effort === 'off'
                        ? '不补'
                        : params.default_effort || 'high'
                      : '上游不接受'
                  }
                />
              </div>
            )}

            {claude || google ? (
              <div className='flex flex-wrap gap-1.5'>
                {(model.aliases || []).slice(0, 4).map((alias) => (
                  <Badge key={alias} variant='outline' className='font-mono'>
                    {alias}
                  </Badge>
                ))}
                {(model.aliases || []).length > 4 ? (
                  <Badge variant='secondary'>
                    +{(model.aliases || []).length - 4}
                  </Badge>
                ) : null}
                {!(model.aliases || []).length ? (
                  <span className='text-xs text-muted-foreground'>
                    未设置别名
                  </span>
                ) : null}
              </div>
            ) : null}
          </div>

          <div className='flex items-center justify-between gap-3 sm:w-32 sm:flex-col sm:items-end'>
            <Label
              htmlFor={`${uid}-card-enabled`}
              className='flex min-h-6 cursor-pointer items-center gap-2 rounded-lg border border-border/60 bg-background/70 px-2 py-1.5 text-xs font-normal text-muted-foreground pointer-coarse:min-h-11'
            >
              <Checkbox
                id={`${uid}-card-enabled`}
                checked={on}
                onCheckedChange={(value) => onToggleEnabled(value === true)}
                aria-label={`启用 ${displayName}`}
              />
              <span>启用</span>
            </Label>
            <DialogTrigger asChild>
              <Button
                ref={configBtnRef}
                type='button'
                size='sm'
                variant='outline'
                className='gap-1.5'
                aria-label={`配置 ${displayName}`}
              >
                <SlidersHorizontal className='size-3.5' aria-hidden='true' />
                配置
              </Button>
            </DialogTrigger>
          </div>
        </div>
      </div>

      <DialogContent
        className='max-h-[min(92svh,760px)] overflow-y-auto sm:max-w-3xl'
        onCloseAutoFocus={(e) => {
          if (configBtnRef.current?.isConnected) {
            e.preventDefault()
            configBtnRef.current.focus()
          }
        }}
      >
        <DialogHeader className='gap-3'>
          <div className='flex items-start gap-3'>
            <div className='grid size-11 shrink-0 place-items-center rounded-xl bg-muted ring-1 ring-border/70'>
              <ModelVendorIcon modelId={model.id} className='size-6' />
            </div>
            <div className='min-w-0'>
              <DialogTitle className='truncate text-xl'>
                {displayName}
              </DialogTitle>
              <DialogDescription className='font-mono text-xs break-all'>
                {model.id}
              </DialogDescription>
              {facts?.description ? (
                <p className='mt-1 text-xs leading-5 text-muted-foreground'>
                  {facts.description}
                </p>
              ) : null}
            </div>
          </div>
        </DialogHeader>
        {claude && preset ? (
          <PresetDiff model={model} preset={preset} onModel={onModel} />
        ) : null}

        <div className='grid gap-4 lg:grid-cols-[minmax(0,1fr)_18rem]'>
          <section className='space-y-4'>
            <Panel
              title={claude || google ? '模型覆写' : '目录'}
              icon={<SlidersHorizontal className='size-4' />}
            >
              <EditorRow label='对外启用' htmlFor={`${uid}-dialog-enabled`}>
                <div className='flex items-center gap-2'>
                  <Checkbox
                    id={`${uid}-dialog-enabled`}
                    checked={on}
                    onCheckedChange={(value) => onToggleEnabled(value === true)}
                    aria-label='对外启用'
                  />
                  <span className='text-xs text-muted-foreground'>
                    关闭后仍保留配置，但不进入公开模型目录。
                  </span>
                </div>
              </EditorRow>
              {claude ? (
                <>
                  <EditorRow
                    label='配置的上下文窗口'
                    htmlFor={`${uid}-context-window`}
                  >
                    <NumberInput
                      id={`${uid}-context-window`}
                      value={Number(caps.context_window || 0)}
                      onChange={(value) =>
                        onModel((rec) => {
                          rec.capabilities = {
                            ...(rec.capabilities || {}),
                            context_window: value,
                          }
                        })
                      }
                    />
                    <span className='text-xs text-muted-foreground'>token</span>
                  </EditorRow>
                  <div className='space-y-2'>
                    <Label
                      htmlFor={`${uid}-aliases`}
                      className='text-xs font-medium text-muted-foreground'
                    >
                      别名
                    </Label>
                    <Textarea
                      id={`${uid}-aliases`}
                      className='min-h-24 font-mono text-xs'
                      value={(model.aliases || []).join('\n')}
                      placeholder='每行一个别名，例如 claude-haiku-5-5-private'
                      onChange={(event) =>
                        onModel((rec) => {
                          rec.aliases = splitList(event.target.value)
                        })
                      }
                    />
                  </div>
                </>
              ) : google ? (
                <div className='space-y-3'>
                  <div className='space-y-2'>
                    <Label
                      htmlFor={`${uid}-google-aliases`}
                      className='text-xs font-medium text-muted-foreground'
                    >
                      别名
                    </Label>
                    <Textarea
                      id={`${uid}-google-aliases`}
                      className='min-h-20 font-mono text-xs'
                      value={(model.aliases || []).join('\n')}
                      placeholder='每行一个别名，例如 nano-banana-2'
                      onChange={(event) =>
                        onModel((rec) => {
                          rec.aliases = splitList(event.target.value)
                        })
                      }
                    />
                  </div>
                  <p className='text-xs leading-5 text-muted-foreground'>
                    {model.id.startsWith('anti-')
                      ? '此模型为 Antigravity 第三方模型（anti- 前缀与原生 Claude 池隔离），路由到授权 Gemini / Antigravity 槽位；关闭后将不再进入公开目录或参与调度。'
                      : model.id.startsWith('ag-')
                        ? '此模型为 Antigravity 第三方模型（ag- 前缀与原生 Claude / GPT 池隔离），路由到授权 Gemini / Antigravity 槽位；关闭后将不再进入公开目录或参与调度。'
                        : '此模型仅用于 Google Gemini 系列模型与 Gemini 系列槽位；关闭后将不再进入 Gemini 公开目录，也不会调度到 Gemini 槽位。'}
                  </p>
                </div>
              ) : (
                <div className='space-y-3'>
                  <p className='text-xs leading-5 text-muted-foreground'>
                    上下文、推理强度等能力来自上游 Codex 目录，点「同步
                    GPT」刷新；GPT 请求不经过 Claude 的 thinking / max_tokens
                    整流，因此这里没有参数可调。别名请用上方的「模型映射」。
                  </p>
                  {fast ? (
                    <EditorRow label='Fast 别名' htmlFor={`${uid}-fast-alias`}>
                      <div className='flex min-w-0 flex-wrap items-center gap-2'>
                        <Checkbox
                          id={`${uid}-fast-alias`}
                          checked={fast.enabled}
                          disabled={!fast.available}
                          onCheckedChange={(value) =>
                            onModel((rec) => {
                              rec.expose_fast = value === true
                            })
                          }
                          aria-label={`公开 ${fast.alias}`}
                        />
                        <span className='font-mono text-xs'>{fast.alias}</span>
                        <span className='text-xs text-muted-foreground'>
                          使用 priority
                        </span>
                      </div>
                    </EditorRow>
                  ) : null}
                  {fast && !fast.available ? (
                    <p className='text-xs leading-5 text-muted-foreground'>
                      {fast.reason}，因此不会公开或接受此 Fast 别名。
                    </p>
                  ) : null}
                </div>
              )}
            </Panel>

            {claude ? (
              <Panel title='模型参数' icon={<Gauge className='size-4' />}>
                <EditorRow
                  label='默认 max_tokens'
                  htmlFor={`${uid}-max-tokens-default`}
                >
                  <NumberInput
                    id={`${uid}-max-tokens-default`}
                    value={params.max_tokens_default ?? 8192}
                    onChange={(value) => onParam('max_tokens_default', value)}
                  />
                </EditorRow>
                <EditorRow
                  label='max_tokens 上限'
                  htmlFor={`${uid}-max-tokens-cap`}
                >
                  <NumberInput
                    id={`${uid}-max-tokens-cap`}
                    value={params.max_tokens_cap ?? 64000}
                    onChange={(value) => onParam('max_tokens_cap', value)}
                  />
                </EditorRow>
                <EditorRow
                  label='fallback budget'
                  htmlFor={`${uid}-fallback-budget`}
                >
                  <NumberInput
                    id={`${uid}-fallback-budget`}
                    value={fallback}
                    onChange={(value) =>
                      onParam('thinking_fallback_budget', value)
                    }
                  />
                </EditorRow>
                <EditorRow label='adaptive' htmlFor={`${uid}-on-adaptive`}>
                  <Select
                    value={params.on_adaptive || 'passthrough'}
                    onValueChange={(value) => onParam('on_adaptive', value)}
                  >
                    <SelectTrigger
                      id={`${uid}-on-adaptive`}
                      className='h-8 w-full sm:w-[220px]'
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value='passthrough'>透传</SelectItem>
                      <SelectItem value='convert_to_enabled'>
                        转为 enabled + budget
                      </SelectItem>
                      <SelectItem value='strip'>剥离 thinking</SelectItem>
                    </SelectContent>
                  </Select>
                </EditorRow>
                <EditorRow label='enabled' htmlFor={`${uid}-on-enabled`}>
                  <Select
                    value={onEnabled}
                    onValueChange={(value) => onParam('on_enabled', value)}
                  >
                    <SelectTrigger
                      id={`${uid}-on-enabled`}
                      className='h-8 w-full sm:w-[220px]'
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {onEnabled === 'convert_to_adaptive' ||
                      preset?.params?.on_enabled === 'convert_to_adaptive' ? (
                        <SelectItem value='convert_to_adaptive'>
                          转为 adaptive
                        </SelectItem>
                      ) : null}
                      <SelectItem value='passthrough'>透传</SelectItem>
                      <SelectItem value='strip'>剥离 thinking</SelectItem>
                    </SelectContent>
                  </Select>
                </EditorRow>
                <EditorRow
                  label='缺省 effort'
                  htmlFor={`${uid}-default-effort`}
                >
                  <Select
                    value={params.default_effort || 'high'}
                    onValueChange={(value) => onParam('default_effort', value)}
                    disabled={!caps.supports_effort}
                  >
                    <SelectTrigger
                      id={`${uid}-default-effort`}
                      className='h-8 w-full sm:w-[220px]'
                    >
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value='off'>不补</SelectItem>
                      <SelectItem value='low'>low</SelectItem>
                      <SelectItem value='medium'>medium</SelectItem>
                      <SelectItem value='high'>high</SelectItem>
                      <SelectItem value='xhigh'>xhigh</SelectItem>
                      <SelectItem value='max'>max</SelectItem>
                    </SelectContent>
                  </Select>
                </EditorRow>
                {caps.supports_effort ? null : (
                  <p className='text-xs leading-5 text-muted-foreground'>
                    cli-node 目录可能写了缺省值，但该模型上游拒绝
                    effort，所以这里不补。
                  </p>
                )}
              </Panel>
            ) : google ? (
              <Panel title='模型参数' icon={<Gauge className='size-4' />}>
                <EditorRow
                  label='默认 max_tokens'
                  htmlFor={`${uid}-g-max-tokens-default`}
                >
                  <NumberInput
                    id={`${uid}-g-max-tokens-default`}
                    value={googleMaxTokensDefault}
                    onChange={(value) => onParam('max_tokens_default', value)}
                  />
                </EditorRow>
                <EditorRow
                  label='max_tokens 上限'
                  htmlFor={`${uid}-g-max-tokens-cap`}
                >
                  <NumberInput
                    id={`${uid}-g-max-tokens-cap`}
                    value={googleMaxTokensCap}
                    onChange={(value) => onParam('max_tokens_cap', value)}
                  />
                </EditorRow>
                <EditorRow
                  label='缺省思考等级'
                  htmlFor={`${uid}-g-default-effort`}
                >
                  <Select
                    value={googleSupportsEffort ? googleDefaultEffort : 'off'}
                    onValueChange={(value) => onParam('default_effort', value)}
                    disabled={!googleSupportsEffort}
                  >
                    <SelectTrigger
                      id={`${uid}-g-default-effort`}
                      className='h-8 w-full sm:w-[220px]'
                    >
                      <SelectValue>
                        {!googleSupportsEffort || googleDefaultEffort === 'off'
                          ? '关闭 (off)'
                          : googleDefaultEffort === googleRecommendedEffort
                            ? `${googleDefaultEffort}（默认）`
                            : googleDefaultEffort}
                      </SelectValue>
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value='off'>关闭 (off)</SelectItem>
                      {googleEffortOptions.map((tier) => (
                        <SelectItem key={tier} value={tier}>
                          {tier === googleRecommendedEffort
                            ? `${tier}（默认）`
                            : tier}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </EditorRow>
                {googleSupportsEffort ? (
                  <p className='text-xs leading-5 text-muted-foreground'>
                    Gemini 请求未携带思考等级（thinkingLevel / reasoning_effort
                    / output_config.effort 等）时自动使用此缺省值，默认{' '}
                    {googleRecommendedEffort}（有 medium 档取
                    medium，否则取最低可用档）。
                  </p>
                ) : (
                  <p className='text-xs leading-5 text-muted-foreground'>
                    该模型不支持思考等级（effort），已固定关闭。
                  </p>
                )}
              </Panel>
            ) : null}
          </section>

          <aside className='space-y-4'>
            {claude ? (
              <Panel
                title='官方 beta'
                icon={<Gauge className='size-4' />}
                compact
              >
                <Select
                  value={mode}
                  onValueChange={(value) => {
                    if (
                      value === 'true' ||
                      value === 'false' ||
                      value === 'inherit'
                    ) {
                      onPass1m(value)
                    }
                  }}
                >
                  <SelectTrigger
                    id={`${uid}-pass-1m`}
                    aria-label='官方 1M beta 策略'
                    className={cn('h-9 w-full', inheritHit && 'text-primary')}
                    title={
                      inheritHit
                        ? '未设开关，命中回退通配'
                        : mode === 'true'
                          ? '矩阵指定透传'
                          : mode === 'false'
                            ? '矩阵指定剥离'
                            : '未设，走回退通配'
                    }
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value='true'>透传 1M beta</SelectItem>
                    <SelectItem value='false'>剥离 1M beta</SelectItem>
                    <SelectItem value='inherit'>
                      {effective ? '通配 → 透传' : '通配 → 剥离'}
                    </SelectItem>
                  </SelectContent>
                </Select>
                <p className='text-xs text-muted-foreground'>
                  Beta drop：<span className='font-mono'>{drop}</span>
                </p>
              </Panel>
            ) : null}

            <Panel
              title='价格 / 计费'
              icon={<BadgeDollarSign className='size-4' />}
              compact
            >
              {claude ? (
                <>
                  <Fact label='来源' value={priceSourceLabel(priceSource)} />
                  <Fact
                    label='input / output / cache read'
                    value={`${fmtBaseRates(price)} / 1M`}
                    mono
                  />
                  {price ? (
                    <Fact
                      label='cache 5m / 1h'
                      value={`${fmtPerM(price.cache_5m)} / ${fmtPerM(price.cache_1h)}`}
                      mono
                    />
                  ) : null}
                </>
              ) : google ? (
                <>
                  <Fact label='来源' value={priceSourceLabel(priceSource)} />
                  <Fact
                    label='input / output / cache read'
                    value={`${fmtBaseRates(price)} / 1M`}
                    mono
                  />
                  {price ? (
                    <Fact label='长上下文' value={tiersSummary(price)} />
                  ) : null}
                </>
              ) : (
                <OpenaiPriceFacts price={price} source={priceSource} />
              )}
            </Panel>

            <Panel title='能力' icon={<Gauge className='size-4' />} compact>
              {facts ? (
                <OpenaiCapabilityFacts facts={facts} live={live} />
              ) : google ? (
                <>
                  <Fact label='上下文' value={win.text} />
                  <Fact label='输出上限' value={formatK(googleMaxTokensCap)} />
                  <Fact
                    label='支持思考等级'
                    value={
                      googleSupportedEfforts.length
                        ? googleSupportedEfforts.join(' / ')
                        : '不支持'
                    }
                  />
                  <Fact label='缺省思考等级' value={googleDefaultEffortLabel} />
                  <Fact
                    label='目录状态'
                    value={live ? '对外可见' : '未进入目录'}
                  />
                </>
              ) : (
                <>
                  <Fact
                    label='上下文'
                    value={win.native1m ? `${win.text} 能力` : win.text}
                  />
                  <Fact label='Thinking' value={thinkingPolicyLabel(model)} />
                  <Fact
                    label='目录状态'
                    value={live ? '对外可见' : '未进入目录'}
                  />
                </>
              )}
            </Panel>
          </aside>
        </div>

        <DialogFooter className='items-center gap-2 sm:justify-between'>
          <p className='text-xs text-muted-foreground'>
            关闭弹窗不会保存；右上角「保存更改」才会写入策略。
          </p>
          <DialogClose asChild>
            <Button type='button' variant='outline'>
              完成
            </Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function NumberInput({
  id,
  value,
  onChange,
}: {
  id?: string
  value: number
  onChange: (value: number) => void
}) {
  return (
    <Input
      id={id}
      className='field-count h-8 w-full sm:w-[150px]'
      type='number'
      min={0}
      defaultValue={String(value)}
      onChange={(event) => {
        const next = event.target.value
        if (next.trim() === '') return
        const parsed = Number(next)
        if (Number.isFinite(parsed) && parsed >= 0) {
          onChange(parsed)
        }
      }}
      onBlur={(event) => {
        const raw = event.currentTarget.value
        const parsed = Number(raw)
        const clamped =
          raw.trim() === '' || !Number.isFinite(parsed) || parsed < 0
            ? 0
            : parsed
        event.currentTarget.value = String(clamped)
        if (clamped !== value) onChange(clamped)
      }}
    />
  )
}

function splitList(value: string): string[] {
  return value
    .split(/[\n,]+/)
    .map((item) => item.trim())
    .filter(Boolean)
}

function formatK(value: number): string {
  if (value >= 1_000_000) return `${Math.floor(value / 1_000_000)}M`
  if (value >= 1000) return `${Math.floor(value / 1000)}K`
  return String(value)
}
