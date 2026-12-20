import { useEffect, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { AuthScheme, Vm } from '@/types/panel-vm'
import { Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import type { ImportKind, ImportMethod } from '@/lib/cred-type'
import type { LoginCommit } from '@/lib/login-terminal'
import { proxyNamedLabel } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { ClaudeLogin } from '@/features/vm/claude-login'
import { CodexCredentialPanel } from '@/features/vm/codex-credential-panel'
import { vmQueryOptions } from '@/features/vm/queries'
import type { CredentialBindings } from './credential-panel'
import { VmDialogActions } from './vm-dialog-actions'

export type CommitResult = LoginCommit & {
  oauth_email?: string
}

const SESSION_KEY_PREFIX = /^sk-ant-sid/i
const CONSOLE_KEY_PREFIX = /^sk-ant-api03-/i

type Link = {
  sessionId: string
  authUrl: string
  expiresAt: number
  proxyHint: string
  /** 生成这条链接时的「类型+方式」签名，用于判断当前面板能否复用它。 */
  sig: string
}

const EMPTY_LINK: Link = {
  sessionId: '',
  authUrl: '',
  expiresAt: 0,
  proxyHint: '',
  sig: '',
}

function useCountdown(expiresAt: number) {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    if (!expiresAt) return
    setNow(Date.now())
    const t = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(t)
  }, [expiresAt])
  if (!expiresAt) return ''
  const left = Math.floor((expiresAt - now) / 1000)
  if (left <= 0) return '已过期'
  const m = Math.floor(left / 60)
  return `${m}:${String(left % 60).padStart(2, '0')}`
}

function Seg<T extends string>({
  label,
  value,
  options,
  onChange,
  disabled,
}: {
  label: string
  value: T
  options: { id: T; label: string }[]
  onChange: (next: T) => void
  disabled?: boolean
}) {
  return (
    <div
      role='group'
      aria-label={label}
      className='flex flex-wrap items-center gap-1.5'
    >
      {options.map((o) => (
        <Button
          key={o.id}
          type='button'
          size='sm'
          aria-pressed={value === o.id}
          disabled={disabled}
          variant='outline'
          className='aria-pressed:border-primary aria-pressed:bg-accent aria-pressed:text-accent-foreground'
          onClick={() => onChange(o.id)}
        >
          {o.label}
        </Button>
      ))}
    </div>
  )
}

function Hint({ children }: { children: React.ReactNode }) {
  return <p className='text-xs text-muted-foreground'>{children}</p>
}

export function CredentialForm({
  vm,
  onCommitted,
  desktopSupported,
  conversion,
  canUseTerminal,
  bindings,
}: {
  vm: Vm
  desktopSupported?: boolean
  /** 凭证落盘后回调，交由调用方决定跳转 / 追踪初装。 */
  onCommitted?: (data: CommitResult, vmId: string, what: string) => void
  conversion?: React.ReactNode
  canUseTerminal: boolean
  bindings: CredentialBindings
}) {
  if (bindings.importSurfaceFor(vm) === 'codex') {
    return (
      <CodexCredentialPanel
        uploadIcon={<bindings.Upload className='size-3.5' aria-hidden />}
        vm={vm}
        onCommitted={onCommitted}
      />
    )
  }
  return (
    <ClaudeCredentialPanel
      key={vm.id}
      vm={vm}
      desktopSupported={desktopSupported}
      onCommitted={onCommitted}
      bindings={bindings}
      conversion={conversion}
      canUseTerminal={canUseTerminal}
    />
  )
}

function ClaudeCredentialPanel({
  vm,
  desktopSupported,
  onCommitted,
  conversion,
  canUseTerminal,
  bindings,
}: {
  vm: Vm
  desktopSupported?: boolean
  onCommitted?: (data: CommitResult, vmId: string, what: string) => void
  conversion?: React.ReactNode
  canUseTerminal: boolean
  bindings: CredentialBindings
}) {
  const {
    authSchemeLabel,
    defaultAuthScheme,
    defaultImportKind,
    defaultImportMethod,
    IMPORT_KINDS,
    importMethodsFor,

    importTypeFor,
    oauthFlavorFor,
    resolveImportMethod,
    setupTokenAuthLinkHint,
    importErrorMessage,
  } = bindings
  const [submitError, setSubmitError] = useState('')
  const mutationKey = ['panel', 'vm', vm.id, 'reauth'] as const
  const qc = useQueryClient()
  const vmId = vm.id

  const [drafts, setDrafts] = useState<
    Partial<
      Record<
        ImportKind,
        {
          method: ImportMethod
          authScheme: AuthScheme
          link: Link
          code: string
          sessionKey: string
        }
      >
    >
  >({})
  const [kind, setKind] = useState<ImportKind>(defaultImportKind)
  const [method, setMethod] = useState<ImportMethod>(() =>
    defaultImportMethod(defaultImportKind())
  )
  // 跟随**面板选中的凭证类型**，不是槽位当前的类型。
  const [authScheme, setAuthScheme] = useState<AuthScheme>(() =>
    defaultAuthScheme(defaultImportKind())
  )
  const [link, setLink] = useState<Link>(EMPTY_LINK)
  const [code, setCode] = useState('')
  const [sessionKey, setSessionKey] = useState('')
  const [apiKey, setApiKey] = useState('')
  const methods = importMethodsFor(kind).filter(
    ({ id }) => id !== 'cc' || canUseTerminal
  )
  const activeMethod = resolveImportMethod(
    kind,
    !canUseTerminal && method === 'cc' ? 'link' : method
  )
  const sig = `${kind}:${activeMethod}`
  const linkReady = !!(link.sessionId && link.authUrl && link.sig === sig)
  const remaining = useCountdown(linkReady ? link.expiresAt : 0)

  function switchKind(next: ImportKind) {
    if (next === kind) return
    setDrafts((prev) => ({
      ...prev,
      [kind]: { method, authScheme, link, code, sessionKey },
    }))
    const draft = drafts[next]
    setSubmitError('')
    setKind(next)
    setMethod(draft?.method ?? defaultImportMethod(next))
    setLink(draft?.link ?? EMPTY_LINK)
    setCode(draft?.code ?? '')
    setSessionKey(draft?.sessionKey ?? '')
    setAuthScheme(draft?.authScheme ?? defaultAuthScheme(next))
  }

  function switchMethod(next: ImportMethod) {
    if (next === method) return
    setSubmitError('')
    setMethod(next)
  }

  const invalidate = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey }),
    ])

  const [terminalActive, setTerminalActive] = useState(false)
  const onMutate = () => setSubmitError('')
  const onError = (e: Error) => {
    const message = importErrorMessage(e)
    setSubmitError(message)
    toast.error(message)
  }
  const gen = useMutation({
    mutationKey,
    mutationFn: (force: boolean) =>
      api<{
        auth_url?: string
        session_id?: string
        expires_at?: number
        proxy_hint?: string | null
        reused?: boolean
      }>(`/api/panel/vms/${encodeURIComponent(vmId)}/oauth/generate-auth-url`, {
        method: 'POST',
        body: JSON.stringify({
          // 必须发下划线风格的 setup_token —— 发 claude_setup_token 会被静默
          // 降级成 CAI PKCE 流程且不报错。
          flavor: oauthFlavorFor(kind, activeMethod),
          force,
        }),
      }),
    onSuccess: (d) => {
      if (!d?.session_id || !d.auth_url)
        throw new Error('未收到完整的授权链接，请重新生成')
      setLink({
        sessionId: String(d.session_id || ''),
        authUrl: String(d.auth_url || ''),
        expiresAt: Number(d.expires_at) || 0,
        proxyHint: String(d.proxy_hint || ''),
        sig,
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
        `/api/panel/vms/${encodeURIComponent(vmId)}/oauth/exchange-code`,
        {
          method: 'POST',
          body: JSON.stringify({
            session_id: link.sessionId,
            code: code.trim(),
            flavor: oauthFlavorFor(kind, activeMethod),
            auth_scheme: authScheme,
          }),
        }
      ),
    onSuccess: async (d) => {
      setDrafts({})
      setCode('')
      setLink(EMPTY_LINK)
      await invalidate()
      if (onCommitted) onCommitted(d, vmId, '换票并同步完成')
      else toast.success('换票完成，已同步到 VM 客户端')
    },
    onMutate,
    onError,
  })

  const importCred = useMutation({
    mutationKey,
    mutationFn: () => {
      const body: Record<string, unknown> = {
        vm_id: vmId,
        auth_scheme: authScheme,
      }
      if (kind === 'apikey') {
        body.type = 'apikey'
        body.api_key = apiKey.trim()
      } else {
        const type = importTypeFor(kind)
        if (type) {
          body.type = type
          body.scope = 'inference'
        }
        const value = sessionKey.trim()
        // 前缀决定分支：sk-ant-sid 走 cookie 换票，否则按 access token 落盘
        if (SESSION_KEY_PREFIX.test(value)) body.session_key = value
        else body.access_token = value
      }
      return api<CommitResult>('/api/panel/vms/import', {
        method: 'POST',
        body: JSON.stringify(body),
      })
    },
    onSuccess: async (d) => {
      // 明文凭证提交后立即丢弃，不回显
      setDrafts({})
      setApiKey('')
      setSessionKey('')
      await invalidate()
      if (onCommitted) onCommitted(d, vmId, '已导入并同步')
      else toast.success('凭证已导入并同步到 VM 客户端')
    },
    onMutate,
    onError,
  })

  const busy = gen.isPending || exchange.isPending || importCred.isPending
  const proxyHint =
    link.proxyHint || (vm.proxy?.host ? proxyNamedLabel(vm.proxy) : '')

  return (
    <div className='space-y-3'>
      <Seg
        label='凭证类型'
        value={kind}
        options={IMPORT_KINDS}
        onChange={switchKind}
        disabled={busy || terminalActive}
      />

      {methods.length ? (
        <Seg
          label='导入方式'
          value={activeMethod}
          options={methods}
          onChange={switchMethod}
          disabled={busy || terminalActive}
        />
      ) : null}

      {submitError && (
        <p role='alert' className='text-sm text-destructive'>
          {submitError}
        </p>
      )}
      {conversion}

      {kind !== 'oauth' ? (
        <div className='space-y-1'>
          <Label htmlFor='cred-auth-scheme'>上游认证</Label>
          <Select
            value={authScheme}
            onValueChange={(v) => setAuthScheme(v as AuthScheme)}
            disabled={busy}
          >
            <SelectTrigger id='cred-auth-scheme' className='w-full sm:w-72'>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value='x_api_key'>
                {authSchemeLabel('x_api_key')}
              </SelectItem>
              <SelectItem value='authorization_bearer'>
                {authSchemeLabel('authorization_bearer')}
              </SelectItem>
            </SelectContent>
          </Select>
          <Hint>
            Claude Console 可用 Authorization: Bearer 调用 Setup Token。兼容上游
            也可改回 x-api-key。
          </Hint>
        </div>
      ) : null}

      {kind === 'apikey' ? (
        <div className='space-y-2'>
          <Label htmlFor='cred-api-key'>Console API Key</Label>
          <Input
            id='cred-api-key'
            type='password'
            autoComplete='off'
            value={apiKey}
            disabled={busy}
            onChange={(e) => setApiKey(e.target.value)}
            placeholder='sk-ant-api03-…'
          />
          <Hint>
            console.anthropic.com 静态密钥，提交后立即从表单清除、不回显。
            不刷新、不跑官方初装。
          </Hint>
          <VmDialogActions pending={busy}>
            <Button
              size='sm'
              disabled={!CONSOLE_KEY_PREFIX.test(apiKey.trim()) || busy}
              loading={importCred.isPending}
              onClick={() =>
                !qc.isMutating({ mutationKey }) && importCred.mutate()
              }
            >
              {importCred.isPending ? '写入中…' : '导入'}
            </Button>
          </VmDialogActions>
          {apiKey.trim() && !CONSOLE_KEY_PREFIX.test(apiKey.trim()) ? (
            <Hint>需要 sk-ant-api03- 开头的 Console API Key。</Hint>
          ) : null}
        </div>
      ) : activeMethod === 'cc' ? (
        <ClaudeLogin
          bindings={bindings}
          vm={vm}
          desktopSupported={desktopSupported}
          disabled={busy}
          onActiveChange={setTerminalActive}
          onLogin={async (result) => {
            const message = 'Claude Code 授权已保存并同步'
            if (onCommitted) onCommitted(result, vmId, message)
            else toast.success(message)
            await invalidate()
          }}
        />
      ) : activeMethod === 'session' ? (
        <div className='space-y-2'>
          <Label htmlFor='cred-session-key'>sessionKey / access token</Label>
          <Input
            id='cred-session-key'
            type='password'
            autoComplete='off'
            value={sessionKey}
            disabled={busy}
            onChange={(e) => setSessionKey(e.target.value)}
            placeholder='sk-ant-sid01-… 或 access token，不会回显'
          />
          <Hint>
            {kind === 'setup-token'
              ? !sessionKey.trim()
                ? 'sessionKey 经槽出口申请完整 OAuth 权限（含 profile、inference、sessions），换票后采集身份。以 Setup Token 模式运行，不跑官方初装；直接粘贴 access token 不增加权限。'
                : SESSION_KEY_PREFIX.test(sessionKey.trim())
                  ? '识别为 sessionKey，将申请完整 OAuth 权限、换票后采集身份，以 Setup Token 模式运行。'
                  : '识别为 access token，将按 Setup Token 直接落盘，不增加权限。'
              : !sessionKey.trim()
                ? 'sk-ant-sid 经槽出口申请完整 OAuth 权限、换票后采集身份；其它值按 access token 直接落盘，不增加权限。'
                : SESSION_KEY_PREFIX.test(sessionKey.trim())
                  ? '识别为 sessionKey，将申请完整 OAuth 权限、换票后采集身份。'
                  : '识别为 access token，将直接落盘，不增加权限。'}
          </Hint>
          <VmDialogActions pending={busy}>
            <Button
              size='sm'
              disabled={!sessionKey.trim() || busy}
              loading={importCred.isPending}
              onClick={() =>
                !qc.isMutating({ mutationKey }) && importCred.mutate()
              }
            >
              {importCred.isPending ? '换票中…' : '导入'}
            </Button>
          </VmDialogActions>
        </div>
      ) : linkReady ? (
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
            <Label htmlFor='cred-code'>授权码</Label>
            <Textarea
              id='cred-code'
              rows={2}
              value={code}
              disabled={busy}
              onChange={(e) => setCode(e.target.value)}
              placeholder='粘贴完整授权码（含 # 后半段）或完整回调链接'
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
              onClick={() =>
                !qc.isMutating({ mutationKey }) && gen.mutate(true)
              }
            >
              重新生成
            </Button>
          </div>
          <Hint>
            {kind === 'setup-token'
              ? setupTokenAuthLinkHint(proxyHint, true)
              : `浏览器须走 ${proxyHint || '同一槽出口'}，支持粘贴 code#state 或完整回调链接。换票后采集身份。`}
          </Hint>
        </div>
      ) : (
        <div className='space-y-2'>
          <Hint>
            {kind === 'setup-token'
              ? setupTokenAuthLinkHint(proxyHint, false)
              : `换票经槽 SOCKS5，浏览器须走 ${proxyHint || '同一 SOCKS5'}。`}
          </Hint>
          <VmDialogActions pending={busy}>
            <Button
              size='sm'
              disabled={busy}
              loading={gen.isPending}
              onClick={() =>
                !qc.isMutating({ mutationKey }) && gen.mutate(false)
              }
            >
              {gen.isPending ? '生成中…' : '生成授权链接'}
            </Button>
          </VmDialogActions>
        </div>
      )}
    </div>
  )
}
