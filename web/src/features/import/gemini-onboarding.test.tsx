import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, expect, test, vi } from 'vitest'
import {
  geminiAccountStatus,
  geminiAuthorizationLabel,
} from '@/lib/gemini-account-status'
import { setSession } from '@/lib/session'
import {
  GeminiOnboardingNotice,
  GeminiOnboardingPanel,
  fetchGeminiOnboarding,
  type GeminiOnboarding,
  onboardingFailedSyncKey,
  onboardingNotice,
  retryGeminiOnboarding,
} from './gemini-onboarding'

const retryClicks = vi.hoisted(() => [] as Array<() => Promise<void>>)
vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      if (props.onClick) retryClicks.push(props.onClick as never)
      return actual.Button(props)
    },
  }
})

function onboarding(
  override: Partial<GeminiOnboarding> = {},
  steps: Partial<GeminiOnboarding['steps']> = {}
): GeminiOnboarding {
  return {
    status: 'running',
    current_step: 'probe_models',
    ...override,
    steps: {
      token_exchange: { status: 'completed' },
      init: {
        status: 'completed',
        email: 'a@example.test',
        project_id: 'proj-1',
      },
      probe_models: { status: 'pending' },
      smoke_chat: { status: 'pending' },
      ...steps,
    },
  }
}

function render(node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>
  )
}

function stepStatus(html: string, step: string) {
  return html.match(
    new RegExp(`data-step="${step}" data-status="([a-z]+)"`)
  )?.[1]
}

const text = (html: string) => html.replace(/<[^>]*>/g, '')

afterEach(() => {
  vi.unstubAllGlobals()
})

test('shows the four steps in order with model count and reply preview', () => {
  const html = render(
    <GeminiOnboardingPanel
      onboarding={onboarding(
        { status: 'completed', current_step: null },
        {
          probe_models: { status: 'completed', models_count: 7 },
          smoke_chat: {
            status: 'completed',
            model: 'gemini-3-flash',
            reply_preview: 'OK',
          },
        }
      )}
    />
  )
  const order = [...html.matchAll(/data-step="([a-z_]+)"/g)].map((m) => m[1])
  expect(order).toEqual([
    'token_exchange',
    'init',
    'probe_models',
    'smoke_chat',
  ])
  const t = text(html)
  expect(t).toContain('1. 授权换票')
  expect(t).toContain('2. 初始化')
  expect(t).toContain('3. 探测模型')
  expect(t).toContain('4. 首次对话验证')
  expect(t).toContain('发现 7 个可用模型')
  expect(t).toContain('gemini-3-flash，回复：OK')
  expect(t).toContain('已放行参与调度')
  expect(t).not.toContain('从失败步重试')
})

test('the current step of a running onboarding shows as running', () => {
  const html = render(<GeminiOnboardingPanel onboarding={onboarding()} />)
  expect(stepStatus(html, 'probe_models')).toBe('running')
  expect(stepStatus(html, 'smoke_chat')).toBe('pending')
  expect(text(html)).toContain('完成前不参与调度')
})

test('a failed step is marked red with its reason, safe links and retry actions', () => {
  const html = render(
    <GeminiOnboardingPanel
      onboarding={onboarding(
        { status: 'failed', current_step: 'init' },
        {
          init: {
            status: 'failed',
            error_code: 'gemini_account_verification_required',
            validation_url:
              'https://accounts.google.com/signin/continue?sarp=1',
            appeal_url: 'https://support.google.com/accounts/answer/40039',
          },
        }
      )}
      onRetry={() => {}}
      onRestartTerminal={() => {}}
    />
  )
  expect(stepStatus(html, 'init')).toBe('failed')
  expect(html).toMatch(
    /data-step="init" data-status="failed" class="[^"]*border-destructive/
  )
  const t = text(html)
  expect(t).toContain('Google 要求先完成账号验证')
  expect(t).toContain('gemini_account_verification_required')
  expect(html).toContain(
    'href="https://accounts.google.com/signin/continue?sarp=1"'
  )
  expect(html).toContain(
    'href="https://support.google.com/accounts/answer/40039"'
  )
  expect(t).toContain('前往 Google 验证')
  expect(t).toContain('提交申诉')
  expect(t).toContain('从失败步重试')
  expect(t).toContain('重新启动授权终端')
  expect(t).toContain('已保存的授权凭据保留')
})

test('failed onboarding step renders real percent-encoded Google validation continue links', () => {
  const realUrl =
    'https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz-123'
  const html = render(
    <GeminiOnboardingPanel
      onboarding={onboarding(
        { status: 'failed', current_step: 'smoke_chat' },
        {
          smoke_chat: {
            status: 'failed',
            error_code: 'gemini_account_verification_required',
            validation_url: realUrl,
          },
        }
      )}
    />
  )
  expect(text(html)).toContain('前往 Google 验证')
  expect(html).toContain('href=')
  expect(html).toContain('accounts.google.com/signin/continue')
})

test('unsafe verification and appeal links are never rendered', () => {
  const html = render(
    <GeminiOnboardingPanel
      onboarding={onboarding(
        { status: 'failed', current_step: 'init' },
        {
          init: {
            status: 'failed',
            error_code: 'gemini_account_verification_required',
            validation_url: 'https://evil.example/accounts.google.com',
            appeal_url: 'javascript:alert(1)',
          },
        }
      )}
    />
  )
  expect(html).not.toContain('evil.example')
  expect(html).not.toContain('javascript:')
  expect(text(html)).not.toContain('前往 Google 验证')
  expect(text(html)).not.toContain('提交申诉')

  const oauthPathHtml = render(
    <GeminiOnboardingPanel
      onboarding={onboarding(
        { status: 'failed', current_step: 'smoke_chat' },
        {
          smoke_chat: {
            status: 'failed',
            error_code: 'gemini_account_verification_required',
            validation_url: 'https://accounts.google.com/o/oauth2/auth?sarp=1',
          },
        }
      )}
    />
  )
  expect(oauthPathHtml).not.toContain('/o/oauth2/')
  expect(text(oauthPathHtml)).not.toContain('前往 Google 验证')
})

test('redacts host text and rejects encoded action parameters', () => {
  for (const field of ['code', 'id_token', 'access_token', 'refresh_token']) {
    const html = render(
      <GeminiOnboardingPanel
        onboarding={onboarding(
          { status: 'failed', current_step: 'smoke_chat' },
          {
            init: {
              status: 'completed',
              email: 'socks5://user:SENTINEL@example.test',
              plan: 'eyJabc.SENTINEL.sig',
            },
            smoke_chat: {
              status: 'failed',
              error_message: JSON.stringify({ [field]: 'SENTINEL' }),
              validation_url:
                'https://accounts.google.com/check?%2563ode=SENTINEL',
              appeal_url: 'https://support.google.com/help?continue=SENTINEL',
            },
          }
        )}
      />
    )
    expect(html).not.toContain('SENTINEL')
    expect(html).not.toContain('href=')
  }
})

test('orphan pending has a resume action and progress fetch failures are visible', () => {
  const html = render(
    <GeminiOnboardingPanel
      onboarding={onboarding({ status: 'pending' })}
      resumable
      retryError='进度读取失败'
    />
  )
  expect(text(html)).toContain('继续接入验证')
  expect(text(html)).toContain('进度读取失败')
})

test('retry posts from_failed to the onboarding retry route', async () => {
  const fetchMock = vi.fn(
    async () =>
      new Response(
        JSON.stringify({
          ok: true,
          data: { started: true, onboarding: null, environment: { id: 'g-1' } },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } }
      )
  )
  const storage = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  })
  setSession('test-session-token')
  vi.stubGlobal('fetch', fetchMock)
  const out = await retryGeminiOnboarding('g-1', true)
  expect(out.started).toBe(true)
  const [url, init] = fetchMock.mock.calls[0] as unknown as [
    string,
    RequestInit,
  ]
  expect(url).toBe('/api/panel/gemini/environments/g-1/onboarding/retry')
  expect(init.method).toBe('POST')
  expect(JSON.parse(String(init.body))).toEqual({ from_failed: true })
  const controller = new AbortController()
  await fetchGeminiOnboarding('g-1', controller.signal)
  const [, get] = fetchMock.mock.calls[1] as unknown as [string, RequestInit]
  expect(get.signal).toBe(controller.signal)
})

test('legacy environments without onboarding are not gated', () => {
  expect(onboardingNotice({ onboarding: undefined })).toBeNull()
  expect(onboardingNotice({ onboarding: null })).toBeNull()
  expect(
    render(<GeminiOnboardingNotice environment={{ id: 'legacy' }} />)
  ).toBe('')
  expect(
    geminiAuthorizationLabel({ auth_state: 'authorized', auth_method: 'oauth' })
  ).toBe('已完成官方 Google 授权')
})

test('gated environments never read as ready in the list', () => {
  const running = onboardingNotice({ onboarding: onboarding() })
  expect(running?.tone).toBe('progress')
  expect(running?.text).toContain('第 3/4 步')
  expect(running?.text).toContain('不参与调度')
  const failed = onboardingNotice({
    onboarding: onboarding(
      { status: 'failed', current_step: 'smoke_chat' },
      {
        smoke_chat: {
          status: 'failed',
          error_code: 'gemini_inference_timeout',
        },
      }
    ),
  })
  expect(failed?.tone).toBe('failed')
  expect(failed?.text).toContain('首次对话验证')
  expect(failed?.text).toContain('首次对话超时')
  expect(
    geminiAuthorizationLabel({
      auth_state: 'authorized',
      auth_method: 'oauth',
      onboarding: { status: 'failed' },
    })
  ).toBe('已完成官方 Google 授权')
  expect(
    geminiAuthorizationLabel({
      auth_state: 'authorized',
      auth_method: 'oauth',
      onboarding: { status: 'pending' },
    })
  ).toBe('已完成官方 Google 授权')
  const html = render(
    <GeminiOnboardingNotice
      environment={{
        id: 'g-1',
        onboarding: onboarding(
          { status: 'failed', current_step: 'probe_models' },
          {
            probe_models: {
              status: 'failed',
              error_code: 'gemini_models_empty',
            },
          }
        ),
      }}
    />
  )
  expect(text(html)).toContain('从失败步重试')
  expect(text(html)).toContain('账号没有可用模型')

  const failedStatus = geminiAccountStatus({
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3-flash'],
    proxy_ready: true,
    schedulable: false,
    availability_state: 'unavailable',
    account_health: { status: 'restricted' },
    onboarding: { status: 'failed' },
  })
  expect(failedStatus.availability).toBe('unavailable')
  expect(failedStatus.tone.text).toBe('受限')

  const runningStatus = geminiAccountStatus({
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3-flash'],
    proxy_ready: true,
    schedulable: false,
    availability_state: 'unavailable',
    account_health: { status: 'initializing' },
    onboarding: { status: 'running' },
  })
  expect(runningStatus.availability).toBe('unavailable')
  expect(runningStatus.tone.text).toBe('初始化中')
})

test('failed smoke_chat step and notice render fallback validation_url when step omits it', () => {
  const verifyUrl =
    'https://accounts.google.com/v3/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7&authuser'
  const ob = onboarding(
    { status: 'failed', current_step: 'smoke_chat' },
    {
      probe_models: { status: 'completed', models_count: 4 },
      smoke_chat: {
        status: 'failed',
        error_code: 'gemini_account_verification_required',
        error_message: 'Verify your account to continue.',
      },
    }
  )
  const panelHtml = render(
    <GeminiOnboardingPanel onboarding={ob} fallbackValidationUrl={verifyUrl} />
  )
  expect(panelHtml).toContain('前往 Google 验证')
  expect(panelHtml).toContain('sarp=1&amp;scc=1')

  const noticeHtml = render(
    <GeminiOnboardingNotice
      environment={{
        id: 'g-1',
        onboarding: ob,
        validation_url: verifyUrl,
      }}
    />
  )
  expect(noticeHtml).toContain('前往 Google 验证')
  expect(noticeHtml).toContain('首次对话验证')

  const appealUrl = 'https://support.google.com/accounts/contact/disabled2'
  const suspendedOb = onboarding(
    { status: 'failed', current_step: 'smoke_chat' },
    {
      probe_models: { status: 'completed', models_count: 4 },
      smoke_chat: {
        status: 'failed',
        error_code: 'gemini_account_suspended',
        error_message: 'Your account has been suspended.',
      },
    }
  )
  const appealNoticeHtml = render(
    <GeminiOnboardingNotice
      environment={{
        id: 'g-2',
        onboarding: suspendedOb,
        appeal_url: appealUrl,
      }}
    />
  )
  expect(appealNoticeHtml).toContain('提交申诉')
  expect(appealNoticeHtml).toContain(appealUrl)

  const timeoutOb = onboarding(
    { status: 'failed', current_step: 'smoke_chat' },
    {
      probe_models: { status: 'completed', models_count: 4 },
      smoke_chat: {
        status: 'failed',
        error_code: 'gemini_inference_timeout',
        error_message: 'Timed out.',
      },
    }
  )
  const staleTimeoutNoticeHtml = render(
    <GeminiOnboardingNotice
      environment={{
        id: 'g-3',
        onboarding: timeoutOb,
        validation_url: verifyUrl,
        appeal_url: appealUrl,
      }}
    />
  )
  expect(staleTimeoutNoticeHtml).not.toContain('前往 Google 验证')
  expect(staleTimeoutNoticeHtml).not.toContain('提交申诉')
})

test('onboardingFailedSyncKey detects failure transitions and newly recovered action URLs', () => {
  expect(onboardingFailedSyncKey(null, null)).toBeNull()
  expect(
    onboardingFailedSyncKey(
      onboarding({ status: 'running', current_step: 'smoke_chat' }),
      null
    )
  ).toBeNull()
  expect(
    onboardingFailedSyncKey(
      onboarding({ status: 'completed', current_step: null }),
      null
    )
  ).toBeNull()

  const failedNoUrl = onboarding(
    { status: 'failed', current_step: 'smoke_chat', run_id: 'run-1' },
    {
      probe_models: { status: 'completed', models_count: 4 },
      smoke_chat: {
        status: 'failed',
        error_code: 'gemini_account_verification_required',
        error_message: 'Verify your account to continue.',
      },
    }
  )
  const keyNoUrl = onboardingFailedSyncKey(failedNoUrl, {}, 'run-1')
  expect(keyNoUrl).toBe('run-1:smoke_chat:false:false')

  const keyWithRecoveredUrl = onboardingFailedSyncKey(
    failedNoUrl,
    {
      validation_url:
        'https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini',
    },
    'run-1'
  )
  expect(keyWithRecoveredUrl).toBe('run-1:smoke_chat:true:false')
  expect(keyWithRecoveredUrl).not.toBe(keyNoUrl)
})

test('ignores a second retry click while the first request is still in flight', async () => {
  let fail!: (error: Error) => void
  const fetchMock = vi.fn(
    () => new Promise<Response>((_resolve, reject) => (fail = reject))
  )
  const storage = new Map<string, string>()
  vi.stubGlobal('location', { pathname: '/', search: '' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  })
  setSession('test-session-token')
  vi.stubGlobal('fetch', fetchMock)
  retryClicks.length = 0
  render(
    <GeminiOnboardingNotice
      environment={{
        id: 'g-1',
        onboarding: onboarding(
          { status: 'failed', current_step: 'probe_models' },
          { probe_models: { status: 'failed' } }
        ),
      }}
    />
  )
  const retry = retryClicks[retryClicks.length - 1]
  const first = retry()
  void retry()
  await new Promise((r) => setTimeout(r, 0))
  expect(fetchMock).toHaveBeenCalledTimes(1)

  // 失败后放开，可以再试
  fail(new Error('offline'))
  await first
  void retry()
  await new Promise((r) => setTimeout(r, 0))
  expect(fetchMock).toHaveBeenCalledTimes(2)
})
