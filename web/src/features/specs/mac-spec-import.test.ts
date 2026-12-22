import { describe, expect, it } from 'vitest'
import {
  MAC_FIELDS,
  specDraftErrors,
  specPayload,
  specPreviewRows,
} from './custom-spec-model'
import { parseSpecImport, readFeatures } from './mac-spec-import-model'

// 全部为合成数据：机型参数取公开规格的形状，序列号 / UUID / MAC 为明显的占位假值。
const FORM_SHAPE = {
  name: '合成 Air M2',
  os: 'macos',
  hardware: {
    model_identifier: 'Mac14,2',
    model_name: 'MacBook Air',
    arch: 'arm64',
    chip_brand: 'Apple M2',
    cores_total: 8,
    cores_perf: 4,
    cores_eff: 4,
    threads: 8,
    ram_gb: 16,
    ssd_model: 'APPLE SSD AP0512Z',
    macos_version: '15.7.3',
    macos_build: '24G419',
    serial_number: 'SYNTHETIC-SERIAL',
    hardware_uuid: '00000000-0000-4000-8000-000000000000',
  },
  preset: {
    theme: 'light',
    locale: 'en_US.UTF-8',
    timezone: 'America/Los_Angeles',
  },
  mac_oui: '3c:22:fb',
}

// kin-computer --spec-file 形状（后端 spec_kin_file 的输出 / spec_input_from_kin 的输入）。
const KIN_SHAPE = {
  model_identifier: 'Mac15,3',
  arch: 'arm64',
  model_name: 'MacBook Pro',
  marketing_name: 'MacBook Pro (14-inch, M3, Nov 2023)',
  chip_brand: 'Apple M3',
  cores: { total: 8, perf: 4, eff: 4 },
  threads: 8,
  ram_gb: 24,
  ssd_model: 'APPLE SSD AP1024Z',
  board_id: 'J504AP',
  min_macos: '14.1',
  macos_product_version: '14.8.4',
  macos_build_version: '23J319',
  locale: 'ja_JP.UTF-8',
  timezone: 'Asia/Tokyo',
  mac_oui: '3c-22-fb',
  en0_mac: '3c:22:fb:00:00:01',
  provisioning_udid: 'SYNTHETIC-UDID',
}

function imported(doc: unknown) {
  const res = parseSpecImport(JSON.stringify(doc))
  if (!res.ok) throw new Error(res.error)
  return res
}

describe('规格：导入用户自带的 macOS 特征值（正向）', () => {
  it('本页保存格式 → 草稿通过表单校验，载荷按白名单写入', () => {
    const { draft, ignored } = imported(FORM_SHAPE)
    expect(draft.os).toBe('macos')
    expect(draft.name).toBe('合成 Air M2')
    expect(specDraftErrors(draft)).toEqual({})
    const payload = specPayload(draft)
    expect(payload).toEqual({
      name: '合成 Air M2',
      os: 'macos',
      hardware: {
        model_identifier: 'Mac14,2',
        model_name: 'MacBook Air',
        arch: 'arm64',
        chip_brand: 'Apple M2',
        cores_total: 8,
        cores_perf: 4,
        cores_eff: 4,
        threads: 8,
        ram_gb: 16,
        ssd_model: 'APPLE SSD AP0512Z',
        macos_version: '15.7.3',
        macos_build: '24G419',
      },
      preset: {
        theme: 'light',
        locale: 'en_US.UTF-8',
        timezone: 'America/Los_Angeles',
      },
      mac_oui: '3c:22:fb',
    })
    // 个人设备标识不进草稿、不进载荷，并告知被忽略。
    const text = JSON.stringify(payload)
    expect(text).not.toContain('SYNTHETIC-SERIAL')
    expect(text).not.toContain('00000000-0000-4000-8000-000000000000')
    expect(ignored).toEqual([
      'hardware.hardware_uuid',
      'hardware.serial_number',
    ])
  })

  it('kin-computer --spec-file 格式 → 按后端同口径映射 cores / 版本字段', () => {
    const { draft, ignored } = imported(KIN_SHAPE)
    // 内容没带名称：用机型名。
    expect(draft.name).toBe('MacBook Pro (14-inch, M3, Nov 2023)')
    expect(draft.hardware).toMatchObject({
      model_identifier: 'Mac15,3',
      cores_total: '8',
      cores_perf: '4',
      cores_eff: '4',
      ram_gb: '24',
      macos_version: '14.8.4',
      macos_build: '23J319',
      board_id: 'J504AP',
      min_macos: '14.1',
    })
    expect(draft.locale).toBe('ja_JP.UTF-8')
    expect(draft.timezone).toBe('Asia/Tokyo')
    expect(draft.macOui).toBe('3c-22-fb')
    expect(specDraftErrors(draft)).toEqual({})
    const payload = specPayload(draft)
    expect(payload.hardware.cores_total).toBe(8)
    expect(payload.hardware.ram_gb).toBe(24)
    expect(payload.hardware.min_macos).toBe('14.1')
    expect(payload.preset).toEqual({
      locale: 'ja_JP.UTF-8',
      timezone: 'Asia/Tokyo',
    })
    expect(JSON.stringify(payload)).not.toMatch(
      /SYNTHETIC-UDID|3c:22:fb:00:00:01/
    )
    expect(ignored).toEqual(['en0_mac', 'provisioning_udid'])
  })

  it('表单支持的 macOS 字段全部原样导入，一个不丢（含 min_macos / board_id / boot_rom_version）', () => {
    const full: Record<string, string> = {
      model_identifier: 'Mac14,2',
      model_name: 'MacBook Air',
      marketing_name: 'MacBook Air (M2, 2022)',
      arch: 'arm64',
      chip_brand: 'Apple M2',
      cores_total: '8',
      cores_perf: '4',
      cores_eff: '4',
      threads: '8',
      ram_gb: '16',
      ssd_model: 'APPLE SSD AP0512Z',
      macos_version: '15.7.3',
      macos_build: '24G419',
      min_macos: '12.4',
      board_id: 'J413AP',
      boot_rom_version: 'SYNTHETIC-ROM-1.0',
    }
    expect(Object.keys(full).sort()).toEqual(
      MAC_FIELDS.map((f) => f.key).sort()
    )
    for (const doc of [{ hardware: full }, full]) {
      const { draft, ignored } = imported(doc)
      expect(draft.hardware).toEqual(full)
      expect(ignored).toEqual([])
      expect(specDraftErrors({ ...draft, name: '合成' })).toEqual({})
    }
  })

  it('表单字段名优先于 kin 别名；白名单外字段与不支持的主题列出', () => {
    const { draft, ignored } = imported({
      model_identifier: 'Mac14,2',
      chip_brand: 'Apple M2',
      macos_version: '15.7.3',
      macos_product_version: '14.8.4',
      cores: { total: 8, perf: 4, eff: 4, extra: 1 },
      theme: 'blue',
    })
    expect(draft.hardware.macos_version).toBe('15.7.3')
    expect(draft.hardware.cores_total).toBe('8')
    expect(draft.theme).toBe('')
    expect(ignored).toEqual(['cores.extra', 'theme（只支持 light / dark）'])
  })

  it('类型不对的字段整份拒收并列全，不静默丢弃', () => {
    const res = parseSpecImport(
      JSON.stringify({
        model_identifier: 'Mac14,2',
        chip_brand: 'Apple M2',
        ram_gb: [16],
      })
    )
    expect(res).toEqual({
      ok: false,
      error: '字段类型不对，改正后再导入：ram_gb 应为文字或数字',
    })
  })

  it('本页格式里 hardware 之外的未知字段也列出', () => {
    const { ignored } = imported({
      ...FORM_SHAPE,
      hardware: { model_identifier: 'Mac14,2', chip_brand: 'Apple M2' },
      preset: { theme: 'dark', font: 'x' },
      shared: true,
    })
    expect(ignored).toEqual(['preset.font', 'shared'])
  })

  it('导入值写进「写入预览」（identity.json / slot-hardware-manifest.json）', () => {
    const rows = specPreviewRows(imported(FORM_SHAPE).draft)
    const get = (key: string) => rows.find((r) => r.key === key)?.value
    expect(get('target_guest_os')).toBe('macos')
    expect(get('model_identifier')).toBe('Mac14,2')
    expect(get('cpu_model')).toBe('Apple M2')
    expect(get('macos')).toBe('15.7.3')
    expect(get('theme')).toBe('light')
  })

  it('接受 darwin 别名与 UTF-8 BOM', () => {
    const res = parseSpecImport(
      '\uFEFF' + JSON.stringify({ ...FORM_SHAPE, os: 'darwin' })
    )
    expect(res.ok).toBe(true)
  })
})

describe('规格：导入 macOS 特征值（校验失败）', () => {
  it('空内容 / 非 JSON / 非对象 / 超长直接拒收，不回显原文', () => {
    const secretish = '{"model_identifier": "Mac14,2", oops SYNTHETIC-TOKEN'
    const cases = [
      '',
      secretish,
      '[1,2]',
      '"text"',
      'x'.repeat(2 * 1024 * 1024 + 1),
    ]
    for (const c of cases) {
      const res = parseSpecImport(c)
      expect(res.ok).toBe(false)
      if (!res.ok) expect(res.error).not.toContain('SYNTHETIC-TOKEN')
    }
  })

  it('显式非法的系统 / 预设 / MAC 前缀拒收，省略或 null 则照常导入', () => {
    for (const [patch, msg] of [
      [{ os: false }, 'os 应为 macos、linux 或 windows'],
      [{ os: 0 }, 'os 应为 macos、linux 或 windows'],
      [{ os: null }, 'os 应为 macos、linux 或 windows'],
      [{ os: 'freebsd' }, 'os 应为 macos、linux 或 windows'],
      [{ preset: 'light' }, 'preset 应为对象'],
      [{ preset: { locale: false } }, 'preset.locale 应为字符串'],
      [{ mac_oui: ['3c:22:fb'] }, 'mac_oui 应为字符串'],
      [{ name: 42 }, 'name 应为字符串'],
    ] as const) {
      const res = parseSpecImport(JSON.stringify({ ...FORM_SHAPE, ...patch }))
      expect(res.ok, JSON.stringify(patch)).toBe(false)
      if (!res.ok) expect(res.error).toContain(msg)
    }
    const { os: _os, ...noOs } = FORM_SHAPE
    for (const doc of [noOs, { ...FORM_SHAPE, preset: null, mac_oui: null }])
      expect(parseSpecImport(JSON.stringify(doc)).ok).toBe(true)
  })

  it('超长名称原样带入，由表单指出（不截断后静默保存）', () => {
    const { draft } = imported({ ...FORM_SHAPE, name: 'z'.repeat(65) })
    expect(draft.name).toBe('z'.repeat(65))
    expect(specDraftErrors(draft).name).toBe('名称最多 64 个字符')
  })

  it('2 MiB 上限按 UTF-8 字节计（与选文件的 File.size 同口径）', () => {
    const pad = (n: number) =>
      JSON.stringify({ ...FORM_SHAPE, name: '中'.repeat(n) })
    const base = new TextEncoder().encode(pad(0)).length
    const fits = Math.floor((2 * 1024 * 1024 - base) / 3)
    expect(parseSpecImport(pad(fits)).ok).toBe(true)
    expect(parseSpecImport(pad(fits + 1))).toEqual({
      ok: false,
      error: '内容超过 2 MiB 上限',
    })
  })

  it('没有任何可识别的硬件字段时拒收', () => {
    expect(parseSpecImport(JSON.stringify({ name: 'x', ram_gb: 8 })).ok).toBe(
      false
    )
  })

  it('格式可读但数值不合规：导入成功，由原有表单校验拦下（与后端同口径）', () => {
    const bad = (patch: Record<string, unknown>) =>
      specDraftErrors(
        imported({
          ...FORM_SHAPE,
          hardware: { ...FORM_SHAPE.hardware, ...patch },
        }).draft
      )
    expect(bad({ cores_perf: 6 })['hardware.cores_perf']).toBe(
      '性能核 + 能效核应等于总核数'
    )
    expect(bad({ chip_brand: 'Intel Core i7' })['hardware.chip_brand']).toMatch(
      /Apple M/
    )
    expect(
      bad({ macos_version: '15.1', macos_build: '' })['hardware.macos_build']
    ).toMatch(/必须填写 Build/)
    expect(
      bad({ model_identifier: 'MacBook' })['hardware.model_identifier']
    ).toBe('型号标识应形如 Mac14,2')
    expect(
      specDraftErrors({ ...imported(FORM_SHAPE).draft, macOui: '01:00:5e' })
        .mac_oui
    ).toMatch(/组播位/)
    expect(bad({ min_macos: 'twelve' })['hardware.min_macos']).toBe(
      '最低 macOS 版本应形如 12.4'
    )
    // 语言 / 时区原样带入，由表单指出不合规，不静默丢弃。
    const presetBad = specDraftErrors(
      imported({
        ...FORM_SHAPE,
        preset: { locale: 'xx_XX', timezone: 'not a zone' },
      }).draft
    )
    expect(presetBad['preset.locale']).toBe('不支持的语言')
    expect(presetBad['preset.timezone']).toMatch(/IANA/)
  })
})

// 库模板形状（后端样例的字段；值为公开规格，标识为占位假值）。
const PC_TEMPLATE = {
  profile_id: 'Desktop/Dell/OptiPlex',
  category: 'Desktop',
  bios: {
    Vendor: 'Dell Inc.',
    Version: '1.11.0',
    'Release Date': '11/02/2023',
  },
  system: {
    Manufacturer: 'Dell Inc.',
    'Product Name': 'OptiPlex SFF 7010',
    Version: 'A01',
    'SKU Number': '0BDF',
    Family: 'OptiPlex',
    'Serial Number': 'SYNTHETIC-SERIAL',
  },
  baseboard: { Manufacturer: 'Dell Inc.', 'Product Name': '0P03K2' },
  chassis: { Type: 'Low Profile Desktop' },
  processor: {
    Version: '13th Gen Intel(R) Core(TM) i5-13500',
    core_count_num: 14,
    thread_count_num: 20,
    cpuid_vendor: 'GenuineIntel',
  },
  mem_devices: [{ Size: '16 GB' }, { Size: '16 GB' }],
  disk_hint: { bus: 'nvme', model: 'PC801 NVMe SK hynix 512GB' },
}
const PC_HARDWARE = {
  manufacturer: 'Dell Inc.',
  product_name: 'OptiPlex SFF 7010',
  version: 'A01',
  sku: '0BDF',
  family: 'OptiPlex',
  bios_vendor: 'Dell Inc.',
  bios_version: '1.11.0',
  bios_date: '11/02/2023',
  board_manufacturer: 'Dell Inc.',
  board_product: '0P03K2',
  chassis_type: 'Low Profile Desktop',
  cpu_model: '13th Gen Intel(R) Core(TM) i5-13500',
  cpuid_vendor: 'GenuineIntel',
  cores: '14',
  threads: '20',
  ram_gb: '32',
  disk_model: 'PC801 NVMe SK hynix 512GB',
}

describe('规格：一键导入单台 PC', () => {
  it('库模板 → 17 个字段全部对上，内存按各条相加', () => {
    const { draft, ignored } = imported(PC_TEMPLATE)
    expect(draft.hardware).toEqual(PC_HARDWARE)
    expect(specDraftErrors(draft)).toEqual({})
    expect(ignored).toContain('system.Serial Number')
    expect(JSON.stringify(specPayload(draft))).not.toContain('SYNTHETIC-SERIAL')
  })

  it('没写系统时先按 Windows 并标明是推断；写了或带 os_release 时照内容', () => {
    const plain = imported(PC_TEMPLATE)
    expect([plain.draft.os, plain.osGuessed]).toEqual(['windows', true])
    const linux = imported({ ...PC_TEMPLATE, os_release: { id: 'ubuntu' } })
    expect([linux.draft.os, linux.osGuessed]).toEqual(['linux', false])
    const said = imported({ ...PC_TEMPLATE, os: 'linux' })
    expect([said.draft.os, said.osGuessed]).toEqual(['linux', false])
  })

  it('kin-computer 分节格式（cores / threads / ram_gb）与本页保存格式都能读', () => {
    const { mem_devices: _mem, ...rest } = PC_TEMPLATE
    const kin = imported({
      ...rest,
      processor: {
        Version: PC_HARDWARE.cpu_model,
        cpuid_vendor: 'GenuineIntel',
        cores: 14,
        threads: 20,
      },
      ram_gb: 32,
    })
    expect(kin.draft.hardware).toEqual(PC_HARDWARE)
    const saved = imported({
      name: '前台',
      os: 'linux',
      hardware: PC_HARDWARE,
      preset: { timezone: 'America/New_York' },
    })
    expect(saved.draft).toMatchObject({
      name: '前台',
      os: 'linux',
      hardware: PC_HARDWARE,
      timezone: 'America/New_York',
    })
  })

  it('分节类型不对时整份拒收', () => {
    const res = parseSpecImport(
      JSON.stringify({ ...PC_TEMPLATE, processor: 'i5' })
    )
    expect(res).toEqual({
      ok: false,
      error: '字段类型不对，改正后再导入：processor 应为对象',
    })
  })
})

const MAC_TEMPLATE = {
  model_identifier: 'Mac14,2',
  arch: 'arm64',
  model_name: 'MacBook Air',
  marketing_name: 'MacBook Air (M2, 2022)',
  chip_brand: 'Apple M2',
  cores: { total: 8, perf: 4, eff: 4 },
  threads: 8,
  ram_options_gb: [8, 16, 24],
  ssd_models: ['APPLE SSD AP0256Z', 'APPLE SSD AP0512Z'],
}

describe('规格：一键导入的取值、名称与预检内容', () => {
  it('内存、磁盘有几种可选时取第一个，并写明', () => {
    const { draft, notes } = imported(MAC_TEMPLATE)
    expect(draft.hardware.ram_gb).toBe('8')
    expect(draft.hardware.ssd_model).toBe('APPLE SSD AP0256Z')
    expect(notes).toEqual([
      '内存有 8 / 16 / 24 GB 几种，已取 8 GB',
      '磁盘有 2 种，已取 APPLE SSD AP0256Z',
    ])
    expect(specDraftErrors(draft)).toEqual({})
  })

  it('没带名称时用机型名，不出现「未命名」，最长 64 字', () => {
    const name = (doc: unknown) => imported(doc).draft.name
    const { marketing_name: _m, ...noMarketing } = MAC_TEMPLATE
    expect(name(MAC_TEMPLATE)).toBe('MacBook Air (M2, 2022)')
    expect(name(noMarketing)).toBe('MacBook Air')
    expect(name({ model_identifier: 'Mac14,2' })).toBe('Mac14,2')
    expect(name({ chip_brand: 'Apple M2' })).toBe('Apple M2')
    expect(name(PC_TEMPLATE)).toBe('Dell Inc. OptiPlex SFF 7010')
    expect(name({ processor: { Version: 'i5-13500' } })).toBe('i5-13500')
    expect(name({ bios: { Vendor: 'Dell Inc.' } })).toBe('Dell Inc.')
    expect(
      name({ ...MAC_TEMPLATE, marketing_name: 'z'.repeat(90) })
    ).toHaveLength(64)
  })

  it('一台走单台，多台走特征库；一条的数组、profiles、JSONL 也算一台', () => {
    const kind = (text: string) => readFeatures(text).kind
    const one = JSON.stringify(MAC_TEMPLATE)
    const pc = JSON.stringify(PC_TEMPLATE)
    expect(kind('  ')).toBe('empty')
    expect(kind(one)).toBe('spec')
    expect(kind(`[${pc}]`)).toBe('spec')
    expect(kind(`{"schema_version":2,"profiles":[${one}]}`)).toBe('spec')
    expect(readFeatures(`[${one},${pc}]`)).toMatchObject({
      kind: 'batch',
      count: 2,
    })
    expect(readFeatures(`${one}\n${pc}\n`)).toMatchObject({
      kind: 'batch',
      count: 2,
    })
    expect(kind('{"type":"vm2api-vm-package","vm":{}}')).toBe('package')
    expect(kind('[]')).toBe('error')
    expect(kind('{"model_identifier":')).toBe('error')
  })

  it('送检内容补成库模板形状，原有字段一个不少（密钥要让后端看到）', () => {
    const doc = {
      ...FORM_SHAPE,
      hardware: { ...FORM_SHAPE.hardware, api_key: 'FAKE-DEMO-ONLY' },
      notes: { token: 'FAKE-DEMO-ONLY-2' },
    }
    const sent = JSON.parse(imported(doc).validateContent)
    // 原对象整份保留，后端报的位置和用户贴的内容一致。
    expect(sent.hardware).toEqual(doc.hardware)
    expect(sent.notes).toEqual(doc.notes)
    expect(sent).toMatchObject({
      model_identifier: 'Mac14,2',
      cores: { total: 8, perf: 4, eff: 4 },
      ram_options_gb: [16],
      ssd_models: ['APPLE SSD AP0512Z'],
      marketing_name: 'MacBook Air',
      // 提到顶层，后端才会计入「已剥离」。
      serial_number: 'SYNTHETIC-SERIAL',
    })
    const pc = JSON.parse(
      imported({
        os: 'windows',
        hardware: { ...PC_HARDWARE, bios_vendor: undefined, password: 'FAKE' },
      }).validateContent
    )
    expect(pc.hardware.password).toBe('FAKE')
    expect(pc).toMatchObject({
      system: { Manufacturer: 'Dell Inc.' },
      bios: { Vendor: 'Dell Inc.' },
      mem_devices: [{ Size: '32 GB' }],
    })
  })
})
