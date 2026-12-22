import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, test } from 'vitest'
import type { GeminiEnvironment } from './gemini-environments'
import { GeminiTestPanel } from './gemini-test-panel'

const environment: GeminiEnvironment = {
  id: 'fixture-environment',
  name: 'Fixture',
  proxy_id: 'fixture-proxy',
  auth_method: 'oauth',
  auth_state: 'authorized',
  proxy_ready: true,
  runtime_ready: false,
  billing_ready: false,
  kernel_version: '0.3.0-rc.3',
  created_at: null,
  updated_at: null,
  models_discovered: true,
  models: ['fixture-model'],
  account: null,
}

function modelPullDisabled(override: Partial<GeminiEnvironment>) {
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={{ ...environment, ...override }} />
    </QueryClientProvider>
  )
  const buttons = [...html.matchAll(/<button\b([^>]*)>([\s\S]*?)<\/button>/g)]
  const pull = buttons.find(
    (match) => match[2].replace(/<[^>]*>/g, '').trim() === '拉取模型'
  )
  if (!pull) throw new Error('Model discovery control is absent')
  return /(?:^|\s)disabled(?:[=\s]|$)/.test(pull[1])
}

test('imported OAuth credentials cannot enable CLI model discovery despite an authorized marker and cached models', () => {
  expect(modelPullDisabled({ oauth_imported: true })).toBe(true)
})

test('official OAuth and API-key discovery do not depend on hardcoded runtime or billing readiness flags', () => {
  expect(modelPullDisabled({ oauth_imported: false })).toBe(false)
  expect(modelPullDisabled({ auth_method: 'api_key' })).toBe(false)
})

test('discovery remains blocked by explicit authorization or proxy failures', () => {
  expect(modelPullDisabled({ auth_state: 'reauth_required' })).toBe(true)
  expect(modelPullDisabled({ proxy_ready: false })).toBe(true)
})

test('unbound CRAGGemini seat warns before OAuth test chat without blocking model discovery', () => {
  const unbound: GeminiEnvironment = {
    ...environment,
    crag_license: {
      product: 'craggemini',
      status: 'unlicensed',
      valid: false,
      seat_required: true,
      code: 'license_required',
    },
  }
  expect(modelPullDisabled({ crag_license: unbound.crag_license })).toBe(false)
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={unbound} />
    </QueryClientProvider>
  )
  expect(html).toContain('请先在「账号」绑定 CRAGGemini 订阅授权名额')
})

test('defaults test prompt to hello and prefers Gemini 4 neon model when available', () => {
  const withNeon: GeminiEnvironment = {
    ...environment,
    models: ['gemini-3-flash', 'gemini-4-neon-high', 'gemini-3.8-flash-high'],
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={withNeon} />
    </QueryClientProvider>
  )
  expect(html).toContain('>hello</textarea>')
  expect(html).toContain('gemini-4-neon')
  expect(html).not.toContain('gemini-4-neon-high')
  const buttons = [...html.matchAll(/<button\b([^>]*)>([\s\S]*?)<\/button>/g)]
  const start = buttons.find(
    (match) => match[2].replace(/<[^>]*>/g, '').trim() === '开始测试'
  )
  expect(start).toBeDefined()
  expect(/(?:^|\s)disabled(?:[=\s]|$)/.test(start![1])).toBe(false)
})

function findEffortCombobox(html: string) {
  const labelMatch = html.match(
    /<label[^>]*for="([^"]+)"[^>]*>思考等级<\/label>/
  )
  if (!labelMatch) throw new Error('Thinking effort label is absent')
  const id = labelMatch[1]
  const escapedId = id.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const triggerMatch = html.match(
    new RegExp(
      `<button\\b([^>]*\\bid="${escapedId}"[^>]*)>([\\s\\S]*?)<\\/button>`
    )
  )
  if (!triggerMatch) throw new Error('Thinking effort combobox is absent')
  return {
    attrs: triggerMatch[1],
    text: triggerMatch[2].replace(/<[^>]*>/g, '').trim(),
    disabled: /(?:^|\s)disabled(?:[=\s]|$)/.test(triggerMatch[1]),
  }
}

test('defaults thinking effort selector to low or model lowest tier and sends effort option from model_efforts or inferred tiers', () => {
  const fromMetadata: GeminiEnvironment = {
    ...environment,
    models: ['gemini-4-neon', 'gemini-3-flash'],
    model_efforts: {
      'gemini-4-neon': {
        supported_efforts: ['low', 'medium', 'high'],
        default_effort: 'low',
      },
      'gemini-3-flash': {
        supported_efforts: ['minimal', 'low', 'medium', 'high'],
        default_effort: 'minimal',
      },
    },
  }
  const htmlMeta = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={fromMetadata} />
    </QueryClientProvider>
  )
  const metaEffort = findEffortCombobox(htmlMeta)
  expect(metaEffort.disabled).toBe(false)
  expect(metaEffort.text).toContain('low（低）')

  const lowestMinimal: GeminiEnvironment = {
    ...environment,
    models: ['gemini-3-flash'],
    model_efforts: {
      'gemini-3-flash': {
        supported_efforts: ['minimal', 'medium', 'high'],
        default_effort: 'minimal',
      },
    },
  }
  const htmlMinimal = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={lowestMinimal} />
    </QueryClientProvider>
  )
  const minimalEffort = findEffortCombobox(htmlMinimal)
  expect(minimalEffort.disabled).toBe(false)
  expect(minimalEffort.text).toContain('minimal（极低）')

  const inferredFromVariants: GeminiEnvironment = {
    ...environment,
    models: ['gemini-4-neon-low', 'gemini-4-neon-high'],
  }
  const htmlInferred = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={inferredFromVariants} />
    </QueryClientProvider>
  )
  const inferredEffort = findEffortCombobox(htmlInferred)
  expect(inferredEffort.disabled).toBe(false)
  expect(inferredEffort.text).toContain('low（低）')
})

test('disables thinking effort selector for image and non-thinking 3P models', () => {
  const imageOnly: GeminiEnvironment = {
    ...environment,
    models: ['gemini-3.1-flash-image'],
    model_efforts: {
      'gemini-3.1-flash-image': {
        supported_efforts: [],
        default_effort: 'off',
      },
    },
  }
  const htmlImage = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={imageOnly} />
    </QueryClientProvider>
  )
  const imageEffort = findEffortCombobox(htmlImage)
  expect(imageEffort.disabled).toBe(true)
  expect(imageEffort.text).toContain('不支持思考')

  const thirdPartyOnly: GeminiEnvironment = {
    ...environment,
    models: ['claude-sonnet-4-6-high'],
    account: {
      state: 'ok',
      checked_at: '2026-11-24T00:00:00Z',
      email: 'tp@example.test',
      project_id: 'proj-1',
      region: null,
      plan: 'Google AI Pro',
      expires_at: null,
      model_catalog: [
        {
          id: 'claude-sonnet-4-6-high',
          provider: 'anthropic',
          quota_group: '3p',
        },
      ],
      quotas: [],
      credits: [],
    },
  }
  const htmlThirdParty = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={thirdPartyOnly} />
    </QueryClientProvider>
  )
  const tpEffort = findEffortCombobox(htmlThirdParty)
  expect(tpEffort.disabled).toBe(true)
  expect(tpEffort.text).toContain('不支持思考')
})

test('shows Google verification guidance and safe link when account requires browser validation', () => {
  const verifyUrl =
    'https://accounts.google.com/v3/signin/continue?plt=fixture&sarp=1'
  const needsVerify: GeminiEnvironment = {
    ...environment,
    account_health: {
      status: 'restricted',
      reason: 'VALIDATION_REQUIRED',
      action_url: verifyUrl,
    },
    account: {
      state: 'ok',
      checked_at: '2026-11-24T00:00:00Z',
      email: 'verify@example.test',
      project_id: 'proj-1',
      region: null,
      plan: 'Google AI Ultra',
      expires_at: null,
      eligibility: 'verification_required',
      validation_url: verifyUrl,
      quotas: [],
      credits: [],
    },
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={needsVerify} />
    </QueryClientProvider>
  )
  expect(html).toContain('VALIDATION_REQUIRED')
  expect(html).toContain('打开 Google 验证页')
  expect(html).toContain('https://accounts.google.com/v3/signin/continue')
})

test('shows actual ToS violation detail and Google appeal link when account is disabled for ToS', () => {
  const appealUrl = 'https://forms.gle/hGzM9MEUv2azZsrb9'
  const tosBlocked: GeminiEnvironment = {
    ...environment,
    account_health: {
      status: 'restricted',
      reason: 'TOS_VIOLATION',
      action_url: appealUrl,
    },
    account: {
      state: 'ok',
      checked_at: '2026-11-30T09:01:42Z',
      email: 'ylx184685@gmail.com',
      project_id: 'aicode-consumers',
      region: null,
      plan: 'Google AI Pro',
      expires_at: null,
      eligibility: 'ineligible',
      upstream_reason: 'TOS_VIOLATION',
      error_message:
        'This service has been disabled in this account for violation of Terms of Service.',
      appeal_url: appealUrl,
      quotas: [],
      credits: [],
    },
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={tosBlocked} />
    </QueryClientProvider>
  )
  expect(html).toContain('TOS_VIOLATION')
  expect(html).toContain('打开 Google 申诉页')
  expect(html).toContain(appealUrl)
  expect(html).not.toContain('打开 Google 验证页')
})

test('renders cleanly with mixed Gemini and Anthropic (ag- prefixed) discovered models', () => {
  const mixed: GeminiEnvironment = {
    ...environment,
    models: ['claude-sonnet-4-6-high', 'gemini-4-neon', 'gpt-oss-120b-medium'],
    account: {
      state: 'ok',
      checked_at: '2026-11-24T00:00:00Z',
      email: 'mixed@example.test',
      project_id: 'proj-1',
      region: null,
      plan: 'Google AI Pro',
      expires_at: null,
      model_catalog: [
        {
          id: 'claude-sonnet-4-6-high',
          provider: 'anthropic',
          quota_group: '3p',
        },
        { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
        { id: 'gpt-oss-120b-medium', provider: 'openai', quota_group: '3p' },
      ],
      quotas: [],
      credits: [],
    },
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <GeminiTestPanel environment={mixed} />
    </QueryClientProvider>
  )
  expect(html).toContain('>hello</textarea>')
})
