import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type {
  OpenAiDegradedConfig,
  PluginDetail,
  PluginRunRecord,
  PluginSlotState,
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
  Unlock,
} from 'lucide-react'
import { toast } from 'sonner'
import { fmtAgo, fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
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
import { PageHeader } from '@/components/page-header'
import { CardGridSkeleton, SectionSkeleton } from '@/components/page-skeletons'
import { QueryGate } from '@/components/query-gate'
import {
  pluginDetailQueryOptions,
  pluginsListQueryOptions,
  recoverPluginSlot,
  runPlugin,
  updatePlugin,
} from './queries'

function PluginsPageSkeleton() {
  return (
    <div className='space-y-3'>
      <CardGridSkeleton cards={4} className='grid-cols-2 sm:grid-cols-4' />
      <SectionSkeleton rows={4} />
      <SectionSkeleton rows={6} showActions />
    </div>
  )
}

function DegradationStatusPill({ slot }: { slot: PluginSlotState }) {
  if (slot.status === 'degraded') {
    return (
      <span
        data-slot-degradation='degraded'
        className='inline-flex items-center gap-1 rounded-full border border-[color:color-mix(in_oklch,var(--status-bad)_35%,transparent)] bg-[color:var(--status-bad-bg)] px-2 py-0.5 font-mono text-xs font-semibold text-[color:var(--status-bad)]'
      >
        degraded
      </span>
    )
  }
  if (slot.status === 'normal') {
    return (
      <span
        data-slot-degradation='normal'
        className='inline-flex items-center gap-1 rounded-full border border-[color:color-mix(in_oklch,var(--status-ok)_35%,transparent)] bg-[color:var(--status-ok-bg)] px-2 py-0.5 font-mono text-xs font-semibold text-[color:var(--status-ok)]'
      >
        normal
      </span>
    )
  }
  return (
    <span
      data-slot-degradation='unknown'
      className='inline-flex items-center rounded-full border border-border/70 bg-muted/60 px-2 py-0.5 font-mono text-xs text-muted-foreground'
    >
      未探测
    </span>
  )
}

function detectionSourceLabel(source?: string | null): string | null {
  switch (source) {
    case 'passive':
      return '被动流量'
    case 'audio_probe':
      return '音频探针'
    case 'manual_recover':
      return '手动恢复'
    default:
      return source || null
  }
}

function formatSignalChips(slot: PluginSlotState): string[] {
  const sig = slot.last_signals
  if (!sig) return []
  const out: string[] = []
  if (sig.safety_buffering_enabled === true) {
    out.push('safety_buffering=true')
  } else if (sig.safety_buffering_enabled === false) {
    out.push('safety_buffering=false')
  } else if (
    slot.detection_source === 'passive' &&
    'safety_buffering_enabled' in sig
  ) {
    out.push('safety_buffering=缺失')
  }
  if (typeof sig.observed_top_p === 'number') {
    out.push(`top_p=${sig.observed_top_p}`)
  }
  if (sig.transport) {
    out.push(sig.transport)
  }
  return out
}

function triggerLabel(kind: string): string {
  switch (kind) {
    case 'scheduled':
      return '定时'
    case 'manual':
      return '手动全量'
    case 'single':
      return '单槽探测'
    default:
      return kind
  }
}

function formatProxyLabel(slot: PluginSlotState): string {
  if (!slot.proxy_host) return slot.proxy_id || '未绑定'
  const base = slot.proxy_port
    ? `${slot.proxy_host}:${slot.proxy_port}`
    : slot.proxy_host
  return slot.proxy_label ? `${base} (${slot.proxy_label})` : base
}

type ConfigDraft = {
  interval_sec: string
  model: string
  degraded_threshold: string
  max_busy_retries: string
  auto_promote_enabled: boolean
  auto_promote_level: string
  auto_switch_proxy: boolean
  passive_detect_enabled: boolean
  restrict_on_degraded: boolean
}

function configToDraft(cfg: OpenAiDegradedConfig): ConfigDraft {
  return {
    interval_sec: String(cfg.interval_sec),
    model: cfg.model,
    degraded_threshold: String(cfg.degraded_threshold),
    max_busy_retries: String(cfg.max_busy_retries),
    auto_promote_enabled: cfg.auto_promote_enabled,
    auto_promote_level: String(cfg.auto_promote_level),
    auto_switch_proxy: cfg.auto_switch_proxy,
    passive_detect_enabled: cfg.passive_detect_enabled ?? true,
    restrict_on_degraded: cfg.restrict_on_degraded ?? true,
  }
}

function OpenAiDegradedPanel({ plugin }: { plugin: PluginDetail }) {
  const qc = useQueryClient()
  const [draft, setDraft] = useState<ConfigDraft>(() =>
    configToDraft(plugin.config)
  )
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

  const runMutation = useMutation({
    mutationFn: (vmId?: string) => runPlugin(plugin.id, vmId),
    onMutate: (vmId) => {
      setProbingVmId(vmId ?? '__all__')
    },
    onSuccess: (res) => {
      invalidateAll()
      const r = res.run
      toast.success(
        `探测完成：共 ${r.total}，normal ${r.normal_count}，degraded ${r.degraded_count}，错误 ${r.error_count}${r.switched_count > 0 ? `，切代理 ${r.switched_count}` : ''}`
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

  const handleSaveConfig = () => {
    const interval_sec = Number(draft.interval_sec)
    const degraded_threshold = Number(draft.degraded_threshold)
    const max_busy_retries = Number(draft.max_busy_retries)
    const auto_promote_level = Number(draft.auto_promote_level)
    if (
      !Number.isInteger(interval_sec) ||
      interval_sec < 60 ||
      interval_sec > 86400
    ) {
      toast.error('检测间隔必须为 60 到 86400 秒之间的整数')
      return
    }
    if (!draft.model.trim()) {
      toast.error('探测模型不能为空')
      return
    }
    if (
      !Number.isInteger(degraded_threshold) ||
      degraded_threshold < 1 ||
      degraded_threshold > 20
    ) {
      toast.error('连续降级切代理阈值必须为 1 到 20 之间的整数')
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
      !Number.isInteger(auto_promote_level) ||
      auto_promote_level < 1 ||
      auto_promote_level > 10
    ) {
      toast.error('正常提升等级必须为 1 到 10 之间的整数')
      return
    }
    saveConfigMutation.mutate({
      interval_sec,
      model: draft.model.trim(),
      degraded_threshold,
      max_busy_retries,
      auto_promote_enabled: draft.auto_promote_enabled,
      auto_promote_level,
      auto_switch_proxy: draft.auto_switch_proxy,
      passive_detect_enabled: draft.passive_detect_enabled,
      restrict_on_degraded: draft.restrict_on_degraded,
    })
  }

  const handleResetDefaults = () => {
    setDraft(configToDraft(plugin.default_config))
  }

  const isBusy = plugin.running || runMutation.isPending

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
              {plugin.config.passive_detect_enabled ? (
                <Badge className='bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'>
                  实时被动检测已开
                </Badge>
              ) : null}
              {plugin.running ? (
                <Badge className='bg-amber-500/15 text-amber-600 dark:text-amber-300'>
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
                {plugin.enabled ? '已启用定时探针' : '定时探针已停用'}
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
              disabled={isBusy}
            >
              <Play className='size-3.5' />
              {probingVmId === '__all__' ? '探测中...' : '立即运行'}
            </Button>
            <Button size='sm' variant='outline' onClick={invalidateAll}>
              <RefreshCw className='size-3.5' />
              刷新
            </Button>
          </div>
        </CardHeader>

        <CardContent>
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
                normal
              </div>
              <div className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-ok)] tabular-nums'>
                {plugin.stats.normal}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <AlertTriangle className='size-3.5 text-[color:var(--status-bad)]' />
                degraded
              </div>
              <div className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-bad)] tabular-nums'>
                {plugin.stats.degraded}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <ShieldAlert className='size-3.5 text-[color:var(--status-warn)]' />
                受限槽位
              </div>
              <div className='mt-1 font-mono text-lg font-semibold text-[color:var(--status-warn)] tabular-nums'>
                {plugin.stats.restricted ?? 0}
              </div>
            </div>

            <div className='rounded-lg border px-3 py-2'>
              <div className='text-xs text-muted-foreground'>
                未探测 / 瞬时错误
              </div>
              <div className='mt-1 font-mono text-lg font-semibold tabular-nums'>
                {plugin.stats.unknown}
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
                上次全量运行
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
          <TabsTrigger value='runs'>
            运行历史 ({plugin.runs.length})
          </TabsTrigger>
        </TabsList>

        <TabsContent value='slots'>
          <Card>
            <CardHeader className='pb-3'>
              <CardTitle className='text-sm'>OpenAI / Codex 槽位状态</CardTitle>
              <CardDescription>
                结合上游实时流量指纹（x-codex-safety-buffering / top_p）与静音
                0.1s 16kHz WAV 音频探针识别降级；连续达阈值置入受限状态后，常规
                API Key 自动跳过，测试与生图密钥不受影响，可随时手动恢复。
              </CardDescription>
            </CardHeader>
            <CardContent className='p-0'>
              {plugin.slots.length === 0 ? (
                <div className='px-6 py-8 text-center text-sm text-muted-foreground'>
                  当前没有 OpenAI / Codex 槽位
                </div>
              ) : (
                <div className='overflow-x-auto'>
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>槽位</TableHead>
                        <TableHead>代理</TableHead>
                        <TableHead>调度等级</TableHead>
                        <TableHead>降级状态</TableHead>
                        <TableHead>连续降级</TableHead>
                        <TableHead>最近探测详情 / 瞬时错误</TableHead>
                        <TableHead>最近动作</TableHead>
                        <TableHead>探测时间</TableHead>
                        <TableHead className='text-right'>操作</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {plugin.slots.map((slot) => (
                        <TableRow key={slot.vm_id}>
                          <TableCell>
                            <div className='flex flex-col'>
                              <Link
                                to='/vm/$id'
                                params={{ id: slot.vm_id }}
                                className='font-mono text-xs font-medium text-primary hover:underline'
                              >
                                {slot.vm_id}
                                {slot.vm_name && slot.vm_name !== slot.vm_id
                                  ? ` (${slot.vm_name})`
                                  : ''}
                              </Link>
                              <span className='text-[11px] text-muted-foreground'>
                                {slot.email || '-'} ·{' '}
                                {slot.vm_status === 'running'
                                  ? '运行'
                                  : slot.vm_status}
                              </span>
                            </div>
                          </TableCell>
                          <TableCell className='font-mono text-xs'>
                            {formatProxyLabel(slot)}
                          </TableCell>
                          <TableCell className='font-mono text-xs'>
                            {slot.schedule_level != null
                              ? `L${slot.schedule_level} (手)`
                              : 'auto'}
                          </TableCell>
                          <TableCell>
                            <div className='flex flex-wrap items-center gap-1'>
                              <DegradationStatusPill slot={slot} />
                              {slot.restricted ? (
                                <span
                                  data-slot-restricted='true'
                                  className='inline-flex items-center rounded-full border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300'
                                >
                                  受限(待恢复)
                                </span>
                              ) : null}
                            </div>
                          </TableCell>
                          <TableCell className='font-mono text-xs tabular-nums'>
                            <span
                              className={cn(
                                slot.consecutive_degraded > 0 &&
                                  'font-semibold text-[color:var(--status-bad)]'
                              )}
                            >
                              {slot.consecutive_degraded}/
                              {plugin.config.degraded_threshold}
                            </span>
                          </TableCell>
                          <TableCell className='max-w-[280px]'>
                            <div className='space-y-1 text-xs'>
                              <div className='flex flex-wrap items-center gap-1'>
                                {detectionSourceLabel(slot.detection_source) ? (
                                  <Badge
                                    variant='outline'
                                    className='h-4 px-1.5 text-[10px]'
                                  >
                                    {detectionSourceLabel(
                                      slot.detection_source
                                    )}
                                  </Badge>
                                ) : null}
                                {formatSignalChips(slot).map((chip) => (
                                  <span
                                    key={chip}
                                    className='rounded bg-muted px-1 py-0.5 font-mono text-[10px] text-muted-foreground'
                                  >
                                    {chip}
                                  </span>
                                ))}
                              </div>
                              <div
                                className='truncate font-mono'
                                title={slot.last_probe_detail || undefined}
                              >
                                {slot.last_probe_detail || '-'}
                              </div>
                              {slot.last_error ? (
                                <div
                                  className='truncate font-mono text-[11px] text-[color:var(--status-warn)]'
                                  title={slot.last_error}
                                >
                                  错误: {slot.last_error}
                                </div>
                              ) : null}
                            </div>
                          </TableCell>
                          <TableCell className='max-w-[220px] truncate font-mono text-xs text-muted-foreground'>
                            <span title={slot.last_action || undefined}>
                              {slot.last_action || '-'}
                            </span>
                          </TableCell>
                          <TableCell
                            className='text-xs text-muted-foreground'
                            title={
                              slot.last_probe_at
                                ? fmtExpiresAt(slot.last_probe_at)
                                : undefined
                            }
                          >
                            {slot.last_probe_at
                              ? fmtAgo(slot.last_probe_at)
                              : '—'}
                          </TableCell>
                          <TableCell className='text-right'>
                            <div className='flex justify-end gap-1.5'>
                              {slot.restricted ||
                              slot.status === 'degraded' ||
                              slot.consecutive_degraded > 0 ? (
                                <Button
                                  size='sm'
                                  variant='secondary'
                                  className='h-7 px-2 text-xs'
                                  disabled={recoveringVmId === slot.vm_id}
                                  onClick={() =>
                                    recoverMutation.mutate(slot.vm_id)
                                  }
                                >
                                  <Unlock className='size-3' />
                                  {recoveringVmId === slot.vm_id
                                    ? '恢复中'
                                    : '手动恢复'}
                                </Button>
                              ) : null}
                              <Button
                                size='sm'
                                variant='outline'
                                className='h-7 px-2 text-xs'
                                disabled={isBusy}
                                onClick={() => runMutation.mutate(slot.vm_id)}
                              >
                                <Play className='size-3' />
                                {probingVmId === slot.vm_id ? '探测中' : '探测'}
                              </Button>
                            </div>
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

        <TabsContent value='config'>
          <Card>
            <CardHeader>
              <CardTitle className='text-sm'>探针与自动处置参数</CardTitle>
              <CardDescription>
                默认参数与定时脚本保持一致：每小时探测{' '}
                <code>gpt-6.3-astra</code>，连续 3
                次降级自动切换健康非本地代理并恢复 auto 等级。
              </CardDescription>
            </CardHeader>
            <CardContent className='space-y-4'>
              <div className='grid gap-4 sm:grid-cols-2 lg:grid-cols-3'>
                <div className='space-y-1.5'>
                  <Label htmlFor='cfg-interval'>检测间隔（秒）</Label>
                  <Input
                    id='cfg-interval'
                    type='number'
                    min={60}
                    max={86400}
                    value={draft.interval_sec}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, interval_sec: e.target.value }))
                    }
                  />
                  <p className='text-[11px] text-muted-foreground'>
                    默认 3600 秒（1 小时），范围 60–86400
                  </p>
                </div>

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
                    默认 gpt-6.3-astra（发送 0.1s 静音 WAV + Reply OK）
                  </p>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='cfg-threshold'>连续降级处置阈值</Label>
                  <Input
                    id='cfg-threshold'
                    type='number'
                    min={1}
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
                    默认 3 次连续降级后置入受限状态（及可选自动切代理）
                  </p>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='cfg-retries'>瞬时繁忙最大重试次数</Label>
                  <Input
                    id='cfg-retries'
                    type='number'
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
                    默认 2 次（429/502/503/504/node_busy/超时退避重试）
                  </p>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='cfg-promote-level'>正常自动提升等级</Label>
                  <Input
                    id='cfg-promote-level'
                    type='number'
                    min={1}
                    max={10}
                    value={draft.auto_promote_level}
                    disabled={!draft.auto_promote_enabled}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        auto_promote_level: e.target.value,
                      }))
                    }
                  />
                  <p className='text-[11px] text-muted-foreground'>
                    默认 10（探测正常时设置为手动等级 10）
                  </p>
                </div>
              </div>

              <div className='grid gap-3 border-t pt-4 sm:grid-cols-2'>
                <div className='flex items-center justify-between rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='cfg-passive-detect' className='text-sm'>
                      实时被动流量检测
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      从上游 Codex 响应头 x-codex-safety-buffering-enabled 与
                      response.top_p 实时识别降级；sol 仅判响应头、luna
                      直调不误判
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

                <div className='flex items-center justify-between rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='cfg-restrict-degraded' className='text-sm'>
                      连续降级置入受限状态
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      达阈值后置为受限（常规 API Key
                      跳过直至手动恢复；测试/探针及绑定生图密钥仍可调用）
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

                <div className='flex items-center justify-between rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='cfg-auto-promote' className='text-sm'>
                      正常自动提升调度等级
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      探针返回 200/response.completed 时自动将槽位
                      schedule_level 设为目标等级
                    </p>
                  </div>
                  <Switch
                    id='cfg-auto-promote'
                    checked={draft.auto_promote_enabled}
                    onCheckedChange={(checked) =>
                      setDraft((d) => ({ ...d, auto_promote_enabled: checked }))
                    }
                  />
                </div>

                <div className='flex items-center justify-between rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='cfg-auto-switch' className='text-sm'>
                      连续降级自动切换代理
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      达到连续降级阈值时自动切至未尝试/负载最低的健康非本地代理，重置等级为
                      auto 并刷新额度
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

              <div className='flex flex-wrap items-center gap-2 pt-2'>
                <Button
                  size='sm'
                  onClick={handleSaveConfig}
                  disabled={saveConfigMutation.isPending}
                >
                  <Save className='size-3.5' />
                  {saveConfigMutation.isPending ? '保存中...' : '保存配置'}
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

        <TabsContent value='runs'>
          <Card>
            <CardHeader className='pb-3'>
              <CardTitle className='text-sm'>最近运行记录</CardTitle>
              <CardDescription>
                保留最近 168 次运行记录（定时、手动全量及单槽探测）。
              </CardDescription>
            </CardHeader>
            <CardContent className='p-0'>
              {plugin.runs.length === 0 ? (
                <div className='px-6 py-8 text-center text-sm text-muted-foreground'>
                  暂无运行记录
                </div>
              ) : (
                <div className='overflow-x-auto'>
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>时间</TableHead>
                        <TableHead>触发方式</TableHead>
                        <TableHead>目标</TableHead>
                        <TableHead>总计</TableHead>
                        <TableHead>normal</TableHead>
                        <TableHead>degraded</TableHead>
                        <TableHead>瞬时错误</TableHead>
                        <TableHead>切代理</TableHead>
                        <TableHead>切换详情</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {plugin.runs.map((run: PluginRunRecord) => (
                        <TableRow key={run.id}>
                          <TableCell
                            className='text-xs whitespace-nowrap'
                            title={fmtExpiresAt(run.finished_at)}
                          >
                            {fmtAgo(run.finished_at)}
                          </TableCell>
                          <TableCell>
                            <Badge variant='outline' className='text-[11px]'>
                              {triggerLabel(run.trigger_kind)}
                            </Badge>
                          </TableCell>
                          <TableCell className='font-mono text-xs'>
                            {run.vm_id || '全部运行中 OpenAI 槽'}
                          </TableCell>
                          <TableCell className='font-mono text-xs tabular-nums'>
                            {run.total}
                          </TableCell>
                          <TableCell className='font-mono text-xs text-[color:var(--status-ok)] tabular-nums'>
                            {run.normal_count}
                          </TableCell>
                          <TableCell className='font-mono text-xs text-[color:var(--status-bad)] tabular-nums'>
                            {run.degraded_count}
                          </TableCell>
                          <TableCell className='font-mono text-xs text-[color:var(--status-warn)] tabular-nums'>
                            {run.error_count}
                          </TableCell>
                          <TableCell className='font-mono text-xs tabular-nums'>
                            {run.switched_count}
                          </TableCell>
                          <TableCell className='max-w-[280px] truncate font-mono text-xs text-muted-foreground'>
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

export function PluginsPage() {
  const list = useQuery(pluginsListQueryOptions())
  const [selectedId, setSelectedId] = useState<string>('openai-degraded')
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

          {detail.data ? <OpenAiDegradedPanel plugin={detail.data} /> : null}
        </div>
      </QueryGate>
    </PageHeader>
  )
}
