# Gemini 宿主机候选

Linux amd64 的一键安装会准备好 Gemini（Antigravity CLI）的宿主环境；闭源的 CRAGGemini 内核不公开分发，订阅后在面板下载安装，也可以使用自行保管的本地签名载荷。管理员在「导入 → Gemini」激活并创建宿主环境，再从「虚拟机」页管理账号。该组件不创建 VM、Docker 槽或 VM 调度记录。Docker 控制面通过只读挂载的 Unix socket 目录连接宿主服务；不支持 ARM64 或远端集群。

## 订阅与安装内核

1. 新机器执行 `deploy/install.sh install`，或在已有部署上执行 `deploy/install.sh prepare-gemini`。它们准备维护服务、宿主依赖、`bwrap` 的 AppArmor 权限、目录与 `vm2api-gemini.service`，不下载 CRAGGemini 内核。`--no-install-deps` 只列出缺少的依赖；`--no-start` 跳过全部 Gemini 准备。一键升级不会给没有启用过 Gemini 的机器增加这些服务。
2. 在面板「订阅 CRAG」兑换 `CRAGR1.…` 或下单。兑换、状态同步、续费和订单取回都不需要先安装内核，也不需要 Gemini 宿主服务在运行：没有安装内核时，订阅使用 [`deploy/payload.json`](../deploy/payload.json) 中 `geminiPublicKeyPin` 固定的发行公钥校验授权。内核已安装但校验失败，或 `KIN_GEMINI_PUBLIC_KEY_FILE` 指定的公钥无效时，订阅返回 `409 gemini_subscription_package_unready`，不会改用固定公钥。
3. 在「设置 → Google → 宿主」或「内核管理」下载安装 CRAGGemini 内核。维护服务凭订阅下载，验签后安装，并按内核清单的 `min_agy_version` 一起安装 `agy`。没有有效订阅时返回 `gemini_purchase_required`。

`agy` 不在一键安装时预先下载：它需要的版本由内核清单决定，归档约 130 MB，提前下载的版本可能与内核不匹配。

## 本地载荷安装与激活

1. 在有 `systemd` 的 Linux amd64 宿主使用 `deploy/install.sh prepare-gemini --gemini-payload-source DIR` 指定自行保管的本地签名载荷。CRAGGemini `0.6.49` 将 `min_agy_version` 与 `calibrated_agy_version` 绑定到 `1.6.0`；vm2api 新安装默认使用**未修改的官方原版** Antigravity CLI `1.6.0`（保留官方可执行文件逐字节一致，不改写认证资格检查），并在一键安装、一键升级、`prepare-gemini` 与维护更新/修复时按载荷 `manifest.json` 的 `min_agy_version` 自动对齐或升级宿主机 `agy`（已满足最低版本的受支持 `agy` 直接复用，低于最低版本如 `1.5.27` 升级到 `0.6.49` 时自动校验并原子升级至 `1.6.0`，任一步失败保留原文件）。安装器验签后原子安装到 `share/gemini/current`。未提供本地来源时，只准备宿主环境，内核按上一节在订阅后下载。
2. 面板显示「已安装，等待兑换」或进入订阅模式后，可在「订阅 CRAG」或「导入 → Gemini」兑换宿主级叠加凭证 `CRAGR1.…`（兑换后在环境「账号」页绑定/释放 CRAGGemini 席位），或兼容旧版清单兑换码 `CGG1-…`。激活绑定到宿主安装或宿主标识；错误码不会解锁，服务重启保留激活。明文码不入库、不持久化。激活不代替 Google 授权，也不会自动把账号加入调度。
3. Google OAuth、常驻推理和交互终端还需要 `ip`、`nft`、`setpriv`、支持非特权用户命名空间的 `bwrap`、vm2api 自带的 `kin-egress`、IPv4 转发和绑定的 SOCKS5 代理；交互终端（及回退 TUI 启动路径）还需 `openvt`（kbd）和可分配的 Linux 虚拟控制台。常驻 OAuth 推理采用 CRAGGemini 进程池模式（按环境 `max_concurrency` 分配独立 PTY 槽位并共享同一隔离网络命名空间租约），不再每回合抢占宿主虚拟控制台；预留服务配置中的 UID/GID 区间与 `198.18.252.0/27`，不要为此开放直连或调整全局转发策略。
4. 安装器不覆盖已有载荷（包括旧 `rc.1`），也不覆盖 `/etc/vm2api` 的手工信任设置。本地载荷使用 `prepare-gemini --gemini-payload-source DIR`，并在 `/etc/vm2api/gemini-ed25519.pub` 配置该载荷的受信公钥；已有手工兑换校验配置仍适用。载荷源目录及其父路径须由 root 所有且不可由非 root 写入，不可放在 `/tmp`。
5. `--no-start` 跳过服务及准备。Gemini 失败不阻断控制面安装或升级。「设置 → Google → 宿主」集中显示宿主状态、诊断、安装/修复、推理环境恢复、CLI/CRAGGemini 兼容版本更新与回滚；操作由独立 root 维护服务执行。缺少维护组件时，页面会提示先在宿主初始化，不能以网页按钮绕过权限。自定义安装目录可用 `sudo bash /path/to/vm2api/deploy/install.sh prepare-gemini --dir /path/to/vm2api`。安装目录只由宿主管理员选择，不从维护 API 接收。详见 [维护与版本管理](gemini-maintenance.md)。独立 Node 网关须具备 `vm2api` 组权限；Docker 部署使用更新后的两个 socket 目录挂载。
6. 第 2 步的授权码在发行机对已签名、已解包的载荷签发。签发脚本不在主线，在 `legacy-node` 分支的 `legacy/scripts/issue-gemini-release-code.mjs`：

   ```sh
   node legacy/scripts/issue-gemini-release-code.mjs --source /path/to/signed-payload \
     --public-key /path/to/trusted-public-key --release-dir /path/to/private-release-records
   ```

   同一签名清单在同一私有发行目录只生成一个授权码。保留 `.code` 文件并私下交付授权码；仅将对应 `.json` 校验配置以 root 所有、`0600` 权限安装到宿主 `/etc/vm2api/gemini-release.json`，不提交明文授权码，也不要把签发私钥放到部署机。更换校验配置不会沿用旧版激活。

### 自部署获取签名载荷、公钥与授权码的渠道

- **签名载荷与验签公钥**：订阅后由面板下载，或通过 `--gemini-payload-source DIR` 提供本地签名产物及其验签公钥。发行公钥的大小和 SHA-256 摘要随 [`deploy/payload.json`](../deploy/payload.json) 的 `geminiPublicKeyPin` 提供，用于载荷的信任校验，以及安装内核之前的订阅校验；该键不包含下载 tag、资产列表或 URL。
- **宿主报 `payload_state: not_configured` / `gemini_payload_source_missing`**：还没有安装内核，订阅后在「设置 → Google → 宿主」下载安装。
- **宿主报 `gemini_public_key_missing`**：使用本地签名载荷时，确认已提供匹配的验签公钥，再执行 `prepare-gemini --gemini-payload-source DIR`；重新执行不会自动获取载荷或公钥。
- **授权凭证（需单独获取并在面板兑换）**：本地载荷的验签不代替授权；激活推理所需的宿主订阅兑换码 `CRAGR1.…`（或兼容旧版清单的 `CGG1-…`）需通过官方 CRAG 订阅或维护者渠道单独获取，并在面板「订阅 CRAG」或「导入 → Gemini」兑换激活。上方第 6 步的签发脚本仅适用于自建发行方私下签发自管载荷。

## 导入与验收边界

- 在面板为环境选平台所有的可用 IPv4 SOCKS5 节点。宿主服务使用独立 UID、文件系统隔离和独立网络命名空间；`agy` 无直连规则，只有 `kin-egress` 可向选定 SOCKS5 的地址和端口建立出站连接。首版不接直连、HTTP 代理或域名型代理端点。
- **Google OAuth**：打开 CLI 生成的官方链接，回填授权码或完整回调链接。完整链接的 `state` 必须匹配当前授权尝试。CLI 持有凭据；不在面板填写 Google 密码、访问令牌或刷新令牌。尝试最多 5 分钟；停用或删除可取消等待中的授权。
- **启动 Gemini**：从已完成 Google 授权的账号详情打开 `agy` 终端，沿用该账号的隔离 HOME 和 SOCKS5 代理。终端仅在启动阶段把 CLI 的 Google OAuth 菜单视为需要重新授权；会话中的同名文本正常显示，不改变账号授权状态。终端使用计划模式启动，关闭终端即结束进程；不创建 VM，不启用公共推理或计费。反代须为该终端透传 WebSocket，见 [nginx 终端配置](nginx-shell.md)。
- **账号文件导入（Antigravity Tools / CPA / sub2api）**：在「导入 → Gemini」选择 Antigravity Tools、CLIProxyAPI（CPA，`antigravity` / `gemini` 认证文件）或 sub2api（单账号或批量导出 JSON，多账号时可选择单个）导出的账号 JSON 文件、填写环境名称并绑定平台代理。OAuth 凭据仅发送访问令牌及其 Unix 秒过期时间，不上传刷新令牌、账号名或配额快照；宿主经该代理向 Google 验证账号身份和 Code Assist 权限，成功后才保存凭据并显示账号、模型与额度，过期后重新进行 Google 授权（此方式不启用 OAuth 推理）。导出文件里的 Gemini API Key 账号会被跳过，其他账号照常导入。
- **Gemini API Key 环境已下线**：面板新建、更换凭据、导入账号文件和导入环境包都拒绝 API Key（错误码 `gemini_api_key_retired`）。要用 Gemini API Key，请在「API 渠道」新建渠道，协议选 Gemini。此前建立的 API Key 环境保留环境和密钥，列表显示“已停用，请改用 API 渠道”，不参与调度和测试，仍可查看、导出和删除；导出的环境包含 API Key，但不能再导回 Gemini 环境。
- **虚拟机 → Gemini → 详情 → 代理**：可查看、测通或换绑 IPv4 SOCKS5。测通请求只检查能否经绑定代理连接 Google，不发送账号凭据。换绑会清除已有模型和账号数据快照，不删除登录；授权、CLI 终端或测试运行时不得换绑。
- **详情 → 测试**：先拉取模型，再选择模型发送单条纯文本测试。OAuth 使用隔离的官方 `agy models` 发现模型；推理时复用或自动预热该环境的 CRAGGemini 常驻进程池（同一私有 HOME 与绑定代理命名空间内的 `craggemini --pool-size` 及各槽位 `agy` 实例），经 `LD_PRELOAD` 原生输入桥接收请求并返回 Gemini SSE。请求只用当前账号及绑定代理，不切换账号、不回落直连。测试不计入 vm2api 密钥扣费，但可能消耗 Google 侧用量。
- 各种导入方式都在 VM 页显示环境、代理绑定、授权状态、载荷版本和可读取的数据。「刷新数据」经绑定代理读取 Google 响应：OAuth 按可用权限读取账号、项目、订阅、模型、配额及 Credits。展开 OAuth 账号可看共享额度的 5 小时和每周窗口、使用比例、剩余比例和重置时间；共享窗口未返回仍可看逐模型额度。两类读数不叠加，未返回比例不显示为零，旧数据标明读取失败后的快照时间。额度和 Credits 不代表本地调用量或费用。持有 `refresh_token` 的官方 OAuth 环境在过期前支持经绑定代理自动续票；仅含短期 `access_token` 的导入文件或刷新被上游拒绝时仍需重新授权。宿主服务的状态目录不纳入 VM 包或面板备份。
- OAuth 授权、拉取模型和推理是不同检查。Google 若拒绝当前账号的地区或资格，测试与网关会按上游诊断返回 `gemini_location_unsupported`、`gemini_account_verification_required` 或 `gemini_account_ineligible`，不会触发自动换号或换代理；不要把有模型列表当作推理就绪。
- 可使用非 root 账号运行 `bash test/deploy/gemini-host-egress-smoke.sh /absolute/path/kin-egress`，在一次性 Linux 命名空间用 `iptables` 模拟 Docker 的默认转发丢弃策略，检查选定 SOCKS5 的透明转发、转发器退出后失败和网络清理。该测试不访问 Google 或主机代理池。
- 有签名产物时，可在带 Python 的一次性 Linux amd64 容器内以 root 运行 `bash test/deploy/gemini-host-install-smoke.sh /path/to/signed-payload /path/to/public-key`。断网烟测覆盖验签、传统手工安装、默认预装后锁定、拒绝无效兑换码和激活重启持久化。
- 原生 worker 和 `agy` 必须在同一个沙箱 PID 命名空间和 `/proc` 内运行，以便 worker 用 Unix socket 对端 PID 核对 `agy` 的控制台与二进制摘要。可在有空闲 VT、装有 `openvt`、`bwrap`、`setpriv` 的一次性 Linux amd64 客机内断网运行 `sudo python3 -B test/deploy/gemini-host-native-launch-smoke.py /path/to/verified-payload`，验证真实 launcher 握手及模拟上游回合完成。

## 使用专用密钥调度

激活内核后，通过官方 CLI 完成 Google OAuth，再在账号「详情 → 测试」拉取模型并试聊。用账号文件导入的短期凭据只能查看已验证的账号数据，不能调度推理；需完成官方 CLI OAuth 后再拉取模型。

管理员创建的 Gemini 专用密钥可以通过 `GET /v1/models` 与 `GET /v1beta/models` 查询模型，并使用已授权且已拉取该模型的 Google OAuth 环境。协议入口包括 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages、Google `generateContent` / `streamGenerateContent`，以及兼容旧客户端的 `/v1/gemini/sessions/:id`。其中 Google Gemini 在策略与公开目录中统一抽象为基础模型 ID（不公开 `-(minimal|low|medium|high|xhigh)` 分档后缀；第三方 Antigravity 发现模型如 `ag-*` 仍保留原名独立分组），`/v1/models` 同步附带 Anthropic 对齐的 `capabilities.thinking` / `capabilities.effort` / `supported_efforts` 与上限字段，缺省思考等级为 `medium`（若模型无 `medium` 档则取其支持的最低档，档位为空时回落 `medium`；图像等非思考模型为关闭）。调用方直接传基础模型 ID 与 `thinkingLevel` / `reasoning_effort` / `output_config.effort`（旧分档 ID 仍做兼容解析）。

公开网关的原生适配支持多轮对话历史、`systemInstruction`（系统指令）、函数工具声明与工具结果（`tools` / `toolConfig`）、常用生成参数（`generationConfig`）以及内联多模态输入（请求体上限 64 MiB，SHM 请求缓冲默认 `16 MiB`）；超出 `NATIVE_CAPABILITIES` 范围的字段仍会明确拒绝，不静默丢弃。Anthropic `/v1/messages` 与 `/v1/messages/count_tokens` 同步支持带任意 `<provider>/` 前缀的 Gemini 模型（如 `gemini-vm/gemini-4-neon`，亦兼容旧分档别名 `gemini-vm/gemini-4-hydrogen-high`），放行 `master` 密钥及绑定含 Gemini 成员分组池的受管密钥。CRAGGemini 原生 worker 内部使用 SSE：面向 JSON 请求的公开协议收齐完整回合后再组装对应 JSON，流式端点在预提交缓冲确认可见输出后再提交下游响应头与 SSE 帧（提交后发送保活心跳）。Google API 错误和 OpenAI/Anthropic 错误按各自协议形状映射。走本地宿主时，单条用户消息的文字另有 4 MiB 上限，超过返回 HTTP 400，图片等附件不计入。

对于 Anthropic Messages、OpenAI Chat Completions 和 OpenAI Responses，省略 `stream` 或显式传入 `stream: false` 都返回完整 JSON；内部 SSE 不改变公开响应的格式。只有显式的 `false` 会被改写为 `true` 送入内核，其他非布尔值（如 `null`）原样交给内核拒绝。

OAuth 环境仍由 Gemini host 管理 token、HOME 和代理绑定；请求进入复用的 `PoolScheduler` 账号平衡、in-flight 并发预留和 unit-circuit 状态。每个环境支持配置 `max_concurrency`（`1–64`，默认跟随 `routing.gemini.pool.max_concurrency_per_account`，缺省为 `10`），默认单回合超时 `timeout_ms=300000`、流式空闲超时 `idle_timeout_ms=180000`；另支持可热重载的 `agy -p /usage --output-format json` 定期额度探测（`routing.gemini.pool.usage_probe_interval_secs` 默认 `60`，`0` 为关闭、非 0 范围 `15–3600` 秒；`usage_probe_concurrency` 默认 `2`，`1–8`；`usage_probe_timeout_ms` 默认 `20000`，`5000–60000`；`usage_probe_account_ids` 默认 `[]` 自动轮询全部已授权 OAuth 环境，非空则仅轮询指定账号）。达到本环境并发上限时在其他符合模型和代理条件的环境中选择。尚未向客户端产出输出前遇到配额限流、空/异常终态输出或上游 `502`/`503`/`504` 等可重试故障时，调度器按 `max_account_switches`（默认 `3` 次）自动切换其他可用环境；遇到 `409` 会话冲突时按规则派生恢复会话并附带 `X-Craggemini-Session-Reset: 1` 重试（并发派生的无头会话隔离到独立随机会话，避免误取消兄弟请求）；一旦回合已产出输出，后续中断或失败不再自动重放到另一账号，客户端应按错误码决定是否重试。每个环境使用自身已绑定 SOCKS5 与独立网络命名空间；模型白名单及 Gemini API key 限额照常执行。

### 管理员诊断接口

前缀 `/api/panel/gemini/environments/:id`，使用面板管理员鉴权。下面列出响应的 `data` 字段；错误使用 `error.code` 和 `error.message`。

| 方法与路径                  | 请求                                                 | 响应                                                                    |
| --------------------------- | ---------------------------------------------------- | ----------------------------------------------------------------------- |
| `PUT /concurrency`          | `{max_concurrency}`，`1–64` 整数                     | 环境视图，含更新后的 `max_concurrency`                                  |
| `POST /proxy/probe`         | 无                                                   | `ok`、`latency_ms`，失败附 `code`                                       |
| `PUT /proxy`                | `{proxy_id}`                                         | 环境视图；目标代理的 Gemini 席位已被别的环境占满时 `409 gemini_proxy_seat_taken`（见 `bind_limit_gemini`） |
| `POST /models`              | 无                                                                | 环境视图，含 `models`、`models_discovered` 及可选 `model_efforts`       |
| `POST /usage`               | 无（单账号单飞去重，宿主在独立临时沙箱 `HOME` 执行 `agy -p /usage --output-format json`，失败保留上次有效额度） | `{ok,id,source:'agy_usage',environment,probe}`                          |
| `POST /test-chat`           | `{model,prompt,effort?}`，限现拉模型和 4096 UTF-8 字节提示词；`effort` 可选 | `{run_id}`                                                              |
| `GET /test-chat/:run_id`    | 无                                                   | `{state,text,usage?,error?}`，状态为 `running`、`completed` 或 `failed` |
| `DELETE /test-chat/:run_id` | 无                                                   | `{cancelled:true}`                                                      |

另有监控器全局端点（同样仅面板管理员可访问）：`GET /api/panel/gemini/usage-probe` 返回定时监控器状态与当前 `usage_probe_*` 策略；`POST /api/panel/gemini/usage-probe` 支持 `{id}` 单账号触发或 `{account_ids?}` / `{}` 立即执行一轮探测。

`run_id` 绑定环境，结果只在宿主内存短暂保留。这不是公开模型网关，不接收工具、多轮历史或多模态请求。上游未返回计数时不推算用量。

## 旧分档策略升级

升级会把 Google 分档 ID 折叠到基础模型行，逐档开关与别名保存在该行的 `effort_overrides`。策略 v5 会一次性将已启用、支持思考与 effort、档位非空且默认值等于最低档的模型改为优先 `medium`（无 `medium` 则仍取最低档），保留 pinned 标志；其他已保存值保持原样。没有保存值时也优先 `medium`，无 `medium` 则取最低档，档位为空时回落 `medium`。例如：

| 升级前 ID / 设置 | 升级后基础 ID | 档位 | 启用状态 / 行为 |
| --- | --- | --- | --- |
| `gemini-4-hydrogen`，启用，默认 `medium` | `gemini-4-hydrogen` | 未指定 | 保持启用及默认 `medium` |
| `gemini-4-hydrogen-low`，启用 | `gemini-4-hydrogen` | `low` | 保持启用 |
| `gemini-4-hydrogen-high`，禁用 | `gemini-4-hydrogen` | `high` | 旧 ID 和基础 ID + 显式 `high` 都拒绝 |
| `gemini-4-hydrogen-high`，启用，别名 `premium` | `gemini-4-hydrogen` | `high` | 别名保留 `high`，不会改选 `low` |

模型能力表内的显式档位仅分配到支持该档位的账号；没有匹配账号时请求失败。模型本身不支持的档位保留既有归一化规则，例如 Carbon 的 `xhigh → high`。未指定档位时才应用默认值及账号可用档位。基础模型账号仍受旧分档额度限制。Key 白名单中的旧分档 ID 会使基础模型出现在模型目录中，推理授权仍检查请求中的原始 ID，不自动放行其他档位。

## 协议适配与原生边界

Antigravity 每个环境同一时间只允许一个活跃回合。使用共享 Redis 的网关还会协调共用资源的回合；已配置的 Redis 不可用时不会回退到进程内互斥。客户端断开后，只有确认取消成功才立即释放资源，未确认时等待租约过期。

| 设计项     | vm2api 行为                                                                                                          |
| ---------- | -------------------------------------------------------------------------------------------------------------------- |
| 入口与额度 | Gemini 会话使用独立入口，不与 Claude、Codex 或 API 直连混合调度。额度按共享组展示 5 小时和每周窗口，逐模型读数单列。 |
| 协议适配   | 请求先归一化再派发到官方 `agy` 的原生桥，只接受桥明确支持的字段与能力。                                              |

公开网关通过 `/infer-target` 协商内核 `/internal/health` 公布的 `capabilities` 与 `protocol_capabilities`：当目标 CRAGGemini 内核声明支持 `anthropic` / `gemini` 内部线协议与 `provider_result_v2` 时，网关直接通过 `X-Craggemini-Wire-Protocol` 零转换透传原生 Anthropic `/v1/messages` 请求或无损透传 `/v1beta` 请求（附带 `X-Craggemini-Provider-Result: 1`，消费并在向客户端输出前严格剥离 `event: kin_provider_result` / `x-kin-provider-result` 终态元数据），并使用按租户、分组池与 API 密钥作用域隔离的确定性会话 ID（`cs_<sha256>`，故障切号/409 恢复派生 `:r<epoch>` 与 `X-Craggemini-Session-Reset: 1`）；对未声明新能力的旧内核，由网关做协议转换兼容回退（含旧内核斜杠转义保护），再由宿主 [`gemini-host.py`](../scripts/gemini-host.py) 校验并组装 `{ request_id, stream: true, body }` 发往常驻 CRAGGemini 池的 `kernel.sock`（`/internal/v1/messages`），由对应槽位的 `agy` 实例经 `LD_PRELOAD` 原生桥执行。不支持的字段明确拒绝，不静默丢弃；宿主与调度器不把首个 HTTP 200 或空/纯思考回合当作成功。

宿主解析 Gemini SSE 时同时接受顶层 `candidates`／`usageMetadata` 和 Code Assist 的 `response` 包装；无有效结束帧仍按失败处理。Unix socket 回归覆盖包装帧的文本、结束原因与用量。CRAGGemini 独立 worker 的真实 OAuth 验证不等于 vm2api 验收：还需将含 Code Assist 捕获修复的签名载荷接入 vm2api，再从网关端发起真实 OAuth 回合。

如果原生回合返回 `gemini_native_worker_unavailable`，在 `journalctl -u vm2api-gemini.service` 查找 `Gemini native child=`。启动器只报告先观测到退出的 `craggemini` 或 `agy`，以及退出码或信号编号，不收集子进程输出、请求内容或凭据。没有记录不代表子进程正常退出，例如启动器自身先中止时可能来不及记录。

缺少子进程退出记录时，日志会退回输出 `wrapper=openvt` 在清理前观测到的退出码或信号；如果当时仍在运行则明确标记 `running_before_cleanup`，不把清理发送的 SIGKILL 当成原故障。

历史 `0.3.0-rc.*` 说明：`0.3.0-rc.3` 为早期引入 Code Assist CCPA 响应捕获修复（`369c209`）时的历史候选基线（当时配套 `agy 1.5.9` 摘要）。新 CRAGGemini `0.6.49` 的 ACP spec 最低与标定版本均为 `1.6.0`；vm2api 保留旧 agy 校验记录供旧载荷维护，但新安装默认选择 `1.6.0`。既有签名清单的验签兼容仍保留；不同签名清单仍需匹配的兑换校验文件，使用同一发行公钥并不代表可继承旧清单的激活。

后续 `agy` 版本升级工作流（可重复离线标定）：
1. 在内核仓库（`antigravity-cli-proxy`）运行 `python3 scripts/calibrate-agy.py --fetch-latest --patch-script /path/to/vm2api/scripts/gemini_agy_patch.py --emit-rust`（或 `--agy-bin <path>`），自动校验官方清单 SHA-512、解析 `.gopclntab` 与 Go `abi.Type` 偏移、验证 4 字节资格补丁唯一命中并生成新版本 `AgyHooksProfile`。
2. 保留旧 Profile（严格按 SHA-256 fail-closed 匹配）并更新内核 `src/acp_spec.json`，在 `vm2api` 侧执行 `node tools/spec/sync-agy-acp-spec.mjs --from-kernel <kernel>/src/acp_spec.json` 保持逐字节一致。
3. 使用 `cli-replay` 双版本 MITM 黄金基线（`--agy-version <old>` 与 `--agy-version <new>`）验收文本、工具、MCP 与生图（`/v1/images/{generations,edits}` 及 Gemini `responseModalities: ["IMAGE"]`）零回归后，再续签发布载荷。
4. 把新版本加入 `scripts/gemini_agy_patch.py` 的 `AGY_SUPPORTED`：官方下载地址、归档大小与 SHA-512、二进制大小、原版 SHA-256 及 `patch_required` 标记（`1.6.0` 起使用未修改官方原版二进制，`patch_required: False`，`patched_sha256 == unpatched_sha256`；旧版 `1.5.x` 保留 `patch_required: True` 供历史载荷维护与回滚）。SHA-256 一律以内核登记值为准并实测复算，不一致就停下，不要凭记忆填值；是否改 `AGY_DEFAULT_VERSION` 另行决定。维护诊断、安装、升级与修复都从这张表取值并结合载荷 `manifest.json` 的 `min_agy_version` 自动决定复用或升级；`fetch-default-gemini.py` 只接受表内版本，不会拉取未登记的官方最新版，显式 `--agy-version` 若低于载荷 `min_agy_version` 会直接拒绝。未在内核登记摘要的版本，宿主只会提醒、推理时被内核拒绝，不算受支持。

宿主缺少 `agy` 文件时返回 `gemini_agy_missing`（硬停，面板指向「修复安装」）；`agy` 存在但摘要不在受支持表内时只在宿主日志里提醒，不拦截创建环境。

可选 PostgreSQL 18 热态存储加速：当宿主机已部署 PostgreSQL 18（`server_version_num >= 180000`）时，可在 root 所有、`0600` 权限的 `/etc/vm2api/gemini-postgres.env`（或 `vm2api-gemini.service` 服务环境变量）中配置 `CRAGGEMINI_PG_URL="postgresql://..."`（兼容别名 `VM2API_GEMINI_PG_URL`）及可选 `CRAGGEMINI_PG_NAMESPACE`。宿主服务在宿主网络命名空间启动受 `SO_PEERCRED` UID 校验保护的只读挂载 Unix socket 桥（`/run/kin/crag-pg/.s.PGSQL.5432`），使运行于隔离 `vm2agy<slot>` 命名空间的 `craggemini` 安全访问 PostgreSQL 18（利用 `UNLOGGED` 热表、原生 `uuidv7()`、`RETURNING OLD.*, NEW.*` 与异步微批回写加速会话粘性、思考签名缓存、冷却状态与回合回执，且不经过外部 SOCKS5 代理）；一次性启动凭据在拉起前即刻解绑销毁，不对 `bwrap` 命令行、`agy` 子进程、错误响应或日志暴露数据库凭据。未配置或目标库暂不可达时，内核无缝回退本地状态存储，不阻断服务启动。

原生 OAuth 回合复用该环境已经完成官方 CLI 登录的私有 HOME，保留 CLI 的 onboarding、项目状态及令牌刷新；仅复制 token 到全新 HOME 不等价于复用登录环境。每回合仍有独立工作目录、原生 socket 和请求身份，并通过 CLI 的仅会话 `--settings` 保持严格工具权限及禁用额外 Credits。主题预览里的 `compilation failed` 是示例文案，不能据此判断运行故障。

对已选中环境的失败回合，调度器必须保留宿主错误码；`gemini_location_unsupported`、`gemini_account_verification_required` 和 `gemini_account_ineligible` 返回 HTTP 403，与上游 `gemini_invalid_request`（HTTP 400）一并计入单账号熔断失败次数（半开探针命中时重新打开熔断）。控制面已不再维护单账号熔断（`gemini:<环境 id>`），账号健康由 Rust 调度器的冷却阶梯负责；`routing.gemini.pool.circuit_failure_threshold` / `circuit_open_ms` 只随策略下发给 CRAGGemini 内核（默认阈值 `0` 即关闭），不跟随 Claude 的 `pool.circuit_*`。排查公网 `503 gemini_host_unavailable` 时应单独跟踪该请求，不能仅凭另一回合的资格拒绝日志归因。

原生 CLI 通过 `--log-file` 写入私有目录的 FIFO，不写入或读取共享 profile 的 `cli.log`。独立排空线程每批最多读取 64 KiB，单行最多保留 4 KiB；不依赖同步宿主请求循环，避免另一条请求阻塞时卡住 CLI 日志写入。线程按固定规则提取结构化 `EligibilityDiagnostic`（地区受限 `gemini_location_unsupported`、需浏览器核验 `gemini_account_verification_required` 及可选 `accounts.google.com` 验证链接、账号无资格 `gemini_account_ineligible`）；未知、超长或跨环境文本不用于归因，原始日志不落盘、不返回客户端。失败终态最多等待 250 ms 获取已经排入 FIFO 的诊断快照；清理时停止并等待线程退出，再回收描述符，避免与 fd 复用竞争。已完成的模型结果优先；否则白名单诊断优先于通用错误。

在一次性 Linux amd64 环境、禁止外部网络的条件下，运行 `sudo python3 -B test/deploy/gemini-host-native-launch-smoke.py PAYLOAD_DIR --fifo-backpressure`。它把 FIFO 缩至 4 KiB，使用固定官方 CLI、`openvt`、`bwrap` 和 loopback 上游，并阻塞真实宿主 HTTP 请求；原生 fixture 回合必须在该请求释放前完成。单元联测另覆盖 256 KiB 日志突发、线程停止、资格错误到公开 HTTP 403 及探针释放；这些测试不代表生产 OAuth 推理已经验收。

## VM 面板的账号状态

账号状态不再把「已保存授权」或「已发现模型」等同于实测可用。卡片、机架、表格、汇总与筛选使用同一口径：

- **授权**：区分未授权、等待授权、官方 Google 授权、已导入 OAuth 凭据、需重新授权和停用；旧的 API Key 环境只显示“已停用，请改用 API 渠道”。导入凭据不等于该环境完成了官方 CLI 授权；对应的原生终端和模型/试聊动作需先完成官方授权。
- **模型与候选条件**：单列模型是否已拉取、是否有可调用模型，以及代理、载荷、激活和宿主工具等已知阻断。候选条件通过不等于已经得到真实回答。
- **最近宿主推理**：只根据已执行回合记录展示未验证、进行中、最近成功、最近失败或已取消，附模型和时间。失败按已知错误区分宿主、代理、地区资格、额度、授权等；未知原因不猜测，也不直接把凭据判为失效。
- **公共 API**：宿主回合成功不等于公共 API 的鉴权、模型映射、调度和协议适配已通过端到端验收。Gemini 的待验证、宿主成功、宿主失败分别分组，不混入普通槽位的「在池/可用」计数。

库存响应的环境项可选包含 `last_inference`，公开字段仅为 `state`、`model`、`started_at`、`finished_at`、`error_code`；不包含提示词、回复、凭据、私有 profile、回合句柄或代理认证指纹。旧宿主未上报该字段时显示未知，不以 `runtime_ready:false` 或缺失结算数据推断推理失败。

宿主只在内存中保留各环境最近一次回合的证据，不是永久可用性保证。授权、模型或配置变化会使旧证据失效；相同代理 ID 下修改端点/凭据也会因内部指纹不匹配而不显示旧证据。恢复完全相同配置时，仍保留的历史记录可能再次显示，原时间不变。宿主重启后重新显示未验证。

状态页只读取既有回合，不会为了显示状态自动发起 Google 请求。用户显式试聊结束后刷新库存，页面会显示所观察到的宿主结果；当前没有生产 Google 推理成功或公共 API 验收的新结论。

## 验收 Codex 的大工具清单

为定位 [#2443](https://github.com/dofastted/vm2api/issues/2443)，分开测两个问题：原生组件能否在长工具清单中选对客户端工具；选对以后，真实客户端能否执行并把结果交还模型。只返回 HTTP 200 不能回答任何一个问题。

1. 记录面板版本、宿主实际加载的 CRAGGemini/agy 版本、模型与客户端版本。在隔离测试环境用官方路由作基线，关闭客户端自动重试；不要在有流量的实例上为对照测试切换镜像。
2. 为一个只读测试工具声明固定名称和 schema，其余均为同一模板生成的无副作用填充工具。固定提示、模型、工具顺序和目标工具的位置，仅增减填充工具，按 namespace 展开后的叶子数分别组成 100、200、400、582 四档。每档各做 10 个独立首轮请求，使用 `tool_choice: auto`，不要强制选工具。只把完整终态中正确的客户端工具调用计作“选对”；没有调用、调用其他工具、流内错误和缺失终态分别记录。
3. 对明确标为可重试的失败，保持该次请求正文不变，仅重试一次，并将结果与原失败配对。每档报告“首轮选对次数 / 10”和“重试选对次数 / 实际重试次数”；没有重试写“未发生”，不要记为 0%。
4. 再做真实 Codex 客户端回环验收：使用独立的临时工作区、临时客户端配置和只读测试 MCP 服务。一个参考清单由 575 个合成 MCP 工具与 16 个客户端内置工具组成，共 591 项；不同客户端版本的内置工具数可能变化，应记录实际数量。分别测试「终端读取工作区里的随机码」和「指定 MCP 工具返回另一个随机码」。随机码只存放在客户端，首次请求与工具声明都不包含答案。依次断言：客户端确实执行了相应工具、后续请求回传其输出、流出现 `response.completed` 且最终答案等于该随机码。
5. 汇报时只保留每档计数、故障分类、版本与匿名样本编号。无需上传真实账户、提示、工具输出、原始请求头或密文。模型选择具有随机性，单次成功不能证明根因已经修复；本地的确定性回环只能验证测试夹具，不能代替真实组件对照。
