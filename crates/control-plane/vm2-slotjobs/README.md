# vm2-slotjobs（S9：槽后台循环）

Node 把这些循环全放在一个主线程上跑（`setInterval` + running 标志），主线程打满正是重写的起因。这里每个循环都是
`vm2_jobs::JobRunner` 上的一个任务（单飞、leader-only、打散、超时、Skip），只读内存里的槽记录快照，经 `world`
里的 trait 碰外界，不阻塞运行时线程。

## 硬规矩

- 复活、看门狗、收尸（dead-slot-reaper）跳过：迁移中（`migration_pending` / `slot_migration.status=running`）、
  `needs_attention`、看门狗 hold 中、PG 待删队列（`PgVmMirror::pending_deletes()`）里的槽（`tests/skip_rules.rs`）。
- 复活绝不换出口：开机走生命周期的出口端口（保持 / 拒绝）；探测判死的代理保持绑定（D13）；手动停用、删除、IPv6
  屏蔽 → `proxy_unavailable`。
- 不因镜像变化重建未钉镜像的 KVM 容器（D10–D12）；这里没有任何重建路径，只调生命周期命令。
- 集群节点上的槽只经 S10 的钩子（`world` 里的 `NodeHooks`），远端部分归 S10。

## 61 项任务清单

`tests/catalog.rs` 逐项核对名字、顺序、leader 标志（对照 `tests/golden/background_jobs.json`，即 inventory
`runtime.json` 的副本），并检查每个 S9 项都以同名、同 leader 标志、同间隔注册在 `register::register_all` 里。
表格由 `catalog::checklist_markdown()` 生成（测试保证 README 与代码一致）。

| # | Node 任务 | leader | 间隔 | 单飞 | 归属 | Rust |
|---|---|---|---|---|---|---|
| 0 | scheduler-telemetry-push | - | 2s | 是 | owned by D3 | embedded scheduler (dataplane D3) |
| 1 | scheduler-config-sync | - | 事件 | 是 | owned by D3 | embedded scheduler (dataplane D3) |
| 2 | scheduler-lease-heartbeat | - | 30s | 是 | owned by D3 | embedded scheduler (dataplane D3) |
| 3 | scheduler-persistence-drain | L | 1s | 是 | owned by D3 | scheduler persistence (D3 + vm2-store F5) |
| 4 | scheduler-telemetry-throttle | - | 200ms | 是 | owned by D3 | embedded scheduler (dataplane D3) |
| 5 | scheduler-crash-respawn | - | 事件 | 是 | owned by D3 | no kin-scheduler child once embedded (D3) |
| 6 | standby-promote-retry | L | 事件 | 是 | owned by F6 | vm2d role/promotion (vm2d/src/app.rs) |
| 7 | pool-maintenance（槽内核健康） | L | 5s | 是 | **S9** | pool_maintenance.rs |
| 8 | pg-log-writer | - | 200ms | 否 | owned by F5 | vm2-store LogWriter |
| 9 | write-behind-drain | - | 事件 | 是 | owned by F5 | vm2-store batch writers |
| 10 | account-quota-flusher | L | 1s | 否 | owned by F5 | vm2-store QuotaFlusher |
| 11 | api-key-usage-flusher | L | 1500ms | 是 | owned by F5 | vm2-store BillingFlusher |
| 12 | credential-lifecycle-flush | - | 2500ms | 否 | owned by F5 | vm2-store LifecycleFlusher |
| 13 | evidence-store-flush | - | 60s | 否 | owned by D4 | dataplane evidence store |
| 14 | rate-limit-window-flush | - | 事件 | 是 | owned by D1 | dataplane rate limits |
| 15 | live-log-cache-dispatch | - | 事件 | 是 | owned by P4 | panel live log cache |
| 16 | panel-session-renew-save | - | 事件 | 是 | owned by P1 | panel sessions |
| 17 | vm-db-sync-watch | - | 事件 | 是 | owned by S1 | vm2-slot pg_mirror (retry_pending) + vm2d inotify |
| 18 | issued-tool-replay-persist | - | 事件 | 是 | owned by D4 | dataplane tool replay |
| 19 | crag-member-digest-persist | - | 事件 | 是 | owned by S6b | wrap-cli runtime debounce (vm2-slot) |
| 20 | dashboard-aggregator | L | 60s | 是 | owned by P4 | usage dashboard aggregation |
| 21 | request-log-cleanup | L | 600s | 是 | owned by P4 | request log retention |
| 22 | backup-scheduler | L | 600s | 是 | owned by P5 | backups |
| 23 | kernel-watchdog | L | 20s | 是 | **S9** | watchdog.rs (+ bridge.rs heal pass) |
| 24 | slot-capacity-reconciler | L | 30s | 是 | **S9** | capacity.rs |
| 25 | cli-node-guard | L | 15s | 是 | **S9** | cli_node_guard.rs |
| 26 | crag-zombie-guard | L | 600s | 是 | **S9** | crag_zombie.rs (default off) |
| 27 | dead-slot-reaper | L | 30s | 是 | **S9** | reaper.rs (VM half; Gemini env half = G4) |
| 28 | slot-revive-on-boot | L | 一次性 | 是 | **S9** | revive.rs |
| 29 | kernel-install-resume | L | 15s | 是 | **S9** | kernel_install.rs → vm2-slot lifecycle::kernel_op |
| 30 | host-memory-pressure | L | 15s | 是 | **S9** | host_memory.rs (node samples via S10 hook) |
| 31 | warmup-monitor | L | 600s | 是 | **S9** | warmup.rs (default off) |
| 32 | vm-test-schedule | L | 60s | 否 | **S9** | test_schedule.rs (per-slot cron + 60s window scan) |
| 33 | health-probe | L | 600s | 否 | **S9** | health_probe.rs (anthropic 600s, google 3600s; openai dropped) |
| 34 | credential-refresh-monitor | L | 300s | 是 | **S9** | logic S7 (vm2-oauth RefreshMonitor); JobRunner wiring here |
| 35 | usage-probe-monitor | L | 60s | 是 | owned by S7 | vm2-oauth (usage-probe-monitor still on S7's todo list) |
| 36 | catalog-monitor | L | 21600s | 否 | **S9** | catalog_monitor.rs (start 5s; models.dev 24h; upstream 6h) |
| 37 | notify-monitor | L | 60s | 是 | owned by P5 | notifications |
| 38 | proxy-pool-probe | L | 600s | 是 | **S9** | proxy_probe.rs (verdicts: vm2-slot proxy_pool, S5) |
| 39 | cluster-health | L | 30s | 否 | owned by S10 | vm2-cluster |
| 40 | node-egress-socks（监听器） | - | 事件 | 否 | owned by S10 | vm2-cluster |
| 41 | cluster-socket-relays（监听器） | L | 事件 | 否 | owned by S10 | vm2-cluster |
| 42 | foreign-load-writer | - | 1s | 是 | owned by F6 | vm2d/src/foreign_load.rs |
| 43 | foreign-load-reader | L | 1s | 是 | owned by F6 | vm2d/src/foreign_load.rs |
| 44 | crag-entitlement-refresh | L | 15s | 是 | owned by S8 | vm2-crag shop/jobs.rs crag_subscription_expiry_refresh |
| 45 | gemini-crag-subscription-maintain | L | 15s | 是 | owned by G4 | gemini |
| 46 | crag-shop-activation-poll | L | 2s | 是 | owned by S8 | vm2-crag shop/jobs.rs |
| 47 | crag-shop-order-expiry | L | 60s | 是 | owned by S8 | vm2-crag shop/jobs.rs |
| 48 | crag-shop-catalog-warm | L | 300s | 否 | owned by S8 | vm2-crag shop/jobs.rs |
| 49 | gemini-warm-environments | L | 30s | 是 | owned by G4 | gemini |
| 50 | gemini-account-check | L | 60s | 是 | owned by G4 | gemini |
| 51 | gemini-usage-probe | L | 60s | 否 | owned by G4 | gemini |
| 52 | lifecycle-usage-history-backfill | L | 一次性 | 是 | owned by F5 | vm2-store one-shot |
| 53 | node-plan-sync | - | 一次性 | 否 | owned by S10 | node slot plans (vm2-cluster) |
| 54 | restart-policy-sync | L | 一次性 | 是 | **S9** | restart_policy.rs |
| 55 | startup-wrap-sync | L | 一次性 | 是 | owned by S6b | vm2-slot wrap-cli sync (vm2d activation hook) |
| 56 | exclusive-pass（SIGHUP） | L | 事件 | 是 | owned by F6 | vm2d signals |
| 57 | kernel-reload-when-idle | - | 15s | 否 | **S9** | idle_reload.rs (one 1 s sweep for all slots, 15 s poll) |
| 58 | cache-runtime-listeners | - | 事件 | 否 | owned by F3 | vm2-store NOTIFY listeners |
| 59 | daily-session-gate-hydrate-retry | - | 事件 | 是 | owned by D3 | dataplane daily session gate |
| 60 | oauth-refresh-lock-renew | - | 每项 | 否 | owned by S7 | vm2-oauth lock renewal |

## 等价性与负载

- `tests/golden_faults.rs`：Node 原循环（`tests/golden/gen/gen.mjs`，看门狗、开机复活、桥修复、收尸、空闲重载）
  在假世界里注入故障（内核 socket 消失、容器退出、代理 dead、迁移中断、空闲重载条件满足、预算耗尽到 fault、
  主体漂移、陈旧锁、收尸停机失败退避、排空超时），14 个场景 52 步，每步的动作序列与记录字段变化逐条相同。
- `tests/golden_units.rs`（`gen/units.mjs`）：两段槽内脚本逐字节相同；39 行目标判定；看门狗/僵尸/收尸/内存压力
  配置规整；僵尸扫描解析 7 例、内核忙判定 13 例、压力档位 11 例；僵尸守卫 12 个场景、容量对账 9 个场景。
- `tests/skip_rules.rs`：迁移中、needs_attention、看门狗 hold、PG 待删四类槽，复活/看门狗/收尸都不碰；复活不改出口。
- `tests/load.rs`（`--release` 才断言）：350 个合成槽、全部 S9 任务注册在同一个 JobRunner 上、模拟 15 分钟。
  本机实测：进程内 0.049% 单核；健康查询全走 Unix socket（含假内核一端的系统调用）0.170% 单核。预算 30%。

重新生成黄金样例：`NODE_MODULES=<项目>/.cache/vm2-merge-201201/node_modules bash tests/golden/gen/run.sh`
（脚本自己建/删 node_modules 软链接和临时目录，PATH 上放一个总失败的假 docker）。

## vm2d 接线（集成时做）

`register::register_all(&runner, SlotJobs { .. })` 注册全部 S9 任务；缺哪个端口就不注册哪个任务。

**12-11 S9b 现状**：生产实现在 vm2-jobports（`RestartPolicyPort`、`CgroupPort`、`SlotShell`、`GuardRecover`、
`StopPort`/`WatchdogReset`、`KernelInstallResumePort`、`NodeHooks`、`CatalogPort`）与 vm2d `wire/jobs.rs`
（`SchedulerHooks` = `EngineSchedulerHooks`），vm2d 已注册容量、cli-node 守护、僵尸守卫、收尸、内存压力、
重启策略、续装、目录（models.dev）；S9c（12-11）补上 `WarmupPort`、`TestSchedulePort`、`HealthProbePort`（vm2-monitors）；仍无实现：`PoolHealthPort`（归 TELEM）、
`ProxyProbePort`、`EgressPort`（桥修复）、`CragGate`（看门狗闸）。端口表见 vm2-jobports README。下表是最初的接线要求：

| 端口（`world.rs` / 各模块） | 由谁实现 | 说明 |
|---|---|---|
| `SlotRecords` | vm2-slot 注册表 + `SlotExecutor` + `PgVmMirror` | `list()` 必须是内存快照（不要每次解析 vms/*.json）；`run_serial` = `exec.run`，排他作业中返回 false；`pending_deletes` = `PgVmMirror::pending_deletes()` |
| `KernelPort` | 内核 socket 客户端（D3） | `health` 800 ms / 节点槽 8 s；`ensure` = `ensureRustKernel`；`slot_mismatch` 可改写 kernel.json |
| `ContainerPort` / `CgroupPort` / `RestartPolicyPort` | vm2-slot `docker_engine`（本机）/ S10（节点） | `observe` 1.5 s 上限，任何失败都是 `Unknown`；`inspect` 守护进程不可达返回 Err |
| `BootPort` | `SlotLifecycle::power_on(id, StartBy::Auto, false)`（Node 的 `powerOnSlot` 不加槽锁；建议经 `exec.run` 排队，免得和人工开关机并发） | 出口只经 `ExitPort::boot(BootKind::Revive)`：保持或拒绝（`proxy_unavailable`），绝不换绑 |
| `reaper::StopPort` | `SlotRuntime::stop`（已在槽队列里，不能再提交 `SlotCmd::Stop`） | 停机失败不改 status |
| `guards::GuardRecover` | `SlotCmd::Recover { internal: true }` 且不清不可调度；`park` = `markUnschedulable(maintenance_failed)` | 恢复前后要调传入的 `before_stop` / `verify_after` |
| `guards::SlotShell` | vm2-slot `slot_exec` + Engine exec（节点槽经 S10） | `native_host`、`baked_kernel_setup`（`NODE_CLAUDE_SETUP_PY`，未移植，S10/S6b 提供）、`live_tokens`（P2 终端） |
| `NodeHooks` | S10 | `link_ready`、`kernel_reachable`（中继 socket 在）、`bridge_status`/`heal_bridges`、`node_memory`、`node_ids` |
| `EgressPort` | vm2-slot `egress` | 只重启 kin-egress，不碰绑定 |
| `SchedulerHooks` | 数据面调度（D3） | `wait_drained`、`push_unschedulable`、`inflight`、超时 fault hold |
| `misc::*Port` | P4/P5/P6/S5/S7 | 预热、测试计划、健康探测、目录、代理探测、凭据刷新（`RefreshMonitor` 已实现 `RefreshPort`） |
| `WatchdogPort`（vm2-slot 生命周期） | 用本包的 `Holds` + `KernelWatchdog::reset` | 生命周期的 hold/release 必须进同一个 `Holds`，看门狗才会让开 |
| `IdleReload` | 数据面在请求结束时调 `on_hop_end(id)`；凭据/配置切换调 `request(vm, require_live, None)` | |

启动顺序与 Node 相同：容量对账先跑一轮，看门狗才开始；`slot-revive-on-boot` 与 `restart-policy-sync` 在第一次允许
leader 任务时各跑一次（leader 启动即跑，standby 在提升时跑）；`KIN_CRS_MOCK=1` 时不注册复活、重启策略、续装、目录同步。
凭据刷新首跑延迟用 `refresh_first_delay`（切换时设 600 秒）。
