import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type {
  OpenAiDegradedConfig,
  PluginDetail,
  PluginRunRecord,
  ProbeQuestion,
} from '@/types/panel-plugins'
import {
  isClaudeTranslation,
  isThinkingSignaturePlugin,
} from '@/types/panel-plugins'
import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  Play,
  Puzzle,
  RefreshCw,
  RotateCcw,
  Save,
  Server,
  ShieldAlert,
  Timer,
} from 'lucide-react'
import { toast } from 'sonner'
import { fmtAgo, fmtExpiresAt, fmtIn } from '@/lib/format'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Collapsible, CollapsibleContent } from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import { Segmented } from '@/components/choice-tiles'
import { PageHeader } from '@/components/page-header'
import { CardGridSkeleton, SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import { ClaudeTranslationPanel } from './claude-translation'
import { DegradedProxyPool } from './degraded-proxy-pool'
import { DubiasFingerprintPanel } from './dubias-panel'
import { PelicanBicyclePanel } from './pelican-panel'
import { ProbeAudioPanel } from './probe-audio'
import {
  pluginDetailQueryOptions,
  pluginsListQueryOptions,
  recoverPluginSlot,
  runPlugin,
  updatePlugin,
} from './queries'
import { SlotList } from './slot-list'
import {
  INTERVAL_PRESETS,
  MAX_INTERVAL_SEC,
  MIN_INTERVAL_SEC,
  SLOT_FILTERS,
  countSlotGroups,
  filterSlots,
  fmtIntervalSec,
  intervalChoice,
  intervalError,
  type IntervalChoice,
  type SlotFilter,
} from './slot-view'
import { ThinkingSignaturePanel } from './thinking-signature'

function PluginsPageSkeleton() {
  return (
    <div className='space-y-3'>
      <CardGridSkeleton cards={4} className='grid-cols-2 sm:grid-cols-4' />
      <SectionSkeleton rows={4} />
      <SectionSkeleton rows={6} showActions />
    </div>
  )
}

function triggerLabel(kind: string): string {
  switch (kind) {
    case 'scheduled':
      return '定时'
    case 'manual':
      return '手动批量'
    case 'single':
      return '单槽探测'
    default:
      return kind
  }
}

type ConfigDraft = {
  interval_sec: string
  model: string
  degraded_threshold: string
  max_busy_retries: string
  auto_switch_proxy: boolean
  passive_detect_enabled: boolean
  restrict_on_degraded: boolean
  restrict_images_on_degraded: boolean
  recovery_warmup_concurrency: string
  recovery_warmup_hours: string
  test_question_on_normal: boolean
  useCustomQuestion: boolean
  question: ProbeQuestion
}

function configToDraft(cfg: OpenAiDegradedConfig): ConfigDraft {
  return {
    interval_sec: String(cfg.interval_sec),
    model: cfg.model,
    degraded_threshold: String(cfg.degraded_threshold),
    max_busy_retries: String(cfg.max_busy_retries),
    auto_switch_proxy: cfg.auto_switch_proxy,
    passive_detect_enabled: cfg.passive_detect_enabled ?? true,
    restrict_on_degraded: cfg.restrict_on_degraded ?? true,
    restrict_images_on_degraded: cfg.restrict_images_on_degraded ?? false,
    recovery_warmup_concurrency: String(cfg.recovery_warmup_concurrency ?? 0),
    recovery_warmup_hours: String(cfg.recovery_warmup_hours ?? 24),
    test_question_on_normal: cfg.test_question_on_normal ?? false,
    useCustomQuestion: Boolean(cfg.custom_question),
    question: cfg.custom_question ?? { name: '', prompt: '', answer: '' },
  }
}

function OpenAiDegradedPanel({ plugin }: { plugin: PluginDetail }) {
  const qc = useQueryClient()
  const now = useNow(30_000)
  const [draft, setDraft] = useState<ConfigDraft>(() =>
    configToDraft(plugin.config)
  )
  const [customOpen, setCustomOpen] = useState(
    () => intervalChoice(plugin.config.interval_sec) === 'custom'
  )
  const [slotFilter, setSlotFilter] = useState<SlotFilter>('all')
  const [probingVmId, setProbingVmId] = useState<string | null>(null)
  const [recoveringVmId, setRecoveringVmId] = useState<string | null>(null)

  useEffect(() => {
    setDraft(configToDraft(plugin.config))
  }, [plugin.config])

  const invalidateAll = () => {
    void qc.invalidateQueries({ queryKey: ['panel', 'plugins'] })
    void qc.invalidateQueries({ queryKey: ['panel', 'vms'] })
    void qc.invalidateQueries({ queryKey: ['panel', 'vm'] })
  }

  const toggleMutation = useMutation({
    mutationFn: (enabled: boolean) => updatePlugin(plugin.id, { enabled }),
    onSuccess: (updated) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success(updated.enabled ? '插件已启用' : '插件已停用')
    },
    onError: (err: Error) => {
      toast.error(err.message || '切换插件状态失败')
    },
  })

  const saveConfigMutation = useMutation({
    mutationFn: (config: Partial<OpenAiDegradedConfig>) =>
      updatePlugin(plugin.id, { config }),
    onSuccess: (updated) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success('插件配置已保存')
    },
    onError: (err: Error) => {
      toast.error(err.message || '保存配置失败')
    },
  })

  const intervalMutation = useMutation({
    mutationFn: (interval_sec: number) =>
      updatePlugin(plugin.id, { config: { interval_sec } }),
    onSuccess: (updated) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success(
        `定时间隔已改为 ${fmtIntervalSec(updated.config.interval_sec)}`
      )
    },
    onError: (err: Error) => {
      toast.error(err.message || '保存定时间隔失败')
    },
  })

  const scheduledProbeMutation = useMutation({
    mutationFn: (scheduled_probe_enabled: boolean) =>
      updatePlugin(plugin.id, { config: { scheduled_probe_enabled } }),
    onSuccess: (updated) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success(
        (updated.config.scheduled_probe_enabled ?? true)
          ? '定时检测已开启'
          : '定时检测已关闭（被动检测和手动测试仍可用）'
      )
    },
    onError: (err: Error) => {
      toast.error(err.message || '切换定时检测状态失败')
    },
  })

  const runMutation = useMutation({
    mutationFn: (vmId?: string) => runPlugin(plugin.id, vmId),
    onMutate: (vmId) => {
      setProbingVmId(vmId ?? '__all__')
    },
    onSuccess: (res) => {
      invalidateAll()
      const r = res.run
      if (r.total === 0) {
        toast.info(
          '没有需要检测的账号：运行中的账号都正常且未受限。正常账号可单独测试'
        )
        return
      }
      toast.success(
        `探测完成：共 ${r.total}，正常 ${r.normal_count}，降智信号 ${r.degraded_count}，错误 ${r.error_count}${r.switched_count > 0 ? `，切代理 ${r.switched_count}` : ''}`
      )
    },
    onError: (err: Error) => {
      toast.error(err.message || '触发探测失败')
    },
    onSettled: () => {
      setProbingVmId(null)
    },
  })

  const recoverMutation = useMutation({
    mutationFn: (vmId: string) => recoverPluginSlot(plugin.id, vmId),
    onMutate: (vmId) => {
      setRecoveringVmId(vmId)
    },
    onSuccess: (res) => {
      invalidateAll()
      toast.success(`已恢复槽位 ${res.vm_id} 调度`)
    },
    onError: (err: Error) => {
      toast.error(err.message || '恢复槽位失败')
    },
    onSettled: () => {
      setRecoveringVmId(null)
    },
  })

  const savedChoice = intervalChoice(plugin.config.interval_sec)
  const selectedChoice: IntervalChoice = customOpen ? 'custom' : savedChoice
  const customErr = customOpen ? intervalError(draft.interval_sec) : null

  const handleIntervalChoice = (next: IntervalChoice) => {
    if (next === 'custom') {
      setCustomOpen(true)
      return
    }
    setCustomOpen(false)
    setDraft((d) => ({ ...d, interval_sec: next }))
    if (Number(next) !== plugin.config.interval_sec) {
      intervalMutation.mutate(Number(next))
    }
  }

  const handleSaveCustomInterval = () => {
    if (customErr) {
      toast.error(`自定义间隔：${customErr}`)
      return
    }
    intervalMutation.mutate(Number(draft.interval_sec))
  }

  const handleSaveConfig = () => {
    const degraded_threshold = Number(draft.degraded_threshold)
    const max_busy_retries = Number(draft.max_busy_retries)
    const recovery_warmup_concurrency = Number(
      draft.recovery_warmup_concurrency
    )
    const recovery_warmup_hours = Number(draft.recovery_warmup_hours)
    if (!draft.model.trim()) {
      toast.error('探测模型不能为空')
      return
    }
    if (
      !Number.isInteger(degraded_threshold) ||
      degraded_threshold < 3 ||
      degraded_threshold > 20
    ) {
      toast.error('降智信号阈值必须为 3 到 20 之间的整数')
      return
    }
    if (
      !Number.isInteger(max_busy_retries) ||
      max_busy_retries < 0 ||
      max_busy_retries > 10
    ) {
      toast.error('繁忙重试次数必须为 0 到 10 之间的整数')
      return
    }
    if (
      !Number.isInteger(recovery_warmup_concurrency) ||
      recovery_warmup_concurrency < 0 ||
      recovery_warmup_concurrency > 64
    ) {
      toast.error('恢复预热并发上限必须为 0 到 64 之间的整数')
      return
    }
    if (
      !Number.isInteger(recovery_warmup_hours) ||
      recovery_warmup_hours < 1 ||
      recovery_warmup_hours > 720
    ) {
      toast.error('恢复预热时长必须为 1 到 720 之间的整数小时')
      return
    }
    const custom_question = draft.useCustomQuestion
      ? {
          name: draft.question.name.trim(),
          prompt: draft.question.prompt.trim(),
          answer: draft.question.answer.trim(),
        }
      : null
    if (custom_question && Object.values(custom_question).some((v) => !v)) {
      toast.error('请填写题名、题干和预期答案')
      return
    }
    saveConfigMutation.mutate({
      test_question_on_normal: draft.test_question_on_normal,
      custom_question,
      model: draft.model.trim(),
      degraded_threshold,
      max_busy_retries,
      auto_switch_proxy: draft.auto_switch_proxy,
      passive_detect_enabled: draft.passive_detect_enabled,
      restrict_on_degraded: draft.restrict_on_degraded,
      restrict_images_on_degraded: draft.restrict_images_on_degraded,
      recovery_warmup_concurrency,
      recovery_warmup_hours,
    })
  }

  const handleResetDefaults = () => {
    const def = configToDraft(plugin.default_config)
    setDraft((d) => ({ ...def, interval_sec: d.interval_sec }))
  }

  const isBusy = plugin.running || runMutation.isPending
  const scheduledProbeEnabled = plugin.config.scheduled_probe_enabled ?? true
  const threshold = plugin.config.degraded_threshold
  const groupCounts = countSlotGroups(plugin.slots)
  const visibleSlots = filterSlots(plugin.slots, slotFilter)
  const targetCount = plugin.scheduled_target_count ?? 0
  const nextRunAt = plugin.next_scheduled_run_at ?? null

  return (
    <div className='space-y-4'>
      <Card>
        <CardHeader className='flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1'>
            <div className='flex flex-wrap items-center gap-2'>
              <Puzzle className='size-4 text-primary' />
              <CardTitle className='text-base'>{plugin.name}</CardTitle>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {plugin.id}
              </Badge>
              <Badge variant='secondary' className='font-mono text-[11px]'>
                v{plugin.version}
              </Badge>
              {plugin.enabled && plugin.config.passive_detect_enabled ? (
                <Badge className='bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'>
                  实时被动检测已开
                </Badge>
              ) : null}
              {plugin.running ? (
                <Badge className='bg-amber-500/15 text-amber-700 dark:text-amber-300'>
                  运行中
                </Badge>
              ) : null}
            </div>
            <CardDescription>{plugin.description}</CardDescription>
          </div>

          <div className='flex flex-wrap items-center gap-2'>
            <div className='flex items-center gap-2 rounded-md border px-3 py-1.5'>
              <Label
                htmlFor='plugin-enabled-switch'
                className='cursor-pointer text-xs text-muted-foreground'
              >
                {plugin.enabled ? '插件已启用' : '插件已停用'}
              </Label>
              <Switch
                id='plugin-enabled-switch'
                checked={plugin.enabled}
                disabled={toggleMutation.isPending}
                onCheckedChange={(checked) => toggleMutation.mutate(checked)}
              />
            </div>
            <Button
              size='sm'
              onClick={() => runMutation.mutate(undefined)}
              disabled={isBusy || !plugin.enabled}
              loading={probingVmId === '__all__'}
              title={
                plugin.enabled
                  ? '测试降级、受限和未探测的运行中槽位；正常槽位请单独测试'
                  : '插件已停用，请先启用后再执行探测'
              }
            >
              <Play className='size-3.5' />
              手动批量测试
            </Button>
            <Button size='sm' variant='outline' onClick={invalidateAll}>
              <RefreshCw className='size-3.5' />
              刷新
            </Button>
          </div>
        </CardHeader>

        <CardContent className='space-y-4'>
          <section
            aria-labelledby='sched-heading'
            className='space-y-3 rounded-lg border bg-muted/20 p-3 sm:p-4'
            data-slot='schedule-panel'
          >
            <div className='flex flex-wrap items-start justify-between gap-2'>
              <div className='space-y-0.5'>
                <h3
                  id='sched-heading'
                  className='flex items-center gap-1.5 text-sm font-medium'
                >
                  <Timer
                    className='size-4 text-muted-foreground'
                    aria-hidden='true'
                  />
                  定时检测间隔
                </h3>
                <p className='text-xs text-muted-foreground'>
                  {scheduledProbeEnabled
                    ? '定时和批量检测只测降级、受限和未探测的账号；正常账号请单独测试。'
                    : '已关闭定时探测，仅保留实时被动流量检测和手动测试；重新开启后按下方间隔继续运行。'}
                </p>
              </div>
              <div className='flex flex-wrap items-center gap-x-4 gap-y-2'>
                <dl className='flex flex-wrap gap-x-4 gap-y-1 text-xs'>
                  <div className='flex items-center gap-1'>
                    <dt className='text-muted-foreground'>下次定时</dt>
                    <dd
                      className='font-medium tabular-nums'
                      data-slot='next-scheduled-run'
                      title={
                        scheduledProbeEnabled && nextRunAt
                          ? fmtExpiresAt(nextRunAt)
                          : undefined
                      }
                    >
                      {!plugin.enabled
                        ? '已停用'
                        : !scheduledProbeEnabled
                          ? '已关闭'
                          : nextRunAt
                            ? fmtIn(nextRunAt, now)
                            : '—'}
                    </dd>
                  </div>
                  <div className='flex items-center gap-1'>
                    <dt className='text-muted-foreground'>本轮将检测</dt>
                    <dd
                      className='font-medium tabular-nums'
                      data-slot='scheduled-target-count'
                    >
                      {targetCount} 个
                    </dd>
                  </div>
                </dl>
                <div className='flex items-center gap-2 rounded-md border bg-background px-2.5 py-1'>
                  <Label
                    htmlFor='scheduled-probe-switch'
                    className='cursor-pointer text-xs text-muted-foreground'
                  >
                    {scheduledProbeEnabled ? '定时检测已开' : '定时检测已关'}
                  </Label>
                  <Switch
                    id='scheduled-probe-switch'
                    checked={scheduledProbeEnabled}
                    disabled={scheduledProbeMutation.isPending}
                    onCheckedChange={(checked) =>
                      scheduledProbeMutation.mutate(checked)
                    }
                  />
                </div>
              </div>
            </div>
            <div className='flex flex-wrap items-center gap-2'>
              <Segmented<IntervalChoice>
                label='定时检测间隔'
                value={selectedChoice}
                onChange={handleIntervalChoice}
                disabled={!scheduledProbeEnabled || intervalMutation.isPending}
                itemClassName='h-11 xl:h-7'
                options={[
                  ...INTERVAL_PRESETS.map((p) => ({
                    value: p.value as IntervalChoice,
                    label: p.label,
                  })),
                  { value: 'custom', label: '自定义' },
                ]}
              />
              {intervalMutation.isPending ? (
                <span
                  className='text-xs text-muted-foreground'
                  aria-live='polite'
                >
                  保存中…
                </span>
              ) : null}
            </div>
            <Collapsible open={customOpen} onOpenChange={setCustomOpen}>
              <CollapsibleContent className='pt-1'>
                <div className='flex flex-wrap items-start gap-2'>
                  <div className='space-y-1'>
                    <Label htmlFor='cfg-interval' className='text-xs'>
                      自定义间隔（秒）
                    </Label>
                    <Input
                      id='cfg-interval'
                      type='number'
                      inputMode='numeric'
                      min={MIN_INTERVAL_SEC}
                      max={MAX_INTERVAL_SEC}
                      className='h-8 w-36'
                      value={draft.interval_sec}
                      disabled={
                        !scheduledProbeEnabled || intervalMutation.isPending
                      }
                      aria-invalid={customErr ? true : undefined}
                      aria-describedby='cfg-interval-hint'
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          interval_sec: e.target.value,
                        }))
                      }
                    />
                    <p
                      id='cfg-interval-hint'
                      className={cn(
                        'text-[11px]',
                        customErr ? 'text-destructive' : 'text-muted-foreground'
                      )}
                    >
                      {customErr ??
                        `范围 ${MIN_INTERVAL_SEC}–${MAX_INTERVAL_SEC} 秒，当前 ${fmtIntervalSec(plugin.config.interval_sec)}`}
                    </p>
                  </div>
                  <Button
                    size='sm'
                    variant='outline'
                    className='mt-5'
                    onClick={handleSaveCustomInterval}
                    disabled={
                      !scheduledProbeEnabled ||
                      !!customErr ||
                      Number(draft.interval_sec) === plugin.config.interval_sec
                    }
                    loading={intervalMutation.isPending}
                  >
                    <Save className='size-3.5' />
                    应用
                  </Button>
                </div>
              </CollapsibleContent>
            </Collapsible>
          </section>

          <div className='grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-6'>
            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <Server className='size-3.5' />
                OpenAI 槽位
              </div>
              <div className='mt-1 font-mono text-lg font-semibold tabular-nums'>
                {plugin.stats.running_slots}
                <span className='text-xs font-normal text-muted-foreground'>
                  /{plugin.stats.total_slots} 运行中
                </span>
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <CheckCircle2 className='size-3.5 text-[color:var(--status-ok)]' />
                正常
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-ok)] tabular-nums'
                data-stat='normal'
              >
                {groupCounts.normal}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <AlertTriangle className='size-3.5 text-[color:var(--status-bad)]' />
                降级
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-bad)] tabular-nums'
                data-stat='degraded'
                title='不含受限账号；受限账号单独计入「受限」'
              >
                {groupCounts.degraded}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <ShieldAlert className='size-3.5 text-[color:var(--status-warn)]' />
                受限
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-warn)] tabular-nums'
                data-stat='restricted'
              >
                {groupCounts.restricted}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='text-xs text-muted-foreground'>
                模型未探测 / 瞬时错误
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold tabular-nums'
                data-stat='unknown'
              >
                {groupCounts.unknown}
                {plugin.stats.with_error > 0 ? (
                  <span className='ml-1.5 text-xs font-normal text-[color:var(--status-warn)]'>
                    ({plugin.stats.with_error} 错)
                  </span>
                ) : null}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <Clock className='size-3.5' />
                上次批量运行
              </div>
              <div
                className='mt-1 truncate text-sm font-medium'
                title={
                  plugin.last_run_at
                    ? fmtExpiresAt(plugin.last_run_at)
                    : undefined
                }
              >
                {plugin.last_run_at ? fmtAgo(plugin.last_run_at) : '尚未运行'}
              </div>
            </div>
          </div>
        </CardContent>
      </Card>

      <Tabs defaultValue='slots' className='space-y-3'>
        <TabsList>
          <TabsTrigger value='slots'>
            槽位探测状态 ({plugin.slots.length})
          </TabsTrigger>
          <TabsTrigger value='config'>插件配置</TabsTrigger>
          <TabsTrigger value='audio'>检测音频</TabsTrigger>
          <TabsTrigger value='runs'>
            运行历史 ({plugin.runs.length})
          </TabsTrigger>
        </TabsList>

        <TabsContent value='slots'>
          <Card className='gap-4 overflow-hidden pb-0'>
            <CardHeader className='gap-3'>
              <div className='space-y-1'>
                <CardTitle className='text-sm'>
                  OpenAI / Codex 槽位状态
                </CardTitle>
                <CardDescription className='text-xs leading-5'>
                  业务响应、音频和答题共用计数，连续命中 {threshold}{' '}
                  次降智信号才判为降级。降级或受限账号须在同一轮通过音频和答题才能自动恢复。
                </CardDescription>
              </div>
              {plugin.slots.length > 0 ? (
                <div
                  role='group'
                  aria-label='按状态筛选槽位'
                  className='-mx-1 flex flex-wrap items-center gap-1'
                >
                  {SLOT_FILTERS.map((f) => {
                    const on = slotFilter === f.value
                    return (
                      <button
                        key={f.value}
                        type='button'
                        aria-pressed={on}
                        data-slot-filter={f.value}
                        onClick={() => setSlotFilter(f.value)}
                        className={cn(
                          'inline-flex h-11 min-w-11 items-center justify-center gap-1.5 rounded-md border px-2.5 text-xs transition-colors outline-none xl:h-8',
                          'hover:bg-accent/60 focus-visible:ring-2 focus-visible:ring-ring active:bg-accent',
                          on
                            ? 'border-select-border bg-select-surface font-medium text-select-fg'
                            : 'border-transparent text-muted-foreground'
                        )}
                      >
                        {f.label}
                        <span className='tabular-nums'>
                          {groupCounts[f.value]}
                        </span>
                      </button>
                    )
                  })}
                </div>
              ) : null}
            </CardHeader>
            <CardContent className='p-0'>
              {plugin.slots.length === 0 ? (
                <div className='px-6 py-8 text-center text-sm text-muted-foreground'>
                  当前没有 OpenAI / Codex 槽位
                </div>
              ) : visibleSlots.length === 0 ? (
                <div
                  className='px-6 py-8 text-center text-sm text-muted-foreground'
                  data-slot='slots-filter-empty'
                >
                  没有处于「
                  {SLOT_FILTERS.find((f) => f.value === slotFilter)?.label}
                  」状态的槽位
                  <Button
                    size='sm'
                    variant='link'
                    className='ml-1 h-auto px-1'
                    onClick={() => setSlotFilter('all')}
                  >
                    查看全部
                  </Button>
                </div>
              ) : (
                <SlotList
                  slots={visibleSlots}
                  config={plugin.config}
                  enabled={plugin.enabled}
                  now={now}
                  isBusy={isBusy}
                  probingVmId={probingVmId}
                  recoveringVmId={recoveringVmId}
                  onProbe={(id) => runMutation.mutate(id)}
                  onRecover={(id) => recoverMutation.mutate(id)}
                />
              )}
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value='config'>
          <Card>
            <CardHeader>
              <CardTitle className='text-sm'>检测与处置参数</CardTitle>
              <CardDescription>
                定时开关和间隔在上方「定时检测间隔」直接切换即生效；这里的参数点「保存配置」后生效。
              </CardDescription>
            </CardHeader>
            <CardContent className='space-y-5'>
              <fieldset className='space-y-3'>
                <legend className='text-sm font-medium'>定时检测</legend>
                <p className='text-xs text-muted-foreground'>
                  音频探针：向槽位发送「检测音频」页签里选中的音频。定时和手动检测只打降级、受限和未探测的运行中槽位，测到正常即退出。
                </p>
                <div className='grid gap-4 sm:grid-cols-2 lg:grid-cols-3'>
                  <div className='space-y-1.5'>
                    <Label htmlFor='cfg-model'>探测模型</Label>
                    <Input
                      id='cfg-model'
                      value={draft.model}
                      onChange={(e) =>
                        setDraft((d) => ({ ...d, model: e.target.value }))
                      }
                    />
                    <p className='text-[11px] text-muted-foreground'>
                      默认 {plugin.default_config.model}
                    </p>
                  </div>

                  <div className='space-y-1.5'>
                    <Label htmlFor='cfg-retries'>音频探针最大重试次数</Label>
                    <Input
                      id='cfg-retries'
                      type='number'
                      inputMode='numeric'
                      min={0}
                      max={10}
                      value={draft.max_busy_retries}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          max_busy_retries: e.target.value,
                        }))
                      }
                    />
                    <p className='text-[11px] text-muted-foreground'>
                      默认 2
                      次（429/502/503/504/node_busy/超时退避重试，不计入降智信号）
                    </p>
                  </div>
                </div>
              </fieldset>

              <fieldset className='space-y-3 border-t pt-4'>
                <legend className='text-sm font-medium'>
                  音频通过后加测一道题
                </legend>
                <p className='text-xs text-muted-foreground'>
                  降级或受限账号每次恢复都要加测。答错计一次降智信号，超时或响应异常保留原状态。业务请求只做被动检测。
                </p>
                <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                  <div className='space-y-1'>
                    <Label htmlFor='cfg-question-normal'>
                      普通主动探测也加测
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      默认关闭。开启后，未探测账号和单独测试的正常账号，音频通过后会多发一次文本请求。
                    </p>
                  </div>
                  <Switch
                    id='cfg-question-normal'
                    checked={draft.test_question_on_normal}
                    onCheckedChange={(checked) =>
                      setDraft((d) => ({
                        ...d,
                        test_question_on_normal: checked,
                      }))
                    }
                  />
                </div>
                <div className='space-y-3 rounded-lg border px-3 py-2.5'>
                  <div className='flex items-center justify-between gap-3'>
                    <div className='space-y-1'>
                      <Label htmlFor='cfg-question-custom'>
                        用自定义题替换糖果题
                      </Label>
                      <p className='text-xs text-muted-foreground'>
                        {draft.useCustomQuestion
                          ? '恢复与普通加测共用此题。仅发送题干和作答要求。最终答复去掉首尾空白后须与预期答案完全一致，区分大小写和标点。'
                          : '恢复与普通加测均使用内置糖果题，最终答案为 21。'}
                      </p>
                    </div>
                    <Switch
                      id='cfg-question-custom'
                      checked={draft.useCustomQuestion}
                      onCheckedChange={(checked) =>
                        setDraft((d) => ({ ...d, useCustomQuestion: checked }))
                      }
                    />
                  </div>
                  {draft.useCustomQuestion && (
                    <div className='grid gap-3 sm:grid-cols-2'>
                      <div className='space-y-1.5'>
                        <Label htmlFor='cfg-question-name'>题名</Label>
                        <Input
                          id='cfg-question-name'
                          placeholder='例如：叮咚鸡'
                          maxLength={64}
                          value={draft.question.name}
                          onChange={(e) =>
                            setDraft({
                              ...draft,
                              question: {
                                ...draft.question,
                                name: e.target.value,
                              },
                            })
                          }
                        />
                      </div>
                      <div className='space-y-1.5'>
                        <Label htmlFor='cfg-question-answer'>预期答案</Label>
                        <Input
                          id='cfg-question-answer'
                          maxLength={256}
                          value={draft.question.answer}
                          onChange={(e) =>
                            setDraft({
                              ...draft,
                              question: {
                                ...draft.question,
                                answer: e.target.value,
                              },
                            })
                          }
                        />
                      </div>
                      <div className='space-y-1.5 sm:col-span-2'>
                        <Label htmlFor='cfg-question-prompt'>题干</Label>
                        <Textarea
                          id='cfg-question-prompt'
                          maxLength={4000}
                          value={draft.question.prompt}
                          onChange={(e) =>
                            setDraft({
                              ...draft,
                              question: {
                                ...draft.question,
                                prompt: e.target.value,
                              },
                            })
                          }
                        />
                      </div>
                    </div>
                  )}
                </div>
              </fieldset>

              <fieldset className='space-y-3 border-t pt-4'>
                <legend className='sr-only'>被动检测</legend>
                <p aria-hidden='true' className='text-sm font-medium'>
                  被动检测
                </p>
                <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='cfg-passive-detect' className='text-sm'>
                      实时被动流量检测
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      从上游 Codex 响应头 x-codex-safety-buffering-enabled 与
                      response.top_p
                      识别降智信号（仅在插件启用时生效；停用插件后不会标记降级或限制调度）。被动检测正常时清零连续计数，降级或受限账号仍需双测恢复。
                    </p>
                  </div>
                  <Switch
                    id='cfg-passive-detect'
                    checked={draft.passive_detect_enabled}
                    onCheckedChange={(checked) =>
                      setDraft((d) => ({
                        ...d,
                        passive_detect_enabled: checked,
                      }))
                    }
                  />
                </div>
              </fieldset>

              <fieldset className='space-y-3 border-t pt-4'>
                <legend className='sr-only'>处置动作</legend>
                <p aria-hidden='true' className='text-sm font-medium'>
                  处置动作
                </p>
                <div className='grid gap-4 sm:grid-cols-2 lg:grid-cols-3'>
                  <div className='space-y-1.5'>
                    <Label htmlFor='cfg-threshold'>降智信号阈值</Label>
                    <Input
                      id='cfg-threshold'
                      type='number'
                      inputMode='numeric'
                      min={3}
                      max={20}
                      value={draft.degraded_threshold}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          degraded_threshold: e.target.value,
                        }))
                      }
                    />
                    <p className='text-[11px] text-muted-foreground'>
                      3 到 20 次，默认 3
                      次。连续命中达到阈值才判为降级，中途正常一次即清零。
                    </p>
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='cfg-recovery-warmup-concurrency'>
                      恢复预热并发上限
                    </Label>
                    <Input
                      id='cfg-recovery-warmup-concurrency'
                      type='number'
                      inputMode='numeric'
                      min={0}
                      max={64}
                      value={draft.recovery_warmup_concurrency}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          recovery_warmup_concurrency: e.target.value,
                        }))
                      }
                    />
                    <p className='text-[11px] text-muted-foreground'>
                      默认 0 表示关闭。设为 1
                      后，降智恢复的槽位先按较小值限并发，不改写槽位配置。
                    </p>
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='cfg-recovery-warmup-hours'>
                      恢复预热时长（小时）
                    </Label>
                    <Input
                      id='cfg-recovery-warmup-hours'
                      type='number'
                      inputMode='numeric'
                      min={1}
                      max={720}
                      value={draft.recovery_warmup_hours}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          recovery_warmup_hours: e.target.value,
                        }))
                      }
                    />
                    <p className='text-[11px] text-muted-foreground'>
                      1 到 720 小时，默认 24
                      小时。到期自动恢复原并发，预热期内再次降智会清掉窗口。
                    </p>
                  </div>
                </div>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                    <div className='space-y-0.5'>
                      <Label
                        htmlFor='cfg-restrict-degraded'
                        className='text-sm'
                      >
                        达阈值置入受限
                      </Label>
                      <p className='text-xs text-muted-foreground'>
                        暂停文本请求，保留测试和探针。双测通过后自动解除，也可手动恢复。
                      </p>
                    </div>
                    <Switch
                      id='cfg-restrict-degraded'
                      checked={draft.restrict_on_degraded}
                      onCheckedChange={(checked) =>
                        setDraft((d) => ({
                          ...d,
                          restrict_on_degraded: checked,
                        }))
                      }
                    />
                  </div>

                  <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                    <div className='space-y-0.5'>
                      <Label htmlFor='cfg-restrict-images' className='text-sm'>
                        受限期间暂停生图
                      </Label>
                      <p
                        id='cfg-restrict-images-help'
                        className='text-xs text-muted-foreground'
                      >
                        默认允许生图。开启后，受限槽位暂停文本和生图请求，不改总调度开关。恢复后沿用上方的预热设置。
                      </p>
                    </div>
                    <Switch
                      id='cfg-restrict-images'
                      aria-describedby='cfg-restrict-images-help'
                      checked={draft.restrict_images_on_degraded}
                      onCheckedChange={(checked) =>
                        setDraft((d) => ({
                          ...d,
                          restrict_images_on_degraded: checked,
                        }))
                      }
                    />
                  </div>

                  <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                    <div className='space-y-0.5'>
                      <Label htmlFor='cfg-auto-switch' className='text-sm'>
                        达阈值自动切换代理
                      </Label>
                      <p className='text-xs text-muted-foreground'>
                        切至未尝试/负载最低的健康非本地代理并刷新额度，调度权重不变
                      </p>
                    </div>
                    <Switch
                      id='cfg-auto-switch'
                      checked={draft.auto_switch_proxy}
                      onCheckedChange={(checked) =>
                        setDraft((d) => ({ ...d, auto_switch_proxy: checked }))
                      }
                    />
                  </div>
                </div>
                <DegradedProxyPool />
              </fieldset>

              <div className='flex flex-wrap items-center gap-2 pt-2'>
                <Button
                  size='sm'
                  onClick={handleSaveConfig}
                  loading={saveConfigMutation.isPending}
                >
                  <Save className='size-3.5' />
                  保存配置
                </Button>
                <Button
                  size='sm'
                  variant='outline'
                  onClick={handleResetDefaults}
                >
                  <RotateCcw className='size-3.5' />
                  恢复默认值
                </Button>
              </div>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value='audio'>
          <ProbeAudioPanel plugin={plugin} />
        </TabsContent>

        <TabsContent value='runs'>
          <Card>
            <CardHeader className='pb-3'>
              <CardTitle className='text-sm'>最近运行记录</CardTitle>
              <CardDescription>
                保留最近 168 次运行记录（定时、手动批量及单槽探测）。
              </CardDescription>
            </CardHeader>
            <CardContent className='p-0'>
              {plugin.runs.length === 0 ? (
                <div className='px-6 py-8 text-center text-sm text-muted-foreground'>
                  暂无运行记录
                </div>
              ) : (
                <div className='overflow-x-auto'>
                  <Table className='m-cards'>
                    <TableHeader>
                      <TableRow>
                        <TableHead>时间</TableHead>
                        <TableHead>触发方式</TableHead>
                        <TableHead>目标</TableHead>
                        <TableHead>总计</TableHead>
                        <TableHead>正常</TableHead>
                        <TableHead>降智信号</TableHead>
                        <TableHead>瞬时错误</TableHead>
                        <TableHead>探测详情</TableHead>
                        <TableHead>切代理</TableHead>
                        <TableHead>切换详情</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {plugin.runs.map((run: PluginRunRecord) => (
                        <TableRow key={run.id}>
                          <TableCell
                            data-m='head'
                            className='text-xs whitespace-nowrap'
                            title={fmtExpiresAt(run.finished_at)}
                          >
                            {fmtAgo(run.finished_at)}
                          </TableCell>
                          <TableCell data-m='end'>
                            <Badge variant='outline' className='text-[11px]'>
                              {triggerLabel(run.trigger_kind)}
                            </Badge>
                          </TableCell>
                          <TableCell
                            data-m='full'
                            data-label='目标'
                            className='font-mono text-xs'
                          >
                            {run.vm_id || '批量槽位'}
                          </TableCell>
                          <TableCell
                            data-label='总计'
                            className='font-mono text-xs tabular-nums'
                          >
                            {run.total}
                          </TableCell>
                          <TableCell
                            data-label='正常'
                            className='font-mono text-xs text-[color:var(--status-ok)] tabular-nums'
                          >
                            {run.normal_count}
                          </TableCell>
                          <TableCell
                            data-label='降智信号'
                            className='font-mono text-xs text-[color:var(--status-bad)] tabular-nums'
                          >
                            {run.degraded_count}
                          </TableCell>
                          <TableCell
                            data-label='瞬时错误'
                            className='font-mono text-xs text-[color:var(--status-warn)] tabular-nums'
                          >
                            {run.error_count}
                          </TableCell>
                          <TableCell data-label='探测详情' className='text-xs'>
                            {run.summary?.probes?.length ? (
                              <details>
                                <summary className='cursor-pointer'>
                                  查看结果
                                </summary>
                                <ul className='mt-2 max-h-52 max-w-sm space-y-1 overflow-auto break-words whitespace-normal'>
                                  {run.summary.probes.map((probe) => (
                                    <li key={probe.vm_id}>
                                      {probe.vm_id} ·{' '}
                                      {probe.source === 'audio_probe' &&
                                        '音频 '}
                                      {probe.detail}
                                    </li>
                                  ))}
                                </ul>
                              </details>
                            ) : (
                              '—'
                            )}
                          </TableCell>
                          <TableCell
                            data-label='切代理'
                            className='font-mono text-xs tabular-nums'
                          >
                            {run.switched_count}
                          </TableCell>
                          <TableCell
                            data-m='full'
                            data-label='切换详情'
                            className='max-w-[280px] truncate font-mono text-xs text-muted-foreground max-md:max-w-none'
                          >
                            {run.summary?.switched?.length
                              ? run.summary.switched
                                  .map(
                                    (sw) =>
                                      `${sw.vm_id || ''}: ${sw.detail || `${sw.from || ''} -> ${sw.to || ''}`}`
                                  )
                                  .join('; ')
                              : '—'}
                          </TableCell>
                        </TableRow>
                      ))}
                    </TableBody>
                  </Table>
                </div>
              )}
            </CardContent>
          </Card>
        </TabsContent>
      </Tabs>
    </div>
  )
}

export function readInitialPluginId(hash: string, search: string): string {
  const qIdx = hash.indexOf('?')
  if (qIdx >= 0) {
    const fromHash = new URLSearchParams(hash.slice(qIdx + 1))
      .get('plugin')
      ?.trim()
    if (fromHash) return fromHash
  }
  const fromSearch = new URLSearchParams(search).get('plugin')?.trim()
  if (fromSearch) return fromSearch
  return 'openai-degraded'
}

export function PluginsPage() {
  const list = useQuery(pluginsListQueryOptions())
  const [selectedId, setSelectedId] = useState<string>(() => {
    if (typeof window !== 'undefined') {
      return readInitialPluginId(window.location.hash, window.location.search)
    }
    return 'openai-degraded'
  })
  const activeId =
    list.data?.plugins.find((p) => p.id === selectedId)?.id ??
    list.data?.plugins[0]?.id ??
    'openai-degraded'
  const detail = useQuery(pluginDetailQueryOptions(activeId))

  return (
    <PageHeader title={VIEW_TITLES.plugins}>
      <QueryGate
        loading={list.isLoading || (detail.isLoading && !detail.data)}
        error={list.error ?? detail.error}
        onRetry={() => {
          void list.refetch()
          void detail.refetch()
        }}
        skeleton={<PluginsPageSkeleton />}
      >
        <div className='space-y-4'>
          {list.data && list.data.plugins.length > 1 ? (
            <div className='flex flex-wrap gap-2'>
              {list.data.plugins.map((p) => (
                <Button
                  key={p.id}
                  size='sm'
                  variant={p.id === activeId ? 'default' : 'outline'}
                  onClick={() => setSelectedId(p.id)}
                >
                  <Puzzle className='size-3.5' />
                  {p.name}
                </Button>
              ))}
            </div>
          ) : null}

          {detail.data ? (
            isClaudeTranslation(detail.data) ? (
              <ClaudeTranslationPanel plugin={detail.data} />
            ) : isThinkingSignaturePlugin(detail.data) ? (
              <ThinkingSignaturePanel plugin={detail.data} />
            ) : detail.data.id === 'pelican-bicycle' ? (
              <PelicanBicyclePanel plugin={detail.data} />
            ) : detail.data.id === 'dubias-fingerprint' ? (
              <DubiasFingerprintPanel plugin={detail.data} />
            ) : (
              <OpenAiDegradedPanel plugin={detail.data} />
            )
          ) : null}
        </div>
      </QueryGate>
    </PageHeader>
  )
}
