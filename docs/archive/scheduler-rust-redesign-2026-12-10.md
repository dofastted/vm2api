# Rust 调度器改写设计稿（状态分离 · 准确路由 · 统一队列 · sub2api 借鉴）

- 记录时间：2026-12-11 06:25 Asia/Shanghai（对应 PT 2026-12-10 14:25）
- 来源：ted t1481u（「自主设计基于 sub2api 的好功能追加和改写 rust；扩写更准确的路由调度；分别真实状态；还有队列系统」）；上一轮 ted t1480u（调度仍不满意）；对照文档 `/home/box/agent-data/shared/vm2api/docs/reviews/scheduler-design-vs-rust-2026-12-10.md`；仓库 `dofastted/vm2api` `origin/dev`=`96cc3b50c`（v2.0.165 + #3901 基线，相对上一轮对照 tip `bf1285d3c` 合入 #3898/#3899/#3901）；`Wei-Shaw/sub2api` HEAD `741c287`
- 记录人：编排
- 范围：**只做设计与共享文档**。未改仓库代码、未开/合 PR、未 tip-cut/tag/发版、未部署、未给其他 Bot 发消息。
- 验证边界：本机 rustc=1.85.1，无 1.86 工具链；**未**跑 `cargo test -p scheduler-core`、**未**跑 `scripts/replay-scheduler.mjs`。证据来自当前 `origin/dev` 源码、`docs/archive/scheduler-m3-parity.md`、开放 issue/PR 正文与 sub2api 源码。

---

## 0. 目标与非目标

### 0.1 目标（对应 ted 原话）

1. **区分真实状态**：把槽位上混在一起的字段拆成正交维度；每个维度有取值、进入/退出条件（尤其按时间自动恢复）、对选号的影响；再推导出对外的 `available/unavailable` 与排序用 `restricted_band`，兼容 §6 二态 + 受限沉底。
2. **更准确的路由调度**：一次请求的选号流水线按阶段写清；引入 sub2api 质量信号与负载感知，**不破坏**严格 `weight_tier`；扩展 `DecisionExplain`。
3. **统一队列系统**：席位等待、冷却/恢复等待、粘性会话等待三类等待共用清晰语义与错误码。
4. **基于 sub2api 的追加/改写**：功能取舍表；只借鉴策略，不把选号搬回 Go/Node。

### 0.2 必须保留（vm2api 已有优势）

- Rust 全局 SSOT（`kin-scheduler` + UDS）、三池×二态、`restricted_band`、严格 `weight_tier`、`balanced`/`fill`/`cache_first`、L1/L2 亲和、`PoolAdmissionQueue` O(1) handoff、Continuing 优先、Claude Fable/周拆分/`daily_session_gate`、Codex/Gemini 原生额度门禁、`DecisionExplain`。
- 防封与 **CRAG 闭源推理内核门禁**不得删除或旁路。

### 0.3 非目标

- 本文不是施工授权；不含仓库补丁、不含发版/合并计划落地。
- 不重做多租户计费、不重写 CRAG、不把调度权威迁回 Node。

---

## 1. 基线核对（相对上一轮对照）

| 项 | 上一轮（t1480u 对照） | 本设计基线 | 证据 |
| --- | --- | --- | --- |
| `origin/dev` | `bf1285d3c` = v2.0.164 tip | **`96cc3b50c`**（Merge #3901） | GitHub `list_commits`；本地 `git rev-parse origin/dev` |
| 相对 164 tip 的调度相关合入 | — | **#3898**（接管并测试加固 #3897：蓝绿 `SchedulerEngine` 角色同步、SIGUSR2 水化、嵌入模式 Node 不再直写 PG）→ 发版 **v2.0.165**；再合 #3901 基线钉选 | https://github.com/dofastted/vm2api/pull/3898 ；`git log bf1285d3c..origin/dev` |
| #3686 sink TTL | open | **仍 open** | https://github.com/dofastted/vm2api/issues/3686 |
| #3755 双模式恢复队列 | open / dirty | **仍 open / dirty**；相对当前 dev 约 **214** 提交（base `2348af4aa`） | https://github.com/dofastted/vm2api/pull/3755 ；`git rev-list --count 2348af4aa..origin/dev` = 214 |
| #3770 文案封禁检疫 | open / dirty | **仍 open / dirty** | https://github.com/dofastted/vm2api/pull/3770 |
| #3866 钉选诊断不换号 | open / dirty | **仍 open / dirty** | https://github.com/dofastted/vm2api/pull/3866 |
| #3897 蓝绿角色 | open | **已合并**（经 #3898 进 v2.0.165） | https://github.com/dofastted/vm2api/pull/3897 `merged=true` |
| sub2api | `741c287` | **仍 `741c287`**（fetch 后 HEAD 未变） | `/workspace/scheduler-compare/sub2api` `git rev-parse HEAD` |

**结论更新**：上一轮「蓝绿引擎角色不同步」缺口在 **v2.0.165 已关闭**。其余主缺口（#3686、#3755、#3770、#3866、错误码 §2.3）仍在。设计以「状态正交化 + 恢复闭环 + 统一队列」为主轴，把未合 PR 的设计点吸收进同一模型，而不是再开平行叙事。

---

## 2. 现状盘点：字段混用与进出条件不清

### 2.1 当前字段地图（`origin/dev`=`96cc3b50c`）

| 概念层 | 字段 / 枚举 | 位置 | 现状问题 |
| --- | --- | --- | --- |
| 管理/配置 | `schedulable`、`unschedulable_reason`、`dataplane_locked_unschedulable`、CRAG `license`/`proxy_ready` | `node_state.rs` `NodeMutable` ~L236–326 | `schedulable=false` 同时承载人工停用、数据面硬故障、CRAG 侧原因；`effective_schedulable()` 再特判 CRAG 侧（~L375） |
| 永久健康 | `permanent_unschedulable` | `node_state.rs`；`health.rs` `apply_failure` 对 `PermanentBan` | 文案-only 401/403 也可立刻永久封（#3770 未合） |
| 临时停调 | `temp_unschedulable_until_ms` + `reason` | `node_state.rs`；`admission.rs` ~L1119 | 额度 park 与硬临时停调共用一对字段；admission 再按 reason 拆成 Available+Restricted vs Unavailable |
| 冷却 | `node_cooldown_until_ms/reason/step`、`model_cooldowns`、`model_group_cooldowns` | `node_state.rs`；`health.rs` | 冷却到期后 **不**自动清 `sink_seq`（除 ApiEndpoint 定时 429 特例） |
| 沉底标记 | `sink_seq`、`sink_is_rate_limit` | `node_state.rs`；`health.rs` Timeout ~L789、Server5xx ~L902、429 分支；清除：`record_healthy_recovery` ~L1216、`unrest_node` ~L1327 | **无时间 TTL**；#3686 生产观测 22 槽约 16–17 个长期 `sub_bucket=2` |
| 容量 | `in_flight` / `max_concurrency`、`occupied_seats` / `held_seats`、`kernel_busy`、RPM | `NodeMetricsSnapshot` ~L1129 | 席位满进 `RestrictReason::SeatsFull`；与健康沉底共用 `restricted_band` 排序轴 |
| 额度/软阻断 | Anthropic/Codex/Gemini 门禁 → `QuotaGateReached` / `NewSessionsBlocked` / `ActiveHoursRest` | `admission.rs` | 语义正确但散落；面板二态靠投影拼装 |
| 粘性占用 | L1 sticky、`SessionGate`、`held_seats` | `affinity.rs` / `session_gate.rs` / `engine.rs` | 粘性资格未建模为独立维度；缺少质量逃离与 StickyOnly |
| 对外二态 | `PoolAvailabilityState` + `RestrictReason` + `UnavailableReason`（含 `BanSuspected`） | `scheduler-proto/src/types.rs` ~L179–233 | 枚举已齐；**运行时写入路径仍把多因折叠进少量布尔/计数字段** |
| 排序 | `restricted_band` 0/1/2 + `health_sub_bucket` 0/1/2 | `tier_rank.rs` 头注释；`admission.rs` 多处 `restricted_band.max(1|2)` | `sink_seq>0` 既影响 band 又影响 sub_bucket；瞬时超时与软额度视觉上都像「坏号」 |

### 2.2 进出条件不清的典型例子

1. **Timeout/5xx → `sink_seq`**：进入有；退出几乎只有「成功一次」或人工 `unrest`（#3686）。冷却时钟与沉底标记正交存储却不同步过期（`node_state.rs` 注释亦写 sink 与冷却分开）。
2. **`schedulable=false`**：人工停用、auth_dead、硬故障、部分 CRAG 原因共用；解锁权在 DataPlane / unrest（`dataplane_locked_unschedulable` 注释 ~L238–240）。
3. **`temp_unschedulable_*`**：quota park 应保持 Available+Restricted，其它 park 变 Unavailable——靠 reason 字符串分支（`admission.rs` ~L1119+），易漏。
4. **排队入队条件**：`engine.rs` ~L3187 仅在「可派发节点席位全满」时进 `PoolAdmissionQueue`；全池 429/冷却 **不排队**（#3755 要补的 RecoveryWait）。
5. **SessionGate**：派生会话/已提交长回合溢出只在 #3755；dev 上仍可 `session_queue_timeout`。

```mermaid
flowchart TB
  subgraph today [现状：多因折叠]
    A[人工停用 / CRAG / auth_dead] --> S[schedulable bool]
    B[PermanentBan 文案] --> P[permanent_unschedulable]
    C[Timeout/5xx/429] --> K[sink_seq]
    D[冷却时钟] --> T[node/model cooldown]
    E[额度门禁] --> R[restricted_band via admission]
    K --> Rank[tier_rank / sub_bucket]
    R --> Rank
    T -.->|到期不清 sink| Rank
  end
```

---

## 3. 目标状态模型：五维正交 + 推导函数

> 原则：热路径仍可把推导结果缓存到现有 `AtomicNodeFast` / `NodeMetricsSnapshot`；**权威语义**用五维表达。对外面板/API **继续只暴露 §6 二态**（兼容不破）。

### 3.1 维度定义

#### D1 · AdminLifecycle（管理生命周期）

| 取值 | 进入 | 退出 | 对选号 |
| --- | --- | --- | --- |
| `Active` | 配置启用、未删除 | — | 可参与后续维度 |
| `Disabled` | 面板/配置 `manual_off` 等 | 人工启用 | **Unavailable(`disabled`)** |
| `Deleted` | 节点从配置移除 | — | 不在池成员中 |

映射自：人工 `schedulable=false` + 明确 manual reason；**不再**与健康故障共用。

#### D2 · HealthGrade（健康等级）

| 取值 | 进入 | 退出（自动优先） | 对选号 |
| --- | --- | --- | --- |
| `Healthy` | 默认；成功恢复 | — | `restricted_band` 不因健康沉底 |
| `DegradedSink` | Timeout / Server5xx /（可选）短时质量劣化写 sink | **建议值**：`max(关联冷却剩余, sink_ttl_ms)` 到期 → Healthy；或成功探测/成功业务请求；或 unrest | Available；**同档沉底**（`sub_bucket=2` / band 策略见 §3.3） |
| `Quarantine` | 文案-only 疑似封禁（吸收 #3770 `BanSuspected`） | 建议值：检疫窗 5min 内成功/429/额度类响应 → Healthy；同窗再命中封禁文案 → `Permanent` | Unavailable(`ban_suspected`)，**不可**直接 Permanent |
| `Permanent` | 明确吊销文案、确认封禁、不可恢复硬故障 | 仅人工 unrest/换号 | Unavailable(`permanent_ban` / `auth_dead` / …) |

**#3686 设计落点**：`DegradedSink` **必须带 `sink_expires_at_ms`**。写入 Timeout/5xx 时：

- `sink_expires_at_ms = now + max(cooldown_dur, SINK_TTL_FLOOR_MS)`  
  - **建议值**：`SINK_TTL_FLOOR_MS = 30_000`；若 `Retry-After=0` 仍给 floor，避免「零秒冷却 + 永久沉底」。
- 排序与 `/explain` **一律按「未过期才算 sink」**；过期视同 `sink_seq==0`（可惰性清或清理循环清）。
- **不**放宽 `unrestAfterHealthyCheck`（与 issue 建议一致）。

#### D3 · CapacityState（容量）

| 取值 | 进入 | 退出 | 对选号 |
| --- | --- | --- | --- |
| `Idle` | 有空 seat/slot | — | 正常派发 |
| `SeatFull` | `!has_free_seat()` | release / held 过期 / handoff | Available + `SeatsFull`；可进 **CapacityWait** |
| `KernelBusy` | `kernel_busy` | 内核空闲 | 同 SeatFull 处理（或更快失败，保持现状语义） |

#### D4 · RateQuotaState（限流与额度）

| 取值 | 进入 | 退出 | 对选号 |
| --- | --- | --- | --- |
| `Clear` | 默认 | — | 无限制 |
| `Cooling429` | 429 + 冷却时钟 | 冷却到期 / unrest | Available + `RateLimited429`；可进 **RecoveryWait** |
| `Overload529` | 529 过载冷却 | 到期 | Available + 限制；错误码恢复 `pool_overload_cooldown`（§6） |
| `SoftQuota` | Codex/Claude/Gemini 软门禁 | 额度窗口复位 | Available + `QuotaGateReached`（band 1 或 2 按现逻辑） |
| `WindowExhausted` | 硬窗口耗尽需跨号 | 复位 | 视平台：跨号或 RecoveryWait；耗尽脱敏（#3755） |
| `ActiveHoursRest` | 休息时段 | 开工时间 | Available + `ActiveHoursRest`；Retry-After=开工（§2.3） |

#### D5 · StickyEligibility（粘性资格）

| 取值 | 进入 | 退出 | 对选号 |
| --- | --- | --- | --- |
| `AcceptNew` | 默认 | — | 接新会话 + 粘性 |
| `StickyOnly` | 软额度/RPM 红黄边界、或 `NewSessionsBlocked` 语义推广（借鉴 sub2api `WindowCostStickyOnly` / `CheckRPMSchedulability`） | 回到 Clear / AcceptNew 条件 | **仅** L1 命中或 Continuing 可派；新会话跳过该节点 |
| `RejectSticky` | 粘性逃离触发、永久不可用、检疫、或质量分越界 | 逃离后清绑定 / 恢复健康 | 强制走非粘性重选；写 explain |

### 3.2 推导函数（兼容 §6）

```text
fn project(node) -> (PoolAvailabilityState, Vec<RestrictReason>, Vec<UnavailableReason>, restricted_band):
  if D1 != Active:
      return Unavailable, [], [Disabled], _
  if D2 == Permanent:
      return Unavailable, [], [PermanentBan|AuthDead|...], _
  if D2 == Quarantine:
      return Unavailable, [], [BanSuspected], _

  restricts = []
  band = 0
  if D3 == SeatFull or KernelBusy: restricts += SeatsFull; band = max(band, 2)
  match D4:
    Cooling429 | Overload529: restricts += RateLimited429; band = max(band, 2)  # 活跃冷却
    SoftQuota: restricts += QuotaGateReached; band = max(band, 1 or 2 per platform policy)
    WindowExhausted: restricts += QuotaGateReached; band = max(band, 2)
    ActiveHoursRest: restricts += ActiveHoursRest; band = max(band, 2)
  if D5 == StickyOnly and request.is_new_session:
      restricts += NewSessionsBlocked; band = max(band, 2)
  if D2 == DegradedSink and not sink_expired:
      # 同层沉底：保持 Available；band/sub_bucket 策略见下
      band = max(band, 1)  # 建议：瞬时 sink 用 soft band=1，避免跨档「高 tier 沉底压过低 tier 健康」
      # 同档内 sub_bucket=2（现 health_sub_bucket）

  if restricts non-empty or DegradedSink:
      return Available, restricts, [], band
  return Available, [], [], 0
```

**与现行差异（刻意）**：

- 瞬时 Timeout sink：**建议**从「硬沉底 band=2 且无 TTL」改为「**有 TTL 的 DegradedSink + 同档 sub_bucket=2**；跨档仍严格 tier」。这样修复 #3686 又不破坏 P4。
- `StickyOnly` 显式化：覆盖并扩展今日部分 `NewSessionsBlocked` 场景，便于对照 sub2api。

```mermaid
stateDiagram-v2
  [*] --> Healthy
  Healthy --> DegradedSink: Timeout/5xx/质量信号
  DegradedSink --> Healthy: TTL到期 / 成功 / unrest
  Healthy --> Quarantine: 文案-only疑似封禁
  Quarantine --> Healthy: 复核通过
  Quarantine --> Permanent: 窗内再确认
  Healthy --> Permanent: 明确吊销
  Permanent --> Healthy: 仅人工unrest
```

### 3.3 模块落点

| 维度 | 建议 Rust 模块 | 备注 |
| --- | --- | --- |
| 存储/同步 | `node_state.rs` 增加 `sink_expires_at_ms`、可选 `health_grade` 枚举缓存 | 热路径原子字段可只存 expires+seq |
| 写入 | `health.rs` `apply_failure` / `record_healthy_recovery` / `unrest_node` | #3686 + #3770 |
| 投影 | `admission.rs` `classify_*` | 单一 `project_availability()` |
| 排序 | `tier_rank.rs` | 过期 sink 不参与 sub_bucket=2 |
| 粘性 | `affinity.rs` + 新 `quality_stats`（EWMA） | 逃离只影响 D5/绑定，不改 tier |
| 对外 | `scheduler-proto` 可加 explain 字段；**二态枚举保持** | 面板兼容 |

---

## 4. 更准确的路由调度流水线

### 4.1 阶段顺序（单次 `/schedule` 或 acquire）

```mermaid
flowchart LR
  S0[0 请求正规化] --> S1[1 硬过滤 Unavailable]
  S1 --> S2[2 平台/模型/Fable/CRAG/租户门禁]
  S2 --> S3[3 严格 weight_tier 选最高未耗尽档]
  S3 --> S4[4 档内 restricted_band / sub_bucket]
  S4 --> S5[5 同档策略 balanced/fill/cache_first]
  S5 --> S6[6 L1/L2 粘性与逃离]
  S6 --> S7[7 档内负载/质量修正]
  S7 --> S8[8 探测预算]
  S8 --> S9[9 决定租约或入队]
```

| 阶段 | 行为 | 严格约束 |
| --- | --- | --- |
| 0 | `pin_node_key` 诊断、`no_queue`、派生会话 gate 跳过标志、跨号 `transient_tried_nodes` | 钉选诊断：**禁止** failover（吸收 #3866） |
| 1 | D1/D2 推导 Unavailable 剔除 | 不得把 429/额度打成 Unavailable（P2） |
| 2 | 现有 admission 业务门禁 | P8：Fable / keep_session_home / 租户隔离 |
| 3 | 只在最高 `effective_weight_tier` 集合内继续 | **P4 硬约束**：负载/TTFT/SWRR/**不得**跨档 |
| 4 | band 0→1→2；sink 未过期 → sub_bucket 2 | P2/P3 |
| 5 | 现有 IntraTierStrategy | P5 |
| 6 | L1 命中后跑 `should_escape_sticky`；StickyOnly 拒绝新会话；Continuing 优先 | 逃离 **建议默认开**，可配关 |
| 7 | 仅在**同一 tier ∧ 同一 band ∧ 同一 sub_bucket** 内用 load/TTFT/error EWMA 微调 SWRR 或 topK | 禁止跨档「优质低档压过劣质高档」 |
| 8 | 选号/抢座探测上限 **建议值 64**（对齐 sub2api `openAIAccountSelectionProbeLimit`） | 超额 → 视为本轮无候选，走入队或耗尽 |
| 9 | 成功租约；或 CapacityWait / RecoveryWait / StickyWait | 见 §5 |

### 4.2 质量信号（sub2api → Rust）

来源：`openai_account_scheduler.go` `shouldEscapeStickyAccount`（~L652）、`errorRateEWMABits`/`ttftEWMABits`（~L198+）；配置默认 TTFT **15000ms**、errorRate **0.5**、escape **enabled**（`config.go` ~L2001–2011）。

Rust 建议：

- 新模块 `scheduler-core/src/quality_stats.rs`：按 `node_key` 存 EWMA（网关在 commit/失败路径上报 TTFT 与成败）。
- `should_escape_sticky(node, cfg) -> Option<EscapeReason>`：TTFT 超阈 / errorRate 超阈 /（可选）连续 sink。
- 触发后：D5→`RejectSticky` 短暂窗（**建议值** 与 sink TTL 对齐或 60s）；清或跳过 L1 绑定；explain 记 `sticky_escape`。
- **不**因质量分降低 `weight_tier`。

### 4.3 StickyOnly（sub2api → 改写 NewSessionsBlocked）

来源：`account.go` `WindowCostSchedulability` / `CheckRPMSchedulability` / `CheckWindowCostSchedulability`（~L2620+、~L3395+）。

- 当软额度或 RPM 进入「黄区」：D5=`StickyOnly`，投影为 `NewSessionsBlocked`（或新增 restrict 别名，面板仍可读）。
- Continuing / L1 命中仍可派（与现 `NewSessionsBlocked` 对粘性的细分支对齐并文档化）。

### 4.4 DecisionExplain 扩展（建议字段）

现有：`scheduler-proto/src/explain.rs` `DecisionExplain`（~L144：order/excluded/affinity/session_gate…）。

建议追加（均可选，默认空，兼容旧客户端）：

| 字段 | 含义 |
| --- | --- |
| `health_grade` / `sink_expires_at_ms` | 真实健康与 TTL |
| `rate_quota_state` | D4 快照 |
| `sticky_eligibility` | D5 |
| `sticky_escape` | `{reason, error_rate, ttft_ms}` |
| `quality` | `{error_rate_ewma, ttft_ewma_ms}` |
| `load_bps` / `probe_budget_used` | 档内负载与探测消耗 |
| `queue_kind` | `capacity` / `recovery` / `sticky` / `none` |
| `wait_deadline_ms` / `retry_after_sec` | 排队与错误码语义 |
| `pin_honored` | 诊断钉选是否生效 |

---

## 5. 统一队列系统

### 5.1 三类等待

| 种类 | 入队条件 | 优先级 | 上限 | 超时 | 唤醒 | 唤醒后 | 满员错误 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **CapacityWait** | 池内可派发节点均 SeatFull；`queue_wait_ms>0` | Continuing > Normal（现有） | `pool.queue_max` | `queue_wait_ms` | 席位 release O(1) handoff（现有 `PoolAdmissionQueue`） | 重检全部门禁 | 429 `pool_queue_full` |
| **RecoveryWait** | Pass1 无可用；原因仅为冷却/额度/过载等可恢复限制（吸收 #3755 `CooldownWakeupHeap`） | Continuing > Normal；可选「最早到期优先」堆键 | **建议值**：与 `queue_max` 共用或独立 `recovery_queue_max`（默认同 `queue_max`） | `min(queue_wait_ms, earliest_retry_after + slack)`；**建议 slack=500ms** | 定时堆到期 / unrest / 额度清除事件 | 清空该票 `transient_tried_nodes` 相关排除，重新 select | 429 `pool_queue_full` 或到期后走耗尽错误码 |
| **StickyWait** | L1 命中但 seat 忙，且未触发逃离；或 SessionGate 等待持有者 | 粘性票 > 普通 | **建议值**：池级 `sticky_max_waiting`（对齐 sub2api `StickySessionMaxWaiting`）；SessionGate 用现有 `session_queue_max` | **建议值**：`sticky_wait_timeout_ms`（对齐 `StickySessionWaitTimeout`）；长回合溢出见下 | 持有者 release / 溢出替补 | 重检 D5；若已 RejectSticky 则改走普通选号 | 429；或 SessionQueueTimeout（Strict） |

现有代码：`pool_queue.rs`（Capacity 语义）；`engine.rs` `wait_pool_admission_queue` ~L3809；SessionGate ~L2024。**缺** RecoveryWait 与粘性等待参数化。

### 5.2 SessionGate 长回合（吸收 #3755）

- 派生会话默认 `skip_session_gate`（可配 `routing.claude.gate_derived_sessions=true` 回滚）。
- 非 `Strict`：持有者 `committed==true` 且存在替补槽 → 等待 `min(session_queue_timeout_ms, 15_000)`（PR 建议值）后 `stood_in` 溢出，保留原 L1/L2。
- `Strict` / 无替补：保持 `SessionQueueTimeout`。

### 5.3 错误码语义恢复（对照 `docs/archive/scheduler-m3-parity.md` §2.3）

| 场景 | 目标语义 | 现状（文档自认） | 设计 |
| --- | --- | --- | --- |
| 全池冷却 | 429 `pool_rate_limited` + `Retry-After=最早到期` | 503 `pool_exhausted` Retry-After 1 | RecoveryWait 超时或不可等时返回该码；`retry_after_sec` 取最早 `Cooling429/Overload529/ActiveHoursRest` |
| 529 过载 | `pool_overload_cooldown` | 503 | 区分 D4=`Overload529` |
| 休息时段 | Retry-After=开工 | Retry-After 1 | D4=`ActiveHoursRest` |
| 容量耗尽 | 529 `pool_overloaded` / 排队超时 503 / 队列满 429 | 语义漂移 | CapacityWait 满→429 `pool_queue_full`；等待超时→503；真过载→529 |
| 槽等待预算下传内核 | `slotWaitMs` / deadline | 未下传 | 租约/执行上下文携带剩余等待预算；CRAG/内核 `queue_wait_ms` 使用剩余值（**建议**网关在 acquire 成功后写入） |

### 5.4 跨号预算（吸收 #3755）

- `max_accounts_per_request` Web SSOT，钳制 **1..=16**。
- `transient_tried_nodes`：本请求已试节点；RecoveryWait 唤醒时按票清空。
- 切号四合一原子重置：排除重置 + L1/held_seats 解绑 + L2 水位 + 指纹/思维签名净化——保持 PR 设计，作为 failover 子例程，不另起炉灶。

```mermaid
flowchart TB
  Req[请求] --> Pass1[Pass1 选号]
  Pass1 -->|命中| Lease[租约]
  Pass1 -->|仅席位满| CW[CapacityWait]
  Pass1 -->|仅冷却/额度| RW[RecoveryWait]
  Pass1 -->|粘性座忙| SW[StickyWait]
  Pass1 -->|硬不可用/Strict| Fail[快失败]
  CW -->|handoff| Recheck[重检门禁]
  RW -->|堆到期| Recheck
  SW -->|release/溢出| Recheck
  Recheck --> Pass1
  CW -->|超时/满| ErrCap[429/503]
  RW -->|超时| ErrRate[429 pool_rate_limited]
```

---

## 6. sub2api 功能取舍表

对照仓库：`Wei-Shaw/sub2api@741c287`。

| # | 功能 | sub2api 做法 | vm2api 现状 | 决定 | 理由 | 落点 |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 粘性逃离 | `shouldEscapeStickyAccount` + TTFT/error EWMA | L1 强粘性，无质量逃离 | **追加** | 直接缓解「粘住坏号」与 #3686 叠加 | `quality_stats.rs` + `affinity`/`engine` |
| 2 | StickyOnly 三态 | `WindowCostStickyOnly` / RPM | 有 `NewSessionsBlocked`，未系统化 | **改写/扩展** | 与 D5 对齐，保留二态对外投影 | `admission.rs` + 额度门禁 |
| 3 | 粘性等待上限 | `StickySessionMaxWaiting` / `WaitTimeout` + `AccountWaitPlan` | SessionGate/PoolQueue 有超时，缺账号级粘性等待参数 | **追加** | 统一 StickyWait | `pool` 配置 + `session_gate`/`engine` |
| 4 | 负载感知 topK | score 堆 + LoadRate/Waiting/TTFT | 同档 SWRR/load_ratio，无 TTFT | **追加（档内）** | 不得跨 `weight_tier` | `tier_rank.rs` 档内可选支路 |
| 5 | LoadFactor ≠ Concurrency | `EffectiveLoadFactor` vs `Concurrency` | 有 `sub_weight` 与 max_concurrency，语义近但未产品化拆「调度权重/硬槽」 | **改写文档+可选配置** | 已有 sub_weight；可暴露独立 load_factor 建议值=sub_weight | 配置/面板，少改热路径 |
| 6 | 选号探测预算 64 | `openAIAccountSelectionProbeLimit` | 无明显统一预算 | **追加** | 防热路径打爆 | `engine` select 循环 |
| 7 | 分层过滤 | `filterByMinPriority`→`MinLoadRate`→LRU（测试 `scheduler_layered_filter_test.go`） | 已有 tier→band→strategy，更强 | **不采用（算法）** | 我方 P4/P5 已覆盖且更严；仅吸收「可解释分层」到 explain | explain |
| 8 | 调度阈值暂停 | `EvaluateAccountSchedulingThreshold` | Claude/Codex/Gemini 原生门禁更细 | **不采用整迁**；可借鉴「阈值%→暂停到 resetAt」的配置表述 | 避免双门禁 | 文档化对照即可 |
| 9 | temp_unsched 结构化 | `TempUnschedState`（until/status/keyword/scope/model） | 已有 until+reason 字符串 | **追加结构（可选）** | 减少 reason 字符串分支；TTL 本就有 | `node_state` / health |
| 10 | Timeout 计数窗 | `TimeoutCounterCache` | consecutive_failures + 冷却阶梯 | **改写** | 与 DegradedSink TTL 合并设计，不必引入 Redis 计数 | `health.rs` |
| 11 | 调度快照 + outbox | `scheduler_snapshot_service` / outbox | Leader 刷盘 + #3898 水化 | **不采用 outbox 整套** | 单主 SSOT + PG 水化已在 165；多实例一致性优先靠角色同步 | 已有 handover |
| 12 | 可配置池重试状态码 | gateway pool mode | failover 类硬编码+PR 中 | **追加（配置化）** | 运维可调哪些码换号 | gateway-upstream 配置 |
| 13 | 等待队列 Redis 计数 | `gateway_waiting_queue_test` | 进程内原子队列 | **不采用 Redis 队列** | Rust 单主热路径更合适；深度 CAS 已有 | 保持 `pool_queue` |
| 14 | 粘性并发满也逃离 | escape reason `concurrency_full` | 无 | **追加（建议默认开）** | 与 Capacity/StickyWait 配合：先逃离再全池选，避免死等坏粘性 | sticky 路径 |

**不宜照搬**：Go 网关内嵌选号、无 VM/CRAG/Fable 的模型。

---

## 7. 与未合 / 已合 PR 的关系

| PR/Issue | 状态（本基线） | 与本设计关系 |
| --- | --- | --- |
| **#3686** | open | **核心吸收**：D2 `DegradedSink` + `sink_expires_at_ms` + 排序按未过期；阶段 0 优先 |
| **#3755** | open / dirty / ~214 behind | **吸收设计、建议拆 rebase**：RecoveryWait+堆、跨号预算、四合一重置、SessionGate 溢出 → 分别落入 §5 / §4；**不**整 PR 硬合并进本设计的「唯一实现」 |
| **#3770** | open / dirty | **吸收**：D2 `Quarantine` / `BanSuspected`；明确吊销仍 Permanent |
| **#3866** | open / dirty | **吸收**：流水线阶段 0 钉选诊断 `effective_node_cap=1`、禁止 switch |
| **#3897 / #3898** | **已合入 v2.0.165** | **无关后续施工（已完成）**；设计假定 Leader/Standby 角色与水化已正确；质量统计/队列持久化需遵守「仅 Leader 刷盘」 |
| **#3901** | 已合 | 基线钉选，与调度策略无关 |

#3755 与 #3686：**正交**——前者是「能等到恢复/能换号/长回合溢出」，后者是「沉底标记会过期」。本设计两者都要。

---

## 8. 落地分期（仅建议，非施工授权）

### 阶段 A · 恢复正确性（最高收益 / 中风险）

- 模块：`health.rs`、`node_state.rs`、`tier_rank.rs`、`admission.rs` 投影
- 内容：`sink_expires_at_ms`；Timeout/5xx TTL；explain 展示；清理循环/惰性过期
- 测试建议名：`timeout_sink_expires_after_ttl_rejoins_balanced_swrr`；`server5xx_retry_after_zero_still_gets_sink_floor_ttl`；`expired_sink_ignored_in_health_sub_bucket`（对齐 #3686 复现步骤）
- 验收：同层 N 槽制造 Timeout 沉底 → 推进时钟过 TTL → 串行新请求中，沉底槽重新获流量比例 **> 0** 且不再出现「仅 2/22 永久吃流」形态；`/explain` 显示 expires
- 离线回放：Replay S1.5 增「sink TTL」用例（P3）

### 阶段 B · 诊断与误封（中收益 / 低–中风险）

- 吸收 #3866、#3770（可并行）
- 测试：`admin_diagnostic_pin_switch_never_fails_over_to_other_node`；`wording_only_ban_quarantine_then_clear_on_429`
- 验收：钉选诊断失败不 200 假健康；文案 403 后同号 429 可自愈

### 阶段 C · 统一队列（高收益 / 高风险，建议拆 PR）

- C1 RecoveryWait + `CooldownWakeupHeap` + 错误码 `pool_rate_limited`
- C2 跨号预算 + 四合一重置
- C3 SessionGate 派生跳过 + 长回合溢出
- 测试：沿用 #3755 名并补 `recovery_wait_wakes_on_cooldown_expiry`；`pool_all_cooling_returns_429_pool_rate_limited_with_retry_after`
- 验收：全池短 429 不再立刻 503 打满；生产 `session_queue_timeout` 下降；排队超时率可观测

### 阶段 D · 质量路由（中收益 / 中风险）

- EWMA 上报、粘性逃离、档内质量修正、探测预算 64、StickyOnly 产品化、StickyWait 参数
- 测试：`sticky_escape_on_ttft_ewma`；`sticky_only_rejects_new_but_serves_continuing`；`selection_probe_budget_caps_at_64`
- 验收：坏号粘性会话逃离率、同档延迟分位改善；**零**跨档派发（P4 手破仍红）

### 阶段 E · 体验收尾

- `slotWaitMs` 下传内核；529/休息时段 Retry-After；DecisionExplain 全字段；面板展示 D2–D5 只读调试（对外仍二态）

每阶段均跑：`cargo +1.86 test -p scheduler-core`、相关 gateway 测、`replay-scheduler.mjs --check-guard`（有工具链时）。

---

## 9. 待 ted 拍板

1. **瞬时 sink 的 band 策略**：TTL 期内用 **同档 sub_bucket=2（建议）** 还是继续 **全局 restricted_band=2**？前者更利 #3686 均衡，后者更「惩罚」故障号。
2. **StickyOnly 默认是否启用**（软额度/RPM 黄区）？启用后新会话会更早溢到其它号。
3. **粘性逃离默认阈值**：是否直接采用 sub2api 建议值 TTFT=15s、errorRate=0.5、默认开启？
4. **#3755 处理方式**：按本设计 **拆成 C1/C2/C3 三 PR rebase**，还是继续维护单一大 PR？
5. **错误码是否在阶段 C1 立即恢复** `pool_rate_limited` / 529 语义（可能影响客户端退避）？
6. **质量 EWMA 是否持久化**：仅内存（进程重启丢失，建议先做）还是进 PG（运维更重）？

---

## 10. 未验证 / 不确定

- 未跑 Rust 1.86 单测与离线回放（本机 1.85.1）。
- 未在生产机复测 #3686；沿用 issue 正文观测数字（22 槽 / 16–17 沉底）。
- #3755 相对 `96cc3b50c` 的精确 `merge-tree` 冲突文件集本回合未重跑（上一轮对旧 tip 为 10 文件；落后提交数已更新为 214）。
- sub2api 仅基于当前 HEAD 代码与测试名，未扫全历史设计文档。
- CRAG 内核侧对 `queue_wait_ms` 的真实行为需网关联调确认（文档 §2.3 仍写丢失）。

---

## 11. 一页结论

把槽位从「布尔 + sink 计数」改成 **Admin / Health / Capacity / RateQuota / Sticky** 五维；用推导函数守住 §6 二态。路由在 **严格档位之内** 引入 TTFT/错误率逃离与负载修正。队列统一为 **Capacity / Recovery / Sticky** 三等待，并吸收 #3755/#3686/#3770/#3866；#3898 已合不再列为缺口。分期先 TTL 恢复，再诊断/误封，再队列，再质量路由。

---

## 12. ted 对 §9 六个问题的答复与设计修订（追加）

- 记录时间：2026-12-11 06:35 Asia/Shanghai（对应 PT 2026-12-10 14:35）
- 来源：ted t1482u（2026-12-10 14:29 PT）；代码核对基线 `dev`=`96cc3b50c`
- 记录人：编排
- 本节只追加。上文与本节冲突处，以本节为准。

ted 原话：
> 1:直接ban掉,然后运行切槽功能 清洗上下文切槽
> 2:新会话就应该在额度更多的号启动.
> 3:采纳.应该是切槽就应该释放粘性.只释放session粘性.不释放device 粘性
> device粘性只有账号无效失效.其余都等到期时间无效.
> 4:单一大pr
> 5:错误码近期有一个大的pr管理调度.
> 6:仅内存.

| §9 问题 | ted 答复 | 设计修订 |
| --- | --- | --- |
| 1 瞬时 sink 的 band 策略 | 直接 ban 掉，然后运行切槽功能，清洗上下文切槽 | **不采用**有 TTL 的 `DegradedSink`，也**不采用**沉底 band 二选一。Timeout/5xx 等瞬时故障的槽直接判为不可调度（ban），该槽上的会话走现有切槽路径：`gateway-upstream/src/failover.rs` 在 `attempt_no > 1` 时置 `slot_switched=true`，`gateway-sanitize` 据此做会话切槽净化（清洗上下文）。§3.1 D2、§3.2 推导、§3.3、§7 #3686 行、§8 阶段 A 中的 `sink_expires_at_ms` 方案作废。 |
| 2 StickyOnly 是否默认启用 | 新会话就应该在额度更多的号启动 | 新会话（无 L1 命中、非 Continuing）在同一档位内优先选**剩余额度更多**的槽，即 `quota_headroom_bps` 更高的槽（`node_state.rs:1207`）。现状它只是排序最后的 tie-break（`tier_rank.rs:17`）。不跨严格 `weight_tier`，不跨全局 `restricted_band`。StickyOnly 软态不单独引入，由「新会话按额度余量排序」覆盖。 |
| 3 粘性逃离默认阈值 | 采纳；切槽就应释放粘性，只释放 session 粘性，不释放 device 粘性；device 粘性只有账号无效才失效，其余都等到期时间失效 | 采纳 sub2api 默认：TTFT 15s、错误率 0.5、默认开启。切槽（含逃离触发的切槽）只解绑 **L1 session 粘性**；**L2 device 粘性**保留，直到 `expires_at_ms` 到期，或账号无效（删除、凭据失效）才提前清除。 |
| 4 #3755 拆不拆 | 单一大 PR | 不拆 C1/C2/C3，#3755 作为单一大 PR 继续维护和 rebase。§7、§8 阶段 C 的拆分建议作废。 |
| 5 错误码是否提前恢复 | 错误码近期有一个大的 PR 管理调度 | 本设计不改错误码。§5.3 和 §8 阶段 E 的错误码恢复交给那个 PR 统一处理。GitHub 开放 PR 中暂未找到标题明确写「错误码」的调度 PR，编号待确认。 |
| 6 质量 EWMA 是否持久化 | 仅内存 | EWMA 只存内存，进程重启后重新累计，不进 PG。 |

### 12.1 第 1 条的代码落点与待确认

- 现有代码里，Timeout 和 Server5xx 只写 `sink_seq`（`health.rs` ~L789、~L902），不把槽判为不可调度。按 ted 的答复，这两类要改为直接 ban。
- **ban 的时长 ted 没有说。**「直接 ban」如果没有恢复条件，会比 #3686 的沉底更严重：被 ban 的槽永远回不来。可能的理解有两种：(a) 有时限的 ban，冷却或一段时间后自动恢复；(b) 一直 ban 到人工 unrest。这一点需要 ted 说明。
- 切槽的上下文清洗用现有 `slot_switched` → `gateway-sanitize` 会话净化，不新做一套。

### 12.2 第 3 条与现状的差异

- `engine.rs:2164 unbind_sticks_matching` 同时清 L1 session 粘性和 L2 machine 粘性（第 3 步「Evict all L2 machine sticks homed on node_key」）。
- 调用点：配置同步移除节点（~L1212、~L1457、~L1721）、遥测判定不可调度（~L1869）、失败后 `is_node_hard_unavailable`（~L2097、~L4879）。
- 按 ted 的答复，这些路径要区分：节点被移除或账号无效时可以清 L2；只是切槽、沉底、临时不可调度时只清 L1，L2 留到 `expires_at_ms`（`affinity.rs:75`，清理循环 `engine.rs:5230`）。
- 「账号无效」具体包括哪些原因（删除、`auth_dead`、永久封禁、人工停用）需要在实现前对照代码列清。

---

## 13. ted 补充：错误码 PR、ban 30 秒、切槽排队与缓冲（追加）

- 记录时间：2026-12-11 06:40 Asia/Shanghai（对应 PT 2026-12-10 14:40）
- 来源：ted t1483u（2026-12-10 14:36 PT）；GitHub PR #3876；代码核对基线 `dev`=`96cc3b50c`
- 记录人：编排
- 本节只追加。与 §12 冲突处以本节为准。

ted 原话：
> 3876就是你要找的错误码.
> ban 30秒.根据实际恢复状态 在决定是否恢复
> ban掉的时候切槽需要排队.完成完整的清洗上下文.
> 任何切槽入队都不要瞬间打入.
> 缓冲时间均需要设计一定的值.比如1ms

### 13.1 错误码 PR = #3876

- [#3876](https://github.com/dofastted/vm2api/pull/3876) `feat(health): unify three-platform credential health SSOT in Rust and diagnostic UI`，已合并（merged_at 2026-12-10 18:49 UTC，即 PT 10:49），进入 v2.0.159（`0232d002a`）。
- 内容：Rust `credential-health` 作为三平台（Claude / Codex / Gemini）账号健康与上游错误分类的单一真源；`Recovery` 枚举区分 `Auto { until_ms }`、`Probe { next_probe_at_ms }`、`UserAction`、`Manual`（`credential-health/src/model.rs:364–368`）；各主池 `credential_health` 默认 `off`，`off`/`shadow` 不改 `NodeMutable`（`scheduler-core/src/health_shadow.rs:5`）。
- 设计含义：§12 第 5 条「错误码交给近期大 PR」落到 #3876。本设计的错误码部分以 #3876 的分类和 `Recovery` 为准，不再单独恢复 §2.3 的错误码。注意 dev 上 `pool_rate_limited`、`pool_overload_cooldown` 仍能搜到（分别 11、8 个文件），本回合没有逐一核对它们是否仍由调度发出，留给 #3876 口径。

### 13.2 ban 30 秒，到期后按实际恢复状态决定是否恢复

- 瞬时故障（Timeout / 5xx 等，§12 第 1 条）触发的 ban 固定 **30 秒**。
- 30 秒到期**不自动**恢复。到期时读取该槽的实际恢复状态，再决定：
  - 恢复状态正常（无未恢复的 finding）→ 解除 ban，回到可调度。
  - 仍有未到期的冷却、额度耗尽、过载 → 继续不可调度，等到它自己的 `until_ms`。
  - `Recovery::Probe` → 等探测结果，探测成功才恢复。
  - `Recovery::UserAction` / `Manual`，或封禁、吊销 → 不恢复。
- 恢复状态的来源：#3876 的 `credential-health`。它默认 `off`；`off` 时只能用调度器自己的冷却、额度、永久不可用字段判断。`enforce` 打开后以 credential-health 的判定为准。
- ban 期间该槽投影为 Unavailable，不参与选号。

### 13.3 ban 触发的切槽要排队，并完成完整的上下文清洗

- 槽被 ban 时，它上面的会话不立刻改派到新槽，而是**进入切槽队列**。
- 排队期间完成**完整的上下文清洗**：沿用现有 `slot_switched` → `gateway-sanitize` 的会话切槽净化（Anthropic 会话净化、指纹与思维签名净化、有状态句柄剥离等），清洗完成才允许派到新槽。
- 切槽只释放 L1 session 粘性，L2 device 粘性保留（§12 第 3 条）。

### 13.4 任何切槽入队都不瞬间打入，统一加缓冲

- 适用范围：**所有**切槽入队，不只 ban 触发的切槽（包括粘性逃离、跨号 429、SessionGate 溢出等引起的切槽）。
- 入队时不立即参与派发，先经过一段缓冲时间，缓冲结束后才成为可派发的排队票。
- 缓冲时间是一个需要设计的配置值，ted 举例 **1ms**。建议做成可配置项（例如 `slot_switch_enqueue_buffer_ms`，建议默认 1ms），三池可分别配置，默认一致。
- 与 §5 三类等待的关系：切槽队列可以作为 StickyWait 的一个子类，或独立为 SwitchWait；无论哪种，入队缓冲都适用。排队本身的上限、超时仍按 §5。（2026-12-12 ted 决定 4 改为：上限沿用 §5 的 `sticky_max_waiting`；等待时长与普通排队相同，不用 `sticky_wait_timeout_ms`，见 §13.5。）

```mermaid
sequenceDiagram
  participant F as 故障(Timeout/5xx)
  participant S as 调度器
  participant Q as 切槽队列
  participant G as gateway-sanitize
  F->>S: 槽 A 瞬时故障
  S->>S: ban 槽 A 30 秒
  S->>Q: 槽 A 上的会话入队（先缓冲，建议 1ms）
  Q->>G: 完整上下文清洗
  G-->>Q: 清洗完成
  Q->>S: 重新选号（只释放 L1，保留 L2）
  Note over S: 30 秒后读实际恢复状态<br/>正常才解除 ban
```

### 13.5 仍待明确

- 「实际恢复状态」在 `credential_health` 默认 `off` 时具体看哪些字段，需要实现前定下来。
  - 2026-12-12 已定（ted，Q2）：以 enforce 为主路径，只看 `Scope::Account` finding 的 `Recovery`；off/shadow 只做最简兜底（账号无效或永久 → 不解除；节点冷却 / 额度停车未到期 → 等到期；其余 30 秒到期即放开）。
- 切槽队列的排队上限和超时是否沿用 §5 StickyWait 的建议值。
  - 2026-12-12 已定（ted，决定 4）：上限沿用 `sticky_max_waiting`；等待时长**不**沿用 `sticky_wait_timeout_ms`，与普通排队相同（有可等座位时取 `queue_wait_ms` 与恢复窗口的较大者，只有恢复窗口时取恢复窗口）。理由：切槽票是离开原号去找任意可用号，性质是普通排队，不是「原号忙、等原号」的 StickyWait；沿用 120 秒会让目标号排队期间变得不可服务的换号请求挂满 120 秒，Node 客户端先按自己的截止报 503。`sticky_wait_timeout_ms` 键保留给 §5 原号 StickyWait。

---

## 14. ted：`credential_health` 默认改为开启（追加）

- 记录时间：2026-12-11 06:45 Asia/Shanghai（对应 PT 2026-12-10 14:45）
- 来源：ted t1484u（2026-12-10 14:39 PT）；CHANGELOG 2.0.159；`scheduler-proto/src/config.rs`；代码核对基线 `dev`=`96cc3b50c`
- 记录人：编排

ted 原话：
> 默认off? 改默认值开启.这些功能做了他为什么改为off?

### 14.1 为什么默认是 off

- 默认 off 是 #3876 引入时就定的，不是后来改的。dev 上 `CredentialHealthMode` 只在 `d95a5ea0d`（#3876）这一个提交里出现过。
- 仓库写明的理由是**向后兼容、渐进切换**：
  - CHANGELOG 2.0.159：「默认保持 `health_mode: off` 向后兼容，仅在各主池切换至 `enforce` 时由 Rust SSOT 统一接管不可用/封禁/模型级冷却与持久化。」
  - #3876 PR 正文：「各主池 `credential_health` 默认策略仍为 `off` 渐进切换。」
- 三种模式（`scheduler-proto/src/config.rs`）：
  - `off`：不记录、不改调度。
  - `shadow`：记录新判定与旧逻辑的差异（`health_shadow.rs` `maybe_record_shadow_diff`），但不改 `NodeMutable`。
  - `enforce`：由 Rust `credential-health` 接管不可用、封禁、模型级冷却与持久化。
- `NodeType::ApiEndpoint` 固定 `Off`（`config.rs:517`），不受三平台策略影响。
- 仓库没有写更具体的风险说明（例如 enforce 下哪些判定和旧逻辑不一致）。shadow 差异记录就是为对比准备的。

### 14.2 ted 决定

- `credential_health` 三个主池（claude / codex / gemini）默认改为**开启（enforce）**。
- 这是代码默认值改动，需要改 `CredentialHealthMode` 的 `#[default]` 或 `CredentialHealthPolicy` 默认值，并检查配置缺省、迁移和面板显示。本文只记录决定，不改仓库；施工需另行交给代码 Bot。
- 对 §13.2 的影响：默认 enforce 后，「ban 30 秒到期按实际恢复状态决定」可以直接读 `credential-health` 的 `Recovery`，不再需要退回调度器自己的冷却字段。

---

## 15. `credential_health` 默认开启已落地（追加）

- 记录时间：2026-12-11 10:52 Asia/Shanghai（对应 PT 2026-12-10 18:52）
- 来源：GitHub PR #3904；Release v2.0.166；本地镜像 `dev`=`71d6bfe5a`、tag `v2.0.167`
- 记录人：编排

- [#3904](https://github.com/dofastted/vm2api/pull/3904) `feat(health): default credential_health mode to enforce across Rust and Node` 已合并（merged_at 2026-12-10 23:39 UTC，即 PT 15:39，合并人 dofastted）。Rust 默认变体改为 `Enforce`，`ApiEndpoint` 仍 `Off`；Node `normalizeCredentialHealthPolicy` 缺省改为 `enforce`；配置里显式 `off`/`shadow` 仍优先。
- 随 [v2.0.166](https://github.com/dofastted/vm2api/releases/tag/v2.0.166) 发布（published_at 2026-12-11 00:00 UTC，即 PT 16:00）。
- 当前 dev `71d6bfe5a` 与 v2.0.167 上默认仍为 `Enforce`。
- 生产 ph24 / claudeify 是否已更新到该版本：未核实。§14 中「施工需另行交给代码 Bot」不再适用。
- 对 §13.2：默认 enforce 后，ban 30 秒到期可直接读 `credential-health` 的 `Recovery`。

---

## 16. Gemini 面板仍显示 mode off：#3944 未合（追加）

- 记录时间：2026-12-12 00:15 Asia/Shanghai（对应 PT 2026-12-11 08:15）
- 来源：GitHub PR #3944；Actions run 48784176362 / job 149980251570；本地镜像 dev `400f6ddc3`（VERSION 2.0.175）；本地复跑 `test/unit/gemini-panel-vm-align.test.mjs`
- 记录人：编排

- 默认 enforce（#3904）已在调度侧生效，但 Gemini 面板可能仍显示 `mode: off`。原因是 Node `SchedulerRuntime.liveNodeState()` 的 `rust-live` 返回对象没有透传 `health_mode` 和 `health_verdict`。
- 当前 dev `400f6ddc3`（v2.0.175）的 `liveNodeState` 仍无这两个字段。Gemini 路由 `src/lib/gemini/routes.mjs:1619` 读 `liveNode?.health_mode ?? null`，前端 `web/src/features/vm/health-status-badges.tsx:333` 用 `vm.health_mode || 'off'`，所以 null 显示为 off。
- [#3944](https://github.com/dofastted/vm2api/pull/3944) 仍 open、未合并，head `8d5632b3f`，作者 dofastted。改动是 `scheduler-runtime.mjs` 增加两行透传，外加回归测试。与当前 dev 的 merge-tree 无冲突，且该提交不在 dev 上。
- CI：backend 失败，日志末尾为 `1/14 isolated test file(s) failed: test/unit/gemini-panel-vm-align.test.mjs`；`ci` 汇总因 backend 失败而失败。
- 本地复跑（无 PG18，`npm ci --ignore-scripts`）：PR 分支 4 条中 3 条通过，新增用例「liveNodeState preserves health_mode and health_verdict」通过；失败的是第 1 条，报 `database not opened — call await openDatabaseAsync(...) first`。同一文件在 dev `400f6ddc3` 上 3 条中同样只有第 1 条失败，报错相同。与 PR 正文所说的预存失败一致。CI 日志本身没有给出断言文本，因此「CI 失败就是这条预存用例」是本地复现的推断，不是日志原文。
- 未合并、未交给代码 Bot。生产面板当前显示未在本轮核实。
