import { describe, expect, it } from 'vitest'
import { readPackageFacts } from '@/features/vm/vm-package-view'
import {
  applyPackageComputerOsOverride,
  packageComputerOsChoice,
  packageImportBody,
} from './vm-package-card'

// 全部为合成数据：不含任何真实账号、凭证或设备标识。
function claudePkg(vm: Record<string, unknown> = {}, extra = {}) {
  return {
    type: 'vm2api-vm-package',
    version: 2,
    vm: { platform: 'anthropic', kernel: 'debian12', ...vm },
    ...extra,
  }
}

function bodyFor(
  doc: unknown,
  computerOsOverride: 'macos' | 'linux' | 'windows' | 'auto' | null
) {
  return packageImportBody({
    parsed: doc,
    facts: readPackageFacts(JSON.stringify(doc)),
    codexRuntime: 'host',
    computerOsOverride,
  }) as {
    vm: Record<string, unknown>
    package?: { vm: Record<string, unknown> }
  }
}

describe('导入 JSON 包：模拟计算机系统选择进入导入请求', () => {
  it('选 macOS 时 vm.computer_os 与 vm.target_computer_os 都写 macos', () => {
    const body = bodyFor(claudePkg(), 'macos')
    expect(body.vm.computer_os).toBe('macos')
    expect(body.vm.target_computer_os).toBe('macos')
    // 其余字段不动。
    expect(body.vm.kernel).toBe('debian12')
    expect(body.vm.platform).toBe('anthropic')
  })

  it('选 macOS 覆盖包里原有的 target_computer_os（后端 target 优先）', () => {
    const body = bodyFor(
      claudePkg({ computer_os: 'linux', target_computer_os: 'linux' }),
      'macos'
    )
    expect(body.vm.computer_os).toBe('macos')
    expect(body.vm.target_computer_os).toBe('macos')
  })

  it('选自动时只写 computer_os=auto 并去掉 target（后端拒收 target=auto）', () => {
    const body = bodyFor(claudePkg({ target_computer_os: 'windows' }), 'auto')
    expect(body.vm.computer_os).toBe('auto')
    expect('target_computer_os' in body.vm).toBe(false)
  })

  it('{package: …} 外层同样写进内层 vm，外层选项保留', () => {
    const doc = { package: claudePkg(), proxy_id: 'px-synthetic', start: false }
    const body = bodyFor(doc, 'macos')
    expect(body.package?.vm.computer_os).toBe('macos')
    expect(body.package?.vm.target_computer_os).toBe('macos')
    expect((body as unknown as { proxy_id: string }).proxy_id).toBe(
      'px-synthetic'
    )
    expect('vm' in (body as object)).toBe(false)
  })

  it('读包时识别已有系统，供选择框回显', () => {
    const facts = readPackageFacts(
      JSON.stringify(
        claudePkg({ computer_os: 'auto', target_computer_os: 'darwin' })
      )
    )
    expect(facts?.ok && facts.computerOs).toBe('macos')
  })

  it('结构异常的输入原样返回，不抛错', () => {
    expect(applyPackageComputerOsOverride(null, 'macos')).toBeNull()
    expect(applyPackageComputerOsOverride([1], 'macos')).toEqual([1])
    expect(applyPackageComputerOsOverride({ vm: 'x' }, 'macos')).toEqual({
      vm: 'x',
    })
  })
})

describe('导入 JSON 包：非 macOS / 不可选分支回归', () => {
  it('未改选时提交体与原包深相等（旧包仍按后端原逻辑建 Linux 计算机）', () => {
    const doc = claudePkg({ name: '合成槽' })
    expect(bodyFor(doc, null)).toEqual(doc)
    expect(bodyFor(doc, null)).toBe(doc)
  })

  it('选 Linux / Windows 时按所选系统写入，不残留 macOS', () => {
    for (const os of ['linux', 'windows'] as const) {
      const body = bodyFor(claudePkg({ target_computer_os: 'macos' }), os)
      expect(body.vm.computer_os).toBe(os)
      expect(body.vm.target_computer_os).toBe(os)
    }
  })

  it('GPT (Codex) 包不写计算机系统，只走原有运行形态覆盖', () => {
    const doc = {
      type: 'vm2api-vm-package',
      version: 1,
      vm: { id: 'vm-c-01', platform: 'openai', family: 'codex' },
      credential: { platform: 'openai', accounts: [] },
    }
    const facts = readPackageFacts(JSON.stringify(doc))
    expect(packageComputerOsChoice(facts).selectable).toBe(false)
    const body = packageImportBody({
      parsed: doc,
      facts,
      codexRuntime: 'docker',
      computerOsOverride: 'macos',
    }) as { runtime_type: string; vm: Record<string, unknown> }
    expect(body.runtime_type).toBe('docker')
    expect(body.vm.runtime_type).toBe('docker')
    expect('computer_os' in body.vm).toBe(false)
    expect('target_computer_os' in body.vm).toBe(false)
  })

  it('Gemini 包不可选、不改写', () => {
    const doc = {
      type: 'vm2api-vm-package',
      version: 2,
      vm: { platform: 'gemini' },
    }
    expect(
      packageComputerOsChoice(readPackageFacts(JSON.stringify(doc))).selectable
    ).toBe(false)
    expect(bodyFor(doc, 'macos')).toBe(doc)
  })

  it('自带身份（指纹 / 机器档案 / 计算机文件）的包不可选、不改写', () => {
    for (const environment of [
      { fingerprint: { hostname: 'synthetic-host' } },
      { machine_profile: { os_family: 'linux' } },
      { computer_files: { 'identity.json': 'e30=' } },
    ]) {
      const doc = claudePkg({}, { environment })
      expect(
        packageComputerOsChoice(readPackageFacts(JSON.stringify(doc)))
          .selectable
      ).toBe(false)
      expect(bodyFor(doc, 'macos')).toBe(doc)
    }
  })

  it('带固定规格的包锁定为规格系统，不按选择改写（避免与 computer_spec 冲突被后端拒收）', () => {
    const doc = claudePkg({
      computer_spec: { source: 'custom_spec', os: 'linux', content: {} },
    })
    const facts = readPackageFacts(JSON.stringify(doc))
    expect(packageComputerOsChoice(facts)).toEqual({
      selectable: true,
      locked: 'linux',
    })
    expect(bodyFor(doc, 'macos')).toBe(doc)
  })

  it('无效 JSON / 非单槽包：不可选', () => {
    expect(packageComputerOsChoice(readPackageFacts('{')).selectable).toBe(
      false
    )
    expect(
      packageComputerOsChoice(
        readPackageFacts(JSON.stringify({ type: 'other', vm: {} }))
      ).selectable
    ).toBe(false)
  })
})
