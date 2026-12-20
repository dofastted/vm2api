import { useEffect, useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Copy, ExternalLink, SquareTerminal } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { loginAuthCode, type LoginCommit } from '@/lib/login-terminal'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import type { LoginTerminalHandle } from '@/components/ws-terminal-lazy'
import type { CredentialBindings } from './credential-panel'
import { prepareLoginTerminal } from './login-terminal-start'
import { VmDialogActions } from './vm-dialog-actions'

/**
 * Native CC obtains the grant; the panel importer remains its owner.
 */
export function ClaudeLogin({
  bindings: { WsTerminal, Keyboard, importErrorMessage },
  vm,
  disabled,
  desktopSupported,
  onActiveChange,
  onLogin,
}: {
  bindings: Pick<
    CredentialBindings,
    'WsTerminal' | 'Keyboard' | 'importErrorMessage'
  >
  vm: Vm
  disabled?: boolean
  desktopSupported?: boolean
  onActiveChange?: (active: boolean) => void
  onLogin: (result: LoginCommit) => void | Promise<void>
}) {
  const [expanded, setExpanded] = useState(false)
  const [cliBin, setCliBin] = useState('')
  const [url, setUrl] = useState('')
  const [callback, setCallback] = useState('')
  const [connected, setConnected] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const [committed, setCommitted] = useState(false)
  const terminal = useRef<LoginTerminalHandle>(null)
  const root = `/api/panel/vms/${encodeURIComponent(vm.id)}`
  const start = useMutation({ mutationFn: () => prepareLoginTerminal(vm) })
  const code = loginAuthCode(callback)
  const canSubmit = connected && !committed
  const usableUrl = canSubmit ? url : ''

  // Backstop for a stalled commit: the backend reads the grant and imports the
  // credential over the node SSH link; if that link wedges, no terminal frame
  // ever arrives and `submitted` would stay pending forever.
  useEffect(() => {
    if (!submitted || committed) return
    const timer = setTimeout(() => {
      setSubmitted(false)
      toast.error('等待凭证确认超时，请检查实例凭证状态后重试')
    }, 5 * 60_000)
    return () => clearTimeout(timer)
  }, [submitted, committed])

  function expand(next: boolean) {
    onActiveChange?.(next)
    setExpanded(next)
    setCallback('')
    if (next) {
      setCommitted(false)
      resetConnection()
      start.mutate()
    }
  }

  function resetConnection() {
    setConnected(false)
    setCliBin('')
    setUrl('')
    setSubmitted(false)
  }

  function submitCode() {
    if (!canSubmit || !code || submitted || !terminal.current?.paste(code)) {
      return
    }
    setSubmitted(true)
  }

  return (
    <div className='space-y-2'>
      <p className='text-xs text-muted-foreground'>
        使用随 CRAG 发布的官方 Claude Code 交互登录，凭证由面板保存与同步。
        {desktopSupported
          ? '生成链接后可打开「浏览器桌面」完成登录，再切回粘贴授权码。'
          : null}
      </p>
      <VmDialogActions pending={submitted || start.isPending}>
        <Button
          type='button'
          size='sm'
          variant={expanded ? 'outline' : 'default'}
          disabled={disabled || start.isPending || submitted}
          onClick={() => expand(!expanded)}
        >
          <SquareTerminal className='size-4' aria-hidden='true' />
          {expanded ? '放弃本次授权' : '生成授权链接'}
        </Button>
      </VmDialogActions>
      {expanded ? (
        <section
          aria-label='Claude Code 授权'
          className='flex flex-col gap-0 overflow-hidden rounded-lg border'
        >
          <header className='flex shrink-0 flex-col gap-2 border-b px-4 py-3'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <h3 className='text-sm font-semibold'>Claude Code 授权</h3>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={submitted || start.isPending}
                onClick={() => expand(false)}
              >
                {committed ? '完成收起' : '收起（放弃本次授权）'}
              </Button>
            </div>
            <p className='text-xs wrap-anywhere text-muted-foreground'>
              {vm.name || vm.id}：打开链接完成授权，然后将授权码粘贴回来。
            </p>
            {committed ? (
              <p role='status' className='text-sm font-medium text-primary'>
                凭证已保存并同步到当前实例，可以收起此面板。
              </p>
            ) : null}
          </header>
          <div className='grid min-w-0 shrink-0 gap-4 px-4 py-4 md:grid-cols-2'>
            <div className='min-w-0 space-y-2'>
              <Label htmlFor='native-auth-url'>授权链接</Label>
              <Input
                id='native-auth-url'
                readOnly
                value={usableUrl}
                placeholder={
                  committed
                    ? '授权已完成'
                    : '正在启动 Claude Code 生成授权链接…'
                }
                className='h-10 min-w-0 font-mono text-base md:text-sm'
              />
              <div className='flex flex-wrap items-center gap-2'>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  disabled={!usableUrl}
                  onClick={async () => {
                    // 纯 HTTP 面板没有 navigator.clipboard（secure-context only），
                    // copyText 会回落到 execCommand；失败时给出可操作指引。
                    if (await copyText(usableUrl)) {
                      toast.success('已复制授权链接')
                    } else {
                      toast.error('复制失败，请选中输入框中的链接手动复制')
                    }
                  }}
                >
                  <Copy className='size-4' aria-hidden='true' />
                  复制链接
                </Button>
                {usableUrl ? (
                  <Button asChild size='sm' variant='outline'>
                    <a href={usableUrl} target='_blank' rel='noreferrer'>
                      <ExternalLink className='size-4' aria-hidden='true' />
                      打开授权页
                    </a>
                  </Button>
                ) : null}
              </div>
              <p className='text-xs text-muted-foreground'>
                请在使用当前实例所绑代理出口的浏览器中打开链接。
              </p>
            </div>
            <form
              autoComplete='off'
              className='min-w-0 space-y-2'
              onSubmit={(event) => {
                event.preventDefault()
                submitCode()
              }}
            >
              <Label htmlFor='native-auth-code'>授权码或回调链接</Label>
              <Input
                id='native-auth-code'
                type='password'
                value={callback}
                onChange={(event) => setCallback(event.target.value)}
                placeholder='完整 code#state 或回调链接'
                autoComplete='off'
                spellCheck={false}
                disabled={submitted || committed}
                aria-invalid={!!callback.trim() && !code}
                aria-describedby='native-auth-code-help'
                className='h-10 min-w-0 font-mono text-base md:text-sm'
              />
              <Button
                type='submit'
                size='sm'
                disabled={!canSubmit || !code || submitted}
              >
                {submitted ? '正在等待凭证确认…' : '提交授权码'}
              </Button>
              <p
                id='native-auth-code-help'
                role='status'
                className='text-xs text-muted-foreground'
              >
                {callback.trim() && !code
                  ? '需要包含 state 的完整授权码，或 Claude 授权页返回的回调链接。'
                  : submitted
                    ? '面板确认保存并同步前，请保持本页打开（可切换 tab，不要收起面板）。'
                    : '可按 Enter 提交，也可直接在下方终端输入。'}
              </p>
            </form>
          </div>
          <div
            aria-label='原生 Claude Code 交互终端'
            className='flex h-[clamp(12rem,32dvh,24rem)] min-h-0 w-full min-w-0 shrink-0 flex-col border-t bg-[#0b0d10] px-3 py-3 text-zinc-100 sm:px-5'
          >
            <div className='mb-2 flex shrink-0 items-center gap-3 text-sm'>
              <div className='min-w-0 flex-1'>
                <p className='font-mono'>claude auth login</p>
                {cliBin ? (
                  <p
                    className='truncate font-mono text-xs text-zinc-400'
                    title={cliBin}
                  >
                    {cliBin}
                  </p>
                ) : null}
              </div>
              {expanded && start.isSuccess ? (
                <Button
                  type='button'
                  variant='ghost'
                  className='shrink-0 text-zinc-300 hover:bg-zinc-800 hover:text-white'
                  onClick={() => terminal.current?.focus()}
                >
                  <Keyboard className='size-4' aria-hidden='true' />
                  <span className='sr-only sm:not-sr-only'>聚焦终端</span>
                </Button>
              ) : null}
            </div>
            {start.isError ? (
              <div className='space-y-2'>
                <p role='alert' className='text-sm wrap-anywhere'>
                  {importErrorMessage(start.error)}
                </p>
                <Button type='button' size='sm' onClick={() => start.mutate()}>
                  重试准备终端
                </Button>
              </div>
            ) : expanded && start.isSuccess ? (
              <WsTerminal
                ref={terminal}
                ticketPath={`${root}/shell-ticket`}
                socketPath={`${root}/shell`}
                officialLogin
                fontSize={14}
                onCliBin={setCliBin}
                onConnectionChange={(next) => {
                  setConnected(next)
                  if (!next) setSubmitted(false)
                }}
                canReconnect={!committed}
                onReconnect={resetConnection}
                onAuthUrl={(next) => {
                  setUrl(next)
                  setSubmitted(false)
                }}
                onLogin={(result) => {
                  setSubmitted(false)
                  setCommitted(true)
                  setCallback('')
                  void onLogin(result)
                }}
              />
            ) : (
              <p role='status' className='text-sm text-zinc-300'>
                正在准备登录终端…
              </p>
            )}
          </div>
        </section>
      ) : null}
    </div>
  )
}
