import { createElement } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { GeminiTestPanel } from '@/features/import/gemini-test-panel'
import { VmDrawerBody } from '@/features/vm/vm-drawer'
import { geminiEligibilityNotice } from './gemini-account-status'

vi.mock('@/features/vm/vm-actions-context', () => ({
  useVmActions: () => ({}),
}))

const validation_url =
  'https://accounts.google.com/example-verification?fixture=synthetic'

describe('paid-tier verification link is an action, not an eligibility verdict', () => {
  it('keeps the official action available without claiming the account is blocked', () => {
    const notice = geminiEligibilityNotice({ validation_url })
    expect(notice?.validationUrl).toBe(validation_url)
    expect(notice?.advisory).toBe(true)
    expect(notice?.label).toContain('不代表当前账号不可用')
  })

  it('does not elevate advisory verification links into caution warnings in the drawer or test views', () => {
    const environment: GeminiEnvironment = {
      id: 'fixture-env',
      name: 'Fixture',
      proxy_id: 'fixture-proxy',
      auth_method: 'oauth',
      auth_state: 'authorized',
      proxy_ready: true,
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.4.6',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-4-neon'],
      account: {
        state: 'ok',
        checked_at: '2026-11-25T01:00:00Z',
        email: 'paid@example.test',
        project_id: 'proj-1',
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        validation_url,
        quotas: [],
        credits: [],
      },
    }
    const drawerHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: new QueryClient() },
        createElement(VmDrawerBody, {
          vm: {
            id: 'vm-gemini',
            has_token: true,
            gemini: environment,
          } as Vm,
          now: Date.parse('2026-11-25T01:05:00Z'),
        })
      )
    )
    expect(drawerHtml).toContain('已发现 1 个模型')
    expect(drawerHtml).not.toContain('Google 返回了账号核验链接')
    const panelHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: new QueryClient() },
        createElement(GeminiTestPanel, { environment })
      )
    )
    expect(panelHtml).toContain(validation_url)
    expect(panelHtml).toContain('border-border bg-muted/40')
    expect(panelHtml).not.toContain('border-amber-500/40')
  })

  it('does not resurrect a stale action after a newer successful inference', () => {
    expect(
      geminiEligibilityNotice(
        { validation_url, checked_at: '2026-11-25T01:00:00Z' },
        {
          state: 'completed',
          finished_at: '2026-11-25T02:00:00Z',
        }
      )
    ).toBeNull()
    expect(
      geminiEligibilityNotice(
        { validation_url, checked_at: '2026-11-25T02:00:00Z' },
        {
          state: 'completed',
          finished_at: '2026-11-25T01:00:00Z',
        }
      )?.validationUrl
    ).toBe(validation_url)
    expect(
      geminiEligibilityNotice(
        { validation_url },
        {
          state: 'failed',
          finished_at: '2026-11-25T02:00:00Z',
        }
      )?.validationUrl
    ).toBe(validation_url)
  })

  it('does not display unsafe or missing URLs', () => {
    for (const url of [
      null,
      '',
      'http://accounts.google.com/check',
      'https://accounts.google.com.evil.test/check',
      'https://user@accounts.google.com/check',
      'https://accounts.google.com/check#fragment',
      'javascript:alert(1)',
    ]) {
      expect(geminiEligibilityNotice({ validation_url: url })).toBeNull()
    }
  })

  it('accepts Google Cloud Code Assist signin continue validation URLs and rejects arbitrary continue redirects', () => {
    const realUrl =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu3ZuQGx6YibEZ3zYFj&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1&scc=1&flowName=GlifWebSignIn&authuser'
    expect(
      geminiEligibilityNotice({ validation_url: realUrl })?.validationUrl
    ).toBe(realUrl)
    const badRedirect =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu3&continue=https://evil.example/phish&sarp=1&scc=1&authuser'
    expect(geminiEligibilityNotice({ validation_url: badRedirect })).toBeNull()
  })

  it('preserves blocking notices independently of link availability', () => {
    const blocking = geminiEligibilityNotice({
      eligibility: 'verification_required',
    })
    expect(blocking?.label).toContain('VALIDATION_REQUIRED')
    expect(blocking?.advisory).toBe(false)
    expect(
      geminiEligibilityNotice({
        eligibility: 'location_unsupported',
        validation_url,
      })?.validationUrl
    ).toBeNull()
  })

  it('accepts real percent-encoded Google continue/AccountChooser URLs while rejecting open redirects', () => {
    const realUrl =
      'https://accounts.google.com/signin/continue?sarp=1&scc=1&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini&plt=AKgnsbt7_xyz-123'
    const nestedUrl =
      'https://accounts.google.com/v3/signin/challenge/pwd?TL=abc&ifkv=def&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini'

    expect(
      geminiEligibilityNotice({
        eligibility: 'verification_required',
        validation_url: realUrl,
      })?.validationUrl
    ).toBe(realUrl)
    expect(
      geminiEligibilityNotice({
        eligibility: 'verification_required',
        validation_url: nestedUrl,
      })?.validationUrl
    ).toBe(nestedUrl)

    for (const badUrl of [
      'https://accounts.google.com/signin/continue?continue=https%3A%2F%2Fevil.example%2Fphish',
      'https://accounts.google.com/signin/continue?plt=eyJabc.def.sig',
      'https://accounts.google.com/signin/continue?%2563ode=SENTINEL',
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&code',
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil',
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil=',
    ]) {
      expect(
        geminiEligibilityNotice({
          eligibility: 'verification_required',
          validation_url: badUrl,
        })?.validationUrl
      ).toBeNull()
    }

    const bareAuthuser =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1&scc=1&flowName=GlifWebSignIn&authuser'
    expect(
      geminiEligibilityNotice({
        eligibility: 'verification_required',
        validation_url: bareAuthuser,
      })?.validationUrl
    ).toBe(bareAuthuser)

    const encodedNestedBareAuthuser =
      'https://accounts.google.com/signin/continue?sarp=1&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini%26authuser&plt=AKgnsbt7_xyz-123'
    expect(
      geminiEligibilityNotice({
        eligibility: 'verification_required',
        validation_url: encodedNestedBareAuthuser,
      })?.validationUrl
    ).toBe(encodedNestedBareAuthuser)
  })
})
