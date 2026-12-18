import { describe, expect, it } from 'vitest'
import {
  createMachinePayload,
  kvmAvailabilityFromCheck,
  kvmAvailabilityFromLocal,
  kvmAvailabilityFromPreflight,
  memoryRaiseOptions,
  memoryRaiseTarget,
  normalizeVmConfig,
  runtimeTypeLabel,
  runtimeTypeOf,
  validateVmConfigPatch,
  VM_CONFIG_DEFAULTS,
  vmConfigFieldErrors,
} from './machine-spec'

describe('normalizeVmConfig', () => {
  it('fills defaults for empty input', () => {
    expect(normalizeVmConfig(undefined)).toEqual(VM_CONFIG_DEFAULTS)
    expect(normalizeVmConfig(null)).toEqual(VM_CONFIG_DEFAULTS)
    expect(normalizeVmConfig({})).toMatchObject({
      default_runtime: 'docker',
      default_computer_os: 'macos',
      memory: '512m',
      vcpus: 2,
      disk_gb: 1,
      cpu_model: 'host',
      mac_oui: '52:54:00',
      allow_tcg: false,
    })
  })

  it('keeps legal values and resets illegal ones', () => {
    expect(
      normalizeVmConfig({
        default_runtime: 'kvm',
        memory: '4g',
        vcpus: 8,
        disk_gb: 40,
        cpu_model: 'qemu64',
        mac_oui: '52:54:00',
        allow_tcg: true,
        smbios: {
          manufacturer: 'QEMU',
          product: 'KVM',
          version: '2',
          family: 'PC',
        },
      })
    ).toMatchObject({
      default_runtime: 'kvm',
      memory: '4g',
      vcpus: 8,
      disk_gb: 40,
      cpu_model: 'qemu64',
      allow_tcg: true,
      smbios: {
        manufacturer: 'QEMU',
        product: 'KVM',
        version: '2',
        family: 'PC',
      },
    })
    expect(normalizeVmConfig({ default_computer_os: 'win32' })).toMatchObject({
      default_computer_os: 'windows',
    })
    expect(normalizeVmConfig({ default_computer_os: 'Darwin' })).toMatchObject({
      default_computer_os: 'macos',
    })
    expect(normalizeVmConfig({ default_computer_os: 'auto' })).toMatchObject({
      default_computer_os: 'auto',
    })
    expect(normalizeVmConfig({ default_computer_os: 'solaris' })).toMatchObject(
      { default_computer_os: 'macos' }
    )
    expect(
      normalizeVmConfig({
        default_runtime: 'xen',
        memory: '5g',
        vcpus: 0,
        disk_gb: 0,
        cpu_model: 'pentium',
      })
    ).toMatchObject({
      default_runtime: 'docker',
      memory: '512m',
      vcpus: 2,
      disk_gb: 1,
      cpu_model: 'host',
    })
  })
})

describe('vmConfigFieldErrors / validateVmConfigPatch', () => {
  it('accepts a complete legal patch', () => {
    expect(validateVmConfigPatch(VM_CONFIG_DEFAULTS)).toEqual({ ok: true })
    expect(vmConfigFieldErrors(VM_CONFIG_DEFAULTS)).toEqual({})
  })

  it('rejects MAC, ranges and enums', () => {
    expect(vmConfigFieldErrors({ mac_oui: '525400' }).mac_oui).toMatch(
      /xx:xx:xx/
    )
    expect(vmConfigFieldErrors({ mac_oui: '52:54:00' })).toEqual({})
    expect(vmConfigFieldErrors({ vcpus: 0 }).vcpus).toMatch(/1–16/)
    expect(vmConfigFieldErrors({ vcpus: 16 })).toEqual({})
    expect(vmConfigFieldErrors({ disk_gb: 0 }).disk_gb).toMatch(/1–200/)
    expect(vmConfigFieldErrors({ disk_gb: 1 })).toEqual({})
    expect(vmConfigFieldErrors({ disk_gb: 200 })).toEqual({})
    expect(vmConfigFieldErrors({ memory: '5g' }).memory).toMatch(/256m/)
    expect(
      vmConfigFieldErrors({ default_runtime: 'xen' }).default_runtime
    ).toBeTruthy()
    expect(vmConfigFieldErrors({ default_computer_os: 'linux' })).toEqual({})
    expect(validateVmConfigPatch({ default_computer_os: 'beos' })).toEqual({
      ok: false,
      error: '必须是 macos、linux、windows 或 auto',
      field: 'default_computer_os',
    })
    expect(validateVmConfigPatch({ mac_oui: 'zz:zz:zz' })).toMatchObject({
      ok: false,
      field: 'mac_oui',
    })
  })
})

describe('createMachinePayload', () => {
  it('always sends memory and only adds kvm fields for kvm', () => {
    expect(
      createMachinePayload({
        runtimeType: 'docker',
        memory: '2g',
        vcpus: 8,
        diskGb: 40,
      })
    ).toEqual({
      runtime_type: 'docker',
      machine: { memory: '2g' },
    })
    expect(
      createMachinePayload({
        runtimeType: 'kvm',
        memory: '4g',
        vcpus: 4,
        diskGb: 30,
      })
    ).toEqual({
      runtime_type: 'kvm',
      machine: { memory: '4g', vcpus: 4, disk_gb: 30 },
    })
    expect(
      createMachinePayload({
        runtimeType: 'host',
        memory: '2g',
        vcpus: 4,
        diskGb: 20,
      })
    ).toEqual({
      runtime_type: 'host',
    })
  })

  it('falls back to default memory when the select value is unknown', () => {
    expect(
      createMachinePayload({
        runtimeType: 'docker',
        memory: '5g',
        vcpus: 2,
        diskGb: 1,
      }).machine?.memory
    ).toBe('512m')
  })
})

describe('runtimeType helpers', () => {
  it('treats missing runtime_type as docker and recognizes host', () => {
    expect(runtimeTypeOf({})).toBe('docker')
    expect(runtimeTypeOf({ runtime_type: 'kvm' })).toBe('kvm')
    expect(runtimeTypeOf({ runtime_type: 'host' })).toBe('host')
    expect(runtimeTypeOf({ runtime: { type: 'host' } })).toBe('host')
    expect(runtimeTypeLabel('docker')).toBe('容器')
    expect(runtimeTypeLabel('kvm')).toBe('KVM')
    expect(runtimeTypeLabel('host')).toBe('宿主机 Rust 内核')
  })
})

describe('kvm availability', () => {
  it('maps create-options probe accel and errors', () => {
    expect(
      kvmAvailabilityFromLocal({
        fetching: false,
        error: null,
        kvm: { ok: true, accel: 'tcg', error: null },
      })
    ).toEqual({ status: 'ok', accel: 'tcg' })
    expect(
      kvmAvailabilityFromLocal({
        fetching: false,
        error: null,
        kvm: { ok: false, accel: null, error: '宿主无 /dev/kvm' },
      })
    ).toEqual({ status: 'disabled', reason: '宿主无 /dev/kvm' })
    expect(
      kvmAvailabilityFromLocal({
        fetching: true,
        error: null,
      }).status
    ).toBe('loading')
    expect(
      kvmAvailabilityFromLocal({
        fetching: false,
        error: new Error('网络错误'),
      })
    ).toEqual({ status: 'unknown', reason: '网络错误' })
  })

  it('maps node preflight kvm check warn vs error', () => {
    expect(kvmAvailabilityFromCheck(undefined)).toEqual({
      status: 'ok',
      accel: null,
    })
    expect(
      kvmAvailabilityFromCheck({
        id: 'kvm',
        ok: false,
        level: 'warn',
        message: '无 /dev/kvm，将使用 TCG',
      })
    ).toEqual({ status: 'ok', accel: 'tcg' })
    expect(
      kvmAvailabilityFromCheck({
        id: 'kvm',
        ok: false,
        level: 'error',
        message: '宿主无 /dev/kvm',
      })
    ).toEqual({ status: 'disabled', reason: '宿主无 /dev/kvm' })
    expect(
      kvmAvailabilityFromPreflight({
        fetching: true,
        error: null,
      }).status
    ).toBe('loading')
  })
})

describe('memory raise', () => {
  it('only offers sizes above the configured one', () => {
    expect(memoryRaiseOptions('1g')).toEqual([
      '1536m',
      '2g',
      '3g',
      '4g',
      '8g',
      '16g',
    ])
    expect(memoryRaiseOptions('16g')).toEqual([])
    expect(memoryRaiseOptions('weird')).toEqual([
      '1g',
      '1536m',
      '2g',
      '3g',
      '4g',
      '8g',
      '16g',
    ])
  })

  it('drops a stale target after a successful raise', () => {
    // 刚从 1g 提到 2g：上次选的 2g 已不在可选档里，默认回到最小可提档 3g。
    const after = memoryRaiseOptions('2g')
    expect(memoryRaiseTarget('2g', after)).toBe('3g')
    expect(memoryRaiseTarget(null, after)).toBe('3g')
    expect(memoryRaiseTarget('8g', after)).toBe('8g')
    expect(memoryRaiseTarget('2g', [])).toBeNull()
  })
})

describe('slot creation defaults in normalizeVmConfig / vmConfigFieldErrors', () => {
  it('preserves legal slot defaults and enforces platform/CRAG invariants', () => {
    expect(
      normalizeVmConfig({
        default_platform: 'anthropic',
        default_dataplane: 'crag',
        default_kernel: 'debian-12',
        default_region: 'us-east',
        default_locale: 'zh_CN.UTF-8',
      })
    ).toMatchObject({
      default_platform: 'anthropic',
      default_dataplane: 'crag',
      default_kernel: 'debian-12',
      default_region: 'us-east',
      default_locale: 'zh_CN.UTF-8',
    })

    expect(
      normalizeVmConfig({
        default_platform: 'anthropic',
        default_dataplane: 'wrap',
        default_kernel: 'debian-13',
      })
    ).toMatchObject({
      default_kernel: 'crag-debian13',
      default_dataplane: 'crag',
    })

    expect(
      normalizeVmConfig({
        default_platform: 'openai',
        default_dataplane: 'crag',
        default_kernel: 'crag-debian13',
        default_region: 'invalid',
        default_locale: 'invalid',
      })
    ).toMatchObject({
      default_platform: 'openai',
      default_dataplane: 'wrap',
      default_kernel: 'ubuntu-24.04',
      default_region: 'auto',
      default_locale: 'en_US.UTF-8',
    })
  })

  it('rejects illegal slot creation default patches', () => {
    expect(
      vmConfigFieldErrors({ default_platform: 'gemini' }).default_platform
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({ default_dataplane: 'bad' }).default_dataplane
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({ default_kernel: 'alpine' }).default_kernel
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({ default_region: 'moon' }).default_region
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({ default_locale: 'de_DE.UTF-8' }).default_locale
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({
        default_platform: 'openai',
        default_dataplane: 'crag',
      }).default_dataplane
    ).toBeTruthy()
    expect(
      vmConfigFieldErrors({
        default_platform: 'openai',
        default_kernel: 'crag-debian13',
      }).default_kernel
    ).toBeTruthy()
  })
})
