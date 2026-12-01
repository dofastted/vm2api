import { type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  VM_TIMEZONE_CUSTOM,
  resolveTimezonePickerState,
} from './create-options'
import { VmEnvironmentCard } from './environment-card'
import { TimezonePicker } from './timezone-picker'

type SelectCapture = {
  value?: string
  onValueChange?: (next: string) => void
}
type InputCapture = {
  value?: string
  onChange?: (event: { target: { value: string } }) => void
}

const captured: {
  select: SelectCapture | null
  input: InputCapture | null
} = { select: null, input: null }

const stateHarness: {
  active: boolean
  slots: unknown[]
  cursor: number
} = { active: false, slots: [], cursor: 0 }

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: <T,>(initial: T | (() => T)) => {
      if (!stateHarness.active) return actual.useState(initial)
      const idx = stateHarness.cursor++
      if (!(idx in stateHarness.slots)) {
        stateHarness.slots[idx] =
          typeof initial === 'function' ? (initial as () => T)() : initial
      }
      const setState = (next: T | ((prev: T) => T)) => {
        stateHarness.slots[idx] =
          typeof next === 'function'
            ? (next as (prev: T) => T)(stateHarness.slots[idx] as T)
            : next
      }
      return [stateHarness.slots[idx] as T, setState] as const
    },
  }
})

vi.mock('@/components/ui/select', () => ({
  Select: ({
    value,
    onValueChange,
    children,
  }: {
    value?: string
    onValueChange?: (next: string) => void
    children?: ReactNode
  }) => {
    captured.select = { value, onValueChange }
    return <div data-select-value={value}>{children}</div>
  },
  SelectTrigger: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  SelectValue: ({ placeholder }: { placeholder?: string }) => (
    <span>{placeholder}</span>
  ),
  SelectContent: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  SelectItem: ({
    value,
    children,
  }: {
    value: string
    children?: ReactNode
  }) => <option value={value}>{children}</option>,
}))

vi.mock('@/components/ui/input', () => ({
  Input: (props: Record<string, unknown>) => {
    if (props['aria-label'] === '自定义时区') {
      captured.input = {
        value: typeof props.value === 'string' ? props.value : undefined,
        onChange: props.onChange as InputCapture['onChange'],
      }
    }
    return (
      <input
        aria-label={
          typeof props['aria-label'] === 'string'
            ? props['aria-label']
            : undefined
        }
        value={typeof props.value === 'string' ? props.value : ''}
        readOnly
      />
    )
  },
}))

afterEach(() => {
  stateHarness.active = false
  stateHarness.slots = []
  stateHarness.cursor = 0
  captured.select = null
  captured.input = null
})

function render(proxy: unknown) {
  return renderToStaticMarkup(
    <VmEnvironmentCard
      vm={{ timezone: 'UTC' } as never}
      proxy={proxy as never}
      saving={false}
      onSave={() => {}}
      onFollowProxy={() => {}}
    />
  )
}

function renderPicker(value: string, onChange: (next: string) => void) {
  stateHarness.active = true
  stateHarness.cursor = 0
  captured.select = null
  captured.input = null
  try {
    return renderToStaticMarkup(
      <TimezonePicker value={value} onChange={onChange} />
    )
  } finally {
    stateHarness.active = false
  }
}

describe('proxy timezone wording', () => {
  it('keeps missing proxy data distinct from geo data without a valid timezone', () => {
    expect(render(undefined)).toContain('暂无代理出口信息')
    const invalid = render({
      geo: { country: 'US', city: 'NYC', timezone: 'bad' },
    })
    expect(invalid).toContain('代理出口时区不可用')
    expect(invalid).toContain('US · NYC')
    expect(invalid).toContain('title="代理出口时区不可用"')
  })
})

describe('TimezonePicker custom mode transitions', () => {
  it('reveals custom input from preset UTC and hides it cleanly when switching back to a preset', () => {
    expect(resolveTimezonePickerState('UTC', false)).toEqual({
      selectValue: 'UTC',
      showCustom: false,
    })
    expect(resolveTimezonePickerState('UTC', true)).toEqual({
      selectValue: VM_TIMEZONE_CUSTOM,
      showCustom: true,
    })
    expect(resolveTimezonePickerState('Pacific/Auckland', false)).toEqual({
      selectValue: VM_TIMEZONE_CUSTOM,
      showCustom: true,
    })

    let value = 'UTC'
    const onChange = vi.fn((next: string) => {
      value = next
    })

    // 1. Preset UTC starts collapsed with select showing UTC
    let html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe('UTC')
    expect(captured.input).toBeNull()
    expect(html).not.toContain('aria-label="自定义时区"')

    // 2. Selecting 自定义… from preset UTC reveals the custom input immediately
    captured.select?.onValueChange?.(VM_TIMEZONE_CUSTOM)
    expect(onChange).not.toHaveBeenCalled()
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe(VM_TIMEZONE_CUSTOM)
    expect(captured.input?.value).toBe('UTC')
    expect(html).toContain('aria-label="自定义时区"')

    // 3. Typing a custom IANA zone keeps custom mode open with valid live clock
    captured.input?.onChange?.({ target: { value: 'Pacific/Auckland' } })
    expect(value).toBe('Pacific/Auckland')
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe(VM_TIMEZONE_CUSTOM)
    expect(captured.input?.value).toBe('Pacific/Auckland')
    expect(html).toContain('aria-label="自定义时区"')
    expect(html).not.toContain('无效时区')

    // 4. Clearing the custom input stays in custom mode and surfaces 无效时区
    captured.input?.onChange?.({ target: { value: '' } })
    expect(value).toBe('')
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe(VM_TIMEZONE_CUSTOM)
    expect(html).toContain('aria-label="自定义时区"')
    expect(html).toContain('无效时区')

    // 5. Switching back to a preset clears custom mode and hides the input
    captured.select?.onValueChange?.('Asia/Shanghai')
    expect(value).toBe('Asia/Shanghai')
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe('Asia/Shanghai')
    expect(captured.input).toBeNull()
    expect(html).not.toContain('aria-label="自定义时区"')

    // 6. Entering custom mode from Asia/Shanghai and returning to the same preset hides it again
    captured.select?.onValueChange?.(VM_TIMEZONE_CUSTOM)
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe(VM_TIMEZONE_CUSTOM)
    expect(html).toContain('aria-label="自定义时区"')
    captured.select?.onValueChange?.('Asia/Shanghai')
    html = renderPicker(value, onChange)
    expect(captured.select?.value).toBe('Asia/Shanghai')
    expect(html).not.toContain('aria-label="自定义时区"')
  })

  it('auto-opens for initial non-preset values and collapses if parent externally resets to a preset', () => {
    const onChange = vi.fn()
    let html = renderPicker('Pacific/Auckland', onChange)
    expect(captured.select?.value).toBe(VM_TIMEZONE_CUSTOM)
    expect(html).toContain('aria-label="自定义时区"')

    html = renderPicker('UTC', onChange)
    expect(captured.select?.value).toBe('UTC')
    expect(html).not.toContain('aria-label="自定义时区"')
  })
})
