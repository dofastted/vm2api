import { lazy, Suspense, useCallback, useMemo, useRef, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import type { VmBatchAction } from './vm-batch-model'
import {
  batchActionPermissions,
  toggleRangeSelection,
  type VmBatchSelection,
} from './vm-batch-selection'

const VmBatchBar = lazy(() =>
  import('./vm-batch-bar').then((m) => ({ default: m.VmBatchBar }))
)

/** 列表页的批量勾选：开关、已选、连选锚点和正在确认的操作。 */
export function useVmBatch({
  enabled,
  slotById,
  visible,
  orderedIds,
}: {
  /** 当前账号能不能批量操作。 */
  enabled: boolean
  slotById: ReadonlyMap<string, Vm>
  /** 全部筛选结果。 */
  visible: Vm[]
  /** 屏幕上从上到下的顺序，Shift 连选按它走。 */
  orderedIds: readonly string[]
}) {
  const [on, setOn] = useState(false)
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set())
  const [selectAnchor, setSelectAnchor] = useState<string | null>(null)
  const [action, setAction] = useState<VmBatchAction | null>(null)
  const liveSelectedIds = useMemo(() => {
    if (!selectedIds.size) return new Set<string>()
    const next = new Set<string>()
    for (const id of selectedIds) {
      if (slotById.has(id)) next.add(id)
    }
    return next
  }, [selectedIds, slotById])
  const selectedVms = useMemo(() => {
    const out: Vm[] = []
    for (const id of liveSelectedIds) {
      const vm = slotById.get(id)
      if (vm) out.push(vm)
    }
    return out
  }, [liveSelectedIds, slotById])
  const visibleIdSet = useMemo(
    () => new Set(visible.map((vm) => vm.id)),
    [visible]
  )
  const hiddenSelectedCount = useMemo(() => {
    let n = 0
    for (const id of liveSelectedIds) {
      if (!visibleIdSet.has(id)) n += 1
    }
    return n
  }, [liveSelectedIds, visibleIdSet])
  const orderedIdsRef = useRef(orderedIds)
  orderedIdsRef.current = orderedIds
  const selectAnchorRef = useRef(selectAnchor)
  selectAnchorRef.current = selectAnchor
  const handleToggleSelect = useCallback((id: string, shiftKey = false) => {
    setSelectedIds((prev) =>
      toggleRangeSelection(
        orderedIdsRef.current,
        prev,
        id,
        selectAnchorRef.current,
        shiftKey
      )
    )
    setSelectAnchor(id)
  }, [])
  const handleToggleManySelect = useCallback(
    (ids: string[], select: boolean) => {
      setSelectedIds((prev) => {
        const next = new Set(prev)
        for (const id of ids) {
          if (select) next.add(id)
          else next.delete(id)
        }
        return next
      })
    },
    []
  )
  const clear = useCallback(() => {
    setSelectedIds(new Set())
    setSelectAnchor(null)
  }, [])
  const exit = useCallback(() => {
    setOn(false)
    clear()
    setAction(null)
  }, [clear])
  const selection: VmBatchSelection | undefined = useMemo(
    () =>
      enabled && on
        ? {
            selectedIds: liveSelectedIds,
            onToggle: handleToggleSelect,
            onToggleMany: handleToggleManySelect,
          }
        : undefined,
    [enabled, on, liveSelectedIds, handleToggleSelect, handleToggleManySelect]
  )
  const selectIds = (ids: string[], how: 'replace' | 'toggle-all') => {
    if (how === 'replace') {
      setSelectedIds(new Set(ids))
      setSelectAnchor(null)
      return
    }
    const allIn = ids.length > 0 && ids.every((id) => liveSelectedIds.has(id))
    setSelectedIds((prev) => {
      const next = new Set(prev)
      for (const id of ids) {
        if (allIn) next.delete(id)
        else next.add(id)
      }
      return next
    })
  }
  /** 做完的从已选里去掉，失败的留着好重试。 */
  const drop = (ids: readonly string[]) => {
    if (!ids.length) return
    const done = new Set(ids)
    setSelectedIds((prev) => {
      const next = new Set<string>()
      for (const id of prev) {
        if (!done.has(id)) next.add(id)
      }
      return next
    })
  }
  return {
    on,
    enter: () => setOn(true),
    exit,
    clear,
    /** 勾选状态下才有，传给行和方格。 */
    selection,
    selectedVms,
    hiddenSelectedCount,
    selectIds,
    drop,
    action,
    setAction,
  }
}

export type VmBatch = ReturnType<typeof useVmBatch>

export function VmBatchToolbar({
  batch,
  visible,
  pageIds,
  role,
  className = 've-batch',
}: {
  batch: VmBatch
  visible: Vm[]
  pageIds?: readonly string[]
  role: string | null | undefined
  className?: string
}) {
  if (!batch.selection) return null
  return (
    <Suspense fallback={null}>
      <VmBatchBar
        className={className}
        visibleVms={visible}
        pageIds={pageIds}
        selectedVms={batch.selectedVms}
        hiddenSelectedCount={batch.hiddenSelectedCount}
        perms={batchActionPermissions(role)}
        onSelectIds={batch.selectIds}
        onClear={batch.clear}
        onTrigger={batch.setAction}
        onExit={batch.exit}
      />
    </Suspense>
  )
}
