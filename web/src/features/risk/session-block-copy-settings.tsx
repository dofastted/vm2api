import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  RefusalGuardConfig,
  SessionBlockCopyPresetId,
} from '@/types/panel-routing'
import { Check, Copy } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Switch } from '@/components/ui/switch'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import { SaveBar } from '@/features/settings/save-bar'
import { Group, Panel, ToggleItem, ToggleList } from './blocks'
import { COARSE_TARGET_CLASS, nextRadioIndex } from './model'
import { refusalGuardsQueryOptions } from './queries'
import {
  formatDurationMinutes,
  formatDurationMinutesEn,
  resolveSessionBlockMinutes,
} from './upstream-400'

const DEFAULT_COPY_PRESET: SessionBlockCopyPresetId = 'commercial_warn'

function buildDefaultGentleExamples(minutes: number) {
  const durationZh = formatDurationMinutes(minutes)
  return [
    {
      id: 'flagged_session',
      label: 'Flag Session（会话被 Anthropic 标记）',
      text: '此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。',
    },
    {
      id: 'api_error_refusal',
      label: 'API Error Refusal（违规拒答 · 封会话与设备）',
      text: '此会话触发违规拒答（API Error Refusal），已封禁当前会话和设备，请停止重试。',
    },
    {
      id: 'reasoning_extraction',
      label: 'Reasoning Extraction（思维链提取违规 · 封会话与设备）',
      text: '此会话触发上游推理提取违规拒答（Reasoning Extraction），已封禁当前会话和设备，请停止重试。',
    },
    {
      id: 'unable_to_respond',
      label: 'Unable to Respond（上游策略违规 · 封锁会话）',
      text: '此会话触发上游策略违规（Unable to Respond），已封锁当前会话，请开启新会话。',
    },
    {
      id: 'upstream_400',
      label: `上游 400 临时封锁（${durationZh}）`,
      text: `此会话因上游 400 错误（工具调用历史配对损坏）已临时封禁至 ${durationZh}后，请开启新会话或稍后再试。`,
    },
    {
      id: 'gemini_upstream_unsupported',
      label: `Gemini 上游不支持（${durationZh} · 400/404/413/422/内置工具）`,
      text: `上游不支持（上游拒绝内置工具调用），当前会话已临时封禁至 ${durationZh}后，请开启新会话或稍后再试。`,
    },
  ] as const
}

type CopyDraft = {
  enabled: boolean
  preset: SessionBlockCopyPresetId
}

function draftOf(data: RefusalGuardConfig): CopyDraft {
  return {
    enabled: data.risk_audit?.commercial_400_notice_enabled === true,
    preset: data.risk_audit?.commercial_400_preset ?? DEFAULT_COPY_PRESET,
  }
}

function formatCopyPreview(
  template: string,
  scenarioId: string | undefined,
  minutes: number
) {
  const durationZh = formatDurationMinutes(minutes)
  const durationEn = formatDurationMinutesEn(minutes)
  const categorySample =
    scenarioId === 'gemini_upstream_unsupported'
      ? '（上游拒绝内置工具调用）'
      : '（工具调用历史配对损坏）'
  return template
    .replace(/\{category_suffix\}/g, categorySample)
    .replace(/\{expires_suffix\}/g, `（至 ${durationZh}后）`)
    .replace(/\{expires_suffix_en\}/g, ` for ${durationEn}`)
}

function formatScenarioLabel(
  scenario: { id: string; label: string },
  minutes: number
) {
  const durationZh = formatDurationMinutes(minutes)
  if (scenario.id === 'upstream_400') {
    return `上游 400 临时封锁（${durationZh}）`
  }
  if (scenario.id === 'gemini_upstream_unsupported') {
    return `Gemini 上游不支持（${durationZh} · 400/404/413/422/内置工具）`
  }
  return scenario.label
}

function CopyTextButton({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false)
  const handleCopy = async () => {
    const { copyText } = await import('@/lib/clipboard')
    if (await copyText(text)) {
      setCopied(true)
      toast.success(`已复制「${label}」文案`)
      window.setTimeout(() => setCopied(false), 1500)
    } else {
      toast.error('复制失败')
    }
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button
          type='button'
          aria-label={`复制${label}文案`}
          onClick={() => void handleCopy()}
          className={cn(
            'inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted-foreground transition-colors duration-150 hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
            COARSE_TARGET_CLASS
          )}
        >
          {copied ? (
            <Check
              className='size-3.5 text-[var(--status-ok)]'
              aria-hidden='true'
            />
          ) : (
            <Copy className='size-3' aria-hidden='true' />
          )}
        </button>
      </TooltipTrigger>
      <TooltipContent>
        {copied ? `已复制${label}文案` : `复制${label}文案`}
      </TooltipContent>
    </Tooltip>
  )
}

export function SessionBlockCopySettings({
  onDirtyChange,
}: {
  onDirtyChange: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())
  const [draft, setDraft] = useState<CopyDraft | null>(() =>
    q.data ? draftOf(q.data) : null
  )

  useEffect(() => {
    if (q.data) setDraft(draftOf(q.data))
  }, [q.data])

  const saved = q.data ? draftOf(q.data) : null
  const dirty =
    !!draft &&
    !!saved &&
    (draft.enabled !== saved.enabled || draft.preset !== saved.preset)

  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])

  const save = useMutation({
    mutationFn: () => {
      if (!q.data || !draft) throw new Error('没有可保存的配置')
      return api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'PUT',
        body: JSON.stringify({
          risk_audit: {
            ...q.data.risk_audit,
            commercial_400_notice_enabled: draft.enabled,
            commercial_400_preset: draft.preset,
          },
        }),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存封禁会话返回文案配置')
      setDraft(draftOf(data))
      qc.setQueryData(refusalGuardsQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const tone = q.isError
    ? { key: 'error', text: '读取失败', cls: 'bad' as const }
    : !q.data
      ? { key: 'loading', text: '读取中', cls: 'none' as const }
      : draft?.enabled
        ? { key: 'on', text: '商用 400 已开启', cls: 'ok' as const }
        : { key: 'off', text: '默认温和文案', cls: 'off' as const }

  const presets = q.data?.session_block_copy_presets ?? []
  const scenarios = q.data?.session_block_copy_scenarios ?? []
  const sessionBlockMinutes = resolveSessionBlockMinutes(
    q.data?.risk_audit?.session_block_minutes
  )
  const gentleExamples = buildDefaultGentleExamples(sessionBlockMinutes)
  const selectedPreset =
    presets.find((preset) => preset.id === draft?.preset) ?? presets[0]

  return (
    <Panel
      title='封禁会话返回文案'
      hint='独立管理被封锁会话续发与商用 400 拦截时返回给调用方的提示文案，支持 5 组预设风格切换与预览。'
      action={<StatusMark tone={tone} />}
    >
      {q.error ? (
        <p className='p-4 text-sm text-destructive' role='alert'>
          {(q.error as Error).message}
        </p>
      ) : !draft ? (
        <div
          className='h-48 animate-pulse bg-muted/40 motion-reduce:animate-none'
          aria-busy='true'
        />
      ) : (
        <div className='space-y-8 p-4'>
          <Group
            title='商用 400 警告文案开关'
            hint='默认关闭。关闭时，被封锁会话续发仍按上游触发原因返回下方默认温和提示；开启后，统一按所选预设文案组返回，修改保存后立即生效（无需清空已有封禁记录）。'
          >
            <ToggleList>
              <ToggleItem
                label='启用商用 400 警告文案'
                desc='默认关闭。开启后，针对商用 400（第三方伪装 / 高频自动重试）及所有封禁会话续发，返回所选预设组的警告文案。'
              >
                <Switch
                  aria-label='启用商用 400 警告文案'
                  checked={draft.enabled}
                  disabled={save.isPending}
                  onCheckedChange={(enabled) => setDraft({ ...draft, enabled })}
                />
              </ToggleItem>
            </ToggleList>
          </Group>

          <Group
            title='默认温和文案（商用 400 关闭时生效）'
            hint='即使未开启商用 400 警告文案，上游触发以下错误后用户继续沿用该会话时，网关也会按细分原因返回温和提示。'
          >
            <ul className='divide-y divide-[var(--hairline)] rounded-lg border bg-card'>
              {gentleExamples.map((item) => (
                <li
                  key={item.id}
                  className='flex items-start justify-between gap-3 px-3.5 py-2.5'
                >
                  <div className='min-w-0 space-y-0.5'>
                    <p className='text-[11px] font-medium text-muted-foreground'>
                      {item.label}
                    </p>
                    <p className='text-xs leading-5 text-foreground'>
                      {item.text}
                    </p>
                  </div>
                  <CopyTextButton text={item.text} label={item.label} />
                </li>
              ))}
            </ul>
          </Group>

          {presets.length > 0 && (
            <Group
              title='5 组商用 400 预设文案'
              hint='选择适合当前业务定位的文案风格；下方可逐项预览每类封禁场景返回给客户端的实际文本。'
            >
              <div
                role='radiogroup'
                aria-label='商用 400 文案组选择'
                className='grid gap-3 sm:grid-cols-2 xl:grid-cols-3'
              >
                {presets.map((preset, index) => {
                  const active = preset.id === draft.preset
                  return (
                    <button
                      key={preset.id}
                      type='button'
                      role='radio'
                      aria-checked={active}
                      tabIndex={active ? 0 : -1}
                      disabled={save.isPending}
                      onClick={() => setDraft({ ...draft, preset: preset.id })}
                      onKeyDown={(e) => {
                        const next = nextRadioIndex(
                          presets.length,
                          index,
                          e.key
                        )
                        if (next === null) return
                        e.preventDefault()
                        setDraft({ ...draft, preset: presets[next].id })
                        const radios =
                          e.currentTarget.parentElement?.querySelectorAll<HTMLButtonElement>(
                            '[role="radio"]'
                          )
                        radios?.[next]?.focus()
                      }}
                      className={cn(
                        'flex min-w-0 cursor-pointer flex-col gap-1.5 rounded-xl border px-3.5 py-3 text-left transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed disabled:opacity-60',
                        active
                          ? 'border-select-border bg-select-surface text-foreground'
                          : 'border-border bg-card text-foreground hover:border-select-border/60 hover:bg-muted/35'
                      )}
                    >
                      <span className='flex items-center justify-between gap-2 text-sm font-medium'>
                        <span className='truncate'>{preset.label}</span>
                        {active ? (
                          <Check
                            className='size-4 shrink-0'
                            aria-hidden='true'
                          />
                        ) : null}
                      </span>
                      <span className='text-xs leading-5 text-muted-foreground'>
                        {preset.description}
                      </span>
                    </button>
                  )
                })}
              </div>

              {selectedPreset && (
                <div
                  aria-label='当前文案组返回预览'
                  className='space-y-3 rounded-xl border border-[var(--hairline)] bg-muted/25 p-3.5'
                >
                  <div className='flex flex-wrap items-center justify-between gap-2 text-xs'>
                    <span className='font-semibold text-foreground'>
                      预览：{selectedPreset.label}
                    </span>
                    <span
                      className={cn(
                        'rounded px-2 py-0.5 text-[11px] font-medium',
                        draft.enabled
                          ? 'bg-[var(--status-ok-bg)] text-[var(--status-ok)]'
                          : 'bg-[var(--status-none-bg)] text-[var(--status-none)]'
                      )}
                    >
                      {draft.enabled
                        ? '保存后将按此文案组返回'
                        : '当前开关关闭（仅预览，不替换默认温和文案）'}
                    </span>
                  </div>
                  <ul className='divide-y divide-[var(--hairline)] rounded-lg border bg-card'>
                    {(scenarios.length
                      ? scenarios
                      : (
                          Object.keys(selectedPreset.messages) as Array<
                            keyof typeof selectedPreset.messages
                          >
                        ).map((id) => ({ id, label: id }))
                    ).map((scenario) => {
                      const scenarioLabel = formatScenarioLabel(
                        scenario,
                        sessionBlockMinutes
                      )
                      const previewText = formatCopyPreview(
                        selectedPreset.messages[scenario.id] ?? '',
                        scenario.id,
                        sessionBlockMinutes
                      )
                      return (
                        <li
                          key={scenario.id}
                          className='flex items-start justify-between gap-3 px-3.5 py-2.5'
                        >
                          <div className='min-w-0 space-y-1'>
                            <p className='text-[11px] font-medium text-muted-foreground'>
                              {scenarioLabel}
                            </p>
                            <p className='text-xs leading-5 whitespace-pre-line text-foreground'>
                              {previewText}
                            </p>
                          </div>
                          <CopyTextButton
                            text={previewText}
                            label={scenarioLabel}
                          />
                        </li>
                      )
                    })}
                  </ul>
                </div>
              )}
            </Group>
          )}

          {dirty ? (
            <SaveBar
              saving={save.isPending}
              onSave={() => save.mutate()}
              onDiscard={() => q.data && setDraft(draftOf(q.data))}
            />
          ) : null}
        </div>
      )}
    </Panel>
  )
}
