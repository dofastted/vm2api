# vm2-store：与 Node 不同之处（登记表）

用户 12-10 决定（plan.md §6.1）：Node 的缺陷可以在 Rust 版直接修正，每条在此登记。
「数据兼容」不在此列——表结构、账本、时间串、JSON 文本、`enc:v1` 都与 Node 逐字节相同。

**vm2api 并入（Wave 3.1）**：本 crate 不带迁移、不执行任何 DDL，全栈唯一迁移源是 `src/lib/db/pg/pg-migrations/001..037`（`gateway_store::migrations` 只做 checksum 校验）；也不自建连接池，`pool::Db` 直接借用 `gateway_store::GatewayStore` 的 `deadpool_postgres::Pool`。vm2d 的 `900_fork_vpssub2.sql`（把 `jev_usage_totals` 主键改成 `(period, phase)`）与 `901_fork_pool_prompt_inherit_global.sql` 已废弃，`jev_usage_totals` 保持 `(period)` 主键，`phase` 只写在 `jev_usage_events`（迁移 037）。

| # | 位置（Node 文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| 1 | `db/repos/policy-device-cooldowns-repo.mjs:120-267` recordViolation / startUpstreamCooldown | 读整行 → JS 改 `distinct_fingerprints` → 整行 upsert，无事务；靠单线程原子 | 同一设备的整个读改写在一个事务里，先取 `pg_advisory_xact_lock(hashtext('vm2store:policy_device_cooldowns'), hashtext(device_id))`；数组算法逐行照搬 | data.md 难点 1：多线程下会丢 strike（tests/concurrency_db.rs `cooldown_strikes_are_not_lost`） |
| 2 | 同上 `prune()` | `try { … } catch {}` 吞错 | 在事务里用 SAVEPOINT 包住，出错回滚到保存点、主写入继续 | PG 事务里语句出错会使整个事务失效，必须用保存点才能保持「尽力而为」 |
| 3 | `db/repos/refusal-device-blocks-repo.mjs:122-202` recordViolation / block | `BEGIN IMMEDIATE`（PG 上就是普通 BEGIN），事务内先读再判断再写；`block()` 无事务 | 两者都在事务内先取全局咨询锁 `(hashtext('vm2store:refusal_device_blocks'), 0)` 再读写 | READ COMMITTED 下两个并发违规都会看到「无封禁」并各建一份；封禁写入很少，单一串行点最简单（concurrency 测试：12 路并发只建 1 个设备行、`block` 只有 1 个 created） |
| 4 | `db/repos/jev-usage-repo.mjs:44-58` record | 主线程同步事务 5 次往返（BEGIN + INSERT + 2×UPSERT + COMMIT） | 1 条语句：数据修改 CTE 插事件 + 一次 `INSERT … VALUES (all),(day) ON CONFLICT DO UPDATE SET x = t.x + excluded.x` | 结果与 Node 相同（黄金样例 totals 逐行一致），往返从 5 次降到 1 次；行锁加法不丢计数 |
| 5 | `db/repos/usage-logs-repo.mjs:674` mergeToolContinuation（父行已出队时） | 读 debug 行 → JS 追加 → 写回，无锁；不同通道并发会互相覆盖 | 同一事务内先取 `pg_advisory_xact_lock(hashtext('vm2store:tool_continuation'), hashtext(parent))` | data.md 难点 7（concurrency 测试：24 个续写全保留、duration 累加正确） |
| 6 | `admin/key-scope.mjs:324` defaultPoolPolicyLookup | 每个绑池请求同步查一次 `vm_pools.claude_client_policy`，无缓存 | 进程内缓存 15 s（`entity:pool:client_policy:<id>`），任何 vm_pools/成员/绑定写入立即失效（本地 + NOTIFY） | 热路径零往返；失效路由与 Node 的 `entity:pool:` 相同前缀 |
| 7 | `db/pg/pg-log-writer.mjs` 整数列 | 参数以文本发给 PG，超出 int4/int8 的值让整批失败，再逐行回退把那一行丢掉 | 发送前按列类型校验，越界行直接按「回退丢行」处理（计数 errors/dropped、回调 `fallback_row`），其余行照常批量写 | 结果行集合与 Node 相同（黄金样例含 poison 行），省掉一次失败批次和逐行回退 |
| 8 | `db/pg/pg-log-writer.mjs` 单进程 Map 队列 | 定时器 / microtask 驱动 | tokio 调度器 + Notify；批大小 256、200 ms、maxPending 20000、并发 2、保存点名、冲突子句、丢 debug 优先、`flush/close` 排空语义不变 | 多线程运行时下的等价实现 |
| 9 | `db/pg/config.mjs:115-119` 连接池拆分 | async 池 + sync worker 池（≤6） | 无同步池、无独立池：hot/log/write/heavy 只是调用点标签，全部借用 gateway-store 的单一连接池（`StoreConfig.pg_pool_max`），NOTIFY 监听由调用方传入 URL 单开一条 | vm2api 单连接池定案：不与 kin-gateway 抢 PG `max_connections` |
| 10 | `db/pg/migrations-runner.mjs` | 从磁盘目录读迁移 | 不迁移：迁移只由 Node `migrations-runner.mjs` 执行，Rust 侧由 gateway-store 启动时校验 001..037 checksum | 全栈唯一迁移源 |
| 11 | `db/repos/settings-repo.mjs:33` parseSettingRow | 列值为 NULL 时 `JSON.parse(null)` 得 `null`（视为找到） | 同样视为找到、值为 null | 与 Node 一致（列有 NOT NULL，实际不会出现），列在此处只为说明已核对 |
| 12 | `db/repos/refusal-session-blocks-repo.mjs:63` block | 调用方显式传 `reason: null` 时 Node 不用默认值，存 NULL | `reason: None` 一律用默认 `refusal` | Rust 无法区分「未传」与「传了 null」；fork 现有代码里没有任何地方调用 `RefusalSessionBlocksRepo.block`（只读/列表/删除，已 grep 核对），结果无差别 |
| 13 | TLS 连接 | node-postgres 支持 `sslmode=require/verify-*` | 复用 gateway-store 的 rustls 实现，同样支持；`require` 不校验证书（与 Node `rejectUnauthorized:false` 相同） | — |
| 14 | `db/repos/vm-pools-repo.mjs:565` pruneUnknownAsync | PG 路径删掉所有不在 known 里的成员，包括Gemini账号成员（`gemini-<24hex>`）；同步路径（vm-db-sync 实际调用的）会跳过它们 | 一律跳过 `gemini-<24hex>` 成员（SQL 里 `vm_id !~ '^gemini-[0-9a-f]{24}$'`），与同步路径和函数注释一致 | Node PG 路径的缺陷：会把Gemini分池的账号从池里删掉 |
| 15 | `db/repos/account-runtime-repo.mjs:464-683` upsert / markCooldown / updateWindow / clear*Cooldown / rollbackCooldown / clearExpired | 读合并状态 → JS 改 → 两张表写回，无锁 | 同一账号的整个读改写在一个事务里，先取 `pg_advisory_xact_lock(hashtext('vm2store:account_runtime'), hashtext(account_id))`，在锁内重读 | 多线程下并发冷却会互相覆盖（`tests/concurrency_f45_db.rs runtime_model_cooldowns_are_not_lost`：24 路并发 24 个模型冷却全保留） |
| 16 | `db/repos/scheduler-pools-repo.mjs:517` update | 先 `get` 再整行 UPDATE，无锁 | 同一事务 `SELECT … FOR UPDATE` 后再合并写回；`setMembers` / `setKeyBindings` / `forceRemove` / `bootstrap` 各自一个事务 | 并发改不同字段不再丢（`scheduler_pool_patches_do_not_overwrite_each_other`），`config_version` 每次 +1 |
| 17 | `db/repos/vm-pools-repo.mjs:212/408/492` insert/update/deleteIfUnused 的 `afterTx` | JS 回调拿 client，返回额外改的表 | `TxHook`：同一事务里的 async 回调，返回的表并入 `Committed` 的失效 | 等价接口；调度池双写（`syncVmPoolToSchedulerPoolPgTx`）由面板包实现为 hook |
| 18 | `pool/thinking-owner.mjs:458` record | 先把本进程认为的 owner 写进 L1，再异步 `INSERT … ON CONFLICT DO NOTHING` | 只清负缓存，不预写 L1；owner 以库里先写者为准，读回时才缓存 | 多实例 / 多线程下「先写者胜」：预写 L1 会让输掉竞争的一方在 10 分钟内认错 owner |
| 19 | `stats/credential-lifecycle-tracker.mjs:1690` flush | structural / deltas / events 三条独立语句（各自自动提交） | `LifecycleFlusher` 一个事务写三类；失败整体回滚并按 Node `restoreFailedBatch` 规则放回 | 避免「结构行写了、计数没写」的半批；行为与成功路径相同 |
| 20 | `pool/account-quota.mjs:497` `_applyQuotaBatchToPg` | 账号 / 窗口 / 分配 / 修剪四条语句各自自动提交 | `QuotaFlusher` 同样四条语句、同一连接顺序执行（不包事务，与 Node 相同的失败恢复：放回未覆盖的条目） | 计数列 `GREATEST` 保证不倒退，语义不变 |
| 21 | `db/repos/jev-usage-repo.mjs:44` record（逐次） | 每次审核 5 次往返 | 另提供 `JevUsageAccumulator`：内存累加，每秒一条语句（UNNEST 插事件 + 汇总后的加法 upsert）；`JevUsageRepo::record` 逐次路径保留 | totals 与逐次路径逐行相同（`jev_accumulator_matches_per_call_totals` 对比两个库） |
| 22 | `db/pg/pg-log-writer.mjs` 多通道 | 一个共享队列，2 路并发各自取批；同一请求的行可能分在两路并发写 | 队列按 request_id 哈希分成 `concurrency` 条 lane，每条 lane 同时只有一批在写；续写合并父行时只等父行所在 lane（`flush_request`，只等调用前已入队的行） | architecture §4.4「按父 request_id 固定通道」；`log_writer_lanes_keep_every_continuation`：16 个父行 × 6 个并发续写全保留 |
| 23 | `db/repos/redeem-codes-repo.mjs:144` redeemAsync | 事务外先查 code/用户，事务内乐观 `WHERE status='unused'` | 相同（乐观更新保证只记一次账） | 已核对等价，`redeem_code_credits_once` 并发验证 |
| 24 | 缓存失效 | 写库后由 `notifyPrimaryTablesMutated` 按表名路由 | 写方法返回 `Committed<T>`，失效 = 同一张路由表（`cache::table_prefixes`，与 Node `onDbTablesMutated` 黄金样例逐表一致），另加两个 Rust 独有缓存前缀 `entity:pool:client_policy:`、`risk:guards:` | architecture §5.7 |
| 25 | `db/repos/usage-logs-view.mjs:1480` listRiskEvents | 只在同步 PgSyncDb 路径可用（`json_valid`/`json_extract`/`instr` 靠 sql-compat 翻译；异步路径直接报 `function json_valid(text) does not exist`） | `risk_events` 过滤在 Rust 里直接写成 PG 语法（`pg_input_is_valid` / `#>>` / `strpos`），任何路径都能用 | 黄金样例对比的是 Node 同步路径的结果 |

## F4/F5 移植范围说明

- 不移植：Codex / 直连相关（`codex_slot_runtime`、`api_endpoint*`，Codex 槽在 vms 镜像里仍会去掉密钥，避免残留 vm.json 漏写密钥）；`crag_shop_orders`（商店订单，由 CRAG 包 S9 带乐观并发一起做）；`refusal_evidence_logs` 只读（日志视图的证据回退）；`usage_dashboard_*` 由聚合器包（报表）负责，本包只提供 `usage_logs` 视图查询。
- `UsageLogsView` 只移植了 `_listBatchPgAsync`（游标分页 + 读时错误分类 + 证据回退），面板的行整形（`toUsageLogRow`、显示名、在途日志合并）由面板包做。
- vms：回收站里的槽必须调 `VmsRepo::remove`（plan §6.2），否则回退到 Node 时会按 PG 行复活。
- `UsageLogsRepo.billingStatsAsync`（usage-logs-repo.mjs:2088，费用统计）**不在本 crate**：BILLING 包放在 vm2-panel `src/billing_stats.rs`，与 P4 的聚合器 / totals 同处——共用 heavy 池、P4 的 `PanelCache`（SWR `billing-stats` 命名空间，重定价时一起作废）、`read_rollup_state` 与 `pgrow` 行转换；本 crate 没有 SWR / dashboard 缓存。它只读 `usage_logs`、`usage_dashboard_hourly_accounts`、`account_lifetime_usage_archive`、`settings`、`schema_migrations`，不写库（Node 顺带的 NULL 价格回填不做，见 vm2d DIFFERENCES BILLING-02）。

## 拿不准、需要主会话定的

- **#3 的全局锁粒度**：设备封禁按「全表一把咨询锁」串行，量小没问题；若将来封禁写入变热，可改为按 principal 分片的锁（需同时覆盖会话主体与设备别名）。
- **panel_sessions 时间**：`created_at/updated_at` 用数据库 `NOW()`（与 Node 相同），不走注入时钟。
- **API Key 负缓存**：沿用 gateway-store 的负缓存（按裸 hash，30 s，4096 条）；Node 的「在途单飞」未移植（鉴权回源走 hot 池，单进程内并发回源可接受）。
- **account_runtime 的锁粒度**：每账号一把事务级咨询锁（Node 不认这把锁）。回退窗口内 Node 与 vm2d 不会同时写同一账号（只有 leader 跑），所以不冲突。
- **QuotaFlusher 未包事务**：与 Node 一致（四条语句各自提交）。如果主会话希望一批要么全写要么全不写，可改成事务，代价是失败时放回的量变大。
