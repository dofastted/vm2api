# vm2-monitors 与 Node 的差异登记（S9c）

Node 基准：2.0.148.2（工作树 `src/`）。凡未列出的，等价性由 `tests/*_golden.rs` 的黄金样例证明（见 README）。

| 编号 | Node（文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| S9c-01 | vm-test-chat.mjs:985 `postV1Loopback`、server.mjs:1028 | 测试计划与健康探针经本机 HTTP 回环打自己的 `/v1/messages`（主 Key + `x-kin-vm` 定槽 + 探针带 `x-kin-health-real: 1`） | vm2d 走进程内数据面入口（`InProcessChat`，同一个 `/v1/messages` 处理函数，无 socket）；**rust/main 的数据面还不认 `x-kin-vm` 定槽（`pin_vm_id: None`），也没有 health-real 的计费/额度豁免**，所以 `DATAPLANE_PIN_READY = false`：传输层直接回 `pin_unsupported`、不发请求（计划记一次失败、探针记 `probe_failed`） | 不定槽的请求会被调度到别的槽上，等于给无关账号发真实请求、并按普通请求计费——违反「只在 Node 会发的条件下发、不额外消耗账号额度」。D6 在数据面接上定槽与 health-real 后把常量改为 `true`（见下方「交给主会话」） |
| S9c-02 | health-probe.mjs:1720 / :2172 | openai 平台有自己的定时器与快照 | **已对齐**：`HealthProbeMonitor` 支持 `platform: "openai"` 的定时调度（`health-probe:openai`）、`all_models: true` 经 `HealthWorld::gpt_models()` 展开 GPT 公开模型列表、Codex 槽位实测探活与快照视图 | 恢复 Codex/GPT 健康巡检与手动/定时探活 |
| S9c-03 | vm-test-chat.mjs:1107 Codex 分支 / vm-test-schedule.mjs Codex 计划 | Codex 槽走 `/v1/responses`、OAuth 刷新 | **已补齐（#4345）**：Codex 槽经 `gpt_model_policy`（含 `-fast` 别名）、Codex 凭证检查与 `POST /v1/responses`（`codex_cli_rs` UA、`reasoning.effort`、`consume_responses` SSE/JSON 解析与 `require_codex_terminal`）运行测试聊天与 `test_schedule` 默认模型；ABI 2 共享内核模式下 401 RT 刷新由 `/v1/responses` 数据面内核单写者处理，不从控制面重复刷 RT | 恢复 Codex 测试聊天能力；ABI 2 单写者红线 |
| S9c-04 | health-probe.mjs:1432 `googleAccountServesModelWithQuota`、:1459 `extractOnlineGeminiModelIds`、:1505 google 目录 | Gemini 额度窗口判定、在线模型抽取、Gemini 策略目录 | 谷歌半边保留 Node 的簿记（目录失败 / 无账号 / 逐模型快照），账号是否支持只按「精确或 base key 相同」判断，不看额度窗口；`all_models` 的 Gemini 目录为空；探测请求本身是 `HealthWorld::run_gemini`（vm2d 未接，`has_gemini() = false` → 不排定时） | Gemini 归 G7；不碰 Gemini 额度逻辑 |
| S9c-05 | warmup-monitor.mjs:163 `getDb()` | SQLite/PG 同步库 | PG heavy 池上同样的 SQL（`FATAL_ERROR_SQL` / `SUCCESS_PRED`，参数 `$1/$2`） | 数据只在 PG |
| S9c-06 | warmup-monitor.mjs:206 `syncScheduler('warmup_graduate')` | `schedulerRuntime.syncConfigNow` 立即推送 | `SchedulerHandle::request_resync("warmup_graduate")`（拓扑重建由 TOPO 的监听立即执行） | 进程内只有一个调度器，等价 |
| S9c-07 | vm-test-schedule.mjs:688 croner 每槽一个定时器 | 每个计划一个 `setTimeout` | 计划保存下一次运行时刻，1 秒任务取到点的计划（`due_runs`）后从当前时刻重排；croner 的 `nextRun` 逐字段移植（5 段、时区、夏令时歧义取早、跳过取晚），432 例对拍 | 无需每槽一个定时器；到点误差 ≤1 秒 |
| S9c-08 | vm-test-schedule.mjs:363 `SettingsRepo` | 同步读写 settings 表 | 启动时读入 `vm_test_schedule*` 行，内存读、按序写穿到 PG（`ScheduleRows`） | vm2d 是这些键的唯一写者（同 vm2-hostports H-1） |
| S9c-09 | health-probe.mjs:2155 `start()`、:2203 `setConfig` | `setInterval` + `queueMicrotask` 立即一次 | S9 任务按监控自己的配置决定间隔（`schedule`）；`setConfig` 新开的平台由 `take_kick` 在下一跳（≤5 秒）立即跑一次并重排 | 与 S9-7 相同的节拍模型 |
| S9c-10 | server.mjs:769 `inheritRpm` | `inheritVmScheduling(id, { rpm: true })` 还会 `accountQuota.setMaxRpm` | 写回记录的 `maxRpm`（层级值）+ `rpmOverride:false`，账号限额随下次拓扑重建生效 | 账号额度热更新接口未由 owner 暴露（同 vm2d P6 `account_limits_changed`） |

## 交给主会话

- **数据面定槽 + 探针豁免（D6）**：`serve_messages` 需要 ① master key + 合法 `x-kin-vm`（或 `x-kin-pin-vm`）时把
  `RunArgs::pin_vm_id` 设为该槽、acquire 带 `pin_node_key = claude_vm:<id>` 与 `is_admin_diagnostic`；② master key +
  `x-kin-health-real` 时 `countUsage=false`（不推进 lastUsed / 带宽结算）与 `ingestHeaders(..., usage=null, countRequest=false)`
  （handle-protocol.mjs:3578、:3739、:5266）。接好后把 `vm2d/src/wire/monitors.rs` 的 `DATAPLANE_PIN_READY` 改为 `true`。
- **pool-maintenance**（`PoolHealthPort`，调度器 worker 健康缓存）归 TELEM。
