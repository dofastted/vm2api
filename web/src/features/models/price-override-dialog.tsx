import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Price, PricingEntry } from '@/types/panel-pricing'
import { Plus, RotateCcw, Trash2 } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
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
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { cacheFillHint } from '@/features/models/price-display'
import { invalidatePricing } from '@/features/models/queries'

const MODE_KEYS = ['fast', 'flex', 'priority', 'ultrafast'] as const
type ModeKey = (typeof MODE_KEYS)[number]

type FieldDraft = {
  input: string
  output: string
  cache_read: string
  cache_5m: string
  cache_1h: string
}

type TierDraft = FieldDraft & { above: string; unpriced: boolean }

type ImageDraft = { input: string; output: string; cache_read: string }

type Draft = FieldDraft & {
  webSearch?: number
  image_output: string
  image_request: string
  tiers: TierDraft[]
  modes: Partial<
    Record<ModeKey, (FieldDraft & { tiers?: Price['tiers'] }) | null>
  >
  /** GPT Image token band; null when the model has none. */
  image: ImageDraft | null
}

/** Anthropic prices `fast`; OpenAI service tiers are flex / priority / ultrafast; Google uses base + long-context tiers. */
const PLATFORM_MODES: Record<'anthropic' | 'openai' | 'google', ModeKey[]> = {
  anthropic: ['fast'],
  openai: ['flex', 'priority', 'ultrafast'],
  google: [],
}

const MODE_LABEL: Record<ModeKey, string> = {
  fast: 'fast',
  flex: 'flex',
  priority: 'priority',
  ultrafast: 'ultrafast',
}

function emptyFields(): FieldDraft {
  return { input: '', output: '', cache_read: '', cache_5m: '', cache_1h: '' }
}

function fromPrice(price: Price | null | undefined): FieldDraft {
  if (!price) return emptyFields()
  return {
    input: String(price.input),
    output: String(price.output),
    cache_read: String(price.cache_read),
    cache_5m: price.cache_5m == null ? '' : String(price.cache_5m),
    cache_1h: price.cache_1h == null ? '' : String(price.cache_1h),
  }
}

function fromImage(price: Price | null | undefined): ImageDraft | null {
  if (!price?.image) return null
  return {
    input: String(price.image.input),
    output: String(price.image.output),
    cache_read: String(price.image.cache_read),
  }
}

function fromEntry(entry: PricingEntry): Draft {
  const src = entry.override ?? entry.effective
  const modes: Draft['modes'] = {}
  for (const key of MODE_KEYS) {
    // Keep the scheduled builtin Ultrafast rates unless an override is explicitly enabled.
    const mode =
      key === 'ultrafast' ? entry.override?.modes?.[key] : src?.modes?.[key]
    modes[key] = mode ? { ...fromPrice(mode), tiers: mode.tiers } : null
  }
  return {
    ...fromPrice(src),
    webSearch: src?.per_call?.web_search,
    image_output: String(src?.per_call?.image_output ?? ''),
    image_request: String(src?.per_call?.image_request ?? ''),
    tiers: (src?.tiers || []).map((tier) => {
      if ('unpriced' in tier) {
        return {
          ...emptyFields(),
          above: String(tier.above),
          unpriced: true,
        }
      }
      return {
        input: String(tier.input),
        output: String(tier.output),
        cache_read: String(tier.cache_read),
        cache_5m: String(tier.cache_5m),
        cache_1h: String(tier.cache_1h),
        above: String(tier.above),
        unpriced: false,
      }
    }),
    modes,
    image:
      fromImage(src) || fromImage(entry.effective) || fromImage(entry.builtin),
  }
}

function parseReq(raw: string, label: string): number | { error: string } {
  const t = raw.trim()
  if (!t) return { error: `请填写${label}` }
  const n = Number(t)
  if (!Number.isFinite(n) || n < 0) return { error: `${label} 必须是 ≥ 0 的数` }
  return n
}

function parseOpt(
  raw: string,
  label: string
): number | undefined | { error: string } {
  const t = raw.trim()
  if (!t) return undefined
  const n = Number(t)
  if (!Number.isFinite(n) || n < 0) {
    return { error: `${label} 必须是 ≥ 0 的数` }
  }
  return n
}

/** PUT 体：cache_5m / cache_1h 可省略，交给服务端按平台补全。 */
type OverridePrice = {
  input: number
  output: number
  cache_read: number
  cache_5m?: number
  cache_1h?: number
  tiers?: Array<
    { above: number; unpriced: true } | (OverridePrice & { above: number })
  >
  modes?: {
    fast?: OverridePrice
    flex?: OverridePrice
    priority?: OverridePrice
    ultrafast?: OverridePrice
  }
  image?: { input: number; output: number; cache_read: number }
  per_call?: Price['per_call']
}

type ValidationFailure = { error: string; fieldId: string }

function assembleFields(
  d: FieldDraft,
  prefix: string,
  idPrefix: string
): OverridePrice | ValidationFailure {
  const input = parseReq(d.input, `${prefix}input`)
  if (typeof input === 'object') {
    return { ...input, fieldId: `${idPrefix}-input` }
  }
  const output = parseReq(d.output, `${prefix}output`)
  if (typeof output === 'object') {
    return { ...output, fieldId: `${idPrefix}-output` }
  }
  const cache_read = parseReq(d.cache_read, `${prefix}cache_read`)
  if (typeof cache_read === 'object') {
    return { ...cache_read, fieldId: `${idPrefix}-cache_read` }
  }
  const cache_5m = parseOpt(d.cache_5m, `${prefix}cache_5m`)
  if (typeof cache_5m === 'object') {
    return { ...cache_5m, fieldId: `${idPrefix}-cache_5m` }
  }
  const cache_1h = parseOpt(d.cache_1h, `${prefix}cache_1h`)
  if (typeof cache_1h === 'object') {
    return { ...cache_1h, fieldId: `${idPrefix}-cache_1h` }
  }
  const price: OverridePrice = { input, output, cache_read }
  if (cache_5m != null) price.cache_5m = cache_5m
  if (cache_1h != null) price.cache_1h = cache_1h
  return price
}

function assemblePrice(d: Draft): OverridePrice | ValidationFailure {
  const base = assembleFields(d, '', 'base')
  if ('error' in base) return base
  const perCall: NonNullable<Price['per_call']> = {}
  if (d.webSearch != null) perCall.web_search = d.webSearch
  for (const field of ['image_output', 'image_request'] as const) {
    if (!d[field].trim()) continue
    const amount = Number(d[field])
    if (
      !(amount > 0) ||
      !Number.isSafeInteger(Math.round(amount * 1e8)) ||
      Math.round(amount * 1e8) / 1e8 !== amount
    )
      return { fieldId: field, error: '生图固定价须为正数，最多八位小数' }
    perCall[field] = amount
  }
  if (Object.keys(perCall).length) base.per_call = perCall
  if (d.tiers.length) {
    const tiers: NonNullable<OverridePrice['tiers']> = []
    for (const [i, tier] of d.tiers.entries()) {
      const above = parseReq(tier.above, `档 ${i + 1} above`)
      if (typeof above === 'object') {
        return { ...above, fieldId: `tier-${i}-above` }
      }
      if (tier.unpriced) {
        tiers.push({ above, unpriced: true })
        continue
      }
      const body = assembleFields(tier, `档 ${i + 1} `, `tier-${i}`)
      if ('error' in body) return body
      tiers.push({ above, ...body })
    }
    base.tiers = tiers
  }
  const modes: NonNullable<OverridePrice['modes']> = {}
  for (const key of MODE_KEYS) {
    const mode = d.modes[key]
    if (!mode) continue
    const body = assembleFields(mode, `${key} `, key)
    if ('error' in body) return body
    modes[key] = mode.tiers ? { ...body, tiers: mode.tiers } : body
  }
  if (Object.keys(modes).length) base.modes = modes
  if (d.image) {
    const filled = [d.image.input, d.image.output, d.image.cache_read].some(
      (v) => v.trim() !== ''
    )
    // All blank: the server keeps the builtin image band for this model.
    if (filled) {
      const input = parseReq(d.image.input, '图像 input')
      if (typeof input === 'object') {
        return { ...input, fieldId: 'image-input' }
      }
      const cache_read = parseReq(d.image.cache_read, '图像 cached input')
      if (typeof cache_read === 'object') {
        return { ...cache_read, fieldId: 'image-cache_read' }
      }
      const output = parseReq(d.image.output, '图像 output')
      if (typeof output === 'object') {
        return { ...output, fieldId: 'image-output' }
      }
      base.image = { input, output, cache_read }
    }
  }
  return base
}

function FieldGrid({
  value,
  onChange,
  platform,
  idPrefix,
  errorFieldId,
  errorId,
}: {
  value: FieldDraft
  onChange: (next: FieldDraft) => void
  platform: 'anthropic' | 'openai' | 'google'
  idPrefix: string
  errorFieldId?: string
  errorId?: string
}) {
  const openai = platform === 'openai'
  const google = platform === 'google'
  function set(key: keyof FieldDraft, raw: string) {
    // OpenAI has one cache-write rate; keep both stored fields equal.
    if (openai && key === 'cache_5m') {
      onChange({ ...value, cache_5m: raw, cache_1h: raw })
      return
    }
    onChange({ ...value, [key]: raw })
  }
  const fields = openai
    ? ([
        ['input', 'input', true],
        ['cache_read', 'cached input', true],
        ['output', 'output', true],
        ['cache_5m', 'cache write', false],
      ] as const)
    : google
      ? ([
          ['input', 'input', true],
          ['output', 'output', true],
          ['cache_read', 'cache read', true],
        ] as const)
      : ([
          ['input', 'input', true],
          ['output', 'output', true],
          ['cache_read', 'cache read', true],
          ['cache_5m', '5m write', false],
          ['cache_1h', '1h write', false],
        ] as const)
  return (
    <div
      className={cn(
        'grid gap-2',
        openai ? 'sm:grid-cols-4' : google ? 'sm:grid-cols-3' : 'sm:grid-cols-5'
      )}
    >
      {fields.map(([key, label, required]) => {
        const fieldId = `${idPrefix}-${key}`
        const isInvalid = errorFieldId === fieldId
        return (
          <div key={key} className='space-y-1'>
            <Label htmlFor={fieldId} className='text-xs'>
              {label}
              {required ? '' : ' · 可空'}
            </Label>
            <Input
              id={fieldId}
              inputMode='decimal'
              aria-invalid={isInvalid}
              aria-describedby={isInvalid ? errorId : undefined}
              value={value[key]}
              placeholder={
                openai && key === 'cache_5m'
                  ? '缺省 0'
                  : key === 'cache_5m' || key === 'cache_1h'
                    ? cacheFillHint(platform, key, value.input)
                    : undefined
              }
              onChange={(e) => set(key, e.target.value)}
            />
          </div>
        )
      })}
    </div>
  )
}

export function PriceOverrideDialog({
  entry,
  open,
  onOpenChange,
}: {
  entry: PricingEntry | null
  open: boolean
  onOpenChange: (open: boolean) => void
}) {
  const qc = useQueryClient()
  const [confirmReset, setConfirmReset] = useState(false)
  const [confirmDeleteTierIndex, setConfirmDeleteTierIndex] = useState<
    number | null
  >(null)
  const addTierBtnRef = useRef<HTMLButtonElement>(null)
  const tierDeleteBtnRefs = useRef<Record<number, HTMLButtonElement | null>>({})
  const tierRestoreFocusRef = useRef<HTMLElement | null>(null)
  const [formError, setFormError] = useState<{
    fieldId: string
    message: string
  } | null>(null)
  const [draft, setDraft] = useState<Draft>(() =>
    entry
      ? fromEntry(entry)
      : {
          ...emptyFields(),
          tiers: [],
          modes: {},
          image: null,
          image_request: '',
          image_output: '',
        }
  )

  useEffect(() => {
    if (open && entry) {
      setDraft(fromEntry(entry))
      setConfirmDeleteTierIndex(null)
      setFormError(null)
    }
    if (!open) {
      setConfirmReset(false)
      setConfirmDeleteTierIndex(null)
      setFormError(null)
    }
  }, [open, entry])

  const key =
    entry?.override_key || (entry ? `${entry.platform}/${entry.id}` : '')

  const save = useMutation({
    mutationFn: (price: OverridePrice) =>
      api('/api/panel/pricing/overrides', {
        method: 'PUT',
        body: JSON.stringify({ key, price }),
      }),
    onSuccess: async () => {
      toast.success('覆盖已保存')
      await invalidatePricing(qc)
      onOpenChange(false)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const reset = useMutation({
    mutationFn: () =>
      api('/api/panel/pricing/overrides', {
        method: 'PUT',
        body: JSON.stringify({ key, price: null }),
      }),
    onSuccess: async () => {
      toast.success('已清除覆盖')
      setConfirmReset(false)
      await invalidatePricing(qc)
      onOpenChange(false)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (!entry) return null
  const platform = entry.platform
  const pending = save.isPending || reset.isPending

  function submit() {
    if (pending) return
    const price = assemblePrice(draft)
    if ('error' in price) {
      setFormError({ fieldId: price.fieldId, message: price.error })
      toast.error(price.error)
      requestAnimationFrame(() => {
        document.getElementById(price.fieldId)?.focus()
      })
      return
    }
    setFormError(null)
    save.mutate(price)
  }

  return (
    <>
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (pending && !next) return
          onOpenChange(next)
        }}
      >
        <DialogContent className='max-h-[min(92svh,760px)] overflow-y-auto sm:max-w-3xl'>
          <DialogHeader>
            <DialogTitle>覆盖价格 · {entry.id}</DialogTitle>
            <DialogDescription>
              {platform === 'openai'
                ? 'input / cached input / output 必填（USD / 1M），cache write 可空。'
                : platform === 'google'
                  ? 'input / output / cache_read 必填（USD / 1M），可按需配置长上下文档位。'
                  : 'input / output / cache_read 必填（USD / 1M），cache_5m / cache_1h 可空，按平台补全。'}{' '}
              key {key}
            </DialogDescription>
          </DialogHeader>

          <form
            noValidate
            autoComplete='off'
            className='space-y-5'
            onSubmit={(e) => {
              e.preventDefault()
              submit()
            }}
          >
            <section className='space-y-2'>
              <h4 className='text-sm font-medium'>基础价</h4>
              <FieldGrid
                idPrefix='base'
                platform={platform}
                value={draft}
                errorFieldId={formError?.fieldId}
                errorId='price-override-error'
                onChange={(next) => {
                  setFormError(null)
                  setDraft({ ...draft, ...next })
                }}
              />
            </section>

            <section className='space-y-2'>
              <div className='flex items-center justify-between gap-2'>
                <h4 className='text-sm font-medium'>长上下文档</h4>
                <Button
                  ref={addTierBtnRef}
                  type='button'
                  size='sm'
                  variant='outline'
                  onClick={() => {
                    setFormError(null)
                    setDraft({
                      ...draft,
                      tiers: [
                        ...draft.tiers,
                        { ...emptyFields(), above: '', unpriced: false },
                      ],
                    })
                  }}
                >
                  <Plus className='size-3.5' aria-hidden='true' />
                  添加档位
                </Button>
              </div>
              {draft.tiers.length === 0 ? (
                <p className='text-xs text-muted-foreground'>
                  无档位时整单按基础价。prompt = input + cache_read + 写入。
                </p>
              ) : (
                <div className='space-y-3'>
                  {draft.tiers.map((tier, i) => (
                    <div
                      key={i}
                      className='space-y-2 rounded-lg border border-border/70 p-3'
                    >
                      <div className='flex flex-wrap items-center gap-3'>
                        <Label className='text-xs' htmlFor={`tier-${i}-above`}>
                          above
                        </Label>
                        <Input
                          id={`tier-${i}-above`}
                          className='w-32'
                          inputMode='numeric'
                          aria-invalid={
                            formError?.fieldId === `tier-${i}-above`
                          }
                          aria-describedby={
                            formError?.fieldId === `tier-${i}-above`
                              ? 'price-override-error'
                              : undefined
                          }
                          value={tier.above}
                          placeholder='200000'
                          onChange={(e) => {
                            setFormError(null)
                            const tiers = draft.tiers.slice()
                            tiers[i] = { ...tier, above: e.target.value }
                            setDraft({ ...draft, tiers })
                          }}
                        />
                        <div className='flex items-center gap-2'>
                          <Checkbox
                            id={`tier-${i}-unpriced`}
                            className='relative after:absolute after:-inset-1 pointer-coarse:after:-inset-3.5'
                            checked={tier.unpriced}
                            onCheckedChange={(v) => {
                              setFormError(null)
                              const tiers = draft.tiers.slice()
                              tiers[i] = { ...tier, unpriced: v === true }
                              setDraft({ ...draft, tiers })
                            }}
                          />
                          <Label
                            htmlFor={`tier-${i}-unpriced`}
                            className='flex min-h-6 cursor-pointer items-center py-1 text-xs font-normal pointer-coarse:min-h-11'
                          >
                            该档未定价
                          </Label>
                        </div>
                        <Button
                          ref={(el) => {
                            tierDeleteBtnRefs.current[i] = el
                          }}
                          type='button'
                          size='sm'
                          variant='destructive-outline'
                          className='ms-auto'
                          aria-label={`删除第 ${i + 1} 档`}
                          onClick={() => {
                            tierRestoreFocusRef.current =
                              tierDeleteBtnRefs.current[i]
                            setConfirmDeleteTierIndex(i)
                          }}
                        >
                          <Trash2 className='size-3.5' aria-hidden='true' />
                          删除档位
                        </Button>
                      </div>
                      {tier.unpriced ? null : (
                        <FieldGrid
                          idPrefix={`tier-${i}`}
                          platform={platform}
                          value={tier}
                          errorFieldId={formError?.fieldId}
                          errorId='price-override-error'
                          onChange={(next) => {
                            setFormError(null)
                            const tiers = draft.tiers.slice()
                            tiers[i] = { ...tier, ...next }
                            setDraft({ ...draft, tiers })
                          }}
                        />
                      )}
                    </div>
                  ))}
                </div>
              )}
            </section>

            {MODE_KEYS.some(
              (mode) =>
                PLATFORM_MODES[platform].includes(mode) || draft.modes[mode]
            ) ? (
              <section className='space-y-3'>
                <h4 className='text-sm font-medium'>
                  {platform === 'openai'
                    ? '服务档位价（flex / priority / ultrafast）'
                    : '档位价（fast）'}
                </h4>
                {MODE_KEYS
                  // An existing price for the other platform's mode stays visible so it is not lost.
                  .filter(
                    (mode) =>
                      PLATFORM_MODES[platform].includes(mode) ||
                      draft.modes[mode]
                  )
                  .map((mode) => {
                    const modeDraft = draft.modes[mode]
                    return (
                      <div key={mode} className='space-y-2'>
                        <div className='flex items-center gap-2'>
                          <Checkbox
                            id={`mode-${mode}-enabled`}
                            className='relative after:absolute after:-inset-1 pointer-coarse:after:-inset-3.5'
                            checked={Boolean(modeDraft)}
                            onCheckedChange={(v) => {
                              setFormError(null)
                              setDraft({
                                ...draft,
                                modes: {
                                  ...draft.modes,
                                  [mode]: v === true ? emptyFields() : null,
                                },
                              })
                            }}
                          />
                          <Label
                            htmlFor={`mode-${mode}-enabled`}
                            className='flex min-h-6 cursor-pointer items-center py-1 text-sm font-normal pointer-coarse:min-h-11'
                          >
                            {MODE_LABEL[mode]}
                          </Label>
                        </div>
                        {modeDraft ? (
                          <FieldGrid
                            idPrefix={mode}
                            platform={platform}
                            value={modeDraft}
                            errorFieldId={formError?.fieldId}
                            errorId='price-override-error'
                            onChange={(next) => {
                              setFormError(null)
                              setDraft({
                                ...draft,
                                modes: {
                                  ...draft.modes,
                                  [mode]: { ...modeDraft, ...next },
                                },
                              })
                            }}
                          />
                        ) : null}
                      </div>
                    )
                  })}
              </section>
            ) : null}

            {draft.image ? (
              <section className='space-y-2'>
                <h4 className='text-sm font-medium'>生图目录固定价</h4>
                <div className='grid gap-2 sm:grid-cols-2'>
                  {(['image_output', 'image_request'] as const).map((field) => (
                    <div key={field} className='space-y-1'>
                      <Label htmlFor={field}>
                        美元 /{' '}
                        {field === 'image_output'
                          ? '成功交付张数'
                          : '成功请求次数'}
                      </Label>
                      <Input
                        id={field}
                        inputMode='decimal'
                        placeholder='未设置'
                        aria-invalid={formError?.fieldId === field}
                        aria-describedby={
                          formError?.fieldId === field
                            ? 'price-override-error'
                            : undefined
                        }
                        value={draft[field]}
                        onChange={(e) =>
                          setDraft({ ...draft, [field]: e.target.value })
                        }
                      />
                    </div>
                  ))}
                </div>
                <h4 className='text-sm font-medium'>图像 token</h4>
                <p className='text-xs text-muted-foreground'>
                  图像输入 / 输出 token 单价（USD / 1M）；上方基础价只计文本
                  token。专属密钥实际价需要完整图像费率。
                </p>
                <div className='grid gap-2 sm:grid-cols-3'>
                  {(
                    [
                      ['input', 'input'],
                      ['cache_read', 'cached input'],
                      ['output', 'output'],
                    ] as const
                  ).map(([field, label]) => {
                    const fieldId = `image-${field}`
                    const isInvalid = formError?.fieldId === fieldId
                    return (
                      <div key={field} className='space-y-1'>
                        <Label htmlFor={fieldId} className='text-xs'>
                          {label}
                        </Label>
                        <Input
                          id={fieldId}
                          inputMode='decimal'
                          aria-invalid={isInvalid}
                          aria-describedby={
                            isInvalid ? 'price-override-error' : undefined
                          }
                          value={draft.image?.[field] ?? ''}
                          onChange={(e) => {
                            setFormError(null)
                            setDraft({
                              ...draft,
                              image: {
                                ...(draft.image as ImageDraft),
                                [field]: e.target.value,
                              },
                            })
                          }}
                        />
                      </div>
                    )
                  })}
                </div>
              </section>
            ) : null}

            {formError ? (
              <p
                id='price-override-error'
                role='alert'
                className='text-xs text-destructive'
              >
                {formError.message}
              </p>
            ) : null}

            <DialogFooter className='gap-2 sm:justify-between'>
              <Button
                type='button'
                variant='destructive-outline'
                disabled={!entry.override || pending}
                onClick={() => setConfirmReset(true)}
              >
                <RotateCcw className='size-4' aria-hidden='true' />
                重置覆盖
              </Button>
              <div className='flex gap-2'>
                <Button
                  type='button'
                  variant='outline'
                  disabled={pending}
                  onClick={() => onOpenChange(false)}
                >
                  取消
                </Button>
                <Button
                  type='submit'
                  loading={save.isPending}
                  disabled={pending}
                >
                  保存覆盖
                </Button>
              </div>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>

      <ConfirmDialog
        open={confirmReset}
        onOpenChange={(next) => {
          if (!reset.isPending) setConfirmReset(next)
        }}
        title={`重置 ${entry.id} 的价格覆盖`}
        desc='清除后将恢复使用内置表或 models.dev 的默认计价，当前自定义价格与档位会被删除，无法撤销。'
        confirmText='重置覆盖'
        destructive
        isLoading={reset.isPending}
        handleConfirm={() => reset.mutate()}
      />
      <ConfirmDialog
        open={confirmDeleteTierIndex !== null}
        onOpenChange={(next) => {
          if (!next) {
            setConfirmDeleteTierIndex(null)
            const target = tierRestoreFocusRef.current
            tierRestoreFocusRef.current = null
            if (typeof requestAnimationFrame === 'function') {
              requestAnimationFrame(() => {
                if (target?.isConnected) target.focus()
                else addTierBtnRef.current?.focus()
              })
            }
          }
        }}
        title={`删除第 ${(confirmDeleteTierIndex ?? 0) + 1} 档计价？`}
        desc='确认后将从此价格草稿中移除该长上下文档位（点击保存覆盖后提交生效）。'
        confirmText='删除档位'
        destructive
        isLoading={false}
        cancelBtnText='取消'
        handleConfirm={() => {
          if (confirmDeleteTierIndex === null) return
          const targetIdx = confirmDeleteTierIndex
          setFormError(null)
          tierRestoreFocusRef.current = addTierBtnRef.current
          setDraft({
            ...draft,
            tiers: draft.tiers.filter((_, j) => j !== targetIdx),
          })
          setConfirmDeleteTierIndex(null)
        }}
      />
    </>
  )
}
