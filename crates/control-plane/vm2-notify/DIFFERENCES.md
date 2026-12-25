# vm2-notify vs Node (NOTIFY3)

Ports `notify.mjs` (`classifyAccount`, `summarizePoolAvailability`, `detectPoolNotifyEvents`,
`formatNotifyMessage`, `createNotifyMonitor`) and `notify/{snapshot,noise-engine,report-scheduler,templates}.mjs`.

**Golden** (`tests/notify3_golden.rs`, generator `tests/golden/gen/notify3.mjs`): the real Node monitor
(`createNotifyMonitor` + `collectOperationalSnapshot` + noise engine + templates + `createReportScheduler`)
on synthetic slots / Gemini envs / hosts / cluster nodes / API keys / CRAG licenses, fake clock, fake
send, fake SQL rows, in-memory audit repo. 3 scenarios (production config; legacy events with ratio
pools and send failures; quiet hours + no aggregation + skip_if_unchanged + partial failures) x 18
steps (8 checks crossing midnight and the digest interval, 5 previews, report watermarks, a forced
monthly report) + test messages: **330 comparisons, 55 messages, 0 diffs** (run result, every message
html/text/title/severity + channel filter, delivery rows, incident states, monitor status).

**Unit golden** (`tests/notify3_units_golden.rs`, generator `tests/golden/gen/notify3_units.mjs`): 308
cases of the pure functions on odd inputs (missing / string / NaN fields, date-only and invalid expiry,
4 time zones incl. DST, toFixed ties, long lists, HTML escaping) — detectOperationalSignals,
dayStartIsoInTz, parseExpiryTimestampMs, periodKeyFor, isWithinQuietHours, summarizePoolAvailability,
classifyPlatformAccounts, reducePeriodStats, collectServerSnapshot, formatNotifyMessage,
renderReport / Incident / RecoveryMessage, renderNotifyPreview: **0 diffs**.

**整机 (whole process)** (vm2d `tests/notify3_process.rs`, PG): the assembled `vm2d` binary with `routing.notify` enabled (Telegram → fake endpoint via `VM2D_NOTIFY_TEST_ENDPOINT`) and one slot whose refresh failed: the leader job runs the first check at boot (`run_on_start`; it sent the digest like Node until NOTIFY3-9), `POST /notify/check` after the 30 s debounce sends exactly one pool alert, `POST /notify/send-report daily` one daily report; `GET /notify/deliveries?decision=sent` lists them, `GET /notify` shows the monitor state, preview and efficiency answer.

**End to end** (vm2d `tests/notify3_e2e.rs`, PG): real `ProcessNotify` Telegram sender to a fake
endpoint + PG audit: one Anthropic pool-empty alert (after the 30 s debounce) and one daily report
reach the endpoint once each (text = template), `list_deliveries` shows both `sent` rows; the production SQL reads (`ProcessPorts::ops`: period stats, anthropic-400 attempts, today's revoked) return the Node predicate counts on seeded rows.

| # | Node | Rust | Why / effect |
|---|---|---|---|
| NOTIFY3-1 (①-B) | `localeCompare` on slot ids (today's issue list order) | lowercase compare, then lowercase-first | same order for ASCII slot ids |
| NOTIFY3-2 (①-B) | `Intl` throws on an unknown `timezone` → per-function fallbacks | unknown zones read as UTC (vm2-panel `tz`) | `normalizeNotifyConfig` keeps any string; production uses Asia/Shanghai |
| NOTIFY3-3 (①-B) | `runOnce` while one is in flight returns the same promise | waits for the running check and returns its result | same observable result |
| NOTIFY3-4 | Claude / Codex slots classified from the stored credential text and `availability.key` | rows with live scheduler fields use `health.rs`: the enforced `health_verdict`, then the two-state fields; while the scheduler has no live node (hydrating) those fields carry the slot record only; rows without them keep the Node rules | same state as the VM page: bans are named as bans, suspected bans and transient faults raise no credential alert, busy slots stay valid, switched-off and empty slots are counted apart (`fault`, `inactive`, `enabled`, `off`), and "today" uses the start of the problem instead of the last probe or refresh |
| NOTIFY3-5 | a slot stopped by the dead-slot reaper raises `vm_down` | not monitored | its credential death was already reported |
| NOTIFY3-6 | credential alerts grouped by platform and deduplicated in memory | one incident per account and state, kept open in `notify_incident_state` while the account is dead | a flap, a restart or an upgrade does not repeat it; an account that died in the last 24 h while the process was down is still reported; a failed delivery is sent again |
| NOTIFY3-7 | an incident is over at the first check without its signal | over after 30 minutes without it (`RECOVERY_HOLD_MS`); a worse severity is confirmed for the debounce time | values crossing a threshold back and forth send one alert and one recovery |
| NOTIFY3-8 | `pool_empty` and `pool_low` are two incidents; threshold is `min_available` | one incident per pool, raised to p0 when empty; the threshold is at most the number of enabled accounts | an emptied pool is not announced as "recovered from low"; a small pool with every account working is not low |
| NOTIFY3-9 | `ban_burst` alert, digest whenever something changed, daily repeat of expiry alerts | no `ban_burst`; with `skip_healthy_digest` no digest; expiry reported on entering the warning period, at 3 days and when expired; keys issued for less than the warning period are skipped | each of these repeated an alert already sent |
| NOTIFY3-10 | error rate counts every SLA error; host CPU is load average / cores | caller errors (4xx except 401/403) are left out, and "no account" errors too while the pool alert is open; CPU is measured from `/proc/stat` | panel SLA and panel CPU are unchanged |
| NOTIFY3-G1 (②, vm2d ProcessPorts) | `collectOperationalSnapshot` reads `geminiScheduler.environmentRestriction(id)` (live restriction table), `clusterManager.list()` (remote nodes) and `geminiSlotPrefs` (manual Gemini subscription expiry) | vm2d feeds Gemini environments (`PoolLive::gemini_envs`, the list the topology last read) and the CRAG license scan (P8 `SlotLicenses::get(vm, false, true)`, non-Codex slots, 300 s cache = `createCragLicenseScan`); the live restriction falls back to the env's own `restriction` field, cluster nodes are not read, Gemini manual subscription expiry is not checked | Gemini cooldown counted from the env record only; production has no cluster nodes; Gemini subscription-expiry alerts not raised (Claude subscription, API key and CRAG license expiry are) |
| NOTIFY3-G2 (②) | `snapshotVmConnectivity`: `vmNodeReady` (remote node link) + `kernelFaults` | status only (`runtime_stopped/dead/error`) | `vm_down` for node_offline / kernel_faulted not sent (production has no remote nodes; the scheduler still excludes faulted kernels) |
| NOTIFY3-G3 (②) | live RPM from the concurrency cache, usage_logs fallback | usage_logs last 60 s always | report "实时 RPM" may differ slightly |
| NOTIFY3-G4 (② 切换后再做) | Feishu / DingTalk senders | `<channel>_sender_unported` | production has only Telegram enabled; **email (SMTP) is ported** (vm2d `wire::smtp`, golden 36 cases 0 diffs vs `sendEmailNotify`) |
