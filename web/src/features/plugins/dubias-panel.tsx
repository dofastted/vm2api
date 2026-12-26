import { useEffect, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type {
  DubiasFingerprintConfig,
  PluginDetail,
  PluginRunRecord,
  PluginSlotState,
} from '@/types/panel-plugins'
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  Clock,
  Copy,
  Fingerprint,
  LayoutGrid,
  List,
  Play,
  RefreshCw,
  RotateCcw,
  Save,
  Server,
  ShieldAlert,
  Sparkles,
  ThumbsDown,
  ThumbsUp,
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
import { Ranking } from '@/features/vm/fingerprint/ranking'
import {
  maxChars,
  sampleProblem,
  sampleStatus,
} from '@/features/vm/fingerprint/samples'
import { useScorer } from '@/features/vm/fingerprint/use-scorer'
import { generateChallenges } from '../../../vendor/dubias/challenge-browser.js'
import type { Challenge, Output } from '../../../vendor/dubias/types'
import {
  runDubiasPlugin,
  setDubiasManualVerdict,
  updatePlugin,
} from './queries'

type DubiasFilter =
  'all' | 'match' | 'mismatch' | 'suspected' | 'restricted' | 'pending'

type DubiasViewMode = 'matrix' | 'table'

type DubiasConfigDraft = {
  interval_sec: string
  model: string
  min_confidence_pct: string
  concurrency: string
  sync_manual_suspect: boolean
}

const INTERVAL_PRESETS = [
  { sec: 21_600, label: '6 小时' },
  { sec: 43_200, label: '12 小时' },
  { sec: 86_400, label: '24 小时' },
]

function configOf(plugin: PluginDetail): DubiasFingerprintConfig {
  const raw = plugin.config as unknown as Partial<DubiasFingerprintConfig>
  return {
    interval_sec: raw.interval_sec ?? 21_600,
    model: raw.model || 'gpt-6.3-astra',
    min_confidence: raw.min_confidence ?? 0.95,
    concurrency: raw.concurrency ?? 2,
    sync_manual_suspect: raw.sync_manual_suspect ?? true,
  }
}

function toDraft(cfg: DubiasFingerprintConfig): DubiasConfigDraft {
  return {
    interval_sec: String(cfg.interval_sec),
    model: cfg.model,
    min_confidence_pct: String(Math.round(cfg.min_confidence * 100)),
    concurrency: String(cfg.concurrency),
    sync_manual_suspect: cfg.sync_manual_suspect,
  }
}

function fmtPct(p?: number | null): string {
  if (typeof p !== 'number' || !Number.isFinite(p)) return '—'
  return p > 0.999 ? '>99.9%' : `${(p * 100).toFixed(1)}%`
}

function extractDubias(slot: PluginSlotState, fallbackModel: string) {
  const sig = slot.last_signals
  const topModel =
    (typeof sig?.top_model === 'string' && sig.top_model) ||
    (typeof sig?.prediction === 'string' && sig.prediction) ||
    null
  const topName =
    (typeof sig?.top_display_name === 'string' && sig.top_display_name) ||
    (typeof sig?.display_name === 'string' && sig.display_name) ||
    topModel
  const topProb =
    typeof sig?.top_probability === 'number'
      ? sig.top_probability
      : typeof sig?.confidence === 'number'
        ? sig.confidence
        : null
  const targetModel =
    (typeof sig?.target_model === 'string' && sig.target_model) ||
    slot.last_model ||
    fallbackModel
  const targetRank =
    typeof sig?.target_rank === 'number' ? sig.target_rank : null
  const targetProb =
    typeof sig?.target_probability === 'number' ? sig.target_probability : null
  const valid = typeof sig?.valid === 'number' ? sig.valid : null
  const code = typeof sig?.code === 'string' ? sig.code : null
  const reported =
    typeof sig?.reported_model === 'string' && sig.reported_model
      ? sig.reported_model
      : null
  const inherited = sig?.inherited_from === 'openai-degraded'
  const manual = sig?.manual_verdict ?? null
  return {
    hasRanking: Boolean(topName && topProb !== null),
    topModel,
    topName,
    topProb,
    topPct: fmtPct(topProb),
    targetModel,
    targetRank,
    targetProb,
    targetPct: fmtPct(targetProb),
    valid,
    code,
    reported,
    inherited,
    manual,
  }
}

function OfflinePasteScorer({ model }: { model: string }) {
  const [entries, setEntries] = useState<Array<Challenge & Output>>(() =>
    generateChallenges().map((c) => ({ ...c, text: '' }))
  )
  const [copied, setCopied] = useState('')
  const { score, reset, result, scoring, failure } = useScorer()
  const problem = sampleProblem(entries)
  const used = entries.filter((e) => sampleStatus(e).accepted).length

  function edit(id: string, change: Partial<Output>) {
    reset()
    setEntries((items) =>
      items.map((x) => (x.id === id ? { ...x, ...change } : x))
    )
  }

  function resetRound() {
    reset()
    setEntries(generateChallenges().map((c) => ({ ...c, text: '' })))
    setCopied('')
  }

  async function copyPrompt(entry: Challenge & Output) {
    try {
      await navigator.clipboard.writeText(entry.prompt)
      setCopied(entry.id)
    } catch {
      toast.error('无法自动复制，请手动复制题目')
    }
  }

  return (
    <Card className='border-dashed'>
      <CardHeader className='flex flex-row items-center justify-between gap-2 pb-3'>
        <div>
          <CardTitle className='text-sm'>离线粘贴数字评分（零额度）</CardTitle>
          <CardDescription className='text-xs'>
            在当前浏览器通过本地参考库计算 89
            模型后验概率，不发送任何请求、不改变账号限制。
          </CardDescription>
        </div>
        <Button size='sm' variant='ghost' onClick={resetRound}>
          <RotateCcw className='size-3.5' />
          换一组题目
        </Button>
      </CardHeader>
      <CardContent className='space-y-3'>
        <div className='grid gap-3 md:grid-cols-3'>
          {entries.map((entry, idx) => {
            const stat = sampleStatus(entry)
            return (
              <div
                key={entry.id}
                className='space-y-1.5 rounded-lg border p-2.5 text-xs'
              >
                <div className='flex items-center justify-between gap-2'>
                  <span className='font-medium'>
                    第 {idx + 1} 组（{entry.expected_count} 个）
                  </span>
                  <Button
                    size='sm'
                    variant='ghost'
                    className='h-6 px-1.5 text-[11px]'
                    onClick={() => void copyPrompt(entry)}
                  >
                    {copied === entry.id ? (
                      <Check className='size-3' />
                    ) : (
                      <Copy className='size-3' />
                    )}
                    {copied === entry.id ? '已复制' : '复制'}
                  </Button>
                </div>
                <Textarea
                  className='field-sizing-fixed h-20 min-h-16 resize-y overflow-y-auto font-mono text-xs'
                  placeholder='粘贴模型输出的数字'
                  value={entry.text}
                  autoComplete='off'
                  spellCheck={false}
                  onChange={(e) => edit(entry.id, { text: e.target.value })}
                />
                <div
                  className={
                    stat.accepted
                      ? 'text-emerald-700 dark:text-emerald-400'
                      : 'text-muted-foreground'
                  }
                >
                  {entry.text.length > maxChars
                    ? '单条回答过长'
                    : (entry.text ? `识别 ${stat.count} 个 · ` : '') +
                      (stat.accepted ? '有效' : `至少 ${stat.minimum} 个`)}
                </div>
              </div>
            )
          })}
        </div>
        {failure || (problem && used > 0) ? (
          <p role='alert' className='text-xs text-destructive'>
            {failure || problem}
          </p>
        ) : null}
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            size='sm'
            disabled={!!problem}
            loading={scoring}
            onClick={() =>
              score(
                entries
                  .filter((e) => sampleStatus(e).accepted)
                  .map(({ text, expected_count }) => ({
                    text,
                    expected_count,
                  }))
              )
            }
          >
            本地评分 · {used}/3
          </Button>
          <span className='text-xs text-muted-foreground'>
            {used === 3 ? '可计算完整置信度' : '1–2 组显示排名，3 组显示置信度'}
          </span>
        </div>
        {result ? (
          <Ranking result={result} model={model} online={false} />
        ) : null}
      </CardContent>
    </Card>
  )
}

function failureReasonText(
  slot: PluginSlotState,
  info: ReturnType<typeof extractDubias>
): string {
  const detail = slot.last_probe_detail || slot.last_error
  if (detail && detail.trim()) return detail.trim()
  if (info.code === 'quota_exhausted')
    return '5h/7d 额度已用尽（100%），暂不可采样'
  if (info.code === 'cooldown') return '槽位处于冷却期，暂不可采样'
  if (info.code === 'timeout')
    return '单次采样超时（流空闲超过 75 秒或总耗时超 360 秒）'
  if (info.code === 'output_overflow') return '模型输出失控超长（已自动中止）'
  if (info.code === 'busy') return '槽位忙碌或暂不可用'
  if (info.code && info.code !== 'scorer_unavailable')
    return `未完成排名（${info.code}）`
  return '尚未采集 3 组指纹样本'
}

function TopModelCallout({
  slot,
  info,
  minConfidence,
}: {
  slot: PluginSlotState
  info: ReturnType<typeof extractDubias>
  minConfidence: number
}) {
  if (!info.hasRanking) {
    return (
      <div className='rounded-lg border border-dashed bg-muted/30 px-3 py-2.5 text-xs text-muted-foreground'>
        {failureReasonText(slot, info)}
      </div>
    )
  }
  const isHigh = (info.topProb ?? 0) >= minConfidence
  const isMatch = isHigh && info.topModel === info.targetModel
  const isMismatch = isHigh && info.topModel !== info.targetModel
  return (
    <div
      data-dubias-top-model={info.topModel ?? ''}
      className={cn(
        'rounded-lg border px-3 py-2',
        isMatch
          ? 'border-emerald-500/40 bg-emerald-500/10'
          : isMismatch
            ? 'border-rose-500/40 bg-rose-500/10'
            : 'border-sky-500/35 bg-sky-500/10'
      )}
    >
      <div className='flex items-center justify-between gap-2 text-[10px] text-muted-foreground'>
        <span>最高概率模型</span>
        <span className='font-medium'>
          {isMatch
            ? '指纹匹配'
            : isMismatch
              ? '指纹偏离'
              : `低置信度 (<${Math.round(minConfidence * 100)}%)`}
        </span>
      </div>
      <div className='mt-0.5 flex items-baseline justify-between gap-2'>
        <span
          className='min-w-0 truncate font-mono text-sm font-semibold'
          title={info.topName ?? undefined}
        >
          {info.topName}
        </span>
        <span className='shrink-0 font-mono text-base font-bold tabular-nums'>
          {info.topPct}
        </span>
      </div>
      <div className='mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums'>
        <span>
          请求 {info.targetModel}:{' '}
          {info.targetRank != null ? `第 ${info.targetRank}/89 名` : '—'}
          {info.targetProb != null ? ` (${info.targetPct})` : ''}
        </span>
        {info.valid != null ? <span>· {info.valid}/3 有效</span> : null}
        {info.inherited ? (
          <span className='text-[10px] opacity-80'>· 来自按需复核</span>
        ) : null}
      </div>
    </div>
  )
}

export function DubiasFingerprintPanel({ plugin }: { plugin: PluginDetail }) {
  const qc = useQueryClient()
  const now = useNow(30_000)
  const cfg = configOf(plugin)
  const [draft, setDraft] = useState<DubiasConfigDraft>(() => toDraft(cfg))
  const [filter, setFilter] = useState<DubiasFilter>('all')
  const [viewMode, setViewMode] = useState<DubiasViewMode>('matrix')
  const [showOffline, setShowOffline] = useState(false)
  const [runningVm, setRunningVm] = useState<string | null>(null)
  const [verdictVm, setVerdictVm] = useState<string | null>(null)

  useEffect(() => {
    setDraft(toDraft(configOf(plugin)))
  }, [plugin.config])

  useEffect(() => {
    if (!plugin.running) return
    const timer = window.setInterval(() => {
      void qc.invalidateQueries({
        queryKey: ['panel', 'plugins', plugin.id, 50],
      })
    }, 4_000)
    return () => window.clearInterval(timer)
  }, [plugin.running, plugin.id, qc])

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
      toast.success(
        updated.enabled ? 'Dubias 定时巡检已开启' : 'Dubias 定时巡检已关闭'
      )
    },
    onError: (err: Error) => toast.error(err.message || '切换开关失败'),
  })

  const saveConfigMutation = useMutation({
    mutationFn: (patch: Partial<DubiasFingerprintConfig>) =>
      updatePlugin(plugin.id, {
        config: patch as unknown as Record<string, unknown>,
      }),
    onSuccess: (updated) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success('Dubias 配置已保存')
    },
    onError: (err: Error) => toast.error(err.message || '保存配置失败'),
  })

  const runMutation = useMutation({
    mutationFn: ({
      vmId,
      onlyUntested,
    }: {
      vmId?: string
      onlyUntested?: boolean
    }) => runDubiasPlugin(vmId, onlyUntested),
    onMutate: ({ vmId, onlyUntested }) =>
      setRunningVm(vmId ?? (onlyUntested ? '__untested__' : '__all__')),
    onSuccess: (res) => {
      invalidateAll()
      if (res.started || res.async) {
        toast.success(
          `已启动后台批量指纹检测（共 ${res.total ?? 0} 个槽位，并发 ${res.concurrency ?? 2}），卡片将自动刷新结果`
        )
        return
      }
      const total = res.run?.total ?? res.results.length
      toast.success(
        `指纹检测完成：${total} 槽 · 匹配 ${res.run?.normal_count ?? 0} / 偏离 ${res.run?.degraded_count ?? 0} / 错误 ${res.run?.error_count ?? 0}`
      )
    },
    onError: (err: Error) => toast.error(err.message || '发起指纹检测失败'),
    onSettled: () => setRunningVm(null),
  })

  const verdictMutation = useMutation({
    mutationFn: ({
      vmId,
      verdict,
    }: {
      vmId: string
      verdict: 'normal' | 'degraded' | 'clear'
    }) => setDubiasManualVerdict(vmId, verdict, true),
    onMutate: ({ vmId }) => setVerdictVm(vmId),
    onSuccess: (updated, vars) => {
      qc.setQueryData(['panel', 'plugins', plugin.id, 50], updated)
      invalidateAll()
      toast.success(
        vars.verdict === 'normal'
          ? `已将 ${vars.vmId} 标为正常并解除限制`
          : vars.verdict === 'degraded'
            ? `已将 ${vars.vmId} 标为降智并同步受限`
            : `已清除 ${vars.vmId} 的人工标记`
      )
    },
    onError: (err: Error) => toast.error(err.message || '更新人工判定失败'),
    onSettled: () => setVerdictVm(null),
  })

  const handleSaveConfig = () => {
    const interval_sec = Number(draft.interval_sec)
    const pct = Number(draft.min_confidence_pct)
    const concurrency = Number(draft.concurrency)
    if (!draft.model.trim()) {
      toast.error('目标模型不能为空')
      return
    }
    if (
      !Number.isInteger(interval_sec) ||
      interval_sec < 1800 ||
      interval_sec > 7 * 86_400
    ) {
      toast.error('巡检间隔应为 1800 到 604800 秒')
      return
    }
    if (!Number.isFinite(pct) || pct < 50 || pct > 99) {
      toast.error('置信度阈值应为 50% 到 99%')
      return
    }
    if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 4) {
      toast.error('并发数应为 1 到 4')
      return
    }
    saveConfigMutation.mutate({
      interval_sec,
      model: draft.model.trim(),
      min_confidence: pct / 100,
      concurrency,
      sync_manual_suspect: draft.sync_manual_suspect,
    })
  }

  const enriched = plugin.slots.map((slot) => ({
    slot,
    info: extractDubias(slot, cfg.model),
  }))

  const counts = {
    all: enriched.length,
    match: 0,
    mismatch: 0,
    suspected: 0,
    restricted: 0,
    pending: 0,
  }
  for (const { slot, info } of enriched) {
    if (slot.restricted) counts.restricted += 1
    if (slot.restricted && slot.suspected_recovered) counts.suspected += 1
    if (info.code === 'match') counts.match += 1
    else if (info.code === 'mismatch') counts.mismatch += 1
    else counts.pending += 1
  }

  const visible = enriched.filter(({ slot, info }) => {
    switch (filter) {
      case 'match':
        return info.code === 'match'
      case 'mismatch':
        return info.code === 'mismatch'
      case 'suspected':
        return Boolean(slot.restricted && slot.suspected_recovered)
      case 'restricted':
        return Boolean(slot.restricted)
      case 'pending':
        return info.code !== 'match' && info.code !== 'mismatch'
      default:
        return true
    }
  })

  const isBusy = plugin.running || runMutation.isPending

  return (
    <div className='space-y-4'>
      <Card>
        <CardHeader className='flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1'>
            <div className='flex flex-wrap items-center gap-2'>
              <Fingerprint className='size-4 text-primary' />
              <CardTitle className='text-base'>{plugin.name}</CardTitle>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {plugin.id}
              </Badge>
              <Badge variant='secondary' className='font-mono text-[11px]'>
                v{plugin.version}
              </Badge>
              {plugin.running ? (
                <Badge className='bg-amber-500/15 text-amber-700 dark:text-amber-300'>
                  检测中
                </Badge>
              ) : null}
            </div>
            <CardDescription>{plugin.description}</CardDescription>
          </div>

          <div className='flex flex-wrap items-center gap-2'>
            <div className='flex items-center gap-2 rounded-md border px-3 py-1.5'>
              <Label
                htmlFor='dubias-enabled-switch'
                className='cursor-pointer text-xs text-muted-foreground'
              >
                {plugin.enabled ? '定时巡检已开' : '定时巡检已关'}
              </Label>
              <Switch
                id='dubias-enabled-switch'
                checked={plugin.enabled}
                disabled={toggleMutation.isPending}
                onCheckedChange={(checked) => toggleMutation.mutate(checked)}
              />
            </div>
            <Button
              size='sm'
              variant='outline'
              disabled={isBusy}
              loading={runningVm === '__untested__'}
              onClick={() => runMutation.mutate({ onlyUntested: true })}
            >
              <Play className='size-3.5' />
              检测未测槽位
            </Button>
            <Button
              size='sm'
              disabled={isBusy}
              loading={runningVm === '__all__'}
              onClick={() => runMutation.mutate({})}
            >
              <Play className='size-3.5' />
              全量检测
            </Button>
            <Button
              size='sm'
              variant={showOffline ? 'secondary' : 'outline'}
              onClick={() => setShowOffline((v) => !v)}
            >
              离线粘贴评分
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
                  /{plugin.stats.total_slots} 运行
                </span>
              </div>
            </div>
            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <CheckCircle2 className='size-3.5 text-emerald-600' />
                指纹匹配
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold text-emerald-700 tabular-nums dark:text-emerald-300'
                data-dubias-stat='match'
              >
                {counts.match}
              </div>
            </div>
            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <AlertTriangle className='size-3.5 text-rose-600' />
                指纹偏离
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold text-rose-700 tabular-nums dark:text-rose-300'
                data-dubias-stat='mismatch'
              >
                {counts.mismatch}
              </div>
            </div>
            <div className='rounded-lg border px-3 py-2'>
              <div className='text-xs text-muted-foreground'>低置信 / 未测</div>
              <div
                className='mt-1 font-mono text-lg font-semibold tabular-nums'
                data-dubias-stat='pending'
              >
                {counts.pending}
              </div>
            </div>
            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <Sparkles className='size-3.5 text-emerald-600' />
                受限 / 疑似恢复
              </div>
              <div
                className='mt-1 font-mono text-lg font-semibold tabular-nums'
                data-dubias-stat='suspected'
              >
                {counts.restricted}
                <span className='ml-1 text-xs font-medium text-emerald-700 dark:text-emerald-300'>
                  ({counts.suspected} 疑似恢复)
                </span>
              </div>
            </div>
            <div className='rounded-lg border px-3 py-2'>
              <div className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <Clock className='size-3.5' />
                最近检测
              </div>
              <div className='mt-1 truncate text-sm font-medium'>
                {plugin.last_run_at
                  ? fmtAgo(plugin.last_run_at, now)
                  : '尚未运行'}
              </div>
              {plugin.enabled && plugin.next_scheduled_run_at ? (
                <div className='truncate text-[11px] text-muted-foreground'>
                  下次 {fmtIn(plugin.next_scheduled_run_at, now)}
                </div>
              ) : null}
            </div>
          </div>
        </CardContent>
      </Card>

      {showOffline ? <OfflinePasteScorer model={cfg.model} /> : null}

      <Tabs defaultValue='slots' className='space-y-3'>
        <TabsList>
          <TabsTrigger value='slots'>
            槽位指纹结果 ({plugin.slots.length})
          </TabsTrigger>
          <TabsTrigger value='config'>插件配置</TabsTrigger>
          <TabsTrigger value='runs'>
            运行历史 ({plugin.runs.length})
          </TabsTrigger>
        </TabsList>

        <TabsContent value='slots' className='space-y-3'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div
              role='group'
              aria-label='按指纹结果筛选槽位'
              className='flex flex-wrap gap-1'
            >
              {(
                [
                  ['all', '全部'],
                  ['match', '指纹匹配'],
                  ['mismatch', '指纹偏离'],
                  ['suspected', '疑似恢复'],
                  ['restricted', '当前受限'],
                  ['pending', '低置信 / 未测'],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  type='button'
                  aria-pressed={filter === id}
                  onClick={() => setFilter(id)}
                  className={cn(
                    'inline-flex h-8 items-center gap-1.5 rounded-md border px-2.5 text-xs transition-colors',
                    filter === id
                      ? 'border-select-border bg-select-surface font-medium text-select-fg'
                      : 'border-transparent text-muted-foreground hover:bg-accent/60'
                  )}
                >
                  {label}
                  <span className='tabular-nums'>{counts[id]}</span>
                </button>
              ))}
            </div>
            <div className='flex items-center gap-1 rounded-md border p-0.5'>
              <Button
                size='sm'
                variant={viewMode === 'matrix' ? 'secondary' : 'ghost'}
                className='h-7 px-2 text-xs'
                onClick={() => setViewMode('matrix')}
              >
                <LayoutGrid className='size-3.5' />
                卡片
              </Button>
              <Button
                size='sm'
                variant={viewMode === 'table' ? 'secondary' : 'ghost'}
                className='h-7 px-2 text-xs'
                onClick={() => setViewMode('table')}
              >
                <List className='size-3.5' />
                列表
              </Button>
            </div>
          </div>

          {viewMode === 'matrix' ? (
            <div className='grid gap-3 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4'>
              {visible.map(({ slot, info }) => (
                <Card
                  key={slot.vm_id}
                  data-dubias-card={slot.vm_id}
                  className={cn(
                    'flex min-w-0 flex-col gap-2.5 p-3',
                    slot.restricted &&
                      slot.suspected_recovered &&
                      'border-emerald-500/50',
                    info.code === 'mismatch' && 'border-rose-500/40'
                  )}
                >
                  <div className='flex items-start justify-between gap-2'>
                    <div className='min-w-0'>
                      <div className='truncate font-mono text-sm font-semibold'>
                        {slot.vm_id}
                      </div>
                      <div className='truncate text-[11px] text-muted-foreground'>
                        {slot.email || slot.vm_name}
                      </div>
                    </div>
                    <div className='flex shrink-0 flex-wrap justify-end gap-1'>
                      {slot.restricted ? (
                        <Badge
                          variant='outline'
                          className='border-amber-500/40 bg-amber-500/10 px-1.5 py-0 text-[10px] text-amber-800 dark:text-amber-300'
                        >
                          <ShieldAlert className='mr-0.5 size-3' />
                          {slot.automatic_rest ? '自动静置' : '人工受限'}
                        </Badge>
                      ) : null}
                      {slot.restricted && slot.suspected_recovered ? (
                        <Badge
                          variant='outline'
                          data-slot-suspected-recovered='true'
                          className='border-emerald-500/40 bg-emerald-500/15 px-1.5 py-0 text-[10px] font-semibold text-emerald-800 dark:text-emerald-300'
                        >
                          疑似恢复
                        </Badge>
                      ) : null}
                    </div>
                  </div>

                  <TopModelCallout
                    slot={slot}
                    info={info}
                    minConfidence={cfg.min_confidence}
                  />

                  <div className='flex items-center justify-between gap-2 text-[11px] text-muted-foreground'>
                    <span className='truncate'>
                      响应声明: {info.reported ?? '—'}
                    </span>
                    <span className='shrink-0'>
                      {slot.last_probe_at
                        ? fmtAgo(slot.last_probe_at, now)
                        : '未测'}
                    </span>
                  </div>

                  {slot.last_error ? (
                    <div
                      className='truncate text-[11px] text-muted-foreground'
                      title={slot.last_error}
                    >
                      {info.hasRanking ? '最近跳过/失败: ' : '原因: '}
                      {slot.last_error}
                    </div>
                  ) : null}

                  <div className='mt-auto flex flex-wrap gap-1.5 pt-1'>
                    <Button
                      size='sm'
                      variant='outline'
                      className='h-7 flex-1 px-2 text-xs'
                      disabled={isBusy || slot.vm_status !== 'running'}
                      loading={runningVm === slot.vm_id}
                      onClick={() => runMutation.mutate({ vmId: slot.vm_id })}
                    >
                      <Play className='size-3' />
                      检测指纹
                    </Button>
                    <Button
                      size='sm'
                      variant={info.manual === 'normal' ? 'default' : 'outline'}
                      className='h-7 px-2 text-xs'
                      disabled={verdictVm === slot.vm_id}
                      onClick={() =>
                        verdictMutation.mutate({
                          vmId: slot.vm_id,
                          verdict: 'normal',
                        })
                      }
                      title='标为正常并解除调度限制'
                    >
                      <ThumbsUp className='size-3' />
                      正常
                    </Button>
                    <Button
                      size='sm'
                      variant={
                        info.manual === 'degraded' ? 'destructive' : 'outline'
                      }
                      className='h-7 px-2 text-xs'
                      disabled={verdictVm === slot.vm_id}
                      onClick={() =>
                        verdictMutation.mutate({
                          vmId: slot.vm_id,
                          verdict: 'degraded',
                        })
                      }
                      title='标为降智并同步人工受限'
                    >
                      <ThumbsDown className='size-3' />
                      降智
                    </Button>
                  </div>
                </Card>
              ))}
            </div>
          ) : (
            <Card>
              <CardContent className='overflow-x-auto p-0'>
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>槽位</TableHead>
                      <TableHead>最高概率模型</TableHead>
                      <TableHead>请求模型排名</TableHead>
                      <TableHead>响应声明</TableHead>
                      <TableHead>调度状态</TableHead>
                      <TableHead>最近检测</TableHead>
                      <TableHead className='text-right'>操作</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {visible.map(({ slot, info }) => (
                      <TableRow key={slot.vm_id}>
                        <TableCell>
                          <div className='font-mono text-xs font-semibold'>
                            {slot.vm_id}
                          </div>
                          <div className='max-w-[180px] truncate text-[11px] text-muted-foreground'>
                            {slot.email || slot.vm_name}
                          </div>
                        </TableCell>
                        <TableCell>
                          {info.hasRanking ? (
                            <div className='flex items-baseline gap-2'>
                              <span className='font-mono text-xs font-semibold'>
                                {info.topName}
                              </span>
                              <span className='font-mono text-xs font-bold tabular-nums'>
                                {info.topPct}
                              </span>
                            </div>
                          ) : (
                            <span
                              className='max-w-[220px] truncate text-xs text-muted-foreground'
                              title={failureReasonText(slot, info)}
                            >
                              {failureReasonText(slot, info)}
                            </span>
                          )}
                        </TableCell>
                        <TableCell className='text-xs tabular-nums'>
                          {info.targetRank != null
                            ? `${info.targetModel} · 第 ${info.targetRank}/89 (${info.targetPct})`
                            : '—'}
                        </TableCell>
                        <TableCell className='font-mono text-xs text-muted-foreground'>
                          {info.reported ?? '—'}
                        </TableCell>
                        <TableCell>
                          <div className='flex flex-wrap gap-1'>
                            {slot.restricted ? (
                              <Badge
                                variant='outline'
                                className='border-amber-500/40 bg-amber-500/10 text-[10px] text-amber-800 dark:text-amber-300'
                              >
                                {slot.automatic_rest ? '自动静置' : '人工受限'}
                              </Badge>
                            ) : (
                              <Badge variant='outline' className='text-[10px]'>
                                正常调度
                              </Badge>
                            )}
                            {slot.restricted && slot.suspected_recovered ? (
                              <Badge
                                variant='outline'
                                data-slot-suspected-recovered='true'
                                className='border-emerald-500/40 bg-emerald-500/15 text-[10px] font-semibold text-emerald-800 dark:text-emerald-300'
                              >
                                疑似恢复
                              </Badge>
                            ) : null}
                          </div>
                        </TableCell>
                        <TableCell className='text-xs text-muted-foreground'>
                          {slot.last_probe_at
                            ? fmtAgo(slot.last_probe_at, now)
                            : '未测'}
                        </TableCell>
                        <TableCell className='text-right'>
                          <div className='flex justify-end gap-1'>
                            <Button
                              size='sm'
                              variant='outline'
                              className='h-7 px-2 text-xs'
                              disabled={isBusy || slot.vm_status !== 'running'}
                              loading={runningVm === slot.vm_id}
                              onClick={() =>
                                runMutation.mutate({ vmId: slot.vm_id })
                              }
                            >
                              检测
                            </Button>
                            <Button
                              size='sm'
                              variant='outline'
                              className='h-7 px-2 text-xs'
                              disabled={verdictVm === slot.vm_id}
                              onClick={() =>
                                verdictMutation.mutate({
                                  vmId: slot.vm_id,
                                  verdict: 'normal',
                                })
                              }
                            >
                              正常
                            </Button>
                            <Button
                              size='sm'
                              variant='outline'
                              className='h-7 px-2 text-xs'
                              disabled={verdictVm === slot.vm_id}
                              onClick={() =>
                                verdictMutation.mutate({
                                  vmId: slot.vm_id,
                                  verdict: 'degraded',
                                })
                              }
                            >
                              降智
                            </Button>
                          </div>
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </CardContent>
            </Card>
          )}
        </TabsContent>

        <TabsContent value='config'>
          <Card>
            <CardHeader>
              <CardTitle className='text-sm'>Dubias 指纹检测参数</CardTitle>
              <CardDescription>
                默认关闭定时巡检以避免额外额度消耗；手动检测或开启定时巡检后，每槽每次发送
                3 组独立数字采样请求。
              </CardDescription>
            </CardHeader>
            <CardContent className='space-y-4'>
              <div className='grid gap-4 sm:grid-cols-3'>
                <div className='grid gap-2'>
                  <Label htmlFor='dubias-cfg-model'>目标基准模型</Label>
                  <Input
                    id='dubias-cfg-model'
                    value={draft.model}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, model: e.target.value }))
                    }
                  />
                </div>
                <div className='grid gap-2'>
                  <Label htmlFor='dubias-cfg-conf'>高置信度阈值 (%)</Label>
                  <Input
                    id='dubias-cfg-conf'
                    type='number'
                    min={50}
                    max={99}
                    value={draft.min_confidence_pct}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        min_confidence_pct: e.target.value,
                      }))
                    }
                  />
                </div>
                <div className='grid gap-2'>
                  <Label htmlFor='dubias-cfg-conc'>并发数</Label>
                  <Input
                    id='dubias-cfg-conc'
                    type='number'
                    min={1}
                    max={4}
                    value={draft.concurrency}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, concurrency: e.target.value }))
                    }
                  />
                </div>
              </div>
              <div className='grid gap-2'>
                <Label htmlFor='dubias-cfg-interval'>定时巡检间隔（秒）</Label>
                <div className='flex flex-wrap items-center gap-2'>
                  <Input
                    id='dubias-cfg-interval'
                    type='number'
                    min={1800}
                    max={604800}
                    className='w-40'
                    value={draft.interval_sec}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, interval_sec: e.target.value }))
                    }
                  />
                  {INTERVAL_PRESETS.map((p) => (
                    <Button
                      key={p.sec}
                      size='sm'
                      variant='outline'
                      onClick={() =>
                        setDraft((d) => ({
                          ...d,
                          interval_sec: String(p.sec),
                        }))
                      }
                    >
                      {p.label}
                    </Button>
                  ))}
                </div>
              </div>
              <div className='flex items-start justify-between gap-4 rounded-lg border p-4'>
                <div className='grid gap-1'>
                  <Label htmlFor='dubias-cfg-suspect'>
                    高置信匹配时标注人工受限槽位「疑似恢复」
                  </Label>
                  <p className='text-xs text-muted-foreground'>
                    仅标注提醒，绝不会自动解除人工降智限制；需管理员确认后手动恢复。
                  </p>
                </div>
                <Switch
                  id='dubias-cfg-suspect'
                  checked={draft.sync_manual_suspect}
                  onCheckedChange={(checked) =>
                    setDraft((d) => ({ ...d, sync_manual_suspect: checked }))
                  }
                />
              </div>
              <div className='flex items-center gap-2'>
                <Button
                  size='sm'
                  onClick={handleSaveConfig}
                  loading={saveConfigMutation.isPending}
                >
                  <Save className='size-3.5' />
                  保存配置
                </Button>
              </div>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value='runs'>
          <Card>
            <CardHeader className='pb-3'>
              <CardTitle className='text-sm'>最近检测记录</CardTitle>
            </CardHeader>
            <CardContent className='overflow-x-auto'>
              {!plugin.runs.length ? (
                <div className='py-6 text-center text-sm text-muted-foreground'>
                  暂无指纹检测记录
                </div>
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>时间</TableHead>
                      <TableHead>触发</TableHead>
                      <TableHead>范围</TableHead>
                      <TableHead>匹配 / 偏离 / 错误</TableHead>
                      <TableHead>详情</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {plugin.runs.map((run: PluginRunRecord) => (
                      <TableRow key={run.id}>
                        <TableCell title={fmtExpiresAt(run.started_at)}>
                          {fmtAgo(run.started_at, now)}
                        </TableCell>
                        <TableCell>
                          {run.trigger_kind === 'scheduled'
                            ? '定时'
                            : run.trigger_kind === 'single'
                              ? '单槽'
                              : '手动批量'}
                        </TableCell>
                        <TableCell className='font-mono text-xs'>
                          {run.vm_id ?? `${run.total} 个槽位`}
                        </TableCell>
                        <TableCell className='text-xs tabular-nums'>
                          {run.normal_count} / {run.degraded_count} /{' '}
                          {run.error_count}
                        </TableCell>
                        <TableCell className='max-w-md text-xs text-muted-foreground'>
                          {(run.summary?.probes ?? [])
                            .slice(0, 3)
                            .map((p) => `${p.vm_id}: ${p.detail}`)
                            .join('；') || '—'}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>
        </TabsContent>
      </Tabs>
    </div>
  )
}
