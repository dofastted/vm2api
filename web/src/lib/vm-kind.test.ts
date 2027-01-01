import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  catalogForVm,
  compareSlotOrder,
  indexVms,
  isAutoSlotName,
  isCodexVm,
  isGptCatalogId,
  isHostRuntimeVm,
  isLegacyContainerCodexVm,
  kindFromModel,
  platformLabel,
  slotAccountLabel,
  slotCodeOf,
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

it('编号和序号成对读取，兼容 297、非数字 ID 和 Gemini', () => {
  const old: Vm = { id: 'vm-70', slot_code: 'vm-a-19', slot_seq: 19 }
  const aligned: Vm = {
    ...old,
    display_slot_code: 'vm-a-70',
    display_slot_seq: 70,
  }
  const pair = (vm: Vm) => [slotCodeOf(vm), slotSeqOf(vm)]
  expect(pair(aligned)).toEqual(['vm-a-70', 70])
  expect(pair(old)).toEqual(['vm-a-19', 19])
  expect(pair({ ...aligned, display_slot_seq: undefined })).toEqual([
    'vm-a-19',
    19,
  ])
  expect(pair({ ...old, id: 'vm-t227b' })).toEqual(['vm-a-19', 19])
  expect(pair({ id: 'gemini:abc', slot_code: 'g-04', slot_seq: 4 })).toEqual([
    'g-04',
    4,
  ])
  const codex = {
    platform: 'openai',
    display_slot_code: 'vm-c-01',
    display_slot_seq: 1,
  }
  expect(
    [
      { ...codex, id: 'vm-codex-01' },
      { ...codex, id: 'vm-01' },
    ]
      .sort(compareSlotOrder)
      .map((v) => v.id)
  ).toEqual(['vm-01', 'vm-codex-01'])
})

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
    expect(isLegacyContainerCodexVm(hostCodex)).toBe(false)
    expect(slotRawEmail(hostCodex)).toBe('codex@openai.example')

    expect(vmRuntimeTypeOf(legacyCodex)).toBe('docker')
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

  it('prefers email first, then custom name, then slot code, then id', () => {
    expect(
      slotDisplayTitle({
        id: 'vm-01',
        slot_code: 'vm-a-01',
        name: 'Claude 01',
        email: '12345678@gmail21321.com',
      })
    ).toBe('12345678@gmail21321.com')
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
