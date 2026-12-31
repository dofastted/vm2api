import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PanelCapabilities } from '@/extensions/types'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PanelCapabilitiesContext } from '@/features/auth/capabilities'
import { LogsPage } from './index'

const harness = vi.hoisted(() => ({
  state: null as null | {
    values: unknown[]
    cursor: number
    refs: { current: unknown }[]
    refCursor: number
  },
  fetches: [] as string[],
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useRef: (initial: unknown) => {
      const h = harness.state
      if (!h) return actual.useRef(initial)
      const i = h.refCursor++
      h.refs[i] ??= { current: initial }
      return h.refs[i]
    },
    useState: (initial: unknown) => {
      const h = harness.state
      if (!h) return actual.useState(initial as never)
      const i = h.cursor++
      if (i >= h.values.length) {
        h.values[i] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.values[i],
        (next: unknown) => {
          h.values[i] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(h.values[i])
              : next
        },
      ]
    },
  }
})
vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  getRouteApi: () => ({ useNavigate: () => () => {}, useSearch: () => ({}) }),
}))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  panelFetch: vi.fn((url: string) => {
    harness.fetches.push(url)
    return new Promise(() => {})
  }),
}))
vi.mock('sonner', () => ({ toast: { error: vi.fn(), success: vi.fn() } }))

beforeEach(() => {
  harness.state = { values: [], cursor: 0, refs: [], refCursor: 0 }
  harness.fetches = []
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
})
afterEach(() => {
  harness.state = null
  vi.unstubAllGlobals()
})

const CAN: PanelCapabilities = {
  readOnly: false,
  revealNode: false,
  canExport: true,
}
const CANNOT: PanelCapabilities = { ...CAN, canExport: false }

function probe(caps: PanelCapabilities): ReactElement {
  renderOnce(caps)
  return renderOnce(caps)
}

function renderOnce(caps: PanelCapabilities): ReactElement {
  harness.state!.cursor = 0
  harness.state!.refCursor = 0
  let tree: ReactElement | null = null
  function Probe() {
    tree = LogsPage() as ReactElement
    return null
  }
  renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <PanelCapabilitiesContext.Provider value={caps}>
        <Probe />
      </PanelCapabilitiesContext.Provider>
    </QueryClientProvider>
  )
  return tree!
}

function find(
  node: ReactNode,
  match: (el: ReactElement<Record<string, unknown>>) => boolean
): ReactElement<Record<string, unknown>> | undefined {
  if (!isValidElement<Record<string, unknown>>(node)) return undefined
  if (match(node)) return node
  for (const child of Children.toArray(node.props.children as ReactNode)) {
    const hit = find(child, match)
    if (hit) return hit
  }
  return undefined
}

const exportButton = (tree: ReactElement) =>
  find(tree, (el) =>
    Children.toArray(el.props.children as ReactNode).includes('导出')
  )
const exportDialog = (tree: ReactElement) =>
  find(tree, (el) => typeof el.props.onExport === 'function')

describe('P2-4 revoking canExport closes and blocks the export dialog', () => {
  it('opens the dialog while export is allowed', () => {
    const tree = probe(CAN)
    ;(exportButton(tree)!.props.onClick as () => void)()
    const dialog = exportDialog(probe(CAN))
    expect(dialog?.props.open).toBe(true)
  })

  it('unmounts an open dialog once export is revoked', () => {
    ;(exportButton(probe(CAN))!.props.onClick as () => void)()
    expect(exportDialog(probe(CAN))?.props.open).toBe(true)
    const revoked = probe(CANNOT)
    expect(exportButton(revoked)).toBeUndefined()
    expect(exportDialog(revoked)).toBeUndefined()
    expect(exportDialog(probe(CAN))?.props.open).toBe(false)
  })

  it('rejects a submit captured before revocation without any request', async () => {
    ;(exportButton(probe(CAN))!.props.onClick as () => void)()
    const dialog = exportDialog(probe(CAN))
    const submit = dialog!.props.onExport as (opts: unknown) => Promise<void>
    const opts = {
      format: 'csv',
      scope: 'current',
      errorClass: '',
      window: '24h',
      includeMuted: false,
      limit: 100,
    }
    probe(CANNOT)
    const pending = submit(opts)
    expect(harness.fetches).toEqual([])
    await expect(pending).rejects.toThrow('没有导出权限')
    probe(CAN)
    void submit(opts)
    await Promise.resolve()
    expect(harness.fetches).toHaveLength(1)
  })
})
