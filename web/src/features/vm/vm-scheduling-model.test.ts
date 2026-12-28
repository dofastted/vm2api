import type { Vm } from '@/types/panel-vm'
import { expect, it } from 'vitest'
import { draftOf, fmtQuota, patchOf } from './vm-scheduling-model'

it('keeps explicit WS zero separate from clearing an OpenAI override', () => {
  const vm = {
    id: 'slot',
    platform: 'openai',
    family: 'codex',
    ws_warm_target: 10,
    ws_warm_effective: 5,
  } as Vm
  const draft = draftOf(vm)
  expect(draft.warm).toEqual({ own: false, value: 10 })
  draft.warm = { own: true, value: 0 }
  expect(patchOf(vm, draft)).toEqual({ ws_warm_target: 0 })
  expect(patchOf({ id: 'claude' }, draft)).not.toHaveProperty('ws_warm_target')
  vm.ws_warm_target_override = true
  vm.ws_warm_target = 0
  draft.warm.own = false
  expect(patchOf(vm, draft)).toEqual({ ws_warm_target: null })
})

it('edits only supported Codex windows and clears the final override', () => {
  const vm = {
    id: 'slot',
    platform: 'openai',
    family: 'codex',
    openai_quota_inherited: { limit_5h: 0.89, limit_7d: 0.95 },
  } as Vm
  const draft = draftOf(vm)
  expect(draft.quota.limit_5h.value).toBe(89)
  draft.quota.limit_7d = { own: true, value: 80 }
  draft.quota.block_on_5h.own = true
  expect(patchOf(vm, draft).quota_override).toEqual({ limit_7d: 0.8 })
  vm.quota_override = { limit_7d: 0.8 }
  draft.quota.limit_7d.own = false
  expect(patchOf(vm, draft).quota_override).toBeNull()
})

it('handles 3-way Codex daily_image_limit override (inherit vs 0 unlimited vs cap)', () => {
  expect(fmtQuota('daily_image_limit', 0)).toBe('不限')
  expect(fmtQuota('daily_image_limit', 15)).toBe('15 张/天')
  const vm = {
    id: 'slot-img',
    platform: 'openai',
    family: 'codex',
    openai_quota_inherited: {
      limit_5h: 0.95,
      limit_7d: 0.95,
      daily_image_limit: 20,
    },
  } as Vm
  const draft = draftOf(vm)
  expect(draft.quota.daily_image_limit).toEqual({ own: false, value: 20 })
  draft.quota.daily_image_limit = { own: true, value: 0 }
  expect(patchOf(vm, draft).quota_override).toEqual({ daily_image_limit: 0 })
  draft.quota.daily_image_limit = { own: true, value: 12 }
  expect(patchOf(vm, draft).quota_override).toEqual({ daily_image_limit: 12 })
})
