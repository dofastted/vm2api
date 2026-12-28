import type { BillingItem } from '@/types/panel-billing'
import type { Vm } from '@/types/panel-vm'
import { type VmKind, vmKindOf } from '@/lib/vm-kind'

export type BillingPlatform = VmKind | 'gemini'

export function emptyTotals(): BillingItem {
  return {
    requests: 0,
    ok: 0,
    fail: 0,
    tokens_in: 0,
    tokens_out: 0,
    cost_usd: 0,
  }
}

function addItem(acc: BillingItem, row: BillingItem): BillingItem {
  return {
    requests: acc.requests + row.requests,
    ok: acc.ok + row.ok,
    fail: acc.fail + row.fail,
    tokens_in: acc.tokens_in + row.tokens_in,
    tokens_out: acc.tokens_out + row.tokens_out,
    cost_usd: acc.cost_usd + row.cost_usd,
  }
}

function lookupBillingVm(
  vmId: string | null | undefined,
  vms: Map<string, Vm> | undefined
): Vm | undefined {
  if (!vmId || !(vms instanceof Map)) return undefined
  const direct = vms.get(vmId)
  if (direct) return direct
  if (vmId.startsWith('gemini:')) {
    return vms.get(vmId.slice('gemini:'.length))
  }
  return vms.get(`gemini:${vmId}`)
}

/**
 * 按槽位种类拆 Claude / GPT / Gemini。查不到槽位（还没加载、已删除）时不猜：
 * `gemini:*` 明确归入 Gemini；其余未知槽位不默认 Claude，避免把 GPT 费用算进 Claude。
 */
export function splitBilling(
  items: BillingItem[],
  groupBy: 'vm' | 'key',
  vms: Map<string, Vm>
) {
  const rows = items.map((row) => {
    const vm = lookupBillingVm(row.vm_id, vms)
    const kind: BillingPlatform | null =
      groupBy !== 'vm'
        ? null
        : vm?.gemini || row.vm_id?.startsWith('gemini:')
          ? 'gemini'
          : vm
            ? vmKindOf(vm)
            : null
    return { row, vm, kind }
  })
  let claude = emptyTotals()
  let gpt = emptyTotals()
  let gemini = emptyTotals()
  let other = emptyTotals()
  for (const item of rows) {
    if (item.kind === 'codex') gpt = addItem(gpt, item.row)
    else if (item.kind === 'gemini') gemini = addItem(gemini, item.row)
    else if (item.kind === 'claude') claude = addItem(claude, item.row)
    else if (groupBy === 'vm') other = addItem(other, item.row)
  }
  return { rows, claude, gpt, gemini, other }
}
