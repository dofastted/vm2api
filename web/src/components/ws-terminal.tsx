import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from 'react'
import { FitAddon } from '@xterm/addon-fit'
import { Terminal } from '@xterm/xterm'
import '@xterm/xterm/css/xterm.css'
import { api } from '@/lib/api'
import {
  captureLoginAuthUrl,
  formatTerminalCloseNote,
  isGeminiOfficialLogin,
  loginAuthUrl,
  loginTerminalRows,
  parseTerminalFrame,
  reconnectTerminalSocket,
  terminalPastePlan,
  type LoginAuthProvider,
  type LoginCommit,
} from '@/lib/login-terminal'
import { apiBase } from '@/lib/session'
import {
  eraseEcho,
  SLASH_IDLE,
  type SlashLine,
  slashInput,
} from '@/lib/slash-line'
import { Button } from '@/components/ui/button'

type Phase = 'connecting' | 'open' | 'closed'

/** 快捷指令可调用面板接口，或在空提示符发送槽内命令。 */
export type SlashCommand = {
  name: string
  desc: string
} & (
  | { run: () => Promise<string[]>; input?: never }
  | { input: string; run?: never }
)

const RED = '\x1b[31m'
const DIM = '\x1b[2m'
const RESET = '\x1b[0m'
const HEARTBEAT_INTERVAL_MS = 15_000
const PING_FRAME = JSON.stringify({ t: 'ping' })

/** 调用方指令 + 内置 `/help` `/clear`；没有调用方指令时不启用快捷指令。 */
function withBuiltins(own: SlashCommand[]): SlashCommand[] {
  if (!own.length) return []
  const list: SlashCommand[] = [
    ...own,
    {
      name: '/help',
      desc: '列出快捷指令',
      run: async () =>
        list.map((c) => `  ${c.name.padEnd(10)}${DIM}${c.desc}${RESET}`),
    },
    { name: '/clear', desc: '清屏', run: async () => [] },
  ]
  return list
}

/**
 * xterm ↔ WebSocket ↔ 远端 TTY（集群节点 SSH shell / 槽容器 exec）。浏览器
 * 不能在 WebSocket 握手上带 Authorization，所以每次连接先用面板会话换一张
 * 30s 一次性 ticket。传入 `commands` 时启用 `/` 快捷指令与按钮栏。
 */
export type LoginTerminalHandle = {
  paste: (text: string) => boolean
  focus: () => void
  reconnect?: () => void
}

export const WsTerminal = forwardRef<
  LoginTerminalHandle,
  {
    ticketPath: string
    socketPath: string
    commands?: SlashCommand[]
    startupCommand?: string
    officialLogin?: boolean
    authProvider?: LoginAuthProvider
    onCliBin?: (path: string) => void
    onConnectionChange?: (connected: boolean) => void
    canReconnect?: boolean
    onReconnect?: () => void
    fontSize?: number
    onLogin?: (result: LoginCommit) => void
    onAuthUrl?: (url: string) => void
    onAuthError?: (message: string) => void
  }
>(function WsTerminal(
  {
    ticketPath,
    socketPath,
    commands,
    startupCommand,
    officialLogin,
    authProvider = 'claude',
    onCliBin,
    onConnectionChange,
    canReconnect = true,
    onReconnect,
    fontSize,
    onLogin,
    onAuthUrl,
    onAuthError,
  },
  ref
) {
  const hostRef = useRef<HTMLDivElement>(null)
  const termRef = useRef<Terminal | null>(null)
  const connectedRef = useRef(false)
  const sendRef = useRef<(data: string, userInput?: boolean) => void>(() => {})
  const pendingMessagesRef = useRef<string[]>([])
  const lineRef = useRef<SlashLine>(SLASH_IDLE)
  const busyRef = useRef(false)
  const commandsRef = useRef<SlashCommand[]>([])
  const shellPromptRef = useRef(false)
  const [phase, setPhase] = useState<Phase>('connecting')
  const [note, setNote] = useState('')
  const [session, setSession] = useState(0)
  const [running, setRunning] = useState('')
  const wsRef = useRef<WebSocket | null>(null)
  const mountedRef = useRef(true)
  const cancelReconnectRef = useRef<(() => void) | null>(null)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
      cancelReconnectRef.current?.()
      cancelReconnectRef.current = null
    }
  }, [])

  useEffect(() => {
    commandsRef.current = commands || []
  }, [commands])

  /**
   * `echoed` = 终端里已本地回显的指令字符数（键入触发）；按钮触发为 0，
   * 由这里补写指令名，看起来同手敲一致。
   */
  const execute = useCallback(async (name: string, echoed: number) => {
    const term = termRef.current
    const cmd = withBuiltins(commandsRef.current).find((c) => c.name === name)
    if (!term || !cmd || busyRef.current) return
    if (term.buffer.active.type !== 'normal' || !shellPromptRef.current) {
      setNote('请先退出前台程序，返回 shell 后再执行快捷指令')
      return
    }
    const line = lineRef.current
    // 按钮触发时 shell 行里若已有半截输入，执行完不能替它按回车。
    const shellLineEmpty = echoed > 0 || line.clean || line.buf !== null
    if (!echoed && line.buf !== null) term.write(eraseEcho(line.buf.length))
    lineRef.current = shellLineEmpty ? SLASH_IDLE : line
    if (cmd.input) {
      if (!shellLineEmpty || !shellPromptRef.current) {
        setNote('请先退出前台程序并清空输入，再执行槽内指令')
        return
      }
      if (echoed) term.write(eraseEcho(echoed))
      sendRef.current(`${cmd.input}\r`)
      return
    }
    if (name === '/clear') {
      if (echoed) term.write(eraseEcho(echoed))
      term.clear()
      return
    }
    if (echoed) term.write('\r\n')
    else if (shellLineEmpty) term.write(`${DIM}${name}${RESET}\r\n`)
    else term.write(`\r\n${DIM}${name}${RESET}\r\n`)
    busyRef.current = true
    setRunning(name)
    let rows: string[]
    try {
      rows = await cmd.run!()
    } catch (err) {
      rows = [`${RED}✗ ${(err as Error).message}${RESET}`]
    } finally {
      busyRef.current = false
      setRunning('')
    }
    // 指令跑的时候终端可能已被关掉或重开。
    if (termRef.current !== term) return
    for (const row of rows) term.write(`${row}\r\n`)
    // 空行回车只让 shell 重画提示符。
    if (shellLineEmpty) sendRef.current('\r')
  }, [])

  const onReconnectRef = useRef(onReconnect)
  onReconnectRef.current = onReconnect
  const onLoginRef = useRef(onLogin)
  onLoginRef.current = onLogin
  const onAuthUrlRef = useRef(onAuthUrl)
  onAuthUrlRef.current = onAuthUrl
  const onAuthErrorRef = useRef(onAuthError)
  onAuthErrorRef.current = onAuthError
  const onCliBinRef = useRef(onCliBin)
  onCliBinRef.current = onCliBin
  const onConnectionRef = useRef(onConnectionChange)
  onConnectionRef.current = onConnectionChange
  useEffect(() => {
    const host = hostRef.current
    if (!host) return
    let seenUrl = ''
    let urlTail = ''
    let loginConfirmed = false
    let framedError = false
    const decoder = officialLogin ? new TextDecoder() : null
    const publishUrl = (url: string) => {
      if (!url || url === seenUrl || loginConfirmed || framedError) return
      seenUrl = url
      onAuthUrlRef.current?.(url)
      if (isGeminiOfficialLogin(officialLogin, authProvider))
        termRef.current?.focus()
    }
    const term = new Terminal({
      cursorBlink: true,
      fontSize: fontSize ?? (officialLogin ? 17 : 13),
      lineHeight: 1.15,
      fontFamily:
        'ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace',
      scrollback: 5000,
      theme: { background: '#0b0d10' },
      windowOptions: { getWinSizeChars: true, getCellSizePixels: true },
    })
    shellPromptRef.current = false
    term.parser.registerOscHandler(133, (data) => {
      shellPromptRef.current = data === 'A'
      if (data === 'A') lineRef.current = SLASH_IDLE
      return true
    })
    term.parser.registerOscHandler(52, (data) => {
      const payload = data.split(';').pop() || ''
      if (!payload || payload === '?') return true
      try {
        const text = atob(payload)
        if (officialLogin) publishUrl(loginAuthUrl(text, true, authProvider))
        else void navigator.clipboard?.writeText(text).catch(() => {})
      } catch {
        /* CLI copy is best-effort; the URL stays selectable. */
      }
      return true
    })
    const userInputPendingRef = { current: false }
    term.attachCustomKeyEventHandler((event) => {
      const isPasteShortcut =
        event.type === 'keydown' &&
        (event.ctrlKey || event.metaKey) &&
        !event.altKey &&
        event.key.toLowerCase() === 'v'
      if (
        event.type === 'keydown' &&
        !isPasteShortcut &&
        ![
          'Alt',
          'CapsLock',
          'Control',
          'Fn',
          'Meta',
          'NumLock',
          'ScrollLock',
          'Shift',
        ].includes(event.key)
      ) {
        userInputPendingRef.current = true
      }
      if (
        event.type !== 'keydown' ||
        !(event.ctrlKey || event.metaKey) ||
        event.altKey ||
        event.key.toLowerCase() !== 'v'
      ) {
        return true
      }
      const selected = term.getSelection()
      if (!selected) return false
      event.preventDefault()
      void navigator.clipboard
        ?.readText()
        .then((text) => {
          if (text && termRef.current === term) {
            userInputPendingRef.current = true
            term.paste(text)
          }
        })
        .catch(() => {})
      return false
    })
    const fit = new FitAddon()
    term.loadAddon(fit)
    term.open(host)
    const fitTerminal = () => {
      if (host.clientWidth > 0 && host.clientHeight > 0) fit.fit()
    }
    const initialFit = requestAnimationFrame(fitTerminal)
    termRef.current = term
    lineRef.current = SLASH_IDLE
    setPhase('connecting')
    connectedRef.current = false
    onConnectionRef.current?.(false)
    setNote('')

    let ws: WebSocket | null = null
    let heartbeatTimer: ReturnType<typeof setInterval> | null = null
    let disposed = false
    const stopHeartbeat = () => {
      if (heartbeatTimer !== null) {
        clearInterval(heartbeatTimer)
        heartbeatTimer = null
      }
    }
    const sendPing = () => {
      if (disposed || ws?.readyState !== WebSocket.OPEN) return
      ws.send(PING_FRAME)
    }
    const onVisibilityChange = () => {
      if (document.visibilityState === 'visible') sendPing()
    }
    const onOnline = () => {
      sendPing()
    }
    document.addEventListener('visibilitychange', onVisibilityChange)
    window.addEventListener('online', onOnline)
    pendingMessagesRef.current = []
    const send = (msg: unknown) => {
      const input = msg as { t?: string; d?: string }
      if (input.t === 'd' && /[\r\n]/.test(input.d || ''))
        shellPromptRef.current = false
      const payload = JSON.stringify(msg)
      if (ws?.readyState === WebSocket.OPEN) {
        ws.send(payload)
        return
      }
      // Do not queue input while the native login session is disconnected.
      if (officialLogin && input.t === 'd') return
      if (!ws || ws.readyState === WebSocket.CONNECTING) {
        const pending = pendingMessagesRef.current
        if (pending.length < 512) pending.push(payload)
      }
    }
    sendRef.current = (d, userInput = false) =>
      send({ t: 'd', d, ...(userInput ? { user: true } : {}) })
    const onData = term.onData((d) => {
      const userInput = userInputPendingRef.current
      userInputPendingRef.current = false
      // 指令执行中丢弃键入：否则 shell 回显会和输出交错，结束时的回车还会把它执行掉。
      if (busyRef.current) return
      const step = slashInput(
        lineRef.current,
        d,
        withBuiltins(commandsRef.current)
          .filter((c) => !c.input || shellPromptRef.current)
          .map((c) => c.name),
        term.buffer.active.type === 'normal' && shellPromptRef.current
      )
      lineRef.current = step.line
      for (const a of step.actions) {
        if (a.kind === 'echo') term.write(a.data)
        else if (a.kind === 'shell')
          send({ t: 'd', d: a.data, ...(userInput ? { user: true } : {}) })
        else void execute(a.name, a.echoed)
      }
    })
    const onResize = term.onResize(({ cols, rows }) =>
      send({
        t: 'r',
        c: cols,
        r: loginTerminalRows(rows, officialLogin, authProvider),
      })
    )
    const observer = new ResizeObserver(fitTerminal)
    observer.observe(host)
    api<{ ticket: string; cli_bin?: string }>(ticketPath, {
      method: 'POST',
      body: officialLogin ? JSON.stringify({ login: true }) : undefined,
    })
      .then(({ ticket, cli_bin }) => {
        if (disposed) return
        if (cli_bin) onCliBinRef.current?.(cli_bin)
        const base = new URL(apiBase() || window.location.origin)
        base.protocol = base.protocol === 'https:' ? 'wss:' : 'ws:'
        base.pathname = socketPath
        base.search = new URLSearchParams({
          ticket,
          cols: String(term.cols),
          rows: String(
            loginTerminalRows(term.rows, officialLogin, authProvider)
          ),
          ...(officialLogin ? { login: '1' } : {}),
        }).toString()
        ws = new WebSocket(base.toString())
        wsRef.current = ws
        ws.binaryType = 'arraybuffer'
        ws.onopen = () => {
          if (disposed) return
          connectedRef.current = true
          onConnectionRef.current?.(true)
          setPhase('open')
          stopHeartbeat()
          heartbeatTimer = setInterval(sendPing, HEARTBEAT_INTERVAL_MS)
          for (const payload of pendingMessagesRef.current) ws?.send(payload)
          pendingMessagesRef.current = []
          if (!officialLogin) term.focus()
          if (startupCommand && !officialLogin)
            send({ t: 'd', d: `${startupCommand}\r` })
        }
        ws.onmessage = (e) => {
          if (disposed) return
          if (typeof e.data !== 'string') {
            const bytes = new Uint8Array(e.data as ArrayBuffer)
            term.write(bytes)
            if (decoder) {
              const found = captureLoginAuthUrl(
                urlTail,
                decoder.decode(bytes, { stream: true }),
                authProvider
              )
              urlTail = found.pending
              publishUrl(found.url)
            }
            return
          }
          const msg = parseTerminalFrame(e.data)
          if (msg?.t === 'pong') return
          if (
            msg?.t === 'exit' &&
            !(officialLogin && (framedError || loginConfirmed))
          ) {
            setNote(`会话退出（code ${msg.code ?? '—'}）`)
          }
          if (msg?.t === 'login' && officialLogin && !loginConfirmed) {
            loginConfirmed = true
            connectedRef.current = false
            term.options.disableStdin = true
            setNote('凭证已同步')
            onLoginRef.current?.(msg.result)
          }
          if (msg?.t === 'error') {
            framedError = true
            if (officialLogin) {
              connectedRef.current = false
              onConnectionRef.current?.(false)
              term.options.disableStdin = true
              onAuthErrorRef.current?.(msg.message)
            }
            setNote(msg.message)
          }
        }
        ws.onclose = (event) => {
          if (wsRef.current === ws) wsRef.current = null
          if (disposed) return
          stopHeartbeat()
          connectedRef.current = false
          onConnectionRef.current?.(false)
          pendingMessagesRef.current = []
          if (!framedError && !(officialLogin && loginConfirmed)) {
            const closeNote = formatTerminalCloseNote(event, !!officialLogin)
            if (closeNote) {
              setNote((previous) => previous || closeNote)
            }
          }
          setPhase('closed')
        }
      })
      .catch((err: Error) => {
        if (disposed) return
        pendingMessagesRef.current = []
        setNote(err.message)
        setPhase('closed')
      })

    return () => {
      connectedRef.current = false
      onConnectionRef.current?.(false)
      disposed = true
      stopHeartbeat()
      document.removeEventListener('visibilitychange', onVisibilityChange)
      window.removeEventListener('online', onOnline)
      cancelAnimationFrame(initialFit)
      observer.disconnect()
      onData.dispose()
      onResize.dispose()
      cancelReconnectRef.current?.()
      cancelReconnectRef.current = null
      if (wsRef.current === ws) wsRef.current = null
      ws?.close()
      pendingMessagesRef.current = []
      sendRef.current = () => {}
      termRef.current = null
      term.dispose()
    }
  }, [
    ticketPath,
    socketPath,
    session,
    execute,
    startupCommand,
    officialLogin,
    authProvider,
    fontSize,
  ])

  const triggerReconnect = useCallback(() => {
    if (!mountedRef.current || cancelReconnectRef.current) return
    connectedRef.current = false
    let active = true
    const clearPending = () => {
      active = false
      cancel()
    }
    const cancel = reconnectTerminalSocket({
      socket: wsRef.current,
      isMounted: () => mountedRef.current,
      onBeforeReconnect: () => onReconnectRef.current?.(),
      onReconnect: () => {
        active = false
        if (cancelReconnectRef.current === clearPending) {
          cancelReconnectRef.current = null
        }
        setSession((n) => n + 1)
      },
    })
    if (active && mountedRef.current) {
      cancelReconnectRef.current = clearPending
    }
  }, [])

  useImperativeHandle(
    ref,
    () => ({
      paste(text) {
        const value = String(text || '')
        if (
          !value ||
          !termRef.current ||
          !connectedRef.current ||
          wsRef.current?.readyState !== WebSocket.OPEN
        ) {
          return false
        }
        const plan = terminalPastePlan(value, officialLogin, authProvider)
        if (!plan) return false
        if (plan.kind === 'gemini-frame') {
          sendRef.current(plan.input, true)
        } else {
          termRef.current.paste(plan.text)
          sendRef.current(plan.submit)
          if (plan.focus) termRef.current.focus()
        }
        return true
      },
      focus() {
        termRef.current?.focus()
      },
      reconnect: triggerReconnect,
    }),
    [authProvider, officialLogin, triggerReconnect]
  )
  return (
    <div className='flex h-full min-h-0 flex-col gap-2'>
      <div
        className={`flex flex-wrap items-center justify-between gap-2 text-xs ${officialLogin ? 'text-zinc-400' : 'text-muted-foreground'}`}
      >
        <span
          role={officialLogin ? 'status' : undefined}
          className='min-w-0 wrap-anywhere'
        >
          {phase === 'connecting'
            ? '连接中…'
            : phase === 'open'
              ? `已连接${note ? ` · ${note}` : ''}`
              : `已断开${note ? ` · ${note}` : ''}`}
        </span>
        <div className='flex flex-wrap items-center gap-1.5'>
          {commands?.map((c) => (
            <Button
              key={c.name}
              size='sm'
              variant='outline'
              className='h-7 font-mono text-xs'
              title={c.desc}
              disabled={phase !== 'open' || !!running}
              onClick={() => {
                void execute(c.name, 0)
                termRef.current?.focus()
              }}
            >
              {running === c.name ? `${c.name}…` : c.name}
            </Button>
          ))}
          {phase === 'closed' && canReconnect ? (
            <Button
              size='sm'
              variant='outline'
              className='h-7'
              onClick={triggerReconnect}
            >
              {officialLogin ? '重新连接并生成链接' : '重新打开'}
            </Button>
          ) : null}
        </div>
      </div>
      <div
        ref={hostRef}
        className={`h-full min-h-0 min-w-0 flex-1 overflow-hidden bg-[#0b0d10] p-1 ${officialLogin ? '' : 'rounded-md border'}`}
      />
    </div>
  )
})
