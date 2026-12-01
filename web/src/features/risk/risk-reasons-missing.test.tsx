import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { RiskStatus } from './status-panel'

const state = { isLoading: false, isError: false, data: undefined as unknown }
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey?: unknown[] }) =>
      options.queryKey?.[1] === 'protocol-entry'
        ? state
        : {
            data: { items: [], rows: [], more: false },
            isLoading: false,
            isError: false,
          },
  }
})

function renderStatus() {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <RiskStatus
        onOpen={() => {}}
        onOpenSource={() => {}}
        onLocateRule={() => {}}
      />
    </QueryClientProvider>
  )
}

describe('risk pass reason states', () => {
  it('keeps loading, failure, and confirmed empty states distinct', () => {
    const passReasonSection = (html: string) =>
      html.slice(html.indexOf('放行原因'))

    state.isLoading = true
    state.isError = false
    state.data = undefined
    const loading = passReasonSection(renderStatus())

    state.isLoading = false
    state.isError = true
    const failed = passReasonSection(renderStatus())

    state.isError = false
    state.data = { passes: [] }
    const empty = passReasonSection(renderStatus())

    expect(loading).not.toBe(empty)
    expect(failed).not.toBe(empty)
    expect(loading).not.toBe(failed)
  })
})
