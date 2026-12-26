import { useCallback, useEffect, useMemo, useState } from 'react'
import { extensionForRole } from '@/extensions/registry'
import type { Vm } from '@/types/panel-vm'
import { Monitor, Search, SlidersHorizontal, X } from 'lucide-react'
import { switchPhoneView, usePhoneView } from '@/lib/phone-view'
import { Button } from '@/components/ui/button'
import { Main } from '@/components/layout/main'
import { QueryGate } from '@/components/query-gate'
import {
  buildSupplierFilterOptions,
  matchesSupplierFilter,
} from '@/features/afo/types'
import { GeminiListNotice } from '@/features/vm/gemini-list-notice'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { useVmSlots } from '@/features/vm/use-vm-slots'
import { useVmBatch, VmBatchToolbar } from '@/features/vm/vm-batch'
import { canUseVmBatch } from '@/features/vm/vm-batch-selection'
import { fleetSummary, groupSlots } from '@/features/vm/vm-brief-model'
import { useVmListDialogs } from '@/features/vm/vm-list-dialogs'
import {
  PLATFORM_LABELS,
  VM_PLATFORMS,
  type VmPlatform,
} from '@/features/vm/vm-platform'
import { POOLS } from '@/features/vm/vm-posture'
import { VM_STATES, type VmListState } from '@/features/vm/vm-rack-model'
import { filterVms, matchesKind, sortVms } from '@/features/vm/vm-table'
import { VendorIcon } from '@/features/vm/vm-vendor-icon'
import { HeaderActions } from './header-slot'
import { MOBILE_VM_DEFAULTS, useMobileVmPrefs } from './mobile-prefs'
import { SlotStage } from './slot-stage'
import { VmOptions } from './vm-options'
import { MobileVmRows } from './vm-rows'
import type { OpenedSlot } from './vm-sheet'
import { VmSummary } from './vm-summary'

const STATES = Object.keys(VM_STATES) as VmListState[]

/** 手机版虚拟机页：上面是整体情况，下面一行一台。选择存在手机自己的偏好里。 */
export function MobileVmPage({
  platform,
  onPlatformChange,
}: {
  platform?: VmPlatform
  onPlatformChange: (platform: VmPlatform | undefined) => void
}) {
  const data = useVmSlots()
  const { me, vmsQ, gemini, isAdmin, readOnly, slots, loaded } = data
  const [prefs, patch] = useMobileVmPrefs()
  const [q, setQ] = useState('')
  const [optionsOpen, setOptionsOpen] = useState(false)
  const [opened, setOpened] = useState<OpenedSlot | null>(null)
  const dialogs = useVmListDialogs()
  const role = me.data?.role
  const onPhone = usePhoneView((s) => s.view != null)
  const { filter, sort, dir, supplier, pin, showCode } = prefs
  // Google 只对管理员开放。
  const kind = prefs.platform === 'gemini' && !isAdmin ? 'all' : prefs.platform
  useEffect(() => {
    document.title = '虚拟机 · vm2api'
  }, [])
  // 别的页面带着平台链过来时按它看。
  useEffect(() => {
    if (platform) patch({ platform })
  }, [platform, patch])
  // 存下的供应商可能已经不在了，留着会筛出一张空表。
  useEffect(() => {
    if (!loaded || gemini.isError) return
    if (supplier === 'all' || supplier === 'untagged') return
    const known = buildSupplierFilterOptions(slots).options.some(
      (option) => option.id === supplier
    )
    if (!known) patch({ supplier: 'all' })
  }, [loaded, gemini.isError, supplier, slots, patch])

  const canCreate =
    role === 'admin' || (role === 'user' && (me.data?.vm_create_quota || 0) > 0)
  const canBatch = canUseVmBatch(role)
  const sorted = useMemo(() => sortVms(slots, sort, dir), [slots, sort, dir])
  const scoped = useMemo(
    () =>
      readOnly
        ? sorted
        : sorted.filter((vm) => matchesSupplierFilter(vm, supplier)),
    [readOnly, sorted, supplier]
  )
  // 整体情况只跟着平台和供应商走，不随状态和搜索变；和电脑版一致。
  const fleet = useMemo(
    () => scoped.filter((vm) => matchesKind(vm, kind)),
    [scoped, kind]
  )
  const summary = useMemo(() => fleetSummary(fleet), [fleet])
  const list = useMemo(
    () => filterVms(scoped, q, filter, kind),
    [scoped, q, filter, kind]
  )
  // Google 清单独立加载，先到就先显示；和电脑版一致。
  const showGoogleFirst = kind === 'all' && list.some((vm) => vm.gemini)
  const hasList = showGoogleFirst || vmsQ.data !== undefined
  const listError = kind === 'gemini' ? null : vmsQ.error
  const rows = useMemo(
    () => groupSlots(list, pin).flatMap((group) => group.vms),
    [list, pin]
  )
  const orderedIds = useMemo(() => rows.map((vm) => vm.id), [rows])
  const slotById = useMemo(
    () => new Map(slots.map((vm) => [vm.id, vm])),
    [slots]
  )
  const batch = useVmBatch({
    enabled: canBatch,
    slotById,
    visible: list,
    orderedIds,
  })
  const { selection, clear: clearSelection } = batch
  // 换了筛选就是换了一批目标，已选要清掉，免得误伤看不见的槽位。
  const changeRange = (next: Parameters<typeof patch>[0]) => {
    // 外部链接带了平台时也要更新网址，否则刷新会用旧平台覆盖手机偏好。
    if (platform && next.platform && next.platform !== platform) {
      onPlatformChange(next.platform === 'all' ? undefined : next.platform)
    }
    patch(next)
    clearSelection()
  }
  const reset = () => {
    setQ('')
    changeRange({
      filter: MOBILE_VM_DEFAULTS.filter,
      platform: MOBILE_VM_DEFAULTS.platform,
      supplier: MOBILE_VM_DEFAULTS.supplier,
    })
  }
  const openSlot = useCallback((vm: Vm) => setOpened({ id: vm.id }), [])

  const platforms = (
    <div role='group' aria-label='平台' className='m-pfs'>
      {(['all', ...VM_PLATFORMS] as const)
        .filter((key) => key !== 'gemini' || isAdmin)
        .map((key) => {
          const count = scoped.filter((vm) => matchesKind(vm, key)).length
          return (
            <button
              key={key}
              type='button'
              aria-pressed={kind === key}
              aria-label={`${key === 'all' ? '全部' : PLATFORM_LABELS[key]}，${count} 台`}
              onClick={() => changeRange({ platform: key })}
            >
              {key === 'all' ? '全部' : <VendorIcon pool={POOLS[key]} />}
              <b>{count}</b>
            </button>
          )
        })}
    </div>
  )
  const state = (key: VmListState | 'all') => ({
    type: 'button' as const,
    'aria-pressed': filter === key,
    onClick: () => changeRange({ filter: filter === key ? 'all' : key }),
  })

  return (
    <Main fluid className='vm-ed ve-page m-page m-vms grow'>
      <h1 className='sr-only'>虚拟机</h1>
      <HeaderActions>
        {onPhone ? (
          <button
            type='button'
            className='m-act'
            aria-label='切换为电脑版'
            onClick={() => switchPhoneView('desktop')}
          >
            <Monitor aria-hidden />
            电脑版
          </button>
        ) : null}
        <button
          type='button'
          className='m-x'
          aria-label='显示和操作'
          onClick={() => setOptionsOpen(true)}
        >
          <SlidersHorizontal aria-hidden />
        </button>
      </HeaderActions>
      <QueryGate
        loading={
          kind === 'gemini'
            ? gemini.isLoading
            : vmsQ.isLoading && !showGoogleFirst
        }
        error={hasList ? null : listError}
        staleError={hasList ? listError : null}
        isPlaceholderData={showGoogleFirst && vmsQ.isLoading}
        onRetry={() => void vmsQ.refetch()}
        skeleton={<VmListSkeleton />}
      >
        <VmSummary
          vms={fleet}
          summary={summary}
          // 只读视图不看整队合计；扩展有自己的统计时也不重复。
          showLoad={!readOnly && !extensionForRole(role)?.slots?.vmSummary}
          focused={filter === 'focus'}
          onFocus={() =>
            changeRange({ filter: filter === 'focus' ? 'all' : 'focus' })
          }
        />
        <search aria-label='筛选槽位' className='m-stick'>
          <label className='m-find'>
            <Search aria-hidden />
            <input
              type='search'
              value={q}
              autoComplete='off'
              data-1p-ignore
              data-lpignore='true'
              aria-label='搜索槽位'
              placeholder={
                readOnly
                  ? '搜索编号、邮箱、名称'
                  : '搜索编号、邮箱、供应商、代理'
              }
              onChange={(e) => setQ(e.target.value)}
            />
          </label>
          {platforms}
          <div role='group' aria-label='状态' className='m-seg'>
            <button {...state('all')}>全部</button>
            {STATES.map((key) => (
              <button key={key} {...state(key)}>
                {VM_STATES[key].label}
                <small>{summary.counts[key]}</small>
              </button>
            ))}
          </div>
          {filter === 'focus' ? (
            <button
              type='button'
              className='m-chip'
              onClick={() => changeRange({ filter: 'all' })}
            >
              只看需关注
              <X aria-hidden />
              <span className='sr-only'>取消</span>
            </button>
          ) : null}
          {!readOnly && supplier !== 'all' ? (
            <button
              type='button'
              className='m-chip'
              onClick={() => changeRange({ supplier: 'all' })}
            >
              正在按供应商筛选
              <X aria-hidden />
              <span className='sr-only'>取消</span>
            </button>
          ) : null}
        </search>
        <GeminiListNotice
          kind={kind}
          isAdmin={isAdmin}
          failed={gemini.isError}
          inventory={data.geminiInventory}
          needsMaintenance={Boolean(data.geminiNeedsMaintenance)}
        />
        <SlotStage
          data={data}
          dialogs={dialogs}
          batch={batch}
          showSlotCode={showCode}
          order={orderedIds}
          opened={opened}
          onOpen={setOpened}
        >
          {list.length ? null : (
            <div className='m-empty'>
              <p>
                {slots.length ? '没有符合条件的虚拟机。' : '还没有虚拟机。'}
              </p>
              {slots.length ? (
                <Button type='button' variant='outline' onClick={reset}>
                  清除筛选条件
                </Button>
              ) : canCreate ? (
                <Button type='button' onClick={dialogs.openCreate}>
                  创建槽位
                </Button>
              ) : null}
            </div>
          )}
          <MobileVmRows
            vms={rows}
            showCode={showCode}
            openId={opened?.id ?? null}
            selection={selection}
            onOpen={openSlot}
          />
        </SlotStage>
        {selection ? (
          <div className='m-dock m-batch'>
            <VmBatchToolbar batch={batch} visible={list} role={role} />
          </div>
        ) : null}
        <VmOptions
          open={optionsOpen}
          onOpenChange={setOptionsOpen}
          prefs={prefs}
          onPrefs={(next) =>
            'supplier' in next ? changeRange(next) : patch(next)
          }
          slots={slots}
          isAfoMode={
            me.data?.backend_mode === 'afo' ||
            me.data?.afo_mode?.enabled === true
          }
          isAdmin={isAdmin}
          readOnly={readOnly}
          canCreate={canCreate}
          canBatch={canBatch}
          onCreate={() => dialogs.openCreate()}
          onBatch={() => {
            setOpened(null)
            batch.enter()
          }}
        />
      </QueryGate>
    </Main>
  )
}
