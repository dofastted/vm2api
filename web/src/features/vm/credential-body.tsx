import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import {
  type SlotAccount,
  vmCredentialQueryOptions,
  vmQueryOptions,
} from '@/features/vm/queries'
import {
  exportBaseline,
  useJsonDraft,
  type JsonDrafts,
  editorReturnFocus,
} from './use-json-draft'
import { useVmWrite } from './use-vm-write'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogActions } from './vm-dialog-actions'

function credExportFilename(id: string) {
  const d = new Date()
  const p = (n: number) => String(n).padStart(2, '0')
  const stamp = `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`
  return `sub2api-account-${id || 'slot'}-${stamp}.json`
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

export default function CredentialBody({
  vmId,
  vm,
  open,
  onOpenChange,
  drafts,
  account,
}: {
  vmId: string
  vm?: Vm
  open: boolean
  onOpenChange: (open: boolean) => void
  drafts: JsonDrafts
  account: SlotAccount
}) {
  const qc = useQueryClient()
  const [visible, setVisible] = useState(false)
  const [confirm, setConfirm] = useState<{
    value: unknown
    source: string
    returnFocusRef: ReturnType<typeof editorReturnFocus>
  } | null>(null)
  const [parseError, setParseError] = useState('')

  const cred = useQuery(vmCredentialQueryOptions(vmId, open, account.key))

  const source = JSON.stringify(cred.data?.export ?? cred.data, null, 2) ?? ''
  const baseline = exportBaseline(cred.data, 'credential')
  const { text, expired, setDraft } = useJsonDraft(
    drafts,
    vmId,
    account,
    baseline,
    source
  )
  const changed =
    expired || cred.isFetching || cred.isError || confirm?.source !== baseline
  const save = useVmWrite(vmId, '写入凭证', {
    gcTime: 0,
    mutationFn: (body: unknown) =>
      api(`/api/panel/vms/${encodeURIComponent(vmId)}/oauth/credential`, {
        method: 'PUT',
        body: JSON.stringify(body),
      }),
    onSuccess: () => {
      toast.success('凭证已写入。此接口不会触发官方初装')
      qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey })
      qc.removeQueries({
        queryKey: vmCredentialQueryOptions(vmId, true, account.key).queryKey,
      })
    },
    // never echo the payload back — only the server's own message
    onError: (e: Error) => toast.error(e.message || '写入凭证失败'),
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
    save.reset()
    if (baseline === undefined) return
    setConfirm({
      returnFocusRef: editorReturnFocus(event.currentTarget),
      value: parsed,
      source: baseline,
    })
  }

  const busy = save.isPending

  return (
    <>
      <p className='text-muted-foreground'>
        账号导出的 JSON，至少含 access_token 或 refresh_token。写入只换票，
        不会触发官方 Claude Code 初装。
      </p>

      {expired && (
        <p role='alert' className='text-destructive'>
          账号或凭证已变化，旧草稿已失效。请查看最新明文并重新编辑。
        </p>
      )}
      {cred.isLoading ? (
        <p className='py-8 text-center text-sm text-muted-foreground'>
          读取中…
        </p>
      ) : cred.error ? (
        <p className='py-8 text-center text-sm text-destructive'>
          {(cred.error as Error).message || '读取凭证失败'}
        </p>
      ) : (
        <div className='space-y-2'>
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
              aria-label='凭证 JSON'
              className='h-72 font-mono text-xs'
              spellCheck={false}
              value={text}
              disabled={busy}
              onChange={(e) => {
                setDraft(e.target.value)
                if (parseError) setParseError('')
              }}
            />
          )}
          {parseError ? (
            <p className='text-xs text-destructive'>{parseError}</p>
          ) : (
            <p className='text-xs text-muted-foreground'>
              来源 {cred.data?.source || '—'} ·{' '}
              {cred.data?.has_token ? '已有活票' : '无票'}
            </p>
          )}
        </div>
      )}

      <VmDialogActions pending={busy}>
        <div className='flex gap-2'>
          <Button
            size='sm'
            variant='outline'
            disabled={!text || busy}
            onClick={() => {
              navigator.clipboard
                .writeText(text)
                .then(() => toast.success('已复制到剪贴板'))
                .catch(() => toast.error('复制失败'))
            }}
          >
            复制
          </Button>
          <Button
            size='sm'
            variant='outline'
            disabled={!text || busy}
            onClick={() => downloadJson(credExportFilename(vmId), text)}
          >
            下载 JSON
          </Button>
        </div>
        <div className='flex gap-2'>
          <Button
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={() => {
              setDraft(null)
              setParseError('')
              onOpenChange(false)
            }}
          >
            放弃修改
          </Button>
          <Button
            size='sm'
            variant='destructive-outline'
            disabled={
              !text ||
              busy ||
              expired ||
              !cred.data ||
              cred.isError ||
              cred.isFetching
            }
            onClick={submit}
          >
            {busy ? '写入中…' : '保存凭证'}
          </Button>
        </div>
      </VmDialogActions>
      <VmConfirmDialog
        vm={vm ?? { id: vmId }}
        title='写入凭证'
        desc='将用当前 JSON 替换此槽凭证，不触发官方初装。'
        confirmText='确认写入'
        open={!!confirm}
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
                setDraft(null)
                onOpenChange(false)
              },
            })
        }}
      />
    </>
  )
}
