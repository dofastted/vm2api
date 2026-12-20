import { useEffect, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { type SlotAccount, slotAccount, useSlotAccount } from './queries'

// 只在本页内存保留草稿。失效后只留提示标记，不保留旧账号明文。
export type JsonDrafts = Map<
  string,
  { account: SlotAccount; baseline: string; text: string } | 'expired'
>

export function expireSlotDraft(drafts: JsonDrafts, id: string, vm?: Vm) {
  const draft = drafts.get(id)
  if (!draft || draft === 'expired') return
  const current = vm && slotAccount(vm, draft.account)
  if (!current || draft.account.key !== current.key) drafts.set(id, 'expired')
  else if (draft.account !== current)
    drafts.set(id, { ...draft, account: current })
}

export function useSlotDrafts(vm: Vm, shared?: JsonDrafts) {
  const [drafts] = useState<JsonDrafts>(() => shared ?? new Map())
  const draft = drafts.get(vm.id)
  const account = useSlotAccount(
    vm,
    draft && draft !== 'expired' ? draft.account : undefined
  )
  useEffect(() => expireSlotDraft(drafts, vm.id, vm), [drafts, vm])
  return { drafts, account }
}
