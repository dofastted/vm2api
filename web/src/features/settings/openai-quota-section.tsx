import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { OpenAIQuotaPolicy } from '@/types/panel-vm'
import { Clock3, Gauge, Info, MessageSquare, ServerCog } from 'lucide-react'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { vmsListQueryOptions } from '@/features/vm/queries'
import {
  CONC_STEPS,
  RPM_STEPS,
  withCurrent,
} from '@/features/vm/scheduling-steps'
import {
  PlatformAccountList,
  QuotaSummary,
  RatioSetting,
} from './quota-controls'
import {
  OPENAI_DEFAULTS,
  OPENAI_SESSION_STEPS,
  formatRpm,
  openaiPolicy,
} from './quota-values'
import { ChipGroup, PaneSection, StepperSetting } from './scheduler-controls'
import { SettingsDialog } from './settings-dialog'
import { useSettingsDialog } from './use-settings-dialog'

type DialogKind = 'gates' | 'concurrency' | 'rpm' | 'sessions' | 'details'

function OpenAIGates({
  policy,
  onChange,
}: {
  policy: OpenAIQuotaPolicy
  onChange: (patch: Partial<OpenAIQuotaPolicy>) => void
}) {
  return (
    <div className='space-y-4'>
      <div className='grid gap-4 sm:grid-cols-2'>
        <RatioSetting
          id='openai-5h'
          label='5h 本地闸线'
          value={policy.limit_5h}
          fallback={OPENAI_DEFAULTS.limit_5h}
          onChange={(limit_5h) => onChange({ limit_5h })}
        />
        <RatioSetting
          id='openai-7d'
          label='7d 本地闸线'
          value={policy.limit_7d}
          fallback={OPENAI_DEFAULTS.limit_7d}
          onChange={(limit_7d) => onChange({ limit_7d })}
        />
      </div>
      <div className='flex min-h-11 items-center gap-2'>
        <Switch
          id='openai-prefer-resume'
          checked={!!policy.new_session_ratio}
          onCheckedChange={(checked) =>
            onChange({
              new_session_ratio: checked
                ? Math.min(0.9, policy.limit_5h, policy.limit_7d)
                : 0,
            })
          }
        />
        <Label htmlFor='openai-prefer-resume' className='cursor-pointer'>
          临近闸线时优先续聊
        </Label>
      </div>
      {policy.new_session_ratio ? (
        <RatioSetting
          id='openai-new-session'
          label='仅续聊起点（5h / 7d 任一窗口）'
          value={policy.new_session_ratio}
          fallback={0.9}
          onChange={(new_session_ratio) => onChange({ new_session_ratio })}
        />
      ) : null}
      {policy.new_session_ratio &&
      policy.new_session_ratio >= Math.min(policy.limit_5h, policy.limit_7d) ? (
        <p className='text-xs text-muted-foreground'>
          达到停用线的窗口会直接停接，包含已有会话。
        </p>
      ) : null}
      <StepperSetting
        id='openai-daily-session-limit'
        label='每日新会话上限'
        desc='按账号统计可识别的新会话，跨槽共享。0 关闭；与 Claude 日限使用同一重置时区。无稳定标识的请求不计数。'
        value={policy.daily_session_limit ?? 0}
        min={0}
        max={100000}
        fallback={0}
        onChange={(daily_session_limit) => onChange({ daily_session_limit })}
      />
      <p className='rounded-md border bg-muted/30 px-3 py-2 text-xs leading-5 text-muted-foreground'>
        本地闸线只提前停止普通准入，不能解除上游硬限制；缺少或过期的用量数据显示为未知。
      </p>
    </div>
  )
}

function OpenAICapacity({
  policy,
  onChange,
}: {
  policy: OpenAIQuotaPolicy
  onChange: (patch: Partial<OpenAIQuotaPolicy>) => void
}) {
  return (
    <div className='space-y-4'>
      <StepperSetting
        id='openai-concurrency'
        label='同时请求数'
        desc='每个账号的在飞请求数；OpenAI 的 0 不表示不限。'
        value={policy.max_concurrency}
        min={1}
        max={256}
        fallback={OPENAI_DEFAULTS.max_concurrency}
        onChange={(max_concurrency) => onChange({ max_concurrency })}
      />
      <ChipGroup
        label='OpenAI 并发常用值'
        value={policy.max_concurrency}
        options={withCurrent(
          CONC_STEPS.filter(([value]) => value > 0),
          policy.max_concurrency
        )}
        onChange={(max_concurrency) => onChange({ max_concurrency })}
      />
    </div>
  )
}

function OpenAIRpm({
  policy,
  onChange,
}: {
  policy: OpenAIQuotaPolicy
  onChange: (patch: Partial<OpenAIQuotaPolicy>) => void
}) {
  return (
    <div className='space-y-4'>
      <StepperSetting
        id='openai-rpm'
        label='请求速率'
        desc='每个账号每分钟启动数；0 = 不限。'
        value={policy.max_rpm}
        min={0}
        max={1000000}
        unit='RPM'
        fallback={OPENAI_DEFAULTS.max_rpm}
        onChange={(max_rpm) => onChange({ max_rpm })}
      />
      <ChipGroup
        label='OpenAI RPM 常用值'
        value={policy.max_rpm}
        options={withCurrent(RPM_STEPS, policy.max_rpm)}
        onChange={(max_rpm) => onChange({ max_rpm })}
      />
    </div>
  )
}

function OpenAISessions({
  policy,
  onChange,
}: {
  policy: OpenAIQuotaPolicy
  onChange: (patch: Partial<OpenAIQuotaPolicy>) => void
}) {
  return (
    <div className='space-y-4'>
      <StepperSetting
        id='openai-sessions'
        label='活跃对话窗口上限'
        desc='每个账号的活跃对话窗口；0 = 不限，空闲 5 分钟后回收。'
        value={policy.max_sessions}
        min={0}
        max={256}
        fallback={OPENAI_DEFAULTS.max_sessions}
        onChange={(max_sessions) => onChange({ max_sessions })}
      />
      <ChipGroup
        label='活跃对话窗口常用值'
        value={policy.max_sessions}
        options={withCurrent(OPENAI_SESSION_STEPS, policy.max_sessions)}
        onChange={(max_sessions) => onChange({ max_sessions })}
      />
      <p className='rounded-md border bg-muted/30 px-3 py-2 text-xs leading-5 text-muted-foreground'>
        会话窗口的空闲回收固定为 5 分钟；主池调度策略可在上方「OpenAI
        主池调度策略」独立配置。
      </p>
    </div>
  )
}

export function OpenaiQuotaSection({
  quota,
  onChange,
  saving = false,
  pending = false,
  pendingCards,
}: {
  quota: Partial<OpenAIQuotaPolicy>
  onChange: (patch: Partial<OpenAIQuotaPolicy>) => void
  saving?: boolean
  pending?: boolean
  pendingCards?: Partial<
    Record<'gates' | 'concurrency' | 'rpm' | 'sessions', boolean>
  >
}) {
  const [draft, setDraft] = useState<OpenAIQuotaPolicy>(openaiPolicy(quota))

  const { dialog, openDialog, dialogProps } = useSettingsDialog<DialogKind>(
    saving,
    () => {
      setDraft(openaiPolicy(quota))
    }
  )
  const list = useQuery(
    vmsListQueryOptions(dialog === 'details' ? 5000 : undefined)
  )
  const apply = () => {
    if (!dialog || dialog === 'details' || saving) return
    if (dialog === 'gates') {
      onChange({
        limit_5h: draft.limit_5h,
        limit_7d: draft.limit_7d,
        ...(draft.new_session_ratio != null
          ? { new_session_ratio: draft.new_session_ratio }
          : {}),
        ...(draft.daily_session_limit != null
          ? { daily_session_limit: draft.daily_session_limit }
          : {}),
      })
    } else if (dialog === 'concurrency') {
      onChange({ max_concurrency: draft.max_concurrency })
    } else if (dialog === 'rpm') {
      onChange({ max_rpm: draft.max_rpm })
    } else {
      onChange({ max_sessions: draft.max_sessions })
    }
  }

  const items = (list.data?.items || []).filter((vm) => isCodexVm(vm))
  const effective = openaiPolicy(quota)
  const title =
    dialog === 'gates'
      ? '配额闸线'
      : dialog === 'concurrency'
        ? '同时请求数'
        : dialog === 'rpm'
          ? '请求速率'
          : dialog === 'sessions'
            ? '活跃对话窗口上限'
            : '生效账号与本槽覆盖'

  return (
    <>
      <PaneSection
        icon={Gauge}
        title='调度与槽位'
        desc={`${items.length} 个 GPT 账号；闸线、同时请求数、RPM 与活跃对话窗口只作用于 OpenAI 槽。`}
      >
        <div className='grid grid-cols-1 gap-3 lg:grid-cols-2 xl:grid-cols-4'>
          <QuotaSummary
            icon={Clock3}
            title='配额闸线'
            value={`${Math.round(effective.limit_5h * 100)}% / ${Math.round(effective.limit_7d * 100)}%`}
            desc={
              effective.new_session_ratio || effective.daily_session_limit
                ? [
                    '5h / 7d 停用',
                    effective.new_session_ratio
                      ? Math.round(effective.new_session_ratio * 100) +
                        '% 起仅续聊'
                      : '',
                    effective.daily_session_limit
                      ? '每日新会话 ' + effective.daily_session_limit + ' 个'
                      : '',
                  ]
                    .filter(Boolean)
                    .join('，')
                : '5h / 7d，本地软闸'
            }
            pending={pendingCards ? !!pendingCards.gates : pending}
            disabled={saving}
            onClick={openDialog('gates')}
          />
          <QuotaSummary
            icon={ServerCog}
            title='同时请求数'
            value={String(effective.max_concurrency)}
            desc='每个账号的在飞请求数'
            pending={pendingCards ? !!pendingCards.concurrency : pending}
            disabled={saving}
            onClick={openDialog('concurrency')}
          />
          <QuotaSummary
            icon={Gauge}
            title='请求速率'
            value={formatRpm(effective.max_rpm)}
            desc='满后排队，不切号；0 = 不限'
            pending={pendingCards ? !!pendingCards.rpm : pending}
            disabled={saving}
            onClick={openDialog('rpm')}
          />
          <QuotaSummary
            icon={MessageSquare}
            title='活跃对话窗口上限'
            value={
              effective.max_sessions ? String(effective.max_sessions) : '不限'
            }
            desc='活跃对话窗口，5 分钟空闲回收'
            pending={pendingCards ? !!pendingCards.sessions : pending}
            disabled={saving}
            onClick={openDialog('sessions')}
          />
        </div>
        <Button
          type='button'
          variant='ghost'
          disabled={saving}
          className='mt-3 h-auto min-h-11 w-full items-start justify-start gap-2 px-2 py-3 text-left whitespace-normal'
          onClick={openDialog('details')}
        >
          <Info className='size-4 text-muted-foreground' aria-hidden />
          <span className='min-w-0 flex-1'>
            <span className='block text-sm font-medium'>
              生效账号与本槽覆盖
            </span>
            <span className='block text-xs font-normal text-muted-foreground'>
              查看来源、运行状态，并进入单槽 VM 调度；这里不复制逐槽编辑器。
            </span>
          </span>
        </Button>
      </PaneSection>

      <SettingsDialog
        {...dialogProps}
        title={title}
        onApply={dialog === 'details' ? undefined : apply}
      >
        {dialog === 'gates' ? (
          <OpenAIGates
            policy={draft}
            onChange={(patch) =>
              setDraft((current) => ({ ...current, ...patch }))
            }
          />
        ) : null}
        {dialog === 'concurrency' ? (
          <OpenAICapacity
            policy={draft}
            onChange={(patch) =>
              setDraft((current) => ({ ...current, ...patch }))
            }
          />
        ) : null}
        {dialog === 'rpm' ? (
          <OpenAIRpm
            policy={draft}
            onChange={(patch) =>
              setDraft((current) => ({ ...current, ...patch }))
            }
          />
        ) : null}
        {dialog === 'sessions' ? (
          <OpenAISessions
            policy={draft}
            onChange={(patch) =>
              setDraft((current) => ({ ...current, ...patch }))
            }
          />
        ) : null}
        {dialog === 'details' ? (
          <PlatformAccountList
            platform='openai'
            items={items}
            loading={list.isLoading}
            error={list.error}
          />
        ) : null}
      </SettingsDialog>
    </>
  )
}
