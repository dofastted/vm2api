import { useEffect, useRef, useState } from 'react'
import RFB from '@novnc/novnc'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { apiBase } from '@/lib/session'
import { Button } from '@/components/ui/button'

type Phase = 'connecting' | 'open' | 'closed' | 'error'

export type NoVncPasteResult = 'sent' | 'fallback_clipboard' | false

export type NoVncHandle = {
  paste: (text: string) => NoVncPasteResult
  focus: () => void
}

const XK_Control_L = 0xffe3
const XK_v = 0x0076
const XK_Return = 0xff0d
const XK_Tab = 0xff09

const UNICODE_KEYSYM_OFFSET = 0x01000000
const TYPE_TEXT_MAX = 1000

const IS_MAC =
  typeof navigator !== 'undefined' &&
  (/mac|iPhone|iPad|iPod/i.test(navigator.platform || '') ||
    /Macintosh/.test(navigator.userAgent || ''))

const LOCAL_ZOOM_CODES = new Set(['Equal', 'Minus', 'Digit0'])

const FIRST_CONNECT_RETRY_MS = 1500
const FIRST_CONNECT_MAX_RETRIES = 12

const isEditable = (t: EventTarget | null): boolean => {
  const n = t as HTMLElement | null
  return (
    !!n &&
    (n.tagName === 'INPUT' || n.tagName === 'TEXTAREA' || n.isContentEditable)
  )
}

const hasNonLatin1 = (text: string): boolean => {
  for (const ch of text) {
    if ((ch.codePointAt(0) ?? 0) > 0xff) return true
  }
  return false
}

const decodeCutText = (text: string): string => {
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) > 0xff) return text
  }
  return new TextDecoder('utf-8').decode(
    Uint8Array.from(text, (c) => c.charCodeAt(0))
  )
}

const overrideProp = (
  e: KeyboardEvent,
  prop: string,
  value: string | boolean
) => {
  Object.defineProperty(e, prop, { get: () => value })
}

const remapCmdToCtrl = (e: KeyboardEvent) => {
  if (e.code === 'MetaLeft' || e.code === 'MetaRight') {
    overrideProp(
      e,
      'code',
      e.code === 'MetaLeft' ? 'ControlLeft' : 'ControlRight'
    )
    overrideProp(e, 'key', 'Control')
  }
  overrideProp(e, 'metaKey', false)
  overrideProp(e, 'ctrlKey', true)
}

export function NoVncViewer({
  ticketPath,
  socketPath,
  active = true,
  onPhase,
  onClipboard,
  handleRef,
}: {
  ticketPath: string
  socketPath: string
  active?: boolean
  onPhase?: (phase: Phase, detail?: string) => void
  onClipboard?: (text: string) => void
  handleRef?: React.MutableRefObject<NoVncHandle | null>
}) {
  const hostRef = useRef<HTMLDivElement>(null)
  const [phase, setPhase] = useState<Phase>('connecting')
  const [detail, setDetail] = useState('')
  const [reconnects, setReconnects] = useState(0)
  const activeRef = useRef(active)
  activeRef.current = active
  const onPhaseRef = useRef(onPhase)
  onPhaseRef.current = onPhase
  const onClipboardRef = useRef(onClipboard)
  onClipboardRef.current = onClipboard
  const remoteClipRef = useRef('')
  const pasteTimerRef = useRef<number | null>(null)
  const pasteFallbackAtRef = useRef(0)

  useEffect(() => {
    if (!active && pasteTimerRef.current != null) {
      clearTimeout(pasteTimerRef.current)
      pasteTimerRef.current = null
    }
  }, [active])

  useEffect(() => {
    const host = hostRef.current
    if (!host) return
    let disposed = false
    let rfb: RFB | null = null
    let connected = false
    let opened = false
    let retryTimer: number | null = null
    const report = (p: Phase, d = '') => {
      if (disposed) return
      setPhase(p)
      setDetail(d)
      onPhaseRef.current?.(p, d)
    }
    report('connecting')

    const injectCtrlV = () => {
      if (!rfb) return
      rfb.sendKey(XK_Control_L, 'ControlLeft', true)
      rfb.sendKey(XK_v, 'KeyV', true)
      rfb.sendKey(XK_v, 'KeyV', false)
      rfb.sendKey(XK_Control_L, 'ControlLeft', false)
    }

    const typeText = (text: string) => {
      if (!rfb) return
      for (const ch of text) {
        const cp = ch.codePointAt(0) ?? 0
        if (cp === 0x0a) rfb.sendKey(XK_Return, null)
        else if (cp === 0x09) rfb.sendKey(XK_Tab, null)
        else if (cp < 0x20 || cp === 0x7f)
          continue
        else rfb.sendKey(cp <= 0xff ? cp : UNICODE_KEYSYM_OFFSET | cp, null)
      }
    }

    const sendPaste = (text: string): NoVncPasteResult => {
      if (!rfb || !connected || !text) return false
      if (text === remoteClipRef.current) {
        injectCtrlV()
        return 'sent'
      }
      if (hasNonLatin1(text)) {
        if (text.length > TYPE_TEXT_MAX) {
          toast.warning('文本过长，改走剪贴板通道，非 Latin-1 字符会变 ?')
          rfb.clipboardPasteFrom(text)
          injectCtrlV()
          return 'fallback_clipboard'
        }
        typeText(text)
        return 'sent'
      }
      rfb.clipboardPasteFrom(text)
      injectCtrlV()
      return 'sent'
    }

    const onHostKeyDown = (e: KeyboardEvent) => {
      if (!rfb) return
      if (isEditable(e.target)) return
      // Do not preventDefault(): browser paste event must still fire for sendPaste().
      if ((e.metaKey || e.ctrlKey) && e.code === 'KeyV') {
        e.stopImmediatePropagation()
        if (pasteTimerRef.current != null) clearTimeout(pasteTimerRef.current)
        pasteFallbackAtRef.current = 0
        pasteTimerRef.current = window.setTimeout(() => {
          pasteTimerRef.current = null
          pasteFallbackAtRef.current = Date.now()
          injectCtrlV()
        }, 80)
        return
      }
      if (IS_MAC && e.metaKey) remapCmdToCtrl(e)
    }
    const onHostKeyUp = (e: KeyboardEvent) => {
      if (!rfb || !IS_MAC) return
      if (e.code === 'MetaLeft' || e.code === 'MetaRight') remapCmdToCtrl(e)
    }
    host.addEventListener('keydown', onHostKeyDown, true)
    host.addEventListener('keyup', onHostKeyUp, true)

    const onDocPaste = (e: ClipboardEvent) => {
      if (!activeRef.current || !rfb || !connected) return
      if (isEditable(e.target)) return
      const text = e.clipboardData?.getData('text/plain') ?? ''
      e.preventDefault()
      if (pasteTimerRef.current != null) {
        clearTimeout(pasteTimerRef.current)
        pasteTimerRef.current = null
        sendPaste(text)
        return
      }
      if (Date.now() - pasteFallbackAtRef.current < 500) {
        return
      }
      sendPaste(text)
    }
    const onDocCopy = (e: ClipboardEvent) => {
      if (!activeRef.current || !rfb || !connected) return
      if (isEditable(e.target)) return
      if ((document.getSelection()?.toString().length ?? 0) > 0) return
      if (!remoteClipRef.current) return
      e.preventDefault()
      e.clipboardData?.setData('text/plain', remoteClipRef.current)
    }
    const onDocKeyDown = (e: KeyboardEvent) => {
      if (!activeRef.current || !rfb || !connected) return
      if (!IS_MAC || !e.metaKey) return
      if (isEditable(e.target)) return
      if (LOCAL_ZOOM_CODES.has(e.code)) e.preventDefault()
    }
    document.addEventListener('paste', onDocPaste)
    document.addEventListener('copy', onDocCopy)
    document.addEventListener('keydown', onDocKeyDown, true)

    const connect = (attempt: number) => {
      api<{ ticket: string }>(ticketPath, { method: 'POST' })
        .then(({ ticket }) => {
          if (disposed) return
          const url = new URL(apiBase() || window.location.origin)
          url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
          url.pathname = socketPath
          url.search = new URLSearchParams({ ticket }).toString()
          rfb = new RFB(host, url.toString(), {
            shared: true,
            wsProtocols: ['binary'],
          })
          rfb.scaleViewport = true
          rfb.resizeSession = false
          rfb.background = 'rgb(24, 24, 27)'
          rfb.addEventListener('connect', () => {
            connected = true
            opened = true
            report('open')
            if (activeRef.current) rfb?.focus({ preventScroll: true })
          })
          rfb.addEventListener('disconnect', (e) => {
            connected = false
            const clean = (e as CustomEvent<{ clean?: boolean }>).detail?.clean
            if (!opened) {
              if (attempt < FIRST_CONNECT_MAX_RETRIES) {
                report(
                  'connecting',
                  `桌面正在启动，正在重新连接（第 ${attempt + 2} 次）…`
                )
                retryTimer = window.setTimeout(() => {
                  retryTimer = null
                  if (!disposed) connect(attempt + 1)
                }, FIRST_CONNECT_RETRY_MS)
                return
              }
              report(
                'error',
                attempt
                  ? `连接中断（已自动重试 ${attempt} 次，桌面容器仍未就绪）`
                  : '连接中断'
              )
              return
            }
            report(clean ? 'closed' : 'error', clean ? '' : '连接中断')
          })
          rfb.addEventListener('clipboard', (e) => {
            const text = decodeCutText(
              (e as CustomEvent<{ text?: string }>).detail?.text ?? ''
            )
            const prev = remoteClipRef.current
            remoteClipRef.current = text
            onClipboardRef.current?.(text)
            if (
              activeRef.current &&
              text &&
              text !== prev &&
              window.isSecureContext &&
              navigator.clipboard &&
              document.hasFocus()
            ) {
              navigator.clipboard
                .writeText(text)
                .then(() => toast.success('桌面剪贴板已同步到本机'))
                .catch(() => {
                })
            }
          })
          if (handleRef)
            handleRef.current = {
              paste: (text) => sendPaste(text),
              focus: () => rfb?.focus({ preventScroll: true }),
            }
        })
        .catch((err: unknown) =>
          report('error', err instanceof Error ? err.message : String(err))
        )
    }
    connect(0)
    return () => {
      disposed = true
      if (retryTimer != null) clearTimeout(retryTimer)
      if (pasteTimerRef.current != null) {
        clearTimeout(pasteTimerRef.current)
        pasteTimerRef.current = null
      }
      if (handleRef) handleRef.current = null
      host.removeEventListener('keydown', onHostKeyDown, true)
      host.removeEventListener('keyup', onHostKeyUp, true)
      document.removeEventListener('paste', onDocPaste)
      document.removeEventListener('copy', onDocCopy)
      document.removeEventListener('keydown', onDocKeyDown, true)
      rfb?.disconnect()
    }
  }, [ticketPath, socketPath, handleRef, reconnects])

  return (
    <div className='relative h-full w-full overflow-hidden rounded-md bg-zinc-900'>
      <div ref={hostRef} className='h-full w-full' />
      {phase !== 'open' ? (
        <div className='absolute inset-0 flex items-center justify-center text-xs text-zinc-300'>
          {phase === 'connecting'
            ? detail || '正在连接桌面…（首次启用需拉取桌面镜像，可能较慢）'
            : null}
          {phase === 'closed' ? '桌面已断开' : null}
          {phase === 'error' ? `桌面不可用：${detail}` : null}
          {phase === 'closed' || phase === 'error' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='ms-2 h-7'
              onClick={() => setReconnects(reconnects + 1)}
            >
              重新连接
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}
