# Changelog

## 2.0.243 — 2026-12-22

## 一句话概览

Google 账号初始化不再被客户端条款信号误判失败，五款 Codex 生图模型可以正常出图，管理员还能拒绝或观察 Claude 订阅账号上来路不明的会话。

## 主要更新

- **拒绝外来会话**　管理员可以在「设置 → 账号池 → 辅助设置」里，把 Claude 订阅账号的「拒绝外来会话」设为关闭、观察或强制执行，分组池可以单独覆盖。默认关闭。观察模式只在请求日志里标记，不拦截。（#4801）
- **导入与规格**　导入会新建计算机的 Claude 包时，可以选择模拟 macOS、Linux 或 Windows。macOS 规格页还能导入自带的特征值 JSON，非法值会被拒收。（#4835、#4840）
- **虚拟机与浏览器桌面**　从详情页返回虚拟机列表时，会保留筛选、页码和滚动位置。创建槽位后，提示里可以直接打开槽位详情。浏览器桌面第一次连接被断开时会自动重连，断开后也有「重新连接」按钮。（#4821、#4822、#4823、#4824）
- **Gemini OAuth 并发**　Gemini OAuth 和 Antigravity 账号又可以在面板上设置单账号并发，面板显示的容量也和实际一致。（#4839）

## 问题修复

- **Google 账号初始化**　换了网络或 VPN 后在 AGY CLI 授权的账号，初始化不再因为 `GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT` 这个前置信号直接判死。资格请求改用和宿主 agy 一致的身份，客户端条款类的失败会如实报错。（#4827、#4838）
- **Google 403 封禁识别**　Google 返回的 403 同时带客户端条款信号和明确封禁码时，会按封禁处理，不再当成普通的客户端不支持、只冷却几秒。本版只改了旧 Node 和 Python 两处，Rust 侧还没跟进。（#4841）
- **Codex 生图**　`gpt-image-2.6-sunburst`、`gpt-image-2.5-flare`、`gpt-image-2.5-sunburst` 不再因为上游返回的后端型号 `gpt-image-2-codex` 被误判，报 `502 model_mismatch`。这一修复只在本地模拟上游验证过。流式生图返回 `502`（`eof_without_image`）的原因还没查清，本版只补充诊断日志。（#4836）
- **CRAG memory 目录（已知风险）**　请求没有带 cwd 时，网关会为新 CRAG 还原 memory 目录。这只是 #4806 在 vm2api 这一侧的部分修复，问题还没解决；配套的 CRAG 修复（crag#137）要等本版部署后才能上线。这项改动在独立复验中没有通过：有 cwd 的场景下，工具明确读取另一个项目的 memory 时，路径可能被误改写到当前项目（Linux 槽且未开启 memory 对齐 cwd，或 macOS 切到 Linux 时）。后续修复正在进行。（#4837）
- **Codex 请求兼容**　长会话里修改了 `spawn_agent` 的角色说明后，不再报 `400 conflicting schema`。健康的 `gpt-6.2-sol` 槽位不再因为缺少某个响应头被误判为降级。（#4789、#4792）
- **面板与内核**　建槽、绑定出口后，概览页会马上显示最新状态。批量把缓存内核装到多个槽位时，不再只成功第一个、其余报 `kernel_pull_busy`。（#4826、#4834）

## 底层优化

- **入站身份隔离**　每个入站请求由服务端分配编号，并校验授权、出站和数据库记录是否一致，避免两个请求带了相同的客户端请求号时串用租约。**按自定义请求号查请求日志的调用方，请改用响应头 `x-kin-ingress-id`。**（#4808、#4814）
- **调度与限流**　双网关共享执行位时，按兼容的候选唤醒，并批量释放执行位，高压下排队 p95 明显下降。作者自测常规负载下略有回退，也还没在真实云端长流上验证。共享执行位默认关闭。另外合并了 Redis RPM 校窗计数，并拆分了入站到数据库预留阶段的耗时统计。（#4779、#4830、#4819）

## 升级说明

- 本版新增数据库迁移 `060_claude_session_trust.sql`。它新建 Claude 会话信任表，并给账号池表加一列带 `CHECK` 约束的字段，不能蓝绿无中断升级，请执行 `deploy/bluegreen/bg-deploy.sh --restart`，预留短暂停机时间。
- 按自定义请求号查请求日志的脚本或调用方，请改用响应头 `x-kin-ingress-id`。
- #4837 带有上面提到的 memory 路径误改写风险。用到跨项目 memory 的 Claude 槽位，升级后请留意 memory 读写是否正常。
- 本版沿用 CRAG `6.0.41`、Claude Code `2.1.348`、CRAGGemini `0.6.55`，配套官方 AGY `1.6.0`。面板和所有平台的推理请求默认由 Rust 处理。

## 2.0.242 — 2026-12-22

## 诊断日志

- **Codex 生图**　使用生图专属密钥遇到 `502 invalid_image_response` 时，可以按 `request_id` 查找网关的 `rejected upstream image JSON` 或 `rejected upstream image SSE` 警告。日志会给出拒收原因 `reason`。例如遇到 `model_mismatch` 时，可以对照请求模型 `model` 和上游返回的 `upstream_model`。流式生图失败时，还可以查看上游的 `error_code` 和 `error_type`。上游标签经过清洗，缺失时显示 `-`。（#4831）
- 本版仅增加排查信息，沿用原有的响应校验和计费规则。具体的 502 原因需要在升级后复测确认。

## 升级说明

- 从 v2.0.241 升级没有新增数据库迁移，蓝绿部署无需 `--restart`。从 v2.0.238 跨版升级时，迁移 059 仍需 `--restart`。

## 2.0.241 — 2026-12-21

## 问题修复

- **Codex 子线程排队**　同时启动多个原生子线程时，主线程和各子线程现在各自排队，减少互相等待导致的 `429 session_queue_timeout`。网关确认子线程所属的根会话后，会把它计入根会话，不额外占用每日新会话名额。（#4716，#4783）
- **JEV 审核密钥恢复**　审核服务返回 `429` 或 `529` 时，密钥会先冷却 30 秒，之后自动恢复可用。连续遇到这两种错误时，冷却时间逐步延长到 1 分钟、2 分钟，最长 5 分钟。管理员在面板点击「恢复调用」后，实际执行审核的服务也会立即重新启用这把密钥。`401` 鉴权失败仍需人工处理。（#4791，#4797）

## 升级说明

- 从 v2.0.240 升级没有新增数据库迁移，蓝绿部署无需 `--restart`。从 v2.0.238 跨版升级时，迁移 059 仍需 `--restart`。

## 2.0.240 — 2026-12-21

## 主要更新

- **虚拟机列表**　可以按厂牌切换视图，查看各组概况，也可以在「全部」里跨厂牌排序和批量操作。综合列表会随屏幕宽度调整，取代原来的机架和热力矩阵视图。（#4785）
- **分栏设置**　Anthropic、OpenAI 和 Google 分栏分别显示适用的套餐、额度和使用情况。每个分栏都能单独记住列宽、列顺序和编号显示偏好，还可以同时展开多个槽位的快看，对照账号状态。（#4804）

## 问题修复

- **大额冷请求**　如果所有可用槽位都因请求过大、缓存未命中而触发额度保护，网关会返回 `429 quota_guard_request_too_large`，并省略 `Retry-After`。请缩短上下文或拆分请求，避免客户端把它当作临时故障反复重试。槽位并发已满时仍返回 `503`。（#4798）
- **Gemini 宿主升级**　宿主维护组件版本落后或未上报版本时，面板会在更换载荷前提示同步，避免升级后推理服务无法启动。镜像安装的一键升级会同步更新宿主的 `deploy/install.sh`，离线安装包也会检查 AGY 是否满足载荷要求。（#4796）
- **KVM 授权同步**　宿主许可有效但虚拟机未收到授权时，订阅页会列出受影响的槽位，单槽授权页会显示同步状态。系统会自动轮流重试，控制面重启或接管后也会重新核对。（#4799）
- **Google 额度**　额度快照过期后，虚拟机快看会隐藏旧的模型余量，等拿到新快照再显示。（#4807）
- **Codex 生图**　使用生图专属密钥调用 `gpt-image-2` 或 `gpt-image-2.6-flare` 时，网关现可识别 Codex 在响应中返回的后端型号，修复图片已生成却收到 `502 invalid_image_response` 的问题。（#4813）

## 升级说明

- 从 v2.0.239 升级没有新增数据库迁移，蓝绿部署可按常规流程升级，无需 `--restart` 或手动执行 `wrap-cli/sync`。从 v2.0.238 跨版升级时，迁移 059 仍需 `--restart`。
- 如果看到 `gemini_host_bundle_outdated`，请到「设置 → Gemini 维护」复制宿主同步命令，在宿主机执行后重试。
- 本版沿用 CRAG `6.0.41`、Claude Code `2.1.348`，CRAGGemini `0.6.53` 配套官方 AGY `1.6.0`。面板和所有平台的推理请求默认由 Rust 处理。

## 2.0.239 — 2026-12-21

## 一句话概览

管理员新建生图专属密钥时，默认就能使用全部可用的 Codex 和 Gemini 生图资源，省去创建和绑定实体账号池的步骤。

## 主要更新

- **生图专属密钥**　新增「全部可用资源」模式（`pool_binding_mode=all_resources`）。网关按每次请求的模型和租户权限选择可用账号，包括内置虚拟池里的账号，以及没有 VM 的宿主 Gemini 环境。（#4784）
- **指定账号池**　需要限定资源范围时，仍可选择「指定账号池」。已有的按池绑定密钥（`strict_pool`）继续使用原来指定的池，普通密钥的路由规则保持原样。（#4784）
- **Gemini 环境**　在 VM 列表停用环境前，面板会显示目标和影响，确认后才执行。（#4787）

## 问题修复

- **Claude 长对话**　CRAG 6.0.41 在压缩上下文时，让共享缓存的分支沿用父会话的系统提示词和 1 小时缓存时长，减少重复处理相同上下文的情况。（dofastted/crag#134、#4800）
- **Codex 用量**　只有周额度的账号，在 VM 统计和概览中只显示周额度，避免空白的 5 小时窗口引起误解。（#4786）
- **客户端拦截**　网关对被拦截的客户端统一返回 `client_blocked` 错误码，方便调用方识别。同步修复 PostgreSQL 18 端到端测试基线。（#4777）

## 配套版本与默认架构

| 组件 | 版本与默认设置 |
|---|---|
| vm2api | `v2.0.239`，默认纯 Rust 面板，Anthropic、Codex、Gemini 和 API 直连均使用 Rust 数据面 |
| CRAG | `6.0.41`（`payload-2026.12.21-crag-6.0.41`），沿用原签发和载荷密钥 |
| CRAGGemini | 已核验 R2 最新版 `0.6.53`，常规升级保留宿主已安装的载荷 |
| Claude Code | `2.1.348` |
| AGY | 官方原版 `1.6.0` |

## 升级说明

- **从 v2.0.238 升级请预留短暂停机时间。** 控制面启动时必须执行本版唯一新增的 PostgreSQL 迁移 `059_image_key_all_resources.sql`。它会重建生图密钥约束，蓝绿部署请执行 `deploy/bluegreen/bg-deploy.sh --restart`。
- 已开启生图专属密钥的环境，请保留 `.env` 中的 `KIN_IMAGE_KEY_FLEET_VERSION=1`。等所有网关和调度器完成升级、迁移 059 执行成功后，再签发「全部可用资源」密钥。
- 已有 Claude 槽位请在面板将 CRAG 更新至 `6.0.41`，让压缩缓存修复生效。使用 CRAGGemini `0.6.53` 的宿主请配套 AGY `1.6.0`。

## 2.0.238 — 2026-12-21

## 一句话概览

OpenAI/Codex 定时降级检测会跳过正常账号，受限账号经探针复测正常后自动解除限制，调度权重保持不变。

## 主要更新

- **定时检测**　只复测运行中已降级、受限或尚未探测的账号，手动检测仍可覆盖所有运行中的账号。（#4761）
- **调度等级**　探针测到正常时不再自动把等级提到 10，自动换代理时也不再把等级改回 `auto`。（#4761）
- **检测详情**　插件页（`/plugins`）显示下次检测时间和账号数，槽位页（`/vm`）显示受限原因，日志页（`/logs`）可查看当前降级信号并跳转到对应槽位。（#4761）
- **会话管理**　管理员可限制最近 60 分钟内的新会话数，并分别查看活跃主会话、空闲保留席位和子代理。（#4754、#4769）
- **槽位管理**　Claude 和 GPT 的账号、配额、统计和运维弹窗布局更统一，删除槽位后复用编号也能正确显示新账号的邮箱和名称。（#4738、#4749）

## 问题修复

- **跨网关额度**　流式请求会先预留调用次数，避免多个网关重复使用最后一次额度，状态为空的旧密钥也能正常预留额度。（#4772、#4774）
- **账号恢复**　修复了 Claude 额度回落后面板仍显示受限，以及查询用量时遇到 401 就误停可用账号的问题。（#4765、#4756）
- **Codex 额度**　修复了单个窗口刷新导致另一窗口提前解限的问题，也避免了延迟写回的旧状态影响新授权的账号。（#4760、#4762）
- **长对话**　Codex 续聊能识别多次更新的 MCP 工具，清理旧对话时也能避免误删新记录。（#4746、#4750）
- **Claude 续聊**　工具返回时可以等待上一轮释放席位，子代理共用主会话席位，减少并发时的排队超时和重复占位。（#4697、#4684、#4769）
- **请求限制**　调整 Codex 请求体上限后运行中的内核会立即同步，Gemini 也会按管理员设置拒绝或截断超长输入。（#4748、#4768）
- **Claude 请求**　网关会根据当前内核支持的时长设置缓存，本地参数错误也不再触发会话封禁。（#4755）
- **拒答缓存**　只从用户发言中提取片段，减少因共用系统提示词而误拦其他请求的情况。（#4759）
- **面板升级**　修复了 ARM64 主机选错架构和镜像拉取失败后版本号提前更新的问题。（#4747、#4752）
- **网关调度**　多台网关可协调使用执行位，按实时连接判断远端槽位是否在线，并记录读取请求、鉴权或申请并发席位失败的原因。（#4772、#4753、#4770）
- **数据存储**　SQLite 工具仅用于离线迁移和验证，日常请求由 Rust 网关通过 PostgreSQL 和 Redis 处理。（#4764）

## 配套版本与默认架构

| 组件 | 本版对齐版本 / 状态 |
|---|---|
| vm2api | `v2.0.238`（默认纯 Rust 面板 + 全平台 Rust 业务流） |
| CRAG | `6.0.40`（`payload-2026.12.20-crag-6.0.40`） |
| CRAGGemini | 兼容 0.6.52（R2 最新，已核验），常规升级保留宿主已装载荷 |
| Claude Code | `2.1.348`（上游已有 `2.1.353`，待后续 CRAG 同步） |
| AGY | `1.6.0`（`AGY_SUPPORTED` 已对齐） |

## 升级说明

- **从 v2.0.237 升级请预留短暂停机时间**，控制面启动时会自动执行 049～058 共 10 个 PostgreSQL 迁移。
- 049 清理历史拒答缓存中的系统提示片段，050～054 和 056 保留席位相关迁移历史，055 为 Codex 状态写回增加顺序保护。
- 057 为跨网关请求预留调用次数，058 记录槽位退役后代理为哪个账号保留。
- 049 和 051～054 会阻止蓝绿无中断切换，蓝绿部署请运行 `deploy/bluegreen/bg-deploy.sh --restart`。
- 常规升级保留已安装的 CRAGGemini 载荷，使用 0.6.52 时请配套原版 AGY 1.6.0。

## 2.0.237 — 2026-12-21

### 一句话概览

CRAG 6.0.40 修好了零注入和最简官方提示词，面板也能实时看请求、签发生图专属密钥，Codex 周额度显示更准确。

### 主要更新

- **实时日志**　新请求自动出现在列表里，长时间生成的请求也能持续跟踪。（#4669、#4671、#4691）
- **生图专属密钥**　管理员可限定模型和账号池，按实际用量、成功请求次数或交付张数计费并核对账单。（#4702、#4710、#4715）
- **槽位管理**　在列表里就能查看 Claude、GPT 和 Gemini 的关键状态，测试、诊断和授权入口也更统一。（#4694、#4719、#4721、#4737）
- **ARM64 支持**　装有对应签名包的本地 Linux ARM64 Docker 槽位可原生运行 CRAG，减少跨架构模拟开销。（#4696）

### 问题修复

- **Claude 提示词**　零注入原样保留传入的系统提示词，最简官方档恢复精简内容，修改槽位策略后立即生效。（#4744）
- **Codex 额度**　仅有周额度的 pro / prolite 账号只显示实际下发的 7D 窗口，移除空白 5H 栏，双窗口账号刷新时也会保留已用满的窗口。（#4742、#4745）
- **Codex 换号与续聊**　换号后旧账号的限额和冷却不会跟过来，续聊时也会核对原会话所属的账号和工作区。（#4698、#4725、#4729、#4731、#4736、#4741）
- **Gemini 授权**　常规账号可直接重新授权，Workspace 和 Business Team 账号查不到额度时也能正确识别状态。（#4733、#4739）
- **OpenAI 计费**　修正快速模式的价格和用量归属，管理员设置的覆盖价在重启后仍然有效。（#4704）

### 配套版本与默认架构

| 组件 | 本版对齐版本 / 状态 |
|---|---|
| vm2api | `v2.0.237`（默认纯 Rust 面板 + 全平台 Rust 业务流） |
| CRAG | `6.0.40`（`payload-2026.12.20-crag-6.0.40`） |
| CRAGGemini | `0.6.49`（`payload-2026.12.19-gemini-0.6.49`） |
| Claude Code | `2.1.348` |
| AGY | `1.6.0`（`AGY_SUPPORTED` 已对齐） |

### 升级说明

- **请预留短暂停机时间。** 从 v2.0.236 升级时会自动执行 6 个兼容存量数据的数据库迁移（043～048），其中 044 和 046 会阻止蓝绿无中断切换，蓝绿部署请运行 `deploy/bluegreen/bg-deploy.sh --restart`。
- **更新已有 CRAG 槽位。** 控制面升级后，在面板的内核管理页选择 CRAG「升级到锁定版本 6.0.40」并确认，沿用现有密钥。

## 2.0.236 — 2026-12-20

- **紧急修复 Gemini 授权后项目分配异常**（#4723）：补齐 AGY 1.6.0 统一登录及重新授权后的 Google Cloud 项目引导激活与轮询分配流程，修复 Google Pro 等账号授权成功却卡在缺少项目 ID（`gemini_onboarding_project_missing`）无法使用的问题。
- **升级说明**：本版为基于 `v2.0.235` 的热修复版本，无新增数据库迁移，支持平滑升级与蓝绿无中断切换；配套载荷与 `v2.0.235` 完全一致（CRAG `6.0.39` 内嵌 Claude Code `2.1.348` + CRAGGemini `0.6.49` + 原版 AGY `1.6.0`），此前卡在项目缺失的账号在升级后重新走第 2 步授权即可恢复。

## 2.0.235 — 2026-12-20

- **面板后端读路径 P0 提速**（#4673）：将面板会话鉴权合并为单次关联查询、消除连接池嵌套占用，并将密钥列表改为非阻塞后台刷新，显著降低面板打开与列表加载延迟。
- **面板全站加载体验与骨架屏治理**（#4672）：为集群、风控、统计与密钥页面补齐通用骨架屏、路由预取与图表按需加载，筛选切换与后台刷新期间保留旧数据防闪白，并在登录/登出/切换账号时彻底清空并隔离查询缓存。
- **修复 Codex 音频能力 400 的按模型退避与安全换槽**（#4687）：当某个槽位或模型不支持音频输入返回 400 时，按槽位与模型维度精准退避并在未提交前安全换槽重试，同时保护固定槽位、续接会话与内核禁止重试标记。
- **引入图片专用 API Key 隔离门禁与 042 数据库迁移**（#4693）：新增 `042_api_keys_image_policy.sql` 增量迁移，在路由前拦截冲突凭据、限定图片专用密钥的模型可见范围并在调度与计费前做好策略隔离，为后续图片专用能力奠定基础。
- **升级说明**：本版新增增量数据库迁移 `042_api_keys_image_policy.sql`（为 `api_keys` 表新增默认值 `'standard'` 的 `key_mode` 与可空 `image_billing` 字段），兼容存量数据，支持平滑升级与蓝绿无中断切换；配套载荷维持 CRAG `6.0.39`（内嵌 Claude Code `2.1.348`）与 CRAGGemini `0.6.49`（官方原版 AGY `1.6.0`）。

## 2.0.234 — 2026-12-19

- **全链路统一对齐 Claude Code 2.1.348 与一键安装同步**（#4682）：将协议基线、网关/控制面默认版本及一键安装和容器启动脚本全部对齐到 `2.1.348`，升级时自动单调刷新协议规格，避免旧版本基线掩盖新能力。
- **修复 Gemini 403 验证与申诉链接丢失问题**（#4648）：当账号触发 Google 风控验证或封禁且错误体中链接被剥离时，通过宿主日志提取、代理探测与本机通道自动找回验证/申诉链接并展示在面板与错误返回中。
- **修复多轮输出消息 ID 复用导致客户端历史被覆盖**（#4683）：每次响应与无 ID 工具调用均生成唯一标识，覆盖 Responses、Chat、Anthropic、Gemini 与 WebSocket 场景，修复客户端持久化历史互相覆盖的问题。
- **修复日志按历史会话 ID 查不到同租户在飞请求**（#4686）：列表、汇总与导出统一关联历史与实时会话映射并严格隔离租户，Rust 面板直接读取网关在飞状态，长请求执行中也能按会话 ID 完整查到。
- **修复跨平台 API Key 误路由导致的 503 号池耗尽报错**（#4685）：调度前严格校验密钥的平台分组与严格号池范围，避免 OpenAI 等模型被误送往不匹配的虚拟号池而返回误导性 503。
- **修复 Codex 额度合并平局与账号归属边界问题**（#4680）：补齐流式累计回写、槽位晋升、刷新异常与插件账号归属及面板排序中的多处边界问题，额度展示与调度判断更准确。
- **修复开启仅限 Claude Code 时面板内部诊断被误拦，以及设置页 SHM 上限提示**（#4647、#4638）：面板诊断请求头别名全面互通不再误拦；共享请求体上限调高超过 64 MiB 时，设置页明确提示 Claude CRAG 通道仍受 64 MiB 限制。
- **升级说明**：本版无新增数据库迁移，支持平滑升级与蓝绿无中断切换；配套载荷维持 CRAG `6.0.39`（内嵌 Claude Code `2.1.348`）与 CRAGGemini `0.6.49`（官方原版 AGY `1.6.0`），重启或升级时会自动将协议规格刷新至 `2.1.348`。

## 2.0.233 — 2026-12-19

- **CRAG 升级至 6.0.39（绑定 Claude Code 2.1.348 纯内存 SHM）并同步协议基线**（#4676）：默认载荷钉选 `payload-2026.12.19-crag-6.0.39`（零密钥轮换，内置规范修复门禁），并同步 `advisor_redacted_result` 能力至 `config/claude-code-spec.json`。
- **全版本/全家族 Claude Code 系统提示词防双重注入加固**（#4677）：修复 `# Memory` 代码围栏绕过、90% 词重叠改写 4-gram 漏判、VSCode / 1.x / 2.1.x / Cowork / Desktop (`local-agent`) 框架提示词泄漏，以及 `messages[1]` 外科手术式剥离 `# Environment`（完整保留 `# Language` / `# MCP Server Instructions` / `# Advisor Tool` / Skills），并移除 `opus-4-5` 默认 effort 误判。
- **修复 Claude Code 原生协议清洗 400 问题**（#4670）：修复空 system 轮次、点号 Claude 模型别名及 `between_tools` thinking 清洗引发的上游 400 错误。
- **补齐 VM 页面 Rust 业务流与 OpenAI/Google 会话占用及自动权重**（#4655）：补齐控制面 Rust VM 业务接口、会话占用统计与自动权重计算，前后端同步收敛。
- **修复 API Key 绑定环境/账号全链路与前端列表分包优化**（#4674、#4664）：修复 API Key 创建/编辑选择环境与账号及模型/路由解析问题，进一步精简 Gemini 与 VM 列表前端模块依赖与分包。
- **升级说明**：本次无新增数据库迁移，支持平滑升级与蓝绿无中断切换；CRAG 默认载荷升级至 `payload-2026.12.19-crag-6.0.39`（内嵌 Claude Code `2.1.348` 纯 SHM），升级控制面后可通过免冷重启 `restart_crag` 滚动更新 CRAG 槽位内核。

## 2.0.232 — 2026-12-19

- **修复风控重复请求对多步工具循环的误拦**（#4659）：重复请求检测改为对完整规范化会话状态（含工具调用/结果、`previous_response_id` 与附件）计算指纹，正常 Agent 多步工具循环和多轮对话不再被误拦，同时保留对真实高频刷请求与死循环重试的拦截并豁免主密钥与白名单密钥。
- **对齐 CRAGGemini 0.6.49 与原版 AGY 1.6.0，一键安装/升级自动联动升级 AGY**（#4646）：改为原版免补丁钉选官方 `agy 1.6.0` 并保留 `1.5.x` 回退项；一键安装、一键升级与宿主维护脚本会自动读取 CRAGGemini 载荷清单，宿主机旧版 `agy` 低于载荷要求时自动校验并原子升级。
- **CRAG 升级到 6.0.36，网关 Claude Code 协议上限提至 2.1.348**（#4653、#4658）：CRAG 6.0.36 引入纯内存 SHM 通道与 `count_tokens` 对齐（零密钥轮换，内嵌 Claude Code 仍为 `2.1.337`）；网关放行并兼容至 Claude Code `2.1.348` 协议能力。
- **VM 与 Google 列表大数据量前后端提速**（#4650、#4662）：新增账单与惩罚并发索引、重写计费分桶查询，并消除前端超 50 条槽位时的整页频繁重渲与冗余轮询。
- **Google 系统提示词支持按档遮罩并扣减计费用量**（#4654）：`zero` 与 `official_full` 档位可独立配置遮罩网关注入的系统提示词正文，并同步扣减响应、计费与用量日志中的对应 Token（默认关闭，改开关热生效）。
- **Codex 额度读数按账号/窗口/字段统一合并**（#4660、#4661）：补齐并发写入保护、锁内合并与错误脱敏，修复重启与多路径探测下的额度串写与旧值覆盖。
- **Codex 额度同毫秒排序、换号隔离与未来积分高水位持久化**（#4663）：重启与批写路径按字段保留同毫秒已提交的被动读数，换号写入时按账号校验并清除旧限制元数据，同时持久化恢复未来 credits 高水位。
- **Web 面板全站交互统一与加载瘦身**（#4640、#4641、#4642、#4644、#4656、#4657）：补齐槽位、设置、日志、总览及公共组件的按钮层级、危险操作二次确认与键盘可达性，模型厂商图标改为按需加载，并优化产物分包减少碎片请求。
- **升级说明**：本次新增 1 个并发建索引数据库迁移（`041_billing_split_and_penalty_indexes_notx.sql`），启动时自动平滑执行、无锁表风险；CRAG 默认载荷升级至 `payload-2026.12.19-crag-6.0.36`；CRAGGemini 已对齐 `payload-2026.12.19-gemini-0.6.49` 与原版 `agy 1.6.0`，升级 Gemini 载荷时可由新版脚本自动联动升级 `agy`。

## 2.0.231 — 2026-12-19

- **CRAG 升级到 6.0.35**（#4643）：清单能力与客户端工作目录对齐，补齐 `# Memory` 路径映射，配合上一版网关修复让跨系统 Claude Code 记忆目录彻底对得上客户端。Claude Code 仍钉选 `2.1.337`，密钥未轮换。
- **三级风控闭环与动态规则自动回填**（#4625）：完善前置硬规则、语义审查与封禁阶梯，上游策略拦截可快慢双通道自动提炼并热回填动态规则，风控控制台升级为三视图管理。
- **新增插件系统与 OpenAI 降级自动检测**（#4627）：控制面支持插件管理与定时巡检，内置 OpenAI 降级探测插件（默认关闭，开启后连续降级可自动切换健康代理、重置调度等级并刷新额度），VM 列表和详情页同步显示降级徽章。
- **总览、设置与 VM 页首屏提速减请求**（#4604、#4611、#4612）：设置页首屏 JS 体积大降约 44%，总览页修掉超级管理员反复 403 弹窗和高频轮询，VM 详情页去掉隐藏页签的 4 个冗余首屏请求并消除切时间窗闪烁。
- **面板操作规范与无障碍体验统一**（#4614、#4616）：模型、密钥、API 渠道、用户、系统设置、风控审计、内核、账号生命周期与登录页统一按钮层级、危险操作二次确认和键盘/读屏可达性。
- **重启槽位不再卡在「不可调度」**（#4629）：运行中的槽位重启后会自动恢复可调度，不再永久残留停机标记；重启前原本手动关闭调度的槽位会继续保持关闭。
- **Codex 额度排序、积分同步与并发刷新更稳**（#4635、#4639、#4649）：按真实采样时间比较新旧读数，重启恢复和并发刷新不再用旧样本盖掉新额度或旧积分，新配槽位也能及时写入调度器。
- **Rust 数据面严格执行 GPT 生图模型禁用策略**（#4632）：在面板禁用某个 GPT 生图模型后，不仅列表隐藏，所有生图/编辑接口和快照别名也会同步拦截，不再被绕过调用。
- **升级说明**：本次包含 2 个增量数据库迁移（插件表与动态风控规则表），升级时自动执行、兼容平滑升级；CRAG 已更新至 `payload-2026.12.19-crag-6.0.35`（按需滚动更新 CRAG 槽位内核）；CRAGGemini 维持 `0.6.48`（AGY `1.5.x`）。

## 2.0.230 — 2026-12-19

- **KVM 槽位能造出真正的 macOS 电脑**（#4630）：kin-computer 升级后，KVM + macOS 槽会拿到完整的 Mac 身份（机型、序列号、固件，以及 `sw_vers`、`sysctl`、`ioreg` 等命令的输出），不再悄悄退回 Linux。Docker 的 macOS 槽也可以选 Apple 芯片或 Intel，并支持自定义电脑规格和真机库。现有 Linux、Windows 槽的身份完全不变。
- **调度策略真正生效**（#4626）：平衡、填充、缓存优先三种策略不再被「剩余额度最多」抢先，新会话不会再挤到同一个账号上。Gemini 和新建的命名池默认「跟随全局」，改全局策略对它们也生效。
- **新增 Gemini Helium 模型**（#4628）：Gemini 账号可以用 `gemini-helium`（别名 `gemini-4-helium`），支持五档思考强度，自带计价。已有部署会自动补上这个模型，不覆盖自定义修改。
- **冷启动的 Claude 槽不再一直卡在「额度用尽」**（#4623）：上游拒绝 5H 却没给重置时间时，等待结束后槽位会自动回到调度，不用再手动刷新。
- **CRAG 槽的工作目录和记忆目录对得上客户端**（#4622）：网关能及时识别 CRAG 健康检查上报的新能力，不再因读到旧清单而丢掉调用方工作目录；跨系统的 Claude Code 槽会把槽内路径映射回客户端路径，不再把槽内路径漏给客户端。
- **Codex 槽诊断不会被别的内核蒙混过关**（#4624）：没有共享 socket 时也会校验内核确实属于本槽；诊断和推理用同一套规则找内核地址，配错的槽不会再被当成健康。
- **自定义电脑规格校验更严**（#4617）：模板没写最低 macOS 版本时，按机型的真实下限检查；字段名和值一样过敏感信息筛查；建槽中途取消或失败会干净回滚；规格库损坏时不能再被读取或清空。
- **号池、代理、集群、计费、统计、规格页操作统一**（#4615、#4618）：按钮层级一致，危险操作要二次确认，键盘和读屏都能操作，正在编辑的内容不会被刷新冲掉。
- **升级说明**：槽位载荷换成 `payload-2026.12.19-kin-computer-3`，只换了 kin-computer，镜像启动时会自动刷新 `bin/kin-computer`。已建好的槽保持原身份；想让已有的 KVM macOS 槽变成真 Mac，需要重建它的电脑。CRAG 仍为 `6.0.34`，CRAGGemini 仍为 `0.6.48`。无数据库迁移，无破坏性变更。

## 2.0.229 — 2026-12-19

- **Gemini accounts flagged for Google verification now show the verification link** (#4594): when Google returns 403 `VALIDATION_REQUIRED`, the verification or appeal link comes all the way through to the panel and the error response, so you no longer see only a generic error or a stale "available" status.
- **Bare refresh tokens from AGY unified login import correctly** (#4600, Fixes #4392): a refresh token with no account-type fields is no longer misidentified as a GCP account and rejected by AGY with "not logged in". The panel no longer insists the cause is always `invalid_grant`.
- **wrap Claude slots update 5H/7D quota automatically** (#4602, Fixes #4590): quota headers reported inside the stream are now read in, so the panel no longer shows "pending refresh" after a reset with the default config. Kernels already deployed need no upgrade.
- **Codex slot in-flight counts and status are accurate** (#4585, #4586, #4601): the account card's live in-flight count no longer reads 0. After re-importing credentials, refreshing, or a successful request, the old `oauth_revoked` red box clears. In shared mode, falling back to a healthy standalone kernel is no longer misreported as `codex_kernel_down`.
- **Stopped Codex slots no longer join scheduling** (#4466): this avoids repeated `account_unknown` failures and pointless failover. Wait times in the logs are split into queueing and scheduling, with no double counting.
- **Panel device-ban list and "safely passed" counts are accurate** (#4580): permanent bans no longer drop out of the list after 60 minutes. JEV pass decisions are recorded, so "safely passed" no longer stays at 0. Requests that were downgraded and let through are no longer counted as blocked.
- **Clearer 400 messages** (#4596, #4587): when the upstream returns 400 and the session is not blocked, the message no longer says "the session has been blocked", including with commercial notices enabled. Oversized request bodies return 413 `invalid_request_error`, and a client disconnecting mid-request returns 400 instead of being misreported as 413.
- **More reliable Responses WebSocket conversations** (#4587): frames over 16 MiB no longer silently drop the connection. Previous history is not concatenated twice. After a reconnect you can continue with `previous_response_id` and the first turn's context is not lost.
- **Codex short overloads retry on the same slot** (#4587): when the upstream returns `server_is_overloaded`, the gateway switches to a backup slot if one exists. On a single-slot or small pool it retries the same slot up to 2 times, and no longer triggers a 30-second ban. TTFT in scheduling stats counts only the first byte of the current hop.
- **Gateway memory no longer keeps growing** (#4584): `previous_response_id` long-conversation caches and pending observability buffers now have total and per-entry size caps. Frequent Codex quota write-backs no longer cause a topology refresh storm, and in the container the glibc allocator returns free memory regularly. In load tests, peak memory dropped from near OOM to about 300 MiB.
- **Custom computer specs and the shared computer database are more robust** (#4591, #4606, #4603): imports validate field completeness and reject keys, MACs and UUIDs. If slot creation or reset fails partway it rolls back cleanly, and a slot whose container is already destroyed is marked stopped and unschedulable instead of staying `running`. Pinned copies follow the slot through the trash and restore.
- **Codex quota readings are not overwritten by stale values** (#4598): a probe reading no longer overwrites a newer passive one, windows are classified correctly, readings recover after restart or promotion, and kernel error messages are redacted.
- **Panel experience and safety** (#4605, #4607, #4609, #4610, #4608): dangerous actions now all require a second confirmation and can't be submitted twice. Drafts are no longer lost and number inputs can be cleared and retyped. The subscription page no longer goes blank. The logs page loads its first screen faster. Static pages use 304 negotiation and serve precompressed files. Buttons and focus states have more consistent accessibility.
- **Other fixes** (#4595, #4597): CJK text and emoji in `/v1/completions` streaming output are no longer garbled. During tier bulk-apply, slots that fail to write are counted as skipped and no longer overwrite their linked accounts.
- **Gateway and test code split up** (#4583, #4588, #4589, #4581): oversized files were split into smaller modules by responsibility; behaviour is unchanged.
- **Upgrade notes**: CRAG stays on `payload-2026.12.18-crag-6.0.34` and CRAGGemini stays on `0.6.48`. No new database migrations and no breaking changes. Standard seamless upgrade.

## 2.0.228 — 2026-12-18

- **CRAG 升级到 6.0.34**（#4571）：macOS 槽位里常驻的 Claude Code 和遥测会按 macOS 呈现，不再露出 Linux 痕迹；不会再导出镜像里没有的语言环境。Claude Code 仍为 2.1.337，密钥未轮换。
- **中途取消的请求按已收到的用量计费**（#4558、#4559）：CRAG、CRAGGemini 请求在首包前或非流式中途被取消，以及 Codex 请求被中断时，已从上游拿到的真实用量会照常记账，不再记成 0；Codex 中断时会先通知上游停下，再给客户端发带用量的结束帧。
- **槽位可以用共享的自定义电脑规格建机**（#4563）：所有登录成员都能在「规格」页维护同一份自定义规格和真机数据库，建槽时可选只用内置画像、只用共享库或共享库优先；导入时会拦下疑似密钥。
- **Claude 同会话长回合时更快借到备用槽**（#4568）：主槽在跑长回合时，同会话的短请求最多先等 3 秒就去借空闲的备用槽，不再每次都等满 15 秒。
- **Codex 槽位额度读数能实时进调度器**（#4578）：手动刷新、探测和后台监控拿到的 Codex 额度，现在会直接推给调度器，重启后也会从记录里恢复，不再一直显示 0/0。
- **Codex 请求的设备和安装标识补齐**（#4572）：调度和用量日志能看到调用方的设备与安装 ID，每次尝试都能和上游请求号对上；直连发出前先套用槽位登记的身份，不再发出按槽名临时生成的 ID。
- **Fable 周额度开关能真正打开**（#4536）：2.0.226 加的 `fable_7d_gate` 之前没传到调度器，开了也不生效，现在修好了。
- **Codex 额度读数更及时**（#4544）：WebSocket 回合会读取流里每回合上报的真实额度，不再反复写入握手时的旧值。
- **Codex 流中途断开不再把节点打进 5xx 冷却**（#4555）：已经开始输出后断流或超时，会允许下一次请求立刻重试，不用干等 30 秒。
- **不存在的 Codex 模型不再逐个试遍所有账号**（#4543）：连续两个不同账号都说「不支持这个模型」时直接把原始 400 还给客户端，不再把整段提示词发给每个节点、也不会顺带冷却所有健康节点。
- **Gemini 凭证受限更稳**（#4553）：一般的 403 只做 2 到 10 分钟递增的临时冷却，到期自动恢复；明确的授权、许可失效仍需换证或人工恢复。宿主准入不再被清理、用量探测的全局锁卡住，Gemini 配额组缺少重试时间时也会按阶梯退避。
- **调度更准**（#4532、#4542、#4533）：一次 5xx 引起的短暂封禁在换号时不再解绑这台节点上的所有会话；没实测到首字时间的成功请求不再拿整段请求耗时冒充首字时间；非 UTC 时区的每日额度和活跃时段按正确时区计算，不再每 2 秒刷一次时区缺失告警。
- **槽位不再出现 `setlocale` 告警**（#4561）：只有 `crag-debian13` 镜像保留 `en_US.UTF-8`，其他镜像统一用 `C.UTF-8`，bash 不再刷「cannot change locale」。
- **网关和调度器代码拆分**（#4534、#4539、#4540、#4545、#4546、#4547、#4549、#4551、#4552、#4556、#4557、#4562、#4564、#4565、#4566、#4567、#4569、#4574、#4577）：把多个超大源文件按职责拆成小模块，行为不变。
- **升级说明**：CRAG 载荷升级到 `payload-2026.12.18-crag-6.0.34`，按常规流程同步宿主载荷即可，crag-auth 无需更新。CRAGGemini 仍为 `0.6.48`。无新增数据库迁移，无破坏性变更。

## 2.0.227 — 2026-12-18

- **新建 Claude 槽位默认模拟 macOS 电脑**（#4528）：面板「模拟计算机系统」新增默认值（macOS / Linux / Windows / 自动均衡），创建槽位时也可单独指定；macOS 槽位会带上对应的系统目录、用户目录和机型画像。只影响新建槽位，老槽位不变。
- **Claude Code 槽位环境更像真实电脑**（#4500，配套 CRAG 6.0.33）：槽位不再写入会暴露网关的 Claude Code 环境变量；`# Environment` 按槽位自己的时区、语言和工作目录生成，不再和调用方的系统信息打架；Docker、KVM 槽位的时区与语言各处保持一致，远端和老式 KVM 槽位补齐硬件画像，同一集群的槽位 CPU 型号不再千篇一律。
- **计费更准，历史金额不再丢**（#4497）：内置的 Gemini 4 系列价格与 Node 侧对齐，不再误套阶梯价；客户端中途断开或上游流被截断时，按已收到的真实用量计费；写库失败的日志会重新排队；面板历史统计、账号累计消费不再被裁剪或低值记录遮住；编辑或轮换 API Key 不会覆盖正在累加的用量。
- **Codex 远程压缩不再中断当轮对话**（#4521、#4527）：网关会保留上游返回的压缩摘要，不再返回空结果；压缩后客户端在同一连接上发送的新历史会被正确接上，不会把压缩指令和摘要重复提交。
- **Codex 插话后能在原连接继续**（#4525）：中断正在生成的请求后，客户端会立即收到结束帧，不用再干等 30 多秒。
- **Codex 响应和用量日志带上实际服务档位**（#4523）：终帧和日志里会显示上游实际回显的档位，请求档位和计费逻辑不变。日志页的 OpenAI `fast` 档位也会显示 Fast 标记（#4530）。
- **长期不支持某模型的 Codex 账号逐步拉长冷却**（#4531）：同一账号反复报「不支持该模型」时，冷却时间按 15 秒、30 秒、1 分钟、2 分钟、5 分钟递增，不再每 15 秒重试一次；一次成功即复位。
- **Node 面板模式下 `install.sh upgrade` 不再中途退出**（#4535，Fixes #4513）：升级会等面板真正就绪再刷新槽位，后续的 Gemini 宿主、CRAG 默认版本等步骤能正常跑完。
- **网关代码拆分**（#4518、#4519）：两个超大源文件按职责拆成小模块，行为不变，便于后续维护。
- **升级说明**：CRAG 仍为 `payload-2026.12.18-crag-6.0.33`，载荷钉选与 `2.0.226` 相同。CRAGGemini `0.6.48`（修复 ACP 会话失去绑定后状态未重置）已发布到 R2，宿主下次按最新版拉取时自动更新。无新增数据库迁移，无破坏性变更。

## 2.0.226 — 2026-12-18

- **CRAG 升级到 6.0.33**（#4510）：带上 CRAG 侧的 Claude Code 环境隔离加固（宿主机残留的禁用环境变量和凭据不再泄进槽位、`# Memory` 不会被误删、KVM 探测不再暴露云厂商或容器痕迹），新增「不缓存」请求契约，本地合成的 429 会标明来源并带上冷却时长，请求体上限与共享内存通道一致。Claude Code 仍为 2.1.337，密钥未轮换。
- **Claude 账号额度不点「主动查询」也会实时更新**（#4508，Fixes #4016）：Rust 数据面每次响应带回的 5 小时、7 天和 Fable 周额度会同步到调度、写入数据库并推送到面板，重启或蓝绿切换后从数据库恢复，不再归零。
- **第三方请求没带缓存标记时不再被强加 1 小时缓存**（#4507，Fixes #4129）：配合 CRAG 6.0.33，上游请求里不会多出调用方没要求的缓存断点；旧版 CRAG 槽位行为不变。
- **原生 Claude Code 响应回显调用方自己的身份字段**（#4514）：CRAG 和 cli-node 槽位返回的会话、设备、账号字段按本次请求还原，不会把槽内身份透给调用方。
- **Jev 风险审核支持 TypeSafe 262K 长上下文**（#4467）：「风险审核 → 决策模型」新增默认关闭的长上下文选项，可选 `jev-1.16.0` / `jev-latest`；明确判为超长时直接以 `policy_review_incomplete` 结束本次请求，不放行、不重试、不处罚设备。
- **正常的 Claude Code 请求不再被风控误拦成 403**（#4505）：风控关闭审核模式时也能区分 CLAUDE.md、Git 状态等系统提示和真正的用户请求，新版 Claude Code 带 id 的系统提示能正确识别，面板里对出厂蒸馏规则的关闭和覆盖设置也能生效了。
- **Google 账号需要验证时面板能显示验证链接**（#4509）：Google 返回的真实验证链接不会再被当成不安全链接丢掉，必要时会从 agy 日志里补取。
- **Codex 共享账号可设总并发上限**（#4506）：多个 Codex 槽位用同一个 ChatGPT 账号时，可以用 `codex.quota.account_max_concurrency` 限制这个账号的总并发，避免叠加后触发上游限流。默认关闭。
- **Fable 周额度可单独停派**（#4492）：新开关 `fable_7d_gate` 在 Fable 专属周窗口用满时只停派 Fable 请求，其他模型和共享的 5 小时 / 7 天额度照常调度。默认关闭。
- **Fable 等指明范围的 429 不再拖垮整台节点**（#4488）：Fable 周窗口或 Gemini 额度组返回 429 时只冷却对应模型，同一槽位上的 Opus 等其他模型不再跟着被降级。
- **单节点池不会被 429/529 无限消耗**（#4501）：池里只剩最后一台可用节点时，连续 3 次软降级后会给它一次最多 15 秒的短冷却，请求在恢复等待中排队，不会报 `pool_exhausted`。
- **短时封禁不再打散粘性会话**（#4495）：一次 5xx 引起的 30 秒临时封禁不再解除这台节点上的所有会话绑定，提示词缓存得以保留；成功请求开始上报首字耗时，慢节点的粘性逃逸能正常触发。
- **Codex 账号不支持某模型时自动换号**（#4504）：席位被收回或降为免费版后，上游报「该模型不支持 ChatGPT 账号」的 400 会换到其他节点重试，并只冷却这个账号上的该模型，不再一直派到同一个号。
- **Codex 额度复查通过后立即恢复派单**（#4503）：冷却复查确认额度已重置时，把新的额度读数同步给调度器，没有流量的槽位也能马上重新接单，不再卡在旧的 100% 读数上。
- **Codex 上下文压缩不再阻塞主对话**（#4494）：后台压缩请求不再在同一会话里排队，主请求不用等压缩跑完（实测此前会多等 30 多秒）才出首字。
- **Auto Mode 安全分类请求不再排在用户请求前面**（#4484）：Claude Code Auto Mode 每轮的安全分类请求按旁路请求处理，不再占用同一会话的排队顺序。
- **面板「工具参数流式下发」开关对 Claude 生效**（#4499）：Rust 网关的 CRAG / SHM 路径改读面板配置，开启后大参数工具调用能边生成边下发。
- **自定义 Gemini 分组池能用上独立 Google AI Plan 账号**（#4491）：默认池为自定义 Gemini 分组的 Key 不再一直报 `pool_exhausted`。
- **crag-debian13 Docker 槽位能找到 Claude Code**（#4502）：纯 Rust 控制面创建这类槽位时会同步并只读挂载共享 store，面板终端执行 `claude` 不再报「原生 Claude Code 未安装」；共享 store 没挂进控制面容器时明确报错，不再静默挂空目录。
- **面板 Jev 用量页不再白屏**（#4487）：接口补回已配置 Key 的汇总，页面能正常打开。
- **缓存探测等本地 200 不再被标成失败**（#4493）：日志详情和「仅看失败」过滤不再把健康缓存、预热拦截等本地短路响应误报为流内失败，历史日志同样适用。
- **调度诊断更易读**（#4498）：节点在等待冷却或额度窗口时，诊断信息会写明在等什么，不会再显示成长达几十小时的 5xx 封禁。
- **升级说明**：没有机器指纹的槽位，升级后内部设备 ID 会从按账号生成改为按槽位生成，因此可能变化（#4514）。CRAG 载荷升级到 `payload-2026.12.18-crag-6.0.33`，按常规流程同步宿主载荷即可，crag-auth 无需更新。CRAGGemini `0.6.47` 已发布到 R2，宿主下次按最新版拉取时自动更新，宿主脚本无变化。无新增数据库迁移，无破坏性变更。

## 2.0.225 — 2026-12-17

- **Gemini 宿主准入超时不再直接返回 503，改为换号**（#4486，补 #4425）：`2.0.219` 起，网关在每次 Gemini 请求前都会向宿主确认准入。以前除宿主明确拒绝外，5 秒超时、维护排空、宿主忙碌、连接失败也都记成 `gemini_environment_conflict`，请求直接返回 `503 Gemini turn unavailable`，不换号。现在只有宿主明确拒绝才记 conflict。维护排空进入已有的维护等待重放窗口，宿主忙碌保留 `gemini_operation_busy`，超时或宿主无应答记新 code `gemini_admission_unavailable` 并换到其他账号，原账号不计健康惩罚。准入预算仍为 5 秒，不新增重试。
- **升级说明（必读）**：网关 `≥ 2.0.219` 需要宿主 `gemini-host.py` 提供 `/infer-admit` 接口。宿主仍是旧版时，网关会走 `/get` + `/license-release-candidate` 兼容路径：要两次等待宿主全局锁，license 缓存过期时还要同步检查，容易超过 5 秒。本版只让这类超时改为换号，不会缩短耗时。请随网关一起把宿主 `scripts/gemini-host.py` 同步到同版本；宿主带本地补丁时先合并补丁再替换。无新增数据库迁移，载荷钉选与 `2.0.224` 相同。

## 2.0.224 — 2026-12-17

- **出厂密码自动恢复只改管理员账号，不会覆盖新设的密码**（#4476，补 #4459）：启动时把旧出厂密码换成 `.env` 新值的那一步，改成在同一条 SQL 里核对 `role = 'admin'` 和读到的旧 hash。`VM2API_ADMIN_USER` 指向同名普通账号时不再改它的密码；读取与写入之间若有人设了自定义密码，也不会被覆盖。
- **恢复步骤修正**：手动 Docker Compose 部署改完 `.env` 后，必须用 `docker compose up -d vm2api` 重建容器，`docker compose restart` 不会重新读取 `env_file`。`docs/DEPLOY.md` 已同步更新。
- **自定义用户名的 Docker 槽位能正常启动**（#4480，Refs #4477）：Rust 控制面启动前会先写好 `runtime-etc/{passwd,group}`。以前这两个文件从没写过，Docker 把挂载源建成了目录，runc 拒绝挂载，槽位停在 `runtime_start_failed`。已经残留的目录会被替换成普通文件。
- **上游过载与账号 429 分开显示**（#4478）：529 / no capacity 503 引起的冷却显示「上游过载」，不再显示「429 限流」；槽位卡片的主徽标也一并修正，不会被误判成「额度限制」。调度与 sticky 迁移行为不变。
- **面板 JSON 导入保留 AGY 统一登录标记**（#4475，Refs #4392）：导入链路会把显式的 `unified` 布尔值传到宿主，consumer 账号被 cloud client 刷新后不会再变成 `gcp`。
- **「排队 N」按节点统计**（#4479）：面板每台 VM 的排队数改为粘在这台机器上、等它释放会话占位的请求数，不再把整个池子的排队数投影到每个成员上（十台空闲机器同时显示「排队 10」）。旧版调度器不提供该字段时，仍回退到池级数值。
- **升级说明**：无新增数据库迁移，载荷钉选与 `2.0.223` 相同。

## 2.0.223 — 2026-12-17

- **不再使用公开的默认管理员密码 `123456`**（#4459，Refs #4436）：新装时，一键脚本和容器入口发现密码为空，会生成随机密码写入 0600 的 `.env`，不在终端或日志里打印。存量账号无论在数据库里还是在 `.env` 里使用 `123456`，登录都会被拒绝，回包和普通密码错误一样。
- **AGY 统一登录账号模块补齐**（#4470，Refs #4392）：账号模块现在同时认 `antigravity-oauth-token-unified`，只有新文件名的 profile 也能正常续期、查额度、拉模型。续期结果写回读到的那个文件，不会多出一份过期 token。
- **Responses 视频回调不再丢失**（#4472，Fixes #4471）：上游返回的 `video_metadata_call`、`video_read_call` 及对应结果，在流式、聚合与 WebSocket 输出中都会保留，客户端能拿到 `call_id`。未完成的调用不会被当作可回放的历史；切换账号时这些视频状态与其他凭据相关的历史一起清掉。
- **升级说明（必读）**：
  - **一键升级**（`install.sh upgrade`）：如果 `.env` 里还是 `VM2API_ADMIN_PASSWORD=123456`，会自动换成随机密码，面板启动时同步到管理员账号。升级后用 `grep '^VM2API_ADMIN_PASSWORD=' .env` 取回新密码。
  - **手动 Docker Compose**：升级前先在宿主机 `.env` 里把 `VM2API_ADMIN_PASSWORD` 改成自己的密码（例如 `openssl rand -hex 16` 生成），再重启；启动时会自动把仍是旧密码的管理员账号同步到新值。如果 `.env` 里的密码为空，容器会拒绝启动并提示。
  - 已经自定义过密码的部署不受影响。无新增数据库迁移，载荷钉选与 `2.0.222` 相同。

## 2.0.222 — 2026-12-17

- **官方额度查到满时调度器能可靠停止派单**（#4464，补 #4446）：官方 `/usage` 查询的读数不再记成被动流量样本。以前这条 100% 读数会回写到 `unified.headers`，看起来比查询本身还新，结果之后每次查询都被它压住，号一直停到窗口自然重置。推送前会先确认目标槽位在调度快照中；没有绑定 `account_uuid` 的槽位按自身 ID 推送。主动采集路径同样会推送。
- **流式返回的上游过载按过载处理**（#4465）：首个数据帧前就在流内报出的过载（如 Codex 的 `server_is_overloaded`），与 HTTP 5xx 过载一样判为 `Overloaded529`，不再当作普通 5xx 临时封号 30 秒并走节点冷却阶梯。4xx 和内核队列满的判定不变。
- **共享 Codex 内核的生图、搜索、文件、实时通话按槽位寻址**（#4460）：这些接口改用槽位 `vm_id` 定位共享内核中的账号，与注册时一致，不再因为用了 ChatGPT 账号 UUID 而返回 404 或 502。
- **主动查询没有确认窗口更新时不再提示成功**（#4463）：后端没有确认任何额度窗口时，页面提示「查询完成，未确认有额度窗口更新」，不再显示「已更新官方额度」。
- **CI 稳定性**（#4461）：放宽 agent session 空闲超时用例的时间窗，修复高负载下的偶发失败。只改测试，生产代码不变。
- **升级说明**：无新增数据库迁移，载荷钉选与 `2.0.221` 相同。

## 2.0.221 — 2026-12-17

- **CRAG 首次输出超时不再变成 502 并冷却槽位**（#4454，Refs #4349）：原生 Anthropic SSE 的 `timeout_error` 改为解码成可重试的 504，所有 Anthropic SSE 通道（包括 API 直连）都会生效。对于 CRAG 精确的 `request timed out: first_output`，调度器改按首字节超时处理，不再计入槽位健康惩罚，也就不会触发 `server_5xx` 冷却，进而导致号池耗尽。客户端收到的错误原文不变，超时预算和重试策略也不变。
- **工具调用后不再多出一行孤立文字**（#4453，Refs #4434）：开启路径或占位符还原时，文本末尾暂存的字符会在切换到下一个内容块（工具调用、思考、引用等）之前输出，不再延迟到响应结束，被排到 `tool_use` 之后。流式与非流式响应都已修复。
- **AGY 统一登录可以正常提交，账号类型保持不变**（#4455，Refs #4392）：终端登录同时识别 `antigravity-oauth-token-unified`，授权完成后可以正常提交，凭据不再随临时目录一起丢失。刷新令牌时写回原文件名，并保留已记录的 `auth_method`，consumer 账号不会因为被 cloud client 刷新而变成 `gcp`，也就不会再出现 AGY 提示未登录的问题。
- **删除已保存的 API 渠道后刷新不再重新出现**（#4456）：已保存的渠道删除前需要二次确认，确认后立即提交删除；未保存的草稿只在本地移除。
- **升级说明**：无新增数据库迁移，载荷钉选与 `2.0.220` 相同。

## 2.0.220 — 2026-12-17

- **GPT 登录和文件导入后自动查询额度**（#4447）：OAuth 换票或账号文件导入成功后立即查询一次额度，列表、详情和仪表盘同步更新，有效的 0% 也算已探测。查询超时或无结果时保留登录成功状态并提示稍后重试；GPT 未探测卡片可单独点「刷新额度」。
- **代理探测缺少出口 IP 时不再提示成功**（#4448）：探测只返回连通性和延迟时不再以成功样式显示「出口 未知」；同一代理的历史读数明确标注「上次记录」，并引导到代理管理测地理。
- **导入槽位包时不再把空代理名写成 `"null"`**（#4445）：未命名代理导入后保持未命名，复用已有代理时保留原名称。
- **官方额度查询为满时调度器停止派单**（#4446）：wrap 内核路径不回传限流响应头，此前面板官方查询已显示 5h/7d 额度耗尽，调度器仍继续向该账号派发新请求。现在官方查询结果落库后，按账号绑定的槽位推送给调度器，额度满的号会被暂停到重置时间；之后查询恢复正常或窗口重置后立即恢复派单，较新的真实流量读数优先。
- **升级说明**：无新增数据库迁移，载荷钉选与 `2.0.219` 相同。

## 2.0.219 — 2026-12-17

- **修复 Auto 模式回退客户端内置安全检查**（#4437，Fixes #4423）：路径虚拟化、Git SHA 映射或脱敏还原让响应退出原生透传后，flat-IR 重编码链路会丢弃 `safeguard_results`。现在流式 `message_delta` 与非流式响应都无损透传，`tool_use_ids` 和 `status.tool_uses` 还原为客户端 ID，带 `stop_sequences` / `max_tokens` 的 CRAG 请求同样保留。Auto 模式不再每次 `tool_use` 后额外发起审查请求。
- **CRAG 提示词时区与语言取当前 VM 配置，载荷升级至 `6.0.32`**（#4429、#4432、#4439）：工作目录只取自调用方，缺失的系统环境字段由槽位补齐；普通请求与 `count_tokens` 优先使用 VM 配置的时区和语言。默认钉选 `payload-2026.12.17-crag-6.0.32`。
- **面板提速与用量窗口对齐**（#4435 等）：health 桶查询改为两段聚合，并按 UTC 解析分钟桶；live 凭据探测并发由 10 提升到 32，`/vms` 与 `billingStats` 回到 1 秒以内。Rust 面板与 WebUI 的 5H、7D 用量及重置窗口按凭证与采样时间合并，各视图读数一致。
- **修复建槽时出口误判已绑满**（#4442）：建槽选出口时改读出口池全局 `bind_limit`，不再固定按 5 判断，绑定 6 个以上槽位的出口不再返回 `409 proxy_unavailable`。
- **调度与容量**（#4380、#4440、#4415、#4416、#4430）：满载原因分项上报；内核进程槽满时限制新会话；读取 cgroup v1 统计，容量调节器不再静默跳过；wrap 内核本地容量 503 归为 KernelBusy；`expected_slots` 改读真实 routing 文件。
- **缓存、协议与风控**（#4424、#4426、#4438）：1h 缓存前缀的 verified read 跟随缓存自身生命周期，停顿超过 5 分钟不再误判为冷请求而切号；容错 kin-codex-kernel 缺少 `data:` 前缀的多行 JSON 帧，模型错误不再变成 502；Node 回退路径的相似拒答只拦截并计数，不再累计设备违规。
- **Gemini 登录与面板升级**（#4425、#4441、#4422）：收紧 AGY 登录四步准入，断连与失败可重试，Onboarding 确认绑定到本次运行；一键升级后 CRAG 遥测策略确认失败只给警告，不再误报更新失败。
- **升级说明**：无新增数据库迁移。CRAG 载荷随升级对齐至 `6.0.32`，其余载荷钉选与 `2.0.218` 相同。

## 2.0.218 — 2026-12-17

- **修复 Codex 共享内核 409 身份不一致**（hotfix）：自 `2.0.216` 起，网关会为缺少 `fingerprint_machine_id` 的 Codex 槽位按槽位 ID 推算 `installation_id`，与共享内核登记的 `device_id` 不一致，请求被拒并返回 `409 request installation_id differs from the registered account`。现在已登记的槽位 `device_id` 优先，网关推算值不再覆盖它。
- **升级说明**：仅更换 `kin-gateway`，无数据库迁移，载荷钉选与 `2.0.217` 相同。

## 2.0.217 — 2026-12-17

- **对齐 Codex CLI `0.177.4` 的 Responses Lite**（#4409）：保留原生指令顺序、工具增量和预热请求，避免请求头与请求体不一致。Codex 共享内核随仓库钉选升级至 `0.5.20`。
- **修复 Responses 续轮和 WebSocket 取消**（#4414）：引用已完成响应时保留历史消息与工具配置，避免误用上一轮顶层指令。客户端断开后停止上游回放，并加强换槽时的身份与会话隔离。
- **修正 Gemini 和 Token 计数边界**（#4414）：区分额度耗尽与上下文超限，保留工具错误中的结构化信息，本地估算不把媒体和内部元数据算作可见输出。
- **修复 CRAG 普通请求的调用方环境透传**（#4421）：保留调用方提供的工作目录、平台和 Shell 等环境字段，缺失字段保持空缺，避免原生 CC 采样到 VM 环境与记忆路径。CRAG 载荷升级至 `6.0.30`，钉选 `payload-2026.12.17-crag-6.0.30`。
- **升级说明**：无新增数据库迁移，默认仍使用纯 Rust 控制面和全平台 Rust 数据面。其余载荷沿用仓库钉选。

## 2.0.216 — 2026-12-17

本版全面升级 **Codex 原生能力与纯 Rust 控制面生命周期闭环**，修复 **故障切号会话稳定性与 Anthropic 外发句柄清洗**，新增 **纯 Rust Gemini 登录终端与三段式 Onboarding 门禁闭环**，并默认升级 CRAG 至 `6.0.29`（零密钥轮换）：

- **升级 Codex 原生能力、WS 生命周期池与 `/v1/responses` 协议契约**（#4400、#4401、#4405）：升级 Codex 原生能力、WebSocket 生命周期连接池、遥测与 HTTP 自动回退（#4400）；修复 OpenAI/Codex 协议与工具 400、补齐 `CodexKernelOptions` 与 `codex.model_mappings` 映射接线及单工具降级重试（#4401）；补齐 WS `/v1/responses` 协议契约与 `image-model-bridge` 远程图像物化（#4405）。
- **纯 Rust 控制面补齐 Codex 共享内核单写者、远程节点、调度与目录对齐**（#4397、#4399、#4402、#4403、#4406、#4407）：补齐 Codex 槽位身份回退/导出与瞬态 `ETXTBSY` 启动重试（#4397）；收口共享内核刷新与包导入单写者语义，修复出口换绑身份同步、建槽地理/IP 继承、`computer_profile` 返回与换核即时回收（#4399）；对齐纯 Rust 凭证导入与刷新吊销摘池逻辑（#4402）；补齐纯 Rust 调度器 `credits` 豁免、PG 运行态回写、`usage_limit` 分类与 per-slot 401 重放（#4403）；补齐远程节点/Docker Codex 槽位生命周期、`revive`/清理、迁移停核与管理接口适配（#4406）；对齐 OpenAI `test-models`、`health_probe` 巡检、`daily_session_limit` 接缝与模型目录 `-fast` 暴露（#4407）。
- **修复故障切号 `outbound_epoch` 稳定化与 Anthropic 外发跨槽清洗**（#4398、#4408）：提取 Responses `thread` 会话粘性键并在 Anthropic 出站侧清洗外来 `thread`/`client_metadata` 等跨协议句柄（#4398）；根治 409 漂移切号后 `outbound_epoch` 归零引发的二次轮换 Session UUID，按 `outbound_epoch` 隔离 `previous_message_id` 并对齐 CC `2.1.337` 顶层字段线序（#4408）。
- **修复纯 Rust Gemini `agy` 登录终端与三段式 Onboarding 严格门禁闭环**（#4411）：修复纯 Rust 面板 `agy` 登录终端交互，引入持久化四步登录后 Onboarding 状态机，前端面板支持分步进度展示、重试控制与未完成门禁状态隔离。
- **默认升级 CRAG 至 `6.0.29`**（#4410）：默认钉选 `payload-2026.12.17-crag-6.0.29`（对齐 `dofastted/crag#111`，零密钥轮换），提供伴生 PTY 遥测独立配置/OAuth 隔离、DSR 转义边界修复、冷启动遥测回执 12 秒门控与空闲脏内存自动轮转守卫。
- **配套版本与升级说明**：无新增数据库迁移，支持直接平滑升级；默认纯 Rust 控制面 + 默认全平台 Rust 数据面；配套 CRAG `6.0.29`（`payload-2026.12.17-crag-6.0.29`，零密钥轮换）、CRAGGemini `0.6.46`（`payload-2026.12.17-gemini-0.6.46`，零密钥轮换）、Claude Code `2.1.337`、AGY `1.5.20`–`1.5.31`（默认 `1.5.27`）、Codex 共享内核 `0.5.9`。宿主机 CRAG 载荷随升级自动对齐至 `6.0.29`。

## 2.0.215 — 2026-12-17

本版聚焦 **Codex / OpenAI 专项修复** 与 **Gemini 并发及面板稳定性修复**，同步默认升级 CRAG 至 `6.0.28` 并上线 CRAGGemini `0.6.46`：纯 Rust 控制面全面打通 Codex/GPT 槽位全生命周期并补齐共享与独立内核 `client_environment` 透传，集中解决 Codex 凭据诊断误报、SOCKS5 代理 502、流式首字前过载未切号、Responses 续传丢工具、虚拟池排队超时及 `gpt-image-2` 目录缺失等高频问题；同时修复纯 Rust 面板 Gemini 在途并发锁死为 `1` 与调度并发容错，并完整对齐 Claude Code `2.1.337` 协议。

- **纯 Rust 控制面全面打通 Codex/GPT 槽位生命周期与内核环境透传**（#4387、#4391）：纯 Rust 控制面完整支持 Codex/GPT 槽位创建、启停、导出、删除与共享内核协议，并补齐共享与独立内核的 `client_environment` 透传，彻底补齐零 Node 模式下 Codex 运维与运行环境一致性。
- **修复 Codex 凭据诊断、SOCKS5 代理 502 与流式首字前过载未切号**（#4384、#4382、#4374）：修复 Codex 凭据诊断与测试聊天误报 `no_credential`（#4384）；将 `socks5://` 代理自动规范化为 `socks5h://` 避免远端 DNS 失败导致全量 502，同时保留异常绑定便于排障（#4382）；修复 Codex 流式输出首字前遭遇过载时未自动切号的问题（#4374）。
- **修复 Responses 工具续传丢失、虚拟 Codex 池排队超时与 `gpt-image-2` 目录缺失**（#4383、#4389、#4385）：保留 Responses 续传中的历史工具结果与本轮 `additional_tools` 工具定义（#4383）；虚拟 Codex 池排队超时对齐重试预算，消除无效长等（#4389）；补齐 `gpt-image-2` 系列图像工具模型目录，并确保目录同步写库失败时不提前发布旧缓存（#4385）。
- **修复纯 Rust 面板 Gemini 并发锁死与调度并发容错**（#4379、#4372）：修复纯 Rust 面板中 Gemini 在途并发锁定显示为 `1`、实时席位流与配额状态缺失的问题（#4379）；对齐调度器 Session 占位、并发容错、冷却与动态遥测口径（#4372），配套下载源最新 CRAGGemini `0.6.46` 载荷。
- **默认升级 CRAG 至 `6.0.28` 并对齐 Claude Code `2.1.337` 协议**（#4390、#4377、#4378、#4386、#4368）：默认钉选最新 CRAG `6.0.28`（密钥零轮换），网关侧全面对齐 CC `2.1.337` 出站线协议、上下文压缩、辅助会话、内置工具及跨系统工作目录透传，并清理归档历史协议转换代码。
- **过滤 Anthropic 空思考块、默认本地 Token 估算与部署路径修复**（#4381、#4364、#4373、#4376）：过滤 Anthropic 正文后尾随的空 `thinking` 签名块并保留工具签名（#4381）；`count_tokens` 默认纯本地算法估算并关闭请求上游（#4364）；修复自定义用户名 Docker 容器及集群节点 `crag-debian13` KVM 的 CLI 路径解析（#4373、#4376）。
- **配套版本与升级说明**：无新增数据库迁移，支持直接平滑升级；默认纯 Rust 控制面 + 默认全平台 Rust 数据面；配套 CRAG `6.0.28`（`payload-2026.12.17-crag-6.0.28`，零密钥轮换）、CRAGGemini `0.6.46`（`payload-2026.12.17-gemini-0.6.46`，零密钥轮换）、Claude Code `2.1.337`、AGY `1.5.20`–`1.5.31`（默认 `1.5.27`）、Codex 共享内核 `0.5.9`。宿主机 CRAG 载荷随升级自动对齐至 `6.0.28`，建议同步更新宿主机 CRAGGemini `0.6.46` 载荷以获得完整 Gemini 并发体验。

## 2.0.214 — 2026-12-16

Rust 数据面统一协议转换引擎实现 2.6 倍以上吞吐提速，默认同步升级 CRAG 至 `6.0.27` 并上线 CRAGGemini `0.6.45`（支持 AGY 原生音视频输入），新增单凭证全生命周期总消耗展示，同时集中修复纯 Rust 控制面缓存实时失效、自定义镜像 KVM 槽位启动、集成 API Key 越权防护、Claude 长会话缓存续聊误拦与 Gemini 完整包代理导入导出等关键问题。

- **统一 Rust 协议转换引擎提速 2.6 倍+**（#4346）：收口数据面协议转换热路径并减少重复解析，大幅提升高并发吞吐、降低尾延迟，同时统一跨协议参数治理边界。
- **默认升级 CRAG 至 `6.0.27` 并上线 CRAGGemini `0.6.45`**（#4365）：默认钉选 CRAG `6.0.27`（修复环境型号句带点版本号截断与 `count_tokens` 携带不兼容特性标记被拒的问题），同步在下载源发布 CRAGGemini `0.6.45`（新增 AGY 原生音视频输入与入站 `data:` URL 安全切片防护），全程密钥零轮换。
- **新增单凭证全生命周期总消耗展示**（#4358）：面板热力矩阵与单凭证概览直观展示账号全生命周期累计消耗（取代原 7 天消耗位置，保留 7 天额度条与成败率），统一纯 Rust 与兼容控制面口径。
- **补齐自定义镜像 KVM 槽位内核启动与节点许可下发**（#4361）：纯 Rust 控制面完整支持本机与集群节点的自定义镜像 KVM 槽位启动、CRAG 许可下发与重启过渡。
- **修复纯 Rust 控制面修改配置与禁用 Key 缓存延迟生效**（#4359）：打通控制面写库与网关数据面缓存的即时失效链路，禁用或删除 API Key、修改用户/分组/系统设置后下一次请求立即生效。
- **加固集成 API Key 权限范围与请求体安全边界**（#4360）：阻止低权限 Key 通过更新接口越权扩大访问范围或清空绑定，统一拒绝非对象格式请求体，并补齐 IPv6 归一化与有效期上下界校验。
- **修复 Claude 已命中缓存的长会话续聊被临界额度保护误拦**（#4348）：结合上游实际返回的缓存读取量精确扣减估算，原账号长会话续聊不再误报超限，同时严格保留首轮与换号额度保护。
- **修复 Gemini 完整环境包代理导入失败与导出丢标签**（#4342）：补齐纯 Rust 控制面 Gemini 代理池接线与完整包委托链路，导入带内联代理的环境包不再报错，导出完整保留代理标签，失败时自动回滚。
- **修复 Responses 视频引用丢失与面板交互细节**（#4356、#4339、#4352、#4353）：保留 Responses 用户消息中的视频引用与工具结果，修复「重试与切号」弹窗底部账号设置被遮挡的问题并统一单请求账号总数上限（最多 16 个），同步修正官方模板前端兼容性测试路径。
- **配套版本与升级说明**：无新增数据库迁移，支持直接平滑升级；默认纯 Rust 面板 + 全平台 Rust 业务流；配套 CRAG `6.0.27`（`payload-2026.12.16-crag-6.0.27`，零密钥轮换）、CRAGGemini `0.6.45`（`payload-2026.12.16-gemini-0.6.45`，零密钥轮换）、Claude Code `2.1.337`、AGY `1.5.20`–`1.5.31`（默认 `1.5.27`）、Codex 共享内核保持已验证的 `0.5.9`（上游 `holeenlu/kin-codex-kernel` 已有 `v0.5.18` 待后续架构评审切流）。如需在 Gemini ACP 链路启用原生音视频输入，升级后同步更新宿主机 CRAGGemini `0.6.45` 载荷即可生效。

## 2.0.213 — 2026-12-16

纯 Rust 零 Node 面板补齐最后一块运维拼图，新增原生音视频输入与语音转录、升级默认 CRAG 内核至 `6.0.26` 并透传真实工作目录，同时集中修复 Gemini 思考超时、Advisor 400 自愈、Claude Auto 模式与蓝绿 Codex 内核恢复等稳定性问题。

- **原生音视频输入与语音转录**（#4335）：统一支持直接传入音频与视频内容（含视频分辨率与时段参数），新增兼容 OpenAI 格式的语音转录接口，并接通新版 Codex 文件上传与实时语音通话转发。
- **默认升级 CRAG 至 `6.0.26` 并透传真实工作目录**（#4327、#4329、#4336）：默认钉选最新 CRAG `6.0.26` 并对齐 Claude Code `2.1.337` 出站协议，原生客户端携带的真实项目路径可完整透传到对话环境，不再被改写为虚拟机目录。
- **纯 Rust 零 Node 面板补齐运维闭环**（#4328、#4331、#4332）：面板 Docker 一键自升级、槽位扩容与出口重绑、原生遥测、首次安装引导以及容器启动时的载荷初始化与升级前数据库检查均改由单进程 Rust 原生完成，彻底无需启动 Node。
- **修复 Gemini 长时间思考超时断开与误熔断**（#4333）：将 Gemini 首字等待放宽至 180 秒并在等待期间持续发送保活心跳，首字超时不再误触发账号熔断，同时修正配额耗尽判定。
- **修复 Anthropic Advisor 400 报错与误封会话**（#4337）：为 Advisor 历史加密结果建立归属追踪，换槽或上游拒收 400 时自动清理坏块并在原槽重试自愈，不再误判为会话违规封禁。
- **修复 Claude Auto 模式工具审批被拒**（#4338）：请求携带安全护栏配置时自动补齐对应的协议特性标记，解决 Claude Desktop Auto 模式被上游拒收或回退的问题。
- **修复蓝绿切换与纯 Rust 启动下的 Codex 共享内核兼容**（#4330、#4334）：修复蓝绿发布交接后共享 Codex 内核未能自动恢复以及启动参数与 `0.5.9` 内核不对齐的问题，保障无缝发版。
- **归档收编历史兼容代码**（#4324）：将仅作回退用途的旧版 Node/Go 代码和历史脚本统一归档整理，目录结构更清晰，同时完整保留一键回退开关。
- **配套版本与升级说明**：无新增数据库迁移，支持直接平滑升级；默认纯 Rust 面板 + 全平台 Rust 业务流；配套 CRAG `6.0.26`（`payload-2026.12.16-crag-6.0.26`）、CRAGGemini `0.6.44`（`payload-2026.12.16-gemini-0.6.44`，零密钥轮换）、Claude Code `2.1.337`、AGY `1.5.20`–`1.5.31`（默认 `1.5.27`）。若需启用原生音视频的 Gemini ACP 转发，建议待后续 CRAGGemini 新载荷发布后在宿主机同步更新。

## 2.0.212 — 2026-12-16 · 修复 `v2.0.209` 起 Rust 网关向 `wrap`/`cc`/`shm` 等非 CRAG 槽误注入 `crag_persona_preset` 触发 `Extra inputs are not permitted` 并新增 CRAGGemini 会话级 ACP 能力冻结（#4319）、默认全部 541 条路由纯 Rust 零 Node 与未知路由 404（PR 1B-8，#4314）、vm2d 20261215 数据面 H11GEM/H11ATTLOG/H11SCOPE-2 同步（#4311）、Codex 存量会话额度预留与每账号每日新会话上限（#4313/#4317）、Codex Pro 100/200/500 套餐标签（#4321）及 `config/`、`migrations/` 与 Rust workspace 目录结构上提（#4318/#4320）

本版按 `dev → main` 正式发版，打包 `v2.0.211` 之后合入 `origin/dev`（`ae6d62d9a`）的全部 8 个 PR（`#4311`、`#4314`、`#4313`、`#4318`、`#4320`、`#4321`、`#4319`、`#4317`）。**升级后需要做的事**：
- **无新增 PostgreSQL 迁移**：数据库结构保持 `001`–`038` 不变；`#4318` 仅把迁移文件从 `src/lib/db/pg/pg-migrations/` 原样移动（38 个 `R100` 重命名）到仓根 `migrations/`，镜像内保留只读软链 `/opt/vm2api/src/lib/db/pg/pg-migrations -> /opt/vm2api/migrations` 兼容旧 `bg-deploy.sh` 升级前检查。
- **默认运行模式切换为纯 Rust 零 Node（#4314，PR 1B-8）**：本版起未设置任何开关时，全部 8 个路由组（`inference`、`panel`、`oauth`、`vm_cluster`、`gemini_host`、`billing_shop`、`integration`、`other`）共 541 条路由默认由 Rust 承接，`kin-gateway` 以单进程运行、**不再拉起托管 Node 子进程**（此前 `v2.0.209`/`v2.0.210`/`v2.0.211` 的默认行为是"数据面 Rust、控制面仍由托管 Node 承载"，本版起控制面也默认走 Rust）。未登记的 HTTP / WebSocket 路由直接返回标准 JSON `404`（`not_found_error` / `not_found`），不再转发 Node。**秒级回退**（改 `.env` 后重启容器，无需重新构建）：`KIN_CONTROL_PLANE=node` 让 `kin-gateway` 重新托管 Node 控制面；`KIN_ROUTE_OWNER_<GROUP>=node` 按路由组回退；缩窄 `KIN_RUST_DATAPLANE_MODE` / `KIN_RUST_DATAPLANE_PLATFORMS`（或设为 `off`）把推理交回托管 Node；`KIN_LEGACY_NODE=1` 或 `KIN_GATEWAY_ENABLED=0` 回退纯 Node legacy。
- **配置目录与 compose 挂载路径变更（#4318）**：运营配置由 `src/config/` 上提至仓根 `config/`。`docker-compose.yml` 挂载由 `./src/config:/opt/vm2api/src/config` 改为 `./config:/opt/vm2api/config`（`docker-compose.arm64.yml` 同步改为 `./.local/arm64/config:/opt/vm2api/config`）。代码层双路径回退：优先读 `<root>/config/<file>`，仅存在旧 `<root>/src/config/<file>` 时回退旧路径；未设置 `KIN_ROUTING_FILE` 且只存在旧 `src/config/routing.json` 时，路由写回仍写旧路径，新安装写 `config/routing.json`；`docker-entrypoint.sh` 会补齐 `$ROOT/config`，旧宿主存在 `$ROOT/src/config` 时一并同步。**使用自定义 compose / 宿主 bind mount 的运维请核对新旧挂载路径**，避免运营配置（`routing.json`、`intercept-rules.json`、`distill-rules.json`）挂到镜像不再读取的位置。
- **Rust workspace 根上提（#4320）**：`Cargo.toml`、`Cargo.lock`、`rust-toolchain.toml`、`mise.toml` 由 `scheduler/` 上提至仓根，38 个 crate 迁入 `crates/{gateway,scheduler,proxy,control-plane}/`，`scheduler/` 目录已删除。源码部署 / 自建编译需在仓根执行 `cargo`，产物目录由 `scheduler/target` 变为仓根 `target/`；`npm run test:rust`、`build:{scheduler,gateway,proxy}` 已同步。
- **配套载荷状态**：`deploy/payload.json` 零改动，载荷版本与 `2.0.211` 一致——**`CRAG 6.0.24`**（`payload-2026.12.14-crag-6.0.24`）、**`CRAGGemini 0.6.43`**（`payload-2026.12.15-gemini-0.6.43`）、Codex 内核 `payload-2026.12.12-codex-kernel-0.5.9`，`geminiPublicKeyPin` 零轮换。双控制面 Dockerfile（`Dockerfile` 与 `deploy/Dockerfile.arm64-control`）已随 `#4318`/`#4320` 同步新目录，升级直接拉取 `ghcr.io/dofastted/vm2api:v2.0.212`（或单架构 `-amd64` / `-arm64`）镜像即可。

- **CRAG 请求体字段按内核能力门控与 CRAGGemini 会话级 ACP 能力冻结（Rust，#4319）**：
  - **根因修复 `crag_persona_preset: Extra inputs are not permitted`**：`v2.0.209`（#4286）把 Rust `kin-gateway` 设为默认 PID 1 后，`runtime_view` 把未写 `dataplane` 的 VM 记录硬编码为 `"crag"`，且 unified / failover 两条路径不看内核能力，无条件向 `envelope.body` 写入 `crag_persona_preset` / `crag_prompt_spec` / `crag_prompt_version` / `crag_env`，导致 `wrap`、`cc`、`shm` 内核（`bin/kin-kernel`）及不支持 headless 的旧 CRAG 直接拒收请求。修复后：VM 记录缺 `dataplane` 时继承 `routing.inference.dataplane`（兜底 `wrap`，映射与 `vm2-slot` `resolve_kernel_dataplane` 一致，`shm` / `http_mock` 原样保留，DB overlay 合成记录同样处理，继承值变化时 routing reload 重新解析全部 VM）；`VmRuntimeRecord.kernel_capabilities` 汇总记录本身、`kernel_installation`、`workerStatus`、`runtime` 及 scheduler `runtime_capabilities`（内核 `/health` 缓存与 manifest 冷启动兜底），拿不到能力时 fail-safe 不发送任何 `crag_*`；仅当 `dataplane == crag` 且内核声明对应能力时才写入（`crag_persona_preset` / `crag_env` 需 headless，`crag_prompt_spec` 与 `official` / `custom` preset 需 `prompt_spec_v1`），规则与 Node `gateCragBody` 一一对应，CRAG 6.0.x 行为不变，顶层 `envelope.prompt_spec` 始终保留；四个 `crag_*` 键加入 `is_reserved_internal_extra_key`，入站伪造字段被所有解析器剥离。
  - **副作用说明**：`crag_license` 只检查 `dataplane == "crag"` 的记录，未写 `dataplane`、继承为 `wrap` 的记录不再做 license 检查（与 `vm2-slot` 实际为这些记录拉起的内核一致）。
  - **CRAGGemini 会话级 ACP 能力冻结**：保留 `#4310` 的首次同步探测语义；`GeminiSessionPresetStore` 新增 `GeminiSessionAcp { account_id, caps }`，会话首个 zero 轮协商出的 `acp_admission_v1` / `acp_custom_agent_v1` 与 preset 一并冻结（同账号先写入者为准，并镜像到上游 `conversation_id` 供工具续轮使用），同一会话不会因后续探测成功、失败或 worker 能力变化中途切入 / 切出 Custom Agent；新会话采用最新探测结果，failover 换账号时重新协商，`routing.json` 显式覆盖仍优先。冻结仅在进程内存（TTL 2 小时，最多 4096 条），gateway 重启后进行中的会话会重新协商一次。
- **默认全部路由纯 Rust 零 Node、未知路由 404 与 S1..S10 面冻结（Rust，#4314，PR 1B-8）**：`route_manifest.rs` 的 `OwnerConfig` 在未设置时将 8 个路由组全部解析为 `rust`，`RouteOwnership::from_env()` 报告 `needs_node() == false`；`proxy.rs` 的 `proxy_http_streaming` / `proxy_websocket_upgrade` 在零 Node 模式下仍记录 `observe_forward` 后返回 JSON `404`；`contracts/routes.json`（及逐字节副本 `gateway-bin/assets/routes.json`）541 条路由 `owner_default` / `owner_all` 均为 `rust`，`contracts/surfaces.json` 冻结 `S1..S10` 为 `rust`；`scripts/docker-entrypoint.sh` 刷新全部镜像二进制以便即时回退，仅在请求 Node 回退时才要求 `kin-api-kernel` / `kin-scheduler`；`.env.example` 与 `docker-compose.yml` 记录零 Node 默认与回退开关；路由归属 CI（`scripts/ci/route-ownership/*`）覆盖 `default` / `all` / `node` 三种模式。
- **同步 vm2d 20261215 数据面 H11GEM / H11ATTLOG / H11SCOPE-2（Rust，#4311）**：
  - **H11GEM**：`gateway-platform/src/gemini_native.rs` 对 Gemini 工具参数 Schema 递归执行 `string_only_enum` 规范化，非 `STRING` 枚举降级写入描述并保留 `nullable` 与合法字符串枚举，避免 Google 上游 400 拒收。
  - **H11ATTLOG**：`gateway-upstream/src/unified.rs`、`codex_overload.rs` 规范化 `request_attempts` 落库字段，补齐 `selection_reason` / `selection_notes_json` / `hop_request_id` / `provider_*` / `error_details_json`（含 `runtime_queue_timeout` 子类与关联 ID 优先级），便于单跳排障与上游关联。
  - **H11SCOPE-2**：`gateway-risk/src/pre_dispatch.rs`、`vm2_engine.rs` 与 `gateway-upstream/src/unified.rs` 在 JEV `scope-wait` 选槽后按原始策略快照与账号套餐精确复审（保留 `#4303` 的 `auto_mode_classifier` 豁免与 `reasoning_extraction` 滑窗逻辑）。
- **Codex 存量会话额度预留（Rust，#4313）**：在 OpenAI 配额闸线中新增可选 `codex.quota.new_session_ratio`（`0` 或缺省为关闭，保持旧行为），例如设为 90% 后达到该比例只接已有绑定会话、不再新建，达到原有停用线后续聊也停止；仅适用于 Codex VM，沿用本槽续聊判断、窗口开关与过期处理，单槽停用线优先，单槽场景下新任务可能需等待窗口恢复。Rust 面板校验、配置投影与调度快路径同步实现；遵循迁移冻结规则旧 Node 控制面未改动，**回退到 `KIN_CONTROL_PLANE=node` 时该设置不生效**。
- **Codex 每账号每日新会话上限（Rust + Web，#4317）**：针对客户端重连或不断更换会话 ID 时 RPM 与同时会话数无法限制每日新建会话数的问题，为 Rust 调度器中的 Codex VM 新增可选面板配置 `codex.quota.daily_session_limit`（`0`–`100000`，`0` 为关闭，默认关闭）；已知续聊不受影响，新会话满额后等到下一日（日界沿用现有日限时区）。复用 Claude 的预留 / 提交 / 撤销与近七天账本，并修正并发重试时首个租约撤销可能释放同一会话其他预留的问题；按 ChatGPT 账号 ID 摘要共享同号多槽计数（未知账号回落节点），以调用密钥 ID 与会话 ID 生成隔离摘要，随机、推导与未解析的响应引用不计数，只约束可识别的会话、不能替代 RPM。无数据库迁移；独立调度进程之间不保证实时共享未提交预留；旧 Node 控制面保持冻结，**回退到 `KIN_CONTROL_PLANE=node` 时该设置不生效**。与 `#4313` 共用 `codex.quota` 配置段、相互独立。
- **Codex Pro 100 / 200 / 500 套餐标签区分（Web，#4321）**：共享槽位标签函数按 Codex CLI 映射把 `prolite` / `pro` / `promax` 分别显示为 `Pro 100` / `Pro 200` / `Pro 500`（此前前两者都显示为 Pro、`promax` 显示原始字符串）；仅改标签，不改调度。
- **目录结构重构（#4318 PR 2.1、#4320 PR 2.2）**：
  - **`config/` 与 `migrations/` 上提至仓根**（#4318）：纯 `git mv`（44 个 `R100`：`src/config/*` 6 个 JSON → `config/`，`001`–`038` 共 38 个 SQL → `migrations/`）；同步 `gateway-proto/src/spec.rs`、`vm2-store/build.rs` 与 `embedded_migrations.rs` 的 `include_str!` / 构建脚本路径，`gateway-bin`、`gateway-store`、`gateway-risk`、`vm2-slot`、`vm2-core`、`vm2-panel` 及 Node（`config.mjs`、`server.mjs`、`panel-routes.mjs`、`migrations-runner.mjs`）实现双路径回退（`config/` 不使用目录软链，不影响 `crag_license.rs` 的 `symlink_metadata()` 检查）；双 Dockerfile `AS scheduler` 阶段改为 `COPY config/claude-code-spec.json` 与 `migrations/`，运行阶段 `COPY config/`、`migrations/` 并生成 `image-config` 快照。
  - **Rust workspace 根上提与 38 个 crate 迁入领域目录**（#4320）：`crates/gateway/`（8）、`crates/scheduler/`（4）、`crates/proxy/`（2）、`crates/control-plane/`（24），保持 4 级相对 `include_str!` / `build.rs` 深度不变；双 Dockerfile `AS scheduler` 阶段 `WORKDIR /src` 下显式 `COPY` 仓根清单与 `crates/` 及跨目录资源；同步 `.github/workflows/test.yml`（`paths-filter`、`rust-cache` `workspaces: .`、`GATEWAY_BIN` 改为 `target/debug/kin-gateway`）、`.dockerignore` / `.gitignore`、`check-contracts.mjs` / `check-data-ownership.mjs` / `check-surfaces.mjs`（两级领域 crate 发现与重复检查）及 `contracts/surfaces.json`。
- **验证与未验证项**：上述 8 个 PR 均已合入 `origin/dev`（`ae6d62d9a`；前 7 个截至 `ecacad7c1` 的 `ci` push 全绿，`#4317` PR CI `changes`/`rust`/`web`/`ci` 全绿）；切版前已在含 `#4317` 的 `dev` 头复跑通过 `check-contracts`（`1 vendored copies byte-identical; 2 Dockerfiles cover all cross-dir Rust includes`）、`check-data-ownership`、`check-surfaces`（`12 surfaces (rust=12)`）与 `test/unit/docker-control-image.test.mjs` + `test/unit/release.test.mjs`（28/28），并人工核对双 Dockerfile 全部 `COPY` / `WORKDIR` / crate 路径与 `config/`、`migrations/`、`codex-kernel-updates.json` 覆盖一致。**未验证**：发版切版提交尚未在生产服务器实槽滚动部署；双架构容器镜像（`ghcr.io/dofastted/vm2api:v2.0.212`）与全套发布资产将在后续 `dev → main` 普通合并并打 `v2.0.212` Annotated Tag 后由 `release.yml` 构建并校验。

## 2.0.211 — 2026-12-16 · 修复双架构控制面 Dockerfile 缺失 `codex-kernel-updates.json` 导致 `v2.0.210` 无镜像并新增跨目录 Rust `include_str!` 契约门禁（#4312）、`agy 1.5.31` 登记与导入 OAuth `onboardUser` 补齐（#4305）、Rust Gemini WAF Cursor 品牌清洗 / `acp_custom_agent_v1` 自动协商与非流式空签名 thinking 修复（#4310）

本版按 `dev → main` 正式发版，**取代未能产出容器镜像的 `v2.0.210`**（`v2.0.210` 的 `release.yml` Run `#49592611062` 因双 Dockerfile `AS scheduler` 阶段遗漏 `src/lib/admin/codex-kernel-updates.json` 在双架构编译阶段失败），在完整包含 `v2.0.210` 全部 12 个 PR（`#4293`–`#4304`）的基础上，进一步打包此后合入 `origin/dev`（`199157a5c`）的全部 3 个 PR（`#4305`、`#4310`、`#4312`）。**升级后需要做的事**：
- **无新增 PostgreSQL 迁移**：数据库结构保持 `001`–`038` 不变；所有生产实例可由 `v2.0.209` 直接升级至 `v2.0.211`（跳过无镜像的 `v2.0.210`）。
- **配套载荷与宿主机脚本状态**：`deploy/payload.json` 零改动，配套载荷为 **`CRAG 6.0.24`**（`payload-2026.12.14-crag-6.0.24`）与 **`CRAGGemini 0.6.43`**（`payload-2026.12.15-gemini-0.6.43`），Codex 内核保持 `payload-2026.12.12-codex-kernel-0.5.9`，`geminiPublicKeyPin` 零轮换保持不变。双控制面 Dockerfile（`Dockerfile` 与 `deploy/Dockerfile.arm64-control`）已修复，升级直接拉取 `ghcr.io/dofastted/vm2api:v2.0.211`（或单架构 `-amd64` / `-arm64`）镜像即可生效；宿主机 `scripts/gemini-host.py`、`scripts/gemini_host_account.py` 与 `scripts/gemini_agy_patch.py` 包含 `#4305` 导入探测与 `agy 1.5.31` 支持增强，部署宿主机 `vm2api-gemini` 时建议同步宿主机脚本并配合 CF R2 签名载荷 **`CRAGGemini 0.6.43`**。

- **双架构控制面镜像构建修复与 Rust 跨目录 `include_str!` 契约守卫（#4312）**：
  - **补齐双 Dockerfile `AS scheduler` 构建上下文**：在 `Dockerfile` 与 `deploy/Dockerfile.arm64-control` 的 `AS scheduler` 阶段补充 `COPY src/lib/admin/codex-kernel-updates.json /src/src/lib/admin/codex-kernel-updates.json`，修复 PR `#4294` 在 `gateway-bin/src/cp_routes/vm_codex.rs` 嵌入该文件导致 `image-amd64` / `image-arm64` 构建失败的问题；全量核验确认 `scheduler/` 全部生产跨目录 `include_str!`/`include_bytes!`（`claude-code-spec.json`、`pg-migrations/*.sql`、`codex-kernel-updates.json`）均已 100% 覆盖。
  - **CI 契约门禁与单测防回归**：在 `scripts/ci/check-contracts.mjs` 新增 `findCrossDirRustIncludes` / `findUncoveredRustIncludes`（自动剥离注释与 `#[cfg(test)]` 块并按容器 `WORKDIR` 校验覆盖路径），同步纳入 `backend` 与 `rust` 双 CI 门禁；在 `test/unit/docker-control-image.test.mjs` 补充覆盖率与漏项/忽略测试块回归单测。
- **Google / Gemini 宿主机与 Rust 数据面修复（#4305、#4310）**：
  - **登记 `agy 1.5.31` 钉选表项并补齐导入 OAuth `onboardUser` 流程**（#4305）：在 `scripts/gemini_agy_patch.py` 的 `AGY_SUPPORTED` 新增经官方 GCS 实测验证的 `1.5.31` 条目（保持 `AGY_DEFAULT_VERSION = "1.5.27"` 不变）；移除 `scripts/gemini_host_account.py` 的 `probe_oauth_token(..., imported=True)` 跳过 `onboardUser` 限制，补齐 `onboardUser(timeout=10)` + `loadCodeAssist(timeout=10)` 复核、将 `TOS_VIOLATION` 加入 `_ONBOARD_BLOCKING_REASONS`，并在 `scripts/gemini-host.py` 的 `probe_imported_account` 补传 `timeout=OAUTH_ACCOUNT_READ_TIMEOUT`。
  - **Rust Gemini WAF 清洗 Cursor 品牌、自动协商 `acp_custom_agent_v1` 与消除非流式空签名 thinking 块**（#4310）：`gateway-sanitize/src/gemini_waf.rs` 扩展 `Cursor(?: AI| IDE| Editor| Agent)?` 品牌清洗并新增 `is_technical_cursor_term` 守卫保留技术词（SQL/DB/mouse/position/pagination 等）；`gateway-upstream` 解析 `/infer-target` 能力并对直连 worker 按需探测 `/internal/health`（30s 正向 / 5s 负向缓存），仅在 `zero` 模式自动协商 `acp_custom_agent_v1`（显式 `routing.json` 优先且入站伪造字段继续剥离）；`gateway-proto/src/wire/anthropic.rs` 非流式响应不再在零思考纯文本回合插入空签名 `thinking` 块，与 SSE（#4245）及 Node 行为一致。
- **验证与未验证项**：上述 3 个 PR（`#4305`、`#4310`、`#4312`）均已在最新基线通过 CI 并合入 `origin/dev`（`199157a5c`，其中 `#4312` 通过 `changes`/`backend`/`rust`/`ci` 全绿）；切版前已通过 `check-contracts`、`check-data-ownership`、`check-surfaces` 与 `VERSION` / `CHANGELOG.md` 解析校验。**未验证**：发版切版提交尚未在生产服务器实槽滚动部署；双架构容器镜像（`ghcr.io/dofastted/vm2api:v2.0.211`）与全套发布资产将在后续 `dev → main` 普通合并并打 `v2.0.211` Annotated Tag 后由 `release.yml` 流水线构建并校验。

## 2.0.210 — 2026-12-16 · Rust 控制面全量装配与 Hotfix 11/12 同步（#4293/#4294/#4295/#4296/#4299/#4302）、Google 系统提示词体验整理、零注入联动与自定义 Agent 名称全链路（#4297/#4304）、调度质量逃逸/并发重试/Claude 缓存估算与风控误封修复（#4298/#4300/#4301/#4303）及配套 CRAG 6.0.24 / CRAGGemini 0.6.43 说明

本版按 `dev → main` 正式发版，打包 `v2.0.209` 之后合入 `origin/dev`（`21643c23f`）的全部 12 个 PR（`#4293`、`#4294`、`#4295`、`#4296`、`#4297`、`#4298`、`#4299`、`#4300`、`#4301`、`#4302`、`#4303`、`#4304`）。**升级后需要做的事**：
- **无新增 PostgreSQL 迁移**：数据库结构保持 `001`–`038` 不变；`#4299` 更新 `contracts/data-ownership.json` 登记 `account_lifetime_usage_archive` 的 Rust 写入者，`#4294` 对齐 `contracts/routes.json` 与 `gateway-bin` 内置副本（541 条路由）。
- **配套载荷与宿主机脚本状态**：`deploy/payload.json` 零改动，配套载荷为 **`CRAG 6.0.24`**（`payload-2026.12.14-crag-6.0.24`）与 **`CRAGGemini 0.6.43`**（`payload-2026.12.15-gemini-0.6.43`），Codex 内核保持 `payload-2026.12.12-codex-kernel-0.5.9`，`geminiPublicKeyPin` 零轮换保持不变。`Dockerfile`、`docker/` 与 `deploy/` 无改动，直接拉取 `v2.0.210` 控制面镜像即可生效；`scripts/gemini-host.py` 与 `scripts/gemini_host_native.py` 包含 `#4297`/`#4304` 宿主机增强（保留常规文件 `bwrap` inode、`default_system_prompt_mode` / `default_custom_agent_profile` 策略下发与 `acp_custom_agent_profile_v1` 能力门控），部署宿主机 `vm2api-gemini` 时建议同步宿主机脚本并配合 CF R2 签名载荷 **`CRAGGemini 0.6.43`**（面板与安装脚本按最新 semver 自动解析升级）。

- **Google / Gemini 零注入联动、页面体验整理与自定义 Agent 名称全链路（Rust + Node + Web + 宿主机脚本，#4297、#4304）**：
  - **统一 `coding-agent` 零注入模式、保留 `bwrap` inode、全局零注入联动与会话 preset 冻结**（#4297）：跨 Rust（`gateway-sanitize`/`gateway-platform`/`gateway-proto`）、Node 与 Python 宿主机脚本统一零注入默认 `custom_agent_profile` 为 `coding-agent`，拒绝 `crag*` 与第三方厂牌名；`scripts/gemini-host.py` 的 `_atomic_write_bytes_in_dir_fd()` 在内容字节不变时原地保留文件 inode（避免嵌套 `bwrap --ro-bind` 触发 `ENOENT`/503）；全局 `persona_preset = "zero"` 切换时自动联动 `craggemini_persona_preset = "zero"`（不覆盖用户在 Google 页签的显式选择）并异步热广播 `default_system_prompt_mode` 持久化至 `kernel.json`；Rust（`GeminiSessionPresetStore`）与 Node 按会话冻结 `craggemini_persona_preset`，保证存量会话与工具续接不漂移；对齐零注入模式下的 WAF 与图片/生成配置处理。
  - **Google 系统提示词页面体验整理与自定义 Agent 名称全链路**（#4304）：打通 Node + Rust（`gateway-proto`/`gateway-sanitize`/`gateway-platform`/`vm2-panel`）+ Python（`gemini-host.py`/`gemini_host_native.py`）+ Web 四端 `routing.compatibility.craggemini_custom_agent_profile` 与 15 条共享黄金夹具（`test/fixtures/gemini-custom-agent-profile-golden.json`），支持合法性校验、留空恢复 `coding-agent`、保存后热广播 `default_custom_agent_profile` 并按 `acp_custom_agent_profile_v1`（适配 `CRAGGemini 0.6.43`）能力门控下发；Node（`waf-prompt-sanitizer.mjs`）与 Rust（`vm2-panel/src/routing/catalogs.json` + `mod.rs`）同步重写 WAF 规则目录为直白中文说明并新增一致性与禁词守卫；前端页面新增零注入「自定义 Agent 名称」输入与一键恢复，消除预览区与 WAF 面板裸英文枚举/技术徽标，将规则细节与模拟测试台收进默认折叠的高级设置面板。
- **Rust 控制面 Stage 1B 全量装配与 `vm2d 20261215` Hotfix 11/12 同步（#4293、#4294、#4295、#4296、#4299、#4302）**：
  - **API 直连解禁、`#4167` 实时内核席位簿饱和与 `vm2d` 纯 Rust 蓝绿交接**（#4293，PR 1B-6）：在 `vm2-panel` 与 `vm2-gemini-admin` 放行 §6.1 API 直连控制面能力与作用域校验，移植 `#4167` 实时内核席位簿饱和判定，在 `gateway-bin` 落地纯 Rust 蓝绿交接（`cluster_ready.rs`/`events.rs`/`foreign_load.rs`/`handover.rs`）。
  - **`CodexKernelSupervisor`、§6.1 Codex 解禁与 `#4057`/`#4053`/`#4190` 移植**（#4294，PR 1B-7）：在 `gateway-bin/src/codex_supervisor.rs` 落地纯 Rust Codex 内核监督器（ABI 2 共享 + ABI 1 单槽）并接入 `handover-exclusive` 与 `SIGHUP` 真实回收（`codexRecycled`），新增 `GET/POST /api/panel/kernels/codex` 并对齐 `contracts/routes.json`（541 条路由），移植单槽配额窗口、独立内核运维与冷却解冻能力。
  - **宿主机/槽位平面、WS 控制台、`LiveSources` 238 遥测与 Leader 钩子**（#4295，PR 1B-2）：在 `gateway-bin/src/cp_wire/` 装配真实 `SlotPlane`、面板 WebSocket 控制台、`LiveSources` 238 节点门禁遥测与 Leader 激活钩子。
  - **P6/P6b/P8/P10/Usage 全量面板、双 Redis `dbmetrics`、在线发版检查与目录同步**（#4296，PR 1B-3）：完成控制面面板套件全量接线、双 Redis 指标观测、在线 GitHub Release 检查器及 `/model-policy/sync`、`sync_auth_scheme` 目录同步。
  - **监控器、进程内回环、完整 Gemini 控制面、热路由、代理探测、留存归档与 Leader `JobRunner`**（#4299，PR 1B-4）：移植 `cp_wire/{monitors,gemini_loopback,gemini,hot,probe,retention,jobs}.rs`，打通 `InProcessChat`/`InProcessGeminiLoopback`、Gemini 后台同步修复、热路由重载、代理探测、留存归档与 38 项 Leader 定时任务。
  - **同步 `vm2d 20261215` 控制面 Hotfix 11 + Hotfix 12（A1–A6）**（#4302）：引入进程级 `vm_file` 写钩子与 `PgVmMirror` 写穿队列（含删锁防复活）、RFPUB + `MirroringRefreshPublisher`（保留 custom-KVM 推送）、H11CREATE RAII 守卫与 `WatchdogCragGate` 等修复，完整保留 `vm2api` Codex 扩展与 `prompt_mask_override`。
- **调度器、网关缓存估算与风控防误封修复（Rust，#4298、#4300、#4301、#4303）**：
  - **并发满槽续聊不继承同池他槽日限重置等待**（#4298）：当已有会话在通过准入的非探测槽仅因在途并发满暂时受阻而同池他槽触达每日新会话上限时，保持原有 1 秒短重试提示，不再错误继承他槽 86400 秒次日重置等待。
  - **质量粘性逃逸候选校验、单会话逃逸冷却与 `agent_sessions` 首块 TTFT 修复**（#4301，Refs #4280）：`quality_stats.rs` 增加最小样本门槛（`MIN_TTFT_ESCAPE_SAMPLES = 2`、`MIN_ERROR_RATE_ESCAPE_SAMPLES = 2`）与 `is_better_escape_peer`（0.75 滞后比与候选自身健康校验）；`SchedulerEngine` 增加单会话质量逃逸冷却窗口（默认 180s），阻止长上下文会话乒乓切换与无效递增 `reset_watermark`；`gateway-bin/src/proxy.rs` 修正 `agent_sessions` 将整条流耗时误报为 `ttft_ms` 的问题，改为仅上报首个 `Chunk` 延迟。
  - **消除首轮与故障转移换槽时的 Claude 缓存误折扣**（#4300）：仅将历史分段上的显式 `ephemeral` 断点作为缓存启发式提示，不再因顶层缓存设置、工具 schema 同名字段或当前用户轮标记低估首轮体积，故障转移换槽统一使用全量估算，避免大请求绕过临界额度保护。
  - **豁免 `auto_mode_classifier` 事后风控写回并消除 `reasoning_extraction` 首击设备封禁**（#4303）：对经校验的 `auto_mode_classifier` 旁路请求在 Rust 数据面全 5 处事后写回路径与 `gateway-risk` 双层豁免，不污染主会话或设备风控状态；修复 `reasoning_extraction` 首击直接封禁设备的问题，对齐滑窗设备升级与纯限时 `ban_steps` 策略。
- **验证与未验证项**：上述 12 个 PR 均已在各自最新基线通过 CI 并合入 `origin/dev`（`21643c23f`）；切版前已通过 `check-contracts`、`check-data-ownership`、`check-surfaces` 与 `test/unit/release.test.mjs`。**未验证**：发版切版提交尚未在生产服务器实槽滚动部署；多架构容器镜像与全套发布资产将在后续 `dev → main` 普通合并并打 `v2.0.210` Annotated Tag 后由 `release.yml` 流水线构建并校验。

## 2.0.209 — 2026-12-15 · Rust `kin-gateway` 默认 PID 1 与全平台数据面/拓扑接管（#4286/#4287/#4288）、Gemini 0 注入纯 Custom Agent 与多会话/环境隔离加固（#4289/#4285/#4281/#4279/#4284）、Codex Rust 默认 0.180.0 对齐（#4283）、Responses 消息阶段、工具命名空间与 reasoning 项保真（#4217）及 CF R2 CRAGGemini 0.6.40 升级提醒

本版按 `dev → main` 正式发版，打包 `v2.0.208` 之后合入 `origin/dev`（`97f02bbdb`）的全部 10 个 PR（`#4279`、`#4281`、`#4285`、`#4286`、`#4287`、`#4283`、`#4288`、`#4284`、`#4289`、`#4217`）。**升级后需要做的事**：
- **无新增 PostgreSQL 迁移**：数据库结构保持 `001`–`038` 不变；`#4287` 新增 Rust 嵌入式 PG `001`–`038` 迁移执行器（与现有 Node SQL 迁移文件 1:1 保持一致）。
- **容器镜像与默认运行时切换提醒（#4286）**：`Dockerfile`、`deploy/Dockerfile.arm64-control`（补充 `tzdata`）与 `scripts/docker-entrypoint.sh` 有更新，升级须拉取 `v2.0.209` 新镜像。本版起默认由 Rust `kin-gateway` 担任容器 PID 1，推理数据面全平台默认走 Rust、调度拓扑默认由 Rust 接管（控制面仍由托管 Node 子进程承载）；如遇兼容问题可通过 `KIN_LEGACY_NODE=1` 或 `KIN_SCHEDULER_TOPOLOGY_OWNER=node` 一键回退。
- **宿主机脚本与载荷状态（#4289、#4285）**：`deploy/payload.json` 零改动（CRAG 保持 `payload-2026.12.14-crag-6.0.24`，Codex 内核保持 `payload-2026.12.12-codex-kernel-0.5.9`，`geminiPublicKeyPin` 未变）；`scripts/gemini-host.py`、`scripts/gemini_host_native.py` 与 `deploy/replace-db-to-pg.sh` 包含安全加固（PG18 独立最小权限角色 `craggemini_runtime` 与环境级 `pg_namespace`、嵌套 `bwrap` 受管二进制与 8 项挂载锚点透传、`--tmpfs /tmp` 128 MiB 封顶及 `acp_custom_agent_v1` 透传），部署宿主机 `vm2api-gemini` 时建议同步宿主机脚本。**CF R2 `CRAGGemini` 载荷升级提醒**：CF R2 下载源已上线签名载荷 **`CRAGGemini 0.6.40`**（`payload-2026.12.15-gemini-0.6.40`，零密钥轮换），支持单凭证 5/10/20 多会话并发无损生命周期、双提示词模式（官方提示词原样透传 + `acp_custom_agent_v1` 0 注入）、独立旁路请求保活连接池、Clearcut 遥测解耦、`libagy_bridge.so` `mod virt` 虚拟化及 `agy 1.5.31` 钩子校准；面板与安装脚本自动按最新 semver 解析并升级至 `0.6.40`。

- **Gemini 环境隔离加固与双提示词/续接增强（Rust + Node + Web + 宿主机脚本，#4289、#4285、#4281、#4279、#4284）**：
  - **PG18 最小权限、嵌套 `bwrap` 锚点透传与 `ScopedSessionKey` 租户隔离**（#4289）：`deploy/replace-db-to-pg.sh` 为 CRAGGemini 创建独立最小权限角色 `craggemini_runtime`（回收 `public` schema 全部权限、仅授权 `craggemini` schema 并带写入前权限探针 fail-closed 校验）；`scripts/gemini-host.py` 按 `env:<id>` / `shard:<id>` 隔离 `pg_namespace`，向 `NativeAgy` 与 `CragDaemonShard` 透传 `CRAGGEMINI_BWRAP_BIN` 及 8 项常规文件/目录挂载锚点（`/etc/hostname`、`/etc/machine-id`、`/var/lib/dbus/machine-id`、`/etc/timezone`、`/etc/localtime`、`/etc/kin-dmi`、`/etc/kin-hardware`、`/sys/class/dmi/id`），并增加 `--unshare-cgroup-try` 与 `--size 134217728 --tmpfs /tmp`；Rust `ScopedSessionKey` 新增 `api_key_id` 维度，消除同池不同 API Key 使用相同 `x-session-id` 时的跨租户 `SessionGate` 阻塞与 L1 粘性覆盖。
  - **Google 0 注入纯 Custom Agent 系统提示词与强制 WAF 清洗**（#4285）：`craggemini_persona_preset = zero` 模式下隐藏入站模式/落位通道/包装标签控件，强制将系统提示词经 WAF 第三方厂牌清洗后写入 custom agent 系统提示词（绝不落位 `contents[0]`），并在支持 `acp_custom_agent_v1` 时透传 `system_prompt_mode = "zero"` 与无厂牌 `custom_agent_profile`。
  - **恢复无 `id` Gemini 续接的上游 CRAGGemini tool `call_id`**（#4281）：修复无 `id` 多工具调用续接时工具结果无法对齐上游 `call_id` 的协议问题。
  - **可配置 `contents` 落位系统提示词包装标签**（#4279）：新增 `contents` 落位系统提示词自定义包装标签配置（默认 `<system_prompt>`）。
  - **Rust 网关细分 Gemini `RESOURCE_EXHAUSTED` 429 日志类型**（#4284）：在 Rust 日志中区分 Gemini `RESOURCE_EXHAUSTED` 429 具体子类，提升配额排障可读性。
- **Rust 控制面默认切换与核心能力移植（Stage 1A-1 / 1B-1 / 1B-5，#4286、#4287、#4288）**：
  - **默认启用 Rust `kin-gateway` PID 1、全平台推理数据面与 Rust 拓扑控制**（#4286，1A-1）：默认未设 `KIN_RUST_DATAPLANE_MODE`/`_PLATFORMS` 时全平台启用 Rust 推理数据面，`TopologyOwner` 默认为 `rust`，`docker-entrypoint.sh` 默认以 `kin-gateway` 为 PID 1，保留 `KIN_LEGACY_NODE=1` 与 `KIN_SCHEDULER_TOPOLOGY_OWNER=node` 一键回退，并同步更新 `contracts/{routes,surfaces}.json` 与 Docker `tzdata`。
  - **PG `001`–`038` Rust 迁移执行器、`sched-helpers` 提取与控制面修复**（#4287，1B-1）：在 `vm2-store` 中内置 PG `001`–`038` 嵌入式迁移执行器与 SQL 拆分器，提取 `vm2-sched-helpers`（envelope/persona 预览/quota OAuth/UDS 复用）并补齐凭据与控制面修复。
  - **Rust 控制面 5 通道通知服务与 `#3846` 过载告警**（#4288，1B-5）：在 `gateway-bin/src/cp_wire/` 完整移植 Telegram / SMTP 等 5 通道通知与 `#3846` 单账号过载告警链路。
- **Codex Rust 默认客户端对齐（#4283）**：
  - **对齐 Rust Codex 默认 UA 与目录版本至 `0.180.0`**（#4283）：将 Rust 侧 Codex 默认 UA/模型目录版本对齐至 `0.180.0`，并在面板与后端对陈旧的手工 `codex.user_agent` 覆盖给出提示告警。
- **验证与未验证项**：上述 9 个 PR 均已合入 `origin/dev`（`97f02bbdb`），PR `#4289` GitHub Actions CI run `49514974522`（`changes`/`backend`/`rust`/`ci`）全绿，本地 WSL 实弹完成嵌套 `bwrap` 8 项锚点覆写与临时 PG18 `craggemini_runtime` 最小权限拒绝 `public` 实测，发版切版前已通过 `check-contracts`/`check-data-ownership`/`check-surfaces` 与 `test/unit/release.test.mjs`（21/21）。**未验证**：尚未在生产机 `ph24` 执行实槽滚动部署；多架构容器镜像与全套发布资产将在后续 `dev → main` 合并并打 `v2.0.209` tag 后由 `release.yml` 自动构建发布。

## 2.0.208 — 2026-12-15 · Rust 控制面 16 crate 融合与 539/539 路由零 Node 单进程模式（#4266/#4270）、Responses 自定义工具全链路保真（#4170）、Gemini 生图显式 404 故障转移与协议/日志修复（#4263/#4267/#4268/#4269）、CLI 2.1.346 命名与 Haiku 子代理校验（#4273）、Codex 0.180.0 默认版本与单槽配额/独立内核更新（#4271/#4053/#4057）、面板中文命名统一（#4171/#4173）、日志瘦身（#4272）及 CF R2 CRAGGemini 0.6.39 升级提醒（Refs #4244）

本版按 `dev → main` 正式发版，打包 `v2.0.207` 之后合入 `origin/dev`（`42e9c6ed5`）的全部 14 个 PR（`#4263`、`#4053`、`#4057`、`#4266`、`#4267`、`#4269`、`#4268`、`#4170`、`#4171`、`#4173`、`#4270`、`#4272`、`#4271`、`#4273`）。**升级后需要做的事**：
- **无新增 PostgreSQL 迁移**：数据库结构保持 `v2.0.207` 的 `001`–`038` 迁移不变；新增 `vm2-store` 移除嵌入式 DDL/迁移执行器，直接复用 `gateway-store` 单一 PG 连接池，完整保留 `jev_usage_totals(period)` 主键语义及 PG `031`–`037` 字段。
- **载荷、镜像与宿主机脚本状态**：`deploy/payload.json` 零改动（CRAG 保持 `payload-2026.12.14-crag-6.0.24`，Codex 内核保持 `payload-2026.12.12-codex-kernel-0.5.9`，`geminiPublicKeyPin` 未变）；`Dockerfile`、`docker/`、`deploy/` 与宿主机脚本 `scripts/` 均无改动，控制面直接升级镜像至 `v2.0.208` 即可生效。**CF R2 `CRAGGemini` 载荷升级提醒**：CF R2 下载源已上线签名载荷 `CRAGGemini 0.6.39`（`payload-2026.12.15-gemini-0.6.39`，零密钥轮换），修复 `#4244`（同轮多同名无 `id` 工具调用批次 `400` 及压缩/过期会话断档重放 `400 no matching pending tool`）；启用宿主机 `vm2api-gemini` 的实例建议通过面板或 CF R2 通道升级至 `0.6.39`（在线安装与面板升级默认动态解析最新 semver 载荷）。
- **默认行为与兼容性提醒**：
  - **Rust 控制面与零 Node 模式为显式 opt-in**：默认配置下 `KIN_CONTROL_PLANE` 未启用（控制面默认走 `node`）、`KIN_SCHEDULER_TOPOLOGY_OWNER` 默认仍为 `node`，100% 向后兼容；仅在显式配置 `KIN_CONTROL_PLANE=rust`（或按组 `KIN_ROUTE_OWNER_<GROUP>=rust`）时在 `kin-gateway` 进程内挂载 Rust 控制面，显式配置 `KIN_CONTROL_PLANE=rust` + `KIN_RUST_DATAPLANE_MODE=all`（可配合 `KIN_SCHEDULER_TOPOLOGY_OWNER=rust`）时启用纯单进程零 Node 模式（`needs_node=false`，0 个托管 Node 子进程）。
  - **Codex 默认客户端/模型目录版本升级至 `0.180.0`**（#4271）：`codex.user_agent = auto` 下的默认回退版本由 `0.177.3` 升级为 `0.180.0`（`codex_cli_rs/0.180.0 (linux x86_64)`）；手动配置的 `codex.user_agent` 仍优先生效，随包闭源 `bin/kin-codex-kernel` 保持 `0.5.9` 并按契约透传 `user_agent: "auto"`。
  - **面板中文命名统一**（#4171、#4173）：仅统一前端与提示中文文案（调度侧「会话占位上限 / 同时请求数 / 每分钟请求数 / 活跃对话窗口上限」、代理页「槽位绑定 / Gemini 环境名额」、CRAGGemini「授权额度 / 授权名额」），不改动任何 API 字段名、错误码与原因码。

- **Rust 控制面融合与 539/539 零 Node 单进程模式（M3+M4 + Wave 4.1/4.2，#4266、#4270）**：
  - **16 个 `vm2-*` 控制面与运维 crate 集成与进程内挂载**（#4266，M3+M4）：在 `scheduler/crates/` 集成基础 7 crate（`vm2-{jobs,store,oauth,crag,slot,slotjobs,cluster}`）与上层 9 crate（`vm2-{catalog,panel,gemini-admin,kernelops,hostports,jobports,monitors,notify,proxyprobe}`），不引入重复推理数据面或独立 `vm2d` 二进制；通过 `gateway-bin/src/control_plane.rs` 共享单一 `GatewayStore` PG 连接池、单一 `Arc<SchedulerEngine>` 与 `RustTopologyController`，补齐 OAuth RFPUB + Custom-EROFS `KvmSlotAgentClient`（本地 UDS 与远端 SSH `direct-streamlocal`）、`C-01`/`D1–D16`/`V4C-03`/`D9` 槽位与集群护栏、v149–v206 面板对齐（含 `POST /api/panel/pools/presets/reset`、`clear_ban`、`409 proxy_still_in_use`、`anti-claude-*`、`POST .../authorization → 404`）及 `HandoverCoordinator` Leader/Standby 角色闸（Standby 拒收控制面请求返回 `503 controller_standby`，`SIGUSR1`/`SIGUSR2` 蓝绿交接）。
  - **清零剩余 102 条路由达成 539/539 `todo = 0` 与零 Node 模式**（#4270，Wave 4.1 + 4.2）：Wave 4.1 移植 `vm_cluster`（4 条：Codex 配额刷新/重置、指纹重置、跨宿主机冷迁移）、`billing_shop`（5 条：`/api/panel/artifacts*`）、`panel`（14 条：`/api/panel/api-endpoints*`、调试 `/messages`、`model-policy/sync-codex`、`jev-intercept/{probe,quota,resume}`）与 `other`（5 条：`/`、`OPTIONS *`、`/cc`、`/admin/models/refresh`、`web/dist` 静态托管）；Wave 4.2 移植 `integration`（69 条 `/api/integration/v1/*` 进程内委派，含 peer IP 校验、HMAC-SHA256 令牌、投影脱敏、ETag/`br`/`gzip` 读缓存，零回环零 Node 回退）与 `inference`（5 条 Gemini `:generateContent`/`:streamGenerateContent`、`/v1/completions`、`/v1/gemini/sessions*`）。`contracts/routes.json`（及逐字节副本 `scheduler/crates/gateway-bin/assets/routes.json`）达成 **539/539 `todo = 0`**（`ported = 519`、`gated = 20`），并同步更新 `contracts/surfaces.json` 与 `contracts/data-ownership.json`；配置 `KIN_CONTROL_PLANE=rust KIN_RUST_DATAPLANE_MODE=all` 时 `needs_node == false`，不再拉起托管 Node 子进程。
- **网关协议保真、故障转移与可观测性（Rust）**：
  - **OpenAI Responses 自由格式自定义工具（`custom` / `custom_tool_call`）全链路保真**（#4170）：跨 `gateway-ir`、`gateway-platform`（`codex_oauth.rs`）、`gateway-proto`（`openai_responses.rs` / `openai_chat.rs`）、`gateway-upstream` 与 `gateway-bin` 保留 `"type": "custom"` 工具定义（含 `description`/`format`）、`tool_choice`、`custom_tool_call`/`custom_tool_call_output` 历史项，并在 HTTP SSE、WebSocket 与非流式 JSON 输出 `"type": "custom_tool_call"`（`ctc_...` + 原始 `input` 字符串）及 `response.custom_tool_call_input.{delta,done}` 增量事件，修复 Codex Desktop `0.177.4+` / Codex CLI 自定义工具被扁平化为 `function_call` 导致执行中止与循环重试的问题。
  - **Gemini `/v1/images/*` 显式可转移 404 故障转移**（#4263）：在 Rust 数据面 `gateway-bin/src/p2_routes.rs` 与 `gateway-upstream/src/quota_headers.rs` 对齐 Node `#4231`，对 `POST /v1/images/{generations,edits}` 仅当响应头/体显式声明 `failoverable: true`（兼容顶层与 `error.failoverable` 及扁平 `code`/`error` 字段）时允许 HTTP 404（如 `model_not_found`/`gemini_model_unavailable`）转移至其他健康账号，非可转移 404、400 或显式 `failoverable: false` 保持 fail-closed。
  - **对齐 `api_direct` 内联工具操作 Anthropic 线协议**（#4267）：承接 `#4219`/`#4261`，在 `gateway-platform/src/api_direct.rs`（`serialize_direct_inline_tool_op`）使 `ToolRemoval` 输出 `{"type":"tool_removal","tool":{"type":"tool_reference","name":...}}`、`ToolAddition` 规范化 `tool_reference` 与 `tool_definition` 包装，与 `cc_native.rs` 保持一致。
  - **HTTP 400 上下文超长归类与流错误对齐**（#4269）：`gateway-upstream/src/quota_headers.rs` 复用 `gateway-proto/src/wire/error_localize.rs` 的共享上下文溢出匹配并扩展表述识别，将命中的 HTTP 400 标记为 `ErrorClass::ContextTooLong`（`context_length_exceeded`）且禁用通用重试，不影响独立 Gemini `/compact` 恢复路径。
  - **区分已提交未完成流中的超时与一般截断**（#4268）：`gateway-upstream/src/unified.rs`（`committed_stream_log_outcome`）对已向客户端提交 HTTP 200 后因传输超时、空闲超时或规范 `stream_timeout` 事件中断的流记录 `error_code = "stream_timeout"`（状态保持 `incomplete`），其他截断保留 `upstream_stream_error`；仅调整日志分类，不改变取消、交付与重试行为。
- **入站身份校验双端对齐（Rust + Node，#4273，Refs #4224）**：
  - **支持 Claude Code CLI 2.1.346 命名后缀与 Haiku 子代理校验**：Node `src/lib/identity/official-cc-verifier.mjs` 与 Rust `scheduler/crates/gateway-proto/src/inbound.rs` 双端精确放行旧命名结尾与 CLI 2.1.346 `<conversation>` 新结尾（保留前缀、禁止 `\0`、`<= 512` 字节）；Node 补齐与 Rust `is_verified_subagent_request` 对齐的直连/中转 `isVerifiedSubagentRequest`、`billing.isSubagent`（覆盖 `x-claude-code-agent-id`、`x-claude-code-request-class=subagent`、`x-claude-1p-request-class=blocking-subagent|background-task` 及 Agent SDK `Bash+Read` 子代理）与 `hasOfficialOnlyToolSet` 非数组守卫，并同步补齐共享黄金夹具 `test/fixtures/official-cc-compatibility.json`；无子代理信号的 2 块 system 零工具请求维持 fail-closed。
- **Codex 客户端默认版本、单槽配额与独立内核运维（Node + Web）**：
  - **升级 Codex 默认客户端与模型目录版本至 `0.180.0`**（#4271，Refs #4003/#4179）：`src/lib/protocol/codex-models.mjs` 将 `CODEX_APP_VERSION` 与 `CODEX_CATALOG_DEFAULT_VERSION` 升级为 `0.180.0`（`CODEX_USER_AGENT` 同步落到 `codex_cli_rs/0.180.0 (linux x86_64)`），覆盖 `handle-codex.mjs` 直连兜底、`codex-oauth.mjs` 与离线目录回退，保持手动 `codex.user_agent` 覆盖优先，同步更新 `docs/PROTOCOL.md` 与 `web/src/features/settings/openai-pane.tsx`。
  - **支持按单槽配置 Codex 5h/7d 配额窗口上限**（#4053）：管理员可在面板为单个 GPT 槽配置 5h/7d 独立阈值、查看继承值或撤销覆盖（清空时向调度快照/增量更新下发 `null`），拒绝混写 Claude 专用开关，并同步对齐配额判断与预热窗口（`vm-test-preheat-window.mjs`）。
  - **内核管理页支持 Codex 共享内核独立更新与离线回退**（#4057，Refs #4011）：针对 Linux x64 默认路径本机共享内核新增 `src/lib/admin/codex-kernel-maintenance.mjs`、`codex-kernel-updates.json`、`codex-kernel-selection.mjs` 与前端 `web/src/features/wrap/codex-row.tsx`，支持读取兼容清单（404 回退随包清单）、限大小与 SHA-256 校验下载、独立空 socket 健康与 ABI 2 验证、在途请求延后切换、交接期拒交及保留随包二进制一键离线回退。
- **面板中文命名统一与文档维护（Web + Node + Docs）**：
  - **统一调度侧、代理页与 CRAGGemini 中文命名**（#4171、#4173）：将原混用的「席位」统一拆分为调度侧「会话占位上限 / 会话占位已满」（同步统一「同时请求数」「每分钟请求数」「活跃对话窗口上限」）、代理页「槽位绑定 / 空余可绑槽位 / Gemini 环境名额」与 CRAGGemini 订阅「授权额度 / 可用授权名额」，不改变 API 字段名与错误码。
  - **瘦身 `CHANGELOG.md` 历史条目**（#4272）：移除 `1.4.329` 及更早的 585 个版本节，保留 `2.0.x` 与 `1.5.x` 共 369 节（体积由 2.12 MB 减至 1.15 MB），保留末尾交流链接并同步更新 `test/unit/release.test.mjs` 断言（旧版本记录仍在 git 历史与各 Release tag 中完整保留）。
- **验证与未验证项**：上述 14 个 PR 均已合入 `origin/dev`（`42e9c6ed5`），`origin/dev` 推送 GitHub Actions CI 全绿：最新 `42e9c6ed5` run `49459861339`（`changes`/`backend`/`rust`/`ci` 全绿）、`6adfc2437` run `49459631020`（`changes`/`backend`/`web`/`ci` 全绿）、`972b878ab` run `49458426403`、`b3f38bbf0` run `49457735701`（`changes`/`rust`/`backend`/`ci` 全绿）与 `419ee37c8` run `49445953311` 均通过。各 PR 及独立闭环实测汇总：`#4266`/`#4270` 通过 WSL 精确 `rustc 1.98.0` `fmt`/`clippy -D warnings`/`check`/`release` 构建、`check-contracts`/`check-data-ownership`/`check-surfaces`、`route-ownership/ci.sh`（`default` 与 `all` 均 `routes=539 drift=0`）；Wave 3.3 实测零 Node `oauth`（11/11）+ `gemini_host`（58/58）直出、未鉴权/孤儿 session `401`、`POST .../authorization → 404`、`KIN_STANDBY=1` 6/6 `503 controller_standby` 与 `cli-replay` 默认 `node` 轨道 14/14 PASS；Wave 4.3 终验（`6af62855e` + `cli-replay` `99a9ac2`）验证纯单进程零 Node（`needs_node=false`、539/539 `todo=0`、0 Node 子进程）全分组与 Standby 33/33 PASS，`cli-replay` 零 Node 轨道 L0–L4 18/18 PASS（0 regressions），默认 `node` 轨道 L0–L2 14/14 PASS；`#4263` 通过 `fmt`/`clippy`、`quota_headers` 10/10、`p2_routes` 9/9 与 `e2e_gemini_images_failoverable_404` 1/1；`#4053` 通过 `panel-vm-pool-policy` 12/12、Web 编辑与构建及模块归属检查；`#4057` 通过 Linux 断网容器内核维护 10/10、节点本机出口 3/3、契约与 Web 构建；`#4267` 通过 Rust 1.98 `fmt`/`clippy` 与 `gateway-platform --lib` 104/104；`#4268`/`#4269` 通过 `fmt`/`clippy` 与 `gateway-proto`/`gateway-upstream` 回归；`#4170` 通过 `fmt`/`clippy`/全 workspace 测试与 3 项契约校验；`#4171`/`#4173` 通过 `vitest` 217 文件 1806/1806 与 `tsc -b`；`#4272` 通过 `release`/`release-errors`/`settings-ops-audit` 35/35；`#4271` 通过 WSL PG18/Redis8 Codex 3 文件 36/36、`test:ci` 6/6、Biome、Web `test:ci` 58/58 + `settings-routing-audit` 29/29 + `tsc -b` + `vite build` 及手破复验；`#4273` 通过 PR CI run `49458607732`、`official-cc-desktop-local-agent` 21/21、`test:ci` 6/6、`sync-claude-code-spec --check`、`gateway-proto` 151/151 及双端手破复验。**未验证**：发版切版提交尚未在生产机 `ph24`/`dididi`/`claudeify` 实槽全量部署回放；`#4271`/`#4273` 未直连真实 OpenAI/Anthropic 上游账号实测；`#4057` 在线更新清单需合并至 `main` 后方可经正式路径读取；多架构控制面镜像与全套发布资产将在后续 `dev → main` 合并并打 `v2.0.208` tag 后由 `release.yml` 流水线构建并校验。

## 2.0.207 — 2026-12-15 · Rust 1.98 与 `vm2-schedcfg`/PG 037/`vm2-{admission,review,gate,risk}` 融合（#4251）、`inline tool_removal` 协议修复（#4261）、Claude 压缩/思考/工具元数据与 Responses 保真（#4219/#4258）、终态日志与断连记录（#4186/#4257）、Gemini 原生旁路策略与冷启动/配额隔离（#4250/#4262/#4189/#4254/#4256）、Codex 长冷却复核与单账号过载告警（#4190/#3846，PG 038）、面板 `concurrency_full` 区分（#4167）、非流式 SSE 进度防空转（#4255）及蓝绿切换 HAProxy 拒绝校验（#4259）

本版按 `dev → main` 正式发版，打包 `v2.0.206` 之后合入 `origin/dev`（`30f432614`）的全部 16 个 PR（`#4251`、`#4250`、`#4189`、`#4167`、`#4190`、`#4254`、`#4259`、`#4255`、`#4256`、`#4258`、`#3846`、`#4186`、`#4261`、`#4257`、`#4219`、`#4262`）。**升级后需要做的事**：
- **PostgreSQL 新增 2 个只增不改迁移（启动自动执行）**：
  - `037_client_policy_and_device_cooldowns.sql`（#4251）：新建 `policy_device_cooldowns` 表与索引，并为 `jev_usage_events`（`phase`）、`vm_pools` / `scheduler_pools`（`claude_client_policy`）新增可空/默认列；严格保留 `jev_usage_totals(period)` 主键与 `017` `fillfactor = 70`，校验和已登记于 `gateway-store/src/migrations.rs`。
  - `038_codex_overload_window_notx.sql`（#3846）：非事务 `CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_attempt_codex_overload_end ON request_attempts (completed_at) WHERE error_scope = 'codex_upstream_overload'`，不锁写表、不回填历史。
- **载荷与宿主机脚本状态**：`deploy/payload.json` 零改动（CRAG 保持 `payload-2026.12.14-crag-6.0.24`，Codex 内核保持 `payload-2026.12.12-codex-kernel-0.5.9`）；`Dockerfile` 与 `deploy/Dockerfile.arm64-control` 的编译基础镜像由 `rust:1.86-bookworm` 升级至 `rust:1.98-bookworm`（#4251）。**宿主机脚本同步提醒**：本版更新了 `scripts/gemini-host.py`（#4250，按 `native_side_requests_v1` 能力门控同步 `attach_native_side_requests`，默认开启）与 `deploy/bluegreen/bg-deploy.sh`（#4259，校验 HAProxy `set server` 非空报错响应）；启用宿主机 `vm2api-gemini` 的实例建议同步更新 `scripts/gemini-host.py` 并按需升级至 CF R2 签名载荷 `CRAGGemini 0.6.38`（`payload-2026.12.15-gemini-0.6.38`，零密钥轮换，旧内核自动忽略新字段）；使用蓝绿部署的宿主机建议同步 `deploy/bluegreen/bg-deploy.sh`。
- **默认行为与兼容性提醒**：`KIN_SCHEDULER_TOPOLOGY_OWNER` 默认仍为 `node`（`rust` 拓扑所有权为显式 opt-in，零默认行为变更）；「设置 → 通知 → GPT 单账号上游过载」默认关闭；面板 `restrict_reasons` 新增 `concurrency_full`（并发满），外部消费方如仅硬编码识别 `seats_full` 需按 `docs/PANEL_API.md` 同步适配。

- **调度与风控融合架构（Rust + PG 037，#4251，M1+M2）**：
  - **Rust 1.98 与 `vm2-schedcfg` 拓扑所有权（M1）**：全工作区、CI 与容器构建镜像统一升级至 Rust `1.98.0`；融合 `vm2-jscompat`、`vm2-core`、`vm2-sched-helpers`、`vm2-schedcfg`（对齐 v2.0.203+ 4 类节点、5 虚拟池、PG `031`/`032`、`credential_health` 策略与 Gemini 默认 10 并发语义），在 `KIN_SCHEDULER_TOPOLOGY_OWNER=rust` 下接入 `RustTopologyController`（2s 差异遥测、45s 心跳、5 表水合与 Node supervisor 环境透传），并收敛 `failover.rs` 静默默认退化。
  - **PG 037 迁移与 `vm2-{admission,review,gate,risk}` 融合（M2）**：新增只增不改迁移 `037_client_policy_and_device_cooldowns.sql` 及 `gateway-store::vm2_risk_repo`（复用单 PG 连接池与 `PG NOTIFY`/Redis 失效总线）；在 `gateway-risk::UnifiedPreDispatchGate`、`gateway-upstream` 与 `gateway-bin` 集成 Sub2 HMAC+nonce 中继校验、全局/池级 `claude_client_policy`、强制评审、独立 `rayon` 正则步数预算池（`529 policy_judge_busy`）、`policy_device_cooldowns` 与 `replay400` 精确重放拦截，保持原生 `gemini-*` 模型免 JEV 评审，并同步登记 `contracts/surfaces.json` 与 `contracts/data-ownership.json`。
  - **重启与蓝绿交接凭据健康锁防回弹加固**：`gateway-bin` 在启动及 `SIGUSR2` 备机提升前先建权威拓扑再做 5 表水合；`scheduler-core` 在 `sync_config`/`bootstrap` 重放生效中的 `Enforce` 凭据隔离锁（`NeedsUserAction`/`Revoked`/`Banned`）并禁止控制面遥测将其误回写为 `available`。
- **网关协议保真与可观测性（Rust）**：
  - **修复内联 `tool_removal` 序列化 schema 与服务端工具误改写**（#4261）：修复生产 `PH24` v2.0.205 出现的 `messages.N.content.1.tool_removal.tool: Field required` 上游 400 误封；`cc_native.rs` 按 Anthropic 契约输出 `{"type": "tool_removal", "tool": {"type": "tool_reference", "name": ...}}`、规范 `ToolAddition` 键名并保留/前移 `cache_control`；`wire/anthropic.rs` 优先解析嵌套 `tool.name`；`gateway-sanitize/src/anthropic.rs` 避免将 `advisor` 等 provider server tool 误改写为 `mcp__ext__*` 并同步改写自定义内联工具引用。
  - **Claude 压缩、思考连续性、工具元数据、`ClientOutputLimiter` 校准与 Responses `incomplete` 状态**（#4219）：将 `PauseTurn`/`model_context_window_exceeded`/`compaction` 映射为 OpenAI Responses `"incomplete"`；非流式原生 Anthropic 聚合保留 `compaction_delta.encrypted_content` 并剥离内部 `_kin_provider_result`；下调 `ClientOutputLimiter::char_token_units` 对标点与多字节 UTF-8（含中文）的估算系数以减少提前截断；开放工具循环思考检查允许前置 `Opaque`（`compaction`/`server_tool_use`/`mcp_tool_use`）块；对齐 `AnthropicApiDirectBuilder` 与 `CcNativeBuilder` 的工具/思考元数据（含 `allowed_callers`、`input_examples`、`output_config.task_budget` 及 `task-budgets-2026-03-13` beta、跨协议未签名思考防 400）；流式 `PreviousResponseStore::record_with_session` 透传 `scheduler_session_clone`。
  - **保留 Responses 混合输出中的生图与文件/URL 引用**（#4258）：将完成的 `image_generation_call` 转为去重后的 `MediaOutput`；合并文本片段时调整并保留文件/URL `annotations` 与流式 `annotation.added`；Anthropic 输出过滤非本协议注释结构。
  - **持久化非容量终态提交前失败至 `usage_logs`**（#4186）：`unified.rs`（`record_terminal_attempt_failure`）统一经 `LogSink::enqueue_usage` 落库终态 4xx/5xx `usage_logs` 父行并桥接 Redis `live:recent`，消除孤儿 `request_attempts` 与 `request_log_debug`。
  - **记录下游断连 `499` 并区分 `output_limit` 取消**（#4257）：派发后客户端断开写入 `499` / `client_cancelled`（正常返回解除守卫，已提交的流补写 `cancelled` 尝试且不走成功计费）；网关输出限制器主动终止时标记 `output_limit`。
  - **非流式 SSE 聚合排除排队与空增量续时**（#4255）：`response.queued`、心跳、元数据、无效 JSON 与空增量不再刷新空闲计时，防止无实质进展时无限挂起。
- **Gemini 原生旁路、冷却隔离与面板体验（Rust + Node + Web + 宿主机脚本）**：
  - **原生旁路请求附加策略与配置页精简**（#4250、#4262）：新增 `attach_native_side_requests` 路由配置（默认 `true`）与 `scripts/gemini-host.py` 基于 `native_side_requests_v1` 能力门控的热同步（配套 CF R2 `CRAGGemini 0.6.38`）；Web 设置页（`/#/settings/gemini-config`）重构为「原生旁路请求」精简卡片并保留 9 步激活序列展示，移除旧拦截路径编辑 UI 同时兼容保留后端既有字段。
  - **Gemini 独立配额 429 冷却按 `quota_group` 隔离**（#4189）：`unified.rs` 不再将 Gemini 独立配额 429 冷却范围硬编码为 `"*"`，由 `scheduler-core` 按 `group:<lease.quota_group>`（如 `group:3p`、`group:gemini`、`group:gemini-argon-wtu`）隔离冷却，同时保留 Google AI Plan 显式冷却范围。
  - **多 worker 套接字共存时限制单 Gemini 目标冷启动等待**（#4256）：单目标冷启动且同运行目录已存在其他 worker 套接字时，将等待上限收敛至 `min(原窗口, 3s)`（不跨转也不误标健康），保留整体维护等待语义。
  - **未启 `kin-gateway` 时隐藏 Google AI Plan 面板**（#4254）：Node 控制面 `GET /api/panel/gemini/google-ai-plan/status` 返回 `{ runtime: 'node', supported: false }`，前端据此隐藏入口，消除默认部署打开 Gemini 详情页弹 404 `not_found` 的问题。
- **Codex 调度复核与单账号过载告警（Rust + Node + Web + PG 038）**：
  - **定期带外复核 Codex `quota_exhausted` 长冷却并按新样本解除**（#4190）：新增 `src/lib/scheduler/quota-cooldown-revalidation.mjs` 及 `routing.quota_cooldown_revalidation` 热配置，仅对 `codex_vm` 未到期非永久 `quota_exhausted` 罚单串行执行只读 `queryOpenaiQuota` 探测，满足 5 重防卫条件（最小时长、剩余时长、晚于罚单的新快照、5h/7d 均未满、二次核对罚单未变及 `unrested` 确认）后解冻，并带退避与轮转防空转。
  - **GPT 单账号上游过载频次告警**（#3846）：新增 PG 迁移 `038_codex_overload_window_notx.sql`，支持 Rust `CodexOAuth` 与 Node Codex 转发跨路径按稳定账号归因统计明确发往上游的结构化过载错误（支持关闭请求日志时的最小记账），在「设置 → 通知 → GPT 单账号上游过载」（默认关闭，默认 5 分钟 5 次）提供滑窗告警。
- **面板与运维部署（Node + Web + Blue-Green）**：
  - **席位分母对齐内核实时席位簿，并发饱和改报 `concurrency_full`**（#4167）：`panel-api.mjs` 优先使用内核实时 `seats_max`（保留家族模式 `limits.seats` 上限），池/环境并发打满时改报 `concurrency_full`（「并发满」，slot 级受限），不再与 `seats_full` 混淆。
  - **蓝绿切换校验 HAProxy 拒绝响应**（#4259）：`deploy/bluegreen/bg-deploy.sh` 检查 `set server` 返回文本是否非空（解决 `socat` 返回码 0 但 HAProxy 返回 `No such server.` 仍切流并停旧实例的问题），连续失败 5 次以退出码 3 中止并保活旧实例，补充 `test/deploy/test_bluegreen_cutover.py`。
- **验证与未验证项**：上述 16 个 PR 均已在各自最新基线验收后合入 `origin/dev`（`30f432614`），`origin/dev` 推送 CI run `49359918185`（`2c76d3c64`：`changes`/`rust`/`ci` 全绿）与 `49360213917`（`30f432614`：`changes`/`web`/`ci` 全绿）全部通过。各 PR 自带实测汇总：`#4251` 通过 Rust 1.98 `fmt`/`clippy`/`check`、`scheduler-core` 240/240、release 构建、`check-contracts`/`check-data-ownership`/`check-surfaces`、`route-ownership/ci.sh`（PG18+Redis+PG 037）及 `cli-replay` L0–L4（`node` 14/14、`rust` 8/8 + 24/24 + 重启隔离恢复）；`#4250` 通过 `py_compile`、Gemini 隔离测试 98/98、`test:ci` 90/90、`test:contracts`、Web 41/41 + 构建 + 实机浏览器验收及 `CRAGGemini 0.6.38` 10 并发实跑；`#4189`/`#4186` 通过 Rust `fmt`/`clippy` 与 `gateway-upstream` 集成回归；`#4167` 通过 `schedule-state-concurrency-full` + `pool-member-two-state` + 关联单测 34/34 及 Web 1806/1806；`#4190` 通过 22/22 单测、14/14 变异手破、隔离 PG18 6/6 及实机端到端解冻实跑；`#4254` 通过 16/16 Node 单测与 Web `gemini-environments` 20/20；`#4259` 通过 `bash -n` 与 `test_bluegreen_cutover.py`；`#4255`/`#4256`/`#4257` 各自通过 Rust 1.98 `fmt`/`clippy` 与 `gateway-upstream` 244/244 + 1 Redis ignored 用例；`#4258` 通过 `gateway-platform` + `gateway-proto` 246/246；`#3846` 通过 Rust 1.98 `gateway-upstream` 244+13 集成、PG18 `037`→`038` 迁移实测与 `notify-account-overload` 9/9 及 Linux CI `49344290660`；`#4261` 通过 Rust 4 crate 320/320 与 `gateway-upstream` 260/260；`#4219` 通过 Rust 4 crate 561/561 及 Linux CI `49344787482`；`#4262` 通过 Prettier/ESLint、`vitest` 39/39、Web 构建及实机浏览器验证。**未验证**：发版切版提交尚未在生产机 `ph24`/`dididi`/`claudeify` 实槽全量部署回放；多架构控制面镜像与全套发布资产将在后续 `dev → main` 合并并打 `v2.0.207` tag 后由 `release.yml` 流水线构建并校验。

## 2.0.206 — 2026-12-15 · 修复超长对话拒答指纹截断误封与商用文案（#4236）、local-agent 前置 reminder fp3 与 Agent SDK web_search 身份校验双端对齐（#4241/#4248）、SessionGate 不合格溢出保留原会话 FIFO 等待（#4240）、Rust 网关 thinking/inline-tools/零思考 Gemini SSE 协议修复（#4238/#4239/#4245）、strict_pool Google AI Plan 503 可操作提示（#4249）及 Node MCP 配对无变化不重试（#4237）

本版按 `dev → main` 正式发版，打包 `v2.0.205` 之后合入 `origin/dev`（`dbdcafb44`）的全部 9 个修复 PR（`#4249`、`#4245`、`#4237`、`#4238`、`#4239`、`#4240`、`#4248`、`#4241`、`#4236`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本 `scripts/gemini*.py`；直接升级控制面镜像至 `v2.0.206` 即可生效。**⚠️ 存量 `#4165` 误封人工清理提醒**：若线上已存在 `#4165` 历史空 preview 拒答误封记录（未做批量迁移，以避免误删合法纯附件或清洗后仅剩提醒的请求），请维护者按 [`docs/RISK.md`](docs/RISK.md) 通过风险审计记录核对原请求、指纹与封禁来源，在确认误命中后逐条删除对应拒答指纹并解封设备或会话。

- **风控 / 拒答指纹与商用文案（Rust + Node，#4236，Fixes #4165）**：
  - **Node 兼容入口保留用户文本与写入/查找护栏**：`src/lib/protocol/intercept-gate.mjs`（`windowMessageArray`）为最近最多 4 轮含文本的用户轮次各预留 `2,048` 字符预算（`TAIL_WINDOW_USER_TURN_RESERVE`），防止长助手历史耗尽 32 KiB 尾窗；`src/lib/core/distill-detect.mjs`（`extractPrompt`）与 `src/lib/core/refusal-guard.mjs`（`refusalFingerprint`、`matchStoredRefusal`）在超大投影裁剪后无剩余用户文本时跳过指纹写入与查找，避免不同对话退化为同一拒答指纹。
  - **Rust 网关独立原始用户正文查找**：`scheduler/crates/gateway-risk/src/minhash.rs` 新增 `refusal_user_text` 从原请求提取有界（≤ 8 KiB）纯文本用户输入（跳过非文本、`functionResponse` 与 `thought: true`），`pre_dispatch.rs`（`PreDispatchInput::refusal_text`）及 `gateway-upstream`/`gateway-bin` 接入后，Stage 4 拒答查找不再复用截断的共享 `messages_tail_text`，当用户正文为空或超出 8 KiB 时跳过指纹查找（会话与设备封禁仍单独检查）。
  - **按协议区分拒答/封禁文案**：`src/lib/core/errors.mjs`、`refusal-guard.mjs`、`handle-protocol.mjs`、`handle-codex.mjs` 与 Rust `pre_dispatch.rs`（`refusal_copy_for_protocol`）及 `unified.rs` 按请求协议与模型切换 `Anthropic` / `OpenAI` / 通用上游提示文案，避免 GPT/Codex 请求返回 Anthropic 文案。
  - **补充文档与单测**：更新 `docs/RISK.md` 查证据与历史空预览人工清理指引，回归覆盖 `test/unit/relay-device-id-trust.test.mjs` 与 `gateway-risk`。
- **身份校验双端对齐（Rust + Node）**：
  - **Desktop `local-agent` `fp3` 核对前置完整 `<system-reminder>` 块**（#4241，Fixes #3920）：`src/lib/identity/official-cc-verifier.mjs`（`verifyBillingHeader` / `candidateFirstUserTexts`）与 `scheduler/crates/gateway-proto/src/inbound.rs`（`verify_billing_header` / `candidate_first_user_texts`）仅当 `entrypoint` 为 `local-agent` 时，将首条 `user` 消息开头连续完整的 `<system-reminder>` 块按原文追加为 `fp3` 候选，保留其他入口规则与共享黄金夹具一致性。
  - **放行带 `agent-sdk/` UA 的 Agent SDK `web_search` 辅助请求**（#4248，Fixes #4038，Fixes #4113）：Node `official-cc-verifier.mjs`（`hasAllowedSideQueryIdentity` / `hasAgentSdkUa`）与 Rust `inbound.rs`（`has_allowed_side_query_identity` / `has_agent_sdk_ua`）同步扩展 side-query 身份校验，仅在 `User-Agent` 同时满足 `STRICT_CLAUDE_CLI_UA_RE` 与 `DESKTOP_AGENT_SDK_RE`（`agent-sdk/<semver>`）时认可 `"You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."`，维持既有 `billing` 头与单 `web_search_\d+` / `WebFetch` 形状门禁（无 UA 上下文的 `is_official_auxiliary_request(body, None)` 不放行）。
- **调度内核（Rust）**：
  - **`SessionGate` 溢出遇不合格节点或运行期 `PoolExhausted` 时保留原会话 FIFO 等待**（#4240，Fixes #4164）：`scheduler/crates/scheduler-core/src/engine.rs` 中 `select_gate_overflow_node` 改用 `admission::request_matches_static_node` 校验静态模型资格，避免不可接模型的备用节点触发溢出分流；`acquire_inner` 在溢出分流时克隆请求（仅在 `overflow_req` 排除持锁节点），当溢出遇到 `PoolExhausted` 时不再直接提前返回 `SessionQueueTimeout`，而是按剩余 `gate_deadline` 预算回到原会话 FIFO 排队并保留原排除条件。回归测试合并入 `scheduler/crates/scheduler-core/tests/session_gate_tests.rs`。
- **网关协议与出站组装（Rust）**：
  - **`thinking` 未激活时剔除 `clear_thinking_*` 编辑**（#4238，Fixes #4036）：`scheduler/crates/gateway-platform/src/cc_native.rs` 在 `CcNativeBuilder::fill` 中，当 `!thinking_active`（如无签名助手轮导致出站省略 `thinking`）时过滤掉 `context_management.edits` 中 `type` 以 `clear_thinking_` 开头的条目，保留其他合法编辑（如 `compact_20260112`），编辑列表为空时省略 `context_management`。
  - **为出站内联工具定义声明 `inline-tools-2026-09-15` Beta**（#4239，Fixes #4022）：`scheduler/crates/gateway-platform/src/cc_native.rs` 在最终出站 `messages` 仍包含 `tool_addition`（`tool.type == "tool_definition"`）且未被 `sticky_rejected_betas` 拒收时追加 `inline-tools-2026-09-15`（CRAG `origin/main` `071e204` 只读核对已具备同类合成，无需重复）。
  - **零思考 Gemini 纯文本 SSE 不再输出尾随空 `thinking` 块**（#4245，Fixes #4159）：`scheduler/crates/gateway-proto/src/wire/anthropic.rs` 为 `AnthropicStreamEncoder` 新增 `has_thinking_content` 与 `pending_gemini_thought_signature`，对零思考且尚未出现 `tool_use` 时收到的 `FlatStreamEvent::TextSignature` 先暂存签名；若回合直接 `Stop` 结束则丢弃暂存签名、正常以 `text` 块收尾（防止 `claude -p` / Agent SDK 取最后内容块得到空串），若后续出现 `ToolCallStart` 则在 `tool_use` 前优先使用其自身签名或刷出暂存签名保持块索引连续；`gemini_native.rs` 补充对应回归断言，Node `src/lib/protocol/gemini-convert.mjs` 只读核对无同类尾随空 `thinking` 块问题。
- **Google AI Plan 提示与前端（Rust + Web）**：
  - **明确 `strict_pool` + `/v1/google-ai-plan` 503 提示与独立账号调度范围**（#4249，Refs #4162）：`scheduler/crates/gateway-bin/src/google_ai_plan_routes.rs` 新增 `strict_pool_google_ai_plan_exhausted_hint` 并接入 `proxy.rs` 统一 HTTP 调度失败路径与原生 Interactions `schedule_unavailable` 出口，在显式 `google-ai-plan` + `strict_pool` + 非并发独占 `PoolExhausted` + 非内置虚拟池 + 评估池内无就绪 `GeminiEnv`（CRAGGemini）Google AI Plan 成员且存在就绪独立 Google AI Plan 账号时，保留 HTTP 503 与原错误码并将消息补充为可操作指引；`web/src/features/settings/google-ai-plan-section.tsx` 同步补充独立账号仅参与内置虚拟池调度的说明，新增 `google_ai_plan_e2e.rs` 与 `gemini-config-pane.test.tsx` 回归断言。
- **Node 池修复**：
  - **修复 MCP 工具配对并禁止无实质改动的重试**（#4237，Fixes #4183）：`src/lib/protocol/request-rectifier.mjs` 新增 `dropUnpairedMcpToolUses`，在 `rectifyUnofficialRequestForRetry` 中移除同一助手轮内缺少对应 `mcp_tool_result` 的 `mcp_tool_use` 及无主同 ID 结果（保留匹配 `server_tool_use` 的结果，空内容回退占位块）；`src/lib/pool/failover-runner.mjs` 在 `policy.reason === 'tool_pair_repairable'` 时通过 `isDeepStrictEqual(nextBody, requestBody)` 拦截未改变请求体的无效重试、直接返回原错误（只读核对 Rust 网关未见同类 400 工具配对修复分类）。回归用例合并入 `test/unit/slot-degraded-recovery.test.mjs`。
- **验证与未验证项**：上述 9 个 PR 均已在各自最新 `origin/dev` 基线复验与手破验证后合入 `origin/dev`（`dbdcafb44`），`origin/dev` `dbdcafb44` 推送 CI run `49329175919` 中 `changes`、`rust`、`backend`、`ci` 均全绿通过（`arm64-native-cli`、`pg-redis-integration`、`web`、`go` 因本次提交路径过滤跳过）。各 PR 自带实测汇总：`#4236` 通过 WSL Node `test:unit` 关联 3 文件 87/87、`test:ci` 90/90、`test:contracts` 12/12、`test:db` 66 passed / 1 skipped（双 Redis 未启）、`gateway-risk` 50/50（44 单测 + 6 集成）、`gateway-bin` check / fmt / clippy（原基线）及 Node/Rust 5 项手破；`#4241` 通过 `official-cc-*` 52/52、`test:ci` 90/90、`test:contracts` 12/12、`gateway-proto` 147/147、原基线 `cargo test --workspace` 1147/1147 与 Node/Rust `cli-replay` 对照表；`#4248` 通过 `official-cc-bootstrap` + `official-cc-desktop-local-agent`（33/33 + 7/7）、`test:ci` 90/90、`test:contracts` 12/12、`gateway-proto` 146/146 及双端手破；`#4240` 通过 `scheduler-core` 242/242（含 SessionGate 28 条）及双项手破；`#4239` 通过 `gateway-platform` 98/98 及手破；`#4238` 通过 `gateway-platform` 97/97 及手破；`#4245` 通过 PR CI（`changes`/`rust`/`ci`）、`gateway-proto` 145/145、`gateway-platform` 96/96、`gateway-upstream --lib` 243/243 及 2 项手破；`#4249` 通过 `gateway-bin --lib --bins` 58/58、`google_ai_plan_e2e` 7/7、Web `test:ci` 58/58、`gemini-config-pane` + `gemini-environments` 31/31、`tsc -b`、`vite build`、改动文件 ESLint/Prettier 与双端手破；`#4237` 通过 `slot-degraded-recovery` 等 3 文件 44/44、`test:ci` 90/90、`test:contracts` 12/12 及双项手破。无新增 PostgreSQL 迁移，`deploy/payload.json`、`docker/` 与 `scripts/gemini*.py` 零改动。**未验证**：发版切版提交尚未在生产机 `ph24` 实槽部署或以真实上游/外部客户端会话（如未脱敏的报告者原始入站记录、真实 VS Code/Google OAuth 上游、双 Redis 状态库 DB 用例）实跑回放；多架构控制面镜像与全套发布资产将在后续 `dev → main` 合并并打 tag 后由 `release.yml` 流水线构建并校验。

## 2.0.205 — 2026-12-14 · 钉选 CRAG 6.0.24 根治 `#3924` `messages.1` 400 与 `crag#103` `cc_prev_req`（#4243）、6 项 `cli-replay` 出站 0 Diff 修复（#4235）及 Gemini 生图空结果 fail-closed / MIME 保真 / Responses SSE 纯图追踪（#4242）

本版按 `dev → main` 正式发版，打包 `v2.0.204` 之后合入 `origin/dev`（`d6a25a836`）的全部 3 个修复 PR（`#4235`、`#4242`、`#4243`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `docker/` 与宿主机脚本 `scripts/gemini*.py`；`deploy/payload.json` 将 `crag_release` 升级为已双渠道上线（GitHub Prerelease & CF R2）的 `payload-2026.12.14-crag-6.0.24`（零密钥轮换），升级控制面镜像至 `v2.0.205` 后按需将 CRAG 槽位内核更新至 `6.0.24` 以根治生产 `#3924` `messages.1` 400 与 `crag#103` `cc_prev_req`。

- **CRAG 内核钉选（P0）**：
  - **钉选 CRAG `6.0.24`，根治 `#3924` `messages.1` 400 与 `crag#103` `cc_prev_req`**（#4243，Closes #3924）：同步 `deploy/payload.json`、`src/lib/admin/kernel-catalog.mjs`、`scripts/protocol-baseline/golden/cc-2.1.337-crag-6.0.17-baseline.json` 与 `scheduler/crates/gateway-proto/src/tests.rs` 至 `payload-2026.12.14-crag-6.0.24`（`crag-v2`、`crag-v2.payload.enc`、`manifest.json` 与 `crag-v2-licensed-amd64.tar.gz` 均按权威 Size/SHA-256 锁定），保留 `6.0.23` 作为可选回滚条目；`crag_authorization` 公钥、Payload 密钥与 Claude Code `2.1.337` 基线均零轮换。
- **网关出站保真与 WAF 净化（Rust + Node，#4235，6 项 `cli-replay` 出站 0 Diff 修复）**：
  - **Diff A1（Anthropic `official` 预设默认 4 块 `system[]`）**：`scheduler/crates/gateway-platform/src/cc_native.rs` 为 `persona_preset=official` 默认启用完整 4 块 CC 2.1.337 `system[]` 与 5.x `# Environment`（与 `-strict-v337` 对齐，同时尊重显式 `routing.compatibility` 关闭项）。
  - **Diff A3（近似 CC `# Doing tasks` 段落语料扩充）**：`scheduler/crates/gateway-proto/src/body_prep.rs` 扩充经典 `# Doing tasks` 标准语料，使改写浓缩后的近似 `# Doing tasks` 段落稳定超过 4-gram 阈值并被整段剥离，同时保留自定义段落、代码围栏与幂等性。
  - **Diff A4（Anthropic WAF 补齐 `T3 Code`）**：`scheduler/crates/gateway-sanitize/src/anthropic.rs` 与 `src/lib/protocol/anthropic-brand-sanitizer.mjs` 同步新增 `t3[ \t_-]?code`（`T3 Code`/`t3-code`/`t3_code`）词边界规则，统一自然替换为 `Claude Code`（保留标识符如 `my_t3_code` 与行内代码）。
  - **Diff A5（`role:"user"` 尾随 `<total_tokens>` 剥离与缓存断点无损回挂，#4195）**：`scheduler/crates/gateway-proto/src/body_prep.rs` 与 `cc_native.rs` 在 fixed-official 模式下剥离 `role:"user"` 内容数组中的独立尾随 `<total_tokens>... tokens left</total_tokens>` 块，并将其 `cache_control`（含 `ttl`）无损回挂至前一个可缓存块（如 `tool_result`），与既有 `role:"system"` 覆盖齐平。
  - **Diff G1（Gemini WAF 词表补齐）**：`scheduler/crates/gateway-sanitize/src/gemini_waf.rs` 在 `system` 与 `tools[].description` 净化中补齐 `CodeBuddy`、`T3 Code`（`t3[ \t_-]?code`）、非身份段 `Trae` 与中文编程 Harness（`通义灵码` 等），保持代码围栏保护与幂等性。
  - **Diff G2（`GoogleAiPlan` 接入 Gemini WAF 与工具桥接）**：`scheduler/crates/gateway-upstream/src/unified.rs` 与 `gemini_waf.rs` 将 `TargetChannel::GoogleAiPlan` 纳入 `GeminiWafPreSanitizer`（Interactions 安全配置：保留首段 `system_instruction`、`thought.signature` 与 64B 工具名桥接），同时维持 `TargetChannel::ApiDirect(WireProtocol::Gemini)` 100% 硬豁免。
- **Gemini 生图与 Responses SSE（Node 控制面，#4242）**：
  - **空图像响应 fail-closed 并可故障转移**：`src/lib/gemini/direct-client.mjs` 与 `src/lib/gemini/scheduler.mjs` 将缺少有效 `b64_json`/`url` 的 HTTP 200 生图响应拒绝为可转移的 `502 gemini_inference_invalid_output`。
  - **逐行 MIME 与 `output_format` 保真**：`src/lib/protocol/image-model-bridge.mjs` 与 `src/lib/protocol/gemini-convert.mjs` 保留上游 `row.mime_type`（如 `gemini-nano-banana-3` 的 `image/jpeg`）于 Chat Markdown data URI 与 OpenAI Responses `image_generation_call` 的 `output_format`（`jpeg`/`webp`/`png`），并避免 `response.output_item.added` 携带冗余 `result`。
  - **Responses SSE 透传纯图追踪与路由补齐**：`scheduler.mjs` 在 `consumePassthroughStreamResponse` 中识别 `image_generation_call`（避免纯图流误报 `empty_upstream_stream`）；`src/lib/gemini/handle-images.mjs` 直接匹配 `gemini-nano-banana-*` 路由；回归测试合并入 `test/unit/gemini-images-failover.test.mjs`。
- **验证与未验证项**：上述 3 个 PR 均已各自验收并通过 GitHub Actions CI 后合入 `origin/dev`（`d6a25a836`）。`#4243` 完成 GitHub Prerelease 14 项资产核验、WSL 实拉 `fetch-payload.mjs --check` 29/29、`kernel-catalog` + `install-payload` 56/56、`test:contracts` 3/3、`test:ci`（PG18+Redis8）6/6、`gateway-proto` 145/145 及三项手破验证（payload tarball sha256、`crag-v2` sha256、黄金基线 `crag_version` 均真 FAIL 并恢复 PASS），PR CI 全绿；`#4235` 通过 WSL Rust 全工作区 1152/1152、Node `panel-acl` / `test:contracts` / `test:ci`、6/6 手破验证与 `cli-replay` 实机回放（`verify-crag-v6.mjs --strict-v337` 及 Anthropic/Gemini 审计套件全项 0 Diff）；`#4242` 通过 Biome、生图单测、`test:contracts` 3/3 与 `test:ci` 6/6。无新增 PostgreSQL 迁移。**未验证**：发版切版提交尚未在生产机实槽部署回放；多架构控制面镜像与全套发布资产由 `release.yml` 流水线构建并校验。

## 2.0.204 — 2026-12-14 · 修复 Gemini 生图忽略 SSOT 故障转移策略（#4231）、PgSyncDb 多语句 exec 失败后事务状态失步（#4232）、混合池排队唤醒跨原生模型族派单（#4185）、Gemini 预热期 infer-target 与死 legacy_sock 回退（#4187）、共享 Codex 发送前未注册账号 404 不转移（#4188）、Gemini 协议保真（#4218）、Claude Desktop 3P local-agent 子代理误拦截（#4178）与共享 Codex reconcile 残留 socket/忙槽整批放弃（#4197）

本版按 `dev → main` 正式发版，打包 `v2.0.203` 之后合入 `origin/dev`（`64599a39a`）的 8 个修复 PR（`#4231`、`#4232`、`#4185`、`#4187`、`#4188`、`#4218`、`#4178`、`#4197`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本 `scripts/gemini*.py`；直接升级控制面镜像至 `v2.0.204` 即可生效，无需改配置。

- **Gemini（Node 控制面）**：
  - **生图路由遵循 SSOT 故障转移策略**（#4231）：`src/lib/gemini/scheduler.mjs` 的 `scheduler.images`（`/v1/images/generations`、`/v1/images/edits`）不再用影子判定 `!NON_RETRYABLE_GEMINI_CODES.has(code)` 忽略已算出的 `classifyGeminiFailure` 结果，改为与主 chat/responses 路径一致的 `explicitFailoverAllowed` / `explicitFailoverBlocked` / `shouldContinue(classifiedPolicy)` / `FAILOVER_ERRORS` 与上游 429 防级联判定；账号缺少专用生图模型授权时返回的 `failoverable: true` `404 gemini_model_unavailable` 会转移到池内其他健康账号，而不是整单失败。新增 `test/unit/gemini-images-failover.test.mjs`（4 例）。
- **PostgreSQL 同步通道**：
  - **PgSyncDb 多语句 `exec` 失败后事务状态保持同步**（#4232，拆自 `#3347`，Co-authored-by `Niutopia`）：`src/lib/db/pg/pg-sync-worker.mjs` 在同一次 `exec` 内自行开启的事务出错时回滚并释放连接，成功/失败均回报 `inTransaction` 与已提交/事务内语句，并识别 `BEGIN|COMMIT|END [TRANSACTION|WORK]` 各写法；`src/lib/db/pg/pg-sync-db.mjs` 在 `COMMIT` 失败时清空缓冲的失效表，并按 worker 回报同步 `isTransaction` 与缓存失效通知。修复中途语句失败后连接停留在 aborted 状态、此后该 `PgSyncDb` 全部调用报 `25P02` 直到进程重启的问题。补充 `pg-sync-db-rpc.test.mjs` mock 用例与 `pg-integration.test.mjs` 真实 PG18 用例。
- **调度内核（Rust）**：
  - **混合池排队唤醒强制原生模型族闸门**（#4185）：`scheduler/crates/scheduler-core/src/admission.rs` 的 `request_matches_static_node` 在 `provider_scope = mixed` 池 `PoolFullQueueWake` 交接时也校验 `native_node_matches_request`，避免 `supported_models` 为空时释放的 `CodexVm` / `GeminiEnv` / `CragVm` 槽唤醒不兼容模型族的排队请求；新增 `mixed_pool_full_queue_wake_never_dispatches_across_native_model_families`。
- **网关（Rust `kin-gateway`）**：
  - **等待预热中的 Gemini `infer-target` 并避免拨死 `legacy_sock`**（#4187）：`scheduler/crates/gateway-upstream/src/craggemini_client.rs` 将 `/infer-target` 返回 `200 {"direct":false,"reason":"warming"|"starting"|"draining"}` 与 `409/503 gemini_operation_busy` 视为 `MaintenanceDraining` 并在启动/重载窗口内轮询等待；宿主托管 `gemini_env` 的 direct-root 目录存在而 `data/run/craggemini.sock` 不存在时进入维护等待，不再拨不存在的 legacy socket。
  - **共享 Codex 发送前未注册账号 404 触发故障转移**（#4188）：`scheduler/crates/gateway-upstream/src/codex_uds.rs` 的 `dispatch_responses` / `dispatch_account_op` 在共享 ABI2 Codex 守护进程返回 `404 account_not_found|account_unknown` 且 `x-kin-upstream-sent: 0` 时，淘汰陈旧 generation 缓存、限时等待后复探 `/internal/v1/accounts` 一次，仍未注册则返回发送前 `Connect` 错误交由 `FailoverRunner` 转移到已注册槽；`x-kin-upstream-sent: 1` 的上游 404 仍原样透传。
  - **Gemini 协议保真四项**（#4218）：`GeminiCrag` 合作伙伴模型（`anti-claude-*`）改发 `thinkingLevel`（`none`/`low`/`medium`/`high`/`xhigh`/`max`）而非 `thinkingBudget`；Gemini 4 模型（`gemini-4-neon`、`gemini-4-hydrogen`）在 `GeminiNativeBuilder` 与 `GeminiApiDirectBuilder` 中保留 `xhigh` 不再降为 `high`；`GeminiWireParser` 在 `allowedFunctionNames` 仅 1 个时保留 `AUTO`/`VALIDATED` 可选语义（`ToolChoice::Allowed`），不再变成强制调用；`GeminiApiDirectBuilder` 对函数声明参数 schema 应用 `sanitize_gemini_schema`（剥离 `$schema`、`additionalProperties` 等），避免 Generative Language API 400。
- **身份校验（Rust + Node 双端）**：
  - **放行正版 Claude Desktop 3P local-agent 子代理**（#4178，承接 `#4143`）：`scheduler/crates/gateway-proto/src/inbound.rs` 的 `is_verified_direct_cowork_local_agent` 与 `src/lib/identity/official-cc-verifier.mjs` 的 `isVerifiedDirectCoworkLocalAgent` 在保持原有严格前置约束（桌面头均缺失、UA 含 `local-agent` + `agent-sdk/<ver>`、billing header 合法且 `cch != 00000`、`metadata.user_id` 合法、`system[1]` 官方身份前缀）的前提下，额外放行 `system[0]` 带 `cc_is_subagent=true`、`system[2]` 命中官方子代理前缀且工具全为官方集的子代理请求，修复其被误判为 `clone:omp_local_agent`；伪造 `system[2]`、缺 `agent-sdk/`、半缺失桌面头或混入非官方工具仍 fail-closed。
- **Codex 共享内核（Node 控制面）**：
  - **共享 reconcile 清理死 per-slot socket 并跳过忙槽**（#4197）：`src/lib/transport/codex-kernel-supervisor.mjs` 中 `ensurePerSlotStoppedBeforeShared` 与 `stopPerSlotCodexKernel` 对无监听者的残留 `codex-kernel.sock`（`ENOENT`/`ECONNREFUSED`/`ENOTSOCK`）直接 CAS 清除；`reconcileSharedCodexAccounts` 由"一票否决整批 `per_slot_busy`"改为跳过无法排空的槽（已注册 busy 槽仍保留在整集替换提交集中，未注册者列入 `skipped`），`src/server.mjs` 开机日志对 skipped 槽追加警告。修复控制面重启后整批账号注册被放弃、全池 Codex 请求 `404 account_unknown` 直到人工重跑 reconcile 的问题。新增 `test/unit/codex-shared-reconcile-busy.test.mjs`（4 例）。
- **验证与未验证项**：上述 8 个 PR 均已各自验收后合入 `origin/dev`（`64599a39a`），`origin/dev` `64599a39a` 的 `dev` push CI run `49302436458` 全绿。各 PR 自带验收：`#4231` 新单测 4/4（修复前 2/4 红）与 `check-contracts` 通过；`#4232` mock 与真实 PG18 用例通过且两源文件分别手破复现（含 `25P02`）；`#4185`/`#4187`/`#4188` 均新增回归单测并通过 `cargo fmt --check`、`clippy -D warnings` 与对应 crate 测试；`#4218` `gateway-proto`/`gateway-platform` 测试通过；`#4178` `gateway-proto` 138/138 与 Node 6/6；`#4197` 新单测 4/4、全量隔离单测与 dev 基线失败清单一致、回退手破复现事故形态，并已在生产 `v2.0.195` 热补丁重启实跑（`accounts=52/52`，重启后 10 分钟 109 发 0 个 `account_unknown`）。`deploy/payload.json` 与 `v2.0.203` 逐字节一致，无新增 PostgreSQL 迁移。**未验证**：发版切版提交尚未在生产宿主机实槽回放；`#4232` 未覆盖真实生产流量下的多语句脚本路径；多架构控制面镜像与全套发布资产由 `release.yml` 流水线构建并校验。

## 2.0.203 — 2026-12-14 · 修复第三方 system 提示词与提醒块前置触发上游拦截（#4225，Fixes #4184）：第三方 system/提醒块移至用户正文下方、4-gram 整段移除近似 CC 提示词与身份，并扩充 Rust/Node Anthropic WAF 厂牌词表与分类自然替换

本版按 `dev → main` 正式发版，打包 `v2.0.202` 之后合入 `origin/dev`（`0e5a63544`）的修复 PR `#4225`（解决 issue `#4184` 根因）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本，未改动 `refusal_guard` 既有封禁策略；直接升级控制面镜像至 `v2.0.203` 即可生效。

- **第三方 `system` 与提醒块移至用户正文下方并保持 KV-Cache 前缀一致**（#4225，Fixes #4184）：
  - `scheduler/crates/gateway-platform/src/cc_native.rs` 将 `StagedMessage::Conversation` 拆分为 `blocks` 与 `reminder_blocks`，所有 `user` 轮次（含跨轮合并与 OpenAI Chat/Responses/Gemini 单字符串前置 `<system-reminder>` 拼接）统一按 `[tool_result..., 用户正文..., 搬迁 system 提醒块..., 入站用户提醒块...]` 排布，保持 Turn 1 → Turn 2 `messages[0]` KV-Cache 前缀一致；`scheduler/crates/gateway-proto/src/body_prep.rs` 同步改为置于用户正文下方。
- **基于 4-gram 近似度整段移除近似 CC 提示词与身份声明**（#4225）：
  - 在 `scheduler/crates/gateway-proto/src/body_prep.rs` 新增代码围栏保护的 `strip_near_cc_prompts_and_identities` 与基于 4-gram Jaccard/containment 的 `is_near_official_cc_section`（内置 CC 2.1.241/2.1.337 权威语料），按 `# Heading`/空行段落级移除官方/近似 CC 段落、行首与内联 CC/SDK 身份句及 Cowork `<application_details>`，同时完整保留非官方自定义规则、`# Environment Variables`、代码围栏内容与 Explore/Compact 提示词，并接入 `wire/anthropic.rs`。
- **Rust 主线与 Node 面板预览 Anthropic WAF 厂牌词表扩充与类别自然替换**（#4225）：
  - 在 Rust `scheduler/crates/gateway-sanitize/src/anthropic.rs` 与 Node `src/lib/protocol/anthropic-brand-sanitizer.mjs` 扩充国内外主流编程 Harness/Agent 与厂商词表（覆盖 Hermes/Nous Research/OpenClaw/OpenCode/CodeBuddy/Trae/Cline/Roo Code/Windsurf 等），`claude` 模式下按类别自然替换为 Anthropic 厂牌三元组（Harness/CLI/IDE → `Claude Code`、模型名 → `Claude`、厂商 → `Anthropic`），并在受管轨道对明确 Harness 与 `Nous Research` 覆盖非疑问句规则；保留普通用户正文、Turn 2+ 历史、代码块、疑问句、`React Native Hermes engine`/`database cursor`/`Raspberry Pi`/`llama.cpp`/`百度 BD-09` 防误伤及官方 CC 透传/API 直连 100% 豁免。
- **验证与未验证项**：PR `#4225`（commit `0e5a63544`，PR CI run `49282097280` 与 `dev` CI run `49283228814` 全绿；含 Rust `cargo fmt`/`clippy`/`cargo test --workspace` 1145 passed、Node `test:contracts` 12/12、`test:ci` 6/6、`panel-route-coverage` 4/4 及 4/4 手破验收：`system_below_user`、`near_cc_shingle`、`anthropic_waf_rust`、`anthropic_waf_node` 全部精准触发 FAIL 并在恢复后 PASS）已合入 `origin/dev`（`0e5a63544`）；`deploy/payload.json` 与 `v2.0.202` 逐字节一致，无新增 PostgreSQL 迁移。**未验证**：发版切版提交尚未在生产机 `ph24`/`dididi` 实槽回放；多架构控制面镜像与全套发布资产由 `release.yml` 流水线构建并校验。

## 2.0.202 — 2026-12-14 · 恢复 Anthropic & Gemini 非官方工具三段式 `mcp__ext__*` 桥接（#4220、#4223），修复 Gemini `stickyKey` 绕过模型感知 `inboundIdentity` 导致跨模型工具批次 400 冲突（#4226）

本版按 `dev → main` 正式发版，打包 `v2.0.201` 之后合入 `origin/dev`（`1ec4b421e`）的 3 个修复 PR（`#4220`、`#4223`、`#4226`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本；直接升级控制面镜像至 `v2.0.202` 即可默认生效（`routing.compatibility.tool_name_rewrite` 默认 `true`，同时彻底消除原生 Gemini 路由跨模型同 prompt 下的 `stickyKey` / `outboundConversationId` 碰撞）。

- **非官方 Anthropic 工具三段式 `mcp__ext__*` 桥接与双端对齐**（#4220）：
  - **对齐 CC 2.1.337 真实抓包口径**：在 `scheduler/crates/gateway-proto/src/body_prep.rs` 恢复 `sanitize_mcp_ext_tool_name` 与 `wire_tool_name_with_spec`，除官方 Claude Code 内置工具（`official_builtin_names` 69 项）、Anthropic 原生 server tool 及合规三段式 `mcp__<server>__<tool>` 外，其余所有非官方工具统一桥接为 `mcp__ext__<sanitized_name>` 并在响应中无损还原为调用方原名。
  - **收口直通绕过与配置接入**：`scheduler/crates/gateway-sanitize/src/anthropic.rs` 接入 `routing.compatibility.tool_name_rewrite`（默认 `true`），移除直通绕过，同步更新 Node `anthropic-policy.mjs` 与 8 组 golden 向量。
- **Gemini 通道非 MCP 与第三方 Harness 工具三段式 `mcp__ext__*` 桥接**（#4223）：
  - 在 `scheduler/crates/gateway-sanitize/src/gemini_waf.rs`、`gateway-proto/src/body_prep.rs`、`wire/gemini.rs` 与 `gateway-upstream/src/unified.rs` 为 `GeminiCrag` 与 `GoogleAiPlan` 双通道补齐非 MCP / 第三方 Harness 工具的出站 `mcp__ext__*` 桥接与流式/非流式回包无损还原。
- **Gemini `stickyKey` 跨模型会话隔离修复**（#4226）：
  - 修复 `src/lib/gemini/routes.mjs` 在无显式会话头时绕过已含 `canonicalModel`/`systemFp`/`toolsFp` 的 SSOT `inboundIdentity.sessionId`，改用不含模型的 `:ch:` 内容指纹生成 `stickyKey`，导致 `scheduler.mjs:getConversationMemory` 在不同模型发送相同首轮 prompt 时复用前一个模型的 `outboundConversationId` 并覆盖同账号上另一模型的 parked `tool_use`（引发 `400 a tool batch requires exactly one result for each tool_use id`）。
  - 仅保留非 `:ch:` 显式会话键作为显式 `stickyKey`，其余优先采用 `sid:<inboundIdentity.sessionId>`，并在 `test/unit/gemini-host.test.mjs` 补充跨模型 `stickyKey` 隔离回归测试。
- **验证与未验证项**：PR `#4220`（head `226dca35d`）、PR `#4223`（`0c7656d95`）与 PR `#4226`（head `173b0fc53`，`changes`/`backend`/`ci` 全绿 + 手破复现通过）均已合入 `origin/dev`（`1ec4b421e`）；`deploy/payload.json` 与 `v2.0.201` 逐字节一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放；多架构控制面镜像与发布资产由 `release.yml` 流水线构建并校验。

## 2.0.201 — 2026-12-14 · 修复原生 Gemini 路由跨模型共享 `scheduler_session_id` 导致工具批次 400 冲突（#4212）

本版按 `dev → main` 正式发版，打包 `v2.0.200` 之后合入 `origin/dev`（`658183250`）的修复 PR `#4212`。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本；升级控制面镜像至 `v2.0.201` 即可消除原生 Gemini 路由不同模型共用同一 `scheduler_session_id` 引发的工具调用批次碰撞，配合 CF R2 已发布的 `CRAGGemini 0.6.35`（`payload-2026.12.14-gemini-0.6.35`）可完整修复 `400 a tool batch requires exactly one result for each tool_use id`。

- **原生 Gemini 路由跨模型会话隔离修复**（#4212）：
  - 修复 `src/lib/gemini/routes.mjs` 在 `supportsStream === true` 路径下 `requested` 为 `null`，向 `resolveSchedulerIdentity` 传入 `requestedModel: ""` 导致不同模型（如 `gemini-4-carbon`、`gemini-4-neon`、`gemini-4-hydrogen`）在相同首轮 prompt 下哈希为同一 `scheduler_session_id` 并相互覆盖 parked tool call 的问题。
  - 改为传入 `requestedModel: targetModel || requested?.model || ""`，并补充跨模型会话隔离回归单测（`test/unit/gemini-host.test.mjs`）。
- **验证与未验证项**：PR `#4212`（head `b1cdd8aa0`，CI run `49263974110`：`changes`、`backend`、`ci` 全绿，含本地 `test:ci` 6/6、`test:contracts` 3/3、Gemini 回归 66/66 及手破复现）已合入 `origin/dev`（`658183250`）；配套内核 `CRAGGemini 0.6.35`（`dofastted/antigravity-cli-proxy#72`/`#73`，`payload-2026.12.14-gemini-0.6.35`）已在 `rust:1.98-bookworm` 完成编译签名（`<= GLIBC_2.34`，零密钥轮换，已 `shred -u` 明文核心）并全量上传 CF R2。**未验证**：发版切版提交尚未在生产宿主机实槽回放；多架构镜像与全套发布资产由 `release.yml` 流水线构建并校验。

## 2.0.200 — 2026-12-14 · 修复 Rust 网关 OpenAI Chat/Responses 流式与非流式 `MediaOutput` 生图编码并对齐 Gemini 图像输出路由与 `image_generation` 工具映射（#4210），新增集群槽镜像构建 dangling 层清理防磁盘耗尽（#4209）

本版按 `dev → main` 正式发版，打包 `v2.0.199` 之后合入 `origin/dev`（`632b544ef`）的 2 个修复 PR（`#4209`、`#4210`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本 `scripts/gemini-host.py`；直接升级控制面镜像至 `v2.0.200` 即可生效（如需配合 OpenAI raw wire 原生生图 SSE 编码，宿主机 CRAGGemini 可同步升级至 `0.6.34`）。

- **Rust 网关 `MediaOutput` 编码与 Gemini 图像输出路由修复**（#4210）：
  - **OpenAI Chat Completions 图像编码**：`scheduler/crates/gateway-proto/src/wire/openai_chat.rs` 中 `OpenAiChatStreamEncoder` 与 `OpenAiChatResponseRenderer` 不再静默丢弃 `FlatStreamEvent::MediaOutput` / `FlatBlock::Media`，统一编码为 Markdown data URI（`![image](data:<mime>;base64,...)`）并与 Node SSOT 对齐。
  - **OpenAI Responses `image_generation_call` 规范对齐**：`scheduler/crates/gateway-proto/src/wire/openai_responses.rs` 中 `OpenAiResponsesStreamEncoder` 按 OpenAI Responses 规范依次发射 `response.output_item.added`（`status: "in_progress"`，不重复塞入 base64 `result`）→ `response.image_generation_call.completed` → `response.output_item.done`（携带完整 `result`）并写入 `response.completed.output`；`OpenAiResponsesResponseRenderer` 同步输出标准 `image_generation_call` 项。
  - **Gemini `image_generation` 工具映射与默认生图模型对齐**：`scheduler/crates/gateway-platform/src/gemini_native.rs` 与 `scheduler/crates/gateway-bin/src/p2_routes.rs` 将 OpenAI Responses `tools: [{"type": "image_generation"}]` 映射为 `generationConfig.responseModalities: ["TEXT", "IMAGE"]` 与 `imageConfig`（不泄漏至 Gemini `tools[]`），将 `nano-banana` 纳入非思考模型判定，并将默认图像模型与别名对齐为 `gemini-nano-banana-3`。
  - **Node 侧 Gemini 图像输出协议路由**：`src/lib/gemini/scheduler.mjs` 新增 `shouldUseGeminiWireForImageOutput`，对 OpenAI Chat/Responses 生图请求统一经 `gemini` wire 与 `gemini-convert.mjs` 编码标准输出。
- **集群槽镜像构建 dangling 层自动清理**（#4209）：
  - 在 `src/lib/cluster/docker-remote.mjs` 与 `src/lib/cluster/placement.mjs` 中，每个成功预热的 kernel 镜像即清理自身旧标签并执行 dangling-only prune；磁盘空间不足清理后至多重试一次，构建失败轮次结束时再次清理 dangling 层（不动其他仓库镜像、无 force 删除），防止失败构建持续占满节点磁盘。
- **验证与未验证项**：PR `#4209`（head `4ad2b3abe`：`node --check`、`cluster-slot-image-warm` 12/12、关联集群单测 10/10、`test:ci` 6/6、`test:contracts` 3/3 与手破验证均通过）与 PR `#4210`（head `4dab45ded`：`cargo fmt --check`、`gateway-proto` 142/142、`gateway-platform` 93/93、`p2_routes::tests::gemini_image_routing`、`cargo check --workspace`、`gemini-host.test.mjs` 与 `test:contracts` 均通过）均已验收合入 `origin/dev`（`632b544ef`）；`deploy/payload.json` 与 `v2.0.199` 逐字节一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放；多架构控制面镜像与发布资产由 `release.yml` 流水线构建并校验。

## 2.0.199 — 2026-12-14 · 修复固定官方模式剥离 `<total_tokens>` 样板块丢失尾部 `cache_control` 断点并建立 Node/Rust 双端断点守恒与尾部滚动守卫（#4202，Fixes #4195），补齐 Rust 网关 SSE 保活饿死与非流式 55s 超时保护（#4201）

本版按 `dev → main` 正式发版，打包 `v2.0.198` 之后合入 `origin/dev`（`89f665887`）的 3 个合并 PR（`#4201`、`#4202`、`#4204`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本，直接升级控制面镜像至 `v2.0.199` 即可生效。

- **Prompt Cache 断点守恒与尾部滚动覆盖双端加固**（#4202，Fixes #4195）：
  - **消除 `system[]` 迁入 `messages[0]` 静态假断点（对齐原生 CC 2.1.337 / CRAG 布局）**：固定官方模式（`official` / `official_full`）下，Node `dedupAndRelocateSystemForFixedOfficial()` 与 Rust `assemble_cc_messages()` 将调用方 `system[]` 文本包入 `<system-reminder>` 迁入 `messages[0]` 时不再复制其 `cache_control`（TTL 意图已由入站解析保留），释放消息区断点槽给滚动断点并避免 `m0` 僵尸断点欺骗下游兜底或引发 TTL 倒挂。
  - **块剥离断点守恒（Backward Carry-Over）**：Node 在 `third-party-system.mjs` 新增 `attachCarriedCacheControl()`，统一收口 `extractThirdPartySystemMessages()` → `placeSystemTextInHistory()` / `foldThirdPartyRoleSystemMessages()` / `relocateThirdPartySystem()`，剥离 `<total_tokens>N tokens left</total_tokens>`、空白块、billing/boilerplate 等样板块时将附着的 `cache_control`（剥离 `scope: "global"`）向前顺延至紧邻的最近可缓存非 `thinking` 块；Rust 在 `body_prep.rs` 对齐 standalone `<total_tokens>` 识别，并在 `cc_native.rs`（`StagedMessage::CarryBreakpoint`、`attach_carried_breakpoint_to_out_messages`）与 `crag_uds.rs`（`carry_system_cache_control_backward`）实现同等向前顺延转移。
  - **出站尾部覆盖终态守卫与预留预算对齐**：Node 在 `cache-ttl.mjs` 新增 `hasTailMessageBreakpoint()` 与 `ensureRollingMessageTailBreakpoint()`，接入 `crag-print-prompt.mjs`（`budgetCragV4TemplateCache`）、`outbound-attempt.mjs`（`fixedDirectSpec` / `shapedFallback`）、`cache-ttl.mjs`（`applyCacheBreakpoints`）与 `handle-protocol.mjs`（`renderApiAttemptBody`）；Rust 在 `apply_cc_2_1_337_rolling_cache_and_repair()` 中确保多轮对话尾部无断点时强制补打并按 `4 - reserved_gateway_system_breakpoints` 优先淘汰陈旧/注入断点，保障长对话跨轮前缀稳定与单调 TTL。
- **Rust 网关 SSE 保活饿死与非流式 55s 504 修复**（#4201）：
  - 在 `scheduler/crates/gateway-proto/src/{sse.rs,wire/anthropic.rs}` 与 `scheduler/crates/gateway-upstream/src/{unified.rs,failover.rs}` 细化下游有效输出计数与保活策略，仅在成功向下游发送非空数据后重置保活计时；Raw 与转换流按块状态为 Claude CLI 发送 `ping` 或 noop delta 并补齐 failover 保活；整合 `#4198` 的 `message_start` 顺序、实质进展超时与 `409`/`410` 处理，避免长思考期间约 127s 静默断连及非流式 55s 504。
- **合并历史基线同步**（#4204）：对齐 `main`/`dev` 合并基线（零文件变更），消除双 merge base 误报冲突。
- **验证与未验证项**：PR `#4201`（head `16286e733`：`changes`、`rust`、`ci` 全绿）、PR `#4202`（head `5bc738e82`：`changes`、`backend`、`rust`、`ci` 全绿，含本地 Node CLI replay 9/9 基线对照与 Rust `+1.86.0 check-gate` 1,125/1,125 通过及手破验证）与 PR `#4204`（head `83e68856e`，零文件变更基线对齐）均已验收合入 `origin/dev`（`89f665887`）；`deploy/payload.json` 与 `v2.0.198` 逐字节一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放；多架构控制面镜像与发布资产由 `release.yml` 流水线构建并校验。

## 2.0.198 — 2026-12-14 · P0 热修：修复非流式长响应 55s 误杀触发 409 冷却死循环、补齐 CRAG 终态 409/410 透传与流式保活饿死（#4198），支持 `gemini-nano-banana-3` 默认图像模型与 Responses SSE 规范（#4196）

本版按 `dev → main` 正式发版，打包 `v2.0.197` 之后合入 `origin/dev`（`916d25c81`）的 2 个修复 PR（`#4196`、`#4198`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json` 与 `docker/`；本版更新了宿主机脚本 `scripts/gemini-host.py`（#4196，将 `gemini-nano-banana-*` 纳入图像输出模型识别），启用宿主机 `vm2api-gemini` 的实例升级控制面后建议按需同步更新宿主机脚本；升级控制面镜像至 `v2.0.198` 即可修复非流式长对话 55s 中断与 `409 partial_provider_output_nonretryable` 连续重试风暴。

- **Rust 网关历史对话恢复 / 非流式 55s 误杀 / 409 透传 / 保活饿死热修**（#4198）：
  - **解除非流式长响应 55s 硬超时误杀**：在 `native_anthropic_nonstream_eligible` 与 `collect_full_response_from_upstream` 中增加 `sse_frame_is_substantive_progress` 判定——上游仅发 `message_start`/`ping` 时继续受 55s pre-commit deadline 约束，一旦收到实质内容帧后切换为按实质进展刷新的 `stream_idle_timeout_ms`（180s），并在进展后停滞超时返回 504 且 `retryable: false`，彻底消除长输出非流式请求被 55s 切断后触发 CRAG `409 partial_provider_output_nonretryable` 30s 冷却死循环的问题。
  - **CRAG 终态 `409` / `410` 透传对齐 Node SSOT**：在 `quota_headers.rs` 将 HTTP `409`/`410` 归类为 `ErrorClass::Client4xx`（0 重试、0 切号），并在 `unified.rs` 补齐 `x-should-retry: false`、`Retry-After`（优先上游头或 `details.retry_after_sec > 0`）、保留终态 409 `error.type` 与白名单 `error.details`，阻止客户端 SDK 5–7 次连续重试风暴。
  - **修复流式保活饿死与 `message_start` 乱序**：`SseStreamProcessor` 记录真实下发分片计数 `downstream_chunks_sent`，raw-SSE 与非 raw-SSE 两条流式泵均改为仅在真实向下游发送字节时才重置 `keepalive_interval`（避免缓冲 `compaction_delta` / 空 thinking 帧期间下游静默断连）；`AnthropicStreamEncoder::keepalive` 在已收到 `MessageStart` 且未发出 `message_start` 时先发 `message_start` 再发 `event: ping`。
- **Gemini `gemini-nano-banana-3` 默认图像模型与模型策略对齐**（#4196）：
  - 将 `DEFAULT_GEMINI_IMAGE_MODEL` 切换为 `gemini-nano-banana-3`（映射别名 `nano-banana-3`、`nano-banana-2 -> gemini-3.1-flash-image`），补齐 `gemini-model-policy.mjs` 种子与迁移（`storedSeedVersion < 7`）、`scripts/gemini-host.py` 图像输出模型正则、eligibility 恢复模型筛选排除 `nano-banana` 以及 Responses SSE 转换规范对齐。
- **验证与未验证项**：PR `#4198`（head `f05b8f89c`，CI run `49247384628`：`changes`、`rust`、`ci` 全绿，含 5 组手破验证）与 PR `#4196`（head `df6acc7b0`，CI run `49244451878`：`changes`、`backend`、`ci` 全绿）均已验收合入 `origin/dev`（`916d25c81`）；`deploy/payload.json` 与 `v2.0.197` 逐字节一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放；待 `release.yml` 构建完成后上线验证。

## 2.0.197 — 2026-12-14 · P0 热修：修复 Rust 网关启用 state Redis 时无 session Gemini 请求误报 `503 gemini_turn_state_unavailable`（#4191）

本版为 `v2.0.196` 的紧急 P0 修复版，按 `dev → main` 正式发版，包含 PR `#4191`。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`、`docker/` 与宿主机脚本，升级控制面镜像至 `v2.0.197` 即可恢复无 session Gemini 调用。

- **Rust 网关 Gemini 无 session 租约热修**（#4191）：
  - 修复 `v2.0.196`（#4172）放开 OAuth 账号级互斥后，无 `session` 请求向 `TurnPool::claim_scoped(Vec::new(), None)` 传入空 keys 列表，在启用 state Redis 的环境中被 `cache.gemini_turn_lease` 拒为 `None` 并返回 `503 Gemini turn unavailable`（`gemini_turn_state_unavailable`）的问题。
  - 在 `scheduler/crates/gateway-upstream/src/gemini_turn.rs` 新增无锁变体 `Lease::None` 对空 keys 短路跳过 Redis 租约与本地锁，完整保留无 session 请求的取消确认生命周期；带 `session` 请求继续严格走 Redis 共享租约与 fail-closed 保护。
- **验证与未验证项**：PR `#4191`（head `121285761`，CI run `49233970802`：`changes`、`rust`、`ci` 全绿）及手破验证（修复前新单测真实复现 503 `gemini_turn_state_unavailable`，修复后通过）均已验收；`deploy/payload.json` 与 `v2.0.196` 一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放，待 `release.yml` 构建完成后推送升级并实测恢复。

## 2.0.196 — 2026-12-14 · 恢复 Gemini / CRAGGemini OAuth 多并发与默认 10 并发（#4172）、Gemini WAF 国内外 Harness 与大厂牌全轨道清洗并统一替换为 Google/Gemini/Antigravity（#4169）

本版按 `dev → main` 正式发版，打包 `v2.0.195` 之后至 `origin/dev`（`25aac8959`）合入的两个紧急修复 PR（`#4169`、`#4172`）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`（沿用 `v2.0.195` 已核验载荷清单与 `geminiPublicKeyPin`）与 `docker/`；本版同步调整了宿主机脚本 `scripts/gemini-host.py` 的单账号默认并发上限为 `10`（仍支持面板/账号 `1–64` 自定义覆盖），启用宿主机 `vm2api-gemini` 的实例升级控制面后建议同步更新 `scripts/gemini-host.py` 并按需重启。

- **Gemini / CRAGGemini OAuth 并发恢复与默认并发收敛**（#4172）：
  - **解除单账号/同代理/同出口 IP 硬锁 1 并发**：移除调度器容量层对非 `api_key`（Antigravity OAuth）账号的硬编码 `: 1` 与面板有效并发钳制，Node 与 Rust 双端网关移除 `env`、`proxy`、`ip`、`principal` 全局 1 并发互斥锁，全面恢复单账号 `1–64` 自定义多并发及同代理/同出口 IP 跨账号并发能力。
  - **保留核心安全边界**：Node 与 Rust 网关继续保留「同一 `session` 串行租约」、取消未确认前的租约隔离保护，以及 `waf_sanitizer` 必开门控（关闭时返回不可 failover 的 `503 gemini_waf_required`）。
  - **统一默认并发为 `10`**：将后端路由配置、默认 `routing.json`、宿主机 `gemini-host.py`、调度器 fallback、Web 面板默认配置与文档中的默认单账号并发及会话上限统一调整为 `10`（显式自定义值继续生效）。
- **Gemini WAF 国内外 Harness 与大厂牌彻底清洗替换**（#4169）：
  - **全受管轨道零残留替换为 Google 厂牌**：扩充带词边界与防误伤规则的国内外主流 Coding Harness、大模型与厂商词表（覆盖字节 Trae/MarsCode/豆包/扣子/火山引擎、腾讯 CodeBuddy/WorkBuddy/混元、阿里 Qoder/通义灵码/Qwen Code/阿里云/百炼、百度 Comate/文心快码/ERNIE/千帆、月之暗面 Kimi CLI/Moonshot、DeepSeek、智谱 GLM/ChatGLM/CodeGeeX、MiniMax/海螺及主流国际 Harness），在 `system` 身份声明、`system` 普通规则、`<instructions>`/`<identity>` 锚点与 `tool description` 四个受管轨道彻底清零并统一替换为 `Antigravity` / `Gemini` / `Google`（129 厂牌 × 4 轨道 = 516 样本实测 0 残留、516/516 严格二次幂等）。
  - **不变量守卫**：保持 fenced/inline 代码块保护、常见技术词防误伤、`thought`/`thoughtSignature` 不可变、普通 `user` 对话业务事实保留，以及 Google API Key 直连通道（`target='gemini'`）零 `Antigravity` 泄漏。
- **验证与未验证项**：PR #4169（CI run `49211881722`）与 PR #4172（CI run `49213932656`，含 Node/Web/Python/Rust 全套门禁）均已全绿合入 `origin/dev`（`25aac8959`）；`deploy/payload.json` 与 `v2.0.195` 逐字节一致。**未验证**：发版切版提交尚未在生产宿主机实槽回放；多架构控制面镜像与全套发布资产由 `release.yml` 流水线构建并校验。

## 2.0.195 — 2026-12-14 · Agent Sessions 严格防跨槽重放（#4154）、Anthropic SSE/超时/RPM/缓存韧性加固（#4152）、`scheduler-core` 并发与时限防护（#4077）、Gemini 旁路拦截 UI 与强制更新无损恢复（#4151、#4150、#4145）、中转 Key `device_id_trust` 与 Claude Desktop 2.1.345 / Codex 并发展示（#4141、#4143、#4149）

本版按 `dev → main` 正式发版，打包 `v2.0.194` 之后至 `origin/dev`（`4fdead450`）合入的全部 9 个 PR（`#4145`、`#4150`、`#4149`、`#4141`、`#4143`、`#4077`、`#4152`、`#4151`、`#4154`）。**升级后需要做的事**：新增纯增量 PostgreSQL 迁移 `036_api_keys_device_id_trust.sql`（`ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS device_id_trust TEXT NOT NULL DEFAULT 'trusted'`，蓝绿兼容，控制面启动自动执行）；未改动 `deploy/payload.json`（沿用 `v2.0.194` 已核验载荷清单与 `geminiPublicKeyPin`）与 `docker/`；本版更新了宿主机脚本 `scripts/gemini-host.py` 与 `scripts/gemini-maintenance.py`（#4150、#4151），启用宿主机 `vm2api-gemini` 与 `vm2api-gemini-maintenance` 的实例升级控制面后请同步更新宿主机脚本并重启对应服务。

- **Rust 网关、调度器与协议韧性加固**：
  - **Rust Agent Sessions 严格 `x-crag-execution-phase: pre_execution` 校验与路径/JSON 规范化**（#4154，dofastted，接管 #4081）：拒绝重复 JSON 键、按 WHATWG 点段规则规范化 Agent Sessions 路由并强制 restore-in-progress 保护，并在本地 413 `body_too_large` 时保持槽位健康。**注意**：上游未回传 `x-crag-execution-phase: pre_execution` 时，非 2xx 响应不再盲目跨槽重放。
  - **Anthropic SSE pre-commit staging、超时传播、RAII RPM 回滚与 L1 缓存驱逐**（#4152，dofastted，接管 #4078）：防止 pre-commit 心跳事件挤掉 `message_start`、补齐 pre-commit 与 diagnostics 超时传播、为后端作用域引入 drop-safe RAII RPM 预留回滚，并在 Redis EVAL 返回不明状态时驱逐 L1 缓存。
  - **`scheduler-core` 联合队列与时限防护**（#4077，DNAlec）：保留联合队列 waiter、增加显式 `req_deadline` 校验、支持 30s 临时封禁路由与 `quality_escape` L1 保护。
  - **接受新版 macOS Claude Desktop 2.1.345 local-agent Cowork 信封**（#4143，DoyoDia）：兼容新版桌面端 local-agent Cowork 身份与协议信封。
- **Gemini 旁路拦截、强制更新无损恢复与原生路由适配**：
  - **Gemini side-request interception Web UI 与策略同步**（#4151，dofastted）：新增面板配置与宿主机策略同步闭环。**注意**：需 CRAGGemini 内核通告 `side_request_intercept_v1` 能力后生效，旧内核下自动安全剥离，不影响现网请求。
  - **CRAGGemini 强制更新排空与无损恢复**（#4150，dofastted）：在宿主机 `gemini-host.py` 与 `gemini-maintenance.py` 支持优雅排空、中断与无损恢复升级流程。
  - **原生 Gemini 端点适配 Anthropic/OpenAI `messages` 载荷**（#4145，dofastted）：补齐原生 Gemini 路由对 Anthropic/OpenAI `messages` 载荷的适配与 Rust 信封风控盲区修补。
- **风控信任边界与面板观测**：
  - **中转 API Key `device_id_trust` 信任边界**（#4141，panjinhe）：新增 `036_api_keys_device_id_trust.sql` 增量迁移，支持将中转 Key 标为 `untrusted` 以剔除共享 `device_id`/`machine_id` 带来的误连坐设备封禁，同时保留会话封禁与拒答指纹。
  - **Web Codex 机架卡片展示在途请求与并发上限**（#4149，dumplin233）。
- **验证与未验证项**：`origin/dev` `4fdead450` 集成 push CI（`ci` run `49154078652`、`pr-rerun` run `49154714832`）及上述 9 个 PR 均已通过门禁验证；`deploy/payload.json` 与 `v2.0.194` 逐字节一致。**未验证**：发版切版提交尚未在生产机 `ph24`/`claudeify`/`dididi` 实槽上回放；ARM64 镜像与全套发布资产由 `release.yml` 流水线构建并烟测。

## 2.0.194 — 2026-12-14 · Gemini Compact 识别加固、载荷瘦身、超限归类豁免与 2 轮缩容重试（#4142）

本版按 `dev → main` 正式发版，打包 `v2.0.193` 之后至 `origin/dev`（`db91d83b6`）合入的 Rust 网关 Gemini Compact 韧性加固 PR（#4142），与已上线 `dl.vm2api.org` 的 CRAGGemini **`0.6.32`**（`payload-2026.12.13-gemini-0.6.32`，含 `antigravity-cli-proxy#67`、`#68`）配套。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`（沿用已核验的 `payload-2026.12.12-codex-kernel-0.5.9`、`payload-2026.12.13-crag-6.0.23` 与 `geminiPublicKeyPin`）、`docker/` 与宿主机守护脚本；启用宿主机 `vm2api-gemini` 的实例建议同步从 `dl.vm2api.org` 拉取升级至 CRAGGemini `0.6.32` 载荷；若从 `v2.0.191` 或更早版本直跳本版，请一并按 `v2.0.192` 说明同步更新宿主机 `scripts/gemini-host.py` 与 `scripts/gemini_host_account.py` 并重启 `vm2api-gemini`。

- **Gemini Compact 识别、载荷瘦身与超限重试**：
  - **加固 Compact 识别、瘦身、超限归类与响应式 2 轮缩容重试**（#4142，dofastted）：在 `wire/openai_responses.rs` 内联 `OPENCODE_STOCK_COMPACT_SHA256` 校验并放宽 `/compact <自定义指令>` 及续写总结提示识别；在 `gemini_native.rs` 前置 `is_compact` 判定，compact 时剥离历史 `Thinking` / `thoughtSignature`、将内联多模态附件降级为文本占位、对 `GeminiCrag` 跳过默认 `thinkingConfig` 与 `response_format` 透传，并在超 ACP 字节上限时以 UTF-8 安全策略 `trim_compact_gemini_payload_to_fit` 裁剪替代直接 400；在 `error_localize.rs`、`quota_headers.rs`、`pre_dispatch.rs` 补全 CRAGGemini/ACP 上下文超限 400 识别词并豁免 `context_too_long` 风控封禁（`block_session: false`）；在 `unified.rs` 为 `TargetChannel::GeminiCrag` 的 compact 请求增加最多 2 轮渐进缩容重试（`gemini_compact_trim_pass` + `trim_compact_flat_draft`）。
- **验证与未验证项**：`origin/dev` `db91d83b6` 集成 push CI（`ci` run `49129860796`、`pr-rerun` run `49130426482`）及 #4142（`check-gate` 1050 passed、`check-contracts` 与双项手破）均已通过验证；`deploy/payload.json` 与 `v2.0.193` 逐字节一致。**未验证**：发版切版提交尚未在生产机 `ph24`/`claudeify` 实槽上回放；ARM64 镜像与全套发布资产由 `release.yml` 流水线构建并烟测。

## 2.0.193 — 2026-12-13 · Gemini 503 不可用切号与会话锁解耦（#4135）、Gemini 结构化输出透传与思考 Token 计数去重（#4137）

本版按 `dev → main` 正式发版，打包 `v2.0.192` 之后至 `origin/dev`（`24fd341cf`）合入的全部 2 个 Rust 网关 Gemini 修复 PR。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`（沿用 `v2.0.191`/`v2.0.192` 已核验的 `payload-2026.12.12-codex-kernel-0.5.9` 与 `payload-2026.12.13-crag-6.0.23`）、`docker/` 与宿主机脚本；若从 `v2.0.191` 或更早版本直跳本版，请一并按 `v2.0.192` 说明同步更新宿主机 `scripts/gemini-host.py` 与 `scripts/gemini_host_account.py` 并重启 `vm2api-gemini`。

- **Gemini 网关故障切号与锁隔离**：
  - **激活 503 Gemini turn unavailable 场景下的自动切号并解耦会话锁**（#4135，dofastted）：在 `unified.rs` 将 `GeminiCrag` 的 503 `gemini_operation_busy`/`gemini_turn_state_unavailable` 映射为零健康惩罚的 `KernelBusy`、将 `gemini_submission_uncertain`/`gemini_turn_binding_unavailable`/`gemini_environment_required` 映射为 `Server5xx` 并硬排除故障节点触发切号；在 `gemini_turn.rs` 与 `craggemini_client.rs` 拆分账号资源锁与 `session_key`，切号中止时同步释放 `session_key` 以便同会话立即切往其他健康账号，同时后台向原账号发 `/cancel` 并在未确认取消时维持原账号资源锁 90s 隔离；流式/非流式预提交 `submission_uncertain` 路径同步走切号而不静默返回 503。
- **Gemini 结构化输出与 `usageMetadata` 精确计量**：
  - **透传结构化输出至 `craggemini` 并修复 `usageMetadata` 重复计入思考 Token**（#4137，dofastted）：在 `wire/gemini.rs` 新增 `lower_openapi_schema_types` 规范化 `generationConfig`（含 OpenAPI 大写类型降级与 `text/x.enum` 约束），在 `gemini_native.rs` 为 `TargetChannel::GeminiCrag` 输出顶层 `response_format` 并为直连 `ApiDirect(Gemini)` 补齐跨协议映射；新增 `emit_provider_result_usage` 按 `ProviderResultUsage` 语义换算 `kin_provider_result.usage`，修复 `candidatesTokenCount` 含思考 Token 与 `totalTokenCount` 重复叠加思考 Token 的计费误差。
- **验证与未验证项**：`origin/dev` `24fd341cf` 集成 push CI（run `49121204205`）及 #4135（含 `check-gate`、宿主 Redis 8 真实路径 `#[ignore]` 用例与 4 处手破）、#4137（含 `check-gate` 与双项手破）均已通过验证；`deploy/payload.json` 与 `v2.0.192` 逐字节一致。**未验证**：发版切版提交尚未在生产机 `ph24`/`claudeify` 实槽上回放；ARM64 镜像与全套发布资产由 `release.yml` 流水线构建并烟测。

## 2.0.192 — 2026-12-13 · Gemini 凭据扩容防超时与实时槽位（#4130）、Gemini WAF 与资格/签名修复（#4125、#4101、#4017、#4117、#4118、#4111）、Codex 音频/出口/流解码修复（#4132、#4131、#4107、#4115、#4104）、设置面板作用域重构与数据面/运维稳定项（#4108、#4119、#4124、#4126、#4123、#4121、#4116、#4112、#4120）

本版按 `dev → main` 正式发版，打包 `v2.0.191` 之后至 `origin/dev`（`25d55acda`）合入的全部 21 个 PR。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`（沿用 `v2.0.191` 已核验的 `payload-2026.12.12-codex-kernel-0.5.9` 与 `payload-2026.12.13-crag-6.0.23`）及 `docker/`；本版更新了宿主机 Gemini 守护脚本 `scripts/gemini-host.py` 与 `scripts/gemini_host_account.py`（#4130、#4101、#4017），启用宿主机 `vm2api-gemini` 服务的实例升级控制面后请同步更新宿主机脚本并重启 `vm2api-gemini`。

- **Gemini 凭据、WAF、资格复核与思考签名**：
  - **修复 >50 Gemini 凭据列表超时归零与 +1 账号触发全量重建，并展示实时 Rust 执行位**（#4130，dofastted）：为 `scripts/gemini-host.py` 许可证缓存增加按 env 抖动的 300–359s TTL、席位增减 SWR 兼容校验与单 env singleflight，避免大批量凭据同步超时与重建风暴，同时面板实时反映 Rust 执行槽位。
  - **Gemini WAF 识别并改写 `deepseek-harness` 系列与 OpenClaw / Hermes 身份**（#4125，dofastted）：Rust 与 Node 双端将 `deepseek-harness` 族大小写自适应替换为 `antigravity`，并将主流 OpenClaw / Hermes 身份改写为 Antigravity CLI。
  - **完整复核通过后撤回仅由账号检查产生的「无服务资格」判定**（#4101，tianbocheng）：在 `credential_health.gemini=enforce` 下，完整刷新通过后向 Rust 上报资格复核证据以恢复误判账号。
  - **阻止 sandbox ÜberProxy 403 HTML 页面将 Gemini 账号误判为无服务资格**（#4017，FaneLAU）：`scripts/gemini_host_account.py` 回退至 sandbox 端点遇到 ÜberProxy 403 时不再错误降级账号资格。
  - **日志区分 Gemini 配额 429 与内容 429**（#4117，dofastted，修 #4054）：避免将内容类上游 429 与配额类 429 混记为同一错误原因。
  - **Anthropic 协议与 Gemini `thoughtSignature` 双向闭环**（#4118、#4111，dofastted）：#4118 修复 Anthropic 入站回环识别已登记的 Gemini `thoughtSignature`；#4111 修复 Anthropic SSE 纯文本响应丢失 `thoughtSignature` 并统一思考签名设置页。
- **Codex、网关协议与槽位运维**：
  - **Chat → Codex 映射 `input_audio` 至 Responses 而非静默丢弃**（#4132，dofastted，修 #4128）：Node 与 Rust 双端将 Chat Completions `input_audio` 正确映射至 Codex Responses 协议。
  - **为 Docker 承载的 Codex 槽位启用伴生桌面**（#4131，dofastted，接管 #4052 / dumplin233）：补齐伴生桌面支持并修复迁移切换与回归测试。
  - **Codex 共享内核为节点本地出口槽位传入对应节点转发器**（#4107，dofastted，修 #4019）：解决远程节点 local 出口槽位启动批量注册被拒的问题。
  - **Codex 截断 SSE 流 fail-closed 与无工具 Responses Lite 保留 `parallel_tool_calls=false`**（#4115，dofastted，接管 #4106；#4104，tianbocheng）。
  - **槽位身份轮换后同步客机 `machine-id`、DB 监听预热基线与 JEV 客户端脚手架剥离**（#4121，dofastted，接管 #3520 / Niutopia；#4116，dofastted，接管 #3773；#4123，dofastted，接管 #2931 / Niutopia）。
- **面板、设置重构、集成缓存与测试稳定性**：
  - **按共享配置与 Anthropic / Google / OpenAI 三平台作用域重构设置导航，单列请求体上限**（#4108，dofastted）。
  - **面板流式合并推送配额更新并失效 VM 列表缓存**（#4124，dofastted，接管 #4046）；**集成只读列表走共享缓存并补齐写后失效缺口**（#4119，dofastted，接管 #3922 / panjinhe）。
  - **PG 集群端点唯一冲突映射为 409 并收窄路由分档保存字段范围**（#4126，dofastted，提取自 #3382 / DNAlec）。
  - **测试稳定性加固**：修复 `panel-api-proxy` / `proxy-pool-bind` 缺 store 时挂起（#4112，dofastted，Refs #3828），无 PG 环境下也验证 Responses WebSocket 关闭回复（#4120，tianbocheng）。
- **验证与未验证项**：`origin/dev` `25d55acda` 集成 push CI（run `49114524392`）与 `pr-rerun`（run `49114743984`）及上述 21 个 PR 均已通过各自验收与门禁；`deploy/payload.json` 与 `v2.0.191` 逐字节一致。**未验证**：发版切版提交尚未在生产机 `ph24`/`claudeify` 实槽上回放；ARM64 镜像与全套发布资产由 `release.yml` 流水线构建并烟测。

## 2.0.191 — 2026-12-13 · Codex 原生 Responses 保留持久思考档位（#4102）、清理旧 Node 测试并精简 Rust 优先 CI（#4103）与 9 项社区/数据面稳定性修复（#3462、#4042、#4050、#4068、#4069、#4070、#4071、#4079、#4080）

本版按 `dev → main` 正式发版，打包 `v2.0.190` 之后至 `origin/dev`（`5c259b95c`）合入的全部 11 个 PR（2 条本人项 + 9 条社区修复）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json`（沿用 `v2.0.190` 已核验的 `payload-2026.12.12-codex-kernel-0.5.9` 与 `payload-2026.12.13-crag-6.0.23`）及 `docker/`，按常规流程升级即可。

- **协议、网关与计费修复**：
  - **Codex 原生 Responses 保留持久思考档位**（#4102，dofastted，修 #4055）：在原生 Responses 路径上保持持久化的 reasoning 档位，避免切槽或续接时丢失配置档位。
  - **对齐 native handoff 的 `compaction` 结束原因**（#4070，tianbocheng）：避免原生交接流在 compaction 结束时映射失配。
  - **补齐 Gemini Anthropic 流式响应的思考 Token 明细**（#4042，FaneLAU）。
  - **隐藏缓存 persona 前缀时保留调用方 token 计数**（#4050，akihitohyh）。
  - **全平台接管时避免 Node 重复领取 Rust 的待写回用量**（#4068，tianbocheng）。
  - **Responses WebSocket 写完关闭回复再退出会话**（#4069，tianbocheng）。
- **风控、终端、运维与 CI 工程瘦身**：
  - **修正中文保密指令误拦与预筛蒸馏分类不一致**（#4071，xidongyuandong）。
  - **Gemini 终端登录在 WebSocket 存活/背压检查前触发回调**（#4079，DNAlec）：避免连接断开瞬间丢失登录完成回执。
  - **Windows Docker Desktop 新建 Claude 槽位改用已挂载的 Linux 运行时卷**（#3462，dumplin233）。
  - **工作树回收脚本改为可恢复隔离锁定并加固远端删除 fail-closed**（#4080，DNAlec）。
  - **清理过时 Node 单测/E2E 并精简 Rust 优先 CI 流水线**（#4103，dofastted）：移除 334 个已由 Rust 接管或过时的旧 Node 单测与 21 个 Node 推理面 E2E，收口 `test:ci` 核心集并新增 `test:contracts` / `test:db` 分域入口，日常 PR 改用按需 debug 构建（全量 release 保留于 `full=true` 与 `release.yml`），不改业务运行时源码。
- **验证与未验证项**：`origin/dev` `5c259b95c` 集成 push CI（run `49089394350`）及上述 11 个 PR 均已通过各自验收与门禁；`deploy/payload.json` 与 `v2.0.190` 逐字节一致。**未验证**：未在生产机 `ph24`/`claudeify` 实槽或真实上游流量上做线上部署回放；ARM64 镜像与辅助产物由 `release.yml` 流水线构建并烟测。

## 2.0.190 — 2026-12-13 · 隔离 count_tokens beta 拒收，避免误封消息会话与污染账号（#4087）

本版按 `dev → main` 正式发版，打包 `v2.0.189` 之后至 `origin/dev`（`8f9ada0b9`）合入的 `count_tokens` 隔离修复 PR（#4087），与 `v2.0.189` 已发布的 #4085（原池并发满本地估算回退）和 #4089（CRAG 6.0.23 钉选）配套完成 #4056 闭环。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json` 与配置项，按常规流程升级即可。

- **隔离 `count_tokens` 的 beta 拒收，避免误封消息会话与污染账号**（#4087，kamionichan / holeenlu / dofastted，修 #4056）：
  - 改前：`/v1/messages/count_tokens` 遭遇上游 beta 400 会触发同会话封禁（影响正常 `/v1/messages` 请求）；Rust `cc_native` 计数出站默认注入 `tool-provenance-2026-10-26`，且将拒收写回账号 `sticky_rejected_betas`。
  - 改后：Node kernel/worker 与 Rust 计数请求均跳过 `beta_or_header_invalid` / 明确点名 beta 400 的会话封禁；仅对错误体明确点名（含反引号及文档尾句格式）的 beta 做请求内一次性剥离并重试；重试后仍被明确拒收时，`calibrated` 模式回退本地估算返回 200，`passthrough` 仍返回 400。Rust `cc_native` 计数默认不发送 `tool-provenance`，也不再写入账号级 `sticky_rejected_betas`。正常 `/v1/messages` 的封禁与 beta 学习、以及计数非 beta 400 错误处理保持不变。
- **验证与未验证项**：PR #4087（合并 `origin/dev` 解决 `gateway-upstream/src/lib.rs` 测试 helper 冲突后提交 `949d554a7`，合并至 `dev` 提交 `8f9ada0b9`）已通过 GitHub CI run `49078527166`（`backend` / `rust` / `ci` 全绿）及本地 WSL `cargo +1.86.0 fmt --check`、`clippy -p gateway-upstream --tests -- -D warnings`、`test -p gateway-upstream --locked count_tokens`（6/6 通过，完整保留 #4085 与 #4087 全部用例）。**未验证**：未在生产机 `ph24`/`claudeify` 实槽或真实上游流量上做线上部署回放；ARM64 镜像与辅助产物由 `release.yml` 流水线构建并烟测。

## 2.0.189 — 2026-12-13 · 保留上游 Gemini/CRAGGemini 响应思考签名（#4095）、钉选 CRAG 6.0.23（#4089）、并发满时 count_tokens 本地估算回退（#4085）

本版按 `dev → main` 正式发版，打包 `v2.0.188` 之后至 `origin/dev`（`57bbcfc6f`）合入的 3 个修复 PR（#4085、#4089、#4095）。**升级后需要做的事**：无新增 PostgreSQL 迁移；`deploy/payload.json` 将 `crag_release` 升级为 `payload-2026.12.13-crag-6.0.23`（同步修复 `count_tokens` 的 `tool-provenance` 400），升级控制面后按需热更新 CRAG 槽位内核；如使用 CRAGGemini，配套升级至 CF R2 签名包 `payload-2026.12.13-gemini-0.6.29` 以完整恢复 ACP 响应方向的 `thoughtSignature`。

- **保留上游 Gemini / CRAGGemini 响应方向的 `thoughtSignature`**（#4095，dofastted）：
  - 改前：上游返回 `thoughtSignature` 后，Rust 网关仅在原生 Gemini 协议出站时保留；OpenAI Chat 出站（流式/非流式）与入站解析均丢失 `extra_content.google.thought_signature`，OpenAI Responses 出站忽略 `ThinkingSignature`/`TextSignature` 不写入 `reasoning.encrypted_content`，Anthropic 协议未将工具调用附带的 Gemini 签名补发到未关闭的 `thinking` 块，`gemini_native.rs` 也未兜底读取 `functionCall.thoughtSignature`。
  - 改后：补齐 OpenAI Chat（`extra_content.google.thought_signature` 流式/非流式及入站回环）、OpenAI Responses（`reasoning.encrypted_content` 流式/非流式）、Anthropic（向未关闭 `thinking` 块补发 `signature_delta` 及非流式对齐）与 `gemini_native.rs` 兜底解码，请求回路原样透传上游签名；入站/切槽开关（#4060）逻辑保持不变。
- **钉选 CRAG 6.0.23，修复 `count_tokens` 的 `tool-provenance` 400**（#4089，dofastted，Refs #4056）：
  - 改前：CRAG 6.0.22 在 `count_tokens` 中可能重新加入上游不支持的 `tool-provenance` beta。
  - 改后：同步 `deploy/payload.json`、推荐目录与协议基线至 `payload-2026.12.13-crag-6.0.23`（内核 `dofastted/crag#98`），保留 6.0.22 可选回滚，授权公钥与 Claude 2.1.337 基线不变。
- **仅在原池并发满时为 `calibrated` `count_tokens` 回退本地估算**（#4085，holeenlu / dofastted，修 #4074）：
  - 改前：Anthropic `count_tokens` 不排队，Claude VM 并发满时 `calibrated` 请求直接返回 `503 pool_exhausted` 并引发并行重试。
  - 改后：仅原池首次 acquire、候选非空、无排除且仅 `SeatsFull` 的 `calibrated` 计数复用本地估算返回 200；`passthrough` 与诊断钉选保留原有错误语义，不改 IPC 契约。
- **验证与未验证项**：#4085、#4089、#4095 均已通过各自目标 Rust/Node 回归、手破反例及 GitHub CI 门禁（#4095 CI run `49078232421` `rust`/`ci` 全绿）。**未验证**：本次发版尚未部署生产机 `ph24`/`claudeify`，ARM64 镜像与 32 项发布资产由 `release.yml` 流水线构建并核对。

## 2.0.188 — 2026-12-13 · 身份识别边界对齐：中转 Claude Code 允许缺省 cch（#4084）、识别 Claude CLI 2.1.346 零工具会话命名（#4086）

本版按 `dev → main` 正式发版，打包 `v2.0.187` 之后至 `origin/dev`（`6dd4ffd10`）合入的身份识别功能域 2 个 PR（#4084、#4086）。**升级后需要做的事**：无新增 PostgreSQL 迁移；未改动 `deploy/payload.json` 与配置项，按常规流程升级即可。

- **中转官方 Claude Code 允许缺省 `cch`，对齐 Node 与 Rust 校验口径**（#4084，dofastted，修 #4072）：
  - 改前：同时开启 `claude_code_only` 与 `detect_proxied_official_cc` 时，Rust 侧对经中转的 Claude Code `>= 2.1.296` 额外强制要求 `cch`，缺省时即使 `fp3` 已验证仍被拒绝。
  - 改后：移除 Tier 3a 重复的 `cch` 必选检查与仅用于该检查的版本比较函数；按 Node 口径统一，缺省 `cch` 与有效 `cch` 均判为 `official_proxied`，传入原始字节时零值与不匹配仍分别拒绝为 `cch_zero` 与 `cch_mismatch`。计费头解析、`fp3`、入口、身份与工具校验及直连路径保持不变。
- **识别 Claude CLI 2.1.346 零工具会话命名请求**（#4086，dofastted，修 #4041）：
  - 改前：Claude CLI 2.1.346 的零工具会话命名请求在仅允许 Claude Code 模式下触发 `missing_standard_tools`，中转路径将命名提示块误判为 `foreign_system_block`。
  - 改后：Node 与 Rust 双端仅为 `billing` + 官方身份 + 命名提示三块且零工具的请求新增识别（匹配完整 `2-4 words` 开头与 JSON `name` 结尾，限制 512 字节并排除 NUL）；直连无论是否携带 code beta 均归为 `official_auxiliary`，中转仍按 Tier 3a 校验并返回 `official_proxied`。旧标题及独立锚点、其余工具门槛、UA、克隆、会话与计费校验保持不变。
- **验证与未验证项**：PR #4084（合入提交 `6af8bcada`）与 PR #4086（合入 `origin/dev` 冲突解决后提交 `6dd4ffd10`，CI run `49076187600` 含 `rust` / `backend` / `ci` 全绿，本地定向单测 `test/unit/strict-official-cc-verifier.test.mjs` 229/229 通过）均通过 Node/Rust 双端测试、手破反例与 CI 门禁。**未验证**：未使用生产原始报文或在生产机 `ph24` 实槽上做线上回放；ARM64 镜像与辅助产物由 `release.yml` 流水线构建并烟测。

## 2.0.187 — 2026-12-13 · Rust 调度器重构与队列容错、Codex 0.177.3 / `kin-codex-kernel` v0.5.9、CRAG 并行安装与探针优化、Gemini 并发与工具回填修复、风控/身份/思考签名/出口巡检与工程契约门禁汇总发布

本版按 `dev → main` 正式合流发版，打包 `v2.0.186` 之后至 `origin/dev`（`c8499c6c1`）已验收合入的全部 24 个 PR 以及 Rust 调度器 R1–R9 重构提交（`2e1b1867c`），并保留已回流 `dev` 的 `v2.0.184`–`v2.0.186` 紧急修复。**升级后需要做的事**：无新增 PostgreSQL 迁移；`deploy/payload.json` 将通用载荷 `release` 升级为 `payload-2026.12.12-codex-kernel-0.5.9`（`bin/kin-codex-kernel` 更新为 v0.5.9，`crag_release` 维持 `payload-2026.12.12-crag-6.0.22`），升级控制面后按需更新 Codex / CRAG 槽位内核。

- **Rust 调度器与蓝绿切换**：
  - **Rust 调度器重构（R1–R9）与双模恢复队列 / 跨号 429 故障转移 / 四合一原子重置 / SessionGate 溢出**（#3755、`2e1b1867c`，dofastted）：引入 30s 瞬时熔断与半开恢复门控（R1+R2）、L1 会话与 L2 设备粘性分离释放（R3）、带 `StickyWait` 车道的缓冲换槽队列与常规队列等待口径（R4+R5 / Decision 4）、按配额余量优先选槽（R6）、按 TTFT/错误率 EWMA 逃逸坏粘性并限制 64 节点探测上限（R7+R8）以及调度决策可观测说明（R9）。
  - **非账户 403 请求拒答恢复触发多节点 `PoisonAbort` 与冷却回滚**（#4088，dofastted）：区分携带账户/凭证/封禁/验证证据的 403 `AuthError` 与非账户 403 请求拒答，保留 #3526 异常凭证防回滚保护的同时修复 `L2-15a` 跨节点毒请求回滚。
  - **非 429 瞬时降权设置有界恢复窗口**（#4063，dofastted，修 #3686）：避免非 429 瞬时错误导致节点长期滞留降权态。
  - **蓝绿让权时 `LogSink` 只刷不关**（#4018，panjinhe）：旧颜色排空期间完成的请求不再丢失用量记录。
- **Codex、CRAG 与槽位/出口运维**：
  - **Codex 默认客户端 0.177.3、钉选 `kin-codex-kernel` v0.5.9、回退目录加入 `gpt-6.3-astra`**（#4011，dofastted）：同步更新 `deploy/payload.json` 指向 `payload-2026.12.12-codex-kernel-0.5.9`。
  - **批量 CRAG 内核更新并行安装与增量暂存**（#4059，dofastted）：只暂存变化成员，非阻塞停止 Docker 槽位。
  - **CRAG 探针指数退避、单次失败重试与 `known_revision` 协商**（#4076，dofastted）：降低重复探针开销与瞬时抖动影响。
  - **槽位容器回到绑定出口网络后自动解除 `proxy_rebind_egress_stale` 冻结**（#3967，dofastted）：后台巡检改用异步 `execFile`、3s 超时与 4 路并发上限，并在交接停止及二次换绑时围栏防误清。
  - **跳过 Anthropic 短前缀隐式缓存标记的 `dev` 侧合入**（#4033，dofastted）：与 `v2.0.185` 热修复对齐并在 `v2.0.186` 回流后保持 CRAG 6.0.22 钉选。
- **Gemini 推理、并发与终端回归**：
  - **隔离并发回合并在取消确认后释放租约**（#4062，dofastted）：避免 Gemini 并发请求串扰与取消后租约提前释放。
  - **按调用 ID 校验并行工具整批回填**（#4066，dofastted，修 #4034）。
  - **未封禁时不再把上游 400 误报为会话封锁**（#4065，dofastted，修 #4031）。
  - **Google「请缩短提示/对话历史」400 归为 `context_too_long`，不再封会话**（#4012，dofastted，修 #4010）。
  - **补齐 Gemini OAuth 终端分片与失败回执前端回归**（#4067，dofastted，修 #3981）。
- **风控、身份边界、思考签名与面板体验**：
  - **单 API Key 支持豁免 JEV、硬正则与蒸馏拦截，同时强制保留 Refusal Guard**（#4040，dofastted）。
  - **独立配置 Anthropic 与 Google 思考签名策略**（#4060，dofastted）：默认剥离，开启时支持跨槽保留同账号有效签名。
  - **对已验证的成功回复追加疑似正文拒答审计**（#4064，dofastted，修 #4027）。
  - **补齐 `reasoning_extraction` 文案、替换上游 400 客户端提示并使 `session_block_minutes` 动态生效**（#3869，dofastted）。
  - **代理官方 CC 路径放行 `orca` / `t3-code` / `lobehub` 入口**（#4020，dofastted，修 #3977）；**只读 Agent SDK 官方 CLI 会话无需 `Edit` 工具亦可放行**（#4021，dofastted，修 #3931）。
  - **前端将过期 Codex 配额窗口标为待刷新**（#4047，dumplin233）；**代理列表新增按名称自然排序**（#4051，dumplin233）。
- **工程契约与测试基础设施**：
  - **路由归属、表写入归属、调度器 IPC 与业务边界契约及 CI 门禁**（#3896，dofastted）。
  - **隔离 WebSocket 配额与粘性路由测试的 PostgreSQL 夹具**（#4045，dumplin233）。
- **验证与未验证项**：`origin/dev` 集成门禁 CI（run `49069237457`，含 `backend` / 契约门禁 / PG18 单测与 `ci`）、#4088 Rust CI（run `49074278376`）与本地 `L2-15a`（`failover-runner.test.mjs` 136/136）及各 PR 合前五段验收与 CI 均通过；`deploy/payload.json` 全部资产大小与 SHA-256 已对照远端 Release `SHA256SUMS` 核对一致。**未验证**：未在生产机 `ph24` 实槽/真实上游流量上做线上部署回放；ARM64 镜像与辅助产物由 `release.yml` 流水线构建并烟测。

## 2.0.186 — 2026-12-12 · P0 紧急独立修复：Anthropic 长对话工具续接 409（#4043，回流 #4044）

- 绑定 `payload-2026.12.12-crag-6.0.22`（CRAG 6.0.22），修复长对话触发上下文压缩时合法空摘要起始值被误判断流并返回 `409 partial_provider_output_nonretryable` 的问题；已随 #4044 回流 `dev` 并保留 Codex 0.5.9 钉选。

## 2.0.185 — 2026-12-12 · Anthropic 短请求缓存修复与 CRAG 6.0.21（#4035、#4037，回流 #4039）

- 官方最简提示词池中未显式设置 `cache_control` 且低于 512 token 门槛的短请求不再自动添加缓存断点，并绑定 `payload-2026.12.12-crag-6.0.21`；已随 #4039 回流 `dev`。

## 2.0.184 — 2026-12-12 · Gemini 大图内联校验栈溢出热修复（#4028，回流 #4029、#4030）

- 修复 #3820：移除重复的 Base64 校验以避免合法大型内联图片在账号选择前触发栈溢出并误报 `gemini_host_unavailable`，保留非法图片 400 错误；已随 #4029 / #4030 回流 `dev`。

## 2.0.183 — 2026-12-12 · 历史里引用了本次未声明工具的 `tool_reference` 不再把整次请求打成 400（#4013）、Rust 数据面入站闸门拒绝补写终态日志（#4009，接管 #4004）

本版按用户 12-12 “加急处理、修好第一时间合并发版”的要求发出 #4013，并带上 v2.0.182 之后已合入 `dev` 的 #4009。**升级后需要做的事**：没有 PG 迁移，不改 `deploy/payload.json`，不改配置。

- **请求历史里的 `tool_reference` 指向本次没有声明的工具时，不再原样上送导致 Anthropic 400**（#4013，dofastted）：
  - 改前：出站 `tool_reference` 的名字既不在本次出站 `tools[]`、也不在内联 `tool_addition(tool_definition)` 里时，网关原样转发，上游返回 400 `Tool reference '<name>' not found in available tools`，整次请求失败。用户报告的是 `mcp__playwright_browser_navigate`；`ph24` 12-05 有一条 `mcp__TaskStop`（经 rust-kernel-stream）。来源有两类：客户端换了工具集（MCP 断开、子代理、标题 / 压缩等不带工具的旁路请求带着旧历史），以及 Rust `cc_native` 按 `tool_choice` 裁剪了 tools。
  - 改后：Node 与 Rust 在 Claude 最终出站处按名字精确比对（出站 `tools[]` ∪ 内联 `tool_definition`），对任何工具名通用，没有按工具名的特例：`tool_result.content[]` 里的悬空引用改成文本 `[tool_reference: <name>]`（与 CRAG 6.0.20 的写法相同）；`tool_search_tool_result` 的 `tool_references` 只去掉悬空项，块本身和 `server_tool_use` 的配对保留；悬空的内联 `tool_addition` / `tool_removal` 去掉，因此变空的消息一并去掉。已声明的引用字节不变；Rust 严格直通只在确有悬空引用时才重新序列化，否则仍原样转发原字节。挂点：Node `sealPreparedPayload`（含严格直通）、预构建信封、两条 count_tokens、API Key 出站；Rust `prepare_anthropic_body` 与 `cc_native`（在 `tool_choice` 裁剪之后）。另外 Rust `cc_native` 的内联 `tool_addition(tool_reference)` 不再被错包成 `tool_definition`。Node 与 Rust 共用夹具 `test/fixtures/anthropic-tool-references-golden.json`。
  - 不变：工具改名 / 还原、`tool_choice` 裁剪的语义；Rust API 直连路径仍不发 `loaded_tools`（初版顺带改了，审查时撤回）。
  - 验证：`test:ci` 13/13；关联 4 个 Node 文件 194 项 193 过，唯一失败的 `convert-stream`「Step 4 E2E Parity Checklist P-01..P-10」在纯 dev 上同样失败；Rust `fmt --check`、`clippy -D warnings` 通过，`cargo test --workspace --locked` 935 过 0 败。手破：Node 去掉 `sealPreparedPayload` 的整流调用，2 例变红；Rust 去掉 `cc_native` 与严格直通的整流调用，对应用例变红。**未验证**：没有连真实 Anthropic 上游复现原 400 后再验证修复，也没有在 `ph24` 回放。
- **Rust 数据面入站闸门拒绝（`claude_code_only`、`client_blocked`、Claude Desktop 连接探针）补写终态日志，与 Node 一致**（#4009，接管 #4004，dofastted，修 #3976）：
  - 改前：这三个提前返回不写 `usage_logs` 和调试日志，调用方收到 403 / 200，面板里查不到记录。
  - 改后：新增 `record_inbound_gate_log`，三处返回前经 #3673 的统一出口 `enqueue_terminal_usage_with_debug` 写 usage 行（debug 模式另写调试行），不写 attempt 行；`final_state` / `error_code` / `error_message` 与 Node `handle-protocol.mjs` 取值一致，`claude_code_only` 另把判定理由写进 `error_details.fail_reasons`。HTTP 状态码和响应体不变（Rust 响应体的错误码与文案本来就和 Node 不同，本版没改）。
  - 验证：新用例修复前 0/3、修复后 3/3；`cargo test --workspace --locked` 932 过 0 败。接管时对新函数手破 9 处，作者原用例下存活 4 处（日志关闭守卫、`has_tools`、`user_agent`、`session_id`），补了日志关闭用例和两条断言后只剩 `session_id` 存活。**未验证**：没有在真实 PostgreSQL 与 Claude Code 客户端上看这三类拒绝是否落库。

## 2.0.182 — 2026-12-12 · count_tokens 默认开启并提供三种校算模式（#4001，接管 #3960）、Gemini 思考参数缺失或非法时回落语义级 auto（#4002，接管 #3753）、Gemini 导入页改成两步流且 Google 授权在页面内走 agy 终端（#4005，接管 #3660），另含文档与测试（#3999、#4000）

本版按用户 12-12 “可以合并发版、3660 尽快合并”的要求发出 #4005，并把 v2.0.181 之后已合入 `dev` 的 #3999、#4000、#4001、#4002 一起带上。**含 2 个行为变化（#4001、#4002）**：按 12-04 的惯例它们本应各自单独发，这一版因为要尽快发出而合并发布，出问题时只能整版回退。**升级后需要做的事**：没有 PG 迁移，不改 `deploy/payload.json`，不改配置；`/v1/messages/count_tokens` 升级后默认对外开放，不想开放的实例在路由配置里设 `compatibility.count_tokens: false`。

- **`/v1/messages/count_tokens` 默认开启，并新增三种校算模式 `calibrated` / `local` / `passthrough`**（#4001，接管 #3960，dofastted）：
  - 改前（v2.0.181）：`countTokensEnabled` 只有 `routing.compatibility.count_tokens === true` 才开，缺省时公开入口与面板按实例的计数探测都返回 404；网关（Rust）侧同样要求显式为 `true`；没有校算，也没有模式选择（本地估算只有 Gemini 一条）。
  - 改后：缺省即开，只有显式 `false` 才关（Node `countTokensEnabled`、Rust `is_count_tokens_enabled` 一致，网关的能力清单 / `endpoints` 与 `features` 随之带上 `count_tokens`）。`routing.compatibility.count_tokens_mode`：`calibrated`（默认）转发上游计数并扣掉网关注入的系统提示词与工具改写开销，上游返回 404 / 405 / 501 时回落本地估算；`local` 不请求上游，直接用 CJK 感知的本地估算；`passthrough` 原样透传上游 `input_tokens`，同样在 404 / 405 / 501 时回落本地估算。模式值非法时面板保存会报错、运行时按 `calibrated` 处理。设置页的协议面板新增模式选项。
  - **影响提示**：升级后对外多出一个公开接口，且默认开；`routing.json` 里新增 `count_tokens: true`、`count_tokens_mode: "calibrated"`，已有实例即使没写这两项，行为也是开 + `calibrated`。
  - 验证：Rust `fmt --check`、`clippy -D warnings`、4 个 crate 测试（117 / 75 / 203 / 66）通过；`test:ci` 303/303；22 个关联 Node 文件里 7 个带失败，与纯 dev 基线逐项相同；web `tsc` 通过、两个测试文件 33/33。手破新逻辑时 Node 侧原 PR 上 **3 处存活**（CJK 权重只有大小比较、`mcp__` 改名开销、内核路径 404 / 405 / 501 回落），接管时在既有用例补了精确值与回落断言后全部拦下；另有 2 个等价变异不计。**未验证**：没有对真实上游跑过校算，校算后的数值与官方计数的偏差没有量过。
- **Gemini 思考参数缺失或非法时，统一回落语义级 `auto`，不再原样透传非法的原始配置**（#4002，接管 #3753，dofastted）：
  - 改前：Node 侧无法识别的 effort 字符串直接按原值夹到可用档；Rust 直连路径只要请求里已经带了 `thinkingConfig`（哪怕非法）就不再构造，沿用请求里的原始配置。
  - 改后：缺失、非对象的 `thinkingConfig` / `thinking_config`、无法识别的 effort / level、预算小于 -1 等一律回落语义级 `auto`：用 level 的模型取策略默认档（没有默认档时按 `auto` 夹到支持的档位，缺省 `medium`），用预算的模型按该档换算预算；Rust 直连路径把请求里原始的 `thinkingConfig` / `thinking_config` 剥掉，再按解析结果重建。**显式关闭保持原样**；Rust 侧非思考模型（图片、`imagen`、`nano-banana`、`gemini-1`、非 thinking 的 `gemini-2.0`）不注入思考配置。Node（`model-catalog`、`gemini-model-policy`、`gemini-convert`、`prompt-normalizer`）与 Rust（`gateway-proto`、`gateway-platform` 的 `api_direct` / `gemini_native`）两侧各一份。
  - 接管时处理：与 dev 有 5 处冲突，其中 dev 在 #3842 新增的 `nano-banana-` 前缀规则要带进作者抽出的 `is_non_thinking_gemini_model()`，否则两条 Rust 路径都会对 `nano-banana-pro-preview` 误注入思考配置；合并后还暴露出作者这版的一个回归：`thinkingLevel: '   '`（空白）被当成“有 level 但非法”，直接回落 `auto`，不再看同对象里合法的 `thinkingBudget`，已有用例 `empty-effort-default` 从 4/4 变 3/4，该文件不在 `test:ci` 里所以 PR 自己的验收没跑到，已改为空白 level 视同缺省。
  - 验证：Rust `fmt`、`clippy -D warnings`、4 个 crate 测试（118 / 77 / 203 / 66）通过；`test:ci` 303/303；22 个关联 Node 文件只剩 `convert-stream` 25/26、`gemini-native-tool-contract` 0/1 两个失败，与纯 dev 基线逐项相同。手破：接管提交 2 处、冲突解决 1 处、作者原有的 `api_direct.rs` 清理 1 处（两行同时去掉）都拦下；**存活 1 处**：只去掉 `api_direct.rs` 里的 `cfg.remove("thinking_config")`，对现有输入没有可观察效果，属防御性代码。**未验证**：没有对真实 Google 上游发非法思考参数，回落后的 `auto` 档位上游是否接受只验了请求体取值。
- **Gemini 导入页改成“选代理 → 二选一导入”，Google 授权在页面内用 agy CLI 终端完成**（#4005，接管 #3660，dofastted）：
  - 改前：导入页有三种方式（Google 授权 / Gemini API Key / 账号 JSON 或 RT），要手填环境名称并设置 Clearcut 遥测；详情和 VM 列表里散着遥测徽章、硬件指纹画像与重置入口。作者的原 PR 里“Google 授权”还是旧的“取授权链接 + 提交授权码”接口，该接口已随 #3964（agy 终端登录）从 `dev` 上去掉，直接合并后这一支必失败。
  - 改后：步骤 1 选或粘贴 SOCKS5 / HTTP 代理，环境名称自动生成；步骤 2 只剩 `Google 授权` 与 `使用 RT 或者 JSON 格式导入`。“Google 授权”现在是建好或复用环境、换绑代理后，在页面内打开 `GeminiLogin` 终端（与重新授权面板同一个组件），登录完成后切到导入完成摘要；换代理会关掉旧终端；已导入但未授权的 RT 环境在摘要里给“启动 Google 授权终端”。详情页去掉硬件指纹重置按钮与身份区、VM 行详情去掉计算机画像区、VM 列表去掉遥测徽章；`GeminiAuthorizationChallenge` 相关接口不再被导入流程使用。
  - **影响提示**：**导入页不再提供 Gemini API Key 方式**（后端接口和已有 API Key 环境的详情照旧）；导入时不能再填名称和遥测策略（遥测按全局默认）；详情页不再有“重置硬件指纹”。这些删除是作者的设计，原样保留。
  - 验证：只改 `web/`；`tsc -b`、`vite build`、`prettier --check` 通过，`eslint` 0 错误；`web test:ci` 144/144；`import` / `vm` / `settings` 三个目录 72 个文件 560/560。手破 6 处（旧草稿复用、换绑、账号卡可见性两处、两处文案）全部拦下。**没有测试守护、没有真实验证的部分**：页面里终端的打开 / 关闭 / 登录后切摘要的接线（web 测试只有服务端渲染），没有在浏览器里点过，也没有连真实 Gemini 宿主跑授权终端——合并后需要有人在面板上走一遍 Google 授权导入。
- **文档澄清：忙碌 home VM 的临时 stand-in 沿用原 home 绑定**（#3999，接管 #3970，DNAlec）：只改 `docs/API.md`、`docs/scheduler-m3-parity.md` 与 `ipc.rs` 的一处注释，并在 `admission_affinity_tests.rs` 里补一步用全新会话的断言；不改任何运行时行为。手破 3 处拦下 2 处，**存活 1 处**（WaitThenSpill 分支，用例池用 SpillImmediately 没覆盖）。
- **只改测试：Gemini 的 count_tokens 拦截用例跟上“Google 拦截默认关闭”**（#4000，dofastted）：`user-count-tokens.test.mjs` 的 `L1-06` 自 #3825（v2.0.150）起在 dev 上就是红的，不是回归；现在用例显式打开 `google_platform_enabled`，并补一个“不打开则放行”的断言。手破 4 处拦下 3 处，存活 1 处（`intercept-gate.mjs` 约 1332 行那处同类判断，count_tokens 路径不经过它）。

## 2.0.181 — 2026-12-12 · 固定官方模式下，第三方 Claude Code 的 hook 上下文与语言设置不再被整块丢掉（#3996）、蓝绿切换读库失败时不再带空状态晋升（#3980）、agy 1.5.28 补丁特征与授权指纹补全（#3995，接管 #3919）、AFO 创建测试恢复（#3975，只改测试）

本版按用户 12-12 要求尽快发出 #3996，并带上之后合入 `dev` 的 #3975、#3980、#3995。**升级后需要做的事**：没有 PG 迁移，不改 `deploy/payload.json`，不改配置；Gemini 宿主刷新维护 bundle（`prepare-gemini`）后才会用上 #3995 的 `gemini-host.py` 与补丁工具改动。

- **固定官方模式下，经网关转发的 Claude Code 只去掉 `# Environment`，hook 上下文、语言、日期等其余 system 内容改为移进 user 轮**（#3996，dofastted）：
  - 改前：固定官方模式（`official` / `official_full`）下，非官方流量的 role=system 文本块只要命中 Claude Code 的环境指纹，就整块丢弃。Claude Code 2.1.337 把 SessionStart / UserPromptSubmit hook 的 additionalContext、`# Language`、日期、`# Advisor Tool` 和 `# Environment` 放在同一个 text block 里，所以 hook 注入的上下文和语言设置都到不了上游。
  - 改后：新增 `thirdPartyRelocatableText`，只切掉官方 `# Environment` 节和紧随的 `You are powered by the model named …` 行，并逐节去掉官方样板；其余内容照旧以 `<system-reminder>` 移进前一个 user 轮。一个块里只有环境节和样板时，仍然整块丢弃。`partitionSystem`、`extractThirdPartySystemMessages`、`dedupAndRelocateSystemForFixedOfficial` 三处共用这一个函数。官方流量（`officialTraffic=true`）、onlyForeign、persona 模板和 cli-hop 的行为不变。
  - 验证：`third-party-system` 26/26；`api-backend` 50/50，其中新增的 `official_full` 端到端用例在纯 dev 源码上失败（hook 内容没到 user 轮），在本版通过；`npm run test:ci` 通过。66 个关联文件里有 13 个带失败，在 dev 源码上用同样条件对照，失败的文件和 79 个失败用例逐条相同。手破 8 处，全部拦下。另读了 crag-standalone 6.0.20 的源码，确认 CRAG 不会再删掉移进 user 轮的这些内容。**未验证**：没有在 `ph24` 上用真实的 Claude Code 2.1.337 经网关跑一轮，看上游实际收到的请求体。
- **蓝绿切换时，standby 读调度库失败就不晋升，不再带着空状态接管流量**（#3980，DNAlec）：
  - 改前：standby 收到 SIGUSR2 后要从 PG 读 5 张调度表（粘性绑定、节点惩罚、重置水位、VM 每日会话创建数、凭据健康）。读失败会被 `.unwrap_or_default()` 吞成空集，standby 照样晋升为 Leader。
  - 改后：`hydrate_scheduler_state_from_store` 改为返回 `Result`，5 张表全部读完才改引擎，任一张失败就带表名告警并返回错误。SIGUSR2 路径最多尝试 3 次（间隔 50ms、150ms），仍失败就释放 data_dir flock、保持 Standby、不通知 Node；之后由 `bg-deploy.sh` 原有的“40 秒内没有 `standby-activated` 就重启旧实例”分支接手。缺表仍按空集处理，正常升级不会被误中止。启动时的读库仍是尽力而为，只多一条错误告警。
  - 验证：`cargo +1.86.0 fmt --check`、`clippy -p gateway-bin --all-targets -- -D warnings` 通过；`cargo +1.86.0 test -p gateway-bin` 全过，含新增的中止用例。手破 7 处拦下 4 处，**存活 3 处**：去掉重试；只吞粘性绑定表的错误；只吞凭据健康表的错误。新用例用的是关闭的端口，5 张表同时失败，所以分不出有没有重试，也分不出单表错误有没有各自传出。**未验证**：没有跑真实的 `bg-deploy.sh`；没有测数据库挂住（不是拒绝连接）时，3 次尝试加连接池超时会不会超过 40 秒窗口，超过时会走上面的重启旧实例分支。告警里的表名少了 `scheduler_` 前缀，只影响日志文字。
- **agy 1.5.28 的补丁特征；载荷文件原地替换后，授权状态缓存立即失效**（#3995，接管 #3919，dofastted）：
  - 改前：官方 agy 1.5.28 改了 `handleAuthResult` → `IneligibilityFromResult` 调用点的尾部布局，补丁工具在它上面报 `no matching gate signature`。`gemini-host.py` 的授权状态指纹不含 `craggemini`、`craggemini.payload.enc`、`crag-license-public.pem`，这三个文件被原地替换后，缓存的授权状态最多 30 秒不失效。
  - 改后：`scripts/gemini_agy_patch.py` 加上 1.5.28 的 x64 / arm64 特征；指纹加上这三个文件的 stat。1.5.28 **不进**钉选表，安装和重装仍只用 1.5.27 / 1.5.20，闭源内核也不认 1.5.28 的摘要。
  - 验证：`test:ci` 303/303；37 个关联 Node 文件里 4 个带失败，与 dev 基线逐项相同；21 个 Python 脚本退出码与基线相同。用真实官方二进制验证了三件事：1.5.27 / 1.5.20 的归档 SHA-512 与钉选表一致；dev 和本版各跑一次钉选安装，补丁后的 SHA-256 都等于钉选表；1.5.28 的 x64 / arm64 在 dev 上补丁失败，在本版上补丁成功、重复补丁结果不变、`restore` 后与原文件逐字节一致。手破 7 处：补丁特征 4 处被拦下；指纹 3 处首轮全部存活，补了 1 个用例后都被拦下。**未验证**：没有在真实 Gemini 宿主上部署，也没有测量缓存实际失效需要多久。
- **只改测试：AFO 入口创建 crag-debian13 不会落到免费内核，这条守卫恢复有效**（#3975，dofastted）：
  - 改前：`afo-runway.test.mjs` 在 dev 上 9 例只过 2 例（`ProxyPool` 找不到已打开的 PG18 单例），AFO 入口这一侧长期没有有效守卫。
  - 改后：夹具给 `ProxyPool` 传一个桩库，并新增 2 个用例固定以下行为：CRAG 准入拒绝时仍落在 `crag` 数据面，返回 200，槽位 `stopped` 并带 `start_error`；没有 KVM 时可以回退到 docker，但内核和数据面仍是 CRAG；显式指定 `runtime_type=kvm` 而 KVM 不可用时返回 409 `kvm_unavailable`。不改运行时代码。
  - 验证：11/11 通过（dev 上 2/9）；对 `panel-routes.mjs` 的创建路径手破 9 处，全部拦下。另外，读代码发现 `POST /vms/package` 整包导入的 CRAG 槽不会自动绑订阅，会停在 `license_required`。本版没有改它，等用户决定。

## 2.0.180 — 2026-12-12 · 修 v2.0.179 的 VM 详情接口崩溃（#3979）、Gemini agy 固定为 1.5.27 并逐项校验摘要（#3992，接管 #3988）、宿主无 bwrap 时维护线程不再崩溃（#3987）

本版把用户 12-12 点名的 #3987、#3988 一起发出，并带上 #3979：它修的是 v2.0.179 里 #3964 引入的真实崩溃，不想让这个崩溃再多留一版。**升级后需要做的事**：新增 PG 迁移 `035_credential_lifecycle_last_health.sql`（两列可空 TEXT，启动时自动应用）；Gemini 宿主要刷新维护 bundle（`prepare-gemini`）才会用上新的 agy 固定逻辑与维护诊断。

- **修 v2.0.179 的 `GET /api/panel/vms/:id` 崩溃，并让凭据的“最近不可用原因”重启后不丢**（#3979，DNAlec）：
  - 改前（v2.0.179）：`buildVmDetail` 在 `const summary = enrichVm(...)` 的初始化表达式里展开 `...summary`，只要该 VM 有 `status === 'active'` 的凭据生命周期行，详情接口就抛 `ReferenceError: Cannot access 'summary' before initialization`（#3964 引入）。`GET /api/panel/credentials/lifecycles` 调用不存在的 `rt.liveSnapshot()`（运行时只有 `fetchLiveSnapshot()`），缓存冷时 `liveNodesByKey` 恒为空；`last_reason` / `last_detail` 只在内存里，重启或蓝绿切换后丢失。
  - 改后：先 `enrichVm`、再用已初始化的 `summary` 计算实时健康并写回，顶层 `credential_lifecycle` 同步；列表路由优先 `fetchLiveSnapshot()`，VM 缺失且 provider 为 openai 时按 `codex_vm` 取节点；新增加法式迁移 `035`，仓储 SELECT / upsert（44 → 46 列）/ decode / normalize 同步，详情文本经 `sanitizeLifecycleDetail` 净化，原因变化而无新详情时清空旧详情。
  - 验证：在纯 dev 源码上运行新增用例直接复现该 `ReferenceError`，PR 上通过；`test:ci` 303/303；`database` 12/12、`panel-acl` 23/23、`pg-integration` 11/11；另 13 个关联文件带失败，通过数与 dev 基线逐项相同。手破 14 处拦下 9 处，**5 处存活**：详情里 `liveNodeState` 回退、列表路由“VM 缺失时按 provider 推断 codex_vm”、同步式 upsert SQL 的 ON CONFLICT、tracker 里的净化（仓储里还净化一次）、原因变化时清旧详情。**未验证**：没有在 `ph24` 或真实宿主上打开 VM 详情页；迁移 035 没有在已有数据的生产库上演练（两列均可空、`IF NOT EXISTS`，新旧实例并存时读写互不影响）。
- **Gemini agy 固定为 1.5.27（默认）与 1.5.20（回退），安装与重装不再拉官方“最新版”**（#3992，接管 #3988）：
  - 改前：`fetch-default-gemini.py --agy-only` 永远拉官方最新版，Google 发布 1.5.29 后补丁工具没有它的特征（`SignatureNotFound`），闭源内核又只按 SHA-256 严格认 1.5.9 / 1.5.20 / 1.5.27，新装宿主装不出可用的 agy；agy 缺失只报笼统的 `gemini_payload_incomplete`；维护诊断只比“最低版本”，不知道内核认不认这个摘要。
  - 改后：`scripts/gemini_agy_patch.py` 的 `AGY_SUPPORTED` 是唯一真源（下载地址、归档大小与 SHA-512、二进制大小、补丁前后 SHA-256），`classify_agy` 只按摘要判定、不执行二进制；`install_pinned_agy` 下载大小 / SHA-512、解包后未补丁 SHA-256、补丁后 SHA-256、安装后版本核对四道门禁全过才原子替换；`reuse_verified_agy` 让已装的受支持版本原样保留、不受支持的在重新安装时换成默认版本；`gemini_agy_missing` 从 `gemini_payload_incomplete` 拆出（面板指向「修复安装」）；维护诊断新增「Antigravity CLI 版本」一项，缺文件为失败、摘要不在表内为警告（不拦截创建环境，内核推理时会按摘要拒绝），宿主日志同步提醒。面板没有新增界面，只改了这一项的名称并加了两条说明。
  - **影响提示**：面板里**不提供**切换 agy 版本的按钮，也没有新的维护接口；#3988 原本的 `cli_version` 接口、守护进程切换分支与“不要求云下载授权”的例外在接管时一并去掉（按用户 12-12 “让用户几乎感觉不到安装与维护、面板更简单”的意图），所以授权边界与 v2.0.179 相同。已装受支持版本的宿主不会自动迁移，已在 1.5.20 的不会被升到 1.5.27；要换版本在宿主机运行 `fetch-default-gemini.py --agy-version <版本>`。有效载荷里摘要不在表内的 agy，重新安装（`prepare-gemini` 或载荷损坏后的修复）才会换成默认版本，`update_cli` 在载荷已是当前发行版时仍是空操作。旧版维护 bundle 没有新诊断项，刷新后才有。`deploy/payload.json` 不变。
  - 验证：`test:ci` 303/303；37 个 Node 关联文件里 4 个带失败，与 dev 基线逐项相同，`gemini-maintenance-install-contract` 在 dev 基线 18/20、本树 20/20；21 个 Python 脚本退出码与基线一致；web `tsc` 无输出、受影响的 vitest 通过。手破 24 处（四道摘要门禁含下载与离线各自的大小 / SHA-512、版本白名单、摘要分类 3 项、诊断两条分支与缓存两处、宿主 2 处与 `routes.mjs` 2 处、web 4 处），首轮 1 处存活（`gemini-recovery.ts` 去掉 `gemini_agy_missing` 无测试发现），补 1 行断言后拦下。**未验证**：没有在真实宿主上拉 1.5.27 / 1.5.20 并补丁，也没有在面板上看诊断项；作者称摘要来自内核登记值并用仓库补丁工具复算，我没有独立复核；`gemini-maintenance-smoke.py` 需要真 root，本地没跑，交 CI。
  - 接管说明：#3988 的 `ci` / `backend` 是红的，不是它的生产改动导致。`gemini-maintenance-install-contract.test.mjs` 的 agy 版本探针用例在 CI 的隔离运行器里失败：`deploy/install.sh` 的 `trusted_agy` 会检查到 `/` 的每一级祖先，而 harness 只清了临时目录本身的 group/other 可写位，`/tmp`（1777）仍判不可信；**纯 dev 经同一入口也是这 2 个失败**，该文件不在 `test:ci` 核心集里，只在 PR 改到它时才跑，所以一直潜伏。#3992 保留作者的 3 个提交，修了这个 harness，并按上面的意图把“手动切换”整条链路去掉，相对 dev 由 24 个文件 +2101 / −434 变为 19 个文件 +794 / −364。
- **宿主 PATH 里没有 `bwrap` 时，Gemini 维护线程不再崩溃**（#3987）：
  - 改前：`Maintenance._host_path` 对传入的 `Path` 调 `str.lstrip`，`inspect_static_sandbox` 把 `GEMINI_BWRAP_ENTRY`（`Path` 常量）传进来会抛 `AttributeError: 'PosixPath' object has no attribute 'lstrip'`；只在 PATH 里找不到 `bwrap` 时才求值，所以崩的恰好是依赖还没装完、最需要“缺 bubblewrap”诊断的宿主（真实宿主的 journal 里连续出现该堆栈）。
  - 改后：`os.fspath(relative).lstrip("/")`，同时接受 `str` 与 `os.PathLike`；其余 8 个调用点本来就传 `str`。
  - 验证：`test_gemini_apparmor.py` 18/18；6 个 Python 与 2 个 Node 关联测试通过；手破 2 处（还原 → 新增 2 个用例 ERROR；去掉 `.lstrip("/")` → 6 FAIL + 1 ERROR）。**未验证**：没有在真实宿主上部署。

## 2.0.179 — 2026-12-12 · Gemini 授权改为 agy 终端登录、控制面升级到 Node 24，另含 Gemini 测试后恢复、按账号目录限模型、custom-erofs 槽停机提速与清理脚本（#3964、#3978、#3981、#3986、#3973、#3982、#3984）

- **Gemini 授权改为面板里的 `agy` 终端登录；`POST .../authorization` 下线**（#3981、#3986，dofastted）：
  - 改前：Gemini Google OAuth 由 `gemini-host.py` 在后台跑 `Login(Agy)`，面板经 `POST` / `PUT /api/panel/gemini/environments/:id/authorization`（`authorize` / `complete`）发起和完成授权，看不到登录过程的输出。
  - 改后：面板打开沙箱里的 `agy --mode plan` 交互终端（`terminal-ticket` 带 `login: true`，经 WebSocket 连接），自动选择 Google OAuth 并取出授权链接；用户把回调链接或授权码粘回终端后，由 `commit_login_terminal` 落盘，再异步初始化模型与账户。`authorize` / `complete` 两条服务路径删除。
  - 影响提示：**对外接口有变化**。`POST /api/panel/gemini/environments/:id/authorization` 现在返回 404；`PUT` 只做 RT 或凭据 JSON 的重新授权，两者都不带时返回 400。`/api/integration/v1/gemini/environments/:id/authorization` 仍原样转给面板路由，集成调用方同样受影响；#3986 已把 `docs/INTEGRATION_API.md` 的 `credentials:write` 说明与这两行路由改成新行为（`POST` 404、`PUT` 无 Refresh Token 时 `400 gemini_oauth_import_invalid`）。`src/lib/afo/gemini-mock.mjs` 的 mock 兼容分支保留。
- **Gemini 槽测试对话成功后完整恢复调度，账号升级后重拉模型；面板直接显示不可用原因**（#3964，dofastted；并入未合的 #3866、#3944）：
  - 改前：固定到某个槽的诊断请求（`x-kin-vm` + 诊断 UA）会被冷却或闸门跳过，或者被池级 `503 pool_unavailable` 盖住该槽真实的上游错误；测试对话成功后不清除冷却、不可调度标记、Rust 侧限制与健康记录；账号从 Pro 升到 Ultra 后，新解锁的模型不会重新拉取；VM 列表“权重”列的不可用原因只在鼠标悬停时显示。
  - 改后：固定槽的诊断请求只对该槽绕过冷却与闸门、不转移到别的节点，错误按该槽真实的上游错误返回；`x-kin-vm: gemini:<id>` 规整为 `gemini_env:<id>`。`POST /api/panel/gemini/environments/:id/test-chat` 在宿主模型列表刷新前，也能直接测策略里已启用、未屏蔽的模型（停用或未知的模型仍返回 `409 gemini_model_unavailable`）。测试成功后清除阻断、取消 `auto_stop`、清除 Rust 侧限制（`clearBan`）、记录健康 200 并同步调度器；只有槽带着不可调度标记、或自动停止已经完成时，才把 `schedulable: false` 改回可调度。轮询到测试完成前，先让宿主强制重拉 `agy models`（`force_pull_models` / `tier_changed` / `eligibility_recovered`）再同步槽的模型。`POST /api/panel/vms/:id/test-chat` 成功后同样恢复。`/api/panel/credentials/lifecycles` 新增 `current_health_reason` / `current_health_detail` / `current_availability`，健康的凭据不再带着过期的历史错误；生命周期页、凭据生命周期面板、池成员页与 VM 列表“权重”列直接显示不可用原因。
  - 影响提示：测试对话成功会清掉该槽的冷却与 Rust 侧限制；真实账号从 Pro 升到 Ultra 后的模型同步只用宿主与 HTTP 的模拟验证过。
- **Gemini 节点按自己账号的模型目录限制可接的模型**（#3974 panjinhe，接管为 #3978）：
  - 改前：Rust 网关直接向 kin-scheduler 取节点，没有控制面那层按账号模型目录的预筛，会把 `gemini-4-neon` / `gemini-4-carbon` 请求派给只有 hydrogen 的账号，worker 回 404 且不换号（作者统计一个生产池 40 小时约 380 次）。
  - 改后：控制面给“目录里缺少别的账号提供的 Google 模型”的 Gemini 节点生成 `model_allowlist`（原始 id、折叠后的公开 id 与指向它们的别名，过滤被屏蔽的 `-disabled` / `tab_*`），随节点配置与每次遥测发给 kin-scheduler；目录完整或没有目录的节点不受限制，第三方（Claude）模型的缺口不计入。
  - 影响提示：遥测里的空列表 `[]` 会替换节点配置里的旧列表；只改控制面（`model-catalog.mjs`、`scheduler-runtime.mjs`），没有改 Rust 代码。
- **custom-erofs KVM 槽停止时直接让客机 init 关机，不再白等 25 秒**（#3973，dofastted；#2783）：
  - 改前：`kin-kvm-entry` 收到 SIGTERM 后只发 QMP `system_powerdown`，再等满 `KIN_KVM_POWERDOWN_WAIT_SEC`（默认 25 秒）才 `quit`。custom-erofs 客机的 PID 1 `kin-guest-init` 只接 `TERM INT PWR`，镜像里没有程序处理 ACPI 电源键事件，所以每次停止或重启这类槽都白等 25 秒后被强关，状态盘没有走 `shutdown_guest` 的 sync 与卸载。
  - 改后：新增 `guest_term_init`：仅当 `KIN_KVM_MODE=custom-erofs` 时，经 `kin-guest-exec` 在客机里 `kill -TERM 1`（`timeout` 默认 5 秒，`KIN_KVM_GUEST_TERM_TIMEOUT_SEC` 可调），成功就不再发 ACPI 事件；失败、超时、工具缺失或客机 sshd 未起时，回到原来的 `system_powerdown` + 等待 + `quit`。`legacy`（systemd 客机）不变。
  - 影响提示：只改 `kin-kvm` 镜像里的入口脚本。推送到 `main` 后由 `guest-images.yml` 重建镜像，已在运行的槽要等槽重建后才用上。建议先在 `ph24` 重建一台 custom-erofs 槽，确认停止日志出现 `SIGTERM: guest init asked to shut down`、且不再有等满 25 秒后的 QMP `quit`，再换其余槽。回滚：把 `kin-kvm` 镜像退回上一个 tag。
- **控制面升级到 Node 24 LTS，并升级 JS / Web / Go 依赖；载荷改钉 `payload-2026.12.10-worker-deps-cc337`**（#3863 dofastted，接管为 #3982）：
  - 改前：控制面镜像、CI 与发版流水线用 Node 22，`worker/` 与 Go 构建用 1.25；`deploy/payload.json` 钉 `payload-2026.12.10-worker-cc337`。
  - 改后：`Dockerfile` 的 web 构建、载荷拉取与运行时三个阶段，以及 `deploy/Dockerfile.arm64-control`（带摘要）都换成 `node:24-bookworm-slim`；`test.yml` / `release.yml` 用 Node 24；Go 构建镜像与 CI 换到 1.26（`worker/go.mod` 为 `go 1.26.0`，`golang.org/x/*` 升级）；`ioredis` `^6.1.1`、`ws` `^8.23.2`，`web` 升级到 `react` 19.3.1、`vite` 8.2.6 等。`release` 改为 `payload-2026.12.10-worker-deps-cc337`，重钉 `kin-oauth-auth`、`kin-worker`、`kin-egress`、`kin-slot-gate`、`cli-node`（`2.1.337`），`deploy/arm64-cli.json` 的 `cli_sha256` 同步；CRAG 仍为 `6.0.20`，`crag_release` 不变。
  - 影响提示：控制面容器的 Node 大版本从 22 变为 24，新镜像构建时按 `payload.json` 带上这 5 个新二进制。没有在 `ph24` 或任何真实安装上升级过这批二进制，Docker 槽、KVM 客机、custom-os 客机都没有运行证据；`arm64-native-cli` 作业被跳过，`arm64-cli.json` 的新摘要只与 `payload.json` 互相一致，未经 ARM64 构建验证。回退：把 `payload.json` 的 `release` 与 5 个条目钉回 `payload-2026.12.10-worker-cc337`。
- **新增工作树与 Rust 编译缓存清理脚本**（#3984，dofastted）：
  - 改前：工作树靠手动逐个回收，能否删除要自己查 PR 状态、工作区与未推送提交；Rust 编译缓存没有统一的检查入口。
  - 改后：`node scripts/wt-gc.mjs` 列出全部工作树及去留理由，加 `--apply` 才回收；只回收 PR 已合并（或 HEAD 已在 `origin/dev`）、工作区干净、没有未推送提交、闲置超过 6 小时且不是 AFO 的工作树，用不带 `--force` 的 `git worktree remove`，另一侧（WSL / Windows）登记的交给那一侧的 git，远端分支只在加 `--delete-remote` 时删除。`bash scripts/rust-cache-gc.sh` 报告磁盘与 `mbx` 缓存占用，加 `--apply` 才调用 `mbx gc`，有 `cargo` / `rustc` 进程时拒绝执行。用法写在 `docs/DEVELOPMENT.md`。
  - 影响提示：开发用脚本，会随 `scripts/` 进入镜像，但运行时不调用。
- **验证**（合并提交，v2.0.178 之上为 #3964、#3978、#3981、#3973、#3982、#3984、#3986；验证基线 `origin/dev` `caf68ada6`）：
  - 合入后 `dev` 的推送 CI：`da58834c6`（含 #3982 及之前全部）`backend`、`web`、`rust`、`go`、`pg-redis-integration` 全部通过；`983cc7c81`（再加 #3984）`backend` 通过，其余按改动范围跳过；`caf68ada6`（#3986）只改文档。
  - 各 PR 合并前的验证（详见各自验收评论）：#3964 Rust `fmt` / `clippy` / `test`、`web` `test:ci` 144/144 与构建、关联 Node 与 Python 测试通过，手破 3 项被拦下。#3978 `test:ci` 302/302、`scheduler-m3-runtime` 30/30，手破 11/11 被拦下。#3981 `test:ci` 302/302，16 个关联 Node 文件与 14 个 Gemini Python 测试与 dev 基线一致；合并方没有做独立手破，只沿用作者 1 项（授权链接 `state` 校验）。#3973 `test:ci` 302/302，引用 KVM 入口的 23 个测试文件与基线对照只有 `kvm-runtime` 多 1 例；手破沿用作者 8 项，合并方未复跑。#3982 载荷 24 个条目的大小与摘要逐个对 GitHub 发布核对、5 个重钉资产本地重算一致；手破 3 项存活 1 项（`release` 标签改回旧值没有测试拦下，属已有缺口）。#3984 Node 24 与 Node 22.23.5 各 8/8，手破 8/8 被拦下。
  - 未验证：`ph24` 部署与金丝雀；真实宿主机上的 `agy` 终端 Google OAuth 与浏览器 `xterm.js`；真实账号 Pro→Ultra 升级后的模型同步；真机 KVM 停止；新载荷二进制在 Docker 槽 / KVM 客机 / custom-os 客机上的运行；ARM64；全量 `node --test test/unit`。

## 2.0.178 — 2026-12-12 · 配额守卫：“未命中缓存”的水位线改为随在途请求回收，不再因 4096 上限被挤掉（#3969）

- **已验证缓存读的未命中水位线，只在作用域里还有更早的在途请求时保留**（#3969，DNAlec）：
  - 改前：`VerifiedQuotaReads` 用一个上限 4096、先进先出淘汰的 Map 记“未命中缓存”的水位线（该请求的发出时间）。大量不同会话同时未命中时水位线会被挤出；之后一个更早开始、更晚返回的“命中”请求就能把过期的已验证缓存证据写回去，大冷启动守卫因此少估算未缓存量。
  - 改后：`begin` / `finish` 在 `handle-protocol.mjs` 里围着 failover 运行（`finish` 在 `finally` 里，抛错与提前返回路径也会回收）；水位线只在同一作用域里还有“更早或同时开始、尚未结束”的请求时才保留，请求结束时按最早的在途请求剪掉不再需要的水位线。不再有 4096 上限。`remember` 从 `acceptAssistantHop` 之后挪进 `try` 里，我核对了 `finalizeAssembledAssistantHop` 只改 `ok` / `terminalState`，不改 `finalState`、`usage`、`accountId`，且 `responseSent` 只出现在 `policy_block`，所以前后等价。
  - 影响提示：只影响大冷启动守卫（`quota.guard_large_cold` 开启且有公开会话）在高并发下的边缘排序；阈值与 `uncachedTokens` 判断不变。
- **验证**（合并提交，v2.0.177 之上仅 #3969；验证基线 `origin/dev` `7d35f0cac`）：
  - `npm run test:ci` 302/302；`cache-prefix` 34/34；`refusal-session-block` 29/29、`api-channel-routing` 50/50、`error-class` 31/31、`crag-v4-protocol-invariants` 8/8、`health-probe` 44/44、`gemini-request-log` 62/62、`outbound-log-envelope` 47/47，与 dev 基线逐项一致；`native-handoff`、`convert-stream`、`persona-outbound-contract`、`key-model-allowlist`、`handle-codex-reliability` 在 dev 基线上就有同样的失败，`quota-critical-band` 整文件因 `createDatabase` 已不存在而加载失败。
  - 手破 11 项：3 项被拦下，**5 项存活**（`finish` 不剪水位线、请求自己算作更早的在途请求、`finish` 不从在途表删除自己、空表不清理、无更早在途请求时不删旧水位线）——我判断这 5 项在真实调用序列下只影响内存回收、不影响可观察结果，类里没有暴露大小，没法用行为断言；`handle-protocol` 里去掉 `begin` / `remember` / `finish` 任一处没有测试会红（dev 上本来就没有测试经 `handleProtocol` 走到“已验证缓存读”路径，不是本 PR 引入的缺口）。
  - 未验证：真实多会话并发流量；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.177 — 2026-12-12 · 集群：蓝绿切换后排空中的控制器不再删掉新 leader 的中继 socket；健康检查不再因会话池被占满就把节点判为不健康（#3963，接管 #3921）

- **排空中的控制器不再碰 leader 的中继 socket**（#3921 panjinhe，接管为 #3963）：
  - 改前：蓝绿切换后，已交出 leader 身份的控制器仍会调用 `ensureSlotRelays` 重建中继。`SocketRelay.start()` 被拒后，`ensureSlotRelays` 的 catch 里对从没绑定过的中继调用默认的 `stop()`，此时记录的 inode 为空，`rmSync` 把新 leader 刚绑好的 `kernel.sock` / `worker.sock` 删掉，该槽的所有 kernel / worker 调用随即 `ECONNREFUSED`。我在 dev 上用最小脚本复现：`leaderSocketAfterStop: false`。
  - 改后：`SocketRelay` 新增 `canBind`（`ClusterManager` 默认跟随 `handoverRole() === 'leader'`），非 leader 的 `start()` / `restart()` 抛 `relay_not_leader`；从没绑定过的中继 `stop()` 不再 unlink；判断“路径上是不是我们的文件”由 inode 改为 inode + dev + ctime（对端先 unlink 再绑定，常会拿到刚释放的同一个 inode 号）；`ensureSlotRelays` 的失败清理与 `dropSlotRelays` 在非 leader 身上不再删除文件。复现脚本在合并树上得到 `leaderSocketAfterStop: true`。
- **健康检查不再因“忙”重启或否定节点**（同一 PR 的后续提交）：
  - 改前：SSH 会话池的 5 个长连接名额全被活着的中继流占住时，本地 `/_ping` 排在它们后面超时，健康检查报 `docker.ok=false`，`placement.mjs` / `auto-placement.mjs` 因此跳过一个只是忙的节点（这一行为在该 PR 之前就存在）。
  - 改后：中继仍占着自己的路径且长连接名额已满时，报 `ok: true` 并带 `relay: { busy: true, error }`，不重启中继；中继确实丢了路径（不是我们的文件、或没人监听）才在 leader 上重绑，非 leader 只报告不重绑；其它错误（例如超时）只报告，不重启，以免切断健康的连接。
  - 影响提示：集群节点的健康视图里可能出现 `relay.busy`；非 leader 控制器遇到被占用或丢失的中继路径会报 `relay_not_leader` 或不可用，而不是自己重建。
- **接管时补测试**（只改测试，不改生产代码）：作者的 14 条规则里，原用例只拦下 6 条；补了 `restart()` 在失去 leader 身份后必须拒绝且不先停掉自己、`stop()` 遇到“同 inode 号、新 ctime”的文件不删、`ClusterManager` 默认 `canBind` 跟随蓝绿角色、健康检查本身不在非 leader 上调用 `restart()`、非 leader 在会话池被占满时仍把已丢失的中继报为不可用，加上这些后 14 条里 11 条被拦下；剩下 3 条（两条重复防线、一条在关闭链路下等价的变异）已在 PR 里说明。
- **验证**（合并提交，v2.0.176 之上仅 #3963；验证基线 `origin/dev` `81503d2fd`）：
  - `npm run test:ci` 302/302；`cluster-bridge-lifecycle` 27/27（dev 基线 14/14）、`cluster-node-edit-input` 11/11、`cluster-direct-link` 9/9、`cluster-edit-routes` 9/9、`cluster-placement` 35/35、`cluster-docker-relay-purpose` 3/3、`cluster` 24/24、`handover` 13/13、`remote-fs` 4/4、`unix-bridge` 10/10、`slot-recovery` 29/29；`cluster-node-edit` 0/1 与 `panel-vm-delete` 8/10 在 dev 基线上就失败，与本版无关。
  - 未验证：真实蓝绿切换（两个控制器、真实 SIGUSR1 / SIGUSR2）与真实 SSH 节点；`ph24`；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.176 — 2026-12-12 · 面板 `codex.user_agent` 现在同样作用于控制面自己发往上游的 Codex 请求（#3955）

- **Codex：面板手填的上游 User-Agent，覆盖控制面自己发往 OpenAI 的请求**（#3955）：
  - 改前：面板 `codex.user_agent` 只经 `codexKernelRequestOptions` 递给共享内核，只作用于推理请求（HTTP 与 `prefer_websocket` 握手，用钉选的真实内核 0.5.6 实测过，这部分一直是对的）。控制面 Node 侧自己发往上游的请求不读它：OAuth 换票（刷新）与授权码兑换、额度探测与重置券、搜索与生图的直连兜底（`postCodexJson`）、测试对话与目录同步里的 401 换票，都写死 `codex_cli_rs/0.170.0 (linux x86_64)`；额度探测与重置甚至根本不带 `user-agent`，只带 `originator`。
  - 改后：新增 `codexUserAgentOverride(routing)`（`auto`、空、非字符串返回 null）与 `codexIdentityFromUserAgent(ua)`（取第一个产品标记，与内核 `product_token` 规则一致）。面板手填 UA 时，上述请求都带这个 UA；搜索/生图直连的 `originator` 与 `version` 取自手填 UA 的产品标记（上游校验 originator 与 UA 前缀一致），UA 没有可用产品标记时保留默认值。**面板填 `auto`（默认）时，所有请求头与改前完全一致，没有行为变化。** `docs/PANEL_API.md` 同步说明。
  - 影响提示：只有手填过 `codex.user_agent` 的实例，OAuth 换票/兑换与额度探测发给 OpenAI 的 UA 会随之改变；手填值写得不规范时（例如没有 `name/version` 形式的首个标记），这几处请求头里的 originator/version 仍用默认值。
  - **已知边界（本版没修）**：共享内核的账户操作（search / images / usage）沿用该账号**最近一次推理**所用的 UA，这是内核有意设计，不是本版引入。因此内核重启后到该账号第一次推理之前、以及面板改值后到下次推理之前，账户操作仍是内置值或旧值。要修需要给闭源内核的 `AccountEnv` 加 UA 字段并重钉 `deploy/payload.json`，属架构评审边界，本版不动。
- **验证 #3955**（合并提交，v2.0.175 之上仅 #3955；验证基线 `origin/dev` 400f6ddc3，验证树第一父 == dev、第二父 == PR 头，已用程序核对）：
  - GitHub Actions 在 PR 头上：`ci`、`backend` 通过（`rust` / `go` / `web` 因改动范围跳过）。
  - 本地合并树：`biome check` 15 个 `.mjs` 通过；`npm run test:ci` 13 个核心文件 exit 0；PR 触及的 6 个测试文件 `codex-credential-state` 13/13、`codex-models` 15/15、`codex-oauth` 6/6、`codex-route` 9/9、`scheduler-m3-cutover` 10/10、`vm-test-chat-billing` 17/17。
  - 手破：迁移后对 19 处接线逐项破坏（每处只破一条规则），对应测试文件全部变红、恢复后变绿，涉及额度头构造、探测/重置/重新查询三条路径的换票、搜索直连的 UA/originator/version/调用点、测试对话与目录同步的 401 换票、授权码兑换。一处脚本锚点因格式化没匹配到，脚本报错而不是静默跳过，按真实文本重做后确认被拦下。
  - 这个 PR 首个提交的 CI 曾红：CI 会跑 PR 改到的测试文件，而 `handle-codex-search`、`openai-quota`、`vm-test-chat-codex` 三个文件在 dev 基线上本来就有红用例（调用已移除的 `openDatabase` / `createDatabase`，或断言过时）。追加提交把这三个文件还原为与 dev 零差异，用例迁入 dev 上全绿的现有文件，不新增测试文件。**这些基线红灯没有修，仍在 dev 上**。
  - 没有直接用例守住的接线点：`panel-api.mjs` 三处（额度刷新、重置、探测）、`panel-routes.mjs` 五处（导入换票、重新换票、授权码兑换、导入后目录同步、“同步目录”按钮）、`catalog-monitor.mjs` 透传、`handle-codex.mjs` 生图调用点与推理侧换票调用点；它们与已手破的调用点同形，静态核对过位置与数量，但没有被测试直接拦住。
  - 未验证：没有在 `ph24` 或真实 OpenAI 上游上验证 OAuth 换票/额度探测带手填 UA 的效果；全库 `test/unit`（563 个文件）没有全量运行，只跑了核心集与会 import 被改模块的测试文件。

## 2.0.175 — 2026-12-11 · Gemini 4 内置费率更新为平价（#3954，接管 #3951），models.dev 与管理员覆盖不再继承内置的长上下文档

- **Gemini 4 内置费率改为平价，并去掉内置层向 models.dev / 覆盖层回填 `tiers`**（#3951 FaneLAU，接管为 #3954）：
  - 改前：`gemini-4-neon` 内置为 `2/12/0.2` 且带 >200k 档（`4/18/0.4`），`gemini-4-argon` 为 `1.25/10/0.125` 带 >200k 档，`gemini-4-hydrogen` 为 `0.5/3/0.05`，都是占位值；另外 `price-catalog.mjs` 的 `fillGaps` 在 models.dev 或管理员覆盖层没有写 `tiers` 时，会把内置层的 `tiers` 补上去，于是 models.dev 的新基价会和旧的长上下文档拼在一起（例如 neon 在 20 万 token 以内按 `3/15/0.15`，超过后跳到 `4/18/0.4`），管理员也没法用覆盖清掉内置档。
  - 改后：`gemini-4-neon` `3/15/0.15`、`gemini-4-argon` `4/20/0.2`、`gemini-4-hydrogen` `1.5/7.5/0.075`，均为 100 万上下文内平价，没有 >200k 档（`gemini-4-carbon` 未改，仍是 `4/20/0.2` 加 OAuth 渠道 3 倍）；`fillGaps` 不再回填 `tiers`，models.dev 与覆盖层省略 `tiers` 即表示平价，优先级按文档的“覆盖 > models.dev > 内置”。
  - 影响提示（**计费行为变化**）：超过 20 万 token 的 gemini-4-neon / argon 请求不再按长上下文档计价；hydrogen 费率上调；**`gemini-2.5-pro` 在同步 models.dev 之后也不再叠加内置的 >200k 档**（models.dev 里它是无 tiers 的 `0.75/3.75`），账单页上同一请求的金额会变。不在 models.dev 主条目里的 `gemini-3-pro`、`gemini-3.1-pro`、`gpt-5.6-cyber`、`gpt-5.5-cyber` 仍走内置层，`tiers` 保留；其余带 tiers 的 13 个内置模型（`claude-haiku-5-5` 与 12 个 `gpt-*`）models.dev 自带相同的 tiers，数字逐项相等，不受影响。已产生的历史用量日志不会重算。
  - 接管时补测试：作者原用例改错 `argon` 的输出与缓存读、`hydrogen` 的输出与缓存读这 4 个数字时全部仍然通过，补了一条把 4 个 gemini-4 模型的 `input / output / cache_read` 与“无 tiers”逐一钉住的用例。
- **验证**（合并提交，v2.0.174 之上仅 #3954；验证基线 `origin/dev` `282fe196d`）：
  - `npm run test:ci` 302/302；`price-catalog` 22/22（dev 基线 19/19）、`pricing` 59/59、`pricing-view` 1/1、`gemini-model-split-quota-billing` 15/15、`gemini-model-policy` 22/22、`cache-ttl` 33/33、`gemini-request-log` 62/62、`openai-usage` 14/14、`zero-usage-contract` 29/29；`crag-opt2a-upgrade-bridge` 14/17，失败的 3 个在 dev 基线上同样失败。
  - 数字依据：线上 models.dev（12-11 取得）里 `gemini-4-neon` `3/15/0.15`、`gemini-4-argon` `4/20/0.2`、`gemini-4-hydrogen` `1.5/7.5/0.075`，均无 tiers；手破 10 项（9 个费率数字 + 回填那一行），作者头上 4 项存活，补用例后 10/10 被拦下。
  - 未验证：Google 官方价目页（只核对了 models.dev）；管理面板上对 `gemini-2.5-pro` 做一次 models.dev 同步后看账单页；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.174 — 2026-12-11 · Rust 数据面：账号侧上游失败换号且不再把上游原文回显给客户端（#3950，接管 #3945）；新增“非政策类上游 400 封会话”开关，并修正它在生产里读不到

- **账号侧上游失败换号，对外统一措辞**（#3945 panjinhe，接管为 #3950）：
  - 改前：Claude 预首帧 SSE 的 `authentication_error` / `permission_error` 经 `from_canonical` 后不可重试，不会换号；换号预算用尽或没有其它账号时，`write_error_as` 会把最后那个账号的上游原文原样返回给客户端（例如 Gemini 的 “Verify your account to continue.”、“license invalid”、Claude 的 “OAuth access token has been revoked.”、“This request would exceed your account's rate limit.”）。
  - 改后：封禁 / 鉴权失效 / 429 / 额度耗尽被视为账号侧失败，强制可重试（换号继续）；会话家节点对限流与额度耗尽同样让出家节点（与封禁、鉴权失效一致）。最终对客户端返回统一的 503 `pool_unavailable`（“号池当前没有可用账号”）或 429 `pool_rate_limited`（“号池账号均被上游限流，稍后再试”），`crag_license_denied` 同样改写为 503；上游原文仍进使用日志与失败报告。Google AI Plan 自己的按模型限额文案（网关自己的措辞）原样透出。
  - 影响提示：**只有一个账号的部署**遇到封禁 / 验证类失败时，客户端看到的是“号池当前没有可用账号”而不是上游原文，要看原因需查使用日志。
  - **接管时收窄**（机器人评审 P1，成立）：明确的内容政策拒绝（usage policy / content filter / unable to respond，复用已有的 `classify_upstream_400_error` 判据）即使以 403 `permission_error` 到达，也不强制换号、不改写原文，保持请求级处理；其它账号侧情形（封禁、鉴权失效、限流、额度、组织停用、账单 400）按作者设计不变。
- **新增开关 `refusal_upstream_400_block_enabled`（默认开，行为不变）**：关闭后“非政策类上游 400（结构错误、未知错误等）封会话 10 分钟”不再触发，政策拒绝仍受 `refusal_session_block_enabled` 控制；Rust 数据面、Node 的 `recordUpstream400SessionBlock` 与 Gemini 路径都认它，`PUT /api/panel/refusal-guards` 接受 `upstream_400_block_enabled`。
  - **接管时修了一个让开关不生效的缺陷**（机器人评审 P2，成立）：生产里读取风控策略的两个加载器（Rust `risk_store.rs` 的 `REFUSAL_POLICY_SETTING_KEYS`、Node `unified-pre-dispatch.mjs` 的同名列表）只认固定的 7 个键，新键不在其中，面板里关掉后读到的永远是缺省 `true`；已加入两个列表，并各补一条走生产加载器的用例（Rust 真实 PG、Node 不带 settings 句柄的异步读取器）。
- **验证**（合并提交，v2.0.173 之上仅 #3950；验证基线 `origin/dev` `b0600fe16`）：
  - Rust：`cargo fmt --check`、`clippy -p gateway-risk -p gateway-upstream -p gateway-store -p gateway-bin --all-targets -- -D warnings` 通过；这四个包 `cargo test` 377 通过 0 失败（含真实 PG 的 `store_integration`）。Node：`npm run test:ci` 302/302；`refusal-session-block` 29/29、`jev-intercept` 76/76、`gemini-request-log` 62/62、`outbound-log-envelope` 47/47、`gemini-scheduling-status` 35/35、`scheduler-m1b-pool-prompt` 10/10。
  - 手破 12 项（作者改动 6 项、接管改动 6 项）全部被拦下；其中作者改动里“家节点分支条件改回只看封禁 / 鉴权失效”原先存活（没有用例走到家节点的失败处理），接管时补了直接调用 `resolve_unified_pre_commit_failure_inner` 的用例；接管改动里“政策判定恒为真”原先存活（非 400 状态下分类器只会对政策拒绝返回结果，两者等价），补了账单 400 用例后被拦下。
  - 未验证：真实 Anthropic / Gemini 上游返回政策类 403 的正文（收窄依据是已有分类器，不是线上抓取）；作者自述该改动已在其生产（afo-runway 2.0.166）自 12-11 13:27 UTC 起运行，未核实；`ph24`；Node 22 容器复跑；全量 `node --test test/unit` 与 `cargo test --workspace`。

## 2.0.173 — 2026-12-11 · “Unable to Respond”拒答文案按实际处置如实表述，并救活 `jev-intercept` 整文件测试（#3946，接管 #3923）

- **“Unable to Respond”拒答文案跟随实际处置**（#3946，在 karmaxteq 的 #3923 之上接管并补测试）：
  - 改前：上游返回 “Unable to Respond” 时，对外错误信息与各商用预设里的文案写死“已封锁当前会话”。会话封锁开关关闭、或只封了设备时，客户端仍被告知“会话已封锁”，与实际记录的处置不符。
  - 改后：文案里的 `{punishment}` 由实际记录的处置决定：封了会话为“已封锁当前会话”、封了设备为“已封禁当前设备”、都没封为“本次请求已拒绝”；`upstreamRiskClientError` 对 `upstream:unable_to_respond` 走同一个文案解析器，预设预览按“封锁会话”渲染。调用点 `handle-protocol.mjs` 与 `handle-codex.mjs` 传入的是 `logBag._riskPunishment`，处置在 `observeUpstreamRisk` 阶段就已写入，早于文案生成。
  - 影响提示：对外的拒答措辞变化；依赖这句固定文案做字符串匹配的客户端会受影响。网关的封锁行为本身没有改变。
- **测试：`jev-intercept.test.mjs` 恢复运行**：该文件自 12-09 退役 SQLite 起因 `createDatabase` 已不存在而整文件加载失败（0/1），作者把它迁到 PG 测试库，76 个用例重新运行；本版另补 1 条“只封设备”的文案断言。
- **验证**（合并提交，v2.0.172 之上仅 #3946；验证基线 `origin/dev` `719a10589`）：
  - `npm run test:ci` 302/302；`refusal-session-block` 27/27、`jev-intercept` 76/76（dev 基线 0/1）、`jev-account-scope` 13/13、`jev-strip-reminders` 4/4、`gemini-scheduling-status` 35/35、`scheduler-m1b-pool-prompt` 10/10。
  - 手破 5 项（网关不再走文案解析、解析器忽略实际处置、丢设备封禁一支、预设预览留占位符、首个预设仍硬编码“已封锁”）：作者头上 4 项被拦下、**设备封禁一项存活**，补测试后 5/5 被拦下。
  - 与纯 dev 同样失败的 4 个文件（`distill-detect`、`refusal-guard`、`usage-profile`、`request-redis-opt` 各 0/1，同属 `createDatabase` 已不存在的退役夹具）未动，另案处理。
  - 未验证：真实上游触发 Unable to Respond 的会话；`ph24`；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.172 — 2026-12-11 · 槽位身份查询记住“表里没有”的 id，省掉主线程同步 PG 往返（#3941，接管 #3938）；Gemini host 响应上限由 512 KiB 提到 8 MiB，修复环境数超过约 51 个后的 `gemini_host_protocol_error`（#3929）

- **槽位身份注册表：记住查不到的 id，省掉主线程同步 PG 往返**（#3941，在 #3938 之上接管并补测试）：
  - 改前：`createSlotIdentityRegistry` 只缓存查到的行，查不到的 id 每次都回库；Gemini 查身份（`slotIdentityOf`、`listEnvironments`、遥测 `pushTelemetryNow`）会先按槽 id 查一次必然落空的 env id，于是每个 env、每一轮都多一次阻塞主线程的同步 PG 往返。作者在生产（2.0.166）60 秒 CPU profile 里记录的数据：同步 PG 往返 `_rpc` 自身占 8.4%，挂上本改动后降到 5.3%（作者自述，我没有核实）。
  - 改后：`getBySlotId` / `getByRawId` 查不到时把这个 id 记 30 秒；本进程写入经 `cacheRow` 立即清掉；`reload()` 清空；最多记 20000 个，超过就清空。
  - 影响提示：别的控制器（蓝绿重叠期）写入的新行，最多 30 秒后才在本进程可见（作者在 PR 里写明的取舍）。本进程内所有写 `slot_identities` 的路径我都读过，都经过 `cacheRow`；同步 PG 层出错时是抛异常，不会被当成“查不到”缓存 30 秒。
- **Gemini host 响应上限 512 KiB → 8 MiB**（#3929）：
  - 改前：`host-client.mjs` 与 `routes.mjs` 各有一份 512 KiB 字面量；host 里有约 51 个以上 Gemini 环境时，列表响应（作者实测 527,343–541,641 字节）超限，`GET /api/panel/gemini`、`POST /list`、调度器目录刷新与用量探测都返回 `gemini_host_protocol_error`。
  - 改后：上限为导出常量 `GEMINI_HOST_MAX_RESPONSE_BYTES = 8 MiB`，两处共用；超过 8 MiB 仍报 `gemini_host_protocol_error`。按每个环境约 10 KB 线性外推，约能撑 800 个环境。
- **验证**（合并提交，v2.0.171 之上仅 #3941、#3929；验证基线 `origin/dev` `ace28fbff`）：
  - #3941：`npm run test:ci` 302/302；11 个 impact 关联文件加 `gemini-scheduling-status`、`slot-recovery` 与纯 dev 逐文件一致；手破：作者原用例 5 项只拦下 2 项，补 3 条用例后，30 秒过期、20000 上限两项被拦下；“本进程写入清负缓存”与“读取先看缓存”是互相冗余的两条防线，单独去掉任一条行为不变（等价变异），同时去掉两条被拦下 2/2。
  - #3929：`npm run test:ci` 302/302；`gemini-host` 58/58；33 个 impact 关联文件在本头与纯 dev 上各 28 通过、5 失败且是同样 5 个（`convert-stream`、`gemini-native-eligibility`、`gemini-native-tool-contract`、`gemini-panel-vm-align`、`scheduler-m1a-jev-unified`，都不在 `test:ci` 里，dev 上早就是红的；只比较了文件级退出码）；手破 4/4 拦下。
  - 未验证：真实控制面上的 CPU profile 复现；有 50 个以上环境的真实 host；Python host 一侧的响应上限；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.171 — 2026-12-11 · Gemini OAuth：只有签发令牌的 client 返回的 `invalid_grant` 才判凭据吊销；死 OAuth 错误码与客户端错配按 `error_code` 阻断调度（#3905，取代 #3902）

- **Gemini OAuth 失效判定：只认签发令牌的 client，并按 `error_code` 阻断**（#3905，在 #3902 之上接管并补测试）：
  - 改前：`refresh_oauth_token` 依次尝试多个 OAuth client；任何一个 client 先返回 `400/401 invalid_grant`，这条结论就在后续 client 的结果面前“粘住”，最终一律是 `reauth_required / grant_revoked`。12-09 加入的跨 client 回退的前提是“某个 client 回 `invalid_grant` 不代表令牌被吊销，也可能只是令牌不属于它”。没有记录签发 client 时（新导入的 RT、旧存档），非签发方的 `invalid_grant` 之后只要签发方遇到 502 / 429（或配置错误的 `unauthorized_client`），整号就会被误判成“凭据已吊销、需要重新授权”，连带被标记不可调度。同一组回复在 dev 上是 `error / transient`、`error / rate_limited`，#3902 原版是 `reauth_required / grant_revoked`。
  - 改后：只有“签发令牌的 client”（记录下来的 `oauth_client_id`）返回的 `invalid_grant` 才粘住；其余 client 的 `invalid_grant` 只是“继续回退”，结果由最后一次回复分类（与 dev 一致）。同时保留 #3902 的其余改动：`invalid_grant` 不再被备选 client 的 `unauthorized_client` 盖掉；`gemini_oauth_client_mismatch` 不再算瞬态；调度器与面板视图把 `gemini_oauth_client_mismatch`、`gemini_oauth_required`、`gemini_auth_failed` 三个错误码当作阻断原因，账号按不可调度处理。
  - 影响提示：升级后，带这三个错误码的 Gemini 账号不再被当作瞬态反复重试，会在调度器与面板里显示为不可调度，直到重新授权或校准客户端；没有记录签发 client 的账号遇到“非签发方 `invalid_grant`、签发方限流/502”时，不再被误判为吊销。
  - 与 #3928 的合并：#3928（v2.0.170）同一时间改了 `gemini/scheduler.mjs` 里“阻断原因”的三处，我在接管分支上解了冲突，两边语义都保留（先 `blockingErr`，再 `verification_required` / `location_unsupported` / `account_ineligible`）。
- **验证**（本 PR 头 `dba4cf264` 是把 `origin/dev` `17422c1eb`——v2.0.169 之上有 #3928、#3934——合入接管分支的合并提交；`kin-scheduler` 用该树重新编译，因为 #3928 改了 Rust 准入）：
  - `node --check`、`biome format`、`py_compile` 通过；6 个 Python 脚本退出码 0；`npm run test:ci` 13 文件 302/302；25 个关联测试文件在本头与纯 `origin/dev` 上逐文件对照，结果逐项一致（`gemini-verification` 5/5 比基线多 1 例，是本 PR 新增）；GitHub Actions 在本头上 `ci`、`backend` 通过。
  - 唯一与基线相同的失败（不是本版引入）：`gemini-native-eligibility.test.mjs` 0/1。
  - 手破：“只认签发方”5/5 拦下；#3902 原有 17 处中 15 处拦下（其中 `runtime reason ignores blockingErr` 在换成 `scheduler-m3-runtime` 用例后拦下）；对我解冲突时拼出的三处新代码另做的 6 项里 3 项（`blockingErr` 触发 / 优先返回 / 同步原因里优先）拦下。
  - 已知缺口：① 把 `gemini_oauth_client_mismatch` 放回瞬态集合——显式守卫在场时是等价变异；② `refresh_account` 回退到旧账号时不清除过期 `error_kind`——只影响面板错误分类展示，没补用例；③ #3928 加的 `location_unsupported` 三处规则（是否算阻断资格、原因不并入 `account_ineligible`、同步原因分支）在纯 `origin/dev` 上同样没有用例守着，本版没有补，也不是本版引入。
  - 未验证：真实 Google OAuth 令牌端点——“非签发 client 是否真的会回 `invalid_grant`”只有 12-09 提交的设计前提，没有线上抓包；`ph24` 与真实 `gemini-host`；Node 22 容器复跑；全量 `node --test test/unit`。`credential_health` 默认 `enforce`（#3904）下，`gemini_oauth_client_mismatch` 仍上报 `grant_dead: true`，但 Rust 的 Gemini 适配器不读该字段，目前无影响；语义上不准确，未改。

## 2.0.170 — 2026-12-11 · Gemini 账号级阻断（`verification_required` 等）在 Node 与 Rust 准入硬锁定、Antigravity Claude 模型前缀改为 `anti-claude-*`（旧 `ag-claude-*` 与裸 `claude-*` 不再进入 Antigravity）、调度器原生节点家族隔离；修复 v2.0.167 起池成员接口 400（#3928、#3934）

- **修复 v2.0.167 起的回归：池成员接口返回 400**（#3928 顺带修复）：
  - 改前：#3909（随 v2.0.167 发出，提交 `6ab9a5538`）改 `scheduler-pools-routes.mjs` 时误删了 `const unified` 的声明，但 `buildEnrichedMember` 后面仍引用 `unified['5h']` / `unified['7d']`，每次富化池成员都抛 `ReferenceError`，被处理函数吞成 HTTP 400。v2.0.167、v2.0.168、v2.0.169 都带着这个缺陷。我在 #3928 合入前后的 `origin/dev` 上实测：`scheduler-m1b-pools-api.test.mjs` 合入前 9/14（5 例返回 400），合入后 14/14。
  - 改后：恢复 `const unified = acct?.unified || vm?.unified || (vm?.reset_7d ? { '7d': { resets_at: vm.reset_7d } } : {})`。
- **Gemini 账号级阻断硬锁定**（#3928）：
  - 改前：需要 `verification_required` / `VALIDATION_REQUIRED` 的 Google 账号，可能被控制面遥测覆写重新变回可调度；HTTP 200 SSE 里“预提交”阶段的这类错误不会即时写入数据面锁定。
  - 改后：Node 与 Rust 的准入 / 健康引擎，以及 HTTP 200 SSE 预提交失败路径（PR 自述 3 处，我没有逐处核对），对 `verification_required`、`verify_account`、`validation_required`、`location_unsupported`、`client_unsupported` 硬锁定，不再被控制面遥测覆写，并支持 `observe_health` 与冷启动水合时持久化恢复。作者在 PR 里对 `node_state.rs` 的匹配做了手破，对应用例 `verification_required_dataplane_lock_survives_control_plane_telemetry_overwrites` 被拦下。
- **Antigravity Claude 模型改名与原生节点家族隔离（破坏性，请对外沟通）**（#3928）：
  - 对外模型名：Google / Antigravity 的 Claude 模型由 `ag-claude-*` 改为 `anti-claude-*`（例如 `anti-claude-sonnet-4-6`），`ag-gpt-*` 不变。价格解析把 `anti-claude-*` 还原成 `claude-*` 查价（有单测）。
  - 旧名被拒绝：`ag-claude-*`、`antigravity-claude-*`，以及 gemini 作用域密钥 / Google 池里的裸 `claude-*`，不再解析到 Antigravity（`key-scope.mjs`、模型目录、`gemini/routes.mjs`、Rust 路由与准入都改成拒绝）。此前裸 `claude-*` 会路由到 `gemini_env`（Antigravity）。
  - 迁移：`GEMINI_SEED_VERSION` 5 → 6；对种子版本小于 6 的已存模型策略，把 `ag-claude-*` 键改成 `anti-claude-*`（已存在同名新键则不覆盖），模型策略与 Web 展示同步更新；历史日志里的旧 `ag-claude-*` 仍照常显示。
  - 调度器原生节点家族隔离：Rust 准入新增 `ClaudeVm ↔ Claude`、`CodexVm ↔ Openai`、`GeminiEnv ↔ Gemini` 的家族匹配，不匹配的节点以 `CapabilityMismatch` 排除；`ModelFamily::Other` 与 `ApiEndpoint` 不受限。`anti-claude-*`、`ag-gpt-*`、`nano-banana-2`、`gemini-*` 都归 Gemini 家族路由到 `GeminiEnv`（`gateway-upstream` 有用例）。
  - 影响提示：升级后，仍在用 `ag-claude-*` 或在 gemini 作用域密钥上用裸 `claude-*` 去调 Antigravity Claude 的客户端会被拒绝，需要改用 `anti-claude-*`。**密钥自己保存的模型白名单**里如果有 `ag-claude-*` 条目，我没有在代码里找到对应的迁移（只迁移了模型策略），这些条目匹配不到新名字，需要管理员手动改成 `anti-claude-*`；这一点我没有在实例上实测。
- **测试基线**（#3928、#3934）：#3928 把 3 个仍用已移除 SQLite 接口的历史测试迁到 PG18 的 `openTestDatabase`，并补齐 #3825 / #3101 的开关配置；#3934 补上 `gemini-host.test.mjs` 里 “only explicit platform SOCKS5…” 一例对 `health_mode`、`health_verdict`、`model_cooldowns` 三个新字段的期望，只改一个测试文件 3 行。
- **验证**（合并提交 `17422c1eb`，v2.0.169 之上仅 #3928、#3934；#3928 合入时 PR 上没有独立的人工评审，下面是合并后复核）：
  - GitHub Actions 在 #3928 合并提交 `6932aa6d4` 上：`ci`、`rust`（`fmt` / `clippy -D warnings` / `cargo test --workspace --locked`）、`backend`、`web` 全部通过；#3934 头上 `ci`、`backend` 通过。
  - 本地（`kin-scheduler` 用含 #3928 的树重新编译）：`npm run test:ci` 在 #3928 之后的 dev 上跑 3 次，2 次 302/302，1 次 301/302（`api-channel-routing.test.mjs` 失败 1 例，我保留失败现场不足、无法复现：同文件单跑 3 次 50/50，#3928 之前的树 `test:ci` 跑 2 次 302/302，原因未定位）；#3928 的 15 个关联测试文件与 `gemini-foundation` 61/61、`key-scope` 13/13 全绿；`gemini-host.test.mjs` 在 dev 基线 56/57，加上 #3934 后 57/57。
  - 手破 6 项：2 项被拦下（模型策略种子迁移不执行、迁移丢行而不是改名）；3 项存活——`key-scope` 里“旧 `ag-claude-*` 白名单项不再通过”、`key-scope` 里“`ag-claude-*` 归 `unknown` 家族”、模型目录里“旧 `ag-claude-*` 不再解析”：我用 18 个关联测试文件各跑一遍仍全绿；前两项读代码判断去掉后对旧前缀输入的返回值会变，说明没有用旧前缀输入断言“被拒绝”的用例，第三项与其后的 `provider !== 'anthropic'` 过滤重叠，可能是冗余防线，我没有再区分；1 项锚点未匹配，没有计入。
  - 已知缺口：上述“旧前缀被拒绝”恰是本版最显眼的破坏性规则，却没有用例守着；Rust 原生节点家族隔离我只读了 diff 与作者的两项手破，没有自己构造 OpenAI 家族请求走 `GeminiEnv` 的用例（`ag-gpt-*` 由上面提到的路由用例覆盖）。
  - 未验证：真实 Antigravity / Google 流量与 `ph24`；Web 端模型展示的实际渲染（`web` 由 CI 覆盖）；Node 22 容器复跑；全量 `node --test test/unit`。

## 2.0.169 — 2026-12-11 · Rust 网关 `vms/` 目录监听改为非递归、notify 注册移出请求路径（#3925），并钉选 CRAG `6.0.20` 修复压缩请求保留 `tool_reference` 的上游 400（#3930，修 #3880）

- **`gateway-store` 运行时视图：`vms/` 只做非递归监听，watch 注册不再卡请求线程**（#3925）：
  - 改前：`RuntimeViewStore::start_watcher` 对 `vms/` 用 `RecursiveMode::Recursive`，生产 `/opt/vm2api/vms` 有约 13 万个子目录，inotify 为每个目录建一个 watch，`notify-rs` 线程 CPU 打满；`read_file_cached` 在请求热路径同步调用 `watch_parent_dir`，持 `watched_dirs` 锁等 notify 线程回执，Tokio worker 被堵在 `futex_do_wait`；`handle_fs_event` 对 `vms/` 下任意嵌套事件（日志、`.tmp`、子目录）都置 `vms_touched`，在 notify 线程上把最多 1024 个缓存文件整批 `stat` 一遍。三者叠加就是 12-09 试切 Rust 网关时 `:8787` 与 `scheduler.sock` 假死的原因（作者的定位）。
  - 改后：`vms/` 只监听顶层（`NonRecursive`）；凭据目录仍按“被缓存文件的父目录”逐个 `NonRecursive` 注册，数量只与缓存文件数相关。`watch_parent_dir` 只把父目录放进待注册队列就返回，真正的 `watch()` 由 `spawn_blocking`（没有 runtime 时同步）里的 `register_pending_watches` 完成，调用 `watch()` 时不持有 `watched_dirs` 锁；注册完成前由既有的 mtime 轮询兜底（默认 2 秒）。`handle_fs_event` 只处理三类事件：routing 文件、`vms/` 顶层的 VM 记录文件、已缓存文件本身，其余路径一律忽略，`vms_touched` 全量重扫整段删除。
  - 影响提示：`vms/` 下整个目录被删除或整体替换时，对应缓存条目改由 2 秒 mtime 轮询回收（此前由事件立即触发）；被缓存文件自身的原地写入与 `tmp + rename` 覆盖仍由事件即时刷新。
- **钉选 CRAG `6.0.20` 延续发布载荷**（#3930，修 #3880）：
  - 把 `deploy/payload.json` 的 CRAG 条目、`src/lib/admin/kernel-catalog.mjs` 的 `CRAG_PINNED_RELEASES`（`6.0.20（推荐）`，`6.0.18` 降为候选）、协议黄金基线 `scripts/protocol-baseline/golden/cc-2.1.337-crag-6.0.17-baseline.json` 与 `gateway-proto/src/tests.rs` 的锁定断言从 `6.0.18` 更新为 `payload-2026.12.11-crag-6.0.20`（内置官方 Claude Code `2.1.337`，签发公钥与 payload 密钥不变，零轮换）。作者在 PR 里列的内核侧改动：`6.0.19` 透传 `diagnostics.previous_message_id`（`dofastted/crag#93`），`6.0.20` 修复压缩 / sideQuery 请求省略工具声明却保留 `tool_reference` 导致上游 `400`（`dofastted/crag#94`，对应 #3880）。
  - 影响提示：`install.sh` 的 `SYNC_WRAP` 默认开启，默认升级会把活跃的 CRAG 槽同步到钉选版本，也就是 `6.0.20`；要回退，把钉选改回 `payload-2026.12.11-crag-6.0.18`。
- **验证 #3925**（合并提交 `3b2425b78`，只改 `scheduler/crates/gateway-store/src/runtime_view.rs`）：
  - GitHub Actions 在 PR 头上：`ci`、`rust` 通过（`cargo fmt --check`、`clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked`）；作者在合并树上跑 `cargo test -p gateway-store`：lib 44/44、`store_integration` 24/24，并对 3 项核心行为手破（改回递归监听、改回全量重扫、改回请求路径同步注册）全部被新增用例拦下。
  - 我在 `origin/dev` 上读了完整 diff（没发现缺陷），并另做 4 项手破：2 项被拦下（`vms/` 改回递归监听、待注册队列从不排空）；2 项存活——去掉“目录不存在则跳过”的判断（等价变异：对不存在的目录 `watch()` 本来就返回错误）、注册成功后不记入 `watched_dirs`（真缺口：功能不变，但同一目录每次读取都会重新排队并重复注册，没有用例断言“只注册一次”）。
  - 未验证：没有部署到 `ph24`，没有用 13 万目录的真实 `vms/` 复现 CPU 与 `scheduler.sock` 超时；没有在 `ph24` 开启 `KIN_GATEWAY_ENABLED=1` 复测；冷未命中时的同步 `fs::read_to_string` 未改；依赖方 `gateway-bin` / `gateway-upstream` 的测试都是 `enable_watcher: false`，不经过本次改动；本地没有重跑 Rust workspace 全量（以 GitHub Actions 为准）；Node 22 容器复跑。
- **验证 #3930**（合并提交 `c3cb9d20b`）：
  - 我用 GitHub 对 `payload-2026.12.11-crag-6.0.20` 各资产给出的大小与 SHA-256，核对 `deploy/payload.json` 里绑定该发布的 11 个条目，11/11 逐项一致；在最新 `origin/dev` 上 `install-payload.test.mjs` 5/5、`kernel-catalog.test.mjs` 50/50、`outbound-parity.test.mjs` 15/15。
  - 未验证：6.0.20 内核本身没有在任何一种运行环境（Docker 槽、KVM 客机、custom-os 客机）里实跑；摘要与单测只证明“发出去的就是编出来的”，证明不了“编出来的是对的”。#3880 的修复没有用真实压缩请求复现验证。这是作者（维护者）的钉选决定，这里只记事实。

## 2.0.168 — 2026-12-11 · 校准无效 thinking 签名（预发剥离 + `400 Invalid signature in thinking` 同槽重试一次）并在 `--resume` 会话间串联 `diagnostics.previous_message_id`（#3918）

- **校准无效 thinking 签名，并在上游报错时同槽重试一次**（#3918）：
  - 改前：`gateway-sanitize`（`anthropic.rs`）只在会话换槽或被净化（`slot_switched` / `session_purified` / `needs_signature_strip`）时才剥离“没有来源记录”的 `thinking.signature`；主槽上没换槽时，伪造或格式不对的签名（例如 `forged_foreign_sig_xyz`）原样发给上游，上游回 `400 Invalid signature in thinking block`，直接透给调用方。
  - 改后：对“没有来源记录”的 `thinking.signature` 与 `redacted_thinking.data`，只有形如标准 base64（去空白后长度 ≥ 24、是 4 的倍数、末尾 `=` 不超过 2 个、其余只含字母数字与 `+` `/`）才保留，否则在发出前剥离；有来源记录且与目标账号一致的签名照旧保留，记录属于别的账号的照旧剥离。`gateway-upstream`（`unified.rs`）在 `CcNativeCrag` / `CcNativeShm` / `ApiDirect(Anthropic)` 上遇到 `400` 且正文含 `invalid signature in thinking` 时，把本次尝试的 `needs_signature_strip` 置真，在同一个槽位重试一次（`thinking_sig_retried`），不换槽、不往外抛 400。
  - 影响提示：升级后，请求里带“格式不像 base64 的、且没有记录来源”的 thinking 块会被预先剥离（此前原样发出）；上游若把某个合法签名判无效，会在同槽多一次往返。
- **`--resume` 会话串联 `diagnostics.previous_message_id`**（#3918）：
  - `SlotContext` 新增 `previous_message_id`；`gateway-platform`（`cc_native.rs`）在入站没有非空 `diagnostics.previous_message_id`、且本次没换槽时，把它写进上游 `diagnostics`；换槽时写 `null`。
  - 上游 `message.id` 由 `StreamOutcome.message_id`（`sse.rs`）、`NativeAnthropicMessageResult.message_id`（`wire/anthropic.rs`）与 `ClaudeUpstreamEventDecoder::last_message_id`（`cc_native.rs`）带出；`unified.rs` 新增进程内缓存 `SESSION_LAST_MESSAGE_IDS`（键为 `(session_key, account_id, slot_id)`，上限 8192 条，满了淘汰一半），在 4 条 Anthropic 成功路径记录，只记以 `msg_` 开头的 ID，官方辅助请求与 `count_tokens` 不记也不读。
  - 影响提示：缓存只在进程内，重启或蓝绿切换后的第一轮不带 `previous_message_id`；只有同一 `(会话, 账号, 槽位)` 才会串联。
- **验证**（合并提交 `fd6a7dd1d`，v2.0.167 之上仅此一个未发布合并）：
  - GitHub Actions 在该提交上：`ci`、`rust` 通过（`rust` 即 `cargo fmt --check`、`clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked`）。
  - 本地在 `origin/dev` 上对 `gateway-sanitize` 手破 5 项：2 项被新增用例拦下（去掉“无来源签名的合理性检查”、让已知来源的签名也被剥离），3 项存活——`redacted_thinking` 的放行条件、“长度是 4 的倍数”、“字符集”这三条规则没有各自的反例（用例里的伪造签名长 22 个字符、含 `_`，被“长度 ≥ 24”先拦下了）。
  - 已知缺口：`unified.rs` 里的接线——400 同槽重试的 `continue`、`previous_message_id` 的读取与 4 条成功路径的记录——没有用例，只有 `record` / `lookup` 两个函数、400 检测函数与 `cc_native.rs` 构造器（含换槽写 `null`）的单测。
  - 未验证：真实上游对非标准 base64 签名与 `previous_message_id` 的行为；`ph24` 线上观察；Node 22 容器复跑；本地没有重跑 Rust 全量（以 GitHub Actions 为准）；本版不涉及 Node、`web/`、Go `worker/` 与 `deploy/payload.json`。

## 2.0.167 — 2026-12-11 · 补齐 Anthropic `web_search` 流式/非流式 1:1 保真、钉选 CRAG `6.0.18` 与调度器/蓝绿/租约稳定性修复（#3913、#3911、#3910、#3909、#3908）

- **补齐 Anthropic `web_search` 流式与非流式 1:1 保真**（#3913）：
  - `gateway-platform` (`cc_native.rs`)、`gateway-ir` (`stream.rs`) 与 `gateway-proto` (`wire/anthropic.rs`) 完整保留 `web_search_tool_result`（含 `tool_use_id` 与 `encrypted_content`）、`citations_delta` / `text.citations[]` 以及 `usage.server_tool_use.web_search_requests`，对齐官方流式与非流式结构。
- **钉选 CRAG `6.0.18` 延续发布载荷**（#3911）：
  - 将 `deploy/payload.json`、`src/lib/admin/kernel-catalog.mjs` 与协议黄金基线更新为 `payload-2026.12.11-crag-6.0.18`（Claude Code `2.1.337`，密钥零轮换）。
- **调度器、Gateway 租约与蓝绿切换稳定性修复**（#3910、#3909、#3908）：
  - 在长 pre-TTFB 等待期间保持调度租约与 inflight TTL 心跳存活（#3910）。
  - 修复 5h/7d 阻断关闭时仍遵守 `exhaustion_guard`、同步实时 7d 自动权重并读取 `session_affinity_first`（#3909）。
  - 修复蓝绿切换时 Node 内部端口 `u16` 溢出并等待内嵌 Node 就绪（#3908）。

## 2.0.166 — 2026-12-11 · 默认开启 Rust 三平台凭据健康管理（`enforce`）、补齐面板热切换与 CC 2.1.337 / PG18 单测基线（#3904、#3903、#3901）

- **默认开启 Rust 三平台凭据健康管理（`enforce`）并打通面板配置热更新与回滚**（#3904）：
  - `scheduler/crates/scheduler-proto/src/config.rs` / `scheduler/crates/gateway-store/src/scheduler_persistence.rs`：将 `CredentialHealthMode` 默认变体从 `Off` 切换为 `Enforce`（`ApiEndpoint` 保持 `Off`），并在 `load_config_snapshot` 中通过 `resolve_credential_health_policy_from_routing` 规整 `routing.json` 的 `credential_health`（显式 `off` / `shadow` 优先，缺省与未知值回落 `Enforce`）。
  - `src/lib/scheduler/scheduler-runtime.mjs` / `src/lib/admin/routing-runtime.mjs` / `src/lib/admin/panel-routes.mjs` / `src/lib/admin/panel-api.mjs` / `src/config/routing.json`：将 `normalizeCredentialHealthPolicy` 缺省调整为 `'enforce'`，新增 `validateCredentialHealthRoutingPatch`（非法平台/模式返回 `400 invalid_credential_health`），并在 `loadRoutingConfig`、`persistRoutingPatch`、`applyValidatedRoutingPatch`、`buildRouting` 与默认 `src/config/routing.json` 全链路对齐三平台 `enforce` 缺省及 `notifySchedulerConfigChanged('credential_health_changed')` 热同步（支持 `PUT /api/panel/routing` / `PUT /admin/routing` 热切回 `shadow` / `off`）。
  - **行为变化**：未显式声明 `credential_health` 的存量实例升级后即默认以 `enforce` 运行；`ControlPlane` 上报的恢复信号受 Rust `health_tracker.can_accept_control_plane_enable` 守卫约束。
- **测试基线恢复与协议奇偶校准**（#3903、#3901）：
  - #3903：将离线停摆的 `panel-vm-create.test.mjs`（25/25）与 `proxy-pool-bind.test.mjs`（31/31）迁移至 `openTestDatabase({ global: true, prefix })`（PG18），补齐 `await pool.flush()` 与 SOCKS5 版本/方法字节手破反例。
  - #3901：锁定 Claude Code `2.1.337` + CRAG `6.0.17` + KVM SSOT 黄金基线及 `gateway-proto` / `outbound-parity.test.mjs` 协议奇偶断言。
- **验证**（#3904 合入基线 `af15c108b`）：
  - Rust：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets -- -D warnings` 与 `cargo +1.86.0 test --workspace --locked`（PG18 + Redis 8）全部通过；Node：`node --check`、`biome`、`npm run test:ci`（13/13）及 `scheduler-m3-runtime`（27/27）、`routing-runtime-load`（38/38）等 6 项关联单测全部通过；Rust `CredentialHealthMode` 与 Node `normalizeCredentialHealthPolicy` 双端手破验证均真实失败后恢复通过。

## 2.0.165 — 2026-12-11 · 蓝绿切换时调度引擎角色跟随 handover、被提升的网关从 PG 重新载入调度状态，嵌入模式下 Node 不再直写 PG（#3898，接管 #3897）

- **蓝绿切换时调度引擎角色与网关 handover 角色同步**（#3898，接管 #3897；作者提交保留为祖先，我只多一个只加测试的提交；**调度 / 蓝绿切换的行为变化，所以单独发版**）：
  - 改前：Rust 内嵌的 `SchedulerEngine` 一律以 Leader 启动，与网关的 handover 角色是两套互不同步的状态。网关以 Standby 启动时引擎仍当自己是 Leader（没有 Node `/bootstrap` 覆盖时，Standby 实例也会跑 1 秒的持久化刷盘和每日会话清理）；`SIGUSR1`（让位）没有把引擎降为 Standby；`SIGUSR2`（接任）拿到数据目录 flock 之后没有从 PG 重新载入，沿用内存里的旧状态；管理员清除（`unrest`、`delete_sticky`）要等下一次 1 秒刷盘才落库；嵌入模式下 Node 的 `unrestNode()` / `deleteSticky()` 在调用 Rust 之后仍直接 `DELETE` PG，与 Rust 的持久化排空事务竞态。
  - 改后：引擎初始角色取自 `standby_start`；`SIGUSR1` 排空后降为 Standby；`SIGUSR2` 拿到 flock 之后从 PG 重新载入粘性绑定 / 节点惩罚 / 重置水位线 / 每日会话账本 / 凭据健康，再升 Leader；刷盘协程要求引擎角色和 handover 角色**都是** Leader；管理员清除立即唤醒刷盘；嵌入模式下持久化只有 Rust 一个写入方，Node 仍清自己的本地惩罚缓存和活跃粘性视图。非嵌入的独立 sidecar 行为不变。
  - **行为变化**：蓝绿切换时被提升的网关会从 PG 重新载入调度状态（重复载入是幂等的，不会重复计数）；Standby 启动的网关在被提升之前不再写 PG；嵌入模式下 Node 不再直写 `scheduler_node_penalties` / 粘性绑定 / `settings['scheduler_sticky_reset_watermarks']`。
  - **我的评审结论**：读 diff 加实测没发现缺陷；引擎的 `Standby` 只挡 `drain_persistence`，请求拒绝走 handover 角色，所以降级不会误拒流量；`/bootstrap` 会按请求覆盖引擎角色，所以刷盘必须同时看两个角色。**已知限制（不是回归、没改）**：`hydrate_scheduler_state_from_store` 对 PG 读取失败用 `unwrap_or_default()`，提升时 PG 抖动会静默当成“没有状态”继续升 Leader。
- **我补的测试**（只加测试，不新增文件）：作者的 SIGUSR2 用例把 `scheduler_store` 传成 `None`，“提升时从 PG 重新载入”这条核心行为没有被走到（去掉水化调用、水化时丢粘性绑定，原有测试全部存活），嵌入模式下 `unrestNode()` 丢 Node 本地惩罚缓存那一行也没有用例。补了一条真实 PG 的提升用例（没有 `TEST_PG_URL` 时跳过）和一段缓存命中 / 失效断言；补后 Node 4/4、Rust 3/3 变异被拦下。
- **验证**（接管 PR 的合并树，`origin/dev` 上）：`cargo fmt --check`、`clippy -p gateway-bin -p scheduler-core --all-targets -- -D warnings` 通过；`scheduler-core` + `gateway-bin` 测试 241 通过 0 失败，新增 PG 用例在真实 PG18 上通过；`npm run test:ci` 302/302。作者自述 `cargo test --workspace` 895 通过，我没有复跑全量。
  - **没有验证**：真实蓝绿切换（两个网关实例、真实信号、真实流量）、`ph24`；Node 22 容器复跑。**一个等价变异存活**：“先升引擎 Leader 再水化”，因为 handover 角色要到提升函数最后才置为 Leader，刷盘需要两个角色都是 Leader。

## 2.0.164 — 2026-12-11 · 删除 / 解绑代理前先检查仍附着在出口网络上的槽位容器，409 里报真实槽位 id（#3893，接管 #3612）

- **删除代理遇到仍附着的槽位容器时返回 `409 proxy_still_in_use`，解绑时不再拆掉仍有容器在用的出口**（#3893，接管 Niutopia 的 #3612；作者提交保留，`Co-authored-by` 已带；只影响管理员，租户用户被 `userProxyPathAllowed()` 挡在代理路由之外）：
  - 改前：`DELETE /api/panel/proxies/:id` 与 `POST /api/panel/proxies/:id/unbind` 直接拆掉该代理的出口 sidecar / iptables，仍附着在 `kin-eg-<id>` 网络上的槽位容器会随之断网。
  - 改后：先 `docker network inspect kin-eg-<id>`（共享网络、`kin-<x>-egress` / `kin-egress-*` 等辅助容器忽略；`docker` 不可用或网络不存在按“没有附着”放行，与改前一致）。删除遇到附着的槽位返回 409，带 `details.vm_ids`，文案要求先恢复或重启对应槽位；解绑遇到附着的槽位则只解绑、不拆出口（出口留到该代理被删除时拆）。三个换绑路由在 reload 之后再核对一次容器所在网络，仍在旧网络就挂 `proxy_rebind_egress_stale` 维护保持，响应里多一个 `egress` 字段。
  - **行为变化**：删除代理现在可能被 409 拦住（此前直接删）；解绑可能留下一个空闲出口直到该代理被删除。换绑后槽位若仍在旧网络，会进入“维护中”而不是回到可调度。
  - **我发现并修的缺陷**：原实现用 `slice(4)` 把容器名还原成槽位 id，但容器名由 `containerName(vmId)` 生成并去掉 `vm-` 前缀（`vm-06` → `kin-06`），所以 409 里的 `vm_ids` 与文案是 `06` 而不是面板里的 `vm-06`，运维按它找不到槽位。作者的用例用 `kin-slot-alpha` 这类现实里不会出现的名字，所以没有暴露。现在 `slotsStillOnEgress` 接受注册表里的槽位 id 并反查。
  - **没有改的两点（我 12-09 提的，作者没有回应）**：换绑后“容器仍在旧网络”这一支实际只在 reload 没能重建容器时才触发（reload 自己用同一个 `slotNetworkForVm` 判断），触发后的维护保持只会在下一次成功换绑或凭据导入时解除，没有自动恢复，也没有现场证据它真的出现过；我认为把仍走旧出口 IP 的槽位拿出调度是安全方向，所以保留。解绑留下的空闲出口无害、有界。
- **测试**：作者的 5 条用例并入既有 `egress-maintenance.test.mjs`；我改了两条（守卫用例改用真实的 `containerName`；DELETE 的 409 用例改成“真实守卫 + 假 docker”并断言 `vm_ids` 是 `['vm-06']`），不新增文件。
- **验证**（接管 PR 的合并树，`origin/dev` 上）：`npm run test:ci` 302/302；`egress-maintenance` 17 → 22/22；真实 Docker 上验证了守卫（槽位容器与两种辅助容器同在一个 `kin-eg-*` 网络，只报槽位容器）和网络核对（匹配 / 过期 / 已停止 / 不存在 / 关闭五种情形），验证后只删了我建的容器和网络；对守卫与路由手破 10 处，8/10 被拦下。
  - **存活 2 处**：两个换绑路由里 `egress.ok === false` 时不挂 `proxy_rebind_egress_stale` 的分支没有用例（`reloadSlotReady` 不能从 `ctx` 注入，要在真实槽位上跑 reload）。
  - **没有验证**：真实槽位上的换绑 + reload + 出口核对；真实面板里点“删除代理”看 409；Node 22 容器复跑。`proxy-pool-bind`、`panel-vm-create` 在 dev 基线与本树上都失败（旧 SQLite 夹具，不是本 PR 造成的）。

## 2.0.163 — 2026-12-11 · 本机跑全量单测时按全机检查槽位排队（#3889，接管 #3837）

- **本机全量单测按全机检查槽位排队，auto 并发取一半核**（#3889，接管 panjinhe 的 #3837；他的三个提交保留，我只解了 `README.md` 的一处冲突；只改测试运行器与 `scripts/check-slot.sh`，不改生产代码）：
  - 同一台共享开发机上常有多个仓库同时跑全量检查（12-09 几个仓库的全量测试和编译叠在一起，load 冲到 300 以上，桌面被 `systemd-oomd` 杀掉）。现在运行器在 Linux、非 CI、选中 ≥50 个文件时，先经 `scripts/check-slot.sh` 用 `flock` 抢 `/tmp/heyroute-check-slots/slot-<n>`（默认 2 个槽，`HEYROUTE_CHECK_SLOTS=0` 关闭），槽满就排队并每 15 秒打印一次占用者；没有 bash 时打印一行说明直接跑；发起排队的进程被杀（含 SIGKILL）时排队的运行随之停止、不占槽位。auto 并发从“核数”改为“核数的一半（与可用内存 / 2 / 512MB 取小）”。
  - **行为变化**：**本机**全量单测会排队等槽位，auto 并发变小；只跑少数几个文件、设了 `CI` 的不受影响，GitHub CI 不变。**这个闸门与同机其他仓库（heyroute 等）共用 `/tmp/heyroute-check-slots`**，别的仓库占满槽位时 vm2api 的全量会等。
  - 验证：`npm run test:ci` 302/302（13 个文件，低于排队阈值，不经槽位）；用私有锁目录 + 1 个槽位做了真实演练（持锁时排队且没有测试启动，释放后拿到槽位跑完 exit 0；排队中 SIGKILL 发起者，排队的运行随之停止）；对运行器手破 5 处配 4 个场景探针，5/5 拦下，第一版探针里“发起者被杀”一项是空真，改后才拦下——这些是脚本探针，仓库里没有新增用例守着这些规则。
  - **没有验证**：作者的 64 核全量 562 文件对照（墙钟 488s → 172s）；多个仓库真实抢槽位的共享机；没有 `flock`（macOS）时的不设闸路径；Node 22 容器复跑。

## 2.0.162 — 2026-12-11 · Gemini OAuth 主动刷新窗口收紧至到期前 60s、并发去重与精准刷新计数（#3884）

- **Gemini 主动 OAuth 刷新窗口统一为到期前 60s（1 分钟）（#3884）**：
  - `src/lib/gemini/routes.mjs` / `src/server.mjs`：导出 `GEMINI_TOKEN_REFRESH_SKEW_SECS = 60` 作为 `checkGeminiAccounts` 默认窗口（原 `600s`），`expires_at` 有限时严格按 `expires_at <= ts + skewMs` 判断，不再因 `state === 'refresh_window'` 忽略剩余有效期；`checkGemini` 周期由 `60_000`ms 调整为 `30_000`ms，避免窗口边界漏检。
  - `scripts/gemini_host_account.py` / `scripts/gemini-host.py` / `scheduler/crates/gateway-upstream/src/google_ai_plan/store.rs`：将 `DEFAULT_TOKEN_REFRESH_SKEW_SECONDS`、`TOKEN_REFRESH_SKEW_SECONDS` 与 `PROACTIVE_REFRESH_WINDOW_MS` 统一收紧为 `60s`（原 `300s`/`600s`）。
- **并发加锁去重、失败退避、写盘校验与实时运行时令牌同步（#3884）**：
  - `scripts/gemini_host_account.py`：新增 `_profile_refresh_lock`（进程内线程锁 + `home/.gemini/antigravity-cli/.oauth-refresh.lock` `fcntl.flock`，`0o600`、`O_NOFOLLOW`）与 `_refresh_profile_token_locked` 双检锁复用于 `refresh_profile_oauth_token` / `probe_oauth` / `fetch_oauth_models`；`_write_token` 失败时显式返回 `token_write_failed`（`http_status=500`）不再假报成功。
  - `scripts/gemini-host.py`：`token_refresh_request` 增加 `in_flight` 去重、`authorized` 未过期快速跳过（保留 `reauth_required` 恢复）及失败退避（60–600s / 429 为 120–900s）；新增 `CragDaemonShard.sync_account_token` 与 `Host._sync_live_runtime_token` 同步刷新后令牌至在线分片/会话目录；`refresh_account` 配置有 OAuth 客户端时不预先触发 `pull_models`，并在落盘前剥离瞬态 `token_refreshed`/`token_refresh_failed` 标志。
- **消除生命周期刷新次数虚高（#3884）**：
  - `src/lib/gemini/routes.mjs`：`checkGeminiAccounts`（`token-refresh` 与 5 分钟 `refresh`）及面板 `POST /api/panel/gemini/environments/:id/refresh` 仅在实际完成令牌刷新或真实刷新失败时调用 `lifecycleTracker.onCredentialRefresh`，不再将 `skipped: true` 或常规元数据探活计入刷新计数。
- **验证**（#3884，合入树 `a965c626d`）：
  - 本地与 CI：`biome format`、`node --check`、`py_compile`、7 个 Gemini Python 单测、`gemini-scheduling-status.test.mjs`（35/35）、Docker PG18 + Redis 8 下 `npm run test:ci`（13/13）与 `gemini-routes-import-proxy.test.mjs`（19/19）、Rust `fmt`/`clippy`/`cargo +1.86.0 test --workspace --locked`（含 `google_ai_plan` 13/13）及 4 项手破验证全部通过；PR #3884 CI 全绿。

## 2.0.161 — 2026-12-11 · 独立 KVM 客体环境 SSOT 收敛（消除伪造 3-OS / `dmi_dir` / 静态内核串）并钉选 CRAG `6.0.17` 实时客体探针（#3881）

- **KVM 客体环境 SSOT 对齐（#3881）**：
  - `src/lib/identity/slot-machine-profile.mjs`：`shouldEnable3OsMachineProfile(vm, options)` 对 `runtime.type === 'kvm'` 始终返回 `false`（含 `optIn` / `forceReseed` / `allowLegacyMigration`），确保独立 KVM 槽不再合成 3-OS `machine_profile`。
  - `src/lib/admin/panel-routes.mjs`：新建 KVM 槽不再写入 `machine_profile_opt_in: true`；在清空凭据、重置指纹、PATCH 时区/语言及代理绑定同步路径跳过 `ensureVmSlotMachineProfile` 并清理 KVM `credentials.json` 残留的 `machineProfile` / `machine_profile`。
  - `src/lib/transport/rust-kernel-supervisor.mjs`：`kind === 'kvm'` 时不再向 `kernel.json` 写入 `machine_profile`、`telemetry.dmi_dir` 或陈旧静态 `workstation-profile`（`6.1.0-31-amd64` / `apt`），输出干净的 `telemetry: { ...telemetryBase, enabled: true }`，Docker / 非 KVM 行为保持不变。
  - `docker/kin-kvm/guest/kin-guest-init`：将单槽主机名投影至 `$RUN_KIN/hostname`（`0:0`, `0644`）并只读绑定到常规 `/etc/hostname`，关机时卸载。
- **钉选 CRAG `6.0.17-native-v4`（`payload-2026.12.10-crag-6.0.17`，零密钥轮换，#3881）**：
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 更新推荐版本为 `payload-2026.12.10-crag-6.0.17`（关联内核 PR `dofastted/crag#88`）：独立 KVM 客体直接读取真实 `/etc/os-release`、`uname`、主机名与运行时环境，免疫陈旧 `credentials.json` 中的 `machineProfile`，并在 `/internal/v1/telemetry/log` 暴露脱敏 `env_projection`。
- **验证**：
  - 本地与 CI：`npx biome format`、`sh -n docker/kin-kvm/guest/kin-guest-init`、7 个关联单测套件（118/118）、`payload` 与 `kernel-catalog` 单测（55/55）、`npm run test:ci`（13/13，含 PG18 + Redis 8 + `kin-scheduler`）、`deploy/payload.json` 11/11 CRAG 资产与 GitHub Release `payload-2026.12.10-crag-6.0.17` 校验全部通过；PR #3881 CI 全绿。

## 2.0.160 — 2026-12-11 · 测试运行器按文件执行时间和内存预算（#3878，接管 #3836）

- **每个测试文件的时间和内存预算写进仓库**（#3878，接管 panjinhe 的 #3836；他的两个提交保留，我只解了 `README.md` 的一处冲突；只改测试运行器与 `test/unit/budgets.json`，不改生产代码）：
  - 运行器原本对所有文件同一个上限（墙钟 300s、内存 4096MB），平时 5s 的文件挂住要等满 300s 才被杀。现在 `test/unit/budgets.json` 给每个文件定预算：默认 120s / 1024MB，8 个文件单列；超了就 SIGKILL 该文件的进程组并指向该文件；预算里写了不存在的文件直接 exit 2；环境变量 `VM2API_TEST_FILE_TIMEOUT_MS` / `VM2API_TEST_FILE_MAX_RSS_MB` 仍优先。`scripts/test-budgets.mjs` 按耗时记录重算预算（被杀的文件不参与重算）。
  - **行为变化**：测试文件默认 120 秒 / 1024MB 就会被杀（此前 300 秒 / 4096MB）；将来变慢到超预算的文件需要在 `budgets.json` 里加一项。
  - 验证：`npm run test:ci` 302/302（带预算运行，没有文件被杀）；用临时目录里的 4 个文件做了真实演练（超时被杀、超内存被杀、单列预算通过、不存在的文件 exit 2）；对运行器的预算逻辑手破 4 处全部被拦下——这是脚本探针，仓库里没有新增用例守着这些规则。
  - **没有验证**：作者的 64 核全量 562 文件对照（墙钟 362s → 169s）；GitHub CI 会不会被默认预算误杀慢文件；Node 22 容器复跑。

## 2.0.159 — 2026-12-11 · 三平台账号健康状态机 Rust SSOT 收敛、上游错误语义对齐与统一诊断 UI（#3876）

- **Rust `credential-health` SSOT 与调度链路打通**（#3876）：
  - 在 `scheduler/crates/credential-health` 收敛 Anthropic / OpenAI Codex / Google Gemini 三平台账号凭据、Scoped 容量与通道路径三轴状态机；`Finding` 新增可选 `http_status`（仅 `>= 400` 附加）、240 字符脱敏摘要 `message`、可信 `action_url`（白名单仅限 `https://{accounts,support}.google.com/...`）及滑窗 `strikes` 进度，并在 `clear_recoverable` 支持 `clear_ban` 人工解封。
  - **三平台上游错误映射对齐**：Anthropic `400` 区分 `organization_disabled` / `credit_balance` / `identity_verification_required`，被动头同步投喂 `5h` / `7d` / `7d_oi`（`group:fable`）及 `QuotaWindow.recovered`；Codex 区分 `401` 令牌吊销与 10m 探测 `auth_rejected`、`402 deactivated_workspace`、180m 滑窗 3 次 403 升级封禁（前两次 10m 冷却并展示 `count/threshold`）及未确认耗尽 `429` 瞬时短冷却（30s–120s），HTML/边缘 403 归 `proxy_egress`；Gemini `503 MODEL_CAPACITY_EXHAUSTED` 不记账号负面惩罚，`403` 提取可信验证/申诉链接。
  - **调度器与 PG18 持久化**：新增迁移 `034_credential_health_states.sql`（不破坏既有 `PersistedHealthSlot` 兼容）；默认保持 `health_mode: off` 向后兼容，仅在各主池切换至 `enforce` 时由 Rust SSOT 统一接管不可用/封禁/模型级冷却与持久化。
- **Node 控制面与 Web 统一诊断面板**（#3876）：
  - Node 节点视图输出 `health_mode`、`health_verdict` 与 `model_cooldowns`，并通过 `POST /api/panel/vms/:id/cooldown/clear` 与 `POST /api/panel/gemini/environments/:id/recover` 透传 `{ clear_ban }` 至 `rt.unrestNode`（同步清理 `src/lib/oauth/import-commit.mjs` 重复声明）。
  - Web 新增 [health-verdict.ts](web/src/lib/health-verdict.ts) 与 [health-status-badges.tsx](web/src/features/vm/health-status-badges.tsx)；在 `health_mode === 'enforce'` 时，`vm-status.ts` 对三平台（含 Gemini）统一由 `verdictPrimaryView` 投影状态并保留手动关调度/无凭证守卫，表格与详情页提供作用域胶囊与三轴证据弹窗（含「一键恢复」及管理员二次确认「强制解封」）。`off` / `shadow` 保持原有逻辑不变。
- **验证**（合入树 `d95a5ea0d` 及 #3876 head `edf24c6f5`）：
  - Rust：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets -- -D warnings` 与 `cargo +1.86.0 test --workspace --locked` 全部通过；Node：`node --check`、PG18 + Redis 8 + `kin-scheduler` 下 `npm run test:ci` 13/13（302 项通过）及 `schedule-state` / `scheduler-m3-runtime` / `pg-integration` 等 6 个关联套件（126 项通过，验证迁移 `034`）全部通过；Web：`test:ci` 9/9（144 项）、`vm-status.test.ts` 72/72、关联测试 3/3（32 项）、`tsc -b` 与 `vite build` 全部通过；Rust `codex.rs` 403 strike 与 Web `enforcedVerdictView` 两处手破验证均真实失败后恢复转绿；GitHub PR #3876 全部 CI 通过。
  - **未验证**：默认配置仍为 `off`，生产机 `ph24` 切换 `enforce` 后的真实线上流量裁决分布、Go `worker/`（本次未改）与 ARM64 镜像留待发布构建及后续灰度观测。

## 2.0.158 — 2026-12-11 · 测试基础设施：每个测试文件独立 `TMPDIR` 并在留下进程 / 临时文件时判失败（#3822）、测试库从迁移好的模板克隆且迁移锁按 schema（#3823）、RPM 断言避开分钟边界（#3835）；面板内升级重启提示加 5 分钟上限（#3873，接管 #3838）

本版是四个低风险合并：三个测试基础设施 PR 来自 panjinhe，一个面板文案接管 PR 来自 DoyoDia 的 #3838。除下面写明的迁移运行器可选参数外，不改生产路径。

- **每个测试文件独立 `TMPDIR`，留下进程或临时文件即判失败**（#3822，panjinhe；只改 `scripts/run-isolated-tests.mjs` 与 `README.md`，对应 `LESSONS` 里“`/tmp` 的 `kin-*` 目录写满根盘”）：
  - 运行器给每个测试文件分配短目录名的私有 `TMPDIR`，结束后删除；文件结束后留下的子进程（按 mount namespace 与目录标签识别）和落在 `/tmp` / `/dev/shm` 的越界条目会让该文件判红；上一次运行遗留的孤儿（运行目录已消失）在下次启动时清理。越界条目只在 `CI` 下才删，共享机上只报告；“是否已死”用持锁判断，不再看 pid。
  - **行为变化**：本地与 CI 的 `test:ci` / `test:unit` 在文件留下越界条目或进程时会变红。
  - **已知的假红（我在批次验证时遇到一次）**：越界条目的归属是“本运行窗口内、同一 uid、新出现、名字前缀出现在该测试文件源码里”。同一台机器上另一个会话在同一时间窗口跑同一个测试文件时，它创建的 `/tmp/kin-rate-limit-*` 会被算到本次头上。单独重跑该文件新增 0 个 `/tmp` 条目，随后两次完整 `test:ci` 都 302/302；GitHub CI 是单作业，不受影响。
- **测试库从迁移好的模板克隆，迁移锁按 schema**（#3823，panjinhe；`test/lib/pg-test-db.mjs`、`pg-integration.test.mjs`，加生产代码 `database.mjs` / `migrations-runner.mjs` 共 +42/−10）：
  - `applyPgMigrations` 新增可选 `lockScope`，默认 `'global'`（与现在完全一样：整库一把 `vm2api_schema_migrations_v1` 咨询锁，蓝绿切换时两个版本互斥迁移）；`'schema'` 只锁正在迁移的 schema，并把 `CREATE INDEX CONCURRENTLY` 直接建（该 schema 没有别的读写者）。`openDatabaseAsync` 透传 `migrationLockScope`。只有测试库使用 `'schema'`，生产路径不变。
  - 我对 `migrations-runner.mjs` 手破 4 处：作用域键被忽略的被拦下；另外三处存活——“`schema` 作用域下保留 `CONCURRENTLY`”、“默认调用方也按 schema 加锁”、“释放锁用全局键”都没有用例拦（我读代码确认实现是对的）。**默认仍是全局锁这条生产不变量没有测试守着。**
- **跨实例 RPM 断言避开分钟桶边界**（#3835，panjinhe；`pg-redis-cache-e2e.test.mjs` +5 行）：RPM 按 Redis `TIME` 秒数 / 60 分桶，测试在分钟边界附近跨桶会抖动；作者在断言前等到桶内至少还剩 11 秒。
- **面板内升级重启提示加上限，文案限定镜像安装**（#3873，接管 DoyoDia 的 #3838；作者提交保留，`Co-authored-by` 已带）：
  - #3838 让升级期间的版本轮询失败显示“控制面正在重启”而不是红色“检查失败”，并补升级失败时的常见原因。我发现并修的两处：`upgradeTarget` 只在后端重新应答后才清，控制面一直起不来时页面会永远显示“正在重启”并盖住红色告警——改为只在距上一次成功轮询不足 5 分钟时算重启；“面板升级不会更新 `docker-compose.yml`”只对镜像安装成立（源码安装会检出目标 tag），三处文案都限定为“镜像安装”。5 分钟是我定的，没有在真实升级里实测。
  - 测试并入既有 `about-pane.test.ts`（9 → 11 个用例）；对 `about-pane.tsx` 手破 7 处，最终 7/7 被拦下。
- **验证**（批次合并树，`origin/dev` 上依次合入四个 PR 的头）：`npm run test:ci` 302/302（25.6s，4 个 worker）；18 个用到测试库的文件抽样逐个对照基线，pass / fail 数完全相同，`pg-integration` 10 → 11（作者新增一条）；web 的 `about-pane` vitest 11/11、`prettier` / `eslint` / `tsc -b` 通过；GitHub 每个 PR 的 `ci` 都通过。
  - **没有验证**：Node 22 容器复跑；`test:unit` 全量（562 个文件）；真实生产控制面启动迁移（默认全局锁路径）；真实面板升级期间的显示；`pnpm -C web build`。

## 2.0.157 — 2026-12-10 · Anthropic 自定义工具 1:1 扁平直传（移除 `mcp__ext__` 桥接）并钉选 CRAG `6.0.16` 消除 0 工具内置注入（#3870）

- **Rust `kin-gateway` 工具名 1:1 扁平直传（#3870）**：
  - `scheduler/crates/gateway-proto/src/body_prep.rs` 移除历史 PTY 时代的 `mcp__ext__*` 改名桥接，以 `sanitize_flat_anthropic_tool_name` 替代：合法 3 段 `mcp__<srv>__<tool>` 与合法非 `mcp__` 扁平工具名（`^[A-Za-z0-9_-]{1,64}$`，含自定义工具及与 CC 内置重名的小写/大写工具）直接 1:1 原样透传；非法字符、超 64 字节或畸形 2 段 `mcp__*`（折叠为 `mcp_*`）仍经净化并由 `id_map` 去重还原。
  - `scheduler/crates/gateway-platform/src/cc_native.rs` 在对象形态 `input_schema` 缺少 `"type"` 时自动补齐 `"type": "object"`，确保 OpenAI / 自定义扁平工具符合 Anthropic schema 契约。
- **钉选 CRAG `6.0.16-native-v4`（`payload-2026.12.10-crag-6.0.16`，零密钥轮换，#3870）**：
  - `deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 更新推荐版本为 `payload-2026.12.10-crag-6.0.16`（关联内核 PR `dofastted/crag#87`）：默认 `native_tools_mode: "caller"` 下，当调用方声明 0 工具（省略 `tools`、`tools: []` 或 `tool_choice: "none"`）时出站直接发送 `"tools": []`，不再注入 14 个未声明的 Claude Code 内置工具；仅在显式 `preserve_native` / `merge_native` / `native` 模式下保留内置工具回退。
- **验证**：
  - 本地与 CI：`cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `test --workspace --locked`、`npm run test:ci`（13/13，含 PG18 + Redis 8 + `kin-scheduler`）、`payload` 与 `kernel-catalog` 单测（55/55）、`deploy/payload.json` 11/11 CRAG 资产与 GitHub Release `payload-2026.12.10-crag-6.0.16` 一致性校验全过。
  - 端到端与实网：`cli-replay -strict-v6 -strict-v337 -strict-anthropic` + `kin-gateway` + `CRAG 6.0.16-native-v4` + `claude 2.1.337` 100/100 通过（0 违规）；`ph24` `vm-32` 单槽金丝雀实测 7/7 真实 Anthropic OAuth 链路全 HTTP `200`（0 协议错误）。

## 2.0.156 — 2026-12-10 · 请求日志与面板同时显示“请求强度”和“实际发出强度”（#3829，接管 #2997）、`/diagnose` 不再把共享模式的 Codex 槽误报为 `codex_kernel_down`（#3858，接管 #3856，Fixes #3850）

本版是两个只影响观测的低风险合并：一个改日志字段与面板列，一个改诊断输出。

- **请求日志与面板同时显示“请求强度”和“实际发出强度”**（#3829，接管 tianbocheng 的 #2997；作者提交保留为祖先；我加了三个提交：编译修复、测试断言、迁移改号）：
  - 新增迁移 `033_usage_logs_actual_reasoning_effort.sql`：`usage_logs.actual_reasoning_effort`，可空、无默认值的加列，历史行为 `NULL`。Claude / Codex / openai_api / Gemini 路径除原来的 `reasoning_effort` 外再记录别名映射与模型钳制之后真正发出的强度（如请求 `ultra`、实际 `xhigh`），面板日志表与详情页同时显示两者。出站请求与 dev 逐字节一致（上一轮我用同一探针对 4 个 Claude 模型 × `high` / `ultra` 核对过），转换与模型策略文件不在改动里。
  - **行为变化（日志语义）**：Rust 网关写入 `usage_logs.reasoning_effort` 的取值改为“请求强度”（来自入站请求），实际强度写入新列；此前 Rust 侧的 `reasoning_effort` 取自出站结果，所以升级后同一批请求在日志里的 `reasoning_effort` 可能与升级前不同。
  - **我发现并修的三处**：(1) #3824 在 #2997 之后新增的 `TargetChannel::GoogleAiPlan` 分支仍构造被改名的旧字段，git 无冲突但 `cargo check` 报 `E0560`，作者头上的 `rust` 检查是在 #3824 之前的 dev 上跑的看不到，一行修复；(2) `live-log-cache` 近期列表白名单里的 `actual_reasoning_effort` 去掉后既有测试仍全绿，补两条断言；(3) #3857（v2.0.154）占用了迁移 `031` / `032`，本 PR 原来的 `031_*` 与之同号，改名为 `033_*`（迁移运行器按文件名记账，不会报错，但违反一号一文件）。
- **`/diagnose` 对共享模式 Codex 槽的诊断**（#3858，接管 dofastted 的 #3856，Fixes #3850；作者提交保留为祖先，我只多一个提交）：
  - 改前：共享模式（Codex ABI 2）下 `/diagnose` 去探 `vms/<id>/run/codex-kernel.sock`（不存在），并因共享守护进程“已跟踪”而跳过 `codex_kernel_idle`，于是误报 `codex_kernel_down`。
  - 改后：新增 `resolveSharedCodexKernelTarget()` 作为共享内核目标的唯一来源（`panelKernelHealth()` 复用），`/diagnose` 改探共享守护进程与该账号的 health；404 区分“已跟踪”和“空闲未注册”；`last_error` 只对内部调用方可见并脱敏。
  - **我改的**：作者把 `credential !== 'ok'` 当账号异常，但 `kin-codex-kernel` 的 `account_health` 对 `credential: "refreshing"` 仍返回 `ok: true`、`state: "ready"`（只有 `reauth_required` / `missing` / 代理不通 / 出口断开才算 failing），所以正在刷新令牌的账号会被报成 `codex_kernel_down`；`refreshing` 现在不算异常。行为变化只在 `/diagnose` 输出，`codex_kernel_down` 不触发自动恢复动作。
- **测试**：#3829 的作者用例与我的两条断言都在既有测试文件里；#3858 的新增断言并入既有 `slot-recovery.test.mjs` 的 #3850 用例，不新增文件。
- **验证**（各自的合并树，含 #3857 的 `dev` 上）：#3829——`npm run test:ci` 302/302，102 个关联文件逐个对照基线，95 个完全相同、7 个是作者新增 / 修复的测试文件；`gateway-upstream` 186、`gateway-store` 41 的库测试，PG 集成 22/22，`pg-integration` 对真实 PG 跑全部迁移；Node 日志路径 20 处手破作者用例拦下 12，我的断言补了 `live-log-cache` 白名单，仍有 4 项存活未补（见 PR 验收评论）。#3858——`test:ci` 298/298，72 个文件对照基线，70 个完全相同；手破 12 处，作者的用例只拦下 6，补反例后 12/12。
  - **没有验证**：真实请求经网关后面板日志的两个强度列；Google AI plan 上游没有发过请求，该分支写出的 `actual_reasoning_effort`（取自 `thinking_level`）没有测试检查；真实共享 Codex 内核上的 `/diagnose`；Node 22 容器复跑；web 本地 `typecheck` / `build`（作者头上的 `web` 检查绿）。

## 2.0.155 — 2026-12-10 · 官方 Claude Code 在会话开头先后执行两种本地斜杠命令后不再 `403 fp3_mismatch`（#3849，接管 #3830，Fixes #3764）

- **官方 CC 身份校验：开头连续本地命令段里“带 caveat 的完整命令记录”也算 fp3 候选**（#3849，接管 dofastted 的 #3830；作者提交保留为祖先；我只补夹具，生产代码是作者原样，JS 与 Rust 对称）：
  - 改前：开启 `routing.compatibility.claude_code_only` 后，官方 CLI 在第一句话之前先执行一条**不带** `<local-command-caveat>` 的本地命令（如 `/model`）、再执行一条**带** caveat 的命令（如 `/effort high`），fp3 候选里没有那条带 caveat 的命令记录，整个会话稳定被本地拒绝 `403 claude_code_only`（原因 `fp3_mismatch`，#3764）。
  - 改后：`consumeLeadingMetaWrappers` 多返回 `hasCaveat`，`firstUserTextAfterLocalCommands` 改为 `scanLeadingLocalCommandRun`，在开头那一段连续命令块里把带 caveat 的完整命令记录追加为候选（只追加，原候选顺序不变）；Rust `gateway-proto/src/inbound.rs` 对称。遇到普通块、assistant 边界、非法 wrapper、非文本块就停。
  - **行为变化（身份校验的放行集合变宽）**：上述会话形状从 403 变为放行；其它形状不变，新增的 5 条反例仍判不通过。
- **我补的测试**：夹具 `test/fixtures/official-cc-compatibility.json`（Node 与 Rust 共用）只加 5 条“每条只违反一条规则”的反例（命令前没有任何 caveat、caveat 不延续到 stdout 块、caveat 命令之后出现非法 wrapper / 非文本块、caveat 之前的非 caveat wrapper），不新增测试文件。对两侧扫描函数手破 9 处，原用例只拦下 4 处，补完后 Node 9/9、Rust 9/9 被拦下（Rust 没有在补用例前单独跑）。
- **验证**（接管 PR 的合并树，`origin/dev` 上三次，最后一次在含 #3857 的 `dev` 上）：`npm run test:ci` 296/296、298/298；`strict-official-cc-verifier` 174 → 201 全过；`cargo +1.86.0 test -p gateway-proto` 112/112（含共享夹具对齐测试）；其余 7 个关联文件与基线 pass/fail 数完全相同（基线里本来就有的失败，如 `crag-opt2a-upgrade-bridge` 14/17、`persona-outbound-contract` 202/208，我没有逐个查原因）；GitHub `backend` / `ci` / `rust` 通过。
  - **没有验证**：真实 Claude Code 会话端到端（夹具全是合成文本，#3764 的线上现象我没有复现）；其它 Claude Code 版本的 fp3 采样字符是否与既有候选相撞；Node 22 容器复跑。
  - **未决**：assistant 边界之后“此前收集的命令保留”（其余非法出口都清空）没有专门用例，我不确定这是有意还是遗漏。

## 2.0.154 — 2026-12-10 · 分组池模型白名单与新旧 Anthropic 分级、默认提示词预设池、回包提示词遮蔽（池 / 成员 / 单槽三级）与注入 Token 扣减（#3857）、同版带出的测试修复（#3861）

本版的功能只有 #3857 一个 PR（另有 #3861 一个只改测试的修复，见最后一条）：72 个文件、+5401/−175，由另一个会话以维护者身份合入，我没有逐处手破它；下面写的是读它的 diff、对匹配逻辑做新旧对照探针之后的结论，以及它自己的验收文本里写的内容，两者分开写。它含两个迁移、改了调度准入、改了回包流水与计费口径，所以单独发版。

- **分组池：模型白名单与新旧 Anthropic 分级**（迁移 `031_scheduler_pool_allowed_models.sql`，`scheduler_pools.allowed_models_json`，默认 `'[]'` = 不限制）：
  - 池可以配置允许的模型：具体模型 ID、`*`、`@anthropic:new`（`claude-*` 版本 ≥ 5-5）、`@anthropic:legacy`（< 5-5）。Rust 准入（`scheduler-core/src/admission.rs`：`filter_members_detailed`、`request_matches_static_node`）与 Node（`pool-model-policy.mjs`、`slot-model-gate.mjs`）共用一份黄金夹具 `test/fixtures/pool-model-allowlist-golden.json`。不在白名单的模型在该池里被排除，原因 `ModelUnsupported`。
  - **行为变化（我用新旧实现对 21×20 个“白名单项 × 请求模型”组合做了对照，共 21 处不同）：这次同时改写了每个节点自己的 `model_allowlist` 匹配器**，不只影响新的池白名单。变严格的：白名单项 `claude-sonnet-4` 不再放行 `claude-sonnet-4-5*`，`claude-opus-4` 不再放行 `claude-opus-4-1*`，`claude-sonnet-5` 不再放行 `claude-sonnet-5-5*`，`claude-fable-5-2` 不再放行请求 `claude-fable-5`（旧实现的“前缀互相包含”会放行）；`claude-opus-5` 不再放行 `claude-opus-5-5[1m]`（旧实现这一处是误放行）。变宽的：带 `[1m]` 后缀的请求现在匹配对应的基础项（`claude-sonnet-4-5` 放行 `claude-sonnet-4-5[1m]`）；裸别名 `sonnet` / `opus` 写死映射到 `claude-sonnet-5-5` / `claude-opus-5`，所以白名单项 `sonnet` 现在放行 `claude-sonnet-5-5*`、请求 `sonnet` 命中 `claude-sonnet-5-5` 项。**升级前请检查节点的 `model_allowlist` 里有没有只写到大版本的项（如 `claude-sonnet-4`）**，有的话相应的 `-4-5` / `-4-1` 请求会被排除。
- **默认提示词预设池**：启动时（仅 Leader；备机不读不写）幂等创建 3 个默认 Anthropic 预设池（官方最简、完整官方、零注入），已存在则不动，删除后不会自动重建；`POST /api/panel/pools/presets/reset` 可重置（保留成员、模型白名单、遮蔽开关与 Key 绑定）。这些是 PR 自述的行为，我只读了种子函数的开头，没有跑过。
- **回包提示词遮蔽与注入 Token 扣减**（迁移 `032_prompt_mask_controls.sql`：`scheduler_pools.prompt_mask_mode` 默认 `'inherit'`，`scheduler_pool_members.prompt_mask_override`、`vms.prompt_mask_override` 可空）：按优先级「官方 CC / 辅助 / 透传豁免（关）> 池成员覆写 > 池策略 > 单槽覆写 > `/system` 全局开关」在 Rust 流式 SSE 与非流式路径遮蔽回包里的系统提示词片段，并扣减一次注入 Token 的成本 / 流水；OpenAI / Google 池锁定为关。流式管道统一为 `restorer -> mask_state -> limiter`，与 v2.0.153（#3853）新增的 `ClientOutputLimiter` 合并，保留截断后的 `output_tokens`。**这一块动了回包内容与计费口径，我没有验证**：没有拿真实流量对账扣减值，也没有核对遮蔽对工具调用 / 非文本帧的影响。
- **面板与 API Key**：池表单的模型选择器（新旧分级一键选）、单账号“出站协议”卡片增加 `persona_preset` 四档（`zero` 需二次确认）与 `prompt_mask_override` 三档；API Key 创建与范围校验里的命名池绑定修复。
- **验证**：合并后的 `origin/dev`（含 #3857）上，我为 #3829、#3858 做验证时跑过 `npm run test:ci`：加 #3858 的树 298/298（与 #3857 自述的 298 一致）、加 #3829 的树 302/302（#3829 自带 4 个用例），这只说明 #3857 没有把核心集弄红，不是对它的验证；GitHub 在该合并提交上 `ci` / `rust` / `backend` / `web` 成功。#3857 自带的验收（Rust 工作区 871 用例、`test:ci` 298、web 143、一处手破）是作者写的，我没有复跑。
  - **没有验证**：真实流量下的遮蔽与扣减、预设池在已有部署上的首次创建、升级后节点 `model_allowlist` 的实际取值（我没有查生产库）、`scheduler-m1b-pools-api.test.mjs` 里 PR 自述未改造的 11 个旧用例、Node 22 容器复跑。

- **同版带出的测试修复**（#3861）：#3857 往 `test/unit/scheduler-m1b-pools-api.test.mjs` 加了 3 个用例，这个文件因此成为“改动文件”，GitHub `backend` 开始运行它——文件里另外 11 个旧用例（SQLite 时代的同步 `makeHarness()`，在 PG18 下一律抛 `database not opened — call await openDatabaseAsync(...)`，自 v2.0.0 起就没人跑过，v2.0.153 的 dev 上同样 0/11）让 `dev` 上 #3857 的合入提交与本版 `dev→main` PR 的 `backend` / `ci` 变红，#3857 是带着红灯合入的。#3861 只改这一个测试文件（`makeHarness()` 改 async 并打开 PG18 测试库，另两个不走它的旧用例同样处理），不动生产代码、不改断言；改后 14/14，连续 3 次稳定。手破一处生产守卫（cli-node 提示词冲突拒绝）被拦下，另一处（重名 409 映射）存活——这些用例里没有断言重名状态码。

## 2.0.153 — 2026-12-10 · CC 原生通道下行精确补偿客户端 `stop_sequences` 与 `max_tokens`（#3853）

- **CC 原生通道（`CcNativeCrag` / `CcNativeShm`）下行响应截断补偿**（#3853，+627/−21，3 个 Rust 文件）：
  - 改前：出站 1:1 对齐官方 `claude 2.1.337` CLI 结构体时，`CcNativeBuilder` 与 CRAG `02b-native-override.mjs` 会剥离 `stop_sequences` 并将 `max_tokens` 归一化为模型官方基线（`128000` / `64000` / `32000`），但下行响应管线未做代理侧截断，导致调用方显式传入的 `stop_sequences` 不生效、小 `max_tokens` 不截断（返回 `stop_reason: "end_turn"` 而非 `"stop_sequence"` / `"max_tokens"`）。
  - 改后：在 `scheduler/crates/gateway-upstream/src/output_limiter.rs` 新增 `ClientOutputLimiter`（SSOT）并接入 `unified.rs` 的流式与非流式下行事件管线（位于 `SseRedactionRestorer` 还原之后）：
    - **出站零变动**：出站 Anthropic 报文仍 100% 维持官方 `2.1.337` CLI 结构体（不带 `stop_sequences`、`max_tokens` 维持模型官方基线）；未传 `stop_sequences` 且 `max_tokens >= 出站基线` 的常规流量保持零拷贝快路径（`raw_sse_eligible` / `native_anthropic_nonstream_eligible`）。
    - **`stop_sequences`**：采用 UTF-8 字符边界安全的前瞻尾部缓冲（`max(seq.len()) - 1`）实现跨 chunk 精确匹配与最早结束匹配，命中后下发前缀、`Usage` 与 `stop_reason: "stop_sequence"` + `stop_sequence` 字段并立即中止上游流。
    - **`max_tokens`**：客户端显式传入 `max_tokens < 出站基线` 时按固定点 UTF-8/CJK 感知预算计量可见输出（`text` + `tool_use`；仅调用方显式开启 thinking 时计入 `thinking`），达上限立即按字符边界截断、闭合未结束 `ToolCall`、下发 `stop_reason: "max_tokens"` 并中止上游流。
  - **行为变化**：仅影响经 CC 原生通道且显式传入 `stop_sequences` 或 `max_tokens < 出站基线` 的请求；Anthropic SSE 中间 delta 不含精确 token 计数，因此流中 `max_tokens` 截断存在约 ±10%–20% 字符估算误差。
- **验证**（#3853 合并提交 `b44806b29`）：
  - 本地 WSL Rust 1.86.0：`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-upstream --locked`（182 单元 + 5 集成，含 6 条 `output_limiter` 单元与 1 条全栈流式/非流式 + 出站校验集成测试）与 `cargo +1.86.0 test --workspace --locked` 全部通过；GitHub Actions `changes` / `rust` / `ci` 全绿。
  - 手破验证：在 `ClientOutputLimiter::new` 注入 `return None;` 后 E2E 集成测试真实失败（返回完整未截断文本且 `stop_reason == "end_turn"`），恢复后转绿。
  - 未验证：发版前尚未部署至生产 `ph24` / `claudeify` 跑真实线上流量（发版后即执行双服线上验证）；ARM64 镜像与发布产物交由 `release.yml` 构建验证。

## 2.0.152 — 2026-12-10 · Gemini 默认联网搜索开关（默认开启）与 agy 1.5.27 双档位 / 图片生成对齐（#3842、#3847）

本版收录两个已在 `dev` 上合入、但没有随上一版发出的 PR，都是另一个会话以维护者身份合入的，**我没有逐处手破它们**；下面写的是读 diff 和 PR 自带验收后的结论，已验证与未验证的分开写。

- **Gemini 默认联网搜索（Google Search）开关，默认开启**（#3847，+474/−70，8 个文件）：
  - 新增 `routing.gemini.default_google_search`（Node `routing-config.mjs`、Rust `resolve_gemini_default_google_search`、面板 Gemini 维护页的即时保存开关、`docs/gemini-maintenance.md` 同步），缺省为 `true`。
  - **行为变化（默认开启即生效，升级后无需操作）**：经 CRAGGemini 通道（`TargetChannel::GeminiCrag`）的非 compact 请求，四种入站协议都会被追加 `{"googleSearch": {}}`（已有则去重）；调用方 `tool_choice: none` 或强制指定单个工具时不追加；与客户端自带的 `functionDeclarations` 并存。不想要的话在面板关掉，或 `PUT /api/panel/routing` 写 `gemini.default_google_search: false`。非 CRAGGemini 通道（直连、Google AI Plan）不注入。
  - 我读 `gemini_native.rs` / `unified.rs` 的 diff 确认注入点只在 `GeminiCrag` 分支且读的是同一个路由配置；PR 自带 Rust 用例我只确认到覆盖四协议注入、与 `functionDeclarations` 并存与去重、非 CRAG 通道不注入（`tool_choice: none` / 强制单工具的例外分支有没有用例我没逐条核对）；前端并入既有 `gemini-install-pane.test.tsx`，不新增测试文件。
- **agy 1.5.27 双档位（1.5.20 + 1.5.27）规格同步与 Option 2A 图片生成对齐**（#3842，+933/−91，13 个文件）：
  - `src/config/agy-acp-spec.json` 与闭源 CRAGGemini `0.6.24` 逐字节对齐（`calibrated_agy_version: "1.5.27"`，`min_agy_version: "1.5.20"`）；Rust `p2_routes.rs` 与 Node `handle-images.mjs` 的图片接口补 OpenAI `size` → agy 7 种比例、`n` 夹到 1..4、规范化模型名；`gemini_native.rs` 流式 / 非流式解码多候选的 `inlineData` / `inline_data`，`nano-banana-*` 与 `*-image` / `imagen*` 一样去掉 `thinkingConfig`；`gemini_waf.rs` 对 1.5.27 的 `<cli_overrides>` 做去冲突；文档同步。
  - 附带 12 条旧断言按 #3523（`craggemini_system_placement` 默认 `contents`）对齐，在 `gemini-prompt-normalizer.test.mjs` 里改，不新增文件。
  - 本 PR 与闭源 `antigravity-cli-proxy` `0.6.24` 成对；**本版不改 `deploy/payload.json`，不钉选任何载荷**，所以这一版里与 0.6.24 内核配合的部分，要等载荷另行钉选才会在真实槽位里走到。
- **验证**（合并后的 `origin/dev` `c02719ebc`）：GitHub `ci` / `rust` / `backend` / `web` 全部成功；本地没有为这两个 PR 单独跑；我为 #3849 做验证时，在含这两个 PR 的 `dev`（`c02719ebc`）加 #3849 的合并树上跑过 `npm run test:ci` 296/296，这只能说明这两个 PR 没有把核心集弄红。#3842、#3847 各自的 PR 验收（含 `cli-replay` 双版本 MITM E2E、各自的手破）是作者写的，我没有复跑。
  - **没有验证**：真实 CRAGGemini `0.6.24` 与真实账号；`googleSearch` 与 `functionDeclarations` 同时出现时上游是否一律接受（PR 用例只断言请求体形状）；默认开启后对额度、响应里 grounding 字段与计费口径的影响；Node 22 容器复跑。

## 2.0.151 — 2026-12-10 · Codex 已有凭据再次导入不再因期望代次写死 0 而 `409 generation_conflict`（#3843，接管 #3839，Fixes #3833）

- **Codex 凭据导入：调用方没传期望的 `credential_generation` 时先读内核当前代次**（#3843，接管 dofastted 的 #3839；原提交保留为祖先；我只多一个提交）：
  - 改前：`importCodexAccountCredential` 在调用方（`commitImportedCodexVm`、`vm-package.mjs`）没传 `expected_credential_generation` 时写死 0。内核导入的比较是“凭据文件不存在则 0，否则当前代次”，所以对**已有凭据**的槽位再次 OAuth 授权必然 `409 generation_conflict`（#3833，我在 dev 上用探针复现）。
  - 改后：调用方省略时先 `GET /internal/v1/accounts/:ref/health` 读 `credential_generation`，再 `PUT`；遇到 `409 generation_conflict` 最多重试 3 次；显式传值则跳过 health、不重试；显式值非法返回 400；health 失败或缺少该字段返回错误，不静默退回 0。
  - **我在 #3839 里发现并修了一个缺陷**：`codexUdsRequest` 把响应 body 展开到结果上，body 里的 `ok`（内核 health 的账号健康标志，凭据缺失或需要重新授权时为 `false`）会盖掉传输层的 `ok`；#3839 用 `!health.ok` 判断“内核是否回答”，结果**新账号首次导入**（health 的 `credential_generation` 为 `null`）会回归失败，**需要重新授权的账号再导入**（正是 #3833 的场景）也没修好。改为用 HTTP 状态判断，并把显式 `null` 按内核语义当 0；键缺失仍报 502。
  - **行为变化**：调用方省略期望代次时，导入前多一次 `GET health`；新账号与需要重新授权的账号现在能导入；导入请求的序列变了（`GET` + `PUT`，冲突时重复）。
- **测试**：#3839 自带的用例并入既有 `codex-kernel-client.test.mjs` 与 `codex-reauth-unrest.test.mjs`；我在 `codex-kernel-client.test.mjs` 的同一条用例里加了 6c 一段（新账号、需要重新授权两个 health 形状），不新增用例或文件。
- **验证**（接管 PR #3843 的合并树，最新 `dev` 上）：`npm run test:ci` 296/296；Codex 客户端 / 重新授权 / 打包相关共 14 个 stem，10 个文件产生结果，逐个对照 dev 基线：8 个完全相同，另 2 个是新增用例所在的文件（`codex-kernel-client` 24 → 25、`codex-reauth-unrest` 6 → 7）；GitHub `backend` / `ci` 绿。
  - 探针（假内核按 `kin-codex-kernel` 源码语义写）：dev——新账号成功，已有凭据的两种情况都 409；#3839 原样——新账号失败、健康账号成功、需要重新授权失败；本版——三种都成功。
  - 手破 4 处全部被拦下（改回 `!health.ok` 即 #3839 原样；`null` 不当 0；键缺失也当 0；去掉状态码判断）；#3839 自带用例对第一项存活（它的假 health 恒为 `ok: true`）。
  - **没有验证**：真实 Codex 内核与真实账号；Node 22 容器复跑；我没有重新验证作者的 3 次重试上限对各变异的敏感度。

## 2.0.150 — 2026-12-10 · 修复 Gemini 账号被误判 `VALIDATION_REQUIRED` 而长期不可调度（#3834，接管 #3832）、Google/Gemini 风控默认不拦截并加固 Rust WAF（#3825）、钉选 CRAG 6.0.15 调用方工具契约隔离（#3831）

本版一次带出三个合并：#3834 是你要求的紧急修复；#3825、#3831 在 v2.0.149 之后已经合入 `dev`，由另一个会话合并并在 `ph24` / `claudeify` 做过金丝雀，发版时一并带出（发版链要求 CHANGELOG 覆盖全部未发布合并）。

- **修复可正常推理的 Gemini 账号被 `VALIDATION_REQUIRED` 持续拦截、被调度器永久摘除**（#3834，接管 #3832；原 PR 的两个提交保留为祖先，我只多一个提交）：
  - 改前（PR 自述，来自 `claudeify` 线上现象，我没有复现）：账号的 `loadCodeAssist` 与 `fetchAvailableModels` 都是 200 且有完整模型列表，但辅助接口 `retrieveUserQuotaSummary` 偶发 403 `VALIDATION_REQUIRED`，被直接写成阻塞态 `eligibility=verification_required`；面板“测试模型”（`test-chat`）经 loopback 推理成功或手动“恢复”后，`gemini-host` 内存与持久化里的 `account.eligibility` 都不被清；宿主的清理与刷新路径漏清 `http_status` / `error_code` 等残留，后台恢复探针在 `call_models` 为空时直接跳过。第二个提交针对调度器：`classifyErrorClass` 把可恢复的 `verification_required` / `location_unsupported` 归为 `permanent_ban`，节点被永久置为不可调度；Rust 数据面下发 `auth_dead` 后，节点同时有模型级 429 冷却时 `unrestAfterHealthyCheck` 跳过解锁。
  - 改后：
    - `gemini_host_account.py`：`fetchAvailableModels` 返回 200 且有模型时，`retrieveUserQuotaSummary` 的 403 `VALIDATION_REQUIRED` 不再写入阻塞态，只保留安全的 `validation_url` 提示；`TOS_VIOLATION` 等仍照旧阻塞。
    - `gemini-host.py`：新增 POST 操作 `clear-eligibility`（`verified: true|false`）；清理路径补清 `http_status` / `error_code` / `error_message` / `upstream_reason` / `appeal_url`；后台恢复探针在 `call_models` 为空时回退检查 `account.models`。
    - `routes.mjs`：test-chat 成功后调用 `clear-eligibility(verified: true)`、清除可自动恢复的 `unschedulable`、清调度器限制并触发同步；`recover` 与**代理换绑**（PR 描述里没写这一处）调用 `clear-eligibility(verified: false)`。
    - `scheduler-runtime.mjs`：`verification_required` / `location_unsupported` 从 `permanent_ban` 改归 `auth_error`；`scheduler.mjs`：`unrestAfterHealthyCheck` 在存在模型级冷却时也能解开过期的 `auth_dead` 锁。
  - **行为变化**：① `verified=true` 对没有阻塞态的账号也会盖“已验证”戳、写盘并强制预热一次，即每次面板 test-chat 成功都会触发（手动低频操作）；② `classifyErrorClass` 在 `scheduler-runtime.mjs` 里是共享函数，这两个信号以前会让节点永久不可调度，现在不会；我没有逐个调用点核对只有 Gemini 会产生这两个信号，也没有核对 Rust 数据面是否有对应分类。
  - **我加的（接管提交）**：`routes.mjs` 里 `recover` 与代理换绑两处 `callHost(...).catch(...)` 在 `callHost` 返回非 Promise 时抛 `TypeError`（映射成 503），三个现有测试文件因此比基线多红（`gemini-routes-import-proxy` 16/19、`gemini-host` 54/57、`gemini-proxy-seats` 8/9；它们不在 `test:ci`，PR 的 GitHub 检查不跑）。生产里 `callGeminiHost` 是 async，线上不受影响；改为 `try { await … } catch {}`。两个写死宿主调用序列的断言按新行为更新。
- **测试**：#3832 自带 2 条面板路由用例与 2 条 Python 探针用例；接管提交在既有 `gemini-host-shards.py` 补 `gemini-host.py` 侧的断言（它的 8 处改动此前一条用例都没有），不新增测试文件。
- **验证**（接管 PR #3834 的合并树，最新 `dev` 上）：`npm run test:ci` 296/296；Gemini / 调度 / 载荷 / 目录相关测试共 81 个 stem，71 个文件产生结果，逐个对照 dev 基线 70 个完全相同，另一个是新增用例所在的 `gemini-verification.test.mjs`（1 → 3）；`gemini-host.test.mjs` 57/57（基线 56/57，接管提交修了基线上就有的两条过期断言）、`gemini-routes-import-proxy` 19/19、`gemini-proxy-seats` 9/9、`gemini-host-shards.py` 通过；GitHub `backend` / `ci` 绿。门禁是在接管分支倒数第二个提交上跑的，最后一个提交只改 `gemini-host.test.mjs`，我单独跑了该文件和手破。
  - 手破：#3832 自带用例对 host 侧 8 处变异全部存活；补用例后 host 侧 10 处里 9 处被拦下，**仍存活 1 处**（`refresh_account` 的 `inference_proven` 分支里新增的 `http_status` 清理，我没有构造出该状态）。#3832 自带的面板路由用例拦下接线的 4 处变异；**仍存活**：test-chat 被取消 / 失败时仍清理（`run.cancelled` / `run.state` 守卫）、Python 探针里“压制 403”的两个子条件（`model_status == 200`、`models` 非空）。我另用真实的 `Host` 对象把 `clear-eligibility` 的 12 个场景走了一遍，行为与 PR 描述一致。
  - **没有验证**：真实 Gemini 账号与 `claudeify` / `ph24` 线上现象；`classifyErrorClass` 的 Rust 对应实现；Node 22 容器复跑。
- **Google/Gemini 风控默认不拦截并加固 Rust WAF**（#3825，PR 自述，合并者验收，我只核对了它与 #3834 的关联测试）：
  - 改前：Gemini 上游 429 默认触发 10 分钟会话封禁与 400 `refusal_guard` 止损，且没有独立开关；JEV / 硬正则 / 蒸馏在未配置白名单范围时默认放行进入 Google/Gemini 平台检测；Rust `gemini_waf.rs` 处理 Claude Code `2.1.337` 且 Turn-1 超 190KB 回落 `systemInstruction` 的请求时，`strip_cc_structural_sections` 的执行顺序与 `# Harness` 判定有误，Node 的 `dual_use_security_cc` 未移植到 Rust，导致 `Dual-use security tools …` 漏发上游触发 Google 429。
  - 改后：新增独立开关 `refusal_gemini_429_block_enabled` / `gemini_429_block_enabled`（**默认 `false`**）控制 Gemini 429 止损与封禁（Claude 既有 `refusal_session_block_enabled` 默认行为不变），新增与 `openai_platform_enabled` 对称的 `google_platform_enabled`（默认 `false`）；修复上述 Rust WAF 两处并补 `scrub_dual_use_security_policy`。
  - **行为变化**：升级后 Gemini 的 429 默认**原样透传**，不再返回 400 并封禁会话；需要旧行为的实例要在面板里把该开关打开。PR 自述在 `ph24` 回放 191KB 的真实 429 入站包，修复前 429、修复后 200。
- **钉选 CRAG 6.0.15：调用方声明了工具就不再强拼官方 Claude Code 内置工具**（#3831，配套闭源内核 `dofastted/crag#86`，PR 自述）：
  - 改前：`CRAG 6.0.10–6.0.14` 在 `assembleNativeOverrideEgress` 里无条件把 14 个官方 Claude Code `2.1.337` 内置工具合并进 `tools[]`；非 CC 客户端的自定义工具（经 `vm2api` 改写成 `mcp__ext__*`）或受限工具集的请求，上游模型会选中没声明的 `Bash`，下游报 `Upstream returned a function call outside the current tool contract. rawName="Bash"`。
  - 改后：调用方声明了 ≥1 个工具就原样保留调用方的 `tools`，不再强拼；只有调用方没有工具时才回退到 14 工具骨架。`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选 `payload-2026.12.10-crag-6.0.15`。
  - 我核对了：`payload.json` 里 6.0.15 的 3 条（二进制、`.payload.enc`、`manifest.json`）与 GitHub Release 资产的大小和 sha256 逐项相同；`kernel-catalog` / `install-payload` 测试在门禁里跑（结果见上）。PR 自述已在 `ph24`（7/7 槽）与 `claudeify`（64/64 槽）热切并做真实推理工具契约冒烟（仅声明 `mcp__ext__bash` 时返回 200 且没有 `Bash` 越界）。
  - **没有验证**：我没有在 KVM 客机 / custom-os / 其它 Docker 槽里运行 6.0.15；`install.sh` 的 `SYNC_WRAP` 默认会把活跃 CRAG 槽同步到钉选版本。

## 2.0.149 — 2026-12-10 · Rust 原生 Google AI Plan（pi）独立接入点与单账号链路切换、钉选 CRAG 6.0.14 修复逐轮 `output_config.format` 泄漏（#3824、#3821）

- **Rust 原生 Google AI Plan（`pi#12614`）独立接入点与单账号链路切换**（#3824）：
  - 改前：Gemini 推理流量仅支持原生 CRAGGemini 链路，不支持官方 Google AI Plan（Google Interactions API `:createPerUserQuota` + PKCE/ES256 DPoP OAuth），无法脱离 CRAGGemini 宿主作为独立接入点运行，也不能按账号粒度在官方转发与 CRAGGemini 之间切换或自动回退。
  - 改后：
    - **Rust 协议与 OAuth/DPoP（`gateway-platform` / `gateway-upstream`）**：在 Rust 数据面主线完整实现 Google AI Plan 协议栈——固定 4 模型目录（`gemini-4-hydrogen` / `gemini-4-neon` / `gemini-4-carbon` / `gemini-3.5-flash-lite`）、thinking level 截断、采样参数剥离、`store: false` / `stream: true`、自定义 UA / 请求头 / System Prompt 改写、PKCE S256 + P-256 原始 64B `R||S` DPoP（换码 `jti = base64url(SHA-256(code))`、`peruserquota` scope + OIDC ID Token 校验、刷新双重试含 `DPoP-Nonce` 与时钟偏移）、AES-256-GCM 凭证加密、共享账号代理 fail-closed 解析（`FleetSnapshotStore` → `gemini-host` UDS → PG `proxies`，过滤 `dead` 与保留 `px-local*`）及完整 `pi#12614` 错误分类。
    - **独立接入点 + 账号粒度路由（`scheduler-core` / `gateway-bin` / `web`）**：新增 `/v1/google-ai-plan/*`（Anthropic Messages + 本地 `count_tokens`、OpenAI Chat、OpenAI Responses、Gemini v1beta、原生 `interactions:createPerUserQuota`、模型目录）与 `/v1beta/interactions:createPerUserQuota`，严格校验 API Key `category=="api"`、`group_type`、pool 绑定、`allowed_gemini_envs` 与 `allowed_models`；调度器通过版本中立外部 overlay 挂载独立账号并增强共享账号（显式 `google_ai_plan` 账号绕过 CRAG 侧 `disabled`/`auth_*`/`crag_license_invalid` 并保留人工 `schedulable=false` 禁用与基线节点遥测）；管理面板（`/api/panel/gemini/google-ai-plan/*` + React UI）支持独立导入账号及按账号切换 `inherit` / `craggemini` / `google_ai_plan` / `auto_fallback`。
    - **Node 侧零业务逻辑**：仅在 `notify.mjs` / `routing-runtime.mjs` / `routing-config.mjs` / `slot-prefs.mjs` 保留 4 处最小配置防覆盖与 `oauth_client_secret` 脱敏钩子。
  - **影响提示（OAuth 客户端配置）**：仓库零硬编码第三方 Google OAuth Client ID/Secret；使用 Google AI Plan OAuth 登录前需通过管理面板（`routing.json`）或环境变量 `VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID` / `VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET` 注入，未配置时 fail-fast 返回 `InvalidInput`。现有 CRAGGemini 账号默认保持 `inherit` 原行为不变。
- **钉选 CRAG 6.0.14 与网关逐轮 `output_config.format` 剥离**（#3821，Fixes #3810，配套闭源内核 `dofastted/crag#85` / `payload-2026.12.10-crag-6.0.14`）：
  - 改前：`CRAG 6.0.13` 将顶层 `output_config` 整体深拷贝到注入的 `messages[1].output_config`，导致带结构化输出（`output_config.format`）的请求被上游 Anthropic API 拒绝（`HTTP 400 invalid_request_error: messages.1.output_config.format: Extra inputs are not permitted`）；Rust 网关 `cc_native.rs::sanitize_turn_output_config` 亦未剥离 `format`。
  - 改后：`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选 `payload-2026.12.10-crag-6.0.14`（`CRAG 6.0.14-native-v4`，GitHub Releases + CF R2 双渠道一致，零密钥轮换），内核与 Rust 网关 `sanitize_turn_output_config` 统一白名单仅在逐轮 `messages[].output_config` 保留 `effort` 与 `task_budget`，`format` 仅留顶层。
- **验证**：
  - `#3824` GitHub Actions `changes` / `web` / `backend` / `rust` / `ci` 全绿；本地 WSL PG18 + Redis 8 `cargo +1.86.0 fmt/clippy/test --workspace --locked`（含 `google_interactions` 8/8、`google_ai_plan` 12/12、`google_ai_plan_e2e` 3/3、`e2e_gateway_integration` 19/19）、`npm run test:ci`（13/13，含 `api-channel-routing` 50/50）、`gemini-routing-config`（16/16）、`web test:ci` + 关联单测（11 文件 171/171）+ `typecheck` + `build` 全部通过；4 项单点手破（OAuth callback `state` 校验、无 PG 代理 fail-closed、`category=="api"` 403 守卫、`oauth_client_secret` 脱敏）均真实变红并在恢复后转绿。
  - `#3821` GitHub Actions 全绿；本地 `gateway-platform` 62/62、`kernel-catalog` 50/50、CRAG 6.0.14 回归 6/6 与 `crag-runtime` 192/192、CRAG 6.0.13 手破复现通过，并在生产 `ph24`（金丝雀 `vm-31`）与 `claudeify` 实测结构化输出请求返回 HTTP 200。
  - 未验证：`#3824` 尚未连接真实线上 Google AI Ultra 账号直连 `oauth2.googleapis.com` / `generativelanguage.googleapis.com`，未在真实多进程 `gemini-host.py` / `ph24` 实测；ARM64 镜像与发布产物交由 `release.yml` 构建验证。


## 2.0.148 — 2026-12-10 · 节点上的 custom-erofs KVM 槽刷新 / 导入凭据后同步进 guest（#3817，接管 #3816）

- **节点 custom KVM 槽的凭据刷新 / 导入现在会经 kin-slot-agent 推进 guest**（#3817，接管外部作者 panjinhe 的 #3816；作者提交保留，`Co-authored-by` 已带；生产代码是作者原样，我只补测试）：
  - 改前：集群节点上的 custom-erofs（`crag-debian13`）KVM 槽，刷新或导入后只经 SFTP 把 `credentials.json` 写到节点；guest 里的 crag-v2 读的是 kin-slot-agent 在启动时写入的那份。作者的描述：首次轮换令牌后每个请求都得到上游 401 `OAuth access token has been revoked.`，对运行中的槽导入凭据则得到 `OAuth access token is not configured`，这些 401 被判成 `auth_dead` / `permanent_ban`，健康账号被锁；作者在生产上见到一个节点 7 个账号数小时内全部不可用，重启 / 恢复（启动时同步）后恢复。我没有复现这条因果。
  - 改后：`slotHost()` 对节点 custom KVM 槽的 `syncCredentials` / `onImport` 改用 `pushRemoteCustomKvmSlotCredentials`：先照旧推到节点（保留容器内那份与官方 CLI 链接），再经 `createRemoteKvmSlotAgentClient` 把 `credentials`（以及存在时的 `kernel.json`）同步进 guest；语义与本机 custom KVM 槽一致。
  - **行为变化**：槽容器在运行而 agent 不可达 / 拒绝时，这两个入口现在抛 502（此前静默成功）；容器已停则返回 `slot_stopped` 跳过（下次启动由内核 supervisor 同步）。导入会因此返回 `credential_import_failed`，刷新后的投影重试 2 次后再抛；调用方已有处理，我没有逐个调用点跑真实流量。
- **测试**：作者 1 条用例并入 `panel-credential-ssot.test.mjs`；我在既有 `cluster-placement.test.mjs` 补 2 条（复用 `fakeNode` 与 `bindPlacement`，不新增测试文件）：经 `slotHost()` 的 `syncCredentials` / `onImport` 先写节点 SFTP 再推 guest agent，非 KVM 节点槽不调 agent；agent 不可达时由节点 docker 回答容器是否在运行（面板记录 `stopped`、容器在跑 → 502；容器已停 → `slot_stopped`）。
- **验证**：
  - 验证树为 `origin/dev` 合入本分支：`cluster-placement.test.mjs` dev 基线 33/33、本分支 35/35；`panel-credential-ssot.test.mjs` 9/9 → 10/10；`npm run test:ci` 296/296；12 个关联测试文件对照基线 12 个里 10 个完全相同、另 2 个是新增用例所在的文件。把 `slot-host.mjs` 换回 dev 版本，我的第 1 条用例红。
  - 手破 9 处（`slot-host.mjs`）：只有作者用例时拦下 3 处，存活 6 处，其中**两处接线去掉（等于回到 dev 的缺陷）作者用例都拦不住**；加上我的 2 条用例后 8 处被拦下（另加 1 处“默认 `isRunning` 恒为 false”也被拦下）；**仍存活 1 处**：节点推送返回 `pushed: false` 时提前返回，它与不提前返回等价（同一个缺失的本地凭据文件下 guest 推送返回同样的 `local_missing`），我没有构造出能区分的输入。
  - 未验证：真实节点上 custom KVM 槽的刷新 / 导入（作者写了 2.0.146 上的生产验证，我没有复现）；真实 kin-slot-agent 的应答形状（用例用假 `docker` 与本机 http 服务代替，只覆盖 `{ id, ok }`）；`runtime.container_name` 与 `runtime.container` 同时设置且不同的槽；Node 22 容器复跑；`ph24`。


## 2.0.147 — 2026-12-10 · Gemini 原生入口不再因历史里没有名字的 `functionCall` 返回 400（#3813，接管 #3811）

- **修复历史里没有 `name` 的 `functionCall` 让会话永久卡死**（#3813，接管外部作者 Niutopia 的 #3811；作者提交保留，`Co-authored-by` 已带；生产代码是作者原样，我只补测试）：
  - 改前：`parseGeminiNativeInbound` 遇到历史里任何一个没有 `name` 的 `functionCall` 就返回 400 `functionCall.name is required.`；客户端每轮重发同一段历史，这一个 part 会让会话永久被拒（作者在生产上见到 13 分钟内连续 15 个 400，起点是 4 次被取消的流式回合）。
  - 改后：先扫一遍收集 `functionResponse` 的 `id -> name`；无名调用若有同 id 的回复就用回复里的名字，否则说明这次调用没有跑完，只丢弃这一个 part，该轮其余内容保留；一轮只剩这个调用时整轮不再发出。上游 Gemini 本来就拒绝无名调用，原来能成功的请求不变。
  - **范围**：只改 Node 路径（`gemini-convert.mjs`）；Rust 网关的 `gateway-proto/src/wire/gemini.rs` 解析 `functionCall` 时 `name` 缺省取空串，解析阶段不报错，后续阶段是否拒绝我没有查。
- **测试**：作者 1 条用例并入既有 `gemini-convert.test.mjs`；我补 1 条（带空白的 id 仍能修复、三种非法 `contents` 条目仍是 400 而不是 `TypeError`），不新增测试文件。
- **验证**：
  - 验证树为 `origin/dev` 合入作者头：`gemini-convert.test.mjs` dev 基线 73/73、作者 74/74、加我的 75/75；`npm run test:ci` 296/296；17 个关联测试文件对照基线 16 个完全相同。把 `gemini-convert.mjs` 换回 dev 版本，作者的新用例红。
  - 手破 9 处：作者原用例拦下 4 处，我的用例再拦下 3 处；**仍存活 2 处**：`openByName` / `lastByName` 用原始 `fc.name`（可能为空）而不是修复后的名字，我没有构造出能区分的请求，也没有证明它们等价。
  - 未验证：真实 Gemini 客户端（编码代理）经 `streamGenerateContent` 的端到端请求；Rust 路径；Node 22 容器复跑；`ph24`。


## 2.0.146 — 2026-12-10 · SQLite 回滚前核验备份与原库、停服失败即中止、安全检出（#3807，接管 #3273）

- **`replace-db-to-pg.sh --rollback` 的回滚安全加固**（#3807，接管外部作者 DNAlec 的 #3273；作者提交保留，`Co-authored-by` 已带；生产代码是作者原样，我只补测试）：
  - 改前：回滚把 `stop_control_plane` 的错误吞掉；找不到 `.env.bak` 备份也照样把驱动改成 sqlite 并启动；`git checkout -f` 覆盖操作者的本地修改；不核验原 SQLite 是否存在或被改过。把脚本换回 dev 版本后，本 PR 的 23 条新增用例里 22 条变红，所以这些缺陷在 dev 上确实存在。
  - 改后：回滚前核验“最新一次迁移备份完整、原 SQLite 与 WAL 与备份一致且文件身份未变、Git 检出安全”；停服失败即中止且配置不变；停服后再核验一次，失败则保留配置、保持停止，不启动未核实的 SQLite；Git 检出保护暂存 / 未暂存 / 未跟踪 / 被忽略文件，拒绝软链与父目录被替换；迁移失败路径由单一 EXIT trap 处理。
  - **行为变化 / 运维注意**：① 没有可核实的备份时回滚直接失败（此前照样切换）；② 停服前检查失败保留当前服务，停服后检查失败保留配置并**保持停止**，需要人工处理；③ 旧备份（原脚本没有记录 SQLite 路径）必须显式传 `--sqlite PATH`，而 `install.sh db-rollback` 固定不传该参数，这类旧备份要直接运行 `bash deploy/replace-db-to-pg.sh --dir <安装目录> --rollback --sqlite <SQLite 路径>`；④ 执行过离线 schema 追平（备份里有 `pre-catchup/`）的迁移不再自动回滚，需要人工核实。
- **测试**（我）：在既有 `test/deploy/test_install_pg.py` 补 3 条用例（不新增测试文件）：本地改过的 `VERSION` 拒绝回滚、目标提交改了 `.env.postgres` 拒绝回滚、被忽略的文件不被检出覆盖。
- **验证**：
  - 验证树为 `origin/dev` 合入本 PR：`test_install_pg.py` dev 基线 35 例 -> 合并 #3273 后 55 例 -> 加我的 3 条 58 例，全过；`bash -n` 通过；本 PR 不碰 JS / Rust / Web。
  - 手破 20 处守卫：作者原版 55 例拦下 10 处、存活 10 处；我的 3 条拦下其中 3 处；仍存活 7 处（2 处与核验阶段重复、1 处 `.env` 重复守卫，另 4 处没有用例：符号链接备份目录、空库放行、SQLite 魔数检查、记录输入路径比对），已在 PR 验收评论里逐项写明。
  - 未验证：真实 Docker / systemd 部署上的迁移与回滚；`scripts/verify-pg-migration-e2e.mjs`；Node 22 容器复跑；shellcheck 本机没有安装；`ph24`。


## 2.0.145 — 2026-12-10 · Node 侧 API Key 分层权限准入、远端小文件读取上限与证据路径约束（#3414）

- **Node 侧 Key 准入补回分层权限**（#3414，外部作者 Niutopia；作者原头合入，我未改动；维护者 12-08 已认可修复方向）：
  - 改前：`keyScopeFromRecord` 不返回 `permission_tier`，`keyAllowsVm` 里 `resource` / `tenant` 两条分层分支在 Node 路径上读到的永远是 `undefined`：没有绑定 VM 的 `resource` Key 被当成全通 Key；`group_type` 为 `anthropic` / `openai`、`allowed_vms` 为空的 `tenant` Key（含带 `owner_id` 的历史租户 Key）被拒绝全部 VM。
  - 改后：非 `platform` 层级带出 `permission_tier`；有 `owner_id` 却是 `platform` 的收敛为 `tenant`（与 Rust 网关 `gateway-store/src/auth.rs` 一致）；池缓存键加库实例前缀。
  - **行为变化（权限语义）**：Node 回退路径上，未绑定 VM 的 `resource` Key 现在拒绝全部 VM，空 `allowed_vms` 的 `tenant` Key 现在放行同平台 VM。生产数据面主线是 Rust 网关，这只影响仍走 Node 的请求。
- **远端文件读取与 SSH 执行**（#3414）：`readRemoteFileNoFollow` 的 `maxBytes < 65536` 时解码出乱码（`execCollect` 丢的是 base64 前部）已修；`execCollect` 用 `StringDecoder` 处理跨 chunk 多字节字符，stdout 保留前缀、stderr 保留尾部；`connectSsh` 在握手超时或同步 connect 抛错时销毁跳板 socket；远端临时文件目录改用 `path.posix.dirname`。**这是潜伏缺陷**：线上只有 `direct-link`（16 KiB）与 `crag-license`（32 KiB）传小上限，读的都是小文件。
- **证据存储**（#3414）：读取与删除前把数据库里的相对路径限制在证据根目录内，拒绝符号链接与非常规文件，`gunzip` 加输出上限，截断尾部时去掉落单的代理项字符。防御性加固，不是已知被利用的漏洞。
- **测试**：3 个新用例并入既有文件（`key-scope` 10 -> 11、`remote-fs` 1 -> 4、`evidence-store` 由 dev 上的 0/1（仍用已删除的 SQLite 夹具）迁到 PG18 夹具后 15/15）。
- **验证**：
  - 验证树为 `origin/dev`（`f9c95198cbcc46c9604db2144f2106bbc46cc618`）合入 #3414：`npm run test:ci` 296/296；21 个关联测试文件逐个与 dev 基线对照，18 个完全相同（其中 6 个基线上本来就有失败）；把 4 个源文件分别换回 dev 版本，PR 的新用例都变红。
  - 手破 25 处单点变异：9 处被拦下、15 处存活（冗余防线、等价变异与未覆盖项已在 PR 验收评论里逐项归类）；4 个组合变异全部被拦下。
  - 未验证：真实 sshd 上的远端读取（BSD / macOS 分支未测）、Node 回退路径下 `resource` / `tenant` Key 的端到端请求、`execCollect` 全部调用点的输出大小、Node 22 容器复跑、`ph24`。


## 2.0.144 — 2026-12-10 · 账号池删除补全引用检查并与 `scheduler_pools` 同事务双写、Key 绑池并发串行化；稳定 `panel-public-boot` 测试（#3342、#3802）

- **账号池（`vm_pools`）一致性加固**（#3342，外部作者 Niutopia；作者原头合入，我未改动）：
  - 改前：① `deleteVmPoolAsync` 只数 `api_keys.vm_pool_id`。我在 dev 上实测，只被 `api_key_pool_bindings` 引用（`vm_pool_id` 为空）的池可以被删除，绑定被静默带走；面板绑 Key 只把默认池写进 `vm_pool_id`，所以多池 Key 的非默认池会踩到。② `vm_pools` 与 `scheduler_pools` 的镜像写入在池写入之后另行执行，且函数体包在 `try { … } catch {` 里，失败被吞，两边会不一致。③ 删池与 Key 新增 / 更新没有互斥。
  - 改后：① 删池同时数 `vm_pool_id`、`default_pool_id`、`api_key_pool_bindings`，被引用时 409 `vm_pool_in_use`；② 池创建 / 更新 / 删除与 `scheduler_pools` 镜像在同一个数据库事务里，任一失败整体回滚（`scheduler_pool_name_taken` 等映射为 409），`vm_ids` 去重，成员唯一键冲突映射为 `vm_in_other_pool`；③ 带 `vm_pool_id` 的 Key 新增 / 更新与删池在事务里取按池的 `pg_advisory_xact_lock`，锁内再确认池存在（路由层本来就校验池存在，这是防并发的第二道）。
  - **行为变化**：删池在“仅被绑定表或 `default_pool_id` 引用”时由成功变为 409；镜像失败不再被吞，会让池写入整体失败；带 `vm_pool_id` 的 Key 新增 / 更新多一次事务和一把按池的锁。没有迁移，没有配置项变化。
- **稳定 `panel-public-boot` 测试**（#3802，外部作者 Niutopia；作者原头合入）：`3-OS machine_profile` 用例断言 `cpu_cores >= 8`，而画像目录里有 6 核机型，该断言时不时失败（同用例单跑 25 次，dev 失败 7 次、PR 0 次）。改为断言公开特征携带画像自己的 `cpu_cores`。只改测试，无生产变化。
- **验证**：
  - 验证树为 `origin/dev` 合入 #3342：`npm run test:ci` 295/295；`vm-pools.test.mjs` dev 基线 0/3（仍用已删除的 SQLite 夹具）-> 8/8；`impact-tests` 选出的 70 个关联文件，在同一个 dev 提交上对照基线与 PR 树，69 个完全相同（其中 19 个基线上本来就有失败，我没有逐个查原因），唯一不同的是 `vm-pools`。#3802 在独立的 dev 合并树上验证（与 #3342 无共同文件，没有在两者合并后的树上整体再跑）。
  - 手破 #3342 共 15 处：11 处被拦下；存活 4 处：3 处是冗余防线（计数里的 `default_pool_id` / 绑定表两臂互为冗余、`vm-pools.mjs` 的去重与 repo 层重复），**1 处是未覆盖路径**：`isMemberUniqueViolation` 整个改成恒假仍全绿，“并发 23505 映射为 `vm_in_other_pool`”这条映射没有用例。#3802 的断言对 `cpu_cores` 派生的常数 / 加一变异都变红。
  - 未验证：真实控制面上的建池 / 绑 Key / 删池端到端；多实例（蓝绿）下的锁行为；线上存量数据里“仅绑定表引用的池”的盘点；Node 22 容器复跑；`ph24`。


## 2.0.143 — 2026-12-10 · 修复后端 `ws` / `ip-address` 与 Web `zod` / `vite` / `seroval` / `decode-uri-component` 的已知安全公告（#3478）

- **依赖安全补丁**（#3478，外部作者 DNAlec；作者原头合入，我未改动）：
  - 改前：`npm audit` 在后端锁上报 `ws`（high，8.0.0–8.22.2）与 `ip-address`（moderate，<=10.7.3）；`pnpm audit` 在 Web 锁上共 27 条，其中 `vite` / `zod` / `seroval` / `decode-uri-component` 各有 high。
  - 改后：后端只升 2 个包（`ws` 8.22.0 -> 8.23.1、`ip-address` 10.5.0 -> 10.7.7），`npm audit` 为 none；Web 升 `zod`（^4.6.6，锁 4.6.7）、`vite`（~8.2.4，锁 8.2.6，随之 `rolldown` 1.2.5 -> 1.2.19）并用 `pnpm.overrides` 钉 `seroval` 1.6.11 与 `decode-uri-component` 0.5.1，这四个包的公告消失（Web 公告 27 -> 14）。
  - **没有解决的**：剩下的 14 条 Web 公告（`cross-spawn` critical/high、`brace-expansion`、`minimatch`、`@vitest/mocker`、`katex`）都是开发期工具链（`eslint` 等）的传递依赖，不在这个 PR 范围；需要另开 PR。
  - 锁文件逐项核对：后端锁只有两个包的 `version` / `resolved` / `integrity`；Web 锁新增的都是上面的包，`resolution` 都带 `integrity`，没有非注册表来源。
- **验证**：
  - 验证树为 `origin/dev`（`b95229ed31788342b0cf1a7ea9556067357ba84f`）合入 #3478：后端 `npm run test:ci` 295/295；用到 `ws` / `ip-address` 的测试文件与换回 dev 旧依赖的基线逐个一致（`responses-ws` 33/37、`slot-shell-kvm` 0/2 在基线上本来就这样）；Web `tsc -b`、`vite build` 通过，`vitest run`（9 个文件）143/143。
  - GitHub 上该 PR 头的 `web` 作业（pnpm 10、`--frozen-lockfile`、`test:ci`、`typecheck`、`build`）在 12-08 通过（当时的 dev），本地结果是对现在 dev 的补充。
  - 未验证：在现在的 dev 上用项目指定的 pnpm 10 做 `--frozen-lockfile`（本机 pnpm 12.26 连 dev 基线也报 overrides 不一致，我用 `--no-frozen-lockfile --ignore-scripts` 装出了与锁一致的版本）；真实终端 / 桌面 WebSocket 会话在新 `ws` 下的端到端使用；Node 22 容器复跑；`ph24`。

## 2.0.142 — 2026-12-10 · 修复裸 `ephemeral` 缓存 5m 降级与 Bun 遥测 `node_version` 漂移、钉选 CRAG 6.0.13 及修复 Gemini 维护包授权模块路径（#3793、#3796、#3797）

- **修复裸 `{"type":"ephemeral"}` 触发 `5m` 缓存降级、对齐 Bun 遥测 `node_version` 并钉选 CRAG 6.0.13**（#3797，配套闭源内核 `dofastted/crag#84` / `payload-2026.12.10-crag-6.0.13`）：
  - **1h 缓存保真**：改前 `gateway-proto/src/wire/anthropic.rs::parse_cache_control_mark` 与 `gateway-upstream/src/unified.rs::resolve_proto_cache_ttl` 将真实 CC 经 `ANTHROPIC_BASE_URL` 发出的无 `ttl` 裸 `{"type":"ephemeral"}` 强转成显式 `5m`，导致线上长会话整包缓存退化为 `5m`（含级联污染 `messages[1]`）；改后在 `gateway-ir` 新增 `CacheTtl::Omitted` 并在网关与内核（`02b-native-override.mjs`）双端按路由默认 `1h` 补齐（规范键序 `["type","ttl","scope"]`），不触发 `5m` 级联降级。
  - **Bun SEA 遥测 `node_version` 对齐**：将 `src/lib/identity/slot-machine-profile.mjs` 默认 `node_version` 与 `crag-runtime` Bun 遥测路径统一对齐至 `v26.12.1`，与 `/v1/messages` 出站 `X-Stainless-Runtime-Version: v26.12.1` 完全一致。
  - **载荷续发钉选（零密钥轮换）**：`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选已发布至 GitHub Releases 与 CF R2（`https://dl.vm2api.org`）双渠道一致的 `payload-2026.12.10-crag-6.0.13`。
- **修复 Gemini 维护包授权模块自包含路径与历史 `v2.0.x` 安装兼容**（#3793、#3796）：
  - 将 `artifact-grant` SSOT 迁至 `src/lib/gemini/artifact-grant.mjs` 并保留 `src/lib/admin/artifact-grant.mjs` 纯重导出，`scripts/fetch-artifact-grant.mjs` 改为引用 `src/lib/gemini/artifact-grant.mjs`，避免仅同步 `scripts/` + `src/lib/gemini/` 的宿主机维护包报 `ERR_MODULE_NOT_FOUND`；同步更新前端 `gemini_maintenance_fetch_failed` 提示文案与单测落盘防 `E2BIG`（#3793）。
  - `deploy/install.sh` 新增 `fetch_gemini_artifact_grant_module()`，按目标版本拉回的 `scripts/fetch-artifact-grant.mjs` 实际 import 自动选择 `src/lib/gemini/artifact-grant.mjs` 或 `src/lib/admin/artifact-grant.mjs`，保持对历史 `v2.0.0..v2.0.141` 及 `v1.5.146..v1.5.160` tag 的后向兼容（#3796）。
- **验证**：`#3793` / `#3796` / `#3797` GitHub Actions `changes` / `backend` / `rust` / `web` / `ci` 全绿；本地 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`、`npm run test:ci`（13/13 PG18）、`kernel-catalog`（55/55）、`verifyCragV2Tree ok=true` 全通过；全栈原始抓包审计（`kin-gateway` + 签名 `CRAG 6.0.13` + 真实 `claude 2.1.337`）在 `ph24` 与 `claudeify` 双配置下 20/20 全通过；`ph24` 7/7 槽位与 `claudeify` 金丝雀 `cf-2436b77ab2b7` 已在线验证 `4.x`（`claude-haiku-4-5-20251001`）与 `5.x`（`claude-sonnet-5-5`）HTTP 200 并稳定运行于 `6.0.13-native-v4`。

## 2.0.141 — 2026-12-10 · 修复 SHM `RequestHead` 超长导致通道断链与 Claude 4.x `messages[1]` 400、钉选 CRAG 6.0.12（#3788、#3792）

- **修复长首条用户消息触发 `SHM actor channel unavailable` 断链**（#3788，配套闭源内核 `dofastted/crag#82` / `CRAG 6.0.11`）：
  - 改前：`scheduler/crates/gateway-platform/src/cc_native.rs` 将整条未截断首条用户文本（可达 ~176 KiB）透传至 `transport_envelope.first_user_prefix`，导致 `crag-v2` 序列化单帧 `DataKind::RequestHead` 超出 `MAX_DATA_PAYLOAD_BYTES`（131072 B），触发 `DataTxWriterActor` 在协议错误上退出、整槽位 SHM 通道永久不可用。
  - 改后：`cc_native.rs` 新增 `truncate_utf16_prefix(prefix, 32)`，与 `cc_version` 指纹采样下标（4/7/20）一致，将 `first_user_prefix` 截断至 32 个 UTF-16 码元并补充 `transport_envelope_caps_huge_first_user_prefix_to_32_utf16_units` 单测；配套内核侧亦同步做 32 UTF-16 截断、发送前帧长预检与 `DataTxWriterActor` 单流错误隔离。
- **钉选 CRAG 6.0.12 续发载荷（零密钥轮换）**（#3792，配套闭源内核 `dofastted/crag#83` / `payload-2026.12.10-crag-6.0.12`）：
  - 改前：`CRAG 6.0.11` 在 `native-adapter/02b-native-override.mjs` 对 Claude 4.x 模型（如 `claude-haiku-4-5-20251001`）仍注入 `messages[1]`（`role: "system"` + `output_config`），而 Beta 合成已剥离 `per-turn-control-2026-07-01`，导致上游返回 `HTTP 400: messages.1.output_config: Extra inputs are not permitted`。
  - 改后：`CRAG 6.0.12` 增加 `allowPerTurnControl` 门控仅在非 4.x 且支持 `per-turn-control` 的模型上注入 `messages[1]`；`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选已发布至 GitHub Releases 与 CF R2（`https://dl.vm2api.org`）的 `payload-2026.12.10-crag-6.0.12`（零密钥轮换）。
- **验证**：`#3788` GitHub Actions `changes` / `rust` / `backend` / `ci` 全绿，`#3792` GitHub Actions `changes` / `backend` / `ci` 全绿；本地 `cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked` 与 `verifyCragV2Tree ok=true` 全通过；`ph24`（7/7 槽位）与 `claudeify`（64/64 槽位）均已在线灰度验证 `claude-haiku-4-5-20251001`（4.x）与 `claude-sonnet-5-5`（5.x + 180 KiB `first_user_prefix`）实时推理返回 HTTP 200 且全槽稳定运行于 `6.0.12-native-v4`。


## 2.0.140 — 2026-12-10 · agy 1.5.20 出站 WAF 与签名净化（C2–C6，#3787）

- **Gemini 下行 `thoughtSignature` 净化与 `generationConfig` `snake_case` 规整**（#3787，配套闭源内核 `dofastted/antigravity-cli-proxy#56` / `payload-2026.12.10-gemini-0.6.23` CF R2 `https://dl.vm2api.org`）：
  - **C2 消除伪造 `bW9j...` 签名**：移除 `GeminiStreamEncoder` 与 `GeminiResponseRenderer` 中 `mock_gemini_thought_signature()` 合成逻辑，透传真实上游 `thoughtSignature`、缺失时省略并剥离伪造 `bW9j...`（`base64("mock:...")`）。
  - **C3 `generationConfig` 单一规范化**：在 Rust（`gateway-proto` / `gemini_native` / `api_direct`）与 Node `prompt-normalizer.mjs` 新增 SSOT `snake_case -> camelCase` 规整，消除 `max_output_tokens`/`top_p`/`thinking_config` 等双键并存。
  - **C4–C6 入站 WAF 与标签隔离加固**：解包并剥离成对及未配对（含反引号内联与工具描述）`<system-reminder>` 标签，补全无头 `/v1/responses` 与 `waf-agent-copy` 竞品品牌清洗（`CLAUDE.md`、`Anthropic`、`Claude Code`、`Codex`、`OpenAI`、`oh-my-pi`、`OpenClaw`、`mcp__openclaw__` 工具名双向映射）；禁止无 `system` 的纯 user 请求被套进 `<attached_system_prompt>` 或泄漏嵌套 `<USER_REQUEST>`；对非 `agycli` `omp` 提示词中的 `<skills>` 标签做 `<caller_skills>` 去冲突转义。
- **验证**：`#3787` GitHub Actions `changes` / `backend` / `rust` / `ci` 全绿；本地 `cargo +1.86.0 fmt/clippy/test --workspace --locked`、Biome、Node 26/26 parity 及 C2–C6 5 项手破均 RED→GREEN；联合 `craggemini 0.6.23` + 真实官方 `agy 1.5.20` 实跑 `cli-replay` 全 5 套回归（Go 14/14、审计引擎 16/16、官方基线 12/12 + 7/7 负例、真实 MITM E2E 21/21 出站 + 29/29 CCPA + 2/2 真实 `thought`/`functionCall`/温态 Turn-2、5 轮 53 条全语料 + 26/26 Node parity）全部 0 失败。


## 2.0.139 — 2026-12-10 · 池权限缓存随 `vm_pools` 变更失效、官方 CC 校验器跟随已加载的 spec（#3772、#3781 接管 #3771、#3780 接管 #3776）

- **`vm_pools` / `vm_pool_members` 变更后丢弃池权限缓存**（#3772，外部作者 Niutopia；作者原头合入，我未改动）：
  - 改前：`key-scope` 把账号池缓存在池权限缓存里（键 `vmpool:<id>`），`onDbTablesMutated` 只对 `api_key_pool_bindings`、`scheduler_pools`、`scheduler_pool_members` 清它；面板自己的写入另有钩子，但 `VmPoolsRepo` 在面板之外的写入（删槽时的 `removeVm`、`pruneUnknown`）只改 `vm_pools` / `vm_pool_members`，旧成员留在缓存里直到 TTL 到期，期间已禁用的池或已移除的成员仍可能被路由到。
  - 改后：这两张表一变也丢弃池权限缓存。行为变化只有“这两张表一变就多清一次池权限缓存”（多一次重新加载，没有其它副作用）。
- **官方 Claude Code 校验器改读已加载的 spec**（#3781，接管外部作者 Niutopia 的 #3771；作者提交保留，`Co-authored-by` 已带；我只加一个折行提交）：
  - 改前：`official-cc-verifier.mjs` 静态导入 `src/config/claude-code-spec.json`，绕过 `KIN_CLAUDE_CODE_SPEC_PATH`；设了该变量时校验器与协议层读到不同的 spec，`src/config` 是宿主挂载且缺这个文件时模块加载抛 `ERR_MODULE_NOT_FOUND`、控制面起不来。
  - 改后：改为使用 `claude-code-spec.mjs` 导出的 `CLAUDE_CODE_SPEC`，与协议层读同一份。
- **测试**：#3780（接管 #3776）修复 `settings-ops-audit` 的 `P2-14` 在 `origin/dev` 上持续红（5/6）：`server.mjs` 已是 `import { ensureRedaction, stopRedaction }`，旧正则只认单名导入；作者放宽正则，我只把该断言折行以通过 `biome format`。#3772、#3771 的新用例都按项目约定并入现有测试文件（`cache-layer`、`strict-official-cc-verifier`），没有新增测试文件。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.138 发版准备合并 #3783，含 #3782）合入这三个 PR（无冲突，5 个文件 +74/-4）：`npm run test:ci` 295/295；`cache-layer` 19/19（基线 18/18）、`strict-official-cc-verifier` 174/174（基线 173/173）、`settings-ops-audit` 6/6（基线 5/6）、`official-cc-bootstrap` 33/33；`impact-tests` 选出的 31 个关联测试文件逐个与基线对照：28 个完全相同（其中 13 个基线上就失败，仍引用已删除的 SQLite `createDatabase` 或 “database not opened”），3 个不同的正是新增或修复的用例。
  - 手破 6 项全部被拦下（在 v2.0.137 之后的验证树上做；之后 dev 只多了 #3782，未触及这 5 个文件，门禁在新基线上重跑）：#3772 的 3 项（换回 dev 版 `cache/index.mjs`、去掉 `vm_pool_members`、去掉 `vm_pools`）、#3771 的 1 项（换回静态 JSON 导入）、#3776 的 2 项（`server.mjs` 导入里去掉 `ensureRedaction`、导入路径改错）。
  - 未验证：真实控制面上“删槽后池成员立即不再被路由”的端到端过程；“`src/config` 为宿主挂载且缺 `claude-code-spec.json`”的真实部署形状（用例只覆盖“跟随覆盖路径”这一半）；多实例（蓝绿）下的跨实例失效；Node 22 容器复跑；`ph24`。

## 2.0.138 — 2026-12-10 · CRAG 6.0.10 + Claude Code 2.1.337 全流量交互式 CLI 流式出站对齐、409 漂移自动故障转移与 Worker OAuth 载荷钉选（#3782）

- **CRAG 6.0.10 + Claude Code 2.1.337 全流量交互式 CLI 流式出站对齐**（#3782，配套闭源内核 `dofastted/crag#81` / `payload-2026.12.10-crag-6.0.10`）：
  - **Rust 网关出站契约对齐**：所有入站流量经 CRAGSHM6 统一重建为官方 `claude 2.1.337` 交互式 `cli` 流式结构（零透传）：生成唯一 `x-client-request-id`、保持工具续轮 `x-claude-code-prompt-id` 稳定、修正 `x-claude-code-prev-tool-durations` 分号分隔、去除 3 个已废除死头并修正双分类头白名单、非内置工具双向映射为 3 段式 `mcp__ext__*` 且 `sandy-plover` 补 `"mcp": true`、UDS 透传 `cache_ttl`、清理 `diagnostics.previous_message_id` 跨号污染、并在 `quota_headers.rs` 新增 `409 principal_identity_drift` 分类触发跨槽故障转移（`retryable: true, retry_same_account: false, auth_dead: false`）。
  - **Worker OAuth 与 Fable 探测对齐**：`worker/` OAuth Token 刷新对齐 `axios/1.15.2` 与 HTTP/1.1 ALPN，移除 Fable 权益探测的 `max_tokens: 1` 畸形请求改用 128000 基线。
  - **载荷续发钉选（零密钥轮换）**：`deploy/payload.json` 与 `src/lib/admin/kernel-catalog.mjs` 钉选已发布的 `payload-2026.12.10-crag-6.0.10`（GitHub Releases + CF R2 `https://dl.vm2api.org` 双渠道一致）与 `payload-2026.12.10-worker-cc337`（仅替换 `bin/kin-worker`，其余 11 资产逐字节继承自 `payload-2026.12.10-worker-egress-rst`）。
- **验证**：`#3782` GitHub Actions `changes` / `go` / `backend` / `rust` / `ci` 全绿；本地 `npm run test:ci`（13/13 PG18）、5 组定向单测（178/178）、`cargo +1.86.0 fmt/clippy/test --workspace --locked`、`payload.json` 24/24 SHA256 与远端 `SHA256SUMS` 逐项匹配、`verifyCragV2Tree ok=true`、`cli-replay --strict-v337` 13/13 维度 + 46/46 套件（含 9/9 BBH 手破拦截与 Bookworm 签名 `6.0.10-native-v4` 空 profile 烟测）全通过。


## 2.0.137 — 2026-12-10 · 出口代理共享 IP SNI/Host 消歧与日志落盘、agy 1.5.20 出站结构与宿主身份对齐（#3777）

- **Go / Rust 出口代理共享 IP 歧义不再触发 TCP RST，并补齐滚动日志落盘**（#3777）：
  - 改前：开启 `domain_forward` 后，多个域名解析到同一共享 Anycast/CDN IP（如 Google GFE `172.217.112.4` 同时承载 `daily-cloudcode-pa.googleapis.com`、`play.googleapis.com`、`aicode.googleapis.com`、`www.googleapis.com`）时，Go `worker/internal/egress` 与 Rust `scheduler/crates/proxy-core` 的 `domainTable` 直接 fail-closed 报错 `ambiguous_domain` 并向客户端发 TCP RST；同时 `scripts/gemini-host.py` 与 `src/lib/vm/egress.mjs` 将 `kin-egress`/`kin-proxy` 输出丢弃到 `/dev/null`，故障不可观测。
  - 改后：唯一 IP 保持零开销快路径；共享 IP 歧义（`len(names) > 1`）时在不消费原始流字节的前提下有界 peek（上限 16 KiB+5，超时 200 ms）提取 TLS ClientHello SNI 或明文 HTTP/1.x `Host`，校验主机名合法且命中该 exit 观测到的 DNS 候选集后转发目标域名，无 SNI/未命中/超时则回退直拨字面量 IP 并完整回放已 peek 字节；保留 OAuth `KIN-BLOCK\n`、self-destined 与 loopback 安全边界，不改动同 IP / 跨账号 / 跨 VM 代理共享语义。Go `kin-egress` 与 Rust `kin-proxy` 均支持 `log_file` / `log_max_bytes` / `log_max_backups`（默认 10 MiB × 2，`0600`，拒符号链接），`scripts/gemini-host.py` 与 `src/lib/vm/egress.mjs` 幂等落盘 `<env_dir>/egress-logs/egress.log` 与 `<runDir>/egress.log`（兼容存量槽位升级）。
- **Antigravity CLI 1.5.20（`cl=1031873201`）出站请求/响应结构与宿主身份对齐**（#3777，配套 `dofastted/antigravity-cli-proxy#55` / `craggemini 0.6.22`）：
  - 打通路由配置 `gemini.official_passthrough` 到 Rust `GeminiCrag`（`unified.rs`）与 `GeminiWafConfig`（`gemini_waf.rs`）；修正 `apply_agy_cli_strip()` 先分类后剥离顺序并补齐官方 1.5.20 标签剥离（含 `<work_efficiently>`、`<cli_overrides>`）；将 `MAX_CRAG_GEMINI_WIRE_TOOL_NAME_LEN` 收紧至 46 B；停止出站注入 `_client_toolSummary`（保留被动恢复兼容）；替换硬编码 `responseId: "msg_gemini"` 为唯一不透明 base64url 回退。
  - 统一 `scripts/gemini-host.py` 内外 `machine-id` 与 `jetski_state.pbtxt` `installation_uuid`（保留 CRAGM1 许可绑定），修正 Linux 身份派生不回退 Windows（`unified-identity.mjs`），移除多余 `SSH_CONNECTION`，`scripts/gemini_host_account.py` 探针切为 `--http1.1` + `Go-http-client/1.1`。
- **续期 Payload 重钉**（#3777）：
  - `deploy/payload.json` 的 `release` 更新为续期 prerelease `payload-2026.12.10-worker-egress-rst`，重钉静态 `linux/amd64` `bin/kin-egress`（Go 1.25.1，`6,291,640` B，`sha256:c9198d38766ee2af21e6c98e7728607c0f5641b4f12e6c9b2cfc83f5f2941adf`），其余 11 项资产逐字节继承自 `payload-2026.12.09-worker-hardening`；`crag_release`、`crag_debian13_release`、`crag_authorization`、`geminiPublicKeyPin` 零改动、零密钥轮换。配套签名内核载荷 `payload-2026.12.10-gemini-0.6.22` 已发布至 `https://dl.vm2api.org`（零密钥轮换）。
- **验证**：
  - PR #3777 GitHub Actions `ci` 全绿：`go`（全量 `go test -race ./...`）、`backend`（PG18 + Redis 8 `test:ci`、全量 `fetch-payload.mjs --check`、`oauth-binary`、`egress`、`unified-identity`、`gemini-host-license-align`）、`rust`（`fmt` / `clippy -D warnings` / `test --workspace --locked` / release 构建）全通过。
  - 联合实机 MITM E2E（`verify-agy1520-mitm-e2e.sh`，组合本版 `kin-gateway` + `craggemini 0.6.22` + 官方 `agy 1.5.20`）：EXIT 0 / 0 失败（出站 10/10、CCPA 线缆 18/18、下游响应 10/10）。
  - Go / Rust 共享 IP 消歧、`gemini-host.py` 日志落盘及 `apply_agy_cli_strip` / `official_passthrough` 均完成红转绿手破验证；`kin-egress` 两次独立构建 SHA-256 一致。
  - 未验证：线上 `ph24` 生产部署与 ARM64 实机烟测（待 `release.yml` 镜像构建完成后按需升级）。


## 2.0.136 — 2026-12-10 · 代理页 Anthropic 列按探测周期自动刷新（#3767，接管 #3763）

- **Anthropic 列自动刷新**（#3767，接管外部作者 Niutopia 的 #3763；作者提交保留，`Co-authored-by` 已带；生产代码是作者原样，我只改测试）：
  - 改前：Anthropic 可达性的答案只存在内存里、只能手动按钮刷新，所以每次重启后代理页整列显示“—”。
  - 改后：代理池调度器每个 tick 先跑健康探测，再对每个**启用、未被 IPv6 策略拦截、且答案缺失或超过 30 分钟**的代理行逐个做一次 Anthropic 可达性检查（行间错峰 400 ms，同一时刻只跑一轮，不与健康探测重叠）。这一轮只是到 `api.anthropic.com:443` 的一次 TLS 握手，不发请求内容；答案只存内存，不碰 `status`、`consecutive_failures`、`last_error`、`latency_ms`，也不触发槽位级联禁用，所以不会因为 Anthropic 一时不可达把代理判死。手动按钮走同一个函数。
  - **影响提示（行为变化）**：每个启用的代理出口，每 ≥30 分钟会多一次到 Anthropic 的 TLS 握手（此前只有人点按钮才发）。一轮扫描是串行的，每个代理最坏等 `probe_timeout_ms`（默认 8 秒）加 400 ms 错峰，代理很多时一轮会拖长；`stopScheduler()` 之后进行中的一轮会跑完（没有取消标志）。
- **测试**（我）：作者新增的 `test/unit/proxy-anthropic-auto.test.mjs` 违反“不新增测试文件”，而同模块的几个现成测试文件（`proxy-boot-grace`、`proxy-cli-enabled`、`proxy-pool-bind`、`proxy-pool-import`、`panel-api-proxy`）仍用 SQLite `:memory:` 构造 `ProxyPool`，在 dev 上就整体失败，所以把两条用例并入在 dev 上全绿、已接 PG 夹具的 `proxy-probe-egress-async.test.mjs`，并新增 4 条：IPv6 策略拦截的行与扫描途中被删的行被跳过、行被编辑后旧答案作废、某行检查抛异常时后面照常检查、调度器先健康后 Anthropic 且健康失败时仍会扫。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.135 发版提交之后）合入 #3767：`proxy-probe-egress-async` 14/14（dev 基线 8/8）；26 个引用 `proxy-pool.mjs` 的测试文件与 dev 基线逐个一致（只有该文件因新增用例不同）；`npm run test:ci` 核心集 295/295。
  - 手破 13 项，11 项被拦下，存活 2 项：行间 400 ms 错峰（只影响节奏）与 30 分钟阈值的数值（测试引用的是同一个导出常量，是调参不是逻辑）；另有 2 项（单行抛异常、年龄边界）起初存活，补用例后被拦下。
  - 未验证：真实代理上的握手与耗时、代理很多时一轮扫描的时长、对出口 IP 访问模式的影响、Node 22 容器复跑、`ph24`。


## 2.0.135 — 2026-12-10 · id 以 `-` 开头的槽可以删除、代理表行与表头对齐（#3761、#3762）

- **id 以 `-` / `_` 开头的槽现在可以删除**（#3761，作者 Niutopia）：
  - 改前：面板把名称 `张三-1` 清洗成槽 id `-1`；`isValidVmId` 允许前导 `-` / `_`，而 CRAG 许可目录规则 `^[A-Za-z0-9][A-Za-z0-9_.-]*$` 不允许，所以这类槽删除时 `readCragSubscriptionReleaseCandidate` 抛 `license_unconfigured`，槽删不掉，错误还被吞成笼统的 `vm_teardown_unconfirmed`。
  - 改后：前端 `vmIdOf` 去掉清洗结果开头的非字母数字字符，只剩数字或空时返回空串，交给后端自动编号；释放候选对不可能拥有许可目录的 id 直接返回 null（没有许可就没有可释放的），`cragLicenseDirectory` 对这类 id 仍抛错；拆槽失败时保留短错误码写进日志与返回信息（正则限定为 `[a-z0-9_]` 最多 64 位）。
  - **影响提示**：新建槽时，名称清洗后以 `-` 开头的（如 `张三-1`）现在得到自动编号的 id，不再是 `-1`；已经存在的 `-xxx` 槽不会被改名，只是现在可以删除。
- **代理表行与表头对齐**（#3762，作者 Niutopia）：表头和每行是各自独立的网格，最后的操作列写成 `auto` 时表头那格 0 宽、行里约 56px，行内容比表头往左错开；改为定宽 `56px`（行里“测通”与菜单两个 28px 按钮，无间隙），并加一条断言两种布局的列定义都不含 `auto` 的守卫用例。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.134 发版提交）按序合入两个 PR，无冲突：`crag-subscription-license` 40/40（dev 基线 39/39）、124 个引用被改文件的后端测试与 dev 基线逐个一致；web `tsc -b`、`prettier --check` 通过，`vitest run src/lib src/features/proxies` 37 个文件 451/451。
  - 手破 9 项全部被拦下（#3761 的 7 项：前端开头剥离、全数字 / 空串回退、释放候选提前返回、许可目录规则放宽、提前返回过宽、目录函数不抛错；#3762 的 2 项：两种布局各改回 `auto`）。
  - 未验证：真实集群上 `-1` 槽的完整删除流程；#3761 里错误码写入日志与返回信息没有用例（只读了代码）；#3762 没有在浏览器里渲染（含窄屏断点）；Node 22 容器复跑；`ph24`。


## 2.0.134 — 2026-12-10 · 通知监控新增三类到期提醒：账号订阅、托管 API Key、CRAG 授权（#3758，接管 #3658）

- **到期提醒**（#3758，接管外部作者 tianbocheng 的 #3658；作者提交保留，`Co-authored-by` 已带）：
  - 改前：通知监控只管运行态信号，订阅、API Key、CRAG 授权快到期时没有任何提醒，过期了才发现。
  - 改后：给现有通知监控（`notify.mjs` + 噪声引擎，沿用所有已配置渠道，无新依赖、无迁移）加三类提醒：账号订阅（Codex / Claude 槽与 Gemini 环境的 `subscription_expires_at`）、托管 API Key（`expires_at`，只带名称与前缀，不带密钥原文）、CRAG 授权（只读 `getCragLicense(..., { initialize: false })`，按授权或主机合并）。预警天数默认 7 / 7 / 14（可设 1–365），严重度 P2 → 剩 ≤3 天 P1 → CRAG 已到期 P0，续期后发恢复通知，预警窗口内每 24 小时重发一次，已到期的不重复。面板“通知”设置页新增三个开关与三个提前天数输入。
  - **影响提示（行为变化）**：三个事件**默认开启**。通知总开关默认是关的，所以只影响已经启用通知的实例；这些实例升级后第一次检查，窗口内的项（含 CRAG 已到期的）会合成一张卡发到所有已配置渠道，之后每天一次。不想要的话在面板里关掉对应事件。已过期超过 1 天且此前没提醒过的 Key / 订阅在首次检查时不补发，避免把早已失效的项一次性刷屏。
- **相对作者原版的修正**（我）：纯日期（`YYYY-MM-DD`）按通知时区当天结束，不按 UTC（默认 Asia/Shanghai 下作者版会把 `2026-12-20` 显示成 `2026-12-21`），不存在的日期（`2026-02-30`）判无效；每日提醒真正生效（作者的信号没带 `repeat_on_cooldown`，每个严重度只发一次）；CRAG 主机订阅按主机合并（原先到期会变成每槽一条提醒加一条恢复）；CRAG 授权读完整槽位记录并把扫描结果复用 5 分钟（无登记的槽位会走全表扫描，70 槽约阻塞 120 ms，而监控每 60 秒跑一次）；关掉的事件不再读 Key 列表和扫描授权；作者新增的测试文件并入 `notify.test.mjs`。
- **已知限制（未改，留待裁决）**：
  - 读 Key 列表或扫描 CRAG 授权失败时当作空列表，数据库短暂抖动会让信号消失，噪声引擎随即发一轮“已恢复”，下个检查又重新播报；在面板里关掉某个事件、或回退本功能，也会让仍在 firing 的指纹各发一次“已恢复”。
  - 托管 API Key 名单包含租户名下的 Key，管理员渠道会收到它们的名称（通知接口与渠道均为管理员侧）。
  - 暂停或 `schedule_off` 的槽位到期仍会提醒（作者的 `vm.enabled === false` 过滤对真实 VM 无效，摘要没有该字段）。
  - Gemini 订阅到期读取 `geminiSlotPrefs.get()`，它不是严格只读：会顺手清理旧版遗留的已过期临时停用标记（调度器热路径上同样会做），不是本功能新增的写入类型。
  - 通知卡片页脚的“冷却期 5m”来自全局 `cooldown_sec`，与到期提醒的 24 小时不一致，属既有模板文案。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.133 发版提交）合入 #3758：`notify` 67/67（dev 基线 56/56）、`notify-delivery-state` 7/7、`notify-platform-snapshot` 3/3、`vm-offline-notify` 8/8、`panel-route-coverage` 4/4；`npm run test:ci` 核心集 295/295；web `tsc -b`、`prettier --check` 通过，`vitest run src/features/settings` 109/109。`settings-ops-audit` 的 `P2-14` 在 dev 基线上同样失败，与本 PR 无关。
  - 手破 53 项全部被拦下（覆盖事件开关的判定与采集、阈值夹取、日期边界与时区、去重、严重度升级、每日重复、过期守卫、恢复通知、Key 不泄露、CRAG 共享授权去重）。用真实 `ApiKeyStore`（PG18）端到端核对：条目只含 `id / name / key_prefix / expires_at`，4 个明文密钥去掉前 10 位后的部分不出现在快照或消息文本里。
  - 未验证：`src/server.mjs` 的接线（新增的 `apiKeyStore / geminiSlotPrefs / cragLicensesFn` 实参）没有单元测试，只做了 `node --check` 与读代码；没有带真实签名 CRAG 授权的槽位；没有真实渠道投递；Node 22 容器复跑；`ph24`。


## 2.0.133 — 2026-12-09 · 槽位盘点按审查意见重写：真只读、与服务端同一套数据库配置、逐表隔离（#3711、#3754）

- **槽位盘点重写**（#3711，作者 panjinhe，直接合入作者提交）：这是 v2.0.129 里 #3728（接管 #3711 的第一版）的后续。
  - **更正 v2.0.129 的说明**：当时写“只报告不修改”，但第一版读 Gemini 清单走的是 `GET /api/panel/gemini`，缓存未命中时它会触发席位对账（`reconcileEnvironmentSeats`），并非严格只读；这是我没有核实就写进说明的（Codex 评审的 P1 是对的）。本版改读 Gemini 宿主自己的 `list` 操作，不再经面板接口。
  - 数据库配置与服务端一致（`resolveDbDriver` / `resolvePgConfig`），不再回落到 SQLite；整个读取在一个 `BEGIN READ ONLY` 事务里（语句超时 30 秒、锁超时 2 秒、结束 `ROLLBACK`），每张表各用一个 SAVEPOINT：一张表读失败只让它自己记为 `null`，依赖它的检查在 `coverage` 里标成 skipped，不会把“读不到”当成“没有”；Gemini 清单读不到时记为“未知”而不是零。
  - Docker 只发 `GET /containers/json?all=1` 与 `GET /images/json`；槽类型、凭据、运行时、死因改用共享函数；`api_endpoint` 等非槽节点不再被误报为孤儿；过期的 sticky 行在 SQL 里按毫秒时间戳过滤（`BIGINT` 在 pg 里是字符串，原先的过期判断永远不成立，会把所有过期行报成 D1）；G1 不再把建新槽要用的系统基础镜像报成无引用。
  - `GET /api/panel/lifecycle/reconcile?run=1` 在子进程里后台运行、立刻返回 202、同一时刻只跑一份，不再通过公网地址回调自己；结果落盘 `<data>/slot-inventory/last.json`（蓝绿两边与重启后读到同一份）。仅 admin 可访问。
  - **影响提示**：`?run=1` 是一个带副作用的 GET（拉起一个只读子进程），没有 CSRF 保护，最坏后果是被诱导多跑一次只读盘点；控制面唯一的写入是上面那个报告文件。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.132 的发版提交）合入 #3711：`slot-inventory.test.mjs` 23/23（含“每条盘点查询都在真实 PG18 schema 上跑通”）、`sticky-router.test.mjs` 54/54（dev 基线 4/54）；`npm run test:ci` 核心集 295/295；除该测试文件外没有其它测试或前端代码引用盘点模块。
  - 手破 16 项，15 项被拦下，存活 1 项：子进程 5 分钟超时是否设置没有用例（假 `exec` 不检查选项），不是安全门，未补。
  - 未验证：真实多节点集群套接字、真实 Gemini 宿主 `list`（用例里是假宿主；“宿主 `list` 无副作用”只读了面板侧调用方式，没读 Python 宿主实现）、`ph24`、Node 22 容器复跑。
- **测试修复**（#3754，我）：`test/unit/sticky-router.test.mjs` 是 SQLite 移除之前写的，`StickyRouter` / `ProxyPool` 现在必须拿到已打开的 PG 库，dev 上 54 例里 50 例因缺库失败（4/54）；每个用例改为通过共享夹具 `test/lib/pg-test-db.mjs` 打开独立 schema，用例本身未改，基线 4/54 → 54/54。无生产代码改动。该文件不在 `test:ci` 核心集里，所以此前一直红着没被发现。


## 2.0.132 — 2026-12-09 · 控制面性能：重启后复用 CRAG 包成员摘要、面板按环境增量重投影、owner 快照（#3740、#3750）

- **持久化 CRAG 包成员摘要缓存**（#3740，接管外部作者 panjinhe 的 #3734；作者实现原样保留，我只补测试）：
  - 改前：每次蓝绿切换后新控制器的成员摘要缓存是空的，`verifyCragV2Tree` 要在主线程同步重新哈希每个槽自己的那份 CRAG v2 包；约 70 个本机槽、每份含约 430 MB 的官方 Claude 二进制，就是几十 GB 的 SHA-256，面板在这几分钟内每次请求要 10–30 秒、PG 连接池报超时（作者实测）。
  - 改后：按 stat 为键的摘要表持久化到 `$KIN_DATA_DIR/cache/crag-member-digests.json`（防抖、原子写、权限 0600；`KIN_CRAG_DIGEST_CACHE_FILE` 可改路径，设为 `off` 关闭；没有 `KIN_DATA_DIR` 不持久化）；持久化项只有在 `dev:ino:size:mtimeMs:ctimeMs` 都与现状一致时才复用，规则与已有的内存缓存相同；成员哈希改成 4 MB 分块读取；写缓存时丢弃已不存在的成员。
  - **影响提示**：这是完整性校验里的信任缓存。控制器重启后会复用磁盘上的摘要而不是重新哈希；任何对成员文件的修改都会推进 `ctime`，所以不会误信被改过的文件。缓存文件可直接删除，无迁移。
- **控制面热路径降本**（#3750，接管外部作者 panjinhe 的 #3741；作者实现原样保留，我只补测试）：
  - `validTimezone` 按输入缓存结果（最多 512 条）；`GeminiOwnersRepo.getOwner` 改读一份最长 1 秒的 owner 快照，本进程的同步 / 异步写入立即作废；Gemini 面板清单缓存重投影时，行没变的环境沿用上次构建的视图，只重建变了的，代理 URL 摘要按 URL 缓存。作者在生产控制面上自述主线程 CPU 约 69% → 56–58%（我没有复现）。
  - **影响提示**：无功能变化。已知取舍：其它控制面进程（蓝绿双活）写入 owner 后，本进程最长 1 秒内仍读到旧 owner；owner 用于租户归属判断，这 1 秒是真实存在的窗口。
- **测试补充**（我）：#3740 补 5 个只违反各自那一条规则的用例（仅 `ctime` 变化、摘要格式非法、`size` 非整数、缓存版本不同、缓存文件权限）；#3750 补 2 条用例（按环境增量重投影与 `?refresh=1` 全量重算逐字段一致、异步写入进行中读取的快照在提交后必须作废）。均并入已有 / 作者自带的测试文件，无新增测试文件。
- **验证**：
  - 验证树为 `origin/dev`（v2.0.131 的发版提交）分别合入各 PR：#3740 的 `crag-member-digest-cache` 10/10，21 个引用 `wrap-cli-runtime` 的测试文件与 dev 基线逐个一致；#3750 的 37 个关联测试文件与 dev 基线逐个一致（只有新增 / 增补的用例差异），`gemini-routes-import-proxy` 19/19；两棵树 `npm run test:ci` 核心集 295/295。
  - 手破：#3740 12 项变异补测前只拦下 2 项，补测后 D1、D6、D8、D10、D12 也被拦下，剩 5 项存活（`mtime` / `size` / `ino` / `dev` 在 `ctime` 之外无法确定性构造反例，内存项优先的守卫不可达）；#3750 20 项变异 16 项被拦下，4 项存活（全局遥测段与 `rawView` 相等条件是冗余防线，两项摘要缓存变异等价）。
  - 未验证：真实 70 槽 × 430 MB 规模下的耗时、缓存文件在网络文件系统上的 `ino` / `ctime` 稳定性、生产 CPU 下降、其它控制面进程写 owner 后 1 秒窗口内的真实双进程行为、Node 22 容器复跑、`ph24`。


## 2.0.131 — 2026-12-09 · 集群节点记录创建者并按创建者筛选 VPS（#3747，接管 #3557）

- **集群节点记录创建者**（#3747，接管外部作者 xidongyuandong 的 #3557）：
  - 改前：集群“机器”页看不出每个节点是谁添加的，多个账号共用一个集群时无法按账号筛选 VPS。
  - 改后：`cluster_nodes` 新增 `created_by_user_id`、`created_by_source`、`created_by_name` 三个**可空**列；新增节点时由**已认证的请求身份**（面板会话或主密钥）写入创建者，请求体里的 `created_by` 一律忽略；`GET /api/panel/cluster/nodes?include_created_by=1` 仅管理员可带出创建者，非管理员与普通读取不带；面板“机器”页可按创建者账号筛选（本机不进筛选、主密钥单独成桶、同名账号用 `user_id` 区分）。
  - **影响提示**：旧节点没有创建者，显示为空；PG 多 3 个可空列（迁移 `030_cluster_node_creator.sql`，纯增量，无 `CHECK`，蓝绿守卫放行）。
- **相对作者原版的修正**（#3747，我）：迁移编号从 `029` 改为 `030`（`029_scheduler_pool_idle_first_window.sql` 已随 #3708 在 dev 上，重复前缀会让 `applyPgMigrations` 在启动时抛错）；去掉 `created_by_source` 上的 `CHECK`（蓝绿迁移守卫判为非增量）；作者测试夹具里用 SQLite 执行 PG 迁移的 3 处改为夹具自带列声明；两个新增测试文件并入既有的 `cluster.test.mjs` 与 `model.test.ts`。
- **提示**：开放的 #3735 也新增了 `030_*` 迁移，它合入前需要改成 `031`。
- **验证**：
  - 验证树为 `origin/dev` `f51eb8f7518764b1fa0d5019ab29c8ffcad24c28`（v2.0.130 发版提交）加 #3747：`cluster` 24/24、`cluster-edit-routes` 9/9、`bg-migration-guard` 40/40、`npm run test:ci` 核心集 295/295；web `tsc -b`、`prettier --check` 通过，`vitest` 集群目录 38 个用例通过；`listPgMigrationFiles` 30 个文件无重复前缀。#3747 自己的 CI（`ci`、`backend`、`web`、`pg-redis-integration`）全绿。
  - 手破 22 项，20 项被拦下；存活的 2 项是同一道防线的两层（`parseNodeInput` 白名单与 `add()` 只用认证身份），单独去掉任一层观察不到，两层同时去掉则“请求体伪造创建者不得入库”的用例变红。
  - 未验证：真实多节点集群的端到端、浏览器里的筛选展示、Node 22 容器复跑、`ph24`。


## 2.0.130 — 2026-12-09 · Gemini 429 先冷却并切号、虚拟 Gemini 池继承全局池 / 粘性设置、Gemini 节点自动权重档位（#3742，含 #3729）

- **Gemini / Google 上游错误分类与切号**（#3729，作者 dofastted，经 #3742 合入）：
  - 改前：Rust `gateway-upstream` 复用 Anthropic 的分类器，Google 的 400 / 404 / 409 被包装成错误类型、内嵌的 `retryDelay` 不被识别、SSE 首帧前错误无法准确分类与冷却；单个账号命中 Google 429 就立即触发 10 分钟会话止损并**禁止切号**（`#3101` / `#3111`），`keep_session_home` 也会阻断 Gemini 切号。
  - 改后：新增 Gemini 专用分类器（`classify_gemini_upstream_response`、`classify_gemini_canonical_error`，覆盖账号封禁 / 验证 / 区域不支持、个人额度耗尽、容量不足与限流 429、代理 / worker / 超时 / 忙 / 会话冲突、单号模型不可用）；HTTP 非 2xx、非流式 SSE、流式首帧前三处统一改为**单号 429 先冷却并切号**，只有连续 2 个不同账号同报 Google 429（投毒请求）或切号配额耗尽才触发 10 分钟止损；Gemini 不再被 `keep_session_home` 锁死切号；单号 `gemini_model_unavailable` 记入本次请求的模型闸。
  - **影响提示（行为变化）**：一个坏账号不再把整个会话封 10 分钟，而是切到另一个账号；代价是真正的“毒请求”会多打一个账号才止损。
- **虚拟 Gemini 池继承全局 `settings/pool` 与 `settings/sticky`**（#3729）：`__virtual_gemini__` 默认继承策略、排队上限、等待超时、空闲优先窗口与会话 / 设备粘性及 TTL，仅当 `routing.gemini.{pool,sticky,failover}` 显式设置时才覆盖。
  - **影响提示（行为变化）**：这取代了 12-04 提交 `614d503d5` 写死的 `machine_sticky_enabled: false` 与 `unbound_idle_first_window_seconds: 0`。升级后虚拟 Gemini 池的**机器粘性和空闲优先窗口会跟随全局配置**；全局开着机器粘性的实例，同一台机器的多个会话会重新被钉到同一个账号。要保持旧行为，需要在 `routing.gemini.sticky` 里显式设 `machine_enabled: false`、在 `routing.gemini.pool` 里显式设 `unbound_idle_first_window_seconds: 0`。
- **Gemini 节点权重档位读自动档位**（#3729）：之前 `gemini_env` 节点硬编码 `weight_tier_mode: manual` 与 `weight_tier: 5`；现在复用 `resolveCredentialScheduleLevel` 与 `routing.pool.reset_priority`，未手动锁定时为 `auto7d_reset`（`reset_priority=false` 归 1 档），显式 `schedule_level`（1–10）才锁 `manual`。
- **测试跟进**（#3742，我）：`scheduler-m3-runtime` 与 `scheduler-claude-quota` 里两条断言钉着旧的写死常量，改为显式配置 / 继承值；补一条显式 `ttl_seconds: 0` 的用例。这两个文件不在 `test:ci`，所以 #3729 的 CI 绿而它们在 dev 上会红。无生产代码改动。
- **验证**：
  - 验证树为 `origin/dev` `db2d86a034a15c3003d7003d2dfc700ddab2721f`（v2.0.129 之后）加 #3729：设置 `TEST_PG_URL` / `TEST_REDIS_URL` 后 `cargo test --workspace --locked --no-fail-fast` 803 通过、0 失败，`clippy -D warnings` 通过；`npm run test:ci` 核心集 295 个用例全部通过；76 个关联 Node 测试文件逐个与 dev 基线对照，唯一多失败的两个文件（上一条）补测试后与 dev 一致；web `tsc -b` 与 `prettier --check` 通过，vitest 17 个文件 128 个用例通过。#3742 自己的 CI（`ci`、`backend`、`rust`、`web`）全绿。
  - 手破：Node 侧 7 项（4 项首轮被拦下，补“显式 TTL 0”用例后又拦下 1 项，另 1 项为等价变异）；Rust 侧分类器 3 项与止损阈值 6 项（HTTP、非流式 SSE、流式首帧前三处各自“第 1 个就止损”与“要 3 个账号”）全部被拦下。`gemini_model_unavailable` 记入模型闸这一项存活，读码判为冗余（失败节点此前已被推进 `exclude_nodes`），没有用测试证实。
  - 未验证：真实 Gemini 流量下的 429 切号与止损；闭源 CRAGGemini 对被切走账号的反应；`ph24` / `claudeify`；Node 22 容器复跑。


## 2.0.129 — 2026-12-09 · 远程节点 crag-debian13 KVM 槽、Gemini 默认代理组合下的授权、worker 健康探测宽限、流式响应体限额、只读槽位盘点（#3701 #3722 #3725 #3727 #3728）

- **远程节点上的 crag-debian13（custom-erofs）KVM 槽可用**（#3725，接管 #3716，作者 panjinhe）：
  - 改前：节点上的这类槽有四处不通——授权投影走上游 stdin 包写 guest 只读目录（403 `license_crag_slot_sync_failed`）、内核启动走 guest 里不存在的 systemd（`kernel_health_timeout`）、slot-bin 每次经慢 SFTP 重传、Rust 网关拿 relay 目录当槽 run 目录找不到 `crag-license`（所有节点 CRAG 槽推理 403 `license_required`）。
  - 改后：授权经节点 docker 里的小中转连 guest agent 投影；节点槽也走 agent 启动内核，重载时不再下发 systemctl / AppArmor 脚本；≥1MB 的 slot-bin 按 sha256 缓存到节点 `store/slot-bin-cache` 后本地复制；Rust 的 `default_slot_run_dir` 优先用令牌文件所在目录。本机槽与非 custom-erofs 槽路径不变。
  - 相对作者版：只补 `cargo fmt` 排序（CI `rust` 红的唯一原因）与测试，生产代码未改。
  - 影响提示：作者已知未修——节点上的共享 store（`store/crag`、`store/claude`、`store/bin`）vm2api 不会同步，新节点或控制面升级 CRAG 后需要外部同步。手破 14 项里 2 项存活（缓存阈值、节点重载分支，均为测试缺口）。没有在真实节点上跑过本批树。
- **Gemini 在默认代理组合下的“Google 授权”**（#3727，接管 #3719，作者 dengwx2026，Fixes #3714）：生成 `dns_empty_types` 或 `dns_upstream` 时强制 `domain_forward = true`，之前默认组合（`dns_disable_svcb_https=true` + `domain_forward=false`）下 `authorize` 返回 503 `gemini_authorization_unavailable`。**出口流量特征会变**：这类代理的 SOCKS5 CONNECT 由 IP 字面量变成域名，由代理侧解析。**取舍待你确认**：该约束来自闭源 `craggemini`，证据是作者在真实环境的对照实测，且只测了 `dns_empty_types`；`dns_upstream`（来自池设置 `dns_primary`，对所有代理一视同仁）单独出现的情形没有实测，但守卫同样生效，没有补用例。
- **worker 健康探测对事件循环卡顿的宽限**（#3701，作者 panjinhe）：控制面事件循环卡几秒时，不再把所有在途探测的“完全没应答”一次性判成 `worker_unhealthy`；超时回调晚触发 1 秒以上不计失败，其余最多容忍 1 次连续无应答，最近一次健康读数超出 `ttl × 6` 窗口后不再沿用。worker 真死时最多晚一个探测周期被判不健康。作者在生产 2.0.120 上验证过 184 次采样无 `ok:false`，我没有复现；事件循环为什么每分钟卡 4 秒本身没有修。
- **流式响应体限额**（#3722，接管 #3720，作者 DNAlec；#3721 是同一改动的重复提交，关闭）：嵌入式 Gateway 面板直连转发不再先 `arrayBuffer()` 整个读进内存再检查 64 MiB，改为声明长度超限立即拒绝、否则按块累计超限即中止，错误码仍是 `api_body_too_large`。我补了“声明长度超限”的用例（去掉预检时作者的用例仍全绿）。
- **只读槽位盘点**（#3728，接管 #3711，作者 panjinhe）：新增 admin 专用 `GET /api/panel/lifecycle/reconcile`（`?run=1` 起一个最长 5 分钟的子进程跑一次）与 `scripts/slot-inventory.mjs`，列出删槽残留与长期不可用的死号，只报告不修改。权限已逐角色实测：仅 admin 放行。我补了“只读”承诺的两条用例（PG 会话必须是 `BEGIN READ ONLY` 且最终 `ROLLBACK`；docker 只调用 `ps -a` 与 `images`），原先去掉这两处保护作者的 13 个用例仍全绿。未在真实集群上跑过。
- **验证**：
  - 验证树为 `origin/dev` `096f3aaa7e8a8af87bfdc8b50980058b56f0dc44`（v2.0.127 与 #3732 之后）依次合入这 5 个 PR 与 #3733：`cargo test --workspace --locked --no-fail-fast` 801 个通过、0 失败（设置了 `TEST_PG_URL` / `TEST_REDIS_URL`；5 个 PR 加 #3733 的验证树），`clippy -D warnings` 通过；`npm run test:ci` 核心集 295 个用例全部通过；172 个关联测试文件逐个与 dev 基线对照：14 个文件有差异，验证树的失败数均不多于 dev；其中 `handle-codex-search`、`responses-ws`、`scheduler-m3-runtime` 在同一个 `kin-scheduler` 二进制下与当前 dev 逐文件相同（1、4、1 个失败），0 个回归；`panel-public-boot` 的 “3-OS machine_profile” 用例是已知偶发项（同一文件连跑 3 次：1 次失败、2 次通过）；本批无前端文件改动，web `tsc -b` 与 `vitest run src/features/pools src/features/settings`（17 个文件 128 个用例）仍通过。
  - 未验证：真实节点上的 crag-debian13 KVM 槽建槽 / 授权 / 启动；真实 Gemini 宿主在默认代理组合下的授权，以及 `dns_upstream` 单独出现时宿主的反应；真实 `KIN_GATEWAY_EMBEDDED=1` 部署上的超大响应；`?run=1` 在大库上的耗时；`ph24`；Node 22 容器复跑。


## 2.0.128 — 2026-12-09 · Gemini 流式保活不再输出 SSE 注释、保留 grounding / 代码执行片段、单轮超过 10 分钟的长任务（#3732 #3733）

- **Gemini 流式响应不再输出 `: keep-alive` 注释帧**（#3732，作者 dofastted）：
  - 改前：Rust `GeminiStreamEncoder::keepalive()` 与 raw 流保活对 `google.gemini` 每 15 秒输出 SSE 注释帧，Google 官方 Go `genai` SDK（`iterateResponseStream`）在约 15 秒处把它当作非法流片段并中止。
  - 改后：Rust 与 Node `stream-keepalive.mjs` 对齐为 Gemini 不输出任何保活字节；`unified.rs` 读取 `routing.failover.stream_keepalive_ms`（`0` 禁用）并在收到上游片段时重置保活计时。
  - 影响提示：`unified.rs` 的计时重置这一段我没有单独验证。
- **Gemini 流式响应保留 `groundingMetadata`、`executableCode`、`codeExecutionResult`**（#3732）：之前 `GeminiStreamEncoder::encode()` 丢弃了这几类片段。
- **单轮超过 10 分钟的长任务**（#3732）：
  - 改后：网关与宿主接受 `timeout_ms=0`（不限单轮总时长），各超时上限放宽到 `100..=3_600_000`，新增 `mcp_tool_timeout_ms`（默认 1_800_000），随包 `routing.json` 的 `session_idle_ttl_secs` 为 3600（代码内兜底默认仍是 1800），Redis 在途键 TTL 随之提高（`live:req` 300→3600 秒、`live:inflight` 600_000→3_600_000 毫秒、`live:sess:conc` 600→3600 秒）。
  - **影响提示（行为变化）**：随包默认 `routing.json` 的 Gemini 池 `timeout_ms` 由 300000 变为 `0`（单轮总时长不再限制），`session_idle_ttl_secs` 由 600 变为 3600（代码内兜底默认 1800 不变，`mcp_tool_timeout_ms` 为新增的 1800000）；已经保存过自己配置的实例是否会被覆盖我没有核实。`live:*` 在途键存活时间变长为原来的 6–12 倍，Redis 内存影响未评估。
  - **半切流状态**：>10 分钟这部分依赖宿主侧的 CRAGGemini `0.6.21`（`scripts/gemini-host.py` 与闭源内核配套）。作者自述已在 `ph24` 与 `claudeify` 热部署并生效；配套的闭源 PR `antigravity-cli-proxy#54` 在我核对时仍是 OPEN（我只读了标题与状态，没有读内容）。没有升级到该内核的宿主，这部分不会生效。
  - 已知测试缺口：显式把 `timeout_ms` 设为 `0` 时被夹回 `100` 的存储侧路径没有用例（手破存活）。
- **集成测试的在途键 TTL 上界对齐**（#3733，我）：#3732 把 `live:sess:conc:*` 的 TTL 提高到 3600 秒，但 `live_pg18_and_redis8_hardening_integration` 仍断言 `1..=600`，所以从 #3732 合入起它在 dev 上一直红；它的 PR CI 没拦住，是因为 `pg-redis-integration` 作业按路径过滤被跳过、本地又没设置 `TEST_PG_URL` / `TEST_REDIS_URL`。只改一个断言的上界为 `1..=3600`，不改生产代码。
- **验证**：
  - 在 `origin/dev` `096f3aaa7e8a8af87bfdc8b50980058b56f0dc44`（#3732 之后）的验证树上，设置 `TEST_PG_URL` / `TEST_REDIS_URL`：`cargo test --workspace --locked --no-fail-fast` 801 通过、0 失败（含 `live_pg18_and_redis8_hardening_integration`，`gateway-proto` 107 个），`clippy -D warnings` 通过；`gemini-routing-config` 13/13、`stream-keepalive` 20/20、`gemini-pool-circuit-config`、`gemini-scheduling-status` 34/34、`gemini-tool-description-rules` 7/7、`gemini-host-license-align` 通过。
  - 我对 #3732 在 dev 上做了 8 项手破：7 项被拦下（保活恢复注释帧、grounding 丢弃、代码执行片段丢弃、raw 流保活恢复、`timeout_ms` 上界放开、`mcp_tool_timeout_ms` 默认值、随包 `routing.json` 默认值），1 项存活（上面写的显式 `0`）。`scripts/gemini-host.py` 的 42 行改动没有手破。
  - 未验证：真实 Go `genai` SDK 对流的行为；>10 分钟的真实长任务；`ph24` / `claudeify` 上的结果是作者自述，我没有复现；宿主 CRAGGemini `0.6.21`；Node 22 容器复跑。


## 2.0.127 — 2026-12-09 · 默认双 Redis 8、PG18/Redis 纯 Rustls TLS、F05 两阶段计费 ACK 与 Rust PG18 拓扑冷启动（#3726）

- **默认双 Redis 8 部署拓扑与连接防误连**（#3726）：
  - 改前：默认 Docker Compose 与部署脚本未把 cache（AOF=`no`）与 state（`noeviction` + AOF=`yes`）双 Redis 8 拆库作为默认拓扑；Node/Rust 在传入外部 `REDIS_URL`/`REDIS_HOST` 时仍可能误回退到 Compose loopback `REDIS_STATE_HOST`；Rust `DEFAULT_PG_POOL_MAX` 为 32，与 Node 默认 8 叠加易偏高。
  - 改后：`docker-compose.yml`、`docker-compose.arm64.yml`、`docker-compose.local.yml`、`.env.example`、`deploy/init-arm64-env.py`、`deploy/install.sh`、`deploy/replace-db-to-pg.sh` 默认启用双 Redis 8 分离拓扑；`src/lib/db/pg/config.mjs` 与 `scheduler/crates/gateway-store/src/config.rs` 在检测到外部 `REDIS_URL`/`REDIS_HOST` 或 `VM2API_REDIS_STATE_DISABLED=1` 时跳过 loopback `REDIS_STATE_HOST` 默认回退；Rust `DEFAULT_PG_POOL_MAX` 下调至 `24`（与 Node 默认 `8` 对齐共 `32`）。
  - 影响提示：使用外部托管单 Redis 但未配置 `REDIS_STATE_*` 的部署在升级后将不再静默连向本机 loopback 6380，而是按预期降级或显式走外置 state Redis 配置；使用默认 Compose 编排的实例会自动拉起 `redis` + `redis-state` 双实例。
- **F05 计费两阶段 post-commit `_lease_gen` ACK 保护**（#3726）：
  - 改前：计费 write-behind claim 与清理缺少基于代际（`_lease_gen`）的 post-commit 校验，极端并发或超时重领场景下陈旧 worker 存在误删后续 worker inflight 数据的风险。
  - 改后：在 `scheduler/crates/gateway-store/src/auth.rs`、`src/lib/cache/billing-cache.mjs` 与 `src/lib/admin/api-keys.mjs` 建立 `claim -> PG commit -> 带 _lease_gen 的 ACK / 失败 reclaim` 闭环，陈旧 `leaseGen` 的 ACK 与 reclaim 会安全返回 0 并保留较新租约；同时修复 `test/unit/cache-layer.test.mjs` 遗留的 `createDatabase` 导入为 `openTestDatabase` 并去重 F05 测试。
- **纯 Rust PG18 与 Redis Rustls TLS 支持**（#3726）：
  - 改前：`scheduler/crates/gateway-store` 固定使用 `tokio_postgres::NoTls`，无法连接要求 TLS / `verify-ca` / `verify-full` 的外置 PG18 或 TLS Redis。
  - 改后：`scheduler/Cargo.toml`、`scheduler/Cargo.lock` 与 `gateway-store` 引入纯 Rust `ring` + `tokio-rustls` + `webpki-roots`，完整支持 PG18 `sslmode=disable/prefer/require/verify-ca/verify-full` 与 `sslrootcert` 校验，并为 `redis` crate 开启 `tokio-rustls-comp` 与 `tls-rustls-webpki-roots`。
- **Rust 调度器 PG18 拓扑直连冷启动与周期补齐**（#3726）：
  - 改前：Rust 调度引擎强依赖控制面首次 bootstrap 推入拓扑快照，控制面延迟就绪时缺少 PG18 直连冷启动能力。
  - 改后：`scheduler/crates/gateway-store/src/scheduler_persistence.rs` 新增 `load_topology_snapshot`，`scheduler/crates/scheduler-core/src/engine.rs` 新增 `hydrate_topology_from_db`、`refresh_topology_from_db` 与 5 个 `__virtual_*__` 虚拟池映射并扩展 `should_wake_metadata_sync`，控制面首次 bootstrap（`control_plane_bootstrapped`）完成即接管后续写回；`gateway-bin/src/wiring.rs` 同步暴露状态字段。
- **验证**：
  - 合并分支树在 PR #3726 修复并推送至 `eff2b81a0` 后通过 GitHub Actions `ci` 全绿（`changes`、`backend`、`rust`、`pg-redis-integration`、`ci` 均 `SUCCESS`）；本地 WSL Rust 1.86.0（`fmt`/`clippy -D warnings`/43 套件 799 passed）、Node `test:ci` 13 文件 295 passed（含实编 `KIN_SCHEDULER_BIN`）、PG18 + 双 Redis 8 集成回归 41 passed（`cache-layer` + `live-log-cache` + `pg-redis-cache-e2e`）、部署脚本测试 35+7+34 passed、Compose `config -q`（base + `arm64`/`local` overlay）及 5 项核心保护手破验证全部通过。
- **未运行项**：
  - 未在 `ph24` 生产机执行升级与线上数据迁移演练；未在真实 ARM64 硬件宿主机运行（交由 `release.yml` 的 `image-arm64` 原生 ARM runner 构建并执行 `smoke_arm64_image.py` 烟测）。


## 2.0.126 — 2026-12-09 · 池 idle-first 窗口与同机豁免、多池密钥的池头授权、新槽档位同步、验证读乱序竞态（#3708 #3709 #3699 #3681）

- **分组池持久化 `unbound_idle_first_window_seconds`，同一台机器的会话不再互相占座**（#3708，接管 #3269，作者 Niutopia）：
  - 改前：池级没有该窗口，只能用全局值；`idle_first` 判断“异机占用”时没有 machine_id 维度，同一台机器上开多个对话会把彼此挤到别的节点。
  - 改后：新增迁移 `029_scheduler_pool_idle_first_window.sql`（`scheduler_pools` 加可空整数列，纯增量）；池 API 接受 `unbound_idle_first_window_seconds`（`null` / 空串表示继承，0..86400，越界 400 `invalid_unbound_idle_first_window_seconds`）；Rust 调度核心里同一 machine_id 的在飞会话与最近会话不再算“异机占用”；Web 池表单 / 粘性页 / 设置页可编辑。相对作者版把面板默认值 3600 改回运行时实际的 300。
  - 影响提示：`cache_first` 池里带 machine_id 的会话放置行为变化；升级会自动应用 029 迁移；迁移只在临时库上验证过，没有在线上 `scheduler_pools` 数据上跑过。
- **多池密钥带 `X-VM2API-Pool` 访问 `/v1/agent/sessions`、`/v1/usage`、`count_tokens` 的池授权**（#3709，接管 #3504，作者 Niutopia）：
  - 改前：多池密钥带池头、或密钥默认池被停用 / 与头里指定的池不同，会得到 403；`/v1/agent/sessions` 在带 `fallback_pool_id` 时整个跳过池过滤；`count_tokens` 没把池授权传下去。
  - 改后：先解析池授权再取 legacy 兜底，与 `/v1/messages` 一致；fallback 链（深度 4、环检测、strict_pool 只进已授权的 fallback 池）收进 `key-scope.mjs`。**没有任何请求从拒绝变成可越权放行。**
  - 对外可见变化，升级前请看：strict 密钥 `vm_pool_id=null`、池带 fallback、fallback 池未授权时，`/v1/agent/sessions` 由“全部 CRAG v2 槽位”收紧为只有该池的槽位，可能出现 `403 native_multisession_required` / `503 agent_session_slot_unavailable`；另有 4 种拒绝只改错误码不改状态码（`vm_pool_unavailable` → `pool_unavailable` / `pool_forbidden`），按错误码分支的调用方受影响。
  - 未核实：Rust `gateway-bin` 里独立的 `/v1/agent/sessions`、`/v1/usage` 实现（缺省 `off`）是否有同样问题。
- **新导入的 Claude 槽并发 / RPM 与调度器档位一致，未确认档位的槽位补探测重试**（#3699，接管 #3242，作者 Niutopia，issue #2801）：`vmTierKey` 改调调度器用的 `resolveSlotTier`，未确认档位的槽位保持 Pro 限额，不再被被动 Max 证据推高；导入探测失败后按退避重试（最多 3 次）；`applyVmRpm` 贯穿探测与导入路径。**取舍待你确认**：`resolveSlotTier` 对“有 token、无存储档位”的槽位一律给 `pro`，只有 Fable 使用证据的槽位在调度器眼里也是 Pro；若希望它得 Max，需要同时改 `resolveSlotTier`。
- **验证读的乱序完成竞态**（#3681，接管 #3473，作者 Alec）：更早发起、更晚完成的缓存命中不再覆盖更新的未命中，同毫秒并列时未命中胜出；水位放在独立的 4096 项映射里，不挤占暖证据。后果只是守卫在乱序时低估一次冷请求（放过，不是误拒）。
- **验证**：
  - 验证树为 `origin/dev` `8332313706d0cb2d44a9ee0bef3cd5acbc6c9010`（v2.0.125 发出之后）依次合入这 4 个 PR：`cargo test --workspace --locked --no-fail-fast` 792 个通过、0 失败（4 个 PR 一起的验证树），`clippy -D warnings` 通过；`npm run test:ci` 核心集 295 个用例全部通过；引用改动模块的 225 个测试文件逐个与 dev 基线对照：17 个文件有差异，验证树的失败数均不多于 dev 基线；其中 `handle-codex-search`、`responses-ws`、`scheduler-m3-runtime` 三个文件在同一个 `kin-scheduler` 二进制下与 dev 逐文件相同（1、4、1 个失败），0 个回归；web `tsc -b` 与 `prettier --check` 通过，`vitest run src/features/pools src/features/settings` 17 个文件 128 个用例通过。
  - 未验证：线上 `scheduler_pools` 数据上的 029 迁移；真实带 Rust 调度器的两节点同机放置；真实 Claude 账号上档位确认后并发 / RPM 变为 Max 值；strict 密钥带 fallback 收紧后的 403 / 503 比例；`ph24`；Node 22 容器复跑。


## 2.0.125 — 2026-12-09 · 池粘性 TTL、租户面板收敛、调度器失败分类与 Fable 冷却作用域（#3687 #3707 #3702 #3698 #3710）

- **新建分组池继承全局粘性 TTL，`session_ttl_seconds` 与 `ttl_seconds` 同步**（#3687，接管 #3274，作者 Niutopia）：
  - 改前：新建池取内置默认，不读「设置 → 粘性」里的全局 TTL；虚拟池与粘性路由只读 `ttl_seconds`，只走 API 写其中一个键时另一个保持旧值。
  - 改后：新建池（仅 POST）的 `machine_ttl_seconds` / `session_ttl_seconds` 取全局值并夹到池级合法范围，PATCH 不重新继承；虚拟池与 `mergeStickyConfig` 的会话 TTL 读 `session_ttl_seconds ?? ttl_seconds`；`persistRoutingPatch` 只写一个键时同步另一个键；web 新建池表单同规则预填。相对作者版去掉了「新建池拷贝全局 `enabled`」（全局关闭会静默关掉之后每个新池的粘性）和无关文案改动。
  - 影响提示：通过 API 单独写过 `session_ttl_seconds` 且与 `ttl_seconds` 已分叉的存量实例，升级后虚拟池与 `mergeStickyConfig` 的有效会话 TTL 改取 `session_ttl_seconds`；面板保存的配置两键相等，不受影响。未在浏览器里点过新建池表单。
- **面板暴露 VM `auto_stop`，并为租户收敛 `main_pools` 与槽位生命周期**（#3707，接管 #3587，作者 Niutopia）：`auto_stop` 进入列表与详情（对租户去掉宿主报错原文 `last_error`）；租户列表不再收到全局 `main_pools`；租户详情里 `credential_aggregate` 置空、操作人抹掉、历史只留本人行；当前记录 `owner_user_id` 为空时以槽位属主判定本人。**取舍待你确认**：租户看自己槽位的「凭据汇总」卡片现在是空的（`credential_aggregate` 一律置 null）；要保留需按本人记录重算，本版没做。
- **SSE 首帧前错误与非流式解码错误的分类与 HTTP 路径一致**（#3702，接管 #3289 的一个域，作者 Niutopia）：503 `runtime queue is full` 判 `KernelBusy`（不罚节点），408 / 504 判 `Timeout`，上下文超长判 `ContextTooLong`，之前三者都被当成 `Server5xx` / `Client4xx` 冷却节点；其余映射不变，HTTP 状态码与错误码不变。原 PR 的其余 7 个改动（Gemini 个人额度冷却作用域、手写 `retry-after` 解析、请求→模型族归类、CRAG 宿主准入 403、传输超时 502→504 等）未取，需作者拆成独立 PR。
- **Fable `7d_oi` 429 只冷却 `group:fable`，不再锁整台节点**（#3698，接管 #3630，作者 Niutopia）：仅 `7d_oi` 被拒时归 `fable_rate_limited` 并带 `group:fable` 作用域，准入认 Fable 家族键，Node 的 `failover-runner` 同步透传；相对作者版去掉了 `scope: 'model'` 的通用分支（会把 `fable_timeout` 扩成整个 Fable 家族）并保持 6 处释放点原有的 `retry_after_sec` 行为。**取舍待你确认**：`is_plan_limit_text` 仍先于该判断，真实 Fable 429 的 body 若含 “hit your weekly limit” 等短语，Rust 数据面仍整机冷却（Node 路径不受影响）；没有取到真实 body。升级前已落库的 `*` 惩罚行不会被清掉，已被锁的槽要等到期或手动 `/admin/unrest`。
- **`no_credential` 导入后解锁的回归用例**（#3710，接管 #3568，作者 panjinhe）：该缺陷已由 #3680 修好，本 PR 去掉与 #3680 重复的 `node_state.rs` 改动，只补 4 个回归用例（含调度器在建槽与导入之间重启的 bootstrap 回放），无生产代码改动。
- **验证**：
  - 验证树为 `origin/dev` `3ba515d814724a271f4f3f5f42ef64333ce61438`（v2.0.124 发出之后）依次合入 7 个 PR（这 5 个加 #3708、#3709，后两个下一版发）：`cargo test --workspace --locked --no-fail-fast` 792 个通过、0 失败（7 个 PR 一起的验证树；每个 PR 在自己分支上也单独跑过），`clippy -D warnings` 通过；`npm run test:ci` 核心集 290 个用例全部通过；引用改动模块的 169 个测试文件逐个与 dev 基线对照：20 个文件有差异，验证树的失败数均不多于基线（其中 `handle-codex-search`、`responses-ws`、`scheduler-m3-runtime` 三个文件的失败在同一个 `kin-scheduler` 二进制下与 dev 逐文件相同：1、4、1），0 个回归；web `tsc -b` 与 `prettier --check` 通过，`vitest run src/features/pools src/features/settings` 17 个文件 128 个用例通过。
  - 未验证：真实带 Rust 调度器的 Max 槽 Fable 429；真实租户面板登录；浏览器里的新建池表单；`ph24`；Node 22 容器复跑。

## 2.0.124 — 2026-12-09 · 面板与调度器：运营恢复后调度器节点解锁、嵌入 Rust 网关时的面板直连与对外端口、Gemini 属主缓存失效、syncConfig 失败重试（#3678 #3679 #3680 #3683 #3684 #3685 #3695 #3700）

- **运营在面板恢复后调度器节点解锁**（#3680 Rust、#3683 Node，作者 dofastted）：
  - 改前：槽位因 `oauth_revoked` 等被标为不可调度后，Rust `apply_telemetry_scoped` 把“不可调度且原因含 auth / oauth / token / credential / revoked”都当成数据面锁，控制面自己写的原因在运营重新授权后清不掉；Node 侧启用、一键恢复、重新导入凭证只做了不 await 的 `resetVmCircuit`（仅 Claude），调度器节点仍停在“不可调度”。
  - 改后：控制面只认真正的 `dataplane_locked_unschedulable` 标志，`unrest_node` 在“不可调度且原因属于数据面硬故障类”时清锁，手动 `disabled` 不会被打开；Node 在 `/schedulable`、`/recover` 与重新导入凭证成功后 `await schedulerRuntime.unrestNode(...)`，Codex 槽改走 `unrestCodexNode`。
  - 影响提示：`/start` 与凭证刷新两条路由里的同类 unrest 没有包含；是否触发还取决于生产是否开启 `KIN_RUST_DATAPLANE_PLATFORMS`（未核实）。
  - 已知缺口：手破是作者在 PR 里做的，本次发版前没有重做。
- **面板“拉取模型”与“控制台测试”在 Rust 接管 api 平台时走原生 HTTP**（#3684，作者 dofastted）：嵌入 Rust `kin-gateway` 且 api 平台由 Rust 接管时 Node 不启动 api-kernel，原来默认走 api-kernel socket 的这两个面板功能会失败；新增 `forwardDirectHttp`（支持代理、超时、中止、64 MiB 响应上限）与 `forwardPanelApi`，判断复用 `resolveEmbeddedControlPlanePolicy(env).skipApiKernelBoot`。未在真实 `KIN_GATEWAY_EMBEDDED=1` 的 Docker 部署上点过。
- **嵌入模式下对外 `base_url` 与自环地址用网关对外端口**（#3685，作者 dofastted）：`NodeSupervisor` 额外注入 `KIN_GATEWAY_LISTEN_HOST` / `KIN_GATEWAY_LISTEN_PORT`，Node 的 `embeddedGatewayEndpoint(env)` 仅在 `KIN_GATEWAY_EMBEDDED=1` 且端口为 1–65535 整数时生效；无效端口值（空串、`0`、`70000`、`abc`、`8787.5`）只做过探测，没有单独回归用例。
- **面板 Codex 槽自动档位不再是 `NaN`**（#3679，作者 dofastted）：`enrichVm` 把选项对象传进了 `codexScheduleLevel` 的 `now` 位置，改为 `codexScheduleLevel(v, Date.now(), undefined, { resetPriority })`。
- **部署测试夹具**（#3678，作者 dofastted）：`install.sh` 定义段超过单参数上限，测试改为经 stdin 把脚本交给 `bash -s`；只改两个 Python 测试文件。
- **`syncConfigNow` 失败后由遥测 tick 退避重试**（#3695，接管 #3575，作者 Niutopia）：#3669 的成员对账认为“已同步”，但 `syncConfigNow` 超时或抛错后 `buildConfigSnapshot` 已提前更新了成员记录，失败的同步不再重试；现在失败后标记 dirty，由遥测 tick 退避重试（10 秒起翻倍、封顶 60 秒，standby 或同步进行中不触发）。相对作者原版去掉了全节点漂移判据、`promoteToLeader` 的 `finally` 启动循环等语义变化。手破 11 项全部被拦下（代理在其工作树上做的）。
- **Gemini 环境属主表的缓存失效接线，无变化的写入不再触发失效**（#3700，接管 #3650，作者 Niutopia）：`GeminiOwnersRepo` 已经在每次变更后通知，但缓存层没有对应分支而空转；现在失效 `vm owner` 缓存、面板与 filter-options 快照并 bump 调度器 revision，同一属主的重复写入不再算变更。去掉了作者的 `normalizeEnvId`（会改 10 处读写键），线上是否有以 `gemini:` 前缀写入的存量行没有核实。手破 18 项全部被拦下。
- **验证**：
  - 验证树为 `origin/dev` `28c786a55dd4ee00801cd0db43f95e036a932ff5`（v2.0.123 发出之后）依次合入 10 个 PR（这 8 个加 #3702、#3698，后两个下一版发）：`cargo test --workspace --locked --no-fail-fast` 786 通过、0 失败，`clippy -D warnings` 通过；`npm run test:ci` 13 个核心文件 50/50；引用改动模块的 166 个测试文件与基线逐文件对照：56 个失败文件在回退 src 到 dev 版本后失败数逐文件一致，0 个差异；web `tsc -b`：通过，vitest：57 个文件 440 个用例通过；部署用例：7 个与 16 个用例通过。
  - 未验证：真实带 Rust 调度器的环境里的 unrest 行为；真实 `KIN_GATEWAY_EMBEDDED=1` 部署；`ph24`；Node 22 容器复跑。

## 2.0.123 — 2026-12-09 · Rust 直出响应回显 x-request-id（#3690）、Codex 运行态失效广播改到 PG 提交之后（#3693）、Rust 日志 group_id / vm_owner 对齐（#3498）、Gemini 提示词清洗收紧（#3515）

- **Rust 直出响应回显 `x-request-id`，错误体带 `error.request_id`**（#3690，接管 #3542，作者 Niutopia）：
  - 改前：Rust 数据面从不回显 `x-request-id`；兜底 id 是 `gw_*` / `ags_*` / `srch_*` / `img_*` 四种自造格式，入站值不限长；Rust 直出的 4xx/5xx JSON 错误体没有 `error.request_id`。
  - 改后：入站值去空白后非空且不超过 128 字节则采用，否则生成 UUID v4，7 个 Rust 自有入口统一；Rust 自有响应带 `x-request-id` 头；非 Gemini 的 4xx/5xx JSON 错误体补 `error.request_id`（Gemini 与 Anthropic 的错误体形状不变）；回落托管 Node 的响应保持原样；只在响应体大小已知且不超过 65,536 字节时才缓冲改写。
  - 影响提示：兜底 id 变成 UUID v4 并写入 `usage_logs.request_id`，已落库的旧 `gw_*` 值不改写，新旧格式并存；仓库外依赖 `gw_` 前缀的日志脚本未核实。
  - 已知缺口：手破 30 项，第一轮 23 项拦下，补用例后全部拦下；这 30 项是接管时在子代理工作树上做的，本次发版前没有重做。
- **Codex 运行态的 Pub/Sub 失效广播等 PG 提交之后再发**（#3693，接管 #3625，作者 Niutopia）：
  - 改前：关键转移（限流停车 / 刷新失败 / 套餐变更）先广播再异步写 PG，对端收到后立刻读 PG，可能读到提交前的旧行，写入方提交后没有再次通知。
  - 改后：本机同步失效一次，跨实例广播推迟到 PG 提交成功之后，失败时保留重试；`refreshFromRemote()` 在途时再来通知则排队再查一次；`delete()` 成功后广播；`retargetVmId` 带上待广播标记；`flush()` 不等 Redis 镜像写，只有 `close()` 等。
  - 影响提示：本机失效没有同步清 Redis L2 调度快照，窗口内本机 L1 未命中读 L2 的行为没有在真实 Redis 上验证。
  - 已知缺口：手破 14 项拦下 13 项，存活的是 `flush()` 里 `!batch.length` 分支的广播（不可达路径）；14 项同样是接管时在子代理工作树上做的。
- **Rust 数据面日志的 `group_id` 与 `vm_owner_user_id` 对齐 Node**（#3703，接管 #3498，作者 Niutopia）：
  - 改前：`usage_logs.group_id` 在 Rust 写死为 1，`vm_owner_user_id` 在完成行上不赋值，实时行把平台哨兵 `__platform__` 当 owner。
  - 改后：`group_id` 取 key 的 `tier_policy.group_id`（缺失或 ≤ 0 回 1）；`vm_owner_user_id` 按节点解析并剔除空串与 `__platform__`；dev 上 #3673 新增的两个日志行（Stage 3 预拦截行、Gemini 429 停损行）也按同口径补上，并加了断言。
  - 影响提示：Rust 数据面承接的租户 VM 流量此后会出现在租户日志里（与 Node 现状一致）。
  - 已知缺口：手破 7 项全部拦下；`failover.rs`、`p2_routes.rs`、`proxy.rs` 和 `unified.rs` 部分错误行没有逐点断言，未逐个手破。
- **Gemini 提示词清洗收紧**（#3704，接管 #3515，作者 Niutopia）：
  - 改前：zero 预设下 caller 系统文本里的宿主保留标签不改写；围栏内的 `</attached_system_prompt>` 不转义；StrictPure + 池 Override 时调用方系统提示漏过；`scheduler_session_id` / `is_ephemeral_probe` 入站同名键穿过解析器。
  - 改后：四处收紧；用户 Turn-1 文本里字面出现的 `<attached_system_prompt>` 块被洗 / 剥。
  - 影响提示：发往 CRAGGemini 的 prompt 字节会变；Turn 2+ 用户块也会先改写附件块，调用点注释与行为不一致（不阻断）。
  - 已知缺口：手破 8 项，作者原用例下 6 项拦下，我追加两条单规则反例后全部拦下；Turn 2+ 的附件块改写没有专门反例。
- **验证**：
  - 验证树为 `origin/dev` `74abbb185270f6154a527bcc70a0812a751673b9`（v2.0.122 发出之后）再依次合入这 4 个 PR；#3703 与 #3704 是我在当前 dev 上对 #3498、#3515 重新合并后的接管分支（两处冲突都按“两边追加的测试 / 调用块都保留”解决，作者提交保留为祖先）；#3690 与 #3703 都改了 `unified.rs` 的日志构造，合并无冲突。
  - `npm run test:ci` 13 个核心文件 50/50 通过；引用 `scheduler-runtime`、`redaction/runtime`、`prompt-normalizer` 的 82 个测试文件逐个与基线对照，30 个失败文件失败数完全一致、无新增；引用 `codex-runtime-store` 的 4 个测试文件对照：`health-probe` 在回退 #3693 的 store 后红 2、在验证树上红 0，`runtime-state` 的 1 个失败两边相同；`redact` 的 Go 测试通过；`cargo fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings` 通过，`cargo test --workspace --locked --no-fail-fast` 775 个通过、0 失败。
  - 一次偶发失败：`gateway-bin` 的 `wired_anthropic_dataplane_e2e_auth_dispatch_quota_logs_and_cache_invalidate`（`tests/e2e_gateway_integration.rs:757`，断言 `usage_logs` 恰好落 1 行）在 gate 的首次全量运行里失败过 1 次；之后同一树上整套 e2e 二进制连跑 3 次 19/19、整个工作区重跑 775/775、该用例在 14 个满载循环下连跑 8 次 0 失败，在不含本批 #3690、#3498 的 K 树上同样 0/8 失败；没有复现，原因未查清，按偶发处理并如实记录。
  - 未验证：真实 PG 落库值与租户面板可见性；真实多实例 Redis Pub/Sub；真实 CRAGGemini 回放；`ph24`；Node 22 容器复跑。

## 2.0.122 — 2026-12-09 · 旧 vm_pool_id 展开（#3492）与蓝绿 redact 隔离、密钥原子创建（#3467）

- **旧 `vm_pool_id` 的托管 key 在没传 `poolAccess` 时不再被判成“没有可用节点”**（#3492，作者 Niutopia）：
  - 改前：`keyTierPolicyFromRecord` 把带 `vm_pool_id` 的 key 的 `allowed_vms` 置空，`keyAllowsVm` 却要求它包含该 VM，全部 VM 被拒（`__no_eligible_node__`）。
  - 改后：用已同步的池表展开旧 `vm_pool_id`（池缺失 / 禁用 / 空池仍 fail-closed；非 `strict_pool` 并入回退链各启用池的 VM），并把 `default_pool_id` / 旧 `vm_pool_id` 作为发给 Rust 调度器的 `default_pool_id` 与 `origin_pool_id` 来源。
  - 影响提示：主要调用方都带了 `poolAccess`，没逐个核实哪条生产路径会传 null；“有 `default_pool_id` 但没传 `poolAccess`”的托管 key 的出站 `origin_pool_id` 从全局虚拟池改成 key 的默认池（更严）。
  - 已知缺口：手破 7 项拦下 6 项，存活的 `strict_pool` 并入回退池是等价变异（`useLegacyNodePins` 已整体跳过 `strict_pool`）。
- **蓝绿首启竞态**（#3467，作者 Niutopia）：
  - 改前：蓝绿两色共用 `kin-redact.sock` 与 `capability` 并互删；`redact.key` 先查后写，并发首启读到半截密钥；`gateway-v2.public.json` 在模块顶层写。
  - 改后：socket / capability 带颜色后缀（共享 `redact.key`）；密钥用 `CreateTemp` + `os.Link` 原子发布；公共配置延到激活后写；`stopRedaction()` 放进优雅停机的 `afterDrain`。
  - 影响提示：`ensurePrivateDir` 新增“真实目录且属主等于当前 uid”检查，`data/redact` 若由别的 uid 预建或是符号链接，脱敏开启时请求会 503；`os.Link` 在不支持硬链接的文件系统上无回退，只影响没有 `redact.key` 的首次启动；`compose.bluegreen.yml` 里的 `KIN_GATEWAY_BIN` 与本主题无关、基本是空操作。
  - 已知缺口：手破 7 项拦下 6 项，存活的是“已有密钥时不被覆盖”没有断言；`ensurePrivateDir` 的拒绝路径没有用例。
- **验证**：
  - 验证树为 `origin/dev` `d453da67f3fa10f2bb058abde357d53f637824ef`（v2.0.120 之后，含 #3673、#3682、#3688、#3689）再依次合入这 2 个 PR（均无冲突）；这两个 PR 不改 Rust 文件。
  - `npm run test:ci` 13 个核心文件通过；引用 `scheduler-runtime`、`redaction/runtime` 的测试文件与基线逐文件对照无新增失败；`redact` 的 Go 测试通过；同一验证树上 `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` 767 个通过（这 2 个 PR 不改 Rust）。
  - 未验证：真实蓝绿切换；真实 `kin-scheduler` 下带旧 `vm_pool_id` 的托管 key 的端到端；`ph24`；Node 22 容器复跑。

## 2.0.121 — 2026-12-09 · Rust Gemini WAF 加固 WorkBuddy 高危载荷、JEV 防误封与健康探针全平台缓存默认值（#3688, #3689, #3682）

- **Rust Gemini WAF 加固 WorkBuddy 高危载荷防 429**（#3688）：
  - 改前：基于 `ph24` 真实 429 日志（`gw_18ef7f7229d4371c`、`gw_18ef7f725a7f3588`，129.7KB）复盘，Rust `scheduler/crates/gateway-sanitize/src/gemini_waf.rs` 存在 6 处盲区：`RE_WORKBUDDY_POWERED_BY` 仅匹配无空格 token 而漏掉 `This conversation is powered by Gemini 4 Hydrogen · gemini-vm`；`RE_CLI_HARNESS_PATHS`/`RE_CLI_HARNESS_PROSE` 未覆盖 `.workbuddy/`、`C:\Users\...\WorkBuddy\`、`workbuddy.cn`/`workbuddy.link`、`WorkBuddy Desktop` 与品牌散文；高危 `<content_policy>` 块（含敏感未成年人/涉政/反提示词泄露条款）原样透传；`<personal_files_safety>` 与 `<automations>` 中原始删除命令枚举（`` `rm -rf` ``、`` `del /S /Q` ``、`` `shutil.rmtree()` ``）原样透传；`You are WorkBuddy, a powerful AI assistant.` 同位语未被吞并导致语法残缺；`<product_identity>` 未纳入锚点标签扫描。
  - 改后：在 `scheduler/crates/gateway-sanitize/src/gemini_waf.rs` 完成 6 项定点加固（仅改 Rust 主线，不改 Node Legacy）：扩展 `RE_WORKBUDDY_POWERED_BY` 支持含空格模型名与 `·` 渠道后缀；扩展 `RE_CLI_HARNESS_PATHS`/`RE_CLI_HARNESS_PROSE` 与 `replace_cli_harness_paths` 清洗 WorkBuddy 路径/URL/散文并保留连字符可调用技能 ID（`workbuddy-pptx`、`workbuddy-office-routing` 等）与 `tools[].name`；新增多锚点 `scrub_high_risk_policy_blocks` 精准剥离高危 `<content_policy>` 并中和 `<personal_files_safety>`/`<automations>` 内原始破坏性命令（良性 `<content_policy>` 保留）；扩展身份同位语规则完整收敛 `You are WorkBuddy, a powerful AI assistant.`；将 `<product_identity>` 纳入 `RE_ANCHOR_TAG` 与 `find_anchored_inner_ranges`。
  - 验证：WSL2 Rust 1.86.0 `cargo fmt --check`、`clippy -D warnings`、`cargo test --workspace --locked`（43 suites / 761 passed, 0 failed）、真实 129.7KB `ph24` 双载荷端到端回放（高危泄露归零、二轮 100% 幂等、51 处可调用技能 ID 零误伤）、6/6 单规则手破验证与 PR `#3688` GitHub Actions `rust` 全绿。
- **Rust 网关防止 JEV 误封长编码工具会话与 `auto_mode_classifier` 监控请求**（#3689）：
  - 改前：协议提取逻辑将历史 `thinking`、`tool_result`、`role: system/developer` 与历史 `assistant` 回复一并写入 `tail_text_8kb`，且 Rust 数据面缺少 `auto_mode_classifier` 安全监控副请求豁免，导致长编码工具会话及安全监控请求被 JEV/硬正则误封。
  - 改后：在 Anthropic / OpenAI Chat / OpenAI Responses（流式与非流式）及共享 helper 上统一只提取 `user` 轮次及尾部/命中 `is_prefill_fake_clearance_text` 的 `assistant` prefill 进入 `tail_text_8kb`；新增 `gateway_proto::inbound::is_verified_auto_mode_classifier`，并在 `UnifiedPreDispatchGate` 为其跳过内容拦截/MinHash/远程 JEV，同时保留 `key_allows_model`、`blocked_clients` 与 Stage 3 既有封禁检查。
  - 验证：PR `#3689` 已合入 `dev`（`d453da67f`），WSL2 Rust 1.86.0 `fmt`/`clippy`/`test --workspace --locked`（745/745）与手破验证及 CI 全绿。
- **健康探针 `cache_default` 全平台与全模型生效**（#3682）：
  - 改前：开启 `health_probe.cache_default.enabled` 后仍受 `cache_models` 白名单过滤、旧版 `cache_model` 覆盖、`match.max_tokens=48` 限制、`/v1/messages` 禁用 `allow_missing_max_tokens` 约束，并在 Node/Rust/Gemini/WebSocket 入口中被未知模型校验、平台开关、JEV 前置拦截及空池门禁提前拒绝。
  - 改后：开启 `cache_default.enabled` 时全站放行全平台与任意自定义/未知模型并优先回显入站 `model`；放宽默认 `match.max_tokens` 至 1024 且全协议 honoring `allow_missing_max_tokens`；保留 API Key 鉴权与 `allowed_models`/`group_type` 权限边界，于 Node（`handle-protocol`/`gemini-routes`/`responses-ws`）与 Rust（`unified.rs` Step 1b/1c/1d）统一优先短路返回健康缓存默认值。
  - 验证：PR `#3682` 已合入 `dev`（`474be9f6b`），Rust `gateway-proto`/`gateway-store`/`gateway-upstream` 与 Node/Web 单测及 CI 全绿。
- **未验证**：
  - 生产 `ph24` 升级 `v2.0.121-amd64` 后的实网 WorkBuddy 请求 429 降幅与 JEV 误封表现将在上线后持续观测。

## 2.0.120 — 2026-12-09 · 代理池批量复制地址、VM 镜像表不落嵌套 Codex 密钥、租户座位流与缺 ID 失败即拒绝（#3644 #3657 #3553 #3426）

- **代理池批量复制地址，一次最多 50 条**（#3644，接管 #3512，作者 tianbocheng）：
  - 改前：代理池只能逐条复制地址。
  - 改后：批量操作栏新增“复制地址 (N)”，把所选外部代理的完整 URI 按每行一条写入剪贴板，可直接粘贴到批量导入框；复用既有受保护的 reveal 接口顺序获取，跳过本地代理，全部成功后才写剪贴板，完整 URI 不进组件状态与 Query 缓存；仅管理员可见，权限没有扩大。接管新增：一次最多复制 50 条（面板会话按令牌桶限流，默认容量 60 且页面轮询共用同一个桶，选得更多会在后半段 429 并整次失败），“按列表顺序取已选代理”抽成纯函数，作者的独立测试文件并入既有文件。
  - 影响提示：更多条目需要分批选择；上限依据默认限流配置推断，生产 `KIN_RATE_CAP` 未核实。
  - 已知缺口：手破 7 项拦下 6 项，页面里“按列表顺序取已选”的接线没有测试渲染整页，只有纯函数被钉住。
- **`vms.vm_json` 镜像表不再落嵌套的 Codex 密钥**（#3657，接管 #3640，作者 Niutopia）：
  - 改前：`vms.vm_json` 是“绝不落密钥”的镜像表，但只剥 `vm.codex` 顶层的 `access_token / refresh_token / id_token`，嵌套对象（如 `codex.tokens.*`、`codex.accounts[]`）与 vm 顶层的密钥键（如 `OPENAI_API_KEY`、`session_key`）会原样写进去；`has_access` / `has_refresh` 也只认顶层。
  - 改后：递归剥离 `vm.codex` 里的密钥键（丢弃 `__proto__` / `constructor` / `prototype`，深度上限 16）；嵌套里出现的非空 `access_token` / `refresh_token` 会让 `has_access` / `has_refresh` 为真；vm 顶层先过 `stripCredentialSecrets` 再删 Codex 密钥键。接管去掉了作者的两处重复同步通知（`PgSyncDb` 钩子已自动通知，且事务内会先于 COMMIT 触发）和未能复现的“字符串转数字”改动。
  - 影响提示：vm 顶层 `api_key` / `apiKey` / `session_key` / `id_token` 等键此后不会写进 `vm_json`；`src` 里没找到读这些顶层键的代码，但历史 `vm.json` 的嵌套形状没读生产数据，未核实；库里已有的 `vm_json` 不会被清理。
  - 已知缺口：手破 9 项拦下 8 项，存活的是环引用识别（被深度上限兜住，是冗余防线）。
- **租户座位 SSE 流不再带全局 `main_pools`**（#3553，作者 Niutopia）：
  - 改前：`/api/panel/pool/stream` 对所有订阅者（含租户）无条件下发 `main_pools`（节点 key、队列深度等全局拓扑）。
  - 改后：只有管理员 / 超管收到 `main_pools` 和新增的 `claude_queue_depth`（只累加 `main_pool === 'anthropic'` 的池的 `queue_depth`）；租户的 `seats` / `codex_seats` 仍按可见范围过滤。
  - 影响提示：`claude_queue_depth` 是顺带新增字段，前端 `mergePoolQueue` 目前会丢掉 SSE 帧里的这个字段，SSE 上暂时没有前端消费者。
  - 已知缺口：手破 4 项全部被拦下。
- **租户缺 `panelUserId` 时失败即拒绝**（#3426，作者 Niutopia）：
  - 改前：请求日志（普通 / 调试 / 统计 / 详情 / 尝试记录）、`/billing`、引导事实、代理池快照、`test-schedule/sync` 直接用 `req.panelUserId`，为空时等于不过滤。
  - 改后：这些路径统一经 `tenantOwnerIdOrSentinel` / `logsOwner` / `panelOwnsKey` 取属主，缺失时用哨兵 `__missing_tenant_id__`，取不到任何行；管理员和有 ID 的租户行为不变。
  - 影响提示：现有会话路径里租户几乎不会缺 `panelUserId`，属纵深防御，生产里基本不可达；`test-schedule/sync` 缺 ID 时真实实现返回 400。
  - 已知缺口：手破 6 项拦下 3 项；存活 3 项：引导事实里的密钥属主过滤、`/billing` 的哨兵、导入代理的 `proxy_owner_required` 守卫（后者对租户不可达，ACL 先拦）。
- **验证**：
  - 验证树为 `origin/dev` `4d9ee7c66e549dee75fb5e345835f319b33a065f`（含 v2.0.119 之前合入的 #3673）再依次合入这 4 个 PR（均无冲突）：`npm run test:ci` 13 个核心文件通过；直接相关 4 个测试文件（`backup-service`、`panel-public-boot`、`panel-tenant-guards`、`pool-scheduler`）合计 68/68；`vms-repo` 的 7 个引用文件与基线逐个对照无新增失败；Web `tsc -b`、`prettier --check` 通过，`vitest run src/features/proxies` 90 个用例通过。
  - 已知的随机性用例：`panel-public-boot.test.mjs` 里 “3-OS machine_profile” 用例的 `cpu_cores >= 8` 断言偶发失败，在不含本批 PR 的基线 dev 上单跑也 2/12 失败，与本批无关，未修。
  - 另有 101 个引用 `panel-routes` / `pool-scheduler` / `proxy-pool` 的测试文件，在更早的验证树上与基线逐文件对照，没有新增失败（dev 之后的新增改动与这 4 个 PR 无文件重叠，未重跑）。
  - 未验证：真实面板里选 50 条以上与 429；真实浏览器剪贴板；历史 `vm.json` 的嵌套形状；真实租户会话的 SSE 帧与缺 ID 请求；`ph24`；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.119 — 2026-12-09 · Rust 网关补齐 Gemini 429 止损及前置拦截日志落库、`gemini_env` 成员对账与虚拟空池返回可重试 503（#3673, #3669）

- **Rust 网关 Gemini 429 止损与 PreDispatchBlock 全链路日志落库**（#3673）：
  - 改前：`scheduler/crates/gateway-upstream/src/unified.rs` 中的 `PreDispatchDecision::Block`（含 Stage 3 `refusal_guard` 10 分钟会话封禁与 Stage 4 策略/蒸馏拦截）及全部 3 处 `record_and_render_gemini_429_stop_loss` 直接返回 `Immediate(400)`，跳过了 `log_sink().enqueue_usage`、`enqueue_attempt`、`enqueue_debug` 与 `emit_sideband_observability`，导致 `edge-nginx` 返回 `400` 且封禁表写入 `gemfp_*` 后 `usage_logs` / `request_attempts` / `request_log_debug` 仍为空白。
  - 改后：新增统一助手 `enqueue_terminal_usage_with_debug` 与 `record_pre_dispatch_block_log`，在 `PreDispatchDecision::Block` 与全部 3 处 429 止损返回前统一写入 `UsageLogRow`、`RequestAttemptRow`（止损保留上游状态与 `final_state = refusal_session`）、`RequestDebugRow`（debug 开启时写入完整包）及旁路观测指标。
  - 验证：基于 `origin/dev`（`1136c1fd1`）通过 `cargo +1.86.0 fmt --check`、`clippy -D warnings`、`cargo +1.86.0 test --workspace --locked`（758/758）、`npm run build:gateway` 与 PR `#3673` GitHub Actions `ci`（`rust` / `changes` / `ci` 全绿）；手破验证临时跳过 `enqueue_terminal_usage_with_debug` 后目标单测真实 FAIL（`left: 1, right: 4` / `left: 0, right: 1`），恢复后 PASS。
- **调度器 `gemini_env` 成员自动对账与内置虚拟空池返回可重试 503**（#3669）：
  - 改前：PG 模式下 `SchedulerRuntime.#loadGeminiEnvs()` 缓存空数组且 `pushTelemetryNow()` / `server.mjs` 未对新上线或重启恢复的 `gemini_env` 节点对账回 Rust `ConfigSnapshot`；Rust `resolve_authorized_pool()` 对所有 0 成员池直接拒绝 `403 PoolUnavailable`；`promoteToLeader()` 沿用 3000ms bootstrap 超时且无退避重试。
  - 改后：取消空数组缓存并在 `#needsGeminiMembersConfigSync()` 命中变更或离线转在线时触发 `syncConfigNow('gemini_env_membership_changed')`，同步刷新 `geminiScheduler.warmEnvironments()`；内置默认虚拟池（`__virtual_*__`）0 成员放行进入调度返回可重试 `503 PoolExhausted`（保留自定义空池 `403 PoolUnavailable`）；`DEFAULT_TIMEOUTS.bootstrap` 提至 `15_000ms` 并为 `activateStandby` `promoteToLeader()` 增加有界指数退避重试。
  - 验证：已合入 `#3669`（`d8d4c295d`）通过 WSL Rust 门禁（`admission_affinity_tests` 43/43）、`scheduler-m3-runtime.test.mjs`（26/26）、`npm run test:ci`（13/13）及手破验证。
- **未验证**：
  - 本地 WSL 未启动 PG18 测试容器（`VM2API_TEST_PG_URL`）的 Node 集成用例与生产 `ph24` 实机拦截落库待本版发布后验证。

## 2.0.118 — 2026-12-09 · 网关透传客户端 Host 头修复 CRAG 兑换券 403 与商城工作台重构（#3666）

- **Rust 网关 `Host` 头透传与兑换前早校验**（#3666）：
  - 改前：`kin-gateway`（`scheduler/crates/gateway-bin/src/proxy.rs`）在转发 HTTP / WebSocket 请求给 Node 控制面时无条件将 `Host` 头改写为 `127.0.0.1:<node_port>`，导致浏览器经公网域名/IP 访问 `POST /api/panel/crag-subscription/redeem` 与 `/api/panel/crag-shop/*` 时被 Node `sameOriginPost()` 拒为 `403 crag_subscription_origin_denied`；同时 `crag-subscription.mjs` 的 `redeem()` 在调用 `validVoucher()` 前即进入 `exclusive({ blockBefore: true })`，非法兑换码也会触发全部槽位排空阻塞。
  - 改后：`proxy_http_streaming` 与 `proxy_websocket_upgrade` 保留客户端原始 `Host` / HTTP/2 `:authority` 请求头，仅在缺失时回退为 `state.node_addr`；`redeem()` 先执行 `validVoucher()` 格式校验再加排他锁。
  - 影响提示：所有经 `kin-gateway` 转发到 Node 控制面的同源 POST 请求均能拿到真实的客户端 `Host`，无需额外反代配置。
- **CRAG 商城与订阅管理界面重构**（#3666）：
  - 改前：兑换券输入框沉在套餐列表底部难以发现，单列卡片松散、页面信息密度偏低，且未映射 `crag_subscription_origin_denied` 错误码。
  - 改后：`HostOverview` / `GeminiHostOverview` 顶部操作台内置横向快速兑换栏（支持一键粘贴并兑换）及紧凑 KPI 概览；`CragCommerce` 桌面端重构为左套餐网格 + 右吸顶结账/优惠码/支付工作台；收紧账单表信息密度并映射 `crag_subscription_origin_denied` 错误提示；保留 `crag-layout.ts` `densityClass` 与价格字号契约。
- **验证**：
  - 本地与 CI：Rust `gateway-bin` 34/34（含新增 `gateway_http_proxy_preserves_client_host_header`）、`clippy -D warnings`、`cargo fmt --check`；Node `crag-subscription*.test.mjs` 与 `npm run test:ci`；Web `src/features/billing/` 13 文件 197/197、`pnpm -C web test:ci` 9 文件 143/143、`typecheck`、`build`；GitHub Actions `ci`（`backend` / `rust` / `web`）全绿。

## 2.0.117 — 2026-12-09 · Rust 网关补齐 Anthropic 与 Google 跨号切换重置及后续轮次持续净化（#3665）

- **Rust 网关 Anthropic 与 Google 跨号切换重置及第 N+1 轮持续净化**（#3665）：
  - 改前：`gateway-upstream` / `gateway-sanitize` / `gateway-platform` 未将 `scheduler-core` 产出的 `sticky_generation > 1` / `reset_generation > 0` 接入持续净化状态（且 `unbind_session_stick_for_node` 误删 `session_latest_stick`），导致切号后第 N+1 轮 `slot_switched` / `needs_signature_strip` 归零、历史旧号内容回流；Anthropic 侧跨轮切号（`attempt == 1`）不剥未知 owner 签名、`official_cc_passthrough` 切号不重置 `session_id`、`passthrough` 模式第 N+1 轮回退原 `session_id`、无 `fingerprint_machine_id` 时不做 `toolu_*` 混淆；Google 侧缺少 `thoughtSignature` 归属追踪、切号未移除 `thought: true` 思考块、`ApiDirect(Gemini)` 切号不剥签名、未发送 `x-craggemini-session-reset: 1` 且未纳入 `reset_generation`、未清理入站关联字段与映射显式工具 ID。
  - 改后：在 `SlotContext` 新增 `session_purified` / `reset_generation`，`unbind_session_stick_for_node` 保留 `session_latest_stick`，`unified.rs` 基于 `sticky_switched || sticky_generation > 1 || reset_generation > 0` 持续置位 `session_purified` / `needs_signature_strip` 并隔离 `SanitizerPrefixCache` key 与 `GeminiCrag` 工具续接绑定；Anthropic 侧移除未知 owner 签名剥离的 `attempt > 1` / `!is_api_direct` 限制、放通切号 `session_id` 重建并在 `passthrough` 模式第 N+1 轮保持净化后 `session_id` / metadata 与账号级 Feistel `toolu_*` 映射；Google 侧新增进程内 `GEMINI_SIG_OWNERS` 归属注册表（覆盖 `GeminiCrag` 与 `ApiDirect(Gemini)`），切号及后续轮次整块移除外账号/未知 owner 的 `thought: true` 与 `thoughtSignature`（保留新账号已验证签名），切号当轮发 `x-craggemini-session-reset: 1` 并将 `reset_generation` 纳入 `conversation_id`，同时清理 `cachedContent` / 会话句柄 / 无效 `previous_response_id` 并按 `gemini:<account_id>` 双向映射显式非合成工具 ID。
  - 验证：WSL Rust 1.86.0 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --workspace --locked`（756 passed, 0 failed）通过，GitHub Actions `rust` 与 `ci` 全绿；手破验证临时将 `session_purified` 退回为 `sticky_switched` 后，经 `FailoverRunner::execute_unified` 的 3 轮切号 E2E 用例在 Turn 3 真实 FAIL，恢复后 PASS。
- **未验证**：
  - OpenAI / Codex 链路未在本次改动范围内；`CRAG` 与 `CRAGGemini` 闭源内核经核对已原生支持 `x-craggemini-session-reset: 1` 与重置会话契约，无需重发闭源二进制；Node/Web 代码未改动；生产 `ph24` 实机部署验证待发版上线后执行。

## 2.0.116 — 2026-12-09 · Codex Responses 流保活改发 `response.in_progress` 事件（#3649，接管 #3522）

- **Codex Responses 流保活**（#3649，接管 #3522，作者 tianbocheng）：
  - 改前：Codex 的流空闲计时器只算 SSE 事件，不算注释行；Responses 流在上游长时间无内容时，网关只发 `: keepalive` 注释，Codex 约 300 秒后断开并整轮重试。
  - 改后：只对“协议 `openai.responses` 且 User-Agent 以 `codex` 开头”的流发不带 `response` 负载的 `response.in_progress` 事件（Node `stream-keepalive.mjs` 与 Rust `gateway-proto` 同口径）；Rust 转换编码器在 SSE / 原生 WS 下输出相应格式的事件，沿用递增的 `sequence_number`，终止后不再发；其它协议与客户端保持原有注释保活。接管新增 1 条用例，钉住转换编码器把入站 User-Agent 传到 Responses 编码器。
  - 影响提示：它不是新事件类型，是重复发送已有的 `response.in_progress` 且不带 `response`；Node 侧也不带 `sequence_number`，可能出现在 `response.created` 之前；冒用 `codex` UA 且强校验事件序列的第三方客户端可能受影响。
  - 已知缺口：没有复现“Codex 忽略该事件、只用它重置空闲计时器”，作者的 320 秒回放用 Rust 编码器导出的固定帧在本地模拟接口上做的，不是完整网关部署；`unified.rs` 原始流 watcher 对 Responses 目前是死代码（该分支只对 Anthropic 入站开放）。手破 10 项全部被拦下。
- **验证**：
  - 验证树为 `origin/dev` `7ff0ac67fc4ff3ce0f2f4bfdac0053118277a2ee` 再合入这个 PR（无冲突，7 个文件 +297/-7）：`cargo fmt --check`、`clippy --workspace -D warnings` 通过，`cargo test --workspace --locked` 750 个通过；`stream-keepalive.test.mjs` 20/20；`npm run test:ci` 13 个核心文件通过。
  - 未验证：完整网关部署上的 Codex 回放；`ph24`；Node 22 容器复跑；Go 未改动。

## 2.0.115 — 2026-12-09 · Rust 推理数据面补齐 Gemini 工具续接折叠、Telegram 账号汇总精简（#3659, #3656）

- **Rust 推理数据面补齐 Gemini 工具续接折叠**（#3659）：
  - 改前：Rust 推理数据面在 `TargetChannel::GeminiCrag` 路线上未解析 `x-kin-provider-result` / `event: kin_provider_result` / `craggeminiMeta` 元数据，也未按 `tool_call_id` / `conversation_id` 关联原会话与父请求，导致 0-token 本地工具排空（`local_tool_drain`）轮次独立写入 `usage_logs` / `request_attempts` / 计费流水，日志中出现 0 调用 / 0 token 噪音记录。
  - 改后：`gateway-store` 新增 `ToolContinuationRecord` 与 `LogSink::merge_tool_continuation`（队列内热路径直接累加父请求 `usage_logs.duration_ms` 并更新/生成 `request_log_debug.hop_meta.tool_continuations`，上限 64 条；已落库回退 PostgreSQL 事务 `SAVEPOINT` 原地合并）；`gateway-platform` 在 `GeminiNativeBuilder::fill` 优先复用 `gemini_continuation_conversation_id` 并抑制 `x-craggemini-session-ephemeral`，`GeminiUpstreamEventDecoder` 解析全部 3 种元数据形态、原生 `modelVersion`（#2435 守卫）与观测到的 `functionCall`；`gateway-upstream` 通过 `GeminiToolContinuationStore`（30m TTL / 2048 LRU）与单真源 `finalize_gemini_tool_continuation` 覆盖 Anthropic / OpenAI Chat / OpenAI Responses / Gemini（含无 `id` `functionResponse`）4 种入站协议的流式与非流式路径，命中本地工具排空时返回 `X-VM2API-Local-Tool-Drain: 1`、折叠入父请求并跳过独立 usage/attempt/billing/live:recent 写入。
  - 验证：WSL Rust 1.86.0 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --workspace --locked`（747 passed, 0 failed）通过；GitHub Actions `rust` 与 `ci` 全绿；手破验证临时关闭 `#2435` `provider_model_version` 守卫后反例单测 `gemini_tool_continuation_negative_guards_never_false_fold` 真实 FAIL，恢复后 PASS。
- **Telegram 账号汇总精简与事件明细隔离**（#3656）：
  - 改前：TG 日报与实时告警均附带全量入池账号明细及全量历史吊销/失效列表；`noise-engine.mjs` 遗漏透传 `issue_accounts`。
  - 改后：`snapshot.mjs` 新增 `formatCompactAccountLabel` 与 `summarizePoolOverviewText`；`templates.mjs` / `notify.mjs` 移除告警内冗余成员明细与非账号告警历史兜底，日报改列「调度池概览」与当日本地时区「今日新增异常」（最多 3 条 + 看板链接）；`noise-engine.mjs` 透传 `issue_accounts` 按事件隔离呈现。
  - 验证：`node --check`、`biome check` 及 5 组通知关联单测 80/80 通过；手破移除 `issue_accounts` 透传后单测真实 FAIL，恢复后 PASS。
- **未验证**：
  - 真实 `ph24` 生产环境与真实 PostgreSQL / CRAGGemini 运行槽端到端实测、真实 Telegram Bot 通道线上发送（等待发版部署后验证）。

## 2.0.114 — 2026-12-09 · 集群直连网关拨号加固、`decryptString` 强制 AES-256-GCM 格式（#3602, #3603）

- **集群直连网关拨号加固**（#3602）：
  - 改前：拨号只检查 pin 非空，指纹用普通字符串相等比较；token / vmId / kind 直接拼进 preface 行，含空白或控制字符会改变行结构；CRLF 结尾的回复会被判成坏回复。
  - 改后：pin 规整（去空白、去冒号、转小写）后必须是 64 位十六进制，否则 `gate_cert_mismatch`；token、vmId、kind 必须是可见 ASCII，preface 整行不超过 512 字节（与网关侧上限一致），否则 `gate_bad_request`；指纹用 `crypto.timingSafeEqual` 比较且要求等长；回复行去掉行尾 CR。现有 pin 的来源是 `X509Certificate(...).fingerprint256` 去冒号小写，与新规则兼容。
  - 影响提示：pin 不是 64 位十六进制、或 token / vmId / kind 含空白或非 ASCII 时，直连被拒绝并走 SSH 回退。
  - 已知缺口：手破 10 项拦下 5 项、存活 5 项（vmId、kind、512 字节上限三条无用例；指纹等长与无法解析指纹两条是被 `timingSafeEqual` 兜住的冗余防线）。
- **`decryptString` 强制 AES-256-GCM 格式**（#3603）：
  - 改前：`enc:v1:` 载荷只按冒号拆三段取值，不检查段数，IV 与 auth tag 长度也不检查（Node 允许较短的 tag，截断的 tag 会削弱认证）。
  - 改后：必须恰好 3 段、IV 12 字节、auth tag 16 字节，并向 `createDecipheriv` 显式传 `authTagLength: 16`；不满足即抛错。写入方核对：Node `encryptString` 写 12 字节 IV 与 16 字节 tag，Rust `encrypt_gate_token` 签名是 `iv: &[u8; 12]` 与 16 字节 tag，Rust 解密侧本来就强制 16 字节 tag。
  - 顺带：`vm-db-sync.test.mjs` 的夹具改走 PG18 路径，合并树上 21/21。
  - 已知缺口：手破 4 项拦下 3 项，`authTagLength` 选项被显式长度检查兜住，是第二道防线；没有拿真实库里的存量密文做解密对账。
- **验证**：
  - 验证树为上一版的验证树再合入这 2 个 PR（无冲突，相对上一版 4 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联文件 0 失败（PG18 + Redis 8）。
  - 未验证：真实 `kin-slot-gate` 拨号；真实库里的 `enc:v1:` 存量密文；`panel-2fa.test.mjs` 在 dev 上因 `sqlite_removed` 整体失败，与本版无关；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.113 — 2026-12-09 · watchdog hold 按 owner 计数、HTTP `Accept-Encoding` 协商对齐 RFC 9110（#3491, #3359）

- **watchdog hold 按 owner 计数**（#3491）：
  - 改前：watchdog 的 `held` 是 `Set<vmId>`，`hold` / `release` 不带 owner，并发的维护操作里先结束的会提前释放另一个还需要的 hold；内核安装在“停止状态落盘失败”时需要继续占着，只有 `panel-routes` 一处绕过。
  - 改后：`held` 改为 `Map<vmId, Set<owner>>`，`release` 只删自己的 owner，集合为空才解除；无 owner 的旧调用落到 `'legacy'`；`slot-maintenance`、`dead-slot-reaper`、`slot-migration`、`slot-recovery`、`kernel-install` 各自带唯一 owner 并在 `finally` 里配对释放；`reviveDownSlots` 跳过正被占用的槽；`kernel-install` 的安全 hold 有自己的 owner。
  - 影响提示：owner 令牌若不配对，watchdog 会一直不重启该 VM；评审时逐处核对过每个 `hold` / `release` 都在 `finally` 里配对。
  - 已知缺口：手破 8 项拦下 5 项、存活 3 项（`kernel-install` 安全 hold 的三个分支：复用已有 owner、向 owner-keyed watchdog 登记、安装时继承 owner，退回旧语义不会出错，但没有用例守着）。
- **HTTP `Accept-Encoding` 协商按 RFC 9110 对齐**（#3359）：q 值只接受 `0(.d+)?` / `1(.0+)?`，非法项跳过（原来接受 `0x1` 等）；`x-gzip` 归一为 `gzip`；显式 `identity` 的 q 高于最佳压缩编码时不压缩；通配符取最大 q；可压缩的响应（含 HEAD、无 `Accept-Encoding`）都带 `Vary: Accept-Encoding`；`clearWebDistCache` 同时清进行中的加载（该函数在 `src/` 里没有调用方，只对测试有意义）。协商失败的退化是“不压缩”，不是报错。已知缺口：手破 7 项拦下 5 项，通配符取最大 q 与“清全部缓存时清进行中加载”无用例。
- **验证**：
  - 验证树为上一版的验证树再合入这 2 个 PR（无冲突，相对上一版 13 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 94 个文件 0 失败（PG18 + Redis 8）。
  - 未验证：`ph24` 与真实集群；并发维护与“停止未落盘”同时发生的真实场景；真实浏览器 / curl 的编码协商；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.112 — 2026-12-09 · 仓储 PG 连接池解析隔离、write-behind 外层事务保存点、PG 读池 worker 驱逐与重生、VM 改名迁移统一调度表、CRAG 商城收据目录可配置（#3327, #3396, #3605, #3319, #3634，接管 #3530）

- **仓储 PG 连接池解析隔离**（#3327）：
  - 改前：account-runtime、daily-session-gate、jev-usage 与三个 refusal 仓储在 `db.engine === 'postgres'` 时直接取进程单例 `getPgPool()`，用独立 schema 的非主库实例，其异步读写会落进主库 schema。
  - 改后：统一经 `resolveRepoPgPool(db, 显式池)`：显式池优先，其次 `db.pgPool`，其次仅当 `db` 是主库时用单例，否则为 `null`；构造函数新增 `{ pgPool }`。主库实例的解析结果与改前相同；另有约 75 行只改折行的格式化。
  - 已知缺口：手破 7 项拦下 2 项、存活 5 项——“使用构造时传入的池”这条路径没有被用例走到（用例走的是 `db.pgPool`）。
- **write-behind 在外层事务内的刷盘**（#3396）：
  - 改前：同步 DB 适配器已在调用方事务中（PgSyncDb）时，仍发裸 `BEGIN` / `COMMIT` / `ROLLBACK`，会提前提交或中止调用方事务。
  - 改后：外层事务内改用保存点（整批一个、每条一个）；进入保存点前失败则放回队列；drain 循环与补排检查 `db` 仍然打开。
  - 已知缺口：手破 7 项拦下 4 项、存活 3 项（进入保存点前失败放回队列、整批失败的丢弃计数、drain 对 `db` 关闭的检查）。
- **PG 读池 worker 驱逐与重生**（#3605）：reader worker 的 `ready:false`、`error`、`exit` 都会把它摘出池并让等待者失败；`claim()` 池不满时按需重生；`pgSyncDb` 或连接池引用变化时重启；调用点原有 try / catch 回退不变。已知缺口：手破 4 项拦下 1 项——`exit` 事件驱逐、幂等驱逐、“就绪需有存活 reader”都没有用例，且 `readers` 是模块私有、worker 只会自己退出，不加测试钩子无法测；没有重生退避。
- **VM 改名迁移统一调度表**（#3319）：
  - 改前：VM 改名只迁移旧表，统一调度器的池成员、粘性绑定、节点惩罚、日会话账本、`active_vm`、`vms` 镜像里仍是旧 id；目标 id 的遗留行会撞 `vm_pool_members` 的全局唯一索引。
  - 改后：同步 `retargetVmId` 与异步 `renameVmIdAsync` 在一个事务内先清目标 id 的遗留行，再迁移旧 id；受影响的池 `config_version` 加 1；PG18 路径同步 `vms` 镜像，失败整体回滚；失效 ApiKeyCache。
  - 影响提示：改名后目标 id 上原有的池成员与节点惩罚会被清掉。Rust 调度器是否仅靠池的 `config_version` 感知变化未核实。
  - 已知缺口：手破 8 项拦下 7 项，`active_vm` 的强制写入无用例。
- **CRAG 商城收据目录可配置**（#3634，接管 #3530，作者 dumplin233）：新增可选环境变量 `VM2API_CRAG_SHOP_RECEIPT_DIR`，可把订单收据密钥放在独立 Linux 卷；未设置时回落到 `dataDir`，属主、权限、符号链接检查不变。解决 Windows Docker Desktop 把数据目录以 `0777` 绑入时创建订单报 `shop_private_storage_unavailable`。手破 3 项全部被拦下。
- **验证**：
  - 验证树为上一版的验证树再合入这 5 个 PR（无冲突，相对上一版 21 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联文件 0 失败（PG18 + Redis 8）。
  - 未验证：`ph24` 与真实数据；真实 PgSyncDb 外层事务、真实 reader worker 崩溃、真实生产库上的 VM 改名；Windows Docker Desktop；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.111 — 2026-12-09 · 无状态 v2 包导入 / 导出加固：平台判定、换号清理与失败回滚、权限归一化、前端拒绝误导入（#3629）

- **#3591 的后续加固**（#3629，15 个文件，集中在 `vm-package.mjs`）：
  - 改前：前后端对缺省 `vm.platform` / `vm.family`、平台别名、两者冲突的判定不一致；`POST /vms/import` 对含顶层 `account` 的 v2 包误取 `body.account` 报 400；严格 `umask 077` 下恢复的指纹与 machine-id 权限过严；`PUT /vms/:id/package` 换号时可能残留旧 `subscriptionType` 与旧身份字段，代理绑定与凭据写入失败缺少整槽回滚；`gemini-host.py` 读取系统文件的字节预算没计入 JSON 键名与转义膨胀；前端把 `vm2api-vm-package` 当 Gemini 账号导入会静默抽出 Refresh Token 并丢弃环境指纹与代理。
  - 改后：平台与家族冲突统一返回 `409 credential_kind_mismatch`；导入按 `isSub2apiAccountExport` 择优提取；恢复的目录与文件显式归一化 `0755` / `0644`；换号判定更严格，写凭据时比对 `org_uuid` 阻断跨组织继承 `subscriptionType`，同步 `vm.profile_reseed_nonce`，`PUT` 失败回滚 `vm.json`、目录、`machine-id`、代理绑定与相关 flag；`gemini-host.py` 按 JSON 编码字节计费，总响应低于 512 KiB；前端显式拒绝 `vm2api-vm-package` 并提示改走“导入 JSON 包”。
  - 影响提示：同一个包里 `vm.platform` 与 `vm.family` 冲突时，导入 / 写包现在返回 409 而不是各处自行判断。
  - 已知缺口：手破 11 项拦下 6 项、存活 5 项（换号的 uuid / org / apikey 互换三条信号没有被分别钉住，用例只在 email 变化时会红；身份根目录 0755、画像文件 0644 的归一化没有用例走到）。
- **验证**：
  - 验证树为上一版的验证树再合入 #3629（无冲突，15 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 112 个文件 0 失败（PG18 + Redis 8）；Web `tsc -b`、`prettier --check` 通过，两个 web 测试文件 20/20；`py_compile` 与两个 Python 对齐脚本通过。
  - 未验证：真实 `gemini-host.py` UDS 守护进程、真实 Docker / KVM 容器、浏览器手工点击、`ph24`；`uid=0` 宿主下的跨 UID `chown` 回滚。

## 2.0.110 — 2026-12-09 · 代理仓库去重与 PG18 列类型归一、Codex 运行时记录秘密剥离与批量顺序（#3619, #3620）

- **`ProxiesRepo` 去重与 PG18 列类型归一**（#3619）：
  - 改前：批量 upsert 对重复 id 不去重、不裁剪空白；`port` / `latency_ms` / `consecutive_failures` 取原值，布尔或空串写进整数列会在 PG18 报类型错；非 PG 回退路径写后不通知缓存。
  - 改后：upsert / 删除前统一 `trim`、按 id 去重排序；新增 `toNullableInt`（空、空串、布尔、非有限数为 `null`，其余取整），`consecutive_failures` 夹到不小于 0；非 PG 引擎写入后通知 `proxies` 表变更。
  - 已知缺口：手破 7 项拦下 2 项、存活 5 项（删除路径裁剪、布尔转空、`consecutive_failures` 夹取两处、回退路径缓存通知均无用例）。
- **`CodexRuntimeRepo` 秘密剥离与批量顺序**（#3620）：
  - 改前：写记录时只剔除顶层秘密键，嵌套对象里的 OAuth token 会原样落库；批量 upsert 同一 vm_id 多条时后来者无条件覆盖；批量逐条写不在事务里；`cleanPct` / `cleanMs` 会把布尔当数字。
  - 改后：`sanitizeJsonValue` 递归剔除秘密键与 `__proto__` / `constructor` / `prototype`，深度上限 12、识别环引用；批量去重只在新记录的 `updated_at` 不早于已有时覆盖；批量写入包在事务里；`cleanPct` / `cleanMs` 把布尔当空。
  - 影响提示：嵌套 JSON 里的秘密键此后不再写进库；已落库的旧数据不做清理。
  - 已知缺口：手破 8 项拦下 6 项，存活的两项是深度上限（无用例）与环引用识别（被深度上限兜住，冗余）。
- **验证**：
  - 验证树为上一版的验证树再合入这 2 个 PR（无冲突，相对上一版 4 个文件）：`node --check` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 3 个文件 0 失败（PG18 + Redis 8）。`biome format` 报 `codex-credential-state.test.mjs` 第 172 行 `//` 前多一个空格 1 处，是 2026-11-26 的既有格式问题，`origin/dev` 同样报，不是本版改动。
  - 未验证：`ph24` 与真实数据；真实 PG18 的 `proxies` 批量 upsert；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.109 — 2026-12-09 · amd64 Go helper 载荷重钉：`kin-worker`、`kin-egress`、`kin-slot-gate`（#3624）

- **载荷重钉**（#3624）：
  - 改前：amd64 控制面镜像里的三个 Go helper 来自 `payload-2026.12.07-cli-node-2.1.337-ssot`，v2.0.106 里 `worker/` 的四个加固 PR（#3336、#3355、#3394、#3415）只进了源码与 ARM64 镜像，不进 amd64 线上二进制。
  - 改后：`deploy/payload.json` 钉到新的 prerelease `payload-2026.12.09-worker-hardening`（13 个资产，未覆写任何旧资产），三个二进制从 `dev` `d6372d294`（v2.0.106 线）重新构建，其余 9 个资产从旧 release 逐字节继承；`crag_release`、`crag_debian13_release` 不变，零密钥轮换。
  - 影响提示：`kin-egress` 对上游 DNS 应答增加校验——上游返回 SERVFAIL / REFUSED、事务 ID 不一致、缺 QR 位时换下一个上游，全部失败才返回错误；`kin-worker` / `kin-egress` 的其它变化见 v2.0.106。
  - 已知缺口：新二进制没有在 `ph24` 或真实槽位上运行过，只做了 `--help` 启动、两次构建 sha 一致、从公开地址下载比对 sha、与 `SHA256SUMS` 逐项比对；`install-payload` / `kernel-catalog` 测试不校验二进制摘要（手破改一位仍全绿），摘要正确性靠上述比对。
  - 回退：`payload.json` 改回 `payload-2026.12.07-cli-node-2.1.337-ssot` 与旧三个摘要即可。
- **验证**：构建配方与旧钉选同形（三个产物大小相差 0.07%–0.13%）；字符串探针确认新代码进了产物；`install-payload`、`kernel-catalog` 55/55。未验证：`ph24`、真实槽位、ARM64、`fetch-payload --check` 全量。

## 2.0.108 — 2026-12-09 · 前端展示修复：凭证生命周期卡片、替换槽位候选打分、通知效率面板不可用列、Gemini 配置面板库存查询、概览 Google 主池计数、池成员页额度与草稿（#3609, #3610, #3611, #3615, #3616, #3487）

- **本版全部是前端（`web/`）改动，不涉及后端与 Rust。**
- **凭证生命周期卡片**（#3609）：当前生命周期为空且最近一条历史是 `revoked` / `banned` 时，把它提升为卡片主体并从历史列表去掉，标题随之变为“上一个凭证全生命周期”；请求数为 0 或均值不大于 0 时不再显示“均值 0ms”，TTFT 不大于 0 时不显示 TTFT。已知缺口：手破 4 项拦下 1 项、存活 3 项（`banned` 提升、历史去重、TTFT 为 0 各无用例）。
- **替换槽位候选打分**（#3610）：加分条件由 `schedule_state === 'on'` 改为“可用且不是受限调度”，受限（沉底）的槽位不再因为开着而被优先选作替换。已知缺口：手破 2 项拦下 1 项，“要求可用”一条无用例。
- **通知效率面板“不可用”列**（#3611）：后端没给 `unavailable` 时的兜底只用 `invalid`，空位（`no_token`）不再被重复计入。手破 1 项被拦下。
- **Gemini 配置面板库存查询**（#3615）：改用共享的 `geminiInventoryOptions()`，不再自己拼会 404 的 `/environments` 路径。手破 1 项被拦下。
- **概览 Google 主池计数**（#3616）：管理员（`admin` / `super`）拉取 Gemini 库存并把环境计入主池分母，非管理员不变；管理员概览页多一个库存请求。已知缺口：手破 4 项拦下 1 项，管理员闸（非管理员不查询、不计入、`super` 算管理员）三个反例都没有用例。
- **池成员页**（#3487）：成员与 VM 额度按“0–1 比例 ×100、大于 1 原样”换算；有未保存改动且仍是同一个池时，后台刷新不再覆盖成员草稿；“不可用”判断统一为 `enabled === false` 或 `availability_state === 'unavailable'`，缺该字段时回落 `!healthy`。与 #3586 配合时，大于 1 的百分数原样保留，不会二次换算；0–1 之间的百分数（如 0.5%）仍会被当比例，这个歧义与后端同名换算函数一致。已知缺口：手破 5 项拦下 3 项，`enabled=false` 与健康回落无用例。
- **验证**：
  - 验证树为上一版的验证树再合入这 6 个 PR（无冲突，相对上一版 12 个 web 文件）：`npm run test:ci` 13 个核心文件通过；Web `tsc -b`、`prettier --check` 通过；六个改动的 web 测试文件 34/34。
  - 未验证：浏览器渲染与 E2E；管理员与非管理员账号的真实对比；`ph24`；后端与 Rust 未改动。

## 2.0.107 — 2026-12-09 · 集群 tar 打包与 SocketRelay 加固、Gemini 环境归属错误传播与缓存通知、调度快照 L2 回写守卫、凭据生命周期时间窗口与 KPI、池实时面板排队深度与名次（#3601, #3604, #3598, #3606, #3596, #3597）

- **集群 `tarStream` 加固**（#3601）：
  - 改前：tar 头部 mode 不掩掉文件类型位；空串 `body` 被当作没有 body；字符串 `body` 按字符数算长度；按 `src` 读文件时不限制在头部声明的 size 内，文件在统计后变长或变短会让 tar 流错位。
  - 改后：mode 只取低 12 位；`body` 仅在 `undefined` / `null` 时视为没有，字符串按 UTF-8 转字节；读 `src` 最多产出头部声明的 size，变短则补零。
  - 已知缺口：手破 4 项拦下 1 项、存活 3 项（mode 掩码、按 size 截断、补零都没有用例）。
- **集群 `SocketRelay` 加固**（#3604）：记录绑定后的 inode，`alive()` 要求路径上是套接字且 inode 一致；停止时若路径上已是后继者的新 inode 则不删除；目录强制 `0700`，监听期间 umask 为 `0o077`。已知缺口：手破 6 项全部存活——新增用例在旧代码上会失败，但没有逐项钉住这些行为（停止时的 inode 守卫分支在用例里没有被真正走到）。
- **`GeminiOwnersRepo` 错误传播与缓存通知**（#3598）：
  - 改前：读方法的 `catch` 一律吞掉错误返回 `null` / 空，数据库真实故障被当成“没有 owner”；`set` / `remove` 不通知实体缓存。
  - 改后：只有缺表（PG `42P01` 或消息含 `no such table` / `does not exist`）才容忍，其它错误向上抛；`set`（含空 owner 触发的删除）与 `remove` 确有改动时通知 `gemini_environment_owners` 缓存。
  - 影响提示：数据库出现非缺表错误时归属查询会抛异常，不再静默当作无 owner。
  - 已知缺口：手破 4 项拦下 1 项、存活 3 项（`42P01` 单独识别、空 owner 删除的通知、`get` 的错误传播）。
- **`SchedulerSnapshotCache` L2 回写守卫**（#3606）：回写前与读 Redis revision 之后各核对一次本地 revision，期望的远端 revision 与当前不一致就放弃回写；只有已订阅失效频道时才累加 `_selfInvalidations`，避免计数漂移。已知缺口：手破 4 项拦下 2 项，两个本地 revision 守卫互为冗余，用例没有区分。
- **凭据生命周期时间窗口与 KPI**（#3596）：新增 `time_field=active`，窗口内与生命周期区间有重叠的都保留（窗口前载入、仍存活的不再被漏掉），数据库查询与内存追踪器回退一致；页面一律使用它；KPI “注销 / 卸载 / 停用”把 `disabled` 计入；选了 provider 过滤时概览里其它 provider 的卡片不再显示。手破 5 项拦下 4 项，存活 1 项（provider 卡片过滤无用例）。
- **池实时面板排队深度与名次**（#3597）：排队数不再把池级排队按 VM 行数重复累加，拆成“分组池排队 / 默认池排队”；名次徽标显示 `rank + 1`，`rank === 0` 才是下一位（Rust 调度器的 `rank` 是 0 起点）。手破 3 项全部被拦下。
- **验证**：
  - 验证树为上一版的验证树再合入这 6 个 PR（无冲突，相对上一版 17 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 18 个文件 0 失败（PG18 + Redis 8）；Web `tsc -b`、`prettier --check` 通过，两个改动的 web 测试文件 9/9。
  - 未验证：`ph24` 与真实数据；浏览器 E2E；真实集群的 relay 热替换与 tar 推送；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.106 — 2026-12-09 · worker 加固：代理握手期限与 OAuth 刷新 singleflight、凭据类型切换清理与上游 DNS 应答校验、CONNECT 目标校验与证书与连接排空、配置去空白与 SIGHUP（#3336, #3355, #3394, #3415）

- **本版只改 `worker/` 的 Go 源码，不重钉载荷**：amd64 控制面镜像里的 `kin-worker`、`kin-egress`、`kin-slot-gate` 来自 `deploy/payload.json` 钉选，所以这些修复要等随后重钉载荷的版本才进入 amd64 线上二进制；ARM64 控制面镜像（`deploy/Dockerfile.arm64-control`）从源码构建，随本版即带上。
- **代理握手期限、OAuth 刷新 singleflight、HTTP 客户端超时**（#3336）：
  - 改前：握手总期限不取拨号超时与 ctx 期限中较早者；OAuth 刷新 singleflight 在首个等待者取消时连带取消后续等待者的刷新；OAuth 与 refuse 的 HTTP 客户端没有设置 `http.Client.Timeout`。
  - 改后：握手期限取 `min(拨号超时, ctx 期限)`，代理 scheme 大小写不敏感；仍有等待者时刷新不被首个等待者的取消打断，最后一个等待者离开才取消；强制刷新的调用者加入未强制的在途刷新时，等它结束后再强制一次；两类客户端设置 `Timeout`。
  - 手破 5 项全部被拦下。
- **凭据类型切换清理、授权回调 `state` 校验、上游 DNS 应答校验**（#3355）：
  - 改前：写凭据时 `anthropicApiKey` 与 OAuth 块互相残留；授权回调不核对 `state`；上游 DNS 应答不校验 QR 位、事务 ID、rcode，SERVFAIL / REFUSED 被当正常应答转给客户端并缓存；后台刷新不触发应答观测。
  - 改后：按文档类型读写对应块并清理另一块，世代号取两层最大值；`state` 不一致返回 `authorize_state_mismatch`，`session_key` 含空白或 `;=`、全零 `org_uuid` 被拒；上游应答需 QR 位置位、事务 ID 一致、rcode 不是 SERVFAIL / REFUSED，否则换下一个上游，TCP 长度前缀下限改为 12；后台刷新写缓存后调用 `observeDNS`。
  - 影响提示：上游返回 SERVFAIL / REFUSED 时 egress 换下一个上游，全部失败才返回错误。
  - 已知缺口：手破 12 项拦下 8 项、存活 4 项（`anthropicApiKey` 块的类型限定、旧蛇形键 `access_token` 清理、QR 位校验、后台刷新观测各无用例）。
- **CONNECT 目标校验、域名表驱逐、slotgate 证书与连接排空**（#3394）：
  - 改前：CONNECT 目标含控制字符或空白时会被写进请求行；域名表按最早过期驱逐，高共享 CDN IP 会被短 TTL 子域名提前挤掉；缓存证书不核对有效期，取消时不关闭在途连接；`truncate` 可能切在 UTF-8 字符中间。
  - 改后：`validateConnectTarget` 拒绝控制字符 / 空白 / 空 host / 空 port；驱逐按 IP 下所有域名的最大过期时间，同时间按 IP 字典序决胜；缓存证书须在有效期内，写盘 `Sync`；slotgate 登记在途连接（含上游连接），取消时关闭；`truncate` 按字符边界。
  - 已知缺口：手破 9 项拦下 4 项、存活 5 项（驱逐同时间决胜、缓存证书生效起点、上游连接取消时关闭无用例；另两项是冗余防线）。
- **配置去空白、代理端口范围、无 `--config` 的 SIGHUP、guard-probe 免配置、UTF-8 截断**（#3415）：配置字段统一去首尾空白；`proxy_url` 端口须在 1–65535；`kin-egress` 不带 `--config` 时也拦住 SIGHUP（无路径时忽略）；guard-probe 不再要求 `--config`；OAuth 响应截断丢弃不完整 UTF-8 尾部并替换非法字节；新增三个可选的字节上限环境变量（默认 0，沿用内置默认）。手破 6 项全部被拦下。
- **验证**：
  - 验证树为 `origin/dev`（`6e2201fa8`）再合入这 4 个 PR（无冲突，`worker/` 25 个文件）；批次 1–4 不涉及 `worker/`：`gofmt -l worker`、`node scripts/check-gofmt.mjs`、`go vet ./...` 通过；`go test -race -count=1 ./...` 除基线的 `TestServeDNSAcceptsPacketsLargerThan4096`（WSL UDP 回环 1472 字节上限）外全部通过，加 `-skip` 后 `internal/egress` 通过。
  - 未验证：重钉后的二进制；真实代理握手与真实 OAuth 端点；真实上游 SERVFAIL；`ph24`；ARM64 烟测。

## 2.0.105 — 2026-12-09 · Rust 调度器 `pool_exhausted` 错误归类为本地 `pool_unavailable`、包导入与重建默认槽位权重对齐为 10、Gemini 零 token 本地工具排空轮响应头（#3529, #3552, #3600，接管 #3453）

- **Rust 调度器池耗尽错误归类**（#3529）：
  - 改前：Rust `kin-scheduler` 池耗尽时发 `503 pool_exhausted`（消息 `no eligible available node in pool`），`errors.mjs` 只认旧的 `account_pool_exhausted` / `api_pool_exhausted` 与 `no eligible ... accounts remain`，所以这个码被原样透传给客户端。
  - 改后：`POOL_UNAVAILABLE_CODES` 与 `STRICT_LOCAL_GATEWAY_CODES` 各加 `pool_exhausted`；`classify503Subcategory` 的码规则与消息正则同步扩展。客户端遇到池耗尽时看到本地的 `503 pool_unavailable`。
  - 影响提示：依赖原码 `pool_exhausted` 做判断的下游需要同步。
  - 手破 4 项全部被拦下。
- **包导入与重建的默认槽位权重**（#3552）：#3032 已把默认权重统一为 10，但 `vm-package.mjs`（导出缺省与导入新建）和 `vm-recreate.mjs`（`buildRecreatedVmRecord`）仍回退到 1，无显式权重的槽位经导入或重建后被降权。现在缺失、`null`、空串或非数字都回退 10，显式权重（含 1）原样保留。影响提示：此后导入、重建出的无权重槽位权重由 1 变 10；库里已有的权重为 1 的槽位不迁移。手破 4 项全部被拦下。
- **Gemini 零 token 本地工具排空轮响应头**（#3600，接管 #3453，作者 Niutopia）：
  - 改前：Antigravity 多轮本地工具续接里零 token 的排空轮对下游返回普通 `200` 且 usage 全 0，Sub2API 等下游会记成 `$0 / ↓0` 的噪声行（#3251）。
  - 改后：排空轮响应头带 `X-VM2API-Local-Tool-Drain: 1`（SSE 与 JSON 都在头发出前设置）；触发源为 `x-kin-provider-result` 头、`kin_provider_result` SSE 帧、流 `meta` 帧；重试 / 故障转移、正常计费轮、提交前出错时清除。接管时解决了与 #3551 的测试追加冲突，并在同一用例里追加 3 轮覆盖响应头触发、SSE 帧触发与出错路径。
  - 影响提示：这是新增响应头，下游不识别时行为不变。
  - 已知缺口：手破 11 项拦下 4 项、存活 7 项——其中 5 项为冗余防线或等价变异，2 项（convert 模式的 `consumeStreamResponse` 触发点）没有用例。
- **验证**：
  - 验证树为上一版的验证树再合入这 3 个 PR（无冲突，相对上一版 9 个源码 / 测试文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 60 个文件 0 失败（PG18 + Redis 8）；`errors-map`、`vm-package`、`vm-recreate`、`gemini-scheduling-status` 合计 124/124。
  - 未验证：`ph24` 与真实数据；真实调度器池耗尽与真实 Sub2API 联调；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.104 — 2026-12-09 · PG 迁移运行器加固与重复版本前缀检测、SQL 写表检测分词器重写、设置与请求尝试仓库归一化，池成员配额百分比、Gemini 面板配额闸与统计页会话 LIVE 展示修复（#3578, #3579, #3589, #3563, #3586, #3588, #3585）

- **PG 迁移运行器加固**（#3578）：
  - 改前：重试连接失败时拿到的 client 不销毁；获取咨询锁失败后仍调用解锁；两个迁移文件版本前缀相同时第二个被静默跳过；重试间隔不可注入。
  - 改后：连接探测失败时 `client.release(true)`；只在确实持锁时才解锁；新增 `listPgMigrationFiles`，同一版本前缀出现两个文件即抛错（启动失败）；`applyPgMigrations` 新增 `baseDelayMs` 选项。
  - 影响提示：`dev` 当前没有重复前缀；此后带重复前缀的迁移一旦合入，控制面会启动失败而不是静默漏掉迁移。目前 #3269、#3557、#2997 三个未合 PR 同用 `029`，须按 `029` / `030` / `031` 的顺序重命名后再合。
  - 已知缺口：手破 4 项拦下 3 项，存活 1 项——`baseDelayMs` 透传没有用例。
- **`SettingsRepo` 归一化与按 key 失效**（#3579）：`set(key, undefined)` 原来把 `undefined` 写进 NOT NULL 列而报错，现在按 `null` 存储；非缓存读取与返回值都改为克隆；写入后按 key 调用 `entity.invalidateSetting`（该方法已存在，key 为空时退回整表失效）；缓存运行时不存在时直接读库。影响提示：`set(k, undefined)` 由抛错变为静默存 `null`。已知缺口：手破 2 项拦下 1 项，存活 1 项——非缓存读取的克隆没有用例。
- **`RequestAttemptsRepo` PG18 整数归一化与冲突合并**（#3589）：新增 `normalizeAttemptInt`（空/非数字为 `null`，毫秒类字段负数夹到 0），读写都经它；同步 `insert` 增加 `ON CONFLICT (request_id, attempt_no) DO UPDATE` 并逐列 `COALESCE(新值, 旧值)`；`begin()` / `complete()` 对缺失 `requestId` 或非数值 `attempt_no` 返回 `null`。影响提示：`record()` 在 `wait_ms` 缺省时原来写 `0`，现在写 `NULL`。真正写 `request_attempts` 的主路径在 Rust 一侧，本 PR 只影响 Node 侧仓库。已知缺口：手破 2 项全部存活（`wait_ms` 非负夹取、`begin()` 空 `attempt_no`）。
- **`detectMutatedTables` 改为分词器实现**（#3563）：旧的三条正则会把 `SET`、`SKIP`、`public` 当成表名，对注释、带引号标识符、美元引用不可靠，也不识别 `TRUNCATE`；新实现跳过 `--` 与可嵌套的 `/* */` 注释、`E''`/`B''`/`X''` 字符串与美元引用，识别带引号标识符并补 `TRUNCATE`。因为它是每次同步写后缓存失效的热路径，额外做了差分检查：从 `src` 抽出 330 条写操作 SQL，旧、新实现 269 条一致，其余 61 条的差别全部是旧实现多报的假表名，新实现没有漏掉任何真实表。已知缺口：手破 3 项拦下 2 项，存活 1 项（关键字排除集中的 `set` 条目对用例无影响）；单次调用比旧实现慢，量级为数十微秒。
- **调度池成员配额百分比与 `/scheduler/explain` 元数据**（#3586）：成员的 `quota_util_5h_pct` / `quota_util_7d_pct` 原来直接取 0–1 比例，界面按 `{n}%` 渲染，0.42 显示成“0.42%”；改用已有的 `toPercentUsed`；explain 的 `order` 项新增 `member_role`、`restricted`、`restrict_reasons`，`excluded` 项新增 `name`。手破 2 项全部被拦下。
- **Gemini 面板配额闸与 Rust 对齐**（#3588）：`partial`（部分模型耗尽）不再设置节点级 `quota_gate_reached`，只有 `exhausted` 才设置，与 Rust 调度器“全部模型耗尽才拦节点”的规则一致；只影响面板展示。手破 1 项被拦下。
- **统计页进行中的会话显示 LIVE**（#3585）：`sessionDisplay` 在会话带 `in_progress === true`，或 `inflight_count > 0` 且 `in_progress` 不是 `false` 时显示 LIVE；其余沿用原规则。手破 1 项被拦下。
- **验证**：
  - 验证树为上一版的验证树再合入这 7 个 PR（无冲突，相对上一版 14 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 69 个文件 0 失败（PG18 + Redis 8）；Web `tsc -b`、`prettier --check` 通过，`stats-format.test.ts` 13/13；`bg-migration-guard` 39/39、`pg-sql-compat` 13/13、`settings-entity-cache-shape` 5/5、`pool-runtime-repos` 7/7、`scheduler-pools-inherited-codex-quota` 5/5、`gemini-panel-atomic` 15/15。
  - 未验证：`ph24` 与真实数据；浏览器 E2E；Node 22 容器复跑；Rust 与 Go 未改动。

## 2.0.103 — 2026-12-09 · PG18 数据层小修：粘性绑定按条件精确删除、备份数值列归一化、通知事件首次出现时间保留、拒绝证据清理加固、VM 记录解码补列（#3564, #3565, #3577, #3590, #3363）

- **`VmsRepo._decode` 补 `owner_user_id` 与 `origin`**（#3564）：这两列写入时已落库，但同步与异步读取的解码没带出；补上后租户归属与来源在读取侧可见。手破 2 项全部被拦下。
- **`StickyRepo.removeByAccount` 不再误删空列的粘性绑定**（#3565）：
  - 改前：只传 `vmId` 或只传 `accountId` 时，缺省一侧回退成空串后执行 `DELETE ... WHERE account_id = ? OR vm_id = ?`，会连带删掉 `account_id = ''` 或 `vm_id = ''` 的无关行。
  - 改后：按传入条件分别用 `account_id = ?`、`vm_id = ?` 或两者 `OR`，ID 先 `trim`；`removeByAccountAsync`、`removeByFilterAsync` 同步改写并对 `LIKE` 做 `% _ \` 转义。
  - 说明：`removeByAccountAsync` 与 `removeByFilterAsync` 在 dev 上没有调用方，实际生效的是同步 `removeByAccount`（`sticky-router.mjs` 调用）。
  - 已知缺口：手破 2 项拦下 1 项，存活 1 项——ID 的 `trim` 没有用例。
- **`BackupRepo` 的 `size_bytes` / `db_bytes` 写入前归一化**（#3577）：小数或空串写入 PG BIGINT 会报 `22P02`，改为空/非有限数存 `null`、其余取整。`pg-pool.mjs` 已为 INT8 配置类型解析器，读取侧归一化是冗余的，真正起作用的是写入侧。已知缺口：手破 3 项拦下 1 项（异步写入），存活 2 项（读取侧冗余；同步写入路径没有触发 `22P02` 的用例）。
- **`NotifyAuditRepo` 保留事件首次出现时间并拒绝空白指纹**（#3590）：冲突更新原先写 `excluded.first_seen_at`，调用方不显式传值时每次 upsert 都会把首次出现时间刷成“现在”，空白指纹会被存成字符串 `'undefined'`；改为 `COALESCE(显式值, 已有值)`，指纹先 `trim`，`last_sent_value` / `sent_count` 做有限数与取整归一化。已知缺口：手破 2 项拦下 1 项，存活 1 项——同步 upsert 的空白指纹守卫没有用例。
- **拒绝证据清理加固**（#3363）：`attempts_json` 只在以 `[` 开头时展开，`attempt_no` / `id` 先用正则判断再转 `bigint`，子查询排除空串 `request_id`，部分表的回退路径把被钉住的证据并入保留集合。`evidence_files.request_id` 在迁移 023 里已是 `NOT NULL`，所以 PR 描述里的“NULL 毒化 `NOT IN`”在 PG 上不会发生，这是防御性加固。已知缺口：手破 2 项拦下 1 项，存活 1 项——非数字 `attempt_no` 没有用例。
- **验证**：
  - 验证树为上一版的验证树再合入这 5 个 PR（无冲突，相对上一版 9 个文件）：`node --check` + `biome format` 通过；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 11 个文件 0 失败（PG18 + Redis 8）；`backup-service` 17/17、`notify` 56/56、`pg-redis-cache-e2e` 6 通过 1 跳过、`refusal-evidence-logs` 9/9。
  - 未验证：`ph24` 真实数据；Node 22 容器复跑；Rust、Web、Go 未改动。

## 2.0.102 — 2026-12-09 · Gemini 提示词规整热修、错误类型保留与本机 socket 重置故障转移，池等待上限对齐面板，修复网关 e2e 缓存预置竞态（#3545, #3543, #3551, #3484, #3477）

- **修复默认 `contents` 放置下 Responses 数组 `input` 请求的 `ReferenceError`**（#3545）：
  - 改前：`insertAttachedPromptIntoTurn1` 调用的 `isRespOutputType` 只是 `canonicalizeInboundForAntigravity` 里的局部常量，默认 `craggemini_system_placement=contents`（#3523）下，带数组 `input` 的 Responses 请求会在该函数外抛 `ReferenceError`，被映射成 503→429。
  - 改后：`isRespCallType` / `isRespOutputType` 提到模块级，Turn-1 停止集合由 4 种调用类型扩为 7 种（新增 `shell_call`、`apply_patch_call`、`tool_search_call` 及对应输出）。
  - 已知缺口：手破 3 项全部存活——新增的 3 种调用类型没有各自的单规则反例用例；主修复（不再抛错）已被用例拦住。
- **内部 503→429 改写时保留 `overloaded_error` 类型**（#3543）：
  - 改前：`publicError()` 把本地过载 503 改写为 429 时，`mapped.body.error.type` 已是 `overloaded_error`，但 `routes.mjs` 重新封装协议错误体的 4 个出口没有把它传给 `formatGeminiProtocolError` 的类型参数，非 Gemini 协议（Anthropic / OpenAI Chat / Responses）的 `error.type` 退回泛化类型。
  - 改后：`formatGeminiProtocolError` / `formatGeminiProtocolStreamError` 新增可选第 6 参数 `errorType`，4 个出口透传；状态码与响应体不变，Google 原生输出不变。
  - 影响提示：这类场景下客户端看到的 `error.type` 变为 `overloaded_error`。
  - 手破 3 项全部被拦下。
- **本机 socket 重置按桥断开处理并为单账号临时会话重试一次**（#3551）：
  - 改前：预提交阶段无状态码、无响应体的原始 `ECONNRESET` / `EPIPE` 被当成上游故障，账号被记惩罚，单账号池直接失败。
  - 改后：`localSocketResetFailure` 把这类错误改写为 502 `gemini_inference_failed` + `bridgeDisconnected`，`attemptUpstreamStatus` 记 `null`，跨账号故障转移不扣惩罚；无管理员钉选、无其他可切换账号、未输出内容、会话为临时、最多一次、未超预算时，做一次同账号重试；带 HTTP 状态或响应体的重置不改写。
  - 影响提示：单账号临时会话遇到本机 socket 重置会多一次同账号重试。
  - 已知缺口：手破 7 项拦下 2 项，存活 5 项——重试的 5 个防护条件（临时会话、次数上限、无其他账号、未输出内容、上游状态记 `null`）没有各自的单规则反例用例。
- **池等待超时上限对齐面板的 5 分钟**（#3484）：`pool-scheduler.mjs` 的 `WAIT_TIMEOUT_MAX_MS` 由 120000 改为 300000，与面板 `SESSION_QUEUE_TIMEOUT_MAX_MS` 一致，此前设置超过 2 分钟会被静默截断；手破 2 项全部被拦下。
- **修复网关 e2e 认证缓存失效用例的预置竞态**（#3477，仅测试）：计费刷盘会让认证条目失效、L1 TTL 也可能在数据库断言期间过期，用例偶发 `invalidated:0`；在发起 UDS 失效请求前重新预置一次认证条目。
- **验证**：
  - 在 `origin/dev` `91a85bb44` 上合入这 5 个 PR 的合并树（无冲突，10 个文件）：`node --check` + `biome format`、`cargo +1.86.0 fmt --check` 通过；`cargo +1.86.0 test -p gateway-bin --test e2e_gateway_integration` 19/19；`npm run test:ci` 13 个核心文件通过；`impact-tests` 关联 59 个文件 0 失败（PG18 + Redis 8）。`gemini-system-prompt` 23/23、`gemini-convert` 73/73、`gemini-scheduling-status` 33/33、`pool-scheduler` 16/16。
  - 未验证：`ph24` 与真实 Gemini 流量；Node 22 容器复跑；Web 与 Go `worker/` 未改动。

## 2.0.101 — 2026-12-09 · 无状态 v2/Gemini 完整 JSON 包导入导出、CodeBuddy 缓存与会话 TTL 固定、健康探测默认缓存与实时开关、SOCKS5 域名 DoH 回落及源码升级运维态/OS 资产同步修复（#3501, #3566, #3574, #3457, #3555, #3591）

- **无状态 v2 与 Gemini 完整 JSON 槽位包导出/导入**（#3591）：
  - 改前：面板与外部集成 API 仅支持 v1 槽位包，缺少 Anthropic/Codex/Gemini 统一的无状态 v2 完整 JSON 包导出导入能力；Gemini 缺少 `GET /gemini/environments/:id/package` 与 `POST /gemini/package`；外部集成缺少只导不出的 `POST /api/integration/v1/vms/package` 与 `POST /api/integration/v1/gemini/package`。
  - 改后：`vm-package.mjs`、`slot-machine-profile.mjs`、`unified-identity.mjs`、`sub2api-account.mjs`、`oauth-credentials.mjs` 支持 Docker/KVM Anthropic、宿主机 Codex 与 Gemini 的无状态 v2 导出（剥离 `vm.id` / `slot_code` / `proxy.id` / `env_id` / `seed_id`，保留完整指纹与凭证/代理/订阅元数据）与顺序建槽导入（兼容 v1 读取），跨机导入按目标 pepper 重绑 `account_key`；对 `computer_files` 路径段/深度/大小（64 KiB）、`os_family` 白名单、回环/`local` 代理、`GEMINI_API_KEY_RE` 等执行 fail-closed 校验；支持 `proxy_id` 覆盖、内联 SOCKS5/HTTP 代理与 `auto_allocate_proxy`，失败自动回滚代理与 `computerDir`。面板与集成路由补齐导出（仅 admin/master，`Cache-Control: no-store`、`X-Content-Type-Options: nosniff`，跨平台/Gemini PUT 覆写返回 409）与导入（外部集成仅开放导入并校验 `vms:write` + `credentials:write`，内联代理追加 `proxies:write`），同步更新 `scripts/gemini-host.py`、Web 面板导入/槽位弹窗与 API 文档。
  - 影响提示：外部集成 API 刻意不开放明文包导出；`PUT /vms/:id/package` 跨平台或对 Gemini 槽位覆写返回 `409`。
- **修复 CodeBuddy `system[0]`/`1h` 缓存丢失、顶层 `body.cache_control` 透传与会话缓存 TTL 固定**（#3555）：
  - 改前：`gateway-proto` 未识别 CodeBuddy/WorkBuddy 克隆特征，误将携带官方环境片段的 CodeBuddy `system[0]` 当作官方 CC 模板丢弃；CC 2.1.328+ 顶层 `body.cache_control` 未计入 `has_client_cache_marks`，`cc_native`/`api_direct` 出站丢失且未挂 `extended-cache-ttl-2025-04-11` beta；`ConversationCacheTtlPin` 未在运行时接线，`default_ttl == FiveMin` 且 `emit_fixed_system_on_crag: false` 时未将入站 `1h` 断点降级为 `5m`。
  - 改后：`inbound.rs` 新增 `CLONE_CODEBUDDY_1..3` 与 `UA_CODEBUDDY_RE`，`wire/anthropic.rs` 为 `is_official_environment_block` 增加克隆签名守卫与 UA 检测，Node `official-cc-verifier.mjs` 同步；`invariants.rs` 计入顶层 `extra_fields["cache_control"]`，`cc_native.rs` / `api_direct.rs` 透传并整流顶层 `cache_control`（≤4 断点预算、单调 TTL、5m 上限、`scope` 清洗与 beta 挂载）；`failover.rs` 新增 `ConversationCacheTtlPin` 与 `resolve_and_pin_cache_ttl` SSOT 并接线 `unified.rs` 出站与计费 `effective_cache_ttl`。
- **健康探测默认缓存与正交实时探测开关**（#3457）：
  - 改前：`routing.health_probe` 仅对开启主动探测且有实时快照的模型回放缓存，短词仅 5 个且无内置默认返回值；Rust `kin-gateway` 未接入 `health_probe`。
  - 改后：新增正交开关 `cache_default.enabled`（出厂默认 `false`）与 `realtime_probe`（默认 `true`）；扩充短词并新增 `match.instructional_probes`；Node 与 Rust `gateway-proto/src/health_probe.rs` 共享 `test/fixtures/health-probe-contract.json` 覆盖全 5 协议 JSON/SSE/WS；Web 设置页「探测」新增配置卡片与一键纯默认模式。
- **SOCKS5 拒 IP CONNECT 场景追加域名 DoH 回落**（#3501）：
  - 改前：`proxy-core`、`worker/internal/egress` 与 Node `src/lib/vm/egress.mjs` 默认 DNS 上游仅含纯 IP，遇拒 IP CONNECT 的 SOCKS5 出口会返回 `SERVFAIL`。
  - 改后：三处镜像统一在原 4 个纯 IP 上游尾部追加 `https://cloudflare-dns.com/dns-query` 与 `https://dns.google/dns-query` 作为回落，保留原 IP 上游顺序。
  - 已知缺口：本次未重钉 `deploy/payload.json` 中的 amd64 `kin-egress` 产物（默认 Rust 出口 `kin-proxy` 随控制面镜像直接生效；Go 源码与 ARM64 构建同步生效）。
- **源码升级保留运维态配置与 `origin` 远端 URL**（#3566，接管 #3275，保留社区作者 `DNAlec` 提交 `a207ad1a9`）：
  - 改前：源码升级去掉 `git checkout -f` 后，本地改过 `routing.json` / `intercept-rules.json` / `distill-rules.json` 且目标版本也修改时升级中止；`panel-upgrade.sh` 写死官方 GitHub URL。
  - 改后：检出前暂存上述已修改运维文件，检出后及检出/构建失败回滚路径均自动放回；`panel-upgrade.sh` 优先读取 `git remote get-url origin`；测试夹具目录软链清理改用 `unlinkSync` 兼容 Node 24。
- **同步 `crag-debian13` OS 资产失败时不中止安装/升级**（#3574，接管 #3254，保留社区作者 `Niutopia` 提交 `581ada7cc`）：
  - 改前：`update_default_crag` 在 338 MB OS 资产下载失败时 `exit 1` 中止已启动控制面的 install/upgrade，与 `panel-upgrade.sh` 仅警告语义不一致。
  - 改后：`update_default_crag` 改为警告并提示 `install.sh crag-os-sync` 重试；显式子命令 `crag-os-sync` 仍返回非零失败码。
- **验证**：
  - 全部 6 个 PR 均在合入前通过本地针对性回归 + 手破验证（`#3591` `MAX_COMPUTER_FILE_BYTES`/`VALID_OS_FAMILIES`、`#3555` P0/P1a/P1b 3 项、`#3457` `require_no_tools`、`#3501` 域名 DoH 上游、`#3566` 9/11 拦截、`#3574` 失败码 2 项）及各自 GitHub Actions CI（`#3501` `backend/rust/go/ci`、`#3566` `backend/ci`、`#3574` `backend/ci`、`#3457` run `48154286100` `backend/rust/web/ci`、`#3555` run `48161330302` `backend/rust/ci`、`#3591` run `48164368504` `backend/web/ci`）。
  - 联合合并树与 Rust 全工作区复验：`#3501+#3566+#3574+#3457` 零冲突合入验证 `test_install_pg.py` 32/32、deploy/slot 单测 36/36、`proxy-core` 29/29、`gateway-proto` 99/99、`unified_routing_gates` 3/3、`health-probe`/`identity` 95/95、Go `internal/egress` `-race` PASS；`#3555` rebase 后 `cargo +1.86.0 test --workspace --locked` 43 suites / 742 passed / 0 failed、`clippy` 0 warnings、`strict-official-cc-verifier` 173/173；`#3591` 在独立 PG18.7 + Redis 8 下 `sub2api-account` 5/5、`integration-api` 7/7、`panel-acl` 19/19、`gemini-routes-import-proxy` 16/16、`vm-package` 21/21、`vitest` 18/18、`web typecheck` 与 `web build` PASS。
  - 备注：同批合入的 `#3582` 已于 `v2.0.100`（`#3583` / `#3584`）发布；`#3263` 经 diff 确认 100% 已被 `#3404`（`02d9153c4`）覆盖并关闭；Draft `#2897` 按约定跳过。
  - 未验证：生产机 `ph24` 实机部署与全量 557 个 `test/unit` / `test:e2e`、真实 338 MB KVM OS 资产下载、amd64 `deploy/payload.json` `kin-egress` 重钉。

## 2.0.100 — 2026-12-09 · 无状态会话 v2 统一身份：Rust 与 Node 同源推导（跨语言黄金夹具）、v1→v2 只读双读迁移、Gemini/Codex 派生会话默认不排 FIFO（#3582）

- **统一 v2 无状态会话身份并保持升级期粘性连续**（#3582）：
  - 改前：上游中转（如 `new-api`）会剥离 `x-claude-code-session-id`、`conversation_id`、`x-session-id`、`prompt_cache_key` 以及 Gemini 的 `functionResponse.id`，Gemini 的 `model` 在 URL 而不在 body；Rust（`gateway-proto/session_identity.rs`）与 Node（`identity-rewrite.mjs`、`sticky-router.mjs`）在显式头白名单、瞬态追踪头黑名单、带属性/嵌套/配对十六进制 id 的 `<system-reminder>` 与 `<task-memory>` 剥离、前导 `system`/`developer` 窗口、工具与媒体指纹上各有实现、各有漂移，同一会话在两端推导出不同的 `session_id`。
  - 改后：引入 `kin-scheduler-session:v2:` 种子（混入 `pool_id / api_key_id / machine_id / canonical_model / static_system_fingerprint / tools_fingerprint / first_user_anchor`），10 个显式头、6 个 body 键与 10 个瞬态追踪头黑名单；新增只记显式调用方 ID 的 `audit_session_id`；39 条共享黄金样本 `test/fixtures/session-identity-golden.json` 由 Rust 与 Node 双端逐字节校验。支持 Gemini `cachedContent`（`gcache:<16hex>`）、Gemini CLI 信号（`gcli:<24hex>`）、合法 `previous_response_id`（`^resp_[A-Za-z0-9_-]{4,128}$`）与 `PreviousResponseStore` 根会话折叠、WS `response.*` 解包、`function_declarations` → `functionDeclarations` 与 `cache_control` 剥离。
  - v1→v2 迁移：`AcquireRequest` 新增可选字段 `legacy_session_id`（向后兼容），`affinity.rs` / `engine.rs` 在查不到 v2 粘性时只读回退 v1，并保持 `prior_node_key` / `sticky_generation` 单调；提交时只写 v2（不双写），所以升级时进行中的会话仍能落回原账号。
  - 门控：Gemini 与不带 `previous_response_id` 的 OpenAI/Codex 派生会话（`derived_*`）默认 `skip_session_gate = true`，可用 `routing.{gemini,codex}.gate_derived_sessions: true` 恢复 FIFO 排队；Claude 与 `ModelFamily::Other` 保持 FIFO；`CacheFirst` 池里 `derived_*` 保留第一阶段 L1 粘性。Codex OAuth 出站经 `resolve_outbound_session_id` 隔离。
  - 影响提示：升级后新请求的 `session_id` 全部变为 v2，旧 v1 粘性靠只读回退平滑接上，回退命中后写入 v2；Gemini/Codex 派生会话不再按会话 FIFO 排队，同一会话的并发请求不再被串行化，要恢复需显式设置 `gate_derived_sessions`。
  - 未改 / 延后：`DigestSessionStore` 有界 LRU（Phase 3）延后到独立 PR；`protofront/` 与 `CHANGELOG.md` 未改。
  - 已知缺口：手破本轮 4 项拦下 3 项（v1 只读回退、`derived_*` 批处理判定、Codex `gate_derived_sessions` 开关），存活 1 项——`previous_response_id` 的 128 位上限（没有 13～128 位 id 的用例）；作者另有 2 项（Gemini `function_declarations` 归一化、`functionResponse` 的 `stripId`）被拦下。
- **验证**：
  - 在合并后的 `origin/dev` `a2f6a56aa` 上：`node --check` + `biome format`（改动的 `.mjs`）通过；`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`test --workspace --locked --no-fail-fast`（731 passed / 0 failed）通过；`npm run test:ci` 13 个核心文件、`impact-tests --base v2.0.99` 关联 101 个文件 0 失败（PG18 + Redis 8）。
  - 未验证：真实 `new-api` 中转与 `ph24` 线上会话迁移；Node 22 容器复跑；全量 557 个后端单测；ARM64；`web/` 与 Go `worker/` 未改动。

## 2.0.99 — 2026-12-09 · 通知修复：识别 OpenAI 账号与套餐、吊销 30 秒确认窗口、宿主机真实 CPU/内存与多磁盘、TG 播报格式（#3569）

- **修复通知的账号识别、播报频率与宿主机监控**（#3569）：
  - 改前：通知对 OpenAI/Codex 账号识别不全（`normalizeVmKind` 不认 `codex_vm` / `openai_oauth` / `codex` 对象结构，快照丢失 `platform` / `plan` / `email` / `issue_at`）；P0 事件强制 `repeat_on_cooldown=true`，`platform_pool_empty` 在冷却期反复播报，开启 `operationalSnapshot` 后新旧两条链路重复发送；宿主机 CPU/内存按 `load1 / cores` 与 `os.freemem()` 估算，多磁盘监控把 `/dev/loop*` 与只读挂载算进去、`localDisk` 缺失时报错；凭证吊销/不可用在瞬时抖动时就立刻播报。
  - 改后：`vm-kind.mjs` 识别 `codex_vm` / `openai_oauth` / `codex`，`enrichVm` 透传 `chatgpt_plan_type` / `refresh_error_at` / `revoked_at`，快照在没有 `raw_vms` 时也能准确识别 OpenAI 与套餐；移除 `noise-engine.mjs` 对 P0 的强制 `repeat_on_cooldown`，`platform_pool_empty` 改为 `debounce_sec: 30` 且不在冷却期重复，启用 `operationalSnapshot` 时由 7 阶段 `noiseEngine` 统一承载，不再新旧双线重发；`readLocalHostStats` 与 `parseNodeHost` 按 `/proc/stat` 差值与 `/proc/meminfo` 的 `MemAvailable` 计算真实 CPU/内存，`server.mjs` 传入 `localDisks()`（排除 `/dev/loop*` 与非根只读挂载），`localDisk` 缺失时安全降级；凭证吊销/不可用新增默认 30 秒确认队列，窗内定时复核，恢复则取消播报，满 30 秒仍确认不可用后单次播报；TG 播报隐藏槽位前缀名，展示「平台 · 套餐 · 邮箱」、吊销/失效时间点（按配置时区）、各调度池入池账号列表与节点多磁盘百分比。
  - 影响提示：吊销/不可用类通知现在最多晚 30 秒发出，换取不再为瞬时抖动播报；`platform_pool_empty` 冷却期内不再重复。
  - 已知缺口：本轮在合并后的 dev 上手破 4 项，拦下 1 项（P0 强制 `repeat_on_cooldown`），存活 3 项——30 秒确认窗口的默认值、`debounce_sec` 默认 120、CPU `/proc/stat` 差值的初始样本；现有用例都显式传参，没有盯住这些默认值。作者在 PR 里另有 1 项手破（账号标签拼接）被拦下。
- **验证**：
  - 在合并后的 `origin/dev` `85d00f177` 上：`node --check` + `biome format`（改动的 `.mjs`）通过；`npm run test:ci` 13 个核心文件、`impact-tests --base v2.0.98` 关联 56 个文件 0 失败（PG18 + Redis 8）；`notify.test.mjs`、`notify-platform-snapshot.test.mjs`、`cluster-local-status.test.mjs`、`cluster-node-host.test.mjs` 共 79 项全过（PR 正文所称 `notify.test.mjs` 50/55 的 5 个失败是其环境没有 PG，PG18 下全过）。
  - 未验证：真实 TG 播报与 `ph24` 线上节点；多磁盘在真实挂载布局下的表现；Web 与 Rust 未改动故未重跑。

## 2.0.98 — 2026-12-09 · Gemini RT 导入对齐 VM 代理设置并 fail-closed；Anthropic 双出口容器重建、API Direct SOCKS5 远程 DNS 与导入代理闸（#3559, #3562）

- **Gemini AFO/面板 RT 导入对齐 VM 代理与 Antigravity-Manager 协议**（#3559）：
  - 改前：`POST /environments` 仅认 `oauth_account`，非字符串 `proxy_id` 会滑入自动分配；`POST /:id/import` 丢失现有 VM 的平台/出口设置并可能在异常路径泄漏席位；`PUT /:id/authorization` 换代理前就改写 `data/computers/<id>`。
  - 改后：`oauth-import.mjs` 统一载荷提取（支持顶层 `rt` / `refresh_token` / `raw_json` / `oauth_account`，忽略空白可选字段并剥离顶层 OS `platform`）；所有入口对 `proxy_id` fail-closed 校验，并沿用当前 VM 的平台/代理/地理设置；`PUT /:id/authorization`、`PUT /:id/proxy`、`PATCH /:id` 改为先计算、原子提交宿主机后再落盘；`gemini_host_account.py` 与 `gemini-host.py` 强制 `urlsplit` 代理校验与 `socks5h://` 归一化，对齐 `Antigravity-Manager` 的 Native OAuth/Hub UA 与 `Daily -> Sandbox (-> Prod)` 回退，429 全链路短路拦截并熔断 429/ineligible 的后台刷新与预热。
  - 未改 / 延后：`deploy/gemini-host.service.example` 与 `scripts/gemini-maintenance.py` 仍钉选既有 `bin/kin-egress`，待独立签名 payload PR 统一切换；`gemini_host_account.py` 底层 HTTP 客户端仍是 `curl`。
- **Anthropic 双出口引擎一致性与凭据导入代理闸**（#3562）：
  - 远端共享出口容器：`ensureRemoteSharedEgress` 把 `pushed.sha256 || binaryDigest` 传给 `remoteEgressContainer`，在 `KIN_EGRESS_ENGINE` 于 Go `kin-egress` 与 Rust `kin-proxy` 间切换、或共享出口二进制升级时使 `kin.egress.cfg` 失效并重建容器，而不是向旧 Go 二进制发 `SIGHUP`（它不认识 Rust 专有的 `egress.json` 字段）。
  - Rust API Direct：`PoolKey::normalize` 把不区分大小写的 `socks5://` 归一为 `socks5h://`，消除 Anthropic API Direct 通道的宿主 DNS 泄漏，并合并 `socks5://` 与 `socks5h://` 的客户端池条目。
  - 凭据导入 fail-closed：`POST /api/panel/vms/import`（及转发的 `POST /api/integration/v1/vms/import`）的 `apikey`、`sessionKey`、`sub2api` 导出、`access_token`(+`refresh_token`) 分支统一检查槽位代理，缺失/停用/不可用时返回结构化 `400`（`proxy_required` / `proxy_unavailable` / `ipv6_disabled`），不再用宿主 IP 直连 `enrichOauthIdentity` 或把凭据落到没有可用代理的 VM 上。
  - 影响提示：此前无代理也能导入的 Anthropic 凭据，升级后会被拒绝并返回 `proxy_required`。
- **验证**：
  - 两个 PR 各自在合入前通过 GitHub Actions；本次在合并后的 `origin/dev` `8ba9bb717` 上复核：见本版发版提交与 `dev→main` PR 正文中的命令与结果。
  - 未验证：真实 Google OAuth / `daily-cloudcode-pa` 实网导入与 `ph24` 端到端；真实多出口引擎切换下的远端容器重建。

## 2.0.97 — 2026-12-09 · Rust 调度器修复 SWRR 单账号轰炸，新增粘性占座执行位，会话溢出改临时替身，在途阶段与 `request_attempts` 全路径上报（#3554）

- **修复同层新会话反复打向单一账号，并让已成功对话保持粘性占座**（#3554）：
  - 改前：`compensate_swrr_for_sticky` 在其他节点命中粘性时回退整池权重到 `last_picked` 并对同伴累加撞顶，混合权重池里新会话反复打向单一账号；执行位只统计在途请求，会话回合结束立即让位，新会话不优先空闲执行位；虚拟池硬编码 `session_busy_wait_ms: 0` / `spill_immediately`，`SessionSpillBusy` 会覆盖主粘性 `pinned_node`；`unified.rs` 把上游等待阶段写成前端不认识的 `acquiring` 且不写 `request_attempts`；面板 API Key 列表只读 Node 本地 `inflight`（Rust 数据面下恒为 0）。
  - 改后：补偿改为只对命中节点做有界扣减，不回退 `last_picked`；新增 `held_seats` 占座（commit 写入、回合结束刷新、按 `session_ttl_seconds` 封顶、配置归零/解绑同步清除），新会话同层严格优先空闲执行位，满座时同层按全局 LRU 挤出空闲占座；`SessionSpillBusy` 改为临时 `stand_in`（`keep_session_pin = true`），主节点空闲后回归；虚拟池继承 `routing.json` 等待配置（默认 `wait_then_spill` / `5000ms`），Claude 池默认开启 300s 占座窗口；在途阶段改为 `upstream` / `retrying` 并全路径上报 `request_attempts`；面板叠加 `liveLogs` 在途计数；`pushTelemetry` 超时放宽到 `1000ms`；前端执行位说明同步。
  - 影响提示：Claude 池默认开启占座窗口后，空闲账号会更早被新会话占用、同一账号上的已成功会话在空闲窗口内不再立即让出执行位；虚拟池默认从“立即溢出”改为“等待最多 5s 再溢出”。
  - 合并说明：与已合入的 #3548 在 `unified.rs` 有 4 处冲突，已解（保留本 PR 的在途阶段与 `request_attempts` 字段，保留 #3548 的 `canonical_logged_vm_id`，两边新增单测都保留）；`vm-list-table` 的执行位文案断言按新文案对齐。
  - 已知缺口：Rust 手破 4 项全部存活——补偿扣减量与下限、`peer_count <= 1` 早退、占座过期清除均无单规则用例；现有 SWRR 用例只钉住“不退还 `last_picked`”。Web 手破 1 项被拦下。
- **验证**：
  - 在 `origin/dev` `11f8f4e9e`（v2.0.96）合并树上：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`test --workspace --locked --no-fail-fast`（727 passed / 0 failed）；`npm run test:ci` 13 个核心文件、`impact-tests` 113 个关联文件通过（PG18 + Redis 8）；Web `tsc -b` 通过。
  - 全量 `vitest` 1721/1723：`user-concurrency-copy` 在基线上同样超时；`vm-list-table` 的失败是本 PR 文案变更导致的陈旧断言，已对齐并单跑 54/54，修复后未重跑全量 `vitest`。
  - 未验证：`ph24` 与真实多账号池线上观察；浏览器 E2E；ARM64。

## 2.0.96 — 2026-12-09 · Gemini 用量/计费 ID 归一：Rust 写入规范 `gemini:<id>`，Node/PG18 与前端合并历史裸 ID 行并补齐 Gemini 计费拆分（#3548）

- **统一 Gemini `usage_logs` 的 `vm_id` / `usage_account_id`，读侧合并历史行**（#3548）：
  - 改前：Rust 数据面（`unified.rs` / `p2_routes.rs`）把 Gemini 节点 `vm_id` 写成裸 `node_id`（如 `celly131417`），与 `credential_lifecycles` 及 Node 写入的 `gemini:<id>` 撕裂；`upstream_model` 未命中价目表时不回退 `requested_model`；Node/PG18 聚合（`usage-logs-repo`、`statistics-repo`、`dashboard-aggregator`、`usage-logs-view`、`indexGeminiBillingAccountsAsync`）把裸 ID 行与规范行拆成两行或丢弃；`GET /api/panel/gemini/environments/:id/stats` 的 `costByModel` 误按邮箱型 `account_id` 过滤；前端 Gemini 用量视图漏 `requests`，`/billing` 与概览缺少 Gemini 拆分。
  - 改后：`gateway-store` 提供 `canonical_gemini_vm_id` / `canonical_gemini_usage_account_id`，Rust 所有 Gemini 写入点统一 `vm_id = gemini:<env_id>`、`usage_account_id = gemini:email:/sub:/slot:`，并回退 `requested_model` 定价；Node 新增 `canonicalUsageVmIdSql` / `vmIdMatchCond` 合并历史裸 ID 与规范行并累加周期与 `health_24h`；stats 路由移除误过滤；Web 聚合 `gemini:<id>` 多行、尊重后端 `lifetime_usage` 回退，`/billing` 与概览 `BillingStrip` 新增 Gemini 平台拆分、筛选与独立卡片。
  - 影响提示：不迁移历史数据，靠读侧合并；升级后历史裸 ID 行与规范行在计费与统计页合并为一行，金额不变、行数减少。
  - 已知缺口：本轮手破 3 项拦下 2 项，存活 1 项——`split.ts` 对 `gemini:` 前缀的裸 ID 回退查找无用例；作者另列 3 项被拦下。
- **验证**：
  - 在 `origin/dev` `f3a15dfa2`（v2.0.95）合并树上：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`test --workspace --locked --no-fail-fast`（724 passed / 0 failed）；`npm run test:ci` 13 个核心文件与 `impact-tests` 48 个关联文件全部通过（PG18 + Redis 8）；Web `tsc -b` 与 `prettier --check` 通过，`vitest` 1722/1723（唯一失败为基线上同样超时的 `user-concurrency-copy`）。
  - 首轮 Rust 全量曾在 `e2e_gateway_integration` 的缓存失效用例失败（`invalidated:0`），单跑与复跑通过，属 #3477 修复的预置竞态，与本 PR 无关。
  - 未验证：`ph24` 历史数据读侧合并；浏览器 E2E；ARM64。

## 2.0.95 — 2026-12-09 · 用量探测与凭据刷新并发时不再把健康槽位误停放为 `oauth_revoked`（#3463）

- **修复用量探测与凭据轮换并发导致的槽位误停放**（#3463，Fixes #3460）：
  - 改前：`buildProbeOne`（`src/lib/admin/panel-api.mjs`）用探测发起时的旧 `access_token` 请求 `/api/oauth/usage`；若凭据刷新在请求落地前已轮换令牌，旧令牌收到 401 `OAuth access token has been revoked.`，`fatalUsageCredentialFailure` 命中后健康槽位被直接停放为 `oauth_revoked`。
  - 改后：探测前快照凭据与刷新状态（`access_token`、`refresh_token`、`_token_version`、`expires_at`、`vm.claude.refreshed_at`、生命周期 `last_refreshed_at`）；仅当结果是凭据致命失败且快照与探测后状态不同，清用量缓存并用新凭据强制重探一次，该次不停放槽位；真正的吊销（凭据未轮换）行为不变。
  - 测试：`probe-status.test.mjs` 迁移到 PG18 `openTestDatabase` 并新增 2 个回归用例（凭据文件轮换、`last_refreshed_at` 轮换），无新增测试文件。
  - 已知缺口：手破 7 项拦下 2 项；存活 5 项——其中 1 项为等价变异（重探 `force` 参数，`cache.clear` 已清缓存），其余是单字段 / 单门覆盖缺口：只去掉 `access_token` 或 `refresh_token` 单边比较、去掉 `vm.claude.refreshed_at` 比较、去掉 `fatalUsageCredentialFailure` 门（轮换且结果非致命时会多探一次）。
- **验证**：
  - 在最新 `origin/dev` `edc229b5b` 合并树上：`node --check`、`biome format`、`npm run test:ci`（13 个核心文件）、`impact-tests` 关联 32 个文件全部通过（PG18 + Redis 8）；PR GitHub Actions 全绿。
  - 未验证：`ph24` 或真实 Claude 槽位上的探测 / 刷新并发时序；Rust、Web、Go `worker/` 未改动故未跑。

## 2.0.94 — 2026-12-09 · Rust 数据面修复带属性 `<system-reminder>` 会话锚点碰撞与会话 FIFO 队列超时根因（#3544, #3539）

- **修复 `.codebuddy` Gemini 流量中带属性 `<system-reminder>` 导致的 `scheduler_session_id` 碰撞**（#3544）：
  - 改前：`scheduler/crates/gateway-proto/src/session_identity.rs` 的 `match_system_reminder_open` 仅接受裸 `<system-reminder>` 或 CC 2.1.337+ 十六进制 `<system-reminder id="16..32hex">`，拒配 `.codebuddy` 在 `contents[0].parts[0]` 前置的 `<system-reminder data-role="memory">` / `<system-reminder data-role="compact-summary">`，导致不同并发任务落入同一个 `scheduler_session_id` 并反复覆写 CRAGGemini ACP 会话（0% 缓存命中）。
  - 改后：`match_system_reminder_open` 支持任意单行属性（拒绝换行与嵌套 `<`），无十六进制 `id="..."` 时按裸 `</system-reminder>` 闭合（同时保留 CC 2.1.337+ 十六进制 `id="..."` 精确配对闭合），`find_system_reminder_close` 兼容 `</system-reminder >` 可选空白；新增 `.codebuddy` Gemini `data-role="memory"` / `data-role="compact-summary"` 会话隔离、多轮稳定性与边界单测。
- **消除调度器与网关会话 FIFO 队列超时根因**（#3539）：
  - 覆盖队列核心、客户端断连即时释放 `SessionGate`、活跃流心跳续租、Claude Code 主轮次并发侧调不阻塞以及各协议无锚点系统提示词隔离与短探针判定。
- **验证**：
  - `cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy -p gateway-proto --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-proto --locked`（95 passed / 0 failed）；PR #3544 与 PR #3539 GitHub CI 全绿。

## 2.0.93 — 2026-12-09 · Rust 数据面 `request_log_debug` 默认上限对齐 Node 的 4 MiB，并支持 `VM2API_PG_LOG_MAX_DEBUG_BYTES`（#3290）

- **Rust `kin-gateway` 的请求日志调试负载上限与 Node `PgLogWriter`（#3233）对齐**（#3290）：
  - 改前：`gateway-store` 的 `MAX_DEBUG_RECORD_BYTES` 固定 512 KiB，且不读 `VM2API_PG_LOG_MAX_DEBUG_BYTES`；开启 Rust 数据面后，长上下文/工具调用请求的 `request_log_debug` 在 512 KiB 处被提前截断，后台日志详情不完整。
  - 改后：默认上限改为 4 MiB；新增 `resolve_max_debug_record_bytes[_from_str]`，按 `0..=50 MiB` 钳位，空值/非数字/非有限数回退 4 MiB；`LogSinkConfig::default()` 与 `RequestDebugRow::with_truncated_json` 都读它。
  - 语义说明（更正 PR 正文）：`0` 的含义是**不限制长度**（`truncate_debug_record_json` 在 `max_bytes == 0` 时不截断），与 Node `cap > 0 && byteLen > cap` 一致；**不是**“禁用 debug body 落库”。
  - 影响提示：默认上限从 512 KiB 提高到 4 MiB，会增加 `request_log_debug` 的 PG 写入体积与内存占用，与 Node 侧 #3233 行为一致。
  - 已知缺口：手破 7 项拦下 4 项（默认值、`0` 语义、50 MiB 钳位、非数字回退）；存活 3 项——NaN/inf 回退、环境变量经 `LogSinkConfig` / `RequestDebugRow` 入口的接线（只测了解析纯函数，没有经入口验证环境变量真的生效）。
- **验证**：
  - 在最新 `origin/dev` `f9a53552f` 合并树上：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`test --workspace --locked`（43 套件，710 passed / 0 failed，PG18 + Redis 8）全部通过。
  - 未验证：带 `VM2API_PG_LOG_MAX_DEBUG_BYTES` 拉起真实 `kin-gateway` 写入长日志；`ph24`。

## 2.0.92 — 2026-12-08 · Rust 调度器修复不可用 Google 凭证调度、粘性解绑与 403 TOS 误回滚（#3526）

- **修复 Rust 调度器与数据面在 Google 凭证不可用与异常 403 下的 4 项核心缺陷**（#3526）：
  - **不可用 Google 凭证阻断准入与 403 TOS 永久封禁识别**：`quota_headers.rs` 的 `is_google_permanent_ban_text` 对齐 Node `error-policy.mjs` 补齐英文/中文 TOS 停用与封禁文案（`terms of service` / `service has been disabled in this account` / `account has been suspended|disabled|banned` 等），`PendingAttemptFailure::from_canonical` 保留 401/403 `PermanentBan` 归类；`admission.rs` 禁止 `AuthDead` 节点进入 `probeOne`；Node `scheduler.mjs` / `routes.mjs` / `scheduler-runtime.mjs` 保持 `disabled`/`reauth_required`/`verification_required`/`ineligible` 跨遥测周期维持不可调度。
  - **节点不可调度时立即断开粘性会话**：`scheduler-core`（`engine.rs` / `affinity.rs`）在节点转入 `schedulable=false` / `auth_dead` / `permanent_ban` / `auth_error` 时立即驱逐并持久化删除其粘性绑定，同时保留 `session_latest_stick` 供后续 `prior_node_key` 与 `affinity.notes` 诊断；`unified.rs` 在 `is_home_node` 命中 `PermanentBan` / `AuthError` 时允许跨槽切换而非滞留死槽。
  - **修复 403 `AuthError` 误入 `poison_tracker` 回滚冷却**：`scheduler-core/src/health.rs` 将 `ErrorClass::AuthError` 排除出 `poison_eligible`，防止多个异常/被封 Google 账号返回相同 403 时触发 `PoisonAbort` 中断请求并回滚冷却。
  - **被动配额检查防误复活**：`src/lib/gemini/scheduler.mjs`（`unrestAfterHealthyCheck`）在被动检查返回 `state: 'ok'` 时不再清空 `account_tos_disabled` / `account_suspended` / `permanent_ban` 或活跃 `http_5xx` / `timeout` 冷却与下沉，同时保留可恢复 `auth_error`（如 `VALIDATION_REQUIRED` 验证后）的自动恢复。
- **验证**：
  - `origin/dev`（`7d135f380` → 合入提交 `404b37119`）上全绿：`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`、`npm run build:scheduler`、`npm run test:ci`（13/13）、`gemini-scheduling-status.test.mjs` + `scheduler-m3-runtime.test.mjs` + `scheduler-m3-parity-session-home.test.mjs` + `scheduler-m3-parity-node-gates.test.mjs`（73/73）、PR #3526 GitHub CI（`changes` / `backend` / `rust` / `ci`）全绿，并完成 3 项手破验证（去掉 `AuthError` 毒请求排除、去掉 Google TOS 明文匹配、去掉被动检查 `http_5` 冷却保护均被回归单测拦下）。

## 2.0.91 — 2026-12-08 · Rust 数据面修复 Gemini 工具续轮缓存失效、多会话锚点碰撞与 55B 长工具映射（#3532）

- **修复 Rust `kin-gateway` 下 Gemini 工具调用流量 0% 缓存命中与并发会话碰撞的两项核心缺陷**（#3532）：
  - **Bug A（并发 Gemini 会话 `scheduler_session_id` 碰撞）**：`session_identity.rs` 原仅跳过 `<system-reminder>`，导致携带相同 `<environment_context>` 前置块的并发 Codex-over-Gemini 会话全部碰撞到同一 `scheduler_session_id`；且 `extract_system_text` 未读取 Gemini `systemInstruction`/`system_instruction`。现跳过 `<environment_context>`、`<permissions instructions>`、`<collaboration_mode>`、`<user_instructions>`、`<INSTRUCTIONS>` 等客户端注入上下文块，并将 Gemini `systemInstruction`/`system_instruction` 纳入 `static_system_fingerprint`（剥离日期/时间戳等动态噪声），确保同 API Key 并发会话零碰撞且多轮粘性稳定。
  - **Bug B（CRAGGemini 每轮工具调用触发 `session/cancel → session/close → session/new` 与长工具对齐）**：当 Gemini v1beta SDK 客户端省略 `functionCall.id`/`functionResponse.id` 时，`gateway-ir` 内部配对生成的 `call_auto_N` 曾被 `GeminiNativeBuilder::fill` 透传上行，触发 CRAGGemini `resume.rs`（`has_any_call_id == true`）跳过按工具名匹配 `ToolContinuation` 回退、每轮重建 ACP 会话。现自动省略合成 `call_auto_*` ID（保留真实上游 `call_<uuid32>` ID）；同时统一 55 字节 CRAGGemini / 64 字节直连 Gemini 哈希线缆工具名映射（`make_gemini_wire_tool_name`，预留 9B `mcp_crag_` 前缀并写入 `draft.id_map`），在 `GeminiUpstreamEventDecoder` 完整剥离 `mcp__craggemini__`/`mcp_craggemini_`/`mcp__crag__`/`mcp_crag_`/`default_api:`/`default_api.` 并无损还原原始长工具名。
- **验证**：
  - `cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-proto -p gateway-sanitize -p gateway-platform -p gateway-upstream -p gateway-bin`（340/340 全绿 + rebase 后 4 项新增端到端/单测全绿）、PR #3532 GitHub CI（`changes` / `rust` / `ci`）全绿。

## 2.0.90 — 2026-12-08 · Rust 数据面修复请求日志模式（`debug`/`normal`/`off`）与明细落库（#3531）

- **修复 Rust `kin-gateway` 数据面开启 `debug` 日志不记录请求数据、且忽略 `logging.mode`（`off`/`normal`/`debug`）的问题**（#3531）：
  - 改前：`unified.rs`、`failover.rs`、`proxy.rs`、`p2_routes.rs` 与 `log_sink.rs` 均将 `log_mode` 硬编码为 `"normal"`，未读取 `routing.json` 的 `logging.mode`、`KIN_REQUEST_LOG_MODE` 或单请求 `x-kin-log` / `x-kin-debug`，也未调用 `LogSink::enqueue_debug` 将脱敏后的请求/响应明细写入 `request_log_debug`。
  - 改后：新增 `gateway_upstream::debug_log`（SSOT 对齐 Node `src/lib/admin/request-log.mjs` 与 Web `raw-data-tab.tsx`），打通 Rust 全数据面入口（含非流式/流式 SSE、`cli_final` 出站头捕获、拦截/错误响应、`/v1/agent/sessions` 与 search/images）；`debug` 模式脱敏落库（密钥头/内联 token/图片 base64 脱敏，严格守卫仅运营侧 `logging.mode=debug` 才记录 `outbound_body`/`outbound_headers`）；`off` 模式跳过 `usage_logs`/`request_log_debug`/`mark_inflight` 同时保持计费记账不漏。
- **验证**：
  - `origin/dev`（`a518824a7` → 合入提交 `66115731d`）上全绿：`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`、`cargo +1.86.0 build --locked --bin kin-gateway`、PR #3531 GitHub CI（`changes` / `rust` / `ci`）全绿，并完成手破验证（还原旧 `normal` 硬编码与放宽 `capture_outbound` 守卫均被新增端到端测试拦下）。

## 2.0.89 — 2026-12-08 · Rust 全量数据面 7 项回归修复：跨协议准入、`Retry-After` 恢复、缓存/采样、`/v1/usage` 与 `keep_session_home`（#3521）

- **修复 Rust `kin-gateway`（`dataplane_mode="all"`）与 Node SSOT 偏离的 7 项调度与协议缺陷**（#3521）：
  - **#1 跨协议 `ApiEndpoint` 准入与模型白名单过滤**：`SchedulerRuntime`（`scheduler-runtime.mjs`）将 `protocol` 与 `supported_models` 同步进 Rust `BackendNodeConfig`，`admission.rs` 强制 `api_endpoint_matches_request` 过滤跨协议与未支持模型请求，阻断 `gem_key` 调度至 Claude、`anth_key` 调度至 Gemini（单测与实时拦截返回 `503`，上游 `0` 次命中）。
  - **#2 `Retry-After` HTTP-date、`429`/`529` 切槽及单子键冷却恢复**：`quota_headers.rs` 支持 HTTP-date 解析；`PendingAttemptFailure` → `FailureReport` 透传 `retry_after_sec`、`quota_headers` 与 `cooldown_scope`；`api_direct.rs`（`build_dataplane_endpoint_telemetry_update`、`mark_sub_key_cooldown_and_sync`）与 `admission.rs`/`health.rs`（`is_timed_all_api_keys_cooling`、`record_healthy_recovery`）保证单子键 `429 Retry-After` 冷却期保持 `Restricted` 并在到期后立即恢复调度，不再卡死 `schedulable = false`。
  - **#3 `AnthropicApiDirectBuilder` 请求头与 `1h` 缓存对齐**：保留调用方 `anthropic-beta`，并在存在 `ttl: "1h"` `cache_control` 块时自动补齐 `extended-cache-ttl-2025-04-11`。
  - **#4 Thinking 采样参数净化**：`api_direct.rs` 与 `cc_native.rs` 共用 `resolve_anthropic_sampling`，在 `thinking` 激活时剥离 `temperature`、`top_p`、`top_k`。
  - **#5 `GET /v1/usage` 多平台路由与 `explain()` 探针**：`p2_routes.rs` 支持 `?platform=`、`X-VM2API-Pool` 与未绑定 `api` 密钥；`admission.rs` `skip_model_allowlist_for_wildcard_probe` 仅放行 `is_ephemeral_probe && no_queue && model.trim().is_empty()`，在不放松正常推理准入的前提下恢复带 `supported_models` / `model_allowlist` 端点的 `/v1/usage` 查询。
  - **#6 本地 `:countTokens` 与 `/v1/responses/input_tokens` 估算兜底**：`unified.rs` 提供本地估算响应对齐。
  - **#7 `keep_session_home` 主槽忙等与 `529` 语义**：`unified.rs`、`failover.rs` 与 `error.rs` 在 `runtime_queue_full` / slot busy 时严格在原粘性主槽重试等待至 `home_slot_busy_max_wait_ms` 并返回 `529 pool_overloaded`（`session_home_slot_busy`），不跨槽漂移。
- **验证**：
  - `origin/dev`（`5063eda2a` → 合入提交 `784943c11`）上全绿：`node --check`、`test/unit/api-scheduler.test.mjs`（9/9）、`test/unit/scheduler-client.test.mjs`（10/10）、`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`、PR #3521 GitHub CI 全绿（`changes` / `backend` / `rust` / `ci`）；同实现树 `1fac84c87` 上 `npm run test:ci`（13/13）及本地隔离环境 `110` Anthropic + `110` Google `cli-replay` 实跑回归全套 PASS（7/7 缺陷修复全部实测通过）。
## 2.0.88 — 2026-12-08 · Gemini system 默认落位通道切换为 contents（首条用户消息内嵌）（#3523）

- **全栈将 
outing.compatibility.craggemini_system_placement 默认值由 system_prompt_append 切换为 contents，保留 .systemPrompt.append 选项与 Web UI 切换**（#3523）：
  - 改前：src/config/routing.json、Node（
ormalizeCragGeminiSystemPlacement / pplyPostWafSystemPlacement）、Rust（SystemPlacementMode::default() / GeminiWafConfig::default()）与 Web UI（cragGeminiSystemPlacementFromCompat / uildGoogleRawJsonPayload）均默认走 system_prompt_append，需手动切换才会将调用方 system 经 WAF 净化后放进首条用户消息 <attached_system_prompt>；同时 previewGeminiWafSanitizer 未显式指定落位参数，默认改为 contents 后会导致 WAF 预览接口 fter.prompt 置空。
  - 改后：Node、Rust、
outing.json 与 Web UI 四侧统一默认 contents（保留显式 system_prompt_append 选项及超 190 KB / compact 自动回退）；Web UI「入站系统提示词落位通道」将 首条用户消息内嵌（contents · 默认） 置于首位；previewGeminiWafSanitizer 显式使用 system_prompt_append 保持干跑预览 fter.prompt 正常返回。
- **验证**：
  - 在 9dd634fd（合入提交 c4eb7e908）上全绿：
ode --check、gemini-routing-config.test.mjs + gemini-system-prompt.test.mjs（35/35）、pnpm -C web prettier --check、pnpm -C web test:ci（9/9 = 143）、src/features/system/（4/4 = 66）、pnpm -C web typecheck && pnpm -C web build、cargo +1.86.0 fmt --check、cargo +1.86.0 clippy --workspace --all-targets -- -D warnings、cargo +1.86.0 test -p gateway-sanitize -p gateway-proto -p gateway-upstream -p gateway-bin --locked。
  - 未验证：上线前真实线上 Gemini 流量回放（随 2.0.88 部署至 claudeify 与 ph24 后做 Web UI 与 /health 实测）。
## 2.0.87 — 2026-12-08 · Gemini 宿主测试：补上“只在 `quotas` 里出现的出图模型”用例（#3505）

- **补 #3405 留下的测试缺口**（#3505，仅测试，无生产代码改动）：
  - 改前：#3405 的代码与说明写明上游目录的 `models` **或 `quotas`** 里列出的出图模型会被保留，但没有“出图模型只出现在 `quotas`、不在 `models`”的用例；#3405 验收时手破“不再读 `quotas` 里的模型”存活。
  - 改后：`test/unit/gemini-host-evidence.py` 补一段：该情形下 `pull_models()`（agy 拉取）与 `refresh_account()`（上游刷新）都要保留该模型，并同步 `call_models` 与 `model_catalog`。
- **验证**：
  - 在最新 `origin/dev` `041a41927` 合并树上：`py_compile`、`python3 -B test/unit/gemini-host-evidence.py`（**原生 Linux**）rc=0；重放 #3405 评论里存活的变异（`scripts/gemini-host.py` 去掉对 `quotas` 的合并）**被新断言拦下**，恢复后 PASS——#3405 的缺口由本版守住。
  - 未验证：`gemini-host.test.mjs`（本版只改 `.py` 测试）；真实 Gemini 账号。

## 2.0.86 — 2026-12-08 · Web 测试：Wrap CLI 模板帮助文案断言跟随现行 UI（#3479）

- **修复基线上一条过期的 Web 文案断言**（#3479，仅测试，无运行时改动）：
  - 改前：`web/src/features/vm/wrap-template-copy.test.tsx` 断言源码包含“用此槽的 Wrap CLI 文件替换现有模板。”，而 UI 源码 `detail-ops-tab.tsx:413` 现行文案是“用当前实例的 Wrap CLI 文件替换现有模板。”，该测试在 `origin/dev` 基线上就是红的，会拖累所有动 `web/` 的 PR。
  - 改后：断言改为现行文案；仍保留对操作名“设为 Wrap CLI 模板”、`aria-describedby='wrap-template-help'`、不含旧术语“晋升母本”的检查。不改 UI 文案。
- **验证**：
  - 基线 `origin/dev` 上 `vitest run src/features/vm/wrap-template-copy.test.tsx` FAIL（`expected … to contain '用此槽的…'`），合并 PR 后 PASS（1/1）；核对 UI 源码现行文案确为“用当前实例的…”，断言跟随现行 UI，不是迁就错误实现；Web `test:ci`（9 文件）143/143。
  - 说明：Web 全量 `vitest` 在基线上另有 2 个失败文件（`legacy-official-template.test.ts` 加载失败、`settings-routing-audit.test.tsx` 一条断言），本版不修，仍为已知基线红测。
  - 未验证：Web 全量 `vitest`、`pnpm -C web build`。

## 2.0.85 — 2026-12-08 · Rust `kin-gateway` 修复 Gemini 0% 缓存、跨协议会话对齐与实时流式日志加载（#3511）

- **修复 Rust 统一数据面三项线上回归，与 Node SSOT 1:1 对齐**（#3511）：
  - **P0 #1 — Google/Gemini 0% Prompt Cache 与粘性跳机修复**：在 `UnifiedGatewayRunner` 将派生 `scheduler_session_id` 与 `is_ephemeral_probe` 传入 `AttemptDraft`，`GeminiNativeBuilder::fill` 同时在信封 `conversation_id` 与请求头 `X-Craggemini-Conversation-Id` 透传 `cs_<24hex>`（并附带 `X-Craggemini-Provider-Result: 1`；短探针仅发 `X-Craggemini-Session-Ephemeral: 1`）；移除 `unified.rs` 仅写日志的虚假 `outbound_session_id` 回退；停止把无显式 session 的派生会话标为 `is_ephemeral_probe: true` / `skip_session_gate: true`，恢复粘性亲和与多轮缓存命中。
  - **P0 #2 — 跨协议 `session_id` / `scheduler_session_id` / `outbound_session_id` 对齐**：在 `gateway-proto/src/session_identity.rs` 扩展 `extract_first_user_anchor`、`is_short_probe_request` 与 `previous_response_id` 支持全协议（Anthropic `messages` / OpenAI Responses `input` / Gemini `contents`），接入 `UnifiedGatewayRunner::execute_unified` 替代 `ephem_*` / `NULL`（`gemfp_<24hex>` 严格仅保留用于 Gemini refusal-guard ban key）；在 `cc_native.rs` 与 `gateway-store` 移植 `resolveOutboundSessionId` 与 `deriveAccountSlotSessionId`，遵守 `routing.sticky.outbound_session`（默认 `rebuild` / `passthrough`）、`slot_switched`、每槽 `session_id_seed` / `slot_epoch`，并消除无状态 Anthropic 空首条消息碰撞。
  - **P1 #3 — 恢复管理面板实时流式日志（`vm2api:live:inflight`）**：扩展 `InflightMeta` 与 `format_live_inflight_json`（补充 `attempt_count`、`ttft_ms`、`account_id`、`outbound_session_id`、`vm_owner_user_id`、`stream`、`has_tools`、`method`、`path`、`user_agent`、`client_ip`），在 `UnifiedGatewayRunner::execute_unified` 接入 RAII `UnifiedInflightGuard`，覆盖 `routing` → `acquiring` → `streaming`（记录 `ttft_ms`）并在两条流式 pump 任务结束或异常 drop 时自动 `clear_inflight`。
- **验证**：
  - 本地 WSL 与 GitHub Actions CI 全绿：`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-proto -p gateway-store -p gateway-platform -p gateway-upstream -p gateway-bin --lib --locked`（含 3 项修复新增单元测试）。

## 2.0.84 — 2026-12-08 · Gemini system 策略安全加固、SSOT 管线统一与 `contents` 落位模式（#3508）

- **Node & Rust 数据面加固 Gemini `systemInstruction` 策略并新增 `routing.compatibility.craggemini_system_placement`（`system_prompt_append` / `contents`）**（#3508）：
  - 改前：①`preserve_third_party_system` 模式下仅靠 `normalizeCraggeminiSystemPolicy` 把未显式写出的配置落成默认值，存在绕过或与 WAF 身份清洗次序不一致的风险；②CRAGGemini 仅支持通过 `.systemPrompt.append` 拼接系统提示词，无法在保留 `.systemPrompt.append` 的同时按配置把用户 `systemInstruction` 落位进 `contents`（参考 Anthropic 行为）且缺乏跨 Node/Rust 的统一管线与 24 向量黄金夹具。
  - 改后：在 Node 与 Rust (`gateway-sanitize` / `gateway-proto` / `gateway-upstream` / `gateway-bin`) 统一 `Classify → Policy → WAF → Place` 四步管线并确保 WAF 先行剥离第三方身份字段；新增 SSOT 配置项 `routing.compatibility.craggemini_system_placement`（默认 `system_prompt_append`，可选 `contents`）及对应管理端 API 与 Web UI 配置项；新增先分类后 WAF 与先 WAF 后分类对比单测（A/B/C）及 24 向量跨语言黄金夹具，Node 与 Rust 语义 1:1 对齐。
- **验证**：
  - 在 `origin/dev` rebase 后头 `c43dda758`（合入提交 `262c46ee6`）上全绿：`cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`、`npm run build:scheduler`、`node --check`、8 组针对性单测（242/242）、`npm run test:ci`（13/13）、`pnpm -C web test:ci`（9/9 = 143）、`features/system/`（4/4 = 66）、`pnpm -C web typecheck` 与 `pnpm -C web build`。
  - 未验证：上线前真实线上 Gemini 上游流量回放（随 `v2.0.84` 发布至 `claudeify` 与 `ph24` 后做健康与配置核验）。

## 2.0.83 — 2026-12-08 · Responses→Gemini 转换：跨提供方历史里的外来密文不再让请求失败（#3409）

- **OpenAI Responses 历史转 Gemini 时，容忍另一提供方回合留下的密文**（#3409）：
  - 改前：①消息内容里 `type: "encrypted_content"` 的块被当作未知类型，直接 400 `Unsupported Responses part type`，切到 Gemini 后会话无法继续；②`reasoning` 项的 `encrypted_content` 不论来源都被当作 Gemini `thoughtSignature` 挂到后续调用，OpenAI 的 Fernet 密文或 `anthropic-thinking-v1:` 信封会原样作为签名发往上游，Gemini 无法校验。
  - 改后：①`encrypted_content` 内容块被跳过（同无法读取的 compaction 状态；只剩密文的消息整条不发）；②只有“是 base64 且不以 `gAAAAA` 开头”的值才作为待挂签名，外来密文被丢弃并清空更早的待挂签名；空/缺失密文不会覆盖待挂的 Gemini 签名。Gemini 自身签名往返与既有夹具不变。
  - 已知边界（如实）：识别依据是“Fernet 前缀恒为 `gAAAAA`、含 `:` 等字符的信封不是 base64”两个确定特征；**其他提供方恰好是合法 base64 且不以 `gAAAAA` 开头的密文仍会被当作签名挂上去**（改前是全部误挂，改后是已知两类被剔除，属严格改善，不引入新的拒绝）。无该情形的反例用例。
  - 手破 5 项在新头（含作者追加的空密文用例 `035190e3b`）上**全部被拦下**；首轮验收时存活的“空密文清空旧签名”已被该用例守住。
- **验证**：
  - 在最新 `origin/dev` `50fa42c34` 合并树上：`node --check` / `biome format`、`npm run test:ci`（13 文件）、`gemini-convert.test.mjs` 72/72、关联 17 个测试文件通过；dev 自验证基线以来与 `gemini-convert` 无交集。
  - 未验证：真实 Gemini 上游回放跨提供方历史；其他提供方“合法 base64 密文”的反例；`ph24`。

## 2.0.82 — 2026-12-08 · Gemini 宿主：`agy models` 为模型来源时保留上游出图模型（#3405）

- **Gemini 宿主账号的 `call_models` 在 `agy models` 之外保留上游目录里的出图模型**（#3405）：
  - 改前：宿主用 `agy models` 的结果覆盖账号的 `call_models` 与 `account.models`，而 `agy models` 只列文本/Agent 模型；上游账户读取里的出图模型（如 `gemini-3.1-flash-image`）不会被加回，`infer-target` 又只接受 `call_models` 里的模型，于是账号有出图能力、出图请求却失败。
  - 改后：新增 `_is_image_output_model` / `_upstream_image_models`（只认 `gemini-*-image*` 命名、通过 `MODEL` 合法名校验、且不命中 `_BLOCKED_UPSTREAM_MODEL_RE`）。首次拉取：把上游目录列出的出图模型并入 `models` 并同步 `model_catalog`；`models_source == agy_models` 的保留分支：文本模型仍以 `agy models` 为准，出图模型随这次上游读取更新（先剔除旧的再并入新的）。
  - 已知缺口：手破 8 项拦下 6 项；存活 2 项——`MODEL.fullmatch` 合法名校验（冗余，后面的 `_IMAGE_OUTPUT_MODEL_RE.fullmatch` 更严）与**不读 `quotas` 里的模型（真缺口：代码与说明都写“`models` 或 `quotas`”，但没有只出现在 `quotas` 里的出图模型用例）**。
- **验证**：
  - 在最新 `origin/dev` `6695f86fe` 合并树上：`py_compile`、`python3 test/unit/gemini-host-evidence.py`（原生 Linux）rc=0、`node --test test/unit/gemini-host.test.mjs` 57/57；dev 自该基线以来与 `gemini-host*` 无交集。
  - 未验证：真实 Gemini 账号与真实 `agy` 拉取目录并发起出图请求；`ph24`。本 PR 只改仓库内开源宿主脚本，不涉及闭源 CRAGGemini 载荷与钉选。

## 2.0.81 — 2026-12-08 · Rust 数据面 CRAG License KVM-only 校验、嵌套 `vm.runtime.*` 路径与 `Blocked` 日志补齐（#3497）

- **Rust `kin-gateway` CRAG License 校验、嵌套运行时路径与 `Blocked` 可观测性对齐 Node SSOT**（#3497）：
  - 改前：`VmRuntimeRecord` 与 `runtime_view.rs` 未解析 `is_kvm` 与独立 `guest_machine_id`，`crag_license.rs::load_verified_device` 对非 KVM（Docker）槽位也会比对 `guest_machine_id`/32 位 `fingerprint_machine_id`；Claude CRAG 槽位未读嵌套 `vm.runtime.kernel_socket`，且 `worker_token_file` 缺省回退至 `vms/<id>/worker/config.json` 导致 `crag_uds.rs` 无法落回 `run/internal.token`；`unified.rs` 捕获 `GatewayError::Blocked` 漏写 `usage_logs` 与 Redis `live:recent`。
  - 改后：`models.rs`/`runtime_view.rs` 按 `src/lib/vm/runtime-kind.mjs` 解析 `is_kvm` 与 `guest_machine_id`，`crag_license.rs` 仅在 KVM 槽位校验 `guest_machine_id`（Docker 槽位跳过指纹 ID 交叉比对）；非 Codex 槽位补读 `vm.runtime.kernel_socket` 并按 `socket_dir/internal.token` → `vms/<id>/run/internal.token` → `vms/<id>/run/worker.token` → `None` 回退；`unified.rs` 在 `GatewayError::Blocked` 分支补齐对齐 `#3490` 规范的 `UsageLogRow`（`final_state = blocked`、`upstream_type = NULL`）并写入 sideband observability 与 `log_sink().enqueue_usage()`。
- **验证**：
  - WSL `cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test --workspace --locked`（669/669 PASS）及 4 项手破验证；PR `#3497` GitHub Actions `changes`/`rust`/`ci` 全绿。

## 2.0.80 — 2026-12-08 · Rust 数据面 `usage_logs` 字段全量对齐 Node SSOT 与管理端链路标签（#3490）

- **Rust `kin-gateway` `usage_logs`（与 `request_attempts`）17 项字段与 Node SSOT 1:1 对齐**（#3490）：
  - 改前：HTTP 200 正常请求在 `usage_logs.upstream_type` 误写入 `via`（`crag-uds` / `codex-uds` / `craggemini`），导致管理端每条 200 日志均显示红色 `错误信息: crag-uds` 横幅；`outbound_session_id` 与 `reasoning_effort` 恒为 `NULL`；`final_state` 写 `completed` 误触 `isCommittedFailure` 橙色 `流内失败` 徽标；`protocol`、`session_id`（无状态 Gemini 被 `gemfp_...` 污染）、`inbound_device_id`、`user_agent`、`has_tools`、`attempt_count`、`model_mismatch`、`stop_reason`、`first_byte_ms`/`first_token_ms`/`generation_ms`、`log_mode`、`api_key_kind`、`group_id` 缺失或不一致；管理端 `VIA_LABELS` 缺少 `crag-uds`/`codex-uds`/`api-direct`。
  - 改后：新增 SSOT `gateway-upstream/src/log_fields.rs`，统一所有数据面路径（`unified.rs`、`failover.rs`、`proxy.rs`、`p2_routes.rs`）：HTTP 200 及本地拒绝置 `upstream_type = NULL`（仅上游错误解析真实 JSON `error.type`/`error.status`）；跨 CRAG/Codex/CRAGGemini 提取实际 `outbound_session_id` 与完整 `reasoning_effort`（含 `output_config.effort`、`thinking.budget_tokens`、`adaptive` 默认强度、Codex `reasoning.effort`、Gemini `thinkingConfig` 与模型档位后缀）；正常完成置 `final_state = verified` 并补齐全部元数据与耗时字段；在 `web/src/features/logs/log-display.ts` 补齐 `crag-uds`/`codex-uds`/`api-direct` 友好标签。
- **验证**：
  - WSL `cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、`cargo +1.86.0 test -p gateway-store -p gateway-upstream -p gateway-bin --lib`（`gateway-bin` 29/29、`gateway-store` 32/32、`gateway-upstream` 115/115）；`pnpm -C web prettier --check` / `typecheck` / `test:ci`（9 文件 143/143）；PR `#3490` GitHub Actions `changes`/`rust`/`web`/`ci` 全绿。

## 2.0.79 — 2026-12-08 · PG18 逻辑备份/恢复修复：JSONB/BYTEA 往返、按在线表列恢复、`--single-transaction`、BackupService 全异步（#3333）

- **PG18 逻辑备份/恢复多处缺陷修复**（#3333）：
  - 改前：①恢复时 JSONB 数组/标量与 BYTEA 往返类型不对；②`TRUNCATE` 只清备份清单里的表，备份之后新建的表残留；③旧备份里已被删除的表/列在恢复时无条件 `INSERT` 而报错；④`readline` 流在异步 DB 操作之前创建；⑤`pg_restore` 未用 `--single-transaction`；⑥`BackupService` 仍走同步 `repo.insert/get/list`，retention 清理同步。
  - 改后：`coercePgRestoreValue` 按列类型还原 JSON/BYTEA；dump 与 restore 都读在线表/列清单（排除 `schema_migrations`），恢复只写入在线存在的表与列；`readline` 流改在异步准备完成后创建；`pg_restore` 加 `--single-transaction`；`BackupService` 全部改走 `*Async`，retention 先删文件再删记录；备份引擎非 `postgres` 时拒绝恢复；恢复时拒绝并发备份。
  - **行为变化（请注意）**：恢复现在会 `TRUNCATE` **全部**在线表（`RESTART IDENTITY CASCADE`），包括备份清单里没有的表；旧行为只清备份里出现的表。这是“恢复 = 回到备份时刻”的语义，但与旧版不同；上线后请先在非生产库演练一次恢复。
  - 已知缺口：手破 10 项拦下 6 项（JSONB、BYTEA、`--single-transaction`、引擎不匹配拒绝、retention 删文件与删记录）；存活 4 项——两项为等价变异（流式路径与 `insertPgRestoreRows` 各有一道在线表过滤；dump 是否含 `schema_migrations` 在恢复端本就被跳过），**两项为真缺口：已删除的“列”无用例**（用例只注入了已删除的表）、**恢复时拒绝并发备份无用例**。
- **验证**：
  - 在 `origin/dev` `d70e42fdf` 合并树上：`node --check` / `biome format`、`npm run test:ci`（13 文件）、`backup-service.test.mjs` 15/15（真实 PG18 往返，0 跳过）、关联 2 个测试文件通过。
  - 未验证：本机没有 `pg_dump` / `pg_restore`，`--single-transaction` 路径只验了参数，没有真实调用工具恢复 `.pgdump`；生产规模数据恢复演练；`ph24`。

## 2.0.78 — 2026-12-08 · Rust 数据面 UTF-8 切片防护收口与 observability_flusher panic 隔离（#3469）

- **补齐剩余 UTF-8 多字节切片边界防护并为 `observability_flusher` 加上 `catch_unwind`**（#3469）：
  - 改前：`gateway-upstream/src/pricing.rs` 的 `strip_preview_suffix`、`gateway-bin/src/p2_routes.rs` 的 `parse_iso_timestamp` 时区偏移解析直接按字节下标切 `&str`；`gateway-bin/src/wiring.rs` 中 `observability_flusher` 和 `gateway-store/src/observability.rs` 中单条证据序列化/脱敏未包 `catch_unwind`，异常 panic 会直接终止后台证据落盘循环。
  - 改后：上述切片统一改用字节视图或 `.get(..)?` 边界检查，保留 `#3472` 的 `normalize_evidence_day` 路径穿越校验，并为 `observability_flusher` 及单条证据序列化/脱敏增加 `catch_unwind` 隔离与多字节 UTF-8 回归测试。
- **验证**：
  - WSL `cargo +1.86.0 fmt --check`、`cargo +1.86.0 clippy --workspace --all-targets -- -D warnings`、6 个相关 crate 单测（含 `gateway-upstream` 109/109、`gateway-bin`/`gateway-platform`/`gateway-proto`/`gateway-store`/`gateway-risk`）及 GitHub Actions `rust` / `ci` 全绿。

## 2.0.77 — 2026-12-08 · Rust 数据面剩余 UTF-8 多字节字符串切片 panic 清理与证据日期目录校验（#3472）

- **清除 Rust 工作区剩余 6 处按字节下标切片 `&str` 的 panic，并校验证据日期目录格式**（#3472）：
  - 改前：多字节字符（中文等）落在 `[..N]` 切片边界内时 Rust 会 panic（`byte index N is not a char boundary`）；涉及 `cc_native.rs`、`codex_oauth.rs`、`rules.rs`（`[1m]` / `-fast` / `openrouter/` 前后缀判断）与 `gateway-upstream/src/error.rs` 的 RFC3339 偏移解析；`gateway-store` 的 `normalize_evidence_day` 直接切 `captured_at[..10]`，非法 `created_at` 既可能 panic，也缺少对证据日期目录的格式校验。
  - 改后：上述位置改用安全的字符边界/ASCII 判断；`normalize_evidence_day` 校验日期格式，防止非法值进入证据目录路径（路径穿越）。接续 v2.0.72（#3464）同类修复。
  - 来源与验收：该 PR 由另一会话验收并合入（PR 上有其完整验收评论：Rust 全工作区 fmt / clippy / test、`store_integration` 18/18 on PG18 + Redis 8、两项手破均 FAIL 后恢复 PASS）；本版发版会话未重复验证，只核对了未发布合并列表仅含该 PR。
- **验证**：
  - 见 #3472 评论：`cargo +1.86.0 fmt --check` / `clippy --workspace --all-targets -- -D warnings` / `test --workspace --locked` 全部通过；手破 `normalize_evidence_day` 回退切片、移除 `parse_rfc3339_ms` 的 ASCII 守卫，各被对应用例拦下。
  - 未验证：本发版会话未独立复跑；Node / Web / Go 测试（本 PR 不涉及）；`ph24` 金丝雀。

## 2.0.76 — 2026-12-08 · 管理端 CRAGGemini 套餐预览按所选 SKU 报价（#3313）

- **管理端 CRAGGemini 套餐预览显示所选 SKU 的实际应付金额**（#3313）：
  - 改前：管理员选 ¥500 固定套餐、一次性授权费 ¥100、自定义槽位最低 ¥20 时，预览显示新用户应付 ¥120（取了自定义槽位的最低价，而不是所选 SKU 的报价）。
  - 改后：报价与卡片选中状态使用同一个购买选项（固定套餐 / 自定义槽位 / 单独购买永久授权）：新用户无优惠 ¥600，已豁免授权费的老用户 ¥500；售罄或缺价不显示应付金额，超订单上限给提示，仅对允许续费的选项展示锁价续费说明。仅涉及管理端预览，订单结算与供应商报价接口不变。
- **验证**：
  - 在 `origin/dev` `ff0c256ad` 合并树上：`prettier --check`、`tsc -b`、`eslint`、`vite build` 通过；`vitest run src/features/billing` 195/195（基线 185/185，净增 10 例）；`web test:ci` 9 个核心文件 143/143；PR 的 10 个新用例在基线实现上全部失败、修复后通过。
  - 未验证：浏览器实机预览；逐规则变异手破（展示逻辑，不含放行判定）。

## 2.0.75 — 2026-12-08 · API 密钥达限即时落库不再整行覆盖，请求数/消费窗口达限时驱逐缓存并广播（#3310）

- **API 密钥额度/窗口达限路径的两处修复**（#3310）：
  - 改前：①`ApiKeyStore._applyDeltaSyncImmediate` 在 USD 额度耗尽时用整行 `repo.update({...rec, status:'quota_exhausted'})`，读行与写行之间并发的管理员编辑或异步用量增量会被旧快照覆盖；②Write-Behind 即时落库分支对请求数上限与 5h/1d/7d 消费窗口上限命中时 `status` 仍为 `active`，既不驱逐缓存、还先 `putSync`，兄弟实例的 L1/L2 继续命中“未超限”的旧缓存，存在超额透支窗口。
  - 改后：`ApiKeysRepo` 新增 `markQuotaExhausted`（单列条件更新 `WHERE status='active' AND deleted_at IS NULL`，PG 下 `RETURNING *` 并发出完整 `api_keys` 状态变更通知）；`ApiKeyStore` 新增 `_isQuotaOrWindowCapReached`，USD / 请求数 / 消费窗口任一命中，即时分支、直写分支与 `flushPendingUsage` 批量分支统一驱逐 L1+L2 并广播失效，不再 `putSync`；调用方 `nowMs` 透传到 `recordUsage`。不改计费口径。
  - 已知缺口：手破 8 项拦下 4 项——第二个修复（请求数/窗口达限驱逐缓存）被完整守住；第一个修复（整行覆盖竞态）真实但窗口很窄，PR 的并发用例在 `recordUsage` 之前改库，对新旧写法不敏感，没有交错执行的用例（手破 K1 存活）；另 `status='active'` 条件、非 Write-Behind 直写分支的达限失效、`nowMs` 透传无专用用例。
- **验证**：
  - 在 `origin/dev` `3832f8d96` 合并树上：`node --check` / `biome format`、`npm run test:ci`（13 文件）、`api-keys.test.mjs` 20/20（PG18 实库，0 跳过）、关联 26 个测试文件全部通过。
  - 未验证：多实例 + 真实 Redis 的跨节点失效端到端；Node 22 容器复跑；`ph24` 金丝雀。上线后观察请求数/消费窗口达限时兄弟实例立即拦截（402/429），无多扣或漏拦。

## 2.0.74 — 2026-12-08 · 池故障转移：CRAG 本地运行时队列满/超时下 `keep_session_home` 等待与 504 签名保留（#3402）

- **CRAG 本地运行时队列拒绝（503 `runtime_queue_full` / 504 `runtime_queue_timeout`）不再让 `keep_session_home` 会话首跳终败或外溢，504 队列超时签名正确上报**（#3402）：
  - 改前：`failover-runner.mjs` 的 `keep_session_home` 仅在 `policy.reason === 'slot_busy'` 时“等待本机内核而不外溢”；运行时队列拒绝的两个原因不被识别，会话被判终败或把转录外溢到别的节点；504 队列超时签名只在 503 路径提取子分类，上报 Rust 时降级为 `slot_busy`。
  - 改后：新增 `isZeroExecutionSlotBusyReason`（`slot_busy` / `runtime_queue_full` / `runtime_queue_timeout`）用于等待判定与 `budget.noteSwitch` 的 `spill` 判定；失败报告对 504 也做子类判定，但仅在来源为 `local_kernel_queue`（或 503）时采用，普通上游 504 保持原有 timeout 语义；`attemptDiagnostics` 在 `runtime_queue_timeout` 时取策略原因作回退码。
  - 已知缺口：手破 7 项拦下 4 项（等待判定与 504 签名均被守住），存活 3 项为次要路径——诊断回退码、`local_kernel_queue` 来源守卫、`spill` 预算判定，目前无专用用例。
- **验证**：
  - 在最新 `dev`（`3130bc044`）合并树上：`node --check` / `biome format`、`npm run test:ci`（13 文件）、`failover-runner.test.mjs` 136/136、关联 34 个测试文件全部通过。
  - 未验证：真实 CRAG 内核制造运行时队列满/超时；Node 22 容器复跑；`ph24` 金丝雀。上线后观察 CRAG 本地队列满时 `keep_session_home` 会话不再首跳终败或外溢。

## 2.0.73 — 2026-12-08 · Rust 网关只读/计数路由 RPM 探查与统一路由回落 Node 的 RPM 回滚（#3442）

- **Rust `kin-gateway` 在 `/v1/models`、`/v1/usage`、`count_tokens` 上不再消耗推理 RPM 名额，统一路由回落 Node 时回滚预扣**（#3442）：
  - 改前：Rust 这三类只读/计数路由走 `check_and_incr_rpm`，每次消耗 1 个 RPM；Node 同路径走 `canAcceptAsync`（`getRpmCount` 只探查、不消耗）。低 RPM（1–2）的密钥在推理前先查模型或 `count_tokens`，会被误判 `429 api_key_rate_limit`。统一 HTTP 在 `UnifiedExecutionOutcome::FallbackToNode` 时已预扣 RPM，交给 Node 后 `acquireAsync` 再扣一次，同一名额计两次。
  - 改后：`gateway-store` 新增 `AuthStore::check_rpm_peek`（Redis `GET` 探查，键与消耗路径一致）与 `rollback_rpm`（按 `reset_at_ms` 精确桶的钳位 Lua `DECR` / 本地桶饱和减）；`gateway-bin` 的 `handle_models_route`、`handle_user_usage` 与 `count_tokens` 端点改走 `authenticate_and_peek_quota`；`FallbackToNode` 与并发上限拒绝时回滚预扣的 RPM。
  - 已知偏离与缺口：并发上限拒绝时退还 RPM 是对 Node 的有意偏离（Node `acquireAsync` 先扣 RPM、并发拒绝后不回滚），该路径没有用例覆盖；Redis 路径只验证了回滚 Lua 脚本语义，没有经 Rust 代码在 Redis 8 上端到端跑过。
- **验证**：
  - 在含 #3464 的最新 `dev`（`249fba6dc`）合并树上：`cargo +1.86.0 fmt --check`、`clippy --workspace --all-targets --locked -- -D warnings`、`test --workspace --locked`（43 套件，647 passed / 0 failed）全部通过。
  - 手破 6 项拦下 5 项（models / usage / `count_tokens` 仍消耗、去掉 `FallbackToNode` 回滚、`rollback_rpm` 空操作各被对应断言拦下），存活 1 项即并发上限拒绝退款。
  - 未验证：真实 `kin-gateway` 二进制对真实 Redis 的端到端；`ph24` 金丝雀。上线后观察低 RPM 密钥查询 `/v1/models` 不再 429、Node 回落请求的 RPM 计数不再翻倍。

## 2.0.72 — 2026-12-08 · Rust Observability / Parser 多字节 UTF-8 切片 Panic 根治（#3464）

- **根除 Rust `kin-gateway` 多字节 UTF-8 字符串字节切片 Panic**（#3464）：
  - 修复 `scheduler/crates/gateway-store/src/observability.rs:1367` 在 `redact_secret_tokens_in_str` 中对 `&str` 裸切 `rest[..7].eq_ignore_ascii_case("bearer ")` 导致含中文/全角破折号（`—`）请求触发 Tokio worker panic 中断 `observability_flusher` 的 P0 缺陷，改用 `.as_bytes()` 安全字节切片并补齐精确复现单测；
  - 同步加固 `gateway-proto/src/inbound.rs:1168` 与 `gateway-upstream/src/unified.rs:1245/1248/1279/1282` 同类不安全 `&str[..N].eq_ignore_ascii_case(...)` 切片。
- **验证**：
  - `cargo fmt --check`、`cargo clippy -p gateway-store -p gateway-proto -p gateway-upstream --all-targets -- -D warnings`、精确复现单测与 GitHub Actions `changes`/`rust`/`ci` 全绿。

## 2.0.71 — 2026-12-08 · Rust Claude 4.5/4.8 Adaptive Thinking 判定与 `clear_thinking_20251015` 门控修复（#3456）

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

交流：[t.me/VM2API](https://t.me/VM2API)
