import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { RefreshCw } from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  clientReleasesQueryOptions,
  refreshClientReleases,
  type ClientReleaseChannelStatus,
} from './queries'

function formatChannelSummary(
  channel: ClientReleaseChannelStatus,
  kind: 'cli' | 'desktop'
): string {
  const parts: string[] = []
  if (channel.latest) {
    parts.push(channel.latest)
  } else {
    parts.push('尚未拉取')
  }
  if (channel.source) parts.push(`来源 ${channel.source}`)
  if (channel.in_grace_window && channel.effective_required) {
    parts.push(`宽限期放行 ≥ ${channel.effective_required}`)
  } else if (
    channel.effective_required &&
    channel.effective_required !== channel.latest
  ) {
    parts.push(`当前要求 ≥ ${channel.effective_required}`)
  }
  if (kind === 'cli' && channel.embedded_floor) {
    parts.push(`内嵌下限 ≥ ${channel.embedded_floor}`)
  }
  if (kind === 'desktop' && channel.embedded_cli_floor) {
    parts.push(`无头内嵌 CLI ≥ ${channel.embedded_cli_floor}`)
  }
  if (channel.last_error) {
    parts.push(`最近拉取失败：${channel.last_error}`)
  }
  return parts.join(' · ')
}

/** 只读 + 手动刷新：显示后端缓存的官方 Claude CLI / Desktop 最新 release 状态。 */
export function ClientReleasesReference() {
  const queryClient = useQueryClient()
  const query = useQuery(clientReleasesQueryOptions())
  const refreshMutation = useMutation({
    mutationFn: refreshClientReleases,
    onSuccess: (data) => {
      queryClient.setQueryData(clientReleasesQueryOptions().queryKey, data)
    },
  })

  const data = query.data
  if (query.error && !data) {
    return (
      <p role='alert' className='set-error'>
        没有读到：{query.error.message}
      </p>
    )
  }
  if (!data) return <p className='set-hint'>正在读取…</p>

  const fetchedAt =
    data.claude_cli.fetched_at || data.claude_desktop.fetched_at || '尚未拉取'
  const rows: [string, string][] = [
    ['Claude CLI 最新', formatChannelSummary(data.claude_cli, 'cli')],
    [
      'Claude Desktop 最新',
      formatChannelSummary(data.claude_desktop, 'desktop'),
    ],
    ['上次检查时间', fetchedAt],
  ]

  return (
    <div className='space-y-2'>
      <div className='flex items-center justify-between gap-2'>
        <span className='set-hint'>
          后台定时拉取官方发布源（请求热路径只读内存缓存，上游不可达时
          fail-open）。
        </span>
        <Button
          type='button'
          variant='outline'
          size='sm'
          disabled={refreshMutation.isPending}
          onClick={() => refreshMutation.mutate()}
        >
          <RefreshCw
            className={`mr-1.5 size-3.5 ${refreshMutation.isPending ? 'animate-spin' : ''}`}
          />
          {refreshMutation.isPending ? '刷新中' : '立即刷新'}
        </Button>
      </div>
      {refreshMutation.error ? (
        <p role='alert' className='set-error'>
          刷新失败：{refreshMutation.error.message}
        </p>
      ) : null}
      <dl className='set-facts'>
        {rows.map(([label, value]) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd>{value}</dd>
          </div>
        ))}
      </dl>
    </div>
  )
}
