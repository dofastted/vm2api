import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import type { ProxyBatchImpact } from './proxy-batch-model'
import { ProxyImpact } from './proxy-impact'
import { type ProxyEditResult, editOutcome } from './proxy-results'
import { type ProxyScheme, proxySchemeOf } from './proxy-scheme'
import { ProxySchemeToggle } from './proxy-scheme-toggle'

/** 与网关 PROXY_LABEL_MAX 一致。 */
const PROXY_LABEL_MAX = 64

type EditResult = ProxyEditResult & { proxy?: VmProxySnap }

/**
 * 编辑单条代理。账密**不预填** —— 后端不返回账密（只给 has_auth 布尔），
 * 所以留空的语义是「不修改」，与网关 `PUT /proxies/:id` 的按键存在性判定一致。
 */
export function ProxyEditDialog({
  proxy,
  impact,
  unknown,
  onOpenChange,
}: {
  /** null 时关闭。传入即打开并以该条为编辑目标。 */
  impact?: ProxyBatchImpact
  unknown?: boolean
  proxy: VmProxySnap | null
  onOpenChange: (open: boolean) => void
}) {
  const qc = useQueryClient()
  const [scheme, setScheme] = useState<ProxyScheme>('socks5')
  const [host, setHost] = useState('')
  const [port, setPort] = useState('')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [clearAuth, setClearAuth] = useState(false)
  const [label, setLabel] = useState('')
  const [domainForward, setDomainForward] = useState(false)
  const [dnsBlock, setDnsBlock] = useState(false)
  const [hostTouched, setHostTouched] = useState(false)
  const [portTouched, setPortTouched] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const [discardOpen, setDiscardOpen] = useState(false)
  const hostInputRef = useRef<HTMLInputElement>(null)
  const portInputRef = useRef<HTMLInputElement>(null)
  const usernameInputRef = useRef<HTMLInputElement>(null)

  // 代理名称只影响显示：只改名称时网关不会重载已绑槽位的 worker。
  const labelChanged = label.trim() !== String(proxy?.label || '')
  const localProxy = proxy?.kind === 'local' || proxy?.scheme === 'local'
  const schemeChanged = !localProxy && scheme !== proxySchemeOf(proxy?.scheme)

  // 按 id 重置，而不是按对象身份。代理页每次 refetch 都会产出新的 proxy 对象，
  // 若依赖对象引用，编辑期间的一次后台刷新就会把用户正在输入的账密清空。
  const proxyId = proxy?.id || ''
  useEffect(() => {
    if (!proxyId) return
    setScheme(proxySchemeOf(proxy?.scheme))
    setHost(String(proxy?.host || ''))
    setPort(String(proxy?.port || ''))
    setUsername('')
    setPassword('')
    setClearAuth(false)
    setLabel(String(proxy?.label || ''))
    setDomainForward(proxy?.domain_forward === true)
    setDnsBlock(proxy?.dns_disable_svcb_https === true)
    setHostTouched(false)
    setPortTouched(false)
    setSubmitted(false)
    setDiscardOpen(false)
    // proxy 的其余字段刻意不入依赖：只有换了目标才该重置表单。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [proxyId])

  const save = useMutation({
    mutationFn: () => {
      // 只发真正改动的键：网关按「键是否存在」区分「不动」与「清空」，
      // 无脑全量提交会把留空的账密框当成清除指令。
      const patch: Record<string, unknown> = {}
      if (schemeChanged) patch.scheme = scheme
      if (host.trim() && host.trim() !== proxy?.host) patch.host = host.trim()
      if (port.trim() && port.trim() !== String(proxy?.port ?? '')) {
        patch.port = Number(port.trim())
      }
      if (clearAuth) {
        patch.username = ''
      } else {
        if (username.trim()) patch.username = username.trim()
        if (password) patch.password = password
      }
      if (labelChanged) patch.label = label.trim()
      if (!localProxy && domainForward !== (proxy?.domain_forward === true)) {
        patch.domain_forward = domainForward
      }
      if (
        !localProxy &&
        dnsBlock !== (proxy?.dns_disable_svcb_https === true)
      ) {
        patch.dns_disable_svcb_https = dnsBlock
      }
      return api<EditResult>(
        `/api/panel/proxies/${encodeURIComponent(String(proxy?.id || ''))}`,
        { method: 'PUT', body: JSON.stringify(patch) }
      )
    },
    onSuccess: async (data) => {
      // 池已经改了，只是部分槽位或出口转发没跟上 —— 说清楚而不是笼统报成功。
      const out = editOutcome(data)
      toast[out.level](out.text)
      onOpenChange(false)
      await Promise.all([
        qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
    },
    onError: (e: Error) => toast.error(e.message),
  })

  const portNum = Number(port.trim())
  // 空值也算不合法：清空输入框并不表示「删除端口」，而且清空后 patch 里既不
  // 会带 host/port 也不带账密，提交出去只会换回一个 no_editable_fields 400。
  const portBad =
    !port.trim() || !Number.isInteger(portNum) || portNum < 1 || portNum > 65535
  const hostBad = !host.trim()
  // SOCKS5 没有「只有密码」的认证方式，后端 socks5Record() 见用户名为空就把
  // 密码一并丢掉。原本无账密的代理若只填密码，网关会以
  // password_without_username 拒掉 —— 在这里先拦住，别让用户白填一遍。
  const passwordWithoutUser =
    !clearAuth && !!password && !username.trim() && !proxy?.has_auth
  const connectionChanged = !(
    !schemeChanged &&
    host.trim() === String(proxy?.host || '') &&
    port.trim() === String(proxy?.port ?? '') &&
    !username.trim() &&
    !password &&
    !clearAuth
  )
  const domainChanged =
    !localProxy && domainForward !== (proxy?.domain_forward === true)
  const dnsBlockChanged =
    !localProxy && dnsBlock !== (proxy?.dns_disable_svcb_https === true)
  const nothingChanged =
    !connectionChanged && !labelChanged && !domainChanged && !dnsBlockChanged
  const dirty = Boolean(proxy) && !nothingChanged
  const showHostError = (hostTouched || submitted) && hostBad
  const showPortError = (portTouched || submitted) && portBad

  const requestClose = () => {
    if (save.isPending) return
    if (dirty) {
      setDiscardOpen(true)
      return
    }
    onOpenChange(false)
  }

  const handleSubmit = () => {
    setSubmitted(true)
    if (hostBad) {
      hostInputRef.current?.focus()
      return
    }
    if (portBad) {
      portInputRef.current?.focus()
      return
    }
    if (passwordWithoutUser) {
      usernameInputRef.current?.focus()
      return
    }
    if (nothingChanged || save.isPending) return
    save.mutate()
  }

  return (
    <>
      <Dialog
        open={!!proxy}
        onOpenChange={(nextOpen) => {
          if (nextOpen) {
            onOpenChange(true)
            return
          }
          requestClose()
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>编辑代理</DialogTitle>
          </DialogHeader>
          <form
            noValidate
            autoComplete='off'
            onSubmit={(e) => {
              e.preventDefault()
              handleSubmit()
            }}
            className='space-y-4'
          >
            <div className='space-y-3'>
              <div className='space-y-1'>
                <Label htmlFor='proxy-edit-label'>代理名称</Label>
                <Input
                  id='proxy-edit-label'
                  value={label}
                  maxLength={PROXY_LABEL_MAX}
                  onChange={(e) => setLabel(e.target.value)}
                  placeholder='如：东京-2 号机、xx 机房'
                />
              </div>
              {localProxy ? null : (
                <fieldset className='space-y-1'>
                  <legend className='text-sm font-medium'>协议</legend>
                  <div>
                    <ProxySchemeToggle value={scheme} onChange={setScheme} />
                  </div>
                  {schemeChanged ? (
                    <p className='text-xs text-muted-foreground'>
                      只改协议，主机、端口和账密都不动。先确认这个端口真的提供{' '}
                      {scheme === 'http' ? 'HTTP CONNECT' : 'SOCKS5'} 服务。
                    </p>
                  ) : null}
                </fieldset>
              )}
              <div className='grid gap-3 sm:grid-cols-[2fr_1fr]'>
                <div className='space-y-1'>
                  <Label htmlFor='proxy-edit-host'>主机</Label>
                  <Input
                    ref={hostInputRef}
                    id='proxy-edit-host'
                    required
                    value={host}
                    onBlur={() => setHostTouched(true)}
                    onChange={(e) => setHost(e.target.value)}
                    aria-invalid={showHostError ? 'true' : 'false'}
                    aria-describedby={
                      showHostError ? 'proxy-edit-host-error' : undefined
                    }
                  />
                </div>
                <div className='space-y-1'>
                  <Label htmlFor='proxy-edit-port'>端口</Label>
                  <Input
                    ref={portInputRef}
                    id='proxy-edit-port'
                    required
                    value={port}
                    inputMode='numeric'
                    onBlur={() => setPortTouched(true)}
                    onChange={(e) => setPort(e.target.value)}
                    aria-invalid={showPortError ? 'true' : 'false'}
                    aria-describedby={
                      showPortError ? 'proxy-edit-port-error' : undefined
                    }
                  />
                </div>
              </div>
              {showHostError ? (
                <p
                  id='proxy-edit-host-error'
                  className='text-xs text-[color:var(--status-bad)]'
                >
                  主机不能为空。
                </p>
              ) : null}
              {showPortError ? (
                <p
                  id='proxy-edit-port-error'
                  className='text-xs text-[color:var(--status-bad)]'
                >
                  端口需在 1–65535 之间。
                </p>
              ) : null}

              <div className='space-y-1'>
                <Label htmlFor='proxy-edit-username'>用户名</Label>
                <Input
                  ref={usernameInputRef}
                  id='proxy-edit-username'
                  value={username}
                  disabled={clearAuth}
                  onChange={(e) => setUsername(e.target.value)}
                  aria-invalid={passwordWithoutUser ? 'true' : 'false'}
                  aria-describedby={
                    passwordWithoutUser ? 'proxy-edit-auth-error' : undefined
                  }
                  placeholder={
                    proxy?.has_auth ? '留空则不修改' : '（当前无账密）'
                  }
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='proxy-edit-password'>密码</Label>
                <Input
                  id='proxy-edit-password'
                  type='password'
                  value={password}
                  disabled={clearAuth}
                  onChange={(e) => setPassword(e.target.value)}
                  placeholder={
                    proxy?.has_auth ? '留空则不修改' : '（当前无账密）'
                  }
                />
              </div>
              {proxy?.has_auth ? (
                <label
                  htmlFor='proxy-edit-clear-auth'
                  className='flex items-center gap-2 text-sm'
                >
                  <input
                    id='proxy-edit-clear-auth'
                    type='checkbox'
                    checked={clearAuth}
                    onChange={(e) => {
                      setClearAuth(e.target.checked)
                      // 勾上就把两个框清空：留着已输入的账密既不会提交（patch 只发
                      // username: ''），取消勾选后又会突然复活，看着像输入被吞了。
                      if (e.target.checked) {
                        setUsername('')
                        setPassword('')
                      }
                    }}
                  />
                  清除账密（改成不需要账号密码）
                </label>
              ) : null}

              <p className='text-xs text-muted-foreground'>
                账密不会显示出来。留空就是不改。
              </p>
              {localProxy ? null : (
                <div className='space-y-2'>
                  <label
                    htmlFor='proxy-edit-domain-forward'
                    className='flex items-start gap-2 text-sm'
                  >
                    <input
                      id='proxy-edit-domain-forward'
                      type='checkbox'
                      className='mt-0.5'
                      checked={domainForward}
                      onChange={(e) => setDomainForward(e.target.checked)}
                    />
                    <span>
                      按域名连接
                      <span className='block text-xs text-muted-foreground'>
                        给只有 IPv6 的出口用，不退回 IPv4。
                      </span>
                    </span>
                  </label>
                  <label
                    htmlFor='proxy-edit-dns-block'
                    className='flex items-start gap-2 text-sm'
                  >
                    <input
                      id='proxy-edit-dns-block'
                      type='checkbox'
                      className='mt-0.5'
                      checked={dnsBlock}
                      onChange={(e) => setDnsBlock(e.target.checked)}
                    />
                    <span>
                      屏蔽 HTTP/3 与加密 SNI 探测（只影响这条代理）
                      <span className='block text-xs text-muted-foreground'>
                        让浏览器查不到 HTTP/3 和加密 SNI 的线路，只走普通
                        HTTPS。网站照样打得开，正常域名解析不受影响。
                      </span>
                    </span>
                  </label>
                  {dnsBlock && proxy?.dns_disable_svcb_https !== true ? (
                    <p className='text-xs text-muted-foreground'>
                      如果这条代理带的机器所在节点开了共享出口，需要同节点的代理都开启才会生效——共享出口一个节点只有一份
                      DNS 设置。
                    </p>
                  ) : null}
                </div>
              )}
              {passwordWithoutUser ? (
                <p
                  id='proxy-edit-auth-error'
                  role='alert'
                  className='text-xs text-[color:var(--status-bad)]'
                >
                  只填密码没用，代理认证得有用户名才行。
                </p>
              ) : null}
              {impact &&
              (impact.accounts.length > 0 || unknown) &&
              connectionChanged ? (
                <ProxyImpact action='edit' impact={impact} unknown={unknown} />
              ) : null}
            </div>
            <DialogFooter>
              <Button type='button' variant='outline' onClick={requestClose}>
                取消
              </Button>
              <Button
                type='submit'
                disabled={save.isPending || nothingChanged}
                loading={save.isPending}
              >
                保存修改
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={discardOpen}
        onOpenChange={setDiscardOpen}
        title='放弃未保存的改动？'
        desc='代理编辑表单里有改动尚未保存，关闭后修改将丢失。'
        confirmText='放弃并关闭'
        cancelBtnText='继续编辑'
        destructive
        handleConfirm={() => {
          setDiscardOpen(false)
          onOpenChange(false)
        }}
      />
    </>
  )
}
