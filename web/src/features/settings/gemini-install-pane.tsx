import {
  Suspense,
  lazy,
  useEffect,
  useId,
  useRef,
  useState,
  type MouseEvent,
} from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { Check, Copy, RefreshCw } from 'lucide-react'
import { isApiError } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { geminiAuthorizationLabel } from '@/lib/gemini-account-status'
import { GEMINI_MAINTENANCE_SECTION_ID } from '@/lib/gemini-recovery'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  geminiInventoryOptions,
  useGeminiBusy,
} from '@/features/import/gemini-operations'
import {
  ArtifactDownload,
  useArtifactAccess,
  useArtifactCatalog,
} from '@/features/wrap/artifact-download'
import {
  buildGeminiHostUpgradeCommand,
  classifyMaintenanceSubmitError,
  compareGeminiVersions,
  GEMINI_INSTALL_COMMAND,
  GEMINI_LOCAL_PREPARE_COMMAND,
  geminiCheckLabels,
  geminiHostBundleState,
  geminiHostSyncBusy,
  geminiHostSyncText,
  geminiMaintenanceCodeLabel,
  geminiPayloadLabels,
  geminiPhaseLabels,
  type MaintenanceJobRequest,
  type MaintenanceRelease,
  type MaintenanceRequest,
  type MaintenanceSnapshot,
  maintenanceActionLabels,
  maintenanceQueryOptions,
  startMaintenance,
} from './gemini-maintenance'

const LOCAL_COMMAND = GEMINI_LOCAL_PREPARE_COMMAND
const REMOTE_COMMAND = GEMINI_INSTALL_COMMAND

const payloadLabels: Record<string, string> = {
  ...geminiPayloadLabels,
  not_configured: '未配置',
}

const checkStates = { pass: '通过', fail: '失败', warning: '警告' } as const
const jobStates = {
  running: '运行中',
  completed: '已完成',
  failed: '失败',
} as const
const phaseLabels = geminiPhaseLabels

const restartCopy =
  'Google 账号会短暂不可用。还有任务在运行时不会执行，也不会中断它们。'

type Confirmation = {
  request: MaintenanceJobRequest
  target: string | null
  force?: boolean
}

function Code({ value }: { value: string }) {
  return (
    <code className='font-mono text-xs [overflow-wrap:anywhere] text-muted-foreground'>
      {value}
    </code>
  )
}

function LocalizedCode({ code }: { code: string }) {
  const label = geminiMaintenanceCodeLabel(code)
  if (!label) return <Code value={code} />
  return (
    <span>
      {label}（<Code value={code} />）
    </span>
  )
}

function BootstrapNotice({ endpointMissing }: { endpointMissing: boolean }) {
  const [clipboard, setClipboard] = useState<
    'local' | 'remote' | 'failed' | null
  >(null)

  useEffect(() => {
    if (!clipboard) return
    const timer = window.setTimeout(() => setClipboard(null), 2000)
    return () => window.clearTimeout(timer)
  }, [clipboard])

  async function copy(kind: 'local' | 'remote', text: string) {
    const ok = await copyText(text)
    setClipboard(ok ? kind : 'failed')
  }

  return (
    <div className='min-w-0 space-y-3'>
      <Alert>
        <AlertTitle>维护服务没有连接</AlertTitle>
        <AlertDescription>
          {endpointMissing
            ? '当前版本不支持在这里维护宿主，请先升级 vm2api。'
            : '在宿主机（Linux amd64）运行下面任意一条命令，完成后点「刷新状态」。'}
        </AlertDescription>
      </Alert>
      <p className='text-sm text-muted-foreground'>
        安装目录不是 <code>/opt/vm2api</code> 时，把命令里的路径换成实际目录。
      </p>
      <div className='space-y-2'>
        <p className='text-xs font-medium text-foreground'>
          用已有的安装脚本（推荐）
        </p>
        <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
          {LOCAL_COMMAND}
        </pre>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => void copy('local', LOCAL_COMMAND)}
        >
          {clipboard === 'local' ? <Check /> : <Copy />}
          复制本地命令
        </Button>
      </div>
      <div className='space-y-2'>
        <p className='text-xs font-medium text-foreground'>重新下载安装脚本</p>
        <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
          {REMOTE_COMMAND}
        </pre>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={() => void copy('remote', REMOTE_COMMAND)}
          >
            {clipboard === 'remote' ? <Check /> : <Copy />}
            复制远程命令
          </Button>
          <span role='status' className='text-sm text-muted-foreground'>
            {clipboard === 'local' || clipboard === 'remote'
              ? '已复制。'
              : null}
            {clipboard === 'failed'
              ? '无法访问剪贴板，请手动选择并复制命令。'
              : null}
          </span>
        </div>
      </div>
    </div>
  )
}

function HostBundleNotice({
  snapshot,
  syncDisabled,
  onSync,
}: {
  snapshot: MaintenanceSnapshot
  syncDisabled: boolean
  onSync: () => void
}) {
  const bundle = geminiHostBundleState(snapshot)
  const blocking = bundle === 'outdated'
  const drifted = blocking || bundle === 'update_available'
  const sync = geminiHostSyncText(snapshot)
  const [copied, setCopied] = useState<'ok' | 'failed' | null>(null)
  const upgradeCmd = buildGeminiHostUpgradeCommand(
    snapshot.control_plane_version,
    snapshot.install_dir
  )
  const hostVerLabel = snapshot.host_bundle_version
    ? `v${snapshot.host_bundle_version}`
    : '旧版（未上报版本号）'
  const controlVerLabel = snapshot.control_plane_version
    ? `v${snapshot.control_plane_version}`
    : '当前版本'

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(null), 2000)
    return () => window.clearTimeout(timer)
  }, [copied])

  async function copyCmd() {
    const ok = await copyText(upgradeCmd)
    setCopied(ok ? 'ok' : 'failed')
  }

  if (!drifted && !sync) return null
  const showCommand = sync ? sync.showCommand : true
  const canUpdateBySync = sync?.automatic || sync?.canSync

  return (
    <div className='space-y-2'>
      <Alert>
        <AlertTitle>
          {sync?.title ?? (blocking ? '宿主组件需要更新' : '宿主脚本有更新')}
        </AlertTitle>
        <AlertDescription className='space-y-1'>
          {sync ? (
            <p role='status'>
              {sync.detail}
              {sync.code ? <Code value={sync.code} /> : null}
            </p>
          ) : null}
          {drifted ? (
            <p>
              宿主组件是 <code>{hostVerLabel}</code>，vm2api 是{' '}
              <code>{controlVerLabel}</code>。
              {!blocking
                ? '不影响使用，可在方便时更新。'
                : canUpdateBySync
                  ? '宿主组件低于可用的最低版本，同步前不能安装或修复 CRAGGemini；更新 CRAGGemini 时会先同步。'
                  : '宿主组件低于可用的最低版本，更新前不能安装、修复或更新 CRAGGemini。'}
            </p>
          ) : null}
          {showCommand ? (
            <p>
              {canUpdateBySync ? '也可以' : null}
              在宿主机运行下面的命令，只更新 Google 宿主，不影响其他厂牌。
            </p>
          ) : null}
        </AlertDescription>
      </Alert>
      {showCommand ? (
        <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
          {upgradeCmd}
        </pre>
      ) : null}
      <div className='flex flex-wrap items-center gap-2'>
        {sync?.canSync ? (
          <Button
            type='button'
            size='sm'
            disabled={syncDisabled}
            onClick={onSync}
          >
            立即同步
          </Button>
        ) : null}
        {showCommand ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={() => void copyCmd()}
          >
            {copied === 'ok' ? <Check /> : <Copy />}
            复制宿主单升命令
          </Button>
        ) : null}
        <span role='status' className='text-sm text-muted-foreground'>
          {copied === 'ok' ? '已复制。' : null}
          {copied === 'failed' ? '无法访问剪贴板，请手动复制命令。' : null}
        </span>
      </div>
    </div>
  )
}

function HostStatus({
  snapshot,
  syncDisabled,
  onSync,
}: {
  snapshot: MaintenanceSnapshot
  syncDisabled: boolean
  onSync: () => void
}) {
  const { service, payload } = snapshot
  const bundleState = geminiHostBundleState(snapshot)
  const showBundleRow =
    snapshot.host_bundle_version !== undefined ||
    snapshot.control_plane_version !== undefined ||
    bundleState === 'outdated'
  return (
    <>
      <dl className='grid grid-cols-1 gap-x-4 gap-y-3 text-sm sm:grid-cols-2'>
        <div>
          <dt className='text-muted-foreground'>Gemini 服务</dt>
          <dd className='mt-1'>
            <Badge variant={service.active ? 'secondary' : 'outline'}>
              {service.active
                ? '运行中'
                : service.installed
                  ? '已安装，未运行'
                  : '未安装'}
            </Badge>
          </dd>
        </div>
        <div>
          <dt className='text-muted-foreground'>安装包</dt>
          <dd className='mt-1 break-all'>
            {payloadLabels[payload.state] ?? payload.state}
            {payload.issue ? (
              <>
                {' '}
                · <LocalizedCode code={payload.issue} />
              </>
            ) : null}
          </dd>
        </div>
        <div>
          <dt className='text-muted-foreground'>当前 CRAGGemini 版本</dt>
          <dd className='font-mono break-all'>{payload.version ?? '未报告'}</dd>
        </div>
        <div>
          <dt className='text-muted-foreground'>当前 Antigravity CLI 版本</dt>
          <dd className='font-mono break-all'>
            {payload.cli_version ?? '未报告'}
          </dd>
        </div>
        {showBundleRow ? (
          <div className='sm:col-span-2'>
            <dt className='text-muted-foreground'>当前宿主维护组件版本</dt>
            <dd className='mt-0.5 flex flex-wrap items-center gap-2 font-mono break-all'>
              <span>
                {snapshot.host_bundle_version
                  ? `v${snapshot.host_bundle_version}`
                  : '旧版（未上报）'}
              </span>
              {snapshot.control_plane_version ? (
                <span className='text-xs text-muted-foreground'>
                  （vm2api v{snapshot.control_plane_version}）
                </span>
              ) : null}
              {bundleState === 'outdated' ? (
                <Badge variant='outline'>需同步宿主组件</Badge>
              ) : null}
              {bundleState === 'update_available' ? (
                <Badge variant='outline'>有更新</Badge>
              ) : null}
              {snapshot.host_sync?.state === 'current' ? (
                <Badge variant='secondary'>已同步</Badge>
              ) : null}
            </dd>
          </div>
        ) : null}
      </dl>
      <HostBundleNotice
        snapshot={snapshot}
        syncDisabled={syncDisabled}
        onSync={onSync}
      />
      {payload.activation_required ? (
        <Alert>
          <AlertTitle>当前版本需要兑换</AlertTitle>
          <AlertDescription>
            请前往{' '}
            <Link to='/crag-subscription' className='text-primary underline'>
              订阅 CRAG
            </Link>{' '}
            兑换当前版本后再验证推理。
          </AlertDescription>
        </Alert>
      ) : null}
    </>
  )
}

function MaintenanceActivity({ snapshot }: { snapshot: MaintenanceSnapshot }) {
  const { job, checks } = snapshot
  return (
    <div className='space-y-4 border-t pt-4'>
      <div className='space-y-2'>
        <h3 className='text-sm font-medium'>最近一次维护任务</h3>
        <div role='status' className='space-y-1 text-sm'>
          {job ? (
            <>
              <p className='flex flex-wrap items-center gap-2'>
                <span>{maintenanceActionLabels[job.action]}</span>
                <Badge
                  variant={
                    job.status === 'failed' ? 'destructive' : 'secondary'
                  }
                >
                  {jobStates[job.status]}
                </Badge>
              </p>
              <p className='text-muted-foreground'>
                阶段：{phaseLabels[job.phase] ?? <Code value={job.phase} />}
              </p>
              {job.status === 'failed' ? (
                <p className='text-destructive'>
                  {job.error_code ? (
                    <>
                      失败原因：
                      <LocalizedCode code={job.error_code} />。
                    </>
                  ) : (
                    '宿主未返回错误原因。'
                  )}{' '}
                  请查看下方诊断结果，再决定是否重试或恢复环境。
                </p>
              ) : null}
            </>
          ) : (
            <p className='text-muted-foreground'>尚无任务。可先诊断宿主。</p>
          )}
        </div>
      </div>
      <div className='space-y-2'>
        <h3 className='text-sm font-medium'>诊断结果</h3>
        {checks.length ? (
          <ul className='divide-y rounded-md border'>
            {checks.map(({ id, state, code }) => {
              const checkName = geminiCheckLabels[id]
              const codeText = code ? geminiMaintenanceCodeLabel(code) : null
              return (
                <li key={id} className='flex flex-col gap-1 px-3 py-2 text-sm'>
                  <div className='flex flex-wrap items-baseline gap-x-3 gap-y-1'>
                    <span className='mr-auto [overflow-wrap:anywhere]'>
                      {checkName || id}
                      {checkName ? (
                        <span className='ms-1.5 font-mono text-xs text-muted-foreground'>
                          {id}
                        </span>
                      ) : null}
                    </span>
                    <Badge
                      variant={state === 'fail' ? 'destructive' : 'outline'}
                    >
                      {checkStates[state]}
                    </Badge>
                  </div>
                  {code ? (
                    <p className='text-xs [overflow-wrap:anywhere] text-muted-foreground'>
                      {codeText ? (
                        <>
                          {codeText}（<Code value={code} />）
                        </>
                      ) : (
                        <Code value={code} />
                      )}
                    </p>
                  ) : null}
                </li>
              )
            })}
          </ul>
        ) : (
          <p className='text-sm text-muted-foreground'>
            暂无检查结果。运行「诊断宿主」查看详情。
          </p>
        )}
      </div>
    </div>
  )
}

const GeminiTestPanel = lazy(() =>
  import('@/features/import/gemini-test-panel').then((m) => ({
    default: m.GeminiTestPanel,
  }))
)

/** The download catalog does not say which CLI a release needs. */
type PaneRelease = Omit<MaintenanceRelease, 'cli_version'> & {
  cli_version: string | null
}

function releaseLabel(release: PaneRelease) {
  const cli = release.cli_version ? ` / CLI ${release.cli_version}` : ''
  return `CRAGGemini ${release.version}${cli} · ${release.compatible ? '兼容' : '不兼容'}${release.installed ? ' · 已安装' : ''}`
}

export function GeminiTestPanelFallback() {
  return (
    <Card role='status' aria-busy='true' aria-label='正在加载推理测试面板'>
      <CardHeader className='pb-2'>
        <Skeleton className='h-5 w-44 animate-none' />
      </CardHeader>
      <CardContent className='space-y-3 pt-0'>
        <Skeleton className='h-4 w-full max-w-lg animate-none' />
        <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_13rem]'>
          <div className='space-y-1.5'>
            <Skeleton className='h-4 w-10 animate-none' />
            <Skeleton className='h-9 w-full animate-none' />
          </div>
          <div className='space-y-1.5'>
            <Skeleton className='h-4 w-16 animate-none' />
            <Skeleton className='h-9 w-full animate-none' />
          </div>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          <Skeleton className='h-8 w-28 animate-none' />
          <Skeleton className='h-4 w-52 animate-none' />
        </div>
        <div className='space-y-1.5'>
          <Skeleton className='h-4 w-14 animate-none' />
          <Skeleton className='h-24 w-full animate-none' />
        </div>
        <div className='flex justify-end gap-2'>
          <Skeleton className='h-9 w-28 animate-none' />
        </div>
      </CardContent>
    </Card>
  )
}

function InferenceValidation({
  maintenanceBusy,
  geminiBusy,
}: {
  maintenanceBusy: boolean
  geminiBusy: boolean
}) {
  const id = useId()
  const inventory = useQuery(geminiInventoryOptions())
  const [environmentId, setEnvironmentId] = useState('')
  const environments = inventory.data?.environments ?? []
  const environment = environments.find((item) => item.id === environmentId)
  const available = inventory.data?.available === true && !inventory.isError
  const disabled = maintenanceBusy || !available

  return (
    <section
      aria-labelledby={`${id}-title`}
      className='min-w-0 space-y-3 border-t pt-4'
    >
      <div className='flex flex-wrap items-start justify-between gap-3'>
        <div className='min-w-0 space-y-1'>
          <h3 id={`${id}-title`} className='text-base font-medium'>
            测试 Google 账号
          </h3>
          <p className='max-w-prose text-sm text-muted-foreground'>
            选一个账号，发一条真实消息看能否正常回复，会用掉少量额度。
          </p>
        </div>
        <Button asChild size='sm' variant='outline'>
          <Link to='/import' search={{ tab: 'gemini' }}>
            导入或授权 Gemini
          </Link>
        </Button>
      </div>
      {inventory.isPending ? (
        <p role='status' className='text-sm text-muted-foreground'>
          正在读取 Gemini 环境…
        </p>
      ) : null}
      {inventory.isError || inventory.data?.available === false ? (
        <div className='space-y-2'>
          <Alert variant={inventory.isError ? 'destructive' : 'default'}>
            <AlertTitle>
              {inventory.isError ? '读取环境失败' : 'Gemini 宿主不可用'}
            </AlertTitle>
            <AlertDescription className='[overflow-wrap:anywhere]'>
              {inventory.isError
                ? '请刷新环境后再测试。'
                : inventory.data?.host_message ||
                  '请先恢复 Gemini 服务，然后刷新环境。'}
            </AlertDescription>
          </Alert>
          <Button
            type='button'
            variant='outline'
            size='sm'
            loading={inventory.isFetching}
            onClick={() => void inventory.refetch()}
          >
            刷新环境
          </Button>
        </div>
      ) : null}
      {available && !environments.length ? (
        <p className='text-sm text-muted-foreground'>
          暂无 Gemini 环境。请先导入或新建环境并完成授权。
        </p>
      ) : null}
      {environments.length ? (
        <div className='space-y-2'>
          <Label htmlFor={`${id}-environment`}>测试环境</Label>
          <Select
            value={environment?.id ?? ''}
            onValueChange={setEnvironmentId}
            disabled={disabled || geminiBusy}
          >
            <SelectTrigger
              id={`${id}-environment`}
              className='w-full max-w-full sm:max-w-md'
            >
              <SelectValue placeholder='选择现有 Gemini 环境' />
            </SelectTrigger>
            <SelectContent className='max-w-(--radix-select-content-available-width)'>
              {environments.map((item) => (
                <SelectItem key={item.id} value={item.id}>
                  <span className='[overflow-wrap:anywhere]'>
                    {item.name} ({item.id})
                  </span>
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      ) : null}
      {maintenanceBusy ? (
        <p role='status' className='text-sm text-muted-foreground'>
          维护任务结束后可验证推理。
        </p>
      ) : null}
      {environment ? (
        <>
          <p className='text-sm text-muted-foreground'>
            {geminiAuthorizationLabel(environment)}
            {environment.auth_method === 'oauth' && environment.oauth_imported
              ? '（需完成官方 CLI 授权）'
              : null}
          </p>
          <fieldset disabled={disabled} className='min-w-0'>
            <legend className='sr-only'>推理测试</legend>
            <Suspense fallback={<GeminiTestPanelFallback />}>
              <GeminiTestPanel
                key={JSON.stringify([environment.id, environment.proxy_id])}
                environment={environment}
              />
            </Suspense>
          </fieldset>
        </>
      ) : null}
    </section>
  )
}

export function GeminiInstallPane() {
  const id = useId()
  const client = useQueryClient()
  const returnFocus = useRef<HTMLButtonElement>(null)
  const heading = useRef<HTMLHeadingElement>(null)
  const status = useQuery(maintenanceQueryOptions)
  const geminiBusy = useGeminiBusy()
  const access = useArtifactAccess()
  const downloadAllowed =
    access.data?.products?.craggemini?.download_available === true
  const [releaseId, setReleaseId] = useState('')
  const [confirm, setConfirm] = useState<Confirmation | null>(null)
  const snapshot = status.data?.available ? status.data : undefined
  const unavailable = status.data?.available === false ? status.data : undefined
  const jobId = snapshot?.job?.id
  const jobStatus = snapshot?.job?.status
  const statusKey = maintenanceQueryOptions.queryKey
  const mutationKey = [...statusKey, 'start']
  const submit = useMutation({
    mutationKey,
    mutationFn: startMaintenance,
    networkMode: 'always',
    retry: false,
    onSuccess: async (result) => {
      // Discard status reads that may have begun before the job was accepted.
      await client.cancelQueries({ queryKey: statusKey })
      client.setQueryData(statusKey, result)
    },
    onError: () => client.invalidateQueries({ queryKey: statusKey }),
  })

  useEffect(() => {
    if (jobId && (jobStatus === 'completed' || jobStatus === 'failed')) {
      void client.invalidateQueries({
        queryKey: geminiInventoryOptions().queryKey,
      })
    }
  }, [client, jobId, jobStatus])

  const running = jobStatus === 'running' || geminiHostSyncBusy(snapshot)
  const maintenanceBusy = running || submit.isPending
  const blocked = status.isError || maintenanceBusy || geminiBusy
  const hasInstalledPayload =
    !!snapshot?.payload.version &&
    ['installed', 'awaiting_redemption'].includes(snapshot.payload.state)
  const bundledReleases = snapshot?.releases ?? []
  // A host without a bundled release installs what the subscription can download.
  const fromCatalog =
    snapshot?.supports_remote_releases === true && !bundledReleases.length
  const catalog = useArtifactCatalog(
    'craggemini',
    downloadAllowed && fromCatalog
  )
  const releases: PaneRelease[] = fromCatalog
    ? (downloadAllowed ? (catalog.data?.releases ?? []) : []).map(
        ({ tag, version }) => {
          const order = compareGeminiVersions(snapshot.payload.version, version)
          return {
            id: tag,
            version,
            cli_version: null,
            installed: hasInstalledPayload && order === 0,
            compatible: !hasInstalledPayload || (order !== null && order <= 0),
          }
        }
      )
    : bundledReleases
  const selection = releases.find(({ id }) => id === releaseId)
  const compatibleReleases = releases.filter(({ compatible }) => compatible)
  // The catalog lists the newest version first.
  const release = selection ?? compatibleReleases[0]
  const canUpdateCli = !!release?.compatible && hasInstalledPayload
  const submitError = submit.isError
    ? classifyMaintenanceSubmitError(submit.error)
    : null
  const statusCode = isApiError(status.error) ? status.error.code : ''

  function start(request: MaintenanceRequest) {
    if (blocked || client.isMutating({ mutationKey })) return
    if (
      ['install', 'repair', 'update_cli', 'update_native'].includes(
        request.action
      ) &&
      !downloadAllowed
    )
      return
    setConfirm(null)
    submit.mutate(request)
  }

  function confirmAction(
    request: MaintenanceJobRequest,
    target: string | null = null
  ) {
    return (event: MouseEvent<HTMLButtonElement>) => {
      returnFocus.current = event.currentTarget
      if (
        ['install', 'repair', 'update_cli', 'update_native'].includes(
          request.action
        ) &&
        !downloadAllowed
      )
        return
      setConfirm({ request, target, force: false })
    }
  }

  const confirmedRelease = releases.find(
    ({ id }) => id === confirm?.request.release_id
  )
  const confirmDisabled =
    blocked ||
    !snapshot ||
    (!!confirm?.request.release_id && !confirmedRelease?.compatible) ||
    (confirm?.request.action === 'rollback' &&
      (!snapshot.rollback.available ||
        snapshot.rollback.version !== confirm.target)) ||
    ((confirm?.request.action === 'update_cli' ||
      confirm?.request.action === 'update_native') &&
      !hasInstalledPayload)

  return (
    <section
      id={GEMINI_MAINTENANCE_SECTION_ID}
      aria-labelledby={`${id}-title`}
      className='min-w-0 space-y-4'
    >
      <div className='flex flex-wrap items-start justify-between gap-3'>
        <div className='space-y-1'>
          <h3
            ref={heading}
            id={`${id}-title`}
            tabIndex={-1}
            className='text-base font-medium'
          >
            维护
          </h3>
        </div>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={submit.isPending}
          loading={!running && status.isFetching}
          onClick={() => void status.refetch({ cancelRefetch: false })}
        >
          <RefreshCw aria-hidden='true' /> 刷新状态
        </Button>
      </div>
      <ArtifactDownload
        product='craggemini'
        variant='card'
        showVersionPicker
        tag={release?.id}
      />

      {status.isPending ? (
        <div
          role='status'
          aria-busy='true'
          className='space-y-2 rounded-md border p-4'
        >
          <span className='sr-only'>正在读取 Gemini 维护状态…</span>
          <Skeleton className='h-4 w-1/3 animate-none' />
          <Skeleton className='h-4 w-2/3 animate-none' />
        </div>
      ) : null}
      {status.isError ? (
        <Alert variant='destructive'>
          <AlertTitle>无法读取维护状态</AlertTitle>
          <AlertDescription>
            {snapshot ? '下方为上次读取的状态。' : null}请刷新状态后再提交操作。
            {statusCode ? (
              <>
                {' '}
                原因：
                <LocalizedCode code={statusCode} />
              </>
            ) : null}
          </AlertDescription>
        </Alert>
      ) : null}
      {submitError ? (
        <Alert variant='destructive'>
          <AlertTitle>{submitError.title}</AlertTitle>
          <AlertDescription>
            {submitError.detail}
            {submitError.code ? (
              <>
                {' '}
                <Code value={submitError.code} />
              </>
            ) : null}
          </AlertDescription>
        </Alert>
      ) : null}
      {submit.isPending && !running ? (
        <p role='status' className='text-sm text-muted-foreground'>
          正在向宿主提交任务…
        </p>
      ) : null}
      {!status.isError && unavailable ? (
        unavailable.host_syncing ? (
          <Alert>
            <AlertTitle>正在同步宿主组件</AlertTitle>
            <AlertDescription>
              宿主维护服务正在切换到新版本，稍等片刻会自动恢复。
            </AlertDescription>
          </Alert>
        ) : unavailable.bootstrap_required ? (
          <BootstrapNotice
            endpointMissing={
              unavailable.code === 'maintenance_endpoint_missing'
            }
          />
        ) : (
          <Alert variant='destructive'>
            <AlertTitle>维护服务不可访问</AlertTitle>
            <AlertDescription>
              <LocalizedCode code={unavailable.code} />
              。请在宿主机核查服务与权限后刷新状态。
            </AlertDescription>
          </Alert>
        )
      ) : null}
      {snapshot ? (
        <Card className='min-w-0'>
          <CardHeader>
            <CardTitle role='heading' aria-level={3}>
              宿主状态与维护
            </CardTitle>
          </CardHeader>
          <CardContent className='min-w-0 space-y-4 px-4 sm:px-6'>
            <HostStatus
              snapshot={snapshot}
              syncDisabled={blocked}
              onSync={() => start({ action: 'sync_host' })}
            />
            <div className='flex flex-wrap gap-2'>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={blocked}
                onClick={() => start({ action: 'diagnose' })}
              >
                {maintenanceActionLabels.diagnose}
              </Button>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={blocked || !downloadAllowed}
                onClick={confirmAction({ action: 'install' })}
              >
                {maintenanceActionLabels.install}
              </Button>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={blocked || !downloadAllowed}
                onClick={confirmAction({ action: 'repair' })}
              >
                {maintenanceActionLabels.repair}
              </Button>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={blocked}
                onClick={confirmAction({ action: 'recover' })}
              >
                {maintenanceActionLabels.recover}
              </Button>
            </div>
            {geminiBusy && !maintenanceBusy ? (
              <p role='status' className='text-sm text-muted-foreground'>
                请等待当前 Gemini 操作结束后再维护宿主。
              </p>
            ) : null}
            <div className='min-w-0 space-y-3 border-t pt-4'>
              <h3 className='text-sm font-medium'>版本</h3>
              {releases.length ? (
                <div className='min-w-0 space-y-2'>
                  <Label htmlFor={`${id}-release`}>更新到</Label>
                  <Select
                    value={release?.id ?? ''}
                    onValueChange={setReleaseId}
                    disabled={blocked}
                  >
                    <SelectTrigger
                      id={`${id}-release`}
                      aria-describedby={`${id}-compatibility`}
                      className='w-full max-w-full'
                    >
                      <SelectValue placeholder='选择版本' />
                    </SelectTrigger>
                    <SelectContent className='max-w-(--radix-select-content-available-width)'>
                      {releases.map((item) => (
                        <SelectItem key={item.id} value={item.id}>
                          <span className='[overflow-wrap:anywhere]'>
                            {releaseLabel(item)}
                          </span>
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>
              ) : null}
              <p
                id={`${id}-compatibility`}
                className='max-w-prose text-sm text-muted-foreground'
              >
                {!releases.length
                  ? fromCatalog && !downloadAllowed
                    ? '订阅 CRAGGemini 后可以在这里选择版本。'
                    : catalog.isLoading
                      ? '正在读取版本列表…'
                      : catalog.isError
                        ? '读取版本列表失败，请在上方重试。'
                        : '没有可更新的版本。'
                  : !compatibleReleases.length
                    ? '没有适合这台宿主的版本。'
                    : !release?.compatible
                      ? '这个版本不适合这台宿主，请换一个。'
                      : null}
              </p>
              <div className='flex flex-wrap gap-2'>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={blocked || !canUpdateCli || !downloadAllowed}
                  onClick={
                    release &&
                    confirmAction(
                      { action: 'update_cli', release_id: release.id },
                      releaseLabel(release)
                    )
                  }
                >
                  {maintenanceActionLabels.update_cli}
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={
                    blocked ||
                    !release?.compatible ||
                    !hasInstalledPayload ||
                    !downloadAllowed
                  }
                  onClick={
                    release &&
                    confirmAction(
                      { action: 'update_native', release_id: release.id },
                      releaseLabel(release)
                    )
                  }
                >
                  {maintenanceActionLabels.update_native}
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={blocked || !snapshot.rollback.available}
                  onClick={confirmAction(
                    { action: 'rollback' },
                    snapshot.rollback.version
                  )}
                >
                  {maintenanceActionLabels.rollback}
                </Button>
              </div>
              <p className='text-sm [overflow-wrap:anywhere] text-muted-foreground'>
                {snapshot.rollback.available
                  ? `可回滚版本：${snapshot.rollback.version ?? '版本未知'}。`
                  : '没有可回滚的版本。'}
              </p>
            </div>
            <MaintenanceActivity snapshot={snapshot} />
          </CardContent>
        </Card>
      ) : null}

      <InferenceValidation
        maintenanceBusy={maintenanceBusy}
        geminiBusy={geminiBusy}
      />

      <AlertDialog
        open={confirm !== null}
        onOpenChange={(open) => !open && setConfirm(null)}
      >
        <AlertDialogContent
          onCloseAutoFocus={(event) => {
            event.preventDefault()
            const trigger = returnFocus.current
            if (trigger?.isConnected && !trigger.disabled) trigger.focus()
            else heading.current?.focus()
          }}
        >
          <AlertDialogHeader>
            <AlertDialogTitle>
              {confirm
                ? `${maintenanceActionLabels[confirm.request.action]}？`
                : '确认维护操作'}
            </AlertDialogTitle>
            <AlertDialogDescription asChild>
              <div className='space-y-2 [overflow-wrap:anywhere]'>
                {confirm?.target ? <p>目标：{confirm.target}</p> : null}
                <p>{restartCopy}</p>
                {confirm?.request.release_id ? (
                  <p>更新后可能需要重新兑换订阅。</p>
                ) : null}
              </div>
            </AlertDialogDescription>
          </AlertDialogHeader>
          {confirm && confirm.request.action !== 'diagnose' ? (
            <div className='rounded-lg border bg-muted/40 p-3'>
              <div className='flex items-start justify-between gap-3'>
                <div className='space-y-1'>
                  <Label
                    htmlFor={`${id}-force-update`}
                    className='text-sm font-medium text-foreground'
                  >
                    不等任务结束，直接更新
                  </Label>
                  <p className='text-xs text-muted-foreground'>
                    最多等 10
                    秒，之后中断还在处理的请求。更新失败会自动恢复原版本。
                  </p>
                </div>
                <Switch
                  id={`${id}-force-update`}
                  checked={confirm.force === true}
                  onCheckedChange={(checked) =>
                    setConfirm((prev) =>
                      prev ? { ...prev, force: checked } : prev
                    )
                  }
                  aria-label='不等任务结束，直接更新'
                />
              </div>
            </div>
          ) : null}
          <AlertDialogFooter>
            <AlertDialogCancel>取消</AlertDialogCancel>
            <Button
              type='button'
              disabled={confirmDisabled}
              onClick={() => {
                if (!confirm) return
                const req: MaintenanceRequest =
                  confirm.force === true &&
                  confirm.request.action !== 'diagnose'
                    ? { ...confirm.request, force: true }
                    : confirm.request
                start(req)
              }}
            >
              {confirm
                ? maintenanceActionLabels[confirm.request.action]
                : '确认'}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </section>
  )
}
