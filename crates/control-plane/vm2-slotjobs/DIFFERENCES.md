# vm2-slotjobs 与 Node 的差异登记

Node 基准：2.0.148.2（工作树 `src/`）。U1（12-10 用户决定）：Node 缺陷直接修、事后告诉用户；下列每条写明
文件:行、Node 行为、Rust 行为、理由。凡未列出的，等价性由 `tests/golden_faults.rs`（14 场景 52 步）与
`tests/golden_units.rs` 证明。

| 编号 | Node（文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| S9-1 | slot-recovery.mjs:733-745、kernel-watchdog.mjs:461-470、dead-slot-reaper.mjs:838 | 复活/看门狗/收尸不看 PG 待删队列（Node 的删除重试队列只在内存里） | 三者都跳过 `pending_deletes()` 里的槽（收尸返回 `deferred/pending_delete`） | 硬规矩：已删的槽不能被开机、重启或停机。Node 删除时文件已先删，所以实际不会遇到；Rust 的队列是持久的，多一道保险 |
| S9-2 | dead-slot-reaper.mjs:905-911 | 收尸只看迁移中与 maintenance hold，不看看门狗 hold（它自己拿 hold） | 另外跳过已被别人 hold 的槽（`deferred/watchdog_hold`） | 硬规矩「复活、看门狗、收尸都跳过看门狗 hold 中的槽」；hold 中通常是人工开关机或迁移，收尸等下一轮 |
| S9-3 | rust-kernel-supervisor.mjs:788-791 | 有本进程的在途请求时不重排定时器，等 `endWrapHop` 再试 | 同样不重启；另外按 `poll_ms` 照常再查一次（`on_hop_end` 也会立刻再试） | 安全网：数据面若漏调 `on_hop_end`，Node 会永远挂着这个重载请求 |
| S9-4 | pool-scheduler.mjs:1391-1398 | 每 5 秒对全部槽同时发健康查询（`Promise.allSettled`） | 同时最多 32 个，一个答完换下一个；没有应答的内核只占住自己的名额 | 350 槽同时连 350 个 socket 是一次性尖峰；总量不变、单槽间隔不变 |
| S9-5 | server.mjs:3514-3540 | 每 15 秒把所有 vm.json 重新读一遍找 `kernel_operation.phase=pending` | 先在注册表快照里找，有待续装的才调 vm2-slot 的续装 | 省 CPU（350 个文件每 15 秒解析一次）；判定条件与续装逻辑本身不变 |
| S9-6 | idle 重载：每槽一个 `setTimeout` | 每个待重载的槽一个定时器 | 一个 1 秒的扫描任务轮询到期项 | 350 个定时器→1 个；轮询粒度 1 秒，对 15 秒的 poll 无可见差别 |
| S9-7 | 各模块 `setConfig` 重排 `setInterval` | 改配置后立刻按新间隔重排（重排时间点从改配置算起） | 任务以固定细粒度 tick，按「距上次运行 ≥ 配置间隔」决定是否运行 | 不需要重新注册任务；首个运行时刻与之后的间隔与 Node 相同，改配置后的下一次运行时刻可能差一个 tick（≤5 秒） |
| S9-8 | dead-slot-reaper.mjs `concurrency=2` | 两个 worker 并行，日志顺序在槽之间交错 | 同为 2（`ReaperDeps::concurrency`）；黄金样例两边都用 1 以固定跨槽顺序 | 单槽内动作顺序与 Node 相同；跨槽交错本来就不确定 |
| S9-9 | catalog-monitor.mjs:358-372 | 启动 5 秒后先 models.dev 再 upstream；之后两个独立 setInterval | 两个 JobRunner 任务，upstream 首次等 models.dev 首次完成（最多 120 秒） | 等价；GPT 目录同步去掉（平台只有 Claude/Gemini） |
| S9-10 | health-probe.mjs:2172-2195 | anthropic/openai/google 三个定时器 | **已对齐**：`health-probe`（anthropic）、`health-probe:openai`（openai）与 `health-probe:google`（google）三个任务均按 `HealthProbePort` 排期执行 | 恢复 Codex/GPT 后台健康巡检 |
| S9-11 | vm-test-schedule.mjs:694-720、826 | 每槽一个 croner 任务 + 每 60 秒续窗扫描 | 1 秒任务向端口要「已到点的槽」并各自起任务；60 秒扫描同 Node | cron 计算与时区在 vm2-monitors `cron`（S9c）；这里只负责节拍与单飞 |
| S9-12 | kernel-watchdog.mjs:388 `healBridgesOffPath` | 桥修复在后台跑，跳过上一轮还没完的 | 相同（`BridgeHealer::heal_off_path`）；探测判死的代理照样按其原绑定重启 kin-egress，不换绑 | 与 D13 一致 |
| S9-13（SAFEFIX L1） | slot-capacity-reconciler.mjs:115-310 | 扩内存 / pids 只过滤 KVM、Codex 和状态 | Docker 槽另外跳过 PG 待删队列里的、迁移中的、看门狗 hold 中的（`auto_skip_reason`，与复活 / 看门狗 / 收尸同一条规则）；被跳过的槽仍计入本机内存预算 | 硬规矩「后台任务不碰待删、迁移中、被 hold 的槽」。线上全是 KVM 槽（本任务整个跳过 KVM），影响 0 |
| S9-14 | slot-capacity-reconciler.mjs:150 | `stats` 为 null 时直接返回 `skipped: stats_unreadable`，不留任何日志 | 同样跳过，但每槽每小时发一条 `stats_unreadable`（target `slot-capacity` 的 warn + ActionLog，走 `emit` 既有的按 key 限频） | 读不到 cgroup 统计的槽会一直停在创建时的限额、永远到不了计划目标，而这条以前没有任何迹象，只能从「限额没涨」反推 |
| S9-15 | kernel-watchdog.mjs:377-381、rust-kernel-supervisor.mjs:1256-1261 | 内核槽数与设置不一致就调 `ensure`：忙时改写 kernel.json 并排一次空闲重载，闲时直接重载；重载后仍不一致，下一轮再来 | 只在内核空闲时由看门狗重载，忙时等下一轮；同一个目标槽数只重载一次；kernel.json 在重载前写 | 看门狗本来每 20 秒看一次，不用另排队；内核起来后报别的槽数时，不会反复重启 |
| S9-16 | pool-scheduler.mjs:804-820 `getWorkerHealth` | 每 5 秒跑一轮，但上次应答还不满 5 秒就不查；应答总比触发晚一点，所以实际每 10 秒查一次 | 每轮都查 | 内核的并发上限和空闲槽按 `worker_health_ttl_ms` 的间隔进调度器和面板 |

## 未在本包实现（属于别的包，见 README 清单）

面板（P1/P4/P5）、数据面（D1/D3/D4）、存储（F3/F5）、Gemini（G4）、CRAG 商店与订阅（S8）、集群（S10）、
OAuth 锁续期与用量探测（S7）、vm2d 角色/信号/外部负载（F6）的任务，以及 S6b 的 wrap-cli 同步与 crag 成员摘要。

## S9b（12-11）：端口生产实现后的补充

端口实现与接线见 vm2-jobports（README、DIFFERENCES JP-1..9）与 vm2d DIFFERENCES「S9b」段。本包逻辑未改；
`guards::GuardRecover` 依赖的 `recoverSlot` 选项（`beforeStop` / `verifyAfter` / `clearUnschedulable`）由 vm2-slot
`SlotLifecycle::recover_with` 提供（黄金样例 `vm2-jobports/tests/golden/recover.json` 8 场景与 Node 相同）。
S9-1 的「跳过 PG 待删」在僵尸守卫的生产恢复端口里也做了（JP-4）。

## S9c（12-11）：预热 / 测试计划 / 健康探针的端口实现

实现在 vm2-monitors（README、DIFFERENCES S9c-01..10），vm2d `wire/monitors.rs` 接线。本包为此改了端口形状（逻辑不变）：

- `WarmupPort`：监控自己持有配置（Node `setConfig`），端口改为 `interval_ms()` + `tick()`；原先「本包遍历预热槽、逐槽调
  `step`」改由监控一次 tick 内完成（Node `tick()` 本来就是先查池成员、再逐槽算，拆开会多查一次池表）。`warmup_tick`
  已删；`warmup_config` / `is_warming` 保留给旧调用方。
- `HealthProbePort`：可选 `schedule` / `take_kick` / `run_on_start`，让任务按监控当前配置排期（`setConfig` 新开平台立即
  跑一次）；没实现这些方法的端口仍按 routing.json 排（旧行为）。`Gate::reset` 用于这次「立即跑」后的重排。
- S9-11 的 cron 计算现在在 vm2-monitors `cron`（croner 10 的 nextRun 逐字段移植，432 例对拍），不在 P6。
