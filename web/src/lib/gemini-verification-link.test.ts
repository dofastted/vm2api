import { describe, expect, it } from 'vitest'
import { geminiEligibilityNotice } from './gemini-account-status'
import { validation_url } from './gemini-test-fixtures'

describe('paid-tier verification link is an action, not an eligibility verdict', () => {
  it('keeps the official action available without claiming the account is blocked', () => {
    const notice = geminiEligibilityNotice(null, validation_url)
    expect(notice?.validationUrl).toBe(validation_url)
    expect(notice?.advisory).toBe(true)
    expect(notice?.label).toContain('不代表当前账号不可用')
  })

  it('hides metadata actions after a successful model test', () => {
    expect(
      geminiEligibilityNotice(
        {
          status: 'available',
          last_test: {
            model: 'gemini-flash',
            observed_at_ms: 75000,
            http_status: 200,
          },
        },
        validation_url
      )
    ).toBeNull()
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
      expect(geminiEligibilityNotice(null, url)).toBeNull()
    }
  })

  it('accepts Google Cloud Code Assist signin continue validation URLs and rejects arbitrary continue redirects', () => {
    const realUrl =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu3ZuQGx6YibEZ3zYFj&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1&scc=1&flowName=GlifWebSignIn&authuser'
    expect(geminiEligibilityNotice(null, realUrl)?.validationUrl).toBe(realUrl)
    const badRedirect =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu3&continue=https://evil.example/phish&sarp=1&scc=1&authuser'
    expect(geminiEligibilityNotice(null, badRedirect)).toBeNull()
  })

  it('preserves blocking notices independently of link availability', () => {
    const blocking = geminiEligibilityNotice({
      status: 'restricted',
      reason: 'VALIDATION_REQUIRED',
    })
    expect(blocking?.label).toContain('VALIDATION_REQUIRED')
    expect(blocking?.advisory).toBe(false)
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'UNSUPPORTED_REGION',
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
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: realUrl,
      })?.validationUrl
    ).toBe(realUrl)
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: nestedUrl,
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
          status: 'restricted',
          reason: 'VALIDATION_REQUIRED',
          action_url: badUrl,
        })?.validationUrl
      ).toBeNull()
    }

    const bareAuthuser =
      'https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1&scc=1&flowName=GlifWebSignIn&authuser'
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: bareAuthuser,
      })?.validationUrl
    ).toBe(bareAuthuser)

    const encodedNestedBareAuthuser =
      'https://accounts.google.com/signin/continue?sarp=1&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini%26authuser&plt=AKgnsbt7_xyz-123'
    expect(
      geminiEligibilityNotice({
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        action_url: encodedNestedBareAuthuser,
      })?.validationUrl
    ).toBe(encodedNestedBareAuthuser)
  })
})
