import type { QueryClient } from '@tanstack/react-query'
import type { MeResponse } from '@/types/panel-auth'
import { ApiError, api } from '@/lib/api'
import {
  type PanelSessionChangeEvent,
  type PanelSessionController,
  defaultPanelSessionController,
  hasSession,
  sessionToken,
  storedUser,
} from '@/lib/session'

const PANEL_ME_QUERY_KEY = ['panel', 'me'] as const

function fetchPanelMe(queryClient: QueryClient): Promise<MeResponse> {
  return queryClient.fetchQuery({
    queryKey: PANEL_ME_QUERY_KEY,
    queryFn: ({ signal }) => api<MeResponse>('/api/panel/me', { signal }),
    staleTime: 5 * 60_000,
    retry: false,
  })
}

/**
 * Cancel all in-flight queries and clear the entire TanStack Query cache on
 * login, logout, 401 expiry, or account switch so data prefetched or loaded
 * under one account can never leak into another account's view.
 */
export async function resetPanelQuerySession(
  queryClient: QueryClient
): Promise<void> {
  const cancelling = queryClient.cancelQueries()
  queryClient.clear()
  await cancelling
}

export type PanelSessionIdentityRefresh = {
  event: PanelSessionChangeEvent
  prevUser: string
  nextMe: MeResponse
  userChanged: boolean
}

export type BindPanelQuerySessionOptions = {
  queryClient: QueryClient
  session?: PanelSessionController
  getCurrentUser?: () => string
  onSyncAuthStore?: (state: {
    token: string
    user: string
    me: MeResponse | null
    epoch: number
  }) => void
  onIdentityRefreshed?: (info: PanelSessionIdentityRefresh) => void
  onSignedOut?: (event: PanelSessionChangeEvent) => void
}

/**
 * Wire a tab's QueryClient to cross-tab session notifications (BroadcastChannel
 * with storage-event fallback). On remote login/logout/expiry, cancels in-flight
 * queries, clears cached data, re-fetches `/api/panel/me`, and notifies the host
 * to refresh identity or redirect to `/login`.
 */
export function bindPanelQuerySession(
  options: BindPanelQuerySessionOptions
): () => void {
  const {
    queryClient,
    session = defaultPanelSessionController,
    getCurrentUser,
    onSyncAuthStore,
    onIdentityRefreshed,
    onSignedOut,
  } = options

  session.startSync()

  const unsubscribe = session.onPanelSessionChanged((event) => {
    if (event.source === 'local') {
      void resetPanelQuerySession(queryClient)
      return
    }

    const epochAtStart = session.sessionEpoch()
    const cachedMe = queryClient.getQueryData<MeResponse>(PANEL_ME_QUERY_KEY)
    const prevUser = (cachedMe?.user || getCurrentUser?.() || '').trim()

    // Cancel in-flight fetches and evict all cached entries synchronously before
    // syncing React/store state so no mounted component can read stale cache.
    const resetting = resetPanelQuerySession(queryClient)
    onSyncAuthStore?.({
      token: sessionToken(),
      user: storedUser(),
      me: null,
      epoch: epochAtStart,
    })

    void (async () => {
      await resetting
      if (session.sessionEpoch() !== epochAtStart) return

      if (!hasSession()) {
        onSyncAuthStore?.({
          token: '',
          user: '',
          me: null,
          epoch: epochAtStart,
        })
        onSignedOut?.(event)
        return
      }

      try {
        const nextMe = await fetchPanelMe(queryClient)
        if (session.sessionEpoch() !== epochAtStart) return
        const nextUser = (nextMe.user || storedUser()).trim()
        onSyncAuthStore?.({
          token: sessionToken(),
          user: nextUser,
          me: nextMe,
          epoch: epochAtStart,
        })
        onIdentityRefreshed?.({
          event,
          prevUser,
          nextMe,
          userChanged: Boolean(prevUser && nextUser && prevUser !== nextUser),
        })
      } catch (error) {
        if (session.sessionEpoch() !== epochAtStart) return
        if (error instanceof ApiError && error.status === 401) {
          onSyncAuthStore?.({
            token: '',
            user: '',
            me: null,
            epoch: epochAtStart,
          })
          onSignedOut?.(event)
        }
      }
    })()
  })

  return () => {
    unsubscribe()
    session.stopSync()
  }
}
