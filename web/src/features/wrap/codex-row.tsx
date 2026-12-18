import { Fragment, useState, type ReactNode } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import { RefreshCw, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'

const endpoint = '/api/panel/kernels/codex'
type Status = {
  versions: Record<string, string>
  supported: boolean
  active: string | null
  bundle: string | null
  previous: string | null
  running: string | null
  abi: number | null
  busy: boolean
}
type Release = { version: string; sha256: string }
type Choice = { expected: string; release?: Release }

function MoreDotsIcon() {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-ellipsis size-4'
    >
      <circle cx='12' cy='12' r='1' />
      <circle cx='19' cy='12' r='1' />
      <circle cx='5' cy='12' r='1' />
    </svg>
  )
}

export type OverflowAction = {
  key: string
  label: string
  icon?: ReactNode
  disabled?: boolean
  danger?: boolean
  onSelect: () => void
}

export function KernelOverflowMenu({
  ariaLabel,
  tip,
  disabled,
  size = 'sm',
  className,
  items,
}: {
  ariaLabel: string
  tip: string
  disabled?: boolean
  size?: 'sm' | 'icon'
  className?: string
  items: OverflowAction[]
}) {
  return (
    <DropdownMenu>
      <Tooltip>
        <TooltipTrigger asChild>
          <DropdownMenuTrigger asChild>
            <Button
              size={size}
              variant='outline'
              className={className}
              disabled={disabled}
              aria-label={ariaLabel}
            >
              <MoreDotsIcon />
            </Button>
          </DropdownMenuTrigger>
        </TooltipTrigger>
        <TooltipContent>{tip}</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align='end'>
        {items.map((item, idx) => (
          <Fragment key={item.key}>
            {item.danger && idx > 0 ? <DropdownMenuSeparator /> : null}
            <DropdownMenuItem
              variant={item.danger ? 'destructive' : 'default'}
              disabled={item.disabled}
              onSelect={item.onSelect}
            >
              {item.icon}
              {item.label}
            </DropdownMenuItem>
          </Fragment>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

export function VersionSelectNotices({
  fetching,
  error,
  empty,
}: {
  fetching: boolean
  error: boolean
  empty: boolean
}) {
  return (
    <>
      {fetching ? (
        <div
          role='status'
          className='px-2 py-1.5 text-sm text-muted-foreground'
        >
          正在读取历史版本…
        </div>
      ) : null}
      {error ? (
        <div
          role='status'
          className='px-2 py-1.5 text-sm text-muted-foreground'
        >
          历史版本暂不可用，重开菜单可重试
        </div>
      ) : null}
      {empty ? (
        <div className='px-2 py-1.5 text-sm text-muted-foreground'>
          暂无可选版本
        </div>
      ) : null}
    </>
  )
}

export function CodexKernelRow({ parentBusy }: { parentBusy: boolean }) {
  const [choice, setChoice] = useState<Choice>()
  const status = useQuery({
    queryKey: ['panel', 'codex-kernel'],
    queryFn: () => api<Status>(endpoint),
    refetchInterval: 15000,
  })
  const { data } = status
  const versions = useQuery({
    queryKey: ['panel', 'codex-kernel-releases', data?.active],
    queryFn: () => api<{ releases: Release[] }>(endpoint + '?check=1'),
    enabled: false,
    retry: false,
  })
  const change = useMutation({
    mutationFn: ({ expected, release }: Choice) =>
      api<Status>(endpoint, {
        method: 'POST',
        body: JSON.stringify({
          action: release ? 'install' : 'rollback',
          sha256: release?.sha256,
          expected,
        }),
      }),
    onSuccess: () => {
      toast.success('已保存选择，共享内核将在空闲后按需切换')
      setChoice(undefined)
    },
    onError: (error) => toast.error(error.message),
    onSettled: () => {
      void status.refetch()
    },
  })
  const disabled =
    parentBusy || data?.busy || change.isPending || versions.isFetching
  const active = data?.active
  const label = (id: string) =>
    (id === data?.bundle ? '随包版 ' : '') +
    (data?.versions[id] ?? id.slice(0, 10))
  const releases = versions.data?.releases ?? []
  const canRollback = Boolean(data && (data.previous || active !== data.bundle))
  const totalActions = 1 + releases.length + (canRollback ? 1 : 0)
  const overflow = totalActions > 3
  const inlineReleases = overflow ? releases.slice(0, 1) : releases
  const extraReleases = overflow ? releases.slice(1) : []
  const openChoice = (next: Choice) => {
    change.reset()
    setChoice(next)
  }
  return (
    <div className='grid gap-3 p-4 sm:px-5 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-center'>
      <div className='space-y-1'>
        <h3 className='font-semibold'>Codex 共享内核</h3>
        <p className='text-sm text-muted-foreground'>
          {status.isPending ? (
            '正在读取内核信息…'
          ) : status.isError ? (
            '读取内核信息失败'
          ) : !data?.supported || !active ? (
            '独立更新需要 Linux x64、共享模式和默认内核路径。'
          ) : (
            <>
              已选择 {label(active)} ·{' '}
              {data.running ? `运行中 ${label(data.running)}` : '等待按需启动'}
              {data.running && data.running !== active && ' · 等待空闲切换'}
            </>
          )}
        </p>
        {versions.isError && <p role='alert'>{versions.error.message}</p>}
        {versions.isSuccess && !versions.data.releases.length && (
          <p className='text-sm'>当前应用暂无其他兼容版本。</p>
        )}
      </div>
      {active && data.supported && (
        <div className='flex flex-wrap gap-2'>
          <Button
            size='sm'
            variant='outline'
            loading={versions.isFetching}
            disabled={disabled}
            onClick={() => void versions.refetch()}
          >
            <RefreshCw aria-hidden='true' />
            检查更新
          </Button>
          {inlineReleases.map((release, idx) => (
            <Button
              key={release.sha256}
              size='sm'
              variant={idx === 0 ? 'default' : 'outline'}
              disabled={disabled}
              onClick={() => openChoice({ expected: active, release })}
            >
              安装 {release.version}
            </Button>
          ))}
          {!overflow && canRollback ? (
            <Button
              size='sm'
              variant='destructive-outline'
              disabled={disabled}
              onClick={() => openChoice({ expected: active })}
            >
              <RotateCcw aria-hidden='true' />
              回退到 {label(data.previous ?? data.bundle!)}
            </Button>
          ) : null}
          {overflow ? (
            <KernelOverflowMenu
              ariaLabel='更多 Codex 版本操作'
              tip='更多版本与回退操作'
              disabled={disabled}
              items={[
                ...extraReleases.map((release) => ({
                  key: release.sha256,
                  label: `安装 ${release.version}`,
                  onSelect: () => openChoice({ expected: active, release }),
                })),
                ...(canRollback
                  ? [
                      {
                        key: 'rollback',
                        label: `回退到 ${label(data.previous ?? data.bundle!)}`,
                        icon: <RotateCcw aria-hidden='true' />,
                        danger: true,
                        onSelect: () => openChoice({ expected: active }),
                      },
                    ]
                  : []),
              ]}
            />
          ) : null}
        </div>
      )}
      <ConfirmDialog
        open={!!choice}
        onOpenChange={(open) => {
          if (!open && !change.isPending) {
            setChoice(undefined)
            change.reset()
          }
        }}
        title={
          choice?.release
            ? `安装 Codex 内核 ${choice.release.version}？`
            : '回退 Codex 内核？'
        }
        desc='仅影响本机共享内核。已有请求结束后按需切换。手动设置的 UA 和模型目录保持不变。'
        confirmText={
          choice?.release
            ? `安装 ${choice.release.version}`
            : '确认回退 Codex 内核'
        }
        cancelBtnText='取消'
        isLoading={change.isPending}
        disabled={disabled}
        handleConfirm={() => choice && change.mutate(choice)}
      >
        {change.isError ? (
          <p role='alert' className='text-sm text-destructive'>
            {change.error.message}
          </p>
        ) : null}
      </ConfirmDialog>
    </div>
  )
}
