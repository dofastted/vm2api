# 通用外部集成 API（`/api/integration/v1`）

面向外部控制面、运维脚本或第三方集成面板的受限通用 API。与管理台 `/api/panel/*` 和推理协议 `/v1/*` 严格隔离：使用独立的集成令牌（`sk-int-*`），默认仅允许本机回环接入，并按细粒度 Scope 控制可见与可写能力。

## 网络边界与安全设计

- **默认仅允许回环地址**（`127.0.0.1` / `::1`）：不信任 `X-Forwarded-For` 等转发头，仅校验直连 socket 对端地址。
  - **同机部署**：外部服务直接访问 `http://127.0.0.1:8787/api/integration/v1/...`。
  - **跨机部署（推荐）**：外部服务通过 **SSH 隧道**连接到本机 `127.0.0.1:8787`，无需将集成 API 暴露到公网。
  - **私网/HTTPS 远程直连（可选）**：如需跨机直连，须显式开启 `allow_remote: true`（或环境变量 `VM2API_INTEGRATION_ALLOW_REMOTE=1`），并建议配合 `allowed_ips` 白名单及反向代理 TLS。
- **凭据严格隔离**：
  - 集成令牌只能访问 `/api/integration/v1/*`，无法调用 `/api/panel/*`、`/admin/*` 或 `/v1/*` 推理接口。
  - `VM2API_API_KEY`、面板登录会话（`kin-panel-*`）和普通推理密钥（`sk-vm-*`）均不可调用 `/api/integration/v1/*`。
  - 数据库仅存 HMAC-SHA256 哈希，明文令牌只在创建时返回一次。
- **最小暴露面**：仅开放下述白名单端点。系统升级、内核管理、集群 SSH、整库备份、数据库指标、面板用户、交互终端与凭据/密钥 `reveal` 均不可访问。

## 鉴权方式

支持以下请求头传递集成令牌（按优先级依次读取）：

1. 配置了 `custom_auth_header` 时读取该自定义 Header
2. `X-Integration-Token: <token>`
3. `Authorization: Bearer <token>`
4. `X-API-Key: <token>`

## 权限 Scope

| Scope | 说明 |
|---|---|
| `overview:read` | 读取脱敏后的系统总览指标（健康、实时并发/排队、今日请求/费用/Token、代理池摘要） |
| `vms:read` | 读取 VM 槽位列表/详情与 Gemini 环境列表 |
| `vms:write` | 创建、启动、停止、删除 VM 槽位；创建、删除 Gemini 环境 |
| `proxies:read` | 读取 SOCKS5/HTTP 代理池列表（脱敏，不含账密） |
| `proxies:write` | 导入、探活、绑定、解绑、删除代理 |
| `credentials:write` | 生成 OAuth 授权链接、换码、导入凭证（Cookie / Setup Token / OAuth JSON / API Key）、Gemini OAuth 凭据（Refresh Token / JSON）重新授权 |
| `endpoints:read` | 读取官方 API Key 渠道列表（脱敏，不含上游明文密钥） |
| `endpoints:write` | 创建、更新、删除租户/平台归属的官方 API Key 渠道及其密钥条目（响应不回显明文上游密钥） |
| `keys:read` | 读取受管推理 API Key 列表（脱敏，无明文查看） |
| `keys:write` | 创建、更新、删除受管推理 API Key（支持多层级权限 `platform` / `tenant` / `resource`，默认禁止未限定域的平台全局密钥） |
| `keys:global` | 可选高危权限（默认不授予）：允许创建未限定资源且 `permission_tier: "platform"`、`group_type: "all"` 的平台级推理密钥 |

## 多层级推理密钥权限与双向隔离

推理密钥按 `permission_tier` 分为三层，所有调度路径（VM 槽位、官方 API Key 渠道 `api_endpoints`、Gemini 环境）均执行**双向归属隔离**：

| 层级 (`permission_tier`) | 归属 (`owner_id`) | 允许调用范围 | 防越权约束 |
|---|---|---|---|
| `platform` | `null`（平台/管理员） | 仅可调用平台自建资源（`owner_user_id IS NULL`） | **禁止**调用任何租户/供应商名下的 VM、官方 API Key 渠道或 Gemini 环境 |
| `tenant` | 非空字符串（租户/供应商 ID） | 可调用该 `owner_id` 名下的全部账号服务（`category: "oauth" \| "api" \| "all"`：含其名下 VM、官方 API 渠道与 Gemini 环境） | **禁止**越权调用平台/管理员资源或其他租户资源；缺少 `owner_id` 时 fail-closed |
| `resource` | `null`（平台）或非空 `owner_id` | 仅可调用归属域内**显式绑定**的非空资源集合（`allowed_vms` / `vm_pool_id` / `allowed_endpoints` / `api_endpoint_id` / `allowed_gemini_envs`） | 创建/更新时校验全部资源归属（越权返回 `403 scope_owner_mismatch`）；未绑定任何资源时 fail-closed |

> 租户/供应商创建的官方 API Key 渠道（`POST /api/integration/v1/api-endpoints` 传入 `owner_user_id`）完全独立于平台池，既不会被管理员/平台密钥调度，也不会暴露给其他租户密钥。

## 端点清单

统一信封：成功 `{ "ok": true, "data": ... }`，失败 `{ "ok": false, "error": { "code": "...", "message": "..." } }`。

| 方法 | 路径 | 所需 Scope | 说明 |
|---|---|---|---|
| `GET` | `/api/integration/v1/ping` | 任意有效令牌 | 连通性与鉴权探活，返回当前令牌名称、已授予 Scopes 与网络策略 |
| `GET` | `/api/integration/v1/overview` | `overview:read` | 系统总览实时指标（别名 `/dashboard`） |
| `GET` | `/api/integration/v1/vms` | `vms:read` | 列出 VM 槽位（支持 `?supplier_id=` 过滤） |
| `GET` | `/api/integration/v1/vms/:id` | `vms:read` | 获取单个 VM 槽位详情 |
| `POST` | `/api/integration/v1/vms` | `vms:write` | 创建 VM 槽位（仅接受安全白名单参数，支持 `supplier` 归属标记） |
| `PATCH` | `/api/integration/v1/vms/:id` | `vms:write` | 更新 VM 槽位元数据/调度状态 |
| `PATCH` | `/api/integration/v1/vms/:id/supplier` | `vms:write` | 更新或清除 VM 槽位的供应商归属标记 |
| `POST` | `/api/integration/v1/vms/:id/start` | `vms:write` | 启动 VM 槽位 |
| `POST` | `/api/integration/v1/vms/:id/stop` | `vms:write` | 停止 VM 槽位 |
| `DELETE` | `/api/integration/v1/vms/:id` | `vms:write` | 删除 VM 槽位（自动清理关联供应商标记） |
| `POST` | `/api/integration/v1/vms/:id/oauth/auth-url` | `credentials:write` | 生成 Anthropic OAuth / Setup Token 授权链接 |
| `POST` | `/api/integration/v1/vms/:id/oauth/exchange` | `credentials:write` | 提交 OAuth 授权码换票 |
| `POST` | `/api/integration/v1/vms/import` | `credentials:write` | 导入账号凭证（Cookie / Setup Token / OAuth JSON / API Key） |
| `POST` | `/api/integration/v1/vms/package` | `vms:write` + `credentials:write`（含内联代理另需 `proxies:write`） | 无状态完整 JSON 包导入（支持 Anthropic Docker/KVM、Codex、Gemini，自动按顺序创建新 VM，忽略 `vm.id`，保留指纹/代理/邮箱/凭证；仅支持导入，不开放明文导出） |
| `POST` | `/api/integration/v1/vms/:id/credential/clear` | `credentials:write` | 清掉槽里已导入的账号凭证，槽和容器保留（可再导入新号）；只能清本令牌经 `POST /vms` 建的槽（记录里的 `integration_token_id`），其余返回 403 `vm_not_owned` |
| `GET` | `/api/integration/v1/gemini/environments` | `vms:read` | 列出 Gemini 环境（支持 `?supplier_id=` 过滤） |
| `GET` | `/api/integration/v1/gemini/environments/:id` | `vms:read` | 获取单个 Gemini 环境详情 |
| `GET` | `/api/integration/v1/gemini/environments/:id/stats` | `vms:read` | 获取单个 Gemini 环境的用量统计（含按模型汇总） |
| `POST` | `/api/integration/v1/gemini/environments` | `vms:write` | 创建 Gemini 环境（支持自动分配代理与 `supplier` 标记） |
| `POST` | `/api/integration/v1/gemini/package` | `vms:write` + `credentials:write`（含内联代理另需 `proxies:write`） | 无状态 Gemini 完整 JSON 包导入（保留环境指纹、`installation_id`、代理与 OAuth/API Key 凭据，顺序分配新 `g-XX` 槽位；仅支持导入，不开放明文导出） |
| `PATCH` | `/api/integration/v1/gemini/environments/:id` | `vms:write` | 更新 Gemini 环境元数据/状态 |
| `PATCH` | `/api/integration/v1/gemini/environments/:id/supplier` | `vms:write` | 更新或清除 Gemini 环境的供应商归属标记 |
| `POST` | `/api/integration/v1/gemini/environments/:id/import` | `credentials:write` | 导入 Gemini 凭证 |
| `DELETE` | `/api/integration/v1/gemini/environments/:id` | `vms:write` | 删除 Gemini 环境（自动清理关联供应商标记） |
| `POST` | `/api/integration/v1/gemini/environments/:id/authorization` | `credentials:write` | **已下线，返回 `404 not_found`**。Gemini Google OAuth 登录改走面板里的 agy 终端登录（`terminal-ticket` 的 `login: true` + WebSocket 终端），不再有“发起授权”的服务端接口 |
| `PUT` | `/api/integration/v1/gemini/environments/:id/authorization` | `credentials:write` | 用 Refresh Token（`1//…`）或含 Refresh Token 的原始凭据 JSON 重新授权已有的 OAuth 环境；请求里没有 Refresh Token 时返回 `400 gemini_oauth_import_invalid`，不再接受 `attempt_id` + `code` 的“完成授权” |
| `GET` | `/api/integration/v1/suppliers` | `vms:read` | 聚合列出所有供应商归属目录及名下 VM / Gemini 统计 |
| `GET` | `/api/integration/v1/afo/mode` | `overview:read` | 读取当前 AFO 后端模式与生效能力 |
| `PATCH` / `PUT` | `/api/integration/v1/afo/mode` | `overview:read` + `vms:write` | 更新非环境变量锁定的 AFO 后端模式配置 |
| `GET` | `/api/integration/v1/api-endpoints` | `endpoints:read` | 列出官方 API Key 渠道（支持 `?owner_user_id=` 过滤，脱敏） |
| `POST` | `/api/integration/v1/api-endpoints` | `endpoints:write` | 创建官方 API Key 渠道（支持 `owner_user_id` 归属隔离，不返回上游明文） |
| `PATCH` | `/api/integration/v1/api-endpoints/:id` | `endpoints:write` | 更新官方 API Key 渠道 |
| `DELETE` | `/api/integration/v1/api-endpoints/:id` | `endpoints:write` | 删除官方 API Key 渠道 |
| `POST` | `/api/integration/v1/api-endpoints/:id/keys` | `endpoints:write` | 向渠道追加上游 API Key 条目（不返回明文） |
| `DELETE` | `/api/integration/v1/api-endpoints/:id/keys/:keyId` | `endpoints:write` | 删除渠道内指定上游 API Key 条目 |
| `GET` | `/api/integration/v1/proxies` | `proxies:read` | 列出代理池节点（脱敏） |
| `POST` | `/api/integration/v1/proxies/import` | `proxies:write` | 导入代理节点 |
| `POST` | `/api/integration/v1/proxies/:id/probe` | `proxies:write` | 探测代理连通性 |
| `POST` | `/api/integration/v1/proxies/:id/bind` | `proxies:write` | 绑定代理到 VM |
| `POST` | `/api/integration/v1/proxies/:id/unbind` | `proxies:write` | 解绑代理 |
| `DELETE` | `/api/integration/v1/proxies/:id` | `proxies:write` | 删除代理 |
| `GET` | `/api/integration/v1/api-keys` | `keys:read` | 列出受管推理密钥（脱敏） |
| `POST` | `/api/integration/v1/api-keys` | `keys:write` | 创建受限推理密钥（仅创建时返回明文 `key`） |
| `PATCH` | `/api/integration/v1/api-keys/:id` | `keys:write` | 更新受管推理密钥 |
| `DELETE` | `/api/integration/v1/api-keys/:id` | `keys:write` | 撤销并删除受管推理密钥 |

## 管理员配置与令牌管理（仅面板 `admin` 角色）

以下管理接口仅允许 vm2api 管理员（`admin` 会话或 `VM2API_API_KEY`）调用：

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/api/panel/integration/config` | 读取集成 API 配置与可用 Scope 列表 |
| `PUT` | `/api/panel/integration/config` | 更新 `enabled`、`allow_remote`、`allowed_ips`、`custom_auth_header` |
| `GET` | `/api/panel/integration/tokens` | 列出已签发的集成令牌（脱敏） |
| `POST` | `/api/panel/integration/tokens` | 创建新令牌 `{ name, scopes?, expires_in_days? }`，仅此一次返回明文 `token` |
| `PATCH` | `/api/panel/integration/tokens/:id` | 更新令牌名称、Scopes、启用状态或过期时间 |
| `DELETE` | `/api/panel/integration/tokens/:id` | 吊销并删除令牌 |

## 环境变量（可选）

- `VM2API_INTEGRATION_ENABLED`：`1`/`0` 控制总开关
- `VM2API_INTEGRATION_ALLOW_REMOTE`：`1`/`0` 是否允许非回环地址访问（默认 `0`）
- `VM2API_INTEGRATION_ALLOWED_IPS`：远程模式下允许的 IP 列表（逗号分隔）
- `VM2API_INTEGRATION_AUTH_HEADER`：可选自定义鉴权 Header 名称
- `VM2API_INTEGRATION_TOKEN`：可选环境变量引导令牌（≥24 字符）
- `VM2API_INTEGRATION_SCOPES`：环境变量引导令牌的 Scope 列表（逗号分隔）

## AFO 后端模式与供应商归属（可选）

当 `vm2api` 作为外部控制面（如 AFO）的执行后端运行时，可通过环境变量或运行时接口启用 `afo` 模式（默认 `standalone`，零数据库迁移，配置与标签持久化在 PostgreSQL）。

### 模式配置与端点

- **读取 / 更新模式**：
  - 集成 API：`GET /api/integration/v1/afo/mode`、`PATCH|PUT /api/integration/v1/afo/mode`；并在 `GET /api/integration/v1/ping`、`GET /api/integration/v1/overview` 返回 `backend_mode` 与 `afo_mode`。
  - 管理台：`GET /api/panel/afo/mode`、`PATCH|PUT /api/panel/afo/mode`；并在 `GET /api/panel/me` 返回 `backend_mode` 与 `afo_mode`（`afo` 模式下管理台顶部展示只读提示横幅，可选跳转至 `panel_url`）。
- **环境变量**（显式设置时优先于持久化配置，并在响应 `env_locked` 字段中标注）：
  - `VM2API_BACKEND_MODE`：`standalone`（默认）或 `afo`
  - `VM2API_AFO_PANEL_URL`：可选外部控制面面板 URL（仅允许 `http://` / `https://`，不含凭证）
  - `VM2API_AFO_DEFAULT_ANTHROPIC_KERNEL`：`afo` 模式下 Anthropic 槽位默认镜像内核（默认 `crag-debian13`）
  - `VM2API_AFO_DEFAULT_ANTHROPIC_RUNTIME`：`auto`（默认）|`kvm`|`docker`
  - `VM2API_AFO_ALLOW_PLATFORM_PROXY_FALLBACK`：`1`/`0`，是否允许外部归属创建在无专属代理时回落平台代理池（`afo` 模式默认 `1`）
  - `VM2API_AFO_AUTO_BIND_CRAG_SUBSCRIPTION`：`1`/`0`，是否在委托创建 Anthropic CRAG 槽位时自动绑定订阅席位（`afo` 模式默认 `1`）
  - `VM2API_AFO_ALLOW_EXTERNAL_OWNER_IDS`：`1`/`0`，是否允许写入外部租户 `owner_user_id`（`afo` 模式默认 `1`）
  - `VM2API_AFO_GEMINI_MOCK`：`1`/`0`，Gemini Mock 开关（默认 `0`，仅在 `afo` 模式下生效）。该模式没有移植到 Rust，不要开启，见下文。

### Anthropic `crag-debian13` KVM 默认与 `AF_VSOCK` 沙箱

- 在 `afo` 模式下调用 `POST /api/integration/v1/vms` 或 `POST /api/integration/v1/vms/import` 且未显式指定 `kernel` / `runtime_type` 时：
  - 默认选用 `crag-debian13` 与 `dataplane=crag`，并在 `auto_bind_crag_subscription=true` 时自动绑定可用 CRAG 席位。
  - `default_anthropic_runtime=auto` 仅在目标为本机（无 `node_id`）、本地存在 `share/os/crag-debian13` EROFS/内核/initrd 资产且宿主机 `/dev/kvm` 探活成功时自动选择 `kvm`（不要求控制面容器内安装 `qemu-system-x86_64`，QEMU 运行于同级 `kin-kvm` 容器中）；否则自动回落 `docker`。
- 启用 `vhost-vsock` 的本地 `kin-kvm` 容器会自动附加最小权限 seccomp 策略（`crates/control-plane/vm2-slot/data/slotdrv/kvm-vsock-seccomp.json`，基于 Docker 默认策略仅增量放行 `socket(AF_VSOCK=40)`），并在宿主机启用 AppArmor 时附加 `apparmor=unconfined`、存在 `/dev/vsock` 时按需透传设备；缺少该安全策略的既有 vsock KVM 容器在下次启动或重载时自动重建。

### 供应商归属标记（Supplier Tags）

- 支持在创建/更新 VM 槽位与 Gemini 环境时传入 `supplier` 对象（`{ supplier_id, supplier_name, supplier_email?, supplier_tier?, external_source? }`）或扁平字段 `supplier_id` / `supplier_name`。
- 独立打标与清除：
  - `PATCH /api/integration/v1/vms/:id/supplier` / `PATCH /api/panel/vms/:id/supplier`
  - `PATCH /api/integration/v1/gemini/environments/:id/supplier` / `PATCH /api/panel/gemini/environments/:id/supplier`
  - 传入 `{"supplier": null}` 清除归属标记；删除对应 VM 或 Gemini 环境时自动清理其归属记录。
- 筛选与聚合：`GET /api/integration/v1/vms?supplier_id=<id>`、`GET /api/integration/v1/gemini/environments?supplier_id=<id>` 及 `GET /api/integration/v1/suppliers`（面板侧对应 `GET /api/panel/suppliers`）。

### Gemini Mock 模式（未移植到 Rust，不要开启）

- Node 版的 Gemini Mock 模式没有移植到 Rust。开关仍可读写（`VM2API_BACKEND_MODE=afo` 加 `VM2API_AFO_GEMINI_MOCK=1`，或通过 `/afo/mode` 设置 `gemini_mock: true`），开启后：
  - Gemini 模型的 HTTP 推理请求与 `/v1beta/models` 返回 404 `not_found`（`failover.queue_keepalive_delay_ms` 设得很小时，流式请求可能改为 SSE 内的 502 错误）；Responses WebSocket 返回错误帧 502 `upstream_unavailable`。图片接口和 Google AI Plan 直连入口不受影响。
  - `/api/integration/v1/gemini/environments*` 与 `/api/panel/gemini/environments*` 不做模拟，照常操作真实宿主 Gemini 守护进程。
  - `/api/panel/afo/usage` 的 Gemini 环境列表改读旧 Mock 数据（设置项 `afo_mock_gemini_envs`），Rust 不写入它。
