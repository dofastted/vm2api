import { describe, expect, it, vi } from 'vitest'
import {
  captureLoginAuthUrl,
  createLoginUrlPublisher,
  GEMINI_AUTH_LINK_TIMEOUT_MS,
  geminiAuthWaitMessage,
  formatTerminalCloseNote,
  isGeminiOfficialLogin,
  loginTerminalInput,
  loginAuthCode,
  loginAuthUrl,
  loginTerminalRows,
  parseTerminalFrame,
  reconnectTerminalSocket,
  terminalPastePlan,
} from './login-terminal'

const url = 'https://claude.com/cai/oauth/authorize?code=true&state=abc'
const shortUrl =
  'https://claude.ai/oauth/authorize?z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'

describe('login terminal shortcuts', () => {
  it('shows a recovery action when a connected Gemini login never emits a link', () => {
    expect(GEMINI_AUTH_LINK_TIMEOUT_MS).toBe(30_000)
    expect(geminiAuthWaitMessage(false, false)).toContain('正在连接')
    expect(geminiAuthWaitMessage(false, true)).toContain('30 秒')
    expect(geminiAuthWaitMessage(false, true)).toContain('重启终端')
    expect(geminiAuthWaitMessage(true, false)).toContain('正在等待')
    expect(geminiAuthWaitMessage(true, true)).toContain('30 秒')
    expect(geminiAuthWaitMessage(true, true)).toContain('重启终端')
  })

  it('keeps enough PTY rows for the official login pager on small screens', () => {
    expect(loginTerminalRows(9, true, 'gemini')).toBe(200)
    expect(loginTerminalRows(30, true, 'gemini')).toBe(200)
    expect(loginTerminalRows(200, true, 'gemini')).toBe(200)
    expect(loginTerminalRows(9, true, 'claude')).toBe(9)
    expect(loginTerminalRows(9, false, 'gemini')).toBe(9)
  })

  it('submits a pasted login code and Enter as one terminal input frame', () => {
    expect(loginTerminalInput('code\r\n')).toBe('code\r')
  })

  it('keeps Claude official login on xterm bracketed paste and separate Enter', () => {
    expect(isGeminiOfficialLogin(true, 'claude')).toBe(false)
    expect(terminalPastePlan('code\r\n', true, 'claude')).toEqual({
      kind: 'xterm-paste',
      text: 'code',
      submit: '\r',
      focus: false,
    })
  })

  it('uses the single-frame input only for Gemini official login', () => {
    expect(isGeminiOfficialLogin(true, 'gemini')).toBe(true)
    expect(terminalPastePlan('code\r\n', true, 'gemini')).toEqual({
      kind: 'gemini-frame',
      input: 'code\r',
    })
    expect(terminalPastePlan('code\r\n', false, 'claude')).toEqual({
      kind: 'xterm-paste',
      text: 'code',
      submit: '\r',
      focus: true,
    })
  })

  it('extracts the authorize URL from terminal text', () => {
    expect(loginAuthUrl(`Browser didn't open? ${url}\nPaste code`)).toBe(url)
    expect(loginAuthUrl('https://example.com/nope')).toBe('')
    expect(captureLoginAuthUrl('', url).url).toBe('')
  })
  it('joins an authorize URL split across terminal frames', () => {
    const cut = url.indexOf('oauth')
    const first = captureLoginAuthUrl(
      '',
      `If the browser didn't open, visit: ${url.slice(0, cut)}`
    )
    expect(first.url).toBe('')
    const second = captureLoginAuthUrl(first.pending, url.slice(cut, -1))
    expect(second.url).toBe('')
    const third = captureLoginAuthUrl(
      second.pending,
      `${url.slice(-1)}\r\nPaste code here if prompted >`
    )
    expect(third.url).toBe(url)
  })

  it('handles line wrapping and terminal control sequences', () => {
    const wrapped = url.replace('&state=', '&\r\nstate=')
    expect(captureLoginAuthUrl('', `\x1b]8;;${wrapped}\x07\x1b[0m`).url).toBe(
      url
    )
    expect(
      captureLoginAuthUrl(
        '',
        'https://claude.com/cai/oauth/authorize?code=true&\r\n'
      ).url
    ).toBe('')
  })

  it('extracts short claude.ai authorize URLs without state, including OSC 8 wrapping', () => {
    expect(
      loginAuthUrl(`If the browser didn't open, visit:\n${shortUrl}`)
    ).toBe(shortUrl)
    expect(
      captureLoginAuthUrl(
        '',
        `\x1b]8;;${shortUrl}\x07\x1b[94m${shortUrl}\x1b[39m\x1b]8;;\x07\r\nPaste code here if prompted >`
      ).url
    ).toBe(shortUrl)

    const cut = shortUrl.indexOf('z-') + 10
    const first = captureLoginAuthUrl('', `\x1b]8;;${shortUrl.slice(0, cut)}`)
    expect(first.url).toBe('')
    const second = captureLoginAuthUrl(
      first.pending,
      `${shortUrl.slice(cut)}\x07`
    )
    expect(second.url).toBe(shortUrl)

    expect(loginAuthUrl('https://claude.ai/oauth/authorize?z-short')).toBe('')
    expect(loginAuthUrl('https://claude.ai/oauth/authorize?code=true')).toBe('')
  })

  it('extracts Claude Code 2.1.337 short and full authorize URLs across domains and bitmap prefixes', () => {
    const authLoginShort =
      'https://claude.ai/oauth/authorize?z--8jxG4IflCgeHra-yi9yKU0oMEtEtSK_0N6m4r0yy2Q'
    const authLoginEmail =
      'https://claude.ai/oauth/authorize?z-KXFbi_xFEDDfp3EJGxX1z-wcc-pNVY7tjgLM9nADA_k&login_hint=test%40example.com'
    const setupTokenShort =
      'https://claude.ai/oauth/authorize?I8x4brTN34T9bSq2d8ekYc_AG6b1e4OIHmoalhDWDK7I'
    const consoleShort =
      'https://platform.claude.com/oauth/authorize?T-fDQFFzyb6otXYgI0XTrd9UZX-1lyx2P2EATo9PBIGyI'

    expect(
      loginAuthUrl(
        `If the browser didn't open, visit:\r\n\x1b]8;;${authLoginShort}\x07\x1b[94m${authLoginShort}\x1b[39m\x1b]8;;\x07\r\n`
      )
    ).toBe(authLoginShort)
    expect(
      loginAuthUrl(
        `If the browser didn't open, visit:\r\n\x1b]8;;${authLoginEmail}\x07\x1b[94m${authLoginEmail}\x1b[39m\x1b]8;;\x07\r\n`
      )
    ).toBe(authLoginEmail)
    expect(loginAuthUrl(`Visit ${authLoginEmail}\n`)).toBe(authLoginEmail)
    expect(
      loginAuthUrl(
        `\x1b]8;id=1arxrot;${setupTokenShort}\x07\x1b[38;2;153;153;153m${setupTokenShort}\x1b[39m\x1b]8;;\x07`
      )
    ).toBe(setupTokenShort)
    expect(loginAuthUrl(`Visit ${setupTokenShort}\n`)).toBe(setupTokenShort)
    expect(
      loginAuthUrl(
        `\x1b]8;;${consoleShort}\x07\x1b[94m${consoleShort}\x1b[39m\x1b]8;;\x07`
      )
    ).toBe(consoleShort)
    expect(loginAuthUrl(`Visit ${consoleShort}\n`)).toBe(consoleShort)
  })

  it('prefers complete OSC-8 links (BEL and ST) over narrow-terminal wrapped visible text', () => {
    const wrappedSetupToken =
      'https://claude.ai/oauth/authorize?I3LzGmeKD8DuhU5fq-rWsF04-s5u80h_R3nNQVAeS19M'
    const narrowPty =
      `\x1b]8;id=fykjms;${wrappedSetupToken}\x07` +
      `\x1b[38;5;246mhttps://claude.ai/oauth/authorize?I3LzGmeKD8DuhU5fq-rWsF04-s\x1b[39m\x1b]8;;\x07\r\r\n` +
      `\x1b]8;id=fykjms;${wrappedSetupToken}\x07` +
      `\x1b[38;5;246m5u80h_R3nNQVAeS19M\x1b[39m\x1b]8;;\x07\r\r\n`
    expect(loginAuthUrl(narrowPty)).toBe(wrappedSetupToken)
    expect(captureLoginAuthUrl('', narrowPty).url).toBe(wrappedSetupToken)

    const fullWithHint =
      'https://claude.ai/oauth/authorize?z-KXFbi_xFEDDfp3EJGxX1z-wcc-pNVY7tjgLM9nADA_k&login_hint=test%40example.com'
    const truncatedVisible =
      'https://claude.ai/oauth/authorize?z-KXFbi_xFEDDfp3EJGxX1z-wcc-pNVY7tjgLM9nADA_k&login_hi'
    const wrappedWithValidPrefix = `\x1b]8;id=abc;${fullWithHint}\x07\x1b[94m${truncatedVisible}\x1b[39m\x1b]8;;\x07\r\n`
    expect(loginAuthUrl(wrappedWithValidPrefix)).toBe(fullWithHint)

    const stTerminated = `\x1b]8;id=st1;${fullWithHint}\x1b\\\x1b[94m${truncatedVisible}\x1b[39m\x1b]8;;\x1b\\`
    expect(loginAuthUrl(stTerminated)).toBe(fullWithHint)
    expect(captureLoginAuthUrl('', stTerminated).url).toBe(fullWithHint)

    const fallbackText =
      `\x1b]8;;https://docs.anthropic.com\x07docs\x1b]8;;\x07 ` +
      `\x1b[94m${url.replace('&state=', '&\x1b[39m\r\n\x1b[94mstate=')}\x1b[39m\r\n`
    expect(captureLoginAuthUrl('', fallbackText).url).toBe(url)
  })

  it('rejects truncated short tokens, disallowed origins/paths, and malformed URLs without throwing', () => {
    expect(
      loginAuthUrl(
        'https://claude.ai/oauth/authorize?I3LzGmeKD8DuhU5fq-rWsF04-s'
      )
    ).toBe('')
    expect(
      loginAuthUrl(`https://claude.ai/oauth/authorize?${'a'.repeat(43)}`)
    ).toBe('')
    expect(
      loginAuthUrl(`https://claude.ai/oauth/authorize?z-${'a'.repeat(42)}~`)
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://claude.ai/oauth/authorize?foo=bar&z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://evil.claude.ai/oauth/authorize?z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://claude.com/oauth/authorize?z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://claude.ai/cai/oauth/authorize?z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        '\x1b]8;;https://claude.ai:8443/oauth/authorize?state=abc\x07click\x1b]8;;\x07'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        '\x1b]8;;https://user@claude.ai/oauth/authorize?state=abc\x07click\x1b]8;;\x07'
      )
    ).toBe('')
    expect(() =>
      loginAuthUrl(
        '\x1b]8;;https://claude.ai:99999/oauth/authorize?state=abc\x07\x1b]8;;https://[::1/oauth/authorize?state=abc\x07'
      )
    ).not.toThrow()
    expect(
      loginAuthUrl(
        '\x1b]8;;https://claude.ai:99999/oauth/authorize?state=abc\x07'
      )
    ).toBe('')
  })

  it('accepts only a code and its state', () => {
    expect(loginAuthCode(' code#state ')).toBe('code#state')
    expect(loginAuthCode('code only')).toBe('')
    expect(loginAuthCode('code#state#extra')).toBe('')
    expect(loginAuthCode('code#sta\x1bte')).toBe('')
  })

  it('normalizes only recognized callback links with exactly one safe code and state', () => {
    const callback = 'https://platform.claude.com/oauth/code/callback'
    expect(loginAuthCode(`${callback}?state=abc&code=oauth%2Dcode`)).toBe(
      'oauth-code#abc'
    )
    expect(
      loginAuthCode(
        'https://console.anthropic.com/oauth/code/callback?code=valid&state=abc'
      )
    ).toBe('valid#abc')
    expect(loginAuthCode(`${callback}?code=abc%0Dexit&state=abc`)).toBe('')
    expect(loginAuthCode(`${callback}?code=valid&state=abc&state=xyz`)).toBe('')
    expect(
      loginAuthCode(`${callback}?error=access_denied&code=valid&state=abc`)
    ).toBe('')
    expect(
      loginAuthCode(
        'https://platform.claude.com.example.test/oauth/code/callback?code=valid&state=abc'
      )
    ).toBe('')
  })

  it('confirms commits only on an explicit successful login frame', () => {
    const result = {
      official_cc_bootstrap: {
        scheduled: false,
        reason: 'already_initialized',
      },
    }
    expect(
      parseTerminalFrame(JSON.stringify({ t: 'login', ok: true, ...result }))
    ).toEqual({ t: 'login', result })
    expect(parseTerminalFrame('{"t":"error","message":"凭证未同步"}')).toEqual({
      t: 'error',
      message: '凭证未同步',
    })
    expect(parseTerminalFrame('{"t":"exit","code":0}')).toEqual({
      t: 'exit',
      code: 0,
    })
    expect(parseTerminalFrame('{"t":"pong"}')).toEqual({ t: 'pong' })
    expect(parseTerminalFrame('{"t":"login","ok":false}')).toBeNull()
    expect(parseTerminalFrame('{"t":"login"}')).toBeNull()
    expect(parseTerminalFrame('not JSON')).toBeNull()
  })

  it('formats WebSocket close diagnostics with code and optional reason', () => {
    expect(
      formatTerminalCloseNote({ code: 1006, reason: '', wasClean: false }, true)
    ).toBe('终端连接中断，请重新连接（code 1006）')
    expect(
      formatTerminalCloseNote(
        { code: 1011, reason: 'upstream timeout', wasClean: false },
        true
      )
    ).toBe('终端连接中断，请重新连接（code 1011：upstream timeout）')
    expect(
      formatTerminalCloseNote({ code: 1000, reason: '', wasClean: true }, true)
    ).toBe('授权未确认（code 1000）')
    expect(
      formatTerminalCloseNote(
        { code: 1006, reason: '', wasClean: false },
        false
      )
    ).toBe('终端连接中断（code 1006）')
    expect(
      formatTerminalCloseNote({ code: 1000, reason: '', wasClean: true }, false)
    ).toBe('')
    expect(
      formatTerminalCloseNote(
        { code: 1001, reason: 'going away', wasClean: true },
        false
      )
    ).toBe('code 1001：going away')
  })

  it('extracts Google OAuth URLs and normalizes callback/code backfill for Gemini agy CLI', () => {
    const gUrl =
      'https://accounts.google.com/o/oauth2/auth?client_id=test-client&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&code_challenge_method=S256&code_challenge=c1&state=s1'
    const split = gUrl.indexOf('&response_type=')
    const first = captureLoginAuthUrl('', gUrl.slice(0, split), 'gemini')
    expect(first.url).toBe('')
    const second = captureLoginAuthUrl(
      first.pending,
      gUrl.slice(split),
      'gemini'
    )
    expect(second.url).toBe('')
    expect(captureLoginAuthUrl(second.pending, '\r\n', 'gemini').url).toBe(gUrl)
    expect(captureLoginAuthUrl(second.pending, '\r\n', 'claude').url).toBe('')
    expect(
      loginAuthUrl(`\x1b]8;;${gUrl}\x07Sign in\x1b]8;;\x07`, true, 'gemini')
    ).toBe(gUrl)
    expect(
      captureLoginAuthUrl(
        '',
        `Open URL: ${gUrl}\r\nEnter authorization code: `,
        'gemini'
      ).url
    ).toBe(gUrl)
    expect(
      loginAuthUrl(
        'https://claude.ai/oauth/authorize?state=wrong',
        true,
        'gemini'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://accounts.google.com/o/oauth2/auth?client_id=test-client',
        true,
        'gemini'
      )
    ).toBe('')
    expect(
      loginAuthUrl(
        'https://accounts.google.com/o/oauth2/auth?client_id=test-client&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&code_challenge=c1',
        true,
        'gemini'
      )
    ).toBe('')
    expect(
      loginAuthCode(
        'https://antigravity.google/oauth-callback?code=4%2F0AanRRtest_code&scope=email&state=s1',
        'gemini'
      )
    ).toBe('4/0AanRRtest_code')
    expect(loginAuthCode('4/0AanRRrawCode123', 'gemini')).toBe(
      '4/0AanRRrawCode123'
    )
    expect(
      loginAuthCode(
        'https://antigravity.google/oauth-callback?error=access_denied',
        'gemini'
      )
    ).toBe('')
    expect(loginAuthCode(gUrl, 'gemini')).toBe('')
    expect(loginAuthCode('bad code with spaces', 'gemini')).toBe('')
    expect(
      parseTerminalFrame(
        JSON.stringify({
          t: 'login',
          ok: false,
          environment: { id: 'gemini-1' },
        })
      )
    ).toBeNull()
    expect(
      parseTerminalFrame(
        JSON.stringify({
          t: 'login',
          ok: true,
          environment: { id: 'gemini-1', auth_state: 'authorized' },
        })
      )
    ).toEqual({
      t: 'login',
      result: { environment: { id: 'gemini-1', auth_state: 'authorized' } },
    })
  })

  it.each([66, 27])(
    'keeps a Gemini callback draft when an 80-column terminal repaints at %i columns',
    (cols) => {
      const full =
        'https://accounts.google.com/o/oauth2/auth?redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&code_challenge=sample&state=sample-end'
      let draft = ''
      const onUrl = vi.fn(() => {
        draft = ''
      })
      const publish = createLoginUrlPublisher('gemini', onUrl)
      let tail = ''
      const receive = (chunk: string) => {
        const result = captureLoginAuthUrl(tail, chunk, 'gemini')
        tail = result.pending
        publish(result.url)
      }
      receive(`\x1b]8;;${full}\x07Open\x1b]8;;\x07`)
      draft = 'https://antigravity.google/oauth-callback?code=sample-pending'
      receive(`\x1b[2J\x1b[H${' '.repeat(cols * 200)}\x1b[H`)
      receive(`${full.slice(0, -5)}\r\n${full.slice(-5)}\r\n`)
      receive(`\x1b]8;;${full}\x07Open\x1b]8;;\x07`)
      expect(onUrl.mock.calls).toEqual([[full]])
      expect(draft).toBe(
        'https://antigravity.google/oauth-callback?code=sample-pending'
      )
      const next = full.replace('sample-end', 'another-attempt')
      receive(`\x1b]8;;${next}\x07`)
      expect(onUrl).toHaveBeenLastCalledWith(next)
      expect(draft).toBe('')
    }
  )

  it('extracts Gemini OAuth URLs from the v2 endpoint across frames and OSC-8', () => {
    const geminiV2Url =
      'https://accounts.google.com/o/oauth2/v2/auth?client_id=test-client&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=test-state&code_challenge=test-challenge'
    const cut = geminiV2Url.indexOf('&response_type=')
    const first = captureLoginAuthUrl('', geminiV2Url.slice(0, cut), 'gemini')
    expect(first.url).toBe('')
    const second = captureLoginAuthUrl(
      first.pending,
      geminiV2Url.slice(cut),
      'gemini'
    )
    expect(second.url).toBe('')
    expect(captureLoginAuthUrl(second.pending, '\r\n', 'gemini').url).toBe(
      geminiV2Url
    )
    expect(loginAuthUrl(`\x1b]8;;${geminiV2Url}\x07`, true, 'gemini')).toBe(
      geminiV2Url
    )
  })

  it('waits for close event or bounded timeout before reconnecting an open/connecting WebSocket', () => {
    vi.useFakeTimers()
    try {
      const createMockSocket = (initialReadyState: number) => {
        const listeners = new Set<() => void>()
        let closeCalls = 0
        return {
          readyState: initialReadyState,
          get closeCalls() {
            return closeCalls
          },
          get listenerCount() {
            return listeners.size
          },
          close() {
            closeCalls += 1
            if (this.readyState === 0 || this.readyState === 1) {
              this.readyState = 2
            }
          },
          addEventListener(_type: 'close', listener: () => void) {
            listeners.add(listener)
          },
          removeEventListener(_type: 'close', listener: () => void) {
            listeners.delete(listener)
          },
          emitClose() {
            this.readyState = 3
            for (const fn of [...listeners]) {
              listeners.delete(fn)
              fn()
            }
          },
        }
      }

      const openWs = createMockSocket(1)
      let beforeCount = 0
      let reconnectCount = 0
      reconnectTerminalSocket({
        socket: openWs,
        onBeforeReconnect: () => {
          beforeCount += 1
        },
        onReconnect: () => {
          reconnectCount += 1
        },
      })
      expect(beforeCount).toBe(1)
      expect(openWs.closeCalls).toBe(1)
      expect(reconnectCount).toBe(0)
      vi.advanceTimersByTime(1400)
      expect(reconnectCount).toBe(0)
      openWs.emitClose()
      expect(reconnectCount).toBe(1)
      expect(openWs.listenerCount).toBe(0)

      const connectingWs = createMockSocket(0)
      let timeoutReconnects = 0
      reconnectTerminalSocket({
        socket: connectingWs,
        onReconnect: () => {
          timeoutReconnects += 1
        },
      })
      expect(connectingWs.closeCalls).toBe(1)
      vi.advanceTimersByTime(1499)
      expect(timeoutReconnects).toBe(0)
      vi.advanceTimersByTime(1)
      expect(timeoutReconnects).toBe(1)
      expect(connectingWs.listenerCount).toBe(0)
      connectingWs.emitClose()
      expect(timeoutReconnects).toBe(1)

      const unmountingWs = createMockSocket(1)
      let unmountedReconnects = 0
      let mounted = true
      const cancel = reconnectTerminalSocket({
        socket: unmountingWs,
        isMounted: () => mounted,
        onReconnect: () => {
          unmountedReconnects += 1
        },
      })
      mounted = false
      cancel()
      unmountingWs.emitClose()
      vi.advanceTimersByTime(2000)
      expect(unmountedReconnects).toBe(0)
      expect(unmountingWs.listenerCount).toBe(0)

      let immediateCount = 0
      reconnectTerminalSocket({
        socket: null,
        onReconnect: () => {
          immediateCount += 1
        },
      })
      const closedWs = createMockSocket(3)
      reconnectTerminalSocket({
        socket: closedWs,
        onReconnect: () => {
          immediateCount += 1
        },
      })
      expect(immediateCount).toBe(2)
      expect(closedWs.closeCalls).toBe(0)
    } finally {
      vi.useRealTimers()
    }
  })
})
