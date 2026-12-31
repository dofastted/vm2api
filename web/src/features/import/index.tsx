import { lazy, Suspense, useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useSearch } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { PageHeader } from '@/components/page-header'
import { SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { VmPackageImportCard } from './vm-package-card'

// 两个页签各自很大，只下载当前打开的那个。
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

export function ImportPage() {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const meResolved = me.data !== undefined || me.isError
  const requested = useSearch({
    from: '/_authenticated/import',
    select: (search) => search.tab,
  })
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
  // 打开过就不卸载：切走再回来，已生成的授权链接还在。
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
          setSelected({ requested, tab: nextTab })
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
        {/* 粘性 forceMount：直达 /import?tab=gemini 时不挂载也不拉取 dashboard；
            进入过「上线一台」后切走再切回保持原生授权终端与流程状态不断联（PR #3416）。 */}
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
                <OnboardFlow />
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
