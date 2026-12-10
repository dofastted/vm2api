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
  statusBadgeTooltip,
  thinkingEffortBadgeClass,
} from './log-display'

export function StatusBadge({
  statusCode,
  finalState = null,
  errorCode = null,
  errorLabel = null,
  inFlight = false,
  livePhase = null,
  attemptCount = null,
  className,
}: {
  statusCode: number | null
  finalState?: string | null
  errorCode?: string | null
  errorLabel?: string | null
  inFlight?: boolean
  livePhase?: string | null
  attemptCount?: number | null
  className?: string
}) {
  if (inFlight) {
    const phaseText = livePhaseLabel(livePhase)
    const liveBadge = (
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
        <Loader2 className='h-3 w-3 shrink-0 animate-spin' />
        <span>{phaseText}</span>
      </Badge>
    )
    const liveTip =
      attemptCount != null && attemptCount > 1
        ? `请求进行中 · ${phaseText}（第 ${attemptCount} 次尝试）`
        : `请求进行中 · ${phaseText}`
    return (
      <Tooltip delayDuration={250}>
        <TooltipTrigger asChild>
          <span className='inline-flex'>{liveBadge}</span>
        </TooltipTrigger>
        <TooltipContent className='max-w-xs text-xs'>{liveTip}</TooltipContent>
      </Tooltip>
    )
  }
  const badge = (
    <Badge
      variant='outline'
      className={cn(statusBadgeClass(statusCode, finalState), className)}
    >
      {statusCode ?? '未知'}
    </Badge>
  )
  const title = statusBadgeTooltip(
    statusCode,
    finalState,
    errorCode,
    errorLabel
  )
  if (!title) return badge
  return (
    <Tooltip delayDuration={250}>
      <TooltipTrigger asChild>
        <span className='inline-flex'>{badge}</span>
      </TooltipTrigger>
      <TooltipContent className='max-w-xs text-xs'>{title}</TooltipContent>
    </Tooltip>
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
    <Tooltip delayDuration={250}>
      <TooltipTrigger asChild>
        <span
          className='relative z-20 inline-flex items-center gap-1 whitespace-nowrap'
          data-slot='thinking-effort'
        >
          <ThinkingEffortBadge
            effort={effort}
            actualEffort={actualEffort}
            actualResponseModel={actualResponseModel}
          />
        </span>
      </TooltipTrigger>
      <TooltipContent className='max-w-xs space-y-1'>
        {info.isMapped ? (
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
        )}
      </TooltipContent>
    </Tooltip>
  )
}

export function ModelDisplayWithRedirect({
  row,
  onRedirectClick,
}: {
  row: UsageLogRow
  onRedirectClick: () => void
}) {
  const audit = resolveModelAuditDisplay(row)
  const model = audit.primaryBillingModel
  return (
    <div className='flex min-w-0 flex-col'>
      <div className='flex min-w-0 items-center gap-1.5'>
        {model ? <ModelVendorIcon modelId={model} /> : null}
        <span
          className='cursor-pointer truncate hover:underline'
          onClick={(event) => {
            event.stopPropagation()
            if (model) void copyText(model)
          }}
        >
          {model || '-'}
        </span>
        {audit.hasRedirect ? (
          <Badge
            variant='outline'
            className='shrink-0 cursor-pointer border-blue-300 px-1 text-xs text-blue-700 dark:border-blue-700 dark:text-blue-300'
            onClick={(event) => {
              event.stopPropagation()
              onRedirectClick()
            }}
          >
            <ArrowRight className='h-3 w-3' />
          </Badge>
        ) : null}
      </div>
      {audit.secondaryActualModel ? (
        <Tooltip>
          <TooltipTrigger asChild>
            <div className='logs-text-meta flex cursor-help items-center gap-1 truncate text-muted-foreground'>
              ↳ {audit.secondaryActualModel}
            </div>
          </TooltipTrigger>
          <TooltipContent className='max-w-xs'>
            上游实际返回的模型与请求的模型不一致。计费仍然基于请求模型。
          </TooltipContent>
        </Tooltip>
      ) : null}
    </div>
  )
}
