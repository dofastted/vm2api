# 槽位生命周期管理与清理（设计稿）

> 状态：§10 的 12 项规则已定。第 2~6 期（只读盘点、退役流水线、对账器、判定器与隔离、面板）已实现，实现细节以英文文档 `docs/slot-lifecycle.md` 为准；本稿保留设计动机和取舍。
> 范围：Claude / Codex 槽（`vms/<id>.json`）为主；Gemini 环境见 §9.1。
> 非目标：不改调度算法、号池分配、风控策略，不做搬槽，不写 `pool.reset_priority` 等调度配置。

## 0. 结论

1. **不是从零做。** 仓库里已有三块地基：
   - `dead_slot_reap`（`src/lib/vm/dead-slot-reaper.mjs`）：确认的终态死因 → 立即不可调度 + 持久化 `auto_stop` 倒计时（默认 3600s）→ leader 到期复核后排空并停机（不删槽）。这就是现成的「隔离」后半段。
   - `credential_lifecycle_events`（只追加、带幂等键、有查询接口 `GET /api/panel/credentials/lifecycles/events`）：状态变化直接写这张表，不改表结构。
   - `withSlotMaintenance` + `waitForSlotDrain`：维护 hold、hold 住 watchdog、等在途请求；旧的 DELETE 没用上。
2. **新增**：`vm.lifecycle` 字段（状态 + 证据 + 复核结果 + 退役进度和租约）、可续跑的退役执行器、对账器、凭据归档；以及「状态层」拦截（隔离/退役中的槽，任何路径都不能把调度开回来）。
3. 早先列出的 9 条已知问题，核实后 **4 条与代码不完全相符**（§1 表中标 ⚠），设计按代码事实走。
4. 关键取舍：立即隔离 + 7 分钟后**早复核**（误判的号不会停机 7 天）；退役有**租约、串行执行和熔断**；DELETE 在槽退出调度后即返回（忙槽 202，不再让调用方等到超时）；归档只留凭据包和记录，上限 2 GiB。

---

## 1. 核实后的现状

### 1.1 已知问题逐条核对

| # | 说法 | 代码事实 | 结论 |
|---|---|---|---|
| 1 | DELETE 不加锁、不排空、不归档、不通知、不记事件，吞错 | **有锁**：`withVmLock`（`panel-routes.mjs`），但它是进程内 Promise 锁（`vm-file.mjs`），**蓝绿两个进程之间不互斥**。**有事件**：`onCredentialEnded(status:'deleted')`、`auto_close_cancelled`。**不排空、不 hold watchdog、不归档、不通知**属实；teardown 之后的各步全部 `try {} catch {}`。 | ⚠ 部分属实 |
| 2 | 删槽后 `bound_vm_ids` 残留导致「已绑满」 | DELETE 会调 `proxyPool.unbindVm(id)`。残留只在：unbindVm 抛错被吞；或 PG 异步落库失败后进程重启（`proxy-pool.mjs`）。**另一个更常见的同症状原因**：集成方按 host:port 找回了一条同端口旧号留下的 `enabled=false/dead` 代理行。 | ⚠ 偶发，非必现 |
| 3 | `runtimeReservations` 泄漏，只能切颜色 | `runtimeReservations` 在每次 `start()` 的 finally 里释放（`crag-subscription.mjs`），**不会永久泄漏**。真实问题是**竞态**：DELETE 不 hold watchdog，watchdog 正在 `powerOnSlot` 的槽会在 `docker rm` 之后被重新拉起（孤儿容器），启动没结束前同槽号重推报 `crag_slot_start_busy`。另外 watchdog 的 `restarts/faultRetryAt/nodeProbeFailures` 和全局 `kernelFaults` 按 id 残留，同 id 重建的槽会继承旧故障状态。v2 订阅 destroy 失败会留下 `roster.json` 意图，阻塞其他槽的订阅操作（推断）。 | ⚠ 机制不同，症状属实 |
| 4 | Rust 把 `no_credential` 当硬原因锁死 | 属实：`node_state.rs` 的 `is_dataplane_hard_unschedulable_reason` 是**子串匹配**（auth/oauth/token/credential/401/revoked/invalid_grant/hard_fault）。解锁只有 `/internal/v1/admin/unrest` 或进程重启；JS 侧已有 `unrestVmNode`（`pool-scheduler.mjs`）。**不切颜色也能解**：对这类槽调一次 unrest 即可。 | 属实，有现成解法 |
| 5 | 代理判死后永不重测 | **自动判死的会重测**：`probeAll` 重测 `enabled=false && last_error` 的行，通过即恢复。**手动禁用的（无 `last_error`）不重测**，集成方停用的旧代理属于这类。 | ⚠ 只对手动禁用成立 |
| 6 | 批量调度开会放回吊销号；重新授权/推送清手动调度关 | 批量 = 前端循环调单槽 `POST /vms/:id/schedulable`，后端只用正则拦 `oauth_revoked/invalid_grant/…`，**拦不住** `organization_disabled`、`oauth_no_refresh`、`credential_refresh_failed`。Integration `PATCH` 用同样的正则。OAuth 重新导入**不清**手动调度关；**包推送会清**（`vm-package.mjs`，包里没带 `schedule_manual=true` 就 `applyScheduleOff(false)`）。 | 属实（推送那半） |
| 7 | 自动入池脚本指向作废池 | 不在本仓库，是宿主机脚本。本系统只在对账器里报告「池成员指向作废/空池」，不管这个脚本。 | 仓库外 |
| 8 | 推送失败的半成品槽 vm2api 侧没对账 | 属实：vm2api 只在建槽请求内部回滚，集成方失败后尽力删，错误被忽略。 | 属实 |
| 9 | 删槽靠人工 tar | 属实。另：已有 `GET /api/panel/vms/:id/package`（`exportVmPackage`）能导出**含凭据**的可移植 JSON（几 KB），可作凭据归档主体，不必每槽 tar 整个目录。 | 属实，有更轻的做法 |

### 1.2 核实中新发现的问题

| 问题 | 证据 | 影响 |
|---|---|---|
| **解绑后的出口 IP 会被自动分配给别的槽** | `allocateForVm` 只看 enabled/dead/绑定数，没有「退役 IP」概念 | **违反「出口 IP 永久占用」**。集成方推送时显式指定代理所以没撞上；面板手建槽走自动分配就会撞上 |
| PG 模式下删槽可能「复活」 | `vms` 行删除走异步队列（`vm-db-sync.mjs`）；启动 reconcile 见「行在文件无」会重建 `vms/<id>.json` | 删除没落库就重启 → 死号回来 |
| 删槽不清的表 | `scheduler_pool_members`（`removeNode` 无调用者）、`scheduler_node_penalties`、`scheduler_sticky_bindings`、`sticky_sessions`；`slot_identities` 只软删 | 孤儿行；同 id 重建继承旧惩罚/粘性 |
| Rust `self.nodes` 从不删除 | `engine.rs` 只增；删槽靠整份快照 `syncConfigNow`，失败只 `.catch(() => {})` | 同 id 重建继承旧运行时状态；同步失败时 Rust 继续调度已删节点 |
| `?force=1` 必然留远程孤儿 | `forgetNodeSlot` 只拆本地中继 | 节点上的容器和**凭据副本**留着 |
| 删槽不停 egress | DELETE 不调 `stopProxyEgress`；只有 `egress-maintenance sweep` 手动清 | egress 容器/网络残留 |
| 单次 401 / 一次 fatal refresh 即判死 | `oauth-credentials.mjs`、`routing-runtime.mjs` | 不满足「判死要有证据」；因为隔离可逆，用复核补上（§3） |
| `usage_unverified` 没有账号级信号 | 只有宿主许可证错误 `license_crag_host_usage_unverified`，映射为 kernel_busy | 不能作为判死输入，归「可恢复」 |
| 换代理会无条件清 Gemini 封号 | `gemini/routes.mjs` | Gemini 隔离也要和调度开关分开 |
| 凭据只在文件里 | `cli-home/.claude/credentials.json`；DB 只存元数据；远程节点 `vms/<id>/` 有副本 | 归档必须在删目录**之前**；远程副本要随运行时一起销毁 |
| 槽目录里**没有** conversations 数据库 | Gemini 的 conversations 在 Gemini 宿主侧 | 盘点范围里这一项对 Claude 槽不适用 |
| vm2api 删槽不通知任何人 | 无 webhook；集成方定期拉 `GET /api/panel/vms` 算槽健康 | 「通知」改为「把生命周期状态放进它们已在拉的接口」（§6） |

### 1.3 现有状态字段（新设计与之正交）

- 调度四态（`schedule-state.mjs`）：`on` / `off`（`schedule_off`，人工） / `unschedulable{reason}`（确定性故障，操作员动作才清） / `restricted`（`schedule_hold`、额度、冷却，自清）。
- `auto_stop{state: pending|completed|cancelled, reason, due_at, …}`：dead_slot_reap 的倒计时。
- `status`：running / stopped / dead / error / disabled（运行时）。

---

## 2. 状态机

新增 `vm.lifecycle`，**与调度开关正交**：调度开关表示「运营想不想用它」，lifecycle 表示「它还能不能用、资源还在不在」。没有 `lifecycle` 的槽就是普通 active 槽。

```
provisioning ──建好且凭据验证通过──▶ active ⇄ degraded（自愈中）
                                    │   ▲
                       终态死因证据 │   │ 早复核推翻 / 带新凭据的导入 / 人工恢复（先复核）
                                    ▼   │
                                 quarantined（退出调度；7 分钟后早复核；1 小时后停机；资源全保留）
                                    │ 人工退役；或自动退役（默认关，只对账号级死因）
                                    ▼
active / degraded ──退役──▶ retiring（流水线，每步落盘，带租约，可续跑；销毁前可撤销回 active）
                                    │ 全部步骤完成
                                    ▼
                                 archived（vms/ 下已无记录；只留归档包 + 事件）
                                    │ 保留期满
                                    ▼
                                 purged（归档包删除，只留事件表）
```

```jsonc
// vms/<id>.json
"lifecycle": {
  "state": "quarantined",
  "since": "…",
  "reason": "oauth_invalid_grant",          // 判定类别，见 §3
  "evidence": [                              // 只留最近几条，旧的进事件表
    { "at": "…", "source": "request_text|refresh|probe|rust", "code": "invalid_grant", "http": 400, "raw": "<截断，脱敏>" }
  ],
  "recheck": { "due_at": "…", "done_at": "…", "method": "refresh|probe|none", "result": "dead|alive|inconclusive", "death_level": "token|account" },
  "heal": { "action": "unrest", "attempts": 1, "last_at": "…", "last_result": "ok" },   // degraded 用
  "retire": {
    "run_id": "…", "step": "proxy", "done": ["lock","drain","archive","destroy_and_release"],
    "lease": { "owner": "<color>:<pid>", "until": "…" },   // §4.1，防蓝绿双跑
    "archive": { "dir": "…", "sha256": "…", "bytes": 1234, "missing": [] },
    "deferred_remote": null,
    "last_error": null, "attempts": 0
  },
  "manual": { "by": "<operator>", "at": "…", "note": "…" }   // 人工动作留痕
}
```

规则：

- **provisioning**：建槽到首次凭据验证通过。超时仍未通过 → 对账器报「半成品槽」（问题 8），不自动删。（设计中，当前实现尚未写入此状态。）
- **active ⇄ degraded**：由判定器写；degraded 时调度态照旧由现有 `restricted`/`schedule_hold` 表达，lifecycle 只记录「在自愈、试了几次」。
- **quarantined**：
  - 写入时同时写 `unschedulable{reason}`（复用现有不可调度）+ 武装 `auto_stop`（复用 dead_slot_reap，1 小时后停机释放 CPU/内存）+ 排一次早复核（§3）。**不删任何东西**。停机**不释放 CRAG 席位**（只有 destroy 走 `teardown` 时才同步 roster）。
  - **隔离不被调度开关覆盖，拦截做在状态层**：`lifecycle.state ∈ {quarantined, retiring}` 时，`schedule-state.mjs` 的 `applyScheduleOff(false)`、`applyClearUnschedulable` 保留不可调度，于是批量调度开、包推送、后台刷新恢复、代理恢复级联都开不回来；单槽调度开和 Integration `PATCH schedulable=true` 返回 409 `slot_quarantined`。离开隔离只有三条路：早复核推翻、操作员带新凭据的导入（OAuth 导入或带凭据的包）、§6 的「恢复」接口（先复核）。这同时修掉问题 6。
  - 隔离中的槽**允许** start（重新授权后要拉起来）。
  - **不改 owner**：owner、来源方标签、代理绑定都留着。
- **retiring**：见 §4。销毁步骤开始前可以撤销回 active；销毁后不可逆（要回来就重推一个新槽）。退役中的槽，`/api/panel/vms/:id/…` 下除 DELETE、retire、cancel 外的所有非 GET 请求（start / restart / reset / 装内核 / 改调度…）一律 409 `slot_retiring`。原因：集成方建槽撞 409 会直接调 start，不拦就会把正在拆的槽拉起来。
- **archived**：`vms/<id>.json` 移走，记录写入归档目录；`GET /api/panel/vms` 默认不再列出，`?include=archived` 额外返回最近 7 天归档的槽，`GET /api/panel/lifecycle/archived` 可查全部。
- **purged**：只删归档包；事件表永不删。

每次状态变化写一条 `credential_lifecycle_events`：`event_type = lifecycle_<new_state>`，`meta = {from, to, reason, evidence, recheck, actor}`，`idempotency_key = lifecycle:<id>:<to>:<since>`。

---

## 3. 判定（判死要有证据）

判定器是**纯函数**：输入现有信号（`unschedulable.reason`、`claude.refresh_error`、`auto_stop`、Rust 节点 reason、`last_probe`、额度、代理状态、kernel 健康），输出 `{class, reason, evidence, action}`。只在 leader 上每分钟跑一轮，覆盖 Claude 和 Codex 槽。

### 3.1 分类

| 类别 | 信号 | 进入 | 自愈动作 |
|---|---|---|---|
| **不可恢复** | `oauth_revoked`、`oauth_invalid_grant`、`oauth_no_refresh`、`organization_disabled`（`TERMINAL_DEATH_REASONS`） | **立即** quarantined + 7 分钟后早复核 | 无 |
| **可恢复：控制面锁死** | Rust 报 `auth_dead`，而 JS 侧记录没有不可调度、没有调度关、凭据未过期 | degraded | 调 `unrestVmNode`；每天最多 6 次；**unrest 后 2 分钟内又被锁**就停止自愈、列给人看 |
| **可恢复：代理** | 代理 hold 或受限 | degraded | 现有循环处理（自动判死的由 probeAll 重测）；手动禁用的只报告（可能是集成方有意停的） |
| **可恢复：内核/运行时** | 运行时类不可调度、Rust kernel fault（含 `usage_unverified`） | degraded | 交给现有 kernel-watchdog |
| **额度** | 额度或限速导致的受限 | 保持 active（restricted 本来就自清） | 无 |
| **额度长期用尽** | 同上，超过 8 天未清 | degraded（`quota_long`）+ 报人，**不算死**、不自动隔离 | — |
| **刷新持续失败**（`refresh_failing`） | Claude 槽的 `refresh_error` 非临时性错误持续超过 1 小时，且凭据已过期或 Rust 报 `auth_dead` / `permanent_ban` | degraded，**计入熔断** | 控制面强制 refresh 复核，每槽每 6 小时最多一次：成功 → 清掉 `refresh_error`、回 active；仅本轮唯一一次带守卫的发送被拒 invalid_grant → 刷新路径停调度，下一轮按不可恢复隔离（`death_level=token`）；其他结果保持列出并带上游状态码 |
| **开着但用不了**（`unavailable`） | 调度开关开着、上面各类都不成立，但调度器不用它（`unschedulable` / hold / Rust `availability_state=unavailable`） | 不动，只列出并记从何时起不可用 | 无 |
| **未知 / 无凭据** | 其他不可调度原因（如 `legacy_unknown`、单次 `credential_refresh_failed`、`no_credential`） | 保持现状，列出 | 无 |

### 3.2 早复核与退役前复核

隔离照旧**立即**做（避免死号多接请求），但隔离 7 分钟后（早于 1 小时停机）做一次**早复核**；自动退役前再做一次复核。方法按死因选：

| 死因 | 复核方法 | 结论 |
|---|---|---|
| Claude 槽的 `oauth_invalid_grant` / `oauth_revoked`，由请求路径文本匹配判出 | 强制 refresh 一次（控制面执行，不要求槽在跑） | 成功 → `alive`，解除隔离并恢复调度，记一次误判；refresh 被拒且是本轮唯一一次带守卫的发送 → `death_level=token`；否则 `inconclusive` |
| 同上，但由 refresh 本身返回，且落盘的 `claude.refresh_error_detail.exclusive=true`（上游 invalid_grant / invalid_refresh_token，本轮只发了一次且有尝试日志守卫） | 不再拿同一个 RT 重试 | 直接 `death_level=token` |
| 由 refresh 返回，但不能证明是唯一一次发送（多次发送、旧 worker 无守卫、码不是上游原码） | 7 分钟后强制 refresh 复核 | 同第一行 |
| 其他（`organization_disabled`、`oauth_no_refresh` 等） | 探测（refresh 可能照样成功，不能证明组织禁用已解除） | 探测通过 → `alive`；仍报同一原因 → `organization_disabled` 记 `death_level=account`，其余记 `token` |
| 结果不确定 | — | `inconclusive`，之后每天再查一次 |

- 每次刷新失败都把上游状态码、错误码、原文（≤300 字）和是否唯一发送写到 `claude.refresh_error_detail`，失败起始时间跨次保留，刷新成功即删除。旧 worker 只回 `refresh_failed` 时，控制面从尝试事件里取回上游码（worker 侧保留原码需要发版，发版前靠控制面兜底）。
- `death_level=token` 只说明这条 RT 失效，号本身可能还好（RT 轮换竞态也会报 invalid_grant）。**token 级等重新授权，不自动退役。**
- 复核结果写 `lifecycle.recheck` 和事件；误判计数（早复核推翻次数 / 总复核次数）上面板，作为是否开自动退役的依据。
- 隔离期凭据保活：刷新监控会跳过已停机的槽，误判又没被早复核推翻的号停久了 RT 可能真的过期。所以对 `inconclusive` 的槽每天再查一次；已确认 token 级或账号级死亡的不做（拿同一失效 RT 反复刷没意义，还可能触发风控）。

### 3.3 熔断

判死靠文本/子串匹配，一次上游或代理异常就可能成片误判（生产中出现过多号同时出事）。**1 小时内新隔离数 > max(5, 槽数 × 10%)** 即熔断：dead_slot_reap 不停机、对账器不修复、不自动退役，只保留「退出调度」，报人；人工解除。判定器首次运行前就已存在的死号按 `migrated: true` 隔离，不计入熔断；首次运行时间记在 `judge-state.json`，蓝绿切换不会把切换间隙里新死的号当成迁移。

- 熔断按**槽**计：同一个槽一小时内反复进出只算一次。
- 一个槽一天内两次被复核放出又判死（`review: flapping`），保持隔离、停止自动处理，列给人看。
- 每轮最多做 10 次复核 / 刷新复核，其余排到下一轮（迁移时会一下到期很多）。
- 每处理一个槽前都检查 leader；交接中途失去 leader 的一轮不写任何状态。人工复位熔断时正在跑的那一轮不会把复位覆盖回去。

---

## 4. 退役流水线

### 4.1 入口、执行者与租约

- 入口：`POST /api/panel/vms/:id/retire` 和 `DELETE /api/panel/vms/:id`（URL 不变，内部改走流水线）。都支持 `force=1`（节点不可达）和 `skip_drain=1`。重复调用接上同一次 run（幂等，客户端断开不中止），只能加、不能去掉 `force`/`skip_drain`。
- 执行器只在 **leader** 上跑，每 15 秒一轮，**一次只退一个槽**（同时保证同一宿主的 CRAG roster 变更串行）。等在途请求的槽立即返回，不挡其他槽。同一槽失败 50 次后留给人处理（`lifecycle_retire_stalled` 事件）。
- **租约防蓝绿双跑**：`stopLeaderJobs()` 只清定时器、不等在途任务，旧颜色可能还在某一步里，新 leader 又从同一步续跑。所以 run 取 `retire.lease = {owner, until}`（120 秒）并定时续租；租约被另一个活着的 owner 持有 → 返回 `retire_lease_held` 不动；过期可接管；丢了租约的 run 在下一步前停下。交接（`stop()`）后不再开始新步骤。
- **不被别处拉起**：watchdog 的 hold 是内存 Map，切颜色就没了。所以改为读持久化的 `lifecycle.state === 'retiring'`：kernel watchdog、启动复活、凭据刷新监控、批量内核同步、重建槽都认它，不论哪个进程在跑。只被 auto_stop 停机的槽不算 hold，重新授权后可以再启动。

### 4.2 步骤（每步幂等；成功后把步骤名追加到 `done[]` 并落盘，再进下一步）

| # | 步骤 | 做什么 | 失败时 |
|---|---|---|---|
| 1 | `lock` | 加维护调度 hold、watchdog hold（`retiring` 在记录 run 时已写入） | 重试 |
| 2 | `drain` | 检查在途请求，不阻塞等待；每轮再看，超过 `drain_timeout_sec`（默认 120）照常往下走 | 不算失败：本轮返回，下一轮再来 |
| 3 | `archive` | 导出凭据包（`exportVmPackage`）写盘，读回比对 sha256；槽里已经没有、但恢复需要的东西（死号被清掉的 token、没有指纹的指纹目录）记进 `missing`，不阻塞 | **停住，绝不往下走** |
| 4 | `destroy_and_release` | 销毁运行时（CRAG 槽在同一调用里释放宿主席位：destroy 与释放在同一把锁里，分不开）；`force` 且节点不可达时只清本地状态、记 `deferred_remote`；清 watchdog 的 per-id 状态和 hold | 重试；节点恢复可达时自动去掉 `force`，下次走正常销毁。遇到 roster 意图卡住（会挡住这台宿主上所有槽的 CRAG 操作）→ 停下报人 |
| 5 | `proxy` | 解绑；在出口上记下账号（§4.4）；**等 PG 写入确认**；出口无人使用时停 egress | 重试 |
| 6 | `records` | 去掉来源方标签、测试计划、活动指针；`slot_identities` 标记 inactive；发凭据结束事件；写最终 `record.json`；**先删槽文件，再**在同一事务里删 `vms` 行和该槽所有调度/运行时行并确认；同步调度快照后再删一次行 | 重试；删不掉的行交给 DB 镜像自己的重试，并在事件里报告 |

- `archive` 之前不动任何资源；`archive` 之后不会丢号（凭据已在归档里）。
- 先删文件再删行：每次写 `vms/<id>.json` 都会镜像进 `vms` 行。文件没了就没有东西能把行写回；若进程在两者之间死掉，启动时从行重建文件，run 接着做完。
- 删行逻辑放在 `removeVmFromDb`，所有删槽路径都带走 `vm_pool_members`、`account_runtime`、`sticky_sessions`、`scheduler_node_penalties`、`scheduler_sticky_bindings`、`scheduler_pool_members`（成员变化时递增池的 `config_version`）。`accounts`（用量历史）保留。
- Rust 侧没有删除节点的接口（`engine.rs` 只增），先靠「快照同步成功确认 + unrest」兜底。

### 4.3 DELETE 兼容行为

调用方现状：

| 调用方 | 超时 | 对非 404 错误 |
|---|---|---|
| AFO 回滚 / 释放槽 | 15s | 记日志、每分钟重试；只有 404 算删掉 |
| AFO 用户删号 | 120s | 先调度关再 DELETE；失败则本地标「移除没完成」，用户要再点一次 |
| 集成方推送失败回滚 | 180s | 只删**没导入凭据**的槽；DELETE 抛错则后面「删本次新建的代理」不执行 |

响应：

| 情况 | 响应 |
|---|---|
| 槽空闲，全部步骤成功 | 200 `{deleted: id, …}`（与原来相同；归档有缺项时带 `archive_missing`） |
| 有在途请求 | 202 `{deleted: id, retiring: true, retire}`，排空后执行器做完 |
| 归档失败 | 409 `archive_failed`；修好前重复 DELETE 都是这个结果（不让调用方以为已删） |
| 后面某步失败（如节点不可达） | 该步自己的状态码（如 409 `node_not_ready`）；槽保持退出调度，执行器重试，`force=1` 作用于同一次 run |
| 已做完 | 404 |

理由：从第一次响应起这个槽就不接新请求，「同一号不能同时在两个槽服务」已满足，调用方可以把 200 和 202 都当作完成；后面由 vm2api 自己保证做完（leader 执行器 + 对账器）。集成方回滚只删无凭据的槽（无在途请求），走同步路径，不受影响。

撤销：`POST /api/panel/vms/:id/retire/cancel` 把槽恢复为普通 active 槽（去掉 lifecycle，释放维护和 watchdog hold，已写的 `record.json` 标 `cancelled`）。`destroy_and_release` 已执行、或归档已写且有 run 持有租约（可能正在销毁）时返回 409 `retire_not_cancellable`。

### 4.4 退役出口（`proxies.retired_for`）

`proxies` 加一列 `retired_for`（TEXT，JSON；只加列，可蓝绿），按账号记多条：`[{provider, email, account_uuid?, slot_id, at}]`。

- `allocateForVm` 不会自动分配带记录的出口（「出口 IP 永久占用」）；
- 照常探测和恢复，不论有没有绑定，保证状态是真的；
- 从没登录过的槽（无 email、无 account uuid，例如建完马上回滚）不记，出口留给下一次推送；
- 显式绑定（调用方指定代理 id）照常可用，例如把同一个号绑回去。

### 4.5 其他删资源路径

`POST /vms/:id/reset` 只补「拒绝 retiring」；Gemini 的删除见 §9.1。

---

## 5. 对账器

leader 每 5 分钟跑一次只读盘点（成为 leader 后 1 分钟首跑），输出孤儿清单。修复按类别单独开关，**默认全部只报告**。扫描计数存在数据目录，蓝绿两色接着同一份计数；某项检查本轮没跑成，保留上一轮的条目。新发现的孤儿写 `reconcile_orphan` 事件（每轮最多 50 条）。

| 检查项 | 判定 | 自动修复 |
|---|---|---|
| A1 代理绑定指向不存在的槽 | 代理的绑定 id 不在槽列表且不在 retiring | 可开：从绑定里去掉（带 `retired_for` 的出口仍不进分配） |
| A2 egress 残留 | 本机无人绑定的出口仍在跑 egress | 可开：停 egress（修复时再读一次） |
| A2_full 已删代理的残留 | network、rundir、容器、iptables、bridge 五类，复用 `egress-residue` | 可开 |
| A3 已解绑但无 `retired_for` 的历史代理 | 曾绑定过但无记录 | 只报告，人工补记 |
| B1 本机/远程容器没有对应槽 | 带集群/槽标签的容器，id 不在槽列表 | 只报告（容器里可能有凭据） |
| B2 槽记录在，容器/KVM 不在且不是 stopped | — | 只报告（watchdog 本职） |
| B3 `vms/<id>/` 目录与 `<id>.json` 不成对 | — | 只报告 |
| B4 `force` 退役留下的 `deferred_remote` | 节点恢复可达 | 可开：按归档记录销毁远程副本 |
| C1 CRAG `deleted-slots.json` / `roster.json` 意图指向不存在的槽或长时间未清 | — | 只报告，**一发现立即报人**（会挡住整台宿主） |
| C2 watchdog / `kernelFaults` 持有不存在的槽 | — | 可开：`watchdog.forget(id)` |
| D1 池成员 / penalties / sticky 等行指向不存在的槽 | — | 可开：`removeVmFromDb(id)` 后同步一次调度；`accounts`、`slot_identities` 和 `vms` 行仍在的（E1）只报告 |
| D2 池成员指向作废或空池 | — | 只报告（调度配置不归本系统） |
| D3 测试计划 / 活动指针指向不存在的槽 | — | 可开；来源方标签和 Gemini 偏好只报告 |
| E1 DB `vms` 行在、文件不在（复活风险） | — | 只报告 |
| E2 Rust 节点存在、JS 无此槽 | — | 只报告；等 Rust 调度器提供 forget-node 接口 |
| F1 半成品槽 | `no_credential` 过久 / 无代理 | 只报告 |
| F2 「占位但永远不可用」 | quarantined 过久未处理、retiring 卡住、未知原因不可调度过久 | 只报告（死号清单） |
| F3 停机槽仍有 egress 在跑 | — | 只报告 |
| F4 Gemini 换代理后又被清封 | 换代理无条件清封 | 只报告 |
| G1 节点旧镜像 | 镜像 tag 不被任何槽/当前内核引用 | 只报告 |
| H1 归档超上限 / 超保留期 | §7 | 可开：按策略轮转（执行器每小时也会做） |

**自动修复的通用前提**：开关打开；同一孤儿**连续两次扫描（间隔 ≥ 10 分钟）**都判成孤儿；修复时再读一次，槽仍不存在；本轮扫描读到了槽列表、且槽数不低于上一轮的 80%；按风险限量：只动本机文件或进程内状态的类（A2、A2_full、C2、H1）每轮最多 100 个、每小时 1000 个，动出口、数据库行或远程槽的类（A1、B4、D1、D3）每轮 10 个、每小时 60 个。某类因每轮上限还压着已确认的积压时，立刻再扫一轮接着修，直到清完、达到小时上限或连续 30 轮；每轮都重新扫描、逐项再核对，快速连扫不会让任何条目提前确认。面板「清完已确认」走同一个过程。理由：集成方先导入代理、再建槽带 proxy_id，对账器可能在槽文件写盘前扫到这条绑定；整批读失败时不能把所有槽当孤儿。

开启方式：每类**至少看到 3 例真实孤儿、人工确认都判对**再开。

---

## 6. 接口与面板

### 6.1 新增接口（`/api/panel` 下，仅管理员；写操作支持 dry run）

| 方法 | 路径 | 作用 |
|---|---|---|
| GET | `/lifecycle/slots?state=&class=&on_unavailable=1` | 所有槽的状态、类别、「调度开关」与「当前可用」（原因、从何时起）、计数（含 `on_but_unavailable`）和判定统计；`on_unavailable=1` 只列开着但用不了的 |
| GET | `/lifecycle/slots/:id` | 单槽详情和证据 |
| POST | `/lifecycle/slots/:id/quarantine` | 人工隔离（`{note}`） |
| POST | `/lifecycle/slots/:id/restore` | 隔离 → active：先复核，失败 409 `recheck_failed` |
| POST | `/lifecycle/slots/:id/retire` | 与 DELETE 同一条流水线 |
| POST | `/lifecycle/retire` | 批量退役（`{ids, dry_run}`，默认 dry run） |
| GET | `/lifecycle/archived` | 归档记录与占用 |
| GET | `/lifecycle/reconcile[?run=1]` | 最近一次对账报告 / 立即跑一次 |
| POST | `/lifecycle/reconcile/fix` | 按类别修复（`{classes, dry_run}`，默认 dry run；只修已确认的条目） |
| POST | `/lifecycle/breaker/reset` | 人工解除熔断 |
| POST | `/lifecycle/judge/run` | 立即开始一轮判定（返回 202，结果看统计） |
| POST | `/vms/:id/retire/cancel` | 撤销退役（§4.3） |

### 6.2 兼容改动

- `GET /api/panel/vms` 每项多一个 `lifecycle` 视图（状态、步骤、已完成步骤、尝试次数、最近错误码、归档缺项，只加字段），已在轮询这个列表的集成方能看到槽在退役；`?include=archived` 额外返回最近 7 天归档的槽。
- 集成方兼容：它按 `refresh_error / unschedulable_reason` 判掉线，隔离槽会显示「掉线」并可走重新授权（`POST /vms/import`）；archived 后显示缺失，走重推。集成方不需要改代码。
- AFO 需要配合改一处：清除限制时，若调度开接口报错而本地已是受限状态，旧逻辑仍会改成「在接单」，隔离上线后会与 vm2api 实际状态不一致。改为收到 409 `slot_quarantined` 时保持受限并提示「凭据失效，请重新授权」。
- Integration API 同样加字段；`PATCH schedulable=true` 对隔离中的槽返回 409 `slot_quarantined`。槽摘要另给 `availability_state` 和 `unavailable_reasons`：`schedulable` 是调度开关，`availability_state` 是当前能不能用，两者分开。

### 6.3 面板页面

「槽位生命周期」页：状态计数 +「开着但用不了」计数（点开即过滤）+ 熔断状态 → 列表（状态、类别、调度开关、当前可用、原因）→ 详情抽屉（证据、复核、自愈，隔离 / 恢复 / 退役按钮）；另有归档列表和对账报告（每类一个修复按钮）。

---

## 7. 归档

- **位置**：控制面数据目录下 `archive/slots/<YYYYMMDD>/<id>-<retired_ms>/`，蓝绿两色共享数据目录。目录 `0700`，文件 `0600`。
- **内容**：
  - `credential.pkg.json`：`exportVmPackage` 的输出（凭据、指纹、machine profile、computer files、代理认证），与面板导出同样的内容。几 KB 到几十 KB，恢复账号只需要它。写完读回比对 sha256。
  - `missing`：恢复需要、但槽里已经没有的东西，记下来不阻塞。
  - `record.json`：去 token 的槽记录、去密码的代理快照、来源方标签、sha256、`missing`、最终状态（`archived` 或 `cancelled`）。
  - **不打包槽目录**：`cli-home` 里可能有 CLI 会话记录（客户内容），久留有隐私风险又占盘；凭据包已够恢复。不留 KVM 盘（可由镜像重建，指纹已在包里）。
- **不加密**：不引入密钥管理；凭据包与面板导出同样是明文，靠文件权限保护。
- **保留**：每份归档（包和记录一起）保留 180 天，超过 2 GiB 时从最老的删起。

---

## 8. 配置项

放在 `settings.slot_lifecycle`（不进 `routing.*`，避免与调度配置混在一起），每次使用时读取：

- `drain_timeout_sec`（默认 120）；
- `reconcile.enabled`（默认开；只读扫描）；
- `reconcile.autofix.{A1,A2,A2_full,B4,C2,D1,D3,H1}`（默认全关）；
- `judge.enabled`（默认开）、`judge.auto_retire`（`off` | `account_level`，默认 off）、`judge.quarantine_grace_days`（默认 7）。

其余为常量：租约 120 秒、执行器 15 秒一轮、50 次失败停下、早复核 7 分钟、熔断阈值、归档保留与上限、对账节奏。

与现有 `routing.dead_slot_reap.{enabled, delay_sec}` 的关系：保留原键，dead_slot_reap 继续负责「隔离后多久停机」。

---

## 9. 迁移与分期

### 9.1 Gemini

Gemini 环境的存储（`gemini_slot_prefs`）、删除（Gemini 宿主）、代理都是另一套。盘点和对账覆盖 Gemini（只读，含 F4）；状态机和退役流水线先做 Claude/Codex，Gemini 单独一期（下一期）。

### 9.2 上线迁移

1. 无需配置。
2. 唯一的表变更是 `proxies` 加列 `retired_for`（只加不改，可蓝绿）。
3. 现有槽不需要迁移：没有 `lifecycle` 即 active。判定器首次运行时把已带终态死因的槽隔离并标 `migrated: true`，不计入熔断；`since` 取隔离时刻，避免宽限期当场「已到期」、一打开自动退役就批量删历史槽。

### 9.3 分期

| 期 | 内容 | 验证 |
|---|---|---|
| 2 | 只读盘点：`scripts/slot-inventory.mjs`，覆盖 §5 全部检查项 + 死号清单；统计槽目录各子目录大小、停机槽 egress 数 | 生产跑一次，清单人工核对 |
| 3 | 退役流水线替换 DELETE（租约、串行、`retired_for`、归档、撤销） | 拿一个死号走完全程；模拟远程不可达、中途杀进程、蓝绿切换中途 |
| 4 | 对账器定时 + 逐类自动修复 | 按 §5「每类 3 例」开 |
| 5 | 判定器 + 早复核 + 熔断 + 状态层隔离 + auth_dead 自愈；AFO 配合改动 | 制造 auth_dead 看 unrest 自愈；测「隔离停机后重新授权，不手动 start 能否恢复接单」 |
| 6 | 面板页面与接口 | — |
| 下一期 | Gemini 环境；E2 等 Rust 调度器提供 forget-node 接口 | — |

---

## 10. 已定规则

| # | 事项 | 规则 |
|---|---|---|
| 1 | 隔离后的宽限期 | **7 天**，前提是有早复核；停机后只多占一个 CRAG 席位、少量磁盘和一个 egress 网络 |
| 2 | 自动退役 | **默认关**。开启依据：早复核累计足够多且推翻率为 0。开也**只对账号级死因**（`organization_disabled` 探测确认）自动退役，且需宽限期满、退役前复核仍判死、每小时最多 6 个、熔断中不做；token 级（`invalid_grant` / `oauth_no_refresh`）一直人工确认或等重新授权 |
| 3 | 归档 | **只留凭据包 + record.json**，不打包槽目录、不留 KVM 盘；控制面本机；不加密，文件 0600、目录 0700，写完读回校验；180 天、上限 2 GiB |
| 4 | 对账器自动修复 | 默认全关；每类看到 3 例且人工判对再开；所有修复要两次扫描确认；**E2 等 Rust forget-node 接口** |
| 5 | 额度长期用尽 | **不算死**，degraded + 报人 |
| 6 | Gemini | 单独一期；盘点/对账先覆盖，F4 单列换代理清封 |
| 7 | 隔离/退役拒绝调度开 | **拒绝，拦截下沉到状态层**；退役中再拒绝 start/reset/装内核等（`slot_retiring`），隔离中允许 start；AFO 配合改 |
| 8 | 退役出口 | 加 `retired_for`，按账号记多条；不自动分配；照常探测恢复；同账号可显式绑回；没登录过的槽不记 |
| 9 | DELETE 兼容 | 空闲槽同步 200；忙槽 202 `retiring:true` 后台续跑；完成后 404；409 只给真失败（归档失败、步骤失败、权限、熔断） |
| 10 | 复核时机 | **立即隔离 + 7 分钟早复核 + 自动退役前复核**，按死因选 refresh 或探测 |
| 11 | 熔断阈值 | 1 小时内新隔离 > max(5, 槽数 10%) 即暂停自动停机/退役/修复，人工解除 |
| 12 | `proxies` 表加列 | 加 `retired_for`（只加列，可蓝绿） |

---

## 11. 风险

| 风险 | 缓解 |
|---|---|
| 判定器误隔离可用号 | 隔离不删东西且可恢复；早复核把误判的不可调度时间压到约 7 分钟；自动退役前再复核；误判数上面板；熔断防成片误判 |
| 归档失败后继续删（丢号） | `archive` 校验通过前流水线不前进 |
| 蓝绿切换中途双跑 | leader-only + 租约；「不被拉起」从持久化状态推出 |
| CRAG roster 意图卡住挡住整台宿主 | 执行器串行；遇到即停下报人；对账器 C1 立即报 |
| 隔离期 RT 过期 | 早复核 + 对 inconclusive 槽每天复查 |
| auth_dead 自愈来回打转 | 只在 JS 侧干净时 unrest；2 分钟内复锁即停止并报人；每天上限 6 次 |
| 历史死号当场到期 | 迁移来的隔离 `since` 取隔离时刻；自动退役默认关 |
| 隔离改变集成方/AFO 行为 | 集成方已核对兼容；AFO 配合改；`GET /vms` 只加字段 |
| 对账器自动修复误伤（含与建槽抢跑） | 默认只报告；两次扫描确认；修复时重读；扫描数量骤降时不修；每类按例数开 |
| 归档里有明文凭据 | 文件 0600、目录 0700；`record.json` 去 token、去代理密码；不打包 cli-home |
| Rust 侧缺 forget-node 接口 | 先用「同步成功确认 + unrest」兜底，E2 只报告 |

---

## 12. 设计评审采纳的要点

- 判死只靠文本/子串匹配不够：加早复核、按死因选复核方法、熔断；`invalid_grant` 只证明 RT 失效，不自动退役。
- 停机不释放 CRAG 席位；CRAG destroy 与释放席位在同一把锁里，合并为一步并串行执行。
- 退役步骤在蓝绿切换时可能双跑：加租约；watchdog 的 hold 只在内存，改为从持久化状态推出。
- 只在路由层拦调度开不够（代理恢复级联、凭据恢复会绕过）：拦截下沉到状态层；退役中拒绝 start 等写操作。
- 探测恢复会把退役出口重新启用：`allocateForVm` 认 `retired_for`；同账号按 provider + email / account_uuid 比，不按 owner 比。
- DELETE 等 60 秒再 409 会让短超时的调用方误判失败：改为退出调度后即返回。
- 归档不打包槽目录（隐私与磁盘），上限 2 GiB。
- 对账器自动修复可能与建槽抢跑：两次扫描确认；E2 等 forget-node 接口。
- 迁移时历史死号的宽限期不能当场到期。
- 先删槽文件、再删 `vms` 行：反过来会被写回并在重启时复活。
