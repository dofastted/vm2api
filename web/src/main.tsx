import { StrictMode } from 'react'
import ReactDOM from 'react-dom/client'
import {
  QueryCache,
  QueryClient,
  QueryClientProvider,
} from '@tanstack/react-query'
import {
  RouterProvider,
  createHashHistory,
  createRouter,
} from '@tanstack/react-router'
import { toast } from 'sonner'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError } from '@/lib/api'
import { handleServerError } from '@/lib/handle-server-error'
import { shouldNotifyQueryError } from '@/lib/query-error-policy'
import {
  bindPanelQuerySession,
  resetPanelQuerySession,
} from '@/lib/query-session'
import { onPanelSessionExpired } from '@/lib/session'
import { DirectionProvider } from './context/direction-provider'
import { FontProvider } from './context/font-provider'
import { ThemeProvider } from './context/theme-provider'
import { routeTree } from './routeTree.gen'
import './styles/index.css'

const PUBLIC_PANEL_PATHS = new Set([
  '/login',
  '/welcome',
  '/crag-purchase',
  '/crag-preview',
])

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      retry: (failureCount, error) => {
        if (
          error instanceof ApiError &&
          (error.status === 401 || error.status === 403)
        ) {
          return false
        }
        return failureCount < 1
      },
      refetchOnWindowFocus: false,
      // panel data is dashboard-grade, not live — remounting a page within
      // this window should read cache instead of re-hitting the gateway
      staleTime: 30_000,
    },
  },
  queryCache: new QueryCache({
    onError: (error, query) => {
      if (!shouldNotifyQueryError(error, query)) return
      handleServerError(error)
    },
  }),
})

const router = createRouter({
  routeTree,
  history: createHashHistory(),
  context: { queryClient },
  defaultPreload: 'intent',
  defaultPreloadStaleTime: 30_000,
})

function isOnPublicRoute(): boolean {
  return PUBLIC_PANEL_PATHS.has(router.state.location.pathname)
}

function redirectToLogin() {
  if (isOnPublicRoute()) return
  void router.navigate({ to: '/login', replace: true }).catch(() => {
    if (!window.location.hash.startsWith('#/login')) {
      window.location.hash = '/login'
    }
  })
}

bindPanelQuerySession({
  queryClient,
  getCurrentUser: () => {
    const state = useAuthStore.getState()
    return state.me?.user || state.user || ''
  },
  onSyncAuthStore: ({ token, user, me }) => {
    useAuthStore.setState((state) => ({
      token,
      user,
      me,
      sessionVersion:
        me === null ? state.sessionVersion + 1 : state.sessionVersion,
    }))
  },
  onIdentityRefreshed: () => {
    if (!isOnPublicRoute()) {
      void router.invalidate()
    }
  },
  onSignedOut: () => {
    redirectToLogin()
  },
})

onPanelSessionExpired(() => {
  useAuthStore.setState((state) => ({
    token: '',
    user: '',
    me: null,
    sessionVersion: state.sessionVersion + 1,
  }))
  void resetPanelQuerySession(queryClient)
  toast.error('登录已过期')
  if (!window.location.hash.startsWith('#/login')) {
    window.location.hash = '/login'
  }
})

declare module '@tanstack/react-router' {
  interface Register {
    router: typeof router
  }
}

const rootElement = document.getElementById('root')!
if (!rootElement.innerHTML) {
  const root = ReactDOM.createRoot(rootElement)
  root.render(
    <StrictMode>
      <QueryClientProvider client={queryClient}>
        <ThemeProvider defaultTheme='dark'>
          <FontProvider>
            <DirectionProvider>
              <RouterProvider router={router} />
            </DirectionProvider>
          </FontProvider>
        </ThemeProvider>
      </QueryClientProvider>
    </StrictMode>
  )
}
