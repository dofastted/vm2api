//! notify/templates.mjs: report / incident / recovery cards (Telegram HTML + stripped text) and
//! the panel dry-run preview; notify/report-scheduler.mjs `periodKeyFor`.

use crate::js::*;
use crate::snapshot::{
    day_start_iso_in_tz, format_compact_account_label, summarize_pool_overview_text,
};
use serde_json::{Value, json};

use crate::tg::{escape_html, strip_html};

const TELEGRAM_MAX_CHARS: usize = 4096;

fn report_label(t: &str) -> Option<&'static str> {
    match t {
        "daily" => Some("运维日报"),
        "weekly" => Some("运维周报"),
        "monthly" => Some("运维月报"),
        _ => None,
    }
}

fn plat_label(k: &str) -> &'static str {
    match k {
        "openai" => "OpenAI",
        "google" => "Google",
        _ => "Anthropic",
    }
}

fn sev_badge(s: Js<'_>) -> Option<&'static str> {
    match s.and_then(Value::as_str) {
        Some("p0") => Some("P0"),
        Some("p1") => Some("P1"),
        Some("p2") => Some("P2"),
        Some("info") => Some("INFO"),
        _ => None,
    }
}

fn fmt_usd(v: Js<'_>) -> String {
    let n = num0(v);
    if !n.is_finite() {
        return "$0.00".into();
    }
    format!("${}", to_fixed(n, 2))
}

fn fmt_pct(v: Js<'_>, digits: usize) -> String {
    let n = to_number(v);
    if !n.is_finite() {
        return "—".into();
    }
    format!("{}%", to_fixed(n, digits))
}

fn fmt_pct_f(n: f64, digits: usize) -> String {
    fmt_pct(Some(&num_v(n)), digits)
}

fn num_v(n: f64) -> Value {
    if n.is_finite() { num(n) } else { json!("NaN") }
}

fn fmt_int(v: Js<'_>) -> String {
    let n = round(num0(v));
    if n.is_finite() {
        number_to_string(n)
    } else {
        "0".into()
    }
}

fn fmt_duration_min(ms: f64) -> String {
    let mins = round(ms / 60_000.0).max(1.0);
    if mins < 60.0 {
        return format!("{}m", number_to_string(mins));
    }
    let h = (mins / 60.0).floor();
    let m = mins % 60.0;
    if m != 0.0 {
        format!("{}h{}m", number_to_string(h), number_to_string(m))
    } else {
        format!("{}h", number_to_string(h))
    }
}

/// `formatTimeInTz(now, tz)` (zh-CN, hour12 false, `HH:mm`).
fn time_in_tz(now: f64, tz: &str) -> String {
    let (_, _, _, h, mi, _) = zoned(tz, now);
    format!("{h:02}:{mi:02}")
}

/// `buildNotifyDashboardLink(cfg, baseUrl)`.
pub fn build_dashboard_link(cfg: &Value, base_url: &str) -> String {
    let raw = if truthy(cfg.get("console_url")) {
        to_js_string(cfg.get("console_url"))
    } else {
        base_url.to_owned()
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let w = raw.split('#').next().unwrap_or("").trim_end_matches('/');
    if w.is_empty() {
        return String::new();
    }
    let low = w.to_lowercase();
    if low.ends_with("/cc") || low.ends_with("/console") {
        return format!("{w}#/settings/notify");
    }
    format!("{w}/cc#/settings/notify")
}

fn is_http(link: &str) -> bool {
    let l = link.to_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

fn pick_period(snap: &Value, t: &str) -> Value {
    let periods = snap.get("periods").filter(|p| truthy(Some(p)));
    let g = |k: &str| {
        periods
            .and_then(|p| p.get(k))
            .filter(|x| truthy(Some(x)))
            .cloned()
    };
    if t == "weekly" {
        if let Some(w) = g("weekly") {
            return w;
        }
    }
    if t == "monthly" {
        if let Some(m) = g("monthly") {
            return m;
        }
    }
    if let Some(d) = g("daily") {
        return d;
    }
    let today = snap.get("today");
    json!({
        "label": "今日",
        "cost_total": num(num0(prop(today, "cost"))),
        "cost_by_platform": { "anthropic": 0, "openai": 0, "google": 0 },
        "requests_total": num(num0(prop(today, "requests"))),
        "errors_total": num(num0(prop(today, "errors"))),
        "errors_by_platform": { "anthropic": 0, "openai": 0, "google": 0 },
        "sla_pct": match nn(prop(today, "sla")) { None => Value::Null, Some(s) => num(to_number(Some(s)) * 100.0) },
        "anthropic_400": { "upstream_total": 0, "risk_audit": 0, "downstream_total": 0 },
    })
}

fn today_issue_lines(issue: Js<'_>, now: f64, tz: &str) -> Vec<String> {
    let rows = arr(issue);
    if rows.is_empty() {
        return Vec::new();
    }
    let day_start = date_parse(&day_start_iso_in_tz(now, tz));
    let today: Vec<&Value> = if day_start.is_finite() {
        rows.iter()
            .filter(|r| {
                if !r.is_object() {
                    return false;
                }
                if truthy(r.get("today_revoked"))
                    || truthy(r.get("today_invalid"))
                    || truthy(r.get("today_unavailable"))
                {
                    return true;
                }
                let src = [r.get("issue_at"), r.get("revoked_at"), r.get("invalid_at")]
                    .into_iter()
                    .find(|x| truthy(*x))
                    .flatten();
                let ms = date_parse(&to_js_string_or_empty(src));
                ms.is_finite() && ms >= day_start
            })
            .collect()
    } else {
        Vec::new()
    };
    if today.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for r in today.iter().take(3) {
        let label = format_compact_account_label(r);
        let status = if truthy(r.get("status")) {
            to_js_string(r.get("status"))
        } else if truthy(r.get("revoked")) {
            "已吊销".into()
        } else {
            "已失效".into()
        };
        out.push(format!(
            "• {} · {}",
            escape_html(&label),
            escape_html(&status)
        ));
    }
    if today.len() > 3 {
        out.push(format!(
            "• <i>另有 {} 个，详见通知看板</i>",
            today.len() - 3
        ));
    }
    out
}

fn pool_overview_lines(pools: Js<'_>) -> Vec<String> {
    let rows = arr(pools);
    let mut out = Vec::new();
    for p in rows.iter().take(8) {
        let o = summarize_pool_overview_text(p);
        if o.is_empty() {
            continue;
        }
        let name = if truthy(p.get("name")) {
            to_js_string(p.get("name"))
        } else {
            "默认池".into()
        };
        out.push(format!(
            "• <b>{}</b>：<code>{}</code>",
            escape_html(&name),
            escape_html(&o)
        ));
    }
    if rows.len() > 8 {
        out.push(format!("• <i>另有 {} 个调度池</i>", rows.len() - 8));
    }
    out
}

fn node_disk_summary(node: &Value) -> String {
    let disks = arr(node.get("disks"));
    if !disks.is_empty() {
        return disks
            .iter()
            .map(|d| {
                let m = if truthy(d.get("mount")) {
                    to_js_string(d.get("mount"))
                } else {
                    "/".into()
                };
                format!("{m} {}", fmt_pct(d.get("pct"), 0))
            })
            .collect::<Vec<_>>()
            .join(" · ");
    }
    fmt_pct(node.get("disk_pct"), 0)
}

fn message(event_type: &str, category: &str, severity: &str, title: &str, html: String) -> Value {
    json!({
        "eventType": event_type, "category": category, "severity": severity, "title": title,
        "text": strip_html(&html), "html": html,
    })
}

/// `renderReportMessage(reportType, snapshot, cfg, { baseUrl, now, efficiency24h })`.
pub fn render_report_message(
    report_type: &str,
    snap: &Value,
    cfg: &Value,
    base_url: &str,
    now: f64,
    eff24h: Option<&Value>,
) -> Value {
    let t = if report_label(report_type).is_some() {
        report_type
    } else {
        "daily"
    };
    let tz = if truthy(cfg.get("timezone")) {
        to_js_string(cfg.get("timezone"))
    } else {
        "Asia/Shanghai".into()
    };
    let date = ymd(&tz, now);
    let time = time_in_tz(now, &tz);
    let title = format!(
        "[vm2api] {} · {date}",
        report_label(t).unwrap_or("运维日报")
    );
    let empty = json!({});
    let platforms = snap
        .get("platforms")
        .filter(|p| truthy(Some(p)))
        .unwrap_or(&empty);
    let period = pick_period(snap, t);
    let rpm_default =
        json!({ "total": 0, "by_platform": { "anthropic": 0, "openai": 0, "google": 0 } });
    let rpm = snap
        .get("rpm")
        .filter(|p| truthy(Some(p)))
        .unwrap_or(&rpm_default);
    let servers = arr(snap.pointer("/servers/nodes"));
    let eff = eff24h
        .filter(|e| truthy(Some(e)))
        .or_else(|| snap.get("efficiency_24h").filter(|e| truthy(Some(e))));
    let link = build_dashboard_link(cfg, base_url);
    let mut lines = vec![format!("📊 <b>{}</b>", escape_html(&title)), String::new()];
    lines.push("<b>1. 平台账号现状</b>（有效 / 受限 / 无效 / 今封 / 可恢复）".into());
    for k in ["anthropic", "openai", "google"] {
        let p = platforms
            .get(k)
            .filter(|x| truthy(Some(x)))
            .unwrap_or(&empty);
        lines.push(format!(
            "• <b>{}</b>: <code>{}</code> / <code>{}</code> / <code>{}</code> / <code>{}</code> / <code>{}</code>{}",
            plat_label(k),
            fmt_int(p.get("valid")),
            fmt_int(p.get("limited")),
            fmt_int(p.get("invalid")),
            fmt_int(p.get("today_revoked")),
            fmt_int(p.get("recoverable")),
            [("故障", "fault"), ("已关闭", "inactive")]
                .into_iter()
                .filter(|(_, k)| num0(p.get(k)) > 0.0)
                .map(|(label, k)| format!(" · {label} {}", fmt_int(p.get(k))))
                .collect::<String>()
        ));
    }
    let pool_lines = pool_overview_lines(snap.get("pools_summary"));
    if !pool_lines.is_empty() {
        lines.push("<b>调度池概览</b>".into());
        lines.extend(pool_lines);
    }
    let issue_lines = today_issue_lines(snap.get("issue_accounts"), now, &tz);
    if !issue_lines.is_empty() {
        lines.push("<b>今日新增异常</b>".into());
        lines.extend(issue_lines);
    }
    lines.push(String::new());
    let spend = match t {
        "daily" => "今日消耗",
        "weekly" => "近 7 天消耗",
        _ => "近 30 天消耗",
    };
    let cbp = period
        .get("cost_by_platform")
        .filter(|x| truthy(Some(x)))
        .cloned()
        .unwrap_or(json!({}));
    let rbp = rpm
        .get("by_platform")
        .filter(|x| truthy(Some(x)))
        .cloned()
        .unwrap_or(json!({}));
    lines.push(format!("<b>2. {spend}与实时吞吐</b>"));
    lines.push(format!(
        "• 总消耗: <b>{}</b>（Anth {} · OAI {} · Goog {}）",
        fmt_usd(period.get("cost_total")),
        fmt_usd(cbp.get("anthropic")),
        fmt_usd(cbp.get("openai")),
        fmt_usd(cbp.get("google"))
    ));
    lines.push(format!(
        "• 实时 RPM: <b>{}/m</b>（Anth {} · OAI {} · Goog {}）",
        fmt_int(rpm.get("total")),
        fmt_int(rbp.get("anthropic")),
        fmt_int(rbp.get("openai")),
        fmt_int(rbp.get("google"))
    ));
    lines.push(String::new());
    let ebp = period
        .get("errors_by_platform")
        .filter(|x| truthy(Some(x)))
        .cloned()
        .unwrap_or(json!({}));
    let a400 = period
        .get("anthropic_400")
        .filter(|x| truthy(Some(x)))
        .cloned()
        .unwrap_or(json!({}));
    let sla = match nn(period.get("sla_pct")) {
        None => "—".into(),
        Some(s) => fmt_pct(Some(s), 1),
    };
    lines.push("<b>3. 错误与异常统计</b>".into());
    lines.push(format!(
        "• 总错误: <b>{}</b>（Anth {} · OAI {} · Goog {} · SLA {sla}）",
        fmt_int(period.get("errors_total")),
        fmt_int(ebp.get("anthropic")),
        fmt_int(ebp.get("openai")),
        fmt_int(ebp.get("google"))
    ));
    lines.push(format!(
        "• Anthropic 400: <b>{}</b>（上游全量 <code>{}</code> / 风控审计 <code>{}</code>）",
        fmt_int(a400.get("upstream_total")),
        fmt_int(a400.get("upstream_total")),
        fmt_int(a400.get("risk_audit"))
    ));
    lines.push(String::new());
    lines.push(format!(
        "<b>4. 服务器状态（{} 节点）</b>",
        if servers.is_empty() { 1 } else { servers.len() }
    ));
    if servers.is_empty() {
        lines.push("• 暂无节点状态数据".into());
    } else {
        for node in servers.iter().take(8) {
            let name_raw = [node.get("name"), node.get("id")]
                .into_iter()
                .find(|x| truthy(*x))
                .flatten()
                .map(|x| to_js_string(Some(x)))
                .unwrap_or_else(|| "local".into());
            let flag = if node.get("online") == Some(&Value::Bool(false)) {
                " [离线]"
            } else if truthy(node.get("stale")) {
                " [数据过期]"
            } else {
                ""
            };
            lines.push(format!(
                "• <code>{}</code>{flag}: CPU {} · MEM {} · DISK {}",
                escape_html(&name_raw),
                fmt_pct(node.get("cpu_pct"), 0),
                fmt_pct(node.get("mem_pct"), 0),
                escape_html(&node_disk_summary(node))
            ));
        }
        if servers.len() > 8 {
            lines.push(format!(
                "• <i>其余 {} 个节点请在面板查看</i>",
                servers.len() - 8
            ));
        }
    }
    lines.push(String::new());
    let mut footer = vec![format!("统计截止 {time} ({})", escape_html(&tz))];
    if let Some(e) = eff {
        if to_number(e.get("total_evaluated")) > 0.0 {
            let rate = fmt_pct_f(num0(e.get("noise_reduction_rate")) * 100.0, 1);
            footer.push(format!(
                "近 24h 推送 {} 条（已降噪 {} 条，降噪率 {rate}）",
                fmt_int(e.get("sent")),
                fmt_int(e.get("noise_reduced"))
            ));
        }
    }
    lines.push(format!("<i>{}</i>", footer.join(" · ")));
    if is_http(&link) {
        lines.push(format!(
            "<a href=\"{}\">打开通知看板</a>",
            escape_html(&link)
        ));
    }
    message(t, t, "info", &title, lines.join("\n"))
}

fn incident_details(ev: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let sev = sev_badge(ev.get("severity")).unwrap_or("P1");
    let t = [ev.get("title"), ev.get("event_type")]
        .into_iter()
        .find(|x| truthy(*x))
        .flatten()
        .map(|x| to_js_string(Some(x)))
        .unwrap_or_else(|| "运行异常".into());
    out.push(format!("<b>[{sev}] {}</b>", escape_html(&t)));
    let metrics = ev.get("metrics").filter(|m| truthy(Some(m)));
    let details = arr(ev.get("details"));
    let burst = ev.get("event_type").and_then(Value::as_str) == Some("anthropic_400_burst");
    if let (true, Some(m)) = (burst, metrics) {
        let wm = if truthy(m.get("window_min")) {
            fmt_int(m.get("window_min"))
        } else {
            "10".into()
        };
        out.push(format!(
            "   • 近 {wm} 分钟上游全量 400: <code>{}</code> 次（阈值 {}），风控审计 <code>{}</code> 次",
            fmt_int(m.get("upstream_total")),
            fmt_int(m.get("threshold")),
            fmt_int(m.get("risk_audit"))
        ));
        if nn(m.get("valid_accounts")).is_some() || nn(m.get("rpm")).is_some() {
            out.push(format!(
                "   • 当前 Anthropic 有效账号 <code>{}</code> · 实时 RPM <code>{}/m</code>",
                fmt_int(m.get("valid_accounts")),
                fmt_int(m.get("rpm"))
            ));
        }
    } else if !details.is_empty() {
        for d in details.iter().take(4) {
            out.push(format!("   • {}", escape_html(&to_js_string(Some(d)))));
        }
    } else if truthy(ev.get("reason")) {
        out.push(format!(
            "   • {}",
            escape_html(&to_js_string(ev.get("reason")))
        ));
    }
    let issue = arr(ev.get("issue_accounts"));
    if !issue.is_empty() {
        for r in issue.iter().take(5) {
            let label = format_compact_account_label(r);
            let status = if truthy(r.get("status")) {
                to_js_string(r.get("status"))
            } else if truthy(r.get("revoked")) {
                "已吊销".into()
            } else {
                "已失效".into()
            };
            out.push(format!(
                "   • {} · {}",
                escape_html(&label),
                escape_html(&status)
            ));
        }
        if issue.len() > 5 {
            out.push(format!("   • <i>另有 {} 个异常账号</i>", issue.len() - 5));
        }
    }
    out
}

/// `renderIncidentMessage(events, snapshot, cfg, { baseUrl })`.
pub fn render_incident_message(events: &[Value], cfg: &Value, base_url: &str) -> Value {
    let events: Vec<&Value> = events.iter().filter(|e| truthy(Some(e))).collect();
    let has = |s: &str| {
        events
            .iter()
            .any(|e| e.get("severity").and_then(Value::as_str) == Some(s))
    };
    let highest = if has("p0") {
        "p0"
    } else if has("p1") {
        "p1"
    } else {
        "p2"
    };
    let sev_label = sev_badge(Some(&json!(highest))).unwrap_or("P1");
    let batch = events.len() > 1;
    let first = events.first();
    let head = if batch {
        format!("[{sev_label} 聚合事故] {} 项异常触发", events.len())
    } else {
        let t = first
            .and_then(|e| {
                [e.get("title"), e.get("event_type")]
                    .into_iter()
                    .find(|x| truthy(*x))
                    .flatten()
            })
            .map(|x| to_js_string(Some(x)))
            .unwrap_or_else(|| "系统异常".into());
        format!("[{sev_label} 告警] {t}")
    };
    let mut lines = vec![format!("🚨 <b>{}</b>", escape_html(&head)), String::new()];
    for (i, ev) in events.iter().enumerate() {
        let d = incident_details(ev);
        if batch {
            lines.push(format!("{}) {}", i + 1, d[0]));
            lines.extend(d[1..].iter().cloned());
        } else {
            lines.extend(d);
        }
        if i + 1 < events.len() {
            lines.push(String::new());
        }
    }
    let esc = {
        let c = cfg.pointer("/anti_noise/escalation_multiplier");
        if truthy(c) { to_number(c) } else { 1.5 }
    };
    lines.push(String::new());
    lines.push(format!(
        "<i>同一状态只通知一次；恶化 ≥{}× 或级别升高时才会再发</i>",
        number_to_string(esc)
    ));
    let link = build_dashboard_link(cfg, base_url);
    if is_http(&link) {
        lines.push(format!(
            "<a href=\"{}\">查看通知看板</a>",
            escape_html(&link)
        ));
    }
    let et = first
        .and_then(|e| e.get("event_type"))
        .filter(|x| truthy(Some(x)))
        .map(|x| to_js_string(Some(x)))
        .unwrap_or_else(|| "incident".into());
    message(&et, "incident", highest, &head, lines.join("\n"))
}

/// `renderRecoveryMessage(event, snapshot, cfg, { baseUrl })`.
pub fn render_recovery_message(ev: &Value, cfg: &Value, base_url: &str) -> Value {
    let label = [ev.get("title"), ev.get("event_type")]
        .into_iter()
        .find(|x| truthy(*x))
        .flatten()
        .map(|x| to_js_string(Some(x)))
        .unwrap_or_else(|| "告警项".into());
    let dur = if truthy(ev.get("duration_ms")) {
        format!(" · 持续 {}", fmt_duration_min(num0(ev.get("duration_ms"))))
    } else {
        String::new()
    };
    let detail = if truthy(ev.get("detail")) {
        format!(" · {}", escape_html(&to_js_string(ev.get("detail"))))
    } else {
        String::new()
    };
    let title = format!("[已恢复] {label}");
    let mut lines = vec![format!(
        "✅ <b>{}</b>{}{detail}",
        escape_html(&title),
        escape_html(&dur)
    )];
    let link = build_dashboard_link(cfg, base_url);
    if is_http(&link) {
        lines.push(format!(
            "<a href=\"{}\">查看通知看板</a>",
            escape_html(&link)
        ));
    }
    let et = if truthy(ev.get("event_type")) {
        to_js_string(ev.get("event_type"))
    } else {
        "incident".into()
    };
    message(
        &format!("{et}_recovered"),
        "recovery",
        "info",
        &title,
        lines.join("\n"),
    )
}

/// `renderNotifyPreview(type, snapshot, cfg, { baseUrl, now, efficiency24h })`.
pub fn render_notify_preview(
    kind: &str,
    snap: &Value,
    cfg: &Value,
    base_url: &str,
    now: f64,
    eff24h: Option<&Value>,
) -> Value {
    let msg = match kind {
        "incident" => {
            let th = cfg.pointer("/thresholds/anthropic_400_threshold");
            let th_v = if truthy(th) {
                th.cloned().unwrap_or(json!(20))
            } else {
                json!(20)
            };
            let wm = cfg.pointer("/thresholds/anthropic_400_window_min");
            let wm_v = if truthy(wm) {
                wm.cloned().unwrap_or(json!(10))
            } else {
                json!(10)
            };
            let th_n = if truthy(th) { to_number(th) } else { 20.0 };
            let up = num0(snap.pointer("/anthropic_400_recent/upstream_total")).max(th_n + 6.0);
            let ra = num0(snap.pointer("/anthropic_400_recent/risk_audit")).max(4.0);
            let ev = json!({
                "event_type": "anthropic_400_burst",
                "severity": "p1",
                "title": "Anthropic 上游 400 突增",
                "metrics": {
                    "window_min": wm_v,
                    "upstream_total": num(up),
                    "risk_audit": num(ra),
                    "threshold": th_v,
                    "valid_accounts": nn(snap.pointer("/platforms/anthropic/valid")).cloned().unwrap_or(json!(0)),
                    "rpm": nn(snap.pointer("/rpm/by_platform/anthropic")).cloned().unwrap_or(json!(0)),
                },
            });
            render_incident_message(&[ev], cfg, base_url)
        }
        "recovery" => render_recovery_message(
            &json!({
                "event_type": "anthropic_400_burst",
                "title": "Anthropic 上游 400 突增",
                "duration_ms": 18 * 60_000,
                "detail": "近 10m 上游 400 已降至 2 次",
            }),
            cfg,
            base_url,
        ),
        other => render_report_message(other, snap, cfg, base_url, now, eff24h),
    };
    let html = msg["html"].as_str().unwrap_or_default().to_owned();
    let chunks = crate::tg::split_message(&html, Some(TELEGRAM_MAX_CHARS as f64)).len();
    json!({
        "type": kind,
        "title": msg["title"],
        "html": html,
        "text": msg["text"],
        "parse_mode": "HTML",
        "char_count": vm2_core::jscompat_local::utf16_len(&html),
        "max_chars": TELEGRAM_MAX_CHARS,
        "chunks": chunks,
    })
}

/// report-scheduler.mjs `periodKeyFor(type, nowMs, tz)`.
pub fn period_key_for(kind: &str, now: f64, tz: &str) -> String {
    let (y, m, d, ..) = zoned(tz, now);
    match kind {
        "monthly" => format!("{y:04}-{m:02}"),
        "weekly" => {
            let mut dt = crate::snapshot::date_utc(y, m - 1, d, 0, 0, 0, 0);
            let wd = ((dt / 86_400_000.0).floor() as i64 + 4).rem_euclid(7); // 0 = Sunday
            let day_num = if wd == 0 { 7 } else { wd };
            dt += ((4 - day_num) as f64) * 86_400_000.0;
            let (yy, ..) = zoned("UTC", dt);
            let year_start = crate::snapshot::date_utc(yy, 0, 1, 0, 0, 0, 0);
            let week = (((dt - year_start) / 86_400_000.0 + 1.0) / 7.0).ceil();
            format!("{yy}-W{:02}", week as i64)
        }
        _ => format!("{y:04}-{m:02}-{d:02}"),
    }
}

/// Structured account remediation item for Telegram alert & batch summary cards.
#[derive(Clone, Debug, Default)]
pub struct RemediationAlertItem {
    pub platform: String,
    pub pool: String,
    pub node_id: String,
    pub email_masked: String,
    pub ownership_type: String,
    pub supplier_name: Option<String>,
    pub severity_class: String,
    pub reason_code: String,
    pub actions_taken: Vec<String>,
    pub action_url: String,
    pub pool_active: i64,
    pub pool_total: i64,
}

fn format_remediation_platform(p: &str) -> &'static str {
    match p.to_ascii_lowercase().as_str() {
        "gemini" | "google" => "Gemini",
        "claude" | "anthropic" => "Claude",
        _ => "Account",
    }
}

fn format_ownership_label(ownership_type: &str, supplier_name: Option<&str>) -> String {
    if ownership_type.eq_ignore_ascii_case("supplier") {
        let name = supplier_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("未命名供应商");
        format!("供应商: {name}")
    } else {
        "自有".to_owned()
    }
}

/// Render a single structured remediation alert message (HTML + stripped text).
pub fn render_remediation_alert_message(
    item: &RemediationAlertItem,
    cfg: &Value,
    base_url: &str,
) -> Value {
    let is_class_a = item.severity_class.eq_ignore_ascii_case("A");
    let severity = if is_class_a { "p1" } else { "p2" };
    let class_badge = if is_class_a {
        "Class A 封禁/吊销"
    } else {
        "Class B 需人工处理"
    };
    let plat = format_remediation_platform(&item.platform);
    let ownership = format_ownership_label(&item.ownership_type, item.supplier_name.as_deref());
    let account_label = if item.email_masked.trim().is_empty() {
        item.node_id.clone()
    } else {
        format!("{} ({})", item.email_masked.trim(), item.node_id)
    };
    let pool_label = if item.pool.trim().is_empty() {
        "默认池".to_owned()
    } else {
        item.pool.trim().to_owned()
    };
    let title = format!("[账号处置 · {class_badge}] {plat} · {account_label}");
    let mut lines = vec![
        format!(
            "{} <b>{}</b>",
            if is_class_a { "🚨" } else { "⚠️" },
            escape_html(&title)
        ),
        format!(
            "• 平台 / 调度池：<b>{}</b> / <code>{}</code>",
            escape_html(plat),
            escape_html(&pool_label)
        ),
        format!("• 账号 / ID：<code>{}</code>", escape_html(&account_label)),
        format!("• 归属：<b>{}</b>", escape_html(&ownership)),
        format!("• 原因码：<code>{}</code>", escape_html(&item.reason_code)),
    ];
    if !item.actions_taken.is_empty() {
        lines.push(format!(
            "• 已执行处置：{}",
            escape_html(&item.actions_taken.join("、"))
        ));
    }
    if item.pool_total > 0 {
        lines.push(format!(
            "• 池水位：<code>{}/{}</code>",
            item.pool_active, item.pool_total
        ));
    }
    if is_http(item.action_url.trim()) {
        lines.push(format!(
            "• 处理链接：<a href=\"{}\">前往申诉 / 验证</a>",
            escape_html(item.action_url.trim())
        ));
    }
    let link = build_dashboard_link(cfg, base_url);
    if is_http(&link) {
        lines.push(format!(
            "<a href=\"{}\">查看通知看板</a>",
            escape_html(&link)
        ));
    }
    let route = if item.ownership_type.eq_ignore_ascii_case("supplier") {
        "supplier_notice"
    } else {
        "ops_alert"
    };
    let html = lines.join("\n");
    json!({
        "eventType": if is_class_a { "account_class_a_banned" } else { "account_class_b_action_required" },
        "category": "incident",
        "severity": severity,
        "telegram_route": route,
        "title": title,
        "text": strip_html(&html),
        "html": html,
    })
}

/// Render a batch summary card for multiple account remediation actions.
pub fn render_remediation_batch_summary(
    items: &[RemediationAlertItem],
    cfg: &Value,
    base_url: &str,
) -> Value {
    let class_a = items
        .iter()
        .filter(|i| i.severity_class.eq_ignore_ascii_case("A"))
        .count();
    let class_b = items.len().saturating_sub(class_a);
    let title = format!(
        "[账号处置汇总] 本轮共处置 {} 个账号（Class A: {} / Class B: {}）",
        items.len(),
        class_a,
        class_b
    );
    let mut lines = vec![format!("📋 <b>{}</b>", escape_html(&title)), String::new()];
    for (idx, item) in items.iter().take(15).enumerate() {
        let plat = format_remediation_platform(&item.platform);
        let pool = if item.pool.trim().is_empty() {
            "默认池"
        } else {
            item.pool.trim()
        };
        let acct = if item.email_masked.trim().is_empty() {
            item.node_id.as_str()
        } else {
            item.email_masked.trim()
        };
        let ownership = format_ownership_label(&item.ownership_type, item.supplier_name.as_deref());
        let actions = if item.actions_taken.is_empty() {
            "已标记".to_owned()
        } else {
            item.actions_taken.join("、")
        };
        let wm = if item.pool_total > 0 {
            format!(" · 水位 {}/{}", item.pool_active, item.pool_total)
        } else {
            String::new()
        };
        lines.push(format!(
            "{}) [Class {}] <b>{}</b> / <code>{}</code> · <code>{}</code> · {} · <code>{}</code> · {}{}",
            idx + 1,
            escape_html(&item.severity_class),
            escape_html(plat),
            escape_html(pool),
            escape_html(acct),
            escape_html(&ownership),
            escape_html(&item.reason_code),
            escape_html(&actions),
            escape_html(&wm),
        ));
        if is_http(item.action_url.trim()) {
            lines.push(format!(
                "   ↳ <a href=\"{}\">申诉 / 验证链接</a>",
                escape_html(item.action_url.trim())
            ));
        }
    }
    if items.len() > 15 {
        lines.push(format!(
            "<i>另有 {} 个账号，详见通知看板</i>",
            items.len() - 15
        ));
    }
    let link = build_dashboard_link(cfg, base_url);
    if is_http(&link) {
        lines.push(String::new());
        lines.push(format!(
            "<a href=\"{}\">查看通知看板</a>",
            escape_html(&link)
        ));
    }
    let html = lines.join("\n");
    json!({
        "eventType": "account_remediation_summary",
        "category": "summary",
        "severity": if class_a > 0 { "p1" } else { "p2" },
        "telegram_route": "ops_summary",
        "title": title,
        "text": strip_html(&html),
        "html": html,
    })
}

#[cfg(test)]
mod remediation_template_tests {
    use super::*;

    #[test]
    fn renders_single_and_batch_remediation_messages() {
        let cfg = json!({ "console_url": "https://panel.example.com" });
        let owned = RemediationAlertItem {
            platform: "claude".into(),
            pool: "claude-main".into(),
            node_id: "acc-1".into(),
            email_masked: "al***@example.com".into(),
            ownership_type: "owned".into(),
            supplier_name: None,
            severity_class: "A".into(),
            reason_code: "account_banned".into(),
            actions_taken: vec!["status=disabled".into(), "schedulable=0".into()],
            action_url: "https://claude.ai/appeal".into(),
            pool_active: 12,
            pool_total: 15,
        };
        let msg = render_remediation_alert_message(&owned, &cfg, "");
        assert_eq!(msg["severity"], "p1");
        assert_eq!(msg["telegram_route"], "ops_alert");
        let html = msg["html"].as_str().unwrap();
        assert!(html.contains("Claude"));
        assert!(html.contains("claude-main"));
        assert!(html.contains("al***@example.com"));
        assert!(html.contains("自有"));
        assert!(html.contains("account_banned"));
        assert!(html.contains("12/15"));
        assert!(html.contains("https://claude.ai/appeal"));

        let supplier = RemediationAlertItem {
            platform: "gemini".into(),
            pool: "gemini-pro".into(),
            node_id: "gem-9".into(),
            email_masked: "bo***@gmail.com".into(),
            ownership_type: "supplier".into(),
            supplier_name: Some("AlphaSupply".into()),
            severity_class: "B".into(),
            reason_code: "verify_account".into(),
            actions_taken: vec!["schedulable=0".into()],
            action_url: "https://accounts.google.com/verify".into(),
            pool_active: 8,
            pool_total: 10,
        };
        let smsg = render_remediation_alert_message(&supplier, &cfg, "");
        assert_eq!(smsg["severity"], "p2");
        assert_eq!(smsg["telegram_route"], "supplier_notice");
        assert!(
            smsg["html"]
                .as_str()
                .unwrap()
                .contains("供应商: AlphaSupply")
        );

        let batch = render_remediation_batch_summary(&[owned, supplier], &cfg, "");
        assert_eq!(batch["telegram_route"], "ops_summary");
        let bhtml = batch["html"].as_str().unwrap();
        assert!(bhtml.contains("共处置 2 个账号"));
        assert!(bhtml.contains("Class A: 1 / Class B: 1"));
        assert!(bhtml.contains("AlphaSupply"));
        assert!(bhtml.contains("12/15"));
        assert!(bhtml.contains("8/10"));
    }
}
