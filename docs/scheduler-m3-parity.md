# M3 调度对照：v1.4.238 JS 调度 → Rust kin-scheduler

v1.4.243（4e0068de，dofastted/vm2api#1994）把调度切到 Rust kin-scheduler。本文逐条对照 238 的调度规则（`pool-scheduler.mjs` 及其依赖 slot-model-gate、seat-planner、schedule-state、quota-window、account-quota、claude-tier、tier-limits、failover-runner），列出每条规则在 243+ 的去向，以及本分支补齐了哪些。

> **Legacy 边界说明**：Rust `kin-scheduler` 已接管全局调度主链路；残留的 Node 旧调度兼容逻辑（`AccountQuota` / 兼容门禁等）与控制面本地缓存业务代码已归为 Legacy，计划在 **`1.5.15`（`v1.5.150` 系列）版本之后全面下线**。

判定规则：
- **有意删除**：只认代码里写明的证据（注释、PR 里的具体说明）。PR 正文里泛泛的一句 "Removes legacy Node scheduling state" 不算证据。
- **丢失**：没有证据的删除。
- 修复优先级：打错号 > 挂起或长等待 > 仅影响负载均衡。

缩写：
- PS238 = `v1.4.238:src/lib/pool/pool-scheduler.mjs`；FR238 = `v1.4.238:src/lib/pool/failover-runner.mjs`
- SR = `src/lib/scheduler/scheduler-runtime.mjs`；FR = `src/lib/pool/failover-runner.mjs`
- ENG / ADM = `scheduler/crates/scheduler-core/src/engine.rs` / `admission.rs`

## 1. 本分支补齐的规则

### Claude 额度窗口与调用闸线（#2165）

Claude 遥测使用 `listQuotaFromHeaders` 的有效被动窗口，不以保留的 flat `/usage` 观测覆盖当前窗口。过期或缺失读数显式发送 0，清除 Rust 保留的旧百分比；这不改写账号中的官方/被动观测、主动查询校准或重置回放保护。

`claudeQuotaGate` 按现有 AccountQuota 语义计算全局和 VM 的 `block_on_5h/7d`、档位阈值及 `gate_overshoot`，通过已有 `schedulable` / `unschedulable_reason` 传给 Rust。Rust 不再为 Claude 叠加固定 95% 门禁。Codex 阈值、exhaustion guard、失败冷却、管理员诊断 pin、租户及 Key 范围不变，无 schema / IPC 变更。

控制面 JavaScript 与 `kin-scheduler` 必须一起更新：Docker 构建会重编 scheduler；本机 Node/systemd 部署需先执行 `npm run build:scheduler`，再重启控制面。只替换其中一端不能完成修复。回归入口为 `scheduler-claude-quota`、`scheduler-claude-quota-native` 和 Rust `admission_codex_quota_tests`。

| 规则 | 238 位置 | 243 去向 | 本分支 | 线上影响（修复前） |
|---|---|---|---|---|
| `pool.fable_requires_max`：Fable 只进 Max；池里没有 Max 时立即 429 `fable_requires_max` | slot-model-gate `slotAllowsModel`；PS238:2193、2928；FR238:1376 | 无（只剩面板和健康探测在用） | c79f47f3：SR `#computeAllowedNodeKeys` 调 `slotAllowsModel`；pool_exhausted 改写成 429；面板角标和派发共用 `slotDeniesFableForPlan` | **打错号 + 挂起**：Fable 落到 Pro。开了遥测的 Pro 槽上，CRAG 吞掉 credits 429，请求挂满 600s（见第 3 节） |
| `unified.model_denied_until`：上游拒过的模型冷却期内不派 | slotAllowsModel | 无 | c79f47f3（同上） | 打错号：每个请求先打一次已知不支持的号 |
| 按模型冷却 `modelCooldownKeys`（含 Fable 族键）、Fable 7d_oi `fable_quota`、周拆分 `fable_split`/`regular_split` | PS238:2337-2365 | Rust 只按精确模型冷却，并且只有 429/529 才写 | 20ee66f3：`claudeModelWaitGate` | 打错号：Fable 某变体被限后，其他变体仍派到同一号 |
| 节点闸：account_disabled、proxy_required、proxy_desynced/worker_proxy_missing、kernel_faulted、node_offline、no_credential/oauth_*、credential_blocked、concurrency_disabled、worker_unhealthy | PS238:2160-2396 `checkEligibility`；schedule-eligibility.mjs | 每 2s 一次的遥测一律写 `schedulable=true`，健康探测写的 false 会被覆盖 | 34fd5809：`claudeNodeGate` 接进 `buildTelemetryBatch` | **打错号/风控**：无代理、代理失配（出口 IP 和账号对不上）、凭据已死、worker 不可达的槽照样接流量 |
| `pool.keep_pin_on_model_gate`（线上开）：home 只是不能服务这个模型时借号一次，pin 不动 | PS238 reconcileSticky 1881-1892；FR238 bindAll 1096 | 无；commit 无条件改 `pinned_node` | 822b4a99：proto `keep_pin_on_model_gate` + `model_gated_node_keys`，lease 带 `keep_session_pin` | **打错号**：补上 fable 闸之后，Pro 会话发一轮 Fable 就永久搬到唯一的 Max |
| 摘要分叉、seatless 短探针跟着会话 pin 走 | PS238 selectDirect/familyVmId 2711；reconcileSticky | `is_ephemeral_probe` 跳过 L1、父会话跟随和 L2 | ac60bd63：engine 对 ephemeral 做只读跟随（`ephemeral_follow_session`） | 打错号：同一段对话的内容进了别的账号 |
| `failover.keep_session_home`（线上开）+ `home_slot_busy_retry_ms` / `home_slot_busy_max_wait_ms` | FR238:1181-1244、1362、1770-1778 | src 里没有读取方 | e8e47d2c：FR `isHome` 分支 | **打错号**：续聊会话出错就重放到别的号（违反用户裁定"会话不跨号"） |
| `quota.exhaustion_guard`（线上开）：≥stop 停号；new_session～stop 之间只放已 pin 的会话 | PS238:380-460、2203-2218 | Rust 固定 95% 剔除；85–95% 只降排序子桶，新会话照进 | 26515cbe：遥测 `new_sessions_blocked` / `quota_guard_stop` | 打错号：临界号继续接新会话 |
| 宿主内存 critical：不接新会话，续聊的 sticky VM 保留 | PS238 filterByHostMemory 299-304 | ADM 对所有请求硬剔除 | 26515cbe：`filter_members_for(continuing_node)` | 打错号：内存告急时续聊会话被迫换号 |
| batch_group 成员（线上 key_36b7 开）：按成员键粘号；同成员不串行 | HP238 batch 段；FR238:976-979 | 成员被当成 ephemeral：不粘号、不计会话、不计 RPM | 3df438a2：`skip_session_gate`，成员不再是 ephemeral | **打错号**：分组形同虚设，批处理散到全池（关联簇） |

每个提交的说明都按"238 行为 / 243 行为 / 修法 / 测试"写，用例以 238 行为为预期：
- 真二进制：`test/unit/scheduler-m3-parity-{fable,session-home}.test.mjs`
- 纯函数和遥测：`test/unit/scheduler-m3-parity-node-gates.test.mjs`
- Rust：`scheduler-core/tests/{admission_affinity,session_gate}_tests.rs`

## 2. 全量对照表

### 2.1 逐候选资格闸

| 规则 | 238 位置 | 243+ 去向 | 状态 | 线上影响 |
|---|---|---|---|---|
| vm.policy.allowed_models | slot-model-gate:163 | SR allowlist → allowed_node_keys | 已迁移 | — |
| 平台/模型族互斥（GPT↔Claude 槽） | PS238:608、slot-model-gate:150 | SR 按 modelFamily + nodeTypes 过滤 | 已迁移 | — |
| 租户隔离 vmMatchesOwnerScope | PS238:1978 | owner_id → ADM:104 | 已迁移 | — |
| Key 范围 keyAllowsVm | PS238:1979 | allowed_vms / Rust 池成员 / allowed_pool_ids | 已迁移 | — |
| 排除表 excluded | PS238:1981 | exclude_nodes | 已迁移 | — |
| 调度关 / vm.unschedulable / VM 状态 | schedule-eligibility:104 | 遥测 schedulable | 已迁移 | — |
| IPv6 出口关闭 | schedule-eligibility:106 | proxy_ready | 已迁移 | — |
| fable_requires_max、model_denied_until | slot-model-gate:158-162 | — | **已补齐** c79f47f3 | 见第 1 节 |
| 未绑代理、代理失配 | schedule-eligibility:99-131 | — | **已补齐** 34fd5809 | 见第 1 节 |
| accounts 行停用 | PS238:2190 | — | **已补齐** 34fd5809 | — |
| 凭据资格、运行态凭据封禁 | schedule-eligibility:90-229 | 只靠请求失败后冷却 | **已补齐** 34fd5809 | — |
| 并发 0 = 停号 | PS238:2324 | 0 回落成默认值 | **已补齐** 34fd5809 | — |
| 内核故障、离线、worker 不可达 | PS238:2386-2396 | 遥测覆盖 | **已补齐** 34fd5809 | — |
| 额度窗口（5h/7d rejected、gated） | PS238:2240 | 曾误读旧 flat 观测并对 Claude 固定 95% 剔除 | **已补齐** #2165：有效被动窗口 + 全局/VM/档位闸线 → 遥测 | 恢复后的正常调用误报 pool_exhausted；开关/阈值不生效 |
| 账号硬封 rate_limit_reset_at / overload_until | PS238:2155 | temp park + Rust 429/529 冷却 | 大体迁移 | 仅负载均衡 |
| 账号冷却 cooldown_until | PS238:2334 | Rust node_cooldown（只来自 release 上报） | 部分迁移 | 仅负载均衡 |
| 模型冷却 / Fable 族 / 7d_oi / 周拆分 | PS238:2337-2365 | — | **已补齐** 20ee66f3 | — |
| exhaustion_guard 分档 | PS238:380-460 | — | **已补齐** 26515cbe | — |
| 宿主内存续聊豁免 | PS238:299 | — | **已补齐** 26515cbe | — |
| Fable 每号并发 `concurrency.fable_max_per_account` | PS238:2369、2973 | 无 | **有意不复用（保留兼容）** | 线上值为 256 等于不限；由单节点 `max_concurrency` 统一控制，不在 M3 重做专项计数 |
| 临界带大冷请求 `quota_guard_request_too_large`（`quota.guard_large_cold`，线上开） | account-quota@238:1105 | 原仅 AccountQuota 内建计算 | **已补齐**（B3）：`claudeLargeColdQuotaGate` + SR `#computeAllowedNodeKeys`/`#rethrowGated` → 429 | 保护临界号不吃下大冷前缀请求；命中单候选时直接返回 429 `quota_guard_request_too_large` |
| 闸前缓冲带 quota_band_inflight | account-quota@238:1074 | 无 | **有意不实施**（#2791：全仓没有代码执行“临近闸线区同账号一次只跑一个请求”，面板与文档中的该承诺已删除） | 仅负载均衡 |
| 新号隔离 fresh_account_isolation_ms | PS238:1943 | 无 | **有意不实施（M3 不接入队拦截）** | 线上为 0（关闭）；配置键保留兼容，M3 Rust 调度不执行新号隔离窗口 |
| 熔断 unitCircuit admit | PS238:2160、2997 | Rust 冷却阶梯 + probeOne（health.rs:23、ADM:363） | 有意替代（health.rs 冷却阶梯取代） | — |
| 内核满载 slot_busy 等待 | PS238:2392 | Rust in_flight 记账 | 有意替代 | 仅负载均衡 |
| kernel lease 账本 | PS238:3046 | 无 | 丢失，未修 | 线上 kernel_lease=observe，无影响 |
| CRAG 席位超额 | PS238:2283 | crag_license_ok | 已迁移 | — |
| 工作时段 | active-hours | active_hours_ok | 已迁移 | — |
| 预算余量排序 budgetHeadroom | availability:230 | Rust quota_headroom_bps | 有意替代 | 同档等负载决胜键（策略优先；`ordered` 除外） |
| seat_budget_reserve_pct / SeatPlanner | PS238:675 | 无 | 有意删除（PS:395 注释 "SeatPlanner ... have been deleted"） | 仅负载均衡 |

### 2.2 亲和、粘性、子代理

| 规则 | 238 位置 | 243+ 去向 | 状态 | 线上影响 |
|---|---|---|---|---|
| 续会话回原号 | PS238 reconcileSticky 1871 | ENG L1 SessionHit | 已迁移 | — |
| 原号忙先等 sticky_wait 45s | PS238 stickyShouldWait 569 | 虚拟池立即溢出 | 有意删除（`Locked D2 default`：types.rs:113、config.rs:188-191、ENG:729、SR:1366） | 仅负载均衡 |
| 溢出时 pin 是否跟着走（session_affinity_first） | FR238:1065、1106-1116 | 原 commit 总是改 pin | `AcquireRequest.session_affinity_first` + SR `#buildAcquireRequest`（缺省 `true`）；瞬时繁忙借用原 pin 时始终作为临时 stand-in；未借用原 pin 的其他 `stood_in` 溢出才由该开关决定是否迁移 | 瞬时繁忙 stand-in 不搬移 pin；其他 `stood_in` 溢出按开关处理 |
| keep_pin_on_model_gate | PS238:1881 | — | **已补齐** 822b4a99 | — |
| keep_session_home | FR238:1181 | — | **已补齐** e8e47d2c | — |
| 同会话串行 | FR238 sessionTails 969 | Rust SessionGate（超时取池列，默认 60s） | 已迁移 | — |
| batch 成员粘号、不串行 | FR238:976 | — | **已补齐** 3df438a2 | — |
| 摘要分叉、短探针跟会话 | PS238:2711 | — | **已补齐** ac60bd63 | — |
| 家族 home / family_affinity_first（含由 callerSession 推出的家族） | PS238 seatHomes 272、FR238:1126 | Rust L2 固定按 `parent_session_id` 优先 | **有意收敛（仅保留 `parent_session_id` 优先）** | 有声明 `parent_session_id` 的子代理已覆盖；不恢复基于 `callerSession` 推导的家族与 `homeFull` 排队 |
| 设备/机器 home | PS238 machineHome 691 | ENG L2 machine stick | 已迁移 | — |
| 设备/家族 home 满时在 home 上排队 | PS238 openNewSeat 1591 | 立即溢出 | 有意删除（ENG:926 注释 "zero-wait, zero-cooldown immediate spill"） | 仅负载均衡 |
| 子代理锁根 VM、max_subagents_per_session 池级上限、共用根席位 | PS238:760-928、1644 | 只算同节点上限，超了就溢出 | 丢失，未修 | 线上 max_subagents_per_session 为 null，**无影响** |
| 直连 VM 重连等待 clusterHome | PS238:1827 | 离线即排除并溢出 | 丢失，未修 | 打错号（直连槽闪断时） |
| 内容席位 seat:h 单轮缓存亲和 | identity-rewrite@238:376 | 无 | 丢失，未修 | 仅负载均衡（缓存命中） |
| priorityOf / 严格最高档 / SWRR | PS238:537-546 | Rust weight_tier + tier_rank | 已迁移 | — |
| restoreStickySeats | PS238:717 | bootstrap 时从 scheduler_sticky_bindings 恢复 | 已迁移（架构替代） | — |

### 2.3 等待、合成错误、failover

| 规则 | 238 位置 | 243+ 去向 | 状态 | 线上影响 |
|---|---|---|---|---|
| 全部候选被 fable 闸 → 429 fable_requires_max | PS238:327、FR238:401 | — | **已补齐** c79f47f3 | — |
| 全部冷却 → 429 pool_rate_limited（Retry-After=最早到期） | PS238:322、FR238:380 | 503 pool_exhausted，Retry-After 1 | 丢失，未修 | 仅错误码（客户端 1s 重试） |
| 529 过载冷却 → pool_overload_cooldown | FR238:365 | 503 | 丢失，未修 | 仅错误码 |
| 休息时段 Retry-After=开工时间 | FR238:772 | Retry-After 1 | 部分迁移 | 仅错误码 |
| 容量耗尽 529 pool_overloaded | FR238:347 | 排队超时 503，队列满 429 | 语义变化 | 仅错误码 |
| 槽等待预算 slotWaitMs/slotWaitDeadlineMs 下传内核 | PS238:1003、3074 | 不设置，内核 queue_wait_ms=0 | 丢失，未修 | 内核没有空闲槽时立即 slot_busy。keep_session_home 补齐后，home 会每 2s 重试，受 120s 截止约束 |
| max_account_switches / max_total_attempts | FR238 budget | AttemptCoordinator（unit-decision.mjs） / FailoverRunner | 切号次数为严格上限；Web max_accounts_per_request 另限总账号数（含首号，1–16 个，默认 4）。总尝试预算限制同号重试 | — |
| retryOrStay / 同号重试 | FR238:1202 | FR advanceOrRetrySame | 已迁移 | — |
| poisonGuard sizeRefused | FR238:1253 | FR:1014 | 已迁移 | — |
| 单跳时长上限（不是 238 新增：238 的截止同样只在两跳之间检查） | — | — | 未变 | 600s 挂起靠 fable 闸消除，见第 3 节 |

### 2.4 Codex / OpenAI / API 调度器（函数 diff）

| 文件 | 238 有、HEAD 无的函数 | 去向 | 状态 |
|---|---|---|---|
| failover-runner | fableRequiresMaxError、homeSlotRefused、keptHome、retryOrStay、waitHomeSlot、selectionFailure、poolRateLimitedError、quotaGuardTooLargeError、waitForSessionTurn、bindAll 等 | 前五个本分支已补齐（含义并入 SR `#rethrowGated` 和 FR `isHome` 分支）；sessionTails 由 Rust SessionGate 代替；bindAll 系列属 sticky 绑定，HEAD 只保留出站 session_id 台账 | 见上表 |
| codex-slot-pool | orderOpenAIAccounts、smartScore、quota*Rank、rpmRetryAt、holdRetryAt、withModelAllowed 等 | Rust RpmExceeded / NodeCooldown / tier_rank；allowlist 由 SR 过滤 | 有意删除（openai-account-selector.mjs 头注释 "Legacy Node scoring/sorting selectors were removed"）；Retry-After 合成丢失 |
| openai-account-selector | selectOpenAIAccount、smartScore、resetBurnFactor 等 | 同上 | 有意删除（同上注释） |
| api-scheduler | 无（只增不减） | — | 无丢失 |

### 2.5 第 1 节函数清单的去向

| 238 函数 | 243+ 去向 |
|---|---|
| slotAllowsModel | SR `#computeAllowedNodeKeys`（c79f47f3）；面板 `slotDeniesFableForPlan` |
| checkEligibility 节点部分 | `node-gates.mjs claudeNodeGate` → `buildTelemetryBatch` |
| checkEligibility 模型等待部分 | `node-gates.mjs claudeModelWaitGate` → `#computeAllowedNodeKeys` |
| quotaGuardLevel / quotaGuardConfigOf | `buildTelemetryBatch` → `new_sessions_blocked` / `quota_guard_stop` |
| reconcileSticky（借号不搬家） | ENG `pinned_node_model_gated` + lease `keep_session_pin` |
| reconcileSticky（续会话回原号） | ENG L1 |
| selectSeat / openNewSeat / SeatPlanner | Rust tier_rank + L1/L2（SeatPlanner 有意删除） |
| makeWaitPlan / resolveWaitPlan / waitForCapacity | Rust session_overflow_policy + wait_any_ready_node；冷却中的号不再等待 |
| slotWaitDeadlineMs / remainingSlotWaitMs | 无（见 2.3 槽等待预算） |
| emptyPoolFailure | SR `#rethrowGated`（只合成 fable_requires_max），其余是 Rust 的 pool_exhausted |
| filterByHostMemory | ADM `filter_members_for` |
| selectSubagent / trackSubagent | ENG parent 跟随（只试一次） |

## 3. 600s 挂起：根因和修后验证

生产只读数据（11-28 07:11–07:43，request_attempts）：

| 请求 | 落点 | 结果 |
|---|---|---|
| Fable | 遥测关的 Pro 槽（a186/632f/4b99/720a） | 约 2.3s 上游 429，然后换号（5/5） |
| Fable | 遥测开的 Pro 槽 `cf-24ffd6bf61df`、`cf-7efee1afb3c6`（11-23 起 `CRAG_GUEST_ENABLE_TELEMETRY=1`） | 约 600s 后内核报 `request timed out: first_output`（6/6） |
| 非 Fable | 同上两个槽 | 62 条全部正常 |
| Fable | Max `cf-6c9168d8638d` | 约 4s 200（6/6） |

结论：
- 遥测开的槽上，CRAG 内核/CLI 吞掉了 Fable 在 Pro 上的 credits-required 429，网关看不到上游错误，只能等 first_output 超时。
- JS 的 120s failover 截止只在两跳之间检查，单跳可以跑满内核的 600s。这一点 238 也一样。238 不会出事，是因为 fable 闸根本不会把 Fable 派到 Pro。

修后：
- fable 闸恢复后，Fable 只会进 Max，没有 Max 时 1s 内返回 429（测试 `fable_requires_max: no Max slot -> immediate 429`，上游调用 0 次），不再有请求落到 Pro 槽，挂起的前提不存在了。
- 生产只读演练（green 容器内，用分支代码对线上 vms/accounts 求值）：20 个运行槽全部通过节点闸。三个 Fable 模型都只允许 `cf-6c9168d8638d`，opus 允许全部 20 个。

- exhaustion_guard 演练（11-28，线上 routing.quota = 0.85 / 0.95）：20 个运行中的 Claude 账号里 19 个 open，1 个在新会话带（5h 0.88），没有 stop。恢复后只有这 1 个号不接新会话。

遗留（不在本分支）：CRAG 遥测开启时吞 429 需要另提 CRAG issue；单跳内截止是否要加，单独讨论。

## 4. 配置键：谁在读

本分支接上的：`pool.fable_requires_max`、`pool.keep_pin_on_model_gate`、`failover.keep_session_home` / `home_slot_busy_retry_ms` / `home_slot_busy_max_wait_ms`、`quota.exhaustion_guard` / `exhaustion_guard_new_session` / `exhaustion_guard_stop`（新会话带）、`batch_group`（成员粘性）。

仍然没有读取方的键，以及处理决定：

| 键 | 238 作用 | 决定 | 依据 |
|---|---|---|---|
| pool.sticky_wait_timeout_ms（面板可编辑） | sticky 等待截止 | 删除（连同面板项） | 有意删除：`Locked D2 default` |
| pool.seat_budget_reserve_pct（面板可编辑）、seat_grace_ms | SeatPlanner | 删除（连同面板项） | 有意删除：PS:395 注释 |
| pool.circuit_failure_threshold / circuit_open_ms（Claude 面板可编辑） | UnitCircuit admit | Claude 面板保留兼容；Gemini 控制面已取消 `unitCircuit` 读取与配置，默认阈值改为 `0`，由 Rust 冷却阶梯接管 | 有意替代：Rust 冷却阶梯 |
| pool.kernel_lease_queue_grace_ms、heartbeat_stale_ms | kernel lease 宽限、默认值 | 删除 | 没有读取方；kernel_lease 本身只剩面板展示 |
| failover.session_queue_timeout_ms | 同会话排队 900s | 删除，改用池列 session_queue_timeout_ms | Rust SessionGate 取池列 |
| pool.session_affinity_first | spill 时 pin 是否跟随 | Rust `AcquireRequest.session_affinity_first` + SR 透传（缺省 `true`）；瞬时繁忙借 pin 一律保留原 pin，未借用原 pin 的其他 `stood_in` 溢出由开关控制 | — |
| pool.family_affinity_first | 家族 home 顺序 | **有意收敛**：仅保留 Rust `parent_session_id` L2 优先跟随；不再恢复 `callerSession` 推导家族 | 避免多重软亲和规则与 Rust `SessionGate` 冲突 |
| pool.fresh_account_isolation_ms | 新号隔离 | **有意不实施**：配置键保留兼容（默认 `0`），Rust 调度引擎不据此拦截新号 | 线上为 0；详见 `docs/API.md` |
| concurrency.fable_max_per_account | Fable 每号并发 | **有意不实施**：统一由节点 `max_concurrency` 控制，不再单设 Fable 并发计数 | 线上值为 256（等效不限） |
| quota.guard_large_cold / large_cold_uncached_tokens | 临界带大冷请求 | **已补齐**（B3）：`claudeLargeColdQuotaGate` + SR `#computeAllowedNodeKeys`/`#rethrowGated` → 429 | 仅在 `GATE_DRAINING` 临界带触发 |
| scheduler_pools.plan_tags_json | 只展示 | 保留，只用于展示 | — |
| required_runtime_capabilities | Rust Stage 0 准入要求 | **已补齐**（B3）：SQLite `075` / PG `014` 落库 + CRUD 校验 + 同步至 Rust `PoolConfig` | 端到端贯通 |

"删除"的几项会改动 web 面板（pool-pane.tsx、routing-draft.ts）和 normalize，单独开 PR，不和本分支的行为修复混在一起。

## 5. 升级注意

- 生产 green v1.4.246 挂载了 `patches/1.4.246/admin/request-log.mjs` 和 `protocol/outbound-snapshot.mjs`。它们只 import pricing、error-class、openai-usage、db/*、log-fields、core/security、core/errors，本分支都没改，可以兼容。升级时仍要对这两个文件和新版本做 diff。
- proto 新字段都带 serde default：旧二进制配新 JS 会忽略这些字段（行为退回 243）；新二进制配旧 JS 时字段取默认值。JS 和二进制必须一起升级，修复才会生效。
- 本分支不改线上 routing.json，也不改号池。

## 6. 全局接管：三池 × 二态、原生业务门禁、策略权重与原子队列

在 M3 补齐 238 规则的基础上，本阶段完成 Rust `kin-scheduler` 对三大主池与核心业务门禁的全局唯一真值（SSOT）接管，彻底消除 Node 与 Rust 的双脑状态分裂。

### 6.1 三大主池与二态模型（Rust SSOT）

- **三主池（`MainPoolKind`）**：`anthropic`（`__virtual_claude__`）、`openai`（`__virtual_codex__`）、`google`（`__virtual_gemini__`）；自定义命名池（`scheduler_pools`）与 `api` / `mixed` 保持向后兼容。`/internal/v1/live` 新增 `main_pools.{anthropic,openai,google}` 汇总视图，同时保留原有 `pools` / `nodes` 字段兼容。
- **顶层仅二态（`PoolAvailabilityState`）**：`available`（可用）与 `unavailable`（不可用）。
  - **可用且正常（`available`, `restricted: false`）**：排在池内前列，按优先级档位与策略分配。
  - **可用但受限（`available`, `restricted: true`）**：包括 `seats_full`、`rate_limited_429`、`quota_gate_reached`、`new_sessions_blocked`、`active_hours_rest`。在 `/internal/v1/live` 中保留有效 `rank` 并**自动沉底至所有非受限节点之后**（高优先级受限节点必排在低优先级非受限节点之后），不再赋予 `exclude_reason: "full"` 或被 Node 写成 `schedulable=false` 踢出池。释放席位、冷却到期、额度重置或工作时段恢复后自动回升。
  - **不可用（`unavailable`, `restricted: false`, `rank: null`）**：仅包含需运维介入或硬离线状态：`disabled`、`permanent_ban`、`auth_dead`、`offline`、`proxy_not_ready`、`license_invalid`、`hard_fault_cooldown`。
- **Node ↔ Web API 投影**：`/api/panel/vms`、`/api/panel/gemini/environments`、`/api/panel/pools*`、`/api/panel/overview`、`/api/panel/cluster` 统一透传 `main_pool`、`availability_state`、`restricted`、`restrict_reasons`、`unavailable_reasons`、`weight`，同时保留过渡期 `schedule_state` 与受限解除操作兼容。

### 6.2 严格优先级、同级权重与三池策略（`IntraTierStrategy`）

全局 `available` 排序遵循严格词典序：

1. `restricted_band`：`0`（非受限）`< 1`（软受限兜底）`< 2`（硬受限沉底）
2. `member_role`：`Active (0) < Standby (1)`
3. **严格优先级档位**：`effective_weight_tier DESC (10 → 1)`，永不被负载比、权重、`idle_first` 或 `cache_first` 跨档倒挂
4. **同优先级内策略**（统一规范值为 `balanced` | `fill` | `cache_first`，兼容历史 `least_inflight_swrr` / `round_robin` → `balanced` 及显式 `ordered`）：
   - `balanced`：按 `sub_weight` 负载归一化原子 SWRR，严格在同档有效候选间更新并钳制 credit；串行与并发均按权重比例分发，且不被 L2 机器粘性劫持。
   - `fill`：`sub_weight DESC → load_ratio_bps DESC → member_order ASC`，先将同档高权重节点打满再启用下一个。
   - `cache_first`：严格**同档内**优先命中 L2 缓存/亲和热节点，其次同档空闲节点，再用 `sub_weight` SWRR 决胜；严禁为缓存亲和跨档跌落到低优先级。
5. 决胜键：`quota_headroom_bps DESC → member_order ASC → node_key ASC`（`ordered` 仅 `member_order ASC → node_key ASC`）。

- 权重默认值在 Anthropic / OpenAI / Google / API 端点统一为 `10`（可编辑 `1..100`），`LiveNodeSnapshot` 使用 `effective_sub_weight: u32` 消除 `u16` 截断。
- 三池策略键独立：`routing.pool.strategy`（Anthropic）、`routing.codex.pool.strategy`（OpenAI，未设时回退 `routing.pool.strategy`）、`routing.gemini.pool.strategy`（Google）。控制面移除 60s 队列等待硬截断，并落实 `routing.sticky` 到虚拟池。

### 6.3 Rust 原生业务门禁接管（消除 Node 双脑）

- **Anthropic**：`ConfigSnapshot.anthropic_quota` 同步 `tiers.{default,pro,max}`、`block_on_5h/7d`、`exhaustion_guard`、`guard_large_cold`、`weekly_split`、`daily_session_gate`；Rust 原生执行 5h/7d 闸线、续聊豁免、Fable `fable_requires_max` 429、`large_cold` 临界保护、原子 `daily_session_gate` 与 `model_allowlist`，移除 Node 侧重试循环。
  启用 `weekly_split` 后，`fable_share` 为 `[0, 1]` 内的周额度份额（默认 `0.5`），常规模型占 `1 - fable_share`。`0` 不允许 Fable，`1` 只允许 Fable；其他准入闸线仍适用。
- **OpenAI (Codex)**：Node 仅同步原始 5h/7d 额度与重置时间，不再把软额度写成 `schedulable=false`；Rust 原生按 `CodexQuotaPolicy` 标记 `available + restricted(quota_gate_reached)`。
- **Google (Gemini)**：`NodeTelemetryUpdate.model_group_quotas` 同步各模型组剩余额度/耗尽/重置时间；Rust 原生按 `req.model_group` 执行隔离与 `bypass_model_group_quota`（3P 豁免），保持 Gemini `quota_exhausted` 禁止 `probeOne`，移除 Node 侧三层 JS 额度夹层与切换循环。

### 6.4 原子热路径、前置排队与确定性时钟

- 引擎全链路采用可注入 `Clock` trait（生产 `SystemClock` / 离线回放 `ManualClock`）。
- 读侧采用 `PoolCompiledIndex` + 缓存行对齐 `AtomicNodeFast`（单 `AtomicU64` CAS 席位预留、零热路径写锁），彻底移除 3 处 `session_sticks` 全表扫描（改为 O(1) 辅助索引）。
- 池级原子 `PoolAdmissionQueue`：原子 `queue_depth` CAS 控流（超 `queue_max` 秒拒 429 `pool_queue_full`）、`Continuing > Normal` 优先队列、RAII `AdmissionTicketGuard` 防取消/超时泄漏与幽灵租约、通过反向 `node_pools` 索引 O(1) 定向唤醒并在唤醒后重检实时门禁（无 `notify_waiters()` 惊群），`PoolExhausted.retry_after_sec` 按最早受限到期时间动态计算。

### 6.5 Parity Checklist（生产不变量 P1–P9）

| 编号 | 生产不变量 | 覆盖层 | 单因手破验证标准 |
|---|---|---|---|
| **P1** | 三大主池全走 Rust `kin-scheduler` 全局 SSOT，Node 无私有排序/冷却旁路 | S3 / Node | 停用侧车或注入 JS 预排序 → `scheduler-m3-cutover` 立即 FAIL |
| **P2** | 顶层仅 2 态（`available` vs `unavailable`），受限自动沉底至所有非受限之后 | S1 / S3 / S4 | 将 429/额度归为 `unavailable` 或打乱沉底顺序 → Rust + Replay Stage 1 + Node + Web 同步 FAIL |
| **P3** | 受限自动恢复闭环（席位释放 / 429 到期或 unrest / 额度清除 / 工作时段恢复） | S1 / Replay | 关闭恢复复位逻辑 → `ManualClock` 恢复用例与 Replay S1.5 FAIL |
| **P4** | 严格优先级优先（高 tier 未耗尽绝不派低 tier），不受 `idle_first`/负载比/权重倒挂 | S1 / Replay | 交换 `weight_tier` 与负载/空闲排序键 → Replay S2.1–S2.3 与 Rust 排序测试 FAIL |
| **P5** | 同优先级按权重分发且严格区分 `balanced` / `fill` / `cache_first` | S1 / S3 / S4 | 折叠策略或忽略 `sub_weight` → Replay S2（含 `order=2` 高权重打包验证）与 S4 FAIL |
| **P6** | 原子前置队列：无惊群、`Continuing > Normal` FIFO、取消/超时零泄漏、队列满快拒 429、唤醒重检最新门禁 | S2 / Replay | 移除唤醒门禁重检或取消清理 → Replay S3.2–S3.3 与 Rust 队列测试 FAIL |
| **P7** | 原子级延时与零泄漏：12k 粘性下 O(1) 热路径、release P99 达标、0 ghost leases / 0 leaked gates | S2 / Replay | 恢复粘性全表扫描或注入热路径阻塞 → Release bench 与 Replay S3.1 FAIL |
| **P8** | 既有 M3 安全/兼容不变量不回归（Fable 429、`keep_pin_on_model_gate`、`keep_session_home`、租户/prompt 隔离、Gemini 3P 豁免） | S1 / S3 / Replay | 单独移除任一门禁 → 对应 `scheduler-m3-parity-*` / Replay S1.3–S1.4 独立 FAIL |
| **P9** | 零生产触碰守卫：回放仅限临时目录与本地 loopback/UDS，拒绝 live `vms/`、`data/`、系统目录、凭据目录与非 loopback 主机 | Stage 0 | 逐条移除路径/主机白名单规则 → `replay-scheduler.mjs --check-guard` 立即 FAIL |

#### 调度器重设计追加的不变量（P10–P17，2026-12-12）

覆盖层都是 Rust 单测（`scheduler/crates/scheduler-core/tests/`、`scheduler-proto/tests/proto_contract.rs`）。“手破”指删掉该检查后，所列用例必须变红。

| 编号 | 生产不变量 | 用例 | 单因手破验证标准 |
|---|---|---|---|
| **P10** | 升到节点级的首包超时、以及 5xx（含 `Retry-After: 0`）直接 ban 节点 30 秒，ban 期间不参与选号；Transport 仍只沉底；模型级超时（连续不足 3 次，或节点有已提交的健康在飞流）只冷却该模型 10 秒，不 ban 节点 | `timeout_bans_node_30s_then_unbans_only_when_recovery_clear`、`server5xx_ban_expiry_keeps_unavailable_while_cooldown_or_probe_pending` | 5xx 不 ban（改回沉底）→ ban 用例 FAIL |
| **P11** | ban 到期不自动恢复：enforce 池读 credential-health 账号级 `Recovery`：无未恢复问题才解除；`Auto` 等到期；`Probe` 进入半开，只放 1 条真实请求探测（同节点间隔 ≥1s，同时最多 1 条），成功解除、失败再 ban 30 秒；`UserAction`/`Manual`/封禁不解除。off/shadow 池只做最简兜底（账号无效或永久 → 不解除；节点冷却/额度停车未到期 → 等到期） | `ban_expiry_with_user_action_recovery_stays_banned` 及 `tier_rank_health_tests` 的 ban/半开用例 | 忽略 `Probe` 结论 → 到期即放开，ban 用例 FAIL |
| **P12** | 粘性按原因拆分：切槽、ban、临时不可调度、逃离只清 L1 会话粘性；L2 设备粘性只在节点移除或账号无效（删除、`auth_dead`、永久封禁、人工停用）时清，其余等自然过期 | `slot_switch_releases_l1_keeps_l2_until_expiry`、`account_invalid_clears_l2`、`transient_ban_releases_l1_session_pins_but_keeps_l2_device_binding` | `SessionOnly` 也清 L2 → `scheduler-core` 全量下 L2 用例 FAIL |
| **P13** | 所有切槽（ban、跨号 429、其它故障、SessionGate 溢出、粘性逃离）先等 `slot_switch_enqueue_buffer_ms`（池级，默认 1ms，配 0 按 1ms），缓冲期间不在任何队列里；缓冲结束仍无空位时先进切槽子队列（上限 `sticky_max_waiting`），子队列满改排普通队列，不比改前更早拒绝；切槽票在两条队列里的等待时长都与普通排队相同（`queue_wait_ms` 或恢复窗口），不用 `sticky_wait_timeout_ms`；网关在向新槽派发前跑完整清洗 | `switch_enqueue_waits_buffer_before_dispatchable`（四种入口）、`switch_queue_dispatch_only_after_full_sanitize`、`switch_lane_wait_never_exceeds_regular_queue_wait` | 去掉缓冲 → 缓冲用例 FAIL；切槽子队列改等 `sticky_wait_timeout_ms` → 等待时长用例 FAIL |
| **P14** | 策略优先，同档同 band 等负载下 `quota_headroom_bps DESC` 作为决胜键（不跨 `weight_tier`、不跨 `restricted_band`，也不抢占 Balanced/CacheFirst SWRR 轮转、Fill 打包或 Ordered 顺序） | `balanced_swrr_rotates_despite_headroom_gap_and_breaks_equal_load_ties`、`headroom_never_crosses_weight_tier`、`strategies_precede_headroom_across_fill_cache_first_and_ordered` | 在等负载决胜前移除 headroom 比较 → 同载决胜用例 FAIL；让 headroom 抢占 SWRR/Fill/CacheFirst/Ordered 或合并档位 → 对应策略优先/不跨档用例 FAIL |
| **P15** | 质量逃离：节点 TTFT EWMA > `sticky_escape_ttft_ms`（15000）或错误率 EWMA > `sticky_escape_error_rate`（0.5）时，本会话的 L1 命中改走切槽，只释放 L1，不降档；EWMA 只在内存、只由 Leader 维护。并发满不是逃离条件：保持借座（默认立即借替补、保留 L1/L2、空闲回原号、不走切槽缓冲，explain 记 `session_spill_busy`） | `sticky_escape_on_ttft_ewma`、`sticky_escape_on_error_rate`、`sticky_escape_concurrency_full` | TTFT 永不触发 → TTFT 用例 FAIL；并发满按逃离处理 → 借座用例 FAIL |
| **P16** | 一次调度决定最多探测 64 个不同节点，超出的候选本轮视为无候选，走排队或耗尽 | `selection_probe_budget_caps_at_64` | 上限放大到 4096 → 用例 FAIL |
| **P17** | `DecisionExplain` 新字段（排除项的 `transient_ban`、`sticky_escape`、`quality`、`queue_kind`、`probe_budget_used`、`slot_switch`）全部可选，未设置时不序列化；旧载荷可解析；对外仍只暴露二态。RecoveryWait 票由冷却到期堆单独唤醒（不依赖释放、遥测或 unrest） | `decision_explain_r9_fields_are_optional_and_old_payloads_parse`、`recovery_wait_wakes_on_cooldown_expiry` 及各 `explain_*` 用例 | 未设置时仍序列化 → 协议用例 FAIL；到期不交接 → RecoveryWait 用例 FAIL |

`scripts/replay-scheduler.mjs` 已在 #3124 从 dev 删除。本轮用删除前的最后版本单独核对：`--check-guard` 通过（P9）；合并档位的手破二进制在 Stage 2 仍报“balanced serial must never invert to Tier 7”（P4 仍能拦下）；Stage 1–3 的其余失败在 origin/dev 二进制上完全相同，是该脚本退役前的既有失败，不是本轮引入。

### 6.6 本地离线回放与全套验证命令

所有验证均在临时目录与本地 UDS/loopback 运行，严禁读写仓库 `vms/`、`data/` 或生产环境。

```bash
# 1. Rust 门禁、单测、Release 压测与二进制编译（启用 mise + mr-boxington 时自动复用共享缓存，勿设 CARGO_TARGET_DIR）
cd scheduler
cargo +1.86.0 fmt --check
cargo +1.86.0 clippy --workspace --all-targets -- -D warnings
cargo +1.86.0 test --workspace --locked
cargo +1.86.0 test --release --locked --test http_uds_integration -- --nocapture
cd ..
npm run build:scheduler

# 2. 离线本地 4 阶段确定性回放（含 Stage 0 守卫自检 + 黄金快照导出）
node scripts/replay-scheduler.mjs --check-guard
node scripts/replay-scheduler.mjs --out-golden /tmp/kin-scheduler-golden.json

# 3. Node 语法、CI 核心集与调度关联单测
find src scripts -name '*.mjs' -print0 | xargs -0 -n1 node --check
npm run test:ci
node --test \
  test/unit/pool-scheduler.test.mjs \
  test/unit/scheduler-m3-cutover.test.mjs \
  test/unit/scheduler-m3-runtime.test.mjs \
  test/unit/scheduler-m3-parity-fable.test.mjs \
  test/unit/scheduler-m3-parity-node-gates.test.mjs \
  test/unit/scheduler-m3-parity-session-home.test.mjs \
  test/unit/scheduler-claude-quota.test.mjs \
  test/unit/scheduler-claude-quota-native.test.mjs \
  test/unit/scheduler-codex-quota-snapshot.test.mjs \
  test/unit/scheduler-m1b-pools-api.test.mjs \
  test/unit/scheduler-fastpath.test.mjs \
  test/unit/schedule-state.test.mjs \
  test/unit/gemini-quota-runtime-integration.test.mjs \
  test/unit/codex-slot-pool.test.mjs \
  test/unit/failover-runner.test.mjs

# 4. Web 契约、单测、类型检查、Lint 与构建
pnpm -C web test:ci
pnpm -C web exec vitest run \
  src/lib/vm-status.test.ts \
  src/lib/gemini-account-status.test.ts \
  src/features/pools/pools.test.ts \
  src/features/pools/pools-api.test.ts \
  src/features/settings/settings-routing-audit.test.tsx \
  src/features/vm/use-pool-seat-stream.test.ts
pnpm -C web typecheck
pnpm -C web lint
pnpm -C web build
```
