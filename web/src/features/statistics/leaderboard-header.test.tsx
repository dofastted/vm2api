import type { ElementType, ReactNode } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import type { LeaderboardEntry } from '@/types/panel-statistics'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { LeaderboardSection } from './leaderboard-section'

const boardState = vi.hoisted(() => ({
  current: null as null | Record<string, unknown>,
  hookActive: false,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  selectProps: undefined as Record<string, unknown> | undefined,
  clearButtonProps: undefined as Record<string, unknown> | undefined,
  clearButtonHasSvg: false,
}))

function captureControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (boardState.hookActive && props && typeof props === 'object') {
      const record = props as Record<string, unknown>
      if (type === 'select' && record.id === 'leaderboard-mobile-sort') {
        boardState.selectProps = record
      }
      if (record.variant === 'outline' && Array.isArray(record.children)) {
        const text = record.children
          .filter((c) => typeof c === 'string')
          .join('')
        if (text.includes('取消排序')) {
          boardState.clearButtonProps = record
          boardState.clearButtonHasSvg = record.children.length > 1
        }
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxRuntime>()
  return {
    ...actual,
    jsx: captureControls(actual.jsx),
    jsxs: captureControls(actual.jsxs),
  }
})
vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxDevRuntime>()
  return { ...actual, jsxDEV: captureControls(actual.jsxDEV) }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!boardState.hookActive) return actual.useState(initial)
      const idx = boardState.cursor++
      if (idx >= boardState.values.length) {
        boardState.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        boardState.values[idx],
        (next: unknown) => {
          boardState.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(boardState.values[idx])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!boardState.hookActive) return actual.useRef(initial)
      const idx = boardState.refCursor++
      boardState.refs[idx] ??= { current: initial }
      return boardState.refs[idx]
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return { ...actual, useQuery: () => boardState.current }
})

beforeEach(() => {
  boardState.hookActive = false
  boardState.values = []
  boardState.refs = []
  boardState.cursor = 0
  boardState.refCursor = 0
  boardState.selectProps = undefined
  boardState.clearButtonProps = undefined
  boardState.clearButtonHasSvg = false
})

function entry(name: string): LeaderboardEntry {
  return {
    id: name,
    name,
    totalRequests: 1,
    successRequests: 1,
    errorRequests: 0,
    successRate: 1,
    totalTokens: 1,
    inputTokens: 1,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
    cacheCreation5mTokens: 0,
    cacheCreation1hTokens: 0,
    cacheHitRate: 0,
    totalCost: 1,
    totalActualCost: 1,
    avgDurationMs: 10,
    avgTtftMs: 5,
  }
}

function renderBoard(scopeLabels?: { vm: string }) {
  boardState.current = {
    data: { entries: [entry('alpha')] },
    error: null,
    isLoading: false,
    isFetching: false,
    isPlaceholderData: false,
  }
  return renderToStaticMarkup(
    <LeaderboardSection
      scopes={['vm']}
      tz='Asia/Shanghai'
      scope='vm'
      onScopeChange={() => {}}
      scopeLabels={scopeLabels}
    />
  )
}

describe('leaderboard scope header', () => {
  it('uses the tenant scope label in the table header', () => {
    const html = renderBoard({ vm: '可用 VM' })
    expect(html).toContain('可用 VM')
    expect(html).not.toContain('虚拟机')
  })

  it('keeps the admin virtual machine header by default', () => {
    const html = renderBoard()
    expect(html).toContain('虚拟机')
    expect(html).not.toContain('可用 VM')
  })

  it('mounts tabpanels for every scope and exposes mobile sort controls', () => {
    boardState.current = {
      data: { entries: [entry('alpha')] },
      error: null,
      isLoading: false,
      isFetching: false,
      isPlaceholderData: false,
    }
    const html = renderToStaticMarkup(
      <LeaderboardSection
        scopes={['vm', 'user', 'model']}
        tz='Asia/Shanghai'
        scope='vm'
        onScopeChange={() => {}}
      />
    )
    expect(html.match(/role="tabpanel"/g)).toHaveLength(3)
    expect(html).toContain('aria-label="排序字段"')
    expect(html).toContain('pointer-coarse:after:min-h-11')
  })

  it('uses outline + icon on mobile clear sort and returns focus to the 44px sort select', () => {
    boardState.hookActive = true
    boardState.current = {
      data: { entries: [entry('alpha')] },
      error: null,
      isLoading: false,
      isFetching: false,
      isPlaceholderData: false,
    }
    const renderInteractive = () => {
      boardState.cursor = 0
      boardState.refCursor = 0
      boardState.selectProps = undefined
      boardState.clearButtonProps = undefined
      boardState.clearButtonHasSvg = false
      return renderToStaticMarkup(
        <LeaderboardSection
          scopes={['vm']}
          tz='Asia/Shanghai'
          scope='vm'
          onScopeChange={() => {}}
        />
      )
    }

    renderInteractive()
    expect(String(boardState.selectProps?.className)).toContain(
      'pointer-coarse:min-h-11'
    )
    const selectRef = boardState.selectProps?.ref as
      { current: unknown } | undefined
    const focusSpy = vi.fn()
    if (selectRef) selectRef.current = { focus: focusSpy }

    ;(
      boardState.selectProps?.onChange as (e: {
        target: { value: string }
      }) => void
    )({ target: { value: 'totalCost' } })

    const sortedHtml = renderInteractive()
    expect(sortedHtml).toContain('取消排序')
    expect(boardState.clearButtonProps?.variant).toBe('outline')
    expect(boardState.clearButtonHasSvg).toBe(true)

    ;(boardState.clearButtonProps?.onClick as (() => void) | undefined)?.()
    expect(focusSpy).toHaveBeenCalledWith({ preventScroll: true })

    renderInteractive()
    expect(boardState.selectProps?.value).toBe('')
    expect(boardState.clearButtonProps).toBeUndefined()
  })
})

export type { ReactNode }
