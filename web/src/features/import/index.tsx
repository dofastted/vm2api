import { lazy, Suspense, useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link, useNavigate, useSearch } from '@tanstack/react-router'
import { VIEW_TITLES, hasPanelView } from '@/config/nav'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { PageHeader } from '@/components/page-header'
import { SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  ImportSpecContext,
  resolveImportSpec,
} from '@/features/specs/import-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { VmPackageImportCard } from './vm-package-card'

const OnboardFlow = lazy(() =>
  import('./onboard-flow').then((m) => ({ default: m.OnboardFlow }))
)
const AccountImportFlow = lazy(() =>
  import('./account-import-flow').then((m) => ({
    default: m.AccountImportFlow,
  }))
)
const GeminiEnvironments = lazy(() =>
  import('./gemini-environments').then((m) => ({
    default: m.GeminiEnvironments,
  }))
)
const CodexBatch = lazy(() =>
  import('./codex-batch').then((m) => ({ default: m.CodexBatch }))
)
const SiwcBatch = lazy(() =>
  import('./siwc-batch').then((m) => ({ default: m.SiwcBatch }))
)

const ADMIN_TABS = ['account', 'gemini', 'codex', 'siwc']

function OnboardWithSpec({
  spec,
  canViewSpecs,
}: {
  spec: string
  canViewSpecs: boolean
}) {
  const options = useQuery({
    ...vmCreateOptionsQueryOptions(),
    refetchOnMount: 'always',
  })
  const choice = options.data ? resolveImportSpec(spec, options.data) : null
  return (
    <QueryGate
      loading={!options.isFetchedAfterMount && !options.isError}
      error={options.error}
      onRetry={() => void options.refetch()}
    >
      {typeof choice === 'string' ? (
        <div role='alert' className='space-y-2 rounded-lg border p-4 text-sm'>
          <p>{choice}</p>
          <div className='flex flex-wrap gap-4'>
            {canViewSpecs ? (
              <Link className='underline' to='/specs'>
                重新选择规格
              </Link>
            ) : null}
            <Link
              className='underline'
              to='/import'
              search={{ tab: 'onboard' }}
            >
              使用默认设置
            </Link>
          </div>
        </div>
      ) : (
        <ImportSpecContext value={choice}>
          <OnboardFlow />
        </ImportSpecContext>
      )}
    </QueryGate>
  )
}

export function ImportPage() {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const meResolved = me.data !== undefined || me.isError
  const requested = useSearch({
    from: '/_authenticated/import',
    select: (search) => search.tab,
  })
  const spec = useSearch({
    from: '/_authenticated/import',
    select: (search) => search.spec,
  })
  const navigate = useNavigate()
  const [selected, setSelected] = useState<{
    requested?: string
    tab: string
  }>()
  const defaultTab = isAdmin ? 'account' : 'onboard'
  const tab =
    selected && selected.requested === requested
      ? selected.tab
      : requested || defaultTab
  const activeTab =
    ADMIN_TABS.includes(tab) && meResolved && !isAdmin ? 'onboard' : tab
  const onboardActive = activeTab === 'onboard'
  const [onboardVisited, setOnboardVisited] = useState(onboardActive)
  useEffect(() => {
    if (onboardActive && !onboardVisited) {
      setOnboardVisited(true)
    }
  }, [onboardActive, onboardVisited])
  const onboardMounted = onboardVisited || onboardActive
  const siwcActive = activeTab === 'siwc'
  const [siwcVisited, setSiwcVisited] = useState(siwcActive)
  useEffect(() => {
    if (siwcActive && !siwcVisited) {
      setSiwcVisited(true)
    }
  }, [siwcActive, siwcVisited])
  const siwcMounted = siwcVisited || siwcActive
  const accountActive = activeTab === 'account'
  const [accountVisited, setAccountVisited] = useState(accountActive)
  useEffect(() => {
    if (accountActive && !accountVisited) {
      setAccountVisited(true)
    }
  }, [accountActive, accountVisited])
  const accountMounted = accountVisited || accountActive
  const dash = useQuery({
    ...dashboardQueryOptions(),
    enabled: onboardMounted,
  })
  return (
    <PageHeader
      title={VIEW_TITLES.import}
      description='支持账号级 OAuth 自动回填或全项手动配置导入，以及按步骤上线一台槽位。'
    >
      <Tabs
        value={activeTab}
        onValueChange={(nextTab) => {
          if (nextTab === 'onboard') setOnboardVisited(true)
          if (nextTab === 'siwc') setSiwcVisited(true)
          if (nextTab === 'account') setAccountVisited(true)
          if (
            nextTab !== 'codex' &&
            nextTab !== 'siwc' &&
            requested !== 'codex' &&
            requested !== 'siwc'
          ) {
            setSelected({ requested, tab: nextTab })
            return
          }
          setSelected(undefined)
          void navigate({
            to: '/import',
            search: { tab: nextTab as NonNullable<typeof requested> },
            replace: true,
            resetScroll: false,
          })
        }}
        className='max-w-6xl gap-6'
      >
        <TabsList className='h-auto flex-wrap justify-start'>
          {isAdmin ? <TabsTrigger value='account'>账号导入</TabsTrigger> : null}
          <TabsTrigger value='onboard'>按步骤建槽</TabsTrigger>
          <TabsTrigger value='package'>导入 JSON 包</TabsTrigger>
          {isAdmin ? <TabsTrigger value='codex'>Codex 批量</TabsTrigger> : null}
          {isAdmin ? (
            <TabsTrigger value='siwc'>ChatGPT 批量 (SIWC)</TabsTrigger>
          ) : null}
          {isAdmin ? <TabsTrigger value='gemini'>Gemini</TabsTrigger> : null}
        </TabsList>
        <TabsContent
          value='onboard'
          forceMount={onboardMounted || undefined}
          className='data-[state=inactive]:hidden'
        >
          {onboardMounted ? (
            <QueryGate
              loading={dash.isLoading}
              error={dash.error}
              onRetry={() => void dash.refetch()}
              skeleton={
                <SectionSkeleton
                  titleWidth='w-28'
                  showDescription={false}
                  rows={8}
                />
              }
            >
              <Suspense
                fallback={
                  <SectionSkeleton
                    titleWidth='w-28'
                    showDescription={false}
                    rows={8}
                  />
                }
              >
                {spec ? (
                  <OnboardWithSpec
                    key={spec}
                    spec={spec}
                    canViewSpecs={hasPanelView(me.data?.views, 'specs')}
                  />
                ) : (
                  <OnboardFlow />
                )}
              </Suspense>
            </QueryGate>
          ) : null}
        </TabsContent>
        {isAdmin ? (
          <TabsContent
            value='account'
            forceMount={accountMounted || undefined}
            className='data-[state=inactive]:hidden'
          >
            {accountMounted ? (
              <Suspense
                fallback={
                  <SectionSkeleton
                    titleWidth='w-28'
                    showDescription={false}
                    rows={8}
                  />
                }
              >
                <AccountImportFlow />
              </Suspense>
            ) : null}
          </TabsContent>
        ) : null}
        <TabsContent value='package' className='max-w-2xl'>
          {activeTab === 'package' ? <VmPackageImportCard /> : null}
        </TabsContent>
        {isAdmin ? (
          <TabsContent value='codex'>
            {activeTab === 'codex' ? (
              <Suspense
                fallback={
                  <SectionSkeleton
                    titleWidth='w-28'
                    showDescription={false}
                    rows={8}
                  />
                }
              >
                <CodexBatch />
              </Suspense>
            ) : null}
          </TabsContent>
        ) : null}
        {isAdmin ? (
          <TabsContent
            value='siwc'
            forceMount={siwcMounted || undefined}
            className='data-[state=inactive]:hidden'
          >
            {siwcMounted ? (
              <Suspense
                fallback={
                  <SectionSkeleton
                    titleWidth='w-28'
                    showDescription={false}
                    rows={8}
                  />
                }
              >
                <SiwcBatch />
              </Suspense>
            ) : null}
          </TabsContent>
        ) : null}
        {isAdmin ? (
          <TabsContent value='gemini'>
            {activeTab === 'gemini' ? (
              <Suspense
                fallback={
                  <SectionSkeleton
                    titleWidth='w-28'
                    showDescription={false}
                    rows={8}
                  />
                }
              >
                <GeminiEnvironments />
              </Suspense>
            ) : null}
          </TabsContent>
        ) : null}
      </Tabs>
    </PageHeader>
  )
}
