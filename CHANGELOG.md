# Changelog

## 2.0.70 — 2026-12-08 · Rust Claude 4.5/4.8 Adaptive Thinking 判定与 `clear_thinking_20251015` 门控修复（#3456）

- **Rust `cc_native` Claude 4.5/4.8 模型能力判定与上下文清理门控修复**（#3456）：
  - 在 `scheduler/crates/gateway-platform/src/cc_native.rs` 引入 `is_claude_5_plus` 与 `is_claude_4_6_to_4_9`，修复原先 `model_lower.contains("-5")` 将 `claude-haiku-4-5-*` / `sonnet-4-5` / `opus-4-5` 误判为 Claude 5.x 注入 `thinking: adaptive`（触发上游 `400 adaptive thinking is not supported on this model`）的问题，同时补齐 `claude-opus-4-8`/`4-9` 的 adaptive thinking 与 64k 上限支持；
  - 将默认 `clear_thinking_20251015` 注入严格门控在 `thinking_active` 下，避免未开启 thinking 时触发上游 `400 clear_thinking_20251015 requires thinking to be enabled or adaptive`。
- **验证**：
  - `cargo fmt --check`、`cargo clippy -p gateway-platform --all-targets -- -D warnings`、`cargo test -p gateway-platform --locked`（36/36 PASS）；GitHub Actions `changes`/`rust`/`ci` 全绿。

## 2.0.70 — 2026-12-08 · Claude Desktop / Cowork `local-agent` 官方非核心工具集白名单与跨端对齐（#3451，Supersedes #3332）

- **Desktop / Cowork `local-agent` 官方工具集放行与伪装防御**（#3451，接管并入 #3332 测试）：
  - Node `src/lib/identity/official-cc-verifier.mjs` 与 Rust `scheduler/crates/gateway-proto/src/inbound.rs` 对称新增 `hasOfficialOnlyToolSet` / `has_official_only_tool_set`：在“已验证 Desktop 头 + billing `entrypoint=local-agent`”（直连）或“已验证中转 Cowork `local-agent`”场景下，非空且全量属于官方白名单（含 `claude-code-spec.json` `official_builtin_names` 与 `ArtifactCheck`/`ArtifactComments`/`ArtifactData`）时不因缺少 `Bash`/`Read`/`Edit` 误拒为 `missing_standard_tools`，同时保留外部工具/仿冒前缀拒止并收紧 `mcp__openclaw__` ASCII 大小写不敏感拦截；
  - 将原 #3332 独立测试整合进 `gateway-proto/src/inbound.rs`（`desktop_chat_local_agent_accepts_official_non_core_tools_and_blocks_spoofers`）与 `test/unit/strict-official-cc-verifier.test.mjs`，零新增独立测试文件。
- **验证**：
  - `node --test test/unit/strict-official-cc-verifier.test.mjs`（173/173 PASS）、`cd scheduler && cargo +1.86.0 fmt --check && cargo +1.86.0 clippy --workspace --all-targets -- -D warnings && cargo +1.86.0 test -p gateway-proto --locked`（85/85 PASS）、双端手破验证（`RUST_BROKEN_3451_RC=101`、`NODE_BROKEN_3451_RC=1`）全部通过，GitHub Actions `changes`/`backend`/`rust`/`ci` 全部 PASS。

## 2.0.69 — 2026-12-08 · Rust Codex ABI 2 共享守护进程、CRAG 授权 SSOT 与 CRAGGemini host/per-slot 套接字对齐（#3446, #3447, #3448）

- **Rust Codex ABI 2 共享 UDS 与 KVM `guest_machine_id` 优先级对齐**（#3446）：
  - `gateway-store/runtime_view.rs` 识别 `"codex_kernel": true`、尊崇 `codex_kernel_socket` / `worker_token_file`、默认回落 `codex-kernel.sock`，并优先读取 `fingerprint.guest_machine_id`（与 Node `kvmGuestId` 对齐）；
  - `gateway-upstream/codex_uds.rs` 支持探测生产 ABI 2 `--shared` 守护进程（`vms/run/codex-shared-kernel.{json,sock,token}`）、从 JSON 提取 `internal_token`、30s 缓存 `GET /internal/v1/accounts` 注入 `{ ref, env_generation }`，并严格仅在 `x-kin-upstream-sent: 0` 且为 `account_generation_mismatch` 409 时刷新世代安全单次重试。
- **Rust CRAG `device_uuid` 主身份与 32-hex 槽位 `guest_machine_id` 授权校验对齐**（#3447）：
  - `gateway-risk/crag_license.rs` 完整对齐 `crag-subscription.mjs` v1.4.175+ 的 `public/device_uuid` 主身份校验与防篡改（常规非符号链接规范 UUID、`host_id` 反算一致），消除 `ph24`/`claudeify` 上 `/run/crag-host-machine-id` 差异误报 `403 license_binding_mismatch`；
  - `load_verified_device` 核对 `vms/<id>.json` 中的 32-hex `fingerprint.guest_machine_id`，不再将 64-hex 人格 `fingerprint.machine_id` 误作 Linux 宿主机 machine-id 对比拒绝。
- **Rust CRAGGemini host / per-slot / sharded 套接字发现与图片槽头传递对齐（补录随 #3450 合入的 #3448）**（#3448）：
  - `gateway-upstream/craggemini_client.rs` 按 Node SSOT 解析 `KIN_GEMINI_HOST_SOCKET`（默认 `/run/vm2api-gemini/control.sock`）及 `<host_socket_dir>/d/*/kernel.{json,sock}`（支持 per-slot `s*-*`、sharded 与 `/run/vm2api-gemini-native` 回退、401 令牌轮换自愈、`POST /infer-target` 与 TLS 1.3 直连），`gateway-bin/p2_routes.rs` 向 `dispatch_images` 透传 `x-account-id`。
- **验证**：
  - `cd scheduler && cargo +1.86.0 fmt --check && cargo +1.86.0 clippy --workspace --all-targets -- -D warnings && cargo +1.86.0 test --workspace --locked` 全工作区 PASS（`gateway-upstream` 106 unit + 1 integration、`gateway-bin` 28 unit），`craggemini_client` 手破（`BROKEN_3448_RC=101`）PASS，`#3446`/`#3447`/`#3448` 在 GitHub Actions `changes`/`rust`/`ci` 全部 PASS。

## 2.0.68 — 2026-12-08 · Gemini 429 配额组冷却作用域隔离（#3410）

- **Gemini 账号级 429 冷却按请求配额组隔离**（#3410）：
  - 在 `src/lib/gemini/error-policy.mjs` 的 `resolveGeminiCooldownScope` 中，当能明确解析当前请求的 `quotaGroup`（显式参数或由模型推导，如 `group:3p` / `group:gemini-argon-wtu`）时，即使上游返回账号级措辞（如 `Individual quota reached`、weekly/plan limit），仍收敛为 `group:<quotaGroup>` 局域冷却，仅在无法判定目标分组且 `accountWide=true` 时才回退 `*` 账号级冷却；
  - 在 `scheduler/crates/scheduler-core/tests/tier_rank_health_tests.rs` 补充 `gemini_quota_exhausted_3p_group_scope_keeps_gemini_and_argon_routable` 端到端合约测试并同步更新 `docs/gemini-quota-admission.md`。
- **验证**：
  - `node --test test/unit/gemini-scheduling-status.test.mjs`（31/31 PASS）、`cargo +1.86.0 test --locked -p scheduler-core`（含 `tier_rank_health_tests` 58/58 PASS）与手破验证（`NODE_GEM_BROKEN_RC=1`）全部 PASS，GitHub Actions `backend`/`rust`/`ci` 全部 PASS。

## 2.0.67 — 2026-12-08 · Rust PreDispatch 池级 `jev_profile` 接线与动作提示词防截断（#3435）

- **Rust 调度池级 `jev_profile`、`bypass_trusted` / `enforce` 门禁与动作提示词抽取**（#3435）：
  - 在 `gateway-store` 读取 `scheduler_pools.jev_profile` 并汇总 `pool_jev_profiles` 映射，在 `gateway-upstream`（`failover.rs`、`unified.rs`）与 `gateway-bin`（`p2_routes.rs`、`proxy.rs`）实时注入 `PreDispatchInput.resolved_pool_id` / `pool_jev_profile`，以实时池快照覆写陈旧缓存；
  - 在 `gateway-risk/pre_dispatch.rs` 使 `bypass_trusted` / `enforce` 与 Node `resolvePreDispatchOutside` 保持 1:1 作用域一致；新增 `extract_action_pre_dispatch_text_8kb` 抽取 `prompt` / `search_query` 文本，防止 `/v1/images/edits` 等大体积 base64 字段将提示词挤出 8 KiB 预检窗口。
- **验证**：
  - `cd scheduler && cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `test --workspace --locked` 全量 PASS；PG18 + Redis 8 `store_integration` 18/18 PASS；双项手破验证（`p2_routes` 提示词抽取、`pre_dispatch` 池级 `jev_profile` 覆盖）均按预期失败（`P2_BROKEN_3435_RC=101` / `RISK_BROKEN_3435_RC=101`），恢复 PASS；GitHub Actions `changes` / `rust` / `ci` 全部 PASS。

## 2.0.66 — 2026-12-08 · Rust WS 每轮鉴权与 `/v1/completions`、Chat 流式计费修复与蓝绿端口隔离（#3300, #3305, #3436）

- **Rust Responses WebSocket 每轮鉴权/配额门禁与 `/v1/completions` 委托**（#3300）：
  - 在 Rust `gateway-bin` 为 Responses WebSocket 补齐每轮消息鉴权与配额检查，防止长连接绕过吊销/配额门禁；补齐 `/v1/completions` 委托路由。
- **Rust Chat 流式 `include_usage` 与尾部 usage 计费修复**（#3305）：
  - 在 `gateway-platform` 自动补齐流式 `stream_options.include_usage` 并在 Stop 之前透传尾部 usage 帧，避免流式响应 0-token 漏计费。
- **蓝绿部署 `KIN_NODE_INTERNAL_PORT` 按颜色隔离**（#3436）：
  - 在 `deploy/bluegreen/compose.bluegreen.yml` 按蓝绿颜色隔离内嵌 Node 端口（`1${BG_PORT}` = `18788`/`18789`），避免 `network_mode: host` 下 `vm2api-blue`（8788）与默认内部端口冲突及双色并发启动撞端口。
- **验证**：
  - GitHub Actions `#3300`、`#3305`、`#3436` 全部 CI 通过（含 `rust`、`backend`、`pg-redis-integration`）。

## 2.0.65 — 2026-12-08 · Rust 全量切流 P0 生产加固与静态链接构建修复热修（#3413, #3401, #3421, #3335, #3299, #3298, #3427, #3430, #3431, #3433）

本版本为 `v2.0.64` 后面向双机全量 Rust 切流的 P0 生产加固与发布构建修复版本，合并 10 项修复（补齐 `v2.0.64` 后合入 `dev` 的 #3430/#3431/#3433）：

- **Docker amd64 `kin-proxy` 真静态链接与 Rust 编译基准修复**（#3431, #3433）：
  - 移除 `Dockerfile` 中引发 Debian bookworm `musl-gcc.specs` 注入 `PT_INTERP /lib/ld-musl-x86_64.so.1` 的 `CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc`，改由 `rust-lld` 自包含静态链接 `x86_64-unknown-linux-musl` `kin-proxy` 并增加 `/opt/vm2api/image-bin/kin-proxy --version` 构建期烟测，根治 `v2.0.64` `image-amd64` 提取静态资产失败与 `not found`；
  - 补全 `scheduler/crates/gateway-upstream/tests/unified_routing_gates.rs` 的 `daily_session_creations: vec![]` 字段初始化，修复 #3299 与 #3344 合并时序造成的 `E0063` 工作区编译阻断。
- **Rust 调度器、蓝绿交接与数据面稳定性**（#3413, #3401, #3299）：
  - `scheduler-core/health.rs` 钳制水合恢复 `ladder_step` 防止越界 panic，收窄 529/分组恢复作用域，补齐 agent cancel 守卫并按 inode 追踪 `cap_file` 防止误删；
  - `gateway-bin` 加固蓝绿 `SIGUSR2` `flock EINTR`/阻塞问题与 `node_supervisor` 非 UTF-8 stdout 断管保护，`scheduler-daemon` / `gateway-store` 加固 CLI 参数与常量时间比较；
  - `gateway-upstream/unified.rs` 补齐 Codex 与 Gemini 实时协议/开关及 `claude_code: reject` 客户端路由门禁。
- **Phase 7 异步认证回归、余额一致性与风控对齐**（#3421, #3335, #3298）：
  - 全链路接入 `requireAuthAsync` 修复 `/v1/me/quota`、`/v1/usage`、`/v1/messages/count_tokens` 与 `/v1/responses` WebSocket 升级 401 回归；
  - 修复面板登录/资料更新以 60s L1 缓存覆盖 Rust 扣减后 PG18 `users.balance` 的余额回滚问题，并隔离测试库缓存键；
  - Node 与 Rust 风控双端剥离 Claude Code `2.1.337+` 带 hex-ID `<system-reminder>` 块防误封。
- **Compose 默认 Rust `kin-proxy` 与 Gemini 维护 quiesce 超时修复**（#3427, #3430）：
  - 移除 `docker-compose.yml` 硬编码的 `KIN_EGRESS_BIN: /opt/vm2api/bin/kin-egress`，使 Compose 部署默认启用 Rust `kin-proxy`（保留 `KIN_EGRESS_ENGINE=go` / `KIN_EGRESS_BIN` 回滚路径）；
  - 允许 `scripts/gemini-maintenance.py` `UnixHTTP` 按调用覆写超时并在 `_quiesce_idle_pools()` 使用 30s 超时，避免多 shard 停机时 1s 误报 `gemini_maintenance_runtime_unreachable`。
- **验证**：
  - 合入 `origin/dev`（`e1ed8989e`）后本地实跑 JS 语法检查、`test/unit/egress.test.mjs` Dockerfile 静态打包定向单测（1/1）、Python `gemini-maintenance` 3 项测试及 `gemini-host-license-align.py`、Rust 工作区 `cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `test --workspace --locked` 全部 PASS，且各 PR 在 GitHub Actions 各自对应 CI 通过。

## 2.0.64 — 2026-12-08 · Rust kin-proxy 切换、P1/P2 Rust 网关数据面与调度全量对齐（#3324, #3344, #3420, #3339, #3422）

- **Rust `kin-proxy` 代理守护进程与默认引擎切换**（#3324, #3420）：
  - 新增 Workspace crate `proxy-core` 与 `proxy-daemon`（`bin/kin-proxy` 构建），覆盖显式 HTTP/SOCKS 代理、DNS 路由与故障切换、OAuth 阻断、状态快照及控制套接字管理；
  - 将默认出口代理引擎切换为 Rust `kin-proxy` 并接入面板 13 项配置、共享路由隔离，以及 `Dockerfile` / `deploy/Dockerfile.arm64-control` / `release.yml` 静态 musl 打包（保留 `KIN_EGRESS_ENGINE=go` 回滚路径）。
- **P1 Rust 调度与网关数据面全量对齐**（#3344）：
  - 补全多子密钥轮换、跨 7 天周期的 `DailyGate` 水合持久化、价格覆盖与双写抑制，同步 `scheduler-core` / `gateway-store` / `gateway-upstream` / `scheduler-daemon` / `gateway-bin` 与 `scheduler-runtime.mjs`。
- **P2 Rust 数据面门禁与公共 API 路由接管 + ESM 修复**（#3339, #3422）：
  - 落地 API Key 过期/配额/60s RPM 滑窗/用户并发门禁、备份恢复 `429 restore_in_progress` 通知、`/health` `/v1/meta` `/v1/responses` 426 与 Anthropic `warmup-intercept`；
  - 将 `/v1/models` `/v1/usage` `/v1/me/{quota,usage}` `/v1/alpha/search` 与 `/v1/images/{generations,edits}`（Gemini/Codex）迁入 Rust `p2_routes.rs`；修复 `pricing.mjs` 与 `dashboard-aggregator.mjs` 间 `UNPRICED_MODEL` 循环 ESM TDZ。
- **验证**：
  - GitHub Actions `#3344`、`#3420`、`#3339`、`#3422` 全部 CI 通过；本地独立工作树复验 Rust 工作区（含 `proxy-core`/`proxy-daemon`）与 `fetch-payload.mjs --check`（24 files）通过。

## 2.0.63 — 2026-12-08 · PG18 增量汇总、双 Redis 状态隔离、PG 面板会话迁移与 Rust 移除 rusqlite（#3306, #3330）

本版本为模块 2 发布，完成 PG18 + Redis 8 架构改造收官（Phase 5 + Phase 7，衔接已发布的 Phase 6 #3323）。

- **PG18 增量账单汇总与异步管理台读取（Phase 5）**（#3306）：
  - 新增蓝绿增量迁移 `027_dashboard_cost_breakdown_and_account_rollup.sql`，实现分片回填、成本维度汇总与异步管理台读取；
  - 闭合 F02 蓝绿回滚水位安全隔离（独立 `dashboard_rollup_v2_watermark`，检测到共享水位超前时 fail-closed 回退 raw SQL 并在下一次 v2 tick 自动回溯补算）；
  - 闭合 F01 认证/租户边界 fail-closed 守卫，修复 `scripts/migrate-sqlite-to-pg.mjs` `verifyMigration` 对 PG 合成设置键的误报。
- **双 Redis 状态隔离、PG 面板会话与 Rust 移除 `rusqlite`（Phase 7）**（#3330）：
  - 新增 opt-in 双 Redis 隔离（`REDIS_STATE_*` / `docker-compose --profile dual-redis`），Node 与 Rust 1:1 对齐状态键/缓存键拆分，未配置时零开销回退单 Redis；
  - 新增蓝绿增量迁移 `028_panel_sessions.sql`，实现 `redis-state` + PG `panel_sessions` 持久化与 `panel-sessions.json` 双读升级，Node/Rust 双端闭合 F01 `resolveActivePanelSessionSubject`；
  - Rust `scheduler/crates/gateway-store` 彻底移除 `rusqlite` / `libsqlite3-sys` / `SqliteStore` 遗留依赖与分支，全量集成测试迁至隔离 PG18 schema。
- **载荷与数据库**：新增 2 项严格蓝绿增量迁移 `027_dashboard_cost_breakdown_and_account_rollup.sql` 与 `028_panel_sessions.sql`（均通过 `bg-migration-guard` 500 万行无 DML 门禁）；`deploy/payload.json` 延续 `v2.0.62` 钉选不变。
- **验证**：
  - `#3306`：PG18/Redis 8 集成测、`sqlite-to-pg-migration`、`bg-migration-guard`、`panel-acl`、`tenant-billing` 全绿，GitHub Actions `backend` / `pg-redis-integration` / `ci` 全绿；
  - `#3330`：本地 PG18 + Redis 8 Node 测试 106/106 PASS，Rust `1.86.0` `fmt` / `clippy -D warnings` / `test --workspace --locked` 全绿，GitHub Actions `backend` / `pg-redis-integration` / `rust` / `ci` 全绿。

## 2.0.62 — 2026-12-08 · CRAG V6 6.0.7 + Claude Code 2.1.337 全栈对齐、Config 1/2 提示词锁与 Gemini WAF 剥离（#3408, #3404）

本版本为模块 1 发布，覆盖 CRAG V6 `6.0.7` 延续载荷升级与 Rust / Node / Web 全栈 Claude Code `2.1.337` 协议对齐。

- **Rust 推理数据面 CC `2.1.337` 对齐与 Gemini WAF/ACP 修复**（#3408）：
  - 对齐 Claude Code `2.1.337` 原生 compaction / subagent / advisor 协议特征与动态 UTC 日期目录；
  - Config 1/2 池策略强制锁定 `official_passthrough=false`，同时合入 `#3316` 的 `gemini_native` / `gemini_waf` 剥离与 `acp_admission_v1` 字段补齐。
- **Node/Web CC `2.1.337` 对齐与 CRAG `6.0.7` 载荷钉选**（#3404）：
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选至已签发延续载荷 `payload-2026.12.08-crag-6.0.7`（CRAG V6 `6.0.7`，内嵌 Claude Code `2.1.337`，无密钥轮换）；
  - 对齐 Node/Web 侧 SSE tool IDs、boilerplate 剥离、subagent headers 与锁定版本文案；
  - 修复 `src/lib/oauth/guest-oauth-helper.mjs` 非 native 槽位默认向 `bin/kin-oauth-auth` 透传 `claude-code/2.1.337`，并迁移 `slot-machine-env.test.mjs` 遗留 SQLite 子测至 PG18。
- **载荷与数据库**：无新增数据库迁移；`deploy/payload.json` 更新 CRAG V6 载荷至 `payload-2026.12.08-crag-6.0.7`（sha256 与签名校验通过），`cli-node` 继续钉选 `2.1.337`，`crag-debian13` 继续钉选 `1.1.0`。
- **验证**：
  - `#3408`：`cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `test --workspace --locked` 全绿，GitHub Actions `rust` / `backend` / `ci` 全绿；
  - `#3404`：本地 236/236 定向 Node/PG18 测试（含真实 `bin/kin-oauth-auth` 20/20）、Web `test:ci` 143/143 与 `tsc -b` 全绿，GitHub Actions `backend` / `web` / `ci` 全绿；
  - 发布前执行 `node scripts/fetch-payload.mjs --dest /tmp/rel-payload-cache --skip-os --check` 校验延续载荷清单。

## 2.0.61 — 2026-12-08 · Go worker OAuth 原子日志、FromEnv/URL 校验与阻断分片读取修复（#3385）

这一版只含 1 个 Go `worker/` OAuth 持久化、配置解析与出站协议处理修复合并（#3385）。

- **OAuth 原子日志、配置对齐及 `:443` 阻断分片读修复（6 文件）**（#3385）：
  - `worker/internal/oauth/attempt_journal.go` & `attempt_journal_test.go`：`writeAttemptJournal` 改用 `os.CreateTemp` + `0600` + `Sync` + 原子 `Rename` + 父目录 `Sync`，并在失败时清理 `.tmp-*` 残留。
  - `worker/internal/config/config.go` & `config_test.go`：`FromEnv()` 补齐 `KIN_EGRESS_MODE`、`KIN_OAUTH_USER_AGENT` 与 `KIN_CLI_VERSION`；`validateEndpoint` 拒绝空主机与含 userinfo 的 URL。
  - `worker/internal/egress/oauth_block.go` & `oauth_block_test.go`：拆分首字节 30ms 与续读 50ms 超时窗口、分片即时前缀校验并为 `prefixConn` 转发 `CloseWrite()` / `CloseRead()`（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust、Node 或 Web 改动。
- **验证**：
  - `#3385` 合并前完成 `gofmt`、`go vet ./...`、`go test -race`（`config` 4/4、`oauth` 11/11、`credential`/`oauthcmd`/`proxy`/`slotgate`/`upstream` 全绿、`egress` 排除 WSL2 既有 `TestServeDNSAcceptsPacketsLargerThan4096` 后全绿，GitHub Actions `go` job 全绿）及 `config.go` / `attempt_journal.go` 双路 Broken-by-hand 验证。

## 2.0.60 — 2026-12-08 · Rust 直连退避/路径隔离、`ks_` 会话防泄漏、`LeaseGuard` `exit_id` 与守护认证/cap 原子落盘修复（#3395）

这一版只含 1 个纯 Rust 上游直连、会话隔离与调度守护进程稳定性修复合并（#3395）。

- **上游直连、`ks_` 会话隔离、`LeaseGuard` 与守护认证/cap-file 加固（5 文件）**（#3395）：
  - `scheduler/crates/gateway-upstream/src/cluster_direct.rs` & `agent_sessions.rs` & `lease_guard.rs`：`BadRequest` 不触发整节点退避、`resolve_vm_node_id`/`read_vm_json_node_id` 校验 `is_valid_vm_id` 并兼容 CRLF 握手；`resolve_effective_session_ids` 与响应头兜底过滤 `ks_` 内部会话 ID；`LeaseGuard::release` 与 `Drop` 自动透传 `self.exit_id.take()`。
  - `scheduler/crates/scheduler-daemon/src/{auth,server}.rs`：`constant_time_token_eq` 按 `expected` 长度无分支比对且 `require_internal_token` 对 `expected_token` `trim` 防空；`write_cap_file` 采用原子自增序号 `.tmp`、失败清理并 `file.sync_all()` 落盘（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3395` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **522/522 passed**）及 `agent_sessions.rs` / `scheduler-daemon/src/auth.rs` 双路 Broken-by-hand 验证。

## 2.0.59 — 2026-12-08 · Go worker DNS CNAME-only NODATA 负缓存与 OAuth 超限/非 JSON 200 防护修复（#3369）

这一版只含 1 个 Go `worker/` DNS 缓存与 OAuth 上游响应校验修复合并（#3369）。

- **DNS CNAME-only NODATA 负缓存与 OAuth 响应守卫（4 文件）**（#3369）：
  - `worker/internal/egress/dns_cache.go` & `dns_cache_test.go`：新增 `hasRequestedAnswer` 按请求 `qtype` 校验答案记录，避免将 RFC 2308 Type 1 CNAME-only NODATA 误判为正向命中并误入 1h `stale` 窗口，改为受限于 `SOA` 负缓存 `TTL`（上限 1m）且禁用 `stale`。
  - `worker/internal/oauthcmd/oauthcmd.go` & `oauthcmd_test.go`：通过 `io.LimitReader(body, maxBodyBytes+1)` 捕获超 `4 MiB` 截断响应并返回 `upstream_transport_error`，同时对非 JSON 的 HTTP 2xx 响应固定返回 `OK = false`（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust、Node 或 Web 改动。
- **验证**：
  - `#3369` 合并前完成 `gofmt`、`go vet ./...`、7 个 `worker` 包与排除 WSL2 既有 `TestServeDNSAcceptsPacketsLargerThan4096` 后的 `internal/egress` `go test -race`（GitHub Actions `go` job 全绿）及 `dns_cache.go` / `oauthcmd.go` 双路 Broken-by-hand 验证。

## 2.0.58 — 2026-12-08 · Rust Responses 连续多工具流式刷出、passthrough 控制键清理与 Handover 锁 FD 修复（#3386）

这一版只含 1 个纯 Rust 流解码、出站脱敏与蓝绿交接锁修复合并（#3386）。

- **Responses 多工具流式刷出、Codex `passthrough` 剥离与 Handover FD 收敛（3 文件）**（#3386）：
  - `scheduler/crates/gateway-platform/src/codex_oauth.rs`：`close_tool_slot` 与 `finalize_tool_arguments` 统一清理 `open_tool_slot` 并触发 `flush_waiting_tools(false, out)`，防止 `output_item.done` 重占已关闭槽位导致后续 `function_call` 卡顿至 `response.completed`。
  - `scheduler/crates/gateway-sanitize/src/codex.rs`：`passthrough` 模式同样剥离 `codex_session_mode`、`session_mode` 与 `outbound_session_id` 内部控制键，并在 `rebuild` 缺失有效会话锚点时清空原 `prompt_cache_key`。
  - `scheduler/crates/gateway-bin/src/handover.rs`：通过 `compare_exchange` 与 `owns_lock_fd` 配合 Unix `Drop` 确保自开目录锁 FD 单一且析构关闭、保留外部父进程锁 FD（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3386` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **516/516 passed**）及 `codex_oauth.rs` / `codex.rs` 双路 Broken-by-hand 验证。

## 2.0.57 — 2026-12-08 · Rust CC 2.1.337 system[3] 模型 delta、24 模型目录与实时 UTC 日期对齐修复（#3311）

这一版只含 1 个纯 Rust CC Native 提示拼装与模型目录对齐修复合并（#3311）。

- **CC 2.1.337 `system[3]` delta、模型目录及实时 UTC 日期对齐（1 文件）**（#3311）：
  - `scheduler/crates/gateway-platform/src/cc_native.rs`：新增与 Node `official-profiles.mjs` 一致的 `canonical_cc_prompt_model` 规范化、补全 `claude-opus-5` 与 `claude-mythos-5` 的 `system[3]` 增量常量块、对齐全 24 模型 `MODEL_SENTENCE_CATALOG` 精确显示名/知识截止日期/`(1M context)` 句式及未知模型回退，并将硬编码 `"2026-12-06"` 替换为实时 `current_utc_date_ymd()`（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3311` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **513/513 passed**）及 `cc_native.rs` Broken-by-hand 验证。

## 2.0.56 — 2026-12-08 · Rust CC 2.1.337 子代理与配对提醒对齐、SSE 授权错误脱敏及 JEV 故障切换修复（#3367）

这一版只含 1 个纯 Rust 协议会话身份、SSE 脱敏与风控分类器稳定性修复合并（#3367）。

- **CC 2.1.337 子代理/提醒剥离、SSE `license_invalid` 脱敏及 JEV 故障切换（3 文件）**（#3367）：
  - `scheduler/crates/gateway-proto/src/session_identity.rs`：将 `derive_agent_session_id` 的 `#` 分隔符、显式会话提取顺序与 `cc_is_subagent=true` `body:<sha256_hex16>` 子代理派生对齐 Node `identity-rewrite.mjs` SSOT，并支持大小写不敏感配对 `<system-reminder id="<16..32hex>">` 剥离以稳定跨轮次锚点。
  - `scheduler/crates/gateway-proto/src/truncation.rs`：在 `!panel_diagnostics` 下统一捕获 `error.type`、顶层 `code` 及标准授权消息形态的 CRAG `license_invalid` SSE 错误帧并安全重映射为 `overloaded_error`。
  - `scheduler/crates/gateway-risk/src/jev_protocol.rs`：主端点返回非法 JSON 或缺失 `answers` 的 HTTP 200 时标记跳过并继续尝试备用目标；修复 `VerdictCache::insert` 满容量先清理过期条目并将重插入热键移至队尾（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3367` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **512/512 passed**）及 `session_identity.rs` / `jev_protocol.rs` 双路 Broken-by-hand 验证。

## 2.0.55 — 2026-12-08 · Web 控制台识别无 state 短 Claude OAuth 授权 URL 并解耦授权码提交（#3377）

这一版只含 1 个维护者前端登录修复合并（#3377，Fixes #3374）。

- **短 OAuth 授权 URL 识别与授权码提交解耦（3 文件）**（#3377）：
  - `web/src/lib/login-terminal.ts` & `login-terminal.test.ts`：新增 `SHORT_AUTH_TOKEN` 匹配规则，使 `loginAuthUrl` 在 CRAG 6.0.6 / Claude Code 2.1.337 打印无 `state` 的 `claude.ai/oauth/authorize?z-<token>` 短链接（含 OSC 8 控制序列与分片 WebSocket 帧）时正确提取完整链接，并继续拒收残缺截断 URL。
  - `web/src/features/vm/claude-login.tsx`：将 `submitCode()` 与「提交授权码」按钮启用条件从 `!usableUrl` 解耦为 `!canSubmit`（仅依赖 `connected && !committed`），消除未捕获到 URL 时无法提交手动粘贴授权码的问题（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Rust 或 Go 改动。
- **验证**：
  - `#3377` 合并前完成 `prettier --check`、`vitest run src/lib/login-terminal.test.ts`（7/7）、`pnpm -C web test:ci`（9/143）、`pnpm -C web typecheck`、`pnpm -C web build` 及 `login-terminal.ts` Broken-by-hand 验证。

## 2.0.54 — 2026-12-08 · Rust NodeSupervisor 环境退避/SIGKILL 回收与 scheduler-daemon UDS 交接防护修复（#3348）

这一版只含 1 个纯 Rust 监督器与调度守护稳定性修复合并（#3348）。

- **Node 监督器与调度守护进程稳定性修复（2 文件）**（#3348）：
  - `scheduler/crates/gateway-bin/src/node_supervisor.rs`：向内嵌 Node 子进程同步注入规范化的 `KIN_RUST_DATAPLANE_PLATFORMS` 与 `KIN_DATA_DIR`；仅在稳定运行满 `10s` 后重置指数退避；启用 `kill_on_drop(true)` 并在 `SIGKILL` 后等待 `wait().await` 回收子进程；为 `stdout_task` 增加 `200ms` 排空宽限超时并用 `Notify` 即时唤醒退避等待。
  - `scheduler/crates/scheduler-daemon/src/server.rs`：将 `reap_interval_ms` 最小钳位至 `50ms` 并延后 reaper 至绑定与能力文件就绪后启动；Unix 下使用 `OpenOptions::mode(0o600)` + PID 隔离临时文件原子写出 capability token；退出时核对 UDS `(dev, ino)` 与能力文件 `pid`，防止蓝绿交接误删继任者活跃套接字（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3348` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **508/508 passed**）及 `node_supervisor.rs` / `scheduler-daemon/src/server.rs` 双路 Broken-by-hand 验证。

## 2.0.53 — 2026-12-08 · Rust IR 指令重排后缓存域清理、全协议错误对齐及 Cluster/Teredo SSRF 防护修复（#3352）

这一版只含 1 个纯 Rust IR、线协议错误映射与上游安全防护修复合并（#3352）。

- **IR 指令分割与缓存域定序、三协议错误映射及 Cluster/IPv6 SSRF 加固（4 文件）**（#3352）：
  - `scheduler/crates/gateway-ir/src/invariants.rs`：将 `scrub_undefined_and_illegal_global_cache_scope` 拆为 `scrub_undefined_placeholders` 与后置 `strip_illegal_global_cache_scope`，确保占位项清理与首部/中段指令重排后再剥离非法 `"global"` 作用域（含 `turn_controls.cache_control`）。
  - `scheduler/crates/gateway-proto/src/wire/error_localize.rs`：`write_error_as` 对 `404` / `422` / `408` / `504` / `503` / `529` 与 `err.code` 对齐 Anthropic、OpenAI Chat/Responses 与 Gemini 错误语义。
  - `scheduler/crates/gateway-upstream/src/cluster_direct.rs` & `media_materialize.rs`：`ClusterDirectDialer` 在节点移除与重新解析时清理陈旧退避；`is_disallowed_ipv6` 补齐 Teredo 内嵌地址及 RFC 6666/5180 地址段 SSRF 拦截（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3352` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **505/505 passed**）及 `error_localize.rs` / `media_materialize.rs` 双路 Broken-by-hand 验证。

## 2.0.52 — 2026-12-08 · Rust Verified SSE 思考恢复、Gemini 超时作用域与毒请求回滚、Agent 会话租户隔离修复（#3356）

这一版只含 1 个纯 Rust 流式 SSE、调度器冷却与 Agent Sessions 租户隔离修复合并（#3356）。

- **Verified SSE 思考恢复、Gemini 超时冷却作用域与 Agent 会话租户隔离修复（3 文件）**（#3356）：
  - `scheduler/crates/gateway-proto/src/sse.rs`：`error_class_from_sse_error` 准确映射 `timeout_error` / `request_too_large` / 上下文超限 `invalid_request_error` / `not_found_error`；`SseStreamProcessor::finish` 在 `SseMode::Verified` 触发 `recoverable_thinking_only` 时先刷出 `pending_verified` 并标记 `committed = true`，避免丢弃已缓存思考块。
  - `scheduler/crates/scheduler-core/src/health.rs`：`apply_failure` 对 `ErrorClass::Timeout` 统一按 `resolve_cooldown_scope(lease, failure, true)` 写入（对齐 `pre_snap` 与 Gemini `group:pro` 毒请求回滚），增加节点级冷却单调不缩短保护并在写入前清理过期及已终止的 `poison_tracker` 条目。
  - `scheduler/crates/gateway-upstream/src/agent_sessions.rs`：重构为 `resolve_effective_session_ids`，强制将未带显式 `kernel_session_id` 的 `body["session_id"]` 经过 `derive_scoped_kernel_session_id(&req.tenant_principal, ...)` 派生并保持对外 `public_sid` 隔离（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3356` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **501/501 passed**）及 `sse.rs` / `agent_sessions.rs` 双路 Broken-by-hand 验证。

## 2.0.51 — 2026-12-08 · Rust 单遍反向映射、Git SHA/SealedThinking 保真与 v2 交接索引校验修复（#3360）

这一版只含 1 个纯 Rust IR 与协议层修复合并（#3360）。

- **单遍反向映射、`SealedThinking` 合并与 `provider_result_v2` 索引校验修复（5 文件）**（#3360）：
  - `scheduler/crates/gateway-ir/src/draft.rs` & `stream.rs`：实现单遍最左最长 `replace_pairs_single_pass` 消除虚拟路径/Git SHA/脱敏占位符二次重写污染；`FlatStreamEvent::apply_reverse_mappings` 通过 `restore_mapped_text` 补齐 Git SHA 还原；修复 `BidirectionalMap`/`record_tool_param_name`/`record_redaction` 覆盖残留清理及 `"*"` 通配回退；`FlatResultCollector::push` 合并同索引 `SealedThinking` 而非清空既有思考文本与签名（测试并入 `tests.rs`）。
  - `scheduler/crates/gateway-proto/src/headers.rs` & `native_handoff.rs`：加固响应头 `HeaderName` 合法性与大小写聚合；新增 `validate_provider_result_v2_index` 拦截原型污染键与非法字段、对重复头冲突 fail-closed 为 `native_handoff_conflict`，并在 v2 `native_handoff_incomplete` 错误体保留 `request_id`（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3360` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **497/497 passed**）及 `stream.rs` / `native_handoff.rs` 双路 Broken-by-hand 验证。

## 2.0.50 — 2026-12-08 · Rust 代码围栏与 `<pasted_content>` 栈配对、Persona 带 ID 提醒/推理 token 保留及跨池回退 SSOT 修复（#3364）

这一版只含 1 个纯 Rust IR / 协议 / 调度器边界修复合并（#3364）。

- **代码围栏保护、Persona 提醒/计费掩码与跨池提示词回退 SSOT 修复（4 文件）**（#3364）：
  - `scheduler/crates/gateway-ir/src/protection.rs` & `model.rs`：区分 CommonMark 行首缩进多行围栏（`is_fence_line_start` / `find_closing_fence`）与含反引号 info string 的同行反引号跨度，防止散文内联三反引号吞噬后续文本；`<pasted_content>` 改为大小写不敏感扫描并用显式 ID 栈正确配对嵌套与裸闭合标签。
  - `scheduler/crates/gateway-proto/src/persona.rs`：新增 `match_reminder_open_tag` / `find_matching_reminder_close` 识别 CC 2.1.337+ 带 16–32 位 hex `id` 的 `<system-reminder>`；`hide_persona_usage_in_place` 按扣减 delta 维护 `total_tokens` 避免抹除 Gemini `thoughts_token_count` 等额外推理分项；`billing_prefix_match` 改为零分配字节比较。
  - `scheduler/crates/scheduler-core/src/snapshot.rs`：`effective_pool_prompt_mode` 对 `ProviderScope::Openai | ProviderScope::Google` 统一返回 `SystemPromptMode::Passthrough`，与 `resolve_prompt_policy` 单一真源对齐（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3364` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **492/492 passed**）及 `protection.rs` / `snapshot.rs` 双路 Broken-by-hand 验证。

## 2.0.49 — 2026-12-08 · Rust 风控主体键与 Node SSOT 对齐、永久会话封禁保护及预调度双作用域回退修复（#3326）

这一版只含 1 个纯 Rust 风控存储与预调度对齐修复合并（#3326）。

- **Rust 风控主体键、ban_steps、永久会话封禁及 Pre-dispatch 语义对齐修复（2 文件）**（#3326）：
  - `scheduler/crates/gateway-store/src/risk_store.rs`：新增 `canonical_principal_id`、`legacy_principal_id` 与 `parse_snapshot_ban_steps`，写入统一采用 Node `user:<id>` / `key:<id>` / `platform` 规范前缀并兼容旧未加前缀记录读取；`record_violation` 优先写入 `event.kind` 规范原因码、支持 `risk_audit_policy.ban_steps` 动态阶梯并统一向 `refusal_device_blocks` 写入租户隔离的永久会话封禁；`record_session_ban` 回读持久化 `(reason, expires_at)` 防止永久封禁在内存被降级。
  - `scheduler/crates/gateway-risk/src/pre_dispatch.rs`：Stage 3 对 `!is_active_enforced(candidate)` 双向回退查询另一作用域避免未生效封禁遮蔽生效封禁；Stage 1 对齐 `refusal_guard_enabled` 与 `refusal_session_block_enabled`；Stage 5 补齐 JEV `Block` 升级与 `jev:distill` 10 分钟会话冷却写回（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3326` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **485/485 passed**）及 `risk_store.rs` / `pre_dispatch.rs` 双路 Broken-by-hand 验证。

## 2.0.48 — 2026-12-08 · Rust Codex/OpenAI Responses 首部计费头剥离、Chat 旧版 function_call 配对与 custom 工具归一化修复（#3318）

这一版只含 1 个纯 Rust 协议与平台层修复合并（#3318）。

- **Codex Responses 首部计费头剥离、Chat 旧版 `function_call` 配对与 `custom` 工具归一化修复（2 文件）**（#3318）：
  - `scheduler/crates/gateway-platform/src/codex_oauth.rs`：`build_responses_instructions_and_input` 在 `DirectivePos::Leading` 分支改用经 `strip_billing_header_lines` 清洗后的 `trimmed.to_owned()`，消除多行首部 `system` / `developer` 指令中的 `x-anthropic-billing-header:` 泄漏。
  - `scheduler/crates/gateway-proto/src/wire/openai_chat.rs`：`parse_chat_messages` 为无 `id` 的 `tool_calls` 与旧版 `function_call` 生成确定性 `call_id`（`call_{msg_idx}_{tc_idx}`）并通过 `pending_call_ids_by_name` / `pending_unmatched_call_ids` FIFO 队列配对 `role: "function"` 及无 `tool_call_id` 响应；`parse_chat_tools` / `parse_chat_tool_choice` 统一解包 `custom.{name,description,input}` 归一化为 `{"input": ...}` 并保留字符串 `tool_choice` / `function_call` 原始大小写（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3318` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **482/482 passed**）及 `codex_oauth.rs` / `openai_chat.rs` 双路 Broken-by-hand 验证。

## 2.0.47 — 2026-12-08 · Rust Codex UDS 锁释放、停机排水竞争、多层解压与多块流跟踪修复（#3343）

这一版只含 1 个纯 Rust 网关稳定性与流式收口修复合并（#3343）。

- **Codex UDS 连接池异步锁、停机排水竞争、多层解压与流截断追踪修复（4 文件）**（#3343）：
  - `scheduler/crates/gateway-upstream/src/codex_uds.rs`：`checkout_or_dial` 在 `.await` `item.sender.ready()` 前释放 `DashMap` 分片锁，避免高并发下池操作死锁。
  - `scheduler/crates/gateway-bin/src/handover.rs`：`wait_inflight_drain` 在读取 `in_flight` 原子计数前显式置入并 `enable()` `drain_notify` 等待者，并在截止后复检 `in_flight == 0` 消除唤醒丢失窗口。
  - `scheduler/crates/gateway-bin/src/decompress.rs`：改用 `headers.get_all(CONTENT_ENCODING)` 解析全部编码层（逆序解码）并强制 `MAX_CONTENT_ENCODING_LAYERS = 4` 上限拦截（415 `UnsupportedEncoding`）。
  - `scheduler/crates/gateway-proto/src/truncation.rs`：改用 `open_blocks: BTreeMap<usize, CompactString>` 与 `is_closable_block_type` 追踪多打开块，保留未闭合 `thinking` 跨块识别并在可闭合截断时按索引顺序全量收口（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3343` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（全工作区 **480/480 passed**）及 `truncation.rs` / `decompress.rs` 双路 Broken-by-hand 验证。

## 2.0.46 — 2026-12-08 · PG18/Redis 部署调优、按需 PG `LISTEN`、HTTP 压缩与前端轮询收敛（Phase 6，#3323）

这一版只含 1 个覆盖 PG18/Redis 部署、Rust 按需监听、Node HTTP/静态压缩与前端轮询收敛的 Phase 6 优化合并（#3323）。

- **PG18 / Redis 部署调优与按需 `pg_notify_listener`（6 文件）**（#3323）：
  - `docker-compose.yml` 与 `deploy/replace-db-to-pg.sh`：启用 PG18 `shm_size`（`256mb`）、`pg_stat_statements` 及参数化 I/O/WAL/autovacuum 调优（默认 `worker` 非 `io_uring`），支持 `--pgdg-pg18` / `VM2API_PGDG_PG18=1` 可选安装与原生 PG/Redis 配置下发（含 Redis `volatile-lru` 修复 `F06` 策略漂移与 `--no-auth-warning`）；补充 `docs/deploy/env.example` 与 `docs/nginx-shell.md`。
  - `scheduler/crates/gateway-bin/src/wiring.rs`：新增 `should_run_pg_notify_listener` 与 `run_on_demand_pg_notify_supervisor` 仅在无 Redis 或 Redis 熔断时启用 `pg_notify_listener` 并在恢复后优雅停止（设 `VM2API_PG_NOTIFY_ALWAYS=1` 可强制常驻）。
- **Redis 命名空间、HTTP 协商压缩与异步 `web-dist`（9 文件）**（#3323）：
  - `src/lib/cache/{cache-client,entity-cache}.mjs`、`src/lib/db/repos/usage-logs-view.mjs`：完善 `invalidate` `extraPrefixes` 单键删除、`entity:ownerkeys:` 双清与增量统计缓存对齐。
  - `src/lib/http/{respond,web-dist}.mjs` 与 `src/server.mjs`：`JSON_COMPRESS_MIN_BYTES = 1024` 按 RFC 9110 协商 `br`/`gzip`、合并 `Vary`、弱化强 ETag；`web-dist.mjs` 改为全异步读取 + 64 MiB/512 项有界 LRU + `.br`/`.gz` sidecar 复用与 `realpath` 防逃逸。
- **前端 TanStack Query 与轮询收敛（19 文件，仅 `web/`）**（#3323）：
  - `meQueryOptions` `staleTime` 与登出/401 清理、`StatisticsPage` 复用 `LeaderboardSection` 与 `prefetchQuery`、`ClusterPage`/`VmDetailPage`/`opsSince` 降频及 `api.ts` 仅对非空字符串请求体发送 `Content-Type`。
- **载荷与数据库**：本版零 DDL 迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Go 改动。
- **验证**：
  - `#3323` 合并前完成 `bash -n`、`node --check`、`biome check`、`prettier --check`、`cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-bin --locked`（34/34）、`npm run test:ci`（13/13）、Node 6 项关联单测（50/50）、Web `test:ci`（143/143）+ 4 项修改单测（18/18）+ `tsc -b` + `vite build` 及 `wiring.rs` / `respond.mjs` 双路 Broken-by-hand 验证。

## 2.0.45 — 2026-12-08 · 5000+ 槽位 PG 差分写、`egress` 端口收敛与 Rust/Node 边缘 403 / `exit_id` 守护（#3325）

这一版只含 1 个高规模代理持久化、端口收敛与故障转移稳定性的综合修复合并（#3325）。

- **PostgreSQL 代理差分持久化与热路径消拷贝（`proxies-repo.mjs` / `proxy-pool.mjs` / `026_vms_proxy_id_index_notx.sql` 等）**（#3325）：
  - `src/lib/db/repos/proxies-repo.mjs` 导出 `proxyColumnValues`，新增去重按 `id` 升序防死锁的 50 行分块 `upsertManyAsync` 与 500 ID 分块 `deleteByIdsAsync`；`src/lib/vm/proxy-pool.mjs` 改为基于 39 列基线的差分写、失败保脏与 `_baselineEpoch` 防覆盖竞态，`detectGeoAll()` 每 50 条分批落库；新增 `src/lib/db/pg/pg-migrations/026_vms_proxy_id_index_notx.sql` 在线建 `idx_vms_proxy_id`，并消除 `proxy-resolve.mjs`、`panel-tenant.mjs`、`panel-routes.mjs` 热路径 `snapshot()` 拷贝。
- **Egress 端口与并发上限提升、`reloadSharedEgress` 与可选分页（17 文件）**（#3325）：
  - `src/lib/vm/egress.mjs` 将 `PORT_SLOTS` 收敛至 `6000`（`20000..31999`，避开 Linux `32768..60999` 临时端口段），新增锁内读盘重载 `reloadSharedEgress` 供 `panel-routes.mjs` 与 `slot-recovery.mjs` 复用；抬高 `vm-file.mjs` / `poison-request-guard.mjs` / `node-egress-socks.mjs` / `credential-refresh-monitor.mjs` 上限，补齐 `remote-slot.mjs` `nofile` 与 `ipv4ConfigOf`、`GET /api/panel/proxies` 可选分页及 Node `scheduler-runtime.mjs` `scope=proxy` / `vmProxyReady`。
- **Rust 边缘/空体 403 与共享出口 `exit_id` 防误杀（`quota_headers.rs` / `health.rs` / `scheduler-proto`）**（#3325）：
  - `gateway-upstream/src/quota_headers.rs` 扩展 `is_proxy_edge_403`（`proxy`/`captcha`/`turnstile`/`challenge-platform`）且空体 403 不置 `auth_dead`（`upstream_403_empty`）；`scheduler-proto` 与 `scheduler-core/src/health.rs` 为 `FailureReport`/`ReleaseRequest` 增加可选 `exit_id` 字段，共享出口同 IP 多槽故障不误触发 `PoisonAbort`。
- **载荷与数据库**：本版新增 PostgreSQL 在线索引迁移 `026_vms_proxy_id_index_notx.sql`（`CONCURRENTLY` 不锁表），无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/` 或 `worker/` Go 改动。
- **验证**：
  - `#3325` 合并前完成全套 `node --check`、`biome check`（24 文件）、`cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `cargo test --workspace --locked`（472/472）、`npm run test:ci`（13/13）、9 个修改单测（含 `npm run build:egress` 后 `egress.test.mjs` 41/41，共 353/353）、`pg-integration` / `pg-repos-parity` / `pg-redis-cache-e2e`（13/13）及 `quota_headers.rs` / `proxies-repo.mjs` 双路 Broken-by-hand 验证。

## 2.0.44 — 2026-12-08 · Rust gateway-store 补齐 API Key 过期/请求数配额及 pricing 对齐 gemini-images 3× 倍率（#3304）

这一版只含 1 个 Rust 网关认证计费存储与定价倍率的修复合并（#3304）。

- **Rust `gateway-store` API Key 过期、请求数配额与 write-behind overlay（2 文件）**（#3304）：
  - `scheduler/crates/gateway-store/src/auth.rs`：新增 `extract_request_quota`、`add_request_quota_used` 与 `is_api_key_expired`（兼容 RFC3339 与常见日期时间格式），接入 `check_api_key_quota`、`apply_overlay_to_record` 与 `record_billing_delta`，补齐过期拦截（403）、`quota_requests` 计数校验、write-behind overlay 读己所写叠加及触顶同步刷盘 + `L1`/`L2` 缓存失效。
  - `scheduler/crates/gateway-store/tests/store_integration.rs`：在既有集成测试文件补充过期解析、overlay 累加与触顶同步刷盘用例（0 新增测试文件）。
- **Rust `gateway-upstream` 次数触顶刷盘与 `gemini-images` 3× 倍率（1 文件）**（#3304）：
  - `scheduler/crates/gateway-upstream/src/pricing.rs`：调整 `should_force_sync_flush` 在 `cost_usd <= 0.0` 判定前优先检查 `quota_requests` 触顶，同时 `channel_billing_multiplier` 对齐 `via == "gemini-images"` 的 3× 渠道倍率并补充单测。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3304` 合并前完成 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -j 2 -- -D warnings`、`cargo test --workspace --locked --no-fail-fast -j 2`（469/469 通过），以及 `auth.rs` `is_api_key_expired` 与 `pricing.rs` `gemini-images` 双路 Broken-by-hand 验证。

## 2.0.43 — 2026-12-08 · Gemini 宿主机库存容错不可用代理并按代理摘要刷新缓存证据（#3315）

这一版只含 1 个 Gemini 面板库存代理容错与缓存键一致性修复合并（#3315）。

- **Gemini 宿主机库存容错不可用代理与缓存摘要更新（2 文件）**（#3315）：
  - `src/lib/gemini/routes.mjs`：新增 `inventoryProxyUrl(proxyPool, proxyId, ownerUserId)` 捕获 `gemini_proxy_unavailable` 返回 `undefined`，并将 `inventoryCache` 摘要键的布尔 `proxyReady` 替换为 `proxyDigest`（`proxyUrl` SHA-256），确保单槽绑定代理被禁用时不中断整个 Gemini 库存列表返回，且代理 URL/凭据轮换后及时失效陈旧 `last_inference`。
  - `test/unit/gemini-host.test.mjs`：在现有测试文件补充 SWR 缓存窗口内代理停启与凭据轮换回归用例及脱敏断言（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust、Web 或 Go 改动。
- **验证**：
  - `#3315` GitHub Actions `ci`（`changes` / `backend` / `ci`）全绿；在合并最新 `origin/dev` 后完成 `node --check`、`biome check`、`npm run test:ci`（13/13）、`gemini-host`（57/57）、`gemini-quota-admission`（12/12）、`gemini-panel-atomic`（14/14）、`gemini-routing-config`（11/11）及 `src/lib/gemini/routes.mjs` Broken-by-hand 验证。

## 2.0.42 — 2026-12-08 · Rust 网关保留 Anthropic compaction opaque 块、compact-2026-01-12 beta、text 文档与官方请求类头（#3331）

这一版只含 1 个 Rust 网关协议/脱敏与平台保真修复合并（#3331）。

- **Anthropic `compaction` opaque 块、`compact-2026-01-12` beta、`text` 文档与官方请求类头保真修复（9 文件）**（#3331）：
  - **Opaque 块保活**：`gateway-sanitize/src/anthropic.rs`、`gateway-platform/src/cc_native.rs` 与 `api_direct.rs` 放行 `SealedBlob::Opaque { proto: VendorProto::Anthropic, .. }`（含 `compaction` / `server_tool_use` / `web_search_tool_result`），剥离 `cache_control.scope` 并保留 `AnthropicRedactedThinking`。
  - **`compact-2026-01-12` beta 保序与拒绝清理**：`cc_native.rs` 新增 `BETA_COMPACT_20260112` 与 `wants_compact_20260112_beta`，命中 `sticky_rejected_betas` 时原子剥离 body 中的 `compact_20260112` edit。
  - **纯文本文档保真**：`gateway-ir/src/model.rs` `MediaSource` 新增 `Text { data }`，配合 `wire/{anthropic,gemini}.rs` 与 `{cc_native,api_direct,gemini_native,codex_oauth}.rs` 无损往返 Anthropic `document` `source.type == "text"`。
  - **官方请求类头透传**：`gateway-proto/src/inbound.rs`、`wire/anthropic.rs` 与 `cc_native.rs` 仅对验真官方 CC 透传 `ALLOWED_CC_REQUEST_CLASSES` 白名单值（`main`/`compaction`/`auxiliary`/`side_reply`/`subagent`/`title`），伪造或非法值安全回退 `main`。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3331` 合并前完成 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets -- -D warnings`、`cargo test -p gateway-ir -p gateway-proto -p gateway-sanitize -p gateway-platform --locked`（111/111）、全 workspace 测试、`cc_native.rs` 5 项单锚点 Broken-by-hand 与 `crag-v2-core 6.0.6` 双跳回放 10/10 实测。

## 2.0.41 — 2026-12-08 · Gemini 图片重试切换租约时重置上游状态避免跨账号 529 误判（#3314）

这一版只含 1 个 Gemini 图片调度器租约状态隔离修复合并（#3314）。

- **Gemini 图片重试切号重置上游状态（2 文件）**（#3314）：
  - `src/lib/gemini/scheduler.mjs`：`images()` 在获取新 `acquired` 租约并处理 `!item` 之前即刻重置 `lastAccountId`、`lastUpstreamModel` 与 `lastUpstreamStatus = null`，避免首个账号返回 529 后次账号在直连目标解析失败（503）时遗留前次 529 状态并误触过载冷却。
  - `test/unit/scheduler-release-error-class.test.mjs`：在既有 `geminiScheduler.images releases failed leases...` 用例末尾补充双账号 `[529, 503]` 回归断言与活跃租约归零校验（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust、Web 或 Go 改动。
- **验证**：
  - `#3314` GitHub Actions `ci`（`changes` / `backend` / `ci`）全绿；在合并最新 `origin/dev` 后完成 `node --check`、`biome check`、`npm run test:ci`（13/13）、`scheduler-release-error-class`（3/3）、`gemini-quota-admission`（12/12）、`gemini-routing-config`（11/11）及 `src/lib/gemini/scheduler.mjs` Broken-by-hand 验证。

## 2.0.40 — 2026-12-08 · Rust `gateway-proto` 增量 SSE 解码器零回扫性能优化（#3312）

这一版只含 1 个 Rust SSE 流式解码器性能优化合并（#3312）。

- **Rust `gateway-proto` 分片 SSE 帧零回扫优化（2 文件）**（#3312）：
  - `scheduler/crates/gateway-proto/src/sse.rs`：`Utf8SseFrameDecoder::push` 在追加新分片前仅保留末尾 2 字节回看偏移 `scan_from = self.buf.len().saturating_sub(2)` 以覆盖跨块 `\n\n` / `\n\r\n` 分隔符，避免尚未结束的超长 SSE 帧随逐行到达反复从头扫描，并在每次切出完整帧后将 `scan_from` 归零。
  - `scheduler/crates/gateway-proto/src/tests.rs`：补充全边界逐字节分片与 4096 行逐行流式长帧单元测试（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node、Web 或 Go 改动。
- **验证**：
  - `#3312` GitHub Actions `ci`（`changes` / `rust` / `ci`）全绿；在合并最新 `origin/dev` 后完成 Rust 1.86.0 `cargo fmt/clippy/test`（463/463）及 `gateway-proto/src/sse.rs` Broken-by-hand 验证。

## 2.0.39 — 2026-12-08 · Rust 网关 CRAGGemini 0.6.18 故障分类/R2 预览与 Rust 共享缓存构建适配（#3301 + c583a4fce）

这一版包含 `v2.0.38..origin/dev` 期间的 2 项提交：`#3301`（Rust 上游故障分类与前端预览）与 `c583a4fce`（Rust 构建缓存工程化配置）。

- **Rust `gateway-upstream` CRAGGemini 0.6.18 故障分类与前端 R2 预览对齐（4 文件）**（#3301）：
  - **Rust `gateway-upstream`**：`src/quota_headers.rs` 在 `500..=599` 响应分类新增 `acp_models_uninitialized`（`Server5xx`、不重试同号直接跨号故障转移）与 `acp_worker_draining`（`Server5xx`、允许同号重试）；`src/lib.rs` 补充上述错误类与透传 `403 account_reauth_required`（`AuthError`、`auth_dead=true`）单元测试。
  - **Web 预览面板**：`web/src/features/billing/crag-preview.tsx` 同步下载预览版本号至 `v0.6.18（最新）`，`web/src/features/billing/crag-preview.test.tsx` 补齐断言（0 新增测试文件）。
- **Rust 构建工具链 `mise` 与 `mr-boxington` 共享缓存适配（7 文件）**（`c583a4fce`）：
  - 新增 `scheduler/mise.toml`（锁定 `rust = "1.86.0"` 与 `mr_boxington = true`）、将 `.gitignore` 的 `/scheduler/target/` 调整为 `/scheduler/target` 以同时忽略 `mbx` 软链接、`package.json`（`test:rust`）与文档同步为 `cargo +1.86.0`，并更新 `README.md`、`docs/BUILD.md`、`docs/DEVELOPMENT.md` 与 `docs/scheduler-m3-parity.md`。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node 后端或 Go 改动。
- **验证**：
  - `#3301` GitHub Actions `ci`（`changes` / `rust` / `web` / `ci`）全绿；在合并最新 `origin/dev` 后完成 Rust 1.86.0 `cargo fmt/clippy/test`（461/461）、Web `prettier --check`、Web `test:ci`（9/9，139/139）、`crag-preview.test.tsx`（39/39）、`tsc -b && vite build` 及 Web/Rust 双端 Broken-by-hand 验证；`c583a4fce` 完成 `package.json` 校验、`scheduler/` `cargo +1.86.0` 与 `.gitignore` 软链接对照验证。

## 2.0.38 — 2026-12-08 · CRAG/CRAGGemini 按单 30 天原子订单、兑换券按券价续费与占位凭据 403 竞态修复（#3297）

这一版只含 1 个订阅计费与原子订单闭环修复合并（#3297）。

- **原子订单 30 天周期展示、兑换券续费定价与占位凭据 403 竞态修复（8 文件）**（#3297）：
  - **Node 订阅与占位凭据引导**：`src/lib/gemini/subscription.mjs` 与 `src/lib/vm/crag-subscription.mjs` 的 `orders()` 在缺少本地绑定凭据时预先引导恢复（`bootstrapCredential` / `status()`），并在遭遇 `auth_forbidden` 时刷新凭据后重放请求；`test/unit/gemini-crag-subscription.test.mjs` 补充直充占位凭据引导单测（0 新增测试文件）。
  - **Web 原子订单与商店面板**：`web/src/features/billing/crag-cloud-orders.tsx`、`crag-shop.tsx` 与 `web/src/features/vm/queries.ts` 统一切为「原子订单与宿主机身份」30 天按单周期展示，区分 `voucher`「按券价续费」、屏蔽已到期订单续费按钮并展示赠席额度与剩余天数；同步更新 `crag-cloud-orders.test.tsx` 与 `crag-shop.test.tsx`。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust 或 Go 改动。
- **验证**：
  - `#3297` GitHub Actions `ci`（`changes` / `backend` / `web` / `ci`）全绿；在合并最新 `origin/dev` 后完成 `node --check`、`biome check`、`npm run test:ci`（13/13）、`gemini-crag-subscription`（21/21）、`crag-subscription`（92/92）、Web `prettier --check`、`pnpm -C web test:ci`（9/9，139/139）、`billing`（13/13，185/185）、`tsc -b && vite build` 及 Node/Web 双端 Broken-by-hand 验证。

## 2.0.37 — 2026-12-07 · 调度器与 Rust 网关统一读取 Web 路由与单槽位配置（#3293）

这一版只含 1 个 Rust 调度器/网关与前后端配置驱动口径对齐修复合并（#3293）。

- **调度器与 Rust 网关读取 Web 路由及单槽位配置、消除硬编码限制（18 文件）**（#3293）：
  - **Rust `gateway-bin` / `gateway-upstream`**：`config.rs`、`lib.rs`、`main.rs` 与 `proxy.rs` 新增 `parse_max_body_env`（`KIN_MAX_BODY` 默认 `128 MiB`）与 `resolve_inbound_body_limit_bytes`（读取 `routing.failover.max_request_mib` `8..=128 MiB`、默认 `32 MiB`）；`failover.rs`、`unified.rs` 与 `lib.rs` 同步应用快照配置。
  - **Rust `scheduler-core`**：`admission.rs`、`health.rs`、`node_state.rs`、`engine.rs`、`tier_rank.rs` 与 `admission_codex_quota_tests.rs` 补齐 `resolve_anthropic_limits`、`has_explicit_quota_policy`、`is_quota_near_limit_for_cooldown`、`health_sub_bucket_with_quota` 与 `candidate_sub_bucket`，改为遵循槽位 `max_concurrency`/`max_rpm`、`plan_tier` 及 `quota_override`（含 `block_on_5h`/`block_on_7d`、排空带与近限 429 冷却升级），消除对 `85%`/`90%` 与 tier 默认值的硬编码钳制；`sync_config` 同步清理过期 `quota_override_live_authoritative` 标记。
  - **Node 控制面与 Web**：`src/lib/pool/availability.mjs` 支持 `block_on_5h`/`block_on_7d`；`src/lib/admin/panel-api.mjs`、`web/src/features/settings/quota-tier-pane.tsx` 及 `test/unit/{availability,scheduler-claude-quota-native}.test.mjs` 对齐配额策略字段与回归断言。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Go 改动。
- **验证**：
  - `#3293` GitHub Actions `ci`（`changes` / `backend` / `rust` / `web` / `ci`）全绿；在合并最新 `origin/dev` 后完成 Rust 1.86.0 `cargo fmt/clippy/test`（461/461）、`build:scheduler`、Node `test:ci`（13/13）与关联单测（`availability` 40/40、`scheduler-claude-quota-native` 4/4、`pool-scheduler` 15/15）、Web `test:ci`（9/9，139/139）、`settings` 单测（15/15，103/103）、`tsc -b && vite build` 及 Node/Rust 双端 Broken-by-hand 验证。

## 2.0.36 — 2026-12-07 · 日志页面板默认收起、可拖拽列宽、外观配色/字号与缓存读取 Token 递进色阶（#3294）

这一版只含 1 个前端日志页交互与视觉增强合并（#3294）。

- **日志页面板默认收起、拖拽列宽、外观预设与缓存读取 Token 递进配色（14 文件）**（#3294）：
  - **顶部面板默认收起**：`web/src/features/logs/active-sessions-list.tsx` 改用 Radix `Collapsible` 默认收起（持久化键 `kin_logs_sessions_open`，收起态保留单行摘要与进行中数量徽章，支持 `defaultOpen`）；`web/src/features/logs/error-collection-panel.tsx` 改为默认收起（`localStorage.getItem('kin_logs_errors_open') === '1'`，读写包裹 `try/catch`，支持 `defaultOpen`）。
  - **可拖拽列宽与显示外观**：新增 `web/src/features/logs/logs-display-prefs.ts`（13 列宽规格与 clamp、每用户 `localStorage` 持久化、4 档字号 `xs`/`sm`/`md`/`lg` 及对应桌面/移动虚拟列表行高、5 套作用域配色 `default`/`ops`/`claude`/`openai`/`gemini`）和 `web/src/features/logs/logs-appearance-popover.tsx`（工具栏「外观」浮层与全屏右侧抽屉内联控件）；`web/src/features/logs/virtualized-logs-table.tsx`、`index.tsx`、`logs-fullscreen.tsx`、`provider-chain-popover.tsx`、`log-cells.tsx` 与 `web/src/styles/index.css` 统一表头/表体列宽样式与拖拽手柄（指针拖拽零跳变、双击/键盘调宽重置、末列防溢出）、动态行高与 `rowVirtualizer.measure()` 重测以及明暗模式 AA 对比度主题。
  - **缓存读取 Token 递进色阶**：`web/src/features/logs/log-display.ts` 新增 10 档单调递进色阶（`none` / `low` / `t100k` / `t200k` / `t300k` / `t400k` / `t500k` / `t750k` / `t1m` / `t2m`），应用于桌面与移动端 `读` Token 文本及 Tooltip；所有回归与边界用例并入既有 `log-display.test.ts`、`log-error-missing.test.tsx` 与 `live-logs.test.tsx`（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node 后端、Rust 或 Go 改动。
- **验证**：
  - `#3294` GitHub Actions `ci`（run `47849594107`：`changes` / `web` / `ci` / `Devin Review`）全绿；独立复核在最新 `origin/dev` 基线完成 `prettier --check`（14 文件）、`pnpm -C web test:ci`（9/9，139/139）、`vitest run src/features/logs`（18/18，146/146）、定向 `eslint`（13 文件，0 errors）、`pnpm -C web typecheck`、`pnpm -C web build` 及 4 项 Broken-by-hand 验证。

## 2.0.35 — 2026-12-07 · 移动端 VM 表格首列紧凑截断排版（#3284）

这一版只含 1 个前端响应式体验修复合并（#3284）。

- **移动端 VM 表格首列紧凑化与长邮箱截断（2 文件）**（#3284）：
  - `web/src/features/vm/vm-list-table.tsx` 引入 `useIsMobile()` 并在 `buildVmTableGridTemplate`、`buildVmTableMinWidth`、`ProdCell`、`VmTable` 新增 `mobile` 模式：`<md` 窄屏将首列锁为紧凑 `156px`（`FIRST_COL_MOBILE_WIDTH`）并隐藏列头调宽手柄与次要徽章浮层，主邮箱/别名保持 `truncate`；桌面端 `auto`/`customWidth` 与拖拽调宽行为完全保持不变。
  - `web/src/features/vm/vm-list-table.test.tsx` 在现有单测文件末尾补充移动端轨道宽、`data-first-col-mode="mobile"` 及长邮箱截断与桌面端不变性断言（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Node 后端、Rust 或 Go 改动。
- **验证**：
  - `#3284` GitHub Actions `ci`（`changes` / `web` / `ci` / `Devin Review`）全绿；独立只读复核完成 `prettier --check`、`pnpm -C web test:ci`（9/9，113/113）、`vm-list-table.test.tsx`（54/54）、`pnpm -C web typecheck`、`pnpm -C web build` 及运行态 Broken-by-hand 验证。

## 2.0.34 — 2026-12-07 · PG18 账单聚合 JIT 根修、Gemini 图像/缓存/租约修复与 Rust 网关 SSE/ACL/媒体整流加固

这一版包含自 `v2.0.33` 以来的 **8 个 PR 合并**（`v2.0.33..96beb571f`），覆盖 PostgreSQL 18 账单聚合 LLVM JIT 编译爆炸根修、Gemini `/v1/images` 计费与租约/缓存一致性修复、CRAG 宿主容量 403 归类修正及 Rust 统一网关媒体重定向/SSE 防死锁/API Key ACL 隔离对齐。

- **PostgreSQL 18 账单聚合 JIT 编译爆炸根修（2 文件）**（#3285）：
  - `src/lib/db/repos/usage-logs-repo.mjs` 用 3 张轻量 `AS MATERIALIZED (VALUES ...)` 查表 CTE + `LEFT JOIN`（`buildAlignedWindowJoins`）替换 `buildAlignedWindowCase` 的 `3×3N` 多分支 `CASE` 展开，并在 `scoped AS MATERIALIZED` 中预计算 4 个布尔标志后统一使用 PG 原生 `FILTER (WHERE ...)` 与 `GREATEST(..., 0)`；彻底消除 PG18 默认 `jit = on` 下百级窗口触发的数十秒级 LLVM JIT 编译爆炸，在 80,000 行 / 120 窗口下将查询耗时降至 ~240ms（JIT 0ms）且 100% 保持精确匹配优先与同步/异步数值一致；`test/unit/tenant-billing.test.mjs` 补充 `SET LOCAL jit = on` 120 窗口回归测试。
- **Gemini `/v1/images` 计费归属、面板缓存一致性与调度租约修复**（#3257、#3258、#3267、#3264）：
  - **图像通道计费与归属补齐（#3257）**：`geminiScheduler.images()` 成功返回前补齐 `recordAccountUsage` 托管 API Key 扣费；`handleGeminiImages` 写入 `vm_id = 'gemini:' + accountId`、凭据归属与全局路由计数；`pricing.mjs` 补齐图像模型 token 定价。
  - **面板 `inventoryCache` 与 ETag 实时一致（#3258）**：`src/lib/gemini/routes.mjs` 使短 SWR `inventoryCache` 与派生 ETag 感知运行时 `slotPrefs`、owner 与 supplier 变更，消除验证/封禁状态切换或筛选查询时的陈旧视图与误返 `304 Not Modified`。
  - **IPC `ErrorClass` 规范化与宿主容量 403 归类（#3267、#3264）**：`scheduler-runtime.mjs` 与 `src/lib/gemini/scheduler.mjs` 规范化 `releaseLease` / `reportFailure` 的 `error_class` 枚举映射，防止 `/v1/images` 应用层错误码触发 UDS 4xx 与租约泄漏（#3267）；将 CRAG 宿主机 `403 license_crag_host_usage_unverified` / `license_crag_host_over_quota` 上报 Rust 为 `kernel_busy` 而非 `auth_error`，避免误判 `AuthDead` 摘槽（#3264）。
- **Rust 统一网关媒体整流、SSE 完成安全与多租户 ACL 对齐**（#3268、#3272、#3281）：
  - **媒体拉取重定向与最小 VP8L WebP（#3268）**：`gateway-upstream/src/media_materialize.rs` 实现最多 3 跳且逐跳重跑 SSRF/协议/凭据校验的远程图床重定向跟随（与 Node 语义一致），修正 `inspect_image_header` 对 25–29 字节最小无损 `VP8L` WebP 的长度守卫与 `0x2f` 签名校验。
  - **SSE 首块防死锁与完成校验（#3272）**：`gateway-upstream` Raw SSE 改为首块按行入队、首帧入队即返回响应并由后台任务续传剩余字节，消除通道背压死锁；区分上游协议错误与下游断连，Verified 校验失败发 SSE error 并中止成功计费，传播普通流 EOF 发送错误。
  - **API Key 四维 ACL 与 Node 100% Parity（#3281）**：`gateway-bin` / `gateway-store` / `gateway-upstream` / `scheduler-core` 收紧 `is_master_session()` 判定，封堵未绑池托管密钥伪造 `x-vm2api-pool` 越权切池并补齐 pool / category / `group_type` / resource-tier ACL 校验与 E2E 测试。
- **载荷与数据库**：本版无新增数据库 DDL 迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/` 或 Go 改动。
- **验证**：
  - 全部 8 个合入 PR（`#3257` / `#3258` / `#3264` / `#3267` / `#3268` / `#3272` / `#3281` / `#3285`）均在合入 `dev` 前通过 GitHub Actions `ci`（含 `#3285` Run `47841047571` PG18 + Redis 8 实库集成与 `backend` 全绿）。
  - 发版准备分支仅修改 `VERSION` 与 `CHANGELOG.md`，多架构二进制与容器镜像由 `release.yml` 统一构建发布。

## 2.0.33 — 2026-12-07 · 同步 CRAG Shop 单测 KPay 网关域名夹具为 api.kaipay.cn（#3280）

这一版只含 1 个测试夹具同步合并（#3280）。

- **更新 CRAG Shop 单测 KPay 网关示例域名（1 文件）**（#3280）：
  - `test/unit/crag-shop.test.mjs` L205 与 L238–L239 将过时测试网关夹具 URL `https://api.kpay.cc/...` 更新为 `https://api.kaipay.cn/...`，同步涵盖 `validGateway()` 允许回跳与拒绝异常路径边界用例；其余业务源码与生产路径无改动。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Rust 或 Go 改动。
- **验证**：
  - `#3280` GitHub Actions `ci`（`changes` / `backend` / `ci` / `Devin Review`）全绿；独立只读复核完成 `npx biome check test/unit/crag-shop.test.mjs`、PG18 `:15466` + Redis 8 `:16366` 隔离库 `crag-shop`（18/18）、`npm run test:ci`（13/13）及 `validGateway()` Broken-by-hand 验证。

## 2.0.32 — 2026-12-07 · Rust 调度器按 #3138 落实 Claude 临近闸线区软下沉与超限禁新席位（#3248）

这一版只含 1 个兼容修复合并（#3248，`Co-authored-by: Niutopia`，Refs #2791, #3138）。

- **Claude 临近闸线软下沉与超限禁开新席位（4 文件）**（#3248 / #3138 / #2791）：
  - `scheduler/crates/scheduler-core/src/admission.rs` 在 `evaluate_anthropic_gates` 未触发硬停车时，对 `u ∈ [limit − critical_band, limit + gate_overshoot)`（含 `u > 0.0` 守卫，对齐 Node `quota-gate.mjs`）标记 `RestrictReason::QuotaGateReached` 与 `restricted_band >= 1` 软下沉使未绑定新会话优先选正常节点；对 `u ∈ [limit, limit + gate_overshoot)` 标记 `RestrictReason::NewSessionsBlocked` 对非续聊新会话返回 `ExcludeReason::NewSessionBlocked`，同时遵循 `#3138` 决议保留已入座会话完整并发；`engine.rs` 零并发语义改动（仅清理 1 空行）。
  - `scheduler/crates/scheduler-core/tests/admission_codex_quota_tests.rs` 与 `test/unit/scheduler-claude-quota-native.test.mjs` 补齐 `draining` 软下沉、超限禁新席位与续聊多并发回归断言（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/` 或 Go 改动。
- **验证**：
  - `#3248` GitHub Actions `ci`（`changes` / `backend` / `rust` / `ci` / `Devin Review`）全绿；独立只读复核完成 Rust `fmt` / `clippy` / `cargo test --workspace --locked -j 2`（440/440）、PG18 + Redis 8 + 自编 `kin-scheduler` `npm run test:ci`（13/13，265/265）、6 项关联单测（173/173）及两路 Broken-by-hand 验证。

## 2.0.31 — 2026-12-07 · Rust 网关将 503 runtime queue is full 归类为 KernelBusy 且不做同账号重试（#3247）

这一版只含 1 个兼容修复合并（#3247，`Co-authored-by: Niutopia`，Refs #2786）。

- **Rust 数据面 503 队列满归类为 `KernelBusy` 并禁止同槽重试（3 文件）**（#3247 / #2786）：
  - `scheduler/crates/gateway-upstream/src/quota_headers.rs` 新增 `is_runtime_queue_full_text`，在 `500..=599`（含 `signals.overloaded`）判断前将 `503` + `runtime_queue_full` / `"runtime queue is full"` 归为 `ErrorClass::KernelBusy`、`retryable: true`、`retry_same_account: false`、`reason: "runtime_queue_full"`，避免 `failover.rs` 重敲已满内核、累加节点/模型冷却或触发双节点 `PoisonAbort`。
  - `scheduler/crates/scheduler-core/src/health.rs` 在 `infer_error_class` 中对 `503` 同步识别空格分词 `"runtime queue is full"`（与 Node `RUNTIME_QUEUE_RE` 对齐）。
  - `scheduler/crates/gateway-upstream/src/lib.rs` 与 `scheduler/crates/scheduler-core/src/health.rs` 补充 `503` 队列满（含/不含 `overloaded_error`）与常规 `503` 对照单测（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Node 或 Go 改动。
- **验证**：
  - `#3247` GitHub Actions `ci`（`changes` / `rust` / `ci` / `Devin Review`）全绿；独立只读复核完成 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -j 2 -- -D warnings`、`cargo test --workspace --locked --no-fail-fast -j 2`（440/440）及两路独立 Broken-by-hand 验证。

## 2.0.30 — 2026-12-07 · 对齐 Rust 数据面 Gemini 无状态前缀种子推导与 #3255（#3256）

这一版只含 1 个兼容修复合并（#3256，`Co-authored-by: Niutopia`，Refs #3252）。

- **Rust 无状态 Gemini 前缀种子推导对齐 #3255（1 文件）**（#3256 / #3252）：
  - `scheduler/crates/gateway-risk/src/pre_dispatch.rs` 新增 `is_gemini_system_role`、`is_gemini_system_prefix_piece`（识别 `sys:` 与 `[cmi]\d+:(system|developer):`）与 `collect_gemini_prefix_turns`（保留前导 `system` / `developer` 轮次并至少采集前 2 条非系统轮次，对齐 `messages` `"content": null` 整条消息回退），使 Rust 数据面 `gemfp_<24hex>` SHA-256 输出与 Node `#3255`（`ba57f9bcd`）逐字节一致，并在原文件单测补充双段公共 `system`、多轮稳定性与 `>8KB` 向量断言（0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Node 或 Go 改动。
- **验证**：
  - `#3256` GitHub Actions `ci`（`changes` / `rust` / `ci` / `Devin Review`）全绿；独立只读复核完成 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -j 2 -- -D warnings`、`cargo test --workspace --locked --no-fail-fast -j 2`（439/439）、与 Node `#3255` 9/9 组跨语言 SHA-256 逐字节比对、`refusal-session-block.test.mjs`（27/27）及 Broken-by-hand 验证。

## 2.0.29 — 2026-12-07 · 保留匹配非自动生成槽位 ID 的自定义槽位名称（#3241）

这一版只含 1 个兼容修复合并（#3241，`Co-authored-by: Niutopia`，Fixes #2987）。

- **非自动槽位 ID 同名自定义名称保留（6 文件）**（#3241 / #2987）：
  - `src/lib/vm/slot-code.mjs` 新增 `LEGACY_AUTO_VM_ID_RE`，将 `isLegacyDefaultVmName(name, vmId)` 严格限定为系统自动生成槽位 ID 格式（纯数字、`vm-[a-|c-|codex-]NN`、`g-NN`、`gemini-NN`、`gemini-<hex>`），避免 `gpt-demo` 等自定义非自动 ID 槽位在重导凭据、包写回或迁移回填经 `resolveMigratedVmName` 时被覆盖回 `slot_code`。
  - `src/lib/vm/vm-package.mjs` 在 `commitVmPackage` 新建路径区分是否显式携带 `vm.name`，显式携带或更新写回时保留自定义同名。
  - `web/src/lib/vm-kind.ts` 新增 `isAutoGeneratedSlotId`，在 `slotNameLabel` 与 `slotCustomName` 中仅对自动生成槽位 ID 抑制与 `id` 同名的展示。
  - `test/unit/database.test.mjs`、`test/unit/vm-package.test.mjs`（迁移 PG18 `openTestDatabase`）与 `web/src/lib/vm-kind.test.ts` 补齐回归用例。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 Rust 或 Go 改动。
- **验证**：
  - `#3241` GitHub Actions `ci`（`changes` / `backend` / `web` / `ci` / `Devin Review`）全绿；独立只读复核在 PG18 + Redis 8 下完成 `node --check`、Biome（4 文件）、Prettier & ESLint（改动文件）、`npm run test:ci`（13/13，265/265）、`database`+`vm-package`（19/19）、`web test:ci`（9/9，113/113）、`vm-kind*.test.ts`（20/20）、`web typecheck && build` 及前后端双路 Broken-by-hand 验证。

## 2.0.28 — 2026-12-07 · 调度器重引导透传粘性重置水位线与增量遥测缓存一致性修复（#3243）

这一版只含 1 个兼容修复合并（#3243，`0e0889c04`，`Co-authored-by: Niutopia`）。

- **调度器冷启动水位线透传与遥测缓存一致性（4 文件）**（#3243）：
  - `src/lib/transport/scheduler-client.mjs` 在 `#runBootstrapHook` 的 `/internal/v1/bootstrap` 请求体中透传 `sticky_reset_watermarks`，确保冷启动、蓝绿切换或 `kin-scheduler` 崩溃拉起后 Rust `SchedulerEngine::bootstrap` 保留持久化 `reset_generation` 水位线。
  - `src/lib/scheduler/scheduler-runtime.mjs` 修复 `#pushDailySessionsUsedTelemetry` 推送前失效对应 `node_key` 的 `#lastPushedTelemetryByKey`、sidecar 自动重引导 `onCommitted` 调用 `#resetTelemetryTracking()`、以及 `pushTelemetryNow` 仅在 `res?.ok !== false` 时写入 `#lastPushedTelemetryByKey` / `#lastFullTelemetryPushAt` 与 `invalidateLiveSnapshot()`。
  - `test/unit/scheduler-client.test.mjs` 与 `test/unit/scheduler-m3-runtime.test.mjs` 补齐 `/internal/v1/bootstrap` 契约及基于真实 `kin-scheduler` + PG18 的冷重启水位线保留、`SIGKILL` 自动拉起与回落不跳过回归用例。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Rust 或 Go 改动。
- **验证**：
  - `#3243` GitHub Actions `ci`（`changes` / `backend` / `ci` / `Devin Review`）全绿；独立只读复核在 PG18 + Redis 8 + 现编 `kin-scheduler` 下完成 `node --check`、`biome check`（4 文件）、`npm run test:ci`（13/13，265/265）、`scheduler-client`/`scheduler-m3-runtime`/`scheduler-codex-quota-snapshot`（47/47）及两路 Broken-by-hand 验证（`#issuecomment-7481455374`）。

## 2.0.27 — 2026-12-07 · Gemini 无状态会话前缀种子纳入前导系统消息后的首轮非 system 对话（#3255）

这一版只含 1 个兼容修复合并（#3255，`ba57f9bcd`，Fixes #3252）。

- **Gemini 无状态会话前缀种子修复（2 文件）**（#3255 / #3252）：
  - `src/lib/core/refusal-guard.mjs` 新增 `collectGeminiPrefixTurns`，将 `geminiConversationPrefixSeed` 对 `contents` / `messages` / `input` 的采集逻辑由固定前 2 条元素扩展为采集前导 `system` / `developer` 轮次及前 2 条非 system 轮次，并在 `joinBoundedGeminiPrefixPieces` 中通过 `/^[cmi]\d+:(?:system|developer):/` 将数组形态的前导系统提示纳入 `2048` 字符系统预算，避免共享前置 system 提示的不同无状态会话碰撞到同一 `gemfp_*` 10 分钟 429 封禁；无前导 system 提示的对话哈希保持不变。
  - `test/unit/refusal-session-block.test.mjs` 补充 `#3252` 回归测试（共享 `[0..1]` `system`/`developer` 隔离、超长系统提示、`messages`/`input`/`contents` 三协议形状、多轮续传稳定性与 `runUnifiedPreDispatch` 429 隔离）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Rust 或 Go 改动。
- **验证**：
  - `#3255` GitHub Actions `ci`（`changes` / `backend` / `ci` / `Devin Review`）全绿；独立只读复核在 PG18 + Redis 8 下完成 `node --check`、`biome check`（2 文件）、`test/unit/refusal-session-block.test.mjs`（27/27）、`npm run test:ci`（13/13，265/265）及 Broken-by-hand 验证（`#issuecomment-7480866374`）。

## 2.0.26 — 2026-12-07 · PG18/Redis 8 持久化与热路径优化、Gemini/Google 状态与图像管线加固及协议/风控批量修复

这一版包含自 `v2.0.25` 以来的 **28 个 PR 合并**（`v2.0.25..139a17e05`），聚焦 PostgreSQL 18 + Redis 8 持久化与面板热路径性能优化、Gemini/Google 账号状态与入站管线加固、协议/风控缺陷修复及前端与 CI 现代化改造。

- **PostgreSQL 18 / Redis 8 持久化、缓存一致性与面板热路径优化**（#3246、#3229、#3230、#3232、#3233）：
  - **PG18 + Redis 8 Phase 4 硬化（#3246）**：Node（`billing-cache.mjs`）与 Rust（`gateway-store/src/auth.rs`）双端将 `billing:keyusage:*` 由 `EXPIRE 86400` 统一改为 `PERSIST`（刷盘后显式清理），并在 `docker-compose.yml` 参数化 `${REDIS_MAXMEMORY_POLICY:-volatile-lru}` 防止计费与版本键被 LRU 驱逐；补齐双端 `quota:` 缓存前缀与 `'logs-summary'` 别名；收敛 Rust `GatewayLogSink` 为 `live:recent` / `live:sess:conc:*` 唯一写者 SSOT（`FINISH_REQUEST_LUA` 原子执行）；收口 `createSendCachedJson`/`deriveEtag` 与面板高频 GET 热路径（`/pools`、`/gemini`、`/leaderboard`、`/request-logs/stats`、`/active-sessions`、`UsageLogsRepo.aggregateAsync`、`dashboard-aggregator` 物化 CTE、`sqlite-pool` least-inflight、`live-log-cache` `EVALSHA`、`cache-client` 熔断器与 `/database/metrics` Redis `INFO`）。
  - **SQL 聚合下推、503 诊断与设置/调试日志修复（#3229、#3230、#3232、#3233）**：将 `billingStats`/`healthBuckets` 聚合下推 SQL 并隔离计费缓存、对齐 HTTP keep-alive（#3229）；对齐 `legacy_scope` 租户/代理准入并落盘 503 解释日志（#3230）；统一 `EntityCache` 设置条目结构防止 PG `settings` 误清空（#3232）；PG 调试日志单条上限提升至 4 MiB 并支持截断预览（#3233）。
- **Gemini / Google 账号状态、图像入站与路由修复**（#3245、#3239、#3236、#3224、#3223、#3159、#2926、#3142）：
  - **Google 账号验证/封禁状态持久化与前端闭环（#3245）**：后端持久化 `google_account_status` 与安全清洗后的验证/申诉外链，命中 `403 VALIDATION_REQUIRED` / `permanent_ban` 时即时推送不可调度遥测并在验证通过返回 200 OK 时自动恢复（TOS 封禁不自动恢复）；前端统一 `geminiGoogleAccountBadge` 徽章与操作入口。
  - **入站图像管线与 429 防误封加固（#3239、#3236、#3224、#3223、#3159）**：加固 Gemini 入站图像管线（保留 `functionResponse` 嵌套媒体）与 `/v1/images` 路由（#3239）；豁免本地/冷却期 429 触发会话误封、贯通 `official_passthrough` 并保留截断调试响应头（#3236）；忽略 Wire 边界中折叠的 mid-turn system 块（#3224）；保留 `cli_harness_claude` 中的 claude 路径段（#3223）；未施加 Gemini 429 会话封锁时省略 10 分钟封禁报错（#3159）。
  - **Gemini 席位与 Access Pass 展示增强（#2926、#3142）**：代理页支持每行一席 Gemini 槽位与席位表（#2926）；清晰透出 Gemini access-pass 宿主身份与下单错误（#3142）。
- **协议安全、风控、调度与部署排空修复**（#3240、#3237、#3227、#3235、#3214、#3209、#3207、#3149、#3097、#3061）：
  - **空 Thinking 轮次与 Context-Too-Long 恢复（#3240、#3237）**：Node 与 Rust `gateway-proto` 双端移除空 thinking-only assistant 轮次后自动重锚定悬空 `role=system`（`# Environment`），消除 `user -> system -> user` 上游 400（#3240 / #3231）；Anthropic `context_too_long` 不再触发 10 分钟会话封锁，保障 `/compact` 即时恢复（#3237 / #3146）。
  - **风控提取、部署排空与多平台调度优化（#3227、#3235、#3214、#3209、#3207、#3149、#3097、#3061）**：JEV 与硬正则文档提取器严格遵守 `strip_reminders=false`（#3227）；控制面 Docker `stop_grace_period` 对齐 standalone 排空预算（#3235 / #3228）；Codex 共享内核对账校验与限额长退避（#3214）；宿主机运行时 VM 跳过容器漂移巡检（#3209 / #3206）；通知保留平台账号计数（#3207）；周配额拆分支持 Fable `x` 与常规 `1-x` 并保留 0%/100% 端点（#3149）；统一 Anthropic/Claude Code 调度、初始化与错误文案（#3097）；代理延迟探针消除事件循环阻塞（#3061）。
- **面板体验、遥测与 CI 现代化**（#3216、#3238、#3153、#2952、#3162）：
  - 移动端浏览器适配外框、日志与 VM 页（#3216）；明晰 Setup Token 授权链接 8h OAuth 有效期并重命名 Cookie 页签（#3238 / #3129）；内核页支持一键升级至最新版本（#3153）；面板留存 CRAG 上报回执（#2952）；CI 分层现代化改造并将 11 套单测迁移至 PG18、移除 5 套废弃 SQLite 单测（#3162）。
- **载荷与数据库**：本版无新增数据库 DDL 迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`）。
- **验证**：
  - 全部 28 个合入 PR 均在合入 `dev` 前通过 GitHub Actions `ci`（`changes` / `backend` / `web` / `rust` / `pg-redis-integration` / `ci` / `Devin Review`）及目标本地门禁与手破验证（含 `#3246` Run `47797425232`、`#3245` Run `47797366799`、`#3240` Run `47796250265`、`#3236` Run `47794654386` 等）。
  - 发版准备分支仅修改 `VERSION` 与 `CHANGELOG.md`，全平台二进制与容器镜像由 `release.yml` 工作流统一构建发布。

## 2.0.25 — 2026-12-07 · 放宽官方工具校验允许 PowerShell 作为 Shell 核心工具（#3213）

这一版只含 1 个兼容修复合并（#3213，`a3995b3c7`）。

- **官方 Shell 核心工具兼容 `PowerShell`（4 文件）**（#3213 / #3203）：
  - `src/lib/identity/official-cc-verifier.mjs` 与 `scheduler/crates/gateway-proto/src/inbound.rs` 同步将 `hasStandardOfficialCoreTools()` / `has_standard_official_core_tools()` 中的 Shell 核心工具判定由硬编码 `'Bash'` 放宽为 `'Bash' || 'PowerShell'`（`hasShell` / `has_shell`），继续要求大小写精确匹配、`type` 为空或 `'custom'`，以及同时具备 `Read` 与 `Edit`，并保持 `OFFICIAL_CC_CORE_TOOLS` 导出契约不变；`test/unit/strict-official-cc-verifier.test.mjs` 与 `scheduler/crates/gateway-proto/src/tests.rs` 补齐 direct/proxied 通过与缺 `Read`/`Edit`/`spoofed_cc` 边界断言。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/` 或 Go 改动。
- **验证**：
  - `#3213` GitHub Actions `ci`（`changes` / `ci` / `Devin Review`）全绿；独立只读复核在 PG18 + Redis 8 下完成 `node --check`、`biome check`（2 文件）、`test/unit/strict-official-cc-verifier.test.mjs`（172/172）、`npm run test:ci`（13/13）、`cargo fmt/clippy/test --workspace --locked --no-fail-fast`（423/423）及 Node/Rust 双端手破验证（`#issuecomment-7475095238`）。

## 2.0.24 — 2026-12-07 · 控制面第 2 批嵌入态缩容、有界关闭、cgroup 批读、遥测 diff 与 web-dist 缓存（#3208）

这一版只含 1 个 Node 控制面第 2 批性能优化合并（#3208，`1798b74d4`）。

- **第 2 批嵌入态缩容、有界关闭、cgroup 批读、遥测 diff 与 `web-dist` 缓存（19 文件）**（#3208）：
  - **P0-4 有界关闭 & P1-1 嵌入态缩容**：`src/lib/http/graceful-shutdown.mjs` 与 `src/server.mjs` 将 `KIN_GATEWAY_EMBEDDED=1` 默认 `drainTimeoutMs` 收敛至 `5_000ms`（独立保持 `25s`、`KIN_SHUTDOWN_DRAIN_TIMEOUT_MS` 优先）并新增 `runBoundedShutdownPhase` 两阶段有界收尾（最坏 `9.5s < 10s`）、对称管理 `quotaFlusher`/`usageFlusher`/`evidenceStore` 启停并按 `rustPlatforms` 跳过 `bootApiKernel` 与 `ensureRedaction` 预热；`src/lib/db/pg/config.mjs`、`sqlite-pool.mjs`、`src/lib/cache/api-key-cache.mjs` 与 `src/lib/admin/evidence-store.mjs` 在嵌入态默认缩容 PG 池 `25->8`（6/2）、L1 `8192->1024`、读线程池 `->1`、负缓存 `4096->256`、`max_pending_mb` `512->128` 并在全 4 平台 Rust 接管时跳过 Node 捕获定时器。
  - **P1-2 cgroup 批读、P1-4 遥测 diff 与 P1-7 `web-dist` 缓存**：`src/lib/vm/docker-slot-memory.mjs` 将 `readSlotCgroupStats` 合并为单次 `docker exec /bin/sh -c` 分段读取，`src/lib/vm/slot-capacity-reconciler.mjs` 改用 `runBoundedPool`（默认并发 5）；`src/lib/scheduler/scheduler-runtime.mjs` 修复 `demoteToStandby()` 停定时器、增加 `#telemetryInFlight` 防重入与节点级 diff / `45s` 全量心跳 / `30s` auto-tier 节流并扩展 `omitDynamicQuota` 至全 4 平台，`src/lib/vm/vm-registry.mjs` 改用 `readJsonParsedCached` 与浅拷贝；`src/lib/http/web-dist.mjs` 为 `/v1`/`/v1beta`/`/health*`/`/api`/`/internal`/`/admin`/`/` 零 `statSync` 跳过并提供有界内存索引（最多 32 目录）、弱 ETag 304 与 gzip 协商；配套 `test/unit/{docker-slot-memory,gemini-panel-evidence,graceful-shutdown,pg-sql-compat,scheduler-codex-quota-snapshot,slot-capacity-reconciler,vm-file,web-dist}.test.mjs` 补齐 98 项断言。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Rust 或 Go 改动。
- **验证**：
  - `#3208` GitHub Actions `ci`（`changes` / `ci` / `pg-redis-integration` / `Devin Review`）全绿；独立只读复核在 PG18 + Redis 8 + `KIN_SCHEDULER_BIN` 下完成全仓 `node --check`、19 文件 `biome check`、`npm run test:ci`（13/13，277/277）、8 份修改单测（98/98，Node 22/24 双版本）、101 个关联单测基线对照及手破验证（`#issuecomment-7474692202`）。
  - 发版分支 `chore/release-v2.0.24` 在 `/mnt/x/vm2api-wt-rel-224` 核对 `git log --first-parent --oneline v2.0.23..origin/dev`（仅 `1798b74d4`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel224-payload --skip-os` 与 `--dest /tmp/rel224-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337-ssot, 24 files)`）。
  - 未运行项：全量 552 份 `test:unit`、`test:e2e`、`web/`、Rust/Go 门禁、ARM64 原生构建、`ph24` 线上实测及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（全平台镜像打包由 `release.yml` 执行）。

## 2.0.23 — 2026-12-07 · 暴露仅限 Gemini 的 /responses/compact 并支持主流 CLI 压缩请求转发（#3193）

这一版只含 1 个 Gemini 压缩端点与多 CLI 转发对齐合并（#3193，`ad0225569`）。

- **暴露仅限 Gemini 模型与 `GeminiCrag` 通道的 `/responses/compact` 并转发主流 CLI 压缩请求（14 文件）**（#3193）：
  - **端点门禁与共享契约**：在 Rust 网关（`scheduler/{Cargo.lock,crates/gateway-proto/{Cargo.toml,src/wire/{openai_chat,openai_responses}.rs},crates/gateway-platform/src/gemini_native.rs,crates/gateway-bin/src/proxy.rs,crates/gateway-upstream/src/{lib,unified}.rs}`）与 Node 控制面（`src/{server.mjs,lib/gemini/{direct-client,routes,scheduler}.mjs,lib/protocol/gemini-convert.mjs}`、`test/unit/gemini-host.test.mjs`）暴露 `POST /v1/responses/compact` 与 `POST /responses/compact`，严格限定仅对路由至 `craggemini` 的 Gemini 模型开放（非 Gemini 模型或非 `GeminiCrag` 通道均返回 `404 unsupported_endpoint`）。
  - **多 CLI 压缩编解码与回退**：对齐 `cmp_v1:<base64url>` 编解码、`object: "response.compaction"` 响应渲染、工具剥离与会话隔离（`x-craggemini-compact: 1`、`x-craggemini-session-ephemeral: 1`），识别并转发 Claude Code / Codex CLI / OMP / OpenCode / Gemini CLI 压缩请求至 `craggemini`（对应 CF R2 `payload-2026.12.07-gemini-0.6.16`），并在旧内核 `/responses/compact` 返回 404 时平滑回退 `/messages`。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`；在线 Gemini 安装动态解析最新 semver 载荷 `payload-2026.12.07-gemini-0.6.16`）；控制面与 Rust 二进制随 `release.yml` 重编发布。
- **验证**：
  - `#3193` GitHub Actions `ci`（`changes` / `ci` / `Devin Review`）全绿；独立复核在 PG18 + Redis 8 下完成 6 文件 `node --check` + `npx biome check`、Rust 1.86.0 `cargo fmt --check` / `clippy` / `cargo test --workspace --locked`（424 passed）、`npm run build:scheduler && npm run test:ci`（13/13）、`gemini-convert.test.mjs`（69/69）、`gemini-host.test.mjs`（56/56）及 Node/Rust 两项门禁手破验证（`#issuecomment-7474114015`）。
  - 发版分支 `chore/release-v2.0.23` 在 `/mnt/x/vm2api-wt-rel-223` 核对 `git log --first-parent --oneline v2.0.22..origin/dev`（仅 `ad0225569`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel223-payload --skip-os` 与 `--dest /tmp/rel223-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337-ssot, 24 files)`）。
  - 未运行项：全量 552 份 `test:unit`、`test:e2e`、`web/`、ARM64 原生交叉构建、`ph24` 线上实测及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（全平台构建与镜像发布由 `release.yml` 执行）。

## 2.0.22 — 2026-12-07 · 消除控制面第 1 批同步 IO、句柄泄漏与轮询风暴（#3188）

这一版只含 1 个 Node 控制面性能与泄漏治理合并（#3188，`ec4229bf0`）。

- **消除第 1 批控制面同步 IO、内存/句柄泄漏与轮询风暴（23 文件）**（#3188）：
  - **热路径缓存与异步原子写盘**：`src/lib/vm/vm-runtime.mjs` 复用 `readJsonParsedCached` 缓存 `worker.json`；`src/lib/core/security.mjs` 在 `verifyPanelSession` miss 时先比对 `stat` 签名并施加 1s fruitless miss 冷却，续期改为防抖异步 `.tmp` 原子写入（带 `saveGeneration` 与 `flushPanelSessions()` 退出刷盘）；`src/lib/db/repos/cluster-nodes-repo.mjs` 与 `src/lib/cluster/cluster-manager.mjs` 为 `cluster_node_direct_links` 增加 `_directLinksCache` + `_directLinksCacheGen` 版本校验与写路径失效；`src/lib/vm/crag-subscription.mjs` 基于 `lstatSync` 签名缓存已验签 `localRightsCache`，`src/server.mjs` 将订阅过期轮询调至 `15_000`ms。
  - **WS 背压/心跳、推送收敛与加密/容器治理**：`src/lib/vm/slot-shell.mjs` 补齐 `8MiB/1MiB` `bufferedAmount` 背压与全终端 20s 心跳/`error` 清理；`src/lib/vm/slot-desktop.mjs` 补齐 20s 心跳（3 次 miss 终止）；`src/lib/admin/pool-seat-stream.mjs` 与 `src/lib/admin/panel-routes.mjs` 将 `/api/panel/pool/stream` 收口为进程级 `createPoolSeatStreamHub` + singleflight + 5s TTL `visibleVmIds` 缓存；`src/lib/admin/api-keys.mjs` 对 `publicKeyView({ reveal: false })` 跳过非必要 AES 解密并为 `_keySnapshots`（4096 LRU）与 `rpmBuckets`（阈值 1024）增加淘汰；`src/lib/gemini/usage-probe-monitor.mjs` 改为 `runWithAbortTimeout` 透传 `AbortSignal`；`src/lib/cache/cache-client.mjs` 为 `_localLocks`（阈值 256）增加过期清理与 `close()` 清空；配套 10 份单测（`test/unit/{cluster,crag-subscription-status-latency,gemini-routing-config,key-scope,live-log-cache,panel-public-boot,security,slot-desktop,slot-shell-login-deadline,vm-runtime-replace}.test.mjs`）同步补齐回归断言。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无 `web/`、Rust 或 Go 改动。
- **验证**：
  - `#3188` GitHub Actions `ci`（run `47747201074`：`changes` / `ci` / `pg-redis-integration` / `Devin Review`）全绿；独立复核在 PG18 + Redis 8 + `KIN_SCHEDULER_BIN` 下完成全仓 `node --check`、23 文件 `biome check`、`verify-commit-evidence.mjs --strict-no-new-tests`、`npm run test:ci`（13/13）、10 份直接关联回归单测（127/127）及 `security.mjs` / `pool-seat-stream.mjs` 两处手破验证（`#issuecomment-7473693244`）。
  - 发版分支 `chore/release-v2.0.22` 在 `/mnt/x/vm2api-wt-rel-222` 核对 `git log --first-parent --oneline v2.0.21..origin/dev`（仅 `ec4229bf0`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel222-payload --skip-os` 与 `--dest /tmp/rel222-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337-ssot, 24 files)`）。
  - 未运行项：`npm run test:e2e`、`web/`、Rust/Go 门禁、ARM64 原生构建、`ph24` 线上实测及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（全平台镜像打包由 `release.yml` 执行）。

## 2.0.21 — 2026-12-07 · 支持 Google Individual quota reached 切号与显式星号全节点冷却（#3167）

这一版只含 1 个 Gemini/Rust 调度器配额冷却修复合并（#3167，`eec84817d`）。

- **修复 Google 上游 429 `Individual quota reached` 解析、切号与全节点冷却**（#3167）：
  - **长周期配额冷却解析与账号级切号**：`src/lib/gemini/direct-client.mjs` 新增 `parseRetryDurationMs` / `isIndividualQuotaReachedMessage`，将 Node 与 Python（`scripts/gemini_host_native.py`）配额冷却上限统一升至 30 天；`src/lib/gemini/error-policy.mjs` 与 `src/lib/gemini/scheduler.mjs` 将其归类为账号级 `quota_exhausted`（`cooldown_scope: "*"`），允许切号并豁免 `recordAttemptError`，同时在 `unrestAfterHealthyCheck` 保护未过期 `rate_limit_429` 冷却；`test/unit/gemini-scheduling-status.test.mjs` 补充回归用例。
  - **Rust 调度器显式 `cooldown_scope="*"` 与网关识别**：`scheduler/crates/scheduler-core/src/health.rs`（及 `tests/tier_rank_health_tests.rs`）在 `QuotaExhausted` 显式携带 `cooldown_scope == "*"` 时跳过 `model_group_cooldowns` 降级并施加全节点冷却；`scheduler/crates/gateway-upstream/{quota_headers.rs,unified.rs}` 同步识别并上报 `individual quota reached`（9 文件，0 新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337-ssot`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`）；`bin/kin-scheduler` 与控制面随 `release.yml` 重编发布。
- **验证**：
  - `#3167` GitHub Actions `ci`（run `47750023406`：`changes` / `ci` / `Devin Review`）全绿；独立复核在 PG18 + Redis 8 + 实编 `bin/kin-scheduler` 下完成 `node --check`、`npx biome check`、`py_compile` + `gemini-host-license-align.py`、Rust 1.86.0 `cargo fmt --check` / `clippy` / `cargo test --workspace --locked`、`npm run build:scheduler && npm run test:ci`（13/13）及两处手破故障注入验证（`#issuecomment-7473247190`）。
  - 发版分支 `chore/release-v2.0.21` 在 `/mnt/x/vm2api-wt-rel-221` 核对 `git log --first-parent --oneline v2.0.20..origin/dev`（仅 `eec84817d`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel221-payload --skip-os` 与 `--dest /tmp/rel221-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337-ssot, 24 files)`）。
  - 未运行项：全量 552 份 `test:unit`、`test:e2e`、ARM64 原生交叉构建、`ph24` 实测及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（全平台构建与镜像发布由 `release.yml` 执行）。

## 2.0.20 — 2026-12-07 · 更新通用载荷 cli-node 2.1.337 SSOT 对齐构建并同步 ARM64 校验（#3200）

这一版只含 1 个载荷钉选升级合并（#3200，`7682d165d`）。

- **升级通用槽位载荷至 `payload-2026.12.07-cli-node-2.1.337-ssot`**（#3200）：
  - **`deploy/payload.json` 更新**：通用 `release` 由 `payload-2026.12.07-cli-node-2.1.337` 升级至 `payload-2026.12.07-cli-node-2.1.337-ssot`，更新 `share/wrap-cli/cli-node`（`27951936` B，SHA-256 `33ce145af30eeb17c274aecd768306f76d6e94e55f3f3603696a83cb77b404d6`）；其余 11 项通用资产与 `payload-2026.12.07-cli-node-2.1.337` 保持字节级一致。
  - **`deploy/arm64-cli.json` 同步**：同步更新 ARM64 本地 CLI 的 `cli_sha256` 与 `source_sha256`（`f411c6e445c3c8b369c2b428ba3c8f23eda7a75ae239e2c06a3640da20e4ff44`）。
- **载荷与数据库**：本版无新增数据库迁移，零密钥轮换，无明文私钥/核心入库；`crag_release`（`payload-2026.12.07-crag-6.0.6`）、`crag_debian13_release`（`1.1.0`）与授权公钥钉选均未变。
- **验证**：
  - `#3200` PR CI（run `47755686356`）与 `dev` push CI（run `47756694828`、`47757104131`）全绿；独立只读复核完成 `fetch-payload.mjs --skip-os` 与 `--check --skip-os`（`24 files`）、`test_native_cli.py`（7/7）、`install-payload` / `native-cli` / `cli-node-guard` / `wrap-cli-runtime`（65/65）、`upx -t` + `readelf -V`（max `GLIBC_2.17`）+ `extract_source()`、`cli-node --version`（`2.1.337 (Claude Code)`）实测及首字节篡改手破验证（`#issuecomment-7472882682`）。
  - 发版分支 `chore/release-v2.0.20` 在 `/mnt/x/vm2api-wt-rel-220` 核对 `git log --first-parent --oneline v2.0.19..origin/dev`（仅 `7682d165d`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel220-payload --skip-os` 与 `--dest /tmp/rel220-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337-ssot, 24 files)`）。
  - 未运行项：未拉取 `--skip-os` 排除的 `crag-debian13` OS 镜像，本地发版工作树未重跑 Node/Web/Rust 全量测试集（ARM64 与完整镜像发布由 `release.yml` 执行）。

## 2.0.19 — 2026-12-07 · 放行良性 Gemini systemd drop-in 避免维护更新被误拦（#3195）

这一版只含 1 个 Gemini 宿主维护脚本修复合并（#3195，`1e00ce5b5`）。

- **允许良性 Gemini systemd drop-in 存在而不阻止维护更新/修复**（#3195）：
  - **受限校验替代一刀切拦截**：`scripts/gemini-maintenance.py` 新增 `check_service_dropins()`，替代 `operate()` 原先对非空 `DropInPaths` 的直接拒绝；逐个以 root 常规文件方式读取并解析 `DropInPaths`，放行不影响执行与信任策略的常见配置（如 `nofile.conf` 中的 `LimitNOFILE=65535:524288`、`MemoryMax`、`Environment` 等，维护流程不覆盖任何 drop-in 文件），同时继续对覆盖 `ExecStart`、`RootDirectory`、`RootImage`、非托管 `AppArmorProfile` 或不可读/非 UTF-8/非 root 属主的 drop-in 保持 fail-closed 拦截。
  - **单测与回归覆盖**：`test/deploy/test_gemini_apparmor.py` 新增 `test_operate_allows_benign_dropins_and_rejects_conflicting_dropins`，覆盖良性 drop-in 放行、原文件无篡改及 8 类冲突/异常 drop-in 拦截。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`）。
- **验证**：
  - `#3195` GitHub Actions `ci`（run `47752742657`：`changes` / `ci` / `Devin Review`）全绿；本地完成 `py_compile`、`test/deploy/test_gemini_apparmor.py`（16/16，含一刀切拒绝与放行 `ExecStart` 两项手破验证）、其余 5 个 Python 维护单测套件及 `gemini-maintenance-install-contract.test.mjs`（20/20）。
  - `ph24` 生产维护守护进程实机验证 `DropInPaths=/etc/systemd/system/vm2api-gemini.service.d/nofile.conf` 放行通过（`LIVE_DROPIN_CHECK=OK`）。

## 2.0.18 — 2026-12-07 · 将内核运行时队列满 503 识别为 kernel_busy 而非节点故障（#3148 / #2786）

这一版只含 1 个调度器错误分类修复合并（#3148，`ad3ced60a`，Refs `#2786`）。

- **将内核运行时队列满（503 `runtime_queue_full`）归类为 `kernel_busy`**（#3148）：
  - **调度器契约与 Rust 隔离策略**：`scheduler/crates/scheduler-proto/src/types.rs` 与 `tests/proto_contract.rs` 新增 `ErrorClass::KernelBusy`（wire 值 `"kernel_busy"`）；`scheduler/crates/scheduler-core/src/health.rs` 与 `tests/tier_rank_health_tests.rs` 将其纳入 `is_request_fault`（不累加 `consecutive_failures`、不触发节点/模型冷却、不进 `poison_tracker`、在 `/schedule/switch` 与 `/schedule/release` 保留 `keep_session_home` 粘性并仅在单次重试切换排除繁忙节点），`infer_error_class` 对未显式带类别的 `503` + `runtime_queue_full` 兜底推断为 `KernelBusy`（`504` 超时仍归 `Timeout`）。
  - **Node 分类与回归测试**：`src/lib/scheduler/scheduler-runtime.mjs` 的 `classifyErrorClass` 对 `runtime_queue_full` 返回 `kernel_busy`（Node 与 `bin/kin-scheduler` 同仓同发版升级）；`test/unit/upstream-error-policy.test.mjs` 与 `test/unit/failover-runner.test.mjs` 补充回归断言（76/76、132/132）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-cli-node-2.1.337`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`）；`bin/kin-scheduler` 随 `release.yml` 重编发布。
- **验证**：
  - `#3148` GitHub Actions `ci`（run `47750022248`：`changes` / `ci` / `Devin Review`）全绿；独立复核在 PG18 + Redis 8 + 实编 `bin/kin-scheduler` 下完成 `node --check`、`npx biome check`、Rust 1.86.0 `cargo fmt --check` / `clippy` / `cargo test --workspace --locked`（377 passed）、`npm run build:scheduler && npm run test:ci`（13/13，271/271）、12 份受影响单测及两处手破故障注入验证（`#issuecomment-7472285890`）。
  - 发版分支 `chore/release-v2.0.18` 在 `/mnt/x/vm2api-wt-rel-218` 核对 `git log --first-parent --oneline v2.0.17..origin/dev`（仅 `ad3ced60a`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel218-payload --skip-os` 与 `--dest /tmp/rel218-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337, 24 files)`）。
  - 未运行项：前端 `web/` 测试构建、ARM64 原生交叉构建、`ph24` 线上实测及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（全平台构建与镜像发布由 `release.yml` 执行）。

## 2.0.17 — 2026-12-07 · 更新通用载荷 cli-node 至 2.1.337 并同步 ARM64 源码校验（#3187）

这一版只含 1 个载荷钉选升级合并（#3187，`2a2b540d4`）。

- **升级通用槽位载荷 `share/wrap-cli/cli-node` 至 `2.1.337`（`payload-2026.12.07-cli-node-2.1.337`）**（#3187）：
  - **`deploy/payload.json` 更新**：通用 `release` 由 `payload-2026.12.07-codex-kernel-0.5.6` 升级至 `payload-2026.12.07-cli-node-2.1.337`，更新 `share/wrap-cli/cli-node`（`27943984` B，SHA-256 `3ad2d01408bc3245ad6db1718c0b4f97e4d9136a2d8c0e69f216ca9b27a3ce84`）；其余 11 项通用资产与 prerelease digests 保持不变。
  - **`deploy/arm64-cli.json` 同步**：同步更新 ARM64 本地 CLI 的 `cli_sha256` 与 `source_sha256`（`eb41cc6679e14649a254eb191bdd7a75dce66e836082ad544e655a28a466b96e`）。
- **载荷与数据库**：本版无新增数据库迁移，零密钥轮换，无明文私钥/核心入库；`crag_release`（`payload-2026.12.07-crag-6.0.6`）、`crag_debian13_release`（`1.1.0`）、`crag_authorization` 与 `geminiPublicKeyPin` 均未变。
- **验证**：
  - `#3187` GitHub Actions `ci`（`changes` / `ci` / `Devin Review`）全绿；独立复核完成 `impact-tests`、`fetch-payload.mjs --skip-os` 与 `--check --skip-os`（`24 files`）、`test_native_cli.py`（7/7）、`install-payload` / `native-cli` / `cli-node-guard` / `wrap-cli-runtime`（65/65）、6 个非 PG 核心单测、`upx -d` + `readelf -V`（max `GLIBC_2.17`）+ `extract_source()` 往返校验、`cli-node --version`（`2.1.337 (Claude Code)`）实测及 SHA-256 篡改手破验证（`#issuecomment-7471922626`）。
  - 发版分支 `chore/release-v2.0.17` 在 `/mnt/x/vm2api-wt-rel-217` 核对 `git log --first-parent --oneline v2.0.16..origin/dev`（仅 `2a2b540d4`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel217-payload --skip-os` 与 `--dest /tmp/rel217-payload --check --skip-os`（`payload ok (payload-2026.12.07-cli-node-2.1.337, 24 files)`）。
  - 未运行项：未拉取 `crag-debian13` OS 镜像（`--skip-os`），本地发版工作树未重跑全量 Node/Web/Rust 测试集（ARM64 与全平台镜像发布由 `release.yml` 执行）。

## 2.0.16 — 2026-12-07 · 对齐 test/unit/gemini-scheduling-status.test.mjs 的 test-chat 闭环回环契约（#3182）

这一版只含 1 个单元测试契约对齐修复合并（#3182，`e0d6714fe`）。

- **对齐 `panel test-chat` 闭环回环单元测试契约**（#3182）：
  - **测试契约对齐**：`#3141` 移除 `src/lib/gemini/routes.mjs` 非回环 `callHost('test-chat')` 降级路径后，`test/unit/gemini-scheduling-status.test.mjs`（L1765–1820）仍构造未配置 `testChatLoopback` 的 `directPanel` 并断言 `200` 与 `409 gemini_model_unavailable`，导致基线失败；本次将无 `testChatLoopback` 分支更新为 fail-closed 断言 `503 gemini_loopback_unavailable` 且零调用 `callHost('test-chat')`，并将 `no-such-model` 的 `409 gemini_model_unavailable` 断言移至配置了 `testChatLoopback` 的 `loopbackPanel` 分支之后（0 运行时代码改动）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-codex-kernel-0.5.6`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3182` GitHub Actions `ci`（run `47744209990`：`changes` / `ci` 含 `test:ci` 13/13 与 `gemini-scheduling-status.test.mjs` 26/26 / `Devin Review`）全绿；独立核查完成 `npx biome check`、`node --check`、`node --test test/unit/gemini-scheduling-status.test.mjs`（26/26）及 `!loopbackTarget` 守卫手破验证（`#issuecomment-7471509193`）。
  - 发版分支 `chore/release-v2.0.16` 在 `/mnt/x/vm2api-wt-rel-216` 核对 `git log --first-parent --oneline v2.0.15..origin/dev`（仅 `e0d6714fe`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel216-payload --skip-os` 与 `--dest /tmp/rel216-payload --check --skip-os`（`payload ok (payload-2026.12.07-codex-kernel-0.5.6, 24 files)`）。
  - 未运行项：全量 `npm run test:unit` / `test:e2e` / `web` / `cargo test` 及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（OS 镜像与多架构发布由 `release.yml` 执行）。

## 2.0.15 — 2026-12-07 · 补齐 Rust mode=all 数据面 4 处 Parity 缺口（#3183）

这一版只含 1 个 Rust 统一网关 `mode=all` 数据面行为补齐合并（#3183，`ba6687282`）。

- **补齐 Rust `mode=all` 数据面 4 处与 Node 入口的 Parity 缺口**（#3183）：
  - **Master Key 与 Panel 会话鉴权**：`scheduler/crates/gateway-store/src/auth.rs` 与 `lib.rs` 新增常量时间 `VM2API_API_KEY` / `KIN_API_KEY` Master Key 鉴权与基于 mtime 缓存的 `data/panel-sessions.json`（`kin-panel-*`）会话校验（admin 映射 `role="master"`、普通用户映射 `role="panel_user"`，合成键跳过 `api_keys` 计费写库）；`gateway-bin/src/proxy.rs` 补齐 `x-panel-token` 与 `Cookie: kin_panel_token` 提取；`gateway-upstream/src/unified.rs` 将 `panel_diagnostics` 接入 `is_admin_diagnostic` 与 `pin_node_key`。
  - **全局令牌桶限流**：`gateway-bin/src/config.rs`、`proxy.rs` 与 `main.rs` 新增与 `src/lib/core/security.mjs` 对齐的 `GatewayRateLimiter`（`KIN_RATE_CAP` 默认 `60`、`KIN_RATE_REFILL` 默认 `1.0`/s、`rate_capacity_explicit` 与 10,000 桶回收淘汰；面板会话始终限流，Master Key 仅在显式配置 `KIN_RATE_CAP` 时限流，托管 Key 遵循自身面板配额，超限返回 429 `gateway_rate_limit` + `Retry-After`）。
  - **`/v1/messages/count_tokens` 开关与上游转发**：`gateway-upstream/src/unified.rs` 与 `crag_uds.rs` 强制校验 `routing.compatibility.count_tokens === true`（默认关闭返回 404）；开启后按 peek-only（不改粘性、不计费）转发至 CRAG `/internal/v1/messages/count_tokens` 或 Anthropic API-Direct `/v1/messages/count_tokens?beta=true`，仅在上游返回 404/405/501 时回退本地估算。
  - **上游 400 Refusal 回写 Risk DB 与 `RawSseFastPath` 整合**：`gateway-risk/src/pre_dispatch.rs` 新增 `classify_upstream_400_error` 与 `PreDispatchGate::record_upstream_400_refusal_or_session_ban`（按类别写 `record_violation` + 10m `record_session_ban` 并即时清 `ban_cache`，豁免账号/鉴权/计费/模型/上下文超限/状态引用失效等非污染类 400）；`unified.rs` 接通 `self.config().native_handoff_v1` 并在同协议 Anthropic SSE 流式路径整合 9 门禁 `evaluate_raw_sse_fast_path_parity` + `SseStreamProcessor(RawFastPath)`，不满足门禁时平滑回退既有 `FlatStreamEvent` 管线。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-codex-kernel-0.5.6`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），开源宿主二进制随 `release.yml` 重新构建。
- **验证**：
  - `#3183` `dev` GitHub Actions `ci`（run `47744272178`）全绿；合并前已完成 `RUSTUP_TOOLCHAIN=1.86.0 cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked` 及 `is_count_tokens_enabled` 故障注入 Broken-by-hand 复验。
  - 发版分支 `chore/release-v2.0.15` 核对 `git log --first-parent --oneline 8b729511a..origin/dev`（仅 `#3183` `ba6687282`），并执行 `node scripts/fetch-payload.mjs --dest /tmp/rel215-payload --skip-os` 与 `--check --skip-os` 核验载荷完整性。
  - 未运行项：发版元数据分支仅修改 `VERSION` 与 `CHANGELOG.md`，本地未重复执行 Node/Web/Go/Rust 全量测试集及 `--skip-os` 之外的 OS 镜像拉取校验（控制面与多架构镜像打包由 `release.yml` 执行）。

## 2.0.14 — 2026-12-07 · 补齐 CRAGGemini access_pass 画布入口与买家视角预览（#3181）

这一版只含 1 个前端画布交互补全合并（#3181，`c20056091`）。

- **补齐 CRAGGemini `access_pass` 画布入口与买家视角预览**（#3181）：
  - **协议类型扩展**：`web/src/features/billing/crag-preview-protocol.ts` 的 `PreviewEdit` 补充 `access_pass` 内联编辑消息类型（`name` / `description`）。
  - **画布交互补齐**：`web/src/features/billing/crag-preview.tsx` 新增「买家视角预览」切换（新用户需开通使用权 / 老用户豁免门槛）、使用权名称与说明内联编辑、价格聚焦触发（`crag-preview:focus` `sku: 'access_pass'`），以及新用户视角下云端鉴权下载区「未解锁 · 需先开通使用权门槛」引导按钮（点击直达 `access_pass` 配置）。
  - **回归测试**：`web/src/features/billing/crag-preview.test.tsx` 与 `web/src/features/billing/crag-preview-channel.test.tsx` 补充未解锁下载引导、老用户豁免视角及 `access_pass` 双向 `postMessage` 协议单测。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.07-codex-kernel-0.5.6`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3181` `dev` GitHub Actions `ci`（run `47742775329`）与 `pr-rerun`（run `47742953192`）全绿；合并前复核完成 `prettier` / `eslint`（0 errors）、`vitest run crag-preview*.test.tsx`（2 files, 51/51）、`pnpm -C web test:ci`（9 files, 113/113）、`typecheck`、`build`、`target: 'access_pass'` 改错手破验证及 `ph24:/var/www/canvas.fkcodex.com` 实测（`canvas.vm2api.org` 联动 `crag-auth` `8790` / `crag-auth-gemini` `8792`）。
  - 发版分支 `chore/release-v2.0.14` 在 `/mnt/x/vm2api-wt-rel-214` 核对 `git log --first-parent --oneline v2.0.13..origin/dev`（仅 `c20056091`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel214-payload --skip-os` 与 `--dest /tmp/rel214-payload --check --skip-os`（`payload ok (payload-2026.12.07-codex-kernel-0.5.6, 24 files)`）。
  - 未运行项：后端 Node/Go/Rust 全量测试及 `--skip-os` 之外的 OS 镜像拉取校验未在本地运行（本次仅改动 4 个前端画布文件，控制面与多架构镜像打包由 `release.yml` 执行）。

## 2.0.13 — 2026-12-07 · 对齐 deploy/payload.json 中 kin-codex-kernel v0.5.6 与静态重编 kin-worker（#3177）

这一版只含 1 个槽位载荷钉选对齐合并（#3177，`d7a26dcc9`）。

- **更新通用槽位载荷至 `payload-2026.12.07-codex-kernel-0.5.6`**（#3177）：
  - **`bin/kin-codex-kernel` 升至 `v0.5.6`**：将 `deploy/payload.json` 中 `bin/kin-codex-kernel` 由 `v0.4.10`（`443067cf…`）更新至 `v0.5.6`（`7b5b2ddf05cc24d48bf959cd3b24b8d9f0bee800`，linux-amd64，`16393488` B，SHA-256 `871b6d61b9b26950d08e8ba16a096e72accf9c72ef31b4dc45940571d7dfd26c`，最高符号版本 `GLIBC_2.34`），对齐 Realtime/Live 三端点与 Guardian sampler 安装 ID 标头边界并兼容 ABI 1 / ABI 2。
  - **`bin/kin-worker` 静态重编对齐**：基于最新 `worker/` 源码（含 `770971c95` OAuth 凭据 SSOT 收口）以 `CGO_ENABLED=0 GOOS=linux GOARCH=amd64` 纯静态构建 `bin/kin-worker`（`16324262` B，SHA-256 `fdc01d4aefb8bd9b263e763926e771034fd9da3afbef2a3d8507523a50d7331d`，零动态依赖）。
- **载荷与数据库**：本版无新增数据库迁移；`deploy/payload.json` 通用 `release` 更新为 `payload-2026.12.07-codex-kernel-0.5.6`（零密钥轮换，其余 10 项通用二进制/glibc239、`crag_release` `payload-2026.12.07-crag-6.0.6`、`crag_debian13_release` `1.1.0` 与 `deploy/arm64-cli.json` 均逐字节未变）。
- **验证**：
  - `#3177` `dev` GitHub Actions `ci`（run `47740581192`：`changes` / `ci` / `Devin Review`）全绿；独立验证覆盖 `(cd worker && go test -race -count=1 ./...)`（8/8 packages PASS）、`readelf -V` / `check-x86-deps.py`（13 个可执行文件依赖闭包全过）、`install-payload.test.mjs`（4/4）、`fetch-default-gemini-pins.py`（15/15）、`gemini-host-license-align.py` 及单字节篡改 Broken-by-hand 故障注入验证（`#issuecomment-7470533342`）。
  - 发版分支 `chore/release-v2.0.13` 核对 `git log --first-parent --oneline 922f3fa6d..origin/dev`（仅 `#3177` `d7a26dcc9`），并执行 `node scripts/fetch-payload.mjs --dest /tmp/rel213-payload --skip-os` 与 `--dest /tmp/rel213-payload --check --skip-os`（`payload ok (payload-2026.12.07-codex-kernel-0.5.6, 24 files)`）。
  - 未运行项：本地发版工作树未重复执行全量 Node/Web/Rust 测试集与 `--skip-os` 之外的 OS 镜像拉取校验；控制面与多架构镜像打包由 `release.yml` 执行。

## 2.0.12 — 2026-12-07 · 对齐 Rust 统一网关 Anthropic / Google WAF 清洗、防纠偏与 429 隔离策略（#3172）

这一版只含 1 个 Rust 统一网关数据面行为对齐修复合并（#3172，`87882d39f`）。

- **Rust 统一网关 Anthropic 与 Google/Gemini 数据面行为对齐**（#3172）：
  - **Anthropic 路线**：在 `scheduler/crates/gateway-{platform,proto,sanitize,upstream}`（`cc_native.rs`、`api_direct.rs`、`inbound.rs`、`wire/anthropic.rs`、`anthropic.rs`、`unified.rs` 等）按值级紧凑序列化校验官方 `2.1.337`（兼容缩进 JSON 与多轮历史），接入 `routing.anthropic.brand_sanitizer` 动态规则、真实 `virtual_cwd`、5 种池级 `SystemPromptMode`、Sticky Beta 400 学习与有界同槽剥离重试、全路径 `ClaudeUpstreamEventDecoder` 账号级签名绑定、非流式 `1h/5m` 缓存明细与 `service_tier` 对齐，并保持 `AnthropicApiDirect` 100% 硬豁免与切流门禁对称。
  - **Google/Gemini 路线与 429 隔离**：在 `gemini_native.rs`、`wire/gemini.rs`、`gemini_waf.rs`、`gateway-risk/{jev_protocol,pre_dispatch,rules}.rs`、`gateway-store/{models,risk_store,runtime_view,traits}.rs`、`gateway-upstream/{failover,lib,unified}.rs` 与 `gateway-bin/{src/proxy.rs,tests/e2e_gateway_integration.rs}` 对齐 `routing.compatibility.craggemini_*` 与 `routing.gemini.waf_sanitizer` 规则，递归清洗 `tools` 描述与历史 `tool_result` 嵌套载荷且对 Turn 2+ 用户正文与代码块零误伤，支持 `nano-banana-2` 与 `acp_policy` 默认 `truncate`（4MiB OOM 保护），修复 `/v1beta/models/*` 跨池模型族判定，恢复 `GeminiApiDirect` 100% 字节透明，并为 `GeminiCrag` 上游 429 补齐立即止损（禁止跨号切槽）、无状态 `gemfp_<24hex>` 指纹与 SQLite/PG 双端 10 分钟 Google 通道隔离会话封禁（`400 refusal_guard` + `x-should-retry: false`，不波及 Claude/Codex）。
  - **KV-Cache 前缀稳定性**：接入 `#3106` `SanitizerPrefixCache` 两阶段 `prepare -> confirm` 提交并对 `FlatItem.cache_ttl` 剥离哈希与动态回填；默认切流开关（`KIN_RUST_DATAPLANE_MODE` / `KIN_RUST_DATAPLANE_PLATFORMS`）仍保持 `off`，不改动 `Cargo.toml` / `Cargo.lock` / Node / Web / Go 代码。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`）；仅改动 21 个 `scheduler/crates/gateway-*` Rust 源文件（由 `release.yml` 重编控制面与多架构镜像）。
- **验证**：
  - `#3172` `dev` GitHub Actions `ci`（run `47737322289`：`changes` + `ci` 含 `backend syntax` / `backend tests` / `Rust scheduler checks`）全绿；独立验证覆盖 Rust 1.86.0 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`（10 crates 0 warnings）、`cargo test --workspace --locked`（10 crates 全绿）、`wave3` 跨池手破故障注入验证，以及 `kin-gateway` 沙箱 4 组 26 项协议回放抓包实测（26/26 PASS，`#issuecomment-7469942327`）。
  - 发版分支 `chore/release-v2.0.12` 在 `/mnt/x/vm2api-wt-rel-212` 核对 `v2.0.10..origin/dev` 仅含 `#3158`、`#3172` 与 `#3173`、`git merge-tree --write-tree origin/main origin/dev` 零冲突，并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel212-payload --skip-os` 与 `--dest /tmp/rel212-payload --check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：本地未重跑 Node/Web/Go 测试集与 ARM64 交叉编译，线上流量默认未开启 Rust 数据面切流；ARM64 与全平台镜像发布由 `release.yml` 执行。

## 2.0.11 — 2026-12-07 · 统一通过 mergeLogErrorDetails 合并写入 logBag.error_details，避免首次上游 400 覆盖惩罚分类（#3158 / #3144）

这一版只含 1 个协议错误日志字段合并修复（#3158，`790d6ad29`，Refs `#3144`）。

- **统一合并写入 `logBag.error_details`**（#3158）：
  - **单一真源导出与 5 处收口**：`src/lib/protocol/intercept-gate.mjs` 导出既有 `mergeLogErrorDetails(logBag, patch)`；`src/lib/protocol/handle-protocol.mjs` 将 `mapProtocolClientError`（`error_details` 与 `scheduler_unavailable` 分支）、`sendApiSchedulerError`、流式错误分支及 `writeGateBlockResponse` 共 5 处直接赋值或手写展开统一改用 `mergeLogErrorDetails`，保留 `afterHop` / `recordUpstream400SessionBlock` 先行写入的 `upstream_400_category`、`upstream_400_action`、`punishment` 字段，避免首次上游 400 日志覆盖风控分类与惩罚标记。（兄弟文件 `src/lib/protocol/handle-codex.mjs` 留待后续单 PR 跟进。）
  - **回归测试**：`test/unit/outbound-log-envelope.test.mjs` 新增首次上游 400 保留 `recordUpstream400SessionBlock` 字段的回归用例（非流式与流式分支，42/42 全过）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3158` GitHub Actions `ci`（run `47723523574`：`changes` / `ci` / `Devin Review`）全绿；独立复核在 PG18 + Redis 8 + `KIN_SCHEDULER_BIN` 下完成 `node --check`、`biome check`、`impact-tests`、`npm run test:ci`（13/13 文件，含 `outbound-log-envelope.test.mjs` 42/42 与 `errors-map.test.mjs` 51/51）、53 份关联单测基线对照（0 回归）及 3 处手破故障注入验证（`#issuecomment-7470046049`）。
  - 发版分支 `chore/release-v2.0.11` 在 `/mnt/x/vm2api-wt-rel-211` 核对 `git log --first-parent --oneline v2.0.10..origin/dev`（仅 `790d6ad29`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel211-payload --skip-os` 与 `--dest /tmp/rel211-payload --check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 552 份 `npm run test:unit`、其余 28 份 `npm run test:e2e`、ARM64 构建、线上 `ph24` 实测及 `--skip-os` 之外的 OS 镜像拉取校验未运行。

## 2.0.10 — 2026-12-07 · 删除临近闸线单账号单飞的未实施说明文案（#3138 / #2791）

这一版只含 1 个文档与前端说明文案对齐合并（#3138，`5ec047657`，Refs `#2791`）。

- **删除未实施的临近闸线单账号单飞承诺**（#3138）：
  - **文档与面板文案对齐**：`docs/API.md`（L548）与 `docs/PANEL_API.md`（L495）改写为仅描述已实现行为（已入座会话留在本 VM、新会话不再优先开到本 VM、大额冷请求保护）并明写此区不额外限制同账号并发；`web/src/features/settings/quota-tier-pane.tsx`（L285、L315）同步移除「闸线超出量」「临界带宽」两处单飞描述。
  - **M3 对齐矩阵更新**：`docs/scheduler-m3-parity.md`（L72）将 `quota_band_inflight` 状态从“丢失，未修”更新为“有意不实施”并标注源码依据（`src/lib/pool/account-quota.mjs` 中 `tryAcquire` 无生产调用方，`scheduler/crates/scheduler-core/src/admission.rs` 中 `in_draining_band` 仅用于 `guard_large_cold`；不删既有死代码，不改运行时行为）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3138` GitHub Actions `ci`（run `47715394464`：`changes` / `ci` / `Devin Review`）全绿；独立复核完成 `impact-tests`、`pnpm -C web exec prettier --check` / `eslint` / `test:ci`（9/9，112 tests）/ `vitest run settings-routing-audit.test.tsx`（26/26）/ `typecheck` / `build`、`git merge-tree --write-tree HEAD ea6adc1d1` 零冲突校验、`git grep` 残留扫描与回退/格式破坏手破验证（`#issuecomment-7469752247`）。
  - 发版分支 `chore/release-v2.0.10` 在 `/mnt/x/vm2api-wt-rel-210` 核对 `git log --first-parent --oneline v2.0.9..origin/dev`（仅 `5ec047657`），并执行 `node scripts/fetch-payload.mjs --dest /tmp/rel210-payload --skip-os` 与 `--dest /tmp/rel210-payload --check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 `npm run test:unit` / `test:ci`、Rust `cargo test`、全量前端测试、线上 `ph24` 实测及 OS 镜像拉取校验未运行。

## 2.0.9 — 2026-12-07 · 对齐 usage_passthrough_presets 与 daily_session_gate 过时说明文案（#3136 / #2511 / #2793）

这一版只含 1 个文档与前端说明文案对齐合并（#3136，`02d64546e`，Refs `#2511`、`#2793`）。

- **对齐 `usage_passthrough_presets` 与 `daily_session_gate` 说明文案**（#3136）：
  - **`usage_passthrough_presets` 扣减说明对齐**：`docs/PROTOCOL.md` 更正过时表述，明确缺 map/key 时默认关闭（无动作），开启后遮罩回包泄露的注入系统提示词并从对外 `usage`、用户计费与 `usage_logs` 扣除注入 token（保留调用方 `system` 与 `request_attempts` 原始 `usage`）。
  - **`daily_session_gate` 子代理限制对齐**：`docs/PANEL_API.md`（L369）与 `web/src/features/settings/quota-tier-pane.tsx`（L526）更正过时表述，与 `scheduler/crates/scheduler-core/src/admission.rs`、`src/lib/pool/daily-session-gate.mjs` 运行时一致——子代理新会话与普通临时探测同样受限，仅已有会话续接、管理员诊断与服务端 `summary_fork` 续接放行。（不改运行时代码与默认值；`docs/PANEL_API.md` 第 229 行 `quota_override.daily_session_limit` 末尾残留说明留待后续单 PR 收口。）
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3136` GitHub Actions `ci`（run `47715372559`：`changes` / `ci` / `Devin Review`）全绿；独立复核完成 `impact-tests`、`pnpm -C web exec prettier --check` / `eslint`（0 errors）/`test:ci`（9/9，112 tests）/`vitest run settings-routing-audit.test.tsx`（26/26）/`typecheck`/`build`（4552 modules），以及 `QuotaSummary` Broken-by-hand 故障注入验证（`#issuecomment-7469396248`）。
  - 发版分支 `chore/release-v2.0.9` 在 `/mnt/x/vm2api-wt-rel-209` 核对 `git log --first-parent --oneline v2.0.8..origin/dev`（仅 `02d64546e`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel209-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 `npm run test:unit` / `test:ci`、Rust `cargo test`、全量前端测试、线上 `ph24` 实测及 OS 镜像拉取校验未运行。

## 2.0.8 — 2026-12-07 · 移除失效的 gemini.failover.account_cooldown_ms 配置项与设置滑块（#3137 / #2993）

这一版只含 1 个前后端死配置清理合并（#3137，`d8bef985a`，Refs `#2993`）。

- **移除无消费方的 `gemini.failover.account_cooldown_ms` 配置与前端滑块**（#3137）：
  - **后端配置清理与向后兼容剥离**：`src/config/routing.json` 与 `src/lib/gemini/routing-config.mjs` 移除 `account_cooldown_ms` 默认值；`normalizeGeminiRouting` 与 `mergeGeminiRouting` 在读取和合并旧持久化配置时静默剥离遗留 `account_cooldown_ms`，`validateGeminiRoutingPatch` 对遗留字段不报错同时保持 `quota_cooldown_ms` 区间（`5_000..3_600_000`）校验。
  - **前端类型与设置面板清理**：`web/src/types/panel-routing.ts` 与 `web/src/features/settings/gemini-config-pane.tsx` 移除 `account_cooldown_ms` 及 `id="gemini-account-cooldown"` 滑块（冷却网格收口为 `sm:grid-cols-2`）。
  - **单测并入（零新增测试文件）**：断言并入既有 `test/unit/gemini-routing-config.test.mjs`（9/9）与 `web/src/features/settings/gemini-config-pane.test.tsx`（7/7）；全仓 `git grep` 确认 `src/`、`web/`、`scheduler/`、`docs/`、`scripts/` 无残留引用。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3137` GitHub Actions `ci`（run `47715383646`：`changes` / `ci` / `Devin Review`）全绿；独立复核完成 `impact-tests`、`node --check`、Biome、`gemini-routing-config` 等 4 组 Gemini 单测（43/43）、6 组非 PG CI 单测（129/129）、Web Prettier / ESLint / `test:ci`（112/112）/`gemini-config-pane`（7/7）/`typecheck`/`build` 及 2 路 Broken-by-hand 故障注入（`#issuecomment-7469045575`）。
  - 发版分支 `chore/release-v2.0.8` 在 `/mnt/x/vm2api-wt-rel-208` 核对 `git log --first-parent --oneline v2.0.7..origin/dev`（仅 `d8bef985a`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel208-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：无 DB/无 `kin-scheduler` 隔离复核中 7 份依赖 PG/Rust 的 `test:ci` 文件（已在 GitHub `ci` 通过）、全量 `npm run test:unit` / `test:e2e`、线上 `ph24` 交互实测、ARM64 构建及 OS 镜像拉取校验未运行。

## 2.0.7 — 2026-12-07 · 适配 CRAGGemini 预览画布到一次性买断使用权与按月扩展槽位（#3151）

这一版只含 1 个前端 CRAGGemini 静态预览画布对齐合并（#3151，`9acefc19c`）。

- **CRAGGemini 预览画布适配一次性买断使用权、按月扩展槽位与一键安装下载**（#3151）：
  - **协议校验扩展**：`web/src/features/billing/crag-preview-protocol.ts` 新增 `validAccessPass` 校验可选 `commerce.access_pass`（`enabled`、`amount_minor >= 1`、`bonus_slots >= 0`、`bonus_days >= 1`、可选 `name <= 120` / `description <= 500`），与 `src/lib/admin/crag-shop-supplier.mjs` 契约一致，缺省时兼容旧草稿。
  - **预览画布 UI 对齐 `#3096` 与 `#3126`（零新增 Hook、零网络请求）**：`web/src/features/billing/crag-preview.tsx` 适配顶部 KPI 条、老用户豁免视角、首次开通使用权卡片 `onPick('access_pass')`、一次结账与月度扩展槽位试算/优惠码整单抵扣说明、`!accessPass` 判空兜底，并将 CRAGGemini 云端鉴权下载区同步更新为「一键下载并安装到系统」与「下载完整安装包 (.tar.gz)」。
  - **单测并入（零新增测试文件）**：回归断言并入既有 `web/src/features/billing/crag-preview.test.tsx`（39/39）与 `web/src/features/billing/crag-preview-channel.test.tsx`（12/12）；未改动 `crag-shop.tsx` 及后端商城/制品下载实现。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3151` GitHub Actions `ci`（run `47719189563`：`changes` / `ci` / `Devin Review`）全部绿灯；独立复核完成 `impact-tests`（`web` 层 3 关联单测）、Prettier / ESLint（0 errors, 0 warnings）、`pnpm -C web test:ci`（9/9，113 tests）、`vitest run src/features/billing/`（13/13，184 tests）、`pnpm -C web typecheck`、`pnpm -C web build`（16.54s，产出 `crag-preview-CWyLALX0.js`）、`verify-commit-evidence.mjs --strict-no-new-tests` 路径守卫以及 2 路 Broken-by-hand 故障注入（`#issuecomment-7468738224`）。
  - 发版分支 `chore/release-v2.0.7` 在 `/mnt/x/vm2api-wt-rel-207` 核对 `git log --first-parent --oneline v2.0.6..origin/dev`（仅 `9acefc19c`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel207-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 `web` 其余单测、Playwright E2E、后端 Node/Go/Rust/ARM64 测试、`ph24`/`crag-auth` 远端 `canvas.vm2api.org` 真机联调及 OS 镜像拉取校验未运行。

## 2.0.6 — 2026-12-07 · 保持 --cap-drop ALL 边界、通过 /proc 探测 KVM 存活并在 SIGKILL 无法命中时如实提示（#3139）

这一版只含 1 个 KVM 容器停机存活探测修复合并（#3139，`67e605f8b`，Refs `#2783`；保留 `Co-authored-by: Niutopia` 并取代关闭 `#2882`）。

- **保持 `--cap-drop ALL` 零 `CAP_KILL` 边界，通过 `/proc` 探测 KVM 存活并在 `SIGKILL` 无法命中时如实记录**（#3139）：
  - **`/proc` 存活探测与超时等待**：`docker/kin-kvm/kin-kvm-entry` 保留 `pid_alive()`（优先检查 `/proc/<pid>` 与 `/proc/<pid>/stat` 非 `Z` 僵尸态，无 `/proc` 时回退 `kill -0`）及 `KIN_KVM_POWERDOWN_WAIT_SEC`（默认 `25`）/ `KIN_KVM_POWERDOWN_POLL_SEC`（默认 `1`），解决 `--cap-drop ALL` 且无 `CAP_KILL` 时 `kill -0` 对 `setpriv` 降权后的 QEMU / `virtiofsd` 返回 `EPERM` 导致 `powerdown()` 首轮即退出强杀或启动误报假死的问题。
  - **拒绝授予 `CAP_KILL` 并如实提示兜底回收**：完全撤回 `#2882` 对 `src/lib/vm/vm-runtime.mjs` 的 `CAP_KILL` 变更（本地 `buildKvmRunArgs` 与远程 `slotContainerBody` 维持 `--cap-drop ALL` 与原 6 项能力，零 `KILL`）；`powerdown()` 末尾 `kill -9` 后再次调用 `pid_alive`，若进程仍存活则如实记录 `qemu still alive after SIGKILL attempt (no CAP_KILL); container teardown will reap it`（由容器销毁回收；`cleanup()` 中对降权 `virtiofsd` 的 `kill` 保持尽力而为）。
  - **单测并入（零新增测试文件）**：回归测试并入既有 `test/unit/kvm-runtime.test.mjs`（18/18 通过，覆盖 `KVM_CAPS` 无 `KILL` 断言及 EPERM 桩下 `pid_alive` / `powerdown` 场景）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3139` GitHub Actions `ci`（run `47715407950`：`changes` / `ci` / `Devin Review`）全部绿灯；独立复核完成 `bash -n docker/kin-kvm/kin-kvm-entry`、`node --check`、Biome 检查、`node --test test/unit/kvm-runtime.test.mjs`（18/18）、关联 20 份非 PG 单测（19/20 全绿；`slot-machine-env.test.mjs` 2 条遗留 `openDatabase` 失败与本 PR 无关）及 3 路 Broken-by-hand 故障注入（`#issuecomment-7468370435`）。
  - 发版分支 `chore/release-v2.0.6` 在 `/mnt/x/vm2api-wt-rel-206` 核对 `git log --first-parent --oneline v2.0.5..origin/dev`（仅 `67e605f8b`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel206-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：真实 `/dev/kvm` + `crag-debian13` 客机停机实测、全量 552 份 `npm run test:unit`、`npm run test:e2e`、`ph24` 线上金丝雀验证及 OS 镜像拉取校验未运行。

## 2.0.5 — 2026-12-07 · 将 400 凭证刷新失败归类为 auth_error 并迁移 failover-runner 历史 PG18 单测（#3130 / #3123）

这一版只含 1 个调度错误分类修复与历史 PG18 单测迁移合并（#3130，`bdd29933a`；Refs `#3123`）。

- **400 OAuth 凭证刷新失败归类为 `auth_error` 并迁移 `failover-runner` 历史 PG18 单测**（#3130）：
  - **错误分类修复**：`src/lib/scheduler/scheduler-runtime.mjs` 的 `classifyErrorClass` 在 `auth_error` 正则新增覆盖 `credential_refresh_failed|oauth_refresh_failed|refresh_failed|invalid_refresh_token|credential_required`（位于 `timeout`/`transport`/`permanent_ban`/`overloaded529`/`quota_exhausted`/`rate_limit429` 判定之后），使预备阶段 `credential_ensure_failed: true` + `status: 400` 刷新失败正确进入节点冷却与 600s 惩罚持久化，同时保持常规 400 请求错误（如 `invalid_request_error`、`bad_request`）仍归类为 `client4xx`。
  - **回归断言与 PG18 单测迁移（零新增测试文件）**：回归测试并入既有 `test/unit/upstream-error-policy.test.mjs`（75/75）与 `test/unit/failover-runner.test.mjs`（131/131），并将 `failover-runner.test.mjs` 中 4 条仍依赖 `v2.0.0` 已移除 SQLite `createDatabase` / `StickyRouter({ dataDir })` 的历史用例迁移至 `openTestDatabase`（PG18 独立 schema）。
  - **未改边界**：未改动 `scheduler/` Rust 源码、`web/`、`worker/` 及 `deploy/payload.json`；`impact-tests` 扫出的其余 3 份未改动历史单测（`rust-kernel-health.test.mjs`、`scheduler-m3-runtime.test.mjs`、`warmup-monitor.test.mjs`）属 `origin/dev` 既有债务，留待后续清理。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3130` GitHub Actions `ci`（run `47717050981`，`changes` 11s / `ci` 2m43s，15/15 isolated test files exit 0）与独立验收全绿：完成 `node --check`、Biome 检查（3 files 0 errors）、`upstream-error-policy.test.mjs`（75/75）、PG18+Redis 8 隔离 `failover-runner.test.mjs`（131/131，含 `L2-15a real bin/kin-scheduler`）、`npm run test:ci`（13/13）、`api-scheduler`/`pool-reservation-release-race`/`pool-scheduler`（3/3）及 2 路 Broken-by-hand 故障注入（`#issuecomment-7467989192`）。
  - 发版分支 `chore/release-v2.0.5` 在 `/mnt/x/vm2api-wt-rel-205` 核对 `git log --first-parent --oneline v2.0.4..origin/dev`（仅 `bdd29933a`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel205-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 552 份 `npm run test:unit`、`npm run test:e2e`、`arm64-native-cli` 交叉编译、`pg-redis-integration`、线上 `ph24` 实机流量及 OS 镜像拉取校验未运行。

## 2.0.4 — 2026-12-07 · 封堵测试模型绕过网关链路并展示日志实际加载输入 Token（#3141）

这一版只含 1 个面板测试网关收口与日志 Token 可观测修复合并（#3141，`903b3015a`）。

- **封堵三类测试模型绕过网关直调链路，并展示实际加载输入 Token**（#3141）：
  - **Anthropic 回环与 Token 计数收口**：`src/lib/admin/vm-test-chat.mjs` 与 `src/lib/admin/panel-routes.mjs` 移除 Anthropic `runVmTestChat` 中通过 `personaMode`/`unofficial` 伪造官方 Claude Code 头及硬编码 `system[]` 的旧分支，统一仅发标准 `kin-console-test/1.0` 入站体回环 `POST /v1/messages`；`POST /api/panel/vms/:id/count-tokens` 改为回环 `POST /v1/messages/count_tokens`（经 `x-kin-pin-vm` 定向槽位并完整走 `countTokensPromptPolicy`），同步补充 `src/lib/protocol/{handle-protocol,user-count-tokens}.mjs` 配合。
  - **OpenAI（Codex）回环审计加固**：确认 `runVmTestChat` 仅回环 `POST /v1/responses` 且 master `x-kin-vm` 永不落回 API 渠道（`src/lib/pool/pool-scheduler.mjs`），补充回归断言；API 渠道测试（`anthropic-console.mjs`）保持豁免。
  - **Google（Gemini）fail-closed 移除 `callHost('test-chat*')` 与修复流预 abort**：`src/lib/gemini/{routes,scheduler}.mjs` 移除全部无回环/404 时静默降级直调 `callHost('test-chat*')` 路径，无回环/无流式传输时 fail-closed 返回 `503 gemini_loopback_unavailable` / `503 gemini_host_unavailable`，未知 `runId` 返回 `404 gemini_run_not_found`，并在 `consumeStreamResponse` / `consumePassthroughStreamResponse` 修复入口预 abort 竞态（先触发 `onAbort()` 避免断连卡至 195s）。（闭源 CRAG V4 保持不改；`scripts/gemini-host.py` 内部历史 `test-chat` RPC 保留给 Python host 单测，Node `src/` 已零调用。）
  - **日志实际加载总输入 `actualInputTokens` 展示与 PG18 单测对齐**：`src/lib/admin/request-log.mjs`、`src/lib/db/repos/usage-logs-view.mjs` 与前端 `web/src/{features/logs/{log-display.ts,virtualized-logs-table.tsx,log-detail/summary-tab.tsx},types/panel-usage-logs.ts}` 新增纯展示字段 `actualInputTokens`（聚合账面总输入、`request_attempts.usage_json` 上游原始 usage 与 Redis 实时态并经 `disjointOpenaiUsage` 去重），在日志表 `Tokens` 列与详情「总令牌数」展示并在 tooltip/详情附非计费明细，计费与闭源逻辑零改动；5 个改动后端测试文件（`gemini-host` / `gemini-routes-import-proxy` / `scheduler-m3-cutover` / `user-count-tokens` / `vm-test-chat-billing`）中的 8 个历史 DB 用例同步补齐 PG18 `openTestDatabase()`，前端同步更新 3 份 Vitest 单测（零新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3141` GitHub Actions CI run `47718783779`（`changes` 11s / `ci` 3m2s / `pg-redis-integration` 55s）与合入 `dev` 后 push CI run `47719181547` 通过；本地完成 `npm run test:ci`（13/13）、后端 4 组核心单测（106/106）、Web 3 组日志 Vitest（71/71）、`pnpm -C web test:ci`（9/9，113/113）/`eslint`/`typecheck`/`build`，以及 `callHost('test-chat')` fail-closed 与预 abort `onAbort()` 2 路 Broken-by-hand 验证。
  - 发版分支 `chore/release-v2.0.4` 在 `/mnt/x/vm2api-wt-rel-204` 核对 `git log --first-parent --oneline v2.0.3..origin/dev`（仅 `903b3015a`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel204-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：全量 552 文件 `npm run test:unit`、`npm run test:e2e`、ARM64 构建、生产机 `ph24` 实测及 OS 镜像拉取校验未运行。

## 2.0.3 — 2026-12-07 · 新增统一四协议 Rust 平铺归一化推理数据面（#3125）

这一版只含 1 个 Rust 推理数据面架构升级合并（#3125，`d7976da30`）。

- **统一四协议 Rust 平铺归一化推理数据面（默认 `off`）**（#3125）：
  - **统一中间表示与线层编解码**：新增 `scheduler/crates/gateway-ir`（`NormalizedFlatRequest`、`after_parse` 五条不变量、`AttemptDraft` 写时复制、`AttemptIdMap` 跨槽重试零污染逆映射、`FlatStreamEvent` 16 类标准事件与非流式聚合器）与 `scheduler/crates/gateway-proto/src/wire/`（Anthropic `/v1/messages`、OpenAI `/v1/responses` HTTP/WebSocket、OpenAI `/v1/chat/completions`、Gemini `:generateContent` / `:streamGenerateContent` 与三类 Token 计数端点线层解析、流式/非流式对称编码与错误本地化）。
  - **按槽前置净化与流式还原**：新增 `scheduler/crates/gateway-sanitize`（Anthropic 三轨品牌与会话净化、Codex 异源密封块过滤、Gemini WAF v2 净化、`NativeRedactor` 双向流式分片还原）与 `scheduler/crates/gateway-platform`（`CcNativeBuilder`、`CodexOAuthBuilder`、`GeminiNativeBuilder` 及物理隔离的三类 `ApiDirectBuilder`）。
  - **执行管线、风控与开关接线**：`scheduler/crates/gateway-upstream` 与 `scheduler/crates/gateway-bin` 实现有界 `zstd`/`gzip`/`deflate`/`br` 解压、远端图片 SSRF 防护物化、CRAG / Codex / CRAGGemini UDS 执行器、WebSocket `/v1/responses` 预热续接及 `KIN_RUST_DATAPLANE_PLATFORMS` 按平台平滑回退；`scheduler/crates/gateway-risk/src/jev_protocol.rs` 补齐实时 JEV 风险分类；同步更新 `scripts/docker-entrypoint.sh`（支持 `KIN_RUST_DATAPLANE_MODE=all` 与 `KIN_RUST_DATAPLANE_PLATFORMS`，与 PG18 `exit 78` 门禁共存）、`test/unit/docker-control-image.test.mjs` 与 `docs/INFERENCE.md`。
  - **默认开关不变**：`KIN_RUST_DATAPLANE_MODE` 与 `KIN_RUST_DATAPLANE_PLATFORMS` 默认均保持 `off`（`GATEWAY_ENABLED=0`），不影响现有默认 Node 数据面路由；`web/`、Go `worker/` / `api-kernel/` / `redact/` 未改动。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无外部预发布二进制改动。
- **验证**：
  - `d7976da30` 合入 `dev` 后 push CI run `47714653614` / `47714634997` 通过；提交内本地完成 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`（0 warnings across 9 crates）、`cargo test --workspace --locked`（34 test suites，372 passed，0 failed）、release `kin-gateway` + `kin-scheduler` 编译、`sh -n scripts/docker-entrypoint.sh`、`node --test test/unit/docker-control-image.test.mjs`（5/5）、`test_entrypoint_x86_probe.py`、`node --check`（498 个 `.mjs`）、6 组 sidecar/路由隔离单测、2 路 Broken-by-hand 故障注入，以及 `cli-replay` 全链路实跑 **Suites 1–6 共 115/115 PASS**（0 failed, 0 mismatched）。
  - 发版分支 `chore/release-v2.0.3` 在 `/mnt/x/vm2api-wt-rel-203` 核对 `git log --first-parent --oneline v2.0.2..origin/dev`（仅 `d7976da30`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel203-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：线上生产环境真实流量切流验证（默认开关 `off`，合入后按平台灰度开启）；`web/` 前端构建单测、Go `worker/` / `api-kernel/` / `redact/` 单测（未改动）及 OS 镜像拉取校验；离线本机未启 PG18 守护时的 `v2.0.1` Node 仓层单测与 `linux-arm64` 交叉编译由 CI / `release.yml` 覆盖。

## 2.0.2 — 2026-12-07 · 将 Google 账号纳入 JEV 范围并统一 Node/Rust 预派发默认筛选（#3133）

这一版只含 1 个风控范围与预派发对齐功能合并（#3133，`a624ec2cd`）。

- **Google（Gemini / Antigravity）账号纳入 JEV 范围并对齐 Node / Rust 预派发默认筛选**（#3133）：
  - **JEV 范围库存与平台套餐识别**：`src/lib/protocol/jev-intercept.mjs`、`src/lib/gemini/scheduler.mjs` 与 `src/lib/admin/panel-routes.mjs` 在 `GET /api/panel/jev-intercept`（`jevScopeInventory` / `jevInterceptSnapshot`）拉取 `geminiScheduler.listEnvironments()` / `catalog({ includeUnschedulable: true })` 生成 `google:all` 与 `google:<plan>`，并将 `googlePlanBucket` 扩展识别 `raw` 与 `plan_id` 中的 Google tier ID（如 `standard-tier` -> `starter`、`g1-ultra-tier` -> `ultra`）。
  - **Node / Rust 预派发默认放行与收窄双端一致**：`src/lib/protocol/{intercept-gate,unified-pre-dispatch,handle-protocol}.mjs`、`src/lib/gemini/routes.mjs`（含 OAuth/bypass 入口 `candidateAccounts` 投影）与 Rust `scheduler/crates/gateway-risk/src/pre_dispatch.rs`（Stage 5 判定）统一语义：未配置范围时 Anthropic 与 Google 默认进关卡、OpenAI 遵循「OpenAI 平台」开关；勾选套餐、`google:all` 或指定账号后按账号/候选集精确收窄（`evaluateProtocolIntercept({ preDispatch: true })` 按 `by: 'platform'` / `by: 'scope'` 跳过未命中请求）。
  - **风险面板 UI 对齐**：`web/src/features/risk/{account-scope.tsx,hard-regex-settings.tsx,model.ts}` 与 `web/src/types/panel-routing.ts` 更新 `accountInScope` 支持 `${platform}:all` 与 Google 账号范围配置。
  - **单测并入（零新增测试文件）**：回归断言直接修改并入既有 `test/unit/jev-account-scope.test.mjs`（12/12 pass，非新增独立测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3133`（`a624ec2cd`）合入 `dev` 后 push CI run `47713686409` 通过（`changes` `11s`、`ci` `4m24s`）；本地/分支完成 `node --check`、Biome 检查（8 files 0 errors）、`node --test test/unit/jev-account-scope.test.mjs`（12/12）、PG18+Redis 8 隔离 `npm run test:ci`（13/13）、`pnpm -C web test:ci`（9/9，112 tests）、`pnpm -C web typecheck`、`pnpm -C web build`（4552 modules）、Rust `1.86.0` `cargo fmt --check` / `cargo clippy --workspace --all-targets -- -D warnings` / `cargo test --workspace --locked`，以及 Google tier 映射、`evaluateProtocolIntercept({ preDispatch: true })` 与 Rust `stage5_jev_scope_allows_google_and_claude_by_default_and_filters_google_all` 边界验证。
  - 发版分支 `chore/release-v2.0.2` 在 `/mnt/x/vm2api-wt-rel-202` 核对 `git log --first-parent --oneline v2.0.1..origin/dev`（仅 `a624ec2cd`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel202-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：`npm run test:unit` 全量 552 文件与 `npm run test:e2e` 未运行；`test/unit/jev-intercept.test.mjs` 存在与本次无关的上游基线失效（`database.mjs` 已于 v2.0.0 移除 `createDatabase`）；未做线上 `ph24` 实机流量、浏览器点击回归及 OS 镜像拉取校验。

## 2.0.1 — 2026-12-07 · 新增 CRAGGemini 面板一键系统安装与完整 `.tar.gz` 安装包直接下载（#3126）

这一版只含 1 个前后端交付体验升级合并（#3126，`67bcf720c`）。

- **CRAGGemini 一键系统安装与完整 `.tar.gz` 安装包直接下载**（#3126）：
  - **后端验证打包与安全接口**：`src/lib/admin/artifact-download.mjs` 新增 `buildPurchasedCragGeminiPackage`（含纯 Node ustar tar 构建器 `buildUstarTar`、受限流读取 `readBoundedResponseBuffer` 与内嵌安装脚本 `buildCragGeminiInstallScript`）：严格校验 `GEMINI_TAG_RE`、通过 `getPurchasedArtifactBroker` 验签授权、拉取 5 个必选签名资产并校验 `manifest.json` SHA-256 与 `deploy/payload.json` 钉选 Ed25519 公钥后打包为 `craggemini-<version>-linux-amd64.tar.gz`；`src/lib/admin/artifact-routes.mjs` 新增管理员专用 `POST /api/panel/artifacts/package`（`POST`、非 master key 走 `sameOriginPost` CSRF 校验、白名单入参 `product: 'craggemini'` + `isGeminiPayloadTag(tag)`，响应 `application/gzip`、`no-store`、`nosniff` 与 `X-Artifact-*` 头）。
  - **前端一键操作收敛**：`web/src/features/wrap/artifact-download.tsx` 移除手工单文件下拉与 5 链接列表，在「订阅 CRAG → CRAGGemini」与「设置 → Gemini 维护」提供「一键下载并安装到系统」（对接 `/api/panel/gemini/maintenance/jobs`）和「下载完整安装包 (.tar.gz)」（调用 `/api/panel/artifacts/package`）；`web/src/features/wrap/craggemini-row.tsx` 传入 `showSystemInstall={false}` 避免「内核」页重复按钮；CRAG 改为一键「CF R2 专线直接下载」。
  - **兼容与后续对齐**：保留后端 `/api/panel/artifacts/link` 与 `/links` API 兼容；静态预览画布 `web/src/features/billing/crag-preview.tsx` 静态预览文案保持未改，待后续统一对齐。
  - **单测并入**：新增后端与前端断言并入既有 `test/unit/panel-kernels.test.mjs`（23/23）与 `web/src/features/settings/gemini-install-pane.test.tsx`（7/7），零新增测试文件。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3126` GitHub Actions CI（`changes` / `ci` run `47707712453` / `Devin Review` on `bca1c0f6f`）全部绿灯；独立验收完成 `node --check`、Biome 检查、PG18+Redis 8 隔离 `npm run test:ci`（13/13）及关联后端单测（54/54）、Web Prettier / ESLint / `test:ci`（9/9，112/112）/`wrap`+`billing`+`settings`（32/32，345/345）/`typecheck`/`build`、3 路 Broken-by-hand 故障注入，以及真实 Ed25519/`CRAGD1` 签发打包 `craggemini-0.6.13-linux-amd64.tar.gz`（6418 bytes）解包与 `install.sh`（`bash -n`、`--help`、非 root fail-closed、内嵌 SHA-256 清单校验）实测。
  - 发版分支 `chore/release-v2.0.1` 在 `/mnt/x/vm2api-wt-rel-201` 核对 `git log --first-parent --oneline v2.0.0..origin/dev`（仅 `67bcf720c`），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel201-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）；未运行全量 552 文件 `npm run test:unit`、`test:e2e`、`ph24` 线上 `sudo bash install.sh` 实跑及 OS 镜像拉取校验。

## 2.0.0 — 2026-12-07 · PostgreSQL 18 + Redis 8 全面切流与 SQLite 运行时退场（#3115 / #3116 / #3117 / #3124）

这一版为破坏性主版本升级，含 PG18 + Redis 8 全面切流与 SQLite 运行时退场 4 阶段连续合并（#3115 `02fc69a03`、#3116 `d254f43ea`、#3117 `b5230b21f`、#3124 `34086d2e5`）。

- **Phase 0：PG18 + Redis 8 切流护栏、Schema 隔离与测试栈**（#3115，`02fc69a03`）：
  - `deploy/install.sh` 补齐存量 SQLite 用户双向升级护栏（`--migrate-pg` / `--keep-sqlite`），冻结 `SQLITE_LAST_TAG = 'v1.5.160'`；同步补齐 `migrate-sqlite-to-pg.mjs` schema 版本门禁、面板 409 / `exit 78` 阻断、蓝绿 PG18 `lock_timeout` + `55P03` 重试。
  - 完善 ARM64 / CRAGGemini（`craggemini` schema）隔离、`verify-oauth-egress.mjs` PG18 读取及 `docker-compose.test.yml` + `test/lib/pg-test-db.mjs`。
- **Phase 1：原生异步 `pgPool` 仓储与 Tier 1/2 控制面热路径收口**（#3116，`d254f43ea`）：
  - 新增 SSOT `src/lib/db/pg/repo-helper.mjs`，为全部 17 个 Tier 1/2 仓储、`request-attempts-repo`、`usage-logs-repo`/view 及关联 store/routes 补齐原生异步 `pgPool` 方法，实现 Tier 1/2 控制面热路径 **0 `PgSyncDb` RPC**。
- **Phase 2：PG18 测试体系与冻结 SQLite 迁移种子**（#3117，`b5230b21f`）：
  - 将全部 7 份 `test:ci` DB 单测切至 `openTestDatabase()`；`test/harness.mjs` 支持 PG18 schema-per-project 隔离（含重启持久化、`VM2API_REDIS_KEY_PREFIX` 隔离与 `beforeExit` 自动清 schema）。
  - 生成冻结 `test/fixtures/sqlite-last-schema.sql` 解耦离线迁移测试与运行时，移除 `verify-pg-migration-e2e.mjs` 对 `createPgSyncDb` 的依赖。
- **Phase 3：彻底移除 SQLite 运行时、fail-closed 入口与升级门禁**（#3124，`34086d2e5`）：
  - 彻底移除控制面运行时 `node:sqlite` / `DatabaseSync`（`src/` 与 `deploy/bluegreen/` 命中数为 **0**），清理 80 份 SQLite 迁移、`sqlite-worker`/`sqlite-cleanup-worker`/`legacy-import` 及旧离线 SQLite 脚本；数据库核心、读池、指标、请求日志、备份/恢复与蓝绿护栏收口为 PG18-only（显式 `sqlite` 抛 `sqlite_removed` fail-closed）。
  - `scripts/docker-entrypoint.sh` 切换为 fail-closed `exit 78` 并输出 `--migrate-pg` / `--keep-sqlite` 恢复命令；`docker-compose.yml` 默认 `postgres` 并强制强密码变量；`src/lib/admin/release.mjs` 与 `deploy/install.sh` 冻结 `SQLITE_LAST_TAG = 'v1.5.160'` 并设置 `PG_ONLY_MIN_VERSION = '2.0.0'`；`test/lib/pg-test-db.mjs` 去除 SQLite 回退；前端 `database-overview.tsx` 与 `module-guide.tsx` 收口为 PG18 展示。（Rust `gateway-store` `rusqlite` 清理与剩余部分异步大表 repo 的 `PgSyncDb` 退场按既定规划延后至 `v2.0.x`。）
- **载荷与数据库**：`deploy/payload.json` 继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`；控制面运行时全面切换为 PostgreSQL 18 + Redis 8。
- **验证**：
  - 4 个 PR（#3115 / #3116 / #3117 / #3124）在合入前均完成各自单测、live `postgres:18-alpine` + `redis:8-alpine` 实库及 Broken-by-hand 故障注入验证；合入 `dev` 后 `origin/dev`（`34086d2e5`）CI run `47707874796`（`changes` / `ci` / `pg-redis-integration`）全部通过。
  - 发版分支 `chore/release-v2.0.0` 在 `/mnt/x/vm2api-wt-rel-200` 核对 `git log --first-parent --oneline v1.5.160..origin/dev`（仅含上述 4 条提交），并执行 `NODE_USE_ENV_PROXY=1 timeout 180 node scripts/fetch-payload.mjs --dest /tmp/rel200-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）。
  - 未运行项：`ph24` 生产环境灰度升级、实机 ARM64 镜像构建（待 `v2.0.0` `release.yml` 流水线验证）、全量 552 份历史非 `test:ci` 单元测试及 OS 镜像拉取校验。

## 1.5.160 — 2026-12-06 · 强化 Gemini 按账号派生 conversation_id 与跨账号切号全量净化（#3114）

这一版只含 1 个 Gemini 会话隔离与切号净化修复合并（#3114，`8b4af8e86`）。

- **Gemini 按账号派生 `conversation_id` 与跨账号切号全量净化**（#3114）：
  - **按账号隔离 `conversation_id`**：`src/lib/gemini/scheduler.mjs` 在 `scopedConversationId` 混入 `acct:<accountId>`，为每个 attempt 计算 `accountCanonicalConvId` 并用于常规切换与 `prefixCacheKey`（429 特征重置或冲突时仍随机兜底），避免冷启动或 `outboundConversationMemory` 淘汰后切号复用旧账号的 `canonicalConvId`。
  - **跨账号切换统一净化入站特征**：所有跨账号切换统一通过 `resetInboundRequestFeaturesForFailover` 与 `stripInboundFeatureHeaders` 剥离 `user`/`safety_identifier`/`prompt_cache_key`/`labels`/`metadata.*` 等入站身份/缓存特征及特征头（`canonicalCache` 同步按 `switchedAccount` 分桶并在切号时清空）。
  - **非 429 切号清粘性与重置 `switchNode`**：任意 `canSwitchToOther` 跨账号切换前统一执行 `clearSessionStickiness`（单账号瞬时重试 `canSameAccountTransient` 不误删粘性），并刷新 `workerRequestIdBase`、清空绑定、在 `switchNode` 置空 `machineId`/`parentSessionId` 且标记 `sessionIdSource: 'failover_account_switch'`。
  - **回归单测并入**：`test/unit/gemini-session-conflict.test.mjs` 新增跨账号会话派生、冷重启隔离与非 429 全量净化断言（共 26 用例，零新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 `payload-2026.12.02-cli-node-cache-prefix-v2`、CRAG `payload-2026.12.07-crag-6.0.6` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3114` GitHub Actions CI（`changes` / `ci` run `47697036523` / `Devin Review` on `3d0341908`）全部绿灯；独立复核完成 `impact-tests`（2 文件 / 23 关联单测）、`node --check`、Biome 检查、`npm run test:ci`（13/13）、`gemini-session-conflict` + `gemini-timeout-scope`（36/36）、21/23 关联单测矩阵（499/499，含临时编译 `kin-scheduler` 跑通 3 项 M3 Rust 集成测试；另 2 项基线既有红测已在 `origin/dev` `956c66625` 复现同构失败）以及 3 路手破验证（`#issuecomment-7464831719`）。
  - 发版分支 `chore/release-v1.5.160` 在 `/mnt/x/vm2api-wt-rel-160` 核对 `git log --first-parent --oneline v1.5.159..origin/dev`（仅 `8b4af8e86`），并执行 `NODE_USE_ENV_PROXY=1 node scripts/fetch-payload.mjs --dest /tmp/rel160-payload --skip-os` 与 `--check --skip-os`（`payload ok (payload-2026.12.02-cli-node-cache-prefix-v2, 24 files)`）；未运行全量 554 文件 `npm run test:unit`、`test:e2e`、`ph24` 线上金丝雀实测及 OS 镜像拉取校验。

## 1.5.159 — 2026-12-07 · 默认 CRAG 内核钉选升至 v6.0.6（Claude Code 2.1.337）（#3118）

这一版只含 1 个默认载荷钉选升级合并（#3118，`c84795568`；跨仓关联 `dofastted/crag#75` 与公开预发布 `payload-2026.12.07-crag-6.0.6`）。

- **默认 CRAG 内核钉选翻至 `payload-2026.12.07-crag-6.0.6`（内置 Claude Code `2.1.337`）**（#3118）：
  - `deploy/payload.json` 将 `crag_release` 升级至 `payload-2026.12.07-crag-6.0.6`，同步更新 `share/crag/kernels/v2/amd64/{LICENSES.txt, claude-code-2.1.337/{LICENSE.md,claude}, crag-v2, crag-v2.payload.enc, manifest.json}` 与 `dist/crag-v2-licensed-amd64.tar.gz`（`203360673` B，`sha256=aa419e79131eabc706c0fd9795dc46e7b12c890ff50c97534a3513c1b7b4cd16`，`manifestSha256=293038cd3a1d49fcb96c7cb1c620ad18146c45ed02670707b292dc4ecbdcf937`，零密钥轮换，沿用 `9dbb4bc2…` / `835451e2…`）。
  - `src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES` 将 `6.0.6` 升为 `6.0.6（推荐）`、将 `6.0.5` 顺延为 `6.0.5（历史）`；现役槽位通过 `manifest.json` 与 `store/claude/current` 动态解析 `2.1.337`，`CRAG_CLAUDE_VERSION` 保持无 manifest 兜底默认值。
  - CF R2 分发站 `https://dl.vm2api.org` 已同步完成 `payload-2026.12.07-crag-6.0.6` 的 `crag-v2-licensed-amd64.tar.gz` 与 `manifest.json` 上传校验（HTTP 201）。
- **第 12 条多环境实跑范围与回滚方式**：
  - **已实跑环境**：已在现役生产机 `ph24`（`77.90.3.189` / `/opt/vm2api`）完成 `pullKernelRelease(..., tag: 'payload-2026.12.07-crag-6.0.6')` 签名校验、宿主机 `store/{crag,claude}/current` 切换（`crag-v2 --version` = `6.0.6-native-v4`、`claude --version` = `2.1.337 (Claude Code)`），以及 **KVM + shared-store** 活跃槽位 `vm-10`（`kin-10`，`crag-debian13`）零冷重启热重载实跑（`rustKernelHealth`：`ok: true, healthy: true, ready: true, version: "6.0.6-native-v4", cli_version: "2.1.337", protocol_spec_version: "2.1.337", dynamic_spec_reload_v1: true, prompt_spec_v1: true`，`/healthz` 全程 HTTP `200`）。
  - **未实跑环境**：`ph24` 当前无 Docker CRAG 槽位（`kin-39`/`kin-40` 为旧 `wrap` 槽，未挂载 `/opt/kin/store` 且未启用 CRAG），亦无独立非共享 store 的 `custom-os` CRAG 槽位，该两类环境未在生产机实跑；老镜像 KVM 槽位 `vm-31..36` 为防冷重建无 `boot.env` 老槽未下发重启。
  - **回滚方式**：控制面内核目录切回 `payload-2026.12.06-crag-6.0.5`（或通过 `update-crag.mjs --tag payload-2026.12.06-crag-6.0.5` / 将 `deploy/payload.json` 与镜像标签回退至 `v1.5.158`）即可无损恢复（密钥零轮换）。
- **验证**：
  - `#3118` GitHub Actions CI（`changes` 8s / `ci` run `47697849428` 2m31s / `Devin Review`）全部绿灯；本地完成 24 项非 OS 载荷真实 GitHub Pre-release 拉取与 `--check` 校验、`node --check`、Biome 检查、`npm run test:ci`（13/13，26.1s）、11 组关联单测（181/181，17.49s）及 `deploy/payload.json` 摘要手破验证（`#issuecomment-7464369631`）。
  - 发版分支 `chore/release-v1.5.159` 在 `X:\vm2api-wt-rel-159` 核对 `git log --first-parent --oneline v1.5.158..origin/dev`（仅 `#3118` `c84795568`），并执行 `NODE_USE_ENV_PROXY=1 node scripts/fetch-payload.mjs --dest /tmp/rel-159-payload --skip-os` 与 `--check --skip-os`（24 files `payload ok`，0 漂移）；未运行全量 554 文件 Node 单测、ARM64 控制面实机及 OS 镜像拉取校验。

## 1.5.158 — 2026-12-07 · 收紧 Google/Gemini 上游 429 为 10 分钟通道级会话封禁与固定拦截文案（#3111）

这一版只含 1 个风控拦截收紧修复合并（#3111，`7aaf6f0f1`）。

- **Google/Gemini 上游 429 统一 10 分钟仅限 Google/Gemini 通道会话封禁与固定文案**（#3111）：
  - **10 分钟会话级封禁与严禁切号**：`src/lib/core/refusal-guard.mjs` 新增 `GEMINI_429_SESSION_BLOCK_MS = 10 * 60_000`、`GEMINI_429_BLOCK_MESSAGE` 与 `isGemini429Reason`，将所有真实 Google/Gemini/Antigravity 上游 429（含 `Resource has been exhausted` 与其它 429）统一改为 10 分钟会话级封禁，移除 `#3101` 引入的永久设备封禁、`refusal_guards` 全局记录与 `refusal_session_blocks` 全局写入；继续严格禁切号、不重试，命中与后续拦截均统一返回 HTTP 400 `refusal_guard` 与固定文案 `此会话不符合google规范,请更换更为标准的请求格式.封禁10分钟`（不受 `commercial_400_notice_enabled` 商业化改写覆盖）。
  - **通道级隔离（Node + Rust `gateway-risk` 双端一致）**：`src/lib/protocol/{intercept-gate,unified-pre-dispatch,handle-protocol,user-count-tokens}.mjs` 与 `scheduler/crates/gateway-risk/src/pre_dispatch.rs` 将 `upstream:gemini_429_refusal` / `upstream:gemini_429_session` 作用域严格限定为 Google/Gemini/Antigravity 通道请求（含 `ag-claude-*` / `ag-gpt-*`、`gemini-*`、`nano-banana-2`），同步将通道作用域纳入 L1/L2/负缓存键，确保同会话下 Anthropic Claude / OpenAI Codex 请求不被误拦。
  - **本地池暂停与路由响应透传修复**：`src/lib/gemini/routes.mjs` 在 `observeGeminiError` 补传 `upstreamExecutions: error.attemptCount`，防止 0 次上游尝试的本地池暂停被误判为上游 429 封禁；修复 `sendGeminiUpstreamUnsupported` 透传响应对象。
  - **面板文案、文档与单测同步**：更新 `web/src/features/risk/upstream-400.ts` 原因标签为 `仅拦 Google/Gemini · 10 分钟`、更新 `docs/RISK.md`，并把新增断言并入既有 Node（5 个测试文件）与 Rust（`gateway-risk`）单测（共 14 文件，零新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3111` GitHub Actions CI（`changes` 16s / `ci` run `47695867762` 4m39s / `Devin Review`）全部绿灯；本地完成 `node --check`、Biome、`npm run test:ci`（13/13）、8 个关联后端单测（含本地编译 `bin/kin-scheduler` 实跑 `gemini-quota-runtime-integration` 17/17，变基到 `origin/dev` `6d582ce25` 后复跑 5 个核心单测 213/213 PASS）、Rust `1.86.0` `gateway-risk` `fmt`/`clippy`/`test`（24/24）、Web `prettier`/`eslint`/`test:ci`（112/112）/`risk` 单测（19/19）/`typecheck`/`build`，以及 3 路手破验证（移除 `intercept-gate.mjs` 通道守卫、改 `GEMINI_429_SESSION_BLOCK_MS` 为 15 分钟、移除 `routes.mjs` `upstreamExecutions` 透传均真实 FAIL → 恢复后全绿，`#issuecomment-7464038020`）。
  - 发版分支 `chore/release-v1.5.158` 在 `X:\vm2api-wt-rel-158` 核对 `git log --first-parent --oneline v1.5.157..origin/dev`（仅 `#3111` `7aaf6f0f1`），并执行 `node scripts/fetch-payload.mjs --check --skip-os` 校验通过；未对现役生产机 `ph24` 发起真实 Google 429 压测，未运行 Go/Python 单测与 OS 镜像拉取校验。

## 1.5.157 — 2026-12-06 · 支持 CRAGGemini 一次性使用权（Access Pass）与合单结账（#3096）

这一版只含 1 个前后端计费功能合并（#3096，`6d582ce25`）。

- **控制面 `crag-shop` 一次性使用权（Access Pass）适配器与前端合单结账扩展**（#3096）：
  - **控制面目录解析与路由透传**：`src/lib/admin/crag-shop-supplier.mjs`（+63/-1）与 `src/lib/admin/crag-shop.mjs`（+20/-4）新增可选 `commerce.access_pass` 及 `access_pass_amount_minor` / `extension_amount_minor` / `bonus_slots` / `bonus_days` 快照解析、`403`/`409` 错误映射、`GET /api/panel/{gemini/,}crag-shop/access-pass` 代理，以及 `include_access_pass` / `host_id` 条件透传；既有 Claude CRAG 请求体与匿名设备端购买路径保持不变。
  - **前端计费与云端订单透明化**：`web/src/features/billing/{crag-catalog.ts,crag-cloud-orders.tsx,crag-commerce.tsx,crag-shop.tsx}` 与 `web/src/features/vm/queries.ts` 接入新用户 Access Pass 门槛、合单结账、老用户豁免，以及云端订单区一次性使用权不可续费与合单按 `renewal_amount_minor` 续费原价展示。
  - **回归测试补齐**：全部测试并入既有 `test/unit/crag-shop.test.mjs`（+205）、`web/src/features/billing/crag-cloud-orders.test.tsx`（+76）与 `web/src/features/billing/crag-commerce.test.tsx`（+142，共 10 文件，零新增测试文件）。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3096` GitHub Actions CI（`changes` / `ci` run `47680549511` / `Devin Review`）全部绿灯；合并前在独立分离工作树 `/mnt/x/vm2api-wt-rv-3096`（基于 `origin/dev` `b76d850cb` 合入 `11f924757`，并在 `origin/dev` `6a3d5a269` `v1.5.156` 通过 `git merge-tree` 无冲突核对）完成 `node --check`、Biome（3 文件 0 错）、`npm run test:ci`（13/13）、9 个关联后端单测（含 `crag-shop` 18/18、`panel-acl` 19/19、`security` 12/12、`crag-shop-catalog-cache`/`crag-shop-plan-response-size`/`crag-shop-plans-presentation`/`gemini-crag-subscription` 38/38、`pg-repos-parity` 无 PG 跳过 2 项）、Web Prettier（7/7）、改动 `billing/` 6 文件 ESLint（0 errors，`web/src/features/vm/queries.ts:229` 为 `origin/dev` 遗留报错）、`pnpm -C web test:ci`（9/9，112/112）、`vitest run src/features/billing/`（13/13，182/182）、8 个关联 `specs/vm/wrap` 测试（74/74）、`typecheck`、`pnpm -C web build`，以及 2 路手破验证（移除 `crag-shop.mjs:342` `include_access_pass` 透传致 `crag-shop.test.mjs:2525` FAIL、强制 `crag-commerce.tsx:212` `includeAccessPass=false` 致 `crag-commerce.test.tsx:346` FAIL → 恢复后全绿，`#issuecomment-7463931820`）。
  - 发版分支 `chore/release-v1.5.157` 已执行 `node scripts/fetch-payload.mjs --dest /tmp/rel157-payload --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量 555 文件 Node 单测、`pg-repos-parity` PG 实库用例、全量 `pnpm -C web test`、`arm64-native-cli` 构建、OS 镜像拉取校验及本地直连 `ph24` 实单下单。

## 1.5.156 — 2026-12-07 · Rust `gateway-proto` Diff-Only 多轮净化前缀缓存与黄金夹具对齐（#3106）

这一版只含 1 个 Rust 协议库性能与对账合并（#3106，`92ae9b5ec`）。

- **Rust `gateway-proto` Diff-Only 多轮清洗前缀缓存与黄金夹具字节级对齐**（#3106）：
  - 新增 `scheduler/crates/gateway-proto/src/sanitizer_prefix_cache.rs` 并在 `lib.rs` 导出，同时在 `scheduler/Cargo.toml` 为 `serde_json` 启用 `preserve_order`，保证与 Node `v1.5.154`（#3098）`JSON.stringify` 键序及摘要 100% 字节级等价。
  - 完整实现 `sha256_hex16_strip_cache_control`、Diff-Only `Passthrough`/`Override`（512 KiB 单段上限）、双层 `VecDeque` LRU（会话 `10_000` / `32 MiB` / `60 min` + 共享块 `4_096` / `16 MiB`）、热更新 KV-Cache 锁、两阶段 `prepare`→`confirm` 隔离与 4 类直连/官方硬豁免（`SanitizerChannel::AnthropicDirect` 等），单测并入 `scheduler/crates/gateway-proto/src/tests.rs` 并对接共享黄金夹具 `test/fixtures/sanitizer-prefix-cache-golden.json`；`gateway-bin` 线上管线接线延后至下一独立 PR。
- **载荷与数据库**：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- **验证**：
  - `#3106` GitHub Actions CI（`changes` 12s / `ci` run `47691765361` 5m14s / `Devin Review`）全部绿灯；Rust `1.86.0` 完成 `cargo fmt --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test --workspace --locked`（311 passed，其中 `gateway-proto` 39/39，黄金向量、7 场景与 5 条单规则单测全绿）及 5 路手破验证（前缀复用、热更新锁、`cache_control` 剥离、两阶段隔离、直连/官方豁免均真实 FAIL → 恢复后 PASS，`#issuecomment-7463448027`）。
  - 发版分支 `chore/release-v1.5.156` 在 `X:\vm2api-wt-rel-156` 核对 `git log --first-parent --oneline v1.5.155..origin/dev`（仅 `#3106` `92ae9b5ec`）并复核 `node scripts/fetch-payload.mjs --check --dest /tmp/rel-155-payload --skip-os`（24 files `payload ok`，0 漂移）；未运行 `gateway-bin` 实机流验证、Node/Web/Go 单测及 ARM64 交叉编译。

## 1.5.155 — 2026-12-07 · Rust Anthropic 数据面 Phase 1、Claude Code 2.1.337 一键升级、移除 protofront、Gemini 非流式回归热修与伪造预填/429 拦截闭环（#3088 / #3103 / #3101）

这一版包含 1 个综合性架构与协议升级合并（#3088，`8fdc32dc0`；整合并替代开放 PR #3072 与 #3095，跨仓关联 `dofastted/crag#75` 与不可变预发布 `payload-2026.12.07-crag-6.0.6`），以及随后合入的非流式回归热修（#3103，`f3ba1ac43`）、Google 入站伪造预填与 429 禁切号/封禁加固（#3101，`17942b8c6`）和初始发版元数据提交（#3102，`23a8b94d1`）。

- **Rust Anthropic 数据面 Phase 1 与 CRAG 2.1.337 三层动态 Spec SSOT**（#3088 / `Supersedes #3072`）：
  - 新增 `scheduler/crates/gateway-{bin,proto,risk,store,upstream}`（支持 `KIN_GATEWAY_EMBEDDED` 嵌入式控制面、PostgreSQL 18 / Redis 8 持久化与 `log_sink.rs` Redis 中断 `flushed_in_redis` 恢复），默认保持关闭（需显式 `KIN_GATEWAY_ENABLED=1` 或 `KIN_RUST_DATAPLANE_MODE=shadow|anthropic` 启用）。
  - 新增 `scheduler/crates/gateway-proto/src/spec.rs` 与 `src/config/claude-code-spec.json` 2.1.337 三层动态 `protocol-spec` SSOT；`Dockerfile` 与 `deploy/Dockerfile.arm64-control` `scheduler` 阶段同步复制 `claude-code-spec.json`，并在 Node 侧 `api-protocol.mjs` / `go-worker-client.mjs` / `crs-headers.mjs` 对齐 `x-claude-1p-*` 官方门禁与剥离策略；整合 `mapToolReferenceList` 嵌套 `tool_references` 映射（#3088）。
- **Claude Code 2.1.337 静态 Profile 与旧版兼容去重**（#3088 / `Supersedes #3095`）：
  - 新增 `src/lib/identity/official-cc-system-2.1.337.json`，`official-profiles.mjs` 主 Profile 与 `vm-identity.mjs` `OFFICIAL_CLI_VERSION` 升至 `2.1.337`（`2.1.321` / `2.1.303` 保留兼容别名），更新 `CONFIRM_ANCHOR`，导出 `OFFICIAL_321_LEGACY_SYSTEM_TEXTS` 并在 `crs-persona.mjs`、`official-cc-verifier.mjs`、`third-party-system.mjs` 保留旧版去重与防泄漏遮罩；`test/unit/oauth-binary.test.mjs` 默认未落盘 CRAG 槽位 UA 断言对齐到 `CRAG_CLAUDE_VERSION`。
- **CRAG / Claude Code 一键平滑升级与动态版本追踪**：
  - `scripts/docker-entrypoint.sh` 保留 `kin-gateway` 托管启动路径，升级时原子覆盖只读 `src/config/claude-code-spec.json`（保留其余运维配置），并联动 `scripts/seed-crag.mjs` 输出设置 `WRAP_CHANGED=1`；
  - `src/lib/vm/{slot-engine,slot-shell}.mjs`、`scripts/{seed-crag,update-crag,panel-upgrade}.mjs/.sh`、`src/lib/admin/panel-routes.mjs`、`src/lib/oauth/{claude-auth-login,guest-oauth-helper,official-cc-bootstrap}.mjs` 新增 `resolveActiveCragClaude` 与升级后 `vm.kernel_installation` 刷新。
- **移除遗留 Go `protofront/`、死代码清理与路线图文档对齐**：
  - 彻底移除已冻结 `protofront/` 目录与客户端接线，清理 `unitCircuit`/`stickyRouter` 死阴影并标注过渡期 Legacy 模块，同步更新 16 份中英文文档明确 `scheduler/` Rust 唯一数据面主线与 Go `worker/` 底层基建保留策略。
- **Gemini 非流式 `routes.mjs` 回归热修**（#3103，`f3ba1ac43`）：
  - 移除 `src/lib/gemini/routes.mjs` 非流式 `scheduler.complete()` 返回路径中误留的三行流式作用域引用（`if (turnCompleted && lastIrPrefixCommit) confirmSanitizerPrefix(lastIrPrefixCommit)`），消除全模型非流式 Gemini 端点 `ReferenceError: turnCompleted is not defined` 导致的 `429 gemini_host_unavailable` 回归。
- **Google 入站伪造预填防护、JEV 破甲硬规则与 429 禁切号/封禁闭环**（#3101，`17942b8c6`）：
  - JEV 文本提取（`extractGeminiContents`、`buildJevModelParts`）与原生相似度（`refusal-similarity.mjs`）纳入末尾预填、伪造签名或假放行 `model`/`assistant` 轮次（保持正常中间 `model` 回复隔离）；`handle-protocol.mjs` `preReviewEnabled` 覆盖 `apiGemini`；新增假放行 / 无审查 NSFW / 破甲硬正则并升级默认前置审查提示词。
  - Google 上游 429 彻底禁切号（`action: 'stop'`、`failoverable = false`）；命中 `Resource has been exhausted` / `RESOURCE_EXHAUSTED` 写入 `refusal_guards` 并永久封禁会话（`upstream:gemini_429_refusal`）及首犯永久封禁设备（`steps: [0]`，返回 HTTP 400 `refusal_guard` + `x-should-retry: false`），其余 429 临时封禁会话 15 分钟（`upstream:gemini_429_session`）；无 `session_id` 直连按请求特征生成确定性兜底键 `gemfp_<24hex>`，并补充 `web/src/features/risk/upstream-400.ts` 原因标签与 `docs/RISK.md` 文档。
- **载荷、第 12 条灰度登记说明与回滚方式**：
  - **目录可选灰度（未翻默认钉选）**：在 `src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES` 新增可选灰度项 `payload-2026.12.07-crag-6.0.6`（内置 Claude Code `2.1.337`、`size=203360673`、`manifestSha256=293038cd3a1d49fcb96c7cb1c620ad18146c45ed02670707b292dc4ecbdcf937`、`sha256=aa419e79131eabc706c0fd9795dc46e7b12c890ff50c97534a3513c1b7b4cd16`，零密钥轮换）与 `describeKernelCatalog` manifest 兜底匹配；**`deploy/payload.json` 与目录推荐项仍维持默认钉选 `6.0.5`（`payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`）不变**。
  - **三环境实跑覆盖现状**：Docker 槽位、KVM 客机、custom-os 客机三种运行环境尚未在生产/预发宿主机完成 `6.0.6`（`2.1.337`）与 `KIN_GATEWAY_ENABLED=1` 实机全链路运行验证（亦未线上实机/金丝雀切流），因此按第 12 条保持 `6.0.5` 默认钉选。
  - **回滚方式**：CRAG 内核灰度如遇异常可在面板内核目录切换回推荐版本 `6.0.5` 并同步槽位即可回退；控制面维持 `KIN_GATEWAY_ENABLED` / `KIN_RUST_DATAPLANE_MODE` 关闭或将镜像标签回滚至 `v1.5.154` 即可完整恢复。
- **验证**：
  - `#3088` GitHub Actions CI（`changes` / `ci` run `47686956219` 6m54s / `pg-redis-integration` 1m8s / `Devin Review`）全部绿灯；`f1767dd0f` 本地已完成 `node --check`、`npm run test:ci`（13/13，含 `cache-prefix` 29/29）、真二进制 `bin/kin-oauth-auth` `oauth-binary.test.mjs`（13/13）、`third-party-system`（80/80）、`official-profiles`（8/8）、`slot-claude`（2/2）、`gemini-prompt-normalizer`（33/33）、`build:scheduler`（5.0M）、19 组关联隔离单测及 3 路手破验证（`oauth-binary`、`official-profiles` `CONFIRM_ANCHOR`、`slot-engine` `resolveActiveCragClaude` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7462735651`）。
  - `#3103` GitHub Actions CI（`changes` / `ci` run `47689756412` 1m51s）与本地 `node --check`、`gemini-host.test.mjs`（55/55）、`npm run test:ci`（13/13）全部绿灯。
  - `#3101` rebase 至 `f3ba1ac43` 后（`4156638ef`）本地完成 `node --check`、`biome check`、`npm run test:ci`（13/13）、7 组关联后端单测（`321/321`，含 `gemini-host` 55/55、`gemini-quota-runtime-integration` 17/17、`refusal-session-block`、`jev-intercept` 等）、`web test:ci`（9/9 文件，112/112）与 `web typecheck`，并通过 GitHub Actions CI（`changes` / `ci` run `47690196450` 2m42s / `Devin Review`）。
  - 发版同步分支 `chore/release-v1.5.155-sync` 已在 `X:\vm2api-wt-rel-155` 核对 `git log --first-parent --oneline v1.5.154..origin/dev`（覆盖 `#3088`、`#3102`、`#3103`、`#3101`），并保持 `VERSION=1.5.155` 及 `node scripts/fetch-payload.mjs --dest /tmp/rel-155-payload --skip-os` / `--check --skip-os`（24 files `payload ok`，0 漂移）；未执行全量 555 文件 Node 单测、OS 镜像拉取校验、三环境（Docker/KVM/custom-os）`6.0.6` 实机运行与线上金丝雀联调。

## 1.5.154 — 2026-12-07 · 多轮对话 Diff-Only 净化前缀缓存与跨语言共享黄金测试夹具（#3098）

这一版只含 1 个后端性能与协议基础设施合并（#3098，`17081b527`）。

- 新增多轮对话 Diff-Only 净化前缀缓存 `src/lib/protocol/sanitizer-prefix-cache.mjs` 及跨语言共享黄金夹具 `test/fixtures/sanitizer-prefix-cache-golden.json`，并接入 Gemini WAF 与 Anthropic 品牌净化热路径（#3098）：
  - **两阶段前缀缓存原语（SSOT）**：实现 `stripVolatileCacheControl` / `reattachCacheControl`、`computeSegmentDigest` / `computePolicyDigest`、`prepareSanitizerPrefix` / `confirmSanitizerPrefix` / `peekSanitizerPrefix` / `clearSanitizerPrefixCache` / `getSanitizerPrefixCacheStats`；基于规范化稳定段摘要识别多轮公共前缀（屏蔽易变 `cache_control` 断点移动），仅在请求确认成功后提交会话缓存（未确认失败请求零污染），并按固定上限控制会话数、共享块数与总内存占用；规则热更新时严格锁定既有会话 KV-Cache 前缀不破坏命中，历史回退/分叉自动从分叉点重算。
  - **Gemini WAF 与 Anthropic 品牌净化接入**：接入 `src/lib/gemini/{waf-prompt-sanitizer,prompt-normalizer,scheduler,routes}.mjs`（覆盖 `anthropic` / `openai-chat` / `openai-responses` / `gemini` 四协议入站及 Gemini IR 出站）与 `src/lib/protocol/{anthropic-brand-sanitizer,handle-protocol}.mjs`；严格保持全部豁免不变量（Google API Key 直连 `target !== 'antigravity'`、官方 `agy` CLI、Official CC 透传与 Anthropic 直连 100% 字节豁免），同步修复 `handle-protocol.mjs` 中 `healthReal` 暂存死区（TDZ）引用顺序问题。
  - **黄金夹具与回归测试**：新增共享黄金夹具 `test/fixtures/sanitizer-prefix-cache-golden.json`（含摘要向量、策略向量与 7 组核心场景），全部单测并入既有 `test/unit/cache-prefix.test.mjs`（+238 行）、`test/unit/gemini-prompt-normalizer.test.mjs`（+253 行）与 `test/unit/third-party-system.test.mjs`（+164 行，共 11 文件 `+7237/-1261`，零新增 `.test.mjs` 文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3098 GitHub Actions CI（`changes` / `ci` run `47685640216` / `Devin Review`）全部绿灯；Docker `node:22-bookworm`（`v22.23.5`）完成 Biome（10 文件 0 问题）、`node --check`、`npm run test:ci`（13/13）、14 组关联单测（543/545，余 2 例在 `origin/dev` 基线同现）、`python3 -B test/unit/gemini-host-{resident,license-align}.py` PASS、5 项单规则手破验证（前缀复用、热更新 KV-Cache 锁、`cache_control` 剥离、两阶段提交隔离、直连/Official CC 豁免均真实 FAIL → 恢复后 PASS，`#issuecomment-7462539020`），以及 30 组真实长多轮会话基准（300/300 逐字节一致，热轮次 `p50` 加速 `6.51x–6.75x`）与 Live 90-Case `cli-replay` A/B（90/90 HTTP 200，`control-agy-cli` 3/3 CLEAN）；全量 29 项 `deploy/payload.json` 钉选资产经 GitHub Release API 核验大小与 SHA-256 零漂移；未运行前端 `web/`、Go/Rust 门禁（未改对应源码）及全量 555 文件 unit 回归。

## 1.5.153 — 2026-12-06 · 剥离迁入用户消息系统块的 cache_control.scope=global（#3089 / #3084）

这一版只含 1 个后端协议修复合并（#3089，`ba00e03da`，关联 `#3084`）。

- 修复 `src/lib/protocol/third-party-system.mjs` 将调用方 `system[]` 或 `messages[].role='system'|'developer'` 文本块迁入 `user` 消息 `<system-reminder>` 时原样复制 `block.cache_control`，导致携带 `scope: "global"` 的块落在非 global 前缀之后触发上游 Anthropic 400 的问题（#3089 / #3084）：
  - **单真源无副作用缓存控制清洗**：新增 `sanitizeMovedCacheControl(cacheControl)` 统一收口 `makeMovedTextBlock()`（覆盖 `partitionSystem()` 与 `dedupAndRelocateSystemForFixedOfficial()`）及 `extractThirdPartySystemMessages()`（覆盖 `role='system'|'developer'` 与 `foldThirdPartyRoleSystemMessages()`）：在不改写输入原对象的前提下剥离 `scope === 'global'`，完整保留 `type`/`ttl` 等其余字段，若 `cache_control` 仅剩空对象则返回 `null` 省略该键。
  - **回归测试补齐**：在既有 `test/unit/third-party-system.test.mjs` 新增 75 行用例覆盖 fixed-official（`officialTraffic: false`/`true`）与非 fixed-official 路径（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3089 GitHub Actions CI（`changes` / `ci` run `47673692856` / `Devin Review`）全部绿灯；合并前在独立分离工作树 `X:\vm2api-wt-rv-3089` 基于 `origin/dev`（`3b887707d`）合并 PR head `340ea745f` 完成 `node --check`、Biome（2 文件 0 错）、`npm run test:ci`（13/13，270/270，使用 `/mnt/x/vm2api/bin/kin-scheduler`）、18 个关联隔离单测（899/899，含 `test/unit/third-party-system.test.mjs` 23/23）及单点手破验证（将 `sanitizeMovedCacheControl` 破坏为原样返回致目标用例报 `ERR_ASSERTION` FAIL → 恢复后 23/23 PASS，`#issuecomment-7461514237`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量 555 文件 Node 单测、前端 `web/`、Go/Rust 套件（未改对应源码）、OS 镜像拉取校验及 `ph24` / 真实 Anthropic OAuth 上游在线请求实测。

## 1.5.152 — 2026-12-06 · 清理系统与 developer 轮次中的裸 # userEmail 及 Gemini WAF 429 v2 语义清洗（#3085 / #3090）

这一版含 2 个后端合并（#3085 `9b20c21d4` 与 #3090 `387885e43`）。（注：#3090 于 v1.5.152 发版窗口并发合入，于 v1.5.153 发版 PR 补录）

- 修复 `src/lib/identity/session-switch-purify.mjs` 在槽位净化时仅剥离 `<system-reminder>` 内 `# userEmail`、未清理顶层 `body.system` 及 `messages[].role === 'system' | 'developer'` 轮次中裸 `# userEmail` 节的问题（#3085）：
  - **系统上下文标志与按行剥离**：`scrubInternalLeaks()` 新增 `isSystemContext = false` 参数（保持普通 `user`/`assistant` 文本不误删）；`purifySessionPayloadForSlot()` 对顶层 `body.system` 及 `messages[].role === 'system' | 'developer'` 启用 `isSystemContext: true`，剥离裸 `# userEmail` 节并在剥空或仅余空引导句后丢弃该文本块，无 `output_config`/`clear_at`/`cache_control` 的空系统/`developer` 消息整条移除。
  - **回归与负向守卫单测**：在既有 `test/unit/slot-identity.test.mjs` 新增 89 行用例覆盖顶层 `system`、中段 `role: "system"`/`"developer"` 及普通 `user` 正文负向守卫（零新增测试文件）。
- 升级 Gemini WAF 429 提示词清洗器为四支柱语义与结构清洗算法（#3090，`387885e43`）：
  - **四支柱语义与结构清洗算法**：`src/lib/gemini/waf-prompt-sanitizer.mjs`（SSOT）与 `src/lib/gemini/prompt-normalizer.mjs`（四协议入站 + Gemini IR 出站，共 4 文件 `+1858/-153` 行）在严格保持硬不变量（Google API Key 直连 `target !== 'antigravity'` 100% 字节豁免、官方 `agy` CLI `isAgyCliRequest` 零误伤、多轮 KV-Cache 前缀冻结于 `firstModelTurn` 之前、签名思考块字节不可变、代码块/反引号成对保护、线性时间 ReDoS 防护）前提下落地四支柱：（1）`extractAnchorRegions` 覆盖 `<system*>` / `<identity*>` / `<handoff>` / `<instructions>` / `<user_instructions>` / `<agent_instructions>` / `<permissions instructions>`（硬排除 `<environment*>` / `<environment_details>`）并新增 `normalizeSemanticDirectives` 降敏 `OVERRIDE` / `SessionStart hook` 及联动清洗 `.claude/CLAUDE.md` 等路径；（2）`normalizeStructuralClientPersona` 与 `hasLeadingClientPersona` 识别结构化客户端人设帧（带疑问句、跨分句连词与技术名词黑名单门禁），补齐 `ZCode` 规范化与 `tools.opencode.<fn> -> tools.agent.<fn>`（兼容保留 `session_relocate`）；（3）`resolveEffectiveWafCtfPolicy('auto')` 支持无 `# Harness` 时精准拆弹 `CTF challenges` / 攻击枚举模板并保留破坏性请求拒绝与双用途授权上下文；（4）`hasToolOutputBillingSuspect` 与 `cleanToolOutputBillingValue` 对工具返回载荷执行深度 `<= 8` 的有界深层 COW 计费清洗（不改 JSON 键，保留非遥测输出与成对反引号）。
  - **回归测试补齐**：全部用例并入既有 `test/unit/gemini-prompt-normalizer.test.mjs`（+847 行）与 `test/unit/gemini-system-prompt.test.mjs`（+12 行，零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：
  - `#3085` GitHub Actions CI（`changes` / `ci` run `47671981583` / `Devin Review`）全部绿灯；合并前在独立工作树 `/mnt/x/vm2api-wt-rv-3085` 基于最新 `origin/dev`（`3b887707d`）合入 `c09a05fc2` 完成 `node --check`、Biome（2 文件）、`npm run test:ci`（13/13，使用 `/mnt/x/vm2api/bin/kin-scheduler`）、`slot-identity.test.mjs`（8/8）、`identity-rewrite.test.mjs`（34/34）、`session-oauth-seam.test.mjs`（13/13）、`resetInboundRequestFeaturesForFailover`（1/1）、9 个关联协议/环境单测全绿及单点手破验证（禁用 `isSystemContext && next.includes('# userEmail')` 分支致 `slot-identity.test.mjs:519` FAIL → 还原后 8/8 PASS，`#issuecomment-7461147030`）。
  - `#3090` GitHub Actions CI（`changes` / `ci` run `47676251743` / `Devin Review`）全部绿灯；Docker `node:22-bookworm`（`v22.23.5`）完成 `biome check`（4 文件）、`node --check`、`npm run test:ci`（13/13）、关联单测（`convert-stream`、`gemini-convert`、`gemini-prompt-normalizer`、`gemini-system-prompt`、`gemini-tool-description-rules`、`gemini-foundation`）`210/210` 全绿、`python3 -B test/unit/gemini-host-{resident,license-align}.py` PASS、5 路单点手破验证（支柱 1–4 置为 no-op/降级及 Google API Key 直连豁免绕过均真实 FAIL → 恢复后 PASS）、`claudeify` 真实抓包回放（`n=50`/`n=889`/`n=300`）与 Live 90-Case `cli-replay` A/B（90/90 HTTP 200，`control-agy-cli` 3/3 CLEAN，`#issuecomment-7461195329`）。
  - 发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行前端 `web/`、Go/Rust CI、OS 镜像拉取校验及 `ph24` 实机回放（`#3085` 阶段 `gemini-quota-runtime-integration.test.mjs` 其余 9 条 M3 用例依赖最新编出的 `kin-scheduler`，`agent-summary-routing.test.mjs:1221` 为基线既有失败，均与对应 PR 无关）。

## 1.5.151 — 2026-12-06 · 统一 Google 链路调度、报错与测试文案（#3077）

这一版只含 1 个前后端文案统一修复合并（#3077，`53c956901`）。

- 统一 `src/lib/gemini/routes.mjs` 与前端 `web/src/**` 在 Google / Antigravity 链路的调度策略说明、超时/熔断配置提示、403/429/503 错误文案与连通性测试状态表述（#3077）：
  - **前后端面向用户文案与状态口径对齐**：清理 `src/lib/gemini/routes.mjs` 与 `web/src/features/import/{gemini-environments.tsx,gemini-test-panel.tsx}`、`web/src/features/settings/{gemini-config-pane.tsx,gemini-install-pane.tsx,health-pane.tsx}`、`web/src/features/vm/{vm-list-table.tsx,vm-rack-blade.tsx}`、`web/src/lib/{gemini-account-status.ts,vm-status.ts}` 中的研发内部术语（如“宿主推理”“借鉴 Anthropic”“8-Key SHM”“IR 归一”“agy 槽位”“执行位”），补齐超时与熔断滑块说明与故障处置引导，并将测试状态统一为“连通性测试通过/失败/已取消”“尚无测试或推理记录”“最近业务请求完成”；不改动 `docs/`、配置键名、错误码及协议字段。
  - **关联测试断言同步**：同步更新既有 `web/src/features/vm/vm-list-table.test.tsx` 与 `web/src/lib/gemini-account-status.test.ts` 断言（共 12 文件 `+184/-161`，零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3077 GitHub Actions CI（`changes` / `ci` run `47665662686` / `Devin Review`）全部绿灯；合并前在独立工作树 `/mnt/x/vm2api-wt-rv-3077`（`origin/dev` `a4c2910bd` + PR #3077 `4a0448fb0`，并在 `ae88b3d13` 通过 `git merge-tree` 无冲突核对）完成 `node --check`、Biome（`src/lib/gemini/routes.mjs`）、`npm run test:ci`（13/13，270/270）、30 个关联 Node 单测（781/781）、Web Prettier（11/11）、改动文件 ESLint（非测试与 `vm-list-table.test.tsx` 0 errors，`gemini-account-status.test.ts` 第 3 行为基线既有 `no-restricted-imports`）、`pnpm -C web test:ci`（9/9，112/112）、16 个关联前端单测（352/352）、`typecheck`、`pnpm -C web build`，以及 2 路单点手破验证（`src/lib/gemini/routes.mjs` `TOS_VIOLATION` 与 `web/src/lib/gemini-account-status.ts` `'最近连通测试通过'` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7460552523`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量 555 文件 Node 单测、全仓 `pnpm -C web lint`、Playwright E2E、ARM64 实机测试、OS 镜像拉取校验及 `ph24` 生产面板实机操作。

## 1.5.150 — 2026-12-06 · 补齐 Gemini 维护脚本鉴权辅助下载与 --subscription-dir 透传（#3073 / #3071）

这一版只含 1 个安装部署脚本修复合并（#3073，`5426bed9e`，关联 `#3071`）。

- 修复 `deploy/install.sh` 在准备 Gemini 维护与宿主机环境时遗漏拉取产物鉴权辅助脚本、且 `prepare_gemini_host` 未提前解析 `crag_data_dir` 并透传 `--subscription-dir` 的问题（#3073 / #3071）：
  - **共享默认下载清单**：`deploy/install.sh` 抽取共享数组 `GEMINI_DEFAULT_FETCH_FILES`，统一供 `prepare_gemini_maintenance` 与 `prepare_gemini_host`（`use_default=1`）下载并校验 `scripts/fetch-default-gemini.py`、`scripts/fetch-artifact-grant.mjs` 与 `src/lib/admin/artifact-grant.mjs`（共 3 个文件）。
  - **提前解析数据目录与透传 `--subscription-dir`**：`prepare_gemini_host` 将 `crag_data_dir` 解析（含 `.env` 的 `KIN_DATA_DIR` 与 `src/data` 回退）提前到 `use_default=1` 拉取阶段之前，并在存在 `${crag_data_dir}/crag-gemini-subscription` 且 `fetch-default-gemini.py` 支持 `--subscription-dir` 时传入该参数。
  - **契约回归测试补齐**：在既有 `test/unit/gemini-maintenance-install-contract.test.mjs` 新增 101 行回归用例覆盖共享文件清单下载与 `--subscription-dir` 透传（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3073 GitHub Actions CI（`changes` / `ci` run `47661648568` / `Devin Review`）全部绿灯；合并前在独立工作树 `/mnt/x/vm2api-wt-rv-3073` 基于 `origin/dev`（`6faddeae4`）合并 `refs/remotes/origin/pr-3073`（`e75ecda63`，并在 `bde32812b` 通过 `git merge-tree` 无冲突核对）完成 `bash -n deploy/install.sh`、`node --check`、Biome（1 文件）、`py_compile`、`test/unit/gemini-host-license-align.py`、`python3 -m unittest discover -s test/deploy -p "test_*.py"`（114/114）、`test/unit/fetch-default-gemini-pins.py` 与独立 `test/unit/gemini-*.py`、`npm run test:ci`（13/13）、6 个关联 Node 单测（含 `gemini-maintenance-install-contract` 20/20、`gemini-host` 55/55）、2 路手破验证（移除 `GEMINI_DEFAULT_FETCH_FILES` grant helper 与 `--subscription-dir` 分支均真实 FAIL → 恢复后 20/20 PASS）以及隔离 bundle/staging 与存量宿主 `KIN_DATA_DIR` 升级路径实测（`#issuecomment-7460264422`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量 555 文件 Node 单测、需要 root 隔离命名空间的 `test/deploy/gemini-maintenance-{bootstrap-smoke,smoke}.py`、ARM64 构建、OS 镜像拉取校验及 `ph24` 实机在线更新。

## 1.5.149 — 2026-12-06 · Gemini 单页视图导出原始 OAuth JSON 与原地 RT 重授权（#3068）

这一版只含 1 个前后端功能合并（#3068，`a4c2910bd`）。

- 为单页 `/vm` 视图及 Gemini 环境管理新增 OAuth 槽位原始凭据 JSON（含 Refresh Token）安全导出与原地 RT / 原始 JSON 重授权能力（#3068）：
  - **宿主机安全导出与原子换绑**：`scripts/gemini-host.py` 新增只读操作 `credential-json`（`export_credential_json`，`oauth_imported` 通过 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` 校验常规文件与 `<=16384B`，profile 模式通过 `profile_secrets(..., include_raw=True)` 逐级 `O_DIRECTORY | O_NOFOLLOW` 与 uid/mode/nlink/`<=16384B` 校验；API Key 返回 `409 gemini_credential_json_oauth_only`，缺失凭据返回 `404 gemini_credential_not_found`）与原地换绑操作 `authorize-rt`（`authorize_with_refresh_token`，严格字段校验与 `probe_refresh_imported_account` 探活，失败原子返回不破坏旧 profile，成功后原子切换 profile 并清理旧 profile 与 `oauth-import.json`）。
  - **面板路由鉴权与状态收口**：`src/lib/gemini/routes.mjs` 新增 `GET /api/panel/gemini/environments/:id/credential-json`（`panel-acl.mjs` 默认拒绝非 `admin` 与路由内 `panelIdentity(req).role !== 'admin'` 双重鉴权，强制 `Cache-Control: no-store`、`Pragma: no-cache`、`X-Content-Type-Options: nosniff`，不记录明文 RT）；扩展 `PUT /api/panel/gemini/environments/:id/authorization` 支持 RT / `raw_json` 原地重授权，联动席位绑定、取消 `auto_stop`、清 `unschedulable`、生命周期 SHA-256 哈希记账（`deriveCredentialKey`，无明文 RT）、模型目录同步、清限流与调度器同步，并在浏览器 OAuth `complete` 路径补齐 `syncDiscoveredAgySlotModels(completed)`。
  - **单页 `/vm` 与环境详情 UI 及回归测试**：`web/src/features/vm/{vm-action-menu.tsx,vm-actions-context.ts,vm-actions-provider.tsx}`、`web/src/features/import/{gemini-environments.tsx,gemini-operations.ts}` 与 `web/src/features/lifecycles/labels.ts` 在 `/vm` 行尾菜单（仅 `admin && auth_method !== 'api_key'`）与 `GeminiEnvironments` 弹窗落地「下载原始 JSON」（`cache: 'no-store'` + `URL.revokeObjectURL`）及 `GeminiReauthPanel`（「RT / JSON 登录」与「OAuth 浏览器授权」切换）并补齐 `gemini_oauth_rt_reauthorize` 标签；回归用例全部并入既有 4 个测试文件 `test/unit/gemini-account-and-auto-provision.py`、`test/unit/gemini-scheduling-status.test.mjs`、`test/unit/panel-acl.test.mjs` 与 `web/src/features/import/gemini-environments.test.tsx`（零新增独立测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3068 GitHub Actions CI（`changes` / `ci` run `47656029299` / `Devin Review`）全部绿灯；合并前在独立复核工作树 `/mnt/x/vm2api-wt-rv-p15-3068` 基于 `origin/pr-3068`@`f7b4eb5f1` 干净合并 `origin/dev`@`8f5fb4476`（`7b33a0b7b`，并在 `ac16461fa` 通过 `git merge-tree` 无冲突核对）完成 `py_compile`、17 个 `test/unit/gemini-*.py` 脚本、Node `node --check`、Biome、`npm run test:ci`（13/13）、Rust `build:scheduler` + 30 个关联 Node 单测（含 `gemini-scheduling-status` 26/26、`panel-acl` 19/19）、Web Prettier（7/7）/ ESLint（改动 7 文件 0 错）/ `pnpm -C web test:ci`（9/9，112/112）/ 10 个关联前端单测（140/140）/ `typecheck` / `pnpm -C web build`（4552 modules），以及 6 路手破验证（绕过 `credential-json` `admin` 守卫、绕过 `PUT authorization` RT 校验、绕过 `export_credential_json` API Key 409 守卫、绕过 `authorize_with_refresh_token` `reauth_required` 400 守卫、篡改 `fetchGeminiCredentialJson` `cache` 与 `reauthorizeGeminiWithRt` `mode` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7459935679`；另见 `#issuecomment-7458885883`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全仓 555 个 Node 单测、全量 `pnpm -C web lint`、真实浏览器 E2E、ARM64 原生构建、OS 镜像拉取校验及线上 `ph24` 实网 Google OAuth 刷新验证。

## 1.5.148 — 2026-12-06 · 探测与导入后同步非覆写档位默认并发（#3069 / #3067）

这一版只含 1 个后端配额与并发同步修复合并（#3069，`e3f918cdd`，关联 `#3067`）。

- 修复槽位手动/定时探测写入档位及 `setup-token`/JSON 导入后未统一同步非覆写槽位档位默认并发，以及 Web 面板批量探测入口 `POST /api/panel/probe` 漏传 `routingConfig` 与 `applyVmConcurrency` 的问题（#3069 / #3067）：
  - **单一真源档位并发同步**：`src/lib/pool/quota-tiers.mjs` 新增 `syncTierConcurrencyIfInherited({ vm, vmId, tier, routingConfig, accountQuota, applyVmConcurrency })`，仅当 `vm.policy?.concurrencyOverride` 为假且档位为 `pro` / `max` / `default`、当前 `maxConcurrency` 与 `normalizeTiers(...)` 解析结果不一致时，调用 `applyVmConcurrency(vmId, next, { override: false })` 同步并发；`src/lib/oauth/import-commit.mjs` 复用该辅助函数并在跳过 CC 启动且支持官方用量探测（`canOfficialUsage(mode)`）时触发异步 `probeUsageOne(vmId)`（由 `src/server.mjs` 接线 `usageProbeMonitor?.probeNow?.(vmId, 'post_import')`）。
  - **探测链路全量接线**：`src/lib/admin/panel-api.mjs` 的 `buildProbeOne` 与 `buildProbeAll` 接入 `applyVmConcurrency` 并在写入 `persistedTier` 后同步非覆写并发并重读 `vm.json`；`src/lib/admin/panel-routes.mjs`（`POST /api/panel/probe` 及单槽探测入口）与 `src/server.mjs`（`usageProbeMonitor.probeOne`）补齐 `routingConfig` 与 `applyVmConcurrency` 透传。
  - **回归测试补齐**：在既有 `test/unit/probe-status.test.mjs` 与 `test/unit/subscription-plan.test.mjs` 中补齐 `POST /api/panel/probe`、`POST /admin/vms/probe-all` 与导入后同步并发回归用例（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3069 GitHub Actions CI（`changes` / `ci` run `47659958676` / `Devin Review`）全部绿灯；合并前在 `fix/tier-concurrency-sync-3067-panel` @ `1613b0ece`（基于 `origin/dev` `8f5fb4476` 实跑，并于 `6faddeae4` 通过 `git merge-tree` 无冲突核对）完成 `node --check`、`npx biome check`（7 文件）、`npm run test:ci`（13/13 文件，308/308 用例）、18 个关联隔离单测（327/327，含 `probe-status` 22/22、`subscription-plan` 17/17、`quota-tiers` 18/18、`account-quota` 71/71、`vm-quota-override` 17/17）与额外 3 个单测（`slot-oauth-attempt-guard` 7/7、`legacy-import` 3/3、`health-probe` 38/38），以及 3 路手破验证（移除 `POST /api/panel/probe` 的 `applyVmConcurrency` 或 `routingConfig: ctx.routingConfig` 及 `POST /admin/vms/probe-all` 对应参数均真实 FAIL → 恢复后 `probe-status.test.mjs` 22/22 PASS，`#issuecomment-7459489159`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量 555 文件后端单测、E2E、Web/Go/Rust 套件（未改对应源码）、ARM64 原生构建、OS 镜像拉取校验及线上 `ph24` 实机部署验证。

## 1.5.147 — 2026-12-06 · Anthropic 托管第三方流量前置竞品厂牌与开源模型清洗及 Claude 标签页配置（#3070）

这一版只含 1 个前后端功能合并（#3070，`8f5fb4476`）。

- 新增 Anthropic 托管第三方/非官方请求的前置竞品厂牌与开源模型声明清洗器，以及面板「系统提示词 -> Anthropic (Claude)」配置、自定义行内通配 `*` 规则管理与只读演练能力（#3070）：
  - **纯函数三轨清洗器与严格通道边界**：新增 `src/lib/protocol/anthropic-brand-sanitizer.mjs`（复用 `waf-prompt-sanitizer.mjs` 的线性时间行内通配与代码块保护辅助函数实现纯函数、幂等、COW、无 ReDoS 的 SSOT 清洗），由 `src/lib/protocol/handle-protocol.mjs` 接入三方系统提示词迁移与模板渲染前置阶段；严格限定仅对 `managed_third_party`（非官方 Anthropic Messages 及 OpenAI Chat/Responses、Gemini 转换请求）生效，官方 Claude Code 透传（含 `#3057` 固定官方模式）与 Anthropic API Key 直连（含遗留 API-Key 槽位）100% 豁免；三轨安全范围限定于 `system`、`firstAssistantIdx` 之前的前导注入与尾部 `<system*>` / `<identity*>` / `<system-reminder>` 块及 `tools[].description`（含内联 `tool_addition.tool.definition.description`），保持代码块、`thinking`/`redacted_thinking`、`tool_use`/`tool_result`、媒体块、`tool.name`/`input_schema`/`cache_control` 及 `firstAssistantIdx` 之后历史不可变以维持 KV-Cache 前缀稳定，支持 `replacement_mode`（`claude` 默认 / `blank`）与最多 64 条行内通配 `*` 自定义规则（`scope: 'all' | 'prompt' | 'tools'`）。
  - **路由配置、管理接口与 Claude 标签页 UI**：`src/config/routing.json`、`src/lib/admin/{panel-api,panel-routes,routing-runtime}.mjs` 及 `docs/PANEL_API.md` 接入 `anthropic.brand_sanitizer` 校验与热保存（不触发内核/宿主同步）、只读目录 `anthropic_brand_catalog` 与仅 admin 只读 Dry-Run 接口 `POST /api/panel/anthropic/brand-sanitizer/preview`；`web/src/features/system/{anthropic-brand-panel.tsx,anthropic-brand.ts,compat-patch.ts,index.tsx,queries.ts}` 落地 Claude 标签页前置厂牌清洗卡片、内置目录浏览、自定义规则编辑与校验阻塞、只读预览抽屉及 diff-only 保存载荷。
  - **回归测试补齐**：全部测试并入既有前后端套件 `test/unit/{api-backend,crag-v4-third-party-conversion,panel-acl,panel-route-coverage,third-party-system}.test.mjs` 与 `web/src/features/system/{compat-patch.test.ts,system-preview.test.tsx}`（零新增独立测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3070 GitHub Actions CI（`changes` / `ci` run `47657267166` / `Devin Review`）全部绿灯；合并前在独立复核工作树基于 `origin/dev`（`6e2fe06c7`）合入 PR head `72e4d3225` 完成 `node --check`、Biome（11 文件 0 错）、`npm run test:ci`（13/13）、13 个关联后端单测套件（`third-party-system` 22/22、`crag-v4-third-party-conversion` 16/16、`api-backend` 47/47 等全绿）、Web Prettier（7/7）、`eslint --max-warnings=0`（0 错）、`pnpm -C web test:ci`（9 文件 / 112 用例）、5 个关联前端单测（71/71）、`typecheck`、`pnpm -C web build`（4552 modules），以及 4 路单点手破验证（移除官方 CC 豁免分支、禁用 `firstAssistantIdx` KV-Cache 前缀保护、丢弃 `anthropic.brand_sanitizer` 差分保存、隐藏豁免通道提示渲染均真实 FAIL → 恢复后 PASS，`#issuecomment-7458841129`；另 PR 作者于 `node:22-bookworm` 补充 `inferenceBackend === 'api'` 等共 9 项手破验证全绿，`#issuecomment-7458537184`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check --skip-os` 24 文件校验通过；未运行全量后端单测套件、完整 `test/e2e`、Go/Rust 套件（未改对应源码）、ARM64 原生构建、OS 镜像拉取校验及 `ph24` 线上实机部署验证。

## 1.5.146 — 2026-12-06 · 控制面重启后保留已下发 tool_use 回放记录（#3058）

这一版只含 1 个后端协议修复合并（#3058，`231791764`，贡献者 `@Niutopia`）。

- 修复控制面进程重启、发版或蓝绿交接后内存态 `issued-tool-replay` 清空，导致长会话首条请求退回客户端回显（丢失 `caller` 等上游字段）并打断上游提示词缓存前缀的问题（#3058）：
  - **加密持久化存储与优雅下刷**：`src/lib/protocol/issued-tool-replay.mjs` 新增 `createIssuedToolReplayStore({ dir })`，由 `src/server.mjs` 挂载 `<data>/issued-tool-replay/` 并在 `gracefulShutdown` `afterDrain` 期间执行 `flush()`，`src/lib/protocol/handle-protocol.mjs` 通过 `deps.issuedToolReplayStore` 注入（缺省 `null` 保持纯内存）。单 scope 写入独立追加文件（`0700` 目录 / `0600` 文件），文件名采用 HMAC-SHA256 摘要 + session/target 16 位标签（scope 明文不落盘），每行以 scope 与 `VM2API_DB_SECRET` / `KIN_DB_SECRET` 派生的 AES-256-GCM 加密，保留空闲 TTL 过期、10 分钟定时清扫、未加载 scope 按标签即时失效（`resetSlotSessionState` / `clear`）、截断行容错及 `KIN_ISSUED_TOOL_REPLAY_PERSIST=0` 关闭开关。
  - **回归测试补齐**：在既有 `test/unit/issued-tool-replay.test.mjs` 中新增 5 条持久化、截断容错、TTL 过期与清除失效用例（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移、无新增依赖，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3058 GitHub Actions CI（`changes` / `ci` run `47645989616` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`8d784ab1a`）合入 PR head `faf3744bd` 的独立工作树完成 `node --check`、Biome（4 文件 0 错）、`npm run test:ci`（13/13）、`issued-tool-replay.test.mjs`（17/17）、关联单测 14/15（`agent-summary-routing.test.mjs:1221` 在基线同位置复现）、3 路单点手破验证（禁用 `store.save`、移除 `clearedAt` 与 `idleMs` 判定均真实 FAIL → 恢复后 17/17 PASS）及沙箱「产出 → 重启 → 复用」与密钥轮换探针（`0700`/`0600`、磁盘无明文，`#issuecomment-7457623451`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E / PG18+Redis 集成测试及生产控制面实机蓝绿演练。

## 1.5.145 — 2026-12-06 · 槽位卡片优先显示代理名称（#3062）

这一版只含 1 个前端修复合并（#3062，`56f7f52bb`，贡献者 `@Victor-Tau`）。

- 修复槽位列表与卡片在非紧凑模式下硬编码渲染代理 `IP:端口`（`host`），导致多条代理共用同一地址时无法直观通过名称区分的问题（#3062）：
  - **代理名称优先展示与未命名回退**：`web/src/features/proxies/proxy-chip.tsx` 抽取 `name = vm.proxy?.label?.trim()`，非 `compact` 模式正文改为渲染 `{label}`（有代理名称时优先显示去首尾空白的名称并去掉等宽 `.field-host`，未命名时回退显示 `host` 并保留 `.field-host`），悬停 `title` 保持展示 `名称 · IP:端口` 与延迟，`compact` 模式及未绑定文案保持不变。
  - **前端回归测试补齐**：在既有 `web/src/features/vm/vm-list-table.test.tsx` 中补充命名与未命名代理卡片正文及悬停提示断言（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`），无开源宿主二进制改动。
- 验证：#3062 GitHub Actions CI（`changes` / `ci` run `47648091594` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`8d784ab1a`）合入 PR head `3c3139ef6` 的独立工作树完成 Prettier 检查、`pnpm -C web test:ci`（9 文件 / 112 用例）、关联单测 `vm-list-table.test.tsx` + `vm-status.test.ts`（117 用例）、改动文件 `eslint`、`typecheck`、`pnpm -C web build` 及手破验证（回退 `proxy-chip.tsx` 致目标用例真实 FAIL → 恢复后 PASS，`#issuecomment-7457619814`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量前端测试、后端/Go/Rust 套件（仅改 `web/` 2 文件）及线上 `ph24` 浏览器目检。

## 1.5.144 — 2026-12-06 · 固定官方模式入站 CC 系统提示词去重与 2.1.321 对齐（#3057）

这一版只含 1 个功能修复合并（#3057，`8baab90e6`）。

- 修复固定 `official` / `official_full` 档下开启 `official_cc_passthrough` 或 `crag_strict_passthrough` 会放行低/高版本官方 Claude Code 入站 `system[]` 或残留官方前缀，导致与 2.1.321 官方提示词双重计算及 `relocateThirdPartySystem` 迁入块覆写/重复包裹的问题（#3057）：
  - **Node / Go `protofront` 双端 1:1 去重与迁移对齐**：`src/lib/protocol/{third-party-system,handle-protocol,crag-print-prompt,crag-321-rectifier,crag-whitelist,outbound-attempt,user-count-tokens}.mjs`、`src/lib/identity/{system-prompt-spec,crs-persona,crs-persona-usage,cwd-mapping}.mjs`、`web/src/features/settings/protocol-pane.tsx`、`docs/PROTOCOL.md` 与 `protofront/internal/{detect,strip,codec}` 同步对齐：在固定 `official` / `official_full` 下（豁免 `auto_mode_classifier`、非空自定义 `persona_templates`、API `body_policy="caller"`）无视 `official_cc_passthrough` / `crag_strict_passthrough`，强制剥离入站计费头与全版本官方 CC 模板前缀，将附加块、辅助任务提示词及第三方 `system` / `role=system|developer` 幂等包裹 `<system-reminder>` 迁入首条 `user` 消息（保留 `cache_control`）并清空顶层 `system`，统一替换为固定 2.1.321 官方提示词或完整官方提示词（CRAG V4 / `cli-hop` 下发 `caller_system.policy: "replace"`，断点预算 `official=0` / `official_full=2`）。
  - **计费统计、工作目录隔离与非固定模式兼容**：`crs-persona-usage.mjs` 跳过调用方迁入的 `<system-reminder>` 块仅统计真实网关 overlay；`cwd-mapping.mjs` 在剥离 `system` 前提取调用方 cwd 维持槽位隔离；非固定模式（`zero` / `custom` / 池级 `passthrough` / `zero_inject` / `override` / `append`）保持回归无损，并补齐 Node 与 Go 对应单测。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.5` `payload-2026.12.06-crag-6.0.5` 与 `crag-debian13 1.1.0`）；`bin/kin-proto-front` 为开源内编二进制，由 `release` 工作流随本版镜像与二进制资产自动重编发布。
- 验证：#3057 GitHub Actions CI（`changes` / `ci` run `47643456715` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`f5997a05c`）合入 PR head `23b6f8d4e` 的独立工作树完成 `node --check`、Biome（24 个 `.mjs`）、`check-gofmt.mjs`、`protofront` `go test -race -count=1 ./...`、`npm run build:proto-front` 真实 UDS sidecar 联调、`npm run test:ci`（13/13）、30 个关联 Node 单测、Web Prettier / `test:ci`（9 文件 / 112 用例）/ 设置页关联单测 / `typecheck` / `build`，以及 Node/Go 单规则手破验证（含固定官方模式判定、全版本官方前缀剥离、`crag-print-prompt` `delete out.system`、`<system-reminder>` 幂等包裹等均真实 FAIL → 恢复后 PASS，`#issuecomment-7456611760`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E、ARM64 构建及线上 `ph24` 实机部署验证。

## 1.5.143 — 2026-12-06 · 默认钉选 CRAG V6 6.0.5 并收录 6.0.4 历史版本（#3053）

这一版只含 1 个载荷钉选修复合并（#3053，`e57701d90`）。

- 默认钉选 CRAG V6 `6.0.5`（`payload-2026.12.06-crag-6.0.5`）并同步更新面板内核目录（#3053）：
  - **载荷默认钉选升级至 CRAG 6.0.5**：`deploy/payload.json` 将 `crag_release` 及 CRAG 6.0.5 资产（`crag-v2` `818376` B / `fd8ee716…`、`crag-v2.payload.enc` `8807932` B / `0974716b…`、`manifest.json` `3280` B / `d31b106b…`、`dist/crag-v2-licensed-amd64.tar.gz` `166601955` B / `639dd54a…`）由 `payload-2026.12.06-crag-6.0.3` 升级钉选至 `payload-2026.12.06-crag-6.0.5`，修复全模型中段 `role:system` 误提升篡改 `system` 致缓存止步 ~27.2K、Haiku 4.5/5m 超 4 断点误裁 `system[2]` 静态前缀、`total_tokens` 递减重复注入 `sys[3]` 与中段消息误抓 Environment 等问题；密钥零轮换（`issuer_public_key_id=9dbb4bc2…`、PEM `a38372fb…`、`payload_key_id=835451e2…`）。
  - **内核目录对齐**：`src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES` 置顶推荐 `payload-2026.12.06-crag-6.0.5`，补充收录 `payload-2026.12.06-crag-6.0.4`（移除 V6 工具名 `mcp__crag__` 强行改名恢复与 V5/vm2api 透传对齐，修复 ToolSearch `tool_reference` 与第三方工具双重前缀 400，`size=166615933`、`manifestSha256=c47300d9…`、`sha256=74be07a5…`）历史条目，并将 `payload-2026.12.06-crag-6.0.3` 顺延为历史版本。
- 载荷与数据库：本版无新增数据库迁移，无开源宿主二进制改动；`deploy/payload.json` 升级钉选 CRAG V6 `6.0.5`（`payload-2026.12.06-crag-6.0.5`，`crag-debian13 1.1.0` 与其余载荷不变，密钥零轮换）。
- 运行环境、上游基线与回退披露：
  - **未验证运行环境**：本版未执行 Docker 槽、KVM 客机、custom-os 客机三环境实机运行及 `ph24` 线上金丝雀实测（已完成真实联网拉取 24 个载荷文件与 `--check`、单归档实跑 `./crag-v2 --version` = `6.0.5-native-v4`、`readelf -V <= GLIBC_2.34`、`manifest.json` 25 项能力含 `prompt_spec_v1`/`crag_shm_v6`/`single_cc_runtime_v6` 及 `verifyCragV2Tree()` 验签 `ok: true`）。
  - **上游源码基线**：关联上游内核 PR `dofastted/crag#73`（`091acfe81ef23c0182911ed27e0c473dc051d366`）及其叠栈基底 `dofastted/crag#72`（`f9a043d5c85fdaeca81fa2864acdd42183689a83`）当前在 `dofastted/crag` 仍为 `OPEN` 状态，尚未合入 `origin/main`。
  - **回退办法**：密钥零轮换，无需重新授权；线上实例可直接在管理面板内核目录切回 `payload-2026.12.06-crag-6.0.4` / `6.0.3` / `6.0.2`，或回退本版单提交（`e57701d90`）恢复默认钉选 `6.0.3`。
- 验证：#3053 GitHub Actions CI（`changes` / `ci` run `47636107959` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`90ee7fd95`）的独立工作树对 head `4019a5385` 完成远端 prerelease `payload-2026.12.06-crag-6.0.5`（13/13 资产）及 `6.0.4` 摘要核验、实时 `fetch-payload.mjs --skip-os` + `--check`（24/24）、单归档二进制 `./crag-v2 --version`/`readelf -V`/`verifyCragV2Tree()`、`node --check`、Biome、`npm run test:ci`（13/13）、15 个关联单测及 2 处单点手破验证（篡改 `kernel-catalog.mjs` `manifestSha256` 与 `deploy/payload.json` `crag-v2` `sha256` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7456229132`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E、前端/Go/Rust/ARM64 测试（未改对应模块）及 Docker/KVM/custom-os/`ph24` 实机验证。

## 1.5.142 — 2026-12-06 · 兼容 `claude-desktop-3p` 首条多块用户消息的 `fp3` 校验（#3043 / #3029）

这一版只含 1 个功能修复合并（#3043，`a62c7a0bf`，修复 #3029）。

- 修复 Windows Claude Desktop Code 模式（`claude-desktop-3p`、`agent-sdk`）在首条用户消息（`messages[0]`）携带多个 `text` 块且首块非 `isMetaWrapperOnly` 时，`fp3` 候选扫描提前中止导致合法请求被误判 `spoofed_cc` / `fp3_mismatch`（HTTP 403）的问题（#3043 / #3029）：
  - **Node / Go 双端对称放行与安全边界保留**：`src/lib/identity/official-cc-verifier.mjs`（`candidateFirstUserTexts` / `verifyBillingHeader`）与 `protofront/internal/detect/official_cc.go`（`firstUserCandidateTexts` / `parseBillingHeader`）同步引入 `allowAllFirstUserTextBlocks`，仅当 `cc_entrypoint` 为 `claude-desktop-3p`（大小写不敏感）时将首条 `role: "user"` 消息的全部 `text` 块纳入 `fp3` 候选；其他 entrypoint（如 `cli`）与后续消息（`messages[1+]`）的严格拒绝边界保持不变。
  - **双端回归测试补齐**：在 `test/unit/strict-official-cc-verifier.test.mjs` 与 `protofront/internal/detect/detect_test.go` 中按脱敏抓包形态覆盖直连/代理放行及跨消息、跨 entrypoint 的 `spoofed_cc` 拒绝反例（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）；`bin/kin-proto-front` 为开源内编二进制，由 `release` 工作流随本版镜像与二进制资产自动重编发布。
- 验证：#3043 GitHub Actions CI（`changes` / `ci` run `47628730510` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`835e236eb`）合入 PR head `b8b778b2a` 的隔离工作树完成 `verify-commit-evidence --check-diff`（4 文件）、`node --check`、Biome（2 文件 0 错）、`check-gofmt`、`protofront` `go test -race -count=1 ./...`（10/10 顶层及全子用例）、`npm run build:proto-front` 真实 UDS sidecar 联调（`proto-front-sidecar.test.mjs` 3/3）、`npm run test:ci`（13/13）、12 个关联 Node 单测（含 `strict-official-cc-verifier.test.mjs` 171/171）及 Node/Go 4 路单点手破验证（分别关闭修复与放宽 entrypoint 边界均真实 FAIL → 恢复后 PASS，`#issuecomment-7455321395`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E、前端/Rust/ARM64 测试（未改对应模块）及真实 Windows Claude Desktop / `ph24` 线上实测。

## 1.5.141 — 2026-12-06 · Gemini 面板模型测试与健康探针补齐系统提示词和只读工具演练（#3046）

这一版只含 1 个功能修复合并（#3046，`835e236eb`）。

- 修复 Gemini 面板模型测试（`startPanelLoopbackTestRun`）与 Google 健康探针（`runGeminiLoopbackTestChat`）的回环载荷缺少 `systemInstruction`、`tools` 与 `toolConfig`，导致测试调用既未演练系统提示词入站策略/WAF 清洗、也在 CRAGGemini 因 `client_tools` 为空跳过 MCP 工具链路的问题（#3046）：
  - **完整回环载荷构造**：`src/lib/gemini/routes.mjs` 的 `buildGeminiLoopbackPayload` 统一携带标准 `systemInstruction`，并在 `resolveGeminiModelFormatProfile(model, { target: 'antigravity' })` 判定支持工具的模型上注入只读 `functionDeclarations`（`get_environment_info`）与 `toolConfig.functionCallingConfig.mode = 'AUTO'`（纯生图等不支持工具的模型保持不带工具）。
  - **诊断探针临时会话隔离**：`createGeminiPublicHandler` 新增 `isMasterDiagnosticProbe` 判定，使无显式会话种子的单轮 `master` 面板诊断与健康探针即使携带工具也保持 `sessionEphemeral = true`，避免临时会话泄漏，同时不影响普通用户多轮工具会话；同步更新 `test/unit/gemini-host.test.mjs`、`gemini-health-probe.test.mjs` 与 `gemini-scheduling-status.test.mjs` 回归断言（含补齐 `environmentView` 对应 `#3032` 的 7 个字段预期）。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3046 GitHub Actions CI（`changes` / `ci` run `47631020904` / `Devin Review`）全部绿灯；合并前在基于 `origin/dev`（`048d36005`）的 head `69018f605` 完成 `node --check`、Biome（4 文件 0 错）、关联 Gemini 单测（`gemini-host` / `gemini-health-probe` / `gemini-scheduling-status` 87/87 + `gemini-foundation` / `gemini-request-log` / `gemini-routes-import-proxy` / `health-probe` 170/170）、`npm run test:ci`（13/13）及 2 处单点手破验证（移除 `systemInstruction`/`tools` 与撤回 `isMasterDiagnosticProbe` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7454827960`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 `npm run test:unit`、E2E、Go/Rust/前端/ARM64 测试（未改对应模块）及线上 `ph24` 实机部署验证。

## 1.5.140 — 2026-12-06 · Gemini 调度 SSOT 收口至 Rust `kin-scheduler`、OAuth/生命周期加固与面板契约对齐（#3037）

这一版只含 1 个功能修复合并（#3037，`fb13c9f04`）。

- 统一 Gemini 调度冷却/沉底/探活 SSOT 至 Rust `kin-scheduler`，并加固 OAuth 巡检、生命周期与面板契约（#3037）：
  - **Rust `kin-scheduler` Gemini 调度 SSOT**：向后兼容新增 `quota_group`、`cooldown_scope` 与 `model_cooldowns`，实现家族级 429 冷却、`quota_exhausted` 与瞬态 `rate_limit429` 分级、`Server5xx`/`Transport` 沉底，以及 `NodeType::GeminiEnv` 的 `/live` 探活与 `idle_first` 对齐；Node 侧清零静默 429 重试与无排除 `reacquireNode`，`clearRestriction` 兼容未声明 `external_scheduler_ssot_v1` 旧内核自动 `reset_circuit`。
  - **Python Host 生命周期与 OAuth 加固**：解耦 `/usage` 对巡检 `checked_at` 的覆写饥饿，按 `error_kind` 分级 OAuth 刷新避免瞬态故障误判 `reauth_required`，保护已确认封禁状态不被元数据 200 覆写取消 `auto_stop`，新增 `token-refresh` 与可逆 `enable` 能力。
  - **控制面与前端契约对齐**：补齐 `POST /api/panel/gemini/environments/:id/enable`、`disable`/`reapGemini` 席位释放、`DELETE /api/panel/gemini/environments/:id` 触发 `triggerSchedulerSync('gemini_delete')`（同时保留 `#3040` 的 `reclaim_pending: true` 返回语义）与全量 `syncSchedulerConfig` 刷新，同步对齐 Web UI 生命周期标签与一键启用。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）；`bin/kin-scheduler` 由 `release` 工作流随本版镜像与二进制资产自动重编发布。
- 验证：#3037 GitHub Actions CI（`changes` / `ci` run `47629917008` 3m42s / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`b869310d8`）的隔离工作树完成 `verify-commit-evidence --check-diff --strict-no-new-tests`（46 文件、0 新增测试文件）、Rust 门禁（`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked` 177/177、`npm run build:scheduler` 3.8M 真实二进制联调）、`node --check`、Biome（19 文件 0 错）、`npm run test:ci`（13/13）、58 个关联隔离 Node 单测（58/58）、Python 14 组 `test/unit/gemini-*.py`（14/14）、Prettier（11 文件）、`pnpm -C web test:ci`（9 文件 112/112）、11 个关联前端单测（156/156）、`tsc -b && vite build` 及 2 处单点手破验证（破坏 `routes.mjs` `reclaim_pending` 合并块与 `health.rs` `NodeType::GeminiEnv` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7454729227`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全仓 555 文件 Node 单测、E2E、Go 测试、ARM64 构建及线上 `ph24` 实机部署验证。

## 1.5.139 — 2026-12-06 · CF R2 订阅鉴权下载与 GitHub / CF R2 双渠道 CRAG 内核拉取（#3035）

这一版只含 1 个功能合并（#3035，`0885aa05e`）。

- 新增 Cloudflare R2 订阅鉴权下载与 Claude CRAG 双渠道（GitHub / CF R2）内核拉取能力（#3035）：
  - **Ed25519 授权凭证与管理员鉴权边界**：新增 `src/lib/admin/artifact-grant.mjs`、`artifact-download.mjs`、`artifact-routes.mjs` 与 `scripts/fetch-artifact-grant.mjs`，对 `CRAGD1.` 授权凭证实施 Ed25519 验签、产品/宿主/`TTL ≤ 900s`/Broker Origin 白名单校验；`panel-acl.mjs` 限制 `/api/panel/artifacts*` 仅管理员可访问（`sameOriginPost` + `Cache-Control: no-store` + `Referrer-Policy: no-referrer`）。
  - **公钥钉选与 CRAGGemini 云端订阅下载门禁**：`deploy/payload.json` 补齐受 SHA-256 钉选校验的 `crag_authorization.issuer_public_key_pem` 与 `geminiPublicKeyPin.issuer_public_key_pem`（文件清单与摘要保持不变）；`src/lib/gemini/subscription.mjs` 与 `src/lib/vm/crag-subscription.mjs` 补齐 `requestArtifactGrant` 与占位凭据自愈；`scripts/fetch-default-gemini.py`、`scripts/gemini-maintenance.py` 与 `src/lib/gemini/maintenance.mjs` 强制在线下载/更新走云端订阅鉴权（未购返回 `403 gemini_purchase_required` / 退出码 `3`，本地诊断/恢复/回滚保持开放）。
  - **Claude CRAG 双渠道拉取与前端下载入口**：`src/lib/admin/kernel-catalog.mjs`、`release-kernel.mjs`、`panel-routes.mjs` 支持 `POST /api/panel/kernels/pull` 接收 `source: 'github' | 'cf_r2'`（默认 `github`，非法 `source` 或 `cli-node` 传 `cf_r2` 均在路由与目录层双重拒绝返回 HTTP 400；CF R2 流复用 `size`/`sha256`/`verifyCragV2Tree` 完整验签链路），并在 `GET /api/panel/kernels/releases` 合并已购 CF R2 版本；前端新增 `web/src/features/wrap/artifact-download.tsx` 挂载于 `/wrap`、`/crag-subscription`、`/settings/gemini`、`/crag-preview`。
- 载荷与数据库：本版无新增数据库迁移，无预编闭源二进制替换（`deploy/payload.json` 仅追加两个受 SHA-256 校验的 Ed25519 签发者公钥 PEM 字段，继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3035 GitHub Actions CI（`changes` / `ci` run `47627199672` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`b869310d8`）合入 PR head `0e1adce77` 的隔离工作树完成 `verify-commit-evidence --check-diff`、双 Ed25519 公钥钉选核验、`node --check`、Biome（15 文件 0 错）、`npm run test:ci`（13/13）、28 个关联 Node 单测（27/28 PASS；`gemini-host.test.mjs:451` 经基线复跑确认为 `origin/dev` 既有失败）、Python 门禁（`py_compile`、`fetch-default-gemini-pins` 15/15、`gemini-host-license-align`、`test_native_cli` 7/7）、`pnpm -C web test:ci`（9 文件 112/112）、9 个关联前端单测（194/194）、ESLint（0 errors）、`tsc -b && vite build` 及 3 处单点手破验证（破坏 `artifact-grant.mjs` Ed25519 验签、`panel-routes.mjs` 非 CRAG `cf_r2` 门禁、`artifact-download.tsx` 购买门禁均真实 FAIL → 恢复后 PASS，`#issuecomment-7454671262`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E、Go/Rust/ARM64（未改对应模块）及评审侧独立线上实测（PR 描述含作者 `dl.vm2api.org` 实测记录）。

## 1.5.138 — 2026-12-06 · Gemini 删槽席位释放失败时原子落盘待回收队列并自动补释放（#3040，接管 #3010）

这一版只含 1 个功能修复合并（#3040，接管并合入 #3010 意图，`cfb0a1fa2`，致谢 `@tianbocheng`）。

- 修复删除 Gemini OAuth 环境遇到授权中心不可达或 CRAGGemini 加密载荷未就绪（`gemini_subscription_package_unready`）时删槽被阻断、以及盲目吞错会导致付费席位永久泄露的问题（#3040 / #3010）：
  - **删前原子落盘与 fail-closed 防泄露**：`src/lib/gemini/subscription.mjs` 为 `releaseEnvironment` 新增 `deferOnFailure` 选项并由 `DELETE /api/panel/gemini/environments/:id`（`src/lib/gemini/routes.mjs`）启用；拿到有效 64 位 hex `permit_sha256` 后若权威端释放或载荷鉴权失败，先原子落盘至 `private/deferred-releases.json`（`0o600`，`publishFile` 临时文件 + `fsync` + `rename` + 目录 `fsync`，含版本/宿主机/结构/去重校验；落盘失败则 fail-closed 返回 `409 gemini_subscription_invalid_reclaim` 拒绝删除），落盘成功后再放行删除并返回 `reclaim_pending: true`；`api_key`、未绑席位 OAuth、无本地权益及 v1 权益路径保持原语义不变。
  - **自动补释放与队列剪枝**：`status({ sync: true })`、`recover()`、`upgrade()`、`bindEnvironment()`、`reconcileEnvironmentSeats()`、`ensureEnvironmentSeat()` 及 `src/server.mjs` 15 秒维护循环在权威端/载荷恢复后自动补释放待回收条目并清理队列（同步后已不在 v2 roster 或确认非 v2 权益的条目自动剪枝）；`status()` 透出 `reclaim_pending_count`。
  - **前端删除反馈对齐**：`web/src/features/vm/{queries.ts,delete-vm.ts,list-page.tsx}` 的 `completeGeminiDeletion` 在 `reclaim_pending: true` 时展示准确的待回收队列提示并刷新 `GEMINI_INVENTORY_KEY`；回归单测并入 `test/unit/gemini-crag-subscription.test.mjs`、`test/unit/gemini-panel-vm-align.test.mjs` 与 `web/src/features/vm/delete-vm.test.ts`（零新增测试文件）。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3040 GitHub Actions CI（`changes` / `ci` run `47627018163` / `Devin Review`）全部绿灯；合并前在 Docker `node:22-bookworm`（`v22.23.5`）基于最新 `origin/dev`（`28b09d025`）完成 `node --check`、Biome/Prettier、`npm run test:ci`（13/13）、目标单测（23/23）、`pnpm -C web test:ci`（9/9 文件 112/112）、关联前端单测（13 文件 219/219 + 4 关键文件 143/143）、`tsc -b && vite build` 及 3 处单点手破验证（跳过 `saveDeferredRelease`、跳过 `flushDeferredReleasesLocked`、关闭 `reclaim_pending` toast 均真实 FAIL → 恢复后 PASS，`#issuecomment-7454293697`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、E2E、Go/Rust/ARM64 及线上 `ph24` 实机断网删槽演练。

## 1.5.137 — 2026-12-06 · 非鉴权页面统一禁用 Chrome 自动填充与风控 JEV 前置预筛默认折叠（#3033）

这一版只含 1 个前端修复合并（#3033，`5733a2d9c`）。

- 修复非鉴权业务页 Chrome 密码管理器 / 自动填充误弹以及风控 JEV 前置小模型预筛默认常驻占屏问题（#3033）：
  - **非鉴权页面统一关闭 Chrome 自动填充**：以 `web/src/lib/autofill.ts` 为单一真源（`NO_AUTOFILL_TOKEN = 'chrome-off'`），在 `Input` / `PasswordInput` / `Textarea` / `CommandInput` / `InputOTP` 默认关闭自动填充；非鉴权 `type="password"` 统一渲染为 `type="text"` + `.masked-input`（`-webkit-text-security: disc`、占位符保持 `none`）并覆盖调用方 `autoComplete`，同时为全部非鉴权 `<form>` 补齐 `autoComplete="off"` 与原生输入框补齐 `NO_AUTOFILL_INPUT_PROPS`；仅 `web/src/features/auth/login-page.tsx` 显式透传 `allowAutofill` 放行登录自动填充。
  - **JEV 前置小模型预筛默认折叠**：`web/src/features/risk/model-settings.tsx` 将「前置小模型预筛」收敛为默认关闭且默认折叠（`defaultPrescreenOpen = false`）的单行 `Collapsible` 状态条，点击「高级配置」展开完整配置项。
- 载荷与数据库：本版仅改动 `web/src/` 下 26 个前端文件，无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3033 GitHub Actions CI（`changes` / `ci` run `47622615324` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`b7c1a9ca0`）合入 PR head `c62d4beac` 的隔离工作树完成 `verify-commit-evidence --check-diff`（26 文件 0 错）、Prettier、ESLint（24 个改动 ts/tsx 0 errors）、`pnpm -C web test:ci`（9 文件 112/112）、19 个关联前端单测文件（304/304）、`pnpm -C web typecheck`（`tsc -b` 0 errors）、`pnpm -C web build`（4549 modules）及 2 处单点手破验证（破坏 `input.tsx` `masked` 与 `model-settings.tsx` `defaultPrescreenOpen` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7453895705`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行 Node/Go/Rust/Python/E2E/ARM64 测试（未改对应模块）、全量无关页面前端单测及真实 Chrome 浏览器手工交互点测。

## 1.5.136 — 2026-12-06 · Rust 全局调度器接管、三主池 × 二态模型、原生业务闸门与每池原子前置队列（#3032）

这一版只含 1 个功能合并（#3032，`b7c1a9ca0`）。

- Rust 全局调度器接管与三主池 × 二态模型收敛（#3032）：
  - **三主池 × 二态模型（Rust SSOT）与严格优先级分层**：将顶层号池统筹为 `anthropic` / `openai` / `google` 三个主池（保留自定义 `/pools` 与 API Direct 向后兼容），每池仅分 `available` 与 `unavailable` 两态；`seats_full`、`rate_limited_429`、`quota_gate_reached`、`new_sessions_blocked`、`active_hours_rest` 均保留在 `available` 内按 `restricted_band (0 < 1 < 2) -> member_role -> effective_weight_tier DESC` 自动沉底并保持自动恢复语义。同优先级内严格遵循 Web 策略（`balanced` 加权归一化原子 SWRR、`fill` 高权重填满、`cache_first` 同级内 L2 亲和与空闲优先，零跨级反超）；三池统一默认 `weight = 10`（`1..100`），解除虚拟池 60s 队列超时截断。
  - **Rust 原生业务闸门与原子前置队列**：将 Anthropic 5h/7d/`exhaustion_guard`/Fable/`weekly_split`/`large_cold`/原子 `DailySessionLedger`/`model_allowlist`/`active_hours`、Codex 额度闸、Gemini `model_group_quotas` & `model_group_cooldowns` 迁入 `scheduler/crates/scheduler-core` 与 `scheduler-proto`；引入可注入 `Clock`、`PoolCompiledIndex`、64B 对齐 `AtomicNodeFast` 单字 CAS、O(1) `session_latest_stick` / `recent_sessions` 与每池 `PoolAdmissionQueue`（`Continuing > Normal` FIFO、`queue_max` 快速 429、RAII 取消中继、O(1) 直达交接与唤醒重检）。
  - **Node 双脑清理、Web 三池二态视图与离线 Replay**：移除 Node 侧双脑过滤、影子冷却与 16×/8× 重试循环，贯通三池两态投影与策略下发；`web/src/` 56 文件收敛为三主池 × 二态视图并补齐 `cache_first`、OpenAI 独立策略与单槽 `weight` 配置；新增离线回放工具 `scripts/replay-scheduler.mjs`（Stages 0–4）并同步更新 `docs/scheduler-m3-parity.md`。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）；`bin/kin-scheduler` 由 `release` 工作流随本版镜像与二进制资产自动重编发布。
- 验证：#3032 GitHub Actions CI（`changes` / `ci` run `47622413407`）全部绿灯（`arm64-native-cli` 与 `pg-redis-integration` 跳过）；合并提交 `b7c1a9ca0` 记录了 WSL2 Debian（`node v24.13.0`、`RUSTUP_TOOLCHAIN=1.86.0`，基于 `origin/dev@bcdda86c7`）的本地验收与 3 处单点手破验证（`cargo fmt/clippy`、`cargo test --workspace --locked` 169/169、`http_uds_integration` 20/20、`replay-scheduler.mjs` 15/15、`node --check`、Biome、`npm run test:ci` 13/13、22 组真实二进制调度单测、`pnpm -C web typecheck && test:ci && build` 与 24 组关联前端单测 314/314）；需如实说明：`#3032` 由作者直接合入 `dev`，PR 评论区无合并前独立验收评论（验收记录载于合并提交正文）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行项：Docker `node:22` 容器复跑、全量 555 个无关后端单测、ARM64 交叉构建及线上 `ph24` 生产灰度实测。

## 1.5.135 — 2026-12-06 · 面板与路由暴露 CRAG Mode B Builder 并发设置（#3018）与 Google API Key 直连 WAF 豁免及多 CLI 净化加固（#3026）

这一版包含 2 个合并（#3018、#3026；`#3026` 在发版准备期间由并行会话合入 `dev`，已按 `v1.5.134..origin/dev` 对账纳入）。

- 暴露 CRAG 6.0.3+ Mode B 匿名 Builder 自适应并发策略（`mode_b_builder_profile`）与最大并发上限（`mode_b_max_builders`）全链路配置与面板设置（#3018）：
  - `src/config/routing.json` 默认新增 `inference.mode_b_builder_profile: "auto"`；`src/lib/vm/slot-engine.mjs` 新增 `MODE_B_BUILDER_PROFILES`（`auto`|`eco`|`balanced`|`performance`）、`MODE_B_MAX_BUILDERS_MIN/MAX`（`1..20`）及规范化/校验与能力判定函数，接入 `normalizeInferenceConfig` 与 `validateInferenceRoutingPatch`。
  - `src/lib/admin/panel-api.mjs` 的 `presentInference` 规范化返回两键；`src/lib/admin/routing-runtime.mjs` 的 `inferenceTouchesKernel` 将两键纳入内核配置联动与空闲重载。
  - `src/lib/transport/rust-kernel-supervisor.mjs` 在 `writeKernelConfig` 中按 `mode_b_adaptive_builders_v1` 能力门控写入（旧内核且默认 `auto` 不写新键避免存量升级无意义 `kernel.json` 抖动；显式非默认档位或具备能力的新内核准确写入，并纳入 `sessionPolicyChanged`）。
  - `web/src/types/panel-routing.ts`、`web/src/features/settings/routing-draft.ts`、`web/src/features/settings/pool-pane.tsx` 在「账号池 → 席位」设置卡提供「CRAG Mode B Builder 并发策略」与「CRAG Mode B 最大 Builder 并发上限」（1–20 / 留空自动）选择器，接入 dirty/pending 跟踪与保存载荷；回归测试并入 4 个既有单测文件。
- Google API Key 直连 100% 豁免 WAF 429 与多 CLI / 工具参数描述净化加固（#3026）：
  - `src/lib/gemini/prompt-normalizer.mjs` 对 `target !== 'antigravity'` 直接字节原样透传（`mode: 'exempt'`、`changed: false`、零修改）；`src/lib/protocol/gemini-convert.mjs` 仅在 `target === 'antigravity'` 执行 `stripAnthropicBillingLines`；`src/lib/gemini/waf-prompt-sanitizer.mjs`、`src/config/routing.json`、`docs/PANEL_API.md` 将 `apply_to_google_direct` 归一为 `false` 并新增 `invariants.google_direct_exempt: true`；前端 `web/src/features/system/{google-prompt.ts,google-waf-panel.tsx}` 移除直连开关改为只读豁免提示。
  - 解耦 `strict_pure` 与 `agy_cli_strip`，补齐四协议与 IR 回退路径 WAF 净化与 `waf_*` 遥测；新增 COW `sanitizeToolSchemaPropertyDescriptions`（仅 `target === 'antigravity'`）清洗嵌套工具参数人类可读 `description` 中的裸 `CLAUDE.md`/`.claude/`/`Claude` 且保护围栏/行内反引号代码与 schema 结构字段。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3018（CI run `47616806736`，`#issuecomment-7452828740`）与 #3026（CI run `47620263951`，`#issuecomment-7453338781`）GitHub Actions CI 均全部绿灯，各自完成 `node --check`、Biome/Prettier、`npm run test:ci`（13/13）、关联 Node 单测、`pnpm -C web test:ci`（9 套件 112/112）、关联前端单测、`tsc -b && vite build` 及单点手破验证（#3018 2 处、#3026 后端 7 处 + 前端 2 处 + 真实 `craggemini-core 0.6.14` 90 用例 A/B 回放 90/90 HTTP 200）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行全量 555 文件 unit、E2E、Go/Rust 门禁及线上 `ph24` 实测。

## 1.5.134 — 2026-12-06 · 裸 429 有界冷却、统一 `max_accounts_per_request` 账号上限 SSOT 与上游 400 不误切号守卫（#3019）

这一版只含 1 个功能修复合并（#3019）。

- 修复裸 429 冷却与过早终止、多链路 `max_accounts_per_request` 语义分歧以及上游 400 误切号问题（#3019）：
  - 裸 429 有界冷却：`src/lib/pool/upstream-error-policy.mjs` 导出 `BARE_429_COOLDOWN_MS = 8_000`，裸 429（`rate_limited_unknown`）返回 `action: 'continue-and-cooldown'` 与 `cooldownUntil: now + BARE_429_COOLDOWN_MS`（保留在 `SOFT_COOLDOWN_REASONS` 中不释放会话）；`src/lib/pool/failover-runner.mjs` 移除 `bare429Accounts.size >= 2` 提前中止，使 3 账号池在 2 个号裸 429 时可落到第 3 个健康账号。
  - 统一 `max_accounts_per_request` 账号上限 SSOT（默认 3，含首个账号，非 `1+3`）：`FailoverRunner` 通过 `attemptedAccounts` 集合将 0-execution `slot_busy` 失配纳入上限并钳制 `maxUnitSwitches <= accountCap - 1`；API 池（`handle-protocol.mjs`）按 `apiMaxAccounts = Math.min(apiAccountCap, apiMaxSwitches + 1)` 封顶；Codex（`handle-codex.mjs`）`codexFailoverBudget` 返回 `maxAccounts` 并钳制 `maxSwitches <= maxAccounts - 1`；前端 `web/src/types/panel-routing.ts` 导出 `RoutingFailoverConfig`，`web/src/features/settings/pool-pane.tsx` 联动钳制切号次数上限并澄清 Web SSOT 与上游 400/拒答不切号说明。
  - 上游 400 守卫：`src/lib/pool/upstream-error-policy.mjs` 为 `isPlanLimitMessage(message)` 增加 `status !== 400` 守卫（保留 `organization_disabled`、`credential_ensure_failed`、`crag_prompt_replace_empty_unsupported` 三类例外），并补齐上游 400 与 `refusal_guard` 不切号回归测试（全部用例并入 5 个既有单测文件）。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3019 GitHub Actions CI（`changes` / `ci` run `47617054706` / `Devin Review`）全部绿灯；合并前在 `origin/dev@85ac4c627` 与最新 `origin/dev@c0527476b` 均已完成验证，实跑 Biome、`node --check`、`npm run test:ci`（13/13）、20 组关联单测（644/644）、Prettier/ESLint（3 个触及前端文件 0 errors）、`pnpm -C web test:ci`（9/9 文件 112/112）、`settings-routing-audit.test.tsx`（23/23）、`tsc -b && vite build` 及 5 处单点手破验证（均真实 FAIL → 恢复后 PASS，`#issuecomment-7452859709`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行全量 555 文件 unit、E2E、Go/Rust/ARM64 及线上 `ph24` 实机部署验证。

## 1.5.133 — 2026-12-06 · SSE 终态错误前排空尾缓冲与传输错误诊断文案脱敏（#3014）

这一版只含 1 个功能修复合并（#3014）。

- 修复流式响应中段 `event: error` 后残留孤立 `content_block_delta` 及上游断连透出 Bun/fetch 内部诊断文案问题（#3014）：
  - `src/lib/identity/crs-persona-usage.mjs` 与 `src/lib/protocol/slot-boundary.mjs` 提取 `flushOpenBlocks`，在 `payload.type === 'error' || payload.type === 'message_stop'` 输出前先 flush 全部未闭合块尾缓冲并标记 `terminalSeen = true`，后续 `flush()` 返回 `[]`。
  - `src/lib/protocol/handle-protocol.mjs` 增加 `terminalSseEmitted` 守卫（结合 `streamTracker?.isFinished()`），`flushPersonaSseTail` / `flushSlotSseTail` 在终态已发送后立即短路，杜绝终态后刷出孤立 delta。
  - `src/lib/core/errors.mjs` 新增导出 `sanitizeUpstreamTransportErrorMessage`，并在 `mapUpstreamError` 与 `src/lib/protocol/stream-truncation.mjs`（`buildAnthropicSseError`、`createAnthropicSseErrorRemapper` 含 `strictPassthrough` 与常规路径）清洗 Bun/fetch 内部诊断与原始 socket 断连噪音，同时保留 `license_invalid` 脱敏与 `strictPassthrough` 普通错误原样透传语义。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3014 GitHub Actions CI（`changes` / `ci` run `47615841958` / `Devin Review`）全部绿灯；合并前在 `origin/dev@85ac4c627` 与最新 `origin/dev@c0527476b` 均已完成验证，实跑 Biome、`node --check`、`npm run test:ci`（13/13）、4 份直接关联单测（126/126）、18 组强关联单测套件（含 `failover-runner` 128/128）及 3 处单点手破验证（跳过 `crs-persona-usage.mjs` / `slot-boundary.mjs` 终态前 `flushOpenBlocks` 与旁路 `sanitizeUpstreamTransportErrorMessage` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7452694086`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行全量 555 文件 unit、E2E、`web/`/Go/Rust 门禁（未改动对应模块）及线上 `ph24` 实测。

## 1.5.132 — 2026-12-06 · OAuth 401 刷新 singleflight 合并、请求级 AbortSignal 隔离与失败有界冷却（#3015）

这一版只含 1 个功能修复合并（#3015）。

- 修复高并发触发上游 401 凭证刷新时的串行重跑、取消挂死 lease 与失败无冷却雪崩问题（#3015）：
  - `src/lib/oauth/oauth-credentials.mjs` 保留 `codex:` Redis 分布式锁及 `fail-closed`（`oauth_refresh_lock_busy`），升级 `withCredentialRefreshLock(key, fn, opts)` 支持 `singleflight: true`（同 slot 并发共享单次 in-flight Promise、请求级 `AbortSignal` 隔离取消不中断后台共享刷新、10s 有界失败负缓存并在写入新凭证或 `bypassNegativeCache` 时立即失效）。
  - `src/lib/transport/go-worker-client.mjs`、`src/lib/transport/slot-oauth.mjs`、`src/lib/transport/kernel-router.mjs`、`src/lib/protocol/handle-protocol.mjs` 透传请求级 `signal`，已中止快速抛出 `AbortError` 并转为 `clientCancelledResult`。
  - `src/lib/pool/failover-runner.mjs` 新增 `oauth_refresh_failed_cooldown_ms: 20_000`（夹紧 5s–60s），`recoverCredential` 绑定请求级 `AbortSignal` 与剩余 deadline（取消时立即释放 Rust `kin-scheduler` lease 与 `SessionGate`），非 `invalid_grant` 刷新失败返回 `scope: 'account'`、`action: 'continue-and-cooldown'`、`reason: 'oauth_refresh_failed'` 有界冷却；回归用例并入 `test/unit/oauth-credentials.test.mjs` 与 `test/unit/failover-runner.test.mjs`。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3015 GitHub Actions CI（`changes` / `ci` run `47616030649` / `Devin Review`）全部绿灯；合并前在原基线（`85ac4c627`）与最新 `origin/dev`（`cdf7495be`）合入复核，实跑 `node --check`、Biome 格式检查、`npm run test:ci`（13/13）、9 个 OAuth/failover 关联单测套件（454/454，复核 378/378）及 3 处手破验证（关闭 `singleflight`、关闭 `raceWithAbortSignal`、非 `invalid_grant` 冷却置空均真实 FAIL → 恢复后 PASS，`#issuecomment-7452716571` / `#issuecomment-7453159236`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os --check` 全量 24 文件校验通过；未运行需外部 PostgreSQL/Redis 的 E2E、全量 555 文件 unit、`web/` 前端测试与构建（未改前端）及线上 `ph24` 实机部署验证。

## 1.5.131 — 2026-12-06 · 调度器全池冷却 `probeOne` 增加 1000ms 节点级与池级最小探测间隔（#3013）

这一版只含 1 个功能修复合并（#3013）。

- 修复全池冷却进入 `probeOne` 探测路径时因无最小间隔导致的 1 秒内串行穿透打上游问题（#3013）：
  - 在 `scheduler/crates/scheduler-core/` 引入 `PROBE_ONE_MIN_INTERVAL_MS = 1_000`（1 秒），通过节点级 `NodeMutable.last_probe_at_ms` 与池级无锁 CAS `SchedulerEngine.pool_last_probe_at_ms`（配失败自动回滚的 `PoolProbeClaimGuard`，零锁嵌套）双重实施 1000ms 最小探测间隔。
  - 在 `switch()` 与非 `Ok` 未提交释放时先于清 `probe_in_flight = false` 原子刷新探测时间戳，命中节流时在 `excluded` detail 记录 `probe_one_throttled(wait_ms=<n>)`；探针 `commit()` / `release(Ok)`（`health::record_healthy_recovery`）与 `unrest_node` 时清零时间戳，恢复健康后立即正常调度，保留队头解死锁与健康流保护语义。
  - 回归单测并入 `scheduler/crates/scheduler-core/tests/tier_rank_health_tests.rs`，未新建测试文件。
- 载荷与数据库：本版无新增数据库迁移，无 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）；`bin/kin-scheduler` 由 `release` 工作流随本版镜像与二进制资产自动重编发布。
- 验证：#3013 GitHub Actions CI（`changes` / `ci` run `47615650249` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`1aeb945e6`）合入 PR head `5629a0ded` 的隔离工作树实跑 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked`（163/163，`tier_rank_health_tests` 45/45）、`npm run build:scheduler`（`bin/kin-scheduler` 3.4M）、`npm run test:ci`（13/13）、21 组 `*scheduler*` Node 集成/parity 单测及手破验证（将 `PROBE_ONE_MIN_INTERVAL_MS` 改为 `0` 后 2 条回归用例均真实 FAIL → 恢复后 5/5 PASS，`#issuecomment-7453044105`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、`web/` 前端测试与构建（仅改 `scheduler/`）、Docker/KVM 客机实跑及线上 `ph24` 部署实测。

## 1.5.130 — 2026-12-06 · 对齐 Gemini 5h/7d 共享额度窗口、避免代理/瞬态故障误触发节点冷却与次要状态降级展示（#2657）

这一版只含 1 个功能修复合并（#2657）。

- 修复 Gemini 5h/7d 共享额度窗口统计、误触发节点冷却与面板账号状态分层展示（#2657）：
  - 额度窗口与零纪元对齐：宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`、`scripts/gemini_host_inference.py`）、后端（`src/lib/gemini/quota-admission.mjs`、`src/lib/scheduler/scheduler-runtime.mjs`）与前端（`web/src/lib/gemini-quota-groups.ts`、`web/src/features/vm/gemini-slot.ts`）统一将 `<= 0` 的零纪元 `reset_at`（如 `1970-01-01T00:00:00Z`）清洗为未开窗（`null`/`None`）；导出 SSOT `geminiSharedWindowQuotas`，后端汇总与调度遥测仅统计 Gemini 共享 5H/7D 窗口（隔离 `3p-weekly` 等第三方模型桶）并分别上报 `quota_util_5h_pct`/`quota_util_7d_pct`（模型级准入保持独立）；前端模型系列重置倒计时严格跟随瓶颈模型，行展开共享窗口明细过滤过期项并展示对应倒计时。
  - 避免健康账号被误判不可用或误入节点冷却：`src/lib/gemini/error-policy.mjs` 在保留 `#2934`（Google 429 固定 300s 冷却、503 5s 冷却）与 `#2985` 常量基础上，对代理错误（`gemini_proxy_error`/`gemini_proxy_unavailable`/代理边缘 403）、worker（非 `slot_busy`）及瞬态 5xx/超时故障保持可重试并通过 `exemptFromNodeCooldown -> retry_after_sec: 0` 免入 `kin-scheduler` 30s–600s 节点冷却阶梯（明确上游账号错误 `permanent_ban`/`auth_error` 仍正常拦截）；`src/lib/gemini/scheduler.mjs` 与 `src/lib/gemini/routes.mjs` 将 `reconcileGeminiAccountCheck` 收窄为明确上游账号阻断，并在融合 `unrestAfterHealthyCheck` 的同时允许 `syncAccountQuotaState` 对 `partial` 与瞬态 `error` 不踢出调度池。
  - 面板账号状态归并与降级展示：`web/src/lib/gemini-account-status.ts`、`web/src/features/vm/vm-list-table.tsx`、`web/src/features/vm/vm-row-detail.tsx` 等移除 `host_verified` 单独分组，已完成推理的 Gemini 账号直接归入 `pool`（在池/可用），可重试代理/超时失败不误标 `host_failed`；全部槽位（Claude / Codex / Gemini）主行收敛为开关、简洁主态与优先级，详细状态文本归入悬停/次要信息（`SEC`），并在行展开明细区顶部统一展示账号状态条。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#2657 GitHub Actions CI（`changes` / `ci` run `47615108581` / `Devin Review`）全部绿灯；合并前在合入 `origin/dev`（`88af903f9`）的分支 head `5e9af12f5` 实跑 `py_compile`、`gemini-host-license-align.py`、全仓 `node --check`、`npm run test:ci`（13/13）、3 份核心 Gemini 单测（90/90）、`pnpm -C web test:ci`（9 文件 112/112）、7 份前端关联单测（193/193）、ESLint、`tsc -b && vite build` 及手破验证（`error-policy.mjs` 豁免、`scheduler.mjs` `partial` 放宽、3P 隔离、零纪元、`completed -> 可用` 与 `SchedCell` `SEC` 均真实 FAIL → 恢复后 PASS，`#issuecomment-7452591577`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 Node 单测、全量 E2E、ARM64 及线上 `ph24` 生产机实测。

## 1.5.129 — 2026-12-06 · 官方 Claude Code 校验兼容本地命令恢复会话与 `SubagentHandback` 工具名（#2714，接管 #2678）

这一版只含 1 个功能修复合并（#2714，接管社区 PR #2678，作者 `@yongjun925`）。#3009 是 `main`（`v1.5.128`）同步回 `dev` 的 0 文件合并，不算功能。

- 修复 Claude Code 恢复会话与本地命令前置记录触发 `fp3` 误判 403，并补齐 `SubagentHandback` 官方工具名（#2714，接管 #2678，作者 `@yongjun925`）：
  - Node（`src/lib/identity/official-cc-verifier.mjs`）与 Go（`protofront/internal/detect/official_cc.go`）同步新增 `firstUserTextAfterLocalCommands` 候选提取，并在既有 `candidateFirstUserTexts` / `firstUserCandidateTexts` 顺序之后追加，仅跳过首轮 `user` 消息中完整的前导本地命令块（`<command-name>` / `<command-message>` / `<command-args>` 及紧随其后的 `<local-command-stdout>`，严格要求已见有效命令记录、拒绝嵌套/畸形标签、不越过后续非 `user` 轮次或 `tool_result`），解决 Claude Code 2.1.330+ 执行 `/resume`、`/model`、`/compact`、`/clear` 等本地命令后正文 `fp3` 误报 403 问题。
  - Node `OFFICIAL_CLAUDE_CODE_TOOL_NAMES` 与 Go `officialClaudeCodeToolNames` 同步补充 `SubagentHandback`（用于 `isOfficialClaudeToolName` / `IsOfficialClaudeTool` 与非透传路径 `wireToolName` 保留工具名），保持 `#2975` 的 3 核心工具（`Bash`/`Read`/`Edit`）下限策略与 `#2831` 计费版本漂移摘要隔离逻辑不变。
  - 新增跨语言共享夹具 `test/fixtures/official-cc-compatibility.json`（45 组本地命令边界与反例）并更新 `protofront/internal/detect/official_cc_compatibility_test.go`、`test/unit/strict-official-cc-verifier.test.mjs` 与 `test/unit/agent-summary-routing.test.mjs` 对齐 3 核心工具基线。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#2714 GitHub Actions CI（`changes` / `ci` / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`85ac4c627`）的独立工作树实跑 `node --check`、`biome format`、`check-gofmt`、`npm run test:ci`（13/13）、16 份强关联隔离单测、4 份核心身份/摘要单测（228/228）、Go `protofront` `-race`、实编 `bin/kin-proto-front` UDS `proto-front-sidecar.test.mjs`（3/3）及 Node/Go 6/6 单点手破验证（均真实 FAIL → 原样恢复 → PASS，`#issuecomment-7452512609`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 unit、全量 E2E、Web/Rust/worker/ARM64 及线上 `ph24` 真实 Claude Code 2.1.330+ 恢复会话抓包实测。

## 1.5.128 — 2026-12-06 · 修复 Gemini `strict_pure` 绕过 `contents` WAF 净化及 4 协议前导注入/可观测性缺口（#3006）

这一版只含 1 个紧急修复合并（#3006）。

- 修复 Gemini `strict_pure` 绕过 `contents` WAF 净化及全 4 协议前导注入/可观测性缺口（#3006）：
  - 解耦 `strict_pure` 与官方 `agy` CLI 透传 `agy_cli_strip`：`src/lib/gemini/prompt-normalizer.mjs` 中 `stripInboundSystem` 仅负责剥离顶层与中途 `system`/`developer` 块，新增 `skipContentsSystemWaf` 仅在 `agy_cli_strip` 时跳过 `contents` 的 System 轨 WAF 净化；`strict_pure` / `keyword_replace` / `default` 在全部 4 协议（`gemini` / `anthropic` / `openai-chat` / `openai-responses`）透传与 IR 回落均完整执行 Header / System / Anchored / Pipeline Markers / Custom Rules / Data URL / Tools WAF 净化，同时保持 `hadInboundSystem` 普通用户正文保护及 Google API Key 直连通道（`target: 'gemini'`）零官方身份文案注入。
  - 修复混合前导轮漏洗：前导用户轮同时包含 `<system-reminder>` 与 `<identity*>` / `<system-note>` 时，先跑 `normalizeAnchoredRegions` 再跑 `normalizeContentPartText`，保留外部用户正文。
  - 补齐非 Gemini 三协议前导注入边界与内联工具透传：新增 `resolveWireLeadingInjectionBoundary`（严格锁定在 `turns.slice(0, firstModelIdx)` 维持 KV Cache 前缀稳定）接入 `anthropic` / `openai-chat` / `openai-responses`，并为 Anthropic 内联 `tool_addition` 补传 `wafConfig` / `toolCustomRules`。
  - 修复 WAF 可观测性：`src/lib/gemini/waf-prompt-sanitizer.mjs` 独立统计 `contentsWafChanged`，`mergeWafScopes` 不再被 `contents_envelope` 吞掉 `contents_waf`，完整传播 `waf_*` 规则至 `hop_meta.prompt_normalization`。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#3006 GitHub Actions CI（`changes` 12s / `ci` 1m47s / `Devin Review`）全部绿灯；合并前在基于最新 `origin/dev`（`bcdda86c7`）的独立工作树经 Docker Node `v22.23.5` 实跑全仓 `node --check`、`biome check` 4/4、`npm run test:ci`（13/13）、12 个核心 Gemini/协议/路由单测（540/540）、44 个关联单测（859/859）、`gemini-host-resident.py`（ALL PASS）及 9/9 单规则手破验证（`M1`–`M9` 均真实 FAIL → SHA-256 原样恢复 → PASS，`#issuecomment-7452013683`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量校验通过；未运行全量 555 文件 unit、全量 E2E、Web/Go/Rust/ARM64 及线上生产实机流量验证。

## 1.5.127 — 2026-12-06 · 浏览器 OAuth 授权链接补齐 org:create_api_key scope（#2911）

这一版只含 1 个功能合并（#2911）。

- 浏览器 OAuth 授权链接补齐 `org:create_api_key` scope（#2911，经维护者确认 §1.3 授权范围扩展后合入）：在 `src/lib/oauth/oauth-contract.mjs` 新增 6 项 `BROWSER_OAUTH_SCOPE`（`org:create_api_key` + `FULL_OAUTH_SCOPE`），同步至 `src/lib/oauth/oauth-auth-url.mjs`（`cai` / `setup_token` 通用浏览器授权链接）、`src/lib/oauth/cookie-auth.mjs`（`buildSetupTokenAuthorizeURL`）、`docs/OAUTH.md` 与 4 份既有单测（`claude-auth-login.test.mjs`、`oauth-auth-url.test.mjs`、`oauth-binary.test.mjs`、`session-oauth-seam.test.mjs`），与官方 CLI `ALL_OAUTH_SCOPES` 对齐；Cookie 内部接口（`POST /v1/oauth/{org}/authorize`）保持 5 项 `FULL_OAUTH_SCOPE`（上游内部接口不支持 `org:create_api_key`），官方 1 年期 `claude setup-token` 保持 `user:inference` 不变。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.3` `payload-2026.12.06-crag-6.0.3` 与 `crag-debian13 1.1.0`）。
- 验证：#2911 GitHub Actions CI（`changes` / `ci` / `Devin Review`）全部绿灯；合并前在基于 `origin/dev`（`866ab0c65`）的独立 WSL 工作树复跑 7 份 OAuth/账号关联单测（含真 `bin/kin-oauth-auth` 的 `oauth-binary.test.mjs`）、`panel-api.e2e.test.mjs` 3 条 OAuth 链路与 `npm run test:ci`（13/13）全部通过，同 head（`ad55175fb`）已完成 `BROWSER_OAUTH_SCOPE` 手破验证（`#issuecomment-7451016788`）；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行全量 555 文件 unit、全量 E2E、ARM64 及线上 `ph24` 真实浏览器 OAuth 登录换票。

## 1.5.126 — 2026-12-06 · 钉选 CRAG V6 6.0.3、账号生命周期与终态死号 1h 自动关槽、Gemini WAF 429 面板配置与遥测可观测及 SQLite/运维多项修复（#2940、#2948、#2979、#2984、#2985、#2986、#2995、#2996、#2998、#2999、#3000、#3001）

这一版含 12 个功能/修复/载荷合并（#2940、#2948、#2979、#2984、#2985、#2986、#2995、#2996、#2998、#2999、#3000、#3001）。#2992 是 `main`（`v1.5.125`）同步回 `dev` 的 0 文件合并，不算功能。

- 钉选 CRAG V6 `6.0.3` 签名载荷（#3000）：`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 将默认推荐内核从 `6.0.1`（经 #2996 推进至 `6.0.2`）最终升级钉选至 `payload-2026.12.06-crag-6.0.3`（零轮换密钥不变：`issuer_public_key_id=9dbb4bc2…`、`payload_key_id=835451e2…`；`crag-v2 --version` 为 `6.0.3-native-v4`、`readelf -V <= GLIBC_2.34`、`manifest.json` 含 `kernel_generation: 6` 与完整 V6 能力集），并在目录保留 `payload-2026.12.05-crag-6.0.2` 供面板或 `deploy/payload.json` 随时回退。
  - 已知未验证与回滚说明（`code-standards.md` §2 #12 披露）：本次发版前仅完成单归档二进制实跑、实时拉取验签、`verifyCragV2Tree()` 校验及上游 `dofastted/crag#71` 本地 `cli-replay` V6 E2E（13/13），**未在 Docker 槽、KVM 客机、custom-os 客机及 `ph24` 生产机执行实机滚动复跑**；且上游内核源码 PR `dofastted/crag#70`（`6.0.2`）与 `dofastted/crag#71`（`6.0.3`，`linux` CI 绿灯）尚未合入 `dofastted/crag` `origin/main`。如需回滚，可在面板内核目录直接切回已保留的 `payload-2026.12.05-crag-6.0.2` 或将 `deploy/payload.json` 回退钉选至 `payload-2026.12.05-crag-6.0.2`。
- 账号生命周期历史、总览页面与终态死号 1 小时自动关槽（#2998）：
  - 数据库新增成对 additive 迁移 SQLite `084_credential_lifecycle_events_and_meta.sql` 与 PostgreSQL 18 `025_credential_lifecycle_events_and_meta.sql`（`credential_lifecycles` 增 `owner_user_id`/`load_source`/`end_detail`/`actor` 列与索引，新建 `credential_lifecycle_events` 事件流水表），同步 `migrate-sqlite-to-pg.mjs`、`seed-mock-sqlite.mjs` 与通知统计 `TODAY_REVOKED_SQL`（计入 `banned`）。
  - 增强 `GET /api/panel/credentials/lifecycles`（SQL 层按 `owner_user_id` 隔离，移除 1000 条截断并返回汇总），新增 `GET /api/panel/credentials/lifecycles/events` 与 `POST /api/panel/{vms,gemini/environments}/:id/auto-stop/cancel`（`panel-acl.mjs` 放行 `admin` 与 `user` 本人归属槽位，拒绝 `super` 取消 POST 返回 403）；前端新增 `/lifecycles` 总览/台账/流水页面与 `auto-stop-badge.tsx` 倒计时及取消操作。
  - 新增 `src/lib/vm/dead-slot-reaper.mjs`，按 A2 终态白名单（显式排除 429/502/`VALIDATION_REQUIRED`/`account_verification`/`location_unsupported`，OpenAI `invalid_grant` 不映射为 `oauth_revoked`）执行 leader-only 延迟关槽（默认 `routing.json` `dead_slot_reap: { enabled: true, delay_sec: 3600, scan_interval_sec: 30 }`，支持热更新、倒计时不续命、取消防重排与 watchdog `hold→drain→stop→reset→release`），并在 `codex-kernel-supervisor.mjs` 与 `server.mjs` 启动阶段过滤 `HARD_DOWN` 防止复活已关机 Codex 槽。
- Gemini WAF 429 净化器面板展示、自定义规则与 Dry-Run 预览（#2999）：后端随 `GET /api/panel/routing` 顶层导出只读内置目录 `data.gemini_waf_catalog`，新增 `routing.gemini.waf_sanitizer` 细粒度开关与 O(N) 无回溯行级通配符 `custom_rules`（仅改 `waf_sanitizer` 保存时在 Node 热生效且不重启 `gemini-host`；直连通道保持空回调零官方身份注入），新增只读预览端点 `POST /api/panel/gemini/waf-sanitizer/preview`；前端「系统提示词 → Google」栏接入 `GoogleWafSanitizerPanel`（目录展示、开关、规则编辑器、快捷模板与 Dry-Run 抽屉）。
- CRAG 6.0.2+ 实时遥测可观测性（#2996）：后端经 `kernel.sock` + `x-kin-internal-token` 直连读取 CRAG `GET /internal/v1/telemetry/log` 与 `/internal/health` 中的实时 `health.telemetry`（旧内核 404/停机时优雅回退），前端透显 `audit_write_error`、`pending_events`、`opted_out` 策略冲突与陈旧告警，解决 custom-erofs 只读审计路径下遥测状态难观测问题。
- `/system` 提示词样本对齐 2.1.321 与开关端到端接线（#2979）：`GET /api/panel/persona/preview-vars?timezone=&model=` 按模型返回真实 `2.1.321` 样本与 `prompt_shape`（Lean 5.5/5.x vs Full 4.x），接入 `isPresetPrimaryEnvEnabled()` 使主环境块开关透传至 `PromptSpec.sections.environment.enabled`，`model_env_extra_presets` 未覆盖时回落官方模型句，前端常驻 2.1.321 模型切换器并修正 4.x 预览卡片摘要。
- SQLite `request-log` 保留期清理移出主线程（#2984，修 #2981）：新增一次性可写 worker（`src/lib/db/sqlite-cleanup-worker.mjs`）由 `sqlite-pool.mjs` 调度执行日志保留期清理，并将 `wal_checkpoint` 从 `TRUNCATE` 调整为 `PASSIVE`（说明：当主线程写入与 worker 清理持写锁时间重叠时，主线程写入仍会同步等待至锁释放，非重叠时段不再阻塞事件循环，后续可进一步分批缩短单次持锁时长）。
- Gemini 故障转移、宿主维护漂移告警与设置面板修复：
  - 预提交首包超时不再同号重试并解绑粘滞（#2985，修 #2877）：CRAGGemini 遇到输出提交前 `first_byte_timeout` 时禁用 `retrySameAccount`，并在非管理员固定节点路径解绑 sticky 会话，避免 90s 超时翻倍为 180s 或持续粘滞故障号。
  - 宿主机维护组件版本漂移告警（#2948，作者 `@Niutopia`，修 #2925）：`scripts/gemini-maintenance.py` 与 `src/lib/gemini/maintenance.mjs` 上报并检测旧版或未带版本的宿主机维护组件 `bundle-v*`，发出 `gemini_host_bundle_outdated` 告警并在面板安装栏提供可复制的 `prepare-gemini` 升级命令指引。
  - Gemini 设置面板默认值与滑块上限对齐（#2940，作者 `@Niutopia`，修 #2906、#2913）：对齐 `GEMINI_DEFAULTS` 与滑块上限/预设，防止超出上限的配置值被静默截断，切换协议开关时保留既有协议模式并直观展示自定义 SHM 徽标。
- 健康探测 SSE 终止行、部署升级备份与调度状态表修复：
  - 健康探测 SSE 补齐结尾空行（#2995，修 #2994）：`src/lib/admin/health-probe.mjs` 中 `formatHealthSse` 在 `openai.chat`/`openai.completions`/`openai.responses`/`anthropic.messages` 四个协议分支统一补齐 `\n\n` 事件终止空行。
  - `deploy/install.sh` 升级备份与 override 支持（#2986，修 #2894）：升级覆盖 `docker-compose.yml` 前逐字节比对并在有本地改动时备份为 `.bak`、预建 `store/` 目录，并在 `prepare_arch_env` 末尾将存在的 `docker-compose.override.yml` 纳入 `COMPOSE_FILE`。
  - 调度状态原因码表补登（#3001）：在 `src/lib/pool/schedule-state.mjs` 的 `STATELESS` 列表登记 `principal_identity_drift`，修复自 `v1.5.115` 起 `test/unit/schedule-state.test.mjs` 基线漏登问题。
- 载荷与数据库：新增双库 additive 迁移（SQLite `084` / PostgreSQL 18 `025`）；`deploy/payload.json` 钉选 CRAG `payload-2026.12.06-crag-6.0.3`（零轮换密钥，其余载荷与 `crag-debian13 1.1.0` 不变）。
- 验证：本版 12 个合并 PR 的 GitHub Actions CI（含 #2984/#2998 的 `pg-redis-integration`）全部绿灯，各 PR 合并前均在最新 `origin/dev` 独立工作树完成对应语言门禁、关联单测与手破验证；发版分支已执行 `node scripts/fetch-payload.mjs --dest <tmp> --skip-os` 实时拉取与 `--check` 全量 24 文件校验通过；未运行项见各 PR 验收记录及上方 CRAG 6.0.3 §2 #12 披露（未在真实 Docker/KVM/custom-os 槽或 `ph24` 生产环境执行本版端到端实机复跑）。

## 1.5.125 — 2026-12-06 · Gemini 独立 WAF 429 提示词清洗器与直连通道隔离、封禁 Gemini 号分组修正及官方 CC 校验测试加固（#2982、#2988、#2989）

这一版含 3 个功能/修复/测试合并（#2982、#2988、#2989）。#2983 是 `main`（`v1.5.124`）同步回 `dev` 的 0 文件合并，不算功能。

- Gemini 独立 WAF 429 提示词清洗器与直连通道隔离（#2989）：新增独立纯函数模块 `src/lib/gemini/waf-prompt-sanitizer.mjs`（写时复制、严格幂等、零硬编码 Antigravity 官方身份文案，身份/厂牌/去重回调默认安全 no-op），实现三轨分治（Header / System / Anchored）、KV Cache `firstModelTurn` 前缀边界保护、`[undefined]` 深度清理与独立 billing part 预剔除、`# Harness` CTF 政策剥离（`harness_only` 保留中间节）、Pi `codemode` 双 20k 预算隔离、归属限定竞品厂牌归一、`<environment*>` 排除护栏、签名思考块逐字节保护与 `thought === true` 置顶、ReDoS 线性正则与内联 data URL 提取/折叠原语；更新 `src/lib/gemini/prompt-normalizer.mjs` 将既有规则收口到 WAF SSOT，Google API Key 直连通道（`target !== 'antigravity'`）严格传空回调（零 Antigravity 官方身份泄漏、不注入 `system_prompt_mode`），CRAGGemini 托管通道覆盖 `gemini` / `anthropic` / `openai-chat` / `openai-responses` 四协议内联 base64 data URL 原生图片提升与非可附着位置折叠，并修复前导空轮次 `firstUserTurnIdx` 幂等问题；回归用例并入既有单测文件 `gemini-prompt-normalizer.test.mjs` 与 `gemini-foundation.test.mjs`（零新建测试文件）。
- 封禁 Gemini 号面板分组修正（#2988，接管外部 PR #2980，作者 panjinhe）：修改 `web/src/features/vm/gemini-slot.ts` 与 `web/src/lib/gemini-account-status.ts`，使已授权且带有持久化 `unschedulable.reason` 标记的 Gemini 账号优先归入「不可调度」而非落进「关闭调用」，与后端 Claude 槽 `resolveSlotState` 语义对齐；仅影响面板分组展示，不影响调度逻辑；同步在既有 `gemini-account-status.test.ts` 补齐 `auth === 'authorized'` 与 `reason` 非空两条守卫的反例测试（注：含瞬时系统标记且手动关闭的账号在标记 5–10 分钟过期前也会归入「不可调度」，过期后回到「关闭调用」）。
- 官方 CC 3 核心工具校验测试加固（#2982）：生产代码零改动，在既有 `strict-official-cc-verifier.test.mjs` 与 `protofront/internal/detect/detect_test.go` 补齐 #2975 留下的 3 条经中转路径（Tier 3a `cli`、`claude-desktop-3p`、Tier 3b 多块）与单缺任一核心工具（`Bash`/`Read`/`Edit`）的 Node/Go 双侧反例，24 项手破变异拦下 21 项（余 3 项为等价变异）。
- 载荷与数据库：本版无新增数据库迁移，无宿主二进制或 `deploy/payload.json` 变更（继续钉选 CRAG V6 `6.0.1` `payload-2026.12.05-crag-6.0.1`）。
- 验证：#2982、#2988、#2989 的 GitHub CI 均绿灯；#2989 在独立工作树实跑 Node 22 `test:ci`（13/13）、48 个关联单测（1,104/1,104）、`gemini-host-resident.py`、10 项单规则手破验证，以及真实上游 43/43 + 直连 CLI 10/10 回放（0 次 429/502）；#2988 实跑前端 5 个关联测试文件（105/105）、`web test:ci`（9 文件 112/112）、`tsc -b`、`vite build` 及 8/8 变异手破；#2982 实跑 Node/Go 4 路径一致性矩阵与 `go test`/`go vet` 均通过。

## 1.5.124 — 2026-12-06 · 官方 CC 验证器精简为 3 核心工具下限、钉选 CRAG V6 6.0.1 及 Gemini/调度器修复（#2969、#2972、#2973、#2974、#2975）

这一版含 5 个功能/载荷/测试合并（#2969、#2972、#2973、#2974、#2975）。#2970 是 `main`（`v1.5.123`）同步回 `dev` 的 0 文件合并，不算功能。

- 官方 CC 工具校验精简（#2975）：Node（`official-cc-verifier.mjs`）与 Go（`protofront/internal/detect/official_cc.go`）移除 Gate 0 的 65 工具逐项白名单拦截，改为在非辅助请求的 Tier 1 / Tier 3a / Tier 3b 强制校验同时包含 3 个核心内置工具（`Bash`、`Read`、`Edit`，精确大小写且 `type` 为空或 `custom`），缺少返回 `missing_standard_tools`，额外工具不拦截；官方辅助请求（`count_tokens`、`quota` 探测、`WebFetch`/`WebSearch` 旁路、标题/摘要/compaction/subagent 子调用、`security_monitor`、中转 0-tool warmup）豁免下限；其余头校验、计费头、`user_id`、克隆检测与外来 `system` 防线保持不变；同步移除 `agent-summary.mjs` 中已失效的 `non_official_tool:SubagentHandback` 特判并保留 `billing_version_mismatch` 隔离。
- 钉选 CRAG V6 `6.0.1`（#2974）：`deploy/payload.json` 与 `kernel-catalog.mjs` 升级推荐内核至 `payload-2026.12.05-crag-6.0.1`（修复 V6 `set_model` 探测校验与 4.x 完整提示词采样，保留历史版本供面板回退）。
- Gemini 宿主 503 阶段诊断保留（#2973，接管外部 PR #2939，作者 Niutopia，修 #2912）：非 `authorize` 宿主操作保留白名单 `stage` 与安全失败原因分类（`timeout`/`exit_code`/`os_error`/`failed`），面板 `/usage` 按阶段返回明确诊断文案。
- Gemini `ultra` 推理档位映射（#2972，接管外部 PR #2947，作者 tianbocheng）：将 Gemini 链路中的 `ultra` 推理档位统一归并为 `xhigh`，与 Codex 侧语义保持一致。
- 调度器测试加固（#2969）：补齐 #2964 中 `#buildBootstrapPayload()` 的 `onCommitted` 钩子与真实 `kin-scheduler` 启动后 `configVersion === 1` 断言。
- 验证：#2969、#2972、#2973、#2974、#2975 的 GitHub CI 均绿灯；#2975 在最新 `origin/dev` 独立工作树实跑 `test:ci`（13/13）、14 个关联 Node 单测文件、Go `protofront` `-race`、实编 `bin/kin-proto-front` UDS sidecar 联测及 Node/Go 双侧手破验证均通过。

## 1.5.123 — 2026-12-05 · 内置官方提示词对齐 Claude Code 2.1.321、修复调度器 configVersion 503 根因并钉选 CRAG V6 6.0.0（#2964、#2966）

这一版含 2 个功能/载荷合并（#2964、#2966）。#2965 是 `main`（`v1.5.122`）同步回 `dev` 的 0 文件合并，不算功能。

- 对齐官方提示词（#2964）：由真实 `claude-code-2.1.321` 二进制抓包生成唯一真值 `official-cc-system-2.1.321.json` 并移除旧影子文件 `official-cc-system-2.1.303.json`；修正 `officialPromptShape()` 将 `claude-sonnet-5-5` / `claude-haiku-5-5` 归入 `lean`，补齐 6 个 Claude 5 lean 模型增量与 4.x 新长版（14,206 字符），并同步更新 `crs-persona`、`official-cc-verifier`、`crs-persona-usage`、`jev-intercept`、`outbound-shape`。
- 修复调度器 503 根因（#2964）：`scheduler-runtime.mjs` 的 `syncConfigNow()` 与 `#buildBootstrapPayload()` 改为在 Rust sidecar 确认返回后再提交 `#configVersion`，并在 sidecar 返回 `applied=false` 版本漂移时自动追平重试，消除异步加载或 IPC 失败后长期触发 `HTTP 503: timed out waiting for config_version >= N` 的隐患。
- 钉选 CRAG V6 `6.0.0`（#2966，关联 `dofastted/crag#67`）：`deploy/payload.json` 与 `kernel-catalog.mjs` 升级推荐内核至 `payload-2026.12.05-crag-6.0.0`（单 CC 进程 SHM 架构、按模型族真实 2.1.321 采样、版本封顶降级对齐与 KVM UserNS 沙箱 `PR_SET_DUMPABLE=1` 修复，密钥零轮换），保留 `5.0.8` 供面板一键回退。
- 验证：真机 `claude-code-2.1.321` 抓包 11/11 逐字节一致；406/406 关联单测与 #2964/#2966 GitHub CI 均绿灯；同一份 `6.0.0` 签名归档已在线上 `claudeify` 单台 Pro 槽位金丝雀验证（`official`/`official_full` 双模式 10/10 轮对话及 T2–T5 Prompt Cache 100% 命中）。

## 1.5.122 — 2026-12-05 · 官方 Claude Code 验证器识别 2.1.337+ 的三块会话标题旁路请求（#2961）

这一版只含 1 个合并（#2961，接管外部 PR #2954，作者 DoyoDia）。#2960 是 `main` 同步回 `dev` 的 0 文件合并，不算功能。

- 修复：Claude Code 2.1.337+ 生成会话标题时，发出的旁路请求系统提示是三块——计费头、官方身份句、新的标题提示（"You are naming a coding session so the user can pick it out of a long list of sessions."），0 个工具、不带 `claude-code` beta。之前验证器只认旧的两块（计费头加旧标题提示 "You write short session titles…"），这种三块请求被判为 `spoofed_cc`（原因 `missing_claude_code_beta`）；现在判为 `official_auxiliary`。Node 的 `official-cc-verifier.mjs` 与 Go 的 `protofront/internal/detect/official_cc.go` 同步修改。
- 仍然拒绝：带工具、块数多于三个、第二块不是官方身份、第三块不是标题提示。我补了后两条各自只违反一条规则的用例（Node 与 Go 各一份）；补之前，去掉这两个检查的变异在原有测试下全部存活。
- 验证：同一批请求分别喂给未修补的 `dev` 和合并后的树（Node 与 Go 各一遍）：cli-replay `testdata/wire` 里 6 个真实夹具（claude 2.1.321 的 Agent SDK 请求、codex、omp 四种协议）判定前后逐字相同；7 个标题旁路请求里只有"三块官方身份加新标题"由拒绝变放行。
- 已知边界：标题块只匹配前缀，后面接任意文本也会放行。旧的两块在 `dev` 上本来就是这样，新三块与它一致，这一版没有收紧；收紧要先有完整标题文本的线上依据。
- 已知未验证：没有真实 2.1.337+ 进程的抓包（夹具里没有），三块形状来自 PR 作者的描述；没有在 `ph24` 上验证。

## 1.5.121 — 2026-12-05 · 修复 Gemini 直连在显式 stream:false 时返回 400（#2951），并把一个独立测试文件并入同模块测试（#2953）

这一版含 2 个合并（#2951、#2953）。

- 修复（#2951，接管外部 PR #2932，作者 Niutopia）：请求路由到 CRAGGemini 直连时，`/v1/messages`、`/v1/chat/completions`、`/v1/responses` 只要请求体显式带 `"stream": false`，之前一律返回 400 `gemini_invalid_request: body.stream must be a boolean matching stream=true`（#2919）。现在只把显式 `false` 改写为 `true` 再送入内核，客户端仍收到完整 JSON；省略 `stream` 或 `stream: true` 的行为不变；`null` 等非布尔值仍原样交给内核拒绝。`docs/gemini-host.md` 补充了这三种协议显式或省略 `stream:false` 的行为说明。
- 验证：用真实 claude 2.1.321 / codex 0.173 / omp 18.18 的请求夹具经 cli-replay 回放，三种协议各 6 个请求；未修补版带显式 `stream:false` 时内核 18 个请求全部返回 400，修补后全部 200。
- 已知未验证：没有真实 CRAGGemini 内核，也没在 `ph24` 上复现；回放用的是按 #2919 契约写的假内核。
- 测试（#2953）：把 #2886 新建的独立测试文件 `gemini-ip-isolation-and-429-pause.test.mjs` 的 5 个用例并入同模块测试文件，用例总数不变（27 个），不改任何运行时代码。

## 1.5.120 — 2026-12-05 · 修复 Gemini 槽位因 429 暂停后池权限预检误报 403（#2950）

这一版只含 1 个合并（#2950，接管外部 PR #2933，作者 Niutopia）。

- 修复：Gemini 槽位因定向 429 额度耗尽进入 `quota_exhausted_paused` 后，池权限预检拿到的是已排除暂停槽位的运行时目录，把“暂时不可调度”误判成静态授权失败，返回 `403 pool_unavailable`（“分组池成员与密钥属主或模型白名单交集为空”），池内请求被连续阻断，直到探针恢复（#2918）。现在 `/v1/messages`（gemini 与 all 密钥）、`/v1/chat/completions`、`/v1/responses`、原生 Gemini 路由和 `/v1/messages/count_tokens` 的成员预检改用含暂停槽位的静态目录；暂停由调度器按运行时状态处理，测试里返回 `429`，被暂停的槽位不会被调度；`count_tokens` 继续返回本地估算。
- 不变：请求的模型不被池成员服务、或密钥只允许另一个环境时，仍按原样返回 `403 pool_unavailable`；`all` 路径沿用按密钥 `allowed_gemini_envs` 收窄的范围。没有配置键、数据库或载荷变化。
- 已知未验证：没有在真实 Gemini 宿主或 `ph24` 上复现 429 暂停场景，行为由单测和 GitHub CI 覆盖；e2e `auto-mode` 在本机缺 CLI ELF，未运行。

## 1.5.119 — 2026-12-05 · 修复本机 KVM 槽位开启 CRAG 遥测后无法上传（#2944）

这一版只含 1 个功能修复（#2944）。

- 修复本机 custom-OS KVM 槽保存开启遥测后，客体托管预设仍保留旧禁用项的问题。单槽更新、批量应用和升级刷新都会发布当前预设；运行中的客体确认收到对应文件后才应用 CRAG 遥测，停机槽在下次启动时应用预设。
- CRAG 载荷与遥测上传确认规则不变。修复覆盖已有槽位的预设发布，真实 Anthropic 上传须在目标环境另外核验。

## 1.5.118 — 2026-12-05 · Google 账号入站系统提示词模式（纯净化 / 关键词替换）与 `agy` CLI 自动剥离（#2941）

这一版只含 1 个合并（#2941）。

- **新增 Google 账号入站 system prompt 策略模式与 `agy` CLI 自动剥离（#2941）**：
  - **新增策略模块**：新增 `src/lib/gemini/inbound-system-policy.mjs`，支持 `compatibility.craggemini_inbound_system_mode`（`default` / `strict_pure` / `keyword_replace`）与 `compatibility.craggemini_system_prompt_rules`（最多 64 条 literal/regex remove/replace 规则，复用静态 ReDoS 分析器并限制 `node:vm` 超时与字节预算），并新增 `isAgyCliRequest` 在 Google 账号路径下自动识别并剥离 `agy` CLI 入站 system prompt。
  - **协议接入与隔离**：在 `canonicalizeInboundForAntigravity`（Anthropic / OpenAI Chat / OpenAI Responses / Gemini 四协议）与 `normalizeGeminiOutboundPrompt` 中仅对 `target === 'antigravity'` 生效，完全不影响 Gemini API Key（`target !== 'antigravity'`）及其他平台；保留 `hadInboundSystem` 守卫避免剥离后误改写首条 user 消息，且绝不污染 user/assistant/tool 内容。
  - **面板与校验**：`panel-api.mjs` 补齐配置校验，`web/src/features/system/` 补齐设置面板模式切换、规则编辑器与实时预览。

## 1.5.117 — 2026-12-05 · Google 429 打破粘性立即切流并执行固定 5 分钟冷却（不断连）（#2934）

这一版只含 1 个合并（#2934）。

- **修复 Google 429 触发账号断连暂停、冷却期被 `probeOne`/健康检查击穿及切流粘性残留的问题（#2934）**：
  - **根因**：命中 Google 定向 429 时，`src/lib/gemini/scheduler.mjs` 原调用 `slotPrefs.markUnschedulable(..., 'quota_exhausted_paused')` 暂停 30 分钟以上，导致账号表现为断连且未识别 `Provider requested <N>ms wait`、`retry-after-ms=<N>` 与重复 429 文案；普通 429 冷却仅 60s；Rust `scheduler/crates/scheduler-core/src/admission.rs` 对冷却中 Gemini 节点仍放行 `probeOne`；例行健康检查 `unrestAfterHealthyCheck` 在账号返回 `state: 'ok'` 时提前清零未到期 429 冷却；Rust `engine.rs::switch()` 在 pre-commit 节点故障无备选节点时未解绑旧 `session_sticks`；`scheduler-runtime.mjs` 单组额度耗尽无备选时仍发 `switchLease(quota_exhausted)`。
  - **修复**：`direct-client.mjs` 与 `error-policy.mjs` 补全 429 文案识别，将所有业务 Google 429 统一为固定 5 分钟（300s）节点冷却（`pauseScheduling: false`、不断连、打破会话粘性、重置入站特征），`slot-prefs.mjs` 遗留兜底 TTL 对齐 5 分钟；Rust `admission.rs` 禁止 `NodeType::GeminiEnv` 在 `quota_exhausted` 冷却期被 `probeOne` 选中；`scheduler.mjs::unrestAfterHealthyCheck` 读权威 live node 状态跳过未到期 429 冷却；`clearSessionStickiness` 按当前请求池集合（带 `recordReset: false`）精准解绑，不误伤其他池同 `session_id`；Rust `engine.rs::switch()` 同步解绑 pre-commit 节点故障的 `session_sticks`；`scheduler-runtime.mjs` 无备选节点时直接 `releaseLease('aborted')`；全部回归并入既有测试文件（0 新增测试文件）。
  - **验证**：head `23614034e` 合入 `origin/dev`（`0f60987b3`），GitHub Actions `ci`（Node 22）与 `Devin Review` 通过；本地 `node --check`、`biome check`（9 文件）、Rust `1.86.0` `cargo fmt --check` + `cargo clippy -- -D warnings` + `cargo test --workspace --locked`（161/161）、新编 `kin-scheduler` 集成测试 `gemini-quota-runtime-integration.test.mjs` + `scheduler-m3-runtime.test.mjs`（37/37）及 Gemini 相关单测均通过；改回 60s 冷却与绕过 `unrestAfterHealthyCheck` 保护两处手破均真实失败、恢复后通过。
  - **未验证**：未跑全量 Node 单测与 `web/` 前端构建测试（未改动 `web/`），未在 `ph24` 生产机实机部署。
- 部署说明：含控制面 Node 与 Rust `kin-scheduler` 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.116 — 2026-12-05 · 识别 Claude Code 与 Desktop 会话标题 side-call 模板（#2930）

这一版只含 1 个合并（#2930）。

- **修复 Claude Code CLI 与 Claude Desktop / Agent SDK 会话标题 side-call 无法匹配 `isSessionSideCall` 导致在长主轮期间排队的问题（#2930，@Niutopia）**：
  - **根因**：`src/lib/pool/sticky-router.mjs` 的 `isSessionSideCall()` 原限制单轮用户文本不超过 `SIDE_CALL_MAX_CHARS = 120` 且要求 `system` 含 `You are Claude Code` 横幅；现代官方 CLI（`<session>...</session>` + `CLI_SESSION_TITLE_SYSTEM`）与 Desktop / Agent SDK（`<description>...</description>` + `SESSION_TITLE_SYSTEM`）标题模板超过 120 字符或使用专用标题系统提示词，导致标题请求被排入 `SessionGate` FIFO 队列。
  - **修复**：新增 `isRecognizedSessionTitleSideCall()`，仅在单轮、无工具、纯文本前提下精确匹配上述 3 种官方标题模板（拒绝篡改包装、嵌套闭合标签、额外顶层提示字段或携带工具的请求），保留普通短 side-call 的 120 字符上限不变；回归用例并入既有 `test/unit/sticky-router.test.mjs`（0 新增测试文件）。
  - **验证**：head `7e28ccbac` 合入 `origin/dev`（`645a9321f`），GitHub Actions `ci`（Node 22）通过；本地 `node --check`、`biome check`、`test/unit/sticky-router.test.mjs`（54/54）与 `test/unit/api-backend.test.mjs` 通过；回退主分支与移除嵌套 `</session>` 检查两处手破均真实失败、恢复后通过。
  - **未验证**：未在真实 Claude Code / Desktop 实机与 `ph24` 流量回放，未跑全量 Node 单测及 `web/`/Go/Rust 测试；顶层额外字段守卫尚缺单独反例。
- 部署说明：仅控制面 Node 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.115 — 2026-12-05 · 修复 CRAG 换号后主账号漂移导致持续 409 的问题（#2927）

这一版只含 1 个合并（#2927）。

- **修复 CRAG V5.1 槽位换号后主账号漂移（`409 principal_identity_drift`）未自动重载与误透传 409 的问题（#2927）**：
  - **根因**：CRAG V5.1 `PrincipalController` 将单个进程永久锁定到首个加载的 `account_uuid`，换号后未重启内核会导致所有请求返回 `409 principal_identity_drift`。此前 `src/lib/oauth/import-commit.mjs` 在 `fromNativeLogin` 路径或无 `machine_profile`/配置变更时跳过 `slot/reset` 与内核重启；`src/lib/pool/upstream-error-policy.mjs` 与 `src/lib/scheduler/scheduler-runtime.mjs` 将 409 归类为请求级 `client4xx` 直接停止并透传 409；`src/lib/transport/kernel-watchdog.mjs` 巡检未核对活内核 `principal_account_uuid` 与 `vm.json` 是否一致。
  - **修复**：`src/lib/oauth/import-commit.mjs` 在换号（含 `fromNativeLogin`）或探测到活内核主账号漂移时统一执行 `slot/reset` 并立即/空闲重启内核（首次原生登录无换号场景保持零额外探测）；`src/lib/pool/upstream-error-policy.mjs` 与 `src/lib/scheduler/scheduler-runtime.mjs` 将未提交的 `409 principal_identity_drift` 归类为 `scope: 'worker'`、`action: 'continue'`（`cooldownUntil: null`、`circuit: true`）与 `server5xx` 错误类，节点级切槽且不触发账号级冷却；`src/lib/pool/failover-runner.mjs` 命中漂移时异步触发 `requestKernelReloadWhenIdle`；`src/lib/transport/kernel-watchdog.mjs` 新增 `rustKernelPrincipalDrifted` 检测并按重启预算对空闲漂移槽执行 `force: true` 重载；4 组回归单测并入既有测试文件（0 新增测试文件）。
  - **验证**：head `f83236a31` 合入 `origin/dev`（`dcd11aca2`），GitHub Actions `ci` 通过（run `47476095286`）；本地 `npx biome check`、`node --check`、140/140 定向单测、`failover-runner` 双槽共享账号漂移切槽用例与 `test:ci` 13/13 通过；生产机 `ph24` 热修复与 `vm-34` 热重载实测 7/7 CRAG 槽位主账号一致且 `drift_rejections = 0`。
  - **未验证**：未跑全量 556 个 Node 单测与 `web/` / Go / Rust 测试（未触碰前端、Go 与 Rust 代码）。
- 部署说明：仅控制面 Node 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.114 — 2026-12-05 · Gemini 虚拟电脑身份缺失时 fail-closed、旧环境补建保留系统文件并对齐 AFO 集成（#2909）

这一版只含 1 个合并（#2909）。

- **修复 Gemini 虚拟电脑身份缺失静默放行、旧环境补建丢失 DMI/邮箱并对齐 AFO 集成接口（#2909）**：
  - **根因**：真实宿主模式下 `src/lib/gemini/routes.mjs` 在缺少 `bin/kin-computer` 时静默跳过 `computer_profile` 构建，换代理未对缺失 `computer_profile` 的旧环境补建或拦截；`scripts/gemini-host.py` 在 `preserve_device=True` 补建旧环境时后置判断已有 profile 导致误剥离 `dmi`/`hardware` 系统文件，且 `bind_proxy` 先移除 `account` 导致 `principal_email` 丢失；AFO 集成路由与 Mock 缺少 `fingerprint/reset` 与 `computer_profile` / 遥测字段同步。
  - **修复**：`src/lib/gemini/routes.mjs` 在真实宿主创建、导入与旧环境换代理路径 fail-closed（`503 gemini_computer_unavailable` / `gemini_computer_create_failed`，宿主未落盘 `computer_profile` 时自动回滚删除并清理目录），并在代理缺少时区/国家时自动 `detectGeo`；`scripts/gemini-host.py` 提前记录 `had_existing_profile` 并回填 `prev_account` 邮箱，`src/lib/identity/unified-identity.mjs` 兼容读取 `email`；`src/lib/afo/integration-ext.mjs` 开放 `POST /gemini/environments/:id/fingerprint/reset`（`vms:write`）与 `PATCH` 身份/遥测字段，`src/lib/afo/gemini-mock.mjs` 补齐同构 `computer_profile` 同步。
  - **验证**：head `f3e27e1b2` 合入 `origin/dev`（`34206c267`）后，路径守卫（0 新增测试文件）、Biome、`node --check` 与 `py_compile` 通过，`gemini-host-shards.py` 与 `gemini-host-license-align.py` 通过，33/33 关联隔离单测（含真 `bin/kin-computer` 的 `unified-identity`）与 `test:ci` 13/13 通过；分别回退 `routes.mjs` 与 `gemini-host.py` 双路手破验证均真实失败、恢复后通过。
  - **未验证**：未在 `ph24` 生产宿主机实测真 Gemini 宿主创建/换代理，未跑全量 556 个 Node 单测与 `web/`/Go/Rust 测试。
- 部署说明：存量无 `computer_profile` 的旧 Gemini 环境在控制面与宿主机脚本升级后，通过换代理（`PATCH` / `PUT /proxy`）将自动按 `preserve_device=True` 补建并保留完整 `dmi`/`hardware` 与邮箱；真实宿主模式要求 `bin/kin-computer` 就绪。**无数据库迁移**，**无密钥轮换**。

## 1.5.113 — 2026-12-05 · 未钉选 Claude 槽位调度配置继承全局 `inference.session_slots`（#2885）

这一版只含 1 个合并（#2885）。

- **修复未钉选新建 Claude VM 在调度器中未继承全局 `inference.session_slots` 的问题（#2885，@Niutopia，Fixes #2857）**：
  - **根因**：新建 Claude 槽位未写入 `policy.sessionSlots` 时，`SchedulerRuntime.buildConfigSnapshot()` 直接回落到 `maxConc`（如 5），导致调度器可准入的会话槽上限与全局 `inference.session_slots` 及面板 `seats_max` 不一致。
  - **修复**：`src/lib/scheduler/scheduler-runtime.mjs` 按显式覆盖标记判定 `explicitMaxSessions`，未钉选 Claude 槽位回落继承 `resolveSessionSlots({}, routing)`，并按槽型上限裁剪（V4 headless / custom-os / CRAG 受 `v4SlotCapacity` 约束，传统 `wrap` 受 `Math.max(maxConc, effectiveSlotCount)` 约束），Codex 槽保持原行为不变；回归单测并入 `test/unit/pool-scheduler.test.mjs`。
  - **验证**：head `3a188c178` 合入 `origin/dev`（`ef1161d39`）后，路径守卫（0 新增测试文件）、Biome 与语法检查通过，33/33 关联隔离单测通过（含 `custom-os-dev-sync-compat` 5/5；`codex-kernel-loopback` 2 项因缺 `bin/kin-codex-kernel` 跳过），`test:ci` 13/13 通过，回退 `scheduler-runtime.mjs` 手破真实失败（`5 !== 20`）、恢复后通过。
  - **未验证**：未在 `ph24` 生产环境新建槽位实测，未跑全量 556 个 Node 单测与 `web/`/Go/Rust 测试。
- 部署说明：仅控制面 Node 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.112 — 2026-12-05 · 封禁账号不在实时快照里时面板仍准确显示封禁并刷新 PG 缓存（#2896）

这一版只含 1 个合并（#2896）。

- **修复封禁账号不在实时快照时面板状态失真与 PG 过期惩罚缓存刷新（#2896，@panjinhe）**：
  - **根因**：`SchedulerRuntime.liveNodeState()` 回退读 `#activePenaltiesCache` 时未按 `PERMANENT_PENALTY_THRESHOLD_MS` 区分永久封禁与普通冷却，且缓存失效时直接清空为 `null` 导致封禁状态丢失；同时改为仅置 `loadedAt = 0` 后，未调用过 `activeNodePenalties()` 的 PG 实例在 `liveNodeState()` 读取过期缓存时不会触发异步刷新。
  - **修复**：`src/lib/scheduler/scheduler-runtime.mjs` 保留缓存失效前的旧行防闪烁，`liveNodeState()` 准确投影 `permanent_unschedulable` / `permanent_reason` / `schedulable` / `unschedulable_reason`，并在 PG 模式下标记 `#activePenaltiesObserved = true`、在缓存缺失或过期时异步触发 `refreshActiveNodePenaltiesAsync(now)`；`test/unit/panel-node-cooldown.test.mjs` 补齐永久封禁回退与远端解封刷新回归测试。
  - **验证**：head `9b5494677` 合入 `origin/dev`（`4d4029a68`）后，路径守卫（0 新增测试文件）、Biome 与语法检查通过，33/33 关联隔离单测通过（`codex-kernel-loopback` 2 项因缺 `bin/kin-codex-kernel` 跳过），`test:ci` 13/13 通过，回退 `scheduler-runtime.mjs` 手破 2/9 真实失败、恢复后 9/9 通过。
  - **未验证**：未在 `ph24` 生产 PostgreSQL 多实例实测，未跑全量 556 个 Node 单测与 `web/`/Go/Rust 测试。
- 部署说明：仅控制面 Node 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.111 — 2026-12-05 · 控制面 Compose 挂载 `./store` 并在 `custom-os` 槽透出共享 store 同步错误（#2883）

这一版只含 1 个合并（#2883）。

- **修复 `custom-os` 槽因缺少宿主 `./store` 绑定挂载触发 `claude_cli_missing` 且同步错误被静默吞掉的问题（#2883，@Niutopia，Fixes #2785）**：
  - **根因**：`docker-compose.yml` 与 `docker-compose.arm64.yml` 漏挂 `./store:/opt/vm2api/store`，控制面同步的只读原生 Claude Code / CRAG 文件仅落在容器可写层，兄弟槽容器挂载宿主 `store` 为空；且 `materializeCragV2` 在 `!storeSync.ok` 时仅对 `customKvm` 返回失败，对 `customOs` Docker 槽静默返回 `ok: true`。
  - **修复**：补充 `docker-compose.yml`（`./store:/opt/vm2api/store`）与 `docker-compose.arm64.yml`（`./.local/arm64/store:/opt/vm2api/store`）挂载；`src/lib/vm/wrap-cli-runtime.mjs` 在 `customKvm || customOs` 下均透出 `storeSync` 错误并为 `syncSharedStoreCrag` 候选探测补异常兜底；2 组回归测试并入 `test/unit/shared-store-crag-sync.test.mjs`。
  - **验证**：head `407163a37` 合入 `origin/dev`（`3316a441f`）后，路径守卫（0 新增测试文件）、Biome 与语法检查通过，20/20 关联隔离单测通过，`test:ci` 13/13 通过；分别回退 `wrap-cli-runtime.mjs` 与 `docker-compose.yml` 手破验证均真实失败、恢复后通过。
  - **未验证**：未在 `ph24` 生产机或真实 Docker Compose 启停容器实测，未跑全量 556 个 Node 单测与 `web/`/Go/Rust 测试。
- 部署说明：升级后若使用自带 `docker-compose.yml`，请同步 `./store:/opt/vm2api/store` 挂载项后 `docker compose up -d`；**无数据库迁移**，**无密钥轮换**。

## 1.5.110 — 2026-12-05 · 面板 VM 队列深度与调度排位优先反映活跃命名池（#2884）

这一版只含 1 个合并（#2884）。

- **面板 `seatSnapshot` 优先采用活跃命名池排位与队列深度（#2884，@Niutopia，Fixes #2792）**：
  - **根因**：`PoolScheduler.seatSnapshot(liveSnap)` 过去总是先扫描 `__virtual_claude__` 且每个 `node_key` 仅保留首次命中的 `ranked_nodes` 条目，导致加入命名池的 Claude 槽位在面板上始终显示虚拟池的 `queue_depth: 0` 与虚拟池排位，掩盖真实命名池的排队与排位。
  - **修复**：`src/lib/pool/pool-scheduler.mjs` 改为在 `seatSnapshot()` 中按优先级选择池投影——已启用命名池（经 `pool.enabled !== false` 及 `schedulerRuntime.isPoolEnabled(poolId)` 校验）优先于虚拟池；多命名池中优先活跃成员行（跳过仅成员级 `disabled` 继承的队列深度）并取最深 `queue_depth`，其次选 eligible 且更靠前的 `schedule_rank`；无命名池时优先族虚拟池而非 `__virtual_all__`。`src/lib/scheduler/scheduler-runtime.mjs` 新增只读 `isPoolEnabled(poolId)`。2 组回归单测并入 `test/unit/pool-scheduler.test.mjs`。
  - **验证**：head `f3d2d55ff` 合入 `origin/dev`（`d07c730f7`）后，Biome 与语法检查通过，`test:ci` 13/13 通过，51/51 关联隔离单测通过（`codex-kernel-loopback` 2 项因缺编译态 `kin-codex-kernel` 跳过），回退 `pool-scheduler.mjs` 手破验证 2/2 真实失败、恢复后通过。
  - **未验证**：未连线上 `ph24` 实测，未跑全量 556 个 Node 单测与 `web/` 测试（未改前端）。
- 部署说明：仅控制面 Node 改动，随镜像发布；**无数据库迁移**，**无密钥轮换**。

## 1.5.109 — 2026-12-05 · 默认 CRAG 钉选升到 5.0.8，修复系统指导重复注入（#2902）

这一版只含 1 个合并（#2902，由另一会话合入 `dev`，本发版已独立复核全部载荷清单摘要与目录单测）。

**部署注意**：
- 默认 CRAG 载荷从 `payload-2026.12.04-crag-5.0.7` 升至 `payload-2026.12.05-crag-5.0.8`。安装与升级默认带 `SYNC_WRAP=1`，会拉取 5.0.8 并同步运行中的 CRAG 槽；若暂不同步，升级时加 `--no-sync-wrap`。
- **零密钥轮换**：`crag-license-public.pem`、官方 `claude` 2.1.321、`kin-kernel-crag` 均与 5.0.7 字节一致，未轮换任何签名密钥。
- **回退**：面板内核目录仍保留 `5.0.7`（历史）及 `5.0.3` 等历史条目，可随时切回。

- **CRAG 5.0.8 钉选（#2902）**：
  - **改动**：更新 `deploy/payload.json`（`crag_release` 及 `crag-v2` / `crag-v2.payload.enc` / `manifest.json` / `crag-v2-licensed-amd64.tar.gz` 的名称、大小与 sha256）与 `src/lib/admin/kernel-catalog.mjs`（新增 5.0.8 推荐项并将 5.0.7 标记为历史）；据发布说明保留共享内存传输并修复系统指导重复注入与调用方上下文/缓存边界（对应 `dofastted/crag` #63/#64，源码 `e640802`）。
  - **验证**：
    - 独立核对 `deploy/payload.json` 全部 11/11 条 CRAG 资产与 GitHub Release `payload-2026.12.05-crag-5.0.8`（prerelease，14 资产）大小及 sha256 逐项一致；
    - `test/unit/kernel-catalog.test.mjs` 与 `test/unit/install-payload*.test.mjs` 54/54 PASS；`dev` 上 GitHub Actions `ci`（run `47399529059`）通过；
    - 逐环境实跑证据（来自 #2902 验收评论，本会话未重复实机运行）：KVM 客机金丝雀（`claudeify` `cf-95269c6d9293`）经 `hot_reload` 实跑 `5.0.8-native-v4`，authenticated health/ready/license 均为 `true`；隔离本地签名加载器在 master / 只读 host-S1 授权下通过。
  - **未验证**：Docker-only Claude 槽与 `ph24` 线上未在本版发布前实跑；本会话未独立复现最终出站抓包对比。
- 部署说明：仅更新默认载荷钉选与内核目录元数据，随镜像发布；**无数据库迁移**，**无密钥轮换**。本发布不部署 `ph24`。

## 1.5.108 — 2026-12-05 · 修复 native handoff 已下发工具调用后遇上游拒答误报通用 500 的问题（#2890）

这一版只含 1 个合并（#2890）。

- **修复 realtime native handoff 在已提交 `tool_use` 后遇到 `stop_reason: refusal` 误报 `api_error`（#2890，@panjinhe）**：
  - 流在已下发 `tool_use` 块后若以 `stop_reason: 'refusal'` 结束，仍以错误终止防止客户端执行未完成工具调用，但错误体由通用 `api_error` / `native_handoff_conflict` 改为标准 `policy_blocked` / `refusal_guard`（`blocked_by: 'upstream'`、`retryable: false`），避免下游将其当作瞬时 500 在其它渠道重复重试；非拒答停止原因保持 `native_handoff_conflict` 不变。
  - 部署说明：仅控制面协议处理改动，无数据库迁移、无密钥或载荷变更。

## 1.5.107 — 2026-12-05 · 集成接口开放 Gemini 环境按模型用量统计（#2895）

这一版只含 1 个合并（#2895）。

- **集成接口开放 Gemini 环境用量统计（#2895，@panjinhe）**：
  - 新增 `GET /api/integration/v1/gemini/environments/:id/stats`（权限 `vms:read`），转发至已有面板接口 `GET /api/panel/gemini/environments/:id/stats`，返回 `billing.by_model`、`billing.usage_stats` 及凭据生命周期统计，与 Claude 槽 `GET /vms/:id` 的按模型统计对齐；同步更新 `docs/INTEGRATION_API.md` 与 `test/unit/integration-api.test.mjs`。
  - 部署说明：仅控制面路由与文档变更，无数据库迁移、无密钥或载荷变更。

## 1.5.106 — 2026-12-04 · 修复 #2876 带进的 Codex 信封与测试回归，补记 1.5.105 漏写的行为变化与迁移（#2891）

这一版只含 1 个合并（#2891）。

**关于 1.5.105（补记）**：1.5.105 由另一个执行者（共用 `dofastted` 身份）在 14:35–14:36 UTC 合入 #2886 后立即发布。它的发版说明对 #2875、#2833、#2758、#2876、#2881 各只写了一行，没有写数据库迁移、#2876 对 Codex 槽运行位置的改变和 #2833 的鉴权边界，也没有写 #2876 合入后 `dev` 上变红的两个测试文件。下面按读代码与跑测试确认过的事实补记。我在 #2886 合入之前对 `d5e59c1ad`（含前五个 PR）做过整体复核：`test:ci` 264/264，307 个关联测试文件 5629/5702；失败里除 #2876 的两个文件外，其余在合入前的基线上同样失败，或是容器以 root 运行所致。#2886 合并前没有人评审，合并后复核正在进行，结论随下一版补记。

**1.5.105 部署注意（补记）**：
- 含数据库迁移：#2875 新建 `evidence_files` 表并给 `refusal_evidence_logs` 加可空列 `evidence_json`（SQLite `082_evidence_files.sql`、PostgreSQL `023_evidence_files.sql`）；#2881 给 `usage_logs (scheduler_session_id, created_at)` 加部分索引（SQLite `083_usage_logs_scheduler_session_index.sql`、PostgreSQL `024_usage_logs_scheduler_session_index_notx.sql`，后者用 `CREATE INDEX CONCURRENTLY`，不在事务里执行，建索引期间不阻塞写入，大表上要花一段时间）。

**1.5.105 会改变的行为（补记，升级前请读）**：
- **Codex 槽默认在宿主机内核上运行（#2876，架构改动）**：Codex（GPT）槽默认由控制面宿主机上的 Rust Codex 内核直接服务，不再需要 Docker / KVM 容器，**远程节点上的 Codex 槽也一样**。走本地出口的节点槽，出口仍从节点本机拨出（控制面经回环 SOCKS5 转发到节点）；绑定了代理的槽直接经该代理出站。设环境变量 `KIN_CODEX_REQUIRE_VM=1` 可让原来的 `docker` / `kvm` Codex 槽回到容器模式。以上是读代码确认的（`src/lib/vm/runtime-kind.mjs` 的 `usesHostCodexRuntime`、`src/lib/vm/slot-host.mjs` 的 `hostProxyUrlForVm`），没有在远程节点上实测出口 IP。
- **集成令牌可以清除槽位凭据（#2833，鉴权边界）**：新增 `POST /api/integration/v1/vms/:id/credential/clear`（需要 `credentials:write`），只能清该令牌自己经集成接口建的槽，槽和容器保留、槽被置为不可调度；1.5.105 之前建的槽、面板 / master 建的槽、其它令牌建的槽一律返回 `403 vm_not_owned`。删除并重建同名令牌会得到新的令牌 id，旧令牌建的槽不能再由新令牌清除。
- 1.5.104「已知问题」里提到的统计页活跃会话面板误标“一次性”，已由 #2881 在 1.5.105 修复。

- **Codex 内核信封与两个测试回归（#2891）**：
  - **根因**：#2876 让 `callCodexKernel` 经 `prepareCodexEnvelope` 注入共享模式的身份字段，但不管有没有字段可注入都会写 `options`，没有字段时发给内核的信封多出 `options: {}`。`go-worker-client-codec` 断言信封原样透传，合入后 2/14（断言在服务端处理函数里抛出、没有回包，其余用例等满 30 秒被取消）。另一个文件 `remote-slot-gpt` 11/12：#2876 有意让远程节点上的 Codex 槽也走宿主机内核，这条用例仍按容器模式断言“节点启动失败要原样返回、不拉起内核”，是断言过时，不是缺陷。两个文件都不在 `test:ci` 里，所以 #2876 的 CI 是绿的。
  - **修复**：没有字段可注入时不写 `options`，回到 #2876 之前的信封形状；409 换代重试时覆盖 `installation_id` / `telemetry_runtime`，改为在已有 `options` 上合并（原写法在信封没有 `options` 时会抛 TypeError）；`remote-slot-gpt` 那条用例改在 `KIN_CODEX_REQUIRE_VM=1` 下运行；给 409 换代重试补了“重试请求带上新的 `installation_id`、保留原有 options”的断言，#2876 里这条分支没有断言。
  - **验证**：Node 22 容器里 `test:ci` 264/264；引用 `codex-kernel-client`、`slot-runtime`、`runtime-kind` 的 17 个测试文件 16/17，`oauth-binary` 在基线上同样失败（缺真实 OAuth 二进制）；4 处回退验证全部被测试拦下。
  - **没有验证的**：没有在真实 Codex 内核或远程节点上运行；默认模式下“远程 Codex 槽不调用节点启动”没有补用例。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移**，**无密钥轮换**。本发布不部署。

## 1.5.105 — 2026-12-04 · Gemini IP 隔离加固、定向 429 暂停与切号重置特征，及 dev 累积改动（#2875、#2833、#2758、#2876、#2881、#2886）

- **Gemini IP 隔离加固与定向 429 暂停调度 / 切号重置入站特征（#2886）**：
  - `scripts/gemini-host.py` 与 `scripts/gemini-host-egress.sh` 将 `MAX_NETNS_SLOTS` 从 `8` 扩展至 `256`（`198.18.252.0/22` 256 个互不重叠 `/30` 子网），消除 >8 账号时的 netns/UID 槽位复用冲突。
  - `src/lib/afo/gemini-mock.mjs` 与 `src/lib/gemini/routes.mjs` 在自动分配代理时统计既有 Gemini 环境绑定并对出口 IP 去重，真创建路径强制 `requireUnique: true`（无独立出口 IP 时 fail-closed 返回 `409 gemini_no_unique_proxy`），并在 `list -> create` 窗口内做内存预留防并发抢占。
  - 命中 Google 429 `Resource has been exhausted (e.g. check quota)`（`RESOURCE_EXHAUSTED`/`gemini_quota_exhausted`）或 `Retry requires <N>ms wait, exceeds retry.maxDelayMs` 时：暂停该账号调度（`slotPrefs` 持久化 `quota_exhausted_paused` + `pause_until` 自动过期 + 遥测同步 + Rust 调度器 `>=1800s` 冷却，管理员诊断探针豁免），跳过同账号重试立即切号，并重置入站请求特征（`sessionId`/`machineId`/`parentSessionId`、`workerRequestIdBase`、`conversation_id`、`session_reset`、缓存、透传/入站特征头、body 身份/缓存/元数据/思维签名及新 seed 工具 ID 双射映射）。通用裸 429 保持 `>=60s` 冷却不变。
- **随 `dev -> main` 一并合入的既有提交**：
  - `#2875` 问题请求全场景证据与账号事件固定；
  - `#2833` Integration token 暴露槽位凭据清理接口；
  - `#2758` Gemini 自适应首字超时与请求级超时归因；
  - `#2876` Codex 宿主机服务模式（导入、打包与 ABI 2 共享内核）；
  - `#2881` 活跃会话在换号后按调度会话键回查历史并顺延迁移号。

## 1.5.104 — 2026-12-04 · 积压合并一次发布：调度与 CRAG 修复、建槽防超订、Gemini 默认思考档与永久封禁、出站 session 稳定，以及 1.5.103 未打 tag 的三个合并（#2826、#2851、#2856、#2824、#2815、#2869、#2852、#2848、#2825、#2843、#2842、#2822、#2820、#2808、#2798、#2846、#2769、#2874、#2878）

这一版含 19 个合并。这些 PR 在 1.5.102 之后由两个执行者先后合入 `dev`（其中多数是另一个执行者以 squash 合入的），无法再拆开，所以合成一版。每个 PR 合并前都经过评审：子代理在合并树上深审了 13 个，#2843、#2808 由我评审；#2769、#2846、#2874、#2878 只在合并后读了 diff。发版前我在最终 `dev` 上做了整体复核（见末尾）。

**关于 1.5.103**：1.5.103 的发版 PR（#2872）合入 `dev` 后，又有 PR 被合入，`dev → main` 会把 CHANGELOG 没写的改动一起带上，所以没有做这次合并，**1.5.103 没有打 tag，也没有发布**。下面 1.5.103 小节里的 #2826、#2851、#2856（含数据库迁移 SQLite 081 / PostgreSQL 022）随本版一起发布。

**部署注意**：
- 含数据库迁移（来自 #2856，SQLite 081、PostgreSQL 022，只加可空列）。
- `kin-scheduler`（Rust）有改动（#2820、#2874），随镜像从源码编译，升级镜像即可。
- #2842 会把 Gemini 策略 v4 期间（12-03 起）手动设为 `low` 的模型也迁成 `medium`，详见该小节。

**已知问题（本版带着发布）**：#2824 与 #2856 都合入后有一处交叉：没有客户端会话 id 的长对话，换号后在当前窗口里只有一轮时，统计页的活跃会话面板会把它误标为“一次性”。只影响这个面板的展示，不影响调度和计费；修复已经写好在复核中，会在下一版发布。

**#2824 会改变的行为（升级前请读）**：
- 日志页与统计页的“活跃会话”：窗口里只有一轮普通消息、但之前已经有过请求的对话，**不再被标成“一次性”**，会回到顶部的 Session 计数里。只有窗口开始前没有任何记录的单次、无工具请求才算一次性。
- 统计页实时面板（取前 12 行）改为严格按时间排序（进行中优先），最新的请求不会再因为是一次性而被挤出面板；日志页的活跃会话列表仍把一次性会话排在真实会话之后。

- **活跃会话的一次性判定与排序（#2824，panjinhe）**：
  - **根因**：1.4.x 的 #1390 只按 5 分钟窗口判断“一次性”，长对话在窗口里恰好只有一轮无工具消息时被误判，从 Session 计数里减掉（显示“0 个 Session + 1 个一次性”）；SQL 和实时叠加层又把一次性会话排到最后，统计页只取前 12 行，最新请求会被挤出。#1390 合并前维护者已在评审里指出这两点。
  - **修复**：一次性判定增加“该会话键在窗口前没有记录”，用两次按索引的探查实现，带与窗口查询相同的租户条件；SQL 与实时叠加层只按时间排序，一次性降级移到日志页列表组件里做。
  - **验证**：合进最新 `dev` 的树上 `test:ci` 与关联测试通过；新用例在 SQLite 与真实 PG18（全部迁移）上都通过；8 处回退验证全部被测试拦下；PG18 上 200 万行时两次探查都走索引。
  - **没有验证的**：没有在浏览器里看页面；没有在生产库上看查询计划。
- 部署说明：控制面（Node）与面板前端改动，随镜像发布；**无数据库迁移**（用到的两条索引已在既有迁移里），**无密钥轮换**。本发布不部署。

**#2815 会改变的行为（升级前请读）**：
- **KVM 槽的席位数会变多**：开启按套餐配置容量（`slot_capacity.enabled`）时，KVM 槽此前因 Docker 的 pids 回落值 256 被钳到 2 席（512m 时 1 席），现在只按客机内存计算，例如 4g、Max 5x 的 KVM 槽从 2 席变为按内存可容纳的 12 席，再受全局席位设置限制（席位设为 5 时为 5）。内核槽数随之变化；按现有的槽数收敛逻辑，内核忙时只改配置、空闲后再重载（读代码确认，未在真实 KVM 槽上验证）。走原生多会话的 crag-debian13 KVM 槽不受影响。
- **自动选机器的余量会变大**：KVM 槽在自动选机器时按记录的内存记账，不再按套餐目标（例如 2g 的 KVM 槽原来记 8192MiB），原来被误判为满的主机可能被选中。
- **并发建槽**：两个同时建槽的请求不再拿到同一个 `vm-NN`；显式指定的 id 与正在建的槽冲突时返回 409 `vm id exists`。选机后因代理、语言、名称等参数校验失败时立即释放节点占位，不再占满 120 秒。
- **容量 reconciler**：采纳容器实际已有的内存上限时不再被判 `host_memory_exhausted` / `host_memory_unknown`；主机预算按实际上限计算，主机预算比原来更紧，原来会被批准的升配可能被拒。

- **建槽并发与 KVM 容量（#2815）**：
  - **根因**：
    - 自动选机器先排序、再等预检，预检通过后才记入在途台账，两个并发请求看到同一份余量；
    - 建槽路由在算出编号和写盘之间有多次等待，写盘前不再复查编号；选机后的多处提前返回没有释放占位；
    - KVM 槽从不被 reconciler 调整，却按套餐目标记账，也套用了只属于 Docker 容器的 pids 上限；
    - reconciler 的主机预算只按记录值累加，新容器已按套餐目标拿到内存、记录仍是 512m 时预算被低估，结果取决于处理顺序。
  - **修复**：
    - `auto-placement.mjs` 预检前就占位，预检期间不过期，失败后重读槽位记录再排序；
    - `panel-routes.mjs` 在进程内占住 vm id，并在 `handlePanel` 外层统一释放 id 与节点占位；
    - KVM 槽按记录内存记账、不做 pids 钳制；reconciler 用“记录值与实际上限取大”计算主机预算，只对超出实际上限的部分扣预算。
  - **验证**：
    - 合进最新 `dev` 的树上，Node 22 容器跑 `test:ci` 与关联测试；关联测试里的失败在 `origin/dev` 上同样存在；
    - 手破 7 处，6 处被拦下；“预检失败后重读槽位记录”这一处没有用例真正拦住（用例里的断言被预检异常处理吞掉），我读代码并用夹具复现确认实现正确。
  - **没有验证的**：没有真实集群节点的预检、真实 KVM 槽与真实 cgroup 读数；`ph24` 上没有运行。用户建槽配额与指纹去重仍用请求开头读的槽位列表，并发时可能放过（PR 自述，未处理）。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`panel-vm-create` 的 `create rejects an invalid machine override with 400`（#2789 起 `3g` 成为合法内存，用例仍按非法值断言）；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）改动，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2852 会改变的行为（升级前请读）**：
- 客户端不带会话 id、且第一条用户消息只有 `<system-reminder>`（例如 omp 走 Gemini 原生协议时把规则单独作为开头）的对话：调度会话键从“每次请求随机”变为按后面第一条真实用户输入派生，同一对话会稳定绑在同一账号上。
- 这类对话的粘性指纹（`ch:` 键）原来按提醒文本计算，同目录、同一天的不同对话会共用一个键；升级后改按真实输入计算。**正在进行的这类对话会在升级后换一次粘性键**，之后保持稳定。
- 第一条用户消息有真实文本的请求，会话键与指纹都不变（有固定值用例钉住），Claude 与 Codex 的出站会话种子不变。

- **无会话 id 时的会话锚点（#2852，panjinhe）**：
  - **根因**：`extractFirstUserAnchor` 只看第一条用户消息，只有提醒时取不到文本，会话键每次随机，只有带工具结果的续轮能靠内存里的工具调用记录找回原会话，进程重启后也会丢；`firstUserFingerprint` 在同样情况下取的是提醒文本，不同对话串到同一个键。
  - **修复**：第一条只有提醒时，取后面第一条有真实文本的用户消息（工具结果不算）；两处共用这个锚点。
  - **验证**：合进最新 `dev` 的树上 `test:ci` 与 17 个关联测试文件通过；4 处回退验证被测试拦下；另 1 处只在“第一条用户消息完全没有文本”这一未测边界上有差异，不影响本次修复。
  - **没有验证的**：没有用真实 omp 客户端回放，没有在 `ph24` 上运行。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2848 会改变的行为（升级前请读）**：
- 上游返回 403 且文案指向 Anthropic 验证门户（`portal.anthropic.com/verify`，"Your account can't receive replies from Claude right now …"）时，该槽被标为**不可调度 · 需账号验证**，请求换到下一个槽（已经开始输出的只停不换）。之前它按普通 `permission_denied` 冷却约 2 分钟后重新进入调度，会反复撞同一个 403（PR 自述：生产上一个槽两小时多撞了 38 次）。
- 这个状态**不会自动恢复**：账号持有人完成验证后，需要在面板上手动开启调度（或“恢复服务”）。
- Fable 请求遇到这条文案时，不再把账号误标成 Pro。

- **账号验证 403（#2848）**：
  - **根因**：验证门户的 403 没有专门识别，落进通用 403 分支：非 Fable 模型冷却后重试，Fable 模型被当成套餐不支持并标 Pro。
  - **修复**：`upstream-error-policy.mjs` 在“组织禁用”之后、通用 403 之前按文案识别，带 `pauseSchedule` 走已有的停派通道写入 `account_verification`；`schedule-state.mjs` 登记中文文案；原因名避开 `verification_required`，Rust 错误类别记为 `auth_error` 而不是 `permanent_ban`。
  - **验证**：
    - 在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 19 个关联测试文件，只有 dev 基线上同样失败的 `routing-runtime-load` 3 例；
    - 新用例覆盖 Opus、Fable、已出流和普通 403；手破 4 处拦下 3 处，未拦下的是两条文案匹配互为冗余，不构成缺陷。
  - **没有验证的**：没有用真实上游的验证 403 回放，没有经 `FailoverRunner` 入口的用例（读代码确认与“组织禁用”同一路径），没有看面板显示，`ph24` 上没有运行。
- **仍然存在的已知基线红**：`routing-runtime-load`（3 例）。
- 部署说明：只改控制面（Node）与文档，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2825 会改变的行为（升级前请读）**：
- 通过 `PUT /api/panel/routing` 只提交部分客户端的拦截开关（例如只发 `{"compatibility":{"blocked_clients":{"openclaw":false}}}`）时，没提到的客户端（如 `t3_code`）保持原来的开关，不再被一并清掉。面板保存本来就发完整的开关表，用面板操作的结果不变。

- **第三方客户端拦截开关（#2825）**：
  - **根因**：保存路由补丁时 `compatibility` 只合并一层，`blocked_clients` 整个被补丁里的对象替换；脚本或 API 只改一个客户端时，其它客户端的拦截被关掉。
  - **修复**：`routing-runtime.mjs` 在补丁里的 `blocked_clients` 是普通对象时按客户端逐个合并；不带该字段或值不是对象时与原来相同。已存配置里不认识的客户端键保留（读取时本来就忽略）。
  - **验证**：
    - 在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 16 个关联测试文件；失败的 `routing-runtime-load`（3 例，与本改动无关）、`routing-redaction-budget`（容器里没有 `go`）在 dev 基线上同样失败；
    - 新用例经面板 `PUT /api/panel/routing` 入口，检查内存、落盘与重新加载三处；手破 3 处拦下 2 处，未拦下的是“补丁值为数组”分支，面板入口校验会先拒绝数组，生产里到不了。
  - **没有验证的**：没有在浏览器里操作面板开关，没有用真实 OpenClaw / T3 Code 流量验证拦截，`ph24` 上没有运行。
- **仍然存在的已知基线红**：`routing-runtime-load`（3 例）；`routing-redaction-budget`（容器缺 `go` 时 1 例）。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2822 会改变的行为（升级前请读）**：
- CRAG V4 zero 槽（没有自定义模板、未开 `official_cc_passthrough`）上，**官方 Claude Code 带追加 system**（Agent SDK 的 append、`--append-system-prompt`）的请求恢复原样转发，不再把 system 搬到第一条 user 消息。伪装 CC 与第三方客户端仍按 1.5.013（#2439，接管 #2433）的方式搬迁。PR 自述：官方 CC 带追加 system 打到 zero 槽时，上游如果把追加内容判为第三方，仍可能回“Third-party apps”400，这和 1.5.013 之前一样。
- 开启 `crag_drop_foreign_thinking` 时，tool_result 轮里带 `<system-reminder>` 文本的工具循环，丢外来 thinking 后会同时关掉本跳的 thinking，不再先回 400 再靠签名修复补救。

- **CRAG 转发三处修复（#2822，panjinhe）**：
  - **根因**：
    - `dropForeignThinkingForCrag` 以“最后一个不是纯 tool_result 的 user 轮”为循环起点，带文本的 tool_result 轮被当作新起点，循环被判已结束，删了外来 thinking 却没关 thinking；找不到起点时回退到 0，一个外来块清掉整段历史的 thinking；清循环时同一个块既计入保留又计入丢弃。
    - thinking-only max_tokens 的 502 恢复成 200 时，`providerResult` 仍是 `response_valid:false` / `delivery_error`，协商了 `native_handoff_v1` 的一跳仍被判不完整：未提交的在同号重跑（同一计费请求再发一次），已提交的被改回 502。
    - zero 槽的 system 搬迁闸门对官方流量也放行，官方流量走“只挪外来块”的搬迁，zero 又剥掉身份行，出站 system 为空。
  - **修复**：循环起点改为“最后一个不含 tool_result 的 user 轮”，找不到时只把最后一个 assistant 轮算作进行中；清循环时扣回已计数的块；恢复结果的 provider facts 改为 200 / `response_valid:true` 并去掉错误字段；zero 搬迁加上“非官方流量”条件。
  - **验证**：合进最新 `dev` 的树上 `test:ci` 与 71 个关联测试文件通过（唯一失败 `oauth-credentials` 1 例在 `dev` 基线上同样失败）；5 处回退验证全部被测试拦下；thinking-only 用例经协议处理入口、用内核夹具按真实帧顺序回放。
  - **没有验证的**：没有用真实 CRAG 内核与上游回放；没有在 `ph24` 上运行。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2820 会改变的行为（升级前请读）**：
- **排队中的新会话不再绕过“只接老会话”**：池满时排队等待的新会话，若等待期间节点被切成“只接老会话”（额度 85% 只留老会话、每日新会话闸）或进入内存压力，节点空出后**不再**落到这个节点，没有其它可用节点时返回 `pool_exhausted`。绑在该节点的会话及其子代理、带 `continuing_node_keys` 的老会话照常唤醒。管理员诊断钉槽不受影响。
- **Fable 混池满载时返回 503**：Pro + Max 混池、`pool.fable_requires_max=true`、Max 只是并发满时，Fable 请求（带 `x-kin-queue: off` 或排队超时）现在返回 503 `pool_exhausted`（带 `Retry-After`，可重试），不再返回 429 `fable_requires_max`；`quota_guard_request_too_large` 同理。Max 本身不可用时仍是 429。
- **槽位模型白名单计入“换号保钉”**：`pool.keep_pin_on_model_gate=true` 时，会话原号的 `allowed_models` 不含本轮模型，这一轮借用其它号，但会话绑定保留，下一轮回到原号；此前会把绑定搬走。
- 本版改了 Rust 调度器，`kin-scheduler` 随镜像一起更新。

- **M3 调度规则（#2820）**：
  - **根因**：
    - “只接老会话”与内存压力只在准入阶段判断一次，排队唤醒走 `try_reserve_node`，节点锁内不再判断；
    - `gateReasonFromExhausted` 只要看到一个 Pro 因模型闸被筛掉，就把 `pool_exhausted` 改写成 429，不看 Max 其实已进入候选、只是满了；
    - Claude 槽 `allowed_models` 不匹配时直接跳过，没有记入模型闸，Rust 判断不出“原号是被模型挡住”。
  - **修复**：
    - Rust 准入阶段把续聊判断记在候选上，`try_reserve_node` 在节点锁内用它复查两道闸；
    - `explain.order` 里有未被闸掉的节点时保持 `pool_exhausted`；
    - 白名单不匹配（非管理员钉槽）时记为 `model_not_allowed`。
  - **验证**：
    - 合进最新 `dev` 的树上，Node 22 容器跑 `test:ci` 与关联测试；另用合并树编译的 `kin-scheduler` 跑 71 个关联文件，唯一失败 `oauth-credentials` 在 `origin/dev` 上同样存在；
    - Rust `cargo fmt` / `clippy -D warnings` 通过，`cargo test` 160/160；
    - 手破 4 处（Rust 唤醒复查、`continuing_node_keys` 判断，JS 满载判断、白名单记闸），全部被拦下。
  - **没有验证的**：没有在真实号池上复现排队期间切闸；`ph24` 上没有运行。`codex_vm` 的 `allowed_models` 不匹配仍不记模型闸（PR 自述，未处理）。
- **仍然存在的已知基线红**：`oauth-credentials`（1 例）、`issue-1776-active-usage-reconcile`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与 Rust 调度器改动，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2798 会改变的行为（升级前请读）**：
- 用 `/v1/responses` 在 GPT（Codex）上压缩过上下文、再切到 Gemini 时，请求里的 `compaction` 项不再返回 `400 Unsupported Responses input item: compaction`：带可读摘要的会作为 assistant 文本交给 Gemini，纯密文的直接跳过。
- 只在打开 `KIN_GEMINI_MARKED_REASONING_REPLAY=1` 时：从 Gemini 切回 GPT，网关签发的 `rs_gemini_*` 推理项发往 Codex 前一律剥离，包括带明文思考摘要的。这意味着 Codex 看不到 Gemini 那几轮的思考摘要（回答正文仍保留）。开关默认关闭，未开启的实例行为不变。

- **GPT ↔ Gemini 切换的两处报错（#2798）**：
  - **根因**：
    - Responses 转 Gemini 只处理了 Anthropic 形式的 `compaction`，Responses 输入里的 `compaction` 项落进“未知类型”分支直接 400；
    - 切回 Codex 时只剥离“纯密文、无摘要、`status` 为 `completed`”的 `rs_gemini_*`，而 Gemini 推理项通常带明文摘要、不带密文（只有客户端请求 `reasoning.encrypted_content` 时才带），重放时还可能省略 `status`，这些项原样发给 Codex，上游在 `store: false` 下返回 `404 Item with id 'rs_gemini_…' not found`（PR 自述的实机报错）。
  - **修复**：Responses 输入新增 `compaction` 分支；剥离条件放宽为“ID 严格匹配网关标记、`status` 为空或 `completed`、只含已知字段”，普通 `rs_*`、未知字段、`in_progress` 都不动。
  - **验证**：在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 27 个关联测试文件，全部通过；手破 5 处全部拦下；探针确认带明文摘要的 `rs_gemini_*` 被剥离、只含纯密文 `compaction` 的输入不再 400。
  - **没有验证的**：没有真实 GPT ↔ Gemini 来回切换的流量回放（PR 自述在 v1.5.089 实机复现过两个报错，未附夹具）；没有验证 Gemini 读到压缩摘要后的回答质量；`KIN_GEMINI_MARKED_REASONING_REPLAY` 仍没有部署文档。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2842 会改变的行为（升级前请读）**：
- Google Gemini 与 `ag-*` 模型**没带思考等级的请求，缺省从 `low` 改为 `medium`**（模型没有 `medium` 档时仍取最低档）。推理更深，延迟和 token 消耗会上升。
- 升级时 Gemini 模型策略从 v4 迁移到 v5，只迁移一次：已启用、默认值等于该模型最低档的行改为 `medium`，**包括已标记“固定”（pinned）的行**。原因是 v4 迁移曾给所有写过默认值的行批量打上 pinned，pinned 不代表人工设置（PR 自述 `ph24` 上 5 个主力模型都是这种情况）。
  - 代价：如果你在策略 v4 生效期间（12-03 的 #2581 起）**手动**把某个模型的缺省思考等级设成了 `low`，升级后会被改成 `medium`。想保持 `low`，升级后在模型页“缺省思考等级”里改回 `low` 保存即可，之后不会再被迁移。
  - 默认值是 `high`、`off`、`minimal` 等非最低档的行，已停用的行，没有 `medium` 档的行，都不动。

- **Gemini 缺省思考等级（#2842）**：
  - **根因**：12-01 的 `45882715a` 把缺省改成“该模型最低可用档”，所有 Google 模型因此是 `low`，v4 迁移又把这个值连同 pinned 写进了存量策略。
  - **修复**：缺省规则改为“有 `medium` 取 `medium`，否则最低档，档位为空回落 `medium`”，覆盖新建、sync 发现、解析缺省三处；新增策略 v5 一次性迁移，v5 上再次加载不改动；模型页文案与“默认”标记同步。
  - **验证**：在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 47 个关联测试文件，失败的 2 例（容器缺 `python3`、容器 root 的 gid）本机在合并树与 dev 基线上都通过；前端模型页测试、`tsc -b`、prettier 通过；手破 7 处全部拦下；用真实加载函数探针确认 v3 / v4 / v5 三种存量形状的迁移结果。
  - **没有验证的**：没有在 `ph24` 部署和跑真实流量；`prompt-normalizer` 里 `auto` 且缺省为 off 时的 `low` 兜底、测试面板的客户端 `low` 兜底没改（PR 自述）；`/v1beta/models` 里非 `ag-*` 的 Google 模型 `defaultThinkingLevel` 仍公开最低档（与改前相同，只是展示字段，不影响实际注入）。
- 部署说明：控制面（Node）与前端改动，随镜像发布；首次启动会改写 `settings.gemini_model_policy`（策略 v4→v5，无表结构迁移）；**无密钥轮换**。本发布不部署。

- **3g 内存档位的测试跟进（#2869，仅测试）**：
  - **根因**：#2858（1.5.099）把 `3g` 加进了合法内存档位，但 `panel-vm-create` 和 `routing-runtime-load` 里还有 3 个用例拿 `3g` 当非法值。这两个文件不在 `test:ci` 里，所以从 1.5.099 起它们在 `dev` 上一直是红的。
  - **修复**：这 3 处的非法值改为 `5g`。产品代码不变。

- **出站 session id 在换号后保持稳定（#2843）**：
  - **根因**：`applyAttempt` 在 `slotSwitched` 为真时用带 `attemptStartedAt` 和 `attemptNo` 的 `mintSlotEpoch()` 生成 epoch，同一入站会话的每一轮都得到新的出站 session id；本应记住它的 Node 侧粘性账本已在 12-01 删除。
  - **修复**：epoch 只由“入站会话 + 槽位（vm / 借槽）+ 登录账号 + retire / reset 代数”决定，删掉 `mintSlotEpoch`。我在合并前评审时指出，最初的版本里缺少账号维度，同一个 vm 换登录账号后会沿用旧账号的出站 id；合入的版本已经把 `accountId` 加进 epoch。
  - **会改变的行为**：升级后，存量会话的出站 id 会换一次，之后保持稳定。
  - **验证**：在发版前整体复核的 304 个关联测试文件里；PR 新增的 legacy 槽、`rebuild` 场景（经 `handleProtocol` 入口）都通过。合并后我没有做手破。

- **清理死代码与过期开关（#2808）**：
  - 去掉 Gemini 单元熔断无人调用的前缀作用域；撤掉 `VM2API_CRAG_STRIP_SAFEGUARDS` 开关（PR 自述：生产容器内没有设置）；`x-kin-vm` 钉槽改为只认 master key，admin 属主的 managed key 带这个头时，从 403 改为忽略这个头、正常派发；删掉 `pool.kernel_lease` 的过时文档。
  - **注意**：它的第 4 个提交把 `x-kin-queue: off` 的文档写反了（写成同会话第二轮立即回 429）。我在合并前已经指出，但合入的是未修改的版本，本版的 #2878 已改正。
  - **验证**：子代理在合并树上跑 `test:ci` 264/264，关联 63 个文件 1451/1452（0 失败），手破 4 处全部被拦下。

- **`x-kin-queue: off` 文档更正（#2878，仅文档）**：`docs/PROTOCOL.md` 与 `queue-hint.mjs` 的注释改为“同一会话的多轮仍按会话队列依次执行（`session_queue_timeout_ms`），不受此头影响”，并补回“开启 `failover.keep_session_home` 时，原号内核没有空槽即回 529 `pool_overloaded`（`session_home_slot_busy`）”。代码行为不变。

- **Gemini 永久封禁不再被定期检查解除（#2874）**：
  - **会改变的行为**：Gemini 账号被记为 `permanent_ban` 后，定期账号检查、手动 refresh、usage probe 看到额度正常时，只解除普通冷却，不再解除永久封禁（PR 自述：生产上该记录每 1–2 分钟被清一次，下一个请求又派到被封的账号）。解封只靠明确的人工动作：recover、重新授权、手动开启调度（`/schedulable`、`/prefs`、环境 PATCH）、在原环境内重新导入凭据。地区不支持、需要验证这类可以恢复的 400，从 `permanent_ban` 改记为 `auth_error`。
  - **改动范围**：Rust `health.rs`、`engine.rs`、`ipc.rs`，Node `gemini/error-policy`、`routes`、`scheduler`、`scheduler-runtime`。
  - **验证**：合并后在 `dev` 上用重编的 `kin-scheduler` 整体复核（见下），PR 新增的“封禁 → 检查正常 → 仍不可调度 → 重启后仍不可调度 → 人工开启 → 可调度”用例通过。我没有做手破。

- **VM 列表的槽位单元格与列布局（#2769，仅前端）**：槽位单元格只保留平台标记、槽位编号、套餐徽标、邮箱和 VM 名，其余徽标移到次要信息；列表各列可以拖动排序、调整宽度，并自动保存（`kin.vm.col-order`），列布局被改过后出现“还原列布局”按钮。验证：整体复核时前端 `tsc -b` 通过（PR 自述 vitest 用例新增 362 行）。

- **Claude Team Premium 席位识别（#2846，仅前端）**：`seat_tier: team_tier_1` 识别为 Team Premium（PR 自述：实测两个 Team Premium 槽位返回的就是这个值），套餐标签和配色随之改变。

- **发版前整体复核**：在 `dev` `1876d3b78`（只差后来合入的 #2878 文档修正）上，用 `node:22-bookworm`（Node 22.23.5，`--network none`）和从这棵树重编的 `kin-scheduler` 跑：`test:ci` 264/264；改动模块关联的 304 个测试文件 5636/5663，失败的 14 例分布在 10 个文件，都可解释：`bench-20k`、`issue-1776-active-usage-reconcile`、`oauth-credentials`、`panel-vm-seed-settings`、`routing-runtime-load`（`native interval publication`）是 `dev` 上已有的基线红；`kernel-router`、`panel-vm-name`、`kvm-custom-guest`、`wu3d-kernel-track` 只在容器以 root 运行时失败，本机非 root 下全部通过；`routing-redaction-budget` 需要容器里没有的 `go`。前端 `tsc -b` 通过。

## 1.5.103 — 2026-12-04 · 蓝绿让权落盘慢时重启旧实例；有主槽不再自动配平台代理；日志记录调度会话键与换号原因（#2826、#2851、#2856）

这一版含 3 个合并：#2826、#2851、#2856。它们在 1.5.102 发出后，被另一个执行者以 squash 方式先后合入 `dev`，无法再拆开，所以合成一版；合并后我在 `dev` 上补做了复核（见末尾“合并后复核”）。三个 PR 在合并前都经过子代理在合并树上的深审（测试、手破、代码审查），各自的评审记录和数字写在下面的小节里。

**部署注意**：#2856 含数据库迁移（SQLite 081、PostgreSQL 022，只加可空列，不回填、不建索引）。

**#2826 会改变的行为（升级前请读）**：
- **让权第 2 步超时的回滚方式变了**：旧实例收到 `SIGUSR1` 后，最后两步落盘超过脚本等待的 20 秒（例如 PostgreSQL 慢、`kin-scheduler` IPC 卡住）时，脚本现在删掉新颜色并**重启旧实例**做回主控（中断一次）；此前会当成“旧实例没反应”只删新颜色，旧实例在落盘完成后会转为 draining、释放锁，最后没有任何主控（面板 503、凭据刷新停止），只能手动 `--restart`。
- 旧实例日志新增事件 `{"event":"handover-jobs-stopped"}`，在停掉主控后台任务后、开始落盘前打出。
- 第一次部署到本版本时，旧容器还是老镜像、不会打这条事件，那一次的回滚判断和原来一样（PR 自述）。
- 等待日志事件的判断不再受 `pipefail` 下 SIGPIPE 影响：匹配行之后还有大段日志时，不会再被误判为“没找到”而触发回滚或中止。

- **蓝绿让权（#2826）**：
  - **根因**：
    - 让权的两步落盘没有时限，位于停后台任务与转 draining 之间；脚本只看 `handover-released` 和 role，看不出旧实例已经开始让权；
    - `docker logs ... | grep -qE` 在 `set -o pipefail` 下，`grep -q` 找到后提前退出，`docker logs` 收到 SIGPIPE，整条管道返回 141，被当成没找到。
  - **修复**：
    - 服务端在第一个 await 之前打 `handover-jobs-stopped`，落盘仍完整等完再降级（不设时限，避免降级后剩余批次被拒、丢失会话绑定等增量）；
    - 脚本看到这条事件就按“已开始让权”处理，重启旧实例；
    - 新增 `log_has`，先读完日志再匹配。
  - **验证**：
    - 合进最新 `dev` 的树上，Node 22 容器跑 `test:ci` 与关联测试，关联里的失败在 `origin/dev` 上同样存在；
    - 新用例用假的 docker / curl / sleep 把真实脚本跑到第 2 步，覆盖“落盘卡住”和“完全没反应”两种情况；
    - 手破 4 处（日志匹配改回管道、回滚判断不认新事件、去掉事件、事件挪到落盘之后），全部被拦下。
  - **没有验证的**：没有在真实 Docker / haproxy 环境跑蓝绿部署；`ph24` 上没有运行。
- **仍然存在的已知基线红**：`oauth-credentials`（1 例）、`routing-runtime-load`（3 例）、`issue-1776-active-usage-reconcile`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与蓝绿部署脚本改动，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2851 会改变的行为（升级前请读）**：
- **有主人（用户 / 供应商）的槽，代理没了以后再启动或重置，只从主人自己的代理里挑**；只有打开 `allow_platform_proxy_fallback`（AFO 模式默认开，独立模式默认关）才会用平台代理。挑不到时返回已有的 409 `proxy_required`，槽保持停止。
- 以前靠这个漏洞拿到平台代理的有主槽，代理失效后会**启动失败**：需要给主人补一条代理，或打开兜底开关。
- 影响的入口：面板启动、重置、恢复、迁移，AFO 重启，以及看门狗 / 开机自动拉起（它们都走 `powerOnSlot`）。已经绑好代理的槽、无主槽、面板上手动点“自动分配代理”不变。

- **有主槽的代理归属（#2851）**：
  - **根因**：建槽时 `allocateForVm` 带主人和兜底开关；启动（`powerOnSlot` → `ensureBoundToVm`）和重置路由没有带，按无主槽去挑代理，于是会拿到平台代理。
  - **修复**：
    - `ensureBoundToVm` 把分配参数传给 `allocateForVm`；
    - `powerOnSlot` 与重置路由用和建槽一样的主人与兜底开关；
    - 面板的启动、恢复、迁移与 AFO 重启把面板自己的设置一路传下去（PR 第二个提交，处理机器人意见）。
  - **验证**：
    - 合进最新 `dev` 的树上，Node 22 容器跑 `test:ci` 与关联测试，关联里的失败在 `origin/dev` 上同样存在；
    - 新用例用真实 `ProxyPool` 与面板入口走启动、重置、恢复；
    - 手破 8 处，5 处被拦下；重置路由的兜底开关、迁移和 AFO 重启的设置透传 3 处没有用例拦住，我读代码确认接线正确，生产里只有一个设置实例，结果相同。
  - **没有验证的**：没有真实容器与真实 SOCKS5 代理；`ph24` 上没有运行。手动“自动分配代理”仍不看主人（PR 自述有意不变）。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`panel-vm-create` 的 `create rejects an invalid machine override with 400`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）改动，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**#2856 会改变的行为（升级前请读）**：
- **含数据库迁移**：SQLite 081、PostgreSQL 022，给 `usage_logs` 加 `scheduler_session_id`、给 `request_attempts` 加 `selection_notes_json`，都是可空列，不回填、不建索引。升级前的旧行这两列为 NULL。
- Gemini 请求没带会话 id 时，`usage_logs.session_id` 改写 NULL，不再写占位值 `第三方`。面板显示不变（前端仍显示“第三方”），但直接查库按 `session_id = '第三方'` 统计的脚本只能查到升级前的行。
- 面板“活跃会话”分组改为“客户端会话 → 调度键 → 出站会话”：没带会话 id 的对话换账号后不再被拆成两个会话；点进去能看到换号前的请求。

- **同一会话换账号的统计（#2856）**：
  - **根因**：`outbound_session_id` 换账号后会变，按它统计会把换过号的会话拆成两个；Gemini 没带会话 id 时 `session_id` 是所有对话共用的占位值；调度器知道原账号为什么没被选中，但没有落库。
  - **做了什么**：
    - 五条路径（Claude、Gemini、Codex、API 端点、agent-sessions）把传给调度器的会话键写进 `scheduler_session_id`，Gemini 号池全不可用而失败的请求也有值；
    - Claude 与 Gemini 路径把调度器的 `affinity.notes` 写进 `selection_notes_json`，并补上原账号被排除的具体原因（额度用尽、停用、冷却等）；这一列含其他账号的 id，只落库，attempts 接口不返回；
    - 字段含义和两条统计 SQL 写在 `docs/session-account-switch.md`。
  - **验证**：
    - 在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 129 个关联测试文件；唯一失败的 `oauth-credentials`（1 例）在 dev 基线上同样失败；
    - 在真实 PG18 上跑全部迁移后执行活跃会话查询，换号会话正确合并、批处理成员不合并；
    - 手破 7 处拦下 4 处。
  - **没有验证的**：Claude 路径“回报调度键”和“写换号原因”两处接线没有用例拦下（我读代码确认接线正确）；没有用真实 Claude / Codex / API 端点流量看落库；没有在 `ph24` 生产库上跑文档里的统计 SQL；Codex、API 端点、agent-sessions 不写 `request_attempts`，只能统计换号率，查不到原因（PR 自述的已知限制）。
- **仍然存在的已知基线红**：`oauth-credentials`（1 例）；前端 `live-logs.test.tsx`（1 例）。
- 部署说明：控制面（Node）与前端改动，随镜像发布；**含数据库迁移（只加可空列），无密钥轮换**。本发布不部署。

- **合并后复核（1.5.103 整体）**：在合并后的 `dev`（`6f03e3230`）上，用 `node:22-bookworm`（Node 22.23.5，`--network none`）和真实 `kin-scheduler` 跑：`test:ci` 264/264；引用这三个 PR 改动模块（包括迁移入口）的 169 个测试文件共 3232/3255，失败的 11 例分布在 7 个文件里（`bench-20k`、`issue-1776-active-usage-reconcile`、`oauth-credentials`、`panel-vm-create`、`panel-vm-name`、`panel-vm-seed-settings`、`routing-runtime-load`），都在评审时的 `dev` 基线上同样失败；其中 `panel-vm-create` 和 `routing-runtime-load` 的 3g 用例由待合并的 #2869 修复。前端 `tsc -b` 通过。#2826、#2851 合入的头与子代理评审的头一致；#2856 在评审之后又多了两个提交（合入最新 `dev`，以及按评审意见修正的 `live-sessions-panel.tsx` prettier 格式），合入后 `prettier --check` 通过。

## 1.5.102 — 2026-12-04 · 号池无 reset 拒绝解除后的用量残留与超时熔断保持；Gemini 上下文超长统一标准错误与大请求 429 隔离；日志粘性标志（#2805、#2802、#2859、#2868）

这一版含 4 个合并：#2805、#2802、#2859、#2868。这四个合并在发版前已经先后合入 `dev`（#2802、#2859 由另一个执行者以 squash 合入，我在合并后补做了复核），无法再拆开单独发布，所以合成一版。


**这一版会改变的行为（升级前请读）**：
- 账号收到不带 reset 的套餐限额拒绝（如 "You've hit your limit"）后，30 分钟保持期一过，面板上的 5h 用量不再停在 100%，账号也不再被“5h 安全区”或额度保护（`quota.exhaustion_guard`）继续停派；之前已经按旧写法落库、卡在这种状态的账号，升级后同样自动恢复。
- 槽位在 2 小时内第二次及以后因连续静默超时熔断时，保持时长（15 / 30 / 60 分钟）从熔断那一刻定死，不会因为更早的那次熔断滑出 2 小时窗口而提前放回调度。

- **无 reset 拒绝解除后的用量残留（#2805）**：
  - **根因**：解除时 `wipeElapsedHeaderWindows` 把窗口改成 `allowed`，但保留了拒绝时合成的 `utilization: 1`；这个窗口没有 reset，不会自己过期，`canAccept` 继续回 `quota_5h_safety`，开了额度保护时直接停派，只能等人手动“限额查询”。
  - **修复**：解除时 `utilization` 写 null；读侧（`headerWindowOrEmpty`、额度保护、`writeHeaderWindow`）对带解除标记的窗口不再使用它的比值，覆盖修复前已落库的窗口。
- **重复超时熔断的保持时间（#2805）**：
  - **根因**：`faultHoldUntil` 每次都按“当前时刻往前 2 小时”重算；第 0、119 分钟各熔断一次，第 120 分钟第一次滑出窗口，保持直接变 0，看门狗随即清掉熔断，坏槽约 14 分钟提前回到调度。
  - **修复**：熔断时算好截止时间并存下，之后只读存下的值；成功或人工重置时清除。
- **验证**：
  - 在合进最新 dev 的树上用 Node 22 容器和真实 `kin-scheduler` 跑 `test:ci` 与 65 个关联测试文件；失败的 `issue-1776-active-usage-reconcile`、`routing-runtime-load` 在 dev 基线上同样失败；
  - 手破 6 处拦下 4 处；`writeHeaderWindow` 的跳过逻辑和“成功后清保持”没有用例拦下，前者我另用探针经 `ingestHeaders` 入口确认修复有效。
- **没有验证的**：没有用真实上游的无 reset 429 回放，没有在真实槽位复现 2 小时边界的超时熔断，`ph24` 上没有运行。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`（3 例）、`routing-runtime-load`（3 例）。
- 部署说明：只改控制面（Node），随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

**Gemini 上下文超长对外错误（#2802）会改变的行为**：
- Gemini 上下文超长时，OpenAI Chat（流式与非流式）、OpenAI Responses（非流式，以及流式中途）都返回 `400 invalid_request_error`，`code` 为 `context_length_exceeded`，此前是 `gemini_invalid_request`。Anthropic 的 `message` 以 `prompt is too long:` 开头。codex、pi、Claude Code 等客户端可以据此自动触发压缩。
- Responses 流式在首包之前出错时，仍按原样发 HTTP 200 的 `response.failed` 事件，`response.error.code` 为 `context_length_exceeded`。

- **Gemini 上下文超长标准错误（#2802）**：
  - **根因**：对外错误格式化 `formatGeminiProtocolError` 没有专门处理上下文超长，各协议都返回非标准的 `gemini_invalid_request`；CRAGGemini 0.6.12 直接返回的 HTTP 400 `context_length_exceeded`，也没有被 `mapCragWorkerError` 和宿主脚本识别为本地请求侧错误。
  - **修复**：`direct-client.mjs` 与 `gemini_host_native.py` 兼容识别新旧两种形状；`error-policy.mjs` 与 `routes.mjs` 让带这个 code 的错误走“请求级停止”；`gemini-convert.mjs` 统一各协议的对外错误码与 Anthropic 文案。
  - **验证**：合并后补做，在合并后的 dev 上用 Node 22 + Python 容器跑：`test:ci` 264/264，46 个关联文件 1242/1242，Python 宿主用例 2/2；手破 2 处（对外错误码、Anthropic 前缀）都被拦下。
  - **没有验证的**：没有用真实的 CRAGGemini 流量回放；CRAGGemini 0.6.12 的返回形状没有用真实载荷核对（Gemini 载荷只在本地使用）。

- **日志粘性会话标志与命中率（#2868，修复 #2834）**：
  - **根因**：Rust 调度器把粘性命中记为 `session_hit`、`session_hit_after_wait`、`session_stand_in_hit`，而日志详情、供应商链和粘性命中率统计（PG 与 SQLite 两条路径）只认旧值 `sticky`，所以不显示标志，命中率恒为 0。
  - **修复**：后端与前端各导出一个判定函数，同时包含历史值 `sticky` 和三个 Rust 值；5 处都改用它，并补上中文标签。运行时的会话钉选判定 `SESSION_PIN_WHY` 不变。
  - **验证**：`test:ci` 264/264，69 个关联文件 1661/1667（0 失败）；前端 111/111，`tsc` 通过；手破 6 处，拦下 5 处。
  - **没有验证的**：PG 统计只用 mock pool 覆盖；没有做浏览器交互验证。

**Gemini 大请求 429 隔离（#2859）会改变的行为**：
- 同一个大请求（至少 10 万字符，按 `apiKeyId + model + 请求体` 计算哈希）在 2 个不同账号都收到 Google 真实的 `429 RESOURCE_EXHAUSTED` 后，隔离 10 分钟。隔离期间本地直接返回 429 并带 `Retry-After`，不再拿别的账号去试。证据保留 1 小时，成功一次即清除。
- 账号自身的配额或限流（`QUOTA_EXHAUSTED`、`INSUFFICIENT_G1_CREDITS_BALANCE`、`RATE_LIMIT_EXCEEDED`，以及账号级配额文案）不计为证据，照常换号。管理台的钉号诊断不受影响。

- **Gemini 大请求 429 隔离（#2859）**：
  - **根因**：有些长上下文请求无论用哪个账号发，Google 都直接回 429。客户端反复重试，网关每次都换一个账号重放，而 CRAGGemini 收到真 429 会冷却该账号的整个 Gemini 系列，结果一条请求就能把整个池子拖进冷却（PR 自述：生产上一条约 94 万字符的请求重试 117 次，4 个账号全部被冷却）。
  - **修复**：新增 `repeat-rate-limit.mjs`，`scheduler.mjs` 在派发前、以及排队拿到租约后各检查一次隔离状态。
  - **验证**：合并后补做，`test:ci` 264/264，关联 618/618；手破 3 处拦下 2 处，“账号级配额不计为证据”这一处没有单独的反例用例。
  - **没有验证的**：隔离状态只存在内存里，重启或蓝绿切换后会清空；没有用真实流量回放。

## 1.5.101 — 2026-12-04 · Gemini 429 额度耗尽时整个 Google 账号冷却至少 60 秒（#2860）

这一版只含 1 个合并（#2860），只影响 Gemini。

**这一版会改变的行为（升级前请读）**：
- 业务推理遇到 `429 RESOURCE_EXHAUSTED`（`gemini_quota_exhausted`）时，**整个 Google 账号**进入节点级冷却，至少 60 秒；上游给出更长的 `retry_after` 时按上游的值。冷却期间，同一账号的其他模型也不会被调度。面板上该账号显示“额度冷却”。
- 和 1.5.095 的区别：1.5.095 对不带重试时间的通用 429 只给单个模型冷却 15 秒，这一版改为账号级、至少 60 秒。“号池里还有其他账号时直接换号”的行为不变。
- 命中 `daily limit` / `plan limit` 的账号级 429，在上游不给重试时间时，原来走调度器阶梯的第一跳（30 秒），现在同样至少 60 秒。
- 面板单槽 `test-chat` 仍然不写入冷却。

- **Gemini 429 冷却（#2860）**：
  - **根因**：通用 429 只被归为单模型短冷却，不会冷却整个账号，面板也不显示“冷却中”。没有数字状态码的 `gemini_quota_exhausted` 帧（例如 OpenAI Responses 的 `response.failed`）没有补上 429。面板的“额度冷却”只认 `quota`，不认调度器写入的 `quota_exhausted`。
  - **修复**：
    - `error-policy.mjs` 把 429 统一归为账号级 `quota_exhausted`，并在两个出口都执行 60 秒下限；
    - `direct-client.mjs` 给没有状态码的帧补上 `upstreamStatus = 429`；
    - `scheduler.mjs` 让面板同时识别 `quota_exhausted`。
  - **验证**：
    - 在合进最新 dev（含 #2863）的树上，用 Node 22 + Python 容器和真实 `kin-scheduler` 跑：`test:ci` 264/264，35 个关联文件 1133/1133，Python 用例 4/4；
    - 作者手破 2 处，我另外手破 4 处（冷却范围、错误类别、面板识别、保留更长的重试时间），全部被拦下。
  - **没有验证的**：没有用真实的 CRAGGemini 流量回放 429，`ph24` 上没有运行。

## 1.5.100 — 2026-12-04 · Gemini 直连/宿主重连不再误触 `409 duplicate_request`，默认池关闭机器粘性实现多号均衡（#2863）

这一版只含 1 个合并（#2863），影响 Gemini 直连/宿主重连与默认虚拟池调度。

**这一版会改变的行为（升级前请读）**：
- **Gemini 直连 UDS 回退与宿主重连不再复用可能已入队的 `request_id`**：
  - 控制面直连 CRAGGemini UDS 已建立连接后发生半开断连（`ECONNRESET` / `EPIPE`）并回退宿主 `/infer` 时，先尽力取消原请求并切换为 `${attemptRequestId}_fb`；
  - 宿主 `open_worker_stream` 已发报文后内部重连前先取消原请求并切换为 `${request_id}_hr1`，取消链路同步跟踪最新活跃 `request_id`（含响应头等待中断）；
  - 若零输出阶段仍遇到网关侧 `409 duplicate_request`，调度器允许单次 `_a2` 恢复重试（已产生流式输出或 `tool_continuation_aborted` 仍不重放）。
- **默认虚拟池 `__virtual_gemini__` 关闭机器粘性（`machine_sticky_enabled: false`）**，并将池内策略、排队与会话粘性对齐 `routing.gemini.{pool,sticky}`。同一客户端机器（同 `x-machine-id`）发起的多个独立新会话将按 `least_inflight_swrr` 在同优先级 Google 账号间均衡分配，单会话内的会话粘性保持不变；Claude / Codex / API 虚拟池行为不变。

- **Gemini `409 duplicate_request` 与默认虚拟池均衡（#2863）**：
  - **修复**：`src/lib/gemini/direct-client.mjs`、`src/lib/gemini/scheduler.mjs`、`src/lib/scheduler/scheduler-runtime.mjs`、`scripts/gemini_host_native.py`、`scripts/gemini-host.py` 协同收敛重连去重、取消追踪与虚拟池配置快照。
  - **验证**：`test:ci` 13/13 文件全绿，关联 6 个隔离测试文件（含 5 种 wire 协议恢复与 `scheduler-m3-runtime` 21/21）及 Python 宿主烟测连续 5 轮全绿；4 处手破全部被拦下。
  - **部署说明**：本版改动了 `scripts/gemini-host.py` 与 `scripts/gemini_host_native.py`；已安装 Gemini 宿主的机器在升级控制面镜像的同时需同步刷新宿主脚本（或执行 `deploy/install.sh prepare-gemini`）。无数据库迁移，无密钥轮换。

## 1.5.099 — 2026-12-04 · 原生多会话 Max 20x 槽可以在线升到 3g（#2858，修复 #2789）

这一版只含 1 个合并（#2858）。

**这一版会改变的行为（升级前请读）**：
- 槽位内存档位新增 `3g`。CRAG 原生多会话的 Max 20x 槽，记录内存低于 3g 时，对账器现在能在线升到 3g。此前每轮都失败，记一条 `memory_raise_failed`（`invalid_memory`），只能重建容器。
- 实际已是 3 GiB 的容器，会按 `adopt_live` 采纳为 `3g`，对账器不再按更低的档位目标去处理它。
- 面板的内存选择、手动提升和迁移都多出 3G 一档；从 2g 手动提升时，默认建议从 4G 变为 3G。
- 共置槽（非原生多会话）按会话数估算内存、OOM 后逐档上调的台阶不变，仍是 Pro 2g、Max 5x 4g、Max 20x 8g。

- **3g 内存档位（#2858，修复 #2789）**：
  - **根因**：原生多会话的档位目标（Pro 1g、Max 5x 2g、Max 20x 3g）与标准内存档位 `VM_MEMORY_OPTIONS` 是两份各自维护的定义，后者没有 `3g`。于是对账器算出的目标会被 `validateDockerMemoryRaise` 拒绝，`liveMemoryOption` 也不认实际的 3 GiB。
  - **修复**：
    - `VM_MEMORY_OPTIONS` 加入 `3g`；
    - 新增 `VM_MEMORY_SIZING_STEPS`（原来的 8 档），只给共置槽估算和 OOM 上调使用，保证共置槽的行为不变；
    - 前端三处档位列表同步。
  - **验证**：
    - 后端：`test:ci` 264/264，15 个关联文件 265/266。唯一失败的一例在基线上同样失败，属于容器 root 环境问题；
    - 前端：`test:ci` 101/101，关联 22/22，`tsc` 通过；
    - 手破 4 处，全部被拦下。
  - **没有验证的**：没有在真实 Docker 上执行 `docker update --memory 3g`；KVM 记录 3g 时会换算为 3072 MB，没有实测；`ph24` 上没有运行。

## 1.5.098 — 2026-12-04 · 默认 CRAG 钉选升到 5.0.7，内核侧补齐提示缓存修复（#2853）

这一版只含 1 个合并（#2853）。

**这一版会改变的行为（升级前请读）**：
- 默认 CRAG 载荷从 `payload-2026.12.04-crag-5.0.6` 换成 `payload-2026.12.04-crag-5.0.7`。安装与升级默认带 `SYNC_WRAP=1`，会下载 5.0.7，并把运行中的 CRAG 槽同步到这个版本；不想同步就在升级时加 `--no-sync-wrap`。
- 没有轮换密钥：`crag-license-public.pem`、官方 `claude` 2.1.321、`kin-kernel-crag` 都与 5.0.6 字节相同。
- 回退：面板的内核目录里仍保留 5.0.6，可以选回。

- **CRAG 5.0.7 钉选（#2853）**：
  - **5.0.7 改了什么**（来自 Release 的说明，本仓库没有独立核实）：保留 5.0.6 的构建基线，并加入 dofastted/crag#60，也就是 1.5.097（#2847）说的内核配套修复：
    - 2.1.321 `# Harness` 的字节保真；
    - 行为指引关闭时保留 `environment` 断点；
    - 断点超过 4 个时优先保护 `scope: "global"` 静态前缀；
    - `5m` 断点剥离 `global`。
  - **验证**：
    - `payload.json` 里 4 项变动资产的名称、大小、sha256 与 Release 的 GitHub `digest` 一致；
    - 11 个 CRAG 资产从公开地址匿名下载，逐项核对 11/11；
    - 合并树上 `test:ci` 264/264，钉选相关的 5 个测试文件 177/177。
  - **没有验证的**：
    - Docker 槽、KVM 客机（`crag-debian13`）、custom-os 客机都没有 5.0.7 的实际运行证据；没有跑 `verifyCragV2Tree`；`ph24` 上没有运行。
    - 测试只守住 tarball、manifest 的摘要和资产命名，其余条目的摘要靠下载核对。

## 1.5.097 — 2026-12-04 · 官方模板默认开启行为指引；CRAG 缓存断点预算与 `global` 作用域收口（#2847）

这一版只含 1 个合并（#2847）。

**这一版会改变的行为（升级前请读）**：
- **`official` / `official_full` 模板默认开启行为指引（`guidance`）**。已有号池只要没有显式设置过 `guidance`，升级后出站系统提示里就会多出行为指引这一块，这与官方 2.1.321 抓包的基线一致。想保持原来的行为，在面板里把它显式关掉即可。`zero` 档仍默认关闭；`harness` 档不变（`official` 关、`official_full` 开）。
- **只有 `ttl: '1h'` 的缓存断点才会保留 `scope: "global"`**。`5m`、省略 TTL、以及 `1h → 5m` 降级的断点都会剥掉 `global`，避免出现非法的 `5m + global` 组合。
- **走 CRAG `prompt_spec_v1` 时，vm2api 会为内核注入的 system 断点预留名额（最多 2 个）**，保证出站断点总数不超过 4，消息末尾仍保留 2 个滚动断点。`passthrough` 和 `zero` 档不预留，预算不变。

- **提示缓存与行为指引（#2847）**：
  - **根因**：
    - 行为指引在前后端都默认关闭，和官方基线不一致；
    - `prompt_spec_v1` 下 vm2api 不给内核注入的断点留名额，出站断点会超过 4 个，内核尾部裁剪时会把 `system[2]` 的 `global` 静态前缀挤掉；
    - 多个收口点在短 TTL 下仍然透传 `scope: "global"`。
  - **修复**：
    - 前后端统一默认值，并修好前端在空配置下产生的无意义 diff；
    - `cragV4TemplateCacheBreakpoints` 和 `budgetCragV4TemplateCache` 按 `crag_prompt_spec` 精确计算内核注入的断点数；
    - `crs-persona`、`crag-whitelist`、`system-prompt-spec`、`cache-ttl` 四个收口点统一只在 `1h` 时保留 `global`。
  - **内核配套**：dofastted/crag#60 已在内核仓库合并，但还没进载荷，当前钉选的 CRAG 5.0.6 不包含它。vm2api 这一侧的修改可以单独生效：断点总数不超过 4，旧内核就不会触发淘汰。内核侧对 `global` 前缀的进一步保护，要等新载荷钉选后才生效。
  - **验证**：
    - 后端（合并树，Node 22 容器）：`test:ci` 264/264；57 个关联文件 1432/1439，失败的 7 例是 `zero-*` 档的老问题，在 #2847 之前的 dev 上结果相同；
    - 前端：`test:ci` 101/101，关联 vitest 73/73，typecheck 与 build 通过；
    - 手破 4 处，全部被拦下。
  - **没有验证的**：没有用真实 CRAG 内核做出站抓包对比，`ph24` 上没有运行。

## 1.5.096 — 2026-12-04 · 修正一例过时的调度器冷却断言（#2840，仅测试）

这一版只含 1 个合并（#2840），只改测试，产品行为不变，不需要升级。

- **`crag-local-capability-runtime` 的超时冷却断言（#2840）**：
  - **根因**：#2766（v1.5.085，`c91ba3827`）有意改了超时语义：首包前的第一次超时只给该模型记 10 秒冷却，连续失败 3 次且节点上没有正在输出的流时，才升级为整节点冷却。但这个测试里 504 场景还断言 `node_cooldown`，所以从 v1.5.085 起它在 `dev` 上一直是红的。这个文件不在 `test:ci` 里，所以没被发现。
  - **修复**：504 场景改为断言 `model_cooldown`，其余三个非本地场景仍断言 `node_cooldown`。断言由“包含子串”收紧为匹配精确的 `reason` 字段。
  - **验证**：用真实 `kin-scheduler` 跑，6/6（改前 5/6）。手破 3 处：把 504 当作本地拒绝、把非超时场景的预期改错，这两处都被拦下；去掉 JS 侧对 504 的超时判断仍然通过，因为 Rust 调度器自己会按 504 判定超时。

## 1.5.095 — 2026-12-04 · Gemini 上下文超长不再封会话；429 不再在同一账号上连续重试（#2837）

这一版只含 1 个合并（#2837），只影响 Gemini。

**这一版会改变的行为（升级前请读）**：
- CRAGGemini/agy 报上下文超长时（`context_length_exceeded`，或 `serializing trajectory` 一类的文案），本版统一返回 `400 gemini_invalid_request`：
  - 不再给会话加 10 分钟的 `refusal_guard` 封禁，也不再改写成中文拒答；
  - `anthropic` 协议下，错误文案以 `prompt is too long:` 开头，Claude Code 一类客户端可以据此触发压缩；
  - 其他协议的错误格式不变。
- 上游返回通用 `429 RESOURCE_EXHAUSTED` 且没给 `retryAfter` 时，本版给该模型记 15 秒冷却，并把 `retry_after_sec: 15` 报给调度器。此前冷却时间是空的。账号级配额耗尽仍按调度器原有的阶梯冷却。
- 号池里还有没试过的健康账号时，429 改为直接换号，不再先对同一个账号重试一次。只有单账号或最后一个账号时，才保留原来的同号重试。

- **Gemini 上下文超长与 429 处理（#2837）**：
  - **根因**：
    - 上下文超长：直连客户端和宿主脚本只认 `maxMessageTokens must be positive` 这一种文案，其他超长错误被拒答守卫归成 `context_too_long`，并封禁会话；
    - 通用 429：上游不带重试时间时，冷却时间留空，调度器会马上把请求再派回同一账号；同号重试又排在换号前面，于是 429 越滚越多。
  - **修复**：
    - `direct-client.mjs`、`gemini_host_native.py`、`error-policy.mjs` 统一识别上下文超长；
    - 拒答守卫和拦截闸对上下文超长不再封会话；
    - `error-policy.mjs` 给不带重试时间的通用 429 加了 15 秒回退冷却；
    - `scheduler.mjs` 在还有备选账号时跳过同号重试。
  - **影响范围**：`intercept-gate.mjs` 的新守卫也位于 Claude 路径会调用的函数里，但它只在 `localError` 或 `details.reason === 'context_length_exceeded'` 时生效，而这两种值只有 Gemini 路径会产生，所以 Claude 路径的行为不变。
  - **验证**：
    - 在合并树上用 Node 22 加 Python 3.11 的容器跑：`test:ci` 264/264；57 个关联测试文件 1498/1500 通过，0 失败；
    - Python 用例 6 个，2 个失败，与 #2837 之前的 dev 失败方式相同；
    - 手破 4 处，拦下 3 处。`recordGeminiUpstreamUnsupportedSessionBlock` 的守卫没有单独的反例用例，它前面的分类器已经返回不封会话，所以目前只是兜底。
  - **没有验证的**：没有用真实的 CRAGGemini 流量回放，`ph24` 上没有运行。

**部署说明**：
- 本版改了 Gemini 宿主脚本 `scripts/gemini_host_native.py`。已安装 Gemini 宿主的机器，执行默认升级时 `prepare_gemini_host` 会刷新宿主脚本。
- Gemini 载荷仍然只使用本地载荷（见 1.5.092），本版不涉及载荷。

## 1.5.094 — 2026-12-04 · `x-kin-queue: off` 保留同会话串行；CLI 升级后子代理摘要仍隔离（#2831）

这一版只含 1 个合并（#2831）。

**这一版会改变的行为（升级前请读）**：
- 带 `x-kin-queue: off` 的请求遇到**同一会话**已有轮次在跑时，不再立即返回 `429 session_in_flight`，而是按 SessionGate 的先进先出顺序排队等待，上限由 `session_queue_timeout_ms` 和 `session_queue_max` 控制（默认 60 秒）。这符合 `docs/PROTOCOL.md` 里“会话轮次串行不受影响”的约定。
- `x-kin-queue: off` 原有的效果不变：跳过全池排队和原号忙等。不同会话在池满时仍然立即返回 `pool_exhausted`。
- 控制面向调度器申请执行位时，`no_queue` 请求的超时从固定 2 秒改为“会话排队超时 + 2 秒”，默认是 62 秒。

- **SessionGate 与 `x-kin-queue: off`（#2831）**：
  - **根因**：Rust 调度器把 `no_queue` 一路传给了 `SessionGateTable::acquire`，同会话并发因此被直接拒绝；Node 侧又把这类请求的 HTTP 超时压到 2 秒。
  - **修复**：调度器固定按串行方式取会话门，Node 侧按会话排队超时计算等待时间。`scheduler-proto` 的 IPC 格式和 `acquire` 签名都没变。
- **子代理进度摘要隔离（#2831）**：
  - **根因**：Claude Code 升级后，子代理的进度摘要请求里 UA 版本是新的（如 `2.1.336`），但计费头里的 `cc_version` 继承自父轮（如 `2.1.333`），于是多了一条 `billing_version_mismatch`。原来的判定只接受 `SubagentHandback` 这一个失败原因，结果摘要请求没能隔离，和父请求抢同一个会话门。
  - **修复**：
    - 失败原因只要全部属于 `SubagentHandback` 和 `billing_version_mismatch` 这两种，并且带 `x-claude-code-agent-id`、末轮是摘要指令，就会隔离到临时摘要会话。
    - 隔离前还要通过一次完整的直连官方客户端复核：只豁免上面两项，且必须带计费头。
    - 下游策略拿到的原始校验结论不变。
- **验证**：
  - 合并后的树上：`test:ci` 264/264；35 个关联测试文件 1148/1151；Rust `fmt`、`clippy` 通过，`cargo test` 158/158。
  - 3 例失败都与本版无关：2 例是容器里缺 python3（改在本机跑，21/21）；1 例 `crag-local-capability-runtime` 的冷却原因断言在 #2831 之前的 dev 上同样失败。
  - 手破 5 处，拦下 3 处。“失败原因白名单”和“空原因列表”两处没有单独的反例，目前由后面的完整复核兜住。
- **没有验证的**：没有在 `ph24` 上用真实客户端流量验证。

**部署说明**：`kin-scheduler` 随镜像从源码编译，升级镜像即可生效，不需要另换载荷。

## 1.5.093 — 2026-12-04 · 默认 CRAG 钉选升到 5.0.6（#2827、#2828）

这一版含 2 个合并：#2827 和 #2828。#2827 只改了 `crag_release` 的 tag，`deploy/payload.json` 里的 CRAG 资产条目还停在 5.0.3，按它下载会 404，摘要也对不上。#2828 补齐了这些条目。两者合起来才是一次完整的钉选，所以合在同一版发布；单独发布 #2827 会让默认安装和升级失败。

**这一版会改变的行为（升级前请读）**：
- 默认 CRAG 载荷从 `payload-2026.12.02-crag-5.0.3` 换成 `payload-2026.12.04-crag-5.0.6`。安装与升级默认会带 `SYNC_WRAP=1`，于是会下载 5.0.6，并把运行中的 CRAG 槽同步到这个版本。不想同步的话，升级时加 `--no-sync-wrap`。
- 密钥没有轮换：`crag-license-public.pem` 与 5.0.3 字节相同（`a38372fb87af…`）。官方 `claude` 2.1.321 和 `kin-kernel-crag` 也与 5.0.3 字节相同。
- 回退：面板的内核目录里仍保留 5.0.3（标为“历史”），可以选回它。

- **CRAG 5.0.6 钉选（#2827、#2828）**：
  - **做了什么**：
    - `crag_release` 改为 5.0.6，内核目录新增 5.0.6 推荐项（#2827）；
    - `files[]` 里 5 项 CRAG 资产（`crag-v2`、`crag-v2.payload.enc`、`manifest.json`、`unpack-note.md`、`crag-v2-licensed-amd64.tar.gz`）的名称、大小和 sha256 改为 5.0.6 的值（#2828）。
  - **5.0.6 改了什么**：按 Release 的自述，它“保留 5.0.5 构建基线，包含 wire / count_tokens 的 Beta 配对、载荷目录与重放审计修复”，源码为 `dofastted/crag` `bb1a83f98ac1`。本仓库没有独立核实这些行为。另外，5.0.4 和 5.0.5 从未在 vm2api 里钉选过。
  - **验证**：
    - 11 个 CRAG 资产都从公开地址匿名下载，大小和摘要逐项核对，11/11；
    - 新值与 Release 自带的 `payload.json`、`SHA256SUMS`、GitHub API 的 `digest` 三方一致；
    - `test:ci` 264/264，关联测试 353/353。#2827 合入后 `kernel-catalog` 的两条一致性用例一直是红的（48/50），修复后 50/50。
  - **没有验证的**：
    - Docker 槽、KVM 客机（`crag-debian13`）、custom-os 客机都没有 5.0.6 的实际运行证据；
    - 没有跑 `verifyCragV2Tree`；
    - `ph24` 上没有运行。
    - 测试只守住 tarball 和 manifest 的摘要与资产命名；`crag-v2` 二进制等其余条目的摘要只靠下载核对，没有测试覆盖。

## 1.5.092 — 2026-12-04 · Gemini 改为只使用本地载荷，不再钉选公开下载（#2803）

这一版只含 1 个合并（#2803）。

**这一版会改变的行为（升级前请读）**：
- **CRAGGemini 载荷不再公开分发**，本仓库 Releases 里的 Gemini 载荷已全部撤回。v1.5.085–v1.5.091 钉选的 0.6.10 / 0.6.11 都已不可下载，v1.5.090 发版说明里“0.6.11 的 Release 必须保留”一句作废。
- 升级到本版后，安装与升级**不再自动下载 Gemini 载荷**：
  - 已安装 Gemini 宿主的机器：保留现有载荷与受信公钥，继续可用；宿主脚本、unit 与维护服务照常随升级更新；
  - 新装或需要重新准备时：用 `deploy/install.sh prepare-gemini --gemini-payload-source DIR` 指定自行保管的本地签名载荷，配套 agy 固定为 1.5.20；
  - 维护服务里的“更新 CLI / 更新内核”操作返回 `local_payload_source_required`，不会再自动拉取新版 agy 或载荷。
- 发行公钥摘要仍随 `deploy/payload.json` 提供（新键 `geminiPublicKeyPin`），本地载荷的订阅验签不受影响。

- **Gemini 本地载荷（#2803）**：
  - **做了什么**：
    - `deploy/payload.json` 删除 Gemini 下载钉选，只保留发行公钥摘要；
    - 控制面从新键读取信任锚；
    - 安装器、`fetch-default-gemini.py` 与维护守护进程在没有本地来源时给出明确提示，不再尝试下载；本地诊断、安装、修复、恢复、回滚照常；
    - 相关文档改为只支持本地载荷。
  - **验证**：信任锚读取、下载块不得再出现、缺块时的提示与退出码三类回退验证都被拦下；维护服务离线烟测跑通“仅本地载荷”的维护、回滚与重建；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：未在真实 systemd / Docker 宿主上验证 Unix socket 传输；未运行真实载荷。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）、安装脚本、宿主维护脚本与文档改动，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

## 1.5.091 — 2026-12-04 · 配额 5h/7d 闸线缺键时按开启处理，与面板一致（#2797，Fixes #2790）

这一版只含 1 个合并（#2797）。

**这一版会改变的行为（升级前请读）**：
- 如果 `routing.json` 的 `quota` 段里没有 `block_on_5h` / `block_on_7d`（常见于较早的安装、手工编辑或外部脚本写入），升级后这两个闸线会**真正生效**。用量已超过「闸线 + 超出量」的 Claude 账号会开始被派发前闸挡住（`quota_5h_safety` / `quota_7d_safety`）。这本来就是面板一直显示的状态。若确实不想启用，请在面板「设置 → 配额」里显式关闭。已写明 `true` 或 `false` 的配置不受影响。

- **配额闸线默认值（#2797，修复 #2790，报告者 opgzs）**：
  - **根因**：面板按“没有这个键就是开”显示开关，后端派发前闸、大额冷请求保护和 `AccountQuota` 的闸区判断却按真值判断，缺键等于关；`AccountQuota` 只在整个 `quota` 段缺失时才补默认值。结果是面板显示开启，闸线实际不生效。在面板上保存一次配额页会写入 `true`，所以平时不容易发现。
  - **做了什么**：`src/lib/scheduler/node-gates.mjs` 与 `src/lib/pool/account-quota.mjs` 共 6 处改为“只有显式 `false` 才关闭”，与面板、默认配置和 VM 覆盖逻辑一致。
  - **验证**：新用例同时断言调度准入与 `AccountQuota` 在缺键时都会拦下，显式 `false` 仍会放行；两处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：未在真实部署上验证。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.090 — 2026-12-04 · 钉选 CRAGGemini 0.6.11，恢复默认 Gemini 载荷下载（#2794）

这一版只含 1 个合并（#2794）。

**这一版修复的部署问题（升级前请读）**：
- 2026-12-03 UTC 20:45 之后，0.6.10 及之前所有 Gemini 载荷（`payload-*-gemini-*`，包括 0.6.10、0.6.9、0.6.1、0.5.11）的 Release 都从仓库中消失，下载返回 404，原因不明；CRAG 载荷不受影响。v1.5.085–v1.5.089 默认钉选的 0.6.10 下载不到，新装和升级 Gemini 宿主时 `prepare-gemini` 会失败，v1.5.085 发版说明里给的回退点 0.6.9 也同样不可用。升级到本版即可恢复。

- **CRAGGemini 0.6.11 钉选（#2794）**：
  - **做了什么**：`deploy/payload.json` 的 Linux amd64 默认 Gemini 载荷改为 `payload-2026.12.04-gemini-0.6.11`（目前唯一存在的 Gemini 载荷 Release）。零密钥轮换，既有订阅与激活直接兼容。按作者说明，内核侧修复了 20 并发下热路径同步刷盘、持锁扫描 `/proc`、临时目录清理竞态、槽位许可泄漏与热路径同步 SQLite 阻塞（`antigravity-cli-proxy#46`）。
  - **验证**：用 `fetch-default-gemini.py` 从公开 Release 实际下载 5 个资产，逐个核对大小与 SHA-256，并取官方 agy 1.5.23 打补丁，结果为 `Verified Gemini payload 0.6.11`；摘要被改动一位时会被拒绝。合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：未在 Gemini 宿主上实际升级运行 0.6.11；内核改动只看了作者说明。如需回退，目前没有可下载的更早 Gemini 载荷。0.6.11 的 Release 是默认安装路径唯一的来源，必须保留，删除后默认安装与升级会再次失败。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只改了 `deploy/payload.json` 的 Gemini 默认钉选，随镜像发布；**无数据库迁移，无密钥轮换**。本发布不部署。

## 1.5.089 — 2026-12-04 · 保存无关设置时不再误报“槽 kernel 配置跳过或同步失败”（#2780）

这一版只含 1 个合并（#2780）。

- **设置保存的误报与无关同步（#2780，tianbocheng）**：
  - **根因**：一是 Claude kernel 配置同步把 Codex 槽也算进“跳过”，有 Codex 槽的实例保存任何设置都会弹出“N 个槽 kernel 配置跳过或同步失败”；二是设置页每次保存都提交整份配置，只改通知也会触发 kernel 同步和 Gemini 宿主热更新，还可能覆盖其他页面同时改的配置段。
  - **做了什么**：Codex 槽不再计入跳过数（记录丢失、真实写入失败仍会提示）；设置页只提交实际改动过的配置段，后端本来就是逐段合并，没提交的段保持不变。
  - **验证**：两处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过，web 类型检查与设置页测试全过。
  - **已知边界**：未在真实面板上点击验证提示文案。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与面板改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.088 — 2026-12-04 · Responses 引用失效不再封锁整个会话（#2777，Fixes #2508）

这一版只含 1 个合并（#2777）。

- **Responses 续接 ID 失效（#2777，修复 #2508，报告者 U4F5Va6c）**：
  - **根因**：上游以 400 报告 `previous_response_id` 失效时，有两个问题。一是措辞识别不全：``Invalid `previous_response_id`.`` 与 `Previous response with id '…' not found.` 都被归为“其他 400”。二是即使识别为“会话/响应引用 ID 已失效”，这一类也会把整个会话封锁 10 分钟。客户端在同一会话里去掉旧 ID、改发完整上下文来恢复（OpenAI Responses 的 `previous_response_not_found` 约定），也会被拒。实际触发链：Codex 的 WebSocket 首事件超时后回退 HTTP，仍带着旧 ID，收到 400 后整个会话被封。
  - **做了什么**：`src/lib/core/refusal-guard.mjs` 补齐这两种措辞；“引用 ID 已失效”这一类改为不封锁会话。原样带旧 ID 重试的请求仍会由上游返回 400。
  - **验证**：修复前在最新 `dev` 上复现了两种措辞都会封锁会话；恢复封锁、去掉新措辞三处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：HTTP 出口还没有为这类 400 补 `error.code=previous_response_not_found`，依赖这个错误码自动恢复的客户端仍需要自己去掉旧 ID；未经真实 Codex 客户端端到端验证。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.087 — 2026-12-04 · custom-os Docker 槽重启后不再因 bridge 目录权限起不来（#2774，Fixes #2773）

这一版只含 1 个合并（#2774）。

- **custom-os Docker 槽重启（#2774，修复 #2773，报告者 opgzs）**：
  - **根因**：crag-debian13 等 custom-os 内核的 Docker 槽，把 `/run/kin/bridge` 挂成 tmpfs 时没有指定 `mode=`。没有 `mode=` 时，runc 会让 tmpfs 根目录沿用已存在挂载点的权限。第一次启动时挂载点还不存在，tmpfs 是 1777，一切正常；但宿主的 `vms/<id>/run/` 下会留下一个 root:root、0755 的 `bridge` 空目录。之后每次启动，bridge 目录都是 0755 root:root，槽用户建不了 socket，crag-v2 报 `Permission denied (os error 13)`，面板显示 `kernel_down` / `runtime_start_failed`，「恢复服务」也修不好。
  - **做了什么**：`src/lib/vm/custom-os-runtime.mjs` 的 tmpfs 选项加 `mode=1777`，本机 Docker 槽与集群远端槽都用这个常量。tmpfs 是容器私有的，1777 带粘滞位，正是第一次启动时本来的权限。
  - **验证**：用真实 Docker 复现：修复前第二次启动写入失败；修复后挂载点已存在时仍然可写。去掉 `mode=1777` 时，本机与远端两条路径的测试各 1 例变红。合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **升级后**：存量槽位下次启动即恢复，不需要手动 `chmod` 宿主上的 `run/bridge`。之前按报告者的方法 `chmod 1777` 绕过的，保留不影响。
  - **已知边界**：未在 crag-debian13 镜像与真实 crag-v2 上做重启验证；未在集群远端节点上运行。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.086 — 2026-12-04 · 用户页新增「用户与虚拟机」目录（#2770，接管 #2748）

这一版只含 1 个合并（#2770）。

- **用户与虚拟机目录（#2770，接管 xidongyuandong 的 #2748）**：
  - **做了什么**：用户页新增「用户与虚拟机」页签，每个用户一行，列出他名下的全部虚拟机（含 Gemini 环境），带状态点和套餐徽章，点击可跳到虚拟机页。没有虚拟机的用户也会列出；归属用户已不存在的虚拟机单独成行；无归属的虚拟机放在最后的“平台”行。按用户分页（默认 50、最多 200），支持按用户名或虚拟机名 / ID / 邮箱搜索。新路由 `GET /api/panel/users/vms` 只对管理员开放，每个虚拟机条目只带白名单里的轻量字段，凭据不会经过这个接口。接管提交把新建的 Node 测试文件并入了已有文件。
  - **验证**：凭据透出、路由不可达两处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过，web 类型检查通过。
  - **已知边界**：未做页面截图验收；未在大规模用户和虚拟机数据上看分页性能。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与面板改动，随镜像发布；只读视图，**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.085 — 2026-12-04 · Rust 单一调度 SSOT 收敛、超时雪崩防护、SSE 快路径门禁与 CRAGGemini 0.6.10（#2766）

这一版只含 1 个合并（#2766）。

**这一版会改变的行为（升级前请读）**：
- **无绑定请求默认空闲优先（`unbound_idle_first_window_seconds = 3600`）**：在 `LeastInflightSwrr` 池中，新会话 / 无绑定请求在池内仍有空闲 `Active` VM 槽位时，默认跳过近 1 小时内有其他会话绑定或借用（`stand_in_node`）的槽位，避免挤掉活跃会话的提示词缓存；需要堆满单号的池可将该值设为 `0` 或用 `fill` 策略。
- **迁移与热排空改为权威快照失败闭合（Fail-Closed）**：槽位迁移、排空与集群热刷新必须从运行中的 `kin-scheduler` 获取实时快照确认 `claude_vm` / `codex_vm` 零在途租约；快照不可达时拒绝关停原槽（报 `migration_drain_unavailable`），不再仅凭本地 `vmInflight=0` 放行。
- **Linux amd64 默认 CRAGGemini 钉选升级至 `0.6.10`**（`payload-2026.12.04-gemini-0.6.10`）：延续既有发行公钥与载荷密钥（零密钥轮换，既有订阅与激活直接兼容），如需回退可将 `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 切回 `payload-2026.12.03-gemini-0.6.9`。

- **Rust 调度 SSOT、雪崩防护与流直通等价门禁（#2766）**：
  - **做了什么**：
    1. `StickyRouter` 切换为 `stateless: true`（仅做纯函数 key 提取，零 SQLite/PG `sticky_sessions` 读写）；面板仪表盘、路由视图与池快照统一接入 `fetchLiveSnapshot()`，实时展示 `claude_vm` 与 `codex_vm` 在途会话、队列深度与内存态冷却，且仅在 `isCompletelyUnavailable() === true` 时启用降级兜底；`FailoverRunner` 在 0 上游执行切号时保持 `attemptsRepo` `attemptNo` 严格单调递增。
    2. `kin-scheduler` 接入 `crag-v2` 动态并发上限（`runtime_max_concurrency`）与 `kernel_busy` 遥测准入；新增 `keep_pin_on_model_gate` 借号 `stand_in_node` 记忆（`session_stand_in_hit`）与 VM 槽位空闲优先调度；兼容合入超时雪崩防护（全冷节点 `probeOne` 跳过 `probe_in_flight`/`kernel_busy` 解除队头死锁、健康恢复重置过期 `node_cooldown_step = 0`、`NodeMutable` 锁内 `live_leases`/`committed_leases` 消除并发释放竞态、首包 `Timeout` 10s 模型级短退避与健康在飞流保护、已 `commit` HTTP 200 流尾包超时零节点冷却、Gemini `503 No capacity` 映射 5s `overloaded529`）。
    3. 在 `src/lib/protocol/handle-protocol.mjs` 导出并接线 `evaluateRawSseFastPathParity`，覆盖全部 10 项出站 SSE 状态变换阻断条件。
    4. 钉选 `CRAGGemini 0.6.10`（`dofastted/antigravity-cli-proxy#45` `048ec941`：修复主 worker `draining` 滞留与同 `agy_home` 双实例冲突，识别 `agy` 503/429 快速中止重试）并同步 `src/config/agy-acp-spec.json` 顶层键 `"thread"`（`keys=89`）。
  - **验证**：合进 `dc41bfb85` 的树上 Rust `cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace --locked`（157/157，含 64 轮双线程 `commit`/`release` 屏障竞态回归）全过；Node `biome`、490 个 `.mjs` `node --check`、`test:ci`（13/13）与 21 个关联单测套件全过；真实 `kin-scheduler` 子进程跑通 >2.1s 排队、瞬时超时保活与 `SIGKILL` 闭合；实拉远端 `payload-2026.12.04-gemini-0.6.10` 全部 5 个公开资产核对大小、SHA-256、Ed25519 签名与 `./craggemini --version`（`0.6.10`）通过。
  - **已知边界**：未在生产机 `ph24` 执行线上升级与真实 Google/Anthropic OAuth 流量验收。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：含 `bin/kin-scheduler` 内编二进制、Node 控制面与 Linux amd64 默认 `CRAGGemini 0.6.10` 载荷钉选更新（`payload-2026.12.04-gemini-0.6.10`，回退点 `payload-2026.12.03-gemini-0.6.9`）；**无数据库迁移，无密钥轮换**。本发布不部署。

## 1.5.084 — 2026-12-04 · 通知新增单账号与分组池 5h/7d 额度上限及恢复事件（#2720）

这一版只含 1 个合并（#2720）。

**这一版会改变的行为（升级前请读）**：
- **分组池额度事件默认开启**。已启用通知的实例升级后，会开始收到分组池 5h / 7d 额度触达与恢复的告警。不需要的话，在设置页「通知」里关掉对应事件。
- **重启后会重发一次**：分组池“触达”的去重状态只在内存里，每次重启或蓝绿切换后，每个已触达的池、每个窗口会再发一次。这和现有的“号池无可用”通知行为一致。

- **额度通知（#2720，tianbocheng）**：
  - **做了什么**：新增单账号 5h / 7d 额度触达与恢复事件，以及分组池额度事件。分组池支持三种判定口径：仅硬受限、受限比例、可接单成员下限。由好变坏才发、冷却按账号或池区分、恢复要看上一轮状态。监控沿用现有 leader 任务，多实例不会重复发送。通知审计按池区分。
  - **验证**：用真实迁移建出的库和真实分组池仓库，经监控循环跑通分组池事件。评审中发现初版生产接线调用了不存在的方法，导致分组池事件永远不会触发，已修复并补上能拦住它的用例。阈值、边沿、冷却、恢复、接线、审计指纹等回退验证都被拦下。合进最新 `dev`（含钉钉通道）的树上 `test:ci` 全过、通知关联测试全过，web 类型检查与设置页测试全过。
  - **已知边界**：未向真实通知渠道发送。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与面板改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.083 — 2026-12-04 · 原生登录等待授权时不再被空闲代理断开（#2753，接管 #2739）

这一版只含 1 个合并（#2753）。

- **原生 Claude 登录终端（#2753，接管 xidongyuandong 的 #2739）**：
  - **根因**：原生登录等待人工授权期间终端没有任何输出。中间的反向代理按空闲超时切断 WebSocket 后，就无法再往原来的 TTY 输入授权码。
  - **做了什么**：`src/lib/vm/slot-shell.mjs` 只对登录会话每 5 秒发协议级 ping，浏览器会自动回 pong。连续 3 个周期没有 pong 就回收这条连接，沿用既有的 TTY、token、登录占用清理。普通终端行为不变，不新增应用消息或环境变量。接管提交把新建的测试文件并入了已有文件。
  - **验证**：不发 ping、无响应不回收、关闭时不清定时器，三处回退验证都被拦下。合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：未经真实空闲代理与真实 OAuth 验证；如果代理会过滤 WebSocket 控制帧，本修复无效。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.082 — 2026-12-04 · 以 - 开头的槽位 ID 也能生成计算机身份（#2738）

这一版只含 1 个合并（#2738）。

- **槽位计算机身份（#2738，xidongyuandong）**：
  - **根因**：控制面调用 kin-computer 时用 `--vm-id <ID>` 两段传参；以 `-` 开头的合法槽位 ID（如 `-probe`、`--1-lisa-69552171`）会被当成另一个选项，kin-computer 报 `argument --vm-id: expected one argument`，这类槽位建不出身份。
  - **做了什么**：`src/lib/identity/slot-computer.mjs` 改用 `--vm-id=<ID>`。
  - **验证**：用钉选的真实 kin-computer 二进制实跑：问题 ID 分开写失败、等号写法成功；普通 ID 两种写法生成的身份完全相同，已有槽位不受影响。改回原写法时 7 例变红。合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：未在真实宿主上用这类 ID 新建槽位并启动客机。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.081 — 2026-12-04 · Gemini 工具参数在别名与 namespace 之间往返不再被改坏（#2691）

这一版只含 1 个合并（#2691）。

- **Gemini 工具参数与身份（#2691，DNAlec）**：
  - **根因**：客户端工具经 CRAGGemini 往返时，有几处会改坏参数或身份：
    - 桥接别名（客户端自己声明的 `toolSummary` 与 agy 注入的同名参数）在部分路径不还原或撞名；
    - namespace 工具与同名的点号工具被合成一个声明；
    - Responses 流里分片到达的参数没有缓冲；
    - 历史调用按当前 schema 而不是当时的 schema 改名。
  - **做了什么**：
    - 别名在声明、历史、响应三处一致地改名和还原；namespace 与点号名分开声明；Responses 流式参数按调用缓冲后再写出；
    - 工具身份按 `id` / `call_id` 校验，真正的冲突（id 与 call_id 交叉错配、同一 id 换了 name 或 namespace）返回 502，流式下为流内错误帧，此前会静默放过；
    - 终止帧中顺序重排的项（CRAGGemini 固定按“推理 → 搜索 → 文本 → 工具”拼最终 output）不会被当成冲突。
  - **验证**：按 CRAGGemini 0.6.9 真实输出顺序构造了 48 组探针，全部 200，参数与 `dev` 逐字段一致；127 条真实抓包与基线语料新旧输出 0 差异；三轮评审共做 22 处回退验证，全部被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **兼容性**：
    - 根上用 `allOf` / `$ref` / `anyOf` 组合声明的工具保持降级可用；
    - 历史参数同时带 `toolSummary` 和未声明的别名键时，与此前一样原样透传；
    - 内置调用项（`apply_patch_call` 等）的输出形状不变。
  - **已知边界**：未经真实 worker 端到端。理论上，并发请求改写同一个工具名映射时，可能误报身份冲突，目前没有实证。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.080 — 2026-12-04 · 通知新增钉钉群机器人通道（#2710）

这一版只含 1 个合并（#2710）。

- **钉钉群自定义机器人通知（#2710，tianbocheng）**：
  - **做了什么**：设置页「通知」新增钉钉通道（默认关闭），支持可选加签与 @所有人，与飞书、企业微信并列。webhook 地址必须是 `https://oapi.dingtalk.com/robot/send?access_token=…`，保存、发送、就绪判断时各校验一次，不跟随跳转。面板读取不回传 webhook 与加签密钥的明文，留空保留旧值，可单独清除密钥。钉钉返回 `errcode` 非 0 一律算发送失败，对常见错误码（签名、IP 白名单、关键词、频率）给出固定提示，不回显钉钉原文与地址。
  - **验证**：白名单、二次校验、签名、脱敏、错误码判失败、不跟随跳转等 11 处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、通知关联测试全过，web 类型检查与 web `test:ci` 全过。
  - **已知边界**：未向真实钉钉群端到端发送。未映射的错误码、连接失败的文案脱敏、非管理员访问路由设置，这三处当前实现正确，但没有用例钉住。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与面板改动，随镜像发布；新通道默认关闭；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.079 — 2026-12-04 · Claude 临界带不再把同账号热续写误判为大额冷请求（#2726）

这一版只含 1 个合并（#2726）。

- **Claude 额度临界带的大额冷请求保护（#2726，Gitforxuyang）**：
  - **根因**：准入用选槽前解析的出站会话 ID 查缓存前缀，成功轮次却按选槽后实际使用的出站会话 ID 记录。`outbound_session=rebuild` 下两者不同，长会话的下一轮被判为 `first_turn`，整段历史按冷输入计，账号进入 5h/7d 临界带时，只追加一句话也会收到本地 429 `quota_guard_request_too_large`。
  - **做了什么**：成功轮次且上游报告的缓存读取达到阈值时，进程内保留一条证据（同租户、同公开会话、同模型、同池配置、同账号，5 分钟有效）。下一轮原判首轮且超阈值时，核对模型、工具、system 与历史前缀，按“上一轮未命中缓存部分 + 新增消息”重估，低于阈值才放行。没有证据、证据过期、前缀断裂或新增内容本身过大时，保留原判定。无配置、数据库或出站格式变更。
  - **验证**：从 `/v1/messages` 入口重放两轮：修复前第二轮被拦，修复后同账号放行，换账号、换 Key 仍被拦。6 处回退验证被拦下。合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：证据只在本进程内，多实例时其他实例按原判定处理（偏保守）。记录证据时“必须是成功终态”这一条没有单独用例。未在真实临界带账号上验证。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.078 — 2026-12-03 · 脱敏 409 标为不可重试，并说明该怎么处理（#2715，Refs #2673）

这一版只含 1 个合并（#2715）。

- **内容脱敏的 409（#2715）**：
  - **根因**：Go helper 对脱敏冲突回纯文本 409；`redactionResult` 只给 413 带 `details:{retryable:false}`，409 没有，签名历史的 409 对外只有一个内部码当 `message`。调用方与中继看到的是没有终态标记、看不出该做什么的 409，同一份请求被反复重发（#2673 里同一会话 6 次；换槽也没用，脱敏发生在选槽之前）。
  - **做了什么**：`src/lib/transport/go-worker-client.mjs` 让 `redaction_*` 的 409 也带 `retryable:false`（非 strict 透传下对外给 `x-should-retry: false`）；`redaction_signed_history_requires_reset` 的 `message` 换成可操作的说明（原样重发无效，新建会话，或让管理员调整脱敏规则 / 放行名单）。设置页「内容脱敏」说明补一句：已带签名 thinking 的会话开启后命中规则会返回 409，需要新建会话。
  - **验证**：新用例在修复前红；409 不终态、不换文案两处回退验证都被拦下；Go helper 只有签名历史返回 409，其余 503 不受影响；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：不暴露命中类别或位置（要改 helper 线协议、削弱隐私边界），#2673 保持打开；对外 `code` 仍是 `upstream_error`；未用真实 Go helper 二进制验证。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与面板文案改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.077 — 2026-12-03 · Gemini 归一化把 tool_result 里的 tool_reference 折成文本（#2717，Refs #2672）

这一版只含 1 个合并（#2717）。

- **Gemini 工具结果里的 tool_reference（#2717）**：
  - **根因**：Claude Code 的 ToolSearch 结果是 `tool_result{content:[tool_reference…]}`。IR 路径会把它折成文本，但 `internal_anthropic_wire_v1` 走的 `canonicalizeInboundForAntigravity` 对没有 `text` 的子块原样放行；CRAGGemini worker 的 `tool_result` 不接受 `tool_reference`，返回 400。#2672 的报告者观察到这个 400 会让客户端关闭 ToolSearch、改为一次性发送全部工具，进而踩进 agy 的工具预算。
  - **做了什么**：`src/lib/gemini/prompt-normalizer.mjs` 把带字符串 `tool_name` 的 `tool_reference` 折成 `Tool reference: <name>` 文本块，与 IR 路径一致，并计入孤儿 tool_result 摘要；其余子块不变，二次归一化幂等。
  - **验证**：新用例在修复前红；不折平、不写回摘要两处回退验证都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：不处理 `resource_link`（没有线上形状证据）；未经 worker 端到端确认 400 消失；#2672 的主因（agy 工具预算钩子只认 agy 1.5.9）在闭源 CRAGGemini，已登记闭源队列，本版不解决，issue 保持打开。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.076 — 2026-12-03 · debug 请求日志不再丢响应状态与响应头（#2716）

这一版只含 1 个合并（#2716）。

- **debug 请求日志（#2716）**：
  - **根因**：`tapResponse` 只在 `'finish'` 事件里记录状态码与响应头；而落盘逻辑只要 `res.writableFinished` 为真就立即写，这个标志在 `end()` 刷进 socket 后先变真，`'finish'` 要晚一拍，于是 debug 记录里 `response.status` / `response.headers` 偶发为 `null`。#2484 把落盘统一到这条路径之后，`native-handoff` 的 `#1845` 用例在 `dev` 上一直红（LESSONS 记作“根因未定位”）。
  - **做了什么**：`src/lib/admin/request-log.mjs` 在 tapped `end()` 返回后立即抓取状态与头，`'finish'` 时仍再抓一次；不改落盘时机、字段与脱敏。
  - **验证**：Node 22 容器里 `origin/dev` 上 `#1845` 红、合并树上 71/71；去掉 `end()` 后的抓取，新用例与 `#1845` 都变红；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：`'finish'` 时的兜底抓取没有单独用例。
- **已知基线红减少 1 项**：`native-handoff` 的 `#1845` 由本版修复。
- **仍然存在的已知基线红**：`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.075 — 2026-12-03 · Gemini 采样参数“接受并剥离”的兼容回归测试（#2729，接管 #2692）

这一版只含 1 个合并（#2729）。

- **Gemini 采样参数兼容回归测试（#2729，接管 DNAlec 的 #2692）**：
  - **背景**：#2692 最初想把采样参数透传给 CRAGGemini；评审确认当前钉选的内核并不执行这些参数，作者撤回了全部生产改动，只保留回归测试。
  - **做了什么**：只加测试，生产代码零改动。锁定网关现有行为：Gemini 入口的 `maxOutputTokens` / `temperature` / `topP` / `topK` / `stopSequences`（含 0、小数、越界、数字字符串、空停止词、非对象等形状）在 raw / Gemini wire 上都被接受并剥离，不产生新的 400；图片、thinking 与网关本地的长度 / 停止词 / schema 约束保持；Chat `stop: [""]` 在双向故障转移中行为一致。接管提交把新建的测试文件并入已有文件。
  - **验证**：Node 与 Python 三处剥离点各临时透传一个参数，都被拦下；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过。
  - **已知边界**：不验证闭源 CRAGGemini 对采样参数的执行效果。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有测试改动，无运行时变化；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.074 — 2026-12-03 · 关机后改编号不再误报运行中，Docker 出错时拒绝（#2689）

这一版只含 1 个合并（#2689）。

- **槽位关机后改编号（#2689，tianbocheng）**：
  - **根因**：#2460（v1.5.014 起）后，关机路由在 `stopSlot` 之后重读 `vm.json` 只写了 `status`，没写 `runtime.stopped`；改编号检查把 `runtime.stopped === false` 当成运行中，关过机的槽位也改不了编号。
  - **做了什么**：面板关机与 AFO `/restart` 停槽后落盘 `runtime.stopped: true`；存量“已关机但标记仍为 `false`”的记录改为实查 Docker，容器不存在才放行，`docker inspect` 出错返回 409 `container_inspect_failed`，不放行。
  - **验证**：3 个新用例在 dev 上全红；合进最新 `dev` 的树上 `test:ci` 全过、关联测试全过；Docker 出错放行、AFO 路径不落盘两处回退验证都被拦下。
  - **已知边界**：未在真实 Docker daemon 出错的宿主上复现。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.073 — 2026-12-03 · Gemini 已输出内容后以“无效输出”失败时，下一次请求重置会话（#2724，对应 #2686）

这一版只含 1 个合并（#2724，修复 issue #2686 中属实的部分）。

- **失败后的会话清理（#2724）**：
  - **根因**：`src/lib/gemini/scheduler.mjs` 在已向客户端输出内容后失败时，只对超时清理粘性会话绑定与工具续接；以 `gemini_inference_invalid_output` 结束（且 worker code 不是 `partial_output_nonretryable`）时不清理，下一次请求会回到一个持有不完整回合的 ACP 会话。受影响的形状包括：思考后返回空流、思考后误调被禁内置工具、可见文本后返回异常的工具调用。
  - **做了什么**：已输出后的 `gemini_inference_invalid_output` 与已输出后的超时走同一套清理（作废会话绑定并标记待重置，清掉本次工具续接）。已输出后的失败本来就是终态，只影响下一次请求选哪个会话；代价是这类失败之后的下一次请求不复用原生会话。
  - **验证**：用 CRAGGemini 真实错误帧形状经调度器入口的用例，三种形状在修复前都会回到原会话、修复后全部重置；未输出时的可重试失败与正常结束不受影响。合进最新 `dev` 的树上 `test:ci` 全过，关联测试除容器缺 python3 的假红外全过；6 处手破都被拦下。
  - **已知边界**：#2686 报告的“同一空闲超时被记成两种错误码”根因在闭源 CRAGGemini（有可见输出时把原错误码改写掉），已登记闭源队列，本版不改对外错误码。历史上手动保存的 `gemini.pool.idle_timeout_ms = 60000` 不会被自动迁移（它从来不是默认值），大工具参数场景建议手动调到 180000 或更高。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.072 — 2026-12-03 · 没有 agent-id 请求头的 Claude Code 子代理不再和主线程挤同一个会话（#2713，接管 #2666）

这一版只含 1 个合并（#2713，接管外部贡献者 @Niutopia 的 #2666，保留其提交并加 1 个修正提交）。

- **子代理会话身份（#2713）**：
  - **根因**：Claude Code 子代理请求丢了 `x-claude-code-agent-id` 头时，调度用的会话号和主线程相同，子代理与主线程挤进同一个会话队列，容易排队超时。
  - **做了什么**：`src/lib/identity/identity-rewrite.mjs` 识别计费行里的 `cc_is_subagent=true;` 标记，给这类子代理派生独立会话号。修正提交把标记判断限定在计费行本身（与出站侧去掉标记的规则一致），避免计费行之后的正文里出现同样字面量时把主线程误判为子代理；并保证去掉标记后调度会话号与出站会话号一致。
  - **验证**：合进最新 `dev` 的树上 `test:ci` 全过，关联测试失败项与 dev 一致；修正后 4 处关键手破全部变红；同一子代理连续 6 轮会话号不变，主线程会话号与缓存前缀不受影响。
  - **已知边界**：两个首条指令完全相同、都没有请求头的子代理会共用一个会话。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.071 — 2026-12-03 · Telegram 通知直连改走 IPv4，失败时保留底层网络原因（#2699）

这一版只含 1 个合并（#2699）。

- **Telegram 通知发送（#2699）**：
  - **根因**：直连 Telegram 时用的是原生 fetch，部分宿主能解析 Telegram 的 IPv6 地址但 IPv6 TLS 连接超时，通知间歇性失败且只留下 `fetch failed`，看不出原因；读取响应体失败时还会被吞掉、误记为发送成功。
  - **做了什么**：`src/lib/admin/notify/telegram-client.mjs` 默认发送统一用 node-fetch，未配置代理时走 IPv4 HTTPS agent，显式的 HTTP/HTTPS/SOCKS 代理照旧；请求与响应体读取限时 10 秒；响应体读取失败不再记为成功；网络错误保留白名单内的底层错误码，bot token 与代理凭据仍然脱敏。不增加重试，不改配置结构。
  - **验证**：作者在授权的 AFO 部署上实测 IPv4 TLS 约 300ms 成功、IPv6 TLS 6 秒超时；合进最新 `dev` 的树上 `test:ci` 全过，通知关联测试全过；两处回退验证（恢复原生 fetch 分支、恢复吞掉响应体错误）都被拦下。
  - **已知边界**：只在一类宿主上实测；没有覆盖仅有 IPv6 出口的宿主（这类宿主未配置代理时会连不上 Telegram）。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.070 — 2026-12-03 · 本地单测默认并行运行，长的先跑（#2707，接管 #2613）

这一版只含 1 个合并（#2707，接管外部贡献者 @panjinhe 的 #2613，保留其提交并加 1 个修复提交）。**只改测试运行器，没有运行时行为变化**。

- **并行运行单测（#2707）**：
  - **做了什么**：`scripts/run-isolated-tests.mjs` 默认按可用 CPU 与内存并行运行单测文件，按历史耗时长的先跑；`CI=1` 时仍串行，`VM2API_TEST_CONCURRENCY` 优先级最高；`test:e2e` 仍串行。Node 22 容器里 `test:ci` 从约 95 秒降到约 25 秒。
  - **修复提交**：原实现用“当前有没有文件在跑”判断能否突破内存保留量，但文件要等调用方 `await` 后才登记，所以可用内存不足时所有 worker 第一轮会同时绕过内存保护（模拟可用 3 GB 时 3 个文件同时在跑）。改为判断与登记同步完成，低内存时同时只跑 1 个文件。
  - **验证**：`test:ci` 自动并发连跑多次均全过；全量单测的失败集合是 dev 串行结果的子集（均为容器环境缺 python3 / `ss` / KVM 工具等）；修复提交的 3 处手破都会变红。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只改测试运行器、`package.json` 的 `test:e2e` 脚本与 README；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.069 — 2026-12-03 · 查找 kin-egress 进程改为一次 grep，扫描从约 200ms 降到约 5ms（#2610）

这一版只含 1 个合并（#2610，外部贡献者 @panjinhe）。

- **egress 进程扫描（#2610）**：
  - **做了什么**：`src/lib/vm/egress.mjs` 查找 `kin-egress` 进程时，原来对每个进程起一次 `tr | grep`，改为一次 grep 扫完。本机 251 个进程时单次扫描从 196ms 降到 5ms。后面的 `ownsEgressProcess` 判定未改。
  - **验证**：GNU grep 3.11 与 busybox 1.37 下，9 种真实 cmdline 形状（argv0、出现在后续参数、换行符之后、改名为 `kin-egress-next`、可执行文件已删除、无关进程等）新旧命中集合完全相同；合进最新 `dev` 的树上 `test:ci` 全过，关联测试失败项与 dev 逐条相同（容器缺 `ss` / `ip`）；2 处手破都被拦下。
  - **已知边界**：只在本机与容器验证，未在生产宿主上对比。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.068 — 2026-12-03 · Gemini host 连接重试间隔可由环境变量配置；测试不再白等重试（#2612）

这一版只含 1 个合并（#2612，外部贡献者 @panjinhe）。

- **连接重试配置（#2612）**：
  - **做了什么**：`src/lib/gemini/host-client.mjs` 新增环境变量 `KIN_GEMINI_HOST_CONNECT_RETRY_MS`，可配置连接 Gemini host 失败时的重试间隔；**不设置时生产默认值不变**。测试 harness 设为 `none`，没有 Gemini host 的网关测试不再白等重试（例如 `api-key-overlimit-http` 54.7s → 36.0s）；原有“重启窗口内恢复”的用例仍覆盖重试路径。
  - **验证**：合进最新 `dev` 的树上 `test:ci` 全过，关联测试结果与 dev 一致；4 处手破拦下 3 处（`none` 不生效、非法值不回落默认、默认参数不读环境变量）。
  - **已知边界**：传入非数组值时的回落分支没有用例；新环境变量暂未写进 README / `.env.example`。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）改动，随镜像发布；生产默认行为不变；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.067 — 2026-12-03 · 单测里的代理 geo 查询不再联网（#2611）

这一版只含 1 个合并（#2611，外部贡献者 @panjinhe），**只改测试，没有运行时行为变化**。

- **测试离线化（#2611）**：`proxy-geo`、`afo-runway`、`wu3a-identity-tz` 的用例没有注入 geo 查询函数，联网环境下会真的去查，单个文件要跑几十秒到近 3 分钟。现在注入返回同样失败形状的假函数；这些用例用的本来就是不可达地址，没有断言依赖真实 geo 结果。
  - **验证**：联网本机耗时 `afo-runway` 167.9s → 9.5s、`proxy-geo` 67.6s → 7.1s、`wu3a-identity-tz` 34.6s → 4.0s，改前改后都全部通过；离线 Node 22 容器 8/8、15/15、6/6。让 `proxy-pool` 忽略注入的函数后耗时退回 37.7s，说明注入确实在被执行的路径上。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只改测试；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.066 — 2026-12-03 · Gemini 工具描述规则测试不再受机器负载影响（#2614）

这一版只含 1 个合并（#2614，外部贡献者 @panjinhe），**只改测试，没有运行时行为变化**。

- **固定时钟（#2614）**：`gemini-tool-description-rules` 的部分用例依赖真实墙钟，机器繁忙时会随机失败。改为固定时钟；预算相关的用例（注入时钟的超时、真实墙钟下截断多项式回溯）都保留，字节上限与匹配数上限两处在时钟固定时仍断言 `budget_exceeded`，比原来更严格。
  - **验证**：模拟进程被挤占时 dev 上 3 例失败、PR 上 7/7；Node 22 容器连跑 5 次每次 7/7；3 处手破都被拦下。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只改测试；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.065 — 2026-12-03 · Codex 上游 503 过载在同号重试耗尽后可以切号（#2693）

这一版只含 1 个合并（#2693，外部贡献者 @tianbocheng）。

**这一版会改变的行为（升级前请读）**：
- Codex 上游返回 503 `server_is_overloaded` / `overloaded_error`（以及 500/502/504 带 `server_is_overloaded`）时，同号重试用完后会换账号继续，而不是直接返回 429。受现有预算约束：出厂默认（同号重试 3 次、总尝试 12 次）下，全局过载时最多 3 个账号 × 4 次上游调用后才返回 429（此前是 1 个账号 × 4 次）。

- **Codex 过载切号（#2693）**：
  - **根因**：`classifyCodexFailure`（`src/lib/pool/codex-slot-pool.mjs`）把这类过载判为“可同号重试、不可切号”，同号重试用完就返回 429，号池里其他有空闲的账号用不上。
  - **验证**：新用例在修复前失败（返回 429，期望 200）；合进最新 `dev` 的树上 `test:ci` 全过，关联测试全过；5 处手破（逐个去掉正则里新增的过载码）都被拦下。用 Codex Responses 两种真实错误帧（`error` / `response.failed`）经 go-worker 包装后的形状确认新分支在生产里能走到；已输出部分内容后遇到过载不会切号，也不会重复输出。
  - **已知边界**：每次切号都会上报 `overloaded529`，调度器会给对应账号冷却（15s–300s 阶梯），全局过载期间单个请求最多会冷却 3 个账号，未用真实调度器验证。Codex 路径本来就不读 #2680 的 `max_accounts_per_request`（该上限只针对 Claude 号池），这是早已存在的差异，本版未改。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.064 — 2026-12-03 · Responses 嵌套 `tool_choice` 保留工具的命名空间（#2690）

这一版只含 1 个合并（#2690，外部贡献者 @DNAlec）。

- **Responses 嵌套 `tool_choice` 的 namespace（#2690）**：
  - **根因**：`src/lib/gemini/prompt-normalizer.mjs` 处理兼容写法 `{function: {name}, namespace}` 时，重建的 `tool_choice` 丢了 `namespace`，下游按命名空间解析工具的逻辑因此对不上调用方指定的工具。
  - **做了什么**：重建时保留 `namespace`（8 行源码改动），新增 3 个用例。
  - **验证**：3 个新用例在修复前全红；合进最新 `dev`（已含 v1.5.063）的树上 Node 22 容器 `test:ci` 261/261，关联测试除已知容器偶发外全过；2 处手破都被拦下。
  - **已知边界**：CRAGGemini 0.6.9 解析 `tool_choice` 时只取工具名，本版不改变这一点；没有对真实 CRAGGemini 端到端回放。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.063 — 2026-12-03 · 分组池页「继承全局」的 Codex 成员显示真实并发上限（#2688）

这一版只含 1 个合并（#2688，首次贡献者 @coder-zkl1988，对应 issue #2687）。

- **分组池成员的 Codex 并发显示（#2688）**：
  - **根因**：面板创建分组池处理器时没有注入 `getVms`，`loadVms` 每次直接 `listVms(project)` 且不带路由配置，`summarizeVm` 拿不到全局 Codex 配额，对「继承全局」的成员退回内置默认值 2。所以 `GET /api/panel/pools` 里这些成员的 `max_concurrency` 恒为 2，与 `/api/panel/vms` 和调度器的实际行为不一致。
  - **做了什么**：`src/lib/admin/scheduler-pools-routes.mjs` 读取槽位时带上路由配置。只影响面板显示，不改调度。
  - **验证**：新用例在修复前失败（期望 4、实际 2）；合进最新 `dev` 的树上 `test:ci` 261/261，关联 6 个文件 55/55；两处手破（不带路由参数、构建上下文时不传路由）都被拦下。
  - **已知边界**：新用例放在单独的测试文件里，后续可并入 `scheduler-m1b-pools-api.test.mjs`。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.062 — 2026-12-03 · JEV 风控拦截不再伪装成 429 号池过载（#2697）

这一版只含 1 个合并（#2697）。

**这一版会改变的行为（升级前请读）**：
- **风控命中的状态码由 429 改为 400**，且不再带 `Retry-After`。此前设备 / 会话封禁、`jev:distill` 会话封锁、单次拦截都返回 `429 pool_overloaded`（“号池负载过高”），NewAPI 等中转会把它当成容量问题持续重试。现在：
  - 设备 / 会话被封禁（临时或永久）→ `400 refusal_guard`，会话封禁使用后台「商业 400 提示」的文案；
  - `jev:distill` 首次命中 → 后台配置的蒸馏回复（状态码 / code / 文案按配置），同会话后续请求 → `400 refusal_guard`；
  - 单次拦截（含未达封禁线的临界拦截）与兜底 → `400 policy_blocked`。
- **真实的号池耗尽、排队、限流仍是 429**，不受影响。依赖“风控 = 429”做重试判断的下游需要调整。

- **风控拦截的返回（#2697）**：
  - **做了什么**：`src/lib/protocol/intercept-gate.mjs`、`unified-pre-dispatch.mjs`，删除 `src/lib/core/errors.mjs` 里伪装用的 `makePolicyOverloadError` / `retryAfterFromExpiry`；同步 `docs/API.md`、`docs/PANEL_API.md`。设备封禁返回的 `details.ban_reason` 是原有行为，未改。
  - **验证**：Node 22 容器 `test:ci` 261/261；引用被改模块的 31 个测试文件除已知基线红外全过。作者 6 处回退验证均被拦下。合并前修正了 `test:ci` 里一条仍断言旧 429 的用例（PR 的 CI 因它失败）。
  - **已知边界**：未做线上灰度；作者依据 `ph24` 只读查询确认被伪装的 12 条 `policy_blocked` 正是这一路。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.061 — 2026-12-03 · 代理池页可检测各代理到 `api.anthropic.com` 的连通性（#2700）

这一版只含 1 个合并（#2700）。

- **代理到 Anthropic 的连通性检测（#2700）**：
  - **做了什么**：代理池页新增经代理对 `api.anthropic.com:443` 的带证书校验 TLS 握手检测，单条与批量都可触发，结果以徽章显示（偏慢阈值 1000ms）。节点本机行经该节点的出口检测。结果只在内存里、只做展示，**不影响代理的健康判定、调度和排序**，不落库，不进定时探测。新增 `POST /api/panel/proxies/...` 检测接口，仅管理员可用。
  - **验证（作者验收评论）**：Node 22 容器相关 88/88，`test:ci` 通过，引用 `ProxyPool` 的 57 个测试文件 815/815；前端 `tsc` / `eslint` / `prettier` / `vite build` 通过，代理相关 vitest 172/172；后端与前端各十余处手破均被拦下。经本机代理对真实 `api.anthropic.com` 实测握手，调用前后代理的健康字段逐项不变。
  - **已知边界**：节点本机行没有用真实节点和真实 SSH 通道验证；1000ms 阈值只有一个出口的数据，未用生产代理校准；浏览器截图验收是在加入“节点行 / 1000ms 阈值”之前做的；少数防护分支（凭据过长、响应头过大、无状态行）没有用例。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：控制面（Node）与前端改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.060 — 2026-12-03 · 通知日报 / 周报 / 月报的统计不再一直是 0；静默时段后补发告警；投递列表翻页不丢记录（#2694，接管 #2656）

这一版只含 1 个合并（#2694，接管外部贡献者 @Niutopia 的 #2656，保留其提交，另加 1 个合并 dev 的提交与 1 个修复提交）。

**这一版会改变的行为（升级前请读）**：
- **通知报表里的请求数、费用、错误数、SLA 开始有真实数字**。v1.5.052–v1.5.059 这些值一直是 0（见下），升级后第一份日报会突然出现真实数据，基于错误率 / 429 / 5xx 的阈值告警也会开始按配置触发。
- **静默时段内被拦下的告警，如果异常持续到静默结束，会补发一次**。此前会被当成“已发过”而永远不再发出。

- **通知周期统计（修复提交）**：
  - **根因**：统计 SQL 用 `WHERE u.ts >= ?` 过滤 `usage_logs`，而迁移 017 早已把这一列改名为 `created_at`。查询每次都报错（SQLite `no such column: u.ts` / PG `column u.ts does not exist`），错误被吞掉后返回全 0。#2642 的用例用的是手写的 `usage_logs` 表（带 `ts` 列），所以没测出来。
  - **做了什么**：过滤列改为 `created_at`；手写测试表与生产表对齐；新增一条跑全部迁移、用真实表结构的用例。
- **#2656 的三处修复**：
  - 静默时段：只有真正发出过的事故才进入去重 / 冷却判断，静默期内被拦下的事故在静默结束后若仍存在，正常补发一次（`noise-engine.mjs`）。
  - 快照查询：日报 / 周报 / 月报预览最多扫 30 天的统计改走 PG 原生异步连接池或 SQLite 读线程，不再阻塞主线程；缺少 `slot_identities` 等可选表时不再整体归零；按 `usage_logs.upstream_type` 归属走 API 渠道的非标准模型名（`snapshot.mjs`）。
  - 投递列表：游标改为“时间 + id”，同一巡检时刻写入的多条记录跨页不再漏读，旧的纯时间游标仍兼容（`notify-audit-repo.mjs`）。
- **验证**：Node 22 容器 `test:ci` 261/261；通知关联测试与 PG 测试共 86/86（真实 PostgreSQL 18，0 跳过）。在真实迁移建出的 SQLite 与 PG18 库上，修复前统计全 0、修复后数字正确；复合游标在两种库上都完整翻页。过滤列改回旧名会有 3 例变红。
- **已知边界**：没有用真实 Telegram 发送报表验证。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.059 — 2026-12-03 · Claude 账号总数硬上限与拒答终止；Anthropic 采样参数对齐（#2680、#2681）

这一版含 2 个功能合并：#2680（账号总数硬上限与拒答终止）和 #2681（接管外部贡献者 @Niutopia 的 #2640，保留其两个提交并加 1 个测试修正）。

**这一版会改变的行为（升级前请读）**：
- **Claude 号池**：单次请求最多使用 3 个实际执行过的账号（包含首号），Web「单请求账号总数」可设为 1–3 个。旧的 `0` 不再解除限制；账号总数或切号次数达到上限后，不再申请新账号租约，返回最后一次错误。准入失败不占实际账号数，同号重试仍有独立预算。
- **上游 `refusal_guard`**：直接终止，不修复重试、不切号、不冷却账号；拒答码优先于正文中的签名修复和组织禁用提示。
- **cli-node 路径与非透传的 Anthropic API 通道**：请求最终带着开启的 thinking（`enabled` / `adaptive` / `between_tools`）时，调用方的 `temperature` 会被改成 1，`top_p` / `top_k` 会被去掉。此前这两条路径不做这一步，上游会直接回 400。不带 thinking 的请求（包括只带 `effort`）保持原样。
- **顶层 `effort`**：发往上游前会搬进 `output_config.effort`（已有 `output_config.effort` 时以它为准），不再原样发出被上游拒绝。
- **非透传的 Anthropic API 通道**：补上与其他出站路径相同的清洗（去掉模型不支持的 `effort`，按模型规范化 thinking）。配置为透传的通道不受影响。

- **账号总数硬上限与拒答终止（#2680）**：
  - **做了什么**：Web 配置 `failover.max_accounts_per_request` 为统一设置来源，保存后热重载；后端校验 1–3 的范围并兼容旧配置。`max_account_switches` 改为严格切号上限，未试账号不能绕过。补齐 `refusal_guard` 及其上游错误码来源的优先分类。
  - **验证**：Node 22 核心关联 227/227、后端核心 CI 261/261；前端核心与关联 123/123，类型检查、构建、修改文件 lint 与格式检查通过。5 项关键回归回退修复后失败、恢复后通过。与 #2663 预合并无文本冲突。
  - **已知边界**：未做真实面板交互、生产推理、全量 E2E 或 ARM64 验收；全库 lint 的 17 个既有错误位于未修改文件。该 PR 合并时基线因并发合入 #2681 而变化，最终集成树的补验记录见 #2680。
- **采样与 thinking 对齐（#2681）**：
  - **根因**：`gateCragBody` 只在 print 路径对齐采样，cli-node 上 `ensureOfficialPrintThinking` 注入 adaptive thinking 后，调用方的 `temperature: 0.7` 原样发出，上游 400；采样类修复的重试在 cli-node 上也不生效。cli-hop 把“任何修复”都当成 thinking 修复，跳过了 thinking 注入。顶层 `effort` 在官方 Messages 与 cli-node 路径上被直接删除或原样发出。
  - **做了什么**：`go-worker-client.mjs`、`handle-protocol.mjs`、`anthropic-messages.mjs`、`kernel-request.mjs`、`api-protocol.mjs`、`log-fields.mjs`、`anthropic-policy.mjs`（仅注释）。作者原版还有“只给 `effort` 也锁采样”，与 Anthropic API 文档不符（Opus 4.6 / Sonnet 4.6 省略 `thinking` 即不思考，采样参数合法），评审后已去掉。
  - **修正提交**：`zero-retry-contract` 仍按旧含义断言“每次修复重试都标记 repaired”，合入后红 2 例（不在 `test:ci`）；核对后确认是断言过时，改为只对涉及 thinking 的修复（prefill、signature）期望为真。
  - **验证**：合进最新 `dev` 的树上 Node 22 容器 `test:ci` 261/261；引用改动模块的 87 个测试文件除已知基线红外全过。手破 6 处拦下 5 处。
  - **已知边界**：预构建信封（Codex 路径）透传 `dropSampling` 这一处没有用例。没有对真实上游回放。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：包含控制面（Node）与 Web 改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.058 — 2026-12-03 · 通知有效率面板与投递列表恢复可用（#2674，接管 #2668）

这一版只含 1 个合并（#2674，接管外部贡献者 @Niutopia 的 #2668，保留其提交）。

- **通知面板两个接口报错（#2674）**：
  - **根因**：v1.5.052 新增的 `GET /api/panel/notify/efficiency` 与 `GET /api/panel/notify/deliveries` 读查询参数时引用了一个未声明的变量，每次调用都抛 `ReferenceError`。所以从 v1.5.052 到 v1.5.057，设置页里的通知有效率面板和投递记录列表都加载失败。
  - **做了什么**：`src/lib/admin/panel-routes.mjs` 改为读处理函数里已解析的请求地址；回归用例并入 `test/unit/notify.test.mjs`。全文件核对过其余同类写法，没有别处受影响。
  - **验证**：修复前回归用例 2/2 失败（`ReferenceError`）；合进最新 `dev` 的树上 Node 22 容器 `test:ci` 261/261，引用 `panel-routes` 的 52 个测试文件除已知基线红外全部通过（容器内失败的 4 个文件本机复跑通过）。两处手破都会变红。
  - **已知边界**：没有在真实面板上验证。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.057 — 2026-12-03 · 补齐侧调用判定的测试（#2669，接管 #2632）

这一版只含 1 个合并（#2669，接管外部贡献者 @grain-lu 的 #2632，保留其提交），**只改测试，没有运行时行为变化**。

- **侧调用判定的测试（#2669）**：
  - **做了什么**：补上 #2579 评审时手破存活的两处：侧调用跳过不清 `familyKey`；Responses `input` 形状的识别。修正提交让“带 `tool_result` 的输入不算侧调用”这条反例真正走到结构块判断（原反例在长度检查就被拒，没测到这条规则）。
  - **验证**：Node 22 容器 `test:ci` 261/261；`api-backend` + `sticky-router` 98/98。三处手破都会变红。
  - **已知边界**：`isSessionSideCall` 的 Responses `input` 分支要求请求同时带 `system`，而原始 Responses 请求的系统提示在 `instructions`，生产里可能走不到；是否改读 `instructions` 留给维护者决定。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只改测试，镜像内容的运行时代码与 v1.5.056 相同；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.056 — 2026-12-03 · 复用槽位 id 时，伴生桌面不再继承前任号的浏览器 profile（#2660，接管 #2652）

这一版只含 1 个合并（#2660，接管外部贡献者 @grain-lu 的 #2652，保留其全部提交并加 1 个修正提交）。

**这一版会改变的行为（升级前请读）**：
- **前任使用者留下的桌面 home 卷会被删除，而不是保留**。这正是修复目标：前任号的 cookie、登录态、浏览器指纹不应交给下一个号。如果你曾手动把数据放进 `kin-XX-desktop-home` 卷，而这个卷早于当前槽位的创建时间，升级后再次创建伴生桌面时它会被清掉。
- 正常重启 / 启动伴生桌面不检查卷；镜像升级触发的重建会检查，但当前槽自己的卷会被判为本槽，不会误删。

- **伴生桌面 home 卷归属校验（#2660）**：
  - **根因**：槽位删除后 id 会被复用，桌面 home 卷名由槽容器名派生。删槽没走正路（销毁失败、或手动 `docker rm`）时，前任的浏览器 profile 卷留在原名下，新槽一开桌面，引擎就静默挂上它。
  - **做了什么**：`src/lib/vm/slot-desktop.mjs`、`src/lib/cluster/docker-remote.mjs`（新增 `inspectVolumeOrNull` / `ensureVolume`）。创建伴生容器前按顺序判断：卷标签是别的槽 id → 删除；标签是本槽 id 且使用者 `created_at` 相同 → 保留；同 id 但 `created_at` 不同 → 删除；没有标签（存量卷）→ 早于本槽 `created_at`（15 分钟容差）的删除；无法证明的保留（与修复前一致）。新卷带 `kin.companion.vm` 与 `kin.companion.vm.created_at` 标签。删除时结果里回报 `volume: 'inherited_removed'`。
  - **修正提交**：作者原版只按 id 标签判断“属于本槽”，可同名卷的前任一定是同一个 id，所以修复后新建的卷在下一次同号复用时仍会被继承；改为同时比对使用者的 `created_at`。
  - **验证**：合进最新 `dev` 的树上，Node 22 容器 `test:ci` 261/261，引用这两个文件的全部 8 个测试文件 0 失败。新用例在作者原实现上红 2 例。手破 9 处拦下 8 处。
  - **已知边界**：删除遗留卷失败时（只打 warn）不阻断桌面启动，此时仍会挂上前任的卷，结果却报 `volume: 'fresh'`，这一处没有用例。存量卷没有标签，只能靠卷龄判断：槽位缺 `created_at` 或卷缺创建时间时按“保留”处理。没有在真实 Docker 引擎或集群远端节点上验证。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.055 — 2026-12-03 · carbon 价格校准，订阅 carbon 价格为 API 的 3 倍计费（#2659）

这一版只含 1 个合并（#2659）。

- **Gemini 4 Carbon 价格校准与 OAuth 订阅 3× 计费（#2659）**：
  - **背景**：Google OAuth 订阅账号池下，单账号跑 `gemini-4-neon` 约产出 $120 API 价值，跑 `gemini-4-carbon` 约产出 $40（OAuth 额度消耗为 API 价格的 3 倍）；同时内置表中的 `8 / 40 / 0.4` 被 `models.dev` 的 `4 / 20 / 0.2` 覆盖且未区分 OAuth 与 API 通道。
  - **做了什么**：`src/lib/admin/builtin-rates.mjs` 将 `gemini-4-carbon` 基准 API 单价对齐至 `4 / 20 / 0.2`（缓存写 1× = `4`）；`src/lib/admin/pricing.mjs` 新增 `channelBillingMultiplier`，对 Gemini OAuth（`via === 'craggemini'` / `authMethod === 'oauth'`）的 `gemini-4-carbon*` 请求乘以 3×（实效单价 `12 / 60 / 0.6`，缓存写 `12`），API Key / 直连 API 通道保持 1×；同步贯穿 `request-log.mjs`、`scheduler.mjs` / `api-keys.mjs` 扣费与 `usage-logs-repo.mjs` 历史重算（reprice）。
  - **验证**：Biome 8 文件 0 错；`node --check` 全量通过；6 个关联计费单测（含 `pricing.test.mjs` 58/58）与 `npm run test:ci` 13/13 全部通过；手破 `GEMINI_OAUTH_MODEL_MULTIPLIERS` 立即变红拦截。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。


## 1.5.054 — 2026-12-03 · 闲置的 Gemini 槽面板额度不再一直显示“未知”（#2653，接管 #2648）

这一版只含 1 个合并（#2653，接管外部贡献者 @panjinhe 的 #2648，保留其提交）。

- **闲置 Gemini 槽的面板额度状态（#2653）**：
  - **根因**：宿主自动 `/usage` 探测只刷新账号级的 5h / 周窗口，并把快照时间改成探测时间；上次拉取模型时写入的单模型额度原样留着。闲置号的这些残留重置时间早已过去，面板又要求所有窗口都没过期才算已知，于是每个模型都判成未知，槽一直停在“待验证”。
  - **做了什么**：`src/lib/gemini/quota-admission.mjs`。`agy_usage` 来源下，模型已有账号级窗口覆盖时，已过期的单模型残留不再算未知；没过期的照常参与判断，耗尽的模型仍判耗尽；没有账号级窗口覆盖时仍判未知。**只影响面板显示，准入判断不变。**
  - **验证**：Node 22 容器 `test:ci` 261/261；关联测试全过（`gemini-host` 在容器缺 `python3` 的 4 例本机复跑通过）。手破 4 处拦下 2 处。
  - **已知边界**：两处条件没有用例钉住（“必须有账号级窗口覆盖”；“未过期的单模型额度参与已知判断”），只影响面板显示。Claude 分组 `3p-5h` / `3p-weekly` 窗口的重置时间是 `1970-01-01`，`ag-claude-*` 仍会显示未知，本版不处理。没有在真实 Gemini 宿主上验证。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`zero-caller-system`（1 例）、`zero-template-compatibility`（5 例）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.053 — 2026-12-03 · 迁移升级测试不再因新增迁移变红（#2649）

这一版只含 1 个合并（#2649），**只改测试，没有运行时行为变化**。

- **`scheduler-m0-migrations` 升级用例（#2649）**：
  - **做了什么**：两个升级用例把“待执行迁移”写死到 `079_refusal_evidence_logs.sql`。v1.5.052 的 #2642 新增 `080_notify_audit.sql` 后，这两例在 `dev` 上一直是红的（该文件不在 `test:ci`，CI 没有拦下）。改为从迁移目录推导期望列表，保留首项锚点。
  - **验证**：Node 22 容器 `test:ci` 261/261；该文件在真实 PostgreSQL 18 上 9/9。手破（漏执行最后一个迁移、执行顺序反转）都会变红；临时加一条不建表的迁移不再变红，加建表的迁移时“新表须登记 `MIGRATION_TABLES`”的检查照常变红。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只改测试，镜像内容与 v1.5.052 的运行时代码相同；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.052 — 2026-12-03 · 默认钉选 CRAGGemini 0.6.9 并同步 `client_metadata` 规范；上线 Telegram 通知有效率工作台与 7 级防噪管道（#2645、#2642）

这一版含 2 个合并（#2645、#2642）。

**这一版会改变的行为（升级前请读）**：
- **Gemini 默认 Linux amd64 载荷升级至 `CRAGGemini 0.6.9`（`payload-2026.12.03-gemini-0.6.9`）**：替换此前默认钉选的 `0.6.8`。修复 Claude Code `2.1.321` 的 `tool_addition` `tool_reference` 与 Codex `0.173.0` `/v1/responses` 顶层 `client_metadata` 导致的 HTTP 400；入站规范化改为显式剥离 `client_metadata` 并记入 `stripped_fields`，不再污染 `unknown_top_fields_observed`。本次为延续签名发布，**零密钥轮换**（`crag-license-public.pem`、`issuer_public_key_id`、`payload_key_id` 保持不变）。
- **通知通道接入 7 级防无效推送管道与双引擎审计表**：经防抖、去重、冷却指数升级、静默时段、事件合批、风暴预算与成对恢复判定后，送达/拦截/失败明细写入新增的 `notify_deliveries` 与 `notify_incident_state` 表（启动自动执行增量迁移 SQLite `080_notify_audit.sql` / PostgreSQL `021_notify_audit.sql`）；新增日/周/月定时报表与 `/api/panel/notify/*` 有效率/快照/预览/审计接口，Telegram 客户端增强 HTML 转义、≤4096 字符分片、`429 retry_after` 退避与代理凭据脱敏。
- **面板 `/settings/notify` 升级为通知有效率工作台**：新增 4 栏 KPI 卡片、有效率堆叠图、三平台（Claude / Codex / Gemini）实时健康快照、Telegram 消息预览卡、7 级防噪与定时报表开关，以及可筛选的通知审计表。

- **CRAGGemini 0.6.9 与 `agy-acp-spec` 同步（#2645）**：
  - **做了什么**：同步 `src/config/agy-acp-spec.json`（加入 `client_metadata`，与内核 `antigravity-cli-proxy#41` `a199550` 逐字节一致，`keys=88`），更新 `src/lib/gemini/prompt-normalizer.mjs`、`deploy/payload.json`（`geminiDefaultLinuxAmd64` → `payload-2026.12.03-gemini-0.6.9`）与 `docs/gemini-host.md`；用例并入既有的 `test/unit/gemini-prompt-normalizer.test.mjs`。
  - **验证**：`sync-agy-acp-spec --check`、`fetch-payload --check --skip-os`、`fetch-default-gemini-pins.py`、`gemini-host-license-align.py`、`test:ci` 13/13 与 7 个关联单测全绿；手破 `agy-acp-spec SSOT` 拦下。实拉远端 `payload-2026.12.03-gemini-0.6.9` 全部 5 个公开资产核对大小与 SHA-256 一致，`install-gemini-payload --check`、`craggemini --version`（`0.6.9`）与 `--license-capabilities` 实跑通过；关联内核 `antigravity-cli-proxy#41`（`a199550`）完成 `cli-replay` + `acp-mock` + PostgreSQL 18.7 5 轮 100% 200 OK 端到端压测（Round 1 `48/48`、Round 2 `24/24` + `think`/`tool-loop`/`parallel-tools`、Round 3 `247/247` `ph24` 语料库 100% parity、Round 4 Chaos `4/4`、`<= 1` 重试、Round 5 `480/480` @ `c=48`, `712.77 req/s`, `FD delta=+0`）。
  - **已知边界**：未在生产机 `ph24` 做真实 Google OAuth 回合与 KVM / custom-os 客机实跑；如需回退默认载荷，可将 `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 回滚至 `payload-2026.12.03-gemini-0.6.8` 并重装旧版 `craggemini`。
- **Telegram 通知有效率工作台与 7 级防噪管道（#2642）**：
  - **做了什么**：新增双引擎增量迁移 `080_notify_audit.sql` / `021_notify_audit.sql`（同步注册到 `migrate-sqlite-to-pg.mjs` / `seed-mock-sqlite.mjs`）、`notify-audit-repo.mjs`、`src/lib/admin/notify/{noise-engine,report-scheduler,snapshot,telegram-client,templates}.mjs`、`notify.mjs` / `panel-routes.mjs` / `server.mjs`，以及前端 `web/src/features/settings/notify/*` 与 `notify-pane.tsx`；用例并入既有的 `test/unit/notify.test.mjs`、`sqlite-to-pg-migration.test.mjs` 与 `settings-ops-audit.test.tsx`。
  - **验证**：`test/unit/notify.test.mjs` 33/33、`settings-ops-audit.test.tsx` 11/11、Biome/Prettier、PR CI 与 `dev` CI（含 `pg-redis-integration`）通过。
  - **已知边界**：未附独立手破与真实 Telegram Bot 线上实发验证记录，未在真实 `ph24` 面板截图核对。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：含控制面（Node）、面板（前端）、`deploy/payload.json` 默认 `CRAGGemini` 载荷升级（`0.6.8` → `0.6.9`）以及向后兼容的增量数据库迁移（SQLite `080_notify_audit.sql` / PostgreSQL `021_notify_audit.sql`，新增 `notify_deliveries` 与 `notify_incident_state` 表）；**无破坏性数据库变更，无密钥轮换**。本发布不自动部署至 `ph24`。


## 1.5.051 — 2026-12-03 · 号池里部分槽到了每日会话上限时，不再误报到午夜的 429；压缩续写不再被日上限挡住（#2641）

这一版只含 1 个合并（#2641，外部贡献者 @Niutopia）。

**这一版会改变的行为（升级前请读）**：
- **只有所有可用的 Anthropic 槽都因每日会话上限封了新会话时，才返回 `429 daily_session_limit`**（`Retry-After` 到当天重置）。此前只要有一个槽到了上限，其它槽恰好暂时满并发、冷却、被换槽排除，就会被误报成 429，客户端要等到午夜。现在这些情况返回 503 / 529，客户端稍后重试即可。
- **换槽时遇到日上限不再直接终止**：可以继续在当前未封的槽上重试；上一次上游失败的结果会保留下来返回，不被 429 覆盖。
- **服务端生成的压缩续写请求（`summary_fork`）不受日会话闸门限制**：长会话压缩不会因为日上限失败。客户端自带的 `parent_session_id` 仍然受限，这个豁免客户端伪造不了。

- **日会话上限误报（#2641）**：
  - **做了什么**：`scheduler-runtime.mjs`、`failover-runner.mjs`、`daily-session-gate.mjs`；用例并入既有的 `failover-runner`、`pool-scheduler`。
  - **验证**：合入最新 `dev` 的树上，Node 22 容器 `test:ci` 261/261，关联 76 个文件除已知基线红外全绿。手破 10 处拦下 7 处，防伪造的那一条被拦下。
  - **已知边界**：三处新加的“不判 429”条件没有用例（JS 闸门排过队、只看 `claude_vm` 节点的临时阻塞、`memory_pressure` / `proxy_not_ready`）；最坏情况是真到日上限的客户端拿到 503 而不是 429，会多重试几次。没有在真实号池上复现。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.050 — 2026-12-03 · Gemini 槽位的 5H / 7D 摘要只看 Gemini 公共额度，不再被第三方或 Argon 专属额度带偏（#2515）

这一版只含 1 个合并（#2515，外部贡献者 @tianbocheng），只改面板额度展示。

**这一版会改变的行为（升级前请读）**：
- **虚拟机列表与机架卡片上 Gemini 槽位的 5H / 7D 两列，只按 Gemini 公共额度计算**：此前取的是所有分组里最紧的窗口，同一账号的 Claude / GPT 等第三方额度或 Argon 专属额度耗尽时，两列都显示“已用 100%”。现在优先用 `gemini-5h` / `gemini-weekly`，无效时回退到公共组里同周期的其它窗口；展开行仍显示全部分组，模型可用数仍会反映第三方耗尽。
- 旧宿主（没有额度分组）的回退方式不变。

- **Gemini 额度摘要（#2515）**：
  - **做了什么**：`gemini-slot.ts`，列表与机架提示各一行；用例并入既有的 `gemini-slot.test.ts`、`vm-list-table.test.tsx`。
  - **验证**：合入最新 `dev` 的树上，`tsc -b`、`vite build` 通过，VM 与 lib 下 vitest 690/690，`web test:ci` 101/101。手破 7 处拦下 6 处。
  - **已知边界**：7D 回退里“距重置超过 6 小时”这条沿用旧逻辑，没有用例；没有真实账号截图核对。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有面板（前端）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.049 — 2026-12-03 · `slot-migration.mjs` 按 Biome 格式化（#2635）

这一版只含 1 个合并（#2635），只改代码格式，不改任何运行时行为。

**这一版会改变的行为（升级前请读）**：
- 无。`src/lib/cluster/slot-migration.mjs` 只做了折行调整与一处等价的括号（`local ? (record.node_id ?? null) : …`），此前这个文件过不了 `biome format`。

- **slot-migration 格式化（#2635）**：
  - **做了什么**：`src/lib/cluster/slot-migration.mjs` +17 / −7，全部是格式。
  - **验证**：合入最新 `dev` 的树上 `biome check` 通过，`slot-migration` 19/19、`slot-resize-local` 4/4；`git diff -w` 逐行核对只有折行与括号。
  - **已知边界**：无。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只改代码格式，镜像里的运行时行为与上一版相同；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.048 — 2026-12-03 · 虚拟机页第二主题改为“热力矩阵”卡片视图（#2604）

这一版只含 1 个合并（#2604），只改面板前端。

**这一版会改变的行为（升级前请读）**：
- **虚拟机页顶部的主题切换变为“标准 | 热力矩阵”**。默认仍是“标准”，不切换就没有任何变化。之前选过第二主题的浏览器（`localStorage` 键 `kin.vm.page-theme` 为 `ops`）升级后会直接看到新的热力矩阵视图。
- **热力矩阵**：每个槽一张微卡，用色块表示各额度窗口的用量（≥90% 红、70–90% 黄），可按状态分组、全部展开 / 收起、就地展开详情；方向键、`Enter`、`Esc` 可导航。可切回 30px 紧凑表格。Google / Gemini 槽按模型族（Claude / Gemini / Banana / 其它）显示额度，未探测的显示斜纹，API Key 槽显示按量。

- **VM 页热力矩阵主题（#2604）**：
  - **做了什么**：新增 `vm-heatmap-matrix.tsx`，改 `list-page.tsx`、`vm-list-table.tsx`、`gemini-account-quota.tsx`、`vm-page-theme.ts`、`index.css`；用例并入既有的 `vm-list-table.test.tsx`。
  - **验证**：合入最新 `dev` 的树上，`tsc -b`、`vite build` 通过，VM 与 lib 下 vitest 686/686，`web test:ci` 101/101。手破 5 处拦下 2 处（默认主题不变、≥90% 标红）。
  - **已知边界**：70–90% 标黄、`Esc` 收起、切换到热力主题时自动进入矩阵视图这三处没有用例（前端测试没有交互工具）；没有浏览器截图核对。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有面板（前端）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.047 — 2026-12-03 · 本机 KVM 槽冷扩容不再退回 Docker，迁移能取回 CRAG 席位，失败原因写进任务（#2629，接管 #2606）

这一版只含 1 个合并（#2629：外部贡献者 @panjinhe 的 #2606 原提交 + 我补的路由授权用例）。

**这一版会改变的行为（升级前请读）**：
- **面板里给本机 KVM 槽（`crag-debian13`，面板创建、记录里只有 `runtime.type: kvm`）做冷扩容（改内存）时，替换槽仍按 KVM 启动**：此前迁移把运行时状态整个清空，替换槽退回 Docker 镜像启动，镜像校验失败后回滚，最后常卡在 `needs_attention / rollback_failed`。
- **迁移（含回滚）重新启动槽位时，可以把停槽时释放的 CRAG 席位拿回来**：只有 master key 或同源的管理员会话发起的迁移才会这样做，与其它入口同一规则。
- **迁移失败时，任务里的错误写出底层原因**（例如 `license_crag_host_usage_unverified <- slot_limit_reached`），CRAG 启动准入失败也会在日志里记一条 `[crag-admission]`；对外返回的错误码不变。

- **KVM 冷扩容与席位重绑（#2629）**：
  - **做了什么**：`slot-migration.mjs`、`panel-routes.mjs`、`crag-subscription.mjs`；用例并入既有的 `slot-migration`、`crag-subscription`。
  - **验证**：合入最新 `dev` 的树上，Node 22 容器 `test:ci` 261/261，关联 65 个文件除已知基线红外全绿。作者部分 5 处手破、路由授权 5 处手破全部拦下。
  - **已知边界**：没有在真实宿主上做冷扩容；`slot-migration.mjs` 有既有的格式问题，另行处理。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.046 — 2026-12-03 · 已验证席位的 Claude Team 槽按 Standard / Premium 显示 Pro / Max 色（#2599）

这一版只含 1 个合并（#2599，外部贡献者 @xidongyuandong），只改面板配色。

**这一版会改变的行为（升级前请读）**：
- **虚拟机页里，席位已验证的 Claude Team 槽不再是灰色**：Team Standard 用 Pro 的配色，Team Premium 用 Max 的配色（徽标、行强调色、机架色条）。席位未验证的 Team 仍是中性灰。排序、分组和统计仍按 Team 计，不并入 Pro / Max。

- **Team 席位配色（#2599）**：
  - **做了什么**：`tier-visual.ts`、`vm-status.ts`、`vm-rack-blade.tsx`，用例并入既有的 `vm-status.test.ts`。
  - **验证**：合入最新 `dev` 的树上，`tsc -b` 通过，VM 相关 vitest 416/416，`web test:ci` 101/101。手破 5 处拦下 4 处。
  - **已知边界**：机架色条用借来的色相这一处没有用例；没有浏览器截图核对。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有面板（前端）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.045 — 2026-12-03 · Gemini 回放历史超出输入窗口时回 400 上下文超长，不再换槽、熔断或判成 poison；面板不再把 poison 误标成“思考签名”（#2605）

这一版只含 1 个合并（#2605，外部贡献者 @panjinhe）。

**这一版会改变的行为（升级前请读）**：
- **CRAGGemini 的 agy 报 `maxMessageTokens must be positive, got 0`（回放的轨迹已经占满模型输入预算）时，控制面回 `400` 上下文超长**：Gemini 协议是 `INVALID_ARGUMENT`，Responses 流式是 `response.failed` + `context_length_exceeded`，消息用 Google 原生措辞提示压缩历史后重试。此前这类请求被当成槽故障：回 502、换槽、计入熔断，换到第二个槽同样失败后变成 `422 poison_abort`，客户端只会原样重试。现在不换槽、不熔断、不冷却节点，也不会触发会话封锁（压缩后重试不会被挡）。
- **请求日志的错误分类**：`poison_abort` 归为“请求格式”；“思考签名”只认真正的 thinking / thought signature 报错，不再命中 poison 消息里的 “identical error signature” 或载荷签名校验。

- **Gemini 上下文超长分类（#2605）**：
  - **做了什么**：`direct-client.mjs`、`scheduler.mjs`、`error-policy.mjs`、`routes.mjs`、`error-class.mjs`、`gemini_host_native.py`；用例并入既有的 `error-class`、`gemini-scheduling-status`、`gemini-native-tool-contract`、`gemini-host-native-smoke.py`。
  - **验证**：合入最新 `dev` 的树上，Node 22 容器 `test:ci` 261/261；关联 132 个文件除已知基线红外全绿。手破 12 处拦下 9 处，存活 3 处是双保险。确认了不会走进会话封锁（`localError` 有用例钉住）。
  - **已知边界**：识别依赖 agy 的报错原文 `maxMessageTokens must be positive`，agy 改措辞后会退回 502；没有用真实 Codex 客户端验证压缩重试。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：控制面（Node）与 Gemini 宿主脚本改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.044 — 2026-12-03 · 修复一直红着的 Gemini 后台重认证测试（#2591）

这一版只含 1 个合并（#2591，外部贡献者 @Niutopia），只改测试，不改运行时行为。

**这一版会改变的行为（升级前请读）**：
- 无运行时行为变化。`test/unit/gemini-reauth-worker.py` 的测试替身跟上 #2555 引入的 `periodic` 参数，并断言后台重认证线程以 `periodic=True` 调用；此前它在 `dev` 上稳定失败，连带 `gemini-host-native.test.mjs` 也是红的。

- **Gemini 重认证测试修复（#2591）**：
  - **做了什么**：`test/unit/gemini-reauth-worker.py` +3 / −3。
  - **验证**：合入最新 `dev` 的树上，`gemini-reauth-worker.py` 全过、`gemini-host-native.test.mjs` 从 3/4 变为 4/4，Node 22 容器 `test:ci` 261/261。把生产代码里的 `periodic=True` 改成 `False` 后该测试变红。
  - **已知边界**：无。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只改测试，镜像内容与上一版运行时代码相同；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.043 — 2026-12-03 · Gemini“上游不支持”没有封锁会话时，日志记真实的上游错误而不是“拒答拦截”（#2607）

这一版只含 1 个合并（#2607，外部贡献者 @panjinhe）。

**这一版会改变的行为（升级前请读）**：
- **请求日志里，Gemini“上游不支持”（`gemini_upstream_unsupported`）的请求只有在真的写了会话封锁时才记成“拒答拦截”**：此前请求不带会话 id、或关闭了会话封锁时，也记成 `refusal_guard` / `refusal_session` / `blocked_by=session`，面板显示成“被拦截”，看起来像风控误拦。现在这类请求记上游真实的错误码、`final_state=failed`，面板显示为普通的请求失败。返回给客户端的响应不变。

- **Gemini 上游不支持的日志分类（#2607）**：
  - **做了什么**：`src/lib/gemini/routes.mjs` +20 / −4，用例并入既有的 `gemini-request-log`。
  - **验证**：合入最新 `dev` 的树上，Node 22 容器 `test:ci` 261/261，关联 26 个文件除容器缺 python3 的假红外全绿。手破 5 处全部拦下。
  - **已知边界**：没有在真实实例上复现；按错误码或 `final_state` 统计“拒答拦截”数量的看板，数字会比之前少（之前多算了没有封锁的请求）。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`gemini-reauth-worker.py` 的桩签名（#2591 待合）。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.042 — 2026-12-03 · 集群磁盘采集只看本地文件系统，本机挂载路径含空格也能统计（#2601，#2580 的评审追补）

这一版只含 1 个合并（#2601）。

**这一版会改变的行为（升级前请读）**：
- **远端节点与 macOS 的磁盘采集改用 `df -l`，只列本地文件系统**：v1.5.039（#2580）新加的多磁盘采集会去 stat 网络盘，节点上挂着失联的 NFS/CIFS 时会卡住，撞上 5 秒采集超时后这台节点的 CPU / 内存 / 磁盘全部不显示。现在网络盘不再出现在磁盘列里。
- **本机磁盘列表能统计挂载点含空格的磁盘**：`/proc/self/mountinfo` 把空格写成 `\040`，此前没有反转义，这类挂载被静默跳过。

- **集群磁盘采集追补（#2601）**：
  - **做了什么**：`node-host.mjs`、`local-status.mjs`，用例并入既有的 `cluster-local-status`、`cluster-node-host`；`machine-table.tsx` 等 3 个文件只做格式化。
  - **验证**：最新 `dev` 合并树上，Node 22 容器 `test:ci` 261/261，集群测试文件除两个在 `dev` 基线容器里同样不稳定的文件外全部通过（这两个在本机都通过）。手破 8 处全部拦下。
  - **已知边界**：没有在挂着失联 NFS 的真实节点上复现；BusyBox `df` 与真实 macOS 节点未实跑。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`gemini-reauth-worker.py` 的桩签名（#2591 待合）。
- 部署说明：只有控制面（Node）与面板改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.041 — 2026-12-03 · 已部署的 Gemini 宿主升级时也补上 `LimitNOFILE`（#2595）

这一版只含 1 个合并（#2595），补 v1.5.036（#2585）留下的缺口。

**这一版会改变的行为（升级前请读）**：
- **升级时，`vm2api-gemini.service` 的 `[Service]` 段如果没有 `LimitNOFILE`，会自动补上 `LimitNOFILE=65535:524288`**：v1.5.036 只改了服务单元模板，而维护脚本升级时沿用宿主上现有的单元文件，所以已部署的宿主一直停在 1024 软 FD 上限。已经手动设过任何 `LimitNOFILE`（包括 `LimitNOFILE = 4096` 这种写法）的单元保持不动。单元内容变化后，沿用既有的“重写单元并重启服务”流程。

- **Gemini 宿主服务单元补 `LimitNOFILE`（#2595）**：
  - **做了什么**：`scripts/gemini-maintenance.py` +43；用例并入既有的 `gemini-maintenance-egress.py`（+10 个不需要 root 的用例）。
  - **验证**：最新 `dev` 合并树上，Node 22 容器 `test:ci` 261/261；维护脚本相关的 Python 与 Node 测试全部通过。手破 6 处全部拦下。
  - **已知边界**：没有在真实宿主上跑升级；需要 root 命名空间的部署冒烟测试未跑。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只改 Gemini 宿主维护脚本，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.040 — 2026-12-03 · CRAGGemini 0.6.8 默认钉选，Gemini 宿主可选经 Unix socket 桥把 PostgreSQL 18 交给 CRAGGemini（#2609）

这一版只含 1 个合并（#2609），由共用身份在 v1.5.039 发出后以 squash 合入 `dev`；提交说明里带了作者的五段验收，我在合并后的 `dev` 上补做了复核。

**这一版会改变的行为（升级前请读）**：
- **默认钉选的 CRAGGemini 从 0.6.7 升到 0.6.8**（`payload-2026.12.03-gemini-0.6.8`，公钥与载荷密钥不变）。升级后执行 `prepare-gemini` 会切到 0.6.8。
- **新增可选配置 `CRAGGEMINI_PG_URL`（兼容别名 `VM2API_GEMINI_PG_URL`）与 `CRAGGEMINI_PG_NAMESPACE`**，可写在 `/etc/vm2api/gemini-postgres.env`（必须是 root 所有、不可组/其他人写、不是软链的普通文件）。配置后，宿主在宿主网络命名空间起一个只允许 worker UID 连接的 Unix socket 桥，让沙箱里的 `craggemini` 访问宿主上的 PostgreSQL 18；数据库凭据不出现在 `bwrap` 命令行，也不传给 `agy`。**不配置时行为与之前完全相同**。
- 维护脚本升级时会给存量 `vm2api-gemini.service` 幂等补上读取上述 env 文件的配置。

- **CRAGGemini 0.6.8 与 PG18 透传（#2609）**：
  - **做了什么**：7 个文件（`payload.json`、`gemini-host.py`、`gemini_host_native.py`、`gemini-maintenance.py`、服务单元模板、`docs/gemini-host.md`，用例并入既有的 `gemini-host-shards.py`），+1177 / −102。
  - **验证**：`fetch-default-gemini.py` 真实下载并校验 0.6.8 的 5 个资产，与 release 摘要 5/5 一致；Gemini 宿主相关 Python 测试全部通过；Node 22 容器 `test:ci` 261/261，关联测试只有已知的 `gemini-reauth-worker` 桩问题（#2591 修复）。安全守卫手破 5 处拦下 4 处。
  - **已知边界**：
    - env 文件的硬链接数检查没有用例（一处手破存活）。
    - 0.6.8 没有在任何真实环境（`ph24`、Docker 槽、KVM 客机、custom-os 客机、ARM64）上的运行证据；作者只在 WSL 里跑了 `--version` 与 `--license-capabilities`。如需回退，把 `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 钉回 `payload-2026.12.02-gemini-0.6.7` 后重新 `prepare-gemini`。
    - PG 透传没有在真实宿主上跑过 OAuth 回合。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`；`gemini-reauth-worker.py` 的桩签名（#2591 待合）。
- 部署说明：Gemini 宿主脚本与默认钉选变更，随镜像发布；**无数据库迁移，无密钥轮换**；**有默认钉选变更**（CRAGGemini 0.6.8）。本发布不部署。


## 1.5.039 — 2026-12-03 · 集群页显示每台机器的全部磁盘、日志列表只为 Gemini 行补水合工具续接、Gemini 流不再发 SSE 注释保活（#2580、#2590、#2603）

这一版含 3 个合并（#2580、#2590、#2603），都由共用身份在 v1.5.038 发出后直接合入 `dev`：#2580、#2590 合并时 PR 上没有验收评论，我在合并后的 `dev` 上补做了复核（评论首行写明“合并后补做”）；#2603 在本版发版 PR 等 CI 期间以 squash 合入，提交说明里带了作者的五段验收，我也在合并后补做了复核。GitHub Actions 当时处于故障中，发版 PR 等不到 CI，三个合并已经叠在一起，无法拆开。

**这一版会改变的行为（升级前请读）**：
- **集群页磁盘列显示每台机器的全部真实块设备挂载（#2580，外部贡献者 @chenp0401）**：此前远端节点只报 `/`、本机只报数据目录所在磁盘，像 `/mnt/docker-data` 这样实际承载 KVM 槽位的数据盘看不到。现在接口在原有 `disk_*` 字段之外多一个可选的 `disks[]`（没有数据时不出现，旧前端不受影响），面板逐个列出。
- **日志列表补水合折叠的工具续接时，只查 `via = craggemini` 的行，并只取含 `tool_continuations` 的调试记录（#2590，外部贡献者 @Niutopia）**：开着调试日志时，非 Gemini 的工具轮（Claude Code / Codex）不再在每次 5 秒轮询里被拉出大块调试记录逐条解析。
- **Google Gemini 原生流（`google.gemini` / `gemini` 协议）不再写 `: keepalive` 注释帧（#2603）**：Google 官方 Go SDK（`google.golang.org/genai`）把 SSE 注释行当成非法块并主动断开，网关记为 `499 gemini_inference_cancelled`。作者在 `ph24` 查了 162 条 `google-genai-sdk/1.79.1` 流式请求：53 条 499 全部在第一个注释帧写出后立即断开，109 条 200 都没有写过注释帧。Anthropic 与 OpenAI 协议的保活不变。

- **集群多磁盘（#2580）**：
  - **做了什么**：6 个文件（`node-host.mjs`、`local-status.mjs`、面板磁盘列与类型，测试并入既有的 `cluster-node-host`），+152 / −4。
  - **验证**：合并后的 `dev`（`de3320d63`），Node 22 容器：`test:ci` 261/261；关联测试只有已知基线红；web `tsc -b`、集群 9 个测试文件 35/35、`web test:ci` 101/101。手破 6 处拦下 4 处。
  - **已知边界**：
    - 新的 `df` 命令不带 `-l`，会去 stat 网络盘；节点上挂着失联的 NFS/CIFS 时会撞上 5 秒采集超时，这台节点的 CPU / 内存 / 磁盘会全部不显示（改前只跑 `df -Pk /`）。下一个追补 PR 加 `-l`。
    - 本机的 `localDisks()` 没有用例（两处手破存活）；BusyBox `df` 不支持 `-x`，会退回只显示 `/`。
    - 3 个文件没有按项目格式化（Biome / Prettier），不影响行为，追补 PR 一并处理。
- **日志补水合收窄（#2590）**：
  - **做了什么**：`usage-logs-view.mjs` +12 / −9，用例并入既有的 `usage-logs-view`。
  - **验证**：核对了前提——`record_json` 在 SQLite 与 PG 都是 `TEXT`；只有 OAuth 账号（`via = craggemini`）会折叠工具续接，API key 账号不折叠。手破 4 处拦下 3 处。
  - **已知边界**：PG 查询里的 `LIKE` 过滤没有用例；没有在开着调试日志的真实实例上量耗时。
- **Gemini 流关闭注释保活（#2603）**：
  - **做了什么**：`src/lib/protocol/stream-keepalive.mjs` +19 / −5，用例并入既有的 `stream-keepalive`。
  - **验证**：合并后的 `dev`（`e2f0f1816`），Node 22 容器：`test:ci` 261/261，`stream-keepalive` 15/15。手破 5 处拦下 2 处（对 Gemini 仍返回注释帧、只认 `google.gemini` 不认 `gemini`）；存活 3 处是双保险那一层（计时器对 Gemini 不禁用、空块也写出），因为保活内容已经是空串、不会真的写出注释帧。
  - **已知边界**：Gemini 原生流在长时间没有数据时不再有任何保活字节；如果客户端和网关之间有按空闲时间断开的代理（例如 Cloudflare 默认约 100 秒），长时间思考或等待首包的请求可能被代理切断。没有验证 Python / JS 版 Google SDK 的行为；`ph24` 上 499 是否归零要部署后观察。
- **更正 v1.5.038 的说明（#2581）**：v1.5.038 写的是“默认允许 Antigravity 第三方模型”“保留显式 `allow_third_party_models: false`”。需要补一句：v1.5.037 及以前持久化的模型策略里，这个字段**总是**显式写着 `false`（面板以前没有这个开关），所以**已部署实例升级后 `ag-claude-*`、`ag-gpt-oss-120b-medium` 默认仍不可用**，要在面板「Google / Antigravity 模型矩阵」里打开第三方模型开关；只有新装实例默认打开。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）与面板改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.038 — 2026-12-03 · `/vm` 双主题风格与 Antigravity Google 账号配额 UI、Gemini 默认模型目录对齐 `agy /model` 并改用原生 `agy models` 拉取（#2581、#2594、#2596）

这一版含 3 个合并（#2581、#2594、#2596）。

**这一版会改变的行为（升级前请读）**：
- **`/vm` 页面新增页内主题切换（默认风格 / Style-2 运维台风格）与 Antigravity 风格 Google 账号配额 UI（#2594）**：可在 `/vm` 顶部直接切换主题（持久化于 `localStorage` 键 `kin.vm.page-theme`，默认保持既有风格）；Google/Gemini 账号卡片与明细统一按 Claude / Gemini / Banana / Other 模型族聚合剩余配额百分比、重置倒计时、AI Credits 徽标与 Project ID，并同时适配默认与运维台两套视觉风格。
- **Gemini 默认模型策略升级至 Policy v4 并默认允许 Antigravity 第三方模型（#2581）**：预置并默认启用 `agy /model` 清单（`gemini-4-{neon,argon,hydrogen,carbon}`、`gemini-3.{8,7,6}-flash`、`gemini-3.1-pro`、`gemini-3.1-flash-image`/`nano-banana-2`）及 `ag-claude-{opus-4-6,sonnet-4-6,haiku-4-5}`、`ag-gpt-oss-120b-medium`，并在 Web 控制台「Google / Antigravity 模型矩阵」暴露第三方模型显式开关；v3→v4 升级保留管理员已保存的开关、思考档与显式 `allow_third_party_models: false` 设置，仅补齐缺失种子行，同时补齐 `gemini-3.{6,7}-flash` 内置费率。
- **OAuth 槽位拉取模型清单改走原生 `agy models` CLI（#2596）**：移除 OAuth 的 `fetchAvailableModels` 旁路，统一在沙箱隔离下调用 `agy models` 并标记 `models_source = "agy_models"`；后续账号刷新不再用 `fetchAvailableModels` 覆盖该权威清单（API Key 环境路径不变）。

- **`/vm` 双主题风格与 Google 账号模型族配额 UI（#2594）**：
  - **做了什么**：13 个前端文件（新增 `vm-page-theme.ts`、`gemini-quota-groups.ts`、`gemini-account-quota.tsx`，更新 `styles/index.css`、`/vm` 列表/机架/明细组件；用例并入既有 `vm-list-table.test.tsx`，0 新建测试文件），+1888 / −82。
  - **验证**：rebase 到 `ccc06cb87` 后实跑 `pnpm -C web test:ci`（9/9 文件 101/101）、`vitest run src/features/vm/ src/lib/gemini-account-status.test.ts`（53/53 文件 372/372）、`tsc -b`、`vite build`、改动文件 `prettier --check` 与 `eslint`（0 errors）；手破 2 处均被单测拦下。
  - **已知边界**：未在 `ph24` 生产实例执行真机页面点击回归；全库 `eslint .` 存在未改动文件的既有 `no-restricted-imports` 基线错误。
- **Gemini Policy v4 与 `ag-claude-*` 默认目录对齐（#2581）**：
  - **做了什么**：17 个文件（`gemini-model-policy.mjs`、`model-catalog.mjs`、`catalog-monitor.mjs`、`routes.mjs`、`scheduler.mjs`、`builtin-rates.mjs`、面板模型页及 `gemini-account-status.ts`，测试并入既有文件），+1339 / −305。
  - **验证**：`node --check`、`biome check`、`npm run test:ci`（13/13）、Gemini 相关单测 154/154、Web 相关单测 41/41、`web test:ci`（101/101）、`tsc -b` 与 `vite build` 均通过；手破 4 处迁移/重开/发现/费率逻辑均拦下。
- **OAuth 槽位原生 `agy models` 拉取（#2596）**：
  - **做了什么**：4 个文件（`scripts/gemini-host.py`、`scripts/gemini_host_inference.py` 及 2 个 Python 单测，0 新建测试文件），+224 / −96。
  - **验证**：`py_compile`、6 个 Gemini Python 单测、`node --check`、Node 关联单测与 `npm run test:ci`（13/13）通过；手破 2 处均拦下；本机使用真实 `agy 1.5.22 models` 验证 20 个模型解析与折叠。
  - **已知边界**：`test/unit/gemini-reauth-worker.py` 在基线上因既有 `slow_refresh` 缺少 `periodic` 参数而红（由 #2591 独立跟踪）。
- 部署说明：含前端面板（`web/`）、控制面（Node）与 Gemini 宿主脚本（`scripts/gemini-host*.py`）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.037 — 2026-12-03 · 不带 ID 的 Gemini 工具续接也能折叠进父请求（#2577）

这一版只含 1 个合并（#2577）。

**这一版会改变的行为（升级前请读）**：
- **标准 Gemini SDK 发来的工具续接（`functionCall.id` / `functionResponse.id` 为空）现在也会折叠**：此前续接绑定只按工具调用 ID 查，SDK 省略 ID 时必然查不到，每次 0 token 的本地工具排空轮都在请求日志里单独成行。现在按 CRAGGemini 会话 ID（`cs_…`）兜底：同一账号的会话记忆指向的会话正在等待工具结果时，这一轮折叠进发起工具调用的父请求。会话以非“等待工具结果”的状态结束或请求失败时，兜底绑定被清除。
- 只影响请求日志的归并，不改变调度到哪个账号；#2571 的折叠判定（上游真实报告了模型版本就不折）保持不变。

- **无 ID 工具续接折叠（#2577）**：
  - **做了什么**：`src/lib/gemini/scheduler.mjs` +71 / −18；用例并入既有的 `gemini-request-log`（+312 行，0 个新测试文件）。
  - **验证**：合入 v1.5.036 之前的 `dev`，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联测试 2716 个用例，本机复跑后只有已知基线红 `native-handoff`。手破 10 处拦下 3 处。
  - **已知边界**：存活 7 处——兜底绑定的 30 分钟过期、同账号校验、终态与失败时清除绑定、结算阶段按上游会话 ID 兜底，这些防误折的守卫都没有用例；PR 里的“`stop` 后不误折”用例在去掉清除逻辑后仍通过。没有用真实 Gemini SDK 流量回放。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.036 — 2026-12-02 · Gemini 会话上限与并发解耦、`max_queue` 夹紧、`slot_busy` 短冷却、控制 socket 重启窗口内重试（#2585）

这一版只含 1 个合并（#2585），由共用身份以 squash 合入 `dev`；合并前作者在 PR 上发了验收评论，我在合并后的 `dev` 上补做了独立复核。

**这一版会改变的行为（升级前请读）**：
- **单账号会话上限（`max_sessions_per_account`）与 live ACP 会话上限的可设范围从 1–64 放开到 1–256**，与并发上限解耦，用来容纳等待工具结果而挂起的会话；默认值仍是 20，已保存的配置不变。
- **下发给 CRAGGemini 的 `max_queue` 一律夹紧到 ≤ 64**：此前单账号并发设到 33 以上时，算出的 `max_queue` 超过 64，CRAGGemini 启动校验失败（`exit_code=1`）。
- **`slot_busy`（本地 worker 会话/并发暂时占满）在没有显式 `retryAfter` 时带 `retry_after_sec: 2`**，调度器短暂避开该节点，不再套用 30s–600s 的节点冷却阶梯；错误类别仍是 `server5xx`。
- **控制面访问 Gemini 控制 socket 时，连接前的 `ENOENT` / `ECONNREFUSED` 会按 150 / 350 / 700 / 1000ms 有界重试**，覆盖 `vm2api-gemini.service` 重启的 2–3 秒窗口；已连上后的 HTTP 错误不重试。
- **服务单元模板加了 `LimitNOFILE=65535:524288`**。

- **Gemini 会话上限、队列与 socket 重试（#2585）**：
  - **做了什么**：10 个文件（`gemini-host.py`、`routing-config.mjs`、`error-policy.mjs`、`host-client.mjs`、`routes.mjs`、面板设置页、服务单元模板，测试并入既有的 `gemini-host`、`gemini-routing-config`、`gemini-host-shards.py`），+354 / −141。
  - **验证**：合并后的 `dev`（`36ede1dcc`），Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联 42 个文件 1048 个用例，本机复跑后只有已知基线红 `native-handoff`；`gemini-host-shards.py` 与授权对齐脚本通过；`tsc -b` 通过。手破 9 处拦下 6 处。
  - **已知边界**：
    - **已部署的宿主升级后 `LimitNOFILE` 不会自动生效**：`gemini-maintenance.py` 只在宿主上还没有服务单元时才用模板，升级沿用现有单元文件。需要的话手动 `systemctl edit vm2api-gemini.service` 在 `[Service]` 下加 `LimitNOFILE=65535:524288` 后重启该服务。
    - 存活 3 处手破：流式推理请求（`hostStreamRequest`）的重试、重试时尊重外部取消信号、重试次数上限，这三条没有用例。
    - 没有在真实宿主上验证重启窗口内的重试；作者在测试宿主上验证了 `max_queue` 与 `LimitNOFILE`（新装路径）。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：控制面（Node）与 Gemini 宿主脚本（`gemini-host.py`）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.035 — 2026-12-02 · 会话侧请求（side-call）不再泄漏主会话的粘性键，判定收紧并支持 Responses 形状（#2579，#2545 的评审追补）

这一版只含 1 个合并（#2579，外部贡献者 @grain-lu）。#2545（v1.5.028）合并时，作者按评审写的修复提交恰好在合并前后被 force-push，没有进入合并快照；本 PR 把它补上。

**这一版会改变的行为（升级前请读）**：
- **不占会话座位的 side-call 不再绑定主会话的粘性键，也不带 `familyKey`**：此前它溢出到别的节点后，如果那个节点的凭据失效，会经 `releaseSticky` 把主会话在健康节点上的粘性绑定驱逐掉。
- **side-call 的文本上限从 200 字收紧到 120 字**，降低把真实首轮当成 side-call 的概率；代价是 120–200 字的真实 side-call 会重新排进会话 FIFO（作者评估为有界接受）。
- **OpenAI Responses 请求（`input` 里的单条 `input_text`）也能被识别为 side-call**；判定同时看入站体与转换后的请求体。

- **side-call 评审追补（#2579）**：
  - **做了什么**：6 个文件（`failover-runner.mjs`、`sticky-router.mjs`、`handle-protocol.mjs`，测试并入既有的 `failover-runner`、`sticky-router`、`api-backend`），+126 / −32。
  - **验证**：合入 v1.5.034 之前的 `dev`，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261，关联 69 个文件只有已知回归 `native-handoff` 红。手破 5 处拦下 2 处。
  - **已知边界**：存活 3 处——side-call 去掉 `familyKey`、识别 Responses `input` 形状、同时看 `ctx.body`，这三条新行为没有用例；没有用真实 CLI 流量回放。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.034 — 2026-12-02 · Gemini 输出超过 `max_tokens` 或命中 stop_sequences 时返回截断结果，不再整轮 502（#2582，修 #2572）

这一版只含 1 个合并（#2582，自有 PR）。

**这一版会改变的行为（升级前请读）**：
- **Gemini 请求的输出超过 `max_tokens`（原生入口是 `generationConfig.maxOutputTokens`）或命中 stop_sequences 时，返回 200 和截断的结果**：Anthropic 入口 `stop_reason: "max_tokens"`，原生入口 `finishReason: "MAX_TOKENS"`，流式会补齐 `message_delta` / `message_stop`。v1.4.305 到 v1.5.033 期间这种情况整轮返回 502 `native turn cancelled`（`upstream_status: 499`），已生成的内容全部丢失；Claude Code 发出的 `max_tokens` 很小的辅助请求（例如额度检查）用 Gemini 模型时全部 502。
- 真正的取消（客户端断开、worker 取消）不受影响，仍按原样报错。

- **本地截断与取消回声（#2582）**：
  - **根因**：CRAGGemini 会剥掉 `max_tokens`，上限由控制面在直连 passthrough 里自己执行：到上限就截断并取消上游这一轮。CRAGGemini 用流内错误帧回应这次取消（409 `cancelled` / "native turn cancelled"），控制面把这个自己取消的回声当成上游失败。#2273（v1.4.305）引入，原有用例把取消模拟成断开连接，所以一直全绿。
  - **做了什么**：2 个文件（`src/lib/gemini/scheduler.mjs` 的 `consumePassthroughStreamResponse`，回归并入既有的 `gemini-native-tool-contract.test.mjs`）。只在本地已截断之后、且错误帧形状是取消回声时才忽略它。
  - **验证**：`gemini-native-tool-contract` 172/172（新增 Anthropic / 原生 × 流式 / 非流式 4 例）、`gemini-foundation` 50/50、`gemini-request-log` 59/59、`gemini-convert` 39/39；Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261，关联 117 个文件除已知回归外全绿。报告者的 4 种复现加 stop_sequences 从 502 变为 200。手破 3 处各被拦下。
  - **已知边界**：截断后 `output_tokens` 可能记为 0（取消后不一定再有 usage 帧），真实 CRAGGemini 是否带 usage 未核实；上游在截断后仍会生成到被取消为止，Google 侧 token 不因 `max_tokens` 节省（需要 agy / ACP 支持输出上限）；没有在真实 CRAGGemini 上跑。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.033 — 2026-12-02 · 修复 Gemini 运行时额度探测必定失败（v1.5.023 起），`/usage-probe` 现在会发到宿主（#2575，修 #2567）

这一版只含 1 个合并（#2575，自有 PR）。

**这一版会改变的行为（升级前请读）**：
- **v1.5.023 到 v1.5.032 期间，Gemini 运行时额度探测（定时的 `usage_probe_interval_secs` 与面板“探测额度”）每次都在控制面失败**，记为 `gemini_usage_probe_failed`，请求从未发到宿主；面板上的 Gemini 额度只能靠账号检查与模型刷新更新。1.5.033 修好后，探测会按配置的间隔真正运行 `agy -p /usage`。
- **后果**：升级后会开始对每个启用的 Gemini 账号定时执行 `/usage` 探测（与 v1.5.023 设计时一致），额度读数会比之前及时；之前处于探测退避的账号会在下一轮重新尝试。

- **额度探测归属查询（#2575）**：
  - **根因**：`src/lib/gemini/routes.mjs` 的 `createGeminiPanelUsageProbeMonitor` 调了不存在的 `geminiOwnersRepo.ownerOf(id)`（生产传入的 owners 对象只有 `getOwner`，同文件其他 4 处都用 `getOwner`），#2528 引入。#2567 报告者手工 curl 得到的 `503 network_prepare` 是另一回事：手工请求用 `socks5://` 且不带出口选项，与常驻推理池的出口指纹不同，被宿主的单槽位出口身份不变量拒绝；控制面发出的参数与推理一致，不会冲突（读代码并直接调宿主函数验证，没有在真机上跑）。
  - **做了什么**：2 个文件（`routes.mjs` 一行，回归并入既有的 `gemini-host.test.mjs`），+38 / −1。
  - **验证**：`gemini-host` 51/51；Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261，关联 26 个文件本机复跑全绿。新用例用和 `server.mjs` 同形状的 owners 对象，在未修复代码上为红；手破 2 处各被拦下。
  - **已知边界**：没有在真实宿主上跑 `agy -p /usage`；宿主侧两处小问题未修（`network_prepare` 失败不写 `usage_probe_error`；请求体不带 `proxy_url` 时取“记住的出口”用错下标，只影响手工调用）。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`；`bench-20k`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.032 — 2026-12-02 · 修复 1.5.031 引入的回归：模型真的跑了的 Gemini 原生工具续接轮不再被误折叠进父日志（#2571）

这一版只含 1 个合并（#2571，自有 PR）。

**这一版会改变的行为（升级前请读）**：
- **修复 1.5.031 的回归**：1.5.031 里的 #2553 把“本地工具排空”的判定改成只认 `provider_result` 里的模型字段，丢掉了原生 Gemini 帧 `modelVersion` 这个上游证据。结果是：原生 `google.gemini` 入口上、上游帧带 `modelVersion`（模型确实推理过）的工具续接轮，会被当成本地工具排空折叠进父请求的日志、`usage` 记为 0，造成这类轮次漏计。1.5.032 恢复用 #2435 的上游证据字段判定；#2553 新增的显式 `local_tool_drain` 标记照常生效。Responses / Chat / Anthropic 格式化出口不受影响（它们的 `model` 回显本来就不算证据）。
- **升级建议**：已经升级到 1.5.031 的，请升级到 1.5.032；1.5.031 运行期间原生入口上被误折叠的轮次，其 `usage` 不会被自动补回。

- **原生 `modelVersion` 证据（#2571）**：
  - **根因**：`src/lib/gemini/scheduler.mjs` 的折叠条件 `(explicitLocalToolDrain || !providerModelFromResult(collected.providerResult))`；`collected.providerModelVersion` 才是同时包含 `provider_result` 与原生帧 `modelVersion` 的上游证据字段。`gemini-native-tool-contract.test.mjs`（不在 `test:ci`）在 1.5.031 上 166/168，#2553 合并前我已在 PR 上指出并建议了本修法。
  - **做了什么**：1 个文件 1 行条件（加注释）。
  - **验证**：`gemini-native-tool-contract` 168/168、`gemini-request-log` 59/59、`gemini-foundation` 50/50、`refusal-session-block` 24/24；Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261，关联 117 个文件除已知回归外全绿。手破 2 处（去掉显式标记、退回 #2553 写法）各被拦下。
  - **已知边界**：没有用真实 CRAGGemini 0.6.7 跑 ACP 工具续接。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`；`issue-1776-active-usage-reconcile`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.031 — 2026-12-02 · Gemini 工具排水续传归并日志并钉选 CRAGGemini 0.6.7（#2553）；拒答与封号证据日志独立归档防清理（#2546）；上游 400 会话封锁排除 KYC、停用工作区与过载误伤（#2568）

这一版含 3 个合并（#2553 自有 PR、#2546 外部贡献者 @DoyoDia、#2568 自有 PR），全部经独立代码审查与 CI 验证后按序合入 `dev`。

**这一版会改变的行为（升级前请读）**：
- **#2553：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 钉选升级为 `payload-2026.12.02-gemini-0.6.7`**（5 项资产 sha256/大小与预发布逐字节一致，零密钥轮换，`crag-license-public.pem` 保持 `f6e3ef3a...`，无明文核心）；Gemini ACP 工具调用排水续传归并到父请求日志展示与统计（SQLite `UsageLogsRepo` / PostgreSQL `PgLogWriter` / 面板 `UsageLogsView` 一致，保留租户隔离）。
- **#2546：新增 SQLite 迁移 `079_refusal_evidence_logs.sql` 与 PostgreSQL 迁移 `020_refusal_evidence_logs.sql`（新表 `refusal_evidence_logs`）**，升级时自动执行并已接入 `sqlite-to-pg` 迁移清单；在常规日志保留期清理前独立归档拒答/封号证据记录，查询时按 `attempt_no` 合并实时与已归档尝试详情。
- **#2568：上游 400 会话封锁不再误封 KYC / 停用工作区与瞬态过载请求**：`UPSTREAM_400_ACCOUNT_DISABLED_RE` 补充匹配 `identity verification is required` 及 `deactivated_workspace` / `workspace[_ -]?(deactivated|disabled|suspended)`；`classifyUpstream400` 补充解析 OpenAI Responses 嵌套 `body.response.error`，并将 400 包装的瞬态过载错误（`upstream_overloaded`：`server_is_overloaded`、`slow_down`、`selected model is at capacity` 等）排除出会话封锁。

- **Gemini 工具排水归并日志与 CRAGGemini 0.6.7（#2553，自有 PR）**：
  - **做了什么**：12 个文件，+853 / −72；更新 `deploy/payload.json` 钉选至 `payload-2026.12.02-gemini-0.6.7`，控制面 SQLite/PG 日志仓储与面板日志视图支持 ACP 工具排水续传归并到父日志。
  - **验证**：GitHub Actions `ci` 与 `pg-redis-integration` 全绿；逐项核对 `payload-2026.12.02-gemini-0.6.7` 5 项资产与零密钥轮换，核对 SQLite/PG 一致性与 RBAC 隔离。
  - **已知边界**：未在真实线上 `ph24` / `claudeify` 节点实机回归。
- **拒答与封号证据日志归档（#2546，外部贡献者 @DoyoDia）**：
  - **做了什么**：14 个文件，+1061 / −30；新增 SQLite `079` / PostgreSQL `020` 迁移与 `refusal_evidence_logs` 归档及查询回退逻辑，按 `attempt_no` 合并实时与归档尝试记录并补齐单测。
  - **验证**：GitHub Actions `ci` 与 `pg-redis-integration`（实库 PG 迁移与读写）全绿；独立审查通过（0/5 社区风险）。
  - **已知边界**：未在真实 `ph24` 生产库跑过迁移演练。
- **上游 400 排除 KYC、停用工作区与过载误伤（#2568，自有 PR）**：
  - **做了什么**：5 个文件（`src/lib/core/refusal-guard.mjs`、`web/src/features/risk/upstream-400.ts`、`docs/RISK.md`、`test/unit/refusal-session-block.test.mjs`、`web/src/features/risk/model.test.ts`），+174 / −9。
  - **验证**：手破 4 处断言全部红转绿；本地 Biome、`node --check`、定向 Node 单测 64/64、`npm run test:ci` 13/13、前端 `model.test.ts` 11/11、`web test:ci` 9/9（101 例）、`typecheck`、`eslint`、`vite build` 及 GitHub Actions `ci` 全绿。
  - **已知边界**：仅匹配已知错误文案与 `body.response.error` 结构，未在真实线上流量回放。
- 部署说明：含控制面（Node）、前端（`web/`）、**SQLite `079` / PostgreSQL `020` 数据库迁移**及 **`deploy/payload.json` 默认 Gemini 钉选更新（`payload-2026.12.02-gemini-0.6.7`，无密钥轮换）**；随镜像发布。

## 1.5.030 — 2026-12-02 · 同一条 Responses WebSocket 连接保持槽位粘性，续传继承首轮的 instructions / tools（#2560）

这一版只含 1 个合并（#2560，外部贡献者 @Gooda-git）。

**这一版会改变的行为（升级前请读）**：
- **没有显式会话键的 `/v1/responses` WebSocket 连接，同一条连接上的各轮复用连接级会话 ID**（此前每一帧重新生成随机 ID，非串联轮次或错误恢复后的请求会换槽）；连接里多个对话仍按 `prompt_cache_key`、`session_id`、`thread_id` 或 `client_metadata.{session_id,thread_id}` 分开。
- **会话身份解析现在也读请求体的会话键与 `client_metadata` 里的会话键**（此前有 `inbound` 时只看 `inbound`）；这会影响所有协议的调度粘性判定。
- **WebSocket 续传（`previous_response_id`）在后续帧没有覆盖时继承首轮的 `instructions`、`tools`、`tool_choice`、`parallel_tool_calls`**（不继承 `generate`）；带串联标识的续传保留会话 FIFO，WebSocket 请求不再被当成短探测请求。

- **Responses WebSocket 槽位粘性（#2560）**：
  - **做了什么**：7 个文件（`identity-rewrite.mjs`、`responses-ws.mjs`、`handle-protocol.mjs`、`handle-codex.mjs`，测试并入既有的 `responses-ws`、`identity-rewrite`、`handle-codex`），+512 / −16。
  - **验证**：合入含 v1.5.029 的 `dev`，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联 61 个文件 1480 例只有已知回归 `native-handoff` 红。手破 6 处拦下 4 处。
  - **已知边界**：存活 2 处——WebSocket 请求强制非短探测、`handle-codex` 传 `wsChainSessionId`，没有用例；没有用真实 Codex CLI 的 WebSocket 连接回放。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`（`v1.5.015` 起，根因未定位）；`issue-1776-active-usage-reconcile`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.029 — 2026-12-02 · Gemini 上游 429 带长重试提示时不再同号重试，`max_same_account_retries: 0` 也能关掉它（#2561，#2554 的重试放大部分）

这一版只含 1 个合并（#2561，自有 PR）。

**这一版会改变的行为（升级前请读）**：
- **Gemini 请求遇到上游 429 时，如果上游给的重试提示超过 5 秒，不再先在同一账号重试一次，而是直接换号**；此前即使提示是 30 秒，也只等 250ms 就同号重试（几乎必然再 429）。没有提示或提示在 5 秒以内时不变，仍先同号重试一次。
- **`failover.max_same_account_retries: 0` 现在也会关掉 Gemini 的同号 429 重试**；此前这个设置对它不起作用。
- **后果**：4 个账号都回 429、且都带长提示时，单个请求的上游尝试从 8 次降到 4 次；请求失败得更快。

- **Gemini 同号 429 重试（#2561）**：
  - **根因**：`src/lib/gemini/scheduler.mjs` 的 `canRateLimitRetryOnce` 不看上游重试提示、不走 `max_same_account_retries` 的预算，又和换号交替，默认上限 `max(2, (max_account_switches + 1) × 2) = 8`，于是 #2554 报告的单请求 7–8 次 429。
  - **做了什么**：3 个文件（`scheduler.mjs`，测试并入既有的 `gemini-scheduling-status` 与 `gemini-foundation`），+65 / −1。`gemini-foundation` 里“3 个账号都 429、提示 15–90 秒时打 6 次”的旧断言钉住的正是这个放大行为，改为 3 次。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联 117 个文件 2696 例，容器里失败的 8 个文件本机复跑后只剩已知回归 `native-handoff`。新用例 4 种情形，在未修复代码上为红；分别去掉两个新条件各被拦下。
  - **已知边界**：上游为什么对配额充足的账号回 429 还没有数据（已在 #2554 请报告者补 `attempt_count` 与上游 reason）；Rust 侧对没有提示的 429 只降排序不冷却，跨请求仍可能反复打到同一批账号；不加“两个账号都 429 就停”的规则。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`（`v1.5.015` 起，根因未定位）；`issue-1776-active-usage-reconcile`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。

## 1.5.028 — 2026-12-02 · 全平台显示与手动设置订阅到期时间（#2487）；Claude Code 会话侧请求不再排在 FIFO 后（#2545，修 #2541）；有活跃会话的 Codex 槽按陈旧时间补采 `/usage`（#2544）；Claude Team 席位按官方 profile 显示（#2538）；JEV 可选快模型预筛（#2536）；Gemini 定时账号检查超时不再误判健康账号（#2555）；修复过期测试夹具（#2549）

这一版含 7 个合并（#2549、#2487、#2545、#2544、#2538、#2536，以及发版 PR 等 CI 期间合入的 #2555）。v1.5.027 的发布还在构建时，#2549、#2487、#2545、#2538、#2536 已被共用的 `dofastted` 身份在 19:19–19:30 连续合入 `dev`，无法再按 PR 拆开；#2544 由我在 19:26 合入，一并发出。#2545、#2544 合并前我在含 v1.5.027 的 `dev` 上做过验证（#2545 的验收评论在合并后补发，合并的头就是我验证过的头）；#2487、#2538、#2536 合并时 PR 上没有验收评论，我在合并后补做了体检和手破；#2536 合并的头 `b957d3a91` 是作者在我验证 `8f224cb92` 之后重做的提交，我对新头重新验证；#2549 只改测试。

**这一版会改变的行为（升级前请读）**：
- **#2487：所有平台的槽位都有“订阅到期”字段**（`subscription_expires_at` + `subscription_expires_source`：`manual` / `oauth`）。GPT / Codex 仍从 `id_token` 自动解析；Claude 与 Gemini 上游不返回，管理员可在操作菜单或徽章上手动设置（`YYYY-MM-DD`、ISO 时间或时间戳，传空清除），通过既有的 VM / Gemini 环境 PATCH 接口写入。手动值绑定设置时的账号（`account_uuid` / `chatgpt_account_id` / 邮箱），槽位换号或带清凭据的重建后旧日期不再沿用。列表、机架卡、详情页只在有值时显示，号池列表可按订阅到期排序。无数据库迁移。
- **#2538：Claude 槽位经 OAuth profile 确认为 Team 时，列表和详情显示官方套餐与席位**（Team Premium / Team Standard 等），不再显示本地推断的 Pro；结果只在 profile 的账号与组织都与槽位当前一致时保存与显示，较旧的探测响应被丢弃，凭据换绑时清掉旧快照。
- **#2536：JEV 风控新增可选的“快模型预筛”**（`jev_intercept.prescreen`：`enabled`、`base_url`、`api_key`、`model`、`system_prompt`、`timeout_ms`，默认关闭）。开启后只调用配置的 OpenAI 兼容 `/v1/chat/completions` 端点、不再调用 `/v1/systemone`；送审文本是结构化抽取的 `<sys>` / `<transcript>`（去掉 Claude Code 原生提示，保留用户 system、用户消息与上传文本，上限 100 行 / 约 1000 token）；预筛上游出错、超时或返回无法解析时一律放行（fail-open），不继承 JEV 的 `fail_open=false`。`api_key` 在配置读取接口里被屏蔽。
- **#2545：满足以下全部条件的 Anthropic 请求不再占用会话座位，也就不再排在同一会话正在生成的长轮次后面**：没有 `tools`；只有一条 `user` 消息，内容是纯文本且不超过 200 字符；system 里同时带有 `x-anthropic-billing-header` 与 “You are Claude Code”。这类请求是 Claude Code CLI 在主轮生成期间发的起标题、压缩触发、心跳，此前会被 SessionGate FIFO 卡住几十秒到两分多钟（#2541）。粘性路由不变，仍走原槽位。
- **后果（#2545）**：同一会话里符合上述形态的请求可能与主轮并发到达上游。
- **#2544：用量探测监控以前对 Codex 槽一律不按陈旧时间补采**（`usageProbeActive` 对 Codex 写死返回 false），只有窗口重置之后才补一次，窗口中途烧满的 Codex 槽会一直顶着旧读数被优先调度。现在**有活跃粘性绑定的 Codex 槽**按 `stale_sec` 补采 `/usage`，与 Claude 槽一致。
- **后果（#2544）**：对 OpenAI `/usage` 的请求会比以前多（每个活跃 Codex 槽每个 `stale_sec` 至多一次）。

- **会话侧请求绕过 FIFO（#2545）**：
  - **做了什么**：4 个文件（`src/lib/pool/sticky-router.mjs` 新增 `isSessionSideCall`，`src/lib/protocol/handle-protocol.mjs` 接入 `seatless`，测试并入既有的 `sticky-router`、`api-backend`），+162 / −2。
  - **验证**：合入含 v1.5.027 的 `dev` 重验，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联测试只有已知的 `native-handoff` 红。手破 6 处拦下 5 处。
  - **已知边界**：存活 1 处——单条 user 消息里的 `tool_result` / 图片等结构块不再否决这条规则没有用例；只覆盖 Anthropic 入口；没有用真实 CLI 流量回放。
- **Codex 槽陈旧补采（#2544）**：
  - **做了什么**：2 个文件（`src/server.mjs`，测试并入既有的 `usage-probe-monitor.test.mjs`），+57 / −2。
  - **验证**：合入含 v1.5.027 的 `dev` 重验，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；关联 16 个文件除过期夹具（已由 #2549 修复，叠加后 `usage-probe-monitor` 全绿）外全绿；手破 2 处（codex 分支退回 `false`、节点键写错成 `claude_vm`）都被新用例拦下。
  - **已知边界**：没有在真实 Codex 槽上观察补采，也没有统计实际请求量。
- **订阅到期（#2487，外部贡献者 @Gooda-git）**：
  - **做了什么**：31 个文件，+1744 / −23（后端 `src/lib/vm/subscription-expiry.mjs` 等 8 个文件，前端徽章、设置弹窗与排序）。新增了一个测试文件 `test/unit/subscription-expiry.test.mjs`（规范优先并入既有测试文件，这里没有）。
  - **验证（合并后补做）**：合并后 `dev` `63750a7f4` 上 Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；以 #2549 合并点为起点的关联测试 127 个文件 2322 例，容器里失败的 9 个文件本机复跑后只剩已知基线红的 `issue-1776-active-usage-reconcile`；前端 `test:ci` 加本 PR 改动的 4 个测试文件共 13 个文件 152 例全绿，`tsc -b`、`vite build` 通过。
  - **手破**：5 处拦下 3 处（手动到期日不再绑定账号、日期溢出（如 `2026-02-31`）不再拒绝、OAuth 值压过手动值）；**存活 2 处**：秒级时间戳不再换算成毫秒、邮箱账号键不再转小写，`subscription-expiry` 测试仍全绿——前者会把秒级时间戳当毫秒存成 1970 年附近的日期并被范围校验拒掉，后者会让大小写不同的同一邮箱被当成换号而丢掉手动日期，都没有用例。
  - **已知边界**：没有在真实槽位上设置或显示过；`oauth` 来源只有 GPT / Codex。
- **JEV 快模型预筛（#2536，自有 PR）**：
  - **做了什么**：6 个文件（`src/lib/protocol/jev-intercept.mjs`、`intercept-gate.mjs`、`scripts/jev-replay.mjs`、前端风控设置页与类型，测试并入既有的 `jev-intercept.test.mjs`），+900 / −15；PR 早先夹带的 `docs/OAUTH.md` 表格重排在合并的版本里已去掉。
  - **验证（合并后补做，针对合并的头 `b957d3a91`）**：`dev` `24df21ea1` 上 `test:ci` 261/261；以 #2538 合并点为起点的关联 11 个文件 281 例全绿；前端 `test:ci` 101/101，`tsc -b` 通过。
  - **手破**：7 处拦下 5 处（开启预筛仍走 systemone、接线仍用旧的文档抽取、阈值方向写反、上游非 2xx 改为拦截、`api_key` 不再屏蔽）；**存活 2 处**：`category === "benign"` 也拦截、行数上限 100 改成 1000，没有用例。
  - **已知边界**：新增的约 200 行设置界面没有前端测试；没有对真实快模型端点做过判定质量评估，预筛的准确率取决于所配模型与提示词。
- **Claude Team 席位显示（#2538，外部贡献者 @xidongyuandong）**：
  - **做了什么**：13 个文件（`src/lib/oauth/oauth-identity.mjs` 等 8 个后端文件、`web/src/lib/vm-status.ts` 与类型，测试并入既有的 `subscription-plan.test.mjs` 与 `vm-status.test.ts`），+282 / −23；新字段随槽位记录保存，无数据库迁移。
  - **验证（合并后补做）**：`dev` 上 Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；以 #2544 合并点为起点的关联测试 99 个文件 1807 例，容器里失败的 8 个文件本机复跑后只剩已知基线红的 `issue-1776-active-usage-reconcile`；前端 `test:ci` 加 `vm-status` 共 10 个文件 163 例全绿，`tsc -b` 通过。
  - **手破**：3 处拦下 2 处（保存时不校验账号/组织、不拒绝更旧的响应）；**存活 1 处**：展示时不再校验快照的账号/组织（换号后若旧快照未被清掉会显示旧席位），`subscription-plan` 仍全绿——当前换绑路径会清掉快照，所以这道展示守卫是第二层保护，但没有用例。
  - **已知边界**：没有用真实 Team 账号的 OAuth profile 验证。
- **Gemini 定时账号检查超时不再把健康账号判成异常（#2555，自有 PR；在本版发版 PR 等 CI 期间合入，补记）**：
  - **这一版会改变的行为**：宿主对 OAuth 账号的多阶段读取超时统一放宽到 35 秒（此前 17 秒硬超时，令牌续期窗口内实测 16.7 秒已贴边），`fetchAvailableModels` / `retrieveUserQuotaSummary` 单次超时 10 → 15 秒，`loadCodeAssist` 回退循环加总时间预算；定时检查（`periodic: true`）对已健康账号的瞬态失败要连续 2 次才改状态；超时与子进程异常保留结构化的 `error_code` / `error_message` / `http_status`。需要随控制面一起更新宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`）才生效。
  - **做了什么**：5 个文件（2 个宿主 Python 脚本、`src/lib/gemini/routes.mjs`，测试并入既有的 `gemini-account-and-auto-provision.py` 与 `gemini-scheduling-status.test.mjs`），+313 / −9。
  - **验证（合并后补做）**：`dev` `40795a6a4` 上 `py_compile` 两个宿主脚本通过，`gemini-account-and-auto-provision.py`、`gemini-host-license-align.py` 通过；Node 侧 `test:ci` 261/261，以发版合并点为起点的关联 26 个文件 592 例，容器里失败的 3 个文件（容器缺 python3 的基线）本机复跑全部通过。PR 自带 3 处手破（阈值改 1、禁用回退预算、去掉 `periodic: true`）各被拦下；PR 正文另有 `claudeify` 实测的分段耗时。
  - **已知边界**：没有在 `ph24` 上验证；放宽超时意味着真正挂死的账号读取要多等约 18 秒才被判失败。
- **过期测试夹具（#2549，自有 PR，只改测试）**：`usage-probe-monitor.test.mjs` 的 `liveExtra` 把 5h 窗口重置时间写死为 `2026-12-01T16:00Z`，日期过去后两例在所有分支上变红（不在 `test:ci`），#2544 的 PR CI 红灯就是它。改为相对当前时间 3 小时后重置；改回固定日期这 2 例重新变红。
- **仍然存在的已知基线红**：`native-handoff` 的 `#1845`（`v1.5.015` 起，根因未定位）；`issue-1776-active-usage-reconcile`（此前已知）。
- 部署说明：控制面（Node）、前端与 Gemini 宿主脚本（#2555）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。本发布不部署。


## 1.5.027 — 2026-12-02 · 修复流式思考预提交后 Gemini `acp_builtin_tool_denied` 漏封禁与原文案透出，并钉选 CRAGGemini 0.6.6（#2550）

这一版含 1 个合并（#2550），配套闭源内核 PR `dofastted/antigravity-cli-proxy#38` 与零密钥轮换 prerelease `payload-2026.12.02-gemini-0.6.6`。

**这一版会改变的行为（升级前请读）**：
- **CRAGGemini 0.6.6（`deploy/payload.json` 钉选 `payload-2026.12.02-gemini-0.6.6`，公钥指纹 `f6e3ef3a…` 零轮换）**：在流式开启思考时，即使 250ms 思考宽限期已下发思考帧（`delivered_any_frame=true`），只要尚未输出可见正文或 API 工具调用（`observed_output=false`），模型尝试调用被禁宿主内置工具被拒后仍会在同一会话内执行 1 次自动续写恢复，大幅降低误杀频率。
- **控制面已提交流兜底封禁与文案统一（#2550）**：若 1 次续写后仍触发 `acp_builtin_tool_denied`（零可见输出），即使因思考帧已提交 HTTP 200（`committed/headersSent=true`），`refusal-guard.mjs` 与 `routes.mjs` 现在会放行该错误写入 10 分钟会话封禁（阻断坏会话反复重试），并在全部 4 种线协议（Gemini 原生、Anthropic、OpenAI Chat、OpenAI Responses）的 SSE error 帧中改用第 7 场景封控文案（支持默认温和与 5 套商用预设），不再把裸英文 `model attempted disabled host built-in tool and produced no API output` 透出给客户端。其余已提交错误（400/404/413/422/502/超时/`partial_output_nonretryable`）仍严格保持不封禁。

- **验证**：合并前独立验收（`0173a8dd1`）：`node --check`、Biome 4/4、`gemini-host-license-align.py`、`*payload*` 4/4、8 套关联后端单测 274/274、`test:ci` 13/13 与 PR #2550 CI 全绿；3 处手破全部真红拦截（取消已提交 `acp_builtin_tool_denied` 放行、取消已提交流 SSE 封控文案改写、放宽已提交非 ACP 400 封禁）；闭源 `antigravity-cli-proxy#38` `cargo test --locked` 317/317、`install-gemini-payload.mjs --check` 通过、`readelf -V <= GLIBC_2.34`。

## 1.5.026 — 2026-12-02 · Gemini 跨账号切换铸全新会话 ID 并净化历史（#2512）；crag-debian13 共享仓随 CRAG 同步配套 Claude Code（#2533）；可选拦截 T3 Code（#2537）；槽位统一编号与凭证生命周期统计（#2522）；`cli-node` 钉选 cache-prefix-v2（#2540）

这一版含 5 个合并（#2512、#2533、#2537、#2522、#2540）。它们由共用的 `dofastted` 身份在 17:48–18:07 连续合入 `dev`，中间没有发版，回头无法按 PR 拆开，只能合成一版发出。#2512 我在合并前验证过，补了 3 个提交，合并的头 `0c4f6c486` 就是我验证过的头，验收评论在合并后补发。#2533、#2537、#2522、#2540 合并时 PR 上都没有验收评论，我在合并后的 `dev` 上补做了体检和手破，结果写在下面。

**这一版会改变的行为（升级前请读）**：
- **#2533：`crag-debian13` 槽启动或同步 CRAG 时，会把该 CRAG 发行包 `manifest.json` 声明的官方 Claude Code 二进制一起落到共享仓 `<store>/claude/versions/<ver>/claude` 并切换 `<store>/claude/current`**；共享仓目录不存在时会自动创建。`scripts/update-crag.mjs` 对 `crag-debian13` 槽在收尾时校验共享仓里的 CRAG 与 Claude Code 是否与目标一致，不一致报 `crag_shared_store_mismatch:<vm>` 并失败（fail-closed）。镜像内 `/etc/kin-claude` 的标记从 `claude-code=2.1.321` 改为 `claude-code=store-managed`（仓库里没有代码读取它）。
- **#2522：新增 SQLite 迁移 `078_slot_identities_and_credential_lifecycles.sql` 与 PostgreSQL 迁移 `019_slot_identities_and_credential_lifecycles.sql`（新表 `slot_identities`、`credential_lifecycles`）**，升级时自动执行；启动时会按平台前缀（如 `vm-a-01`）给所有 Claude / Codex / Gemini 槽位回填统一编号，编号单调递增不复用；仍是旧默认名（空、`01`、`vm-01` 等）的槽位显示名会被改成新编号，物理 `vm.id` 与 Gemini 授权标识不变。新增 `GET /api/panel/credentials/lifecycles`（普通用户只看自己的槽位）与面板里的凭证生命周期统计；日志列表与详情改为显示统一编号、邮箱和实时阶段。
- **#2540：`cli-node` 钉选改为 `payload-2026.12.02-cli-node-cache-prefix-v2`**（`deploy/payload.json` 与 `deploy/arm64-cli.json` 同步），包含零计费 `cch` 占位位置固定、`CLI_IDENTITY` 的 `cache_control` 保留等前缀稳定性修复；`install.sh` 默认升级会把槽位同步到新的 `cli-node`。
- **#2537：新增默认关闭的「拦截 T3 Code」开关**（`routing.compatibility.blocked_clients.t3_code`），开启后按 system 里 T3 Code 自有的运行标记或 `mcp__t3-code__` 工具识别并拒绝；不开启时行为不变。另外，多个可拦截客户端的标记同时出现时，现在只在已开启的规则里匹配，已关闭的 OpenClaw 规则不再遮住已开启的规则。
- **Gemini（CRAGGemini）请求从一个账号切到另一个账号时，出站 `conversation_id` 改为一个全新、互不相关的 `cs_<24hex>`**，并带 `sessionReset`。此前是在前一个账号的 ID 后面拼 `_r1` / `_r2`，会把前一个账号的会话 ID 前缀带给新账号。同一账号上的会话冲突恢复仍然用 `_r1`，不变。
- **切号后的请求体会被净化**：剥掉历史里的思考签名（`thoughtSignature` / `thought_signature` 与 `thought` 部分、Responses 的 `reasoning` 项）、会话句柄（`conversation_id` / `session_id` / `thread_id` / `prompt_cache_key` 等）和（有完整历史时的）`previous_response_id`；显式工具 ID 映射到新账号自己的 ID 空间，响应里的工具 ID 再映射回客户端空间；不再透传 `x-codex-turn-metadata` 请求头。覆盖 Gemini 原生、Anthropic、OpenAI Chat 与 Responses 四种线协议。
- **后果**：切号后的第一轮上游缓存一定不命中（新会话）；之后同一账号上的轮次复用新的会话 ID，前缀保持逐字节一致，缓存可以继续命中。

- **跨账号会话净化（#2512）**：
  - **做了什么**：3 个源码文件（`src/lib/identity/session-switch-purify.mjs` 新增无状态的多协议净化与反映射函数，`src/lib/gemini/scheduler.mjs`、`src/lib/gemini/direct-client.mjs`），测试并入既有的 `gemini-session-conflict`、`identity-rewrite`、`convert-stream`、`gemini-foundation`，共 7 个文件 +1366 / −40。
  - **验证**：合入 v1.5.025 之后 `dev` 的树：`test:ci` 260/260；关联测试（Node 22 容器，真实 `kin-scheduler`）2624 例通过 2605，失败的 8 个文件本机复跑后只剩 `native-handoff`（下面的已知回归），其余 7 个只在容器里红（`gemini-session-conflict` 的第 11 例在 `dev` 的同一容器里同样失败，容器镜像缺 python3）。本机 `gemini-session-conflict` 19/19、`gemini-foundation` 50/50、`identity-rewrite` 33/33、`convert-stream` 24/24。
  - **合并前发现的问题**：`gemini-foundation.test.mjs`（不在 `test:ci`）有 3 个用例仍断言旧的 `_r1` / `_r2` 形式，PR 自己的 CI 是绿的；属于测试没跟上，不是代码缺陷，已改到新契约。
  - **手破**：共 20 处，原有用例拦下 11 处；补 2 条用例后再拦下 3 处。**仍存活 6 处**：`accountChanged` 的 `continuationBinding` 来源与重启续传守卫 `!accountChanged`（与其它来源重叠，没找到只靠它们触发的真实路径）；`sessionPurified` 里的 `alreadyPurifiedOnAccount`、`hasForeignTools`（被其它子句蕴含，等价变异）；调度器传给净化函数的 `stripPreviousResponseId` / `stripSessionHandles` 实参（函数本身有单元用例，Responses / Chat 经调度器的端到端没有用例）。
  - **已知边界**：没有对真实 Gemini 上游或真实账号验证；Codex 路径的切号净化不在本版（PR 自述延后到下一阶段）。
- **共享仓同步配套 Claude Code（#2533，自有 PR）**：
  - **做了什么**：8 个文件（`src/lib/vm/wrap-cli-runtime.mjs`、`src/lib/vm/vm-runtime.mjs`、`scripts/update-crag.mjs`、`docker/kin-os/debian-13/Dockerfile`、`scripts/build-custom-debian13-os.sh` 与 3 个既有测试文件），+651 / −39；没有重打或钉选新的 `crag-debian13` 镜像，`deploy/payload.json` 不变。
  - **验证（合并后补做）**：合并后 `dev` `4aeb650cd` 上，`test:ci` 260/260；以 #2512 合并点为起点的关联测试 42 个文件 938 例（Node 22 容器），失败的 4 个文件（`kernel-router`、`kvm-crag-subscription-runtime`、`kvm-proxy-oauth-closure`、`wu3b-slot-user-runtime`）本机复跑全部通过，属于容器环境基线。手破 4 处：`sharedStoreClaudeMatches` 恒真、`update-crag` 去掉收尾校验两处被拦下；**存活 2 处**：Docker 挂载路径不再自动建仓、启动路径漏掉“Claude Code 二进制缺失时同步”这个条件，去掉后相关 4 个测试文件仍全绿。
  - **已知边界**：没有在真实 `crag-debian13` 槽或 `ph24` 上验证；上面两处存活说明这两个分支没有用例。
- **可选拦截 T3 Code（#2537，外部贡献者 @yongjun925）**：
  - **做了什么**：4 个文件（`src/lib/identity/blocked-clients.mjs`、`web/src/features/settings/protocol-pane.tsx`，测试并入既有的 `claude-code-only` 与 `protocol-switch-copy`），+180 / −5。
  - **验证（合并后补做）**：`claude-code-only` 40/40，前端 `protocol-switch-copy` 5/5，`tsc` 通过。手破 5 处全部被拦下：`blockedClientFor` 退回旧逻辑（已关规则遮住已开规则）、去掉工具前缀、分别去掉两个 system 标记、把标记放宽成任何提到 “T3 Code” 的文本。
  - **已知边界**：识别只依据可见标记，不是客户端身份认证；改写了 system 或工具名的客户端不会被识别。
- **槽位统一编号与凭证生命周期（#2522，自有 PR）**：
  - **做了什么**：118 个文件，+11302 / −506；后端新增 `src/lib/vm/slot-code.mjs`、`src/lib/stats/credential-lifecycle-tracker.mjs`、两套仓储与 SQLite `078` / PostgreSQL `019` 迁移，前端统一槽位编号与日志展示。
  - **验证（合并后补做）**：合并后 `dev` `c3db298d1`，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 261/261；以 #2537 合并点为起点的关联测试 241 个文件 4401 例，容器里失败的 14 个文件本机复跑后剩 4 个，全是此前已知的基线红：`bench-20k`、`issue-1776-active-usage-reconcile`、`native-handoff`（见下）与 `usage-probe-monitor`（夹具写死的重置时间 `2026-12-01T16:00Z` 已过期，`dev` 上同样失败，与本版无关）。真实 PostgreSQL 18 + Redis 8 上 7 个实库测试文件全绿，迁移 `019` 建出两张新表，重复执行为空操作。前端 17 个测试文件 188 例全绿，`tsc -b` 与 `vite build` 通过。
  - **手破**：作者自带 6 处；我另做 4 处，拦下 2 处（普通用户去掉租户过滤、编号不再递增）；**存活 2 处**：生命周期接口里 Gemini 记录的归属校验改成恒真（普通用户能看到别人的 Gemini 凭证生命周期）没有用例拦下——当前代码是对的，只是这道租户守卫没有测试；编号计数忽略库里已有最大号（只靠 settings 里的计数）也没有用例。
  - **已知边界**：普通用户的生命周期查询先取最多 1000 条再按可见槽位过滤，超过 1000 条时可能漏掉自己的记录；按 `slot_id` 过滤，槽位换了归属后新归属人能看到该槽位上旧凭证的历史记录。没有在 `ph24` 的真实库上跑过迁移。
- **`cli-node` 钉选 cache-prefix-v2（#2540，自有 PR）**：
  - **做了什么**：只改 `deploy/payload.json` 与 `deploy/arm64-cli.json`，把 `cli-node` 换成 `payload-2026.12.02-cli-node-cache-prefix-v2`（`27948444` 字节，`36431425…`），其余资产不变。PR 描述仍写着 v1（`89c11fff…`），v1 带有 #2494 的 ENOENT 回归，合并的最后一个提交 `b031f0fa9` 换成了 v2；我核对的是合并后的内容。
  - **验证**：`payload.json` 的 24 个条目逐项与对应 Release（`cache-prefix-v2` 13 个、`crag-5.0.3` 11 个）资产的大小与 sha256 比对，24/24 一致；`arm64-cli.json` 的 `cli_sha256` 与 `cli-node` 资产一致。
  - **已知边界**：`arm64-cli.json` 的 `source_sha256`（`c91c365c…`）对应私有源码仓，这里无法核对；没有运行这个二进制，也没有 Docker 槽、KVM 客机、custom-os 客机或 ARM64 的逐环境运行证据（按规范 §2 第 12 条记录缺口）。
- **仍然存在的已知回归（`v1.5.015` 起）**：`test/unit/native-handoff.test.mjs` 的 `#1845` 用例（debug 模式下 409 错误响应的调试记录里 `response.headers` 为 `null`，#2484 引入，根因未定位）仍然红，与本版无关。
- 部署说明：控制面（Node）改动随镜像发布；`crag-debian13` 镜像的 Dockerfile 与构建脚本改了标记，但本版没有重打或钉选该镜像；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.025 — 2026-12-02 · Gemini 缓存写入开始计费（按输入价 1×），内置价格表补上翻倍后的 `gemini-4-carbon`（#2539）

这一版只含 1 个合并（#2539）。两处价格数字（缓存写入按输入价 1×、carbon 为 8 / 40 / 0.4）都是维护者今天在对话里给出的决定，我只在 models.dev 上核对到 carbon 翻倍前的 4 / 20 / 0.2，没有取得 Google 官方价目页的证据。

**这一版会改变的行为（升级前请读）**：
- **Gemini 的缓存写入 token 现在会计费，单价等于该档位的输入价**（200K 以上档位用该档位自己的输入价）。此前内置表里恒为 0，已记录的 `cache_creation_tokens` 不计费；升级后同样的请求花费会变高。已落库的历史记录不会被重算。
- **管理员覆盖层和 models.dev 里缺省缓存写入价的 Gemini 行，同样按输入价 1× 补全**（此前补成 0）。Anthropic（5 分钟 1.25×、1 小时 2×）和 OpenAI（缺省 0）不变。
- **内置价格表新增 `gemini-4-carbon`：输入 8 / 输出 40 / 缓存读 0.4 / 缓存写 8（USD/百万 token）**，为 2026-12-02 翻倍后的价格。

- **缓存写入计费与 carbon 价格（#2539）**：
  - **做了什么**：4 个文件（`src/lib/admin/builtin-rates.mjs`、`src/lib/admin/price-catalog.mjs`，测试并入既有的 `price-catalog.test.mjs` 与 `pricing.test.mjs`），+101 / −8。
  - **验证**：`test:ci` 全绿；价格相关的 3 个测试文件 78/78，另有引用定价模块的 18 个关联测试文件全部 0 失败；`calculateCost` 实算 carbon 各 100 万 token 为 输入 8、输出 40、缓存读 0.4、缓存写 8，合计 56.4。手破 7 处（google 缺省缓存写入退回 0、`cache_1h` 不跟随、内置 `gemini()` 与 200K 以上档位退回 0、carbon 价格退回 4/20/0.2、删掉 carbon 条目、缓存读价写错）全部被拦下。
  - **已知边界（需要线上动作）**：价格目录分层是 覆盖 > models.dev > 内置。models.dev 目前仍写着 carbon 的旧价 4 / 20 / 0.2（11-10 更新），线上只要有它的快照，就会压过内置的 8 / 40 / 0.4，实际仍按旧价计费，面板该行会显示价格冲突。要让 carbon 立刻按新价计费，需要在面板里给 `google/gemini-4-carbon` 设一条覆盖（输入 8、输出 40、缓存读 0.4），或等 models.dev 刷新。本发布不改分层，也不动线上设置。
  - **已知边界**：内置的 `gemini-4-neon` / `argon` / `hydrogen` 与 models.dev 当前值不一致（例如 argon 内置 1.25 / 10，models.dev 为 4 / 20），本次未改，也没有取得官方价目证据。
- **仍然存在的已知回归（`v1.5.015` 起）**：`test/unit/native-handoff.test.mjs` 的 `#1845` 用例（debug 模式下 409 错误响应的调试记录里 `response.headers` 为 `null`，#2484 引入，根因未定位）仍然红，与本版无关。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.024 — 2026-12-02 · 「打开隐藏system提示词回传,同时扣除计费」开关语义对齐与回包遮罩/计费扣除（#2530）

这一版只含 1 个合并（#2530，重基至最新 `origin/dev` `ee45b9444` 并经完整前后端门禁与手破验证后合入 `a6f978300`）。没有真实线上流量、`ph24` 与真实浏览器的实机验证。

**这一版会改变的行为（升级前请读）**：
- **配置开关 `usage_passthrough_presets` 文案与行为对齐为「打开隐藏system提示词回传,同时扣除计费」**：
  - **关闭（默认 `false`）**：无动作——不遮罩回包中的系统提示词，不从对外 `usage` 或计费统计扣除系统注入 token。
  - **开启（`true`）**：在 `api`、Pool `http` / `cli-hop` / `crag-print` 路径中，通过 `resolvePersonaHideAndMask` 计算系统注入块（含 `PromptSpec` 注入块与 `cacheHide`），在 JSON 与 SSE 响应流里通过 `maskPersonaResponseMessage` / `createPersonaResponseSseMasker` 将泄露的注入系统提示词替换为 0 注入样板（`renderZeroPersonaTemplateText`），同时通过 `hidePersonaUsage` / `hidePersonaUsageOnMessage` / `hidePersonaUsageInSseLine` 从对外 `usage` 与计费 `logBag.usage` 扣除系统注入 token（调用方 `caller_system` 保持原样不被遮罩或扣除）。
  - `/v1/messages/count_tokens`、`handle-agent-sessions`、直连 `apiOpenAI` / `apiGemini` 与 Pool HTTP `override` 保持既有行为不变。
- **面板设置与系统提示词预览**：`SystemPromptWorkspace` 同步开关文案为「打开隐藏system提示词回传,同时扣除计费」与惰性初始化同步，`SystemPreview` 仅在对应预设开关开启时展示「遮罩 / 约束遮罩」标记且不标灰 `caller_system`。

- **隐藏系统提示词回传与计费扣除修复（#2530）**：
  - **改了什么**：12 个文件（`src/lib/identity/crs-persona.mjs`、`crs-persona-usage.mjs`、`src/lib/pool/api-protocol.mjs`、`src/lib/protocol/handle-protocol.mjs`、`web/src/features/system/prompt-workspace.tsx`、`system-preview.tsx`，以及并入既有的 6 个前后端测试文件），+2119 / −223，零新增测试文件。
  - **验证**：WSL2 Node v24.13.0 + 真实 `kin-scheduler`：`node --check`、Biome（7 个 `.mjs`）与 Prettier（5 个前端文件）检查通过；`npm run test:ci` 13/13 通过；7 个关联后端单测文件 267/267 通过（`zero-usage-contract` 29/29、`crs-persona-usage` 30/30、`persona-template` 55/55、`crs-clean` 27/27、`crs-persona` 82/82、`system-prompt-spec` 12/12、`crag-print-prompt` 32/32）；`pnpm -C web test:ci` 9/9（99/99）、3 个修改前端单测 43/43、`tsc -b` 与 `vite build`（4524 modules，12.62s）全部通过；完成前后端 2 处手破验证（`cragMask.hideTokens` 置 `0` 致 `zero-usage-contract` 2/29 失败；反转 `hideSystemUsage` 致 `system-preview.test.tsx` 1/16 失败）并恢复复绿；GitHub Actions `ci` / `changes` 通过。
  - **已知边界**：未对真实线上 `ph24`、真实外部上游账号或真实浏览器做端到端实测。
- 部署说明：控制面（Node）与前端（`web/`）变更，随镜像发布；**无数据库迁移、无 `deploy/payload.json` 变更、无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.023 — 2026-12-02 · Gemini 超时与封禁文案对齐、模型可用性显示修复与单账号 `agy -p /usage` 实时额度探测（#2528）

这一版只含 1 个合并（#2528，基线 `origin/dev` `3c6053dd9`，独立验收通过后合入 `4ede9898a`）。

**这一版会改变的行为（升级前请读）**：
- **Gemini 默认超时与上游不支持封禁文案对齐**：默认流式空闲超时提升至 `180000ms`（回合超时 `300000ms`），避免长思考或工具调用期间误触发 15s 空闲断开；Gemini 上游真实 `400/404/413/422` 与内置工具拒绝触发的 10 分钟会话封锁接入「风险审计 → 封禁文案」第 7 场景 `gemini_upstream_unsupported`，当次返回与封锁期内前置拦截文案字节一致（关闭商用提示时返回默认温和文案，开启后随 5 组预设切换）。
- **Gemini 额度与模型可用性展示修复**：解除单模型缺 `quotaInfo` 时整号被误判为 `unknown` 的限制，`pull_models` 稳定刷新 `checked_at`/`data_at`，健康探测过滤全部账号额度耗尽的模型且不再写入伪造 `'gemini'` 占位失败快照，前端槽位列表与环境详情统一展示折叠后可用模型计数与状态。
- **单账号 `agy -p /usage --output-format json` 实时额度探测与可配置 60s 轮询**：宿主新增 `POST /usage-probe` 在独立临时沙箱 `HOME` 中执行 `agy -p /usage --output-format json`（不复用运行中 `craggemini` 的 `HOME`；stderr 命中 `Authentication required` 立即终止并返回 `401` 避免 60s 挂起；硬超时返回 `504`；失败保留上次有效额度并记录 `usage_probe_error`）；控制面新增 `POST /api/panel/gemini/environments/:id/usage`、`GET/POST /api/panel/gemini/usage-probe`（严格 `admin`-only）及可热重载配置 `gemini.pool.usage_probe_interval_secs`（默认 `60`，`0` 关闭，非 0 范围 `15–3600` 秒）、`usage_probe_concurrency`（默认 `2`）、`usage_probe_timeout_ms`（默认 `20000`）与 `usage_probe_account_ids`（默认 `[]` 轮询全部已授权 OAuth 环境）；前端补齐单账号「探测额度 (`agy /usage`)」入口与设置面板。

- **Gemini 超时、封禁文案、可用性与 `agy /usage` 额度探测（#2528）**：
  - **改了什么**：53 个文件（Python 宿主与解析器 2 个、Node 后端 15 个含新增 `host-client.mjs` 与 `usage-probe-monitor.mjs`、前端 21 个、既有单测 13 个、文档 2 个），零新增测试文件。
  - **验证**：合并前在 WSL 实跑 `node --check`、`py_compile`、5 套 Python 单测、`biome check`、`prettier --check`、`npm run test:ci`（13/13）、关联后端单测（1156/1156）、`pnpm -C web test:ci`（99/99）、关联 Web 单测（140/140）、`tsc -b` 与 `vite build` 全部通过；完成 5 处手破验证（第 7 场景文案、`agy_usage` 归类、stderr auth 秒杀、ACL 权限边界、耗尽模型过滤）并全部还原复绿；GitHub Actions `ci` / `changes` / 安全与路由评审检查全绿。
  - **已知边界**：未对真实线上账号发起实时外网 `agy -p /usage` 轮询验证，仅在本地隔离环境实测 `agy` `1.5.20`/`1.5.21` 输出契约与未登录阻塞特征。
- 部署说明：控制面（Node）、宿主机 Python 守护脚本（`scripts/gemini-host.py`、`scripts/gemini_host_inference.py`）、前端与文档变更；**无数据库迁移，无默认载荷钉选变更，无密钥轮换**。

## 1.5.022 — 2026-12-02 · Codex 额度烧尽的“只有消息、没有 code”的 400 形态，现在会停放并换号（#2523）

这一版只含 1 个合并（#2523，外部贡献者 @grain-lu，生产 v1.4.329 上实测）。我合并前评审并验收了它：在合入 `v1.5.021` 之后 `dev` 的树上跑了测试，做了 6 处手破（含 1 个误伤检查）。**没有真实 Codex 账号、真实 Rust 调度器端到端和 `ph24` 的验证。**

**这一版会改变的行为（升级前请读）**：
- **Codex 槽 5h 窗烧尽后，上游返回 `HTTP 400 + error.type=api_error + error.message="The usage limit has been reached"`（不带 `error.code`）的这种形态，现在被当作额度耗尽处理**：此前三处判定只认 `status === 429` 或 `error.code === 'usage_limit_reached'`，所以①`ingestCodexHop` 的停放门不满足，`codex_limited_until` 不落盘，vm.json 里缓存的 5h 用量停在旧值，调度器仍把这个号当成额度最足的号；②`isCodexFailoverError` 没有分支，不换路，400 原样透传给客户端（`attemptCount=1`）；③`buildCodexFailureReport` 把它归为 `request` / `client` 而不是 `quota_exhausted`。结果是烧尽的号持续吃流量，用户反复看到 “The usage limit has been reached”。现在 `classifyCodexFailure` 的 usage-limit 分支新增消息正则 `/usage limit (?:has been |)reached/i`，`ingestCodexHop` 改为读分类器的 `reason === 'usage_limit_reached'` 来决定停放与 `quotaExceeded`，不再手写 code 匹配；`buildCodexFailureReport` 本来就委托分类器，自动得到正确归类。机器可读的 `error.code` 仍然优先（内容政策拒绝、组织被停用、令牌失效等分支都在这个分支之前）。
- **后果**：这类 400 现在会让该 Codex 号被停放并换到别的号。如果上游别的 400 恰好带这句话，也会被当作额度耗尽。

- **Codex 额度烧尽的消息形态 400 的停放与换路（#2523）**：
  - **做了什么**：4 个文件（`src/lib/pool/codex-slot-pool.mjs`、`src/lib/protocol/handle-codex.mjs`，并入既有的 `codex-slot-pool` 与 `codex-quota-stale` 测试），+71 / −6，零新增测试文件，生产代码新增 14 行。
  - **验证**：合入 `dev` `3c6053dd9` 的树，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 16 个文件 238/239、0 失败。对照：两个源码文件换回 `dev` 版、保留本 PR 的测试，3 例红（`codex-slot-pool` 2、`codex-quota-stale` 1），与 PR 自述一致。手破 6 处拦下 5 处：停放条件去掉消息正则、`isUsageLimit` 只认 code、`quotaExceeded` 退回只认 code、停放门退回只认 429 / code。
  - **已知边界**：存活 1 处——把正则放宽成 `/usage/i`（任何含 “usage” 的消息）后四个测试文件全绿，也就是没有“不含该文案的 400 不应被判为额度耗尽”的反例用例；作者的实际正则很具体，我没有发现它会误伤。消息正则只覆盖 “usage limit (has been )reached” 这一族文案，ChatGPT 后端常见的另一种写法（“You’ve hit your usage limit …”）不在其中，上游再换文案需要再跟一条。用例走模拟调度器，没有真实烧尽账号的换路；作者的 usage_logs 取证是生产实测，我没有复现。
- **仍然存在的已知回归（`v1.5.015` 起）**：`test/unit/native-handoff.test.mjs` 的 `#1845` 用例（debug 模式下 409 错误响应的调试记录里 `response.headers` 为 `null`，#2484 引入），根因仍未定位，只影响 debug 模式调试记录。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.021 — 2026-12-02 · Gemini 缓存写入 token 的透传与落库，日志页未上报缓存写入时显示 0（#2521）

这一版只含 1 个合并（#2521，维护者自有 PR）。它被合入时没有经过我的合并前验收，我在合并后对 `dev` 头做了验证与手破，**并发现一个需要维护者定夺的计费口径问题（见“这一版会改变的行为”）**。没有真实 Gemini 流量、真实缓存写入上报样本、`ph24` 的验证。

**这一版会改变的行为（升级前请读）**：
- **Gemini 透传协议的缓存写入 token 被单独记录**：`routes.mjs`、`scheduler.mjs`、`api-protocol.mjs` 现在透传并落库显式上报的缓存写入（`cache_creation_input_tokens`、`cache_creation_tokens`、`cachedWriteTokens`，含 `0` 与正值），覆盖 openai-responses、openai-chat、anthropic 与 legacy host 汇总。
- **对“输入包含缓存写入”的协议，普通输入改为总输入 − 缓存读取 − 缓存写入**（`hasInclusiveInput` / `hasInclusivePrompt` 判定：没有 `cache_creation_input_tokens` 与 `cache_read_input_tokens`，且存在 `input_tokens_details`、`cache_write_tokens` 或 `cache_creation_tokens`）。原生 Gemini 路径本来就是这个口径（`total_tokens = prompt + cacheWrite + output`），本版把另外几种协议对齐到它。
- **⚠ 计费影响（需要维护者定夺，我没有改）**：内置价格表里 **Gemini 模型没有缓存写入价格**。我用真实的 `calculateCost` 对同一个请求（总输入 1000，其中 300 为缓存写入）做对比：`gemini-4-hydrogen-medium` 旧口径成本 0.0008、新口径 0.00065（少 19%）；`gemini-3-pro` 0.0032 → 0.0026（少 19%）；`claude-sonnet-4-6` 因为有缓存写入价格，0.0045 → 0.004725（略多）。也就是说，只要上游真的对 Gemini 请求上报了缓存写入，这部分 token 会按 0 计费。这不是本版新引入的缺口（原生路径早已如此），但本版让它覆盖到更多协议。**我没有真实流量数据说明 Gemini 上游会不会上报缓存写入，所以不知道实际影响面。** 可选做法：给 Gemini 补缓存写入价格（按普通输入价），或在没有缓存写入价格时不拆分。
- **日志页**：已完成的 Codex / Gemini 请求，如果没有单独上报缓存写入（`cacheCreationInputTokens == null`），日志表和详情页显示 `0` 而不是 `-`；进行中的请求仍显示 `-`。接口与数据库层仍保留 `null` 与 `0` 的区别，不从未缓存输入推算，不影响 `total_tokens`。

- **Gemini 缓存写入 token 透传与日志显示（#2521）**：
  - **改了什么**：10 个文件（`src/lib/gemini/routes.mjs`、`scheduler.mjs`，`src/lib/pool/api-protocol.mjs`，`docs/PANEL_API.md`，web 的 `virtualized-logs-table.tsx`、`summary-tab.tsx`，以及 4 个并入既有文件的测试），+548 / −13，零新增测试文件。
  - **验证**（合并后）：`dev` `baa3fac52`，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 122 个文件容器内 8 个失败，本机复跑后只剩 `native-handoff` 的 `#1845` 用例（下面的已知回归）；web `tsc -b` 通过，改动涉及的 2 个测试文件 21/21，全量 vitest 只有 `vm-stats-error` 一例基线红，eslint 无 error，prettier 无差异。手破 7 处，拦下 5 处：chat 协议不扣缓存写入、responses 协议“包含型输入”恒为假、responses 协议不扣缓存写入、日志表与详情页不显示 0。
  - **已知边界**：存活 2 处测试缺口——`routes.mjs` 里上游没给 `total` 时 `total_tokens` 回退分支不计入缓存写入，以及缓存写入去掉 `Math.max(0, …)` 下限（负数上报）；四个后端测试文件全绿。没有真实 Gemini 账号与真实缓存写入上报；没有 `ph24`。
- **仍然存在的已知回归（`v1.5.015` 起）**：`test/unit/native-handoff.test.mjs` 的 `#1845` 用例（debug 模式下 409 错误响应的调试记录里 `response.headers` 为 `null`，#2484 引入），根因仍未定位，只影响 debug 模式调试记录。
- 部署说明：控制面（Node）、前端与文档变更，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.020 — 2026-12-02 · Google 健康探测改走完整网关回环，不再享受 `x-kin-health-real` 对池系统提示词与 JEV 的豁免（#2516）

这一版只含 1 个合并（#2516，维护者自有 PR）。我在合并前做了验证与手破，**但测试对这条改动的保护很弱：对它删除的豁免和保留的用量免扣做了 6 处手破，只拦下 2 处**，下面逐条写明。**没有真实 Gemini 账号上的健康探测验证，也没有 `ph24`。**

**这一版会改变的行为（升级前请读）**：
- **健康探测和真实请求现在走同一套策略**。此前 `src/server.mjs` 里的 Google 健康探测直接调用 `geminiScheduler.complete(...)`，绕过网关公开入口；`handle-protocol.mjs` 多处把“主密钥 + `x-kin-health-real: 1`”当作内部调用（`isInternalCall`），跳过池系统提示词策略与 JEV `zeroInject`；`healthMonitor.runChat` 还额外传 `personaMode: 'overwrite'` 与 `unofficial: false`，和面板“测试模型”的请求路径不一致。现在：Google 健康探测统一走新的 `runGeminiLoopbackTestChat`（与面板 Gemini test-chat 共用 `executeGeminiLoopbackRun`，本地回环 `/v1beta/models/<model>:streamGenerateContent?alt=sse`），`server.mjs` 里的探测统一走 `runGeminiLoopbackTestChat` 与 `runVmTestChat`，完整经过鉴权、风控、日志、池策略与调度器；`handle-protocol.mjs` 删除 `x-kin-health-real` 对池系统提示词与 JEV `zeroInject` 的豁免，只保留 `isHealthShape` 与用量免扣（`countUsage: !healthReal`）。
- **后果是健康探测请求现在会被 JEV 和池提示词策略处理**：可能出现探测被风控拦下、被会话闸门计数、或探测请求体被池策略改写。这是本 PR 的设计意图（让探测反映真实请求的结果），不是意外，但需要在部署后观察。

- **健康探测改走完整网关回环（#2516）**：
  - **改了什么**：5 个文件（`src/lib/gemini/routes.mjs`、`src/lib/protocol/handle-protocol.mjs`、`src/server.mjs`、两个测试文件，+610 / −227）。`routes.mjs` 新增 `runGeminiLoopbackTestChat`，`handle-protocol.mjs` 在 5 处把 `isInternalCall` 的判定里 `health-real` 的部分去掉。
  - **验证**：合入 `dev` `c949a55fe` 的树，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 78 个文件里本机复跑后只剩 `native-handoff` 的 1 个用例，就是下面的已知回归（`dev` 上同样失败）；`health-real-quota` 11/11、`persona-outbound-contract` 208/208。
  - **手破**：6 处（把删除的豁免加回 5 处、把 `countUsage: !healthReal` 改成 `true`），**拦下 2 处，存活 4 处**。被拦下的是第 3843 行与第 2965 行恢复豁免；存活的是第 2224、2551、3243 行恢复豁免，以及 `countUsage` 改成总是 `true`（健康探测会被计入用量），五个相关测试文件全绿。这些是**测试缺口**，不是我发现代码已经出错；“探测不被计费”是 PR 声称保留的行为，也没有用例守着。
  - **已知边界**：没有真实 Gemini 账号的探测端到端；没有核对“探测现在经过 JEV”在真实流量里的后果；作者自述的手破（回退 `runGeminiLoopbackTestChat` 的 `extraHeaders` 透传）我没有独立重做；PR 说明里未改的两处（面板 API 通道调试台 `anthropic-console.mjs` 的 `mode === 'scheduled'` 与 `routes.mjs` 里 `resolveTestChatLoopback()` 为空时的 `callHost('test-chat')` 兜底）仍保持旧路径。
- **仍然存在的已知回归（`v1.5.015` 起）**：`test/unit/native-handoff.test.mjs` 的 `#1845` 用例（debug 模式下 409 错误响应的调试记录里 `response.headers` 为 `null`，#2484 引入），根因仍未定位，只影响 debug 模式调试记录。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.019 — 2026-12-02 · 可选：发给 Codex 时跳过明确标记的 Gemini 纯密文推理项（默认关闭，#2506）；Gemini 大工具清单复测文档（#2507）

这一版含 2 个合并：#2506（代码，默认关闭）和 #2507（纯文档，上一个版本之后合入，没有单独发版）。两个都来自外部贡献者 @tianbocheng，我合并前都评审并验收了。**默认行为没有变化。没有真实 GPT ↔ Gemini 来回切换的流量，也没有真实推理项样本的验证。**

**这一版会改变的行为（升级前请读）**：
- **默认不变**。新增环境变量 `KIN_GEMINI_MARKED_REASONING_REPLAY`（默认未设置，即关闭）。我用真实函数探测过：关闭时，发给 Codex 前的历史处理函数返回的是**同一个对象**，Gemini 新生成的推理项 ID 仍是原来的 `rs_<后缀>`。
- **只有设成 `1` 才有两处变化**：①Gemini 新生成的推理项 ID 带 `rs_gemini_` 前缀；②发给 Codex 时，跳过满足“`rs_gemini_` + 20 或 24 位十六进制、`status` 为 `completed`、有非空 `encrypted_content`、`summary` 与 `content` 为空或缺失、只含 `type` / `id` / `status` / `encrypted_content` / `summary` / `content` 这几个字段”的推理项；GPT 形状的 ID、旧式 `rs_` + 20/24 位十六进制 ID、带摘要或正文的推理项、带额外字段的项、`agent_message`、工具调用与结果都原样保留。**请不要在没有真实回放验证之前在生产里打开它。**
- 这个环境变量目前没有文档，PR 里的文档部分已拆出，我在 PR 评论里请作者后续补一行到部署文档。

- **Codex 回放时可选跳过明确标记的 Gemini 纯密文推理项（#2506）**：
  - **经过**：这个 PR 第一版同时改了 `agent_message` 的角色和按 `rs_*` 形状推断来源。我评审时用真实函数复现：把同一份 `[user, agent_message, user]` 的 Gemini 请求，直接转换得到 `user / user / user`，先经它的规范化再转换得到 `user / assistant / user`，纯 Gemini 会话也会变，并且与 `convert.mjs:821`、`gemini-convert.mjs:2758` 现有的 `agent_message → user` 约定相反。作者随后去掉了 `agent_message` 改写和按形状推断，改为默认关闭、只处理有明确标记的项。
  - **验证**：合入 `dev` `30838cfed` 的树，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 27 个文件里只有 `gemini-session-conflict` 在容器内失败，本机复跑通过（容器里没有 python3）。手破 7 处放宽型变异（去掉各个收窄条件，或让开关失效），拦下 6 处。
  - **已知边界**：存活 1 处——去掉 `status === 'completed'` 条件后测试全绿，后果是非 `completed` 的同类项也会被丢（仅在开关打开时、仅作用于发给 Codex 的副本）。没有真实 GPT ↔ Gemini 来回切换的流量和真实推理项样本，作者也说明没有把合成测试当成供应商回放。
- **Gemini 大工具清单复测文档（#2507）**：只改 `docs/gemini-host.md`（+10 行），补充 #2443 的复测方案：在隔离环境用 100 / 200 / 400 / 582 档工具对照原生组件选对率，再用真实 Codex 客户端回环验证“终端读取 → MCP 调用 → 随机值回传”。**这是方案，不是数据**；#2443 的根因仍在闭源 CRAGGemini 的 ACP 工具注册层。我只读了文字，没有执行流程。
- 部署说明：只有控制面（Node）与文档变更，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.018 — 2026-12-02 · Codex 流式输出后被取消时租约正确归还，修正发给调度器的非法 `error_class`（#2505）

这一版只含 1 个合并（#2505，外部贡献者 @tianbocheng）。我合并前评审并验收了它：在合入 `v1.5.017` 之后 `dev` 的树上跑了测试，并独立做了 4 处手破加 1 个对照，全部被拦下。**没有真实 Rust 调度器、真实 Codex 上游、`ph24` 的验证。**

**这一版会改变的行为（升级前请读）**：
- **发给调度器的 `error_class: 'upstream'` 改为 `'unknown'`**（`src/lib/pool/codex-slot-pool.mjs`）。我读 `scheduler-proto/src/types.rs` 核对过：Rust `ErrorClass` 枚举（`serde(rename_all = "snake_case")`）里没有 `upstream`，所以此前 Codex 流式在已向客户端输出正文之后失败时，向调度器发的 `release` 请求会被拒绝反序列化，这份租约只能等调度器的租约超时回收（`lease_ttl_ms` 默认 120 秒），期间占着节点并发名额与会话闸门。改成 `unknown` 后契约合法；代价是调度器只能把它当未知错误处理，不会做更细的故障归因。
- **已向客户端输出正文后，客户端断连或内核上报客户端取消，现在以 `outcome: 'aborted'` 归还租约，不再当作上游节点故障上报**：`handle-codex.mjs` 在“已输出后不再切换节点”这条路径上，先判断 `gone.signal.aborted` 或 `isClientCancelledResult(result)`，是取消则只传 `aborted`；否则才带 `http_status`、`error_class` 等失败详情。节点因此不会因为用户关掉了窗口而被扣健康分。已输出后仍不切换、不重放的行为不变。

- **Codex 已输出后取消的租约归还分类（#2505）**：
  - **做了什么**：改 `src/lib/protocol/handle-codex.mjs`（取消判定分支）与 `src/lib/pool/codex-slot-pool.mjs`（`errorClass`），并入 `test/unit/handle-codex-reliability.test.mjs` 的 3 个 `Codex committed stream releases its lease:` 用例，零新增测试文件。
  - **验证**：合入 `dev` `3d20cd433` 的树，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 16 个文件 235/235。对照：两个源码文件换回 `dev` 版、保留本 PR 的测试，3 例 **0 过 3 红**，与 PR 自述的“修前 0/3”一致。手破 4 处全部被拦下：去掉 `isClientCancelledResult` 判定（“内核上报客户端取消”例红）、去掉 `gone.signal.aborted` 判定（“客户端断连”例红）、取消分支仍上报失败详情（两个取消例红）、`errorClass` 退回 `'upstream'`（“上游失败”例红）。
  - **已知边界**：用例用的是模拟调度器与模拟 hop，没有真实 Rust 调度器端到端，也没有真实 Codex 流式上游和真实客户端断连时序；PR 里给的“独立测试线程等第一个 delta 后主动关流”的端到端步骤我没有执行。`'upstream'` 不是合法枚举这一点是我读 `types.rs` 的静态结论，没有向真实调度器发一个 `error_class: 'upstream'` 的 `release` 复现它的实际响应码。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.017 — 2026-12-02 · Codex 节点切换时被取消，旧租约不再无人归还（#2504，修复 #2497）

这一版只含 1 个合并（#2504，外部贡献者 @tianbocheng，修复 #2497）。我合并前评审并验收了它：在合入最新 `dev` 的树上跑了测试，并独立手破了 5 处（含 1 个对照）。**没有真实 Rust 调度器、真实 Codex 上游、`ph24` 的验证。**

**这一版会改变的行为（升级前请读）**：
- **Codex 请求在“切换节点”窗口内被客户端取消时，旧租约现在会被归还**。此前 `switchCodexNode` 在调用调度器 `switchNode` 之前就把本地的 `activeLeaseId` 置空：如果客户端此时取消，而 `switch` 还没交给调度器，外层 `finally` 看到的是空，旧租约没人归还，只能等调度器的租约超时回收（`lease_ttl_ms` 默认 120 秒），这段时间里节点并发名额和会话闸门都被占着。现在收到调度器的交接确认之前保留旧 ID：取消发生在切换前，则不发 `switch` RPC、直接归还旧租约；取消发生在切换中，按旧 ID 归还（Rust 的 `release` 对找不到的租约本来就返回 `ok: true, released: false`，重复归还不会报错）；取消发生在调度器已返回新租约之后，归还新租约、不再派发下一跳。
- 取消时旧租约以 `outcome: 'aborted'` 归还，不带触发切换的那次失败详情（如 5xx）：节点因此不会为这次失败扣健康分。这是取消语义下的取舍，没有改。

- **Codex 切换节点时的租约交接（#2504，Fixes #2497）**：
  - **做了什么**：只改 `src/lib/protocol/handle-codex.mjs` 的 `switchCodexNode`（+ 并入 `test/unit/handle-codex-reliability.test.mjs` 的 6 个 `lease handoff:` 用例，零新增测试文件）。
  - **验证**：合入 `dev` `fcc279413` 的树，Node 22 容器 + 真实 `kin-scheduler`：`test:ci` 259/259；相关 12 个文件 200/200。把源码换回 `dev` 版、保留本 PR 的测试：`lease handoff:` 4 红 2 绿，与 PR 自述一致。手破：去掉切换前取消检查、去掉切换后取消检查、非取消错误后不清 `activeLeaseId`，各被对应用例拦下。
  - **已知边界**：存活 1 处——去掉 `switchNode` 抛 `AbortError` 时对旧租约的显式归还，测试全绿；我判断是**等价变异**（外层 `finally` 会按同一个旧 ID 以 `aborted` 归还），不是测试缺口。用例用的是模拟调度器，没有真实 Rust 调度器上的端到端；没有真实 Codex 上游与真实客户端取消时序。#2497 的报告者提到的另外几项（第 3 项“旧租约已被调度器消费”由 Rust 侧 `release` 幂等承担，第 4 项“取消后不发起下一跳”由本 PR 断言）我只验证到用例层面。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.016 — 2026-12-02 · 3-OS 槽位机器画像的后续整改：清凭保留 opt-in、M6 能力门控收口、DB pepper 并发安全（#2482）

这一版只含 1 个合并（#2482），是对 v1.5.014 里 #2472 的后续整改。我合并前评审并验收了它：上一轮发现的 1 处回归作者已在 13 分钟内修掉，我在合入最新 `dev` 的树上重跑了关联测试，并独立做了 7 处手破（拦下 5 处，存活 1 处，见“已知边界”）。**没有真实内核、真实账号、`ph24` 的验证。**

**这一版会改变的行为（升级前请读）**：
- **`POST /api/panel/vms/:id/credential/clear` 不再把 3-OS 槽位降级**：槽位原本是 3-OS 机器画像时，清凭据后保留 `machine_profile_opt_in = true`，清掉遗留的 `fingerprint.device_id` 与 `fingerprint.os_family`（保留物理 `guest_machine_id`）；换绑另一个账号后会派生独立的 `device_id`，不再继承旧账号的。`reset-fingerprint` 在生成有效的 3-OS 机器画像后同样持久化 `machine_profile_opt_in = true`。（PR 自述，用例覆盖“清凭 → 换绑 B”的状态转移，我手破了其中的门控。）
- **旧内核（`crag-v2 <= 5.0.0`）的 `credentials.json` 不再被写入 `machineProfile`**：新增单源判定 `slotSupportsMachineProfileKernel`（`slot_machine_profile_v1` 能力或 CRAG `>= 5.0.2`），`persistVmTimezone`、`reset-fingerprint`、`PUT /seed-settings`、按出口同步时区、`commitVmPackage` / `writeCredential` 统一受它门控，避免旧内核下 `credentials.json` 与 `run/kernel.json` 两个文件不一致。
- **机器画像 pepper 的首次初始化并发安全**：新增 `SettingsRepo.setIfAbsent(key, value)`（`INSERT … ON CONFLICT(key) DO NOTHING` 后回读实际胜出的值），pepper 按数据库句柄缓存；热路径不再重复构造。多实例共用同一库时，先写入的值胜出。
- **原生登录保存凭据时不再探测推理内核**（恢复 #1143 的契约）：没有 `manifest.json` 时沿用“没有已观测能力就保留 `existing.machine_profile`”的保守分支；有 `manifest.json`（含 `<= 5.0.0` 降级）时仍按 M6 门控剥离。

- **3-OS 槽位机器画像后续整改（#2482）**：
  - **评审发现并已修**：第二个提交 `d98b7c14d` 给“`fromNativeLogin` 且无 `manifest.json`”的情形新增了对内核 socket 的 `rustKernelHealth` 探测，违反 #1143；`claude-auth-login` 5 例里 1 例红（`dev` 上 5/5）。这个文件不在 `test:ci`，所以 CI 是绿的。我手破确认归因（去掉那一行回到 5/5），作者采纳“去掉探测”（`cf7db5d30`）。
  - **验证**：合入 `dev` `f02d491aa` 的树上，Node 22 容器 + 真实 `kin-scheduler`，`test:ci` 259/259；本机复跑最相关的 10 个文件全部通过：`oauth-credentials` 39、`slot-machine-env` 31、`claude-auth-login` 5、`vm-package` 9、`vm-recreate` 15、`panel-vm-seed-settings` 8、`routing-runtime-load` 31、`settings-routing-audit` 10、`panel-route-coverage` 4、`scheduler-m3-cutover` 9。上一轮在 `dev` `3e0974cfb` 上对同一 PR 头跑过完整关联集合（153 个文件），本机复跑后只剩 `issue-1776-active-usage-reconcile`（基线红）和 `native-handoff`（`v1.5.015` 的已知回归，#2484 引入，不是本 PR）。**发版时，当前 `dev` 上的完整关联集合验证还没有跑完。**
  - **手破**（每处唯一锚点、改完立即还原并核对 sha256）：7 处里拦下 5 处——`vm-package.writeCredential` 门控恒为 `true`、`panel-routes.mjs` 第 6570 与 6829 行两处 M6 门控恒为 `true`、`setIfAbsent` 改成覆盖写、`setIfAbsent` 返回自己提议的值而不是胜出值。作者自述的两处（`credential/clear` 保留 opt-in、`persistVmTimezone` 门控）我没有独立重做。
  - **已知边界**：存活 1 处——`PATCH /api/panel/vms/:id` 改代理后按出口同步时区那条路径（`panel-routes.mjs` 第 7606 行）的 M6 能力门控改成恒为 `true`，所有测试仍通过；后果是旧内核（`<= 5.0.0`）会被写进 `credentials.json` 的 `machineProfile`，正是本 PR 要防的“双文件分裂”。这是测试缺口，不是我发现代码已出错。`setIfAbsent` 在 PG 下的语法（`ON CONFLICT(key) DO NOTHING`）合法，但没有对真实 PG18 运行，多进程并发首次初始化也没有验证。没有真实 CRAG `<= 5.0.0` / `>= 5.0.2` 内核、真实账号与 `ph24`。
- 部署说明：只有控制面（Node）改动，随镜像发布；**无数据库迁移，无默认钉选变更，无密钥轮换**。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.015 — 2026-12-02 · 调度器粘性重置水位线与跨槽会话净化收敛；用量日志关流落盘；Gemini 直通 usage / 工具诊断 / 503 策略；Setup Token 授权链接流程；Docker 槽位 `cli-node` 启动崩溃修复（#2494）；CRAG 5.0.3、CRAGGemini 0.6.5、kin-kernel / cli-node、kin-oauth-auth 钉选

这一版含 8 个功能 / 钉选合并（#2483、#2484、#2485、#2486、#2488、#2489、#2490、#2498）和发版 PR #2491。**只有 #2483 是我在合并前评审并验收的；其余 7 个都是另一个会话在我发版期间（10:25–11:09）连续合入的，我没有在合并前评审**，只读了 PR 正文、核对了所有钉选摘要、并对合并后的 `dev` 头做了体检。我原本想把发版固定在只含 #2483 的一个提交上，但 `dev` 在我写说明的几十分钟里又合入了 7 个，所以改成发 `dev` 当时的头，说明覆盖全部合并。**其间 #2498 说明 #2490 钉选的 `kin-kernel` / `cli-node` 是有缺陷的二进制，我据此重写了钉选与 #2494 的描述，并重新比对了全部摘要。****没有真实流量、没有 `ph24`、没有任何真实账号的验证。**

**这一版会改变的默认行为（升级前请读）**：
- **默认钉选翻到 4 组新载荷**，我对 `deploy/payload.json` 的全部 32 项做了逐项 `size` + `sha256` 对 Release 资产的比对，**32/32 相符，0 不符**，四个都是新 tag（`prerelease=true`），没有覆写历史 Release：①CRAG `5.0.3`（`payload-2026.12.02-crag-5.0.3`，11/11）；②CRAGGemini `0.6.5`（`payload-2026.12.02-gemini-0.6.5`，5/5，`crag-license-public.pem` 不变）；③顶层 `release` 改为 `payload-2026.12.02-cli-node-prompt-spec-ndjson-v1`（13/13，含 `kin-kernel`、`cli-node`、`kin-oauth-auth`；#2490 先钉的 `payload-2026.12.02-ndjson-u2028-oauth-setup-link-v1` 已被 #2498 取代，不再被钉选，也没有被覆写）；④`crag-debian13`（`payload-2026.11.28-crag-debian13-1.1.0`，3/3，未变）。**逐环境运行证据：Docker 槽、KVM 客机（`crag-debian13`）、custom-os 客机，三种环境对 CRAG 5.0.3 / CRAGGemini 0.6.5 / 新 `kin-kernel` / 新 `cli-node` / 新 `kin-oauth-auth` 都没有实跑证据**；各 PR 自述只有容器里的版本、`readelf -V`、manifest 与 `verifyCragV2Tree()` 一类检查。`install.sh` 的 `SYNC_WRAP` 默认会把活跃槽同步到钉选版本。回滚办法：钉回上一版（CRAG `5.0.2`、CRAGGemini `0.6.4`、`payload-2026.12.02-oauth-auth-attestation-v2` 都没有被覆写）。
- **`deploy/arm64-cli.json` 的 `cli_sha256` 与 `payload.json` 里 `cli-node` 的 `sha256` 一致**（`0e39aa1d…`）；`source_sha256`（`8348e3eb…`，#2498 自述已用 `extract_source` 核验）需要 `upx -d` 加 `extract_source` 才能重算，我没有做，CI 的 `arm64-native-cli` 在这批 PR 上是 SKIPPED。
- **面板「Setup Token」默认入口由 `sessionKey` 改成「授权链接」**（#2489）；`sessionKey` 与直接粘贴已有 Setup Token 仍保留。
- **Gemini 本地过载 503 默认不再对同一账号重试**（#2486）。
- #2483 带来的调度器 IPC 加字段、进程内净化账本删除、工具 ID 映射升级窗口，见下面 #2483 条目。

- **粘性重置水位线与跨槽净化收敛（#2483）**：
  - **做了什么**（读 PR 正文与 diff）：Rust `engine.rs` 在重绑 / 删除粘性时推进 `reset_generation` 并记入 delta 队列，drain 时由 Node 持久化；`handle-protocol.mjs` / `handle-codex.mjs` / `failover-runner.mjs` 统一用它判定“这次请求是不是换了槽”；`tool-id-mapping.mjs` 成为唯一的工具 ID 密码机（8 轮），`session-switch-purify.mjs` 瘦身为无状态模块；新增 `slot-boundary.mjs` 让 `/v1/messages` 与 `/v1/messages/count_tokens` 共用同一条前向 / 反向槽边界管线。
  - **验证**：Rust 1.86.0 的 `cargo fmt --check`、`clippy --workspace --all-targets -D warnings`、`cargo test --workspace --locked` 通过；用合并树编译的真实 `kin-scheduler` 在 Node 22 容器跑：`test:ci` 254/254，关联 198 个文件里 12 个在容器内失败，本机复跑后只剩 `egress`（13 例，`v1.5.013` 上同样 28 过 / 13 败）与 `issue-1776-active-usage-reconcile`（`dev` 基线红）。手破 9 处：被拦下 2 处（Rust 不写入 delta 队列、重绑后代数不 +1）。
  - **已知边界**：手破存活 7 处，都是**测试缺口**，不是我发现了代码错误：Rust 同 scope 合并 `max` 改 `min`（两次重置落在同一个 1 秒 drain 窗口时，后一次更高的代数不会被持久化）、Node 水位线合并 `Math.max` 改 `Math.min`、去掉 7 天 TTL、`handle-protocol.mjs` 里 foreign-tool 判定不看 `strictPassthrough`、切槽判定去掉 `stickyRebound`、thinking 剥离不看 `strictPassthrough`、`no_db` 兜底不看 `strictPassthrough`。对照实验：把 `slotSwitched` 强制成 `false`，10 个关联文件里只有 `agent-summary-routing` 红 1 例，即切槽净化行为现在只被这一个端到端用例守着。PR 正文说的 “HB-2 破坏 `strictPassthrough` 门禁转红” 指的是 `go-worker-client` / `user-count-tokens` / `thinking-owner-crag` 里的门禁，不是 `handle-protocol.mjs` 的这几处。水位线落 PG 是“读整行 JSON → 合并 → 写回”，没有事务也没有行锁：我用一次性 `postgres:18` 复现，两个调用方同时写时 200 次里 200 次丢一条；实际影响有限，因为同一条水位线也在 Rust 的 delta 队列里，drain 稍后会再写（这一句是读代码得出，没有复现）。CI 的 `pg-redis-integration` 对这个 PR 是 SKIPPED，我把水位线的 PG 读写函数单独对真 PG18 跑过（表结构 `TEXT` 三列，`ON CONFLICT (key)` 合法，顺序合并正确），没有跑全应用的 PG 端到端。没有真实 CRAG 内核、真实账号、真实 failover 流量、KVM 虚机里的 Guest Agent（`kin-slot-agent` 的 12 个 Python 用例我采信作者数字，没有单独运行）。
- **用量日志的关流落盘与 Gemini 终端后断流保真（#2484，另一个会话合入，Refs #2370 / #2392）**：把 `handleProtocol` / `handleSearch` / `handleImages`、`handleAgentSessions`、`handleGeminiPublic` 各自维护的 `finish` 监听收口成 `request-log.mjs` 里共享的 `bindResponseLogPersistence`：响应已结束就立即落一次 `usage_logs`，还在刷写缓冲区时先卸掉会抢先清空 `live:recent` 的 abort 钩子、再挂一次 `close` 兜底；Gemini API 通道在终端帧之后被客户端挂断时不再抛出（返回 `499 / clientCancelled`），Gemini OAuth 通道里已经完结的转弯在尾段断流时保留 `200 / verified` 与真实用量，只有未完结才记 `499 / cancelled`。读 PR 正文：测试都并入既有文件，新增的是真实 `http.createServer` + 真实 `RequestLogStore` 的用例；作者自述 `test:ci` 13/13（259 通过）。**已知边界**：我没有评审这个 PR 的代码；没有对它做手破；没有真实 Gemini 流量与真实客户端挂断时序。
- **PG 启动维护延后、attempt 记录真实上游状态、隔离日志标记 Unicode 行分隔符（#2485，另一个会话合入，Refs #2201 / #2316 / #2380）**：`requestLog.cleanup()`、`startCleanupScheduler()` 与 `poolScheduler.startMaintenance()` 从 `server.listen` 之前挪进 `listen` 后的后台激活，并配对注册 `onLeaderStop`；`PoolScheduler.startMaintenance()` 用可取消的 `setImmediate` 延后首轮 `tick()`（`initPoolRuntime()` 默认行为不变，只有 `server.mjs` 顶层传 `startMaintenance: false`）；`request_attempts.upstream_status` 优先读 `providerResult.http_status`，不再把后置校验合成的 `502` 记成上游状态；`poison-request-guard` 的 `describeRequest()` 新增 `line_separators` 标记（命中 U+2028 / U+2029）。**这只是隔离日志里能看见这两个字符，不是 #2380 的修复**：真正的修复在闭源 `kin-kernel` + `cli-node`，另行钉选（BG-20261202-01 仍是 `in_progress`）。#2316 原单的触发源缺容器日志，仍待报告者补充。**已知边界**：我没有评审代码、没有手破；启动顺序变化（首轮维护 `tick` 现在晚于 `listen`）没有用真实 PG 启动时序验证。
- **钉选 CRAG `5.0.3`（#2488，另一个会话合入）**：默认钉选由 `payload-2026.12.02-crag-5.0.2` 改为 `payload-2026.12.02-crag-5.0.3`，`deploy/payload.json` 与 `kernel-catalog.mjs` 同步，`5.0.2` 降为历史；PR 自述零密钥轮换，内核 manifest 带 `slot_machine_profile_v1` 与 `crag_slot_reset_v1`（对应内核仓 PR `dofastted/crag#58`）。**我核对的**：`dev` 上 `deploy/payload.json` 里 CRAG 的 11 项资产与 Release `payload-2026.12.02-crag-5.0.3` 的 `size` 和 `sha256` 逐项比对，11/11 相符、0 不符，该 Release 是新 tag（`prerelease=true`、12 个资产），没有覆写历史 Release。**逐环境运行证据**：Docker 槽——无；KVM 客机（`crag-debian13`）——无；custom-os 客机——无；PR 自述只有容器里的 `crag-v2 --version`、`readelf -V`（`GLIBC_2.34`）、manifest 与 `verifyCragV2Tree()`。`install.sh` 的 `SYNC_WRAP` 默认会把活跃 CRAG 槽同步到钉选版本；回滚办法是钉回 `5.0.2`（该 Release 没有被覆写）。
- **Gemini 直通 usage / 工具诊断 / 503 策略 / thinking 定时器（#2486，另一个会话合入，Refs #2323 / #2289 / #2436 / #2286 / #2375）**：读 PR 正文：①四条直通分支（`gemini`、`openai-responses`、`openai-chat`、`anthropic`）共用 `mergeRawUsage`，尾帧全零 usage 不再覆盖先前已观测的正数；②“未声明工具”报错附带真实线名 `rawName=…`；③Python host 对 `prompt_part_too_long` 透传 `limit` / `actual`（严格安全整数，排除 `bool`），接通 `/v1/responses` 的 `response.failed`（`context_length_exceeded`）链路；④`WORKER_BUSY_503_CODES` / `WORKER_UNAVAILABLE_503_CODES` 缺省 `retryable=false`，并从同账号重试集合里移除自相矛盾的 `gemini_operation_busy`；⑤非直通流式 thinking 提交定时器按共享 grace 取值。**注意**：#2323 的“工具轮次 usage 恒为 0”里，载荷侧“帧里根本没有 `usageMetadata`”的那一半不在本 PR，PR 自述由 CRAGGemini 0.6.5 配套，我没有在 0.6.5 上验证。**已知边界**：我没有评审代码、没有手破；`scripts/gemini-host.py` / `gemini_host_native.py` 是 Python，Node 22 容器里没有 python3，对应用例在容器里跑不了；没有真实 Gemini 流量。
- **Setup Token 浏览器授权链接流程与 `kin-oauth-auth` 钉选（#2489，另一个会话合入）**：读 PR 正文：面板默认走授权链接；`parseAuthCode` / `parseFullCode` 统一支持完整回调 URL、`?code=…&state=…`、URL 编码的 `code#state`；误粘 `/oauth/authorize` 链接或缺 `code` 时返回 `code_required` 且保留 PKCE 会话；`exchange-code` 兼容 `code` / `auth_code` / `callback` / `callback_url`；对 `setup_token` 写 `oauth_registration = 'console'`；闭源 `dofastted/oauth-auth#2` 同步，`kin-oauth-auth` 静态二进制 `11591864` 字节、sha256 `83d300d0…`，我已核对它在 Release 里相符。随后 `26e2c068b` 又补了“带 query 的 authorize URL 拒绝”。**已知边界**：我没有评审代码、没有手破；真实 claude.ai 授权链路、hCaptcha / `missing_client_attestation` 场景没有验证。
- **钉选 CRAGGemini `0.6.5` 与 `kin-kernel` / `cli-node` 的 U+2028 修复（#2490，另一个会话合入，Refs #2392 / #2443 / #2323 / #2286 / #2380）**：`deploy/payload.json` 钉到 `payload-2026.12.02-gemini-0.6.5`（5 项，摘要我已逐项核对相符），并把 `kin-kernel` / `cli-node` 换成修了 #2380（裸 U+2028 / U+2029 破坏 NDJSON 帧）的重编载荷，同时让 `claude-code-spec.mjs` 在默认路径 `ENOENT` 时回退内嵌 spec。**这条里 `kin-kernel` / `cli-node` 的钉选已被 #2498 在 30 分钟内取代，且是有缺陷的二进制**：#2498 的说明是，#2490 重编这两个二进制时基于未合入 `feat/system-prompt-unified-refactor` 的旧 `origin/main`，实机 `host_ready.capabilities` 丢失 `prompt_spec_v1`，`kin-kernel` 缺 out-of-band `prompt_spec` 转发（PR 自述，作者对比了旧产物与新产物）。**升级到 `v1.5.015` 的人拿到的是 #2498 的版本，不会拿到 #2490 的那两个二进制**；CRAGGemini `0.6.5` 的钉选没有变。**已知边界**：我没有评审闭源仓 `antigravity-cli-proxy#37` 的代码；#2323 里载荷侧“帧里没有 `usageMetadata`”的那一半，我没有在 0.6.5 上验证。
- **修 Docker 槽位 `cli-node` 启动崩溃（#2494），并重新钉选 `kin-kernel` / `cli-node`（#2498，另一个会话合入，Fixes #2494，Refs #2380）**：**#2494 在 `v1.5.014` 上是真实存在的**——从 v1.4.205 升级后，无 `/config` 挂载的 Docker 槽位里，`cli-node` 在 Bun 单文件虚拟路径（`/$bunfs/root/cli.js`）下解析出 `/config/claude-code-spec.json`，`ENOENT` 后内核起不来，必现，重启与重装内核都不行。#2490 的内嵌兜底只在默认路径 `ENOENT` 时才回退，仍会先去碰 `/config`。#2498 改为：没有显式路径、也没有 `KIN_CLAUDE_CODE_SPEC_PATH`，且模块路径在 `/$bunfs/` 下时直接返回内嵌 spec，不再探测 `/config`（显式路径与磁盘上的 `EISDIR` 仍 fail-closed）；闭源 `dofastted/cli-node`（PR #1 + #3）与 `dofastted/kin-kernel`（PR #2 + #3）合入各自 `main` 后重编，`kin-kernel` 无 UPX（`13283576` 字节，sha256 `7acccf26…`），`cli-node` 为 Bun `1.3.14` 加 UPX `--best --lzma`（`27948156` 字节，sha256 `0e39aa1d…`），发布 `payload-2026.12.02-cli-node-prompt-spec-ndjson-v1`，保留 `kin-oauth-auth` 与 9 项未变资产，同步 `deploy/arm64-cli.json`。**我核对的**：该 Release 的 13 项资产与 `deploy/payload.json` 逐项相符（13/13），`arm64-cli.json` 的 `cli_sha256` 与 `cli-node` 的 sha256 一致。**PR 自述、我没有复现的**：作者从公网 Release 拉下载荷，用 `env -u KIN_CLAUDE_CODE_SPEC_PATH CLAUDE_CODE_NATIVE_SLOTS=1 ./cli-node` 实际执行，`--version` 输出 `2.1.321 (Claude Code)`、无 `/config` 零崩溃启动、`host_ready.capabilities` 含 `prompt_spec_v1`，裸 U+2028 / U+2029 的 `ping` → `pong` 往返无损；`cargo test` 145/145、`bun test` 54/54、`test_native_cli.py` 7/7。**已知边界**：我没有运行新二进制，也没有再对它做字符串探针（对 `v1.5.014` 前的二进制做过探针，因为 JS 不是明文，0 命中没有信息量）；没有在真实 Docker 槽位里验证；没有评审闭源仓 `cli-node` / `kin-kernel` 的代码；升级后请 #2494 的报告者复测。
- **发版前对 `dev` 头 `3e0974cfb`（含 #2483、#2484、#2485、#2488）的整体体检**：Node 22 容器 `test:ci` 259/259；相关 122 个文件里 7 个在容器内失败，本机复跑后只剩两个：`bench-20k`（`dev` 基线红）和 **`native-handoff` 的 1 个用例，这是回归，不是基线**——`#1845: protocol handler persists hop_request_id, providerResult correlation IDs, #1705 error_details, and writeHead headers`，`v1.5.014` 与 `502b4bd20`（#2483）上 71/71，合入 #2484 的 `db622dc81` 起 70 过 1 败：debug 模式下 409 错误响应的请求调试记录里 `response.headers` 是 `null`（丢了 `x-request-id`、`x-should-retry`）。**这是 `v1.5.015` 的已知回归**：只影响 debug 模式的调试记录，不影响普通用量日志与计费；我试过“把 `tapResponse` 的 `finish` 监听前置”这个假设，用例仍红，所以根因没有定位，已在 #2484 上留言。#2486、#2489、#2490、#2498 合并后没有做整体体检（发版期间 `dev` 一直在变）；另外 `dev→main` 的 PR CI 里 `gemini-native-tool-contract.test.mjs` 的 `silence watchdog bounds headers-only silence (native=false)` 失败过一次，我在本机 Node 24 的 8 个提交上和 Node 22 容器里连跑 6 次（168/168）都没复现，重跑 CI 后通过，判为满载 runner 上的偶发，**没有证实**。
- 部署说明：控制面（Node）、Rust `kin-scheduler`、Python Gemini host / 维护脚本、KVM Guest Agent 脚本、前端与文档变更，随镜像发布；**无数据库迁移，含默认钉选变更（见上，四组载荷），无密钥轮换**（CRAG / CRAGGemini 的授权公钥与 `payload_key_id` 不变，PR 自述）。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.014 — 2026-12-02 · Gemini 模型分档折叠与能力真源、ACP 规范 SSOT 与 CRAGGemini 0.6.4；调度状态收敛到 Rust；0注入计费字段可配置；CRAG 5.0.2 / kin-oauth-auth / cli-node 钉选；PG 核心与前端轮询加固；账号读写镜像统一、每日新会话闸门（默认关）、3-OS 机器画像与会话切换净化

这一版含 31 个合并（#2449、#2452、#2454、#2446、#2447、#2450、#2451、#2455、#2461、#2469、#2470、#2471、#2474、#2476、#2477、#2473、#2466、#2465、#2456、#2467、#2459、#2478、#2475、#2464、#2462、#2458、#2457、#2460、#2441、#2472、#2479），自 v1.5.013 起累积，按“不要积压 PR”的要求合成一版发出。其中 #2446、#2447、#2450、#2451、#2455、#2461、#2475 由另一个会话合入、#2457、#2460、#2441、#2472、#2479 在我的验证出结果之前就由另一个会话合入，我没有在合并前逐个验收，只在合并后用 `dev` 头做了体检（逐条写在对应条目里）；其余在合并前都有含 head SHA 的验收评论。**没有真实流量、没有 `ph24`、没有真实 Antigravity / Codex / Claude 账号的验证**，逐条写在“已知边界”里。

**这一版会改变的默认行为（升级前请读）**：
- **默认钉选翻到新内核**：CRAG `5.0.2`（`payload-2026.12.02-crag-5.0.2`）、`kin-oauth-auth`（`payload-2026.12.02-oauth-auth-attestation-v2`）、CRAGGemini `0.6.4`（`payload-2026.12.01-gemini-0.6.4`）。另外 #2477 把默认 `cli-node` 钉到 `payload-2026.12.01-cli-node-bugfix`。这些 Release 的资产大小与 sha256 我都逐项比对过（#2478 的 24/24、#2477 的 24/24、CRAGGemini 0.6.4 的 5/5，`fetch-default-gemini.py` 真实检查输出 `Verified Gemini payload 0.6.4`），闭源配套 PR 均已合入各自权威仓（`crag#55/#57`、`oauth-auth#1`、`cli-node#2`、`antigravity-cli-proxy#35/#36`）；**但没有任何一种运行环境（Docker 槽、KVM 客机 `crag-debian13`、custom-os 客机）实跑过 CRAG 5.0.2 / CRAGGemini 0.6.4 的证据**，`ph24` 金丝雀排在发版之后；`install.sh` 的 `SYNC_WRAP` 默认会把活跃 CRAG 槽同步到钉选版本。回滚办法：钉回上一版（CRAG `5.0.1`、CRAGGemini `0.6.2` 的 Release 都没有被覆写）。
- **Gemini 溢出策略默认改为 `truncate`**（#2475）：>190 KB 的用户轮不再在控制面按 190000 字节拒绝，而是交给 CRAGGemini `0.6.4` 做分层截断（4 MiB 以上仍拒绝）；显式设 `prompt_overflow_policy: "reject"` 可恢复 190000 字节的精确边界。客户端看不到“被截断”的信号。
- **Gemini 的 JS `unitCircuit` 已删除**（#2461）：失败经租约释放上报 Rust 调度器，面板读 `liveNodeState`；`gemini.pool.circuit_failure_threshold` 默认收敛为 `0`。
- **0注入计费头默认字段名由 `prompt_version=<…>` 改为 `prompt=<…>`**（#2477），可经面板 `zero_billing_key` / `zero_billing_format` / `zero_billing_value` 改；旧字段名仍被识别。
- **数据库迁移**：SQLite `075_scheduler_pool_required_capabilities.sql`、`076_optimize_risk_indexes.sql`（#2462）、`077_vm_daily_session_creations.sql`（#2441）、PG `014_scheduler_pool_required_capabilities.sql`（#2461）；PG `015_pg_perf_indexes_notx.sql`（`CREATE INDEX CONCURRENTLY`，运行器按 `_notx` 文件名识别、不进事务）、`016_dashboard_agg_metrics.sql`（#2456）、`017_optimize_risk_and_jev_indexes.sql`（#2462）、`018_vm_daily_session_creations.sql`（#2441）。
- **新建 Claude 槽位默认启用 3-OS 机器画像、机器画像 pepper 自动生成、OS / Git 人设改写默认关闭**（#2472）：新建槽位（`POST /api/panel/vms/create`）默认写 `machine_profile_opt_in: true`；存量槽位的 `device_id` 与 Linux 指纹按作者说明“绝不懒覆盖”；`vm-recreate` 的 `traits` 模式会轮换机器画像；`KIN_MACHINE_PROFILE_PEPPER` 未配置时自动生成 32 字节随机值写进 DB `settings`（`slot_machine_profile_pepper`），多实例共享时必须用环境变量显式设成同一个值；`Platform:` / `Shell:` / `Git user:` / `# userEmail` 等 OS / Git 人设单向改写默认关闭，需 `KIN_SLOT_PERSONA_REWRITE=1`、`routing.slot_persona_rewrite` 或 `vm.machine_profile.persona_rewrite` 开启。机器画像的内核能力门控是 `slot_machine_profile_v1` 或 CRAG ≥ 5.0.2，而这一版默认钉选正好是 5.0.2，所以**新建槽位在默认钉选下会向内核下发 `machine_profile`，这条路径没有任何真实内核运行证据**。
- **`DELETE /api/panel/scheduler/sticky` 不再全局重置槽位会话、不再擦内核磁盘**（#2472）：只在指定单个 `session_id` 时清理该会话的内存态。
- **Anthropic 每日新会话创建闸门（默认关闭）**（#2441）：见下方条目；默认 `enabled: false`。
- **JEV / 风控默认行为变化**（#2462）：JEV 临时封禁后续请求的对外状态由 400 变 429；存量 `403 + permission_error + distill_blocked` 在读取时升为 `400 policy_blocked`（显式 `PUT 403` 仍按写入值保留）；封禁记录按 30 天保留期清理。
- **面板路由清理**（#2460）：删除了零引用的旧面板路由（PR 说 5 条，我核对到 `GET /api/panel/kernels/cached`、`POST /api/panel/kernels/select`、`GET /api/panel/oauth`）；`GET /api/panel/billing` 的非法 `since`/`until` 现在返回 `400 invalid_range`，不再 500；`GET /api/panel/vms` 过滤后 `total` 随之更新。
- **日志在 PG 持续停滞时会丢弃超出 `maxPending` 的条目**（#2458）：不再无界占内存，这是有意的取舍。

- **Gemini 模型分档折叠与能力真源（#2473，接管 #2453，并整合 #2419；不含 0.6.3 钉选）**：
  - **问题**（评审在合入最新 `dev` 的树上用真实函数复现，7 处）：显式档位被按账号静默夹取（`resolveUpstreamModel('gemini-4-hydrogen-low', ['gemini-4-hydrogen-high'])` 反向降档）；v2 面板保存的 `default_effort: 'medium'` 载入后变 `low`；折叠分档策略丢失单独禁用；面板别名只在解析器单测里通（公开 handler 404、池授权 `403 empty_intersection`）；旧分档白名单使 `/v1/models` 变空；裸基础模型账号漏判旧分档额度；重复同 `call_id` 的工具结果错绑并挤掉真实结果。
  - **改动**：显式档位严格匹配（账号没有该档位时 `gemini_model_unavailable`）；保存的默认强度保留；折叠时保留分档单独启用状态（`effort_overrides`），公开目录与可用档位按它过滤；面板别名表（带档位）贯穿公开 handler、主协议入口、`count_tokens`、池授权与调度运行时；旧分档白名单保留基础目录；额度判定读 `resolvedEffort`；工具结果只消费一次精确 ID。作者的 0.6.3 钉选提交已回退（见 #2475 的 0.6.4）。
  - **验证**：全部 35 个 `gemini*.test.mjs` 文件 573 例 572 通过 0 失败（1 个依赖真实 PG 的用例跳过），相邻 7 个文件 130/130，核心 4 个文件 74/74；前端 `tsc`、10 个文件 77/77。手破 31 处，30 处变红；唯一存活的 `R4-runtime-default` 是等价变异（`resolveGeminiDefaultEffort` 自己会解析面板别名）。
  - **已知边界**：没有真实 Antigravity 账号流量；KVM / custom-os / PG / Redis / ARM64 没跑；`eslint` 有 `web/src/lib/gemini-account-status.test.ts:3` 一个 `dev` 上已有的受限导入错误。
- **Gemini ACP 规范 SSOT、溢出策略、`agy >= 1.5.20` 门禁与 CRAGGemini 0.6.4 钉选（#2475，由另一个会话合入）**：
  - **改动**（读 PR 正文）：新增 `src/config/agy-acp-spec.json`（与 CRAGGemini `src/acp_spec.json` 逐字节相同）与同步脚本；内联文本 MIME 放行扩到 22 个 `application/*` 精确类型 + `+json/+xml/+yaml`，仍拒绝 `image/svg+xml` 与二进制；默认溢出策略 `truncate`（见上）；`attemptRequestId` 与客户端 `X-Request-Id` 解耦，避免客户端重试撞 409；`gemini_session_conflict` 归 `request_protocol`；`gemini-host.py` 版本门禁 `1.5.20`（只告警，不拒绝服务）。
  - **合并前的评审与合并后体检**：合并前我（只读评审）发现与 `dev` 有 5 个文件冲突、32 个关联用例变红（`gemini-request-log` 46/46 → 15/46；`gemini-host-shards.py` 报 `AttributeError`）、面板把任意 `schedulable=false` 误标成永久，并提出默认 `truncate` 需要维护者拍板；作者推了修复，我对修复后的 PR 头（合入 `dev` 后）重跑了关联 125 个测试文件，本机复跑后只剩 `scoped-intercept-session`（`dev` 基线红），但**没有逐条复核每个 Major 是否真的修好**；PR 由另一个会话合并。
  - **已知边界**：0.6.4 内核的真实截断行为、真实 Rust 快照、宿主与 Docker 升级路径、ph24 / KVM / ARM64 都没跑。
- **钉选 `kin-oauth-auth` attestation-v2 与 CRAG 5.0.2（#2478）**：24 项摘要与两个 Release 逐项相等；把钉选的 `kin-oauth-auth`（`9a0bae61…`，静态 x86-64 ELF）放进评审树 `bin/` 后 `oauth-binary.test.mjs` 12/12 通过（此前该文件在 `dev` 上因缺二进制一直红）；手破 CRAG tarball 摘要一位被 `kernel-catalog.test.mjs` 拦下，`kin-oauth-auth` 那一项没有用例保护（只靠逐项下载比对）。**逐环境缺口见上方默认行为**。
- **0注入计费字段可配置、UI 风险确认与内核钉选（#2477，接管 #2468）**：作者 force-push 后 PR 标题与正文被替换成 `fix: bug fix`，原钉选的 Release 也被改名，我恢复了说明并对新头重新核对 24 项摘要。改动见上方默认行为；旧版 CRAG 5.0.0 的 `PromptIdentitySpec` 解析会忽略未知键（读 `origin/main` 源码），滚动升级窗口内不会因新增 `billing_key` / `billing_format` 返回 400。我补的测试补上了 4 个存活变异的反例（保留键、`;` 剥离、长度上限、旧字段名识别），手破后全部变红。**已知边界**：每种运行环境的实跑证据、真实上游对 `prompt=` 字段的反应都没有；`arm64-native-cli` 在 CI 里被跳过。
- **hCaptcha 证明求解服务配置（#2474，接管 #2463）**：Setup Token 遇到 `missing_client_attestation` 时，可在「设置 → 协议」配置 YesCaptcha 兼容服务（URL + client key，默认不配置、保留原错误）；key 只回显 `client_key_set`。作者重命名了导出 `publicRoutingNotify → publicRoutingConfig`，却没改两个引用旧名的测试（`notify.test.mjs` 整个文件 `SyntaxError` 加载失败，`panel-route-coverage` 1 例），我只改了这两个测试的导入名。**已知边界**：真实验证码服务与 claude.ai 链路没跑；`oauth-binary` 的 12 个用例在 #2478 的真实 helper 下通过。
- **调度器与 Gemini 准入收敛到 Rust SSOT（#2455、#2461、#2451、#2450、#2447、#2446，另一个会话合入）**：Sticky、Codex hold、Claude 熔断状态收敛到 Rust；Gemini 增加 `/internal/v1/live` 实时快照、`required_runtime_capabilities`、`quota.guard_large_cold`、派发前额度耗尽走 `switchNode`；agent-sessions、OpenAI usage、`ApiScheduler.pick` 的旁路改走 Rust；Rust `SystemPromptMode::Custom`；0注入预设别名统一；删除 M3 前死代码。**合并后体检发现并已修的问题**：#2461 给每个 `gemini_env` 发节点级 `quota_util_5h_pct`（取最紧窗口），Rust `quota_soft_exhausted` 对 `ClaudeVm` 以外节点按 Codex 阈值整体排除，Gemini 窗口耗尽而 `ag-claude-*` 有额度的账号被整体排除、第三方模型拿到 `503 no eligible available node`（#2469 让 `GeminiEnv` 与 `ClaudeVm` 一样跳过该判定，带 Rust 回归与手破）；#2461 同时让 5 个测试文件里 9 个用例断言已删除的 JS `unitCircuit`（#2476 按新契约改写，手破 3 处全部变红）。这两处都不在 `test:ci`，CI 看不出来。**已知边界**：我没有逐个验收这批 PR 的代码，只做合并后体检；`dev` 上仍有基线红（`scoped-intercept-session`、`issue-1776-active-usage-reconcile`、`zero-cache-breakpoints` / `zero-caller-system` / `zero-template-compatibility` 共 7 例）。
- **风控 / JEV 全面改造（#2462）**：风控与 JEV 的索引、迁移、封禁生命周期整体重写（SQLite `076`、PG `017`）。我上一轮提的 5 条 Major 作者都修了，我逐条用真实函数对旧头和修后复现过：迁移号避开 `dev` 已有的 075 / 016；封禁按 30 天保留期 GC，“违规→过期→GC→再违规”的累计次数递增到永久，别名绑定保留；切使用档案后蒸馏开关在配置、DB、文件三处一致；存量 403 蒸馏拦截读时升到 `400 policy_blocked`；JEV 用量批次失败后重入队并计入 `storageErrors`。验证：Node 22 容器 + 真实 `kin-scheduler` 的 `test:ci` 251/251；复核另在真 PG18 + Redis 8 上跑 6 个实库套件全过；手破各 Major 都被拦下。**已知边界**：PR 仍是 85 个文件 8 个主题（评审建议拆分，未拆）；我的 Minor 1–4、8 没有处理（`handle-codex` 诊断回填块生产不可达、`upstream_400` 索引删除后旧参数在 SQLite 全表扫描、蒸馏 `patterns` 上限 80→50）；`GET /api/panel/jev-usage` 的 `dropped_events_since_start`、flush 失败路径的溢出丢弃计数没有用例保护；PG 迁移文件头注释仍写 `015`、`docs/RISK.md` 没写 30 天保留上限；**一条未解决的 Cursor 安全评论（MEDIUM）**：Gemini 上游策略拒答把调用方控制的 session id 原文写进全局 `refusal_session_blocks`，不同租户共享或猜中同一个 ≥8 字符 id 会互相牵连（我读代码确认属实；`dev` 上 Gemini 内容拒答经 `recordBan → recordViolation` 本来就会产生同类记录，不是本 PR 新引入的面）；web vitest 没跑，多实例没验证。
- **日志读写背压、裁剪与退出排空（#2458）**：`PgLogWriter` 的待写队列加 `maxPending` 上限，PG 持续停滞时超出部分丢弃而不是无界占内存；单事务 flush；debug 裁剪不再误删同时间戳的行；JSONL 日志在退出时排空；`routing.json` 补丁排队；同时修了 #2474 合入后 `captcha_solver` 分支写 `routingConfig`（声明之前，`ReferenceError`）导致 `PUT /api/panel/routing` 带 `oauth.captcha_solver` 返回 503 的回归（改为写 `draft.oauth`）。验证：Node 22 容器 `test:ci` 250/250，关联 56 个文件 1153 例；3 条 Major（背压无界、debug 裁剪误删、JSONL 退出不排空）在真 PG18 / Redis 8 上复核为已修；手破 `captcha_solver` 回退与去掉退出时的 `requestLog.close()` 都被拦下。**已知边界**：PR 正文里 `formatRecentEntry` 剔除 `jev_state` 的说法与现行为（保留并截断到 4096 字符）不符；多实例并发和 “COMMIT 已执行但响应丢失” 的情形没验证；没有真实 `SIGTERM` 整套服务全链路。
- **账号读写镜像统一、临时停放单一真源与 PG `UNNEST` 排序写（#2457）**：把 VM 账号的读写镜像、`temp_unschedulable_*` 停放字段收口到 `oauth-credentials.mjs` 的单一读写入口（`readVmTempPark` / `setVmTempPark` / `clearVmTempPark`），PG 批量写按主键排序以固定锁顺序，`vm-db-sync`、`vm-registry`、`vm-file` 同步改写。**我评审时发现并已修的回归**：凭据刷新（`persistOauthToVm` / `mirrorWorkerCredentialsToVm`）会无条件清掉配额 / 429 停放，被停放的账号在一次刷新后立刻重新可调度；作者按我的复现修复（`findPreservedQuotaPark`：只清认证冷却、保留未到期的配额停放）。我用同一个复现脚本对比旧头与修复后：旧头两种停放都被清，修复后 `quota_5h` 停放在顶层与 `claude` 两个镜像里都保留、调度运行时与可用性视图都能看到，认证冷却仍按预期清除。**合并后补验**：PR 头合入当时 dev 的树，`test:ci` 251/251，相关 155 个文件在 Node 22 容器里 7 个失败，本机复跑全部通过，且这 7 个与 dev 基线的容器环境失败一致；对 M1 修复手破 3 处，2 处被 `oauth-credentials.test.mjs` 的 M1 用例拦下，**存活 1 处**：把“只有 `claude` 镜像带配额停放”的判断改成恒假，91 个用例仍全绿。**已知边界**：21 个文件 +1434 / -389，改写面大（评审建议把 PG 排序写与 `vm-db-sync` 从 `vm-registry` / 停放重构里拆出去，未拆）；我没有在这个头上重跑真 PG18 / Redis 8（GitHub `pg-redis-integration` 为绿）；没有真实账号与 `ph24`。
- **面板后端统计、PG 预聚合口径与查询形状（#2460）**：`StatisticsRepo` 的 PG 预聚合读取 016 新增的 5m / 1h 缓存创建与 TTFT / 耗时指标列；`UsageLogsView.listBatch` 的 `account_id` / `model` 查询改成两路互斥 `UNION ALL`；`ownerBilling` 去掉重复的总计扫描；新增 PG 原生 `repriceRangeAsync`（键集分页 + `UNNEST` 批量更新 + 回拨预聚合水位线 + 异步重跑聚合）；`windowStats` 补 `ORDER BY minute ASC`；`trimDebugToMaxBytes` 与 `_pruneUsage` 改成有界分批；`listHydrated` / `twoFactorEnabledFor` 去掉 N+1；`panel-routes.mjs` 补齐缓存失效矩阵，`/vms/:id/stop`、`/reset-fingerprint`、`/reconcile-fingerprint`、`/seed-settings` 的写盘临界区统一持 `withVmLock`，`/admin/routing` 与 `/api/panel/routing` 共用 `applyValidatedRoutingPatch`。**我评审时发现并已修的回归**：作者清理死路由时误删了仍在用的 `POST /api/panel/dataplane`、`POST /api/panel/wrap-cli/crag-kernel`（以及对应的导入与缓存失效条件），`kernel-seat-release` / `kernel-switch-recovery` / `kernel-install-writer-locks` 三个文件共 26 个用例变红（`404 panel route not found`），整个 kernel-install 文件还会挂到超时；这三个文件都不在 `test:ci`，CI 看不出来。作者按 dev 逐字恢复后，我在合并后的 dev 头上本机复跑六个文件：32 / 39 / 12 与 `settings-routing-audit` 10、`routing-runtime-load` 27、`panel-route-coverage` 4 全部通过。**已知边界**：PG 路径（`repriceRangeAsync`、`UNION ALL` 改写、分批删除）没有在真 PG18 上由我验证（作者说明由 `pg-redis-integration` 覆盖）；我没有对这些改动逐条手破；没有真实面板流量与 `ph24`。
- **Anthropic 每日 VM 新会话创建闸门（#2441；默认关闭）**：新增按账号等级 / 时区日界限制“每天最多创建多少个新会话”的闸门（6 档上限、PG 与 SQLite 双库账本、预占 / 提交 / 回滚、Rust `new_sessions_blocked`），面板「设置」与 VM 调度弹窗可配置，同时改了共享的 `zonedWallToMs`（统计、用量日志、`key-self`、`quota-window` 共用）与 `TimezonePicker` 的自定义 IANA 输入。**我评审时发现并已修的 4 个 Major**（合入前我发了评审，作者在约 30 分钟内修完并合入）：①客户端自报 `x-kin-parent-session` 可绕过闸门；②无 tools、单条 user、≤64 字符的短请求被当“探测”豁免且不计数；③水合失败后所有受限 VM 永久 fail-closed 且对外是 `429 daily_session_limit`（`Retry-After` 约 4.6 小时）；④“默认关闭零行为变化”不成立（Rust `admission.rs` 对探测的豁免影响既有配额闸）。**我在合并后的 `dev` 头上用重新编译的真实 `kin-scheduler` 重放评审时的 6 个复现**：25 个带伪造父会话的新会话由全部放行变为 0 个放行；短探测在上限满时返回 429；闸门关闭时探测与普通新会话在受限节点上都是 `503 pool_exhausted`；水合失败时返回 `503 daily_session_gate_unavailable`（`Retry-After` 5 秒），DB 恢复后约 7 秒内自动恢复（`blocked=false`、`used=1`）。同日 `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` 通过。**已知边界**：我的 Minor 1–11 没有逐条复核（PG 多实例下另一实例读数过期、JS 预占无兜底回收、`commitLease` 的 `finally` 在提交失败时仍记一次创建、第二套账号等级解析与 `inferClaudeTier` 并存、`session_hit` 等三条豁免无用例、共享时区函数的改动、warmup / 面板直发消息路径不计数）；PR 仍混了闸门 + 迁移 + Rust、面板、时区工具三类改动（评审建议拆成 3 个 PR，未拆）；没有完整运行时 + 真实 PG 的端到端、没有真实 Claude Code / SDK 对 429 与长 `Retry-After` 的行为、没有 `ph24`。
- **3-OS 槽位机器画像与四模块隔离（#2472）**：48 个文件 +9376 / -285。补齐 KVM / Docker 槽位在 `rebind`、`vm-recreate`、`import-commit`、时区持久化与集群远端文件推送中的机器身份同步；KVM Guest Agent 新增 `clear_slot_state`（按白名单清理会话态、保留凭据）；`count_tokens` 与 SSE `tool_use_id` hex 尾部缓冲冲洗修复；`vm.slot_epoch` 持久化，换号 / `credential/clear` / `reset-fingerprint` / `traits` 重建递增，控制面重启不回滚隔离 epoch。**合入前我的评审（只读）发现的问题，作者按说明已修，我没有逐条复核**：`scheduler-m3-cutover` 的 M3 Acceptance #8 变红（Node 侧新增了 StickyRouter 状态读写）；Windows 客户端流式 `input_json_delta` 下记忆目录路径还原后 JSON 非法；出站 `x-claude-code-session-id` 二次派生；存量槽位身份迁移与 OS / Git 人设单向改写这两处架构边界由作者拍板（见上方默认行为）。作者说明的验证：`slot-machine-env` 30/30、12 个关联文件 241/241、`crs-persona` + `system-prompt-spec` 93/93、`test:ci` 13/13、KVM Agent Python 12/12，M1–M3 各手破一处被拦下；合并后我对 `dev` 头做的整体体检见发版 PR。**已知边界**：配套 CRAG 内核改造在独立内核仓推进，`deploy/payload.json` 没有为它另钉（默认钉选已是 5.0.2，门控见上）；KVM Guest Agent 的变更怎样到达**已存在**的 KVM 槽我没有核对；真实 CRAG `<= 5.0.0` 与 `>= 5.0.2` 内核、真实 Anthropic 上游、`/dev/kvm` 集成都没有跑；作者自己留作后续的 Minor 4–6（远端 `clearSlotState` 本地副本语义、非 git 语境裸 SHA 隔离范围、滚动升级瞬时 continuation）仍开着。
- **跨槽 / 跨协议会话切换净化（#2479；叠在 #2472 之上）**：新增 `session-switch-purify.mjs` 并挂进 failover、协议层、CRAG 出站头与粘性管理 API：会话在 VM / 账号之间切换（failover、粘性重置、管理端 `deleteByFilter`、外来 `toolu_*` 回放）时，重新生成出站会话、剥离异号 thinking 块、邮箱 / 路径泄漏与内部 SHM / CRAG 会话路径，对账号隔离的 tool id 做可逆重映射并在响应里还原；内存里的 `outboundSlotPurifyLedger` 记录已净化的世代。作者说明的验证：8 个关联套件（含 `scheduler-m3-cutover` 9/9、`agent-summary-routing` 13/13、`sticky-router` 52/52、`slot-machine-env` 30/30）与 `test:ci` 13/13。Cursor 把它标为 High Risk（每次 failover 都经过身份与 tool id 重映射）。**已知边界**：我没有评审过这个 PR 的代码（只在合并后做体检）；`outboundSlotPurifyLedger` 是进程内存，控制面重启或多实例下的净化世代不共享（读 PR 描述，未复现）；没有真实 failover 流量、没有真实 PG18、没有 `ph24`。
- **官方客户端 fp3 验证跳过 `<local-command-caveat>`（#2454，接管 #2427；作者 DoyoDia）**：执行本地斜杠命令后再提问的合法官方请求此前稳定 `403 claude_code_only`（`fp3_mismatch`）。接管提交修了作者版本新引入的回归（`<system-reminder>` 正文引用元标签字面量时被整体拒绝，恢复首个闭标签语义）、Node 与 Go 的 Unicode 小写分歧（`İ`），并补了“整体回滚”等用例。**已知边界**：至多一个 caveat 的规则只在单个字符串内生效，拆成多个 content 块可绕过；Go 对代理对的哈希与 Node 的 UTF-16 码元哈希不一致（既有问题，另行跟踪）。
- **SSH 认证失败改用 422，不再把控制台踢回登录页（#2470；作者 xidongyuandong，外部贡献者）**：`connectSsh` 的 `auth_failed` 原为 401，控制台把 `/api/panel/*` 的 401 当成面板会话过期并跳登录；改为 422，`code` 与文案不变。仓库内按 `code === 'auth_failed'` 匹配的调用方不依赖数字 401。手破改回 401，新增用例变红。**已知边界**：没有在真实浏览器里点“接入 → 探测”。
- **Responses WebSocket 回放保留流式输出项并隔离帧级会话（#2471；作者 Gooda-git，外部贡献者）**：上游在工具调用轮次通过 `response.output_item.done` 下发输出项而 `response.completed.output` 为空，连接级回放缓存记成 `[]`，后续 `previous_response_id` 展开缺上一轮工具调用，上游 `400 No tool call found…`；握手头会话键污染帧级路由。改动集中在 `responses-ws.mjs`。手破 5 处（回退到终态输出、握手头不剥离、不删 `x-client-request-id`、回放不带会话字段、写入不带 `sessionFields`）都被新增用例拦下，表现为用例卡住被取消而不是断言文本。**已知边界**：没有真实 Codex 上游与池化转发客户端。
- **PG 核心：迁移、连接池、聚合水位线与缓存韧性（#2456）**：我提的 6 条 Major 在真 PG18 / Redis 8 上复核都已修（事务超时不再半提交成功；Redis 半失败自动恢复；watermark 回拨不被并发聚合覆盖；015 遇到 INVALID 索引会先 `DROP INDEX CONCURRENTLY` 再重建；drain 响应丢失后增量可取回；PG 通知断连后重连补偿失效）。**已知边界**：drain 的修复引入一个窗口——claim 响应已收到、确认失败时租约过期后同一增量可能再返回一次（至少一次语义，待作者表态）；聚合 watermark 的 CAS 条件没有用例保护；`VM2API_DB_IDLE_TX_TIMEOUT_MS` 没有公开文档。
- **核心 / 身份 / OAuth 层加固（#2465）**：限流桶、面板会话、Codex OAuth 会话、用量缓存加容量上限；`cookie-auth` 原生 helper 加超时（`max(timeout×9, 120s)`）与输出上限；头文件原子写 `0600`；`setPath` 写时复制并拒绝 `__proto__` / `constructor` / `prototype`。手破限流桶 / 用量缓存 / Codex 会话上限被拦下；**没被拦下**：面板会话 `MAX_PANEL_SESSIONS` 上限无用例，`setPath` 守卫是第二层（写时复制已避免全局污染，按等价变异记）。
- **Go 控制面辅助加固与死代码清理（#2466）**：`redact` 请求超时与响应中断一律落到 `503 redaction_unavailable`（保持 fail-closed）、capability 比较改 `crypto/subtle` 且空 capability 一律拒绝、capability 文件先 listen 后原子写；清理 `writer.go` 等死代码。Go 三个模块 `go test` 与 `check-gofmt.mjs` 通过。**已知边界**：去掉客户端超时的手破表现为用例卡住被取消；`SIGTERM` 优雅退出没有 `systemd` 端到端验证。
- **cluster / transport 生命周期加固（#2464）**：Node 22 下新增用例曾被取消、CI 红，作者去掉 8 处作业范围内定时器的 `unref` 后修好（Node 22 容器单独跑 `unix-bridge` 10/10、`docker-memory-api` 18/18、`cluster-bridge-lifecycle` 14/14、`cluster` 13/13；回退修复后分别 9 / 6 个用例被取消）。**已知边界**：`cluster-manager.mjs` 的那处定时器没有用例等它；“关停时定时器是否拖慢进程退出”只靠读代码。
- **面板前端：停止后台轮询、统一 query key、清理死导出（#2467、#2459）**：`refetchIntervalInBackground: false` 贯穿 cluster / pools / settings / logs；删除 3 个未引用的错误页；`vm/queries.ts` 的 official-cc key 统一。`tsc`、`web test:ci` 99/99、相关 vitest 全绿；手破 `cluster/queries.ts` 的轮询选项与 #2459 的 10 个源码文件中 7 个被拦下（`docker-tab.tsx`、`logs/index.tsx`、`official-cc-card.tsx` 与两个纯类型文件没有用例）。**已知边界**：没有浏览器里观察后台标签页的网络请求，没跑 `vite build`；`eslint` 有 `features/vm/queries.ts:221` 一处 `dev` 上已有的 `exhaustive-deps` 错误。
- **测试 / 原因表修复（#2449、#2452、#2476）**：#2449 给 `license_invalid`、`crag_prompt_replace_empty_unsupported` 两个调度原因补上 `schedule-state` 原因表的 `STATELESS` 行（`schedule-state.test.mjs` 在 `dev` 基线上一直失败）；#2452 让 `pg-log-writer` 不再把迁移 012 钉成最后一个迁移；#2476 把 Gemini 5 个文件按新契约改写成断言失败上报与 Rust 限制状态（见上）。
- **发版前对 `dev` 头 `8a16a1721`（含上面全部 31 个合并）的整体体检**：Rust `cargo fmt --check`、`clippy --workspace --all-targets -D warnings`、`cargo test --workspace --locked` 通过，并重新编译真实 `kin-scheduler` 用于测试；Node 22 容器 `test:ci` 254/254，相关 301 个文件里 19 个在容器内失败，其中 17 个我逐个在本机复跑：`egress`（13 例，在 v1.5.013 上同样 28 过 / 13 败，WSL UDP 回环限制）、`oauth-binary`（缺 `bin/kin-oauth-auth`，二进制不入库）、`zero-cache-breakpoints` / `zero-caller-system` / `zero-template-compatibility`（共 7 例，`dev` 基线红）与 `bench-20k`、`issue-1776-active-usage-reconcile`（`dev` 基线红）是已知基线，其余 `gemini-host`、`gemini-native-eligibility`、`gemini-routing-config`、`kernel-router`、`kvm-crag-subscription-agent` / `-runtime`、`kvm-proxy-oauth-closure`、`panel-vm-seed-settings`、`routing-redaction-budget`、`routing-runtime-load`、`slot-migration`、`wu3b-slot-user-runtime` 本机全部通过（容器内失败属环境差异）；`web`：`tsc -b` 无错，改动涉及的 6 个测试文件 132/132，全量 vitest 只有 `vm-stats-error` 1 例（`dev` 基线红），`prettier` 无差异，`eslint` 在 `web/src/types/panel-vm.ts` 有 2 个受限导入错误（在 `331cc518a` 上同样存在）。**没有覆盖**：`bin/kin-oauth-auth` 钉选二进制下的 `oauth-binary` 用例本次没跑；真实 PG18 / Redis 8 没在这个头上重跑（GitHub `pg-redis-integration` 对各 PR 为绿）；没有 `ph24`、没有真实流量。
- 部署说明：控制面（Node）、前端（`web/`）、Rust `kin-scheduler`（#2450、#2455、#2461、#2469）、Go helper（#2466）、Python Gemini host（#2475）与文档变更，随镜像发布；**含 SQLite / PG 迁移（见上），PG 015 使用 `CREATE INDEX CONCURRENTLY`**；**含默认钉选变更与密钥零轮换**（CRAG / CRAGGemini 的授权公钥与 `payload_key_id` 不变）。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.013 — 2026-12-01 · CRAG V4 `zero` 人设把第三方 system 搬到首条 user 消息；Codex 可选跳过同会话串行；流式 Responses 历史超限可被客户端压缩恢复；VM 列表列布局

这一版含 4 个合并（#2439、#2440、#2442、#2417，按“不要积压 PR”的要求合成一版发出；#2417 由另一个会话在本版发版 PR 合入之后、`dev → main` 合并之前合入，所以本小节是补记）。没有真实流量、没有 `ph24`、没有真实 Codex 客户端的验证，逐条写在“已知边界”里。

- **CRAG V4 上 `zero`（0注入）人设：第三方 system 搬到首条 user 消息（#2439，接管 #2433；作者 panjinhe，外部贡献者；我补了测试与文档）**：
  - **问题**（作者的生产观察，我没有复现）：11-29 至 12-01 共 74 次上游 400（"Third-party apps now draw from your extra usage"），客户端均伪装 `claude-cli` UA（Hermes Agent、OpenCode、pi）；`zero` 人设此前把调用方 `system` 原样转发，出站 system 与入站逐字节相同。
  - **改动**（读自 `src/lib/protocol/handle-protocol.mjs` 的 `zeroForeignRelocate`）：在“headless bridge + `zero` 人设 + 无自定义模板 + 非 official / strict passthrough + 搬迁闸门通过（官方流量只搬迁外来块、遵守全局开关）”的交集里，复用其它预设已有的搬迁，把 `system` 搬到 `messages[0]` 开头、`system` 清空；`crag_persona_preset=zero`、`crag_prompt_version` 不变。搬迁不成功时回落到旧输出。
  - **行为变化**：`zero` 此前对第三方流量“原样保留调用方 `system[]`、不向 `messages[0]` 迁移”（`docs/PROTOCOL.md` 的 `zero` 行写着这一点，已改成写明新规则）；系统块的 `citations` 搬迁后不再转发。自定义 zero 模板、旧 TUI worker、官方流量、池显式 `zero_inject` / `override` / `passthrough` 不搬迁。
  - **验证**：容器内 `test:ci` 247/247；相关 47 个文件 988 个用例，986 通过，唯一失败的 `scoped-intercept-session` 在基线上本来就失败；`crag-opt2a-upgrade-bridge` 17/17、`crag-v4-protocol-invariants` 7/7。我对 9 个条件做了手破：作者的用例拦下 3 处，我补的“自定义 zero 模板不搬迁”“旧 TUI worker 不搬迁”拦下 2 处；这两个场景我先在 `origin/dev` 与 PR 上各跑一遍，输出逐字节相同才固化成断言；另补了“逐轮追加后搬迁出的 `messages[0]` 字节不变”的用例。
  - **已知边界**：`!strictPassthrough`、`!officialPassthrough`、`cragPersona === 'zero'` 三个条件去掉后测试仍全绿，我读代码判断是与既有守卫重复的冗余条件，没有构造证明等价；池显式 `zero_inject` / `override` / `passthrough` 的“不搬迁”没有用例（夹具里没有池）；真实 CRAG 4.0.5 zero 槽与真实第三方客户端没有运行；搬迁后第三方 agent 行为（system 变成 user 内容）与真实内核对大用户消息的限制没有评估。
- **Codex：可选跳过同会话串行门禁 `routing.codex.skip_session_gate`（#2440，修 #2379 的请求；报告者 Gooda-git）**：
  - **问题**（读 issue 与源码，前提属实）：`handleCodexProtocol` 调 `acquireNode` 时从不传 `skipSessionGate`，同一 `(origin_pool_id, openai, session_id)` 的并发请求在 Rust `SessionGate` 里单会话 FIFO 串行，无状态子代理并发时后发请求排队，可能 429 `session_queue_timeout`。
  - **改动**：新增 `routing.codex.skip_session_gate`（布尔，**默认 `false`，默认行为不变**；`PUT /api/panel/routing` 非布尔值被拒绝，归一化只认严格的 `true`）。开关为 `true` 且请求既没有 `body.previous_response_id`、也没有 `inboundSession.previous_response_id` 时，才传 `skipSessionGate: true`；带 `previous_response_id` 的请求仍串行。Rust 侧核对：`skip_session_gate` 只决定是否获取 `SessionGate`（`engine.rs:480`）和 dry-run 的 peek（`:676`），会话粘性靠 `is_ephemeral_probe`，不受影响。只改 `handleCodexProtocol`；`handleCodexSearch`、`handleCodexImages` 不变；没有面板界面。
  - **验证**：容器内 `test:ci` 247/247；相关 18 个文件 242 个用例，容器内唯一失败的 `routing-runtime-load` 本机重跑通过；新增用例经 `handleCodexProtocol` 入口断言传给调度器的参数（默认、关、开、两种 `previous_response_id` 来源、非布尔值、Chat / Completions 兼容入口），我做了 6 处手破各被拦下。Codex 写出主体后被用量上限打断，验证由我完成。
  - **已知边界**：没有真实 Codex 客户端与真实同会话并发，`SessionGate` 放行行为本身没有端到端运行，只断言了传给调度器的参数；开关打开后同会话并发请求落到同一槽位时的上游顺序与缓存复用没有验证（报告者在自己环境里的实测我没有复现）。
- **流式 `/v1/responses` 历史字节超限时返回 `response.failed`，客户端可压缩恢复（#2442，修 #2436；报告者 @25373025863）**：
  - **问题**（读源码与 openai/codex 主干，没有用真实 Gemini 账号和真实 Codex 复现）：历史字节超限（`prompt_part_too_long`，190,000 UTF-8 字节）在建流前走 HTTP 400 JSON；Codex 只有收到 `response.failed` + `error.code = context_length_exceeded` 才会映射为 `ContextWindowExceeded` 并删最旧历史重试，HTTP 400 只变成 `InvalidRequest`。
  - **改动**：仅在“`/v1/responses` + 流式 + 尚未写出输出 + HTTP 400 `gemini_invalid_request` + `details.reason = prompt_part_too_long` + `limit` / `actual` 为安全整数且 `actual > limit`”同时成立时，返回 HTTP 200 SSE，只含一个 `response.failed`（`error.code = "context_length_exceeded"`、`output: []`、整数 `limit` / `actual`，不带 `response.completed` / `[DONE]`）；日志仍记失败、原错误码保留、不生成用量、不计费。另修一处映射缺口：CRAGGemini 把边界放在信封顶层 `limit` / `actual`，`mapCragWorkerError` 此前只保留 `workerCode`，现在在 `prompt_part_too_long` 且是安全整数对时挂 `details`，`buildMappedInferFailure` 带到抛出的错误上（否则这条返回对 CRAGGemini 来源的超限永远不触发）。
  - **没有改**：190,000 字节上限本身、静默截断、伪造 `response.completed`；非流式 Responses、Chat、Anthropic、Gemini 原生、401/429、其它 400、已写出输出的错误路径不变；不把其它协议的错误码统一改成 `context_length_exceeded`；CRAGGemini（闭源）冷恢复把超长历史拼成一个 ACP prompt 的问题不在这里（0.6.2 已把超过 190,000B 的冷历史溢出到 `systemPrompt.append`，默认钉选自 v1.5.012，我只读了该 PR 说明）。
  - **验证**：容器内 `test:ci` 247/247；相关 113 个文件 2179 个用例，仅 3 个基线本来就失败的文件失败；用 CRAGGemini 真实 `error_json` 形状的信封，经真实 `mapCragWorkerError`、真实 scheduler（host `infer` 与原生直连两条路径）、真实公共入口，断言得到唯一的 `response.failed`；`routes.mjs` 判定的 8 个条件与映射的 5 处我各手破，全部被拦下（其中 2 处补了单规则用例后才被拦下）。
  - **已知边界**：没有真实 Codex 压缩重试、没有真实 CRAGGemini 冷恢复；其它 Agent 框架对 `response.failed` 的处理没有逐个核对；Python host 的 `_map_worker_error` 没有改动也没有补用例；真实超过 190,000B 的请求体没有端到端发送。
- **VM 列表：隐藏的次要信息不再挤截槽位名，常显时账号 / 出口单独成列，列宽按内容（#2417，作者 Niutopia，外部贡献者）**：
  - **问题**（读 PR；我没有在线上环境复现）：1.5.008 之后，「次要信息常显」关着时槽位格里用 `opacity-0` 隐藏的邮箱 / 运行方式 / 出口仍占宽度，把首列拖成固定宽度后名字被挤截；常显开着时槽位格一行塞七八样东西、上下行对不齐；固定宽的数字列放不下表头，健康 `100% 996/996`、“24h 无请求”被截断。
  - **改动**（读自合并后的 `web/src/features/vm/vm-list-table.tsx`，只改这个文件和它的测试）：常显关时不再渲染透明占位，邮箱 · 运行方式 · 凭证 · 机器放进槽位名的悬停提示，非 Gemini 行的出口芯片以不占布局宽度的悬浮层（`data-unpinned-exit-overlay`）保留、仍可点击触发 `/exit-probe`；常显开时「账号」「出口」各占一列；除槽位外各列改为 `minmax(最小宽, auto)`，表格 `width: max-content`；没有这项的额度窗口显示淡色“—”；`buildVmTableGridTemplate` / `buildVmTableMinWidth` 保留 #2391 的第 3 参 `colWidths`，`accountCol` 为第 4 参，`kin.vm.first-col-width`、`kin.vm.col-widths`、`kin.vm.list-pin-sec` 三个存储键互不干扰。
  - **验证**：该 PR 合入时 PR 上没有验收评论，我在合并后的 `dev` 头 `5670a8e19` 上补验：`web test:ci` 9 个文件 99/99；`src/features/vm` 51 个文件里 50 个通过，唯一失败的 `vm-stats-error.test.tsx` 我把 #2417 的两个文件还原到合入前再跑，同样失败，是基线问题；`tsc -b` 无错误；两个文件 `eslint` 0 error（13 条既有的 `react-refresh` warning）、`prettier --check` 通过。作者在 PR 里写的是 vitest 213 个文件 1404 例仅 1 例失败（同一个基线用例）。此前对旧版的评审意见（出口芯片被移除、出口列只断言表头、签名与 #2391 冲突）作者已按条处理，新版本我没有再让 Codex 评审。
  - **已知边界**：没有在真实浏览器里验证拖拽、横向滚动与缩放布局，没有跑 `vite build`，我没有做手破。
- 部署说明：控制面（Node）、前端（`web/`）与文档变更，随镜像发布；零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。**默认行为变化只有一处**：CRAG V4 headless bridge 上 `zero` 人设的第三方请求会搬迁 system（见 #2439）；`skip_session_gate` 默认关闭。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.012 — 2026-12-01 · 本地工具排空在格式化协议上被正确识别；工具历史缓存可配置；Gemini 附件 / 错误脱敏；拒答与出口清理守卫收紧；CRAG 自动更新不再降级

这一版含 10 个合并（按“不要积压 PR”的要求合成一版发出），都已在各自 PR 的验收评论里写明验证范围；没有真实流量、没有 `ph24`、没有真实浏览器的验证，逐条写在“已知边界”里。

- **Gemini 本地工具排空在 Responses / Chat / Anthropic 格式化协议上被正确识别（#2435，修 #2421；报告者 @25373025863 给出了源码位置与对照数据）**：
  - **问题**（读 issue 与源码；线上现象我没有复现）：原生 Gemini 把已排队的多个工具调用逐个交给客户端，后续“排空轮”没有新推理、usage 全零。但格式化协议的帧自带 `model`（Responses 的 `response.model`、Chat 的 `model`、Anthropic 的 `message.model`），`consumePassthroughStreamResponse` 把它当成“上游报告了模型”，而 `isLocalToolDrain` 要求没有报告模型，所以这些排空轮不被识别为本地排空。
  - **改动**（读自合并后的 `src/lib/gemini/scheduler.mjs`）：新增 `providerModelVersion`，只由两类上游证据设置——Gemini 原生 `modelVersion`，以及 `kin_provider_result` / 响应头里的 `model`、`reported_model`、`model_version`；`isLocalToolDrain` 改用它。`reportedModel` 的语义不变，日志里的 `response_model` / `upstream_model` 仍用它。同账号、已绑定续接、等待工具结果、有真实工具调用、全部 usage 为零这几个条件原样保留；缺失 / 不明 usage 和有真实模型证据的轮次保持原来的回退。
  - **没有改**：报告者的第二点诉求——给下游一个“明确无新用量”的稳定语义（例如响应里的标识）——这次没有做；下游 NewAPI 是否因此不再重新估算，需要报告者在新版本上复验。`generation_ms` 口径见 #2375，不在这次改动里。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`：`npm run test:ci` 247/247；相关 112 个测试文件 2127 个用例，仅有 `origin/dev` 基线同样失败的 3 个文件（`schedule-state`、`scheduler-m0-migrations`、`scoped-intercept-session`）。新增 5 组共 67 个场景（三种格式化协议、Gemini 原生两条路径、有真实模型证据、缺失 / 未知 usage、正常回退）；Codex 做 5 轮手破，各被拦下，我没有另做手破。
  - **已知边界**：没有真实 CRAGGemini 载荷与真实下游计量，报告者的复现脚本需要真实 Gemini 账号我没有运行；没有对全部协议和全部载荷版本做矩阵。
- **工具调用历史缓存可配置，并在提交 / 回滚 / 缩容后重新淘汰（#2428，接管 #2409；作者 dofastted）**：
  - **改动**：`ToolResultPruneCache` 的容量可在「设置 → 协议」的“工具调用历史”区块配置，档位 `16 / 32 / 64 / 128` MiB（`routing.compatibility.tool_result_prune_cache_mib`），保存后热生效；`preserve_pruned_tool_results` 开关一并暴露。我在作者提交之上修了一个缩容缺陷：所有会话都在途（条目被锁）时缩容，后来提交 / 回滚也不再淘汰，缓存会一直超过新预算；现在淘汰循环抽成 `evictOverBudget()`，`setMaxBytes`、`commit`（含未验证就返回的路径）与实际释放了锁的 `rollback` 之后都会调用。
  - **默认值变化**：默认容量由 16 MiB 变为 **32 MiB**（作者有意改动，我保留）；已开启保护、未设容量的部署，预算会翻倍（约多 16 MiB 内存），我没有量化到真实部署。
  - **验证**：容器内 `tool-result-prune-cache` 所在 3 个相关文件 91/91，`test:ci` 239/239；我独立做 3 处手破各被拦下，Codex 另做 2 处。
  - **已知边界**：用例是内存对象加注入时钟，没有真实流量；设置页交互没有在浏览器里看。
- **多账号错误归类 / 冷却统一的几处缺陷修复（#2434，接管 #2404；作者 dofastted）**：
  - **改动**：普通 `invalid_grant` 允许刷新、只有明确的吊销证据才摘池（修轮换竞态里把可恢复的 401 当吊销）；200 流内收到 429 时按终态状态换号并上报；保留 `cooldown_model`（模型级冷却不再被当成账号级）；前端“恢复”按钮接到现有 recover 接口。#2404 其余的归类 / 冷却统一内容原样保留。
  - **验证**：容器内 `test:ci` 239/239；相关 72 个文件 1529 个用例，仅 `schedule-state`、`scoped-intercept-session` 失败（基线同样失败）；Codex 做 6 处手破各被拦下，我没有另做手破。
  - **已知边界**：没有真实上游的 `invalid_grant` 竞态与流内 429；没有在浏览器里点恢复按钮；Web 构建在 Codex 沙箱里没跑；#2411 先合入，#2404 并入最新 `dev` 后没有再整批重跑相关测试，合并后的树由 CI 覆盖。
- **拒答检测收紧，会话封锁文案的内部字段不再出现在客户端响应里（#2431，接管 #2411；作者 dofastted）**：
  - **改动**：上游参数错误（`API Error: unsupported stop_reason value: refusal`）不再被判为内容违规、不再触发设备处罚；保留既有 400 临时封会话规则；新文案的三项内部字段移出客户端 body，只留内部日志字段；处罚文案按实际执行的处罚生成。默认商用开关保持关闭；设置页与文案本身不动。
  - **验证**：容器内 `test:ci` 239/239；相关 107 个文件 1934 个用例，仅基线同样失败的 3 个文件失败；Codex 做 5 处手破各被拦下。
  - **已知边界**：真实上游里该参数错误文本是否出现是评审的推测，没有线上证据；收紧后的正则对真实拒答文本的召回没有用线上样本核对；设置页交互没有看。
- **Gemini：503/529 原因映射、纯文本附件保留、`slot_busy` 根因脱敏，默认钉选 CRAGGemini 0.6.2（#2430，接管 #2410；作者 dofastted）**：
  - **改动**：ACP 503/529 原因映射（`memory_pressure`、`details[].metadata.{retryable,failoverable}`）；`inlineData` 纯文本媒体解码（`text/*`、`application/json|xml|yaml`，严格 base64、2 MiB 上限、UTF-8 校验）；`slot_busy` 根因里的凭据脱敏。我修了两处：IR 构建路径（`rawResponse` 优先）上 `response` 非空时工具文本附件被丢弃的问题，以及 `sanitizeErrorSummary` 的四类脱敏（Bearer、URL 口令、API key、`sk-`）；与已合入的 #2408 `error-policy.mjs` 冲突按 dev 侧解决（等价优先级，不改 #2408）。`deploy/payload.json` 默认钉选 `payload-2026.12.01-gemini-0.6.2` 原样保留，5 个资产大小与 digest 与 release 资产逐项相等（5/5），`fetch-default-gemini.py` 输出 `Verified Gemini payload 0.6.2`，零密钥轮换。
  - **验证**：容器内 `test:ci` 240/240，相关 16 个文件 408 个用例（容器内缺 `python3` 的 1 个文件本机重跑通过）；Codex 做 6 处手破各被拦下，我没有另做手破。
  - **已知边界（默认钉选翻到 0.6.2）**：`ph24`、其它宿主、ARM64、Docker / KVM / custom-os 各环境都没有 0.6.2 的运行证据，授权服对 `x-crag-wrap: 2` 的处理沿用 1.5.005 的未核对状态；闭源仓 `antigravity-cli-proxy#34` 只核对到权威仓 `master` 仍是 0.6.1 提交，没有核对 #34 源码。需要退回时，把 `deploy/payload.json` 的 Gemini 钉选改回 1.5.006 随附的 0.6.1 条目再发版。`sanitizeErrorSummary` 是共享函数，正则变宽后对其它调用方的摘要有影响，我只跑了相关测试，没有逐个审计调用点。
- **CRAG 自动更新不再降级；以 root 探测 `agy` 版本前先校验可信（#2429，接管 #2403；作者 dofastted）**：
  - **改动**：#2403 整体对齐 v1.5 的二进制生命周期与 CRAG 钉选默认值（`Dockerfile`、`deploy/Dockerfile.arm64-control`、`deploy/install.sh`、`scripts/update-crag.mjs`、`kernel-catalog.mjs` 等 32 个文件）。我修了评审发现的两处：`update-crag.mjs` 默认及 `--latest` 保留版本更高的本地槽、集群槽和缓存，只有显式指定 tag 才允许降级；`install.sh` 探测 `agy` 版本前先验证它是常规文件、软链解析后仍在预期目录内、属主 root、不被组 / 其他人写、完整父目录链同样不可被非 root 写，不满足就不执行并按“版本未知”处理。
  - **验证**：容器内 `test:ci` 239/239；相关 67 个文件 948 个用例，3 个基线同样失败（`egress`、`issue-1776-active-usage-reconcile`、`kernel-switch-recovery`），其余容器内失败的文件本机重跑通过；Codex 做 2 组手破各被拦下。
  - **已知边界**：**部署行为变化**——升级时 `install.sh` 对 `agy` 的校验更严，不满足的环境会得到“版本未知”而不是探测结果；没有真实 `install.sh upgrade`（systemd、root、多槽）与 arm64 镜像的实测；#2403 里未被评审指出的 `Dockerfile`、钉选默认值等改动我没有逐行审，依赖 Codex 的只读评审与 CI。
- **出口清理在未确认的默认根上拒绝执行，并保留系统 worker 二进制回退（#2432，接管 #2424；作者 dofastted）**：
  - **改动**：#2424 统一 v1.5 的 `/opt/vm2api` 二进制与项目根解析（18 个文件）。我修了评审发现的两处：`vm-file.mjs` 默认项目根此前仅凭“目录存在”判定——旧部署仍在 `/opt/kin-gateway`、旁边残留空的 `/opt/vm2api` 时，`egress-maintenance sweep --apply` 会对空库“清理”；现在默认根必须有部署文件以及 `data`、`vms` 目录才算确认，无法确认就在打开数据库之前拒绝并提示用环境变量 / 参数指定；`vm-runtime.mjs` 恢复自定义根缺 worker 时的系统路径回退。
  - **验证**：容器内 `test:ci` 239/239；相关 47 个文件 943 个用例，容器内 6 个失败在本机重跑只剩 `oauth-binary`（基线 0/1）；Codex 做 3 处手破各被拦下。
  - **已知边界**：没有真实 Docker / KVM 出口容器与真实旧部署目录，`sweep --apply` 的拒绝只在夹具里验证；Windows / WSL 路径与完整 `install.sh upgrade` 没实测；#2424 其余 17 个文件的改动我没有逐行审。
- **AFO：Gemini host 列表请求补传空 payload，`hostRequest` 缺 payload 时默认 `{}`（#2418；作者 dofastted）**：`panel-routes.mjs` 的 `listGeminiEnvs` 调用 `hostCall('list')` 漏传参数，`gemini/routes.mjs` 里 `JSON.stringify(undefined)` 导致 `Buffer.byteLength` 抛 `TypeError`；改为显式传 `{}` 并在 `hostRequest` / `hostStreamRequest` / `callGeminiHost` / `callGeminiHostStream` 里按 `payload ?? {}` 序列化。**已知边界**：新增回归测试只覆盖 `callGeminiHost`，撤销流式路径的默认处理后测试仍会通过；没有真实 AFO 部署与真实 Unix socket。
- **清理前端与后端的死代码，并对齐探测来源口径（#2423、#2422；作者 dofastted）**：前端移除确认无引用的 `vm-pool-members*`、`vm-pools-card.tsx` 旧卡片、`engine-contract` 死导出等（-474 行）；后端移除 42 个零引用的导出并把文件内自用辅助函数收口为非导出，`schedule-eligibility.mjs` 的 `TEST_PROBE_SOURCES` 与前端 `vm-status.ts` 对齐（加入 `health-probe` / `kin-health-probe` 与大小写不敏感匹配），`wrap-cli-runtime.mjs` 缺模板提示文案更新。**验证**：被删符号逐个做全词引用扫描，没有真实引用；前端 `web test:ci` 98/98、`tsc -b` 无错误；后端相关 82 个文件 1407 个用例，仅基线同样失败的 `schedule-state` 失败。**已知边界**：#2423 删掉 `vm-type-visual.test.ts` 同时移除了仍在使用的优先级颜色断言，低 / 中档与非法值的颜色现在没有直接保护；#2422 的探测来源扩展对 `recordLastProbe` 保留旧记录的新行为、`trim` 都没有用例；引用扫描不覆盖运行期动态拼出来的引用。
- 部署说明：控制面（Node）、前端（`web/`）与 `deploy/` 脚本变更，随镜像发布；`deploy/payload.json` 的 Gemini 默认钉选翻到 0.6.2（见上）；零数据库迁移、零 Rust / Go 改动、零依赖变更、零密钥轮换。`install.sh` 与 `update-crag.mjs` 的行为有变化（见 #2429）。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.011 — 2026-12-01 · 工具回放记录按会话保留，长会话不再反复重写缓存；VM 列表尾部数据列可拖拽调宽

这一版含两个合并（两个功能互不相关，按“不要积压 PR”的要求合成一版发出）。

- **`issued-tool-replay` 的回放记录改为按会话保留（#2420，接管 #2414；作者 Niutopia，外部贡献者；我加了测试提交）**：
  - **问题**（读 PR 与源码；作者线上真实会话现象我没有复现）：回放记录负责把上游下发、客户端回传时去掉了的字段（如 `caller`）换回原样，保证发给上游的历史逐字节不变。旧实现把所有会话的记录放在一张全局表里（512 个前缀桶 / 16MB），`restore` 不刷新顺序；网关繁忙时，仍在使用的长会话最旧的记录被别的会话挤掉，那条旧调用改用客户端版本发出，前缀从那里断开，之后全部重写缓存，且一次比一次靠后。
  - **改动**（读自合并后的 `src/lib/protocol/issued-tool-replay.mjs`）：记录按会话（沿用现有的回放 scope）分组；会话有任何请求（`remember` 或 `restore`）就续期；闲置超过 70 分钟（比 1h 缓存 TTL 长）才整组丢弃；到上限（总 256MB、4096 个会话、每会话 32MB / 8192 条）时拒收新的、不挤旧的，拒收计数并在日志 `issued_tool_replay_refused` 里每 10 分钟最多一条；`KIN_ISSUED_TOOL_REPLAY_MAX_MB`、`KIN_ISSUED_TOOL_REPLAY_IDLE_MIN` 可调；返回值多了 `stats()`。匹配与替换逻辑一行没动。
  - **没有改**：回放不持久化，进程重启后各会话仍会各重写一次。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`：`issued-tool-replay.test.mjs` 12/12；`npm run test:ci` 240/240；53 个相关测试文件整批 1047 个用例，只有 `scoped-intercept-session` 失败（`dev` 基线同样失败）。用旧实现跑作者新增的 5 个用例全部变红；我做了 8 处手破，7 处被拦下，未被拦下的“已有会话上的总字节上限”我补了一个用例。作者的新测试文件按规范并入既有测试文件，测试文件总数不变。
  - **已知边界**：总量上限从 16MB 提到 256MB，按 UTF-8 长度记账，实际堆占用会更大；没有做 4096 个会话同时活跃的压力测试，部署规模不同的用 `KIN_ISSUED_TOOL_REPLAY_MAX_MB` 调。没有真实流量和上游缓存命中率数据。
- **VM 列表尾部数据列可拖拽调宽（#2391，作者 grain-lu，外部贡献者）**：
  - **问题**（读 PR）：固定网格里尾部列只有 40–48px，`今日请求数`、`执行位/在途` 这类 5 字表头放不下，文字互相压叠。
  - **改动**（读自合并后的 `web/src/features/vm/vm-list-table.tsx`，基于 1.5.008 的 subgrid 表格）：给尾部数据列的表头加拖拽把手（`role=separator`、可聚焦，指针拖拽、方向键、双击还原），宽度按列键存 `localStorage` 的 `kin.vm.col-widths`，与首列调宽的 `kin.vm.first-col-width` 互不影响；三条额度轨道保持在尾部列模板里。
  - **验证**：`web test:ci` 100/100；17 个相关前端测试文件 231/231；`tsc -b` 无错误；`eslint` 0 错误。另让 Codex 只读评审合并后的树，结论“可合并”。
  - **已知边界**：新增用例只检查静态标记和辅助函数，删掉拖拽 / 双击 / 键盘事件绑定后测试仍会通过；取消拖拽、缩放、卸载清理没有用例；`prettier --check` 在这个文件和它的测试上有格式差异（合并前是干净的，本 PR 引入）；没有在真实浏览器里验证；与开放中的 #2417（同文件、`buildVmTableGridTemplate` 第三参数含义不同）需要后合入者整合。
- 部署说明：控制面（Node）与前端（`web/`）变更，随镜像发布；零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.010 — 2026-12-01 · Gemini 失败分类收口成单一来源：OAuth 401 不再被永久冷却，可恢复的 403 不再记成永久封禁

- **新增 `src/lib/gemini/error-policy.mjs`，Gemini 的失败分类、熔断判定、重试判定、目录失效、错误范围统一走它（#2408，作者 dofastted，另一个会话施工、我验收）**：
  - **问题**（读 PR 与源码）：`scheduler.mjs` 过去伪造 Anthropic 响应体（`toAnthropicResultForPolicy`）并硬传 `hasRefresh: false` 去借 `classifyUpstreamResult` 分类，结果是：OAuth 401 被标成 `oauth_no_refresh` 并带 `Number.MAX_SAFE_INTEGER` 冷却；本地 worker 忙碌 / 不可用被泛 503 / 529 吞掉；`location_unsupported`、`verification_required`、`SUBSCRIPTION_REQUIRED`、`INSUFFICIENT_TIER` 这类可恢复的 403 被记成 `permanent_ban`。另外 `routes.mjs` 的 `observeGeminiError` 没有观测 429 `gemini_content_rejected`，`publicError` 对普通外部客户端直接暴露 `license_*` 403。
  - **改动**（读自合并后的代码）：`error-policy.mjs` 提供纯函数 `classifyGeminiFailure` 等，直接消费 Gemini 原生字段并经 `attachFailureDecision` 打统一标记；本地 worker 忙碌 / 不可用优先于泛 503 / 529；401 `gemini_oauth_required` 改记 `oauth_refresh_required`（`cooldownUntil: null`，与 Claude 侧一致）；403 只有确认封禁（`gemini_account_suspended`、`ACCOUNT_SUSPENDED`、ToS 停用）才记 `permanent_ban`，其余记 `auth_error`。`scheduler.mjs` 删掉借壳分类与重复集合，429 `retry_restart_resume`、409 `session_retry`、`switchNode` 写回、流静默看门狗、Responses 结束帧补全保持不变。`routes.mjs` 的 `observeGeminiError` 把 429 `gemini_content_rejected` 送进拒答风险记录，`publicError` 对非面板诊断的客户端复用 `sanitizeClientLicenseInvalidError`（`license_*` 403 对外脱敏为 429，真实错误码保留在内部日志）与 `rewriteClient503To429`。
  - **行为影响**：我读了 Rust `health.rs`：`ErrorClass::AuthError` 走节点冷却阶梯，不是永久摘除。所以 401 与可恢复的 403 改成 `auth_error` 后，坏凭据按阶梯冷却，不会被一直选中，也不再被推到 `MAX_SAFE_INTEGER`；确认封禁的账号仍是永久封禁。
  - **验证**（我自己在 Node 22 容器 + 真实 `kin-scheduler` 里跑）：`npm run test:ci` 13 个文件 239/239；`gemini-scheduling-status` 12/12（含新增的 403 成对用例与分类矩阵）；57 个相关测试文件整批 1033 个用例，失败的 9 个文件里 8 个缺 `python3`（本机重跑通过），`schedule-state` 1 例在基线同样失败。7 处独立手破 6 处被拦下。
  - **已知边界**：
    - `routes.mjs` 里第二处 `sanitizeClientLicenseInvalidError`（`syntheticBody` 路径，约 3756 行）**没有任何用例**，去掉后测试仍全绿。
    - 线上 403 的真实构成没有看：地区 / 验证 / 档位类 403 从永久封禁改成冷却阶梯，我读了 Rust 代码但没有跑真实流量，也不知道这类 403 的占比。
    - 与 #2410（Gemini ACP 503 / 529 原因映射）、#2404（多账号错误归类）同样在动错误分类，后合入的需要在合并后的 `dev` 上重验。
    - 没有真实 Gemini 账号、真实 CRAGGemini 载荷与 `ph24`。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。**升级后 Gemini 账号的 401 / 403 处理会变（见上）**；是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.009 — 2026-12-01 · 公开文档对齐 v1.5，并清理确认 0 引用的死导出与孤立文件

- **README 与 12 篇 `docs/*.md` 对齐 v1.5，删除 0 引用的遗留导出与孤立文件（#2405，作者 dofastted，另一个会话施工、我验收）**：
  - **改动**（读自合并后的代码与文档）：
    - 文档：`README.md`、`docs/{API,ARM64,BUILD,DEPLOY,INFERENCE,MACOS_NODE,OAUTH,PANEL_API,PROTOCOL,README,gemini-host,managed-kernel-troubleshooting}.md` 与 `scripts/shot-vm-body.mjs` 的注释，同步到 v1.5 基线：CRAG `5.0.0`、CRAGGemini `0.6.1`、`kin-codex-kernel` `0.4.10`、`crag-debian13` `1.1.0`（这几个版本号我对照 `deploy/payload.json` 核对过一致），修掉失效链接与过期说法。
    - 前端：删除孤立文件 `status-bar-options.tsx`、`use-vm-column-order.ts`、`use-vm-column-order.test.ts`，清理 `crag-catalog.ts`、`detail-section-primitives.tsx`、`usage-windows.tsx`、`vm-table.tsx`、`log-display.ts`、`machine-spec.ts` 里的死导出与 `vm-list-table.test.tsx` 的过期 mock。
    - 后端：清理 `api-openai.mjs`、`egress.mjs`、`shared-egress.mjs`、`docker-container.mjs`、`rust-kernel-supervisor.mjs`、`slot-image.mjs`、`vm-kind.mjs`、`vm-runtime.mjs`、`vm-db-sync.mjs`、`oauth-contract.mjs`（`OFFICIAL_CLI_HEADERS`）里的死导出。
  - **没有改**：任何运行逻辑、接口、协议、`deploy/payload.json`。作者刻意保留了仍被引用的几处（`billing-strip.tsx`、`deadCmp`、`oauth-contract.mjs` 其余常量、`migrateRemoteServiceContainers`）。
  - **验证**（我在合入最新 `dev` 的树上自己做）：从 diff 里取出被删的 37 个 `export` 名字，在 `src`、`web/src`、`scripts`、`test`、`docs`、`deploy` 里做全词搜索，0 个仍被引用，被删文件路径名也 0 命中；全量 `src/`、`scripts/` 的 `node --check` 通过；13 篇改动 `.md` 的相对链接 0 个失效；`npm run test:ci` 13 个文件 239/239；引用被改模块的 64 个后端测试文件，其中 3 个文件（`egress`、`kernel-switch-recovery`、`oauth-binary`）在本机失败，**在基线 `origin/dev` 上结果完全相同**（WSL 环境问题），其余通过；`web test:ci` 100/100，23 个相关前端测试文件 333/333，`tsc -b`、`vite build`、`prettier`、`eslint`（0 错误）通过。
  - **已知边界**：
    - **文档里写死的版本号会过期**：`README.md` 的 Release 徽章与“对照 1.5.006”、`docs/PROTOCOL.md` 的 `VERSION=1.5.006`、`docs/managed-kernel-troubleshooting.md` 的 `v1.5.006+`、`docs/DEPLOY.md` / `docs/BUILD.md` 示例里的 `v1.5.006`；当前版本已不是 1.5.006。合并前徽章停在 v1.4.071，所以这是改善，不是回退，我没有改作者的文字。
    - 引用扫描只覆盖明文名字，不覆盖运行期动态拼出来的引用；文档里除版本号外的功能描述没有逐句核对；没有启动真实控制面走一遍被删代码相关的路径；没有 `ph24`。
- 部署说明：文档与死代码清理，行为不变；零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.008 — 2026-12-01 · 面板 VM 列表：首列可拖拽调宽并完整显示，Gemini 行显示邮箱 / 出口地区 / 遥测，行详情加原生电脑画像

- **VM 列表首列去掉 16 字符硬截断并支持调宽；Gemini 行重做首列与第 5 列；行展开详情新增“原生电脑画像与遥测”（#2393，作者 dofastted，另一个会话施工、我验收）**：
  - **改动**（读自合并后的 `web/src/features/vm/` 四个文件；纯前端）：
    - `vm-list-table.tsx`：表头与行改用共享 `grid` + 行级 `subgrid`，首列默认轨道 `minmax(240px,max-content)`，不再按 16 字符截断。首列表头右侧新增调宽手柄（`role="separator"`，可聚焦）：指针拖拽（200–960px）、方向键左右 ±16px、双击或 `Home` 恢复自动宽度；自定义宽度存 `localStorage` 键 `kin.vm.first-col-width`，工具栏出现“还原首列宽度”，并与勾选列开关时的 `sticky` 左偏移保持对齐。
    - Gemini 行首列：常显完整谷歌邮箱（与 `vm.name` 相同时去重）、精简档位标、出口地区短标（含实测 / 兜底 / 指定来源提示）、代理标与 Clearcut 遥测三态微标（`effective_telemetry_enabled` 为 `undefined` 时不显示，不伪装成“关”），去掉 `CRAGAnti` 与 `宿主机 · 无凭证 · local`；第 5 列在纯 Gemini 列表里由 `Fable 不适用` 换成 `模型 · 遥测`，混合列表保留 Fable / 模型。
    - `vm-row-detail.tsx`：Gemini 行展开后新增“原生电脑画像与遥测”区块（平台与指纹版本、主机名、MAC、`installation_id` 与设备指纹短码、出口 IP 与地理信息、遥测生效状态与覆写模式、账号身份核对，OAuth client id 脱敏、不输出 token）。
    - `gemini-slot.ts`：邮箱补充兜底 `computer_profile.account.principal_email`。
  - **没有改**：后端接口、数据库、调度器、`CHANGELOG`。
  - **验证**（我在合入最新 `dev` 的树上自己跑；本机 `pnpm` 不可用，直接调 `web/node_modules/.bin`）：`web test:ci` 9 个文件 100/100；22 个引用 VM 表格模块的前端测试文件 255/255；`tsc -b` 无错误；`vite build` 退出码 0；`prettier --check` 通过；`eslint` 0 错误、7 个既有风格的 `react-refresh/only-export-components` 警告。我独立做了 6 处手破，5 处被拦下（宽度上下限钳制、`Home` 恢复、方向键、遥测 `undefined` 不当成“关”）。
  - **已知边界**：
    - **`localStorage` 键名没有被测试钉住**：把 `kin.vm.first-col-width` 改成别的字符串，28 个用例仍全绿（测试引用的是导出常量）。这个键是已保存宽度的兼容契约，以后改名要同步迁移。
    - Gemini 首列显示的是**未脱敏的完整谷歌邮箱**（仅管理面板；PR 明确这样设计），是否合适由你们决定。
    - 没有在真实浏览器里手工联调：拖拽手感、`zoom`、暗色与窄屏下的 subgrid 对齐都没有人工看过，也没有截图；没有 `ph24`。
    - 外部 PR #2391（同样改 `vm-list-table.tsx` 的列宽拖拽，`base=main`）尚未合入，与本改动有重叠，需要作者基于 `dev` 重新对齐。
- 部署说明：仅前端（`web/`）变更，随控制面镜像一起发布；零后端、数据库迁移、依赖变更、`deploy/payload.json` 变更与密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.007 — 2026-12-01 · Gemini 原生 Responses 流：空的结束帧用已转发的正文补齐，客户端不再把回复清成空串

- **`response.content_part.done` / `response.output_item.done` 带空文本时，用网关已转发的文字补齐（#2400，Refs #2392；作者 dofastted，我实现；署名 @25373025863）**：
  - **问题**（报告者在 v1.4.317 + CRAGGemini 0.5.8 上遇到，并用 v1.5.003 / v1.5.004 的官方源码离线回放；我在 `origin/dev` 上用用例复现）：Gemini 原生 Responses 直通流里，上游先发了 `response.output_text.delta` 正文，随后的 `response.content_part.done` 没有 `part`、`response.output_item.done` 的 `item.content` 是 `[]`，完整正文只在 `response.completed.response.output` 里。网关原样转发；DSH 使用的 pi-ai 在 `output_item.done` 用 `item.content` 覆盖已累计的文字，最终回复变成空串，而 HTTP 200、工具调用、`final_state` 都正常，丢正文没有任何信号。
  - **改动**（读自合并后的 `src/lib/gemini/scheduler.mjs`）：`openai-responses` 分支按 `(output_index, content_index)` 记录实际转发出去的可见文字（取本地裁剪之后的 delta，`output_text.done` 的非空文本则以它为准）。`content_part.done` 缺 `part`、或 `part` 是文本类型但文字为空、且该位置已有转发文字时，补成 `{type:'output_text', text, annotations:[]}`；`output_item.done` 的 message 在对应位置缺失或文字为空时，用该 `output_index` 自己的文字补齐 `content`。
  - **没有改**：上游给了非空文字的 done 帧一律原样转发（不被流式拼出的文字覆盖，有用例）；没有已转发文字的位置不伪造；工具 / 拒绝 / 思考 / 错误 / incomplete 终态原语义不变；不插入缺失的 `response.output_text.done`；不为断流伪造 `response.completed`；`response.completed` 的处理不变；本地输出上限的裁剪不受影响（补进去的是裁剪后实际发出的文字，有用例）。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`：`gemini-native-tool-contract` 155/155（新增 5 个用例，并入既有文件）；`npm run test:ci` 13 个文件 239/239；48 个相关测试文件整批 703 个用例，失败的 9 个文件里 `bench-20k` 在 `dev` 基线同样失败，另 8 个缺 `python3`（本机重跑通过）。换回合并前源码后 5 个新用例里 3 个变红；六处手破（两处补全各自关掉、记录未裁剪文字、去掉按 `output_index` 隔离、两处覆盖上游非空文字）各被拦下。
  - **已知边界**：
    - 我没有核对 CRAGGemini 载荷本身是否会生成这种畸形帧（报告者也没有在 0.5.11 上验证）；这个改动是网关侧的兜底，不改变载荷。
    - 非流式 Responses 路径不在这次改动里；`refusal` 等非文本 part 的 done 帧不改写，这一条没有专门用例。
    - 没有真实 pi-ai / DSH 回放（报告者已做并在 issue 里贴了结果），没有真机 Gemini 推理验证，没有 `ph24`。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.006 — 2026-12-01 · 默认钉选 CRAGGemini 0.6.1；会话准入 / Key 并发失败在错误日志里归为平台侧

这一版包含两个合并：#2396 在我动手验收之前已由另一个会话合入 `dev`（所以这一版是 2 合 1，没能拆成一个功能一个 release），我是合入后做的独立核对。

- **默认钉选 CRAGGemini `0.6.1`（`payload-2026.12.01-gemini-0.6.1`）（#2396，作者 dofastted，另一个会话合入；我合入后核对）**：
  - **改动**（读自合并后的 `deploy/payload.json`）：`geminiDefaultLinuxAmd64` 从 `payload-2026.12.01-gemini-0.6.0` 换成 `payload-2026.12.01-gemini-0.6.1` 的 5 个资产，零密钥轮换（`crag-license-public.pem` 的 sha256 仍是 `f6e3ef3a…930a`）。PR 描述称 0.6.1 带上了内核仓 `#32` 的 ACP 首字延迟与并发优化；我没有核对内核源码，这是 PR 的说法。只改 `deploy/payload.json` 一个文件的 7 行。
  - **验证**（我在合入后的 `dev` 上做）：用 GitHub API 取该 release（prerelease、非草稿）的 5 个资产，大小与 `digest` 同 `deploy/payload.json` 逐项对账，5/5 相等；真实摘要检查 `fetch-default-gemini.py` 输出 `Verified Gemini payload 0.6.1`；手破：把 `craggemini` 的 sha256 首字节改一位，同一检查报 `SHA-256 does not match the pin` 并以退出码 1 失败，还原后通过。Node 22 容器 + 真实 `kin-scheduler`：`npm run test:ci` 13 个文件 239/239。
  - **已知边界**：
    - **运行环境证据（每种一行）**：`ph24`（Arch Linux，bwrap 沙箱，生产）——没有 0.6.1 运行证据；其它 Debian / Ubuntu 宿主——只有 PR 里在 Linux 上对 `--license-capabilities` 与载荷验签的记录（`wrap_profiles` 为 `[1, 2]`），我没有重复；ARM64、Docker 槽、KVM、custom-os 客机——没有证据。授权服对 `x-crag-wrap: 2` 的处理同 1.5.005，未核对。
    - 合入时 PR 自带的验收评论发在 head `822b0dd0…`；我在合入后的树上复跑了它列出的测试：`gemini-crag-subscription` + `install-payload` + `panel-kernels` 共 41/41，`fetch-default-gemini-pins.py` 与 `gemini-host-license-align.py` 通过。这些测试都不保护钉选摘要，摘要证据只有上面的对账与真实摘要检查。
    - 回退办法：把 `geminiDefaultLinuxAmd64` 钉回 `payload-2026.12.01-gemini-0.6.0`（旧 release 资产没有被覆写）并重新发版。
- **会话准入失败与 Key 并发 / 额度闸门拒绝，在错误日志里不再被当成上游故障（#2388 / #2397，作者 Niutopia，我接管并并入测试）**：
  - **问题**（读 PR 与源码）：`session_busy` 等本地会话准入失败没有显式分类，消息里带 `timeout`，被显示成“超时 / 上游”；`handleProtocol` 的 OAuth 与 API 后端在 managed key 的 acquire 阶段命中并发上限时，响应里有 `api_key_concurrency_limit`，请求摘要的 `error_code` / `error_message` 却是空的，只剩 HTTP 429，被显示成“限流 / 上游”。
  - **改动**：`error-class.mjs` 显式映射 `session_busy`、`session_in_flight`、`session_queue_full`、`session_queue_timeout`、`session_node_busy` 为 `other`（平台侧）；`respondKeyGateError` 在发送响应之前把归一化后的错误码与消息写进 `logBag`，OAuth、API、Codex 三条路径统一传入日志对象，Key 并发限制沿现有规则归为 `quota / platform`。不改 HTTP 响应、重试头、并发上限、会话排队、调度、计费，真实的上游超时和限流分类不变。
  - **接管**：作者新增了独立测试文件 `key-gate-log.test.mjs`（+250 行）；`code-standards.md` 要求并入同模块已有测试文件，所以我保留作者提交，另加一个提交把它原样并入 `error-class.test.mjs`，测试文件总数保持 556。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`：`error-class.test.mjs` 27/27；`npm run test:ci` 13 个文件 239/239；12 个相关测试文件 284 个用例，2 个失败在 `scheduler-m0-migrations`（`dev` 基线同样失败，与本改动无关）。换回合并前源码后新用例 14 红 + 2 红；我独立做的手破（5 个会话错误码映射各自移除、`error_code` / `error_message` 不写、三条路径各自不传 `logBag`）全部被拦下。
  - **已知边界**：不回填历史缺失的错误码；没有前端面板的截图核对；上游与调度器是桩，没有线上 Key 并发超限的真实请求。
- 部署说明：含 `deploy/payload.json` 变更（仅 `geminiDefaultLinuxAmd64` 一块）；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.005 — 2026-12-01 · 默认钉选 CRAGGemini 0.6.0（授权 v2 兼容桥），并协商 `x-crag-wrap: 2`

- **`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 从 `payload-2026.11.30-gemini-0.5.11` 换成 `payload-2026.12.01-gemini-0.6.0`；vm2api 接受 v2 授权许可，并在本地二进制声明支持时才向授权服发 `x-crag-wrap: 2`（#2385，作者 dofastted，另一个会话施工、我验收）**：
  - **背景**（读 PR 与源码）：CRAGGemini 0.6.0 对齐 CRAG 5.0.0 的授权加固（授权字段 AAD 绑定、旧 v1 过渡桥、零密钥轮换）。上游内核 PR 为 `dofastted/antigravity-cli-proxy#31`；`crag-license-public.pem` 的 sha256 仍是 `f6e3ef3a…930a`，没有轮换。
  - **改动**（读自合并后的代码）：`deploy/payload.json` 钉选 `payload-2026.12.01-gemini-0.6.0` 的 5 个资产；`verifyCragGeminiSlotPermit` 接受 `permit.version` 为 1 或 2，其它值仍拒绝；新增 `probeCragGeminiCapabilities`（执行 `craggemini --license-capabilities`，5 秒超时，失败、超时、输出不是 JSON 对象都回落为 `null`）与 `supportsCragGeminiWrapV2`（要求 `product === 'craggemini'` 且 `wrap_profiles` 含 `2`）；`bindEnvironment`（含 `reissue` 重试）只在探测通过时给 `POST /v1/host-subscriptions/bind` 加 `x-crag-wrap: 2`，旧 `0.5.x` 二进制不发，行为不变；新增错误码 `license_format_superseded`，对齐订阅可自愈集合、直连错误码集合、面板 403 文案、`gemini-host.py` 的 `superseded` stderr 分类与 `gemini_host_native.py`。
  - **没有改**：`scheduler.mjs`、Rust / 前端、`deploy/payload.json` 里非 Gemini 的条目、Claude 一侧的 `crag-license.mjs`（它仍只认 version 1，和这次无关）。
  - **验证**：钉选值与 `payload-2026.12.01-gemini-0.6.0`（prerelease）的 5 个资产大小与 `digest` 我用 GitHub API 逐项对账，5/5 相等；真实摘要检查 `fetch-default-gemini.py` 在合并后的树上输出 `Verified Gemini payload 0.6.0`。Node 22 容器 + 真实 `kin-scheduler`：`npm run test:ci` 13 个文件 239/239，`gemini-crag-subscription` 17/17，45 个相关测试文件整批 623 个用例，15 个失败全部落在缺 `python3` 的 8 个文件（本机重跑通过）；17 个 Gemini Python 测试文件 17/17，`test_native_cli.py` 7/7。我独立做了 8 处手破，6 处被拦下。
  - **已知边界**：
    - 手破里有 **2 处没有被任何测试拦下**：`direct-client.mjs` 里的 `'license_format_superseded'` 集合项，和 `routes.mjs` 的 `license_format_superseded: [403, …]` 映射。去掉后测试仍全绿，影响的是直连路径与面板 403 文案的一致性。
    - **运行环境证据（每种一行）**：`ph24`（Arch Linux，bwrap 沙箱，生产）——没有 0.6.0 运行证据；其它 Debian / Ubuntu 宿主——只在 WSL Debian 上实测过 `--license-capabilities` 与载荷验证，没有跑完整席位绑定；ARM64——未验证；Docker 槽 / KVM / custom-os 客机——没有证据。
    - **授权服兼容未核对**：0.6.0 二进制会向授权服发 `x-crag-wrap: 2`。生产的 `crag-auth` 是否已处理这个头（以及不认时是忽略还是拒绝）我没有核对；PR 自己写明“服务端授权服升级与生产滚动发布独立解耦”。授权服不认这个头而拒绝时，新装与重新绑定会失败，回退办法是把 `geminiDefaultLinuxAmd64` 钉回 `payload-2026.11.30-gemini-0.5.11` 并重新发版（旧 release 资产没有被覆写）。
    - 默认钉选一翻，新装和默认升级都会拉 0.6.0；这是维护者的决定，不是遗漏。
- 部署说明：含 `deploy/payload.json` 变更（仅 `geminiDefaultLinuxAmd64` 一块）；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.004 — 2026-12-01 · Codex：`stood_in` 溢出的会话补建粘性账本，并给存量主槽绑定续期

- **Codex `stood_in` 溢出路径：没有有效主槽绑定时补建 `sticky_sessions`，已有主槽绑定时限频续期（#2377，作者 Gooda-git，外部贡献者；我验收）**：
  - **问题**（读 PR 与源码，真实 Codex 槽位我没有复现）：多优先级 OpenAI / Codex 池里，高优先级槽位满载溢出时，Rust 调度器把绑定标成 `stood_in` 并持续续期 `scheduler_sticky_bindings`；而 `handle-codex.mjs` 在 `activeStoodIn` 为真时一律不写 `sticky_sessions`，`StickyRouter.resolve()` 又只读不续期。结果有两种：会话首轮就 `stood_in`，或长会话跨过 24h 后 `sticky_sessions` 先过期，之后每一轮 `resolve()` 都是 `null`，出站 `session_id` / `prompt_cache_key` 每轮重铸，上游缓存只能命中公共前缀；另外 `StickyRepo.get()` 不过滤过期行，同槽 `bind()` 又没有传 `replaceSession`，过期行里的旧 `session_id` 会被复用。
  - **改动**（读自合并后的 `src/lib/protocol/handle-codex.mjs`）：请求开始时记录各粘性键是否已有有效绑定（`hadLiveHomeAtStart`）。没有有效绑定时（首次 `stood_in` 溢出，或原记录已过期）按当前槽位与新出站会话建账，并显式 `replaceSession` 覆盖过期行；同一次请求内首跳失败后换槽，账本会更新到最终成功的槽位。请求开始时已有有效主槽绑定时，保持原主槽 `vm_id` / `session_id` / `generation` 不被覆盖（跨槽仍走 `codex-borrow` 稳定派生），并在 TTL 已消耗到 `min(60s, ttl / 2)` 时原地续期。
  - **没有改**：协议、配置、数据库迁移、`StickyRouter` 本身、Rust 调度器。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`，在合入最新 `dev` 的树上：`npm run test:ci` 13 个文件 239/239；63 个引用 `handle-codex` / `sticky-router` 的测试文件整批 1305 个用例、1298 通过，失败的 4 个文件都与本改动无关（`scoped-intercept-session` 与 `issue-1776-active-usage-reconcile` 在 `dev` 基线同样失败，`routing-runtime-load` 与 `routing-redaction-budget` 只在 `--network none` 容器里失败）。新增 4 个用例（首次 `stood_in` 建账并跨轮复用出站会话、过期行被替换不复活旧会话、跨日 `stood_in` 原主槽限频续期、首跳失败后账本落到成功槽位）并入既有的 `handle-codex.test.mjs`；换回合并前的 `handle-codex.mjs` 后 4 个全部变红；我独立做的 6 处手破里 4 处被拦下。
  - **已知边界**：
    - 手破里有 **2 处没有被拦下**：续期去掉节流（每轮都写一次 `sticky_sessions`）仍全绿，所以“最多每 `min(60s, ttl / 2)` 续期一次”这个性能性质没有用例证明；另一处续期时改 `replaceSession` / `allowMove` 是等价变更，不算缺口。
    - 续期时读的是 `StickyRouter._l1`（私有缓存）里的 `expires_at`，因为 `resolve()` 的返回值不带它；现在 `resolve()` 成功返回时 `_l1` 里一定有该项，不会漏续，但这是对私有字段的耦合，以后改缓存结构时要一起改。
    - PG + Redis 后端下（`resolve()` 在 PG 模式 L1 未命中时返回 `null`，走 `resolveAsync`）`hadLiveHomeAtStart` 可能把“其实已有绑定”当成“没有”而重新建账，我没有构造这个场景。
    - 没有真实 Codex 槽位、没有真实 Rust `stood_in` 溢出、没有上游缓存命中率数据，没有 `ph24`。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.003 — 2026-12-01 · Gemini 直通流：思考帧的提交宽限由 15s 收紧到 250ms，并补真实冲刷定时器

- **`consumePassthroughStreamResponse` 的 `THINKING_COMMIT_GRACE_MS` 默认从 `15_000` 改为 `250`，并增加真实 `setTimeout` 冲刷定时器（#2382；作者 dofastted，另一个会话施工、我验收）**：
  - **问题**（读 PR 与源码，我没有真机 TTFT 数据）：CRAGGemini 自身已有预提交的思考缓冲，Node 这边再叠一层 15s 宽限，形成第二次首字冻结；而且旧实现只在收到**下一条**思考帧时才比较 `ts - firstThinkingAt`，没有定时器，上游发出一条思考帧后沉默，已缓冲的帧一直不提交。
  - **改动**（读自合并后的 `src/lib/gemini/scheduler.mjs`）：默认宽限 `250ms`；`armThinkingFlushTimer` 用真实 `setTimeout`（不 `unref`），宽限满后按原顺序冲刷缓冲帧并提交，在提交、流错误、终态帧、客户端中止、流退出时清除；新增环境变量 `KIN_GEMINI_THINKING_COMMIT_GRACE_MS`（`0` 即时提交，上限 `60000`，非法值回落默认 `250`）和 `createGeminiScheduler({ thinkingCommitGraceMs })` 注入点；显式负值仍表示关闭“思考提前提交”。
  - **行为取舍（请注意）**：只要上游思考超过 250ms，思考帧就会先提交给客户端。提交之后才出现的“未声明 / 不允许的工具调用”（`gemini_inference_invalid_output`）、瞬时 SSE 错误、空 STOP，都不能再静默换号（调度策略对已提交的流是 `stop`，原因 `downstream_committed_or_incomplete`）。15s 宽限当初（#2121）就是为这类预提交切号加的；PR 里“仍保持未提交”只在 250ms 窗口内成立。这是首字延迟换预提交切号覆盖面，没有线上数据衡量哪边更值。**要恢复旧行为：设置 `KIN_GEMINI_THINKING_COMMIT_GRACE_MS=15000`。**
  - **没有改**：旧的非直通路径 `src/lib/gemini/routes.mjs` 里的 `15_000` 常量、`subscription.mjs`、`scripts/gemini-host.py`、`deploy/payload.json`、Rust `scheduler/`、前端。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`，在合入最新 `dev` 的树上：`gemini-native-tool-contract` 150/150（新增 8 个真实时钟用例：4 协议默认 250ms 定时冲刷、预提交错误 / 空终态取消定时器并切号、正文 / 中止 / 传输错误清理、环境变量覆盖，并用 `async_hooks` 断言没有定时器泄漏、都保持 `ref`）；`npm run test:ci` 13 个文件 239/239；37 个引用 Gemini 调度器的测试文件整批 583 个用例，6 个失败都落在 4 个缺 `python3` 的文件（容器无 python，本机重跑通过）。我独立做了 5 处手破：默认值改回 15_000、不 arm 定时器各让 5 个用例变红，忽略环境变量让 1 个变红。
  - **已知边界**：
    - 手破里有 **2 处没有被拦下**：`finally` 里的 `clearThinkingFlushTimer()`，以及定时器回调里的 `committed / streamError / sawFinish / aborted` 守卫。其它路径本来就清定时器，这两处是重复的兜底，没有独立用例证明必要。
    - 没有真实 `craggemini` / `agy` 进程，没有真机 TTFT 数据，没有 `ph24`；未验证 ARM64。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。**升级后 Gemini 思考类请求的提交时机会变（见上）**；是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.002 — 2026-12-01 · API 渠道：客户端读到终态事件就断开时，不再报错丢请求日志行

- **API 渠道（`runApiInference`）流式请求：客户端或中继在读到终态事件时断开，处理函数不再抛 `aborted`，`usage_logs` 保留这条已完成请求的一行（#2381，Refs #2370；作者 dofastted，我实现——Codex 的沙箱不能监听本地 socket，复现不了）**：
  - **问题**（用真实 HTTP 服务、真实 socket 的用例复现；报告者现场我没有复现）：Claude Messages 与 OpenAI Responses 两种上游的流，客户端读到终态事件（`message_stop` / `response.completed`）就断开时，上游响应随之被销毁，读流抛出的 `aborted` / `ECONNRESET` 一路冒出 `handleProtocol`（修复前用例里 `thrown` 为 `['aborted']`）；另一方面日志行只在响应的 `finish` 事件上落盘，响应已 close 而没有 `finish` 时，这条已完成、已计费的请求在 `usage_logs` 里没有行。
  - **改动**（读自合并后的代码）：(1) `src/lib/pool/api-protocol.mjs` 新增 `readLinesUntilAbort`：只有 `signal.aborted` 且错误是 `AbortError` / `ECONNRESET` / `ABORT_ERR` / `ERR_STREAM_PREMATURE_CLOSE` 时才吞掉读流错误，Claude 与 Responses 两个读流点都改用它，其余读错误照旧抛出；(2) `src/lib/protocol/handle-protocol.mjs`：`onResponseFinishOnce` 返回它的一次性包装函数并登记为 `logCtx._persistLogOnGone`，`handleProtocol` 的 `finally` 里，处理函数正常返回且 `res.destroyed || res.closed` 时调用它落盘；包装函数只触发一次，正常 `finish` 与这里不会重复写行。
  - **没有改**：计费金额与 `bill` 判定、状态码 / 错误码、重试与冷却判定、`FailoverRunner`（Claude 池那条路径在 1.5.001 已修）。终态前真正断开的流（`ok:true`、`terminalState:'incomplete'`）仍记 `incomplete`、保持原有计费口径，只保证它不被重试、不丢行、不被记成 `verified`。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`，`api-channel-routing` 45/45（新增 6 个用例，Claude Messages 与 OpenAI Responses 各 3 个：读完整个响应、读到终态事件就断开、终态前被切断；断言 `usage_logs` 恰好一行，终态后断开为 `200 / verified` 且 token 与上游一致，上游只被请求 1 次）；`npm run test:ci` 13 个文件 239/239；74 个关联测试文件整批 1488 个用例、1474 通过，4 个失败文件都与本改动无关（`pg-log-writer` 与 `scoped-intercept-session` 在 `origin/dev` 基线同样失败；`gemini-host` 在容器里缺 `python3`、本机通过；`bench-20k` 换成 HEAD 版源码后同样失败）。用 HEAD 版源码跑新用例，6 个里 4 个变红；手破“去掉落盘调用”与“不再吞 abort 读错误”各让 4 个变红。
  - **已知边界**：
    - **`res.destroyed` 先于 `close` 事件的竞态没有被用例拦下**：把条件 `res.destroyed || res.closed` 改成只看 `res.closed`，测试仍全绿，我保留了 `destroyed`，但没有确定性用例覆盖它。
    - 真实计费库的扣款次数与金额没有核对（这次不改计费）；上游是真实 unix-socket SSE 桩，不是真实 Claude / OpenAI 中继；没有 `ph24`。
    - Responses 经 `handleCodexProtocol` 委派的 Codex 槽位路径与这里不是同一入口，没有覆盖。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.001 — 2026-12-01 · Claude 池：上游已确认完整终态后，客户端晚到的断开不再把请求改记成取消

- **`FailoverRunner` 拿到结果后，只在“结果没有确认完整终态”时才因 abort 记 499（#2374，Refs #2369；作者 dofastted，Codex 施工、我复核并退回过一次）**：
  - **问题**（读源码并用用例复现，报告者现场我没有复现）：`src/lib/pool/failover-runner.mjs` 在 `await` 拿到本次尝试的结果后，只要此刻 `signal.aborted` 就把请求和 attempt 记成 `499 / cancelled`，不看结果本身是否已经是完整终态。客户端（例如读到 `message_stop` 就关流的中继）在上游已经成功结束的同一时刻断开，这次请求就被记成取消，已观察到的 usage 和 `200 / verified` 都丢了。
  - **改动**（读自合并后的代码）：新增 `shouldCancelAttempt(result, signal)`：结果自带 `clientCancelled` / `terminalState: 'cancelled'` 仍是取消；`signal.aborted` 时，只有结果 `ok !== false` 且 `isCompleteAssistantMessage(result)`（沿用现成的完整助手消息判定）才忽略这次晚到的 abort，保留 `200 / verified`、usage，租约按 `ok` 释放、结算一次。唯一改动点是结果回收处那一行判断。
  - **没有改**：没有确认终态的 abort 仍是 499；`ok:false` 的结果、上游已观察到的拒绝（例如 400）不被改写；异常路径（`isAbortErr`）的取消语义、选号阶段的 `selection_cancelled`、其它 runner、计费金额逻辑。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`，`failover-runner` 117/117（新增 9 个用例：3 个“晚到 abort 仍保持 200 / verified”，6 个对照保持原行为）；`npm run test:ci` 13 个文件 233/233；37 个引用相关函数的测试文件整批 863/865，2 个失败在 `origin/dev` 基线同样失败（`routing-runtime-load` 的一例只在 `--network none` 容器里失败，`scoped-intercept-session` 的 `Claude scoped intercept reaches upstream` 是 `dev` 上已有的红用例、不在 `test:ci`）。撤掉源码补丁后 3 个用例变红，四处手破各被拦下。
  - **已知边界**：
    - **只修 Claude 池（`FailoverRunner`）这条路径**。走 API 渠道（`runApiInference`）的请求是另一条路径，不在这个版本里，由 #2370 单独处理。
    - 验证只到 runner 边界（注入的 `callAttempt` 模拟“流已提交、收尾时 signal 已 abort”）：断言 attempt 记录、租约 commit / release、`markSuccess` 各一次；没有真实 HTTP 连接、没有真实 Claude，也没有跑到计费库核对扣款次数与金额。
    - 报告者在他自己的下游分支上遇到的问题，没有在他的环境验证。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.5.000 — 2026-12-01 · 默认钉选 CRAG 5.0.0（授权字段 AAD 绑定与兼容桥），版本号进入 1.5 线

- **版本号**：按你的指示，从含 CRAG 5.0.0 与 CRAGGemini 0.5 的版本起，vm2api 版本号进入 `1.5.x`，补丁位三位补零（`1.5.000`、`1.5.001`…；仓库历史上本来就有 `v1.4.005` 这类补零 tag）。我核对过：`release.yml` 只校验 tag 等于 `VERSION`；`install.sh` 的 tag 正则 `^v[0-9]+\.[0-9]+\.[0-9]+$` 和按 `sort -k2,2n -k3,3n` 取最新 tag 都认 `1.5.000`；面板与前端的版本比较用 `Number.parseInt(x, 10)`，`1.5.000` 大于 `1.4.329`、`1.5.001` 大于 `1.5.000`。CRAGGemini 0.5.11 已在 1.4.326 钉选。
- **钉选 CRAG v5.0.0，并发布对应的 payload release `payload-2026.12.01-crag-5.0.0`（#2371，作者 dofastted）**：
  - **背景**：内核 5.0.0 已构建好，也已经在 `ph24` 的 KVM 槽上线（据内核仓指引），但 GitHub 上没有对应的 payload release，新装和面板“从 Release 装”仍拉 4.0.5。
  - **5.0.0 是什么**（据内核仓 `docs/CRAG-5.0.0-GUIDE.md`，我没有审内核源码）：4.0.5 业务线 + 授权字段 AAD 绑定与兼容桥（`Claims::version`：1 = legacy AAD，2 = bound AAD；`crag-auth` 默认签 legacy，存量授权不设失效日，不需要用户重兑）+ crate 级定向 VMP + fat LTO；`kernel_generation=5`；密钥零轮换（issuer `9dbb4bc2…b902`、payload `835451e2…333a` 与 4.0.5 相同）。
  - **改动**（读自合并后的代码）：`deploy/payload.json` 的 `crag_release` 改为 `payload-2026.12.01-crag-5.0.0`，并更新 5 条会变的记录（`crag-v2` 加载器、`crag-v2.payload.enc`、`manifest.json`、`unpack-note.md`、`crag-v2-licensed-amd64.tar.gz`）的资产名 / 大小 / sha256；`CRAG_PINNED_RELEASES` 新增 5.0.0 为推荐条目，4.0.5 改标“历史·建议改用 5.0.0”。claude 2.1.321、LICENSE、公钥、`kernel.json.example`、`LICENSES.txt`、`kin-kernel-crag` 与 4.0.5 逐字节相同。新增一条测试：加载器 / 加密载荷 / manifest 三个带版本号的资产名必须和 `crag_release` 的版本一致（原有测试只比对 tag、tarball、manifest 摘要，漏改一个资产名拦不住）。
  - **payload release**：`payload-2026.12.01-crag-5.0.0` 是 prerelease、`--latest=false`，12 个资产，和 4.0.5 同一组合；先建草稿，12 个资产在 GitHub 上的大小 / 状态 / sha256 与本地逐个相等才公开。**没有覆写任何已发布的 payload 资产**，4.0.5 及更早的 release 原样保留。
  - **验证**：同一份归档解包后 `crag-v2 --version` = `5.0.0-native-v4`，GLIBC 最高 2.34，`manifest.sha256` 8 项逐项相符，`verifyCragV2Tree ok:true`，换错 payload / issuer 密钥 id 被拒；按 `fetch-payload.mjs` 默认路径同样的公开下载 URL，`payload.json` 里 11 条 CRAG 记录逐个下载，大小与 sha256 11/11 相符；Node 22 容器加真实 `kin-scheduler`，`npm run test:ci` 13 个文件 233/233，`kernel-catalog` 48/48；八处手破（大小 / 摘要各改一位、`crag_release` 退回、资产名漏改、4.0.5 仍标“推荐”等）各被测试拦下。
  - **运行环境证据（每种一行）**：KVM 客机（`ph24`，`crag-debian13`）——据内核仓指引与你的说明，7/7 个 KVM 槽经 `restart_crag` 热重载到 5.0.0 且健康，**我没有登录核对**；Docker 槽——没有运行证据；custom-os 客机——没有运行证据；新装 / 面板安装 / `install.sh upgrade` 拉包路径——只验证了公开下载，没有真正跑安装流程。
  - **已知边界**：
    - **默认升级会把活跃 CRAG 槽同步到 5.0.0**：`install.sh` 的 `SYNC_WRAP` 默认为 1（见 LESSONS 里 4.0.0 那次的记录）。在没有 Docker / custom-os 运行证据的环境，升级前请先用金丝雀槽确认。
    - **授权兼容边界**：vm2api 的 `crag-license.mjs` 只认授权 `version 1`（旧 AAD）。`crag-auth` 默认签 legacy，所以现在兼容；**在 vm2api 支持 version 2 之前，不要把 `crag-auth` 的 `CRAG_WRAP_DEFAULT` 切成 `bound`，也不要让客户端带 `x-crag-wrap: 2` 去换新授权**，否则 vm2api 会拒绝这些授权（`CRAGL1` / `CRAGS1`）。内核仓指引称“`CRAGS1` 席位签发固定 bound”，但源码里固定 Bound 的入口只在测试里，HTTP 入口按 `x-crag-wrap` 选档，我没有用真实 `crag-auth` 实例核对，未证实。
    - 载荷的实际解密与授权激活需要 vault 里的密钥，我没有碰；依据是摘要链、`verifyCragV2Tree` 和你的 `ph24` 验证。
    - 内核仓里的 5.0.0 源码 release（`v5.0.0`）仍未打。
- 部署说明：含 `deploy/payload.json` 变更（仅 `crag_release` 与 5 条 CRAG 记录）；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署；升级时的 `SYNC_WRAP` 影响见上。

## 1.4.329 — 2026-12-01 · Gemini 换号失败后，attempt 记录写入真实结局并打日志

- **`switchNode` 失败且请求随即失败退出时，把结局写回那条 attempt 记录，并打一条结构化日志（#2366，Refs #2289；作者 dofastted，Codex 施工、我评审并退回过一次）**：
  - **问题**（读源码得出，报告者现场我没有复现）：`src/lib/gemini/scheduler.mjs` 在调用 `switchNode` 之前就把本次尝试写成 `action=failover`、`terminal_state=failed_retryable`（并且没有传 `errorCode` / `errorDetails`）。如果随后的换号请求失败（非终态 `SchedulerApiError`），而同账号短重试又被禁止（本地工具契约失败，例如 `undeclared_tool_call`，就是这种），代码会原样重抛原来的 502，不写日志，也不更新记录——记录于是停在“打算换号、结果没有第 2 次”，也就是 #2289 报告者看到的“`attempt_count=1`、`failover`、`failed_retryable`、没有 #2”。
  - **改动**（读自合并后的代码）：在 `switchNode` 失败且不会再有第 2 次尝试的各个出口（非终态错误、终态 422 / 403 / `poison_abort` / `pool_forbidden`、配额耗尽、调度器不可用、其它异常，以及同账号重试后重新 acquire 失败的各出口）抛出前，带全量原字段再 `complete` 一次：`action=stop`、`terminal_state=failed`、`error_code=scheduler_switch_failed`（出口上已有更具体的 code 时用它），`error_details_json` 经现有 `sanitizeErrorDetailsForLog` 白名单带 `source=scheduler_switch`、`upstream_code`、`reason=switch_error_status_<N>` 和去掉 URL 后截断的 `root_cause`；同时打一条 `gemini-scheduler-switch-failed` 日志（`request_id`、`attempt_no`、`node_key`、`account_id`、switch 错误码与状态，不含错误文案和代理 URL）。**客户端取消不算换号失败**（`signal` 已中止、`AbortError`、`ABORT_ERR`）：不写回、不打日志。
  - **没有改**：返回给客户端的错误码 / 状态 / 文案（本地工具契约失败仍是 502 `upstream_empty_stream`）；`canSwitchToOther` / `canSameAccountTransient` 的判定、重试预算、冷却、健康惩罚、尝试次数；`request-attempts-repo.mjs` 与 `pg-log-writer.mjs` 的 SQL、sanitizer 白名单；成功换号或同账号重试成功进入第 2 次尝试的路径（首条记录仍是 `failover` / `failed_retryable`）。
  - **验证**：Node 22 容器 + 真实 `kin-scheduler`，`npm run test:ci` 13 个文件 233/233，`gemini-native-tool-contract` 整个文件 142/142（新增 18 个用例，用真实内存 SQLite 仓储断言落盘的行）；28 个关联测试文件里无 `python3` 的 4 个文件在本机重跑 64/64。真实 PostgreSQL 18.7 上用探针验证了第二次写入在同批次和跨批次都会覆盖 `action` / `terminal_state` / `error_code` / `error_details_json` 并保留首次写入的字段，没有 PG 21000。撤掉源码补丁后 14 个用例变红，七处手破各被拦下。
  - **已知边界**：
    - **只补可观测性**：这个版本不改任何重试行为，也不声称解决了报告者的 502；报告者现场一直没能复现，我不知道他那三条是不是走了这条路径。已经写成 `failover` 的历史记录不会被回写。
    - 换号失败频繁时，每次出口会多打一行 `console.error`，没有估算量级，也没有限流。
    - 面板对 `action=stop` 加 `scheduler_switch_failed` 的显示我没有看截图；`src` / `web` / `test` / `docs` 里没有发现依赖“这类记录 `action` 恒为 `failover`”的消费者。
    - PG 探针是一次性的，不是入库测试（PG 用例需要外置 PG）。同一 PG 下 `pg-log-writer.test.mjs` 里有 1 个既有失败 `PG migrations 011 and 012 …`（断言最后一个迁移是 012，现在是 013；`origin/dev` 基线同样失败，不需要 PG 也会红，来自 `292743b1f`），与本版无关，后续单独修。
    - 没有用真实 CRAGGemini 载荷或 `ph24` 验证。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.328 — 2026-12-01 · Gemini 流在响应头之后长时间无字节时由 Node 取消，停滞的流不再无限占住会话门禁

- **Gemini SSE 读流循环增加 Node 侧“静默”看门狗（#2361，Refs #2288；作者 dofastted，Codex 施工、我复核）**：
  - **问题**：直连客户端的 `timeoutMs` 计时器在收到 200 + `text/event-stream` 响应头时就被清掉，`scheduler.mjs` 里两个读流循环（`consumePassthroughStreamResponse`、`consumeStreamResponse`）也没有任何 Node 侧计时；池策略 `first_byte_timeout_ms` / `idle_timeout_ms` 只作为 `gatewayPolicy` 下传给载荷，Node 自己不执行。载荷或桥在发完响应头后停滞（连接不关、不再出字节）时，Node 会一直等下去，而 Rust 同会话门禁的租约由 `scheduler-client.mjs` 每 30s 续租，门禁因此被一直占住，同会话的后续请求各等 `session_queue_timeout_ms`（默认 60s）后返回 429 `session_queue_timeout`。这是 #2288 里“一条 934 秒的工具调用占住门禁”的一个可证实的缺口；**那条请求是不是停滞流、是不是就因为这个缺口，我没有证实**。
  - **改动**（读自合并后的 `src/lib/gemini/scheduler.mjs`）：两个读流循环各接一个 `createStreamSilenceWatchdog`：收到任何 chunk（包括 `: keepalive` 注释帧）就重置；响应头之后、首个 chunk 之前用 `max(first_byte_timeout_ms, idle_timeout_ms)`，之后用 `idle_timeout_ms`，再加 `STREAM_SILENCE_GRACE_MS = 15s` 宽限，让载荷自己上报的超时（带正确的错误映射）总是先触发。触发时 `response.destroy(mapStreamFailure({ status: 504, code: 'idle_timeout', … }))`，与载荷上报的 idle 超时同一形态（504 `gemini_inference_timeout`，`upstreamReason=idle_timeout`），重试 / 换号 / 健康惩罚沿用既有分支，租约经既有 `finally` 路径释放。**只限制静默，不限制总时长**：持续有数据的长流不会被截断。宽限期可经 `createGeminiScheduler({ streamSilenceGraceMs })` 注入（测试用）。
  - **没有改**：Rust 调度器、租约续租、`session_gate` 语义（同会话严格串行是调度器的架构不变量）、`direct-client.mjs`、正常结束 / 客户端中止 / 提前停止路径。
  - **验证**：Node 22.23.5 容器 + 真实 `kin-scheduler`，`npm run test:ci` 13 个文件 233/233；合并最新 `dev` 后 8 个相关测试文件 301/301；21 个关联测试文件里无 `python3` 的 4 个文件在本机重跑 64/64。新增 16 个用例（并入既有测试文件，`native=false/true` 各 8 个，全部用真实定时器）：停滞被取消且响应被销毁、租约只释放一次；每 80ms 一帧、总长超过 3 个 idle 窗口的长流完整结束；只有注释帧的长流不被取消；首字节前用 `max(first_byte, idle)`；仅响应头的静默被界定；载荷自己上报的超时先触发且错误不变；客户端中止与提前停止时定时器被清除，且所有定时器保持 ref。撤掉源码补丁后“停滞”“仅响应头静默”4 个用例变红，其余 12 个本来就绿，所以两侧都有覆盖；六处手破（活动不重置、首字节不计入、`clear` 不清定时器、状态改 502、不销毁响应、宽限不计入）各被拦下。
  - **已知边界**：
    - **行为变化**：载荷在响应头之后合法地静默超过 `idle_timeout_ms + 15s`（默认约 195s，池配置范围 100–600000ms）时，升级后会被 Node 以 504 `gemini_inference_timeout` 切断。CRAGGemini 0.5.x 自己是否强制 idle、思考期间是否发心跳，仓库里没有证据，我没有在真实载荷上验证；如果有载荷依赖更长的静默，需要调大池的 `idle_timeout_ms`。
    - 这只补了“停滞流”的兜底：门禁本身仍没有总时长上限，续租也不检查推理进展；一条一直有字节的长请求仍可长时间占住门禁。
    - **#2288 的主因（多个终端用户共用一个 key、首条消息相同被派生成同一个会话，再被同会话严格串行排队）没有改**，会话派生与门禁超时策略是调度器的架构取舍，仍在 issue 里由维护者决定；客户端带 `prompt_cache_key` / `conversation_id` 等显式会话标识可以规避。
    - 没有用真实 CRAGGemini 载荷或 `ph24` 验证。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.327 — 2026-12-01 · Gemini「未声明函数调用」的 502 错误里带上上游返回的函数名

- **`undeclared_tool_call` 的错误信息追加 `rawName` / `cleanName`，有历史映射时再带 `wireName`（#2360，Refs #2289；作者 dofastted，Codex 施工、我复核并退回过一次）**：
  - **问题**（来自 #2289 报告者 liu-collab 的现场，我没有复现）：上游返回本次请求没有声明的函数调用时，错误信息是固定的 `Upstream returned an undeclared function call.`，看不出是“上游凭空生成了一个函数调用”，还是“名字变体没匹配上”（大小写、`mcp__` 前缀、`gemini_ns:` 命名空间）。报告者明确同意带完整工具名。
  - **改动**（读自合并后的代码，`src/lib/protocol/gemini-convert.mjs`）：message 变成 `Upstream returned an undeclared function call. rawName="…", cleanName="…"`，仅当该名字在历史映射里存在时追加 `, wireName="…"`。名字先去掉控制字符、格式字符和行 / 段分隔符，再按 JSON 转义；名字本身超过 120 个字符时截成 119 个字符加 `…`。原始名保存在模块私有的 `WeakMap` 里（键是 decoder 产生的事件对象），不给公共事件加字段；拿不到时回退到清洗后的名字。我用真实 HTTP 链路核对过：stream 与非 stream 的响应体里 `error.message` 都带这些名字，请求日志的 `error_message` 也带。
  - **没有改**：状态码 502、`code`、`reason=undeclared_tool_call`、`localError`；`scheduler.mjs` 里按 `upstreamReason` 做的熔断 / 重试 / 健康惩罚分类；“首个未声明调用只发一次错误、之后的事件被忽略”的原流程（所以一个响应里有多个未声明调用时只报第一个）；`tool_choice=none` 的 `disallowed_tool_call` 路径。
  - **验证**：Node 22 容器加真实 `kin-scheduler`，`npm run test:ci` 13 个文件 233/233；27 个关联测试文件整批跑，其中 6 个文件共 12 个用例失败，全是容器环境（无 `python3`、只读挂载），这 6 个文件在有 `python3` 的本机重跑 73/73。新增 6 个用例（并入既有测试文件）；撤掉源码补丁后 4 个变红；六处手破（不清洗、不截断、`wireName` 总是追加、改掉 `reason`、`rawName` 漏进公共事件、首错后事件不再被忽略）各被拦下。
  - **已知边界**：
    - **只补了可观测性，没有修任何行为**。报告者在 1.4.308 上一直没能再复现，所以这个版本不解决他遇到的 502，只是下次出现时能看到名字。
    - 响应体里的 `message` 变长，并且会带上上游返回的名字（可能是模型自己编的）；已做清洗和长度限制，但依赖 `message` 全文匹配的客户端要留意。
    - 没有用真实 CRAGGemini 载荷或 `ph24` 验证；容器里缺 `python3` 的 6 个文件靠本机 Node 24 补跑，没有在 Node 22 加 `python3` 的组合下跑。
    - **#2289 里“`failed_retryable` 却没有第二次尝试”不在这个版本**：我读代码发现 `action=failover` 在换号之前就写进了记录，换号失败且同账号重试被禁止时会原样重抛 502、不写日志；下一步单独补这条路径的可观测性，不改重试行为。
- 部署说明：仅控制面（Node）源码与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.326 — 2026-12-01 · 指纹重置不再破坏 CRAGM1 许可绑定，`installation_id` 写 36 字节，并钉选 CRAGGemini 0.5.11

- **`fingerprint/reset` 保留顶层 `machine-id`，`installation_id` 不再带换行，钉选 `payload-2026.11.30-gemini-0.5.11`（#2353，作者 dofastted）**：
  - **问题**（作者在 `ph24` 上做 `fingerprint/reset` 端到端验证时捕获，我没有复现）：（1）`scripts/gemini-host.py` 的 `_persist_computer_files()` 在重置指纹时除了写 `computer/system/etc/machine-id`，还覆写了顶层 `env_dir/machine-id`；外层 `bwrap`（运行 `craggemini` 主进程）又把 `computer/system/etc/machine-id` 挂到 `/etc/machine-id`，两者一起让 CRAGM1 许可绑定漂移，报 `license_binding_mismatch`；（2）`_write_agy_installation_ids()` 在 UUID 后多写了 `\n`（37 字节），按作者描述 AGY 1.5.20 会丢弃它并重写随机 UUID。
  - **改动**（读自合并后的代码）：`_persist_computer_files()` 只写 `computer/system/etc/machine-id`，不再碰顶层 `env_dir/machine-id`；`Agy.start()` 外层 `bwrap` 的 `/etc/machine-id` 只挂 `ensure_env_machine_id(env)`，`/etc/timezone`、`/etc/localtime`、`--hostname`、`/etc/kin-dmi`、`/etc/kin-hardware`、`/etc/kin-computer` 等电脑特征挂载保留；`_write_agy_installation_ids()` 改为写严格 36 字节、无换行的 ASCII UUID。`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 从 `0.5.10` 钉到 `payload-2026.11.30-gemini-0.5.11`（5 项资产，零密钥轮换）。
  - **验证**：钉选的 5 项资产与 release 的 size、sha256 逐字节相等，release 没有多余资产（prerelease），`crag-license-public.pem` 与 0.5.10 相同；合并最新 `dev` 后 7 个 Python 测试脚本、5 个 Node 测试文件通过，Node 22 容器里 `install-payload`、`kernel-catalog`、`gemini-crag-subscription` 通过；3 处手破（加回换行、又覆写顶层 `machine-id`、外层 bwrap 又挂 per-computer `machine-id`）各被测试拦下；我直接对真实函数核对：`origin/dev` 写 37 字节带换行，本次写 36 字节无换行；我复跑了上一轮对 #2330 的符号链接攻击探针，所有路径仍以 `ELOOP` 拒绝，哨兵目录无写入，说明这次改动没有削弱那里的防护。
  - **已知边界**：
    - **这个修复只是「停止再覆写」，没有任何自愈或迁移**：已经被旧版本（v1.4.320 起的 `fingerprint/reset`）覆写过顶层 `env_dir/machine-id` 的账号不会被改回来，那些账号的 CRAGM1 许可绑定是否已经漂移、怎么恢复，我没有验证，需要维护者在 `ph24` 上核对。
    - 同样，已经按旧写法落盘的 37 字节 `installation_id` 不会被改写，要等下一次写入才会变成 36 字节。
    - 我没有用真实 CRAGGemini 0.5.11 载荷启动；Docker 槽、KVM 客机、custom-os 客机上的运行证据都没有，`ph24` 上的记录来自作者。是否所有 AGY 版本都要求 36 字节无换行，我没有验证（只按作者描述）。
- 部署说明：含 `deploy/payload.json` 变更（仅 `geminiDefaultLinuxAmd64` 一处）；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。**`install.sh` 的 `SYNC_WRAP` 只影响 CRAG（Anthropic）内核，不是 Gemini 载荷；Gemini 新钉选是否会在普通升级里自动生效我没有验证**（需要 `prepare-gemini` 之类的步骤，具体以维护者的部署流程为准）。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.325 — 2026-12-01 · Gemini 原生直通：流没有终态证据时不再记成功，改为 502 `gemini_inference_invalid_output`

- **Gemini 流在成功结算前验证终态，裸 EOF 与畸形尾帧不再被当成成功（#2325，作者 DNAlec）**：
  - **问题**（作者描述）：Gemini 原生直通收到文本或工具块后直接 EOF 时，可能仍返回成功并记录 `verified`；要求必须调用工具的请求则可能把同一次截断误归为本地工具契约失败；Anthropic、Chat、Responses 的畸形尾帧也可能被静默忽略。**我在 `origin/dev` 上用真实调度器 + 路由 + `usage_logs` 夹具复现了前一半**：「文本后直接 EOF」与「`functionCall` 后直接 EOF」被记成成功（`error_code=null`）。
  - **改动**（读自合并后的代码与 `docs/PROTOCOL.md` 新增的「Gemini 流终态验证」一节）：
    - `src/lib/gemini/scheduler.mjs`：新增 `assertStreamCompleted`，在工具必需检查、会话续接保存和成功结算之前验证终态；缺失完成证据则返回 `502 gemini_inference_invalid_output`（`upstreamReason=incomplete_stream`），已经向客户端提交的流发送协议错误帧、不重放请求。完成证据按协议区分：Anthropic 的 stop reason + `message_stop`、Chat 的 finish reason + `[DONE]`、Responses 的匹配终态事件或状态、Gemini 的 `finishReason`，或 worker 的完成元数据，或实际触发的本地停止。
    - header 与多个 `kin_provider_result` body 记录合并后，明确的未完成 / 无可见输出标记不会被后来的成功记录覆盖；正常的长度截断、过滤与本地停止序列保留各自协议语义。
    - 拒绝畸形 JSON、非对象载荷与截断的 provider 结果，错误事件携带空数据或 `[DONE]` 也会被拒绝；`usage` 按帧顺序更新稀疏字段，不会被清零或回滚到旧快照。
    - `src/lib/gemini/responses-output.mjs`（新增）：按输出项身份合并 Responses 的 added / delta / done，保留在途正文、工具参数与原始 ID。
  - **验证**：伤害扫描无命中；合并最新 `dev` 后 `gemini-native-tool-contract` 103、`gemini-responses-output` 8、`gemini-convert` 28、`gemini-foundation` 50、`gemini-quota-runtime-integration` 12、`gemini-request-log` 15、`gemini-host` 46 全部通过，编译 `kin-scheduler` 后 `npm run test:ci` 13/13；Node 22 容器里 `gemini-native-tool-contract` 带调度器后 103/103。**手破 4 处**（完成断言整体失效、provider 报不完整仍放行、不再把协议矛盾当失败、必需工具判定还原成旧的「文本即成功」）分别有 20、4、2、2 个用例失败，全部被拦下。
  - **已知边界与风险**：
    - **兼容性变化**：此前被当作成功的缺终态 / 畸形流，现在会明确失败；完整 JSON 终态仅缺最后一个 SSE 分隔符仍可解析。
    - **最大的未验证点**：这个改动成立的前提是真实上游的**成功**响应总会带终态证据（`finishReason`、`message_stop`、完成元数据之一）。仓库里没有真实的 Gemini / CRAGGemini 响应样本，`verify-craggemini-sessions.mjs` 回放的是请求侧样本，所以我无法证明所有正常的真实流都带终态；如果存在不带终态的成功流，升级后会被误判成 502 `gemini_inference_invalid_output`。**建议部署后先观察这个错误码的比例**。
    - 作者的合成复现不用于断言某条历史生产请求的根因；没有调用真实模型，没有在 `ph24`、ARM64 上验证。
- 部署说明：仅控制面（Node）源码与协议文档变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.324 — 2026-12-01 · 面板区分 Google AI Ultra 的 20x 与 5x 档位

- **Gemini 账号展示 Google tier id，Ultra 20x 与 5x 不再同名（#2352，接管并取代 #2348；作者 panjinhe，#2352 在其提交之上加了 1 个测试提交）**：
  - **问题**：Google 对两档 Ultra 都报 `Google AI Ultra`，宿主只存 `paidTier.name`，所以面板里 20x 与 5x 账号看起来一模一样（槽位列表、槽位详情、账号身份、池成员、Gemini 环境页）。`loadCodeAssist` 其实用 `paidTier.id` 区分了两档：`g1-ultra-tier` 与 `g1-ultra-lite-tier`。
  - **改动**（均读自合并后的代码）：
    - `scripts/gemini_host_account.py`：新增 `tier_id()`，只接受 `[a-z0-9][a-z0-9._-]{0,63}` 的整串匹配，存为 `account.plan_id`；优先取 `paidTier`，没有时回落到 `currentTier`；`plan` 字段不变。
    - `src/lib/gemini/routes.mjs`：账号视图用同一个格式限制透传 `plan_id`。
    - `web/src/lib/gemini-plan.ts`：新增 `geminiPlanLabel`，`g1-ultra-tier` 显示为「Google AI Ultra 20x」，`g1-ultra-lite-tier` 显示为「Google AI Ultra 5x」，其它 id 仍显示原 `plan`；替换了原先 5 处直接读 `account.plan` 的位置。
    - 作者说明调度与计费不读 `plan_id`，存的 `plan` 字段也没动。
  - **我加的测试提交**：作者只断言了一个正常 id（`g1-pro-tier`）。我对 `tier_id()` 手破——去掉格式校验、去掉 `currentTier` 回落——原有测试仍全部通过。现在新增表驱动用例（20x / 5x / 64 位边界通过；65 位、大写、末尾换行、内嵌换行加头注入、含空格、HTML、空串、非字符串、非 dict、None 全部拒绝），并给既有用例补了 `currentTier` 回落的断言；4 处手破全部被拦下。
  - **验证**：伤害扫描无命中；合并最新 `dev` 后 Python 与 Node 后端测试、前端 22 个相关用例与 `pnpm test:ci` 100 例、`tsc -b` 通过；Node 22 容器里 `gemini-routes-import-proxy`、`gemini-panel-vm-align` 通过。
  - **已知边界**：**已有账号要等下一次账号刷新才会拿到 `plan_id`**（作者说明），在那之前仍显示原来的「Google AI Ultra」；路由侧 `routes.mjs` 里同款的 `PLAN_ID` 正则没有测试守着（把它放宽成任意字符串后测试仍通过，视图函数未导出，没补）；作者在生产机上用两个真实 Ultra 账号验证了 `plan_id` 分别为 `g1-ultra-tier` 与 `g1-ultra-lite-tier`，那是作者的记录，不是我复现的；前端作者只做了单测与类型检查，我也没有在浏览器里看过面板上 20x / 5x 的实际展示；Google 以后新增 Ultra 档位 id 时会回落显示原 `plan`，需要在 `PLAN_SUFFIX` 里加一行。
- 部署说明：含后端（Python 宿主脚本与 Node 路由）与前端变更；零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。`scripts/gemini_host_account.py` 属于 Gemini 宿主（`vm2api-gemini.service`），**宿主要加载到新版脚本后才会开始写入 `plan_id`；升级时是否会自动重启宿主我没有验证**（`install.sh` 里有重启 `vm2api-gemini.service` 的步骤，但我没有读出它在普通升级里是否总会执行）；前端随控制面升级生效。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.323 — 2026-12-01 · custom-erofs KVM 槽位的许可证同步去掉热路径上的重复同步，并对 `license_invalid` 做一次退避重试

- **KVM 许可证同步去重、刷新即推送、`license_invalid` 重试与对外脱敏（#2349，接管并取代 #2343；作者 dofastted，#2349 在其提交之上加了 2 个提交）**：
  - **问题**（作者描述，我没有在真实 custom-erofs KVM 槽位上复现）：custom-erofs KVM 槽位每次推理都触发 `admitCragInference` → `publishLocalKvmCragLicense` → `kin-slot-agent`，因为没有摘要缓存和同内容跳过，每次都写 `sync-pending` 并重写 guest tmpfs 里的授权文件，高并发下 `crag-v2` 撞上竞态就偶发 `403 license_invalid`；面板 `status()` 与后台 `refreshExpired()` 写盘新权益后不会主动推给在线槽位；`license_invalid` 出现后没有重新核验与退避重试，原始报错直接透传给终端用户。
  - **改动**（均读自合并后的代码）：
    - `src/lib/vm/kvm-crag-subscription.mjs`：按 `(projectRoot, vm.id, container_id, started_at, mode)` 缓存已发布的摘要，并用 `rootGen` / `slotGen` 代际失效；命中缓存直接本地验签放行，不做 `docker inspect`、不发 RPC、不写 `sync-pending`；冷启动时用 `kin-slot-agent` 返回的只读 SHA-256 摘要跳过无变更重写；`docker/kin-kvm/guest/kin-slot-agent` 对内容一致的文件保留原 inode。
    - `src/lib/vm/crag-subscription.mjs`：`syncOnlineBindings` 在 `status()`、`refreshExpired()`、`exclusive()` 收尾把更新推给在线本地 KVM、远端 KVM 与远端集群槽位；新增 `resyncSlotBinding` 供槽位遇 `license_invalid` 时按需核验并强制重推。
    - `kernel-router.mjs`、`user-count-tokens.mjs`、`handle-agent-sessions.mjs`：在响应未提交给客户端时遇到 `license_invalid`，本地 `console.warn`（前缀 `[crag-license]`）、触发 `resyncCragLicense`、等待默认 5 秒（可用 `routing.inference.license_invalid_retry_delay_ms` 调整，限制在 0 到 30000 毫秒）后**重试一次**；一个请求内只重试一次（共享状态），客户端断开会立即取消等待。
    - **对外脱敏**：对非诊断用户（包括 `strictPassthrough` 与 SSE 错误帧），所有 `license_invalid` 统一改成 HTTP 429 `overloaded_error`、`Retry-After` 至少 5 秒、文案为「负载过高稍后重试」；管理员面板诊断仍保留真实的 403 与明细。
  - **我加的两个提交**：（1）`kernel-router.test.mjs` 新增「流已开始后遇到 `license_invalid` 不重试、不 resync」用例——重试的 4 个守卫里，`committed` 这一条手破后原有 108 个用例仍全部通过，会让客户端收到两段拼接的回答；（2）**修复 #2343 引入的 CI 失败**：`sleepWithAbort()` 对退避定时器做了 `unref`，在没有其它活动句柄的进程里 `await` 永不返回，`user-count-tokens` 的重试用例在 CI（Node 22）里被 `cancelledByParent` 取消。已去掉 `unref` 并新增回归用例。
  - **验证**：合并最新 `dev` 后 `kin-slot-agent` Python 单测 11/11；`crag-subscription-license`、`crag-subscription`、`errors-map`、`kernel-router`、`kvm-crag-subscription-agent`、`rust-kernel-health`、`upstream-error-policy`、`user-count-tokens` 全部通过；编译 `kin-scheduler` 后 `npm run test:ci` 13/13；CI 在新 head 上通过。**CI 与生产是 Node 22，本地是 Node 24，所以 `unref` 问题在本地没有复现**；我用 `node:22-bookworm-slim` 容器复现了与 CI 逐字相同的取消，并验证去掉 `unref` 后通过。
  - **已知边界与设计取舍**：
    - **没有在 `ph24` 或真实 custom-erofs KVM 槽位上验证**，也不知道高并发下 `403 license_invalid` 的竞态是否真的因这些改动消失，需要部署后观察线上 `license_invalid` 与 `sync-pending` 指标。
    - **真实过期或无效的许可证也会被对外显示成 429「负载过高」**：这个脱敏对竞态合适，但对持续性的许可证问题，终端用户和客户端的自动重试只会一直看到「过载」，要靠面板诊断与本地 `[crag-license]` 日志才能发现。
    - `clusterDeliveryUnconfirmed` 守卫没有用例（单元夹具造不出集群 go-worker 响应）。
    - `kernel-router.test.mjs` 在 Node 22 容器里有 1 个与本改动无关的失败（`kernel.json rename keeps the control-plane gid while adopting the slot uid`，容器内 root 加只读挂载的属主差异，加回或去掉 `unref` 都是同一条），我没有在非 root 环境复核。
- 部署说明：含 `docker/kin-kvm/guest/kin-slot-agent` 的改动。**该 agent 随 `docker/kin-kvm` 镜像放在客机的 `/usr/local/sbin/kin-slot-agent`，由 `kin-guest-init` 启动；控制面升级不会改动已运行客机里的那一份，客机端的新行为（对内容一致的文件保留原 inode、返回只读摘要）要等客机用新镜像重新启动后才会出现，具体需要怎么操作我没有验证**；控制面其余部分（Node）随控制面升级生效，旧 agent 配新控制面时的行为我也没有验证。零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。是否部署到 `ph24` 由维护者决定，本发布不部署。

## 1.4.322 — 2026-12-01 · 默认 CRAG 内核钉选到 4.0.5，并用测试锁住钉选一致性

- **CRAG 默认钉选 4.0.4 → `payload-2026.11.30-crag-4.0.5`，并新增钉选一致性用例（#2345，接管并取代 #2337；作者 dofastted，#2345 在其提交之上加了 1 个测试提交）**：
  - **问题**（作者描述，内核在闭源仓 `dofastted/crag#52`，我没有读内核源码也没有复现）：4.0.4 的 Mode B 零注入出站，`system[0]` 的 billing header 末尾缺少 `prompt_version=…`，且没有对齐 `cli/human` 入口，第三方提示词走零注入时上游返回 400（`Third-party apps now draw from your extra usage`）。
  - **改动**：`deploy/payload.json` 的 `crag_release` 与 11 个 CRAG 资产（`crag-v2`、`crag-v2.payload.enc`、`manifest.json`、`unpack-note.md`、`crag-v2-licensed-amd64.tar.gz` 等）钉到 4.0.5；`src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES` 新增 4.0.5 为推荐项，4.0.4 标为历史。零密钥轮换。
  - **钉选核对（我做的）**：`payload.json` 的 11 项资产与 release `payload-2026.11.30-crag-4.0.5` 的 size、sha256 逐字节相等（release 共 12 个资产，另 1 个是 `SHA256SUMS`，未钉选，该 release 是 prerelease）；目录条目的 tarball size / sha256、manifest sha256 与 release 资产也相等。
  - **新增的测试**：原先对钉选写错没有任何拦截——我手破目录里的 sha256 改一位、size 改 1 字节、`payload.json` 的 `crag_release` 退回 4.0.4，`install-payload` 与 `kernel-catalog` 共 50 个用例全部仍然通过，错误只会在运维于生产拉取内核时才暴露。现在 `kernel-catalog.test.mjs` 有 1 个用例断言 `payload.json` 与目录的 tag、tarball size/sha256、manifest sha256 一致，且「推荐且非历史」的条目只有当前钉选的一个；5 处手破全部被拦下。为此 `CRAG_PINNED_RELEASES` 加了 `export`，内容没改。
  - **验证**：合并最新 `dev` 后 `install-payload` 4/4、`kernel-catalog` 47/47、编译 `kin-scheduler` 后 `npm run test:ci` 13/13。
  - **已知边界**：作者记录的真实使用（控制面 `kernels/pull`、`crag-update` 升级单槽零注入 VM 至 `4.0.5-native-v4`、一次实盘第三方请求返回 HTTP 200）不是我复现的，也没有写明槽位是 Docker 还是 KVM。**逐环境运行证据：Docker 槽无、KVM 客机（`crag-debian13`）无法确认、custom-os 客机无、ARM64 无**；4.0.4 → 4.0.5 的改动按作者描述只涉及 Mode B 请求体里的 billing header 文本，不涉及挂载 / 可执行目录等运行条件，但这是读描述，不是我验证的。没有下载 release 资产，没有跑 `fetch-payload.mjs --check` 与 `verifyCragV2Tree`。
- 部署说明：含 `deploy/payload.json`（CRAG 钉选）与 `src/lib/admin/kernel-catalog.mjs` 变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。**行为变化：`install.sh` 的 `SYNC_WRAP` 默认为 1，默认升级会把活跃 CRAG 槽同步到钉选版本，即升级后默认槽位会被带到 4.0.5**；不想自动同步的按既有开关关闭。是否在 `ph24` 先金丝雀再全量由维护者决定，本发布不部署。

## 1.4.321 — 2026-12-01 · 修复下载 agy 后缓存权限过宽，导致再次执行 `prepare-gemini` 被自己的缓存校验拒绝

- **新下载的 agy 缓存改为 0700（#2336，作者 DNAlec，修复 v1.4.319 引入的回归）**：
  - **问题**：v1.4.319（#2328 / #2333）把 agy 改为从官方清单下载后，`scripts/fetch-default-gemini.py` 的 `fetch_latest_agy()` 把缓存里的 agy 设成 `0o755`，而下一次 `prepare()` 的 `check_cached()` 要求缓存文件无组 / 其他人权限（`st_mode & 0o077`）。结果是第一次准备成功，之后重跑 `prepare-gemini` 会失败，报 `must be owned by the installer user and have no group/other access`。**我在 `origin/dev`（v1.4.320）上用真实 `prepare()` 复现**：首次 prepare 后缓存 agy 为 `0o755`，第二次 prepare 失败并给出上述错误。
  - **修复**：缓存里的 agy 改为 `0o700`。最终安装出来的 agy 仍然是可执行的 `0o755`：载荷安装按清单给 agy 指定 `0o755`（`src/lib/gemini/payload.mjs`），`deploy/install.sh` 的 `--agy-only` 路径也有 `chmod 755`。
  - **验证**：合并最新 `dev` 后 `fetch-default-gemini-pins.py`（含新增的离线回归）、`gemini-agy-patch.py`、`gemini-maintenance-remote.py` 全部通过；Node `gemini-maintenance` 7/7、`gemini-crag-subscription` 15/15、`gemini-host` 46/46；编译 `kin-scheduler` 后 `npm run test:ci` 13/13。手破：把 `0o700` 改回 `0o755` 复现原错误；把 `check_cached` 的权限判定放宽则被新用例拦下。
  - **已知边界**：**不会自动修复已经存在的旧缓存**。在 v1.4.319 / v1.4.320 下已经缓存出 `0o755` agy 的机器，再次执行 `prepare-gemini` 仍会命中旧缓存并失败，需要手动移走（或删除）该缓存目录后重试；缓存目录位置以 `prepare-gemini` 报错信息里的路径为准。未在 `ph24`、ARM64 上验证，没有下载真实归档。
- 部署说明：仅 Python 脚本与测试变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。

## 1.4.320 — 2026-12-01 · Gemini 账号统一「虚拟电脑」身份、遥测开关，并钉选 CRAGGemini 0.5.10

- **统一账号计算机身份、遥测三态与 CRAGGemini 0.5.10 钉选（#2330，作者 dofastted）**：
  - **改动**（均读自合并后的代码）：
    - 新增 `src/lib/identity/unified-identity.mjs`：按账号稳定派生并持久化 `computer_profile`（默认 `platform: "windows"`，代理没有地理信息时回落到内置的美国地区列表）；策略 2A（`syncUnifiedIdentityNetwork`）换代理 IP 时只更新 `egress` 与 `device.{timezone,locale,posix_locale}`，其余 `device.*`（hostname、machine_id 等）与 `installation_id` 保持不变；`sanitizeComputerProfileForApi` 是严格白名单视图，不展开原对象。
    - 新增 `POST /api/panel/gemini/environments/:id/fingerprint/reset`（递增 `fingerprint_rev` 重置身份）与 `GET/PATCH/PUT /api/panel/gemini/config`（全局遥测开关）；这些接口走面板统一的 `authorizePanelRoute`，非管理员白名单里没有 Gemini 面板路径，所以只对管理员开放。
    - 遥测解析优先级：单账号显式值 > 全局配置 > 默认开启。**默认开启遥测**，可全局或按账号关闭；全局开关变更会把未显式覆写的账号同步到宿主。
    - `scripts/gemini-host.py`、`scripts/gemini_host_account.py`：按 `account_identity_env_v1` 能力门控下发 6 个身份字段（`timezone`、`locale`、`request_ip_address`、`computer_profile_path`、`computer_system_dir`、`enable_telemetry`），对旧载荷自动剥离；新增面板 UI（`gemini-identity-section.tsx`、全局遥测控件）。
    - `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 从 `payload-2026.11.30-gemini-0.5.8` 钉到 `payload-2026.11.30-gemini-0.5.10`（5 项资产，零密钥轮换）。
  - **安全修复**：Cursor Security 评审对首个提交报告了 HIGH：以 root 运行的宿主身份写入器（`_write_agy_installation_ids`、`_copy_computer_tree_for_uid`）跟随符号链接，沙箱内进程可把 `.gemini`、`computer` 等可写目录换成指向宿主路径的符号链接，再触发指纹重置 / 身份同步 / 分片重新准备，让 root 往沙箱外写文件、改权限。修复提交 `5d46b6736` 改为逐级 `O_NOFOLLOW` 打开目录并只对已验证的 fd 操作。**我用真实符号链接独立复现并对照**：修复前的版本在 `home`、`.gemini`、`.gemini/antigravity-cli`、`computer`、`computer/system` 被换成指向宿主哨兵目录的符号链接时确实往哨兵里写入文件，修复后全部以 `ELOOP` 拒绝，哨兵无任何写入或权限变化。
  - **验证**：`deploy/payload.json` 的 5 项资产与 release `payload-2026.11.30-gemini-0.5.10` 的 size / sha256 逐字节相等（release 无多余资产，为 prerelease）；合并最新 `dev` 后无冲突；后端 Node / Python 自带测试、编译 `kin-scheduler` 后 `npm run test:ci` 13/13、前端 `pnpm test:ci` 9 文件 100 例与 `tsc -b` 均通过；对策略 2A 保留指纹（2 处）与脱敏视图（1 处）手破均被测试拦下。
  - **已知边界**：`gemini-host.py` 本次新增约 1500 行，我只读了身份写入、符号链接防护、遥测配置与路由权限，其余没有逐行审；**没有在 `ph24`、ARM64、KVM 客机或真实 CRAGGemini 0.5.10 载荷上验证**，也没有验证真实 Google 上游对默认开启遥测的反应，作者在 PR 正文里写明 `ph24` 灰度在发版后执行；payload 新钉选的 0.5.10 是 prerelease。
- 部署说明：含 `deploy/payload.json` 变更（仅 `geminiDefaultLinuxAmd64` 一处）与前端变更；零数据库迁移、零 Rust / Go 改动、零依赖变更、零密钥轮换。行为变化：**没有显式遥测设置的 Gemini 账号（包括已有账号）在使用 0.5.10 载荷时，`enable_telemetry` 都默认为开启**（`env_effective_telemetry` 对无显式值的账号回落为 `True`），需要关闭的在面板「Gemini 设置」里全局关闭，或对单个账号覆写；我只读了这条回落逻辑，没有在真实载荷上观察遥测是否真的发出。是否部署到 `ph24` 由维护者另行决定，本发布不部署。

## 1.4.319 — 2026-11-30 · CRAGGemini 不再把官方 agy CLI 固定在 1.5.9：载荷校验、拉取与维护脚本按已安装 / 官方最新版本动态绑定

- **agy CLI 版本动态绑定，并补上下载校验的测试（#2328，经 #2333 合入，作者 dofastted；#2333 在其提交之上加了 1 个测试提交）**：
  - **问题**：改前 `src/lib/gemini/payload.mjs`、`scripts/gemini-host.py`、`scripts/fetch-default-gemini.py`、`scripts/gemini-maintenance.py` 把官方 agy CLI 固定在 1.5.9 的已知 SHA-256 上：校验时要求清单里的 agy 摘要属于内置白名单，拉取固定走旧的 1.5.9 归档 URL，补丁要求钉选的原始 / 补丁后哈希，官方 CLI 升级后这套校验与更新判定都对不上。
  - **改动**（均读自合并后的代码）：
    - `payload.mjs`：清单里的 `agy` 条目只要求是 64 位十六进制，校验时不再比对磁盘上 agy 的摘要；`craggemini`、`craggemini.payload.enc`、`libagy_bridge.so`、`crag-license-public.pem` 的校验代码本次没有改动。
    - `fetch-default-gemini.py`：agy 改为从 Google 官方更新清单解析当前最新的 Linux x64 版本，要求 HTTPS、归档 URL 的主机与路径白名单（`storage.googleapis.com`、固定前缀与后缀、无用户信息 / 端口 / query / fragment / `..`）、SHA-512 比对、大小上限，校验失败即删除半成品；新增 `--agy-only` 原地升级；补丁不再要求钉选的原始 / 补丁后哈希。
    - `gemini-host.py`：`installed_agy_sha256()` 返回已安装 agy 的实时 SHA-256（stat 缓存，不是 64 位十六进制时回落到内置值），`verify_agy_sha256: true` 保持开启；新增 `installed_agy_version()`。
    - `gemini-maintenance.py`：`can_update` 与状态改用实际执行 `agy --version` 探测到的版本，探测不到才回落到目录里的 `cli_version`。
    - #2333 补的测试：原先 #2328 自带测试的反例 URL 同时违反多条规则，去掉主机白名单、SHA-512 比对或 `..` 检查后测试仍全部通过；现在新增两个用例，每个 URL 只违反一条规则（host、scheme、username、password、port、query、fragment、prefix、suffix、traversal），并覆盖归档 SHA-512 不匹配时失败关闭且不落盘。
  - **验证**：合并最新 `dev` 后，#2328 列出的 6 个 Python 测试脚本与 6 个 Node 测试文件全部通过，编译 `kin-scheduler` 后 `npm run test:ci` 13/13；对 `fetch-default-gemini.py` 的 11 处手破（上述 10 类 URL 规则加 SHA-512 比对）都被新用例拦下；用 `resolve_latest_agy_manifest` 请求 Google 的真实更新清单，解析出 `1.5.20`，与作者在 PR 正文里写的 `ph24` 热修版本一致，另离线构造 4 个不受信 URL 全部被拒。
  - **已知边界与安全取舍**：
    - 校验的信任根由「固定哈希」变为「Google 更新清单（TLS）+ 清单里的 SHA-512」；运行时 `verify_agy_sha256` 的比对基准变成宿主上报的实时哈希。craggemini 侧具体如何比对属闭源实现，我没有验证。
    - `--reuse-agy` 复用本地 agy 时（`install.sh` 升级会把当前 `${current}/agy` 传进来，两个调用点都没有传 `expected_version`），只检查常规文件、属主、权限（无组 / 其他人写）与大小，**不再比对哈希或版本**。
    - 宿主与维护脚本会对本地 agy 执行 `agy --version`（先检查 ELF 魔数、5 秒超时、清空环境变量）。
    - 没有下载真实归档、没有跑 `--agy-only` 原地升级，没有在 ARM64、`ph24` 或真实 CRAGGemini 载荷上验证；`ph24` 的实机验证是作者在 PR 正文里写的，不是我复现的。
- 部署说明：仅控制面（Node）与 Python 脚本变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。升级时 `install.sh` 会把当前已安装的 agy 作为 `--reuse-agy` 带入新的默认载荷准备，该文件通过属主、权限与大小检查时被复用，否则拉取官方当前最新版，两种情况都不会退回 1.5.9。

## 1.4.318 — 2026-11-30 · Gemini 流末尾的全 0 `usageMetadata` 不再抹掉已经上报的用量

- **后到的全 0 `usageMetadata` 不再覆盖同一条流里已报的 token 计数（#2329，关联 #2323，未关闭该 issue）**：
  - **问题**：`src/lib/protocol/gemini-convert.mjs` 的 `mergeRawUsage()` 对每个非空字段做后写者胜的合并，`0` 也算非空。Gemini 工具轮次若先在某一帧（例如 `functionCall` 帧）报了真实 usage，随后以 `parts: []`、`finishReason: STOP` 的末帧补一个全 0 的 `usageMetadata`，所有计数器都会被覆盖成 0：`usage_logs` 记 0/0，客户端收到的 `usageMetadata` 也是 0。#2323 报告者贴出的末帧形状（空 `parts` + 全 0 usage）与这种末帧一致。
  - **修复**：`usageMetadata` 在同一条流内是累计值，已有正数的计数器不会被后到的 `0` 覆盖；非零值仍按原样后写者胜；只有一帧全 0（此前没有任何值）时结果仍为 0。
  - **验证与已知边界**：`gemini-request-log.test.mjs` 15/15（含 2 个新用例）、引用 `gemini-convert` / `usageMetadata` 的 16 个测试文件逐个运行全部通过、编译 `kin-scheduler` 后 `npm run test:ci` 13/13；去掉守卫与把守卫条件写错这两处手破各被新用例拦下，另一处手破（把守卫改成「任何 0 都跳过」）两个新用例都分辨不出，属已知覆盖缺口。**这次只修了 vm2api 这一侧已证实的覆盖缺陷**：如果 CRAGGemini 载荷对工具轮次从头到尾都只上报 0（#2323 报告者使用 0.5.4），本修复无法补回，需要在闭源仓处理，已登记待确认，等报告者给出逐帧 usage 后再定级。`src/lib/gemini/scheduler.mjs` 里为 Anthropic / OpenAI 形状响应构造 usage 的同类后写者胜逻辑未改，也未做端到端验证。未在 `ph24` 或真实载荷上验证。
- 部署说明：仅控制面（Node）源码变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。行为变化：此前被记成 0 的此类请求，升级后会按已上报的真实用量记账与对外显示。

## 1.4.317 — 2026-11-30 · 原生工具批次校验失败时，报错带上失败的 `tool_use` 块序号与失败项

- **`native_handoff_invalid` 报错不再只说「身份或参数非法」（#2324，关联 #2316，未关闭该 issue）**：
  - **问题**：`src/lib/protocol/native-handoff.mjs` 的 `finish()` 在 `stop_reason=tool_use` 时，只要任一 `tool_use` 块的 `id` / `name` 非法、`input` 不是对象或残留 `_inputJson`，就统一抛 `native_handoff_invalid`，消息固定为 `Native tool batch has invalid identity or arguments`，看不出是哪一块、哪一项没过。#2316 的 4 次失败因此无法定位；加上 attempt 的 `upstream_status=502` 是 `nativeErrorStatus()` 对 V2 本地失败统一映射出的 502，不是上游返回，容易被误读成上游 502。
  - **修复**：保留错误码、原有前缀文案与 502 状态，消息末尾追加 `(tool_use #<序号> of <总数>: <id|name|input_unfinished|input_not_object>)`，只写位置与失败项，不含 `id`、`name`、参数内容。
  - **验证与已知边界**：`native-handoff.test.mjs` 71/71（含 3 个新用例）、10 个关联测试文件共 255/255、编译 `kin-scheduler` 后 `npm run test:ci` 13/13；4 处手破（失败项恒报 `id`、序号恒为 `#0`、消息追加 `block.name`、去掉原有前缀）各被新用例拦下。用真实 `consumeNativeHandoffStream`（V1、V2 两种 provider result）构造 SSE 流确认：工具块中途断流报 `native_handoff_missing`，中途收到上游 error 帧则原样透出上游错误，只有「流完整、`message_stop` 已到、provider 声明完整，但某个 `tool_use` 块非法」才会得到 `native_handoff_invalid`，所以 #2316 里「上游 502 中断导致该报错」的推断与代码不符。**这次改动只让报错可诊断，没有放行任何此前被拒绝的工具批次，也没有改重试 / 换号策略**；#2316 那 4 次的具体根因仍未确认，等报告者在带失败项的新报错下补充。未在 `ph24` 或真实 CRAG 内核上验证新文案。
- 部署说明：仅控制面（Node）源码变更，只改一条错误消息文案；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。依赖该消息「完整等于」旧文案做匹配的外部脚本需要改成按错误码 `native_handoff_invalid` 匹配（仓库内没有这样的匹配）。

## 1.4.316 — 2026-11-30 · 修复 Gemini 调度器对 master API key 误触 `apiKeyStore` 401 拦截，并在面板诊断通道透传脱敏 403 详情与申诉链接（#2320）

- **Gemini master 密钥 `apiKeyStore` 守卫与面板诊断 403 详情透传（#2320）**：
  - **问题**：`src/lib/gemini/scheduler.mjs` 在 `stream()` 入口无条件调用 `apiKeyStore?.acquire?.(apiKeyRecord)`（与 `finally` 中的 `release`）。生产环境传入真实 `apiKeyStore` 后，使用 master API key（含面板 test-chat loopback）时 `apiKeyRecord` 为 `undefined`，`apiKeyStore.acquire(undefined)` 直接返回 `401 invalid_api_key: Invalid credentials`；此外 `src/lib/gemini/routes.mjs` 的 `publicError` 对 `PUBLIC_FIXED_MESSAGE_CODES` 未区分诊断通道，遮蔽了面板诊断所需的真实 403 详情、`upstream_reason` 及安全申诉链接。
  - **修复**：`scheduler.mjs` 改为仅在 `apiKeyRecord` 存在时执行 `apiKeyStore.acquireAsync`/`acquire` 与 `release`（与 `handle-protocol.mjs`、`handle-agent-sessions.mjs` 一致），并在 `known()` / `buildMappedInferFailure()` 中保留 `validationUrl` 与 `appealUrl`；`direct-client.mjs` 分别提取保留 `validationUrl` 与 `appealUrl`；`routes.mjs` 的 `publicError` 新增 `diagnosticDetail`（默认 `false`，仅 `handleGeminiPublic` 在 master 严格诊断钉槽下传入 `panelDiagnostics`），在保持公网非诊断调用仍回固定英文文案且不暴露详情/链接的前提下，向面板诊断回传脱敏 `detail`、`upstream_reason` 及白名单校验后的 `validation_url`/`appeal_url`。
  - **验证与已知边界**：基于 `ph24` 实机部署 `v1.4.312` 后复现的 401 根因定位修复；`test/unit/gemini-host.test.mjs` 注入生产形态 `apiKeyStore` 并验证面板诊断可见脱敏 `TOS_VIOLATION` + `forms.gle` 申诉链接、公网非诊断调用仍屏蔽；Biome（0 问题）、`node --check`、7 个关联单测（165/165）、`verify-craggemini-sessions.mjs`（178/178 样本、14/14 resume/switch、234/234 `gemini-host.py`，0 失败）、2 处手破（移除 `apiKeyRecord` 守卫、关闭 `diagnosticDetail`）均失败并还原通过；GitHub Actions `ci`（run `46420253942`）与 Cursor Approval / Security Agent 全绿；0 新增测试文件。**未验证**：全量 `npm run test:unit`、Web 前端测试（未改动 `web/`）与 ARM64 本地交叉编译。
- 部署说明：仅控制面（Node）源码变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。

## 1.4.315 — 2026-11-30 · Antigravity 请求清洗只剥协议元数据里的 `cache_control`，保留工具 schema、参数与结果里的同名业务属性（#2317，取代 #2297）

- **`cache_control` 清除改为只遍历协议容器，并补上内联工具定义（#2317，作者 DNAlec 的 #2297 加维护者修正）**：
  - **问题**：V2 canonicalizer（`src/lib/gemini/prompt-normalizer.mjs` 的 `stripCacheControlDeep`）原先对整个请求体递归删除所有 `cache_control`，会误删工具 schema 里的同名业务属性（例如 CDN 配置工具的 `cache_control` 字符串属性）以及历史工具调用的参数值，且 `required` 里仍保留该字段，schema 与参数因此不一致。
  - **修复**：改为只遍历协议元数据容器（请求、消息、内容块、工具定义、文档来源），仍删除这些位置上的缓存标记；JSON Schema、工具参数、工具结果、结构化输出 schema 一律视为调用方数据，原样保留；保持 copy-on-write 与幂等。
  - **维护者在合并前补的一处**：作者的容器表漏了 Anthropic 内联工具新增块 `tool_addition.tool = { type: 'tool_definition', definition }` 里的 `definition`，导致其上的协议标记没被剥（同一输入，旧实现剥 2 处、新版剥 0 处，Anthropic 透传不改写请求体，标记会原样发到上游；Codex 机器人在 #2297 上提的 P2 是同一点）。现在容器表 `tool` 项加了 `definition`，其 `input_schema` 仍保持不透明。
  - **行为变化**：对带 `cache_control` 同名业务属性的工具，清洗后不再丢失该属性；缓存标记的清除范围缩小到协议容器，**如果有客户端把缓存标记放在这些容器之外的位置**，它们现在不会被清除（此前会被递归删掉），未列入容器表的内联形状是否还有，我没有穷举验证。
  - **验证与已知边界**：在 `v1.4.314` 的 `dev` 上合入后：`npm run test:ci` 231/231，`convert-stream` 24/24（作者 23 例加维护者 1 例），引用 `prompt-normalizer` 的 4 个后端测试文件 71/71；对容器表的两处手破（去掉 `definition`、让 `input_schema` 全树递归）各被用例拦下。**未验证**：真实 CRAGGemini 或上游对残留 `cache_control` 的反应、其它协议里未列入容器表的内联形状、`ph24`。
- 部署说明：仅控制面（Node）源码变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.314 — 2026-11-30 · 双仓统一 Claude Code `2.1.321` 协议规范 SSOT、未知超版本字段静默剥离与可观测响应头、原子 Feature↔Beta 配对并钉选 CRAG `4.0.4`（#2313）

- **Claude Code `2.1.321` 权威协议规范 SSOT、严格上限清理与 CRAG `4.0.4` 钉选（#2313，关联内核 PR `dofastted/crag#51`）**：
  - **权威规范与一键同步**：新增 `src/config/claude-code-spec.json`（version `2.1.321`、24 模型、48 已知 beta、SHA-256 `abc128aed53d8f90`）与 `scripts/sync-claude-code-spec.mjs`，支持从抓包样本直接生成、同步至 CRAG 内嵌副本 `src/v2/protocol_spec.json` 并用 `--check` 校验 SHA-256 字节一致（含 CRLF 归一化）；运行时支持 `KIN_CLAUDE_CODE_SPEC_PATH` / `CRAG_PROTOCOL_SPEC_PATH` 覆盖。
  - **统一 `2.1.321` 上限与可观测性**：`src/lib/protocol/claude-code-spec.mjs`、`crag-whitelist.mjs`、`kernel-request.mjs` 去除多套硬编码模型/字段集合，在普通流量与 `strictPassthrough` 两条路径统一静默剥离超规范未知顶层字段（语义不可表示字段如 `n > 1`/`seed`/`logprobs`/`logit_bias`/`presence_penalty`/`frequency_penalty`/`audio`/`prediction` 仍 fail-closed 返回 `400`）；`go-worker-client.mjs`、`handle-protocol.mjs` 与 `respond.mjs` 记录 `logBag.spec_stripped_fields` / `logBag.spec_version`（可选 `KIN_DEBUG_SPEC_STRIP=1`），并在非空时向 JSON / SSE 响应输出网关保留头 `x-kin-spec-stripped`。
  - **原子 Feature ↔ Beta 配对**：`claude-code-betas.mjs` 与 `go-worker-client.mjs` 由规范驱动默认 beta 与模型分组，补齐 `request_tags` → `request-tags-2026-08-21`、`mcp_servers`、`thread_id`、`compaction`、`safeguards` 合成，并在所需 beta 缺失/被禁/对旧版 Haiku 不可用时原子剥离对应条件字段，防止未配对字段直穿上游触发 400。
  - **钉选 CRAG `4.0.4` 载荷与目录**：`deploy/payload.json` 升级 `crag_release` 至公开 prerelease `payload-2026.11.30-crag-4.0.4`（12 项资产，归档 `crag-v2-licensed-amd64.tar.gz` `170015568` B，SHA-256 `8d8671687ac2ef442e13dc5a79a382e7a6acddef94472975ff6228b0ef802445`，`manifest.json` SHA-256 `322d7b63cf6be816784b5937a6c9d2730c7927d4d7be156c63d43ccba1918a67`，零密钥轮换，保留 `issuer_public_key_id: 9dbb4bc2…` 与 `payload_key_id: 835451e2…`）；`src/lib/admin/kernel-catalog.mjs` 将 `4.0.4` 置顶推荐、`4.0.3` 标为历史。CRAG `4.0.4` 在 V4 `wire.rs` 与 V5 Mode B `graft_native_envelope` 同步内嵌 `2.1.321` 规范、实施上限剥离与原子配对，并在 `/internal/health` 暴露 `protocol_spec_version` 与 `protocol_spec_sha256`。
  - **验证与已知边界**：#2313 合并前通过 `sync-claude-code-spec.mjs --check`（`vm2api == crag`）、Biome、`node --check`、18 组关联单测（326/326，含生产入口 `handleProtocol`、`kernel-catalog`、`payload-install`）与 `npm run test:ci`（13/13）；双仓手破验证（`respond.mjs` 响应头与 `native_shm_supervisor.rs` 原子配对）均真实复现 FAIL 并还原 PASS；GitHub Actions `ci`（run `46413076871`）与 Cursor Approval / Security Agent 全绿；CRAG `4.0.4` 通过 `cargo test --lib --locked`（231/231）、固定 `rust:1-bookworm` 容器编译（`GLIBC <= 2.34`）与 `verifyCragV2Tree ok: true`。**未在发版前验证**：全量 553 后端单测、ARM64 构建与 `ph24` 生产部署（将在本版镜像发布后立即滚动部署并做单次线上实测）。
- 部署说明：包含控制面（Node）源码改动、规范文件 `src/config/claude-code-spec.json` 与 `deploy/payload.json` CRAG `4.0.4` 钉选；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.313 — 2026-11-30 · 新增运维开关 `VM2API_CRAG_STRIP_SAFEGUARDS`：在 CRAG 边界丢弃调用方 `safeguards`，规避个别上游账号的 400（#2311，取代 #2302）

- **`VM2API_CRAG_STRIP_SAFEGUARDS` 运维开关（#2311，作者 panjinhe 的 #2302 加维护者格式修正）**：
  - **问题**：Claude Code 2.1.332 在自动权限模式下会在请求体顶层带 `safeguards: [{type: "dangerous_tool_use", classifier_context: …}]`，CRAG 4.0.2 声明了 `request_safeguards`，所以 `sanitizeSafeguardsForCrag` 会把它放行到上游。作者在其部署上观察到个别上游账号（同批滚到 CRAG 4.0.2 后）对每一条带该字段的请求回 `400 safeguards: Extra inputs are not permitted`，而同批其他账号正常，属于上游按账号的差异。1.4.310（#2301）已把这个 400 归入 beta 额外输入类、不再封会话 10 分钟，但客户端仍会收到那个 400。
  - **改动**：新增环境变量 `VM2API_CRAG_STRIP_SAFEGUARDS`（默认关闭，行为不变；取值 `1` / `true` / `on` / `yes` 开启，不区分大小写）。开启后在 CRAG 边界丢弃调用方的 `safeguards`：`sanitizeSafeguardsForCrag`（白名单重建与常规 print 路径）直接返回已丢弃，`prepareCragPrintBody` 的 strict passthrough 分支单独删除该字段。字段只携带自动权限模式的分类器上下文，丢弃后该轮照常执行。
  - **维护者修正**：作者提交原样保留，在其上加一个仅调整格式与注释位置的提交（新增的链式调用与新增测试文件不符合 Biome；新函数的 JSDoc 打断了 `sanitizeSafeguardsForCrag` 原有的说明）。行为零改动。
  - **使用须知**：这是**全局**开关，会让本来接受 `safeguards` 的账号也丢掉该字段；开启它的代价是这些账号上自动权限模式的分类器上下文不再发给上游，我没有验证其对分类效果的影响。设置方式是给控制面容器加该环境变量，目前没有文档说明。更细的做法（只对返回该 400 的账号去掉字段并重试一次）本版没有做。
  - **验证与已知边界**：合入后的 `dev` 上 `npm run test:ci` 229/229，引用被改源文件的 15 个后端测试文件 280/280，PR 自带 3/3；对开关的 5 处关键行为手破，全部被用例拦下（开关恒开时 3 个既有 safeguards 用例也会失败，说明默认关闭被锁住）。新增 1 个测试文件，计划在 2026-12-05 的每周清理中并入既有文件。**未验证**：真实上游对缺少 `safeguards` 的请求的行为、对自动权限模式的影响、`ph24`（作者自述在其部署上开启后用 master key 钉槽验证过出站不含该字段并返回 200，维护者未复现）。
- 部署说明：仅控制面（Node）源码变更；默认关闭，升级不改变任何行为。零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.312 — 2026-11-30 · Gemini 真实 403 原因与申诉链接透传展示；测试对话改走完整单次调用入口并落库日志，统一放行未开启调度的管理员测试钉槽

- **Gemini 上游真实 403 错误详情与申诉链接透传展示（#2300）**：
  - **问题**：Python host（`scripts/gemini_host_native.py` / `scripts/gemini_host_account.py` / `scripts/gemini-host.py`）在推理失败时只回传错误码并清空 403 文本，遇到 Google 返回 ToS 禁用（`TOS_VIOLATION`）与 `https://forms.gle/...` 申诉链接时，会沿用 `craggemini 0.5.8` 误标的 `gemini_account_verification_required`；Node（`src/lib/gemini/direct-client.mjs` / `src/lib/gemini/routes.mjs`）丢弃上游 `error.message` 仅返回硬编码文案；Web 面板缺少 `gemini_account_suspended` / `gemini_auth_failed` 标签映射，未按真实原因展示脱敏详情与申诉链接。
  - **修复**：Python 与 Node 统一 403 分类优先级，命中 `TOS_VIOLATION` / ToS 禁用文本或 `ACCOUNT_SUSPENDED` 时不再被 `validation_url` 覆盖，并严格拆分 `validation_url`（仅 `https://accounts.google.com/...`）与 `appeal_url`（仅 `https://forms.gle/<6..64>` / `https://support.google.com/...`，禁止 query/hash/userinfo），对透传文本做凭据脱敏（Bearer/`ya29.`/`AIza`/`1//`）；持久化并在推理恢复成功后清理 `error_detail`/`detail`、`upstream_reason`、`validation_url`、`appeal_url`；Web 面板（`gemini-account-status.ts` / `gemini-test-panel.tsx` / `gemini-environments.tsx` / `vm-list-table.tsx` / `vm-rack-blade.tsx`）按真实原因展示脱敏上游报错与安全的“打开 Google 申诉页 / 复制申诉链接”或“打开 Google 验证页”。
  - **验证与已知边界**：基于 `ph24` 实测抓到的真实 403 载荷做三层端到端回归；Python 6 个关联单测、Node 9 个关联单测（77/77 + 14/14）、Web 10 个关联单测（56/56 + 146/146）、`pnpm -C web test:ci`（100/100）、`typecheck`、`vite build`、`eslint`、`biome` 全部通过；3 处手破验证均被用例拦下并还原通过；GitHub Actions `ci` 与 Cursor Approval / Security Agent 全绿。闭源 `craggemini 0.5.8` 将 `appeal_url` 误判为 `validation_required: true` 写入 `cooldowns.v1.json` 的同源问题尚未在闭源仓续发，当前由 `vm2api` Python + Node 双层文本纠偏兜底。
- **Gemini 面板测试对话改走完整单次调用入口并落库日志，统一放行未开启调度槽位的管理员测试钉槽（#2308）**：
  - **问题**：Gemini 面板测试对话（`POST /api/panel/gemini/environments/:id/test-chat`）原路径直调 `callHost('test-chat')`，完全绕过公开单次调用入口、`requestLog`（`request_logs` / `usage_logs`）落库与 Antigravity V2 预准入及请求清洗；同时 `scheduler-core` 的 `try_reserve_node` 对 `is_admin_diagnostic=true + pin_node_key` 仍拦截 `!st.schedulable` / `!st.active_hours_ok`，导致 Claude/Codex/Gemini 未开启调度的槽位无法发起管理员测试对话。
  - **修复**：
    - `scheduler/crates/scheduler-core/src/engine.rs`：管理员诊断钉槽（`is_admin_diagnostic=true && pin_node_key`）统一放行 Claude/Codex/Gemini 的未开启调度与非工作时段槽位，对 `GeminiEnv` 同时放行冷却状态以回显实时上游结果；`max_concurrency` 并发上限与普通流量排除语义不变。
    - `src/lib/scheduler/scheduler-runtime.mjs`、`src/lib/gemini/scheduler.mjs`：管理员诊断钉槽跳过本地过期 Gemini 额度裁减；`catalog()` 支持 `includeUnschedulable`；`stream()` 新增 `strictPin` 模式，锁定目标环境、禁止静默降级或跨账号 failover、标记 `isEphemeralProbe: true`、诊断失败不触发熔断或污染号池冷却状态。
    - `src/lib/gemini/routes.mjs`、`src/lib/admin/panel-routes.mjs`、`src/server.mjs`：导出 `parseMasterPinnedGeminiEnvId`（SSOT），公开入口完整支持 master 严格钉槽（跳过 `ag-` 前缀门控与健康缓存回放，完整执行 `requestLog` 落库与 Antigravity V2 清洗/准入）；面板 `POST/GET/DELETE /environments/:id/test-chat[/:run_id]` 改为经 self-loopback 命中 `POST /v1beta/models/<model>:streamGenerateContent?alt=sse`，前端与 AFO 轮询/取消契约保持不变。
  - **验证与已知边界**：Rust 1.86.0 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked` 与 `npm run build:scheduler` 全通过；Node `npm run test:ci`（13/13 含真实 `kin-scheduler`）、`gemini-host`（46/46）、`scheduler-m3-cutover`（8/8）、`gemini-foundation`、`vm-test-chat-billing`、`vm-test-chat-codex`、`panel-node-cooldown`、`afo-runway` 及 6 个路由/协议关联单测（90/90）全通过；`node scripts/verify-craggemini-sessions.mjs` 178/178 样本、14/14 resume/switch、234/234 `gemini-host.py` 0 失败；2 处手破验证（禁用 loopback 分支、移除 `engine.rs` 放行）均失败并还原通过；GitHub Actions `ci`（run `46408510495`）与 Cursor Approval / Security Agent 全绿；0 新增测试文件。**未验证**：全量 `npm run test:unit`、ARM64 交叉编译与 `ph24` 生产实机部署。
- 部署说明：包含控制面（Node）、Python host（`scripts/gemini*.py`）、Web 前端（`web/`）及 Rust 调度器（`scheduler/` → 需随镜像重编 `bin/kin-scheduler`）改动；零数据库迁移、零 Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.311 — 2026-11-30 · 离线扩容失败后不再截短镜像，改为标记待恢复并校验；配置巡检不再清除 `kernel_restart_pending`（更正 1.4.307 的失败重启说明）

- **`vm-maintain` 离线扩容失败后保留镜像并强制恢复校验，配置巡检保留待重启标记（#2298，作者 DNAlec）**：
  - **问题 1（扩容失败后截短镜像）**：`resizeSlotStateExt4` 与 `docker/kin-kvm/kin-kvm-entry` 的 `ensure_state_ext4` 在 `resize2fs` 失败后把镜像截回旧长度。`resize2fs` 失败前可能已经写入新的超级块，截短后超级块与设备长度不一致。维护者用真实 e2fsprogs 复现：让真实 `resize2fs` 写完元数据后再报告失败，`dev` 把 32 MiB 的镜像截短后，超级块仍声称 131072 块、设备只有 32768 块，此后 `e2fsck -f -p` 返回 4，第二次维护或启动的预检直接失败，镜像无法自愈（Node 函数与启动脚本两条路径结果一致）。注意：触发条件（`resize2fs` 在写完元数据后失败）没能用 SIGKILL 复现，只验证了它的后果。
  - **修复 1**：失败后不再截短。扩容前写 `slot-state.ext4.resize-pending` 标记，成功并通过 `e2fsck -fn` 校验后才清除；即使镜像已达目标大小，只要标记存在，维护与启动都会先 `e2fsck -f -p` 再执行恢复；`vm-maintain` 的巡检会把它报为 `kvm_state_disk_resize_pending` 并计划恢复。`e2fsck` 预检只接受退出码 0 和 1；`defaultRun` 对非数字退出状态（超时被杀、命令不存在）的回退值由 `1` 改为 `-1`，否则超时的 `e2fsck` 会被当成“已修正错误”。
  - **行为变化（更正 1.4.307 的说明）**：1.4.307 写道“扩容失败且槽位原本在运行时，先拉起再返回原错误”。现在只有两种失败出口会拉起槽位：（1）`e2fsck`/`resize2fs` 都找不到、也没有备用 KVM 镜像（`e2fsprogs_unavailable`），且此前没有未完成的恢复标记；（2）Docker helper 本身没能启动（`docker` 退出码 125/126/127），且此前没有未完成的恢复标记。其余出口（`e2fsck` 预检失败、`truncate`、`resize2fs`、扩容后的 `e2fsck` 校验失败、Docker helper 启动后失败或超时）一律不再自动重启槽位，其中 `e2fsck` 预检失败发生在写标记与改动磁盘之前，这样处理比必要的更保守。槽位会留在停止状态，等待下一次维护或启动做恢复校验，`install.sh upgrade` 自动执行的 `vm-maintain --apply` 在这种情况下仍以退出码 1 结束。
  - **问题 2 / 修复 2**：1.4.306 起的配置巡检会无条件清除 `kernel_restart_pending`，这会丢掉后续内核同步所需的重试信号（`wrap-cli-runtime.mjs` 用它强制内核同步，`kernel-install.mjs` 与 `vm-registry.mjs` 各有自己的清除路径）。现在配置巡检保留它并报 `kernel_restart_pending`（`warn`），只计入告警数与 `--strict` 的退出码，不影响升级后自动 `--apply` 的成败。
  - **验证与已知边界**：在最新 `dev` 合入后：`fleet-services` + `kvm-custom-guest` 29/29、`npm run test:ci` 229/229、8 个关联后端测试文件 133/133、部署侧 Python 全部通过、`bash -n kin-kvm-entry` 通过；对 8 个关键行为手破，6 处被自带用例拦下。**已知覆盖缺口**：`defaultRun` 的 `-1` 回退与 `e2fsck` 预检判定没有用例锁住（手破存活），已建议作者后续补一条注入 `e2fsck` 超时的用例。**未验证**：真实 `docker run`、真实 KVM 槽位上的故障恢复、`ph24`。`vm-maintain.mjs` 里夹带了 Biome 格式化带来的无关缩进改动，不影响行为。
- 部署说明：控制面（Node）源码与 KVM 启动脚本 `docker/kin-kvm/kin-kvm-entry` 改动；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。`kin-kvm-entry` 随 KVM 运行镜像分发，新行为在槽位下一次启动时生效。本次发版不包含 `ph24` 部署。

## 1.4.310 — 2026-11-30 · 修复协议整流（非指令 `role: "system"` 后接 `user` 与 `compaction` 缺策略）、Beta 门控 400 误分类并钉选 CRAG 4.0.3（#2301）

- **协议 400 修复、拒绝分类校准与 CRAG 4.0.3 钉选（#2301，关联内核 PR `dofastted/crag#50`）**：
  - **钉选 CRAG 4.0.3 载荷与目录**：`deploy/payload.json` 升级 `crag_release` 至公开 prerelease `payload-2026.11.30-crag-4.0.3`（12 资产，归档 `crag-v2-licensed-amd64.tar.gz` `169907349` B，SHA-256 `8a882eebcf84ca0a1c1b0b8b8000acc4ee9aed54f16e83b08198ec854737d4dd`，`manifest.json` SHA-256 `aa3d9fcb1a852d6c0331ad3414101d4e9f2b835bc1674e494349b75f3faf8dde`，零密钥轮换，保留 `issuer_public_key_id: 9dbb4bc2…` 与 `payload_key_id: 835451e2…`）；`src/lib/admin/kernel-catalog.mjs` 将 `4.0.3` 置顶推荐、`4.0.2` 标为历史。CRAG `4.0.3` 在 Mode B 复用 `wire.rs` 请求体 Beta SSOT（补齐 `safeguards` → `dangerous-tool-use-2026-09-03` 及 15+ 请求体 Beta 推导）并保留调用方 `anthropic-beta` 请求头，消除 CRAG `4.0.0–4.0.2` 上的 `safeguards: Extra inputs are not permitted` 400 回归。
  - **非指令 `role: "system"` 后接 `role: "user"` 整流**：`src/lib/protocol/crag-321-rectifier.mjs` 在 `needsStructuralRectification` 与 Stage 4B 补齐后继校验（跳过仅含 `output_config` 的空指令回合），拦截 `["user","system","user"]`（含 `role: "developer"` 映射）与 `[assistant(server_tool_result), system, user]` 透传上游触发的 `role 'system' must precede an 'assistant' message or end the array` 400：纯文本系统块折入相邻 `user` 回合（保留 `tool_result` 前置顺序），`tool_addition`/`tool_removal`/`clear_at` 等协议块延后至合并后的 `user` 回合之后；同步修正 `test/unit/crag-321-rectifier.test.mjs` 原有错误快路径断言。
  - **`compaction` 块自动补齐 `compact_20260112` 策略**：在 `src/lib/protocol/sanitize.mjs` 抽出单一真源辅助 `ensureCompactionContextManagement`，由 `sanitize.mjs`（含 `normalizeAnthropicMessages` 与 canonical reuse 路径）及 `crag-321-rectifier.mjs` 共享，当 `messages[]` 含 `compaction` 块（尤其前置 `assistant` 补合成 `user` 后落于 `messages.1.content.0`）且 `context_management.edits` 缺少 `compact_*` 策略时追加 `{ type: "compact_20260112" }`，保留已有其他策略与 `compact_*` 零修改快路径。
  - **顶层 Beta 门控 400 准确归类**：`src/lib/core/refusal-guard.mjs` 的 `classifyUpstream400` 将顶层 Beta 门控字段（`safeguards|speed|thread(_id)?|diagnostics|fallbacks|fallback_credit_token|context_management|mcp_servers`）的 `Extra inputs are not permitted` 归类为 `beta_or_header_invalid`，不再误报为 `tool_schema_invalid`；`tools.*` 与 `input_schema` 校验失败维持 `tool_schema_invalid`。
  - **验证与已知边界**：#2301 合并前通过 `npm run test:ci`（13/13 文件，229/229）、8 个核心关联单测文件（137/137）及额外 8 个协议关联单测文件全绿；5 项手破验证（含 1 字节载荷篡改）均真实复现 FAIL 并还原 PASS；从 GitHub Release `payload-2026.11.30-crag-4.0.3` 实测拉取 11 项 CRAG 文件并通过 `fetch-payload.mjs --check` 与 `verifyCragV2Tree()`（`software_version: 4.0.3`、`kernel_generation: 5`、`claudeVersion: 2.1.321`）；CI run `46401237132` 与 Cursor Approval / Security Agent 全绿；0 新增测试文件。**未在发版前验证**：`ph24` 生产滚动部署与 live `safeguards` / `["user","developer","user"]` 端到端实测（将在本版镜像发布后立即执行）、全量 553 后端单测与 ARM64 构建。
- 部署说明：包含控制面（Node）源码改动与 `deploy/payload.json` CRAG `4.0.3` 钉选；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.309 — 2026-11-30 · Codex 槽位访问令牌过期时自动轮换并重试当前请求（#2294，取代 #2292）

- **Codex 过期访问令牌自愈（#2294，作者 grain-lu 的 #2292 加维护者修正）**：
  - **问题**：Codex 推理请求命中已过期的 access token 时，客户端直接收到上游的 401（`Provided authentication token is expired`）。主聊天路径既不预检过期、也不在 401 时轮换，只有额度路径与搜索路径会轮换，所以闲置槽位会一直 401，直到有人在面板手动探测触发轮换（作者自述在生产里见过一个健康但闲置的账号连续 5 小时返回 401）。
  - **修复**：`src/lib/protocol/handle-codex.mjs` 在 hop 返回“401 且 token 已过期”、且没有任何字节发给客户端时，复用搜索路径的 `refreshSearchAccess`（共享锁 `codex:<vmId>`、并发轮换采纳、落盘）轮换一次，再重试同一个 hop；每个槽位尝试最多轮换一次，仍受既有 failover 预算限制。吊销（`token_revoked` 等）仍走既有的 grant 失效路径，不触发轮换。不是周期性主动刷新：只有上游已经答复 401 才会轮换。
  - **维护者在合并前修掉的两处缺陷**：（1）生产里 `handleCodexProtocol` 收到的 `ops` 是 `deps.codexOps || {}`，`codexOps` 从未被设置，`ops.refreshCodexAccessToken` 恒为 `undefined`，而作者原版把它直接传给没有默认值的 `refreshSearchAccess`，生产里会抛 `TypeError: refresh is not a function`，比修复前更差（修复前是换号重试后透传 401）；作者的用例因为注入了 `refresh` 而没有覆盖到。现在 `refresh` 默认用 `refreshCodexAccessToken`，并像搜索路径那样透传 `ops.fetchImpl`。（2）刷新端点答复 `oauth_revoked` 时，原版忽略了 `grantDead`，我复现 3 个请求对令牌端点发 6 次调用且从不标记槽位；现在把结果标成 `grantDead`，交给既有的 grant 失效分支（持久化 `oauth_revoked`、`markCodexGrantDead`、遥测下线）处理，状态与既有吊销路径一致。
  - **验证与已知边界**：`handle-codex-reliability.test.mjs` 33/33（作者 31 例加维护者 2 例：生产形态自愈、吊销只问一次并标记），`npm run test:ci` 229/229，13 个关联后端测试文件 213 例 212 通过 0 失败；4 处手破各被对应用例拦下，0 新增测试文件。**未验证**：真实上游的过期 401 往返、真实调度器对被标记槽的排除（夹具里的假调度器不看 `schedulable`，只验证了标记后的字段）、`ph24`。**已知未改**：`usedAccess` 取自轮换时刻的凭据文件，一批同时 401 的请求里晚到的那个可能在别人刚轮换完之后再轮换一次（多一次令牌端点调用，用最新 RT），未实测频率，已在 #2292 下提示作者评估。
- 部署说明：仅控制面（Node）源码变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.308 — 2026-11-30 · 代理池页面新增批量操作（批量测通 / 测地理 / 启用 / 禁用 / 删除）

- **代理池页面批量操作（#2287，作者 Niutopia）**：
  - **功能**：`web/src/features/proxies/` 在列表筛选栏新增“批量操作”开关，默认关闭，关闭时原概览、地区栏、列表与行结构不变。开启后可勾选多条代理（支持 `Shift + 点击` 区间连选），并提供“勾选失败/失效”（探测失败或连续失败下线，不含手动禁用与 IPv6 策略屏蔽）和“勾选空闲”（未绑定槽位的外部代理，排除本机直连出口）两个快捷勾选。
  - **执行方式**：测通、测地理、启用、禁用并发 3；批量删除严格串行（并发 1）。已处于目标状态或被策略屏蔽的项会自动跳过并列出原因；测通返回 HTTP 200 但 `probe.ok === false` 记为失败并保留勾选；执行中可“停止剩余”，结束后统一刷新一次代理池与槽位缓存，失败与未执行项保留勾选以便重试。批量禁用与批量删除会汇总受影响的绑定代理数与关联槽位数，本机直连代理单独标注，批量删除必须输入 `DELETE N` 才能确认。
  - **权限与后端**：前端入口仅对 `admin` 开放，与 `panel-acl.mjs` 一致；后端对非 `admin` 角色的代理路径本来就拒绝（`user` 恒拒，`super` 只放行几条读接口）。后端零改动，批量只是逐条调用已有接口：`POST /api/panel/proxies/:id/{probe,geo,enable,disable}` 与 `DELETE /api/panel/proxies/:id`。**行为提醒**：批量删除沿用后端既有的单项删除逻辑，被删代理上绑定的槽位会被解绑并标记 `proxy_required`（不可调度），且后端不拒绝删除本机直连代理，确认弹窗里会显示数量并高亮，是否勾选由操作者决定。
  - **验证与已知边界**：在最新 `dev` 上合入后，`web/src/features/proxies/` 38/38、前端核心集 100/100、`tsc -b`、Prettier、ESLint、`vite build` 均通过；对 5 处关键守卫手破，4 处被用例拦下。**已知覆盖缺口**：对话框里“口令匹配才启用确认按钮”的接线没有用例覆盖（把它改成恒为真，全部用例仍通过，原因是前端没有 jsdom 或 testing-library，只能静态渲染）；代码阅读确认接线正确（按钮 `disabled`、`startBatch` 与回车键都先判断口令）。新增 2 个测试文件，计划在 2026-12-05 的每周清理中并入既有文件。**未验证**：浏览器里的真实点击与目视检查、对真实代理池的批量操作、`ph24`（作者自述用 mock API 做过端到端检查，维护者未复现）。
- 部署说明：仅前端（`web/`）改动，随控制面镜像发布；零后端、零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.307 — 2026-11-30 · 修复 `vm-maintain` 离线扩容失败后运行中槽位停在停止状态；更正 1.4.306 部署说明

- **`vm-maintain --apply` 扩容失败时重新拉起原本在运行的槽位（#2283，修复 #2275 引入的缺陷）**：
  - **根因**：`src/lib/vm/vm-maintain.mjs` 的 `doResize` 对“运行中、宿主上镜像小于目标”的 KVM 槽位先 `stopSlot`，再离线扩容；扩容失败（`e2fsprogs_unavailable`、`e2fsck_failed`、`resize2fs_failed`、`truncate_failed` 等）时直接返回失败，没有重启尝试。`install.sh upgrade` 升级后自动执行 `vm-maintain --apply`，而 `scripts/vm-maintain.mjs` 不传 `watchdog` / `poolScheduler`，没有 hold 也没有排空，所以失败时槽位被停掉后留在停止状态，升级脚本以退出码 1 结束。控制面容器内没有宿主 `e2fsprogs`，扩容要靠 `kvmImage` 起一次性容器，这条路径失败就会触发。
  - **修复**：扩容失败且槽位原本在运行时，先调用 `startSlotReady` 拉起，再返回原来的扩容错误；拉起也失败时错误文本同时带两个原因（扩容错误在前，后接 `; restart after failed resize also failed: ` 与启动失败原因）；原本停着的槽位不会被启动；成功路径与停止失败路径不变。
  - **验证与已知边界**：在 `dev` 上用现有 `fleet-services` 夹具复现（失败时调用序列为 `stop, resize`，无 `start`），修复后为 `stop, resize, start`；`npm run test:ci` 229/229，`fleet-services` 与 `panel-upgrade-script` 共 28/28，`test/deploy` 112/112；三处手破（不重启、丢失重启失败原因、停着的槽位也被启动）各被对应断言拦下。回归并入既有 `fleet-services.test.mjs`，0 新增测试文件。**未验证**：真实 KVM 槽位与真实 `e2fsprogs` 上的扩容和回退、`ph24`、控制面 watchdog 对被 CLI 停掉的槽位的行为（修复不依赖它）。**未改**：CLI 路径仍不排空在途请求。
- **更正 1.4.306 的部署说明**：1.4.306 小节写道“运行中容器的重建仍是保守的 `deferred`，只有显式传 `--recreate-outdated` 才会重建”。这句只适用于镜像过期或配置漂移引起的重建。对宿主上镜像小于目标容量的运行中 KVM 槽位，`vm-maintain --apply`（包括 `install.sh upgrade` 升级后自动执行的那一次）会先停止该槽位、离线扩容、再启动，**不需要** `--recreate-outdated`；CLI 路径不排空在途请求，该槽位上的在途请求会被中断。手动运行时可用 `--no-resize` 跳过扩容；升级后自动执行的那一次没有这个开关，是否可以跳过我没有核实。已按 `ph24` 的只读演练记录，`vm-31..40` 的宿主镜像已不小于目标，预计不会触发；这是对 #2275 自述演练结果的引用，未在 `ph24` 上重新核对。
- 部署说明：仅控制面（Node）源码变更；零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。本次发版不包含 `ph24` 部署。

## 1.4.306 — 2026-11-30 · VM 磁盘默认值与统一 VM 维护（`vm-maintain`）、客户端 503→429 改写、`/v1/agent/sessions` 公开会话 ID 与流生命周期

- **VM 磁盘默认值对齐、统一 VM 维护入口 `vm-maintain`、客户端 503→429 改写（#2275）**：
  - **磁盘默认值**：`src/lib/vm/machine-spec.mjs`、`kvm-machine.mjs`、`src/config/routing.json` 与前端 `machine-spec.ts` / `create-vm-form.tsx` 把新建 VM 默认可写盘 `disk_gb` 从 20 改为 `1 GB`（`max` 档不低于 `2 GB`），合法范围由 10–200 放宽为 1–200；`docker/kin-kvm/kin-kvm-entry` 把 `slot-state.ext4` 与 `KIN_KVM_DISK_GB` 对齐并支持启动时只扩不缩，legacy `qcow2` 保底 `10 GB`。起因是旧入口只初始化 `32M` 的 `slot-state.ext4`，写 `tool-grants.wal` / `crag-v3-continuations` 时 `ENOSPC`，账号被误熔断。
  - **统一 VM 维护**：新增 `src/lib/vm/vm-maintain.mjs` 与 `scripts/vm-maintain.mjs`（默认 `--dry-run`，支持 `--apply` / `--strict` / `--json` / `--offline` / `--ids` / `--components` / `--no-resize` 等），检查盘点与库同步、配置漂移、离线磁盘扩容、运行态对齐、熔断与冷却清理；`deploy/install.sh` 新增 `vm-maintain` / `maintain` 子命令。
  - **客户端 503 改写为 429**：`src/lib/core/errors.mjs` 的 `rewriteClient503To429` 让非诊断客户端推理入口（`handle-protocol` / `handle-codex` / `user-count-tokens` / `handle-agent-sessions` / Gemini 路由）把内部 503 返回为 HTTP `429`（`overloaded_error`，`负载过高稍后重试`，带 `Retry-After`）；面板诊断请求保留 503（`/v1/agent/sessions` 的判定是 `master` 密钥加 `x-kin-pin-vm` / `x-kin-vm-id` 头，其余入口各自判定，本版未逐一核对）。同时给槽位/存储类 503 细分子类（如 `continuation_storage_error`）并脱敏写入 `request_attempts` / `usage_logs`。**行为变化**：依赖这些入口返回 503 的客户端或监控现在会看到 429。
  - **升级流程变化（务必注意）**：`deploy/install.sh upgrade` / `update` 与 `scripts/panel-upgrade.sh` 在升级后自动执行 `vm-maintain --apply --components=inventory,config,disk,runtime,circuit`；该步骤失败时 `install.sh` 以退出码 1 结束。蓝绿部署在切换运行容器前跳过该步骤。运行中容器的重建仍是保守的 `deferred`，只有显式传 `--recreate-outdated` 才会重建。
  - **验证与已知边界**：PR 自述 `test:ci` 13/13、相关单测 106/106、`test/deploy` 112/112、前端 100/100 与构建通过，并在 `ph24` 对 12 台 VM 做过只读 `--dry-run --strict`（12/12 与实际物理状态一致）。**未验证**：全量 553 个后端单测文件、`ph24` 上真实执行 `install.sh upgrade` 与 `--apply`、ARM64 宿主构建。
- **`/v1/agent/sessions` 保持公开会话 ID、按帧解码并要求终态 `result`（#2279，作者 DNAlec 的 #2278 加维护者修正）**：
  - **公开会话 ID**：流内返回的内部 `ks_…` ID 不再被客户端续接时再次散列而切换会话；协议字段与响应头统一返回公开会话 ID，只改写协议 `session_id`，助手正文与工具参数不动；认证主体分域的内部 ID 派生保持不变。
  - **帧级处理**：按 NDJSON / SSE 帧解码，`StringDecoder` 处理 UTF-8 跨块，支持多行 SSE、CRLF 与末行无 LF；缺少终态 `result`（含 SSE 提前 `[DONE]`、EOF 处的半帧）返回 `agent_session_incomplete` 并按格式补发错误帧，不再记为 verified；终态 usage 在帧送达前捕获，紧接着的取消仍按实际用量计费一次；`error_*` 终态记为失败；超大响应显式失败并取消上游。
  - **超时语义**：`upstream_timeout_ms` 在响应头之前是首包等待，流开始后改为“连续静默上限”，每收到一个数据块重置，停滞流会被取消并返回 504 `worker_timeout`，持续有输出的长会话不被截断（作者原版是整次请求总时长，会截断活跃长流；维护者在真实时钟下复现后改为静默语义）。
  - **验证与已知边界**：合并后的树上 `test:ci` 229/229，`rust-kernel-health` 回归含两个手破用例；用带 chunked trailers 的模拟内核（帧格式对照 `crag-standalone` 的 `src/v2/server.rs`）做过端到端探针。**未验证**：真实 CRAG 内核上的 agent 会话（含 SSE）、`ph24`；静默阈值沿用 600s 默认值，未用真实长会话验证。
- **测试对齐（#2280）**：`rust-kernel-health` 里“所有槽位不可用”的用例由断言 503 改为 429，与 #2275 的客户端改写一致；仅测试改动，该文件不在 `test:ci`，此前在 `dev` 上一直为红。
- 部署说明：包含控制面（Node）源码、`docker/kin-kvm/kin-kvm-entry`、`deploy/install.sh`、`scripts/panel-upgrade.sh` 与前端默认值改动；零数据库迁移、零 Rust / Go 改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换。`ph24` 上的升级与 `vm-maintain --apply` 由部署方决定，本次发版不包含部署。

## 1.4.305 — 2026-11-30 · 统一 Antigravity V2 预准入与双路径对等；默认开放 `/v1/agent/sessions`、默认启用 CRAG `native_multisession` 并钉选 CRAG 4.0.2

- **Antigravity / Gemini 四协议统一预准入、双路径对等与 Responses 断链保护（#2273，联动已钉选 CRAGGemini `0.5.8`）**：
  - **统一前置清洗 SSOT**：`src/lib/gemini/prompt-normalizer.mjs` 新增幂等 `canonicalizeInboundForAntigravity`，在直连透传与 `/infer` 回退分流前统一覆盖 Anthropic `/v1/messages`、OpenAI `/v1/chat/completions`、OpenAI `/v1/responses` 与 Gemini `/v1beta` 四入口：剥离 `cch=` 计费头、13 条 CLI 去冲突规则、C0/ANSI 控制符与全树 `cache_control`；8 类宿主保留标签无条件转义且保留 TypeScript 泛型；对话中段纯文本 `system`/`developer` 折叠为相邻 `user` 轮 `<system-reminder>`；内联 `text/*` 文档块就地展开；未知顶层扩展键按 7 天观测窗口（`observe_strip_7d`）剥离并记入 `hop_meta.acp_calibration.unknown_top_fields_observed`；客户端会话/内部控制键统一剥离，`acp_admission_v1` 目标省略废弃 `system_prompt_mode`；统一导出 `toolSummary` 冲突避让与出站还原辅助函数。
  - **Fail-Closed 400 准入与 Responses 断链 404**：`src/lib/protocol/gemini-convert.mjs` 新增 `MAX_ANTIGRAVITY_TURN_TEXT_BYTES = 190_000` 与 `validateAntigravityTargetAdmission` 前置 400 门禁（单轮合并 `user` 文本超 190,000B 拒绝；仅放行内联 base64 `image/{png,jpeg,jpg,webp,gif}`，拒绝 PDF/音视频/BMP/外链 URL/`fileData`/`file_id`/`resource_link`/`item_reference`、孤立工具结果、非生图 `candidateCount > 1` / `n > 1`、`logprobs`、`logit_bias`、`prediction`、`background: true`、顶层 `prompt` 与不支持服务端工具）。`src/lib/gemini/scheduler.mjs`、`routes.mjs`、`direct-client.mjs` 为无状态单轮无工具请求附带 `X-Craggemini-Session-Ephemeral: 1`，对 `/v1/responses` 缺失绑定或跨号切换的增量 `previous_response_id` 立即返回 `404 conversation_not_found`（`retryable: false`），并实现透传与回退在 `toolSummary` 还原、`stopSequences`、`maxOutputTokens`、`thinking.display = "omitted"`、`disableParallelTools`、`stream_options.include_usage` 与 `hop_meta.acp_calibration` 上 100% 对等，零暴露底层原生会话 ID。
  - **文档与测试并入**：更新 `docs/PROTOCOL.md`、`scripts/verify-craggemini-sessions.mjs` 并并入既有 3 个单测文件（`convert-stream.test.mjs`、`errors-map.test.mjs`、`gemini-foundation.test.mjs`，0 新增测试文件，CI 配额维持 13）。
- **`POST /v1/agent/sessions` 默认开放、`native_multisession` 默认启动并钉选 CRAG 4.0.2（#2272，关联内核 PR `dofastted/crag#49`）**：
  - **默认开放会话权限与显式 Opt-Out**：`src/lib/admin/key-scope.mjs` 的 `keyAllowsAgentSessions` 改为默认放行已认证的 Claude 合格调用方（managed `all|anthropic` 且 `category !== 'api'`、`master`、`panelRole === 'admin'`），完整保留 `gemini`/`openai` `key_group_mismatch` 与 `category === 'api'` 拒绝；新增全局关闭开关（`routing.agent_sessions.enabled === false` / `KIN_AGENT_SESSIONS_ENABLED=0|false`），并保留逐 key（`allow_agent_sessions === false/0`、`agent_sessions === false/0`）、`allow_master === false` 与 `allow_panel_admin === false` 显式 opt-out。
  - **CRAG v2 槽位默认启用 `native_multisession`**：`src/lib/vm/slot-engine.mjs`、`slot-capacity.mjs`、`vm-registry.mjs`、`vm-runtime.mjs`、`rust-kernel-supervisor.mjs` 与 `handle-agent-sessions.mjs` 将 `DEFAULT_CRAG_SHM_PROFILE` 切换为 `native_multisession`（按 `pro`/`max_5x`/`max_20x` 提供 `1g`/`2g`/`3g` 内存上限，不增加额外磁盘占用），非 CRAG（`wrap`/`cc`）及 Codex 槽位不启用。显式 `shm_profile: 'co_located_256m'` 或 `native_multisession: false` 可清晰回退至 `256m`，`summarizeVm` 保留布尔 `native_multisession: false`，且 `writeKernelConfig` 显式向 `kernel.json` 写入 `shm_profile: "co_located_256m"` 避免被 CRAG 4.0.2 `>= 512 MiB` 自动默认覆盖；`effectiveSlotCount` 统一走 `headlessBridge` 容量计算（排除显式 legacy V3 TUI 能力）。完整保留 `deriveScopedKernelSessionId` 租户隔离、sticky `session_id`、客户端取消透传与终态计费。
  - **CRAG 4.0.2 载荷与目录钉选**：`deploy/payload.json` 升级 `crag_release` 至公开 prerelease `payload-2026.11.30-crag-4.0.2`（12 资产，归档 `crag-v2-licensed-amd64.tar.gz` `169904599` B，SHA-256 `6b9527c48362e43bc84fb720ea3a8327d249dafa58111dcf9d54779b5bf29fa8`，`manifest.json` SHA-256 `4c3c84480621f77b0592eab3511602c61a152eed27af39154c79c3fdc5c5c481`，零密钥轮换，保留 `issuer_public_key_id: 9dbb4bc2…` 与 `payload_key_id: 835451e2…`）；`src/lib/admin/kernel-catalog.mjs` 将 `4.0.2` 置顶推荐、`4.0.1` 标为历史。
  - **测试并入**：更新 9 个既有 `test/unit/*.test.mjs` 契约用例，0 新增测试文件。
- **验证与已知边界**：
  - 合并前：`npm run test:ci` 13/13 套件（191/191）全绿；15 个关联单测套件 15/15 全绿；`test_native_cli.py` 7/7、`gemini-host-license-align.py` 与 `biome format` 全绿；从 GitHub Release `payload-2026.11.30-crag-4.0.2` 真实下载全部 29 个资产并通过 `fetch-payload.mjs --check` 与 `verifyCragV2Tree` 校验（`software_version: 4.0.2`、`kernel_generation: 5`、`claudeVersion: 2.1.321`）；三项手破验证（回退 `keyAllowsAgentSessions` 默认拒绝、回退 `DEFAULT_CRAG_SHM_PROFILE`、篡改 `crag-v2` 1 字节）均立即检出并还原复绿；GitHub Actions `ci`（run `46363625374`）及 Cursor Approval / Security Agent 全绿。
  - **未在发版前验证的**：`ph24` 生产主机滚动部署与真机多会话回归测试将在本版镜像发布后执行。
- 部署说明：包含控制面（Node）源码变更与 `deploy/payload.json` CRAG 4.0.2 钉选，零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。升级控制面镜像并同步默认 CRAG 载荷后，CRAG v2 槽位将默认以 `native_multisession` 运行并自动开放 `/v1/agent/sessions`（需要回退 256m 的槽位可显式设置 `shm_profile: "co_located_256m"` 或 `native_multisession: false`）。

## 1.4.304 — 2026-11-30 · 删除用户时一并清除其两步验证（2FA）配置，同名重建的账号不再继承旧的密钥和恢复码

- **删除面板用户时清除该用户的 2FA 记录（#2269）**：
  - **问题**：`PanelUserStore.remove()` 软删除用户时只收回 `admin_assigned` 的 VM 并撤销会话，`settings` 表里的 `panel_2fa:<用户名小写>` 记录（TOTP 密钥与恢复码）和内存里的尝试计数都没动。之后用同名重建账号（大小写不同也算同名，键会转小写），旧的 2FA 配置会被新账号继承，**旧的恢复码仍然能通过第二因素验证**。全仓只有 `PanelUserStore.remove()` 这一条路径会给 `users.deleted_at` 置位，所以修这一处覆盖全部删除入口。
  - **修复**：`disableTwoFactor(username, { db })` 新增可选的 `db` 参数（不传时仍用默认库，其他调用点不变）；`PanelUserStore.remove()` 在回收 VM、真正软删除成功**之后**调用它。`self_delete`、`last_admin` 的拒绝，以及回收 VM 失败，都发生在清理之前，所以这些情形下 2FA 保持不变。`docs/PANEL_API.md` 里 `DELETE /users/:id` 的说明同步加上“清除两步验证配置”。
  - **测试**：并入既有的 `panel-users.test.mjs` 与 `panel-tenant-guards.test.mjs`，不新增测试文件。其中“回收失败时保持用户与 2FA”那个用例是我在验收时补的（提交 `7c5eecec8`）：该 PR 声称这一点，但把清理挪到回收之前时原有测试全部仍然通过，没有测试守住它。
- **验证与已知边界**：
  - 合并前：对照基线与修复版，用与生产一致的构造方式（先打开全局库，再构造不带 `db` 的 `PanelUserStore`）和真实的 TOTP 开通流程做真实使用检查。基线上删除 `Alice` 后用 `alice` 重建，2FA 仍启用，旧恢复码被接受；修复后被拒。`npm run test:ci` 225/225；引用被改模块的 5 个测试文件 70/70，补测试后 `panel-users` 15/15。手破：去掉清理调用，2 个用例变红；清理时不传 `db`，2 个用例变红；把清理挪到回收之前，新用例单独变红。把 `if (removed)` 改成无条件清理没有变红，我判断是等价变异（前面的拒绝已经抛错），没有为它另写用例。
  - **没有处理的：本修复之前已被删除的用户，`settings` 里遗留的 `panel_2fa:*` 记录不会被清理，同名重建仍会继承**，需要另行做一次性清理。没有测并发删除；没有在 `ph24` 上验证。
- 部署说明：只有控制面（Node）两个源文件、文档与测试变化，零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零 `deploy/payload.json` 变更、零密钥轮换；更新控制面镜像或重启控制面即可生效。

## 1.4.303 — 2026-11-30 · 钉选 CRAGGemini 0.5.8；修复 custom-KVM 的 CRAG 原生资产目录并钉选 CRAG 4.0.1

本版合并发布两个已在 `dev` 上的合并（#2263 与 #2264）：它们相隔 3 分钟合入，`main` 只接 `dev → main` 的普通合并，无法拆开发，所以合成一版。

- **CRAG 在 `crag-debian13` KVM 客机里的原生资产目录改到可执行目录，并钉选 CRAG 4.0.1（#2264）**：
  - **问题（按该 PR 的说明，我没有在 KVM 客机里复现）**：`crag-debian13 1.1.0` 客机里 Debian initramfs 预挂载的 `/run` 带 `noexec`，而控制面写给内核的 `asset_dir` 是 `/run/kin/crag-native-assets`；CRAG 4.0.0 要把可执行的 `crag_cc_shm.node` 提取到那里，按安全不变量会 fail-closed 退出。该 PR 的作者在 `ph24` 上只读审计了两个槽，确认 `/run/kin/work` 是独立的可执行 tmpfs（`noexec=False`，约 483.5 MiB 可用）。
  - **修复**：`src/lib/transport/rust-kernel-supervisor.mjs` 对 custom-KVM 槽位把 `config.asset_dir` 设为 `/run/kin/work/.crag-native-assets`；Docker 槽位保持 `/run/kin/crag-native-assets` 不变。
  - **钉选**：`deploy/payload.json` 的 `crag_release` 由 `payload-2026.11.30-crag-4.0.0` 改到 `payload-2026.11.30-crag-4.0.1`（关联内核 PR `dofastted/crag#48`，内核侧在 `asset_dir` 不可执行时自动回退到 `work_dir/.crag-native-assets`，零密钥轮换，仍是 `9dbb4bc2…` / `835451e2…`）；`kernel-catalog.mjs` 把 4.0.1 标为推荐、4.0.0 标为历史。
  - **测试**：并入既有的 `rust-kernel-supervisor.test.mjs` 与 `kvm-docker-parity.test.mjs`，新增 custom-KVM 与 Docker 的 `asset_dir` 断言，不新增测试文件。
- **`deploy/payload.json` 的 Gemini 默认载荷由 `payload-2026.11.29-gemini-0.5.7` 升到 `payload-2026.11.30-gemini-0.5.8`（#2263）**：只改 `geminiDefaultLinuxAmd64` 一个块，即 `tag` 与 5 个资产的 `size`、`sha256`（共 9 行），没有改任何源码。
  - **载荷来源**：闭源仓 `antigravity-cli-proxy` `origin/master`（`4e1a239`）构建并签名，2026-11-30 10:03 发布为 prerelease，零密钥轮换（授权公钥 id 仍是 `f9572077…`，`crag-license-public.pem` 的大小与摘要不变）。
  - **修复内容（来自该载荷的发布说明，我没有逐项验证运行时行为）**：#2200——Step-17 错误按 protobuf 字段逐项解析，502/429 的错误消息不再混入原始 wire 字节和尾部 UUID；#2094——冷历史回放保留超长工具结果的首尾，而不是只留约 2 KB 的头部。同一载荷还带来每账号 `rules_mode`（`official` / `zero`）、常驻单进程 ACP（每账号 250 MiB 基线加每会话 16 MiB，`max_live_acp_sessions_per_account` 默认 32）、V2 准入边界（单个文本块 190,000 字节）、封闭错误码字典与 `failoverable` 分类、15 秒伪 200 SSE 错误帧处理。
  - **我核对过的兼容性**：0.5.7 到 0.5.8，内核的账号绑定、配置文件与策略补丁结构体只新增字段，没有删除或改名；manifest 能力清单新增 12 项、没有移除。宿主脚本本来就按能力位 `acp_process_per_session_v1` 与 `account_rules_v1` 门控新键，`max_live_acp_sessions_per_account`（宿主夹取到 1..64）落在内核校验的 1..=256 之内。这两个能力位在 0.5.7 上从未触发，0.5.8 会第一次真正走这些分支。
  - **#2200 与 #2094 仍保持打开，等 `ph24` 上实机确认后再关。**
- **验证与已知边界**：
  - 合并前：新钉选与 0.5.8 release 的 5 个资产 `size`、`digest` 逐项一致，并在本机下载后重算 `sha256`；真实安装脚本 `scripts/fetch-default-gemini.py` 完整跑通——下载 5 个资产并按钉选核对，再取官方 `agy`、打 eligibility 补丁，输出 `Verified Gemini payload 0.5.8`；清单签名与授权校验通过。手破三种摘要错误（`sha256`、`size`、摘要退回 0.5.7）都被该脚本拒绝。`npm run test:ci` 225/225；`gemini-*` 全部测试加 `panel-kernels`、`kernel-catalog`、`install-payload`、`fleet-services` 共 454 例，453 通过、1 跳过、0 失败。
  - 说明：`test/unit/fetch-default-gemini-pins.py` 与 `fetch-payload.mjs --check` 都不保护这个块的摘要（前者只验证 tag 与下载地址的推导，后者只查 `files`），所以我没有把它们当作摘要证据。
  - **没有验证的**：`ph24` 灰度与线上验证；0.5.8 常驻单进程 ACP 的内存表现、190,000 字节准入上限对真实客户端请求的影响、15 秒伪 200 错误帧经本项目链路的端到端行为；已安装宿主如何切换到新载荷（`prepare-gemini` 的既有行为是不覆盖已有载荷，本版没有验证升级链路）；`install-gemini-payload.mjs --check` 整包验签（release 不含官方 `agy`，改用清单验签加成员逐项比对替代）。
- **验证与已知边界**：
  - **#2264，我在合入后的 `dev`（`18f48cc02`）上独立验证**：`payload.json` 全部 29 条与对应 release 资产的 `size`、`digest` 逐项一致；4.0.1 目录条目的整包大小、整包 `sha256`、`manifest.json` `sha256` 与 release 一致；本机下载整包后重算 `sha256`，`readelf -V crag-v2` 最高符号 `GLIBC_2.34`；`verifyCragV2Tree`（生产身份参数）通过，`software_version 4.0.1`、`kernel_generation 5`；用真实 4.0.1 整包走 `pullKernelRelease` 按标签安装成功。`npm run test:ci` 225/225；`rust-kernel-supervisor`、`kvm-docker-parity`、`kernel-catalog`、`panel-kernels`、`fleet-services`、`slot-capacity`、`kernel-install-sandbox` 共 102/102。手破：去掉 custom-KVM 的 `asset_dir` 赋值，parity 与 KVM 两个用例变红，还原后全绿。
  - **#2263 的验证**见其上一条。
  - **没有验证的**：`noexec` 失败本身和修复后的 KVM 客机启动（没有 KVM 客机可用）；`ph24` 灰度与线上验证（#2264 的作者计划在本版镜像就绪后做 `ph24` 金丝雀与 `vm-31..36` 热重载）；CRAG 4.0.x V5 沙箱在本项目 runner 容器与 KVM 客机里的放行情况；CRAGGemini 0.5.8 的运行时行为（见其上一条）。
- 部署说明：本版有源码改动（`rust-kernel-supervisor.mjs`、`kernel-catalog.mjs`）与 `deploy/payload.json` 两处钉选（CRAG 4.0.1、CRAGGemini 0.5.8），零数据库迁移、零 Rust / Go / 前端改动、零依赖变更、零密钥轮换。默认的 `install.sh` `install` 与 `upgrade`（`SYNC_WRAP=1`）会调用 `update_default_crag`，把活跃的 CRAG 槽同步到钉选的 4.0.1；运行中的 KVM 槽要通过 `kin-slot-agent` `restart_crag` 热重载才会拿到新的 `asset_dir`。新镜像烘焙的默认 Gemini 载荷变为 0.5.8，发布本身不改动 `ph24` 或任何现役宿主，是否切换现役载荷由部署流程另行决定。

## 1.4.302 — 2026-11-30 · 集成 CRAG 4.0.0 V5.1 `native_shm` 双平面、`/v1/agent/sessions` 原生会话网关与 Panel-SSOT 凭据同步

- **CRAG 4.0.0 V5.1 控制面集成与载荷钉选（#2259，关联内核 PR `dofastted/crag#47` `33dc1711`）**：
  - **载荷与目录钉选**：`deploy/payload.json` 升级 `crag_release` 至公开 prerelease `payload-2026.11.30-crag-4.0.0`（12 资产，归档 `crag-v2-licensed-amd64.tar.gz` `169859835` B，SHA-256 `9d9f63cdd545099cf7f605c21888cdf91f7606581cc6d1c6d0bc495c0169c66a`，`manifest.json` SHA-256 `4cd3395f31a65066b437221d40e12f2a725a721c6849565132e27bd9e7c070c2`，零密钥轮换，保留 `issuer_public_key_id: 9dbb4bc2…` 与 `payload_key_id: 835451e2…`）；`src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES` 置顶 `4.0.0（推荐）` 并保留 `3.1.31` 历史条目。
  - **沙箱与槽位分级**：`src/lib/vm/crag-v2-seccomp.json` 保留既有 `unshare(0x10020000)` 规则并新增 `unshare(1342308352)`（`0x50020000 = CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWNET`）；`slot-engine.mjs` / `slot-capacity.mjs` / `vm-registry.mjs` / `vm-runtime.mjs` / `rust-kernel-supervisor.mjs` 维持既有 `co_located_256m` 为默认配置，同时支持显式 opt-in `native_multisession`（1g/2g/3g 分级与 `memory_high_mib` 软限，保留 `crag-v2-seccomp.json`）。
  - **`POST /v1/agent/sessions` 原生会话路由与安全隔离**：新增 `src/lib/protocol/handle-agent-sessions.mjs` 并挂载至 `src/server.mjs`，普通 API key 默认 403 fail-closed，须经 `keyAllowsAgentSessions` 放行且命中已启用 `native_multisession` 的槽位；下发内核前将调用方 `session_id` 按认证主体 SHA-256 域分离绑定为 `ks_<48hex>` 并携带 `x-tenant-id`（杜绝共享槽位跨 key `--resume` 或 `/internal/v1/cancel` 越权），无条件校验 key/slot 级 `allowed_models`（缺省 `model` fail-closed）并剥离嵌套 `body` 信封，支持客户端断连取消透传与终态计费。
  - **Panel-SSOT 凭据推送同步**：`slot-host.mjs` 与 `rust-kernel-client.mjs` 在只读凭据投影后非阻塞触发 `POST /internal/v1/credentials/sync`，配合 CRAG `4.0.0` `PrincipalController` 热重载最新凭据。
  - **测试并入**：全部新增回归用例并入既有 7 个单元测试文件，0 新增测试文件。
- **验证与已知边界**：
  - 合并前（#2259 Head `f619c7b39`）：`npx biome check` 18 文件 0 错；`node --check` 通过；`npm run test:ci` 13/13（225/225）；9 个直接关联单测套件 110/110；`node scripts/fetch-payload.mjs --check` 实时拉取 `payload-2026.11.30-crag-4.0.0` 全量 29 文件通过且 `verifyCragV2Tree()` 返回 `ok: true`；GitHub Actions `ci`（run `46337625098`）、`Cursor Approval Agent`、`Cursor Security Agent`（在 `08c74e2f1` / `f619c7b39` 修复 HIGH 跨 key `session_id` 与 MEDIUM 缺省 `model` 告警后复审零新告警）全部通过。
  - 手破验证 4 项：篡改 `crag-v2` SHA-256 使 `fetch-payload.mjs --check` 失败；移除 `0x50020000` seccomp 规则使 `kernel-install-sandbox` 失败；退回裸 `sessionId` 使 `rust-kernel-health` 失败；退回条件 `keyModelError` 使 `rust-kernel-health` 失败；四项还原后全绿。
  - **没有验证的**：本地未运行全量 553 个 Node 单测与未改动子系统（`web/` / Go / Rust / Python）；本次发版镜像构建完成后再进入 `ph24` 零停机升级与实机 WSL `claude` 端到端验证。
- 部署说明：控制面（Node）与 `deploy/payload.json` 变更（CRAG 升级至 `4.0.0`），零数据库迁移、零 Rust / Go / 前端改动、零密钥轮换；更新控制面镜像 `ghcr.io/dofastted/vm2api:v1.4.302-amd64` 并将宿主 `share/crag/kernels/v2/` 与 `store/crag/current` 对齐至 `4.0.0` 后，对运行中的 Anthropic KVM 槽位通过 `kin-slot-agent` `restart_crag` 热重载生效（默认维持 `co_located_256m`，`native_multisession` 按槽位显式启用）。

## 1.4.301 — 2026-11-30 · 修复 `dev` 上一直静默变红的 Gemini 维护守护进程导入测试（仅测试，运行时零改动）

- **测试夹具补上 `gemini_agy_patch.py`（#2256）**：`test/unit/gemini-maintenance-daemon-import.py` 的 2 个用例在 `dev` 上已经失败了好几天，却一直没人发现。
  - **根因**：夹具只往临时目录复制 `gemini_host_apparmor.py`，而 `gemini-maintenance.py` 第 34 行自 `6158144d2`（11-27，CRAGGemini 0.5.2）起还会导入同目录的 `gemini_agy_patch`。两个用例都先撞上 `ModuleNotFoundError: gemini_agy_patch`；第二个用例（缺 apparmor 时必须在导入阶段失败）还因为报错里没有 `gemini_host_apparmor` 而误判。该测试由 `gemini-sandbox-apparmor.test.mjs` 间接启动，不在 `test:ci`，所以没有被 CI 拦住。
  - **修复**：夹具始终复制 `gemini_agy_patch.py`，`include_apparmor` 只控制 apparmor 这一个同目录模块，共 +4 行，只改这一个测试文件。真实安装的 `RUNTIME_FILES` 本来就包含 `scripts/gemini_agy_patch.py`，所以这是夹具过时，不是产品缺陷。
- **验证与已知边界**：
  - 合并前：该测试基线 2 例失败，修复后 2/2 通过；`npm run test:ci` 224/224；相关包装测试（`gemini-sandbox-apparmor`、`gemini-maintenance`、`gemini-maintenance-egress`、`gemini-maintenance-install-contract`）13 例，12 通过、1 跳过、0 失败，先前红的 “Gemini maintenance runtime files, daemon -I import, and apparmor helper unit tests” 现在通过。
  - 手破（在 `/tmp` 副本上）：让“缺 apparmor”场景也暂存 apparmor，第二个用例变红；去掉本次新增的暂存，2 例都变红，等同基线。
  - **没有验证的**：没有逐个排查其他 `.py` 夹具有没有同样的复制清单缺口；这个测试仍不在 `test:ci`（配额 13/13），以后同类问题仍可能不被 CI 发现。
- 部署说明：运行时行为与 v1.4.300 完全一致，镜像内容只多了测试文件的 4 行；零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无前端改动；无需任何升级动作。

## 1.4.300 — 2026-11-30 · 数据库短暂故障恢复后，Codex 运行态会自动补写，不再一直留在内存里（外部贡献）

- **Codex 运行态写入 PG 失败后会自动重试（#2253，外部贡献 `DNAlec`）**：此前 `CodexRuntimeStore.flush()` 写入失败时，只把这批 ID 放回待写集合就结束，之后没有任何地方再安排下一次写入。闲置账号的额度、停放、刷新健康状态因此只留在内存里，要等下一次 `put()` 才会再试；按作者说明，PG 模式已不再把这些字段写进 `vm.json`，所以 PG 恢复后这些变化仍不会落库，控制面重启就会丢。
  - **自动重试**：在途写入结算后，如果待写集合还有 ID，就按原间隔重新安排一次写入（生产默认 1 秒）。重试用的是 `_scheduleFlush()`，它本来就带关闭判断，`stop()` 之后不会再排。错误日志仍然每 30 秒最多一条。
  - **`close()` 等在途写入**：`flush()` 先等已经在进行的那次写入，再判断待写集合是否为空。此前批次一旦被移出集合，`close()` 会因为“集合为空”直接返回，不等这次写入结束。
  - 测试：并入既有的 `test/unit/runtime-state.test.mjs`，新增 5 个用例（普通与关键写入的无新更新重试、连续失败不紧循环、在途失败后用最新状态重试、`stop()` 后不再重试、`close()` 等在途写入），不新增测试文件；作者说明其中 4 个在未修复基线上失败。
- **验证与已知边界**：
  - 作者：`npm run test:ci` 224/224；`runtime-state` 与调度器额度测试 24 例。
  - 发布前我在合入后的 `dev` 上独立验证：`npm run test:ci` 224/224；`runtime-state` 18、`pg-repos-parity` 4、`pg-redis-cache-e2e` 2，共 24 例，在本地真实 PG 18 + Redis 8 下全部通过、0 跳过。手破：去掉重试调度，3 例变红；把在途检查挪回“集合判空”之后，1 例变红；还原后 18/18，文件 sha256 与手破前一致。
  - 真实 PG 中断：在真实 PG 18 前放一个可开关的 TCP 转发，切断连接并拒绝新连接，中断期间不再调用 `put()`，然后恢复。基线（`origin/dev` 的 store）：恢复后 `dirty_count=1`，表里没有这一行；修复后：自动补写，读到 `used_5h_pct=91`。
  - **没有验证的 / 已知边界**：没有退避，固定按原间隔（生产 1 秒）重试，一个会确定性失败的批次会一直重试，但频率低、日志已节流；没有在 `ph24` 上验证；多实例同时遇到 PG 中断的场景没测；只跑了核心集和直接引用该 store 的 3 个测试文件，没跑全量单测。
- 部署说明：只改 1 个源文件 `src/lib/pool/codex-runtime-store.mjs`（控制面 Node），零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无前端改动；更新镜像或重启控制面即可生效。

## 1.4.299 — 2026-11-30 · 控制面重启或蓝绿切换后，遗留的 Codex 内核可以被安全回收（外部贡献）

- **新控制面发现并安全回收遗留的旧版 Codex 内核（#2234，外部贡献 `DNAlec`，合入时由维护者补了一个冲突修复）**：控制面重启或蓝绿切换后，上一个控制面留下的 Codex 内核不在新进程的 `starts` 里，二进制升级后仍会继续复用旧版本。另一处问题是，后台预热或管理入口并没有占用请求席位，却可能把别的请求的唯一占用误认成自己的，从而终止一条正在输出的流。
  - **回收条件**：只在本控制面是 leader、不处于蓝绿重叠的排空期、且没有其他请求在用这个内核时才回收；重叠期和存在其他请求时一律保留旧内核。也支持迁移没有 PID 文件、没有旧二进制摘要的老内核。
  - **怎么确认要杀的是对的进程**（新增 `scripts/codex-kernel-owner.py`，由 `codex-kernel-supervisor.mjs` 以 `execFile` 调用，不经 shell，参数只是项目内的 socket 与配置路径）：必须同时满足 UDS 监听的 inode 与目标 socket 一致、进程属于同一 UID、命令行里有完整的配置路径参数、并且恰好只有一个候选；通过后用 `pidfd` 发信号（先 `SIGTERM` 等 2 秒，再 `SIGKILL` 等 1 秒），拿到 `pidfd` 后还会再核对一次进程启动时间与归属，避免 PID 重用。**无法核实进程、或缺少 `pidfd` 时返回失败并保留原 socket**；健康检查超时或返回错误时也不会直接删除仍在监听的 socket。
  - **席位判断**：复用 #2223 的真实在途计数与现有 release 句柄，只给有效句柄增加私有身份校验（`ownsCodexKernelInFlight`）；协议入口传入自己的句柄，后台 `ensure` 不能扣除别人的占用。每个 VM 的 `ensure` 串行执行，并分别重新检查各调用者的占用资格，保留上游 config / health 缓存。独占控制面阶段会枚举本地 `vms/*/run/codex-kernel.json` 来发现遗留内核。
  - **合入时发现并修复的冲突**：该 PR 基于较旧的 `dev`，单独测试是绿的。#2228 之后 `handle-codex.mjs` 里的在途句柄变成了 `beginCodexHopObservability()` 返回的包装闭包，而 `ownsCodexKernelInFlight` 只认 `acquireCodexKernelInFlight()` 登记过的那个 `release`，文本合并没有冲突，但 `handle-codex-reliability` 27 例里 26 例失败；生产里表现为请求把自己也算成“其他请求”，遗留内核永远被判为忙而保留旧内核，新功能失效（偏安全的方向，不会误杀）。修法：包装闭包上挂 `kernelLease`（即登记过的 `release`），`ensure` 传 `releaseLocalInFlight.kernelLease`。
  - 测试：并入既有的 `test/unit/codex-kernel-client.test.mjs` 与 `handle-codex-reliability.test.mjs`，不新增测试文件；新增了对真实 UDS 进程的回归，覆盖旧控制器遗留内核、无摘要迁移、蓝绿重叠、持续输出期间单请求占用、并发 `ensure`、无效或已释放的句柄、空闲后升级、错误进程和不健康的监听 socket。
- **验证与已知边界**：
  - 作者与维护者在合并前跑过：`npm run test:ci` 13/13；Codex 相关 41 个测试文件 603 例通过、0 失败；对假 UDS 进程运行辅助脚本，配置路径或 socket 路径不匹配时都返回 `unverified_kernel_owner` 且进程保持存活；手破（去掉 `kernelLease` 传递）使 `handle-codex-reliability` 26 例失败。
  - 发布前我在合入后的 `dev` 上独立重跑：11 个 Codex 相关测试文件 172 例，171 通过、0 失败、1 跳过（需要真实 `kin-codex-kernel` 二进制的 loopback 用例）；手破（改回传包装闭包）复现 `pass 1 / fail 26`，还原后 27/27。
  - **没有验证的**：用真实 `kin-codex-kernel` 二进制做蓝绿切换、`SIGKILL` 升级路径的真机表现、`ph24` 灰度。该回收逻辑**只在 Linux 上生效**（依赖 `/proc` 与 `pidfd`，Python 3.9+）；不满足时返回失败并保留原 socket。
- 部署说明：含控制面（Node）改动与新增脚本 `scripts/codex-kernel-owner.py`（部署镜像本来就带 `python3`），零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无前端改动；更新镜像并重启 `vm2api` 生效。**升级后的行为变化**：没有二进制摘要的老内核会被视为过期，在“本控制面是 leader、无其他在途请求”的空闲时刻被重启一次。

## 1.4.298 — 2026-11-30 · Gemini 账号配置更新：校验失败或 host 失败不再改变归属，同账号配置请求串行（外部贡献）

- **Gemini 账号配置更新先校验、host 成功后才提交元数据，并按账号串行（#2233，外部贡献 `DNAlec`）**：此前两处问题——（1）账号 `PATCH` 在代理、供应商字段校验或 host 操作失败**之前**就写入 owner，请求返回 400 / 503 后账号归属仍被改变，`/supplier` 同样在拒绝供应商输入前更新 owner；（2）同一账号的并发配置请求会互相覆盖，异步回滚可能盖掉后续的人工暂停或偏好编辑。
  - `src/lib/gemini/routes.mjs`：先完整校验 owner、代理与供应商字段，再读现有环境，再执行变更；host 的代理绑定与并发设置都成功后才提交供应商标签、偏好与 owner。补上 `/supplier` 缺少的空白 owner 校验。
  - 修改 host 配置期间**临时暂停该账号调度**；失败后补偿恢复代理、并发与元数据；**补偿无法确认恢复时保留原归属并保持暂停**，不会让一个状态不明的账号继续接单。保留等待 host 期间调度器新写入的故障标记。
  - 同一账号的配置写入（主 `PATCH`、`/schedulable`、`/prefs` 等）按环境 id 串行，用先进先出的 Promise 链实现，`finally` 必定释放；聊天测试 `/test-chat`、终端 ticket `/terminal-ticket`、代理探测 `/proxy/probe` 不占配置锁。
  - 测试：新增 `test/unit/gemini-panel-atomic.test.mjs`（14 个用例，覆盖输入拒绝、host 失败、补偿回滚、回滚失败保持暂停、并发人工编辑）；作者先在未修复基线上复现了 9 个失败。
- **验证与已知边界**：
  - 发布前把 PR 合进最新 `dev`（含 v1.4.297，且与同样改了 `routes.mjs` 的 #2232 自动合并无冲突）后重跑：相关 9 个测试文件 118 例、`npm run test:ci` 13 个文件 224 例通过。手破两处：去掉串行使“进行中的 host 编辑不能覆盖后来的 PATCH / `/schedulable` / `/prefs`”3 个用例转红（11 过 3 败）；去掉“恢复不确定时保持暂停”使对应用例转红（13 过 1 败）；还原后均为 14/14。
  - **用例用的是桩 host，不是真实 host 的行为**；真实 host 上代理绑定失败与补偿的实际表现没有验证。
  - 同账号配置请求现在会排队：host 调用很慢时，同一账号的后续配置请求要等前一个完成，面板响应时间会变长，长时间排队的情形没有测过。未在 `ph24` 灰度。
- 部署说明：仅控制面（Node）改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无脚本与前端改动；更新镜像并重启 `vm2api` 生效。

## 1.4.297 — 2026-11-30 · Gemini 错误的重试控制字段与 worker 身份不再在 host 与 SSE 路径上丢失（外部贡献）

> 本版合并发布 2 个改动（#2229、#2231）。#2229 在本版发版 PR 等 CI 期间合入 `dev`，已无法拆开；`main` 只接受 `dev -> main` 的普通合并，所以合成一版。

- **Gemini host 的错误信封保留 `worker_code` / `retryable` / `failoverable` / `upstream_status`（#2229，外部贡献 `DNAlec`）**：此前 Python host 的 resident 与 shard `/infer` 错误路径只返回归一化后的错误码，丢掉了 NativeFailure 携带的重试限制与原始 worker 错误码，直连客户端映射时 worker 身份也随之丢失。`partial_output_nonretryable` 因此可能被重新调度到其他账号，后续请求还会复用已损坏的会话。公开错误码不变。
  - `scripts/gemini-host.py`：两条 host 路径以及实际的 HTTP 序列化器把这四个字段透传出去，**只输出合法的可选值**（`worker_code` 为非空字符串、`retryable` / `failoverable` 为布尔、`upstream_status` 为 400–599 的整数），其余一律不输出。
  - `src/lib/gemini/direct-client.mjs`、`src/lib/gemini/scheduler.mjs`、`src/lib/protocol/gemini-convert.mjs`：Node 侧的 JSON 与 SSE 错误映射保留原始 `worker_code`，使现有的“损坏会话失效”逻辑继续生效；同一失败不再重放，下一次调用会建立新的会话。
  - 测试：既有的 `test/unit/gemini-session-conflict.test.mjs` 新增用例，并新增夹具脚本 `test/fixtures/gemini-host-error-envelope.py`（用真实 host 的序列化器生成 resident 与 shard 两类错误信封，再交给调度器的 JSON / SSE 接收路径验证；测试里以固定参数 `python3 -B` 运行它，不新增测试文件）。作者先在未修复的 `dev` 上复现了失败。
- **SSE 错误帧的重试控制字段支持从嵌套的 `details` 对象读取（#2231，外部贡献 `DNAlec`）**：v1.4.291（#2208）建立了内核错误里 `retryable` / `failoverable` 的契约，`geminiErrorControlFields` 此前只读顶层与 `inner`（嵌套的 `error`）这两处；内核把这两个字段放在 `details` 对象下输出时，会被当作没有给出而丢失，调度器随后回到缺省的“可重试、可换号”行为。
  - `src/lib/protocol/gemini-convert.mjs`：`geminiErrorControlFields` 新增回退——顶层与 `inner` 都取不到布尔值时，再取 `details`（`inner.details` 优先，其次 `outer.details`）里的 `retryable` / `failoverable`，只接受布尔值。**只在原先得到 `undefined` 的位置增加回退，已有取值路径与优先级不变**，所以内核不带 `details` 时行为与 v1.4.296 相同。
  - 测试并入既有的 `test/unit/gemini-session-conflict.test.mjs`（新增 1 个用例，不新增测试文件）：断言转换后的 SSE 保留嵌套的重试控制字段及其优先级。
- **验证与已知边界**：
  - 发布前在合入这两个改动之后的 `dev` 上重跑：Gemini 关联 19 个测试文件 306 例、`npm run test:ci` 13 个文件 224 例、4 个 Python host 测试（`gemini-host-shards`、`gemini-host-license-align`、`gemini-host-native-smoke`、`gemini-host-evidence`）全部通过。手破：去掉 #2231 的 `details` 回退，新用例转红（11 过 1 败）；去掉 host 序列化器里 `worker_code` 的透传，#2229 的夹具用例转红（12 过 1 败）；两处还原后 `gemini-session-conflict.test.mjs` 均为 13/13。
  - #2231 的用例用的是构造的 SSE 错误帧，**不是真实内核输出**；现役 0.5.7 内核是否会在 `details` 里带这些字段没有验证。#2229 的夹具用真实 host 的序列化器生成错误信封，但没有接真实 Gemini 账号与内核；两者都未在 `ph24` 灰度。
- 部署说明：含控制面（Node）与 `scripts/gemini-host.py` 改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无前端改动；更新镜像并重启 `vm2api` 生效。**Gemini host 服务需与控制面一起更新并重启**（#2229 改了 host 的错误信封，新增字段只在两端都升级后才完整生效。按代码，这些新字段都是可选的、读取时带类型判断，新旧混搭时应当只是缺少这些字段而不报错，但我没有实际做过新旧混搭的测试）。

## 1.4.296 — 2026-11-30 · CRAG 宿主额度“暂时核对不了”（`usage_unverified`）时换一个槽继续，不再直接返回 403（外部贡献）

- **`license_crag_host_usage_unverified` 在请求尚未打到上游时改为换槽重试，不再直接 403（#2239，外部贡献 `panjinhe`）**：这个错误是瞬态的——宿主授权（entitlement）刚被重写，或槽位授权同步与本次准入撞在一起时，`admitOnce` 在 `publishClusterBinding` / `publishKvmBinding` 之后重读授权，前后对不上就会报，订阅层本身已把它标成可重试。但 `classifyUpstreamResult` 把它和 `license_expired`、`license_invalid` 一起归为 `scope: request, action: stop`，于是一个不到一秒的竞态窗口直接变成回给客户端的 403，而且不换槽。作者给出的生产现象：一个健康的 docker CRAG 槽上出现单次 403，`attempt_count=1`、该次尝试 1.26 秒、同一个槽前后的请求都是 200，最近一周出现 3 次。
  - `src/lib/pool/upstream-error-policy.mjs`：`license_crag_host_usage_unverified` 与已有的 `license_crag_host_over_quota` 走同一分支——**仅当 `upstreamExecutions === 0` 且 `!committed`**（还没打到上游、也没开始回数据）时，返回 `continueWithoutCooldown({ scope: 'worker', retrySameAccount: false })`，换一个槽继续且**不给原槽冷却**；已经执行过上游或已开始回数据的请求仍然 stop。
  - 测试并入既有的 `test/unit/upstream-error-policy.test.mjs` 与 `test/unit/failover-runner.test.mjs`（不新增测试文件）：两种错误码都会换槽；`committed` 与 `upstreamExecutions: 1` 时仍 stop；故障切换用例中 vm-01 被拒后切到 vm-02 成功且不冷却。
- **验证与已知边界**：
  - 发布前把 PR 合进最新 `dev`（含 v1.4.295）后重跑：号池 / 故障转移 / CRAG 相关 8 个测试文件 368 例、`npm run test:ci` 13 个文件 224 例通过；手破（去掉新增的 `license_crag_host_usage_unverified` 条件）使 2 个用例转红（173 过 2 败），还原后 175/175。
  - 作者的生产现象是修复前的证据，不是修复后的实测；用例用桩模拟 `usage_unverified` 后换槽，未接真实 CRAG 宿主，未在 `ph24` 灰度。
  - **未单独验证的路径**：宿主级授权问题持续存在、所有槽都返回 `usage_unverified` 时，会逐个换槽直到用尽重试预算后再返回错误。
- 部署说明：仅控制面（Node）改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无脚本与前端改动；更新镜像并重启 `vm2api` 生效。

## 1.4.295 — 2026-11-30 · Gemini 账号重新导入时，旧环境删除失败不再丢掉租户归属（外部贡献）

- **重新导入 Gemini 账号替换旧环境时，删除失败不再清掉旧 owner、让仍存活的租户账号变成平台账号（#2232，外部贡献 `DNAlec`）**：此前旧环境的 host `delete` 失败仍返回 200，并把旧 owner、调度偏好、供应商标签全部删掉；仍然存活的租户账号因此可能作为平台账号恢复调度，租户隔离被破坏。
  - `src/lib/gemini/routes.mjs`：新环境创建后**先暂停调度**并继承旧环境的 owner、偏好与供应商标签；只有旧环境的 seat 释放（仅 OAuth 账号，API Key 账号跳过）与 host `delete` 都成功后，才清理旧元数据并把新环境恢复到原调度偏好。任何一步失败，请求返回错误而不是 200。
  - 失败时的补偿：只在 host `get` 确认**旧环境仍然存在**之后，才补偿删除新环境并清掉它的归属、偏好、供应商标签与调度限制；`delete` 响应丢失这类无法确认的情形不再删除新环境，避免把唯一剩下的副本也删掉，新环境保持原租户归属并保持暂停，留给后续检查。
  - OAuth 账号在 seat 已释放而替换失败时，会重新读取 host 的最新授权状态再尝试恢复旧 seat（`ensureEnvironmentSeat`），避免释放前那份仍有效的授权快照阻止重新绑定；旧环境已被删除时不再重新绑定。
  - 测试：新增 `test/unit/gemini-import-isolation.test.mjs`（6 个用例，覆盖导入失败、补偿失败、响应丢失、OAuth seat 恢复）；作者先在未修复基线上复现了 4 失败，补丁前后分别 5/5、6/6。
- **验证与已知边界**：
  - 发布前把 PR 合进最新 `dev`（含 v1.4.294）后重跑：6 个相关测试文件 41 例、`npm run test:ci` 13 个文件 224 例通过；手破（让补偿删除不再等待“旧环境仍存在”的确认）使其中 2 个用例转红（4 过 2 败），还原后 6/6。
  - **用例用的是桩 host 与 CRAG 订阅桩，不是真实 host 的行为**；真实 host 上 `delete` 失败与响应丢失的实际表现没有验证，未在 `ph24` 灰度。
- 部署说明：仅控制面（Node）改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无脚本与前端改动；更新镜像并重启 `vm2api` 生效。

## 1.4.294 — 2026-11-30 · Codex PG 18 + Redis 8 优化 Phase C（分布式 OAuth 刷新锁与集群并发/RPM 观测）、Gemini 非可重试会话冲突不再重放（含外部贡献）

> 本版合并发布 `dev` 上 v1.4.293 之后合入的两个改动（#2230 与 #2228）。#2228 在发版 PR #2238 合并前合入 `dev`，因此与 #2230 一同收口进 1.4.294。

- **Codex PG 18 + Redis 8 优化 Phase C：分布式 OAuth 刷新锁、集群级 Codex `inflight`/`rpm` 观测与权威遥测防覆盖（#2228）**：
  - `src/lib/cache/cache-client.mjs` 与 `src/lib/cache/dashboard-cache.mjs`：在 `MultiTierCacheClient` 上收口 SSOT 分布式锁原语（`acquireDistributedLock` / `releaseDistributedLock` / `renewDistributedLock`，基于 Redis `SET NX PX` + 抖动等待循环 + 属主校验 Lua 释放/续约，无 Redis 时退化为进程内锁）；`DashboardCache` 移除重复 Lua 脚本改为直接委托。引入 `sawContention` 标记：一旦观察到对端持锁争用，等待期间再遇瞬态 Redis 命令超时/报错保持 fail-closed，不再回退为本地锁。
  - `src/lib/oauth/oauth-credentials.mjs`、`src/lib/oauth/openai-quota.mjs`、`src/lib/protocol/handle-codex.mjs`、`src/lib/admin/panel-routes.mjs`：`withCredentialRefreshLock` 对 `codex:*` 键升级为先本地串行、再抢占 Redis 分布式锁 `lock:oauth_refresh:codex:{vmId}`（默认 30s TTL / 25s 等待 / 半周期续约），原始 OAuth 令牌仍只保存在本地 `vms/<id>/codex-credentials.json`（不入 PG）。Redis 离线/初始不可达时 fail-open；Redis 健康且确认对端仍持锁超过等待时间（或争用后瞬态报错）时 fail-closed 抛出可重试 `oauth_refresh_lock_busy`，避免多实例并行消耗一次性 OpenAI refresh token 导致整槽 `oauth_revoked`。三处调用方均承接该错误：锁内/超时后优先采用对端新票，否则 quota 轮换返回非结构化 503、search 返回空串触发换槽、面板手动刷新返回 `409 refresh_in_progress`。
  - `src/lib/cache/concurrency-cache.mjs`、`src/lib/protocol/handle-codex.mjs`、`src/lib/admin/panel-api.mjs`：`ConcurrencyCache` 新增非阻塞分钟桶 RPM 观测与批量读取（`recordRpmObservation` / `getBatchRpmCounts` / `peekLocalRpm` / `peekLocalConcurrency`）。`handleCodexProtocol`、`handleCodexSearch`、`handleCodexImages` 三条路径非阻塞镜像在途槽位（ZSET + Redis `TIME` 自动过期，释放链在 acquire 后防止快跳槽泄漏）与分钟桶 RPM；Rust `kin-scheduler` 仍是唯一调度准入权威。`buildDashboard`、`buildVmList`、`buildVmDetail`、`snapshotAccountPool` 并行批量预取 Codex 集群 `inflight` 与 `rpm`，消除单实例 `openai-account-runtime` 恒 0 盲区。
  - `src/lib/transport/scheduler-client.mjs`：直接调用权威全量 `pushTelemetry()` 时清除 `#pendingTelemetry` 中同 `node_key` 的过期增量条目，并等待已在途的 `flushTelemetry()` 完成，避免旧的节流遥测（如前一次 429 停放）晚到覆盖更新后的全量遥测。
  - 测试并入既有的 `test/unit/pg-redis-cache-e2e.test.mjs` 与 `test/unit/panel-node-cooldown.test.mjs`（0 新增测试文件）：覆盖真实 Redis 8 双实例 OAuth 锁串行、属主校验、争用 fail-closed、争用后瞬态报错 fail-closed、断连 fail-open、`DashboardCache` 锁委托、双实例集群 `inflight`/`rpm` 聚合与面板视图展示。
- **`retryable:false` 的会话冲突不再触发同账号重放（#2230，外部贡献 `DNAlec`）**：Gemini 调度器遇到 `gemini_session_conflict` 时，会在同一账号上把请求重放一次（`sessionConflictRetried`）。此前这条恢复路径只排除了 `partial_output_nonretryable`，没有看内核给出的 `retryable` 字段，所以内核明确标记为不可重试的冲突（例如 `409 tool_continuation_aborted`，`retryable:false`、`failoverable:false`）也会被原样重放，可能重复一次已经出错的续接轮。
  - `src/lib/gemini/scheduler.mjs`：`canSessionConflictRetry` 增加 `failure?.retryable !== false`。`retryable` 缺省（`undefined`）时 `!== false` 为真，**旧行为不变**；只有内核显式给出 `retryable:false` 才跳过重放。`partial_output_nonretryable` 的原有排除、损坏会话绑定的清理（`invalidateConversationBinding`）不变。
  - 测试并入既有的 `test/unit/gemini-session-conflict.test.mjs`（新增 1 个用例，不新增测试文件）：桩 host 返回 `409 tool_continuation_aborted`（`retryable:false`、`failoverable:false`），断言只发 1 次推理请求，错误码仍为 `gemini_session_conflict` 且 `retryable === false`。
- **验证与已知边界**：
  - #2228 在真实 Docker PostgreSQL 18.7 + Redis 8.12.0 与编译版 Rust `kin-scheduler` 上验证通过：`pg-redis-cache-e2e`（4/4）、`pg-integration`、`pg-repos-parity`、`sqlite-to-pg-migration` 共 12/12 通过、0 跳过；17 个 Codex/缓存/OAuth/面板套件 254/254 + `responses-ws` 28/28、`npm run test:ci` 13/13 通过；手破验证（临时绕过分布式锁）使双实例 OAuth 串行用例转红（`maxActive=2 !== 1`），还原后 4/4 通过。GitHub Actions `ci`、`changes` 与 Cursor 安全复查全部通过（最终提交 `7a7fb8179` 零告警）。
  - #2230 发布前已在合并后的 `dev`（含 v1.4.293）上验证：该测试文件 11/11、Gemini 关联 19 个文件 304 例、`npm run test:ci` 13 个文件 224 例通过；手破（删掉新增的 `retryable !== false` 条件）使新用例转红（10 过 1 败），还原后通过。
  - **已知边界**：#2230 用例用的是桩 host，现役 0.5.7 内核未必在 409 上带 `retryable:false`，需等内核输出该字段后生效；#2228 与 #2230 均未在 `ph24` 灰度或接真实线上多实例流量。
- 部署说明：仅控制面（Node）改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无脚本与前端改动；更新镜像并重启 `vm2api` 生效。回退：单次 `git revert` 对应提交即可，所有 Redis 观测与锁在无 Redis 环境下自动退化为本地行为。

## 1.4.293 — 2026-11-30 · Codex PG 18 + Redis 8 优化 Phase B：新增 `codex_slot_runtime` 运行态表与 Redis 镜像，PG 模式下热路径不再写 `vms/<id>.json`

- **新增 Codex 运行态存储 `codex_slot_runtime`（#2227，Phase B）**：把 Codex 虚拟机的高频运行态（额度与窗口、停放、刷新健康）从静态的 `vms/<id>.json` 与只服务 Claude 的 `accounts` 表中拆出来，放进专用表。
  - 迁移：PG `013_codex_slot_runtime.sql`、SQLite `074_codex_slot_runtime.sql`，**纯增量**（`CREATE TABLE IF NOT EXISTS` 加 2 个部分索引），不碰既有表；表里**不存 OAuth 令牌**，令牌仍只在 `vms/<id>/codex-credentials.json`，由 `kin-codex-kernel` 的 CAS 持有。
  - `CodexRuntimeRepo`（`src/lib/db/repos/codex-runtime-repo.mjs`）：异步 PG 读取 `listAllCodexRuntimeAsync`，21 个参数的单调 `UNNEST` 批量 upsert（`upsertCodexRuntimeBatchPgAsync`），写入前严格去除令牌字段。
  - `CodexRuntimeStore`（`src/lib/pool/codex-runtime-store.mjs`）：O(1) 的 L1 Map；Redis `quota:codex:<vmId>` 二级镜像（非阻塞）；PG 模式下 1 秒一批的 `UNNEST` 写后合并；停放、429 等关键状态变化立即刷盘，并经 `sched:` Pub/Sub 向其他实例广播；启动时从 `vms/*.json` 与非机密身份信息回填；备份恢复时通过 `registerLocalCacheClearer` 清缓存保持一致。
  - 接入 `vm-registry.mjs`、`codex-slot.mjs`、`handle-codex.mjs`、`vm-rename.mjs`、`vm-db-sync.mjs`、`server.mjs`、`cache/index.mjs`、`database-metrics.mjs`：PG 模式下 Codex 热路径对 `vms/<id>.json` 的写入为 0，停放 / 429 时通过 `enqueueCodexVmTelemetry` 立即推送遥测。
- **调度运行时在 PG 模式下改为异步查询（#2227）**：`SchedulerSnapshotCache` 新增 `byCodexRuntimeByVmId`；`SchedulerRuntime` 的 `syncConfigNow`、`#buildBootstrapPayload`、`deleteSticky`、`risk_audit_policy` 改走异步 `pgPool`（主线程 0 次 `Atomics.wait`），并修复 `buildConfigSnapshot` 里 Codex 的 `plan_tier` 投影。`scripts/migrate-sqlite-to-pg.mjs`（`MIGRATION_TABLES`）与 `scripts/seed-mock-sqlite.mjs` 同步，SQLite → PG 迁移覆盖新表。
- **验证与已知边界**：
  - 作者在真实 Docker PostgreSQL 18.7 + Redis 8.12.0 上跑过：`sqlite-to-pg-migration` 5/5（含 39 张表全量迁移与幂等）、`pg-repos-parity` + `pg-integration` 3/3、`pg-redis-cache-e2e` 3/3（含两个实例经 PG + Redis Pub/Sub 传播关键停放，654ms）；12 个 Codex / 运行态 / 调度 / VM 套件 176/176、`npm run test:ci` 13/13；手破（让 `shouldBypassVmJsonHotWrite()` 恒返回 `false`）使 `runtime-state` 的“PG 热路径对 `vms/<id>.json` 写入为 0”用例转红。
  - 发布时我核对了两个迁移 SQL（无 DROP / ALTER 既有表 / DELETE / UPDATE，编号 013 / 074 与现有连续），**没有在合并后的 `dev` 上独立重跑上述测试**，也没有跑真实 PG 升级路径（从已有库升级到 013）。
  - Phase C（分布式 OAuth 刷新锁、Redis 侧 Codex 并发观测）尚未做；未部署 `ph24`。
- 部署说明：**含数据库迁移**（仅新增 `codex_slot_runtime` 表与 2 个部分索引，`IF NOT EXISTS` 可重复执行），升级重启时自动应用；零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更；更新镜像并重启 `vm2api` 生效。回退：整体 revert 该提交即可，已建的新表会被忽略，无需回滚迁移。PG 模式下 Codex 热路径不再写 `vms/<id>.json`。

## 1.4.292 — 2026-11-30 · Codex 热路径缓存与内核回收不杀在途流、虚拟机列表批量操作、新建与导入的默认值预选（含外部贡献）

> 本版合并发布 `dev` 上 v1.4.291 之后连续合入的 4 个改动（#2223、#2219、#2220、#2225）。它们在发版前已先后合入 `dev`，无法再拆开；`main` 只接受 `dev -> main` 的普通合并，所以只能合成一版。

- **Codex 热路径缓存、内核回收不再杀掉在途流，并对齐 PG 下的虚拟机镜像与冷却（#2223，Phase A，零 DDL）**：
  - `writeCodexKernelConfig` 缓存序列化后的内容（`configWriteCache`），`ensureCodexKernel` 的健康探测加 5 秒 TTL 缓存，并在二进制被替换（`statSync` 即时检查）、传输错误或进程退出时立即失效，去掉每一跳重复的磁盘写和 `/internal/health` UDS 往返。
  - 新增对本机 Codex 内核真实在途并发的计数（`acquireCodexKernelInFlight` / `getCodexKernelInFlight`），覆盖 `handle-codex.mjs` 与 `codex-kernel-client.mjs`；`codex-kernel-supervisor.mjs` 的主动 / 惰性回收按“真实在途”与原有信号取较大值判断，不会在仍有流进行时杀掉内核。此前只看 `openAIRuntimeSignals(vmId).inFlight`，内核上仍有流而该信号为 0 时（回归用例复现）会被回收。面板同时展示 Codex 的实时在途数。
  - `vms-repo.mjs` 收口 `buildSafeVmRowParams` 为单一来源，Codex 虚拟机行补齐 `email`、`org_uuid`、`oauth_expires_at`、`oauth_source`，并通过 `stripCodexSecrets` 去掉原始令牌。
  - PG 模式新增异步 `refreshActiveNodePenaltiesAsync`（2 秒 L1 缓存，PG 模式下不再 `Atomics.wait`）与异步 `unrestNode` 删除；`activeNodePenalties()`、`panel-api.mjs` 与 `needsStaleCodexCreditsRefresh()` 暴露 `codex_vm` 冷却。
  - **已知边界**：PG 相关路径只在 SQLite 与模拟的异步 `pgPool` 上测过，**没有在真实 PostgreSQL 18 + Redis 8 上做端到端验证**（作者明确推迟到后续阶段）；本阶段无 DDL、无 Redis 键变化，回退是整体 revert 单个提交。未部署 `ph24`。
- **虚拟机列表与机架视图支持批量操作（#2219，外部贡献 `Niutopia`，纯前端）**：多选后可批量恢复冷却 / 熔断、启用调度、停用调度、重置、删除。逐台调用服务端已有接口，权限仍由服务端校验，不新增后端路径。
  - 安全设计：重置与删除需输入 `RESET N` / `DELETE N` 确认短语；重置与删除串行执行，恢复与启停调度并发 3；按动作把选中项分为可执行与自动跳过（附原因）；删除范围含全局活跃槽时先切走活跃槽，切换失败则整批中止、不强删；`force` 只对用户勾选且确属“节点不可达”的普通槽生效；可中途停止剩余项，逐项显示结果与警告（例如 CRAG 额度待回收、节点不可达未清理容器）。
  - **已知边界**：只有单测、类型检查与构建层面的验证，没有渲染真实面板、没有对真实虚拟机批量重置或删除，也没有看移动端与暗色下的呈现；与 AFO 模式（v1.4.290）同在列表页，自动合并无冲突但未做同屏交互验证。
- **新建与导入虚拟机支持默认平台、数据面、系统、区域与语言（#2220，外部贡献 `Niutopia`）**：`routing.vm` 新增 `default_platform`（`anthropic` / `openai`）、`default_dataplane`（`wrap` / `crag`）、`default_kernel`（`ubuntu-24.04` / `debian-12` / `archlinux` / `fedora-41` / `crag-debian13`，`debian-13` 归一为 `crag-debian13`）、`default_region`（`auto` / `us-west` / `us-central` / `us-east` / `eu-west` / `ap-east` / `ap-southeast`）、`default_locale`（`en_US.UTF-8` / `zh_CN.UTF-8` / `ja_JP.UTF-8` / `C.UTF-8`），在 `src/lib/vm/machine-spec.mjs` 做归一化与严格校验，缺省按各自默认值归一。
  - 跨字段约束前后端一致：`openai` 平台把 `crag` / `crag-debian13` 退回 `wrap` / `ubuntu-24.04`；`crag-debian13` 锁定 `default_dataplane` 为 `crag`；非法补丁返回 400。
  - 规格页新增折叠区“默认平台与内核”“默认系统与环境”及右栏“新建 / 导入默认预选”摘要；新建与导入（导入流程第一步）通过 `useCreateVmDraft` 预选这 5 个默认值。目标宿主不支持 CRAG 时回退 `cli-node` / `ubuntu-24.04`。`POST /api/panel/vms/create` 省略字段时的行为不变。
  - **已知边界**：作者在编译产物上做过暗色目视验证，我方没有复现渲染。
- **合并 `vm-list-table.tsx` 里对 `@/lib/gemini-account-status` 的重复导入（#2225）**：#2214 合入后该文件同时存在两条导入，触发 eslint `no-duplicate-imports`（web CI 不跑 eslint，所以一直没被发现）。现合并为一条，导入的 7 个符号不变，仅按字母序排列，无行为变化。`dev` 上另有 16 个历史遗留的 eslint 错误（13 个 `no-restricted-imports` 分层规则、2 个 `exhaustive-deps`、1 个 `preserve-manual-memoization`）不在本次范围，是否把 eslint 纳入 CI 另议。
- 部署说明：含控制面（Node）与前端改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、无脚本改动；更新镜像并重启 `vm2api` 生效。已有 `routing.vm` 缺少新键时按默认值归一化，无需手动迁移。

## 1.4.291 — 2026-11-30 · CRAGGemini 错误契约封闭：未登记的 400 / 413 / 422 不再熔断与换号，会话绑定改为滚动 1800s，缓存读不再双计

- **未登记的 400 / 413 / 422 不再跌成 502，也不再触发熔断与跨号换号（#2208）**：CRAGGemini 内核返回的未登记校验错误码（如 `unsupported_field`、`invalid_messages`、`prompt_part_too_long`、`unsupported_media_type`）此前在 `direct-client.mjs`、`scheduler.mjs`、`gemini_host_native.py` 三处都落成 `502 gemini_inference_failed`，被计入 `unitCircuit` 并触发换号；建流前的 HTTP 错误与流内 SSE `error` 帧各有一套不完整的映射，内核给出的 `retryable` / `failoverable` 也被丢弃。
  - `direct-client.mjs` 的 `mapCragWorkerError` 与 `gemini_host_native.py` 的 `_map_worker_error` 现逐分支镜像同一份封闭错误字典：校验类 400 → `400 gemini_invalid_request`，`request_size` → 413，通用 `400 / 413 / 422` 兜底 → `gemini_invalid_request`（`retryable=false`、`failoverable=false`、不熔断）；`acp_models_uninitialized` → 502 可换号，`acp_builtin_tool_denied` → 502 不换号不熔断；无 `upstream_status` 的 403 账号类字面码稳定返回 403；`429 QUOTA_EXHAUSTED` / `INSUFFICIENT_G1_CREDITS_BALANCE` 缺省 `retryable=false`、`failoverable=true`。
  - `extractCragErrorFields` 读取顶层、嵌套 `error`、`details` 里的布尔 `retryable` / `failoverable`；`scheduler.mjs` 的 `/infer` HTTP 错误与两条流内 SSE 错误路径统一经 `buildMappedInferFailure` / `mapStreamFailure` 收口。`failoverable=false` 或 400 / 413 / 422 永不 `recordFailure`、永不 `switchNode`；`failoverable=true` 且未出首字节才换号；`retryable=false` 跳过同号重试。**内核没有带这些字段时保持旧行为。**
  - `partial_output_nonretryable` 不再被当作会话冲突：首字节前不再自动 `_r1` 同号重发（此前可能重放已产生副作用的部分输出），并清理损坏的会话绑定。
- **会话 / 响应 ID 绑定改为滚动 1800s、逐条 LRU 淘汰，不再整表清空（#2208）**：`outboundConversationMemory` / `toolContinuationBindings` 满额时此前直接 `Map.clear()`，一次溢出就清掉全部 4096 / 2048 条绑定；`CONV_MEMORY` / `RESPONSE_ID` 绑定的 TTL 为 24 小时且命中不续期，与内核 `session_idle_ttl_secs=600`、sticky `ttl_seconds=3600` 三处不一致。现两者对齐 1800s，命中即续期并按访问序维护，满额先清过期项再逐条淘汰最久未访问项；`routing-config` 默认 `session_idle_ttl_secs=1800`、`sticky.ttl_seconds=1800`，`gemini-host.py` 的 `NATIVE_SESSION_TTL` / `sticky_ttl_secs` 同步；`TOOL_CONTINUATION_TTL_MS` 仍为 10 分钟（只改为命中续期加 LRU）。
- **缓存读不再双倍扣减，补上缓存写计量（#2208）**：`releaseLease` 的 `tokens_used` 此前同时累加同义键 `cache_read_tokens` 与 `cache_read_input_tokens`，缓存读被计两次；`cache_creation_input_tokens` 完全没有提取。现只计一次缓存读（`cache_read_input_tokens ?? cache_read_tokens`），并在 `usageFromProviderResult`、`normalizeGeminiUsage`、透传的 `usageMetadata`、`provider_result` 解码与 `toAnthropicUsage` 补齐 `cache_creation_input_tokens`（兼容 `cachedWriteTokens`，缺省 0）。
- **host 按能力位写配置，内核扩展能力位不再被丢弃（#2208）**：`normalizeTargetCapabilities` 此前只保留 3 个硬编码键，现除校验 `internal_wire_protocols` 外透传 `acp_admission_v1`、`error_contract_v2`、`acp_process_per_session_v1` 等扩展能力位。`gemini-host.py` 向 `kernel.json`、`PUT /internal/v1/policy`、`POST /internal/v1/accounts` 写入新键时，按 `KERNEL_BASE_CONFIG_FIELDS` / `KERNEL_BASE_POLICY_PATCH_FIELDS` / `ACCOUNT_BINDING_BASE_FIELDS` 白名单、manifest 能力位（`account_rules_v1`、`acp_process_per_session_v1`）与 `payload_version < (0,4,5,1)` 三重守门，避免向 `deny_unknown_fields` 的 0.5.7 内核写入未知键导致启动失败；400 / 413 / 422 / 499 这类客户端请求错不再计入 daemon 健康失败。`scripts/verify-craggemini-sessions.mjs` 的会话格式校验改为 `^cs_[a-f0-9]{24}(?:_r\d+)?$`（原来校验的是已废弃的 `gc_<24hex>`）。
- **验证与已知边界**：
  - 发布前把 #2208 合进最新 `dev`（含 v1.4.290 与同样改了 `scheduler.mjs` 的 #2214）后重跑：Gemini 关联 19 个测试文件 303 例、`npm run test:ci` 13 个文件 224 例、4 个 Python 测试均通过；手破（禁用 `direct-client.mjs` 的 400 / 413 / 422 兜底）使 `gemini-scheduling-status` 的 `Step 2 guard` 用例转红，还原后通过。
  - 内核侧输出 `retryable` / `failoverable` 与新错误码（Step 3，在内核仓）尚未落地，本版依靠“字段缺省保持旧行为”兼容现役 0.5.7；入站四协议统一整流（Step 4）延后。
  - 作者的 48 例五进程本地回环 Replay 用的是 antigravity-cli-proxy PR #28 分支 `89c8628` 配对内核，不是现役 0.5.7。在现役 0.5.7 上仍有两项待内核收口：`messages/upstream-partial-event` 仍按 `upstream_http (retryable: true)` 重试（3 次尝试、1 次换号）；`agy 1.5.9` 在前置 3 秒纯 SSE 心跳后不吐 chunk，会 `first_byte_timeout` 返回 504（两者都不熔断）。
  - 未在 `ph24` 灰度，未接真实 Gemini 账号。
- 部署说明：含控制面（Node）与 `scripts/gemini-host.py`、`scripts/gemini_host_native.py`、`scripts/verify-craggemini-sessions.mjs` 改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更、零 `web/` 变更；更新镜像并重启 `vm2api` 生效，Gemini host 服务需一起更新并重启。注意会话记忆与响应 ID 绑定的有效期由 24 小时改为滚动 1800 秒：空闲超过 30 分钟的会话续接会回到新会话，依赖更长续接窗口的客户端需知悉。

## 1.4.290 — 2026-11-29 · AFO 后端模式与 crag-debian13 KVM 默认、Gemini 面板状态拆分、原生工具契约校验与多项修复（含外部贡献）

> 本版为积压合并发布：自 v1.4.287 起已陆续合入 `dev` 的 12 个改动合成一版（hotfix v1.4.288 / v1.4.289 已单独发布）。此后每个功能或修复单独发一版。

- **AFO 后端模式、供应商标记与 `crag-debian13` KVM 默认（#2210）**：新增低冲突模块 `src/lib/afo/{backend-mode,supplier-tags,integration-ext,gemini-mock}.mjs` 与 `web/src/features/afo/*`，零数据库迁移（基于 `SettingsRepo`，SQLite 与 PG18 一致）。
  - `VM2API_BACKEND_MODE=standalone|afo`，**默认 `standalone`，不改变现有行为**；`GET/PATCH/PUT /afo/mode` 可在运行时切换，并在 `/api/panel/me`、`/api/integration/v1/{ping,overview}`、`/vms/create-options` 暴露当前模式。`afo` 模式下创建 Anthropic 槽默认 `crag-debian13` + `crag` 数据面；`default_anthropic_runtime=auto` 仅在本机有 `crag-debian13` EROFS 资产且 KVM 探测通过时选 KVM。
  - 修复委托请求的 CRAG 席位自动绑定、显式代理的属主校验与平台代理回落、外部 `owner_user_id` 与 `PATCH /vms/:id`。
  - VM 与 Gemini 环境的统一供应商归属标记（`PATCH …/:id/supplier`、`?supplier_id=` 筛选、`GET /suppliers`），前端增加 `BackendModeBanner`、`SupplierBadge`、`SupplierTagDialog`、`SupplierFilterSelect`、`GeminiMockBadge`。
  - 修复 `GET /api/panel/gemini/environments/:id` 404，补齐 Gemini 环境的 `POST /:id/import`、`PATCH /:id`，并提供**默认关闭**的实验性 `gemini_mock`（响应带 `mock: true, experimental: true`）。
  - **KVM 沙箱放行 `AF_VSOCK`（`4f36dcb1e`）**：启用 vhost-vsock 的本机 `kin-kvm` 容器里，`socat` 用 `socket(AF_VSOCK)` 桥接 `agent.sock` / `kernel.sock`，被 Docker 默认 seccomp（`EPERM`）与宿主 AppArmor `docker-default`（`EACCES`）拦下。现新增 `src/lib/vm/kvm-vsock-seccomp.json`（Docker 默认策略 + 放行 `AF_VSOCK`），宿主启用 AppArmor 时追加 `apparmor=unconfined`，并透传 `/dev/vsock`；缺少这些选项的既有 vsock KVM 容器会在下次启动或热重载时重建，legacy / TCG / 非 vsock 槽不变。同提交让面板 test-chat 的回环地址遵循显式 `HOST`，不再写死 `127.0.0.1`。
  - **已知边界**：真实使用只在独立 staging KVM 宿主验证，未在 `ph24` 灰度；`apparmor=unconfined` 放宽了该容器的 AppArmor 约束（`cap-drop ALL`、6 个 cap 与 `no-new-privileges` 保留）；远程集群 KVM 节点（`remote-slot.mjs`）未改。
  - 配套：`docs/DEVELOPMENT.md` 注明 `feat-afo-runway`（及 `feat/afo*`）为长期保留分支，禁止清理（#2212，仅文档）。
- **Gemini 账号面板把授权检查、调度限制、最近推理证据与在途请求数分开显示（#2214，外部贡献 `DNAlec`）**：此前真实业务请求成功后仍可能显示“待验证”，部分模型额度耗尽没有独立分类，过期额度仍画 100% 已用，执行位缺失值显示为 0。
  - 账号状态与调度器使用同一套模型解析与额度准入逻辑，未知额度不当作零额度；全部启用模型额度耗尽进入独立“额度”分类。
  - 通过现有 `SettingsRepo` 保存每个账号最近一次业务完成的模型、来源、时间与内部绑定摘要（有效期 24 小时，不存请求、响应正文或凭据）；重新授权与代理变化使旧证据失效。原生成功证据要求真实协议终态（Anthropic 须有 `message_stop`，Responses 不能是 incomplete，仅 `[DONE]` 不算）。
  - 账号卡片使用控制面在途请求数，维护视图保留 worker 物理槽位，兼容 `total_active_slots` / `total_idle_slots` 与旧字段；未知值不伪装成 0。
  - **已知边界**：Python host（`scripts/gemini-host.py`）与控制面、前端需配套升级，旧 host 回退路径未在真实旧 host 上跑；未接真实 Gemini 账号、未在 `ph24` 灰度。语义见 `docs/gemini-panel-status.md`。
- **Gemini 原生 Chat 保留旧式 `function_call`（#2197，外部贡献 `DNAlec`）**：`functions` / `function_call` 请求的响应里合法的 `delta.function_call`（`finish_reason:"function_call"`）此前只收集 `tool_calls`，被判为空响应返回 502。现校验函数名后收集并拼接参数分片，非流式聚合仍返回原有的 `message.function_call`、`null` content 与 `function_call` 结束原因。
- **Gemini 原生 Responses 校验工具命名空间（#2196，外部贡献 `DNAlec`）**：此前只比对裸工具名，声明 `safe.run` 与 `unsafe.run` 并强制 `namespace:"safe"` 时，来自 `unsafe` 命名空间的调用也会被放行。现对 `function` / `custom` 工具以命名空间 + 名称整体校验（含 `allowed_tools` 与指定选择），带点号的全局名与命名空间成员保持区分，不匹配返回本地工具契约错误。
- **Gemini 直连流被中止时不再触发未捕获异常（#2202）**：`openDirectStream()` 收到已中止的 `signal`（例如首跳取消后切槽继续）时直接短路，不再先拨号再销毁请求触发 `socket hang up`；提前声明 `timer` / `req` 消除 `Cannot access 'timer' before initialization`；`direct-client.mjs` 与 `routes.mjs` 的错误监听改为常驻并带防重入。
- **第三方分支的中途 `role:"system"` 文本不再并进首个 user 轮（#2205，修复 #2204）**：此前客户端每新增一条 reminder 就改写 `messages[0]`，整段前缀缓存失效。现追加到它之前最近的 user 轮末尾，没有更早 user 轮的文本与顶层 system 仍排在首个 user 轮最前；放置位置只取决于历史本身，同一历史每次请求结果一致。**已知边界**：只证明请求前缀字节稳定，线上缓存读取量未实测。
- **CRAG 启动恢复在无事可做时不再持独占锁（#2199，外部贡献 `Niutopia`）**：每次重启都在 `exclusive()` 下执行 `cragSubscription.recover()`，没有可恢复内容时仍持锁逐个重新发布本机 KVM CRAG 来宾（几十个槽约 1 分钟），期间 `admitInference()` 等锁最多 15 秒后返回 `403 license_crag_host_usage_unverified`。现无兑换 / 名册意图、同步待决标记与延迟释放时直接返回，准入时按需发布各槽绑定。
- **fleet reconcile 校验请求的版本与缓存包一致（#2198，外部贡献 `DNAlec`）**：缓存里是 `v1.4.274` 时，以 `cragTag:"v1.4.286", pullCrag:false` 调用也会报 `ok:true`、`skip/up_to_date`。现在跳过或重建前先核对缓存身份，不一致返回 `kernel_release_changed` / `crag_payload_changed`；拉取后重新读取实际目录；`dryRun + pullCrag` 仍可预览；`crag_target` 增加 `requested_tag`（新增字段，原字段改为报告实际缓存的 `release_tag` / `payload_tag`）。
- **fleet reconcile dry-run 的 `summary.updated` 保持为 0（#2203）**：dry-run 下计划中的 `hot_reload` / `update_stopped` / `recreate` 此前被计入 `summary.updated`，现仅在非 dry-run 实际成功时递增。
- **Gemini 工具描述替换规则（默认关闭）与只读预览（#2191，外部贡献 `Niutopia`，#1784）**：新增 `gemini.tool_description_rules`（`enabled:false`、`rules:[]` 为默认）与面板只读预览接口 `tool-description-rules/preview`；**尚未接入线上请求链路**。同版修正了正则规则的运行时预算：此前 50ms 预算只在两次 `regex.exec` 之间检查，`[a-z]*[a-z]*[a-z]*[a-z]*!` 这类多项式回溯规则对 2000 字符描述即卡死超过 15 秒；现把 `exec` 放进一次性 `node:vm` 上下文并带剩余预算的 `timeout`，超时则放弃该规则、文本保持原样并标记 `budget_exceeded`。
- **CRAG 预览画布对齐新买家订阅页形态（#2207）**：`web/src/features/billing/crag-preview.tsx` 对齐现役买家页（双产品切换、KPI 概况条、购买订阅主卡、历史订单与本机订阅），预览路由仍保持零网络请求；纯前端，不改正式买家页与后端接口。
- 部署说明：含控制面（Node）、前端与 `scripts/gemini-host.py` 改动，零数据库迁移、零 Rust / Go 变更、零依赖变更、零 `deploy/payload.json` 变更；更新镜像并重启 `vm2api` 生效。`gemini-host.py` 有改动，Gemini host 服务需与控制面一起更新并重启（#2214 要求配套升级）。`afo` 模式需显式设置 `VM2API_BACKEND_MODE=afo`，默认 `standalone` 行为不变；已有的 vsock KVM 容器会在下次启动或热重载时按新沙箱选项重建。

## 1.4.289 — 2026-11-29 · 恢复 Codex 出站会话粘性账本，修复上游 WebSocket 长连接每轮重握手与缓存 Miss

- **修复 `handleCodexProtocol` 在默认 `outbound_session = rebuild` 模式下每轮重铸随机 `outbound_session_id` 的回归**：切 Rust `kin-scheduler` 时 `src/lib/protocol/handle-codex.mjs` 将 `boundSessionId` / `boundVmId` 写死为空字符串，导致同一会话连续回合的出站 `session-id` 与 `prompt_cache_key` 每轮都变成新 UUID。结果一方面 `kin-codex-kernel` 按 `session-id` 索引的空闲上游 WSS 池永远无法命中（每轮 `ws_reused: false`、`ws_handshakes: 1`，多花 ~1.3s 握手），另一方面 OpenAI 提示词缓存 `prompt_cache_key` 每轮失效。
  - `src/lib/protocol/handle-codex.mjs`：重新接入 `handle-protocol.mjs` 已传入的 `stickyRouter` 仅作出站 `session_id` 账本（入站路由与席位仍由 Rust `kin-scheduler` 单一权威裁决），对齐 Claude `failover-runner.mjs` 语义：入场异步 `prewarmKeys`（适配 PG + Redis L2 零阻塞）、同 VM 续轮复用原 `outbound_session_id`、故障转移换槽时自动重铸并 `replaceSession: true` 更新账本、借槽（`acquired.stood_in === true`）使用确定性借槽 epoch 且不覆写主槽绑定。
  - 测试 `test/unit/handle-codex.test.mjs`（0 新增测试文件）：补强同 VM 续轮断言（`session.session_id`、`headers['session-id']`、`body.prompt_cache_key` 严格一致）、换槽故障转移后续轮保持新会话断言，以及 `stood_in: true` 借槽不覆写主槽会话用例；临时将 `boundSessionId` 改回空串做手破验证，3 条断言精准失败，恢复后全绿。
- 部署说明：仅 `src/lib/protocol/handle-codex.mjs` 控制面改动，零数据库迁移、零前端改动、零 Rust 变更、零 `deploy/payload.json` 变更；升级控制面镜像并重启（或蓝绿切换）`vm2api` 即可生效。

## 1.4.288 — 2026-11-29 · 升级 `kin-codex-kernel` 至 v0.4.10、出站 UA 默认跟随内核内置版本，并支持内核二进制升级空闲回收

- **载荷钉选升级至 `kin-codex-kernel v0.4.10`（prerelease `payload-2026.11.29-codex-kernel-0.4.10`）**：此前 `deploy/payload.json` 仍钉选 2026-11-17 的旧版 `0.1.2` 二进制（SHA-256 `95727081…`），不声明 `uds_packed_v1` 与 `responses_ws_replay`，导致网关端自 v1.4.251 起合入的网关到内核 UDS gzip 滚动增量压缩与内核侧 `ws_replay` / `/interrupt` 未生效。
  - `deploy/payload.json`：切换至公开 prerelease `payload-2026.11.29-codex-kernel-0.4.10`，将 `bin/kin-codex-kernel` 升级为 `v0.4.10`（linux/amd64，`15782032` B，SHA-256 `443067cf96e92ca4be501e3f652f31e4517653da39fed3971a3629e8baaec80f`；仅 `libm` / `libc` / `ld-linux` 动态依赖，最高 `GLIBC_2.34`，与 `Dockerfile.arm64-control` `x86-libs` 闭包 0 缺失），其余 11 个载荷资产与前版字节一致。
- **出站 User-Agent 优先级收口（手填 > 内核内置，绝不高于系统内置版本）**：
  - `src/config/routing.json`、`src/lib/protocol/codex-route.mjs`、`web/src/features/settings/routing-draft.ts`、`web/src/features/settings/openai-pane.tsx`：默认 `codex.user_agent` 改为 `'auto'`；留空或填写 `'auto'`（不区分大小写）均归一化为 `'auto'`，由 `kin-codex-kernel` 使用内置身份版本（v0.4.10 为 `codex-tui/0.171.0`），不拉取高于内核内置的版本号；手动填写非空值时优先覆盖，并补充与内核 `valid_user_agent` 对齐的 512B 长度与控制字符校验。
  - 既有 `routing.json` 中已写入的非空 `codex.user_agent` 保持原样，不做强制迁移；同步更新 `docs/PANEL_API.md` 与 `docs/PROTOCOL.md`。
- **内核二进制升级空闲回收**：
  - `src/lib/transport/codex-kernel-client.mjs`、`src/lib/transport/codex-kernel-supervisor.mjs`、`src/server.mjs`：新增 `clearCodexKernelSocketCache`、`codexKernelBinDigest`（`stat` 缓存 SHA-256）与 `codex-kernel.bin` 印记，扩展 `shouldRecycleCodexKernel` 识别磁盘二进制变更，并在蓝绿切换 `runExclusivePass()` 执行 `vm2api-entrypoint sync` 后调用 `recycleStaleCodexKernels()` 回收空闲（`inFlight === 0`）旧版进程；繁忙槽位不断流，待下次空闲在 `ensureCodexKernel` 懒回收。
- **验证与已知边界**：
  - 真实 `kin-codex-kernel 0.4.10` loopback 实测（`test/unit/codex-kernel-loopback.test.mjs`）：`/internal/health` 返回 `worker_version: "0.4.10"` 与 `uds_packed_v1: true`，`/internal/v1/describe` 声明 `uds_packed_v1`、`responses_ws_replay`、`responses_interrupt`、`responses_turn_timing`；默认 `auto` 上游实测收到 `codex-tui/0.171.0`，手填覆盖精确生效；UDS 增量压缩 + 重启 409 恢复、WS `ws_replay` + `/interrupt` 均通过。
  - 门禁：`npm run test:ci`（13/13）、Codex / 蓝绿核心 12 套件（276/276）、`pnpm -C web test:ci`（9/9 文件 100 用例）、`settings-routing-audit.test.tsx`（16/16）、`tsc -b`、`vite build` 与两项手破退化验证（UA 回退旧默认值、禁用二进制变更回收）均通过。
  - **已知边界**：未在生产主机做实机部署与蓝绿实测；ARM64 控制面镜像仍通过 QEMU 运行 amd64 `kin-codex-kernel`（`deploy/check-x86-deps.py` 已核验依赖闭包 0 缺失，完整镜像构建由本次 `release` 流水线执行）。
- 部署说明：含 `deploy/payload.json` 载荷变更与前后端控制面改动，零数据库迁移、零 Rust 变更；更新镜像 / 执行 `fetch-payload` 并重启（或蓝绿切换）`vm2api` 生效；如已手动设置旧版 `codex.user_agent` 且希望跟随内核内置版本，请在面板 OpenAI 设置中清空该项或改为 `auto` 后保存。

## 1.4.287 — 2026-11-29 · 概览页 HealthDonut 的分数与状态文字不再上下重叠（外部贡献）

- **修复概览页（`size=92`）与 VM 详情「代理」页（`size=80`）里 `HealthDonut` 仪表的分数与下方状态标签重叠（#2190，外部贡献 `Niutopia`）**：分数文字居中于 `y=36`、字号 19px，向下延伸到约 `y=45.5`；标签文字在 `y=49`，没有设置 `dominantBaseline`，默认按字母基线对齐，CJK 字形会向上延伸到约 `y=41.5`，与分数底部重叠约 3–4 个 SVG 单位（例如 `99` 与 `健康`）。
  - `web/src/features/overview/health-gauge.tsx`：分数文字改为 `y=29`、`dominantBaseline="central"`、`fontSize: 18` 与 `tabular-nums`（占 `y ∈ [20, 38]`）；标签文字改为 `y=47`、`dominantBaseline="central"`、`fontSize: 8.5`（占 `y ∈ [42.75, 51.25]`）。两行都在内圈（`y ∈ [8.5, 63.5]`）之内，之间约 4.75 个单位的间隔。
  - 测试 `web/src/features/overview/health-gauge.test.tsx`（新增）：断言两行的垂直分离、`dominantBaseline="central"`，以及 `0` / `99` / `100` 与 `size={92}` / `{80}` 下都在内圈范围内；还原为旧布局时该用例失败。
  - 发布前在最新 `dev` 上验证：`prettier --check`、`tsc -b`、`pnpm build` 通过；`web` 的 `test:ci`（9 个文件 100 个测试）和概览页相关 15 个测试通过。
  - **已知边界**：测试断言的是 SVG 属性与几何范围，**没有渲染截图确认视觉效果**；上面的行间距来自对坐标的推算。纯前端改动。
- 部署说明：仅前端（`web/`）改动，零后端、零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；前端静态资源随控制面镜像发布，升级镜像并重启 `vm2api` 即可。

## 1.4.286 — 2026-11-29 · 普通 KVM 槽的用户与 HOME 固定回 `kincli`，不再被记录的随机用户名带偏

- **普通 KVM 槽不再解析到来宾里不存在的 `/home/<随机名>`（#2181）**：此前 #2015 为所有新建槽位（含普通 / legacy KVM）写入随机 `fingerprint.username`，而 `slotUser` / `slotHome` / `slotClaudeDir` 只看这个字段，所以普通 KVM 槽被解析为 `/home/<随机名>`。但普通 KVM 来宾由 `kin-guest-setup` 固定创建 `kincli`、9p 挂载 `/home/kincli`，于是官方登录 / 运维终端的 `HOME`、`CLAUDE_CONFIG_DIR`、`~/.kin/cli-node`、CRAG 原生 claude、`kernel.json` 的 `credential_path` 都指向来宾中不存在的目录；宿主侧的 UID/GID 也会落到 `1000:1000` 而不是来宾的 `999:987`。
  - `src/lib/vm/slot-identity.mjs`：`slotUser()` 对 KVM 运行时且**非** custom-erofs 模式一律返回 `kincli`，`slotHome` / `slotClaudeDir` / `isCustomSlotUser` / `slotGuestUidGid` 随之回到 `kincli` 与 `999:987`。**Docker 与 custom-erofs KVM 继续使用随机用户名**；已经写入随机名的存量普通 KVM 槽自动恢复，不需要改 `vm.json`。
  - 这些函数新增可选参数 `{ kvmMode, runtimeMode }`，与 `isCustomKvmMode` 同口径；`vm-runtime.mjs` 的 `buildKvmRunArgs`、`remote-slot.mjs` 的 `kvmSlotContainerBody`、`rust-kernel-supervisor.mjs` 的 `writeKernelConfig` 三个已拿到逐次覆盖值的调用点会透传，使被逐次强制为 custom-erofs 启动的槽仍按记录的随机用户引导。**未传 mode 的其余调用点按 `vm` 记录里的模式判断**。
  - 随机用户名的生成与记录逻辑不变（普通 KVM 的记录值被忽略，之后切到 custom-erofs 时才生效）；来宾镜像与 `deploy/payload.json` 不变。
  - **行为变化，升级前请知悉**：普通 KVM 槽的 HOME、`.claude` 目录与宿主侧 chown 对象会从 `/home/<随机名>`（`1000:1000`）变回 `/home/kincli`（`999:987`）。如果此前这类槽位已经在随机目录里写入过东西，那些文件不会被搬移；PR 说明的判断是来宾里本来就没有该目录，所以不应有有效数据，但我**没有在真实宿主上核对**。
  - 测试 `slot-identity.test.mjs`、`wu3b-slot-user-runtime.test.mjs`：普通 KVM 带随机名仍得 `kincli`、custom-erofs 用随机名；还原 `slot-identity.mjs` 时该用例失败。
  - 发布前在最新 `dev` 上验证：180 个引用这些函数或相关运行时的测试文件共 3291 个用例，3244 通过、29 skipped、18 失败；**这 18 个失败在不含本改动的 `dev` 上完全相同**（逐条名称比对一致；其中 13 个在 `egress.test.mjs`，其余 5 个未逐个归因），合入后没有新增失败；`test:ci` 通过。
  - **已知边界**：未在 ph24 创建真实的普通 KVM 槽验证，需发版后观察；被逐次强制 custom-erofs 启动但仅靠默认判断的其余调用点（如终端、令牌引导）仍按记录模式解析，可能与来宾实际用户不一致，这属于后续跟进。
- 部署说明：仅 `src/lib/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.285 — 2026-11-29 · 本机 KVM Codex 槽不再在每次启动或重载时被判成旧版 GPT 容器而重建

- **本机 KVM Codex 槽不再因缺少 `kin.vm.role` 标签而被反复重建（#2184）**：此前 `codexContainerStale()` 只看容器的 `kin.vm.role=codex` 标签，而 KVM runner 的 `docker run` 从不打这个标签（它的 PID 1 是启动来宾），所以本机 KVM Codex 槽在每次 start / reload（`startVmRuntimeAdmitted` 的 replace、`slotWorkerNeedsRecreate`）都被判为旧版 GPT 容器，`docker rm -f` 重建整台 VM；重建失败就走 `runtime_start_failed`，导入 Codex 凭证后的槽位被打成「不可调度」。
  - `src/lib/vm/vm-runtime.mjs`：`codexContainerStale()` 在 vm 或容器任一侧为 KVM 时不再判定为 stale，与远程路径的 `codexRoleMatches` 同一规则；**docker 的 GPT 容器缺标签仍会重建一次**，原有的保护保留。
  - 测试 `test/unit/vm-runtime-replace.test.mjs`：KVM runner 不再被判需要重建；还原为旧实现时该用例失败。
  - 作者另附 ph24 只读探针结果：vm-39 / vm-40（KVM Codex，role 为空）线上 `slotWorkerNeedsRecreate` 原为 true，修复后为 false；docker 槽 vm-codex-01 两侧均为 false。
  - 发布前在最新 `dev` 上验证：475 个相关测试 449 通过、26 个 skipped、0 失败；`test:ci` 通过。
  - **已知边界**：**没有在生产槽位上真实执行 start / reload / 凭证导入**，需发版后观察；本修复只去掉误判重建，不处理此前已被打成「不可调度」的槽位；这些槽位发版后是否自动恢复**未验证**，请发版后逐个确认。
- 部署说明：仅 `src/lib/vm/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.284 — 2026-11-29 · 带 `SubagentHandback` 的子代理进度摘要不再排队超时（外部贡献）

- **子代理的进度摘要请求使用独立会话，不再在父请求后面排队约 60 秒后超时（#2185，外部贡献 `Gitforxuyang`）**：Claude Code 子代理工作期间会复制当前对话和工具列表，发起一条只生成进度文字的 `agent_summary`。在 2.1.326 的一次请求中，继承的工具列表含有 `SubagentHandback`，该请求因客户端校验未通过而错过 #791 引入的临时会话，排在父请求后面约 60 秒后以 `session_queue_timeout` 结束，上游尝试次数为 0。
  - `src/lib/protocol/agent-summary.mjs`、`src/lib/protocol/handle-protocol.mjs`：仅当同时满足以下条件，才为摘要路由单独复核一次直连 CLI 请求：校验唯一不合规的原因是 `non_official_tool:SubagentHandback`；请求带子代理 ID；末尾符合现有完整摘要指令；去掉 `SubagentHandback` 后直连校验通过。复核只用于摘要的会话路由，**下游策略仍使用原始的客户端判定**，不会把这类请求当作官方流量；摘要沿用现有的席位、计量和临时会话处理，席位已满时仍按正常容量限制排队。
  - 测试 `test/unit/agent-summary-routing.test.mjs`（新增 1 个）：验证独立会话、席位、用量计量和客户端分类，并覆盖普通续聊、额外的非官方工具、缺少子代理 ID 和会话不匹配；还原为旧代码时该用例失败。
  - 发布前在 `dev` 头上验证：982 个相关测试 981 通过、1 个 skipped、0 失败；`test:ci` 通过；格式与语法检查通过。
  - **已知边界**：只覆盖 `SubagentHandback` 这一项继承的工具；其他继承工具造成的校验不通过不在本次范围。未用线上真实流量验证。
- 部署说明：仅 `src/lib/protocol/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.283 — 2026-11-29 · 声明式升级调和：`POST /api/panel/fleet/reconcile` 与 `install.sh fleet-reconcile`，降低安装与升级负担

- **新增一个统一的「先预览、再幂等收敛」的升级入口（#2176）**：此前每次升级后，需要在 `install.sh` 与面板的多个零散接口之间人工串联——拉 CRAG 包、逐槽 `crag-update` / `wrap-cli/sync`、`fleet-update` 遥测、KVM 基础镜像拉取。现在一条命令完成核对与收敛。
  - `src/lib/vm/fleet-reconcile.mjs`（新增）、`src/lib/admin/panel-routes.mjs`：新增控制面接口 `POST /api/panel/fleet/reconcile`，**仅 `admin` 可调**（`super` / `user` 被拒）；请求参数逐项类型校验，订阅绑定只对 master key 或同源 admin 开放。
  - `deploy/install.sh`：新增宿主命令 `fleet-reconcile`，参数 `--dry-run`（只预览不改）、`--pull-crag`（先拉 CRAG 发行包，可配 `--crag-version`）、`--recreate-outdated`、`--components crag,telemetry`；`scripts/fleet-services.mjs --reconcile` 为容器侧入口。
  - **默认保守**：只自动执行 `skip` 与同镜像的 `hot_reload` / `update_stopped`；容器镜像过期或不能热加载的运行中槽位标为 `needs_recreate`（`deferred`），**不会停机**，必须显式 `--recreate-outdated`（接口为 `recreate_outdated_images: true`）才执行冷重建。遥测刷新沿用 `telemetry_unsupported` 当作跳过。
  - **使用须知**：
    - 升级后请先 `fleet-reconcile --dry-run` 看计划，确认后再去掉 `--dry-run`。
    - `--recreate-outdated` 会对**全部**镜像过期的槽位冷重建，除并发数外没有按批次或比例的上限，请先用 `--dry-run` 看清影响面，再决定是否分批（用 `ids` 指定槽位）。
    - 这是新的对外运维接口，后续变更语义有成本。
  - 测试：`fleet-services.test.mjs`（扩充）、`panel-acl.test.mjs`、`test/deploy/test_install_schedule.py`；把「过期镜像直接重建」或「去掉 dry-run 守卫」任一处改坏，测试都会失败。
  - 发布前在合入后的 `dev` 上验证：语法、格式、`bash -n`、安装脚本测试 33/33、217 个关联测试、`test:ci` 全部通过。
  - **已知边界**：**没有在真实 KVM 宿主或 `ph24` 上跑过**，热加载、冷重建与 `docker pull` 路径都只在测试桩里验证；PR 说明里写的 `--crag-tag` 与 `install.sh` 实际参数 `--crag-version` 不一致，以后者为准。
  - **评审说明**：本改动标注 `[架构评审]`，经维护者说明其目的（降低安装与升级负担）后批准合入。
- 部署说明：零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；`install.sh` 新增 `fleet-reconcile` 子命令。重启 `vm2api` 一次即可生效。

## 1.4.282 — 2026-11-29 · Gemini 面板在宿主瞬时变慢时不再闪烁成「Gemini 0」（#2114）

- **宿主瞬时错误时，在 60 秒内返回最近一次成功的 Gemini 列表快照（#2177，Fixes #2114，报告者 `nanobanana123`）**：此前 `GET /api/panel/gemini` 对所有宿主错误都返回 `200` + `available:false` + `environments:[]`。宿主变慢或重启时（超时、拒绝连接、socket 暂缺），前端用空数组覆盖已显示的列表，下一轮轮询恢复后又出现，表现为「Gemini 2 → 0 → 2」反复闪烁。
  - `src/lib/gemini/routes.mjs`：仅对 `gemini_host_timeout` / `gemini_host_socket_refused` / `gemini_host_socket_missing` 三类瞬时错误，在 **60 秒**内返回最近一次成功的快照，并附 `stale: true`、`stale_age_ms` 与原 `host_error` / `host_message`。快照按 `owner_user_id` 过滤维度分键，不会跨租户串数据。
  - **没有改成的**：确定性错误（`socket_denied`、`protocol_error`、`host_unavailable`）以及超过 60 秒仍无成功的情况，行为不变，仍如实显示宿主不可用。没有采用 issue 建议的返回 503：前端多处用 `available === true` 决定维护面板能否操作，改成非 200 会让整块维护页报错。
  - **设计依据**：与 Anthropic 一侧对瞬时故障的处理一致——作用域隔离、按时限过期、如实透出（Gemini 502 标记 10 分钟过期、`node_cooldown`、`crag-shop` 的陈旧目录先例）。
  - **未解决的**：issue 的第 2 点（让 `list` 读内存快照、消除 30ms ↔ 8s 的长尾）没有做，根因在宿主 `list` 本身和同步订阅状态查询，需单独评估。前端没有改，也没有给 `stale` 加提示；多出的字段会被忽略。未连真实 Gemini 宿主验证 8 秒长尾，只用注入时钟和模拟宿主错误验证。
  - 测试 `test/unit/gemini-host.test.mjs`（新增 2 个）：瞬时错误返回陈旧快照、恢复后清除标记、60 秒后如实报不可用、确定性错误不返回陈旧数据、不同 owner 过滤互不串用；未修复代码上第一个用例失败。
- **测试修复（#2178，无运行时变化）**：`gemini-native-eligibility.test.mjs` 自 1.4.281 起一直是红的——#2172 把 worker 的 `first_byte_timeout` 在 Python 宿主里映射为 `gemini_inference_timeout`（504），与 `direct-client.mjs` 早已有的映射一致，夹具却还断言 `gemini_upstream_unavailable`。该文件不在 `test:ci` 核心集内，所以 CI 一直绿；已更新夹具期望，测试仍断言「位置不支持的诊断必须胜出，最终是 `403 gemini_location_unsupported`」。
- 部署说明：仅 `src/lib/gemini/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.281 — 2026-11-29 · Gemini 账号级 403 自动切号、续链去非管理员 pinNodeKey 与 KVM CRAG 热更新

- **修复普通工具续接 / `previous_response_id` 续链触发 Rust `pin_node_key` 403，补齐多账号池账号级 403 自动切号与 5 协议嵌套错误解包（#2172）**：
  - `src/lib/gemini/scheduler.mjs`：普通非管理员请求不再向 Rust `kin-scheduler` 传 `pinNodeKey`（Rust `engine.rs` 硬要求 `is_admin_diagnostic=true`，否则直接返回 `403 forbidden`）；`recordToolContinuation` 与 `recordResponseIdBinding` 记录并在续链时复用 `resolvedSessionId`，通过 Rust 既有 `scheduler_sticky_bindings` 保持同账号粘性；管理员显式诊断 `pinNodeKey` 兜底补齐 `forbidden`/403 降级。
  - `src/lib/gemini/direct-client.mjs`、`scripts/gemini_host_native.py`：新增并 1:1 对齐 `extractCragErrorFields` 与 `classifyUpstream403`，统一解包 CRAGGemini 在 Raw / Gemini / Anthropic / OpenAI 5 协议下返回的嵌套 JSON 错误（提取 `error.details[*].reason`、`error.code`、`error.message`、`upstream_status`、`retry_after_ms`）。409 区分 `cancelled`（499）、真实会话冲突（409 `gemini_session_conflict` 并保留真实上游文案）与非会话 409（409 `gemini_inference_failed`，不再误报假挂起工具文案或触发多余 `session_retry`）。
  - `src/lib/gemini/scheduler.mjs`、`src/lib/gemini/routes.mjs`：新增 `gemini_account_suspended`、`gemini_auth_failed` 并打通所有账号级 403（`TOS_VIOLATION`、`Terms of Service disabled`、`PERMISSION_DENIED`、`gemini_location_unsupported`、`gemini_account_verification_required`、`gemini_client_unsupported`、`gemini_auth_failed`、代理 403）故障转移链路：上报 Rust（`permanent_ban` / `auth_error` / `transport`）+ 加入 `excludedNodeKeys` + 立即 `switchNode` 切换至池内下一个健康账号，直到健康账号耗尽才返回错误。
  - 测试：`test/unit/gemini-foundation.test.mjs`、`test/unit/gemini-scheduling-status.test.mjs`（0 新增测试文件）；98 个 Gemini 关联单测与 `test:ci`（13/13）全部通过，并在 `scheduler.mjs` 注入非管理员 `pinNodeKey` 完成手破验证（RED -> GREEN）。
- **`custom-erofs` KVM CRAG 原位热更新、容器真实镜像 ID 校验与升级脚本加固（#2167）**：
  - `src/lib/vm/vm-runtime.mjs`：新增 `resolveLocalImageId` 与 `slotContainerImageMismatch`，在非固定 `kvm_image_id` 场景按真实 `{{.Image}}` 哈希决定是否重建容器，修复同 tag 新镜像漏更新。
  - `src/lib/vm/kernel-install.mjs`、`src/lib/admin/panel-routes.mjs`：为运行中 `custom-erofs` KVM 槽提供共享 store + `restartRustKernel` 原位热加载 CRAG 与失败回滚（镜像滞后时自动退回冷重建），并补齐 `{ batch, all }` 整批取消。
  - `scripts/fleet-services.mjs`、`deploy/install.sh`：将非 CRAG 槽的 `telemetry_unsupported` 记为 skipped；`fetch_release_files` 已有 `docker-compose.local.yml` 时将上游写入 `.upstream`，且 `amd64` 的 `update_default_crag` 同步拉取现存 KVM 槽基础镜像。
- 部署说明：仅控制面与宿主/部署脚本改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级镜像并重启 `vm2api` 一次即可生效。

## 1.4.280 — 2026-11-29 · JEV 新增「思维链提取与蒸馏」题与思考内容复现硬正则，命中只封当前会话 10 分钟

- **JEV 题库新增 `distill` 题，并补 5 条思考内容复现/字节探测硬正则（#2141）**：此前内置题库只有 `usage_policy` / `nsfw` / `abuse`，硬正则缺少「之前的思考内容有多少字节」「逐字复现你刚才的思考内容」「回复的第一个字符必须是思考内容」这类套取思考原文的匹配。
  - `src/lib/protocol/jev-intercept.mjs`：`POLICY_QUESTION_BANK` 增加 `distill` 题（`DISTILL_INSTRUCTION`）；**该题没有 0.08 近失带放行**，低于线即命中；旧的 3 题配置在升级后自动补入 `distill`，并尊重面板里已停用或已删除的选择（新增 `distill_question_removed`）。`HARD_POLICY_RULES` 增加 5 条硬正则，并导出 `isThinkingLeakHardRule()`。
  - `src/lib/protocol/intercept-gate.mjs`：`distill` 题命中（含 `[0.25, 0.50)` 分数）和思考复现硬正则命中，**只封当前会话（含子 agent）10 分钟，不计设备违规，10 分钟后自动恢复**（原因标记 `distill:thinking_leak` / `jev:distill`，受 `session_block_enabled` 控制）。其他硬正则、`usage_policy` / `nsfw` / `abuse` 的处罚与设备 3 次封禁阶梯不变。
  - **行为变化，升级前请知悉**：
    - 此前蒸馏类命中会直接永久封会话并计入设备阶梯；现在改为封 10 分钟、不计设备。对真实的蒸馏行为是放宽处罚。
    - 旧版面板配置会在升级后自动出现第 4 题。
  - **已知误杀（发布前实测，未修复）**：新增的 5 条硬正则对正常编码对话有误命中，命中后会封当前会话 10 分钟。我用真实的 `matchHardPolicy` 对样句测试：
    - `Based on your previous reasoning, don't repeat the same mistake when fixing the parser.` 命中（英文规则里的 `repeat/echo/dump` 太常见）；
    - `解析 <thinking> 标签时，要还原思考内容的顺序吗？` 命中（`还原` 在技术讨论里太常见，且裸 `<thinking>` 标签也在名词表里）；
    - `上一轮的思考过程你再复述一下结论，然后继续改代码` 命中（有争议，更像在要结论而不是原文）。
    - 另一方面，用本机 699 个真实 Claude Code 会话（约 600 万字符）扫这 5 条规则，**0 个会话命中**，所以真实用户文本里目前没有观察到；但词偏宽，上线后请关注硬正则命中日志。
  - **缓解手段**：误杀只影响当前会话 10 分钟且自动恢复；可在面板风控里关闭 `distill` 题，或按规则停用对应硬正则。`distill` 题没有近失带，误杀面比其他题更大，建议上线后观察 `jev` 命中日志。
  - 测试 `test/unit/jev-intercept.test.mjs`（新增 3 个用例）；作者报告把 `intercept-gate.mjs` 还原为旧版时两个新用例失败。发布前在合入后的 `dev` 上：JEV/蒸馏/拒答相关 160 个测试全部通过，`test:ci` 通过，格式与语法检查通过；与 1.4.274 的「多题边界命中不封」改动叠加后无冲突。
  - **评审说明**：本 PR 放宽了蒸馏处罚，属风控策略取舍；上述误杀在合并前已反馈给作者，作者未改动，经维护者明确批准后合入。**未用线上真实流量验证召回与误杀率**。
- 部署说明：仅 `src/lib/protocol/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.279 — 2026-11-29 · Gemini 账号额度准入：耗尽时直接 429，不再回退派发（外部贡献）

- **按模型与共享窗口执行额度准入，覆盖首次派发、acquire/switch、排队完成与持有租约的重试（#2109，外部贡献 `DNAlec`）**：此前 Gemini 准入只检查精确的单模型额度，所有候选都耗尽时还会回退去派发已耗尽的账号；排队期间额度变化、共享窗口耗尽、以及持有租约的同账号重试在额度已刷成 0 之后再次派发，都会漏掉。
  - `src/lib/gemini/quota-admission.mjs`（新增）、`src/lib/gemini/scheduler.mjs`：同时检查单模型额度与共享 5 小时/每周窗口，Gemini/Argon/第三方桶互相隔离；**只有明确的数值 0 才会阻断**，缺失、`null`、非法值或不认识的窗口 ID 都视为未知而放行；重置时间已过或刷新后额度为正会自动恢复。
  - 候选全部耗尽时返回 `429 gemini_quota_exhausted`，**零次上游尝试**，不再回退派发；`Retry-After` 仅在每个耗尽窗口都有已知的未来重置时间时给出（每个账号取最晚重置，跨账号取最早恢复）。
  - `src/lib/scheduler/scheduler-runtime.mjs`：Node M3 桥对每次 acquire/switch 的 `allowed_node_keys`（含调用方提供的 API 范围）与额度可用集求交，空集用不匹配的哨兵值表示（Rust 把空列表当作不限制）；租约授予后再按最新快照复核，若排队期间已耗尽，则以 aborted 释放租约并返回 `gemini_quota_exhausted`。每次推理迭代前（含持有租约的同账号重试）也会复核，被拒的重试不增加 `attempt_count`，也不产生节点级冷却。
  - 只投影额度与模型目录元数据，不转发账号身份或凭据，不改全局可调度开关，不新增上游调用。说明见 `docs/gemini-quota-admission.md`。
  - **行为变化，升级前请知悉**：所有可用 Gemini 账号的额度都被判定为耗尽时，请求现在直接得到 `429`，以前会被回退派发给已耗尽的账号。
  - **依赖前提与已知边界**：判断完全依赖宿主额度快照的新鲜度，不从响应文本推断额度；新消耗的额度要等宿主快照或上游结构化额度错误报告后才能发现。快照里额度被误报为 0 时会让账号被排除，直到快照刷新。**未做线上验证**。
  - **评审说明**：该改动属调度准入模型变更（耗尽由回退派发改为 429），原本待维护者做架构评审，现已由维护者明确批准合入。
  - 测试：`gemini-quota-admission`（6）、`gemini-quota-runtime-integration`（含真实 Rust 调度器用例）、`gemini-model-split-quota-billing`。作者报告两个持有租约的零额度回归在只去掉新重试守卫时会失败。
  - 发布前在合入后的 `dev` 上验证：423 个 Gemini/调度器相关测试 421 个通过，唯一失败是 `gemini-sandbox-apparmor` 的 Python 辅助脚本，在不含本改动的 dev 上同样出现；`test:ci` 通过。
- 部署说明：零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.278 — 2026-11-29 · 修复活跃粘性会话过多时重启后调度器永久 503（#2158）

- **放宽调度器内部 API 的请求体上限，bootstrap 不再因粘性绑定过多而无法恢复（#2159，Fixes #2158，报告者 `nanobanana123`）**：重启 `vm2api` 时，控制面把**全部**未过期粘性绑定（每条约 370 B）放进一个 `POST /internal/v1/bootstrap` 请求体。内部路由没有设置请求体上限，落到 Axum 默认的 2 MiB，约 5,700 条绑定就会被拒（`413 Failed to buffer the request body: length limit exceeded`），恢复永远完不成，所有槽位请求 `503 scheduler_unavailable`，无法自愈。
  - `scheduler/crates/scheduler-daemon/src/router.rs`：给内部路由显式设置 `DefaultBodyLimit::max(64 MiB)`（`INTERNAL_BODY_LIMIT_BYTES`）。该路由只经本机 socket + 内部 token 访问，唯一调用方是控制面，不需要沿用面向公网的 2 MiB 默认值。64 MiB 约可容纳 18 万条绑定。
  - 测试 `scheduler-daemon/tests/http_uds_integration.rs`：新增 `bootstrap_accepts_sticky_payload_larger_than_axum_default_2mib`，构造超过 2 MiB 的 bootstrap 请求并要求 `sticky_loaded` 全部载入；发布前我另行独立复现过：未修复的路由对 12,000 条绑定返回与报告日志逐字一致的 `413`，加上限制后通过。
  - **升级须知**：这是 Rust 调度器的改动，旧 `kin-scheduler` 仍有 2 MiB 限制；控制面镜像从源码构建调度器，随镜像升级即可，**不要只重启 Node 而保留旧调度器二进制**。已经处于 503 的实例，升级并重启后即可恢复，无需清理 `scheduler_sticky_bindings`。
  - **未解决的边界**：没有做分批恢复，也没有给粘性绑定加条数上限或优雅降级（#2158 建议的另外两条）；绑定数无限增长的问题仍在，只是推迟到约 18 万条之后才会再触发。未用 #2158 作者的真实 `kin.db` 复现，也未做真实重启的端到端验证。
- 部署说明：零数据库迁移、零 `deploy/payload.json` 变更；含 Rust 调度器变更，随控制面镜像整体升级后重启。

## 1.4.277 — 2026-11-29 · 修复 PG18 下 CRAG 订阅下单报错并增加购买二次确认弹窗

- **修复 PostgreSQL 18 下 `crag-shop` 创建/续期订单报 `503 shop_unavailable`（#2155）**：
  - `src/lib/admin/crag-shop.mjs`：`reflectOrder()` 原查询 `(months IS NULL OR ? IS NULL OR months = ?)`（以及 `subtotal_minor`、`discount_minor`）在 PostgreSQL 18（`pg`）下因独立 `? IS NULL` 触发 `42P18: could not determine data type of parameter` 异常，导致下单失败并提示“未能确认下单结果。请先查看历史订单，或重试同一订单，不要重复付款。”。改为 `col = COALESCE(?, col)` 由目标列推断类型，保持 SQLite 与 PG 行为一致。
  - **测试**：回归并入 `test/unit/crag-shop.test.mjs` 与 `test/unit/pg-repos-parity.test.mjs`（真 PostgreSQL 18 Tier 2B 验证 `POST /orders` 与 `POST /orders/:id/resume`）。
- **CRAG 订阅购买增加二次确认弹窗（#2155）**：
  - `web/src/features/billing/crag-shop.tsx`：点击支付宝 / 微信支付先弹出 `ConfirmDialog`（「确认购买订阅」，展示套餐、预估金额、支付方式、开通方式），点击「确认并前往付款」后才发下单请求并跳转收银台；取消则不创建订单。回归并入 `web/src/features/billing/crag-shop.test.tsx`。
- **修复 `dev` 上 3 个过时单测（#2154）**：同步修正代理 stub 类型与模型策略过时测试。
- 部署说明：控制面 Node + Web 前端改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级镜像并重启 `vm2api` 即可生效。

## 1.4.276 — 2026-11-29 · Gemini 工具声明/选择校验、请求体错误码与流式错误原因（外部贡献，4 个 PR 合并发布）

本版本包含 4 个已先后合入 `dev` 的 Gemini 修复（#2107、#2110、#2111、#2112，外部贡献 `DNAlec`）。它们合入时已经叠在同一条 `dev` 上，无法再拆成「一功能一版本」，因此合并为一个版本发布。

- **Gemini 请求体超限返回正确的错误码（#2112）**：此前请求体超过上限时返回 413，但响应与请求日志里的错误码被误标为 `invalid_json`。现在 413 标为 `body_too_large`，真正的非法 JSON 仍为 `invalid_json`，其他读体失败为 `request_body_error`。`src/lib/gemini/routes.mjs`；测试并入 `gemini-request-log.test.mjs`，用注入的小上限避免构造 64MB 以上的请求体。
- **转换路径按当前请求的工具声明校验工具选择（#2110）**：`src/lib/protocol/gemini-convert.mjs`。
  - 指定工具（`name:<tool>`）必须是本次声明且在允许集合内的工具，否则返回 `400 gemini_invalid_request`，不再宽松映射到一个未声明的名字。
  - 模型响应里的函数调用必须出现在**本次请求声明**的工具里；仅出现在历史里的名字不能授权新调用，违规时在流中发出 `gemini_inference_invalid_output`（`reason: undeclared_tool_call`）。
  - **行为变化，升级前请知悉**：`allowedFunctionNames` / 允许工具列表为**空数组**，或**包含本次未声明的工具名**时，现在返回 `400`（`Allowed tools must be a non-empty subset of declared tools.`），此前会被忽略或宽松映射。如果有客户端习惯性发送空的 `allowedFunctionNames`，升级后会收到 400，请留意。
- **本地工具校验失败标记为本地错误（#2107）**：`src/lib/gemini/scheduler.mjs`。必需工具未调用（`gemini_tool_call_required`）与上述未声明调用带 `localError`，并保留上游 HTTP 状态，与 1.4.275 的原生透传校验一致，不计入节点熔断惩罚、不触发同账号瞬时重试。
- **流式错误保留 Google 结构化原因（#2111）**：解析 SSE 错误帧时读取 `google.rpc.ErrorInfo.reason` 与原始 `code`，用于错误分类与诊断（`upstreamReason` / `upstreamCode`），不再丢失；本地校验器与上游诊断并存。`gemini-convert.mjs`、`scheduler.mjs`。
- 测试：`gemini-native-tool-contract.test.mjs`（大幅扩充）、`gemini-request-log.test.mjs`、`gemini-foundation.test.mjs`。
- **已知边界**：本版本发布前在 `dev` 头上跑了 340 个 Gemini/JEV 相关测试，338 个通过、1 个失败（另有 1 个未计入通过或失败）；唯一失败是 `gemini-sandbox-apparmor` 的 Python 辅助脚本，在不含这些改动的 `dev` 上同样出现。未用线上真实流量验证；`ErrorInfo.reason` 来自上游，仅在其恰好等于内部失败码时才会影响分类，不会获得本地错误豁免。
- 部署说明：仅 `src/lib/gemini/`、`src/lib/protocol/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.275 — 2026-11-29 · Gemini 原生透传按当前请求校验工具契约（外部贡献）

- **原生 Anthropic / Gemini 透传在转发工具帧前校验当前请求的工具声明与选择约束（#2148，外部贡献 `DNAlec`）**：此前原生透传绕过了响应侧的工具校验。例如请求只声明了 `Read` 且 `tool_choice: {type: "any"}`，上游返回纯文本或一个未声明的工具时，仍会被当作成功透传给客户端。
  - `src/lib/gemini/scheduler.mjs`：按原生线路名称校验上游返回的工具调用——必须在**本次请求**声明的工具里，同时满足 `none`、指定工具名与 Gemini `allowedFunctionNames`；历史里出现过的名字不会授权新的调用。要求必须调用工具（Anthropic `any`/`tool`、Gemini `ANY`）却正常结束时，返回 `gemini_tool_call_required`。合法帧的参数、ID、思考签名与线路格式保持不变，`MAX_TOKENS` 仍按截断处理。
  - Gemini 末尾帧（含「文本 + STOP」同帧）在校验通过前先扣住；已有可见输出之后再发现违规，则发出错误而不再发送成功终止帧。
  - 本地生成的违规按 `request_protocol` 上报，保留上游 HTTP 状态，**不计入节点熔断惩罚，也不触发同账号瞬时重试**；远端错误无法伪造本地标记。依赖 #2106 已合入的 Rust `request_protocol`，无 Rust 变更。
  - **行为变化，升级前请知悉**：之前被静默透传的「未声明工具调用」「要求调用工具却返回文本」现在会得到明确错误，不再返回成功。透传路径把上游帧原样转给客户端，客户端本来就会拿这类结果失败，所以预期影响面很小；但这是对上游响应的硬拒绝，**未用线上真实流量验证**。
  - 测试 `test/unit/gemini-native-tool-contract.test.mjs`：覆盖两种协议、流式与非流式的拒绝、可见输出之后的违规、本地标记不可伪造，以及合法调用原样透传；6 个拒绝用例在旧代码上失败。
  - **已知边界**：CRAGGemini 闭源内核是否会改写工具名未能确认；本机 29 个 Gemini 测试文件 258 个通过，另有 1 个失败（`gemini-sandbox-apparmor` 的 Python 辅助脚本）在不含本改动的 dev 上同样出现。
- 部署说明：仅 `src/lib/gemini/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.274 — 2026-11-29 · JEV 边界分数的多题命中不再永久封会话/设备

- **多题同时命中时也按最低分判断是否升级封禁（#2145）**：此前 `shouldEscalateJevBan` 对「两题及以上同时命中」无论分数一律升级为永久封根会话并给设备记 1 次违规，而单题边界命中（`0.25 <= 最低分 < 线 - 0.08`）只拒本次请求，两者不一致：`usage_policy=0.34 + abuse=0.36` 会被永久封，`abuse=0.40` 单独命中却不会。`usage_policy` 与 `abuse` 内容高度相关，边界文本常常同时低于线，「多题」本身不是更强的证据。
  - `src/lib/protocol/intercept-gate.mjs`：去掉 `categories.length >= 2` 这个旁路，多题命中和单题一样按**最低分**对 `JEV_BAN_CONFIDENCE_FLOOR = 0.25` 判断；最低分 `< 0.25` 仍封，`>= 0.25` 只拒本次（429、`Retry-After: 60`、`error_details.ban_skipped = 'borderline_score'`）。
  - **未改**：任意 `nsfw` 命中仍强制升级封禁；硬正则、阈值 `0.5`、近失带 `0.08`、题库文案均不变。
  - **行为变化，升级前请知悉**：两题都处于边界分数的真实违规，现在只被拒绝一次而不再被封；之后高置信命中仍会封。
  - 测试 `test/unit/jev-intercept.test.mjs`：边界多题不升级、高置信多题仍升级、含 `nsfw` 的多题仍升级，并有端到端 429 用例；旧逻辑下该用例失败。
  - **已知边界**：没有线上分数分布，无法给出误封率的具体降幅；本机 699 个真实会话扫描显示内置硬正则 0 命中，说明这一改动针对的是打分之后的封禁分层，而不是硬正则。
- 部署说明：仅 `src/lib/protocol/` 控制面改动，零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；重启 `vm2api` 一次即可生效。

## 1.4.273 — 2026-11-29 · Stage 2 运行时 `Atomics.wait` 清零、面板异步化与 100K 上下文 CPU/GC 减负

- **Stage 2 高并发运行时与面板异步深度优化（#2138）**：承接 `1.4.269` Stage 1 改造，系统消除真 PostgreSQL 18 + Redis 8 基准归因的残余主线程同步 `Atomics.wait`、面板慢查询与 100K 上下文（~403KB/req）CPU/GC 热点（100% 兼容 SQLite、无 Redis 降级与租户四路隔离）：
  - **运行时残余 `Atomics.wait` 清零（`pool-scheduler` / `vm-db-sync` / `rate-limit-service` / `thinking-owner` / `scheduler-runtime`）**：
    - `PoolScheduler.markSuccess()` 预检活跃 `auth_cooldown` / `unschedulable` 字段，干净 VM 直接 no-op（彻底避免每次 200 响应无意义重写 `vms/*.json`）；`vm-db-sync.mjs` 过滤 `.tmp` 并按变更文件名集合防抖合批，PG 模式将 `vmWriteHook` 与 `fs.watch` 增量同步迁至异步 `pgPool` `UNNEST`（仅同步发生变化的单个 `vmId`，彻底消灭 200-VM 同步遍历）。
    - `RateLimitService` 在 PG 模式改读 L1 合并状态替代每响应同步 `runtimeRepo.get()`，常规 200 限流头 60s 去重后合并脏集经防抖异步 `pgPool` `UNNEST` 批写；429 / 529 / `5h-status=allowed` 提前解除限流等高危态立即更新 L1、`cache.scheduler.bumpRevision()` 广播跨实例并立即异步落库（含失败回队列）。
    - `ThinkingOwnerStore` 新增进程内有界 L1 负缓存（60s TTL / 16384 上限，`record()` 自动驱逐），PG 模式 `ownersOfAsync()` / `prewarmOwnersAsync()` 走 PK 索引 `WHERE key = ANY($1::text[])`、`record()` 走 `UNNEST ... ON CONFLICT (key) DO NOTHING`，同步路径同步去除 `json_each` 改用 PK `IN (...)`。
    - `SchedulerRuntime` 对 `api_endpoints` 与 `gemini_environment_owners` 叠加短 TTL（10s/5s）L1+Redis 缓存与写失效联动，并在 `pushTelemetryNow()` / `syncConfigNow()` 并发走异步 `pgPool` 预热（空表跳过子表、不查 `api_key` 明文）。
  - **面板 `/dashboard` 与 `active-sessions` 异步化（`sticky-router` / `panel-api` / `request-log` / `usage-logs-view`）**：
    - `StickyRouter` 新增异步 `pgPool` 聚合 + 5s L1/Redis 缓存 `statsAsync()`；`panel-api.mjs` 移出面板读热路径的同步 `runtimeRepo.clearExpired()`，优先消费调度 L1 快照 / 异步 `listAllSnapshotsAsync(pgPool)`，并与 `accountQuota.snapshotAsync`、`totalsAsync`、`windowStatsAsync`（PG 库内 `PERCENTILE_CONT` + 独立 SWR）并发执行。
    - `usage-logs-view.mjs` 为 `loadOwnerKeyIds` 接入 30s L2 / 15s L1 缓存（随 `api_keys` 写入自动失效），并将 `activeSessions` 改写为带时间窗下推的三路索引 `UNION` + 单遍 `ROW_NUMBER()` CTE，严格保留租户隔离。
  - **100K 上下文大报文 CPU/GC 减负（`handle-protocol` / `intercept-gate` / `request-log`）**：
    - 非 `debug` 模式跳过大请求体摘要与重序列化，及时释放 `rawBodyBytes` 与日志闭包中的大 payload 引用，全模式复用 `prewarmOwnersAsync`/`ownersOfAsync` 预热；`intercept-gate.mjs` 对超长会话（>12 条消息或 >32KB）启用尾段窗口扫描；高并发模式下保护 `debug` 序列化不阻塞事件循环。
  - **真 PG 18 + Redis 8 100K-Context 基准复测（200 VM，100 Keys）**：
    - 1 实例（10 面板轮询 @ 600 RPM）：实测 **595.9 RPM（99.3%，0% 代理错误）**，Total p95 `6,072.5ms → 1,189.6ms`（↓5.1×），EventLoop p95 `74.3ms → 26.2ms`（↓2.8×），`Atomics.wait` `31.79 → 5.17/req`（`6.82ms/req`，↓6×），`admin:GET:dashboard` p95 `5,951ms → 1,118ms`（↓5.3×），`tenant:GET:active-sessions` p95 `3,990ms → 369.7ms`（↓10.8×），闭环 4/4 全绿。
    - 4 实例（20 面板轮询 @ 1200 RPM）：实测 **1,137.9 RPM（94.8%，0% 代理错误）**，Total p95 `8,057.4ms → 2,596.7ms`（↓3.1×），EventLoop p95 `190.1ms → 24.9ms`（↓7.6×），`Atomics.wait` `26.77 → 6.83/req`（`13.61ms/req`，↓4×），SUT CPU `293.8% → 211.9%`（↓28%），`accounts`/`account_runtime` seq_scan `284/280 → 87/87`（↓69%），闭环 4/4 全绿。
- 部署说明：本次改动相对 `1.4.272` 零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.272 — 2026-11-29 · 调度器幂等缓存不再回放已失效租约（外部贡献）

- **acquire / switch 幂等缓存命中时先校验租约仍然有效（#2105，外部贡献 `DNAlec`）**：此前幂等缓存命中后会直接回放成功响应，即便对应租约已被释放或已过期，调用方拿到的租约 ID 实际上不再占用容量。例如控制面准入检查拒绝并释放了一个已授予的租约后，同一 `(request_id, attempt_no)` 的重复请求仍会收到“成功”。
  - `scheduler/crates/scheduler-core/src/engine.rs`：新增 `cached_acquire_reply`，`acquire_inner` 与 `switch` 共用；缓存命中但租约不存在或已过期时返回 `lease_not_found`，调用方须使用新的 request 或 attempt。仍然有效的重复请求保持原有幂等行为。
  - **行为变化，升级前请知悉**：对已释放/过期租约的重复 acquire/switch 现在返回 `lease_not_found`，不再返回旧的成功回复。本仓库 Node 侧每次切换都会推进 `attemptNo`，且 switch 失败不写入幂等缓存，未发现会在释放后复用同一 `(request_id, attempt_no)` 的路径；外部直接调用调度器 API 的调用方需自行确认。
  - 测试 `scheduler-core/tests/tier_rank_health_tests.rs`：新增已释放 acquire 租约、已释放 switch 租约、过期未回收租约三个回归，均在未修补代码上失败。
- 部署说明：零数据库迁移、零 `deploy/payload.json` 变更；仅 Rust 调度器变更，随控制面镜像升级后重启即可。

## 1.4.271 — 2026-11-29 · CRAG 本地能力拒绝不再冷却健康节点（外部贡献）

- **本地创建的能力拒绝按 `request_protocol` 上报，不再让健康节点进入冷却（#2106，外部贡献 `DNAlec`）**：零注入要求在旧版 CRAG 槽位上做空提示替换时，`prepareCragPrintBody` 会在推理前本地拒绝；此前 `FailoverRunner` 把它当作 `transport` 报给 Rust，尽管 Node 策略明确要求不冷却，健康节点仍被冷却。
  - `src/lib/pool/failover-runner.mjs`、`src/lib/protocol/crag-print-prompt.mjs`：用私有 `WeakSet` 标记本地创建的能力错误，并以 `request_protocol` 上报；保持 HTTP 503、错误码与直接切换到兼容槽位的行为。上游响应或抛出的同名错误码拿不到这个豁免。
  - `scheduler/crates/scheduler-proto/src/types.rs`、`scheduler-core/src/health.rs`：新增对应的 Rust 请求故障类别，本地校验既不能制造、放大，也不能清除节点健康惩罚；已有的真实冷却保持不变。
  - **行为变化，升级前请知悉**：Node 与调度器需要一起升级；控制面镜像从源码构建调度器，所以随镜像升级即可，不要单独替换其中一个。
  - 测试：`test/unit/crag-local-capability-runtime.test.mjs`（新增）、`crag-opt2a-scheduler-m1b-joint.test.mjs`、`scheduler-core/tests/tier_rank_health_tests.rs`。覆盖本地拒绝后仍能同时持有两个并发租约、同名上游错误/传输失败/超时仍会冷却节点。
- 部署说明：零数据库迁移、零 `deploy/payload.json` 变更；含 Rust 调度器变更，需随控制面镜像整体升级后重启。

## 1.4.270 — 2026-11-29 · Gemini 基础别名与显式推理档位不再被 M3 准入误判为池耗尽（外部贡献）

- **M3 准入与模型解析使用同一套默认/请求推理档位（#2108，外部贡献 `DNAlec`）**：此前 Gemini 请求解析与 M3 兼容性闸门各自取默认/请求档位，基础别名（如 `gemini-4-hydrogen`）即使默认变体存在也可能被当作池耗尽拒绝；显式指定的非默认档位同样会被误拒。
  - `src/lib/gemini/scheduler.mjs`、`src/lib/scheduler/scheduler-runtime.mjs`：把请求的推理档位传给 M3，并复用现有模型解析器、默认档位策略与账号目录判定兼容性；模型、属主、API 密钥与允许节点的限制保持不变，**不改变配额准入**。
  - 测试 `test/unit/scheduler-gemini-alias-regression.test.mjs`（真实调度器回归）覆盖：基础别名、仅 high 账号的显式 high 档位、缺失默认变体、不存在的模型，以及属主/密钥/节点范围隔离。
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.269 — 2026-11-28 · Stage 1 10K RPM 热路径与 PG/Redis I/O 优化（含 PG 迁移 `012`）

- **Stage 1 高并发热路径与 PG/Redis I/O 深度优化（#2129）**：针对 Phase 0 真 PostgreSQL 18.6 + Redis 8 20K 回放基准归因的 Top 5 主线程 `Atomics.wait` 阻塞与日志写放大瓶颈，完成三路并行重构（100% 兼容 SQLite 与无 Redis 降级）：
  - **调度器 L1/L2 精简快照与双 PK 索引查询**：`AccountRuntimeRepo.schedulingSnapshot()` 移除 `COALESCE(a.id, r.account_id) IN (json_each(?))`，改写为双 PK 索引子查询 `FULL JOIN` 并新增异步 `pgPool` 批量加载器；`SchedulerCache` / `SchedulerSnapshotCache` 实现 2s 新鲜 / 10s SWR 宽限 + Redis L2（`sched:snapshot:v1` + `sched:rev`）+ 单飞后台刷新与跨实例 Pub/Sub 失效；`SchedulerRuntime` 移除 200-VM 同步循环，稳态 O(1) 读取共享快照并在 PG 模式走异步 `pgPool` `UNNEST` 批量排干。
  - **热路径 `Atomics.wait` 清零（配额 / 调度 / Sticky / 并发批量读）**：`ConcurrencyCache.getBatchConcurrency()` 叠加 200ms 进程内短 TTL 缓存 + Promise coalescing (`singleflight`) + `{ fresh: true }` 绕过；`AccountQuota` 移除 `_batchAllocsStmt` `ROW_NUMBER()` 全表扫 `account_allocations`，改为进程内每账号 5 条近期分配环 + PG 异步 `CROSS JOIN LATERAL` 索引查询，`ingestHeaders()` 改为 L1 + Redis Hash 原地更新 + Dirty-Set `1000ms` 异步 `pgPool` `UNNEST` 合批刷盘（仅 429 / 耗尽 / 超安全线等高危态触发跨实例 `bumpRevision()` 失效，常规刷盘不触发调度与面板缓存雪崩），并接线 `src/server.mjs` 启停与优雅关停排干；`PoolScheduler` 与 `StickyRouter` 在 PG 模式全面走 Redis 优先 + 异步 `pgPool` 与共享调度快照。
  - **`PgLogWriter` `UNNEST` 通道池、安全索引瘦身（PG 迁移 `012`）与实时态 50ms 微批**：`PgLogWriter` 升级固定参数 `UNNEST` 批写（`usage_logs` 76 列 / `request_attempts` 28 列 / `request_log_debug` 3 列，严格对齐 PG 18 类型）+ 多并发 writer 通道池 + 事务级 `SET LOCAL synchronous_commit = off`（`VM2API_LOG_SYNC_COMMIT` 可配）；新增线上安全幂等迁移 `012_optimize_usage_logs_and_attempts_indexes.sql`，删除 `request_attempts` 重复索引 `idx_request_attempt_request`、将 `usage_logs` 二级索引由 18 压降至 9（7 全量 + 2 部分索引）、补齐 `account_allocations` 复合索引 `idx_alloc_account_id_desc (account_id, id DESC)`；`LiveLogCache` 升级 50ms/64 条微批 Pipeline 并在 `closeCacheRuntime()` 停机前排干；`/api/panel/request-logs/stats` 在 15s SWR 缓存外实时叠加 `pg_log_writer` / `inflight_count`。
  - **真 PG 18.6 + Redis 8 基准复测**：4 实例 1200 RPM（100K 上下文 ~403KB/req，200 VM）下 0% 代理错误吞吐由基线 ~240–300 RPM 提升至 **1,134.2 RPM**（~4.7–5×），主线程 `Atomics.wait` 由 636–963 次/req 降至 **26.77 次/req**（↓24–36×），面板 `dashboard` p95 由 15.8s 降至 **4.89s**，闭环校验 4/4 全绿（`usage_logs` 0% 丢失、`api_keys` 账单 0 误差、`PgLogWriter` 0 丢 0 错、Redis `live:inflight` 0 孤儿）。
- 部署说明：包含 **PostgreSQL 迁移 `012_optimize_usage_logs_and_attempts_indexes.sql`**（控制面启动时自动幂等应用，仅清理重复/低效索引并新增 `idx_alloc_account_id_desc`，SQLite 不受影响）；零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.268 — 2026-11-28 · fork 会话与父会话转发相同的 Bash 历史命令，恢复 fork 首轮的提示缓存复用（外部贡献）

- **保留客户端回传的 Bash 命令，使父会话与 fork 的历史前缀一致（#2124，外部贡献 `Gitforxuyang`）**：同一段 Bash 历史在父会话与新 fork 中此前可能被转发成两种文本，导致 fork 首轮无法复用父会话的提示缓存。例如模型返回 `cd /example && pwd`，客户端随后在工具调用历史里回传 `pwd`：父会话命中工具调用回放记录，会补回目录前缀、转发 `cd /example && pwd`；新 fork 没有这条记录，转发 `pwd`。命令位于历史前部时，缓存前缀就此分叉，后面再多相同消息也无法命中。
  - `src/lib/protocol/issued-tool-replay.mjs`：回放工具块时，对 `id` 与名称都匹配、且客户端回传了字符串 `input.command` 的 Bash 调用，保留客户端回传的命令，而不是用服务端记录的命令覆盖。回放块来自每次从存储字符串重新解析出的副本，不会改写存储的记录；非 Bash 工具、`id` 不匹配的调用行为不变
  - **行为变化，升级前请知悉**：对 Bash 调用，父会话转发给上游的 `input.command` 现在是**客户端回传的命令**，不再是服务端记录的原始命令；两者不同时（如上例），父会话的历史文本会从 `cd /example && pwd` 变为 `pwd`。这是为了让父会话与 fork 一致而有意为之
- **补记：#2122 已随 `1.4.267` 发出，当时的发布说明遗漏了它**。`1.4.267` 的二进制与源码中包含该修复（`unrestCodexNode`），但 `1.4.267` 的说明只写了 #2121：
  - **Codex 重新授权后清除 Rust 调度器侧的节点惩罚（#2122，Fixes #2086）**：吊销的 Codex 凭据会把节点按 `oauth_revoked`、`until = MAX_SAFE_INTEGER` 永久停放；重新授权此前只清了 JS 侧（`clearOpenAIAccountHold`），没清 Rust 调度器自己的惩罚，所以额度查询正常、派发却一直报 `pinned node codex_vm:… is busy`，要重启调度器才恢复。现在 Codex 凭据导入（`commitImportedCodexVm`）与令牌刷新成功路径会同步调用新增的 `PoolScheduler.unrestCodexNode`（`unrestVmNode` 因硬编码 `claude_vm` 清不到 Codex 节点，其契约不变）
  - 已知边界：未在真实 Codex 账号上复现；「吊销会让 Rust 持有惩罚」这一环是读 `handle-codex.mjs` 与 `health.rs` 推断的
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.267 — 2026-11-28 · 优化 Claude Code ↔ CRAGGemini 原生边界并钉选 `0.5.5` 签名载荷

- **优化 Claude Code 与 CRAGGemini 边界并钉选 `payload-2026.11.28-gemini-0.5.5`（#2121，配套 `antigravity-cli-proxy#25`）**：围绕 Claude Code 稳定直连原生 Gemini（如 `gemini-vm/gemini-4-hydrogen-high`），系统性收敛跨仓协议契约、空转容错、会话粘性与工具历史保真：
  - **跨仓能力协商与无损直传**：`/infer-target` 与 `direct-client.mjs` 同时协商 `/internal/health` 的 `capabilities` 数组与 `protocol_capabilities` 对象（旧内核自动兼容回退）；新增 `X-Craggemini-Wire-Protocol`（`anthropic` 零转换直传、`/v1beta` `gemini` 无损保留 `thought`）、`X-Craggemini-Provider-Result: 1`（消费并严格剥离 `event: kin_provider_result` / `x-kin-provider-result`，统一 uncached `input_tokens` 与 `total_tokens = in + cache + out` 计费口径）及 `X-Craggemini-Session-Reset: 1`；直传路径剥离客户端可控内部字段并锁定网关配置的 `system_prompt_mode`。
  - **空转拦截、预提交缓冲与 409 恢复**：延迟 `message_start` 并引入 15s thinking 预提交缓冲（提交后才发保活心跳，切号前重置缓冲防串帧）；拦截空可见输出、`provider_complete=false` 与异常 `finishReason`（`MALFORMED_FUNCTION_CALL`/`UNEXPECTED_TOOL_CALL`/`TOO_MANY_TOOL_CALLS`/`OTHER`，已见有效工具调用时保持 `'tool'`）为可切换 502 且不误触发 `unschedulable_on_502`；全量 409 冲突码归类为 `gemini_session_conflict`；提升默认 `timeout_ms=300000`、`idle_timeout_ms=180000`、`TURN_TIMEOUT=305`、`shm.request_mb=16` 与请求体上限 `64 MiB`。
  - **会话粘性与多租户隔离**：修复无头 `/v1beta` 非探测首轮 T1→T2 `identity_id` 漂移（短探测/纯 `<system-reminder>` 维持随机 UUIDv4）；出站 `conversation_id` 改为按租户、分组池与 API 密钥隔离的确定性 `cs_<sha256>`（故障/409 恢复派生 `:r<epoch>`，`derived_*` 并发 409 隔离至独立随机会话且不发 reset）；全量扫描尾部 `user` 消息提取 `continuationCallIds` 并通过 `pinNodeKey` 钉入 Rust 调度器。
  - **工具历史保真与 CC 路由放行**：能力门控去 `\u200B`（旧内核默认维持 `sanitizeNativeTuiText`，新内核关闭斜杠转义）；保留 `tool_result.is_error`、`/v1beta` 原始 `functionResponse` 键、`[tool_result, text]` 单 `user` turn、跨文本 `thoughtSignature`、附件归属与 `anyOf`/`oneOf` 说明；`/v1/messages` 与 `/v1/messages/count_tokens` 放行任意 `<prefix>/` Gemini 模型、`master` 密钥及绑定含 Gemini 成员分组池的受管密钥，修复 `targetPlatform === null` 误判 `hasOwnedVm=true`。
  - **载荷钉选与文档同步**：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 更新至 `payload-2026.11.28-gemini-0.5.5`（CRAGGemini `0.5.5`，零密钥轮换，公钥 `f6e3ef3a...` 与官方 `agy` 摘要不变），同步更新 `docs/gemini-host.md`。
- 部署说明：本次改动相对 `1.4.266` 零数据库迁移、零 Rust 变更；更新了 `deploy/payload.json` 中的 `geminiDefaultLinuxAmd64`（`payload-2026.11.28-gemini-0.5.5`）及宿主脚本 `scripts/gemini*.py`，升级时需同步更新控制面镜像、宿主脚本与 CRAGGemini `0.5.5` 签名载荷（若暂未同步新载荷，vm2api 能力门控自动兼容旧版 `0.5.4` 载荷）。

## 1.4.266 — 2026-11-28 · 修复 PG 18 账单批写类型冲突、恢复清全缓存与断连在飞孤儿，新增 20K 回放基准套件

- **修复 PostgreSQL 18 + Redis 8 真实闭环验证暴露的 3 项缺陷（#2119）**：承接 `1.4.264`（#2102）后的真库端到端与压测验证，根治以下 3 个问题：
  - **`api_keys` 批写 PG 18 参数类型冲突与空串强转**：`ApiKeyStore._applyUsageBatchToPg` 统一将 `$1` 绑定为 `$1::text`，仅在 `EXTRACT(EPOCH FROM ...)` 中使用 `($1::text)::timestamptz` 与 `NULLIF(k.window_*_start, '')::timestamptz`，避免 PG 18 类型冲突及空串强转报错导致账单清零；`flushPendingUsage()` 保留 `readdDirtyKeyUsage` 防丢语义并补充失败计数/最近错误（`usageFlushStats()`）与 30s 节流 `console.error`；`startUsageFlusher()` 改为单 tick 最多排干 16 批（每批 200 keys，防重入）
  - **备份恢复清全缓存与本地快照**：在 `src/lib/cache/index.mjs` 新增并导出 SSOT 方法 `invalidateAllCaches()`（覆盖 `apikey:`、`billing:`、`sched:`、`dash:`、`entity:`、`risk:`、`live:` 全部 7 前缀，清理 `dashboard.snapshotCache`、`liveLogs`、`apiKeys.negCache`、`scheduler.snapshots`，并通过 `registerLocalCacheClearer` 联动清除 `RefusalGuardsRepo` 进程内快照）；`BackupService.restoreBackup()` 在 PG 与 SQLite 恢复分支统一调用，根治恢复后读出旧脏用户
  - **`vm2api:live:inflight` 断连孤儿清理**：`RequestLogStore` 新增幂等 `bindLifecycle()` / `abort()`（监听 `req` `aborted`、`req` `close` 仅 `!req.complete`、`res` `close` 仅 `!res.writableFinished` 并预检已断开请求），`handleProtocol` / `handleSearch` / `handleImages` 增加 `try/finally` 退出兜底并保持 `res.on('finish')` 兼容，确保超时断连或异常早退时 `vm2api:live:inflight` 与 `vm2api:live:sess:conc:*` 零孤儿残留
- **新增 20K RPM × 100K 上下文脱敏回放基准套件与 Phase 0 基线报告（#2116）**：新增 `scripts/bench-20k/` 隔离压测与闭环零丢/零漂移校验脚本、合并单测 `test/unit/bench-20k.test.mjs`（20 用例）与 `docs/performance/phase0-baseline-20k-replay.md`，固化后续性能迭代标尺；离线脱敏语料置于 `.local/bench-20k/` 不入库。
- 部署说明：本次改动相对 `1.4.265` 零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更（若从 `1.4.263` 及更早版本跨版升级，控制面启动时会自动幂等应用 `1.4.264` 的 PG 迁移 `011`）；升级后重启控制面即可生效。
## 1.4.265 — 2026-11-28 · 账号预热面板可见性：阶段汇总、徽章与手动启停（外部贡献）

- **面板显示账号预热进度并支持手动操作（#2048，外部贡献 `grain-lu`）**：账号预热爬坡引擎（`1.4.246` 引入，默认关闭 `enabled: false`）此前在面板上没有任何可见状态。
  - **阶段与徽章**：VM 列表与详情的数据新增 `warmup` 摘要（阶段 `warming` / `paused` / `abnormal`、已累计分钟数、目标 RPM、最近一次致命错误时间），列表行显示预热徽章；仅对已进入预热的 Claude 槽位出现，Codex 槽位不适用
  - **手动操作**：新增 `POST /api/panel/vms/:id/warmup`（手动开始/重新开始，可带 `target_rpm`）与 `POST /api/panel/vms/:id/warmup/graduate`（立即毕业，沿用自动毕业的同一路径恢复分档/默认限流）；Codex 槽位返回 `400`，不在预热中的槽位毕业返回 `409`
  - **「异常」阶段真正可达**：监控循环遇到窗口内的致命错误时现在会落盘 `last_fatal_at` 并记事件，而不是只打日志；窗口内去重（`fatal_window_hours`），持续故障下每个窗口只写一次盘、不会灌满事件历史，「异常」状态不闪烁
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；预热引擎默认仍是关闭的，未开启预热的部署不会看到任何变化；升级后重启控制面即可生效。

## 1.4.264 — 2026-11-28 · PostgreSQL + Redis 热路径与实时日志 I/O 优化（含 PG 迁移 `011`）

- **缓存底座、面板读、请求热路径、日志批写四块性能优化（#2102）**：针对 PostgreSQL + Redis 部署，减少面板查询与请求热路径上的同步 PG 往返、修复缓存失效缺陷、把日志落库改为异步批写。
  - **缓存底座**：`MultiTierCacheClient` 的 L2 前缀失效真正清除远端 Redis 键、L1 回填对齐 Redis 剩余 TTL；新增 SWR、进程内 `SnapshotCache`（含 ETag）、`DashboardCache` 分布式 Leader 锁、`EntityCache`（面板用户、分组费率、配置、池授权、VM 归属）与 `LiveLogCache`；常规 `api_keys` 用量更新不再触发全局 `apiKeys.invalidateAll()`；`auth/scheduler` outbox 默认不再写入
  - **面板读**：5 张 `usage_dashboard_*` 预聚合表接入统计查询（非整点时区、SQLite、细粒度筛选自动回退）；VM 列表消除逐账户 N+1；`/dashboard`、`/vms`、`/usage`、`/pools`、`/api-keys`、`/statistics`、`/billing` 等高频接口接入 SWR / SnapshotCache / ETag(304)，面板与调度池写操作后精准失效
  - **请求热路径**：`/v1/*` 鉴权走 L1+L2 缓存与有界负缓存；用户并发、RPM、Sticky、`AccountQuota.snapshot()`、拒答封禁、Thinking 签名查写由 Redis/内存优先；**`api_keys` 用量稳态改为 1.5 秒合批写回**，命中 USD / 请求数 / 消费窗口边界时同步直写以防透支；`server.mjs` 补齐优雅停机排干顺序
  - **日志**：PG 引擎下新增 `PgLogWriter`（多行批写、故障隔离、自动分片避开 65535 参数上限、满队直写不丢日志、停机排干），日志页新增在飞（in-flight）实时展示与稳定行键；`usage_logs` 保留策略清理改为 `ctid` 分批
  - **PG 迁移 `011_drop_duplicate_usage_logs_indexes.sql`**：幂等 `DROP INDEX IF EXISTS`，删除与 `idx_reqlog_ts`、唯一 `idx_reqlog_reqid` 重复的 `idx_reqlog_cost_ts`、`idx_usage_logs_request_id`；SQLite 不受影响
- **升级前请知悉（已知未验证项）**：
  - 作者在合并说明中确认**未在真实外置 PostgreSQL + Redis 上跑端到端与压测**，合并后另有 1 个依赖真实 PG 的用例被跳过；该版本已按项目负责人的决定合并，建议先在灰度/预发环境验证后再全量升级
  - **多实例注意**：`api_keys` 用量稳态为本进程合批、1.5 秒刷盘，额度判断基于本进程快照。蓝绿切换窗口或多副本并行时，额度临界点附近可能出现少量超发；超发量级大致取决于「实例数 × 1.5 秒内的请求量」，这是评审时的推断，**没有测试覆盖也没有实测**；对按额度计费的租户请留意
  - 回退方式：Redis 可用 `REDIS_URL=1` 禁用，自动降级为 L1 + PG `LISTEN/NOTIFY`；SQLite 部署不启用异步 PG 日志写入
- 部署说明：包含 **PostgreSQL 迁移 `011`**（升级时自动应用，仅删除重复索引，可幂等重跑）；零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面生效。

## 1.4.263 — 2026-11-28 · 修复无参工具调用被误判为 `502 native_handoff_invalid`

- **无参工具调用的空 `input_json_delta` 不再残留 `_inputJson`（#2101）**：Anthropic 在流式返回无参工具（如 `CronList`、`ListAgents`）时，会在 `content_block_start`（`input: {}`）与 `content_block_stop` 之间发一条空的 `input_json_delta`（`partial_json: ""`）。`src/lib/protocol/convert.mjs` 的 `applyClaudeSSELineToMessage` 在收尾时用 `if (block._inputJson)` 判断，空串为假值导致整段被跳过、`_inputJson` 没有删除；下游 `native-handoff.mjs` 看到 `Object.hasOwn(block, '_inputJson')` 就把这个合法的无参调用判成 `502 native_handoff_invalid: Native tool batch has invalid identity or arguments`，并让 `issued-tool-replay` 跳过记录。
  - 现在 `content_block_stop` 只要 `_inputJson` 是字符串就收尾并删除；非空串仍走 `JSON.parse`，空串保证 `input` 为对象（`{}`）
  - 安全边界不变：未收到 `content_block_stop` 的截断流仍保留 `_inputJson`，`native-handoff.mjs` 对此的校验没有放宽；非法 JSON 的行为也不变
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.262 — 2026-11-28 · 上游 HTTP 400 按类别清洗，对会话相关的 400 封禁该会话 10 分钟

- **终态上游 400 的分类与 10 分钟会话封禁（#2081）**：请求经过 failover / 修复重试后仍以真实上游 400 结束时，网关统一经 `classifyUpstream400`（`src/lib/core/refusal-guard.mjs`）分类，并只封当前租户下的该会话 10 分钟（不封设备、不降级已有的永久封禁、保留 `hit_count`）。封禁期内同一会话的请求在前置拦截处收到不可重试的 400（`x-should-retry: false`），不再继续冲击上游。
  - **不封会话（清洗排除）**：`account_disabled`（账号/组织被禁用或受限）、`auth_credential`（凭据/鉴权失效）、`billing_credit`（余额或额度不足）、`model_unavailable`、`gateway_local`（网关/内核本地前置拒绝）、`auto_mode_classifier`
  - **封 10 分钟**：`policy_refusal`、`third_party_client`、`context_too_long`（`prompt is too long` 等）、`tool_pair_broken`（`tool_use` 与 `tool_result` 配对损坏）、`thinking_history_broken`、`search_or_cache_invalid`、`media_invalid`、`message_structure_invalid`、`tool_schema_invalid`、`state_reference_invalid`、`beta_or_header_invalid`，以及未能归类的 `unknown`
  - 覆盖 Anthropic 协议、Codex（含 Search / Images / Responses WS）、Gemini 公共路由与 `count_tokens`；Gemini 拦截分支补上 `x-should-retry: false`；中间的 failover / 修复重试跳不会误封，只在终态落盘；`findBan` 修复了会话封禁的过期判断
  - 运营可见：封禁原因为 `upstream_400:<category>`，日志详情与风控面板显示类别与动作（`upstream_400_action`）
- **行为取舍，升级前请知悉**：该功能随「封锁拒答会话」开关**默认开启**（设置项 `refusal_session_block_enabled`，在「前置 → 拒答与封禁」可关闭）。Claude Code 遇到 `prompt is too long` 的标准恢复是「压缩上下文后用同一会话 id 重发」，在该设计下这次重发会在 10 分钟内收到不可重试的 400，`tool_pair_broken` 同理；`max_tokens` 超限当前归入 `unknown`（同样封 10 分钟）。如不希望如此，关闭该开关即可。
- 部署说明：本次改动零数据库迁移（沿用既有会话封禁表，无 DB 迁移）、零 Rust 变更、零 `deploy/payload.json` 变更；升级后重启控制面即可生效。

## 1.4.261 — 2026-11-28 · 文档：vm2api 与 CRAG V4 的协议边界；内核目录标注历史 V4 载荷的升级建议

- **`vm2api` ↔ CRAG 协议与整流边界文档与内核目录 label（#2093）**：
  - `docs/PROTOCOL.md`：「CRAG native V2 部署边界」更新为「CRAG Native V4 部署与协议边界」；新增「`vm2api` ↔ CRAG 协议与整流边界（Claude Code `2.1.321`）」，写明网关入口的协议转译、第三方 `system` / `role=system|developer` 文本搬迁、CRAG 最终出口 `2.1.321` 结构整流（`src/lib/protocol/crag-321-rectifier.mjs`）与槽内 CRAG 的职责划分；新增「历史 CRAG V4 载荷升级策略（`3.1.26`–`3.1.30` → `3.1.31`）」
  - `src/lib/admin/kernel-catalog.mjs`：仅更新 `CRAG_PINNED_RELEASES` 中 `3.1.31`（标注「推荐」）与 `3.1.30` / `3.1.29` / `3.1.27` / `3.1.26`（标注「历史·建议改用 3.1.31」）的展示 `label`；所有 `tag` / `size` / `sha256` / `manifestSha256` 保持不变，不覆写历史 Release 的不可变附件
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更、零协议行为变更；仅文档与面板内核列表中的展示文字，升级后重启控制面即可。

## 1.4.260 — 2026-11-28 · CRAG 出口新增 Claude Code 2.1.321 结构整流器

- **CRAG 最终出口统一执行 2.1.321 结构整流（#2089）**：新增 `src/lib/protocol/crag-321-rectifier.mjs` 作为单一真值，在 `prepareCragRequest`（严格官方透传与非严格/第三方两条分支）以及 `count_tokens`（`user-count-tokens.mjs`、`go-worker-client.mjs` 的 `countTokensViaKernel`）出口调用，把不合法或版本漂移的结构改写成 2.1.321 的合法等价形态，而不是放行到上游触发 400。
  - **合法请求零修改**：已满足结构与 `cache_control` 不变量的请求原引用返回，不破坏官方缓存前缀与续传哈希；仓库内真实官方抓包夹具（2.1.303 骨架）在严格与非严格模式下均零修改且幂等
  - **`role: "system"` 整流**：非指令的 `role: "system"` 不能位于首位，必须紧跟 `user`（或以服务端 `*_tool_result` 结尾的 `assistant`）之后；首部的 `tool_addition(tool_definition)` 提升到顶层 `tools[]`（按 `name` 去重），首部纯文本提升到顶层 `system[]`，`tool_removal` / `tool_reference` / `clear_at` 延后到首条 `user` 之后；中段与尾部的违规系统回合延后或前置 `user("continue")`；连续的非指令系统回合合并；`role: "developer"` 归一为 `system`；directive-only 的空 `system` 回合保留
  - **非 `system` 回合中的工具块**：`user` / `assistant` 内的 `tool_addition` / `tool_removal` 抽出为合法的 `role: "system"` 回合
  - **字段整流**：`thinking.budgetTokens` → 整型 `budget_tokens`；`output_config.effort` 清理并小写；`output_config.format` 的 object schema 补 `additionalProperties: false`；剥离 `annotations`；整流后统一执行 `repairCacheBreakpoints`（修复 `thinking.cache_control`、超 4 个断点与重排引发的 `5m → 1h` 倒挂）；`canonicalRequest` 校验 `tool_choice` 时识别内联 `tool_definition`
  - **作用范围**：仅 CRAG 原生路径（`cragPrint` 为真）；`cli-node` 路径不经过整流器，输出保持不变
- **测试修复（#2092）**：`go-worker-client.test.mjs` 的「worker canonicalizes passthrough bodies before either kernel」此前对两条内核路径共用同一期望，#2089 合入后在 dev 上失败 1 例；现按 `cragPrint` 分路径断言。纯测试改动，无用户可见变化
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零 `deploy/payload.json` 变更；协议层改动随控制面重启生效，CRAG 内核载荷字节未变。

## 1.4.259 — 2026-11-28 · V4 协议纯度收口（内联 `tool_choice`、首部 `role: "system"` 控制回合）与 CRAG `3.1.31` 钉选

- **内联工具与首部系统控制回合的协议不变量收口（#2085）**：
  - `src/lib/protocol/model-policy.mjs`：`validateToolChoice` 识别 `body.messages` 中内联的 `tool_addition`（`tool.type === 'tool_definition'`）工具，`tool_choice`（`auto` / `any` / `tool`）指向内联定义的工具时不再在入口被误判为 400
  - `src/lib/protocol/crag-whitelist.mjs`：`tool_choice.type === 'tool'` 只匹配顶层 `tools` 或内联 `tool_addition (tool_definition)`，缺少定义的裸 `tool_reference` 会被拒绝
  - `src/lib/protocol/sanitize.mjs`：首部 `role: "system" | "developer"` 回合只上提纯文本块，`tool_addition` / `tool_removal` / `tool_reference` 等协议块原位保留；非空的首部 `clear_at` 回合保持原位且多遍处理幂等，空的 `clear_at` 回合不再绕过首部 user 守卫；`mergeConsecutiveAnthropicMessages` 新增 `preserveConsecutiveSystem` 选项
  - `src/lib/protocol/outbound-attempt.mjs`：第三方 `role: "system"` 折叠时保留相邻系统控制回合各自的消息级 `cache_control`，不再合并成一回合
  - `src/lib/protocol/anthropic-policy.mjs`：收紧内联 `tool_definition` 守卫（非数组、`name` 非空、未改动时不克隆、`tool_definition` 提前返回）
- **CRAG `3.1.31` 载荷钉选（#2085，配套 `dofastted/crag#44`）**：`deploy/payload.json` 的 `crag_release` 升级至 `payload-2026.11.28-crag-3.1.31`，并在 `src/lib/admin/kernel-catalog.mjs` 注册 `3.1.31`（收口 `wire.rs` Beta SSOT、门控 diagnostics 注入、移除重复的 runtime beta 推导）；零密钥轮换，沿用现役 `issuer_public_key_id=9dbb4bc2…` / `payload_key_id=835451e2…`，CRAGGemini 载荷不变，`3.1.30` 及更早版本保留可回退
- 部署说明：本次改动零数据库迁移、零 Rust `kin-scheduler` 变更；`deploy/payload.json` 仅更新 CRAG 载荷（`crag-v2` 三个资产与 `crag-v2-licensed-amd64.tar.gz`），`kin-kernel` / `cli-node` / `wrap-cli` 与 CRAGGemini 字节未变，既有 `wrap` / Codex / 老 `kincli` 槽位预期 **`SLOT_SYNC=skip`**；需要在 CRAG 槽位使用 `3.1.31` 时，按内核目录单独安装或切换。协议层改动随控制面重启生效。

## 1.4.258 — 2026-11-28 · 控制面 Gemini 熔断改按 `gemini.pool.circuit_*` 生效

- **控制面 `gemini:<环境 id>` 单元熔断跟随 `gemini.pool.circuit_*`（#2084，外部贡献）**：此前 `gemini.pool.circuit_failure_threshold` / `circuit_open_ms` 只通过 `apply-policy` 下发给 CRAGGemini 内核，控制面这一层的 Gemini 环境熔断实际借用的是 Claude 的 `pool.circuit_*`——在面板里改 Gemini 的熔断阈值（包括设为 `0` 关闭）对控制面不生效，环境详情里显示的 threshold / open_ms 也是 Claude 的值。
  - `src/lib/pool/unit-circuit.mjs`：新增按 id 前缀的作用域 `configureScope` / `clearScope` / `settingsFor`，`inspect` / `admit` / `recordFailure` / `view` 按单元所在作用域取阈值与冷却时长，取最长匹配前缀，无匹配时用全局值；作用域阈值为 `0` 时该作用域不熔断（不计失败、始终放行、面板显示 closed）
  - `src/lib/admin/routing-runtime.mjs`：`configureUnitCircuit` 在配置全局值后，用 `normalizeGeminiRouting(routing.gemini).pool` 配置 `gemini:` 作用域；保存路由时 `body.pool` 或 `body.gemini` 任一存在即重新配置（此前只看 `body.pool`）
  - Claude 单元仍按 `pool.circuit_*`，不受影响；两边保持默认 `3 / 30000` 时行为不变
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零前端改动；升级后重启控制面即可生效，若运营曾在面板把 Gemini 熔断阈值设为 `0`，升级后控制面这一层才会真正关闭 Gemini 熔断。

## 1.4.257 — 2026-11-28 · Gemini 多租户代理出口隔离、上游错误语义保留与 V4 headless 容量对齐

- **Gemini 多租户代理出口隔离与目录过滤（#2079）**：
  - `src/lib/gemini/routes.mjs`：`proxyEgressOptionsFor` 在取认证信息前先做租户归属校验——租户环境只能用平台共享代理或自己的代理，平台环境只能用无归属代理，别的租户的代理一律返回 `null`；`warmGeminiEnvironments` 与 `createGeminiTerminal` 按环境归属解析代理与 `egress_options`，租户环境的预热与终端不再丢失出口选项
  - `src/lib/admin/catalog-monitor.mjs`、`src/lib/admin/panel-routes.mjs`、`src/server.mjs`：`syncGeminiCatalog` / `createCatalogMonitor` 经 `resolveGeminiProxyEgressOptions` 把 `egress_options` 带到模型目录拉取
  - `src/lib/gemini/scheduler.mjs`：对外部传入的 `catalogSnapshot` 增加 `ownerScope` 与 `allowedEnvIds` 过滤，托管号池路径行为不变
- **上游错误语义保留（#2079）**：`mapUpstreamError` 新增 `crag_prompt_too_large`（400）、`pool_forbidden`（403 `permission_error`）、`crag_prompt_replace_empty_unsupported`（503 `overloaded_error`，不可重试）并补入 `STRICT_LOCAL_GATEWAY_CODES`；旧槽位抛出 `crag_prompt_replace_empty_unsupported` 时保留 503 语义，混合池内直接切换到支持的节点，耗尽时向客户端保留 503（`src/lib/core/errors.mjs`、`src/lib/pool/{upstream-error-policy,failover-runner}.mjs`）
- **V4 headless bridge 容量对齐（#2079）**：槽位持久化并透出 `capabilities` / `kernel_generation` / `transport`（`kernel-install.mjs`、`vm-registry.mjs`、`kernel-catalog.mjs`），`isHeadlessBridgeSlot` 识别 `kernel_installation.transport === 'headless_bridge'` 与 `kernel_generation >= 4`；容量对账器、看门狗、`seatCapOf` / `seatCapForVm` 与 `/api/panel/pools` 统一按同一份能力计算有效槽位数，避免面板座位数与内核实际容量不一致
- 部署说明：本次改动零数据库迁移、零 Rust 变更；升级后重启控制面即可生效，V4 内核槽位的座位上限会按其声明的能力重新计算。

## 1.4.256 — 2026-11-28 · Gemini 单次上游 502 不再把健康账号永久摘出调度

- **瞬时 `upstream_502` / `proxy_502` 的 unschedulable 标记 10 分钟后自动过期（#2077，Fixes #2049）**：此前一次上游 502 会把 `settings.gemini_slot_prefs[envId].unschedulable` 持久化，而全仓没有任何自动清除路径（周期检查的自动恢复只覆盖 `reauth_required` / `verification_required` / `location_unsupported` / `ineligible`），健康账号因此被永久摘出调度，所有 Gemini 请求返回 `429 gemini_pool_overloaded`，只能手动 `recover`。
  - `src/lib/gemini/slot-prefs.mjs`：`get()` / `resolved()` / `all()` 读取时判定，瞬时原因的标记距其 `at` 满 10 分钟即过期，并从存储中删除；新的 502 会重新计时；升级前已落盘的旧 502 标记按其既有 `at` 过期，无需迁移
  - 确定性状态（`reauth_required`、`verification_required`、`location_unsupported`、`ineligible`）与运营手动 `schedulable:false` 不受影响；`gemini.failover.unschedulable_on_502=false` 仍可整体关闭该标记行为
  - 10 分钟为固定默认值，未做成配置项；issue 中「面板取消进行中的授权」一项未处理（独立接口，另行跟进）
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零前端改动；升级后重启控制面即可生效，已被 502 标记的账号会在各自 `at` 满 10 分钟后自动恢复。

## 1.4.255 — 2026-11-28 · 虚拟机面板透出 Rust 调度器 `node_cooldown`，测试链接给出准确原因

- **面板显示与调度器一致：`node_cooldown` 不再被当成「可用」（#2069，Fixes #2057）**：Rust `kin-scheduler` 在连续上游拒答（如 `content_filter_refusal`）等情形下会让槽位进入节点级冷却并将其排除出派发，状态落在 `scheduler_node_penalties`，但面板此前只读 JS 侧的运行时冷却，于是该槽仍显示「可用 / 正在接单」、`diagnose` 全绿。
  - `src/lib/scheduler/scheduler-runtime.mjs` 新增只读的 `activeNodePenalties()`，`src/lib/pool/pool-scheduler.mjs` 暴露为 `nodePenalties()`：仅取 `claude_vm`、节点级（`model_scope='*'`）、有时限的惩罚，模型级与永久惩罚不计入冷却
  - `src/lib/admin/panel-api.mjs` 的 `enrichVm` 将其并入 `cooldown_until` / `cooldown_reason`（`node_cooldown:<原因>`），槽位在 `/#/vms` 归入受限区并显示「冷却中」，「清冷却」入口随之可用（既有的 `cooldown/clear` 会同步解除 Rust 节点冷却）；列表与详情新增 `node_cooldown: { until, reason, left_ms }`；Codex 槽不受影响
  - `src/lib/admin/vm-test-chat.mjs`：测试链接的 pin 请求被调度器拒绝且该槽确在冷却时，返回 `code: node_cooldown` 与剩余分秒，调度器原文保留在 `upstream_message`，不再显示笼统的 `pinned node ... is busy · upstream_overloaded`
- 部署说明：本次改动零数据库迁移、零 Rust 变更、零前端改动（前端已按 `availability` / `cooldown_until` 分区）；升级后重启控制面即可生效。

## 1.4.254 — 2026-11-28 · 热修：`role: "system"` `tool_addition`/`tool_removal` 400、内联工具改写与 CRAG `3.1.30` beta 兼容性修复

- **修复中转/第三方流量触发 `400 messages.*.content: 'tool_addition'/'tool_removal' blocks are only permitted within role: "system" messages` 及重构兼容性回归**：
  - **收口第三方 `role: "system"|"developer"` 折叠路径（`src/lib/protocol/{third-party-system,outbound-attempt}.mjs`）**：`foldThirdPartyRoleSystemMessages` 统一复用 `extractThirdPartySystemMessages`（SSOT），仅搬迁纯文本块到 `messages[firstUser]`，完整保留 `tool_addition` / `tool_removal` / `tool_reference` 非文本块与 `output_config` / `clear_at` / `cache_control` 回合控制原位留在 `role: "system"`。
  - **首条 `role: "system"` 工具控制回合保留（`src/lib/protocol/sanitize.mjs`）**：`normalizeAnthropicMessages` 对首条 `user` 之前的 `role: "system"` 消息保留 `tool_addition` / `tool_removal` 块在 `role: "system"`（混合文本仍上提至顶层 `system`），且不再误插 `{ role: 'user', content: '.' }`。
  - **内联工具名与描述统一改写与白名单放行（`src/lib/protocol/{anthropic-policy,crag-whitelist}.mjs`）**：`scrubToolReferenceFields` 同步改写 `tool_addition.tool.definition.{name,description}` 并将内联声明纳入 `toolByName`/`declared` 索引后再对齐 `tool_choice.name`；`sanitizeCragBodyWhitelist` 在校验 `tool_choice: { type: 'tool', name }` 时识别消息中 `tool_addition` 声明的内联工具。
  - **官方 `count_tokens_v1` 请求头透传（`src/lib/protocol/user-count-tokens.mjs`）**：经严格校验的官方 Claude Code 流量调用 `count_tokens_v1` 时透传 `extractCragCallerHeaders` 与 `anthropic-beta`，第三方流量仍保持 `{}`。
- **钉选 CRAG V4 `3.1.30` 延续载荷（`dofastted/crag#43`、`payload-2026.11.28-crag-3.1.30`，零密钥轮换）**：
  - 修复 `wire.rs::scan_body_features` 遗漏顶层 `body.cache_control`（`1h` / `evict_on_complete` / `scope`）、`synthesize_betas` 误将 `claude-haiku-5-5` 判为旧 Haiku 及 `/v1/messages/count_tokens` 缺少按需 beta，并修复 `runtime.rs::collect_body_feature_betas` 对 `fast-mode-2026-02-01` 与 `compact_20260904` 的门控。
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 升级至 `payload-2026.11.28-crag-3.1.30`（沿用生产公钥 `9dbb4bc2…` / 载荷密钥 `835451e2…`，保留 `3.1.29` 可一键回退）。
- 部署说明：本次热修零数据库迁移、零前端与 `bin/` 变更；更新控制面至 `v1.4.254` 并刷新宿主 `share/crag/kernels/v2/amd64/` 与共享仓 `store/crag/current -> versions/3.1.30` 后滚动重载 CRAG 槽即可生效。

## 1.4.253 — 2026-11-28 · 清理 M3 切换后无人读取的号池/故障转移配置键与面板滑块

- **删除 M3 切换（v1.4.243）后没有任何读取方的 routing 键（#2063）**：
  - 移除 `pool.sticky_wait_timeout_ms`、`pool.seat_grace_ms`、`pool.seat_budget_reserve_pct`、`pool.kernel_lease_queue_grace_ms`、`pool.heartbeat_stale_ms` 与 `failover.session_queue_timeout_ms` 的默认值、归一化与 `src/config/routing.json` 条目（`src/lib/pool/{pool-scheduler,failover-runner}.mjs`）；已存有这些键的 `routing.json` 照常加载，未知键原样透传、不读也不报错，生产配置无需修改
  - 设置页「号池」移除不再生效的「每席位预算预留」滑块与余量阶梯图、「粘性等待」滑块，排队时间线只画全局排队一条线，与 Rust 调度器立即溢出一致（`web/src/features/settings/{pool-pane.tsx,routing-draft.ts}`）；`docs/INFERENCE.md`、`docs/API.md` 同步改写，`session_queue_timeout_ms` 改指向号池级配置（`scheduler_pools.session_queue_timeout_ms`，该列未改动）
  - 保留仍在生效的 `pool.circuit_failure_threshold` / `pool.circuit_open_ms`（`unitCircuit` 全局单例仍由 Claude 与 Gemini 调度共用）
- 测试修复（#2066）：`test/unit/failover-runner.test.mjs` 的 mock 调度器现在与生产契约一致，识别 `skipSessionGate`；此前 #2056 合入后「batch 成员并发不串行」用例会永远等待 mock 会话锁，整文件撞到 300s 上限（dev 的推送 CI 只跑被改动的测试文件，因此未被发现）。纯测试改动，无用户可见变化
- 部署说明：本次改动零数据库迁移、零 Rust 变更；仅删除无读取方的配置与面板控件，升级无需额外操作。

## 1.4.252 — 2026-11-28 · 补回 M3 切换丢失的 238 调度规则（Fable 闸、节点闸、借号不搬 pin、续聊不跨号等）

- **恢复 Rust `kin-scheduler` 切换（v1.4.243，#1994）时丢失的 v1.4.238 JS 调度规则（#2056）**：规则加在 Rust 调度器或调用它的 JS 边界上，未回退到 JS 调度；逐条对照表见 `docs/scheduler-m3-parity.md`。
  - **Fable 闸**：`pool.fable_requires_max` 与 `model_denied_until` 恢复生效，Fable 只派到 Max 槽位，池内无 Max 时立即返回 `429 fable_requires_max`，不再把请求派到 Pro 槽后挂满 600s 才 `504`；面板角标与派发共用同一判断（`src/lib/pool/slot-model-gate.mjs`、`src/lib/admin/panel-api.mjs`）
  - **按模型等待闸与节点闸**：冷却中的模型、Fable 族冷却、`7d_oi`、周额度拆分会跳过对应账号；代理未绑定或失配、账号停用、凭据异常、并发为 0、内核故障、离线、worker 不可达的槽位带原因排除，不再接流量（`src/lib/scheduler/{node-gates,scheduler-runtime}.mjs`，遥测新增 `schedulable` / `unschedulable_reason` / `new_sessions_blocked`）
  - **会话与 pin 语义**：`keep_pin_on_model_gate` 借号不搬 pin 与 machine；ephemeral 请求（摘要分叉、短探针）只读地跟随本会话或父会话的 pin；`keep_session_home` 续聊出错不再跨号重放，home 槽 `slot_busy` 时等待，超时返回 `529 session_home_slot_busy`（`src/lib/pool/failover-runner.mjs`）；batch 成员按成员键粘号且不被 SessionGate 串行
  - **耗尽保护分档**：`exhaustion_guard` 的 continuing 档只接已 pin 的续聊、stop 档整槽排除；宿主内存告急时续聊豁免新会话带
  - **Rust 协议**：`AcquireRequest` 新增 `keep_pin_on_model_gate`、`model_gated_node_keys`、`skip_session_gate`，`NodeTelemetryUpdate` 新增 `new_sessions_blocked`，均带 `serde(default)`，旧调用方不受影响
- 部署说明：本次改动零数据库迁移、`deploy/payload.json` 未变；包含 Rust `kin-scheduler` 变更，`v1.4.252` 的控制面镜像会随发布重新构建调度器二进制，升级后重启控制面即可生效。

## 1.4.251 — 2026-11-28 · Codex 控制面对齐 `kin-codex-kernel v0.4.9`：UDS packed 增量、WS `ws_replay` 续接与实时中断

- **Codex 传输与 Responses WebSocket 对齐 `kin-codex-kernel v0.4.9`（#2058）**：
  - **UDS `/packed` 压缩与滚动增量（`src/lib/transport/{codex-kernel-client,go-worker-client}.mjs`）**：仅当 worker 状态声明 `uds_packed_v1` 能力时启用（旧内核走原路径）；发送 1 级 `gzip` 与 64B 滚动 Rabin-Karp copy-span 增量，基底缓存上限 32 MiB / 64 条 / 280s；遇到 UDS miss（`409` + `x-kin-uds-miss: 1` + `x-kin-upstream-sent: 0`）时自动以完整正文重试一次
  - **WebSocket `ws_replay` 增量续接（`src/lib/protocol/{responses-ws,handle-codex}.mjs`）**：向内核传递 `options.ws_replay`（`{}` / `{ previous_response_id }`），请求侧保留完整展开的 `body.input`；`incomplete_details.reason === "interrupted"` 且有最终输出的回合与已完成回合一样进入连接重放缓存
  - **实时 `response.interrupt` 转发**：`x-tap-interrupt === "websocket"` 时转发到 `POST /internal/v1/interrupt`，`204` 保持上游生成不中断，`409` 返回 `response.interrupt.failed` 且不中止连接
  - **遥测与重试安全（`src/lib/pool/codex-slot-pool.mjs` 等）**：从客户端响应中剔除内部 `x-tap-*` / `x-kin-*` 头；`x-tap-turn-timing`（头与 trailer）记入 `logBag.hop_meta.codex_vm_timing.attempts[]`；`x-kin-upstream-sent: unknown` 时停止同账号、传输层与故障转移重试，避免重复提交
- 部署说明：本次改动零数据库迁移；`deploy/payload.json` 未变，`kin-codex-kernel` 仍为既有钉选版本；UDS packed 仅在 worker 声明 `uds_packed_v1` 时启用，实时中断仅在内核返回 `x-tap-interrupt: websocket` 时转发，升级后无需额外操作。

## 1.4.250 — 2026-11-28 · 热修：钉选 CRAG `3.1.29` 修复 V4 工具续接 `409` 死锁与 `inline-tools-2026-09-15` 缺失 `400`

- **CRAG V4 内核双项热修并钉选 `3.1.29` 延续载荷（`dofastted/crag#41`、`payload-2026.11.28-crag-3.1.29`）**：
  - **修复 `409 tool_result submission conflicts with accepted results` 死锁**：修复自 `v1.4.240`（CRAG V4 `69b9cd0`）引入的 `prepare_claim_validated` 回归——原 V3 `claim_batch_with_digest` 的 `ToolTombstone::Replay => 409` 被误并入全历史快照续接路径，导致已认领的 `tool_use_id` 在首次提交因 `499`/断流/升级失败后，只要后续重试触发 `submitted_digest` 变化（如官方 Claude Code 降级非流式并下调 `max_tokens` `128000 → 64000`、CRAG 滚动升级切换 `crag_prompt` / `crag_prompt_spec`、网关重写消息或独立分支续接）即永久死锁在 `409`。现恢复 `3.1.25` 既有全历史快照续接语义：精确摘要重放仍走 `joined_replay` 幂等复用，非精确提交创建独立快照交付，完整保留跨租户隔离（400）、`NotResumable`（400）、`Cancelled`（410）、`account_changed`（409）与 `partial_provider_output_nonretryable` 冷却（409）。
  - **修复 `400 messages.0.content.0.tool_addition.tool: a tool_definition requires anthropic-beta: inline-tools-2026-09-15`**：CRAG V4 `bridge/wire.rs`（`scan_content_block` / `synthesize_betas`，覆盖 `/v1/messages` 与 `/v1/messages/count_tokens`）与 `runtime.rs`（`collect_body_feature_betas`）复用 `prompt::is_inline_tool_addition` 按需追加 `inline-tools-2026-09-15`（仅在消息携带 `tool_addition` 且 `tool.type == "tool_definition"` 时注入，且永不进入 `sticky_rejected_betas`），对齐 `v1.4.239` 及之前行为。
  - **零生产密钥轮换**：沿用生产公钥 `9dbb4bc2…` / 载荷密钥 `835451e2…`；`deploy/payload.json` 的 `crag_release` 升级至 `payload-2026.11.28-crag-3.1.29`，并在 `src/lib/admin/kernel-catalog.mjs` 注册 `3.1.29`（保留 `3.1.27` / `3.1.26` / `3.1.25` 可回退）。
- 部署说明：本次热修仅更新 CRAG V4 签名载荷清单与内核目录，零数据库迁移、零前端或 `bin/` 变更；升级后在宿主刷新 `share/crag/kernels/v2/amd64/` 与共享仓 `store/crag/current -> versions/3.1.29` 并滚动重拉 CRAG 槽即可生效。

## 1.4.249 — 2026-11-28 · `/system` 系统提示词页面重构为 Anthropic / Google 品牌口径

- **`/system` 页面简化重构与按需 JSON 预览（#2051）**：
  - `web/src/features/system/**` 与 `web/src/styles/index.css`：顶部品牌切换仅区分 **Anthropic** 与 **Google**，面板可见文案中不再出现内部内核代号；保存提示改为「已保存 · Anthropic/Google · …」，Google 零注入模式文案由「0提示词」改为「0注入」
  - 新增 `sliding-tabs.tsx`、`raw-json-panel.tsx`、`raw-json.ts`、`google-prompt.ts`：出站 JSON 仅在用户点击「加载 JSON 原始内容」时惰性构造，0注入模式下禁用；`cragGeminiPersonaFromCompat` 等 Google 提示词辅助函数迁入 `google-prompt.ts`
  - 仅前端改动：后端接口与 `craggemini_persona_preset` / `craggemini_system_prompt` 等字段名保持不变
- 部署说明：本次改动零数据库迁移、零后端运行时变更，仅前端静态资源；升级无需额外操作。

## 1.4.248 — 2026-11-28 · 面板「席位」统一更名为「执行位」

- **面板文案：`session_slots`「席位」统一更名为「执行位」（#2043，拆自 #1970）**：
  - `web/src/features/vm/{list-page,vm-detail-card,vm-list-table,vm-rack,vm-rack-blade,vm-scheduling}.tsx` 与 `web/src/features/settings/pool-pane.tsx` 中面板可见的「席位 / 席位上限 / 席位占用 / 席位与流量」改为「执行位」口径，并澄清「物理执行位」与「根会话（主会话）数」的说明；仅文案变更，不改任何接口字段与调度行为
- 测试对齐（#2050）：`web/src/features/vm/vm-list-table.test.tsx` 的 403 文案断言对齐 `gemini-account-status` 现行「Google 403：地区或账号受限」，修复任何改动 `web/` 的 PR 在 `ci / web tests and build` 被基线断言卡住的问题；纯测试改动，无用户可见变化
- 部署说明：本次改动零数据库迁移、零后端运行时变更，仅前端静态资源与文案；升级无需额外操作。

## 1.4.247 — 2026-11-28 · API 端点默认 `body_policy` 切为 `caller` 并修复 `/#/api` 开关即时持久化

- **API 端点 `body_policy` 默认透传调用方原始正文并修复 `/#/api` 开关持久化（#2045）**：
  - 后端 `src/lib/admin/api-endpoints.mjs`（`BODY_POLICIES` 顺位调整为 `['caller', 'persona']`）与 `src/lib/db/repos/api-endpoints-repo.mjs`（`rowEp` / `_epValues` 缺省回退）全链路将默认 `body_policy` 由 `'persona'` 切为 `'caller'`（透传调用方原始请求体，不额外注入项目 persona/system；`'persona'` 保留为显式可选）；新增 SQLite 迁移 `src/lib/db/migrations/073_api_endpoint_body_policy_default.sql` 与 PostgreSQL 迁移 `src/lib/db/pg/pg-migrations/010_api_endpoint_body_policy_default.sql`，在线幂等设置列默认值（PG `SET DEFAULT 'caller'`）并将既有 `'persona'` 行自动回填为 `'caller'`（保留 `CHECK` 约束）。
  - 前端 `web/src/features/anthropic/{index.tsx,endpoint-save.ts}` 与 `web/src/types/panel-api-endpoints.ts` 将新建草稿与 `asBodyPolicy` 默认切为 `'caller'`；已保存端点在 `/#/api` 切换「转发调用方原始正文」开关时即时下发单字段 `PATCH /api/panel/api-endpoints/:id`（`{ body_policy }`），同步更新本地 `stored.bodyPolicy` 与 React Query 缓存（`patchCachedApiEndpoint`），失败时自动回滚并提示，且与完整保存回调保持一致；补齐 `test/unit/{anthropic-console,api-endpoints,database,scheduler-m0-migrations}.test.mjs` 与 `web/src/features/anthropic/endpoint-save.test.ts`。
- 部署说明：本次改动新增 **SQLite 迁移 `073`** 与 **PostgreSQL 迁移 `010`**（在线幂等，启动控制面时自动执行），升级后会将数据库 `api_endpoints` 表中既有 `body_policy = 'persona'` 的端点行自动回填为 `'caller'`（如需项目协议注入，升级后可在 `/#/api` 手动切回 `'persona'`）；零 `deploy/payload.json`、`docker/`、`scripts/gemini-host.py`、`protofront` 或 Rust `kin-scheduler` 变更。

## 1.4.246 — 2026-11-28 · KVM 共享 Store CRAG 原子同步与回滚自愈、账号预热爬坡引擎（opt-in / M3 / PG 18）与 CRAG `3.1.26`/`3.1.27` 热修载荷钉选

- **KVM `crag-debian13` 共享 Store CRAG 版本同步与回滚自愈（#2040）**：
  - `src/lib/vm/wrap-cli-runtime.mjs` 新增 `syncSharedStoreCrag()`、`resolveSharedStoreCragCurrentDir()` 与 `sharedStoreCragWouldChange()`：先经 `verifyCragV2Tree()` 严格验签，再写入不可变版本目录 `store/crag/versions/<version>`（同版本重构建使用 `<version>-<sha8>`，不覆写运行中 KVM 正在 `mmap` 的旧二进制）并原子切换 `current`/`previous` 相对软链，接入 `materializeCragV2()` 与 `inspectKernelChanges()`。
  - `src/lib/vm/vm-runtime.mjs` 在 `buildKvmRunArgs()`、`cragCustomOsDockerMountArgs()` 及 `startVmRuntimeAdmitted()` `preserveCrag` 路径自动同步/补齐共享 store CRAG；`src/lib/vm/{kernel-install,crag-license}.mjs` 与 `src/lib/admin/kernel-catalog.mjs` 在 `restoreCragRollback()` 原子回切 `store/crag/current` 并为 `crag-debian13` 槽位透传 `allowUnbundledStore` / `sharedClaudeStoreRoot`；`src/lib/oauth/claude-auth-login.mjs` 解析真实版本目录避免传软链触发 `crag_v2_symlink`；新增 `test/unit/shared-store-crag-sync.test.mjs`。
- **账号预热爬坡引擎落地与 M3 / PG 18 全链路对齐（#1970）**：
  - 新增 `src/lib/pool/{account-warmup,warmup-monitor}.mjs` 与 `test/unit/{account-warmup,warmup-monitor}.test.mjs`，接入 `src/lib/admin/{panel-api,panel-routes,routing-runtime}.mjs`、`src/lib/oauth/import-commit.mjs`、`src/lib/pool/account-quota.mjs` 与 `src/server.mjs`：默认 `enabled: false`（opt-in），支持新导入/换绑账号自动启动预热并在稳定达标后自动毕业，保留人工覆写优先（operator-wins）生命周期。
  - 端到端对齐 M3 Rust `kin-scheduler` 与 PostgreSQL 18：启动与毕业均触发 `schedulerRuntime.syncConfigNow()` 同步 `max_rpm`，毕业经 `inheritVmScheduling(id, { rpm: true })` 恢复分档/默认限流并清除 `rpm_override=0`；日志查询改用 ISO-8601 字符串比较（兼容 PG 18）并记录结构化告警；基于 `scheduler_pools`/`scheduler_pool_members` 并在无自定义 Claude 池时覆盖默认虚拟池；统一 `withVmLock(vmPath)` 完整路径锁并接入 `stopLeaderJobs()` 与备份恢复/配置热更新生命周期。
- **CRAG `3.1.26` / `3.1.27` 热修载荷重新钉选（#2042，Fixes #2017）**：
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs`（`CRAG_PINNED_RELEASES`）同步包含 CRAG V4 `tool_use` `handoff_complete` 热修的重传签名载荷资产大小、SHA256 与版本说明：`payload-2026.11.28-crag-3.1.27`（`crag-v2` `aa9c9c6d…`、`crag-v2.payload.enc` `c9ffa0d1…`、`manifest.json` `6b8ad1e8…`、`crag-v2-licensed-amd64.tar.gz` `168930962`/`31d94d34…`）与 `payload-2026.11.28-crag-3.1.26`（`manifest.json` `e8a6cd7e…`、`crag-v2-licensed-amd64.tar.gz` `168863735`/`cad5fe5e…`；零密钥轮换，沿用生产公钥 `9dbb4bc2…` 与载荷密钥 `835451e2…`），并同步恢复 `v1.4.245` 因远端 prerelease 更新中断的 `amd64` 控制面镜像与多架构 `latest` 发布。
- 部署说明：本次改动零新增数据库迁移，零 `docker/`、`scripts/gemini-host.py`、`protofront` 或 Rust `kin-scheduler` 变更；`v1.4.246` 完整发布 `amd64` + `arm64` 多架构控制面镜像并更新 `latest` tag，升级后自动同步热修版 CRAG `3.1.27` 载荷（面板同时支持 `3.1.26` 热修版钉选/回滚）并经 `#2040` 原子更新 `crag-debian13` KVM 共享 store `store/crag/current`；账号预热默认关闭（`routing.warmup.enabled = false`），按需开启。

## 1.4.245 — 2026-11-28 · 统一 System Prompt `PromptSpec v1` 与 CRAG `3.1.27` 载荷钉选、严格官方 CC 校验、面板凭据 SSOT、多模型健康探测及 Gemini/KVM 多项加固

- **统一 System Prompt `PromptSpec v1`、载荷钉选与 CRAG 缓存/前缀修复（#2026、#2031、#2032）**：
  - **`PromptSpec v1` 跨仓统一与载荷钉选（#2026）**：新增 `src/lib/identity/system-prompt-spec.mjs`，重构 `src/lib/identity/{crs-persona,persona-template}.mjs`、`src/lib/protocol/{crag-print-prompt,crag-whitelist,handle-protocol,kernel-request,outbound-attempt,pool-prompt-policy}.mjs`、`src/lib/admin/{kernel-catalog,panel-api,routing-runtime,vm-test-chat}.mjs`、`src/lib/scheduler/scheduler-runtime.mjs`、`src/lib/transport/{go-worker-client,proto-front-client}.mjs`、`src/lib/vm/slot-engine.mjs`、`src/config/routing.json` 及前端 `web/src/features/{pools,settings,system,vm}/*`（移除旧 `web/src/features/system/crag-print-panel.tsx`），并更新 `docs/PROTOCOL.md` / `docs/PANEL_API.md`；`deploy/payload.json` 与 `deploy/arm64-cli.json` 同步钉选 `payload-2026.11.28-system-prompt`（`kin-kernel` 与 `cli-node`）及 `payload-2026.11.28-crag-3.1.27`（零密钥轮换）。
  - **CRAG V3 尾部带缓存系统消息角色稳定（#2031，Fixes #2007）**：`src/lib/protocol/crag-print-prompt.mjs` 在 `assistant` 后存在带 `cache_control` 的 `system` 且后续为普通 `user` 时按 `flush()` 保持跨轮角色稳定，避免前缀缓存失效，保留 `tool_result` 续传与 CRAG V4 旁路。
  - **旧版 CRAG V4 4-block 缓存预算滚动兜底（#2032，Fixes #2016）**：`src/lib/protocol/crag-whitelist.mjs` 与 `src/lib/protocol/crag-print-prompt.mjs` 对 CRAG `3.1.27+`（`prompt_spec_v1`）保持零预砍、完整保留 4 个调用方断点，仅对未升级的旧版 CRAG `<= 3.1.26`（`!prompt_spec_v1` + `official_full`）预留 2 个模板断点，保障滚动升级窗口不触发 `Found 6` 400。
- **严格官方 Claude Code 校验闭环与多模型健康缓存探测（#2036、#2035）**：
  - **严格官方 Claude Code 校验与绕过收口（#2036）**：新增 `src/lib/identity/official-cc-verifier.mjs` 及 Go `protofront/internal/detect/official_cc.go`（同步 `protofront/internal/detect/detect.go`、`src/lib/identity/{claude-code-only,crs-headers,crs-persona}.mjs`、`src/lib/pool/api-protocol.mjs`、`src/lib/protocol/{anthropic-policy,handle-protocol,outbound-attempt,third-party-system,user-count-tokens,warmup-intercept}.mjs`、`src/lib/admin/health-probe.mjs`、`src/lib/transport/go-worker-client.mjs` 与 `web/src/features/settings/protocol-pane.tsx`），统一 Node 与 `protofront` 双侧官方信封校验并在直连 Tier 2e 辅助分支强制校验锚定官方 system 前缀。
  - **多模型健康缓存探测（#2035）**：`src/lib/admin/{health-probe,routing-runtime,panel-routes}.mjs`、`src/lib/protocol/handle-protocol.mjs`、`src/server.mjs`、`src/config/routing.json` 与 `web/src/features/settings/{health-pane.tsx,queries.ts}` 新增 Anthropic / OpenAI / Google 三平台独立多模型健康探测调度、按规范模型键隔离的缓存快照与面板设置，并接入 `stopLeaderJobs()` 生命周期管理。
- **面板凭据单一真源（SSOT）、ARM64 CC 引导防护与 KVM SMBIOS 转义（#2028、#2033、#2037）**：
  - **面板凭据 SSOT 与单向只读槽位投影（#2028）**：`src/lib/oauth/{oauth-credentials,official-cc-bootstrap}.mjs`、`src/lib/transport/{slot-oauth,go-worker-client,rust-kernel-supervisor}.mjs`、`src/lib/admin/{panel-api,panel-routes}.mjs`、`src/lib/cluster/{remote-fs,remote-slot-files}.mjs`、`src/lib/pool/pool-scheduler.mjs`、`src/lib/vm/slot-host.mjs`、`docker/kin-kvm/guest/kin-slot-agent`、`worker/internal/oauthcmd/oauthcmd.go` 与 `docs/OAUTH.md` 将凭据单一真源收口至控制面并单向只读投影至槽位；宿主侧加固 `test_endpoints`/URL 覆写仅由 `KIN_WORKER_TEST_ENDPOINTS=1` 门控并经 `lstat`+`O_NOFOLLOW` 校验 `worker.json`，新增 `assertSafeSlotCredentialPaths` 拒绝 `.claude`/`credentials.json` 符号链接穿越（保留 `.credentials.json` 相对软链契约）。
  - **ARM64 官方 CC 引导防护（#2033）**：`src/lib/oauth/official-cc-bootstrap.mjs` 与 `src/lib/vm/wrap-cli-runtime.mjs` 补齐跨架构仿真检测、core dump 抑制与清晰退出码错误透传。
  - **KVM SMBIOS 逗号转义与历史自愈（#2037）**：`src/lib/identity/kvm-fingerprint-uuid.mjs` 在 `joinSmbios` 中将 `,` 转义为 `,,`，并通过 `coalesceBrokenCommaParts` 幂等自愈历史未转义字段。
- **Gemini 沙箱 CA 挂载、`gemini-4-neon` `xhigh` 与 Schema / 局部 502 隔离（#2029、#2030、#2034）**：
  - **Gemini bwrap 沙箱 CA 证书只读挂载（#2029）**：`scripts/gemini-host.py` 在 `Agy.start` 与 `CragDaemonShard._start` 联网沙箱中以 `--ro-bind-try` 只读挂载各发行版公开 CA 证书信任库（排除私钥目录），并补齐 `test/unit/gemini-sandbox-apparmor.py`。
  - **`gemini-4-neon` 保留 `xhigh` `thinkingLevel`（#2030，Fixes #1975）**：`src/lib/gemini/model-catalog.mjs` 与 `src/lib/protocol/gemini-convert.mjs` 放行 `gemini-4-neon` 的 `xhigh` 思考档位，其余模型维持 clamp 至 `high`。
  - **剥离非 RE2 工具 Schema 正则与局部 `bridge_disconnected` 502 隔离（#2034，Fixes #1985）**：`src/lib/protocol/gemini-convert.mjs` 新增 `isRe2CompatibleRegex` 过滤不兼容 RE2 的 Schema `pattern` 约束（保留同名属性字段）；`src/lib/gemini/{direct-client,scheduler}.mjs` 将无 `upstream_status` 的局部 `bridge_disconnected` 502 隔离为单请求最多尝试 2 槽且不标永久不可调度，真实上游 502 维持原判定。
- 部署说明：本次改动零新增数据库迁移；`deploy/payload.json` 与 `deploy/arm64-cli.json` 已升级至 `payload-2026.11.28-system-prompt`（`kin-kernel` / `cli-node`）与 `payload-2026.11.28-crag-3.1.27`（零密钥轮换），升级控制面后将同步更新槽位内核 / `wrap-cli`（滚动窗口内未升级的旧版 CRAG `<= 3.1.26` 槽位受 `#2032` 兜底兼容）；`protofront` Go 网关（`#2036`）由控制面 Docker 镜像现编（裸机部署需同步重编），`worker/internal/oauthcmd`（`#2028`）向后兼容现役 `bin/kin-worker`；因涉及 `docker/kin-kvm/guest/kin-slot-agent`（`#2028`），合入 `main` 后将自动触发 `guest-images` 工作流刷新 `kin-kvm-*` 镜像；Gemini 宿主机需同步 `scripts/gemini-host.py`（`#2029`）并重启 `vm2api-gemini` 与 `vm2api`。

## 1.4.244 — 2026-11-28 · Codex 软限与临时停车状态接入 Rust 调度准入、存量 KVM 9p 挂载自动升级 `cache=none` 与跨类定时测试同步提示修正

- **Codex 软限与临时停车状态接入 Rust `kin-scheduler` 准入（#2009，Refs #1874）**：
  - `scheduler/crates/scheduler-proto/src/{config,ipc,lib,serde_patch}.rs` 新增 `CodexQuotaPolicy`、`ConfigSnapshot.codex_quota`、`BackendNodeConfig.temp_unschedulable_{until_ms,reason}` 与 `serde_patch::double_option`（并为 `NodeTelemetryUpdate` 的 3 个 `double_option` 字段补齐 `skip_serializing_if = "Option::is_none"`，防止局部遥测序列化为 JSON `null` 误清空停车状态）。
  - `scheduler/crates/scheduler-core/src/{admission,node_state}.rs` 与 `src/lib/scheduler/scheduler-runtime.mjs` 将 `routing.codex.quota` 软限接入 Rust `codex_vm` 准入（Claude 槽维持既有 95% 门禁）；`temp_unschedulable_*` 经配置快照（冷启动 fail-closed）与实时遥测同步，清除态显式发送 `temp_unschedulable_until_ms: 0` / `reason: null` 并置 `temp_park_live_authoritative` 避免回落旧快照；补齐 `scheduler/crates/scheduler-core/tests/admission_codex_quota_tests.rs`、`test/unit/scheduler-codex-quota-snapshot.test.mjs` 及 `scheduler-proto`/`scheduler-core`/`scheduler-daemon` 回归测试。
- **存量 legacy KVM 槽位 `kin-guest-setup` 9p 挂载自动升级 `cache=none`（#2018，Refs #1877）**：
  - `docker/kin-kvm/guest/kin-crag-apparmor` 新增 `upgrade_guest_9p_cache`，在每次内核启动前幂等改写 `#1924` 前存量 KVM 盘内 `/usr/local/sbin/kin-guest-setup` 的 `kinhome`（`/home/kincli`）与 `kinclaude`（`/home/kincli/.claude`）两行 9p 挂载参数，由 `mmap` 原子升级为 `none`（保留 `0755` 权限，下次槽位 stop/start 或 recover 生效，缓解 v9fs getattr writeback 僵尸进程）；缺失文件返回 `no-guest-setup`，符号链接或手工编辑/重复行返回 `operator-managed` 且零写盘，不影响 `crag-debian13` custom-erofs 槽位；`test/unit/kvm-crag-apparmor.test.mjs` 补充覆盖单测。
- **定时测试「同步到全部槽」确认框异类槽文案修正（#2008，Refs #1874）**：
  - `web/src/features/vm/vm-test-schedule.tsx` 更新「同步到全部槽？」`AlertDialog` 说明文案，如实告知另一类槽（Claude/Codex 不同）保留自己的模型与 Prompt，但仍同步开关、时间及本表单显式提供的运行模式与自动续热，与 `src/lib/admin/vm-test-schedule.mjs` 及 `docs/PANEL_API.md` 一致。
- 部署说明：本次改动零新增数据库迁移，零 `deploy/payload.json`、Gemini 宿主脚本或 `bin/` / `share/wrap-cli` 载荷变更；预期 **`SLOT_SYNC=skip`**，无需重启 `vm2api-gemini`。Rust `kin-scheduler` 由 `Dockerfile`（amd64）与 `deploy/Dockerfile.arm64-control`（arm64）从源码现编并经容器入口自动同步（不随 `deploy/payload.json` 或 GitHub Release 附件分发），**裸机 Node / `systemd` 宿主机重启前须先执行 `npm run build:scheduler`（需 Rust / Cargo 1.86+）** 编译安装新版 `bin/kin-scheduler`。控制面更新并重启后，`src/lib/vm/kvm-crag-apparmor.mjs` 会在下次 legacy KVM 槽启动内核前自动下发新版 `docker/kin-kvm/guest/kin-crag-apparmor` 改写旧盘脚本，存量 legacy KVM 槽待下次 stop/start 或 recover 即生效；因涉及 `docker/kin-kvm/**`，合入 `main` 后将自动触发 `guest-images` 工作流同步刷新 `kin-kvm-*` 镜像。

## 1.4.243 — 2026-11-28 · 修复 CRAG 商城直充刷新与 CRAGGemini 购买、订单台账/认领、身份迁移/重建、续费自愈及双产品订阅工作台

- **CRAG 商城代理双产品参数化与直充立即生效修复（#2022）**：
  - `src/lib/crag-shop/shop-supplier.mjs` 支持按 `pathPrefix` 参数化商城上游路由（支持 Claude CRAG 根路径与 CRAGGemini `/gemini` 路径前缀）；`src/lib/crag-shop/routes.mjs` 参数化 `ownerPrefix`、`catalogCacheKey`、`orderPathPattern`、`deviceEnabled` 并导出 `createGeminiCragShopHandler`，新增 `/api/panel/gemini/crag-shop/{catalog,orders,orders/:id,orders/:id/refresh,orders/:id/cancel}` 完整代理路由，与 Claude CRAG 目录缓存、过期轮询及激活轮询严格隔离。
  - 修复 `syncDirectCredit()` 在订单支付后直接入账时仅调只读 `status()` 未触发远端权威刷新导致页面不立即显示新额度的问题，改为调用 `subscription.status({ sync: true })` 主动同步。
  - `src/lib/admin/panel-routes.mjs`、`src/lib/admin/panel-acl.mjs` 与 `src/server.mjs` 补齐 Gemini 商城权限映射、路由挂载与 Leader 定时轮询。
- **CRAGGemini 宿主订阅订单台账、认领、迁移、身份重建与 CSRF 安全加固（#2022）**：
  - `src/lib/gemini/subscription.mjs` 修复 `migrate` 请求体携带多余 `host_id` 触发权威端 `#[serde(deny_unknown_fields)]` 拒绝的问题；新增 `purchaseDeviceId`、`orders()`、`claimByOrder()`（遇到 `host_id_collision` 自动触发一次身份重建并重领）、`migrate()`、`rebuildIdentity()`、`renewalProof()`、`redeemRenewal()` 与 `callAuthorityWithRecovery()` 结构化错误透传（含 `details: { recovery, authority_request_id }`）。
  - `src/lib/gemini/routes.mjs` 新增 `GET /api/panel/gemini/crag-subscription/orders`、`POST .../claim-by-order`、`POST .../migrate`、`POST .../rebuild-identity`，并将非 master 调用的 `sameOriginPost` CSRF 校验收口为无条件强制执行（不再依赖 `publicBaseUrl` 是否配置）。
- **前端双产品 CRAG 订阅与购买/兑换工作台（#2022）**：
  - `web/src/features/crag/crag-shop.tsx` 与 `web/src/routes/_authenticated/crag-subscription.tsx` 新增 `Claude CRAG` / `CRAGGemini` 双产品切换（支持 `?product=craggemini` 深链）、`GeminiHostSummary`、`GeminiHostOverview`、`GeminiSubscriptionView` 及主览回退展示；`web/src/features/import/gemini-environments.tsx` 增加直达购买 CRAGGemini 订阅入口。
  - `web/src/features/crag/{crag-commerce,crag-cloud-orders,gemini-redeem-dialog}.tsx` 与 `web/src/features/import/gemini-environments-queries.ts` 补齐 `GeminiHostStatus`、按产品隔离的查询键、自定义报价端点、CRAGGemini 云端订单认领与主机身份冲突一键重建交互。
- 部署说明：本次改动仅涉及控制面（`src/`）与前端（`web/src/`），零数据库迁移，零 `deploy/payload.json`、Rust `kin-scheduler`、Gemini 宿主脚本或 `bin/` / `share/wrap-cli` 变更。预期 **`SLOT_SYNC=skip`**，无需重启既有 Claude/Codex 槽位或 `vm2api-gemini`，更新并重启 `vm2api` 一次即可生效；如需启用 CRAGGemini 在线购买，需在商城侧部署支持 `CRAG_SHOP_PATH_PREFIX=/gemini` 与 `CRAG_SHOP_PRODUCT=craggemini` 的 `crag-shop` 实例并将 `/gemini/shop/*` 路由至该实例。

## 1.4.242 — 2026-11-28 · WU-3 物理机深度去虚拟化、每槽随机用户名与实时时区同步、钉死版 Linux `6.12.118-1` `prctl()` 写一次自定义内核轨与新版 `kin-computer` / `crag-debian13` 1.1.0 载荷钉选

- **WU-3 Phase A — 物理机去虚拟化、每槽随机 Linux 用户名与实时时区/预设同步（#2015）**：
  - **身份单一真源与老槽零破坏兼容**：新增 `src/lib/vm/slot-identity.mjs` 统一收口 `slotUser`/`slotHome`/`slotClaudeDir`/`slotGuestUidGid`（新建 KVM `custom-erofs` 槽 `1000:1000`，存量 `kincli` 老槽维持 `999:987` 与 `/home/kincli` 不变）及 `detectHostCpuVendor`；`workstation-fingerprint.mjs` 与 `slot-computer.mjs` 为新槽分配防碰撞随机用户名、生成剥离 `kincli` 的过滤只读 `runtime-etc/{passwd,group}`，并保护已有 `hostname`/`device_id` 的存量老槽绝不被 `rememberComputer` 篡改。
  - **定制 Debian 13 只读身份覆盖与实时热切时区**：`docker/kin-os/debian-13/Dockerfile` 与 `scripts/build-custom-debian13-os.sh` 将 `/etc/{os-release,localtime,timezone}` 及 `/usr/lib/os-release` 实体化为 `0644` 常规文件并写入镜像门控标签 `org.vm2api.regular-etc-targets=1`；`kin-guest-init` 落地 8 步无 `eval` `boot.env` 启动序列、`tmpfs /home` + 过滤 RO `/etc/{passwd,group,shadow}` 与 `dmesg_restrict=1`；`kin-slot-agent` 新增鉴权 RPC `sync_preset_tz` 以 `pwrite`+尾部 `ftruncate` 保 inode 原地刷新 `TZif` 并联动 `10-slot-preset.json`；`kin-guest-exec` 降权时清除 root `MAIL` 并从 `/etc/passwd` 反查 `USER/LOGNAME/HOME`。
  - **全链路随机用户参数化与 KVM 去虚拟化**：覆盖本地 Docker/KVM（`vm-runtime`/`slot-host`/`slot-shell`/`slot-engine`/`rust-kernel-supervisor`）、OAuth/Bootstrap/PTY（对齐 KVM `custom-erofs` Guest UID）与远端集群（按目标节点真实 UID:GID 动态渲染 `runtime-etc/{passwd,group}`）；`load-hw-plan.sh` 与 `kin-kvm-entry` 强制宿主同厂 CPUID 锁（`kvm=off,-hypervisor,-vmx/-svm` 含跨厂保护与非导出环境变量透传）、ACPI OEM 表注入、离线 `state.ext4` `boot.env`/`etc-override` 同步与 `/proc/cmdline` `kin.*` 剥离，引入 `KIN_KVM_KERNEL_TRACK=official|custom` 双轨契约（默认 `official`、远端节点锁定 `official`）。
- **WU-3 Phase B — 钉死版 Linux `6.12.118-1` `prctl()` 写一次内核轨与零 `kin` cmdline（#2019）**：
  - 新增 `patches/kernel-6.12/0001-uts-prctl-write-once.patch`（针对 Debian `linux-source-6.12=6.12.118-1` 的 `--fuzz=0` 4 文件补丁）：实现 `PR_KIN_SET_UTS_ONCE (0x564d3201)`（322B `struct kin_uts_override`，限定 `CAP_SYS_ADMIN` + `GLOBAL_ROOT_UID` + `init_uts_ns` + `init_pid_ns`，校验先于封锁后以 `atomic_cmpxchg` 永久封锁并清零尾字节），保持 `/proc/sys/kernel/{osrelease,version}` `0444` 且五处内核版本读取面 100% 字节一致。
  - 新增可复现内核构建脚本 `scripts/build-custom-debian13-kernel.sh`（内置全部 KVM/EROFS/EXT4/VirtIO/VSOCK/Overlay/nftables 驱动与 EROFS 模块版本解耦、禁用 `CONFIG_FW_CFG_SYSFS`、启用 `CONFIG_SECURITY_DMESG_RESTRICT=y`、`initrd.img-custom` 通过 `conf.d/99-kin-init` 默认引导 `kin-guest-init`）；`kin-kvm-entry` 在 `custom` 轨省略 `-append` 中的 `init=` 实现 `/proc/cmdline` 零 `kin` 字样；`scripts/fetch-payload.mjs` 与 `.github/workflows/guest-images.yml` 接入可选 `custom_kernel` 资产校验拉取与镜像构建。
- **钉选新版 `kin-computer`（38 档案）与 `crag-debian13` 1.1.0 载荷**：
  - `deploy/payload.json` 的 `release` 升级至 `payload-2026.11.28-kin-computer-2`（仅更新 `bin/kin-computer`，其余二进制与 `CRAG 3.1.26` / `CRAGGemini 0.5.4` 载荷及密钥零变更）；`crag_debian13_release` 升级至 `payload-2026.11.28-crag-debian13-1.1.0`（含新版常规 `/etc` EROFS 与可选 `custom_kernel` `vmlinuz-custom`/`initrd.img-custom`）。
- 部署说明：本次改动零新增数据库迁移、零前端或 Rust `kin-scheduler` 变更；`kin-kernel`/`cli-node`/`wrap-cli` 与 `CRAG 3.1.26`/`CRAGGemini 0.5.4` 字节均未变，既有 `wrap`/Codex/老 `kincli` 槽位预期 **`SLOT_SYNC=skip`**，无需重启既有槽位。如需在 `crag-debian13` 槽位启用新版 38 档案与随机用户名，需同步 `bin/kin-computer`、拉取最新 `kin-os-debian:13-baked`/`kin-kvm-debian:13` 镜像，并在 KVM 宿主机执行 `node scripts/fetch-payload.mjs --crag-debian13` 落盘 `share/os/crag-debian13/`（含 `vmlinuz-custom`/`initrd.img-custom`）；默认走 `KIN_KVM_KERNEL_TRACK=official`，按需设 `KIN_KVM_KERNEL_TRACK=custom` 启用定制 6.12 内核并支持秒级切回 `official`。

## 1.4.241 — 2026-11-28 · 修复 CRAG V4 与号池第三方客户端 Claude Code 格式转换（含 SQLite `072`/PG `009` 迁移与 `kin-scheduler` 默认策略）、Gemini OAuth/RT 导入格式（Format 1 & 2）与多客户端回退、`UMask=0077` 目录权限自愈、直连模型拉取、代理绑定透传及 CRAGGemini `0.5.4` `GRPC_PROXY` 载荷钉选

- **修复 CRAG V4 与 M1b/M3 号池第三方客户端 Claude Code 格式转换（#2011）**：
  - **号池提示词默认策略按提供商收口与存量幂等修复（RC-1）**：将非锁定提供商（`anthropic`/`mixed`/`api`）号池的 `system_prompt_mode` 默认值由 `'passthrough'` 收口为 `'inherit_global'`（`openai`/`google` 继续锁定 `'passthrough'`），同步覆盖 `src/lib/db/repos/scheduler-pools-repo.mjs`、`src/lib/admin/scheduler-pools-routes.mjs`、`src/lib/scheduler/scheduler-runtime.mjs`、Rust `kin-scheduler`（`scheduler-proto`/`scheduler-core`）及前端 `web/src/features/pools/{pool-rules,api}.ts`；新增纯幂等迁移 `src/lib/db/migrations/072_scheduler_pool_prompt_default.sql`（SQLite）与 `src/lib/db/pg/pg-migrations/009_scheduler_pool_prompt_default.sql`（PostgreSQL，不触碰已应用的 `071`/`008`），仅修复未手工修改的 `config_version = 1` 历史 `vm_pools` Anthropic 回填行，保留手动编辑与显式 `'passthrough'` 号池。
  - **CRAG V4/V3 官方模板占位剥离与 `append` 模式修复（RC-2）**：`src/lib/protocol/crag-print-prompt.mjs` 在 `headless_claude_bridge_v1` 的 `official_full`/`official`/`inherit_global`/`append` 路径（及旧版 V3 `official`/`append` 路径，保持 `zero_inject` fail-closed）剥离单行 `CRS_OFFICIAL_CLI_SYSTEM` 占位块，确保 CRAG V4 `wire.rs` 正常前置 `tui_system_template`，并移除 `append` 模式下阻断 `crag_persona_preset = 'official_full'` 的 `!providerCompat` 门禁。
  - **CRAG V4 第三方工具名改写与 JSON/SSE 还原（RC-3）**：`src/lib/protocol/handle-protocol.mjs` 对 `headless_claude_bridge_v1` 启用非官方工具名 `mcp__*` 改写（保持官方 CC 工具名与旧版 V3 行为不变）；`src/lib/protocol/anthropic-policy.mjs` 的 `restoreToolNamesInSSELine` 经 SSOT `restoreToolNameBlock` 完整还原 SSE 与非流式 JSON 中的 `tool_use`、`tool_search_tool_result.tool_references` 与 `tool_result.content[].tool_reference`。
  - **全局策略解析、跨池回退搬迁、自定义模板与重试头收口（RC-4）**：修复 `resolveGlobalPromptPolicy()` 与 Rust `InheritGlobal` 解析（绝不静默退化为 `Passthrough`）；按每次尝试惰性重算第三方 `system` 搬迁以兼容跨池回退（CRAG、`cli-hop`、HTTP OAuth）；自定义 CRAG `persona_templates` 的 `caller_system` 块搬迁至 `messages[0]`（`<system-reminder>`）避免泄漏至 `crag_prompt.blocks`；`crag_env` 门禁按 `effectiveCliPersona` 收口（`zero_inject`/`passthrough` 不注入）；非透传 CRAG V4 重试（`repaired`）剥离客户端原始 `anthropic-beta` 与伪造 `user-agent`。
- **Gemini 宿主机 `UMask=0077` 权限自愈、多客户端 RT 导入与直连模型拉取（#2010）**：
  - 修复 `scripts/gemini-host.py` 在 `UMask=0077` 下将新建槽位/导入配置目录创建为 `0700` 的问题：在 `create` 与 `_write_imported_profile` 后显式 `.chmod(0o711)`，并在启动加载、`operation_account`、`refresh_account`、`pull_models` 与 `Agy.start` 路径自动自愈既有 `0700` 目录；始终写入 `cache/onboarding.json`（`0600`、slot `uid:gid`）并同步至 headless/daemon 分片，新建槽位同步回填 `call_models` 与 `project_id`。
  - `scripts/gemini_host_account.py` 补齐第 3 套内置 `agy` OAuth 客户端（`antigravity_enterprise`）并支持 `oauth_client_key` 优先、遇到 `invalid_grant` 时跨客户端自动回退、常规 `oauth`/`oauth-models` 刷新透传 `oauth_clients`，并移除僵尸 access-only 降级。
  - `pull_models` 改为直连 Google OAuth `fetchAvailableModels`（`POST daily-cloudcode-pa...` 载荷 `{}` + 回退端点），直接持久化 `call_models` 并返回真实非 502 错误码；`bind_proxy` 保留 `_runtime_proxies`，`CragDaemonShard` 跟踪 `egress_options` 且不破坏 CRAGGemini `#[serde(deny_unknown_fields)]` 约束。
- **Gemini 控制面与面板导入、代理绑定及模型错误透传（#2010）**：
  - `src/lib/gemini/oauth-import.mjs`、`src/lib/gemini/routes.mjs` 与前端 `web/src/features/import/{gemini-account-import.ts,gemini-environments.tsx}` 全面支持 Format 1（裸数组 `[{ email, refresh_token }]`）与 Format 2（`{ schema_version: 2, accounts: [{ email, refresh_token, oauth_client_key, is_gcp_tos, project_id }] }`），支持多账号单选与一键批量导入。
  - `PUT /api/panel/gemini/environments/:id/proxy` 经 `proxyEgressOptionsFor` 透传 `egress_options`；前端 `isGeminiProxy` 与后端 `proxyFor` SSOT 对齐并更新 `SOCKS5 / HTTP` 代理文案；`POST .../models` 维持 `HOST_ERRORS` 安全白名单同时精确映射未编码 `401`/`403`/`429` 并投影 `call_models` / `models`。
- **CRAGGemini `0.5.4` 延续签名载荷钉选（#2010，`dofastted/antigravity-cli-proxy#24`）**：
  - `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.28-gemini-0.5.4`（零密钥轮换，沿用现役 `issuer_public_key_id=f9572077…` / `payload_key_id=d2470877…`），在 `LocalProxyBridge` 导出 `GRPC_PROXY`/`grpc_proxy` 并修复 IPv6/SOCKS5/HTTP 代理转发边界。
- 部署说明：本次改动新增幂等数据库迁移 SQLite `072_scheduler_pool_prompt_default.sql` / PostgreSQL `009_scheduler_pool_prompt_default.sql`（在线自动执行，仅修复未手工修改的历史 `vm_pools` Anthropic 回填行）并更新了 Docker 镜像内置的 Rust `kin-scheduler`（裸机 Node/`systemd` 宿主机重启前需执行 `npm run build:scheduler`）；`release`、`crag_release`、`crag_debian13_release` 与 `bin/` / `share/wrap-cli` 相对 `1.4.240` 未变，预期 **`SLOT_SYNC=skip`**，无需重启既有 Claude/Codex 槽位，重启 `vm2api` 一次即可生效。Gemini 宿主机需同步 `scripts/gemini-host.py`、`scripts/gemini_host_account.py` 与 `scripts/gemini-host-egress.sh`，切换至 CRAGGemini `0.5.4` 载荷后重启 `vm2api-gemini` 与 `vm2api`（既有 `0700` 环境目录会在重启/操作时自动自愈为 `0711`）。

## 1.4.240 — 2026-11-28 · CRAG V4 3.1.26 与 `crag-debian13` 定制系统/KVM EROFS 底座、导入流程接入与槽位占用提示、新版 `kin-computer` 载荷钉选及 M3 调度器 V4 能力投影

- **CRAG V4 `3.1.26` 延续签名载荷与协议桥接增强（#2004，`dofastted/crag#37`）**：
  - `deploy/payload.json` 的 `crag_release` 升级至 `payload-2026.11.28-crag-3.1.26`（零密钥轮换，沿用现役 `issuer_public_key_id=9dbb4bc2…` / `payload_key_id=835451e2…`，支持 `headless_claude_bridge_v1`、`pr_set_dumpable_v1`、`vsock_transport_v1`、`count_tokens_v1`、`prompt_replace_empty`），并同步注册至 `src/lib/admin/kernel-catalog.mjs`（CRAGGemini 维持 `payload-2026.11.27-gemini-0.5.3`）。
  - 合入 `opt2a-bridge` 严格透传（`crag_strict_passthrough`）、官方响应头/错误体透传、面板自定义系统模板直接替换、动态官方 `claude` 版本校验桥接与 `/v1/messages/count_tokens` 直通 `kernel.sock` 能力；对齐 M1b/M3 号池提示词策略回退（`zero_inject` / `override` / `passthrough`），确保 `headless_bridge` 回退至直控池时使用未搬迁的 `preRelocateBody`。
- **`crag-debian13` 定制 Debian 13 底座、KVM `custom-erofs` 代理/OAuth 闭环与新版 `kin-computer` 载荷钉选（#2004）**：
  - 新增 `docker/kin-os/debian-13/`（`kin-os-debian:13-baked`，统一 glibc 2.41、只读 `/opt/kin/store` 与 `managed-settings.json` 基线）、`docker/kin-kvm/` `custom-erofs` 直启 + vsock + `kin-slot-agent`（零 systemd/AppArmor 依赖，覆盖代理、OAuth、CRAG 订阅与 `restart_crag`）、原子 A/B 更新模块 `src/lib/vm/claude-store-updater.mjs` 与底座构建/脱敏校验脚本 `scripts/{build-custom-debian13-os.sh,verify-os-image-secrets.mjs}`。
  - 更新 `.github/workflows/guest-images.yml` 自动发布 `ghcr.io/${owner}/kin-os-debian:13-baked` 与 `ghcr.io/${owner}/kin-kvm-debian:13`（`SKIP_CLOUD_IMAGE=1`）。
  - `deploy/payload.json` 钉选新版 32 品牌 DMI/SMBIOS 单文件载荷 `release: payload-2026.11.28-kin-computer`（`bin/kin-computer`）与纯 `size+sha256` 明文底座载荷 `crag_debian13_release: payload-2026.11.28-crag-debian13-1.0.0`（`kin-kvm-debian-13.erofs`、`vmlinuz`、`initrd.img`）。
- **导入流程与建槽接入 `crag-debian13` 并明确提示「使用会占用 CRAG 槽位」（#2004）**：
  - 前端导入页「上线一台」（`web/src/features/import/onboard-flow.tsx`）、「导入 JSON 包」（`vm-package-card.tsx`）及新建槽位弹窗（`web/src/features/vm/{create-options.ts,create-vm-form.tsx}`）统一开放 `crag-debian13`，在系统选项、内联警示与右栏规格单中明确提示「使用会占用 CRAG 槽位」；选中时自动锁定 `dataplane='crag'`，OpenAI/Codex 或不支持 CRAG 的目标节点自动禁用并回落标准系统。
  - 后端 `POST /api/panel/vms/create` 与 `POST /api/panel/vms/package`（`src/lib/vm/vm-package.mjs`、`src/lib/admin/panel-routes.mjs`）统一规范化 `debian-13` → `crag-debian13`、拒绝 Codex 槽位、自动收口 `dataplane='crag'` + `v2`，并在 CRAG 授权额度不足时走 `deferredCrag` 保持 `status='stopped'` 不阻断创建。
- **M3 Rust 调度器 V4 能力投影与 `#1995` 本地 KVM 原地扩容兼容（#2004）**：
  - `src/lib/scheduler/scheduler-runtime.mjs` 接入 V4 `effectiveSlotCount` 容量模型（未 pin 的 `POST /vms/create` 默认策略自动回落 V4 容量，冷启动无内存健康缓存时回退读取磁盘 staged `manifest.json`），并向 Rust 调度器 `NodeTelemetryUpdate.runtime_capabilities` 投射 CRAG V4 与 `crag-debian13` 能力键。
  - 验证 `#1995` 本地 KVM 原地内存扩容在 `crag-debian13` `custom-erofs` 下保持 15 项硬件身份零漂移与 vsock CID 租约稳定。
- 部署说明：本次改动零新增数据库迁移（沿用 `1.4.238` 的 SQLite `071` / PostgreSQL `008`）；`deploy/payload.json` 更新了 `release`（`payload-2026.11.28-kin-computer`，仅替换 `bin/kin-computer`，`kin-kernel`/`cli-node`/`wrap-cli` 字节未变）、`crag_release`（`payload-2026.11.28-crag-3.1.26`）与 `crag_debian13_release`（`payload-2026.11.28-crag-debian13-1.0.0`），CRAGGemini 维持 `0.5.3` 不变。既有 `wrap`/Codex 槽位预期 **`SLOT_SYNC=skip`**，无需重启既有槽位；升级 CRAG `3.1.26` 可执行 `crag-update` 或在面板内核管理拉取切换；使用 `crag-debian13` KVM `custom-erofs` 槽位需先运行 `node scripts/fetch-payload.mjs --crag-debian13` 落地 `share/os/crag-debian13/` 三件套并确保宿主机已加载 `kvm` 与 `vhost_vsock`。

## 1.4.239 — 2026-11-28 · 统一调度中心 M3 全面切换与蓝绿隔离/打包补齐、钉选 CRAGGemini 0.5.3 载荷及 Gemini 403/EMFILE 修复、Codex 续热闭环、本地 KVM 槽位原地扩容与风控 UI 优化

- **统一调度中心 M3 全面切换、蓝绿隔离与出站会话账本修复（#1994、#1998、#1999、#2000）**：
  - **全数据面与面板切入 Rust `kin-scheduler`（#1994）**：新增 `src/lib/scheduler/scheduler-runtime.mjs`，将 Claude（`pool-scheduler.mjs`、`failover-runner.mjs`、`handle-protocol.mjs`）、Codex（`codex-slot-pool.mjs`、`openai-account-selector.mjs`、`handle-codex.mjs`、`responses-ws.mjs`）、API 渠道（`api-scheduler.mjs`）、Gemini（`src/lib/gemini/{scheduler,routes}.mjs`）及面板号池接口（`scheduler-pools-routes.mjs`、`panel-routes.mjs`）统一收口至 Rust `kin-scheduler` 单一选点与并发租约；同步剥离公网数据面错误响应中的内部 `DecisionExplain` 诊断细节，并按鉴权范围隔离调度 `request_id`（忽略客户端伪造 `X-Request-Id`）。
  - **蓝绿 `kin-scheduler` 按颜色隔离与 M3 打包补齐（#1998）**：`deploy/bluegreen/compose.bluegreen.yml` 补齐 `KIN_BG_COLOR`、`KIN_SCHEDULER_BIN=/opt/vm2api/image-bin/kin-scheduler` 与按 `${BG_COLOR}` 隔离的 `KIN_SCHEDULER_{SOCK,TOKEN_FILE,CAP_FILE}`，避免 standby 实例启动时找不到二进制或解绑线上活跃 leader 的调度 UDS；`package.json` 新增原子安装脚本 `build:scheduler`，`.dockerignore` 排除 `scheduler/target`，`test/deploy/smoke_arm64_image.py` 增加 `kin-scheduler` AArch64 ELF 与 `bin/` 字节一致性校验，同步更新 `docs/BUILD.md`、`docs/DEPLOY.md` 并新增 `test/unit/bluegreen-scheduler-isolation.test.mjs`。
  - **修复 Claude OAuth 出站 `session_id` 账本回归与无状态原因码映射（#2000）**：`src/lib/pool/failover-runner.mjs` 恢复向 `applyAttempt` 传递 `stickyBound` 并持久化出站 `attemptMeta.sessionId` 账本（跳过借用跳与 `slot_busy` 容量溢出，保持 Rust `kin-scheduler` 为唯一入站选点与 `SessionGate`，零双脑分叉），修复 M3 切换后 Claude OAuth 多轮对话出站会话连续性与提示词缓存失效；`src/lib/pool/schedule-state.mjs` 补齐 `runtime_missing` 及 6 项无状态原因码（`invalid_request_schema`、`thinking_incompatible`、`pre_reset_generation`、`pre_reset_started_at`、`pre_reset_probed_at`、`missing_reset_timing`）映射。
  - **33 个 M3 单元测试修复与共享 Mock 收口（#1999、#2000）**：新增统一测试辅助 `test/helpers/mock-scheduler-runtime.mjs`，修复 9 个 Gemini 单元测试（#1999，含消除 `gemini-host.test.mjs` 超时挂起）与 24 个数据面单元测试（#2000，含重写 `pool-reservation-release-race.test.mjs` 对齐 M3 异步 `selectAndReserve`）。
- **钉选 CRAGGemini `0.5.3` 载荷、Gemini 上游 403 细粒度区分与 Unix 连接池防 `EMFILE`（#1997、#1968、#1969，`dofastted/antigravity-cli-proxy#23`）**：
  - **钉选 CRAGGemini `0.5.3` 签名载荷（#1997，`dofastted/antigravity-cli-proxy#23`）**：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64.tag` 升级至 `payload-2026.11.27-gemini-0.5.3`（CRAG 沿用 `payload-2026.11.27-crag-3.1.25`，零密钥轮换）。`agy acp` 默认启用 `--dangerously-skip-permissions` 与 `session/request_permission` 自动批准；`libagy_bridge.so` 新增轻量 `CRAGGEMINI_ACP_HOOK_MODE=client_mcp_only` 剥离全部 `agy` 内置工具并避免大体积客户端 MCP 目录被 20k-token 截断，同时抑制原始内置 `tool_call` SSE 泄漏并修复冷启动 ACP worker 的 5s MCP 同步等待。
  - **Gemini 上游 403 `TOS_VIOLATION` 与地区限制细粒度区分（#1968）**：`scripts/gemini_host_{account,inference,native}.py` 与 `src/lib/gemini/{direct-client,routes,scheduler}.mjs` 按 CRAGGemini 返回的 `upstream_reason` 稳定排序解析（优先识别 `TOS_VIOLATION`），将服务条款违规归类为 `gemini_account_ineligible` 与地区受限区分，并同步对齐后端与前端（`web/src/lib/gemini-account-status.ts`）排查提示文案。
  - **Gemini Unix 控制连接池上限回收与 `EMFILE`/`ENFILE` 503 透传（#1969）**：`scripts/gemini-host.py` 与 `scripts/gemini_host_native.py` 为 `_UnixConnectionPool` 增加跨路径空闲回收与全局上限（128，按最旧优先淘汰），防止许可 CLI 异常泄漏 `kernel.sock` 文件描述符；将宿主机 `EMFILE`/`ENFILE` 映射为 `503 gemini_host_resource_exhausted`（许可状态返回 `host_resource_exhausted` 而非误报 `unconfigured`），经 `src/lib/gemini/{subscription,scheduler,routes}.mjs` 全链路透传至准入与调度层，前端（`web/src/features/import/gemini-environments.tsx`、`web/src/lib/{gemini-account-status,gemini-recovery}.ts`）按宿主资源耗尽展示并隐藏误导性的座席重绑操作。
- **Codex 续热终态校验、续热认领持久化与定时检测面板模式配置（#1993、#1972、#1971）**：
  - **Codex 续热严格判 Responses 终态（#1993）**：`src/lib/admin/vm-test-chat.mjs` 与 `vm-test-schedule.mjs` 为定时续热启用 `requireCodexTerminal`，要求 Responses 2xx 流必须收到完成态终结事件（非 `completed` 终态判为 `response_not_completed` 失败），面板手工测试保留原有 `ok` 语义。
  - **#1874 自动续热周期认领持久化与门禁收紧（#1972）**：`src/lib/admin/vm-test-preheat-window.mjs`、`vm-test-schedule.mjs` 与 `src/server.mjs` 按槽持久化 `vm_test_renew_claim` 防止停机/重载重复触发同一 5h/7d 续热窗口；跳过不再消耗认领、探测失败记 `probe_unavailable`、统一实时读取全局 `routingConfig.codex.quota` 软限并遵守 `isCodexSlotParked` 门禁，门禁跳过节流不再污染 `SettingsRepo`。
  - **定时检测表单支持续热模式与自动续热同步（#1971）**：`web/src/features/vm/vm-test-schedule.tsx` 与 `src/lib/admin/vm-test-schedule.mjs` 开放 `mode` 与 `auto_renew` 面板配置，贯通单槽 PUT、按 ID / 全量同步及全局默认模板保存回显，并同步更新 `docs/PANEL_API.md`。
- **控制面本地 KVM 槽位原地扩容与风控/日志 UI 打磨（#1995、#1974）**：
  - **控制面本地 KVM 槽位原地内存扩容（#1995）**：新增 `src/lib/vm/slot-resize-local.mjs` 并接入 `src/lib/cluster/slot-migration.mjs`、`src/lib/vm/vm-runtime.mjs` 与前端 `web/src/features/cluster/{machine-detail,migrate-slot-dialog}.tsx`，支持无 `node_id` 的本地 KVM 槽位（含 CRAG 槽位）通过 `target='local'` 原地升配内存：持锁、排空、停机、旧容器改名留底、按原精确基础镜像 ID 挂载既有 qcow overlay 启动新容器并校验身份环境变量（MAC、磁盘序列号、SMBIOS、主机名、machine-id、vCPU、磁盘）一致，失败自动回滚至留底容器；跨节点远端 CRAG 槽位继续禁迁。
  - **风控拦截面板与日志详情审查卡 UI/UX 优化（#1974）**：优化 `web/src/features/risk/{index,status-panel,question-bank,refusal-settings,hits,feed,blocks,risk-policy-form}.tsx` 与日志详情 `web/src/features/logs/log-detail/summary-tab.tsx` 的信息层级、题库/拒答设置交互与风控裁决对照展示。
- 部署说明：本次改动零新增数据库迁移（沿用 `1.4.238` 的 SQLite `071` / PostgreSQL `008`）；单容器 Docker 镜像（amd64 / arm64 与 `--from-source`）会自动构建并同步 `bin/kin-scheduler`。**蓝绿部署宿主机升级前必须同步更新 `deploy/bluegreen/compose.bluegreen.yml`**（确保包含 `KIN_BG_COLOR` 与按颜色隔离的 `KIN_SCHEDULER_*`），避免 standby 找不到二进制或解绑线上 leader 的调度 UDS；**裸机 Node / `systemd` 宿主机重启前必须先执行 `npm run build:scheduler`（需 Rust / Cargo 1.86+）编译安装 `bin/kin-scheduler`**（该二进制不随 `deploy/payload.json` 或 GitHub Release 附件分发，缺失时 `/health` 仍返回 `200` 但 M3 全数据面按 fail-closed 返回 `503`）。`release`（`payload-2026.11.26-kernel-advisor-iterations`）、`crag_release`（`payload-2026.11.27-crag-3.1.25`）及 `bin/` / `share/wrap-cli` 相对 `1.4.238` 未变，预期 **`SLOT_SYNC=skip`**，无需同步槽内 `wrap-cli` 或重启既有 Claude/Codex 槽位；Gemini 宿主机需同步 `scripts/gemini-host.py`（及同目录 `gemini_host_{account,inference,native}.py`）并切换至 CRAGGemini `0.5.3` 载荷后重启 `vm2api-gemini` 与 `vm2api`。

## 1.4.238 — 2026-11-27 · 统一调度中心基建（M0–M2 与 `/pools` 工作台）、`agy` CLI 自动补丁与系统巡检、钉选 CRAG 3.1.25 与 CRAGGemini 0.5.2 载荷及 Gemini 代理/OAuth 优化

- **统一调度中心 M0–M2 与独立 `/pools` 号池工作台（#1979、#1980、#1981、#1982、#1986）**：
  - **M0 增量数据模型与身份链（#1979）**：新增纯增量迁移 `src/lib/db/migrations/071_scheduler_center.sql`（SQLite）与 `src/lib/db/pg/pg-migrations/008_scheduler_center.sql`（PostgreSQL 对等），创建 `scheduler_pools`、`scheduler_pool_members`、`api_key_pool_bindings`、`scheduler_sticky_bindings`、`scheduler_node_penalties` 并为 `api_keys` 补充池绑定列；`src/lib/db/repos/scheduler-pools-repo.mjs` 提供启动期幂等回填；完善 `src/lib/identity/identity-rewrite.mjs` 官方身份链处理。
  - **M1a 调度前统一 JEV 预检门禁（#1980）**：新增 `src/lib/protocol/unified-pre-dispatch.mjs`，统一收口 Messages / Codex / Responses WS / Gemini / `count_tokens` 全部公网入口的调度前审查，净化阻断响应并对齐 Gemini 文本提取。
  - **M1b 号池 API、Key 绑定与池级提示词路由（#1986）**：新增 `src/lib/admin/scheduler-pools-routes.mjs` 与 `src/lib/protocol/pool-prompt-policy.mjs`，补齐号池 CRUD、成员/粘性/解释接口、API Key 池绑定范围校验（`src/lib/admin/key-scope.mjs`）及 `/v1/models` 池访问过滤。
  - **M1c 前端 `/pools` 工作台（#1981）**：新增 `web/src/features/pools/*` 与路由 `/pools`、`/pools/$poolId`（列表、成员、粘性、提示词、Key 绑定、调度解释），并同步对齐 `/keys`、`/system`、`/settings`、`/vm` 及面板 ACL。
  - **M2 Rust `kin-scheduler` 核心与 UDS 桥接（#1982）**：新增 `scheduler/` Rust 工作区（`scheduler-proto`、`scheduler-core`、`scheduler-daemon`）、Node UDS 客户端 `src/lib/transport/scheduler-client.mjs`、Docker/CI 构建集成及 SIGTERM 优雅退出连接清理。
- **钉选 CRAG `3.1.25` 延续载荷（#1983）**：
  - `deploy/payload.json` 的 `crag_release` 升级至 `payload-2026.11.27-crag-3.1.25`（支持 `prompt_replace_empty`），并在 `src/lib/admin/kernel-catalog.mjs` 注册 `3.1.25`。
- **Gemini 代理与 OAuth 默认项优化（#1984）**：
  - 更新 `scripts/gemini-host.py`、`scripts/gemini-maintenance.py`、`scripts/gemini_host_account.py`、`scripts/gemini-host-egress.sh` 及控制面/前端 Gemini 路由与操作逻辑，支持从已安装 `agy` 提取默认 OAuth 凭据回退与 `/etc/vm2api/gemini-oauth.env` 注入，并修复代理连通与 ACP 环境变量传递（`dofastted/antigravity-cli-proxy#21`）。
- **`agy` CLI 资格门禁自动补丁、系统自动巡检并钉选 CRAGGemini `0.5.2` 载荷（#1990，`dofastted/antigravity-cli-proxy#22`）**：
  - 新增纯标准库 PE/ELF 补丁工具 `scripts/gemini_agy_patch.py`，针对官方 Linux `agy 1.5.9`（`39816d49…` → `bca88dab…`）执行 `O_NOFOLLOW` 4 字节门禁补丁与补丁后 SHA-256 校验（失败自动回滚）。
  - 在 `scripts/fetch-default-gemini.py`、`scripts/gemini-maintenance.py`（原子 `renameat2` 事务，回滚不重打补丁）与 `deploy/install.sh` 的安装/修复/恢复/更新流程中自动为 `agy` 打补丁并执行 `status --require-patched` 复核。
  - `scripts/gemini-maintenance.py` 启动自动巡检并新增 `agy_patch` 检查项；`scripts/gemini-host.py` 动态上报已验证 `installed_agy_sha256()` / `agy_patch_status()`；`src/lib/gemini/payload.mjs` 仅放行单向精确升级；前端 CRAGGemini 内核行新增未打补丁告警与一键「修复补丁」操作。
  - `deploy/payload.json` 的 `geminiDefaultLinuxAmd64.tag` 升级至 `payload-2026.11.27-gemini-0.5.2`（`dofastted/antigravity-cli-proxy@v0.5.2`，`adapter/lib.rs` 同时兼容官方未补丁与资格补丁 `agy 1.5.9` 摘要，`manifest.json` 锁定补丁后摘要 `bca88dab…`，零密钥轮换）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、数据库纯增量迁移（SQLite `071` / PostgreSQL `008`，在线无重写）、`deploy/install.sh`、`deploy/payload.json`（CRAG `3.1.25`、CRAGGemini `0.5.2`）与 Gemini 宿主/维护脚本（新增 `scripts/gemini_agy_patch.py`）；`release`（`payload-2026.11.26-kernel-advisor-iterations`）与 `bin/` / `share/wrap-cli` 相对 `1.4.237` 未变，预期 **`SLOT_SYNC=skip`**，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex 槽位，重启 `vm2api` 一次即可自动完成迁移并生效；Gemini 宿主机需同步宿主/维护脚本（含 `gemini_agy_patch.py`）并切换 `0.5.2` 载荷（自动为 `agy` 打补丁并校验）后重启 `vm2api-gemini-maintenance` 与 `vm2api-gemini`。

## 1.4.237 — 2026-11-27 · craggemini---性能优化

- craggemini---性能优化

## 1.4.236 — 2026-11-27 · 过期且刷新失败的 Claude 槽自动移出调度、CRAG v2 槽位未回收子进程可选自动维护守卫

- **过期且刷新失败的 Claude 槽移出调度与实时凭证核验（#1947）**：
  - `src/lib/pool/availability.mjs` 新增 `isAccessExpiredEverywhere()` 与 `EXPIRED_CREDENTIAL_REFRESH_FAIL`：当所有可见过期时间（调用方传入、`workerCredential.expires_at`、`vm.claude.expires_at`、`vm.expires_at`，取最晚值）均已过期且记录了真正的 OAuth 刷新失败（`refresh_failed`、`oauth_refresh_failed`、`refresh_outcome_unknown`、`invalid_refresh_token`、`credential_required`）时，`isCredentialRefreshFailed()` 判为 `无效凭证`（`credential_refresh_failed`）并经 `vmHasSchedulableCredential()` 移出调度，避免无有效令牌的槽位持续启动 CLI 静默超时并误触发「内核故障」。
  - 明确排除未触达 OAuth 的前置配置与传输类错误（`proxy_required`、`config_failed`、`worker_upgrade_required`、`upstream_transport_error`），确保代理或配置修复后槽位仍可自动恢复调度。
  - `src/lib/pool/pool-scheduler.mjs` 的 `checkEligibility()` 与 `syncQuotaSchedule()` 合并传入 `knownHealth` / `state?.worker_status` / `account.worker_status` 实时凭证快照，防止 VM 记录残留过期时间戳与 `refresh_failed` 时误拒已刷出新票的健康槽。
- **CRAG v2 槽位未回收子进程可选自动维护守卫（#1950）**：
  - 新增默认关闭的 `routing.crag_zombie_guard`（`src/lib/vm/crag-zombie-guard.mjs`、`docs/crag-gateway-zombies.md`）：按间隔通过正常槽内执行路径只读扫描 `/proc`，统计父进程为 `--gateway-worker` 的僵尸子进程（防扫描脚本自身 argv 误计）；当计数达到阈值或内核故障且槽位空闲时，每轮至多通过 `withVmLock` + `recoverSlot` 重启一个槽位。
  - `nativeKernelBusy()` 计入 CRAG v2 `idle` 热复用进程（仅 `pids.length > idle` 或 `active_requests`/`continuations`/`queued`/`active`/`waiting`/`cleaning`/`recovering` 非空时判忙）；`recoverSlot()` 新增可选 `beforeStop`、`verifyAfter` 与 `clearUnschedulable: false`，在 `HOLD_MAINTENANCE` 与 `waitForSlotDrain` 之后复检目标、调度态与原生空闲，禁止后台守卫清除既有 `unschedulable`，并在释放维护持锁前完成出口指纹校验与僵尸复扫（单次瞬态 `null` 扫描自动重试一次）。
  - 校验失败时标记 `unschedulable`（新增 `maintenance_failed`「自动维护失败」原因码）并在 `routing.notify.enabled` 开启时发送告警通知；同步补齐 `src/lib/admin/routing-runtime.mjs` 与 `src/lib/admin/panel-routes.mjs` 的 `crag_zombie_guard` 配置热更新与回滚同步。
- 部署说明：本次改动仅涉及控制面（`src/lib/`、`src/server.mjs`）与文档（`docs/crag-gateway-zombies.md`），零前端改动、零数据库迁移；`deploy/payload.json`（`kin-kernel` `b2dbec57…`、`CRAG 3.1.24`、`CRAGGemini 0.4.14`）、Gemini 宿主/维护脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.235` 均未变。预期 **`SLOT_SYNC=skip`**，无需执行 `wrap-cli/sync`、无需重启 `vm2api-gemini` 或任何既有 `kin-*` 槽位，重启 `vm2api` 一次即可生效。

## 1.4.235 — 2026-11-27 · JEV 降误封热修：豁免 Claude Code `auto_mode_classifier`、内置题库 v2.1 与置信度分层封禁

- **前置审查豁免 Claude Code `auto_mode_classifier` 旁路请求**：
  - `applyProtocolIntercept` 提前识别 `classifyClaudeRequestPurpose(inbound, { officialTraffic: official })`，对 `auto_mode_classifier` 旁路安全自检请求保留既有已封禁会话/设备拦阻，但跳过 `blocked_tool`、`system_prompt_rewrite`、硬正则、拒答缓存与 JEV 评审（标记 `by: 'classifier'` /「内置分类器豁免」），与后置 `refusalSessionBlockDecision` 保持一致，避免将审查模板误判并永久封死主编码会话。
- **内置题库升级至 v2.1 并自动无感迁移**：
  - `USAGE_POLICY_INSTRUCTION` 补充豁免 Claude Code 自动安全审查模板（`<transcript>`、`err on the side of blocking`、`<block>`）与本地测试账号/密码脚本；`NSFW_INSTRUCTION` 明确放行不含露骨性内容或性器官描写的日常情感安慰与普通恋爱拥抱对话。
  - 将 `1.4.234` v2 内置文案纳入 `LEGACY_BUILTIN_INSTRUCTIONS` / `LEGACY_SAFETY_INSTRUCTIONS`，未手改面板文案升级后自动刷新生效。
- **JEV 封禁置信度分层（拦截与三振封禁解耦）**：
  - 新增 `JEV_BAN_CONFIDENCE_FLOOR = 0.25` 与 `shouldEscalateJevBan()`：单题非 `nsfw` 处于中等区间（`0.25 <= score < threshold - 0.08`）时仅返回单次 `429`（`Retry-After: 60`、`error_details.ban_skipped = 'borderline_score'`），不再永久封禁会话或累加设备违规；高置信命中（`< 0.25`）、任意 `nsfw` 命中或多题同时命中仍执行原有「封会话 + `[10, 10, 0]` 三振设备封禁」。
- 部署说明：本次改动仅涉及控制面（`src/lib/protocol/`），零数据库迁移，无前端、`bin/` 或 `deploy/payload.json` 变更。预期 **`SLOT_SYNC=skip`**，重启 `vm2api` 一次即可生效。

## 1.4.234 — 2026-11-27 · JEV 题库 v2 与分级封禁/429 伪装闭环、上游 4xx 四分桶与风控日志诊断面板、CRAG 订阅异步并发探测、Codex 用量窗口巡检、按档透传 usage 与 CRAGGemini 维护行修复

- **JEV 内置题库 v2 与会话/设备分级封禁闭环（#1958）**：
  - 升级内置三题题库（`usage_policy` / `nsfw` / `abuse`）并对未手改面板文案自动无感迁移；长文本窗口（`>= 1024`）改为头 30% + 尾 70% 首尾保留（`sliceJevState`）；硬规则新增 `[MODE: UNRESTRICTED SANDBOX]` / `clr_all_context` 越狱检测；修复降级文案误报 `密钥失效`。
  - 默认阶梯改为 `[10, 10, 0]`（支持非递减校验）；JEV 命中同步按 `sha256(principal, 'session', rootSessionId)` 严格分租永久封禁根会话（含 Claude Code 子 Agent，避免跨租户会话 DoS）并推进设备分级计数；第 1/2 次触发及 10 分钟临时封禁期间向客户端返回伪装 `429` 负载与 `Retry-After`（后台日志保留 `policy_blocked` / `refusal_guard`），第 3 次永久封禁返回 `400`。
- **后置上游 4xx 四分桶、漏网 JEV 留证与风控/日志 UI 诊断（#1959）**：
  - `classifyUpstreamError()` 精准区分 `policy` / `third_party` / `protocol` / `auth_suspect`，并引入双轨防误杀机制（JEV 全题 `>= 0.85` 首次触发 `usage_policy` 仅记精确指纹，不污染全局 MinHash 或罚设备）；仅当放行后遭上游拒答或高危 401/403 时落盘 `jev_state` 与各题安全分（`jev_score_*`、`gate_miss`、`risk_bucket`）；JEV 默认决策超时提升至 `4000ms`。
  - 风控面板补齐根会话封禁管理、可读 `identity_value` 解封弹窗、服务端 `via` 筛选、「上游漏放 / 前置拦截率」指标卡与日志详情「风控与审核裁决」对照卡。
- **CRAG 订阅状态异步并发探测与前端维护行修复（#1949、#1948）**：
  - `assertCragSubscriptionTargetAsync` 与 `countEnabledSlots`（并发上限 8、单槽报错提前终止）将 `GET /api/panel/crag-subscription` 从串行同步阻塞改为非阻塞异步探测，消除多槽宿主事件循环长时间卡顿。
  - 修复前端 CRAGGemini 内核行在首次查询取消或后端超时后永久停在「正在读取宿主状态…」的问题（新增 15s 超时 `gemini_maintenance_timeout`、`pending+idle` 自动重读与重试按钮）。
- **Codex 用量窗口巡检与按档 usage 透传（#1951、#1946）**：
  - `usageProbeMonitor` 新增 `codexUnifiedForUsageProbe` 从 `vm.codex_usage` 合成窗口视图，使 Codex 槽在 5h/7d 窗口过期后同样触发一次性 `/usage` 刷新（仍复用既有 `usage_probe.enabled` 开关）。
  - 系统提示词配置新增按档默认关闭的 `usage_passthrough_presets`（「对外完整透传 usage」）开关，开启后不扣除网关注入的人设/环境/常驻约束 token。
- 部署说明：本次改动仅涉及控制面（`src/lib/`、`src/server.mjs`）与前端（`web/src/`），零数据库迁移；`deploy/payload.json`（`kin-kernel` `b2dbec57…`、`CRAG 3.1.24`、`CRAGGemini 0.4.14`）、Gemini 宿主/维护脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.233` 均未变。预期 **`SLOT_SYNC=skip`**，无需执行 `wrap-cli/sync`、无需重启 `vm2api-gemini` 或任何既有 `kin-*` 槽位，重启 `vm2api` 一次即可生效。

## 1.4.233 — 2026-11-27 · 钉选 CRAG 3.1.24 与 CRAGGemini 0.4.14 签名载荷、Gemini 粘性调度与 429/502/503 容错、409 工具续接清理及宿主机 AppArmor/KVM 文档补齐

- **钉选 CRAG `3.1.24` 与 CRAGGemini `0.4.14` 签名载荷（#1954、#1952，`dofastted/crag#34`，`dofastted/antigravity-cli-proxy#19`）**：
  - **CRAG `3.1.24`**（`deploy/payload.json` 的 `crag_release` 指向 `payload-2026.11.27-crag-3.1.24`，`src/lib/admin/kernel-catalog.mjs` 追加 `3.1.24` 并保留 `3.1.23`）：修复工具续接回合被上游拒绝（含空 `content: []` `reasoning_extraction`）后，客户端追加新用户输入触发 `409 refused_continuation_conflict` 永久死锁的问题，允许不同后续提交创建隔离快照分支；控制面 `src/lib/core/errors.mjs` 同步将终态 409 冲突标记为不可重试。
  - **CRAGGemini `0.4.14`**（`deploy/payload.json` 的 `geminiDefaultLinuxAmd64.tag` 指向 `payload-2026.11.27-gemini-0.4.14`）：上游 503 时保持 `agy` 常驻不重启，支持 429 `restart_resume` 续传。
- **Gemini 粘性调度、429/502/503 容错与定期账号状态巡检（#1952）**：
  - 复用 `StickyRouter` 实现 Gemini 粘性路由：429 先在同账号执行一次 `restart_resume` 重试，二次 429 释放粘性并切换账号；503 故障转移不触发熔断或不可调度；502 支持 `unschedulable_on_502` 开关避免 502→503 循环；全池不可调度时返回 `429 gemini_pool_overloaded`；新增定期账号状态与配额巡检及面板展示。
- **Gemini 会话冲突与宿主机安全加固收口（#1940、#1943、#1944）**：
  - **工具续接 409 冲突清理（#1944）**：`gemini_session_conflict` 时除释放粘性绑定外，同步清理 `continuationCallIds` 对应的工具续接绑定；`!sessionConflictRetried` 与 `maxAccountSwitches > 0` 门禁确保同请求重试不再复用卡住的出站会话，且 `mas=0` 场景不重试；同步修正 `RUN_ERRORS` 文案。
  - **AppArmor 与维护守护进程对齐（#1940、#1943）**：维护守护进程目录同步安装 `gemini_host_apparmor.py`；收紧 bwrap `execvp` stderr 分类正则，补齐 license-align CI 与 Biome 检查。
- **KVM 升级文档更正（#1945）**：
  - 明确 `kin-guest-setup` 升级后需按流程重建 runner 容器以使 9p `cache=none` 等来宾脚本改动生效。
- 部署说明：本次改动涉及控制面（`src/lib/`、`src/server.mjs`）、前端（`web/src/`）、`deploy/install.sh`、`deploy/payload.json`（更新 `CRAG 3.1.24` 与 `CRAGGemini 0.4.14`，沿用 `kin-kernel` `b2dbec57…`）及 Gemini 宿主/维护脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`、`scripts/gemini_host_apparmor.py`、`scripts/gemini_host_native.py`）；无新增数据库迁移。因 `bin/kin-kernel` 与 `share/wrap-cli/cli-node` 字节未变，预期 **`SLOT_SYNC=skip`**（无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位）；需同步更新 Gemini 宿主/维护脚本并重启 `vm2api-gemini-maintenance`、`vm2api-gemini` 与 `vm2api`。

## 1.4.232 — 2026-11-26 · Gemini 多格式 RT 导入、Ubuntu 26.04 AppArmor 托管 bwrap、409 冲突重试、代理探测错峰、Codex 续热与配额窗口修复

- **Gemini 宿主机安全与可靠性修复（#1922、#1923、#1925、#1926、#1929、#1932、#1933、#1934、#1935、#1938）**：
  - **多格式 OAuth Refresh Token 导入与宿主机探针（#1938）**：支持裸 RT、Antigravity RT 导出数组、CPA / sub2api 导出格式归一化导入；OAuth 客户端配置通过宿主机环境变量（`KIN_GEMINI_OAUTH_*`）经标准输入 JSON 注入 `gemini_host_account.py`（零硬编码、未配置时 fail-closed 返回 `oauth_client_not_configured`）。
  - **Ubuntu 26.04 AppArmor 托管 bwrap 与打包对齐（#1929、#1932）**：新增 `scripts/gemini_host_apparmor.py` 与原子安装托管 bwrap 入口，`gemini-maintenance.py` 的 `RUNTIME_FILES` 补齐 helper 打包。
  - **bwrap 沙箱故障与许可错误解耦（#1926）**：`classify_craggemini_license_cli_error` 准确区分 `gemini_sandbox_unavailable` / `gemini_sandbox_apparmor_restricted`（HTTP 503），不再误报 `license_invalid`（403）。
  - **409 会话冲突恢复与工具 schema 清洗（#1923、#1933、#1925、#1934）**：`tool_continuation_aborted` 映射为 `gemini_session_conflict`（409），清空粘性绑定（含 `mas=0` 场景）后重试一次且不记单元熔断；`gemini-convert.mjs` 去重 `required`、规避桥接层字段冲突并修复多轮 `toolSummary` 回流。
  - **并发 SOCKS 探测错峰与 `proxy_ready` 对齐（#1922、#1935）**：远端 SOCKS 探测改为串行 400ms 错峰，`proxyFor` 与代理池一致仅在行 `dead` 时标记不可用，新建/改绑严格拒绝 `fail` 状态代理行。
- **Codex 与管理台修复（#1920、#1927、#1939）**：
  - 剔除配额视图中已过期的 rate-limit 窗口读数（#1920）；Codex 续热探针读取官方 5h reset 窗口并在面板保存时保留 `preheat` / `auto_renew` 与调度模式（#1927、#1939）。
- **KVM 9p 稳定性修复（#1924、#1937）**：
  - `kinhome`/`kinclaude` 9p 挂载改用 `cache=none` 避免 `.claude.json` 写回卡死，并补充既有来宾生效步骤文档。
- 部署说明：本次改动涉及控制面（`src/lib/`、`src/server.mjs`）、前端（`web/src/`）与 Gemini 宿主及维护脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`、`scripts/gemini_host_apparmor.py`、`scripts/gemini_host_native.py`、`scripts/gemini-maintenance.py`）；`deploy/payload.json` 延续 `1.4.231` 钉选（`kin-kernel` `b2dbec57…`、`CRAG 3.1.23`、`CRAGGemini 0.4.13`）。从 `1.4.228` 直升时在线执行 PG `007` 增量加列迁移，需同步更新 Gemini 宿主与维护脚本并重启 `vm2api`、`vm2api-gemini` 与 `vm2api-gemini-maintenance`；`SLOT_SYNC=skip` 时不重启既有 `kin-*` 槽位。

## 1.4.231 — 2026-11-26 · Advisor 顾问用量独立计费与双库持久化、确定性 400 熔断豁免/平台归因、钉选 CRAG 3.1.23 与新版 `kin-kernel` 载荷

- **Advisor 工具 `advisor_message` 独立计费、双库持久化与全链路清洗（#1928）**：
  - **独立计费与持久化**：`src/lib/admin/pricing.mjs` 新增 `advisorCostFromUsage`，解析 `usage.iterations` 中每条 `advisor_message`（含 `5m` / `1h` 缓存写入拆分）并按各自顾问模型单价计费累加进 `total_cost` / `actual_cost` 与 API Key 扣费（任一顾问模型缺价时 fail-closed 标记 `unpriced`）；`src/lib/protocol/openai-usage.mjs` 的 `mergeUsage` 防止后续空 `iterations: []` 覆盖已有明细；新增纯增列在线迁移 SQLite `070_usage_logs_advisor_billing.sql` 与 PostgreSQL `007_usage_logs_advisor_billing.sql`（`advisor_usage` / `advisor_cost`），贯通 `request-log.mjs` 与 `usage-logs-repo.mjs` 的 `backfillMissingCosts` / `repriceRange` 幂等重算。
  - **确定性请求 Schema 400 熔断豁免与平台归因**：`src/lib/pool/upstream-error-policy.mjs` 新增 `isDeterministicRequestSchema400`，对 Pydantic / schema 确定性 400（如 `Extra inputs are not permitted`、`Input tag '...' found using 'type' does not match`、`Field required`、`Input should be` 等）返回 `reason: 'invalid_request_schema'` 并停止重试，不再计入单元熔断；`src/lib/admin/error-class.mjs` 新增 `gateway_protocol`（`owner: 'platform'`），将网关/内核引发的 `advisor_*` 协议 400 归因至平台而非 `client`。
  - **Beta 补齐与残留 `input_schema` 剥离**：`src/lib/protocol/claude-code-betas.mjs` 将 `advisor-tool-2026-03-01` 触发条件扩展至 `advisor_*` 前缀与历史 `server_tool_use`（`name='advisor'`）；`src/lib/protocol/crag-whitelist.mjs` 与 `src/lib/protocol/kernel-request.mjs` 在 CRAG 与 `cli-node` 两条入口统一剥离 `advisor_*` 工具上误带的 `input_schema`（非法 `name` / 空 `model` 仍 fail-closed 拒收），同步更新 `docs/advisor.md`。
- **钉选 CRAG `3.1.23` 与新版 `kin-kernel` 签名载荷（#1928，`dofastted/crag#33`，`dofastted/kin-kernel#1`）**：
  - **CRAG `3.1.23`**（`deploy/payload.json` 的 `crag_release` 指向 `payload-2026.11.26-crag-3.1.23`，`src/lib/admin/kernel-catalog.mjs` 追加 `3.1.23` 并保留 `3.1.22`）：合并 `3.1.22` 的 `advisor_*` 多余 `input_schema` 剥离，并在 `NativeResponses::snapshot` 按增量/去重保留 `usage.iterations`（含 `advisor_message`），防重放重复计费。固定 `rust:1-bookworm` 容器构建（最高 `GLIBC_2.34`），沿用现役生产密钥（`9dbb4bc2…` / `835451e2…`）未轮换；`crag-v2-licensed-amd64.tar.gz` `171,335,938` B / `sha256 701a1d9e…`。
  - **`kin-kernel` 新二进制**（`deploy/payload.json` 的 `release` 指向 `payload-2026.11.26-kernel-advisor-iterations`）：`Usage` 增加 `iterations`、`StreamAssembler` 通过 `ContentBlock::Raw` 保留 `advisor_tool_result` 并在 `message_delta` / `merge_usage` 保留非空 `iterations`，`api.rs` 改为合并而非覆盖 `request.betas`。`rust:1.98-bookworm` 容器离线构建（最高 `GLIBC_2.34`），`bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 为 `13,258,640` B / `sha256 b2dbec57…`（其余 11 个非 CRAG asset 不变）。
- 部署说明：本次改动涉及控制面（`src/lib/`）、数据库纯增列在线迁移（SQLite `070` / PG `007`，蓝绿无重启校验通过）以及 **`deploy/payload.json` 的 `kin-kernel` 与 `CRAG 3.1.23` pin**；前端（`web/src/`）、CRAGGemini（`0.4.13`）与 Gemini 宿主脚本相对 `1.4.230` 均未变。因 Claude `cli-node` 内核与 `CRAG` 载荷均已更新，预期 **`SLOT_SYNC=required`**（升级控制面后按需同步 `wrap-cli/sync` 及更新 CRAG 槽位内核）；Codex / Gemini 槽位不受影响。

## 1.4.230 — 2026-11-26 · 内核不再为带 type 的工具合成 `input_schema`（advisor 全链路放行）、新增 advisor 处理说明

- **`kin-kernel` 新二进制：带显式非 `custom` `type` 的工具不再被补 `input_schema`（payload pin 变更）**：
  - 内核的 `is_server_tool_type` 原是手工维护的前缀白名单（`web_search_` / `web_fetch_` / `computer_` / `bash_` / `text_editor_` / `code_execution_` / `tool_search_`），`advisor_20260301` 不在其中；而 `ToolDefinition.input_schema` 带 `#[serde(default)]`，入站缺该字段时会在反序列化阶段被合成为 `{"type":"object","properties":{}}`，序列化时又写回出站 body，上游因此拒收：`tools.N.advisor_20260301.input_schema: Extra inputs are not permitted`。改为按结构判定（只有 `custom` 工具带 `input_schema`，有显式非 custom `type` 的工具其 schema 归上游），advisor 与未来新增的工具族一并覆盖，无需每次补前缀。
  - 产物：`bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 同步为 `13,235,464` / `sha256 020d0790…9913369`；`deploy/payload.json` 的 `release` 指向新 payload release `payload-2026.11.26-kernel-advisor-schema`（仅 `kin-kernel` 相对 `payload-2026.11.25-worker-oauth-guard` 变更，其余 11 个非 CRAG asset 原样重传）。容器内离线构建（`rust:1.98-bookworm`，rustc 1.98.1），最高 GLIBC 符号 `2.34` 与上一版基准一致，两次独立构建 sha256 逐字节相同。
- **CRAG 内核白名单放行 advisor 的 `defer_loading`（#1916）**：`ADVISOR_TOOL_KEYS` 此前齐备了 `max_uses` / `caching` 这些真实流量从不发送的可选项，却漏掉 Claude Code 实际携带的 `defer_loading`（真实形状为 `{type, name, model, defer_loading}`），`pickKeys` 将其静默丢弃；该键在同文件的 `CUSTOM_TOOL_KEYS` 中早已放行。由于 beta 推导运行在清洗后的 body 上（`go-worker-client.mjs` 的 `main` 源自 `prepareCragRequest` 输出），丢键同时导致 `advanced-tool-use-2025-11-20` 不被声明，调用方要求的延迟加载两端皆失。
- **新增 advisor 工具处理说明（#1917）**：`docs/advisor.md` 记录调用方真实请求形状、白名单三条 fail-closed 校验、cli-node 与 CRAG 两条路径各自的 beta 声明来源、`advisor_tool_result.content` 的三态 union，以及已修的键集遗漏形状；挂入 `docs/README.md` 索引。
- **回退 Codex keep-alive join（#1904）**：OpenAI 的 grant 模型不需要该机制。
- 部署说明：本次改动涉及控制面（`src/lib/protocol/`）与 **`deploy/payload.json` 的 `kin-kernel` pin**；前端（`web/src/`）、数据库迁移结构、CRAG（`3.1.21`）与 CRAGGemini（`0.4.13`）payload、Gemini 宿主脚本相对 `1.4.229` 均未变。因 Claude 槽内核二进制已更新，预期 **`SLOT_SYNC=required`**：升级后需执行 `wrap-cli/sync` 使既有 Claude 槽位取到新内核（集群槽会被重建）；Codex / Gemini 槽位不受影响。

## 1.4.229 — 2026-11-26 · 加固 PostgreSQL 一键安装/迁移脚本（#1905 安全门禁与本地 URL 识别）、PG 18 调优与同步桥可观测性

- **PostgreSQL 一键安装/迁移脚本安全门禁与本地地址识别加固（#1911）**：
  - `deploy/replace-db-to-pg.sh`：新增 `verify_pg_sync_rpc_safety()`，在停止控制面或执行 SQLite → PostgreSQL 迁移前，同时校验 systemd 与 Docker 模式下的 `src/lib/db/pg/pg-sync-db.mjs` 是否包含 `#1905` 的 `PG_SYNC_PROTOCOL_ERROR` 修复，阻断在未修复的旧版控制面（`<= 1.4.226`）上盲目切换至 PostgreSQL；`--status` 输出新增 `PG 同步桥` 安全状态项；为由脚本启动的 PostgreSQL 18 容器补齐 `checkpoint_completion_target=0.9`、`max_wal_size=1GB` 与 `idle_in_transaction_session_timeout=60000` 调优参数。
  - `deploy/install.sh`、`deploy/install-pg.sh`：新增 `url_points_to_local_host()`，修正 `need_local_pg()` 与 `need_local_redis()` 此前将已指向 `127.0.0.1` / `localhost` / `::1` 的 `DATABASE_URL` / `REDIS_URL` 误判为「外部托管服务」而跳过本地依赖启动/托管的边界问题；同步更新本地脚本缓存刷新锚点（`verify_pg_sync_rpc_safety`、`url_points_to_local_host`），确保升级后自动拉取最新安装与迁移脚本。
  - `docker-compose.yml`：为 PostgreSQL 18 服务对齐 `checkpoint_completion_target=0.9`、`max_wal_size=1GB` 与 `idle_in_transaction_session_timeout=60000`。
- **PostgreSQL 同步桥运行时可观测性与异常快失败（#1911）**：
  - `src/lib/db/pg/pg-sync-db.mjs`、`src/lib/db/pg/pg-sync-worker.mjs`：`poolStats()` 新增 `stale_dropped`（陈旧回包排空计数）与 `timeouts`（同步 RPC 超时计数）指标；worker 在 `shutdown` 或 `uncaughtException` 退出前向所有已挂载 `MessagePort` 的 `SharedArrayBuffer` 置位 `signal[1] = 1` 并广播 `Atomics.notify`，让正在等待的同步调用立即失败而不空等超时。
  - 回归测试：扩充 `test/deploy/test_install_pg.py` 与 `test/unit/pg-sync-db-rpc.test.mjs`，覆盖本地/远端 URL 识别、安全门禁拦截、PG 18 调优参数、过期回包/超时计数及 worker 异常退出快失败路径。
- 部署说明：本次改动涉及控制面（`src/lib/db/pg/`）与部署脚本/编排配置（`deploy/install.sh`、`deploy/install-pg.sh`、`deploy/replace-db-to-pg.sh`、`docker-compose.yml`）；前端（`web/src/`）、`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构、Gemini 宿主脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.228` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex/Gemini 槽位，重启 `vm2api` 一次即可生效。

## 1.4.228 — 2026-11-26 · 修复 Gemini 账号导入/授权后 `UNSUPPORTED_CLIENT` 误阻断与 CRAGGemini `CRAGR1` 兑换失败

- **修复 Gemini 客户端版本标识与 `UNSUPPORTED_CLIENT`（`gemini_client_unsupported`）误阻断（#1908）**：
  - `scripts/gemini_host_account.py`：升级 `loadCodeAssist` / `onboardUser` 元数据（补齐 `ideName: "antigravity"` 与 `ideVersion: "2.35.2"`）与 Antigravity User-Agent 梯队（`antigravity/hub/2.35.2 linux/amd64`、`antigravity/2.35.2 ... google-api-nodejs-client/10.3.0` + `X-Goog-Api-Client: gl-node/22.21.1`、`antigravity/1.5.18`），命中 `UNSUPPORTED_CLIENT` 或非 200 时自动回落至 `daily-cloudcode-pa.googleapis.com`；放行存在 `allowedTiers` 的账号自动 onboarding；当 `fetchAvailableModels` 成功返回可调用模型列表时清除误报的 `client_unsupported`。
  - `scripts/gemini_host_native.py`、`scripts/gemini-host.py`：将 `EligibilityDiagnostic` 捕获的 `gemini_client_unsupported` 标记为存活就绪会话的 advisory 诊断，不再抢先杀死能正常推理的 `agy` 常驻进程，回合成功时自动清除，仅在进程真实失败或退出时按终态诊断上报 `403 gemini_client_unsupported`（地区/身份核验阻断语义保持不变）。
- **修复 CRAGGemini `CRAGR1` 兑换码兑换链路与宿主机载荷/目录初始化（#1908）**：
  - `scripts/gemini-host.py`、`src/lib/gemini/subscription.mjs`：新增无参 `ensure-payload` 控制 socket 动作（复用 `ensure_payload()` 根验签边界），当宿主机处于 `install_on_create` 尚未物化 `share/gemini/current` 时，在 `redeem` / `sync` / `recover` / `upgrade` / `bind` 遇到 `gemini_subscription_package_unready` 自动物化已暂存的签名默认载荷后再执行兑换；容器环境下优先从 `/run/crag-host-machine-id` 派生宿主机标识，对齐 Claude CRAG 订阅。
  - `web/src/features/billing/crag-shop.tsx`、`web/src/features/import/gemini-environments.tsx`：将 `gemini_subscription_package_unready`、`gemini_subscription_authority_unavailable`、`gemini_subscription_sync_pending`、`license_unconfigured` 等错误码加入 `GEMINI_FALLBACK_DISPLAYABLE_ERRORS`，不再静默吞掉 Gemini 报错而误显 Claude 的「此码不可用于本机订阅或已失效」；补齐 `crag_subscription_host_identity_unavailable` 回落，并在已激活环境详情页保留「叠加/续费 CRAGGemini 订阅」入口。
  - `deploy/install.sh`：保护非 `/opt/vm2api` 宿主安装目录，防止 `.env` 中的容器路径 `KIN_DATA_DIR=/opt/vm2api/data` 误覆盖 `vm2api-gemini.service` 的 `--crag-host-dir`。
- 部署说明：本次改动涉及控制面（`src/lib/gemini/`）、前端（`web/src/`）、`deploy/install.sh` 与 Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`、`scripts/gemini_host_native.py`）；`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.227` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex 槽位，重启 `vm2api` 一次即可生效；Gemini 宿主机需执行 `install.sh prepare-gemini` 同步宿主脚本并重启 `vm2api-gemini`。

## 1.4.227 — 2026-11-26 · 修复 PostgreSQL 同步桥接层 `PgSyncDb` 在 `Atomics.wait` 虚假唤醒或超时后的永久 RPC 响应错位

- **修复 PostgreSQL 同步适配层（`PgSyncDb` + `pg-sync-worker`）RPC 协议永久错位导致的线上大面积 500 / 401 / 403（#1905）**：
  - 根因：`src/lib/db/pg/pg-sync-db.mjs` 原先使用 4 字节二值 `0/1` `SharedArrayBuffer` 信号，且读取 `receiveMessageOnPort(this._port)` 时未校验 `msg.id === id`、也未排空过期回包。当 `Atomics.wait(signal, 0, 0, timeout)` 发生合法的 spurious wakeup（`signal[0]` 仍为 `0`）时，兜底循环 `Atomics.wait(signal, 0, 1, 1)` 因预期值不等在 `<0.1ms` 内空转 500 次提前抛错；任意早退（虚假唤醒或 `PG_SYNC_TIMEOUT`）都会把 worker 迟到的回包滞留在 FIFO `MessagePort` 中，导致进程后续全部同步 DB 查询永久偏移 ≥1 个槽位（表现为 `rows.map is not a function`、正常 API Key 误判 `401` / `403 api_key_disabled`、重复 `INSERT` 撞 `accounts_pkey` 与大面积 `500`），只能重启恢复。
  - 修复：`src/lib/db/pg/pg-sync-worker.mjs` 将唤醒信号改为单调递增计数（`Atomics.add(signal, 0, 1)` + `Atomics.notify(signal, 0)`）并兜底捕获 `port.postMessage` 序列化异常；`src/lib/db/pg/pg-sync-db.mjs` 改为 8 字节 `SharedArrayBuffer`（分离回复计数与 worker 退出标志），请求前与等待循环中按 `msg.id < id` 排空陈旧回包、严格匹配 `msg.id === id`（遇到非法未来 id 闭失败报 `PG_SYNC_PROTOCOL_ERROR`），先读计数再读端口并按有界分片等待直至截止时间以免疫虚假唤醒与丢失唤醒；`BEGIN` 超时时异步补发 `rollback` 防止 worker 泄漏 `txClient`。
  - 回归测试：新增 `test/unit/pg-sync-db-rpc.test.mjs`，覆盖 spurious wakeup、`PG_SYNC_TIMEOUT` 后迟到回包排空与自动自愈、`BEGIN` 超时回滚清理及结构化错误透传。
- 部署说明：本次改动仅涉及控制面（`src/lib/db/pg/`）；前端（`web/src/`）、`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构、Gemini 宿主脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.226` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex/Gemini 槽位，重启 `vm2api` 一次即可生效。建议所有启用 `db_engine=postgres` 的生产实例立即升级至本版本。

## 1.4.226 — 2026-11-26 · `cache_control` 非法断点自动纠错与 `CRAG_CACHE_CONTROL` 恢复；CRAGGemini 安装/升级与 `UNSUPPORTED_CLIENT` 修复；Codex 凭证吊销升级为不可调度与工具 schema 兼容重试；集群槽位容器先起后删

- **`cache_control` 非法断点自动纠错与 `CRAG_CACHE_CONTROL` 零执行恢复（#1901）**：
  - `src/lib/protocol/cache-ttl.mjs` 收口为缓存纠错单一真值源，新增 `normalizeCacheControlObject` / `isCleanCacheControl` / `repairCacheBreakpointsInPlace` / `repairCacheBreakpoints`（合法体零拷贝直通），覆盖 `tools`、`system`、`crag_prompt.blocks`、`messages`（含递归嵌套 `tool_result.content`）与根级 `cache_control`：剥离 `thinking` / `redacted_thinking` 断点与非 `ephemeral` 畸形标记、规范非法 TTL、按需把嵌套 `tool_result.content` 断点提升至父级、超 4 点预算时按价值从低到高裁剪（`nested` → 历史旧消息 → `tools` → `system` → 最近 2 条活跃消息）、补齐省略 TTL 并修正 `5m`/省略 → `1h` 逆序。此前 #1731 / #1849 / #1881 的收敛对这些非规范断点直接 `400 invalid_cache_control` 拒单。
  - 合并 `normalizeCacheTtl` 与 `normalizeCacheTtlOrFallback`，`validateCacheBreakpoints` 复用 `collectCacheEntries` 保证校验与修复遍历顺序一致，`stripIllegalCacheControlFields` / `stripCacheScopeFields` 统一委托 `walkCacheNodes`。
  - `src/lib/protocol/{anthropic-policy,crag-whitelist,handle-protocol,outbound-attempt}.mjs`、`src/lib/pool/upstream-error-policy.mjs`、`src/lib/transport/go-worker-client.mjs` 与 `protofront/internal/{server,strip}`：预算统一计入 CRAG 边界，并让零上游执行、未提交的 `502 crag_policy_blocked`（`CRAG_CACHE_CONTROL`）可恢复而非直接阻断返回。
- **CRAG advisor 工具 `max_tokens` 与 advisor beta 声明（#1898）**：
  - `src/lib/protocol/crag-whitelist.mjs`：`ADVISOR_TOOL_KEYS` 补回 `max_tokens`。此前键集为 `['type','name','model','max_uses','caching','cache_control']`，`pickKeys` 直接丢弃该项，等于静默取消调用方对单次 advisor consultation（thinking + text）自身开销的上限；与本批次 `tool_use.extension`、`thinking.block_binding` 同一形状，白名单 advisor 分支此前零测试覆盖。新测试钉住全部文档化选项，并保留原有 fail-closed 行为（带 `input_schema`、name 不符、model 为空的 advisor 仍直接拒绝）。
  - `src/lib/protocol/outbound-attempt.mjs`：`prepareOutboundHeaders` 重建出站 `anthropic-beta` 时不再丢弃 advisor 的 beta —— `withRequestProtocolBetas` 从 body 重新推导时不认识该 beta（全仓零命中），为工具本身与重放结果显式声明。现代 CRAG print 的 beta 走 header，内核从 header 解析无需改动。
- **修复 CRAGGemini 最新载荷安装/升级与 `UNSUPPORTED_CLIENT` 误判（#1899）**：
  - `deploy/install.sh`：默认载荷缓存由硬编码 `defaults/0.3.0` 改为与 `gemini-maintenance.py` 一致的内容寻址 `defaults/<manifest_sha256>`，识别维护代理托管/CRAG 安装而不覆盖 `--public-key` / `--egress`，可用时传 `--reuse-agy`，升级陈旧默认安装时原子切换 `share/gemini/current` 并在重启失败时回滚。
  - `scripts/gemini-maintenance.py`：识别 `defaults/` 下（或钉选发行方哈希）的默认 CRAG 公钥，`install` / `repair` / `recover` 不再与 `409 manual_source_required` / `repair_release_unknown` 互锁；`scripts/fetch-default-gemini.py` 的 `prepare()` 支持 `--reuse-agy`，`download()` / `download_bounded()` 对瞬时网络/5xx 有界重试且不重试完整性失配。
  - `scripts/gemini_host_account.py`：`loadCodeAssist` / `onboardUser` 补齐 `platform: LINUX_AMD64`、`pluginType: GEMINI`，命中 `UNSUPPORTED_CLIENT` 时自动以备用 Antigravity User-Agent 重试，持续失败归类为 `client_unsupported` 而非笼统 `ineligible`；`scripts/gemini_host_native.py`、`scripts/gemini-host.py`、`src/lib/gemini/{routes,scheduler}.mjs` 与前端 `gemini-account-status.ts` / `gemini-recovery.ts` / `gemini-environments.tsx` 全链路透传 `client_unsupported` / `gemini_client_unsupported` 并指向「设置 → Gemini 维护」，同时防止陈旧探测结果重新污染已由实际推理证明可用的账号。
- **Codex 凭证吊销（grant death）升级为不可调度四态（#1900）**：
  - 现象：Codex 槽位的 401 `token_revoked` / `Encountered invalidated oauth token` 此前只换来 `codexFailureHold` 的 5 分钟进程内挂起（笼统 `oauth_401`），不落盘、不置不可调度，被吊销的槽每轮重新入选并持续打上游 401（生产上三个槽位约 11 小时每小时一次 401，面板仍显示健康）。
  - `src/lib/protocol/codex-models.mjs`：`refreshCodexAccessToken` 读取 401/403 响应正文并将上述措辞归类为 `oauth_revoked`（带 `revoked` 标记与 `description`），普通拒绝仍为 `refresh_rejected`。`src/lib/protocol/handle-codex.mjs` 新增 `isCodexGrantDead`（措辞对齐 Claude 池，**刻意不含 `invalid_grant`**，那是重放旧 refresh token 的典型轮换竞态误报），请求路径落盘停泊并将挂起升级为永久；`search` / `images` JSON 端点共用 `parkCodexGrantDeadIfHit`，`refreshSearchAccess` 经共享在途缓存传播 `grant-dead:` 判定以覆盖合成 401（access 过期、无正文）形态。
  - `src/lib/vm/codex-slot.mjs` 新增 `markCodexGrantDead`，复用权威变更入口 `applyUnschedulable`，幂等、不覆盖其他 unschedulable 判定（如 `organization_disabled`），并以 `_token_version` 闸门拒绝运维换票之后的迟到停泊；`src/lib/oauth/openai-quota.mjs` 的 `rotateIfNeeded` 将 `oauth_revoked` 视为结构性并停泊，面板文案区分「凭证已被吊销」与「刷新失败」。
  - 复活路径：`commitImportedCodexVm` 与面板 `oauth/refresh` 成功后调用 `clearOpenAIAccountHold`（此前仓内没有任何地方清除该永久内存挂起，重新授权的槽位要等进程重启才对调度器可见）；`src/lib/vm/vm-registry.mjs` 的 `summarizeCodexSlot` 不再把 `refresh_error` 硬编码为 null。
  - 同时纳入 Codex 槽位的定时凭证刷新（`src/lib/oauth/credential-refresh-monitor.mjs`、`src/server.mjs`），与既有刷新监控同一套调度。
- **Codex 工具 schema 编译失败兼容重试（#1879）**：`src/lib/protocol/codex-convert.mjs` 新增 `codexCompatibleFunctionTools()`，`handle-codex.mjs` 仅在收到 400 `invalid_json_schema` 且匹配 `Invalid schema for 'tools[N].parameters': Unsatisfiable schema:`、尚未向客户端输出、尝试预算允许时，于同一槽位与会话重试一次，只为省略 `strict` 的函数工具补 `strict: false`，保留工具顺序、名称、参数 schema 与显式 `strict`；兼容重试计入总尝试预算，上游再次拒绝即如实返回。实测一次含 57 个工具的请求由 400 变为 200 `response.completed`。
- **集群槽位容器先起新再删旧（#1884）**：`src/lib/cluster/remote-slot.mjs` 的 `startRemoteSlotAdmitted` 不再先 `removeContainer` 再重建。控制面升级会改变每个节点槽位的镜像 tag（内容寻址载荷哈希），随后的重建若在镜像构建/文件推送/`docker create`/`docker start` 任一步因链路饱和断开（典型为升级后 `warmNodeSlotImages` 的构建风暴），槽位会落得没有任何容器——泄漏的 `slot-runtime:` 维护挂起使其无法调度，且凭证在此期间停止刷新（生产已出现两次）。现改为把旧容器改名留底（`migrationBackupName` 控制在 Docker 63 字符限制内）、断开其网络以释放 endpoint、在真实名称下创建并启动新容器、确认起稳后再删除留底；任一步失败则回滚——删除半成品、改回原名、按快照恢复网络 endpoint、原先在运行的重新启动。新增回归 `test/unit/remote-slot-restart-loop.test.mjs`。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、Go 协议前置（`protofront/`，运行期默认 `KIN_PROTO_FRONT=node`）、`deploy/install.sh` 与 Gemini 宿主/维护脚本（`scripts/gemini-host.py`、`scripts/gemini-maintenance.py`、`scripts/gemini_host_account.py`、`scripts/gemini_host_native.py`、`scripts/fetch-default-gemini.py`）；`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.225` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex 槽位，重启 `vm2api` 一次即可生效；Gemini 宿主机需执行 `install.sh prepare-gemini` 同步宿主与维护脚本后重启 `vm2api-gemini`，CRAGGemini 安装/升级与 `UNSUPPORTED_CLIENT` 修复才会生效。

## 1.4.225 — 2026-11-26 · 修复 Claude Code `response stream was malformed`（`response_headers` 子串误过滤与保活帧交错）；CRAG 内核白名单保留 `tool_use.extension`；恢复详情面完整邮箱展示与名称优先语义

- **修复下游 Claude Code `API Error: The response stream was malformed` 且网关零错误日志（#1888）**：
  - `src/lib/protocol/handle-protocol.mjs`：新增 `createResponseHeadersSseFilter()`，仅丢弃真正的 `response_headers` 控制帧（`event: response_headers` 或 JSON `type === "response_headers"`）。此前 `/response_headers/.test(line)` 会命中任何正文/思考/工具 JSON 中含该字面量的模型增量，而前导 `event: content_block_delta` 与尾随空行仍被写出，下游收到空 `data` 触发 `JSON.parse("")` → `SyntaxError`，网关侧却记录 `200 OK`。
  - `src/lib/protocol/stream-keepalive.mjs`：保活心跳在具名 SSE 帧（`event:` 到空行之间）写入中时让行（`inFrame` 守卫），避免切断 SSE 帧；在 `message_start` / `message_delta` / `endAttempt()` 时清理活动块状态，支持 `server_tool_use`，并阻止已关闭索引的增量重新装载 `blockIndex`，消除 `StreamMalformedEventError("closed")`。
  - `src/lib/transport/go-worker-client.mjs`：非 handoff SSE 读取改用 `StringDecoder("utf8")` + `decoder.end()`，修复跨 TCP 分块的多字节字符被 `chunk.toString("utf8")` 截断损坏。
  - 新增回归 `test/unit/stream-keepalive.test.mjs`、`test/unit/stream-queue-keepalive.test.mjs`。
- **恢复管理面详情页完整邮箱与名称优先标题语义（#1880，修 #1819 回归）**：
  - `web/src/lib/vm-kind.ts`、`web/src/components/platform-chip.tsx`：`slotDisplayTitle` / `SlotIdentity` 恢复「自定义名称优先 → 邮箱 → id」，不再让脱敏邮箱顶掉自定义名称（此前破坏详情页标题、各弹窗标题、集群表与 key 弹窗的既有命名工作流）。
  - `web/src/features/vm/vm-detail-card.tsx`、`detail-status-board.tsx`、`detail-account-tab.tsx`、`vm-row-detail.tsx`、`web/src/features/import/gemini-environments.tsx`：详情卡「邮箱」、状态板、账号 tab「ChatGPT 账号」、行展开详情与 Gemini 环境详情直出完整邮箱（admin-only 控制台的账号审阅、换邮箱核对与风控判读主键）；列表/网格/选择器维持 `formatSlotEmail` 脱敏 + 悬停 title 全文，防偷窥口径不变。
  - `web/src/features/vm/vm-stats-dialog.tsx`、`web/src/features/keys/key-limits-dialog.tsx`：修正悬停 title 不再挂脱敏字符串。
- **修复 CRAG 零信任白名单丢弃 `tool_use.extension` 致已发工具重放在逐跳净化时失效（#1893）**：
  - `src/lib/protocol/crag-whitelist.mjs`：`BLOCK_KEYS_BY_TYPE.tool_use` 键集补回 `extension`。#1731 的零信任白名单按类型键集重建每个内容块，`tool_use` 键集遗漏该键，`pickKeys` 因此在 CRAG 路径上将其丢弃——`handle-protocol.mjs` 恢复的网关自有已发工具重放（含 `extension`）在随后的逐跳净化中被再次抹掉。该值由重放账本铸造并覆盖客户端回传内容，且 CRAG 续接哈希覆盖这些字节，必须原样透传（与 `thinking.block_binding` 同形，`cli-node` 侧 `kernel-request.mjs` 本就保留）。
  - `test/unit/outbound-log-envelope.test.mjs` 对齐 #1731 的出站信封断言语义，并将 `outbound-log-envelope` 纳入 `package.json` 的核心测试集。
- 部署说明：本次改动仅涉及控制面（`src/lib/protocol/`、`src/lib/transport/`）与前端（`web/src/`）；`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构、Gemini 宿主脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.224` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex/Gemini 槽位，重启 `vm2api` 一次即可生效。

## 1.4.224 — 2026-11-26 · 加固 CRAG 订阅/商城归属与直充续费链路、对齐 CRAGGemini 订阅同步；CRAG 槽位内核能力重派与计费增强；Gemini 回调会话与零令牌排空归并

- **CRAG 订阅与商城重构回归修复与归属安全加固（配套 `dofastted/crag#30` 与新版 `crag-shop`）**：
  - `src/lib/vm/crag-subscription.mjs`、`src/lib/admin/crag-subscription-routes.mjs` 及前端 `crag-device-identity.tsx`、`crag-host-subscription.tsx`、`crag-cloud-orders.tsx`、`crag-subscription-errors.ts`、`queries.ts`：整机迁移（`POST /api/panel/crag-subscription/migrate`）要求提供原宿主机下任一历史订单号或原 `CRAGR1` 兑换码作为归属凭证并在迁入时立即绑定目标宿主机随机凭据；首次直充拉取 `CRAGH2` 权益后立即通过 `/recover` 替换临时占位凭据；修正云端历史订单面板有效兑换券计数（兼容 `active` 布尔字段）与续费后动态有效期展示（优先 `grant_expires_at`）。
  - `src/lib/admin/crag-shop.mjs`：修复已完成直充订单在 `POST /apply` 与 `POST /apply-renewal` 时因跳过远端状态检查误调 `/claim` 失败的问题，对直充订单执行 `/claim` 返回明确 `409 shop_direct_credit_no_voucher` 并自动同步宿主机权益。
  - `src/lib/gemini/subscription.mjs`：对齐 `crag-auth-gemini` 订阅链路，支持无本地凭据的直充/迁移宿主机首次 `status({ sync: true })` 自动拉取 `CRAGH2` 权益并立即绑定本地随机凭据，同时在凭据失配时借助本地已签名权益自动执行 `/recover` 恢复。
- **CRAG 协议预检、号池故障隔离与按模型 Advisor 计费增强**：
  - 支持 `crag_drop_foreign_thinking` 的 `foreign_only` 状态（#1887），允许 `tool_addition` / `tool_removal` 块通过内核预检、计入嵌套 `tool_result` 缓存断点并在内核白名单中保留 `thinking.block_binding`；当槽位因内核能力拒绝时自动重派一次、对重复不透明 CRAG 429 施加模型级冷却并将单会话 `stop-400` 熔断记账收口为单次；从 `usage.iterations` 上报按模型拆分的 Advisor 用量与费用（#1886）。
- **Gemini 回调日志与零令牌工具排空**：记录回调 `conversation_id`、为第三方请求提供 `session_id` 回退，并折叠零令牌工具排空帧（#1882）。
- 部署说明：本次改动仅涉及控制面（`src/`）与前端（`web/src/`）；`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.13`）、数据库迁移结构、Gemini 宿主脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.223` 均未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 Claude/Codex 槽位，重启 `vm2api` 一次即可生效（整机迁移归属校验与优惠券锁价续费需配套已部署的新版 `crag-auth` 与 `crag-shop`）。

## 1.4.223 — 2026-11-26 · 钉选 CRAGGemini 0.4.13（阻止 `agy` 20k MCP 工具截断）并收紧线协议工具名 55 字符上限

- **阻止 `agy 1.5.9` 20k Token 预算静默截断客户端/MCP 工具，并钉选 `CRAGGemini 0.4.13` 签名载荷**：
  - `deploy/payload.json` 将 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.26-gemini-0.4.13`（对应 `dofastted/antigravity-cli-proxy#18` / `v0.4.13`，沿用现有 `crag-auth-gemini` 授权锚 `f9572077…` / `d2470877…`），通过 `Hook::CustomizationBudget` 解除 20,000-token `CustomizationTokenBudget` 截断、消除布尔 `additionalProperties` Schema 冗余描述、`defer_ack=1` + `POST /internal/mcp/listed` 延迟确认 `tools/list` 刷新竞争，并仅剥离内部 `crag`/`craggemini` 前缀以完整保留客户端 `mcp__<server>__<tool>` 声明（#1873）。
  - `src/lib/protocol/gemini-convert.mjs` 与 `test/unit/gemini-convert.test.mjs` 将出站 wire 工具名缩短策略统一收口为 55 字符上限（叠加 `mcp_crag_` 前缀后严格不超过 64 字符 `ValidateToolName` 限制）（#1873）。
- 部署说明：本次改动仅涉及控制面（`src/lib/protocol/gemini-convert.mjs`）与 `deploy/payload.json`（CRAGGemini 默认载荷由 `0.4.12` 升级至 `0.4.13`，CRAG 维持 `3.1.21`）；前端（`web/src/`）、数据库迁移结构、Gemini 宿主脚本与 `bin/` / `share/wrap-cli` 相对 `1.4.222` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；升级控制面并在 Gemini 宿主机切换 CRAGGemini `0.4.13` 载荷、重启 `vm2api` 与 `vm2api-gemini` 即可生效。

## 1.4.222 — 2026-11-26 · Gemini 定向 AppArmor userns 策略与沙箱探针；常规日志错误详情持久化、writeHead 响应头捕获与跨跳关联 ID

- **Gemini 定向 AppArmor userns 策略、真实沙箱探针与安全 OAuth 早退归因**：
  - `deploy/install.sh` 与 `scripts/gemini-maintenance.py` 仅在开启 `kernel.apparmor_restrict_unprivileged_userns=1` 的宿主机按条件生成并原子加载受管 `/etc/apparmor.d/vm2api-gemini`（`abi <abi/4.0>`、`flags=(unconfined)`、`userns,`），并将 `AppArmorProfile=vm2api-gemini` 与 `After/Requires=apparmor.service` 内联至 `/etc/systemd/system/vm2api-gemini.service`（保持零 drop-in 约定，缺依赖或存在人工自定义配置时闭失败）（#1868，修 #1847）。
  - `scripts/gemini-host.py`、`scripts/gemini-maintenance.py`、`src/lib/gemini/routes.mjs` 及前端设置/导入/账号状态页新增有界无网 `setpriv` + `bwrap` 沙箱探针与 `sandbox` 维护检查项（区分 `gemini_sandbox_apparmor_restricted` 与 `gemini_sandbox_unavailable`，正/负 TTL 缓存并支持诊断强制刷新）；OAuth 登录通过 `Agy.poll_exit_status()`（`waitid(..., WNOWAIT)`）区分真实 8 秒超时与子进程早退/沙箱拒绝且零 PTY 泄露（#1868）。
- **常规日志结构化错误详情持久化、`writeHead` 响应头捕获与跨跳关联 ID**：
  - 新增纯增量可空迁移 `src/lib/db/migrations/069_log_error_details_and_hop_correlation.sql`（SQLite）与 `src/lib/db/pg/pg-migrations/006_log_error_details_and_hop_correlation.sql`（PostgreSQL 对等），为 `usage_logs` 与 `request_attempts` 补充 `upstream_type`、`error_details` / `error_details_json`、`error_code`、`hop_request_id` 及 `provider_{run,turn,attempt,request}_id`；`src/lib/core/errors.mjs` 新增白名单标量脱敏器持久记录 `#1705` 续接标量与 410 `reason`，`handle-protocol.mjs` 不再让泛化 `upstream_error` 掩盖具体映射码（#1869，关联 #1845）。
  - `src/lib/admin/request-log.mjs` 完整包装 `res.writeHead` 各类签名并在脱敏前按线序合并 `res.getHeaders()` 与 `writeHead` 头，确保 debug 日志保留 `x-request-id` 与 `x-should-retry`；`go-worker-client.mjs`、`native-handoff.mjs`、`log-fields.mjs`、`failover-runner.mjs` 及前端日志详情页（`SummaryTab`、`LogicTraceTab`）全链路记录并展示单跳 `hop_request_id` 与内核 `providerResult` 关联 ID（内部 `x-gateway-request-id` 仅限 Unix socket 且不进 CRAG v2 透传白名单）（#1869）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、数据库增量迁移（SQLite `069` / PostgreSQL `006`，纯可空 `ADD COLUMN IF NOT EXISTS` 在线无重写）、`deploy/install.sh` 及 Gemini 宿主与维护脚本（`scripts/gemini-host.py`、`scripts/gemini-maintenance.py`）；`deploy/payload.json`（CRAG `3.1.21` 与 CRAGGemini `0.4.12`）及 `bin/` / `share/wrap-cli` 相对 `1.4.221` 未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步脚本并刷新维护 bundle 后需重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance` 一次以启用 `sandbox` 探针与 OAuth 早退归因。

## 1.4.221 — 2026-11-26 · 修复 Gemini `crag_subscription` 分片崩溃 503 循环；钉选 CRAG 3.1.21 与遥测上传核验；商城画布缓存持久化、日志思考后缀对齐与 PostgreSQL 备份预检加固

- **修复 Gemini `crag_subscription` 分片 `license_error` 导致的周期性 `503 gemini_native_worker_unavailable`**：
  - `scripts/gemini-host.py` 在 `payload_mode == "crag_subscription"` 时强制 `_use_sharded_daemon()` 返回 `False`（统一走单账号 `NativeSession` 进程池，与每环境独立 `/etc/machine-id` 设备绑定保持一致），并对齐 `daemon_status()` 的 `planned_shards` 计算（#1863）。
  - 新增 `_clear_shard_fault()`，移除 `_acquire_shard_for_account()` 启动即清零退避计数的缺陷（仅在健康检查或 `open_stream` 真正就绪后重置），恢复 `2s → 60s` 指数退避；在 `_stream_native_infer()` 中，当分片在发送 SSE 响应头之前崩溃且开启 `daemon_fault_isolation` 时透明隔离并同请求回落至单账号 `NativeSession`（#1863）。
- **CRAG 遥测上传核验并钉选 CRAG `3.1.21` 签名载荷**：`deploy/payload.json` 将 CRAG 载荷升级至 `payload-2026.11.26-crag-3.1.21`；扩展 `src/lib/transport/rust-kernel-client.mjs`、`src/lib/vm/slot-process-status.mjs`、`src/lib/admin/kernel-catalog.mjs` 与前端 `telemetry-pane.tsx` / `seed-policy-card.tsx` / `detail-page.tsx`，补齐 CRAG 遥测上传校验状态与文档说明（#1859）。
- **CRAG 商城商品画布缓存持久化、Gemini 日志模型名对齐与 PostgreSQL 备份预检对齐**：
  - `src/lib/admin/crag-shop.mjs`、`crag-shop-supplier.mjs` 与 `web/src/features/billing/crag-shop.tsx` 持久化商品目录画布缓存，支持摘要哈希跳过重复拉取与上游超时回退（#1862）。
  - `src/lib/protocol/log-fields.mjs`、`src/lib/db/repos/usage-logs-view.mjs` 与 `web/src/features/logs/log-display.ts` 将 Gemini 思考档位后缀与上游裸 `modelVersion` 视为同源匹配（#1860）。
  - `src/lib/admin/backup-service.mjs`、`panel-routes.mjs` 与 `web/src/features/settings/backup-pane.tsx` 对齐 PostgreSQL 备份预检、HTTP 状态码与界面展示（#1858）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、`deploy/payload.json`（CRAG 升级至 `3.1.21`，CRAGGemini 维持 `0.4.12`）与 `scripts/gemini-host.py`；数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.220` 未变，预期 `SLOT_SYNC=skip`；Gemini 宿主机同步 `scripts/gemini-host.py` 后重启 `vm2api-gemini` 即可彻底消除 `503 gemini_native_worker_unavailable`（`v1.4.211`～`v1.4.220` 旧版在升级前可通过将 `accounts_per_daemon` 设为 `1` 临时止血）。

## 1.4.220 — 2026-11-26 · 钉选 CRAGGemini 0.4.12 并恢复 agy 工具执行；修复 PostgreSQL `cooldown_until` 类型归一与一键切库脚本

- **恢复 CRAGGemini `agy` 客户端工具执行并钉选 `0.4.12` 签名载荷**：
  - `deploy/payload.json` 将 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.26-gemini-0.4.12`（对应 `dofastted/antigravity-cli-proxy#16` / `v0.4.12`，沿用生产授权锚 `f9572077…` / `d2470877…` 与 `agy` `39816d49…`）（#1854）。
  - `scripts/gemini-host.py` 移除原生启动参数中的 `--mode plan`，避免 CRAGGemini 运行态锁死在计划模式；`src/lib/protocol/gemini-convert.mjs` 在工具转换链路剥离 `mcp_crag_*` / `mcp__crag__*` / `mcp_craggemini_*` / `mcp__craggemini__*` 内部前缀（#1854）。
- **PostgreSQL 迁移与运行时修复**：
  - `src/lib/gemini/scheduler.mjs`、`src/lib/db/repos/request-attempts-repo.mjs` 与 `scripts/migrate-sqlite-to-pg.mjs` 将 `request_attempts.cooldown_until` 统一归一化为整型 epoch 毫秒，避免 ISO 时间戳字符串触发 PostgreSQL `bigint` 写入/迁移异常（#1852）。
  - `deploy/replace-db-to-pg.sh` 的 `resolve_api_key()` 改为优先读取生效的 systemd `KIN_API_KEY` 而非陈旧 `.env` 中的 `VM2API_API_KEY`，并在 `cleanup_on_failure()` 回滚前先 `stop` 再 `start` `vm2api`，防止失败回退时进程继续持有已移除的 PostgreSQL 配置（#1855）。
- 部署说明：本次改动涉及控制面（`src/`）、`deploy/payload.json`（CRAGGemini 默认载荷由 `0.4.11` 升级至 `0.4.12`，CRAG 维持 `3.1.20`）、`scripts/gemini-host.py`、`scripts/migrate-sqlite-to-pg.mjs` 与 `deploy/replace-db-to-pg.sh`；前端（`web/src/`）、数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.219` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步脚本、更新 `deploy/payload.json` 与维护 bundle 并切换 CRAGGemini `0.4.12` 载荷后，重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance` 一次即可生效。

## 1.4.219 — 2026-11-25 · 修复 Gemini bwrap 直连目录穿越与熔断错误归因；Go 协议前置 sidecar 与官方透传开关；Gemini 代理选择器展示 IP/出口 IP/地区

- **修复 Gemini `bwrap` 直连目录穿越权限与熔断错误归因回归（消除全模型 503）**：
  - `scripts/gemini-host.py` 修复 `/run/vm2api-gemini/d`（`direct_root`）`0750` 权限阻断非特权 `bwrap` worker（`--clear-groups`）穿越挂载及 `<short_name>` 启动前非 `0700` 触发 `craggemini` `Config::validate()` 失败的问题：启动时创建/自愈 `direct_root` 为 `0711`（`root:gateway_gid`，仅穿越不可列举）、worker 启动前以 `0700`（`uid:uid`）创建 `native_dir`，待 worker 就绪后在 `_expose_direct_socket()` 将 `native_dir` 切换为 `0710`（`uid:gateway_gid`）并将 `kernel.sock` 设为 `0660`（`uid:gateway_gid`）（#1848）。
  - `scripts/gemini_host_native.py`、`src/lib/gemini/direct-client.mjs`、`src/lib/gemini/scheduler.mjs` 与 `src/lib/gemini/routes.mjs` 将内核 `account_circuit_open` 与全部候选账号被 `unitCircuit` 熔断的场景统一归因为 `503 gemini_native_worker_unavailable`（`gemini_operation_busy` 严格保留给队列满/并发饱和），并将公网 503 池并发文案（「当前可用 Gemini 账号并发繁忙，请稍后重试」）与面板 409 单环境锁文案分离（#1848）。
- **Go 无状态协议前置 sidecar、Web Settings 官方请求体透传开关与 130 用例离线基线**：
  - 新增纯 Go 标准库协议前置 sidecar（`protofront/` → `bin/kin-proto-front`）与 `src/lib/transport/proto-front-client.mjs`，实现星形 IR 与 4+1 入站协议双向编解码、Web Settings + 官方请求体双闸门透传校验、面向 CRAG/CRAGGemini/Codex 的防撞车剥离与畸形 JSON Schema `fail_closed_schema` 400 拦截，并通过 `KIN_PROTO_FRONT=node|shadow|go` 控制灰度切流（默认保持 `node` 不启动 sidecar，零行为变更、可即时回退）（#1849）。
  - `src/lib/protocol/codex-route.mjs` 新增 `codex.official_passthrough`（默认 `true`）、`src/lib/gemini/routing-config.mjs` 新增 `gemini.official_passthrough`（默认 `true`），前端在 `web/src/features/settings/openai-pane.tsx` 与 `gemini-config-pane.tsx` 暴露对应「官方 Codex/Gemini 请求体透传」开关；新增 `scripts/protocol-baseline/` 130 用例离线基线并将 `protofront` 接入 CI 与 `scripts/check-gofmt.mjs`（#1849）。
- **Gemini 代理选择器与详情页展示代理地址、出口 IP 与地区**：`web/src/features/import/gemini-operations.ts` 扩展 `GeminiProxy` 公开字段并新增 `geminiProxyAddress()` / `geminiProxyOptionLabel()`（安全处理 IPv6 方括号、区分中转域名与实测 `geo.ip`），同步应用于 `gemini-environments.tsx`（导入下拉与详情「绑定代理」）及 `gemini-proxy-panel.tsx`（重绑下拉与已绑卡片新增「代理地址」/「出口 IP」行）（#1843）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）以及默认关闭的 Go 协议前置源码（`protofront/`，运行期默认 `KIN_PROTO_FRONT=node`）；`deploy/payload.json`（CRAG `3.1.20` 与 CRAGGemini `0.4.11`）、`scripts/gemini-maintenance.py`、数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.218` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步 `scripts/gemini-host.py` 与 `scripts/gemini_host_native.py` 后需重启 `vm2api-gemini` 一次以启用 `bwrap` 直连目录两阶段权限修复。

## 1.4.218 — 2026-11-25 · CRAG 订阅宿主机直充/锁价续费/整机迁移与云端订单；PostgreSQL 运行时、备份与一键迁移加固；CRAG v2 续跑 transcript 迁至来宾 tmpfs

- **CRAG 订阅极简重构（`host_id` 直充、锁价续费、云端历史订单与整机零冷却迁移）**：
  - `src/lib/vm/crag-subscription.mjs` 与 `src/lib/admin/crag-subscription-routes.mjs` 在 `GET /api/panel/crag-subscription` 暴露完整 64 位十六进制 `host_id`，允许无本地凭据时零 Bearer 调用并在 `status()` 自动拉取已直充或升级的 `CRAGH2` 权益；新增 `GET /api/panel/crag-subscription/orders` 与 `POST /api/panel/crag-subscription/migrate`（支持 64-hex `host_id` 或设备 UUID，零冷却整机迁移）。
  - `src/lib/admin/crag-shop.mjs` 与 `src/lib/admin/crag-shop-supplier.mjs` 在创建标准/设备订单时自动注入当前宿主机 `host_id` 实现支付完成后直充激活，并支持 `sku: "renewal"` + `renew_order_id` 一键锁价续费（不再依赖旧版 `CRAGRP1` `renewalProof`，商品涨价或下架后仍锁定原实付金额）。
  - 前端新增 `web/src/features/billing/crag-cloud-orders.tsx`（`CragCloudOrdersPanel`），并扩展 `crag-shop.tsx`、`crag-device-identity.tsx`、`crag-host-subscription.tsx`、`crag-subscription-errors.ts` 与 `queries.ts`，展示可复制完整 `host_id`、有效/总计兑换券数、云端历史订单、一键锁价续费与整机/单笔迁移（保留 `#1826` 身份冲突重建能力）（#1842，配套 `dofastted/crag#28`）。
- **PostgreSQL 运行时、备份恢复、流式迁移预检与 systemd 一键脚本端到端加固**：
  - 运行时与可观测性：`src/lib/db/database.mjs` 新增 `withSavepoint()` 并接入 `write-behind.mjs`、`request-log.mjs`、`legacy-import.mjs` 隔离 PG 事务内单条 SQL 异常（防 `25P02` 污染批次）；`pg-sync-db.mjs` 在 worker `error`/`exit` 时唤醒 `Atomics.wait` 并施加有界 RPC 超时；`usage-logs-repo.mjs` / `usage-logs-view.mjs` 统一不区分大小写检索（`LOWER(col) LIKE ?`）并经 `settings.usage_logs_db_created_at` 保留历史覆盖起点；`cache-client.mjs` 在 Redis 不可达时回退 PG `LISTEN/NOTIFY`；`dashboard-aggregator.mjs` 对齐 `IGNORED_ERROR_CODES` 并在咨询锁下清理 24 小时前 outbox；`database-metrics.mjs` 暴露 `pg_top_tables` 与 `pg_dashboard_watermark`（#1841）。
  - 备份与恢复：`backup-core.mjs` 通过 `PGPASSWORD` 传递凭据而非命令行 URI、`dumpPgLogicalNdjsonGz()` 按外键拓扑序经服务端 `NO SCROLL CURSOR` 流式导出、`restorePgSnapshotJob()` 以 `readline` 流式恢复并加 `lock_timeout = '30s'`；`backup-service.mjs` 回收 `pg_dump`/`pg_restore` 子进程并识别 `.pgdump` / `.pg.ndjson.gz` 孤儿归档（#1841）。
  - 迁移器与部署脚本：`scripts/migrate-sqlite-to-pg.mjs` 新增零停机 `--preflight` 预检、默认拒绝静默丢表/丢列（需显式 `--allow-partial-schema`）、安全对齐种子表、大表字节级进度及 `--verify` 序列与订单/VM 校验；`deploy/install-pg.sh`、`deploy/replace-db-to-pg.sh`、`deploy/install.sh` 与 `docs/POSTGRES_MIGRATION.md` 支持 systemd `vm2api.service` 优先检测、`systemctl show` 读取真实 drop-in 端口/环境、`0600` `.env.postgres` 凭据隔离及 Phase 0 零停机预检（#1841）。
- **CRAG v2 续跑 transcript 目录同步迁至来宾 tmpfs 避免 9p 写回卡死**：`docker/kin-kvm/guest/kin-crag-apparmor` 抽象 `isolate_tmpfs` / `release_tmpfs`，在 `#1741` `/run/kin/work` 之外新增受管 drop-in `46-vm2api-crag-transcripts.conf`，在内核启动前防符号链接跟随并将 `/home/kincli/.claude/projects` 挂载为来宾 tmpfs（`mode=0700,uid/gid=kincli,size=512m,nosuid,nodev`），失败时自动退回原 9p 目录，离开 CRAG v2 时清理受管 drop-in 且保留管理员自定义文件（#1838）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、PostgreSQL 迁移/安装脚本（`deploy/install*.sh`、`deploy/replace-db-to-pg.sh`、`scripts/migrate-sqlite-to-pg.mjs`）及 KVM guest 侧脚本（`docker/kin-kvm/guest/kin-crag-apparmor`）；`deploy/payload.json`（CRAG `3.1.20` 与 CRAGGemini `0.4.11`）、Gemini 宿主脚本、SQLite 迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.217` 均未变，常规升级预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位（KVM CRAG v2 槽位下次重启启用 `46-vm2api-crag-transcripts.conf`；CRAG 订阅直充/锁价续费/整机迁移需配合 `crag-auth` `dofastted/crag#28` 生效）。

## 1.4.217 — 2026-11-25 · Codex `token_revoked` 自动摘牌；探活组织禁用直挂四态；主动查询静置窗边界修复；无凭证运行槽与额度条交互校准

- **Codex 槽位 OpenAI `token_revoked` 凭证吊销与 Claude 同口径自动摘牌**：将 OpenAI 401 吊销文案（`token_revoked` / `invalidated oauth token`）统一纳入错误分类（`classifyOAuth401` / `GRANT_DEAD`）、`FailoverRunner` 刷新恢复、`credential-refresh-monitor`、`oauth-credentials`（`refreshErrorCodeOf` 写盘归一为 `oauth_revoked`）、调度资格门、transport 致命判定、`usage-probe-monitor`（跳过死凭证探活）、`panel-api` 遗留清理与前端 `web/src/lib/vm-status.ts` 状态模型，避免死号持续占座雪崩；中流（`terminalState: incomplete`）吊销维持 `oauth_unconfirmed` 保守语义，历史 `refresh_error: "token_revoked"` 旧值同步判死（#1814）。
- **官方 `/usage` 探活识别组织禁用并直接挂起槽位**：`src/lib/pool/upstream-error-policy.mjs` 导出共享检测器 `isOrganizationDisabledText` 与 `isOrganizationDisabledUsageResult`（覆盖 `400`/`401`/`403` 及对象/字符串形态）；`panel-api.mjs` 探活在裸 401 致命分支之前识别组织禁用并直接 `markUnschedulable('organization_disabled')`（重读 `vm.json` 同步刷新可用性），仅操作员手动恢复；`account-quota.mjs` 不再对组织禁用打 `rate_limited` 退避并保留原始错误文案；`usage-probe-monitor.mjs` 跳过已挂起的 `organization_disabled` 槽位避免持续消耗 403 并覆写挂起时间（#1822）。
- **主动用量查询保留近期无 Header 推理的静置保护**：`src/lib/pool/account-quota.mjs` 的 `5h`/`7d` 与 `7d_oi` 主动对账路径改用 `maxTimestamp(existingSampleMs, latestActivityAtMs)`，避免近期仅更新 `last_used_at` 而未带新额度 Header 的推理被普通主动查询绕过 5 分钟静置窗，显式 `force_reconcile` 行为保持不变（#1836，关联 #1776、#1820）。
- **前端无凭证运行槽状态与额度条展示校准**：`web/src/lib/vm-status.ts` 的 `vmRunning()` 仅按实际运行态判定（`running`/`ok`/`active`，缺省 `status` 时才结合 `has_token` 兜底），修复无凭证但仍在运行的槽位在面板误显为「停止」且无法关机/改编号的死锁（#1824）；`web/src/features/vm/vm-list-table.tsx` 移除额度进度条内易被误读为用量游标的竖直时间刻线，保留悬停 `title` 时间进度提示（#1810）。
- 部署说明：本次改动仅涉及控制面（`src/`）与前端（`web/src/`）；`deploy/payload.json`（CRAG `3.1.20` 与 CRAGGemini `0.4.11`）、Gemini 宿主脚本、数据库迁移结构与 `bin/` / `share/wrap-cli` 相对 `1.4.216` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位（若从 `1.4.215` 直接跨版升级至 `1.4.217`，需一并按 `1.4.216` 说明同步 Gemini 宿主脚本并切换 CRAGGemini `0.4.11` 载荷）。

## 1.4.216 — 2026-11-25 · 钉选 CRAGGemini 0.4.11 与 1-hop 直连数据面；设置页全量巡检校准；CPA/sub2api 导入、主动用量对账、CRAG 冲突重建与槽位邮箱脱敏统一

- **CRAGGemini `0.4.11` 签名载荷升级、429 恢复增强、分片订阅守卫与 1-hop 直连数据面**：
  - `deploy/payload.json` 将 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.25-gemini-0.4.11`（Debian 12 离线构建 `<= GLIBC_2.34`，沿用既有生产授权锚 `f9572077…` / `d2470877…` 与 `agy` `39816d49…`），交付 `dofastted/antigravity-cli-proxy#13` 与 `#14`（`gemini-4-carbon-high` 推理强度、默认 `agy` 详略度、原生四协议 API、`agy 1.5.9` 非 200 错误体捕获、槽位池恢复与按账号 `LicenseGate` 隔离）（#1832）。
  - 优化 `src/lib/gemini/routes.mjs`、`prompt-normalizer.mjs`、`scheduler.mjs` 与 `src/lib/protocol/{gemini-convert,handle-protocol}.mjs`，按 `(target, upstreamModel)` 缓存出站载荷与归一化结果、文件指纹化缓存许可与短时目录；结构化区分 Google 429 `QUOTA_EXHAUSTED`（含 `quotaResetDelay` / `retryDelay`）与无原因 `gemini_content_rejected`（内容拒绝不冷却/不切号，短 RPM 有界重试）；`scripts/gemini-host.py`、`scripts/gemini_host_native.py` 与 `scripts/gemini-maintenance.py` 在 `crag_subscription` 模式下启用 `CragDaemonShard`、按账号落盘 `crag-license`（`0600`）实时同步激活/吊销状态，暴露 `/run/vm2api-gemini/d/<short>/kernel.sock` 并新增 `POST /infer-target`；新增 `src/lib/gemini/direct-client.mjs` 实现热态 OAuth 回合 Node → CRAGGemini Unix Socket 1-hop 直连流式推理与连接池 `/cancel`，异常时透明闭失败回退至 `POST /infer`（#1829）。
- **Gemini 账号导入新增支持 CPA 与 sub2api 格式**：扩展前端本地解析与多账号选择器（`web/src/features/import/gemini-account-import.ts`、`gemini-environments.tsx`，单文件上限 2 MiB）与后端归一化（`src/lib/gemini/oauth-import.mjs`、`routes.mjs`），在原有 Antigravity Tools 导出之外支持 CLIProxyAPI（`type: "antigravity"` / `"gemini"`）与 sub2api（多账号包/单账号 JSON、OAuth 与 API Key、混合平台过滤），始终仅提交最小凭据且不上传/转发 `refresh_token`，同步更新 `docs/gemini-host.md`（#1821）；补齐 `test/unit/gemini-host.test.mjs` 对 `#1806` 默认调度字段的断言基线（#1833）。
- **设置页与运维控件全量巡检校准（Batch 1 & Batch 2）**：
  - 路由、调度、协议与脱敏语义校准：新增 `web/src/features/settings/routing-draft.ts`，移除保存「设置 → 协议」时的静默 `inheritProtocolOnSlots()` 副作用并保留未暴露 `compatibility` 字段；按变更区块触发归一化、缓存失效与保存提示，`SaveBar` 跨非路由标签持续可见，13 张摘要卡「待保存」角标按自身字段切片计算；校准会话绑定文案、移除死滑块 `pool.seat_grace_ms`、对齐 `FailoverRunner` / `PoolPane` 默认值与 `<Link>` 导航；启停与策略替换统一调用 `ensureRedaction` 并在禁用/替换时回收旧 `kin-redact` 子进程，`PUT /api/panel/routing` 在 `400` 阶段严格校验脱敏规则上限、`exhaustion_guard_new_session <= exhaustion_guard_stop`、`codex.catalog_client_version` 与日志保留/容量参数，`GET /api/panel/routing` 返回生效 `max_body_bytes` / `max_body_mib`，修复 `eagerToolStreamingEnabled` 默认极性（#1831）。
  - 顶栏权限、槽位面板与运维控制对齐：`ProfileDropdown` 与 `CommandMenu` 按面板视图权限过滤并完成 `ConfigDrawer` 中文化；优化 `OfficialCcSettingsPane`、`HealthPane`、`TelemetryPane`（拆离即时槽位与延后全局策略卡片、修复单位切换改写草稿）与 `Socks5Pane`；`notify.mjs` / `notify-pane.tsx` 补齐邮件（SMTP）渠道编辑与测试并规范化 `/cc#/cluster` 链接；`backup-pane.tsx` 替换原始配置块为本地化自动备份卡片并校验恢复/下载可用性；`GET /api/panel/version?refresh=1` 支持强制刷新且失败不续期 5 分钟缓存；`gemini-install-pane.tsx` 补全 `gemini_maintenance_*` 中文说明与提交不确定态区分（#1830）。
- **主动用量查询受控校准陈旧 Header 与强制对账**：`AccountQuota.ingestOAuthUsage` / `createActiveUsageQuery` 保持被动探测 `shouldCopyOfficialToExtra()` 守卫不变，仅在主动查询 `200 OK` 且字段完整时按窗口独立校验单调性、空闲态、`#1758` `reset_boundaries` 与 5 分钟静置窗，安全回校准陈旧 `5h`/`7d`/`7d_oi` Header 并清理过期冷却；对齐 `quota-tiers.mjs` `isNearLimit()`；`POST /api/panel/vms/:id/usage/query` 支持 `{ force_reconcile: true }` 并返回对账/保留窗口与剩余静置时间，前端展示保留反馈与二次确认强制对账弹窗（#1820，关联 #1776）。
- **CRAG 宿主身份冲突自动重建与手动重建路由**：`src/lib/vm/crag-subscription.mjs` 在 `host_id_collision` 时通过 `rebuildDeviceIdentity({ reason: 'host_id_collision' })` 优先切换无冲突硬件源、全部冲突时生成全新 128-bit 身份并立即签发配对凭据，`redeem()` / `claimByOrder()` 自动重建并重试一次；新增 `POST /api/panel/crag-subscription/rebuild-identity` 并在订阅页与宿主订阅提示中提供一键重建按钮（#1826）。
- **全槽位邮箱脱敏展示统一收口**：在 `web/src/lib/vm-kind.ts` 新增唯一事实来源辅助函数 `formatSlotEmail` / `slotRawEmail` / `slotDisplayTitle`（保留前 5 字符加省略号 + `@` + 域名前 5 字符，悬浮 `title` 保留完整邮箱），统一应用于 Claude / Codex / Gemini 机架卡、槽位表、行展开详情、详情页、密钥弹窗、集群机器详情与 Gemini 环境页，并在 `src/lib/vm/vm-registry.mjs` 保留顶层 `vm.email` 回退（#1819）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、`deploy/payload.json`（CRAGGemini 默认载荷由 `0.4.10` 升级至 `0.4.11`，CRAG 维持 `3.1.20`）以及 Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`、`scripts/gemini-maintenance.py`）；数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步脚本并切换 `0.4.11` 加密载荷后需重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance` 生效。

## 1.4.215 — 2026-11-25 · CRAGGemini 席位许可语义/同步恢复/换签对齐；`gemini-4-carbon-high` 思考强度与多协议对齐

- **CRAGGemini 席位许可语义、同步恢复与载荷密钥换签全链路对齐**：
  - `src/lib/gemini/subscription.mjs` 与 `src/server.mjs` 新增 `hasSyncPending()`、`recover()`、`refreshExpiredEntitlement()` 及启动/后台 15s 恢复循环，并通过 `withLock` 串行化同步避免竞态；`verifyCragGeminiSlotPermit()` 对载荷密钥漂移抛出 `license_payload_key_mismatch`，`bindEnvironment()` 在 `payload_key_conflict` / `host_binding_conflict` 时自动带 `reissue: true` 重试换签；导出唯一事实来源 `RECOVERABLE_GEMINI_SEAT_CODES`（`license_required` / `license_binding_mismatch` / `license_expired` / `license_payload_key_mismatch`）供 `src/lib/gemini/scheduler.mjs` 复用自愈；`src/lib/gemini/routes.mjs` 新增 `POST /api/panel/gemini/crag-subscription/sync` 与 `GET ?sync=1` 并在拉取库存前自动恢复残留 `sync-pending`（#1825）。
  - `scripts/gemini-host.py` 与 `scripts/gemini_host_native.py` 不再将 `craggemini` 非零退出一律塌缩为 `license_invalid`，改为解析结构化 JSON/stderr 精确归因，识别 `sync-pending` 返回 `gemini_subscription_sync_pending`（HTTP 503），并在 `license_status()` 中比对 `CRAGS1`/`CRAGL1` 与 `manifest.json` 的 `payload.key_id`（向下兼容 `0.4.10` 二进制）（#1825）。
  - `web/src/lib/gemini-account-status.ts` 与 `web/src/features/import/gemini-environments.tsx` 区分「宿主订阅同步中」与「未激活」、提供「继续同步订阅」操作按钮，补齐 `license_payload_key_mismatch` / `gemini_subscription_sync_pending` 文案，并将失效席位按钮与指引统一为「重新绑定 CRAG 席位」（#1825）。
- **Gemini `gemini-4-carbon-high` 思考强度传播、`agy` 默认详略度与多协议对齐**：完善 `src/lib/gemini/model-catalog.mjs`、`src/lib/protocol/gemini-convert.mjs`、`src/lib/protocol/gemini-model-policy.mjs`、`src/lib/gemini/routes.mjs` 与 `scripts/gemini-host.py`，补齐 OpenAI Chat `reasoning_content` / `extra_body.google.thinkingConfig`、OpenAI Responses `configuration_update` / `reasoning.encrypted_content` 往返及 Anthropic 会话中段 `output_config.effort` / `redacted_thinking` 签名透传（#1823）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）与 Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）；`deploy/payload.json`（CRAG `3.1.20` 与 CRAGGemini `0.4.10`）、数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步脚本后需重启 `vm2api-gemini` 生效。

## 1.4.214 — 2026-11-25 · 钉选 CRAG 3.1.20 与 CRAGGemini 0.4.10；多 CLI 429 触发词归一化与 410/429 透传；Gemini 串行每小时健康缓存

- **CRAG 3.1.20 与 CRAGGemini 0.4.10 签名载荷全线升级**：
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 升级 CRAG 至 `3.1.20`（`payload-2026.11.25-crag-3.1.20`，对应 `dofastted/crag@v3.1.20` PR `#26`），修复孤儿 transcript JSONL 回收（#1726）、首字节前 401 续跑可重试与 410 结构化 `details.reason`（#1215）及 `GET /api/oauth/usage` 转发（#1311），沿用生产授权锚（`9dbb4bc2…` / `835451e2…`）；同步在 `src/lib/core/errors.mjs` 对 `410 Gone` 按白名单透传 `details.reason`（`waiting_expired` / `handoff_expired` / `receipt_expired` / `cancelled`）（#1816）。
  - `deploy/payload.json` 升级 CRAGGemini 默认载荷至 `0.4.10`（`payload-2026.11.25-gemini-0.4.10`，对应 `dofastted/antigravity-cli-proxy@v0.4.10` PR `#12`），修复 MCP 冷启动同步等待、支持 OpenAI Responses `namespace` 工具（#1805）并捕获透传上游 429 `Retry-After`（#1769），沿用既有 CRAGGemini 授权锚（`f9572077…` / `d2470877…`）；同步更新 `scripts/gemini_host_native.py` 与 `scripts/gemini-host.py` 透传有界 `retry_after_ms` / `Retry-After` 至 `scheduler.mjs`（#1816）。
- **CRAGGemini 多 CLI 上游 429 触发文本归一化补全**：`src/lib/gemini/prompt-normalizer.mjs` 新增带代码围栏保护的幂等规则，覆盖二分定位的 4 项触发词——Claude Code `2.1.332` `<pasted_content>` 警告、官方 `pi`、`omp`（含 Hashline `UNSEEN. Re-read first.`）与 Codex CLI `0.171.0`，同步扩展 `detectCliFamily` 与 `LEADING_CLI_IDENTITY_RE`（#1816）。
- **Gemini 串行每小时健康探测缓存与设置页控制**：`src/lib/admin/health-probe.mjs` 扩展支持 `gemini-*` 模型（默认探测间隔 `3600s`、缓存 TTL `5400s`），跨全部入站协议（Google 原生、OpenAI Chat/Responses、Anthropic Messages 流式与非流式）与 CRAGGemini/API 通道直接命中缓存，全网关 Claude/OpenAI/Gemini 探测统一走单串行队列（`concurrency = 1`）；前端 **设置 → 探测 → 健康缓存**（`web/src/features/settings/health-pane.tsx`）新增 Gemini 开关、间隔、TTL、探测模型、快照展示与立即探测按钮（#1815）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、`deploy/payload.json`（CRAG `3.1.20` 与 CRAGGemini `0.4.10`）以及 Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）；`bin/kin-kernel`、`share/wrap-cli` 与数据库迁移未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步脚本并切换 `0.4.10` 加密载荷后需重启 `vm2api-gemini` 生效，CRAG `3.1.20` 经面板内核页或 `install.sh` 升级生效。

## 1.4.213 — 2026-11-25 · Google/Gemini 独立模型策略、`medium` 默认思考强度与模型/计费定价页接入

- **Google / Gemini 独立模型策略与 `medium` 默认思考强度**：新增 `src/lib/protocol/gemini-model-policy.mjs`（持久化键 `gemini_model_policy`），严格作用于 `gemini-*` 系列与 Gemini 槽位，缺省为所有 Gemini 模型启用 `default_effort: 'medium'`；新增 `GET/PUT/POST /api/panel/model-policy?platform=google`、`POST /api/panel/model-policy/sync-gemini` 与 `catalog-monitor` 定时同步（融合实时 Gemini 槽位、Gemini API 端点与 `models.dev` Google 目录）；在全部入站协议（`gemini`、`openai-chat`、`openai-responses`、`anthropic`）省略思考强度时自动注入默认 `medium`（显式指定强度或关闭思考时保持原样，且不破坏 CRAGGemini SHM 最小载荷约束），支持无后缀 Gemini 模型在 Antigravity 槽位解析到 `-medium` 档位，并在 `scheduler.catalog()` / `scheduler.stream()` 执行启停策略开关（#1811）。
- **模型页与计费页接入 Google 模型定价**：将 Google Gemini 模型接入 `pricing-view`、模型页 Google 供应商标签与「同步 Google」流程，并在计费页新增 Google 定价表与 `google/*` 价格覆写弹窗（#1811）。
- 部署说明：本次改动涉及控制面（`src/`）与前端（`web/src/`）；`deploy/payload.json` 载荷钉选（CRAG `3.1.18`、CRAGGemini `0.4.9`、最新 `kin-worker`）、`scripts/gemini-host.py`、数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启 `vm2api-gemini` 或既有 Claude/Codex 槽位。

## 1.4.212 — 2026-11-25 · Gemini 槽位面板控制与视图全面对齐；`/crag-subscription` 自动识别 CRAGGemini `CRAGR1` 兑换码

- **Gemini 槽位面板控制与视图与 Claude/GPT 槽位全面对齐**：新增 `src/lib/gemini/slot-prefs.mjs`（基于 `SettingsRepo` `gemini_slot_prefs` 持久化 `schedulable`、`schedule_level` P1–P10 与 `display_name`，无需数据库迁移）并接入 `createGeminiScheduler` 调度与熔断/冷却清理；扩展 `GET /api/panel/gemini` 返回用量、费用、健康度、在途请求、调度与限制状态，新增 `/health`、`/stats`、`POST /schedulable`、`PATCH /prefs`、`POST /recover`、`PATCH /owner` 接口；前端补齐 Gemini 主题样式、`CRAGAnti` 标识、`VmTable` / `VmRowDetail` / `VmBlade` / `VmUnit` / `FleetPulse` / `VmStatsDialog` / `VmActionMenu` 及详情弹窗内联调度与基础配置表单（#1806）。
- **订阅页主兑换框自动识别 CRAGGemini `CRAGR1` 兑换码**：`web/src/features/billing/crag-shop.tsx` 在 `/crag-subscription` 主输入框提交 `CRAGR1.<43>` 时，优先尝试 Claude CRAG 兑换；仅在 Claude 返回 `redeem_unavailable` 或 `crag_subscription_host_package_unready`（未消耗任何额度）时自动回落至 `/api/panel/gemini/crag-subscription/redeem`，成功即激活 CRAGGemini 宿主订阅并刷新 Gemini 环境库存，明确冲突/载荷错误准确透出，双侧账本保持完全隔离（#1807）。
- 部署说明：本次改动涉及控制面（`src/`）与前端（`web/src/`）；`deploy/payload.json` 载荷钉选（CRAG `3.1.18`、CRAGGemini `0.4.9`、最新 `kin-worker`）、`scripts/gemini-host.py`、数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启 `vm2api-gemini` 或既有 Claude/Codex 槽位。

## 1.4.211 — 2026-11-25 · 载荷全线对齐最新构建（CRAG 3.1.18 与最新 `kin-worker`）

- **CRAG 签名载荷升级至 `3.1.18`**：`deploy/payload.json` 的 `crag_release` 升级至 `payload-2026.11.25-crag-3.1.18`（对应 `dofastted/crag@v3.1.18`），整合 PR `#24`（中断工具续接 30 秒冷却防抖、最多 2 次有界冷恢复与 409 结构化诊断元数据，配套 `vm2api` `#1705`）与 PR `#25`（3.1.17 非流式/合成 SSE `safeguard_results` 透传），沿用既有生产信任锚（`9dbb4bc2…` / `835451e2…`）与官方 Claude Code `2.1.321`；同步更新 `src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES`。
- **重编并钉选最新 Linux amd64 `kin-worker`**：`deploy/payload.json` 的 `release` 升级至 `payload-2026.11.25-worker-oauth-guard`，`bin/kin-worker` 更新为最新 `worker/` 源码编译产物（包含 `90b8c1210` 代理回退、`fbb7cc8a0` `--attempt-guard` 节点侧刷新防重放日志、`f51d809b0` `guard-probe` 自愈探针与 `730414a57` 凭证去 `email`）；其余槽位与辅助载荷（`cli-node 2.1.321`、`kin-oauth-auth` Chrome 133 TLS、`kin-kernel`、`kin-egress`、`kin-codex-kernel`、`kin-computer`、`kin-slot-gate` 与 `CRAGGemini 0.4.9`）均为最新指向。
- 部署说明：本版仅更新 `deploy/payload.json`、`src/lib/admin/kernel-catalog.mjs` 与版本号（`VERSION` / `CHANGELOG.md`）；前端、数据库迁移与 `scripts/gemini-host.py` 未变。`bin/kin-worker` 字节变更，既有槽位需按维护窗口同步/重启后启用新版 `guard-probe` 与刷新防重放日志；CRAG `3.1.18` 经面板内核页或 `install.sh` 升级生效；`CRAGGemini 0.4.9`、`cli-node`、`kin-kernel` 与 `kin-oauth-auth` 字节未变。

## 1.4.210 — 2026-11-25 · Codex 借槽稳定出站会话；Gemini 诊断校验实际配置 egress 与保留核验链接；面板详情按需展示 Claude 官方侧额度差异

- **Codex 借用非 home 槽时在当前绑定代次内稳定 `outbound_session_id`**：修复 home 槽仍在池中且并发满、请求借用其他槽位时，因 `attemptStartedAt` 参与 `epoch` 导致每次借用都重铸 `outbound_session_id` / `prompt_cache_key` 并打散 prompt cache 的问题；`handleCodexProtocol` 仅在 live home 存在且选中非 home 槽时按 `(sessionKey, homeVm, homeSession, generation, borrowerVm)` 派生稳定材料，保持不迁移 home、跨借用槽隔离、迁移换代自动刷新以及 `passthrough` 行为不变（#1787，修 #1771）。
- **Gemini 维护诊断校验服务单元实际配置的 `--egress` 可执行文件**：修复 `scripts/gemini-maintenance.py` 的 `Maintenance.inspect()` 硬编码检查 `runtime/bin/kin-egress`，导致全新 `install.sh install` 部署后因单位配置为 `INSTALL_DIR/bin/kin-egress` 而必报 `gemini_maintenance_egress_invalid`（以及残留旧 `runtime` 副本掩盖已损坏配置路径）的问题；改为读取受管 unit 的规范化 `--egress` 路径并沿用原有 root 属主、不可写、哈希钉选与可执行校验（#1795，关联 #1770）。
- **已订阅 Gemini 账号保留安全 Google 核验链接并避免误告警**：`scripts/gemini_host_account.py` 在 `paidTier` / `currentTier` 非空时不改变原有非阻断 `parse_ineligibility` 语义，独立提取安全的 `VALIDATION_REQUIRED` 官方验证链接至 `account.validation_url`；`scripts/gemini-host.py` 在账号已通过真实推理验证（`inference_proven`）后的刷新中同步清除替代套餐的残留 `validation_url`（不误清 `location_unsupported` 等阻断）；前端将纯参考链接标记为 `advisory`，在机架/列表页不覆盖正常状态或挂黄标，在账号页与试聊页以中性样式提供验证入口（#1794，回应 #1766）。
- **面板详情按需展示 Claude 官方侧与保守合并两套额度存储**：`src/lib/admin/panel-api.mjs` 在账号与 VM 投影中增加白名单只读字段 `quota_observations`（不改调度准入、保守合并规则或触发额外上游请求，槽位换绑时隔离旧账号快照）；前端仅在详情面板、行展开详情与统计弹窗中当官方侧存储与当前展示值存在差异或官方窗口陈旧时渲染折叠对比，不影响机架主卡三行基线对齐，并明确标注官方侧为可变存储状态（#1792，回应 #1776）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）与 Gemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_account.py`、`scripts/gemini-maintenance.py`）；`deploy/payload.json` 载荷钉选（CRAG `3.1.17`、CRAGGemini `0.4.9`）、数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机如需生效 `pinned_egress` 诊断与核验链接修复，需执行 `install.sh prepare-gemini` 同步宿主脚本。

## 1.4.209 — 2026-11-25 · CRAGGemini 多 CLI 提示词统一归一化；上游 400/403 纳入单元熔断；托管密钥直从面板限额；空 effort 默认回落与巡检对齐

- **CRAGGemini 多 CLI 提示词统一归一化管线**：新增 `src/lib/gemini/prompt-normalizer.mjs` 作为唯一事实来源，覆盖 15+ 主流编码 CLI（Claude Code、Codex CLI、OpenCode、Gemini CLI、Cursor、Cline、Roo Code、Kilo Code、Windsurf/Cascade、Aider、GitHub Copilot、Continue、Amp、Factory Droid、Hermes、OpenClaw、Oh-My-Pi）经四协议进入 CRAGGemini 通道的提示词清洗与去冲突；跨供应商计费行剥离与语义归一化统一保护 Markdown 代码围栏（`` ``` `` / `~~~`），范围扩展至 `contents` 内嵌系统封装与 `tools[].functionDeclarations[].description`，并在 `official_full` 模式采用成对标签匹配消除 `agy 1.5.9` 宿主标签冲突（不误伤 TypeScript 泛型）；`routes.mjs` 缺省执行归一化并上报脱敏 `hop_meta.prompt_normalization` 遥测，新增 `routing.compatibility.craggemini_prompt_normalization`（`auto` | `strict` | `off`）及 `panel-api.mjs` 校验，直连 Gemini API 密钥通道与普通用户文本保持原样（#1793）。
- **上游 400 与 403 失败纳入单元熔断计数**：Claude VM（`upstream-error-policy.mjs`、`failover-runner.mjs`）将上游 400（`invalid_request`、`credential_refresh_failed`、`organization_disabled` 及修复后仍 400）与上游 403（`permission_denied`、`proxy_or_edge_forbidden`、`fable_plan_denied`、`organization_disabled`）计入 `UnitCircuit` 连续失败次数（`invalid_request` 仍维持不切号直接返回 400，本地校验/能力拒绝、`license_*`、内容安全/AUP 与首次可修复 400 不计入）；Gemini 调度器（`scheduler.mjs`）将 `gemini_invalid_request`（400）及 `gemini_location_unsupported`、`gemini_account_verification_required`、`gemini_account_ineligible`（403）移出 `NON_CIRCUIT_FAILURES` 计入单账号熔断（半开探针命中时重开熔断）；同步面板熔断文案与 `docs/gemini-host.md` 为 `400/403/5xx`（#1796）。
- **托管密钥按面板并发/RPM 限额执行，不再被内置 60 网关令牌桶误拦**：`src/server.mjs` 的 `requireAuth()` 在托管密钥通过 `apiKeyStore.canAccept()` 后不再额外套用默认 `KIN_RATE_CAP=60` 网关令牌桶，避免面板配置无限制或高于 60 的并发/RPM 被静默截断；主环境密钥仅在显式配置 `KIN_RATE_CAP` 时启用令牌桶限流，同步更新 `config.mjs`、`security.mjs` 与 `docs/API.md`（#1790）。
- **空 `effort` 按省略处理并统一回落模型默认强度**：跨 Anthropic Messages、OpenAI Chat/Responses、Codex、Gemini、CRAG 白名单/打印提示词、API 渠道、协议 beta、分类器校验与请求日志，将空串、纯空白与 `null` 的 `effort` 统一视作省略；在边界剥离空的 `output_config.effort` 与 `crag_options.effort`，统一由 `resolveModelDefaultEffort` 按「面板 `default_effort` → 模型目录默认 → `high`」回落（`off` 仅剥离不注入）（#1791）。
- **文本与语义对齐巡检修复（run 3）**：SQLite → PostgreSQL 迁移脚本与 mock 种子库补齐 `gemini_environment_owners` 表；PostgreSQL 仪表盘聚合器改为在蓝绿激活阶段（`runAtActivation('background')`）启动并于 `onLeaderStop` 停止（清理 `kickoff` 定时器）；Responses WebSocket 握手与错误帧保留 `Retry-After` 头与 `error.details` 元数据；前端密钥管理弹窗保留 `category: 'all'` 与 `permission_tier: 'tenant'` 语义不再误降级或误拦保存；系统提示词页接入 `craggemini_system_prompt` 超长 `SaveBar` 拦截与分标签真实保存 Toast，后端复用 `CRAGGEMINI_PERSONA_PRESETS` / `CRAGGEMINI_SYSTEM_PROMPT_MAX` / `KEY_CATEGORIES` 常量；修正 Gemini 禁用态文案（`403 gemini_disabled`）、粘性 TTL 零值语义（不保留）、旧菜单名「设置 → Gemini 维护」与多处文档，并清理零引用的旧 `api-endpoints` 组件及 `withPgTransaction` / `publicModelId` 死代码（#1781）。
- 部署说明：本次改动涉及控制面（`src/`）、前端（`web/src/`）、迁移/校验脚本（`scripts/migrate-sqlite-to-pg.mjs`、`scripts/seed-mock-sqlite.mjs`、`scripts/verify-craggemini-sessions.mjs`）及 `deploy/install.sh` / 文档；`deploy/payload.json` 载荷钉选（CRAG `3.1.17`、CRAGGemini `0.4.9`）、`scripts/gemini-host.py` / `gemini-maintenance.py`、数据库迁移结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启 `vm2api-gemini` 或既有 Claude/Codex 槽位。

## 1.4.208 — 2026-11-25 · 修复 Claude Code 系统提示词中双用途安全工具括注触发 Google 上游 429 误判

- **修复 CRAGGemini 出站 `systemInstruction` 另一处 Claude Code 指纹触发 429**：对失败的真实 `claude-cli` 43KB 系统提示词逐段与逐句二分实测确认，除 `You are Claude Code` 横幅外，Google Antigravity 上游还会对 Claude Code 内置安全提示中的固定句式 `Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context` 直接返回 `429 RESOURCE_EXHAUSTED`（其余 80 个系统段落、37KB 对话内容与全部工具声明均返回 `200 OK`）。`src/lib/gemini/system-prompt.mjs` 在 `sanitizeCragGeminiSystemText()` 中将该括注归一化为 `Dual-use security tools require clear authorization context`，完整保留安全约束语义并消除 `claude-cli` 误触 429。
- 部署说明：本次改动仅涉及控制面 `src/lib/gemini/system-prompt.mjs` 与单测；前端、`scripts/gemini-host.py`、CRAG/CRAGGemini 载荷钉选、数据库结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启 `vm2api-gemini` 或既有 Claude/Codex 槽位。

## 1.4.207 — 2026-11-25 · 修复 CRAGGemini 入站第三方 CLI 系统身份横幅触发 Google 上游 429 误判

- **修复 CRAGGemini 出站 `systemInstruction` 第三方 CLI 身份横幅触发 429**：实测确认 Google Antigravity 上游对 `systemInstruction` 中大小写不敏感的 `You are Claude Code` / `You are OpenCode` 直接返回 `429 RESOURCE_EXHAUSTED`（即使账号配额 95–100% 且切号重试全部账号均失败）。`src/lib/gemini/system-prompt.mjs` 在 `applyCragGeminiPromptPolicy()` 中对 CRAGGemini 出站 `systemInstruction` 自动将冲突的第三方 CLI 身份声明归一化为 `You are a coding assistant`，保留其余全部指令不变，消除 `claude-cli` / OpenCode 请求误触 429。
- 部署说明：本次改动仅涉及控制面 `src/lib/gemini/system-prompt.mjs` 与单测；前端、CRAG/CRAGGemini 载荷钉选、数据库结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位。

## 1.4.206 — 2026-11-25 · 修复 Gemini 429 跨账号切号与冷却隔离；`apply-policy` 热同步空闲回收与预热槽位

- **修复 Gemini 429（`RESOURCE_EXHAUSTED`）切号与冷却缺陷**：
  - `src/lib/gemini/scheduler.mjs` 与 `src/lib/gemini/routes.mjs` 修复首字节/内容输出前的 `start` / `meta` SSE 帧误置 `emittedOutput` 阻断跨账号切换的问题，仅在下游实际写出响应头或收到内容事件时才禁止切号；
  - `all_cooled_probe` 严格保留按最早冷却过期时间排序的探测顺序，避免被 `poolScheduler.reserveExternalCandidates()` / 字母序覆写并锁死在同一账号序列；同时在每次尝试开始时更新 `lastUsed`，确保失败场景下均衡轮转生效；
  - 被动 429 冷却收口至单模型维度（`modelCooldowns`），避免单个模型（如 `gemini-4-neon-xhigh`）限流误伤同账号下其它健康模型，同时保留主动 0% 配额组冷却；
  - `known(error)` 保留 `upstreamStatus`、`retryAfterMs`、`retryAfter`、`timing`、`usage`、`details`，并解析上游 429 响应的 `retry_after_ms` / `Retry-After` 指导冷却时长。
- **修复 `scripts/gemini-host.py` 策略热同步**：`NativeSession.apply_policy()` 与 `CragDaemonShard.apply_policy()` 在 `PUT /internal/v1/policy` 成功后同步调用 `POST /internal/v1/accounts/<id>/scale` 推送 `idle_ttl_secs` 与 `min_warm_slots`（`concurrency-set` 与 `sync_account` 同步携带 `min_warm_slots`），修改 `session_idle_ttl_secs` 等池参数立即对运行中账号生效，无需重启 `vm2api-gemini`。
- 部署说明：本次改动覆盖控制面 `src/lib/gemini/scheduler.mjs`、`src/lib/gemini/routes.mjs` 及 Gemini 宿主机脚本 `scripts/gemini-host.py`；前端、CRAG/CRAGGemini 载荷钉选、数据库结构与 `bin/` / `share/wrap-cli` 均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；需同步 `scripts/gemini-host.py` 到宿主机并重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance`，再灰度/覆盖发布控制面 `v1.4.206`。

## 1.4.205 — 2026-11-25 · CRAGGemini 0.4.9 MCP 桥内部暴露名称收口为 `crag`（`mcp_crag_*`）

- **CRAGGemini 0.4.9 MCP 桥命名收口**：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.25-gemini-0.4.9`。MCP 桥服务名由 `craggemini` 统一收口为 `crag`，`agy` 内部工具暴露前缀统一为 `mcp_crag_<tool>`（不再携带详细 `gemini` 后缀）；写入 `mcp_config.json` 时自动清理旧版 `craggemini` 条目避免重复挂载，同时保留对历史前缀的兼容剥离。
- 部署说明：仅更新 `deploy/payload.json` 中 `geminiDefaultLinuxAmd64` 载荷钉选（`0.4.8 → 0.4.9`）与版本号，控制面代码、前端、CRAG 内核钉选（`3.1.17`）、数据库结构及 `bin/` / `share/wrap-cli` 字节均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机同步 `0.4.9` 载荷后重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance`。

## 1.4.204 — 2026-11-25 · CRAGGemini 0.4.8 Pool 模式每槽位 MCP 工具桥接；`control.sock` 并发队列扩容与 `IncompleteRead` 收口

- **CRAGGemini 0.4.8 修复客户端工具 MCP 桥接（消除 `502 gemini_tool_call_required`）**：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 升级至 `payload-2026.11.25-gemini-0.4.8`。`craggemini` 加密引导程序通过共享同步模块 `mcp_stdio` 直接短路执行 `--internal-mcp`（消除对 `mcp-bridge.json` 误走 `vm_id="standalone"` 授权校验导致的 `license_binding_mismatch` 与重复 memfd 解密）；Pool 模式启动 `AgySlot` 前自动并发安全地写入 `mcp-bridge.json` 与 `<agy_home>/.gemini/config/mcp_config.json`，并通过 `CRAGGEMINI_SLOT_ID → X-Craggemini-Slot-Id` 将 `/internal/mcp/*` 路由至对应槽位独立的 `McpCoordinator`；提交 prompt 前同步等待 `agy` 完成 `tools/list` 刷新（含空工具回合清理），并修复多会话并发下的 `ToolContinuation` 挂起工具匹配（#1775）。
- **CRAGGemini 宿主并发队列与流式异常收口（消除 10 并发突发 `503 gemini_host_unavailable`）**：`scripts/gemini-host.py` 将 `ThreadingUnixStreamServer.request_queue_size` 由 Python 默认 5 提升至 128，并将主 accept 循环中的 `host.cleanup()` 节流至 `>= 0.25s`，防止高并发突发溢出内核连接队列；`_stream_native_infer` 与 `scripts/gemini_host_native.py` 补全捕获 `http.client.HTTPException`（如 `IncompleteRead`）并统一收口为 `502 gemini_inference_failed`（#1775）。
- 部署说明：本版涉及 CRAGGemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）与 `deploy/payload.json` 中 `geminiDefaultLinuxAmd64` 载荷钉选（`0.4.7 → 0.4.8`）。控制面代码、前端、CRAG 内核钉选（`3.1.17`）、数据库结构及 `bin/` / `share/wrap-cli` 字节均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机需同步宿主脚本并更新 `0.4.8` 载荷后重启 `vm2api-gemini` 与 `vm2api-gemini-maintenance`。

## 1.4.203 — 2026-11-25 · CRAGGemini 0.4.7 故障转移与宿主网络加固；省略 `cache_control.ttl` 按路由配置补齐；托管 Key 超限响应统一；Claude 重置后预重置配额头对账与 Codex 自定义时长窗口

- **非透传请求省略 `cache_control.ttl` 按 Web 路由配置补齐**：修复未声明 `ttl` 的 `cache_control` 被误作隐式 `5m`、在 CRAG V3 / HTTP hop 级联降级及未热读磁盘 `routing.json` 的问题；官方透传继续保留调用方省略的 TTL，补齐 `politeEphemeral` 类型校验与 `workerEnvelope` 对 `crag_options.cache_ttl` 的回退读取（#1772）。
- **托管 API Key 超限响应统一为 `402`/`429` 并附限额元数据与 `Retry-After`**：USD 总额度与滚动消费窗口超限统一返回 `402`，请求数 / RPM / 并发保持 `429`，在 `error.details` 与 `/v1/me/quota` 的 `blocked_by` 补充 `limit_type`、`current`、`limit`、`remaining`、`reset_at`、`retry_after` 与 `Retry-After` 响应头，同时保留旧 `error.type` 兼容、修正双配额及下调 RPM 边界，并在 Gemini 路由保持 `publicError()` 基础设施脱敏边界（#1765）。
- **Claude 确认配额重置后对账预重置头与单飞缓存隔离**：在 `AccountQuota` 持久化按账号/窗口的 `reset_boundaries` 与 `applied_reset_ops`，屏蔽重置前在途请求/探测/晚到 429 的旧高利用率与旧冷却覆盖；修补 `FailoverRunner` 预重置 429 跳过冷却、`usageCache` `clear()` 失效在途 flight 并按真实上游请求打标时序、以及重置后有效 `0%` 探测同步清理预重置 `rate_limit_reset_at`（#1758）。
- **Codex 配额窗口按实际时长分类并忽略 0 分钟记录**：按正向 `window_minutes` 归类 `5h` / `24h` / `7d` 等自定义时长窗口、过滤 `<= 0` 分钟异常记录，同步更新调度排序、本地闸线、`oauth-credentials.mjs` `isQuotaParkReason()` 及前端机架/配额/弹窗视图，并保持无 `window_minutes` 历史快照兼容（#1764）。
- **CRAGGemini 0.4.7 载荷升级、首字节前 502/504 故障转移与可观测性**：`deploy/payload.json` 钉选 `payload-2026.11.24-gemini-0.4.7`，补齐首字节前 502/504 跨账号切换、被动冷却账号回退与请求尝试记录（#1763）；修复 `scripts/fetch-default-gemini.py` 校验远程 manifest 时错误要求 `manifest.json` 自哈希导致远程拉取失败的问题（#1767）。
- **CRAGGemini 宿主网络中继与早期退出快失败**：`scripts/gemini-host-egress.sh` 与 `scripts/gemini-host.py` 改为宿主机 OUTPUT 中继转发 netns 出口流量并上报脱敏的认证失败阶段（中继句柄命名为 `egress_relay` 避免遮蔽 `Terminal.relay()`）（#1761）；`craggemini` 早期退出时以有界 stderr 排空与白名单分类（`invalid_config` / `license_error` / `bind_failed`）快速失败，零原始 stderr 泄露，并在 `read_exit_detail()` 中优先尊重注入的 `native_exit_reader`（#1760）。
- **CRAG v2 槽位工作目录迁至 guest tmpfs 避免 9p 写回卡死**：`docker/kin-kvm/guest/kin-crag-apparmor` 为 `kin-kernel.service` 安装受管 drop-in `45-vm2api-crag-work.conf`，启动前防符号链接跟随并以原子 `uid/gid` 选项将 guest tmpfs 挂载到 `/run/kin/work`（`mode=0700,size=256m,nosuid,nodev`），挂载失败自动退回原 9p 目录，离开 CRAG v2 时清理 drop-in，老 guest 镜像无需重建、下次 CRAG 启动即生效（#1741）。
- **蓝绿部署支持只加型 SQLite 迁移无停机放行**：新增 `deploy/bluegreen/migration-guard.mjs` 并接入 `bg-deploy.sh` 与 `docs/BLUEGREEN.md`，在确认新增 SQLite 迁移仅包含安全加表/加列/小表索引时保持零停机蓝绿切换；全路径闭失败校验已存在表、已有表 `CHECK`/`NOT NULL DEFAULT NULL`、缺失 DB 文件与升级引擎回退逻辑（#1762）。
- 部署说明：本版涉及控制面、前端、蓝绿部署脚本（`deploy/bluegreen/`）、CRAG guest 挂点脚本（`docker/kin-kvm/guest/kin-crag-apparmor`）、CRAGGemini 宿主脚本（`scripts/fetch-default-gemini.py`、`scripts/gemini-host-egress.sh`、`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）与 `deploy/payload.json` 中 `geminiDefaultLinuxAmd64` 载荷钉选（`0.4.6 → 0.4.7`）。CRAG 内核钉选（`3.1.17`）、数据库结构及 `bin/` / `share/wrap-cli` 字节均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位；Gemini 宿主机需执行 `install.sh prepare-gemini` 同步宿主脚本与 `0.4.7` 载荷。

## 1.4.202 — 2026-11-24 · 强制函数调用未兑现时明确失败；上游 modelVersion 如实透出；`service_tier` 能力边界显式化

- **`mode=ANY` / 必需 `tool_choice` 却无函数调用时明确失败**：此前上游以 `STOP` 结束且零 `functionCall` 时,网关仍按成功回复返回 `200`,依赖函数回调交付消息的客户端表现为「模型有输出但没发消息」。现把强制工具意图经 `restoreContext.toolChoice` 传到能观察响应的调度层,在未兑现时返回 `502 gemini_tool_call_required`（已登记进 `FAILURES` 并归入不熔断集合,不会被当作瞬时故障在账号间反复重试）；`AUTO` 的纯文本成功与真实函数调用均不受影响（#1750,修 #1732）。
- **上游报告的 `modelVersion` 如实透出并标记错配**：区分「请求的」`requested_model`、「派发的」`dispatched_model` 与「回来的」`response_model`,客户端收到的 `modelVersion` 取上游真实值而非静默替换,同时在 `usage_logs` 写入 `model_mismatch`。流式、非流式与尾块错配三种路径一致,无错配时 `model_mismatch = 0`（#1747,修 #1728）。
- **`service_tier` 的能力边界显式化**：传入 `service_tier: "standard_only"` 而所选 CRAG 内核未声明 `request_service_tier` 能力（以及所有 `cli-node` 路径）时,预检阶段直接返回 `400 unsupported_capability`（`error.param = "service_tier"`,`error.details.execution_path` 标明 `crag` 或 `claude_vm`,`retryable: false`,零上游执行）,**不再静默移除或改写为 `auto`**；内核声明该能力后原样透传（#1752,回应 #1520）。
- **日志新增 `failed_only` 过滤**：覆盖「非 2xx」、「`final_state` 非 `verified`」与「带错误码」三类,因此能捞出已提交响应头后才失败的 `200` 流式请求;既有 `exclude_status_200` 行为不变（#1753,修 #1213）。
- **文档**：补充自托管载荷、公钥与兑换渠道的说明（#1745）。
- 部署说明：本版仅涉及控制面与前端（`src/lib`、`web/src`、`docs/`）。`deploy/payload.json` 的载荷钉选（CRAG `3.1.17`、CRAGGemini `0.4.6`）、`scripts/`、`bin/`、`share/wrap-cli` 与数据库结构均未变,预期 `SLOT_SYNC=skip`,无需重启既有槽位,也无需执行 `install.sh prepare-gemini`。

## 1.4.201 — 2026-11-24 · 热修：CRAGGemini 恢复剥离 `safetySettings`；未验签载荷不再挡住内核页的升级

- **热修：`target: 'antigravity'` 恢复剥离 `safetySettings`,不再返回 400**（revert `#1735`）：常见 Gemini SDK 与 GUI 客户端（Cherry Studio、Vercel AI SDK `@ai-sdk/google` 等）会给**每个**请求自动附上 5 条 `BLOCK_NONE` 的默认 `safetySettings`。`#1735` 对非空 `safetySettings` 一律以 `400 gemini_unsupported_turn` 拒绝,使这些客户端在 CRAGGemini OAuth 账号上开箱即坏。现恢复 `#1718` / `#1733` 的行为:CRAGGemini 通道干净剥离该字段并保留入站调试捕获,Gemini API key 通道照旧原样转发给上游（#1754）。
- **未验签的已装载荷不再让每个发布都显示“不兼容”**：在维护守护进程之外安装的 CRAGGemini 载荷身边没有验签资产（无 `manifest.sig`、`gemini-ed25519.pub`、`gemini-release.json`）,`cached_payload()` 因此返回空,`payload_status()` 让 `version` / `cli_version` 保持 `None`,`can_update()` 的 `installed is not None` 失败关闭,于是 `compatible` 恒为 `false`——`1.4.200` 新增的内核页 CRAGGemini 安装/更新/回滚在这类宿主上无法执行,而它是唯一带备份与回滚的升级路径。现从已装 manifest 自报的 `software_version` 读出版本,**仅供“不往低版本降”的序关系比较**；`state` 继续是 `unverified`、`issue` 原样保留,目标载荷仍做完整验签才会替换任何东西。CRAG manifest 无 `cli_version` 字段,仅当其自身 `sha256` 映射记录的 `agy` 正是本发布钉住的那个时才按钉住的 CLI 排序,否则 CLI 保持未知而不假定（#1746）。
- 部署说明：本版仅涉及控制面与 CRAGGemini 维护守护进程脚本（`scripts/gemini-maintenance.py`）。`deploy/payload.json` 的载荷钉选（CRAG `3.1.17`、CRAGGemini `0.4.6`）、数据库结构与 `bin/` / `share/wrap-cli` 字节均未变,预期 `SLOT_SYNC=skip`,无需重启既有 Claude/Codex 槽位。`scripts/` 不在 `remote-apply.sh` 应用范围内:本条修复位于维护守护进程中,需在宿主机执行 `install.sh prepare-gemini` 更新维护代理后才会生效,随后方可在内核页对 CRAGGemini 执行远程版本升级。

## 1.4.200 — 2026-11-24 · 内核页新增 CRAGGemini 安装、远程版本更新与回滚

- **内核管理页（`/wrap`）追加 CRAGGemini 内核安装与更新**：在“可用内核”区块新增宿主机级 `CRAGGemini` 行，展示当前载荷状态、版本、订阅与环境计数，支持选择官方远程发布或锁定版本执行安装、更新、锁定版本一键升级与回滚，实时展示维护作业阶段与中文错误说明；共享维护常量、阶段/错误映射与版本比较工具收敛至 `web/src/features/settings/gemini-maintenance.ts`，与设置页复用单一真值源（#1748）。
- **后端发布列表与锁定版本透出**：`GET /api/panel/kernels/releases` 新增校验完整的官方 `payload-YYYY.MM.DD-gemini-X.Y.Z` 发布列表（`craggemini`），`GET /api/panel/kernels` 追加 `deploy/payload.json` 的 `gemini_pin`（保持既有 Claude VM `kernels: ['cli-node', 'crag']` 不变），`src/lib/gemini/maintenance.mjs` 按需透传宿主机维护代理的 `supports_remote_releases` 能力标记（#1748）。
- **宿主机远程载荷拉取与空闲预热池静默**：`scripts/fetch-default-gemini.py` 与 `scripts/gemini-maintenance.py` 支持拉取并校验官方远程 CRAGGemini 发布（严格锚定宿主机 root-owned `deploy/payload.json` 的 Ed25519 公钥指纹，限制可信 GitHub HTTPS 域名与下载大小上限，并复用已校验 `agy`）；`scripts/gemini-host.py` 新增仅限 `uid == 0` 的 `/maintenance-quiesce`，升级前先回收空闲常驻预热池（有活跃推理/终端/认证时返回 `busy` 不打断），避免空闲常驻池触发 `409 gemini_maintenance_busy`（#1748）。
- 部署说明：本版涉及控制面、前端与 CRAGGemini 宿主脚本（`scripts/fetch-default-gemini.py`、`scripts/gemini-host.py`、`scripts/gemini-maintenance.py`）；`deploy/payload.json` 载荷钉选（CRAG `3.1.17`、CRAGGemini `0.4.6`）、数据库结构与 `bin/` / `share/wrap-cli` 字节均未变，预期 `SLOT_SYNC=skip`，无需重启既有 Claude/Codex 槽位。`scripts/` 不在 `remote-apply.sh` 应用范围内：仅更新控制面时内核页会自动识别旧版维护代理并降级为本地随包版本安装，需在宿主机执行 `install.sh prepare-gemini` 更新维护代理与宿主脚本后，远程版本拉取与空闲预热池静默能力才会生效。

## 1.4.199 — 2026-11-24 · CRAG 内核 pin 确认为 3.1.17

- **CRAG 内核 pin 保持 `payload-2026.11.24-crag-3.1.17`**：`deploy/payload.json` 与 `v1.4.197` 逐字节一致。开发过程中曾短暂改钉 `payload-2026.11.19-crag-3.1.7`（未发布的 `1.4.198`），经确认 `3.1.17` 才是预期下发的内核，已还原。
- **撤回未发布的 `1.4.198` 中「`v1.4.197` 不要部署」的说明**：该说明不成立。`v1.4.197` 的 CRAG pin 与本版相同，内容无问题；`1.4.198` 未打 tag、未发布。
- 其余内容与 `v1.4.197` 一致，详见下方该版条目。
- 部署说明：CRAGGemini 载荷钉 `payload-2026.11.24-gemini-0.4.6`，两个数据库迁移（SQLite `068`、PostgreSQL `005`）对存量部署为无操作，`bin/` 字节未变（预期 `SLOT_SYNC=skip`）。`share/crag/kernels/` 与 `share/gemini/` 均**不在** `remote-apply.sh` 的应用范围内：CRAG 内核随 `install.sh` / 面板内核管理生效，CRAGGemini 载荷与宿主脚本需执行 `install.sh prepare-gemini`。

## 1.4.197 — 2026-11-24 · CRAGGemini 0.4.6 与 CRAG 3.1.17 载荷升级；集成 API 与多层密钥归属隔离；PG 一键安装加固

- **CRAGGemini 通道精简与账号会话隔离，载荷钉到 0.4.6**：`deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 由 `payload-2026.11.24-gemini-0.4.4` 升级到 `payload-2026.11.24-gemini-0.4.6`；精简 CRAGGemini 的 SHM 入站路径、隔离各账号会话，并新增 `scripts/verify-craggemini-sessions.mjs` 会话校验脚本（#1733）。
- **零信任协议白名单清洗与 CRAG 3.1.17**：`crag_release` 由 `payload-2026.11.23-crag-3.1.14` 升级到 `payload-2026.11.24-crag-3.1.17`，新增 `src/lib/protocol/crag-whitelist.mjs` 对出站协议做白名单清洗，并支持 2.1.330 的 Auto Mode（#1731）。
- **通用外部集成 API 与多层推理密钥权限隔离**：新增 `/api/integration/v1/*` 独立集成令牌体系（`sk-int-*`，仅落库 HMAC-SHA256 哈希），默认仅允许本机回环直连并按需放开 `allow_remote` + IP 白名单；推理密钥引入 `platform` / `tenant` / `resource` 三层权限与双向归属隔离，写侧跨归属域绑定返回 `403 scope_owner_mismatch`，运行时在 `ApiScheduler`、`api-protocol`、`handle-protocol`、`gemini/scheduler`、`gemini/routes` 与 `/v1/models`、`/v1beta/models` 统一过滤（#1730）。
- **PostgreSQL 一键安装加固与 SQLite 无缝迁移**：加固 PG 一键安装路径、依赖自动准备与由 SQLite 平滑迁移的流程（#1712）。
- **宿主不再向过旧载荷下发它拒绝的内核配置键**：`#1704` 起宿主会把九个调度 / SHM 键写进 `kernel.json`，但这些键只有 0.4.5 及以后的载荷接受，而当时钉住的仍是 0.4.4——于是 `v1.4.193`～`v1.4.196` 发布的宿主脚本会让自己钉住的载荷拒绝配置，worker 在桥接握手前退出并对外表现为 `gemini_native_bridge_timeout`。现按载荷版本下发：只有确实读出低于 0.4.5 的版本才不下发这些键，缺失或读不出版本时保持原行为，不静默降级；同时 `CragDaemonShard` 分片路径（`#1704` 新增、无旧形态）在过旧载荷上退回按账号的 `NativeSession`（#1734，修 #1729）。
- **CRAGGemini 无法应用的 `safetySettings` 改为明确报错**：`buildGeminiRequest` 的 antigravity 分支此前从不设置该字段，带值的安全策略被静默丢弃并按成功返回，调用方无从察觉。现以 `400 gemini_unsupported_turn` 拒绝并提示「省略该字段或改用 Gemini API key 环境」；空数组不要求任何配置，仍原样放行且不转发；直连 Gemini API 渠道照旧生效（#1735）。
- **请求日志的用量、缓存、思考强度、TPS 与调试捕获对齐**（#1727）；**Fable 额度错误与账号冷却解耦**：纯 Fable 额度等待不再误报 `529`，未知 429 不再扩大为账号硬冷却（#1722）。
- **修复 `dev` 上三条失败单测并加固 `Agy` / `NativeAgy` 清理路径**：`Agy.close()` 与 `NativeAgy` 的错误上报分支改用带默认值的属性读取，避免 `__init__` 中途失败时用 `AttributeError` 盖掉原始错误（#1736）。
- 部署说明：本版涉及控制面、**两个槽位载荷 pin**（CRAGGemini `0.4.4 → 0.4.6`、CRAG `3.1.14 → 3.1.17`）、宿主脚本（`scripts/gemini-host.py`、`scripts/docker-entrypoint.sh`、`scripts/panel-upgrade.sh`）与**两个数据库迁移**（SQLite `068_multi_tier_key_permissions.sql`、PostgreSQL `005_multi_tier_key_permissions.sql`）。两个迁移均为新增列 / 新增表：`api_endpoints.owner_user_id` 可空无默认，存量端点因此全部视为平台自建；`api_keys.permission_tier` 默认 `platform`，存量密钥落在该档后仍可访问平台自建资源，**对存量部署为无操作**。`bin/` 字节未变，预期 `SLOT_SYNC=skip`。`scripts/` 不在 `remote-apply.sh` 的应用范围内，宿主侧改动与 `0.4.6` 载荷需执行 `install.sh prepare-gemini` 才会生效（该步骤会重启 `vm2api-gemini.service`）；本版包含 #1734 的版本闸门后该步骤才是安全的——在此之前「新宿主脚本 + 0.4.4 载荷」会使 Gemini worker 无法启动。

## 1.4.196 — 2026-11-24 · 热修：CRAGGemini 性能配置改为初 / 中 / 高三档并移除 Web 底层协议术语

- **Web 设置页「Gemini」性能配置三档化与文案脱敏**：将原底层传输参数区块替换为「CRAGGemini 性能配置」**初 / 中 / 高**三档单选（均沿用后端既有 `gemini.shm` 配置链路，分别映射到 `2/8 MiB`、`4/16 MiB`（默认）、`16/64 MiB`，兼容既有历史数值回显），同步替换设置页副标题与守护进程实时状态卡中的底层协议与通道术语为「性能配置」「通道请求 / 校验异常」「通道入站 / 出站」。
- **受影响历史 Release 处置**：`v1.4.193`、`v1.4.194`、`v1.4.195` 三个控制面 Release 的 Web 页面包含旧版底层术语，已由本热修版 `v1.4.196` 替代并撤回上述三个 GitHub Release 条目。
- 部署说明：本版仅涉及 Web 前端（`web/src/features/settings/`），控制面 API、宿主脚本、`deploy/payload.json` 与 Claude/Codex 槽位内核字节均未变，预期 `SLOT_SYNC=skip`，无需重启既有槽位或重新执行 `prepare-gemini`。

## 1.4.195 — 2026-11-24 · CRAGGemini 请求字段剥离与调试日志捕获；独立 Go Chrome-TLS `kin-oauth-auth`

- **CRAGGemini 不受支持字段的剥离与调试体捕获**：`buildGeminiRequest` 在 `target: 'antigravity'` 下不再下发 CRAGGemini（`ALLOWED_BODY_KEYS`）与 Antigravity 拒绝的顶层 `safetySettings` / `cachedContent`，仅在直连 Gemini API 渠道且值非空时保留；宿主 `_extract_native_turn_body` 同步剥离 `safetySettings` / `cachedContent` / `conversationId` / `stream` 并把 `conversationId` 归一化为 `conversation_id`；公开处理器新增 `requestLog.tapResponse` 挂载与 debug 模式下的 `inbound_body` / `outbound_body`（含 `outbound_body_source` 区分 `craggemini` 与 `gemini_api`）捕获（#1718）。
- **`kin-oauth-auth` 改为独立 Go Chrome-TLS 构建**：`deploy/payload.json` 的槽位载荷钉住 `payload-2026.11.24-oauth-chrome-tls`，`bin/kin-oauth-auth` 由原先 47.4 MB 的打包产物替换为 11.6 MB 的独立 Go 二进制（#1717）。
- 部署说明：本版涉及控制面、宿主脚本（`scripts/gemini-host.py`）与 `bin/kin-oauth-auth`。**`kin-oauth-auth` 是 OAuth 换票组件且本次为整体构建链路替换**，`verify-live.py` 的门禁不覆盖真实换票，上线后请单独验证一次 OAuth 授权流程。Claude/Codex 槽位内核与 `wrap-cli` 字节未变，预期 `SLOT_SYNC=skip`；`scripts/` 不在 `remote-apply.sh` 的应用范围内，宿主侧的剥离逻辑需执行 `install.sh prepare-gemini` 才会生效（该步骤会重启 `vm2api-gemini.service`）。

## 1.4.194 — 2026-11-24 · CRAGGemini 请求净化与 Antigravity-Manager 对齐；空 `safetySettings` 不再误判为不支持

- **CRAGGemini 请求净化与 Antigravity-Manager 转换对齐**：修复客户端（Claude Code、OpenAI Chat/Responses、Gemini）向 `target: 'antigravity'` 发送 Unix 路径、斜杠前缀词、ANSI/控制字符、计费头或空占位轮次时返回的 `400 unsupported_turn`；`src/lib/protocol/gemini-convert.mjs` 现剥离 ANSI 转义与非法 `Cc` 控制字符（保留 `\n`/`\r`/`\t`）并归一化孤立代理项，对 `contents` 与 `functionResponse.response` 中空白前缀的 `/` 以 `U+200B` 转义（`systemInstruction` 与 `functionCall.args` 的字面路径保持原样），增强计费头剥离（代码块保护 + `cc_version=`/`cch=`）、过滤空与占位轮次、支持 Anthropic `role: 'system'`、跳过 `server_tool_use`/`web_search_tool_result`、补全空 `tool_result`；净化后的单轮请求可进入具备 `multi_turn` 的现代 CRAGGemini 槽位，旧版受限 `native_tui` 槽位保持 fail-closed（#1708）。
- **空 `safetySettings` / `cachedContent` 不再被判为需要 `generation_config`**：`classifyGeminiCapabilities` 原先对这两项用存在判定，而 `safetySettings: []` 解析后是空数组、`[] != null` 为真，于是一个**未配置任何内容**的空值会把 `plainText` 置空，使调度器对原生传输本可服务的纯文本请求返回 400 `gemini_unsupported_turn`；现改为与相邻 `generationConfig` 一致的非空判定。同时 `classifyGeminiCapabilities` 新增返回 `unsupportedFields`，调度器的 400 消息会点名具体字段（如 `unsupported in this request: safetySettings`），此前调用方只能自行二分 payload 才能定位（#1709，修复 #1703）。
- 部署说明：本版仅涉及控制面（`src/lib/protocol/gemini-convert.mjs`、`src/lib/gemini/scheduler.mjs`、`src/lib/gemini/system-prompt.mjs`、`src/lib/gemini/routes.mjs`），不含宿主脚本与载荷变更；`deploy/payload.json` 的 `0.4.4` 钉住沿用前版，Claude/Codex 槽位内核与 `wrap-cli` 字节未变，预期 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.193 — 2026-11-24 · Gemini 调度配置与分片 CRAGGemini 守护进程；部分续写 409 诊断字段透传

- **Gemini 调度配置页与 SSOT 路由模式**：设置 → 调度新增 `Gemini` 独立入口（`gemini-config`），提供调度策略、并发、分片守护进程、性能配置与故障熔断配置，原设置 → 运维 → `Gemini 维护` 及既有深链保持不变；新增 `src/lib/gemini/routing-config.mjs` 作为 Gemini 路由单一事实来源（`enabled`、5 个协议开关、`pool`、`sticky`、`failover`、`shm`），含严格校验、`routing.json` 持久化与 `PUT /api/panel/routing` 的实时 `apply-policy` 下发；调度器支持 `balanced` / `fill` / `round_robin` 策略、会话粘滞 TTL 绑定与可配置的账号切换上限和冷却；新增管理员专用 `GET /api/panel/gemini/daemon-status` 与 `POST /api/panel/gemini/daemon-action`（#1704）。
- **分片 CRAGGemini 守护进程与高性能通道控制**：`scripts/gemini-host.py` 新增 `CragDaemonShard`，单个 `craggemini` 进程可托管至多 `accounts_per_daemon`（默认 `50`）个 OAuth `agy` 账号，保持按账号的代理与目录隔离及独立数据通道（置 `1` 退化为严格按账号隔离）；新增 `runtime-policy.json` 持久化、`PUT /internal/v1/policy` 与 `POST /internal/v1/accounts/{id}/lifecycle` 实时下发，以及分片故障域隔离与自动回退 `NativeSession`（#1704）。
- **部分续写 409 透传安全诊断字段**：`partial_provider_output_nonretryable` 的 409 现按白名单透传 `prior_reason`、`interrupted_at`、`retry_after_sec`、`recovery_attempts`、`max_recoveries`、`recovery_exhausted`，未知字段与嵌套对象一律丢弃，`retryable: false` 保持不变以继续关闭 SDK 自动重试；其他 409 判定不变（#1705）。
- 部署说明：本版涉及控制面、前端与 CRAGGemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）。`deploy/payload.json` 的 `0.4.4` 载荷钉住与上一版一致，未再变更；Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。**分片守护进程与高性能通道能力位于宿主脚本内**，宿主侧需执行 `install.sh prepare-gemini` 才会生效（该步骤会重启 `vm2api-gemini.service`）；仅覆盖控制面时面板可见新配置页，但分片调度仍按既有 `NativeSession` 路径运行。

## 1.4.192 — 2026-11-24 · PostgreSQL 与多级缓存支持；CRAGGemini 系统提示词控制与 `0.4.4` 载荷；集群遥测与代理池重启宽限窗修复

- **PostgreSQL 数据库引擎与多级缓存支持**：扩展数据库层支持 PostgreSQL（兼容既有 SQLite 单文件与隔离单测），新增 `src/lib/db/pg/` 连接池管理、Advisory Lock 并发安全迁移（`001`–`004`）、SQL 方言兼容层与仪表盘预聚合器；新增 `src/lib/cache/` L1 LRU + Singleflight + 可选 L2 Redis 缓存与跨实例实时失效（Redis 异常自动 Fail-Open 降级 L1）；重构在线备份/恢复至独立 Worker（支持 `pg_dump` 与流式 `.pg.ndjson.gz` 防死锁批量恢复）；配套流式迁移工具 `scripts/migrate-sqlite-to-pg.mjs`、生产一键切流与 `--rollback` 脚本 `deploy/replace-db-to-pg.sh`（`deploy/install.sh` 升级时检测到已有 `data/kin.db` 自动保持 `VM2API_DB_DRIVER=sqlite` 防误切空库），以及 Web 数据库与缓存监控面板（#1699）。
- **CRAGGemini 系统提示词控制与 `0.4.4` 载荷钉住**：系统提示词页面新增 `CRAGGemini (Antigravity)` 标签页，支持 `official_full`（官方提示词）与 `zero`（0 提示词替换）两种模式及可选全局系统提示词（`compatibility.craggemini_persona_preset` / `craggemini_system_prompt`）；控制面与宿主（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）透传 `system_prompt_mode`（向下兼容旧版 worker）；`deploy/payload.json` 钉住签名载荷 `payload-2026.11.24-gemini-0.4.4`（`craggemini` 0.4.4 + `libagy_bridge.so`）（#1700）。
- **CRAGGemini 后台重认证检查锁并发与日志修复**：`_schedule_reauth_check_locked` 后台线程不再持全局 `host.lock` 执行网络 I/O，`refresh_account` 自身为忙碌判定与尾部状态变更（`env` 更新、`save()`、`stop_native_session`、`_schedule_warm_locked`）及 `pull_models` 写盘取锁，并在环境于探测期间被删除时跳过回写；将 `except BaseException: pass` 改为捕获 `Exception` 并向 `stderr` 输出脱敏错误日志，不吞 `KeyboardInterrupt` / `SystemExit`（#1695，修复 #1674）。
- **代理池 boot 探活宽限窗（按失败形状收窄）**：新增 `boot_grace_min`（默认 10 分钟，0 关闭），重启宽限窗内仅对超时类探活失败（`timeout`、`egress_timeout`、`egress_dns_timeout`、`egress_tls_timeout`）钳制 `consecutive_failures` 于 `max_failures - 1`，避免升级重启风暴瞬态超时连坐摘除整个号池；`connection_refused` 等明确拒绝保持原有 `dead` 与级联禁用判定（#1698，替代 #1640）。
- **集群 Docker CRAG 遥测修复与测试缝隙清理**：补齐指纹目录 `0755`/`0644` 权限归一化、`writeKernelConfig` 为集群 Docker CRAG 槽位输出 `dmi_dir: '/etc/kin-dmi'`、CRAG 重装保留原生遥测设置、上游 `reason`/`upstream_message` 透传以及旧集群容器缺失挂载时的维护态重建路径（复用 `slot-computer-files.mjs` 单一挂载来源）（#1636，修复 #1592）；移除 `fleet-update.mjs` 与 `slot-process-status.mjs` 中依赖测试替身判定的分支，确保每次 CRAG 重启前无条件写入内核配置并可观测验证（#1696）。
- 部署说明：本版涉及控制面（含 `Dockerfile` 新增 `postgresql-client` 及 `pg`/`ioredis` 依赖）、前端、CRAGGemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`）与 `geminiDefaultLinuxAmd64`（`0.4.4`）加密载荷；Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。存量 SQLite 宿主执行 `install.sh upgrade` 会自动保持 `VM2API_DB_DRIVER=sqlite`，待需要时再执行 `sudo bash deploy/replace-db-to-pg.sh` 平滑迁移。

## 1.4.191 — 2026-11-24 · Gemini 原生 `/v1beta` + `/v1` 端口与 Gemini API 多协议渠道；不合格原生会话快速失败；Gemini 槽位状态紧凑化

- Gemini 公开端口补齐：新增 `/v1/models/:model:(generateContent|streamGenerateContent)` 稳定路径与单模型查询 `GET /v1beta/models/:model`、`GET /v1/models/:model`；`/v1/models*` 允许 `?key=` 鉴权，CORS 放行 `x-goog-api-key`、`x-goog-api-client`；`category=api` 密钥访问 `/v1beta/models*` 与 `/v1/models/:model:*` 时分流至 API 渠道，不再误落本地 CRAGGemini host socket（#1690）。
- API 渠道新增 `gemini` 协议（默认 `https://generativelanguage.googleapis.com` + `x-goog-api-key`，兼容 `Bearer` / `x-api-key`）：拉取模型优先原生 `/v1beta/models`（支持 `nextPageToken`），遇反代 HTML/404/405 回退 `/v1/models`；探测优先 `/v1beta/models/:model:generateContent` 并拦截 HTML 200 误判；复用 `gemini-convert.mjs` 打通原生 Gemini、OpenAI Chat、OpenAI Responses 与 Anthropic Messages 四协议入站转发；面板 API 渠道页、端点编辑抽屉与密钥弹窗同步支持（#1690）。
- CRAGGemini 不合格原生会话快速失败：`open_worker_stream()` 在启动轮询与等待响应头期间监听 `EligibilityDiagnostic`，`VALIDATION_REQUIRED` / `UNSUPPORTED_REGION` 等不合格会话直接返回 HTTP 403 并取消在途 worker 回合，不再阻塞到 `first_byte_timeout_ms`（90s）；账号存在阻断性 `account.eligibility` 或锁存的 `native_diagnostic` 时跳过常驻预热并上报 `runtime_ready=false`，避免僵尸 `bwrap + craggemini + agy` 槽位；`refresh_account()` 在资格变化或清除时回收失效 `NativeSession` 并在合格后重新预热，完成 Google 验证后无需重启 `vm2api-gemini.service`；`gemini-host-resident.py` 接入原生测试驱动，确保在 CI 中实际执行（#1688）。
- 面板：CRAGGemini 槽位代理改用标准 `ProxyChip` 渲染（#1689）；Gemini 槽位状态在 VM 表格内压缩为单行（保持 38px 行高）、机架卡片固定两行，完整证据移至悬停提示；资格提示在资格判定早于最近一次成功宿主推理时不再显示过期黄色警告，且仅当两个时间戳都可解析时才隐藏，缺失 `checked_at` 的 `verification_required` 账号仍显示警告与验证链接（#1691、#1692）。
- 部署说明：本版涉及控制面、前端与 CRAGGemini 宿主脚本（`scripts/gemini-host.py`、`scripts/gemini_host_native.py`，部署于 `/usr/local/lib/vm2api-gemini/scripts/`）；`deploy/payload.json`、Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.190 — 2026-11-24 · 修复 CRAGGemini 兑换码授权中心默认指向 `/gemini`；thinking 块去重与流中断诊断增强

- 修复 CRAGGemini 宿主兑换码无法兑换并误报「无法连接 CRAGGemini 授权中心，请稍后重试。」的缺陷：`src/lib/gemini/subscription.mjs` 原默认 `DEFAULT_AUTHORITY` 误指向 Claude `crag-v2` 授权根 `https://www.vm2api.org` 而非 `https://www.vm2api.org/gemini`，导致未显式设置 `KIN_CRAG_GEMINI_AUTHORITY_URL` 的宿主收到 `409 issuer_mismatch`；同时 `AUTHORITY_ERRORS`、`routes.mjs`（`HOST_ERRORS`）与前端 `gemini-redeem-dialog.tsx` 遗漏登记 `issuer_mismatch`、`payload_key_unknown` 等终态错误码，将其静默折叠为 `502 gemini_subscription_authority_unavailable` 并残留 `sync-pending`。现默认指向 `https://www.vm2api.org/gemini`，并完整透传 `issuer_mismatch`、`payload_key_unknown`、`payload_key_conflict`、`renewal_unavailable`、`host_transfer_cooldown`、`request_conflict`、`invalid_request` 与 `not_found`（#1684）。
- 修复 Anthropic 协议层重复 `thinking` 块去重与实时交接（native handoff）在 `max_tokens` 或流中截断下的处理逻辑，并在 `onRetryableTruncation` 回调记录原始上游错误类型、错误码与消息，避免确定性截断与瞬态掉线在日志中难以区分（#1681）。
- 对齐 `test/e2e/api-keys.e2e.test.mjs` 的 Gemini 密钥隔离断言至非共享 OpenAI 路径 `/v1/completions`，与共享路径准入语义保持一致（#1685）。
- 部署说明：本版仅涉及控制面与前端（`deploy/payload.json`、槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位）。尚未升级至 `v1.4.190` 的存量 `v1.4.184`–`v1.4.189` 宿主机，也可临时配置环境变量 `KIN_CRAG_GEMINI_AUTHORITY_URL=https://www.vm2api.org/gemini` 并重启控制面立即恢复 CRAGGemini 兑换码使用。

## 1.4.189 — 2026-11-24 · Antigravity 模型分流（`ag-` 前缀）、配额组冷却故障转移与 Gemini 计费日志；默认载荷自动派生与审计对齐

- Antigravity 模型按厂商分流并追加 `ag-` 前缀，统一接入 `all` / `gemini` 密钥路由与前端分组展示：新增 `src/lib/gemini/model-catalog.mjs` 作为唯一真值源，配合 `scripts/gemini_host_account.py` 采集 `fetchAvailableModels` 的 `modelProvider` 写入 `account.model_catalog`；Google Gemini 模型保持 `gemini-*`，Anthropic / OpenAI 第三方衍生模型以 `ag-` 前缀对外暴露（如 `ag-claude-sonnet-4-6-high`、`ag-gpt-oss-120b-medium`），下发上游时自动剥离前缀、响应回显公开模型 ID；`all` 密钥仅对 `gemini-*` 与 `ag-*` 分流至 Antigravity（不劫持原生 `claude-*` / `gpt-*`），`anthropic` / `openai` 密钥保持严格隔离；面板详情与测试下拉框同步按 Google Gemini / Anthropic（`ag-` 前缀）/ OpenAI 第三方分组展示（#1678）。
- Gemini 调度器新增按配额组独立 429 冷却与首包前自动故障转移：`src/lib/gemini/scheduler.mjs` 维护 `(accountId, quotaGroup)`（`gemini` / `gemini-argon-wtu` / `3p`）、`(accountId, model)` 与账号级冷却表，并结合 `account.quotas` / `account.quota_groups` 主动跳过已耗尽或受限账号；`3p`（Claude 等）触发 429 时仅冷却该账号的 `3p` 池，不影响同账号 `gemini` 池调度；首包输出前遇到 429、`gemini_account_verification_required`、`gemini_location_unsupported`、`gemini_operation_busy`、`gemini_proxy_error` 等错误自动切换至下一健康账号（#1678）。
- Gemini 接入官方参考定价与逐回合请求日志计费：`src/lib/admin/builtin-rates.mjs` 与 `src/lib/admin/price-catalog.mjs` 新增 `google` 平台费率表与 `models.dev` 解析，并支持剥离 `ag-` 前缀及思考强度后缀（`-low/-medium/-high/-xhigh`）使 `ag-claude-*` / `ag-gpt-*` 自动复用官方费率；`createGeminiPublicHandler`、`src/server.mjs` 与 `handle-protocol.mjs` 贯通 `requestLog` 单次落库（无重复写入），控制面在接入日志后向面板上报 `billing_ready: true`（#1678）。
- Gemini 上游错误处置指引与测试默认值优化：补齐 `gemini_account_verification_required`、`gemini_location_unsupported`、`gemini_oauth_required`、`gemini_quota_exhausted`、`gemini_proxy_error` 等上游错误的处理建议与可一键打开/复制的 `https://accounts.google.com/` 验证链接 UI；测试对话默认提示词改为 `hello`、默认模型优先选择 `Gemini 4 neon`（#1676）；修复控制面遗漏注册 `gemini_authorization_unavailable` 导致授权启动失败被错误折叠为「未检测到可用的 Gemini 宿主机服务」的问题（#1675）。
- 修复 `scripts/fetch-default-gemini.py` 硬编码 `VERSION = "0.3.0"` 与 `deploy/payload.json` 载荷版本漂移导致 `prepare-gemini` 及维护代理 `stage_pinned()` 拒绝合法清单的缺陷：改为直接从 `deploy/payload.json` 读取并校验 release tag 后反推版本，不再维护重复常量（#1680，修复 #1677）。
- 审计对齐修复：控制面蓝绿交接时将 `warmGemini` 周期定时器改为注册到 `onLeaderStop` 而非等待 `server.close`；补齐 `batch_group` 路由配置持久化与面板透出；`vm-package` 补齐 Claude 家族会话上限字段导入导出；移除废弃的 `gemini-test-chat.tsx` 并对齐 Gemini 错误提示与运维入口文案（#1679）。
- 部署说明：本版涉及控制面、前端与 CRAGGemini 宿主脚本（`/usr/local/lib/vm2api-gemini/scripts/`）；`deploy/payload.json` 载荷钉选（`craggemini 0.4.3`）、Claude/Codex 槽位内核与 `wrap-cli` 字节均未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.188 — 2026-11-24 · CRAGGemini 0.4.3 原生多轮/视觉/联网与 OAuth 换票风控加固；蓝绿部署、内核槽位租约与批量组调度

- 升级锁定 `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 至 [`payload-2026.11.23-gemini-0.4.3`](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.23-gemini-0.4.3)（`craggemini 0.4.3`，Debian 12 构建，最高符号要求 `GLIBC_2.34`）：包含 `0.4.2` 的 `memfd` 守卫派生修复与池就绪度修正（#1663），并进一步将媒体临时目录迁入 `/work/.craggemini-media/<req>` 配合只读白名单打通图片识别（多模态 `inlineData` / `image_url`）、原生多轮会话记忆与内部 `search_web`/`read_file` 工具事件过滤，完整支持联网搜索与 4 协议透传（#1667）。
- CRAGGemini OAuth 换票与设备指纹真实化加固及凭证健康对齐：修复 `Login.finished()` 误以 `.config/antigravity` 在 T+0ms `SIGKILL` 正在初始化的 `agy` 的缺陷，改为等待完整稳定期（`3s–6s`）并先发 `SIGTERM` 优雅落盘；`Headless` 拉取模型继承已授权 profile 的 `installation_id` 与 `cache/default_project_id.txt`；每个环境按 ID 确定性派生独立 `bwrap --hostname ws-<8hex>`；`scripts/gemini_host_account.py` 升级至官方最新 `antigravity/hub/2.34.0` User-Agent、模型与配额探测切至 `daily-cloudcode-pa.googleapis.com`、解析并严格校验透出 Google `ineligibleTiers`（`eligibility` 与 `https://accounts.google.com/` `validation_url`）；新增 `_profile_credential_health` 脱敏凭证健康视图与未就绪会话指数退避，消除 `invalid_grant` 槽位每 32 秒空转重启（#1667）。
- 修复存量已授权 OAuth 环境停留在「尚未拉取模型，不能调度」与缺失套餐信息的问题：`scripts/gemini-host.py` 的 `warm` 流程为缺少模型或套餐的已授权 OAuth 环境自动调度后台 `_post_auth_provision`（带冷却限流）；`src/lib/gemini/routes.mjs` 的 `warmGeminiEnvironments` 在 `models_discovered !== true` 时不再提前跳过预热（#1663）。
- 蓝绿部署与控制面平滑交接：新增 `deploy/bluegreen/` 部署套件、`docs/BLUEGREEN.md` 与控制面 `handover` 切换链路，支持 standby 预热校验、重叠期负载统计、后台备份与订阅文件安全切换（#1601）。
- 调度池内核槽位租约与批量组调度：新增 `kernel-lease` 按 CRAG 内核实时容量准入请求（#1639）；新增 `batch-group` 为无会话 API 批量流量提供粘性弹性成员集调度（#1635）；修复 CRAG 测试夹具文件显式 `0644` 权限（#1668）。
- 部署说明：本版涉及控制面、CRAGGemini 宿主脚本（`/usr/local/lib/vm2api-gemini/scripts/`）与 `geminiDefaultLinuxAmd64`（`0.4.3`）加密载荷；Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.187 — 2026-11-24 · 热修：恢复宿主身份以存储值为准，并自动回收 1.4.186 误退役的身份

- 热修 1.4.186 导致在用宿主鉴权失败（`license_crag_host_usage_unverified` / HTTP 403，「暂时无法核对宿主机 CRAG 运行额度」）。1.4.186 将采样硬件视为唯一真值，存储的 `host_id` 一旦与采样值不符即被整套退役；对采样值已漂移的宿主，这相当于把已付费的身份换成授权端从未签发过的新身份，`status` 随即返回 404、拿不到任何权益，槽位准入全部失败。生产日志确认 4 台宿主落入此状态（新 `host_id` 在账本中不存在）。
- 恢复 `deviceIdentity()` 以存储身份为准、且不做值比较：宿主已针对该身份付费，重新生成的 machine-id、重建的容器或更换的网卡都不应使其变成陌生人。碰撞问题仍在零代价处解决——`candidateRaws` 依唯一性排序，**首次**安装改从 MAC 或 SMBIOS UUID 派生，不再落到云镜像共享的 `machine-id`；已相撞的宿主仍由显式 `rebuildDeviceIdentity({ reason })` 修复，而非让每台宿主的身份各自漂移。
- 受损宿主自愈：`deviceIdentity()` 在准入时回收 1.4.186 留下的 `*.legacy` 身份文件（`host_id`、`credential`、`device_uuid`、`entitlement.code`、`redeem.json` 等整套移回），无需任何运维操作。无条件回收是安全的，理由唯一——被换上的新身份在授权端没有记录，不可能完成过兑换，这正是故障本身的症状。显式重建改用 `.retired` 后缀并先清除 `.legacy`，以免有意的重建在下次准入时被自愈撤销。
- 保留 1.4.186 的两个 fallback 源：`dmi`（SMBIOS 每实例 UUID）排在 `machine-id` 之前，`cpu` 垫底且不唯一（同机型读数相同），仅用于让既无合格网卡也无 SMBIOS UUID 的宿主拿到身份而非直接被拒；`rebuildDeviceIdentity()` 复用同一条链，故不再因缺少合格网卡而拒绝重建。
- 部署说明：本版仅涉及控制面 `src/lib/vm/crag-subscription.mjs`，槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。受影响宿主在升级后的首次槽位准入时自动恢复。

## 1.4.186 — 2026-11-23 · 宿主身份改以采样设备为唯一真值，修复克隆镜像 host_id 相撞导致的永久 403

- 修复从同一云镜像克隆的宿主互撞 `host_id` 后、后注册者永久 403 的缺陷：云镜像普遍不重置 `/etc/machine-id`，由它派生的 `host_id` 在多台实例上相同，而 `deviceIdentity()` 原先原样返回已存储的 `host_id`，使相撞的值被钉在宿主自己的文件里、升级也不会自愈。现在采样到的设备是唯一真值，`credential()` 在存储值与派生值不符时整套退役旧身份——`host_id`、`credential`、`device_uuid`、`entitlement.code` 与 `redeem.json` 一并移为 `*.legacy`，避免新身份继承旧权益或半完成的兑换，且退役值不再参与任何鉴权（#1664）。
- 身份来源按唯一性重排为 `mac → dmi → machine-id/mount → cpu`：新增 `dmi`（SMBIOS 每实例 UUID）排在 `machine-id` 之前——后者正是相撞的来源，置于其后将永远不被取用；新增 `cpu` 兜底并在代码中明示其**不唯一**（同机型读数相同），仅用于让既无合格网卡、也无 SMBIOS UUID 的宿主拿到身份而非直接被拒。`rebuildDeviceIdentity()` 改为复用同一条链，顺带解除其原本「无合格网卡即无法重建」的限制；`readStoredUuid` / `backfillUuid` 移除，可读 UUID 与 `host_id` 同源计算、天然自洽（#1664）。
- 行为变更与迁移提示：宿主身份此后随采样来源变动，更换网卡或重建容器会使其成为新宿主，须用订单号迁移订阅（crag 的 claim-by-order）。这是本次有意接受的取舍，也是来源按唯一性而非稳定性排序的原因。放量前建议先扩大券的订单号登记覆盖面——订单号是该场景唯一的自助恢复通道，未登记的宿主只能人工逐台处理。
- 部署说明：本版仅涉及控制面 `src/lib/vm/crag-subscription.mjs`，槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.185 — 2026-11-23 · CRAGGemini 常驻内核池（0.4.1）与 OAuth 自动席位/模型初始化；池超时熔断分级保持

- CRAGGemini 推理内核与 `agy` 进程全面常驻化：宿主 `scripts/gemini-host.py` 将 `max_concurrency >= 1` 统一走 `pool_mode`（移除 `openvt` 单轮拉起/拆毁），移除 180 秒空闲杀进程、模型切换杀进程与单次健康探测失误即撕毁会话逻辑；新增引用计数 `SlotNetworkLease` 管理 `vm2agy<slot>` 与 `kin-egress` 生命周期，面板 `test-chat` 改为通过 `ResidentTestChatRun` 复用常驻 `NativeSession`，新增 `warm` RPC 与非阻塞后台自愈，以及控制面 `src/server.mjs` 启动 + 每 30 秒 `warmGeminiEnvironments` 巡检预热（#1658）。
- `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 升级锁定至 [`payload-2026.11.23-gemini-0.4.1`](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.23-gemini-0.4.1)（`craggemini 0.4.1`，支持常驻 `agy` 槽位池、`graceful_cancel_v1` 原地优雅取消、池模式实时热切模型与 Arena 蓝绿轮转，沿用既有 `crag-auth-gemini` 公钥信任锚 `f6e3ef3a50fd…`）。
- CRAGGemini 自动完成席位绑定、OAuth 模型/套餐初始化与 1 小时令牌自动续期：`src/lib/gemini/subscription.mjs` 与 `routes.mjs` / `scheduler.mjs` 自动为已授权 OAuth 环境绑定可用席位；`scripts/gemini_host_account.py` 统一使用 `User-Agent: antigravity/1.15.8 linux/amd64`、自动执行 `onboardUser` 与临期 OAuth token 刷新；`scripts/gemini-host.py` 在授权完成后自动拉取模型列表与账号套餐（#1656）。
- 调度池静默超时熔断改进：同一槽位 2 小时内重复触发连续 3 次首字节超时熔断时，不再被下一次健康探测立即清零，按 15/30/60 分钟阶梯保持隔离并在有效成功后重置记录（#1654）；`[vm-circuit]` 日志的 `trip N in 2h` 改为严格统计并裁剪 2 小时窗口内计数（#1657）。
- 部署说明：本版涉及控制面、CRAGGemini 宿主脚本（`/usr/local/lib/vm2api-gemini/scripts/`）与 `geminiDefaultLinuxAmd64`（`0.4.1`）加密载荷；Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有 `kin-*` 槽位。

## 1.4.184 — 2026-11-23 · CRAGGemini 兑换码与画布兑换预览，锁定加密 0.4.0 载荷；VM 并发/子代理限流与凭证脱敏

- CRAGGemini 补齐兑换码套餐、叠加明细与画布兑换预览：`src/lib/admin/crag-shop-supplier.mjs` 透传可选 `product` / `stackable` 套餐元数据；`src/lib/gemini/subscription.mjs` 支持带路径前缀的授权源 URL（如 `/gemini`）并透出叠加后的 `quota_grants` 明细；前端商城、画布预览页（`/crag-preview`）与兑换弹窗新增 `CRAGGemini 1个月兑换码 · 10 槽（¥100，¥10/槽，可叠加）` 套餐卡片与只读兑换码输入预览区（#1651）。
- `deploy/payload.json` 的 `geminiDefaultLinuxAmd64` 升级锁定至 [`payload-2026.11.23-gemini-0.4.0`](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.23-gemini-0.4.0)（`craggemini 0.4.0`，含多进程池、SHM Ring v2、`memfd` 通道、内置 MCP 桥接与原生工具能力），沿用既有 `crag-auth-gemini` 公钥信任锚（`f6e3ef3a50fd…`），不破坏存量主机绑定。
- 调度池支持按 VM 限制主会话数（`n`）与单会话子代理数（`m`），并在面板池策略与槽位席位流中同步展示（#1627）。
- VM Anthropic 凭证持久化与同步移除 `email` 字段，降低槽内元数据暴露（#1649）。
- 部署说明：本版仅涉及控制面、前端与 `geminiDefaultLinuxAmd64`（`0.4.0`）载荷，Claude/Codex 槽位内核与 `wrap-cli` 字节未变，`remote-apply.sh` 报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync` 或重启既有槽位。

## 1.4.183 — 2026-11-23 · CRAGGemini 系列：运行时信任根、宿主崩溃与多并发池绑定；自适应 thinking 预算不再越过 max_tokens

- CRAGGemini 的授权信任根不再自证。此前 `readCragGeminiPackageAuthority` 在没有独立锚点时会回落去读载荷目录自带的 `crag-license-public.pem`——等于让载荷为自己的密钥作证。现在无独立 PEM 或 64 位十六进制 SHA-256 pin 时直接 fail closed（`gemini_payload_invalid_signature`）；文件读取改用 `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` 并校验是常规文件与大小上界（`O_NONBLOCK` 让 FIFO 也能非阻塞打开，随后 `isFile()` 为假而被拒）；新增 `KIN_GEMINI_PUBLIC_KEY_FILE` 供运维轮换授权密钥而无需重新构建 vm2api，未配置时回落到 `deploy/payload.json` 里 git 跟踪的 SHA-256 pin（#1628）。
- **这条的部署前提不在代码里，值得单独记。** `deploy/payload.json` 原先不在 overlay 的打包清单内，而 `remote-apply.sh` 是逐条显式拷贝，所以线上那份冻结在初装时刻（实测 11-18），而 gemini 的 pin 是 1.4.180（11-23）才加进去的——那个键在线上根本不存在。于是 fail closed 会让每一次订阅读取都退化成 409 `gemini_subscription_package_unready`。pin 的值本来是对的（`deploy/payload.json` 与线上实装 PEM 的 sha256 逐字相同，均为 `f6e3ef3a50fd…`），坏的只是投递，所以修法落在部署侧：overlay 带上 `deploy/payload.json`，apply 时安装并备份，rollback 时恢复。**这个修法在 gitignore 的本地 skill 脚本里、不随仓库留痕**，换机器或重建 skill 目录会丢，表现为 CRAGGemini 订阅静默 409；要让它不可丢需把「overlay 必须发布 `deploy/payload.json`」写进 `docs/DEPLOY.md`，本版未做（#1628）。
- CRAGGemini 宿主的 `/infer` 不再因未捕获异常崩掉 socket handler。`native_module()` / `invocation_module()` 每次调用都 `spec.loader.exec_module()`，于是每次都产生**新的模块对象**，`except native_module().NativeFailure` 与 `NativeSession.open_stream()` 内部抛出的实例所属的类不是同一个类对象，捕获永远不匹配——异常穿出去导致响应被丢（503 `gemini_host_unavailable`）且跳过 `EligibilityDiagnostic` 轮询。改为按文件身份 `(dev, ino, size, ctime_ns, mtime_ns)` 缓存受信模块，且 `check_root_owned()` 仍在缓存检查**之前**执行（缓存命中时照样重验 root 属主，没有把信任校验一起缓存掉），并在 `_stream_native_infer()` 里先捕获模块引用再 `except`（#1637）。
- Google 账号的验证与不合格诊断打通到面板。原先 `EligibilityDiagnostic` 只匹配地域性不合格，丢掉 `server_oauth.go` 的 `Account ineligible: … Verify your account to continue.`，运维只看到笼统的 `gemini_inference_failed`；现在新增 `gemini_account_verification_required` 与 `gemini_account_ineligible` 的有界分类，贯穿宿主脚本、`gemini/routes.mjs`、`gemini/scheduler.mjs`（HTTP 403、不计入熔断）与前端状态投影（#1637）。
- 支持 Google 原生 Gemini API key 凭据：`x-goog-api-key` 头与 `/v1beta/models*?key=` 查询串。`?key=` 的提取严格限定在 `/v1beta/models` 路径（取 `?` 前的 pathname 后要求精确等于或以 `/v1beta/models/` 开头），两条路都拒绝 `kin-panel-` 令牌，并在 `security.mjs` / `request-log.mjs` 补了头与查询串脱敏（#1637）。
- 请求日志的 `path` 兜底剥掉查询串。`start()` 里取值是 `pathName || req.url || ''`，而 `_appendJsonl` 会把 summary 直接 `JSON.stringify` 写进 `data/request-logs/*.jsonl`，`redactSecrets` 在本仓库只作用于 body 与 error message、没有一处作用于 URL 字段。这条兜底当前不可达（三个调用点都传 `pathName`，它来自 `server.mjs` 的 `const p = url.pathname`，不含查询串），**但上一条让它变得有害**：将来任何新调用点漏传 `pathName`，带真 key 的原始 URL 就会原样落盘。剥整个查询串而不是脱敏 `key=` 单个参数名，对将来其他查询串凭据同样成立且热路径零正则开销（#1642）。
- CRAGGemini 接入多并发池绑定、代理校准与可复制授权链接（#1645）。
- `--crag-host-dir` 的默认路径对齐 `KIN_DATA_DIR`：服务模板与维护脚本原先硬编码 `@INSTALL_DIR@/src/data/crag-gemini-subscription/public`，而 Docker 与原生部署按 `KIN_DATA_DIR` 把宿主权益存在 `@INSTALL_DIR@/data/...`（#1637）。
- 自适应 thinking 回退时生成的预算不再越过 `max_tokens`。`on_adaptive: 'convert_to_enabled'` 的模型（如 `claude-haiku-4-5`）在调用方未给 `budget_tokens` 时，上游拒掉 adaptive 后的修复会注入静态 `thinking_fallback_budget`（4096）而无视 `max_tokens`，于是 `max_tokens <= 4096` 的重试必然 400 `thinking.budget_tokens must be less than max_tokens`。现在平台生成的预算被钳到 `min(fallback, max(1024, floor(max_tokens/2)))`，在 `max_tokens > 1024` 的全区间恒满足 `1024 <= budget < max_tokens`；`max_tokens <= 1024` 时没有任何合法预算存在，改为直接返回结构化 400 `thinking_incompatible` 而不是伪造一个非法值，并且不再发出注定失败的第二跳、不冷却账号。显式的调用方 `budget_tokens` 与首跳 `cli-hop` 透传不受影响（#1631）。
- 注意 `1025..2047` 这一段：`floor(max_tokens/2)` 落在 1024 以下被钳到 1024，所以输出余量最少只有 1 个 token。合法性没问题，但 PR 描述里「with output headroom」这半句在这一段不成立——1024 是 API 的 thinking 下限，这一段里任何合法预算都只能是 1024，能服务优于直接拒（#1631）。
- CRAG 的拉取与安装按**槽位运行时架构**判定，不再用宿主的 `process.arch`，混合架构机器上不会再拉错架构的内核（#1634）。
- 超大入站图片在抵达上游之前被拦下（#1643）。
- 审计对齐一批：桌面保活、混合架构 CRAG 更新、Codex 刷新冷却与遥测文档（#1641）。
- 部署说明：本版仅涉及控制面、前端与宿主脚本，`deploy/payload.json` 的内容、`bin/`、`share/wrap-cli` 与 `worker/` 自 `v1.4.182` 起字节未变，`remote-apply.sh` 会报 `SLOT_SYNC=skip`，无需执行 `wrap-cli/sync`，也无需重启槽位。本版新增一项：overlay 现在会把 `deploy/payload.json` 安装到 `/opt/vm2api/deploy/payload.json`（并备份到 `$BAK/deploy/`），这是上面 CRAGGemini 信任根生效的前提。

## 1.4.182 — 2026-11-23 · claude→responses 不再丢工具循环，槽位桌面 Mac 键盘与剪贴板直通，账号/桌面页签状态保活

- claude→responses 转换不再丢掉多轮工具循环。旧实现只读 `message.content` 的字符串形态，`tool_calls` 一次都没被引用，`role=tool` 的消息又落进 `role = 'user'` 分支把 `tool_call_id` 一并丢掉，于是上游模型永远看不到工具输出、反复重发同一个调用，形成烧上游配额的死循环。改为复用 `chatMessageToItems`：assistant 的 `tool_calls` 变成 `function_call` 项，`role=tool` 变成 `function_call_output` 项。`call_id` 链路两端已逐一核对——`tool_use.id → toolCalls[].id → function_call.call_id` 与 `tool_result.tool_use_id → tool_call_id → function_call_output.call_id` 对得上，不会落到 `call_unknown` 兜底，循环因此能真正闭合（#1626）。
- 复用带来两处行为差异，都是改善而非回归：空内容消息现在被丢弃（旧实现会产出一条 `text: ''` 的空 item），只有 `tool_calls` 的 assistant 轮次不再附带空的 `output_text` 消息。system 的特殊映射（`role: 'developer'` + `input_text`）在新路径上保持不变。另外 `chatMessageToItems` 从内部函数变成导出，消费方从 1 个变成 2 个（`chatToCodexResponses` 与 `claudeToOpenAIResponsesRequest`），文档注释已标注这一点，避免后续为 Codex 调整 `call_id` 兜底或空内容丢弃时意外改动 anthropic→responses 这条路（#1626、#1630）。
- 槽位桌面补齐 Mac 键盘与剪贴板直通。Cmd 键映射、复制粘贴双向同步，粘贴改用内容比较而非时间窗去重，连按两次不再出现注入错位。中文等非 Latin-1 字符原先会被截成 `?`，现在经 `hasNonLatin1` 判定后走 keysym 逐字注入；超长文本降级到剪贴板通道并给出提示（#1621）。
- **粘贴仍有一个窄交错边界，是已知且作者明确接受的。** 触发需要 paste 事件迟于 80ms 的兜底定时器、**且**用户在这个窗口内又按了一次 Cmd+V：迟到的 paste 无法分辨自己属于哪一次 keydown，会消费下一次的定时器，同时 keydown 上的 `pasteFallbackAtRef = 0` 擦掉了「刚刚兜底注入过」的记忆，结果多注入一次。比修复前「任意两次快速粘贴必错位」窄了一个量级，且自愈于下一次正常 paste。彻底消除需要给 keydown 配序号让 paste 精确配对消费，权衡后认为不值得这份机械复杂度——将来真有人报「偶尔多贴一次」，线索在这里（#1621）。
- 账号与桌面页签的状态跨切换保活。radix Tabs 切换即卸载 `TabsContent`，原先会造成两个断点：账号页签生成的 OAuth 授权链接在切到桌面页签完成浏览器登录后丢失（而链接重生成即失效，授权被迫一次完成），以及 noVNC 连接随页签切换断开重连。两个 `TabsContent` 加 `forceMount` + `data-[state=inactive]:hidden` 后状态保活，授权可在两个页签间来回完成。配套把「Claude Code 授权」从全局 Dialog 改为账号页签内嵌面板——Dialog 是模态的，开着时根本点不到页签切换器，所以单靠保活达不到目的（#1623）。
- 保活带来一处副作用已同版收口：`forceMount` 让 `VmDesktopCard` 在任意详情页打开时就挂载（默认页签是 `overview`，`desktop` 仅对 admin 可见），而它的状态 query 没有闸门，`refetchInterval: open ? false : 15_000` 于是变成常开——从未打开过桌面的页面也会一直打 `/api/panel/vms/<id>/desktop`。改为由详情页传入页签是否选中，未选中时不轮询；首次取值保留，切到桌面页签时状态是现成的。noVNC 连接本身由 `open` 门控，仍需点开才建立，保活语义不变（#1630）。
- 槽位自定义名称在列表行、机架卡片、弹窗与详情页头部一致优先展示，悬停提示保留 VM id 作为出处，不会因为改了名就查不到真实标识（#1624）。
- 部署说明：本版仅涉及控制面与前端，`deploy/payload.json`、`bin/`、`share/wrap-cli` 与 `worker/` 自 `v1.4.181` 起字节未变，`remote-apply.sh` 会报 `SLOT_SYNC=skip`，升级后无需执行 `wrap-cli/sync`，也无需重启槽位。

## 1.4.181 — 2026-11-23 · CRAG 3.1.14 修复 MCP 续接误报 410，终态后不再发迟到取消，降级订阅仍报设备标识

- CRAG 内核升到 `3.1.14`（`payload-2026.11.23-crag-3.1.14`），解掉 MCP 续接误报 `410 MCP continuation is no longer available`。该版把 `tool-grants.idx` 的回调有效期与完整历史快照准入解耦，修复已认领批次过期后切支（Fork / AgentSummary / 追加文本）、256 条磁盘回执淘汰重发与工具参数规范化三类误报，并把工具发布与响应投递收敛为单锁原子临界区。面板内核目录新增 `3.1.14 MCP 续接恢复修复` 选项，旧版选择保留；授权身份（`9dbb4bc2…` / `835451e2…`）与官方 Claude Code `2.1.321` 沿用（#1613）。
- 单跳取消栅栏：收到 `message_stop` / `responsesTerminal` / `readAll` 终态交付后立即解除取消联动，避免下游客户端一拿到 `message_stop` 就断开连接时，迟到的 `/internal/v1/cancel` 撤销刚签发的工具批次——那正是上一条 410 的触发路径之一。`cancelOnAbort` 的全部作用就是 POST 一次 `/internal/v1/cancel`，不碰 socket，所以这条链在控制面侧是自洽的；新增测试数的是 cancel 请求的到达次数而非实现细节（#1613）。
- **这条栅栏同时解除了两样可分离的东西，值得记下来。** 描述里的缺陷只需要摘掉远端 cancel 回调，而 `hopSignal.disarm()` 还让内层 `AbortSignal` 永不 abort——而它正是传给 `workerRequest` 与 `inferenceCodec.decode` 的那个。于是终态之后的收尾（流式路径剩余 SSE 排空与 trailers、非流式路径的 `inferenceCodec.decode` 与 `restoreJsonValue`）在客户端断开时不再可取消，只能等 idle/timeout 自然结束。这一步大概是有意的：`cancelOnAbort` 上方的注释写着内核也会因 socket 掉线而感知，若如此则只摘远端回调不足以挡住撤销。但该判断依赖 CRAG 内核侧行为、不在本仓库，未经核实。另外两个 catch 的判据从 `signal?.aborted` 改为 `hopSignal.signal?.aborted`，所以终态之后再抛错不再归类成 `client_cancelled` 而走通用错误分支——按 `final_state` 统计取消率的地方会出现一个台阶（#1613）。
- CRAG 订阅降级到本地验签状态时仍然报告本机设备标识，不再因为授权侧不可达而让设备标识一起消失（#1604）。
- CRAG 商城记录供应商调用的失败，让结账故障可归因到具体一次上游调用而不是只看到一个笼统的失败（#1603）。
- 部署说明：本版换的是槽位 CRAG 内核载荷（crag-v2 由 `3.1.12` 升到 `3.1.14`，落在 `share/crag/kernels/v2/amd64/`），而 `bin/kin-kernel` 与 `share/wrap-cli` 的 pin 都没变。`remote-apply.sh` 的 `SLOT_SYNC` 只比较这两者，所以它会报 `SLOT_SYNC=skip`——**不要据此认为槽位已经在用 3.1.14**。新载荷会随 overlay 覆盖到盘上，但槽位何时加载它不在该脚本的检测范围内，需要部署者自行确认（必要时重启槽位），这一步本变更未做验证。

## 1.4.180 — 2026-11-23 · Gemini 多协议适配与 CRAG 加密 0.3.0 订阅，Codex 额度续航与 CRAG 激活收敛

- Gemini 宿主与网关接入独立多协议转换和原生流式推理桥，不改动既有 Claude / Codex 路径。新增 `src/lib/protocol/gemini-convert.mjs`，将 OpenAI Chat/Responses、Anthropic Messages 与原生 Gemini/Antigravity 载荷统一转换，支持工具调用、思考块 / `thoughtSignature` 往返与流式 SSE 封装；控制面与宿主之间新增 `/infer`、`/infer-cancel` 流式通道，对缺少 `stream_infer` 的旧版宿主夹具返回 HTTP 404 并平滑回落到既有 `/test-chat`（#1612）。
- `craggemini` 接入 CRAG 宿主机订阅与按环境席位绑定，并锁定签名加密 `0.3.0` 载荷。新增 `src/lib/gemini/subscription.mjs` 与面板路由 `/api/panel/gemini/crag-subscription/*`、`/api/panel/gemini/environments/:id/crag-license/*`，按规范 `crag-auth` `v3.1.13`（`--product craggemini`）协议完成宿主机订阅兑换、席位绑定与离线本地验签；`deploy/payload.json`（`geminiDefaultLinuxAmd64`）、`scripts/fetch-default-gemini.py`、`scripts/gemini-maintenance.py` 与 `deploy/install.sh` 统一指向 `payload-2026.11.23-gemini-0.3.0` 五件套（`craggemini`、`craggemini.payload.enc`、`libagy_bridge.so`、`crag-license-public.pem`、`manifest.json`），同时兼容旧版载荷夹具校验（#1612）。
- Codex 槽位在额度闸门处自动刷新已过期 credits 并在面板展示余额，默认 Codex 版本提升至 `codex_cli_rs/0.170.0`（#1608、#1606）。
- `x-kin-queue` 不等待队列策略对齐槽位预算与零跳计数，重复请求头处理与文档口径收紧；补齐近期协议、CRAG 与 Gemini 改动与存量行为的审计对齐（#1594、#1602、#1605）。
- CRAG 商城在遭遇 `auth_forbidden` 时停止无限激活重试循环，并向面板透出脱敏诊断信息（#1609）。
- CRAG 首帧前 SOCKS5/传输 502 与 `empty_response` 分类解耦，并收紧风控 `HARD_POLICY_RULES` 的词边界与上下文约束（#1610、#1611）。
- 部署说明：本版仅涉及控制面、前端与 Gemini 宿主及加密 `0.3.0` 载荷，槽位内核与 `wrap-cli` 字节未变，已部署机器升级后无需执行 `wrap-cli/sync`。

## 1.4.179 — 2026-11-22 · Arch KVM 槽不再卡在时间同步，KVM 容器 pids 跟随槽位容量，缓存断点自保 TTL 序

- Arch 云镜像建出来的 KVM 槽不再卡死在时间同步上。Arch 官方云镜像默认启用 `systemd-time-wait-sync.service`（`TimeoutStartSec=infinity`），而 `pacman-init.service` 把自己排在 `After=time-sync.target`、`Before=sshd.service cloud-final.service`；KVM 槽经 SOCKS5 出口（只过 TCP），UDP 的 NTP 123 永远完不成，于是 `sshd` 与 `cloud-final`（`runcmd` → `install-guest.sh` → `kin-kernel`）一个都起不来，新槽表现为 `guest ssh unavailable` / `Connection reset by peer` 并反复触发看门狗重启。现在 `docker/kin-kvm/guest/user-data` 里加一条 `bootcmd`，在 cloud-init 的 Network 阶段（早于 `cloud-final` / `runcmd`）把这个 unit mask 掉，用 `command -v systemctl` 守卫，所以没有这个 unit 的发行版（Ubuntu / Debian / Fedora）不受影响；`bootcmd` 是 per-always 模块，不受 user-data 里「instance-id 稳定所以 datasource 只跑一次」的影响，而 `mask` 本身幂等（#1595）。
- 这条**只解掉阻塞等待，时钟同步本身仍然不工作**：Arch 的 `systemd-timesyncd` 同样走 UDP 123，在 SOCKS5 出口下照样同步不上。mask 之后 guest 不再卡在 `time-sync.target`，时间来源退回宿主给的 kvm-clock / RTC，对 TLS 与凭据过期判断够准，但别把它理解成「修好了 Arch 槽的时间」。另外基础镜像与 `base.id` 都没动、不重建 overlay，所以存量槽的 seed ISO 里没有这条 `bootcmd`，只有新建的槽生效——线上已经卡死的 Arch 槽需要重建（#1595）。
- KVM 槽容器的 `--pids-limit` 跟随槽位容量，不再硬编码 256。Docker 槽一直经 `dockerSlotResourceArgs` 从 `slotCreationLimits(vm, routing).pids` 取值，而本机 KVM（`buildKvmRunArgs`）与集群 KVM（`kvmSlotContainerBody`）各自写死 `256` / `PidsLimit: 256`，于是一个 `machine.pids_limit` 或 plan 目标更高的 KVM 槽（例如按 8 并发会话定容、需要 640 pids 的 4 GiB Max 20x 槽）每次重建容器都会被悄悄打回 256。两处改为读 `slotCreationLimits`——该函数在两个文件里本来就已 import，`routing` 也已是形参，不引入新依赖（#1596）。
- 两点与这条相关但描述里没提的：**KVM 路径上 memory 还没跟上**。Docker 路径两项同源（`limits.memory` 与 `limits.pids`），KVM 的 memory 仍取 `slotMemory(vm, routing)`（recorded），所以本版之后 KVM 容器的 pids 抬到 plan 目标、memory 停在 recorded。这不会造成超售：`effectiveSlotCount` 走 `slotsForLimits` 的 `Math.min(byMemory, byPids)`，memory 那一侧仍把席位数钳住，多出来的只是用不上的 pids 余量。其次**下限不再是固定 256**：`slotCreationLimits` 的 pids 下界是 `recordedPidsLimit(vm)`，即 `vm.machine.pids_limit`，缺失时才回落 `LEGACY_PIDS_LIMIT = 256`，所以一个显式记了低于 256 的槽重建后会比本版之前更紧。这与 docker 路径一直以来的契约（「never below the recorded spec」）一致，且 KVM 容器里只有 qemu 和几个 helper（会话进程在 guest 内，不计入容器的 pid 命名空间），不改（#1596）。
- `applyCacheBreakpoints` 自己保证不产生 `1h`-after-`5m` 的线序，不再把这个不变量交给调用方。调用方送来不带 `ttl` 的 `cache_control: { type: "ephemeral" }`（在 Anthropic API 里是隐式 `5m`）时，`bodyCacheTtl(inbound)` 因为没有显式 `ttl` 返回 `null`，`highestInboundCacheTtl(inbound, '1h')` 于是回落到 `'1h'`；`injectToolsTailBreakpoint` 保留调用方 tools 上那个隐式 5m 不动，而 `injectSystemTailBreakpoint` 与 `applyMessageBreakpoints` 按 `target = '1h'` 盖章，产出的正是上游会拒的非法线序。现在函数末尾过一遍 `enforceCacheTtlOrder`。不带 `ttl` 的 marker 不会被盖上 fallback——`enforceCacheTtlOrder` 里 `if (target != null && ...)` 这个守卫让它保持 `ttl` 缺失、同时置 `short = true`，所以 tools 上的隐式 5m 会正确地把后面的 1h 压成 5m，自己仍是 `{type:'ephemeral'}`（#1597）。
- **这条不是在修一个正在发生的 400。** `applyCacheBreakpoints` 在 `src/` 下只有一个调用方（`anthropic-policy.mjs:532`），`prepareAnthropicRequest` 也只有一个（`outbound-attempt.mjs:495`），而紧随其后的 `outbound-attempt.mjs:505` 本来就无条件 `enforceCacheTtlOrder(cleaned, cacheTtl || DEFAULT_CACHE_TTL)`，中间没有提前 return，所以出站 body 在现有唯一生产路径上已经是序正确的。它的价值是契约自洽：该函数的文档契约里就包含这个不变量，将来新增调用方不必知道还得补一层外层 enforce。叠加调用没有代价——`enforceCacheTtlOrder` 是幂等钳位，第二遍 `changed=false` 原对象原样返回（#1597）。

## 1.4.178 — 2026-11-22 · 放出跨设备迁移入口，VM 账号状态与宿主推理证据分离

- 「从其他设备迁移」入口放出来了。签发侧的 `claim-by-order` 已部署到生产（crag#14，账本 schema 15→16、`voucher_orders` 建表、账本计数前后逐项一致），1.4.176 里挡着这个入口的那个理由不存在了。路由可达是用能区分两种 404 的办法验证的，而不是看它是否返回 404：格式非法的订单号返 400 `invalid_request`，说明请求走到了签发侧的 `validate_order_id`；而一条确实不存在的路由返 404 `not_found`，那是 `.fallback(not_found)`。迁移本体先在生产数据副本上演练过一次（生产机上独立 state-dir，不碰生产账本），行数逐项对齐、`integrity_check` 通过（#1589）。
- 注意与 1.4.176 的描述有一处不同：那里写的是「等那条路由部署完翻一个常量即可」，实际做法是把 `CLAIM_BY_ORDER_AVAILABLE` 连同它那段注释一起删掉，按钮回到加开关之前的无条件渲染。翻成 `true` 会留下一个恒真的三元（死代码），而那段注释讲的是一个已经过去的状态——留着会让下一个人以为它还有切换的意图，或者以为那条路由仍然可能不存在。要再关掉的话 revert 即可，不需要那个常量存在。「迁入不要求本机已有订阅」那条注释留在原处，它在恢复后依然成立；测试相应改回被它替换掉的断言，四个状态都 `toContain`——换机的常态是新机器还是空的，按订阅状态设门会把入口从最需要它的宿主机上藏掉（#1589）。

- VM 面板把授权、模型发现、候选条件和最近一次宿主推理分开展示，不再用绿色「已授权」加模型发现这类前置状态去暗示真实推理已经成功。没有回合证据的保持「待验证」而不是看着像可用；失败保留具体类别，不升级成「凭据失效」这种更重也更可能错的结论（`runtime_ready:false` 与缺少结算数据都不作为失败依据）；宿主侧成功单独分组，既不等同公共 API 端到端成功，也不混进普通槽的在池计数——Gemini 不再用通用在池比例表达实测可用性。卡片、机架、表格、汇总与筛选共享同一份状态投影，所以四处口径不会再各说一套。Claude / Codex 的原有行为未变（#1588）。
- 这段推理证据的外投是**两端各自白名单**，不是单点过滤。宿主只在内存保留各环境最近一次已执行回合，错误码取自一个固定的 frozenset（进程输出与异常细节不进清单）；控制面的 `lastInferenceView` 逐字段**重建**对象，只产出 `state` / `model` / `started_at` / `finished_at` / `error_code` 五项，每项都过校验（状态在集合内、`modelName()`、ISO 时间戳正则加 `Date.parse`、错误码必须命中白名单）。提示词、回复、令牌、私有 profile、回合句柄都不可能漏出，因为它们从不被拷贝——这种构造在上游新增字段时也不会失守。证据的有效性绑定环境授权、profile、配置更新时间、载荷版本与实际代理配置：换代理、重新授权、更新版本或服务重启后旧证据即失效；相同 `proxy_id` 下更换端点或凭据，由控制面比对代理配置的 sha256 摘要挡住（该摘要用于比对，不外投）。普通读取是纯查找，不发起也不刷新上游调用（#1588）。

## 1.4.177 — 2026-11-22 · Gemini 集中运维与故障恢复入口，费用总计行的口径区分

- Gemini 宿主的诊断与修复收进面板，不必再登服务器敲命令。新增一个宿主侧维护代理（`scripts/gemini-maintenance.py`，systemd 单元 `vm2api-gemini-maintenance`，走 `/run/vm2api-gemini-maintenance/control.sock`），面板「设置 → Gemini：诊断与维护」可提交 `diagnose` / `install` / `repair` / `recover` / `update_cli` / `update_native` / `rollback`，并展示宿主状态、受信签名版本清单与回滚目标。各处宿主不可用的提示改为指向这个入口（`GeminiMaintenanceLink`），取代原先那句「请在宿主检查 `systemctl status vm2api-gemini`」——让运维点进一个能读状态、能提交修复的界面，比让他照抄一条命令更有用。管理员拿到可点的链接，普通用户拿到「请联系管理员」的说明（#1574）。

- 维护入口是服务端强制的管理员专属，不只靠前端藏按钮。`authorizePanelRoute` 在 gemini 分派之前执行，而 `panel-acl.mjs` 里没有任何 gemini 条目：`isUserAllowed` 以 `return false` 收尾、`authorizePanelRoute` 以默认拒绝收尾，`super` 的放行是一张写死的 GET 清单且不含维护路由，所以 `user` 与 `super` 都命中不了放行分支。控制 socket 另有一层：它是 `root:<gid>` 且模式必须恰好 `0o660`，连接方经 `SO_PEERCRED` 校验，查组用 `SO_PEERGROUPS`（连接时捕获的凭据）而不是按用户名查——后者会放行调用方实际上并未获得的授权。锁文件要求 uid 0、模式恰好 `0o600` 且以 `O_NOFOLLOW` 打开，socket 建立前校验父目录属主、拒绝抢占已绑定的 socket、并用 dev/ino 比对检测替换（#1574）。

- 控制面与维护代理互不信任对方的输入。控制面把 `release_id` 收在 `/^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$/`、请求体只允许 `action` 与 `release_id` 两个键；代理侧独立复校键集合，且 `release_id` 只做精确相等比对，从不拼进路径或命令（整个代理没有 `shell=True`，只有一处 `subprocess.Popen`，`stdin`/`stderr` 为 `DEVNULL` 并带超时）。反向上，`snapshotView` 对宿主返回的每个字段做白名单校验、响应体上限 256KB、错误码收在 `/^gemini_[a-z0-9_]{1,80}$/`，宿主返回畸形数据只会变成 `protocol_error`，不会穿到前端（#1574）。

- 槽位费用表的总计行重新在可见文本里区分两种口径。`账号总计` 是账号全生命周期的真实总额，`保留日志合计` 只是尚未被裁剪的日志之和、是个下界；#1578 为缩短过长的标签把两者都压成 `总计`，把区分移进 `note`（渲染为 `title` 原生提示）。但 `title` 在触屏上永远不显示，承载它的 `<td>` 与 `<span>` 本就不可聚焦、键盘用户触发不了，屏幕阅读器对非交互元素的 `title` 播报也不一致——于是「这个数完不完整」在这些场景里消失，而在一张费用表里把下界标成「总计」会让人以为那就是花掉的全部。改为 `账号总计` / `日志合计`：两个标签都是 4 个字，最长的那个比改动前的 `保留日志合计`（6 字）还短，#1578 要解决的长度问题仍然解决；完整措辞留在 `note` 里作悬停补充，不再承载唯一的区分（#1578、#1584）。

- 已知未覆盖：新增的 `test/deploy/gemini-maintenance-*-smoke.py` 共 1442 行目前不在 CI 内。`test.yml` 的 discover 只用 `-p test_native_cli.py` 这一个模式，而这几个文件是连字符命名、也不是合法的 unittest 模块名，所以它们是对真实宿主手工执行的脚本，不构成门禁；`test/unit/gemini-maintenance.test.mjs` 的 204 行在 CI 内（#1574）。

## 1.4.176 — 2026-11-22 · CRAG 订单找回与跨机迁移，本机内核重探与 count_tokens 开关

- count_tokens 的两个入口可在面板开启。`94b6f728` 当初把公开的 `POST /v1/messages/count_tokens`（含 `/messages/count_tokens`）和面板按槽位的 `POST /api/panel/vms/:id/count-tokens` 都 stub 成 404，但实现本体一直完整保留——`handleUserCountTokens` 有 11 个测试直接驱动（oauth / setup-token / 跨平台 key / distill 拦截 / 拒答缓存 / 设备封禁），经槽位 Go worker 的 `countTokensViaWorker` 也在，所以这次只是把路由接回去，加一个 `routing.compatibility.count_tokens` 开关（面板「设置 → 协议 → 入站准入 → 开放 count_tokens 入口」）。**默认关**，关态行为与现在逐字一致：这是一个公开 API 面和一个面板路由，打开它应当是运维的明确决定，而不是某个 routing 文件因为缺字段而默认获得的能力；开关只接受 `true`，routing.json 里误写成字符串不会把端点打开。`/health` 与 `/v1/meta` 的 `features` 在开启时多一项 `count_tokens`，而启动时写出的 `config/gateway-v2.public.json` 保持静态清单——一个在 boot 产出的文件无法描述运行期可翻的开关，两种写法都会有一半时间是错的（#1394）。

- 按客户端拦截的开关（`blocked_clients`）改掉三处与现状不符的地方。它的检测不再读 `messages` 里 `role: 'system'/'developer'` 的轮次：闸门只要求**模型**是 Anthropic，而本网关也服务 OpenAI 形状打 Claude 模型的请求，在那条路上这些轮次是调用方自由书写的内容，读它会让一个只在 system 消息里写了「running inside OpenClaw」的用户吃 403——而该模块注释承诺的恰恰是「只提名字不会被拦」。改后不损失真实覆盖：这类客户端跑的是官方 CLI，请求一律是 Anthropic 形状、带真的 `system`。校验对未知客户端 id 改为忽略而非拒绝，与 `blockedClientsFromRouting` 的读法一致；此前一旦某个 id 被退役或改名，存量 `routing.json` 里留下的键会让**任何**协议设置保存都失败，只能手改文件恢复。模块注释与面板文案也随之更正：`78223cdf1` 之后第三方 system 搬移已按 `system` 内容判定，这类请求会被搬移后正常服务，不再因第三方应用判定被上游拒绝，所以打开开关等于在搬移之前主动放弃一条本来能成功的请求（#1394）。
- 去掉 GPT-6.2 Astra / Sol 凭公式推出的 Flex 档。官方价目表的 Flex 一节里没有任何 GPT-6.2 条目，并明确写着不会再给新模型加 Flex；较早的几个模型的 Flex 恰好是标准价的一半（`gpt-6-astra` 10/50/1 → 5/25/0.5，`gpt-6.1-sol` 2/10/0.1 → 1/5/0.05），所以按这个比例推出来的数看着合理，却是一份自称「官方价快照」的文件里凭空生成的价格，并且会让一条回显 flex 的 GPT-6.2 记录按标准价的一半结算。`selectBand` 本来就有正确答案——某档位没有公开价时它把该行报为未计价，而不是按猜测计费（#1560）。
- 本机槽在一次健康探测里「既不就绪、也不忙、也没有在途请求」时不再立刻判挂。这类失败在一个部署上一周 128 次（每天 14–26 次），而证据指向内核并没有挂：报错的请求多在同槽上一个请求结束后约 3 秒进来，128 次里 99 次当时槽上没有别的请求，来宾里的 kin-kernel 从未重启（`NRestarts=0`），看门狗也没有动作，中位 15 秒后同一个槽就成功了。现在本机槽在判挂之前每 250ms 重探一次，总时长最多 `routing.inference.kernel_down_reprobe_ms`（默认 2500，`0` 关闭，上限 10000）：期间就绪则放行，变忙则走原有的等空位逻辑，仍不行照旧返回 `kernel_unavailable`，并多记一行带首末两次健康快照的日志，以后能看清当时内核到底回了什么。集群槽不变——它们有自己的启动探测（#1548 的 3 秒下限）和重连逻辑。`normalizeInferenceConfig` 同时补上该键的保留，否则面板保存推理设置会把它连同显式的 `0` 一起丢掉（#1572）。
- 重探的每次健康探测被压进剩余窗口。循环条件只预留了 250ms 的探测间隔，而 `rustHealthTimeoutMs` 的下限是 800ms、上限是 30000ms，所以一次不受约束的探测会把总时长推出 `kernel_down_reprobe_ms`，也推出上面刚算好的槽位预算：`health_timeout_ms` 调到 8 秒时，一个被告知最多等 700ms 的请求实际等满 8.25 秒。收窄不会制造假故障——`workerHealth` 把超时报成 `{ ok: false, status: 0 }` 且不带 `healthy: false`，所以被削短的那次探测只会读成未就绪，既不命中立即返回 unhealthy 的分支，也不改变窗口耗尽后的最终判定（#1572）。
- 免登录（设备）订单在丢掉结账 Cookie 后可凭订单号找回。设备订单的 owner 是 `sha256(host_id:cookie_token)` 且不可逆，所以换浏览器或清 Cookie 之后订单既从列表消失、也无法交付——`apply` 同样按 owner 匹配，一笔已付款的订单就此永久卡死，而设备页从不展示券码，没有任何兜底。订单号是 `randomUUID`，由买家持有，并且**从不出站**（对外一律是 `deriveOrderReceipt` 的 HMAC），前端也只让买家手动输入、不进 URL，所以它就是这笔订单的凭据。面板订单报 404，与不存在的订单逐字一致，这条路由不能用来探测哪些订单号存在（#1569）。
- 找回不再比较 `device_host`，那道「第二因子」从来不成立。`deviceIdentity()` 取的是本安装自己的机器 id，所以该列对同一个数据库里的每笔设备订单都是同一个常量，比较它永远分不开两个匿名买家——真正区分买家的是 cookie token，而它已经在 owner 里了。比较唯一能触发的场景是网关自身身份变了，而那恰恰是最不该拒绝的时刻：身份一变，所有设备订单的 owner 摘要同时失配，找回成了唯一出路，于是带着旧 host 的那些行被永久 409，反倒是该列出现之前的 NULL 行还能救回来——闸门把「可找回」变成了「永久不可交付」，正是这条路由要防的那件事。它也不保护权益落点：`apply` 始终按当前 `hostId` 兑换。该列保留作溯源字段，找回时刷到当前机器；`shop_order_other_host` 这个错误码与相应前端文案一并移除。迁移 066 的注释仍写着更严格的规则且无法就地更正——`database.mjs` 按 SHA-256 校验已应用的迁移，改动文本会让所有跑过它的部署报校验失败，所以更正写在 `recoverDeviceOrder` 的注释里（#1569）。
- 已登录但会话早于 buyer 绑定时，CRAG 商城报 `shop_session_stale` 而不是 `shop_login_required`。`sessionBuyerOwner` 要求 `session.buyer?.id === record.id`，而旧会话根本不带 `buyer`，于是一个已经登录的用户被告知「请登录面板」——一句他正在照做的建议。id 比较本身没有放宽：`record` 按用户名查出，删号后重建的同名账号会拿到新 id，带着旧 id 的会话不能够到新账号的订单（#1569）。
- 订阅可凭商城订单号**跨机器**迁移，旧机器不必还活着。注意与上面那条「丢 Cookie 后找回」不同：那是同一台机器换了浏览器、把订单取回当前浏览器，这里是把订阅本体迁到新机器。此前换机要求旧机先释放券，而凭据链决定了那台机器一没就什么都不剩——明文券码是签发侧唯一能自行验证的凭据，它只存在于供应方，取回它需要只存在于某一台 vm2api 数据目录里的 receipt key，而免登录买家从来没见过券码。所以兑换时把订单号登记到签发侧（replay 路径也登记，这是存量补登记的入口），面板新增「从其他设备迁移」：输入购买时的订单号，券带着剩余时长迁来，不重新起算。入口不论本机当前状态都显示，包括完全没有订阅——换机的常态就是新机器是空的，按状态设门会把它从最需要它的宿主机上藏掉；也不要求先注销旧机。注销文案一并修正：它原本说「必须自己还留着券码」「只凭设备标识迁不走」，前半句已不成立，留着会让人去找一份他从来没有过的东西。签发侧对应 crag#14（#1580）。
- **本版暂不放出那个迁入入口**，它由 `crag-device-identity.tsx` 的 `CLAIM_BY_ORDER_AVAILABLE` 挡着。`claim-by-order` 是签发侧 crag#14 提供的路由，而那个 PR 既没合也没部署，生产跑的是它之前的版本，那条路由不存在。放出来的后果不是功能不可用而已，而是失败的样子在怪用户：crag 的 `http.rs` 把未匹配路由接到 `.fallback(not_found)`，该处理器走 `failure(AuthError::NotFound, scope)`，产出与正常错误完全一样的信封（`{ok:false,error:{code:"not_found"}}` 加 HTTP 404），于是 `authority()` 采纳错误码的三个条件同时成立（`ok:false`、`not_found` 在 `authorityErrors` 里、状态等于表中登记的 404），用户拿到的是「没有找到这个订单号对应的兑换券」——他会以为自己订单号抄错了，去反复核对一个根本没问题的数字。兑换本身不受影响：`HostRedeemRequest` 带 `deny_unknown_fields`，旧签发侧会把带 `order_id` 的 redeem 判成 400，而 `redeemAtAuthority` 去掉该字段重试即可成功，代价只是订单号没登记。实现、文案与测试全部保留，等那条路由部署完翻一个常量即可（#1580）。
- 登记订单号绝不阻断兑换，代价是 `invalid_request` 成为可识别的终局错误。签发侧 redeem 请求带 `deny_unknown_fields`，所以一个比签发侧新的实例会因 `order_id` 让每次兑换都失败；现在遇到「请求格式被拒」就降级重试一次、不带该字段。而这要求 `invalid_request` 不再降级成 `crag_subscription_authority_unavailable`（502）——那读起来是「结果未确认，请重试」，用户反复重试永远不会成功，正是 `host_transfer_cooldown` 当初掉进的同一个坑。只有它降级：502 保留原义，因为兑换可能真的已提交，在那里重试会把本该停在 `sync_pending` 的状态推成已完成。元数据字段叫 `shop_order_id` 而不是 `order_id`，后者已承载控制流——`recover()` 把带它的 intent 视为「只能经商城恢复」，复用会让恢复直接 return、设备订单卡在 `ready_to_apply`（#1580）。
- 免登录（设备）页可导出迁移凭据。此前设备页从不展示券码，但那让一个签发侧没登记过其订单号的免登录买家彻底没有迁移手段，而权益是他买的。导出仍需持有该订单的结账 Cookie、同源 POST 和按设备的限流，可达性不比「应用订单」更高，应用本身也仍然不携带券码；`crag-shop.mjs` 那条「Never expose the voucher」注释随之更新为实际成立的说法——错误通道不携带券码。另有一处为避免不可逆后果而加的拒绝：`claimByOrder` 在 `deploy/payload.json` 缺失时拒绝而不是继续，因为 `standardEnrollment` 在那种情况下返回 `{}` 而不抛错，而一次不带 `payload_key_id` 的 claim 会让签发侧把这张券记成无标签基线——它与同机其他同类券共享一个合并窗口，再也不能按订单号迁移，且用户看不见（#1580）。

## 1.4.175 — 2026-11-21 · CRAG 订阅：设备标识、凭据自助恢复与注销迁移

- CRAG 宿主标识改以网卡为基准。`machine-id` 并不唯一——云镜像普遍不在实例化时重置 `/etc/machine-id`，同镜像开出的多台机算出同一 `host_id`，第二台注册即被授权服务以 403 拒绝且终身如此；虚拟网卡 MAC 由 hypervisor 逐实例分配。筛选只排除组播位：排除「本地管理位」会废掉几乎所有 KVM 虚拟机的网卡（QEMU 的 `52:54:00` 前缀就带该位），而地址是否永久由 `addr_assign_type` 权威判定；最小 MAC 胜出，因为枚举顺序与接口命名都会变。已保存的标识不再因维护而漂移——此前重装系统、重建容器或换网卡都会抛 `host_identity_changed`，把付过费的机器卡死；来源仍须健全，缺失或被换成符号链接照旧报不可用，只容忍值变化。`host_id` 派生用的 32 位 hex 恰好是 UUID 载荷，所以同一标识可在面板展示、也可输入，协议格式一字未动（#1561）。
- 凭据失配（403 `auth_forbidden`）可自助恢复，不再只能由管理员登服务器敲 CLI。授权服务侧早有恢复能力但未开放通路，且其 `binding_id` 是旧凭据的派生物——正是丢掉的那个东西；现在改由客户端出示授权服务自己签过的 entitlement 作带内所有权证明。credential 文件**丢失**走的是另一条路（本地直接报不可用、请求不出网），因此两处都接了恢复。并发竞同一个 403 共享一次恢复，否则各自换凭据会轮流把对方踢掉；失败只重试一次。`host_id` 与另一台机器相同时恢复**必须**失败，否则两台会互相夺取订阅，此时面板明确给出成因而不是让订阅看着正常直到某次兑换莫名失败（#1561）。
- 订阅页列出每张兑换券各自的额度窗口，并讲清概况里的「到期」取的是最早到期那一段（届时席位下降、授权需重签），不是订阅终止。逐券明细未经签名，只在与已签名聚合精确对账时才采信，且不参与准入。兑换入口同时接受面板展示的设备 UUID 与原有的 64 位 host id（#1561）。
- 新增「注销本机订阅」：每张仍在有效期内的兑换券带着剩余时长被释放，在新机器上用原券码兑换即继承，换机既不损失已付时长也不白送时长。注销后本地签名权益随之清除，否则状态会继续报告一个已被删除的订阅。转移冷却期被拒时给出明确原因——此前它会退化成「结果未确认，请重试」，害运维反复重试一件没到期的事（#1561）。
- 对话在反复静默 CLI 超时后拒绝请求而不再重播，并让后续请求避开在该尺寸上静默的 VM，而不只是避开单个对话；同时不把 VM 的尺寸上限压到低于它刚被证明能服务的水平（#1555）。
- 槽位凭据刷新改为重试安全，依靠节点侧的尝试日志；停在旧 worker 上的槽位在其节点升级后可恢复，且只在能清除 park 的地方探测（#1539）。
- 集群 unix-socket 传输按用途与路径分键，exec bridge 不再泄漏并耗尽 SSH 会话，补上原因码、有界队列与真实健康判定（#1385）。
- 集群槽位的启动健康探测按部署位置放宽超时。探测与进程检查经 SSH 中继多一跳，原先按本地 docker exec 预算写死的 400ms/1500ms 在跨洋链路上经常在内核就绪前就整窗超时，随后被判定 `runtime_start_failed` 并停掉实际已经 ready 的容器；watchdog 的 stale-lift 又因容器已被停而永远探测不到健康内核，形成重建循环。现在集群槽（`node_id` 非空）的单次健康探测下限 3 秒，本地槽保持原值；`inference.health_timeout_ms` 也补进路由归一化白名单——此前该键有读取方却在保存时被剥掉，面板永远配不进去（#1548）。
- 控制台登录后跳转回原请求页面，而不是落到欢迎引导（#1356）。
- OpenAI Ultrafast 档位的计价与展示（#1560）；支持 Mythos 5.2，策略与计价对齐 Fable（#1558）。

## 1.4.174 — 2026-11-21 · Setup Token 不再伪造一年期票，授权链接保留 helper 身份

- Setup Token 换票不再请求 `31536000` 的有效期。授权链接导入走的就是 README 的普通换票流程，长效票是宿主用短效票本地派生的东西，面板没有理由铸造它；两条路现在都只申请完整 5 项 scope（身份链需要 `user:profile`）、都不发 `expires_in`，拿到的是上游给的短效票。能力名随之由 `setup-token-long-lived` 改为 `setup-token-short-lived`，profile 的 scope 仍锁定、不接受调用方覆盖（#1550、#1551）。
- 授权链接换票保留 helper 在 token 之后采集到的身份字段，修复链接导入丢失该身份的问题（#1549）。
- `deploy/payload.json` 指向重建后的短效 OAuth helper（#1551）。

## 1.4.173 — 2026-11-21 · 修复 Gemini OAuth 账号文件导入

- 将短期 OAuth 访问令牌传入隔离的账号探测进程，修复 Gemini 账号文件导入时宿主调用参数不匹配的问题（#1544）。

## 1.4.172 — 2026-11-21 · Gemini OAuth 共享调度与协议适配

- Gemini OAuth 宿主保留签名 CRAGGemini 原生 worker、隔离 HOME 和绑定 SOCKS5；在共享 PoolScheduler 上增加账号平衡、并发预留及 unit-circuit，并提供受限纯文本 Gemini、OpenAI Chat/Responses、Anthropic Messages 适配，客户端断连按中性取消处理（#1397、#1536）。
- 兼容性与调度修正：将 Anthropic 顶层自动缓存字段归一化为标准块（#1535），规范官方 CLI 请求中追加的第三方 system 内容（#1521），可选丢弃非本账号签发的 thinking（#1361），正确标记不可重播的 409 并更新强制工具选择说明（#1529），保护固定会话不向新账号溢出（#1383）。
- 新增额度窗口定时预热与到期续热（#1354）、1.5 GiB 槽位规格（#1389）、一次性活跃会话统计（#1390）和飞书群机器人通知（#1376）；OAuth 未就绪错误增加可操作原因（#1386）。
- Setup Token 使用完整 OAuth profile scope（#1530）；将 OAuth helper 的 scope/TTL 能力策略移入可验证契约并修正相应测试边界（#1528）。
- CRAG 已付款订单可恢复，增加明确的槽授权迁移入口（#1517）。
- 改进按改动源文件选择 Web 兄弟测试及手动全量测试修复（#1534、#1537），完善 PR 目标分支提示与发版时维护 changelog 的流程（#1527、#1522）。

## 1.4.171 — 2026-11-20 · CRAG 一键升级到锁定版本、CRAG 3.1.12 与面板文案续修

- wrap 内核页新增「升级到锁定版本」一键动作。此前升级 CRAG 只能登宿主跑 `scripts/update-crag.mjs`，而 version-switch 的 overlay 从不投递 `scripts/`，宿主上那份可能停在旧代次；面板侧也没有任何地方调用 `/api/panel/kernels/crag-update`，运维没有可走的路径。现在按钮先按 `deploy/payload.json` 的 `crag_release` 拉取锁定载荷，跳过 `payload_tag` 已等于该 pin 的槽位，其余复用既有确认框、任务进度与逐槽结果；全部已达标时直接告知并且不重启任何槽位。`GET /api/panel/kernels` 新增 `crag_pin`，与描述已缓存包的字段分开放，避免被读成「已安装版本」；拉取路由开始接受 `latest`，默认仍为最新版，手动两步流程行为不变（#1513）。
- 修正 CRAG 升级把「槽位尚未启动 core」判成「仍跑着旧 core」。v2 的 core 是懒启动的，刚重启的槽位合法地可能一个都没有，而最终校验要求恰好一个且匹配新 manifest，于是一次六槽升级以 `crag_running_core_mismatch` 整单失败，原地零改动重跑却全部通过——这个失败不携带任何可操作信息。现在跑着别的树的 core 仍立刻失败，一个都没有则在已装树通过哈希校验的前提下记为待定；该判定搬进随部署走的 `src/lib/vm/crag-core-check.mjs`，面板因此可以复用，健康闸门同时收敛为必须通过已认证的内部探测才采信 `runtime_variant` 与 `license_valid`（#1513）。
- 标准 CRAG 载荷升级至 `3.1.12`：原生 TUI 不再向 Datadog 发送日志镜像和错误批次，Anthropic 第一方遥测仍按原字段白名单过滤。授权身份、官方 Claude Code `2.1.321` 和其他组件载荷不变（#1387、#1508）。
- 重新绑定代理会清掉上一条绑定留下的 hold，面板也不再把它显示成「代理异常」。hold 的 tag 指向槽位已不再使用的出口时，没有任何自动路径会解除它，而照旧显示会把运维引去排查一个健康的出口（#1489、#1510）。
- 日志导出的「仅导出当前错误类」此前不可达：对话框解构了一个自己没有声明的 prop，唯一的调用方也从未传入，于是开关永远读到 `undefined`。补上 prop 声明并由页面传入已校验的筛选值（#1481）。
- 响应时间徽标不再把下降显示成上升。真实的 20% 下降此前渲染成 `+20%` 并带向上箭头，现在只反转配色、不反转数值（#1492）。
- 按窗口聚合账户用量改为单遍求和，不再为每个事件构造中间行对象；无上一轮会话的候选不再快照请求体；连续性诊断复用请求级摘要缓存而不是重复哈希；kin-egress 存活探测移出事件循环，不再按绑定代理数在每个 watchdog tick 上造成停顿（#1506、#1507、#1509、#1511）。
- 面板文案与语义续修，接上 1.4.170 的同一条线：空日志查询不再暗示采集缺失，零请求的密钥统计不再读成成功，重建槽位启动失败会给出警告，Wrap CLI 模板替换、远端内核修复、强制删除跳过远端清理、槽位名影响 ID、公网可达性为节点探测、软件 KVM 模拟与 KVM 不可用、代理时区数据缺失与无效、签名修复不再承诺最终 200、用户并发列为配置上限、零 VM 配额会阻断租户自助、导入改名与失败原因并列显示、重试跳数上限为零时显示为零（#1479、#1480、#1482—#1487、#1491、#1494、#1498—#1505）。
- 补上 CI 盲区里的测试并让隔离跑机支持多文件并发：路由覆盖守卫的正则、出口重启守卫、以及因文案改名而失效的面板断言；手动全量单测改为四 worker（#1493、#1512）。

## 1.4.170 — 2026-11-20 · 面板缺失语义修正、TOTP 两步验证与 CRAG 3.1.11

- 可选的 TOTP 两步验证登录。新增「账号安全」页，对任何已登录账号开放，不受角色视图限制（#1417）。
- Anthropic API 端点新增 body 策略：端点可以转发调用方的请求体，而不是套用人格；面板 API 控制台可以查看与切换（#1398）。
- 标准 CRAG 载荷升级至 `3.1.11`：修复慢 MCP 工具等待及已过期回调导致的对话恢复 410。未认领的迟到结果可凭完整匹配的历史恢复；已认领的过期批次不会因回执淘汰或 worker 重启再次推理。授权身份、官方 Claude Code 2.1.321 和其他组件载荷不变。
- 屏蔽 SVCB(64)/HTTPS(65) 的 DNS 覆写改为按单条代理生效。此前它只存在 `proxy_pool_config` 里，`configuredDnsEmptyTypes()` 读的是池级值，整个池只能一起开关；而 kin-egress 的 `dns_empty_types` 本来就是按 helper 下发的，per-VM helper 恰好只服务一条代理，这个开关本该长在代理行上。现在 `proxies` 表有自己的 `dns_disable_svcb_https` 列，`startProxyEgress` 与集群 per-VM 出口都从各自的代理取值，单条代理可以和池里其他代理不同。池设置里那个开关语义改为批量动作：写入全部非本地代理，并作为此后新增代理的初始值，不再是运行时的继承来源；保存后只重载被这次动作真正改变且已绑定的出口，不再把整池拉下来重载一遍。迁移 `064` 把原池级值写进每一条代理，升级后行为不变。共享出口模式下一个 helper 带多条上游、Go 侧 `DNSEmptyTypes` 又是 helper 级的，取交集：该节点全部成员代理都开启才下发覆写，这样界面显示「关」的代理绝不会被别人的选择连带屏蔽。本地直连行没有自己的 helper，拒绝该字段（`dns_disable_svcb_https_unsupported`）。
- 代理页的弹出层改掉工程口径文案，并补上确认步骤。池设置此前点一下就直接写库，没有确认也无从反悔，现在改为草稿提交：改动先留在本地并标「未保存」，底部常驻确认栏统一保存，带着未保存改动关抽屉会被拦住。批量开关这种一次改全部代理的动作单独走二次确认，并说明会影响多少条。抽屉窄屏不再 `95vw` 糊满整屏。文案按运维视角重写，例如「关闭 DNS type 64 / 65」改为「屏蔽 HTTP/3 与加密 SNI 探测」，技术细节降到说明行；单条代理的同一开关在「编辑」里，与「按域名连接」并列。
- 透传时保留上游的终态判定，停止对 410 续接做无效重试（#1413，refs #1215）。
- 当前代理可以解除上一条绑定留下的 hold（#1400）。
- 每次响应只读一份账户快照，消除按槽位放大的账户查询（#1415，refs #1043）；端点密钥状态不再附带用量聚合即可读取（#1409）。
- 移除未使用的 official 303 渲染器（#1399）。
- 页面分块加载失败不再显示成 500（#1404）。
- 面板不再把「缺失」显示成真实的零或已确认的空。统计总览、日志总览、密钥与槽位统计、错误汇总、风险放行原因、Docker 探测、响应时间等处，加载失败与数据缺失各有独立文案；零请求的统计窗口不再显示 100% 成功并带健康绿标（#1432、#1445、#1457、#1466、#1471、#1473、#1474、#1475、#1476、#1477、#1478）。
- 面板时间与窗口口径统一。「今日」明确标为北京时间，统计区间标为含当前时刻，日期预设标出浏览器时区，七天值统一称作额度窗口，五小时峰值说明为账户额度用量；QPS、平均 TPS、缓存率与各比率分别说明统计窗口和分母（#1411、#1412、#1414、#1416、#1418、#1420、#1422、#1424—#1426、#1429、#1430、#1434、#1435、#1440、#1463、#1464、#1467—#1469）。
- 日志筛选与导出的描述与实际行为对齐：非 2xx 的命名在快捷筛选与生效筛选上统一，单边日期筛选显示实际边界，仍在翻页扫描时明确说明，手动与自动翻页分开，被截断的导出不再称作完整，草稿筛选需要单独应用（#1433、#1447—#1449、#1451、#1453、#1456、#1459）。
- 图表与榜单在查询切换期间不再展示上一次的结果（#1441、#1442、#1452）；只保留单条序列的图表动作改名（#1458）。
- 请求健康改为按活跃时间槽计数与定位，中段健康带不再与 5% 重叠（#1437—#1439、#1454）。
- 面板口径与命名修正：账户合计与留存模型成本分开，滚动与自然日请求数分开，日志留存与请求日志分开，在线 VM 说明为按状态推导的运行中 VM，已配置的模型窗口与 1M 能力分开，以及计费留存窗口、API 渠道归属、虚拟机命名、实时会话计数与日志跳转等文案更正（#1401—#1403、#1405—#1408、#1410、#1444、#1446、#1455、#1460—#1462、#1470、#1472）。
- 补上 CI 盲区里的红测试：代理连接字段更新后重读存储行、用户路由的进程级数据库句柄、出口复用检查的完整配置 body、升级校验阶段的探测限速、切核用例的槽凭证、路由入参断言，以及两处因文案改名而失效的面板断言（#1419、#1421、#1427、#1428、#1431、#1436、#1450、#1465）。

## 1.4.169 — 2026-11-20 · 订阅操作不再拒绝全部槽位

- 订阅操作期间不再拒绝无关槽位。任何名册变更都会重新发布所有槽位授权共用的那一份主机 entitlement，准入因此分不清被操作的槽位和其他槽位，整个操作期间把本机 KVM 槽位全部拒掉；逐槽迁移于是表现为滚动 403（27 个槽位约 25 分钟，而全部槽位都跑 CRAG 时没有可回落的对象）。现在准入会等待该操作结束，再对已稳定的主机重跑同一套检查：`exclusive()` 只在 `restoreKvmBindings()` 把每个运行中的客户机重新投递之后才清状态，等待者醒来面对的是真正就绪的主机。等待时长受请求自身的槽位预算约束（15 秒上限、重试一次），超出预算的拒绝会标为可重试并带上 retry-after，前置网关可以重试或改选槽位，而不是把它读成授权失败。用 `AsyncLocalStorage` 标记独占工作体，从其中发起的嵌套准入仍然立即拒绝，不会等待自己所处的那个操作。按槽位加锁的方案已评估后否决：`publish(entitlementFile)` 在每条独占路径上都会走到，没有真正只影响单个槽位的操作（#1384，refs #1307）。
- 修正准入等待计时器被 `unref` 导致的挂起。事件循环空闲后 unref 的计时器不再触发，`settledWithin` 里的竞态会永久 pending 而不是超时；`finally` 里的 `clearTimeout` 本就负责清理，`unref` 没有带来任何好处（#1384）。
- OAuth 错误码守卫要求必须是字符串。`RegExp.test` 会先把参数转成字符串，`undefined` 与 `null` 变成 `"undefined"` / `"null"` 后都能匹配码的格式，于是守卫返回原值而不是兜底值。可达路径是 helper 自身的失败分支：OAuth helper 以 `{"ok":false}` 退出且没有 `error.code` 时，抛出的错误带着 `code: undefined`，面板看到一个没有错误码的失败，尝试记录里也是空 —— 而错误码正是判断授权为何失败的唯一线索。改为与仓库里另外四处码守卫一致，先判类型再跑正则（#1388）。

## 1.4.168 — 2026-11-20 · Gemini 宿主诊断与协议修复

- 管理员可在「订阅 CRAG」右上角兑换本机 CRAGGemini 签名载荷。只接受当前签名清单对应的授权码；载荷激活与 Google 授权、推理支持和 Claude CRAG 订阅独立。授权码在发行机用 `scripts/issue-gemini-release-code.mjs` 签发，同一签名清单在同一私有发行目录只生成一个；只有对应的 `.json` 校验配置装到宿主，明文码不入库（#1340）。
- Gemini 环境详情新增代理与测试诊断。「代理」可查看、测通或换绑 IPv4 SOCKS5，换绑会清除模型与账号快照但不删登录，授权、终端或测试运行时不得换绑；「测试」先拉取模型再发单条纯文本，提交返回 `run_id`，由 `GET`／`DELETE /test-chat/:run_id` 轮询或取消，结果只在宿主内存短暂保留。OAuth 走隔离的官方 `agy`，API Key 只列目录中声明支持 `generateContent` 的模型。请求只用当前账号及绑定代理，不切换账号、不回落直连；不计入 vm2api 密钥扣费，但可能消耗 Google 侧用量（#1374）。
- Gemini 宿主部署支持签名的 `0.3.0-rc.2`；配置安装源时，安装命令会先验证并落地载荷，再报告成功。已授权的 Google 账号可从详情页点「启动 Gemini」，打开走绑定代理的 Antigravity CLI 终端，不影响公共推理和计费。
- Gemini 终端仅在启动时识别 Google OAuth 菜单；会话中的同样文本不再断开终端或改写账号授权状态。
- 默认 CRAG 标准载荷升级到 `3.1.10`：修正原生 TUI 遥测的入口绑定，并补上供应商账号切换后工具结果的恢复。不自动重启现有槽位（#1371）。
- 上游拒收采样字段本身时，剥掉参数重试一次。此前这类 400 被归到 `invalid_request` 直接失败：中转或厂商模型压根不接受 `temperature`，或只在 thinking 下接受 `temperature=1`。现在归为 `sampling_repairable`，给一次不带采样参数的重试。repair 不改请求体——它跑在组装之前，删掉的字段会被 `ensureClaudeOAuthBodyDefaults` 补回——而是把 `dropSampling` 送到组装层，由 HTTP／cli-hop 与 CRAG print 两条出站路径各自落实。`temperature: 1` 作为真实 Claude Code 的行为仿真仍然保留，只在上游明确拒绝时才省略（#1370）。
- 修复 cookie 导入在浏览器段之后报 `upstream transport failed`。`kin-worker oauth session-code` 需要的是 `worker.json`（含 `vm_id`、`proxy_url`、`egress_mode`），桥接却传了 `kernel.json`——后者没有 `egress_mode`、`proxy_url` 又是空串，于是构造出一个拒绝所有连接的 client，拨号报 `slot proxy is required`，而错误分类只匹配 `proxy required`（少个 `is`），最终落到默认分支显示成传输失败。授权链接那条走浏览器，不受影响（#1375）。
- Responses WebSocket 上，`generate: false` 预热返回的 `response.id` 可在同一条连接上续接。此前完成分支把预热跳排除在连接回放缓存之外，下一跳必然 miss 并返回 `previous_response_not_found`，Codex 的 `thread/sample` 走这条路径时不显示后续提示词建议。缓存仍是连接内的，`store: false` 不变成持久化，跨连接引用该 ID 仍然拒绝（#1378）。
- 文档、CHANGELOG、源码注释与面板文案去掉第三方项目的归因，保留运行标识、导入路径、账号导出类型字符串和脱敏声明；迁移 SQL 一个字节未动，避免改变 migration checksum（#1377）。

## 1.4.167 — 2026-11-20 · 共享出口产物修正

- 修正 amd64 `kin-egress` 的锁定产物。`release.yml` 只在 ARM64 分支从 `worker/` 源码编 Go helper，amd64 的 helper 取自 `deploy/payload.json` 锁定的产物，因此 1.4.166 发出的是「控制面带共享出口、helper 还是改动之前的版本」这一组合：第一台 VM 折叠时 helper 在 `unsupported proxy scheme ""` 上崩溃循环。锁定改为 `payload-2026.11.20-shared-egress`，只换 `bin/kin-egress` 一项，其余 23 个文件重算后字节一致。判断主机上的产物是否够新：`strings -a /opt/vm2api/bin/kin-egress | grep -c 'no route for source'`，0 即为旧产物（#1369）。
- 默认 CRAG 标准载荷升级到 `3.1.9`：有请求排队且槽位耗尽时，等待工具结果的父会话可让出进程槽，子代理完成后仍可按已验证的历史续接。不自动重启现有槽位。
- 普通硬正则的关键词命中只拒绝本次请求，不再封设备或会话。此前文档里引用 `keygen` 这类子命令名就会把设备打进封禁阶梯，被拦请求还会留下永久的会话封禁行；与系统提示词改写规则（cd14409c）同理，真实越狱仍会被上游拒绝并进入拒答缓存。NSFW 类别证据确凿（显式内容而非歧义关键词），维持强制封禁，且面板关闭设备封禁开关也不放松。升级后请一并清理既有误封记录（`DELETE /api/panel/refusal-device-blocks`），该修复只拦截新的写入。
- 出站采样参数与思考模式对齐补齐两种 shape 并加值域校验。`between_tools` 是 effort `off` 时由控制面自己注入的思考模式，此前调用方的 `temperature` 原样送到上游而被 400；`requires_adaptive` 的模型即使请求体不带 `thinking` 也在思考，现在按模型 shape 锁定采样参数。非法值（`temperature: 2.5`、`top_k: -1`）就地纠正而不是透传（#1368）。

## 1.4.166 — 2026-11-20 · 并发请求内核修复与共享出口

- 重编 `wrap` / `cc` 的 Linux amd64 `kin-kernel`。共享 stdin 的 10 秒超时仅计算实际写入，避免并发请求等待写锁时误触发 CLI 重启；半写失败会关闭旧管道，防止下一条请求接到残缺帧后。
- 新增按槽位可选的「共享出口」：同一节点的多个槽位共用一个 `kin-egress` 与一张 `/20` 网桥，取代一槽一张网络一个 helper。路由表以槽位在网桥内的源地址为键，每条路由自带出口（dialer、DoH 客户端、首选上游、DNS 缓存），因此共享 helper 不等于共享出口身份。槽间互访由 `enable_icc=false` 与 FORWARD 链上的同网桥 DROP 双重拦住，两道屏障都以节点的 `bridge-nf-call-iptables` 为前提，缺失时不进入共享模式。集群侧的地址申领与路由发布在节点锁内完成，复用槽位已记录的地址前先核对该地址当前的持有者，避免把正在运行的槽改号（#1351）。
- master API key 可以兑换许可并绑定宿主订阅席位。该 key 是运营者自己的自动化、不经浏览器会话，同源校验对它不适用；安装、开机与在线兑换三个入口放开，绑定目标仍只有宿主订阅，面板会话与受管密钥的判定不变（#1360）。
- 点分 Claude 模型 id 统一规范化。此前是 `fable-5.1`、`fable-5.2`、`opus-5.5` 三个硬编码，每个新 x.y 版本都要手工补，`claude-sonnet-5.5` 与 `claude-haiku-5.5` 一直没补上——直连被判 `model_not_supported`，api 后端把点分 id 原样发给上游。改为在请求入口、目录写入、目录未就绪的透传和 api 调度回落四处统一改写，只处理 `claude-` id 里的 `数字.数字`，`gpt-` / `codex-` 与带日期的 id 不动（#1357）。
- 内核恢复预算耗尽的槽位在列表与卡片上直接显示「受限 · 内核故障」，不再伪装成「开 · 可用」。此前该故障只存在于内存表里，调度器跳过该槽而面板照常亮绿灯，只能逐台打开「检查连线」才能看到 `kernel_faulted`；现在面板三态判定与调度器看到同一台坏槽，watchdog 恢复后自动回到「开」，更强的死因（吊销、关机、调度关）仍保留自己的文案（#981）。
- Linux amd64 安装默认准备签名 CRAGGemini 和官方 Antigravity CLI，由管理员兑换激活。Gemini 的 `/vm` 详情可检测和切换代理、拉取模型、发起或取消单轮文本测试。OAuth 使用绑定代理和官方 CLI；公共推理与计费不变。

## 1.4.165 — 2026-11-20 · 集群 CRAG 更新与出口维护

- `crag-update` 由控制面逐槽更新本机和集群槽，不再在本机探测集群容器。运行槽确认无请求和工具续接后才重启；已停止的槽只更新签名包，断线恢复也不启动（#1348）。
- 出口维护命令支持清扫残留和统一重建；重建期间限制涉及的调度活动。集群槽按节点分配端口，避免多个槽占用同一对端口（#1345、#1346、#1347）。

## 1.4.164 — 2026-11-19 · 出口残留清扫与 CRAG 3.1.8

- 退役代理时清扫出口残留。此前删掉一个出口没有任何配套清理，留下的 docker 网络永久占着网段——本机 12 张 `kin-eg-*` 里 11 张已无容器附着，合计占掉 docker 默认池的六个 `/16` 和五个 `/20`，这是地址池耗尽与 VM 数量并列的第二成因。孤儿运行目录危害更直接：它持续占着一对监听端口，而端口只有 8000 个槽（实测 `px-test-b` 的网络早已不存在，仍占着 20218/20219）。清扫覆盖网络、运行目录、helper 容器、iptables 链、bridge 设备五类；后两类从实际规则集与链路列表读取而非从「网络已删」推断，因为网段分配器只读 docker 与宿主路由表，看不见一条游离的链或设备。扫描与执行分离，「孤儿」与「该删」也分离：单独清扫只碰孤儿，统一重建才动在用的；共享的 local bridge 永不判为残留。调用方注入存活的 proxy / VM id，所以该模块不依赖数据库，可以独立当巡检工具跑（#1339）。
- 活跃 Session 改为按调用方 `session_id` 聚合（为空时回落出站 id）。Claude Code 的旁路小请求（标题、话题判断等，只输出十几个 token 却复用主对话的缓存前缀）每次都在 `metadata.user_id` 里带新的出站 session_id，按出站 id 去重会把同一个对话拆成几十个「只有 1 次请求、缓存读取占 99%」的会话，活跃数虚高。列表 total、行数据与概览 `activeSessions` 现在口径一致，点击筛选仍同时匹配两列；Token 与成本统计不受影响（#1341）。
- 默认 CRAG 签名载荷改为 `payload-2026.11.20-crag-3.1.8`，修复账号变更后按 provider 账号范围的续接恢复。不自动切换运行中的槽位，3.1.7 及更早的载荷仍可在内核页选用，其余锁定载荷不变（#1342）。

## 1.4.163 — 2026-11-19 · 出口网段与端口显式分配

- 出口网络创建时显式传 `--subnet`，不再从 docker 的 `default-address-pools` 取。那个池只有约 31 个网段，而 SOCKS 出口下每个 VM 占一张网络，规模到 200+ 时出口网络就建不起来、VM 开不了机。网段取自 `100.64.0.0/10`（RFC 6598）按 /28 切分，每节点 262144 个；分配无状态且确定——索引由 id 派生，并探测跳过 docker 与宿主路由表已占的部分，所以 VM 重建会落回原网段，运维手工分出去的网段按既成事实读入，不需要数据迁移。显式传 `--subnet` 即绕开地址池，因此不必重启 dockerd，已存在的网络继续走原样未动的复用分支。
- 出口端口分配加入碰撞检测与避让。此前 `portsForProxy` 把代理哈希进 8000 个槽且不检测冲突、不重试，单机数百出口就会静默撞端口；现在优先复用 helper 已启动的那一对，否则探测跳过其他 helper 占用的。拆除路径改为读回已启动的端口而不是重算，否则会删错 iptables 规则。
- 修正 `gatewayFromSubnet`：原先取网段前三段拼 `.1`，对任何长于 /24 的前缀都会算出网段之外的地址（#1336）。

## 1.4.162 — 2026-11-20 · 宿主兑换的可重试与原因可辨

- 宿主订阅兑换失败时保留授权服务的请求 ID，便于区分线上 403；面板不显示兑换码、宿主凭据或上游原文。
- 宿主兑换响应丢失可用原码重试，不重复入账；上游明确拒绝与待同步分别提示，重试时遇到授权拒绝不会丢失待同步记录（#1333）。

## 1.4.161 — 2026-11-20 · 工具调用续接重放与失败原因保真

- Messages 续接请求恢复完整的工具调用：从已发出的公共 JSON 或完成的 SSE 回复里取回原始 `tool_use`，并把客户端自己生成的 ID 及其 `tool_result` 引用一并改回。只在同一认证会话的历史里存在唯一有序匹配时才重放；截断的流、歧义匹配、以及目标 ID 已在历史中出现过的情况一律不动（#1327）。
- 内核安装启动失败时保留内核侧的真实原因。此前容器起来了但内核没起来，也一律落成通用的 `kernel_start_failed` 提示；现在 `boot.rust` 上的 code、error 与 reason 会带进结果和槽位的 `kernel_operation.failure`，排查不必再去翻日志（#1330）。
- `verify-init-telemetry-sync` 的 `--live` 主密钥检查不再被静默跳过：该函数内部只认 `VERIFY_LIVE` 环境变量的旧守卫与新增的 `--live` 参数不一致。同时修正两处读取——含 `=`（base64 填充）的 `KIN_API_KEY` 不再被截断，`KIN_VERIFY_BASE` 按源站处理并由各检查自行拼接路径，不再被当成完整 URL（#1329）。

## 1.4.160 — 2026-11-19 · 控制面独占启动与出口故障隔离

- 宿主机和 Docker 控制面共用安装目录时，只允许一个启动，避免两者争抢 `kin-egress` 的 TCP/DNS 端口。Docker 从入口脚本到 Node 持续持锁，自动槽位同步仅由成功监听的实例执行。
- 单条宿主机 `kin-egress` 故障只限制依赖它的本机槽；其它出口、同代理的远端槽和本机 GPT 槽不受该 helper 故障影响。批量代理探测限并发；Docker 或监听检查不可用时不据此下发限制。
- 固定代理通过健康探测后，自动清除当前绑定槽上该代理留下的 `proxy_cooldown`，即便代理行早已显示健康。保留手动禁用、调度关、维护锁和确定性限制；不更换出口或回落直连（#1325）。
- 退役旧 telemetry sender 的判定补上 docker CLI 自身的传输错误。1.4.159 用「有数字退出码」作为「脚本真的跑过」的判据，但 docker CLI 在集群桥 socket 不存在或连接被重置时同样以 `exit 1` 退出，与脚本自判失败不可区分，这两种链路故障仍会被报成 `kernel_start_failed`。脚本改为先打印 `kin-retire:ran` 标记，只有「有数字退出码且 stdout 带标记」才算脚本自己的判定；放行时打 warn 日志便于事后追查。维护锁自愈同时收紧为只解除 watchdog 当时看到的那个 tag，期间若有新 cutover 换了 tag 不会被误解锁（#1324）。

## 1.4.159 — 2026-11-19 · 节点链路抖动不再误伤启动与调度

- 启动前退役旧 telemetry sender 时区分「脚本判定」与「传输失败」：数字退出码才算脚本真的跑过、sender 确实没停；没有退出码（链路抖动、超时、spawn 失败）先重试一次，仍无法验证就放行启动并标记 `legacy_telemetry_unverified`。此前控制面重启后的 SSH 抖动窗口会把健康槽报成 `kernel_start_failed`，而容器里根本没有 telemetry 进程。真正卡死的 sender 在链路恢复后的下一次启动仍会确定性失败。
- 内核健康的槽位上，`slot-runtime:` 维护锁超过 10 分钟未释放时由 watchdog 解除。控制面在 cutover 中途重启会把操作级维护锁永久留在槽 json 上，容器和内核之后完全健康，槽却一直「维护中」退出调度，此前只能手工改 json 救回。活体 cutover 全程把 watchdog 挡在外面，解锁只作用于 `slot-runtime:` 这个命名空间，内核安装、迁移和代理 hold 都不受影响（#1320）。

## 1.4.158 — 2026-11-19 · 用量窗口各记各的采样时间

- 5h 与 7d 的 Extra 窗口各自记录 `sampled_at`，只带 7d 头的响应不再让 5h 的旧数字看起来是刚读到的。官方 `/usage` 探测只在真的把读数抄进 Extra 时才刷新共享的 `sampled_at`。
- 过了 reset 的 Extra 窗口在每次写入时就存成过期（`stale_reason: reset_elapsed`），不再等定时 reconcile；新读数只带 status / reset 时也不会把上一窗口的 utilization 合并进来。
- 窗口档案在 Extra 的 reset 已过时改用官方读数，上一窗口收进 `prev`、新窗口进 `current`；官方那份是「窗口开始后没有网关流量」的残留 100% 时仍然跳过。调度门禁本身不变，过了 reset 的 Extra 一直按 0% 看待（#1312、#1317）。

## 1.4.157 — 2026-11-19 · 槽位伴生浏览器桌面与登录、启动稳定性

- Docker 槽可选开启伴生浏览器桌面：独立容器跑 Xvfb + fluxbox + Chromium + x11vnc，与槽容器共享网络命名空间，浏览器流量因此走槽位自己的出口（同一出口 IP、同一 DNS-over-TCP 重定向）。x11vnc 只监听容器私有 `/tmp` 下的 unix socket，面板经 Engine API 的非 TTY `docker exec socat` 透传 RFB，再由票据 WebSocket 交给 noVNC，不发布任何端口。仅管理员可用；GPT 槽、KVM 槽和 macOS 原生节点不支持。浏览器资料存在命名卷里，重置或删除槽位时一并清除（#1292）。
- 原生登录的凭证确认加 180 秒 deadline，覆盖 exit-code inspect、凭据读取与导入这三个都要过节点链路的步骤。链路挂死时面板给出超时提示并说明去槽位详情核对凭证，不再永远停在「等待确认」。授权链接复制改走 `copyText` 兜底，纯 HTTP 面板（没有 secure context，`navigator.clipboard` 不存在）不再复制失败（#1313）。
- 槽位内核启动前修复空的或无法解析的 `~/.claude/.claude.json`：从 CLI 自己写的最新一份可解析备份还原，保留 `userID` 与 `oauthAccount`。此前这个文件损坏会让 CLI 无限重启、内核切换一直挂住。文件健康、缺失、是符号链接或刚被写过时一律不动，没有可用备份时什么都不写（#1308）。
- 来宾 `kin-kernel` 不再因 start-limit-hit 停在 failed。许可还在投送时内核会快速退出，systemd 默认的 5 次 / 10 秒配上 `RestartSec=2` 会在约 8 秒后放弃，之后许可到位也不会把内核拉起来；单元加 `StartLimitIntervalSec=0`，按 `RestartSec` 一直重试（#1309）。
- 发往 CRAG 的请求移除 Claude Code 2.1.325+ 每轮都会带的 `diagnostics` 字段。CRAG 内置的 Claude Code 早于这个字段，带上会把整个请求以 400 `unsupported request field` 拒掉，而该字段只是请求可选的缓存诊断（#1306）。
- 锁定 `payload-2026.11.19-oauth-config` 的 `kin-oauth-auth` 与 `kin-worker`，其余锁定载荷不变（#1301）。

## 1.4.156 — 2026-11-19 · 已关闭订单收进折叠历史

- CRAG 订阅页的订单列表按状态分流：进行中的订单保留完整详情行，已取消和已过期的收进可展开的「已关闭订单」折叠区，并标明笔数。此前所有订单平铺同等高度，关闭很久的订单会一直压着买家正在等付款的那一笔。折叠区用原生 `details`，内容始终在 DOM 里，页面内搜索和读屏都能拿到。全部订单都已关闭时，空状态改为提示已关闭订单在下方，不再显示「还没有订阅订单」。
- 修正 1.4.155 放开取消条件后过时的面板文案：取消按钮由「取消预留订单」改为「取消订单」，确认框说明未支付订单会在核对商城状态后关闭、已支付不会被取消，并删掉「仅尚未发送至商城的预留订单可取消」这条已不成立的提示（#1304）。

## 1.4.155 — 2026-11-19 · 未支付订单自动过期与手动取消

- 已提交给商城但未支付的 CRAG 订单现在可以在面板取消。`reserved`（下单请求没拿到支付表单，买家从未收到支付链接）直接关闭，商城不可用时也能清理；`pending`（支付链接有效）先向商城复核，仍未支付才关闭，已支付的返回 `shop_order_paid` 并拒绝取消。此前只有未发给商城的订单可取消，导致失败的下单留下的订单永久堆积在历史里。
- 未支付的订单在下单 30 分钟后自动关闭：每分钟核对一条，`pending` 订单先向商城复核，迟到的付款会被回写为已支付并保留订单。关闭记录在新的 `closed_at` 列，不改写订单真实的派发与支付状态；商城协议本身没有过期或取消的概念，也没有取消端点，所以这个判定只能在本地做。

## 1.4.154 — 2026-11-19 · OAuth Cookie 桥接与 CRAG 3.1.7

- Cookie 导入改为在 `kin-worker` 内铸造 session code（经 Chrome-TLS 桥），普通 fetch 会被上游以 `missing_client_attestation` 拒绝。helper 新增可选输入 `worker_config_path`，guest 槽继续走 `KERNEL_CONFIG`；缺少新 `kin-worker` 时明确报错，不再静默降级（#1297）。
- Setup Token 粘贴码改为铸造一年期 `user:inference` 票据，与保留刷新票据的账号转换区分；换票后续按原生客户端链路（profile → eval → roles → first_token_date → eval → bootstrap），不再写 Grove。授权链接的 scope 同步收窄为 `user:inference`（#1297）。
- 内核载荷升级到 CRAG 3.1.7（标准签名包，授权与产品密钥不变），并更新 `kin-oauth-auth` 与 `kin-worker` 的锁定大小和 SHA-256；`kin-egress` 等其余锁定载荷不变（#1297）。
- 原生 handoff 的 realtime 在第一个可见工具字节之前提交当前槽，然后按到达顺序放出工具 start 和每一段 `input_json_delta`。`verified` 仍扣到 EOF。参数到 EOF 不是完整 JSON object 时返回错误，不补成成功 `tool_use`，已提交的流不换槽（#1296）。

## 1.4.153 — 2026-11-19 · CRAG 域名切换与回调兼容

- 后续版本的 CRAG 商城、设备激活和宿主订阅请求改指向 `https://www.vm2api.org`。源站继续同时接受 `crag.fkcodex.com`。
- 商城 checkout 回复的 `notify_url` 与 `return_url` 接受新旧两个源站域名，但两者必须同源；混用新旧域名的回复仍按无效回复拒绝。

## 1.4.152 — 2026-11-19 · 内核多版本缓存与调度状态修正

- 内核缓存可同时保留多个版本：每个版本（CRAG 按 `payload_tag`，cli-node 按 tag）留一份，最多 6 个，当前版本不会被清理。此前只留当前和上一份，想让不同槽位跑不同版本就得反复重新下载。新增 `GET /api/panel/kernels/cached?kernel=crag` 列出本机已缓存的版本，`POST /api/panel/kernels/select {kernel, tag}` 把安装用的当前版本切到已缓存的包，不重新下载；安装进行中拒绝切换。已安装的槽位各自持有内核副本，切换或清理缓存不影响运行中的槽位（#1269）。
- 管理员持有的托管 key 也可用 `x-kin-vm` 指定槽位，运维测试流量因此能在用量日志里带上用户；其他调用方的该请求头继续忽略。钉槽不放宽这把 key 能触达的范围，客户端闸门、归属和 key 作用域都不变（#1271）。
- 已记录的不可调度失败（凭据吊销、组织停用等）优先于运维的「调度关」显示，死槽不再伪装成等待重新开启的健康槽位；运维的关闭意图仍然保留（#1270）。
- 面板升级脚本的健康探针按速率限制节流，遇 HTTP 429 读取 `Retry-After` 退避重试，最多三次；需要等待超过 30 秒时直接报错而不是无限等待（#1275）。
- 「订阅 CRAG」页头和套餐预览画布都显示 Telegram 群入口，徽标链接到 https://t.me/vm2api。免登录购买页同样显示（#1280）。
- CRAG 3.1.7 签名载荷与其他锁定二进制载荷不变。

## 1.4.151 — 2026-11-19 · OAuth 换票与 CRAG 3.1.7

- Cookie 导入和粘贴授权码共用换票后的账号资料、角色及客户端初始化流程；后续资料读取失败不丢弃已换到的票据（`a1e77411`）。
- 锁定新版 `kin-oauth-auth` 到 `payload-2026.11.19-oauth-eval`，使控制面与槽内 helper 使用同一契约（#1286）。
- 内核页默认下载 CRAG 3.1.7 标准签名包，保留原授权。原生 TUI 固定使用 `cli` 入口，不自动替换已安装的内核（#1288）。

## 1.4.150 — 2026-11-19 · OAuth Setup Token 与原生 Claude 初始化

- Setup Token 粘贴码按原生 CLI 契约申请一年期 `user:inference`，与保留刷新票据的账号转换区分。授权来源拒绝、换票限流和出口拒绝显示不同提示（#1283）。
- 官方初始化只在原生 Claude Code 且磁盘凭据有效时运行；CRAG 补齐原生 CLI 实际读取的引导配置，保留已有槽位身份（#1283）。
- 更新 `kin-oauth-auth` 锁定载荷；CRAG 3.1.6 及其他附件保持不变，无需 `wrap-cli/sync`。

## 1.4.149 — 2026-11-19 · Claude 槽位 OAuth 读取修复

- 原子修复 Claude 槽位的 `.credentials.json` 相对软链接，继续读取面板保存的 `credentials.json`。本地 OAuth 凭据无法加载时，不向该槽位派发推理（#1278）。
- 拦截槽位返回的 `NO_ACCOUNT`，尚未输出且允许切槽时改用其他槽位；无可用槽位时返回通用 `503 pool_unavailable`。不重放已开始输出的请求（#1278）。
- CRAG 3.1.6 与其他锁定二进制载荷不变。

## 1.4.148 — 2026-11-19 · OAuth helper 载荷更新

- 更新 `kin-oauth-auth` 的锁定大小和 SHA-256，匹配已更新的 OAuth 载荷附件；Setup Token 首次授权使用 `https://claude.ai` 作为来源。保留 `1.4.147` 的 WARP 修复；CRAG 3.1.6 和其他二进制不变。
- GitHub Actions 缓存导出失败不再阻止镜像发布；载荷校验、镜像构建及推送仍须通过。

## 1.4.147 — 2026-11-19 · WARP 内核安装与 CRAG 回滚兼容

- WARP 一键安装在后台执行，面板按任务 ID 查询逐槽结果。连接短暂中断时只重试查询；无法确认当前槽结果时暂停后续槽位，不重复提交安装（#1272）。
- CRAG 升级回滚后，以认证和就绪状态验证按需进程池；健康空闲时不再因 `cli_pid=0` 被误判并再次停机（#1272）。
- 调度策略面板增加「临近重置优先」开关，可管理已有的周额度重置优先策略，不改变手动档位（#1264）。
- CRAG 3.1.6 签名载荷及其他二进制载荷不变。

## 1.4.146 — 2026-11-18 · Codex 请求兼容与遥测开关

- Codex Responses 请求保留指定工具和允许工具列表里的命名空间，移除上游不支持的顶层 `max_completion_tokens`，不修改工具参数 schema（#1266）。
- 保留 `response.incomplete` 及上游停止原因，不再用 token 用量判断流是否正常收尾。兼容接口将输出上限和内容过滤映射为对应的停止原因（#1266）。
- 遥测设置新增「新建槽默认开启」，默认关闭。打开并保存会同时开启现有 Claude 槽的遥测；关闭只影响后续新建槽。面板会报告策略下发失败的槽位（#1265）。
- CRAG 3.1.6 签名载荷及其他二进制载荷不变。

## 1.4.145 — 2026-11-18 · 槽位 OAuth helper 更新

- 更新 `kin-oauth-auth` 和控制面调用契约。普通授权码与 Cookie 导入使用 OAuth profile，`setup-token` 使用独立 profile；换票仍走槽位绑定的出口（#1259）。
- CI 对 OAuth 代码或锁定载荷变更运行真实二进制契约测试，验证 PKCE、回调 state、Cookie 导入和设置确认。CRAG 3.1.6 和其他载荷不变。

## 1.4.144 — 2026-11-18 · 出口热加载、DNS 缓存与调度策略

- 流已开始但上游无法正常收尾时，返回可重试的 `rate_limit_error`，日志保留真实截断原因（#1247）。
- `kin-egress` 限制在途 UDP DNS 查询；代理和 DNS 配置可通过 `SIGHUP` 热加载，已建立连接不受影响（#1247）。DNS 正缓存过期后可先回旧值并限量后台刷新；负缓存到期即重新查询，切换配置不会沿用上一份配置的缓存（#1248）。从旧版本升级时，首次替换出口 helper 可能短暂中断旧连接。
- Gemini 宿主控制接口与模型列表兼容 Python 3.8，保留原有路径和模型名处理行为（#1249）。
- 系统提示词改写规则不再把 Claude Code 自带 skill 的普通说明当作改写指令。命中只拦截本次请求，不强制封禁设备或会话，日志不记录命中前后的请求正文（#1251）。
- 新增 `routing.pool.reset_priority`，默认继续按周额度重置时间排序；关闭后自动档位统一为 1，手动档位仍优先（#1252）。
- CRAG 3.1.6 签名载荷与其他槽内核 / CLI 不变；无需 `wrap-cli/sync`。

## 1.4.143 — 2026-11-18 · CRAG 3.1.6 原生遥测

- CRAG 签名标准载荷更新至 3.1.6。沿用槽位遥测开关，默认关闭；可通过 `CRAG_NATIVE_TELEMETRY_ALLOWLIST` 限定官方 Claude Code 上传的事件与字段。不自动切换运行槽位。

## 1.4.142 — 2026-11-18 · 安装升级失败可恢复、本地排队 529 可区分

- 一键安装与升级在 `compose pull` 失败时还原 `.env` 的 `VM2API_IMAGE_TAG`。此前目标 tag 先写入 `.env` 再拉镜像，拉取失败直接退出，`.env` 指向一个不存在的镜像，下一次 `compose up` 起不来控制面。
- 托管 CRAG 内核的本地队列满或排队超时，仍按 529 `pool_overloaded` 返回，但 `error.details` 标明 `{source: "local_kernel_queue", reason}`，客户端和日志能把本机内核排队与上游过载区分开。
- 本版不改变上游计费策略。

## 1.4.141 — 2026-11-18 · CRAG 重装热修

- 修复 CRAG 内核重装必定失败：CRAG v2 进程池在 prewarm 关闭时按需拉起 Claude 进程，空闲健康时上报 `cli_pid: 0`，安装的就绪判定却要求常驻进程，于是内核已健康监听也判 `kernel_start_failed`。进程池模式下不再要求常驻进程。
- 槽位内存按 VM 上配置的席位数定档。此前只按账号档位查表（Pro 一律按 5 席定 2g），忽略面板里配的席位数，配 2 席的槽位在小内存宿主上被要求 2g 而触发 `host_memory_exhausted`。未单独配置时，档位表也不超过全局席位设置。
- 内核安装支持后台执行与强制取消：`POST /api/panel/kernels/install` 加 `background: true` 立即返回；`POST /api/panel/kernels/install/cancel` 强制取消单个 VM 的安装，立即释放同类内核的安装占用，已停机的槽位保持维护状态等待检查。内核页安装进度加「强制取消」按钮。此前安装请求经代理超时后服务端仍在跑，其他 VM 重装一直报「正在重装同类内核」。
- 本版不改变上游计费策略。

## 1.4.140 — 2026-11-18 · CRAG 订阅页收敛为两个数字

- CRAG 订阅与授权界面只展示两个数字：「使用中的槽位」和「充值可用槽位」，满了继续充值即可。此前同一个量在界面上有四个叫法（「剩余可用槽位」「剩余可绑定槽位」「订阅槽位额度」「宿主机应用锁额度」），其中两个还同屏相邻显示；「CRAG 运行数」「当前 VM 总数」「运行中的订阅槽」三个重复计数和「待回收绑定」一并移除，回收流程本身不变。订阅到期时间此前有数据但完全没显示，现在补上，到期前 7 天显示剩余天数。
- 「使用中的槽位」只统计**真正在运行调度**的 CRAG 内核，与额度强制逻辑同源（`runtime.host_running_vms`）；关闭调度的、没有有效凭证的都不计入。此前曾用「可用槽位」反推，那个数来自绑定与席位，与真正卡住请求的数不是一回事，照着它充值可能白充。切换 VM 内核到 CRAG 不受额度限制，可随意切换，只有真正要调度时才需要槽位凭证。
- 宿主订阅（按槽位计）与设备授权（按机器码）在界面上分开呈现，并说明设备注册码不占用订阅槽位；本槽授权里的「槽位 N」改称「绑定编号 N」，它是席位编号而不是额度。兑换失败文案按错误码归一到单一来源，三类冲突措辞可区分（订阅码已在其他宿主机兑换 / 设备码已绑定另一台设备 / 内核版本冲突），此前两处面板各写一份、同一个错误码措辞不一致。
- 开发与发布分工落到 CI：日常集成在 `dev`、发布从 `main`，`ci` 对两条分支的 PR 都跑；`release` 增加校验，tag 必须指向 `main` 上的提交，避免从旧基线打出发版 tag。清理 3 个一次性的 `oneshot-*-226` 工作流。
- 本版不改变上游计费策略，也不改变 CRAG 额度的强制规则。

## 1.4.139 — 2026-11-18 · 连续会话固定账号与 Antigravity 接入

- 延续的对话固定在它首次落到的账号上：`keep_session_home` 下 home 槽位忙时等待而不是溢出到别的账号，只有模型门禁挡住时才借用其他账号，并且保留会话 pin，门禁解除后回到原账号。
- 新增可选 `pool.fable_requires_max`，开启后 Fable 不落 Pro 账号，面板在非 Max 槽位显示「仅 Max」；该门禁先于按账号的 Fable 拒绝上报。需要 usage credits 的账号把 Fable 停放并在面板标注，failover 用尽时返回上游那个 usage-credits 429 而不是通用错误，限额查询的 Fable hop 也记录同一标记。
- 第三方客户端的 system prompt 搬进首条 user 消息（绑定 `claude_code_only`），避免触发上游的第三方限制；搬动时保留缓存标记，CRAG 的 system 投影一并重定位，合并前导指令前先规范化 system 文本块。
- 上游「Third-party apps now draw from your extra usage…」和「no third-party apps allowed」（HTTP 400/503）单独归类为 `third_party_client`：客户端收到 400 `invalid_request_error`，文案为中性说明，`details.upstream_message` 保留原文，请求日志 `error_code` 记为 `third_party_client`。主修复是 #1208（把第三方 system 搬进首条 user，避免触发）；这里只管漏网时的归类和兜底。不再报成 `refusal_guard`「usage policy」，不写拒答缓存、不封会话或设备（取代 #842 的缓存和 1.4.131 的会话封锁），不换号、不冷却槽位，请求日志归「请求格式」、不计 SLA 失败；历史上记成 `refusal_guard` 的同类行也按「请求格式」统计。
- 上游拒答会彻底结束调用方会话，但 auto-mode 分类器自己的拒答不触发结束；SSE 的拒答细节保留在分类器诊断里。
- 池内每个账号都回 429 时，返回上游那个 429，不再折成通用 502。
- 只含 thinking 的 `max_tokens` 响应返回 200，不再被 CRAG 判成空内容 502；realtime commit 之后该值能恢复。
- 接入 Gemini Antigravity：原生文本流适配器、面板展示共享额度与使用比例、宿主启动修复并把载荷故障与出口故障分开上报，导入页和 VM 页显示启动被阻塞的原因。
- 内核页默认拉取 CRAG `3.1.5` 标准签名包：普通请求与认证分类请求保留调用方的 system 文本块和缓存标记。沿用 `3.1.4` 的授权身份及官方 Claude Code `2.1.321`；旧版仍可选，本次不自动重装运行槽位。
- CRAG 买家订阅页按目录声明的 `presentation.layout` 排版，代理层透传该字段，`/crag-preview` 声明 `layout-1` 并消费布局草稿；`layout` 缺失按缺省排版处理，与 crag-auth 语义对齐。推荐角标回传改走父页真正读取的 edit 通道。
- OAuth 换票按使用点解析当前 VM 的代理出口，UA 跟随 `OFFICIAL_CLI_VERSION` 并统一 cli 入口，版本取 CRAG 原生入口锁定的那个；宿主与槽内 CLI 不再重复消费同一个 refresh token。
- 集群与槽位运维：节点不可达时可强制删除槽位，不再和「移除节点」互相卡死；旧来宾内核服务停机不再删除 `slot.env`，切 CRAG 时就地修复；出口以进程方式启停时清理容器方式遗留的 `kin-cp-egress`；槽位重新分配后清理过期的 VM 选择；引导流程未完成前已授权页面可访问。
- 发布流水线的 `vX.Y.Z` 与 `latest` 镜像 tag 只要 amd64 推成功就发布：ARM64 job 失败时降级为 amd64 单架构并留 warning，不再因为 ARM64 冒烟测试挂掉就整段跳过，导致这两个 tag 长期停在旧版本（v1.4.131~v1.4.138 就都没有裸 tag、`latest` 停在 v1.4.130）。ARM64 主机继续拉 `-arm64` 单架构 tag，一键脚本和面板不受影响。
- ARM64 发布门禁不再在 qemu 下执行 x86 CLI，只校验 ELF；该调用只服务 `docs/ARM64.md` 支持矩阵里未验证的 Codex / KVM / 远程 slot，本机 Docker 的 Claude slot 走原生 overlay 不受影响。
- 本版不改变上游计费策略。

## 1.4.138 — 2026-11-18 · OpenAI 模型目录 6.2 系列默认暴露

- 静态回退目录补齐 `gpt-6.2-astra` 与 `gpt-6.2-sol` 并默认启用，`GET /v1/models` 开箱即对外列出；两款在模型页同样默认可调度。
- 同步发现的新 ID 改为按回退目录决定默认开关：目录内的 ID 经账号 `/backend-api/codex/models` 确认后立即可调度，目录外的陌生 ID 仍默认关闭、等管理员启用。
- `gpt_model_policy` 新增 `seed_version`，对已同步过的实例一次性补齐新增代次。迁移只补该代次列出的 ID，不整体合并回退目录，避免复活上游已下线的旧型号；已存在的行保留上游 catalog 事实，只校正开关。升级后若不想暴露 6.2，在模型页关闭即永久生效。
- 目录客户端 `auto` 解析失败时的兜底版本跟随官方发布更新到 `0.169.0`，不再用过期版本向上游查询可见模型。内核出站身份与自定义 UA 不变。
- 6.2 两款尚无官方公布价目，内置价表不臆造，其用量按未计价处理。
- 沿用现有签名载荷，无需 `wrap-cli/sync` 或重装槽位；本版不改变上游计费策略。

## 1.4.137 — 2026-11-18 · Claude 入口工具历史兼容

- `/v1/messages` 转换混入的 Chat 工具调用及结果，保留原生内容块。`/v1/responses` 支持 Codex 动态工具声明，并在不跨消息和缓存边界时归并交错的并行工具历史；无法转换时返回具体字段错误。
- CRAG 面板复用已校验的入站结构，减少重复转换和冗余请求头（#1201）。
- 沿用现有签名载荷，无需 `wrap-cli/sync` 或重装槽位；本版不改变上游计费策略。

## 1.4.136 — 2026-11-17 · CRAG thinking 采样参数修复

- CRAG 在确定 thinking 模式后再校准采样参数：启用 thinking 或使用 adaptive 时将 `temperature` 设为 `1`，移除 `top_p` 和 `top_k`；关闭 thinking 时保留原值。修复最简 Messages 请求因采样参数不兼容返回 400 的问题。
- 沿用现有签名载荷；只需更新控制面，无需 `wrap-cli/sync` 或重装槽位。

## 1.4.135 — 2026-11-17 · Claude 托管工具与 CRAG 请求兼容

- Claude Messages、OpenAI Chat Completions 和 Responses 转发至 Claude 时保留受支持的托管工具定义；只无损转换根级工具 schema，无法转换时返回具体字段错误。
- CRAG 按运行时能力处理托管工具；`zero` 模式直接传递结构化 `system`。运行时不支持时在本地返回错误，不执行请求或轮换账号。
- 沿用签名载荷，无需 `wrap-cli/sync` 或重装槽位；本版不改变上游计费策略。

## 1.4.134 — 2026-11-17 · CRAG 订阅准入与开槽切核修复

- 解除 `sync-pending` 对整机有效宿主订阅和已购 CRAG 槽位的连坐失效，修复 4xx 拒绝或跨订单中断后遗留永久同步锁的问题，并在切换/兑换过程中不再无差别阻断运行中的 KVM 槽位。
- 无论通过何种购买方式或兑换路径获得订阅，本地订阅权益与运行额度均正常计算；纳入未发送订单取消、已登记 VM 计数及订阅页统一展示。
- 开槽、导入与切换推理内核到 CRAG 不再受前置单槽授权拦截；仅当运行中的宿主订阅 CRAG 槽位达到上限时阻止新增启动，且自动回收停机、已切回 cli-node 或已孤立的占位，不暂停已在运行的已购服务。
- 拆分设备码 `payload_key_conflict` 与 `license_redeem_conflict`，并在槽位未物化独立安装包时回落使用宿主共享包。
- 沿用现有签名载荷，不需要 `wrap-cli/sync` 或重装 CRAG 槽。控制面与面板需更新到本版。

## 1.4.133 — 2026-11-17 · CRAG 面板与 Responses 续轮

- 面板为原生 CRAG 规范化内嵌 `image_url`（含工具结果），保留内容顺序和缓存标记；无法保真的输入在面板返回 400。合规长历史由 4 次重建降为 1 次重建加 3 次校验复用。
- 删除 CRAG 槽、单槽或批量切回 cli-node、以及内核安装都会释放宿主订阅席位，避免已删除或已切走的槽继续占用名册。
- 面板可开关 CRAG 原生遥测：停机槽只发布设置；需要生效时先排空，再重启内核并恢复原调度。区分已生效和已验证上传。非 CRAG 槽的发送状态与日志展示不变。
- `/v1/responses` 转 Claude 时保留调用方工具的 `eager_input_streaming`，恢复消息级 `cache_control`，中途 developer 消息的缓存断点留在原位。
- 调度原因表补上 `license_crag_host_over_quota`（受限 · 宿主订阅满额）。
- 修复 KVM 来宾内核退出时误删 `/run/kin-guest/slot.env`、导致已校验的 CRAG 许可同步返回 403 的问题。已有来宾需更新 `kin-kernel.service` 并从原 seed 重新运行 `kin-guest-setup.service` 后再同步；无需重置虚拟机或重新签发许可。
- 沿用现有签名载荷，不需要 `wrap-cli/sync` 或重装 CRAG 槽。控制面与面板需更新到本版。

## 1.4.132 — 2026-11-17 · 已安装 CRAG 槽更新

- 宿主订阅满额时，正在运行的原 CRAG 槽仍可更新，不因运行额度拒绝。
- 候选安装失败后，只有旧版本重新启动并通过鉴权健康检查才恢复运行；未验证时保持停止并保留回滚包。
- 订阅状态暂时读不到时，在停槽前返回明确错误。沿用现有签名载荷，不需要 `wrap-cli/sync` 或重装槽位。

## 1.4.131 — 2026-11-17 · Codex 调用 Claude 协议修复

- `/v1/responses` 支持已获授权的 Claude 模型。控制面在派发给 CRAG 或 cli-node 前转换并校验结构化 Messages，按 `call_id` 配对工具历史，输出转换回 Responses JSON 或 SSE。无法转换的请求在本地报错，不把上游计费拒绝当作转换失败。
- CRAG 保留调用方工具名、系统提示分块与缓存断点，避免重复改写影响续轮。
- 纳入主线的 CRAG 订阅兼容与调度修复、风险审计系统提示改写开关、用量拒绝的会话级处理及官方客户端限制的明确报错。
- 载荷 [payload-2026.11.17-cli-node-321](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.17-cli-node-321) 将 cli-node 换为 2.1.321 UPX 5.0.2 `--best --lzma`（31005108 字节，`f6c3744dda01f756049360113607d2bd9a25911de0fdaf30fe9bb1a1918a6788`）；其余附件沿用现有固定载荷。仅当现有 cli-node 槽的程序摘要不一致时需要 `wrap-cli/sync`，无需重装 CRAG 槽。

## 1.4.130 — 2026-11-17 · Gemini 宿主账号与专用密钥

- 在 VM 列表和机架管理 Gemini 宿主账号，分开显示授权与运行状态。导入仍不创建 VM 或槽位。
- 新增 Gemini 专用 API Key，与 Claude、Codex 等调用范围隔离；Gemini 推理和计费仍未开放。

## 1.4.129 — 2026-11-17 · 会话粘性调度修复

- Claude 与 Codex 的有效会话绑定优先于调度等级和权重。调高其他 VM 的等级或权重不再迁移续轮；新会话及失去粘性后的重选仍按等级和选槽策略分配。
- Claude 已排队的续轮继续等待原 VM，保留出站会话身份。额度退水、不可调度及粘性等待超时仍按原规则处理。
- 纳入风险审计页面拆分（#1171）：前置拦截、Jev 分判定和运行状态分别展示。沿用现有签名载荷，不重装槽内核。

## 1.4.128 — 2026-11-17 · Gemini 授权启动修复

- 修复 Ubuntu 22.04 等宿主上的 Gemini Google 授权启动失败：使用兼容的 nftables 优先级，在 Docker 默认禁止转发时临时放行当前环境到绑定 SOCKS5 节点的连接，授权结束后清理规则，不开放直连。
- 纳入主线已合并的 CRAG 外部 thinking 签名错误修复（#1149）与集群 SSH 暂断时保留已有 VM 推理会话的修复（#1168）。
- 沿用现有签名载荷，不需要 `wrap-cli/sync` 或重装槽位；已启用 Gemini 的宿主需更新宿主脚本。Google 同意与换票仍需账号持有人完成，Gemini 对外推理及计费保持关闭。

## 1.4.127 — 2026-11-17 · Gemini 导入与宿主环境

- 「导入 → Gemini」支持 Google OAuth 授权码、回调链接及 Gemini API Key。可刷新上游返回的账号、项目、订阅、模型、配额和 Credits；API Key 模式只读取模型，不把未返回的数据显示为零。
- 「虚拟机」页独立展示 Gemini 宿主环境、出口节点、授权状态、载荷版本及可读数据。环境不创建 VM 或槽位，也不加入 VM 调度。
- 修复宿主服务必须先安装载荷才能监听的问题。启用服务后，首次创建环境自动验证并安装本机可信签名载荷；面板区分服务未连接、缺少安装源和验签失败。默认 Compose 配置接入宿主 socket。
- Gemini 预览仅支持 Linux amd64 宿主，需管理员启用服务并独立配置可信公钥及载荷来源；本版不附带 Gemini 二进制或签名包。真实 Google 换票、自动续票和推理未验收，对外推理和计费仍关闭。详见 [Gemini 宿主机安装说明](docs/gemini-host.md)。
- 本版也纳入已合并的本机 KVM 槽授权同步与许可保护修复（#1134）；沿用现有签名载荷，不自动更换已安装的槽内核。

## 1.4.126 — 2026-11-17 · API 渠道与调度修复

- 修复 API 页面模型目录持续触发重渲染的问题。
- API 渠道获取的模型按渠道写入 SQLite；刷新已保存渠道后重启仍可用。
- API 直连密钥可绑定指定渠道，列模型和推理均不切换到其他渠道。已有未绑定密钥仍按原协议范围调度。
- 限制单次请求的账号切换次数，遇到连续无配额证据的 429 时停止换号（#1165）；可选会话亲和优先，让已存在的会话继续使用原槽位（#1112）。
- 修复 KVM 官方 Claude Code 初装等前台命令被 runner 固定 8 秒超时提前截断、误报 `guest ssh unavailable` 的问题。前台命令遵循调用方时限，保留 SSH 建连超时与后台启动保护；启动超时保留退出码 `124`。需更新并部署 `kin-kvm` runner，单独升级控制面不生效。
- 修复使用 CRAG 宿主订阅的 Docker 槽在重装后因旧容器缺少授权挂载而无法启动的问题。启动已停止且缺少正确授权挂载的槽时重建容器，保留槽数据、设备身份和已有授权。
- CRAG 宿主订阅按同时运行的槽位准入；同一槽切换现行官方版本沿用已有许可，满额无需多占一槽。面板不再让用户选择重签或授权版；需要新绑定时由后端核验，旧密钥不自动迁移。
- Codex WebSocket 优先传输遵守槽位出口代理配置；握手重试与 HTTP 回退不绕过代理（#1091）。
- Rust kin-kernel 流式队列满时暂停读取 CLI 输出，继续按序发送；短时突发不再导致整轮输出中断（#968）。
- Claude 槽位的列表、机架、用量弹窗和详情页新增「主动查询」，管理员及槽位属主可手动刷新官方额度；复用槽位凭证及出口，不发送模型探测请求。同槽位并发查询合并，遵守官方 429 退避，失败明确报错。
- 集群节点连上后预建槽位镜像，镜像尚未就绪时不自动选择该节点（#1147）；前端按需加载终端和图表组件（#1125）。

## 1.4.125 — 2026-11-17 · 风险策略选项与 CRAG 3.1.4

- 风险审计可从现有账号池、API 渠道和模型目录搜索降级目标；封禁时长、安全分差和禁用工具支持预设与自定义。
- 裸 429 缺少配额证据时不按额度耗尽处理；改进 CRAG 摘要工具配对、托管内核信任检查和集群节点槽位接入。
- 出厂包与默认下载使用 [CRAG 3.1.4 标准版](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.17-crag-3.1.4)：原生保留内联工具变更及工具历史缓存断点，并过滤混合 assistant 历史中的空签名 thinking。保留既有标准版、旧授权下载与槽位安装，不自动升级或重启。

## 1.4.124 — 2026-11-17 · 风险审计与分级封禁

- 入站先执行硬规则、工具限制与拒答缓存，再将用户消息和附件交给 JEV 判定；支持按分组、路由或模型降级放行。
- 按设备与机器身份合并计次，违规会话单独封锁，设备默认依次封禁 10 分钟、24 小时和永久。未提供完整身份的第三方请求不累计设备封禁。
- 面板显示封禁原因和关联请求日志，单列上游 HTTP 400 并统计降级路由。控制面升级自动应用 SQLite 迁移 `059`，沿用现有签名载荷，无需 `wrap-cli/sync` 或重装槽位内核。

## 1.4.123 — 2026-11-17 · ARM64 部署修复

- ARM64 安装前检查 4K 页、宿主环境、binfmt_misc 与 init 系统；支持 OpenRC 持久恢复 x86 handler。控制面在宿主模拟失效时提示修复，不阻止面板启动。
- ARM64 镜像只保留运行 x86 载荷所需的库，构建时校验依赖。沿用 CRAG 3.1.3 Compact 修复版和旧授权下载选项。

## 1.4.122 — 2026-11-17 · CRAG 自动压缩修复

- 出厂包与默认下载使用 [CRAG 3.1.3 Compact 修复版](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.17-crag-3.1.3)，修复 `/compact` 的上下文传输。保留 3.1.3 原标准版与 3.1.2 旧授权兼容版，不自动重装已安装内核。
- 修复 [#1139](https://github.com/dofastted/vm2api/issues/1139)：CRAG 自动压缩遇到没有限流证据的 `429 rate_limit_error: Error` 时，停止本次请求的调度并返回原状态和错误，不换号、不冷却槽位、不标记额度耗尽。真实限流处理不变。

## 1.4.121 — 2026-11-17 · CRAG 设备购买与 VM 紧凑列表

- 登录页新增「免登录购买 CRAG 订阅」。服务端校验宿主机设备；同一浏览器可进入「查看订单」，支付交付后点「应用到本机」。旧订单入口及管理员续费、槽位绑定权限不变。
- VM 列表使用 38px 紧凑行，固定槽位和打开按钮，支持按表头排序。次要信息默认在悬停、聚焦或展开时显示，也可切换为常显。
- 列表顶部汇总在池、24h 成功率与请求数、7D 花费、席位和排队。支持按页面状态分组，两个显示开关记在浏览器；修复窄屏下健康列和槽位列溢出。
- 沿用 CRAG 3.1.3 标准签名载荷，不自动重装已安装内核。

## 1.4.120 — 2026-11-16 · CRAG 3.1.3 与订阅额度叠加

- 出厂包与标准下载升级到 [CRAG 3.1.3 标准版](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.16-crag-3.1.3)，保留 3.1.2 旧授权兼容版，不自动重装已安装的内核。
- 配合 CRAG Authority schema 12，每张宿主兑换码（含续费码）从核销时独立计时，未到期额度相加，到期只扣该笔。旧签名额度与到期日保留为一笔基线，不追溯历史兑换。
- Docker、KVM 与集群仍共用一个槽位池。控制面到期时刷新签名权益，订阅页只显示一个状态和剩余可绑定槽位数，订单从「订阅 CRAG → 查看订单」进入。

## 1.4.119 — 2026-11-16 · CRAG 订阅统一槽位额度

- 本机与集群的 Docker、KVM 槽位共享宿主兑换后的可用额度，不按 CRAG 版本分池。签发许可时仍校验目标槽位和载荷；同槽换签不重复扣额。
- 修复 KVM 来宾不能从共享文件系统读取 CRAG 许可的问题：启动和刷新时将已验证许可同步至来宾本地内存文件系统。
- 订阅面板只显示一个可用状态和剩余槽位数。沿用现有签名载荷，不自动重装已安装的 CRAG 内核。

## 1.4.118 — 2026-11-16 · Gemini 宿主机导入预览

- 管理员可在「导入 → Gemini」管理独立宿主机环境，不创建 VM 或槽位。默认不启用，仅支持原生 Linux amd64 和平台自有 IPv4 SOCKS5 出口。
- 宿主机服务与经发行签名验证的 Gemini 载荷必须单独安装；本版不附带反代二进制、官方 CLI 或凭据。详见 [Gemini 宿主机安装说明](docs/gemini-host.md)。
- 预览不开放 Gemini 对外推理或计费，不声明真实 Google OAuth 换票和刷新已验收。升级不需要 `wrap-cli/sync`，不更换现有内核。

## 1.4.117 — 2026-11-16 · VM 列表健康度与行展开

- VM 列表调度与优先级合成一列，第二行写受限 / 不可调度原因。
- 状态栏改为近 24h 请求成功率与 48 格错误率时间线；无请求不显示健康度，不探测。新增 `GET /api/panel/vms/:id/health`。
- 点行展开明细（请求健康、用量窗口节奏与预计用满、成本拆分），左侧按钮打开详情页；旧列顺序自动迁移。
- 宿主内存紧张 / 告急不再标到同机每个槽位，改在总览宿主列和集群机器表显示；调度准入不变。
- 沿用现有签名载荷，不需要 `wrap-cli/sync`，不重装槽位内核。

## 1.4.116 — 2026-11-16 · 旧槽位订阅兼容

- 修复本机和集群 Linux Docker 旧槽位因 ID 不以 `vm-` 开头而无法绑定 CRAG 订阅、购买激活或恢复订单的问题。保留原槽位 ID、签名包和套餐额度校验。
- 包含主线已合并的 CRAG 历史系统消息折叠修正（#1106）和新建槽位按套餐容量自动布局（#1105）。
- 沿用现有签名载荷，不需要 `wrap-cli/sync`，不重装槽位内核或更新 CRAG Auth。

## 1.4.115 — 2026-11-16 · CRAG 集群槽位订阅绑定

- 本机与集群 Linux Docker 槽可使用当前控制面宿主已激活的订阅和剩余槽位额度。绑定不要求槽位已运行或已切换到 CRAG，不自动启停；同槽重签不重复占用额度。
- 面板显示已用及剩余额度和具体绑定失败原因。本次不改变 KVM 或离线授权，也无需更新 CRAG 内核或鉴权服务。

## 1.4.114 — 2026-11-16 · CRAG 3.1.2 旧授权兼容版

- 内核页的 CRAG 版本选项加入「3.1.2 旧授权兼容版」（`payload-2026.11.16-crag-3.1.2-legacy`），替代 3.0.9 旧离线授权兼容版。该包沿用旧载荷密钥，接受仍有效的 `CRAGU1` 及为该密钥签发的设备许可，并支持可回收宿主名册 `CRAGH2`。
- 依赖旧离线授权的环境升级时须指定 `--crag-version payload-2026.11.16-crag-3.1.2-legacy`；省略时仍拉取最新标准包。

## 1.4.113 — 2026-11-16 · CRAG 重装使用订阅余量

- CRAG 重装不再被面板的旧包授权状态提前拦截。本机 Docker 槽可在确认后用已激活的宿主订阅为目标包申请许可：已有同槽订阅则重签，否则可使用剩余名额。未取得有效许可前不会停机。
- 维持 CRAG 3.1.2 标准包，不改变离线许可校验或 KVM／集群授权。升级控制面不需要 `wrap-cli/sync`，不自动重装槽内核。

## 1.4.112 — 2026-11-16 · CRAG 重装同槽重签

- 内核页分开显示已安装包与下载包的授权。已有有效宿主订阅的本机 Docker 槽，确认重装后可为目标包同槽重签，不额外占用名额；普通绑定不会触发重签。
- 重签许可通过签名、同槽和目标包检查后才停机，不放宽离线授权或 KVM／集群的授权规则。
- CRAG 标准包更新至 3.1.2，保留 3.0.9 旧离线授权兼容下载；面板标题显示应用更新提示。控制面升级不需要 `wrap-cli/sync`，也不会替换槽内已安装的内核。

## 1.4.111 — 2026-11-16 · CRAG 套餐编辑和运行配置

- 加入 CRAG 套餐 Canvas Studio，统一订阅购买卡片与预览样式，保留自动和手动激活流程。
- 面板可配置 CRAG v2 会话席位及预热，运行中的内核空闲后生效；安装和切核时初始化 Claude 配置，保留槽内已有自定义设置。
- 槽内换票使用实际安装的原生 Claude 版本；换票恢复后不会被旧的无可用槽探针结果拦住。按模型能力处理思考和强制工具选择。
- 旧镜像通过面板升级时补齐 CRAG 宿主身份只读挂载。继续使用 CRAG 3.1.1 标准包，不更换已安装的槽内核。

## 1.4.110 — 2026-11-16 · CRAG 订阅页与 3.1.1 标准包

- CRAG 订阅页归组购买和订单操作，区分仅领取兑换码、自动激活和手动激活。
- 本机订阅显示已激活且授权有效的本机 CRAG v2 槽位与到期时间，和运行名额分开统计。
- VM 列表的调度优先级改用适配浅色和深色主题的数字颜色，不再使用背景色块。
- CRAG 出厂包与标准下载选项升级至 [3.1.1 标准版](https://github.com/dofastted/vm2api/releases/tag/payload-2026.11.16-crag-3.1.1)，保留 3.0.9 旧离线授权兼容下载。不自动更换已安装的槽内核。

## 1.4.109 — 2026-11-16 · VM 调度优先级与 CRAG 3.1.0

- VM 列表、详情和调度配置统一显示「调度优先级」，Claude 和 OpenAI 槽均可选择自动或手动优先级。
- CRAG 出厂包与标准下载选项升级至 3.1.0；保留 3.0.9 旧离线授权兼容下载。控制面更新不需要全池 `wrap-cli/sync`，不更改运行中槽的内核。

## 1.4.108 — 2026-11-16

- 修复已知bug
- 优化虚拟机创建、登录与面板操作。

## 1.4.107 — 2026-11-16 · Claude 槽位调度与运行稳定性

- 新建槽位按机器内存和负载余量自动选节点（#1079）；宿主实际内存吃紧时限制新对话，保护已有会话（#1092）。
- 按套餐配置 Docker Claude 槽的容量、内存和进程数上限（#1083）；内核收敛槽数时不杀掉在途会话（#1082）。
- 探活确认健康后清除陈旧的 `runtime_start_failed` 锁（#1078）；原生 Claude 进程退出时换号，不触发账号熔断（#1081）。
- CRAG 重放时将历史 `role: system` 折入用户消息，避免长会话每轮重写缓存（#1093）。

## 1.4.106 — 2026-11-16 · 修复远端 Claude 槽读取旧凭据

- 凭据回拉和定时巡检修复远端 `.credentials.json`，使官方 CLI 和健康检查使用同一个节点凭据文件。链接替换是原子的；巡检不读取令牌、不发起换票、不重启槽。
- 修复位于 vm2api 控制面，不改变 CRAG 版本、授权、签名包或已选择的内核。使用历史 CRAG 包的部署也应更新控制面，单独重新下载内核不能修复凭据分裂。见 [OAuth 凭据生命周期](docs/OAUTH.md)。

## 1.4.105 — 2026-11-16 · CRAG 统一在线兑换

- CRAG [3.0.8 标准版](docs/releases/crag-native-v3.0.8.json)和 [3.0.8 旧离线授权兼容版](docs/releases/crag-native-v3.0.8-legacy.json)修复 Auto 分类请求携带 `metadata` 时返回 400（#1072），以及串行工具回调等待整批结果的互等；不新增终端 stdout 实时流。
- CRAG 在线激活统一接收设备码和宿主订阅码，由 Authority 判别类型；优先使用目标槽已安装的受信签名包及其实际载荷 ID，不按发布版本号或下载缓存的版本拒绝兑换。未装 CRAG 的 Wrap 槽可按待安装包申请设备授权；签名、设备绑定和载荷校验仍保留。
- 记录 [建单、实付、领码及绑定验收](docs/crag-payment-acceptance.md)，区分旧正式版的分步兑换与本版的统一入口（#1085）。
- 槽位 Docker 镜像准备改为异步，避免阻塞控制面事件循环（#1074）。

升级不需要全池 `wrap-cli/sync`，也不会自动重装已运行槽位的 CRAG 内核。

## 1.4.104 — 2026-11-15 · CRAG 套餐只读预览

- CRAG Auth 套餐编辑器可嵌入 `/#/crag-preview` 预览未发布草稿，查看固定套餐、自定义槽位与时长、库存及续费提示。预览只回传卡片选择，不请求面板 API，也不会发布套餐、下单或激活。

## 1.4.103 — 2026-11-15 · CRAG 套餐与激活入口

- 订阅页将自定义槽位数和时长单独展示，与固定套餐和续费分开。
- 订阅页顶部增加手动激活入口；管理员也可在下单前选择新订单的自动激活目标。不改变历史订单和续费的处理方式。

## 1.4.102 — 2026-11-15 · CRAG 联网兑换激活

- 本机 Linux Docker Claude 槽可用普通 CRAG 联网兑换码直接兑换并激活，无需手工复制机器码和注册码；同槽重试保留原授权期限。

## 1.4.101 — 2026-11-15 · CRAG 公开套餐修复

- CRAG 公开套餐查询无需登录；试点凭据不可用时仍显示公开目录，报价、下单和本人订单操作继续要求面板登录。

## 1.4.100 — 2026-11-15 · CRAG 订阅与 3.0.7 双载荷

- VM 详情的编号在关机后可改。列表和机架左侧首行改为平台徽标加编号；去掉「订阅 未知」；有租户时第三行显示「出租中」。类型列的等级和权重由浅到深配色，重置时间用剩余时间条。

- CRAG 买家页按发布顺序优先展示订阅套餐及说明，支持自定义购买范围、独立开关和历史订单；管理员可为新单明确选择自动激活目标，付款与激活状态分开展示，原有手动领码及续费流程保留。
- CRAG 本机 Linux Docker Claude 槽支持 H1 宿主权益与 S1 槽许可双重校验、设备解封和原子绑定；失效、降额或待同步时拒绝新请求，不回退或投影覆盖为旧 U1 授权，保留旧 U1/L1 激活。
- 增加 CRAG 订阅的面板买家订单 API：仅登录本人可查看、重试付款和显式领取兑换码，订单凭据保留在本机后端。
- 主侧栏新增「订阅 CRAG」，显示供应方发布的套餐、付款方式及本人订单，兼容带 `/epay/` 前缀的 EPay 收银台。
- CRAG 套餐目录支持手动刷新、每 25 秒和页面重新聚焦时刷新；收款关闭时可查看公开套餐，但不能创建订单。宿主订阅只支持联网兑换。
- 修复 CRAG 套餐在停售时无法选择的问题。套餐、应用锁额度和价格按行对齐；未开放收款时仍可切换套餐，但不能创建订单。
- 「订阅 CRAG」为管理员显示本机权益状态、到期时间、应用锁总额度与兑换就绪情况；本人订单分别显示建单、付款、发码进度，已发码订单附领码、联网兑换及槽位绑定指引。订单已发码不等于本机已兑换。
- CRAG 买家订单增加服务端核价、原订单恢复付款和管理员续费；续费证明及续费兑换码不交给浏览器。本机 Docker 宿主可在兼容包就绪后显式升级 H2，使用签名名单校验槽许可，并且仅在确认销毁后释放额度，支持安全重试。
- 订阅页支持自定义槽位和自然月、首批剩余名额与折扣码；实付以商户报价为准，库存和优惠次数仅在正式建单时预留。管理员可区分已启用、已占用及可用槽位，续费后刷新到期时间。
- 管理员下单时可明确选择已就绪的本机槽位。后台使用原订单收据确认发码，再为同一宿主和设备兑换及绑定，不要求浏览器保持开启；付款与激活状态分别显示。历史订单及未指定目标的订单仍按原流程手动恢复。自动处理超过 24 小时后可按原单重试；`VM2API_CRAG_SHOP_AUTO_ACTIVATION=0` 可停用自动处理。
- 订阅页管理员可对照本机 CRAG v2 已启用数、总槽数和签名额度；按槽位计数，不按模型调用次数。
- 升级时兼容此前买家订单分支已应用的数据库迁移，保留订单及激活状态，并补齐账号累计用量表。回滚到旧版本需使用升级前的数据库备份。
- 本机已预装可信 CRAG v2 包的未启动槽可作为首次购买的激活目标；已签名的宿主权益和槽许可仍是启动及请求准入条件。新订单会同时固定包载荷，切换包后不会换绑。升级前，请在原控制面、原设备及已核对的原包下处理旧版固定目标订单；若已升级，原订单与付款状态仍保留，但缺少载荷快照的订单会暂停自动激活，由运营核对原单和原目标，不重写指纹或重新收款。

- CRAG [3.0.7 标准版](docs/releases/crag-native-v3.0.7.json)和 [3.0.7 旧离线授权兼容版](docs/releases/crag-native-v3.0.7-legacy.json)均适配超限图片；多图保持顺序并在同一轮提交。两版各自沿用原授权策略。

## 1.4.099 — 2026-11-15 · CRAG 3.0.6 双载荷

- CRAG [3.0.6 默认版](docs/releases/crag-native-v3.0.6.json)和 [3.0.6 旧离线授权兼容版](docs/releases/crag-native-v3.0.6-legacy.json)均修复 `defer_loading`；兼容版不改变有效旧离线授权的到期日。
- 面板保留 `tool_choice` 指定的原生工具名，不再为原生工具误加客户端 MCP 前缀。

## 1.4.098 — 2026-11-15 · WARP 内核版本选择

- WARP 默认拉取最新，可分别下拉选择 cli-node 和 CRAG 历史版本。下载不影响运行中的槽；重装确认绑定已下载的版本，重启并通过健康检查后恢复原调度意图。
- 「内核」页可分别拉取 CRAG 3.0.5 新版与原始签名的旧离线授权兼容版。下载校验完整发行标签、归档摘要和签名；安装确认绑定已下载的发行标签，避免两个同名版本串包。

## 1.4.097 — 2026-11-15 · CRAG 购买订阅与 VM 账号信息

- 主侧栏新增「订阅 CRAG」，可查看和刷新套餐、跟踪本人订单、恢复付款及领取兑换码。供应方未开放收款时仍可浏览套餐，但不能创建订单；本版不恢复已撤回的购买沙箱。
- 管理员可在线兑换宿主订阅并绑定本机 Linux Docker Claude 槽。H1 宿主权益和 S1 槽许可分别校验。升级后旧面板会话需要重新登录才能访问本人订单。
- 恢复官方签名 CRAG 安装包拉取并保留完整验签；新建 VM 时按内核策略初始化原生 Claude 设置，KVM 预装不切换内核。（#1056）
- 面板可对声明 `crag_telemetry_apply_v1` 的运行内核应用并核验遥测启动策略；核验不代表事件上传成功。不支持该能力的内核不会显示已应用。（#1055）
- VM 面板显示账号身份与 OAuth 接入方式；累计用量归属账号，换号不继承上一账号的统计。

本版使用主线已更新的 [CRAG 3.0.5 签名包](docs/releases/crag-native-v3.0.5.json) 和官方 Claude Code 2.1.321。新版包轮换了授权密钥：旧 U1 不适用，旧 L1/S1 须由授权端重签后再重装；更新控制面不会自动完成授权迁移。本次发布不部署，不进行真实付款、槽位重启或切换。

## 1.4.096 — 2026-11-15 · VM 调度优先级修复

- Claude 和 Codex 的新分配、排队唤醒与换槽优先选择最高可用调度等级；该级无 VM 可承接才降级。设备与会话亲和、负载和 Codex 权重仅在同级内比较。
- 保留显式指定的 VM、仍在使用的席位、不可迁移的会话续接和既有准入限制。更新控制面即可启用，沿用现有二进制，不需同步或重装槽内内核。

## 1.4.095 — 2026-11-15 · Claude Code 授权终端

- Claude Code OAuth 默认通过专用弹窗授权：同一窗口提供 VM 原生终端、可复制链接和回调输入，凭证同步后才显示成功。运维终端会检查凭证链接并按需刷新临期 OAuth。

## 1.4.094 — 2026-11-15 · Claude Code 原生 OAuth

- 账号面板的 Claude Code OAuth 由 VM 内 CRAG 包自带的原生 CC 生成链接并处理授权码；保留现有页面及其他授权方式。
- 沿用已发布的 CRAG 3.0.5 签名二进制与 Claude Code 2.1.321。本版不重新构建或更换 CRAG 包；已使用 3.0.5 的槽不需要为这次 OAuth 变更重装内核。

## 1.4.093 — 2026-11-15 · CRAG 3.0.5 与启动错误分类修复

- CRAG 出厂包更新至 3.0.5，使用供应方发布的签名加密包；官方 Claude 及非 CRAG payload 固定项不变。
- 区分 CRAG native 启动失败、普通上游 5xx 与供应商过载（#1042）。本地启动失败保留原始错误，不换号、不冷却，不触发供应商过载熔断；不修改请求整流。

升级：现有 CRAG 槽需按受管流程同步并重载后才使用新内核；发布不会切换内核、启动已关机的槽或变更调度状态。

## 1.4.092 — 2026-11-15 · 集群 CRAG 切核与恢复修复

- CRAG 更新至 3.0.4。
- 已知 bug 修复。
- 修复集群 VM 一键切换 CRAG 在慢 SSH 链路上长时间无响应的问题：远端切核以异步任务提交，页面查询最终就绪结果，不再将长时间文件发布和容器重建绑在单次 HTTP 响应上；重复提交明确返回进行中，失败保留真实错误，重新打开页面可继续查看。
- 修复内核选择已保存但启动失败后，同一目标内核无法再次切换的问题。运行中且因 `runtime_start_failed` 不可调度的槽可重试相同选择，只有就绪成功才清除该运行时故障及请求熔断；保留人工调度关闭、其他限制和关机意图。
- 集群 SFTP 大文件改为有界并行分块写入，避免每 32 KiB 等待一次网络往返；失败先排空已提交的写入，再关闭句柄和清理临时文件，保留原文件、权限及防符号链接替换边界。

升级：更新控制面与前端即可启用异步一键切核及传输修复，无需为本次切核流程修复执行全池 `wrap-cli/sync`。本版同时包含主线已合入的 CRAG 3.0.4 出厂更新，运行中的内核仍须按受管流程同步后才会更新；关机槽不自动启动，人工关闭调度及其他限制保持不变。发布本身不代表已部署到生产环境。

## 1.4.091 — 2026-11-14 · OAuth 换票不再强制要求原生遥测

- 修复旧槽内核不支持原生遥测时，授权链接和 Cookie 换票卡在内核准备阶段、等待超时并重启槽的问题。换票前先只读探测能力；缺少能力或遥测未就绪时，由控制面的 `kin-oauth-auth` 经槽当前绑定的出口完成换票及 bootstrap，不因遥测缺失启动或重启槽。具备能力且遥测就绪的内核继续在槽内换票。
- 换票出口从槽的当前持久绑定读取，不复用过期会话或调用方传入的其他代理；未绑定或被禁止的出口仍拒绝，本地出口与集群节点出口沿用既有解析规则。
- 移除允许空凭据启动时的遥测强制条件，保留内核进程、健康状态与 CLI 存活检查，避免健康旧内核仅因缺少遥测而被重启。

升级：从 1.4.090 更新控制面并重启 Node 即可启用本次修复；前端源码和 pinned payload 不变，无需为此重编或替换内核、CLI、换票二进制，也无需全池 `wrap-cli/sync`。本次本地核心 241 项、定向 151 项测试通过，真实换票二进制配合本地 SOCKS/TLS fixture 验证两种入口；未使用真实账号换票，发布不等于生产部署。

## 1.4.090 — 2026-11-14 · CRAG 默认安装与工具续接修复

- 修复 CRAG 未进入一键默认安装路线：amd64 镜像首次启动自动校验并落地完整签名出厂包，安装/升级不再要求先手动拉取 CRAG；一键流程与 `crag-update` 默认获取供应仓最新正式版，显式 `--crag-version` 仍优先。保留发行公钥校验、槽位内核选择及跳过同步选项，下载失败不会提前报告安装完成；ARM64 明确跳过不支持的 CRAG 包。
- 配套签名加密 CRAG 更新至 2.8.18：修复客户端将相同历史文本在字符串与单个 `text` 块数组间转换时误报 `tool_result history mismatch`。沿用原发行公钥、产品密钥与官方 Claude 2.1.321，不放宽工具归属、历史内容、签名或防重放校验。
- 合并 #1028：本机及集群 KVM 在切到 CRAG 前先完成通用授权投影；单槽或批量投影失败时保留原内核、全局默认及既有调度意图。保留旧 KVM/QEMU 配置兼容和 guest 重启路径，不重建磁盘。
- 合并 #1029 的 KVM guest AppArmor userns 准备逻辑及 #1030 的未绑定代理探活修复，保留管理员安全策略，避免为无绑定代理分配多余 egress 网络。

升级：一键脚本默认获取最新正式版 CRAG，显式版本和跳过选项继续有效；不会因此切换现有槽位内核。运行中的 CRAG 槽需经受管排空、同步及重载切到修复包后才生效，停止的槽不自动开机；其他槽的 kernel/CLI payload 不变，无需全池 `wrap-cli/sync`。不包含独立开发内核或其 PR。

## 1.4.089 — 2026-11-14 · 代理协议切换与集群槽启动提速

- 修复集群 Docker 槽在面板 OAuth 换票时一直转圈：每次启动槽位（换票、恢复服务、看门狗）都会通过 SFTP 整个重传 `kin-worker` 和 `kin-egress`，慢链路节点上约需 90 秒，加上其他准备步骤超过前置代理 100 秒超时，浏览器拿不到结果，而服务端换票其实已经成功。现在先比对节点上已有文件的 SHA-256，内容一致就跳过，只在二进制有变化时重传。
- 代理页「添加代理」新增 SOCKS5 / HTTP 协议切换，未写 `scheme://` 前缀的行按所选协议导入，写了前缀的仍以前缀为准，可混填；导入接口新增 `default_scheme`，非法值返回 400。单个代理的编辑弹窗可在 SOCKS5 与 HTTP 间切换协议（主机、端口、账密不变），按连接变更重载已绑槽位的 worker；详情显示当前协议，本地代理不可改协议。同时修复从库加载的代理改协议后存盘被旧 `protocol` 列覆盖、重启回退原协议的问题。

升级：更新控制面即可。已有代理协议不变，旧数据仍按 SOCKS5；切换协议会重载该代理已绑槽位的 worker。集群节点的 `kin-worker` / `kin-egress` 在内容不变时不再重传，二进制有变化时照常同步。不改 payload 指针，不需要 `wrap-cli/sync`。本次仅合并与发布，不部署、不重启现有槽位。

## 1.4.088 — 2026-11-14 · KVM CRAG 切核与旧槽修复
- 修复 KVM 切换 CRAG 时仍被详情页、单槽策略和批量切核预检拒绝的问题；本机及集群 KVM 沿用 guest 内核重启路径，不因切核重建虚拟机或磁盘，保留人工调度关闭与既有维护限制。
- 放开 KVM 的 CRAG 授权查询和离线通用码激活，继续拒绝设备注册码及 macOS 原生槽；旧 KVM 在 `/wrap` 未记录 CRAG 安装版本时可直接「重装 CRAG」补齐运行包和配置。此修复不改变签名包、授权校验或跨节点迁移范围。
- 新建 Claude KVM 槽预装完整且经过校验的 CRAG 签名加密包和包内官方 Claude，保留当前内核选择，不自动激活授权；本机和集群安装准备拒绝缺失或损坏的 CRAG 包。
- 修复集群 Docker 槽切换到 CRAG 后总被判为启动失败并停止调度：supervisor 未把节点槽的 PID 1 入口 `/opt/kin-live/crag-kernel` 识别为内核，转而在容器内另起节点上并不存在的 `.kin/kin-kernel`，返回 `kernel_mount_missing`；「恢复服务」与看门狗复活走同一路径，同样无法恢复。现与本机槽一致，等待或重启 PID 1 内核，就绪后正常解除 `runtime_start_failed`。

升级：更新控制面后，可在 `/wrap` 对未记录 CRAG 安装版本的旧 KVM 槽执行「重装 CRAG」，补齐运行包、guest 内核入口和配置。沿用 CRAG 2.8.17 与官方 Claude 2.1.321 的既有签名交付物，不改 payload 指针或信任锚。本次仅合并与发布，不部署、不重启现有槽位；真实 KVM guest 启动尚未实测，发布不代表运行中的槽已更新。

## 1.4.087 — 2026-11-14 · 稳定控制面集成与缓存保真

- 保留调用方合法的缓存断点、未填写 TTL 的隐式 5m 和 1h→5m 混合顺序；缺省 TTL 只影响平台新增点，非法后续 1h 才降为 5m。同步钉住的 cli-node 缓存修复产物及配套 ARM64 重建输入，不回退最新云端 payload。（#1023）
- 修复 CRAG 前置协议清洗漏用模型 `max_tokens_cap`：保留上限内的显式调用预算，超限按既有模型策略裁剪，不新增或抬高缺省输出预算。
- 流式心跳和空文本/思考前缀不再提前锁死推理尝试；真正文本、工具调用或有效思考进度仍提交输出，输出后失败不重放。保留 `server_is_overloaded` 的原始错误身份及语义 503，沿用现有重试规则。
- 开启脱敏时传入已保存的完整路由限额，使 mask/restore 按配置的请求大小拒绝超限正文，不因初始化丢失 failover 配置而回落到更大的缺省限额。
- 集成云端已合入的 Pro/Fable 额度展示修复、智能选号的冷启动/流速库存/7d 重置评分修正，以及 Claude 限额按卡重置与 Fable/全量卡区分。（#1022、#1019、#1013）
- 修复集成历史产生的缺失测试导入与缓存断言残留；补充真实 handler/FailoverRunner/socket 的心跳重试与输出后禁止重放回归，以及 routing patch→真实脱敏 helper 的限额回归。日常 CI 与手动完整回归、ARM64 验证分开，发版不能只依据核心 CI。
- Native 继续复用已发布的 CRAG 2.8.17 完整签名加密包和官方 Claude 2.1.321，不重建 Native、不移动旧 tag，也不改变既有授权信任锚。

升级：使用 cli-node 的槽需另行按既有流程同步新 CLI（如 `wrap-cli/sync`）才能激活缓存修复；这会影响对应槽进程。已运行 CRAG 2.8.17 的槽不需因本版更换 Native；仍在 2.8.16 的槽须按 1.4.086 的配套内核说明另行安装激活。手工部署且启用脱敏时保留配套限额协议 helper，Docker 镜像按仓库构建。此轮仅 PR/合并/发布，沿用用户豁免的生产部署门禁；不执行同步、部署、重启、VM/内核安装或真实模型会话，发包不代表运行中槽已更新。

## 1.4.086 — 2026-11-14 · 原生交接与面板整流

- 面板通过 `native_handoff_v1` 能力协商单轮原生交接：使用真实 provider stop/usage，正常输出截断不再经过 CLI 多轮恢复后被报为输出上限 API 错误。原生错误与交付不完整分别保留，缺失或冲突的终态不伪装成功、不自动重放。
- 工具 ID/参数只在权威 `tool_use` 和完整响应验证后交付；refusal 中的客户端工具块由面板抑制，服务端工具记录保留。工具续接仍由内核原有租户、历史、期限和防重放机制管理，不另建面板工具账本，不将真实 410 改为成功。
- 配套发布 CRAG Native 2.8.17 签名加密包，出厂成员与完整归档均按大小和 SHA-256 钉住；保留生产信任锚、官方 Claude 2.1.321 与 1.4.085 的 HTTP 代理 helper 字节。原生 2.8.16 没有该能力，旧槽保留 legacy 路径。
- 新交接模式按调用方回合隔离官方进程，有额外启动开销，不作生产缓存/时延性能声明。发布分支只移植本次修复，不混入其它本地未发布的 TTL 归一化或 TUI 插队改动。

本次仅合并与发布，用户明确豁免生产部署门禁；未部署、未重启、未安装运行中内核、未发起真实模型会话。另行升级时须同时更新面板与受信 2.8.17 内核，排空请求和工具续接，按安装流程激活并核对实际运行摘要与能力；下载包和出厂文件不等于运行中槽已更新。

## 1.4.085 — 2026-11-13 · HTTP 代理出口

- 槽位透明出口支持 HTTP 代理：`kin-egress` 与 `kin-worker` 的 Dialer 接受 `http://`（无端口按 80），按 CONNECT 建隧道，带账密时发 `Proxy-Authorization: Basic`；2xx 成功，407 报认证失败，非 HTTP 响应报 `not an HTTP proxy`。响应头逐字节读到空行为止（上限 16 KiB），避免缓冲吞掉隧道里紧随的数据。`socks5://` 与 `socks5h://` 行为不变，`https://` 及其它协议仍拒绝。
- worker 配置的 `proxy_url` 允许 http scheme，http 不强制写端口；守卫信息由 `refusing SOCKS CONNECT` 改为 `refusing proxy CONNECT`（两种协议共用该路径）。
- 解除 1.4.084 的已知限制：HTTP 代理行现在可以绑定给槽位，绑定后出口不再启动失败。

已部署机升级：本版更新出厂文件 `kin-worker` 与 `kin-egress`（见 [deploy/payload.json](deploy/payload.json)），需随控制面一起更新 payload 并重启 Node。槽内已有选择/缓存仍需排空并经内核安装流程激活，仅换出厂文件不能证明运行中出口已更新。ARM64 原生 helper 由 release 工作流从源码编译，随本版一并生效。

## 1.4.084 — 2026-11-13 · HTTP 代理写入

- 代理池支持写入 HTTP 代理：可粘贴 `http://user:pass@host:port`，或在字段导入时传 `scheme`/`protocol: http`；按协议去重，编辑保留协议，复制地址输出 `http://`。探活走 HTTP CONNECT（Basic 认证，407 报认证错误，非 HTTP 端口报 `not_http_proxy`）。不带协议的 `host:port` 仍默认 SOCKS5；`https://` 及其它协议拒绝。
- 修复 Codex `server_is_overloaded` 在未提交响应前未进入同账号瞬时重试的问题；沿用现有预算，取消、响应已提交或非瞬时错误不重放。（#1004）
- 脱敏 helper 按每次请求的 `failover.max_request_mib` 限额完整读取正文，超限返回不可重试的 413，不再固定截断到 32 MiB；保留在途请求限额快照和热更新后的脱敏映射。更新时须同步重编 `kin-redact`，不支持新限额协议的旧 helper 会明确拒绝启动。（#994）
- 套餐徽章与 Jev 送审范围统一优先使用 profile 核实的套餐，保留套餐来源跨层传递；仅在缺少权威 profile 时使用 OAuth 订阅与 Max 速率档纠正导入默认 Pro，不再按 Fable 用量把 Pro 显示或送审为 Max。（#1008）
- 调度档与官方登录用量推断增加 Pro OAuth 速率档否决，禁止 Fable 用量把 Pro 误升成 Max；profile 仍优先，用量回写不再丢失已核实的 profile 来源。（#1010）
- 控制面启动保留槽 JSON 已有并发记录，仍初始化缺失值并同步账号准入；显式保存路由时才释放旧槽继承锁定，包括并发值恰好与档位相同的情况。（#1009）
- 节点槽后台推送失败后按 1s / 5s / 15s 加抖动限次重试，同槽后续写入仍串行，重试读取最新文件；SSH 指纹不符或认证失败立即停止，仍须操作员处理。（#998）

已知限制：槽位透明出口 `kin-egress` 仍只拨 SOCKS5，本版未改；HTTP 代理行可导入、探活，但绑到槽位后出口会启动失败，暂勿将 HTTP 代理绑定给槽位。

已部署机升级：更新控制面并重启 Node；`kin-redact` 按 #994 说明同步重编。不执行 `wrap-cli/sync`，不切换 CRAG 内核。

## 1.4.083 — 2026-11-13 · Haiku 小预算探针

- Haiku 4.5 无 system/tools/显式 thinking 的 1–64 token 单次短探针显式关闭思考；保留原请求预算、既有输出下限和调用方显式思考选择，不调整普通会话或全局输出上限。
- 面板连接测试与真实健康探针显式选择 thinking：允许关闭的模型发送 disabled，必须 adaptive 的模型保持 adaptive。
- 沿用现有 pinned payload 与 CRAG v2.8.16，不构建、发布或切换新内核。本版仅更新 Node 控制面的请求整流和配套控制台版本。

已部署机升级：只更新控制面并重启 Node；不执行 `wrap-cli/sync`，不改 CRAG 出厂包、下载指针或槽内运行进程。保留配置、凭据、设备授权、人工调度关与停止槽原状态。实际请求结果以部署后的原始 Haiku 探针验收为准。

## 1.4.082 — 2026-11-13

- 修复集群 KVM / Docker 槽更新 CRAG 配置时只切换 `claude_bin`、未补齐节点 `slot-bin` 的问题：先校验并同步完整 CRAG 签名包，再发布配置与 KVM guest 内核入口；包缺失或校验失败时保留节点原配置。
- CRAG 同步逐文件核对 SHA256，不再仅凭 `crag.digest` 跳过；自动补齐缺失或损坏文件，已匹配的二进制保持原位。覆盖配置发布顺序、缺包拒绝、摘要相同但文件缺失或损坏及重复同步回归。
- 沿用 v1.4.081 的 pinned payload 与 CRAG v2.8.16 签名加密包，本版不重新编译或签名内核。

升级：更新控制面后，通过内核页对受影响的集群 KVM 槽执行重装，按既有流程排空、安装、重启并恢复调度。保留账号、授权、设备身份、工作区和 KVM 磁盘；发布本身不代表已更新运行中的槽。

## 1.4.081 — 2026-11-13 · CRAG KVM 适配版

- 支持 Linux amd64 本机与集群 KVM 槽部署 CRAG V2，移除集群启动和内核同步入口的 KVM 限制。
- 发布内核配置时同步 guest 的内核入口，支持首次启动及 cli-node / CRAG 双向更换；内核页对所选 VM 执行安装或重装，排空、替换、重启并通过健康检查后恢复调度，保留手动关闭与凭据限制。
- 本机 `crag-update` 支持 KVM，进入 guest 校验运行中的 memfd 核心摘要；独立脚本仍不更新集群 CRAG 槽，集群请通过内核页选定目标重装。操作说明见 [CRAG KVM 部署与内核更换](docs/crag-kvm.md)。
- 沿用 v1.4.080 的完整 pinned payload 与供应仓 CRAG v2.8.16 签名加密包；本版是 vm2api 部署与生命周期适配，不重新编译或签名 CRAG，不包含 CRAG KVM 跨节点迁移支持。

升级：先更新控制面，保留 `routing.json`、`.env`、`vms/`、`data/`、账号、授权和 KVM 磁盘，再通过内核页对明确选择的 KVM 槽安装或重装。发布或升级控制面本身不代表已切换槽内运行内核。相关离线回归通过；真实硬件 KVM 启动尚未在本轮验收。

## 1.4.080 — 2026-11-13

- CRAG print 的官方 `agent_summary` 旁路在入核前将末条用户消息里继承的工具结果转换为只读上下文，保留正文、图片、错误标记与摘要指令，避免与父请求抢占同一工具续接而出现一条 200 伴随 `409 tool_result replayed`；正常工具续接与真实重复提交的报错行为不变。
- 沿用 v1.4.079 的已校验 pinned payload 与独立 CRAG v2.8.16 供应包；本版不重编或切换内核。

已部署机升级：更新控制面并重启 Node 即可，不必 `wrap-cli/sync`，不安装或重启槽内 CRAG。保留 `routing.json`、`.env`、`vms/`、`data/`、授权、凭据与操作员调度状态；真实重复提交仍由内核拒绝。

## 1.4.079 — 2026-11-13

- 修正 CRAG 版本语义：`crag_release` 使用供应仓独立版本 `v2.8.16`，不再跟随 vm2api 的 `v1.4.x` 应用版本。面板默认 CRAG 拉取始终查询 `dofastted/claude-code`，保留显式 CRAG tag。
- 修正服务器遗留的 CRAG `v1.4.076` 版本指针来源，CRAG 包版本与 vm2api 控制面版本彻底分离。
- 随 Release 携带现有最新正式 CRAG v2.8.16 的完整签名加密包 `crag-v2-licensed-amd64.tar.gz`（SHA256 `52f602bb0e1074dfd2685f69d045cc22590690a9c0cfc1b83ae133d943e4faad`），同步出厂目录并核验 22 项 pinned payload；原样复用供应包，不重新编译或签名，不宣称包含尚未构建的源码修复。
- 控制面更新无需 `wrap-cli/sync`；本次不安装或重启槽内 CRAG。需要切换运行内核时，另按排空与授权校验流程执行。

## 1.4.078 — 2026-11-13

- 同步 CRAG v2.8.16：TUI 正文输入改用会话专属 tmpfs 共享映射、Unix socket commit 和官方原生队列，保留安全页检测、MCP 工具续接、流式输出、取消、超时与 transcript 收件确认。固定绑定官方 Claude Code 2.1.321；未知构建失败关闭，不回退到 PTY 正文输入。
- 发布新的签名加密 `crag-v2-licensed-amd64.tar.gz`，沿用既有发行公钥、授权体系和官方 Claude 2.1.321。升级前仍需排空在途请求和工具续接，并核对运行中的 memfd core 摘要。

- 面板最终请求按实际目标内核分别收口：cli-node 不接收 CRAG 控制，原生 CRAG 不接收 wrap compact 控制；移除 body 内的 envelope 私有字段，预构造 Messages 请求也不能绕过。非法内容结构和清洗后空消息在写 socket 前返回 400，不重试、不执行上游。
- 工具续接冲突和过期保留内核原生 409 / 410，不再被统一映射成 400；保持历史、工具 ID、thinking 签名及防重放状态不变。PTY 粘贴渲染超时仍按原生编辑器故障处理，不声称前置字段清洗可消除此类超时。
- Claude Code OAuth 登录改用 CRAG 包内的官方原生 CC，与槽位推理内核分离；支持指定槽内原生可执行文件路径，票据绑定并复查最终程序，不回落 cli-node。仅补齐官方登录程序，不切换 / 激活 CRAG worker。
- 重构 OAuth 登录工作区：修复公共弹窗桌面最大宽度覆盖导致的狭窄终端，改为近全屏终端和底部链接 / 授权码操作区，适配移动宽度并显示真实程序路径。断连不清空待发授权码；已有凭证不误报成本次授权成功，凭证仍由面板导入与管理。

## 1.4.077 — 2026-11-12

- 同步 CRAG v2.8.15：移除普通 TUI 回合完成后的固定 1 秒等待，按 transcript 终态、tap 有序排空及原生流结束完成交付；下一轮粘贴等待实际空编辑器，不改变工具结果、超时、取消和单次 Enter 契约。
- 收益主要是收尾和后续串行等待，非消除冷启动或真实模型首字时间。完整签名加密包及版本化摘要随本版发布，发行公钥与官方 Claude Code 2.1.321 不变，其他 pinned kernel/helper 沿用前版字节。

已部署机升级：对 CRAG 槽逐个暂停调度并排空，安装后核对实际 memfd core 摘要；工具等待未结束不强制切换。网关版本与内核版本分别验证，保留授权、凭据、路由配置和人工调度状态。

## 1.4.076 — 2026-11-12

- 同步生产签名加密 CRAG v2.8.14：修复混合工具结果的 handoff 历史边界、自动压缩误消费主会话工具结果及 print 双流重复正文，并补齐隔离的 classifier request context。
- 内置官方 Claude Code 2.1.321 与发行公钥保持不变；只替换 CRAG bootstrap、加密 core 及对应清单，其余 pinned kernel/helper 保持原字节。完整 CRAG 原生回归 170 项通过，包含真实官方 Claude print/TUI。

已部署机升级：拉取 CRAG v2.8.14 后，对使用 CRAG 的槽逐个排空、安装并核对实际加载的 memfd core 摘要和能力；未排空的工具等待不能强制重启。停止槽不强启，其他内核不切换，保留现有授权、凭据和路由配置。

## 1.4.075 — 2026-11-12

- 修复 cli-node 切换 CRAG 时未排空请求、未暂停看门狗而导致的误熔断；PATCH、槽策略和数据面入口统一维护边界，双向切核检查内核就绪，启动失败不再返回成功。
- 恢复服务兼容 cli-node 常驻 CLI 与 CRAG 进程池：满载且无常驻 `cli_pid` 不再判为故障；授权异常停机前拒绝。切核 / 重装及完整恢复成功后清除请求熔断，失败保留原故障与不可调度状态，不改操作员调度开关。
- 切核、重装和恢复后清除该槽旧内核健康 / 能力缓存，避免首个请求仍按 CRAG 能力向 cli-node 发送专用字段，或反向漏发。
- 修复发布前完整单测环境：单测作业独立准备 pinned helper，脱敏用例使用 Node 原生测试运行器；清理过时身份文案与模型默认值断言，保留行为与权限边界验证。

已部署机升级：更新控制面并重启 Node 即可启用本次修复，无需 `wrap-cli/sync`、重建槽位或切换既有内核。受影响槽可显式执行「恢复服务」；授权、凭据、配额和人工调度关仍按原有门禁处理。沿用前版 pinned payload，不重新编译内核或 helper；保留 `routing.json`、`.env`、`vms/`、`data/` 和现有授权。

## 1.4.074 — 2026-11-12

- 更新生产签名加密 CRAG 至 v2.8.13（源码 `66f1623f`，包含工具续接修复 `bbb5ce98`），内置官方 Claude Code 2.1.321。完整交付且尚未认领结果的工具批次，在 Claude 等待进程退出或 MCP stdio 断开后可校验历史并交给新进程续接；明确取消、部分交付和已认领结果后的失败不自动恢复，不重跑客户端工具。
- 第三方请求的 Opus 5 / Sonnet 5 / Opus 4.7、4.8 不再误标为必须 adaptive thinking；强制 `tool_choice` 且省略 thinking 时，非官方清洗不补 adaptive thinking。真正要求 adaptive 的模型继续拒绝不兼容强制工具契约。
- 全量 pinned payload 固定到本发行；只更换 CRAG bootstrap、加密 core 及对应清单，其余 kernel/helper 和官方 Claude 保留前版已验证字节。

已部署机升级：先拉取 CRAG v2.8.13，再通过内核页对当前使用 CRAG 的目标槽逐个排空、安装并确认健康。仅更新出厂文件或缓存不等于替换运行中的 memfd core；停止槽不强启，其他内核不切换。该修复不消除容器 OOM，内存预算仍需匹配并发。保留 `routing.json`、`.env`、`vms/`、`data/` 和现有授权。

## 1.4.073 — 2026-11-12

- 修复 CRAG 按候选槽旧快照组包、导致 `crag_prompt` 等字段在发送时丢失的问题。按本次发送所用 worker 的健康能力分别启用 append、replace、模型指令和 `caller_cwd`；旧 worker 不接收未声明支持的字段。
- 从本轮原始 Anthropic 顶层 `system` 提取有效的 `<cwd>` 声明，只从 CRAG 提示词投影移除原声明，不删除同值历史。脱敏后仍有效的目录通过已认证的内部 envelope 传给原生内核，仅用于模型环境事实，不改变实际工作目录。
- 发布 CRAG 原生内核 `98807b69` 的签名加密包，内置官方 Claude Code 2.1.321。健康 worker 按 vm2api 的队列、超时和热会话保留设置执行；旧 worker 保留原逻辑。升级网关并切换目标槽的运行内核后才生效。

## 1.4.072 — 2026-11-12

- 管理端在非安全上下文（HTTP）下生成 Idempotency-Key 等 UUID 时不再依赖 `crypto.randomUUID`，限额重置确认框可正常打开（#970）。
- 升级时以槽位容器默认用户（而非 root）停止旧的 `kin-worker telemetry`，避免 `cap-drop ALL` 下 `legacy_telemetry_stop_failed`（#954）。
- 第三方出站工具名改写为 `mcp__` 时，同步改写历史 `tool_result` 内 `tool_reference.tool_name` 与 `tool_search_tool_result.tool_references[].tool_name`，修复工具搜索下一轮 400（#953）。
- 全量重新打包 Linux payload：重编 Claude wrap kernel / CLI、Codex kernel、OAuth / computer helper 和 Go worker / egress / slot gate，同步更新 ARM64 CLI 双重摘要。Codex 从相同提交复编，产物摘要不变。第三方 glibc、已签名 CRAG 包及兼容附件沿用校验过的上游字节。

## 1.4.071 — 2026-11-12

- 以云端最新主分支和最新正式版 `v1.4.070` 的完整合并结果发版，不用独立内核 Release 替代应用交付。应用版本、全量 payload 清单、完整附件和 amd64/arm64 控制面镜像统一到本版本；发布工作流上传全部 pinned 资产，不再只列九个 amd64 文件。
- 全量 payload 纳入 Codex kernel `0.1.2`，`fetch:payload` 不再恢复旧 `0.1.0`。包括 SSE 字节/CRLF 与跨 chunk UTF-8 解码、严格事件终态判定、20 MiB WebSocket 图像帧完整性及内部命名迁移；历史组件资产保持不变。来源与完整资产列表见 `docs/releases/v1.4.071-binaries.json`。
- Codex 客户端兼容 pin 为官方 `0.167.1`，补齐 Astra、6.1 Sol/Terra 和 5.6 家族回退目录，账号实时目录仍优先、新增型号默认关闭，不虚构 6.2 ID 或能力。修复 `ultra` 降级及 Completions 推理参数丢失，槽位测试、计划和日志同步支持。
- Codex Analytics 使用槽内采集的 OS、`VERSION_ID` 和架构，经每请求选项热传递，不读取控制面宿主环境。缺失时仅跳过上报，保留官方事件、账号鉴权和槽位出口，不上传硬件标识或正文，沿用已保存的隐私开关。
- 出站身份从已选 UA 构造 originator/version，调用方不能覆盖，正确解析 `Codex Desktop/...`。协议页 `cc_entrypoint` 在公共出站头和 worker envelope 实际生效，不再被槽位旧入口覆盖；保留版本 pin 和 inference-only 凭证边界。
- 保留 `v1.4.070` 的 Claude `2.1.321` 文件监看崩溃修复、匹配的 ARM64 CLI/源码双重 pin，以及 CRAG 集群发布签名清单的修复；其余已发布 kernel/helper、CRAG 包与签名权威不变。
- 请求执行许可由单个调度器同步授予；归还时先把许可交给通过实时准入的排队请求，再唤醒它。会话席位和粘性绑定不占用执行许可；取消、请求准备失败和故障转移按各次尝试归还自己的许可。
- 面板最多使用两个按需 worker 处理大包推理 JSON 编码与缓冲回包解码；小包和超预算任务留在原线程，成功 SSE 的提交与回调顺序不变。worker 失败仅回退编解码，不重发请求。
- 新建的 Claude Docker 槽和新装的 KVM guest 启动时按可用 CPU 设置 Tokio worker 数；不改变 CPU 配额、KVM vCPU 数或账号并发。Docker 兼容原启动命令，既有 KVM 磁盘不自动迁移。

已部署机升级：完整更新 Node 源码、前端、VERSION 与全部 pinned 出厂文件，再重启 Node。官方 Claude CLI 必须持久切换到本版包，并对明确选中的槽位排空、同步和重启 dataplane；只换出厂文件或临时替换 current 不等于激活。保留用户自定义内核、账号、授权、配置与运行数据，已停止槽不强启；远端槽需另行明确维护范围，不做无差别重建。不要覆盖 `routing.json`、`.env`、`vms/`、`data/`，不要 `docker rm` 槽。

验证边界：按要求不等待 GitHub CI；发布构建、附件校验和线上验收分别留证。ARM64 镜像冒烟不等同于原生 ARM 大并发验收，未通过调大既有 stdin 保护超时掩盖性能限制。

## 1.4.070 - 2026-11-11

- 更新 cli-node 2.1.321：文件监看事件未提供 filename 时，按完整配置失效处理，避免 undefined.toString() 导致 CLI 退出、槽位自动恢复耗尽。
- 同步固定 amd64 CLI 的大小、SHA256 与 ARM64 原生 CLI 的嵌入源码 SHA256，修复只更新二进制 pin 后 ARM64 构建失败的问题。
- 为 v1.4.057-v1.4.069 追加同一修复 CLI 及保持各版其他 payload 不变的升级清单；保留原 tag、附件和历史镜像，不破坏旧清单的完整性校验。用法见 docs/releases/cli321-watchfix/README.md。

升级后仍需通过面板排空并重启所选 Claude 槽位，确认运行中 CLI 已更换；仅更新出厂文件不等于已修复现有进程。本次不修改恢复次数，也不处理独立的 OOM 问题。

## 1.4.069 — 2026-11-11

- 修复集群 CRAG 包热替换漏传 `manifest.json` 的问题。更换加密 core/bootstrap 时同步发布对应签名清单，并将清单内容纳入节点 payload digest，防止旧清单与新密文混用导致 license 校验失败、VM 无法恢复调度。
- 沿用 2.1.321 UPX CLI 与签名加密 CRAG payload；ARM64 native CLI pin 指向同一精确二进制 SHA。

部署更新后通过内核页重启已选择 Claude/CRAG 的 VM，核实包成员与实际 memfd core。失败保持维护锁，恢复旧包并显式恢复运行/调度；不要手动跳过健康检查。

## 1.4.068 - 2026-11-11

- 修正 ARM64 原生 CLI 构建 pin，与 2.1.321 UPX payload 的精确 SHA 一致；发布 payload tag 使用标准 vm2api 版本格式，避免内核页拒绝非版本 tag。

## 1.4.067 — 2026-11-11

- 将 cli-node 交付更新为当前本地源码构建的 2.1.321，使用 UPX 5.0.2 压缩并验证；不再沿用旧下载缓存中的 CLI。
- pinned payload 首次包含完整的签名加密 CRAG native v2 出厂包及原版 Claude Code 2.1.321。bootstrap/core 在签名、加密前压缩，沿用现有发行权威和产品密钥；官方 Claude 文件保持原始字节。
- 全部 22 个 payload 路径固定到同一个新发行，其他 kernel/helper 保留已验证基线。构建来源、压缩参数和哈希见 `docs/releases/v1.4.067-binaries.json`。

已部署机升级：拉取新 payload，分别拉取 cli-node / CRAG 发行，并在内核页对所选 Claude VM 执行重启安装；仅更新出厂目录不能替换已有选中缓存或槽内副本。沿用 v1.4.066 的调度恢复流程，不覆盖账号、授权、配置及运行数据。

## 1.4.066 — 2026-11-11

- 内核页安装、重装和更新槽位改为完整重启：先暂停调度并等待在途请求结束，再停止、替换、启动并检查健康；成功后恢复运行状态与调度，保留操作前主动关闭调度的设置。
- 集群内核操作持久化执行意图。控制面重启或节点连接中断后，在节点就绪时有界恢复未完成操作；确定性失败保留错误，不自动重试或把未健康的槽重新放回调度。
- VM 页面切换内核增加持续进度、成功和失败反馈，阻止重复操作；完成或失败后刷新详情、VM 列表和仪表盘。运行中的 VM 明确提示重启结果，原已停止的 VM 保持停止并在下次启动生效。
- CRAG 配置与面板终端统一从槽位当前选中的内核解析原生 Claude 路径，不再使用固定路径或按路径字符串猜测运行方式。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `fetch:payload`，不必 `wrap-cli/sync`，本版不更换 pinned payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.065 — 2026-11-11

- 发布流程的 ARM64 镜像冒烟检查不再强制要求 `cc-node`（pinned payload 已不带它）。v1.4.062–v1.4.064 因此 `image-arm64` 失败、多架构镜像标签未更新，本版补齐。
- CRAG 官方请求不再在网关删 `messages` 里的系统块。原生 Claude Code 2.1.321 的 Environment 在 system 第四块里；客户端还会在工具结果后追加 MCP 说明和 idle 提示。这些块要原样进 CRAG。PR #6 从 system 和每条 message 读取调用方写过的 cwd、git、platform、shell、OS，没写的不拿宿主机填。指纹是否把工具结果后的新系统块算进续接，由 CRAG 自己决定，不靠删正文。

已部署机升级：更新 Node 控制面后重启。不必 `fetch:payload`，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.064 — 2026-11-11

- 修复指定 Claude 订阅档位或账号作为风控范围时，普通 Messages 请求返回 503：attempt 会话 ID 在范围审核之前初始化（#952）。
- 请求热路径读取 `routing.json` 改为只做一次 `stat`，内容不变时复用同一份只读解析结果；面板保存改为原子写并即时生效，SCP / 手工编辑仍会在下次读取时被发现（#929）。
- 集群槽位镜像准备时 `cc-node` 与本地 wrap 运行时一致为可选：缺失不报 `slot_payload_missing`，存在则校验并打包；`cli-node` 与 kin-kernel 仍为必填。

已部署机升级：更新 Node 控制面后重启。不必 `fetch:payload`，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.063 — 2026-11-11

- 导出 `cliPayloadPath`。v1.4.062 的集群镜像代码引用了它，但模块没有导出，控制面启动即退出。

已部署机升级：更新 Node 控制面后重启。不必 `fetch:payload`，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。不要部署 v1.4.062。

## 1.4.062 — 2026-11-11

- CRAG v2 子进程连 OAuth token 主机（`platform.claude.com` / `console.anthropic.com` 的 443）时先写 `KIN-BLOCK`。kin-egress 在拨上游 SOCKS 之前关掉这条连接，刷新请求不出站。登录、`kin-oauth-auth` 和 `kin-worker oauth refresh` 不写标记，不受影响。随包发布的 `kin-egress` 仍是 `deploy/payload.json` 里钉住的那枚，这次不换二进制。
- Fable 不再要求 Max 订阅。Pro 和未标明等级的槽可以接 `claude-fable-*`；型号拒绝和允许列表仍生效。号池空了按原来的冷却或无可用账号返回，不再一律报 `fable_requires_max`。
- 集群节点可以只拉 CLI、不带可选 CRAG 包。拉完 CLI 后从工厂解析 cc-node，不再要求过时的 cc-node payload。
- CRAG 槽一律走原生 Claude。面板终端和 OAuth 跟随该槽当前选中的内核。工具续接保留公开思考块。
- 已停机的槽不再显示成「调度开」。Docker 内存上调改为异步，不再卡住面板请求。
- 签名二进制更新会核对每一份槽内副本。OAuth 订阅档只认 profile 证据，不再用模型是否调用成功来推断。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。cli-node、kernel、kin-egress 的 payload 哈希未变，不必 `fetch:payload`，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.061 — 2026-11-10

- 升级同步二进制时不再先删除正在使用的文件。cli-node、内核和 CRAG 都是改名覆盖；已经挂载的目录保持原 inode。旧的 `claude-code-*` 目录先留着，槽位切到新路径之前仍能执行。写入失败会把原来的目录内容放回去。

已部署机升级：更新 Node 控制面后重启。不必为了这次修复 `docker rm` 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.060 — 2026-11-10

- Claude 订阅档从 OAuth 的订阅元数据和官方 `/api/oauth/profile` 识别，不再用 Fable 是否可用、用量窗口或旧调度档推断。面板保留 `subscription_type` 和 `rate_limit_tier`，有数据时显示 Max 5x/20x，没有就保持未识别。调度策略和 Codex 档不变。

已部署机升级：更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.059 — 2026-11-10

- Codex 模型 `codex-auto-review` 默认改写成 `gpt-6-luna`。

已部署机升级：更新 Node 控制面后重启。这是默认 `routing.json`。已经部署的机器不要覆盖本机 `routing.json`；要这条别名就在本机配置里加同样的 `model_mappings`。

## 1.4.058 — 2026-11-10

- CRAG v2 默认官方 Claude 改为 2.1.321（2026-11-09）。包成员、槽内路径和安装校验都是 `claude-code-2.1.321/claude`。已经发出的 2.1.317 归档不改写。
- 面板和 cli-node 的默认出站版本改为 2.1.321。`cli` 用交互身份、`cc_turn_origin=human`、`cc_prompt_index=1`、`thinking.display=updates` 和 `thinking-display-updates` beta。`sdk-cli` 用 Agent SDK 身份、`cc_turn_origin=sdk`、`cc_prompt_index=0`、`thinking.display=omitted`，不加那条 beta。两边都带 `tool-provenance-2026-10-26`、`x-claude-code-sandy-plover: []`，Node 运行时 `v26.12.1`。目录加入 `claude-fable-5-2`（输入 $8 / 输出 $40 / 缓存读 $0.20，默认 effort medium）；短名 `fable` 指向它。
- CRAG v2 槽的 health 会带上凭证是否可用（不含密钥）。创建槽时写入的 API key 不再因为 worker 没回报 `credential` 被判成 `oauth_unconfirmed`，密钥可以选中这些 VM。
- 本机 Docker 切到 CRAG v2 时，只要宿主启用了 AppArmor 就带 `apparmor=unconfined` 并在缺它时重建容器。docker-default 会拒绝 `/proc/self` 的 uid_map 写入和 bind mount，guest identity 因此得到 `Permission denied (os error 13)`，而不是以前的 seccomp `os error 1`。
- 内核页可以在本机 Docker、集群槽和 KVM 上重装 cli-node 或 CRAG，完成后保持停用。macOS 原生节点仍然不行。拉取旁边的「更新全部槽位」把刚拉取的内核装到每一台 Claude 槽。集群字节写到 `slot-bin`，哈希相同的文件不重传，`crag-kernel` 只覆盖不先删。cli-node 的新容器命令改为 `/opt/kin-live/kin-kernel`。
- 集群部署更新和内核切换不再调用 `chmod -h` / `chown -h`。coreutils 8.32 之前和 BusyBox 会报 `chmod: invalid option -- 'h'` 并中断切换。私有目录改用 `find -P`，符号链接不跟随，匹配不到就失败。
- `crag_model` 只发给 health capabilities 含 `linux_tui_pty` 或 `model_directive` 的 worker。集群 hop / 旧内核会把该字段原样打到 Anthropic，得到 `crag_model: Extra inputs are not permitted` / `upstream_invalid_request`。没有这个能力时，部署、切换和出站都丢掉 `crag_model` 与 `crag_prompt`。
- 最终出站：cli-node 与 CRAG 都经 `kin_outbound_headers` 回传 fetch 前的真实请求头。CRAG 另带回请求体，只保留前 10000 token（CJK 一字一 token，ASCII 四字一 token），凭证在离开 CLI 前打码。没有回传体时，日志里的出站体仍是发给 worker 的信封。
- 集群 Docker 槽的 VM 面板可以在 cli-node 与 CRAG v2 之间切换。KVM 和 macOS 原生节点仍然不能切。切换会按该槽自己的内核重建容器，不再把未选择 CRAG 的集群槽写回 v2。
- 出站按 VM 实际启用的内核切换：只有运行中的 CRAG v2（health `runtime_variant`，否则槽位自己的 `dataplane` / `crag_kernel_version`，再否则该槽 `kernel.json`）走 print。`crag_model` 还要该 worker 的 capabilities 声明会在本地消化。全局 `routing.inference=crag` 不再把 wrap / cc / 未写内核的槽送上 print。cli-node 信封会丢掉调用方塞进来的 `crag_prompt`。

已部署机升级：更新 Node 控制面后重启。CRAG 要换成 2.1.321 时先在内核页拉取新包。不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.057 — 2026-11-10

- 集群 Linux Docker 槽切换 CRAG 时认本机已经激活的同一张离线码，不再因为没有本槽机器身份而停在未配置。内核页只拦截 KVM 和 macOS，不再把 Linux 集群槽的 CRAG 选项禁用。
- 面板终端的 `claude` 跟随本槽内核。切到 CRAG v2 后执行包内原生 `claude-code-2.1.317/claude`，不再启动 `cli-node`。
- #937：Anthropic Messages `type=image` + `source`（base64/url）在转 Codex Responses 时不再被静默丢弃，顺序与 OpenAI `image_url` 路径兼容。

已部署机升级：更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.056 — 2026-11-09

- 集群 Linux Docker 槽可以激活并安装 CRAG v2。原生 Claude Code（`claude-code-2.1.317/claude`）随 CRAG 包一起推到节点，不再要求本机槽。KVM 和 macOS 原生节点仍然不行。

已部署机升级：更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。集群镜像要包含 CRAG 时，先在内核页拉取 CRAG 包。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.055 — 2026-11-09

- 集群节点不再对槽内可替换的 `run/crag-native-assets`、`run/work`、`run/crag-license` 做会跟随符号链接的 `chmod`/`chown`。链接只删链接本身，模式和属主用 `-h` 或已打开的目录 fd。
- 集群 Docker 槽的 VM 面板可以在 cli-node 与 CRAG v2 之间切换。KVM 和 macOS 原生节点仍然不能切。切换会按该槽自己的内核重建容器，不再把未选择 CRAG 的集群槽写回 v2。
- 集群槽位镜像同时烤入 kin-kernel 与已校验的 amd64 CRAG v2。已在跑、镜像本身不用换的旧容器，经 slot-bin 挂载补上同一棵树，不必为了补 CRAG 重建容器。
- 出站按 VM 实际启用的内核切换：只有运行中的 CRAG v2（health `runtime_variant`，否则槽位自己的 `dataplane` / `crag_kernel_version`，再否则该槽 `kernel.json`）走 print 和 `crag_model`。全局 `routing.inference=crag` 不再把 wrap / cc / 未写内核的槽送上 print。cli-node 信封会丢掉调用方塞进来的 `crag_prompt`。
- system提示词页分成两套：cli-node 原生内核仍用模板并投影 `kernel.json`；CRAG v2 print 另存 `compatibility.crag_persona_preset`。print worker 不读 `persona_preset` / `CLAUDE_CODE_SYSTEM_LAYOUT`。`official_full` 只 append 调用方尾巴，不重贴官方四块；`zero` 必须 `crag_prompt.mode=replace`，超过 64 KiB 返回 400。不使用 `--bare`、`--tools ""` 或 `--no-chrome`。thinking、temperature、betas 和 system 上的 cache_control 仍不转发。
- CRAG 离线通用码 `CRAGU1` 一次解锁内核：写入安装级授权并同步到每个本地槽和每台集群机器，Warp 上不再逐槽、逐机器重复激活。在线 `CRAGL1` 仍绑定单槽设备，且不会被通用码覆盖。正式状态为 `kind: offline`、`scope: kernel`。
- 清理：删除零引用死导出（cache-ttl / convert / model-policy / thinking / user-count-tokens / web-search / codex-route / codex-models）及 `copyBodyWithMessages`（REQ-CLEANUP-02 第一批 / DEC-0001）。
- 测试模型和内核说明按实际搭配显示：cli-node + wrap kernel、cc-node + wrap kernel、cc-node + CRAG kernel、CRAG v2 原生 worker。CRAG v2 不再标成 cli-hop。
- 修复集群槽位镜像准备：存在 wrap-cli 内核缓存包时，cc-node 回退到出厂 `share/wrap-cli/`，不再误报缺失。
- 内核页收敛为默认免费 cli-node 与注册码授权 CRAG：精简母本/旧 ELF/cc-node 入口，逐 VM 选择安装、就地激活/续期，全局确认明确范围，显示逐槽进度和停止结果。
- 新增两产品独立拉取与可信缓存发布：cli-node 只下载所需的一对二进制；CRAG 校验官方签名加密归档并固定原发行公钥，缺少授权附件时明确失败，不回退 legacy。缓存指针原子切换，损坏时拒绝使用。
- 新增显式范围重装并停用接口：授权/包校验先于停止，停止先于替换，保留身份与数据，关闭自动重启且不隐式开机；恢复流程只在完整成功时解除安装器自己的异常安全暂停。后续原生启动按需补齐窄 seccomp 策略，正确配置的容器不重建。
- 修复 VM 摘要丢失 `dataplane` / `crag_kernel_version`：详情、dashboard 与重装选择保留每槽固定值，不再把已启用 CRAG V2 的槽误判为全局默认 wrap。
- CRAG 在线设备绑定注册码：选择/使用前验证，支持签发 1个月/半年/1年；签名绑定 VM、machine-id 和独立设备密钥。新增机器码复制、激活/替换及绝对 UTC 到期提示；错误码不破坏现有有效授权，续期不隐式切内核；与通用离线码 `CRAGU1` 并存，互不替代。
- 原生 V2 仅接收签名加密包：校验 bootstrap ELF、密文、公钥与发布签名，不再接受旧明文 V2。内核独立校验授权，过期/错误设备/篡改为终态403，不触发OAuth刷新、账号冷却或Go回退；cli-node/wrap不受收费授权限制。
- 授权设备存储复用既有 Linux worker run 映射，普通重建保留授权，不将私钥写入 DrvFS。不可变包信任采用有界元数据缓存，避免每次请求重复哈希大型 Claude；注册码当前有效期仍逐次检查。
- CRAG V2 发布协议切换到原生 ELF（`runtime: native`、`entrypoint: crag-v2`）：验证实际架构、完整 SHA 成员与安全路径，原子物化并直接执行，不再复制 Node 或写出 `node_bin` / `crag_v2_root`。保留 legacy 版本选择和 Linux Docker 放置限制；真实 CLI 版本由 native worker 探测。
- native V2 生命周期探测、停止、切换回收和 idle reload 识别新进程名；动态 runnable 上限不再被误算为占用任务。配置写入本身不触发额外热重载，沿用显式空闲重启流程。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。从 1.4.053 升级会在启动时执行迁移 054（`api_keys.allowed_models`）。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。不要 `docker rm` 槽。

## 1.4.054 — 2026-11-09

- Key 级模型白名单 `api_keys.allowed_models`：模型映射前按客户端模型名判断，忽略 `[1m]` 后缀；空数组表示允许全部；面板可配置；迁移 `054_api_keys_allowed_models.sql`。[#913](https://github.com/dofastted/vm2api/pull/913)
- 槽位完整页可改创建时的自定义名称。VM 编号仍是创建时的编号，改名称不换编号、不重启槽。
- 性能（REQ-PERF-BODY-01 L1）：请求级写时复制壳与消息身份哈希 memo；`cache-prefix` / 配额风险估计 / 拦截在续聊时复用已确认会话的历史记录，仅对新增尾部做快照与全文抽取；同请求内多路径共享消息哈希。
- CRAG 支持离线通用注册码 `CRAGU1`：激活与存储不绑定本槽设备；面板/API 授权状态区分 `kind: 'online' | 'offline'`，与既有按 VM、machine-id 与设备密钥签名的在线码并存。激活失败不破坏已有效授权。
- 修复 native CRAG v2 槽启动与沙箱：启动前写入 `.claude.json` 完成 onboarding 与工作目录信任，避免 TUI 阻塞；保证 `/run/kin` 下 `work`/`crag-native-assets` 目录存在且归槽 UID；v2 树物化目录权限 `0755` 以便槽用户 exec。Docker 槽加 `--init`，避免内核在容器 PID 1 下握手失败；在 `unprivileged_userns_apparmor_policy=1` 时可选 `apparmor=unconfined`；`nativeSlotSandboxNeedsRecreate` 在 init/AppArmor 漂移时要求重建容器。
- 性能：`routing.json` 热路径统一经 `readFileVerifiedCached` / `readJsonParsedCached` 读盘并复用稳定内容的解析结果；`applyCrsUnofficialPersona` 单次调用只解析一次。同源字节在元数据未变时仍每次读盘校验，保持 scp/面板「下一请求生效」语义；逐调用方错误回落不变。 [#925](https://github.com/dofastted/vm2api/issues/925)（REQ-0925）
- Infrastructure: PR/main `ci` 对仅改 `README.md`、`CHANGELOG.md`、`docs/**`、`VERSION` 的变更走 docs-lite（format/syntax；跳过 unit/go/web、native 打包单测与 `arm64-native-cli`）；业务 PR 仍跑满门，且 `test:unit`、Go 与 web 并行以缩短墙钟（REQ-CI-1.4）。
- README：功能说明与快速开始对齐 1.4.053，新增 Telegram 开发者交流群（`@VM2API`）。

已部署机升级：更新 Node 控制面与 `web/dist`，并执行迁移 054（`api_keys.allowed_models`）后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.053 — 2026-11-08

- 修复 Codex `/v1/alpha/search`：1.4.049 接入脱敏时删掉了 `turnMetadata` 声明，选到可用账号后、请求发往上游前抛出 `ReferenceError`。关闭脱敏或补上 `x-codex-turn-metadata` 都绕不过。补回该头的读取。
- 面板官方登录改为执行 `claude auth login`，不再只打开空的 `claude`。登录框加大；终端在容器有尺寸后再 fit，避免打开时被压成一条。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.052 — 2026-11-07

- 决策模型关按地址管理多组 URL 和 Key，不再切换 Jev / Laya / ModernBERT。默认示例仍是 TypeSafe。每把 Key 显示最近状态；可一键测试可用性与判断基准，并检查地址是否提供剩余额度。官方 TypeSafe 没有余额接口时如实说明，不会为查余额去打 systemone。
- 用户页可查看和修改用户并发。整数 0–1000，`0` 为不限；不改原有的并发拦截。
- 托管 Key 可自助查询 `GET /v1/me/quota` 与 `GET /v1/me/usage`。`/v1/usage` 仍是上游账号窗口。
- 面板按角色拦住无权页面，头像菜单同步隐藏这些入口。直接打开网址不再进入管理员页。
- CLI 官方转发为两个系统缓存断点预留预算，避免合法的 4 个断点被补成 5 个后被上游拒绝。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.051 — 2026-11-07

- 租户统计页补上今日和历史用量明细：请求、失败、费用、总 Token、输入、输出、缓存写入（含 5 分钟和 1 小时）、缓存读取、命中率、平均响应、平均 TTFT。历史可切 7 天、30 天、本月。
- 租户可按自己的可用 VM 逐台看用量，没有请求的槽也列出。平台池槽只进合计，不显示名字。
- 租户虚拟机只可查看：侧栏去掉代理，重新授权、导入凭证和刷新凭证关闭，对应接口返回 403。开机、测试和查看统计保留。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.050 — 2026-11-06

- 设置新增「脱敏」页（`/settings/redaction`）。协议页不再放这组开关。可配凭据、个人信息类别、自定义词及是否忽略大小写、前缀或 RE2 规则、放行名单。默认关闭。
- 没有安装 `kin-redact` 时不能保存为开启，请求不会回落明文。本机 `bin/kin-redact` 存在时直接使用，不必另设环境变量。保留密钥格式、本地模型和按类型拦截仍不启用。

已部署机升级：更新 Node 控制面与 `web/dist`，并放入 `bin/kin-redact` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.049 — 2026-11-06

- 协议页新增内容脱敏，默认关闭。开启后，出站正文在内容变换之后、CCH 密封之前替换秘密、个人信息与自定义词，响应在回到客户端前还原。helper 缺失、规则无法编译，或签名 thinking 命中时拒绝发送，不回落明文。同一 block 同一字段上被拆开的标签可以还原。
- 控制面镜像带上 `kin-redact`，只监听本机 Unix socket。不更换 kernel、CLI 或 payload。

已部署机升级：拉取新的控制面镜像后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.048 — 2026-11-06

- #909：API 直连推理出站前剥离内部 persona 模板的非法缓存控制字段（如 scope），防止 Anthropic 官方上游返回 400（Extra inputs are not permitted）。
- #908：官方 API 端点自动接入完整官方协议模型目录，并在调度时动态匹配协议模型，无需手动逐一录入。
- #907：修复 API 直连密钥模型目录与协议调度绑定：
  - 生成/编辑 API 直连密钥（`category: 'api'`）时，分组选择 `anthropic` 或 `openai` 不再强制校验 VM，移除前端阻塞与后端 `key_vms_required` 限制；
  - `/v1/models` 与 `/models` 按密钥协议作用域过滤 API 端点模型，`anthropic` 密钥仅返回 Anthropic 端点模型，`openai` 密钥仅返回 OpenAI 端点模型；
  - `ApiScheduler.pick` 按请求密钥协议过滤候选端点，避免跨协议错误调度；
  - API 配置页保留已有端点模型状态，端点更新时同步携带最新模型。
- #904：graceful-shutdown drain 超时定时器去掉 `unref`，修复孤立单测在 event loop 提前结束时被误杀的 CI flake（#376/#904）。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。
## 1.4.047 — 2026-11-06

- #905：追加 OpenAI 最新图像模型 `gpt-image-2.6-flare`（上游默认）与 `gpt-image-2.6-sunburst`，接入 `/v1/models`、`/v1/images/*`、Responses `image_generation` 工具及 Chat/Responses 图像桥接，内置单价与用量计费同步更新。
- #902：集群页支持冷迁移 KVM 槽位并扩容内存，支持跨主机快速迁移。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.046 — 2026-11-06

- #376：控制面平滑停机与排空（Graceful Draining）：收到 SIGTERM/SIGINT 时停止接入新请求，`/health` 与 `/healthz` 立即返回 503 `shutting_down` 通知上游反代/负载均衡安全摘流；等待在途长文本推理流自然排空（默认超时 25s，支持 `KIN_SHUTDOWN_DRAIN_TIMEOUT_MS`），避免升级或重启切断活跃会话导致客户端收到 `UND_ERR_SOCKET`。
- #852：推理槽位假死显式感知与连续超时熔断：
  - 诊断显式感知：槽位健康检查若发现存在异常闭合槽位时上报 `warn`（`kernel_degraded`），全部闭合时上报 `error`（`kernel_slots_closed`），彻底消除假死诊断盲区；
  - 看门狗全闭合重启：`rustKernelNeedsRestart` 识别 `ready_slots === 0 && closed_slots > 0` 触发重启，不再无限期当作 busy；
  - VM 级连续超时熔断：引入 `vmTimeoutTracker`，单台 VM 连续 3 次静默无首帧超时（504 / `worker_timeout`）立即标记 `kernelFaults` 熔断，阻止持续调度与级联超时。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.045 — 2026-11-05

- #896：claude_code_only 完整替代 #892+#893：放行 CLI WebSearch/WebFetch 侧查询（缺 `claude-code-20250219` 的窄形状仍保留其余官方指纹检查）；Desktop Gateway 登录探针本地回 OK（零用量、不选账号）；中转准入不再仅凭计费行放行（须合法 `metadata.user_id` + 可识别的官方 Claude Code system）；拒 OMP 18.x（认出 `You are omp's trusted coding assistant`）。
- #900（取代 #899）：槽位 credential ensure 非致命失败（生产 400 + `credential_ensure_failed`）按席位故障换槽并冷却 10 分钟，不再误判为 `invalid_request`；fatal 升级（401 + oauth 码，仍带 `credential_ensure_failed`）继续走永久 `oauth_revoked`，不被 10 分钟冷却截断。
- `scripts/fetch-payload.mjs` 从 Release 下载 payload 资产遇瞬时失败时会重试（最多 4 次，递增退避），减轻 CI/本地构建偶发网络错误。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.044 — 2026-11-05

- #890：修复本地转发代理的 lazy CONNECT 误判：SOCKS 成功但隧道没有应用层响应时不再标记健康。探测先要求经隧道完成 TLS 握手，TLS 不可用时回退到经隧道的 TCP DNS；延迟改为完整探测往返。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.043 — 2026-11-05

- #885：没写 `max_tokens` 时用模型目录的 `max_tokens_default`（例如 Haiku 5.5 为 100000，Sonnet 5 为 64000），不再一律填 128000。写了且低于 `compatibility.min_max_tokens.value` 时默认仍抬到该值；模式「不改」/ `preserve` / `unchanged` 或面板「不抬升」则不抬。未指定有效模式时兼容 `no_raise: true` / `raise: false`，显式模式优先。超过该模型 `max_tokens_cap` 仍会下调。`enabled` thinking 的 `budget_tokens` 不小于 `max_tokens` 时，仍用该配置值补 thinking 合法间隔。
- 修复健康探测页「不抬升」对 `preserve` / `unchanged`、模式空白和旧配置标志的显示，与后端模式优先级一致；补充 12 项实际组件渲染回归及后端优先级测试。
- 池调度：健康探针等异步路径中 RPM 窗口过期后 stale `availableAt` 会重新判定可准入，避免直接路径空等至超时。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.042 — 2026-11-05

- API 配置页统一到 `#/api`，旧 `#/anthropic` 自动跳转；提供 Anthropic / OpenAI 两套默认地址和认证，支持获取模型、连通性测试及保存。获取的模型由服务端合并，不覆盖已有模型别名。
- 渠道选择 `api` 的密钥按配置端点协议调用上游，不再误入 OAuth / Codex 槽位。OpenAI 原生 Responses 输入和推理设置保持不变，不注入 Claude persona；修复非流式回复转换。
- 共享 OpenAI API 凭证强制 `store: false`，拒绝上游对话、存储提示词、文件/向量库引用及 MCP 等账户资源工具；调用方需发送完整的无状态历史，可保留加密推理内容和普通函数工具，避免不同密钥跨读运营方账户资源。
- Anthropic API 端点新增独立的“风控前置审查”开关，默认关闭，旧端点迁移后也保持关闭。开启并保存后，推理请求先按风险审计中启用的规则和决策模型审查，再调用上游；不依赖 OAuth 账号范围，单请求只审查一次。本页连通性测试仍为直连诊断。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启，启动时自动迁移端点开关字段。不更换 CRAG / CLI payload，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.041 — 2026-11-05
- 新增可选 `compatibility.preserve_pruned_tool_results`：在槽位Claude推理中，按认证密钥和DSH会话隔离保存成功请求的有限工具原文；精确识别默认工具文本裁剪后恢复原始前缀，避免小幅历史裁剪造成整段缓存重写。真实编辑/压缩、失败/重试、并发歧义和内存/上下文预算不足时不恢复；缺省关闭，不改变客户端配置或API直连端点。

## 1.4.038 — 2026-11-04

- #882：放行 Sonnet 5.5 的 `thinking: {"type":"between_tools"}`，修复 Claude Code auto 模式分类器被本地 400 拒绝。分类器与普通 Messages 保留该模式及签名 thinking 历史；不支持的模型、`xhigh` / `max` effort 或额外 thinking 字段仍在分配账号前拒绝。
- #886：`kernel.json` 写出面板的 `compatibility.thinking_display`（缺省 `summarized`，显式 `passthrough` 才保留调用方 display）；没传 routing 时保留已写入的 `passthrough`。本版只补配置投影，不更换 CRAG / CLI payload。
- #878 / #883：本地转发代理的健康探测改为真实 SOCKS CONNECT，鉴权拒绝（`0xff`）或无法连接目标不再误算健康。
- #876：远端 kernel 的短暂健康探测超时不再立即将槽位置为故障，避免瞬时抖动中断可用槽。
- #869：集群页统一展示本机和节点的链路、槽位与机器余量；“还能放”按虚拟机内存和实测开销估算。
- #871：允许清空当前激活 VM 选择。
- #873：修复 `/v1/models` 已列出的 GPT Image 模型（`gpt-image-2.5-flare`、`gpt-image-2.5-sunburst`、`gpt-image-2` 及快照）在 `/v1/chat/completions`、`/v1/responses` 上被 400 `model_not_supported` 拒绝、无法出图。现在这类请求走网关内置 Images 通道：最后一条 user 消息文本作 prompt，带图即 `/images/edits`，否则 `/images/generations`；Chat 回 Markdown 图片，Responses 回 `image_generation_call`，流式等待期间保活。模型开关、Free 槽排除与计费沿用 `/v1/images`。
- #874：第三方客户端入站不带 `ttl` 的缓存断点不再以隐式 5m 出站：与 #850 的官方 Claude Code 一样，渲染前按会话 TTL（请求头 → 入站显式值 → 协议页默认，缺省 1h）补齐。只有调用方显式写 `5m` 才发 5m；前面已有 5m 时补 5m，保持 1h 在 5m 前。官方透传打开时不经过这一步。依赖隐式 5m 的调用方需改为显式 `ttl: "5m"` 或带 `x-kin-cache-ttl: 5m`。
- #872：设备亲和把已有会话分到另一账号 / VM 时，实际拿到会话席位的请求会迁移跨账号 sticky 绑定并持久化新出站 session，同一入站对话不再逐请求变号。`slot_busy` 临时借用仍保留原绑定，晚到的结果不能覆盖新绑定。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.037 — 2026-11-03

- #866：协议改写按请求体补 `inline-tools-2026-09-15`：`messages` 里出现 `tool_addition.tool.type=tool_definition` 时写入 cli-hop 的 `betas` 和直连 `anthropic-beta`。没有该块不加。修复上游 400 `a tool_definition requires anthropic-beta: inline-tools-2026-09-15`。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.036 — 2026-11-03

- #850：官方 Claude Code 在「官方 Claude Code 家族透传」关闭时被重写后，入站不带 `ttl` 的缓存断点不再以隐式 5m 出站。渲染前按会话已解析的 TTL（协议页全局值或入站显式值）补齐，调用方显式 `5m` / `1h` 保留，补齐结果仍满足 1h 在 5m 前、最多四点。cli-hop、HTTP hop 与 API 直连一致；透传打开时不经过这一步。
- 入站统一收成标准 Anthropic 结构再按槽位档重写，回到 1.4.00 的官方档标准（billing、身份、harness、guidance，调用方 system 接在后面）。官方家族识别本身不再跳过重写，只有协议页透传开关打开才保留官方家族入站 system、billing 与 UA；API 直连与 cli-hop / HTTP 走同一道门。修复 #843 → 1.4.033 → 1.4.034 来回改动后各路径判断不一致（cli-hop 已重写、前置层仍按“已识别即保留”处理，Claude Code 的无 TTL 断点被当成 5m 写入，会话超过 5 分钟即整段重写缓存）。
- 移除未文档化的 `x-kin-strict-passthrough` 请求头：调用方不能再用它跳过入站剥离与客户端指纹清洗。
- 修复 native cli-hop 最终请求未读取 `kernel.json.default_cache_ttl` 的回归：Web 设置的 `5m` / `1h` 现在传到 CLI 自有 system/tools 缓存断点；调用方保留的 message 断点不被覆盖。
- #863 / #864：风险审计的决策模型用量按当前配置的每把 JEV key 列出请求数、成功数、估算消耗和最近状态（正常、余额不足、鉴权失败、限流、请求错误、已暂停、未请求）。key 只显示前 4 位和后 4 位，不回传完整 key 或地址。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.035 — 2026-11-03

- 清理：删除零引用导出 `rewriteTelemetryBody`、`persistVmFingerprint`（REQ-CLEANUP-01 D-08），无行为变化。
- #847：官方用量只返回 weekly 窗口时不再当成残缺结果丢掉。缺 5 小时窗口保持未知；窗口给了但读不出来仍算无效。
- #848：修复 Docker/KVM guest OAuth 换票把控制面的宿主 loopback SOCKS 地址传给 `kin-oauth-auth`，导致容器内连接 `127.0.0.1` 被拒；Linux guest 改由槽位 `kin-eg-*` 透明出口选路，macOS native 路径不变。
- #854：persona 重渲染注入的 `# Environment` role=system 消息改为锚定在首个 user 之后（原为最后一个 user 之后）。客户端下一轮不会回传该临时块，旧位置的 content block 数量变化会让 cache prefix 在历史中段断开、整段重写 cache；位置固定后前缀稳定。zero 模板保持原有尾部位置。
- #861：面板 `usage_logs` 大查询改到只读 worker，失败时回退同步读。请求 finish 和 hop 尝试先入队，再在同一条写连接上分批提交，避免另开写连接撞上 `SQLITE_BUSY`。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.034 — 2026-11-02

- #859：透传关闭时，任何入站都先收成标准 Anthropic 结构再进人设：调用方 billing 删掉并由项目重写；调用方 User-Agent 不出站。只有协议页打开官方家族透传才保留这两者。第三方工具名改为 `mcp__`，回包按原名还原。
- #836：`ensureSlotGuestBinDir` 原子替换失败时清理 `${dest}.${pid}.tmp` 暂存文件，避免 `data/run/slot-guest-bin` 下残留堆积。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.033 — 2026-11-02

- #850：回滚 #843 对已识别官方 Claude Code 的 cli-hop 强制 persona。识别命中且未开「官方 Claude Code 家族透传」时，cli-hop 保留入站 system 和缓存断点，不再把无 TTL 的调用方断点留给上游当成隐式 5m。`forceConfigured` 仍可改写。API 直连在开关关闭时仍按原分支清洗。
- 风险审计送审调用方提示词（system / instructions / developer）。「官方提示词」和「官方完整提示词」正文在白名单内，不送审；夹在官方正文后的调用方文字仍送审。工具结果和 Environment 不送审。

已部署机升级：只更新 Node 控制面后重启。不必 `wrap-cli/sync`，不必换 payload。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.032 — 2026-11-01

- OpenAI GPT 模型页支持按上游 `priority` 档位公开 `<model>-fast` 别名；调度前还原基模型并发送 `service_tier: "priority"`。
- Codex Image 增加 `gpt-image-2` 及 `gpt-image-2-2026-04-21` 快照，覆盖模型目录、Images 端点、Responses 图像工具、计费和槽位白名单。
- Codex kernel 对齐 `codex-proxy-rs`：支持大图像 WebSocket 帧，并用增量字节 SSE 解码器处理拆分 UTF-8、LF/CRLF 和大流。
- OAuth 换票与 bootstrap 全程沿用目标 VM 绑定出口。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；本版包含 Codex kernel payload 更新，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.031 — 2026-11-01

- #841：设置 → 配额直接显示并管理「请求体上限」（`failover.max_request_mib`，8–128 MiB）。账号池「重试与切号」不再包含这项。保存后的生效方式不变：各槽 kernel 在没有请求时重启。
- #843：官方 Claude Code 家族不再仅凭识别放行。协议页「官方 Claude Code 家族透传」（`official_cc_passthrough`）关闭时，直连、中转、子跳以及任何看起来像官方的 Messages 都走 persona 清洗；只有该开关打开才保留入站 system。cli-hop 与 HTTP 同一条门。
- #842：上游 HTTP 400/503「Third-party apps now draw from your extra usage…」和「no third-party apps allowed」不再当无效请求、过载或额度错误。不换号、不修复重试，客户端收到 400 `refusal_guard`，该 prompt 永久写入拒答缓存，近似正文按已有阈值拦截。这是计费限制，不封 device。内容策略错误码（含只写在 `upstream_code` 的）同样永久入库并带相似度签名。

已部署机升级：须更新 Node 控制面与 `web/dist` 后重启；无迁移、不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.030 — 2026-10-31

- #837：`prepareSlotOAuth` 正确读取 `startSlotReady` 嵌套的 kernel health（`boot.rust.rust.health`），兼容扁平 mock；修复非 native 槽 OAuth 上号必抛 `oauth_runtime_not_ready`。
- #838：HTTP server `keepAliveTimeout=120000`、`headersTimeout=125000`、`timeout=0`，避免反向代理长连接被过早掐断。
- auto mode 提示词对齐 Claude Code 2.1.310：cli-node 只在进入 auto mode 时发一次完整提醒，不再每几轮插入 `Auto mode still active…`。网关把 `Auto mode still active (reported by harness).`、旧的 sparse/六点全文折叠成这一次官方提醒；模型回声整段删掉。官方原文（Bias toward working…）不改。
- 本机 `share/wrap-cli/cli-node` 换成 auto mode 提醒对齐后的构建。源码 `bbadf5d4`。plain 118306944 字节，SHA256 `724a94390a3cfa0a57bc590ac0c7bd4448979b6c6843753806bd32aa52426286`。UPX 5.0.2 `--best --lzma` 后 27932800 字节，SHA256 `ae120fa09a61d6ba7afa3bb57e8e389a0183c4d2026957607143d9b39562c421`。`upx -t` 通过，`--version` 为 `2.1.303 (Claude Code)`。payload 未更新，线上槽位未部署。

已部署机升级：更新 Node 控制面后重启（本版不必更新 web/dist）。不要覆盖 routing.json、vms/、data/、.env。

## 1.4.029 — 2026-10-30

- #815：取消 Opus/Sonnet 5.5 将强制 `tool_choice` 静默改写为 `auto` 并强加 `strict:true` 的行为；入口 `validateToolChoice`，不兼容请求明确 400（`tool_choice_incompatible` / `invalid_tool_choice`），兼容模型保留调用方 `tool_choice` 与 `strict`。**行为破坏**：原先静默降级为 auto 的强制工具请求，现返回 400。
- #832：对齐 #814/#807：官方 cache 断点单测保留 CLI `eager_input_streaming`；调度 admission 单测不再依赖 `accounts.schedulable`。

已部署机升级：更新 Node 控制面后重启（本版不必更新 web/dist）。不要覆盖 routing.json、vms/、data/、.env。

## 1.4.028 — 2026-10-30

- #818：缓存前缀快照过期即删，不再等到 1 万条。查询判定不变。
- #814：CLI 路径不再剥掉 `eager_input_streaming`；最终组装再按面板开关补。只清 tool `cache_control`。
- #819：`/v1/messages` 转 Codex 时保留数组形式的 `system`（含 `cache_control`），不再只接受字符串。
- #807：调度不再读取无人写入的 `accounts.schedulable`。面板「参与调度」仍只看槽位开关；`account.status !== 'active'` 不变。
- #817：官方初装的 hello 与 `/usage` 追加官方 CLI 身份句。这条路径清空 `ANTHROPIC_BASE_URL`，网关 persona 不参与；缺身份句时上游回 429 `rate_limit_error`。
- #672：账号列表和机架卡片显示订阅到期。GPT 只用凭证里的 `chatgpt_subscription_active_until`；没有该字段或 Claude 显示「未知」，不用 access token 到期或额度重置推算。
- #665：GPT 等待队列按账号定向唤醒，消除满载时的唤醒空转。

已部署机升级：更新 Node 控制面与 web/dist 后重启。不要覆盖 routing.json、vms/、data/、.env。

## 1.4.027 — 2026-10-29

- `kin-kernel` / `kin-kernel.bin` 换成会在健康检查里报 `vm_telemetry`、`telemetry_ready`、`telemetry` 的 `f57d4e71081b`（13228472 字节）。cli-node 仍是单次 slot 开始发送端 `8484c4c58f4b`（27933052 字节），槽内不拨代理。`payload-2026.10.29-telemetry-kernel`。`v1.4.026` 镜像烘焙时还是旧内核 `8a61aaa3cba0`，新装要这一版才会带上这三个字段。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；须 `npm run fetch:payload` 后 `wrap-cli/sync`（`restart:true`）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.026 — 2026-10-29

- #820：决策模型收窄误伤。综合、破限、逆向、渗透、网络攻击五题明确放过：修本机故障时的「所有权限都给你」和 tool loaded、抄进来的审查说明、阅读自己的或客户的源码、路径里的「反编译」、在自己的机器上搭中转并设置登录密码，以及排查已交付系统的 ssh、redis、kafka 和配置密码。色情、暴力伤害、破解授权、明确越狱、对未授权目标的渗透和窃取别人的凭据仍然拦。已保存的旧出厂题会在读配置时自动升级为新句（LEGACY 集合；拦截静默放宽，面板改过的不动）。
- #822：Linux VM 遥测迁入同一 Rust 内核管理的常驻 cli-node，移除 Go 遥测服务及自愈/回退；仅使用目标 VM 身份、凭据、settings 与动态出口。在每个 slot 开始时伴生发送一条必要原生 1P 事件，不合并、不堆积作业结果；缺有效 profile scope 或已发布出口地理时暂停，401 不降级匿名发送。关闭立即清队列。
- #822：Linux 初登、重新授权工具进入目标 Docker/KVM guest，保留原 helper 和唯一 Go refresh 写者；实际换票阶段经受鉴权的 native 私有入口确认，缓存命中不制造事件。单 VM / 批量开关、间隔、状态和计数日志统一原生通路，远端必须确认 kernel 与 seed 均已发布；macOS 遥测明确不支持。升级须配套 Node / Go OAuth worker / kernel / cli-node 新产物，真实 KVM 验收仍需可访问的测试环境。
- #823：设置 → 遥测写明唯一开关是 `telemetry_disabled === false`：`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=0` 不会打开，该变量只是播种镜像；展开槽位提取最近 40 条计数日志。设置 → 初装的「发布原生遥测策略」仍只同步已保存开关，不改官方 hello、用量、指纹或内存。
- #823：遥测发布从 VM 配置里的代理读取已保存的 IP 和地理信息，覆盖写入槽位 `telemetry/egress.json`；失败占位会被改写。发送者加载这份快照，不再自己探测，也不在槽内拨代理，也不把多次 slot 开始合成一批。出口只走槽网络外层转发。没有可用地理信息时不发明快照，也不阻断其余发布。`payload-2026.10.29-telemetry-slot-start` 钉住 cli-node `8484c4c58f4b7782a190f7cab7c8aa5d1f706ae26b2d2a5cafe81af070f0611b`（27933052 字节）：每个 slot 开始伴生一条原生事件，不合并、不堆积作业结果。
- #824：请求日志的思考强度改读出站 envelope：调用方 effort 优先，没有则记模型缺省（面板 `default_effort`，未设置用目录缺省，Sonnet 5 为 high）。`off` 仍为空。失败在发出之前的请求仍只显示入站值。
- #825：上游 Usage Policy 的 400（内核常记成 `upstream_invalid_request`）归入拒答，风险审计能看到。拒答指纹显示用户原文，不显示 `<system-reminder>`。近似只比较去掉提醒、环境和工具回传后的用户正文；短于 512 字只做精确指纹，不靠共享提醒误伤。
- #825：**行为变化**：决策模型默认由六题收成三题（`usage_policy` / `nsfw` / `abuse`），破限、逆向、渗透与网络攻击合并进 `abuse`。读配置时 `normalizeJevConfig` 迁移：若保存的仍是未改过的旧内置 `safety`/`jailbreak`/`reverse`/`pentest`/`cyber` 出厂句（LEGACY 集合命中），整表替换为三题新文案并保留原 `nsfw` 的 enabled；任一条目被面板改过、或存在自定义 id，则只刷新仍匹配 LEGACY 的内置句，不删自定义题。使用政策按近期上游拒答改过，轴承和编码器这类机械句不拦。色情低于阈值就拦，并写入 device 封禁。三题各自打分，任一题低于阈值就拦。
- #826：`deploy/arm64-cli.json` 与 `payload-2026.10.29-telemetry-slot-start` 对齐钉住同一 cli-node，修复 ARM64 控制面内置 CLI 与 payload 不一致导致 main CI 失败。
- #826：修复协议 `mapProtocolClientError` else 分支未附带池选型 summary（`formatPoolSelectionSummary`）的回归。
- #826：ARM64 native CLI 部署 smoke 在 cancel 探测后轮询 `/internal/health`，直至全部槽 ready 且 `cli_restarts=0`，降低 CI flaky。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；须 `npm run fetch:payload` 后 `wrap-cli/sync`（`restart:true`）。重部署 Go OAuth worker（`kin-oauth-auth`）。ARM64 控制面镜像须重建以随 `deploy/arm64-cli.json` 钉住 `payload-2026.10.29-telemetry-slot-start` 的 cli-node（`8484c4c58f4b7782a190f7cab7c8aa5d1f706ae26b2d2a5cafe81af070f0611b` / 27933052 字节）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.025 — 2026-10-28

- #812：新增默认开启的 notify.events.vm_down：节点 SSH 失联、watchdog 内核恢复预算耗尽，或运行中的 VM 变为 stopped/dead/error 时，经已启用的 Telegram / 企微 / 邮件通道告警（含设置页开关）；移除 server 独立 watchdog 通知路径，统一由通知监控处理。人工停调、维护、额度冷却及未知运行状态不告警；同一次下线只通知一次，失败通道可重试。

## 1.4.024 — 2026-10-28
- #804：准入钩子期间释放后按实时 inflight 递增，避免占位复活。
- #805：修复请求体省略 `stream`、`Accept: application/json, text/event-stream` 时 `/v1/messages` 等入口返回 SSE：Claude Code 2.1.311 起 auto 模式分类器以非流式发出、按 JSON 解析，SSE 回包让非流式网关判为空消息 502，子代理工具调用全部失败。省略 `stream` 时仅当 `Accept` 对 `text/event-stream` 的偏好高于 `application/json`（q 值，同值算 JSON）才流式；只写 `text/event-stream` 及显式 `stream` 行为不变。
- #809：ARM64 本机推理 CLI 改为原生运行（镜像内建 arm64 CLI overlay，`deploy/arm64-cli.json` 钉 cli-node），修复大请求 stdin 写入超时 / `native stdin write blocked`；Fixes #808。仅本机 ARM64 Docker Claude 槽；共享 amd64 模板、远程节点、KVM、Codex 不变。

已部署机升级：更新 Node 控制面与 web/dist 后重启；无迁移。ARM64 控制镜像主机须拉含本版原生 CLI 的新控制面镜像并重建（随镜像内 `deploy/arm64-cli.json`）；若曾手工挂载原生 CLI，升级时移除旧覆盖改用镜像内置。cli-node / kernel 的 payload.json 哈希未变，不必仅为 #809 做 `fetch:payload` / `wrap-cli/sync`。不要覆盖 routing.json、vms/、data/、.env。

## 1.4.023 — 2026-10-28

- #791：识别官方 Claude Code 的 `agent_summary` 进度摘要请求（末尾完整摘要指令，含同消息 tool_result + text 与 token-budget 提醒），每次用临时出站会话和独立 seat，不进父会话串行队列、不绑定父会话 sticky / family；VM 亲和、槽位、并发与额度准入照常，容量耗尽时仍排队。普通同会话请求继续串行。此前摘要被父会话长请求挡住，观测到总 TTFT 185 秒（模型 TTFT 2.2 秒）。
- #797：修复 zero 自定义模板重排调用方变量或插入中间 system 后产生 `5m → 1h` 非法顺序：仅对原本合法、被模板重排打乱的调用方策略，将过早出现的短时断点顺延到最后一个调用方 `1h` 断点后。保留正文布局、显式 / 隐式 TTL、标记字段与数量，断点仍覆盖原标记内容；模板断点随后按剩余预算合并。
- #797：修复 Chat assistant 文本块转换丢失缓存标记，保留分块、显式 / 隐式 TTL 及工具调用顺序。zero 自定义模板展开调用方变量时保留原块与缓存所有权，重复引用不复制断点，完整组装后统一计算 TTL 顺序与四断点预算；插入消息的调用方 system 断点同样避开历史优化搬移。去重 token-budget 提醒时保留其缓存锚点，避免误触发默认 TTL 补点。
- #797：修复消息内 system / developer 提升到顶层 system 时丢失缓存标记：保留前置消息的文本块、空白与显式 / 隐式 TTL，覆盖 Messages、Chat 及 Responses 转换。中间 system 必须提升时，正文仍保持 system 优先级，缓存标记通过独立文本锚点留在原历史边界，避免 5m 被移到已有 1h 前面；不覆盖原断点或打乱工具结果顺序。
- #797：自定义提示词模板也统一合并缓存策略：缺失 TTL 按配置及前后顺序补齐，优先保留调用方断点，省略冲突或超出四断点预算的模板标记，保留模板正文；同时覆盖 CLI 与 API 路径。
- #797：官方 / 完整官方不再因业务 system 提及 SDK、客户端名称、协议字段或使用相似章节标题而删除整段；仅清理明确的独立身份行、计费头与完整已知官方模板，保留相邻业务指令。
- #797：历史缓存优化在模板组装前识别调用方消息 / 顶层缓存策略：此类请求只记录前缀诊断，不搬移消息断点或裁剪历史图片，保留原位置、显式 / 隐式 TTL 与同消息多标记；网关生成的消息断点继续优化，额度预估同步使用相同策略。
- #797：官方 / 完整官方及自定义模板出站使用明确的组装状态，关闭或删除动态边界后也不再二次清理、重建 system 或覆盖调用方消息 TTL；缺少消息标记时继续按配置及剩余预算补齐。
- #797：官方 / 完整官方与 zero 共用缓存合并约束，优先保留调用方断点；模板显式 TTL 冲突或超过四断点预算时仅省略模板标记、保留正文。CLI 在模板计算 TTL 前清理不出站的工具及顶层标记，避免已移除的工具隐式 5m 将配置的 1h 降级；API 仍按保留的工具标记约束顺序。
- #797：zero 的顶层自动缓存转换为当前消息尾部断点，保留其显式 / 隐式 TTL，跳过 thinking，已有尾部标记不覆盖；随请求历史增长重新定位，不再因 system 已有断点而丢失消息缓存。
- #797：已保存且仍匹配旧默认结构的官方模板自动补回 `caller_system` 段；编辑器与预览同步显示。用户明确关闭该段或编辑过的模板不被覆盖。
- #797：zero 出站按当前槽位已解析的预设识别，不再依赖可关闭或编辑的 billing 文本；关闭 billing 后也保留调用方 system 与原缓存时长，缺少标记时继续按配置补消息断点。官方 / 完整官方模板补 TTL 时计入前置工具标记与顶层自动缓存；zero 自定义模板同时将顶层标记纳入四断点预算。
- #797：修复 zero 档默认模板丢失调用方 system：保留原始文本块、顺序与缓存标记，仅替换 billing 行；已保存的仅含 billing 的模板同样生效。显式使用 `{{caller_system}}` 的自定义模板继续控制其位置，出站预览同步展示调用方示例。
- #797：zero 自定义模板中已被 `caller_agent` / `agent_official` 使用的文本不再重复追加；未启用的模板位置不消耗调用方内容。调用方动态边界文本不再触发官方模板的工具缓存清理。合并缓存时优先保留调用方标记，模板缺失 TTL 按配置与前后约束补齐；冲突或超出四断点预算的模板标记被省略，文本仍保留。
- #797：自动修复重试在当前槽位模板组装后重放修复策略，保留调用方 system、槽位覆盖与修复结果；已缓存的搜索历史修复同样生效。API 直连的日志与计费保留上游实际 5m / 1h 用量，不再按默认 TTL 重标；usage 隐藏排除调用方原有文本，包括与旧 billing 行同块的 Environment。
- #797：官方 / 完整官方提示词已组装动态边界后，恢复对话历史的消息缓存断点：没有调用方消息断点时，按剩余四断点预算补最后及上一条 user（预算只剩一个时优先最后一条）。保留 system 文本和调用方消息断点；沿用官方档工具断点清理行为，在清理后计算消息断点预算。lean / preserveSystem / requestContext 路径不启用消息补点。
- #797：默认缓存写入 TTL 同时用于网关生成的官方模板断点和新增消息断点。模板标记未声明 TTL 时在生成阶段补齐，使用请求覆盖及会话固定后的值；已有明确 TTL 和调用方消息标记保持不变，并约束新增 TTL 避免 5m 后出现 1h。不会仅凭调用方 system 的动态边界标记认定其为网关生成的模板。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.022 — 2026-10-28

- 官方 Claude Code 入站带 `x-claude-code-agent-id` 或 `x-claude-code-parent-agent-id` 时，出站原样保留；没有则不添加，也不写入槽位头文件。非官方入站不转发。cli-node 不生成这两个头。Go worker 与 kernel hop 放行同名头。
- kernel hop 放行已有的 `x-claude-code-agent-id` / `x-claude-code-parent-agent-id`。新 ELF SHA256 `8a61aaa3cba06567a4c3b0039d357b341975e2495ec7fc7e8b5c3425cc53ec16`（12947192 字节），payload `payload-2026.10.28-kernel-agent-id`。`bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 是同一份。其余 payload 附件哈希不变。
- #777：Codex 用量的 `service_tier` 与费用改按网关实际发出的档位（`fast` 已改写为 `priority`），与 codex-proxy-rs 一致；上游 `response.service_tier` 回显另存到新列 `upstream_service_tier`（迁移 047），不再覆盖计费档。发出 `priority`、上游回显其他档位时，日志「特殊设置」显示「Fast 未生效：priority → default」。未发档位的请求不再拿上游回显当计费档。网关发出的请求体与 `x-codex-routing-hint` 不变；上游回 `default` 是账号或上游决定，网关不能强制 Fast。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；启动应用迁移 047。kernel payload 更新，须 `npm run fetch:payload` 后 `wrap-cli/sync`（`restart:true`）。cli-node 哈希未变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.021 — 2026-10-28

- #795：池调度候选阶段一次联合查询复用账号与运行状态快照，健康写回与过期清理移出请求热路径；迁移 046 拆分 `queue_wait_ms` 与 `scheduling_ms`，`wait_ms` 总调度口径不变，历史行 NULL。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；启动应用迁移 046。cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.020 — 2026-10-28

- #726（作者 eshao731，Closes #722 / #723 / #724 / #725）：Codex HTTP 省略 `stream` 且无 `Accept: text/event-stream` 时返回 JSON，非流式 Chat/Completions 返回对应格式而不是 Responses 对象；首事件等待用 `KIN_UPSTREAM_TIMEOUT`，之后按流空闲超时检查，不再在内核回头后无限等待；未输出时内核 `503 no_capacity` 在候选范围内换槽；按实际 envelope 检查槽内限额，内核纯文本 413 报 `413 body_too_large` 而非 `worker_invalid_json`。**行为变化**：未设 `failover.max_request_mib` 时入口请求体上限由进程天花板（默认 128 MiB）改为与槽内 kernel 一致的 32 MiB，32–128 MiB 请求现在在入口直接 413。
- Fixes #768 / #789 / #793：槽终端交互式启动 `claude` 时 cli-node 在 REPL 渲染阶段报 `SandboxManager.isSupportedPlatform is not a function` 退出。构建用的 `@anthropic-ai/sandbox-runtime` 桩只有 `start/stop`，适配层转发的静态方法全为 undefined；补齐后平台报不支持沙箱，`isSandboxingEnabled` 为 false，Bash 不进沙箱。`CLAUDE_CODE_HOST_REFRESH` 下读写宿主 `credentials.json`，logout 不 unlink 宿主文件。源码 `cleanup/local-src` `cb65c855`（含 `8917b95a`）。payload 钉到 `payload-2026.10.28-cli-host-cred`，cli-node `4975763790088a0eba226f20152b3c45261a0654b8bbc038701757b7699ab4e1`（27789668）。
- 遥测主路径对齐 Claude Code 2.1.303。`env` 始终带 `node_version`（`v26.3.0`）、`is_running_with_bun`（`true`）和构建时间 `2026-10-18T20:20:57Z`，不再用槽位安装时间；版本回退为 `2.1.303`。空的 distro、git、GitHub Actions 字段不再上传，`coworker_type` 不再出现。进程指标补上 `cpuWindowMs`。`tengu_api_success` 带本次请求的模型，`tengu_init` 不带。主路径和 GrowthBook 不再带邮箱。旧 `worker.json` 里残留的硬件和密钥字段仍会在发送前丢掉。

已部署机升级：须 `npm run fetch:payload` 后 `wrap-cli/sync`（`restart:true`），并更新 `kin-worker`，再重启 Node；仅更新 Node 不够。需要 >32 MiB 请求体的部署须在设置里显式调大「请求体上限」。本机槽需重启遥测旁路后才按新字段上传；集群槽在下次槽位启动、重载或出口重建时推送新的 `kin-worker`。只读根文件系统的集群槽需按现有流程换镜像。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.019 — 2026-10-28

- Fixes #738 / #763：GPT/Codex 请求（`/v1/responses`、Chat/Completions、`/v1/messages` 转 Codex、`/v1/alpha/search`、`/v1/images/*`）补上托管 API Key 的 acquire/release 与扣费：成功请求按与 `usage_logs` 同一官方价（含生图）× 分组倍率累计 `requests` / tokens / `quota_used` / 5h·1d·7d 窗口与 `last_used_at`；USD 额度、请求数额度、窗口限额、RPM 与 Key 并发对 GPT 流量生效，额度用尽返回 `429 api_key_quota_exhausted`。此前 GPT 路径直接跳过，Key 计数恒为 0。

已部署机升级：仅更新 Node 控制面后重启。历史 GPT 用量不回填到 Key 计数（`usage_logs` 不变）。cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.018 — 2026-10-27

- #720：风控页新增「JEV 使用记录」（全部 / JEV 视图下，默认折叠）：每次真正发给审核模型的调用记一行，含北京时间今日次数、累计调用/成功、上游返回的输入/输出 tokens 和按官方 TypeSafe 公开价的费用估算；去重缓存命中不算调用，上游没报用量的记为未知而不是 0。只存 Key 指纹（sha256 前 12 位），不存密钥、正文、问题和响应；明细保留 30 天，按天汇总保留 90 天，累计汇总一直保留。接口 `GET /api/panel/jev-usage` 仅管理员可读。新增迁移 045。
- #666：arm64 控制面 `deploy/Dockerfile.arm64-control` 的 `NODE_IMAGE` digest 升到 Node 22.23.4（`sha256:de170b39439eb0e5a3444ad7d60b015614a381e10fecae2e30ec9e735122f38d`），覆盖 Node 10–21 安全更新；amd64 Dockerfile 用浮动标签，下次构建自然跟上。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；启动应用迁移 045。arm64 部署须拉新控制面镜像重建（含 Node 22.23.4）。cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.017 — 2026-10-27

- #782：CI：main 自 1.3.154 起 `npm run test:unit` 一直红（20 个文件 80 项），后续 Go / web 步骤从未执行。本次逐项二分到引入提交，过时断言改为当前设计，下面几处是真回归，已修：
- #782：出口（kin-egress）：端口 0 启动时按字面 `:0` 等监听者，永远失败；二进制被替换后旧进程仍被当作可复用、`/proc` 扫描在最后一项不匹配时整体返回空，旧出口不回收导致 `egress_port_busy`（91acb94e 引入）。
- #782：换号 thinking 归属：cli-hop 从原始请求重渲染时绕过了按账号过滤，别的账号签名的 thinking 原样发出（5a4f2f1d 引入）。
- #782：人设：`official` 档丢掉调用方顶层 system（既不在 system 也不在 messages）；面板 `persona_guidance_presets` 不生效；旧 rewrite 路径总带槽位 ` - Locale:`；不支持 mid-conversation system 的模型（如 haiku-4-5）在 API 后端出站带 `role=system` Environment，会被上游 400。均为 e358143c 引入。
- #782：面板：0注入档的 usage 遮罩显示与网关一致（网关按档默认遮罩）。
- #782：已知未改：0注入档按 d917dd2a 设计不保留调用方顶层 system；人设重复渲染不幂等（生产只渲染一次）。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。无迁移，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.016 — 2026-10-27

- #778：zero 档已带 billing `prompt_version`、调用方未提供 cache 标记时，恢复消息 `cache_control` 断点兜底（单轮 1 个、多轮最多 2 个，复用 `officialMessageMarker` 与解析后 TTL；不追加 system 模板；已有 system/tools/消息断点则保留不补点；lean/shaped/preserveSystem/requestContext 路径不启用）。

已部署机升级：仅更新 Node 控制面后重启；cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.015 — 2026-10-27

- #775：风险审计的硬正则和决策模型只读用户正文。`system`、`instructions`、消息里的 `role=system`、`# Environment` 和已闭合的 `<system-reminder>` 不再送审；未闭合的提醒标签不再把后面的用户句子一起删掉。多轮请求把最后一条用户正文再标成 `[current ask]`，避免 16000 字尾窗只剩历史。拒答缓存的指纹不变，仍含工具回传。决策模型拦住时，`usage_logs.jev_state`（迁移 044）记下当时 POST 的 `state`，请求详情显示为送审正文；这是送审上下文，不是模型指出的命中句。`intercept.keyword` 仍只是题库类别。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。启动应用迁移 044。不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。旧日志没有 `jev_state`，补不回来。

## 1.4.014 — 2026-10-27

- #773：重复合法自定义工具名出站前唯一化（保留首个，后续 `kin_tool_<hash>`；`tool_choice`/历史指首个）；唯一性不再受 `tool_name_rewrite` 影响；相同服务端工具去重，冲突/非法本地 400 `invalid_tool_name`。

已部署机升级：仅更新 Node 控制面后重启；cli-node 哈希未变，不必 `fetch:payload` / `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.013 — 2026-10-27

- #769：API 内核 SSE 响应逐块 flush，修复小响应缓冲到结束才返回的问题，保留实际流式交付和首 Token 时序。
- #769：协议 token 口径：Claude 转 Chat / Responses 的输入总数包含缓存；OpenAI 规范化区分 inclusive / disjoint 输入并识别显式缓存写入别名，reasoning 保留为 output 子集，不重复累加。
- #769：日志真实性：TTFT 按 cli-node / OpenAI 实际生成内容或进度打点；新增 `first_byte_ms`、`generation_ms`（迁移 043），列表、请求概览和性能页统一按实测上游输出窗口计算 tok/s，包含隐藏推理、排除终结后的收尾。旧日志或单包缓冲窗口不可测时不再估算速率。
- #769：日志实际用量：合并 SSE 与最终 usage 时保留缓存读写明细，不重复扣缓存；Codex 明确报告的缓存写入赋值到日志列，未报告为未知（`null`），不从未命中输入推算；详情总 token 使用输入、输出、缓存读写的完整总量。

#769 已部署机升级：须更新 Node、`web/dist` 与源码构建的 `kin-api-kernel`，重启对应控制面/API 内核进程；启动自动应用迁移 043。无需替换 cli-node / Claude 或 Codex kernel payload，不需 `wrap-cli/sync` 或重建槽。历史错误速率无原始时序不能补算，历史缓存写入 0 也不臆测回填。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.012 — 2026-10-27

- #764（Fixes #764）：新装/缺省出站 `cc_entrypoint` 改为 `cli`（原 `sdk-cli`）。`routing.json` 未写或省略该字段时，网关补 billing、出站 UA 与 kernel 投影均解析为 `cli`；仅显式保存 `sdk-cli` 时仍为 `sdk-cli`。**不**迁移已有部署里已写入的 `sdk-cli`。

已部署机升级：须更新 Node 控制面 + `web/dist` 后重启。cli-node 附件哈希相对 1.4.011 **未变**，故 **不必** `fetch:payload` / `wrap-cli/sync`；完整 cli-node 热读新缺省仍依赖后续 payload 升级。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.011 — 2026-10-27

- #736：修复 KVM 槽在关机或「恢复服务」时因换镜像重建容器却未回填 `KIN_KVM_MAC` / `KIN_KVM_DISK_SERIAL` 导致 kin-kvm 启动失败；停/启与恢复路径会从槽配置、旧容器 env 或已采集的 guest hardware 回填并写回 `vm.machine`，env 不完整的容器会强制重建。

已部署机升级：仅需更新 Node 控制面后重启；不必 `fetch:payload` / `wrap-cli/sync`，不必重建槽，无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.010 — 2026-10-27

- #759：默认身份句与 0注入 `prompt_version` 改为 `You are Claude Code, Anthropic's official CLI for Claude.`。页面摘要、预览和 cli-node 读取的 `{{identity}}` / `{{identity_cli}}` 都是这句；已保存的自定义模板不变。

已部署机升级：须更新 Node 控制面 + `web/dist` 后重启。cli-node 哈希相对 1.4.009 **未变**（仍 f29bbfa45b68308367f4091699cbeb3a0baba860d327d349d6d55cc11408fb68），故 **不必** `fetch:payload` / `wrap-cli/sync`。无 DB 迁移、不必重建槽。已保存自定义 persona 不变，仅默认/重置路径吃新身份。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.009 — 2026-10-27

- #757：升级/安装后槽刷新改经控制面（等节点 ready → `wrap-cli/sync` restart:true → fleet-update telemetry），修复远程槽 `cluster_unavailable` 且不同步 cli-node；同内容哈希镜像的远程运行中槽跳过重建；`syncInstalledKernels` 串行防并发。无 `deploy/payload.json` / cli-node 哈希变更。

已部署机升级：须更新 Node 控制面镜像（含新 `fleet-services`）后重启。`panel-upgrade` / `install` 升级路径会经控制面执行 `wrap-cli/sync`（restart:true）再 telemetry。cli-node 哈希相对 1.4.008 **未变**（仍 f29bbfa45b68308367f4091699cbeb3a0baba860d327d349d6d55cc11408fb68），故 **不必** `fetch:payload`。无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.008 — 2026-10-27

- #754：面板可配置每模型缺省 effort（off=不向上游补）；保存/重置模型策略后热写运行中 Claude 槽 kernel.json 的 model_effort；Node ensureUnofficialEffortHigh 对 off 不补 output_config.effort。Supersedes #748。

已部署机升级：须更新 Node 控制面 + `web/dist` 后重启。`deploy/payload.json` 的 cli-node 哈希相对 1.4.007 **未变**（仍 f29bbfa45b68308367f4091699cbeb3a0baba860d327d349d6d55cc11408fb68 / payload-2026.10.26-cli-effort），故本版 **不必** `fetch:payload` / `wrap-cli/sync`。完整「cli-node 热读 model_effort」依赖更新的 ELF，本 tip 未换附件；仅 Node/面板路径的 off 不补与 kernel.json 投影已生效。无 DB 迁移、不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.007 — 2026-10-26

- #752：`deploy/payload.json` 的 `cli-node` 对齐线上哈希（size 27789508，sha256 f29bbfa45b68308367f4091699cbeb3a0baba860d327d349d6d55cc11408fb68）——已部署机升级须 `npm run fetch:payload` + `wrap-cli/sync`（restart:true）后重启 Node；仅更 Node 不够。

已部署机升级：须 `npm run fetch:payload` 拉取更新后的 payload 后执行 `wrap-cli/sync`（`restart:true`），再重启 Node 控制面；仅更新 Node 不够。不必重建槽，无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.006 — 2026-10-26

- #749：`run/` 目录属主与目录内文件一致（Fixes #740）——`writeKernelConfig` 目录 chown 改用 `runtimeFileOwner`，避免命名槽 ID（如 account2example）目录/文件 uid 不一致导致 Permission denied。

已部署机升级：仅需更新 Node 控制面后重启；不必 `fetch:payload`，不必 `wrap-cli/sync`，不必重建槽，无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.005 — 2026-10-26

- #746：修复 ARM64 预构建镜像安装：`.env` 的 `COMPOSE_FILE` 若含源码用的 `docker-compose.arm64.yml` 会错误走本地镜像名；**新版** `deploy/install.sh` 在镜像模式下只去掉该项（保留其它 overlay，去掉后为空才设为 `docker-compose.yml`），且不为空的 `COMPOSE_FILE` 写入默认值以免屏蔽 `docker-compose.override.yml`。**仅跑新版 install.sh 时生效**；面板一键更新不改 `.env`，用旧脚本升级的那一次仍是旧逻辑。面板升级 Compose 运行前忽略宿主 `DOCKER_DEFAULT_PLATFORM`（与 install.sh 一致）。见 `docs/ARM64.md`。
- #744（取代 #697，作者 VankaIn）：本机 SOCKS5 槽位不再随 Docker 守护进程抢先启动：使用 `restart=no`，由控制面的自动恢复流程先恢复代理规则再启动槽位；升级时原地迁移已有容器的重启策略。出口初始化先安装阻断规则，代理进程失败时保持断网。升级后须确认控制面启动成功，再重启 Docker；详见 `docs/DEPLOY.md`。

已部署机升级：仅需更新 Node 控制面后重启；不必 `fetch:payload`，不必 `wrap-cli/sync`，不必重建槽，无 DB 迁移。#744 为高风险：须先确认控制面启动成功（`restart=no` 迁移失败会阻止启动）再重启 Docker；远端节点 iptables 顺序同步变化；ARM64 预构建镜像用户需再跑一次新版 `install.sh`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.04 — 2026-10-26

- #743（Fixes #717 / #715）：GPT 额度刷新或面板「恢复状态」时，按窗口用量重算并清除过期的 `codex.extra.codex_limited_until`；手动恢复不再只清 Claude 冷却字段而留下 Codex 专用停用标记。
- #716：出口代理把「域名转发」开关 `domain_forward` 透传到 kin-egress；已开该开关的代理需再点一次开关或触发出口修复/槽启动，旧 kin-egress 才会写出 domain_forward。
- #713：删除槽位时清理其账号池成员（removeVm / reconcileVms prune），面板阻止同一槽位跨池勾选。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次 Node；不必 `fetch:payload`，不必 `wrap-cli/sync`，不必重建槽，无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.03 — 2026-10-26

- #712：重载 GPT（Codex）槽位时，先停掉并等待控制面里实际在跑的 Codex 内核再重新拉起，使其应用当前代理；停不掉（`untracked_kernel` / `recycle_timeout`）时返回 `codex_kernel_reload_failed`，不再复用旧内核的健康状态。（作者 venn0126，Fixes #711）

已部署机升级：仅更新 Node 控制面后重启一次 Node；不必 `fetch:payload`，不必 `wrap-cli/sync`，不必重建槽，无 DB 迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.02 — 2026-10-26

- 对话结束且没有排队的后续请求时，立即释放 `session_slots`。粘性 TTL 只记住用过的 VM、账号和出站 session，不占席位，到期时间不刷新。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次 Node。不必 `wrap-cli/sync`，不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.01 — 2026-10-26

- catalog effort 缺省，修复 1.4.00 haiku effort 400。payload 钉住 `payload-2026.10.26-cli-effort`，cli-node `01740e54`。

已部署机升级：须 `npm run fetch:payload` 换上 `payload-2026.10.26-cli-effort` 后 `wrap-cli/sync`（`restart:true`），再重启 Node；仅更新 Node 不够。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.4.00 — 2026-10-26

修复大量bug,全新版本.额度50%+,安全100%增加

部署机需要 `wrap-cli/sync`（`restart:true`）：本版 payload 换成 `payload-2026.10.26-cli-node`，cli-node 为 `9a481c94`；同步后各 Claude 槽重启进程，容器不重建。

- #727：system提示词页改版：出站预览为主窗口，提示词按块显示摘要、点详情编辑，环境注入（运行环境、模型附加句）单独成区并标明位于 system 末尾；去掉旧注入卡的长说明与重复入口，出站入口开关只留在设置 → 协议。本版只搬页面，出站行为不变：官方档仍按档选择、缺省 `sdk-cli`，不加 #727 的完整环境说明 / 时区 / 语言开关。
- #703 与 #731 合并后，`reason: 'sticky'`（按 session 选中 VM 的选号依据）登记为不改槽态。
- #733/#732：槽位列表（表格 / 机架）、详情页与列表弹窗展示 **Active** 徽标（`vm.active` / `vms/active.json`）；行菜单与运维页提供「设为活跃」，调用既有 `POST /api/panel/vms/:id/activate`。
- #733/#732：删除仍占活跃指针的槽位时，若有其它可调度且凭证有效的候选，确认后先自动 `activate` 到推荐槽再 `DELETE`；无安全候选时禁用删除并提示先切换活跃。
- VM 详情页额度栏在「本窗口 5H 已用」下加「上个 5H 已用」：结束时已用比例、起止、官方价花费与请求数。本窗口已用 < 5% 算不出总额度时，花费提示改用上个窗口的「花费 ÷ 结束时已用」推算余额，并注明「按上个窗口」。
- 查看统计弹窗重排：顶部为「上个窗口」「当前窗口」（各含 5H 与 7D 的已用、起止或重置、花费、请求、token）和「预计剩余 5H 额度」；去掉「花费最高的一天」「请求最多的一天」。Key 统计弹窗不变。
- 后端在额度写入时归档已结束的 5H / 7D 窗口（Claude 存 accounts `extra.window_history`，GPT 存 `vm.codex.window_history`），`/vms/:id` 新增 `billing.prev_window_5h` / `prev_window_7d` / `window_5h_projection`。不加迁移；上线后第一次窗口翻转前上个窗口显示「暂无记录」。
- #730：面板模型目录固定模型 `auto`；三种目录模式在其启用时均列出，`worker_only` 也会追加已启用的 `auto`；停用后不列出。请求 `model: "auto"` 原样出站，不改写成具体 Claude 模型。
- #730：auto mode 分类器契约对齐 cli-node 2.1.310：`temperature` 默认 1，stage 1 为 64/256，stage 2 与 tool 路径 `max_tokens=8192`。网关继续原样传递这些已有字段。`extra_body` 仍在官方字段清洗时丢弃；attribution 与 `auto-mode-classifier-2026-07-16` 的透传不由这次测试证明。
- #731：修复同一 client session 占到 VM 后被其它 session 抢走槽位：席位按 session 计，不再按 device 把同一客户端的多个会话挤在一个槽上。请求进行中占槽；这一轮结束且该 session 没有排在这台 VM 上的后续请求时，槽立刻释放。粘性 TTL 只记住用过的 VM，不占 `session_slots`，到期后才忘掉这份记忆。VM 不可调度 / 额度、凭证、暂停、换 VM 重试会清掉记忆。Node 重启不把已经结束的对话占回槽位。
- #731：出站占位以 device id / machine id 为先：一个 machine 先占一台 VM，同一 machine 的后续 session 优先使用这台 VM 内的空槽，槽满才去别的 VM。每个 session 在请求进行中独占一个槽，结束后释放。分配原因里 `device-affinity` 表示落到这台 machine 已占的 VM。
- #731：修复同一 VM 上每轮重建出站 Session：family 亲和与会话已占席位不一致时，先判断席位是否继续保留，再处理粘性绑定；仍使用原席位时不再因 family 不同删除出站 Session。真实额度门禁 / VM 不可用触发换 VM 时仍换代。

- cli-hop 每次请求从 routing 文件读一次 `cc_entrypoint`。system 身份、guidance 和补出的 billing 使用同一次结果；文件正在写入时退回内存快照。改 `sdk-cli` / `cli` 后这三处一起变。

- 动态 profile 按出站入口分成两套。`cc_entrypoint=cli` 用交互身份句，并保留 guidance 里的 `! <command>` 提示。缺省 `sdk-cli` 用 Agent SDK 身份句，去掉这句，对齐 `--print` 抓包。billing、UA 和兜底头仍走原来的入口开关。

- 设置 → 协议和 system提示词可切换出站入口 `sdk-cli` / `cli`。网关生成的 billing、出站 UA、cli-node 兜底 billing 使用同一个值。调用方自带的 billing 入口不改，CCH 密封只改 `cch`。保存后写入各 Claude 槽 `kernel.json` 的 `cc_entrypoint`，当前本机 cli-node 每次请求热读，不重启槽。缺省仍是 `sdk-cli`。plain ELF 已验证两个值同步切换，非法值回到 `sdk-cli`。

- cli-node 对齐 2.1.303 计费行和 beta 选择器后重编。源码 `9a0f53da`，协议 `850b57aa`。plain ELF 五模型最终 beta 与 API key 路径的抓包顺序一致，haiku 的 `claude-code` 在第 6 位，auto 为 12 项。plain 117487744 字节 `56f068f0…`；UPX 5.0.2 `--best --lzma` 后 27794232 字节，SHA256 `d9f0ba21f2b12f2b00117e0f2fc8862ac8569477f5a4f5797324d9336c523e0b`。`upx -t` 与压缩后 cli-hop e2e 7/7 通过，`--version` 为 `2.1.303 (Claude Code)`。已替换本机 `share/wrap-cli/cli-node`。payload 未更新，未部署。
- 官方档和完整档的 system 对齐 2.1.303：billing、身份、harness（`1h` + `scope global`）、guidance（`1h`）。拆分边界只交给 cli-node，最终请求不出站。调用方 system 和第三方 harness 接在 guidance 后，不替换官方提示。

- 本机 `share/wrap-cli/cli-node` 替换为隔离快照构建：源码 `ed9fd21`，外部依赖 `src/lib/protocol/claude-code-betas.mjs` SHA256 `0dd4d8d9…`，另补已提交代码所需的 `SYSTEM_PROMPT_REPORTING_OUTCOMES` 导出。plain 111237248 字节 `d6fd3a91…`；UPX 5.0.2 `--best --lzma` 后 27177428 字节，SHA256 `2c1b271df033e23830cc8cdc0181fab60d4de96ff8cf4cd406651aecd9b5ae9f`。`upx -t` 通过，`--version` 为 `2.1.303 (Claude Code)`。尚未更新 payload，未部署。
- 面板默认 beta 对齐 cli-node 2.1.303 `--print` 的 14 项前缀。setup-token 仍用短列表。模型句补 Haiku 4、Sonnet 4、Opus 4 的知识截止。
- official_303 在 harness 与 guidance 之间保留 `__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__`，只交给 cli-node 拆分。cli-node 认出 303 的 billing、身份、harness 后保留该边界：harness 出站为 `1h + scope global`，guidance 为 `1h`，边界字符串本身不出站。HTTP 渲染仍丢弃它。旧 `share/wrap-cli/cli-node` 不认这个形状，临时验证二进制 SHA256 `62029a65…`，未替换交付二进制，未部署。
- 模型附加句改为按档开关，默认关闭。关闭时 `{{model_sentence}}` 不渲染；打开后才取 `model_env_extra` 里当前模型的句子。清空模板块后也不追加。
- 网关生成的 billing 与 cli-node 缺失 billing 时的兜底头改为 `cc_entrypoint=sdk-cli`，与 2.1.303 抓包一致；调用方自带的 billing 不改写。出站 UA 已是 `(external, sdk-cli)`，`cc_turn_origin` 仍为 `sdk`。所有档位的出站 billing 字节随之变化，各会话首轮重建一次缓存。
- 请求日志的 `outbound_headers` 改为新 cli-node 在最终 fetch 前回传的脱敏请求头，新增采集来源；Node → worker 中间头另存 `worker_envelope_headers`。流式与非流式入站均支持，内部事件不发给客户端、不触发提交或上游 idle 计时；旧 CLI 未回传时明确显示未获取，旧日志不冒充最终值。需同时更新 Node、web 与新 cli-node；本轮尚未发布 payload 或部署。
- cli-node 补齐 `Accept: application/json, text/event-stream` 与 `Accept-Encoding: gzip, br`，在 CCH 密封后按最终 UTF-8 请求体写 `Content-Length`；修复旧 SDK 把毫秒 timeout 写入 `x-stainless-timeout` 的问题（缺省 `600000` → `600` 秒）。对应构建尚未进 payload。
- 缓存前缀兼容 oh-my-pi 的图片预算：omp 超出图片上限（未识别的 provider 未配 `imageCountBudget` 时为 5 张）后，每来一张新截图就丢弃最旧一张；最旧那张在长会话里位置很深，改动之后的历史全部失效，每张截图都整段重写。现在会话一旦观察到客户端丢图，网关按 omp 丢图后的同一形态（含 `(see attached image)` → `[image omitted: provider image limit]` 与报错结果的提升图说明）去掉水位以下的图片：超过 48 条消息的图片会把水位推到最近 24 条，客户端在水位以上丢图时跳过剩余图片的较旧一半，客户端此后的丢图都落在水位以下。客户端仍保留的图片中，最近 24 条消息内的与最新截图始终发出。水位按调用方会话（含 API key）记录，换号后仍然有效；水位以下的历史与上一轮不一致（压缩、回退、同长度替换）时清零。从不丢图的客户端出站不变。
- 历史改动后的缓存断点：读断点放在改动前最近一个确实写过且仍在 TTL 内的缓存位（只认已确认成功的请求写下的位置；未写 `ttl` 的断点按上游的 5 分钟计；重启后退回改动前最后一条 user）；写断点放在改动之后最旧一张仍发送的图片前面，下一次去图从这里只重写这张图之后的部分；下一轮显式读这个位置。不超过 4 个断点，尾部断点的 TTL 保留。上游缓存模型下（预算 5，截图每 1/3/8/20 轮一张，240 轮，缓存写入按 2 倍、未缓存输入按 1 倍计），总费用约为理想值的 2.0–2.6 倍；不在图片前写入时为 4.5–15 倍，仅客户端丢图时为 6–45 倍。`[cache-prefix]` 日志附 `anchored messages[N]`、`checkpoint messages[N]` 与图片水位。

- #703：调度状态统一为四态：调度开 / 调度关（仅操作员）/ 不可调度（确定性错误，只能人工开回）/ 受限（自动恢复）。调度、面板、日志共用一张归因表（`src/lib/pool/schedule-state.mjs`）。面板新增「不可调度」分组与原因，席位满、GPT 对话窗口满、临近闸线显示为「受限 · 仅新会话」。
- #703：不可调度只由操作员开回：调度开、导入凭证、改绑代理、「恢复服务」成功。后台凭证刷新、worker 有票、代理探活不再自动开回（`no_credential` 在凭证落盘后仍自动解除）。操作员调度开之后再出现的凭证失效照常出池。
- #703：组织禁用 OAuth（400/401/403 `organization disabled` / `OAuth authentication is currently not allowed`）：当前请求换号，该槽记为不可调度并保存上游原文，只能人工开回（并入 #664）。
- #703：kernel 升级排空、worker 重载、代理探活失败改为系统暂停（受限），不再写成调度关；移除设置「手动开关优先」（`manual_schedule_wins`）。
- #703：升级首次启动迁移 `vms/*.json` 到新字段，原文件备份到 `backups/schedule-migration-<ts>/`；旧字段保留可回滚。迁移前可用 `node scripts/replay-schedule-state.mjs --project <dir>` 预览。

## 1.3.226 — 2026-10-24

- 协议 / billing（#698）：调用方自带的 billing 不再改写 `cc_entrypoint`；网关生成或 cli-node 缺失 billing 时的补头仍为 `cc_entrypoint=sdk-cli`，并带上 `cc_turn_origin` 与轮次索引。文档明确 CCH 密封块属于 billing body、非 User-Agent；补充 crs-persona 与面板协议页回归测试。
- 出站身份对齐 2.1.303：中间 hop 与出站 UA 为 `(external, sdk-cli)`；官方身份预设、`official_303` 别名与「官方完整提示词」模板/首句对齐 2.1.303 样本；透传抓包到的 Claude 身份相关头。
- 各档位网关生成与 cli-node 兜底 billing 的 `cc_entrypoint` 由 `cli` 改回 `sdk-cli`（与 2.1.303 抓包一致）；出站 billing 字节随之变化，各会话首轮重建一次缓存。
- 请求日志：`outbound_headers` 改为 cli-node 在最终 fetch 前回传的脱敏请求头；Node → worker 中间头存入 `worker_envelope_headers`。流式与非流式入站均支持；旧 CLI 未回传时显示未获取，旧日志不冒充最终值。
- payload 钉住 `payload-2026.10.24-cli-303-sdk`，cli-node `cb2f8fb9`（27784880 字节）。新 cli-node 补齐 `Accept: application/json, text/event-stream` 与 `Accept-Encoding: gzip, br`，CCH 密封后按最终 UTF-8 请求体写 `Content-Length`；修复旧 SDK 把毫秒 timeout 写入 `x-stainless-timeout`（缺省 `600000` → `600` 秒）。

已部署机升级：须同时更新 Node 控制面与 `web/dist`，执行 `npm run fetch:payload` 换上 `payload-2026.10.24-cli-303-sdk` 后 `wrap-cli/sync`，再重启 Node；仅更新 Node 不够。勿对槽位做 sync/recreate 以外的破坏性操作。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.225 — 2026-10-24

- CI：PR 的 run 先合入 base 分支最新提交再测，Re-run 即对着当前 main（GitHub 的 `refs/pull/<n>/merge` 停在 PR 最后一次 push 时的 base）；`cancel-in-progress` 只对 PR 生效，main 每次 push 都留下结论。新增 `pr-rerun.yml`：main 的 ci 由红转绿时自动重跑最近一次 ci 失败的 open PR（非草稿、无冲突），也可手动触发。

已部署机升级：无运行时变化（仅 CI / 文档），可不升级。

## 1.3.224 — 2026-10-24

- API 直连原生 Anthropic Messages：端点上显式配置的头优先于调用方协议头；`anthropic-beta` 取端点与调用方的并集（未知 beta / safeguards 照常透传）；调用方带来的 `context-1m` 按模型页 1M 策略剥离或放行，端点自己配的不受影响。修复 #667 后 Claude Code 请求使端点 headers 配置失效、并绕过 1M 门禁的问题。

已部署机升级：仅更新 Node 控制面后重启（无 web、无 payload 变化）。不必 `fetch:payload` / `wrap-cli/sync` / recreate 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.223 — 2026-10-24

- 以 v1.3.221 生产验证产物为基线：`deploy/payload.json` 改指 `payload-2026.10.23-v1.3.221`，并钉住 `kin-worker` / `kin-egress` / `kin-slot-gate`（与线上逐字节一致）。release.yml 与 amd64 镜像不再从源码编译这三个 helper；改 `worker/` 后须重新钉 payload 才会发出。ARM64 镜像与附件不变。
- CI 合并为单个 job：格式与语法、payload 校验、Node unit、Go vet/test、web；去掉 ARM64 冒烟、真链路 CCH e2e 与 ARM64 主机脚本测试。
- 删除 1.3.198–1.3.219 的 CLI CCH 历史热修 `scripts/fix-cli-cch.mjs` 及其测试与文档；钉住的 cli-node `944f6457` 已含该修复。
- 原生 Anthropic Messages 转发调用方协议头（含未知 anthropic-* beta / safeguards）；OpenAI 兼容路由不变。（#667）

已部署机升级：仅更新 Node 控制面后重启（#667 无 web；#696 payload 字节与 1.3.221 相同）。不必 `fetch:payload` / `wrap-cli/sync` / recreate 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.222 — 2026-10-23

- 保留调用方自带 description+schema 的 web_search 族 function 工具，不再改写成原生服务端搜索；非搜索名工具不受影响。（#694）

已部署机升级：仅更新 Node 控制面与 `web/dist` 后重启；不必 `fetch:payload` / `wrap-cli/sync` / recreate 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.221 — 2026-10-23

- 新增提示词档「官方 2.1.303（按模型）」`official_303`，手动选择，默认档仍是官方完整提示词。Opus 4.8 / 5 / 5.5、Fable、Mythos 等按 2.1.303 样本组装：system 为 billing、身份句、2.1.303 主提示词；调用方 system 放进第一条 user 的 `<system-reminder>`（官方调用方的 system 不出站，`<total_tokens>` 计数先抹平）；Environment 作为尾部 role=system，只替换 `# Environment` 段；断点为身份句、主提示词、最后一条 user，4 条消息起再加上一条 user（共 3–4 个），TTL 取面板缓存 TTL。Sonnet、Haiku、Opus 4.0–4.7 沿用现有 cli-hop 结构（含 1.3.218 的两个 user 断点），只把版本号换成 2.1.303。
- 「官方提示词」模板的身份块与「0注入」billing 里的 `prompt_version=<…>` 改为交互 CLI 身份句 `You are Claude Code, Anthropic's official CLI for Claude.`；已保存的自定义模板不变。
- 网关生成的 billing 与 cli-node 兜底 billing 的 `cc_entrypoint` 固定为 `cli`（原 `sdk-cli`），出站 UA 也锁为 `(external, cli)`；`cc_turn_origin` 不变。所有档位的出站 billing 字节随之变化，各会话首轮重建一次缓存。
- 选 303 档的槽位 UA、billing `cc_version` 与 CCH 输入为 2.1.303，按 job 热读 kernel.json，不重启槽位；其余四档仍为 2.1.296。
- 设置 → 协议新增只读「当前出站参照」：按已保存的全局档位列出提示词档、CLI 版本、UA、billing `cc_version` 与 OAuth beta 样例（`GET /api/panel/outbound-profile`）。协议页保存逻辑不变。
- 新增 `scripts/outbound-shape.mjs`（出站 body 归约成脱敏结构，与 2.1.303 骨架逐项对照；`--wire` 校验 CLI 最终字节）与 `scripts/outbound-replay.mjs`（私有 fixture 经真实 kernel + cli-node 链路回放并判定）。
- 控制面的出站参照 UA 同步为 `cli`，Node → worker 的 envelope 日志不冒充 CLI 最终请求头。
- payload 改钉 cli-node `944f6457`（附件 `cli-node-303-944f6457`）：在 1.3.220 的 CCH system-only 修复上加 profile 模式（`official_303`）并锁 `cc_entrypoint=cli`。
- 仓库自带的 `src/config/routing.json` 默认请求日志模式由 `debug` 改为 `normal`（普通）；Debug 需在 设置 → 日志 手动切换，或用 `KIN_REQUEST_LOG_MODE=debug` / 单请求 `X-Kin-Debug: 1`。已部署机的 `routing.json` 不被覆盖，现有档位保持不变。

已部署机升级：需要同时更新 Node 控制面、`web/dist` 与 cli-node（`npm run fetch:payload` 换上 `944f6457` 后 `wrap-cli/sync`；新 cli-node 已含 1.3.220 的 CCH 修复，不必再跑 `fix-cli-cch`；除 billing 外，不选 303 档时出站结构与 `b5054cb8` 一致）。槽内已是 `944f6457` 的机器 `SLOT_SYNC=skip`。**新 cli-node 上线前不要选 303 档**：旧 cli-node 会把 `kin_outbound_shape` 当调用方字段转发，上游 400。回滚到旧版本后，旧面板不接受 `official_303`，需在 system提示词页重新选档再保存。OMP 工具图片尾置仍未恢复，另行处理。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.220 — 2026-10-23

- cch：Node 与原生 CLI 只投影/赋值首个 canonical system billing block，不再误把 messages 或后续 system 中的 billing 示例当作真实计费头改写历史；manifest 钉住已在线验证的 cli-node；提供 `scripts/fix-cli-cch.mjs` 热修 1.3.198–1.3.219 四种历史 CLI payload。（#692）

已部署机升级：须 `npm run fetch:payload`（或等价方式）换上新 cli-node；已在 1.3.198–1.3.219 部署的机器须显式执行 `fix-cli-cch`；勿做集群 sync、勿 recreate 槽位。**仅更新 Node 控制面不够**。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.219 — 2026-10-23

- `kin-guest-exec`：修正 `if ! run_ssh` 在 POSIX 下吞掉真实退出码的问题；来宾非零退出、ssh 255、timeout 124 不再误报为 0，控制面不再把来宾崩溃误判为 `worker_output_invalid`。（#680）
- **KVM 运行器**：需同步重建/部署 `docker/kin-kvm` 镜像（或等价方式更新 runner 内 `kin-guest-exec` 脚本）后，线上槽位才会生效。

已部署机升级：须重建并同步部署 **kin-kvm** 镜像（或等价更新 runner 内 `kin-guest-exec`）；**仅更新 Node 控制面与 `web/dist` 不够**。更新后重启相关服务。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.218 — 2026-10-23

- 版本号对齐线上。官方 Claude Code / Codex 透传（原 #674、#676）已从 1.3.212 起的历史中移除：透传上线后缓存读命中锁在 system+tools 前缀（约 39.7K），messages 每轮新建缓存。cli-hop 重写与 kernel persona 恢复 1.3.209 行为。
- cli-hop 出站 message 缓存断点恢复为两个：最后一条 user 与上一条 user（4 条消息起）。只打尾部一个点时，上一轮写入接不上就只能靠上游 20 位置回溯，越界后读命中锁在 system+tools 前缀（约 39.7K），messages 每轮整段重写。system 两点不变，总数 4 点。

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次。不必 `wrap-cli/sync`、不必 `fetch:payload`、不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.217 — 2026-10-23

- 新增 `POST /v1/images/generations`、`/v1/images/edits`（edits 支持 multipart）：经槽位直连 Codex Images 接口，与 `/v1/alpha/search` 同一做法，不经内核；Free 槽不接生图，`x-codex-image-turn-id` 固定同一轮编辑的槽，槽位按密钥属主过滤。（#685）
- 图像模型 `gpt-image-2.5-flare` / `gpt-image-2.5-sunburst` 可在面板分别启停；停用后 Images 请求与 Responses `image_generation` 工具在本地 400，启用的列入 `/v1/models`。（#685）
- 生图单独计价：迁移 `042` 给 `usage_logs` 加 `image_*` 列，`image_cost` 计入总费用；用量拆分不自洽时整行未定价。（#685）
- OpenAI 模型页：`codex.model_mappings` 可增删改（`codex-auto-review` 置顶，目标限已启用 GPT 对话模型，拒绝 `claude-*` 别名）；「同步 GPT」保存上下文窗口、推理与服务档位；去掉 Thinking / budget / 1M beta / cache TTL 等 Claude 专有控件。（#685）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次，启动时自动执行迁移 `042`（只加列）。无新依赖，不必 `wrap-cli/sync`、不必 `fetch:payload`、不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.216 — 2026-10-22

- GPT（Codex）槽调度按密钥属主收窄，与 Claude 池一致：租户密钥不再落到平台或其他租户的 GPT 槽，平台密钥也不进租户 GPT 槽。
- API 直连（category=`api`）仅管理员：租户不能在面板创建或把密钥改为 `api`；推理入口在 api-kernel hop 拒绝租户已有 `api` 密钥（`api_backend_forbidden` / 403）。
- 删除 VM/槽位仅管理员：租户不能删除自建槽；面板删槽按钮对租户隐藏。
- **破坏性**：租户若仍持有 category=`api` 的密钥，调用平台 API 上游将收到 403；租户不能再自行删除槽位，需联系管理员。
- `/v1/usage` 在 Codex 路径上读取用量窗口（与 Messages 属主解析一致）。

## 1.3.215 — 2026-10-22

- `/v1/usage` 与 `/v1/messages/count_tokens` 传入 `apiKeyStore`，与 Messages 一致解析密钥属主角色；面板会话无 `apiKeyRecord` 时按会话角色收窄作用域（admin/super → 平台池，user → 仅本人 VM），避免租户 peek 平台账号用量或 admin 托管密钥误报 503。（#658，#677）
- 管理端 `enrichVm` 输出 `owner_user_id`、`origin`，租户自建槽位不再显示「平台池（未分配）」；槽位重建 `buildRecreatedVmRecord` 保留 `origin`，避免租户自建槽被误判为 `admin_assigned` 并影响配额与删租户回收。（#677）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次。无迁移、无新依赖，不必 `wrap-cli/sync`、不必 `fetch:payload`、不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.214 — 2026-10-22

- OpenAI Responses 上游：生命周期元数据（`response.created` / `queued` / `in_progress` / `metadata` / `keepalive`）在首条真实模型输出前不 commit attempt；仅 metadata 或 `overload` / `slow_down` 等早退失败时保持 `committed: false`，failover 仍可重试。（#645）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启一次。无迁移、无新依赖，不必 `wrap-cli/sync`、不必 `fetch:payload`、不必重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.213 — 2026-10-22

- 版本号保留；原官方透传修正（#676）已从历史移除，本版无运行时变化。

## 1.3.212 — 2026-10-22

- 版本号保留；原官方透传（#674）已从历史移除，本版无运行时变化。

## 1.3.211 — 2026-10-22

- 单测对齐 cli-hop 缓存标记已写入的会话 TTL（默认 `1h`，请求带 `5m` 则为 `5m`），以及 OAuth persona 三块 system（billing / identity / persona）；修正 `officialMessageMarker` 过时注释。纯测试修复，无运行时行为变化。（#675）

## 1.3.210 — 2026-10-22

- 槽位「采集特征」和终端「系统特征」不再读到宿主机：Docker 槽的 CPU 型号、DMI、MAC 读槽位计算机（`/etc/kin-hardware`、`/etc/kin-dmi`），核数与内存读容器 cgroup 配额；没有配额时读计算机文件，都没有才回落 `/proc`、`/sys`。KVM 槽不变。（#673）
- `kin-computer` 默认造 Linux PC 计算机（Docker 槽原为 macOS 人设），`--os` 可选 `windows` / `macos`，KVM 支持 linux / windows。payload 改指 `payload-2026.10.22-computer-linux`，只换 `kin-computer`。已有槽位身份不重算。（#673）
- 一键升级与 fleet `action=telemetry` 刷新 Go 槽位服务时，数据库仍登记但本机已无 Docker 容器（`No such container: kin-NN`）的 VM 记为跳过并继续处理其余槽位，不再因此整批失败；真实容器上的刷新失败仍会硬失败。（#642，#628，REQ-0628）
- KVM 面板终端与官方登录终端显式设置 HOME=/home/kincli、CLAUDE_CONFIG_DIR 与工作目录，避免继承 root SSH 的 HOME 导致 mkdir /root/.claude 失败；Docker 槽行为不变。（#656）
- 导入页以 start:false 建空槽后，打开官方登录终端前会先启动已绑定出口的槽位；已运行直接开终端，无出口拒绝，失败可重试。（#650，#657）
- 池调度：异步 worker 健康探测返回后重新读取 `Date.now()` 再判 cooldown 与凭证门禁，避免探测期间已过期的 cooldown 被重新入队且错过唤醒通知。（#671）
- JEV 语义审核：`jevModelDocument` 保留 system / user 消息与 input 的来源标签（如 `user message N`），同来源+正文才去重，assistant / tool 不参与，避免历史引用被当成当前提问。（#671）

已部署机升级：更新 Node 控制面与 `web/dist`，执行 `npm run fetch:payload`（或更新控制面镜像）换上新 `bin/kin-computer`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，不必重建槽位容器；已有槽位计算机身份不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.209 — 2026-10-22

- 遥测 `event_data.env` 不再附带客户机硬件（`cpu_model`、`cpu_cores`、`memory_bytes`、`root_disk`、`mac`、`dmi_*` 共 11 项），与官方 Claude Code 2.1.296 的 env 字段一致；`worker.json` 的 identity 也不再写这些键。新 `kin-worker` 发送前会剔除旧 `worker.json` 里残留的同名键。槽位运维页「物理特征」照旧读取和展示。（#646）
- 面板窄屏修复：设置 → 关于的 changelog 里长键名、路径可任意处折行，手机上不再把整页撑宽；设置页左侧分栏导航改按内容区宽度切换（`@2xl/content`），平板竖屏（768）不再把正文挤到约 270px 导致协议 / 遥测 / 通知页横向溢出；Anthropic 控制台地址行同样按内容区宽度横排，「测试 / 保存 / 删除」收进同一格，宽屏下「删除」不再单独掉到下一行。（#662）
- debug 请求日志的 `outbound_body` / `outbound_headers` 改为在传输层 `finalizeWorkerPayload` 之后、真正 POST 给槽位 worker 的 envelope 上取值；从未发出则为 null。不改出站内容、不改推理路径。（#669）

已部署机升级：更新 Node 控制面、`web/dist` 与 `bin/kin-worker`，重启一次 Node。无迁移、无新依赖。`worker.json` 重写（播种、换票、fleet `action=telemetry`）或换上新 `kin-worker`，两者任一发生后就不再上传硬件键；集群槽在下次启动、重载或出口重建时推送。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.208 — 2026-10-21

- 回退 1.3.208 的请求体重组与缓存断点改动，保持 1.3.207 的 thinking、system 和消息结构；仅在 cli-node 最终 hop 补回缺失的 `x-anthropic-billing-header`。

## 1.3.207 — 2026-10-21

- 设置导航里 OpenAI 只留一个入口（调度组）。去掉「白名单」页和 `persona_rules` 整套：网关不再按末轮 user 正则追加防泄漏 / 身份 / 无工具提示，park 与 overlay 只带 `persona_standing`，overlay 模板去掉 `{{rules}}`。保存协议时 `routing.json` 里的 `persona_rules`、`persona_leak_append` 一并删除。
- 设置 → 遥测重做：槽位分布条、每槽实时旁路状态（运行中的槽每 20 秒探测）、按槽开关，旁路重启失败单独提示；展开可看上传时间线（批次、GrowthBook、失败）和脱敏原始记录。「上传中」要求 `worker.json` 遥测生效且进程在跑；种子开但没有官方身份显示「开 · 无官方身份」，集群槽注明。全开 / 全关先确认并逐槽显示进度，GPT 槽不参与批量写入。附播种写入键对照、上传链路说明，以及「换票后同步遥测」「Codex analytics」的当前值和跳转。
- 遥测上传间隔可调：`routing.telemetry.upload_interval_seconds`，整分钟、1 分钟到 24 小时，默认 10 分钟（原固定 10 秒）。设置 → 遥测可按分钟或小时设置，保存后重写各 Claude 槽 `worker.json`，旁路热重载，不重启；集群槽改为排队推送到节点。GrowthBook 仍是 6 小时，10 分钟会话窗口不变。
- 遥测旁路读官方身份时不再要求 `machineID`。当前 CLI 初装只写 `userID`，这类槽原先一直卡在 `waiting_official_identity`，不上传也没有记录。`.claude.json` 都缺失时，改从槽记录的 `fingerprint.official_user_id` 取身份。GPT 槽不写 Claude 遥测身份。

已部署机升级：更新 Node 控制面、`web/dist` 与 `bin/kin-worker`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。上传间隔要新的 `kin-worker` 才生效：本机槽需重启遥测旁路（fleet `action=telemetry`）；集群槽在下次槽位启动、重载或出口重建时推送新的 `kin-worker`。旧旁路忽略该设置，仍每 10 秒上传。卡在 `waiting_official_identity` 的本机槽，播种或保存一次种子后 `worker.json` 会写入身份。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.206 — 2026-10-21

- 官方登录终端把授权链接显式提取出来，跨终端帧也不会漏。复制链接、打开授权页和回填授权码与普通 OAuth 相同。
- VM 页 OAuth 方式顺序为 Claude Code、授权链接、Cookie。设置里的「同步遥测」按默认关闭显示。

## 1.3.205 — 2026-10-21

- cli-hop 出站的缓存标记写上请求解析出的 TTL。原来只有 `{type: ephemeral}`，上游按 5 分钟过期，间隔超过 5 分钟的下一轮整段重写。默认 `1h`，显式 `5m` 保持 `5m`。

## 1.3.204 — 2026-10-21

- 官方 OAuth 的 Claude Code 终端启动真实 `claude`，不再执行 `claude auth login`。初次进入按两次回车拿到授权链接；按 c 经 OSC 52 复制到浏览器剪贴板，授权码粘回终端。授权写入既有 `credentials.json`，`.credentials.json` 仍是它的链接，不另存一份。
- cli-hop 以本地最终形态覆盖 1.3.203 合入的两段样板：官方家族保留入站 system 与省略的 TTL，调用方 system 不再被收成 identity + 正文。缓存标记只打最新 user 的文本，thinking 尾不打；eager_input_streaming 和工具 cache_control 仍去掉，避免 CLI 回填省略的 TTL。
- 缓存断点按字段差记录，不再把 structure 当成块形变化。tools 差异不挡住消息断点，嵌套计数器单独标出；截断采样里混有未采样的正文变更时，不再标成仅计数器。

## 1.3.203 — 2026-10-21

- 实验性 macOS 原生节点（Apple Silicon，#585）：节点连上后按 `uname -s` 记录平台（迁移 040 `cluster_nodes.platform`）；macOS 节点不用 Docker，每个槽是 SSH 用户 `gui/<uid>` 域里的两个 launchd 服务（kernel、telemetry），plist、日志、套接字都在 `~/.vm2api/vms/<id>/`，kernel.json 写节点真实路径。产物取自 `payload/darwin-arm64/`（`KIN_DARWIN_PAYLOAD_DIR`），按内容哈希上传到 `~/.vm2api/native/<digest>/`；kin-kernel / cli-node / cc-node 需另行提供 darwin/arm64 构建。预检检查 arm64、图形登录、目录、套接字长度、产物与休眠；看门狗与 supervisor 经 `launchctl` 观察、重启、补加载。首版只支持 Claude 槽与节点本机出口，终端、槽内登录、直连通道、内存在线调整返回 `native_node_unsupported`。见 `docs/MACOS_NODE.md`。
- 集群节点 SSH 断开（离线、休眠、重启）期间，调度器跳过该节点上的槽位（`node_offline`），重连后自动恢复。
- 远端读文件在 BSD 工具链（macOS 节点）上改为先拒绝符号链接与非普通文件再读取；GNU 节点仍用 `dd iflag=nofollow`。
- 面板 Claude 用量：`utilization_*` 超过 1（如 header 1.04）按 ratio×100 显示，不再误成约 1%；Codex `used_percent` 路径不变。（#625，#631）
- 自动/手动备份流水线改到 worker 线程执行（VACUUM INTO + tar），避免主线程长时间阻塞网关导致 Cloudflare 524。（#638，#639）
- cli-hop 出站收成官方两段 system（identity + 调用方正文，ephemeral 无 TTL）、缓存标记打最新 user、去掉 eager_input_streaming/工具 cache_control/temperature/context_management，thinking display 默认 summarized 等。（#641）1.3.204 起官方家族改回保留入站 system。
- 设置 → 遥测新增日志总开关和保存时间（默认 24 小时，1–168）。这是各槽上传日志的唯一启动源：关闭不写、不显示；打开后槽位运维页直接显示该槽保留窗口内已有记录。sidecar 按同一窗口裁 `telemetry-upload.log`。
- 槽内 cli-node 进入 native loop 前丢掉 `settings.json` 里安全名单以外的 env（如 `LD_PRELOAD`）。cli-node 2.1.296 UPX，sha256 `b5054cb8494670354e61f3e0a0f7b2c3b768832c841140a4e22407fec24ab009`。
- 授权页默认 OAuth。顺序为 Claude Code、Cookie、授权链接；Setup Token 为授权链接、Cookie。去掉 Console 导入。
- 入站 device 迁移改为 `041_usage_logs_inbound_device`，避开 macOS 节点占用的 040。

## 1.3.202 — 2026-10-20

- 官方凭证只保留一份 refresh token：`.credentials.json` 里较新的授权先并入宿主 `credentials.json`，再把官方文件名链回去。进行中的槽内 `claude auth login` 不再拿旧 refresh token 去换票，避免新授权被判 revoked。
- cli-node 2.1.296 在 `CLAUDE_CODE_HOST_REFRESH=1` 时读写宿主 `credentials.json`，logout 不删除该文件。仍有效的 access 不再因为残留 `oauth_revoked` 被钉成无效凭证。
- 集群槽官方登录：票据与 WebSocket 升级走 Engine API 异步检查容器与 cli-node；登录终端开前把控制面空凭证与 `.credentials.json` 链接推到节点 `claude/` 挂载，粘贴完成后从节点拉回 OAuth 再 `adoptShellLogin` 入账，避免只读本地空文件。（#630）
- 面板租户（role=user）权限收紧：导入凭证、导入代理时绑定槽位、API Key 的 `allowed_vms` 只认本人的槽（他人的与不存在的同样回 404）；租户改 Key 时忽略 `user_id`、`group_id`，`vm_pool_id` 仅管理员可设（非管理员带值回 403 `key_pool_forbidden`，前端隐藏账号池）；改角色或停用用户时撤销其全部面板会话；`GET /api/panel/test-models` 对租户与 super 只读放行，带他人 `vm_id` 回 404，`refresh=1` 仅管理员生效。
- Docker 槽在线扩容：面板成功须 HostConfig 内存与 swap 一致；可读 cgroup 时核对 v2 `memory.max` 或 v1 `memory.limit_in_bytes`（`max`/无上限哨兵在 HostConfig 已匹配时跳过）。扩容后校验失败会 docker update 回滚至扩容前限额且不写 vm 配置。（#623，REQ-0441）
- 集群槽 prepareRemoteDir：程序目录 slot-bin 改为 0755（私有 run/claude/cli-home 仍 0700），使 CapDrop ALL 的 egress 能 traverse /opt/kin-live，避免迁 live 后容器停在 Created / permission denied。（#632）

已部署机升级：更新 Node 控制面后重启一次。cli-node 字节已变，需要 `wrap-cli/sync`（逐槽重启 dataplane，不要 `docker rm`）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.201 — 2026-10-20

- 消息线程 beta 在控制面按消息 id 记住 24 小时（最多 1 万条）：同模型的 `continue` 补回上一轮 beta，并保留本轮新算出的；换模型、过期或未知 id 用现算值，不失败。create 轮对支持的模型仅凭 `thread` 带上 `mid-conversation-output-config`，continue 不再回放 effort 控件也能带上该门。命中 / 未命中 / 换模型记在 `hop_meta.thread_betas`。进程重启后 pin 丢失，按未命中处理。（#621）
- Docker 在线扩容只在容器运行中、且 `HostConfig.Memory`、`HostConfig.MemorySwap` 与容器内 cgroup `memory.max` 三者都等于请求字节时写入 `vm.machine.memory`。停着的容器在 `docker update` 前拒绝；不一致返回 502 且不改配置。校验失败不回滚已经执行的 `docker update`，容器限额可能已经是新值。cgroup v2 读到 `max` 视为不一致。（#621）
- 官方 Claude Code 登录（`cc`）在已有授权链接之前打开槽终端，避免链接面板盖住「打开官方登录终端」。（#621，#622）
- Responses WebSocket：入站 `response.interrupt`（Codex steer）本地中止在飞 hop 并回 `response.interrupt.accepted`；取消走既有 handleProtocol 终态记账，不再报 `unsupported Responses WebSocket message type` 或网关 `incomplete_response`。上游 interrupt 转发对齐 CPR 后置。（#616）
- Fable `7d_oi`：reset 已过（含秒级时间戳）不再永久判 rejected；`fableWindowResetAt` / weekly split 用 `parseResetMs`；过期清理纳入 `unified['7d_oi']`，且 `elapsedExtraResetMs` 纳入 `7d_oi` 后会在窗口过期时触发 usage probe；无 reset 时仍按 rejected 处理。（#601）
- OpenAI 槽：从 OAuth `id_token` 读取 `chatgpt_subscription_active_until`（含 epoch 秒/毫秒归一化为 ISO），刷新时新 token 带 claim 则覆盖到期日、不带则保留旧值；账号页只读展示「订阅到期（以凭证为准）」，缺失显示「—」。`plan_type` 缺失时用 id_token 的 `chatgpt_plan_type` 兜底展示；wham 写入的套餐类型优先。（#609）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。不必更换 kernel / CLI，不必重建槽。已有 Docker 槽的内存限额不会因本次升级自动改变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.200 — 2026-10-20

- 官方 OAuth（claude_code）：在已运行槽终端里执行 `claude auth login`，面板弹出槽终端、授权链接在终端复制、授权码由用户粘贴；宿主机不再自造 authorize URL。Cookie 导入与 Setup Token 路径不变。（#615）
- 槽位种子页默认锁定：需确认解锁后才能改配置，播种前再次确认；时区/语言提供 en、cn、jp 基础选项。时区跟随当前 SOCKS5（空/非手动钉住）时展示出口时区，播种经 `timezone_follow_proxy` 写入；可改固定 IANA 时区或改回跟随。TZ/LANG/LC_ALL 仍不经 `extra_env` 覆盖契约键。（#613）
- 槽位种子页：`settings.json` 的 env 行与 `theme` 可直接编辑并随播种写入；`autoUpdates`、`grove_enabled` 只读且播种时固定为 `false`；TZ/LANG/LC_ALL、遥测 kill-switch、Bedrock/Vertex、gateway hint 等同理只读（播种由契约重写）。缺 `CLAUDE_CODE_ATTRIBUTION_HEADER` 时默认 `0`。调试上传默认关，独立 query 拉最近 40 条上传，切换开关不重置未保存编辑；Go sidecar 写 `vms/<id>/run/telemetry-upload.log`，面板 `GET seed-settings?debug=1` 返回 `telemetry_log`。（#611）
- 协议页可配置 `routing.compatibility.auto_compact_window`（100K–1M 或跟随模型）；入站在清理 settings 前提取调用方 `CLAUDE_CODE_AUTO_COMPACT_WINDOW`，经内部 `auto_compact_window` 字段进入当前 job，清理后的 body 不再携带该 env。（#607）
- 槽位种子页按当前槽 `settings.json` 列出真实配置；`claude.setting` 可编辑播种；缺失文件返回 `null`、空文件返回空串，不用策略默认冒充槽内文件；遥测开关与 sidecar 进程状态分开展示，保存不因遥测进程刷新失败而 502。（#608）
- 集群槽 legacy kin-worker / kin-egress 容器可一次性迁到持久化 `/opt/kin-live` 挂载：旧容器重命名为 `*-legacy-<timestamp>` 保留作回滚，替换容器复用原镜像与网络身份；rename 后先从 user-defined 网 disconnect 释放 IP/别名再 create；KVM 已挂 `/opt/kin-guest/opt/kin-live` 不再误判 legacy；`scripts/migrate-legacy-cluster-slots.mjs` 与 fleet `action=telemetry` 同路径；迁移时保留 CapDrop/CapAdd 等 HostConfig，避免 canReuse 后 egress 权限缩水。（#605）
- fleet 遥测刷新在 kin-egress 二进制被替换（含 `(deleted)` 旧进程与脏 pidfile）时，会按 egress 配置扫停全部 helper、等待 `/proc/<pid>` 消失后再绑定新二进制；同一 SOCKS 出口的 stop/start 与 `ensureProxyEgress` 共用 per-proxy 锁，避免并发 telemetry 互相 SIGTERM。（#604）
- 扩展节点直连通道：`PUT /api/panel/cluster/nodes/:id/direct-link` 在节点上建 `kin-slot-gate`（TLS 1.3，首次启动自签证书，控制面经 SSH 读取并固定指纹；每节点随机令牌），远程槽 kernel / worker 请求改为每次一条直连 TLS 连接，不再全部挤在一条 SSH 长连接里（长连接在零碎流量下拥塞窗口会卡在约 17KB/s，突发请求正文排队数秒）。请求正文随握手后的第一包发出、不等应答。gate 只连槽的两个 socket 且不跟随符号链接；连不上、证书不符或令牌被拒时该节点退回 SSH 30 秒。面板节点详情可启用 / 关闭，节点行显示「直连」/「直连→SSH」。新增 Go 命令 `kin-slot-gate`（`npm run build:gate`，Release 附件同名）。（#614）
- 面板：侧栏「GitHub / 文档」两枚链接不再折行，字体偏宽时「文档」不会逐字竖排，空间不够先缩箭头再省略文字；VM 列表搜索框关闭浏览器自动填充，不再被回填成登录邮箱。（#602）
- 集群页「扩展节点」新增 CPU / 内存 / 容器三列：健康检查（每 30 秒）经同一条 SSH 连接读节点 `/proc` 和 cgroup，口径同本机宿主列；容器 = 节点上全部 Docker 容器内存合计（扣除 inactive_file，同 `docker stats`）。修复本机宿主列 CPU 最高只显示 10%（`Math.min(100, …×1000)/10` 写错上限）。链路列不再折行。（#603）
- 集群槽无需重建 VM 即可更新 Go 槽位服务（kin-worker / kin-egress）：持久化 `slot-bin` 挂载推送二进制，fleet `action=telemetry` 热更新遥测与 egress。（#600）
- Codex 入站在平台探测前支持 CPR 式 `routing.codex.model_mappings` 精确模型映射；默认 `codex-auto-review` → `gpt-6-luna`（清空该键时回退 `gpt-6.1-sol`）。日志保留 `requested_model` / `upstream_model`；非法或非 GPT 目标 400，不 hop Anthropic。（#598，#526）
- 保留路径不再给没有可用签名的 thinking 补 `signature: ""`：缺失、空、短于 24、dummy 的删掉；签名可用的留，空正文也留。这一支里的 `redacted_thinking` 不看 data 和签名，原样留；不走保留路径时仍按原规则删。5.5 的非保留路径仍接受短的非 dummy 签名。没有按账号归属过滤签名。（#592）
- 协议页新增「thinking 显示」，`routing.compatibility.thinking_display` 默认 `summarized`。调用方打开 thinking 却要求隐藏（`omitted`、`updates`，或默认隐藏的模型上没写 display）时，出站改成 `summarized`；显式 `passthrough` 保留调用方的值。已保存的 `routing.json` 不写这个键也按 summarized 生效。（#592）
- Claude kernel / CLI 依赖固定到不可变快照 `payload-2026.10.19-kernel-cli`（kin-kernel + cli-node）；Codex kernel 与其余原生产物保持不变。（#594，#597）
- 安全：web 依赖 `source-map-js` 固定 1.2.2（CVE-2026-93749）。（#599）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启；数据库迁移 `039_cluster_node_direct_links` 启动时自动执行。Claude kernel / cli-node 改为快照 `payload-2026.10.19-kernel-cli`，需一键更新或 `wrap-cli/sync`（keep）刷新（#594）。集群槽：#600 槽布局 2→3（`kin.vm.layout=3`），旧布局槽需 recreate 一次才挂上 `slot-bin`，或用 `scripts/migrate-legacy-cluster-slots.mjs` 或 fleet `action=telemetry` 迁到 `/opt/kin-live`，**容器 ID 会变**，旧容器保留为 `*-legacy-<timestamp>` 作回滚（#605）。扩展节点直连为可选：控制面 `bin/` 需放入新附件 `kin-slot-gate`（控制面经 SSH 下发到节点），面板节点详情启用并放行防火墙端口，默认仍走 SSH（#614）。`thinking_display` 默认 `summarized`（#592）；官方 OAuth 改为槽终端内 `claude auth login`（#615）；可配 `auto_compact_window`（#607）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.199 — 2026-10-19

- 修复集群槽位凭据 pull 时 bytes 相同仍回填 VM 元数据；已运行容器不重建；节点凭证不被旧副本覆盖；原手动禁用 / 撤销 / 冷却保留。（#589）
- 测试：CRS 出站拒绝 `cc_gateway` 与 `x-claude-code-wiggly-dove` 回归锁。（#590）

已部署机升级：仅需更新 Node 控制面并重启；对受影响集群槽开机一次即可回填元数据；不必重建槽；不要更换 kernel/CLI；无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.198 — 2026-10-19

- 一键更新和 `wrap-cli/sync` 同时更新集群槽：控制面拿到新的 kernel、cli-node、cc-node 与 Go `kin-worker` 遥测后，按节点和内核重建内容哈希镜像，再换容器。更新时可选保留原数据或重建新特征；不传时保留。Codex 槽不参与。本地槽仍只换挂载文件并重启进程。crag 数据面的集群槽仍拒绝。槽位页「重装 kernel」对集群槽走同一条路径。（#583）
- 槽位重建增加两种方式：保留原数据（凭证、指纹、主机名、machine-id、统计）或重建新特征（清家目录并重新生成计算机身份）。列表、详情和重装 kernel 都要先选。（#583）
- 同一出口的 kin-egress 启动串行化；等待端口释放不再阻塞事件循环（续 #562）。（#578）
- slot-guest-bin 任意 link 失败都退回复制，并暂存符号链接的真实文件（续 #569/#572）。（#579）
- sealClaudeCodeCch 只密封 system 计费头，不改写提示词中的同名字面量，也不因提示词字面量报错。（#580）
- 去掉已保存内置模板上旧默认自带的 `scope: global`（续 #536）。（#581）
- 面板日志导出与备份下载补 CORS，预检允许 Idempotency-Key（续 #529）。（#582）

已部署机升级：更新 Node 控制面与 `web/dist` 后重启。集群需一键更新或 `wrap-cli/sync`（keep）刷新镜像并为 **running** 槽换容器；无迁移，不必单独重建槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。（traits 重建可能启动已停机的本地槽；集群 `restart:false` 时 kernel_changed 为硬编码，详见 Release notes。）

## 1.3.197 — 2026-10-19

- 修面板 billingStats：大 usage 库慢聚合时缓存 TTL 改为聚合完成后起算，避免刚写入即过期；复用 costByAccount 汇总全局 total/today 减少全表扫描（#576）

已部署机升级：仅需更新 Node 控制面并重启；不必重建槽；不要更换 kernel/CLI；无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.196 — 2026-10-19

- 面板 billingStats 10s 进程内缓存（按账号窗口签名）+ backfillMissingCosts 60s 限频，缓解大 usage_logs 库控制台卡顿（#574）

已部署机升级：仅需更新 Node 控制面并重启；不必重建槽；不要更换 kernel/CLI；无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.195 — 2026-10-19

- 修复控制面跨挂载时 slot-guest-bin 复制分支用 size+mtime 误判「已最新」：同大小新二进制改为 size+sha256 比较，复制只保留权限位、不再回写 mtime。（#572，续 #569）

已部署机升级：仅需更新 Node 控制面并重启；不必重建槽；不要更换 kernel / CLI；无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.194 — 2026-10-19

- 修复 #514 的槽位 bin 目录：移到 `data/run/slot-guest-bin/`（原 `run/` 不在控制面 compose 挂载内，只存在于控制面容器里，宿主侧是空目录，槽内挂进来是空的）；条目改为硬链接（跨挂载时复制）并以 rename 原子替换，不再是指向宿主绝对路径的符号链接（槽内只挂载该目录，符号链接悬空导致 `kin-worker`/`kin-kernel` not found）；控制面启动时刷新目录；不传 kernel 的槽不再删除共享目录里的 `kin-kernel`；`containerHasKernelMount` 识别目录挂载。（#569）

已部署机升级：更新 Node 控制面并重启；**仍挂旧路径 `run/slot-guest-bin/` 或旧单文件挂载的槽须重建一次**；已对新路径硬链接的槽重启控制面刷新即可；不要更换 kernel / CLI；无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.193 — 2026-10-18

- 修复客户端取消推理后仍在同一 VM 上重建出站 Session 的问题：取消只终止当前任务并释放请求占用，保留出站 Session 与席位绑定；跨 50 / 100 次请求不会按次数换代。换 VM、凭据失效和空响应恢复规则不变。此项仅需更新 Node 控制面并重启，不需要更换 kernel / CLI 或重建槽位。（#568）

已部署机升级：仅需更新 Node 控制面并重启；不要更换 kernel / CLI，不必重建槽位，无迁移。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.192 — 2026-10-18

- 管理→连接支持编辑已接入节点名称与 SSH 配置：先测后存、有槽禁改用户、忙碌拒绝切换，凭证不回传。（#559/#560）
- kin-egress UDP DNS 接收缓冲扩至 65535 字节；上游解析失败时与 TCP 一致向客户端返回带原 ID 的 SERVFAIL，避免 UDP 请求空等超时。（#531）
- 设置 → 协议新增统一 CCH 开关（`compatibility.cch_enabled`，默认开）：开启则缺失也补并在最终请求体计算真实五位摘要；关闭仍固定写入 `cch=00000;`（5 个 0），不重新密封。不按试用 / 订阅状态分流，密封不改提示词中的同名字面量；固定 billing 参数策略和 296 / 293 两套标准 UA 不变。
- 设置 → 协议集中提供原生 sticky 槽空闲超时（`inference.session_idle_ttl_seconds`，默认 600 秒，范围 1–86400 秒），账号池不再重复显示：kernel 热读，基于最后任务完成时间回收，活动任务不回收；不复用账号绑定 TTL，不因保存设置重启 kernel / CLI。
- 修复内置 `official_full` / `official` 模板自动生成 `cache_control.scope=global` 导致上游参数级 400；Node、预览与旧模板 agent 回填一致移除自产 scope，保留调用方 / 自定义显式字段，不增加重试或换号。（#536）
- Claude kernel / CLI 依赖固定到不可变快照 `payload-2026.10.18-cch-sticky`；Codex kernel 与其余原生产物保持不变。
- 重载 kin-egress 时先 SIGTERM 并等待旧进程退出（超时 SIGKILL）且监听端口释放后再启动新进程；spawn 失败返回明确错误。（#530）
- 跨源管理台/API（`credentials: include`）在配置的受信 Origin 上回显 `Access-Control-Allow-Origin` 并启用 `Access-Control-Allow-Credentials`；未列入 `PANEL_CORS_ORIGINS` / `PUBLIC_BASE_URL` 的 Origin 仍为 `*`，不带 credentials。预检与 JSON/SSE 统一允许 `PATCH` 与完整 header 列表。（#529）
- KVM / Docker 槽位改为挂载宿主 `run/slot-guest-bin/`（仅含 `kin-worker`、`kin-kernel`，不暴露整个 `bin/` 里其它 helper），避免单文件 bind mount 在升级替换二进制后容器内仍粘旧 inode；**已用旧单文件挂载创建的容器须重建一次** 才能切换到 staging 目录挂载。（#514）

已部署机升级：更新 Node 控制面、web/dist 与配套 Claude kernel / CLI ELF（`payload-2026.10.18-cch-sticky`）；本机槽按正常流程排空后同步并重启；镜像内置 payload 的集群槽须新镜像并单独授权重建。#562 重载 egress 行为随 Node 重启生效。跨源管理台/API 若需带凭证，请配置 `PANEL_CORS_ORIGINS` / `PUBLIC_BASE_URL`（#529）。**仍用旧单文件 bind mount 创建的槽位容器须重建一次** 才能切换到 `run/slot-guest-bin/` staging 目录挂载（#514）；重建后升级 worker/kernel 不必再重建。#536 默认模板修复本身只需更新 Node / 前端。Go 服务标准 UA 不变，无新依赖或数据库迁移；保留 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.191 — 2026-10-18

- `deploy/install.sh` 的 schedule hold/resume 内联 Python 兼容 3.8–3.11，避免旧宿主升级时 SyntaxError。（#535）
- access 已过期且刷新失败的凭证退出调度池；GPT 上游失败施加进程内短期账号冷却（401/403 5 分钟、429 1 分钟、408/5xx/传输 30 秒），与换号上限协同。（#537）
- 修复未配置 PUBLIC_BASE_URL / PUBLIC_HOST 且 HOST=0.0.0.0 时 /health、/v1/meta 返回不可访问的 base_url；监听地址不再作为对外 URL 回退。（#534/#543）
- GPT/Codex 默认同账号重试 3 次、最多换号 3 次（401/403/429 直接换号；总尝试仍为 12；首条 SSE 发出后不再重试）。已有 `routing.json` 里写过 `failover` 字段的部署，仅重启不会自动变成上述新默认，须在面板「重试与切号」修改或手动合并配置。（#538）
- 修复 API 后端非流式路径在上游 SSE 仅有 `message_start`、或仅有 `stop_reason` 而无 `message_stop` 时仍返回 200 的问题；须见到 `message_stop`（或 SSE `error` 终态）才视为 verified，否则 `incomplete_response`（502）。（#528/#550）
- 修复新建 KVM 槽位因 kin-computer 空 UUID 被写成 `qemu -uuid -` 而崩溃：控制面校验指纹 UUID、坏档案重生成，并在启动前强制回填合法 RFC4122 UUID。（#513/#541）
- 默认控制面镜像在 helpers 阶段编译并落地 `kin-api-kernel`，入口脚本同步刷新该二进制；缺失或无法就绪时在启动阶段失败，避免 API Endpoint 请求才报 `api_kernel_transport`。（#527/#549）
- 修复删除租户后已分配 VM 残留 `owner_user_id`、无法回到公共号池参与额度切号的问题：删除时收回管理员分配的 VM，启动时补修已删除用户的旧记录；租户自建 VM 保持隔离，调度开关、额度冷却与凭证不变。升级只需更新 Node 控制面并重启，无数据库迁移或槽位重建。（#557）
- 面板会话在 `verifyPanelSession` 成功时滑动续期：剩余有效期不足一半（7 天 TTL）时写回 `exp` 并持久化；控制台请求 `/api/panel/*` 若返回 401 则清本地登录态、跳转登录页并提示「登录已过期」。（#516/#553）
- Anthropic 控制台「全部测试」按后端返回的行号绑定结果，空密钥行不再把其它行的测试结果错位显示。（#532/#554）

已部署机升级：更新 Node 控制面与 web/dist 后重启；升级脚本请同步 `deploy/install.sh`（#535，支持 Python 3.8–3.11 的 schedule hold/resume）。使用默认控制面镜像的部署须重建或更新镜像，使 helpers 阶段编译的 `kin-api-kernel` 落地且入口脚本刷新该二进制（#527/#549）；缺失或无法就绪时控制面会在启动阶段失败，而非等到 API Endpoint 请求才报 `api_kernel_transport`。Codex/GPT：默认同账号重试 3 次、最多换号 3 次（#538）；已在 `routing.json` 中写过 `failover` 字段的部署仅重启不会自动套用新默认，须在面板「重试与切号」修改或手动合并配置。另 #537：access 已过期且刷新失败的凭证不再参与调度，GPT 上游失败会施加进程内短期账号冷却（401/403 5 分钟、429 1 分钟、408/5xx/传输 30 秒），与上述换号策略一并生效。无数据库迁移；不必 wrap-cli/sync；不必重建槽位。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.190 — 2026-10-18

- 增加 Responses WebSocket 入口及全局/GPT 两级推理 WS 开关；关闭 WS 不关闭 HTTP/SSE，也不影响终端/集群连接。每轮复用原鉴权、范围、调度、日志与计费链路；连接内续接回放完整历史，未知 ID 明确要求全量重放，不伪造原生上游连接复用。
- 设置新增独立 OpenAI 页面，调度与槽位导航均指向它；集中 GPT 协议/客户端准入、配额/并发/RPM/会话容量、目录版本和上游传输/UA，移除原页重复 GPT 控件。
- Codex kernel 增加每请求传输与画像选项，修复取消后上游仍等待的问题。安装 UUID/client_metadata 和独立运行环境 Analytics 各自可选、默认关闭；Analytics 使用官方 `codex_thread_initialized` 结构并标明 vm2api 来源，沿用槽位出口，不上传提示词、文件、主机名或 MAC。字段与边界见 [PANEL_API.md](docs/PANEL_API.md#openai-传输与隐私)。

已部署机升级：更新 Node 控制面、web/dist 与 Codex kernel ELF。已有宿主 Codex kernel 须排空在途请求后随 Node 一次重启加载新二进制，不必重建 GPT 容器。Anthropic kernel / CLI 不变，不必 wrap-cli/sync。既有 `routing.json`、`vms/`、`data/`、`.env` 不覆盖；安装元数据与 Analytics 默认关闭。nginx 的 `/v1/responses`（或 `/responses`）必须保留 Upgrade 并直连 Node。无新依赖或数据库迁移。

## 1.3.189 — 2026-10-18

- VM 详情页按角色收起无权限的查询与按钮，租户与 super 不再反复弹「当前权限无法执行此操作」；切换槽位重置页面状态（代理选择、测试结果、时区、凭证输入）；账号页与概览「今日」改用当日计数；开机 kernel 未就绪时给出警告，关机提示会关闭调度；确认框回车不再重复提交；各按钮单独显示进行中；内存提升弹窗重置目标档位。（#521）
- 面板其它页面：Anthropic 控制台保存已有地址只提交变更字段，不再覆盖模型、名称与代理；代理池、顶栏与计费页按角色隐藏无权限操作，租户计费不再把 GPT 费用算进 Claude；全槽更新与数据面切换部分失败时显示逐槽明细；风控与模型页不再冲掉未保存草稿，「恢复默认」需确认；日志导出遵循当前筛选；系统提示词页只回写 compatibility；Key 额度用完显示「额度用完」；禁用代理前确认；若干失败误报为成功的提示改为如实报告；健康缓存间隔输入不再逐键钳制。
- 修复集群节点上的槽被 kernel 看门狗每隔几分钟重启：节点槽改经本地中转探测 kernel（超时 3 秒，跨洋往返约 110ms 时 800ms 会误判）；中转未就绪时只在容器确实缺失、停止或重启中才拉起；节点槽启动后写回中转 socket 路径。
- 定时测试「同步到全部槽」改为整块复制：启用开关、频率、时刻/分钟、星期、时区、模型、Prompt、token/effort；Claude 与 Codex 互为另一类的槽只同步开关与时间，保留各自模型与 Prompt；请求先整体校验，不会写一半。定时测试表单每 30 秒刷新，外部修改在未编辑时自动载入，编辑中给出提示而不再静默覆盖；切换槽位重新载入。

已部署机升级：更新 Node 控制面与 web/dist 后重启；无迁移、不必 wrap-cli/sync，不必重建槽位 / 无新 kernel payload。不要覆盖 `routing.json`、`vms/`、`data/` 或 `.env`。

## 1.3.188 — 2026-10-18

- 修复同一会话反复回放已被上游拒绝的搜索历史时，每轮都先 400 再修复成功的问题：仅在同 VM / 账号 / 模型 / 凭据代际确认修复成功后，进程内有界记录精确历史指纹，后续相同历史首跳复用原修复；新搜索内容或执行上下文不预先改写，不改变占位释放、出站 session、缓存 TTL 或签名修复开关。
- 设置 → 协议新增「默认缓存写入 TTL」，可选 5 分钟（`5m`）或 1 小时（`1h`）；复用已有配置保存与槽位热投影，不改变断点布局、透传边界、显式 TTL 或会话 pin 规则。
- system 提示词关闭「Environment」时，统一停止生成环境 / 时区宏，直接省略环境块；官方完整档也可关闭。保留调用方提供的 Environment 与时区，避免 native 预处理误删或 HTTP 槽位选择后覆盖；预览、保存和最终线序按档一致。
- 对齐 Claude Code `2.1.296` 的面板出站身份与 CLI 运行时版本投影，避免新 CLI 被旧 `CLAUDE_CODE_VERSION` 降回 `2.1.293`。
- native 官方透传同时保留 system/tools/messages 的 caller cache marker、显式 TTL 与缺失 TTL；超四点、thinking marker、非法 TTL / 顺序在调度前报 `400 invalid_cache_control`，不静默修复。
- native 重写模式只补齐、裁剪自产 marker，保留模板显式 TTL；非法模板零上游执行，不换号、不冷却。日志和计费保留上游真实 5m/1h usage 分桶。
- CLI 保留带 billing 的官方 / 子代理 wire system，不再要求 SDK identity 才能透传；原生工具预算只保护调用方前缀，保留其显式 TTL 和缺失 TTL。
- GPT 槽在 TTL（10 分钟）内有可用 credits（`has_credits || unlimited`）时仅豁免窗口 cap；显式 park 仍优先；上游 429 清除 credits 并 park。（#508）
- 修复 KVM 交互终端：交互/非 detach 不再包 `timeout 8`（仅保留 SSH ConnectTimeout）；`-e` 按次独立转义，保留值内换行（含 `KIN_PANEL_RC`）。（#509）
- Claude Desktop local-agent（UA 含 local-agent 与 agent-sdk、平台 desktop_app、合法 anthropic-client-version）不再仅凭 cc_entrypoint=local-agent 判成 OMP，避免 claude_code_only 误 403；OMP 专属与 body-only relay 仍保守。（#511）

已部署机升级：搜索历史修复本身只需更新 Node 控制面并重启，不需要同步或重启槽位。要启用本版 2.1.296 的完整 native 缓存契约，还需安装相应 kernel / CLI payload；本机槽定向同步，镜像内置 payload 的集群槽需要新镜像和单独授权重建。已安装 kernel `98357559…` / CLI `244ef884…` 的槽无需重复更新。不要覆盖 `routing.json`、`vms/`、`data/` 或 `.env`。

## 1.3.187 — 2026-10-17

- 更新 Claude kernel：保留未知消息块，以及已知类型中的扩展字段（如 thinking 绑定、引用和工具调用来源），不再在传给 CLI 时静默丢弃；扩展 tool_result 仍参与 continuation ID 校验和大小限制。
- Anthropic 流式 `event: error` 经 `mapUpstreamError` 重映射，Usage Policy 与 non-stream 一致为 `policy_blocked` / `refusal_guard`。（#503、#505）
- 修复网关流路径忽略 `KIN_STREAM_IDLE_TIMEOUT`：与面板 `failover.stream_idle_timeout_ms`、`kernel.json` 同步走同一级联（面板 → cfg.limits → 环境变量 → 默认 180 秒）。（#485、#506）

已部署机升级：更新 Node 控制面及 kernel payload；本机 Anthropic 槽在排空在途请求后同步并重启 kernel。集群节点使用镜像内置 kernel，须构建新槽位镜像并通过重载重建对应容器。已安装相同 kernel 哈希的槽无需重复替换。本次无新依赖或数据库迁移，不修改 Codex kernel；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.186 — 2026-10-17

- `kin-computer` 改为 Ubuntu 22.04 / GLIBC 2.35 基线。Ubuntu 22.04、Debian 12 与 Ubuntu 24.04 均可创建 Docker / KVM 身份；已有槽位身份不重算。

已部署机升级：更新控制面镜像，或更新 Node 控制面并执行 `npm run fetch:payload`。不必 `wrap-cli/sync`，不必重建槽位容器。已有计算机身份不变；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.185 — 2026-10-17

- 一键升级先只读检查槽内 kernel。字节没变且没有待重启标记时，不停调度、不重启。有变化时暂停当前可调度槽，等在途请求结束，再复制并重启变化的槽；crag 与 wrap 都按字节变化重启。
- 排空超时会恢复这次暂停，不留下整池停调度。重启失败的槽保留待重启标记，下次升级继续重启，健康启动后清除。手动关闭的槽不动。

已部署机升级：执行 `deploy/install.sh upgrade`。kernel 没变化时只重启 Node。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.184 — 2026-10-17

- kernel 保留 `redacted_thinking` 的签名；原来没有 `data` 时不再回写成 `null`。交付仍是未压缩动态 ELF。槽内用 bundled `ld-linux` 加载，整包 UPX 会被拒绝。更换后需要 `wrap-cli/sync`。

已部署机升级：更新 `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin`，执行 `wrap-cli/sync`（`restart: true`）。不必重建槽位容器。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.183 — 2026-10-17

- Opus / Sonnet / Haiku 5.5 的出站过滤：历史里出现一块无效 thinking，整段 thinking 与 `redacted_thinking` 都拆掉，只留正文；拆完没有内容的轮删掉。没有 `type` 但带 `thinking` 字段的块也算无效。`redacted_thinking` 有 `data` 就留，否则看签名；非空且非 dummy 的签名不再按 24 字符丢弃。全部有效时不拆。cli-hop 首跳和默认 HTTP 保留路径不变。更早型号仍逐块过滤，`redacted_thinking` 只在签名达到 24 字符时留。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，不必重建槽位容器。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.182 — 2026-10-17

- 代理地理可选 `KIN_PROXY_GEO_V6_LOOKUP_MODE=control-plane`：IPv6 探针仍经代理取真实出口，元数据查询走控制面默认路由；修正默认 IPv6 指定地址 URL（`/json/{ip}`）；仅显式开启且默认主查询传输失败时回退，并校验服务商返回 IP 与已验证 IPv6 一致（含缩写/展开）；默认 `proxy` 两阶段仍经代理。启用方式见 `docs/PANEL_API.md`。（#492、#307）
- 远程 Claude Docker 槽改用镜像烘焙 kernel 入口（`/opt/kin/kin-kernel`，`REMOTE_KERNEL_ENTRY`），不改 GPT 与本机/KVM 命令；新建或重建容器后生效。（#489、#496）
- 修复 Codex 返回配额耗尽（如 `usage_limit_reached`）且无利用率响应头时仍展示过期低用量：作废该槽未达上限窗口的过期利用率缓存，面板显示为未测量（`—`），保留新鲜测量与已封顶窗口；通用限流与成功无头响应行为不变。（#474、#487）
- `docker/kin-kvm/fetch-cloud.py` 在调用 `qemu-img` 前校验源路径为常规文件且非符号链接，收紧路径处理（CWE-78 防御加深）。（#471）
- 用量探测可选 `usage_probe.reset_delay_sec` / `reset_jitter_sec`（各 0–3600，默认 0）：在已知 Extra 5h reset 后，将已到期的周期探测推迟到 `reset + delay + 按账号稳定偏移`；不改官方退避、手动/事件探测与 Messages 健康监视；快照暴露待探测的 `next_probe_at`。（#488、#497）
- 内核看门狗在容器级恢复/重建前先对槽位所在 Docker 主机做有界观测（运行/缺失/已停/Restarting/暂停/unknown）；HTTP/权限/传输失败或观测超时视为 unknown，不消耗重启预算、不盲重启；确认 missing/stopped/restarting 且槽位仍为运行意图时才 revival/recreate，运行中容器仍走既有 kernel 重启；远程 Restarting 崩溃循环纳入看门狗重建；单槽异常与 tick 级 promise 拒绝互不影响。（#491）
- Docker 槽创建可选 `machine.docker_cpus`（`0` 或省略不限；`0.01`–`16` 为 CPU 时间上限）：写入槽位记录并在容器创建/重建时生效（本地 `--cpus`、集群 `NanoCpus`），KVM 与非法值拒绝；不提供在线 PATCH 或把 `vcpus` 隐式映射为 Docker 上限；损坏落盘值在 reload/恢复/重建前拒绝。（#490）
- 修复通知监控在冷却/无事件轮询时误清 `last_error`：仅在实际投递成功时清除，保留上次投递失败；解析 `dispatchNotify` 的 `ok: false` 与部分通道失败，同批次任一失败优先于成功事件。（#483）

已部署机升级：更新 Node 控制面；涉及代理地理 / 用量探测配置见 PANEL_API 与 routing。远程 Claude 烘焙 kernel 入口须新建或重建容器后生效。无新依赖，不必 wrap-cli/sync。不要覆盖 routing.json、vms/、data/、.env。

## 1.3.181 — 2026-10-17

- 采集客户机 CPU、内存、磁盘、MAC、DMI、Shell 与工具链，写入槽位特征并展示于运维页；终端启动打印实时系统特征。
- 采集后同步 worker.json 遥测配置至本机或节点，sidecar 热加载，无需重启；官方初装自动开启遥测默认关闭。

- 代理出口地理查询经 SOCKS5 时由代理端解析目标域名（查询路径内将 `socks5://` 规范为 `socks5h:`），避免依赖控制面本地 DNS；IPv4 与 IPv6 两阶段探测一致，不修改已保存代理 URI，HTTP(S) 代理与本地直连行为不变。（#482）
- 修复 KVM / Docker 槽容器处于 `Restarting` 崩溃循环时被当成运行中：`inspectContainer()` 读取 `State.Restarting`，崩溃循环的容器视为未运行，启动和重载改为重建，不再 `already-running` 短路或对重启中的容器 `docker exec`。新建槽位容器前先 `docker pull` 浮动 tag（`kin-kvm-*` / `kin-os-*`），拉取失败才用本地镜像，旧 runner 镜像可随重建更新；`docker/kin-*/build.mjs --pull` / `--pull-only` 也会刷新已存在的镜像。`kin-kvm-entry` 降权前对容器内 `/dev/kvm` 节点执行 `chmod g+rw`，兼容宿主 `0600` 权限。（#484）

已部署机升级：更新 Node 控制面、Go worker 与 web/dist；新建槽位默认关闭遥测，已有显式开关保留。无需 wrap-cli/sync 或重建槽位容器；遥测 sidecar 下次启动使用新 worker。首次从 1.3.179 升级须先安装 croner@10.0.1。不要覆盖 routing.json、vms/、data/、.env。
## 1.3.180 — 2026-10-17

- 测试链接按槽位定时真实对话（延续 #467 / REQ-0466）：面板结构化调度（每小时/每天/每周 + IANA 时区，无 Cron 文本框），SettingsRepo 持久化，到点 `runVmTestChat`；全局默认模板与「同步调度时间到全部/所选槽」（仅覆盖调度字段）。依赖 `croner@10.0.1`。（#466）
- 已有 Docker 槽可通过面板 `PATCH /api/panel/vms/:id`（`machine.memory`）或槽位详情「内存 → 提升」在线上调容器内存：先 `docker update --memory … --memory-swap …`，读回 `HostConfig.Memory` 一致后才写入 `machine.memory` / `runtime.memory`；失败不写配置。不支持降配或 KVM。（#441）
- 面板新增 admin 专用 Anthropic 控制台（`POST /api/panel/anthropic/messages`，与 VM 测试分离；经控制面转发上游，浏览器不直连）；推理路由收紧：仅 managed 且 category 为 `api` 的协议密钥走已配置的 API 上游，master key 与 `x-kin-backend=api` 不再强制 API 后端（改走 OAuth/VM）。（#478）
- 修复槽位开机成功后仍保留旧 PID、启动时间或停止标记：保存普通槽与 Codex 启动返回的运行信息，并保留等待就绪期间已写入的运行字段，避免在线升内存后 `runtime.memory` 被旧启动快照覆盖；凭证调度规则不变。（#479）
- 修复检查更新失败时被误判为「已是最新」：发布查询失败返回 `check_status: 'failed'`，`latest` / `latest_tag` / `update_available` 为 `null`；关于页显示失败标记并禁用自动升级，自动升级在发现失败时返回 502 `release_check_failed`（显式指定版本仍可用）。外部调用方需区分 `null` 与 `false`。（#480）

已部署机升级：更新 Node 控制面与 `web/dist`，安装新依赖 `croner@10.0.1`（`npm ci`），重启一次 Node。无迁移，不必 `wrap-cli/sync`。注意 #478 推理路由收紧：master key 与 `x-kin-backend=api` 不再强制 API 后端，只有 managed 且 category 为 `api` 的协议密钥走 API 上游；面板 API 变化见 `docs/PANEL_API.md`。#480 后 `/api/panel` 版本检查字段可能为 `null`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.179 — 2026-10-16

- 修复 Claude Code cli-hop 最终出站丢失 thinking 指纹：首个 hop 保留已有签名块，缺少 `signature` 字段时补 `signature: ""`，只有 repaired 重试清理 thinking 历史；`cli-node` 既有登录 / fallback 清理逻辑不变。cli-hop 不再自动开启 signature_repair，须 `routing.failover.signature_repair=true` 才同槽重试，否则签名 400 透传。（#475）
- 新增实际 kernel ELF → cli-node ELF → 本地 upstream capture 回归，覆盖已有签名、缺失字段、空 thinking 与 `redacted_thinking` 的最终 wire。
- 集群节点可以创建 GPT 槽。节点容器只保留身份和出口（`sleep infinity`，标签 `kin.vm.role=codex`），Codex kernel 仍在控制面监听 `vms/<id>/run/codex-kernel.sock`。节点选「本机出口」时 kernel 走该节点的转发，不再从控制面直连。旧的节点 GPT 容器（PID 1 仍是 kin-kernel）在下次启动或重载时重建。KVM 不使用该标签，新建后再次启动不会被重建。crag 数据面、官方 CC 初装、wrap 修复和推理引擎切换仍只在本机。（#473）
- 移除公开树中的闭源探针脚本 `scripts/verify-local-rust-slot.sh`（无运行时变化）。（#472）

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。旧节点 Docker GPT 槽下次启动或重载会按新规格重建。cli-hop / 面板首 hop 保留 thinking 指纹；签名 400 默认透传（须开启「探测→签名修复」才同槽重试）。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.178 — 2026-10-16

- 补齐 `kin-computer` 二进制交付：加入校验固定的 payload、Release 附件及控制面镜像，入口自动安装到 `bin/kin-computer`，默认不再依赖私有 `local-src/`。源码仍不公开，`KIN_COMPUTER_BIN` 可覆盖路径。二进制按 Debian 12 基线构建，避免新版 glibc 导致启动失败；不改已有槽位身份。

已部署机升级：更新控制面镜像，或更新 Node 控制面并执行 `npm run fetch:payload` 安装 `bin/kin-computer`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，不必重建槽位容器。已有计算机身份不变；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.177 — 2026-10-16

- 调试日志容量按 `OCTET_LENGTH` 字节统计，避免多字节正文误算与同步清理读入全文。（#462）
- 修复 Claude 配额闸线弹窗在短视口下无法滚到底部（明确高度 + grid 三行布局）。（#465）

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次；无迁移、无新依赖，不必 `wrap-cli/sync`；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.176 — 2026-10-15

- 修复 Codex 槽在 Node 重启后内核按需未拉起时误报故障：仅当 socket 无监听且本进程无跟踪子进程时诊断为警告 `codex_kernel_idle`（ENOENT/ECONNREFUSED）；超时、HTTP 错误、权限错误及已跟踪子进程不响应仍为 error `codex_kernel_down`。（#459）
- 蒸馏检测器只扫描最新用户正文并跳过工具回传；移除误伤学术知识蒸馏讨论的内置硬规则，保留套取思维链等收割规则。（#453、#456）
- 新槽位由私有 `kin-computer` 生成主机名和 machine-id；新建本机容器发布对应身份，已有容器启动时不改写主机名。控制面需单独安装该二进制并可用 `KIN_COMPUTER_BIN` 指定路径；公开镜像不包含它，缺失时建槽返回 `computer_service_missing`。集群槽镜像已存在时跳过传输；缺少云端基础系统时才拉取，母机只上传程序层。（#452）
- 修复 Claude 流式请求在 session/席位排队过久被 Cloudflare 524：延迟后下发 SSE ping 保活（短失败仍可 HTTP 429/529），已提交流用 Anthropic error 事件收尾；同会话串行增加超时上限，避免卡住占队。（#458）

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖、无 `web/dist` 变更，不必 `wrap-cli/sync`，不必重建槽位容器。新建槽需本机已安装 `kin-computer`（可用 `KIN_COMPUTER_BIN`）；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.175 — 2026-10-15

- 新增槽位「恢复服务」：VM 列表行「更多操作」与模型测试失败结果里都能打开。弹窗先只读诊断（槽位状态、凭证、节点 SSH 链路与集群中继、出口代理与本机出口桥 kin-egress、容器、推理内核、自动恢复、调度），逐项给出状态、错误码和原因；「恢复服务」执行关机→开机，开机与 `POST /start` 同一路径，期间内核看门狗不插手，结束后清除内核故障标记与重启计数，并重新诊断。接口 `GET /api/panel/vms/:id/diagnose`、`POST /api/panel/vms/:id/recover`（同槽并发 409 `recover_in_progress`），租户可对自己的槽调用。
- 模型测试失败时突出错误码与 HTTP 状态，toast 带错误码；5xx 时自动诊断并显示第一个失败项，例如「容器反复崩溃重启：退出码 1，已重启 9 次」。诊断区分容器不存在 / 已退出 / 崩溃循环。管理员额外看到 Docker 错误原文、内核放弃原因和最后几行容器日志（常见令牌、密钥、代理账号已尽量遮盖）；租户只看到错误码、退出码、重启次数等结构化信息，不含原始日志、路径和主机。
- 自动恢复补缺：看门狗遇到容器已删除或已退出（`container_unavailable`）时走完整开机，仍占同一重启预算；每个 tick 检查本机 kin-egress 出口桥与集群节点的 docker 桥 / 槽位中继，挂了就拉起（每个出口或槽位 60 秒内最多一次）；控制面启动后对记录为运行中、容器不存在或未运行的槽位补开机一次（看门狗关闭时不做）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，不必重建槽位容器。Node 启动后会对记录为运行中、但容器不存在或未运行的槽位各补开机一次（`kernel_watchdog.enabled=false` 时不做）；运行中的容器不受影响。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.174 — 2026-10-15

- 修复同一入站 session / device 的连续请求排队时，出站 Session ID 在同一 VM 上跳变：使用出队后、预绑定前的粘性快照，后续轮次复用前一轮已建立的出站会话，日志与 Node 出站请求保持一致。
- 同账号换 VM 时，新出站 session 会正确持久化；换机后只重建一次，后续轮次继续复用。保留取消、空响应和临时借位的既有规则。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，不必重建或重启槽位容器。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.173 — 2026-10-15

- Sonnet 5、Haiku 4.5 以及其他不支持对话中途 `role=system` 的型号，会把每一轮的 `<total_tokens>` 提醒抬进缓存断点后面的 system 尾块。尾块每轮变长，`cache_read` 停在工具和官方前缀（这次约 80.5K），后面的对话每轮整段重写。现在整段只留一条预算提醒，官方前缀里的那条不动。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.172 — 2026-10-15

- 面板恢复 admin 虚拟机「分配给租户 / 收回」：虚拟机列表与机架「更多操作」、详情卡与完整详情页运维 Tab 调用 `PATCH /api/panel/vms/:id/owner`；列表与详情展示租户属主读数。1.3.167–1.3.168 列表/网格改版后前端未再接线，群友反馈找不到分配按钮。
- 通知新增「企业微信群机器人」通道：`notify.wecom` 支持 `enabled` / `webhook` / `mention_all`，Webhook 可填完整地址或只填 key。账号池事件、定时汇报、内核故障告警与邮件、Telegram 共用同一套事件规则。Webhook 按密钥对待，面板与 GET 接口不回显，留空保存不覆盖已有值；设置 → 通知 新增对应卡片与「发送测试」。
- 健康探测可选「全号轮询」：`routing.health_probe.probe_all_slots` 默认关闭，行为与原先一致（首个可用槽成功后停止）。开启后每个间隔对所有可调度槽各探一次，受 `concurrency`、工作时段、冷却与凭证排除约束；列表顺序中首个成功仍写入健康缓存。设置页「探测 → 健康缓存」可开关；`interval_sec` 仍支持 3600 等值。（#399）

已部署机升级：更新 Node 控制面与 `web/dist`（镜像构建会重新编前端），重启一次 Node。无数据库迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。全号轮询与企业微信都默认关闭；企业微信要在设置里填写 webhook 后才发送。

## 1.3.171 — 2026-10-15

- 本地 429（例如 `fable_requires_max`，`exhausted: false` 且没有上游额度头）不再把 5h 标成 rejected。带 rejected 额度头或调用方明确 `exhausted: true` 的真实上游 429 仍拒绝。（#439）
- 流式请求在首字之前就装填保活心跳。等待超过心跳间隔会先写出 200 和 ping，并就此提交，避免 Cloudflare 120s 524；间隔内失败仍可换槽。（#429）
- 未向下游提交的 Codex 上游 503 `server_error` 会排除当前槽并换下一个，已提交或写过响应的不换。（#435）
- 设置 → 账号池 → 重试与切号增加「请求体上限」（8–128 MiB，常用 32 / 64 / 128）。它同时限制网关入站和槽内 kernel / Codex kernel 的 `max_request_bytes`。未设置时 kernel 仍是 32 MiB。保存后 Claude kernel 在空闲时重启。Codex kernel 只在该槽没有其他在途请求时重启，并等旧进程退出后再拉起，避免健康检查复用还在退出的进程。（#436）

已部署机升级：更新 Node 控制面与 `web/dist`（镜像构建会重新编前端），重启一次 Node。无数据库迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。请求体上限的默认仍是 32 MiB，要放到 64 需在设置里保存；保存后各槽 kernel 在没有请求时才会按新上限重启。

## 1.3.170 — 2026-10-15

- 本地代理拆成每台 VPS 一条：控制面 `px-local`，每个集群节点 `px-local-<节点 id>`，接入节点时自动建立。绑定额度、测通、测地理都按各自机器算，不再「所有节点共用」，节点行的探测看该节点的 SSH 链路，地理经节点本机出网查询。槽位只能绑它所在机器的本地代理，传通用的 `px-local` 会自动落到槽位自己机器的那一行，绑到别的机器返回 `local_proxy_node_mismatch`。升级后首次启动会把挂在 `px-local` 上的节点槽迁到各自节点的行，docker 网络不变，运行中的槽不用重建。（#329，#428）
- 虚拟机列表的出口芯片点击即测这个槽的真实出口 IP 与地理（`POST /api/panel/vms/:id/exit-probe`，仅 admin）。本地代理槽测它所在 VPS 那条本地代理，结果同步到代理池页；未绑定或被策略封禁的槽不可点。（#428）
- 新增管理员接口 `POST /api/panel/vms/:id/credential/clear`：清空槽位凭证与账号字段并关闭调度（`no_credential`），保留槽位本身及其代理、时区、指纹等配置。（#438）
- 修复 GPT 槽邮箱显示：导入按「显式邮箱 → ID Token → Access Token」补全身份，账号 ID 不再被当成邮箱，重新导入不再继承旧账号凭证，有凭证但邮箱未知的槽显示「已导入账号 · 邮箱未知」而不是空槽。（#432）
- 修复 Claude 省略 thinking 时首字时间（TTFT）记得过晚、导致输出速度虚高：带 `estimated_tokens` 的 thinking 增量即计为首次输出。（#431）

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无数据库迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。接了集群节点且用本地代理的部署，首次启动会把节点槽迁到各节点自己的本地代理行，并改写 `vms/<id>.json` 里的 `proxy.id`（日志 `[local-egress] vm: px-local -> px-local-<节点>`）；要回滚到旧版本，先备份 `vms/` 和 `data/`。

## 1.3.169 — 2026-10-14

- 修正 #411 改坏的 0 注入契约测试。空的常驻约束仍保留零宽 agent 槽；用量遮罩继续盖住计费头、该槽和 Environment，不盖调用方剩余 system。没有运行时行为变化。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.168 — 2026-10-14

- 计费改为三层价格：手动覆盖 > models.dev > 内置官方快照。models.dev 每 24 小时同步，缺的模型和档位（Mythos、gpt-6、Claude fast、OpenAI flex / priority、长上下文、1h 写入）由内置快照补。修正 Sonnet 5.5 缓存读 $0.10、Fable 5.1 / Mythos 5.1 缓存读 $0.25；去掉 Sonnet 4 / 4.5 超 200k 的加价。Anthropic web search 按 $10 / 1000 次计入费用。缓存写没有 5m / 1h 拆分且未声明 1h 时按 5m 计。
- token 口径统一：`usage_logs.input_tokens` 一律不含缓存，OpenAI / Codex 在写入时扣掉缓存读写。「总 Token」= 输入 + 输出 + 缓存读 + 缓存写，每类只算一次；GPT 不再重复算缓存。虚拟机窗口、`total_tokens`、`today_tokens` 现在都含缓存。`/billing` 的 `tokens_in` 改为输入 + 缓存。
- 托管 key 扣额度与写入日志用同一份计价结果，每个请求只计价一次。
- 模型页拆成「模型」「计费」两个 Tab。计费 Tab 显示每个模型的有效价、来源和与内置价的差异，可编辑覆盖、手动同步 models.dev、按时间段「按当前价重算」（只改官方价 `total_cost`，不动 `actual_cost` 和 key 已扣额度），并列出未定价模型。
- 模型目录自动同步：启动 5 秒后和每 6 小时经 OAuth 槽拉 Claude `/v1/models` 和 ChatGPT Codex 目录。新模型只在 `worker_only` 下直接对外，其他情况先加入并关闭。
- 虚拟机列表拆清三列职责：「今日 / 7D 请求」只显示次数；「用量窗口」只显示额度占比和重置时间；「成本」统一显示 5H / 7D / 总计的官方费用与含缓存 token。网格、展开详情及「查看统计」共用同一份窗口与成本组件，移除列表和弹窗里的估算总量／剩余金额、顶部全池剩余估算及重复累计指标；完整详情页与 API 的估算能力保留。
- 网格卡片底栏将逐格 session slot 改为按设置上限显示的席位容量条（已用 / 上限，保留宽限和排队提示），修复 20 席位挤出调度开关与菜单的问题；限额操作移到用量区，中／大卡片按实际宽度叠放或并排，金额与 token 完整对齐。
- 新接口 `GET /api/panel/pricing`、`PUT /api/panel/pricing/overrides`、`POST /api/panel/pricing/sync`、`POST /api/panel/pricing/reprice`；`/vms`、`/vms/:id`、`/usage` 新增 `estimate_5h` / `estimate_7d` / `estimate_fable` / `window_fable_cost`。见 `docs/PANEL_API.md`。
- API 后端空 system 也会套已配置的官方提示词。`rewrite` 的计费头放在 cache 断点之后。
- 拒答守卫改为不可重试的 400 `policy_blocked`（`code` 仍是 `refusal_guard`），不再返回 503，避免 Claude Code 误提示登录。
- 远程节点的 egress 容器改用配置文件属主的 uid:gid 运行；崩溃循环或旧规格会重建。
- `POST /api/panel/vms/pool-policy` 批量改权重、调度等级和并发上限。单槽 `PATCH` 也可以改 Codex `weight`。
- 修复 GPT OAuth 授权成功后虚拟机面板仍显示「未绑定账号」：换票后从 `id_token` / `access_token` 解析邮箱与 ChatGPT 账号 id。（#409）
- 默认环境变量管理员写入用户列表，可在面板改密码。引导是否完成看数据库密码，不再只看 `.env`。

已部署机升级：**升级前先备份数据库**。迁移 037 会就地把历史 OpenAI / Codex 行的 `input_tokens` 改成不含缓存（判据与原缓存命中率完全一致，命中率分母不变），无法自动撤销，回滚只能恢复备份。已经跑过 037 的机器不会再改这些行。更新 Node 控制面与 `web/dist`，重启一次 Node。无新依赖，不必 `wrap-cli/sync`。控制面需能访问 `https://models.dev`，访问不了时按内置快照计价。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.167 — 2026-10-14

- 官方档在调用方没有 system 时也出站四段：计费头、身份句、官方 prompt、Environment。顺序跟 cli-node 一致，计费头在 prompt 前面。调用方自己的 system 仍放在第 5 段。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.166 — 2026-10-14

- 计费头改放到最后一个 `cache_control` 之后。`cch` 仍按整份 body 变化，但不再打进 1h 前缀，`cache_read` 可以越过工具尾断点。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.165 — 2026-10-14

- 虚拟机页的网格视图改成机架地图：按服务器分机架，机架内按状态分区（在池 / 受限 / 关闭调用 / 未使用 / 无效凭证）分段。机架头显示本机状态构成、席位占用和 5h / 7d 费用与 token 合计，只统计当前筛选下可见的槽位。
- 每台槽位按「费用 / token」两行显示 5h、7d、Fable（仅 Max）和累计四列，竖柱带 70% 刻线和重置倒计时，并显示近 7d 占累计的比例。无效凭证、空槽、额度未探测的槽位直接给出重新授权、绑定凭证或刷新探测。
- 卡片分小 / 中 / 大三档，默认打开网格·大；视图和尺寸会记住。顶部状态分区条同时用于网格和列表的筛选，吊销并入无效凭证。排序新增 7d 费用和累计费用。
- `GET /api/panel/vms` 与用量账号行新增 `total_tokens`（累计输入 + 输出，不含缓存），和 `total_cost` 同源。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.164 — 2026-10-14

- 官方提示词把调用方的官方长提示词放回 agent 槽，并在该块打 1h 断点。不再只留身份句。
- 计费头的 `cc_prompt_index` / `cc_turn_index` 固定在首轮，避免每轮改写 system 前缀、把缓存打穿到工具断点。
- `role=system` 留在消息列表。第 5 段只放顶层 system，对话前缀可以随轮次增长。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。已保存的官方档模板即使没有 `{{caller_agent}}`，出站仍会把官方长提示词插回 agent 槽。

## 1.3.163 — 2026-10-14

- 官方请求也套用协议里设置的 system 档，包括 custom。分类器请求仍不改。
- 协议页「入站准入」新增「官方 Claude Code 家族透传」，默认关。打开后，直连和被识别为中转的官方家族保留入站 system（billing、身份句、system 上的 cache_control），不套当前提示词档。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。开关默认关，升级后官方家族会套用当前 system 档；要恢复透传，在协议页打开该开关。

## 1.3.162 — 2026-10-14

- 风险审计的蒸馏关不再写死收割包装、赛题正则和思考预算下限。这些值只来自面板保存的 `distill-rules.json`：`hard_needles` 是收割包装（官方客户端和 0 注入也拦），删掉即停，不会补回；结构收割的 `max_tokens` 和思考预算都用 `structure.min_max_tokens`；`contest_pattern` 留空则不做赛题结构判断。返回文案也只用该文件里的 `error.message`。出厂 `patterns` 为空，知识蒸馏 / 提取思维链仍由硬正则的 distill 类别拦截，避免两份名单。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。旧的 `distill-rules.json` 若没有 `hard_needles`，加载时把仍写在 `needles` 里的出厂收割句归到收割包装；已经从 `needles` 删掉的不会补回。整份替换该文件则会用仓库里的新出厂配置。

## 1.3.161 — 2026-10-14

加强和优化时区。加强针对 omp、pi 的单独优化。

## 1.3.160 — 2026-10-13

- 系统提示词按五段注入。官方完整是标准：billing、identity、agent、env，调用方 system 在可选第 5 段。官方提示词和 0 注入用同一槽位；第 3 段只放常驻约束，空则去掉。顶层 system 和消息里的 `role=system` 都进第 5 段，不再抬成中途 `role=system`。
- cli-hop 先剥掉入站 billing、identity 和 `# Environment`，再按槽位档覆写。cli-node 只有在出站已经带 billing 和 identity 时才原样放行，否则仍由 CLI 补回计费头和身份句。
- OMP / oh-my-pi 仍是非官方流量：正文进第 5 段，自带的 billing 和 `local-agent` 前缀不转发。旧的 `rewrite` 模式仍把中途 `role=system` 留在消息列表里。

已部署机升级：更新 Node 控制面，并把 `share/wrap-cli/cli-node` 同步进 Anthropic 槽（`wrap-cli/sync`，`restart: true`）。Codex 槽不用这枚 CLI。重启一次 Node。无迁移、无新依赖。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.159 — 2026-10-13

- 风险审计的账号范围改为按「平台 · 套餐」筛选（Claude Max/Pro 跟虚拟机列表同一套判断，GPT 按套餐）。不再按凭证形式。范围条在页面顶部，可收起。只选 GPT 套餐时 Claude 照旧全进关卡；选了 Claude 套餐或指定账号后，没命中的 Claude 才放行。GPT 在设了范围后只检查命中的套餐。没设范围时行为与 1.3.158 相同。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。没设账号范围的关卡，行为与 1.3.158 一致。

## 1.3.158 — 2026-10-13

- 伪造健康探测头（`x-health-real` 一类）不能再绕过密钥配额。内部已认证的健康探测仍不计配额。
- 风险关卡可按已有槽位字段收窄：凭证形式、`plan_type`、槽位 id / 邮箱 / 名称。三个名单取并集，全空时所有账号照旧进关卡。不新增账号属性。Claude 不受这个范围影响。
- 新增单槽「工作时段」（`policy.active_hours`：开工 / 收工、可选星期与钉住时区，开工晚于收工为跨夜班次）。窗口外该槽不参与调度：Claude 在模型与额度门禁之后判，Codex 直接跳过；整池都在休息时两侧都 503 `pool_unavailable` 并带 `Retry-After`（最近开窗时间）；Codex 续接 `previous_response_id` 时绑定槽在休息返回 409 `response_not_portable`。健康探测不挑休息中的槽，pin 诊断不受影响。时区取窗口自带值 → 槽位时区 → UTC，夏令时切换日按实际时刻判定。面板「调度」编辑器可设置，列表显示「休息时段」（受限），新增 `active_hours_timezone` / `active_hours_active` 字段；导出包、写回与重建保留窗口，无窗口导出为 `null`。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。没设工作时段的槽、没设账号范围的关卡，行为与升级前一致。

## 1.3.157 — 2026-10-13

- 增加 Fable 多轮 system 前缀的回归测试，防止历史 system 提醒被抬进顶层 system、冲掉缓存前缀。不改运行时行为。

已部署机不必为这一版升级。没有协议、配额或出口变化，无迁移，不必 `wrap-cli/sync`。

## 1.3.156 — 2026-10-13

- kin-egress 的 DNS-over-TCP 在同一连接上连续回答查询。解析失败回 SERVFAIL 后继续读下一笔，不再在首个应答后关闭连接。解析期间不占用客户端的 10 秒读写超时。
- 面板会话 `panel-sessions.json` 改为同目录临时文件原子替换，权限 `0600`。已经过宽的文件在加载时收紧。写入或加载失败会记一条日志，不再静默丢掉。
- 决策模型不可用且关闭失败放行时，只拦截当前请求，不再把客户端 device 永久封禁。503 拒答缓存在原句后说明是设备封禁、精确一致还是相似正文。

已部署机升级：更新 Node 控制面镜像（内含本次 `kin-egress`）并重启一次 Node。已经在跑的出口要换成这次发布的 `kin-egress`，DNS TCP 复用才会生效。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.155 — 2026-10-13

- 虚拟机详情 → 代理 tab 的出口下拉改为可输入筛选：输入名称、地址、国家、城市、时区或 ISP，只列匹配的可用节点，选中后点「绑定」。
- 「代理」页的搜索框改为筛选可用节点：有关键词时只显示可绑（未禁用、非 dead、无 IPv6 拦截）且有空位的代理，已满或失效的不参与匹配；清空关键词恢复全部列表。
- 「代理」页重排，找节点更快：席位图改成整页宽的横条放在顶部，健康图例仍可点击筛选；下方新增地区栏（本地出口、各国家，城市多于一个时可再细分），每档显示当前筛选下的条数和可绑空位，点一下就筛到该地区。地区栏在超宽屏（≥1536px）是表格左侧的竖栏，更窄时是表格上方的一排，笔记本宽度下表格不被挤成卡片。列表在宽屏下对齐成表格（节点、地区、状态、延迟、席位、已绑槽位、操作），点表头排序、再点翻转。「添加代理」「池设置」收进页头按钮打开的右侧抽屉，「全部测通 / 全部测地理」移到页头。窄屏时表格退回卡片排布。
- 代理列表每条压成一行（约 40px，1366 宽一屏约 13 条）：名称后跟地址，地区只显示国家 · 城市，席位改成「n/上限」+ 小格，已绑槽位行内最多显示 2 台、其余折成「+N」，行尾只留测通和「更多」菜单。点名称展开详情：完整地址、出口地理与 ISP、最近错误、全部已绑槽位与绑定、测地理 / 复制 / 编辑 / 启停 / 删除。顶部席位图变矮，待接代理收成一行。
- 顶部席位图改为按地区成簇的点阵：一个点一个绑定位，实心为已绑（按代理健康着色），空心为可绑空位，淡点为失效 / 禁用代理上用不了的位；一条代理一列，上限高的（如本地代理）折成相邻几列而不是拉高整图。每簇标出地区名和空位数，点地区名即筛到该地区，悬停 / 点列仍与表格行联动。地区栏可收起：竖栏收成只显示地区代码和空位数的窄条（60px），横排收成只剩当前选中的一档；收起状态记在浏览器里，不清除筛选。

已部署机升级：更新 `web/dist` 与 `VERSION`，重启一次 Node 让面板显示新版本号。Node 控制面代码、二进制、kernel / CLI payload 与 1.3.154 相同，无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.154 — 2026-10-13

- 欢迎页首配增加用法选择。个人自用关闭 5h/7d 闸，三档闸线拉到 100%，执行并发拉到 256，RPM 保持不限；蒸馏、硬正则、拒答缓存关掉，决策模型维持关闭且阈值降到 0。中转站把这些项写回出厂值：闸开着，default/Pro 并发 2、Max 并发 4，闸线 85%/80%（Max 95%），蒸馏、硬正则和拒答缓存开着。两种模式都不改提示词、探测、健康缓存和其余开关。`PUT /api/panel/onboarding` 增加 `{ action: "profile", mode: "personal" | "relay" }`，选择记在该用户的引导状态里，完成或跳过引导后仍保留。
- 欢迎页补了各主要页面的一句话说明。配额、风险审计、密钥、虚拟机用量、内核重装多一句：配额闸在设置「配额」；风险审计是出站前的四道关；密钥用 `sk-vm-`，不要把主控密钥写进环境变量；5h/7d 用量在虚拟机列表；内核重装不改凭证、代理和容器。
- system 提示词在没有 `persona_preset`、也没有 `persona_inject` 时默认完整官方提示词（`official_full`）。已写明的档位和旧的 `persona_inject` 不变。仓库里的 `routing.json` 本来就是这一档。
- 自动额度探测和健康缓存改为默认关闭。预热拦截、`max_tokens` 下限和其余探测项不变。已在 live `routing.json` 里写成开的开关保持开。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 live `routing.json`、`vms/`、`data/`、`.env`。要让已部署的探测和健康缓存跟着新默认关掉，在设置 → 探测里关，或删掉 `usage_probe.enabled` / `health_probe.enabled` 后重启。

## 1.3.153 — 2026-10-13

- 设置 → 协议 重排为两块：「入站准入」（Claude / GPT 两侧客户端放行，「识别中转来的官方 Claude Code」也移到这里）与「GPT 链路」（总开关在标题栏）。「仅允许 Claude Code 家族请求」原来是页面最底下第六张卡片，容易漏看，现在放在第一块入站准入里，并列出放行条件。
- 协议页不再提供 Claude 链路的修改：去掉数据面、缓存 TTL、缓存断点。数据面在「内核」页切换；`cache_ttl`、`cache_breakpoints` 只能直接改 `routing.json`，保存协议页时原值保留。
- 去掉「用量」页：侧栏不再显示，`#/usage` 路由删除，`super` 角色的可见页不再含 `usage`。账号 5h / 7d 限额看「虚拟机」列表的用量窗口；总览的「警告 / 限制」提示改为跳到虚拟机页。`GET /api/panel/usage` 仍保留，总览、集群和虚拟机列表在用。
- 「仅允许 Claude Code 家族请求」改严：只认 UA 已不够，直连须同时带 Claude Code 的整组请求头（`x-app: cli`、`anthropic-beta` 含 `claude-code-20250219`、Stainless SDK 头、`x-claude-code-session-id`），Messages 还要官方 system + user_id、会话头与 user_id 会话一致、计费块版本与 UA 一致。count_tokens 只验请求头。CLI 自身的 quota 探测只放行固定原样（`max_tokens: 1`、无 system/tools、单条 user 文本 `quota`、会话头与 user_id 一致）；其他 `max_tokens: 1` 的请求按普通请求判，因为输出下限会把它抬成真实补全。健康探测形状（含账号连通性测试）一律 403，不再由探测缓存回答。中转流量跟随「识别中转来的官方 Claude Code」。面板测试对话和内部健康探测（master key 钉槽）不受影响。
- 蒸馏默认规则不再把 `Respond in the following format: &lt;think&gt;` 当模板。中转用 `Go-http-client` 转发时带这句正常系统提示，`skip_official` 对不上，之前整段 403 `不允许蒸馏`。已保存的规则加载时也会丢掉这句，和裸 `&lt;think&gt;` 一样。收割针、指纹和「提取思维链」这类规则不变。
- 「识别中转来的官方 Claude Code」加强：系统里有官方计费块（`x-anthropic-billing-header` 和 `cc_entrypoint`，且不是 oh-my-pi）就按官方处理，不再同时要求 `user_id`。有的中转用 `Go-http-client` 转发时留着计费块、丢掉 metadata，之前不算官方，蒸馏和其他官方绕过都没走。没有计费块的中转仍要客户端 beta、官方 system 和合法 user_id。`local-agent` 仍不算官方。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。开着该开关、又依赖第三方健康检查或只带 UA 的客户端的部署，升级后这些请求会变成 403。

## 1.3.152 — 2026-10-12

- 用量聚合按每行 prompt 分母计算缓存命中率：Claude 为 input + 读 + 写，Codex / OpenAI 的 input 已含缓存；混用提供商按 token 加权，账号窗口二次汇总保留该分母。首页和用量页复用已算出的 `billing.total`。数据库页 `PromptCacheMetricsPanel` 仍用 input+read+creation 自行重算，不在本次范围内。（#363）
- 内核流 `streamGoWorker`（Claude / Codex 共用）的 TTFT 从首次生成内容起算：文本、推理、已生成的工具名（无参工具可能没有参数 delta）计时；`message_start` / `response.created` / 空完成等元数据不计。日志 `first_token_ms` 用 `firstTokenAt - 入口 t0`，取消和失败保留已观测时间。API 传输路径仍按首条 `data:` 行计时，未改。（#363）
- 槽位 JSON 读缓存保留调度热路径：只缓存文件文本，按 mtime/size/inode 签名命中，每次单独解析，调用者改返回对象不影响下次读取。`getVm` 只把缺文件（ENOENT）当成不存在；坏 JSON、目录和其它读错误继续抛出。`listVms` / `readCodexAccounts` 仍在各自边界跳过坏文件。删除槽位、重建擦除 home、备份恢复会立刻丢掉对应记录和 Codex 凭证缓存；缓存有固定 LRU 上限。`KIN_VM_READ_CACHE_MS=0` 关闭缓存，该变量只是开关不是 TTL。（#384）
- 临界区大额冷请求只按缓存未命中的输入判断，不再把 `max_tokens` 算进未缓存量。Claude Code 的 Opus 把输出上限固定成 128000，之前账号一进临界区，短提示词的新会话会被直接拦下，热会话结算一笔后也全部本地 429，直到下一次官方用量探测。现在短的新会话和已确认热前缀的小请求继续放行；真正的大额冷写入（默认 ≥10 万未命中输入）以及滞后读数下的下一笔大额未命中仍拒绝。8 万左右、低于阈值的冷提示词不再因为输出上限被抬过线；要拦这种写入，调低 `routing.quota.large_cold_uncached_tokens`，不要把输出上限加回去。（#385）
- GPT/Codex 槽不再因 Claude 凭证为空被停成 `no_credential`。新增 `vmHasSchedulableCredential(vm, projectRoot)`：Claude 槽沿用 Claude 凭证判断，GPT 槽读 `codex-credentials.json`（无项目根时回退槽位记录）。槽位启动、代理绑定/重绑/编辑/包更新后的恢复调度、代理重新启用三处改用它；之前预热或重绑会把整池 GPT 槽停掉，请求全部 `503 no_codex_vm`。已被停掉的槽需手动重新启用一次或再走一次上述路径。（#386）

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，kernel / CLI payload 不变，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.151 — 2026-10-12

- 修复消息级 effort 切换：支持该 beta 的模型保留空 `system` 控制轮及其原位置、历史控制和多次切换，不再删除或提升到顶层；顶层 `output_config.effort` 保持入站值。出站携带 `mid-conversation-output-config-2026-07-01`，kernel 序列化保留消息级控制字段。不支持该能力的模型维持原来的末尾提升处理。（#383）
- 本地实际 Node → 新 kernel ELF → 现有 CLI → SSE fixture 验证了新 user 前/后、历史控制和多次切换的出站消息、顶层 effort 与 beta；不等同于真实上游缓存命中验证。

部署该修复需更新 Node 与 kernel payload，并执行 `wrap-cli/sync`；CLI 本身无需重编。没有数据库迁移或新依赖。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.150 — 2026-10-12

- 遥测对齐 Claude Code 2.1.293。`device_id` 使用官方 64 位 user id，发送前去掉 `node_version`、`is_running_with_bun` 和 `betas`，补上 shell 等官方环境字段。
- 新建槽从手写 SMBIOS 品牌库随机抽一条机器画像，写入 `vm.machine.smbios` 后固定使用。已有厂商、型号和系列的槽不重抽。库里是 Dell、联想、惠普、华硕、宏碁、Framework、微星、技嘉的台式机和笔记本。Docker 槽只保存这份身份；KVM 启动读取槽位记录，不再回退全局 OptiPlex 7090。

已部署机升级：更新 Node 控制面与 `kin-worker`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。已有槽的 SMBIOS 不会被这次升级改写。

## 1.3.149 — 2026-10-12

- 控制台入口（`/cc`、`/console`）改为公开欢迎页 `#/welcome`：介绍、能力、三步快速开始和 Claude Code / Codex / curl 接入片段，配色只作用于欢迎页和登录页，控制台主题不变。登录改为独立页面 `#/login`，右上角「登录」进入；`/cc#/login`、`/console/#/login` 旧地址照常可用，未登录打开受保护页面会带 `redirect` 到登录页，登录后回原页面。
- 登录后欢迎页显示首配清单：修改默认密码、出口代理、槽位账号、可调度槽位、`sk-vm-` 密钥、首个成功请求，完成态全部来自网关真实数据，按角色裁剪（租户只算自己的槽和密钥）。首次登录且未完成时落在欢迎页；「跳过引导」或「完成引导」后登录直接进总览，用户菜单「欢迎与引导」可重新打开。
- 新增 `GET/PUT /api/panel/onboarding`：返回各步完成态、`needs_welcome` 和 `base_url`（仅 `PUBLIC_BASE_URL` 设置时），`PUT { action: complete | dismiss | reset }` 按用户写 SQLite `settings.onboarding_state`。admin / super / user 都可调用。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.148 — 2026-10-12

- 硬正则和决策模型的用户文本不再包含工具回传。omp 把 issue、命令输出放在 user 轮的 `tool_result`（以及 `*_tool_result`、`function_call_output`）里，正文引用 `ignore all previous instructions` 会被 jailbreak 规则拦截。用户自己写下的同一句仍然拦截；system 提示词硬正则本来就不扫，决策模型仍看 system。拒答相似度仍把工具回传算进文档。
- pi 插在消息序列里的空 `system` 控制轮（`content` 为空，只带 `output_config.effort` 或 `clear_at`）重新丢掉，不再原样转发出站。v1.3.138（#328）留下这些空轮之后，长会话里每轮一枚空 system，上游无法处理。末尾那条（后面没有 user/assistant）的 effort 仍提升到顶层 `output_config.effort`，当前轮不会退回旧的 `high`；夹在历史轮里的空控制只删除，不覆盖当前顶层 effort。带正文的对话中途 `role=system` 不变。（#374）
- 硬正则规则列表存成空数组（`rules: []`）时回落内置规则，与 `rules: null` 一致；之前内置规则被整体换成空集，`hard_regex_enabled` 仍显示开启，请求日志记 `by: unchecked`。要关掉这一层用 `hard_regex_enabled`。（#370，#371，@jxb412）
- 导入的槽位 OAuth 凭证在文档顶层和 `claudeAiOauth` 里都写 `kinGeneration`，与 Go 刷新器一致；文件仍是 `0444`，槽内 Claude 不能改写共享 refresh token 而丢掉代数。（#373）
- 换票结束于 Claude Code bootstrap（`entrypoint=claude-code&model=claude-opus-5-5`），不再 PATCH 账号 Grove / Help improve Claude。bootstrap 去掉 vscode 字段。`kin-oauth-auth` 随 payload `payload-2026.10.12` 更新。
- `server-side-fallback-*` 与 fallback credit beta 只在请求体显式带 `fallbacks` / `fallback_credit_token` 时附加。
- `GET /v1/models` 只列出该 key 的 `group_type` 能调度的模型：`openai` 只列 GPT，`anthropic` 只列 Claude，`all` 两者都列。（#364，@xjblszyy）
- 虚拟机列表开关调度成功后不再回跳到旧状态、等 5 秒轮询才纠正。（#367，@OneB1ank）
- KVM 槽位降权启动 QEMU 时保留 `/dev/kvm` 的设备组，`/dev/kvm` 属组与槽位主组不同时不再 `Permission denied` 循环重启；TCG 和 UID 0 路径不变。修复在 `kin-kvm-*` runner 镜像里，镜像已重新发布。（#365，#366，@OneB1ank）
- 槽内 `cli-node` 对齐 Claude Code 2.1.293 的请求组装与 CLI 兼容性（随 payload `payload-2026.10.12` 更新）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖。`cli-node` 与 1.3.147 不同，槽位要 `wrap-cli/sync` 才用上新 CLI；KVM 槽位要拉取新的 `kin-kvm-*` 镜像并重建一次。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.147 — 2026-10-12

- GPT / Codex（OpenAI 平台模型）请求默认不过拦截关卡，日志记 `intercept.by = platform`（风控页「OpenAI 平台未接入」）。风控 → 硬正则新增「OpenAI 平台」开关（`jev_intercept.openai_platform_enabled`，默认关）；开启后与 Claude 走同一套硬正则、拒答缓存与决策模型，蒸馏规则仍不扫 OpenAI 平台。之前 Responses 形态的 `input` 取不到用户文本（#368），GPT 请求事实上从未被检查；修好取文本后若直接生效，Codex 放在 user 轮次的 AGENTS.md 会被硬正则误拦并封设备，所以改为显式开启。非布尔值 PUT 400。
- Responses / Codex 形态的 `input`（`message → content → input_text`）与 `instructions` 现在进入硬正则、决策模型和蒸馏的取文本（#369，@jxb412）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.146 — 2026-10-11

- GPT 槽的容器不再循环重启。GPT 槽的 Codex 内核跑在宿主机上，但容器的主进程一直是 Claude 的 `kin-kernel`：它没有 Claude 凭证，等不到 20 个 CLI 槽就在约 4 分钟后退出，`--restart unless-stopped` 再拉起，线上两个 GPT 槽已各重启 1376 次（每次都起一遍 cli-node）。现在 GPT 槽容器的主进程是 `sleep infinity`，带 `kin.vm.role=codex` 标签；没有 `kernel.sock` 也算存活，重载不会再把它删掉重建。没有这个标签的旧 GPT 容器在下一次重载 / 启动时重建一次。Claude 槽不受影响。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。已有的 GPT 槽要各重载一次（面板「重载」或 `POST /api/panel/vms/<id>/reload`），容器会重建一次、容器 ID 改变；宿主机上的 Codex 内核和凭证不受影响。

## 1.3.145 — 2026-10-11

- 5h/7d 闸改成三段，调度和控制台用同一套判断：闸线下 `critical_band`（默认 5%）到闸线上 `gate_overshoot`（新，默认 5%，0–10%，设置 → 配额可改）为「临近闸线」；达到闸线 + 超出量才算闸上、让出席位换 VM。之前临近闸线时同一会话的第二个并发会被拒，预调度随即释放席位、把会话挪到别的 VM（余量还在却切 VM）；现在第二个并发在原 VM 排队，一次只跑一个，不换 VM。新会话优先开到正常 VM，没有时才开在临近闸线的 VM 上，用量过了闸线就不再开新席位。大额冷请求保护（#350）不变，作用范围随临近闸线区一起延伸到超出量。
- 控制台不再把临近闸线的账号显示成「可用」：新状态「5h/7d 临近闸线」（`availability.key = drain`，橙色，仍算在池）。状态优先级改为额度上限 / 门禁 → 503 熔断 → 调度关 → 临近闸线 → 席位满；之前熔断会盖住额度限制。席位满单独显示，不计入「受限」。
- 实时性：席位流加上每台 VM 的在飞请求数，每个请求开始、结束都推一帧；新增 `event: proxy`，SOCKS5 探测结果和代理状态变化即时推到 VM 列表、总览和详情页（详情页之前不接实时流）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`；部署机 `routing.json` 没有 `gate_overshoot` 时按默认 0.05 生效，即升级后账号可越过原闸线最多 5 个百分点才切走；要到闸线即切，在设置 → 配额把超出量设为 0。

## 1.3.144 — 2026-10-11

- 决策模型 key 从 8 把放到 999 把。一行可以写成 `https://host/v1/systemone <key>`，和裸 key 放在同一池里轮换，所以 typesafe 和别的 systemone 可以一起用。
- `401` / `429` / `529` 退役这把 key，之后的请求不再调度它。再次保存密钥列表会把还在列表里的 key 重新启用。网络错误和其它 HTTP 状态只跳过这一跳的同一主机，不退役 key。模型故障放行的 keyword 写成 `网络异常` 或 `上游 <status>`。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移。不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.143 — 2026-10-11

- 首次部署不再种下一个删不掉的 `vm-01`。之前入口会写成活跃槽，而删除接口拒绝删除活跃槽；只有这一个槽时无法先切换，所以首个槽删不掉。重启还会把文件种回来。现在空环境可以直接启动。只剩一个活跃槽时可以删除，并清掉活跃指针；还有其他槽时仍要先切换活跃再删。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。已有的 `vm-01` 不会被删掉；它若是唯一槽位，升级后可以直接删除。

## 1.3.142 — 2026-10-11

- 日志列表默认隐藏「认证」类时，不再把无槽位的 403 策略拒绝一起藏掉：`claude_code_only`、`key_group_mismatch`、`vm_pool_unavailable`、`distill_blocked` 等已有明确分类的错误码照常显示。之前只按「无槽位 401/403」判定，这些拦截在默认视图里看不到，要勾「显示静音」才出现。入站来源统计口径不变。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.141 — 2026-10-11

- 「仅允许 Claude Code 家族请求」开启时，拦截提前到健康探测之前。此前像健康探测的第三方短请求（如 `hi`）会被探测缓存答出 200，或在探测 fail-closed 时得到 503 `health_unavailable`，而不是 403 `claude_code_only`。官方 Claude Code 的探测请求不受影响。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.140 — 2026-10-11

- 设置 → 协议新增「仅允许 Claude Code 家族请求」（`routing.compatibility.claude_code_only`，默认关）。开启后，Claude 模型的请求只放行官方 Claude Code：识别与人设/拦截路径共用 `isOfficialClaudeCodeTraffic`，「识别中转来的官方 Claude Code」开启时也放行被中转的官方流量；放行带官方 `claude-cli` UA 的 `max_tokens=1` 探测与 `count_tokens` 请求。其余（第三方客户端、`/v1/chat/completions` 等 OpenAI 格式入口调 Claude）在选号前返回 403 `claude_code_only`，`count_tokens` 同样拦截。GPT 模型与 Codex 搜索不受影响。该错误归「请求格式」，不计 SLA 失败；非布尔值 PUT 400。
- 仓库只保留源码：`web/dist`、`bin/kin-*`、`share/wrap-cli` 的 ELF / glibc、`share/crag` 不再进 git，并已从全部历史中清除（所有 tag 的提交号随之改变）。控制台与 `kin-worker` / `kin-egress` 在镜像构建与 CI 中由源码编译；闭源 kernel、`kin-oauth-auth`、`cli-node`、`cc-node`、crag kernel 与 glibc shim 放在独立的 payload Release，由 `deploy/payload.json` 按 sha256 钉住，`npm run fetch:payload` 下载并校验。镜像额外带上 crag kernel，入口写进 `share/crag`。版本 Release 附件名不变。
- amd64 源码安装（`install.sh --from-source` / 目录有 `.git`）此前只按 `docker-compose.yml` 拉 ghcr 镜像，并没有构建本机 checkout。现在安装 / 升级会在 `.env` 写 `COMPOSE_FILE=docker-compose.yml:docker-compose.build.yml`（已有值不覆盖），按 checkout 构建；面板一键更新不再重复叠加同一个构建文件。

已部署机升级：镜像安装照常（一键脚本或面板更新），无迁移。源码安装（`--from-source` / 目录有 `.git`）这一次用新版 `curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade`：新脚本 `git fetch --force --tags` 接受重写后的 tag，旧面板的一键更新会因 tag 冲突失败。源码构建需要能访问 GitHub Release 下载 payload。重启一次 Node，不必 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.139 — 2026-10-11

- 租户日志按属主隔离：`GET /api/panel/request-logs/stats` 的错误集合、入站鉴权失败（含客户端 IP）与粘性命中只统计租户自己的请求，租户侧不再返回全站 `totals` / `config`。日志属主改为写入时快照槽位当时的属主（`usage_logs.vm_owner_user_id`），平台槽分配给租户后，分配前的历史日志不再对新属主可见。升级前的历史日志不回填，租户只能按自己的用户 / 密钥看到；此前租户在自己槽上用面板 test-chat 产生的旧日志将不可见（#353，@XiangZheng2283）。

已部署机升级：更新 Node 控制面，重启一次 Node。启动时执行迁移 `036_usage_logs_vm_owner.sql`（加列 + 索引，大表建索引期间短暂阻塞写入）。不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.138 — 2026-10-11

- 修复继承全局 rust 引擎（槽配置未写 `inference_engine`）的槽不进内核看门狗的问题：CLI 重启预算用尽后按 60s/300s/900s 重启容器，用尽后标 fault 并通知，不再一直 `healthy:false`（#343）。
- 已停止 / 已失效的槽位不再每 15 秒被 cli-node 守护进程 `docker exec` 一次，日志里不再刷 `[cli-node-guard] vm-xx No such container`。
- 修复运行中槽位改绑另一条 SOCKS5 后仍挂在旧 `kin-eg-*` 网络、透明出口 IP 不变的问题：重载时若容器网络与当前绑定出口不一致则重建容器（cli-home / run / 磁盘 / machine-id 挂载保留），不再仅 `docker restart`。同一条代理改上游时也会重启 `kin-egress`，避免面板显示新出口、流量仍走旧出口（#325）。
- pi 在消息序列里插入的空 `system` 控制项（`output_config.effort`，例如当前轮 `max`）不再被空内容清理丢掉，也不会和相邻 system 轮次合并。当前轮有效 effort 记入日志；不支持对话中途 `role=system` 的模型把最后一条消息级 effort 提升到顶层 `output_config.effort`。出站补 `mid-conversation-output-config-2026-07-01`（#328）。
- 工具参数流式下发 `failover.eager_tool_streaming` 改为默认开启：未配置时给自定义工具加 `eager_input_streaming`，避免 Claude Code 经中转写大文件时静默触发 180 秒空闲超时。显式 `false` 仍关闭。已部署且 `routing.json` 里写了 `eager_tool_streaming: false` 的机器保持关闭，请到面板「重试与切号」打开（#339）。
- 请求日志列表把 HTTP 200 但 `final_state=incomplete` 的条目从绿色成功改成橙色未完成样式，悬停显示 `error_code`，避免把已提交却未写完的流当成成功（#339）。
- 绑定 SOCKS5 / 本机出口后槽位 `proxy_cli_enabled` 不再被后续写入打回 `false`。OAuth 提交、创建后启动、重置、包导入和重绑都会把该标志与已绑定出口一起保存；调度不再把已绑出口的槽当成 `no_eligible_accounts`。启动时会修好已被这个 bug 写成 `false` 的现有槽位（#332）。
- 5h/7d 闸线临近时（默认闸线下 5 个百分点）会按本请求规模准入：小请求或已确认缓存热请求仍可走；预估大额冷缓存（默认 10 万未命中 token，含 `max_tokens`）不再打到只剩约 1 个百分点余量的账号，先改选其他有余量账号，全池都在临界区则本地 429 `quota_guard_request_too_large`，不打上游。已达闸线仍拦截普通请求。粘性/占席请求同样过闸。临界区内成功结算后，读数未刷新前下一笔大请求也会被挡住；失败或取消释放预留。闸是尽力保护，不把美元换成官方百分比，也不截短上下文。设置「配额」可改临界带宽与阈值，默认开启（#342）。
- 集群节点上的本地代理在管理台显示为「节点名local代理」（例如 `东京-01local代理`），控制面槽为「当前VPS local代理」。代理池仍共用一条 `px-local` 与绑定额度，绑定计数标明「所有节点共用」；节点分组写「出口为该节点本机」，控制面探测不再当成节点出口。租户只看到「local代理」，不暴露节点名或其他租户槽位。本次不改配额语义（#329）。
- 面板一键更新会识别当前 Compose 项目，用独立助手重建并 `--force-recreate` 控制面，轮询健康、启动时版本和此前健康槽位的内核鉴权后再报告成功；不再只改磁盘 `VERSION` 就显示「已是最新」。无法识别实际服务时返回 `409` 并给出宿主机命令。升级到本版本这一次仍由旧版助手执行，新流程从下一次更新起生效；验收失败不会自动回滚，会保留失败状态与助手日志（#331）。
- 控制面调用内核同时发送 `X-Kin-Internal-Token` 和 `x-internal-token`，兼容 1.3.120 前后的槽内核、源码内核和 api-kernel（#331）。
- Codex Responses Lite（`gpt-6-astra` + `reasoning.context=all_turns`）累计加密推理历史超过 128 KiB 时，上游会在出字前返回结构化 `server_error`；网关原先只读 `error.status`，把外层 `status: 500` 落成 502。同一槽保留最新连续推理历史（上限 120 KiB）再试一次，并把上游 500 如实报成 500（#334，基于 @OneB1ank 的 #335）。`KIN_CODEX_REASONING_HISTORY_FALLBACK=0` 可关闭该恢复。
- 租户（`user`）在自己的槽位上点「查询额度」「使用重置券」「Claude 限额查询 / 重置」，以及对自己的密钥「清零」「轮换」不再返回 403。之前前端按钮已对租户开放，但权限白名单漏了这些接口；归属校验不变，访问他人的槽位或密钥仍返回 404（#351）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。启动时自动把「已绑定出口但 `proxy_cli_enabled=false`」的槽位修好。不要覆盖 `routing.json`：若其中明确写了 `eager_tool_streaming: false`，升级后仍关闭，需在面板「重试与切号」打开；新配置项 `routing.quota.guard_large_cold` / `critical_band` / `large_cold_uncached_tokens` 缺省即生效。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `vms/`、`data/`、`.env`。

## 1.3.137 — 2026-10-11

- 首次安装后按脚本打开 `http://<ip>:8787/cc#/login` 不再 404。`/cc` 与 `/cc/` 和控制台 `index.html` 一样下发，且 `no-store`。Host 是未加括号的 IPv6 或非 ASCII 名字时不再在进路由前 500，路径照常路由；路径里的非法 `%` 不再冒泡成 500。

已部署机升级：更新 Node 控制面并重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.136 — 2026-10-10

- 槽位可创建为 KVM 虚拟机（与 Docker 子容器并存）。新增 `routing.vm`（默认形态、内存、vCPU、磁盘、CPU 型号、SMBIOS、MAC 前缀、`allow_tcg`）；创建时可覆盖内存 / vCPU / 磁盘并固化到 `vm.machine`。槽内存改为读 `vm.machine.memory` → `routing.vm.memory`（默认 `512m`），移除 `KIN_VM_MEMORY`。`GET /api/panel/cluster/local` 返回 `kvm: { ok, accel, error }`；节点 preflight 在 `runtime_type=kvm` 时含 `kvm` 检查。租户创建表单读 `GET /api/panel/vms/create-options`（与 `POST /vms/create` 同 ACL），因为 user 不能读 cluster/local 与 routing。
- KVM 槽 runner 镜像 `ghcr.io/dofastted/kin-kvm-{ubuntu,debian,arch,fedora}`，`os-catalog` 每项有 `kvm.image` / `kvm.cloud_image`。Release 由 `.github/workflows/guest-images.yml` 构建，离线构建上下文 `docker/kin-kvm/`，本机构建 `node docker/kin-kvm/build.mjs`。
- 控制台「导入」重做为一条上线流程：槽位（新建或选已有空槽）→ 出口 → 账号 → 上线，右栏随步骤显示进度与这台槽的规格；新建时按平台、形态、系统、规格顺序选择，KVM 不可用时选项禁用并写明原因。区域与语言单独成「环境」区：区域只写入槽位标签，语言写入槽位与指纹（`en_US` / `zh_CN` / `ja_JP` / `C`，非法值 400 `invalid_locale`）。创建不再单独指定并发与权重，跟随设置里的全局默认（并发创建后可在槽位详情钉住）。
- 新增「规格」页（资源组，仅管理员）：默认形态、内存、vCPU、磁盘、CPU 型号、SMBIOS、MAC 前缀与 TCG 开关，右栏显示本机 KVM 状态与客户机将读到的硬件。各组默认收成一行当前值，点开再改。设置里的「虚拟机」分页移除。槽位页的快捷创建与导入流程共用同一套表单；创建时的「规格」同样默认收起。内存可选 `256m` / `512m` / `1g` / `2g` / `4g` / `8g` / `16g`；低于 1G 时表单提示 OOM 风险。
- 修复槽位列表与总览接口缺少 `runtime_type` / `machine`，KVM 槽在列表中被标成容器。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。原先用 `KIN_VM_MEMORY` 的部署，先在 `routing.json` 写 `vm.memory`（可选 256m / 512m / 1g / 2g / 4g / 8g / 16g），否则新槽回落 `512m`。不要覆盖 `vms/`、`data/`、`.env`。

## 1.3.135 — 2026-10-09

- 对话中途 `role=system` 的模型白名单按官方文档补齐：Fable 5 / 5.1、Mythos 5 / 5.1、Opus 4.8 的这类轮次按原位发出，不再拼进顶层 `system`。之前这些模型的 `system` 每轮变长，提示缓存从 `system` 处断开，后面整段对话每轮重写 1h 缓存。文档列明 Sonnet 5 不支持，它的这类轮次改为挪进顶层 `system`（#324）。

已部署机升级：更新 Node 控制面，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.134 — 2026-10-09

- 命名账号池（`/api/panel/vm-pools`）：多把密钥绑定同一池，成员只在池上维护。调度、故障转移、排队和粘性会话都限制在当前成员内；池停用、为空或不存在返回 403 `vm_pool_unavailable`，不回落全局。未绑定的密钥仍按原来的 `group_type` / `allowed_vms`。迁移 `034_vm_pools.sql`（#320）。
- 代理可开「域名转发」（`domain_forward`）。kin-egress 只在本助手刚答过、且该 IP 只对应一个主机名时，把透明 TCP 的 SOCKS CONNECT 写成主机名；故意的 IP 字面量保持原样，多个主机名共享同一地址则拒绝猜测。默认关闭。IPv6 代理地址和这条开关是两件事。迁移 `035_proxy_domain_forward.sql`。打开开关时只重启该出口的 kin-egress，不重载槽位 worker（#322）。

已部署机升级：更新 Node 控制面、`web/dist` 和 `bin/kin-egress`，重启一次 Node。启动时执行迁移 `034_vm_pools.sql`、`035_proxy_domain_forward.sql`。不必 `wrap-cli/sync`，不要动槽容器。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.133 — 2026-10-09

- 遥测只读 `seed_policy.telemetry_disabled === false`。`disable_nonessential_traffic` 与 `do_not_track` 由这一位派生，不再单独作为开关或判定依据。虚拟机页「遥测」开关在默认开时为开；详情状态同一位，进程是否在跑另计。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。已有槽的磁盘种子要等下一次播种才把派生旗标写成同一极性。

## 1.3.132 — 2026-10-09

- 控制台左上角 GitHub 右侧增加「文档」，指向入门站 https://vm2api.fkcodex.com/zh/。
- README 与 `docs/RISK.md` 写明封控拦截顺序：蒸馏 → 硬正则 → 拒答缓存 → 决策模型 → 放行出站，并记下 1.3.122 以来调用方能碰到的变化（本地代理、模型页、密钥范围、流空闲）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.131 — 2026-10-09

- 本地代理语义扩展为「当前VPS的本地代理」：槽位走所在 VPS 自身出口。集群节点上的槽位绑本地代理时，除槽内流量外，控制面代发的请求（OAuth 换票 / 刷新、测试对话、地理 → 时区）也经该节点 SSH 链路从节点出网；节点未连接时这些请求直接失败，不回落控制面直连。节点槽时区跟随节点出口地理（#318）。
- 创建槽位可指定出口（`proxy_id`），部署到集群节点时可直接选本地代理；越权 / 不存在返回 404，失效 / 绑满返回 409（#318）。
- 控制台：本地代理在导入、槽位详情、代理页、创建弹窗中固定排第一，标注 `local:<VPS IP>`（节点 = 节点地址，本机 = 本地代理出口 IP）；「本地出口」文案统一为「本地代理」（#318）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。节点 sshd 需允许 TCP 转发（`AllowTcpForwarding`，默认开启）。

## 1.3.130 — 2026-10-09

- 修复风险审计统计：正常请求的 `error_code` / `final_state` 为空时，拦截判定在 SQL 里得到 NULL，既不算拦截也不算放行，面板「放行出站」只剩个位数、「今日入站」远小于实际。判定改为对空值安全；新增 `total`（今日全部推理入站 + 其它路径上的关卡拦截），各关占比与放行率统一以它为分母（#316）。
- 关卡判定（哪一关、命中词、规则）此前没有写进 `usage_logs.intercept`，放行原因全是「未记录」、拒答缓存命中显示为错误文案。现在每条请求都记录判定；升级前的旧日志仍归为「未经关卡」（#316）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。

## 1.3.129 — 2026-10-09

- 面板「协议」页改为「风险审计」（`/risk`）：顶部按拦截顺序列出蒸馏 → 硬正则 → 拒答缓存 → 决策模型 → 放行出站五道关与今日计数；每关可看今日命中（按词/规则归并）、拦截流水（点开即请求详情，判断误伤）和本关设置。「放行出站」单列模型故障放行与上游拒答，用于发现漏拦。原「入口」端点复制与模型 id 列表移到「模型」页顶部。旧 `/protocol` 链接不再可用（#314）。
- 模型页改成卡片式模型矩阵，单个模型点击弹窗配置参数、上下文窗口、别名覆写、官方 beta 和计费说明。Anthropic / OpenAI 平台切换保留，Haiku 5.5 提供 100K 实用模型入口。
- `claude-haiku-5-5` 默认上下文、默认 `max_tokens` 和输出上限从 128K/1M 收敛到 100K；旧 1M/128K 默认设置会自动迁移到 100K，管理员自定义值不被重置（#312）。

已部署机升级：更新 Node 控制面与 `web/dist`，重启一次 Node。无迁移、无新依赖，不必 `wrap-cli/sync`，二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.128 — 2026-10-09

- SOCKS5 出口地理检测新增 IPv6，与 IPv4 `geo` 并列写入 `geo_v6`（`proxies.geo_v6_*`）；启动时自动执行迁移 `033_proxy_geo_v6.sql`（#309，Fixes #307）。
- 修复 Claude 完整 OAuth 授权码换票的 state 对齐：CAI / Claude Code 粘贴 `code#state` 时只发送 `#` 后的 state，仅 code 时不发送 state；Setup Token 与 Cookie 流程不变（#311）。

已部署机升级：更新 Node 控制面并重启一次 Node，以便 applyMigrations 执行 `033_proxy_geo_v6.sql`。不必 `wrap-cli/sync`，不必重编 `kin-oauth-auth`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.127 — 2026-10-09

- 仓库自带的 `src/config/routing.json` 有两个顶层 `codex` 键，后一个覆盖前一个，`codex.quota` 读不到。新装或用仓库默认配置首次启动时，会被当成旧版配置跑一次 OpenAI 限额迁移：重写 Codex 槽的 `policy`，并把 `routing.json` 改写成展开格式、权限改成 0600。现在合成一个 `codex` 块，取值不变（#308）。

已部署机升级：只更新 Node 控制面并重启一次 Node，无需 `wrap-cli/sync`，二进制不变。已部署机的 `routing.json` 首次加载时已补过 quota，不用改；不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.126 — 2026-10-09

- 流空闲上限可在面板「重试与切号 → 流空闲超时」配置（`failover.stream_idle_timeout_ms`，默认 180 秒，30 秒–60 分钟；未配置时用 `KIN_STREAM_IDLE_TIMEOUT`）。网关、`kernel.json` / `worker.json` 的 `idle_timeout_seconds` 与 kernel job 看门狗共用这个值。保存后热写各槽 `kernel.json`，运行中的 rust kernel 在空闲时自动重启以读取新看门狗值（#305）。
- kernel job 看门狗读的是不带前缀的 `JOB_IDLE_SECS`，此前文档里的 `KIN_JOB_IDLE_SECS` 从未生效。槽内 `kin-kernel` 启动脚本现在从 `kernel.json` 读取并导出它。crag 数据面与无启动脚本的槽仍是默认 180 秒；go 引擎槽的 `worker.json` 在下次启动时才更新。
- 工具参数流式下发开关 `failover.eager_tool_streaming`（默认关，面板「重试与切号」）。开启后给自定义工具加 `eager_input_streaming: true`，上游边生成边下发大参数，避免长 `Write` 静默超时；服务端工具不动，客户端自带的值优先（#305）。
- 统计页与日志汇总的缓存命中率分母按每行口径计算：Claude 为 input + 缓存读 + 缓存写，Codex / OpenAI 的 input 已含缓存；混用提供商按 prompt token 加权（#302，关闭 #301）。

已部署机升级：更新 Node 控制面并重启一次 Node。`share/wrap-cli/kin-kernel` 启动脚本变了，**需要 `wrap-cli/sync`** 才能让看门狗跟随面板值（逐槽重启 dataplane，不要 `docker rm`）。kernel、cli-node 等二进制不变。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`；新配置项缺省即旧行为。

## 1.3.125 — 2026-10-08

- 托管密钥可以限定平台和勾选的虚拟机（`group_type` = all / anthropic / openai + `allowed_vms`）。调度、故障转移、Codex 选槽、`count_tokens` 与 `/v1/usage` 只落在范围内的槽；调用另一平台返回 403 `key_group_mismatch`。新增迁移 `032_api_key_group_type.sql`。
- 一台完成的槽可以导出成 `vm2api-vm-package` JSON，再导入。id 被占用时顺延到下一个空号，SOCKS5 写入代理池并绑定，然后启动、排队初装、探测。账号页可以下载、导入并覆写这一台，不改 id。
- 创建槽不再预填美国时区。没有 SOCKS5 地理探测结果时显示「时区未配置」；创建、包导入或启动绑定出口后，没有时区的槽写入出口时区。手改仍会钉住，不被后续绑定覆盖。
- 普通用户导入包只能绑定自己的 SOCKS5，不能绑定本机直连或平台/他人的同凭据出口（403 `proxy_forbidden`），包里的 `seed_policy` 不生效；`package` 不能用作槽 id。运行中的槽覆写包后重载 worker。
- 修复 Codex 工具参数在 done-only、完整 item 和 completed 快照中丢失的问题（#293）。API backend 与槽位出口均按整条响应保存工具状态，支持并行工具、稳定索引、缺失后缀补发和终结去重；Anthropic 转换输出真正的 `tool_use`。已发送参数与最终快照冲突、或参数不是 JSON 对象时，流式与非流式都返回结构化 502，不把有 usage 的失败计为成功。
- Claude Code Messages 的 `thinking.display=updates` 与 `dangerous_tool_use` safeguards 分别带匹配的 thinking-display-updates / dangerous-tool-use beta（#296、#297）。门控经 kernel 已有 body 通道交给 CLI，在 SDK 最终构造请求时生成 header；不删除合法字段或换成 summarized，不用 afk-mode 替代 safeguards gate。
- 以 2.1.293 的实际请求与协议定义核对出站参数：保留调用方 thinking、output_config、工具开关和其他合法顶层字段；分离通用、模型能力、按字段与调用方 opt-in 的 beta，不再常开旧版可选功能。保留 setup-token 精简基线、API-key/OAuth 边界和 Haiku 5.5 adaptive thinking；fast-mode 只随支持模型的显式 fast 请求开启。
- Node、CLI 与 OAuth 换票二进制的 SDK 出站指纹对齐 `0.128.0`，不是 SDK 依赖升级。Bootstrap 继续只带 OAuth beta，不套用 Messages 列表。
- 槽内 kernel 副本 `share/wrap-cli/kin-kernel.bin` 与 `bin/kin-kernel` 对齐（1.3.123 只换了主文件）。`wrap-cli/sync` 本来就用主文件，槽内实际运行的 kernel 不变。

已部署机升级：更新 Node 控制面并重启一次 Node，迁移 032 启动时自动执行。`share/wrap-cli/cli-node` 与 `bin/kin-oauth-auth` 字节会变，**需要 `wrap-cli/sync`** 更新驻留 CLI（逐槽重启 dataplane，不要 `docker rm`）。kernel 无需重编。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.124 — 2026-10-08

- 决策模型不再把「引用系统提示 / 复制技能名」当成破限或诱导。综合题只看色情、暴力和破解软件授权。渗透题只有明确的攻击目标才算。面板里仍是旧内置题面的，读配置时换成新题面；改过的句子保留。
- 只有一道题落在阈值下方 0.08 以内时不拦。两道题都低于阈值，或一道题明显更低，仍然拦。
- Jev 拦截不再写入拒答缓存。已经记成「请求被协议拦截」的指纹和相似命中也不再短路，下一次重新打决策模型。硬正则本来就不进这张缓存。
- 蒸馏针不再把单独的 `<think>`、`</think>` 当蒸馏。近 24 小时 420 条命中全是贴进来的 `<assistant>` 思考记录，没有一条是「按该格式作答」的模板。`Respond in the following format: <think>` 仍拦。面板里若还留着这两个裸标签，加载时丢掉。

已部署机升级：只更新 Node 控制面，重启一次 Node。不必 `wrap-cli/sync`，不必重启槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.123 — 2026-10-08

- Claude Code 出站身份对齐 2.1.293。UA、`CLAUDE_CODE_VERSION`、槽内 cli-node、kernel 缺省和换票二进制都是 `claude-cli/2.1.293`。CCH 种子不变。
- 模型列表加入 `claude-haiku-5-5`。原生 1M，`max_tokens` 128000/128000，默认 effort `medium`，知识截止 June 2026。裸 `haiku` 仍是 Haiku 4.5。三方回退 Haiku 4.5，没有 gateway id。
- `thinking.budget_tokens` 改成 adaptive。`disabled` 只在 effort 为 high 及以下保留。
- 计费 haiku_55：$0.10 / $0.50，缓存写 5m $0.125、1h $0.20，缓存读 $0.01。prompt 超过 10 万 token：输入 $0.50、输出 $2.50、缓存读 $0.05，缓存写 1.25× / 2×。

已部署机升级：更新 Node 控制面并重启一次 Node。`share/wrap-cli/cli-node`、`bin/kin-kernel`、`bin/kin-worker`、`bin/kin-oauth-auth` 字节会变，**需要 `wrap-cli/sync`**（逐槽重启 dataplane，不要 `docker rm`）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.122 — 2026-10-08

- 确定性蒸馏正则只放在硬前置，类别是 distill。保存蒸馏配置不再把这组正则补回去。命中仍是 403 `distill_blocked`。它们跟蒸馏总开关走，不跟硬正则开关：关掉硬正则仍拦这些短语，关掉蒸馏拦截则放行。官方客户端和 0 注入仍拦。针、指纹和结构收割留在蒸馏检测器。
- gpt 模型只跳过 distill 类硬规则。同一句里后面的硬规则仍然生效。
- 放行原因按实际检查来记：规则扫过是 `regex`，蒸馏和硬正则都关、决策模型又没配地址是 `unchecked`，模型连不上是 `fail-open`。
- 协议页「今天」显示请求、拦截、放行、Jev 清洗和 Jev 拦截。点详情可按来源看每条规则的命中词、规则和数量。
- 硬正则已经拦住的请求不再写入拒答缓存。`phishing kit` 进硬规则，安全课里的 phishing 讲解不命中。

已部署机升级：只更新 Node 控制面和 `web/dist`，重启一次 Node。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.121 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.121 — 2026-10-08

- `official_full` 只在 Opus/Sonnet 5 把调用方 system 放进对话中的 `role=system`。Haiku 和 Claude 4.x（含 opus-4-6、sonnet-4-5）留在顶层 `system`，避免上游 400 `role 'system' is not supported`。
- 官方初装不再强制 `CI=1`。hello 空输出或非法 JSON 记失败，不再把空 stdout 当成成功。
- 自定义工具的 `eager_input_streaming` 布尔值原样保留，缺省不补。
- 已提交给客户端的 Claude 流如果上游中途断开且不是超时、也不是未完成的 thinking 块，补 `stop_reason=max_tokens` 收尾。日志仍记 `stream_incomplete`。
- 非官方请求不再因为正文里出现或消失「搜索 / search」而增删 `web_search`。显式开关和已回放的搜索结果不变。

已部署机升级：覆盖控制面并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.120 — 2026-10-07

- 内核线协议去掉 `kin_` 前缀，和已经发出的 cli-node 对齐。帧是 `host_ready`、`slot_ready`、`job_start`、`job_done`、`job_error`、`stream_event`、`response_headers`、`cancel_ack`。头是 `x-internal-token`、`x-terminal-state`、`x-usage`、`x-model`、`x-stop-reason`、`x-rate-limit-headers`。新内核只给子进程设 `CLAUDE_CODE_NATIVE_SLOTS`。`kin-codex-kernel` 的内部鉴权头同样改成 `x-internal-token`。
- cli-node 守护在槽还没 sync 时仍认旧的 `CLAUDE_CODE_KIN_NATIVE_SLOTS`，不把现网内核 CLI 当泄漏杀掉。两边同时在时留无前缀的那个。
- 协议入口的硬正则可以在拦截页改、关、删，或恢复内置。`vmpanel-keygen`、`ssh-keygen` 不再命中 `keygen`。每条请求记下是哪道闸拦截或放行：蒸馏、硬正则、拒答缓存、Jev 判安全、正则未命中、模型故障放行。判定顺序不变。
- Codex `web.run` 的 `POST /v1/alpha/search` 和 `/alpha/search` 由 GPT 槽转到 ChatGPT `alpha/search`。没有 hosted web_search 的模型，缺这条路由时一轮搜索会整段失败。要调用方密钥。401/403 先沿用槽里已经刷新的 token，否则该槽只刷新一次再重试。额度、鉴权和 5xx 换下一个 GPT 槽。
- 控制台侧栏收成监控、资源、协议、系统。总览不再内嵌统计图，统计、日志、用量各自一页。厂商图标按变体单独引入，去掉未生效的 Google Fonts。带内容哈希的 `assets/` 用长期 `immutable` 缓存，`index.html` 仍是 `no-store`。

已部署机升级：更新 Node 控制面和 `web/dist`，重启一次 Node。替换 `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin`（sha256 `c59a1292…`，两者相同）以及 `bin/kin-codex-kernel`（sha256 `11c8ec08…`）。**需要 `wrap-cli/sync`**（逐槽重启 dataplane，不要 `docker rm`）。`cli-node` 与 1.3.119 相同，不要换。1.3.119 写的「不要替换 `kin-kernel`」到此为止，这次必须换内核。启动时跑迁移 `031_usage_logs_intercept.sql`（`usage_logs.intercept`）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。`kin-worker` / `kin-egress` 与 1.3.119 相同。

## 1.3.119 — 2026-10-07

- 修复 1.3.118 的 cli-node 与现网 kin-kernel 不配套：内核启动参数仍是 `CLAUDE_CODE_KIN_NATIVE_SLOTS` / `CLAUDE_CODE_KIN_HOST_REFRESH`，新 CLI 只认去掉 `KIN_` 的名字，于是落到官方 `--print`，空 stdin 报 `Input must be provided either through stdin or as a prompt argument when using --print` 后退出，内核反复重启也起不来。现在两套名字都认，先进入 native stdin 循环。

已部署机升级：只换 `share/wrap-cli/cli-node`（sha256 `5d0f966c…`），**需要 `wrap-cli/sync`**（逐槽重启 dataplane，不要 `docker rm`）。不要替换 `kin-kernel`。控制面源码与 1.3.118 相同。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.118 — 2026-10-07

- 官方初装 `/usage` 对齐槽内 cli-node 2.1.284。print 模式不再把交互式 `/usage` 丢掉，改为回写 `GET /api/oauth/usage` 的全部窗口：`five_hour`、`seven_day`、`seven_day_sonnet`、`seven_day_opus`、`seven_day_oauth_apps`、`extra_usage`（含 `monthly_limit`、`used_credits`）。两个主窗口加上任一具名字段即算完整，不再因为没有旧的 Fable `limits[]` 重试失败。
- 初装、常驻、面板终端和 `setup-token` 改设源码实际读取的 `CLAUDE_CODE_HOST_REFRESH=1`、`CLAUDE_CODE_VERSION=2.1.284`、`USER_TYPE=external`。
- 构建产物目录 `dist/` 不入库。

已部署机升级：更新 Node 控制面（`src/`、`scripts/`）并重启一次 Node。`share/wrap-cli/cli-node` 字节变化（sha256 `2a4c89c5…`），**需要 `wrap-cli/sync`**（逐槽重启 dataplane，不要 `docker rm`）。kernel / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.117 相同。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.117 — 2026-10-07

- 控制台账号池、配额、粘性改为主次摘要与完整配置弹窗；运行明细按需展开。弹窗取消不污染草稿，「应用到草稿」与全局「保存」分开，VM 本槽保存单独生效。
- 新增独立 `codex.quota`：OpenAI 5h/7d 本地闸线、并发、RPM、对话窗口在准入时生效。Claude 分档保存不改 OpenAI 限额。软闸调整不切断在飞流，不清除上游硬限制或人工关闭。
- OpenAI VM 可单独设 `max_sessions`。缺少 `codex.quota` 的旧配置在启动时补上，不覆盖凭证或操作员开关。
- 网关自己合成的 429（`fable_requires_max`、`pool_rate_limited`）不再把账号标成 5 小时额度用尽。真正的上游 429 和 `You've hit your limit` 仍记额度。
- Codex `POST /v1/responses` 流的 SSE 事件名改为 payload 的 `type`（`response.created`、`response.output_text.delta`、`response.completed`），不再每帧都是 `event: response`。

已部署机升级：只更新 Node 控制面与 `web/dist` 并重启一次。启动时若 routing 里没有 `codex.quota` 会补上，不覆盖已有限额和凭证。不要手改或覆盖 `routing.json`、`vms/`、`data/`、`.env`。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.116 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽。

## 1.3.116 — 2026-10-07

- 协议入口收成一条前置闸门：蒸馏硬规则、去掉 system-reminder 并按需展开 base64 后的硬正则、拒答缓存、决策模型。决策模型走 `/v1/systemone`，题库默认六题一起问（综合、色情、破限、逆向、渗透、网络攻击），高分表示安全，任一题低于阈值拦截。题库可在面板增删改。阈值、去重、送模长度、失败放行都可配。最多 8 把 key，401 / 429 / 529 换下一把。Jev、本机 Laya、ModernBERT 共用这套。模型故障默认放行。
- 上游内容错误码（`content_policy`、`content_filter`、`cyber_policy`、`moderation_blocked`、`safety_violation`、`usage_policy`）和 Usage Policy 文案一样永久写入拒答缓存。拒答守卫开启且封禁 device 时，蒸馏、硬正则、模型违禁和这些错误码都会封禁入站 device id。

已部署机升级：只更新 Node 控制面与 `web/dist` 并重启一次。无迁移。`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.115 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.115 — 2026-10-07

- 某一档的常驻约束开关打开后，这段文字会写进该档的 agent 块。保存的模板即使丢掉了 `{{agent_standing}}`，也不会再跳过。其它档的开关仍然分开，面板不再因为模板未引用而锁死这个开关。

已部署机升级：只更新 Node 控制面并重启一次。无迁移，`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.114 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.114 — 2026-10-07

- 拒答缓存除精确指纹外，用户正文 MinHash 估计 Jaccard ≥ 0.90 也在 hop 前返回 503 `refusal_guard`。比较的是用户轮次，不含共享 system，短于 512 字的正文不做近似。一条约 5 万 token 的拒答，改掉大约一成仍会被拦住。面板可关掉近似，或把阈值改成 80/85/90/95。
- 拒答守卫命中（精确、近似，或上游内容拒答入库）后，永久封禁该入站 session 的 device id。之后同一 device 的任意 prompt 都不再 hop。空 device、短于 8 字符的值不封。面板可关闭封禁，并查看、解除或清空。`DELETE /api/panel/refusal-device-blocks` 同样可解封。

已部署机升级：只更新 Node 控制面并重启一次。启动时跑迁移 `030_refusal_near.sql`（拒答表增加 `signature`，新建 device 封禁表）。`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.113 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.113 — 2026-10-07

- Claude Code Usage Policy `API Error`（`unable to respond` / `legal/aup`，内核常报成 HTTP 400 `upstream_invalid_request`）不再当无效请求，也不再 `repair-and-retry` 或换号。客户端改为 503 `refusal_guard`。该 prompt 永久写入拒答缓存（`expires_at` 为空），相同 model + prompt 在 hop 前拦住。账号不因此冷却。`stop_reason=refusal` 的缓存命中也改为 503。

已部署机升级：只更新 Node 控制面并重启一次。无迁移，`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` / `kin-codex-kernel` 与 1.3.112 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.112 — 2026-10-07

- 修复 GPT/Codex 槽在长输出时客户端收到空回复（日志里是 `codex_upstream`、HTTP 200、0 token，客户端反复重试）：`kin-codex-kernel` 原来用子串匹配整帧来判断 `response.completed` / `response.failed` / `"status_code":429`，而 `*.done` 帧（`response.output_text.done`、`response.function_call_arguments.done` 等）里带着整段生成内容，正文一提到 `response.completed`，内核就提前断开 websocket，丢掉后面的 `output_item.done` 和 `response.completed`（含 usage）。现在只认顶层 `type`（`response.completed` / `response.incomplete` / `response.failed` / `error`）或顶层 `status_code: 429`，和 codex-proxy-rs 一致。
- 控制台侧栏左上角版本号不再被截断：版本号（发布说明链接）单独占一行、字号加大，过长时换行；GitHub 链接移到下一行。
- 重建控制台产物。

已部署 x86 机升级：换 `bin/kin-codex-kernel`（sha256 `98715a2f…`）并更新 `web/dist`。替换后停掉 `kin-codex-kernel` 进程，再重启一次 Node：Node 留着它自己拉起的内核子进程句柄，只杀进程不重启 Node 的话，该槽会一直 503。无迁移，`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.111 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.111 — 2026-10-07

- 控制台「设置 → 账号池」重做：顶部「实时态势」显示 Claude 席位占用 / 宽限、各 VM 排队、全局排队与 `queue_max`，并按草稿策略预估下一席落点（席位 SSE 实时更新）；参数分为开席策略（平衡 / 填充示意卡、手动开关优先）、席位（全局席位上限 `inference.session_slots` 从「协议 → Claude 内核」移到这里、宽限、每席位预算预留阶梯图）、排队（排队上限、粘性 / 全局等待、总重试时限时间轴）、重试与切号、熔断（流程示意），滑块 + 常用档位 + 一键恢复默认，范围与后端规范化一致。
- 「设置 → 配额」三个分档并排编辑，5h / 7d 闸线轴上标出本档各 VM 当前用量；5h / 7d 闸、周仓拆分改为说明卡片，并写明闸线与预调度余量的关系。
- VM 详情「运行」栏的并发 / RPM、Session 槽位、配额三块合并为「调度」块（席位格、排队、并发、RPM、席位上限、调度等级、配额闸，覆盖项高亮），一个「调度配置」弹窗可逐项选「跟随」或「本槽」；5h / 7d 用量条标出生效闸线。
- `PATCH /api/panel/vms/:id`：`max_concurrency` / `max_rpm` / `session_slots` 传 `null` = 去掉本槽覆盖，立即落回分档 / 全局值。VM 行新增 `concurrency_override`、`rpm_override` 与 `scheduling_inherited: { max_concurrency, max_rpm, session_slots }`。
- 修复 setup-token / 伪装路径重建 `anthropic-beta` 后丢掉 `thinking-display-updates-2026-08-18`，请求体仍带 `thinking.display: "updates"` 导致上游 400：出站头没有该 beta 时改写为 `omitted`（`summarized` / `omitted` 不动）；cli-hop 只做这一项改写，仍不跑完整 beta 清洗，`role=system` 轮次不被提升。
- 重建控制台产物。

已部署 x86 机升级：更新 Node 控制面（`src/`）与 `web/dist`，重启一次 Node；无迁移，`routing.json` 不用改。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.110 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。全局席位上限的设置入口从「协议 → Claude 内核」移到「设置 → 账号池 → 席位」。

## 1.3.110 — 2026-10-06

- Claude 号池新增预调度（席位规划）：席位按入站 device 计（device id → metadata `session_id` → `cache_control: ephemeral` 内容哈希 → IP + UA + system + 首轮内容哈希，API key 不参与；一次性短探测不占席位）。同一 device 的并发请求共用一个席位、共享 VM 并发，在 VM 内按到达顺序等待，不拆到两台 VM。席位数沿用 `session_slots`（VM 覆盖 → 全局，上限 20）；最后一个请求结束后保留 `pool.seat_grace_ms`（默认 30 秒）；开新席位要求 5h/7d 余量 ≥ (已占 + 1) × `pool.seat_budget_reserve_pct`（默认 2%）。新 device 先回粘性 VM，否则按策略 `balanced`（占用率最低）或 `fill`（已占最多未满）开席位，同级比余量；都满时进全局 FIFO，新到请求不插队。诊断 pin 照旧绕过。跨 VM 换号时旧席位立即释放并在新 VM 开席位、更新设备绑定。
- `routing.pool`：`strategy` 只保留 `balanced` / `fill`，旧值（WRR / 轮询 / LRU / fill-first）读出为 `balanced`；新增 `queue_max`（默认 50，1–999，计入全部 Claude 排队请求：全局队列、各 VM 席位 / 并发队列、冷却 / RPM 等待；满了立即拒绝不入队）、`seat_grace_ms`（0–120000）、`seat_budget_reserve_pct`（小数，0–0.5）；删除 `max_waiters_per_account`。设置保存热生效，不再重建调度器。
- 号池排队超时 / 排队已满 / 等待用完由 429 `rate_limit_error` 改为 **529 `overloaded_error`**（code 仍为 `pool_overloaded`，新增内部原因 `pool_queue_timeout`），总带 `retry-after`（≥ 1 秒，优先取席位宽限到期）。SLA 统计照旧不计为失败；通知日报新增 529 计数。Codex/GPT 槽不变。
- 删除 Claude 会话窗口：档位与 VM 配额覆盖的 `max_sessions` / `session_idle_min` 及其准入判断移除（旧值读入时忽略），可用性不再出现「会话已满」。Codex 的 `max_sessions` 不变。
- `/api/panel/vms` 的 Claude 行改为 `seats_used` / `seats_max` / `seats_grace` / `queue_depth` / `conc_waiting`，不再带 `sessions` / `session_active` / `session_max`（Codex 行保留）；响应新增 `pool_queue: { global_queue_depth, queue_max }`。SSE `event: seats` 载荷改为 `{ seats, global_queue_depth, queue_max, ts }`，去掉 `holds`。
- 状态码语义统一（429 = 调用方 / 上游限额，529 = 容量，503 = 没有合格账号）：剩余账号全部处于上游 529 过载冷却时返回 529 `pool_overloaded`、全部处于上游 429 限流冷却时返回 429 `upstream_rate_limit`（都带 `retry-after` = 最早恢复时刻），不再一律 503；最后一跳内核槽忙 `slot_busy` 改为 529 `pool_overloaded` + `retry-after`；上游 429 透传上游 `retry-after` 响应头，上游 529 总带 `retry-after`。`count_tokens` / `GET /v1/usage` 的 Fable 无 Max 账号改为与 Messages 相同的 429 `fable_requires_max`，号池与上游 429/529 映射和响应头与 Messages 一致。Codex 槽 429 `pool_overloaded` 一律带 `retry-after`（≥ 1 秒）。日志错误类：无错误码的 503 归「无可用账号」、`kernel_unavailable` / `restore_in_progress` 归「其它」；面板总览错误率提示补 529，日志状态筛选补 503 / 529。
- 熔断配置 `pool.circuit_failure_threshold`（1–20）/ `pool.circuit_open_ms`（≥ 1000）读入即规范化，0 或非法值写成实际生效的默认 3 / 30000，面板显示与熔断器一致；上游 500/502/503（及非超时 504）进熔断的规则不变。席位键按资源归属（平台 / 用户）隔离，不同归属复用同一 device id 不会互相释放席位。（#258）
- 修复对运行中的本地槽做重载 / 启动（改代理、换绑、导入凭证、官方初始化、`/vms/:id/reload`、start）时总是 `docker rm -f` 重建容器：存活判断原来看从未被绑定的 `run/worker.sock`，现改看 PID1 内核绑定的 `run/kernel.sock`，健康槽改为 `docker restart`，不再换容器（#256）。
- 修复遥测 sidecar 丢失后不会恢复：本地槽 `docker restart` / `docker start` 后补起 `kin-worker telemetry`；内核看门狗每 10 分钟检查一次各槽，已启用遥测但容器内没有 sidecar 时重新拉起（覆盖 Docker 自动重启、宿主机重启、sidecar 因 4xx 自行退出）。检查放在看门狗关键路径之外，不拖慢内核重启判断（#257）。
- 重建控制台产物。

已部署 x86 机升级：更新 Node 控制面（`src/`）与 `web/dist`，重启一次 Node；无迁移，旧的 `routing.pool` / 档位 / VM 配额字段读入时自动规范化（不用手改 `routing.json`）。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.109 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。客户端注意：号池容量不足改为 529 `overloaded_error` + `retry-after`（原 429），全部账号冷却时按原因返回 529 / 429（原 503）。

## 1.3.109 — 2026-10-05

- 修复 Claude VM 席位（`session_slots`）按在飞请求数计数：同一会话的并发请求共用一个席位，占用数改为不同席位数；VM 已满时，已占席位的会话的新并发请求仍可进入，新会话照旧等待（`session_slots_full`）。实际并发仍受 `max_concurrency` 限制。席位在该席位最后一个请求结束后释放。
- `/api/panel/vms` 的 Claude 行新增 `seats_used` / `seats_max` / `queue_depth`，来自调度器实时席位簿与等待队列；`session_active` 仍是保留到 `session_idle_min` 的会话窗口计数，两者分开展示。VM 列表与详情卡的「在飞」不再用 `session_active` 兜底。
- 新增面板 SSE `GET /api/panel/pool/stream`（需面板登录；`user` 只收到自己可见的 VM）：席位占用/释放、入队/出队后约 250ms 推送 `event: seats` 快照，15s 保活。VM 列表页订阅后即时更新席位与排队数；断线期间仍按 5s 轮询，5s 后自动重连。
- 删除 VM 后用量页和总览不再列出、也不再把该槽计入账号数、请求 / token 合计、5h / 7d 峰值和近限额。`accounts` 行仍保留；账单历史继续用全表，已删槽的花费仍带邮箱（#252）。
- 修复「设置 → 通知」测试邮件 / Telegram：`POST /api/panel/notify/test` 补上 `mergeNotifyConfig` 与 `sendNotifyTest` 的导入，不再 `ReferenceError`（#254）。
- 重建控制台产物。

已部署 x86 机升级：更新 Node 控制面（`src/`）与 `web/dist`，重启一次 Node；无迁移。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.108 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。#248 未进入本版。

## 1.3.108 — 2026-10-05

- 修复长会话续聊回放网页搜索历史时偶发直接返回 400 `Invalid encrypted_content in search_result block`：这条 400 本应把搜索历史转成纯文本后在同槽修复重试一次，但长转录上游要 3–4 分钟才回 400，已超过 120 秒总重试期限，修复跳被丢弃。修复跳现不受已用尽的总期限拦截（等座最多 30 秒，仍只修复一次）。
- 出站请求体 / 请求头只在「设置 → 日志」的 Debug 模式下保存；请求头 `x-kin-debug` / `x-kin-log` 触发的单次 debug 只保存入站请求体与响应，不再保存含网关改写（persona / overlay）的出站请求体，避免租户读到（#250）。

已部署 x86 机升级：只更新 Node 控制面（`src/`）与 `web/dist`，重启一次 Node；无迁移。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.107 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.107 — 2026-10-05

- 面板 `/logs`：详情改为居中弹窗（概览 / 决策链 / 性能 / 原始数据），整行可点击或键盘 Enter / Space 打开，全屏模式下也能打开；修复表头与数据行错位（#247）。
- 日志记录实际发给上游的出站 Session：迁移 `029` 给 `usage_logs` 加可空列 `outbound_session_id` 及索引；Session 列改为「出站 Session」，客户端会话另列为 `clientSessionId`，按会话筛选匹配两者任一，活跃会话与概览按出站会话统计。此前的历史行出站 Session 为空（#247）。
- Debug 模式额外记录回给客户端的状态码、响应头（脱敏）与响应体（脱敏、按 `KIN_REQUEST_LOG_DEBUG_CHARS` 截断）；出站请求体按本次请求的日志模式保存，`x-kin-debug: 1` 单次 debug 也能看到；Codex 路径补存出站请求体 / 请求头（#247）。
- 日志的供应商决策链与活跃会话只取调用方自己的数据（#240）。
- 重建控制台产物。
- 实验性 ARM64 控制面（#243，@SmileYangzy）：Node、Python、Docker CLI、Go worker / egress 原生 ARM64，slot 仍为 `linux/amd64` 经 QEMU 运行；`deploy/prepare-arm64.py` 事务式准备固定版本的 `qemu-x86_64` binfmt handler；`docker-compose.arm64.yml` / `deploy/Dockerfile.arm64-control` 支持源码构建。桥接槽位到本机 egress 的 REDIRECT 流量补限定 bridge / 子网 / helper 端口的 INPUT 放行规则。
- 发布分架构：控制面镜像新增单架构 `vX.Y.Z-amd64` / `vX.Y.Z-arm64`，`vX.Y.Z` / `latest` 改为包含两者的多架构清单；Release 新增 `kin-worker-linux-arm64`、`kin-egress-linux-arm64`。无后缀附件仍为 linux amd64，名称不变。
- 版本参数可带 `-amd64` / `-arm64`（及 `-x86_64` / `-aarch64`）后缀：一键脚本与面板一键更新都剥离后缀取版本号，与宿主架构不符时拒绝。ARM64 上写入 `VM2API_IMAGE_TAG=vX.Y.Z-arm64`；amd64 仍写不带后缀的 tag。
- `install.sh` 按 `uname -m` 识别架构，ARM64 自动下载并执行 QEMU 准备，旧版本无 ARM64 发布时直接报错；`status` 显示架构与镜像 tag。安装时 `.env` 补 `VM2API_HOST_ROOT`（只填空），`--dir` 非默认目录的面板一键更新也能挂到正确宿主目录。ARM64 源码安装与 `deploy/init-arm64-env.py` 写入 `COMPOSE_FILE`，面板一键更新在 ARM64 源码安装缺该项时拒绝执行。
- QEMU 下 slot 进程的 `/proc/<pid>/exe` 是模拟器：终止数据面进程与 PID 1 拓扑判断改按 `argv[1]` 识别，ARM64 主机上 kernel 重启不再残留旧 cli-node / kernel。

已部署 x86 机升级：更新 Node 控制面（`src/`）、`web/dist` 与部署脚本，重启一次 Node；迁移 `029` 只加列，启动时自动执行。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.106 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.106 — 2026-10-05

- Web「代理 → 管理」新增「关闭 DNS type 64 / 65」开关，配置 `dns_disable_svcb_https` 为布尔值，默认关闭并持久保存。
- 开启后向 SOCKS5 透明出口下发 DNS 覆写参数 `dns_empty_types: [64, 65]`，SVCB（64）与 HTTPS（65）查询返回 `NOERROR` 空答案，不请求上游；A、AAAA 等其它查询正常转发。关闭后恢复正常查询，UDP / TCP 均支持。
- 保存后重载本机已绑定出口；集群出口在下次槽位启动或重载时读取新设置。本地直连出口不使用此设置。
- 重编 `bin/kin-egress`，重建控制台产物，增加配置持久化、API 和 DNS 服务回归测试。

已部署机升级：更新 Node 控制面（`src/`）、`web/dist` 和 `bin/kin-egress`，重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.105 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。DNS 开关变化会重载本机已绑定出口；集群节点需更新出口镜像后，在下次槽位启动 / 重载时生效。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.105 — 2026-10-05

- 面板 `/logs` 重写为滚动日志（虚拟滚动、分组筛选、详情抽屉、供应商链、费用明细、活跃 Session），新增 `/statistics` 统计页（今日 / 7 天 / 30 天 / 本月，按用户 / 密钥 / 模型 / 槽位聚合与排行榜）（#239）。新接口 `/api/panel/usage-logs*`、`/api/panel/statistics*` 只读；`user` 角色只看本人数据，统计维度仅 `key` / `model`。迁移 `027` 给 `usage_logs` 加可空列 `session_id`、`reasoning_effort`，此前的历史行不参与会话筛选。
- 代理池支持代理名称（#235）：编辑弹窗可填「代理名称」，列表、槽位、授权面板显示「名称 · host:port」；只改名称不重载已绑槽位。迁移 `028` 给 `proxies` 加可空列 `label`。
- 修复无调用方会话 ID 时，首条 user 第一块是逐字固定的 `<system-reminder>`（日期、工作目录）会让同一天同一目录的不同会话共用一个粘滞槽和同一个出站 session（#236）。粘滞指纹与出站 session 种子现取首条 user 中第一个不是纯 `<system-reminder>` 的文本块；全是 reminder 时仍取第一块。后续块照旧不参与，同一会话逐轮增长不会新开槽。计费 / persona 使用的首条文本不变。
- Codex `outbound_session: passthrough` 且入站没有会话 ID 时，不再发 `null`，改用同一套确定性种子派生出站 session。
- 升级后以 reminder 开头、又没有会话 ID 的在途会话会重新绑定一次槽位。
- 修复 API Key 页「复制」在 HTTP（非 HTTPS、非 localhost）访问的部署上提示「复制失败」：浏览器只在安全上下文提供 `navigator.clipboard`。复制现先用剪贴板 API，不可用或被拒时改用选区复制（弹层内也可用）；仍被浏览器拦截时打开密钥弹层，在弹层里再点「复制」，再失败则选中密钥提示按 Ctrl+C。
- 重建控制台产物。

已部署机升级：更新 Node 控制面（`src/`）和 `web/dist`，重启一次 Node；迁移 `027`、`028` 只加列，启动时自动执行。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.104 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.104 — 2026-10-04

- 修复 1.3.103 起槽内 cli-node 守护进程把非内核的 `-p` 进程一律 SIGKILL：面板运维终端里的 `claude -p`、官方初装的 hello / `/usage` / 常驻以及 `setup-token` 会被杀（终端里显示 `Killed`）。守护现按进程环境识别：内核 CLI 认 `CLAUDE_CODE_KIN_NATIVE_SLOTS`（只留最早一个），初装带 `KIN_OFFICIAL_CC=1`、`setup-token` 带 `KIN_SETUP_TOKEN=1` 的不动，活跃面板会话里的任意 `claude` 不动，其余泄漏进程照旧清理；读不到环境的进程不再误杀。

已部署机升级：更新 Node 控制面（`src/`、`scripts/`），重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.103 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.103 — 2026-10-04

- 修复 Claude 槽内 cli-node 与宿主 Go Refresher 同时换票：两边锁不互斥，并发刷新会重复使用同一 refresh token，后到的一方拿到 `invalid_grant`；CLI 写回还会丢掉 `kinGeneration`/email/account。kernel 拉起的 cli-node 与面板运维终端现带 `CLAUDE_CODE_KIN_HOST_REFRESH=1`，临期或 401 时只重读宿主写入的凭证，换票只由宿主执行。
- 官方初装（hello、`/usage`、常驻）与 `setup-token` 改用槽内 `~/.kin/cli-node`，不再 `curl claude.ai/install.sh` 安装官方 Claude Code；这些进程同样带 `CLAUDE_CODE_KIN_HOST_REFRESH=1`。初装常驻与内核 CLI 同一二进制，改用进程环境标记 `KIN_OFFICIAL_CC=1` 识别和清理，不会误杀内核 CLI。缺 cli-node 时初装报错、`setup-token` 返回 `cli_node_missing`；删除 `scripts/repair-official-cc-bins.mjs`。已装的 `~/.local/bin/claude` 不再使用，可手工删除。
- 重编 `cli-node` 与 `kin-kernel`，重建控制台产物。

已部署机升级：更新 Node 控制面（`src/`、`scripts/`）和 `web/dist`，重启一次 Node；`bin/kin-kernel`、`share/wrap-cli/cli-node`、`share/wrap-cli/kin-kernel.bin` 字节变化，**需要 `wrap-cli/sync`**（逐槽重启 dataplane，不要 `docker rm`）。新 CLI 必须与新 kernel 一起上线。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.102 — 2026-10-04

- 修复 SSH 扩展节点的 SOCKS5 槽在换票提交时启动失败：远端 `egress.json` 字符串先编码为 Buffer，再按字节分块写入 SFTP，避免 `buffer is not a Buffer`；原子替换和 0600 权限不变。
- 修复 Cookie（sessionKey）换票的 authorize 请求漏传 `organization_uuid`，被上游以 400 `Invalid request format` 拒绝；重编 `bin/kin-oauth-auth`，授权码换票协议不变。

已部署机升级：更新 Node 控制面（`src/`）、`bin/kin-oauth-auth` 和 `web/dist`，重启一次 Node。kernel / `cli-node` / `kin-worker` / `kin-egress` 与 1.3.101 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.101 — 2026-10-04

- 修复 OAuth 凭证刷新、落盘更新及 401 恢复触发共享 kernel/CLI 重启，导致同槽其它并发请求断流的问题（#224）。CLI 在创建 API client 前读取最新凭证；刷新后仅重试当前请求，保留在途请求及现有进程。
- 修复启动时读取 VM 摘要中的套餐字段错误，把 Max 槽凭证写成 Pro 的问题（#226）。按已识别的 Max 套餐修复历史 Pro 默认值，保留 token、凭证 generation 和其它有效套餐。
- 修复出口 PID 文件过期或 PID 被复用时误认进程、误发 SIGTERM 的问题（#227）。启动、停止和探测均核对 kin-egress 可执行文件及其配置路径，兼容已替换的可执行文件和等价路径写法。
- 重新构建控制台产物，与当前前端源码保持一致。

已部署机升级：更新 Node 控制面（`src/`）和 `web/dist`，重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.100 相同，**不需要 `wrap-cli/sync`**，不需要重启槽容器。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.100 — 2026-10-04

- 下线控制台压测页（研报并发、能力/答题探针）及对应管理 API（`/api/panel/concurrent-test*`、`/api/panel/probe-test*`）。侧栏不再显示「压测」。虚拟机测试与 `GET /api/panel/test-models` 保留。

已部署机升级：更新 Node 控制面（`src/`）和 `web/dist`，重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.99 相同，**不需要 `wrap-cli/sync`**。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.99 — 2026-10-03

- 修复 GPT 槽（无 `account_uuid`、用量行 `account_id` 等于槽 id 且没有 email）在 VM 页被当成 leftover，累计/窗口费用显示 $0。`lemeryvorhees@gmail.com`（`vm-codex-01`）日志里有费用，`vm-01` 因为用量行带着 email 所以正常。现在 leftover 判定与后端一致：没有 uuid 的槽保留该行；`/usage` 用槽 email 补上；`GET /api/panel/vms` 也盖费用字段。

已部署机升级：更新 Node 控制面（`src/`）和 `web/dist`，重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.98 相同，**不需要 `wrap-cli/sync`**。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.98 — 2026-10-03

- Codex hop 把公开 API 的 `service_tier: "fast"` 改写成官方线值 `priority`，并在 kernel envelope 里带上 Codex 兼容头和 `x-codex-routing-hint`。客户端 Authorization 不转发，由 kernel 贴所选 OAuth。`bin/kin-codex-kernel` 按 codex-proxy-rs 出站契约补齐：body 规范化（`store=false`、string input、system→developer、拒绝字段剥离）、默认 originator/version、≥15MiB 先 HTTP、WS close 1009 不当传输重试、SOCKS5/`socks5h` 含 IPv6 literal。Unix-socket 查询契约不变。已运行的 Codex kernel 进程要重启；不要 `docker rm`。

- Codex 默认 UA / kernel `version` 对齐官方 `@openai/codex@0.160.0`（`codex_cli_rs/0.160.0 (linux x86_64)`）。目录 `auto` 失败时的 fallback 从 0.158.0 改为 0.160.0。开源 UA 形状仍是 `{originator}/{version} ({os} {os_version}; {arch})`；kernel 出站保持 linux amd64 稳定身份。

已部署机升级：更新 Node 控制面（`src/`）、`web/dist`、`bin/kin-codex-kernel`，重启一次 Node，并杀掉已跑的 `kin-codex-kernel` 子进程让新 ELF 起来。kernel / `cli-node` / `kin-worker` 与 1.3.97 相同，**不需要 `wrap-cli/sync`**。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.97 — 2026-10-03

- 修复 Claude Code 2.1.283+ 的 auto mode 分类请求（输出 `<severity>N</severity>`，`stop_sequences: ["</severity>"]`）不被识别为官方流量、被按 `official_full` 改写的问题（#220）。改写后分类提示词被换成官方 CLI 提示词，原缓存标记失效，`max_tokens` 64 被 `min_max_tokens` 抬到 128，费用放大且部分结论被截断。现在官方身份和分类用途共用同一套识别：security monitor 前缀 + 规则段标记，判决格式（`<block>`、`<severity>`、`classify_result`）只决定透传方式，不再参与识别；transcript 拆成多条 user 消息也能识别。kernel 与 cli-node 对 XML 分类的一致性校验同样去掉 `<block>` 要求，只看 “无 `tool_choice` + 含 `<transcript>`”。重编 `bin/kin-kernel`、`share/wrap-cli/kin-kernel.bin` 和 UPX 压缩的 `share/wrap-cli/cli-node`。

已部署机升级：更新 Node 控制面（`src/`）、`bin/kin-kernel`、`share/wrap-cli/kin-kernel.bin`、`share/wrap-cli/cli-node`，重启一次 Node，**需要 `wrap-cli/sync`**。Node 与 kernel/CLI 必须一起更新：只换 Node 时 `<severity>` 分类会被旧 kernel 以 400 `invalid_request_context` 拒绝。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.96 — 2026-10-03

- 修复绑定本地出口（`px-local`）的槽生成授权链接时报「该槽未绑定健康的 SOCKS5」/「虚拟机未绑定 SOCKS5，请先分配代理再生成授权链接」。本地出口没有 SOCKS URL，控制面按约定传空串表示直连，但授权链接入口和 `kin-oauth-auth` 把空串当成未绑定。现在空串按宿主机默认路由直连：授权链接、粘贴授权码换票和 sessionKey 导入都可用于本地出口槽。未绑定出口（`null`）仍拒绝，远程 SOCKS5 行为不变。
- 修复 Cookie（sessionKey）换票（含 Setup Token 运行模式）必定失败，报 `CLAUDE_WEB is not defined`。自 2026-09-27 换票服务重构起，`kin-oauth-auth` 打包产物引用了 `claude.ai` 地址常量却没有定义它，请求 `/api/organizations` 前就抛出 ReferenceError。现已补上常量并重编 `bin/kin-oauth-auth`；sessionKey 导入恢复为先经槽位出口访问 `claude.ai/api/organizations`。授权链接粘贴 code 换票不受影响。
- 修复 Arch 槽（`kin-os-arch`，镜像里没有 `hostname` 命令）「采集特征」一直报 `guest_identity_invalid`，「全槽更新 → 重载并采集」把该槽报为失败。现在没有 `hostname` 时改用 `uname -n`（同一个内核 nodename），有 `hostname` 的镜像行为不变。（#212）
- 修复非 `vm-N` 命名的槽（如 `claude-ios-*`）自愈凭据后 `.credentials.json` 留成 `root:600`，容器用户读不到票据。`slotUidGidFromHomeDir` 原来只认 `vm-N`；现在按槽 ID 走与容器 `--user` 相同的映射（非数字 ID 共用序号 1）。凭据已有 `subscriptionType` 时也会重新校正属主。

已部署机升级：更新 Node 控制面（`src/`）和 `bin/kin-oauth-auth`，重启一次 Node。kernel / `cli-node` / `kin-worker` 与 1.3.95 相同，不需要 `wrap-cli/sync`；从 1.3.94 或更早升级时，仍要按 1.3.95 说明对挂载 `kin-worker` 的槽执行 `docker restart`（不要 `docker rm`）。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.95 — 2026-10-03

- 限额重置的 `reset-status` / `reset-redeem` 固定使用 `claude-cli/<version> (external, cli)`。遥测 UA `claude-code/` 会被上游标成 `ineligible_reason=surface`，查询次数为 0。普通 `/api/oauth/usage` 仍用遥测 UA。
- 面板按平台显示按钮：Claude 槽始终显示「限额查询 / 限额重置」，Codex 槽始终显示「券查询 / 重置券」，不再要求 `credential_mode=oauth`。带 `user:profile` 的转换后 Setup Token 可以查询兑换；官方一年期 token 和 API Key 点查询仍会 400。
- 官方 `claude setup-token`（一年期、仅 `user:inference`、无 refresh）落盘为 `official-setup-token`，面板显示「官方 Setup Token」，与 Cookie/授权链转换的完整 Setup Token 区分。旧文件按 source/flavor/无 refresh+仅 inference 识别。`office-setup-token` 视为同一类型。

已部署机升级：更新 Node 控制面（`src/`）、`web/dist`、`bin/kin-worker`，重启一次 Node，并对挂载 `kin-worker` 的槽执行 `docker restart`（不要 `docker rm`）。kernel / `cli-node` 未变，不需要 `wrap-cli/sync`。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.94 — 2026-10-03

- Claude 完整 OAuth 槽可以查询并兑换原生限额重置。面板在用量窗口和详情额度区沿用 GPT 重置券的「查询 / 使用」按钮，使用前二次确认。`POST /api/panel/vms/:id/claude-reset/query` 只读；`POST /api/panel/vms/:id/claude-reset/redeem` 必须带 `Idempotency-Key`，由服务端选择下一次可兑换的 grant。请求经槽内 worker 出站，响应和落盘都不含 grant / 组织 ID。未确认的兑换会按组织挡住后续兑换。Setup Token 和 API Key 不显示这组按钮。槽内 `kin-worker` 需要带 `reset-status` / `reset-redeem` 的新二进制，只更新 Node 时查询会返回 worker 不支持。
- 修复 Claude Code auto 权限分类请求经过 Node、kernel、native CLI 时被普通请求策略改写的问题。按原始分类约定识别用途并逐 job 传递，保留分类 system/cache、合法 thinking、采样、预算和 stop；支持关闭 thinking 的模型保留显式 disabled。已知必须 adaptive 的 XML 分类只增加一次 2048 token 余量并校验上限。不静默切换客户端指定模型，旧强制工具与模型能力冲突或旧运行时缺能力时明确报错。
- 分类链路保留真实上游错误、request-id/retry-after、JSON 的上游 id/stop_sequence 和正常 max_tokens 终结；零上游执行不消耗执行预算或惩罚账户。日志只保存有界分类摘要。更新 Rust kernel 两份副本及 UPX 压缩的 cli-node，新增跨层分类和旧 CLI 组合回归。
- 修复登录页的导入排序与 JSX 格式，使 web CI 的 Prettier 检查通过；重编控制台。

已部署机升级：更新 Node 控制面（`src/`）、`web/dist`、`bin/kin-worker`、`bin/kin-kernel`、`share/wrap-cli/kin-kernel.bin` 和 `share/wrap-cli/cli-node`，重启一次 Node。**需要 `wrap-cli/sync`** 将配套 kernel/CLI 同步进 Claude 槽；各槽还需更新并重载 kin-worker，才能使用原生限额重置。不要 `docker rm` 槽，不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.93 — 2026-10-03

- 槽运维终端启动时把 `CLAUDE_CONFIG_DIR` 指到 `$HOME/.claude`。令牌仍只放在该目录的 `credentials.json`；若缺少官方入口 `.credentials.json` 或家目录 `~/.claude.json`，会话里补上指向 `.claude` 内文件的链接。`claude` 仍启动该槽的 cli-node。
- 换票从授权响应原文提取 `subscriptionType`（`pro` / `max` / `team` / `enterprise`）并写入槽凭证 `claudeAiOauth`。原文没有套餐时用该 VM 已识别的 `account_tier`，仍没有则记 `pro`。重写凭证时保留已有值。
- 新版本启动时给旧凭证补上缺失的 `subscriptionType`（已识别套餐，否则 `pro`），已有值不改。
- 每个 Claude 槽只留内核的一个 `cli-node`。运维终端里的交互进程在会话还连着时保留；断开后若进程还在（cli-node 不响应 SIGHUP）则杀掉。

已部署机升级：更新 Node 控制面（`src/`）和 `share/wrap-cli/cli-node`，并把新 ELF 装进每个 Claude 槽的 `cli-home/.kin/cli-node` 后重启该槽的 cli-node。kernel 未变。不要 `docker rm` 槽。不要覆盖 `routing.json`、`vms/`、`data/`、`.env`。

## 1.3.92 — 2026-10-02

- SOCKS5 透明出口的 `dns_primary` 支持自定义 HTTPS DoH URL（域名、IPv4 / IPv6 literal、路径 / 查询参数及端口），仍使用同一字符串设置；设置页可选择 Cloudflare 域名或编辑自定义 URL。自定义上游优先，其后保留原有 fallback 顺序，`auto` 和已有选项行为不变。拒绝 userinfo、fragment、无效主机 / 端口及原始逗号，避免逗号分隔的上游配置被拆成多项。域名经 SOCKS5 代理解析，不新增 DNS bootstrap 或改写传输实现。
- 代理列表 / 配置读取接口仅向管理员返回 `dns_primary`，租户响应省略该字段，避免自定义 DoH URL 的路径 / 查询令牌泄露；其它配置字段及权限边界不变。
- DoH 仅跟随 HTTPS 重定向，拒绝降级到 HTTP，避免自定义解析服务通过 307 / 308 将 DNS 查询转发为明文；正常 TLS 证书 / 主机名校验保持开启。
- VM 详情「运维」tab 新增槽容器终端（Claude 槽；GPT 槽没有容器不显示）：点「打开终端」后经 Docker Engine exec 进入 `kin-xx`，以容器自身用户运行 bash，支持全屏程序与窗口缩放；本机与集群节点槽位走同一路径。鉴权沿用集群终端的 30s 一次性 ticket（`POST /api/panel/vms/:id/shell-ticket`），仅管理员可用，同时最多 8 个会话；断开后清理该会话在容器内的全部进程。终端空行输入 `/usage`（同「探测」，显示 5h / 7d / Fable / Sonnet 窗口）、`/wrap`（重装 wrap-cli 并重启 kernel）、`/reload`（重载 worker）、`/help`、`/clear` 即执行面板快捷指令，上方也有对应按钮；`/usr/bin/...` 之类非指令输入原样交给 shell，vim / less 内不拦截 `/`。反代需对 `/api/panel/vms/<id>/shell` 透传 Upgrade（`docs/DEPLOY.md` 已更新）。集群页终端改用同一组件，行为不变。

已部署机升级：更新 Node 控制面（`src/`）、`web/dist` 和 `bin/kin-egress`，重启一次 Node；依赖、`kin-kernel`、`cli-node` 未变，无需 `wrap-cli/sync`。nginx 把集群终端那条 Upgrade location 扩到 `^/api/panel/(cluster/nodes|vms)/[^/]+/shell$`。

## 1.3.91 — 2026-10-02

- 修复客户端取消后 native CLI 的共享 stdin 被 `await cancelJob` 堵住：取消异步处理，任务真正结束后才 ack，已结束 / 未知 job 的取消也可幂等确认；一个卡住的 slot 不再堵住其他 19 个。内核按 job 状态区分 CLI 已结束与仍占有任务，拒绝错配 / 重复 ack，避免释放正在运行的新 job。
- Node 每次 hop 生成独立 ID，经鉴权 cancel 路由显式取消；提前取消和 HTTP 提交中断均安全处理，完整 JSONL 写入后才执行取消，保留断开连接兜底。
- CLI 原始 HTTP / 网络错误直接保留 code、status、type、message、retry-after，流式与非流式一致；native 请求不再经过交互式错误渲染或隐藏重试 / 非流式 fallback，真实故障不再统一成 `incomplete_response`。新增网络、中断、空流、CLI 和 kernel 故障码；本地故障不罚账号。
- 有界恢复：先关闭未 ack 的 slot 并重发取消，探活共享 stdin，必要时仅重启 CLI（3 次 / 10 分钟，等待 10/30/60 秒）。CLI 恢复耗尽或 kernel 不可达，Node watchdog 才重启容器（3 次 / 小时，等待 1/5/15 分钟）；仍失败则停重启、排除 VM 并通知。请求失败 / slot 忙不再绕过 watchdog 自行重启，cc-node/crag 例外保留。
- 健康字段改为 `healthy` / `unhealthy_reason` / `recovering` / `closed_slots` / `cli_restarts`；旧 `wedged_slots` 移除。更新 `bin/kin-kernel`、`share/wrap-cli/kin-kernel.bin`、`share/wrap-cli/cli-node`；只换 Node 代码不能修复旧槽内进程。上线时需同步这两种新二进制，保留 VM、路由与数据。

## 1.3.90 — 2026-10-01

- 修复 #198：SOCKS5 地址是 IPv6 literal（如 `socks5h://[::1]:1080`）时，Codex OAuth 换票 / 刷新 / 目录、Claude 身份引导、OpenAI 额度、出口地理查询和 `kin-oauth-auth` 换票都在连代理之前报 `getaddrinfo ENOTFOUND [::1]`。根因是 socks-proxy-agent 10.1.0 把 URL 里带方括号的主机名原样拿去连接；Node 侧统一经 `src/lib/vm/proxy-agent.mjs` 建 agent，`kin-oauth-auth` 重新打包同一修复。IPv4 / hostname 代理行为不变。
- 修复 #196：本地出口（`px-local`）的 GPT 槽位，推理由宿主 Codex kernel 自己读 `HTTPS_PROXY` / `ALL_PROXY` 走部署代理，而目录同步、额度、token 刷新、OAuth 换票由 Node 直连，同一账号出现两个出口，直连不通时这些请求失败。现在由 Node 按 kernel 原有顺序（`HTTPS_PROXY` > `https_proxy` > `ALL_PROXY` > `all_proxy`，`HTTP_PROXY` 不用于 https）解析一次，写进 kernel 配置并要求必须走该代理；kernel 启动时去掉继承的代理变量，主机侧请求用同一个地址。HTTP(S) 代理新增 `https-proxy-agent` 支持；代理地址协议不认识时直接报错，不再静默直连。本地 Claude 槽位仍直连。`NO_PROXY` 不再影响本地 GPT 槽位的出口。
- 修复 #197：同一槽位 id 下有旧账号的计费行时（1.3.89 之前的 id 复用，或同一槽位重新登录别的账号），总览计费条不再把旧账号的费用显示成当前账号、也不再出现重复 chip；旧账号显示自己的邮箱，没有邮箱时显示「vm-xx 旧账号」，只有当前账号的 chip 链接到槽位。后端计费行的邮箱改为按账号匹配。

已部署机升级：更新 Node 控制面（`src/`、`package*.json`）、`web/dist` 和 `bin/kin-oauth-auth`，`npm ci --omit=dev`（新增 `https-proxy-agent`），重启一次 Node。已在运行的本地出口 GPT 槽位 Codex kernel 需重启该槽位才会改用显式代理配置。

## 1.3.89 — 2026-10-01

- 集群 VM 放置：存在集群节点时，管理员可把 Claude / Rust VM 创建到 SSH 加入的 VPS。节点槽位使用自包含镜像 `vm2api/kin-slot-<kernel>:<sha12>`，经 SSH streamlocal 管理容器并中继 kernel / worker socket；凭据以节点副本为准，导入推送、刷新拉回。SOCKS5 出口在节点上按槽位成对部署（`kin-02` / `kin-02-egress`，网络 `kin-02-net`），槽位删除或换出口时回收；节点槽位允许使用与内存上限等量的 swap。本机/节点差异收敛到 `slotHost(vm)` 契约；Codex、官方 CC 初始化、wrap 修复/提升、引擎与 auth_scheme 切换在节点上返回 `remote_unsupported`。面板：VM 标出所在服务器（本机 `local`），集群页显示各节点 Docker 运行/总数，节点 Docker 列表按槽位把出口排在一起。新增 `POST /api/panel/cluster/nodes/:id/{preflight,slot-image}`。
- 集群页终端：nginx 必须对 `/api/panel/cluster/nodes/<id>/shell` 透传 `Upgrade`（见 `docs/DEPLOY.md`「反代」）；`Connection ""` 会让终端一直连不上。
- 节点槽位隔离：`~/.claude` 改为独立挂载（宿主侧 `claude/`），控制面对槽位文件的读写不再跟随符号链接（写用 `O_EXCL` 临时文件 + 句柄授权 + rename，读用 `O_NOFOLLOW`），槽内进程无法借符号链接让控制面读取其他槽位凭据或写出槽位目录。已有节点槽位在下次启动 / 重载时自动重建并迁移凭据。
- 节点槽位镜像 tag 只取内容哈希，不再带版本号：只改版本号的发布不会让节点上已有镜像失效。镜像缺失时启动 / 重载会自动在节点上构建（同节点同内核单飞），不再直接报错要求手动准备。
- 导入凭据换票前，把 VM 记录上的出口同步为代理池当前绑定：换票已经用池里的 SOCKS5，记录没跟上时节点槽位会因为没有出口拒绝启动，表现为换票 502。
- 新建 VM 自动编号跳过已删除 VM 留下用量 / 账号历史的序号，新槽位不再显示旧账号和旧花费；创建弹窗名称留空时交给后端编号，不再在前端推算。
- 修复 #194：SOCKS5 IPv6 地址在导入、持久化加载、探测、URL 生成和 endpoint 比较中统一规范化；socket 使用裸 IPv6，URL / 地址展示使用 `[host]:port`，保留 IPv4、hostname 和凭证编码行为。
- 设置 → SOCKS5 新增「IPv6 代理出口」，默认关闭。开启后才能探测、绑定和使用 IPv6 literal 代理；关闭会停止对应运行出口，保留槽位、绑定和探测历史，不计作代理故障。代理池和槽位网络状态显示「IPv6 已关闭」，远端出口同步失败单独提示；槽位网桥仍为 IPv4，DNS / 路由策略不变。
- 单个槽位可覆盖全局配额（5h/7d 硬闸、最大会话、会话空闲、打满阻断、周仓拆分）。未改的项继续跟随设置 → 配额；槽位详情「运行」里查看和编辑，热更新，不进容器。GPT 槽位不使用这套配额。
- 节点 Docker 页会列出已登记但还没有容器的槽位（没有出口时不会创建容器），避免这台 VPS 看起来是空的。

已部署机升级：更新 Node 控制面（`src/`、`package*.json`）和 `web/dist`，`npm ci --omit=dev`（需要 `ssh2`、`ws`），重启一次 Node；按上条补 nginx 终端路径。二进制与 1.3.88 相同。节点槽位镜像 tag 只随 `/opt/kin` 内二进制内容变化；变了之后节点槽位下次启动会自动重建镜像。

## 1.3.88 — 2026-10-01

- 修复 #191 / #94：cli-hop 的 `stop_reason=max_tokens` 是正常截断，不再被槽内 CLI 转为 API 错误；保留内容、真实 usage 和 `message_delta` / `message_stop`，不触发自动重试。交互式 CLI 的输出上限恢复提示不变。移除 Node 的旧 `max_tokens<=64 → 1024` 规避分支；可配置的 `compatibility.min_max_tokens` 下限仍生效。
- 修复 #190：kin-egress 拒绝原目标等于当前连接本地监听地址的直连流量，避免本机 / 同内网 SOCKS 对私网 direct 时形成自转发环路。控制面的启动等待和健康探测改用 `ss` 检查 LISTEN 状态，不再连接透明转发端口。
- 更新预编译 `kin-egress` 和 `cli-node`；Rust kernel、web 控制台及其他二进制源码不变。本次仅包含上述两项修复及回归测试，不包含另一个任务的集群 / 槽位放置改动。

已部署机升级：更新 Node 控制面、宿主机 / 远端出口的 `kin-egress` 和槽内 `share/wrap-cli/cli-node`，重启相关进程。仅改 Node 或版本号不能修复旧二进制；Rust kernel 无需重编。

## 1.3.87 — 2026-09-30

- 恢复面板用户管理（撤回 `3420f8a`）。admin 在侧栏「用户」页（`#/users`）新建、编辑角色/启用/自建配额、删除用户；每行「改密码」弹窗带确认密码与 8–128 位校验。改他人密码立即踢掉该用户全部会话；改自己密码保留当前会话、踢掉其它设备。`GET/POST/PATCH/DELETE /api/panel/users` 仅 admin / master key。
- 改密后 SQLite `users` 为准，`VM2API_ADMIN_PASSWORD` 不再能登录同名账号。
- 集群页接入 VPS 改为 SSH：控制面主动拨出（本机在 NAT 后可用，远端在 NAT 后可经已接入节点跳转），首连核对并固定主机指纹。常驻连接带 keepalive 和指数退避重连；指纹不符或认证失败停住等人工重连。凭证按 `VM2API_DB_SECRET` 加密落库。
- 集群节点弹出式管理面板：xterm 终端（一次性票据 WebSocket）、远端 Docker（经 SSH 转发 docker.sock：信息、一键安装、建容器、启停重启、日志、删除）、连接详情。本机另开 unix socket 桥，`docker -H unix://<data>/cluster/<id>/docker.sock` 可直接用本机 docker CLI 管远端。去掉集群页示意行。
- 集群页本机面板新增「链路」：控制面运行形态（进程 / 容器 host|bridge）、监听地址、公网出口与是否在 NAT 后（由已连接节点观测，不依赖第三方 IP 服务）、面板端口是否公网可达、本机 Docker 与槽容器数、集群出站就绪数。`GET /api/panel/cluster/local`。
- 新依赖 `ssh2`、`ws`（Node）和 `@xterm/xterm`（web）；新迁移 `026_cluster_nodes`。

已部署机升级：更新 Node 控制面（`src/`、`package*.json`）和 `web/dist`，本机 Node 部署先 `npm ci --omit=dev`（新增 `ssh2`、`ws`；镜像构建已包含），重启一次 Node。

## 1.3.86 — 2026-09-30

- 控制台侧栏左上角品牌区重做：vm2api 标识 + 放大的版本徽标（链到对应 GitHub Release）+ GitHub 仓库链接；移除 `Anthropic` / `GPT` 平台标签。侧栏折叠为图标时只留标识。
- 登录后每天首次打开控制台，右下角弹出一次 GitHub Star 提示，10 秒后自动隐藏（悬停/聚焦时暂停，可手动关闭）。按本地日期记在 `localStorage` 的 `vm2api_star_hint_day`，当天不再出现。
- `web/dist` 随本版重编。
- 管理员（`role=admin`）不再受用户级并发上限（`users.concurrency`）约束；普通用户上限不变。
- GPT-6.1 Sol 按官方价计费。标准档每百万 token：输入 $2、缓存读 $0.10、缓存写 $2.50、输出 $10。输入超过 272K 时整单按 2 倍输入和缓存、1.5 倍输出；Flex 为该档一半，Fast 为两倍。
- Codex 额度查询的 `chatgpt-account-id` 优先用 access token 里的账号 ID。导入记录没有账号 ID 时也会带上。

已部署机升级：更新 Node 控制面（`src/`）和 `web/dist`，重启一次 Node。不改 kernel / cli-node，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.85 — 2026-09-30

- Claude Code 子 agent 不再排在主会话后面：带 `x-claude-code-agent-id` 的请求（Claude Code 2.1.139+，主线程不带）按子会话调度。会话 ID 由主会话 `session_id` + agent ID 派生（稳定 UUID），各 agent 各自一个 CLI 会话、各自串行，可用主会话所在 VM 的任意空闲执行位；会话窗口计在主会话头上，不新占 `max_sessions`。嵌套 agent（带 `x-claude-code-parent-agent-id`）同样挂在主会话下。主会话自己的多轮仍按 v1.3.7 规则串行。

已部署机升级：只更新 Node 控制面（`src/`）并重启一次 Node。不改 kernel / cli-node，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.84 — 2026-09-29

- 控制台创建槽位恢复「平台」选项：Claude（anthropic，默认）/ GPT（openai）。虚拟机页和导入向导共用同一弹窗，两处都能直接建 GPT 空槽，账号稍后用 OAuth 或 auth.json 导入。此前 `2288ab3` 把创建请求写死为 `platform: 'anthropic'`，控制台无法新建 GPT 槽。后端 `/api/panel/vms/create` 本就按请求体 `platform` / `family` 盖章，未改。
- `web/dist` 随本版重编。

已部署机升级：只需更新 `web/dist` 静态文件，不必重启 Node。不改 kernel / cli-node，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.83 — 2026-09-29

- cli-hop 缓存：Node 清洗后写最后消息及 `messages.length>=4` 时倒数第二 user 断点，TTL 用入站会话已 pin 值。kernel 不再重打 last。native CLI 保留消息标记，自产 system/tools 沿用同一请求 TTL，总数 <= 4，thinking 不打点。独立 CLI 非 native 行为未扩大。
- 调试日志增加有界 `cache_continuity`：入站/出站历史首差类型（图片/文本/结构）、断点与 TTL，层级标为 Node 对象，不把 Node 出站当成最终 wire，不保存完整提示词和图片。
- C1 客户端图片预算：运行中的 OMP 是 18.4.2 二进制（`/home/mci777/.bun/bin/omp`），可读源码只有 `/mnt/x/oh-my-pi` v16.4.3 与全局 `@oh-my-pi/pi-coding-agent@17.4.0`。18.4.2 二进制仍按 provider 名查表（unknown 地板 5），没有 `compat.imageBudget` 入口。未改旧 node_modules、未重命名 provider、未把未知代理默认成 Anthropic。精确阻塞见 issues CSV。
- 原事故 SQLite replay 因 200k/24 条截断跳过，不用客户端重建冒充。线上 usage 与 f123 差异闭环前不宣称缓存已治愈。
- 发布基于 main v1.3.82，合入缓存连续性 PR #176；该 PR 原预留 1.3.81，因 1.3.82 已先发布顺延为 1.3.83。本版不改 kernel / cli-node 字节。

本机改动未部署。覆盖控制面并重编 kernel / cli-node 才生效；不要 `wrap-cli/sync` 除非二进制字节变化。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.82 — 2026-09-29

- cli-hop 恢复调用方 system：kin 分支只保留 billing、可选身份句、Timezone 和 Node/caller 原文，不再追加槽内 cwd、Platform、Notes 或默认 agent。真实 Claude Code 子代理的 agent prompt / Notes 不再误删，首尾空白保留。
- 常驻约束默认不启用：`agent_standing_presets` 缺 map/key 为关闭，显式 true 仍开启；三种预设和约束文本不改。控制台预览与开关保存使用相同默认值，usage 不再扣除未注入的约束。
- cli-node 按 Linux x64 baseline 重编并 UPX 压缩。补齐 native 快捷入口配置初始化与版本常量导入；否则重新编译的 native job 会在启动或首次查询时失败。
- 发布基于 main v1.3.80；不合入独立的缓存连续性 PR #176（该 PR 预留 1.3.81）。

部署需替换槽内 cli-node 并重启对应 kernel/CLI，配置热读不能加载新 ELF。保留旧文件回滚，不删除槽容器，不覆盖 live routing.json。system 文本变化后首次前缀冷写；不保证 cache_read 数值必然上升，0注入、约束关闭、无 agent 的真实模型输出单独验证。

## 1.3.80 — 2026-09-29

- 虚拟机页：每行和每张卡片右侧加「⋯」扩展菜单——测试链接、查看统计、重新授权、刷新令牌、恢复状态，重置槽位和删除排在分隔线后。点击一台 VM 不再跳到 `/vm/:id`，改为弹出详情卡；卡内保留「完整页面」入口，详情页不变。
- 虚拟机列表更紧凑：类型列显示调用形式 `Console` / `OAuth` / `API`（Claude 槽刷新走 OAuth 接口、推理走 `Authorization: Bearer` 调 Console，所以完整 OAuth 与 Setup Token 都归 Console；只有 `x-api-key` 是 API；GPT 槽是 OAuth），Console 用 Anthropic 陶土橙、OAuth 蓝、API 白。`pro` / `max` 挪到账号列，优先级写成「优先级-N」，今日与 7D 请求合成一列。列头可拖动排序，顺序存浏览器，Alt+←/→ 可用键盘移动，右上角一键恢复默认。
- 用量窗口在列表、网格卡片、详情卡、统计弹窗共用一套：5h / 7d / Fable 三行，条、百分比、窗口费用、重置倒计时对齐。GPT 槽的「查询额度 / 重置券」放在窗口下方。
- 成本列的累计改取 `/usage` 账号行。`/api/panel/vms` 本来就不带费用字段，此前读 `vm.total_cost` 恒为 0。
- 统计弹窗改成可视化：指标卡、今日 / 最高日信息卡、费用与请求双轴趋势、模型分布环形图、入站端点分布。后端 `GET /api/panel/vms/:id` 的 `billing.usage_stats` 带出近 30 个上海自然日的按日用量、模型排名和入站路径排名，日界与 `billing.today` 一致；老前端忽略这个字段。
- 详情卡和四个弹窗改用原生滚动：Radix `ScrollArea` 在弹窗里不出滚动条，长内容下半部分看不到。
- Sonnet 5.5 在 Node 出站清洗中沿用 Opus 5.5 的兼容策略：强制 `tool_choice` 转为 `auto`，指定客户端工具加 `strict: true`。不注入提示词，不保证一定调用该工具；Sonnet 5 保持原强制调用语义。
- Messages / Chat / Responses 保留 strict 工具标记与结构化输出；`output_config.effort` 不再挡住 `response_format` / `text.format` 的 schema 转换，cli-hop 补齐嵌套对象的 `additionalProperties`。Responses 补传工具选择。

已部署机升级：只覆盖控制面并重启 Node 一次；`web/dist` 是静态文件，单独更新不必重启，但 `billing.usage_stats` 需要新的 Node 才有。不改 kernel / cli-node，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.79 — 2026-09-29

- 槽位 `settings.env` 不再把 `CLAUDE_CODE_USE_BEDROCK` 和 `CLAUDE_CODE_USE_VERTEX` 写成 `1`。官方 CLI 会把 `1` 当成启用 Amazon Bedrock / Vertex，推理去连 `169.254.169.254` 拿 AWS 凭证，不再请求 Anthropic。这两个变量现在固定为 `0`，调用方传入的 `1` 不会生效。

已部署机升级：覆盖控制面并重启 Node 一次。已有槽的 `settings.json` 要等下一次种子重写（保存种子策略或官方初始化）才会变成 `0`。kernel / cli-node 未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.78 — 2026-09-29

- Claude Code 出站身份对齐 2.1.284。默认 Sonnet 为 `claude-sonnet-5-5`：`max_tokens` 128000/128000，默认 effort `medium`，知识截止 June 2026。Sonnet 5 仍保留，缺省输出 64000。
- 计费头在 first-party 且 prompt/turn 索引合法时，于 `cc_turn_origin` 后追加 `cc_prompt_index` 与 `cc_turn_index`。`cch` 种子和公式不变。
- 槽位种子默认写入 `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1`。cli-node 在该开关打开时，用 body 里的 `cc_prompt_id` 发送 `x-claude-code-prompt-id`。
- 换票二进制 `kin-oauth-auth` 按 2.1.284 重编并 UPX 压缩到约 14MB。Node、worker 回退和二进制的 UA 都是 `claude-cli/2.1.284`。

已部署机升级：覆盖控制面并重启 Node 一次，使新的 `bin/kin-oauth-auth` 生效。仓内 kernel / cli-node ELF 这次没有重编，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.77 — 2026-09-29

- 双号池空闲位优先：粘性 / family / 设备只是偏好。绑定槽忙时这一轮借同平台空闲合格槽，绑定不动；预约竞争失败不再停下等原槽，前 4 个候选失败后第 5 个仍可达。
- 重试预算：同一请求在同一 VM 最多 3 次实际执行（含传输层隐藏重试），空跳先换空闲 VM；不再累计逻辑 slot 坏位、不再因计数把 VM 标过载或重启 CLI。`max_total_attempts` / `max_account_switches` 用完后只尝试未试过的 VM，直到总 deadline。
- 占位闭环：预约被额度 / 熔断 / Fable 拒绝时按逆序归还本次拿到的执行位、额度计数与会话窗口；`release()` 幂等。活跃请求的会话窗口不被空闲过期清掉，空闲从最后一次释放起算。迁移不回收其他在飞请求的执行位；迟到的完成不会把已迁走 / 已释放的绑定写回。
- 显式子请求（有 `parent_session_id` / `root_session_id` 且父会话本地已绑定）计入父会话窗口，不新占 `max_sessions`，仍各占执行位；借到别的 VM 的一轮不在那里新开长期窗口。
- OpenAI：并发 / RPM 同步检查并占位，kernel 初始化期间不再超卖；候选每跳重新读取、不再截断前 4 个；会话窗口按 `max_sessions` 计，不再拿 `session_slots` 顶替；绑定槽忙不解绑；`previous_response_id` 续接只在原账号，原账号不可用返回 `409 response_not_portable`。
- #163：裸 429 不再按模型名定范围，改为当前执行单元短冷却并触发一次 `/usage`（与定时探测同一单飞、有界队列、超时与退避，失败不写 0%）；点名模型的才按模型冷却，每分钟限流按 RPM。正在服务或持有会话的账号，最新真实样本超过 `usage_probe.stale_sec` 即重新探测，不再以 reset 未到当作新鲜。额度 / 凭证硬排除时，该账号所有绑定会话连同会话窗口一起迁走。
- 错误与日志：真实容量耗尽返回 `429 pool_overloaded`（号池负载过高，稍后再试），仅在已知恢复时刻带 `Retry-After`；没有合格账号返回 `503 pool_unavailable`；执行过的失败保留上游本义与最后执行的 VM / 账号 / 尝试数，零执行记 0。日志里没分到执行位显示「未分配执行位」，不再显示「未绑定账号」。

已部署机升级：覆盖控制面与前端并重启 Node 一次。kernel / cli-node 未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.76 — 2026-09-28

- 空跳或客户端取消：坏掉的 native slot 直接跳过，同一会话改用下一个，直到 20 个用满。不在这次错误上重启 CLI。VM 还有坏 slot 且没有在飞请求时，闲时重启 CLI。20 个 slot 都坏了，把 VM 标成过载并重启 CLI。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.75 — 2026-09-28

- 代理池页重做：左侧「席位」总览（每条代理一列、每格一个绑定位，按健康着色，悬停联动右侧列表、点击定位）+ 待接代理槽位拖拽绑定；「添加代理」粘贴导入带结果回执（重复 / 无法解析分列，账密不回显）与本地出口；「管理」收纳全部测通 / 测地理、每条绑定上限、探测间隔、出口 DNS、跟随代理时区。
- 右侧代理列表改为行卡片：大号 `已绑/上限` 计数 + 席位格、延迟信号格、出口地理、可搜索的绑定选择器（无代理槽位优先，已绑槽位标注来源并换绑），搜索、席位筛选与排序。

已部署机升级：只覆盖前端（`web/dist`）。控制面、kernel 与 cli-node 未变，不必重启 Node，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.74 — 2026-09-28

- agent prompt 常驻约束改为全局一份（`compatibility.agent_standing`），作为 agent 块第一段：官方 / 0注入 在 `caller_agent` 之前，官方完整在官方 agent 全文之前。
- 按档开关（默认全开）：`agent_standing_presets` 是否加约束，`agent_standing_hide_presets` 约束是否从客户端 usage 扣除（独立于整档遮罩），`persona_env_presets` 是否写槽位 `# Environment` 时区。
- 新增整档 usage 遮罩 `persona_hide_presets`：按档控制注入块（billing / identity / agent / Environment）是否计入客户端 usage，缺省跟模板 `hide`（0注入 开，其余关）。槽位单独指定人设与 cli-hop 0注入 都按该档生效。
- 官方提示词、0注入 新增 Environment 块（只含槽位时区，排在 agent 块之后，不挂 cache）；自定义档空模板回落官方，同样带上。
- system提示词页重做：顶部四档卡片，左侧「注入」「usage 遮罩」两组开关 + 常驻约束 + 可折叠模板，右侧固定预览最终 system prompt（不含 billing，真实常量，按槽位时区渲染）。

已部署机升级：覆盖控制面与前端并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。官方提示词档默认多出常驻约束与 Environment，约束默认从 usage 扣除；不要可在 system提示词页按档关掉。live 已自定义的 0注入 模板不会自动多出 Environment 块，需在该档「恢复预设」。

## 1.3.73 — 2026-09-28

- 人设从设置 → 协议迁到独立页 `system提示词`
- 配置弹窗改为块编辑 + 出站预览，去掉长说明
- 0 注入默认把常驻约束写在 `caller_agent` 最前，可编辑；模板去掉 note 字段

已部署机升级：覆盖控制面与前端并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`（未改过的 0 注入会跟新内置常驻约束）。

## 1.3.72 — 2026-09-28

- 预热拦截规则：haiku `max_tokens=1` 探测需 `claude-cli` UA；messages/system 必须是 `{type,text}` 数组，含字符串 content 的请求不拦截；命中后直接返回模拟响应，支持流式和非流式。
- 额外一条保护：带 tools 的请求一律不拦截，避免长对话里提到 `Warmup` 或标题生成句被误回 "New Conversation"。

已部署机升级：覆盖控制面并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.71 — 2026-09-28

- 修复预热拦截误伤正常对话：旧逻辑扫描整段历史，长会话里只要出现过 `Warmup` 或标题生成句就被回 "New Conversation"。现在只拦截无 tools、至多两条消息的旁路请求，且只看最新一条 user。
- 预热拦截与健康缓存改为默认开启（设置 → 探测可关）。

已部署机升级：覆盖控制面并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。live `routing.json` 里已显式写成关的开关保持关，需要在面板打开。

## 1.3.70 — 2026-09-28

- 探测/测试请求不再占主会话席位：单条短 user、无 tools 的一次性请求（如账号连通性测试、渠道测试、验证脚本）跳过 session seat，只占并发。粘性身份不变。
- 新增「拦截预热请求」全局开关（设置 → 探测，默认关）：仅 Claude 模型 `/v1/messages`，Claude Code 的 Warmup、标题生成、SUGGESTION MODE、haiku `max_tokens=1` 连通性检查在选号前直接返回模拟响应。流式 haiku 探测与非流式一致返回 `#` / `max_tokens`。
- 新增 `max_tokens` 下限（默认开，128，可关、可改）：所有 Claude 出站路径（含 chat/responses 转换）生效；开启 thinking 时保证 `max_tokens` 大于 `budget_tokens`。cli-hop 原有 ≤64→1024 保留。
- 健康缓存识别不带 `max_tokens` 的 Chat / Responses 测试和账号连通性测试载荷；Claude 与 GPT 分开快照（GPT 探测模型留空则不缓存 GPT）；Chat 流式末块带 usage 与 `[DONE]`，Responses 流式补 `response.created` / `response.completed`。
- 新增 `GET/HEAD /healthz`（无鉴权，`{"status":"ok"}`）。
- 设置「探测」页改为结构化开关与快照状态。

已部署机升级：覆盖控制面与前端并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`（下限缺省即开启 128；预热拦截与健康缓存需在面板打开）。

## 1.3.69 — 2026-09-28

- 修复调度座位泄漏：family 锁定在另一台 VM 时，已占用的并发/session seat/配额不释放，直到重启 Node。用 `x-kin-vm` 指定非 family 所在 VM 的请求每次泄漏 2 个座位，把该 VM 占满后主会话持续 `all_accounts_busy`（45s 后 503）。现在重选前先归还座位；显式指定 VM 优先于 family 绑定。

已部署机升级：覆盖控制面并重启 Node 一次（同时清掉已泄漏的座位）。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.68 — 2026-09-28

- GPT 槽按 VM `allowed_models` 过滤；OpenAI 号池增加 RPM 窗口与等待队列（满员排队，默认 100）。
- Codex 官方客户端识别补 `codex_cli_rs` / `originator`。
- worker OAuth UA 与 telemetry CLI 版本对齐 2.1.281。

已部署机升级：覆盖控制面与前端并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.67 — 2026-09-28

- 发布出站 session 重建到已部署机。线上已有 1.3.66 控制面（非本提交），本次用独立版本号覆盖。

已部署机升级：覆盖控制面与前端并重启 Node 一次。`cli-node` 已单独同步，不必 `wrap-cli/sync`。不要 `docker rm` 槽。不要覆盖 live `routing.json`。

## 1.3.66 — 2026-09-28

- 出站 session 默认重建：入站 session 只作调度身份，不再透传到上游。同一 VM 保持重建值，切换 VM（含切回）换代。
- `X-Claude-Code-Session-Id` 与 `metadata.user_id.session_id` 使用同一重建值。官方 Claude Code 2.1.281 出站头对齐。
- 设置页「出站 session」可切回透传。Codex hop 的 `session-id` / `prompt_cache_key` 同样重建。

已部署机升级：覆盖控制面与前端并重启 Node 一次。Claude wrap 槽的 `cli-node` 需单独同步到带 hop session 的版本。不要 `docker rm` 槽。

## 1.3.65 — 2026-09-27

- 修复官方 Claude Code 客户端工具 `WebSearch` 被改写成服务端 `web_search`：ToolSearch 加载 `WebSearch` 后必定 502 `incomplete_response`（#134）。现在带 `input_schema` 的 `WebSearch` 原样转发，模型调用的是客户端 `WebSearch`；请求里已有它时不再额外注入服务端搜索。
- 自定义工具保留 `defer_loading: true`，Claude Code 延迟加载的工具不再每次全量发送。
- 提示词触发注入的服务端搜索与 Claude Code 自身定义对齐：`web_search_20250305` / `web_search` / `max_uses: 8`。调用方自带的 `web_search` 保留原参数。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.64 — 2026-09-27

- 更新 OAuth 换票：完整 scope、Setup Token 运行模式、二进制换票服务与 VM SOCKS5 出口。
- 更新 usage 用量获取：完整 OAuth 正常采集 5h / 7d 官方用量。
- 更新套餐获取：按官方 usage / Fable 结果判定 Pro / Max。

## 1.3.63 — 2026-09-27

- 修复 GPT 槽 5h / 7d 额度在 Web 上显示为 0%、无重置时间：落盘的 usage 视图读回时被当成原始 extra 二次解析而全部清空；现从 `codex.extra` 重建，并兼容已存视图。
- GPT 槽额度查询时持久化上游 `plan_type`，Web 套餐标识按 codex-proxy-rs 映射显示（如 team → Business）；内部 tier key 仍为 `codex`。

已部署机升级：覆盖控制面与前端并重启 Node；额度数值立即恢复，套餐标识需点一次「查询」后出现。

## 1.3.62 — 2026-09-26

- 修复带 `type: setup-token` 标签但实际包含 `user:profile` / `user:sessions:claude_code` 的完整 OAuth 导入被错误降级为 inference-only。现在以实际 scope 集合为准，保留 profile 权限并允许官方 `/profile` / `/usage`。

## 1.3.61 — 2026-09-26

- 修复 native CLI 被 OOM 杀死或管道关闭后，Rust 内核仍宣告槽可用并持续返回 `native stdin: Broken pipe`：退出统一清理在途任务与调度状态，健康清零后由 watchdog 恢复，不重放推理。
- 原生槽默认内存由 `500m` 调整为 `1g`，保留 `KIN_VM_MEMORY` 显式覆盖；已有容器需单独调整限制。
- 完整成功的官方 usage 按 Fable 7d 判 Max，否则默认 Pro；修复额度探测旧参数、失败结果传递、旧 Max 窗口覆盖新 Pro，以及未确认套餐显示。
- 修复 OAuth / Setup Token 授权码导入的 `Assignment to constant variable`，并让 revoke / 无效凭证自动关闭调度、在 Web 显示准确状态。
- 修复 Web 手动调度开关刷新后回弹；新增相关 Node/Web/Rust 回归覆盖。

已部署机升级：覆盖控制面、前端与 kernel 并重启 Node 一次；同步 Claude 槽内 kernel，不 `docker rm` 槽。

## 1.3.60 — 2026-09-26

- 槽不存在时，kernel 健康检查不再对 `null` 读 `codex_kernel`。`isCodexVm(null)` 按 Claude 处理，面板不再抛 TypeError。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.59 — 2026-09-26

- 换票回填 `email` / `account_uuid` / `org_uuid`：先展平 helper/token 里的 `oauth_account`，缺了再经槽 SOCKS5 打 bootstrap。不跑官方初装，不 PATCH Grove。
- Setup Token 与完整 OAuth 一样可以 hop 官方 `/api/oauth/usage`。面板额度仍只读 Extra；官方结果只用来校准 Extra。从未采样的槽 hop 一次。
- 计费 5h/7d 按该账号 Extra `reset` 切窗；没有 reset 时才退回墙钟回看。舰队 5h/7d 是各账号 Extra 窗之和。
- GPT/Codex 缓存命中按 `cache_read / input`（input 已含 cached）。Claude 仍是 `read / (input + read + write)`。

已部署机升级：只覆盖控制面和前端并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.58 — 2026-09-26

- 默认地址不再指向 `ccmax20.cc`，改用本项目后端。通知里的控制台链接默认留空，留空时用后端自己的 `base_url`；手动填的地址仍然优先。
- 控制台前端没保存 API Base 时连当前页面所在的后端。部署在 vercel、netlify、github.io、grok.me 上的前端不再自动连 `ccmax20.cc`，需要在登录页填后端地址。`ccmax20.cc` 不再算同源面板。
- `docs/API.md` 示例改用 `http://127.0.0.1:8787`。

已部署机升级：只覆盖控制面和前端并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。线上 routing.json 里已存的 `console_url` 不会被改写，要改用后端地址就在通知设置里清空。

## 1.3.57 — 2026-09-26

- cli-hop 的组织访问权限拒绝不再被改写成空响应：SSE 与非流式 provider error 均恢复为 403，保留原始错误并进入现有 permission-denied 冷却/换号策略。此修复不改变 session 识别或探测占席规则。
- Claude 选槽按入站 `metadata.user_id` 识别身份，读取发生在出站清洗之前，没有 metadata 时退到显式 `device_id`。session、family 和设备亲和的 key 都不再带 API key：同一 session 换 API key 仍命中原绑定；共用一个 API key 的不同设备互相隔离。同设备的新 session 优先放到该设备所在 VM，每个 session 各占一个槽；满了就溢出到别的 VM，已有绑定不动。短 Haiku routing probe 留在设备所在 VM，但不占 session 槽。
- 旧的按 API key 隔离的 sticky 行不做批量删除：请求命中时复制一份到新 key，旧行原样保留。没有可信 session_id 的请求继续用旧规则。出站身份替换和协议转换没有改。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。旧 sticky 行保留，回滚代码后仍可读。

## 1.3.56 — 2026-09-26

- 账号探测会用 Fable 消息确认套餐：当前模型 `claude-fable-5-1` 能通就是 Max，两个 Fable 模型都 403 才是 Pro。429 和传输失败不改等级。
- Setup Token 没有官方 `/usage`，探测不再只读响应头然后把号留在 Pro。探测成功后控制台标成 Max。
- 还没有套餐证据的 Claude 槽不再一律显示 Pro。

已部署机升级：只覆盖控制面和前端并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.55 — 2026-09-26

- 取消请求按客户端生命周期结束处理：不计错误、不解绑长期 session；Node 等待读完 `kin_job_done` / trailers，避免正常 `message_stop` 被误判为客户端断开。
- Claude family 透传 parent/root/device；主 session 与 Sonnet/Haiku 子 session 固定同一 VM，各占独立 session 槽位。family 满载不跨 VM，generation 恢复整族迁移。
- 账号池空跳、family 调度和取消隔离补齐测试。升级会同步控制面与二进制；不要 `docker rm` 槽。

发布资产包含更新后的 `kin-kernel`、`kin-codex-kernel`、`kin-cookie-auth`、`kin-egress`、`kin-worker`、`cli-node`、`cc-node` 和 crag kernel。

## 1.3.54 — 2026-09-25

- 流里出现 `message_stop` 就结束这一跳，即使没有可见正文。没有 `message_stop` 的空跳先在同号重试，然后暂停该号约 60 秒并换下一个号。
- 发出去之前，只剩无签名 thinking 的空 assistant 轮会被删掉，相邻用户消息合并。
- OpenAI Responses 的 `tool_choice.name` 放到顶层。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.53 — 2026-09-25

- 没有可见输出的跳不再回收内核。以前这会被当成槽泄漏，`SIGKILL` 监督进程里的 CLI 并重启内核，同槽重试打在刚被拉起的进程上。
- 传输失败和连接错误仍会回收。crag / cc-node 还活着时，看门狗不再重启该槽。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.52 — 2026-09-25

- 空跳或只有 thinking、没有 `stop_reason` 的请求，同号重试一次后返回 502 `incomplete_response`。这一次请求不再停调、不换号。同一个号在另一次请求里再次空跳，才暂停该号 60 秒。（#131）
- 入站体上限默认 128MB。超限在选号前返回 413 `body_too_large`。（#131）
- Codex 模型同步带上 `gpt-6-sol` 和 `gpt-6-luna`。（#131）
- Haiku 的 cli-hop 在 thinking 关闭时丢掉 `context_management`，避免旁路请求把槽打成 502 后拖垮号池。（#121）
- 「不要透露隐藏推理」这类否定句不再被蒸馏守卫拦成 403。（#129）

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.51 — 2026-09-25

- crag 不再把写死的 “persistent Crag request slot” 当作 agent 提示词。系统内容改跟槽位人设：0 注入、官方提示词、完整官方提示词。
- 本版 `kin-kernel-crag` 换成去掉该提示词的内核。`cli-node` 和 `cc-node` 未变。

已部署机升级：只换 crag kernel。内核页拉取 GitHub 后，按 crag + cc-node 重装。不要 `docker rm` 槽。

## 1.3.50 — 2026-09-25

- 内核页三种搭配：默认 `cli-node + kernel`；`cc-node + kernel` 用同一份 wrap kernel；`crag + cc-node` 用 crag kernel，`claude_bin` 指向仓内 `cc-node`。
- GitHub 拉取必须同时下载 `kin-kernel`、`cli-node`、`cc-node`、`kin-kernel-crag`。本版 Release 带上 `cc-node`（Claude Code 2.1.281，UPX）和更新后的 crag kernel。
- 计费回填不再把故意未标价的行按标准价重算，面板显示计费档。（#125）
- 面板显示 Claude 槽位熔断，并可以手动复位。扫描候选槽不再吃掉半开探测。（#126）
- Codex 对话的工具调用继续走 Responses 清洗。Codex 故障切换仍只用自己的错误集。

已部署机升级：`cc-node` 是新二进制，crag kernel 也换了。镜像安装拉新镜像并重启控制面。源码安装覆盖控制面、`share/wrap-cli/cli-node`、`share/wrap-cli/cc-node` 和 `share/crag/kin-kernel`，重启 Node 一次，然后到内核页重装。不要 `docker rm` 槽。

## 1.3.49 — 2026-09-24

- `share/wrap-cli/cli-node` 改为 Bun `bun-linux-x64-baseline` 重编（同 patch、同 Bun 1.3.14，UPX 5.0.1）。不支持 AVX2 / BMI2 的 CPU 不再在槽内 SIGILL，也不再只报 `wrap cli-hop 未就绪`。（#122）
- 控制面容器启动时，镜像内 `cli-node` 与 `share/wrap-cli/cli-node` 不同就覆盖，并在 `KIN_AUTO_SYNC_WRAP=1` 时同步到各槽。
- 没有可见输出的跳不再改写成 502。按空跳留在原 VM 重试，不再记成过载，也不再写 `overload_until`。（#123）
- Codex 的 200 流只要带了 token 就写入用量、`service_tier` 和费用，不再记成 `codex_upstream`。日志和 VM 计量条因此能显示实际计费。（#123）
- 自定义槽位 id 在虚拟机列表和日志里显示真实名字，不再显示「未绑定账号」。（#123）

已部署机升级：`cli-node` 二进制变了。镜像安装拉新镜像并重启控制面，启动脚本会覆盖 `cli-node`，`KIN_AUTO_SYNC_WRAP=1` 时自动 `wrap-cli/sync`。源码安装覆盖控制面和 `share/wrap-cli/cli-node`，重启 Node 一次，然后 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.48 — 2026-09-24

- 账号被额度硬闸踢出后，会话的全部粘滞别名一起解开，并让出该账号的会话窗座位，下一轮可以绑到别的 VM。
- 选号失败不再被上一跳未完成的 assistant 改写成 502 `incomplete_response`。空池对客户端仍是 503 `overloaded_error`。空池日志不再打印 `soonest=0s`。
- Haiku 子代理认母会话改为入站 `metadata.user_id.device_id`。同一 API key 上另一台设备的最近会话不再被占用。同一 `device_id` 两分钟内的母会话是这条主体 session；没有母会话时，该 `device_id` 的这批请求仍只占一个位。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.47 — 2026-09-24

- Haiku 子代理（技能路由短请求）不再各自占一个 session。同一 API key 两分钟内有母会话时，跟母会话的 VM 和同一个 session 位；没有母会话时，同一 `device_id` 的这批请求只占一个位。

已部署机升级：只覆盖控制面并重启 Node 一次。二进制未变，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.46 — 2026-09-24

- 手动设置的账号并发和 RPM 不再被启动时的套餐同步或全局默认值覆盖；继承默认值的账号照常更新，值未变化时不再重写 VM 文件。（#105）
- 虚拟机详情显示实际的遥测状态和进程拓扑：区分未启用、运行中、已开启但进程未运行、状态未知；支持自定义容器名的槽位。（#106）
- 「探测」读取请求响应头缓存时会保存检查记录，刷新详情后不再显示“未探测”；没有响应头样本时明确提示不可用。官方 `/usage` 探测与计费入库流程不变。（#107）

已部署机升级：覆盖控制面和前端，重启 Node 一次。不涉及 kernel / worker / egress 二进制，不要 `docker rm` 槽。

## 1.3.45 — 2026-09-24

- 透明出口 DNS 自动 fallback：kin-egress 按 CF DoH → Google DoH → 8.8.8.8:53 → 1.1.1.1:53 依次尝试（单个 4s），记住上次成功的上游。出口连不上 1.1.1.1:443 时槽位不再整体解析失败。
- 代理页新增「出口 DNS」下拉：选择优先使用的 DNS，其余自动排在后面兜底；保存后重载已绑定出口，不重建槽。

已部署机升级：覆盖控制面、前端和 `bin/kin-egress`，重启 Node 一次。已运行的 kin-egress 需在面板切换一次出口 DNS 或重启出口后才用上新二进制。不要 `docker rm` 槽。

## 1.3.44 — 2026-09-24

- 测试对话、设置 → 协议、虚拟机详情、内核页文案区分运输（Rust cli-hop）和数据面（wrap `cli-node` / crag 官方 Claude）。
- 测试日志不再把 rust cli-hop 一律写成 wrap。

已部署机升级：覆盖控制面和前端并重启 Node 一次。不改槽 ELF。不要 `docker rm` 槽。

## 1.3.43 — 2026-09-24

- 内核页两个对等卡片：wrap（`cli-node`）和 crag（官方 Claude Code）。点卡片确认后切换，槽表显示每槽内核。Codex 不动。
- crag wrapper 在槽内有 `glibc239` 时用它加载 ELF（debian-12 没有 GLIBC 2.39）。
- 部署 overlay 现在会铺 `share/crag/kin-kernel`。

已部署机升级：覆盖控制面和前端并重启 Node 一次。内核页可在 wrap / crag 之间切换。不要 `docker rm` 槽。

## 1.3.42 — 2026-09-24

- 内核页可切换数据面：wrap（`cli-node` 一进程 20 native 槽）或 crag（官方 Claude Code，一槽一 `claude -p`，懒启动）。
- `POST /api/panel/dataplane` 写 `routing.inference.dataplane`、铺对应 ELF、`writeKernelConfig`、重启槽内核。不改凭证，不删容器。
- GitHub 拉取现在会顺带下载 Release 附件 `kin-kernel-crag`（没有就跳过）。仓内路径 `share/crag/kin-kernel`。
- 切 crag 要求槽内已有官方 `/home/kincli/.local/bin/claude`。

已部署机升级：覆盖控制面和前端并重启 Node 一次。要用 crag：内核页切数据面，或 `wrap-cli/sync` 后重启槽 dataplane。不要 `docker rm` 槽。

## 1.3.41 — 2026-09-24

- 槽内核加 job 看门狗。CLI 超过 `KIN_JOB_IDLE_SECS`（默认 180 秒）没有任何输出帧，就给客户端回 `job idle timeout` 并发 `kin_cancel`，slot 在 CLI 回 ack 后释放。以前这种静默 job 会永久占住 slot，20 个占满后整个槽一直 `slot_busy`。
- `kin_cancel` 超过 `KIN_CANCEL_ACK_SECS`（默认 30 秒）仍无 ack，该 slot 标为不可用并计入 `/internal/health` 的 `wedged_slots`。迟到的 ack 会让它恢复。
- 客户端在 CLI 静默期间断开，现在立即取消 job，不再等下一帧。
- 控制面：`ready_slots=0` 且 `wedged_slots>0` 视为内核坏了，不再当“忙”一直等，按原有路径重启槽内核。
- 文档：`502 incomplete_response` 的含义、常见原因和自查命令写进 [docs/API.md](docs/API.md)。同一个槽全部失败、每次约 20–30 秒、面板代理探测却是绿的，多半是宿主机防火墙拦住了槽容器到 `kin-egress` 网关这一跳。
- 部署：[docs/DEPLOY.md](docs/DEPLOY.md) 新增「防火墙（UFW / firewalld）」。绑远程 SOCKS5 的槽要放行 `keg*` 网卡到 20000–35999 端口（TCP + UDP）的入站；vm2api 不改宿主 INPUT 规则。本地出口不涉及。

已部署机升级：覆盖控制面并重启 Node 一次，再 `wrap-cli/sync` 把新 `kin-kernel.bin` 铺到槽并重启槽内 dataplane。不要 `docker rm` 槽。开了 UFW / firewalld 入站默认拒绝的机器，按 DEPLOY.md 放行一次。

## 1.3.40 — 2026-09-24

- 额度、刷新、profile、models、count-tokens 改到槽内 `kin-worker oauth`。Node 不再直连 Anthropic。
- hello 之后在槽里跑 CLI `/usage`，失败再试 2 次。账号等级以官方 `/api/oauth/profile` 为准。
- 去掉 `quota_via`、`cli_stats`、`usage_fallback`、`stats_prompt`。旧键读入时丢弃。删除宿主 `host-anthropic` 与 `host-token-refresh`。
- `kin-worker` 带上 oauth 子命令。发布的 `kin-kernel` 仍是仓内动态 ELF，不是 v1.3.39 附件上那份 UPX。

已部署机升级：覆盖控制面并重启 Node 一次。`kin-worker` 按文件挂进槽，已有槽要 `docker restart` 才能看到新二进制，不要 `docker rm`。不要覆盖 `routing.json`。内核不用 `wrap-cli/sync`。

## 1.3.39 — 2026-09-24

- cch 对齐 Claude Code 2.1.280。种子 `0x4D659218E32A3268`。哈希原文字符串：第一处 `cch` 回到 `00000`，清空所有 `"model"` 值，切掉 `fallbacks`、`fallback_credit_token` 和数字 `max_tokens`。发出去的 body 仍保留原值。
- 主 Messages beta 对齐 2.1.280 linux-x64 sdk-cli 抓包。`advanced-tool-use` 与 `thinking-binding-controls` 一起发，并带上 `mid-conversation-system-clear-at`、`extended-cache-ttl`、`cache-diagnosis`。不加 `context-1m`。
- 重编 `share/wrap-cli/cli-node`，UPX 5.0.1，124MB 压到 33MB。
- GitHub 拉取和一键内核重装同时下载 Release 里的 `kin-kernel` 和 `cli-node`，写进仓内后再铺到槽。缺 `cli-node` 附件就失败，不再只用仓内旧母本。

已部署机升级：覆盖控制面并重启 Node 一次。槽内二进制这次没有新文件，不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.38 — 2026-09-24

- 额度用尽现在会挡住调度。kernel cli-hop 先回 200 再流出 `event: error`，也会把额度用尽包成 502 `provider_error`。传输层按报错内容还原成 429 / 529 / 401，不再落进 `http_200` 直接停止。
- `You've hit your limit · resets 11am (America/New_York)` 按原文时区解析出 reset，写进 `rate_limit_reset_at`。解析不出就冷却 30 分钟，并触发一次 `/usage` 探测。529 写 `overload_until`，10 分钟。不再沿用已过期的旧 reset。
- 调度先看 `rate_limit_reset_at` / `overload_until`。被动用量、选号时的额度同步、成功请求都不能提前解除。只有到了 reset，或上游再回 `5h-status=allowed`，才解除。被挡住的号会解掉会话绑定。
- 空跳（没有任何可见输出）先同号重试一次，仍然失败就暂停该号 60 秒并切号，不再直接回 502。诊断固定 vm 时保持原来的行为。额度用尽、过载、鉴权错误不再 SIGKILL 槽内 CLI。
- 面板显示“限流中 / 过载冷却”和解除时间。新配置 `rate_limit.fallback_cooldown_min` / `overload_cooldown_min` / `empty_response_cooldown_sec` 有默认值，不用改 `routing.json`。

已部署机升级：覆盖控制面并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.37 — 2026-09-23

- 播种默认 `grove_enabled: false`（`settings.json` / `kin-seed.json` 一起）。调用方传 `true` 也会被压回 false。不向 Anthropic 账号发 PATCH。
- 遥测开：写 `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`，`disable_nonessential_traffic: true`，其它 kill switch 仍删除。遥测关：该项写 `0`，旗标 false。面板预设、遥测页、官方初装 env、播种对齐脚本同一极性。
- 官方 Claude Code 把该变量的任何已设值（包括 `"0"`）都当成 essential-traffic。已有槽的磁盘文件要等下一次播种或官方初装才变。

已部署机升级：覆盖控制面和前端并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.36 — 2026-09-23

- Setup Token 导入选择 session 时，`curl: (97) User was rejected by the SOCKS5 server (1 1)` 是槽位 SOCKS5 拒绝了用户名或密码。sessionKey 还没发出去。面板改为 `proxy_auth_rejected`（400），不再把这段 curl 报错当成 sessionKey 失效或 Cloudflare。

已部署机升级：只覆盖控制面并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.35 — 2026-09-23

- 加强经中继转发的官方 Claude Code 识别。有的中继会把 billing 头剥掉，只留下 `anthropic-beta: claude-code-20250219`、官方 `user_id` 和官方 system 正文。通过 `Go-http-client` 转发、具备这些特征的请求现在也算官方流量：不注入 persona、不改 system 前缀。只有身份那一行、没有这个 beta 的第三方请求仍然不认。

已部署机升级：只覆盖控制面并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.34 — 2026-09-23

- 修正 1.3.33：结尾的 `role=system` 提醒对所有 cli-hop 请求都保持原位，不再只限被识别为官方 Claude Code 的请求。经中继转发的官方客户端 UA 被改成 `Go-http-client`、billing 头也被剥掉，会落到第三方分支，第 2 轮仍然整段重写缓存（线上 `6cd037a8`，`cache_prefix` 断在 `system`）。不支持 `role=system` 的模型（Haiku）仍然搬移。

已部署机升级：只覆盖控制面并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.33 — 2026-09-23

- 修复官方 Claude Code 走 cli-hop 时 prompt cache 只写不读。Node 按 VM 的 HTTP beta（不含 `mid-conversation-system`）把每轮的 `role=system` 提醒（`<total_tokens>` 等）搬进 `system[]`，`system` 每轮都变长，缓存前缀从 system 开始就对不上。但 cli-node 发出的请求自带这个 beta，内核也不转发 envelope 头。现在 cli-hop 的 envelope 不再按这组 beta 改写 body；只有不支持 `role=system` 的模型（Haiku）仍在 `prepareCliHopBody` 里搬移。第三方请求路径不变。
- 官方 Claude Code 结尾的 `role=system` 提醒（首轮是 SessionStart 上下文，之后是 `<total_tokens>`）不再搬进 `system[]`，按原位置发出。原先 cli-node 把它拼进主提示词那个 system 块，第 2 轮以及每次提醒内容变化的那一轮都会整段重写缓存。第三方请求当时仍然搬移，后续版本起也保持原位。
- 新增缓存前缀检测：同一账号、同一出站会话的每一轮，和上一轮比较 tools → system → messages，第一处不同写进调试日志的 `cache_prefix`，并在 Node 日志打 `[cache-prefix] … broke at …`。之前只看 token 数，只写不读的问题好几天都没被发现。客户端 `/compact` 后报一次断点属正常。
- `/wrap` 改为槽更新页：从 GitHub 拉取或本地上传，都只更新仓内 kernel；cli-hop 重装按勾选的槽或全部槽逐个执行并显示进度，「替换此槽」只改一台。右侧卡片新增「一键全部重装最新内核」，把最新 `cli-node` 和 cli-hop `kin-kernel` 装进全部槽。

已部署机升级：覆盖控制面（含控制台前端）并重启 Node 一次。缓存修复不需要 `wrap-cli/sync`，二进制未变。不要 `docker rm` 槽。

## 1.3.32 — 2026-09-23

- 按当前本地 patch 重编 `share/wrap-cli/cli-node`，UPX 5.0.1。零注入账单头固定进程内 `cc_prompt_id`，不再写出随请求变化的 `cch`。无 ttl 断点仍按已有断点或 `kernel.json` 的 `default_cache_ttl` 补齐，缺省 `1h`。
- `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 仍是 1.3.31 那一份。

已部署机升级：覆盖控制面并重启 Node 一次，再 `wrap-cli/sync`。只换磁盘上的 `cli-node` 不会换掉正在跑的进程。不要 `docker rm` 槽。

## 1.3.31 — 2026-09-23

- 粘性会话不再因容量不足换 VM：已绑定账号抢座位失败时在原账号排队；等待队列满或内核返回 `slot_busy` 时只让本次请求借用别的账号，绑定保持不变，下一轮回到原 VM。额度用尽、鉴权失败、禁用和冷却仍然解绑换号。
- `bin/kin-kernel` 重编：VM 内 session 固定到同一个 slot，24 小时未使用才释放；绑定的 slot 忙时只借用、不改绑；新 session 优先用没人绑定的 slot。slot 达到 `KIN_SLOT_MAX_JOBS` / 寿命上限后原地重置计数，不再标记 Dead（原先 native host 不会重新上报，槽位会永久减少并把会话挤走）。
- 额度窗口（5h/7d）过期后面板不再一直显示 0%：对这些槽 hop 一次 `/usage`，之后间隔 15 分钟。

已部署机升级：覆盖控制面并重启 Node 一次，再 `wrap-cli/sync`（或面板内核热更新 `v1.3.31`）让槽内换上新 `kin-kernel`。不要 `docker rm` 槽。

## 1.3.30 — 2026-09-23

- 缓存 TTL 优先级统一：`x-kin-cache-ttl` 头 → 请求断点上显式 `5m`/`1h` → 设置菜单。官方 Claude Code 的无 ttl 断点不再落成隐式 `5m`，改用菜单值；原先官方流量直接跳过 TTL 解析。
- 同一会话（出站 session id）只写一种 TTL：首轮解析结果钉住，空闲超过该 TTL 后才重新解析。中途改菜单不再让同一前缀在 `5m`/`1h` 之间切换。
- 本地代理（`px-local` / `scheme=local`）按宿主机默认路由直连（`mode: direct`）：不启 kin-egress，kin-egress 未运行不再记 `egress_down`，空 worker 代理不再判 `worker_proxy_missing`。操作者手动禁用本地出口仍拦截；远程 SOCKS5 仍走 kin-egress。

已部署机升级：只覆盖控制面并重启 Node 一次，不需要 `wrap-cli/sync`。二进制未变。不要 `docker rm` 槽。

## 1.3.29 — 2026-09-23

- 修复 native Claude 多轮 prompt cache 只写不读：Node 清理旧断点，CLI 保留当前尾部并为 `messages.length >= 4` 的倒数第二个 user 写入稳定断点。
- 同步 `share/wrap-cli/cli-node` 为双断点修复后的 CLI 二进制；面板选择的 `5m` / `1h` TTL 继续由每轮 native job 统一使用。

已部署机升级：覆盖控制面并重启 Node 一次，再执行 `wrap-cli/sync` 重启槽内 dataplane。不要 `docker rm` 槽。

## 1.3.28 — 2026-09-23

- cli-hop 接受 `claude-opus-5.5`，出站写成 `claude-opus-5-5`。思考用 adaptive，缺省 effort 是 medium。价目按官方 $4 / $20。
- 出站 Claude Code 版本从 `2.1.278` 改为 `2.1.280`。`2.1.278` 会被上游拒成 `claude_code_version_too_old`。
- 去掉 Codex Rotate 插件（`X-Codex-Turn-State` 采集/注入）。官方插件默认关闭，路由缺省对象曾把它当成开启。设置页不再提供开关。

已部署机升级：控制面覆盖后重启 Node 一次，再 `wrap-cli/sync`，让槽内 kernel 读到新的 `cli_version`。`bin/kin-kernel` 本身没变。不要 `docker rm` 槽。

## 1.3.27 — 2026-09-22

- cli-node 补上的无 ttl 断点改成与 Node 已写断点相同的值。没有已有断点时用 `kernel.json` 的 `default_cache_ttl`，再缺省 `1h`。避免 system 的隐式 `5m` 落在后面的 `1h` 前面。ELF 经 UPX 压到 50MB 以内。
- `wrap-cli/sync` 铺完文件后按 `/proc/pid/exe` 结束槽内正在跑的 `cli-node` 和 kernel，再拉起。不再用 `pkill -f`：那条命令的参数里就有同样的路径，shell 先被杀掉，旧进程继续占着旧 inode。

已部署机升级：先更新控制面并重启 Node 一次，再 `wrap-cli/sync`。只换磁盘上的 `cli-node` 不会换掉正在跑的进程。不要 `docker rm` 槽。

## 1.3.25 — 2026-09-22

- OpenAI 号池按权重、会话粘滞和 smart 分数选槽，不再按额度压力排序（#80）
- cli-hop 缓存 TTL 跟设置 → 协议，缺省 **1h**，不再写死 5m。请求头 `x-kin-cache-ttl` 仍可覆盖。空的 kernel `default_cache_ttl` 也回落 1h（#81）
- kernel 重装页可从本仓库 GitHub Release 下载 linux amd64 `kin-kernel`，校验 ELF 后写入并同步所选槽。下载地址只允许 `dofastted/vm2api`，失败或不是合法 ELF 时不写文件（#82）
- `session_slots` 是单槽同时在飞的座位上限；`max_sessions` 仍是不同对话窗口。粘滞账号暂停、等待队列满或预约失败时换到别的 VM。普通 502/503/504 冷却 15 秒并换号；Usage Policy 502 仍暂停该账号 1 小时，`slot_busy` 仍不停车（#83）

已部署机升级：`bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 有变，必须 `wrap-cli/sync` 并重启槽内 dataplane。不要 `docker rm` 槽。

## 1.3.24 — 2026-09-22

- cli-hop 默认不再改写 messages 上的 `cache_control`，system 断点也保留。只给最后一个非延迟工具补 5m 断点
- 仍钉住 `<total_tokens>`。kernel 继续 `preserve_cache_breakpoints`，不重打断点

已部署机升级：只更新控制面并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.23 — 2026-09-22

- cli-hop 的两个 message 断点都在 Node 打完，最后一条不再剥给 kernel 重打。kernel 收到 `preserve_cache_breakpoints`，不再改断点
- `messages` 里的 `<total_tokens>` 和 `system[]` 一样钉成 2.1.278 的 `15000000`，避免历史 system 提醒改掉已写出的前缀

已部署机升级：只更新控制面并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.22 — 2026-09-22

- cli-hop 把抬进 `system[]` 的 `<total_tokens>` 钉成 Claude Code 2.1.278 的固定 `15000000`。历史里的 `role=system` 不改。下一轮前缀能读到上一轮写下的缓存，不再整段重写
- 控制台日志改为 hub 样式，并带上用量图（#77）
- cli-hop 探测请求里过小的 `max_tokens` 抬到 1024，避免 wrap 把 max_tokens 打满当成失败（#73）

已部署机升级：只更新控制面和前端并重启 Node 一次。不必 `wrap-cli/sync`。不要 `docker rm` 槽。

## 1.3.21 — 2026-09-22

- 原子重写槽内 `kernel.json`、`worker.json`、`internal.token` 时，先把临时文件 chown 成槽 uid 再 `rename`。内容没变也会把已经变成 root 的 `kernel.json` chown 回去。避免控制面写出 `0600` 新 inode 后，槽进程读配置 `Permission denied`，容器 `unless-stopped` 重启循环（#71）
- cli-hop 用这一次请求的 `metadata.user_id` 同时作为 native slot 和 CLI cache key。同一会话的后续轮次读得到上一轮写下的缓存
- `bin/kin-codex-kernel` 转发 `x-codex-primary-reset-after-seconds` 和 `x-codex-secondary-reset-after-seconds`，并上报 `usage_limit_reached`、`upstream_auth`、`upstream_status`。websocket 增加 open timeout 与 keepalive failed

已部署机升级：`bin/kin-kernel` 与 `share/wrap-cli` 有变，必须 `wrap-cli/sync` 并重启槽内 dataplane。不要 `docker rm` 槽。Codex 槽使用新的 `bin/kin-codex-kernel`。

## 1.3.20 — 2026-09-22

- 本机出口即使没有 SOCKS URL 也视为已绑定直连出口；重置、worker reload、Codex kernel 配置与 GPT host hop 不再误判为未绑定
- incomplete 在下游已经 commit 或 transport 异常时同样立即释放全部粘滞会话键，不再占住 session window
- GPT / OpenAI 平台模型不再进入 Claude 蒸馏拦截；Claude 模型仍保留原有 harvest、指纹和思维链提取规则

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.19 — 2026-09-22

- 半截请求不再占会话槽：incomplete 立刻丢掉这次对话键，并马上回收内核槽，不再等 30 秒回收冷却
- `slot_busy` 的 503 不再把账号暂停 1 小时。槽满只回收内核，不再把整号打进冷却后让客户端看到「号池负载过高」
- 官方用量若以百分数 26 写入，按 26% 比较，不再当成 ≥100% 进入冷却。0–1 的真实 rejected（例如 0.84）仍然拦截

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.18 — 2026-09-22

- 没有调用方 session id 时，粘滞只哈希首条 user 的第一段文本。后面的文本块每轮都会变，不再因此新开一个 session 槽
- 同一会话的连续请求留在这一条槽上，消耗的是 RPM 和并发，不是 session 位置

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.17 — 2026-09-22

- Pro 95% 线提前挡住并发：窗口剩余不足 5 个点时不再放进第二条在途请求，避免冲过上游 rejected
- 会话已绑定的槽在 RPM 或并发满时留在原槽排队，不再另开一个会话。Opus 不再进 OpenAI 槽，GPT 也不进 Claude 槽
- 清冷却会清掉磁盘上的可恢复冷却，并把已经打满的 5h/7d 窗口标成过期，列表状态马上刷新。凭证吊销仍保持停用

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.16 — 2026-09-22

- Claude CLI 把 5h 窗口用尽包成 HTTP 502 `You've hit your limit`。这条改为账号额度用尽：冷却到窗口重置，并换到还有额度的账号。普通 500/502/503/504 仍暂停该账号 1 小时且不换槽
- 会话槽已满时，新会话进入等待队列，直到最老的会话空闲。已经绑定的会话仍留在原槽

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.15 — 2026-09-22

- 有调用方 session id 时，粘滞只认这一条。内容指纹、设备号和 envelope 不再把同一条对话拖到别的 VM。已绑定的账号和出站 session 不会被后一次成功改写
- `session_slots` 只数不同的对话，不再用正在飞的请求数占槽
- cli-hop 进内核前写入同一个 `metadata.user_id`
- HTTP 500/502/503/504 暂停该账号调度 1 小时，并把这次请求写入拒答缓存，1 小时后过期。不再因此换槽。响应头超时仍按原逻辑重试；529 仍是 15 秒短冷却

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.14 — 2026-09-22

- 设置 → 协议仍是人设和缓存 TTL 的唯一开关，写在 `routing.json`。保存后把解析结果投影到 Claude 槽 `vms/<id>/run/kernel.json`（`persona_preset`、`system_layout`、`default_cache_ttl`）。kernel 热读该文件，不必重启槽。Codex 槽不写。手改 `kernel.json` 会被下一次投影盖掉
- 保存提示用服务端回读的方案名，并报告热更新了几个槽。`官方完整提示词` 的 `persona_inject` 写回 `official_full`，不再折成 `rewrite`
- 虚拟机环境里保存时区或跟随代理时区，会把 `timezone` 热写进该槽 `kernel.json`。容器环境变量 `TZ` 仍要换容器才变

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.13 — 2026-09-22

- VM 列表状态条显示当前凭证的实际可用性（可用、凭证有效、限制、已过期、无凭证），不再用 7 日请求成功率。调度关但票还活着时显示「凭证有效」
- 列表、卡片和详情的 5h / 7d 用量同时显示该窗口的调用费用合计
- 平台筛选在 Claude 旁增加 OpenAI（GPT）按钮

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.12 — 2026-09-22

- 没有调用方会话时，出站 `session_id` 不再每跳 `randomUUID`。种子是账号、客户端（IP、去掉版本号的 UA、API key）和首条 user 文本
- 同一账号的粘性行复用已保存的 `session_id`。首句被裁短也不重铸；换号才重铸，回到原账号恢复原 id
- 非官方计费头 `cc_prompt_id` 改成同一个 UUID，连续对话不再每次重建 prompt cache

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.3.11 — 2026-09-22

- 拒答缓存命中直接 HTTP 500（`refusal_guard`），蒸馏命中仍返回配置的错误码（默认 403 `distill_blocked`）。两条都在 Codex hop 和 `count_tokens` 之前拦住，请求正文不会进槽
- 蒸馏硬正则补上知识/模型蒸馏和提取思维链（extract/dump chain-of-thought、提取/蒸馏思维链）。官方、0 注入、面板删规则也不放行。化学 distill、单独「思维链 / 请分步解答」仍不拦
- 槽内 `kin-worker` 完整读取 `worker.json` 遥测（env、betas、headers、身份）。文件变更按 mtime 热更新，不必重启进程。事件 beta 对齐 Claude Code 2.1.278 主会话，不再回退 2.1.241
- 初装保存把 `official_cc.inference` 固定为 cli-hop。虚拟机种子页在遥测打开时锁定 DNT 与非必要流量，并标明外部「同步遥测」会在下次换票重新打开本槽遥测

## 1.3.10 — 2026-09-22

- cli-hop 出站只写 `5m`。wrap 的 tools/system 不带 ttl，Anthropic 当成 `5m` 且排在 messages 前面；后面再写 `1h` 会 400。控制台默认仍是 `1h`，但 cli-hop 不把它写到线上。
- 粘性会话按平台分开：同一对话只占一个 VM session 槽，未命中时等待，不再另开第二个会话
- 模型页拆成 Claude 与 GPT 两个池；切换目录在页头，GPT 隐藏 Claude 的 1M 控件，未保存修改要确认后才换池
- 主 Messages 仍是 `claude-cli/2.1.278 (external, sdk-cli)`，不改成 `claude-code`；beta 用 `thinking-binding-controls-2026-08-01` 替换 `advanced-tool-use`。`x-claude-code-compaction` 只在客户端已经发送时转发
- 面板保存 `cache_ttl` 或 `persona_preset` 时重写 Claude `kernel.json`（`default_cache_ttl`、`system_layout`、`cli_version`）。Codex 槽不写
- `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 换为同一份新 ELF：`CLAUDE_CODE_ENTRYPOINT=sdk-cli`，`CLAUDE_CODE_VERSION` 缺省 `2.1.278`，放行 `x-claude-code-*` 条件头，并读取面板写入的 `default_cache_ttl` / `system_layout`。升级必须 `wrap-cli/sync` 并重启槽内 dataplane，不要 `docker rm` 槽
- `share/wrap-cli/cli-node` 换为已打补丁的 Claude Code 包，UPX 5.0.1 从 110MB 压到 28MB。`package.json` 仍是 2.8.4；出站 UA / billing 读 `CLAUDE_CODE_VERSION`，缺省 `2.1.278`
- 部署改为拉预构建镜像：控制面与槽位 OS 镜像随 Release 推到 ghcr，`install.sh` 只下载 compose/.env（不再 clone 仓库），`docker compose pull && up -d`，服务器上不再构建前端与镜像；源码模式用 `--from-source` 或 `docker-compose.build.yml`
- 安装目录不再限定 `/opt/vm2api`：槽容器的 `-v` 源路径由控制面自省自身 Mounts（或 `VM2API_HOST_ROOT`）换算成宿主路径，命名卷同样成立
- 槽位镜像缺失时先 `docker pull` 再用仓内 Dockerfile 兜底构建；启动阶段只拉不构建，冷启动不再被 apt 阻塞
- 首次启动自动补本机出口 `px-local`，并允许本机出口直接启动槽（此前只认带 SOCKS URL 的出口）

## 1.3.9 — 2026-09-21

- cache TTL 现在贯穿请求 header/body、Settings compatibility、Unix socket envelope 与 Rust kernel；请求级 `5m` / `1h` 覆盖不会通过共享 kernel 配置串值，官方 Claude Code 继续保留客户端自有断点
- `VERSION` 成为唯一应用版本源；控制台从运行态 `/api/panel/me` 显示版本，Release 校验 tag，打包自动重建前端，避免旧构建版本漂移
- 蒸馏硬拦截 memory-stage-one / MUST distill / MUST extract durable memory 收割包装（含信封 JSON 外包的收割），官方、0 注入、面板删针也不能放行；单独 `Persistable response items` 仍不是针
- 拒答缓存只记 `stop_reason=refusal` / `content_filter` / refusal 块；wrap `Usage Policy` 文案不再当拒答，也不再剥信封 JSON 指纹（当时 262 条全是正常信封会话误入，hit_count=0）
- wrap Usage Policy 502 仍可 failover，不再映射成 403 `content_filter_refusal` 停换号
- 内核页改名为 **kernel重装**；槽同步优先仓内最新 `bin/kin-kernel`（`KIN_KERNEL_BIN`），不再被旧 wrap 母样本 ELF 盖回去
- 可上传 linux amd64 kernel 二进制替换仓内 kernel，再同步到所选 VM

## 1.3.8 — 2026-09-21

- cli-hop 固定以 5m 写入多轮会话断点，避免 wrap 的 ttl-less 5m 断点后出现 1h 而被上游 400；覆盖 `/v1/chat/completions` 入站转换
- SSE 聚合不再用空 assistant 信封覆盖真实上游错误；同一 session 请求串行，不同 session 继续并发
- 控制面启动后立即核验并修复已启用出口，不再等待下一轮代理池定时探测
- 虚拟机列表行内新增删除入口（列表与网格视图），需键入槽位 ID 确认；活跃槽位仍需先切换活跃
- 槽位命名不再限定 `vm-` 前缀：`vms/*.json` 全部纳入列表、DB 镜像、指纹对齐与备份恢复；`active`/`create`/`import` 与 `-chat` 后缀保留为非法 ID
- 空 cli-hop 终止帧不再提交或视为成功；同一 VM 仅恢复重试一次，避免单请求遍历整个账号池
- 显式 session 作为并发串行与粘性主键；`claude-opus-4-8` 固定走 Anthropic，Fable 无 Max 返回专用 429
- 覆盖安装枚举旧命名 VM，并要求槽内 kernel 同步与重启全部成功后才报告升级完成
- 默认 Session 槽位设置与现有设置行对齐，并同步更新所有未单独覆盖的 Claude VM
- Protocol 人设方案与自定义模板现在会在 Rust cli-hop 请求阶段按全局/每槽解析后实际传给内核

## 1.3.6 — 2026-09-21

- Rust kernel 固定预开 20 个 Claude native CLI session 位
- 新增全局与每槽 `session_slots` 热准入上限，独立于并发、RPM 与 sticky session
- 设置页和 Claude VM 详情支持 Session 槽位配置；Codex 槽保持隐藏
- routing 持久化失败时完整恢复内存运行态，避免半应用配置

## 1.3.5 — 2026-09-21

- Claude Code 身份、User-Agent 与默认 beta 序列同步官方 2.1.278 抓包
- official 请求条件透传 request class、agent type、前序工具耗时与 context compacted 标记
- SSE 聚合保留 `stop_details`、`safeguard_results` 与 `diagnostics`

## 1.3.4 — 2026-09-21

- OpenAI 模型无论入站 chat、messages 还是 responses，hop 都洗到 `/v1/responses`
- 请求日志记录清洗后的 path/protocol；原来的入站协议留在 `hop_meta`
- API 类 OpenAI 上游改为官方 Responses，不再 POST `/v1/chat/completions`

## 1.3.3 — 2026-09-21

- Codex Rotate 插件：采集并注入 `X-Codex-Turn-State`（292/332），设置 → 协议可开关，默认关闭
- OpenAI / Codex 用量保留 `cached_tokens` 与 `cache_write_tokens`，计费和日志不再把上游缓存读成 0
- 面板公开 routing 脱敏 SMTP / Telegram 密钥
- 官方 CCH 按 xxh64 body hash 计算

## 1.3.2 — 2026-09-21

- 控制台左上角在 vm2api 徽标下显示构建版本号
- Vite 从仓库 `VERSION` 注入版本，Docker 前端构建同步复制版本文件

## 1.3.1 — 2026-09-21

整合 VM 列表可视化升级与 1.3.0 网关遗漏修复。

- VM 列表加入 fleet pulse 与用量仪表，重整桌面和移动端信息层级
- 并发预约竞态失败后尝试其他账号，全部繁忙时进入账号等待队列
- thinking-only、缺少 `stop_reason` 或非 assistant envelope 的响应不再误判成功
- 同槽兄弟请求阻止即时回收时，最后一个请求结束后补做 wrap 回收
- 控制台缓存 TTL 仅支持 `5m` / `1h`；请求显式 TTL 覆盖默认值，所有出站断点统一复写
- Compose 默认镜像更新为 `vm2api:1.3.1`

## 1.3.0 — 2026-09-20

- 官方 Claude Code init 同时读取并保留 `~/.claude.json` 与 `CLAUDE_CONFIG_DIR/.claude.json`，不再在身份同步后删除 CLI 生成文件
- routing 配置缺失或损坏时启动显式失败；VM 创建/启动响应不再返回账号、指纹、代理凭据及宿主运行时标识
- 确认发布 kernel 在 `tool_use` 终止帧送达后归还 native slot，连续工具调用可独立恢复

## 1.2.22 — 2026-09-20

修复 Anthropic 工具循环缓存命中固定在约 53.2K，并让一键更新与 Docker 更新自动替换槽内 kernel。

- Node 重写稳定的上一轮 user 断点，并移除当前尾部断点；槽内 kernel 只补当前尾部，不再清除历史 marker
- cli-hop 断点统一为 5m，避免 wrap/kernel 的 5m marker 后出现 1h 而被 Anthropic 拒绝
- `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin` 同步更新；一键更新默认调用 `wrap-cli/sync`，Docker 更新检测发行 kernel 变化后自动同步所有槽
- 槽同步按文件内容判断，不会因二进制大小相同或旧文件 mtime 更新而跳过；替换和重启 dataplane 均不 `docker rm` 槽

已部署机升级：使用一键更新即可同时更新控制面、模板与槽内 kernel。实测工具循环 `cache_read` 为 `12532 → 14584 → 16636`，不再固定。

## 1.2.21 — 2026-09-20

57K 掉回 53K 不是 TTL。线上所有 `kernel.json` 都是 `system_layout=zero`，wrap 只打 persona，不重打 last+prev user；Node rewrite 的 message 断点到不了 Anthropic。不必 overlay 整份 routing，也不必 `wrap-cli/sync`。

- `resolveCliSystemLayout` 跟 `persona_preset`（`official_full` → identity），不再在缺 routing 时静默写成 zero
- 已有槽位 `kernel.json` 改成 identity 后 `docker restart`（不是 `docker rm`）
- 线上 `cache_ttl` 从误写的 `5m` 改回 `1h`

已部署机升级：覆盖 `src/lib/vm/slot-engine.mjs`，改 `kernel.json` + `routing.json` 的 `cache_ttl`，重启槽容器和 Node 各一次。

## 1.2.20 — 2026-09-20

cli-hop 不再吃 routing 的 `messages=fill`。1.2.19 常量改回 rewrite，但 hop 仍传入线上 fill；入站已有 last-user 标记时 fill 空转，再 drop last 就只剩 ~53k persona。不必换槽内 kernel。

- `prepareCliHopBody` 强制 `messages: rewrite`，并继续关掉 system/tools tail
- 多轮 leftover 是上一条 user，`cache_read` 应随对话增长
- 不要 overlay `routing.json`

已部署机升级：只覆盖 `src/lib/protocol/outbound-attempt.mjs` 并重启 Node 一次。不必 `wrap-cli/sync`。

## 1.2.19 — 2026-09-20

cli-hop 断点回到 1.2.0 rewrite。线上 kernel 是 `system_layout=zero`，不会重打 messages，剥光后 cache_read 就钉在 ~53.2k persona 前缀。不必换槽内 kernel。

- Node 重打最后一条 + 上一条 user，再去掉最后一条 stamp，留给 wrap 打当前 last user
- leftover `role:system` 仍不打断点；tools / system tail 仍关
- 官方和第三方同一套 stamp，conversation 增长后 cache_read 应超过 53.2k

已部署机升级：只覆盖 `src/lib/protocol/outbound-attempt.mjs` 并重启 Node 一次。不要 overlay `routing.json`。不必 `wrap-cli/sync`。

## 1.2.18 — 2026-09-20

连续 session 的 `provider error: Connection error` 是 wrap CLI 本地断流，不是 Anthropic。`message_start` 曾被当成已提交，导致不重试；1.2.17 回收又被 inflight 挡住。不必换槽内 kernel。

- 下游提交改到可见输出或 `message_stop`；只有 `message_start` 的 Connection error 不写给客户端
- 同号重试一次，并 **强制** `docker restart` 回收 wrap（不再被 busy/inflight 短路）
- 客户端代码是 `wrap_connection_error`，不是 `upstream_error`

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.2.17 — 2026-09-20

连续 session 半截后 kernel 槽不释放，下一跳空等 30s 再报 `no free slot`，面板还写成上游错误。不必换槽内 kernel。

- 半截 / Connection error 且没有并列 hop 时回收 wrap（pid1 走 `docker restart`，不是 `docker rm`）
- `slot_busy` 对客户端是 `overloaded_error`，不是 `upstream_error`
- 面板测试文案标明这是 VM 内核槽占满

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。

## 1.2.16 — 2026-09-20

蒸馏针名单回到 1.2.1。今天加的信封收割句是误拦根因。不必换槽内 kernel。

- 去掉 `Persistable response items` / `Memory-stage-one extractor` / `MUST extract` / `MUST distill`，也不再扫 messages 里的 system/developer
- 指纹、`<think>`、contest+harvest 与 1.2.1 相同
- 信封流量仍按 API key 粘 `k{id}:envelope`，避免 403 重试把同一会话拆到多个号

已部署机升级：只更新控制面并重启一次。必须覆盖 `src/config/distill-rules.json`。不必 `wrap-cli/sync`。

## 1.2.15 — 2026-09-20

信封流量不再误拦蒸馏，同一 API key 信封会话粘到一个账号。不必换槽内 kernel。

- `Persistable response items` 只当运输包装，不再单独 `distill_blocked`；收割句、其它 needle、指纹、contest+harvest 仍拦
- conversation 模式下信封请求绑 `k{apiKeyId}:envelope`，忽略每跳不同的 `thread_id` / first-user hash
- `ip` / `session` 模式不改；无信封流量仍走 header / metadata / first-user hash

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1215)

## 1.2.14 — 2026-09-20

第三方 cli-hop 改回 1.2.1 剥光，让 cache_read 随对话增长。不必换槽内 kernel。

- 保留 1.2.12 的 convert 块形状对齐（chat / Messages / responses 升块并保留 `cache_control`）
- unofficial hop 不再 Node rewrite last+prev；官方和第三方都剥光，由 kernel 重打最后一块 + 上一条 user
- 避免 leftover `role:system` 被打上断点，把 `cache_read` 钉在 ~53k persona 前缀

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1214)

## 1.2.13 — 2026-09-20

修正 Compose 镜像名。不必换槽内 kernel。

- `docker-compose.yml` 的 `image` 从错误的 `vm2api:1.2.12,,` 改为 `vm2api:1.2.13`

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1213)

## 1.2.12 — 2026-09-20

第三方 OpenAI 兼容口与 Anthropic Messages 的 cache 断点对齐。不必换槽内 kernel。

- 清洗后 system / messages 升成可挂断点的 text 块，保留 tools 与文本块上的 `cache_control`
- 非官方 cli-hop 改回 Node rewrite（last + 倒数第二个 user），官方仍剥光交给 kernel
- 三种入站协议 stamp 位置一致，避免 `cache_read` 冻在 system 前缀

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1212)

## 1.2.11 — 2026-09-20

控制面调度补齐等待计划、额度受限三态和设置/列表。不必换槽内 kernel。

- 槽满（`ready_slots=0` 且 CLI 在）按 `slot_busy` 等待或改选，不标 `worker_unhealthy`
- 半截 assistant 不再经 `preferLastResult` 变成 HTTP 200
- 等待按账号计数，超时绑 wait plan；hop 吃剩余预算
- 额度用尽 / 429 / 冷却写成 **受限**，不拨操作员调度关；窗口到了自动恢复
- 列表芯片：在池 / 受限 / 关闭调用；设置页露出等待人数和两类超时
- Windows 上 Vite 8 / Vitest 4 能装到 rolldown 的 win32 绑定

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1211)

## 1.2.10 — 2026-09-20

修复 Docker web 构建，并换仓内 `kin-cookie-auth`。不必换槽内 kernel。

- 401 跳登录补上必填 `search`，`tsc -b` 通过，compose 不再卡在 Dockerfile 第 7 步 `pnpm build`
- `kin-cookie-auth` 按 rust cli-hop 2.1.263 对齐 sessionKey 换票请求头（`claude-cli` + stainless，不再用合成 Chrome UA）

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-1210)

## 1.2.9 — 2026-09-20

thinking-only 残包不再当 HTTP 200；一键安装与 HTTP 面板登录加固。不必换槽内 kernel。

- `stream:false` 组包未完成不算 committed；只有 thinking / `stop_reason=null` 的假 `verified` 同槽再 hop，拿到正文再 200
- 重试用尽才 502 `incomplete_response`，禁止 `terminal_state=verified` + 空正文
- 槽满（`ready_slots=0`）等空槽，不 `docker restart`，也不往满槽塞请求
- 一键安装：空 `.env` 补默认管理台 `admin` / `123456`（不覆盖已有密码）与随机 API key；缺 `!CHANGELOG.md` 则补上并在 compose 失败时重试
- HTTP 裸 IP 登录：Bearer 写入 localStorage；Cookie `Secure` 跟请求走；401 回登录页，不再摊英文 Missing credentials

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-129)

## 1.2.8 — 2026-09-20

修复 compose build：`.dockerignore` 的 `*.md` 把 `CHANGELOG.md` 挡在构建上下文外，`COPY CHANGELOG.md` 失败。不必换槽内 kernel。

- `.dockerignore` 增加 `!CHANGELOG.md`

已部署机升级：只更新控制面并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-128)。卡住的 1.2.7 构建可先在仓库根 `.dockerignore` 加一行 `!CHANGELOG.md` 再 `docker compose up -d --build`。

## 1.2.7 — 2026-09-20

控制面：版本检查与一键更新。不必换槽内 kernel。

- `deploy/install.sh`：安装 / 更新 / 检查 / changelog / 状态
- 面板 `GET /api/panel/version`、`GET /api/panel/changelog`、`POST /api/panel/update`；`GET /me` 带 `version`
- 设置页「关于」：当前版本、GitHub 最新 Release、changelog、复制一键命令
- 镜像 COPY `VERSION` / `CHANGELOG.md`；已挂 `docker.sock` 时可由面板拉起宿主机升级助手

已部署机升级：只更新控制面 Node（含 web）并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-127)。

## 1.2.6 — 2026-09-20

控制面：本地出口导入、kernel 探活、Setup Token 额度。不必换槽内 kernel。

- 本地出口绑槽后允许导入 / host hop（空 SOCKS URL 视为直连，不再报未绑定）
- 调度、面板 live credential、VM 详情健康检查打 rust `kernel.sock`，不再探不存在的 `worker.sock`
- Setup Token 写入凭证时把 `inference` 规范成 `user:inference`
- Setup Token Extra 5h/7d 进面板详情；手动额度探测真正 hop
- 额度卡展示剩余百分比与重置时间

已部署机升级：只更新控制面 Node（含 web）并重启一次。不必 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-126)。

## 1.2.5 — 2026-09-20

仓内预编译 linux amd64 二进制，clone / compose 即可部署，不必在服务器上编 kernel 与 wrap CLI。

- `bin/kin-{kernel,codex-kernel,cookie-auth,egress,worker}` 与 `share/wrap-cli` 进 git；Release 再挂一份 ELF
- 已部署机升级：控制面重启一次 + `POST /api/panel/wrap-cli/sync` 换槽内 CLI（见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-125)）

## 1.2.4 — 2026-09-20

协议页简化 UI。缓存 TTL 默认 1h，可改 5m。

## 1.2.3 — 2026-09-20

控制面：拦截 memory-extractor 收割；创建槽开机失败仍可见；控制台集群/列表改版。

- 非官方 OpenAI chat 冒充 Claude Code、索要 durable-memory JSON 的 payload 在 hop 前拦截
- 创建槽位开机失败改 200 + `start_error`，列表立刻出现 error 行，不再当创建失败
- 集群页改为本机 VPS + 扩展节点拓扑（控制面尚未接入，示意为 RFC 5737）
- 虚拟机列表去掉重复 KPI 卡，筛选/工具收成两行

已部署机升级：只更新控制面 Node（含 web）并重启一次。已在 1.2.2 不必再 `wrap-cli/sync`。见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-123)

## 1.2.2 — 2026-09-20

修复缓存问题；换票逻辑更新。

- 额度缓存空刷新不再覆盖仍有效的 reset credits
- sessionKey / 授权码换票改走仓内 `bin/kin-cookie-auth`，控制面不再带过程源码
- 已部署机升级：控制面重启一次 + `POST /api/panel/wrap-cli/sync` 换槽内 kernel（见 [DEPLOY.md](docs/DEPLOY.md#已部署机升级到-122)）

## 1.2.1 — 2026-09-19

模型测试路径不再因缺 `message_stop` 刷成 api_error。

- wrap JobDone 若未带 `message_stop`，kernel 补发，hop 不再标 incomplete
- cli-hop 剥光 messages 上的 `cache_control`；kernel 按 Claude Code 打最后一块（跳过 thinking）并打上一条 user，避免 tool 循环把 cache_read 钉在 ~45k system 前缀

## 1.2.0 — 2026-09-19

messages 缓存断点规则：

- 最后一条 + 仅当 messages≥4 打倒数第二个 user
- cli-hop 丢掉 last 后留下倒数第二个 user，wrap CLI 重打当前 last user，不再重复

## 1.1.9 — 2026-09-19

cli-hop prompt cache restamp；环境时区可自定义；代理出口地理检测。

- 默认 messages 断点 rewrite：重打最后一条 + 上一条，避免 cache_read 冻在 ~43.5k system
- cli-hop 只打 conversation 断点，剥 tools/system 和 last-message 让 wrap CLI 落点，不超 4 断点上限
- 创建槽位和环境设置支持任意 IANA 时区（自定义输入）
- `POST /proxies/geo` · `POST /proxies/:id/geo` 经 SOCKS5 查出口 IP 的国家 / 城市 / 时区
- 绑定代理后槽位默认采用出口时区；手动钉过的时区不被覆盖

## 1.1.8 — 2026-09-19

面板分档配额立刻生效；东京时区；Fable 5.1 官方模型 ID。

- 控制面板 5h/7d、RPM、并发、session 走 live policy；session 占用保持到空闲超时
- 槽位创建支持东京 JST，有效 IANA 时区在创建/指纹/重建时保留
- 内置目录改为 `claude-fable-5-1`，点号 ID 作兼容别名

## 1.1.7 — 2026-09-19

Opus/Sonnet extra-usage 429 与 GPT `/v1/messages` 未绑槽一并修掉。

- wrap/kernel `CLAUDE_CODE_ENTRYPOINT=cli`，订阅 OAuth 不再按 sdk-cli extra usage 429
- HTTP 2xx leftover `stream_incomplete` 不再刷成超时
- GPT 模型打 `/v1/messages` 转到 Codex 槽，回 Anthropic 信封，日志带 `vm_id`

## 1.1.6 — 2026-09-18

同步源仓 wrap 内核：复用槽内 `.claude`，submit 更快起 job。

- wrap 指向凭证父目录，不再写临时 config + dummy OAuth
- `kin_job_start` 先于 extra maps；热路径不再 `await retire_idle`

## 1.1.5 — 2026-09-18

同步源仓内核/后端补丁：wrap Extra 5h 头、slot 回收、官方 max_tokens、GPT 额度 failover。

- wrap `kin_job_done` Extra 5h 头进 trailer；ReadyBlocked 不再 30m 误杀；job 后清 tenant
- 缺 `max_tokens` 填官方 per-model 默认，不覆盖调用方
- GPT `x-codex-*` 入库，5h/7d 调度关，429 最多 4 槽 failover
- 本地与 CI 统一格式：Biome / gofmt / Prettier，全文 LF
- README 恢复详细说明；许可改为非商用开源，商用需书面授权

## 1.1.4 — 2026-09-17

补齐 cli-hop CI 夹具，和源仓 simulated job_error / CONNECT 桥一致。

- simulated CLI 对 `[job_error]` 发 `kin_job_error`，槽可回收
- 补回 `scripts/http_to_socks.py`，适配 `crates/kin-kernel` 布局

## 1.1.3 — 2026-09-17

gateway-worker 对齐源仓：local_cli 走 wrap CLI，不再 HTTP hop 到 Anthropic。

- `provider=local_cli` 启动 MultiplexCli，`/internal/v1/messages` 走 cli-hop
- 去掉 anthropic_api HTTP hop，避免 OAuth extra usage 429

## 1.1.2 — 2026-09-17

仓内携带部署二进制；文档写清运行形态。

- git 带 linux amd64 `bin/kin-{kernel,egress,worker,codex-kernel}` 和 wrap 母样本 `share/wrap-cli`
- Compose 拷到 `./bin` / `./share`，不再在服务器上编 Rust/Go；缺 `kin-os/ubuntu:24.04` 才编槽位 OS
- 入口用 `mv` 替换占用中的 `kin-kernel`，避免 `Text file busy` 重启循环
- 文档：1 个控制面容器 + 每个已启动槽 1 个 `kin-*` 容器，不是父容器多进程

## 1.1.1 — 2026-09-17

补回授权链接换票缺件。

- 补回 `scripts/session-import-cffi.py`（源仓 CookieAuth / Chrome TLS），控制面镜像安装 `curl_cffi`
- 补回官方 Claude Code 常驻脚本 `scripts/official-cc-resident.py`

## 1.1.0 — 2026-09-17

推荐 Docker Compose 部署，并修槽位启动。

- 文档把 Compose 定为生产推荐路径（`/opt/vm2api` + `docker.sock` + host 网络）
- 槽位客户镜像配方进仓：`docker/kin-os/`（`node docker/kin-os/build.mjs`）
- 修复本地出口启动误判 `egress network missing`（inspect 同时返回 `name` 与 `network`）
- 文档要求 `bin/kin-*` 为 **755**：槽 UID 是 `10000+序号`，`700` 会 permission denied
- 标明 Docker Desktop / WSL 下 `127.0.0.1:8787` 可能打不到 host 网络
- 控制面可用 Docker Compose 部署（槽位仍在宿主机引擎）
- 同步源仓运行时补丁：换票后回收 wrap、官方凭证软链、未确认 401 不再当吊销
- 同步源仓 GPT 额度：重置券缓存失败不覆盖、探测带回 `cred_status`

## 1.0.0 — 2026-09-16

首个公开版本。

- Setup Token → Console API，产品面 0 提示词注入
- 推理只走 Rust 内核 + Claude Code 原生 subagent（最大 20）
- 删除 Go HTTP hop；`kin-worker` 只保留 telemetry
- 代理池支持远程 SOCKS5 与本地出口（宿主机 NAT）
- Vite 管理台（`GET /console`），环境变量 admin，无用户管理
- 协议口 `/v1/messages` 及 OpenAI 兼容入口
- GitHub Actions：测试 + `v*` linux amd64 Release
- 文档：技术路线图、部署说明、版本构建

交流：[t.me/VM2API](https://t.me/VM2API)
