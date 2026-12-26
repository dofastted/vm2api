import { useState, type ComponentProps } from 'react'
import { Minus, Plus, RotateCcw } from 'lucide-react'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { handleRovingKeyDown, settleInt, typingInt } from './int-input'

const COARSE_HIT_CLASS =
  'relative pointer-coarse:after:absolute pointer-coarse:after:-inset-2'

/** 一排可选的小档位；当前值高亮。 */
export function ChipGroup<T extends string | number>({
  label,
  value,
  options,
  onChange,
  disabled,
}: {
  label: string
  value: T
  options: [T, string][]
  onChange: (value: T) => void
  disabled?: boolean
}) {
  const selectedIndex = options.findIndex(([v]) => v === value)
  return (
    <div
      role='radiogroup'
      aria-label={label}
      className='flex flex-wrap gap-1.5'
    >
      {options.map(([v, text], index) => {
        const on = v === value
        const isTabbable = selectedIndex >= 0 ? on : index === 0
        return (
          <button
            key={String(v)}
            type='button'
            role='radio'
            aria-checked={on}
            tabIndex={disabled ? undefined : isTabbable ? 0 : -1}
            disabled={disabled}
            onClick={() => onChange(v)}
            onKeyDown={(event) =>
              handleRovingKeyDown(event, options, index, ([nextVal]) =>
                onChange(nextVal)
              )
            }
            className={cn(
              COARSE_HIT_CLASS,
              'h-7 min-w-9 cursor-pointer rounded-md border px-2 text-xs tabular-nums transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50 max-md:min-w-11',
              on
                ? 'border-primary bg-primary text-primary-foreground'
                : 'border-border bg-background text-muted-foreground hover:border-primary/50 hover:text-foreground'
            )}
          >
            {text}
          </button>
        )
      })}
    </div>
  )
}
ChipGroup.settingRowControl = false

export function FamilyLimitSelect({
  id,
  label,
  value,
  min,
  max = 20,
  emptyText,
  onChange,
  disabled,
}: {
  id?: string
  label: string
  value: number | null
  min: 0 | 1
  max?: number
  emptyText?: string
  onChange: (value: number | null) => void
  disabled?: boolean
}) {
  // 范围大时下拉太长，改成直接填数字。
  if (max > 20) {
    return (
      <DraftIntInput
        id={id}
        className='w-28'
        aria-label={label}
        value={value ?? min}
        min={min}
        max={max}
        fallback={value ?? min}
        commitOnType
        disabled={disabled}
        onCommit={onChange}
      />
    )
  }
  return (
    <select
      id={id}
      className='max-w-full rounded-md border bg-background px-2 py-1.5 text-sm'
      aria-label={label}
      value={value ?? ''}
      disabled={disabled}
      onChange={(event) =>
        onChange(event.target.value === '' ? null : Number(event.target.value))
      }
    >
      {emptyText && <option value=''>{emptyText}</option>}
      {Array.from({ length: max + 1 - min }, (_, i) => i + min).map((n) => (
        <option key={n} value={n}>
          {n}
        </option>
      ))}
    </select>
  )
}

/** 允许临时清空或输入中间值的整数框，失焦或回车时按 [min, max] 收口。 */
function DraftIntInput({
  value,
  min,
  max,
  fallback,
  commitOnType,
  onCommit,
  ...props
}: Omit<ComponentProps<typeof Input>, 'value' | 'onChange' | 'onBlur'> & {
  value: number
  min: number
  max: number
  fallback: number
  commitOnType?: boolean
  onCommit: (next: number) => void
}) {
  const [text, setText] = useState<string | null>(null)
  const [prevValue, setPrevValue] = useState(value)
  if (value !== prevValue) {
    setPrevValue(value)
    if (!commitOnType || typingInt(text ?? '') !== value) setText(null)
  }
  const commit = (rawText: string) => {
    const settled = settleInt(rawText, min, max, fallback)
    setText(null)
    if (settled !== value) onCommit(settled)
  }
  return (
    <Input
      {...props}
      type='number'
      inputMode='numeric'
      min={min}
      max={max}
      value={text ?? value}
      onChange={(event) => {
        const raw = event.target.value
        setText(raw)
        const parsed = typingInt(raw)
        if (commitOnType && parsed !== null && parsed >= min && parsed <= max) {
          onCommit(parsed)
        }
      }}
      onBlur={() => {
        if (text === null) return
        commit(text)
      }}
      onKeyDown={(event) => {
        if (text !== null && consumeSubmitEnter(event)) commit(text)
      }}
    />
  )
}

/** 小整数用的步进器：- [n] +，范围外的输入按边界收回。 */
export function StepperSetting({
  id,
  label,
  desc,
  value,
  min,
  max,
  step = 1,
  unit,
  fallback,
  onChange,
}: {
  id: string
  label: string
  desc?: React.ReactNode
  value: number
  min: number
  max: number
  step?: number
  unit?: string
  fallback?: number
  onChange: (value: number) => void
}) {
  const clamp = (n: number) => Math.min(max, Math.max(min, n))
  const clampedValue = clamp(value)

  return (
    <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-2'>
      <div className='min-w-40 flex-1 space-y-0.5'>
        <Label htmlFor={id}>{label}</Label>
        {desc ? (
          <p className='text-xs leading-5 text-muted-foreground'>{desc}</p>
        ) : null}
      </div>
      <div className='flex items-center gap-1.5'>
        {fallback != null && fallback !== value ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 cursor-pointer gap-1 px-1.5 text-[11px] text-muted-foreground'
            onClick={() => onChange(fallback)}
            aria-label={`恢复 ${label} 默认值 ${fallback}`}
          >
            <RotateCcw className='size-3' aria-hidden />
            {fallback}
          </Button>
        ) : null}
        <div className='flex items-center rounded-md border bg-background'>
          <Tooltip>
            <TooltipTrigger asChild>
              <span
                className='inline-flex'
                tabIndex={value <= min ? 0 : undefined}
              >
                <Button
                  type='button'
                  size='icon'
                  variant='ghost'
                  className='size-8 cursor-pointer rounded-r-none'
                  disabled={value <= min}
                  aria-label={`${label}减少`}
                  onClick={() => onChange(clamp(value - step))}
                >
                  <Minus className='size-3.5' />
                </Button>
              </span>
            </TooltipTrigger>
            <TooltipContent>
              {value <= min ? `已达最小值 ${min}` : `减少 ${step}`}
            </TooltipContent>
          </Tooltip>
          <DraftIntInput
            id={id}
            min={min}
            max={max}
            step={step}
            fallback={clampedValue}
            value={value}
            onCommit={onChange}
            className='h-8 w-14 rounded-none border-0 border-x px-1 text-center tabular-nums shadow-none focus-visible:ring-0'
          />
          <Tooltip>
            <TooltipTrigger asChild>
              <span
                className='inline-flex'
                tabIndex={value >= max ? 0 : undefined}
              >
                <Button
                  type='button'
                  size='icon'
                  variant='ghost'
                  className='size-8 cursor-pointer rounded-l-none'
                  disabled={value >= max}
                  aria-label={`${label}增加`}
                  onClick={() => onChange(clamp(value + step))}
                >
                  <Plus className='size-3.5' />
                </Button>
              </span>
            </TooltipTrigger>
            <TooltipContent>
              {value >= max ? `已达最大值 ${max}` : `增加 ${step}`}
            </TooltipContent>
          </Tooltip>
        </div>
        {unit ? (
          <span className='w-6 text-xs text-muted-foreground'>{unit}</span>
        ) : null}
      </div>
    </div>
  )
}
