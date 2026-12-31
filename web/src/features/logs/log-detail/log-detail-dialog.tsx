import { useEffect, useRef, useState } from 'react'
import * as DialogPrimitive from '@radix-ui/react-dialog'
import { useQuery } from '@tanstack/react-query'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { FileCode2, FileText, Gauge, GitBranch, XIcon } from 'lucide-react'
import { isCodexVm } from '@/lib/vm-kind'
import {
  Dialog,
  DialogDescription,
  DialogHeader,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
} from '@/components/ui/dialog'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { meQueryOptions } from '@/features/auth/queries'
import { vmQueryOptions } from '@/features/vm/queries'
import { StatusBadge, TooltipButton } from '../log-cells'
import {
  isInFlightLog,
  logRowKey,
  resolveLiveMeta,
  statusTooltip,
} from '../log-display'
import type { DetailTab } from '../virtualized-logs-table'
import { hasCodexDegradation, type CodexSignalSnapshot } from './codex-signal'
import { pickConnectedFocusTarget } from './focus-restore'
import { LogicTraceTab } from './logic-trace-tab'
import { PerformanceTab } from './performance-tab'
import { RawDataTab } from './raw-data-tab'
import { SummaryTab } from './summary-tab'

export type DetailState = {
  row: UsageLogRow
  tab?: DetailTab
  chainIndex?: number
  scrollToRedirect?: boolean
  restoreFocusOnClose?: boolean
  returnFocusEl?: HTMLElement | null
  secondaryReturnFocusEl?: HTMLElement | null
  fallbackFocusEl?: HTMLElement | null
}

const TAB_TRIGGER =
  'flex items-center gap-1.5 px-2 py-1.5 text-xs data-[state=active]:bg-background sm:text-sm'
const TAB_ICON = 'h-3.5 w-3.5 shrink-0 sm:h-4 sm:w-4'

/**
 * 降智指纹日志：打开详情时读该槽位当前的降智信号计数。非 Codex 槽位、读不到
 * 计数或读取失败时返回 null（卡片不显示这一行）。
 */
function useCodexSignal(
  row: UsageLogRow | undefined
): CodexSignalSnapshot | null {
  const vmId =
    row && hasCodexDegradation(row) && row.vmId ? String(row.vmId) : ''
  const q = useQuery({ ...vmQueryOptions(vmId), enabled: Boolean(vmId) })
  const vm = q.data?.vm
  const deg = vm?.openai_degradation
  if (!vmId || !vm || !isCodexVm(vm) || !deg) return null
  if (typeof deg.consecutive_degraded !== 'number' || !deg.degraded_threshold) {
    return null
  }
  return {
    vmId,
    count: deg.consecutive_degraded,
    threshold: deg.degraded_threshold,
    restricted: deg.restricted === true,
  }
}

/** 请求详情弹窗：概览 / 决策链 / 性能 / 原始数据（debug 请求体与响应体）。 */
export function LogDetailDialog({
  state,
  onClose,
}: {
  state: DetailState | null
  onClose: () => void
}) {
  const [tab, setTab] = useState<DetailTab>('summary')
  const wasOpenRef = useRef(false)
  const closeFocusPlanRef = useRef<{
    restore: boolean
    returnFocusEl: HTMLElement | null
    secondaryReturnFocusEl: HTMLElement | null
    fallbackFocusEl: HTMLElement | null
  }>({
    restore: true,
    returnFocusEl: null,
    secondaryReturnFocusEl: null,
    fallbackFocusEl: null,
  })
  if (state) {
    const activeFallback =
      !wasOpenRef.current &&
      typeof document !== 'undefined' &&
      document.activeElement &&
      typeof (document.activeElement as HTMLElement).focus === 'function'
        ? (document.activeElement as HTMLElement)
        : closeFocusPlanRef.current.returnFocusEl
    closeFocusPlanRef.current = {
      restore: state.restoreFocusOnClose ?? true,
      returnFocusEl:
        state.returnFocusEl !== undefined
          ? state.returnFocusEl
          : activeFallback,
      secondaryReturnFocusEl: state.secondaryReturnFocusEl ?? null,
      fallbackFocusEl: state.fallbackFocusEl ?? null,
    }
    wasOpenRef.current = true
  } else {
    wasOpenRef.current = false
  }
  useEffect(() => {
    if (!state) return
    setTab(state.scrollToRedirect ? 'summary' : (state.tab ?? 'summary'))
  }, [state])
  const me = useQuery(meQueryOptions())
  const row = state?.row
  const inFlight = row ? isInFlightLog(row) : false
  const live = row && inFlight ? resolveLiveMeta(row) : null
  const codexSignal = useCodexSignal(row)

  return (
    <Dialog open={!!state} onOpenChange={(open) => !open && onClose()}>
      {/* z-[90]: must sit above the fullscreen log view (z-[70]/z-[80]). */}
      <DialogPortal>
        <DialogOverlay className='z-[90]' />
        <DialogPrimitive.Content
          onCloseAutoFocus={(event) => {
            event.preventDefault()
            const plan = closeFocusPlanRef.current
            if (!plan.restore) return
            const target = pickConnectedFocusTarget([
              plan.returnFocusEl,
              plan.secondaryReturnFocusEl,
              plan.fallbackFocusEl,
            ])
            target?.focus({ preventScroll: true })
          }}
          className='fixed top-1/2 left-1/2 z-[90] flex max-h-[92dvh] w-[calc(100vw-1rem)] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-lg border bg-background pb-safe shadow-lg duration-200 data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=closed]:zoom-out-95 data-[state=open]:animate-in data-[state=open]:fade-in-0 data-[state=open]:zoom-in-95 sm:max-h-[90dvh] sm:w-[min(96vw,1100px)]'
        >
          <DialogPrimitive.Close className='absolute top-3 right-3 rounded-xs opacity-70 transition-opacity hover:opacity-100 focus:ring-2 focus:ring-ring focus:outline-hidden max-md:top-3.5 max-md:right-3.5 sm:top-4 sm:right-4 pointer-coarse:after:absolute pointer-coarse:after:-inset-2'>
            <XIcon className='size-4' />
            <span className='sr-only'>关闭</span>
          </DialogPrimitive.Close>
          <DialogHeader className='border-b px-3 pt-4 pr-10 pb-3 sm:px-6 sm:pt-5 sm:pr-12'>
            <DialogTitle className='flex items-center gap-2'>
              请求详情
              {row
                ? (() => {
                    const tip = statusTooltip(row, inFlight, live)
                    const badge = (
                      <StatusBadge
                        statusCode={row.statusCode}
                        finalState={row.finalState}
                        inFlight={inFlight}
                        livePhase={live?.phase}
                      />
                    )
                    return tip ? (
                      <TooltipButton content={tip}>{badge}</TooltipButton>
                    ) : (
                      badge
                    )
                  })()
                : null}
            </DialogTitle>
            <DialogDescription className='font-mono text-xs break-all'>
              {row?.requestId || row?.id || '—'}
            </DialogDescription>
          </DialogHeader>
          {row ? (
            <Tabs
              key={logRowKey(row) || row.id}
              value={tab}
              onValueChange={(value) => setTab(value as DetailTab)}
              className='flex min-h-0 flex-1 flex-col'
            >
              <div className='px-3 pt-2.5 sm:px-6 sm:pt-3'>
                <TabsList className='grid h-auto w-full grid-cols-2 gap-1 p-1 sm:grid-cols-4 sm:gap-0'>
                  <TabsTrigger value='summary' className={TAB_TRIGGER}>
                    <FileText className={TAB_ICON} />
                    <span>概览</span>
                  </TabsTrigger>
                  <TabsTrigger value='logic-trace' className={TAB_TRIGGER}>
                    <GitBranch className={TAB_ICON} />
                    <span>决策链</span>
                  </TabsTrigger>
                  <TabsTrigger value='performance' className={TAB_TRIGGER}>
                    <Gauge className={TAB_ICON} />
                    <span>性能</span>
                  </TabsTrigger>
                  <TabsTrigger value='raw' className={TAB_TRIGGER}>
                    <FileCode2 className={TAB_ICON} />
                    <span>原始数据</span>
                  </TabsTrigger>
                </TabsList>
              </div>
              <div className='min-h-0 flex-1 overflow-y-auto overscroll-contain px-3 pt-3 pb-4 sm:px-6 sm:pt-4 sm:pb-6'>
                <TabsContent value='summary' className='mt-0'>
                  <SummaryTab
                    row={row}
                    scrollToRedirect={!!state?.scrollToRedirect}
                    codexSignal={codexSignal}
                    viewer={me.data ?? null}
                  />
                </TabsContent>
                <TabsContent value='logic-trace' className='mt-0'>
                  <LogicTraceTab
                    row={row}
                    initialExpandedIndex={state?.chainIndex}
                  />
                </TabsContent>
                <TabsContent value='performance' className='mt-0'>
                  <PerformanceTab row={row} />
                </TabsContent>
                <TabsContent value='raw' className='mt-0'>
                  <RawDataTab requestId={row.requestId} logMode={row.logMode} />
                </TabsContent>
              </div>
            </Tabs>
          ) : null}
        </DialogPrimitive.Content>
      </DialogPortal>
    </Dialog>
  )
}
