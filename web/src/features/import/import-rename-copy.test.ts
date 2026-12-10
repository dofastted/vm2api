import { describe, expect, it } from 'vitest'
import { readPackageFacts } from '@/features/vm/vm-package-view'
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
