import type { UsageLogRow } from '@/types/panel-usage-logs'
import { ArrowRight, Loader2 } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import {
  copyText,
  livePhaseBadgeClass,
  livePhaseLabel,
  resolveModelAuditDisplay,
  resolveThinkingEffortDisplay,
  statusBadgeClass,
  thinkingEffortBadgeClass,
} from './log-display'

export const LOG_FOCUS_RING =
  'focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'

export function TooltipButton({
  delayDuration,
  side,
  align,
  content,
  contentClassName,
  buttonClassName,
  dataSlot,
  onClick,
  children,
}: {
  delayDuration?: number
  side?: 'top' | 'right' | 'bottom' | 'left'
  align?: 'start' | 'center' | 'end'
  content: React.ReactNode
  contentClassName?: string
  buttonClassName?: string
  dataSlot?: string
  onClick?: (event: React.MouseEvent<HTMLButtonElement>) => void
  children: React.ReactNode
}) {
  const btn = (
    <button
      type='button'
      data-slot={dataSlot}
      onClick={onClick}
      className={
        buttonClassName ??
        `inline-flex cursor-help rounded-xs ${LOG_FOCUS_RING}`
      }
    >
      {children}
    </button>
  )
  if (!content) return btn
  return (
    <Tooltip delayDuration={delayDuration ?? 250}>
      <TooltipTrigger asChild>{btn}</TooltipTrigger>
      <TooltipContent
        side={side}
        align={align}
        className={contentClassName ?? 'max-w-xs text-xs'}
      >
        {content}
      </TooltipContent>
    </Tooltip>
  )
}

export function StatusBadge({
  statusCode,
  finalState = null,
  inFlight = false,
  livePhase = null,
  className,
}: {
  statusCode: number | null
  finalState?: string | null
  inFlight?: boolean
  livePhase?: string | null
  className?: string
}) {
  if (inFlight) {
    return (
      <Badge
        variant='outline'
        data-in-flight='true'
        data-live-phase={livePhase ?? undefined}
        className={cn(
          'inline-flex items-center gap-1 whitespace-nowrap',
          livePhaseBadgeClass(livePhase),
          className
        )}
      >
        <Loader2
          className='h-3 w-3 shrink-0 animate-spin motion-reduce:animate-none'
          aria-hidden='true'
        />
        <span>{livePhaseLabel(livePhase)}</span>
      </Badge>
    )
  }
  return (
    <Badge
      variant='outline'
      className={cn(statusBadgeClass(statusCode, finalState), className)}
    >
      {statusCode ?? '未知'}
    </Badge>
  )
}

export function ThinkingEffortBadge({
  effort,
  actualEffort = null,
  actualResponseModel = null,
}: {
  effort: string | null
  actualEffort?: string | null
  actualResponseModel?: string | null
}) {
  const info = resolveThinkingEffortDisplay({
    reasoningEffort: effort,
    actualReasoningEffort: actualEffort,
    actualResponseModel,
  })
  if (!info) return null
  return (
    <Badge
      variant='outline'
      className={cn(
        'w-fit px-1 text-[10px] leading-tight whitespace-nowrap',
        thinkingEffortBadgeClass(info.badgeEffort)
      )}
    >
      {info.isMapped ? (
        <>
          <span className='opacity-70'>{info.requested}</span>
          <span className='px-[1px] opacity-45'>/</span>
          <span>{info.actual}</span>
        </>
      ) : (
        info.label
      )}
    </Badge>
  )
}

/**
 * 思考强度。调用方传入与实际发往槽位的强度一致时展示单值（含模型缺省）；
 * 发生映射或夹紧时展示「传入/实际」（如 ultra/xhigh、ultra/high）。off 不显示。
 */
export function ThinkingEffortDisplay({
  effort,
  actualEffort = null,
  actualResponseModel = null,
}: {
  effort: string | null
  actualEffort?: string | null
  actualResponseModel?: string | null
}) {
  const info = resolveThinkingEffortDisplay({
    reasoningEffort: effort,
    actualReasoningEffort: actualEffort,
    actualResponseModel,
  })
  if (!info) return <span className='text-muted-foreground'>-</span>
  return (
    <TooltipButton
      dataSlot='thinking-effort'
      contentClassName='max-w-xs space-y-1'
      buttonClassName={`relative z-20 inline-flex min-h-6 cursor-help items-center gap-1 rounded-xs whitespace-nowrap ${LOG_FOCUS_RING}`}
      content={
        info.isMapped ? (
          <>
            <p className='text-xs font-medium'>
              传入 {info.requested} → 实际 {info.actual}
            </p>
            <p className='text-xs text-muted-foreground'>
              格式为「传入强度/实际强度」。请求传入的思考强度经模型档位映射或夹紧后，实际按{' '}
              {info.actual} 发往槽位。
            </p>
          </>
        ) : (
          <p className='text-xs'>
            实际发往槽位的思考强度。调用方带了 effort
            用调用方的；没带则显示模型缺省。不补（off）为空。
          </p>
        )
      }
    >
      <ThinkingEffortBadge
        effort={effort}
        actualEffort={actualEffort}
        actualResponseModel={actualResponseModel}
      />
    </TooltipButton>
  )
}

export function ModelDisplayWithRedirect({
  row,
  onRedirectClick,
}: {
  row: UsageLogRow
  onRedirectClick: (event: React.MouseEvent<HTMLButtonElement>) => void
}) {
  const audit = resolveModelAuditDisplay(row)
  const model = audit.primaryBillingModel
  const fullModel = row.originalModel || row.model || '-'
  const codexDeg =
    row.codexDegradation?.degraded === true ||
    row.errorDetails?.codex_degraded === true
  const codexDegDetail =
    row.codexDegradation?.detail ||
    (typeof row.errorDetails?.codex_degraded_detail === 'string'
      ? row.errorDetails.codex_degraded_detail
      : '上游响应命中模型降级指纹')
  return (
    <div className='flex min-w-0 flex-col'>
      <div className='flex min-w-0 items-center gap-1.5'>
        {model ? <ModelVendorIcon modelId={model} /> : null}
        {model ? (
          <TooltipButton
            onClick={() => void copyText(model)}
            contentClassName='text-xs'
            content={fullModel}
            buttonClassName={`relative z-10 min-h-6 min-w-0 cursor-pointer truncate rounded-xs text-left hover:underline ${LOG_FOCUS_RING}`}
          >
            {model}
          </TooltipButton>
        ) : (
          <span className='truncate'>-</span>
        )}
        {codexDeg ? (
          <TooltipButton
            dataSlot='codex-degraded-badge'
            contentClassName='max-w-xs text-xs'
            content={codexDegDetail}
            buttonClassName={`relative z-10 inline-flex shrink-0 cursor-help rounded-xs ${LOG_FOCUS_RING}`}
          >
            <Badge
              variant='outline'
              data-codex-degraded='true'
              className='h-4 border-amber-500/40 bg-amber-500/15 px-1 text-[10px] font-medium whitespace-nowrap text-amber-800 dark:text-amber-300'
            >
              降级信号
            </Badge>
          </TooltipButton>
        ) : null}
        {audit.hasRedirect ? (
          <button
            type='button'
            aria-label='查看模型重定向详情'
            className={`relative z-10 inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-md border border-blue-300 text-xs text-blue-700 hover:bg-blue-50 dark:border-blue-700 dark:text-blue-300 dark:hover:bg-blue-950/40 pointer-coarse:after:absolute pointer-coarse:after:-inset-2 ${LOG_FOCUS_RING}`}
            onClick={onRedirectClick}
          >
            <ArrowRight className='h-3 w-3' aria-hidden='true' />
          </button>
        ) : null}
      </div>
      {audit.secondaryActualModel ? (
        <TooltipButton
          buttonClassName={`logs-text-meta relative z-10 flex max-w-full cursor-help items-center gap-1 truncate rounded-xs text-left text-muted-foreground ${LOG_FOCUS_RING}`}
          content='上游实际返回的模型与请求的模型不一致。计费仍然基于请求模型。'
        >
          ↳ {audit.secondaryActualModel}
        </TooltipButton>
      ) : null}
    </div>
  )
}

/** 「端点」表头 title。 */
export const ENDPOINT_COLUMN_HINT =
  '端点就是这条请求发到号池的地址（请求方式 + 路径）。' +
  '内部通道是号池内部转发这条请求用的线路。'

/** 「端点」表头：文字 + 圆形问号提示。 */
export function EndpointHeadLabel() {
  return (
    <span className='inline-flex cursor-help items-center gap-1'>
      端点
      <span className='inline-flex h-3.5 w-3.5 items-center justify-center rounded-full border border-current text-[9px] leading-none text-muted-foreground'>
        ?
      </span>
    </span>
  )
}

/** 「端点」单元格：请求方式 + 路径（最多两行），有内部通道时另起一行；没有端点显示 `-`。 */
export function HrEndpointCell({
  row,
  style,
}: {
  row: Pick<UsageLogRow, 'endpoint' | 'method' | 'via'>
  style?: React.CSSProperties
}) {
  const endpoint = row.endpoint
  const method = row.method ? String(row.method).toUpperCase() : ''
  const via = row.via
  return (
    <div
      data-col='endpoint'
      style={style}
      role='cell'
      className='min-w-0 overflow-hidden px-1.5'
    >
      {endpoint ? (
        <div
          className='flex min-w-0 flex-col leading-tight'
          title={
            (method ? `${method} ` : '') +
            endpoint +
            (via ? `\n内部通道 ${via}` : '')
          }
        >
          <span className='flex min-w-0 items-start gap-1'>
            {method ? (
              <span className='logs-text-meta shrink-0 rounded bg-muted px-1 font-mono font-semibold text-foreground/80'>
                {method}
              </span>
            ) : null}
            <span
              className='logs-text-mono min-w-0 font-mono text-orange-700 dark:text-orange-300'
              style={{
                display: '-webkit-box',
                WebkitLineClamp: 2,
                WebkitBoxOrient: 'vertical',
                overflow: 'hidden',
                wordBreak: 'break-all',
              }}
            >
              {endpoint}
            </span>
          </span>
          {via ? (
            <span className='logs-text-meta truncate text-muted-foreground'>
              内部通道 <span className='font-mono'>{via}</span>
            </span>
          ) : null}
        </div>
      ) : (
        <span className='logs-text-mono font-mono text-muted-foreground'>
          -
        </span>
      )}
    </div>
  )
}
