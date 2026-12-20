import { useEffect, useId, useRef, useState, type RefObject } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Textarea } from '@/components/ui/textarea'
import { meQueryOptions } from '@/features/auth/queries'
import { fetchGeminiPackage } from '@/features/import/gemini-operations'
import { vmQueryOptions } from '@/features/vm/queries'
import { PackageFacts } from '@/features/vm/vm-package-view'
import { restoreDialogFocus } from './dialog-focus'

function packageFilename(id: string, kind: 'vm' | 'gemini' = 'vm') {
  const d = new Date()
  const p = (n: number) => String(n).padStart(2, '0')
  const stamp = `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`
  const prefix = kind === 'gemini' ? 'gemini-package' : 'vm-package'
  return `${prefix}-${id || 'slot'}-${stamp}.json`
}

function downloadJson(name: string, text: string) {
  const url = URL.createObjectURL(
    new Blob([text], { type: 'application/json' })
  )
  const a = document.createElement('a')
  a.href = url
  a.download = name
  a.click()
  URL.revokeObjectURL(url)
}

export function VmPackageButton({
  vmId,
  className,
}: {
  vmId: string
  className?: string
}) {
  const me = useQuery(meQueryOptions())
  const [open, setOpen] = useState(false)
  if (me.data?.role !== 'admin') return null
  return (
    <>
      <Button
        size='sm'
        variant='outline'
        className={className}
        onClick={() => setOpen(true)}
      >
        完整虚拟机信息
      </Button>
      {open ? (
        <VmPackageDialog vmId={vmId} open={open} onOpenChange={setOpen} />
      ) : null}
    </>
  )
}

export function VmPackageDialog({
  vmId,
  kind = 'vm',
  open,
  onOpenChange,
  returnFocusRef,
}: {
  vmId: string
  kind?: 'vm' | 'gemini'
  open: boolean
  onOpenChange: (v: boolean) => void
  returnFocusRef?: RefObject<HTMLElement | null>
}) {
  const isGemini = kind === 'gemini'
  const qc = useQueryClient()
  const fileRef = useRef<HTMLInputElement>(null)
  const errorId = useId()
  const [text, setText] = useState('')
  const [parseError, setParseError] = useState('')
  const queryKey = [
    'panel',
    isGemini ? 'gemini-package' : 'vm-package',
    vmId,
  ] as const
  const pack = useQuery({
    queryKey,
    queryFn: () =>
      isGemini
        ? fetchGeminiPackage(vmId)
        : api<Record<string, unknown>>(
            `/api/panel/vms/${encodeURIComponent(vmId)}/package`,
            { cache: 'no-store' }
          ),
    enabled: open && Boolean(vmId),
    gcTime: 0,
  })

  useEffect(() => {
    if (!open || !pack.data) return
    setText(JSON.stringify(pack.data, null, 2))
  }, [open, pack.data])

  const save = useMutation({
    mutationFn: (body: unknown) =>
      api(`/api/panel/vms/${encodeURIComponent(vmId)}/package`, {
        method: 'PUT',
        body: JSON.stringify(body),
      }),
    onSuccess: async () => {
      toast.success('已覆写此槽')
      await qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey })
      qc.removeQueries({ queryKey })
      onOpenChange(false)
    },
    onError: (e: Error) => toast.error(e.message || '覆写失败'),
  })

  const submit = () => {
    let parsed: unknown
    try {
      parsed = JSON.parse(text)
    } catch {
      setParseError('JSON 无效，请检查格式后重试')
      return
    }
    setParseError('')
    save.mutate(parsed)
  }

  const busy = save.isPending

  return (
    <Dialog
      open={open}
      onOpenChange={(v) => {
        if (!busy) {
          if (!v) setText('')
          onOpenChange(v)
        }
      }}
    >
      <DialogContent
        className='max-h-[90dvh] gap-4 overflow-y-auto p-4 sm:max-w-4xl sm:gap-5 sm:p-6'
        onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
      >
        <DialogHeader>
          <DialogTitle className='text-xl tracking-tight'>
            {isGemini ? '导出 Gemini 完整环境包' : '完整虚拟机信息'}
          </DialogTitle>
          <DialogDescription className='max-w-[68ch]'>
            {isGemini
              ? '无状态 v2 完整包，包含当前环境指纹、代理与凭据（不含槽位编号），可在任意节点通过 JSON 包导入按顺序新建环境。'
              : `${vmId} 的无状态 v2 完整包，含环境指纹、代理、邮箱与凭据（不含槽位编号）。导入只填入窗口，覆写才替换这一台。`}
          </DialogDescription>
        </DialogHeader>
        {pack.isLoading ? (
          <p className='py-8 text-center text-sm text-muted-foreground'>
            读取中…
          </p>
        ) : pack.error ? (
          <p className='py-8 text-center text-sm text-destructive'>
            {(pack.error as Error).message || '读取打包数据失败'}
          </p>
        ) : (
          <div className='grid gap-4 lg:grid-cols-[16rem_minmax(0,1fr)]'>
            <div className='rounded-xl border bg-card p-4'>
              {parseError ? (
                <p
                  id={errorId}
                  role='alert'
                  className='text-xs text-destructive'
                >
                  {parseError}
                </p>
              ) : (
                <PackageFacts text={text} className='sm:grid-cols-1' />
              )}
            </div>
            <div className='min-w-0 space-y-2'>
              <Textarea
                className='h-56 font-mono text-[13px] leading-relaxed sm:h-80'
                spellCheck={false}
                value={text}
                readOnly={isGemini}
                disabled={busy}
                aria-invalid={!!parseError || undefined}
                aria-describedby={parseError ? errorId : undefined}
                aria-label={isGemini ? 'Gemini 环境包 JSON' : '虚拟机包 JSON'}
                onChange={(e) => {
                  if (isGemini) return
                  setText(e.target.value)
                  if (parseError) setParseError('')
                }}
              />
              <p className='text-xs text-muted-foreground'>
                含明文凭证和代理密码，只在这个窗口里出现。
              </p>
            </div>
          </div>
        )}
        <DialogFooter className='gap-2 sm:justify-between'>
          <div className='flex flex-wrap gap-2'>
            <input
              ref={fileRef}
              type='file'
              accept='application/json,.json'
              className='hidden'
              onChange={(e) => {
                const file = e.target.files?.[0]
                e.target.value = ''
                if (!file) return
                file
                  .text()
                  .then((raw) => {
                    setText(raw)
                    setParseError('')
                  })
                  .catch(() => setParseError('读取文件失败'))
              }}
            />
            <Button
              size='sm'
              variant='ghost'
              disabled={!text || busy}
              onClick={() => downloadJson(packageFilename(vmId, kind), text)}
            >
              下载
            </Button>
            {!isGemini ? (
              <Button
                size='sm'
                variant='ghost'
                disabled={busy || !!pack.error}
                onClick={() => fileRef.current?.click()}
              >
                导入
              </Button>
            ) : null}
            <Button
              size='sm'
              variant='ghost'
              disabled={!text || busy}
              onClick={() =>
                void copyText(text).then((ok) =>
                  ok ? toast.success('已复制到剪贴板') : toast.error('复制失败')
                )
              }
            >
              复制
            </Button>
          </div>
          <div className='flex flex-wrap justify-end gap-2'>
            <Button
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => onOpenChange(false)}
            >
              {isGemini ? '关闭' : '取消'}
            </Button>
            {!isGemini ? (
              <Button
                size='sm'
                disabled={!text}
                loading={busy}
                onClick={submit}
              >
                覆写此槽
              </Button>
            ) : null}
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
