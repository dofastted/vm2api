import { lazy, Suspense, useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link, useSearch } from '@tanstack/react-router'
import { VIEW_TITLES, hasPanelView } from '@/config/nav'
import {
  ArrowLeft,
  ArrowRight,
  ChevronDown,
  FileJson,
  ListOrdered,
  SlidersHorizontal,
  Wrench,
} from 'lucide-react'
import { Button } from '@/components/ui/button'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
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

const platforms = [
  ['claude', 'Claude', '浏览器授权，确认后新建槽位', 'claude-sonnet-4'],
  ['codex', 'Codex', '批量授权、账号文件或 ChatGPT 登录', 'gpt-5'],
  ['gemini', 'Gemini', '登录 Google 或导入账号文件', 'gemini-2.5-pro'],
] as const

function ImportChoices() {
  return (
    <div className='space-y-5'>
      <nav aria-label='选择账号平台' className='grid gap-3 lg:grid-cols-3'>
        {platforms.map(([tab, title, detail, model]) => (
          <Link
            key={tab}
            to='/import'
            search={{ tab }}
            className='group flex min-w-0 items-center gap-3 rounded-xl border bg-card p-4 transition-colors hover:border-primary/60 hover:bg-accent/40 focus-visible:ring-2 focus-visible:ring-ring lg:flex-wrap lg:p-5'
          >
            <span
              aria-hidden='true'
              className='grid size-11 shrink-0 place-items-center rounded-lg border bg-background'
            >
              <ModelVendorIcon modelId={model} className='size-6' />
            </span>
            <span className='min-w-0 flex-1 space-y-1 lg:order-last lg:basis-full'>
              <span className='block font-semibold'>{title}</span>
              <span className='block text-sm text-muted-foreground'>
                {detail}
              </span>
            </span>
            <ArrowRight
              aria-hidden
              className='ms-auto size-4 shrink-0 text-muted-foreground group-hover:text-foreground'
            />
          </Link>
        ))}
      </nav>
      <details className='group rounded-xl border bg-card'>
        <summary className='flex min-h-12 cursor-pointer list-none items-center justify-between gap-3 px-4 py-3 text-sm font-medium'>
          更多方式
          <ChevronDown
            aria-hidden
            className='size-4 transition-transform group-open:rotate-180'
          />
        </summary>
        <div className='grid gap-1 border-t p-2 sm:grid-cols-2 lg:grid-cols-4'>
          {(
            [
              ['package', '导入 JSON 包', FileJson],
              ['manual', '手动配置', Wrench],
              ['onboard', '按步骤建槽', ListOrdered],
              ['account', '高级参数', SlidersHorizontal],
            ] as const
          ).map(([tab, label, Icon]) => (
            <Button
              key={tab}
              asChild
              variant='ghost'
              className='min-h-11 justify-start'
            >
              <Link to='/import' search={{ tab }}>
                <Icon aria-hidden />
                {label}
              </Link>
            </Button>
          ))}
        </div>
      </details>
    </div>
  )
}

function ImportSkeleton() {
  return <SectionSkeleton titleWidth='w-28' showDescription={false} rows={8} />
}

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
  const activeTab = isAdmin
    ? requested
    : requested === 'package'
      ? 'package'
      : meResolved
        ? 'onboard'
        : undefined
  const onboardActive = activeTab === 'onboard'
  const siwcActive = activeTab === 'siwc'
  const accountActive = activeTab === 'account' || activeTab === 'manual'
  const [onboard, setOnboard] = useState<{ spec?: string }>()
  const [siwcVisited, setSiwcVisited] = useState(false)
  const [account, setAccount] = useState<'account' | 'manual'>()
  useEffect(() => {
    if (onboardActive) setOnboard({ spec })
    if (siwcActive) setSiwcVisited(true)
    if (activeTab === 'account' || activeTab === 'manual') setAccount(activeTab)
  }, [activeTab, onboardActive, siwcActive, spec])
  const onboardMounted = onboardActive || !!onboard
  const onboardSpec = onboardActive ? spec : onboard?.spec
  const accountMode = accountActive ? activeTab : account
  const dash = useQuery({ ...dashboardQueryOptions(), enabled: onboardMounted })
  return (
    <PageHeader
      title={VIEW_TITLES.import}
      description={isAdmin && !activeTab ? '选择要导入的账号平台。' : undefined}
    >
      <div className='max-w-6xl space-y-4'>
        {!meResolved ? (
          <ImportSkeleton />
        ) : !isAdmin ? (
          <nav aria-label='导入方式' className='flex flex-wrap gap-2'>
            {(
              [
                ['onboard', '按步骤建槽'],
                ['package', '导入 JSON 包'],
              ] as const
            ).map(([tab, label]) => (
              <Button
                key={tab}
                variant={activeTab === tab ? 'secondary' : 'ghost'}
                asChild
              >
                <Link
                  to='/import'
                  search={{ tab }}
                  aria-current={activeTab === tab ? 'page' : undefined}
                >
                  {label}
                </Link>
              </Button>
            ))}
          </nav>
        ) : !activeTab ? (
          <ImportChoices />
        ) : (
          <nav
            aria-label='导入方式'
            className='flex flex-wrap items-center gap-2'
          >
            <Button asChild variant='outline' className='max-sm:min-h-11'>
              <Link to='/import' search={{ tab: undefined }}>
                <ArrowLeft aria-hidden />
                切换平台
              </Link>
            </Button>
            {activeTab === 'codex' || activeTab === 'siwc' ? (
              <div className='flex flex-wrap items-center gap-1 rounded-lg bg-muted p-1'>
                {(
                  [
                    ['codex', 'Codex 授权 / 文件'],
                    ['siwc', 'ChatGPT 登录'],
                  ] as const
                ).map(([tab, label]) => (
                  <Button
                    key={tab}
                    size='sm'
                    variant={activeTab === tab ? 'outline' : 'ghost'}
                    className='max-sm:min-h-11'
                    asChild
                  >
                    <Link
                      to='/import'
                      search={{ tab }}
                      aria-current={activeTab === tab ? 'page' : undefined}
                    >
                      {label}
                    </Link>
                  </Button>
                ))}
              </div>
            ) : null}
          </nav>
        )}
        {onboardMounted ? (
          <div hidden={!onboardActive}>
            <QueryGate
              loading={dash.isLoading}
              error={dash.error}
              onRetry={() => void dash.refetch()}
              skeleton={<ImportSkeleton />}
            >
              <Suspense fallback={<ImportSkeleton />}>
                {onboardSpec ? (
                  <OnboardWithSpec
                    key={onboardSpec}
                    spec={onboardSpec}
                    canViewSpecs={hasPanelView(me.data?.views, 'specs')}
                  />
                ) : (
                  <OnboardFlow />
                )}
              </Suspense>
            </QueryGate>
          </div>
        ) : null}
        {activeTab === 'package' ? (
          <div className='max-w-2xl'>
            <VmPackageImportCard />
          </div>
        ) : null}
        {isAdmin ? (
          <Suspense fallback={<ImportSkeleton />}>
            {accountMode ? (
              <div hidden={!accountActive}>
                <AccountImportFlow
                  key={accountMode}
                  mode={accountMode}
                  active={accountActive}
                />
              </div>
            ) : null}
            {activeTab === 'claude' ? (
              <AccountImportFlow mode='claude' />
            ) : null}
            {activeTab === 'codex' ? <CodexBatch /> : null}
            {siwcActive || siwcVisited ? (
              <div hidden={!siwcActive}>
                <SiwcBatch />
              </div>
            ) : null}
            {activeTab === 'gemini' ? <GeminiEnvironments /> : null}
          </Suspense>
        ) : null}
      </div>
    </PageHeader>
  )
}
