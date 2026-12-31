import { useEffect, useMemo, useState } from 'react'
import { useNavigate } from '@tanstack/react-router'
import { extensionForRole } from '@/extensions/registry'
import type { Vm } from '@/types/panel-vm'
import { ChevronRight, CircleCheck } from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { healthSummary } from '@/lib/vm-health'
import { slotCodeOf, slotListName } from '@/lib/vm-kind'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Main } from '@/components/layout/main'
import { QueryGate } from '@/components/query-gate'
import { QuotaReminder } from '@/features/keys/quota-reconciliation'
import { GeminiListNotice } from '@/features/vm/gemini-list-notice'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { useVmSlots } from '@/features/vm/use-vm-slots'
import { PlatformMark } from '@/features/vm/vm-account-identity'
import { useVmActions } from '@/features/vm/vm-actions-context'
import {
  allowedAction,
  average,
  fleetSummary,
  quotaLevel,
  slotReason,
  windowLeft,
} from '@/features/vm/vm-brief-model'
import {
  HealthPulse,
  KernelTag,
  LeftTrack,
  SlotActionButton,
  StateMark,
  type OpenSlot,
} from '@/features/vm/vm-brief-parts'
import { useVmListDialogs } from '@/features/vm/vm-list-dialogs'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  PLATFORM_LABELS,
  VM_PLATFORMS,
  type VmPlatform,
} from '@/features/vm/vm-platform'
import { POOLS } from '@/features/vm/vm-posture'
import { matchesKind } from '@/features/vm/vm-table'
import { VendorIcon } from '@/features/vm/vm-vendor-icon'
import { MOBILE_VM_DEFAULTS, useMobileVmPrefs } from './mobile-prefs'
import { SlotStage } from './slot-stage'
import { todoLists, waitingLine } from './todo-model'
import type { OpenedSlot } from './vm-sheet'

const WAITING_SHOWN = 4

function TodoRow({
  vm,
  now,
  onOpen,
}: {
  vm: Vm
  now: number
  onOpen: OpenSlot
}) {
  const actions = useVmActions()
  const perms = useVmPerms(actions.perms)
  const action = allowedAction(vm, perms, actions.readOnly === true)
  const code = slotCodeOf(vm)
  return (
    <li>
      <button
        type='button'
        className='who'
        data-vm-open={vm.id}
        onClick={() => onOpen(vm)}
      >
        <span className='l1'>
          <PlatformMark vm={vm} />
          <b className='ve-ell'>{code || slotListName(vm)}</b>
          <KernelTag vm={vm} />
        </span>
        <span className='why'>{slotReason(vm, now)}</span>
        {code ? <span className='sub ve-ell'>{slotListName(vm)}</span> : null}
      </button>
      {action.kind === 'switch' ? (
        <ChevronRight aria-hidden className='go' />
      ) : (
        <SlotActionButton vm={vm} action={action} onOpen={onOpen} />
      )}
    </li>
  )
}

function Waiting({
  vms,
  now,
  onOpen,
}: {
  vms: Vm[]
  now: number
  onOpen: OpenSlot
}) {
  const [all, setAll] = useState(false)
  if (!vms.length) return null
  return (
    <section>
      <h2>等待恢复</h2>
      <ul className='m-wait'>
        {(all ? vms : vms.slice(0, WAITING_SHOWN)).map((vm) => {
          const { why, when } = waitingLine(vm, now)
          return (
            <li key={vm.id}>
              <button
                type='button'
                data-vm-open={vm.id}
                onClick={() => onOpen(vm)}
              >
                <StateMark state='restricted' />
                <b>{slotCodeOf(vm) || slotListName(vm)}</b>
                <span className='why ve-ell'>{why}</span>
                <small>{when ?? '看详情'}</small>
              </button>
            </li>
          )
        })}
      </ul>
      {vms.length > WAITING_SHOWN ? (
        <Button
          type='button'
          variant='outline'
          aria-expanded={all}
          onClick={() => setAll(!all)}
        >
          {all ? '收起' : `看全部 ${vms.length} 台`}
        </Button>
      ) : null}
    </section>
  )
}

function PlatformQuota({
  vms,
  now,
  showGoogle,
  onPick,
}: {
  vms: Vm[]
  now: number
  showGoogle: boolean
  onPick: (platform: VmPlatform) => void
}) {
  const rows = VM_PLATFORMS.filter((key) => key !== 'gemini' || showGoogle)
    .map((key) => ({ key, items: vms.filter((vm) => matchesKind(vm, key)) }))
    .filter(({ items }) => items.length)
  if (!rows.length) return null
  return (
    <section>
      <h2>平均剩余额度</h2>
      <ul className='m-quota'>
        {rows.map(({ key, items }) => (
          <li key={key}>
            <button type='button' onClick={() => onPick(key)}>
              <VendorIcon pool={POOLS[key]} />
              <b>{PLATFORM_LABELS[key]}</b>
              <ChevronRight aria-hidden className='go' />
              <span className='m-pair'>
                {(['5h', '7d'] as const).map((window) => {
                  const left = average(
                    items.map((vm) => windowLeft(vm, window, now))
                  )
                  return (
                    <span key={window} className='m-q'>
                      <span>{window.toUpperCase()}</span>
                      {left == null ? (
                        <span>没有读数</span>
                      ) : (
                        <>
                          <LeftTrack left={left} />
                          <b data-level={quotaLevel(left)}>
                            {Math.round(left)}%
                          </b>
                        </>
                      )}
                    </span>
                  )
                })}
              </span>
            </button>
          </li>
        ))}
      </ul>
    </section>
  )
}

export function TodoPage() {
  const now = useNow()
  const navigate = useNavigate()
  const data = useVmSlots()
  const { me, vmsQ, gemini, slots, isAdmin } = data
  const [, patchPrefs] = useMobileVmPrefs()
  const dialogs = useVmListDialogs()
  const [opened, setOpened] = useState<OpenedSlot | null>(null)
  const onOpen: OpenSlot = (vm, section) => setOpened({ id: vm.id, section })
  const lists = useMemo(() => todoLists(slots), [slots])
  const summary = useMemo(() => fleetSummary(slots), [slots])
  const { todo, waiting, manual, normal } = lists
  const health = healthSummary(summary.health)
  const VmSummary = extensionForRole(me.data?.role)?.slots?.vmSummary
  useEffect(() => {
    document.title = '待办 · vm2api'
  }, [])
  return (
    <Main fluid className='vm-ed ve-page m-page m-home grow'>
      <QueryGate
        loading={vmsQ.isLoading}
        error={vmsQ.data ? null : vmsQ.error}
        staleError={vmsQ.data ? vmsQ.error : null}
        onRetry={() => void vmsQ.refetch()}
        skeleton={<VmListSkeleton />}
      >
        <header className='m-hero'>
          <h1>
            {todo.length
              ? `${todo.length} 台要你处理`
              : slots.length
                ? '没有要处理的虚拟机'
                : '还没有虚拟机'}
          </h1>
          <p>
            {[
              `${normal} 台正常`,
              `${waiting.length} 台等待恢复`,
              manual ? `${manual} 台手动停用` : null,
            ]
              .filter(Boolean)
              .join('，')}
          </p>
          {slots.length ? (
            <div aria-hidden className='ve-prop'>
              {(
                [
                  ['normal', normal],
                  ['restricted', waiting.length],
                  ['unavailable', todo.length + manual],
                ] as const
              ).map(([state, count]) =>
                count ? (
                  <i
                    key={state}
                    className={`ve-fill ${state}`}
                    style={{ flex: count }}
                  />
                ) : null
              )}
            </div>
          ) : null}
          <GeminiListNotice
            kind='all'
            isAdmin={isAdmin}
            failed={gemini.isError}
            inventory={data.geminiInventory}
            needsMaintenance={Boolean(data.geminiNeedsMaintenance)}
          />
        </header>
        {isAdmin && <QuotaReminder />}
        <SlotStage
          data={data}
          dialogs={dialogs}
          order={[...todo, ...waiting].map((vm) => vm.id)}
          opened={opened}
          onOpen={setOpened}
        >
          {todo.length ? (
            <ul className='m-todo' aria-label='要你处理'>
              {todo.map((vm) => (
                <TodoRow key={vm.id} vm={vm} now={now} onOpen={onOpen} />
              ))}
            </ul>
          ) : (
            <p className='m-calm'>
              <CircleCheck aria-hidden />
              新的授权失效或运行故障会出现在这里。
            </p>
          )}
          <Waiting vms={waiting} now={now} onOpen={onOpen} />
        </SlotStage>
        <PlatformQuota
          vms={slots}
          now={now}
          showGoogle={isAdmin}
          onPick={(platform) => {
            patchPrefs({ platform, filter: MOBILE_VM_DEFAULTS.filter })
            void navigate({ to: '/vm' })
          }}
        />
        {VmSummary ? (
          <VmSummary vms={slots} list={vmsQ.data} />
        ) : (
          <section>
            <h2>近 24 小时请求</h2>
            <p className='m-big'>
              {summary.health ? (
                <>
                  <b>{fmtNum(health.req)}</b> 次，失败 {fmtNum(health.err)}
                </>
              ) : (
                '暂无请求数据'
              )}
            </p>
            <HealthPulse raw={summary.health} height={72} />
            <div className='ve-axis'>
              <span>24 小时前</span>
              <span>12 小时前</span>
              <span>现在</span>
            </div>
            <p className='m-line'>
              <span>今日费用（北京时间）</span>
              <b>{summary.cost == null ? '—' : fmtUsd(summary.cost, 2)}</b>
            </p>
          </section>
        )}
      </QueryGate>
    </Main>
  )
}
