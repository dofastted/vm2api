# vm2-oauth 与 Node 的差异登记（S7，12-10）

依据：用户决定 U1「发现 Node 缺陷直接修，事后告诉用户」、Codex/GPT 全去掉。等价性测试里这些是「允许差异」，每条都有测试断言。
Node 路径都指线上同版 `src/lib/`。

## 一、为防烧号的改动（刷新单写者）

| # | Node（文件:行） | Node 行为 | Rust 行为 | 理由 / 测试 |
|---|---|---|---|---|
| 1 | transport/slot-oauth.mjs:379-382 | 旧程序拒绝 `--attempt-guard` 时再次执行刷新 | 进程内刷新始终维护尝试日志。巡检在写入时复核并清除旧的 `worker_upgrade_required`，保留其他错误。 | `monitor_clears_only_the_old_worker_park_without_refreshing` |
| 2 | oauth-credentials.mjs:121-194（进程内 Promise 链） | 同槽串行只在本进程内；Redis 锁生产不用 | 另加跨进程宿主锁 `data/run/oauth-refresh/<槽>.lock`（flock），可选 PG 咨询锁（`OauthStore`，vm2-store 接入前为空实现）；锁内重读凭据，已轮换/未到期就跳过刷新 | 蓝绿重叠时第二个 vm2d 会复用新凭据。`two_processes_start_one_refresh`；对照组 `control_without_shared_host_lock_double_refreshes` 证明测试有效 |
| 3 | （无） | 启动不看 `.refresh-attempt` | 启动自检：在与 Go 共用的 `credentials.json.lock` 下读 journal，若记的是当前 RT（或文件写坏）就挂起该槽刷新并上报，直到重新授权换了 RT 自动解除；过期日志由下一次刷新在文件锁内清除 | 设计 §4.3。`unresolved_journal_blocks_refresh_until_reimport` |
| 4 | oauth-credentials.mjs:1055 / go-worker-client.mjs `importWorkerCredential` | 导入只持进程内锁 | 导入还持宿主锁 + Go 的 `credentials.json.lock` | 防止另一进程正在刷新旧号，刷新结果在导入之后落盘把新导入的号盖掉 |
| 5 | （调用方取消） | Node 调用方放弃等待时子进程照跑 | 锁内刷新放进独立任务（tokio::spawn），调用方断开后完成落盘 | `cancelled_leader_finishes_once_and_follower_uses_rotation_then_forced_refresh_runs` |
| 6 | （锁等待超时） | — | 拿不到锁 → `oauth_refresh_lock_busy`，消息含 temporarily，被分类为 retryable，不写 vm.json、不起进程 | 本地锁忙不是凭据结论，不能把槽判死。`busy_host_lock_is_retryable_and_not_a_verdict` |

## 二、其它行为差异

| # | Node（文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| 7 | slot-oauth.mjs:421 | 临时 `--config` 放 `os.tmpdir()` | 放 `<project>/data/run/tmp/`（目录 0700、文件 0600、O_NOFOLLOW + create_new），用完即删；文件名里的 vm id 只允许 `[A-Za-z0-9._-]` | 设计要求；golden 里 config 路径归一为 `<CONFIG>`，内容逐字节相同 |
| 8 | slot-oauth.mjs:166,230,293-297 | `KIN_WORKER_TEST_ENDPOINTS=1` 时透传 `oauth_token_url` / `anthropic_base_url` / `test_endpoints` | 不实现 | 仅测试用；生产未设；去掉后 Rust 侧不出现 token 端点字段 |
| 9 | vm-file.mjs:283 `writeAtomicText` | 临时文件 + rename，不 fsync | 写入后 fsync 文件和目录 | 断电不丢凭据；字节、权限不变 |
| 10 | slot-oauth.mjs:108 | spawn 失败 → `worker_output_invalid`，message 是 Node 的 `spawn … ENOENT` | 同一错误码，message 是 Rust 的 io 错误文本 | 仅文案 |
| 11 | credential-refresh-monitor.mjs | 没有外层等待上限 | 每槽等待上限 180 s（只是不再等，刷新任务照跑完） | 防巡检被异常挂死 |
| 12 | credential-refresh-monitor.mjs:61、oauth-credentials.mjs 各处 `isCodexVm` | Codex 槽排除 | Codex 全删，provider 只按 `platform/family === 'openai'` 判 | 用户决定 |
| 13 | oauth-credentials.mjs:822 `resolveCredentialPublicMachineProfile`、:1343 `ensureVmSlotMachineProfile` | 内部读 CRAG manifest、生成机器画像 | 作为输入/钩子（`MachineProfileSource`、`PersistOptions.machine_profile`），由 vm2-slot（S2）提供 | 归属 S2；golden 比较时去掉 `machine_profile/timezone/locale/fingerprint` |
| 15 | oauth-identity.mjs:189 `fetchOauthBootstrapAccount` | 导入时补全身份 | 当前导入路径沿用导入凭据提供的身份字段，刷新成功后可通过 profile 更新订阅信息 | 已移除无调用方的临时凭据探测函数 |
| 14 | oauth-auth-url.mjs `exchangeAuthCode` 等 | `prepareSlotOAuth`（选控制面/槽内、解析出口）在本模块 | 作为输入 `AuthContext`（Controller{proxy_url} / Guest{…}），槽内执行走 `GuestExec` trait | 归属 vm2-slot；golden 校验了两条路径的 stdin/env/超时 |
| 16 | claude-reset-credits.mjs `claim` | 兑换返回 `proxy_required` 也记为结果未知，该组织 24 小时内不能再兑换 | 进程内执行器只在请求发出前报 `proxy_required`（带 `transportError`）：恢复写入前的 fence，返回可重试的 503 `CLAUDE_RESET_PROXY_UNAVAILABLE`。其余结果不明的照旧保留 fence | 请求没有发出，不会重复兑换。`redeem_without_an_exit_can_be_retried_at_once`、`redeem_with_a_lost_answer_stays_fenced` |

## 三、未移植（留给后续或其它包）

- `oauth/sub2api-account.mjs`（sub2api / vm2api-vm-package 导出文件导入）：`plan_import` 只识别并返回 `Sub2apiExport`，转换未做。
- ~~`claude-reset-credits.mjs redeemClaudeResetCredit` 的租约 / fence 文件状态机~~：OAUTH2 已移植（`reset_redeem`，黄金 `reset-redeem.json` 31 场景 0 差异）。
- ~~`crs-usage-probe.mjs`、`usage-cache.mjs`、`usage-probe-monitor.mjs`、`active-usage-query.mjs`~~：OAUTH2 已移植（`usage_probe`、`usage_cache`、`usage_monitor`、`probe_one`）；Fable 权益跳的发送端由宿主提供（vm2d 暂不发，见 vm2d DIFFERENCES OAUTH2-V1）。`slot-plan-sync.mjs` 仍未移植（OAUTH2-V3）。
- `official-cc-bootstrap.mjs`（S6）、`import-commit.mjs` 的编排（开机、重载内核、预热、官方初装排队）属于 S6；本包提供凭据写入、vm.json 变换、生命周期调用。
- `credential-lifecycle-tracker.mjs`：只移植凭据状态迁移（装载/换号/刷新计数/结束/事件幂等）与写入 trait；请求统计、面板叠加、PG 聚合未做。（OAUTH2 未做，切换后再做。）
