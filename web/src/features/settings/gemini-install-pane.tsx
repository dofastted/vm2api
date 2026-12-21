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
import { Check, Copy, Globe, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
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
import { SettingRow } from '@/components/setting-row'
import {
  geminiInventoryOptions,
  useGeminiBusy,
} from '@/features/import/gemini-operations'
import {
  ArtifactDownload,
  useArtifactAccess,
} from '@/features/wrap/artifact-download'
import {
  buildGeminiHostUpgradeCommand,
  classifyMaintenanceSubmitError,
  GEMINI_INSTALL_COMMAND,
  GEMINI_LOCAL_PREPARE_COMMAND,
  geminiCheckLabels,
  geminiMaintenanceCodeLabel,
  geminiPayloadLabels,
  geminiPhaseLabels,
  isGeminiHostBundleOutdated,
  type MaintenanceRelease,
  type MaintenanceRequest,
  type MaintenanceSnapshot,
  maintenanceActionLabels,
  maintenanceQueryOptions,
  startMaintenance,
} from './gemini-maintenance'
import { routingQueryOptions } from './queries'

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
  '此操作可能启动或重启 Gemini 服务，使该服务短暂不可用；不会重启控制面。宿主仍有授权、终端或推理任务时，会拒绝变更，不会强制停止任务。'

type Confirmation = {
  request: MaintenanceRequest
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
        <AlertTitle>需要宿主机初始化</AlertTitle>
        <AlertDescription>
          {endpointMissing
            ? '控制面没有 Gemini 维护接口。请先升级控制面；若宿主的维护服务尚未初始化，再运行下方命令。'
            : '控制面无法连接 Gemini 维护服务，面板不能代为初始化。请在 Linux amd64 宿主机运行以下命令之一，完成后刷新状态。'}
        </AlertDescription>
      </Alert>
      <p className='text-sm text-muted-foreground'>
        如果安装目录不是 <code>/opt/vm2api</code>，请先替换为宿主机现有 vm2api
        安装目录的绝对路径。
      </p>
      <div className='space-y-2'>
        <p className='text-xs font-medium text-foreground'>
          方式一：使用宿主机已有安装脚本（推荐，无需重新下载）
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
        <p className='text-xs font-medium text-foreground'>
          方式二：远程下载引导脚本
        </p>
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

function HostBundleDriftNotice({
  snapshot,
}: {
  snapshot: MaintenanceSnapshot
}) {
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

  return (
    <div className='space-y-2'>
      <Alert>
        <AlertTitle>宿主机 Gemini 维护组件版本落后</AlertTitle>
        <AlertDescription className='space-y-1'>
          <p>
            当前宿主机维护组件为 <code>{hostVerLabel}</code>，控制面为{' '}
            <code>{controlVerLabel}</code>
            。面板一键升级仅更新控制面容器；同步宿主组件前，安装、修复和更新
            CRAGGemini 会被拒绝，避免旧组件换上与 Antigravity CLI 不配套的内核。
          </p>
          <p>
            请在宿主机单独执行以下命令同步宿主组件（仅更新 Gemini
            宿主服务与脚本，不会重启控制面或其他 Claude/Codex 槽位）：
          </p>
        </AlertDescription>
      </Alert>
      <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
        {upgradeCmd}
      </pre>
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => void copyCmd()}
        >
          {copied === 'ok' ? <Check /> : <Copy />}
          复制宿主单升命令
        </Button>
        <span role='status' className='text-sm text-muted-foreground'>
          {copied === 'ok' ? '已复制。' : null}
          {copied === 'failed' ? '无法访问剪贴板，请手动复制命令。' : null}
        </span>
      </div>
    </div>
  )
}

function HostStatus({ snapshot }: { snapshot: MaintenanceSnapshot }) {
  const { service, payload } = snapshot
  const bundleOutdated = isGeminiHostBundleOutdated(snapshot)
  const showBundleRow =
    snapshot.host_bundle_version !== undefined ||
    snapshot.control_plane_version !== undefined ||
    bundleOutdated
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
          <dt className='text-muted-foreground'>签名载荷</dt>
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
                  （控制面 v{snapshot.control_plane_version}）
                </span>
              ) : null}
              {bundleOutdated ? (
                <Badge variant='outline'>需同步宿主组件</Badge>
              ) : null}
            </dd>
          </div>
        ) : null}
      </dl>
      {bundleOutdated ? <HostBundleDriftNotice snapshot={snapshot} /> : null}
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

function releaseLabel(release: MaintenanceRelease) {
  return `CRAGGemini ${release.version} / CLI ${release.cli_version} · ${release.compatible ? '兼容' : '不兼容'}${release.installed ? ' · 已安装' : ''}`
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
            Google 链路连通性测试
          </h3>
          <p className='max-w-prose text-sm text-muted-foreground'>
            宿主机修复或更新完成仅表示本地环境就绪，不代表 Google
            账号已授权或可正常调用。选择下方已有环境后，可手动拉取模型并发送真实测试对话验证（会消耗少量账号配额，不会自动触发）。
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

export function resolveGeminiDefaultGoogleSearch(
  routing: Record<string, unknown> | undefined
): boolean {
  const gem = routing?.gemini
  if (!gem || typeof gem !== 'object' || Array.isArray(gem)) return true
  return (gem as Record<string, unknown>).default_google_search !== false
}

function GeminiDefaultSearchCard({
  onSaved,
}: {
  onSaved?: (enabled: boolean) => void
}) {
  const qc = useQueryClient()
  const routingQuery = useQuery(routingQueryOptions())
  const hasSnapshot = routingQuery.data !== undefined
  const enabled = hasSnapshot
    ? resolveGeminiDefaultGoogleSearch(routingQuery.data)
    : null
  const toggleMutation = useMutation({
    mutationFn: (default_google_search: boolean) =>
      api<Record<string, unknown>>('/api/panel/routing', {
        method: 'PUT',
        body: JSON.stringify({ gemini: { default_google_search } }),
      }),
    onSuccess: async (data, requested) => {
      const nextEnabled =
        data && typeof data === 'object'
          ? resolveGeminiDefaultGoogleSearch(data)
          : requested
      qc.setQueryData<Record<string, unknown>>(
        routingQueryOptions().queryKey,
        (prev) => {
          if (data && typeof data === 'object' && 'gemini' in data) {
            return { ...prev, ...data }
          }
          const prevGemini =
            prev?.gemini &&
            typeof prev.gemini === 'object' &&
            !Array.isArray(prev.gemini)
              ? (prev.gemini as Record<string, unknown>)
              : {}
          return {
            ...prev,
            gemini: { ...prevGemini, default_google_search: nextEnabled },
          }
        }
      )
      onSaved?.(nextEnabled)
      toast.success(
        nextEnabled
          ? '已开启 CRAGGemini 默认 Google 搜索'
          : '已关闭 CRAGGemini 默认 Google 搜索'
      )
      await qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey })
    },
    onError: (err: Error) =>
      toast.error(err.message || '更新 Gemini 默认搜索配置失败'),
  })

  const badgeVariant =
    enabled === null ? 'outline' : enabled ? 'default' : 'secondary'
  const badgeLabel =
    enabled === null
      ? routingQuery.isError
        ? '状态未知'
        : '读取中'
      : enabled
        ? '已开启'
        : '已关闭'

  return (
    <Card className='min-w-0'>
      <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0'>
        <CardTitle
          role='heading'
          aria-level={3}
          className='flex items-center gap-2 text-base'
        >
          <Globe className='size-4 text-muted-foreground' aria-hidden='true' />
          默认联网搜索（Google Search）
        </CardTitle>
        <Badge variant={badgeVariant}>{badgeLabel}</Badge>
      </CardHeader>
      <CardContent className='min-w-0 space-y-2 px-4 sm:px-6'>
        <SettingRow
          label='CRAGGemini 默认携带 Google 搜索'
          desc='开启后，经由 CRAGGemini 通道的任意协议请求（含已携带客户端工具的请求）均默认追加 googleSearch（自动去重），激活原生 search_web 联网搜索；仅跳过 compact 压缩回合与 tool_choice: none / 指定单个强制工具的请求。变更即时保存并热生效。'
        >
          <Switch
            id='gemini-default-google-search'
            checked={enabled === true}
            disabled={!hasSnapshot || toggleMutation.isPending}
            onCheckedChange={(checked) => {
              if (!hasSnapshot) return
              toggleMutation.mutate(checked)
            }}
            aria-label='CRAGGemini 默认携带 Google 搜索'
          />
        </SettingRow>
        {!hasSnapshot && routingQuery.isPending && !routingQuery.isError ? (
          <p role='status' className='text-xs text-muted-foreground'>
            正在读取当前路由配置，读取完成前暂不可修改。
          </p>
        ) : null}
        {routingQuery.isError ? (
          <Alert variant='destructive'>
            <AlertTitle>
              {hasSnapshot ? '刷新当前路由配置失败' : '无法读取当前路由配置'}
            </AlertTitle>
            <AlertDescription className='flex flex-wrap items-center justify-between gap-2'>
              <span>
                {hasSnapshot
                  ? '当前显示上次已读取的状态，可继续操作或重试刷新。'
                  : '当前状态未知，已禁止修改以免覆盖服务端配置，请重试读取。'}
              </span>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={routingQuery.isFetching}
                onClick={() => void routingQuery.refetch()}
              >
                {routingQuery.isFetching ? '重试中…' : '重试'}
              </Button>
            </AlertDescription>
          </Alert>
        ) : null}
      </CardContent>
    </Card>
  )
}

export function GeminiInstallPane({
  onDefaultGoogleSearchSaved,
}: {
  onDefaultGoogleSearchSaved?: (enabled: boolean) => void
} = {}) {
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

  const running = jobStatus === 'running'
  const maintenanceBusy = running || submit.isPending
  const blocked = status.isError || maintenanceBusy || geminiBusy
  const releases = snapshot?.releases ?? []
  const selection = releases.find(({ id }) => id === releaseId)
  const compatibleReleases = releases.filter(({ compatible }) => compatible)
  const release =
    selection ??
    (compatibleReleases.length === 1 ? compatibleReleases[0] : undefined)
  const hasInstalledPayload =
    !!snapshot?.payload.version &&
    ['installed', 'awaiting_redemption'].includes(snapshot.payload.state)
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
    request: MaintenanceRequest,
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
      className='max-w-3xl min-w-0 space-y-4'
    >
      <div className='flex flex-wrap items-start justify-between gap-3'>
        <div className='space-y-1'>
          <h2
            ref={heading}
            id={`${id}-title`}
            tabIndex={-1}
            className='text-base font-medium'
          >
            Gemini 维护
          </h2>
          <p className='max-w-prose text-sm text-muted-foreground'>
            检查宿主、修复运行环境，并管理受信签名版本。
          </p>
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

      <GeminiDefaultSearchCard onSaved={onDefaultGoogleSearchSaved} />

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
        unavailable.bootstrap_required ? (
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
            <HostStatus snapshot={snapshot} />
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
            <p className='max-w-prose text-sm text-muted-foreground'>
              安装沿用宿主机已配置的来源；首次安装使用随维护服务提供的受信版本。
            </p>
            {geminiBusy && !maintenanceBusy ? (
              <p role='status' className='text-sm text-muted-foreground'>
                请等待当前 Gemini 操作结束后再维护宿主。
              </p>
            ) : null}
            <div className='min-w-0 space-y-3 border-t pt-4'>
              <h3 className='text-sm font-medium'>签名版本管理</h3>
              {releases.length ? (
                <div className='min-w-0 space-y-2'>
                  <Label htmlFor={`${id}-release`}>更新目标版本</Label>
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
                      <SelectValue placeholder='选择签名版本' />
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
                  ? '受信版本目录为空，不能从目录更新。'
                  : !compatibleReleases.length
                    ? '目录没有与此宿主兼容的版本。'
                    : !release?.compatible
                      ? '请选择兼容版本后再更新。'
                      : '已选择兼容版本。'}{' '}
                仅更新 CLI
                需要已安装的原生组件。宿主会验证它们与目标签名清单一致后才执行变更。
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
                  ? `可回滚版本：${snapshot.rollback.version ?? '宿主未报告版本号'}。`
                  : '没有可回滚的上一版本。'}{' '}
                签名清单变更后可能需要重新兑换激活；回滚会恢复上一版本保存的激活记录。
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
                  <p>如果签名清单变更，可能需要重新兑换激活。</p>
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
                    强制更新（5–10s 排空后中断在途请求并无损恢复）
                  </Label>
                  <p className='text-xs text-muted-foreground'>
                    先在后台零中断完成下载、验签与暂存；切换前排空 5–10
                    秒，超时强制中断剩余在途请求并重启服务。未输出首字节的请求将在维护窗内自动等待重试，重启探活失败将自动原子回滚。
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
                  aria-label='强制更新（5–10s 排空后中断在途请求并无损恢复）'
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
