import { expect, it } from 'vitest'
import type { Vm } from '@/types/panel-vm'
import { draftOf, patchOf } from './vm-scheduling-model'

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
