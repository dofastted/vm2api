import type {
  ButtonHTMLAttributes,
  ElementType,
  InputHTMLAttributes,
} from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { handleRovingKeyDown } from './int-input'
import { ChipGroup, StepperSetting } from './scheduler-controls'

const hookState = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  inputProps: undefined as InputHTMLAttributes<HTMLInputElement> | undefined,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!hookState.enabled) return actual.useState(initial)
      const index = hookState.cursor++
      if (index >= hookState.values.length) {
        hookState.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        hookState.values[index],
        (next: unknown) => {
          hookState.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(hookState.values[index])
              : next
        },
      ]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!hookState.enabled) return actual.useEffect(effect)
      hookState.effects.push(effect)
    },
  }
})

function captureStepperControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (hookState.enabled) {
      if (type === 'input') {
        hookState.inputProps = props as InputHTMLAttributes<HTMLInputElement>
      } else if (type === 'button') {
        hookState.buttons.push(props as ButtonHTMLAttributes<HTMLButtonElement>)
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureStepperControls(actual.jsx),
    jsxs: captureStepperControls(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureStepperControls(actual.jsxDEV),
  }
})

describe('scheduler controls', () => {
  it('moves ChipGroup focus with the arrow keys and wraps around', () => {
    const chipHtml = renderToStaticMarkup(
      <ChipGroup
        label='模式选择'
        value='b'
        options={[
          ['a', '选项 A'],
          ['b', '选项 B'],
          ['c', '选项 C'],
        ]}
        onChange={() => {}}
      />
    )
    expect(chipHtml).toContain('role="radiogroup"')
    expect(chipHtml).toMatch(
      /aria-checked="true"[^>]*tabindex="0"|tabindex="0"[^>]*aria-checked="true"/
    )
    expect(chipHtml).toMatch(
      /aria-checked="false"[^>]*tabindex="-1"|tabindex="-1"[^>]*aria-checked="false"/
    )

    const selected: string[] = []
    const focusFirst = vi.fn()
    const focusLast = vi.fn()
    const mkEvent = (key: string) =>
      ({
        key,
        preventDefault: vi.fn(),
        currentTarget: {
          closest: () => ({
            querySelectorAll: () => [
              { focus: focusFirst },
              { focus: vi.fn() },
              { focus: focusLast },
            ],
          }),
        },
      }) as unknown as React.KeyboardEvent<HTMLElement>

    const evRight = mkEvent('ArrowRight')
    handleRovingKeyDown(evRight, ['a', 'b', 'c'], 1, (v) => selected.push(v))
    expect(evRight.preventDefault).toHaveBeenCalled()
    expect(selected[0]).toBe('c')
    expect(focusLast).toHaveBeenCalled()

    const evWrap = mkEvent('ArrowLeft')
    handleRovingKeyDown(evWrap, ['a', 'b', 'c'], 0, (v) => selected.push(v))
    expect(selected[1]).toBe('c')
  })

  it('allows clearing and temporary out-of-range typing in StepperSetting until blur or Enter', () => {
    hookState.enabled = true
    hookState.values = []
    try {
      let current = 5
      const onChange = vi.fn((next: number) => {
        current = next
      })
      const renderStepper = () => {
        hookState.cursor = 0
        hookState.effects = []
        hookState.inputProps = undefined
        hookState.buttons = []
        return renderToStaticMarkup(
          <StepperSetting
            id='test-stepper'
            label='并发数'
            value={current}
            min={1}
            max={10}
            onChange={onChange}
          />
        )
      }

      // 清空输入时保留空字符串，不立即被 Number('')=0 夹回 min
      renderStepper()
      hookState.inputProps?.onChange?.({ target: { value: '' } } as never)
      expect(onChange).not.toHaveBeenCalled()
      expect(renderStepper()).toContain('value=""')

      // 合法输入过程不提前触发 onChange，失焦/回车/显式结算才提交
      hookState.inputProps?.onChange?.({ target: { value: '7' } } as never)
      expect(onChange).not.toHaveBeenCalled()
      expect(renderStepper()).toContain('value="7"')
      hookState.inputProps?.onBlur?.({} as never)
      expect(onChange).toHaveBeenCalledTimes(1)
      expect(onChange).toHaveBeenLastCalledWith(7)
      expect(current).toBe(7)

      // 输入临时越界值 '0'，允许保留本地草稿直到失焦才夹紧到 min=1
      renderStepper()
      hookState.inputProps?.onChange?.({ target: { value: '0' } } as never)
      expect(onChange).toHaveBeenCalledTimes(1)
      expect(renderStepper()).toContain('value="0"')
      hookState.inputProps?.onBlur?.({} as never)
      expect(onChange).toHaveBeenLastCalledWith(1)
      expect(current).toBe(1)

      // 输入超过上限的 '99'，按回车时夹紧到 max=10
      renderStepper()
      hookState.inputProps?.onChange?.({ target: { value: '99' } } as never)
      expect(onChange).toHaveBeenCalledTimes(2)
      expect(renderStepper()).toContain('value="99"')
      const preventDefault = vi.fn()
      hookState.inputProps?.onKeyDown?.({
        key: 'Enter',
        preventDefault,
        nativeEvent: { isComposing: false },
      } as never)
      expect(preventDefault).toHaveBeenCalledOnce()
      expect(onChange).toHaveBeenLastCalledWith(10)
      expect(current).toBe(10)

      // 加减按钮行为保持不变
      renderStepper()
      const decBtn = hookState.buttons.find(
        (b) => b['aria-label'] === '并发数减少'
      )
      decBtn?.onClick?.({} as never)
      expect(onChange).toHaveBeenLastCalledWith(9)
    } finally {
      hookState.enabled = false
      hookState.values = []
    }
  })
})
