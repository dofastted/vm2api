//! Self-contained HTML pages served at `/cc/pool-share` and `/cc/pool-enter`.
//!
//! Byte-identical to `2.0.214-pool-viewer-v2/admin/pool-share-page.mjs` and `pool-share.mjs`.

pub const POOL_SHARE_PAGE_HTML: &str = r#####"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex, nofollow">
<meta name="referrer" content="no-referrer">
<title>号池实况</title>
<link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' rx='8' fill='%2310b981'/%3E%3Ccircle cx='11' cy='11' r='3' fill='white'/%3E%3Ccircle cx='21' cy='11' r='3' fill='white' opacity='.7'/%3E%3Ccircle cx='11' cy='21' r='3' fill='white' opacity='.7'/%3E%3Ccircle cx='21' cy='21' r='3' fill='white' opacity='.4'/%3E%3C/svg%3E">
<style>
:root{
  --bg:#f6f7f9;--panel:#ffffff;--panel-2:#f9fafb;--line:#e6e8ec;--line-2:#eef0f3;
  --ink:#0f172a;--ink-2:#475569;--ink-3:#94a3b8;
  --ok:#10b981;--ok-soft:#d1fae5;--warn:#f59e0b;--warn-soft:#fef3c7;--bad:#ef4444;--bad-soft:#fee2e2;
  --idle:#94a3b8;--idle-soft:#eef2f6;--accent:#6366f1;--accent-soft:#eef2ff;
  --claude:#d97757;--gemini:#4f8df5;
  --shadow:0 1px 2px rgba(15,23,42,.04),0 4px 16px rgba(15,23,42,.04);
  --radius:14px;
  --mono:ui-monospace,SFMono-Regular,"SF Mono",Menlo,Consolas,monospace;
}
@media (prefers-color-scheme:dark){:root{
  --bg:#0b0d12;--panel:#12151c;--panel-2:#161a22;--line:#232833;--line-2:#1c212b;
  --ink:#e5e7eb;--ink-2:#9aa4b2;--ink-3:#5f6b7a;
  --ok-soft:rgba(16,185,129,.14);--warn-soft:rgba(245,158,11,.14);--bad-soft:rgba(239,68,68,.14);
  --idle-soft:rgba(148,163,184,.12);--accent-soft:rgba(99,102,241,.16);
  --shadow:0 1px 2px rgba(0,0,0,.3),0 8px 24px rgba(0,0,0,.25);
}}
*{box-sizing:border-box}
html,body{margin:0;background:var(--bg);color:var(--ink);font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Hiragino Sans GB","Microsoft YaHei",system-ui,sans-serif;-webkit-font-smoothing:antialiased}
.wrap{max-width:1180px;margin:0 auto;padding:28px 24px 56px}
header{display:flex;align-items:flex-end;justify-content:space-between;gap:16px;flex-wrap:wrap;margin-bottom:22px}
.brand{display:flex;align-items:center;gap:12px}
.mark{width:36px;height:36px;border-radius:10px;background:linear-gradient(135deg,#10b981,#059669);display:grid;grid-template-columns:1fr 1fr;gap:4px;padding:9px;box-shadow:0 4px 14px rgba(16,185,129,.35)}
.mark i{display:block;border-radius:50%;background:#fff}
.mark i:nth-child(2),.mark i:nth-child(3){opacity:.7}.mark i:nth-child(4){opacity:.4}
h1{font-size:20px;font-weight:650;letter-spacing:-.01em;margin:0}
.sub{color:var(--ink-2);font-size:13px;margin-top:2px}
.meta{display:flex;gap:8px;align-items:center;flex-wrap:wrap;color:var(--ink-2);font-size:12.5px}
.pill{display:inline-flex;align-items:center;gap:6px;padding:5px 10px;border-radius:999px;background:var(--panel);border:1px solid var(--line);white-space:nowrap}
.live{width:7px;height:7px;border-radius:50%;background:var(--ok);box-shadow:0 0 0 0 rgba(16,185,129,.6);animation:pulse 2s infinite}
@keyframes pulse{0%{box-shadow:0 0 0 0 rgba(16,185,129,.55)}70%{box-shadow:0 0 0 7px rgba(16,185,129,0)}100%{box-shadow:0 0 0 0 rgba(16,185,129,0)}}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:14px;margin-bottom:18px}
.card{background:var(--panel);border:1px solid var(--line);border-radius:var(--radius);padding:18px 18px 16px;box-shadow:var(--shadow)}
.card-h{display:flex;align-items:center;justify-content:space-between;margin-bottom:12px}
.plat{display:flex;align-items:center;gap:8px;font-weight:600}
.plat .dot{width:9px;height:9px;border-radius:3px}
.big{display:flex;align-items:baseline;gap:6px}
.big b{font-size:30px;font-weight:680;letter-spacing:-.02em;font-variant-numeric:tabular-nums}
.big span{color:var(--ink-2);font-size:13px}
.stack{display:flex;height:6px;border-radius:999px;overflow:hidden;background:var(--line-2);margin:12px 0 10px}
.stack i{display:block;height:100%}
.legend{display:flex;flex-wrap:wrap;gap:4px 12px;font-size:12px;color:var(--ink-2)}
.legend span{display:inline-flex;align-items:center;gap:5px}
.legend i{width:7px;height:7px;border-radius:50%;display:inline-block}
.kpis{display:flex;gap:18px;margin-top:12px;padding-top:12px;border-top:1px dashed var(--line);font-size:12.5px;color:var(--ink-2)}
.kpis b{display:block;color:var(--ink);font-size:15px;font-weight:620;font-variant-numeric:tabular-nums}
.toolbar{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin:6px 0 12px}
.seg{display:inline-flex;background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:3px}
.seg button{border:0;background:transparent;color:var(--ink-2);font:inherit;font-size:13px;padding:6px 12px;border-radius:7px;cursor:pointer}
.seg button.on{background:var(--ink);color:var(--panel);font-weight:560}
@media (prefers-color-scheme:dark){.seg button.on{background:#e5e7eb;color:#0b0d12}}
.search{display:flex;align-items:center;gap:8px;background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:6px 10px;min-width:220px}
.search input{border:0;outline:0;background:transparent;color:var(--ink);font:inherit;width:100%}
.search svg{flex:none;color:var(--ink-3)}
.hl-banner{display:none;align-items:center;justify-content:space-between;gap:12px;background:var(--accent-soft);color:var(--ink);border:1px solid color-mix(in srgb,var(--accent) 30%,transparent);border-radius:12px;padding:10px 14px;margin-bottom:12px;font-size:13px}
.hl-banner.show{display:flex}
.hl-banner button{border:0;background:var(--accent);color:#fff;font:inherit;font-size:12.5px;padding:5px 12px;border-radius:8px;cursor:pointer}
.table{background:var(--panel);border:1px solid var(--line);border-radius:var(--radius);box-shadow:var(--shadow);overflow:hidden}
.row{display:grid;grid-template-columns:minmax(150px,1.25fr) 1fr 1.1fr 1.1fr 1.35fr .9fr;gap:14px;align-items:center;padding:12px 18px;border-top:1px solid var(--line-2);transition:background .15s}
.row:first-child{border-top:0}
.row.head{background:var(--panel-2);color:var(--ink-3);font-size:12px;font-weight:560;letter-spacing:.02em;padding-top:9px;padding-bottom:9px}
.row:not(.head):hover{background:var(--panel-2)}
.row.hl{background:var(--accent-soft);box-shadow:inset 3px 0 0 var(--accent)}
.slot{display:flex;align-items:center;gap:10px;min-width:0}
.slot code{font-family:var(--mono);font-size:13px;font-weight:600;color:var(--ink)}
.slot .p{width:22px;height:22px;border-radius:6px;display:grid;place-items:center;font-size:11px;font-weight:700;color:#fff;flex:none}
.plan{font-size:13px;color:var(--ink)}
.plan small{display:block;color:var(--ink-3);font-size:11.5px}
.state{display:inline-flex;align-items:center;gap:6px;font-size:12.5px;font-weight:560;padding:3px 9px;border-radius:999px;white-space:nowrap}
.state i{width:6px;height:6px;border-radius:50%;background:currentColor}
.s-available{color:#059669;background:var(--ok-soft)}
.s-limited{color:#b45309;background:var(--warn-soft)}
.s-paused,.s-offline,.s-unavailable{color:var(--ink-2);background:var(--idle-soft)}
.s-invalid{color:#dc2626;background:var(--bad-soft)}
@media (prefers-color-scheme:dark){.s-available{color:#34d399}.s-limited{color:#fbbf24}.s-invalid{color:#f87171}}
.meter{font-size:12px;color:var(--ink-2)}
.meter .bar{height:5px;border-radius:999px;background:var(--line-2);overflow:hidden;margin:4px 0 3px}
.meter .bar i{display:block;height:100%;border-radius:999px;background:var(--ok)}
.meter .line{display:flex;justify-content:space-between;gap:8px}
.meter b{color:var(--ink);font-weight:600;font-variant-numeric:tabular-nums}
.traffic{display:flex;align-items:center;gap:10px}
.traffic svg{flex:none}
.traffic .n{font-size:12px;color:var(--ink-2);line-height:1.35}
.traffic .n b{color:var(--ink);font-weight:620;font-size:13px;font-variant-numeric:tabular-nums}
.last{font-size:12.5px;color:var(--ink-2)}
.muted{color:var(--ink-3)}
.fold{display:flex;align-items:center;justify-content:center;gap:6px;width:100%;border:0;border-top:1px solid var(--line-2);background:var(--panel-2);color:var(--ink-2);font:inherit;font-size:12.5px;padding:10px;cursor:pointer}
.fold:hover{color:var(--ink)}
.empty{padding:40px 18px;text-align:center;color:var(--ink-3)}
footer{margin-top:18px;color:var(--ink-3);font-size:12px;display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap}
.gate{min-height:70vh;display:grid;place-items:center;text-align:center}
.gate .box{max-width:380px}
.gate h2{font-size:18px;margin:16px 0 6px}
.gate p{color:var(--ink-2);margin:0}
.skel{height:14px;border-radius:6px;background:linear-gradient(90deg,var(--line-2),var(--line),var(--line-2));background-size:200% 100%;animation:sh 1.2s infinite}
@keyframes sh{0%{background-position:200% 0}100%{background-position:-200% 0}}

.trace{background:var(--panel);border:1px solid var(--line);border-radius:var(--radius);box-shadow:var(--shadow);padding:16px 18px;margin-bottom:18px}
.trace-h{display:flex;align-items:center;justify-content:space-between;gap:10px;margin-bottom:10px}
.trace-h b{font-size:14.5px;font-weight:620}
.trace-h span{color:var(--ink-3);font-size:12px}
.trace-in{display:flex;gap:8px}
.trace-in label{flex:1;display:flex;align-items:center;gap:8px;background:var(--panel-2);border:1px solid var(--line);border-radius:10px;padding:0 12px;transition:border-color .15s,box-shadow .15s}
.trace-in label:focus-within{border-color:var(--accent);box-shadow:0 0 0 3px var(--accent-soft)}
.trace-in input{flex:1;border:0;outline:0;background:transparent;color:var(--ink);font:13px/1 var(--mono);padding:11px 0;min-width:0}
.trace-in input::placeholder{font-family:inherit;color:var(--ink-3)}
.trace-in svg{flex:none;color:var(--ink-3)}
.btn{border:0;border-radius:10px;font:inherit;font-size:13px;font-weight:560;padding:0 16px;cursor:pointer;white-space:nowrap}
.btn-p{background:var(--ink);color:var(--panel)}
@media (prefers-color-scheme:dark){.btn-p{background:#e5e7eb;color:#0b0d12}}
.btn-g{background:transparent;color:var(--ink-2);padding:0 10px}
.btn-g:hover{color:var(--ink)}
.tr{margin-top:14px;border-top:1px dashed var(--line);padding-top:14px}
.tr-msg{display:flex;align-items:center;gap:8px;color:var(--ink-2);font-size:13px}
.tr-msg.bad{color:#dc2626}
@media (prefers-color-scheme:dark){.tr-msg.bad{color:#f87171}}
.tr-top{display:flex;align-items:center;gap:10px;flex-wrap:wrap}
.tr-top code{font-family:var(--mono);font-size:12.5px;color:var(--ink-2);word-break:break-all}
.tr-sub{color:var(--ink-2);font-size:12.5px;margin-top:6px;display:flex;gap:6px 14px;flex-wrap:wrap}
.tr-sub b{color:var(--ink);font-weight:600;font-variant-numeric:tabular-nums}
.tr-hop{margin-top:12px}
.tr-hop+.tr-hop{padding-top:12px;border-top:1px solid var(--line-2)}
.tr-hop h4{margin:0 0 8px;font-size:12px;font-weight:560;color:var(--ink-3);letter-spacing:.02em}
.flow{display:flex;align-items:center;gap:6px;flex-wrap:wrap}
.flow .arr{color:var(--ink-3);font-size:12px}
.chip{display:inline-flex;align-items:center;gap:8px;border:1px solid var(--line);background:var(--panel-2);border-radius:10px;padding:7px 10px;cursor:pointer;font:inherit;color:var(--ink);text-align:left}
.chip:hover{border-color:var(--accent)}
.chip code{font-family:var(--mono);font-size:13px;font-weight:650}
.chip small{display:block;font-size:11.5px;color:var(--ink-2);line-height:1.3}
.chip .n{width:18px;height:18px;border-radius:50%;display:grid;place-items:center;font-size:10.5px;font-weight:700;color:#fff;flex:none}
.chip.ok{border-color:color-mix(in srgb,var(--ok) 45%,var(--line));background:var(--ok-soft)}
.code{display:inline-block;font-family:var(--mono);font-size:11.5px;font-weight:650;padding:1px 6px;border-radius:6px}
.code.ok{color:#059669;background:var(--ok-soft)}.code.bad{color:#dc2626;background:var(--bad-soft)}
@media (prefers-color-scheme:dark){.code.ok{color:#34d399}.code.bad{color:#f87171}}
.usage{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px;margin-top:10px}
.usage div{background:var(--panel-2);border-radius:10px;padding:8px 10px;font-size:11.5px;color:var(--ink-2)}
.usage b{display:block;color:var(--ink);font-size:14px;font-weight:620;font-variant-numeric:tabular-nums}
.row.flash{animation:flash 1.6s ease-out}
@keyframes flash{0%{background:color-mix(in srgb,var(--accent) 28%,transparent)}100%{background:var(--accent-soft)}}
@media (max-width:860px){
  .usage{grid-template-columns:repeat(2,minmax(0,1fr))}
  .trace-in .btn-g{display:none}
  .wrap{padding:20px 14px 40px}
  .row.head{display:none}
  .row{grid-template-columns:1fr 1fr;gap:10px 14px;padding:14px}
  .row .c-slot{grid-column:1/2}.row .c-state{grid-column:2/3;justify-self:end}
  .row .c-plan{grid-column:1/3}
  .row .c-traffic{grid-column:1/3}
  .row .c-last{grid-column:1/3}
  .search{min-width:0;flex:1}
}
</style>
</head>
<body>
<div class="wrap" id="app">
  <div class="gate" id="gate"><div class="box"><div class="skel" style="width:220px;margin:0 auto 10px"></div><div class="skel" style="width:160px;margin:0 auto"></div></div></div>
</div>
<script>
(function(){
  'use strict';
  var KEY = 'pool-share-token';
  var token = '';
  var h = (location.hash || '').replace(/^#/, '').trim();
  if (h) {
    token = h;
    try { sessionStorage.setItem(KEY, token); } catch (e) {}
    try { history.replaceState(null, '', location.pathname + location.search); } catch (e) {}
  } else {
    try { token = sessionStorage.getItem(KEY) || ''; } catch (e) {}
  }

  var app = document.getElementById('app');
  var view = { tab: 'all', q: '', showDown: false, data: null, scrolled: false, focus: null, autoTraced: false,
    trace: { q: '', loading: false, result: null, error: null } };
  var STATE = {
    available: ['可用', 'var(--ok)'],
    limited: ['限流中', 'var(--warn)'],
    paused: ['已暂停', 'var(--idle)'],
    unavailable: ['不可用', 'var(--idle)'],
    offline: ['离线', 'var(--idle)'],
    invalid: ['已失效', 'var(--bad)']
  };
  var UP = { available: 1, limited: 1, paused: 1, unavailable: 1 };

  function el(tag, attrs, kids) {
    var n = document.createElement(tag);
    if (attrs) for (var k in attrs) {
      if (k === 'class') n.className = attrs[k];
      else if (k === 'text') n.textContent = attrs[k];
      else if (k === 'style') n.setAttribute('style', attrs[k]);
      else if (k.slice(0, 2) === 'on') n.addEventListener(k.slice(2), attrs[k]);
      else n.setAttribute(k, attrs[k]);
    }
    (kids || []).forEach(function (c) { if (c != null) n.appendChild(typeof c === 'string' ? document.createTextNode(c) : c); });
    return n;
  }
  function svg(markup, w, h) {
    var s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    s.setAttribute('width', w); s.setAttribute('height', h); s.setAttribute('viewBox', '0 0 ' + w + ' ' + h);
    s.innerHTML = markup; return s;
  }
  function fmtN(n) { n = Number(n) || 0; return n >= 10000 ? (n / 1000).toFixed(n >= 100000 ? 0 : 1) + 'k' : String(n); }
  function rel(iso, future) {
    if (!iso) return '—';
    var d = (Date.parse(iso) - Date.now()) / 1000;
    var a = Math.abs(d), s;
    if (a < 60) s = Math.max(1, Math.round(a)) + ' 秒';
    else if (a < 3600) s = Math.round(a / 60) + ' 分钟';
    else if (a < 86400) s = Math.round(a / 3600) + ' 小时';
    else s = Math.round(a / 86400) + ' 天';
    if (future) return d > 0 ? s + '后' : '已过';
    return d <= 0 ? s + '前' : s + '后';
  }
  function clock(iso) {
    if (!iso) return '—';
    var d = new Date(iso);
    function p(n) { return n < 10 ? '0' + n : '' + n; }
    return p(d.getHours()) + ':' + p(d.getMinutes()) + ':' + p(d.getSeconds());
  }
  function rate(ok, n) { return n ? Math.round(ok / n * 1000) / 10 + '%' : '—'; }

  function gate(title, msg, bad) {
    app.innerHTML = '';
    var icon = bad
      ? '<circle cx="28" cy="28" r="27" fill="var(--bad-soft)"/><path d="M20 20l16 16M36 20L20 36" stroke="var(--bad)" stroke-width="3" stroke-linecap="round"/>'
      : '<circle cx="28" cy="28" r="27" fill="var(--idle-soft)"/><path d="M28 17v13M28 37v1" stroke="var(--ink-2)" stroke-width="3" stroke-linecap="round"/>';
    app.appendChild(el('div', { class: 'gate' }, [el('div', { class: 'box' }, [svg(icon, 56, 56), el('h2', { text: title }), el('p', { text: msg })])]));
  }

  function sparkline(t) {
    var w = 96, h = 26, bw = 3, gap = 1, hs = t.hourly || [], ok = t.hourly_ok || [];
    var max = 1; hs.forEach(function (v) { if (v > max) max = v; });
    var m = '';
    for (var i = 0; i < 24; i++) {
      var v = hs[i] || 0, x = i * (bw + gap);
      if (!v) { m += '<rect x="' + x + '" y="' + (h - 1.5) + '" width="' + bw + '" height="1.5" rx=".75" fill="var(--line)"/>'; continue; }
      var bh = Math.max(2, Math.round(v / max * (h - 2))), okh = Math.round(bh * ((ok[i] || 0) / v));
      m += '<rect x="' + x + '" y="' + (h - bh) + '" width="' + bw + '" height="' + bh + '" rx="1" fill="var(--bad)" opacity=".75"/>';
      if (okh) m += '<rect x="' + x + '" y="' + (h - okh) + '" width="' + bw + '" height="' + okh + '" rx="1" fill="var(--ok)"/>';
    }
    return svg(m, w, h);
  }

  function meter(label, u) {
    if (!u || u.pct == null) return el('div', { class: 'meter' }, [el('div', { class: 'line' }, [el('span', { text: label }), el('span', { class: 'muted', text: '—' })])]);
    var c = u.pct >= 90 ? 'var(--bad)' : u.pct >= 70 ? 'var(--warn)' : 'var(--ok)';
    var reset = u.reset_at && Date.parse(u.reset_at) > Date.now() ? rel(u.reset_at, true) + '重置' : '';
    return el('div', { class: 'meter' }, [
      el('div', { class: 'line' }, [el('span', { text: label }), el('b', { text: u.pct + '%' })]),
      el('div', { class: 'bar' }, [el('i', { style: 'width:' + Math.max(2, u.pct) + '%;background:' + c })]),
      el('div', { class: 'muted', style: 'font-size:11.5px', text: reset || '\u00a0' })
    ]);
  }

  function quota(q) {
    if (!q) return el('div', { class: 'meter' }, [el('span', { class: 'muted', text: '—' })]);
    var total = q.model_count || 0, avail = q.available_count == null ? total : q.available_count;
    var p = total ? Math.round(avail / total * 100) : 0;
    var c = q.state === 'exhausted' ? 'var(--bad)' : q.state === 'partial' ? 'var(--warn)' : 'var(--ok)';
    var txt = q.state === 'exhausted' ? '额度用尽' : q.state === 'partial' ? '部分模型用尽' : q.state === 'available' ? '额度充足' : '额度未知';
    return el('div', { class: 'meter' }, [
      el('div', { class: 'line' }, [el('span', { text: txt }), el('b', { text: total ? avail + '/' + total + ' 模型' : '' })]),
      el('div', { class: 'bar' }, [el('i', { style: 'width:' + Math.max(2, p) + '%;background:' + c })]),
      el('div', { class: 'muted', style: 'font-size:11.5px', text: q.reset_at && Date.parse(q.reset_at) > Date.now() ? rel(q.reset_at, true) + '恢复' : '\u00a0' })
    ]);
  }

  function row(s, hl) {
    var st = STATE[s.state] || STATE.unavailable;
    var isC = s.platform === 'claude';
    var t = s.traffic || {};
    var usage = isC
      ? el('div', { class: 'c-usage', style: 'display:grid;grid-template-columns:1fr 1fr;gap:12px;grid-column:span 2' }, [meter('5 小时', s.usage && s.usage.h5), meter('7 天', s.usage && s.usage.d7)])
      : el('div', { class: 'c-usage', style: 'grid-column:span 2' }, [quota(s.quota)]);
    return el('div', { class: 'row' + (hl ? ' hl' : ''), 'data-slot': s.slot }, [
      el('div', { class: 'slot c-slot' }, [
        el('span', { class: 'p', style: 'background:' + (isC ? 'var(--claude)' : 'var(--gemini)'), text: isC ? 'C' : 'G' }),
        el('code', { text: s.slot })
      ]),
      el('div', { class: 'plan c-plan' }, [document.createTextNode(s.plan || '—'), el('small', { text: s.loaded_at ? '上号 ' + rel(s.loaded_at) : '' })]),
      usage,
      el('div', { class: 'traffic c-traffic' }, [
        sparkline(t),
        el('div', { class: 'n' }, [el('b', { text: fmtN(t.requests_24h) }), document.createTextNode(' 次 · 成功 ' + rate(t.success_24h, t.requests_24h))])
      ]),
      el('div', { class: 'c-state', style: 'display:flex;flex-direction:column;align-items:flex-start;gap:4px' }, [
        el('span', { class: 'state s-' + s.state }, [el('i'), document.createTextNode(st[0])]),
        el('span', { class: 'last', text: t.last_success_at ? rel(t.last_success_at) + '应答' : '近 7 天无成功应答' })
      ])
    ]);
  }

  function platformCard(name, color, sm) {
    if (!sm || !sm.total) return null;
    var segs = ['available', 'limited', 'paused', 'unavailable', 'offline', 'invalid'];
    var stack = el('div', { class: 'stack' }, segs.filter(function (k) { return sm[k]; }).map(function (k) {
      return el('i', { style: 'width:' + (sm[k] / sm.total * 100) + '%;background:' + STATE[k][1] + (k === 'paused' || k === 'unavailable' ? ';opacity:.55' : '') });
    }));
    var legend = el('div', { class: 'legend' }, segs.filter(function (k) { return sm[k]; }).map(function (k) {
      return el('span', {}, [el('i', { style: 'background:' + STATE[k][1] }), document.createTextNode(STATE[k][0] + ' ' + sm[k])]);
    }));
    return el('div', { class: 'card' }, [
      el('div', { class: 'card-h' }, [
        el('div', { class: 'plat' }, [el('span', { class: 'dot', style: 'background:' + color }), document.createTextNode(name)]),
        el('span', { class: 'muted', style: 'font-size:12px', text: '近 7 天应答过的账号' })
      ]),
      el('div', { class: 'big' }, [el('b', { text: String(sm.available) }), el('span', { text: '/ ' + sm.total + ' 可用' })]),
      stack, legend,
      el('div', { class: 'kpis' }, [
        el('div', {}, [el('b', { text: fmtN(sm.requests_24h) }), document.createTextNode('近 24 小时请求')]),
        el('div', {}, [el('b', { text: rate(sm.success_24h, sm.requests_24h) }), document.createTextNode('成功率')])
      ])
    ]);
  }


  function stamp(iso) {
    if (!iso) return '—';
    var d = new Date(iso);
    function p(n) { return n < 10 ? '0' + n : '' + n; }
    return p(d.getMonth() + 1) + '-' + p(d.getDate()) + ' ' + p(d.getHours()) + ':' + p(d.getMinutes()) + ':' + p(d.getSeconds());
  }
  function secs(ms) { return ms == null ? '—' : ms < 1000 ? ms + ' ms' : (ms / 1000).toFixed(ms < 10000 ? 1 : 0) + ' s'; }
  function thousands(n) { return (Number(n) || 0).toLocaleString('en-US'); }
  function statusCode(n) { return el('span', { class: 'code ' + (n === 200 ? 'ok' : 'bad'), text: n == null ? '—' : String(n) }); }

  function runTrace(q) {
    q = String(q || '').trim();
    view.trace.q = q;
    if (!q) { view.trace.result = null; view.trace.error = null; render(); return; }
    view.trace.loading = true; view.trace.error = null; view.trace.result = null; render();
    fetch('/api/panel/pool-share/request?id=' + encodeURIComponent(q), { headers: { 'X-Pool-Share': token }, credentials: 'omit', cache: 'no-store' })
      .then(function (r) { return r.json().then(function (b) { return { status: r.status, body: b }; }); })
      .then(function (r) {
        if (view.trace.q !== q) return;
        view.trace.loading = false;
        if (r.status === 401) { load(); return; }
        if (r.body && r.body.ok) {
          view.trace.result = r.body.data;
          var hops = r.body.data.hops || [];
          var last = hops[hops.length - 1];
          if (last && last.slot) view.focus = last.slot;
        } else if (r.status === 404) {
          view.trace.error = '没查到这条请求。请确认请求号完整，只能查经这个号池应答的请求。';
        } else {
          view.trace.error = (r.body && r.body.error && r.body.error.message) || '查询失败，请稍后再试。';
        }
        render();
      })
      .catch(function () { if (view.trace.q !== q) return; view.trace.loading = false; view.trace.error = '网络连接失败，请稍后再试。'; render(); });
  }

  function locate(slot) {
    if (!slot) return;
    view.focus = slot; view.tab = 'all'; view.q = '';
    var d = view.data, all = d ? [].concat(d.claude || [], d.gemini || []) : [];
    var s = all.filter(function (x) { return x.slot === slot; })[0];
    if (s && !UP[s.state]) view.showDown = true;
    render();
    var n = app.querySelector('[data-slot="' + CSS.escape(slot) + '"]');
    if (!n) return;
    n.scrollIntoView({ behavior: 'smooth', block: 'center' });
    n.classList.remove('flash'); void n.offsetWidth; n.classList.add('flash');
  }

  var OUTCOME = { answered: '应答完成', switched: '失败换号', failed: '失败' };
  function attemptChip(a, accounts, isLast) {
    var acc = (a.slot && accounts[a.slot]) || null;
    var ok = a.outcome === 'answered';
    var sub = [statusCode(a.status), document.createTextNode(' ' + (OUTCOME[a.outcome] || '') + (acc && acc.plan ? ' · ' + acc.plan : ''))];
    return el('button', { class: 'chip' + (ok ? ' ok' : ''), title: a.slot ? '在下方列表中定位 ' + a.slot : '', onclick: function () { locate(a.slot); } }, [
      el('span', { class: 'n', style: 'background:' + (ok ? 'var(--ok)' : a.outcome === 'switched' ? 'var(--warn)' : 'var(--bad)'), text: String(a.attempt) }),
      el('span', {}, [el('code', { text: a.slot || '—' }), el('small', {}, sub)])
    ]);
  }

  function traceHop(h, accounts, many) {
    var attempts = h.attempts && h.attempts.length ? h.attempts : [{ attempt: 1, slot: h.slot, status: h.status, outcome: h.status === 200 ? 'answered' : 'failed' }];
    var flow = el('div', { class: 'flow' });
    attempts.forEach(function (a, i) {
      if (i) flow.appendChild(el('span', { class: 'arr', text: '→' }));
      flow.appendChild(attemptChip(a, accounts, i === attempts.length - 1));
    });
    var u = h.usage || {};
    return el('div', { class: 'tr-hop' }, [
      el('h4', { text: (many ? '第 ' + h.hop + ' 次转发 · ' : '') + (attempts.length > 1 ? '换号经过（点账号可在下方定位）' : '应答账号（点账号可在下方定位）') }),
      flow,
      el('div', { class: 'tr-sub' }, [
        el('span', {}, [document.createTextNode('时间 '), el('b', { text: stamp(h.created_at) })]),
        el('span', {}, [document.createTextNode('模型 '), el('b', { text: h.response_model || h.model || '—' })]),
        el('span', {}, [document.createTextNode('耗时 '), el('b', { text: secs(h.duration_ms) })]),
        el('span', {}, [document.createTextNode('首字 '), el('b', { text: secs(h.first_token_ms) })])
      ]),
      el('div', { class: 'usage' }, [
        el('div', {}, [el('b', { text: thousands(u.input) }), document.createTextNode('输入')]),
        el('div', {}, [el('b', { text: thousands(u.output) }), document.createTextNode('输出')]),
        el('div', {}, [el('b', { text: thousands(u.cache_read) }), document.createTextNode('缓存读')]),
        el('div', {}, [el('b', { text: thousands(u.cache_write) }), document.createTextNode('缓存写')])
      ])
    ]);
  }

  function tracePanel() {
    var t = view.trace;
    var input = el('input', {
      id: 'trace-q', placeholder: '粘贴请求号，自动查出应答账号与换号经过', value: t.q, autocomplete: 'off', spellcheck: 'false',
      onkeydown: function (e) { if (e.key === 'Enter') runTrace(e.target.value); },
      onpaste: function (e) { setTimeout(function () { runTrace(e.target.value); }, 0); }
    });
    var kids = [
      el('div', { class: 'trace-h' }, [el('b', { text: '请求溯源' }), el('span', { text: '商务后台的请求号、溯源号都能查' })]),
      el('div', { class: 'trace-in' }, [
        el('label', {}, [svg('<circle cx="7" cy="7" r="5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M11 11l3.5 3.5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>', 16, 16), input]),
        t.q || t.result ? el('button', { class: 'btn btn-g', text: '清空', onclick: function () { view.trace = { q: '', loading: false, result: null, error: null }; view.focus = null; render(); } }) : null,
        el('button', { class: 'btn btn-p', text: '查询', onclick: function () { runTrace(document.getElementById('trace-q').value); } })
      ])
    ];
    if (t.loading) kids.push(el('div', { class: 'tr' }, [el('div', { class: 'skel', style: 'width:60%;margin-bottom:8px' }), el('div', { class: 'skel', style: 'width:40%' })]));
    else if (t.error) kids.push(el('div', { class: 'tr' }, [el('div', { class: 'tr-msg bad', text: t.error })]));
    else if (t.result) {
      var hops = t.result.hops || [], last = hops[hops.length - 1] || {};
      var ok = last.status === 200;
      var box = el('div', { class: 'tr' }, [
        el('div', { class: 'tr-top' }, [
          el('span', { class: 'state ' + (ok ? 's-available' : 's-invalid') }, [el('i'), document.createTextNode(ok ? '请求成功' : '请求失败')]),
          el('code', { text: t.result.query })
        ])
      ]);
      hops.forEach(function (h) { box.appendChild(traceHop(h, t.result.accounts || {}, hops.length > 1)); });
      kids.push(box);
    }
    return el('section', { class: 'trace' }, kids);
  }

  function render() {
    var d = view.data; if (!d) return;
    var active = document.activeElement, keep = active && active.id === 'trace-q' ? { id: 'trace-q', v: active.value, s: active.selectionStart, e: active.selectionEnd } : null;
    var all = [].concat(d.claude || [], d.gemini || []);
    var list = all.filter(function (s) {
      if (view.tab !== 'all' && s.platform !== view.tab) return false;
      if (view.q && String(s.slot).toLowerCase().indexOf(view.q) < 0 && String(s.plan || '').toLowerCase().indexOf(view.q) < 0) return false;
      return true;
    });
    var up = list.filter(function (s) { return UP[s.state]; });
    var down = list.filter(function (s) { return !UP[s.state]; });
    var hlInDown = d.highlight && down.some(function (s) { return s.slot === d.highlight; });
    if (hlInDown && !view.scrolled) view.showDown = true;

    app.innerHTML = '';
    var left = new Date(d.expires_at).getTime() - Date.now();
    app.appendChild(el('header', {}, [
      el('div', { class: 'brand' }, [
        el('div', { class: 'mark' }, [el('i'), el('i'), el('i'), el('i')]),
        el('div', {}, [el('h1', { text: '号池实况' }), el('div', { class: 'sub', text: '账号状态、用量与近 24 小时应答情况，只读' })])
      ]),
      el('div', { class: 'meta' }, [
        el('span', { class: 'pill' }, [el('span', { class: 'live' }), document.createTextNode('更新于 ' + clock(d.generated_at) + ' · 每 30 秒刷新')]),
        el('span', { class: 'pill', text: left > 0 ? '链接 ' + rel(d.expires_at, true) + '失效' : '链接已过期' })
      ])
    ]));

    var cards = el('div', { class: 'cards' }, [platformCard('Claude', 'var(--claude)', d.summary && d.summary.claude), platformCard('Gemini', 'var(--gemini)', d.summary && d.summary.gemini)]);
    app.appendChild(tracePanel());
    app.appendChild(cards);

    if (d.highlight && !view.focus) {
      app.appendChild(el('div', { class: 'hl-banner show' }, [
        el('span', {}, [document.createTextNode('正在查看账号 '), el('code', { style: 'font-family:var(--mono);font-weight:650', text: d.highlight })]),
        el('button', { text: '定位', onclick: function () { focusHl(true); } })
      ]));
    }

    var tabs = [['all', '全部'], ['claude', 'Claude'], ['gemini', 'Gemini']];
    var input = el('input', { placeholder: '搜索账号代号或套餐', value: view.q, oninput: function (e) { view.q = e.target.value.trim().toLowerCase(); render(); var i = app.querySelector('.search input'); if (i) { i.focus(); i.setSelectionRange(i.value.length, i.value.length); } } });
    app.appendChild(el('div', { class: 'toolbar' }, [
      el('div', { class: 'seg' }, tabs.map(function (t) {
        return el('button', { class: view.tab === t[0] ? 'on' : '', text: t[1], onclick: function () { view.tab = t[0]; render(); } });
      })),
      el('label', { class: 'search' }, [svg('<circle cx="7" cy="7" r="5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M11 11l3.5 3.5" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>', 16, 16), input])
    ]));

    var table = el('div', { class: 'table' });
    table.appendChild(el('div', { class: 'row head' }, [el('div', { text: '账号' }), el('div', { text: '套餐' }), el('div', { text: '用量', style: 'grid-column:span 2' }), el('div', { text: '近 24 小时' }), el('div', { text: '状态' })]));
    if (!up.length && !down.length) table.appendChild(el('div', { class: 'empty', text: '没有匹配的账号' }));
    var mark = view.focus || d.highlight;
    up.forEach(function (s) { table.appendChild(row(s, s.slot === mark)); });
    if (down.length) {
      if (view.showDown) down.forEach(function (s) { table.appendChild(row(s, s.slot === mark)); });
      table.appendChild(el('button', { class: 'fold', text: (view.showDown ? '收起' : '展开') + '离线与已失效的账号（' + down.length + '）', onclick: function () { view.showDown = !view.showDown; render(); } }));
    }
    app.appendChild(table);
    app.appendChild(el('footer', {}, [
      el('span', { text: '只读视图：不含账号邮箱、凭证、代理与主机信息。' }),
      el('span', { text: '号池范围：近 7 天应答过的账号；用量为上游官方窗口。' })
    ]));
    if (keep) { var ti = document.getElementById('trace-q'); if (ti) { ti.value = keep.v; ti.focus(); try { ti.setSelectionRange(keep.s, keep.e); } catch (e) {} } }
    focusHl(false);
  }

  function focusHl(force) {
    var d = view.data; if (!d || !d.highlight) return;
    if ((view.scrolled || view.trace.q) && !force) return;
    var n = app.querySelector('[data-slot="' + CSS.escape(d.highlight) + '"]');
    if (!n) return;
    view.scrolled = true;
    n.scrollIntoView({ behavior: force ? 'smooth' : 'auto', block: 'center' });
  }

  var timer = null;
  function load() {
    if (!token) { gate('链接不完整', '请使用分享人发来的完整链接打开。', true); return; }
    fetch('/api/panel/pool-share/data', { headers: { 'X-Pool-Share': token }, credentials: 'omit', cache: 'no-store' })
      .then(function (r) { return r.json().then(function (b) { return { status: r.status, body: b }; }); })
      .then(function (r) {
        if (r.status === 401) {
          try { sessionStorage.removeItem(KEY); } catch (e) {}
          clearInterval(timer);
          gate(r.body && r.body.error && r.body.error.code === 'expired' ? '链接已过期' : '链接已失效', (r.body && r.body.error && r.body.error.message) || '请向分享人重新索取链接。', true);
          return;
        }
        if (!r.body || !r.body.ok) { if (!view.data) gate('暂时取不到号池数据', '请稍后刷新页面。', false); return; }
        view.data = r.body.data;
        if (view.data.request && !view.autoTraced) { view.autoTraced = true; runTrace(view.data.request); } else render();
      })
      .catch(function () { if (!view.data) gate('网络连接失败', '请检查网络后刷新页面。', false); });
  }
  load();
  timer = setInterval(function () { if (!document.hidden) load(); }, 30000);
  document.addEventListener('visibilitychange', function () { if (!document.hidden) load(); });
})();
</script>
</body>
</html>
"#####;

pub const POOL_ENTER_PAGE_HTML: &str = r#####"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="referrer" content="no-referrer"><title>正在进入只读后台</title>
<style>
:root{color-scheme:light dark;--bg:#f7f7f5;--fg:#1c1c1a;--mut:#6b6b66;--card:#fff;--line:#e4e4df}
@media (prefers-color-scheme:dark){:root{--bg:#141413;--fg:#ececea;--mut:#9a9a94;--card:#1d1d1b;--line:#2e2e2b}}
body{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);color:var(--fg);
font:14px/1.6 -apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif}
.card{width:min(360px,calc(100vw - 48px));padding:28px 28px 24px;background:var(--card);border:1px solid var(--line);border-radius:14px;text-align:center}
.spin{width:22px;height:22px;margin:0 auto 14px;border:2px solid var(--line);border-top-color:var(--fg);border-radius:50%;animation:r .8s linear infinite}
@keyframes r{to{transform:rotate(360deg)}}
h1{font-size:15px;font-weight:600;margin:0 0 4px}p{margin:0;color:var(--mut);font-size:13px}
.err .spin{display:none}
</style></head><body><div class="card" id="c"><div class="spin"></div><h1 id="t">正在进入只读后台…</h1><p id="m">只读权限，1 小时内有效</p></div>
<script>
(function(){
  var token = location.hash.replace(/^#/, '');
  try { history.replaceState(null, '', location.pathname); } catch (e) {}
  function fail(msg){
    document.getElementById('c').className = 'card err';
    document.getElementById('t').textContent = '没能进入后台';
    document.getElementById('m').textContent = msg || '链接无效或已过期，请回商务站重新打开';
  }
  if (!token) return fail('链接不完整，请回商务站重新打开');
  fetch('/api/panel/pool-share/session', { method: 'POST', headers: { 'X-Pool-Share': token }, credentials: 'same-origin' })
    .then(function(r){ return r.json().catch(function(){ return {}; }).then(function(j){ return { r: r, j: j }; }); })
    .then(function(x){
      if (!x.r.ok || !x.j || !x.j.ok || !x.j.data) return fail(x.j && x.j.error && x.j.error.message);
      localStorage.setItem('kin_console_token', x.j.data.token);
      localStorage.setItem('kin_console_user', x.j.data.user);
      location.replace(x.j.data.next || '/cc#/vm/');
    })
    .catch(function(){ fail('网络不通，请刷新重试'); });
})();
</script></body></html>
"#####;
