# vm2-oauth 与 Node 的差异登记（S7，12-10）

依据：用户决定 U1「发现 Node 缺陷直接修，事后告诉用户」、Codex/GPT 全去掉。等价性测试里这些是「允许差异」，每条都有测试断言。
Node 路径都指线上同版 `src/lib/`。

## 一、为防烧号的改动（刷新单写者）

| # | Node（文件:行） | Node 行为 | Rust 行为 | 理由 / 测试 |
|---|---|---|---|---|
| 1 | transport/slot-oauth.mjs:379-382 | `--attempt-guard` 被旧 kin-worker 拒（invalid_arguments）后，**不带该参数再跑一次 refresh**（无 journal 保护） | 不回落；返回 `worker_upgrade_required`（`attempt_guard:false`），只起 1 个进程；vm.json 记 `refresh_error=worker_upgrade_required`，巡检用 guard-probe 等升级后自动解除 | 旧 worker 丢答复时会重发同一个 RT 而吊销账号。golden `refresh_old_worker`、`old_worker_is_never_run_without_attempt_guard` |
| 2 | oauth-credentials.mjs:121-194（进程内 Promise 链） | 同槽串行只在本进程内；Redis 锁生产不用 | 另加跨进程宿主锁 `data/run/oauth-refresh/<槽>.lock`（flock），可选 PG 咨询锁（`OauthStore`，vm2-store 接入前为空实现）；锁内重读凭据，已轮换/未到期就不起进程 | 蓝绿重叠时第二个 vm2d 不会再起 kin-worker。`two_processes_start_one_refresh`；对照组 `control_without_shared_host_lock_double_refreshes` 证明测试有效 |
| 3 | （无） | 启动不看 `.refresh-attempt` | 启动自检：在 Go 的 `credentials.json.lock` 下读 journal，若记的是当前 RT（或文件写坏）就挂起该槽刷新并上报，直到重新授权换了 RT 自动解除；只读不删（删 journal 仍归 Go） | 设计 §4.3。`unresolved_journal_blocks_refresh_until_reimport` |
| 4 | oauth-credentials.mjs:1055 / go-worker-client.mjs `importWorkerCredential` | 导入只持进程内锁 | 导入还持宿主锁 + Go 的 `credentials.json.lock` | 防止另一进程正在刷新旧号，刷新结果在导入之后落盘把新导入的号盖掉 |
| 5 | （调用方取消） | Node 调用方放弃等待时子进程照跑 | 锁内刷新放进独立任务（tokio::spawn），调用方断开/超时不会杀掉进行中的 kin-worker | Rust 的 future 被丢弃会连带 kill 子进程；在拿到新 RT 与落盘之间被杀就丢号。`dropped_caller_does_not_kill_refresh_in_flight` |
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
| 15 | oauth-identity.mjs:189 `fetchOauthBootstrapAccount`（被 :214 `enrichOauthIdentity`、panel-routes.mjs:10087 调用） | 导入时身份不全，Node 自己带 access token 经出口 GET `api.anthropic.com/api/claude_cli/bootstrap` 补 email/account/org | 改为 `kin-worker oauth profile`（GET `/api/oauth/profile`，Go Chrome TLS、走槽出口）：token 写进 `data/run/tmp/kin-panel-identity-<槽>-<uuid>/credentials.json`（0600，只含 accessToken/type/authScheme），`--config` 与 Node 的 profile 调用相同仅 `credential_path` 指向它，用完删；返回体仍经同一个 `flattenOauthIdentity`/`applyOauthIdentity` 合并；Console Key 不送 | 主会话 12-10 决定：vm2-oauth 不带 HTTP 客户端。golden `identity_fill_via_kin_worker_profile`：同一上游返回体下合并结果与 Node 逐字段相同、只在 Node 会去取时才调用 |
| 14 | oauth-auth-url.mjs `exchangeAuthCode` 等 | `prepareSlotOAuth`（选控制面/槽内、解析出口）在本模块 | 作为输入 `AuthContext`（Controller{proxy_url} / Guest{…}），槽内执行走 `GuestExec` trait | 归属 vm2-slot；golden 校验了两条路径的 stdin/env/超时 |

## 三、未移植（留给后续或其它包）

- `oauth/sub2api-account.mjs`（sub2api / vm2api-vm-package 导出文件导入）：`plan_import` 只识别并返回 `Sub2apiExport`，转换未做。
- ~~`claude-reset-credits.mjs redeemClaudeResetCredit` 的租约 / fence 文件状态机~~：OAUTH2 已移植（`reset_redeem`，黄金 `reset-redeem.json` 31 场景 0 差异）。
- ~~`crs-usage-probe.mjs`、`usage-cache.mjs`、`usage-probe-monitor.mjs`、`active-usage-query.mjs`~~：OAUTH2 已移植（`usage_probe`、`usage_cache`、`usage_monitor`、`probe_one`）；Fable 权益跳的发送端由宿主提供（vm2d 暂不发，见 vm2d DIFFERENCES OAUTH2-V1）。`slot-plan-sync.mjs` 仍未移植（OAUTH2-V3）。
- `official-cc-bootstrap.mjs`（S6）、`import-commit.mjs` 的编排（开机、重载内核、预热、官方初装排队）属于 S6；本包提供凭据写入、vm.json 变换、生命周期调用。
- `credential-lifecycle-tracker.mjs`：只移植凭据状态迁移（装载/换号/刷新计数/结束/事件幂等）与写入 trait；请求统计、面板叠加、PG 聚合未做。（OAUTH2 未做，切换后再做。）
