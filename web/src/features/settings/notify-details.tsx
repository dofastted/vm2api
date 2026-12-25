import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  NotifyDeliveryItem,
  NotifyEvents,
  NotifyReportsConfig,
} from '@/types/panel-routing'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { validTimezone } from '@/lib/timezone'
import { Button } from '@/components/ui/button'
import { MoreGroup } from './fields'
import {
  NotifyAuditTable,
  type AuditFilterKey,
} from './notify/notify-audit-table'
import { NotifyEfficiencyPanel } from './notify/notify-efficiency-panel'
import {
  NotifyPreviewCard,
  useNotifyPreview,
} from './notify/notify-preview-card'
import { notifyEfficiencyQueryOptions, notifyQueryOptions } from './queries'
import {
  C,
  G,
  L,
  N,
  S,
  T,
  addRows,
  isRecord,
  type SettingGroup,
  type SettingRow,
} from './registry'
import { useSettings } from './settings-context'
import { buildRequests, getIn, isUnder } from './settings-model'

const n = (key: string) => `notify.${key}`

type ChannelId = 'telegram' | 'email' | 'wecom' | 'feishu' | 'dingtalk'

const webhook = (channel: ChannelId) =>
  T('Webhook', n(`${channel}.webhook`), {
    secret: true,
    secretFlag: n(`${channel}.webhook_set`),
    maxLength: 500,
  })
const signSecret = (channel: 'feishu' | 'dingtalk') =>
  T('签名密钥', n(`${channel}.secret`), {
    secret: true,
    secretFlag: n(`${channel}.secret_set`),
    clearWith: n(`${channel}.clear_secret`),
    maxLength: 500,
    hint: '机器人开启签名校验时才填。',
  })

const CHANNELS: readonly { id: ChannelId; group: SettingGroup }[] = [
  {
    id: 'telegram',
    group: G('Telegram', [
      S('启用 Telegram', n('telegram.enabled')),
      T('Bot Token', n('telegram.bot_token'), {
        secret: true,
        secretFlag: n('telegram.bot_token_set'),
      }),
      T('Chat ID', n('telegram.chat_id'), {
        maxLength: 80,
        placeholder: '-100…',
      }),
      T('话题 ID', n('telegram.thread_id'), {
        maxLength: 32,
        placeholder: '选填',
      }),
      T('代理地址', n('telegram.proxy_url'), {
        maxLength: 500,
        placeholder: 'socks5h://127.0.0.1:1080',
        // 带账号密码的地址回显时是遮住的，不能当成可编辑的值。
        echo: true,
        secretFlag: n('telegram.proxy_url_has_auth'),
        clearWith: n('telegram.clear_proxy_url'),
        read: (raw) =>
          typeof raw === 'string' && raw.includes('***') ? '' : raw,
      }),
      C('消息格式', n('telegram.parse_mode'), [
        ['HTML', '带格式'],
        ['TEXT', '纯文字'],
      ]),
      S('普通消息静音发送', n('telegram.disable_notification_low')),
    ]),
  },
  {
    id: 'email',
    group: G('邮件', [
      S('启用邮件', n('email.enabled')),
      T('SMTP 服务器', n('email.host'), {
        maxLength: 200,
        placeholder: 'smtp.example.com',
      }),
      N('端口', n('email.port'), '', 1, 65535),
      S('直接用 TLS 连接', n('email.secure'), {
        hint: '465 端口通常要打开。',
      }),
      T('用户名', n('email.user'), {
        maxLength: 200,
        placeholder: 'alerts@example.com',
      }),
      T('密码或授权码', n('email.pass'), {
        secret: true,
        secretFlag: n('email.pass_set'),
      }),
      T('发件人', n('email.from'), {
        maxLength: 200,
        placeholder: '和用户名相同',
      }),
      L('收件人', n('email.to'), {
        hint: '一行一个。',
        check: (lines) =>
          lines.every((line) => /^\S+@\S+$/.test(line))
            ? null
            : '每行填一个邮箱',
      }),
    ]),
  },
  {
    id: 'wecom',
    group: G('企业微信', [
      S('启用企业微信', n('wecom.enabled')),
      webhook('wecom'),
      S('@所有人', n('wecom.mention_all')),
    ]),
  },
  {
    id: 'feishu',
    group: G('飞书', [
      S('启用飞书', n('feishu.enabled')),
      webhook('feishu'),
      signSecret('feishu'),
    ]),
  },
  {
    id: 'dingtalk',
    group: G('钉钉', [
      S('启用钉钉', n('dingtalk.enabled')),
      webhook('dingtalk'),
      signSecret('dingtalk'),
      S('@所有人', n('dingtalk.mention_all')),
    ]),
  },
]

/** 与后端 NOTIFY_EVENTS 一致；额度的几个放在「额度」里。 */
const EVENTS: readonly [keyof NotifyEvents, string][] = [
  ['pool_empty', '没有可用账号'],
  ['pool_low', '可用账号不足'],
  ['pool_recovered', '可用账号恢复'],
  ['account_down', '单个账号不可用'],
  ['account_up', '单个账号恢复'],
  ['revoked', '账号被封或授权被撤销'],
  ['invalid', '登录凭证失效'],
  ['vm_down', '实例或节点掉线'],
  ['anthropic_400_burst', 'Anthropic 的 400 错误突增'],
  ['account_upstream_error_burst', 'OpenAI 单个账号频繁出错'],
  ['platform_error_spike', '某个厂牌错误率过高'],
  ['server_resource_high', '服务器资源紧张'],
  ['subscription_expiring', '账号订阅快到期'],
  ['api_key_expiring', 'API Key 快到期'],
  ['crag_license_expiring', 'CRAG 授权快到期'],
  ['digest', '定期汇总'],
]

const quotaEvents = (who: 'account' | 'pool', label: string): SettingRow[] => [
  S(`${label} 5 小时额度用完`, n(`events.${who}_quota_5h`)),
  S(`${label} 5 小时额度恢复`, n(`events.${who}_quota_5h_recovered`)),
  S(`${label} 7 天额度用完`, n(`events.${who}_quota_7d`)),
  S(`${label} 7 天额度恢复`, n(`events.${who}_quota_7d_recovered`)),
]

const limit = (key: string) => n(`thresholds.${key}`)
const clock = (text: string) =>
  /^([01]\d|2[0-3]):[0-5]\d$/.test(text) ? null : '写成 23:00 这样'
const quiet = (key: string) => n(`anti_noise.quiet_hours.${key}`)

const RULES: readonly SettingGroup[] = [
  G(
    '哪些情况通知',
    EVENTS.map(([key, label]) => S(label, n(`events.${key}`)))
  ),
  G('额度', [
    C('怎样算用完', n('quota_scope'), [
      ['all', '到安全线就算'],
      ['hard_only', '全部用完才算'],
    ]),
    ...quotaEvents('account', '单个账号'),
    ...quotaEvents('pool', '分组池'),
    C('分组池怎样算用完', n('pool_quota_mode'), [
      ['exhausted', '全部不可用'],
      ['ratio', '按受限比例'],
      ['min_available', '按可用数量'],
    ]),
    N('受限比例达到', n('pool_quota_ratio_pct'), '%', 1, 100, {
      hint: '选「按受限比例」时有效。',
    }),
    N('分组池可用账号少于', n('pool_quota_min_available'), '个', 1, 1000, {
      hint: '选「按可用数量」时有效。',
    }),
  ]),
  G('错误多少才通知', [
    N('Anthropic 400：统计', limit('anthropic_400_window_min'), '分钟', 1, 120),
    N('Anthropic 400：达到', limit('anthropic_400_threshold'), '次', 1, 10000),
    N(
      'OpenAI 单个账号：统计',
      limit('account_error_window_min'),
      '分钟',
      1,
      60
    ),
    N(
      'OpenAI 单个账号：达到',
      limit('account_error_threshold'),
      '次',
      1,
      10000
    ),
    N('厂牌错误率达到', limit('platform_error_rate_pct'), '%', 1, 100, {
      hint: '按最近 5 分钟算。',
    }),
    N('厂牌至少有多少请求', limit('platform_error_min_req'), '次', 1, 100000),
  ]),
  G('服务器资源', [
    N('CPU 超过', limit('cpu_pct'), '%', 10, 100),
    N('内存超过', limit('mem_pct'), '%', 10, 100),
    N('磁盘超过', limit('disk_pct'), '%', 10, 100),
  ]),
  G('到期提醒', [
    N('账号订阅提前', limit('subscription_expiry_warn_days'), '天', 1, 365),
    N('API Key 提前', limit('api_key_expiry_warn_days'), '天', 1, 365),
    N('CRAG 授权提前', limit('crag_license_expiry_warn_days'), '天', 1, 365),
  ]),
  G('免打扰时段', [
    S('启用免打扰', quiet('enabled')),
    T('开始', quiet('start'), {
      required: true,
      needs: quiet('enabled'),
      check: clock,
    }),
    T('结束', quiet('end'), {
      required: true,
      needs: quiet('enabled'),
      check: clock,
    }),
    S('紧急情况仍然通知', quiet('allow_p0'), {
      needs: quiet('enabled'),
      hint: '例如没有可用账号、节点掉线。',
    }),
  ]),
  G('其他', [
    T('时区', n('timezone'), {
      maxLength: 64,
      required: true,
      check: (text) =>
        validTimezone(text) === text ? null : '请填时区名，例如 Asia/Shanghai',
    }),
    N('定期汇总间隔', n('digest_sec'), '秒', 300, 86400),
    S('一切正常时不发汇总', n('anti_noise.skip_healthy_digest'), {
      hint: '打开后不发定期汇总，异常仍会单独通知；想定期收到汇总就关掉。',
    }),
    N(
      '恶化到几倍再通知一次',
      n('anti_noise.escalation_multiplier'),
      '倍',
      1.1,
      10,
      { decimal: true }
    ),
    S('启动后先检查一次', n('run_on_start')),
    T('消息里的面板地址', n('console_url'), {
      maxLength: 200,
      placeholder: 'https://panel.example.com/cc',
    }),
  ]),
]

const REPORTS: readonly {
  id: keyof NotifyReportsConfig
  label: string
  group: SettingGroup
}[] = (
  [
    ['daily', '日报'],
    ['weekly', '周报'],
    ['monthly', '月报'],
  ] as const
).map(([id, label]) => ({
  id,
  label,
  group: G(label, [
    S(`发送${label}`, n(`reports.${id}.enabled`)),
    T('发送时间', n(`reports.${id}.cron`), {
      required: true,
      maxLength: 64,
      needs: n(`reports.${id}.enabled`),
      hint: '依次填 分 时 日 月 周，例如 0 9 * * *。',
      check: (text) =>
        text.split(/\s+/).length === 5 ? null : '要填 5 段，用空格分开',
    }),
    S('没有变化就不发', n(`reports.${id}.skip_if_unchanged`), {
      needs: n(`reports.${id}.enabled`),
    }),
  ]),
}))

export const NOTIFY_GROUPS: readonly SettingGroup[] = [
  ...CHANNELS.map(({ group }) => group),
  ...RULES,
  ...REPORTS.map(({ group }) => group),
]
addRows(
  'system',
  NOTIFY_GROUPS.flatMap((group) => group.rows)
)

/** 用页面上的内容（含未保存的）发一条测试消息。 */
function ChannelTest({ id, label }: { id: ChannelId; label: string }) {
  const store = useSettings()
  const qc = useQueryClient()
  const send = useMutation({
    mutationFn: () => {
      const mine = Object.fromEntries(
        Object.entries(store.draft.system ?? {}).filter(([path]) =>
          isUnder(path, n(id))
        )
      )
      const { routing } = buildRequests(store.docs, { system: mine }, 'system')
      const changed = getIn(routing, ['notify', id])
      return api('/api/panel/notify/test', {
        method: 'POST',
        body: JSON.stringify({
          channel: id,
          [id]: { ...(isRecord(changed) ? changed : {}), enabled: true },
        }),
      })
    },
    onSuccess: () => toast.success(`${label}测试消息已发送`),
    onSettled: () =>
      qc.invalidateQueries({ queryKey: notifyQueryOptions().queryKey }),
  })
  const wrong = store.hasProblem(`${n(id)}.`)
  return (
    <div className='flex flex-wrap items-center gap-3 py-3'>
      <Button
        type='button'
        variant='outline'
        loading={send.isPending}
        disabled={wrong}
        onClick={() => send.mutate()}
      >
        发送测试<span className='sr-only'> {label}</span>
      </Button>
      {wrong ? <span className='set-hint'>先改好填错的内容。</span> : null}
      {send.error ? (
        <p role='alert' className='set-error'>
          没有发出：{send.error.message}
        </p>
      ) : null}
    </div>
  )
}

function ReportSend({
  id,
  label,
  next,
}: {
  id: keyof NotifyReportsConfig
  label: string
  next?: string | null
}) {
  const qc = useQueryClient()
  const send = useMutation({
    mutationFn: () =>
      api('/api/panel/notify/send-report', {
        method: 'POST',
        body: JSON.stringify({ type: id }),
      }),
    onSuccess: () => toast.success(`${label}已发送`),
    onSettled: () =>
      qc.invalidateQueries({ queryKey: notifyQueryOptions().queryKey }),
  })
  return (
    <div className='flex flex-wrap items-center gap-3 py-3'>
      <Button
        type='button'
        variant='outline'
        loading={send.isPending}
        onClick={() => send.mutate()}
      >
        现在发一次<span className='sr-only'> {label}</span>
      </Button>
      {next ? (
        <span className='set-hint'>下次 {fmtExpiresAt(next)}</span>
      ) : null}
      {send.error ? (
        <p role='alert' className='set-error'>
          没有发出：{send.error.message}
        </p>
      ) : null}
    </div>
  )
}

function Records() {
  const [filter, setFilter] = useState<AuditFilterKey>('')
  const [selected, setSelected] = useState<NotifyDeliveryItem | null>(null)
  return (
    <NotifyAuditTable
      filter={filter}
      onFilterChange={setFilter}
      selected={selected}
      onSelect={setSelected}
    />
  )
}

function Preview() {
  const preview = useNotifyPreview()
  return (
    <NotifyPreviewCard
      previewType={preview.previewType}
      onPreviewTypeChange={preview.setPreviewType}
      previewEntries={preview.entries}
      onEnsurePreview={preview.ensurePreview}
      onRefreshPreview={preview.refreshPreview}
    />
  )
}

function Overview() {
  const [range, setRange] = useState<'24h' | '7d' | '30d'>('24h')
  const status = useQuery(notifyQueryOptions())
  const efficiency = useQuery(notifyEfficiencyQueryOptions(range))
  return (
    <NotifyEfficiencyPanel
      range={range}
      onRangeChange={setRange}
      efficiency={efficiency.data}
      isLoading={efficiency.isLoading}
      isError={efficiency.isError}
      errorMessage={efficiency.error?.message}
      onRetry={() => void efficiency.refetch()}
      snapshot={status.data?.snapshot}
    />
  )
}

export function NotifyDetails() {
  const qc = useQueryClient()
  const status = useQuery(notifyQueryOptions())
  const check = useMutation({
    mutationFn: () =>
      api('/api/panel/notify/check', {
        method: 'POST',
        body: JSON.stringify({ digest: false }),
      }),
    onSuccess: () => toast.success('检查完成'),
    onError: (error: Error) => toast.error(error.message),
    onSettled: () =>
      qc.invalidateQueries({ queryKey: notifyQueryOptions().queryKey }),
  })
  const data = status.data
  const ready = CHANNELS.filter(({ id }) => data?.channels?.[id]).map(
    ({ group }) => group.title
  )
  return (
    <div>
      <div className='flex flex-wrap items-center justify-between gap-3 pb-3'>
        <div>
          <p>
            {data
              ? ready.length
                ? `可以发送：${ready.join('、')}`
                : '还没有能发送的渠道'
              : status.error
                ? `没有读到通知状态：${status.error.message}`
                : '正在读取…'}
          </p>
          {data?.last_run_at ? (
            <p className='set-hint'>
              上次检查 {fmtExpiresAt(data.last_run_at)}
            </p>
          ) : null}
          {data?.last_error ? (
            <p role='alert' className='set-error'>
              上次出错：{data.last_error}
            </p>
          ) : null}
        </div>
        <Button
          type='button'
          variant='outline'
          loading={check.isPending}
          onClick={() => check.mutate()}
        >
          立即检查
        </Button>
      </div>
      {CHANNELS.map(({ id, group }) => (
        <MoreGroup key={id} group={group}>
          <ChannelTest id={id} label={group.title} />
        </MoreGroup>
      ))}
      {RULES.map((group) => (
        <MoreGroup key={group.title} group={group} />
      ))}
      {REPORTS.map(({ id, label, group }) => (
        <MoreGroup key={id} group={group}>
          <ReportSend id={id} label={label} next={data?.next_reports?.[id]} />
        </MoreGroup>
      ))}
      <MoreGroup group={G('消息预览', [])}>
        <Preview />
      </MoreGroup>
      <MoreGroup group={G('发送情况', [])}>
        <Overview />
      </MoreGroup>
      <MoreGroup group={G('发送记录', [])}>
        <Records />
      </MoreGroup>
    </div>
  )
}
