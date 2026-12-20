import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'

vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({ open, children }: { open: boolean; children: ReactNode }) =>
    open ? <div data-testid='dialog'>{children}</div> : null,
  DialogContent: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogDescription: ({ children }: { children: ReactNode }) => (
    <p>{children}</p>
  ),
  DialogFooter: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogHeader: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DialogTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
}))

afterEach(() => {
  vi.resetModules()
  vi.doUnmock('react')
  vi.doUnmock('@tanstack/react-query')
})

describe('SubscriptionExpiryDialog', () => {
  it('renders date bounds min=2000-01-01 and max=2100-12-31 matching backend range', async () => {
    const { SubscriptionExpiryDialog } =
      await import('./subscription-expiry-dialog')
    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SubscriptionExpiryDialog
          vm={{
            id: 'cc-01',
            name: 'Claude 01',
            subscription_expires_at: '2026-12-20',
            subscription_expires_source: 'manual',
          }}
          open
          onOpenChange={vi.fn()}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('type="date"')
    expect(html).toContain('min="2000-01-01"')
    expect(html).toContain('max="2100-12-31"')
  })

  it('does not reset edited date when polling creates a new vm object reference for the same id', async () => {
    vi.resetModules()

    let stateValue: unknown
    let stateSetter: ((next: unknown) => void) | undefined
    const refs: Array<{ current: unknown }> = []
    let pendingEffects: Array<() => void> = []

    const actualReact = await vi.importActual<typeof import('react')>('react')
    vi.doMock('react', () => ({
      ...actualReact,
      useState: (initial: unknown) => {
        if (stateSetter === undefined) {
          stateValue = initial
          stateSetter = (next: unknown) => {
            stateValue =
              typeof next === 'function'
                ? (next as (prev: unknown) => unknown)(stateValue)
                : next
          }
        }
        return [stateValue, stateSetter] as const
      },
      useRef: (initial: unknown) => {
        const index = refIndex++
        return (refs[index] ??= { current: initial })
      },
      useEffect: (effect: () => void) => {
        pendingEffects.push(effect)
      },
    }))

    const actualReactQuery = await vi.importActual<
      typeof import('@tanstack/react-query')
    >('@tanstack/react-query')
    vi.doMock('@tanstack/react-query', () => ({
      ...actualReactQuery,
      useQueryClient: () => ({ invalidateQueries: vi.fn() }),
      useMutation: () => ({ mutate: vi.fn(), isPending: false }),
    }))

    const { SubscriptionExpiryDialog } =
      await import('./subscription-expiry-dialog')

    function findElement(
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>> | null {
      if (!node || typeof node !== 'object') return null
      if (Array.isArray(node)) {
        for (const child of node) {
          const hit = findElement(child, pred)
          if (hit) return hit
        }
        return null
      }
      const el = node as ReactElement<Record<string, unknown>>
      if (pred(el)) return el
      return findElement(el.props?.children as ReactNode, pred)
    }

    let refIndex = 0
    const renderStep = (props: {
      vm: Vm | null
      open: boolean
      preserveDraft?: boolean
    }) => {
      pendingEffects = []
      refIndex = 0
      SubscriptionExpiryDialog({
        ...props,
        onOpenChange: vi.fn(),
      })
      for (const eff of pendingEffects) eff()
      refIndex = 0
      return SubscriptionExpiryDialog({
        ...props,
        onOpenChange: vi.fn(),
      })
    }

    const vm1: Vm = {
      id: 'cc-01',
      subscription_expires_at: '2026-12-20',
      subscription_expires_source: 'manual',
    }

    // Open -> initializes to vm1's expiry date.
    let tree = renderStep({ vm: vm1, open: true })
    let input = findElement(
      tree,
      (el) => el.props?.id === 'vm-subscription-expiry-date'
    )
    expect(input?.props.value).toBe('2026-12-20')

    // User edits the input locally before saving.
    ;(input?.props.onChange as (e: { target: { value: string } }) => void)({
      target: { value: '2027-06-01' },
    })

    // 5s background poll returns a fresh object reference for the same slot id.
    tree = renderStep({
      vm: { ...vm1, utilization_5h: 0.42 },
      open: true,
    })
    input = findElement(
      tree,
      (el) => el.props?.id === 'vm-subscription-expiry-date'
    )
    expect(input?.props.value).toBe('2027-06-01')

    // Switching to another VM while open re-initializes to the new VM's date.
    tree = renderStep({
      vm: {
        id: 'cc-02',
        subscription_expires_at: '2027-01-15',
        subscription_expires_source: 'manual',
      },
      open: true,
    })
    input = findElement(
      tree,
      (el) => el.props?.id === 'vm-subscription-expiry-date'
    )
    expect(input?.props.value).toBe('2027-01-15')

    // Closing and re-opening vm1 resets back to vm1's persisted date.
    renderStep({ vm: vm1, open: false })
    tree = renderStep({ vm: vm1, open: true })
    input = findElement(
      tree,
      (el) => el.props?.id === 'vm-subscription-expiry-date'
    )
    expect(input?.props.value).toBe('2026-12-20')

    const retained = { vm: vm1, open: true, preserveDraft: true }
    tree = renderStep(retained)
    const field = () =>
      findElement(tree, (el) => el.props?.id === 'vm-subscription-expiry-date')
    ;(field()?.props.onChange as (e: { target: { value: string } }) => void)({
      target: { value: '2028-05-12' },
    })
    renderStep({ ...retained, open: false })
    tree = renderStep({
      ...retained,
      vm: {
        ...vm1,
        subscription_expires_at: null,
        subscription_expires_source: null,
      },
    })
    expect(field()?.props.value).toBe('2028-05-12')
    expect(
      findElement(tree, (el) => el.props?.children === '重新设置到期日期')
    ).not.toBeNull()
    tree = renderStep({
      ...retained,
      vm: { ...vm1, account_uuid: 'next-account' },
    })
    expect(field()?.props.value).toBe('2026-12-20')
  })
})
