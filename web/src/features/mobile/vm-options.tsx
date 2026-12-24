import type { ReactNode } from 'react'
import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { CheckSquare, Import, Move, Plus } from 'lucide-react'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { SupplierFilterSelect } from '@/features/afo/supplier-filter'
import { UsageLegend } from '@/features/vm/vm-brief-parts'
import { VM_SORTS } from '@/features/vm/vm-sort-options'
import type { VmSortKey } from '@/features/vm/vm-table'
import { TREE_GROUPS, type TreePrefs } from '@/features/vm/vm-tree-model'
import { BottomSheet } from './bottom-sheet'
import type { MobileVmPrefs } from './mobile-prefs'

const MANUAL_SORT = 'manual'

/** 这几种从小到大看更顺手，其余从大到小；和电脑版一致。 */
const ASC_FIRST: ReadonlySet<string> = new Set([
  'slot',
  'name',
  'status',
  'remain',
  'expiry',
])

function Line({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className='m-line'>
      <span>{label}</span>
      {children}
    </div>
  )
}

/** 平时用不着、但手机上也要能做的：创建、导入、批量、排序、分支和显示。 */
export function VmOptions({
  open,
  onOpenChange,
  prefs,
  onPrefs,
  tree,
  onTree,
  slots,
  isAfoMode,
  isAdmin,
  readOnly,
  canCreate,
  canBatch,
  canGroupByNode,
  onCreate,
  onBatch,
  onOrder,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  prefs: MobileVmPrefs
  onPrefs: (next: Partial<MobileVmPrefs>) => void
  tree: TreePrefs
  onTree: (next: Partial<TreePrefs>) => void
  slots: Vm[]
  isAfoMode: boolean
  isAdmin: boolean
  readOnly: boolean
  canCreate: boolean
  canBatch: boolean
  canGroupByNode: boolean
  onCreate: () => void
  onBatch: () => void
  onOrder: () => void
}) {
  const board = prefs.view === 'board'
  const manual = board && tree.manual
  const act = (run: () => void) => () => {
    onOpenChange(false)
    run()
  }
  return (
    <BottomSheet open={open} onOpenChange={onOpenChange} title='显示和操作'>
      <div className='m-body'>
        <ul className='m-acts'>
          {canCreate ? (
            <li>
              <button type='button' onClick={act(onCreate)}>
                <Plus aria-hidden />
                创建槽位
              </button>
            </li>
          ) : null}
          {isAdmin ? (
            <li>
              <Link to='/import' search={{ tab: 'gemini' }}>
                <Import aria-hidden />
                导入 Gemini
              </Link>
            </li>
          ) : null}
          {canBatch ? (
            <li>
              <button type='button' onClick={act(onBatch)}>
                <CheckSquare aria-hidden />
                批量操作
              </button>
            </li>
          ) : null}
          {board ? (
            <li>
              <button type='button' onClick={act(onOrder)}>
                <Move aria-hidden />
                调整顺序
              </button>
            </li>
          ) : null}
        </ul>
        <section>
          <h3>排列</h3>
          {board && canGroupByNode ? (
            <div role='group' aria-label='分支' className='m-seg'>
              {TREE_GROUPS.map(([key, label]) => (
                <button
                  key={key}
                  type='button'
                  aria-pressed={tree.groupBy === key}
                  onClick={() => onTree({ groupBy: key })}
                >
                  {label}
                </button>
              ))}
            </div>
          ) : null}
          <Line label='排序'>
            <Select
              value={manual ? MANUAL_SORT : prefs.sort}
              onValueChange={(next) => {
                if (next === MANUAL_SORT) return onTree({ manual: true })
                if (manual) onTree({ manual: false })
                onPrefs({
                  sort: next as VmSortKey,
                  dir: ASC_FIRST.has(next) ? 'asc' : 'desc',
                })
              }}
            >
              <SelectTrigger aria-label='排序'>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {board && tree.order.length ? (
                  <SelectItem value={MANUAL_SORT}>自定义顺序</SelectItem>
                ) : null}
                {VM_SORTS.map(([key, label]) => (
                  <SelectItem key={key} value={key}>
                    {label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Line>
          {manual ? null : (
            <div role='group' aria-label='排序方向' className='m-seg'>
              {(
                [
                  ['asc', '从小到大'],
                  ['desc', '从大到小'],
                ] as const
              ).map(([key, label]) => (
                <button
                  key={key}
                  type='button'
                  aria-pressed={prefs.dir === key}
                  onClick={() => onPrefs({ dir: key })}
                >
                  {label}
                </button>
              ))}
            </div>
          )}
          <label className='m-line'>
            <span>需关注置顶</span>
            <Switch
              checked={prefs.pin}
              onCheckedChange={(pin) => onPrefs({ pin })}
            />
          </label>
          <label className='m-line'>
            <span>显示编号</span>
            <Switch
              checked={prefs.showCode}
              onCheckedChange={(showCode) => onPrefs({ showCode })}
            />
          </label>
        </section>
        {readOnly ? null : (
          <section className='m-supplier'>
            <h3>供应商</h3>
            <SupplierFilterSelect
              slots={slots}
              value={prefs.supplier}
              onChange={(supplier) => onPrefs({ supplier })}
              forceShow={isAfoMode}
            />
            <p className='ve-note'>没有标记过供应商时这里是空的。</p>
          </section>
        )}
        <section>
          <h3>额度颜色</h3>
          <UsageLegend />
        </section>
      </div>
    </BottomSheet>
  )
}
