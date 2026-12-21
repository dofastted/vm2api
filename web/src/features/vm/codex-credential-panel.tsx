import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { proxyNamedLabel } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { dashboardQueryOptions } from '@/features/overview/queries'
import type { CommitResult } from '@/features/vm/credential-panel'
import type { OpenaiQuotaPayload } from '@/features/vm/openai-credits'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import { VmDialogActions } from './vm-dialog-actions'

type CodexImportMode = 'oauth' | 'json'
type FileInfo = Pick<File, 'name' | 'size'>

const MODES: { id: CodexImportMode; label: string }[] = [
  { id: 'oauth', label: 'OAuth' },
  { id: 'json', label: '账号文件' },
]

type Link = {
  sessionId: string
  authUrl: string
  expiresAt: number
  proxyHint: string
}

const EMPTY_LINK: Link = {
  sessionId: '',
  authUrl: '',
  expiresAt: 0,
  proxyHint: '',
}

function Seg({
  value,
  onChange,
  disabled,
}: {
  value: CodexImportMode
  onChange: (next: CodexImportMode) => void
  disabled?: boolean
}) {
  return (
    <div
      role='group'
      aria-label='账号添加方式'
      className='flex flex-wrap items-center gap-1.5'
    >
      {MODES.map((option) => (
        <Button
          key={option.id}
          type='button'
          size='sm'
          aria-pressed={value === option.id}
          disabled={disabled}
          variant='outline'
          className='aria-pressed:border-primary aria-pressed:bg-accent aria-pressed:text-accent-foreground'
          onClick={() => onChange(option.id)}
        >
          {option.label}
        </Button>
      ))}
    </div>
  )
}

function Hint({ children }: { children: React.ReactNode }) {
  return <p className='text-xs text-muted-foreground'>{children}</p>
}

function fileSizeLabel(bytes: number) {
  if (bytes < 1024) return `${bytes} B`
  return `${Math.max(0.1, bytes / 1024).toFixed(1)} KB`
}

function useCountdown(expiresAt: number) {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (!expiresAt) return
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [expiresAt])
  const left = Math.max(0, Math.floor((expiresAt - now) / 1000))
  const mm = String(Math.floor(left / 60)).padStart(2, '0')
  const ss = String(left % 60).padStart(2, '0')
  return `${mm}:${ss}`
}

export function CodexCredentialPanel({
  uploadIcon,
  vm,
  onCommitted,
}: {
  uploadIcon?: React.ReactNode
  vm: Vm
  onCommitted?: (data: CommitResult, vmId: string, what: string) => void
}) {
  const [submitError, setSubmitError] = useState('')
  const mutationKey = ['panel', 'vm', vm.id, 'reauth'] as const
  const qc = useQueryClient()
  const fileRead = useRef<FileInfo | null>(null)
  const [readingFile, setReadingFile] = useState<FileInfo | null>(null)
  const fileRef = useRef<HTMLInputElement>(null)
  const [mode, setMode] = useState<CodexImportMode>('oauth')
  const [text, setText] = useState('')
  const [code, setCode] = useState('')
  const [link, setLink] = useState<Link>(EMPTY_LINK)
  const [fileError, setFileError] = useState('')
  const [pickedFile, setPickedFile] = useState<FileInfo | null>(null)

  const remaining = useCountdown(link.expiresAt)
  const linkReady = !!(link.sessionId && link.authUrl)
  const proxyHint =
    link.proxyHint || (vm.proxy?.host ? proxyNamedLabel(vm.proxy) : '')

  function cancelRead() {
    fileRead.current = null
    setReadingFile(null)
  }

  useEffect(() => {
    setText('')
    setCode('')
    setLink(EMPTY_LINK)
    setFileError('')
    setPickedFile(null)
    cancelRead()
  }, [vm.id])

  // A saved login remains valid even when the separate quota lookup fails.
  const refreshAfterLogin = async () => {
    let measured = false
    try {
      const result = await api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/openai-quota/refresh`,
        { method: 'POST', signal: AbortSignal.timeout(15000) }
      )
      measured = Boolean(
        result?.windows?.some((w) => Number.isFinite(w.used_percent)) ||
        Number.isFinite(result?.quota?.utilization_5h) ||
        Number.isFinite(result?.quota?.utilization_7d)
      )
    } catch {
      // Do not retry an OAuth exchange or echo an upstream response.
    }
    if (!measured)
      toast.warning('GPT 已登录，暂未获取额度。请稍后点击“刷新额度”。')
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
    ])
  }

  const onMutate = () => {
    setSubmitError('')
  }
  const onError = (error: Error) => {
    setSubmitError(error.message)
    toast.error(error.message)
  }
  const importCred = useMutation({
    mutationKey,
    mutationFn: () =>
      api<CommitResult>('/api/panel/vms/import', {
        method: 'POST',
        body: JSON.stringify({
          vm_id: vm.id,
          type: 'codex',
          mode,
          auth_json: text,
        }),
      }),
    onSuccess: async (data) => {
      setText('')
      setFileError('')
      setPickedFile(null)
      await refreshAfterLogin()
      if (onCommitted) onCommitted(data, vm.id, '已导入 GPT OAuth')
      else toast.success('已导入 GPT OAuth')
    },
    onMutate,
    onError,
  })

  const gen = useMutation({
    mutationKey,
    mutationFn: () =>
      api<{
        auth_url?: string
        session_id?: string
        expires_at?: number
        proxy_hint?: string | null
      }>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/oauth/generate-auth-url`,
        {
          method: 'POST',
          body: JSON.stringify({ flavor: 'codex' }),
        }
      ),
    onSuccess: (data) => {
      if (!data?.session_id || !data.auth_url)
        throw new Error('未收到完整的授权链接，请重新生成')
      setLink({
        sessionId: String(data.session_id || ''),
        authUrl: String(data.auth_url || ''),
        expiresAt: Number(data.expires_at) || 0,
        proxyHint: String(data.proxy_hint || ''),
      })
      setCode('')
      toast.success('授权链接已生成')
    },
    onMutate,
    onError,
  })

  const exchange = useMutation({
    mutationKey,
    mutationFn: () =>
      api<CommitResult>(
        `/api/panel/vms/${encodeURIComponent(vm.id)}/oauth/exchange-code`,
        {
          method: 'POST',
          body: JSON.stringify({
            session_id: link.sessionId,
            code: code.trim(),
            flavor: 'codex',
          }),
        }
      ),
    onSuccess: async (data) => {
      setCode('')
      setLink(EMPTY_LINK)
      await refreshAfterLogin()
      if (onCommitted) onCommitted(data, vm.id, '已完成 Codex OAuth')
      else toast.success('已完成 Codex OAuth')
    },
    onMutate,
    onError,
  })

  const busy = importCred.isPending || gen.isPending || exchange.isPending
  const placeholder =
    '粘贴或上传 Codex CLI ~/.codex/auth.json、CPR 账号文件，或含 accessToken/refreshToken 的 JSON'

  async function onPickFile(file: File | undefined) {
    if (!file) return
    setSubmitError('')
    setFileError('')
    // 同名文件也可能来自不同选择。只有最新一次读取可以替换当前草稿。
    const request = { name: file.name, size: file.size }
    fileRead.current = request
    setReadingFile(request)
    try {
      const raw = await file.text()
      if (request !== fileRead.current) return
      setText(raw)
      setPickedFile(request)
    } catch {
      if (request !== fileRead.current) return
      const retained = pickedFile
        ? `当前仍使用 ${pickedFile.name}`
        : text.trim()
          ? '当前仍使用此前粘贴的内容'
          : '请重新选择文件或粘贴账号内容'
      setFileError(`文件读取失败（${file.name}）。${retained}。`)
    } finally {
      if (request === fileRead.current) cancelRead()
    }
  }

  return (
    <div className='space-y-3'>
      <Hint>
        对齐 Codex Desktop：OAuth 授权或账号文件（auth.json）。不要用 Claude
        sessionKey、Setup Token 或 Console Key。一槽一号。
      </Hint>
      <Seg
        value={mode}
        onChange={(next) => {
          if (next === mode) return
          cancelRead()
          setSubmitError('')
          setMode(next)
        }}
        disabled={busy}
      />
      {submitError && (
        <p role='alert' className='text-sm text-destructive'>
          {submitError}
        </p>
      )}
      {mode === 'oauth' ? (
        linkReady ? (
          <div className='space-y-2'>
            <div className='flex flex-wrap items-center gap-2'>
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={async () => {
                  if (await copyText(link.authUrl)) {
                    toast.success('已复制授权链接')
                  } else {
                    toast.error('复制失败，请手动选中链接')
                  }
                }}
              >
                <Copy className='size-3.5' aria-hidden='true' />
                复制链接
              </Button>
              <a
                className='inline-flex items-center gap-1 text-xs underline'
                href={link.authUrl}
                target='_blank'
                rel='noreferrer'
              >
                打开授权页
                <ExternalLink className='size-3' aria-hidden='true' />
              </a>
            </div>
            <p className='text-xs break-all text-muted-foreground'>
              {link.authUrl}
            </p>
            <p className='text-xs text-muted-foreground tabular-nums'>
              剩余有效 {remaining}
              {proxyHint ? ` · 经 ${proxyHint}` : ''}
            </p>
            <div className='space-y-1'>
              <Label htmlFor='codex-oauth-callback'>回调 URL</Label>
              <Textarea
                id='codex-oauth-callback'
                rows={3}
                value={code}
                disabled={busy}
                onChange={(event) => setCode(event.target.value)}
                placeholder='http://localhost:1455/auth/callback?code=...&state=...'
              />
            </div>
            <div className='flex flex-wrap items-center gap-2'>
              <VmDialogActions pending={busy}>
                <Button
                  size='sm'
                  disabled={!code.trim() || busy}
                  loading={exchange.isPending}
                  onClick={() =>
                    !qc.isMutating({ mutationKey }) && exchange.mutate()
                  }
                >
                  {exchange.isPending ? '验证中…' : '完成授权'}
                </Button>
              </VmDialogActions>
              <Button
                size='sm'
                variant='outline'
                disabled={busy}
                loading={gen.isPending}
                onClick={() => !qc.isMutating({ mutationKey }) && gen.mutate()}
              >
                重新生成
              </Button>
            </div>
            <Hint>
              浏览器走 {proxyHint || '槽 SOCKS5'}。授权完成后把 localhost:1455
              回调整段贴回来。
            </Hint>
          </div>
        ) : (
          <div className='space-y-2'>
            <Hint>
              生成官方 Codex Desktop 授权链接。换票经槽
              SOCKS5，打开链接仍是本机浏览器。
            </Hint>
            <VmDialogActions pending={busy}>
              <Button
                size='sm'
                disabled={busy}
                loading={gen.isPending}
                onClick={() => !qc.isMutating({ mutationKey }) && gen.mutate()}
              >
                {gen.isPending ? '生成中…' : '生成授权链接'}
              </Button>
            </VmDialogActions>
          </div>
        )
      ) : (
        <div className='space-y-2'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <Label htmlFor='codex-import-text'>账号文件</Label>
            <input
              ref={fileRef}
              type='file'
              aria-label='上传 GPT 账号文件'
              disabled={busy}
              accept='application/json,.json'
              className='hidden'
              onChange={(event) => {
                const file = event.target.files?.[0]
                event.target.value = ''
                void onPickFile(file)
              }}
            />
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => fileRef.current?.click()}
            >
              {uploadIcon}
              上传文件
            </Button>
          </div>
          {readingFile && (
            <p role='status' className='text-sm wrap-anywhere'>
              正在读取 {readingFile.name}（{fileSizeLabel(readingFile.size)}
              ），读取完成后可导入。
            </p>
          )}
          {pickedFile ? (
            <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2'>
              <div className='min-w-0'>
                <p className='text-sm wrap-anywhere'>{pickedFile.name}</p>
                <p className='text-xs text-muted-foreground'>
                  {fileSizeLabel(pickedFile.size)} · 已读取，不展示原文
                </p>
              </div>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={busy}
                onClick={() => {
                  cancelRead()
                  setPickedFile(null)
                  setText('')
                  setFileError('')
                }}
              >
                清除
              </Button>
            </div>
          ) : (
            <Textarea
              id='codex-import-text'
              rows={8}
              value={text}
              disabled={busy}
              onChange={(event) => {
                setFileError('')
                cancelRead()
                setText(event.target.value)
              }}
              placeholder={placeholder}
            />
          )}
          {fileError ? (
            <p role='alert' className='text-xs wrap-anywhere text-destructive'>
              {fileError}
            </p>
          ) : null}
          <Hint>
            支持 Codex CLI ~/.codex/auth.json、kernel accounts、CPR openai
            文档。仅 OPENAI_API_KEY 的客户端配置不能当 OAuth 导入。
          </Hint>
          <VmDialogActions pending={busy}>
            <Button
              size='sm'
              disabled={!text.trim() || busy || !!readingFile}
              loading={importCred.isPending}
              onClick={() =>
                !fileRead.current &&
                text.trim() &&
                !qc.isMutating({ mutationKey }) &&
                importCred.mutate()
              }
            >
              {importCred.isPending ? '写入中…' : '导入 GPT OAuth'}
            </Button>
          </VmDialogActions>
        </div>
      )}
    </div>
  )
}
