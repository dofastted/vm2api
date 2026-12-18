import { useId, useState } from 'react'
import { useMutation, useQuery } from '@tanstack/react-query'
import type {
  NotifyAntiNoiseConfig,
  NotifyConfig,
  NotifyDeliveryItem,
  NotifyDingtalkConfig,
  NotifyEmailConfig,
  NotifyEvents,
  NotifyFeishuConfig,
  NotifyPoolQuotaMode,
  NotifyQuotaScope,
  NotifyReportSchedule,
  NotifyReportsConfig,
  NotifyTelegramConfig,
  NotifyThresholdsConfig,
  NotifyWecomConfig,
} from '@/types/panel-routing'
import { Play, RefreshCw, Send } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { StatusMark } from '@/components/status-mark'
import {
  notifyEfficiencyQueryOptions,
  notifyQueryOptions,
} from '@/features/settings/queries'
import { handleRovingKeyDown, settleInt, typingInt } from './int-input'
import {
  type AuditFilterKey,
  NotifyAuditTable,
} from './notify/notify-audit-table'
import { NotifyEfficiencyPanel } from './notify/notify-efficiency-panel'
import {
  NotifyPreviewCard,
  useNotifyPreview,
} from './notify/notify-preview-card'

type NotifyTabKey = 'overview' | 'reports' | 'rules' | 'channels'

const TABS: { key: NotifyTabKey; label: string }[] = [
  { key: 'overview', label: '有效率总览' },
  { key: 'reports', label: '定时报告与预览' },
  { key: 'rules', label: '告警阈值与防噪' },
  { key: 'channels', label: '通道与审计日志' },
]

const DEFAULT_EVENTS: NotifyEvents = {
  pool_empty: true,
  pool_low: true,
  pool_recovered: true,
  digest: true,
  revoked: true,
  invalid: true,
  account_down: false,
  account_up: false,
  account_quota_5h: false,
  account_quota_7d: false,
  account_quota_5h_recovered: false,
  account_quota_7d_recovered: false,
  pool_quota_5h: true,
  pool_quota_7d: true,
  pool_quota_5h_recovered: true,
  pool_quota_7d_recovered: true,
  vm_down: true,
  jev_paused: true,
  jev_resumed: true,
  jev_http_400_burst: true,
  anthropic_400_burst: true,
  account_upstream_error_burst: false,
  platform_error_spike: true,
  server_resource_high: true,
  subscription_expiring: true,
  api_key_expiring: true,
  crag_license_expiring: true,
}

const DEFAULT_ANTI_NOISE: NotifyAntiNoiseConfig = {
  debounce_sec: 120,
  aggregate_window_sec: 30,
  escalation_multiplier: 1.5,
  skip_healthy_digest: true,
  quiet_hours: {
    enabled: false,
    start: '00:00',
    end: '08:00',
    allow_p0: true,
  },
}

const DEFAULT_THRESHOLDS: NotifyThresholdsConfig = {
  anthropic_400_window_min: 10,
  anthropic_400_threshold: 20,
  account_error_window_min: 5,
  account_error_threshold: 5,
  platform_error_rate_pct: 15,
  platform_error_min_req: 30,
  cpu_pct: 90,
  mem_pct: 90,
  disk_pct: 85,
  subscription_expiry_warn_days: 7,
  api_key_expiry_warn_days: 7,
  crag_license_expiry_warn_days: 14,
}

const DEFAULT_REPORTS: NotifyReportsConfig = {
  daily: { enabled: true, cron: '0 9 * * *', skip_if_unchanged: false },
  weekly: { enabled: true, cron: '0 9 * * 1', skip_if_unchanged: false },
  monthly: { enabled: true, cron: '0 9 1 * *', skip_if_unchanged: false },
}

const EVENT_FIELDS: {
  key: keyof NotifyEvents
  label: string
  desc: string
  level: 'P0' | 'P1' | 'P2' | 'INFO'
}[] = [
  {
    key: 'pool_empty',
    label: '账号池清空',
    desc: '可用账号降到 0（立即推送）',
    level: 'P0',
  },
  {
    key: 'vm_down',
    label: 'VM / 节点下线',
    desc: '节点失联、内核故障或运行中的 VM 停止时发送',
    level: 'P0',
  },
  { key: 'pool_low', label: '账号池偏低', desc: '低于最小可用数', level: 'P1' },
  {
    key: 'anthropic_400_burst',
    label: 'Anthropic 上游 400 突增',
    desc: '按上游全量 400（request_attempts）计数触发，并列展示风控审计口径',
    level: 'P1',
  },
  {
    key: 'account_upstream_error_burst',
    label: 'GPT 单账号上游过载',
    desc: '按实际尝试计数，重试成功也保留原账号的错误；不计本地排队、冷却和额度耗尽',
    level: 'P1',
  },
  {
    key: 'platform_error_spike',
    label: '平台错误率飙升',
    desc: '单平台近 5 分钟 SLA 错误率超过阈值',
    level: 'P1',
  },
  {
    key: 'server_resource_high',
    label: '服务器资源高水位',
    desc: '本机或集群节点 CPU / 内存 / 磁盘持续超过阈值',
    level: 'P1',
  },
  {
    key: 'crag_license_expiring',
    label: 'CRAG 授权临期 / 到期',
    desc: 'CRAG 授权进入提前预警天数（≤3 天升 P1，已到期升 P0，每日提醒，续期后自动发恢复通知）',
    level: 'P1',
  },
  {
    key: 'subscription_expiring',
    label: '账号订阅临期 / 到期',
    desc: 'GPT / Claude / Gemini 槽位已配置的订阅到期时间进入预警窗口（≤3 天或已到期升 P1；已过期超过 1 天且此前未提醒过的不补发）',
    level: 'P1',
  },
  {
    key: 'api_key_expiring',
    label: 'API Key 临期 / 到期',
    desc: '已启用的托管 API Key 接近或超过到期时间（≤3 天或已到期升 P1；已过期超过 1 天且此前未提醒过的不补发）',
    level: 'P1',
  },
  {
    key: 'revoked',
    label: '凭证吊销',
    desc: '发现新的吊销账号或当日封禁突增',
    level: 'P1',
  },
  { key: 'invalid', label: '凭证失效', desc: '发现新的失效凭证', level: 'P1' },
  {
    key: 'jev_paused',
    label: '审核密钥暂停',
    desc: '审核密钥因 401 永久暂停或 429/529 进入冷却时发送',
    level: 'P1',
  },
  {
    key: 'jev_http_400_burst',
    label: '审核上游 400 突增',
    desc: '10 分钟内审核上游累计返回 20 次 HTTP 400 时发送',
    level: 'P1',
  },
  {
    key: 'pool_recovered',
    label: '账号池恢复',
    desc: '从低水位恢复（仅对发过告警的事故配对发送）',
    level: 'INFO',
  },
  {
    key: 'jev_resumed',
    label: '审核密钥恢复',
    desc: '暂停或冷却中的审核密钥恢复可用时发送',
    level: 'INFO',
  },
  {
    key: 'digest',
    label: '周期巡检汇总',
    desc: '默认在全健康时静默跳过，仅异常或显式触发时发送',
    level: 'INFO',
  },
  {
    key: 'account_down',
    label: '账号离线',
    desc: '单个账号变为不可用（易产生噪音，默认关闭）',
    level: 'P2',
  },
  {
    key: 'account_up',
    label: '账号上线',
    desc: '单个账号恢复可用',
    level: 'INFO',
  },
]

function parseRecipients(raw: string): string[] {
  return raw
    .split(/[,;\s]+/)
    .map((item) => item.trim())
    .filter(Boolean)
}

function normalizeEmailConfig(
  value: Partial<NotifyEmailConfig> | undefined
): NotifyEmailConfig {
  const to = Array.isArray(value?.to)
    ? value.to.map((item) => String(item).trim()).filter(Boolean)
    : typeof value?.to === 'string'
      ? parseRecipients(value.to)
      : []
  return {
    enabled: false,
    host: '',
    secure: false,
    user: '',
    pass: '',
    from: '',
    ...value,
    port: Number(value?.port) || 587,
    to,
  }
}

type NormalizedNotifyConfig = NotifyConfig & {
  timezone: string
  email: NotifyEmailConfig
  anti_noise: NotifyAntiNoiseConfig
  thresholds: NotifyThresholdsConfig
  reports: NotifyReportsConfig
}

function notifyConfig(value: NotifyConfig | undefined): NormalizedNotifyConfig {
  return {
    enabled: false,
    timezone: 'Asia/Shanghai',
    interval_sec: 60,
    cooldown_sec: 300,
    digest_sec: 21600,
    min_available: 1,
    quota_scope: 'all',
    pool_quota_mode: 'exhausted',
    pool_quota_ratio_pct: 80,
    pool_quota_min_available: 1,
    run_on_start: true,
    console_url: '',
    ...value,
    anti_noise: {
      ...DEFAULT_ANTI_NOISE,
      ...(value?.anti_noise || {}),
      quiet_hours: {
        ...DEFAULT_ANTI_NOISE.quiet_hours,
        ...(value?.anti_noise?.quiet_hours || {}),
      },
    },
    thresholds: {
      ...DEFAULT_THRESHOLDS,
      ...(value?.thresholds || {}),
    },
    reports: {
      daily: { ...DEFAULT_REPORTS.daily, ...(value?.reports?.daily || {}) },
      weekly: { ...DEFAULT_REPORTS.weekly, ...(value?.reports?.weekly || {}) },
      monthly: {
        ...DEFAULT_REPORTS.monthly,
        ...(value?.reports?.monthly || {}),
      },
    },
    events: { ...DEFAULT_EVENTS, ...(value?.events || {}) },
    email: normalizeEmailConfig(value?.email),
    telegram: {
      enabled: false,
      bot_token: '',
      chat_id: '',
      thread_id: '',
      parse_mode: 'HTML',
      proxy_url: '',
      disable_notification_low: true,
      ...(value?.telegram || {}),
    },
    wecom: {
      enabled: false,
      webhook: '',
      mention_all: false,
      ...(value?.wecom || {}),
    },
    feishu: {
      enabled: false,
      webhook: '',
      secret: '',
      ...(value?.feishu || {}),
    },
    dingtalk: {
      enabled: false,
      webhook: '',
      secret: '',
      mention_all: false,
      ...(value?.dingtalk || {}),
    },
  }
}

function NumberField({
  id,
  ariaLabel,
  value,
  min,
  max,
  fallback,
  className = 'w-28',
  onChange,
}: {
  id?: string
  ariaLabel: string
  value: number
  min: number
  max: number
  fallback: number
  className?: string
  onChange: (value: number) => void
}) {
  const [text, setText] = useState<string | null>(null)
  return (
    <Input
      id={id}
      className={`${className} tabular-nums`}
      type='number'
      aria-label={ariaLabel}
      min={min}
      max={max}
      value={text ?? String(value)}
      onChange={(event) => {
        const raw = event.target.value
        setText(raw)
        const n = typingInt(raw)
        if (n !== null && n >= min && n <= max) onChange(n)
      }}
      onBlur={() => {
        if (text === null) return
        const settled = settleInt(text, min, max, fallback)
        setText(null)
        if (settled !== value) onChange(settled)
      }}
    />
  )
}

function QuotaWindowChecks({
  prefix,
  limit5h,
  limit7d,
  rec5h,
  rec7d,
  onToggle,
}: {
  prefix: string
  limit5h: boolean
  limit7d: boolean
  rec5h: boolean
  rec7d: boolean
  onToggle: (
    slot: 'limit5h' | 'limit7d' | 'rec5h' | 'rec7d',
    checked: boolean
  ) => void
}) {
  const chip = (
    slot: 'limit5h' | 'limit7d' | 'rec5h' | 'rec7d',
    label: string,
    ariaLabel: string,
    checked: boolean
  ) => (
    <label
      key={slot}
      className={`inline-flex cursor-pointer items-center gap-1.5 rounded-md border px-2 py-1 text-xs font-medium transition-colors select-none ${
        checked
          ? 'border-primary/40 bg-primary/8 text-foreground'
          : 'border-border bg-background text-muted-foreground hover:text-foreground'
      }`}
    >
      <Checkbox
        checked={checked}
        aria-label={ariaLabel}
        onCheckedChange={(v) => onToggle(slot, v === true)}
      />
      <span>{label}</span>
    </label>
  )

  return (
    <div className='flex max-w-full flex-wrap items-center gap-x-2.5 gap-y-1.5'>
      <div className='flex items-center gap-1.5'>
        <span className='text-xs whitespace-nowrap text-muted-foreground'>
          上限
        </span>
        {chip('limit5h', '5h', `${prefix} 5h 额度上限`, limit5h)}
        {chip('limit7d', '7d', `${prefix} 7d 额度上限`, limit7d)}
      </div>
      <span className='hidden h-4 w-px bg-border sm:inline-block' aria-hidden />
      <div className='flex items-center gap-1.5'>
        <span className='text-xs whitespace-nowrap text-muted-foreground'>
          恢复
        </span>
        {chip('rec5h', '5h', `${prefix} 5h 额度恢复`, rec5h)}
        {chip('rec7d', '7d', `${prefix} 7d 额度恢复`, rec7d)}
      </div>
    </div>
  )
}
QuotaWindowChecks.settingRowControl = false

export function NotifyPane({
  value,
  onChange,
  defaultTab = 'overview',
}: {
  value: NotifyConfig | undefined
  onChange: (next: NotifyConfig) => void
  defaultTab?: NotifyTabKey
}) {
  const [activeTab, setActiveTab] = useState<NotifyTabKey>(defaultTab)
  const tabBaseId = useId()
  const [range, setRange] = useState<'24h' | '7d' | '30d'>('24h')
  const [auditFilter, setAuditFilter] = useState<AuditFilterKey>('')
  const [selectedAudit, setSelectedAudit] = useState<NotifyDeliveryItem | null>(
    null
  )
  const preview = useNotifyPreview()
  const [emailToText, setEmailToText] = useState<string | null>(null)

  const config = notifyConfig(value)
  const email = config.email
  const telegram = config.telegram
  const wecom = config.wecom
  const feishu = config.feishu
  const dingtalk = config.dingtalk
  const antiNoise = config.anti_noise
  const thresholds = config.thresholds
  const reports = config.reports

  const status = useQuery(notifyQueryOptions())
  const efficiency = useQuery(notifyEfficiencyQueryOptions(range))

  const runCheck = useMutation({
    mutationFn: () =>
      api('/api/panel/notify/check', {
        method: 'POST',
        body: JSON.stringify({ digest: false }),
      }),
    onSuccess: async () => {
      toast.success('已完成一次实时巡检并刷新快照')
      await Promise.all([status.refetch(), efficiency.refetch()])
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const sendReport = useMutation({
    mutationFn: (type: 'daily' | 'weekly' | 'monthly') =>
      api('/api/panel/notify/send-report', {
        method: 'POST',
        body: JSON.stringify({ type }),
      }),
    onSuccess: async (_res, type) => {
      const label =
        type === 'daily' ? '日报' : type === 'weekly' ? '周报' : '月报'
      toast.success(`已立即发送${label}`)
      await Promise.all([status.refetch(), efficiency.refetch()])
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const testEmail = useMutation({
    mutationFn: () => {
      if (!email.host.trim()) throw new Error('先填写 SMTP 服务器地址')
      if (!email.from.trim() && !email.user.trim()) {
        throw new Error('先填写发件人地址或 SMTP 用户名')
      }
      const recipients = email.to.filter((item) => item.includes('@'))
      if (!recipients.length) throw new Error('先填写至少一个有效收件人邮箱')
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({
          channel: 'email',
          email: { ...email, to: recipients, enabled: true },
        }),
      })
    },
    onSuccess: async () => {
      toast.success('测试邮件已发送')
      await status.refetch()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const testTelegram = useMutation({
    mutationFn: () => {
      if (!telegram.bot_token.trim() && !telegram.bot_token_set) {
        throw new Error('先填写 Bot token')
      }
      if (!telegram.chat_id.trim()) throw new Error('先填写 Chat ID')
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({
          channel: 'telegram',
          telegram: { ...telegram, enabled: true },
        }),
      })
    },
    onSuccess: async () => {
      toast.success('测试 Telegram 已发送')
      await status.refetch()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const testWecom = useMutation({
    mutationFn: () => {
      if (!wecom.webhook.trim() && !wecom.webhook_set) {
        throw new Error('先填写 Webhook 地址')
      }
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({
          channel: 'wecom',
          wecom: { ...wecom, enabled: true },
        }),
      })
    },
    onSuccess: async () => {
      toast.success('测试企业微信已发送')
      await status.refetch()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const testFeishu = useMutation({
    mutationFn: () => {
      if (!feishu.webhook.trim() && !feishu.webhook_set) {
        throw new Error('先填写飞书 Webhook 地址')
      }
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({ channel: 'feishu', feishu }),
      })
    },
    onSuccess: async () => {
      toast.success('测试飞书已发送')
      await status.refetch()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const testDingtalk = useMutation({
    mutationFn: () => {
      if (!dingtalk.webhook.trim() && !dingtalk.webhook_set) {
        throw new Error('先填写钉钉 Webhook 地址')
      }
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({ channel: 'dingtalk', dingtalk }),
      })
    },
    onSuccess: async () => {
      toast.success('测试钉钉已发送')
      await status.refetch()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const patch = (next: Partial<NotifyConfig>) =>
    onChange({ ...config, ...next })
  const patchEmail = (next: Partial<NotifyEmailConfig>) =>
    patch({ email: { ...email, ...next } })
  const patchTelegram = (next: Partial<NotifyTelegramConfig>) =>
    patch({ telegram: { ...telegram, ...next } })
  const patchWecom = (next: Partial<NotifyWecomConfig>) =>
    patch({ wecom: { ...wecom, ...next } })
  const patchFeishu = (next: Partial<NotifyFeishuConfig>) =>
    patch({ feishu: { ...feishu, ...next } })
  const patchDingtalk = (next: Partial<NotifyDingtalkConfig>) =>
    patch({ dingtalk: { ...dingtalk, ...next } })
  const patchEvent = (key: keyof NotifyEvents, enabled: boolean) =>
    patch({ events: { ...config.events, [key]: enabled } })
  const patchAntiNoise = (next: Partial<NotifyAntiNoiseConfig>) =>
    patch({ anti_noise: { ...antiNoise, ...next } })
  const patchQuietHours = (
    next: Partial<NotifyAntiNoiseConfig['quiet_hours']>
  ) =>
    patchAntiNoise({
      quiet_hours: { ...antiNoise.quiet_hours, ...next },
    })
  const patchThresholds = (next: Partial<NotifyThresholdsConfig>) =>
    patch({ thresholds: { ...thresholds, ...next } })
  const patchReport = (
    key: keyof NotifyReportsConfig,
    next: Partial<NotifyReportSchedule>
  ) =>
    patch({
      reports: {
        ...reports,
        [key]: { ...reports[key], ...next },
      },
    })

  const kpi = efficiency.data?.kpi || status.data?.summary_24h || null
  const noisePct = kpi ? Math.round(kpi.noise_reduction_rate * 1000) / 10 : 0
  const successPct = kpi
    ? Math.round(kpi.delivery_success_rate * 1000) / 10
    : 100
  const activeIncidents =
    kpi?.active_incidents ?? status.data?.active_incidents ?? 0
  const failedCount = kpi?.failed ?? 0

  return (
    <div className='space-y-4'>
      {/* Permanent 4-Column Efficiency KPI Strip */}
      <div className='grid grid-cols-2 gap-3 lg:grid-cols-4'>
        <Card>
          <CardContent className='p-3.5'>
            <div className='text-xs text-muted-foreground'>
              有效推送 / 总评估 ({range})
            </div>
            <div className='mt-1.5 text-xl font-semibold tracking-tight tabular-nums'>
              {kpi?.sent ?? 0}
              <span className='mx-1 text-sm font-normal text-muted-foreground'>
                /
              </span>
              <span className='text-base font-medium text-muted-foreground'>
                {kpi?.total_evaluated ?? 0}
              </span>
            </div>
            <div className='mt-1 text-[11px] text-muted-foreground tabular-nums'>
              已降噪 {kpi?.noise_reduced ?? 0} 次（合并 {kpi?.merged ?? 0}）
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardContent className='p-3.5'>
            <div className='text-xs text-muted-foreground'>降噪比</div>
            <div
              className='mt-1.5 text-xl font-semibold tracking-tight tabular-nums'
              style={{ color: 'var(--status-ok)' }}
            >
              {noisePct.toFixed(1)}%
            </div>
            <div className='mt-2 h-1.5 w-full overflow-hidden rounded-full bg-muted'>
              <div
                className='h-full rounded-full transition-all'
                style={{
                  width: `${Math.min(100, Math.max(0, noisePct))}%`,
                  backgroundColor: 'var(--status-ok)',
                }}
              />
            </div>
          </CardContent>
        </Card>

        <Card
          className={
            failedCount > 0
              ? 'border-destructive/40 transition-colors hover:bg-destructive/5'
              : ''
          }
        >
          {failedCount > 0 ? (
            <button
              type='button'
              className='block w-full rounded-xl text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
              aria-label={`送达成功率 ${successPct.toFixed(1)}%，失败 ${failedCount} 次，点击查看失败日志`}
              onClick={() => {
                setAuditFilter('failed')
                setActiveTab('channels')
              }}
            >
              <CardContent className='p-3.5'>
                <div className='text-xs text-muted-foreground'>送达成功率</div>
                <div
                  className='mt-1.5 text-xl font-semibold tracking-tight tabular-nums'
                  style={{ color: 'var(--status-bad)' }}
                >
                  {successPct.toFixed(1)}%
                </div>
                <div className='mt-1 text-[11px] text-muted-foreground tabular-nums'>
                  失败 {failedCount} 次 · 点击查看失败日志
                </div>
              </CardContent>
            </button>
          ) : (
            <CardContent className='p-3.5'>
              <div className='text-xs text-muted-foreground'>送达成功率</div>
              <div
                className='mt-1.5 text-xl font-semibold tracking-tight tabular-nums'
                style={{ color: 'var(--status-ok)' }}
              >
                {successPct.toFixed(1)}%
              </div>
              <div className='mt-1 text-[11px] text-muted-foreground tabular-nums'>
                无发送失败记录
              </div>
            </CardContent>
          )}
        </Card>

        <Card>
          <CardContent className='p-3.5'>
            <div className='text-xs text-muted-foreground'>当前活跃事故</div>
            <div className='mt-1.5 flex items-center gap-2'>
              <span className='text-xl font-semibold tracking-tight tabular-nums'>
                {activeIncidents}
              </span>
              <StatusMark
                tone={
                  activeIncidents > 0
                    ? { key: 'active-inc', cls: 'bad', text: '告警中' }
                    : { key: 'active-ok', cls: 'ok', text: '全部正常' }
                }
                variant='pill'
              />
            </div>
            <div className='mt-1 text-[11px] text-muted-foreground tabular-nums'>
              上次巡检 {fmtExpiresAt(status.data?.last_run_at)}
            </div>
          </CardContent>
        </Card>
      </div>

      {/* Compact Channel Readiness & Quick Actions Bar */}
      <Card>
        <CardContent className='flex flex-wrap items-center justify-between gap-3 py-3'>
          <div className='flex flex-wrap items-center gap-2 text-xs'>
            <StatusMark
              tone={
                status.data?.channels?.telegram
                  ? {
                      key: 'telegram-ready',
                      cls: 'ok',
                      text: 'Telegram 已就绪',
                    }
                  : {
                      key: 'telegram-missing',
                      cls: 'none',
                      text: 'Telegram 未就绪',
                    }
              }
              variant='pill'
            />
            <StatusMark
              tone={
                status.data?.channels?.email
                  ? { key: 'email-ready', cls: 'ok', text: '邮件已就绪' }
                  : { key: 'email-missing', cls: 'none', text: '邮件未就绪' }
              }
              variant='pill'
            />
            <StatusMark
              tone={
                status.data?.channels?.wecom
                  ? { key: 'wecom-ready', cls: 'ok', text: '企业微信已就绪' }
                  : {
                      key: 'wecom-missing',
                      cls: 'none',
                      text: '企业微信未就绪',
                    }
              }
              variant='pill'
            />
            <StatusMark
              tone={
                status.data?.channels?.feishu
                  ? { key: 'feishu-ready', cls: 'ok', text: '飞书已就绪' }
                  : { key: 'feishu-missing', cls: 'none', text: '飞书未就绪' }
              }
              variant='pill'
            />
            <StatusMark
              tone={
                status.data?.channels?.dingtalk
                  ? { key: 'dingtalk-ready', cls: 'ok', text: '钉钉已就绪' }
                  : { key: 'dingtalk-missing', cls: 'none', text: '钉钉未就绪' }
              }
              variant='pill'
            />
          </div>
          <div className='flex items-center gap-2'>
            <Button
              type='button'
              variant='outline'
              size='sm'
              loading={runCheck.isPending}
              onClick={() => runCheck.mutate()}
            >
              <Play className='mr-1.5 h-3.5 w-3.5' />
              立即巡检
            </Button>
            <Button
              type='button'
              variant='outline'
              size='sm'
              loading={status.isFetching || efficiency.isFetching}
              onClick={() => {
                status.refetch()
                efficiency.refetch()
              }}
            >
              <RefreshCw className='mr-1.5 h-3.5 w-3.5' />
              刷新状态
            </Button>
          </div>
        </CardContent>
        {(status.error || status.data?.last_error) && (
          <CardContent className='space-y-1 border-t pt-2.5 pb-3'>
            {status.error ? (
              <p role='alert' className='text-xs text-destructive'>
                无法读取通知状态：{(status.error as Error).message}
              </p>
            ) : null}
            {status.data?.last_error ? (
              <p role='alert' className='text-xs text-destructive'>
                上次错误：{status.data.last_error}
              </p>
            ) : null}
          </CardContent>
        )}
      </Card>

      {/* 4 Semantic Tabs */}
      <div
        className='flex flex-wrap gap-1 border-b pb-2'
        role='tablist'
        aria-label='通知工作台分区'
      >
        {TABS.map((tab, idx) => (
          <button
            key={tab.key}
            id={`${tabBaseId}-tab-${tab.key}`}
            type='button'
            role='tab'
            tabIndex={activeTab === tab.key ? 0 : -1}
            aria-controls={`${tabBaseId}-panel-${tab.key}`}
            aria-selected={activeTab === tab.key}
            onClick={() => setActiveTab(tab.key)}
            onKeyDown={(e) =>
              handleRovingKeyDown(
                e,
                TABS.map((t) => t.key),
                idx,
                setActiveTab,
                { vertical: false }
              )
            }
            className={`min-h-8 rounded-md px-3 py-1.5 text-xs font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring pointer-coarse:min-h-11 ${
              activeTab === tab.key
                ? 'bg-primary text-primary-foreground shadow-xs'
                : 'text-muted-foreground hover:bg-muted hover:text-foreground'
            }`}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {/* Tab 1: Efficiency Overview */}
      {activeTab === 'overview' ? (
        <div
          id={`${tabBaseId}-panel-overview`}
          role='tabpanel'
          aria-labelledby={`${tabBaseId}-tab-overview`}
          className='animate-settings-pane-in'
        >
          <NotifyEfficiencyPanel
            range={range}
            onRangeChange={setRange}
            efficiency={efficiency.data}
            isLoading={efficiency.isLoading}
            isError={efficiency.isError}
            errorMessage={
              efficiency.error instanceof Error
                ? efficiency.error.message
                : undefined
            }
            onRetry={() => efficiency.refetch()}
            snapshot={status.data?.snapshot}
            enabled={config.enabled}
            onJumpToChannels={() => setActiveTab('channels')}
          />
        </div>
      ) : null}

      {/* Tab 2: Scheduled Reports & Live Preview */}
      {activeTab === 'reports' ? (
        <div
          id={`${tabBaseId}-panel-reports`}
          role='tabpanel'
          aria-labelledby={`${tabBaseId}-tab-reports`}
          className='animate-settings-pane-in grid gap-4 xl:grid-cols-12'
        >
          <div className='space-y-4 xl:col-span-6'>
            {(
              [
                {
                  key: 'daily',
                  title: '运维日报',
                  desc: '每日定时推送三平台账号五态、今日消耗、实时 RPM、Anthropic 400 双口径与服务器状态',
                },
                {
                  key: 'weekly',
                  title: '运维周报',
                  desc: '每周汇总近 7 天平台消耗、错误与 SLA 趋势',
                },
                {
                  key: 'monthly',
                  title: '运维月报',
                  desc: '每月汇总近 30 天消耗与稳定性概况',
                },
              ] as const
            ).map((item) => {
              const spec = reports[item.key]
              const nextAt = status.data?.next_reports?.[item.key]
              return (
                <Card key={item.key}>
                  <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 pb-2'>
                    <div>
                      <CardTitle className='text-sm font-medium'>
                        {item.title}
                      </CardTitle>
                      <p className='mt-0.5 text-xs text-muted-foreground'>
                        {item.desc}
                      </p>
                    </div>
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      loading={
                        sendReport.isPending &&
                        sendReport.variables === item.key
                      }
                      disabled={sendReport.isPending}
                      onClick={() => sendReport.mutate(item.key)}
                    >
                      <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                      立即发送一次<span className='sr-only'> {item.title}</span>
                    </Button>
                  </CardHeader>
                  <CardContent className='divide-y'>
                    <SettingRow
                      label={`启用${item.title}`}
                      desc={
                        nextAt
                          ? `下次计划：${fmtExpiresAt(nextAt)}（${config.timezone}）`
                          : `时区：${config.timezone}`
                      }
                    >
                      <Switch
                        checked={spec.enabled}
                        aria-label={`启用${item.title}`}
                        onCheckedChange={(enabled) =>
                          patchReport(item.key, { enabled })
                        }
                      />
                    </SettingRow>
                    <SettingRow
                      label='Cron 表达式'
                      desc='标准 5 段 Cron（分 时 日 月 周）'
                    >
                      <Input
                        aria-label={`${item.title} Cron`}
                        className='w-44 font-mono text-xs tabular-nums'
                        maxLength={64}
                        value={spec.cron}
                        onChange={(e) =>
                          patchReport(item.key, { cron: e.target.value })
                        }
                      />
                    </SettingRow>
                    <SettingRow
                      label='无变化静默跳过'
                      desc='周期内零异常且零消耗时跳过发送（默认关闭，按时发送）'
                    >
                      <Switch
                        checked={spec.skip_if_unchanged}
                        aria-label={`${item.title} 无变化跳过`}
                        onCheckedChange={(skip_if_unchanged) =>
                          patchReport(item.key, { skip_if_unchanged })
                        }
                      />
                    </SettingRow>
                  </CardContent>
                </Card>
              )
            })}
          </div>

          <div className='xl:col-span-6'>
            <NotifyPreviewCard
              previewType={preview.previewType}
              onPreviewTypeChange={preview.setPreviewType}
              previewEntries={preview.entries}
              onEnsurePreview={preview.ensurePreview}
              onRefreshPreview={preview.refreshPreview}
            />
          </div>
        </div>
      ) : null}

      {/* Tab 3: Alert Thresholds & Anti-Noise Policy */}
      {activeTab === 'rules' ? (
        <div
          id={`${tabBaseId}-panel-rules`}
          role='tabpanel'
          aria-labelledby={`${tabBaseId}-tab-rules`}
          className='animate-settings-pane-in space-y-4'
        >
          <Card>
            <CardHeader>
              <CardTitle>通知总闸与 7 级防噪策略</CardTitle>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow
                label='启用通知'
                desc='按账号池、平台异常与服务器状态发送通知'
              >
                <Switch
                  checked={config.enabled}
                  aria-label='启用通知'
                  onCheckedChange={(enabled) => patch({ enabled })}
                />
              </SettingRow>
              <SettingRow
                label='业务时区'
                desc='用于日报/周报/月报触发及静默时段判定'
              >
                <Input
                  aria-label='业务时区'
                  className='w-56 font-mono text-xs'
                  maxLength={64}
                  placeholder='Asia/Shanghai'
                  value={config.timezone}
                  onChange={(e) => patch({ timezone: e.target.value })}
                />
              </SettingRow>
              <SettingRow
                label='防抖持续时长（秒）'
                desc='0–3600，默认 120；非 P0 异常需持续满该时长才告警，瞬时抖动自动拦截'
              >
                <NumberField
                  ariaLabel='防抖持续时长（秒）'
                  value={antiNoise.debounce_sec}
                  min={0}
                  max={3600}
                  fallback={120}
                  onChange={(debounce_sec) => patchAntiNoise({ debounce_sec })}
                />
              </SettingRow>
              <SettingRow
                label='通知冷却（秒）'
                desc='30–86400，默认 300；冷却期内仅严重度跃迁或恶化达标时才重推'
              >
                <NumberField
                  ariaLabel='通知冷却（秒）'
                  value={config.cooldown_sec}
                  min={30}
                  max={86400}
                  fallback={300}
                  onChange={(cooldown_sec) => patch({ cooldown_sec })}
                />
              </SettingRow>
              <SettingRow
                label='同窗聚合窗口（秒）'
                desc='0–600，默认 30；同批触发的多项事故自动合并为 1 张聚合事故卡'
              >
                <NumberField
                  ariaLabel='同窗聚合窗口（秒）'
                  value={antiNoise.aggregate_window_sec}
                  min={0}
                  max={600}
                  fallback={30}
                  onChange={(aggregate_window_sec) =>
                    patchAntiNoise({ aggregate_window_sec })
                  }
                />
              </SettingRow>
              <SettingRow
                label='全健康时跳过冗余巡检汇总'
                desc='推荐开启：巡检无异常时静默跳过常规 digest，消除无效心跳轰炸'
              >
                <Switch
                  checked={antiNoise.skip_healthy_digest}
                  aria-label='全健康时跳过冗余巡检汇总'
                  onCheckedChange={(skip_healthy_digest) =>
                    patchAntiNoise({ skip_healthy_digest })
                  }
                />
              </SettingRow>
              <SettingRow
                label='静默时段（DND）'
                desc='静默时段内拦截 P1/P2 告警，避免夜间打扰'
              >
                <div className='flex flex-wrap items-center gap-2'>
                  <Switch
                    checked={antiNoise.quiet_hours.enabled}
                    aria-label='启用静默时段'
                    onCheckedChange={(enabled) => patchQuietHours({ enabled })}
                  />
                  <Input
                    aria-label='静默开始时间'
                    type='time'
                    className='w-28 tabular-nums'
                    value={antiNoise.quiet_hours.start}
                    onChange={(e) => patchQuietHours({ start: e.target.value })}
                  />
                  <span className='text-xs text-muted-foreground'>至</span>
                  <Input
                    aria-label='静默结束时间'
                    type='time'
                    className='w-28 tabular-nums'
                    value={antiNoise.quiet_hours.end}
                    onChange={(e) => patchQuietHours({ end: e.target.value })}
                  />
                </div>
              </SettingRow>
              <SettingRow
                label='静默时段允许 P0 穿透'
                desc='账号池清空或节点失联等 P0 严重事故不受 DND 静默限制'
              >
                <Switch
                  checked={antiNoise.quiet_hours.allow_p0}
                  aria-label='静默时段允许 P0 穿透'
                  onCheckedChange={(allow_p0) => patchQuietHours({ allow_p0 })}
                />
              </SettingRow>
              <SettingRow label='检查间隔（秒）' desc='15–86400，默认 60'>
                <NumberField
                  ariaLabel='检查间隔（秒）'
                  value={config.interval_sec}
                  min={15}
                  max={86400}
                  fallback={60}
                  onChange={(interval_sec) => patch({ interval_sec })}
                />
              </SettingRow>
              <SettingRow label='汇报间隔（秒）' desc='300–86400，默认 21600'>
                <NumberField
                  ariaLabel='汇报间隔（秒）'
                  value={config.digest_sec}
                  min={300}
                  max={86400}
                  fallback={21600}
                  onChange={(digest_sec) => patch({ digest_sec })}
                />
              </SettingRow>
              <SettingRow
                label='最小可用数'
                desc='1–1000，低于该数量触发账号池偏低'
              >
                <NumberField
                  ariaLabel='最小可用数'
                  value={config.min_available}
                  min={1}
                  max={1000}
                  fallback={1}
                  onChange={(min_available) => patch({ min_available })}
                />
              </SettingRow>
              <SettingRow
                label='启动即检查'
                desc='网关重启后立即检查一次账号池和 VM / 节点'
              >
                <Switch
                  checked={config.run_on_start}
                  aria-label='启动即检查'
                  onCheckedChange={(run_on_start) => patch({ run_on_start })}
                />
              </SettingRow>
              <SettingRow
                label='控制台地址'
                desc='通知消息中的回跳链接，留空使用后端地址'
              >
                <Input
                  aria-label='控制台地址'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={200}
                  placeholder='https://panel.example.com/cc'
                  value={config.console_url}
                  onChange={(event) =>
                    patch({ console_url: event.target.value })
                  }
                />
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>异常指标阈值</CardTitle>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow
                label='Anthropic 400 告警阈值'
                desc='按上游全量 400（request_attempts）在滑动窗口内的累计次数触发'
              >
                <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                  <span>窗口(分)</span>
                  <NumberField
                    ariaLabel='Anthropic 400 窗口（分钟）'
                    value={thresholds.anthropic_400_window_min}
                    min={1}
                    max={120}
                    fallback={10}
                    onChange={(anthropic_400_window_min) =>
                      patchThresholds({ anthropic_400_window_min })
                    }
                  />
                  <span>次数≥</span>
                  <NumberField
                    ariaLabel='Anthropic 400 阈值'
                    value={thresholds.anthropic_400_threshold}
                    min={1}
                    max={10000}
                    fallback={20}
                    onChange={(anthropic_400_threshold) =>
                      patchThresholds({ anthropic_400_threshold })
                    }
                  />
                </div>
              </SettingRow>
              <SettingRow
                label='GPT 单账号过载阈值'
                desc='同一账号在滚动窗口内达到指定次数时提醒'
              >
                <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                  <span>窗口(分钟)</span>
                  <NumberField
                    ariaLabel='GPT 账号过载窗口'
                    value={thresholds.account_error_window_min ?? 5}
                    min={1}
                    max={60}
                    fallback={5}
                    onChange={(account_error_window_min) =>
                      patchThresholds({ account_error_window_min })
                    }
                  />
                  <span>次数≥</span>
                  <NumberField
                    ariaLabel='GPT 账号过载次数'
                    value={thresholds.account_error_threshold ?? 5}
                    min={1}
                    max={10000}
                    fallback={5}
                    onChange={(account_error_threshold) =>
                      patchThresholds({ account_error_threshold })
                    }
                  />
                </div>
              </SettingRow>
              <SettingRow
                label='平台 5m 错误率阈值'
                desc='单平台 5 分钟内错误率与最小请求基数同时满足时触发'
              >
                <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                  <span>错误率(%)</span>
                  <NumberField
                    ariaLabel='平台错误率阈值（%）'
                    value={thresholds.platform_error_rate_pct}
                    min={1}
                    max={100}
                    fallback={15}
                    onChange={(platform_error_rate_pct) =>
                      patchThresholds({ platform_error_rate_pct })
                    }
                  />
                  <span>最小请求</span>
                  <NumberField
                    ariaLabel='平台错误率最小请求数'
                    value={thresholds.platform_error_min_req}
                    min={1}
                    max={100000}
                    fallback={30}
                    onChange={(platform_error_min_req) =>
                      patchThresholds({ platform_error_min_req })
                    }
                  />
                </div>
              </SettingRow>
              <SettingRow
                label='服务器 CPU / 内存 / 磁盘阈值（%）'
                desc='持续 180 秒超过阈值触发告警，≥95% 自动升 P0'
              >
                <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                  <span>CPU</span>
                  <NumberField
                    ariaLabel='CPU 阈值（%）'
                    value={thresholds.cpu_pct}
                    min={10}
                    max={100}
                    fallback={90}
                    onChange={(cpu_pct) => patchThresholds({ cpu_pct })}
                  />
                  <span>MEM</span>
                  <NumberField
                    ariaLabel='内存阈值（%）'
                    value={thresholds.mem_pct}
                    min={10}
                    max={100}
                    fallback={90}
                    onChange={(mem_pct) => patchThresholds({ mem_pct })}
                  />
                  <span>DISK</span>
                  <NumberField
                    ariaLabel='磁盘阈值（%）'
                    value={thresholds.disk_pct}
                    min={10}
                    max={100}
                    fallback={85}
                    onChange={(disk_pct) => patchThresholds({ disk_pct })}
                  />
                </div>
              </SettingRow>
              <SettingRow
                label='到期提前预警阈值（天）'
                desc='进入预警窗口后每日最多提醒一次，已到期的不再重复；≤3 天自动升 P1，CRAG 授权到期升 P0；续期后自动发送恢复通知'
              >
                <div className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'>
                  <span>账号订阅</span>
                  <NumberField
                    ariaLabel='账号订阅提前预警天数'
                    value={thresholds.subscription_expiry_warn_days ?? 7}
                    min={1}
                    max={365}
                    fallback={7}
                    onChange={(subscription_expiry_warn_days) =>
                      patchThresholds({ subscription_expiry_warn_days })
                    }
                  />
                  <span>API Key</span>
                  <NumberField
                    ariaLabel='API Key 提前预警天数'
                    value={thresholds.api_key_expiry_warn_days ?? 7}
                    min={1}
                    max={365}
                    fallback={7}
                    onChange={(api_key_expiry_warn_days) =>
                      patchThresholds({ api_key_expiry_warn_days })
                    }
                  />
                  <span>CRAG 授权</span>
                  <NumberField
                    ariaLabel='CRAG 授权提前预警天数'
                    value={thresholds.crag_license_expiry_warn_days ?? 14}
                    min={1}
                    max={365}
                    fallback={14}
                    onChange={(crag_license_expiry_warn_days) =>
                      patchThresholds({ crag_license_expiry_warn_days })
                    }
                  />
                </div>
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>额度通知</CardTitle>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow
                label='触发口径'
                desc='5h / 7d 限制判定包含安全线，还是仅 100% 硬上限'
              >
                <Select
                  value={config.quota_scope ?? 'all'}
                  onValueChange={(next) =>
                    patch({ quota_scope: next as NotifyQuotaScope })
                  }
                >
                  <SelectTrigger className='w-48' aria-label='触发口径'>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value='all'>安全线 + 硬上限</SelectItem>
                    <SelectItem value='hard_only'>仅 100% 硬上限</SelectItem>
                  </SelectContent>
                </Select>
              </SettingRow>
              <SettingRow
                label='单账号额度'
                desc='单个账号触达或解除 5h / 7d 限制'
              >
                <QuotaWindowChecks
                  prefix='单账号'
                  limit5h={config.events.account_quota_5h}
                  limit7d={config.events.account_quota_7d}
                  rec5h={config.events.account_quota_5h_recovered}
                  rec7d={config.events.account_quota_7d_recovered}
                  onToggle={(slot, checked) => {
                    const map = {
                      limit5h: 'account_quota_5h',
                      limit7d: 'account_quota_7d',
                      rec5h: 'account_quota_5h_recovered',
                      rec7d: 'account_quota_7d_recovered',
                    } as const
                    patchEvent(map[slot], checked)
                  }}
                />
              </SettingRow>
              <SettingRow
                label='分组池额度'
                desc='分组池触发判定与 5h / 7d 上限、恢复通知'
              >
                <div className='flex max-w-full flex-col items-start gap-2 sm:flex-row sm:flex-wrap sm:items-center sm:justify-end'>
                  <div className='flex flex-wrap items-center gap-2'>
                    <Select
                      value={config.pool_quota_mode ?? 'exhausted'}
                      onValueChange={(next) =>
                        patch({ pool_quota_mode: next as NotifyPoolQuotaMode })
                      }
                    >
                      <SelectTrigger className='w-36' aria-label='分组池判定'>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='exhausted'>全部不可接单</SelectItem>
                        <SelectItem value='ratio'>受限比例达到</SelectItem>
                        <SelectItem value='min_available'>
                          可接单数低于
                        </SelectItem>
                      </SelectContent>
                    </Select>
                    {(config.pool_quota_mode ?? 'exhausted') === 'ratio' ? (
                      <div className='flex items-center gap-1'>
                        <NumberField
                          className='w-20'
                          ariaLabel='分组池受限比例（%）'
                          value={config.pool_quota_ratio_pct ?? 80}
                          min={1}
                          max={100}
                          fallback={80}
                          onChange={(pool_quota_ratio_pct) =>
                            patch({ pool_quota_ratio_pct })
                          }
                        />
                        <span className='text-xs text-muted-foreground'>%</span>
                      </div>
                    ) : null}
                    {(config.pool_quota_mode ?? 'exhausted') ===
                    'min_available' ? (
                      <div className='flex items-center gap-1'>
                        <NumberField
                          className='w-20'
                          ariaLabel='分组池最小可接单数'
                          value={config.pool_quota_min_available ?? 1}
                          min={1}
                          max={1000}
                          fallback={1}
                          onChange={(pool_quota_min_available) =>
                            patch({ pool_quota_min_available })
                          }
                        />
                        <span className='text-xs text-muted-foreground'>
                          个
                        </span>
                      </div>
                    ) : null}
                  </div>
                  <span
                    className='hidden h-4 w-px bg-border sm:inline-block'
                    aria-hidden
                  />
                  <QuotaWindowChecks
                    prefix='分组池'
                    limit5h={config.events.pool_quota_5h}
                    limit7d={config.events.pool_quota_7d}
                    rec5h={config.events.pool_quota_5h_recovered}
                    rec7d={config.events.pool_quota_7d_recovered}
                    onToggle={(slot, checked) => {
                      const map = {
                        limit5h: 'pool_quota_5h',
                        limit7d: 'pool_quota_7d',
                        rec5h: 'pool_quota_5h_recovered',
                        rec7d: 'pool_quota_7d_recovered',
                      } as const
                      patchEvent(map[slot], checked)
                    }}
                  />
                </div>
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>事件开关矩阵</CardTitle>
            </CardHeader>
            <CardContent className='divide-y'>
              {EVENT_FIELDS.map((field) => (
                <SettingRow
                  key={field.key}
                  label={`${field.label} [${field.level}]`}
                  desc={field.desc}
                >
                  <Switch
                    checked={Boolean(config.events[field.key])}
                    aria-label={field.label}
                    onCheckedChange={(enabled) =>
                      patchEvent(field.key, enabled)
                    }
                  />
                </SettingRow>
              ))}
            </CardContent>
          </Card>
        </div>
      ) : null}

      {/* Tab 4: Channels & Delivery Audit Log */}
      {activeTab === 'channels' ? (
        <div
          id={`${tabBaseId}-panel-channels`}
          role='tabpanel'
          aria-labelledby={`${tabBaseId}-tab-channels`}
          className='animate-settings-pane-in space-y-4'
        >
          <Card>
            <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-3'>
              <CardTitle>Telegram Bot（单向高质量推送）</CardTitle>
              <Button
                variant='outline'
                size='sm'
                loading={testTelegram.isPending}
                onClick={() => testTelegram.mutate()}
              >
                <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                发送测试<span className='sr-only'> Telegram</span>
              </Button>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow
                label='启用 Telegram'
                desc='保存后纳入定时报告与实时告警通道'
              >
                <Switch
                  checked={telegram.enabled}
                  aria-label='启用 Telegram'
                  onCheckedChange={(enabled) => patchTelegram({ enabled })}
                />
              </SettingRow>
              <SettingRow
                label='Bot token'
                desc={
                  telegram.bot_token_set
                    ? '已保存；留空不会覆盖现有 token'
                    : '从 BotFather 获取，保存后不再回显'
                }
              >
                <Input
                  aria-label='Bot token'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  maxLength={500}
                  placeholder={
                    telegram.bot_token_set ? '已保存，留空不改' : '123456:AA…'
                  }
                  value={telegram.bot_token}
                  onChange={(event) =>
                    patchTelegram({ bot_token: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow
                label='Chat ID'
                desc='个人 ID 或以 -100 开头的群组 ID'
              >
                <Input
                  aria-label='Chat ID'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={80}
                  placeholder='-100…'
                  value={telegram.chat_id}
                  onChange={(event) =>
                    patchTelegram({ chat_id: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow
                label='Topic Thread ID（选填）'
                desc='超级群组启用话题（Topics）时指定目标话题 ID'
              >
                <Input
                  aria-label='Telegram Topic Thread ID'
                  className='w-44 tabular-nums'
                  maxLength={32}
                  placeholder='例如 42'
                  value={telegram.thread_id || ''}
                  onChange={(event) =>
                    patchTelegram({ thread_id: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow
                label='代理地址（选填）'
                desc={
                  telegram.proxy_url_has_auth
                    ? '已保存含认证信息的代理；留空保留原值'
                    : '支持 http://、https://、socks5://、socks5h://，国内机直连 TG 不可达时填写'
                }
              >
                <Input
                  aria-label='Telegram 代理地址'
                  className='w-full max-w-full min-w-0 font-mono text-xs sm:w-80'
                  maxLength={500}
                  placeholder='socks5h://127.0.0.1:1080'
                  value={telegram.proxy_url || ''}
                  onChange={(event) =>
                    patchTelegram({
                      proxy_url: event.target.value,
                      clear_proxy_url: false,
                    })
                  }
                />
              </SettingRow>
              <SettingRow
                label='低优消息静音推送'
                desc='日报/周报/月报及 P2/INFO 通知以静音模式投递，不触发手机强提醒'
              >
                <Switch
                  checked={telegram.disable_notification_low !== false}
                  aria-label='低优消息静音推送'
                  onCheckedChange={(disable_notification_low) =>
                    patchTelegram({ disable_notification_low })
                  }
                />
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-3'>
              <CardTitle>企业微信群机器人</CardTitle>
              <Button
                variant='outline'
                size='sm'
                loading={testWecom.isPending}
                onClick={() => testWecom.mutate()}
              >
                <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                发送测试<span className='sr-only'> 企业微信</span>
              </Button>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow label='启用企业微信' desc='保存后纳入定时通知通道'>
                <Switch
                  checked={wecom.enabled}
                  aria-label='启用企业微信'
                  onCheckedChange={(enabled) => patchWecom({ enabled })}
                />
              </SettingRow>
              <SettingRow
                label='Webhook'
                desc={
                  wecom.webhook_set
                    ? '已保存；留空不会覆盖现有地址'
                    : '群设置 → 群机器人 → 复制 Webhook 地址（或只填 key），保存后不再回显'
                }
              >
                <Input
                  aria-label='企业微信 Webhook'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  maxLength={500}
                  placeholder={
                    wecom.webhook_set
                      ? '已保存，留空不改'
                      : 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…'
                  }
                  value={wecom.webhook}
                  onChange={(event) =>
                    patchWecom({ webhook: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow label='@所有人' desc='通知消息提醒群内所有成员'>
                <Switch
                  checked={wecom.mention_all}
                  aria-label='企业微信 @所有人'
                  onCheckedChange={(mention_all) => patchWecom({ mention_all })}
                />
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-3'>
              <CardTitle>飞书 / Lark 群自定义机器人</CardTitle>
              <Button
                variant='outline'
                size='sm'
                loading={testFeishu.isPending}
                onClick={() => testFeishu.mutate()}
              >
                <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                发送测试<span className='sr-only'> 飞书</span>
              </Button>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow label='启用飞书' desc='保存后发送已启用的通知事件'>
                <Switch
                  checked={feishu.enabled}
                  aria-label='启用飞书'
                  onCheckedChange={(enabled) => patchFeishu({ enabled })}
                />
              </SettingRow>
              <SettingRow
                label='Webhook'
                desc={
                  feishu.webhook_set
                    ? '已保存，留空保留'
                    : '填写飞书或 Lark 群自定义机器人的完整 Webhook 地址'
                }
              >
                <Input
                  aria-label='飞书 Webhook'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  maxLength={500}
                  placeholder={
                    feishu.webhook_set
                      ? '已保存，留空保留'
                      : 'https://open.feishu.cn/open-apis/bot/v2/hook/…'
                  }
                  value={feishu.webhook}
                  onChange={(event) =>
                    patchFeishu({ webhook: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow label='签名密钥' desc='群机器人启用签名校验时填写'>
                <Input
                  aria-label='飞书签名密钥'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  placeholder={
                    feishu.secret_set && !feishu.clear_secret
                      ? '已保存，留空保留'
                      : '选填'
                  }
                  value={feishu.secret}
                  disabled={feishu.clear_secret}
                  onChange={(event) =>
                    patchFeishu({ secret: event.target.value })
                  }
                />
              </SettingRow>
              {feishu.secret_set ? (
                <SettingRow label='移除已保存的签名密钥'>
                  <Switch
                    checked={feishu.clear_secret === true}
                    aria-label='移除飞书签名密钥'
                    onCheckedChange={(clear_secret) =>
                      patchFeishu({ clear_secret, secret: '' })
                    }
                  />
                </SettingRow>
              ) : null}
            </CardContent>
          </Card>

          <Card>
            <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-3'>
              <CardTitle>钉钉群自定义机器人</CardTitle>
              <Button
                variant='outline'
                size='sm'
                loading={testDingtalk.isPending}
                onClick={() => testDingtalk.mutate()}
              >
                <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                发送测试<span className='sr-only'> 钉钉</span>
              </Button>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow label='启用钉钉' desc='保存后发送已启用的通知事件'>
                <Switch
                  checked={dingtalk.enabled}
                  aria-label='启用钉钉'
                  onCheckedChange={(enabled) => patchDingtalk({ enabled })}
                />
              </SettingRow>
              <SettingRow
                label='Webhook'
                desc={
                  dingtalk.webhook_set
                    ? '已保存，留空保留'
                    : '群设置 → 智能群助手 → 添加自定义机器人 → 复制完整 Webhook 地址'
                }
              >
                <Input
                  aria-label='钉钉 Webhook'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  maxLength={500}
                  placeholder={
                    dingtalk.webhook_set
                      ? '已保存，留空保留'
                      : 'https://oapi.dingtalk.com/robot/send?access_token=…'
                  }
                  value={dingtalk.webhook}
                  onChange={(event) =>
                    patchDingtalk({ webhook: event.target.value })
                  }
                />
              </SettingRow>
              <SettingRow
                label='加签密钥'
                desc='群机器人开启「加签」安全设置时填写'
              >
                <Input
                  aria-label='钉钉加签密钥'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  placeholder={
                    dingtalk.secret_set && !dingtalk.clear_secret
                      ? '已保存，留空保留'
                      : '选填（SEC…）'
                  }
                  value={dingtalk.secret}
                  disabled={dingtalk.clear_secret}
                  onChange={(event) =>
                    patchDingtalk({ secret: event.target.value })
                  }
                />
              </SettingRow>
              {dingtalk.secret_set ? (
                <SettingRow label='移除已保存的加签密钥'>
                  <Switch
                    checked={dingtalk.clear_secret === true}
                    aria-label='移除钉钉加签密钥'
                    onCheckedChange={(clear_secret) =>
                      patchDingtalk({ clear_secret, secret: '' })
                    }
                  />
                </SettingRow>
              ) : null}
              <SettingRow label='@所有人' desc='通知消息提醒群内所有成员'>
                <Switch
                  checked={dingtalk.mention_all}
                  aria-label='钉钉 @所有人'
                  onCheckedChange={(mention_all) =>
                    patchDingtalk({ mention_all })
                  }
                />
              </SettingRow>
            </CardContent>
          </Card>

          <Card>
            <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-3'>
              <CardTitle>邮件通知（SMTP）</CardTitle>
              <Button
                variant='outline'
                size='sm'
                loading={testEmail.isPending}
                onClick={() => testEmail.mutate()}
              >
                <Send className='mr-1.5 h-3.5 w-3.5' aria-hidden='true' />
                发送测试<span className='sr-only'> 邮件</span>
              </Button>
            </CardHeader>
            <CardContent className='divide-y'>
              <SettingRow label='启用邮件' desc='保存后纳入定时通知通道'>
                <Switch
                  checked={email.enabled}
                  aria-label='启用邮件'
                  onCheckedChange={(enabled) => patchEmail({ enabled })}
                />
              </SettingRow>
              <SettingRow label='SMTP 服务器' desc='例如 smtp.example.com'>
                <Input
                  aria-label='SMTP 服务器'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={200}
                  placeholder='smtp.example.com'
                  value={email.host}
                  onChange={(event) => patchEmail({ host: event.target.value })}
                />
              </SettingRow>
              <SettingRow
                label='端口'
                desc='1–65535，默认 587（STARTTLS）；465 通常开启隐式 TLS'
              >
                <NumberField
                  ariaLabel='SMTP 端口'
                  value={email.port}
                  min={1}
                  max={65535}
                  fallback={587}
                  onChange={(port) => patchEmail({ port })}
                />
              </SettingRow>
              <SettingRow
                label='隐式 TLS（SSL）'
                desc='开启后直接建立 TLS 连接（常见于 465 端口）；关闭时若服务器支持会自动升级 STARTTLS'
              >
                <Switch
                  checked={email.secure}
                  aria-label='SMTP 隐式 TLS'
                  onCheckedChange={(secure) => patchEmail({ secure })}
                />
              </SettingRow>
              <SettingRow label='SMTP 用户名' desc='无需认证的中继服务器可留空'>
                <Input
                  aria-label='SMTP 用户名'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={200}
                  placeholder='alerts@example.com'
                  value={email.user}
                  onChange={(event) => patchEmail({ user: event.target.value })}
                />
              </SettingRow>
              <SettingRow
                label='SMTP 密码 / 授权码'
                desc={
                  email.pass_set
                    ? '已保存；留空不会覆盖现有密码'
                    : '用于 SMTP LOGIN 认证，保存后不再回显'
                }
              >
                <Input
                  aria-label='SMTP 密码'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  type='password'
                  autoComplete='new-password'
                  maxLength={200}
                  placeholder={email.pass_set ? '已保存，留空不改' : '选填'}
                  value={email.pass}
                  onChange={(event) => patchEmail({ pass: event.target.value })}
                />
              </SettingRow>
              <SettingRow label='发件人地址' desc='留空默认使用 SMTP 用户名'>
                <Input
                  aria-label='邮件发件人'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={200}
                  placeholder='KIN 告警 <alerts@example.com>'
                  value={email.from}
                  onChange={(event) => patchEmail({ from: event.target.value })}
                />
              </SettingRow>
              <SettingRow
                label='收件人列表'
                desc='多个邮箱用逗号、分号或空格分隔'
              >
                <Input
                  aria-label='邮件收件人'
                  className='w-full max-w-full min-w-0 sm:w-80'
                  maxLength={500}
                  placeholder='ops@example.com, admin@example.com'
                  value={emailToText ?? email.to.join(', ')}
                  onChange={(event) => {
                    const raw = event.target.value
                    setEmailToText(raw)
                    patchEmail({ to: parseRecipients(raw) })
                  }}
                  onBlur={() => setEmailToText(null)}
                />
              </SettingRow>
            </CardContent>
          </Card>

          <NotifyAuditTable
            filter={auditFilter}
            onFilterChange={setAuditFilter}
            selected={selectedAudit}
            onSelect={setSelectedAudit}
          />
        </div>
      ) : null}
    </div>
  )
}
