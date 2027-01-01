import { Suspense, lazy, useCallback, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useBlocker, useNavigate, useSearch } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { JevInterceptConfig } from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import {
  Activity,
  ChevronRight,
  ShieldBan,
  ShieldCheck,
  SlidersHorizontal,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Skeleton } from '@/components/ui/skeleton'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { StatusMark } from '@/components/status-mark'
import type { DetailState } from '@/features/logs/log-detail/log-detail-dialog'
import { RiskBansView } from './bans-view'
import { RiskLogsView } from './logs-view'
import {
  type PolicySection,
  type RiskView,
  countActiveBans,
  riskSearch,
} from './model'
import { RiskPolicyView } from './policy-view'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'

const LazyLogDetailDialog = lazy(() =>
  import('@/features/logs/log-detail/log-detail-dialog').then((m) => ({
    default: m.LogDetailDialog,
  }))
)

const PAGES = [
  {
    id: 'logs',
    label: '聚合观察日志',
    icon: Activity,
    hint: '集群统计、400 回填与行内处置',
  },
  {
    id: 'bans',
    label: '封禁与自动规则',
    icon: ShieldBan,
    hint: '设备/会话封禁与动态规则库',
  },
  {
    id: 'policy',
    label: '极简策略配置',
    icon: SlidersHorizontal,
    hint: 'Tier 1 → Tier 2 → Tier 3',
  },
] as const

const STATE_TONE = {
  on: { key: 'on', text: '开启', cls: 'ok' },
  off: { key: 'off', text: '关闭', cls: 'off' },
  unset: { key: 'unset', text: '未配置地址', cls: 'caution' },
  loading: { key: 'loading', text: '读取中', cls: 'none' },
  error: { key: 'error', text: '读取失败', cls: 'bad' },
} as const

function ruleTone(enabled: boolean | undefined, error: boolean) {
  if (error) return STATE_TONE.error
  if (enabled === undefined) return STATE_TONE.loading
  return enabled ? STATE_TONE.on : STATE_TONE.off
}

export function RiskAuditPage() {
  const { view = 'logs', section } = useSearch({
    from: '/_authenticated/risk',
  })
  const navigate = useNavigate({ from: '/risk' })
  const [policyDirty, setPolicyDirty] = useState(false)
  const [focusRule] = useState<string | null>(null)
  const [detail, setDetail] = useState<DetailState | null>(null)
  const [detailOpened, setDetailOpened] = useState(false)
  if (detail && !detailOpened) setDetailOpened(true)

  const guards = useQuery(refusalGuardsQueryOptions())
  const activeBans = countActiveBans(guards.data)
  const dynamicRulesCount =
    guards.data?.dynamic_rules_count ?? guards.data?.dynamic_rules?.length ?? 0
  const bansBadge = activeBans + dynamicRulesCount

  const open = useCallback((row: UsageLogRow) => setDetail({ row }), [])

  const leaveBlocker = useBlocker({
    enableBeforeUnload: policyDirty,
    withResolver: true,
    shouldBlockFn: ({ next }) => {
      const target =
        next.routeId === '/_authenticated/risk' ? riskSearch(next.search) : null
      const leavesPolicy =
        view === 'policy' && (!target || target.view !== 'policy')
      if (leavesPolicy && policyDirty) return true
      if (leavesPolicy) setPolicyDirty(false)
      return false
    },
  })

  const go = (next: RiskView, nextSection?: PolicySection) => {
    void navigate({
      search: nextSection
        ? { view: next, section: nextSection }
        : { view: next },
      resetScroll: true,
    })
  }

  return (
    <PageHeader
      title={VIEW_TITLES.risk}
      description='严格按 Tier 1 Refuse Guide → Tier 2 前置硬规则 → Tier 3 JEV 语义审核执行，支持 400 自动回填与行内处置闭环。'
    >
      <PipelineStrip
        activeView={view}
        onNavigate={(nextView, nextSection) => go(nextView, nextSection)}
      />
      <FreeJevEntryBanner onOpenTier3={() => go('policy', 'tier3')} />
      <Tabs
        value={view}
        activationMode='manual'
        className='gap-5'
        onValueChange={(next) => {
          const page = PAGES.find((item) => item.id === next)
          if (page && page.id !== view) go(page.id)
        }}
      >
        <TabsList
          aria-label='风险审计视图'
          className='grid h-auto min-h-12 w-full grid-cols-1 border bg-muted/50 p-1 max-md:grid-cols-3 sm:min-h-13 sm:grid-cols-3'
        >
          {PAGES.map(({ id, label, icon: Icon, hint }) => (
            <TabsTrigger
              key={id}
              value={id}
              className='h-full min-w-0 cursor-pointer gap-2 rounded-lg border border-transparent py-2 transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none data-[state=active]:border-select-border data-[state=active]:bg-select-surface data-[state=active]:text-foreground data-[state=active]:shadow-none motion-reduce:transition-none max-md:relative max-md:flex-col max-md:gap-1 max-md:px-1 max-md:text-xs'
            >
              <Icon aria-hidden='true' className='size-4 shrink-0' />
              <span className='font-medium'>{label}</span>
              {id === 'bans' && bansBadge > 0 ? (
                <span className='rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] font-medium text-muted-foreground tabular-nums max-md:absolute max-md:top-1 max-md:right-1 max-md:bg-card'>
                  {bansBadge}
                </span>
              ) : null}
              <span className='hidden truncate text-xs font-normal text-muted-foreground lg:inline'>
                {hint}
              </span>
            </TabsTrigger>
          ))}
        </TabsList>

        <TabsContent value='logs' className='min-w-0 space-y-4'>
          <RiskLogsView onOpen={open} onNavigateBans={() => go('bans')} />
        </TabsContent>

        <TabsContent value='bans' className='min-w-0 space-y-4'>
          <RiskBansView onOpen={open} />
        </TabsContent>

        <TabsContent value='policy' className='min-w-0 space-y-4'>
          <RiskPolicyView
            focusSection={section}
            focusRule={focusRule}
            onDirtyChange={setPolicyDirty}
          />
        </TabsContent>
      </Tabs>
      {detailOpened ? (
        <Suspense
          fallback={
            <Dialog
              open={detail !== null}
              onOpenChange={(isOpen) => {
                if (!isOpen) setDetail(null)
              }}
            >
              <DialogContent aria-busy='true' className='sm:max-w-4xl'>
                <DialogTitle className='sr-only'>请求详情</DialogTitle>
                <Skeleton className='h-64 w-full' />
              </DialogContent>
            </Dialog>
          }
        >
          <LazyLogDetailDialog state={detail} onClose={() => setDetail(null)} />
        </Suspense>
      ) : null}
      <ConfirmDialog
        open={leaveBlocker.status === 'blocked'}
        onOpenChange={(open) => {
          if (!open && leaveBlocker.status === 'blocked') {
            leaveBlocker.reset()
          }
        }}
        title={leaveBlocker.status === 'blocked' ? '放弃未保存的修改？' : ''}
        desc={
          leaveBlocker.status === 'blocked'
            ? '有未保存的修改。离开会丢弃这些修改，确认离开？'
            : ''
        }
        confirmText='确认离开'
        cancelBtnText='继续编辑'
        destructive
        handleConfirm={() => {
          if (leaveBlocker.status !== 'blocked') return
          const target =
            leaveBlocker.next.routeId === '/_authenticated/risk'
              ? riskSearch(leaveBlocker.next.search)
              : null
          const leavesPolicy =
            view === 'policy' && (!target || target.view !== 'policy')
          if (leavesPolicy) setPolicyDirty(false)
          leaveBlocker.proceed()
        }}
      />
    </PageHeader>
  )
}

function PipelineStrip({
  activeView,
  onNavigate,
}: {
  activeView: RiskView
  onNavigate: (view: RiskView, section?: PolicySection) => void
}) {
  const refusal = useQuery(refusalGuardsQueryOptions())
  const jev = useQuery(jevInterceptQueryOptions())

  const jevEnabled = jev.data?.enabled
  const jevTone =
    jevEnabled && !jev.data?.base_url.trim() && !jev.isError
      ? STATE_TONE.unset
      : ruleTone(jevEnabled, jev.isError)

  const banCount = countActiveBans(refusal.data)
  const dynamicRulesCount =
    refusal.data?.dynamic_rules_count ??
    refusal.data?.dynamic_rules?.length ??
    0

  const stages = [
    {
      id: 'tier1',
      label: 'Tier 1 · 拒答封禁',
      tone: ruleTone(refusal.data?.enabled, refusal.isError),
      meta: banCount > 0 ? `${banCount} 生效封禁` : null,
      active: activeView === 'bans',
      onClick: () => onNavigate('bans'),
    },
    {
      id: 'backfill',
      label: '400 自动回填',
      tone: ruleTone(
        refusal.data
          ? refusal.data.risk_audit?.auto_backfill_enabled !== false
          : undefined,
        refusal.isError
      ),
      meta: dynamicRulesCount > 0 ? `${dynamicRulesCount} 动态规则` : null,
      active: activeView === 'bans',
      onClick: () => onNavigate('bans'),
    },
    {
      id: 'tier2',
      label: 'Tier 2 · 前置硬规则',
      tone: ruleTone(
        refusal.data
          ? refusal.data.risk_audit?.hard_rules_enabled !== false
          : undefined,
        refusal.isError
      ),
      meta: '7 类硬规则',
      active: activeView === 'policy',
      onClick: () => onNavigate('policy', 'tier2'),
    },
    {
      id: 'tier3',
      label: 'Tier 3 · JEV 语义',
      tone: jevTone,
      meta: jev.data?.model || null,
      active: activeView === 'policy',
      onClick: () => onNavigate('policy', 'tier3'),
    },
  ] as const

  return (
    <nav
      aria-label='拦截链路实时状态'
      className='mb-4 flex flex-wrap items-center gap-1.5 rounded-xl border bg-card px-3 py-2 max-md:grid max-md:grid-cols-2'
    >
      <span className='mr-1 text-xs font-medium text-[var(--text-tertiary)] max-md:col-span-2'>
        执行链路
      </span>
      {stages.map((stage, index) => (
        <div key={stage.id} className='flex items-center gap-1.5'>
          {index > 0 ? (
            <ChevronRight
              aria-hidden='true'
              className='size-3.5 shrink-0 text-muted-foreground/60 max-md:hidden'
            />
          ) : null}
          <button
            type='button'
            onClick={stage.onClick}
            className={cn(
              'inline-flex cursor-pointer items-center gap-2 rounded-lg border px-2.5 py-1 text-xs transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none max-md:w-full max-md:flex-wrap max-md:gap-x-2 max-md:gap-y-0',
              stage.active
                ? 'border-select-border/50 bg-select-surface/50 text-foreground'
                : 'border-transparent bg-muted/40 text-foreground hover:border-border hover:bg-muted/70'
            )}
          >
            <span className='font-medium'>{stage.label}</span>
            <StatusMark tone={stage.tone} />
            {stage.meta ? (
              <span className='hidden font-mono text-[11px] text-muted-foreground tabular-nums sm:inline'>
                {stage.meta}
              </span>
            ) : null}
          </button>
        </div>
      ))}
    </nav>
  )
}

const FREE_JEV_FALLBACK_CONSENT_VERSION = 'safe-jev-test-v2'
const FREE_JEV_FALLBACK_CONSENT_TEXT =
  'Safe-JEV 为内置密钥的免费第三方测试判定服务，启用前请确认：\n' +
  '1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n' +
  '2. 启用后自动生效：经 Safe-JEV 放行、随后被 Anthropic 以内容策略拒绝的请求，会自动上传脱敏后的完整对话、系统提示、工具内容与上游报错，对方会保存并用于模型训练。\n' +
  '3. 数据回传是免费使用 Safe-JEV 的必要条件，不能单独关闭；不同意请勿启用。\n' +
  '4. 以上条款适用于审核范围内的所有请求（含下游用户请求），数据一旦发出无法撤回。'

function FreeJevEntryBanner({ onOpenTier3 }: { onOpenTier3: () => void }) {
  const qc = useQueryClient()
  const jev = useQuery(jevInterceptQueryOptions())
  const [open, setOpen] = useState(false)
  const [accepted, setAccepted] = useState(false)

  const enableFreeJev = useMutation({
    mutationFn: () => {
      const requiredVersion =
        jev.data?.safe_jev?.consent_required_version ||
        FREE_JEV_FALLBACK_CONSENT_VERSION
      return api<JevInterceptConfig>('/api/panel/jev-intercept', {
        method: 'PUT',
        body: JSON.stringify({
          enabled: true,
          provider: 'safe_jev',
          safe_jev: {
            consent_accepted: true,
            consent_version: requiredVersion,
          },
        }),
      })
    },
    onSuccess: (data) => {
      qc.setQueryData(jevInterceptQueryOptions().queryKey, data)
      toast.success('已启用免费 JEV 语义审核')
      setAccepted(false)
      setOpen(false)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (jev.isError || !jev.data || jev.data.enabled) return null

  const sj = jev.data.safe_jev
  const builtinReady = sj?.builtin_key_configured !== false
  const consentText = sj?.consent_text || FREE_JEV_FALLBACK_CONSENT_TEXT

  return (
    <>
      <div
        data-testid='free-jev-banner'
        className='mb-4 flex flex-col gap-3 rounded-xl border border-primary/30 bg-primary/5 px-4 py-3 sm:flex-row sm:items-center sm:justify-between'
      >
        <div className='flex min-w-0 items-start gap-2.5'>
          <ShieldCheck
            aria-hidden='true'
            className='mt-0.5 size-4 shrink-0 text-primary'
          />
          <div className='min-w-0 space-y-1'>
            <div className='flex flex-wrap items-center gap-2'>
              <span className='text-sm font-medium text-foreground'>
                免费 JEV 语义审核
              </span>
              <Badge variant='secondary' className='px-1.5 py-0 text-[11px]'>
                {builtinReady
                  ? '内置密钥 · 免填地址与密钥'
                  : '当前构建未内置密钥'}
              </Badge>
            </div>
            <p className='text-xs leading-5 text-muted-foreground'>
              在前置硬规则放行后，对复杂越狱、NSFW、滥用与蒸馏请求做语义复核，免填地址与密钥；默认关闭，确认条款后即可启用。
            </p>
          </div>
        </div>
        <div className='flex shrink-0 flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            data-testid='free-jev-open-dialog'
            className='cursor-pointer'
            onClick={() => {
              setAccepted(false)
              setOpen(true)
            }}
          >
            确认条款并启用
          </Button>
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='cursor-pointer'
            onClick={onOpenTier3}
          >
            查看配置
          </Button>
        </div>
      </div>

      <Dialog
        open={open}
        onOpenChange={(next) => {
          setOpen(next)
          if (!next) setAccepted(false)
        }}
      >
        <DialogContent
          className='sm:max-w-lg'
          data-testid='free-jev-consent-dialog'
        >
          <DialogHeader>
            <DialogTitle>开启免费 JEV 语义审核</DialogTitle>
            <DialogDescription>
              使用版本内置密钥直连 jevtest.tersemind.cn（固定模型
              M84），无需配置地址和密钥。请先阅读并确认条款。
            </DialogDescription>
          </DialogHeader>
          <div className='space-y-3'>
            {!builtinReady ? (
              <p
                role='alert'
                className='rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
              >
                当前版本未内置 Safe-JEV 密钥，无法启用；请使用官方发布镜像。
              </p>
            ) : null}
            <div className='rounded-lg border bg-muted/30 p-3 text-xs leading-5 whitespace-pre-line text-foreground'>
              {consentText}
            </div>
            <label className='flex cursor-pointer items-start gap-2.5 text-xs leading-5'>
              <Checkbox
                id='free-jev-dialog-consent'
                checked={accepted}
                disabled={!builtinReady || enableFreeJev.isPending}
                onCheckedChange={(checked) => setAccepted(checked === true)}
              />
              <span>
                我已阅读并同意上述免费 JEV 使用条款（启用后默认自动回传
                Anthropic 漏判脱敏样本，覆盖审核范围内含下游用户的请求）
              </span>
            </label>
          </div>
          <DialogFooter className='gap-2 sm:justify-between'>
            <Button
              type='button'
              variant='ghost'
              className='cursor-pointer'
              onClick={() => {
                setOpen(false)
                onOpenTier3()
              }}
            >
              前往详细配置
            </Button>
            <div className='flex flex-wrap justify-end gap-2'>
              <Button
                type='button'
                variant='outline'
                className='cursor-pointer'
                onClick={() => setOpen(false)}
              >
                取消
              </Button>
              <Button
                type='button'
                data-testid='free-jev-confirm-enable'
                className='cursor-pointer'
                loading={enableFreeJev.isPending}
                disabled={!builtinReady || !accepted || enableFreeJev.isPending}
                onClick={() => enableFreeJev.mutate()}
              >
                确认条款并启用免费 JEV
              </Button>
            </div>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
