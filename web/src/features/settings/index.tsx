import { Suspense, lazy, useEffect, useMemo, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { useBlocker, useParams } from '@tanstack/react-router'
import { CircleCheck, ShieldOff, TriangleAlert } from 'lucide-react'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { CapacityApply } from './capacity-apply'
import { GroupCard, GroupRows, MoreGroup } from './fields'
import { ForeignSessionPanel } from './foreign-session-panel'
import {
  backupConfigQueryOptions,
  geminiConfigQueryOptions,
  geminiDaemonStatusQueryOptions,
  googleAiPlanStatusQueryOptions,
  routingQueryOptions,
} from './queries'
import {
  CAPACITY_ROOT,
  SCOPES,
  extraPaths,
  findRow,
  isRecord,
  leafRows,
  type ScopeId,
  type SettingPage,
  type SettingScope,
  type VendorId,
} from './registry'
import { SettingsBar } from './settings-bar'
import { SettingsContext, type SettingsStore } from './settings-context'
import {
  buildRequests,
  crossFieldProblem,
  currentValue,
  getIn,
  pruneDraft,
  requestKind,
  withChange,
  withPreset,
  withoutSaved,
  type Draft,
  type Invalid,
  type Obj,
  type OwnSource,
  type ServerDocs,
} from './settings-model'
import {
  PageNav,
  ScopeMark,
  VendorRow,
  findSettingsPage,
  settingsTab,
} from './settings-shell'
import { SettingsSkeleton } from './settings-skeleton'
import './settings.css'
import { SlotLoading } from './slots'
import { useSettingsSave } from './use-settings-save'

const ProbePanel = lazy(() =>
  import('./pick-slots').then((m) => ({ default: m.ProbePanel }))
)
const HostProcesses = lazy(() =>
  import('./host-panel').then((m) => ({ default: m.HostProcesses }))
)
const HostMaintenance = lazy(() =>
  import('./host-panel').then((m) => ({ default: m.HostMaintenance }))
)

const asDoc = (value: unknown): Obj | undefined =>
  isRecord(value) ? value : undefined

/** 有自己接口的设置，只在用到的页面读取。 */
function useServerDocs(page: SettingPage) {
  const sources = new Set(leafRows(page).map((row) => requestKind(row.path)))
  const uses = (source: OwnSource) => ({ enabled: sources.has(source) })
  const routing = useQuery(routingQueryOptions())
  const own = {
    gemini: useQuery({ ...geminiConfigQueryOptions(), ...uses('gemini') }),
    forward: useQuery({
      ...googleAiPlanStatusQueryOptions(),
      ...uses('forward'),
    }),
    proxies: useQuery({ ...proxiesQueryOptions(), ...uses('proxies') }),
    backup: useQuery({ ...backupConfigQueryOptions(), ...uses('backup') }),
  }
  const forward: unknown = own.forward.data
  const unsupported = isRecord(forward) && forward.supported === false
  const docs = useMemo<ServerDocs>(
    () => ({
      routing: routing.data,
      gemini: asDoc(own.gemini.data),
      forward: unsupported ? undefined : asDoc(getIn(forward, ['config'])),
      proxies: asDoc(getIn(own.proxies.data, ['config'])),
      backup: asDoc(getIn(own.backup.data, ['config'])),
    }),
    [
      routing.data,
      own.gemini.data,
      forward,
      unsupported,
      own.proxies.data,
      own.backup.data,
    ]
  )
  const needed = [
    routing,
    ...(Object.keys(own) as OwnSource[])
      .filter((source) => sources.has(source))
      .map((source) => own[source]),
  ]
  const failed = needed.find((query) => query.error)
  return {
    docs,
    loading: needed.some((query) => query.isPending),
    error:
      sources.has('forward') && unsupported
        ? new Error('当前网关不支持官方转发')
        : needed.find((query) => query.error && query.data === undefined)
            ?.error,
    staleError: failed?.error,
    retry: () => needed.forEach((query) => void query.refetch()),
  }
}

/** 改动或填错的内容在哪一页，提示里要能直接过去。套餐容量的格子由接口决定，在第一页。 */
function pageOf(scope: SettingScope, path: string): SettingPage {
  return (
    scope.pages.find((page) =>
      leafRows(page).some(
        (row) =>
          row.path === path ||
          (row.t === 'slot' &&
            row.slot === 'notify-channels' &&
            extraPaths(scope.id).has(path))
      )
    ) ?? scope.pages[0]
  )
}

function RedactionStatus({
  vendor,
  docs,
}: {
  vendor: VendorId
  docs: ServerDocs
}) {
  const live = getIn(docs.routing, ['redaction_runtime', vendor])
  if (!isRecord(live)) return null
  if (live.enabled !== true) {
    return (
      <span className='set-status'>
        <ShieldOff aria-hidden />
        内容脱敏未开启
      </span>
    )
  }
  return live.active === true ? (
    <span className='set-status' data-tone='ok'>
      <CircleCheck aria-hidden />
      正在保护 {SCOPES.find((scope) => scope.id === vendor)?.label} 请求
    </span>
  ) : (
    <span className='set-status' data-tone='warn'>
      <TriangleAlert aria-hidden />
      已开启，还没准备好
    </span>
  )
}

function HostStatus() {
  const { data } = useQuery(geminiDaemonStatusQueryOptions())
  if (!data) return null
  const ready = data.shards.filter((shard) => shard.ready).length
  return data.available && ready ? (
    <span className='set-status' data-tone='ok'>
      <CircleCheck aria-hidden />
      {ready} 个进程运行中
    </span>
  ) : (
    <span className='set-status' data-tone='warn'>
      <TriangleAlert aria-hidden />
      {data.available ? '没有运行中的进程' : '宿主没有连接'}
    </span>
  )
}

function PageBody({ page }: { page: SettingPage }) {
  return (
    <>
      <div className='set-sheet'>
        {page.basic.map((group) => (
          <GroupCard key={group.title} title={group.title} note={group.note}>
            <GroupRows group={group} />
          </GroupCard>
        ))}
        {page.panel === 'foreign-session' ? (
          <ForeignSessionPanel />
        ) : page.panel ? (
          <Suspense fallback={<SlotLoading />}>
            {page.panel === 'probe' ? <ProbePanel /> : <HostProcesses />}
          </Suspense>
        ) : null}
      </div>
      {page.more.length ? (
        <section className='set-more'>
          <h3>详细设置</h3>
          {page.more.map((group) => (
            <MoreGroup key={group.title} group={group} />
          ))}
        </section>
      ) : null}
      {page.panel === 'host' ? (
        <div className='set-more'>
          <Suspense fallback={<SlotLoading />}>
            <HostMaintenance />
          </Suspense>
        </div>
      ) : null}
    </>
  )
}

export function SettingsPage() {
  const params = useParams({ strict: false })
  const { scope, page } = findSettingsPage(params.tab ?? '')
  const { docs, loading, error, staleError, retry } = useServerDocs(page)
  const [edits, setDraft] = useState<Draft>({})
  const [invalid, setInvalid] = useState<Invalid>({})
  const [applying, setApplying] = useState<VendorId | null>(null)
  // 服务器的值变了以后，已经一致的不再算改动。
  const draft = useMemo(() => pruneDraft(edits, docs), [edits, docs])
  const saver = useSettingsSave({
    onSaved: (id, saved) =>
      setDraft((current) => withoutSaved(current, id, saved)),
    onCapacitySaved: (id) => setApplying(id as VendorId),
  })

  const cross = crossFieldProblem(docs, draft, scope.id)
  const pending = (id: ScopeId) => [
    ...new Set([
      ...Object.keys(draft[id] ?? {}),
      ...Object.keys(invalid[id] ?? {}),
    ]),
  ]
  const setProblem = (path: string, problem?: { message: string }) =>
    setInvalid((all) => {
      const { [path]: _old, ...rest } = all[scope.id] ?? {}
      return {
        ...all,
        [scope.id]: problem ? { ...rest, [path]: problem } : rest,
      }
    })

  const store: SettingsStore = {
    scope: scope.id,
    docs,
    draft,
    saving: saver.saving === scope.id,
    result: saver.results[scope.id],
    value: (path) => currentValue(docs, draft, scope.id, path),
    isChanged: (path) => path in (draft[scope.id] ?? {}),
    problem: (path) =>
      invalid[scope.id]?.[path] ?? (cross?.path === path ? cross : undefined),
    hasProblem: (prefix) =>
      Object.keys(invalid[scope.id] ?? {}).some((path) =>
        path.startsWith(prefix)
      ),
    change: (path, value, message) => {
      saver.clear(scope.id)
      setDraft((current) => withChange(current, docs, scope.id, path, value))
      setProblem(path, message ? { message } : undefined)
    },
    reject: (path, problem) => {
      saver.clear(scope.id)
      setDraft((current) => {
        const { [path]: _old, ...rest } = current[scope.id] ?? {}
        return { ...current, [scope.id]: rest }
      })
      setProblem(path, problem)
    },
    applyPreset: (preset) => {
      saver.clear(scope.id)
      setDraft((current) =>
        withPreset(current, docs, scope.id as VendorId, preset)
      )
      setInvalid((all) => ({
        ...all,
        [scope.id]: Object.fromEntries(
          Object.entries(all[scope.id] ?? {}).filter(
            ([path]) => !path.startsWith(`${CAPACITY_ROOT}.`)
          )
        ),
      }))
    },
  }

  const wrong = Object.keys(invalid[scope.id] ?? {})
  const changes = draft[scope.id] ?? {}
  const canSave =
    !loading &&
    !wrong.length &&
    !cross &&
    !saver.saving &&
    Object.keys(changes).length > 0
  const save = () => {
    if (!canSave) return
    void saver.save(scope.id, buildRequests(docs, draft, scope.id), changes)
  }
  const onShortcut = useRef(save)
  useEffect(() => {
    onShortcut.current = save
  })
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.metaKey || event.ctrlKey) || event.key !== 's') return
      event.preventDefault()
      onShortcut.current()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const unsaved = SCOPES.filter((item) => pending(item.id).length)
  const dirty = unsaved.length > 0
  useEffect(() => {
    if (!dirty) return
    const onLeave = (event: BeforeUnloadEvent) => event.preventDefault()
    window.addEventListener('beforeunload', onLeave)
    return () => window.removeEventListener('beforeunload', onLeave)
  }, [dirty])
  // 在设置页内部换厂牌、换页时改动都留着，只拦离开设置页。
  const blocker = useBlocker({
    shouldBlockFn: ({ next }) =>
      dirty && !/^\/settings(\/|$)/.test(next.pathname),
    enableBeforeUnload: false,
    withResolver: true,
  })

  const title =
    scope.id === 'system' ? page.label : `${scope.label} ${page.label}`
  return (
    <PageHeader title='设置' className='set-ed set-page grow'>
      <SettingsContext value={store}>
        <div data-scope={scope.id}>
          <VendorRow
            current={scope.id}
            pageId={page.id}
            unsaved={(id) => pending(id).length > 0}
          />
          <div className='set-body'>
            <PageNav scope={scope} pageId={page.id} />
            <div className='min-w-0'>
              <div className='set-title'>
                <ScopeMark scope={scope.id} />
                <h2>{title}</h2>
                {page.status === 'redaction' && scope.id !== 'system' ? (
                  <RedactionStatus vendor={scope.id} docs={docs} />
                ) : null}
                {page.status === 'host' ? <HostStatus /> : null}
              </div>
              <QueryGate
                loading={loading}
                error={error}
                staleError={staleError}
                onRetry={retry}
                skeleton={<SettingsSkeleton />}
              >
                <PageBody key={settingsTab(scope.id, page.id)} page={page} />
              </QueryGate>
              <SettingsBar
                scope={scope.id}
                docs={docs}
                draft={draft}
                wrongCount={wrong.length}
                wrongPage={
                  wrong.length ? pageOf(scope, wrong[0]).label : undefined
                }
                blocked={
                  cross
                    ? `「${findRow(scope.id, cross.path)?.label}」${cross.message}`
                    : undefined
                }
                saving={saver.saving}
                result={saver.results[scope.id]}
                failure={saver.failures[scope.id]}
                others={unsaved
                  .filter((item) => item.id !== scope.id)
                  .map((item) => ({
                    scope: item.id,
                    count: pending(item.id).length,
                    tab: settingsTab(
                      item.id,
                      pageOf(item, pending(item.id)[0]).id
                    ),
                  }))}
                onSave={save}
                onDiscard={() => {
                  setDraft((current) => ({ ...current, [scope.id]: {} }))
                  setInvalid((all) => ({ ...all, [scope.id]: {} }))
                  saver.clear(scope.id)
                }}
                onClose={() => saver.clear(scope.id)}
                onRecheck={() => void saver.recheck(scope.id)}
                onReload={retry}
              />
            </div>
          </div>
        </div>
        {applying ? (
          <CapacityApply
            vendor={applying}
            docs={docs}
            preview={saver.results[applying]?.parts.find(
              (part) => part.receipt.capacity_stats
            )}
            onClose={() => setApplying(null)}
          />
        ) : null}
      </SettingsContext>
      <ConfirmDialog
        open={blocker.status === 'blocked'}
        onOpenChange={(open) => !open && blocker.reset?.()}
        className='set-ed'
        title='离开设置？'
        desc={`${unsaved
          .map((item) => `${item.label} ${pending(item.id).length} 项`)
          .join('、')}还没有保存，离开后会丢失。`}
        cancelBtnText='留在这里'
        confirmText='放弃改动并离开'
        destructive
        isLoading={false}
        handleConfirm={() => blocker.proceed?.()}
      />
    </PageHeader>
  )
}
