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
