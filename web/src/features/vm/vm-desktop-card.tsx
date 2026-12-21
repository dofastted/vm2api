import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { type NoVncHandle, NoVncViewer } from '@/components/novnc-viewer-lazy'
import { useVmWrite } from './use-vm-write'

type DesktopStatus = {
  enabled: boolean
  supported: boolean
  state: 'running' | 'stale' | 'absent' | 'unsupported'
  reason?: string
  image: string
  container?: string
}

const UNSUPPORTED_TEXT: Record<string, string> = {
  no_container: 'Codex 槽位没有槽容器，不支持浏览器桌面。',
  kvm_unsupported: 'KVM 槽位暂不支持浏览器桌面。',
  native_node_unsupported: 'macOS 原生节点上的槽位不支持浏览器桌面。',
}

const STATE_TEXT: Record<DesktopStatus['state'], string> = {
  running: '运行中',
  stale: '待同步（槽位重启后会在打开时自动重连网络）',
  absent: '未运行',
  unsupported: '不支持',
}

/**
 * Browser desktop that shares this slot's egress. Admin-only (server ACL);
 * the companion container is started on slot start when enabled.
 */
export function VmDesktopCard({
  vm,
  active,
  onPendingChange,
}: {
  onPendingChange?: (pending: boolean) => void
  vm: Vm
  /**
   * 「桌面」页签当前是否选中。页签改为 forceMount 保活连接后本卡片在任意
   * 详情页都已挂载，没有这个闸门状态轮询会在从未打开桌面的页面上常驻。
   */
  active: boolean
}) {
  const id = vm.id
  const root = `/api/panel/vms/${encodeURIComponent(id)}`
  const qc = useQueryClient()
  const [open, setOpen] = useState(false)
  const [viewerPhase, setViewerPhase] = useState<
    'connecting' | 'open' | 'closed' | 'error'
  >('connecting')
  const [fullscreen, setFullscreen] = useState(false)
  const [clip, setClip] = useState('')
  const [remoteClip, setRemoteClip] = useState('')
  const frameRef = useRef<HTMLDivElement>(null)
  const toolbarInputRef = useRef<HTMLInputElement>(null)
  const viewer = useRef<NoVncHandle | null>(null)
  const pendingEscapeRef = useRef(false)

  const desktopKey = ['panel', 'vm', id, 'desktop'] as const

  const status = useQuery({
    queryKey: desktopKey,
    queryFn: () =>
      api<DesktopStatus>(`/api/panel/vms/${encodeURIComponent(id)}/desktop`),
    enabled: active,
    // 打开 noVNC 后状态不再轮询（连接本身即活性信号）；页签未选中时不请求也不轮询。
    refetchInterval: active && !open ? 15_000 : false,
  })
  const toggle = useVmWrite(
    id,
    (enabled: boolean) => (enabled ? '启用桌面' : '停用桌面'),
    {
      mutationFn: (enabled: boolean) =>
        api<{ enabled: boolean; state: string }>(`${root}/desktop`, {
          method: 'POST',
          body: JSON.stringify({ enabled }),
        }),
      onSuccess: (r) => {
        if (!r.enabled) setOpen(false)
        if (r.state === 'pending_slot_start')
          toast.info('已启用，槽位启动后自动拉起桌面')
        void qc.invalidateQueries({ queryKey: desktopKey })
      },
      onError: (e) => toast.error(e instanceof Error ? e.message : String(e)),
    }
  )

  useEffect(() => {
    if (!toggle.isPending || !onPendingChange) return
    onPendingChange(true)
    return () => onPendingChange(false)
  }, [toggle.isPending, onPendingChange])

  const s = status.data
  if (status.isError || (s && !s.supported)) {
    const text = status.isError
      ? `读取桌面状态失败：${status.error instanceof Error ? status.error.message : String(status.error)}`
      : UNSUPPORTED_TEXT[s?.reason || ''] || '当前槽位不支持浏览器桌面。'
    return <p className='text-sm text-muted-foreground'>{text}</p>
  }

  const goFullscreen = () => {
    const el = frameRef.current
    if (!el) return
    const sync = () => {
      setFullscreen(document.fullscreenElement === el)
      if (document.fullscreenElement !== el)
        el.removeEventListener('fullscreenchange', sync)
    }
    el.addEventListener('fullscreenchange', sync)
    void el.requestFullscreen?.()?.catch(() => {
      el.removeEventListener('fullscreenchange', sync)
      toast.error('进入全屏失败')
    })
  }

  return (
    <Card className='min-w-0 overflow-hidden'>
      <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0 pb-2'>
        <CardTitle className='text-sm'>浏览器桌面</CardTitle>
        <div className='flex items-center gap-2 text-xs text-muted-foreground'>
          <span>{s ? (s.enabled ? STATE_TEXT[s.state] : '未启用') : '…'}</span>
          <Switch
            aria-label='浏览器桌面'
            checked={!!s?.enabled}
            disabled={!s || toggle.isPending}
            onCheckedChange={(v) => toggle.mutate(v)}
          />
        </div>
      </CardHeader>
      <CardContent
        className='space-y-3 pt-0'
        onKeyDownCapture={(e) => {
          if (e.ctrlKey && e.altKey && e.shiftKey && e.code === 'KeyF') {
            e.preventDefault()
            e.stopPropagation()
            pendingEscapeRef.current = true
          } else if (pendingEscapeRef.current && e.key.length === 1) {
            pendingEscapeRef.current = false
          }
        }}
        onKeyUpCapture={(e) => {
          if (!pendingEscapeRef.current) return
          if (e.code === 'KeyF') {
            e.preventDefault()
            e.stopPropagation()
          }
          if (!e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) {
            pendingEscapeRef.current = false
            queueMicrotask(() => toolbarInputRef.current?.focus())
          }
        }}
      >
        {open ? (
          <>
            <div
              ref={frameRef}
              className={
                fullscreen
                  ? 'h-screen w-screen overflow-hidden'
                  : 'h-[60dvh] min-h-[300px] max-w-full min-w-0 overflow-hidden sm:h-[calc(100vh-280px)] sm:min-h-[480px]'
              }
            >
              <NoVncViewer
                ticketPath={`${root}/desktop-ticket`}
                socketPath={`${root}/desktop/ws`}
                active={active}
                handleRef={viewer}
                onPhase={(p) => {
                  setViewerPhase(p)
                  if (p === 'open')
                    void qc.invalidateQueries({ queryKey: desktopKey })
                }}
                onClipboard={setRemoteClip}
              />
            </div>
            <div className='flex flex-wrap items-center gap-2'>
              <Input
                ref={toolbarInputRef}
                aria-label='桌面剪贴板输入'
                className='h-8 w-full sm:max-w-xs'
                placeholder='粘贴发送到桌面（长文本兜底）'
                value={clip}
                onChange={(e) => setClip(e.target.value)}
              />
              <Button
                size='sm'
                variant='outline'
                disabled={!clip || viewerPhase !== 'open'}
                onClick={() => {
                  const outcome = viewer.current?.paste(clip) ?? false
                  if (!outcome) {
                    toast.error('桌面尚未连接，请连接后再发送')
                    return
                  }
                  setClip('')
                  if (outcome === 'sent') toast.success('已发送到桌面')
                }}
              >
                发送到桌面
              </Button>
              <Button
                size='sm'
                variant='outline'
                disabled={!remoteClip}
                title={remoteClip}
                onClick={() =>
                  void copyText(remoteClip).then((ok) =>
                    ok
                      ? toast.success('已复制到本机剪贴板')
                      : toast.error('复制失败，请手动复制预览内容')
                  )
                }
              >
                带回桌面剪贴板
              </Button>
              <span
                className='max-w-[16rem] truncate text-xs text-muted-foreground'
                title={remoteClip}
              >
                桌面剪贴板：{remoteClip || '（空）'}
              </span>
              <Button size='sm' variant='outline' onClick={goFullscreen}>
                全屏
              </Button>
              <Button
                size='sm'
                variant='ghost'
                onClick={() => {
                  setOpen(false)
                  setViewerPhase('closed')
                }}
              >
                关闭
              </Button>
            </div>
            <p className='text-xs text-muted-foreground'>
              支持 Command/Ctrl+C、V 双向剪贴板及 Command+=/- 缩放；按
              Ctrl+Alt+Shift+F 移出焦点到工具栏（Tab 仍发往远端），全屏按 Esc
              退出。
            </p>
          </>
        ) : (
          <div className='flex flex-wrap items-center gap-3'>
            <Button
              size='sm'
              variant='outline'
              disabled={!s?.enabled}
              onClick={() => {
                setViewerPhase('connecting')
                setOpen(true)
              }}
            >
              打开桌面
            </Button>
            <span className='text-xs text-muted-foreground'>
              独立桌面容器与本槽共享网络，浏览器流量走本槽出口；浏览器资料随槽位保留，删除/重置槽位时清除。
            </span>
          </div>
        )}
      </CardContent>
    </Card>
  )
}
