import { useEffect, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { fmtExpiresAt } from '@/lib/format'
import { siwcTone } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import { Switch } from '@/components/ui/switch'
import { dashboardQueryOptions } from '@/features/overview/queries'
import type { CommitResult } from '@/features/vm/credential-panel'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import {
  exchangeSiwcCallback,
  generateSiwcLink,
  isSiwcTermsRequiredError,
  SIWC_AGENT_NAME,
  siwcTermsQueryOptions,
  type SiwcLink,
} from './siwc'
import { SiwcTermsGate, useSiwcTerms } from './siwc-terms-gate'

export function SiwcLinkActions({ link }: { link: SiwcLink }) {
  return (
    <div className='flex flex-wrap items-center gap-2'>
      <Button
        type='button'
        size='sm'
        variant='outline'
        onClick={async () => {
          if (await copyText(link.authUrl)) toast.success('已复制授权链接')
          else toast.error('复制失败，请改用“打开授权页”')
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
      <LinkCountdown expiresAt={link.expiresAt} />
    </div>
  )
}

function LinkCountdown({ expiresAt }: { expiresAt: number }) {
  const left = Math.max(0, Math.ceil((expiresAt - useNow(1000)) / 1000))
  const clock = `${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}`
  return (
    <span className='text-xs text-muted-foreground tabular-nums'>
      {left ? `剩余 ${clock}` : '已过期，请重新生成'}
    </span>
  )
}

/** 单台槽用 ChatGPT 登录：生成链接 → 粘贴完整回调地址 → 完成。 */
export function SiwcPanel({
  vm,
  onCommitted,
  canToggle = false,
}: {
  vm: Vm
  onCommitted?: (data: CommitResult, vmId: string, what: string) => void
  canToggle?: boolean
}) {
  const qc = useQueryClient()
  const terms = useSiwcTerms()
  const [agentName, setAgentName] = useState(SIWC_AGENT_NAME)
  const [link, setLink] = useState<SiwcLink | null>(null)
  const [callback, setCallback] = useState('')
  const [showReauthTerms, setShowReauthTerms] = useState(false)

  useEffect(() => {
    setLink(null)
    setCallback('')
    setShowReauthTerms(false)
  }, [vm.id])

  // SIWC 账号不读额度，这里只更新槽位信息。
  const invalidate = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
    ])

  const onSiwcError = (error: Error) => {
    if (isSiwcTermsRequiredError(error)) {
      void qc.invalidateQueries({ queryKey: siwcTermsQueryOptions().queryKey })
      if (vm.siwc) setShowReauthTerms(true)
    }
    toast.error(error.message)
  }

  const generate = useMutation({
    meta: { vmWrite: true },
    mutationFn: () => generateSiwcLink(vm.id, agentName),
    onSuccess: (next) => {
      setLink(next)
      setCallback('')
    },
    onError: onSiwcError,
  })

  const exchange = useMutation({
    meta: { vmWrite: true },
    mutationFn: (target: SiwcLink) => exchangeSiwcCallback(target, callback),
    onSuccess: async (data) => {
      setLink(null)
      setCallback('')
      await invalidate()
      if (onCommitted) onCommitted(data, vm.id, '已完成 SIWC 上号')
      else toast.success('已完成 SIWC 上号')
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const refresh = useMutation({
    meta: { vmWrite: true },
    mutationFn: () =>
      api(`/api/panel/vms/${encodeURIComponent(vm.id)}/oauth/refresh`, {
        method: 'POST',
        body: '{}',
      }),
    onSuccess: () => toast.success('已刷新 SIWC 凭证'),
    onError: (error: Error) => toast.error(error.message),
    onSettled: invalidate,
  })

  const admission = useMutation({
    meta: { vmWrite: true },
    mutationFn: (enabled: boolean) =>
      api(`/api/panel/vms/${encodeURIComponent(vm.id)}/siwc/enabled`, {
        method: 'POST',
        body: JSON.stringify({ enabled }),
      }),
    onSuccess: async () => {
      await invalidate()
      toast.success('已更新 SIWC 推理号池开关')
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const busy =
    generate.isPending ||
    exchange.isPending ||
    refresh.isPending ||
    admission.isPending
  const siwc = vm.siwc
  const termsUsable = Boolean(terms.query.data?.usable)

  const linkSection = link ? (
    <div className='space-y-2'>
      <SiwcLinkActions link={link} />
      <div className='space-y-1'>
        <Label htmlFor='siwc-callback'>回调地址</Label>
        <Textarea
          id='siwc-callback'
          rows={3}
          value={callback}
          disabled={busy}
          onChange={(event) => setCallback(event.target.value)}
          placeholder='http://127.0.0.1:1455/auth/callback?code=...&state=...&client_id=...'
        />
      </div>
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          size='sm'
          disabled={!callback.trim() || busy}
          loading={exchange.isPending}
          onClick={() => exchange.mutate(link)}
        >
          完成授权
        </Button>
        <Button
          size='sm'
          variant='ghost'
          disabled={busy}
          onClick={() => generate.mutate()}
        >
          重新生成
        </Button>
      </div>
      <p className='text-xs text-muted-foreground'>
        授权后浏览器会打不开页面，把地址栏里的完整地址粘贴到这里。
      </p>
    </div>
  ) : null

  if (!siwc) {
    return (
      <SiwcTermsGate compact>
        <div className='space-y-3'>
          <p className='text-xs text-muted-foreground'>
            用 ChatGPT 账号登录并保存授权。登录完成后，管理员还需打开 SIWC 推理号池开关。
          </p>
          <div className='space-y-1'>
            <Label htmlFor='siwc-agent-name'>应用名</Label>
            <Input
              id='siwc-agent-name'
              value={agentName}
              maxLength={128}
              disabled={busy || Boolean(link)}
              onChange={(event) => setAgentName(event.target.value)}
              placeholder={SIWC_AGENT_NAME}
            />
          </div>
          {link ? null : (
            <Button
              size='sm'
              disabled={busy}
              loading={generate.isPending}
              onClick={() => generate.mutate()}
            >
              生成授权链接
            </Button>
          )}
          {linkSection}
        </div>
      </SiwcTermsGate>
    )
  }

  return (
    <div className='space-y-3'>
      <div className='space-y-2 rounded-md border px-3 py-2.5'>
        <StatusMark tone={siwcTone(vm)!} variant='pill' />
        <dl className='grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 text-xs'>
          <dt className='text-muted-foreground'>账号</dt>
          <dd className='break-all'>{siwc.email || '—'}</dd>
          <dt className='text-muted-foreground'>上次刷新</dt>
          <dd>{fmtExpiresAt(siwc.refreshed_at)}</dd>
          <dt className='text-muted-foreground'>Access 到期</dt>
          <dd>{fmtExpiresAt(siwc.expires_at)}</dd>
        </dl>
        {canToggle ? (
          <div className='flex items-center justify-between gap-3 rounded-md bg-muted/30 px-2.5 py-2'>
            <div className='space-y-0.5'>
              <Label htmlFor='siwc-enabled'>加入 SIWC 推理号池</Label>
              <p className='text-xs text-muted-foreground'>
                关闭只停用 SIWC 推理，槽位上的普通 Codex 凭证仍可继续使用。
              </p>
            </div>
            <Switch
              id='siwc-enabled'
              checked={siwc.enabled === true}
              disabled={busy}
              onCheckedChange={(next) => admission.mutate(next)}
              aria-label='加入 SIWC 推理号池'
            />
          </div>
        ) : null}
        {siwc.refresh_error === 'unavailable' ? (
          <p className='text-xs text-[color:var(--status-caution)]'>
            上次刷新没有成功，凭证已保留，可稍后重试。
          </p>
        ) : null}
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            size='sm'
            variant='outline'
            disabled={busy || siwc.refresh_error === 'reauth_required'}
            loading={refresh.isPending}
            onClick={() => refresh.mutate()}
          >
            刷新凭证
          </Button>
          <Button
            size='sm'
            variant='ghost'
            disabled={busy}
            loading={generate.isPending}
            onClick={() => {
              if (!termsUsable) {
                setShowReauthTerms(true)
                return
              }
              generate.mutate()
            }}
          >
            重新授权
          </Button>
        </div>
        <p className='text-xs text-muted-foreground'>
          满 7 天自动刷新。断开授权请到 ChatGPT
          设置里操作，清除凭证只删除本机文件。
        </p>
      </div>
      {showReauthTerms || termsUsable ? (
        <SiwcTermsGate compact>{linkSection}</SiwcTermsGate>
      ) : null}
    </div>
  )
}
