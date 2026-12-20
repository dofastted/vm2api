import { useEffect, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { slotAccount } from './queries'

// 只在本页内存保留草稿。失效后只留提示标记，不保留旧账号明文。
export type JsonDrafts = Map<
  string,
  { account: string; baseline: string; text: string } | 'expired'
>

export function expireSlotDraft(
  drafts: JsonDrafts,
  id: string,
  account?: string
) {
  const draft = drafts.get(id)
  if (draft && draft !== 'expired' && draft.account !== account)
    drafts.set(id, 'expired')
}

export function useSlotDrafts(vm: Vm, shared?: JsonDrafts) {
  const [drafts] = useState<JsonDrafts>(() => shared ?? new Map())
  const account = JSON.stringify(slotAccount(vm))
  useEffect(
    () => expireSlotDraft(drafts, vm.id, account),
    [drafts, vm.id, account]
  )
  return { drafts, account }
}
