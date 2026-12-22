import type {
  ButtonHTMLAttributes,
  ElementType,
  InputHTMLAttributes,
  ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import useDialogState from '@/hooks/use-dialog-state'
import { flushStepperCommits } from './int-input'
import { OpenaiQuotaSection } from './openai-quota-section'
import { PoolPane } from './pool-pane'
import { QuotaTierPane } from './quota-tier-pane'
import { StepperSetting } from './scheduler-controls'
import { StickyPane } from './sticky-pane'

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

vi.mock('@/hooks/use-dialog-state')
vi.mock('@tanstack/react-router', () => ({ Link: () => null }))
// Render portal content inline so these checks exercise the actual dialog markup.
vi.mock('@radix-ui/react-dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@radix-ui/react-dialog')>()),
  Portal: ({ children }: { children: ReactNode }) => children,
}))

function renderDialog(kind: string, pane: ReactNode) {
  vi.mocked(useDialogState).mockReturnValueOnce([kind, vi.fn()])
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{pane}</QueryClientProvider>
  )
  const footer = html.slice(html.lastIndexOf('data-slot="dialog-footer"'))
  return { html, footer }
}

describe('settings dialogs', () => {
  it('exposes Claude history protection in pool auxiliary settings', () => {
    const { html, footer } = renderDialog(
      'foreign',
      <PoolPane
        pool={{ reject_foreign_session: 'observe' }}
        failover={{}}
        inference={{}}
        onPoolChange={vi.fn()}
        onFailoverChange={vi.fn()}
        onInferenceChange={vi.fn()}
      />
    )
    expect(html).toContain('辅助设置')
    expect(html).toContain('拒绝外来会话 · 观察模式')
    expect(html).toContain('外来会话处理方式')
    expect(html).toContain('强制执行')
    expect(html).toContain('可信会话记录保留期限')
    expect(html).toContain('永久')
    expect(footer).toContain('应用到草稿')
  })

  it('keeps account limits first and scrolls the body independently of the footer', () => {
    const { html, footer } = renderDialog(
      'retry',
      <PoolPane
        pool={{}}
        failover={{}}
        inference={{}}
        onPoolChange={vi.fn()}
        onFailoverChange={vi.fn()}
        onInferenceChange={vi.fn()}
      />
    )
    const body =
      html.match(
        /<div role="region"[^>]+><fieldset[^>]*>.*?<\/fieldset><\/div>/
      )?.[0] ?? ''
    expect(body).toMatch(/tabindex="0"/i)
    expect(body).toMatch(/overflow-y-auto[^>]*><fieldset/)
    expect(body).not.toContain('应用到草稿')
    expect(
      [...body.matchAll(/id="(failover-[^"]+)"/g)].slice(0, 2).map((m) => m[1])
    ).toEqual(['failover-accounts', 'failover-switches'])
    expect(body).toContain('failover-same-hop')
    expect(footer).toContain('应用到草稿')
  })

  it('locks editing and closing during save', () => {
    const { html, footer } = renderDialog(
      'binding',
      <StickyPane value={{}} saving onChange={vi.fn()} />
    )
    expect(html).toMatch(/<fieldset[^>]*disabled/)
    expect(html).not.toContain('data-slot="dialog-close"')
    expect(footer.match(/<button[^>]*disabled/g)).toHaveLength(2)
  })

  it('keeps the account list read-only', () => {
    const { footer } = renderDialog(
      'details',
      <OpenaiQuotaSection quota={{}} onChange={vi.fn()} />
    )
    expect(footer).toContain('关闭')
    expect(footer).not.toContain('应用到草稿')
  })

  it('prevents applying an invalid Claude quota', () => {
    const { footer } = renderDialog(
      'gates',
      <QuotaTierPane
        tiers={{}}
        quota={{
          exhaustion_guard_new_session: 0.95,
          exhaustion_guard_stop: 0.85,
        }}
        onChange={vi.fn()}
        onQuotaChange={vi.fn()}
      />
    )
    expect(footer).toMatch(/<button[^>]*disabled[^>]*>.*?应用到草稿/)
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
      expect(flushStepperCommits).toBeTypeOf('function')
    } finally {
      hookState.enabled = false
      hookState.values = []
    }
  })
})
