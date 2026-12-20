import { useEffect, useId, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { fetchGeminiPackage } from '@/features/import/gemini-operations'
import { vmQueryOptions } from '@/features/vm/queries'
import { PackageFacts } from '@/features/vm/vm-package-view'
import {
  useJsonDraft,
  type JsonDrafts,
  editorReturnFocus,
} from './use-json-draft'
import { useVmWrite } from './use-vm-write'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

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

export default function VmPackageEditor({
  vmId,
  kind = 'vm',
  open,
  onOpenChange,
  vm,
  drafts,
  account,
}: {
  vmId: string
  kind?: 'vm' | 'gemini'
  open: boolean
  onOpenChange: (v: boolean) => void
  vm?: Vm
  drafts: JsonDrafts
  account: string
}) {
  const isGemini = kind === 'gemini'
  const qc = useQueryClient()
  const fileRef = useRef<HTMLInputElement>(null)
  const errorId = useId()
  const [reading, setReading] = useState(false)
  const [visible, setVisible] = useState(false)
  const [confirm, setConfirm] = useState<{
    value: unknown
    source: string
    returnFocusRef: ReturnType<typeof editorReturnFocus>
  } | null>(null)
  const generation = useRef(0)
  const invalidateFile = () => {
    generation.current++
  }
  const update = (value: string | null) => {
    generation.current++
    setReading(false)
    setDraft(value)
  }
  useEffect(() => {
    if (!open) {
      setVisible(false)
      setReading(false)
    }
    return invalidateFile
  }, [open])
  const [parseError, setParseError] = useState('')
  const queryKey = [
    'panel',
    isGemini ? 'gemini-package' : 'vm-package',
    vmId,
    ...(isGemini ? [] : [account]),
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

  const source = JSON.stringify(pack.data, null, 2) ?? ''
  // 每次导出都生成新时间，比较时仅忽略顶层导出时间，提交仍用原始 JSON。
  const baseline =
    pack.data && JSON.stringify({ ...pack.data, exported_at: undefined })
  const { text, setDraft, expired } = useJsonDraft(
    drafts,
    vmId,
    account,
    baseline,
    source
  )
  const changed =
    reading ||
    expired ||
    pack.isFetching ||
    pack.isError ||
    confirm?.source !== baseline
  const save = useVmWrite(vmId, '覆写完整包', {
    gcTime: 0,
    mutationFn: (body: unknown) =>
      api(`/api/panel/vms/${encodeURIComponent(vmId)}/package`, {
        method: 'PUT',
        body: JSON.stringify(body),
      }),
    onSuccess: async () => {
      toast.success('已覆写此槽')
      await qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey })
      qc.removeQueries({ queryKey })
    },
    onError: (e: Error) => toast.error(e.message || '覆写失败'),
  })

  const submit = (event: React.MouseEvent<HTMLButtonElement>) => {
    let parsed: unknown
    try {
      parsed = JSON.parse(text)
    } catch {
      setParseError('JSON 无效，请检查格式后重试')
      return
    }
    setParseError('')
    generation.current++
    save.reset()
    setConfirm({
      returnFocusRef: editorReturnFocus(event.currentTarget),
      value: parsed,
      source: baseline ?? '',
    })
  }

  const busy = save.isPending

  return (
    <>
      <p className='text-muted-foreground'>
        {isGemini
          ? '无状态 v2 完整包，包含当前环境指纹、代理与凭据（不含槽位编号），可在任意节点通过 JSON 包导入按顺序新建环境。'
          : `${vmId} 的无状态 v2 完整包，含环境指纹、代理、邮箱与凭据（不含槽位编号）。导入只填入窗口，覆写才替换这一台。`}
      </p>
      {expired && (
        <p role='alert' className='text-destructive'>
          账号或数据包已变化，旧草稿已失效。请核对最新内容并重新编辑或导入。
        </p>
      )}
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
              <p id={errorId} role='alert' className='text-xs text-destructive'>
                {parseError}
              </p>
            ) : (
              <PackageFacts text={text} className='sm:grid-cols-1' />
            )}
          </div>
          <div className='min-w-0 space-y-2'>
            <Button
              size='sm'
              variant='outline'
              disabled={busy}
              aria-expanded={visible}
              onClick={() => setVisible(!visible)}
            >
              {visible ? '隐藏明文' : '查看明文 JSON'}
            </Button>
            {visible && (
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
                  update(e.target.value)
                  if (parseError) setParseError('')
                }}
              />
            )}
            <p className='text-xs text-muted-foreground'>
              含明文凭证和代理密码，只在这个窗口里出现。
            </p>
          </div>
        </div>
      )}
      <VmDialogActions pending={busy}>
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
              const request = ++generation.current
              setReading(true)
              file
                .text()
                .then((raw) => {
                  if (request !== generation.current) return
                  update(raw)
                  setVisible(true)
                  setParseError('')
                })
                .catch(() => {
                  if (request !== generation.current) return
                  setReading(false)
                  setParseError('读取文件失败')
                })
            }}
          />
          <Button
            size='sm'
            variant='outline'
            disabled={!text || busy}
            onClick={() => downloadJson(packageFilename(vmId, kind), text)}
          >
            下载
          </Button>
          {!isGemini ? (
            <Button
              size='sm'
              variant='outline'
              disabled={busy || !pack.data || !!pack.error}
              onClick={() => fileRef.current?.click()}
            >
              导入
            </Button>
          ) : null}
          <Button
            size='sm'
            variant='outline'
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
            onClick={() => {
              update(null)
              setParseError('')
              onOpenChange(false)
            }}
          >
            {isGemini ? '取消' : '放弃修改'}
          </Button>
          {!isGemini ? (
            <Button
              size='sm'
              variant='destructive-outline'
              disabled={
                reading ||
                expired ||
                !text ||
                !pack.data ||
                pack.isError ||
                pack.isFetching
              }
              loading={busy}
              onClick={submit}
            >
              {reading ? '读取文件中…' : '覆写此槽'}
            </Button>
          ) : null}
        </div>
      </VmDialogActions>
      <VmConfirmDialog
        vm={vm ?? { id: vmId }}
        title='覆写完整虚拟机信息'
        desc='将用当前 JSON 覆盖此槽的身份、代理及凭据，请确认目标槽位。'
        confirmText='确认覆写'
        open={!!confirm && !isGemini}
        onOpenChange={(next) => {
          if (!next) setConfirm(null)
        }}
        returnFocusRef={confirm?.returnFocusRef}
        isLoading={busy}
        disabled={changed}
        error={changed ? '远端内容已变化，请取消并重新核对。' : save.error}
        handleConfirm={() => {
          if (confirm && !changed)
            save.mutate(confirm.value, {
              onSuccess: () => {
                setConfirm(null)
                update(null)
                onOpenChange(false)
              },
            })
        }}
      />
    </>
  )
}
