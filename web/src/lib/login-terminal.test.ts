import { describe, expect, it } from 'vitest'
import {
  captureLoginAuthUrl,
  formatTerminalCloseNote,
  loginAuthCode,
  loginAuthUrl,
  parseTerminalFrame,
} from './login-terminal'

const url = 'https://claude.com/cai/oauth/authorize?code=true&state=abc'
const shortUrl =
  'https://claude.ai/oauth/authorize?z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'

describe('login terminal shortcuts', () => {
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

    // Non-auth OSC-8 links fall back to ANSI-stripped plain text.
    const fallbackText =
      `\x1b]8;;https://docs.anthropic.com\x07docs\x1b]8;;\x07 ` +
      `\x1b[94m${url.replace('&state=', '&\x1b[39m\r\n\x1b[94mstate=')}\x1b[39m\r\n`
    expect(captureLoginAuthUrl('', fallbackText).url).toBe(url)
  })

  it('rejects truncated short tokens, disallowed origins/paths, and malformed URLs without throwing', () => {
    // 26-char truncated visible line from 60-col wrap and 43-char boundary (needs >= 44)
    expect(
      loginAuthUrl(
        'https://claude.ai/oauth/authorize?I3LzGmeKD8DuhU5fq-rWsF04-s'
      )
    ).toBe('')
    expect(
      loginAuthUrl(`https://claude.ai/oauth/authorize?${'a'.repeat(43)}`)
    ).toBe('')
    // Bare token with invalid character
    expect(
      loginAuthUrl(`https://claude.ai/oauth/authorize?z-${'a'.repeat(42)}~`)
    ).toBe('')
    // First query param has '=' and no state
    expect(
      loginAuthUrl(
        'https://claude.ai/oauth/authorize?foo=bar&z-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde'
      )
    ).toBe('')
    // Disallowed host / path / port / userinfo (single-rule violations)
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
    // Malformed URLs must return '' without throwing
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
})
