# P1-T 借池竞争、未确认许可和 Docker 采样

**结论为保留候选，暂不作为性能基线。** 定向集成和 release 构建通过。WSL 预检未通过，短测和长流实际发送均为 0，完整调度 p95 / p99、实际出站、每批成功数、零重复授权与高压结算均无本轮样本。[119 次预检明细](p1-t-preflight.csv)保留原记录的毫秒时间戳，blocked 表示当次监测阻塞理由数，包括 Docker 首份样本未就绪。

接续 [P1-S 实测](p1-s.md)。本轮由 Claude Code Opus 5.6 High 施工，只用 Read / Edit 直接改文件。

**定向集成通过。** Claude Code 负责施工，Codex 复核并执行验收。两次调用共用一个会话，启动参数为 `--model auto/claude-opus-5-6[1m] --effort high`，用量表只有该模型。客户端提示自定义名未识别，回包标为 `group/auto-claude-opus-5-6`，无法从客户端核实后端权重。

未改动：连接池大小（每网关 4）、候补 64 和单批 32 的上限、键行锁和锁后快照判额度、同步提交、预留与意图两笔独立事务、日志与入账两笔独立事务、PG 和 Redis 的原超时值、300 秒续租、12,950 MiB 起测线。Docker 的单请求 2 秒限时改为整轮 3.9 秒，见第 3 节。

## 1. PG 借池、认证和结算

### 依据

S 组稳态 448 个满批中 317 次重新借池，约 168 / 360 网关秒花在借池上，每批 803.57 ms，目标不超过 768 ms。

读代码发现一条放大链路：

1. 结算提交后立即交出连接，随后 `refresh_api_keys_pg` 为读回密钥行再次排队借池。
2. 第二次排队期间一直持有 `post_commit_cache_lock` 和同键结算锁，本地未入账增量因此推迟清除。
3. 只要该键还有已移交的增量，认证就要走 PG 快照核对，又多一次借池。

### 改动

1. **结算用同一连接读回密钥行**（`auth/pg.rs`、`auth/billing.rs`）。
   - `BillingCheckout` 只在入账提交确认后才重新持有连接。提交失败或结果不明时连接不外传。
   - `refresh` 在该连接上读回已提交的键，然后交给同键等待者或归池，之后才做缓存的 Redis 往返。
   - 连接已断时只在新连接上重做读取，不重放账单。
   - `post_commit_cache_lock` 被占用时先交出连接再等锁，避免多个结算各占一个连接等同一把锁。
   - 读取仍在锁内，旧行不会覆盖新快照。
2. **每网关一个续批席位**（`request_quota/batch.rs` 的 `Residency`、`request_quota.rs`）。
   - 池有等待者时，持有席位的写入者可在同一连接上最多再续 3 批，然后必须归还连接和席位。
   - 没有席位的写入者沿用 S 的让出规则。
   - 池上限小于 3 时不启用。
   - 每批仍各有两笔同步提交。额度不足、提交未确认或任何错误都会结束续批。
3. **结算连接的转交顺序**。先给同键写入者，没有写入者时给同键认证快照。转交来的连接用一次后归池。

`gateway_dispatch::quota_continue` 增加 `resident` 字段，可区分席位续批和普通复用。

## 2. Redis 未确认的准入许可

### 依据

S 组 4 次准入未确认，回退时直接发了新许可，其中 2 个原令牌也写入了 AOF。

### 改动（`auth/admission.rs`、`auth/concurrency_rpm.rs`、`proxy/auth_quota.rs`）

1. 准入无确认结果时，先用原令牌向 Redis 查一次结果，上限为原 `command_timeout`。
2. 查询脚本在一步内二选一：
   - 原令牌已在全部范围内生效：沿用原令牌和它的 RPM 计数，不再发新许可。
   - 未完整生效：先从全部范围删除该令牌（包括只占一边、时间不一致或已过期的残留），再写入作废标记，保留 180 秒。返回 `-3` 只表示该令牌此刻不占位、以后也不会占位，不表示此前没有占过位。已扣的 RPM 不退。
3. 准入脚本在任何写入之前检查作废标记，迟到的原命令不会再计数或占位。因此只有 `-3` 之后才允许发新令牌。
4. 查询也失败时结果不明（`unknown`），**不再发第二个令牌**：
   - 沿用原令牌，按原有显式降级计本地 RPM，并在本地并发追踪器中占用键和用户两个范围。上限、续租和释放与原本地回退共用同一段代码。
   - 许可同时持有 Redis 租约。原命令迟到写入时，占位仍属于这个请求，随请求一起释放。续租不会新建占位。
   - 本地满额时按原规则每 25 ms 重试，最多 3 秒，仍满则退回本地 RPM 并返回原有的 429。两个范围要么都占，要么都不占。

准入脚本不会因超时重放。`gateway_dispatch::admission_resolved` 记录 `granted`、`voided` 或 `unknown` 和令牌摘要。

## 3. Docker 采样超时

### 依据

182 个容器时，每个请求单独限时 2 秒，超时后整轮作废并从头再来，因此连续 10 次缺测。

### 改动（`scripts/bench-20k/cli-replay-500/docker_guard.py`）

- 每轮共用 3.9 秒期限，4 个线程各用一个连接。周期 2 秒加期限 3.9 秒，低于原 6 秒有效期。
- 每轮先查全部独立容器，再查合成夹具。首次全扫中断后，下一轮从未查过的夹具继续。
- 消失的容器用一次新的列表核对，区分正常退出和接口不可用。
- 失败行记录阶段、错误类型、失败数和耗时。
- **缺测仍判为 `docker_unobserved`。** 部分扫描可以证明有编译在运行，不能证明没有。6 秒有效期未放宽。

## 测试

以下用例均已运行并通过。WSL 使用 Rust 1.98.0、PostgreSQL 18.7 和独立 Redis。定向测试以 test profile 离线构建，包含显式运行的隔离用例、跨进程恢复和拦截调度意图提交回包。Rust 结果行合计 147 次通过，含子进程和重复场景，0 失败。Docker 采样器 8 项通过。集成库结束时预留和释放重试均为 0。压测独立使用 release。

`auth/tests/request_quota.rs`，需要真实 PG：

- `resident_writer_finishes_its_backlog_on_one_contended_client`（新增）：65 个请求、额度 64。三批在同一连接上完成，最后一条被硬额度拒绝，随后等待者拿到连接。
- `settlement_refreshes_its_key_without_a_second_pool_queue`（新增）：连接池占满时，读回密钥行不再排队，计费只发生一次。
- `settlement_never_holds_a_client_while_waiting_for_the_cache_lock`（新增）
- `committed_settlement_serves_a_snapshot_reader_only_without_a_writer`（新增）
- `drain_yields_a_contended_client_then_finishes_without_polling_callers`（修改）：S 的用例。席位空闲时行为已变，现在先占住席位，继续覆盖让出路径。原断言未改。

`auth/request_quota/batch.rs`，单元测试：

- `one_resident_writer_keeps_a_contended_client_for_a_bounded_run`（新增）

`auth/tests/atomic_window.rs`，需要 `VM2API_TEST_REDIS_STATE_URL`：

- `ingress_timeout_adopts_the_original_grant_without_a_second_permit`（新增，`#[ignore]`）
- `voided_admission_refuses_its_late_original_without_writes`（新增，`#[ignore]`）：含只占一边和时间不一致的残留，`-3` 后两边都已清除。
- `ingress_timeout_charges_local_rpm_and_releases_both_slots`（修改，`#[ignore]`）：两次都超时。本地两个范围由原令牌占用，Redis 迟到写入的也只有这个令牌，释放后两边清空。原 `permit.is_none()` 断言随行为改变。
- `unconfirmed_admission_respects_a_full_local_scope_and_refunds_local_rpm`（新增，`#[ignore]`）：用户范围已满时拒绝，键范围和本地 RPM 退回，迟到占位被释放。

`auth/tests/atomic_window.rs`，不需要 Redis：

- `local_scopes_are_all_or_nothing_and_reclaimed_on_drop`（新增）：双范围占用、满额、等待和释放后回收。

`proxy/auth_quota.rs`，单元测试：

- `only_a_full_scope_is_a_concurrency_refusal`（新增）：满额返回 429，Redis 故障不会被当成满额。

`test_docker_guard.py`：

- `test_slow_answer_inside_the_budget_is_used`（新增）
- `test_interrupted_first_scan_resumes_without_qualifying`（新增）
- `test_partial_scan_keeps_compiler_evidence_and_stays_unobserved`（新增）
- `test_missing_top_needs_one_fresh_enumeration`（新增）
- 原有 4 条保留。

带 `#[ignore]` 的用例须显式加 `--ignored` 或 `--include-ignored`，否则不会执行。

## 仍存风险

**PG**

- 续批席位最多连续占用 4 个连接中的 1 个跑 3 个追加批次。期间不理会同键结算和快照等待者，它们只能用其余连接。认证或结算延迟可能因此上升。
- 结算持有首个连接的时间变长，多出一次密钥行读取。
- 以下路径仍会另外借池：`post_commit_cache_lock` 被占用时的读回、后台刷账、`recover_requests`、Redis 发布失败或需绕过二级缓存时的 `pg_notify`。
- 如果瓶颈是 PG 提交本身，减少借池不足以达到 768 ms 一批。

**Redis**

- `unknown` 期间上限只在单个网关内生效，看不到其他网关或 Redis 中已有的占位。这是原有降级语义，本轮未放宽，也未加强。
- `unknown` 请求的 RPM 可能在本地和 Redis 各计一次，只会偏严。
- Redis 长时间不可达时，原命令可能在释放之后才执行，留下一个无主占位，最长到 300 秒租约过期。它仍是原令牌，不会多出一次授权。
- 原命令始终没有写入时，续租会记一条 `lost admission lease` 警告后停止，本地占位不受影响。
- 未确认的请求在降级前最多多等一个 `command_timeout`。
- 作废标记的键名由脚本拼出，没有在 KEYS 中声明，不适用于 Redis Cluster。
- 新旧网关混跑时，旧版准入脚本不认作废标记，此时不能保证 `-3` 之后原命令不写入。
- `acquire_scope_slot` 只抽出了本地部分，行为未改。

**Docker**

- WSL 持锁预检未发生超时，未持锁阶段仍出现一次超时。3.9 秒是每轮各次调用共用的预算，不能保证被抢占的线程按时返回。持续缺测仍会阻止发压。

## 验证范围

- [x] 10 个变更 Rust 文件的 rustfmt 检查、定向编译和 Python 采样器用例
- [ ] 全库 clippy
- [x] 真实 PG、Redis 用例和受影响的既有用例，包含 `hot_writer_drains_one_more_batch_without_polling_or_overdraft`、`snapshot_handoff_survives_cancel_and_does_not_relay_a_donation`、`committed_writer_handoff_skips_a_second_pool_queue_and_cancels_cleanly`、`reserved_completions_during_checkout_share_one_accounting_transaction`、`dispatch_batch_recovers_exact_intents_without_replaying_writes`
- [ ] 结算提交结果不明，以及提交后、读回前连接断开。本轮没有新增故障注入用例
- [ ] 续批途中丢失提交回复（S 已列，本轮仍未覆盖）
- [x] WSL 上 194 至 195 个容器的预检采样耗时和缺测次数
- [ ] release 构建下连续三个完整分钟 5000 RPM 实际调度出站
- [ ] 500 RPM 长流
- [ ] 双网关实发后的零错误、零重复授权、PG 硬额度和幂等对账

对账时建议单独统计：

- `quota_continue` 中 `reused` 和 `resident` 的次数，以及每批耗时。
- `settlement_pool` 的等待分布，与 S 对比是否恶化。
- `admission_resolved` 三种结果的次数。`unknown` 不为零时，按令牌摘要核对 AOF：同一请求只应有这一个令牌，且不应出现 `permit_fallback`。

历史 P/Q/R/S 均为 dev 构建。release 结果不能与它们直接相减来归因到本轮改动。

## WSL 验收记录

两组复用 `pt7940-gw`，SHA-256 为 `f37c6c1798cc842f02972125a7bfcc16bdb0fad67803ad80690ddeb87795ec1c`。从前版隔离副本按 SHA-256 核对改前和改后文件，集成库使用未插桩代码。Replay 沿用原 5 文件实验补丁，仅调整日志、记录入站和排队事件，并把合成账号的执行位固定为原值 5。构建用时 25 分 50 秒。连接池、并发、预热、流量和持久化配置不变。两组的 PostgreSQL 容器检查为 `--network none`，同组服务共享其隔离网络，进程只能使用本地合成数据。

```sh
export CARGO_NET_OFFLINE=true RUSTUP_AUTO_INSTALL=0
python3 -B -m unittest -v test_docker_guard
for pkg in gateway-store scheduler-core gateway-bin
do
  cargo test --offline --locked -j 2 -p "$pkg" --lib --no-run
done
cargo build --release --offline --locked -j 2 -p gateway-bin --bin kin-gateway
```

完整测试筛选、隔离库和故障注入命令见留存包 `run/suite-t.sh` 和 `run/preflight/`。以 Rust 入站到调度交接为延迟口径，按交接发生时间数每分钟出站。上游实收、首字节、正文、终帧和 PG 结算各自独立。长流按发送分钟核对终态。

- 第一次未取得预留。600 秒内 4,008 次探测中，3,884 次记录编译进程 CPU 增量。Docker 298 轮中 1 轮 top 超时。SSH 镜像中断，恢复后取回远端原始记录，退出 73，发送 0 条。
- 第二次取得双缓存锁和 mbx 12 槽，597.31 秒后自动释放。119 个预检点中 CPU 超过 35% 共 51 次，CPU PSI 超线 22 次，I/O 等待超线 6 次，I/O PSI 超线 8 次，项目可重叠。可用内存最低 14,282 MiB，连续达标最长 12 次，未达到 18 次。退出 73，发送 0 条。两路回执校验通过。
- 持锁期间 194 个容器，299 轮 Docker 采样均完成，p95 / p99 为 558 / 784 ms，最长 1,319 ms。首轮样本完成前有 3 个守护检查记为缺测，均在发压前。未记录 Docker 编译。原判据持续生效。
- 本轮两组合成容器在预检期间合计约占 0.006 核。退出后另取 183 个合成容器的 CPU 计数差，约占 3.32 核。两段采样时间不同，无法据此将全部超线归于历史网关。

### 最后一次限时观察及停止原因

用户授权仅在已排空并确认无其他用途时临时暂停历史合成网关，结束时恢复。检查了 O、Q、R、S 各两组的请求结束记录、预留和重试表、账单数、执行位、进程路径和启动时间。未执行暂停。宿主随后同时运行多项编译，Docker 空操作一度耗时 15.8 秒，超过暂停脚本单次核验的 10 秒预算。为确保恢复可核验，先观察宿主恢复情况。

最后观察限时 20 分钟，165 次记录，实际历时 1,201.72 秒，含最后一次采样。可用内存 2,319 至 10,671 MiB，实际编译相关进程 6 至 12 个。任何一次都没有达到原 12,950 MiB 起测线。观察退出 73，未启动暂停脚本，未再申请预留，未触发发压。Go 入口未改，原文件校验一致。两组均无请求可供对账，不能报零错误或零重复。

证据包中 `run/preflight/` 为首次预检、构建及集成记录，`run/formal/final/` 为持锁期间的监测和退出记录，`run/protected/evidence/` 为最终观察。下一次应在现有构建全部自然完成且有明确无新构建时段时复用已校验的二进制，保留零流量记录。无需重编或逐项重跑。先按固定时间窗核对 5,000 RPM 前三分钟和满速后的连续三分钟，再对 500 RPM 长流预热 5 分钟、正式 10 分钟并等待排空。任何窗口缺数据或资源保护触发均保留原始记录，停止性能判定。
