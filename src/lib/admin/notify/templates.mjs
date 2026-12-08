/**
 * SSOT Telegram HTML & plain-text templates for operational reports,
 * real-time incidents (single & coalesced), paired recovery cards, and
 * panel dry-run previews.
 */
import { formatAccountLabelWithEmail, formatTimestampInTz, summarizePoolAccountsText } from './snapshot.mjs'
import { escapeTelegramHtml, splitTelegramMessage, stripTelegramHtml, TELEGRAM_MAX_CHARS } from './telegram-client.mjs'

const REPORT_LABELS = Object.freeze({
  daily: '运维日报',
  weekly: '运维周报',
  monthly: '运维月报',
})

const PLATFORM_LABELS = Object.freeze({
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
})

const PLATFORM_SHORT = Object.freeze({
  anthropic: 'Anth',
  openai: 'OAI',
  google: 'Goog',
})

const SEVERITY_BADGE = Object.freeze({
  p0: 'P0',
  p1: 'P1',
  p2: 'P2',
  info: 'INFO',
})

function fmtUsd(value) {
  const n = Number(value || 0)
  if (!Number.isFinite(n)) return '$0.00'
  return `$${n.toFixed(2)}`
}

function fmtPct(value, digits = 1) {
  const n = Number(value)
  if (!Number.isFinite(n)) return '—'
  return `${n.toFixed(digits)}%`
}

function fmtInt(value) {
  const n = Math.round(Number(value || 0))
  return Number.isFinite(n) ? String(n) : '0'
}

function fmtDurationMin(ms) {
  const mins = Math.max(1, Math.round(Number(ms || 0) / 60_000))
  if (mins < 60) return `${mins}m`
  const h = Math.floor(mins / 60)
  const m = mins % 60
  return m ? `${h}h${m}m` : `${h}h`
}

function formatDateInTz(now = Date.now(), timeZone = 'Asia/Shanghai') {
  try {
    return new Intl.DateTimeFormat('en-CA', {
      timeZone,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    }).format(new Date(now))
  } catch {
    return new Date(now).toISOString().slice(0, 10)
  }
}

function formatTimeInTz(now = Date.now(), timeZone = 'Asia/Shanghai') {
  try {
    return new Intl.DateTimeFormat('zh-CN', {
      timeZone,
      hour12: false,
      hour: '2-digit',
      minute: '2-digit',
    }).format(new Date(now))
  } catch {
    return new Date(now).toISOString().slice(11, 16)
  }
}

export function buildNotifyDashboardLink(cfg, baseUrl = '') {
  const raw = String(cfg?.console_url || baseUrl || '').trim()
  if (!raw) return ''
  const withoutHash = raw.split('#')[0].replace(/\/+$/, '')
  if (!withoutHash) return ''
  if (/\/(?:cc|console)$/i.test(withoutHash)) return `${withoutHash}#/settings/notify`
  return `${withoutHash}/cc#/settings/notify`
}

function pickPeriodMetrics(snapshot, reportType) {
  const periods = snapshot?.periods || {}
  if (reportType === 'weekly' && periods.weekly) return periods.weekly
  if (reportType === 'monthly' && periods.monthly) return periods.monthly
  if (periods.daily) return periods.daily
  return {
    label: '今日',
    cost_total: Number(snapshot?.today?.cost || 0),
    cost_by_platform: { anthropic: 0, openai: 0, google: 0 },
    requests_total: Number(snapshot?.today?.requests || 0),
    errors_total: Number(snapshot?.today?.errors || 0),
    errors_by_platform: { anthropic: 0, openai: 0, google: 0 },
    sla_pct: snapshot?.today?.sla == null ? null : Number(snapshot.today.sla) * 100,
    anthropic_400: {
      upstream_total: 0,
      risk_audit: 0,
      downstream_total: 0,
    },
  }
}

function formatIssueAccountsLinesHtml(issueAccounts = [], timeZone = 'Asia/Shanghai') {
  if (!Array.isArray(issueAccounts) || !issueAccounts.length) return []
  const out = []
  for (const row of issueAccounts.slice(0, 8)) {
    const label = formatAccountLabelWithEmail(row)
    const status = row.status || (row.revoked ? '已吊销' : '已失效')
    const ts = formatTimestampInTz(row.issue_at || row.revoked_at || row.invalid_at, timeZone)
    out.push(
      ts
        ? `• ${escapeTelegramHtml(label)} · ${escapeTelegramHtml(status)} · <code>${escapeTelegramHtml(ts)}</code>`
        : `• ${escapeTelegramHtml(label)} · ${escapeTelegramHtml(status)}`,
    )
  }
  if (issueAccounts.length > 8) {
    out.push(`• <i>另有 ${issueAccounts.length - 8} 个失效/吊销账号</i>`)
  }
  return out
}

function formatPoolSummaryLinesHtml(poolsSummary = []) {
  if (!Array.isArray(poolsSummary) || !poolsSummary.length) return []
  const out = []
  for (const pool of poolsSummary.slice(0, 8)) {
    const itemsText = summarizePoolAccountsText(pool.accounts)
    if (!itemsText) continue
    out.push(
      `• <b>${escapeTelegramHtml(pool.name || '默认池')}</b>（${fmtInt(pool.count)}）: ${escapeTelegramHtml(itemsText)}`,
    )
  }
  if (poolsSummary.length > 8) {
    out.push(`• <i>另有 ${poolsSummary.length - 8} 个调度池</i>`)
  }
  return out
}

function formatNodeDiskSummary(node = {}) {
  if (Array.isArray(node.disks) && node.disks.length) {
    return node.disks.map((d) => `${d.mount || '/'} ${fmtPct(d.pct, 0)}`).join(' · ')
  }
  return fmtPct(node.disk_pct, 0)
}

export function renderReportMessage(reportType, snapshot = {}, cfg = {}, opts = {}) {
  const type = REPORT_LABELS[reportType] ? reportType : 'daily'
  const tz = cfg?.timezone || 'Asia/Shanghai'
  const now = opts.now || Date.now()
  const dateStr = formatDateInTz(now, tz)
  const timeStr = formatTimeInTz(now, tz)
  const title = `[vm2api] ${REPORT_LABELS[type]} · ${dateStr}`

  const platforms = snapshot?.platforms || {}
  const period = pickPeriodMetrics(snapshot, type)
  const rpm = snapshot?.rpm || { total: 0, by_platform: { anthropic: 0, openai: 0, google: 0 } }
  const servers = Array.isArray(snapshot?.servers?.nodes) ? snapshot.servers.nodes : []
  const eff = opts.efficiency24h || snapshot?.efficiency_24h || null
  const link = buildNotifyDashboardLink(cfg, opts.baseUrl)

  const lines = [`📊 <b>${escapeTelegramHtml(title)}</b>`, '']

  // 1. Three-platform account status
  lines.push('<b>1. 平台账号现状</b>（有效 / 受限 / 无效 / 今封 / 可恢复）')
  for (const key of ['anthropic', 'openai', 'google']) {
    const p = platforms[key] || {}
    lines.push(
      `• <b>${PLATFORM_LABELS[key]}</b>: <code>${fmtInt(p.valid)}</code> / <code>${fmtInt(p.limited)}</code> / <code>${fmtInt(p.invalid)}</code> / <code>${fmtInt(p.today_revoked)}</code> / <code>${fmtInt(p.recoverable)}</code>`,
    )
  }
  const poolLines = formatPoolSummaryLinesHtml(snapshot?.pools_summary)
  if (poolLines.length) {
    lines.push('<b>入池账号</b>')
    lines.push(...poolLines)
  }
  const issueLines = formatIssueAccountsLinesHtml(snapshot?.issue_accounts, tz)
  if (issueLines.length) {
    lines.push('<b>吊销 / 失效账号与时间</b>')
    lines.push(...issueLines)
  }
  lines.push('')

  // 2. Spend & Live RPM
  const spendLabel = type === 'daily' ? '今日消耗' : type === 'weekly' ? '近 7 天消耗' : '近 30 天消耗'
  const cbp = period.cost_by_platform || {}
  const rbp = rpm.by_platform || {}
  lines.push(`<b>2. ${spendLabel}与实时吞吐</b>`)
  lines.push(
    `• 总消耗: <b>${fmtUsd(period.cost_total)}</b>（${PLATFORM_SHORT.anthropic} ${fmtUsd(cbp.anthropic)} · ${PLATFORM_SHORT.openai} ${fmtUsd(cbp.openai)} · ${PLATFORM_SHORT.google} ${fmtUsd(cbp.google)}）`,
  )
  lines.push(
    `• 实时 RPM: <b>${fmtInt(rpm.total)}/m</b>（${PLATFORM_SHORT.anthropic} ${fmtInt(rbp.anthropic)} · ${PLATFORM_SHORT.openai} ${fmtInt(rbp.openai)} · ${PLATFORM_SHORT.google} ${fmtInt(rbp.google)}）`,
  )
  lines.push('')

  // 3. Errors & Anthropic 400 dual metrics
  const ebp = period.errors_by_platform || {}
  const a400 = period.anthropic_400 || {}
  const slaStr = period.sla_pct == null ? '—' : fmtPct(period.sla_pct)
  lines.push('<b>3. 错误与异常统计</b>')
  lines.push(
    `• 总错误: <b>${fmtInt(period.errors_total)}</b>（${PLATFORM_SHORT.anthropic} ${fmtInt(ebp.anthropic)} · ${PLATFORM_SHORT.openai} ${fmtInt(ebp.openai)} · ${PLATFORM_SHORT.google} ${fmtInt(ebp.google)} · SLA ${slaStr}）`,
  )
  lines.push(
    `• Anthropic 400: <b>${fmtInt(a400.upstream_total)}</b>（上游全量 <code>${fmtInt(a400.upstream_total)}</code> / 风控审计 <code>${fmtInt(a400.risk_audit)}</code>）`,
  )
  lines.push('')

  // 4. Server status
  lines.push(`<b>4. 服务器状态（${servers.length || 1} 节点）</b>`)
  if (!servers.length) {
    lines.push('• 暂无节点状态数据')
  } else {
    for (const node of servers.slice(0, 8)) {
      const name = escapeTelegramHtml(node.name || node.id || 'local')
      const flag = node.online === false ? ' [离线]' : node.stale ? ' [数据过期]' : ''
      lines.push(
        `• <code>${name}</code>${flag}: CPU ${fmtPct(node.cpu_pct, 0)} · MEM ${fmtPct(node.mem_pct, 0)} · DISK ${escapeTelegramHtml(formatNodeDiskSummary(node))}`,
      )
    }
    if (servers.length > 8) {
      lines.push(`• <i>其余 ${servers.length - 8} 个节点请在面板查看</i>`)
    }
  }
  lines.push('')

  // Footer
  const footerParts = [`统计截止 ${timeStr} (${escapeTelegramHtml(tz)})`]
  if (eff && eff.total_evaluated > 0) {
    const rate = fmtPct(Number(eff.noise_reduction_rate || 0) * 100)
    footerParts.push(`近 24h 推送 ${fmtInt(eff.sent)} 条（已降噪 ${fmtInt(eff.noise_reduced)} 条，降噪率 ${rate}）`)
  }
  lines.push(`<i>${footerParts.join(' · ')}</i>`)
  if (/^https?:\/\//i.test(link)) {
    lines.push(`<a href="${escapeTelegramHtml(link)}">打开通知看板</a>`)
  }

  const html = lines.join('\n')
  return {
    eventType: type,
    category: type,
    severity: 'info',
    title,
    html,
    text: stripTelegramHtml(html),
  }
}

function formatIncidentDetailsHtml(event, timeZone = 'Asia/Shanghai') {
  const out = []
  const sev = SEVERITY_BADGE[event.severity] || 'P1'
  out.push(`<b>[${sev}] ${escapeTelegramHtml(event.title || event.event_type || '运行异常')}</b>`)
  if (event.event_type === 'anthropic_400_burst' && event.metrics) {
    out.push(
      `   • 近 ${fmtInt(event.metrics.window_min || 10)} 分钟上游全量 400: <code>${fmtInt(event.metrics.upstream_total)}</code> 次（阈值 ${fmtInt(event.metrics.threshold)}），风控审计 <code>${fmtInt(event.metrics.risk_audit)}</code> 次`,
    )
    if (event.metrics.valid_accounts != null || event.metrics.rpm != null) {
      out.push(
        `   • 当前 Anthropic 有效账号 <code>${fmtInt(event.metrics.valid_accounts)}</code> · 实时 RPM <code>${fmtInt(event.metrics.rpm)}/m</code>`,
      )
    }
  } else if (Array.isArray(event.details) && event.details.length) {
    for (const d of event.details.slice(0, 4)) {
      out.push(`   • ${escapeTelegramHtml(d)}`)
    }
  } else if (event.reason) {
    out.push(`   • ${escapeTelegramHtml(event.reason)}`)
  }
  if (Array.isArray(event.issue_accounts) && event.issue_accounts.length) {
    for (const row of event.issue_accounts.slice(0, 6)) {
      const label = formatAccountLabelWithEmail(row)
      const status = row.status || (row.revoked ? '已吊销' : '已失效')
      const ts = formatTimestampInTz(row.issue_at || row.revoked_at || row.invalid_at, timeZone)
      out.push(
        ts
          ? `   • ${escapeTelegramHtml(label)} · ${escapeTelegramHtml(status)} · <code>${escapeTelegramHtml(ts)}</code>`
          : `   • ${escapeTelegramHtml(label)} · ${escapeTelegramHtml(status)}`,
      )
    }
    if (event.issue_accounts.length > 6) {
      out.push(`   • <i>另有 ${event.issue_accounts.length - 6} 个失效/吊销账号</i>`)
    }
  }
  return out
}

export function renderIncidentMessage(eventsInput, snapshot = {}, cfg = {}, opts = {}) {
  const tz = cfg?.timezone || 'Asia/Shanghai'
  const events = Array.isArray(eventsInput) ? eventsInput.filter(Boolean) : [eventsInput].filter(Boolean)
  const highestSev = events.some((e) => e.severity === 'p0')
    ? 'p0'
    : events.some((e) => e.severity === 'p1')
      ? 'p1'
      : 'p2'
  const sevLabel = SEVERITY_BADGE[highestSev] || 'P1'
  const isBatch = events.length > 1
  const headerTitle = isBatch
    ? `[${sevLabel} 聚合事故] ${events.length} 项异常触发`
    : `[${sevLabel} 告警] ${events[0]?.title || events[0]?.event_type || '系统异常'}`

  const lines = [`🚨 <b>${escapeTelegramHtml(headerTitle)}</b>`, '']
  events.forEach((ev, idx) => {
    if (isBatch) {
      const detailLines = formatIncidentDetailsHtml(ev, tz)
      lines.push(`${idx + 1}) ${detailLines[0]}`)
      lines.push(...detailLines.slice(1))
    } else {
      lines.push(...formatIncidentDetailsHtml(ev, tz))
    }
    if (idx < events.length - 1) lines.push('')
  })

  const hasEventIssues = events.some((e) => Array.isArray(e.issue_accounts) && e.issue_accounts.length > 0)
  if (!hasEventIssues && Array.isArray(snapshot?.issue_accounts) && snapshot.issue_accounts.length) {
    lines.push('')
    lines.push('<b>吊销 / 失效账号</b>')
    lines.push(...formatIssueAccountsLinesHtml(snapshot.issue_accounts, tz))
  }
  const poolLines = formatPoolSummaryLinesHtml(snapshot?.pools_summary)
  if (poolLines.length) {
    lines.push('')
    lines.push('<b>入池账号</b>')
    lines.push(...poolLines)
  }

  const cooldownMin = Math.max(1, Math.round(Number(cfg?.cooldown_sec || 300) / 60))
  const escMult = Number(cfg?.anti_noise?.escalation_multiplier || 1.5)
  lines.push('')
  lines.push(`<i>指纹已去重 · 冷却期 ${cooldownMin}m（恶化 ≥${escMult}× 或升 P0 将升级重推）</i>`)

  const link = buildNotifyDashboardLink(cfg, opts.baseUrl)
  if (/^https?:\/\//i.test(link)) {
    lines.push(`<a href="${escapeTelegramHtml(link)}">查看通知看板</a>`)
  }

  const html = lines.join('\n')
  return {
    eventType: events[0]?.event_type || 'incident',
    category: 'incident',
    severity: highestSev,
    title: headerTitle,
    html,
    text: stripTelegramHtml(html),
  }
}

export function renderRecoveryMessage(event = {}, _snapshot = {}, cfg = {}, opts = {}) {
  const label = event.title || event.event_type || '告警项'
  const dur = event.duration_ms ? ` · 持续 ${fmtDurationMin(event.duration_ms)}` : ''
  const detail = event.detail ? ` · ${escapeTelegramHtml(event.detail)}` : ''
  const title = `[已恢复] ${label}`
  const lines = [`✅ <b>${escapeTelegramHtml(title)}</b>${escapeTelegramHtml(dur)}${detail}`]

  const link = buildNotifyDashboardLink(cfg, opts.baseUrl)
  if (/^https?:\/\//i.test(link)) {
    lines.push(`<a href="${escapeTelegramHtml(link)}">查看通知看板</a>`)
  }

  const html = lines.join('\n')
  return {
    eventType: `${event.event_type || 'incident'}_recovered`,
    category: 'recovery',
    severity: 'info',
    title,
    html,
    text: stripTelegramHtml(html),
  }
}

export function renderNotifyPreview(type = 'daily', snapshot = {}, cfg = {}, opts = {}) {
  let msg
  if (type === 'incident') {
    const sampleEvents = opts.sampleEvents?.length
      ? opts.sampleEvents
      : [
          {
            event_type: 'anthropic_400_burst',
            severity: 'p1',
            title: 'Anthropic 上游 400 突增',
            metrics: {
              window_min: cfg?.thresholds?.anthropic_400_window_min || 10,
              upstream_total: Math.max(
                Number(snapshot?.anthropic_400_recent?.upstream_total || 0),
                Number(cfg?.thresholds?.anthropic_400_threshold || 20) + 6,
              ),
              risk_audit: Math.max(Number(snapshot?.anthropic_400_recent?.risk_audit || 0), 4),
              threshold: cfg?.thresholds?.anthropic_400_threshold || 20,
              valid_accounts: snapshot?.platforms?.anthropic?.valid ?? 0,
              rpm: snapshot?.rpm?.by_platform?.anthropic ?? 0,
            },
          },
        ]
    msg = renderIncidentMessage(sampleEvents, snapshot, cfg, opts)
  } else if (type === 'recovery') {
    msg = renderRecoveryMessage(
      opts.sampleEvent || {
        event_type: 'anthropic_400_burst',
        title: 'Anthropic 上游 400 突增',
        duration_ms: 18 * 60_000,
        detail: '近 10m 上游 400 已降至 2 次',
      },
      snapshot,
      cfg,
      opts,
    )
  } else {
    msg = renderReportMessage(type, snapshot, cfg, opts)
  }

  const chunks = splitTelegramMessage(msg.html, TELEGRAM_MAX_CHARS)
  return {
    type,
    title: msg.title,
    html: msg.html,
    text: msg.text,
    parse_mode: 'HTML',
    char_count: msg.html.length,
    max_chars: TELEGRAM_MAX_CHARS,
    chunks: chunks.length,
  }
}
