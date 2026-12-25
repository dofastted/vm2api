import { useEffect, useRef, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type {
  PelicanBicycleConfig,
  PluginDetail,
  PluginSlotState,
} from '@/types/panel-plugins'
import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  Eye,
  HelpCircle,
  LayoutGrid,
  List,
  Maximize2,
  Minimize2,
  MonitorPlay,
  Play,
  RotateCcw,
  Save,
  ShieldAlert,
  ThumbsDown,
  ThumbsUp,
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
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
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
import { runPlugin, setPelicanManualVerdict, updatePlugin } from './queries'

const STATIC_CSP_META =
  "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; img-src data:; font-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'\">"

const OFFLINE_SCRIPT_CSP_META =
  "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; media-src 'none'; object-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'\">"

const FIT_STYLE =
  '<style data-vm2-fit>html,body{margin:0!important;padding:0!important;width:100%!important;height:100%!important;overflow:hidden!important;background:#f5f2e9}body{display:grid!important;grid-template:minmax(0,1fr)/minmax(0,1fr)!important;place-items:center!important}body>div:only-child,body>main:only-child{max-width:100%!important;max-height:100%!important;min-height:0!important;min-width:0!important}svg{max-width:100%!important;max-height:100vh!important;width:100%!important;height:100%!important;object-fit:contain!important}</style>'

function buildSafePelicanPreviewDoc(
  rawHtml: string,
  allowScripts: boolean,
  compactFit = false
): string {
  // Always strip external <script src=...> tags. Inline scripts run only inside
  // an opaque-origin sandbox="allow-scripts" (never allow-same-origin) + offline CSP.
  let html = rawHtml.replace(/<script\b[^>]*\bsrc\s*=[\s\S]*?<\/script>/gi, '')
  html = html.replace(/<script\b[^>]*\bsrc\s*=[^>]*\/?>/gi, '')
  if (!allowScripts) {
    html = html
      .replace(/<script\b[\s\S]*?<\/script>/gi, '')
      .replace(/<script\b[^>]*\/?>/gi, '')
      .replace(/\son[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)/gi, '')
  }
  const csp = allowScripts ? OFFLINE_SCRIPT_CSP_META : STATIC_CSP_META
  const extraHead = compactFit ? csp + FIT_STYLE : csp
  const wrapperStyle =
    '<style>html,body{margin:0;padding:0;width:100%;height:100%;min-height:100vh;background:#f5f2e9}body{display:grid;place-items:center}svg{width:100%;height:auto;max-width:100%;max-height:100vh;object-fit:contain}</style>'
  if (/<html[\s>]/i.test(html)) {
    if (/<head[^>]*>/i.test(html)) {
      return html.replace(/<head[^>]*>/i, (m) => m + extraHead)
    }
    return html.replace(/<html[^>]*>/i, (m) => m + `<head>${extraHead}</head>`)
  }
  return `<!DOCTYPE html><html><head>${csp}${compactFit ? FIT_STYLE : wrapperStyle}</head><body>${html}</body></html>`
}

type PelicanFilter = 'all' | 'normal' | 'degraded' | 'unknown'
type PelicanViewMode = 'matrix' | 'table'
type PelicanMatrixSize = 'compact' | 'comfortable' | 'large'

const VERDICT_META: Record<
  'normal' | 'degraded' | 'unknown',
  { label: string; className: string }
> = {
  normal: {
    label: '正常',
    className:
      'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300',
  },
  degraded: {
    label: '疑似降智',
    className:
      'border-amber-500/40 bg-amber-500/10 text-amber-800 dark:text-amber-300',
  },
  unknown: {
    label: '无法判定 / 未测',
    className: 'border-border bg-muted/50 text-muted-foreground',
  },
}

const PELICAN_INTERVAL_PRESETS = [
  { sec: 3600, label: '1 小时' },
  { sec: 21600, label: '6 小时' },
  { sec: 43200, label: '12 小时' },
  { sec: 86400, label: '24 小时' },
]

function parseKeywords(raw: string): string[] {
  return raw
    .split(/[\n,，]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function isSvgTruncated(slot: PluginSlotState): boolean {
  const html = slot.last_signals?.html
  return Boolean(
    slot.last_signals?.svg_truncated ||
    (html && /<svg/i.test(html) && !/<\/svg>/i.test(html))
  )
}

function VerdictBadge({ slot }: { slot: PluginSlotState }) {
  const manual = slot.last_signals?.manual_verdict
  if (manual === 'normal') {
    return (
      <span className='inline-flex items-center rounded-full border border-emerald-500/50 bg-emerald-500/15 px-2 py-0.5 text-xs font-semibold text-emerald-700 dark:text-emerald-300'>
        人工正常
      </span>
    )
  }
  if (manual === 'degraded') {
    return (
      <span className='inline-flex items-center rounded-full border border-destructive/50 bg-destructive/15 px-2 py-0.5 text-xs font-semibold text-destructive'>
        人工降智
      </span>
    )
  }
  if (slot.last_probe_result === 'error') {
    return (
      <span className='inline-flex items-center rounded-full border border-destructive/40 bg-destructive/10 px-2 py-0.5 text-xs font-semibold text-destructive'>
        探测失败
      </span>
    )
  }
  const meta =
    VERDICT_META[
      slot.status === 'normal' || slot.status === 'degraded'
        ? slot.status
        : 'unknown'
    ]
  return (
    <span
      className={cn(
        'inline-flex items-center rounded-full border px-2 py-0.5 text-xs font-semibold',
        meta.className
      )}
    >
      {meta.label}
    </span>
  )
}

/** Choose the largest fitted 3:2 image, accounting for the caption and grid gaps. */
function showcaseLayout(
  width: number,
  height: number,
  count: number,
  requested: number
) {
  const gap = width < 600 || height < 460 ? 4 : 8
  const max = Math.max(1, count)
  const preferred = Math.max(1, Math.min(max, requested))
  let best = { columns: 1, rows: max, gap, caption: 20, score: -Infinity }
  let nearest = Infinity
  for (let columns = 1; columns <= max; columns++) {
    const rows = Math.ceil(max / columns)
    const w = (width - (columns - 1) * gap) / columns - 2
    const h = (height - (rows - 1) * gap) / rows - 2
    const caption = h < 65 ? 14 : w < 144 || h < 110 ? 18 : 24
    const score = Math.min(w, (h - caption) * 1.5)
    const distance = Math.abs(columns - preferred)
    if (requested && w >= 46 && h - caption >= 34) {
      if (distance < nearest) {
        nearest = distance
        best = { columns, rows, gap, caption, score }
      }
    } else if (!Number.isFinite(nearest) && score > best.score) {
      best = { columns, rows, gap, caption, score }
    }
  }
  return best
}

function PelicanShowcase({
  slots,
  scripts,
  onClose,
}: {
  slots: PluginSlotState[]
  scripts: boolean
  onClose: () => void
}) {
  const surface = useRef<HTMLDivElement>(null)
  const [size, setSize] = useState({ width: 0, height: 0 })
  const [columns, setColumns] = useState(0)
  const [fullscreen, setFullscreen] = useState(false)
  const [canFullscreen, setCanFullscreen] = useState(false)
  const [unavailable, setUnavailable] = useState(false)
  const works = slots
    .filter((slot) => slot.last_signals?.html?.trim())
    .sort((a, b) =>
      a.vm_id.localeCompare(b.vm_id, undefined, { numeric: true })
    )
  const layout = showcaseLayout(size.width, size.height, works.length, columns)
  const bounds = (n: number) =>
    showcaseLayout(size.width, size.height, works.length, n).columns
  useEffect(() => {
    // The dialog is a portal. Attach the observer only once its content is mounted.
    const update = () =>
      setFullscreen(
        Boolean(
          surface.current && document.fullscreenElement === surface.current
        )
      )
    setCanFullscreen(Boolean(document.fullscreenEnabled))
    document.addEventListener('fullscreenchange', update)
    return () => document.removeEventListener('fullscreenchange', update)
  }, [])
  const [measured, setMeasured] = useState<HTMLDivElement | null>(null)
  useEffect(() => {
    if (!measured) return
    const measure = () =>
      setSize({ width: measured.clientWidth, height: measured.clientHeight })
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(measured)
    return () => observer.disconnect()
  }, [measured])
  const toggleFullscreen = async () => {
    const node = surface.current
    if (!node) return
    try {
      if (document.fullscreenElement === node) await document.exitFullscreen()
      else await node.requestFullscreen()
    } catch {
      setUnavailable(true)
    }
  }
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
    >
      <DialogContent
        showCloseButton={false}
        className='h-dvh max-h-dvh w-screen max-w-none gap-0 overflow-hidden rounded-none border-0 p-0 sm:max-w-none'
      >
        <div
          ref={surface}
          data-pelican-showcase=''
          className='flex h-dvh min-h-0 w-screen min-w-0 flex-col gap-1 bg-background p-1.5 sm:gap-2 sm:p-3'
        >
          <div className='flex flex-wrap items-center justify-between gap-x-2 gap-y-1'>
            <div className='flex min-w-0 items-baseline gap-2'>
              <DialogTitle className='text-sm'>鹈鹕展示</DialogTitle>
              <DialogDescription className='text-xs tabular-nums'>
                {works.length} 幅
                {works.length < slots.length
                  ? ' · ' + (slots.length - works.length) + ' 个未生成'
                  : ''}
              </DialogDescription>
            </div>
            <div className='flex flex-wrap items-center gap-1'>
              {works.length > 1 && (
                <div
                  role='group'
                  aria-label='展示布局'
                  className='flex items-center rounded-md border'
                >
                  <Button
                    type='button'
                    variant={columns === 0 ? 'default' : 'ghost'}
                    size='sm'
                    className='h-7 px-2 text-xs'
                    aria-pressed={columns === 0}
                    onClick={() => setColumns(0)}
                  >
                    自动
                  </Button>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='h-7 w-7 p-0'
                    aria-label='减少列数'
                    disabled={layout.columns <= bounds(1)}
                    onClick={() => setColumns(layout.columns - 1)}
                  >
                    −
                  </Button>
                  <span
                    className='min-w-12 text-center text-xs tabular-nums'
                    aria-live='polite'
                  >
                    {layout.columns} 列 × {layout.rows} 行
                  </span>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='h-7 w-7 p-0'
                    aria-label='增加列数'
                    disabled={layout.columns >= bounds(works.length)}
                    onClick={() => setColumns(layout.columns + 1)}
                  >
                    +
                  </Button>
                </div>
              )}
              {canFullscreen && !unavailable && (
                <Button
                  type='button'
                  variant='outline'
                  size='sm'
                  className='h-8 px-2 text-xs'
                  aria-label={fullscreen ? '退出全屏' : '全屏展示'}
                  onClick={() => void toggleFullscreen()}
                >
                  {fullscreen ? <Minimize2 /> : <Maximize2 />}
                  <span className='hidden sm:inline'>
                    {fullscreen ? '退出全屏' : '全屏展示'}
                  </span>
                </Button>
              )}
              <Button
                type='button'
                variant='secondary'
                size='sm'
                className='h-8 px-2 text-xs'
                onClick={onClose}
              >
                退出展示
              </Button>
            </div>
          </div>
          {unavailable && (
            <span role='status' className='text-xs'>
              浏览器未允许全屏，已铺满当前窗口。
            </span>
          )}
          <div ref={setMeasured} className='min-h-0 flex-1 overflow-hidden'>
            {works.length === 0 ? (
              <div className='grid h-full place-items-center text-sm text-muted-foreground'>
                当前没有已生成的作品
              </div>
            ) : (
              <div
                data-pelican-grid=''
                className='grid h-full w-full'
                style={{
                  gap: layout.gap,
                  gridTemplateColumns:
                    'repeat(' + layout.columns + ', minmax(0, 1fr))',
                  gridTemplateRows:
                    'repeat(' + layout.rows + ', minmax(0, 1fr))',
                }}
              >
                {works.map((slot) => {
                  const verdict =
                    slot.last_signals?.manual_verdict ?? slot.status
                  const status = isSvgTruncated(slot)
                    ? '未闭合'
                    : verdict === 'degraded'
                      ? '疑似降智'
                      : verdict === 'normal'
                        ? '正常'
                        : '未判定'
                  return (
                    <div
                      key={slot.vm_id}
                      data-pelican-work={slot.vm_id}
                      className='@container flex min-h-0 min-w-0 flex-col overflow-hidden rounded-md border bg-muted/40'
                    >
                      <div
                        title={slot.vm_id + ' · ' + status}
                        className='flex shrink-0 items-center justify-between gap-1 px-1.5 text-[10px] leading-none'
                        style={{ height: layout.caption }}
                      >
                        <span className='truncate font-mono font-semibold'>
                          <span className='hidden @[140px]:inline'>
                            {slot.vm_id.startsWith('gpt-slot-') && 'gpt-slot-'}
                          </span>
                          {slot.vm_id.replace(/^gpt-slot-/, '')}
                        </span>
                        <span className='flex shrink-0 items-center gap-1 text-muted-foreground'>
                          <span
                            className={cn(
                              'size-1.5 rounded-full',
                              status === '正常'
                                ? 'bg-emerald-500'
                                : status === '未判定'
                                  ? 'bg-slate-400'
                                  : 'bg-amber-500'
                            )}
                          />
                          <span className='sr-only @[110px]:not-sr-only'>
                            {status}
                          </span>
                        </span>
                      </div>
                      <iframe
                        key={slot.last_probe_at ?? 'saved'}
                        title={'pelican-showcase-' + slot.vm_id}
                        loading='eager'
                        sandbox={scripts ? 'allow-scripts' : ''}
                        referrerPolicy='no-referrer'
                        tabIndex={-1}
                        srcDoc={buildSafePelicanPreviewDoc(
                          slot.last_signals?.html ?? '',
                          scripts,
                          true
                        )}
                        className='pointer-events-none block min-h-0 w-full flex-1 border-0 bg-[#f5f2e9]'
                      />
                    </div>
                  )
                })}
              </div>
            )}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}

export function PelicanBicyclePanel({ plugin }: { plugin: PluginDetail }) {
  const qc = useQueryClient()
  const now = useNow()
  const cfg = plugin.config as unknown as PelicanBicycleConfig
  const def = plugin.default_config as unknown as PelicanBicycleConfig

  const [filter, setFilter] = useState<PelicanFilter>('all')
  const [viewMode, setViewMode] = useState<PelicanViewMode>('matrix')
  const [matrixSize, setMatrixSize] = useState<PelicanMatrixSize>('comfortable')
  const [showcase, setShowcase] = useState(false)
  const [autoPlayMatrix, setAutoPlayMatrix] = useState(true)
  const [syncRestriction, setSyncRestriction] = useState(true)
  const [previewSlot, setPreviewSlot] = useState<PluginSlotState | null>(null)
  const [allowPreviewScripts, setAllowPreviewScripts] = useState(true)
  const [runningSlotId, setRunningSlotId] = useState<string | null>(null)
  const [verdictBusySlot, setVerdictBusySlot] = useState<string | null>(null)
  const [draft, setDraft] = useState(() => ({
    interval_sec: String(cfg.interval_sec ?? 21600),
    model: cfg.model ?? 'gpt-6.3-astra',
    reasoning_effort: cfg.reasoning_effort ?? 'low',
    prompt: cfg.prompt ?? '',
    keywords_dumbed: (cfg.keywords_dumbed ?? []).join('\n'),
    keywords_normal: (cfg.keywords_normal ?? []).join('\n'),
    sample_paragraphs: String(cfg.sample_paragraphs ?? 3),
    sample_max_chars: String(cfg.sample_max_chars ?? 2000),
    timeout_ms: String(cfg.timeout_ms ?? 240000),
    concurrency: String(cfg.concurrency ?? 2),
  }))

  useEffect(() => {
    setDraft({
      interval_sec: String(cfg.interval_sec ?? 21600),
      model: cfg.model ?? 'gpt-6.3-astra',
      reasoning_effort: cfg.reasoning_effort ?? 'low',
      prompt: cfg.prompt ?? '',
      keywords_dumbed: (cfg.keywords_dumbed ?? []).join('\n'),
      keywords_normal: (cfg.keywords_normal ?? []).join('\n'),
      sample_paragraphs: String(cfg.sample_paragraphs ?? 3),
      sample_max_chars: String(cfg.sample_max_chars ?? 2000),
      timeout_ms: String(cfg.timeout_ms ?? 240000),
      concurrency: String(cfg.concurrency ?? 2),
    })
  }, [plugin.updated_at])

  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ['panel', 'plugins'] })
    void qc.invalidateQueries({ queryKey: ['panel', 'vms'] })
  }

  const toggleMutation = useMutation({
    mutationFn: (enabled: boolean) => updatePlugin(plugin.id, { enabled }),
    onSuccess: (_, enabled) => {
      toast.success(enabled ? '已启用鹈鹕定时巡检' : '已停用鹈鹕定时巡检')
      invalidate()
    },
    onError: (e: Error) => toast.error(e.message || '切换失败'),
  })

  const saveConfigMutation = useMutation({
    mutationFn: (patch: Partial<PelicanBicycleConfig>) =>
      updatePlugin(plugin.id, {
        config: patch as unknown as Partial<typeof plugin.config>,
      }),
    onSuccess: () => {
      toast.success('已保存鹈鹕检测配置')
      invalidate()
    },
    onError: (e: Error) => toast.error(e.message || '保存失败'),
  })

  const runMutation = useMutation({
    mutationFn: (vmId?: string) => runPlugin(plugin.id, vmId),
    onMutate: (vmId) => setRunningSlotId(vmId ?? '__ALL__'),
    onSuccess: (res, vmId) => {
      const r = res.run
      if (vmId) {
        toast.success(
          `${vmId} 鹈鹕测试完成：正常 ${r.normal_count} / 降智 ${r.degraded_count} / 失败 ${r.error_count}`
        )
      } else {
        toast.success(
          `全量鹈鹕测试完成：共 ${r.total} 个，正常 ${r.normal_count} / 降智 ${r.degraded_count} / 失败 ${r.error_count}`
        )
      }
      invalidate()
    },
    onError: (e: Error) => toast.error(e.message || '执行失败'),
    onSettled: () => setRunningSlotId(null),
  })

  const verdictMutation = useMutation({
    mutationFn: ({
      vmId,
      verdict,
      sync,
    }: {
      vmId: string
      verdict: 'normal' | 'degraded' | 'clear'
      sync: boolean
    }) => setPelicanManualVerdict(vmId, verdict, sync),
    onMutate: ({ vmId }) => setVerdictBusySlot(vmId),
    onSuccess: (_, vars) => {
      if (vars.verdict === 'clear') {
        toast.success(`${vars.vmId} 已恢复自动判定`)
      } else if (vars.verdict === 'normal') {
        toast.success(
          `${vars.vmId} 已人工标为正常${vars.sync ? '（已同步解除调度受限）' : ''}`
        )
      } else {
        toast.success(
          `${vars.vmId} 已人工标为降智${vars.sync ? '（已同步置入调度受限）' : ''}`
        )
      }
      invalidate()
    },
    onError: (e: Error) => toast.error(e.message || '保存人工判定失败'),
    onSettled: () => setVerdictBusySlot(null),
  })

  const handleManualVerdict = (
    slot: PluginSlotState,
    target: 'normal' | 'degraded'
  ) => {
    const curManual = slot.last_signals?.manual_verdict
    const next: 'normal' | 'degraded' | 'clear' =
      curManual === target ? 'clear' : target
    verdictMutation.mutate({
      vmId: slot.vm_id,
      verdict: next,
      sync: next === 'clear' ? false : syncRestriction,
    })
  }

  const handleSave = () => {
    saveConfigMutation.mutate({
      interval_sec: Number(draft.interval_sec),
      model: draft.model.trim(),
      reasoning_effort: draft.reasoning_effort,
      prompt: draft.prompt.trim(),
      keywords_dumbed: parseKeywords(draft.keywords_dumbed),
      keywords_normal: parseKeywords(draft.keywords_normal),
      sample_paragraphs: Number(draft.sample_paragraphs),
      sample_max_chars: Number(draft.sample_max_chars),
      timeout_ms: Number(draft.timeout_ms),
      concurrency: Number(draft.concurrency),
    })
  }

  const handleReset = () => {
    setDraft({
      interval_sec: String(def.interval_sec ?? 21600),
      model: def.model ?? 'gpt-6.3-astra',
      reasoning_effort: def.reasoning_effort ?? 'low',
      prompt: def.prompt ?? '',
      keywords_dumbed: (def.keywords_dumbed ?? []).join('\n'),
      keywords_normal: (def.keywords_normal ?? []).join('\n'),
      sample_paragraphs: String(def.sample_paragraphs ?? 3),
      sample_max_chars: String(def.sample_max_chars ?? 2000),
      timeout_ms: String(def.timeout_ms ?? 240000),
      concurrency: String(def.concurrency ?? 2),
    })
  }

  const counts = {
    all: plugin.slots.length,
    normal: plugin.slots.filter((s) => s.status === 'normal').length,
    degraded: plugin.slots.filter((s) => s.status === 'degraded').length,
    unknown: plugin.slots.filter(
      (s) => s.status !== 'normal' && s.status !== 'degraded'
    ).length,
  }

  const filteredSlots = plugin.slots
    .filter((s) => {
      if (filter === 'all') return true
      if (filter === 'unknown')
        return s.status !== 'normal' && s.status !== 'degraded'
      return s.status === filter
    })
    .sort((a, b) => a.vm_id.localeCompare(b.vm_id))
  const matrixMediaHeight =
    matrixSize === 'compact'
      ? 'h-[160px]'
      : matrixSize === 'large'
        ? 'h-[320px]'
        : 'h-[240px]'

  const previewHtml = previewSlot?.last_signals?.html ?? null
  const previewHits = previewSlot?.last_signals?.hits ?? []
  const previewSvgTruncated = previewSlot ? isSvgTruncated(previewSlot) : false

  return (
    <div className='space-y-4'>
      <Card>
        <CardHeader className='flex flex-col gap-3 pb-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1'>
            <div className='flex flex-wrap items-center gap-2'>
              <CardTitle className='text-base'>{plugin.name}</CardTitle>
              <Badge variant='outline'>v{plugin.version}</Badge>
              <Badge variant='secondary'>iwyxdxl/gpttesticu · MIT</Badge>
              <Badge variant={plugin.enabled ? 'default' : 'outline'}>
                {plugin.enabled ? '定时巡检已启用' : '定时巡检已停用'}
              </Badge>
            </div>
            <CardDescription>{plugin.description}</CardDescription>
            {plugin.enabled && plugin.next_scheduled_run_at ? (
              <p className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                <Timer className='size-3.5' />
                下次自动执行：{fmtIn(plugin.next_scheduled_run_at, now)}（
                {fmtExpiresAt(plugin.next_scheduled_run_at)}）
              </p>
            ) : null}
          </div>
          <div className='flex flex-wrap items-center gap-2'>
            <div className='flex items-center gap-2 rounded-lg border px-3 py-1.5'>
              <Label htmlFor='pelican-enabled' className='text-xs'>
                定时巡检
              </Label>
              <Switch
                id='pelican-enabled'
                checked={plugin.enabled}
                disabled={toggleMutation.isPending}
                onCheckedChange={(v) => toggleMutation.mutate(v)}
              />
            </div>
            <Button
              size='sm'
              disabled={plugin.running || runMutation.isPending}
              loading={runningSlotId === '__ALL__'}
              onClick={() => runMutation.mutate(undefined)}
            >
              <Play className='size-3.5' />
              立即全量画鹈鹕
            </Button>
          </div>
        </CardHeader>
      </Card>

      <div className='grid grid-cols-2 gap-3 sm:grid-cols-4'>
        <Card>
          <CardContent className='pt-4'>
            <div className='flex items-center justify-between text-xs text-muted-foreground'>
              <span>正常</span>
              <CheckCircle2 className='size-4 text-emerald-500' />
            </div>
            <div className='mt-1 text-2xl font-semibold tabular-nums'>
              {counts.normal}
            </div>
          </CardContent>
        </Card>
        <Card>
          <CardContent className='pt-4'>
            <div className='flex items-center justify-between text-xs text-muted-foreground'>
              <span>疑似 / 人工降智</span>
              <AlertTriangle className='size-4 text-amber-500' />
            </div>
            <div className='mt-1 text-2xl font-semibold tabular-nums'>
              {counts.degraded}
            </div>
          </CardContent>
        </Card>
        <Card>
          <CardContent className='pt-4'>
            <div className='flex items-center justify-between text-xs text-muted-foreground'>
              <span>无法判定 / 未测</span>
              <HelpCircle className='size-4 text-muted-foreground' />
            </div>
            <div className='mt-1 text-2xl font-semibold tabular-nums'>
              {counts.unknown}
            </div>
          </CardContent>
        </Card>
        <Card>
          <CardContent className='pt-4'>
            <div className='flex items-center justify-between text-xs text-muted-foreground'>
              <span>总槽位</span>
              <Clock className='size-4 text-muted-foreground' />
            </div>
            <div className='mt-1 text-2xl font-semibold tabular-nums'>
              {counts.all}
            </div>
          </CardContent>
        </Card>
      </div>

      <Tabs defaultValue='slots'>
        <TabsList>
          <TabsTrigger value='slots'>作品矩阵 ({counts.all})</TabsTrigger>
          <TabsTrigger value='config'>检测配置</TabsTrigger>
          <TabsTrigger value='runs'>
            运行历史 ({plugin.runs.length})
          </TabsTrigger>
        </TabsList>

        <TabsContent value='slots' className='space-y-3'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div className='flex flex-wrap gap-1.5'>
              {(
                [
                  ['all', '全部'],
                  ['normal', '正常'],
                  ['degraded', '降智'],
                  ['unknown', '无法判定 / 未测'],
                ] as const
              ).map(([k, label]) => (
                <Button
                  key={k}
                  size='sm'
                  variant={filter === k ? 'default' : 'outline'}
                  onClick={() => setFilter(k)}
                >
                  {label}
                  <span className='ml-1 tabular-nums'>{counts[k]}</span>
                </Button>
              ))}
            </div>

            <div className='flex flex-wrap items-center gap-2'>
              <div className='flex items-center gap-2 rounded-md border px-2.5 py-1'>
                <Label htmlFor='pelican-matrix-play' className='text-xs'>
                  直接播放动画
                </Label>
                <Switch
                  id='pelican-matrix-play'
                  checked={autoPlayMatrix}
                  onCheckedChange={setAutoPlayMatrix}
                />
              </div>
              <div
                className='flex items-center gap-2 rounded-md border px-2.5 py-1'
                title='开启后，点击「正常 / 降智」会同步解除或置入 openai-degraded 调度受限'
              >
                <Label htmlFor='pelican-sync-restrict' className='text-xs'>
                  同步调度受限
                </Label>
                <Switch
                  id='pelican-sync-restrict'
                  checked={syncRestriction}
                  onCheckedChange={setSyncRestriction}
                />
              </div>
              <div className='inline-flex overflow-hidden rounded-md border'>
                <Button
                  type='button'
                  size='sm'
                  variant={viewMode === 'matrix' ? 'default' : 'ghost'}
                  className='rounded-none px-2.5'
                  onClick={() => setViewMode('matrix')}
                >
                  <LayoutGrid className='size-3.5' />
                  矩阵
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant={viewMode === 'table' ? 'default' : 'ghost'}
                  className='rounded-none px-2.5'
                  onClick={() => setViewMode('table')}
                >
                  <List className='size-3.5' />
                  列表
                </Button>
                <Button
                  type='button'
                  size='sm'
                  variant='ghost'
                  className='rounded-none px-2.5'
                  onClick={() => setShowcase(true)}
                  title='在固定视口内同时展示所有动画，不产生内部滚动'
                >
                  <MonitorPlay className='size-3.5' />
                  展示
                </Button>
              </div>
            </div>
          </div>

          {showcase ? (
            <PelicanShowcase
              slots={plugin.slots}
              scripts={autoPlayMatrix}
              onClose={() => setShowcase(false)}
            />
          ) : viewMode === 'matrix' ? (
            <div className='space-y-2'>
              <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                <span>卡片大小</span>
                <div className='inline-flex overflow-hidden rounded-md border'>
                  {(
                    [
                      ['compact', '紧凑'],
                      ['comfortable', '标准'],
                      ['large', '宽松'],
                    ] as const
                  ).map(([size, label]) => (
                    <Button
                      key={size}
                      type='button'
                      size='sm'
                      variant={matrixSize === size ? 'default' : 'ghost'}
                      aria-pressed={matrixSize === size}
                      className='h-7 rounded-none px-2.5 text-[11px]'
                      onClick={() => setMatrixSize(size)}
                    >
                      {label}
                    </Button>
                  ))}
                </div>
              </div>
              <div
                data-pelican-matrix={matrixSize}
                className='grid gap-3'
                style={{
                  gridTemplateColumns:
                    'repeat(auto-fill,minmax(min(100%,' +
                    (matrixSize === 'compact'
                      ? 222
                      : matrixSize === 'large'
                        ? 390
                        : 278) +
                    'px),1fr))',
                }}
              >
                {filteredSlots.map((s) => {
                  const sig = s.last_signals
                  const html = sig?.html ?? null
                  const truncated = isSvgTruncated(s)
                  const manual = sig?.manual_verdict ?? null
                  const isThisRunning = runningSlotId === s.vm_id
                  const isVerdictBusy = verdictBusySlot === s.vm_id
                  return (
                    <Card
                      key={s.vm_id}
                      className={cn(
                        'flex min-w-0 flex-col gap-0 overflow-hidden py-0 transition-colors',
                        s.status === 'degraded' && 'border-amber-500/50',
                        s.status === 'normal' && 'border-emerald-500/40'
                      )}
                    >
                      <CardHeader className='min-w-0 grid-cols-[minmax(0,1fr)] space-y-1.5 p-3 pb-2'>
                        <div className='flex flex-wrap items-start justify-between gap-2'>
                          <div className='min-w-0 flex-1 basis-24'>
                            <div className='truncate text-sm font-semibold'>
                              {s.vm_id}
                            </div>
                            <div className='truncate text-[11px] text-muted-foreground'>
                              {s.email || s.vm_name}
                            </div>
                          </div>
                          <VerdictBadge slot={s} />
                        </div>
                        <div className='flex flex-wrap items-center gap-1 text-[11px] text-muted-foreground'>
                          {s.restricted ? (
                            <Badge
                              variant='outline'
                              className='gap-1 border-amber-500/40 bg-amber-500/10 px-1.5 py-0 text-[10px] text-amber-800 dark:text-amber-300'
                            >
                              <ShieldAlert className='size-3' />
                              调度受限
                            </Badge>
                          ) : null}
                          {s.restricted && s.suspected_recovered ? (
                            <Badge
                              variant='outline'
                              data-slot-suspected-recovered='true'
                              className='gap-1 border-emerald-500/40 bg-emerald-500/15 px-1.5 py-0 text-[10px] font-semibold text-emerald-800 dark:text-emerald-300'
                            >
                              疑似恢复
                            </Badge>
                          ) : null}
                          {sig?.source === 'pelican_bicycle' ||
                          sig?.char_count ? (
                            <span className='tabular-nums'>
                              {sig.duration_ms
                                ? `${Math.round(sig.duration_ms / 1000)}s`
                                : '—'}{' '}
                              · {sig.char_count ?? 0} 字
                            </span>
                          ) : null}
                          <span className='ml-auto'>
                            {s.last_probe_at
                              ? fmtAgo(s.last_probe_at, now)
                              : '未测'}
                          </span>
                        </div>
                      </CardHeader>

                      <div
                        className={`relative ${matrixMediaHeight} w-full overflow-hidden border-y bg-[#f5f2e9]`}
                      >
                        {html ? (
                          <iframe
                            key={`${s.vm_id}-${autoPlayMatrix ? 'js' : 'static'}-${s.last_probe_at ?? 'x'}`}
                            title={`pelican-card-${s.vm_id}`}
                            loading='lazy'
                            sandbox={autoPlayMatrix ? 'allow-scripts' : ''}
                            referrerPolicy='no-referrer'
                            srcDoc={buildSafePelicanPreviewDoc(
                              html,
                              autoPlayMatrix,
                              true
                            )}
                            className='h-full w-full border-0'
                          />
                        ) : (
                          <div className='flex h-full flex-col items-center justify-center px-3 text-center text-xs text-muted-foreground'>
                            <span>
                              {s.last_error
                                ? `失败：${s.last_error}`
                                : '尚未生成鹈鹕作品'}
                            </span>
                          </div>
                        )}
                        {truncated ? (
                          <div className='pointer-events-none absolute top-2 right-2 rounded border border-amber-500/50 bg-amber-500/90 px-1.5 py-0.5 text-[10px] font-medium text-white shadow-sm'>
                            SVG 未闭合 · 点重画
                          </div>
                        ) : null}
                      </div>

                      <CardContent className='flex flex-col gap-2 p-3 pt-2.5'>
                        <div className='grid grid-cols-2 gap-1.5'>
                          <Button
                            size='sm'
                            variant={
                              manual === 'normal' ? 'default' : 'outline'
                            }
                            disabled={isVerdictBusy}
                            onClick={() => handleManualVerdict(s, 'normal')}
                            className={cn(
                              'h-8 text-xs',
                              manual === 'normal'
                                ? 'bg-emerald-600 text-white hover:bg-emerald-700'
                                : s.status === 'normal'
                                  ? 'border-emerald-500/50 text-emerald-700 hover:bg-emerald-500/10 dark:text-emerald-300'
                                  : ''
                            )}
                          >
                            <ThumbsUp className='size-3.5' />
                            {manual === 'normal' ? '已标正常' : '正常'}
                          </Button>
                          <Button
                            size='sm'
                            variant={
                              manual === 'degraded' ? 'destructive' : 'outline'
                            }
                            disabled={isVerdictBusy}
                            onClick={() => handleManualVerdict(s, 'degraded')}
                            className={cn(
                              'h-8 text-xs',
                              manual !== 'degraded' &&
                                s.status === 'degraded' &&
                                'border-destructive/50 text-destructive hover:bg-destructive/10'
                            )}
                          >
                            <ThumbsDown className='size-3.5' />
                            {manual === 'degraded' ? '已标降智' : '降智'}
                          </Button>
                        </div>
                        <div className='flex items-center gap-1.5'>
                          <Button
                            size='sm'
                            variant='ghost'
                            className='h-7 flex-1 text-xs'
                            disabled={!html}
                            onClick={() => setPreviewSlot(s)}
                          >
                            <Eye className='size-3.5' />
                            放大预览
                          </Button>
                          <Button
                            size='sm'
                            variant='secondary'
                            className='h-7 flex-1 text-xs'
                            disabled={
                              s.vm_status !== 'running' ||
                              plugin.running ||
                              runMutation.isPending
                            }
                            loading={isThisRunning}
                            onClick={() => runMutation.mutate(s.vm_id)}
                          >
                            <Play className='size-3.5' />
                            重画
                          </Button>
                        </div>
                      </CardContent>
                    </Card>
                  )
                })}
              </div>
            </div>
          ) : (
            <Card>
              <CardContent className='p-0'>
                <div className='overflow-x-auto'>
                  <Table>
                    <TableHeader>
                      <TableRow>
                        <TableHead>槽位</TableHead>
                        <TableHead>结论</TableHead>
                        <TableHead>评分与关键词</TableHead>
                        <TableHead>耗时 / 字符</TableHead>
                        <TableHead>最近测试</TableHead>
                        <TableHead className='text-right'>操作</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {filteredSlots.map((s) => {
                        const sig = s.last_signals
                        const manual = sig?.manual_verdict ?? null
                        const isThisRunning = runningSlotId === s.vm_id
                        const isVerdictBusy = verdictBusySlot === s.vm_id
                        return (
                          <TableRow key={s.vm_id}>
                            <TableCell>
                              <div className='font-medium'>{s.vm_id}</div>
                              <div className='max-w-[200px] truncate text-xs text-muted-foreground'>
                                {s.email || s.vm_name}
                              </div>
                            </TableCell>
                            <TableCell>
                              <div className='flex flex-wrap items-center gap-1'>
                                <VerdictBadge slot={s} />
                                {s.restricted ? (
                                  <Badge
                                    variant='outline'
                                    className='border-amber-500/40 bg-amber-500/10 text-[10px] text-amber-800 dark:text-amber-300'
                                  >
                                    受限
                                  </Badge>
                                ) : null}
                                {s.restricted && s.suspected_recovered ? (
                                  <Badge
                                    variant='outline'
                                    data-slot-suspected-recovered='true'
                                    className='border-emerald-500/40 bg-emerald-500/15 text-[10px] font-semibold text-emerald-800 dark:text-emerald-300'
                                  >
                                    疑似恢复
                                  </Badge>
                                ) : null}
                              </div>
                              {s.last_error ? (
                                <div className='mt-1 max-w-[220px] truncate text-xs text-destructive'>
                                  {s.last_error}
                                </div>
                              ) : null}
                            </TableCell>
                            <TableCell>
                              {sig?.source === 'pelican_bicycle' ? (
                                <div className='space-y-1'>
                                  <div className='text-xs tabular-nums'>
                                    正常 {sig.normal_score ?? 0} / 降智{' '}
                                    {sig.dumbed_score ?? 0}
                                  </div>
                                  <div className='flex flex-wrap gap-1'>
                                    {(sig.hits ?? []).slice(0, 6).map((h) => (
                                      <Badge
                                        key={`${h.side}-${h.word}`}
                                        variant={
                                          h.side === 'normal'
                                            ? 'secondary'
                                            : 'destructive'
                                        }
                                        className='text-[10px]'
                                      >
                                        {h.word}×{h.count}
                                      </Badge>
                                    ))}
                                  </div>
                                </div>
                              ) : (
                                <span className='text-xs text-muted-foreground'>
                                  —
                                </span>
                              )}
                            </TableCell>
                            <TableCell className='text-xs tabular-nums'>
                              {sig?.char_count ? (
                                <div>
                                  <div>{sig.duration_ms ?? 0} ms</div>
                                  <div className='text-muted-foreground'>
                                    {sig.char_count} 字
                                    {sig.has_svg ? ' · SVG' : ''}
                                  </div>
                                </div>
                              ) : (
                                '—'
                              )}
                            </TableCell>
                            <TableCell className='text-xs text-muted-foreground'>
                              {s.last_probe_at
                                ? fmtAgo(s.last_probe_at, now)
                                : '从未测试'}
                            </TableCell>
                            <TableCell className='text-right'>
                              <div className='flex justify-end gap-1.5'>
                                <Button
                                  size='sm'
                                  variant={
                                    manual === 'normal' ? 'default' : 'outline'
                                  }
                                  disabled={isVerdictBusy}
                                  onClick={() =>
                                    handleManualVerdict(s, 'normal')
                                  }
                                  className={cn(
                                    manual === 'normal' &&
                                      'bg-emerald-600 text-white hover:bg-emerald-700'
                                  )}
                                >
                                  正常
                                </Button>
                                <Button
                                  size='sm'
                                  variant={
                                    manual === 'degraded'
                                      ? 'destructive'
                                      : 'outline'
                                  }
                                  disabled={isVerdictBusy}
                                  onClick={() =>
                                    handleManualVerdict(s, 'degraded')
                                  }
                                >
                                  降智
                                </Button>
                                {sig?.html ? (
                                  <Button
                                    size='sm'
                                    variant='outline'
                                    onClick={() => setPreviewSlot(s)}
                                  >
                                    <Eye className='size-3.5' />
                                    预览
                                  </Button>
                                ) : null}
                                <Button
                                  size='sm'
                                  variant='secondary'
                                  disabled={
                                    s.vm_status !== 'running' ||
                                    plugin.running ||
                                    runMutation.isPending
                                  }
                                  loading={isThisRunning}
                                  onClick={() => runMutation.mutate(s.vm_id)}
                                >
                                  <Play className='size-3.5' />
                                  重画
                                </Button>
                              </div>
                            </TableCell>
                          </TableRow>
                        )
                      })}
                    </TableBody>
                  </Table>
                </div>
              </CardContent>
            </Card>
          )}
        </TabsContent>

        <TabsContent value='config'>
          <Card>
            <CardHeader className='pb-3'>
              <CardTitle className='text-sm'>鹈鹕测试参数</CardTitle>
              <CardDescription>
                默认提示词与关键词评分规则源自开源项目
                iwyxdxl/gpttesticu（MIT）。
              </CardDescription>
            </CardHeader>
            <CardContent className='space-y-4'>
              <div className='grid gap-4 sm:grid-cols-3'>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-model'>测试模型</Label>
                  <Input
                    id='pel-model'
                    value={draft.model}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, model: e.target.value }))
                    }
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-effort'>推理强度</Label>
                  <select
                    id='pel-effort'
                    className='flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-xs'
                    value={draft.reasoning_effort}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        reasoning_effort: e.target.value,
                      }))
                    }
                  >
                    <option value='low'>low（默认）</option>
                    <option value='medium'>medium</option>
                    <option value='high'>high</option>
                  </select>
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-interval'>定时周期（秒）</Label>
                  <Input
                    id='pel-interval'
                    type='number'
                    min={600}
                    max={604800}
                    value={draft.interval_sec}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, interval_sec: e.target.value }))
                    }
                  />
                  <div className='flex flex-wrap gap-1'>
                    {PELICAN_INTERVAL_PRESETS.map((p) => (
                      <Button
                        key={p.sec}
                        type='button'
                        size='sm'
                        variant='ghost'
                        className='h-6 px-2 text-[11px]'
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
              </div>

              <div className='space-y-1.5'>
                <Label htmlFor='pel-prompt'>测试提示词</Label>
                <Textarea
                  id='pel-prompt'
                  rows={2}
                  value={draft.prompt}
                  onChange={(e) =>
                    setDraft((d) => ({ ...d, prompt: e.target.value }))
                  }
                />
              </div>

              <div className='grid gap-4 sm:grid-cols-2'>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-kw-normal'>正常关键词（每行一个）</Label>
                  <Textarea
                    id='pel-kw-normal'
                    rows={4}
                    value={draft.keywords_normal}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        keywords_normal: e.target.value,
                      }))
                    }
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-kw-dumbed'>降智关键词（每行一个）</Label>
                  <Textarea
                    id='pel-kw-dumbed'
                    rows={4}
                    value={draft.keywords_dumbed}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        keywords_dumbed: e.target.value,
                      }))
                    }
                  />
                </div>
              </div>

              <div className='grid gap-4 sm:grid-cols-4'>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-paras'>采样段落数</Label>
                  <Input
                    id='pel-paras'
                    type='number'
                    min={1}
                    max={20}
                    value={draft.sample_paragraphs}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        sample_paragraphs: e.target.value,
                      }))
                    }
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-maxchars'>采样字符上限</Label>
                  <Input
                    id='pel-maxchars'
                    type='number'
                    min={200}
                    max={12000}
                    value={draft.sample_max_chars}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        sample_max_chars: e.target.value,
                      }))
                    }
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-timeout'>超时（毫秒）</Label>
                  <Input
                    id='pel-timeout'
                    type='number'
                    min={15000}
                    max={300000}
                    value={draft.timeout_ms}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, timeout_ms: e.target.value }))
                    }
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='pel-conc'>并发槽位数</Label>
                  <Input
                    id='pel-conc'
                    type='number'
                    min={1}
                    max={8}
                    value={draft.concurrency}
                    onChange={(e) =>
                      setDraft((d) => ({ ...d, concurrency: e.target.value }))
                    }
                  />
                </div>
              </div>

              <div className='flex flex-wrap gap-2 pt-2'>
                <Button
                  size='sm'
                  onClick={handleSave}
                  loading={saveConfigMutation.isPending}
                >
                  <Save className='size-3.5' />
                  保存配置
                </Button>
                <Button size='sm' variant='outline' onClick={handleReset}>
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
                保留最近 168 次运行记录（定时、手动全量与单槽测试）。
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
                        <TableHead>触发</TableHead>
                        <TableHead>目标</TableHead>
                        <TableHead>结果统计</TableHead>
                      </TableRow>
                    </TableHeader>
                    <TableBody>
                      {plugin.runs.map((r) => (
                        <TableRow key={r.id}>
                          <TableCell className='text-xs'>
                            {fmtAgo(r.finished_at, now)}
                          </TableCell>
                          <TableCell className='text-xs'>
                            {r.trigger_kind}
                          </TableCell>
                          <TableCell className='text-xs'>
                            {r.vm_id ?? '全部运行中槽位'}
                          </TableCell>
                          <TableCell className='text-xs tabular-nums'>
                            共 {r.total} · 正常 {r.normal_count} · 降智{' '}
                            {r.degraded_count} · 失败 {r.error_count}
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

      <Dialog
        open={Boolean(previewSlot)}
        onOpenChange={(open) => {
          if (!open) setPreviewSlot(null)
        }}
      >
        <DialogContent className='max-w-4xl'>
          <DialogHeader>
            <DialogTitle>
              {previewSlot?.vm_id} · 鹈鹕骑行 SVG 沙盒预览
            </DialogTitle>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <DialogDescription>
                {previewSlot?.last_probe_detail ?? ''}（
                {allowPreviewScripts
                  ? '离线隔离沙盒：allow-scripts + 禁止同源与联网'
                  : '纯静态模式：sandbox="" 已禁用脚本与联网'}
                ）
              </DialogDescription>
              <div className='flex items-center gap-2 rounded-md border px-2.5 py-1'>
                <Label htmlFor='pelican-allow-scripts' className='text-xs'>
                  离线动画脚本
                </Label>
                <Switch
                  id='pelican-allow-scripts'
                  checked={allowPreviewScripts}
                  onCheckedChange={setAllowPreviewScripts}
                />
              </div>
            </div>
          </DialogHeader>
          {previewSvgTruncated ? (
            <div className='flex items-center gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-800 dark:text-amber-300'>
              <AlertTriangle className='size-4 shrink-0' />
              检测到该记录的 SVG 未闭合（旧版 4000
              字截断所致），请关闭弹窗后点击该槽位的「重画」重新生成完整动画。
            </div>
          ) : null}
          {previewHtml ? (
            <iframe
              key={`${previewSlot?.vm_id ?? 'preview'}-${allowPreviewScripts ? 'js' : 'static'}`}
              title={`pelican-${previewSlot?.vm_id ?? 'preview'}`}
              sandbox={allowPreviewScripts ? 'allow-scripts' : ''}
              referrerPolicy='no-referrer'
              srcDoc={buildSafePelicanPreviewDoc(
                previewHtml,
                allowPreviewScripts
              )}
              className='h-[480px] w-full rounded-md border bg-[#f5f2e9]'
            />
          ) : (
            <div className='py-8 text-center text-sm text-muted-foreground'>
              未提取到可预览的 HTML / SVG 代码
            </div>
          )}
          {previewSlot ? (
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <div className='flex flex-wrap gap-1.5'>
                {previewHits.map((h) => (
                  <Badge
                    key={`${h.side}-${h.word}`}
                    variant={h.side === 'normal' ? 'secondary' : 'destructive'}
                  >
                    {h.side === 'normal' ? '正常词' : '降智词'}：{h.word}×
                    {h.count}
                  </Badge>
                ))}
              </div>
              <div className='flex items-center gap-2'>
                <Button
                  size='sm'
                  variant={
                    previewSlot.last_signals?.manual_verdict === 'normal'
                      ? 'default'
                      : 'outline'
                  }
                  onClick={() => handleManualVerdict(previewSlot, 'normal')}
                  className={cn(
                    previewSlot.last_signals?.manual_verdict === 'normal' &&
                      'bg-emerald-600 text-white hover:bg-emerald-700'
                  )}
                >
                  <ThumbsUp className='size-3.5' />
                  标为正常
                </Button>
                <Button
                  size='sm'
                  variant={
                    previewSlot.last_signals?.manual_verdict === 'degraded'
                      ? 'destructive'
                      : 'outline'
                  }
                  onClick={() => handleManualVerdict(previewSlot, 'degraded')}
                >
                  <ThumbsDown className='size-3.5' />
                  标为降智
                </Button>
              </div>
            </div>
          ) : null}
          {previewSlot?.last_signals?.sample ? (
            <pre className='max-h-40 overflow-auto rounded-md border bg-muted/40 p-3 text-xs whitespace-pre-wrap'>
              {previewSlot.last_signals.sample}
            </pre>
          ) : null}
        </DialogContent>
      </Dialog>
    </div>
  )
}
