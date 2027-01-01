import type { QueryClient } from '@tanstack/react-query'
import type { RegisteredRouter } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import { toast } from 'sonner'
import { usePreparingPage } from '@/stores/navigation-store'
import { isMobileViewport } from '@/lib/mobile-viewport'
import { hasSession, sessionEpoch } from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { MobileKeys, MobileVmPage } from '@/features/mobile/route-pages'
import type { ReleaseStatus } from '@/features/settings/queries'

const reloadKey = 'panel-last-asset-reload'

function entry(doc: Document) {
  const src = doc
    .querySelector('script[type="module"][src]')
    ?.getAttribute('src')
  return src && /^\/assets\/index-[\w-]+\.js$/.test(src) ? src : null
}

async function hasNewBuild() {
  const current = entry(document)
  if (!current || !navigator.onLine) return false
  try {
    const res = await fetch(location.pathname, {
      cache: 'no-store',
      mode: 'same-origin',
      redirect: 'error',
      signal: AbortSignal.timeout(5000),
    })
    if (!res.ok || !res.headers.get('content-type')?.includes('text/html'))
      return false
    const latest = entry(
      new DOMParser().parseFromString(await res.text(), 'text/html')
    )
    return !!latest && latest !== current
  } catch {
    return false
  }
}

export function claimReload(now: number) {
  try {
    const previous = sessionStorage.getItem(reloadKey)
    if (previous && now - Number(previous) < 60_000) return false
    sessionStorage.setItem(reloadKey, String(now))
    return true
  } catch {
    return false
  }
}

export function setupPanelNavigation(
  router: RegisteredRouter,
  client: QueryClient
) {
  let generation = 0
  let warmed = -1
  let reconnect: (() => void) | undefined
  let batchBusy = () => false
  const edits = new Set<Element>()
  document.addEventListener(
    'input',
    ({ target }) => {
      if (
        target instanceof HTMLElement &&
        target.matches('input,textarea,select,[contenteditable]')
      )
        edits.add(target)
    },
    true
  )

  function busy() {
    const version = client.getQueryData<ReleaseStatus>(['panel', 'version'])
    return (
      client.isMutating() > 0 ||
      batchBusy() ||
      version?.upgrade?.state === 'running'
    )
  }

  async function prepare(path: string, search?: Record<string, unknown>) {
    const route = router.getMatchedRoutes(path)[2]
    if (!route) return true
    const component = route.options.component
    const mobile = isMobileViewport()
    const page =
      mobile &&
      (path === '/vm'
        ? MobileVmPage
        : path === '/keys'
          ? MobileKeys
          : undefined)
    await Promise.all([
      search && route.options.loader && component?.preload
        ? router.preloadRoute({ to: path, search })
        : router.loadRouteChunk(route),
      page && page.preload?.(),
      mobile && path === '/logs' && import('@/features/mobile/logs-page'),
    ])
    return !component?.preload && !(page && page.preload)
  }

  router.subscribe('onResolved', ({ toLocation }) => {
    for (const field of edits) if (!field.isConnected) edits.delete(field)
    if (toLocation.pathname === '/import') {
      batchBusy = () => true
      void import('@/features/auth/pending-batches').then(
        ({ hasPendingBatches }) => {
          batchBusy = hasPendingBatches
        },
        () => {
          batchBusy = () => true
        }
      )
    }
    const me = client.getQueryData(meQueryOptions().queryKey)
    const epoch = sessionEpoch()
    if (!me || !hasSession() || warmed === epoch) return
    warmed = epoch
    const mobile = isMobileViewport()
    const paths = mobile
      ? ['/vm', '/keys', '/more', '/todo']
      : ['/vm', '/keys', '/statistics']
    const connection = (
      navigator as Navigator & {
        connection?: { saveData?: boolean; effectiveType?: string }
      }
    ).connection
    if (connection?.saveData || connection?.effectiveType?.includes('2g'))
      return
    const warm = async () => {
      for (const path of paths) {
        if (
          !navigator.onLine ||
          document.hidden ||
          epoch !== sessionEpoch() ||
          !hasSession()
        )
          return
        if (
          path === router.state.location.pathname ||
          !canOpenPath(me.views, path)
        )
          continue
        try {
          await prepare(path)
        } catch {
          return
        }
      }
    }
    if ('requestIdleCallback' in window)
      window.requestIdleCallback(() => void warm())
    else setTimeout(() => void warm(), 500)
  })

  router.history.block({
    enableBeforeUnload: false,
    blockerFn: async ({ currentLocation, nextLocation }) => {
      toast.dismiss(`panel-navigation-${generation}`)
      const id = ++generation
      const notice = `panel-navigation-${id}`
      if (reconnect) window.removeEventListener('online', reconnect)
      reconnect = undefined
      usePreparingPage.setState(false)
      const epoch = sessionEpoch()
      const path = nextLocation.pathname
      const me = client.getQueryData(meQueryOptions().queryKey)
      if (
        !me ||
        !hasSession() ||
        currentLocation.pathname === path ||
        !canOpenPath(me.views, path)
      )
        return false
      const obsolete = () =>
        id !== generation || epoch !== sessionEpoch() || !hasSession()
      const retry = () => {
        if (obsolete()) return
        router.history.push(nextLocation.href)
      }
      const progress = setTimeout(() => {
        if (!obsolete()) usePreparingPage.setState(true)
      }, 120)
      try {
        if (
          navigator.onLine &&
          (await prepare(path, router.parseLocation(nextLocation).search))
        )
          return obsolete()
      } catch (error) {
        if (!(error instanceof Error && error.name === 'ChunkLoadError'))
          return false
      } finally {
        clearTimeout(progress)
        if (generation === id) usePreparingPage.setState(false)
      }
      if (obsolete()) return true
      if (!navigator.onLine) {
        reconnect = () => {
          if (obsolete()) return
          if (busy() || [...edits].some((el) => el.isConnected)) {
            toast.info('网络已恢复，请确认当前工作已保存后再切换。', {
              id: notice,
              action: { label: '重试', onClick: retry },
            })
            return
          }
          retry()
        }
        window.addEventListener('online', reconnect, { once: true })
        toast.info('网络已断开，恢复连接后将重新打开页面。', { id: notice })
        return true
      }
      const changed = await hasNewBuild()
      if (obsolete()) return true
      const again = { id: notice, action: { label: '重试', onClick: retry } }
      const update = () => {
        if (obsolete()) return
        if (busy()) {
          toast.info('面板已更新，请等当前操作完成后再切换。', again)
          return
        }
        if (!claimReload(Date.now())) {
          toast.error('新版本暂时无法打开，请稍后重试。', again)
          return
        }
        window.location.hash = nextLocation.href
        window.location.reload()
      }
      if (!changed) {
        toast.error('页面资源加载失败，请检查网络后重试。', again)
      } else if (!busy() && [...edits].some((el) => el.isConnected)) {
        toast.info('面板已更新。请先保存输入，继续后未保存的内容将丢失。', {
          id: notice,
          duration: Infinity,
          action: { label: '已保存，继续', onClick: update },
        })
      } else {
        update()
      }
      return true
    },
  })
}
