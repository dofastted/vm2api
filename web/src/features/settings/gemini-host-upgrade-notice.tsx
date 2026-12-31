import {
  useIsMutating,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { GEMINI_MAINTENANCE_SECTION_ID } from '@/lib/gemini-recovery'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { useGeminiBusy } from '@/features/import/gemini-operations'
import {
  geminiHostSyncBusy,
  geminiHostUpgradeHint,
  maintenanceQueryOptions,
  startMaintenance,
} from './gemini-maintenance'

const UNKNOWN_REASONS = {
  service:
    '这台机器装过 Google 宿主，但连不上宿主维护服务。请先在宿主机检查：systemctl status vm2api-gemini-maintenance.service，服务正常后刷新本页。',
  status:
    '没有读到宿主维护状态。请到「设置 › Google › 宿主」查看，服务正常后刷新本页。',
  version: '控制面没有给出宿主版本的检查结果。',
} as const

export function GeminiHostUpgradeNotice() {
  const qc = useQueryClient()
  const status = useQuery(maintenanceQueryOptions)
  const geminiBusy = useGeminiBusy()
  const statusKey = maintenanceQueryOptions.queryKey
  const mutationKey = [...statusKey, 'start']
  const startMutating = useIsMutating({ mutationKey }) > 0
  const syncHost = useMutation({
    mutationKey,
    mutationFn: () => startMaintenance({ action: 'sync_host' }),
    networkMode: 'always',
    retry: false,
    onSuccess: async (snapshot) => {
      await qc.cancelQueries({ queryKey: statusKey })
      qc.setQueryData(statusKey, snapshot)
      toast.success('已发起宿主脚本同步')
    },
    onError: (error: Error) => {
      void qc.invalidateQueries({ queryKey: statusKey })
      toast.error(error.message)
    },
  })
  const snapshot = status.data?.available ? status.data : undefined
  const running =
    snapshot?.job?.status === 'running' || geminiHostSyncBusy(snapshot)
  const syncDisabled =
    status.isError ||
    running ||
    syncHost.isPending ||
    startMutating ||
    geminiBusy
  const hint = geminiHostUpgradeHint(status.data, status.isError)
  if (!hint) return null

  const maintenanceLink = (
    <Button asChild type='button' size='sm' variant='outline'>
      <Link
        to='/settings/$tab'
        params={{ tab: 'google-host' }}
        hash={GEMINI_MAINTENANCE_SECTION_ID}
      >
        前往宿主维护
      </Link>
    </Button>
  )

  if (hint.kind === 'unknown') {
    return (
      <Alert>
        <AlertTitle>无法确认 Google 宿主是否需要更新</AlertTitle>
        <AlertDescription className='space-y-2'>
          <p>{UNKNOWN_REASONS[hint.reason]}</p>
          {hint.reason === 'status' ? <div>{maintenanceLink}</div> : null}
        </AlertDescription>
      </Alert>
    )
  }

  if (hint.kind === 'syncing') {
    return (
      <Alert>
        <AlertTitle>{hint.sync?.title ?? '正在同步宿主组件'}</AlertTitle>
        <AlertDescription>
          {hint.sync?.detail ?? '宿主维护服务正在切换到新版本，稍等片刻。'}
        </AlertDescription>
      </Alert>
    )
  }

  const { command, sync } = hint
  const canSync = sync?.canSync === true
  const copyButton = command ? (
    <Button
      type='button'
      size='sm'
      variant='outline'
      onClick={() =>
        void copyText(command).then((ok) =>
          ok ? toast.success('已复制') : toast.error('复制失败')
        )
      }
    >
      复制命令
    </Button>
  ) : null

  return (
    <Alert>
      <AlertTitle>
        {hint.kind === 'outdated'
          ? 'Google 宿主还没更新'
          : 'Google 宿主脚本有更新'}
      </AlertTitle>
      <AlertDescription className='space-y-2'>
        <p>
          面板升级只换控制面，这台机器的 Google 宿主仍是
          {hint.hostVersion ? ` v${hint.hostVersion}` : '旧版本'}。
          {hint.kind === 'outdated'
            ? '同步前不能安装、修复或更新 CRAGGemini。'
            : '不影响使用，可在方便时同步。'}
          {sync?.detail}
          {canSync
            ? '可直接点击下方按钮在线同步，或展开备用命令在宿主机手动执行。'
            : command
              ? '请在宿主机执行下面的命令：'
              : '没有读到安装目录，请前往宿主维护页查看或复制命令。'}
        </p>
        <div className='flex flex-wrap gap-2'>
          {canSync ? (
            <Button
              type='button'
              size='sm'
              disabled={syncDisabled}
              loading={syncHost.isPending}
              onClick={() => {
                if (!syncDisabled && !qc.isMutating({ mutationKey })) {
                  syncHost.mutate()
                }
              }}
            >
              立即同步宿主脚本
            </Button>
          ) : null}
          {!canSync && copyButton ? copyButton : null}
          {maintenanceLink}
        </div>
        {command ? (
          canSync ? (
            <details className='rounded-md border bg-muted/20 px-3 py-2 text-xs'>
              <summary className='cursor-pointer font-medium text-foreground'>
                查看手动同步命令（备用）
              </summary>
              <div className='mt-2 space-y-2'>
                <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
                  {command}
                </pre>
                {copyButton}
              </div>
            </details>
          ) : (
            <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
              {command}
            </pre>
          )
        ) : null}
      </AlertDescription>
    </Alert>
  )
}
