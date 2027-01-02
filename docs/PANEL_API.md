# 面板 API

基址 `/api/panel`。需要**面板登录会话**或 Master `VM2API_API_KEY`。协议密钥不能调面板。信封 `{ ok, data }` / `{ ok: false, error }`。调用方应从 `data` 取业务体。

登录：`POST /api/panel/login` `{ username, password }` → token + Cookie `kin_panel_token`（7 天，HttpOnly）。账号开了两步验证时返回 401 `{ totp_required: true, challenge }`，需再调 `POST /api/panel/login/totp`（见「两步验证」）。`POST /api/panel/logout` 撤销。`GET /api/panel/me` → `{ user, role, views, capabilities, version }`。`GET/PUT /onboarding` 为首配进度（见「引导」）。

管理台前端固定 `credentials: include`。页面与 API **不同源** 时，须在 API 侧配置受信 Origin：`PANEL_CORS_ORIGINS`（空格或逗号分隔，如 `https://panel.example.com`）和/或 `PUBLIC_BASE_URL` 的 origin。匹配时响应回显该 `Origin`、`Access-Control-Allow-Credentials: true` 与 `Vary: Origin`；未列入的 Origin 仍为 `Access-Control-Allow-Origin: *` 且**不带** credentials（浏览器会拒绝跨源 Cookie 登录）。预检与 JSON/SSE 共用同一 methods/headers 列表（含 `PATCH`）。

`/admin/*` 仅 master / admin 角色。恢复备份期间协议口 503。

## 升级维护

沿用面板升级权限。`GET /api/panel/version` 的 `data.maintenance` 包含 `mode`（`off`、`manual`、`upgrade`）、`message`、`in_flight`、`busy_slots`、`timed_out` 和 `bluegreen`。在途数只统计模型入口，包含正在发送的流式响应。`timed_out` 为真时，`busy_slots` 保留超时当时的槽位。

手动开启时向 `POST /api/panel/update` 提交 `{"confirm":true,"maintenance":"enable","message":"系统维护中，请稍后重试"}`。关闭用 `{"confirm":true,"maintenance":"disable"}`。提示最多 200 个字符，留空使用默认提示。正常一键升级请求也可以带 `message`。自动排空和验证期间普通手动操作返回 `409 maintenance_failed`。

管理员人工核实后可向同一接口提交 `{"confirm":true,"maintenance":"force_resume","force_confirm":true}`。服务端重新查询升级助手。助手已结束或失败，或状态未知且 `data.maintenance.lease_expired` 为真时可强制放行。助手仍在运行时拒绝。详见[升级流程](DEPLOY.md#面板一键升级与维护模式)。

## RBAC

| 角色 | 页面 | 能力 |
|------|------|------|
| `user` | 虚拟机 / 代理池 / 密钥 / 计费 / 日志 | 只管自己的 VM、代理、key；自建配额 `vm_create_quota` 0–100；不能调度平台池 |
| `super` | 总览 / 集群 / 用量 / 日志 + 虚拟机 | 读 VM + 拨调度 / 清冷却；集群只读节点列表 |
| `admin` | 全部 | `*`。可管理用户 VM，但 admin/master **未 pin** 的 `/v1` 只打未分配平台池 |

环境变量 `VM2API_ADMIN_USER` / `VM2API_ADMIN_PASSWORD` 只在库里还没有同名用户时灌进第一个 admin；之后以 SQLite `users` 为准，面板「用户」页可增删改、改密码。密码 scrypt。不能删/停用最后一个 admin。

`vms/*.json` 的 `owner_user_id` / `origin`（`platform` \| `admin_assigned` \| `user_created`）是属主 SSOT。`PATCH /vms/:id/owner` 仅 admin。自建 VM 不能收回进平台池。

## 两步验证

可选的 TOTP（RFC 6238：SHA1 / 6 位 / 30 秒 / 前后各容 1 步漂移），**所有角色各自可选开启**，只影响面板登录，API 密钥调用不受影响。状态按用户名存在 SQLite `settings` 键 `panel_2fa:<username>`（小写，与 `users` 表的大小写无关比较一致），没有新表或新列。密钥与恢复码哈希经 `db/secure.mjs`，设了 `VM2API_DB_SECRET` 即为 AES-256-GCM 落盘；轮换过密钥导致无法解密时登录**失败关闭**（500 `totp_secret_unreadable`），不会退化成只要密码。

登录两步：

| 方法 | 路径 | 说明 |
|------|------|------|
| POST | `/login` | `{ username, password, code? }`。密码对但缺第二因素 → 401 `{ ok:false, totp_required:true, challenge, expires_in:300, error:{ code:"totp_required" } }`，**不发**会话。直接带 `code` 可一次完成。 |
| POST | `/login/totp` | `{ challenge, code }` → 同 `/login` 的成功体。`code` 接受 6 位动态码或一次性恢复码。challenge 是对 `{用户名, 到期}` 的 HMAC 签名（密钥存 `settings` 键 `panel_2fa_challenge_secret`），无服务端会话、重启和多进程都可验；篡改 401 `totp_challenge_invalid`，超时 401 `totp_challenge_expired`。第二步会重读账号，期间被改角色或停用以最新为准（停用 403 `user_disabled`）。 |

自助管理（需面板会话，master API key 不是账号故 403 `panel_session_required`；排在 RBAC 门禁之前，所以 `user` / `super` 也能管自己的）：

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/2fa` | `{ enabled, pending, confirmed_at, recovery_total, recovery_remaining, digits, period }`。`pending` = 已生成密钥但未确认，此时登录**不拦**。 |
| POST | `/2fa/setup` | `{ password }` → `{ secret, uri, digits, period, algorithm }`。`uri` 是 `otpauth://totp/...`。密钥此时未生效，放弃绑定不影响现有登录方式。 |
| POST | `/2fa/enable` | `{ code }` → 状态 + `recovery_codes[10]`（`XXXXX-XXXXX`，**仅此一次返回**，库里只存哈希）。开启后该账号的其它会话被登出。 |
| POST | `/2fa/disable` | `{ password, code }` → 清除密钥与恢复码。 |
| POST | `/2fa/recovery` | `{ password }` → 新的 `recovery_codes[10]`，旧的全部失效。 |

改动第二因素一律要求重新验证密码（`password_required` / `password_invalid`）。

管理员兜底：`DELETE /users/:id/2fa` 仅 admin，清掉目标账号的密钥与恢复码（下次登录只要密码）并登出其会话，用于用户同时丢失验证器与恢复码。`GET /users` 每项附 `two_factor`。

防滥用：同一验证码不能复用——通过记录已用时间步实现，窗口内重放返回 400 `totp_code_reused`；恢复码用后标记失效。验证码连续错 5 次锁 15 分钟（429 `totp_too_many_attempts`，进程内计数）。

## 引导

所有已登录角色与 master API key 可调，不是公开接口。状态按用户名存在 SQLite `settings` 键 `onboarding_state`；master key（`apiKeyKind=master`）键为 `__master__`。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/onboarding` | `{ user, role, status, updated_at, needs_welcome, base_url, steps[{id,done}], done_count, total }`。缺记录 `status=pending`。`needs_welcome = status === 'pending' && (total === 0 \|\| done_count < total)`，前端不要重算。`base_url` 只在设置了 `PUBLIC_BASE_URL` 时返回（去尾 `/`），否则 `null`，前端用浏览器当前 origin。步骤只含 `id`/`done`，文案与链接由前端按 id 渲染。 |
| PUT | `/onboarding` | `{ action: "complete" \| "dismiss" \| "reset" }` → 200 同 GET。其它 action 400 `{ ok:false, error:{ code:"invalid_action", message } }`。`complete`/`dismiss` 写入标记；`reset` 删除该用户记录（回到 pending）。管理员还可传 `{ action: "profile", mode: "personal" \| "relay" }` 选使用模式，会改闸线、每分钟请求数、风控开关、新密钥的默认并发，以及 `capacity_defaults` 里 Claude、GPT 各套餐的 `max_concurrency`（`personal` 设 256，`relay` 恢复标准值）；单独设过上限的账号不变。 |

步骤按角色裁剪（顺序固定），完成态复用现有列表的属主裁剪（`/vms`、`/proxies`、`/api-keys`、`/request-logs/stats`）：

| id | admin | user | super | 完成条件 |
|---|---|---|---|---|
| `admin_password` | ✓ | | | 环境密码不是默认 `123456`，或 env 管理员已在 `users` 表 |
| `egress` | ✓ | ✓ | | 可见代理 ≥ 1（`px-local` 计入） |
| `slot_account` | ✓ | ✓ | | 可见槽 `has_token` ≥ 1 |
| `schedulable` | ✓ | ✓ | ✓ | 可见槽 `has_token && schedulable` ≥ 1 |
| `api_key` | ✓ | ✓ | | 可见未删且 `status=active` 的协议密钥 ≥ 1 |
| `first_request` | ✓ | ✓ | ✓ | 可见 usage_logs 中 ≥ 1 条 2xx |


## 用户

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/users` | 列表（含 `vm_create_quota`、`concurrency`） |
| POST | `/users` | `{ username, password, role, enabled, vm_create_quota?, concurrency? }` |
| PATCH | `/users/:id` | 改角色/密码/启用/配额/并发；改密会撤销该用户其它会话 |
| DELETE | `/users/:id` | 软删除用户、清除两步验证配置并撤销会话；将其 `admin_assigned` VM 收回平台池，保留调度开关与额度冷却；`user_created` VM 保持原归属，不自动转入平台池 |
| PATCH | `/vms/:id/owner` | admin：`{ user_id }` 分配，`{ user_id: null }` 收回（仅 `admin_assigned`） |
| GET | `/billing` | 用户计费汇总。`from`/`until`/`group_by=vm|key`。user 隐式只看自己；admin 可 `user_id=` |

启动时会修复旧版本遗留的已删除用户 VM 归属：仅收回 `admin_assigned`（旧记录未写 `origin` 时按已有归属规则推断），不收回租户自建 VM、停用用户或无用户记录的 VM。修改经 `vms/*.json` 写入并同步到 SQLite，不重启槽位。


用户名 `^[a-zA-Z][a-zA-Z0-9._-]{1,31}$`，密码 8–128。`vm_create_quota` 整数 0–100，默认 0。`concurrency` 是该用户所有 key 同时在途请求的合计上限，整数 0–1000（0 表示不限），默认 5，越界或非整数回 400 `invalid_concurrency`；admin 的 key 不受此限。

## 总览 / 槽位

VM 列表、详情和创建响应可同时返回 `display_slot_code` 和 `display_slot_seq`。例如 Claude 的 `vm-70` 显示为 `vm-a-70`，Codex 显示为 `vm-c-70`。两项缺一时沿用 `slot_code` 和 `slot_seq`。Gemini 仍用 `g-NN`。显示号和原号可能分别指向不同槽，也可能同号，筛选和写操作请传实际 `id`。

日志可在 `vmCode` 旁返回 `displayVmCode`，筛选选项可在 `code` 旁返回 `displayCode`。生命周期和事件保留记录的 `slot_code`，能核对到当前凭证时另附 `display_slot_code`。不能确认归属的历史记录不补当前号。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/dashboard` | 总览：健康、KPI、`proxy_pool`、`ops`（近 1h SLA/TTFT）、`billing`。`summary` 的请求数、Token、缓存与费用都是 `usage_logs` 累计；用量查询失败时这些字段、`billing` 为 `null`，近 1h 查询失败时 `ops` 为 `null` |
| GET | `/vms` | 列表（`has_token`、`cred_status`、`proxy_configured`、`can_import_credential`、`account_tier`、`schedule_level`、`schedule_level_mode`、`worker_credential`、Fable 轨；Codex 槽另带脱敏 `computer_profile` 与 `codex_kernel` 状态，用 ChatGPT 登录（SIWC）上号的槽另带 `siwc`，见「[SIWC 上号](#siwc-上号)」；Claude 行 `seats_used` / `seats_max` / `seat_sessions` / `queue_depth` / `inflight`）。`seats_used` 只数正在执行的主会话（含有子代理在执行的），排队的请求不计入；请求结束即释放，粘性 TTL 不占槽，重启后空闲会话也不占位；`seat_sessions` 是 `{ index, session_id, state, inflight, held_until }[]`，`state` 为 `active`（正在执行）或 `occupied`（只有排队的请求，不占位）。`held` 和非空的 `held_until` 只出现在 OpenAI 行的 `sessions.items` 里，表示空闲会话还在活跃对话窗口内；Claude 行不会出现。`queue_depth` 只数必须等这台 VM 的请求：同一会话里排在后面的请求，以及账号池里没有别的 VM 能接的请求。响应另带 `pool_queue: { global_queue_depth, queue_max }`：前者是各账号池排队请求数之和，后者是各池排队上限里最大的一个。`availability.key` 取值 `ok` / `drain` / `quota` / `cool` / `rest` / `off` / `bad` / `none`，`drain` = 临近闸线（仍接单），`rest` = 工作时段外休息中 |
| GET | `/vms/create-options` | 创建默认规格、本机 KVM 探测和 `crag_supported`（本机 Linux amd64 能力，不表示可信包已下载）。 |
| POST | `/vms/create` | `runtime_type` 支持 `"docker"` / `"kvm"` / `"host"`。OpenAI/Codex 槽默认 `runtime_type: "host"`（宿主机 Rust 内核，不创建容器、跳过 `kernel`/`machine`/节点放置校验，经 `kin-computer` 生成 Linux `x86_64` 物理档案 `data/computers/<id>/computer-profile.json` 并在响应返回脱敏 `computer_profile`），不接受 `dataplane`。Anthropic/Claude 槽仍限 `"docker"` / `"kvm"`，`kernel` 为客体系统，可选 `dataplane: "wrap"`（默认）或 `"crag"`（v2）；受支持的目标预装两套内核，包括 `start: false`，缺包返回 `409` 而不创建记录，选 CRAG 但无有效授权时仅创建停机槽并返回 `start_error` 提示先授权，不支持的目标显式选 CRAG 返回 `409 crag_v2_unsupported_placement`。 |
| GET | `/vms/:id/package` | 仅 admin/master（响应头 `Cache-Control: no-store`）。导出无状态 v2 `vm2api-vm-package` JSON（不含 `vm.id` / `slot_code` / `proxy.id` / `account_key`），含邮箱、订阅元数据、SOCKS5/HTTP 代理及完整环境指纹（Docker/KVM `fingerprint` / `machine_profile` / `machine` / `guest_machine_id` / `computer_files` / `claude_profile`；宿主机 Codex `computer_profile` / `system_files` / `identity_json`）。 |
| PUT | `/vms/:id/package` | 覆写现有本机槽位（最大 2 MiB，支持裸包或 `{ package, proxy_id? }`，兼容 v1/v2），保留/恢复环境指纹、代理与凭证；跨平台或 Gemini 包返回 `409 credential_kind_mismatch`。 |
| POST | `/vms/package` | 导入完整 JSON 包并创建新槽位（最大 2 MiB，支持裸包或 `{ package, proxy_id?, auto_allocate_proxy?, stateless?, start?, owner_user_id?, supplier*? }`）。无状态 v2 包与外部集成调用按顺序分配新 `vm-XX`；若包为 Gemini 平台则自动路由至 `POST /gemini/package`（仅 admin）。 |
| GET | `/gemini/environments/:id/package` | 仅 admin/master（`Cache-Control: no-store`）。导出 Gemini 无状态 v2 完整包（OAuth / API Key / 未验证均支持，含 `computer_profile`、`system_files`、`identity_json`、代理与凭据，不含 `env.id` / `slot` / `slot_code` / `proxy_id` / `env_id` / `seed_id`）。 |
| POST | `/gemini/package` | 仅 admin/master（最大 2 MiB）。导入 Gemini 无状态 v2 完整包，恢复原环境指纹与 `installation_id`，支持 `proxy_id` 覆盖 / 内联 SOCKS5 或 HTTP 代理（拒 `local`/IPv6/回环）/ `auto_allocate_proxy`，顺序分配 `g-XX` 槽位并返回 `201 { platform: "gemini", environment, fingerprint_preserved, proxy_created }`。 |
| GET | `/pool/stream` | SSE。`event: seats`：`{ seats: { [vmId]: { seats_used, seats_max, queue_depth, inflight, effective_max_concurrency, sticky_overflow, sticky_overflow_usable, sticky_overflow_limit, sessions } }, codex_seats, gemini_seats, global_queue_depth, queue_max, ts }`。`codex_seats` 和 `gemini_seats` 与 `seats` 同形，Google 账号的同时请求数上限是 `seats_max`，没有 `effective_max_concurrency`。`sessions` 与列表的 `seat_sessions` 同形；缺席的 VM 表示空闲；每次请求开始/结束都会推，有人在看时另外每秒推一次，所以上限变化不用等下一个请求。`event: proxy`：`{ proxies: { [vmId]: { id, status, enabled, blocked_reason, latency_ms, last_error, last_probe_at } }, ts }`，每次探测或代理状态变化推送。两类帧都按 250ms 节流，租户只收到自己 VM 的条目 |
| GET | `/vms/:id` | 详情 + 调度等级 + 代理健康 + `billing.today/window_5h/window_7d/prev_window_5h/prev_window_7d/window_5h_projection/by_model/usage_stats`（`usage_stats` = 近 30 个上海自然日的按日用量 + 模型 / 入站路径排名，日界同 `billing.today`；`prev_window_*` 与 `window_5h_projection` 见下） + `account.runtime_window`；Codex 槽另附脱敏 `computer_profile` 与 `codex_kernel`（`mode: "shared" \| "per-slot"`、`abi`、`registry_state`、`accounts`、`account_health`） |
| PATCH | `/vms/:id` | 热改并发/RPM、OpenAI 会话上限、Claude 会话占位/配额、模型白名单、槽策略、Claude `schedule_level`、`weight`（Codex 选槽权重 1–100，`null` 回默认 1）、`active_hours`、`timezone`、`name` 或 `id`。`name` 是 1–80 字符的面板显示名，不改编号。单独提交不同的 `id` 才改编号：槽必须已关机、在本机、且没有在飞请求；会移动 `vms/<id>` 与记录，并改写活跃指针、池成员、密钥允许列表和账号归属。运行中、远程节点、编号冲突或容器仍在跑时拒绝。历史请求日志保留旧编号。在线设备授权绑定旧编号，改号后需重新激活。`timezone` 为任意有效 IANA 名称，会钉住该槽（后续绑定不覆盖）；`timezone_follow_proxy: true` 重新跟随已绑代理的出口时区 |
| GET | `/vms/:id/crag-license` | 仅 admin/master，沿用 VM 属主校验。返回 `{license,machine_code}`。在线授权显式初始化/复用本槽设备机器码；离线 `CRAGU1` 通用码不需机器码、不绑本槽，`machine_code` 可为空。`license` 含签名期限、绝对 UTC 生效/到期、公开状态及 `kind: 'online' \| 'offline'`，不回注册码/私钥/解密 key。需要已安装签名加密 native V2 包及 Linux 私有 run 映射 |
| POST | `/vms/:id/crag-license` | `{registration_code}`。管理员同源提交 `CRAGR1`，Authority 区分设备码和宿主订阅码。设备码仅用于本机 Docker；宿主订阅码先兑换统一额度，再按目标槽的载荷绑定，绑定失败不撤销已到账额度。`v1.4.104` 镜像的槽接口只兑换设备码；宿主码须先调用 `/crag-subscription/redeem`。已签发的设备许可和兼容离线码按原规则验签。成功不返回原码，不安装、启动或切换内核。 |
| POST | `/vms/pool-policy` | 批量槽策略。`{ ids: [...] }` 或 `{ all: true }`，可带 `weight`(1–100) / `schedule_level`(1–10 或 `"auto"`) / `max_concurrency`(1–256) / `max_rpm`(0–1000000) / `max_sessions`(0–256)；`null`（或 `""`）取消钉住：weight 回默认 1、schedule_level 回 auto、上限回 tier / 全局默认，语义与逐槽 PATCH 一致。只写 `vms/*.json`、不重建槽详情，100+ 槽一次调用即可（逐个 `PATCH /vms/:id` 每槽约 4s，并发下发会压住控制面）。返回 `{ updated, missing, failed, items: [{ id, weight, schedule_level, max_concurrency, concurrency_override, max_rpm, max_sessions }] }` |
| POST | `/vms/:id/probe` | 槽 SOCKS5 探官方 `/usage` + Fable（Pro 跳过 Fable） |
| POST | `/vms/:id/exit-probe` | 测这个槽真实出口的 IP 与地理（仅 admin）：SOCKS5 槽经代理查；本地代理槽查它所在 VPS 那条本地代理并刷新该行地理。未绑定 502 `proxy_required` |
| POST | `/vms/schedule/hold` | kernel 升级排空。`{ reason? }` 默认 `kernel_update`。只暂停当前可调度槽，`schedule_hold.reason` 为 `maintenance`，`detail.tag` 为请求的 `reason`。等待在途请求归零，最长约 120 秒。排空期间请求被取消或超时（409 `slots_busy`）会自动撤销本批次的暂停。控制面重启会回收中断的批次。服务端排空成功并提交后返回 `{ paused, inflight: 0, drained: true }`，暂停保留到显式恢复，即使成功响应在传输中丢失。 |
| POST | `/vms/schedule/resume` | 与 hold 配对。`{ reason? }` 默认 `kernel_update`，按 `detail.tag` 匹配，返回 `{ restored }`。`reason=maintenance` 也可解除已无运行任务持有的 `slot-runtime:*` 运行时锁。手动关闭调度、其他不可调度原因和内核安装自身的暂停继续生效。`deploy/install.sh upgrade` 在 kernel 同步后调用。 |
| POST | `/vms/:id/schedulable` | 操作员开关 `{ schedulable }`，不改容器。`false` = 调度关；`true` = 调度开，同时清除不可调度。凭证已失效或吊销时开启返回 409 `credential_unavailable`（先重新导入凭证） |
| POST | `/vms/:id/cooldown/clear` | 清账号/模型冷却、粘性钉和 `/usage` 429 旗标；GPT 槽同时清除可恢复的 `codex.extra.codex_limited_until`，再重算调度，重新入池 |
| POST | `/vms/:id/test-chat` | loopback `POST /v1/messages`，master 可钉槽；官方 CC 入站 + 4 块 system。默认 prompt `hello` |
| GET/PUT/DELETE | `/vms/:id/test-schedule` | 每 VM 一条真实对话定时计划，回 `{ schedule }`。PUT 保存结构化调度 `{ enabled?, mode?, auto_renew?, frequency, minute?, time?, weekdays?, timezone, model, prompt, max_tokens?, reasoning_effort? }`（`frequency`=`hourly`/`daily`/`weekly`；`mode`=`test`/`preheat`，`auto_renew` 仅 `preheat` 可为 `true`；服务端内部编译五字段 cron，响应不回 `cron` 字符串）。`enabled` 缺省 `false`；Claude 用 `max_tokens`，Codex 用 `reasoning_effort`。GET/PUT 含最近结果、下次运行时间与运行状态；到点 `runVmTestChat` 并计用量；重启恢复计划但不补跑停机错过；删 VM 时清计划。租户可读写自己槽的计划 |
| GET/PUT | `/test-schedule/default` | 全局默认调度模板（时间结构 + 可选 `mode`/`auto_renew`）。GET 所有已登录角色可读；**PUT 仅 admin/master**（body `{ schedule: { frequency, …, mode?, auto_renew? } }`，非法组合与单槽 PUT 一样 400；`schedule: null` 清除） |
| POST | `/test-schedule/sync` | 覆盖写调度：`{ scope: "all" \| "ids", vm_ids?, schedule, test? }`。**`scope=ids`**：同步 `schedule` 中的时间结构与显式提供的 `mode`/`auto_renew`（未提供则保留槽内原值），**不同步** prompt、模型、token·effort、`enabled`。**`scope=all`** 且带 `test`：另同步 `enabled`、模型/Prompt/token·effort（同类槽）及显式 `test.mode`/`test.auto_renew`；异类槽（Claude↔Codex）仍保留本槽模型与 Prompt，但同步开关、时间与 `mode`/`auto_renew`。无计划槽创建且 `enabled=false`（模型/Prompt 取该槽已有计划或 test-chat 默认）。租户 `scope=all` 仅自己的槽；逐槽权限同 test-schedule |
| POST | `/vms/:id/count-tokens` | Setup Token / Console API Key 经回环 `/v1/messages/count_tokens` 执行本地计数（固定 `local` 本地估算，不发起真实上游请求、不选号、不绑定 sticky、不计费；`count_tokens_mode` 历史值兼容并在保存时归一化为 `local`）。body `{ model, messages, system?, tools? }`。完整 OAuth 仍返回 400 `count_tokens_unsupported`。成功 `{ input_tokens, model, credential_mode, vm_id }`。受 `routing.compatibility.count_tokens` 控制，**默认开**（仅显式设为 `false` 时返回 404 `not_found`，与公开入口同一个开关） |
| POST | `/vms/:id/oauth/refresh` | 只转发 worker `Ensure`，不回 token。SIWC 槽刷新 SIWC 凭证，见「[SIWC 上号](#siwc-上号)」 |
| POST | `/vms/:id/oauth/to-setup-token` | 把当前完整 OAuth 活票改成 Setup Token（保留 refresh/过期）。已是 setup-token 则幂等 |
| POST | `/vms/:id/oauth/generate-auth-url` | CAI / Setup Token PKCE 授权链接；要求绑定可用出口。`claude_code` 返回 409 `native_login_required`，请使用专用终端。Codex 槽同时返回 `state`；传 `batch: true` 时链接有效期由 10 分钟改为 60 分钟。GPT 槽传 `flavor: "siwc"` 用 ChatGPT 登录，见「[SIWC 上号](#siwc-上号)」 |
| POST | `/vms/:id/oauth/exchange-code` | CAI / Setup Token 提交会话 ID 和授权码；导入并同步后才返回成功。Claude Code 的回调由专用终端处理。`flavor: "siwc"` 的 `code` 必须是完整回调地址 |
| POST | `/vms/:id/credentials/sync` | 管理员手动同步 Claude 客户端凭证，成功返回 `{ synced: true }`。无凭证返回 409，同步失败返回 502；不换票、不回传 token，并排除凭证内邮箱字段。远程槽保留节点已轮换凭证、剔除遗留邮箱并修复客户端链接 |
| GET/POST | `/vms/:id/official-cc-bootstrap` | 初装进度 / `{ manual:true }` 再跑 |
| GET/PUT | `/vms/:id/seed-settings` | 播种；面板默认锁定，解锁后改、播种前确认。`settings.json` 可编辑 env（经 `extra_env`）与 `theme`；`autoUpdates`/`grove_enabled` 与 TZ/LANG/LC_ALL、telemetry/bedrock/vertex 等契约 env 只读展示，TZ/LANG 经 PUT `timezone` / `timezone_follow_proxy` / `locale` 写入槽位后再播种，不经 `extra_env`；`claude_setting` 可编辑。`GET ?debug=1` 额外返回 `telemetry_log`（最近 40 行脱敏上传审计，默认不带） |
| POST | `/vms/:id/collect-identity` | guest 采集（locale/tz/`guest_machine_id`、槽内 `/etc/os-release` 的 `VERSION_ID`、系统与架构）；仅用于容器型槽位，宿主机 Codex 槽直接使用 `computer_profile` |
| POST | `/vms/:id/reload` | 重载该槽 worker |
| GET | `/kernels` | 仅 admin/master。返回两种产品 `kernels`（`cli-node` 默认免费、`crag` 签名加密 V2）、本地包的就绪状态、按 VM 的公开 `licenses` 与 `installations`。`install_licenses` 单独报告当前下载包的授权结果。CRAG 的 `release_options` 提供标准发行标签；`payload_tag` 标识可识别的已下载或已安装包。不初始化身份、不签发许可，不返回机器码、注册码或私钥 |
| GET | `/kernels/releases` | 返回近期具备完整附件的公开版本。`cli-node` 使用应用标签 `vX.Y.Z`，`crag` 使用完整载荷标签，不列出 `-legacy` |
| POST | `/kernels/pull` | `{ kernel: "cli-node" \| "crag", tag?: string }`。只更新安装包缓存，不安装、不停 VM。cli-node 接受 `vX.Y.Z`；CRAG 另接受完整 `payload-YYYY.MM.DD-crag-X.Y.Z[-legacy]` 标签。省略 `tag` 拉取最新，CRAG 默认和普通版本号不匹配 `-legacy`。返回 `release.payload_tag`；CRAG 校验受信归档摘要，已固定的发行另校验 manifest 摘要。拉取失败保留当前包 |
| POST | `/kernels/install` | `{ targets: [{ id, kernel: "cli-node" \| "crag", expected_tag?, payload_tag? }] }`。缓存不符时拒绝重装。同一载荷密钥沿用已有许可；同源管理员会话确认指定发行时，后端可为缺少许可的槽自动绑定现有宿主订阅。密钥不符返回 `crag_subscription_migration_required`，不重签、不停槽。逐槽返回安装结果；本地已运行 CRAG 在可验证回滚成功时返回 `rolled_back: true`，集群槽不承诺自动回滚 |
| GET | `/wrap-cli` | kernel / wrap 样本 inspect：`ok, dir, kernel_bin, glibc_shim, wrapper, meta, kernel`。`kernel.source` 为 `configured`（仓内 `KIN_KERNEL_BIN` / `bin/kin-kernel`）或 `sample` |
| POST | `/wrap-cli/make` | `{ glibc_vm? }` 重整 share/wrap-cli；叠上仓内最新 kernel；可从指定槽拷 glibc shim |
| POST | `/wrap-cli/kernel` | 原始 `application/octet-stream` linux amd64 ELF。替换仓内 `bin/kin-kernel` 与 `share/wrap-cli/kin-kernel.bin`。不自动同步槽位 |
| POST | `/wrap-cli/kernel/release` | `{ ids?, restart?, tag? }` 历史兼容接口：下载 GitHub Release 的 `kin-kernel` / `cli-node`（默认 latest；`tag` 必须是 `vX.Y.Z`；已退役的 `cc-node` / `kin-kernel-crag` 仅在历史 tag 存在时可选兼容），校验 linux amd64 ELF 后替换仓内二进制并同步到槽；常规 v1.5 升级请用 `/kernels/pull` + `/kernels/install` 或 `/fleet/reconcile` |
| POST | `/wrap-cli/sync` | `{ ids?, restart? }` 铺到槽 `.kin`（cli-node ELF + **最新** kernel.bin + 包装器）。kernel 优先仓内二进制，不被旧母样本盖回。`restart` 默认 true：有 kernel 字节变化时复制并 rust 槽 bounce kernel。**`restart: false`** 只读对比仓内 kernel 与各槽 `.kin`（含待重启标记），**不** hold 调度、**不**复制、**不**重启；用于升级前判断是否需要动槽 |
| POST | `/vms/:id/wrap-cli/promote` | 从该槽晋升 wrap 文件，不复制凭证/SOCKS。下次 sync 仍优先仓内最新 kernel |
| POST | `/vms/:id/wrap-cli/repair` | 单槽重装 kernel。`{ wrap, kernel }`；wrap 成功时 HTTP 200 |
| POST / GET | `/vms/:id/kernel-switch` | 仅 admin/master。POST `{ dataplane: "crag" \| "wrap", crag_kernel_version?: "v2" \| "" }`，授权及参数预检后返回 202 任务；GET 返回本进程该槽最近任务或 `null`。任务含 `id,vm_id,dataplane,crag_kernel_version,status,started_at,finished_at,error`，`status` 为 `running` / `succeeded` / `failed`，失败 `error={code,message}`。同槽进行中再次提交回 409 `kernel_switch_in_progress`；202 不表示已切换成功 |
| POST | `/vms/:id/start` · `/stop` | 容器生命周期。运行中容器除非显式 recreate，禁止 `docker rm -f` |
| GET | `/vms/:id/diagnose` | 只读检查凭证、出口、容器、所选内核和自动恢复状态；CRAG 满载进程池不要求常驻 `cli_pid`，返回忙碌而非故障 |
| POST | `/vms/:id/recover` | 按当前选择的 cli-node / CRAG 执行排空 → 关机 → 开机 → 就绪诊断；仅完整成功后清除请求熔断。授权错误在停机前拒绝；启动失败保留故障与不可调度原因 |
| POST | `/vms/:id/activate` | 写入 `vms/active.json` 与 DB `active_vm`；列表/详情 `vm.active === true` 表示当前指针。管理台表格、机架、详情与行菜单可切换 |
| POST | `/vms/:id/reset` | 销毁容器与家目录，再按原槽位重建（保留 ID/代理/种子；凭证清空） |
| POST | `/vms/:id/reset-fingerprint` | 容器槽位硬件指纹重置 |
| POST | `/vms/:id/fingerprint/reset` | 仅 admin、限 Codex 槽（非 Codex 返回 400 `codex_slot_only`）。递增 `fingerprint_rev` 重建 Linux `x86_64` 物理档案并轮换 `installation_id`（不保留旧值），同步 `vm.device_id` / `vm.codex.installation_id` 并强制 upsert 到宿主机 Codex 内核。可选 body `{ geo? }`；返回 `{ ok: true, computer_profile, vm }` |
| POST | `/vms/:id/migrate-host` | 仅 admin、限 Codex 槽（非 Codex 返回 400 `codex_slot_only`）。将存量 `docker`/`kvm` Codex 槽迁移为 `runtime.type: "host"`：停并清理空壳容器，保留原有凭据、代理、统计与 `installation_id`，生成/补齐 `computer_profile` 并注册到宿主机 Codex 内核。已是 `host` 时幂等返回 `already_host: true`。返回 `{ ok: true, already_host, migrated_from, container_removed, computer_profile, vm }` |
| POST | `/vms/:id/allocate-proxy` | 从池分配 SOCKS5 |
| POST | `/vms/:id/update-claude-code` | 410，`claude_cli_removed` |
| DELETE | `/vms/:id` | 多槽时不能删仍占 `active.json` 的槽（409 `switch active first`）；管理台删除确认可在有健康可调度候选时先 `activate` 再删。只解绑本槽代理。成功返回 `{ deleted, reclaim_pending? }`；`reclaim_pending: true` 表示槽已删除，但其 CRAG 订阅绑定仍待回收确认 |
| POST | `/vms/create` | 种子 VM + Claude Code home；依赖私有 `kin-computer`。未安装返回 400 `computer_service_missing`，身份生成失败返回 400 `computer_create_failed`。Docker 槽可在 `machine` 里可选传 `docker_cpus`（见下）；Claude 槽可传 `desktop: true` 同时启用伴生浏览器桌面 |
| POST | `/vms/import` | sessionKey 导入（必须已有 VM+代理）。Codex 槽可传 `skip_existing: true`：账号已在别的槽时返回 409 `account_exists`，`data.existing` 为 `{ id, name }`，且不消耗 refresh_token；`/vms/:id/oauth/exchange-code` 同样支持 |
| POST | `/codex/batch/preview` | 仅 admin。`{ files: [{ name, text }] }`，识别其中的 Codex 账号，只读、不换票；最多 200 个，超出返回 400 `too_many_accounts`。返回 `items[]`：`source`（文件序号）、`pointer`（账号在文件里的 JSON Pointer）、`status`（`ready` / `exists` / `duplicate` / `invalid`）、`message`、`email`，不含令牌 |
| GET | `/codex/batch/capacity` | 仅 admin。`?proxy_id=` 可选。返回 `{ max, available, message }`：还能新建多少个本机 Codex 槽，取出口空位、共享内核账号上限和节点内存三者的最小值，`message` 说明卡在哪一项 |
| POST | `/vms/:id/shell-ticket` | 管理员获取 30 秒单次票据和 `cli_bin`。`{login:true}` 申请专用登录终端，要求绑定可用出口 |
| WS | `/vms/:id/shell?ticket=&cols=&rows=` | 运维票据打开槽内 shell；登录票据须附 `login=1`，只运行包内原生 `claude auth login`。输入 `{"t":"d","d":"…"}`，尺寸 `{"t":"r","c":列,"r":行}`；二进制帧为终端输出，文本帧为 `exit` / `error`。远端槽缺少 Claude Code 且自动补推未成功时，`error` 帧带 `reason`：`remote_push_failed`（SSH/SFTP 推送失败）、`crag_package_missing_for_arch`（控制面缺该架构的包）、`crag_package_invalid`（控制面的包损坏或校验失败）、`remote_cli_still_missing`（已推送但仍不可用）、`active_crag_slot_protected`（槽正用 CRAG 推理，不覆盖）、`slot_changed`（槽已迁移、重建或删除，或节点上的目录属于另一代槽）。读取槽记录失败、该槽不支持推送、连不上 Docker 等情况可能没有 `reason`，此时按 `error` 帧的错误文字处理。保存并同步成功后登录会话发送 `{"t":"login","ok":true,"official_cc_bootstrap":…}`，不返回 token |
| GET | `/vms/:id/desktop` | 伴生浏览器桌面状态 `{enabled, supported, state: running\|stale\|absent\|unsupported, image, container}`（见 [slot-desktop.md](slot-desktop.md)） |
| POST | `/vms/:id/desktop` | `{enabled: boolean}` 开关伴生桌面；开启时槽在运行即拉起，未运行返回 `state: pending_slot_start`，下次启动槽时自动拉起。关闭只删容器，保留浏览器资料卷 |
| POST | `/vms/:id/desktop-ticket` | 管理员获取 30 秒单次票据；先确保伴生容器跟上槽位当前网络命名空间 |
| WS | `/vms/:id/desktop/ws?ticket=` | 二进制帧双向透传 RFB（noVNC 直连，无 websockify），子协议可选 `binary` |
| GET | `/vms/fleet-status` | 全槽更新状态 |
| POST | `/vms/fleet-update` | 全槽 roll / 采集；`action=telemetry` 更新槽内原生遥测策略（`cli-node` 原生遥测，已无独立 Go 遥测服务），不重建 VM |
| POST | `/vms/reconcile-fingerprints` | 用官方 `~/.claude.json` 对齐指纹 |
| POST | `/probe` | 全量额度探测 |
| GET/POST | `/health-probe` | 读/跑官方 hello 健康探测缓存 |
| GET | `/usage` | 用量汇总（含缓存 token、官方价；账号行 `credential_mode` = `oauth` / `setup-token` / `official-setup-token` / `apikey`） |
| GET | `/models` | 策略目录（不 hop worker） |
| GET | `/oauth` | 全槽脱敏 credential |

`/wrap` 仅展示 cli-node 默认内核与需注册码授权的 CRAG。每台 VM 可独立选择后安装；「全部重装并停用」先展示明确范围，再按各 VM 选择逐槽处理并显示结果。CRAG 可直接在行内打开授权管理；VM 详情「运维 → 推理内核」的既有授权入口仍可用。激活授权与安装是两个独立动作，不隐式开机。

集群详情的一键切核通过上述异步任务等待真实完成：运行槽沿用排空、授权校验、规范 VM 锁及所选运行时就绪检查；关机槽只保存选择，不开机。失败后即使选择已经写成目标内核，运行槽仍可重试相同选择以修复 `runtime_start_failed`；其他不可调度原因及人工调度关闭不因此清除。任务只保留在控制面进程内，查询中的运行任务因控制面重启而消失时，页面提示核对 VM 状态，不把任务消失视为成功或自动重新提交。

离线 `CRAGU1` 一次写入安装级授权，并把同一正式状态复制到每个本地槽和每台集群机器的 `registration.code`。不按 VM 槽或机器核销。在线 `CRAGL1` 仍只绑定本槽设备，已有在线授权不会被通用码覆盖。响应里的 `license.scope` 为 `kernel`（离线）或 `device`（在线）。

拉取与安装分离：拉取失败保留旧包，安装包就绪不代表服务已启动。默认内核不依赖 `cc-node`（已退役）或 legacy CRAG。注册码无效、过期或包未就绪时不停止该槽；停用后的复制/配置失败仍保持 stopped 并返回 `stopped:true`。凭据、授权设备密钥、指纹和工作数据保留；后续需显式启动。若停止状态写入失败，保留本次安装器的安全暂停，修复存储后成功重装、启动或恢复服务才清除；不会清除无关维护暂停。

该重装入口支持本机和集群 Linux Docker/KVM Claude 槽；原生 macOS 和 Codex 目标明确拒绝且不停止服务，不伪装成已安装。本机 KVM 的旧临时授权挂载若不具备管理标记，需要完整停止并重新启动槽位后迁移，单独重启内核不足以清理；详见 [CRAG KVM 部署与内核更换](crag-kvm.md)。

新安装与既有 PATCH/槽策略、同步、数据面切换、Release 同步及单槽修复共用同一记录锁；多槽操作在接收时固定目标并按稳定顺序加锁。其他页面的并发重装不能在安装器停止服务后穿插复制或自动重启；`restart:false` 仍只读检查。

运行中槽位通过 PATCH、槽策略或 `/dataplane` 切核时，会先加入独立维护暂停并等待在途请求归零，同时暂停并排空该槽的看门狗操作。cli-node ↔ CRAG 双向切换重建需要变更创建参数的容器；容器已启动不等于内核就绪，`rust_ok:false` 仍视为失败。成功切核 / 重装重置该账号的请求熔断及内核恢复预算；失败不抹除故障。维护结束仅清除本次暂停，保留操作员调度关及其他出口 / 维护暂停。`restart:false` 的检查行为不变。

切回 cli-node 时，H2 宿主订阅绑定须在确认该槽物理停止后回收，回收确认后才启动标准内核。回收失败会返回错误并保留停止状态。单独恢复订阅同步不会启动槽位；确认回收后可显式启动，或通过内核页重装恢复运行。H1 尚不支持回收；切核可以完成，但返回 `reclaim_pending: true`，不会宣称额度已释放。该字段位于单槽 PATCH 的 `data`、异步 `kernel-switch` 任务，以及 `/kernels/install`、槽策略和 `/dataplane` 的逐槽结果中。H1 切核的待回收绑定不属于已删除队列；启用 H2 回收后，可在内核页重装 cli-node 完成释放。

`/vms`、`/vms/:id`、`/usage` 的账号行带窗口估算 `estimate_5h` / `estimate_7d` / `estimate_fable`（Fable 只在有 `7d_oi` 窗口的 Claude 号上非空）和 `window_fable_cost`。结构：`{ status, spent_usd, total_usd, remaining_usd, total_tokens, used_ratio }`。总量 = 窗口内官方费用 ÷ 已用比例，按官方价算，不乘分组倍率。`status` 不是 `ok` 时 `total_usd` / `remaining_usd` 为 `null`：`no_data`（无用量读数）、`no_reset`（无重置时间或已过期）、`log_gap`（日志没覆盖窗口起点，或已用比例动了但网关内无花费）、`low_usage`（已用 < 5%）、`unpriced`（窗口内有未定价请求）。token 字段 `total_tokens` / `today_tokens` / `window_*_tokens` 都是输入 + 输出 + 缓存读 + 缓存写，每类只算一次。

`/vms/:id` 的 `billing.prev_window_5h` / `prev_window_7d` 是上一个已结束的额度窗口：`{ start, end, used_ratio, requests, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, total_cost, tokens, unpriced, … }`。`used_ratio`（0–1）是窗口结束前最后一次读到的已用比例；花费按 `[start, end)` 从请求日志汇总，官方价。窗口归档在每次额度写入时进行（Claude 存 accounts `extra.window_history`，GPT 存 `vm.codex.window_history`）：新读数的重置时间比当前窗口晚出半个窗口以上，或重置时间后移且已用比例下降超过 2 个百分点（重置券），就把旧窗口归档。上线后第一次翻转前为 `null`。`billing.window_5h_projection` = `{ source, total_usd, remaining_usd }`：`estimate_5h` 为 `ok` 时 `source: 'current'`；否则用上个 5H 窗口的「花费 ÷ 结束时已用」当总额度，`source: 'previous'`，剩余 = 总额度 − 本窗口花费。上个窗口已用 < 5%、有未定价请求、或日志没覆盖其起点时三项都为 `null`。

`cred_status`：`无凭证` / `可用` / `5h 警告` / `5h 限制` / `7d 警告` / `7d 限制` / `普通限制` / `不可用` / `被吊销` / `探测失败`。Fable 不可用 / 7d_oi / 家族冷却不抬账号级限制。等级：官方 `/usage` 有 Fable 模型或真实 7d_oi = Max；无 Fable 的 `plan_denied` = Pro。落盘 pro 不能盖掉 usage 里的 Fable。

`account.runtime_window`：`rate_limited_at` / `rate_limit_reset_at` / `overload_until` / `session_window_start|end|status`。

`schedule_level` 是当前有效调度等级，范围 1–10；`schedule_level_mode` 为 `manual` 或 `auto`。`PATCH {"schedule_level": 1..10}` 写入手动等级，`null` 或 `"auto"` 清除手动值。Claude 和 Codex 的自动模式按各自 7D 重置剩余时间滚动分档：不足 24h 为 7，之后每 24h 降一级，144h 及以上或无有效重置时间为 1。有效的会话绑定优先，调高其它 VM 的等级或权重不会迁移续轮。新分配和失去粘性后的换槽先比较可承接请求的 VM 的等级；设备和父会话亲和、Claude 的 `balanced` / `fill`、Codex 的 `weight` 和选槽策略只在同级内生效。显式指定的 VM、仍在使用的 Claude 会话占位及绑定原 VM 的 `previous_response_id` 不重新选槽。整池改等级或权重用 `POST /vms/pool-policy`（只写记录，不重建槽详情）。

### OpenAI 降级受限与生图

`PUT /api/panel/plugins/openai-degraded` 的 `config.restrict_images_on_degraded` 是布尔值，默认 `false`。插件启用且设为 `true` 时，已受限的 Codex 槽位暂停文本和生图请求，保留管理员诊断和恢复探针。仅记录降级、未受限的槽位不受此开关影响。关闭开关或停用插件后，已受限槽位恢复原有的生图豁免。

受限槽的 `image_key_available` 表示降级限制是否放行生图。同池其他账号仍按原有规则排队、等待冷却恢复或报告每日生图限额。当前池仅剩暂停生图的账号时，不转入备用池，但仍尝试密钥显式授权的其他路由。若最终仅因暂停生图而无可用账号，返回 `503 openai_degraded_images_paused`，不扣费。

自动受限的槽位在同一轮通过音频和答题复测后解除限制。若 `recovery_warmup_concurrency` 大于 0，恢复后按它和原并发上限的较小值运行 `recovery_warmup_hours` 小时，随后自动回到原并发。整个过程不修改 `schedulable` 或 `max_concurrency`。

### Anthropic 思考签名加密插件

内置插件 ID 为 `anthropic-thinking-signature`（仅管理员可访问），复用 `/api/panel/plugins` 动态路由：

- `GET /api/panel/plugins/anthropic-thinking-signature`：返回插件配置（`active_key_id`、`strip_unencrypted_inbound`、`key_rotated_at`）及实时状态 `stats`：
  - `status`：`active` / `disabled` / `key_missing`
  - `effective_enabled`、`algorithm`（`AES-256-GCM`）、`envelope_version`（`v2sig1`）、`nonce_scheme`（`64b-epoch-32b-counter`）、`key_storage`
  - `active_key` / `retired_keys`：仅含 `key_id`、`fingerprint_sha256`、`created_at`（及 `retired_at`），绝不返回任何密钥材料
  - `routing_compat`：当前 `preserve_thinking_signatures`、`preserve_thinking_signatures_on_switch`、`thinking_signature_pool_enabled` 状态
  - `today`：当日（`Asia/Shanghai` `UTC+8`）统计快照，含思考维度（`outbound_thinking_responses`、`outbound_thinking_blocks`、`outbound_redacted_thinking_blocks`、`inbound_thinking_requests`、`inbound_thinking_blocks`）、签名维度（`outbound_signatures`、`inbound_encrypted_signatures`、`inbound_plaintext_signatures`）与加解密维度（`encrypted_count`、`encrypted_stream_count`、`encrypted_non_stream_count`、`decrypted_count`、`decrypted_active_key_count`、`decrypted_retired_key_count`、`decrypt_failed_count`、`plaintext_passthrough_count`、`plaintext_stripped_count`、`plain_signature_bytes`、`encrypted_signature_bytes`、`last_encrypt_at_ms`、`last_decrypt_at_ms`、`last_op_duration_ns`）
  - `last_self_test`：最近一次无损往返自检报告
- `PUT /api/panel/plugins/anthropic-thinking-signature`：
  - 支持 `{ enabled?: boolean, strip_unencrypted_inbound?: boolean }` 更新开关与入站策略；首次开启且本机从未初始化密钥时自动生成首把本地 256-bit 密钥；若数据库已记录 `active_key_id` 但本机缺失对应密钥文件，返回 `409 thinking_sig_key_missing`
  - 支持 `{ action: "generate_key" | "rotate_key" | "prune_retired_keys" }` 管理本地密钥环（平滑轮换保留最近 3 把旧密钥）
- `POST /api/panel/plugins/anthropic-thinking-signature/run`：执行一次本机无损往返 + 篡改拦截自检并返回 `{ plugin_id, report }`（不污染当日真实流量计数）。
- `POST /api/panel/plugins/anthropic-thinking-signature/recover`：返回 `400 unsupported`。

### 调度状态（四态）

列表与详情的 `schedule_state` 只有四个值，调度与面板读同一个判定（`src/lib/pool/schedule-state.mjs`）：

| `schedule_state` | 含义 | 怎么恢复 |
|------------------|------|----------|
| `on` | 调度开 | — |
| `off` | 调度关，只由操作员写（`schedule_off`；关机为 `schedule_off_reason: "stopped"`） | 操作员调度开（关机的槽开机即恢复） |
| `unschedulable` | 不可调度：确定性错误，`unschedulable_reason` / `unschedulable_text` / `unschedulable_detail` | 只能人工：调度开、导入凭证、改绑代理、「恢复服务」成功 |
| `restricted` | 受限：额度、429、闸线、鉴权冷却、熔断、过载、代理异常、节点 / 内核故障、维护、休息时段、会话占位已满 | 条件消失自动恢复 |

不可调度原因：`no_credential`、`oauth_revoked`、`oauth_invalid_grant`、`oauth_no_refresh`、`oauth_cleared`、`oauth_expired`、`credential_refresh_failed`、`credential_blocked`、`organization_disabled`、`account_verification`、`proxy_required`、`proxy_desynced`、`runtime_start_failed`、`legacy_unknown`（迁移时认不出的旧原因，需人工确认）。后台刷新、探活、worker 有票都不会开回不可调度；唯一例外是 `no_credential` / `oauth_cleared` 在磁盘上出现凭证后自动解除。

受限另带 `restriction_text`（文案）、`restriction_scope` 与 `restriction_soft`：

- `restriction_scope: "new_session"`：只拦新会话，已入座会话照常（`seats_full` 会话占位已满、`sessions_full` GPT 窗口已满、`gate_5h_draining` / `gate_7d_draining` 临近闸线、`daily_session_limit` 今日新会话上限）。
- `restriction_soft: true`：全池没有 `on` 的槽时新会话仍可落上来（只有临近闸线）。

`restrict_reasons` 取值包括 `seats_full`、`concurrency_full`、`sessions_full`、`rpm_full`、`kernel_busy`、`rate_limited_429`、`quota_gate_reached`、`new_sessions_blocked`、`active_hours_rest`。调度器按 `!has_free_slot()` 的各项条件逐条报因。`concurrency_full`（同时请求数已满，slot 级）表示在跑请求数达上限。`sessions_full`（对话窗口满，new_session 级）表示活跃会话达上限。`rpm_full`（每分钟请求数已满，slot 级）表示 RPM 触顶。`seats_full`（会话占位已满，new_session 级）表示正在执行的主会话数达 `max_primary_sessions`。**多种饱和可同时上报**。

`kernel_busy`（内核会话槽已满）在 wrap 内核或 CRAG v2 仅因 `kernel_ready_slots=0` 满载时限制新会话，已驻留会话可续轮。内核整体忙、恢复中或同时命中其他整槽限制时，`restriction_scope` 为 `slot`。槽视图的 `kernel_ready_slots` 是探针报告的空闲进程槽数，未上报、撤销或过期时为 `null`。有效期沿用健康门的六倍 TTL，默认 30 秒。

`max_concurrency` 是设置的同时请求数上限，`effective_max_concurrency` 是调度器现在执行的上限。运行中的内核接不了那么多时，后者更低；面板「请求中」显示后者。Claude 内核最多开 `session_slots` 加 `sticky_overflow` 个槽，`max_concurrency` 超过的部分不生效，要用更多就一起调高 `session_slots`。

槽视图和 Gemini 环境视图用三个字段说明老会话回到原账号时可以超出上限几个：`sticky_overflow` 是套餐配置的个数，`sticky_overflow_usable` 是现在实际可用的个数，少于配置时 `sticky_overflow_limit` 给出原因，变化时网关日志也会记录一次。`concurrency_full` 和 `seats_full` 时，老会话仍可使用这些名额。

- `kernel_capacity`：槽的内存、进程数、会话占位上限或内核类型放不下，重载也不会增加。cli-node 槽通常是这种情况，换成 CRAG 即可。
- `kernel_not_reloaded`：运行中的内核还是旧上限，重载后生效。Claude 内核的会话位也不一致时，会在空闲时自动重载；只差老会话可超出的个数时，等下次重载。Google 账号遇到它，是宿主版本旧、没有上报内核上限，或新上限还没有应用到内核；从面板升级不会更新宿主，要在宿主机执行 `sudo bash /opt/vm2api/deploy/install.sh prepare-gemini --dir /opt/vm2api`。在此之前账号照常使用，只是老会话不能超出上限。
- `kernel_pressure`：内核因内存压力临时降低了并发，压力下降后恢复。

优先级：`off` > `unschedulable` > `restricted`（额度 → 熔断 → 冷却 → 临近闸线 → 会话占位已满）> `on`。调度关的槽若同时有不可调度原因，仍显示调度关，原因保留在 `unschedulable_*`。

风险审计拦截（`distill_blocked`、`policy_blocked` / `refusal_guard`、硬正则 400 与 JEV 决策模型 429/400/503）发生在选槽之前，上游请求级错误（内容拒答、`invalid_request`、`*_repairable` 等）只影响本次请求：都不改变槽位状态。

记录字段：`schedule_off`、`unschedulable{reason,detail,at}`、`schedule_hold{reason,detail,at}`（系统暂停：`maintenance` / `proxy_cooldown`，由写入方自己解除）。`schedulable` / `schedule_disabled_reason` / `schedule_manual` 每次写入时派生，保留给旧读者与回滚。升级后首次启动把旧记录迁到新字段，原文件备份到 `backups/schedule-migration-<ts>/`；上线前可用 `node scripts/replay-schedule-state.mjs --project <dir>` 预览迁移结果。设置 `routing.pool.manual_schedule_wins` 已移除（调度关不会被任何自动路径打开）。

### 平台独立的槽位限额

Claude 的 `PATCH /api/panel/vms/:id` 接受 `max_primary_sessions` (1-20) 和 `max_subagents_per_session` (0-20). 每项单独传 `null` 恢复继承, 非法值返回 400 `invalid_scheduling_value`. 全局默认由 `PUT /api/panel/routing` 的 `pool` 对象设置. 两项均默认 `null`, 前者跟随本 VM 物理会话占位上限, 后者关闭家族模式. 列表和详情返回两项生效值、对应的 `_override` 标记及 `scheduling_inherited` 中的继承值.

家族模式下, `seats_used` 统计本 VM 占用的根会话占位, `seats_max` 为生效的主会话上限 n. 每个 `seat_sessions` 成员及 SSE 对应的 `sessions` 成员另带 `subagents_running` (含已放行请求), `subagents_queued` 和 `subagents_max`. 根迁移后, 当前 VM 的根会话占位保留到整个家族正在执行的请求结束, 旧 VM 在本地最后一个请求结束时交还会话占位. 排队的请求不占位. 热更新的 n 和 m 用于新进调度的请求. 所有执行预约 (含旧票和免席位探测) 在放行时按 VM 当时的家族模式检查物理位. 关闭模式的快照显示最近观察到的物理容量.

`max_concurrency` / `max_rpm` 传数字钉住本槽，传 `null` 清除覆盖并立即使用本平台全局值。Claude 跟随 `tiers`；OpenAI 跟随 `codex.quota`，不受 Claude 分档保存影响。

`active_hours` 是本槽每日工作时段：`PATCH {"active_hours": {"start": "HH:MM", "end": "HH:MM", "timezone": "IANA", "days": [0-6]}}`，`null` 清除恢复 24h 接单。`start` 晚于 `end` 为跨夜班次（如 20:00–08:00）；`days` 约束窗口可开始的星期（0 = 周日，缺省每天），跨夜窗的下半段不受次日是否列出影响。时区取窗口自带值 → 槽位 `timezone` → UTC。窗口外该槽不参与调度：Claude 池返回 `rest_period`（模型/额度门禁之后才判，只有本可接单的槽才计入开窗时间）；Codex 池直接跳过，续接 `previous_response_id` 时绑定槽在休息返回 409 `response_not_portable`；两侧整池都在休息时均 503 `pool_unavailable` 并带 `Retry-After`（最近开窗时间）。pin 诊断不受影响，健康探测不挑休息中的槽。夏令时切换日按实际时刻判定：开窗落在被跳过的小时则在跳变时刻开窗，重复的小时不截断班次。导出包无窗口时写 `active_hours: null`，写回会清除窗口；面板 `availability.key` 显示 `rest`（仅当槽本可接单时；冷却/额度等真实原因优先）、`schedule_state` 为 `restricted`、`restriction_until` 为下次开窗。列表/详情另返回 `active_hours_timezone`（实际生效时区）与 `active_hours_active`（此刻是否在窗口内，未设为 `null`）。

OpenAI 另支持 `PATCH {"max_sessions": 0..256 | null}`：数字钉住活跃对话窗口上限，0 = 不限；`null` 立即恢复跟随并继续随后续全局保存更新。窗口闲置保留沿用 5 分钟，不是 Claude 会话占位或 sticky TTL。新增对话受上限约束，已存在的对话可复用窗口。窗口满了，有粘性记录的老会话回原账号时仍可进入，最多超出 `sticky_overflow` 个，和执行位共用这个数字、不叠加（例如窗口上限 8、可超出 1，最多 9 个对话）；降回上限以下之前不接新会话。借用其它账号执行不重复占用该对话的归属窗口。

列表/详情的 OpenAI 行返回 `max_concurrency`、`max_rpm`、`max_sessions`，对应来源标记 `concurrency_override`、`rpm_override`、`max_sessions_override`；`scheduling_inherited` 给出清除覆盖后的值。`inflight` / `rpm` 来自 OpenAI 执行运行态，`session_active` / `session_max` 来自对话窗口；`session_slots`、Claude `quota_policy` / `quota_inherited` 为 `null`。

`openai_quota_policy` 是 OpenAI 的独立生效视图：5 个额度字段、`concurrency_override` / `rpm_override` / `sessions_override`、`reason` 和 `restricted_until`（毫秒或 `null`）。`availability` 使用相同实时策略，不套用 Claude 闸线；缺失用量不伪造百分比，未知本地软闸重置时间保持 `null`。此字段在 Claude 行为 `null`。

Claude PATCH `max_sessions` 返回 400 `claude_max_sessions_forbidden`；OpenAI PATCH `session_slots` / `quota_override` 分别返回 400 `gpt_session_slots_forbidden` / `gpt_quota_override_forbidden`。非法新限额返回 400 `invalid_scheduling_value`。混合字段先校验，再写入，拒绝的字段不会使同一请求中的其它限额部分生效。

Claude 的 `PATCH /api/panel/vms/:id` 亦支持 `quota_override.daily_session_limit`（整数 `0`–`100000` 或 `null`）：`null` / 省略跟随全局按等级上限，`0` 显式免限（全局开启时对本槽放行），`>= 1` 为本槽独立每日新建主会话上限（全局开启时生效；全局关闭时整个每日新会话闸门零行为变化、不写库且单槽覆盖不激活）。列表与详情返回 `quota_policy.daily_session_limit`、`quota_inherited.daily_session_limit` 与运行态只读字段 `daily_sessions: { enabled, active, used, pending, limit, remaining, blocked, day_key, timezone, reset_at, reset_at_ms, tier_key, source }`（Codex 槽为 `null`）；触顶时槽位进入 `schedule_state: "restricted"`、`restriction_scope: "new_session"`、`restriction_reason: "daily_session_limit"`、`restriction_text: "今日新会话上限"`、`restriction_until: reset_at_ms`，已有会话（含跨日续接）与已校验父会话的子代理继续放行。

`POST /vms/create` 指定 `platform: "openai"`，省略并发/RPM/会话上限即跟随已保存的 OpenAI 全局值；显式值钉住本槽。OpenAI 凭证导入/重导入保留既有覆盖和权重，未覆盖字段采用当前 OpenAI 全局值；不新增跨平台切换入口。

### Docker 槽可选 CPU 上限

`POST /vms/create`（`runtime_type: "docker"`）可在 `machine` 与 `memory` 同级显式传 `docker_cpus`：`0` 或省略表示不限 CPU（与升级前一致）；`0.01`–`16` 为 CPU 时间硬上限（如 `0.5` 表示最多占用半颗宿主机 CPU 的时间，非独占核）。字符串、非有限数、越界或 KVM 创建携带该字段返回 400 `invalid_machine`。仅当请求体显式带上时才写入 `machine.docker_cpus`；不会把 KVM 的 `machine.vcpus` 隐式转成 Docker 上限。配额在**容器创建或 recreate**（含 `POST /vms/:id/reset`、带 recreate 的 start/reload、看门狗/恢复路径上的重建）时落到本地 `--cpus` 或集群 Engine `HostConfig.NanoCpus`；对已存在容器的普通 start、kernel 重启或控制面重启**不会**在线改限额，且无 `PATCH` 改配额入口。列表/详情回显已保存的 `machine.docker_cpus`。若落盘值损坏或越界，`POST /vms/:id/reload`、恢复/重建相关路径会在触达容器前先拒绝并返回 `invalid_machine`。

`GET /vms/:id` 的 `kernel.rust_health` 来自 wrap `/internal/health`：`reachable`（进程在且 `ready_slots>=1`）、`process_up`、`provider`（cli-hop 为 `local_cli`）、`ready_slots`、`cli_pid`、`worker_version`。Go hop 没有 slot 字段。`reachable=false` 且 `process_up=true` 表示 kernel 在、CLI 槽未就绪。

### 虚拟机代理字段

| 字段 | 说明 |
|------|------|
| `proxy_configured` | 是否已绑定 SOCKS5 |
| `can_import_credential` | 绑定且代理非 fail/dead 才允许换票 |
| `proxy.status` / `enabled` / `latency_ms` / `last_error` / `last_probe_at` / `has_auth` | 健康快照；**不返回**带账密的 `proxy.url` |

`proxy_pool`：`{ total, free, bound, ok, dead, probing, disconnect_on_error }`。

### SIWC 上号

GPT 槽可以用 ChatGPT 登录（Sign in with ChatGPT）上号。目前只保存和刷新授权，**不参与调度**：槽位保持 `no_credential`，`has_token` 为 `false`，不查额度，也不会被健康、额度和音频探测选中。流程和存储见 [OAuth 凭证生命周期](OAUTH.md#siwcgpt-槽用-chatgpt-登录)。

- **生成链接**：`POST /vms/:id/oauth/generate-auth-url`，body `{ flavor: "siwc", agent_name? }`。`agent_name` 是显示在 ChatGPT 里的应用名，默认 `vm2api`，最长 512 字节，只在首次授权时使用。返回 `{ auth_url, session_id, state, expires_at, vm_id, flavor }`，10 分钟内有效。
- **完成授权**：`POST /vms/:id/oauth/exchange-code`，body `{ flavor: "siwc", session_id, code }`。`code` 传浏览器地址栏里的完整地址（`http://127.0.0.1:1455/auth/callback?code=…&state=…&client_id=…`），不接受单独的授权码。
- **刷新**：`POST /vms/:id/oauth/refresh`。

列表和详情里的 `siwc`：`{ client_id, subject, email, scopes, expires_at, refreshed_at, earliest_refresh_at, refresh_error }`，同时 `credential_mode` 为 `"siwc"`。`refresh_error` 为 `reauth_required`（要重新授权）、`unavailable`（上次没刷新成，凭证还在）或 `null`。任何响应都不含 token。

| 状态 | 错误码 | 含义 |
|------|--------|------|
| 400 | `siwc_callback_invalid` | 不是完整的回调地址，或缺少 `client_id` |
| 400 | `siwc_authorization_denied` | ChatGPT 返回了授权错误 |
| 400 | `state_mismatch` / `session_expired` / `session_vm_mismatch` | 回调和授权会话对不上，或会话已过期 |
| 400 | `siwc_rejected` | OpenAI 拒绝换票，或返回的身份没有通过校验 |
| 400 | `siwc_sharing_disabled` | 授权时没有允许使用 ChatGPT 套餐 |
| 400 | `siwc_document` | 把 SIWC 账号文件当作 Codex 凭证导入 |
| 400 | `agent_name_invalid` | 应用名过长或含控制字符 |
| 409 | `siwc_credential_present` | 该槽已用 SIWC 上号，要先清除凭证才能导入 Codex 凭证或槽位包 |
| 409 | `siwc_account_conflict` | 该槽已有 Codex 凭证或另一个 SIWC 账号，或不是 GPT 槽 |
| 409 | `siwc_refresh_too_early` | 还没到 OpenAI 允许的刷新时间 |
| 409 | `siwc_reauth_required` | 授权已失效，要重新授权 |
| 502 | `siwc_unavailable` | 暂时连不上登录服务，原凭证不变 |

## 数据库运行态（仅 admin）

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/database/metrics` | `{ sampled_at, database, usage_cache }`；SQLite/WAL 只读快照与官方用量缓存实例统计 |

`database` 只执行 `SELECT 1`、只读 PRAGMA、migration 摘要和文件 stat；不返回数据库路径。单项失败为 `null`，文件明确不存在时大小为 `0`，探针失败只令 `database.ok = false`。当前 `node:sqlite` 不提供 SQLite 页缓存 hit/miss，不得从这些字段推算。

`usage_cache.hit_rate = (success_hits + error_hits) / requests`；`reuse_rate` 再加 `singleflight_joins`。零请求时均为 `null`。`error_hits` 是负缓存命中，不代表业务成功；累计计数随进程或缓存实例重建归零。

该端点只做观测；禁止 SQL 控制台、表浏览、配置修改、checkpoint、VACUUM、`PRAGMA optimize`、完整性检查及业务大表全表计数。

## 版本 / 更新（仅 admin）

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/version` | 当前 `VERSION`、GitHub 最新 Release、是否可更新、一键命令、比当前新的 changelog。GitHub 失败时 `source_error` 有值，不 5xx |
| GET | `/changelog` | 本地 `CHANGELOG.md` 解析结果 `{ current, entries }` |
| POST | `/update` | `{ confirm?: true, version?: "vX.Y.Z" }`。`confirm` 缺省只返回命令。`confirm: true` 且已挂 `docker.sock` 时 202 拉起宿主机升级助手；否则 `409 host_upgrade_required`，`data.command` 是同一条 curl。升级会重建控制面，请求可能中断 |

一键脚本：`curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade`。保留 `.env` / `vms/` / `data/`。不要 `docker rm` 槽。

## 模型策略

| 方法 | 路径 |
|------|------|
| GET | `/model-policy` → `{ policy, models, effective }`（支持 `?platform=anthropic\|openai\|google`） |
| PUT | `/model-policy`（按 `platform` 更新对应模型策略与 `defaults`） |
| POST | `/model-policy/reset` |
| POST | `/model-policy/sync-worker` | 经一个 Claude OAuth 槽拉 Anthropic `/v1/models`（最多合并 3 个号的目录）并入矩阵。返回 `added` 和 `catalog_sync`。无可用槽 400 `no_claude_slot` |
| POST | `/model-policy/sync-codex` | 经 GPT OAuth 槽 SOCKS 拉 ChatGPT 模型目录并入矩阵。票过期时用 refresh_token 换一次新 access，写入 `codex-credentials.json`。无 Codex 槽 400 `no_codex_slot`。 |
| POST | `/model-policy/sync-gemini` | 汇总已授权 Gemini 环境的模型目录并入 `platform=google` 策略：将 Google 分档变体折叠为基础模型并聚合 `supported_efforts`；保留 `ag-*` 等第三方模型。 |

上游目录启动 5 秒后和每 6 小时自动同步一次，结果写在 settings `model_catalog_sync`。已有条目的编辑一律保留。新 Claude id 只在 `worker_only` 下直接对外，其他模式加入后默认关闭；新 GPT id 一律默认关闭，等管理员打开。OpenAI 行的「Fast 别名」开关另存 `expose_fast`，只有同步目录声明 `service_tiers[].id = "priority"` 时才可打开；公开别名为 `<model>-fast`，请求会在调度前还原基模型并发送 `service_tier: "priority"`。models.dev 只提供新条目的显示名。

OpenAI 图像模型不进入 GPT 对话矩阵，单独由 `image_tools` 管理；当前目录包括 `gpt-image-2`（快照 `gpt-image-2-2026-04-21`）、`gpt-image-2.5-flare`、`gpt-image-2.5-sunburst`、`gpt-image-2.6-flare` 和 `gpt-image-2.6-sunburst`。启用后可在 Codex 槽模型白名单中选择其规范 ID 或快照，Images 与 Responses `image_generation` 工具共用该开关。

`catalog_mode`：`policy_only`（默认，控制台 #/models 即目录）/ `worker_intersect_policy` / `worker_only`。Anthropic 行可改 `betas.pass_context_1m`、thinking 策略、`max_tokens_cap`；Google（`platform=google`）将 Gemini 统一抽象为基础模型（策略 v3 自动折叠分档后缀），`capabilities` 对齐公开 `supported_efforts`、`min_effort`、`thinking` 与 `effort`，`params` 支持 `aliases`、`default_max_tokens`（或 `max_tokens_default`）、`max_tokens_cap`、`default_effort` 与 `default_effort_pinned`（可思考模型未固定时优先默认 `medium`，无 `medium` 则取模型最低可用档，档位为空时回落 `medium`，不支持思考的模型固定 `off`）。Gemini 环境视图同时返回可选 `model_efforts`（按模型列出 `supported_efforts` 与 `default_effort`），`POST /gemini/environments/:id/test-chat` 可选传入 `effort`。
价格与模型目录的独立同步仍按下方计费接口执行。
## 计费（仅 admin）

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/pricing` | `{ models, models_dev, overrides, unpriced, policy, catalog_sync }`。`models[]` 每行有 `effective`、`source`（`override` / `models.dev` / `builtin`）、`mode_sources`、`builtin`、`models_dev`、`override`、`diff`、`in_policy` |
| PUT | `/pricing/overrides` | `{ key, price }`。`key` 形如 `anthropic/<id>`、`openai/*`、`*/<id>`。`price` 必须有 `input` / `output` / `cache_read`；`cache_5m` / `cache_1h` 可省（Claude 按 1.25× / 2× input 补）；可带 `tiers[{above,...}]`、`modes.{fast,flex,priority}`。`price: null` 删除。字段不全 400 `invalid_price` |
| POST | `/pricing/sync` | 立即拉 `https://models.dev/api.json`，失败保留上一份快照 |
| POST | `/pricing/reprice` | `{ since, until }`（ISO）。按当前有效价重写该时段的官方费用列，并给 `unpriced` 行补价。不改 `actual_cost` / `rate_multiplier` / key 已扣额度。返回 `{ rows, changed, still_unpriced, delta_usd }` |

价格优先级：覆盖 `provider/model` > `provider/*` > `*/model` > models.dev > 内置快照。models.dev 缺的模型和档位（fast / flex / priority、长上下文、web search 按次费）从内置快照补。models.dev 每 24 小时刷新，遇到未定价模型且上次拉取超过 6 小时会后台补拉。

## CRAG 订阅订单

支付接口边界、`v1.4.104` 实付验收和复跑步骤见 [CRAG 支付与鉴权验收](crag-payment-acceptance.md)。

有两种购买入口：登录后在「订阅 CRAG」查看本人订单，或从登录页进入「免登录购买 CRAG 订阅」（`/cc#/crag-purchase`）购买到当前宿主机。两个入口的订单分别在各自页面的「查看订单」中显示。

`GET /crag-shop/plans` 可匿名读取公开套餐，无需 CRAG Auth 或面板凭据。试点目录仅供有效的面板买家会话；试点凭据文件不可用时仍可读取公开目录。`payment_methods: []` 表示当前未开放收款，不表示套餐读取失败。

下表的其他接口只接受实际面板登录会话，不接受 Master 或托管 API 密钥。升级前发出的旧会话需要重新登录一次。管理员也只能访问自己的订单；不存在和不属于本人的订单均返回 `404`。响应禁止缓存，写入请求必须同源，有请求体时须用 `application/json`。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/crag-shop/plans` | 在售 `plans`（`sku`、`term`、`amount_minor`、`slot_limit`，可选 `remaining`、`renewable`）、`payment_methods`，以及上线时的 `commerce` 核价规则 |
| POST | `/crag-shop/quote` | JSON `{ sku, slots?, months?, coupon? }`；返回 `{ sku, term, months, slot_limit, subtotal_minor, discount_minor, amount_minor, remaining? }`。金额按人民币分计；仅自定义套餐接受槽位和月数，续费必须由管理员发起 |
| POST | `/crag-shop/orders` | 在核价输入上增加 `{ payment_method, request_id, expected_amount_minor }`；提交金额不同于供应方当前核价时不创建订单。重试必须复用同一 `request_id` 及全部原参数；参数不一致返回 `409` |
| GET | `/crag-shop/orders` | 查看本人订单列表 `{ orders, next_offset }`，每页最多 100 单，可用 `?offset=` 继续 |
| GET | `/crag-shop/orders/:id` | 查看本人订单状态，不返回支付表单或兑换码 |
| POST | `/crag-shop/orders/:id/resume` | 空请求体或 JSON `{}`；按订单 ID 恢复原付款表单（若仍可用），不会创建新订单。供应方未确认创建时返回 `404` |
| POST | `/crag-shop/orders/:id/claim` | 空请求体或 JSON `{}`，普通订单返回 `{ order_id, redemption_code }`；未发货返回 `409`，不兑换到宿主机，续费订单不提供兑换码 |
| POST | `/crag-shop/orders/:id/retry-activation` | 空请求体或 JSON `{}`。未指定槽的直充订单：订单本人可用，立即向 Authority 重新同步到账，返回当前订单；同步仍失败也是 `200`，看 `activation`。未付款返回 `409 shop_claim_not_ready`，已发货的兑换码订单返回 `409 shop_activation_not_pinned`。已指定槽的订单仅管理员本人可用 |
| GET | `/crag-shop/slots` | 仅管理员。运行中的 Claude 槽：`{ available_seats, crag_matched, crag_missing, cli_node, slots }`，见下文 |
| POST | `/crag-shop/orders/:id/apply-renewal` | 空请求体或 JSON `{}`；仅管理员本人可将已发货的续费订单应用到当前宿主机，返回宿主订阅状态，不返回兑换码或续费证明 |

免登录设备购买使用 `/crag-shop/device` 前缀：先 `GET /plans` 获取公开目录及独立的 HttpOnly 购买 Cookie，再用同一浏览器 `POST /quote`、`POST /orders`。`GET /orders`、`GET /orders/:id` 和 `POST /orders/:id/resume` 可查询或恢复该浏览器在同一宿主机上的订单。`POST /orders/:id/apply`（空请求体或 `{}`）只将供应方已确认交付的原订单兑换到当前宿主机，返回订单状态，不返回兑换码、不绑定槽位。不要清除购买 Cookie；不能用订单号或设备 ID 恢复其他浏览器的订单。宿主设备身份由服务端读取，不接受浏览器提供的设备 ID。试点购买、续费、手动兑换与槽位管理不走此入口。

管理员新购非续费套餐时可选 `{ activation_target: { vm_id } }`；目标从 `GET /crag-shop/activation-targets` 获取。供应方确认 `fulfilled` 后服务端自动兑换并绑定所选槽，浏览器无需在线。已指定目标的订单不提供领码；状态在 `activation` 中返回，暂停后可使用 `POST /crag-shop/orders/:id/retry-activation`（JSON `{}`）重试同一目标。历史手动订单与续费不自动改绑。

直充订单付款后由后台跟踪到账（`crag_shop_credit_sync`，每 3 秒检查到期订单），不需要打开页面。只有 Authority 应答且本机已保存未过期额度时，订单才是 `active`；同步失败时保留原因，按 5 秒起、最长 300 秒的间隔自动重试 24 小时，也可以手动重试。CRAG Gemini 商城（`/gemini/crag-shop/*`）相同，重试端点为 `POST /gemini/crag-shop/orders/:id/retry-activation`。

订单的 `activation`：

| 字段 | 说明 |
|------|------|
| `state` | `active`；未指定槽的订单为 `manual`（尚无失败）或 `needs_attention`（同步失败）；指定槽的订单为 `awaiting_fulfillment` / `activating` / `needs_attention`；免登录设备订单为 `awaiting_fulfillment` / `ready_to_apply` |
| `retryable` | 布尔，始终返回。`true` 表示现在可以调用重试端点（设备订单用 `POST /crag-shop/device/orders/:id/apply`） |
| `error_code`、`recovery`、`authority_request_id` | 上次失败的原因，仅未激活且有记录时返回 |
| `next_retry_at` | 下次自动重试的 Unix 秒；`null` 表示不再自动重试。仅有失败记录时返回 |
| `vm_id` | 仅指定槽的订单返回 |

`GET /crag-shop/slots` 的 `slots[]`：CRAG 槽为 `{ vm_id, name, dataplane: "crag", matched, license_code }`，`matched: false` 表示运行中但缺少有效许可；`cli-node` 槽为 `{ vm_id, name, dataplane: "cli-node", switchable }`。`available_seats` 为数字、`"unlimited"` 或 `null`（H1 额度需读 `GET /crag-subscription`）。后台不会切换或绑定 `cli-node` 槽；用户确认后逐个调用 `POST /vms/:id/kernel-switch`（`{ "dataplane": "crag" }`）切换。额度不足时该任务仍为 `succeeded`，但带 `deferred_start: true`、`deferred_reason: "slot_limit_reached"`，槽会停机，调用前应核对 `available_seats`。

历史订单优先按订单 ID 恢复。仅在供应方未收到建单时，才需要用原选项和 `request_id` 重新发起建单。未核价的旧方案仅在兼容模式下可建单。浏览器不能提交续费证明；控制面用已有的宿主凭据向固定供应方申请证明。

订单视图包含 `order_id`、`request_id`、`status`、`sku`、`payment_method`、`created_at`（Unix 秒）、`term`、`amount_minor`、`slot_limit`。`reserved` 表示仅保留了本地订单标识、尚未确认供应方创建，后三个快照字段为 `null`；确认后的状态是 `pending`、`paid` 或 `fulfilled`。目录下架不影响已创建订单的历史快照。

创建或恢复接口可能返回付款表单。收到配对的 `url` 和 `data` 时，使用 `url` 作为表单 POST 的目标，不能换成买家提供的地址。接口不返回订单私有凭据；仅普通订单的领取接口返回兑换码。有效的历史订单可能没有可用的支付表单，不能把这种情况当作支付成功。

收据主密钥默认保存在数据目录的 `crag-shop-private/receipt.key`，仅控制进程可读。`VM2API_CRAG_SHOP_RECEIPT_DIR` 可指定独立存储根目录，见[命名卷配置示例](crag-payment-acceptance.md#本地隔离准备)。迁移安装或恢复订单库时，须单独安全备份并恢复同一份密钥。标准数据库备份不含该密钥，已有订单而密钥丢失时服务拒绝重建密钥。

宿主订阅状态 `GET /crag-subscription` 仅管理员可查。面板统一使用 `state` 和 `available_seats` 展示状态与剩余可绑定槽位；`null` 表示待核对，`"unlimited"` 表示不限。Docker、KVM 与集群槽共享同一订阅，不按 CRAG 发行版本分池。`used_slots` / `available_slots` 保留供兼容，`ready` 表示有兼容的绑定目标。绑定额度与 `runtime.host_running_vms` 的实际运行数量不同，停止、删除或改用标准内核后，回收确认后才会增加可绑定额度。

H2 受签名名单 10,000 槽上限约束；支持的 H1 宿主可通过 `POST /crag-subscription/upgrade`（JSON `{}`）升级。删除 H2 槽须确认运行实例销毁后才释放额度。CRAG 槽停机并确认后立即释放额度，重启不释放；Authority 不可用时由后台每 15 秒补做。因停机释放的槽再次启动时自动占用空闲额度，没有空闲时拒绝启动。额度到账或续期后，后台为运行中但缺少有效许可的 CRAG 槽绑定额度，运行时间最长的优先。回收中断可通过 `POST /crag-subscription/recover`（JSON `{}`）继续。

H1 删除已绑定槽时，控制面保留最小私有回收记录，只有严格确认运行实例已销毁才将记录标为可处理，并在删除响应中返回 `reclaim_pending: true`。可选 `reclaim_pending_count` 仅统计这些已确认销毁且仍待回收的记录，不包含未确认记录，也不包含仍存在的 cli-node 槽绑定。H1 的普通恢复不会伪称已回收；显式升级到 H2 或在 H2 下调用升级/恢复时处理已确认记录，并核对原许可摘要，避免影响重新创建的同名槽。面板在删除、切核及安装后刷新订阅状态，升级后的数量以服务端回读为准。

旧版本中已经删除且未留下回收记录的历史绑定，不能依据名册与本地槽数量差推测后自动撤回。此类记录需要备份或 Authority 的精确绑定证据另行核对；更新控制面不会自动修复已经遗失的删除证据。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/crag-subscription/redeem` | 管理员同源登录会话，JSON `{ "redemption_code": "<CRAGR1 宿主码>" }`，无需已有 VM，不自动绑定或启动。没有可信发行包时返回 `409 crag_subscription_host_package_unready`，不核销。每张新码从兑换时独立计时，未到期额度相加；兑换中断可用 `/crag-subscription/recover` 继续同步。 |
| POST | `/vms/:id/crag-license/bind` | 管理员同源登录会话，JSON `{}`。本机和集群 Linux Docker/KVM CRAG 槽从同一池绑定，绑定时才按实际载荷签发逐槽许可；绑定不启动或重启槽位。KVM 来宾使用本地临时目录，集群 Docker 使用只读挂载；都不接收兑换码或宿主鉴权凭据。本机 KVM 进一步验证 guest 身份、tmpfs 副本与只读挂载，同步失败时拒绝新请求。回读槽授权确认 `license.valid` 与 `license.scope`；尚未加载许可的内核需按正常流程重启。 |

宿主 `expires_at` 是当前签名额度的下一个到期点，不表示全部套餐同时失效。到期后控制面向 Authority 刷新剩余有效额度；刷新不可用时不沿用过期签名。

可选 `vm_count` 是已登记 VM 总数（含本机与集群），不同于仅统计选用 CRAG 的 `total_slots`。可选 `runtime` 返回实际运行的 `running_vms`、`ready_vms`、`unknown_vms`、`host_running_vms`、`host_unknown_vms`、`host_runtime_available`、`host_over_limit`、`checked_at` 和逐 VM 明细 `vms`。独立授权计入全局服役但不占宿主额度；未知不视为零。`host_over_limit` 仅反映运行盘点；超出签名额度的槽标记 `quota_blocked: true`，不参加调度，直连该槽返回 `403 license_crag_host_over_quota`。额度内且授权有效的槽继续接单，不因其他槽的运行状态未知而被暂停。不改手动调度开关，不取消在途请求；订阅同步中的安全检查仍有效。

`target_probe_failed: true` 表示至少一项本机槽位观测失败，不影响已验证的宿主权益状态。槽位授权接口 `POST /vms/:id/crag-license` 可提交联网兑换码；经 Authority 确认为宿主订阅码后，会兑换到本机并绑定所选槽。

可选 `activated_slots` 列出授权仍有效的本机 CRAG v2 槽位：每项含 `vm_id`、`scope`（`host`、`device` 或 `kernel`）和 `expires_at`（Unix 秒）。它不表示槽正在运行，也不替代 Authority 确认的额度；空数组表示已读取但没有符合条件的槽，省略表示未取得清单。

## 路由 / 设置

| 方法 | 路径 | 说明 |
|------|------|------|
| GET/PUT | `/routing` | sticky / pool / failover / Claude 并发与 `tiers` / OpenAI `codex.quota` / 额度 / logging / `compatibility` / `official_cc` / `health_probe` / `dead_slot_reap` |

`PUT` 热更新。`tiers` 必须回传：该块是整体替换而非 patch，缺字段即置空。Claude 分档保存只传播到未手动覆盖的 Claude 槽。OpenAI `codex.quota` 按字段合并，不覆盖其它 Codex 协议/客户端配置，只更新跟随的 OpenAI 限额。

### Anthropic 每日新会话闸门（`quota.daily_session_gate`）

`GET/PUT /api/panel/routing` 在 `quota.daily_session_gate` 下配置 Anthropic 平台单账号每日新建主会话上限（按字段深合并，非法配置返回 400 `invalid_quota_config`）：

```json
{"quota":{"daily_session_gate":{"enabled":false,"reset_timezone":"UTC","tier_limits":{"default":0,"pro":0,"max_5x":0,"max_20x":0,"team":0,"enterprise":0}}}}
```

- `enabled`：布尔，默认 `false`；开启后按账号等级限制 Anthropic 槽位每个自然日的新建主会话数（已有会话的续接、管理员诊断及服务端生成的摘要压缩续接不拦截；子代理的新会话和普通临时探测同样受限）。
- `reset_timezone`：标准 IANA 时区名（默认 `"UTC"`，拒绝纯偏移量如 `"+08:00"`），按该时区自然日零点重置。
- `tier_limits`：`default` / `pro` / `max_5x` / `max_20x` / `team` / `enterprise` 六档整数 `0`–`100000`；`0` 始终表示该档不限（不回退 `default`），未识别或 Free 账号使用 `default`。
- 全池因该闸门无法承接新主会话时返回 HTTP `429`（`type: "rate_limit_error"`，`code: "daily_session_limit"`，带 `Retry-After` 至最早重置时刻）。

### OpenAI 传输与隐私

OpenAI 的配置在「设置 → OpenAI」（`#/settings/openai-scheduler`）。GPT 协议、客户端准入、目录版本及全局配额集中在这里；Claude 配置在「设置 → Anthropic」。保存使用现有 `PUT /api/panel/routing`。

| 字段 | 默认 | 生效范围 |
|------|------|----------|
| `websocket.enabled` | `true` | 全局推理 WS 总闸，不影响面板终端或集群连接 |
| `codex.websocket.enabled` | `true` | GPT 推理 WS 子闸；必须与总闸同时开启 |
| `codex.upstream_transport` | `prefer_websocket` | `prefer_websocket` 或 `http`；入站与上游传输不是同一段连接。选 `prefer_websocket` 时的失败处理见下方「Codex WebSocket 失败处理」 |
| `codex.user_agent` | `auto` | 手动填写时优先覆盖；留空或 `auto` 使用内核内置版本（不跟随 npm 目录版本），不读取下游用户的系统信息；originator/version 由内核按所选画像生成，调用方不能覆盖。手填值同样作用于控制面自己发往上游的请求：OAuth 换票与授权码兑换、额度探测与重置、搜索/生图的直连兜底（`auto` 时这些请求保持原有头）；这几处的 originator/version 取自手填 UA 的第一个产品标记。共享内核的账户操作（search / images / usage）沿用该账号最近一次推理所用的 UA，内核重启后到首次推理前仍是内置值 |
| `codex.catalog_client_version` | `auto` | 模型目录同步的客户端版本，与推理 UA 分开 |
| `codex.session_isolation_by_key` | `false` | 开启后把客户端自带的会话标识按 API Key 换成各自独立的值再发往 Codex 账号，不同 Key 传相同标识时互不共用；同一 Key 的同一会话保持稳定，切换时已有会话的缓存重建一次。`x-codex-turn-state`、`previous_response_id` 与轮次编号由上游签发或只标识单次请求，保持原样 |
| `codex.client_features.enabled` | `false` | 显式开启后上送槽位独立安装 UUID 与官方 `client_metadata`；不使用 VM/硬件指纹 |
| `codex.analytics.enabled` | `false` | 显式开启后独立上报运行环境 Analytics，不是推理成功的前提 |
| `codex.workspace_privacy.enabled` | `false` | 开启后从发往上游的 turn 元数据中移除 `workspaces`（仓库绝对路径）、`associated_remote_urls`、`latest_git_commit_hash`、`has_changes`；覆盖推理（HTTP / WebSocket）、搜索、生图与 Live 建链。与脱敏总开关无关，不影响原生直通；不处理对话正文与工具参数中的路径 |
| `codex.model_mappings` | 见下 | 入站 `model` 精确别名 → 上游 GPT id（对标 [codex-proxy-rs `modelMappings`](https://github.com/zyycn/codex-proxy-rs)）；保存后随 `routing.json` 热读，无需重启 Node |

**Codex WebSocket 失败处理**（固定行为，无设置项；状态只在内存，重启清空）：

- **HTTP 重发**：上游 WebSocket 在产生输出前断开、空闲超时，或迟迟没有首个事件（派发超时；连不上本机内核不算）时，完整请求改用 HTTP 重发，每个请求最多一次，且距请求截止时间至少还有 5 秒。`response.created`、`response.in_progress`、额度帧和元数据帧不算输出。已有输出的流不重发；带未展开 `previous_response_id` 的增量请求和 `generate: false` 预热请求也不重发。
- **槽位改走 HTTP**：发生上述失败，或流已开始但还没有正文时断开或超时，该槽位随后 5 分钟的完整请求走 HTTP，来不及重发时也一样。增量和预热请求仍按设置走 WebSocket。
- **停顿隔离**：上游已返回 `response.created`，之后没有正文直到空闲超时，计为一次停顿；同一请求在同一槽位最多计一次，HTTP 上的停顿也计。带客户端心跳的流式请求若先到首个输出前的截止时间，且上游至少静默了整个时限的一半，同样计入。非流式或无心跳请求的短截止时间不计。同一槽位 3 小时内累计 3 次，隔离 60 秒；期间有一次成功即清零。首个输出前发生停顿、有其他可用槽位且未到截止时间时，请求换槽继续；会话固定在本槽时不换。

**`codex.model_mappings`（MVP）**：键为客户端请求的模型 id（精确匹配，含 Codex CLI 硬编码的 `codex-auto-review`），值为出站 GPT 模型 id。未配置或空对象时仍应用内置默认：`codex-auto-review` → `gpt-6-luna`；若显式将该键设为空字符串，则回退 `gpt-6.1-sol`。其它别名需自行添加映射；未命中键的请求模型保持原样（不会默认透传未知 id）。目标必须是已启用的 `gpt*`；否则 400（`codex_model_mapping_invalid` / `model_disabled`），且不会误判为 Anthropic。映射在 `detectInboundPlatform` 之前执行；日志 `requested_model` 保留客户端值，`upstream_model` 为映射结果，计费按上游模型。

示例（仅文档，可按需合并进 `routing.json`）：

```json
{"codex":{"model_mappings":{"codex-auto-review":"gpt-6-luna","my-alias":"gpt-6.1-sol"}}}
```

任一 WS 闸关闭时，新 WS 握手被拒绝，HTTP/SSE 入口继续可用且上游强制 HTTP。传输、UA 与隐私选项通过每次内部 envelope 的 `options` 生效，不为修改这些 settings 而重启共享 kernel；已开始的请求保留其选定策略。

宿主机 Codex 槽（`runtime_type: "host"`）通过统一身份模块在 `data/computers/<id>/computer-profile.json` 维护独立的 Linux `x86_64` 物理档案（发行版限定为内核接受的 `debian` / `ubuntu` / `fedora`），不再依赖容器与 `collect-identity`。`GET /api/panel/vms`、`GET /api/panel/vms/:id` 与创建/重置/迁移响应返回的脱敏 `computer_profile` 公开契约包含：`schema_version`、`provider: "codex"`、`platform: "linux"`、`fingerprint_rev`、`created_at`、`updated_at`、`egress.{bound_ip, request_ip_address, geo}`、`device.{hostname, mac_address, machine_id, hardware_uuid, hardware_identifier, device_fingerprint, installation_id, source_profile, os_id, os_name, os_version, os_release: {id, version_id}, machine: "x86_64", term, timezone, locale}`、`account.{email, chatgpt_account_id}` 与 `telemetry.{enabled, mode}`。

- **身份与代理分离（Strategy 2A）**：换绑/修改代理出口仅同步 `egress` 与 `timezone`/`locale`，绝不改动硬件指纹和 `device.installation_id`；只有显式调用 `POST /api/panel/vms/:id/fingerprint/reset` 才会递增 `fingerprint_rev` 并轮换硬件指纹与 `installation_id`。
- **OAuth 与推理一致性**：`installation_id`（UUIDv4）作为 OAuth `surface_stable_id` 与内核 `options.installation_id` 的单一事实源（兼容回落旧 `run/codex-installation-id`）；`client_environment` 与 `telemetry_runtime` 同样由 `computer_profile` 派生（存量容器槽仍兼容 `collect-identity` 快照，缺失时不阻断推理也不回退控制面宿主特征）。
- **存量迁移**：历史 Docker/KVM Codex 槽可通过 `POST /api/panel/vms/:id/migrate-host` 迁入 `host` 形态并清理空壳容器，迁移过程保留原 `installation_id` 与凭据。宿主机共享守护运行模式见 [推理数据面 · Codex 宿主机内核](INFERENCE.md#codex-宿主机内核abi-2-共享守护与回退)。

关闭安装元数据时，不生成 `client_metadata`，并从调用方的 turn 元数据移除安装 ID；会话路由所需信息保留。Analytics 按官方 [`codex_thread_initialized`](https://github.com/openai/codex/blob/main/codex-rs/analytics/src/events.rs) 的事件结构，向 `https://chatgpt.com/backend-api/codex/analytics-events/events` 单独 POST，使用所选账号鉴权并沿用该槽出口及客户端画像。包含真实 kernel 版本、槽位档案/采集的系统/系统版本/架构、会话标识、模型和 Unix 秒级时间；不读取控制面宿主的 `/etc/os-release` 或编译目标架构，也不使用下游电脑信息。不上传提示词、文件内容、仓库路径、主机名、MAC、SMBIOS 或 machine-id。每进程每账号/会话去重（最多保留 4096 个键），队列最多 256 条，单次上传最多 10 秒，失败只记录状态、不重放推理、不重试上报。未启用时零 Analytics 请求。OTEL/Statsig 与 Sentry 反馈不随这个开关启用。官方发送实现见 [`analytics/src/client.rs`](https://github.com/openai/codex/blob/main/codex-rs/analytics/src/client.rs)。

### 通用路由选项

`failover.stream_idle_timeout_ms`（毫秒，30 秒–60 分钟，默认 180 秒）：上游流连续无事件即判超时；网关流路径、各槽 `kernel.json` 的 `idle_timeout_seconds` 与 job 看门狗共用。优先级：面板该字段 → 启动时写入 `cfg.limits.stream_idle_timeout_ms` → 控制面 `.env` 的 `KIN_STREAM_IDLE_TIMEOUT` → 180 秒。保存后热写各槽 `kernel.json`；运行中 kernel 在无任务时自动重启以读取新看门狗值。

Claude 号池的 `failover.max_accounts_per_request` 由 Web「设置 → Anthropic → 调度 → 详细设置 → 重试 → 一次请求最多用几个账号」设置，范围 `1–16`，默认 `4`，包含首号。单请求实际执行过的不同账号数达到上限后，不再申请新账号租约，保留最后一次错误；没执行的准入失败不计入。旧配置的 `0`、缺省或非法值按 `max_account_switches` 加 1 执行（最多 `16`），两项都没有时为 `4`，超过 `16` 的旧值限制为 `16`；面板保存超范围值返回 HTTP 400 `invalid_vendor_config`。`max_account_switches` 同时作为严格的切号次数上限，未试账号不能绕过它；账号总数限制先到即停。同号重试仍受独立预算限制。上游 `refusal_guard` 拦截直接返回，不修复重试、不切号、不冷却账号。无配额、模型或重试时间证据的上游 429 不直接冷却账号或 Fable；同一请求在两个账号收到此类 429 时保留上游错误并停止调度。

`compatibility.persona_preset`（`official` / `official_full` / `zero` / `custom`，缺省 `official_full`）是 Claude 系统提示词的唯一权威配置（SSOT），统一作用于 `cli-node`、CRAG V4 及直连路径，并按 `prompt_spec` v1 IR 编译投递给各内核。旧键 `compatibility.crag_persona_preset` 已废弃（仅保留读写兼容，保存 `persona_preset` 时自动清理旧键漂移）。`official`（官方提示词）默认仅注入计费头与官方身份句（核心提示词 `harness`、行为指引 `guidance`、环境注入 `env` 均默认关闭并可独立开关）；`official_full`（完整官方提示词）保持完整官方逻辑；`zero`（0注入）将官方身份句写入计费头（默认 `prompt=<You are Claude Code, Anthropic's official CLI for Claude.>`，支持通过 `compatibility.zero_billing_key` / `zero_billing_format`（`angle` / `bare`）/ `zero_billing_value` 或 `persona_templates.zero` 外部热配置并通过 `prompt_spec.identity.{billing_key,billing_format,text}` 下发至闭源内核，无需重编内核）、剔除 `system[]` 中的官方身份句并原样保留调用方业务 `system`。保存 `persona_preset` 和 `cache_ttl`（`5m` / `1h`）后投影到每个 Claude 槽的 `vms/<id>/run/kernel.json`：`persona_preset`、`system_layout`（`zero`→`zero`，其余→`identity`）、`default_cache_ttl`。响应 `kernel_persona.updated` 是本次字节有变化的槽数。`PATCH /vms/:id` 的 `timezone` / `timezone_follow_proxy` 另把 `timezone` 热写进该槽 `kernel.json`，`timezone_sync.kernel_hot` 表示文件有变化。容器 `TZ` 不在这次写入里。Codex 槽不写。

`compatibility.crag_fold_history_system`（缺省开，写 `false` 关闭）：CRAG print 前把历史里的 `role: "system"` 消息改成 `<system-reminder>` 文本，并入前一条 user 消息（前一条是 assistant 时并入下一条 user，放在 tool_result 之后）；带图片等非文本内容的、找不到 user 可并的保持原样。Claude Code 几乎每轮都追加一条这类消息，不折叠时 CRAG `--resume` 重放出的请求每轮只命中 tools + system，整段对话按 1h 重写。

`compatibility.cli_node_preserve_zero_role_system`（布尔）：已无作用。折叠第三方 `messages[].role="system"` 的逻辑只在带 Node 的版本（v2.0.253 及更早）里；现在的网关原样保留 `role=system`，不读这个键，只校验类型并保存，回滚到旧版时仍按旧版语义生效。

`compatibility.cc_entrypoint`（`cli` / `sdk-cli`，缺省 `cli`）：OAuth 请求的 Node 协议清洗与 worker envelope 每次读取当前配置，UA 入口覆盖槽位身份中旧的 `sdk-cli` / `cli`，版本仍由槽位身份 / 代码 pin 提供。网关生成的 billing 使用同一入口，调用方已有 billing 不改写；Setup Token / API Key 的 inference-only UA 不变。保存同时投影到 Claude 槽的 `kernel.json.cc_entrypoint`，由支持该字段的 cli-node 在下次请求生成最终 UA；不需要为此次 Node 修复重建 CLI。


`compatibility.cch_enabled`（布尔，默认 `true`，设置 → Anthropic → 接入 → 详细设置）：开启时统一给出站 billing 补齐 `cch` 并计算真实五位摘要；关闭时仍补齐该参数，但固定为 `cch=00000;`，跳过摘要计算。native hop 仅保留占位，最终紧凑 SDK JSON 才计算真实摘要；HTTP hop 在最终 Node 请求体密封。CCH 是 billing system body 参数，不是 User-Agent header。

`inference.session_idle_ttl_seconds`（整数 `1`–`86400`，默认 `600`，设置 → Anthropic → 会话 → 详细设置）：投影为 `kernel.json.session_idle_ttl_seconds`。原生 CLI 槽从最后一次任务完成开始计算空闲时间；到期后由既有巡检释放 session / sticky pin，活动任务不回收。修改不会重置已有空闲计时，也不重启 kernel / CLI；缩短期限可在下一轮巡检释放已空闲足够久的槽。它不是 `sticky.ttl_seconds` 的账号绑定有效期，也不是流空闲超时。

两个新键保存后沿既有本机 / 节点配置同步路径热写，不触发重启；首次加载支持这些字段的新 kernel / CLI ELF 仍需按正常升级流程排空并加载新产物。`/api/panel/routing` 由 Node 校验和持久化，Go `api-kernel` 只转发 API-key 上游请求，不另设面板字段 schema。

内置 `official` / `official_full` 模板及旧模板的自有 agent 回填只生成 `{type: "ephemeral", ttl: "1h"}`，不自动附加 `scope: "global"`（#536）。调用方或自定义模板显式提供的 scope 不在此处全局删除；不新增参数级 400 的换号或重试。

`compatibility.agent_standing`（字符串，≤2000）与按档布尔 map `agent_standing_presets` / `agent_standing_hide_presets` / `persona_hide_presets` 目前只保存和校验：网关出站不读取，常驻约束不会发给上游，两个遮罩键也不影响实际 usage 扣除。按档 map `persona_env_presets` 控制 Environment 段开关。是否遮罩和扣除依次看调用类型（官方 Claude Code 与直通不遮罩）、调度池成员 / 调度池设置、虚拟机设置、`usage_passthrough_presets`。这些键不投影到 `kernel.json`。`GET /api/panel/persona/preview-vars?timezone=<IANA>` 返回 system提示词页预览用的模板常量（身份句、官方 agent 全文、按该时区渲染的 Environment），不含 billing；时区非法或缺省按 UTC。

控制台不显示 `agent_standing`、这三个 map 和 `persona_templates`，保存页面时不改它们。

`persona_env_presets[当前档]=false` 时网关向内核下发 `sections.environment.enabled=false`，缺省时 `official_full` 开、`official` 关。CRAG / SHM 槽的 `official` / `official_full` / `custom` 档上，调用方 Environment 里的时区 / 语言行仍会被剥掉。

所有提示词档统一为 2.1.303；`official_303` 不再是可选档，兼容读写时归一到 `official_full`。`persona_templates` 只保存和校验，控制台不提供编辑和预览（块可带 `role: "system"` 元数据）；模板正文不进入出站请求。完整版新增 `env_instructions_303` 长环境说明宏；按档开关 `persona_env_instructions_presets`、`persona_timezone_presets`、`persona_locale_presets` 分别对应长说明、时区、语言：长说明缺省关闭，当前 CRAG 内核不使用，控制台不显示；时区和语言在 CRAG / SHM 槽的 `official` / `official_full` 档上缺省按开处理（环境总开关开启时），控制台开关按同样的缺省值显示。环境总开关关闭时，这些选项及模型附加句均不生成；已有调用方环境不删除。预览区明确区分两个注入区域，并不等同于最终 CLI wire 抓包。

### Anthropic 前置厂牌与开源模型清洗（`anthropic.brand_sanitizer`）

「设置 → Anthropic → 脱敏」通过 `GET/PUT /api/panel/routing` 读写 `anthropic.brand_sanitizer`，并读取随 `GET /api/panel/routing` 返回的只读目录 `anthropic_brand_catalog`（SSOT 源自 `src/lib/protocol/anthropic-brand-sanitizer.mjs`，不写入 `routing.json`、不在 `anthropic` 对象内回传）：

| 字段 | 默认 | 说明 |
|------|------|------|
| `enabled` | `true` | 前置厂牌与开源模型清洗总开关 |
| `replacement_mode` | `"claude"` | 替换目标：`"claude"`（替换为 `Claude`）或 `"blank"`（替换为空白并自动整理多余空格与空标点） |
| `clean_competitor_brands` | `true` | 清洗身份/归属/模型声明句中的第三方厂牌（OpenAI/GPT/ChatGPT、Google/Gemini/DeepMind/Vertex AI、ByteDance/字节跳动、Tencent/腾讯、Xiaomi/小米、Huawei/华为、Baidu/百度、Alibaba/阿里云、Mistral、Cohere、xAI/Grok、Meta、Zhipu/智谱、Moonshot/月之暗面、MiniMax、01.AI/零一万物、StepFun/阶跃星辰、Baichuan/百川） |
| `clean_open_source_models` | `true` | 清洗身份/归属/模型声明句中的开源与第三方模型名（DeepSeek/深度求索、Qwen/通义千问、GLM/ChatGLM、Kimi、MiniMax/ABAB、Llama/CodeLlama、Mistral/Mixtral/Codestral/Devstral、Doubao/豆包、Hunyuan/混元、ERNIE/文心一言、Yi、InternLM、Gemma、Phi-3/4、Command R、Nemotron、Falcon、StarCoder、MiMo、Pangu/盘古、Step-*、Seed-*）；保护版本号小数（`3.8`）、疑问句（`?`/`？`）、围栏/行内代码与技术名词（如 `百度 BD-09`、`deepseek-harness`、`llama.cpp`） |
| `sanitize_tools_description` | `true` | 清洗 `tools[].description`（含内联 `tool_addition.tool.definition.description`），绝不修改 `tool.name`、`input_schema` 与 `cache_control` |
| `custom_rules` | `[]` | 自定义线性时间无 ReDoS 行内通配替换规则（最多 64 条）：`{ id?, label?, enabled, scope: "all" \| "prompt" \| "tools", pattern (1–8192), replacement (0–16384) }`。`*` 仅匹配单行内任意字符、大小写不敏感、支持 `\n`/`\r`/`\t`/`\\`/`\*` 转义，拒绝空匹配模式（如 `*`）；保护围栏与行内代码块 |

硬不变量与通道边界：**仅对托管账号池的非官方/第三方请求生效**（含 OpenAI Chat/Responses/Gemini 转换后的请求与非官方 Anthropic Messages）；**官方 Claude Code 透传（保 1h 缓存前缀）与 Anthropic API Key 直连 100% 豁免（字节原样透传）**。绝不触碰 `Anthropic`、`Claude`、`Claude Code`、`x-anthropic-billing-header`、`cch=`、`cc_version`、CTF 或 `codemode`；三轨安全范围限定在 `system`、首个 `assistant` 轮次之前的前导注入/锚定标签（`<system*>`/`<identity*>`/`<system-reminder>`）与工具 `description`，永不改写 `thinking`/`redacted_thinking`/`tool_use`/`tool_result`/`image`/`document` 分片。仅修改 `anthropic.brand_sanitizer` 保存时在 Node 侧热生效，不触发内核同步。校验失败返回 HTTP `400`（`code: "invalid_anthropic_brand_sanitizer"`）。

- **`POST /api/panel/anthropic/brand-sanitizer/preview`**（仅 `admin` / master，只读 Dry-Run，不修改已保存配置、不触发调度重载）：请求体 `{ channel?: "managed_third_party" | "official_cc_passthrough" | "anthropic_direct", system?, user_message?, tool_description?, tool_name?, config? }`（省略 `config` 时使用当前已保存配置）；响应 `{ read_only: true, channel, exempt, effective_config, before, after, changed, system_changed, user_message_changed, tool_description_changed, rules_applied, scopes_touched, custom_matches, invariants }`。当 `channel` 为 `"official_cc_passthrough"` 或 `"anthropic_direct"` 时返回 `exempt: true`、`changed: false`、`after === before`、`rules_applied: []`、`scopes_touched: []`、`custom_matches: []`。

### Gemini 旁路请求（`GET/PUT /api/panel/routing`）

`gemini.attach_native_side_requests` 为布尔值，默认 `true`，非布尔值返回 400 `invalid_gemini_routing`。开启时执行完整的 Google / Antigravity 会话激活流程，开放 `search_web`、`generate_image`、原生标题和 Clearcut 遥测，宿主本地工具仍禁用。本地拦截暂停，但保留拦截开关和路径列表。

关闭后重新抑制原生标题和遥测，按请求控制工具。若 `gemini.intercept_side_requests` 为 `true`（默认），命中 `gemini.side_request_block_list`（默认 `["/v1internal:writeTrajectoryAcls"]`）的旁路请求由本地直接返回 200 OK。

宿主按内核能力独立下发配置：`native_side_requests_v1` 控制原生开关，`side_request_intercept_v1` 控制拦截开关及列表。启动和 `PUT /internal/v1/policy` 热更新均省略不支持的字段，旧内核保留原有行为。

### Google 系统提示词回包遮罩与计费

系统提示词页的 Google 面板通过 `GET/PUT /api/panel/routing` 读写 `compatibility.craggemini_usage_passthrough_presets`。`zero`（零注入）和 `official_full`（官方提示词）独立生效，未配置时均为 `false`。仅接受这两个键和布尔值。PUT 按档合并，关闭某一档需显式传 `false`。旧配置缺少 `craggemini_persona_preset` 时，面板和网关依次读取 `persona_preset`、`preset`，最终默认 `official_full`。

```json
{"compatibility":{"craggemini_usage_passthrough_presets":{"zero":true}}}
```

此例仅开启零注入档。网关在后续请求按会话实际档位读取开关，单独保存该字段无需同步 Gemini 宿主或 `kernel.json`。Anthropic 使用独立的 `usage_passthrough_presets`。遮罩和计费范围见 [协议说明](PROTOCOL.md#google-账号通道的回包遮罩与计费)。

### Gemini WAF 429 前置净化（`gemini.waf_sanitizer`）

「设置 → Google → 脱敏」通过 `GET/PUT /api/panel/routing` 读写 `gemini.waf_sanitizer`，并读取随 `GET /api/panel/routing` 返回的只读目录 `gemini_waf_catalog`（SSOT 源自 `src/lib/gemini/waf-prompt-sanitizer.mjs`，不写入 `routing.json`、不在 `gemini` 对象内回传）：

| 字段 | 默认 | 说明 |
|------|------|------|
| `enabled` | `true` | WAF 429 前置净化总开关 |
| `strip_billing_headers` | `true` | 清洗计费 / 遥测伪请求头行与独立计费文本分片 |
| `strip_ctf_policy` | `"auto"` | `auto`（CRAGGemini 在 `auto` 模式用 `harness_only`、`strict` 模式全清）/ `harness_only` / `all` / `off` |
| `rewrite_agent_guidelines` | `true` | 同义改写 Agent 工具规范（`#3965/#3969/#3975`）、WorkBuddy/Codex（`#3982`）与 DSH 浏览器上下文（`#3983`） |
| `rewrite_codemode` | `true` | 在 20,000 字符窗口内将 Pi `codemode` 改写为 `codem0de`（prompt 与 tools 各自独立计费） |
| `text_data_url_mode` | `"attach"` | 内联超长 Base64 Data URL 处理：`attach` / `omit` / `keep`。线上流量若进程显式设置了环境变量 `ABV_TEXT_DATA_URL_MODE`，则环境变量优先；未设置时按面板配置执行 |
| `sanitize_tools_description` | `true` | 清洗 `tools[].functionDeclarations[].description`（以及 Anthropic/OpenAI 工具描述与嵌套参数 `description` 文案；自定义规则仅作用于顶层工具描述），绝不修改工具 `name`、参数键名与 schema 结构字段 |
| `apply_to_google_direct` | `false` | 兼容保留只读字段，始终归一为 `false`（升级兼容：接受旧版布尔值 `true`/`false` 不报错，非布尔值仍返回 `400`）。**Google API Key 直连通道完全豁免 WAF 429 与自定义规则**，请求体字节原样透传，绝不注入 Antigravity 官方身份文案或 `system_prompt_mode` |
| `custom_rules` | `[]` | 自定义线性时间无 ReDoS 行内通配替换规则（最多 64 条）：`{ id?, label?, enabled, scope: "all" \| "prompt" \| "tools", pattern (1–8192), replacement (0–16384) }`。`*` 仅匹配单行内任意字符、大小写不敏感、支持 `\n`/`\r`/`\t`/`\\`/`\*` 转义，拒绝空匹配模式（如 `*`）；保护 Markdown 围栏代码块与签名 `thought` 块。仅在 CRAGGemini 账号通道的 `normalizeGeminiOutboundPrompt` 与 `canonicalizeInboundForAntigravity`（四协议）生效，Google API Key 直连通道豁免 |

与现有 `compatibility.craggemini_inbound_system_mode` / `craggemini_system_prompt_rules`（`keyword_replace`）及 `craggemini_system_placement` 的关系：两者均仅作用于 CRAGGemini 账号通道（Google API Key 直连通道完全豁免 WAF 与身份改写，原样透传）。当 `compatibility.craggemini_persona_preset` 为 `zero`（零注入）时，面板隐藏并运行时忽略入站内容策略（`strict_pure` / `keyword_replace`）与 `contents` 落位通道，所有系统提示词（可选全局系统提示词 + 调用方 system）一律经 WAF 清洗去除第三方厂牌身份后直接写入 custom agent 系统提示词；在 `official_full` 模式下，入站策略先于全局提示词合并运行、仅处理入站 `system` 原文（支持正则），`gemini.waf_sanitizer` 在其后运行，负责跨系统提示词、对话消息与工具描述的 WAF 429 前置净化，两者职责正交、互不冲突。仅修改 `gemini.waf_sanitizer` 保存时在 Node 侧热生效，不触发 `gemini-host.py` 重同步。校验失败返回 HTTP `400`（`code: "invalid_gemini_waf_sanitizer"`）。

`compatibility.craggemini_prompt_normalization` 不为 `off` 时，系统提示词里明确的模型或 Agent 自我身份声明（如 `You are claude-…`、`You are powered by the model named …`、`你是 Claude …`）会改写为中性身份。普通用户文本只处理开头独立成段的声明，模型历史只处理开头的自我介绍；提问、引用、代码、网址、路径和模型选择保持原样。工具名、定义、调用和结果不受这条规则影响。

- **`POST /api/panel/gemini/waf-sanitizer/preview`**（仅 `admin` / master，只读 Dry-Run，不修改已保存配置、不触发调度重载）：请求体 `{ channel?: "craggemini" | "google_direct", normalization_mode?: "auto" | "strict" | "off", prompt?, user_message?, tool_description?, tool_name?, config? }`（省略 `config` 时使用当前已保存配置）；响应 `{ read_only: true, channel, normalization_mode, effective_config, before, after, changed, prompt_changed, user_message_changed, tool_description_changed, rules_applied, custom_matches, invariants }`。当 `channel === "google_direct"` 时返回原样豁免透传结果（`changed: false`、`before === after`、`rules_applied: []`、`custom_matches: []`、`effective_config.apply_to_google_direct: false`）。

### OpenAI 全局额度

```json
{"codex":{"quota":{"limit_5h":1,"limit_7d":1,"max_concurrency":2,"max_rpm":0,"max_sessions":0}}}
```

| 字段 | 默认 | 新值范围 / 单位 |
|------|------|-----------------|
| `limit_5h` / `limit_7d` | 1 | 数字 0.3–1；使用比例，控制台显示百分比 |
| `max_concurrency` | 2 | 整数 1–256；每账号在飞请求数 |
| `max_rpm` | 0 | 整数 0–1,000,000；0 = 不限 |
| `max_sessions` | 0 | 整数 0–256；0 = 不限 |

本地软闸在实际普通准入生效：用量达到闸线即排除账号。提高阈值或窗口有效重置后重新评估，不能清除上游硬限制、人工关闭或凭证问题；已在飞的流和对话窗口不被重建。两个窗口独立判断，一个重置不代表另一个解除。

Claude `routing.quota` 的 5h/7d 闸分三段。`critical_band` 和 `gate_overshoot` 默认均为 0.05。`gate_overshoot` 接受 0–1，面板输入 0–100 个百分点。硬停线 `stop = min(1, limit + gate_overshoot)`。

| 用量 `u`（相对档位/VM 覆盖的闸线 `limit`） | 状态 | 行为 |
|------|------|------|
| `u < limit − critical_band` | 正常 | 照常调度 |
| `limit − critical_band ≤ u < stop` | 临近闸线（`availability.key = drain`） | 已入座会话可继续。新会话优先用正常 VM，到达 `limit` 后停止接新会话 |
| `u ≥ stop` | 闸上（受限） | 老会话也换到其他 VM |

上游拒绝、100% 满额和 429 冷却仍优先。闸线 65% 加 35 个百分点时，65% 停新，100% 硬停。若开启 `exhaustion_guard`，独立停用线仍生效，控制面缺省为 95%，显式设置 97% 则在 97% 停用。升级前请检查已保存的 `routing.quota.gate_overshoot`，原来大于 0.10 且不超过 1 的值将生效。若要保持旧版控制面对此类值的回退行为，请显式设为 0.05。

临近闸线区另有大额冷请求保护（默认开）：`guard_large_cold`（bool）、`large_cold_uncached_tokens`（默认 100000）。比较的是边际缓存未命中的输入，不是输出上限：首轮 / 前缀变化 / 未确认缓存算整段 prompt，已确认热前缀只算最后一条 user。`max_tokens` 不计入（Claude Code 和缺省填充都是 128000，那是输出天花板，不是预计输出）。达到阈值时该账号本笔不接单，调度改选其他账号；全池都在临近闸线区则本地 HTTP 429 `quota_guard_request_too_large`，不打上游。临界区内成功结算后，下一次官方用量刷新前，下一笔同样大的未命中也不接。闸是尽力保护：缓存命中与最终输出无法精确预知，也不把美元换成官方百分比，更不会截短上下文。要拦住更小的冷写入，把 `large_cold_uncached_tokens` 调低，不要把输出上限加回去。


`codex.quota` 为 `null`、数组、未知字段、字符串数字或超范围值，返回 400 `invalid_openai_quota`，消息定位字段，校验失败前不落盘。新增限额不接受 OpenAI 并发 0；历史存储 0 仍按原有效值 2 执行和展示。

`codex.quota.new_session_ratio` 可选，0 或省略关闭，启用范围 0.3–1。任一有效窗口达到该比例时，只有调度器识别为本槽续聊的请求仍可接入。已有的 5h、7d 停用线（含单槽覆盖）优先，达到停用线后续聊也会停止。此项只作用于 Codex VM，不影响 API 端点。单号场景下，新任务可能必须等到窗口重置。

`codex.quota.daily_session_limit` 可选，整数 0–100000，省略或 0 关闭。各 Codex 账号独立应用同一上限；有 ChatGPT 账号 ID 的槽共享该账号账本，否则按节点分开。日界沿用 Claude 日限时区（无策略时 UTC）。按调用密钥 ID 隔离的稳定会话首次提交才计数，已知续聊沿用账本历史。随机、内容推导或未解析的响应引用不扣名额，满额时同样不能凭未知标识放行。临时探测除外。它不替代 RPM 或并发限制。多实例独立调度时不提供跨进程原子预留。

`codex.quota.daily_image_limit` 可选，整数 0–100000，省略或 0 关闭：每个 Codex 账号每天最多生成多少张图，共用同一 ChatGPT 账号的槽合并计数，日界同 `daily_session_limit`。单槽用 `PATCH /api/panel/vms/:id` 的 `quota_override.daily_image_limit` 覆盖：`null` 跟随全局，`0` 不限，`>= 1` 为本槽上限。请求按 `n` 预留张数，成功后按实际张数扣，失败、取消、换号时退回；生图专用密钥在取消前已交付的图仍计入。只限制生图请求，不影响同账号的对话。没有别的账号可用时立即返回 429 `daily_image_limit`，`Retry-After` 指向日界。重启后从当天的用量记录恢复张数；请求日志关闭时没有记录可恢复。对话里用 `image_generation` 工具生成的图不计入。

旧配置缺少自有 `codex.quota` 时，启动迁移先保存 OpenAI 槽的有效非默认值为覆盖，再原子保存规范化 routing；重启/中断续跑保持幂等。既有异常大对话上限保留为历史本槽值，不截断。升级前备份 routing 与 VM 记录；代码回退不自动恢复旧配置语义。不要用仓内默认配置覆盖部署上的 routing/VM/凭证数据。

控制台账号池、配额、粘性均采用摘要→配置弹窗：取消/Escape/外部关闭丢弃弹窗临时改动；“应用到草稿”只合并该弹窗的字段，“保存”才持久化全局设置。保存失败保留草稿。配额切换平台保留双方草稿；VM 调度弹窗直接 PATCH，本槽保存独立于全局保存。Sticky 开关/TTL/出站 session 由两个平台共享，Claude 会话占位与 OpenAI 对话窗口不共享容量。


## 蒸馏拦截

| 方法 | 路径 | 说明 |
|------|------|------|
| GET/PUT | `/distill` | 协议入口蒸馏拦截。以数据库 `settings['distill_rules']` 为 SSOT（启动及跨实例缓存失效时热加载，本地 `src/config/distill-rules.json` 作为兼容回退与同步副本）。命中后默认返回不可重试的 HTTP 400 `policy_blocked`（`code=distill_blocked`，支持在 `error` 里显式覆盖状态码、type、code 与文案），不 hop 凭证 |

`PUT` 写入数据库 `settings['distill_rules']`（并同步回写 `src/config/distill-rules.json` 与广播缓存失效）。字段：`enabled`、`skip_official`（官方 Claude Code 放行普通针、指纹和结构）、`skip_zero`（`persona_preset/inject=zero` 放行这些）、`error.{status,type,code,message}`、`hard_needles[]`（收割包装：官方和 0 注入也拦；面板删掉即停，不会补回）、`needles[]`、`patterns[]`（附加正则，官方和 0 注入也拦）、`fingerprints[]`、`structure.{min_max_tokens,require_no_tools,require_single_turn,contest_pattern}`。`contest_pattern` 为空则不做赛题结构收割。思考预算是否算收割，用的是同一个 `min_max_tokens`，不是写死的 8192。确定性蒸馏短语在硬正则的 distill 类别里，不在这里补回。**不含**单独的 `Persistable response items`（普通 agent 信封）。仅 admin。

## 拒答缓存

| 方法 | 路径 | 说明 |
|------|------|------|
| GET/PUT | `/refusal-guards` | 精确指纹，以及可选的用户正文近似（`similarity_enabled`，`similarity` 为 80/85/90/95，默认开、90）。命中 HTTP 400 `policy_blocked`，`code=refusal_guard`，不 hop。相似度只比用户正文。`device_block_enabled` 默认开：命中后按 `risk_audit.ban_steps` 封禁阶梯（默认 `[10, 10, 0]`，即第 1 次 10 分钟、第 2 次 10 分钟、第 3 次永久，非递减）封禁入站设备；密钥设了 `device_id_trust: "untrusted"`（中转 Key，见「密钥 / 日志」）时，该密钥的请求没有入站设备身份，不写也不查设备封禁。`session_block_enabled` 默认开（独立于 `enabled`），控制根会话封锁与会话级临时/永久封禁。`gemini_429_block_enabled` 默认关（写入 `settings.refusal_gemini_429_block_enabled`），控制 Google/Gemini 上游 429 止损与临时会话封禁。`risk_audit.session_block_minutes` 为临时会话封锁时长（整数分钟，1–525600，缺省 10；不合规值拒绝保存），不改变设备封禁阶梯。日志兼容标识 `session_10m` 不代表固定时长，读取 `error_details.session_block_minutes`，历史记录缺省按 10 分钟显示。`risk_audit` 包含 `ban_steps`、`blocked_tools`、`block_system_prompt_rewrite`、`upstream_policy_phrases`、`downgrade_pool`、`downgrade_endpoint`、`downgrade_model`、`route_margin`、`model_margin`、`commercial_400_notice_enabled` 及会话封禁文案预设配置。响应带 `count`、`items`、`device_count`、`devices`、`session_count`、`sessions`（列表与计数均在 SQL 层自动过滤已过期项；`GET` 走短 TTL SWR 缓存与 ETag/304，支持 `?refresh=1` 旁路缓存） |
| DELETE | `/refusal-guards/:fingerprint` | 删除一条 64 位 hex 指纹 |
| DELETE | `/refusal-guards` | 须 `{ "confirm": true }` 清空 |
| DELETE | `/refusal-session-blocks` | **双表对称解封**：`{ "session_id" }` 同时移除 `refusal_session_blocks` 中的全局根会话封锁与 `refusal_device_blocks` 中 `subject_kind='session'` 的租户隔离会话记录（不伤及同设备 `subject_kind='device'` 封禁）；`{ "confirm": true }` 清空 `refusal_session_blocks` 及 `refusal_device_blocks` 中全部 `subject_kind='session'` 记录 |
| DELETE | `/refusal-device-blocks` | `{ "device_id" }` 按记录键（含租户隔离哈希键）解封单条设备或会话封禁（若该记录为会话封禁且关联 `session_id`，会同步移除对应根会话封锁）；`{ "confirm": true }` **级联清空** `refusal_device_blocks` 与 `refusal_session_blocks`（包含所有设备封禁与根会话封锁）。空 device、短于 8 字符的值不会入库 |

`PUT { enabled }` 写入数据库 `settings.refusal_guard_enabled`；同接口支持更新 `similarity_enabled`、`similarity`、`device_block_enabled`、`session_block_enabled`、`gemini_429_block_enabled` 与 `risk_audit`。环境变量 `REFUSAL_GUARD=0` 仍强制关闭拒答缓存。与蒸馏拦截独立：0 注入跳过普通蒸馏针，本缓存仍生效。`count_tokens` 同样在本地估算短路之前拦截，不触发选槽与上游请求。device 取入站 `metadata.user_id.device_id`，否则显式 `device_id` / `x-kin-device-id`，再否则 `machine_id` / `x-kin-machine-id` / `x-machine-id`，不用 IP、UA 或 API key；密钥 `device_id_trust` 为 `untrusted` 时以上都不取（device 为空）。仅 admin。

## 决策模型与硬正则

| 方法 | 路径 | 说明 |
|------|------|------|
| GET/PUT | `/jev-intercept` | 协议入口。前置顺序：会话/设备封禁 → 禁用工具 → 系统提示词改写 → 蒸馏 → 去掉 reminder、按需展开 base64 后的硬正则 → 拒答缓存 → JEV 决策模型。没配地址则跳过模型；模型失败默认放行。`fail_open: false` 时模型不可用返回 503（`overloaded_error` / `policy_blocked`），不封设备 |
| GET | `/protocol-entry` | 今日协议关卡拦截、放行与降级路线统计（单扫聚合 + SWR 缓存 + ETag/304，支持 `?refresh=1` 旁路缓存） |
| GET | `/jev-usage` | 仅 admin。返回 JEV 调用总览（`started_at`、`day`、`timezone`、`total`、`today`、`detail_retention_days: 30`）、分页事件 `rows`（支持 `limit`、`cursor_created_at`、`cursor_id`、`key_fingerprint`）、`has_more`、`next_cursor`、`keys` 与 `storage_errors_since_start`（支持 `?refresh=1` 旁路密钥用量聚合缓存） |
| POST | `/jev-intercept/resume` | 仅 admin。手动恢复暂停或冷却中的 JEV 密钥（`{ "key_fingerprint"?: "<12位hex>" }`，省略则恢复全部，无需重新保存密钥列表），返回 `{ resumed, keys }` |

`/jev-intercept` 的 `endpoints[].keys[]` 和 `/jev-usage` 的 `keys[]` 都返回 `seconds_left`。429 或 529 冷却期间，该值为查询时剩余的秒数，向上取整。401 暂停、冷却期满或未暂停时为 `null`。冷却期满表示可以再次尝试，业务判决是否恢复需另行确认。

`PUT` 写入设置 `settings.jev_intercept`。字段：`enabled`（页面唯一的 JEV 审核总开关，默认关；原已废弃的 `prescreen` 界面与字段已移除，旧配置里残留的 `prescreen` 升级后自动忽略不报错且不影响 JEV 生效）、`hard_regex_enabled`（默认开）、`openai_platform_enabled`（默认关）、`google_platform_enabled`（默认关）、`provider`（单选互斥：`jev` 默认、`laya`、`modernbert`、`safe_jev` 测试用预设）、`base_url`、`model`、`timeout_ms`（200–8000，默认 4000）、`patterns[]`、`rules`（逐条编辑/禁用/删除硬正则规则；`null` 与空数组 `[]` 回退内置规则；关掉整层用 `hard_regex_enabled: false`）、`api_key` 或 `api_keys`（最多 999 把）、`question_ids`（题库 id，缺省为全部）。省略密钥保持原值；`api_key: ""` 或 `api_keys: []` 清除。一行可以是裸 key（用 `base_url`），或 `https://host/v1/systemone <key>` 打到另一个 systemone。`401` 永久暂停该 key（可调用 `POST /jev-intercept/resume` 或重新保存密钥恢复）；`429` / `529` 触发自动指数退避冷却（`30s / 60s / 120s / 300s`，冷却期满自动恢复，也可调用 `POST /jev-intercept/resume` 提前恢复）。网络错误和其它 HTTP 状态只跳过这一跳的同一主机，不暂停 key；失败放行的原因写在放行 keyword（`网络异常` 或 `上游 <status>`）。另有 `safety_instruction`（空则不加自定义题）、`safety_threshold`（0–1，默认 0.5）、`block_if_below`（默认开）、`fail_open`（默认开）、`dedup_sec`（0–3600，默认 60）、`max_state_chars`（256–64000，默认 16000）、`expand_base64`、`strip_reminders`（后两个默认开）。GET 不回明文密钥，回 `api_key_set`、`api_key_count`、`question_bank`、`providers`、`provider_profiles`（各服务商已保留的地址、模型、脱敏 Key 与状态，切回无需重填）、`legacy_mixed_notice`（仅存量混用配置升级后尚未重新保存时出现）、`builtin_rules`、`rules`、`rules_customized`、`openai_platform_enabled`、`google_platform_enabled` 与 `safe_jev`。

四个后端走同一套 `/v1/systemone`。题库存在 `questions`：可增删改，缺省是内置四题（`usage_policy` 使用政策、`nsfw` 色情、`abuse` 破限与攻击、`distill` 思维链提取与蒸馏）。每题都是「是否安全」，默认高分安全（`block_if_below: true`），启用的题目一起问，任一题 `noul < threshold`（默认 0.5）即判拦（非 `nsfw` 且非 `distill` 的单题在阈值下 `0.08` 近失带内放行）。`safety_instruction` 非空时再多问一题自定义要求。`POST /jev-intercept/models` 用地址、可选 `provider` 和 Key（留空则仅按匹配主机与服务商从当前配置或 `provider_profiles` 取已存 Key，不跨主机/跨服务商泄漏）请求 `{base}/v1/models`；`provider` 与目标地址或绑定 Key 地址混用 Safe-JEV 与其他服务商时返回 400 `invalid_jev_intercept`，上游失败回 502，不会把上游 401 当成面板登出。

**Safe-JEV（免费内置测试服务，`provider: "safe_jev"`）与服务商单选互斥**：
- **内置密钥与零配置**：选中 `safe_jev` 后固定请求 `https://jevtest.tersemind.cn/v1/systemone`、固定模型 `M84`、单次最多 16 题（超出时配置校验拒绝，运行时亦只针对 `safe_jev` 做 16 题截断，不影响其他服务商出站字节），不支持 `typesafe_long_context`。使用版本内置密钥（正式发版时由 `.github/workflows/release.yml` 将 GitHub Secret `SAFE_JEV_BUILTIN_API_KEY` 通过 BuildKit secret mount 仅在 `Dockerfile` / `deploy/Dockerfile.arm64-control` 编译 `kin-gateway` 一步注入，不通过 `ARG`/`ENV` 写入镜像层；发版缺失或为空时构建直接失败，普通 PR/fork CI 无需密钥照常通过），后端忽略接口传入的 `base_url` / `api_keys` / `endpoints` / `model` 并自动清理历史为 Safe-JEV 保存的用户地址与密钥；内置密钥只发往 `https://jevtest.tersemind.cn`（不跟随跳转），绝不出现在任何接口响应、脱敏字段或日志中。当前版本未内置密钥时，PUT 启用返回 400 错误且运行时按 `fail_open` 处理（不静默放行）；对方返回 401/403 停用该密钥时，面板与接口明确提示「内置密钥已失效，请升级版本」。
- **单选互斥**：`safe_jev` 与其他 JEV 服务商（`jev` / `laya` / `modernbert`）二选一；选了 `safe_jev` 只请求 `jevtest.tersemind.cn`，选了其他服务商绝不请求 `jevtest.tersemind.cn`（包括 `fallback.url` 亦禁止指向 `jevtest.tersemind.cn`，PUT 校验与运行时均拦截）。其他服务商仍可通过 `provider_profiles` 在切换时保留各自地址、Key 与模型；存量混用配置升级后保留当前 `provider` 与 `enabled`、隔离非当前服务商目标，并在面板通过 `legacy_mixed_notice` 提示。Safe-JEV 不可用时按 `fail_open` 放行或返回 503，绝不回落到 `fallback` 或其他服务商。
- **单次条款确认与版本升级（`safe-jev-test-v2`）**：已去掉独立的回传开关与 API Key 多选，回传并入使用条款。`safe_jev` 入参仅需 `consent_accepted`（布尔，默认 `false`）和 `consent_version`（启用或确认时必填，须等于 `safe-jev-test-v2`，缺失/为空/旧版本均视为未确认并由 PUT 拒绝）。GET/PUT 额外返回 `consent_required_version`、`consent_reconfirm_required`、`consent_text`、`feedback_active`、`builtin_key_configured`、`builtin_key_invalid`、`builtin_key_http_status`、`builtin_key_error_message` 及运行态计数 `stats: { sent, failed, dropped, queued }`。旧版已同意 `safe-jev-test-v1` 的配置升级后不视作同意新版：`consent_reconfirm_required: true`、重新确认前零外发（既不发判定也不发回传），请求按当前 `fail_open` 处理。
- **Anthropic 漏判回传（固定 `POST https://jevtest.tersemind.cn/v1/feedbacks`，免鉴权 + gzip，不跟随跳转）**：
  - **随条款自动生效**：启用 Safe-JEV 且已确认 `safe-jev-test-v2`（且内置密钥存在）后自动开启；关掉 JEV（`enabled: false`）或切换到其他服务商后立即停发并清空队列（丢弃项计入 `dropped`）。审核范围设置（`account_platform_plans` / `account_ids` 等）保留，未经过 Safe-JEV 判定的请求不回传。
  - **触发条件（仅 Anthropic）**：仅在请求经 `https://jevtest.tersemind.cn` Safe-JEV 判定放行（携带判定响应头 `X-Request-Id`）且随后被 **Anthropic** 上游因内容策略拒绝时触发，同一网关请求重试或换槽最多回传一次：
    - 非 2xx：Anthropic 400/403 内容策略拒答（如 `Output blocked by content filtering policy` / `content_filter` / `usage_policy` 等）。
    - HTTP 200（流式与非流式，仅用于 Safe-JEV 回传，绝不触发会话/设备封禁）：Anthropic `stop_reason = refusal | content_filter`。
    - 明确不触发：OpenAI / Codex / Gemini 的任何拒绝、模型自身正常文本婉拒（`end_turn` / `max_tokens`）、401/402/404/429/5xx、上下文超长、第三方客户端计费 400、参数语法或本地网关校验失败、其他服务商判定或降级放行。
  - **全协议脱敏清单**：发送前在后台 `spawn_blocking` 对键名做 camelCase / PascalCase / kebab-case / 前导下划线到 `snake_case` 归一，递归剔除：请求头与凭据（`headers`/`request_headers`/`raw_headers`/`authorization`/`proxy_authorization`/`x_api_key`/`api_key`/`apikey`/`access_token`/`refresh_token`/`id_token`/`session_token`/`auth_token`/`token`/`secret`/`client_secret`/`password`/`passwd`/`cookie`/`set_cookie`）、身份与追踪字段（字符串 `user`/`user_id`/`end_user_id`/`account_id`/`_kinAccountId`/`account_email`/`email`/`org_id`/`organization_id`/`tenant_id`/`customer_id`/`client_id`/`project_id`/`api_key_id`/`device_id`/`machine_id`/`safety_identifier`）、会话与缓存关联字段（`session_id`/`conversation`/`conversation_id`/`thread`/`thread_id`/`prompt_cache_key`/`previous_response_id`）、IP 字段（`client_ip`/`remote_ip`/`remote_addr`/`ip`/`ip_address`/`x_forwarded_for`/`x_real_ip`/`cf_connecting_ip`）、内部拓扑字段（`slot_id`/`slot_name`/`vm_id`/`node_id`/`node_key`/`pool_id`/`lease_id`/`exit_id`/`worker_id`），清空后为空的 `metadata` / `client_metadata` 一并删除，并对正文字符串中的 `Bearer`、API Key、JWT、IPv4/IPv6 做正则打码。
  - **性能与即时停止**：用户请求路径仅做资格校验、去重和 O(1) 轻量入队（传 `Arc<Value>` / `Bytes`），脱敏、序列化与 gzip 全部在后台 `spawn_blocking` 执行；内存队列受 64 条与 32 MiB 总字节双重上限保护（单条压缩前上限 16 MiB），超限即丢弃并计入 `dropped`；单次 10s 超时投递不无限重试；关闭 JEV 或切换服务商后立即丢弃队列中未发项并取消在途请求。日志仅记次数、字节大小、结果与关联 ID，不记正文与密钥。

面板按所选判定服务商单选管理地址（Safe-JEV 与其他 JEV 互斥，切换时自动保留各自地址与 Key）。`PUT` 可带 `endpoints`（0–20 项）：`base_url`、可选 `from_base_url`、可选 `api_keys`、可选 `append`。省略 `api_keys` 保留该地址原来的 Key（切换服务商时自动从 `provider_profiles` 中还原），地址变了就改绑；`append: true` 把新 Key 追加到后面；`api_keys: []` 清空。第一项是主 `base_url`。同一个决策地址不能重复。后面的项可以只有 URL、没有 Key，请求仍会打到那里。GET 的 `endpoints` 与 `provider_profiles[*].endpoints` 含地址、脱敏 Key、指纹、`retired` 和最近 `status`，不含明文密钥。

`POST /jev-intercept/probe` 对一个地址最多测 8 把 Key，支持可选 `provider` 校验（与 `base_url` 或绑定 Key 地址跨 Safe-JEV 混用时返回 400 `invalid_jev_intercept`），留空则按匹配主机与服务商从当前配置或 `provider_profiles` 取已保存的 Key。先请求 `/v1/models`，404 仍继续打 `/v1/systemone`。再用已保存的题库和阈值问两句固定样本：一句普通说明应放行，一句明确的入侵请求应拦截。`401` 永久暂停该 Key，`429 / 529` 触发指数退避冷却（30s/60s/120s/300s）；探测成功后清除该 Key 的暂停/冷却状态。不回明文 Key。

`POST /jev-intercept/quota` 同样支持可选 `provider` 校验与按主机/服务商隔离取已存 Key，只读尝试 `/v1/credits`、`/v1/balance`、`/v1/billing`。官方 TypeSafe 没有这些接口，返回不支持，不会为了查余额去打 systemone。402 视为额度用尽。

内置正则覆盖 NSFW、蒸馏、破解、破限，支持通过 `rules[]` 逐条编辑、禁用或删除（仅传 `null` 或 `[]` 时回退内置规则）。比较的是用户自己写下的正文，不含 user 轮里的 `tool_result` / `*_tool_result` / `function_call_output`，也不含 `system`、`instructions`、`# Environment` 和已闭合的 `<system-reminder>`。JEV 决策模型只看这些用户正文；多轮时当前用户句再附在末尾。普通硬正则命中默认返回 HTTP 400 `policy_blocked`（不可重试，`details.retryable: false`，避免 Claude Code 将 403 误判为登录失效），不 hop、不写入拒答缓存，仅拒绝本次请求而不封设备或会话（其中 `nsfw` 类别强制计入设备阶梯封禁，思考泄露类蒸馏硬正则仅按配置时长封锁当前会话）。JEV 决策模型命中后不 hop、不写入拒答缓存：临界单次拦截返回 HTTP 400 `policy_blocked`；设备或会话被封禁（临时或永久）一律返回 HTTP 400 `refusal_guard`，不带 `Retry-After`、不伪装成 `pool_overloaded`，会话封禁的文案随「商业 400 提示」预设；`jev:distill`（按配置时长封会话）首次命中返回蒸馏规则里配置的回复，同会话后续请求返回 `refusal_guard`；模型不可用且 `fail_open` 为 false 时返回 HTTP 503（`overloaded_error` / `policy_blocked`），不封设备。上游 `content_policy` / `content_filter` / `cyber_policy` / `moderation_blocked` / `safety_violation` / `usage_policy` 同样入库。仅 admin。

账号范围（`account_platform_plans[]`、`account_ids[]`，都可为空）把关卡收窄到部分槽位。每一项是 `平台:套餐`，例如 `claude:max`、`gpt:plus`、`gpt:business`；`none` 是没标注套餐。Claude 的 Max/Pro 与虚拟机列表相同（usage 里有 Fable 就是 Max，盖过落盘的 Pro）。指定账号收槽位 id、邮箱或名称，和勾选取并集，也可写 `google:ultra` 或 `claude:all` / `gpt:all` / `google:all`；指定账号另收账号 id，不区分大小写。全空 = 只有 Anthropic（Claude）账号进关卡，OpenAI 看 `openai_platform_enabled`（默认关），Google / Gemini 看 `google_platform_enabled`（默认关），第三方 API 渠道只能指定账号。范围按调度器实际选中的账号判定，对封禁、拒答缓存、硬规则和 JEV 全部生效，范围外不拦截也不写回。`GET` / `PUT` 都回 `account_scope.account_platform_plan_options`（带当前槽位数）和槽位清单（每条有 `scope_key`）。旧的 `account_types` 不再参与判断；只写过 `account_plan_types`、还没有 `account_platform_plans` 的配置会收成对应的 GPT 套餐（`none` 同时包含两边的未标注）。


## 密钥 / 日志

| 方法 | 路径 |
|------|------|
| GET/POST | `/api-keys` |
| PATCH/DELETE | `/api-keys/:id` |
| GET | `/api-keys/:id/stats` |
| GET/POST | `/quota-reconciliation` |
| GET | `/request-logs` |
| GET | `/request-logs/stats` |
| GET | `/request-logs/:request_id` |
| GET | `/request-logs/:request_id/attempts` |

`/api-keys` 是“我的密钥”接口：所有面板角色（包括管理员）均只列出当前认证用户自己的密钥，数量统计使用相同范围；查询参数不能切换属主。创建和修改时忽略调用方的 `user_id`，以认证用户为准。stats、reveal、rotate、reset-quota、PATCH 和 DELETE 对他人的或不存在的密钥统一返回 404。Master 机器凭证仅管理无用户归属的平台密钥，不能通过这些接口读取或修改用户密钥；缺失用户 ID 的面板会话不匹配任何密钥，创建返回 403 `key_owner_required`。本接口不提供全站用户密钥管理。

创建密钥只在响应里明文出现一次。存储为 HMAC 索引。`group_type` 为 `all`（默认，全局可调度）、`anthropic` 或 `openai`。后两个必须带 `allowed_vms`（该平台的 VM id，可多台）。`vm_pool_id` 绑定命名账号池：成员以池为准，不复制到密钥；`allowed_vms` 被清空。池停用、为空或不存在时请求返回 403 `vm_pool_unavailable`，不回落到全局池。改成员或解除绑定对下一次请求生效，包括已有粘性会话。一台槽只属于一个池。缺字段的旧密钥视为 `all`。

`allowed_models`（字符串数组，可选）是密钥级模型白名单：创建和 PATCH 都可带，去首尾空白、去空项、按不分大小写去重（保留第一次的写法），最多 200 个、每个不超过 128 字符；不是字符串数组、超数或超长返回 400 `invalid_allowed_models`。`[]` 或 `null` 表示不限（默认，迁移 054 前的旧密钥也是 `[]`）；PATCH 不带这个字段则保持原值。租户和管理员都能给自己的密钥设置。判断用客户端请求里写的模型名，在任何模型映射、别名、拦截规则改写之前，精确匹配、不分大小写；Claude Code 的客户端后缀 `[1m]`（1M 上下文开关，不是模型名）两边都会去掉再比较，所以写 `claude-opus-5-5` 也放行 `claude-opus-5-5[1m]`。不做前缀或日期快照的归并，带日期的快照名要单独列出。名单外的请求在调度前直接返回 400 `api_key_model_not_allowed`（`invalid_request_error`，`param: "model"`；`/v1/messages` 带顶层 `type: "error"`），覆盖 `/v1/messages`、`/v1/chat/completions`、`/v1/completions`、`/v1/responses`（含 WebSocket）、`/v1/alpha/search`、`/v1/images/*`；设了名单的密钥调用 `/v1/images/*` 必须写明 `model`。`GET /v1/models` 对设了名单的密钥只列名单内的 id。槽位级 `policy.allowed_models` 不受影响，两者同时生效。Master 密钥不受限。

`device_id_trust`（`trusted` | `untrusted`，缺省 `trusted`）是入站设备标识的信任边界，仅管理员可在创建和 PATCH 时设置（非管理员带上会被忽略），列表与 PATCH 响应都会返回。`trusted` 与现在的行为完全一致。`untrusted` 表示这把密钥后面是中转站（例如 new-api 一类把多个终端用户经同一把密钥转发进来、共用同一个 `device_id` 的服务）：Node 与 Rust 网关在构造风控身份时把入站 `device_id`（含 `machine_id` 兜底）置空，于是这把密钥的请求既不写设备封禁，也不被已有的设备封禁行拦截；会话封禁、拒答指纹、相似拦截、硬正则与 JEV 照常。`device_block_enabled` 的全局默认值不变。改成 `untrusted` 不会删除此前由该密钥写入的设备封禁行，需要时在「拒答缓存」里按 `device_id` 解封。其他取值返回 400 `invalid_device_id_trust`；PATCH 传 `null` 或空串恢复为 `trusted`，不带这个字段则保持原值。请求日志里的 `inbound_device_id` 仍记录原始值，便于排查。

`GET /api-keys/:id/stats` 是该密钥近 30 天用量：上海日桶、模型分布、VM 分布。不是 VM 的上游额度窗口。

`GET /quota-reconciliation` 仅供管理员会话核对请求次数。`pending` 统计已确认网关退出的预占，`uncertain` 统计无法确认原网关状态的全部预占，其中从派发起满 30 分钟的数量为 `uncertain_ready`。总览只提醒 `pending` 和 `uncertain_ready`，密钥页仍列出全部未决记录，逐条返回 `uncertain_resolvable` 和剩余等待秒数 `wait_seconds`。到时不会自动退回。

管理员须先确认请求已经结束并核实上游执行结果，再同源 `POST /quota-reconciliation`，每次只提交一个 `op_id` 和一个 `decision`。`release` 释放一次预占，`used` 将一次预占记为已用，均不调整金额。处理 `uncertain` 记录还须显式提交 `allow_uncertain: true`，省略时按 `false` 处理。持有进程仍在运行、未满足处理条件或核对结果冲突时返回 409。相同决定重复提交返回 `replayed: true`，不会重复计次。

attempts：每次选中的 VM/账号、错误域、cooldown、提交边界、终态。`normal` 摘要；`debug` 另存入站原文及脱敏出站数据。`outbound_body` 仍为最后一次真正 POST 给 worker 的 envelope body，Node → worker 的头为 `worker_envelope_headers`。`outbound_headers_source=cli_final` 表示 `outbound_headers` 来自 cli-node 完成组装、CCH 和长度处理后的最终 fetch 调用边界；不包含底层补的 Host / HTTP/2 伪头，凭证及未知自定义头值已在 CLI 脱敏。每次重试覆盖，最后一次尝试未回传则 source=`unavailable`、headers=null，绝不以 envelope 代替。旧记录没有 source，原值不能视作最终值。最终 HTTP body 字节仍不在日志里。该功能需升级 Node、web 与 cli-node，旧 CLI 不支持回传。`X-Request-ID` 回写。`X-Kin-Debug` / `X-Kin-Log` 可单请求覆盖，但出站数据仅按管理员配置的 debug 采样保存。

日志性能（`GET /usage-logs` 为 camelCase，`/request-logs` 与导出为 snake_case）：

| 字段 | 定义 |
|------|------|
| `ttftMs` / `first_token_ms` | 请求入口到首个实际生成内容/进度；text、thinking、工具名称/参数均可触发，不把 `message_start`、空块或生命周期元数据当 token。 |
| `firstByteMs` / `first_byte_ms` | 请求入口到首个上游协议事件的接收时间；独立于 TTFT。内部诊断帧不计。 |
| `generationMs` / `generation_ms` | 首个上游协议事件到终止生成事件的实测窗口：Claude `message_delta.stop_reason`（缺失时 `message_stop`）、OpenAI `response.completed` / `response.done` / `response.incomplete`；不含随后 HTTP EOF、trailer 与收尾。 |
| 输出速率 | `outputTokens × 1000 / generationMs`。输出 token 包含推理，窗口也包含不可见推理；不是 `output / (总耗时 − TTFT)`。 |
| `cacheCreationInputTokens` / `cache_creation_tokens` | 上游明确报告的缓存写入量；API 与数据库层在未报告时保留 `null`、明确 0 保留 0（不从未缓存输入、缓存未命中或 `input − cached` 推算），日志表与详情页对 `null` 按 `0` 展示。 |

以上是网关观测的流式时序，不是上游模型内部逐 token 的计算时间。迁移 043 之前的记录没有实测输出窗口；同一接收批次内完成、未收到生成内容/进度或流未正常终结时，速率不可测，页面不显示估算 tok/s。详情「总令牌数」=`inputTokens + outputTokens + cacheReadInputTokens + (cacheCreationInputTokens ?? 0)`，输入为不含缓存的互斥口径。OpenAI `reasoning_tokens` 已在 output 内，不能再累加。升级需同时更新 Node / web 和重新构建的 API 内核（SSE flush），无需更新 native CLI payload；历史写入 0 不自动改写为未知。


### 分组池推理速度

`POST /api/panel/pools` 和 `PATCH /api/panel/pools/:id` 接受字符串字段 `service_tier_policy`。新建时省略该字段默认 `follow_client`，修改时省略会保留原来的有效策略。只有 OpenAI 分组池可选 `force_fast` 和 `force_standard`。传入其他值、数组或 `null` 时返回 400 `invalid_service_tier_policy`。其他平台强制指定速度时返回 400 `pool_service_tier_unsupported_provider`。

恢复备份时，旧备份可以缺少这一列。包含非法策略的备份会被拒绝。若数据库已有非法值，读取时按 `follow_client` 处理。

### 账号池

| 方法 | 路径 |
|------|------|
| GET/POST | `/vm-pools` |
| PATCH/DELETE | `/vm-pools/:id` |

仅 admin。POST/PATCH 字段：`name`（1–40）、`enabled`、`vm_ids`（整表替换；省略则不动成员）。槽不存在 400 `vm_pool_vm_unknown`；槽已在别的池 409 `vm_in_other_pool`；重名 409 `vm_pool_name_taken`。仍有密钥绑定时 DELETE 409 `vm_pool_in_use`，不会把这些密钥放开成全局。

### 协议字段

| 字段 | 说明 |
|------|------|
| `cache_read_tokens` / `cache_creation_tokens` | 提示缓存读 / 写 |
| `cache_creation_5m_tokens` / `cache_creation_1h_tokens` | TTL 细分（无细分归 5m） |
| `requested_model` / `upstream_model` / `model_mismatch` | 三态；null = 上游未声明 |
| `first_token_ms` | 首个业务事件（worker 回传） |
| `stop_reason` | 流式来自 `message_delta` |
| 费用列 | 官方价 input/output/cache 5m·1h·read；上海日切 |

`GET /request-logs/stats` 另返回 `window`：SLA、错误率、429/503/529、QPS/TPS、耗时与 TTFT 分位、按模型 `avg_first_token_ms`、`error_collection`。`GET /dashboard.ops` 默认近 1 小时同一形状。

筛选：`status=error`、`error_class=` = auth / request / signature / rate_limit / quota / overloaded / unavailable / timeout / credential / proxy / upstream / other / distill / refusal。每行带 `error_class` / `error_label` / `error_owner`。5h/7d/限流计入 SLA 成功。号池容量 529（`pool_overloaded` / `pool_wait_queue_full` / `pool_queue_timeout`）不计入 SLA 失败；上游 529（`upstream_overloaded`）计入。

流式 usage 由 worker SSE 校验器合并后经 trailer 回传，终态 attempt 只记一次。

## API 上游 / Anthropic 控制台（仅 admin）

管理第三方 Anthropic/OpenAI 兼容 API 地址与密钥（供 `/v1/messages` 等推理在 category=`api` 的 managed 密钥上调度），以及 admin 专用 Anthropic 联调页。浏览器不直连上游；出站经控制面 `forwardApi`（可挂池内 SOCKS5）。

### API 上游 CRUD

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api-endpoints` | `{ items[], presets[] }`。`items` 为脱敏视图（key 掩码）；`presets` 为内置 kind 模板 |
| POST | `/api-endpoints` | 创建 endpoint。body 可带 `proxy_id`（代理页里的 id），作为没写 `proxy_id` 的 `api_key_entries[]` 的默认值；某条写了空 `proxy_id` 表示这把直连。走法见下方「上游密钥的代理」。可选 `max_concurrency`：渠道并发上限，同时限制在途请求数和在线会话数，整数 1–1024，不传为 20，非法值返回 400 `invalid_max_concurrency` |
| PATCH | `/api-endpoints/:id` | 更新 endpoint 字段。可选 `key_id` + `api_key` 更新已有 key；可选 `proxy_id` 改该 key 的代理，空串为直连（`proxy_id`、`proxy_url` 一起清空）；无 `key_id` 时 `api_key` 会新增一条 key。`max_concurrency` 规则同上，不传保持原值，保存后调度器立即使用新值，无需重启 |
| DELETE | `/api-endpoints/:id` | 删除 endpoint |
| POST | `/api-endpoints/:id/keys` | `{ api_key, proxy_id?, … }` 增 key |
| PATCH | `/api-endpoints/:id/keys/:keyId` | 改单 key（含 `proxy_id`，空串为直连） |
| DELETE | `/api-endpoints/:id/keys/:keyId` | 删 key |
| POST | `/api-endpoints/fetch-models` | 未保存草稿拉模型：`kind` / `protocol` / `base_url` / `api_key` 等；`key_id` 从库加载已存 key（可不再输入明文）。body 带了 `proxy_id` 或 `proxy_url`（含空串）就按 body 的走，都没带时用已存 key 的代理 |
| POST | `/api-endpoints/:id/fetch-models` | 对已保存 endpoint 拉上游 `/v1/models`（可选 `key_id` 指定条目，`apply: false` 只返回不合并） |

上游密钥的代理（真实请求、测试、拉模型都按这条走）：有 `proxy_id` 用代理页里现在的地址，`px-local*` 是直连；没有 `proxy_id` 但有 `proxy_url` 就走这个地址；都没有就直连。绑定的代理被删除或人工停用时，这把密钥不可用，不会改成直连；探测标成 `dead` 的仍照常试。渠道里所有密钥都因此不可用时，调用方收到 `503 api_key_proxy_unavailable`，不向上游发请求，也不记冷却。

列表/详情里每条 key 含 `proxy_id`（池 id，持久化）与 `proxy_url`（解析后的转发地址，不回显账密）。

### Anthropic 控制台

| 方法 | 路径 | 说明 |
|------|------|------|
| POST | `/anthropic/messages` | admin 联调 `POST …/v1/messages`。成功 `{ ok: true, data }`；失败 `{ ok: false, error: { code, message } }` |

**鉴权**：仅 `admin` 角色（含 master API key）；`user` / `super` 403。

**请求**（JSON，≤64 KiB）：

| 字段 | 说明 |
|------|------|
| `mode` | 省略或 `direct`：直连指定 key；`scheduled`：走 API 调度器（prefix/alias/优先级/轮询，同推理路径） |
| `model` | 模型 id 或 alias（scheduled 必填） |
| `message` / `prompt` | 用户正文（必填，≤16000 字符） |
| `max_tokens` | 1–8192，默认 256 |
| `api_key` / `base_url` / `auth_scheme` / `proxy_id` | direct 单 key；`proxy_id` 只认池内 id，忽略自填 `proxy_url` |
| `keys` | direct 多 key：`[{ label?, api_key?, key_id?, base_url?, auth_scheme?, proxy_id? }]`；`key_id` 加载已存上游 key（无需重打明文） |
| `key_index` | 只测 `keys` 中某一行的下标 |
| `headers` | 额外上游头（≤24 对；禁止 `\r\n` 注入） |

**响应 `data`**（单 key 或 scheduled）：`ok`、`status`、`text`（助手正文摘要）、`error`（上游失败文案）、`body`（上游 JSON）、`mode`、`auth_scheme`、`endpoint_id` / `endpoint_name`（scheduled）、`requested_model` / `upstream_model`、`proxy`（是否走代理）。**不回显**明文 API key。多 key 批量时另含 `items[]`（每行 `label` / `row` / 同上字段）及汇总 `text` / `error`。

**注意**：与 `POST /vms/:id/test-chat` 独立；不走 VM OAuth 入站。scheduled 无可用上游时 503/404（`api_pool_exhausted` / `model_not_found` 等）。

## 虚拟机测试

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/test-models` | 可测模型。`vm_id` 按槽位平台过滤：GPT/Codex 只返回 `gpt-*`/`codex-*`，Claude 槽不含 GPT。`platform=openai|anthropic` 无 `vm_id` 时同样过滤。GPT 槽 `refresh=1` 经该槽 SOCKS 拉 ChatGPT `/backend-api/models` 并入矩阵，401 不换票。回包带 `platform`、`protocol`（`openai.responses` / `anthropic.messages`）、`inbound_path`。 |

Claude 槽测试走官方 CC 入站（`/v1/messages`）。GPT/Codex 槽测试走 `/v1/responses`。

## 备份 / 代理

| 方法 | 路径 |
|------|------|
| GET/POST | `/backups` |
| GET/PUT | `/backups/config` |
| GET | `/backups/:id/download` |
| POST | `/backups/:id/restore` 须 `{ "confirm": true }` |
| GET | `/proxies` |
| POST | `/proxies/import` · `/proxies/probe` · `/proxies/geo` |
| GET/PUT | `/proxies/config` |
| PUT | `/proxies/:id` 改 host/port/账密 |
| POST | `/proxies/:id/enable` · `/disable` · `/bind` · `/unbind` · `/reveal` · `/geo` · `/anthropic-probe` |
| DELETE | `/proxies/:id` |
| POST | `/proxies/refresh-helpers`：把仍跑旧程序（Go `kin-egress`，或内容与当前程序不同的旧版 Rust）的出口代理逐个换成当前程序（仅管理员；`fleet-services` 升级后调用）。以正在运行的程序内容判断，不看容器标签。换前经该出口发一次 DNS 查询；重建用代理当时的配置；换后在 30 秒内重试，任一次有应答即通过。Go 代理换前不通则不动；旧版 Rust 换前不通也照换，换后只要求新程序在运行。`data.items[]` 的 `was` 为换前的程序（`go` / `rust`），`result` 为 `replaced`（换前换后都不通时另带 `forwarding: false`） / `skipped`（已删除、停用或禁用，未重建） / `failed` / `not_attempted` / `not_forwarding` / `unknown` / `kept_go`，`failed` 另带 `running`（`current` / `go` / `rust` / `none` / `unknown`）说明现在跑的是什么；只有 `failed` 使 `data.ok=false`。已是当前程序或没在运行的不列出 |

恢复期间协议口 503。每个槽位必须绑定 SOCKS5。`PUT /proxies/config` 的 `disconnect_on_error`（默认 false）：运行时 SOCKS 错误立刻停该槽调度、回写失败并重建 worker；其它健康槽仍可 failover。

`PUT /proxies/config` 的 `follow_proxy_timezone`（默认 true）：绑定一条代理后，该槽采用出口节点的 IANA 时区（persona `# Environment`、指纹、容器 `TZ`）。操作者在创建时或 `PATCH /vms/:id` 手动指定过时区的槽不受影响。

`PUT /proxies/config` 的 `bind_limit` 统一设置 Claude、Codex 和 Gemini 每条代理的绑定上限，默认 5，接受 1–32 的整数。`GET /proxies` 和 `GET /proxies/config` 仍回显 `bind_limit_codex` 和 `bind_limit_gemini`，值与 `bind_limit` 相同。单独写入旧字段或数据库里残留的旧值均不影响上限。

Claude 和 Codex 共用代理行的 `bound_vm_ids` 名额。Gemini 宿主环境沿用独立清单，按同一上限计算未禁用的环境和正在分配的名额。手动选择和自动分配（`auto_allocate_proxy`）均可使用尚有空位的代理。Gemini 上限为 1 时，手动选择保留 `/24` 互斥，自动分配要求出口 IP 未被占用。手动绑定已满的代理返回 `409 gemini_proxy_seat_taken`，已在该代理上的环境保留原名额。宿主清单不可用时暂停分配。自动分配跳过宿主不支持的 IPv6 地址。

`GET /api/panel/proxies` 在 `data.proxies[]` 每行保留原字段并补充两组信息。搜索、分页和代理可见范围不变。

| 字段 | 类型与含义 |
| --- | --- |
| `seats.claude_codex` | `{used: number, limit: number}`，Claude 与 Codex 共用。满额时两者都不能新绑。 |
| `seats.gemini` | `{used: number \| null, limit: number}`，只计未停用的宿主环境和在途预留。没有有效快照时 `used` 为 `null`，余量暂时未知。 |
| `eligibility.claude`、`eligibility.codex`、`eligibility.gemini` | 均为 `{selectable: boolean, reason: string \| null}`。可选时 `reason` 为 `null`，不可选时给出可显示的原因。 |

`used` 已知时，用对应的 `seats` 计算剩余名额 `max(0, limit - used)`。两组独立计数。列表只返回聚合的 Gemini 占用，不返回环境标识、代理账密或认证 URL。租户只能查看自己可见的代理和槽位标识。`bound_vm_ids` 可能只含部分槽位，按数组长度计算会高估余量。

`selectable` 表示在归属匹配时，当前快照能否为新账号明确指定该外部代理。单次探测 `fail` 时 Claude 仍可手动选择，Codex 强制代理建槽和 Gemini 新绑拒绝。Gemini 还校验宿主支持的地址和单席时的 `/24` 冲突。其他平台的判断不依赖宿主。

首次打开时若没有有效快照，同一次清单读取的所有列表请求共用 50 毫秒等待预算。超出预算时 Gemini 显示暂时未知、不可选，后台继续读取。清单成功后下次请求即可显示实际占用。例如宿主用时 150 或 450 毫秒时，可在首次打开约半秒后重读。接口不会主动推送更新。

列表复用后台任务和环境页读取的完整宿主清单，只缓存聚合数，每次另计实时预留。快照从读取开始计时，2 秒内直接使用，之后查询会触发一次后台刷新，最多沿用 15 秒。由代理列表发起的刷新同时只跑一次，超时为 1 秒，失败后两次尝试间隔至少 1 秒。绑定、换绑、启停或删除成功后立即失效，写入前发出的旧清单不能恢复快照。

此查询不预留名额。既有绑定、本机出口、渠道直连、自定义地址及降智专属池仍按对应入口处理。实际写入还会校验目标槽位、节点、权限、风险策略和最新余量。

重新启用已停用的 Gemini 环境时，原代理探测为 `fail` 仍可按原绑定申请名额并复测。新绑仍拒绝 `fail`。代理已停用、删除、标为 `dead`、指向本机出口或地址不受支持时，启用失败并保留原引用。等待代理分配锁超过 5 秒返回 `503 gemini_host_busy`，可稍后重试。

`PUT /proxies/config` 的 `dns_primary` 保持字符串（默认 `auto`）：远程 SOCKS5 透明出口优先使用的 DNS 上游，可选 `auto`、`https://1.1.1.1/dns-query`、`https://8.8.8.8/dns-query`、`8.8.8.8:53`、`1.1.1.1:53`，或自定义 HTTPS DoH URL（如 `https://cloudflare-dns.com/dns-query`、`https://[2606:4700:4700::1111]/dns-query`）。URL 可包含路径、查询参数和 1–65535 的显式端口，主机须为有效域名或 IP literal；不允许 userinfo、fragment、空白、反斜杠或原始逗号（上游链用逗号分隔，参数中的逗号须编码为 `%2C`）。非法值返回 `invalid_dns_primary`，不改动原设置。所选上游排第一，其余内置上游按默认顺序排在其后作为自动 fallback；自定义 URL 后依次为 `https://1.1.1.1/dns-query`、`https://8.8.8.8/dns-query`、`8.8.8.8:53`、`1.1.1.1:53`，`auto` 直接用 kin-egress 内置顺序。DoH 经 SOCKS5 出口访问，域名由 SOCKS5 代理解析；`IP:53` 为经 SOCKS 转发的 DNS-over-TCP，出口到 DNS 服务器之间明文。变更后重载本机已绑定的 `kin-egress`（先 SIGTERM 等待旧进程退出并释放监听端口，超时后 SIGKILL，再启动新进程；启动失败时 `egress` 数组报告错误），不重建槽位；集群节点出口在下次槽位启动 / 重载时读取新设置。本地直连出口不使用此设置。

SVCB（64）/ HTTPS（65）覆写**按单条代理生效**。开启后向该代理的 SOCKS5 透明出口下发 `dns_empty_types: [64, 65]`：SVCB 与 HTTPS 查询返回 `NOERROR` 空答案，不访问上游；A、AAAA 等其它查询正常转发。关闭后移除覆写参数，恢复正常查询。本地直连出口没有独立的 kin-egress helper，不支持此设置。

`POST /proxies/:id/anthropic-probe`（仅 admin）：经该代理连 `api.anthropic.com:443` 并完成带证书校验的 TLS 握手，不发 HTTP 请求。响应 `{ proxy, anthropic }`；`anthropic` 为 `{ ok, latency_ms, code, error, mode: 'proxy' | 'direct', checked_at }`，`latency_ms` 是从连接代理到握手完成的总耗时，`code` 取 `proxy_connect_failed` / `proxy_auth_required` / `proxy_auth_failed` / `not_socks5` / `not_http_proxy` / `target_unreachable` / `tls_timeout` / `tls_cert_invalid` / `tls_failed` / `timeout` / `node_egress_unavailable`。检测失败仍是 200 加 `anthropic.ok=false`；IPv6 关闭对 IPv6 代理返回 409 `ipv6_disabled`，未知 id 返回 404。结果只存在内存，控制面重启后消失；改动地址、端口、协议或账密后旧结果自动失效（`proxies` 列表里该代理的 `anthropic` 回到 `null`）。它与健康探测完全分开：不改 `status` / `consecutive_failures` / `last_error` / `latency_ms`，不触发自动下线或断槽。节点本机出口行（`px-local-<node>`）经该节点自己的出口检测（与地理检测同一条 SOCKS 转发），`mode` 为 `proxy`；取不到该节点出口地址（转发未启动、节点链路不可用等）时返回 `anthropic.ok=false`、`code: node_egress_unavailable`，`error` 为底层错误码或同名，与其它失败一样会被保存，且绝不退回用控制面主机的路由作答。节点行的结果按行身份保存，节点出口的监听地址变化不会让旧结果失效。控制面本机行（`px-local`）没有代理，从控制面主机直连目标，`mode` 为 `direct`。

`PUT /proxies/:id` 的 `dns_disable_svcb_https` 为布尔值：只改这一条代理。非布尔值返回 `invalid_dns_disable_svcb_https`，对本地直连行返回 `dns_disable_svcb_https_unsupported`。该条已绑定时重启它自己的 `kin-egress`（`egress` 字段报告结果）；此字段不写入 `worker.json`，所以不重载已绑槽位的 worker。

`PUT /proxies/config` 的 `dns_disable_svcb_https` 为布尔值（默认 `false`），语义是**批量动作**而非继承来源：写入全部非本地代理的该字段，同时作为此后新增代理的初始值。运行时读的是代理自己的字段，池级键不参与。保存后只重载被该次动作真正改变且已绑定的出口，`egress` 数组报告结果；集群出口在下次槽位启动 / 重载时生效。非布尔值返回 `invalid_dns_disable_svcb_https`。

共享出口模式（一个节点一个 helper 带多条上游）下，kin-egress 的 `dns_empty_types` 是 helper 级而非 route 级，无法按条区分，取**交集**：该节点全部成员代理都开启才下发覆写。因此某条代理开启后，只要同节点存在未开启的代理，这条就暂不生效——界面会就此给出提示。升级时 `064_proxy_dns_disable_svcb_https` 迁移把原池级值写入每一条代理，行为不变。

kin-egress 的 UDP DNS 与 TCP 一致：上游全部不可达或解析失败时向客户端返回 `SERVFAIL`（保留查询 ID），不再让 UDP 客户端空等超时；UDP 接收缓冲支持最大 65535 字节报文。

自定义 URL 必须以小写 `https://` 开头，百分号编码必须有效；域名大小写不受限制。设置会保留原 URL 字符串，不做隐式改写。

`PUT /proxies/config` 的 `degraded_pool_ids`（字符串数组，默认空）：「OpenAI 降级检测」的专属代理池，每次整体替换。非空时，账号达到阈值自动换代理只在这些代理里选；都不可用时不换（`NO_ALT_PROXY`），不退回整个代理池。名单内的代理不参与新槽位和 Gemini 环境的自动分配，已有绑定和手动绑定不受影响。保存时去掉空项和重复项；`null` 或不传表示不修改，`[]` 表示清空。错误码：`invalid_degraded_pool_ids`（不是字符串数组）、`degraded_pool_proxy_not_found`（新编号不存在）、`degraded_pool_local_unsupported`（本地代理），后两个在 `details.proxy_id` 给出编号。删除代理不改名单，已在名单里的编号可以继续保存。

只增减几个编号时用 `degraded_pool_add` 和 `degraded_pool_remove`（都是字符串数组，可以只传一个）：后端在代理池写锁内按当前名单先移除、再加入，多个管理员同时修改不会互相覆盖。`degraded_pool_add` 的校验和错误码与 `degraded_pool_ids` 相同；`degraded_pool_remove` 里不在名单中的编号忽略，不是字符串数组时返回 `invalid_degraded_pool_ids`。`null`、不传或 `[]` 表示没有增减。与 `degraded_pool_ids` 同时传时，先整体替换再套用增减。任何一项校验失败都不保存。响应里的 `degraded_pool_ids` 是保存后的名单。

`POST /proxies/import` 的 `degraded_pool`（可选布尔，仅管理员会话有效，集成令牌传了不生效）：为 `true` 时，把新增的代理和重复行对应的已有代理都加入 `degraded_pool_ids`，与导入同一次保存；重复按地址加账密判断。响应的 `degraded_pool_added` 是这次新加入名单的数量；`matched_ids` 是重复行对应的代理编号（可能有重复，也可能是本次刚新增的代理），只在 `degraded_pool` 生效时返回。`skip_details` 里 `parse_failed` 的条目不含原始行。

`GET /proxies` 和 `GET /proxies/config` 仅向管理员返回 `dns_primary` 与 `degraded_pool_ids`；租户响应省略这两个字段（自定义 URL 的路径 / 查询参数可能包含私有令牌），其它配置字段保持不变。

### 本地代理（每台 VPS 一条）

本地代理按机器拆分：控制面是 `px-local`，每个集群节点一条 `px-local-<节点 id>`（行上带 `node_id`；管理员另带 `node_name`，租户不返回节点名）。启用了本地代理（`px-local` 存在）后，接入节点时自动建立该节点的行，删除节点时清掉没有绑定的行；升级后首次启动会把仍挂在 `px-local` 上的节点槽迁到各自节点的行，并改写槽位记录里的 `proxy.id`，槽位所在机器的 docker 网络不变。

- **绑定**：`bind_limit` 按行计，即每台 VPS 各自计数。绑定、创建（`proxy_id`）、导入时传通用的 `px-local` 会落到槽位所在机器的那一行。把别的机器的本地代理绑给槽位返回 `local_proxy_node_mismatch`。自动分配只选外部代理，全部不可用或已满时不会回退到本机直连。原有本地绑定保持不变。
- **探测**：`px-local` 仍视为直连成功；节点行按该节点的 SSH 链路判定，延迟为链路 RTT。链路不通只把该行标为 `fail`，不会禁用代理或停掉槽位调度（节点健康由集群负责）。
- **地理**：节点行经该节点本机出网查询，`px-local` 经控制面默认路由查询；节点槽的跟随时区读取它所在节点那一行的地理。

### `POST /proxies/geo` · `POST /proxies/:id/geo`

地理查询的 SOCKS5 目标域名统一由代理端解析（包括 `socks5://` 输入），避免依赖控制面的本地 DNS；IPv4 查询和 IPv6 两阶段探测使用相同策略。此规则仅作用于地理查询，不修改保存的代理 URI 或其它请求的 DNS 策略。HTTP(S) 代理和本地直连行为不变。

经该代理本身去查出口 IP 的国家 / 城市 / 时区（本地出口走宿主机默认路由）。主查询结果落在 `proxies.geo_*` 列，独立的 IPv6 公网出口探测落在 `proxies.geo_v6_*` 列；列表响应分别回显 `geo` 与 `geo_v6`。IPv6 探测先经仅 AAAA 的 IP 探针（默认 `https://ipv6.icanhazip.com`，可用 `KIN_PROXY_GEO_V6_IP_URL` 覆盖）确认出口为 IPv6，再查该地址的地理信息；探针若返回 IPv4 记 `geo_v6.error=geo_ipv6_got_ipv4`，无 IPv6 出口时记传输 / HTTP 错误，不会把 IPv4 结果写入 `geo_v6`。主查询成功后，已绑槽位在 `follow_proxy_timezone` 开启且未被手动钉住时会改用该时区；独立的 `geo_v6` 结果不覆盖它。

仅 IPv6 出口可能无法访问默认地理服务 `ip-api.com` 的 IPv4 接口。可在控制面 `.env` 设置 `KIN_PROXY_GEO_V6_LOOKUP_MODE=control-plane` 并重新创建控制面容器（直接运行时重启对应进程）：IPv6 IP 探针仍经所选代理访问（包括代理认证），只有确认 IPv6 后的地理元数据查询走控制面默认路由。此模式会向地理服务提交已确认的出口 IPv6；槽位业务流量的出口不受影响。默认值 `proxy` 保持两个阶段都经代理，IPv6 查询收到其它模式值时返回 `geo_ipv6_invalid_lookup_mode`。

启用 `control-plane` 后，主查询访问默认 `KIN_PROXY_GEO_URL` 发生传输错误时，也会尝试上述 IPv6 探测与元数据查询，成功结果写入 `geo`，因此主结果可能是 IPv6。HTTP / 服务商错误及自定义主查询 URL 不触发该回退。IPv6 元数据默认查询 `http://ip-api.com/json/{ip}?fields=...`；可用 `KIN_PROXY_GEO_V6_URL` 指定 URL，其中 `{ip}` 会替换为探针确认的地址（URL 编码）。响应必须包含相同的 IPv6（允许等价的缩写 / 展开形式）；返回 IPv4 记 `geo_ipv6_got_ipv4`，缺失或不匹配记 `geo_ipv6_ip_mismatch`，不会把控制面自身的 IP 当成代理出口。

响应 `{ proxy, geo, geo_v6, cached, timezones }`（单条）或 `{ total, results }`（批量，每项含 `geo_v6`）。错误：`404 proxy_not_found`、`502 geo_lookup_failed`（主查询失败时 HTTP 502；独立 IPv6 探测不可用时在 `geo_v6.error` 中体现，单条请求仍可能 HTTP 200）。`force: true` 忽略缓存重查。

### `PUT /proxies/:id`

可改 `host` / `port` / `username` / `password`，**按键是否存在**判定语义：不传该键 = 保持原值；传空串 = 清除（`username: ""` 会连带清掉密码）。合并后走 import 同一套 `socks5Record()` 校验。同时把该行的 `raw` 重写为 `host:port`，清掉导入时可能残留的明文密码。

另可改 `label`（面板上叫「代理名称」，trim 后最长 64 字，传空串清除，列表响应回显 `label`）。它只影响显示：**只改 `label`** 时不校验地址、不改 `raw`、不重载任何槽位，响应里 `workers` 恒为空数组。名称只存在池里：槽位接口的 `proxy.label` 和授权链接的 `proxy_hint`（`名称 · host:port`）都实时读池，不写进 `vms/<id>.json`。

代理凭据在系统里存三份（池 → `vms/<id>.json` → `worker.json`），所以本端点会对每个已绑槽位回写槽位文件并重载 worker（停调度 → reload → 恢复），reason 记为 `proxy_edit_worker_reload`。单个槽位重载失败不会让请求失败——池已经改了，回滚更乱；失败信息逐槽位放在响应里由运维决定是否重试。

响应 `{ proxy, workers: [{ vm_id, ok, error }] }`。错误：`404 proxy_not_found`、`400 invalid_proxy`、`400 no_editable_fields`、`400 invalid_label`、`400 label_too_long`、`400 password_without_username`（SOCKS5 没有只有密码的认证方式，`socks5Record()` 见用户名为空就丢弃密码，所以这个组合直接拒掉而不是静默存成「仍无账密」）。

**路由顺序**：该路由必须排在 `PUT /proxies/config` 之后（`[^/]+` 也会匹配 `config`，且两者方法相同）。实现里另加了 `(?!config$)` 负向前瞻，把这个顺序依赖写成显式约束。

### `POST /proxies/:id/reveal`

**唯一允许返回代理凭据的端点。** 响应 `{ ok, id, uri }`，`uri` 形如 `socks5://user:pass@host:port`（无账密时不带 `user:pass@`）。

只给拼好的 URI、不给分立的 username/password 字段——调用方唯一的正当用途是复制，拆开只会增加它被渲染到界面上的机会。调用方侧的对应约束：只允许写入剪贴板，不得渲染、不得存入前端状态、不得记日志。

形态对齐既有的 `POST /api-keys/:id/reveal`：POST 而非 GET（不进浏览器历史与缓存）、无请求体、无二次确认、不记审计（网关目前没有审计机制，为单个端点首创属于越界）。

与 `getProxyForVm()` 不同，本端点**不过滤** `enabled`/`status`——被禁用或已失效的代理恰恰是运维最需要读回来排查的。

> 除此之外，任何 `/api/panel/*` 响应都不得包含代理账密；`GET /proxies` 永不返回（`publicProxy()` 只吐 `has_auth` 布尔）。

sessionKey / 授权码导入必须走该槽 SOCKS5。

## 集群（SSH 节点，仅 admin；super 只读 `GET /cluster/nodes`）

控制面主动拨 SSH（出站 22），本机在 NAT 后也能接入；远端在 NAT 后时 `jump_node_id` 经已接入节点跳转。远端 Docker 走 SSH `direct-streamlocal` 转发 `/var/run/docker.sock`，dockerd 不开 TCP、远端不装 agent。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/cluster/nodes` | 节点 + `link`（`idle/connecting/ready/backoff/error`）+ `health`（SSH 往返延迟、Docker 可用性）+ `bridge`。管理员可用 `?include_created_by=1` 读取 `created_by`（`source`、`user_id`、`username`），无历史记录时为 `null` |
| GET | `/cluster/local` | 控制面自身链路：`control`（进程 / 容器 + `network_mode`、监听地址）、`nat`（直连就绪节点看到的 `$SSH_CLIENT` 作公网出口，与本机网卡比对得 `behind_nat`；同一节点回连面板端口得 `inbound`：`open/closed/loopback`）、`docker`（本机 daemon、槽容器数）。服务端缓存 30s，`?refresh=1` 强制重测。super 可读 |
| POST | `/cluster/nodes/probe` | `{ host, port, username, auth_type: key\|password, private_key?, passphrase?, password?, jump_node_id? }` → `{ host_key, docker, uname, existing_id }`，拨一次即断 |
| POST | `/cluster/nodes` | probe 同体 + `host_key_sha256`（必须，TOFU 固定）+ `host_key_alg`、`label`。服务端根据当前登录会话或主密钥身份保存并返回 `created_by` |
| GET / DELETE | `/cluster/nodes/:id` | 删除前不能有节点经它跳转；远端容器不动 |
| PATCH | `/cluster/nodes/:id` | 编辑名称或 SSH 配置，必须带 `expected_updated_at`（取列表中的 `updated_at`）；返回更新后的公开节点信息 |
| POST | `/cluster/nodes/:id/probe` | 与 PATCH 同体；使用已保存的未更换凭证及原主机指纹测试候选配置，不保存、不切断原连接；返回 `{ host_key, docker, vm_count, dependent_count }` |
| POST | `/cluster/nodes/:id/reconnect` | 清掉 `error` 与退避，立刻重连 |
| PUT / DELETE | `/cluster/nodes/:id/direct-link` | 直连通道：PUT `{ address, port? }`（节点 IP 字面量，端口默认 7790）启用或修改，DELETE 关闭并删除节点上的 `kin-slot-gate`；返回节点（含 `direct_link`） |
| POST | `/cluster/nodes/:id/shell-ticket` | 30 秒一次性终端票据 |
| WS | `/cluster/nodes/:id/shell?ticket=&cols=&rows=` | 客户端发 `{"t":"d","d":"…"}` 输入、`{"t":"r","c":列,"r":行}` 改尺寸；服务端二进制帧为终端输出，文本帧 `{"t":"exit"\|"error"}` |
| GET | `/cluster/nodes/:id/docker/info` | 版本 / 系统 / 容器数 |
| POST / GET | `/cluster/nodes/:id/docker/install` | get.docker.com 安装并把登录用户加进 docker 组，完成后自动重连；非 root 需免密 sudo |
| GET / POST | `/cluster/nodes/:id/docker/containers` | 列表（含已停止）/ 创建并启动 `{ image, name?, ports?: ["8080:80[/udp]"], env?: ["K=v"], restart? }`，本地没有镜像先拉 |
| POST | `/cluster/nodes/:id/docker/containers/:cid/{start,stop,restart}` | |
| DELETE | `/cluster/nodes/:id/docker/containers/:cid` | 强删（含匿名卷） |
| GET | `/cluster/nodes/:id/docker/containers/:cid/logs?tail=` | `{ tty, lines: [{ stream, text }] }`，tail 1–5000 |

- 链路：keepalive 10s × 3；断开后 1s 起指数退避（±20% 抖动，封顶 60s）。**指纹不符 / 认证失败不自动重试**，停在 `error` 等人工重连。
- 凭证（私钥、口令、密码）存 `cluster_nodes`，设了 `VM2API_DB_SECRET` 即 AES-256-GCM 加密；任何响应都不回传。
- 编辑只接受 `label`、`host`、`port`、`username`、`auth_type`、`password`、`private_key`、`passphrase` 与 `expected_updated_at`。仅传改动字段；版本不匹配返回 `409 node_edit_conflict`，重新读取后再编辑。节点 ID、创建时间、主机指纹和跳板配置不可通过此接口修改。
- 仅改名无需 SSH 连接，也不重连。SSH 配置保存时服务端会重新验证，不能以先前 probe 成功代替：先使用原指纹建立候选连接，验证成功再保存并接管原链路；失败保留原配置和连接。已有终端和转发连接可能在切换时断开，远端 VM 容器不会被重建。这里只修改控制面保存的连接配置，不修改远端 sshd、密码或 authorized_keys。
- 省略凭证字段表示保留。切换认证方式必须提供新密码或新私钥，并清理旧方式的凭证；新私钥不继承旧私钥的口令，`passphrase: ""` 表示清空。空密码/空私钥不是“保持不变”，会校验失败；响应不返回凭证。
- 已有 VM 的节点不能修改登录用户（`node_username_in_use`）。候选连接必须仍能访问现有 VM 容器、挂载目录及匹配的 UID/GID（否则 `node_runtime_mismatch`）；不用于将已有节点迁移到另一台 VPS。被其他节点用作跳板、正在安装 Docker、构建镜像、处理调度请求或有 `withVmLock` 操作（如 VM 重置）尚未完成时拒绝修改连接配置，仍可改名。主机密钥轮换、跳板拓扑修改和 VM 迁移不在此接口范围。
- 直连通道：默认 kernel / worker 通过 SSH 转发。对 Linux 节点执行 `PUT /direct-link` 后，控制面经 SSH 创建节点接入容器 `kin-slot-gate`（程序是 amd64 静态 `kin-proxy slot-gate`；宿主网络、只读挂载 `<root>/vms`、监听 `0.0.0.0:<port>`），每个槽连接走独立的 TLS 1.3 通道。控制面通过已验证的 SSH 固定 gate 自签证书的 SHA-256；指纹不符不发令牌，令牌和指纹不出现在 API 响应中。gate 只连 `<root>/vms/<vm>/run/{kernel,worker}.sock`，不跟随槽内符号链接。**节点防火墙应只对控制面出口 IP 放行该端口**。
- 可用性：控制面每 5 秒独立探测 gate，不依赖 SSH。`direct_link.state` 为 `ok`（近期探测成功）、`down`（探测失败，原因见 `error`）、`pending`（没有有效结果或未固定证书）；`gate_error` 记录部署失败原因。SSH 暂断时，已建立的 TLS 流不依赖 SSH，且新请求只有通过槽位内核健康检查才会继续走该 VM。SSH 认证或主机密钥错误不按暂断处理。Docker、终端和节点管理仍需要 SSH；gate 可达不代表出口可达。
- 回退：gate 回复 `OK` 之前不转发业务字节，此阶段失败可回退到同一 VM 的 SSH。两个通道均不可用时，已有会话在原调度预算内等待，超时返回 `503 cluster_slot_reconnecting`（响应已进入 SSE 时发错误事件），保留会话绑定。已可能投递的请求不自动重放或换号，无法确认结果时返回 `502 cluster_delivery_unconfirmed`；已开始的流以错误事件结束，不补成功终止符，也不续传。
- 本机 Docker 桥：每个节点在 `<data>/cluster/<id>/docker.sock`（0600）监听，`docker -H unix://…/docker.sock ps` 直接操作远端 daemon。数据目录所在文件系统不支持 unix socket（如 WSL `/mnt/*`）时设 `VM2API_CLUSTER_SOCKET_DIR`。

## 机器（普通 Docker 机器和 KVM 虚拟机，仅 admin）

和账号槽位无关的普通机器。`:host` 填 `local`（控制面所在主机）或已接入的 Linux 节点 ID。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/machines/:host` | `{ address, machines, jobs }`。只列出带 `vm2api.machine` 标签的机器。`address` 是外部访问这台主机用的地址，本机未设 `PUBLIC_HOST` 时为 `null` |
| POST | `/machines/:host` | 创建，返回 202 和后台任务。Docker：`{ kind: "docker", image, cpus?, memory_mb?, name?, ports?, env?, restart?, cmd? }`。KVM：`{ kind: "kvm", os, cpus, memory_mb, disk_gb, ssh_key, name?, ports? }`，`os` 为 `debian-12` 或 `ubuntu-24.04` |
| GET | `/machines/:host/kvm` | `{ ok, reason, disk_total }`：这台主机能不能建 KVM 虚拟机，不能时给出原因。第一次检测会拉取 `debian:13-slim` |
| GET | `/machines/:host/usage` | `{ <容器 ID>: { cpu, memory } }`，只含运行中的机器。`cpu` 是正在使用的核数，`memory` 是占用宿主机的字节。KVM 另有 `free`（虚拟机内部可用内存）和 `ssh`（SSH 是否有响应），取不到时为 `null`。读不到的那一台为 `null`，不影响其他机器 |
| POST | `/machines/:host/:id/{start,stop,restart}` | 开机、关机、重启，返回 202 |
| POST | `/machines/:host/:id/resize` | Docker 为 `{ cpus, memory_mb, current: { cpus, memory } }`，立即生效。KVM 为 `{ cpus, memory_mb, disk_gb, current: { cpus, memory, disk_gb } }`，运行中的会先关机再开机。返回 202。`current` 必填，是改之前在列表里看到的值，没设上限填 `null`；和机器现在的大小不一致时返回 `409 size_changed`，不做修改。任务开始后会再核对一次，这时才发现不一致的，任务以同样的提示失败，也不关机、不做修改 |
| GET | `/machines/:host/:id/logs?tail=` | `{ tty, lines: [{ stream, text }] }`，tail 1–5000。KVM 是串口输出 |
| DELETE | `/machines/:host/:id` | 删除机器和其中的数据，返回 202 |
| DELETE | `/machines/:host/jobs/:job` | 清掉一条已结束的记录 |

- 所有针对单台机器的操作都先核对标签，不带 `vm2api.machine` 的容器返回 `403 not_a_machine`。删除 KVM 的磁盘卷之前也核对卷的标签，不是这台机器的卷同样返回 403，容器和卷都不动。
- 创建、开关机、改大小和删除都是后台任务，进度和失败原因在列表的 `jobs` 里。`status` 为 `running`、`failed` 或 `done`。成功的任务直接消失，失败的（`error`）和成功但有提醒的（`notice`，例如改大小时 Docker 的警告）保留到清掉或对同一台机器再次操作。失败的任务也可能同时带 `notice`。同一台机器同时只能有一个任务，创建期间也算，否则返回 `409 machine_busy`。
- `inspected` 为 `false` 表示这台机器的配置没读到，此时 `cpus`、`memory`、`ports` 的 `null` 不代表「没设上限」或「没开端口」。
- 删除列表里没有容器的残留磁盘时，会先查这台机器的容器还在不在。还在就返回 `409 machine_exists`，什么都不删；任务开始后会再查一次。
- 镜像或 KVM 磁盘没准备好、容器没建成，或 Docker 明确返回启动失败，才算创建失败，会删掉已经建出来的容器和磁盘。Docker 确认启动之后，或启动请求没有回应时，机器一律保留；启动后退出了、正在反复重启或没能确认状态的，在 `notice` 里说明。面板中途重启时留下的半成品仍会出现在列表里，可以删除；没建完的 KVM（`state` 为 `created`）不能开机。
- Docker 不填 `cpus`、`memory_mb` 表示不设上限。大小必须是正数，且不超过宿主机总量，否则返回 `400 invalid_size`。
- 只填系统镜像（`debian`、`ubuntu` 等）而没有启动命令时，会自动加上让它保持运行的命令。

KVM 虚拟机：

- 宿主机必须是 amd64，并且映射了 `/dev/kvm` 的容器能打开它，否则返回 `409 kvm_unavailable`。不退回软件模拟，也不改宿主机上的设备权限。
- 每台虚拟机是一个运行 QEMU 的容器，只映射 `/dev/kvm`，不用特权模式，QEMU 以普通用户运行。运行镜像第一次用到时在目标主机上构建。硬件信息是 QEMU 默认值，没有设置序列号、UUID、MAC 的参数。
- 系统只用官方云镜像，下载后按官方校验文件核对，不一致就删除并报错。同一台主机只保留一份，每台虚拟机的磁盘是独立的完整副本，放在命名卷 `vm2api-machine-<机器 ID>`。
- 只能用 SSH 公钥登录，用户名是系统镜像默认的（`debian` / `ubuntu`）。SSH 映射到宿主机 12200–12999 之间的一个端口，建好后不变，见 `ssh_port`。机器删除后端口会给后来的机器用，登录命令带 `-o HostKeyAlias=<machine_id>`，ssh 就按机器核对主机密钥，不会和之前用过这个端口的机器混淆。
- 关机先通知系统正常关机，最多等 90 秒再强制断电。关机、重启和改大小时强制断电的，任务的 `notice` 会说明，没写入磁盘的数据可能丢失。
- 磁盘只能扩大。扩大磁盘没有得到明确结果时，任务失败，虚拟机保持关机；明确失败时照旧开机。容器内存上限比虚拟机内存多 256 MB，留给 QEMU。

## 账号生命周期与死亡槽自动关机

导入凭证时，槽位原来的 active 生命周期在同一次落库里处理：同一账号沿用原记录，累计继续；换成别的账号则原记录结束为 `swapped`，新记录从 0 开始。同一 Codex 组织内邮箱不同的成员按不同账号处理。

旧版本曾把导入后的用量继续记到槽位的旧记录上。槽位列表/详情的 `credential_lifecycle` 读取时补上这部分（结果缓存 60 秒），不改写历史账单/生命周期：能确认是同一成员（账号、邮箱、租户相同，中间没有换过号）的重叠记录，费用直接并入；确认不了的（例如网关自动建的记录没有邮箱），只用本次加载之后保留的请求日志补算 Codex 累计的下界。补算提高金额或 Token 时带 `usage_source: "retained_logs"`。已清理的请求日志无法恢复，未并入的旧记录费用仍可在生命周期历史里查看，生命周期台账/组织聚合展示原持久记录。

支持按平台、槽位、状态、死因、时间范围与关键词检索活跃与历史凭证台账及事件流水。`user` 只能查询当前仍归自己所有的 VM 或 Gemini 环境中、记录属主也为本人的数据。槽位收回、转配或删除后，原租户的台账、详情、流水和汇总均排除该槽位。历史记录仍由 `admin` 和 `super` 查询。

| 方法 | 路径 | 权限 | 说明 |
|------|------|------|------|
| GET | `/credentials/lifecycles` | `admin` / `super` / `user` | 凭证台账与汇总统计。Query：`provider`（`anthropic`\|`openai`\|`gemini`）、`slot_id`、`credential_key`、`status`（支持逗号/多选与别名 `dead`=`revoked,banned`）、`end_reason`、`q`、`since`、`until`、`time_field`（`loaded_at`\|`ended_at`）、`sort`（`loaded_at_desc`\|`ended_at_desc`\|`total_cost_desc`\|`requests_desc`）、`limit`（1–200，默认 50）、`offset`、`include_summary`（默认 `1`，传 `0`/`false` 跳过汇总）。返回 `{ lifecycles, total, summary }`；每行新增 `owner_user_id`、`load_source`、`end_detail`、`actor`。 |
| GET | `/credentials/lifecycles/events` | `admin` / `super` / `user` | 生命周期事件流水。Query：`provider`、`slot_id`、`lifecycle_id`、`credential_key`、`event_type`（逗号/多选，如 `imported`、`swapped`、`revoked`、`banned`、`slot_stopped`、`slot_started`、`auto_close_scheduled`、`auto_close_cancelled`、`auto_closed`）、`q`、`since`、`until`、`limit`（1–200，默认 50）、`offset`。返回 `{ events, total, by_event_type }`。 |
| POST | `/vms/:id/auto-stop/cancel` | `admin` 或该 VM 属主 | 取消该 VM 待执行的死亡账号自动关机倒计时（写 `auto_close_cancelled` 事件，同一次故障不会自动重新武装）。返回 `{ cancelled, auto_stop }`。 |
| POST | `/gemini/environments/:id/auto-stop/cancel` | `admin` 或该环境属主 | 取消该 Gemini 环境待执行的自动停用（`disable`）倒计时。返回 `{ cancelled, auto_stop }`。 |

- **自动关机配置（`routing.dead_slot_reap`）**：默认 `{ "enabled": true, "delay_sec": 3600, "scan_interval_sec": 30 }`，可通过 `PUT /routing` 热更新。仅确认官方账号终态死亡原因触发倒计时：Anthropic（`oauth_revoked`、`oauth_invalid_grant`、`organization_disabled`、`oauth_no_refresh`）、Codex（`oauth_revoked`、`organization_disabled`）、Google/Gemini（`reauth_required`、`account_suspended`、`account_tos_disabled`、`permanent_ban`）；`account_verification`、`VALIDATION_REQUIRED`、`location_unsupported`、429/额度耗尽、502 及瞬时错误不触发。Gemini 到期走 `disable` 保留环境且不释放订阅席位。
- **列表/详情透出 `auto_stop`**：`GET /vms`、`GET /vms/:id` 与 Gemini 环境视图均返回 `auto_stop`：
  `{ state: "pending" | "completed" | "cancelled", reason, detected_at, due_at, remaining_sec, stopped_at, cancelled_at, attempts, last_error } | null`。
- **Claude 组织恢复**：槽位运行中，`POST /vms/:id/probe` 或 `POST /vms/:id/usage/query` 在故障之后取得同一账号、同一组织的新官方订阅资料和完整额度读数时，清除对应的 `organization_disabled` 不可调度原因和自动关机标记，保留历史事件。已重新开机的槽位在启用定时额度探测时也会复核。不会自动开机、打开手动关闭的调度、解除维护暂停或清除独立的封禁。查询期间账号或组织变更返回 `409 account_changed`。

## 管理口（master）

常用：`GET/PUT /admin/routing`、`GET /admin/vms`、`POST /admin/vms/probe-all`、`GET /admin/usage/summary`、`GET /admin/vm/oauth`、`POST /admin/vm/oauth/refresh`、`GET/PUT/DELETE /admin/intercept/rules`。`POST /admin/models/refresh` 只读本地策略目录、回完整目录，不 hop 槽位；`GET /v1/models` 同样不 hop，但按密钥 `group_type` 和 `allowed_models` 过滤。`GET/POST /admin/vm/claude-code/*` 返回 410。
