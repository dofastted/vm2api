import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  catalogForVm,
  compareSlotOrder,
  indexVms,
  isAutoSlotName,
  isCodexVm,
  isGptCatalogId,
  isHostCodexVm,
  isHostRuntimeVm,
  isLegacyContainerCodexVm,
  kindFromModel,
  platformLabel,
  compactEmail,
  clipLabel,
  formatSlotEmail,
  slotAccountLabel,
  slotCodeOf,
  slotCredentialLabel,
  slotCustomName,
  slotDisplayTitle,
  slotNameLabel,
  slotRawEmail,
  slotSeqOf,
  slotUnboundLabel,
  vmKindOf,
  vmRuntimeTypeOf,
} from '@/lib/vm-kind'
import { parseSlotCode, parseVmNum, vmIdOf } from '@/lib/vm-name'

describe('vmKindOf', () => {
  it('defaults unmarked slots to Claude', () => {
    expect(vmKindOf({ id: 'vm-01', inference_engine: 'rust' })).toBe('claude')
    expect(platformLabel({ id: 'vm-01' })).toBe('Claude')
  })

  it('reads explicit openai/codex', () => {
    const vm = { id: 'vm-codex-01', platform: 'openai', family: 'codex' }
    expect(isCodexVm(vm)).toBe(true)
    expect(platformLabel(vm)).toBe('GPT')
  })

  it('lets explicit anthropic win leftover Codex flags', () => {
    const vm: Vm = {
      id: 'vm-01',
      platform: 'anthropic',
      family: 'claude',
      codex_kernel: true,
    }
    expect(isCodexVm(vm)).toBe(false)
  })

  it('keeps legacy unmarked Codex flags', () => {
    expect(isCodexVm({ id: 'a', codex_kernel: true })).toBe(true)
    expect(
      isCodexVm({ id: 'b', inference_engine: 'codex' } as unknown as Vm)
    ).toBe(true)
    expect(isCodexVm({ id: 'c', runtime: { codex_kernel: '1' } })).toBe(true)
  })

  it('classifies host vs legacy container Codex runtimes and reads computer_profile email', () => {
    const hostCodex: Vm = {
      id: 'vm-c-01',
      platform: 'openai',
      family: 'codex',
      runtime_type: 'host',
      computer_profile: { account: { email: 'codex@openai.example' } },
    }
    const legacyCodex: Vm = {
      id: 'vm-c-02',
      platform: 'openai',
      family: 'codex',
      runtime_type: 'docker',
    }
    expect(vmRuntimeTypeOf(hostCodex)).toBe('host')
    expect(isHostRuntimeVm(hostCodex)).toBe(true)
    expect(isHostCodexVm(hostCodex)).toBe(true)
    expect(isLegacyContainerCodexVm(hostCodex)).toBe(false)
    expect(slotRawEmail(hostCodex)).toBe('codex@openai.example')

    expect(vmRuntimeTypeOf(legacyCodex)).toBe('docker')
    expect(isHostCodexVm(legacyCodex)).toBe(false)
    expect(isLegacyContainerCodexVm(legacyCodex)).toBe(true)
  })
})

describe('kindFromModel / slotAccountLabel', () => {
  it('classifies GPT models and openai protocol as Codex', () => {
    expect(kindFromModel('gpt-5.4')).toBe('codex')
    expect(kindFromModel('claude-sonnet-5', 'openai')).toBe('codex')
    expect(kindFromModel('claude-sonnet-5')).toBe('claude')
  })

  it('prefers email over slot id', () => {
    expect(
      slotAccountLabel({ id: 'vm-01', email: 'a@x.com' }, { vmId: 'vm-01' })
    ).toBe('a@x.com')
    expect(slotAccountLabel(undefined, { vmId: 'vm-09' })).toBe('vm-09')
    expect(indexVms([{ id: 'vm-01' }]).get('vm-01')?.id).toBe('vm-01')
  })

  it('shortens long local parts and keeps a short domain', () => {
    expect(compactEmail('a@x.com')).toBe('a@x.com')
    expect(compactEmail('someone.with.a.very.long.name@gmail.com', 22)).toBe(
      'someone.wit…@gmail.com'
    )
    expect(compactEmail('user@verylongcorporatedomain.example.com', 22)).toBe(
      'user@example.com'
    )
    expect(compactEmail('no-at-but-extremely-long-label-here', 12)).toBe(
      'no-at-but-e…'
    )
  })

  it('clips left-side names to 10 characters', () => {
    expect(clipLabel('vm-01')).toBe('vm-01')
    expect(clipLabel('account@example.com')).toBe('account@ex…')
    expect(clipLabel('十个字符刚好够用啊啊')).toBe('十个字符刚好够用啊啊')
    expect(clipLabel('十个字符刚好够用啊啊多')).toBe('十个字符刚好够用啊啊…')
  })

  it('formats slot emails with 5-char prefix and 5-char domain after @', () => {
    expect(formatSlotEmail('12345678@gmail21321.com')).toBe('12345...@gmail')
    expect(formatSlotEmail('12346578@gamil21321.com')).toBe('12346...@gamil')
    expect(formatSlotEmail('account@example.com')).toBe('accou...@examp')
    expect(formatSlotEmail('alice@gmail.com')).toBe('alice@gmail')
    expect(formatSlotEmail('a@example.com')).toBe('a@examp')
    expect(formatSlotEmail('a@x.com')).toBe('a@x.com')
    expect(formatSlotEmail('user@a.io')).toBe('user@a.io')
    expect(formatSlotEmail('  ')).toBe('')
  })

  it('prefers email first, then custom name, then slot code, then id', () => {
    // 邮箱优先展示，避免不同账号靠编号/前缀撞名
    expect(
      slotDisplayTitle({
        id: 'vm-01',
        slot_code: 'vm-a-01',
        name: 'Claude 01',
        email: '12345678@gmail21321.com',
      })
    ).toBe('12345678@gmail21321.com')
    // Gemini 多来源邮箱兜底（top-level / account.email / account.principal_email / computer_profile）
    expect(
      slotDisplayTitle({
        id: 'gem-01',
        gemini: {
          account: { email: '12345678@gmail21321.com' },
        } as Vm['gemini'],
      })
    ).toBe('12345678@gmail21321.com')
    expect(
      slotRawEmail({
        gemini: {
          account: { principal_email: 'principal@gmail.com' },
        } as Vm['gemini'],
      })
    ).toBe('principal@gmail.com')
    expect(
      slotRawEmail({
        gemini: {
          computer_profile: { account: { principal_email: 'cp@gmail.com' } },
        } as Vm['gemini'],
      })
    ).toBe('cp@gmail.com')
    expect(slotRawEmail({})).toBe('')
    // 无邮箱时退回自定义名称 → 槽位编号 → ID
    expect(slotDisplayTitle({ id: 'vm-01', name: 'Claude 01' })).toBe(
      'Claude 01'
    )
    expect(
      slotDisplayTitle({ id: 'vm-01', slot_code: 'vm-a-01', name: '01' })
    ).toBe('vm-a-01')
    expect(slotDisplayTitle({ id: 'vm-01' })).toBe('vm-01')
  })

  it('parses slot codes, extracts custom names without duplicating codes, and orders naturally', () => {
    expect(parseSlotCode('vm-a-01')).toMatchObject({
      prefix: 'vm-a',
      seq: 1,
      code: 'vm-a-01',
    })
    expect(parseSlotCode('vm-c-12')).toMatchObject({
      prefix: 'vm-c',
      seq: 12,
      code: 'vm-c-12',
    })
    expect(parseSlotCode('gemini:g-02')).toMatchObject({
      prefix: 'g',
      seq: 2,
      code: 'g-02',
    })
    expect(parseVmNum('g-09')).toBe(9)
    expect(vmIdOf('vm-a-01')).toBe('vm-a-01')
    expect(vmIdOf('7')).toBe('vm-07')

    expect(
      slotCodeOf({ id: 'gemini-abc', slot_code: 'g-02', slot_seq: 2 })
    ).toBe('g-02')
    expect(
      slotSeqOf({ id: 'gemini-abc', slot_code: 'g-10', slot_seq: 10 })
    ).toBe(10)
    expect(
      slotCustomName({ id: 'vm-01', slot_code: 'vm-a-01', name: '01' })
    ).toBe('')
    expect(
      slotCustomName({ id: 'vm-01', slot_code: 'vm-a-01', name: '主力槽' })
    ).toBe('主力槽')
    // 历史槽位升级后 vm.name === vm.slot_code 或旧纯数字/vm-NN 均不算自定义备注
    for (const auto of [
      'vm-a-01',
      'vm-c-01',
      'VM-C-01',
      'g-01',
      'vm-01',
      'vm-31',
      '01',
      '31',
      'gemini-01',
      'gemini:g-02',
    ]) {
      expect(isAutoSlotName(auto)).toBe(true)
      expect(
        slotCustomName({
          id: 'vm-31',
          slot_code: 'vm-c-01',
          slot_seq: 1,
          name: auto,
        })
      ).toBe('')
    }
    for (const realName of ['主号-Pro', 'team-us', 'Claude 01', 'desk']) {
      expect(isAutoSlotName(realName)).toBe(false)
    }
    expect(
      slotCustomName({
        id: 'vm-31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: '主号-Pro',
        email: 'pro@example.com',
      })
    ).toBe('主号-Pro')
    // #2987: 显式保存与非自动槽位 ID 相同的自定义名称（如 `gpt-demo`）在列表与标题中必须保留，不得被当成自动编号隐藏
    expect(
      slotCustomName({
        id: 'gpt-demo',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: 'gpt-demo',
      })
    ).toBe('gpt-demo')
    expect(
      slotCustomName({
        id: 'gpt-demo',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: 'gpt-demo',
        email: 'demo@openai.example',
      })
    ).toBe('gpt-demo')
    expect(
      slotDisplayTitle({
        id: 'gpt-demo',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: 'gpt-demo',
      })
    ).toBe('gpt-demo')
    expect(
      slotCustomName({
        id: 'gpt-demo',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: 'vm-c-01',
      })
    ).toBe('')
    expect(
      slotCustomName({
        id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
        slot_code: 'g-01',
        slot_seq: 1,
        name: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
      })
    ).toBe('')
    expect(slotCodeOf({ id: 'vm-31', name: 'vm-c-01' })).toBe('vm-c-01')
    expect(
      slotDisplayTitle({
        id: 'vm-31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: '31',
      })
    ).toBe('vm-c-01')
    expect(
      slotDisplayTitle({
        id: 'vm-31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: 'vm-c-01',
      })
    ).toBe('vm-c-01')
    expect(
      slotDisplayTitle({
        id: 'vm-31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        name: '主号-Pro',
      })
    ).toBe('主号-Pro')
    expect(
      slotNameLabel({ id: 'vm-31', slot_code: 'vm-c-01', name: 'vm-c-01' })
    ).toBe('未绑定账号')
    expect(
      slotNameLabel({ id: 'vm-31', slot_code: 'vm-c-01', name: '31' })
    ).toBe('未绑定账号')
    expect(
      slotNameLabel({ id: 'vm-31', slot_code: 'vm-c-01', name: '主号-Pro' })
    ).toBe('主号-Pro')
    expect(slotUnboundLabel({ has_token: false })).toBe('空槽')
    expect(slotUnboundLabel({ has_token: true })).toBe('未绑定邮箱')

    const mixed: Vm[] = [
      {
        id: 'gem-10',
        slot_code: 'g-10',
        slot_seq: 10,
        gemini: {} as Vm['gemini'],
      },
      { id: 'vm-c2', platform: 'openai', slot_code: 'vm-c-02', slot_seq: 2 },
      {
        id: 'gem-2',
        slot_code: 'g-02',
        slot_seq: 2,
        gemini: {} as Vm['gemini'],
      },
      {
        id: 'vm-a10',
        platform: 'anthropic',
        slot_code: 'vm-a-10',
        slot_seq: 10,
      },
      { id: 'vm-a1', platform: 'anthropic', slot_code: 'vm-a-01', slot_seq: 1 },
      { id: 'vm-c1', platform: 'openai', slot_code: 'vm-c-01', slot_seq: 1 },
      {
        id: 'gem-1',
        slot_code: 'g-01',
        slot_seq: 1,
        gemini: {} as Vm['gemini'],
      },
    ]
    expect(
      mixed
        .slice()
        .sort(compareSlotOrder)
        .map((v) => v.slot_code)
    ).toEqual([
      'vm-a-01',
      'vm-a-10',
      'vm-c-01',
      'vm-c-02',
      'g-01',
      'g-02',
      'g-10',
    ])
  })
})

describe('slotCredentialLabel', () => {
  it('shows full emails on blades and local parts on compact units', () => {
    for (const platform of ['openai', 'anthropic']) {
      const vm = {
        id: 'vm-01',
        platform,
        email: 'user@example.com',
        has_token: true,
      }
      expect(slotCredentialLabel(vm)).toBe('user@example.com')
      expect(slotCredentialLabel(vm, true)).toBe('user')
    }
  })

  it('distinguishes imported accounts without email from empty slots at both sizes', () => {
    for (const compact of [false, true]) {
      expect(slotCredentialLabel({ has_token: true }, compact)).toBe(
        '已导入账号 · 邮箱未知'
      )
      expect(slotCredentialLabel({ has_refresh: true }, compact)).toBe(
        '已导入账号 · 邮箱未知'
      )
      expect(slotCredentialLabel({ has_token: false }, compact)).toBe('空槽')
      expect(
        slotCredentialLabel({ email: '  ', has_token: true }, compact)
      ).toBe('已导入账号 · 邮箱未知')
    }
  })
})

describe('catalogForVm', () => {
  const items = [
    { id: 'claude-sonnet-5', family: 'sonnet' },
    { id: 'gpt-5.4', family: 'codex' },
    { id: 'gpt-5.6' },
  ]

  it('keeps only GPT ids on Codex slots', () => {
    const vm = { id: 'vm-codex-01', platform: 'openai', family: 'codex' }
    expect(catalogForVm(items, vm).map((m) => m.id)).toEqual([
      'gpt-5.4',
      'gpt-5.6',
    ])
    expect(isGptCatalogId('gpt-5.4', 'codex')).toBe(true)
  })

  it('hides GPT ids on Claude slots', () => {
    const vm = { id: 'vm-01', platform: 'anthropic', family: 'claude' }
    expect(catalogForVm(items, vm).map((m) => m.id)).toEqual([
      'claude-sonnet-5',
    ])
  })
})
