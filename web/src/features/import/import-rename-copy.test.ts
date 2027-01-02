import { describe, expect, it } from 'vitest'
import { readPackageFacts } from '@/features/vm/vm-package-view'
import {
  INITIAL_ACCOUNT_IMPORT_FORM,
  applyAuthExchangeToForm,
  buildAccountImportCommitPayload,
  validateAccountImportForm,
} from './account-import-model'
import { applyPackageRuntimeOverride, progressOf } from './vm-package-card'

describe('import rename wording', () => {
  it('keeps a rename notice beside the start failure', () => {
    const progress = progressOf(
      {
        vm: { id: 'slot-2' },
        renamed_from: 'slot-1',
        start_error: '启动失败',
      },
      false,
      0
    )
    expect(progress?.detail).toContain('slot-1 已占用，落到 slot-2')
    expect(progress?.detail).toContain('启动失败')
  })
})

describe('Codex package import host mode', () => {
  it('detects GPT packages as host service by default and applies runtime overrides cleanly', () => {
    const codexDoc = {
      type: 'vm2api-vm-package',
      version: 1,
      vm: {
        id: 'vm-c-01',
        name: 'GPT 01',
        platform: 'openai',
        family: 'codex',
      },
      proxy: { kind: 'local' },
      credential: { platform: 'openai', accounts: [] },
    }
    const facts = readPackageFacts(JSON.stringify(codexDoc))
    expect(facts?.ok).toBe(true)
    if (facts?.ok) {
      expect(facts.isCodex).toBe(true)
      expect(facts.runtimeType).toBeNull()
      expect(facts.runtime).toBe('宿主机服务')
      expect(facts.kernel).toBe('宿主机（无容器镜像）')
    }

    const overridden = applyPackageRuntimeOverride(codexDoc, 'docker') as {
      runtime_type?: string
      vm?: { runtime_type?: string }
    }
    expect(overridden.runtime_type).toBe('docker')
    expect(overridden.vm?.runtime_type).toBe('docker')
    const dockerFacts = readPackageFacts(JSON.stringify(overridden))
    expect(dockerFacts?.ok).toBe(true)
    if (dockerFacts?.ok) {
      expect(dockerFacts.runtimeType).toBe('docker')
      expect(dockerFacts.runtime).toBe('容器 (Docker)')
    }
  })

  it('does not treat gpt_slot bootstrap skip as a failure in progressOf', () => {
    const done = progressOf(
      {
        vm: { id: 'vm-c-01', status: 'running' },
        official_cc_bootstrap: { scheduled: false, reason: 'gpt_slot' },
        probe: { ok: true },
      },
      false,
      0
    )
    expect(done?.value).toBe(100)
    expect(done?.label).toBe('vm-c-01 已创建')
    expect(done?.detail).toBe('')
  })
})

describe('Stateless v2 and Gemini package facts & progress', () => {
  it('parses stateless v2 Anthropic package with email, fingerprint and http proxy', () => {
    const facts = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        stateless: true,
        vm: {
          name: null,
          platform: 'anthropic',
          family: 'claude',
          runtime_type: 'kvm',
          kernel: 'ubuntu-24.04',
        },
        account: { email: 'alice@example.com' },
        proxy: { kind: 'http', host: '198.51.100.1', port: 8080 },
        environment: {
          machine_profile: { os_family: 'darwin', hostname: 'alice-mac.local' },
          computer_files: { 'identity.json': '{}' },
          machine: { mac: '52:54:00:11:22:33' },
        },
        credential: {
          platform: 'anthropic',
          export: { accounts: [{ type: 'oauth' }] },
        },
      })
    )
    expect(facts?.ok).toBe(true)
    if (facts?.ok) {
      expect(facts.stateless).toBe(true)
      expect(facts.id).toBe('自动顺延（无状态）')
      expect(facts.email).toBe('alice@example.com')
      expect(facts.proxy).toBe('http://198.51.100.1:8080')
      expect(facts.hasFingerprint).toBe(true)
      expect(facts.credential).toBe('Claude OAuth')
    }
  })

  it('parses Gemini package inside envelope and renders Gemini progress', () => {
    const facts = readPackageFacts(
      JSON.stringify({
        package: {
          type: 'vm2api-vm-package',
          version: 2,
          stateless: true,
          vm: { platform: 'gemini', family: 'gemini', auth_method: 'api_key' },
          account: { email: 'gem@example.com' },
          proxy: { kind: 'socks5', host: '203.0.113.8', port: 1080 },
          environment: {
            computer_profile: {
              device: {
                hostname: 'DESKTOP-GEM',
                installation_id: '11111111-2222-4333-8444-555555555555',
              },
            },
          },
          credential: {
            platform: 'gemini',
            auth_method: 'api_key',
            api_key: 'AIzaSyTest1234567890',
          },
        },
      })
    )
    expect(facts?.ok).toBe(true)
    if (facts?.ok) {
      expect(facts.isGemini).toBe(true)
      expect(facts.credential).toBe('Gemini API Key')
      expect(facts.email).toBe('gem@example.com')
      expect(facts.hasFingerprint).toBe(true)
    }

    const done = progressOf(
      {
        platform: 'gemini',
        environment: { id: 'gemini-abc', slot_code: 'g-03' },
        fingerprint_preserved: true,
      },
      false,
      0
    )
    expect(done?.value).toBe(100)
    expect(done?.label).toBe('g-03 已创建')
    expect(done?.detail).toContain('已保留原环境指纹')
  })

  it('applies Codex runtime override inside { package } envelope and reads claudeAiOauth email', () => {
    const envDoc = {
      proxy_id: 'px-1',
      package: {
        type: 'vm2api-vm-package',
        version: 2,
        stateless: true,
        vm: { platform: 'openai', family: 'codex', runtime_type: 'host' },
      },
    }
    const updated = applyPackageRuntimeOverride(envDoc, 'docker') as {
      proxy_id?: string
      runtime_type?: string
      package?: { runtime_type?: string; vm?: { runtime_type?: string } }
    }
    expect(updated.proxy_id).toBe('px-1')
    expect(updated.runtime_type).toBeUndefined()
    expect(updated.package?.runtime_type).toBe('docker')
    expect(updated.package?.vm?.runtime_type).toBe('docker')

    const facts = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'anthropic', family: 'claude' },
        credential: {
          platform: 'anthropic',
          claudeAiOauth: {
            accessToken: 'sk-ant-oat01-X',
            email: 'inner@example.com',
          },
        },
      })
    )
    expect(facts?.ok).toBe(true)
    if (facts?.ok) {
      expect(facts.email).toBe('inner@example.com')
    }
  })

  it('keeps platform detection aligned with backend and rejects vm.platform/family conflict', () => {
    const anthWithGemCred = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'anthropic' },
        credential: {
          platform: 'gemini',
          auth_method: 'api_key',
          api_key: 'AIzaSyTest1234567890',
        },
      })
    )
    expect(anthWithGemCred?.ok).toBe(true)
    if (anthWithGemCred?.ok) {
      expect(anthWithGemCred.isGemini).toBe(false)
      expect(anthWithGemCred.isCodex).toBe(false)
      expect(anthWithGemCred.platform).toBe('anthropic')
    }

    const anthWithCodexCred = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'anthropic', family: 'claude' },
        credential: { platform: 'openai', accounts: [] },
      })
    )
    expect(anthWithCodexCred?.ok).toBe(true)
    if (anthWithCodexCred?.ok) {
      expect(anthWithCodexCred.isGemini).toBe(false)
      expect(anthWithCodexCred.isCodex).toBe(false)
    }

    const inferredGem = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { auth_method: 'oauth' },
        credential: { platform: 'gemini', auth_method: 'oauth' },
      })
    )
    expect(inferredGem?.ok).toBe(true)
    if (inferredGem?.ok) {
      expect(inferredGem.isGemini).toBe(true)
      expect(inferredGem.platform).toBe('gemini')
    }

    const conflictAnthGem = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'anthropic', family: 'gemini' },
      })
    )
    expect(conflictAnthGem).toEqual({
      ok: false,
      error: 'vm.platform 与 vm.family 冲突',
    })

    const conflictGemClaude = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'gemini', family: 'claude' },
      })
    )
    expect(conflictGemClaude?.ok).toBe(false)

    const anthWithCodexAlias = readPackageFacts(
      JSON.stringify({
        type: 'vm2api-vm-package',
        version: 2,
        vm: { platform: 'anthropic' },
        credential: { platform: 'codex', accounts: [] },
      })
    )
    expect(anthWithCodexAlias?.ok).toBe(true)
    if (anthWithCodexAlias?.ok) {
      expect(anthWithCodexAlias.isCodex).toBe(false)
      expect(anthWithCodexAlias.credential).toBe('Codex 凭证')
    }
  })
})

describe('Account-first unified import model (OAuth auto-fill & manual config)', () => {
  const NOW = Date.parse('2026-12-30T10:00:00Z')

  it('Codex 授权后改选代理必须重新认证', () => {
    const filled = applyAuthExchangeToForm(INITIAL_ACCOUNT_IMPORT_FORM, {
      draft_id: 'draft_codex',
      expires_at: NOW + 60000,
      platform: 'openai',
      credential_kind: 'codex',
      profile: { proxy_id: 'px-a' },
    })
    const changed = validateAccountImportForm(
      { ...filled, entryMode: 'oauth', proxyId: 'px-b' },
      NOW
    )
    expect(changed.ok).toBe(false)
    if (!changed.ok) expect(changed.error).toContain('重新')
  })

  it('auto-fills empty form fields from OAuth exchange while preserving operator edits', () => {
    const preset = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      name: 'custom-operator-name',
      maxConcurrency: '8',
    }
    const filled = applyAuthExchangeToForm(preset, {
      draft_id: 'draft_abc123',
      expires_at: NOW + 15 * 60_000,
      platform: 'anthropic',
      credential_kind: 'oauth',
      profile: {
        email: 'edward@example.com',
        suggested_name: 'edward',
        tier: 'max',
        subscription_expires_at: '2027-01-30T00:00:00Z',
        has_refresh: true,
        proxy_id: 'px-jp-01',
        auth_scheme: 'authorization_bearer',
      },
    })
    expect(filled.name).toBe('custom-operator-name')
    expect(filled.maxConcurrency).toBe('8')
    expect(filled.subscriptionExpiresAt).toBe('2027-01-30')
    expect(filled.proxyId).toBe('px-jp-01')
    expect(filled.authScheme).toBe('authorization_bearer')
    expect(filled.manualEmail).toBe('edward@example.com')
    expect(filled.draft?.draft_id).toBe('draft_abc123')

    const emptyFilled = applyAuthExchangeToForm(INITIAL_ACCOUNT_IMPORT_FORM, {
      draft_id: 'draft_def456',
      expires_at: NOW + 15 * 60_000,
      platform: 'openai',
      credential_kind: 'codex',
      profile: {
        email: 'codex@example.com',
        suggested_name: 'codex',
        plan_type: 'pro',
      },
    })
    expect(emptyFilled.name).toBe('codex')
    expect(emptyFilled.platform).toBe('openai')
  })

  it('validates draft expiry, active hours, guardrails, and manual JSON upfront', () => {
    expect(validateAccountImportForm(INITIAL_ACCOUNT_IMPORT_FORM, NOW).ok).toBe(
      false
    )

    const expired = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      draft: {
        draft_id: 'draft_old',
        expires_at: NOW - 1000,
        platform: 'anthropic' as const,
        credential_kind: 'oauth',
        profile: {},
      },
    }
    expect(validateAccountImportForm(expired, NOW)).toEqual({
      ok: false,
      error: 'OAuth 授权草稿已过期，请重新生成链接并认证',
    })

    const badHours = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      entryMode: 'manual' as const,
      claudeManualKind: 'none' as const,
      activeHoursEnabled: true,
      activeHoursStart: '09:00',
      activeHoursEnd: '09:00',
    }
    expect(validateAccountImportForm(badHours, NOW).ok).toBe(false)

    const badJson = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      platform: 'openai' as const,
      entryMode: 'manual' as const,
      codexManualKind: 'auth_json' as const,
      manualSecret: '{broken',
    }
    expect(validateAccountImportForm(badJson, NOW).ok).toBe(false)

    const badConc = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      entryMode: 'manual' as const,
      claudeManualKind: 'none' as const,
      maxConcurrency: '999',
    }
    expect(validateAccountImportForm(badConc, NOW).ok).toBe(false)
  })

  it('builds atomic commit payloads for both OAuth draft and manual configuration modes', () => {
    const oauthState = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      platform: 'anthropic' as const,
      entryMode: 'oauth' as const,
      name: 'jp-pro-01',
      proxyId: 'px-1',
      subscriptionExpiresAt: '2027-02-01',
      supplierName: '自营',
      note: '主力槽',
      activeHoursEnabled: true,
      activeHoursStart: '08:30',
      activeHoursEnd: '23:00',
      activeHoursTimezone: 'Asia/Tokyo',
      activeHoursDays: [1, 2, 3, 4, 5],
      maxConcurrency: '6',
      maxRpm: '30',
      sessionSlots: '4',
      limit5h: '92',
      limit7d: '95',
      dailySessionLimit: '42',
      scheduleLevel: '5',
      weight: '20',
      draft: {
        draft_id: 'draft_ready',
        expires_at: NOW + 60_000,
        platform: 'anthropic' as const,
        credential_kind: 'oauth',
        profile: { email: 'a@example.com' },
      },
    }
    expect(validateAccountImportForm(oauthState, NOW)).toEqual({ ok: true })
    const payload = buildAccountImportCommitPayload(oauthState)
    expect(payload).toEqual({
      platform: 'anthropic',
      draft_id: 'draft_ready',
      create: {
        platform: 'anthropic',
        start: true,
        name: 'jp-pro-01',
        proxy_id: 'px-1',
      },
      config: {
        schedulable: true,
        name: 'jp-pro-01',
        subscription_expires_at: '2027-02-01',
        supplier_name: '自营',
        note: '主力槽',
        active_hours: {
          start: '08:30',
          end: '23:00',
          timezone: 'Asia/Tokyo',
          days: [1, 2, 3, 4, 5],
        },
        max_concurrency: 6,
        max_rpm: 30,
        session_slots: 4,
        schedule_level: 5,
        weight: 20,
        quota_override: {
          limit_5h: 0.92,
          limit_7d: 0.95,
          daily_session_limit: 42,
        },
      },
    })

    const lowGate = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      entryMode: 'manual' as const,
      claudeManualKind: 'none' as const,
      limit5h: '20',
    }
    expect(validateAccountImportForm(lowGate, NOW)).toEqual({
      ok: false,
      error: '5H 配额闸门 必须在 30 到 100 之间',
    })

    const manualCodex = {
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      platform: 'openai' as const,
      entryMode: 'manual' as const,
      targetMode: 'existing' as const,
      targetVmId: 'vm-cx-02',
      proxyId: 'px-us-09',
      codexManualKind: 'auth_json' as const,
      manualSecret: '{"tokens":{"access_token":"at","refresh_token":"rt"}}',
      maxSessions: '10',
      dailyImageLimit: '5',
      scheduleLevel: '10',
      schedulable: false,
    }
    expect(validateAccountImportForm(manualCodex, NOW)).toEqual({ ok: true })
    for (const bad of ['0', '11', '2.5']) {
      expect(
        validateAccountImportForm({ ...manualCodex, scheduleLevel: bad }, NOW)
          .ok
      ).toBe(false)
    }
    const cxPayload = buildAccountImportCommitPayload(manualCodex)
    expect(cxPayload.target_vm_id).toBe('vm-cx-02')
    expect(cxPayload.create).toBeUndefined()
    expect(cxPayload.draft_id).toBeUndefined()
    expect(cxPayload.manual_credential).toEqual({
      type: 'codex',
      mode: 'json',
      auth_json: { tokens: { access_token: 'at', refresh_token: 'rt' } },
    })
    expect(cxPayload.config).toEqual({
      schedulable: false,
      proxy_id: 'px-us-09',
      max_sessions: 10,
      schedule_level: 10,
      quota_override: { daily_image_limit: 5 },
    })
  })
})
