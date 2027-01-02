import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import type { Vm } from '@/types/panel-vm'
import { X } from 'lucide-react'
import { storedUser } from '@/lib/session'
import { originalSlotLabel, slotCodeOf, slotListName } from '@/lib/vm-kind'

const Labels = createContext(new Map<string, string>())

export function SlotNumbers({
  vms,
  query,
  children,
}: {
  vms: Vm[]
  query: string
  children: ReactNode
}) {
  const labels = useMemo(() => {
    const needle = query.trim().toLowerCase()
    const counts = new Map<string, number>()
    for (const vm of vms) {
      const code = slotCodeOf(vm)
      if (code) counts.set(code, (counts.get(code) ?? 0) + 1)
    }
    const result = new Map<string, string>()
    for (const vm of vms) {
      const code = slotCodeOf(vm)
      const match =
        needle && code.toLowerCase() === needle
          ? '现号匹配'
          : needle && vm.slot_code?.toLowerCase() === needle
            ? '原号匹配'
            : ''
      if (match || (counts.get(code) ?? 0) > 1)
        result.set(vm.id, [match, vm.id].filter(Boolean).join(' · '))
    }
    return result
  }, [vms, query])
  return <Labels.Provider value={labels}>{children}</Labels.Provider>
}

export function SlotListLabel({ vm }: { vm: Vm }) {
  const hint = useContext(Labels).get(vm.id)
  return hint ? (
    <>
      <span className='font-medium'>{hint}</span> · {slotListName(vm)}
    </>
  ) : (
    slotListName(vm)
  )
}

export function SlotNumberNotice({ vms }: { vms: Vm[] }) {
  const [visible, setVisible] = useState(false)
  const changed = vms.some(
    (vm) => vm.display_slot_code && originalSlotLabel(vm)
  )
  useEffect(() => {
    if (!changed) return
    try {
      const key = `kin.vm.number-alignment.298:${storedUser() || ''}`
      if (localStorage.getItem(key)) return
      localStorage.setItem(key, '1')
    } catch {
      return setVisible(true)
    }
    setVisible(true)
  }, [changed])
  if (!visible) return null
  return (
    <aside
      role='status'
      className='my-2 flex items-center justify-between gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm'
    >
      <span>
        编号已按实际 ID 对齐，默认顺序会调整一次。原号仍可搜索，操作前请核对实际
        ID。
      </span>
      <button
        type='button'
        aria-label='关闭编号提示'
        className='shrink-0 rounded p-2 hover:bg-muted'
        onClick={() => setVisible(false)}
      >
        <X className='size-4' />
      </button>
    </aside>
  )
}
