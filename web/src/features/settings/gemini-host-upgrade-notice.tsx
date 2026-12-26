import { useQuery } from '@tanstack/react-query'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import {
  geminiHostUpgradeHint,
  maintenanceQueryOptions,
} from './gemini-maintenance'

const UNKNOWN_REASONS = {
  service:
    '这台机器装过 Google 宿主，但连不上宿主维护服务。请先在宿主机检查：systemctl status vm2api-gemini-maintenance.service，服务正常后刷新本页。',
  status:
    '没有读到宿主维护状态。请到「设置 › Google › 宿主」查看，服务正常后刷新本页。',
  version: '控制面没有给出宿主版本的检查结果。',
} as const

/** Shown with a finished panel upgrade: it replaces the image, not the host. */
export function GeminiHostUpgradeNotice() {
  const status = useQuery(maintenanceQueryOptions)
  const hint = geminiHostUpgradeHint(status.data, status.isError)
  if (!hint) return null

  if (hint.kind === 'unknown') {
    return (
      <Alert>
        <AlertTitle>无法确认 Google 宿主是否需要更新</AlertTitle>
        <AlertDescription>{UNKNOWN_REASONS[hint.reason]}</AlertDescription>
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
  return (
    <Alert>
      <AlertTitle>
        {hint.kind === 'outdated'
          ? 'Google 宿主还没更新'
          : 'Google 宿主脚本有更新'}
      </AlertTitle>
      <AlertDescription className='space-y-1.5'>
        <p>
          面板升级只换控制面，这台机器的 Google 宿主仍是
          {hint.hostVersion ? ` v${hint.hostVersion}` : '旧版本'}。
          {hint.kind === 'outdated'
            ? '同步前不能安装、修复或更新 CRAGGemini。'
            : '不影响使用，可在方便时同步。'}
          {sync?.detail}
          {command
            ? '请在宿主机执行下面的命令：'
            : '没有读到安装目录，请到「设置 › Google › 宿主」复制命令。'}
        </p>
        {command ? (
          <>
            <pre className='rounded-md border bg-muted/40 p-3 text-xs [overflow-wrap:anywhere] whitespace-pre-wrap'>
              {command}
            </pre>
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
          </>
        ) : null}
      </AlertDescription>
    </Alert>
  )
}
