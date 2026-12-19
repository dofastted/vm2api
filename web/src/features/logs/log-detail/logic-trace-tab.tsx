import { useState } from 'react'
import type { ProviderChainItem, UsageLogRow } from '@/types/panel-usage-logs'
import {
  AlertCircle,
  Check,
  CheckCircle,
  ChevronDown,
  Clock,
  Copy,
  GitBranch,
  Link2,
  RefreshCw,
  Server,
  Wrench,
  XCircle,
} from 'lucide-react'
import { toast } from 'sonner'
import { formatDuration } from '@/lib/usage-format'
import { Badge } from '@/components/ui/badge'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import {
  chainTimings,
  chainItemName,
  chainItemStatus,
  isCommittedFailure,
  isStickySelectionReason,
  isSuccessStatus,
  selectionReasonLabel,
  terminalStateLabel,
  type ChainItemStatus,
} from '../log-display'
import { StepCard, type StepStatus } from './step-card'

const STATUS_TO_STEP: Record<ChainItemStatus, StepStatus> = {
  success: 'success',
  failure: 'failure',
  pending: 'pending',
}

function Field({ label, value }: { label: string; value: string | null }) {
  if (value == null || value === '') return null
  return (
    <div className='flex gap-2'>
      <span className='shrink-0 text-muted-foreground'>{label}:</span>
      <span className='min-w-0 font-mono break-all'>{value}</span>
    </div>
  )
}

function formatErrorDetails(
  details: ProviderChainItem['errorDetails']
): string | null {
  if (!details) return null
  const entries = Object.entries(details)
  if (!entries.length) return null
  return entries
    .map(
      ([key, value]) =>
        `${key}=${typeof value === 'object' && value !== null ? JSON.stringify(value) : String(value)}`
    )
    .join(' ')
}

function AttemptDetails({ item }: { item: ProviderChainItem }) {
  const timings = chainTimings([item])
  const detailsText = formatErrorDetails(item.errorDetails)
  const slotCode = chainItemName(item)
  const accountLabel = item.vmEmail || item.providerName || null
  const rawIds = [
    item.vmId && item.vmId !== slotCode ? `槽位 ID: ${item.vmId}` : null,
    item.accountId && item.accountId !== accountLabel
      ? `账号 ID: ${item.accountId}`
      : null,
  ].filter((x): x is string => Boolean(x))
  return (
    <div className='space-y-2 text-xs'>
      <Field label='槽位' value={slotCode} />
      <Field label='账号' value={accountLabel} />
      <Field label='模型' value={item.model} />
      <Field
        label='选择方式'
        value={selectionReasonLabel(item.selectionReason)}
      />
      <Field
        label='上游状态'
        value={item.upstreamStatus != null ? String(item.upstreamStatus) : null}
      />
      <Field label='终态' value={terminalStateLabel(item.terminalState)} />
      <Field label='错误域' value={item.errorScope} />
      <Field label='错误码' value={item.errorCode ?? null} />
      <Field label='上游错误类型' value={item.upstreamType ?? null} />
      <Field label='错误详情' value={detailsText} />
      <Field label='动作' value={item.action} />
      <Field
        label='已提交下游'
        value={item.downstreamCommitted ? '是' : '否'}
      />
      <Field label='Hop Request ID' value={item.hopRequestId ?? null} />
      <Field label='Provider Run ID' value={item.providerRunId ?? null} />
      <Field label='Provider Turn ID' value={item.providerTurnId ?? null} />
      <Field
        label='Provider Attempt ID'
        value={
          item.providerAttemptId != null ? String(item.providerAttemptId) : null
        }
      />
      <Field
        label='Provider Request ID'
        value={item.providerRequestId ?? null}
      />
      <Field
        label='调度总耗时'
        value={timings.waitMs != null ? formatDuration(timings.waitMs) : null}
      />
      <Field
        label='调度与容量等待'
        value={
          timings.schedulingMs != null
            ? formatDuration(timings.schedulingMs)
            : null
        }
      />
      <Field
        label='排队等待'
        value={
          item.queueWaitMs != null ? formatDuration(item.queueWaitMs) : null
        }
      />
      <Field
        label='首 Token'
        value={item.ttftMs != null ? formatDuration(item.ttftMs) : null}
      />
      <Field
        label='耗时'
        value={item.latencyMs != null ? formatDuration(item.latencyMs) : null}
      />
      <Field label='开始' value={item.startedAt} />
      <Field label='结束' value={item.completedAt} />
      {rawIds.length > 0 ? (
        <details className='pt-1 text-[11px] text-muted-foreground'>
          <summary className='cursor-pointer hover:text-foreground'>
            原始内部 ID
          </summary>
          <div className='mt-1 space-y-0.5 font-mono break-all'>
            {rawIds.map((line) => (
              <div key={line}>{line}</div>
            ))}
          </div>
        </details>
      ) : null}
    </div>
  )
}

function attemptTitle(item: ProviderChainItem, index: number): string {
  const code = chainItemName(item)
  if (index > 0) return `重试 #${item.attemptNumber} · ${code}`
  return `尝试: ${code}`
}

function attemptSubtitle(item: ProviderChainItem): string | null {
  const parts = [
    item.upstreamStatus != null ? `HTTP ${item.upstreamStatus}` : null,
    terminalStateLabel(item.terminalState),
    selectionReasonLabel(item.selectionReason),
  ].filter(Boolean)
  return parts.length ? parts.join(' · ') : null
}

function attemptIcon(item: ProviderChainItem, index: number) {
  if (index === 0 && isStickySelectionReason(item.selectionReason)) return Link2
  if (index > 0) return RefreshCw
  const status = chainItemStatus(item)
  if (status === 'success') return CheckCircle
  if (status === 'failure') return XCircle
  return Server
}

/** 纯文本技术时间线，供复制排障。 */
function formatTimeline(row: UsageLogRow): string {
  const base = Date.parse(row.providerChain[0]?.startedAt ?? '')
  return row.providerChain
    .map((item) => {
      const offset = Number.isFinite(base)
        ? `+${Math.max(0, Date.parse(item.startedAt ?? '') - base) || 0}ms`
        : ''
      const parts = [
        `#${item.attemptNumber}`,
        offset,
        chainItemName(item),
        item.providerName ? `(${item.providerName})` : '',
        item.selectionReason ? `reason=${item.selectionReason}` : '',
        item.upstreamStatus != null ? `status=${item.upstreamStatus}` : '',
        item.terminalState ? `state=${item.terminalState}` : '',
        item.errorScope ? `scope=${item.errorScope}` : '',
        item.errorCode ? `code=${item.errorCode}` : '',
        item.upstreamType ? `upstream_type=${item.upstreamType}` : '',
        formatErrorDetails(item.errorDetails) ?? '',
        item.action ? `action=${item.action}` : '',
        item.hopRequestId ? `hop=${item.hopRequestId}` : '',
        item.providerRunId ? `run=${item.providerRunId}` : '',
        item.providerTurnId ? `turn=${item.providerTurnId}` : '',
        item.providerAttemptId != null
          ? `attempt=${item.providerAttemptId}`
          : '',
        item.providerRequestId ? `provider_req=${item.providerRequestId}` : '',
        item.waitMs != null ? `wait=${item.waitMs}ms` : '',
        item.ttftMs != null ? `ttft=${item.ttftMs}ms` : '',
        item.latencyMs != null ? `latency=${item.latencyMs}ms` : '',
        item.downstreamCommitted ? 'committed' : '',
      ]
      return parts.filter(Boolean).join(' ')
    })
    .join('\n')
}

function TechnicalTimeline({ row }: { row: UsageLogRow }) {
  const [copied, setCopied] = useState(false)
  const timeline = formatTimeline(row)

  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(timeline)
      setCopied(true)
      setTimeout(() => setCopied(false), 2000)
    } catch {
      toast.error('复制失败，请检查剪贴板权限')
    }
  }

  return (
    <div className='mt-6 space-y-2 border-t pt-6'>
      <Collapsible defaultOpen>
        <CollapsibleTrigger className='group flex w-full cursor-pointer items-center gap-2 text-sm font-semibold hover:text-primary'>
          <Clock className='h-4 w-4 text-slate-600 dark:text-slate-400' />
          <span>技术时间线</span>
          <ChevronDown className='ml-auto h-3.5 w-3.5 text-muted-foreground transition-transform duration-200 group-data-[state=open]:rotate-180' />
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className='group relative mt-2 max-h-[400px] overflow-x-hidden overflow-y-auto rounded-lg border bg-muted/50 p-4'>
            <button
              type='button'
              title='复制时间线'
              aria-label={copied ? '已复制时间线' : '复制时间线'}
              className={`absolute top-2 right-2 inline-flex size-7 cursor-pointer items-center justify-center rounded-md border bg-background/90 transition-opacity group-focus-within:opacity-100 hover:bg-muted focus-visible:opacity-100 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:opacity-100 pointer-coarse:after:absolute pointer-coarse:after:-inset-2 [@media(hover:none)]:opacity-100 ${copied ? 'opacity-100' : 'opacity-0 group-hover:opacity-100'}`}
              onClick={() => void handleCopy()}
            >
              {copied ? (
                <Check
                  className='h-3.5 w-3.5 text-emerald-600'
                  aria-hidden='true'
                />
              ) : (
                <Copy className='h-3.5 w-3.5' aria-hidden='true' />
              )}
            </button>
            <pre className='pr-10 font-mono text-xs leading-relaxed break-words whitespace-pre-wrap'>
              {timeline}
            </pre>
          </div>
          {row.durationMs != null ? (
            <div className='mt-1 text-right text-xs text-muted-foreground'>
              总耗时: {row.durationMs}ms
            </div>
          ) : null}
        </CollapsibleContent>
      </Collapsible>
    </div>
  )
}

function ToolContinuationsSection({ row }: { row: UsageLogRow }) {
  const list = row.toolContinuations ?? []
  if (!list.length) return null
  const totalDurationMs = list.reduce(
    (sum, item) =>
      sum +
      (item.durationMs != null && item.durationMs > 0 ? item.durationMs : 0),
    0
  )
  return (
    <div
      className='space-y-3 rounded-lg border border-cyan-200/80 bg-cyan-50/40 p-4 dark:border-cyan-900/60 dark:bg-cyan-950/15'
      data-slot='tool-continuations-section'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <h4 className='flex items-center gap-2 text-sm font-semibold'>
          <Wrench className='h-4 w-4 text-cyan-700 dark:text-cyan-400' />
          <span>已合并工具续接</span>
          <Badge
            variant='outline'
            className='border-cyan-300 bg-cyan-50 px-1.5 py-0 text-[10px] text-cyan-800 dark:border-cyan-800 dark:bg-cyan-950/40 dark:text-cyan-300'
          >
            ×{list.length}
          </Badge>
        </h4>
        {totalDurationMs > 0 ? (
          <span className='font-mono text-xs text-muted-foreground'>
            累计续接耗时 {formatDuration(totalDurationMs)}
          </span>
        ) : null}
      </div>
      <p className='text-xs text-muted-foreground'>
        同一模型响应派发的零 Token
        工具调用已自动归并到本次会话请求中，避免列表产生 0 Token 噪点。
      </p>
      <div className='space-y-2'>
        {list.map((item, idx) => (
          <div
            key={`${item.requestId ?? idx}-${idx}`}
            className='flex flex-wrap items-center justify-between gap-2 rounded-md border bg-background/80 px-3 py-2 text-xs'
          >
            <div className='flex min-w-0 flex-wrap items-center gap-1.5'>
              <span className='font-mono text-muted-foreground'>
                #{idx + 1}
              </span>
              {item.tools.length > 0 ? (
                item.tools.map((name, tIdx) => (
                  <Badge
                    key={`${name}-${tIdx}`}
                    variant='secondary'
                    className='font-mono text-[11px]'
                  >
                    {name}
                  </Badge>
                ))
              ) : (
                <Badge variant='secondary' className='font-mono text-[11px]'>
                  tool_use
                </Badge>
              )}
              {item.requestId ? (
                <span className='truncate font-mono text-[11px] text-muted-foreground'>
                  {item.requestId}
                </span>
              ) : null}
            </div>
            <div className='flex shrink-0 items-center gap-2 font-mono text-[11px] text-muted-foreground'>
              {item.durationMs != null ? (
                <span>{formatDuration(item.durationMs)}</span>
              ) : null}
              {item.ts ? <span>{item.ts}</span> : null}
            </div>
          </div>
        ))}
      </div>
    </div>
  )
}

/** 「决策链」：每次上游尝试一张 StepCard（hub LogicTraceTab 的串行分支）。 */
export function LogicTraceTab({
  row,
  initialExpandedIndex,
}: {
  row: UsageLogRow
  initialExpandedIndex?: number
}) {
  const chain = row.providerChain
  const base = Date.parse(chain[0]?.startedAt ?? '')
  const sticky = isStickySelectionReason(chain[0]?.selectionReason)
  const vmCount = new Set(chain.map((item) => item.vmId).filter(Boolean)).size

  return (
    <div className='space-y-6'>
      {row.blockedBy ? (
        <div className='rounded-lg border border-orange-200 bg-orange-50 p-4 dark:border-orange-800 dark:bg-orange-950/20'>
          <div className='mb-2 flex items-center gap-2'>
            <AlertCircle className='h-4 w-4 text-orange-600' />
            <span className='text-sm font-medium'>拦截信息</span>
            <Badge
              variant='outline'
              className='border-orange-600 text-orange-600'
            >
              {row.blockedBy}
            </Badge>
          </div>
          {row.blockedReason ? (
            <pre className='rounded bg-orange-100 p-2 text-xs break-words whitespace-pre-wrap dark:bg-orange-900/50'>
              {row.blockedReason}
            </pre>
          ) : null}
        </div>
      ) : null}
      {chain.length ? (
        <>
          <div className='flex items-center justify-between'>
            <h4 className='flex items-center gap-2 text-sm font-semibold'>
              {sticky ? (
                <Link2 className='h-4 w-4 text-violet-600' />
              ) : (
                <GitBranch className='h-4 w-4 text-blue-600' />
              )}
              决策链
            </h4>
            <div className='flex items-center gap-1'>
              {sticky ? (
                <Badge
                  variant='outline'
                  className='bg-violet-50 text-[10px] text-violet-700 dark:bg-violet-950/30 dark:text-violet-300'
                >
                  粘性会话
                </Badge>
              ) : null}
              <Badge variant='outline' className='text-[10px]'>
                {vmCount} 台虚拟机
              </Badge>
            </div>
          </div>
          <div className='space-y-0'>
            {chain.map((item, index) => {
              const started = Date.parse(item.startedAt ?? '')
              return (
                <StepCard
                  key={`${item.attemptNumber}-${index}`}
                  step={index + 1}
                  icon={attemptIcon(item, index)}
                  title={attemptTitle(item, index)}
                  subtitle={attemptSubtitle(item)}
                  status={STATUS_TO_STEP[chainItemStatus(item)]}
                  offsetMs={
                    Number.isFinite(base) && Number.isFinite(started)
                      ? started - base
                      : null
                  }
                  defaultExpanded={initialExpandedIndex === index}
                  isLast={index === chain.length - 1}
                  details={<AttemptDetails item={item} />}
                />
              )
            })}
          </div>
          {row.errorMessage &&
          (!isSuccessStatus(row.statusCode) ||
            isCommittedFailure(row.statusCode, row.finalState)) ? (
            <div className='space-y-1'>
              <div className='flex items-center gap-2 text-xs font-medium'>
                <AlertCircle className='h-4 w-4 text-rose-600' />
                错误
              </div>
              <pre className='rounded bg-rose-50 p-2.5 text-xs leading-relaxed break-words whitespace-pre-wrap dark:bg-rose-950/20'>
                {row.errorMessage}
              </pre>
            </div>
          ) : null}
          <ToolContinuationsSection row={row} />
          <TechnicalTimeline row={row} />
        </>
      ) : (row.toolContinuations?.length ?? 0) > 0 ? (
        <ToolContinuationsSection row={row} />
      ) : row.blockedBy ? null : (
        <div className='py-8 text-center text-muted-foreground'>
          <GitBranch className='mx-auto mb-2 h-8 w-8 opacity-50' />
          暂无决策数据
        </div>
      )}
    </div>
  )
}
