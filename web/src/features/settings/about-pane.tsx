import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowUpCircle, Copy, ExternalLink, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { ApiError, api, isApiError } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  changelogQueryOptions,
  fetchVersionStatus,
  versionQueryOptions,
  type ChangelogEntry,
  type ReleaseStatus,
} from '@/features/settings/queries'

const DEFAULT_UPGRADE_COMMAND =
  'curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade'

// How long a failing version poll still counts as "the control plane is restarting" during an in-panel upgrade.
const UPGRADE_RESTART_GRACE_MS = 5 * 60 * 1000

export function AboutPane() {
  const qc = useQueryClient()
  const [upgradeTarget, setUpgradeTarget] = useState<string | null>(null)
  const version = useQuery({
    ...versionQueryOptions(),
    refetchInterval: (query) =>
      upgradeTarget || query.state.data?.upgrade?.state === 'running'
        ? 2000
        : false,
    refetchIntervalInBackground: false,
  })
  const changelog = useQuery(changelogQueryOptions())
  const [confirmOpen, setConfirmOpen] = useState(false)
  const data = version.data
  const updateRunning = !!upgradeTarget || data?.upgrade?.state === 'running'
  // A 502 / dropped connection while the control plane restarts is expected, but only for a while: `upgradeTarget`
  // is cleared only when the backend answers again, so a control plane that never comes back would otherwise be
  // shown as "restarting" forever. `dataUpdatedAt` stays at the last successful poll for the whole error streak.
  const restartingDuringUpgrade =
    updateRunning &&
    version.isError &&
    Date.now() - version.dataUpdatedAt < UPGRADE_RESTART_GRACE_MS
  const checkFailed =
    (version.isError && !restartingDuringUpgrade) ||
    !!data?.source_error ||
    data?.check_status === 'failed'

  useEffect(() => {
    if (!upgradeTarget) return
    if (data?.upgrade?.target !== upgradeTarget) return
    if (data.upgrade.state === 'failed') {
      setUpgradeTarget(null)
      toast.error('升级失败，后端未完成验证，请检查更新日志')
    } else if (
      data.upgrade.state === 'succeeded' &&
      data.current_tag === upgradeTarget
    ) {
      setUpgradeTarget(null)
      window.location.reload()
    }
  }, [data, upgradeTarget])

  const checkUpdate = useMutation({
    mutationFn: () => fetchVersionStatus({ refresh: true }),
    onSuccess: (payload) => {
      qc.setQueryData(versionQueryOptions().queryKey, payload)
    },
    onError: (error: Error) => {
      toast.error(error.message)
    },
  })

  const upgrade = useMutation({
    mutationFn: () =>
      api<ReleaseStatus>('/api/panel/update', {
        method: 'POST',
        body: JSON.stringify({
          confirm: true,
          version: data?.latest_tag,
        }),
      }),
    onSuccess: async (payload) => {
      setConfirmOpen(false)
      if (payload?.message === 'already_latest') {
        toast.success(`已是最新 ${payload.current_tag}`)
        return
      }
      if (payload?.started) {
        setUpgradeTarget(payload.target || payload.latest_tag)
        qc.setQueryData(versionQueryOptions().queryKey, payload)
        toast.info(`正在升级到 ${payload.target || payload.latest_tag}`)
      }
    },
    onError: (error: Error) => {
      setConfirmOpen(false)
      if (
        isApiError(error) &&
        (error.code === 'host_upgrade_required' ||
          error.code === 'pg_migration_required')
      ) {
        const command =
          (error.data as { command?: string } | undefined)?.command ||
          data?.migrate_pg_command ||
          data?.upgrade_command
        toast.error(error.message)
        if (command) {
          copyText(command)
            .then(() => toast.success('已复制宿主机命令'))
            .catch(() => undefined)
        }
        return
      }
      if (
        error instanceof TypeError ||
        /failed to fetch|network|load failed/i.test(error.message)
      ) {
        toast.info('连接中断，正在检查后端更新状态')
        void qc.invalidateQueries({ queryKey: versionQueryOptions().queryKey })
        return
      }
      toast.error(error.message)
    },
  })

  const rawEntries =
    data?.changelog && data.changelog.length > 0
      ? data.changelog
      : changelog.data?.entries?.filter(
          (entry) => entry.version !== 'unreleased'
        ) || []
  const entries = data?.update_available ? rawEntries : rawEntries.slice(0, 8)

  return (
    <div className='space-y-3'>
      <Card>
        <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0'>
          <CardTitle>版本</CardTitle>
          <Button
            size='sm'
            variant='outline'
            disabled={checkUpdate.isPending}
            onClick={() => checkUpdate.mutate()}
            loading={version.isFetching || checkUpdate.isPending}
          >
            <RefreshCw />
            检查更新
          </Button>
        </CardHeader>
        <CardContent className='space-y-3'>
          {version.isError && !restartingDuringUpgrade ? (
            <Alert variant='destructive'>
              <AlertTitle>检查失败</AlertTitle>
              <AlertDescription>
                {version.error instanceof ApiError
                  ? version.error.message
                  : '无法读取版本'}
              </AlertDescription>
            </Alert>
          ) : null}
          <dl className='grid gap-2 text-sm sm:grid-cols-2'>
            <div>
              <dt className='text-muted-foreground'>当前</dt>
              <dd className='font-mono'>{data?.current_tag || '—'}</dd>
            </div>
            <div>
              <dt className='text-muted-foreground'>GitHub 最新</dt>
              <dd className='flex items-center gap-2 font-mono'>
                {checkFailed ? '—' : data?.latest_tag || '—'}
                {checkFailed ? (
                  <Badge variant='destructive'>检查失败</Badge>
                ) : data?.update_available ? (
                  <Badge>有更新</Badge>
                ) : data?.update_available === false ? (
                  <Badge variant='secondary'>已是最新</Badge>
                ) : null}
              </dd>
            </div>
          </dl>
          {data?.source_error ? (
            <p className='text-sm text-muted-foreground'>
              GitHub 不可达（{data.source_error}）。仍可复制宿主机命令。
            </p>
          ) : null}
          {updateRunning ? (
            <Alert>
              <AlertTitle>
                正在更新到 {upgradeTarget || data?.upgrade?.target}
              </AlertTitle>
              <AlertDescription>
                {restartingDuringUpgrade
                  ? '控制面正在重启（期间出现 502 或连接中断属正常现象），正在自动重连并等待版本验证，请勿关闭页面。'
                  : '等待后端重启和版本验证。重启期间面板短暂断开或出现 502 属正常现象，请勿关闭页面或重复发起。'}
              </AlertDescription>
            </Alert>
          ) : data?.upgrade?.state === 'failed' ? (
            <Alert variant='destructive'>
              <AlertTitle>
                更新失败
                {data.upgrade.target ? `（${data.upgrade.target}）` : ''}
              </AlertTitle>
              <AlertDescription className='space-y-1.5'>
                <p>
                  常见原因：新版本刚发布时 GHCR
                  镜像尚在构建（请等待几分钟后重试），或该版本变更了{' '}
                  <code className='font-mono text-xs'>docker-compose.yml</code>{' '}
                  服务拓扑（镜像安装的面板升级不会更新 Compose
                  文件，请改用下方宿主机一键命令）。
                </p>
                {data.upgrade.log_command ? (
                  <p>
                    排查日志：
                    <code className='font-mono text-xs'>
                      {data.upgrade.log_command}
                    </code>
                  </p>
                ) : null}
              </AlertDescription>
            </Alert>
          ) : null}
          {data?.pg_migration_required ? (
            <Alert variant='destructive'>
              <AlertTitle>
                升级到{' '}
                {data.latest_tag || `v${data.pg_only_min_version || '2.0.0'}`}{' '}
                需要先迁移至 PostgreSQL 18 + Redis 8
              </AlertTitle>
              <AlertDescription className='space-y-2'>
                <p>
                  当前控制面运行在 SQLite。请在宿主机执行下方一键命令选择迁移到
                  PostgreSQL 18 + Redis 8，或保持锁定在最终 SQLite 兼容版（
                  {data.sqlite_last_tag || 'v1.5.160'}）。
                </p>
                {data.migrate_pg_command ? (
                  <pre className='overflow-x-auto rounded-md bg-muted px-2.5 py-1.5 font-mono text-xs text-foreground'>
                    {data.migrate_pg_command}
                  </pre>
                ) : null}
                {data.keep_sqlite_command ? (
                  <pre className='overflow-x-auto rounded-md bg-muted px-2.5 py-1.5 font-mono text-xs text-foreground'>
                    {data.keep_sqlite_command}
                  </pre>
                ) : null}
              </AlertDescription>
            </Alert>
          ) : null}
          {data?.needs_wrap_cli_sync ? (
            <Alert>
              <AlertTitle>需要重装槽内 kernel</AlertTitle>
              <AlertDescription>
                此跨度 changelog 提到内核同步（兼容
                API：/api/panel/wrap-cli/sync）。控制面升完后到内核页重装
                kernel，或给 install.sh 加 --sync-wrap。
              </AlertDescription>
            </Alert>
          ) : null}
          {data?.html_url ? (
            <a
              href={data.html_url}
              target='_blank'
              rel='noreferrer'
              className='inline-flex items-center gap-1 text-sm text-primary hover:underline'
            >
              GitHub Release
              <span className='sr-only'>（在新标签页打开）</span>
              <ExternalLink className='size-3.5' aria-hidden='true' />
            </a>
          ) : null}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>一键更新</CardTitle>
        </CardHeader>
        <CardContent className='space-y-3'>
          <p className='text-sm text-muted-foreground'>
            在宿主机执行。保留 .env / vms / data。本地槽同步 kernel 与
            CLI；集群槽按同一份 kernel、cli-node 与 kin-worker / kin-egress
            重建镜像并换容器，不改凭证和指纹。
          </p>
          <pre className='overflow-x-auto rounded-md bg-muted px-3 py-2 font-mono text-xs'>
            {data?.upgrade_command || DEFAULT_UPGRADE_COMMAND}
          </pre>
          <div className='flex flex-wrap gap-2'>
            <Button
              size='sm'
              variant='outline'
              onClick={async () => {
                const command = data?.upgrade_command || DEFAULT_UPGRADE_COMMAND
                const ok = await copyText(command)
                if (ok) toast.success('已复制')
                else toast.error('复制失败')
              }}
            >
              <Copy aria-hidden='true' />
              复制命令
            </Button>
            <Button
              size='sm'
              disabled={
                checkFailed ||
                !data?.update_available ||
                Boolean(data?.pg_migration_required) ||
                upgrade.isPending ||
                updateRunning
              }
              onClick={() => setConfirmOpen(true)}
            >
              <ArrowUpCircle />
              从面板发起
            </Button>
          </div>
          <p className='text-xs text-muted-foreground'>
            提示：镜像安装下「从面板发起」仅替换控制面镜像，不更新{' '}
            <code className='font-mono'>docker-compose.yml</code>
            ，重启期间短暂 502
            属正常现象。若刚发版镜像尚未就绪或跨版本新增了依赖服务，请在宿主机执行上方一键命令。
          </p>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Changelog</CardTitle>
        </CardHeader>
        <CardContent className='space-y-4'>
          {entries.length === 0 ? (
            changelog.isError ? (
              <p role='alert' className='text-sm text-destructive'>
                无法读取 Changelog：
                {changelog.error instanceof Error
                  ? changelog.error.message
                  : '请稍后重试'}
              </p>
            ) : (
              <p className='text-sm text-muted-foreground'>
                {changelog.isLoading
                  ? '读取 Changelog…'
                  : '没有比当前版本更新的条目。'}
              </p>
            )
          ) : (
            entries.map((entry) => (
              <ChangelogBlock key={entry.heading} entry={entry} />
            ))
          )}
        </CardContent>
      </Card>

      <ConfirmDialog
        open={confirmOpen}
        onOpenChange={setConfirmOpen}
        title={`升级到 ${data?.latest_tag || ''}？`}
        desc='会更新并重启控制面，期间面板会短暂断开或出现 502（属正常现象），完成后自动刷新。镜像安装仅替换控制面镜像、不更新 docker-compose.yml；保留槽位、配置和数据。'
        confirmText='开始升级'
        cancelBtnText='取消'
        destructive
        isLoading={upgrade.isPending}
        handleConfirm={() => upgrade.mutate()}
      />
    </div>
  )
}

function ChangelogBlock({ entry }: { entry: ChangelogEntry }) {
  return (
    <article className='space-y-1.5 wrap-anywhere'>
      <div className='flex flex-wrap items-baseline gap-2'>
        <h3 className='font-medium'>
          {entry.tag || entry.version}
          {entry.date ? (
            <span className='ms-2 text-sm font-normal text-muted-foreground'>
              {entry.date}
            </span>
          ) : null}
        </h3>
        {entry.needs_wrap_cli_sync ? (
          <Badge variant='outline'>需要同步 kernel</Badge>
        ) : null}
      </div>
      {entry.title ? (
        <p className='text-sm text-muted-foreground'>{entry.title}</p>
      ) : null}
      {entry.bullets.length > 0 ? (
        <ul className='list-disc space-y-1 ps-5 text-sm'>
          {entry.bullets.map((item) => (
            <li key={item}>{item}</li>
          ))}
        </ul>
      ) : null}
    </article>
  )
}
