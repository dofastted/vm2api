import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useBlocker } from '@tanstack/react-router'
import type { ApiEndpoint } from '@/types/panel-api-endpoints'
import type { VmProxySnap } from '@/types/panel-vm'
import { Plus } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { useIsMobile } from '@/hooks/use-mobile'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Main } from '@/components/layout/main'
import { QueryGate } from '@/components/query-gate'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { onboardingQueryOptions } from '@/features/welcome/queries'
import { ChannelDetail } from './channel-detail'
import {
  callersOf,
  channelHealth,
  channelName,
  cooldownUntil,
  countText,
  type Health,
  inflightOf,
  keysOf,
  keyUsable,
  maxOf,
  protocolOf,
  type StatusContext,
} from './channel-model'
import { DiscardDialog } from './dialogs'
import { ChannelGuide, type GuideStart } from './guide'
import { ChannelProxyProvider, ProtocolIcon, Spinner, StatusTag } from './parts'
import { apiEndpointsQueryOptions } from './queries'
import { readDraft, readProgress, writeProgress } from './stored'
import { useKeyTests } from './use-key-tests'

const LIVE_MS = 15_000
const RANK: Record<Health['group'], number> = { fix: 0, watch: 1, ok: 2 }

type View =
  | { name: 'guide'; run: number; start: GuideStart }
  | {
      name: 'home'
      selected?: string
      fixing?: { epId: string; callerId: string; replaceKeyId?: string }
    }

function PageSkeleton() {
  return (
    <div aria-busy='true'>
      <header className='flex items-center gap-2 border-b px-4 py-2.5'>
        <h1 className='text-lg font-semibold'>API 渠道</h1>
        <span className='text-muted-foreground'>正在读取…</span>
      </header>
      <div className='grid md:grid-cols-[18rem_minmax(0,1fr)]'>
        <div className='grid content-start gap-1 border-e p-2'>
          {[1, 2, 3, 4].map((i) => (
            <Skeleton key={i} className='h-13' />
          ))}
        </div>
        <div className='hidden content-start gap-4 p-5 md:grid'>
          <Skeleton className='h-8 w-56' />
          <Skeleton className='h-9' />
          <Skeleton className='h-44' />
        </div>
      </div>
    </div>
  )
}

export function ApiChannelsPage() {
  const stored = useQuery({
    ...apiEndpointsQueryOptions(),
    refetchInterval: LIVE_MS,
  })
  const proxies = useQuery(proxiesQueryOptions())
  useEffect(() => {
    document.title = 'API 渠道 · vm2api'
  }, [])
  return (
    <Main
      fluid
      className='flex min-h-[calc(100svh-var(--app-header-height))] flex-col p-0 pb-[var(--bottom-inset)] text-[13px] max-md:text-sm sm:p-0 sm:pb-[var(--bottom-inset)]'
    >
      {stored.data ? (
        <ChannelProxyProvider
          proxies={proxies.data?.proxies}
          status={proxies.status}
        >
          <Channels
            endpoints={stored.data.items ?? []}
            proxies={proxies.data?.proxies}
            proxiesError={proxies.error}
          />
        </ChannelProxyProvider>
      ) : stored.error ? (
        <div className='p-4'>
          <h1 className='mb-4 text-lg font-semibold'>API 渠道</h1>
          <QueryGate
            loading={false}
            error={stored.error}
            onRetry={() => void stored.refetch()}
          >
            {null}
          </QueryGate>
        </div>
      ) : (
        <PageSkeleton />
      )}
    </Main>
  )
}

function Channels({
  endpoints,
  proxies,
  proxiesError,
}: {
  endpoints: ApiEndpoint[]
  proxies: VmProxySnap[] | undefined
  proxiesError: unknown
}) {
  const mobile = useIsMobile()
  const pools = useQuery(schedulerPoolsQueryOptions(LIVE_MS))
  const apiKeys = useQuery(apiKeysQueryOptions())
  const onboarding = useQuery(onboardingQueryOptions())
  const gateway =
    (onboarding.data?.base_url || '').replace(/\/$/, '') || location.origin
  const tests = useKeyTests(proxies)
  const secrets = useRef(new Map<string, string>())

  const [view, setView] = useState<View>(() => {
    const p = readProgress()
    if (!p) return { name: 'home' }
    const known = endpoints.some((e) => e.id === p.epId)
    return {
      name: 'guide',
      run: 0,
      start: known ? { ...p, resumed: true } : {},
    }
  })
  const guide: Extract<View, { name: 'guide' }> | null =
    view.name === 'guide'
      ? view
      : endpoints.length
        ? null
        : { name: 'guide', run: 0, start: {} }
  useEffect(() => {
    if (view.name === 'home' && !endpoints.length)
      setView({ name: 'guide', run: 0, start: {} })
  }, [view.name, endpoints.length])

  const cooling = endpoints.some((e) =>
    keysOf(e).some((k) => cooldownUntil(k, Date.now()))
  )
  const now = useNow(cooling ? 1000 : 30_000)
  const ctx: StatusContext = {
    proxies,
    results: tests.results,
    testing: tests.testing,
    now,
  }

  const [dirty, setDirty] = useState(false)
  const [leaving, setLeaving] = useState<(() => void) | null>(null)
  const leave = (then: () => void) => {
    if (dirty) setLeaving(() => then)
    else then()
  }
  const blocker = useBlocker({
    enableBeforeUnload: dirty,
    withResolver: true,
    shouldBlockFn: ({ current, next }) =>
      dirty && current.pathname !== next.pathname,
  })

  const openGuide = (start: GuideStart) =>
    setView((v) => ({
      name: 'guide',
      run: v.name === 'guide' ? v.run + 1 : 1,
      start,
    }))
  const goHome = useCallback((selected?: string) => {
    writeProgress(null)
    setView({ name: 'home', selected })
  }, [])

  const callers = useMemo(
    () =>
      apiKeys.data && pools.data
        ? new Map(
            endpoints.map((e) => [
              e.id,
              callersOf(e.id, apiKeys.data.keys ?? [], pools.data),
            ])
          )
        : null,
    [apiKeys.data, pools.data, endpoints]
  )

  const healthOf = (e: ApiEndpoint) =>
    channelHealth(e, ctx, {
      inflight: inflightOf(pools.data, e.id),
      hasCallers: callers ? (callers.get(e.id)?.length ?? 0) > 0 : undefined,
    })
  const list = endpoints
    .map((ep) => ({ ep, health: healthOf(ep) }))
    .sort((a, b) => RANK[a.health.group] - RANK[b.health.group])
  const home = view.name === 'home' ? view : { name: 'home' as const }
  const picked = endpoints.find((e) => e.id === home.selected)
  const first =
    mobile || pools.isPending || apiKeys.isPending ? '' : list[0]?.ep.id
  useEffect(() => {
    if (view.name === 'home' && !picked && first)
      setView({ name: 'home', selected: first })
  }, [view.name, picked, first])
  const current = picked ?? endpoints.find((e) => e.id === first)
  if (guide)
    return (
      <ChannelGuide
        key={guide.run}
        start={guide.start}
        endpoints={endpoints}
        pools={pools.data}
        apiKeys={apiKeys.data?.keys}
        proxies={proxies}
        gateway={gateway}
        tests={tests}
        secrets={secrets.current}
        onHome={() => goHome()}
        onRestart={() => openGuide({})}
        onFix={(epId, callerId, replaceKeyId) =>
          setView({
            name: 'home',
            selected: epId,
            fixing: { epId, callerId, replaceKeyId },
          })
        }
      />
    )

  const fix = list.filter((x) => x.health.group === 'fix').length
  const fixing =
    home.fixing && home.fixing.epId === current?.id ? home.fixing : undefined

  return (
    <>
      <header
        className={cn(
          'flex flex-wrap items-center gap-2 border-b px-4 py-2.5',
          mobile && current && 'hidden'
        )}
      >
        <h1 className='me-1 text-lg font-semibold'>API 渠道</h1>
        <span className='text-muted-foreground max-md:order-3 max-md:w-full'>
          {endpoints.length} 个{fix ? `，${fix} 个要处理` : ''}
        </span>
        <span className='ms-auto flex gap-2'>
          <Button
            type='button'
            variant='outline'
            className='max-md:h-11'
            disabled={!!tests.batch}
            onClick={async () => {
              const jobs = endpoints
                .filter((ep) => ep.models?.length)
                .flatMap((ep) =>
                  keysOf(ep)
                    .filter((k) => !k.disabled)
                    .map((key) => ({ ep, key }))
                )
              if (!jobs.length) return toast.info('没有启用的上游密钥可以测')
              const done = await tests.testMany(jobs)
              const bad = done.filter((r) => !r.ok).length
              if (bad) toast.error(`测完 ${jobs.length} 把，${bad} 把没通过`)
              else toast.success(`${jobs.length} 把都通过了`)
            }}
          >
            {tests.batch ? (
              <>
                <Spinner />
                正在测试
              </>
            ) : (
              '测试所有渠道'
            )}
          </Button>
          <Button
            type='button'
            className='max-md:h-11'
            onClick={() => leave(() => openGuide({}))}
          >
            <Plus aria-hidden />
            {readDraft() ? '接着填没填完的' : '添加渠道'}
          </Button>
        </span>
      </header>
      {proxiesError && !proxies ? (
        <p
          role='alert'
          className='border-b bg-[var(--status-warn-bg)] px-4 py-2 text-[var(--status-warn)]'
        >
          代理列表没读到，密钥走哪个代理暂时显示不全。
        </p>
      ) : null}
      <div className='grid grow grid-cols-[minmax(0,1fr)] min-[1600px]:grid-cols-[21.25rem_minmax(0,1fr)]! md:grid-cols-[16.5rem_minmax(0,1fr)] xl:grid-cols-[18rem_minmax(0,1fr)]'>
        <nav
          aria-label='渠道列表'
          className={cn(
            'px-3 pt-2 pb-24 md:border-e md:bg-muted/60 md:p-2',
            mobile && current && 'hidden'
          )}
        >
          <ul className='grid gap-1.5 md:sticky md:top-[calc(var(--app-header-height)+0.5rem)] md:max-h-[calc(100svh-var(--app-header-height)-1rem)] md:gap-0.5 md:overflow-y-auto'>
            {list.map(({ ep, health }) => {
              const keys = keysOf(ep)
              const inflight = inflightOf(pools.data, ep.id)
              const partly =
                keys.length > 1 && !keys.every((k) => keyUsable(k, ctx))
              return (
                <li key={ep.id}>
                  <button
                    type='button'
                    data-channel={ep.id}
                    aria-current={ep.id === current?.id ? 'true' : undefined}
                    className='grid w-full grid-cols-[1rem_minmax(0,1fr)_auto] items-center gap-x-2.5 gap-y-0.5 rounded-md border border-transparent px-2.5 py-2 text-start outline-none hover:bg-background focus-visible:ring-2 focus-visible:ring-ring aria-[current]:border-select-border aria-[current]:bg-select-surface max-md:min-h-16 max-md:border-border max-md:bg-card'
                    onClick={() => {
                      if (ep.id !== current?.id)
                        leave(() => setView({ name: 'home', selected: ep.id }))
                    }}
                  >
                    <ProtocolIcon protocol={protocolOf(ep)} />
                    <b className='truncate font-medium'>{channelName(ep)}</b>
                    <StatusTag status={health} />
                    <small
                      className={cn(
                        'col-start-2 truncate text-xs text-muted-foreground max-md:text-[13px]',
                        partly && 'text-[var(--status-caution)]'
                      )}
                    >
                      {keys.length > 1
                        ? countText(ep, ctx)
                        : keys.length
                          ? '1 把密钥'
                          : '没有密钥'}
                    </small>
                    <span
                      className={cn(
                        'text-end text-xs text-muted-foreground tabular-nums max-md:text-[13px]',
                        inflight != null &&
                          inflight >= maxOf(ep) &&
                          'font-semibold text-[var(--status-caution)]'
                      )}
                    >
                      {inflight == null
                        ? `并发上限 ${maxOf(ep)}`
                        : `并发 ${inflight}/${maxOf(ep)}`}
                    </span>
                  </button>
                </li>
              )
            })}
          </ul>
        </nav>
        {current ? (
          <ChannelDetail
            key={current.id}
            ep={current}
            proxies={proxies}
            callers={callers?.get(current.id)}
            inflight={inflightOf(pools.data, current.id)}
            gateway={gateway}
            tests={tests}
            ctx={ctx}
            openReplace={fixing?.replaceKeyId}
            returnToGuide={!!fixing}
            onResume={() =>
              leave(() =>
                openGuide({
                  epId: current.id,
                  keyId: fixing?.callerId ?? callers?.get(current.id)?.[0]?.id,
                  resumed: true,
                })
              )
            }
            onDirty={setDirty}
            onBack={() =>
              leave(() => {
                setView({ name: 'home' })
                requestAnimationFrame(() =>
                  document
                    .querySelector<HTMLElement>(
                      `[data-channel="${CSS.escape(current.id)}"]`
                    )
                    ?.focus()
                )
              })
            }
            onDeleted={() => goHome()}
          />
        ) : null}
      </div>
      {leaving || blocker.status === 'blocked' ? (
        <DiscardDialog
          onClose={() => {
            setLeaving(null)
            blocker.reset?.()
          }}
          onDiscard={() => {
            setLeaving(null)
            if (blocker.status === 'blocked') blocker.proceed()
            leaving?.()
          }}
        />
      ) : null}
    </>
  )
}
