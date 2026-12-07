import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  credEndpointOf,
  defaultImportKind,
  defaultImportMethod,
  IMPORT_KINDS,
  importMethodsFor,
  importSurfaceFor,
  importTypeFor,
  oauthFlavorFor,
  resolveImportMethod,
  setupTokenAuthLinkHint,
} from '@/lib/cred-type'

describe('credential import defaults', () => {
  it('shows OAuth first and defaults to native Claude Code', () => {
    expect(IMPORT_KINDS.map(({ id }) => id)).toEqual([
      'oauth',
      'setup-token',
      'apikey',
    ])
    expect(defaultImportKind()).toBe('oauth')
    expect(defaultImportMethod('oauth')).toBe('cc')
  })

  it('defaults Setup Token to auth-link while keeping Cookie available', () => {
    expect(defaultImportMethod('setup-token')).toBe('link')
    expect(importTypeFor('setup-token')).toBe('setup-token')
    expect(oauthFlavorFor('setup-token', 'link')).toBe('setup_token')
  })

  it('offers auth-link and Cookie / Token for setup-token, not Claude Code', () => {
    expect(importMethodsFor('setup-token')).toEqual([
      { id: 'link', label: '授权链接' },
      { id: 'session', label: 'Cookie / Token' },
    ])
    expect(resolveImportMethod('setup-token', 'cc')).toBe('link')
    expect(resolveImportMethod('setup-token', 'link')).toBe('link')
    expect(resolveImportMethod('setup-token', 'session')).toBe('session')
  })

  it('keeps authorization link and Cookie / Token as OAuth alternatives', () => {
    expect(importMethodsFor('oauth')).toEqual([
      { id: 'cc', label: 'Claude Code 授权' },
      { id: 'link', label: '授权链接' },
      { id: 'session', label: 'Cookie / Token' },
    ])
    expect(importTypeFor('oauth')).toBe('')
    expect(oauthFlavorFor('oauth', 'cc')).toBe('claude_code')
  })

  it('explains 8-hour OAuth validity and Cookie / Token sk-ant-oat01 path in Setup Token auth-link hints (#3129)', () => {
    const beforeGen = setupTokenAuthLinkHint(null, false)
    expect(beforeGen).toContain('8 小时可自动刷新的 OAuth 票据（非 1 年期）')
    expect(beforeGen).toContain('同一槽出口')
    expect(beforeGen).toContain('「Cookie / Token」页签直接粘贴 sk-ant-oat01-…')

    const afterGen = setupTokenAuthLinkHint('US-ISP #1', true)
    expect(afterGen).toContain('8 小时可自动刷新的 OAuth 票据（非 1 年期）')
    expect(afterGen).toContain('US-ISP #1')
    expect(afterGen).toContain('不跑官方初装')
    expect(afterGen).toContain('「Cookie / Token」页签直接粘贴 sk-ant-oat01-…')
  })

  it('routes OpenAI slots to Codex import, not Setup Token / Console', () => {
    expect(
      importSurfaceFor({
        id: 'vm-codex-01',
        platform: 'openai',
        family: 'codex',
      })
    ).toBe('codex')
    expect(
      importSurfaceFor({ id: 'vm-01', platform: 'anthropic', family: 'claude' })
    ).toBe('claude')
  })
})

describe('credEndpointOf', () => {
  const claude = (over: Partial<Vm>): Vm => ({
    id: 'vm',
    has_token: true,
    ...over,
  })

  // 刷新走 OAuth 接口，但推理都是 Authorization: Bearer 调 Console。
  it('files full OAuth and Setup Token slots under Console', () => {
    expect(credEndpointOf(claude({ credential_mode: 'oauth' }))).toBe('console')
    expect(
      credEndpointOf(
        claude({
          credential_mode: 'setup-token',
          auth_scheme: 'authorization_bearer',
        })
      )
    ).toBe('console')
    expect(
      credEndpointOf(
        claude({
          credential_mode: 'official-setup-token',
          auth_scheme: 'authorization_bearer',
        })
      )
    ).toBe('console')
  })

  it('files x-api-key slots under API, by default for Console keys', () => {
    expect(credEndpointOf(claude({ credential_mode: 'apikey' }))).toBe('api')
    expect(
      credEndpointOf(
        claude({ credential_mode: 'oauth', auth_scheme: 'x_api_key' })
      )
    ).toBe('api')
  })

  it('follows the effective scheme, not how the credential was imported', () => {
    expect(
      credEndpointOf(
        claude({
          credential_mode: 'apikey',
          auth_scheme: 'authorization_bearer',
        })
      )
    ).toBe('console')
  })

  it('keeps GPT slots on OAuth and empty slots unclassified', () => {
    expect(
      credEndpointOf(
        claude({
          platform: 'openai',
          family: 'codex',
          credential_mode: 'oauth',
        })
      )
    ).toBe('oauth')
    expect(credEndpointOf(claude({ has_token: false }))).toBe('none')
    expect(credEndpointOf(undefined)).toBe('none')
  })
})
