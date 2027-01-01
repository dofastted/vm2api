# OAuth 凭证生命周期

**面板是 OAuth 凭证的唯一权威真值源（Panel SSOT）**。控制面在 `vms/<id>/cli-home/.claude/credentials.json` 保存活票，`vm.json` 与 PostgreSQL 只存脱敏元数据。`kin-gateway` 进程内的 `vm2-oauth` 经槽位绑定出口执行 `refresh`、`usage`、`profile`、`models`、`reset-status` 和 `reset-redeem`，使用 rustls 和 HTTP/1.1。升级后 TLS 握手特征会变化。

槽位（本地 Docker、Custom-EROFS KVM、远端 SSH 节点、macOS 原生节点）只接收控制面的**单向只读投影**（本地 `0444`、远端 SFTP `0400`、KVM Guest `0440 root:<slot-gid>`，并配相对软链接 `.credentials.json -> credentials.json`）。只有 `refresh` 可以轮换凭据。

```text
sessionKey（默认 Setup Token）或授权码
   │ 必须先有 VM + 槽位出口：SOCKS5，或本地出口 px-local（宿主机默认路由直连）；未绑定一律拒绝
   ▼
目标 VM 内的 `bin/kin-oauth-auth`（或控制面原生入口；OAuth 源码只在本地构建）
   │ sessionKey / 授权码 → authorize → token
   │ 换票后两条路同一后续：profile → eval（bearer 分区）→ roles → first-token date → eval（套餐字段）→ bootstrap（entrypoint=sdk-cli&model=claude-opus-5-5）
   │ 控制面接收完整凭证，不在 helper 返回后再次 bootstrap 或套一层代理
   ▼
控制面 vms/<id>/cli-home/.claude/credentials.json   ← 唯一权威活票（含 account_uuid / org_uuid，不含 email）
   │ 控制面 kin-gateway → RefreshCoordinator → WorkerExecutor（经槽绑定出口）
   │ 成功后重封 0444 + 更新 vm.json 元数据 + 单向只读投影到槽位（slotHost.syncCredentials）
   ▼
https://platform.claude.com/v1/oauth/token
   │
   ▼
commitImportedOauth → 仅完整 OAuth 运行模式排队官方 Claude Code 初装
                   → Setup Token 运行模式保留完整授权 scope，但不初装
```

## 导入门控

三条入口都要求槽位已存在且绑定可用出口：远程 SOCKS5，或本地出口 `px-local`。本地出口没有 SOCKS URL，控制面传 `proxy_url: ""`，换票、bootstrap 都走宿主机默认路由直连（GPT 槽沿用 DEPLOY.md 里的部署代理）；未绑定传 `null`，仍报 `proxy_required`。生产忽略 `require_proxy: false`（仅测试 mock 可绕过）。

| 入口 | 路径 | 说明 |
|------|------|------|
| Setup Token + Cookie | `POST /api/panel/vms/import` `{ type: "setup-token", sessionKey }` | `sk-ant-sid*` 经槽位出口取 code，采集身份；落盘后以 Setup Token 运行模式执行，不跑官方初装。浏览器段（organizations + authorize）由独立 Go `kin-oauth-auth` 发出，走 Chrome TLS 指纹；Setup Token 缺少 attestation 时可使用面板配置的 YesCaptcha 兼容服务解码并重试一次。**scope 由 `runtime_mode` 决定，有效期不由我们伪造**：两条路都申请内部 API 支持的完整 5 项（身份链要 `user:profile`；上游 `/v1/oauth/{org}/authorize` 内部接口不支持 `org:create_api_key`），也都不发 `expires_in`，换回来的是上游的短效票；一年期 mint 不在这里铸造（需要时由本地用短效票换）。 |
| 已有 OAuth → Setup Token | `POST /api/panel/vms/:id/oauth/to-setup-token` | 读 worker 活票，仅切换运行模式；保留 access、refresh、真实过期时间和全部实际 scope。不会凭空增加权限，也不会删 scope。官方一年期 token（`official-setup-token`）不能转。 |
| 官方 `claude setup-token` | 槽内 PTY / 粘贴一年期 oat | 只有 `user:inference`、无 refresh。落盘 `credential_mode=official-setup-token`，与面板转换的完整 Setup Token 区分。 |
| Claude Code OAuth（默认） | 账号面板 → OAuth → Claude Code 授权 | 打开专用终端，VM 内原生 `claude auth login` 生成链接并处理回调；面板保存并同步结果。登录本身不再设 wall-clock 上限（用户节奏），凭证落盘由 180 秒 commit deadline 兜底（`KIN_LOGIN_COMMIT_DEADLINE_MS`）。 |
| 通用授权链接 | `POST /api/panel/vms/:id/oauth/generate-auth-url` | Setup Token 面板默认入口（Cookie 保留备选）。CAI 与 Setup Token 都走面板 PKCE 的 CAI 授权链接（`claude.com/cai/oauth/authorize`）；两个 flavor 均申请完整 6 项浏览器 OAuth scope（含 `org:create_api_key` 与 `user:profile`，与官方 CLI `ALL_OAUTH_SCOPES` 对齐），换票都不请求 `expires_in`，经 `platform.claude.com/v1/oauth/token` 拿到短效活票并跑完同一套 6 跳开通序列，Setup Token 落盘为 `mode=setup-token`（`oauth_registration=console`，不跑官方初装）。要求绑定可用出口。 |

正式凭证的 access/refresh 写入 `credentials.json`（不含 email，同步时也排除 email）；导入时文档顶层和 `claudeAiOauth` 都写 `kinGeneration`，文件仍是 `0444`。`vm.json` / DB 只留 `has_access` / `has_refresh` / email / expiry / generation。

远端与 KVM Claude 槽均以**控制面面板的 `credentials.json` 为唯一真值源**。每次导入、控制面刷新、认证方式变更以及槽位启动/重载，均通过 `slotHost(vm).syncCredentials` / `reconcileSlotCredentials` 单向推送只读副本（远端 SFTP `0400`、KVM Guest `0440 root:<slot-gid>`），并维护 `.credentials.json -> credentials.json` 同目录相对软链接；**绝不回拉槽位文件覆盖面板，也不采纳槽内原生 CLI 写出的独立 `.credentials.json`**。对已运行的槽，启用的 `credential_refresh` 巡检也会检查链接（默认每 300 秒），不等令牌到期，不读取令牌内容、不额外换票、不重启槽。巡检快照的 `link_failures` 单列未修复的槽，与换票结果分开。

粘贴码换票规则：`POST /api/panel/vms/:id/oauth/exchange-code` 支持粘贴 `code#state` 或完整 `https://platform.claude.com/oauth/code/callback?code=...&state=...` 回调链接（误粘 `/oauth/authorize` 授权链接本身会报 400）。CAI 只将上游返回的 `state` 作为 token 请求的 `state`（只有 code 时不发送 `state`）；Setup Token 校验回调 `state` 与会话一致并携带会话 `state` 换票。Claude Code 由原生客户端保存 PKCE，面板将完整授权码交给原进程处理。

### 换票传输

`kin-oauth-auth` 的 cookie 导入和粘贴授权码在换票之后走同一条后续，对齐 2026-11-19 原生登录（`login-20261119-024437`）。authorize 主机仍按 `runtime_mode` 分：cookie 打 `claude.ai`，setup-token 打 `platform.claude.com`。常量在 `crates/control-plane/vm2-oauth/src/contract.rs`。

| 跳 | 请求 |
|---|---|
| browser | 独立静态 Go `kin-oauth-auth`（预编译载荷，源码不在本仓库；`req` + `ImpersonateChrome` + 禁 CookieJar）：`GET /api/organizations` → `POST /v1/oauth/{org}/authorize`，返回 `code#state`。Setup Token 若缺少 attestation，可通过 `routing.oauth.captcha_solver` 调用 YesCaptcha 兼容服务并重试一次；普通 OAuth 和其它错误不解码。 |
| token | `POST /v1/oauth/token`，`axios/1.15.2`，只带 `content-type`。抓包 body 无 `expires_in`、无 Chrome 头；mint 仍可显式带一年期 |
| 1 | `GET /api/oauth/profile`，UA `claude-code/2.1.321`，`cache-control: no-cache` |
| 2 | `POST /api/eval/sdk-zAZezfDKGoZuXXKe`，`sdkCachePartition=served-to-bearer:<uuid>`，尚无套餐字段 |
| 3 | `GET /api/oauth/claude_cli/roles`，只有 accept + authorization |
| 4 | `GET /api/organization/claude_code_first_token_date`，UA `claude-cli/2.1.321 (external, sdk-cli)` |
| 5 | 同一 eval。attributes 带 `subscriptionType`、`rateLimitTier`、`organizationRole`、`subscriptionCreatedAt`，没有 `sdkCachePartition` |
| 6 | `GET /api/claude_cli/bootstrap?entrypoint=sdk-cli&model=claude-opus-5-5` |

不发 Grove PATCH。

- 每次请求 60 秒上限（`OAUTH_REQUEST_TIMEOUT_MS`），不是整条流程 60 秒；helper 的整体超时按 token 加 6 跳留余量。
- 浏览器段由 Go helper 发送 Chrome TLS/HTTP2 与 HTTP 头（`sec-ch-ua`、`sec-fetch-*`、`accept-language`）。`missing_client_attestation` 是缺少 hCaptcha 证明，不是继续调整 TLS/HTTP2 指纹可以绕过的问题；Setup Token 仅在配置解码服务后补证明并重试。
- 不保存响应 Cookie：整个流程只主动带 `Cookie: sessionKey`，`Set-Cookie` 一律不落盘。
- profile / roles / eval / first-token / bootstrap 都是尽力而为：票据已经绑定该账号，不因为后续一跳失败丢掉一次换票。profile 和 bootstrap 都空时身份留空。
- 出口仍是 fail closed：`proxy_url=""` 是本地出口（直连），`null` 是未绑定（`proxy_required`），不因为上游直连就放开。
- **helper 自报能力**：`{"operation":"capabilities"}` 返回 `session-code-bridge`、`setup-token-short-lived`、`proxy-fallback-local`、`setup-token-hcaptcha-attestation`。e2e 按二进制声明选择断言，避免「行为改了但发行二进制还没换」时 CI 必然变红。
- **代理无效时的去向可配**：`KIN_OAUTH_PROXY_FALLBACK=local` 时，浏览器段（organizations + authorize）在出口被拒/不可达后改用本地出口重试一次；其它取值（默认 `off`）直接把代理失败抛给面板。只重试不消耗授权码的阶段，token 那一步永不重放。
- authorize 的来源头会按序回退：上游按调用方 `Origin` 做允许列表，来源不对时是 `403 permission_error: Origin not allowed`（与 sessionKey 失效无关）。`claude.com/cai/oauth/authorize` 已 307 到 `claude.ai/oauth/authorize`，官方 CLI 的 `CLAUDE_AI_ORIGIN` 也是 `https://claude.ai`，所以 `auth.js` 依次尝试「profile 参考来源 → 同一主机的另一来源 → 不带 Origin」；只有这条 Origin 拒绝才换下一组，其它 403 立即失败，全被拒时错误列出尝试过的来源（面板映射成 `origin_rejected`，502）。
- token 端点两种边缘拒绝单独归类，不再和授权码问题混在一起：`429 rate_limit_error` → `token_exchange_rate_limited`（面板 429，提示等 1 分钟再交同一个码，别连点；持续出现说明该出口 IP 被限速）；`403 Request not allowed` → `token_exchange_forbidden`（面板 502，提示换出口，通常是地区不支持）。
- authorize 可能要求 `client_attestation: {hcaptcha_token}`；公开登录页实际渲染 invisible hCaptcha，这不是 TLS/HTTP2 指纹问题。Setup Token 可在「设置 → Anthropic → 接入 → 详细设置 → 登录验证码」配置 YesCaptcha 兼容 `base_url` 和 `client_key`：仅 HTTP 400 `missing_client_attestation` 触发 `HCaptchaTaskProxyless`，5 秒轮询、120 秒上限，以相同 state/PKCE 和返回 UA 重试同一变体一次。配置持久化为 `routing.oauth.captcha_solver`（`0600`），公开 GET/PUT 只返回 `client_key_set`，key 留空保留、显式清除才删除；未配置仍返回 `authorize_client_attestation` / 面板 `client_attestation_required`。普通 OAuth、正常 authorize 和其它错误不调用解码服务；授权链接由浏览器页面自己铸证明，不受影响。

Cookie authorize 的组织 UUID 同时出现在 `/v1/oauth/{uuid}/authorize` 路径和 JSON 的 `organization_uuid` 字段；只有路径 UUID 不够，上游会返回 400 `Invalid request format`。

SSH 扩展槽同样由控制面经绑定出口换票。拿到授权后，提交阶段先启动节点槽并单向同步只读凭据；远端配置按 UTF-8/Buffer 字节长度经 `0600` 临时文件原子替换（凭据写完后 `fchmod` 为 `0400`），不跟随目标符号链接。节点启动失败不代表上游授权失败。

## 刷新规则

**控制面统一决定并执行刷新**。查询操作只读凭据。临期时，控制面先在串行锁内完成刷新和单向投影。

1. 推理临期、定期 `credential_refresh` 巡检、非 refresh 探活临期预检或面板「刷新凭证」触发控制面换票。
2. access 到期前 5 分钟进入刷新窗口（定期巡检提前 15 分钟）；未进窗口则只读现票。新票未过期，导入后不强制 refresh。
3. 控制面先按槽串行并取得宿主锁，再持有与旧版 Go 共用的 `credentials.json.lock`，直到写回凭据并清除 `.refresh-attempt` 日志。请求发出前先将日志落盘，结果未知时保留日志并要求重新授权。升级和回滚都能识别未决日志。
4. 锁内重读控制面 `credentials.json` 与 generation，二次确认仍需刷新。
5. refresh 必须经目标 VM 绑定的出口（`hostProxyUrlForVm`：绑定 SOCKS5、本地 `px-local`，或集群/macOS 节点回环 SSH SOCKS5），未绑定或被封出口一律 fail closed（`proxy_required`）。
6. 成功后原子写控制面 `credentials.json`，重封 `0444` 并修复相对软链接、脱敏回写 `vm.json`，再单向只读投影至目标槽位（投影失败返回可重试 `credential_sync_failed`，保留控制面新票不重放旧 RT）。
7. context/deadline 已取消的迟到响应不得落盘。
8. `invalid_grant` 先重读 generation，识别其他路径已完成的竞争刷新。
9. 上游 401 **不** force-refresh（端点拒票 ≠ 过期；硬刷会把还能用的 grant 烧成 `invalid_grant`）。
10. 目录 / 模型列表 **不** hop worker `/v1/models`。
11. 槽内 cli-node（kernel 推理、初装 hello / `/usage` / 常驻、`setup-token`）带 `CLAUDE_CODE_HOST_REFRESH=1` 和 `CLAUDE_CODE_VERSION`：临期或 401 时只重读只读投影的 `credentials.json`，不请求 token 端点，不写回凭证。否则它与控制面同用一个轮换 RT，后到的一方拿 `invalid_grant`，且其写回会丢掉 `kinGeneration`。运维终端使用官方原生 Claude 2.1.321，它不读这个变量，终端不覆盖其版本号。CRAG v2 拉起的那个进程会在连上 `platform.claude.com:443` / `console.anthropic.com:443` 后先写 `KIN-BLOCK\n`；kin-egress 看到标记就关掉连接，不向 SOCKS 拨号。控制面进程内刷新 走面板侧绑定出口，不受槽内 `KIN-BLOCK` 拦截。

过期且无 refresh 的槽不入调度池。面板「网页可用」与调度选槽同一套资格。

## 网络不变量

以下请求共用该槽绑定的 SOCKS5（控制面 host 或 kernel 透明出口），不允许 VPS 直连 Anthropic：

- `/v1/messages`（Rust kernel cli-hop）
- `/api/oauth/usage`、`/v1/models`（额度与模型，控制面经槽位出口查询；Setup Token 运行模式若保存了完整 OAuth scope，同样可打官方 usage；独立的官方一年期 `claude setup-token` 仍只有 `user:inference`）
- 健康 / 额度探测
- 遥测 sidecar 的 event_logging / eval（若开启）

代理缺失或连接失败时槽位 fail closed，不允许 VPS 直连 Anthropic。

## 面板换票与原生 Claude Code 终端

「OAuth → Claude Code 授权 → 生成授权链接」打开交互终端、可复制的链接和回调输入栏。支持粘贴完整 `code#state` 或授权回调链接，也可直接在终端输入。原生 CC 在临时配置中换票；面板成功保存并同步凭证后才显示完成。关闭或重新连接会结束旧会话，旧链接不再使用。

登录成功后的凭证回填不等待推理内核就绪，也不为保存凭证重启 VM。面板只显示凭证状态和账号信息；VM 内的原生 CC 继续通过现有相对软链接读取同一份凭证。

此入口使用已装载的签名 CRAG 包内原版 Claude Code，不读取 CRAG 源码，也不回退到 `cli-node`。若缺少原生可执行文件，先按[二进制安装说明](DEPLOY.md#crag-v2-二进制更新)补齐包；仅升级面板 OAuth 代码无需替换已有的同版 CRAG 内核。

- 原生客户端的 `.credentials.json` 链接到面板管理的 `credentials.json`。显式导入、控制面刷新和手动同步均以面板凭证为准，单向投影到槽位并修复原生客户端软链接，不让槽内旧文件覆盖面板账号。
- 运维终端在连接时及打开后每 60 秒检查凭证链接，临期时通过控制面现有刷新链路换票并单向投影到槽位。`/sync` 可手动将面板凭证同步到槽位并修复链接，不触发重新授权、不输出 token。若已打开的 CC 仍持有旧凭证，请退出后重开。
- 终端中的 `claude` / `cc` 始终使用包内原生 CC。本地 Docker / KVM 槽使用 `/home/kincli/.kin/crag-v2/claude-code-2.1.321/claude`，集群 Docker 槽使用 `/opt/kin-live/crag-v2/claude-code-2.1.321/claude`。本地缺少程序时从已校验发布包暂存原生客户端；缺包或不可执行会报错。
- 推理使用当前所选内核对应的客户端：标准内核（wrap）启动 `cli-node`，CRAG（`5.0.0`）启动包内原生 CC（历史遗留 `cc` / `cc-node` 已退役，不再用于新部署）。切换时更新 `kernel.json` 的 `claude_bin`；旧的 `KIN_CLAUDE_BIN` 环境变量不覆盖这个选择。OAuth 入口始终使用原生 CC，与推理内核选择无关。
- `/usage`、`/probe`、`/wrap`、`/reload`、`/sync`、`/help`、`/clear` 在 shell 提示符处可用，也支持粘贴后按回车。原生 CC 或其它前台程序运行时，斜杠输入直接交给该程序。
- `login: true` 票据只打开专用登录终端，不能用于运维 shell。运维终端中的 `claude auth login` / `claude setup-token` 提示回到账号面板。

## Codex 登录与代理

`POST /api/panel/vms/:id/oauth/generate-auth-url` 返回槽位绑定的 `proxy_id` 和 `proxy_hint`。Codex 和 SIWC 的链接在服务端本地生成。浏览器打开授权页时使用自身的网络设置，请让浏览器使用相同出口。服务端换票前会核对生成链接时记录的代理和当前绑定。发生变化时返回 409 `session_proxy_mismatch`，需要核对代理并重新生成链接。

批量建槽使用 `require_proxy: true` 和明确的 `proxy_id`。请核对 `allocated_proxy.id`，并在生成链接、换票、`/api/panel/vms/import` 和 `/api/panel/vms/:id/start` 的请求体传入同一个 `expected_proxy_id`。启动时绑定不符会返回 409 `proxy_mismatch`。刷新后可在原标签页粘贴未过期的回调，恢复记录不含账号文件、授权链接或回调内容。

单个 Codex 账号导入时，`/api/panel/vms/account-import/auth-url` 和 `/api/panel/vms/account-import/exchange` 使用同一个 `proxy_id`。已有槽位可同时传 `target_vm_id` 和 `previous_proxy_id`（原先未绑定传 `null`），在 `/api/panel/vms/account-import/commit` 时也传这两个字段。新建时 `create.proxy_id` 或换绑时 `config.proxy_id` 须与授权草稿一致。

## Codex OAuth 自动续期

导入或编辑 Codex 凭证时，Access Token 已过期或将在 15 分钟内过期、且文件包含 Refresh Token 的，保存后自动续期，无需再走一次浏览器授权。未提供到期时间且无法从 Access Token 读取 `exp` 时，不猜测到期时间、不额外换票。

Leader 的 `codex-credential-keepalive` 任务独立于额度探测运行，复用 `routing.credential_refresh` 的 `enabled`、`interval_sec`、`run_on_start`、`concurrency`；默认开启，每 300 秒检查一次。只处理有 Refresh Token 且临期的 Codex 槽，跳过 stopped / dead / error / disabled 和已确认授权失效的槽，不解除人工暂停、额度限制或封禁。SIWC 仍由单独的 keep-alive 任务管理。

共享模式只调用内核的 `ops/refresh`，由内核换票并写入凭证文件；per-slot 模式沿用绑定出口和现有刷新链路。自动刷新与手动刷新、导入共用槽位锁，并在锁内重新读取到期时间和检查授权代次，避免等锁期间票已更新却再次换票。Leader 切换时允许已开始的换票完成写回，沿用现有网络超时，不增加会中断凭证落盘的任务级超时。

凭证保存成功但自动续期暂时失败时，导入/编辑响应仍为 `ok: true`，同时返回 `refreshed: false`、`refresh_error` 和 `refresh_pending: true`，保留磁盘凭证供后续巡检重试，不必重新导入原 Refresh Token。成功返回 `refreshed: true`；无需续期返回 `refreshed: false`。明确的 `invalid_grant`、Refresh Token 撤销/过期/重复使用仍按授权终态处理，`refresh_pending: false`，需要重新授权；自动续期不能恢复这些凭证。

## SIWC：GPT 槽用 ChatGPT 登录

GPT 槽除了 Codex OAuth 和账号文件，还可以用 ChatGPT 登录（Sign in with ChatGPT，SIWC）。这种 token 只对 `https://api.openai.com/v1` 有效，不能用于 Codex 后端，所以目前**只上号、不参与调度**，也不支持导入 SIWC 账号文件。

**上号**：面板生成链接 → 在自己的浏览器里登录并同意 → 浏览器跳到打不开的 `127.0.0.1:1455` 页面 → 把地址栏里的完整地址粘贴回来。「导入 → SIWC 批量」可以给多台空槽各生成一条链接，回调地址一起粘贴，按 `state` 对应到槽位，一台失败不影响其他台。

- 首次授权使用公共客户端 `dynamic_agent_client`，回调会返回分配给本机的 `client_id`；重新授权沿用已保存的 `client_id`，而且必须是同一个 ChatGPT 账号。
- 先取 OpenAI 的签名公钥，再提交授权码。ID token 校验签名（RS256）、签发方、受众、有效期和 `nonce`，授权范围必须包含 `chatgpt.tokens.use.direct`，有一项不符就不保存。
- 所有请求都走该槽绑定的出口，没有出口就报错，不走宿主机网络。

**存储**：token 只写在 `vms/<id>/siwc-credentials.json`（`0600`，原子替换）。`vm.json` 和数据库只有 `codex.siwc` 里的账号信息，不含 token。安装标识在 `data/siwc-host-id`，首次使用时生成，请随 `data/` 一起备份。

**刷新**：access token 有效期约 1 小时，refresh token 30 天，每次刷新都会换新。每天检查一次，距上次刷新满 7 天的自动刷新；也可以在面板手动刷新。`earliest_refresh_at` 之前不刷新。网络错误和 5xx 保留原凭证，下次检查再试；OpenAI 明确拒绝时标记「需重新授权」，不再自动刷新。

**一槽一号**：已用 SIWC 上号的槽，导入 Codex 凭证或槽位包会返回 409，要先清除凭证。清除凭证和「重建新特征」会删除凭证文件与账号信息，「保留原数据重建」两者都保留。这些操作只影响本机，要断开授权请到 ChatGPT 设置里操作。

## 官方 Claude Code 初装

换票（import / exchange-code）进入 `commitImportedOauth` 后，按 `routing.official_cc` 排队。默认自动；**同一槽再次换票也会重新初装**，不因 `already_initialized` 跳过。

| 键 | 默认 | 含义 |
|----|------|------|
| `enabled` | true | 换票后自动排队 |
| `wipe` | true | 清空初装残留文件 |
| `apply_seed` | true | hello 成功后置播种 |
| `reconcile_fingerprint` | true | 官方 userID/machineID 覆盖槽位自造 id |
| `sync_telemetry` | true | 初装成功后写 sidecar 身份并 reload 槽位 |
| `hello_prompt` | `hello` | |
| `timeout_ms` | 240000 | |
| `memory` | `2g` | 仅初装期间 `docker update`；结束/失败收回 768m |

顺序：

1. wipe 初装文件  
2. 物化 `~/.claude/.credentials.json`，且必须是指向 `credentials.json` 的相对软链接  
3. 凭证必须仍在有效期内（access + refresh，未过期）。然后槽内执行 CRAG 包内原生 Claude Code（本地 `/home/kincli/.kin/crag-v2/claude-code-2.1.321/claude`，集群 `/opt/kin-live/crag-v2/claude-code-2.1.321/claude`）跑 `hello`。不使用 `cli-node`（或已退役的 `cc-node`），不注入 `CLAUDE_CODE_VERSION` 或 system prompt。缺原生程序或软链接未建立则报错，不执行  
4. 槽内官方 usage 端点写 5h/7d/Fable 刻度。账号等级只用成功且完整的官方 usage 判定 Pro/Max  
5. 后置播种（含强制 env：`DISABLE_TELEMETRY` 等按 seed_policy）  
6. `~/.claude.json` 的 userID/machineID 写入槽位指纹；清 leftover `.claude/.claude.json`  
7. `sync_telemetry`：写 `kin-identity.json` + `worker.json.telemetry`，reload 槽位拉 sidecar  

换票成功（import / exchange-code）在 `enabled` 时**每次重新初装**（wipe → 物化官方登录文件 → hello），不因「已初装」跳过。推理走 Rust kernel cli-hop。关 `enabled` 后换票不排队；`POST /api/panel/vms/:id/official-cc-bootstrap` 带 `{manual:true}` 仍可跑。

进度：`GET /api/panel/vms/:id/official-cc-bootstrap`。

## 用量刻度

- 面板探测由 `kin-gateway` 在进程内执行（usage、models），经目标槽绑定出口发出。Setup Token 运行模式如果凭证实际 scope 完整，可打官方 `/api/oauth/usage`；scope 只有 `user:inference` 的独立官方 Setup Token 会得到 scope 错误：

- `five_hour` / `seven_day` utilization 0–100
- 成功且完整的官方 `/usage`：有 5h、7d，且能确定 Fable 7d 是否存在；有 Fable 即 Max，没有即 Pro。失败、scope 不足、只有 5h 或 CLI 文本不完整都不改套餐
- Fable `weekly_scoped` → `7d_oi`
- 旧 KIN「窗口滚过后仍 100%」刻度已废弃

已判定 Pro（完整 usage 无 Fable 模型）的槽只探 5h/7d，不再 hop Fable。完整 usage 一旦列出 Fable，即使 hop 403/401 或落盘 pro 也改判 Max。Fable 不可用、7d_oi、家族冷却 **不**把账号标成整号限制。探测早于 `refreshed_at` 不算整号吊销。

## 调度资格

网页「可用」= 调度会选。死凭证出池并拆粘性，记为不可调度（`unschedulable`），只有重新导入凭证或操作员调度开才回池；后台刷新成功不会自动开回。缺 refresh 的过期票不入池。`POST /api/panel/vms/:id/schedulable` 只改是否入池，不改容器状态。四态定义见 `PANEL_API.md`「调度状态（四态）」。

Claude 或 Codex 返回 HTTP 409 且错误码为 `principal_identity_drift` 时，调度器按 `credential_health` 处理身份漂移。默认的 `enforce` 模式在首次确认后隔离该槽。`shadow` 记录判定，`off` 不记录。两种模式和 `enforce` 批量熔断期间都保留原有的认证失败处理，先冷却 30 秒，再冷却 60 秒，连续第三次失败标为 `auth_dead`。

Codex 共享内核报告 `installation_id` 不一致且确认请求尚未发出时，网关先核对账户代次，必要时同步登记。同一账户绑定下最多重派一次。同步后安装标识和代次都稳定、内核仍报告相同冲突，才按身份漂移处理。带 `previous_response_id` 的续轮按原有规则返回 `previous_response_not_found`。普通代次冲突、令牌过期、限流和上游 5xx 不触发身份漂移隔离。

面板提示「身份漂移」时，请在该槽重新登录、重新授权或导入新凭证。`identity_drift` 记录不会随时间过期。只更新槽位包的元数据、刷新令牌、清除冷却或重启服务都不会解除隔离。

## 管理 API

- `POST /api/panel/vms/:id/oauth/refresh`：控制面调用该槽的 `RefreshCoordinator::ensure`。成功 `{ ok, data: { refresh_owner, refresh_class, refreshed, credential: { has_access, has_refresh, needs_refresh, expires_at, ttl_seconds, generation } } }`，不回 token。`fatal` = 凭证被拒；`retryable` = 可稍后重试。
- `POST /admin/vm/oauth/refresh`：同上，可用 `vm_id`。
- `GET /api/panel/oauth`、`GET /admin/vm/oauth`：worker + 脱敏 credential 状态。
- `GET/POST /api/panel/vms/:id/official-cc-bootstrap`：初装进度 / 手动再跑。

Claude CLI 不参与推理或 token rotation；只在初装窗口启动一次，且只在凭证有效、`.credentials.json` 已软链接到 `credentials.json` 之后。
