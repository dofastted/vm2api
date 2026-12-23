# 协议行为

对齐 `src/lib/protocol/*`、`src/lib/identity/crs-persona.mjs`、`src/server.mjs` 的 `handleProtocol`。v1.5 基线（CRAG `5.0.0`，`VERSION=1.5.006`）。

> **Legacy 迁移说明**：当前 Node 侧协议转换与整流链（`src/lib/protocol/*`、`src/lib/gemini/*` 整流等）已归为 Legacy，计划在 **`1.5.15`（`v1.5.150` 系列）版本之后全面下线**（逐步由 Rust 统一数据面承接）；早期 Legacy 实验组件 `protofront/`（`kin-proto-front`）已从仓库移除。

进槽前的封控拦截不在本文，见 [RISK.md](RISK.md)。

上游 hop 始终 `stream:true`。客户端 SSE 透传；非流或 `x-kin-delivery: verified` 则缓冲到 `message_stop` 再聚合。

## CRAG 原生部署与协议边界（v1.5 / CRAG 5.0.0）

`dataplane: "crag"` 一律采用 native CRAG（v1.5 默认钉选 `5.0.0`，支持 V5.1 `native_shm` 与 **Native V4 Headless Bridge**，`transport: "headless_bridge"`，兼容接收 `"tui"` 别名）与官方 Claude；省略版本和已存的 `legacy` 也走 `crag-v2` 通道，已退役的 `cc-node` 与 `share/crag/kin-kernel` 不再用于标准安装流程。`KIN_CRAG_V2_ROOT` 指向解压后的签名加密发布目录，必须包含 `encrypted: true` native manifest、完整 SHA-256 成员、架构匹配的 `crag-v2` 启动器、签名 `crag-v2.payload.enc`、发布公钥与官方 Claude（或 Custom OS 只读共享仓中经 `CRAG-OFFICIAL-CLAUDE-V1` 验签的 `claude`）；不接受旧 Node、明文 native 核心或未验签的独立部署变体。

物化后的 `.kin/kin-kernel` 直接 exec `.kin/crag-v2/crag-v2`，内嵌 Claude 位于 `.kin/crag-v2/claude-code-2.1.321/claude`（Custom OS KVM/Docker 槽复用只读共享仓 `/opt/kin/store/claude/current -> versions/2.1.321/claude`）；不复制 Node 或注入旧 CLI 版本。替换产物后沿用现有显式 idle-restart / `restart_crag` 热重载流程；写 `kernel.json` 本身不新增自动重启。判断 idle 必须计入 active、waiting-tool、queued 和实际 PID，不能把 runnable ceiling 与物理容量之差当作运行任务数。

所有 CRAG 选择与正常 hop 都要求该 VM 的有效授权（离线 `CRAGL1` / 宿主 `CRAGH2` / 槽位 `CRAGS1` / 包绑定 `CRAGK1`）；原生网关再次校验签名、设备绑定、包密钥 ID 与当前 UTC 到期时间。缺失/无效/错误 VM/未生效/已到期均为终态 403，不当作 OAuth 刷新、模型策略、账号冷却或 Go 回退。cli-node/wrap 不要求 CRAG 授权。

槽详情「推理内核」提供机器码复制、注册码激活/替换，以及签名内的期限、生效时间和到期时间；无授权点击 CRAG 会进入激活，不提前改 VM 配置或停内核。期限只能由供应方签发为 1个月/半年/1年（UTC 自然月 1/6/12，月底收敛），客户不能直接改过期时间。错误替换码不破坏现有有效授权，续期只换授权，不隐式切换内核。

设备私钥/注册码保存在与现有 worker run 映射一致的 Linux 私有目录；保留运行数据与 machine-id 的普通容器重建保留授权，复制到不同 VM/设备无效。不要把 `license_dir` 放在 WSL DrvFS。启动器只在 sealed memfd 解密业务程序，不写明文；客户包不含供应方私钥/产品 AES key。离线授权不支持远程吊销，不能可靠阻止 root 回拨时间或复制全部设备材料。

### `vm2api` ↔ CRAG 协议与整流边界（Claude Code `2.1.321`）

两仓严格分工，避免同一职责双边重复实现或非法载荷穿透到上游：

- **`vm2api` 负责（网关控制面与 CRAG 入口整流）**：
  - 负责协议转译（OpenAI/Gemini → Anthropic）、第三方 `system` / `messages[].role=system|developer` 纯文本搬迁、工具名重写与响应/SSE 反向还原、模型策略、封控、限流、多租户计费、账号池调度与故障转移。
  - **CRAG 最终出口 `2.1.321` 结构整流（SSOT：`src/lib/protocol/crag-321-rectifier.mjs`）**：在 `kernel-request.mjs::prepareCragRequest`（`/v1/messages`，覆盖 `strictPassthrough: true` 与非严格双分支）统一执行（`/v1/messages/count_tokens` 等全部计数入口现已在网关前置门禁后统一本地估算短路，不再转发至 CRAG 或上游）：
    - **合法零修改快路径**：已满足 Claude Code `2.1.321` 结构与 `cache_control` 不变量的请求原引用返回（0 分配、0 改动，保留官方缓存前缀、续传哈希、未来官方扩展字段与 `scope`/`evict_on_complete`）。
    - **非法/版本漂移载荷就地修复为合法 `2.1.321` 结构**（即使开启 `crag_strict_passthrough: true` 也强制检查，应对入站官方客户端版本与槽内 `2.1.321` 不一致的场景）：
      1. `messages[0]` 携带非指令 `role: "system"`：`tool_addition(tool_definition)` 提升至顶层 `tools[]`（按 `name` 去重，重名覆盖项延后至首条 `user` 后）；无 `clear_at` 前导文本提升至顶层 `system[]`；`tool_removal` / `tool_reference` / `clear_at` 延后至首条 `user` 后。
      2. 普通 `assistant`（未以 `*_tool_result` 服务端工具结果结尾）后的非指令 `role: "system"`：若后续存在 `user` 则延后至该 `user` 后（`assistant → user → system`）；若位于尾部或紧接另一条 `assistant` 则前置 `user("continue")` 锚点；连续非指令 `role: "system"` 合并为单条合法 `role: "system"`；保留任意位置的 directive-only `{ role: "system", content: [], output_config }`（旧模型自动降级提升尾部 `effort`）。
      3. 非 `system`（`user`/`assistant`）中非法内嵌的 `tool_addition`/`tool_removal` 抽离到合法 `role: "system"` 轮次；`role: "developer"` 归一为 `system`；空 `system` 壳（含空 `clear_at`）丢弃（全空消息集仍 fail-closed 400）。
      4. `thinking.budgetTokens` → 整型 `budget_tokens`、清理/小写化 `output_config.effort`、补齐 `output_config.format` `additionalProperties: false`、剥离 `annotations`，并在消息重排后执行 `repairCacheBreakpoints` 消除 `thinking` 断点、超 4 断点与 `5m → 1h` 倒挂。
- **`CRAG`（`crag-v2`）负责（槽内原生执行与线协议合成）**：
  - 负责槽内许可验签、官方 `claude-code-2.1.321` Headless Bridge 桥接、`PromptSpec v1` 渲染与 Self-Probe、**唯一 `anthropic-beta` 合成真值源（`wire.rs`）**（覆盖 `/v1/messages`，历史 `/v1/messages/count_tokens` 线协议支持仅作兼容保留，网关现统一本地短路计数；含 `inline-tools-2026-09-15`、顶层 `cache_control`、Haiku 5.5、`diagnostics`/`fast-mode`/`compact`/`prompt-caching-scope` 门控与防 `extra_betas` 污染）、工具续接已校验快照恢复与 `native_handoff_v1` / `provider_result_v2`。
  - CRAG **不做**跨轮次消息角色重排、不做第三方提示词搬迁或工具改名、不做账号池故障转移；对未通过 `protocol.rs` 硬约束的字段保持 fail-closed 400。

### 历史 CRAG 载荷升级策略（V4 `3.1.26`–`3.1.30` → `3.1.31` / v1.5 `5.0.0`）

- V3 历史基线（`<= 3.1.25`，对应 `vm2api <= v1.4.239`）运行官方 CLI 子进程，不受 V4 `409` 工具续接死锁与 `wire.rs` beta 缺陷影响。
- V4 历史载荷 `payload-2026.11.28-crag-3.1.26`（`v1.4.240`–`v1.4.244`）、`3.1.27`（`v1.4.245`–`v1.4.249`）、`3.1.29`（`v1.4.250`–`v1.4.253`）与 `3.1.30`（`v1.4.254`–`v1.4.258`）在对应历史镜像的 `deploy/payload.json` 与 `CRAG_PINNED_RELEASES` 中均硬编码校验 `size + sha256 + manifestSha256`，因此**禁止覆写旧 tag 附件**。
- `payload-2026.11.28-crag-3.1.31` 及当前 v1.5 默认钉选的 [`payload-2026.12.01-crag-5.0.0`](https://github.com/dofastted/vm2api/releases/tag/payload-2026.12.01-crag-5.0.0) 均采用**零密钥轮换**签名并向后兼容存量授权（`crag-v2` `5.0.0` 支持 V5.1 `native_shm` 与授权 AAD 兼容桥）；控制面可直接按「内核」页锁定版本或 `deploy/install.sh crag-update` 替换槽位内核。


## 官方 Claude Code 判定

`isOfficialClaudeCodeTraffic(headers, body)` 四闸：

| 条件 | 实现 |
|------|------|
| UA | `^claude-cli/\d+\.\d+\.\d+`（vscode / cowork / desktop 都算） |
| `metadata.user_id` | 合法官方 user id |
| tools | 不能是 OpenAI `{type:function}` / `tool_choice.type=function`。`/v1/messages` 上这种 tools 会先转 Anthropic，但仍判非官方 |
| system | 含 `x-anthropic-billing-header:`、官方 `cc_entrypoint`（`cli` / `sdk-cli` / `vscode` / `cowork` / `desktop`）、或官方身份行（含 `You are Claude Code` / `Claude Agent SDK` 变体）。`local-agent` 仅在 UA 含对应入口和 Agent SDK、平台为 `desktop_app` 且客户端版本有效时继续原有官方校验；OMP 专属特征仍优先排除 |

四闸不全 → 非官方，走人设。虚拟机测试入站会先铺 4 块官方 system + 官方 UA，因此分类为 `claude_code_official`。

在 `claude_code_only` 下，直连的 Agent SDK 主 CLI 会话即使未声明 `Edit`，也可判为 `official_direct`：必须通过常规直连校验，UA 为 `claude-cli/<ver> (external, <entrypoint>, agent-sdk/<ver>)`，计费头入口与 UA 一致且 `fp3` 验证通过，使用官方主 CLI 系统提示前缀，且工具全部为官方名称并包含 `Bash`（或 `PowerShell`）和 `Read`；中转判定不变。

## 非官方人设

每次请求热读 `routing.compatibility`（改盘无需重启 Node）。仓库配置为：

| 键 | 值 | 含义 |
|----|----|------|
| `persona_preset` | `official_full` | 使用独立的完整官方模板；`official` 保留原有官方提示词 |
| `overlay_preset` | `off` | 不向首条 user 注入 overlay |
| `persona_park` | `false` | 与 `overlay_preset=off` 对齐 |
| `cache_ttl` | `1h` | 非透传请求缺失 TTL 与平台新增 marker 的缺省 TTL；`x-kin-cache-ttl` 参与首次会话选择。调用方显式 `1h`、`5m`、`1h → 5m` 保留；官方透传保留调用方缺失 TTL |

**第三方零缓存信号（#4129）**：`cache_ttl` 只决定 TTL，不算调用方的缓存意图。第三方 Anthropic `/v1/messages`（非官方 Claude Code、非 `count_tokens`）若没有 `x-kin-cache-ttl` 请求头，`tools` / `system` / `messages` / 内容块 / 顶层都没有任何 `cache_control`，且目标 CRAG 槽位在能力里声明了 `request_cache_ttl_none`，网关向 CRAG 发送 `cache_ttl: "none"`（`preserve_cache_breakpoints: true`），自身也不再补滚动断点和固定 system 断点，最终上游 POST 不含任何缓存断点。未声明该能力的旧 CRAG 槽位、带任意调用方 marker 或 TTL 请求头的请求、官方 Claude Code 流量都保持原行为。`"none"` 不能通过请求头或 `compatibility.cache_ttl` 选择。

**official / official_full 模板**统一采用 2.1.303 OAuth 抓包中的 harness + guidance；顶层 `system` 只装提示词与调用方 `caller_system`。Environment 放入 `messages[].role=system`，不打缓存点，不混入顶层提示词。身份和 billing 入口跟随 `cc_entrypoint`。所有档位均使用 2.1.303，不再提供单独的 `official_303` 选项；旧值读写时归一为 `official_full`，旧开关和模板迁移到完整版，已有明确的完整版配置优先。

**official_full 环境扩展**额外提供抓包中的工具 / agent / MCP / skills 长说明（`{{env_instructions_303}}`），默认不加载，可开启、改写或整块移除。抓包样本仅为文字，不会创建对应工具能力，启用前须按实际客户端修改。个人目录、实时日期与剩余 token 不固化到该长说明。模型附加句也写入环境区域。时区和语言通过 `{{env_timezone}}` / `{{env_locale}}` 独立按需加载，默认关闭。

**zero 模板**仅保留 billing，不自动追加环境。自定义档空模板回落 official；已保存的自定义模板不被默认模板覆盖。模板块可用元数据 `role: "system"` 指定环境区域，未指定时进入顶层 `system`；该元数据不会出站。

**agent prompt 常驻约束**：默认不启用。`compatibility.agent_standing` 仍保留内置 distillation / 思维链 / NSFW 四行文本（显式空串 = 不加，上限 2000 字符），只有当前档的 `agent_standing_presets` 显式为 `true` 才经 `{{agent_standing}}` 写成 agent 块第一段：official / 0注入 在 `caller_agent` 之前，official_full 在 `agent_official` 之前（同一块）。关掉后 0注入 无调用方 agent 时回到零宽占位；已有显式开启的配置不被覆盖。

**按档开关**（`{official,official_full,zero,custom}: boolean`）：
- `agent_standing_presets`：是否写常驻约束，缺 map 或缺 key 视为关。控制台开关、预览与 Node 出站使用同一缺省语义。
- `agent_standing_hide_presets`：常驻约束是否从客户端 usage 中扣除，缺 map/key 视为开，独立于整档遮罩；未启用约束时不扣约束 token。cli-hop 0注入 同样生效。
- `persona_env_presets`：是否写生成的 `{{env}}` / `{{env_timezone_only}}` / `{{env_official}}` 及槽位 `{{timezone}}`，缺 map/key 视为开。关闭时删除生成的整个环境块（含官方完整档 continuation 环境块），不留下带 cache 的零宽环境占位；调用方或自定义模板字面写入的 Environment / 时区保留，不用槽位时区覆盖。控制台预览与最终出站一致，各档独立。
- `persona_env_instructions_presets`：完整版长环境说明，缺 map/key 视为关。
- `persona_timezone_presets` / `persona_locale_presets`：独立加载槽位时区 / locale，缺 map/key 视为关。`persona_env_presets=false` 同时停用所有生成的环境消息，包括模型附加句；调用方已有 `role=system` 原文保留。
- `persona_hide_presets`：整档 usage 遮罩（billing / identity / agent / Environment 等 `hide:true` 块）。缺 key 时依次回落旧全局 `persona_hides`、该档模板的 `hide` 标记（默认 zero 开、其余关）。槽位单独指定人设时读该槽位档的开关；cli-hop 0注入 关掉后 CLI billing + Environment 计入 usage。
- `usage_passthrough_presets`：面板开关「打开隐藏system提示词回传,同时扣除计费」。缺 map/key 默认关闭，此时无动作：不遮罩回包里的系统提示词，对外 `usage` 与计费也包含网关注入的 token。开启后遮罩回包中泄露的注入系统提示词，并从对外 `usage`、用户计费与 `usage_logs` 扣除系统注入 token（调用方自带的 system 保持原样，原始 usage 仍留在 `request_attempts` 供对账），适合经 NewAPI 等下游面向客户计费。按档及槽位生效档分别设置。

native cli-hop 优先完整保留 Node 已组装、带 billing 的 wire system，不在后面重加槽内 Environment。Node 关闭当前档 Environment 时，CLI 预处理保留调用方环境原文，HTTP 出站也跳过槽位时区刷新；没有调用方环境就不发送 Environment 块。启用时沿用原有槽位环境规则。调用方真正的 `You are an agent for Claude Code...` 和 `Notes:` 不会被当作自产内容删除。无 Node billed wire system 的独立 CLI fallback 仍沿用自己的布局，不在本次修改范围；槽位必须使用支持 wire-system 保留的 CLI 产物，旧 ELF 不会因修改控制面配置而自动更新。

调用方 `messages[].role=system` 和 tools / `tool_choice` 保留；`overlay_preset=off` 不挂 prompt-leak / identity / no-tools reminder。

四闸通过的官方 Claude Code 原生请求在 persona 入口直接返回：不 rewrite、不重复追加已有官方 system、不 park、不藏 usage。只有 UA 而没有官方 system 的请求不通过四闸，仍按第三方完整模板处理。

遗留 `persona_inject=rewrite|overwrite|append|none` 仍可用，但不是仓库配置默认值。`rewrite` 使用 KIN 短 agent + env；`overwrite` 使用完整 agent_prompt + continuation + Environment。system提示词页保存时三档写回 `official_prompt` / `official_full` / `zero`；自定义才保留旧 inject。

权威开关是 `routing.json` 的 `compatibility.persona_preset`（system提示词）与 `cache_ttl`（设置 → 协议 → 提示词缓存 → 默认缓存写入 TTL，可选 `5m` / `1h`，缺省 `1h`，点击「保存」生效）。该值仅是默认值，不覆盖请求头、请求显式 TTL、已有会话锁定值或 system 模板显式 TTL；官方透传的调用方 marker 及缺失 TTL 保持原样。`vms/<id>/run/kernel.json` 不是第二套面板：面板保存、槽位「跟随全局」、外部改写 `routing.json`，或虚拟机环境保存时区之后，才把解析结果投影进去（`persona_preset`、`system_layout`、`default_cache_ttl`、`timezone`）。`system_layout` 只有 `zero` 与 `identity`（`official` / `official_full` / `custom` 都是 `identity`）。字节没变不重写。kernel 热读该文件，不必重启槽。Codex 槽不写。手改 `kernel.json` 会在下一次投影时被盖掉。

### 统一系统提示词（`prompt_spec` v1，跨 `cli-node` 与 CRAG）

Claude 系统提示词统一由 `compatibility.persona_preset`（以及槽位 `vm.persona_preset`、池级策略 `M1b`）作为唯一真值源，解析为抽象 IR `prompt_spec` v1 后按目标内核编译投递：

- **`cli-node`（免费内核）**：通过内部请求 envelope 顶层 `prompt_spec` 透传给 `kin-kernel` / `cli-node`（绝不混入发往 Anthropic 上游的 `envelope.body`），同时投影 `persona_preset` / `system_layout` 到 `kernel.json`。0注入下第三方 `messages[].role="system"` 默认继续折叠并记录 `hop_meta.cli_zero_role_system="folded"`；在目标内核支持 `zero_role_system_passthrough_v1` 能力或显式开启 `compatibility.cli_node_preserve_zero_role_system: true` 后按 0注入口径原样透传（设为 `false` 可随时强制回退折叠）。
- **CRAG V4**：能力包含 `prompt_spec_v1` 时通过 `body.crag_prompt_spec` 下发完整 IR，并附带对齐的 `crag_persona_preset`（`official` / `official_full` / `zero` / `custom`）、`crag_prompt_version`、`crag_env`；对未升级旧版 CRAG（V3，无 `prompt_spec_v1`）自动回退到 `crag_prompt` replace/append 协议（保持 64 KiB 字节上限与 `prompt_replace_empty` fail-closed 能力校验边界）。遗留 `compatibility.crag_persona_preset` 仅在 `persona_preset` 缺省时作为兼容回退读取。

| 档位 | 默认行为 |
|------|----------|
| `official`（官方提示词） | 仅保留计费头与官方身份句（`You are Claude Code, Anthropic's official CLI for Claude.`）；核心提示词（`harness`）、行为指引（`guidance`）、环境注入（`env` 及子项）均默认关闭并可独立开关。 |
| `official_full`（完整官方提示词） | 保持现有完整官方 CC 提示词逻辑（默认开启核心提示词与环境注入；行为指引及环境子项独立可控）。 |
| `zero`（0注入） | 剔除全部官方系统提示词与官方身份句，将官方身份句写入计费头（默认 `prompt=<...>`，可通过面板 `compatibility.zero_billing_key` / `zero_billing_format` / `zero_billing_value` 热配置并随 `prompt_spec.identity` 实时下发到 `cli-node` / CRAG，无需重编内核）；原样保留调用方业务 `system[]` 与缓存断点，不注入任何环境段；官方流量不向 `messages[0]` 迁移。CRAG V4 headless bridge 上的第三方流量（无自定义 zero 模板）因上游会对 system 里的第三方 agent 提示词回 400，改为沿用其它档位的搬迁闸门，把 `system[]` 搬到首条 user 消息开头（`cache_control` 随块保留、`system` 清空）；自定义 zero 模板、旧 TUI worker、池显式 `zero_inject` / `override` / `passthrough` 不搬迁。 |
| `custom`（自定义） | 由 `vm2api` 编译用户自定义模板块并统一下发到 `cli-node` 或 CRAG。 |

官方 Claude Code 的 `agent_summary` 旁路只按当前完整摘要指令识别，使用独立执行会话, stickyKey 为空. 默认独占席位. 家族模式下, 有效根登记使摘要共享根席位并计入 m, 可与父请求并行执行. 根 VM 不可用时, 已验证的摘要用独立摘要 ID 在其他 VM 申请普通席位, 包括外形与短探测相同的单轮 Haiku 摘要. CRAG 的工具续接按工具 ID 认领，换 session ID 不会隔离继承的 `tool_result`：print 入核前，仅将已识别摘要的末条 user 消息中的工具结果展开为只读标签和原始内容块，保留正文、图片、错误标记、缓存断点及尾随 system 提示。历史工具调用/结果对与正常主请求保持原样；不靠匹配工具输出里的 `tool_result replayed` 文本触发清洗，不吞真实重放错误、不重发已消费结果。


面板预览表达 Node 给出的模板内容；cli-hop 最终线序以上述 CLI-owned 前缀为准，不把 Node 对象预览当成最终 wire 抓包。更新 CLI 二进制后需要替换槽内副本并重启相应 kernel/CLI；配置热读不能让旧进程自动加载新 ELF。删除旧环境文本后首次前缀会冷写，后续 cache_read 数值须实测，不能保证必然不低于旧值。0注入 + 常驻约束关闭 + 无调用方 agent 的真实模型可见输出须单独验收。

槽位 JSON 透传（经 Rust 内核，不需因人设重建槽内二进制）。

### usage 遮罩

全部非官方协议（Messages / Chat / Completions / Responses）回包 usage 按「没有被网关改写的 system、没有注入 tools」显示：藏网关注入的 persona system 块与 server tools，保留用户 prompt 与用户自己的 tools，抹掉因 persona 产生的官方 cache。官方 CC 不遮罩。

## Anthropic 工具结果裁剪与缓存

`routing.compatibility.preserve_pruned_tool_results` 默认关闭。开启后，Anthropic 订阅请求只要有客户端明确给出的会话标识即可参与。官方 Claude Code 原样转发和付费 API 直连跳过此步骤。`routing.compatibility.tool_result_prune_cache_mib` 支持 16 / 32 / 64 / 128 MiB，默认 32 MiB，调低上限即时淘汰，关闭时清空。

旧版 Node 链路的 `routing.compatibility.crag_drop_foreign_thinking` 让 CRAG print 在发出前丢掉不是本账号签发的 thinking 块，三态（不控制 Rust 网关的「思考签名」）：

- `false`（缺省）：不丢，原样重放调用方历史，等上游回 thinking 签名 400 再修。
- `'foreign_only'`：只丢 `thinking_signature_owners` 里**记在别账号**上的块；没有记录的保留。换槽后不必先撞一次签名 400，也不会因签名记录不完整（清库、记录开始前的老会话）误丢本账号的 thinking。
- `true`：记在别账号上的、以及**没有记录**的块一并丢。记录不完整时会误丢本账号的 thinking 并让提示缓存失效。

命中进行中的工具循环时清掉循环内 thinking 并关闭 thinking。结果记在 `hop_meta.thinking_owner_crag`（`mode` 为生效档位，`unknown_kept` 为 `foreign_only` 下保留的无记录块数）。面板在「协议 → thinking 显示」里三档可切。

仅识别两种工具文本替换。DeepSeek Harness 保留前 4096 和后 1024 个 Unicode 码点，中间为 `\n\n[... tool result middle pruned ...]\n\n`。OpenCode 将整段换成 `[Old tool result content cleared]`。其他格式、修改过的历史和无法确认上下文余量的请求沿用客户端内容。OpenCode v1.0.0 仅在使用 `opencode` 提供方时自动带 `x-opencode-session`。直连网关需显式提供稳定的会话标识。

网关按认证密钥和明确会话隔离，在同一模型、指令、工具定义及历史前缀内比对原始消息结构与还原后的内容，核对通过后整组还原，再执行脱敏。比对忽略客户端每轮移动的缓存标记，出站沿用本轮标记。空结果、附件和过长结果仅参与历史校验。上下文检查使用上轮成功的输入、缓存读写和输出 token，加上新增文本的 UTF-8 字节数、本次请求的输出额度和 16384 token 余量。新追加图片或文档时跳过还原。

缓存只在进程内保留，最多 128 个会话，每个会话 2 MiB，每段工具文本 256 KiB，保留 1 小时，待确认快照也计入预算。还原过的请求跳过出站正文采集。

## OpenAI Completions 转换

`routing.codex.convert.completions_to_codex` 默认开启。关闭后，OpenAI 模型的 `/v1/completions` 返回 HTTP 400 `protocol_not_allowed`。`/v1/chat/completions` 单独读取 `chat_to_codex`。

## thinking 与 max_tokens

`compatibility.min_max_tokens` 仅作用于 Anthropic 付费 API 直连。订阅账号始终沿用原生输出基线（Claude 5 系列为 128000），客户端输出限制由下游处理。默认 `enabled=true`、`mode=floor`、`value=128`。`floor` 将过小的 `max_tokens` 抬到 `value`，`preserve` 保留调用方给出的值。当 `max_tokens` 小于或等于启用的思考预算时，两种模式都将其补到预算加 `value`。`value` 为 1–4096 的整数。关闭时使用 Rust 原有的自动处理。官方原样转发跳过这项设置。

| 模型 | thinking |
|------|----------|
| Haiku / Claude 4.5 及更早 | 拒绝 `adaptive` → `enabled` + budget |
| Claude 5 / Fable 5 / Mythos / Opus 4.7+ | 保留 `thinking.enabled`；缺省时非官方可补 `adaptive` + `display: omitted` |
| 缺 `context_management` | 补 `clear_thinking_20251015`（需带对应 beta） |

非官方缺省还可补 `output_config.effort=high`，**不覆盖**已有 thinking / max_tokens。最新 main 在 unofficial 缺 `thinking.display` 时补 `omitted`。

虚拟机测试未传 `max_tokens` 时用模型策略 `max_tokens_default`，再不行用 64（健康探测 hello 同口径）。

连接测试及真实健康探针显式选择 thinking：允许关闭的模型发送 `{"type":"disabled"}`，要求 adaptive 的模型仍发送 adaptive。普通入站只有 Haiku 4.5 的小预算单次探针（原始 `max_tokens` 为 1–64 的整数、单条最多 64 字符的纯文本 user、无 system/tools/显式 thinking，且非官方透传）补 disabled；输出下限与模型 cap 沿用现有配置，不扩大预算、不改普通会话或调用方显式思考选择。

显式携带既有 `x-kin-health-real` 标记的真实健康请求，在同样的 Haiku 4.5、1–64 token、单 user、无 system/tools/显式 thinking 条件下补 disabled，不以诊断标记的正文长度排除；没有此标记的普通长正文保持原行为。

CRAG 需配套原生 helper 将显式 disabled 送到官方 Claude 的最终 fetch 边界；旧签名内核可能忽略该字段。修改 Node 或只热写配置不等于已更新运行中的 CRAG；新内核需要按现有签名交付与排空安装流程生效，不能用全局 `CLAUDE_CODE_MAX_OUTPUT_TOKENS` 覆盖所有模型来替代。


## beta 与 1M

- 存盘的 `kin-cc-headers.json` **只**留 `anthropic-version` / `anthropic-beta`。UA、stainless、session、accept-language 只出槽位指纹 + 代码 pin。
- Node 协议清洗和 worker envelope 的 UA 入口统一读取 `routing.compatibility.cc_entrypoint`（缺省 `cli`，可显式选择 `sdk-cli`），覆盖槽位身份中的旧入口，不采用调用方 UA；版本号仍取槽位身份 / 代码 pin。Setup Token / API Key 的 inference-only UA 不变。原生 cli-node 的最终 UA 由 CLI 读取 `kernel.json.cc_entrypoint` 生成，不把 envelope 当作最终抓包。Stainless 是 `js` / `Linux` / `x64` / `node` / `v26.3.0` / `0.128.0`，`retry-count=0`；CLI 把配置的毫秒 timeout 转为秒写入头（缺省 `600`）。CCH 是 billing body 参数，不属于 UA。
- cli-node SDK 请求显式带 `Accept: application/json, text/event-stream`、`Accept-Encoding: gzip, br`。`Content-Length` 在 CCH 密封和最终序列化之后按 UTF-8 字节数设置；不是响应长度，不能拿它填写 SSE 响应。该补齐构建尚未进 payload，不能据代码或 envelope 推断运行中的 CLI 已发送这些头。
- 新 CLI 在最终 `fetch` 调用前，经任务隔离的内部事件回传请求头。debug 日志的 `outbound_headers_source=cli_final` 时，`outbound_headers` 才是此处采集的实际值；凭证及未列入公开清单的自定义头值在离开 CLI 前脱敏。此值不含底层 HTTP 实现后加的 Host / HTTP/2 伪头，不是 TLS 抓包。内部事件不下发调用方、不计作首 token 或启动上游 idle 计时；重试记录最后一次采集结果。
- Node → worker 的头另存 `worker_envelope_headers`。旧 CLI 无回传或该次尝试尚未发送时，最终头为 null、source 为 `unavailable`，不回退成 envelope。旧日志缺少 source，保留原值但不标为最终值。`outbound_body` 仍是 worker envelope 的请求体，未改为 CLI 最终序列化字节；需同时升级 Node / web / cli-node，kernel 已有的通道无需修改。
- 非官方裸模型 **不注入、不重放** `context-1m-2025-08-07`。入站末尾 `[1m]`（如 `claude-sonnet-5[1m]`）在矩阵允许时注入该 beta（官方/非官方都算）。
- 官方 CC：矩阵 `betas.pass_context_1m` 决定透传/剥离；未入库时回退 `defaults.context_1m_whitelist`（seed：`sonnet-5*`）。同一 `[1m]` 后缀在允许时也会注入。
- 出站 `model` 去掉 `[1m]` 后缀。
- 缺 `context-management` beta 时剥掉 body 同名字段。
- 缺 beta 时不带对应高级字段；短 beta 按 mimicry 集合补齐（官方路径）。

模型目录权威是面板 `model_policy`（`GET/PUT /api/panel/model-policy`）。`GET /v1/models` 与 `validateOfficialModel` 读这份集合，**禁止** hop 槽位 `/internal/v1/models`。`GET /v1/models` 只列出该 key 的 `group_type` 能调度的模型：`openai` 只列 GPT，`anthropic` 只列 Claude，`all` 与 master 两者都列。固定策略模型 `auto` 不属于 worker 抓到的 Claude 目录：`policy_only` 与 `worker_intersect_policy` 在它启用时列出；`worker_only` 即使 worker 列表没有它，也会追加已启用的 `auto`。策略里停用后，三种模式都不列出。请求里的 `model: "auto"` 原样通过校验和出站，不改写成具体 Claude 模型。

## web_search

五种人设方案只在末轮 user 提示词出现「搜索」/`search`/`web search` 时注入 `{type: web_search_20250305, name: web_search}`。调用方已声明则原样转发。`web_search=false` / `x-kin-web-search: false` / `tool_choice=none` 不补。官方 Claude Code 入站不注入。

Rikka / 客户端 `search_web`、`scrape_web` **不是** Anthropic 自带搜索：出站保持 `{name,description,input_schema}`，模型 `tool_use search_web` 由 App 执行。已有 `search_web` 时 `ensureClaudeWebSearch` 不再叠原生 `web_search`。

出站只有 `{type,name}` 存根（约 18 token），但 schema 在 Anthropic 侧，**实际计费约 2794 token**（vm-05 zero 基线实测：同形状请求带工具 2837、不带 43，两次复测一致）。因此客户端 usage 按 `SERVER_TOOL_INPUT_TOKENS` 里的真实 schema 成本扣，而不是按出站字节估算，否则第三方能从 `input_tokens` 看出网关注入了搜索工具。调用方自己声明的 `web_search` 不扣，照常可见。


## 清洗与整流

Claude 后端先转换 Messages、Chat Completions 或 Responses 的结构，再清洗工具与历史，最后按目标运行时能力组装。混用 OpenAI function 与 Claude 托管工具时保留后者的版本和参数；已声明原生搜索时不会用 OpenAI 搜索别名生成的默认工具替换它。根级组合 schema 只在能无损转换时改写，否则按工具字段返回 400，不会放宽原约束。

`/v1/messages` 可转换混入的 Chat `tool_calls` 和 `role: tool` 历史，原生块不经 Chat 解析器。`/v1/responses` 可从 `input[].additional_tools` 读取 Codex 动态工具声明，沿用命名空间和响应名称映射；相同声明去重，冲突按原字段返回 400。Responses 中交错的并行工具历史只在调用组尚未结束、没有消息或缓存边界时归并；缺失或孤立结果不在入口伪造。

CRAG 声明 `provider_managed_tools_v1` 且支持对应工具时使用独立的 provider-compat 执行路径。该路径传结构化 `system`，不传 `crag_prompt`，包括 `zero` 人设；不支持时不删除调用方的托管工具，返回可定位的能力错误。普通 CRAG 与 cli-node 的出站路径不变。

`sanitizeInboundBody` / `request-rectifier`：

- 清洗非法 Anthropic `role`
- 非官方补 tool 对、短签名预过滤
- OpenAI `response_format` → `output_config`；`refusal` → `content_filter`
- 空 refusal 记 `content_filter_refusal`

## 搜索历史重放

旧 `server_tool_use` / `web_search_tool_result` / 加密 `search_result` 被当前上游拒绝时，`search_repairable` 仍只在该请求内做一次纯文本修复重试；这不是 `slot_busy`，每个执行 lease 都在 hop 的 `finally` 释放，不清除原会话 pin。

若同一 VM / 账号 / 模型 / 凭据代际的修复跳确认成功，`FailoverRunner` 在进程内记录该入站会话的精确搜索历史和工具契约指纹。后续回合仅追加普通消息、指纹不变时，首跳直接复用既有修复，不再重复发送已知失败的历史。首次遇到、内容改变、新增搜索、不同会话或执行上下文均原样尝试；修复失败不记录。已知修复后来仍被拒绝时，返回真实错误并丢弃记录，不重发同一份展开体。

记录只保留指纹，不保存历史正文；最多 512 项，空闲 1 小时失效，与 Anthropic cache TTL 无关。Node 重启后重新学习，因此首个携带旧历史的请求仍可能经历一次 400 → 修复 → 200。无需数据库迁移，不修改生产 persona、凭据、容器或 kernel/CLI。

## thinking 历史与签名

旧版 Node 链路在出站前用 `stripInvalidThinkingBlocks` 保留可回放的历史思维块（Rust 网关的独立开关见下文）：

1. `thinking` 即使文本为空，只要有完整签名也保留；这是 `display: omitted` 的正常响应形态。
2. Opus / Sonnet / Haiku 5.5：非空且非 dummy 的签名都算有效，不看长度；`redacted_thinking` 有 `data` 就留，没有 `data` 时再看签名。历史里只要有一块无效，整段 thinking / `redacted_thinking` 都拆掉，只留正文；拆完没有内容的轮删掉。全部有效时不拆。
3. 更早的型号仍逐块过滤：签名短于 24、空签名、dummy 签名删掉，合法签名块留下。`redacted_thinking` 不看 `data`，只在签名达到 24 字符时留。
4. 保留路径（cli-hop 首跳，以及默认 HTTP hop）不走上面的拆链，只在 `stripInvalidThinkingBlocks` 的这一支里处理：`redacted_thinking` 不看 `data` 和签名，原样留。`thinking` 只有签名可用（非空、不少于 24、非 dummy）才留，空正文也留；缺失、空、短于 24、dummy 的删掉，不再补 `signature: ""`。不走保留路径时，`redacted_thinking` 仍按上面第 2、3 条删。当前没有按账号归属过滤签名的步骤。

HTTP hop 与 cli-hop（`prepareCliHopBody`）共用内容预过滤，但缓存职责不同。cli-hop 首跳保留签名可用的 thinking 指纹，没有可用签名的删掉；签名修复重试才清除其余块。官方家族开启 `official_cc_passthrough` 时，合法的 caller marker、显式 TTL、缺失 TTL 和位置原样保留；若出现超过四点、thinking marker、嵌套 `tool_result.content` 断点、非法 TTL 或 `5m`（含缺失）后出现 `1h`，由统一缓存整流（`repairCacheBreakpoints`）自动纠错而不直接返回 `400 invalid_cache_control`。若 CRAG 内核在调度前因原生历史锚点或系统块不匹配拒绝（`CRAG_CACHE_CONTROL`），策略层触发 `cache_control_repairable` 单次同账号修复重试：剥离调用方 `cache_control`、保留 thinking 块，由 CRAG 按会话 TTL 重新打点。

关闭透传或非官方请求仍按所选人设组装。调用方显式 TTL 保留：显式 `1h` 保留 `1h`，显式 `5m` 保留 `5m`，合法的 `1h → 5m` 各自保留；省略 `ttl` 的缺省 marker 在渲染与入核前按 Web `compatibility.cache_ttl`（会话 pin 值）补齐（前面已有显式 `5m` 时补 `5m`，避免 `5m → 1h` 逆序）。HTTP hop 的 `preserve_client=true` 保留已有 message marker 位置并补齐缺失 TTL；无 message marker 时，才按配置补最后消息及 `messages.length>=4` 时倒数第二 user 的点。

平台新增的缺省 marker 使用入站会话 pin 值（菜单选 `5m` 且请求没有另选时，新增点使用 `5m`），不覆盖 caller 或模板显式 TTL。按 `tools → system → messages → 顶层自动缓存` 检查顺序；Node 整流将缺失或非法 TTL 补为本次缺省值，并把 `5m` 之后非法出现的 `1h` 降为 `5m`，此前合法显式 marker 不动。模板自产点仍遵守剩余预算；非法模板返回 request-scoped 400，零上游执行，不换号、不冷却。

识别为官方 Claude Code 家族但未开 `official_cc_passthrough` 时，请求与第三方一样先剥离成标准 Anthropic 结构，再按槽位档重写 system；识别本身不再保留入站 system。凡经重写的入站（官方家族与第三方客户端一样），不写 `ttl` 的 marker 都表示未选择，渲染前按会话 pin 值（Web `compatibility.cache_ttl`）补齐，CRAG V3 同时发送 `preserve_cache_breakpoints: false` 与 `cache_ttl`，cli-hop、CRAG、HTTP hop 与 API 直连一致。当生效档位为固定 `official` / `official_full`（非显式自定义 `persona_templates`、非池级 `passthrough`/`zero_inject`/`override`、非 API `body_policy=caller`、非 `auto_mode_classifier` 分类器请求）时，无论 `official_cc_passthrough` / `crag_strict_passthrough` 开关状态如何，均强制剥离入站计费头与全版本官方 CC 前缀、将附带非官方/辅助任务及第三方系统提示词幂等包裹 `<system-reminder>` 迁入首条 `user` 消息（保留 `cache_control`），顶层 `system` 固定替换为 2.1.321 官方提示词或完整官方提示词（CRAG V4 / `cli-hop` 下发 `caller_system.policy: "replace"`）；仅在非固定档位打开透传（或 API 端点显式启用 `body_policy=caller`），才跳过补齐并按 `official_cc_passthrough` 保留调用方缺失 TTL。入站请求头不能跳过剥离。

native CLI 对已有缓存 marker 的 wire system 直接保留块边界、显式 TTL 和省略 TTL，wire tools / messages 同样保留。仅对 CLI 自有 marker 补 TTL，优先请求显式 TTL（混合时 5m）→ slot `kernel.json.default_cache_ttl` → 1h，并按保留内容占用后的剩余预算裁剪。Rust kernel 不增删 marker、不重打 last、不自动降级 TTL。HTTP hop 与 native envelope 的日志/计费保留上游真实 5m/1h 分桶；仅缺少分桶的用量或 message_delta 超过既有分桶的增量使用缺省 TTL 归类。Node 对象不等于最终 wire，源码验证也不等于已发布或部署新 CLI 二进制。

长度够的签名原样转发，由 Anthropic 验。5.5 的非 dummy 签名在非保留路径原样转发，不按 24 字符预过滤；保留路径仍要求不少于 24。签名是 opaque 加密内容，当前模型 / 账户 / 会话前缀不匹配时可能被丢弃或返回 400 `Invalid \`signature\` in \`thinking\` block`。网关不伪造真实签名，也不给缺签名的块补空字段。切换账号时不改写已有签名；`cli-node` 仍按现有登录 / fallback 逻辑清理签名块。

### Rust 网关：思考签名设置

「设置 → 思考签名」分别控制 Rust 网关的 Anthropic 和 Google 历史签名，两项默认关闭。保存后从下一次请求生效，既有会话的前缀缓存也按保留策略隔离。开关不改变模型新返回的签名。

- `routing.compatibility.preserve_thinking_signatures`：Anthropic 账号与 API 直连。关闭时剥离历史 `thinking.signature` 和 `redacted_thinking`，包括同账号签发的内容；不发送无签名的思考块。开启时保留 Anthropic 原签名和 `redacted_thinking`，切槽及后续轮次也不按账号归属过滤。不同厂商的签名不能混用。
- `routing.compatibility.craggemini_preserve_thought_signatures`：Google 账号清洗链路，详见下文「Google 思考签名」。

`routing.failover.signature_repair`（设置 → 账号池 → 重试与切号）是独立的错误恢复开关，默认关闭。开启后，保留签名的 Anthropic 请求遇到上游 `400 Invalid signature in thinking` 时，在同一槽位剥离历史签名重试一次，最终结果取决于重试。已剥离的请求不会重复修复。`cli-node` 自身行为不受该面板开关改变。

`routing.compatibility.thinking_display` 默认 `summarized`（设置 → 协议 → thinking 显示；缺省即开，显式 `passthrough` 关闭）。只改已经打开的 thinking（`adaptive` / `enabled`）：`omitted`、`updates`，以及 Opus 4.7+、5 系列、Haiku 5.5、Fable、Mythos 上没写 display 的请求，出站改成 `summarized`。其它值、`disabled`、没开 thinking 不动。改写在 beta 计算之前，所以被改掉的 `updates` 不再带 `thinking-display-updates-2026-08-18`。`passthrough` 时 `updates` 仍只在出站 beta 声明该 token 时保留，否则降成 `omitted`。分类器请求不经过这条出站改写。

## Codex 模型与运行环境

`routing.codex.skip_session_gate` 为布尔开关，缺省 `false`，可通过 `PUT /api/panel/routing` 局部保存（例如 `{"codex":{"skip_session_gate":true}}`），热生效；非布尔保存值返回 400，旧配置文件的非法值归一为 `false`。启用后，Codex Responses 及转换到 Responses 的兼容入口（Chat、Completions，以及已允许的跨协议入口）仅在请求 body 与内部会话均未携带 `previous_response_id` 时跳过 Rust SessionGate 的单会话 FIFO；任一处携带该字段仍串行。会话粘性选槽、出站 `outbound_session_id` 与缓存复用保持原样，席位计数、节点并发及子代理上限仍生效。独立搜索和图片入口不受此开关影响。

Codex 目录客户端 `auto` 跟随官方 npm 发布；网络不可用且没有缓存时使用已核实的 `0.180.0`。面板手动测试的入站 UA 使用解析后的目录客户端版本。推理 UA 单独配置：手动填写优先覆盖；留空或 `auto` 使用内核内置版本（不跟随 npm 目录高版本），已部署机既有的自定义 UA 保持不变。内核保留所选画像的 originator/version，忽略下游伪造的身份与设备证明头。

GPT 模型以账号返回的 `/backend-api/codex/models` 为准，新增 ID 不在网关改名，也不按型号猜测能力、可用性或价格。静态回退目录补齐官方参考目录中的 `gpt-6.3-astra`、`gpt-6.2-astra`、`gpt-6.2-sol`、`gpt-6-astra`、`gpt-6.1-sol`、`gpt-6.1-terra` 与 `gpt-5.6-sol/terra/luna`，这些 ID 默认启用，账号目录确认后立即可调度；回退目录之外、同步新发现的陌生 ID 仍默认关闭，管理员启用后才调度。回退目录的新增代次由 `gpt_model_policy.seed_version` 守护，对已同步过的实例一次性补齐，不整体合并回退目录，以免复活上游已下线的旧型号。`gpt-6.3-astra` 尚无官方公布价目，内置价表不臆造，其用量按未计价处理。Responses、Chat 和 Completions 的 `ultra` 推理档位原样保留；Completions 也保留显式 `reasoning` / `reasoning_effort`。槽位测试、定时计划和日志支持该档位，具体模型是否接受由上游判断。

`codex.analytics.enabled` 仍默认关闭。启用后的 `codex_thread_initialized` 使用当前槽内采集的系统、系统版本和架构，不读取内核所在控制面宿主。先执行槽位 `collect-identity`；数据不完整时不发送，不伪造环境或 CLI 工具事件。字段、队列和隐私边界见 [面板 API · OpenAI 传输与隐私](PANEL_API.md#openai-传输与隐私)。

原生 Codex Responses 的持续模式使用 `reasoning.effort: "disabled"`。网关保留该线值和同级 `reasoning` 参数，不将它转为 `medium`，也不等同于省略 `reasoning` 的 `none` / `off`。`persistent` 是客户端选项名，不是请求档位；实际能力由模型和上游决定。

## 健康探测缓存

`routing.health_probe`（Node 网关与 Rust `kin-gateway` 共用契约，`test/fixtures/health-probe-contract.json`）：

- **出厂默认全关（`enabled` / `cache_default.enabled` 与各平台 `enabled` 均为 `false`）**：未启用时既不做定时主动探测，也不拦截入站探活
- **正交开关**：
  - `cache_default.enabled`（默认 `false`）：全局启用「健康+探针返回默认值」，同时覆盖 Anthropic / OpenAI / Google 三端；无有效实时快照、实时探测关闭或模型未单列时，均由本地生成完整默认值（合法 `msg_01...` / `chatcmpl-...` / `resp_...` ID、`usage` 与 JSON/SSE/WS 终态）应答，不再报 503 或落入真实调度池
  - `realtime_probe`（默认 `true`，仅对 `enabled: true` 的平台生效）：控制后台定时与启动时主动向真实上游发起探测；置为 `false` 即停止所有自动实时探测（面板「立即探测」仍可按需手动触发）
  - `anthropic` / `openai` / `google`：三平台继续独立配置实时探测 `enabled`、`interval_sec`、`cache_ttl_sec`、`all_models`、`models`
- **`probe_all_slots` 默认 `false`**：关闭时定时探测在首个成功槽后停止（early-stop）；开启后每个间隔对所有可调度槽各探一次（`concurrency` 上限、工作时段、冷却、凭证排除仍生效），列表顺序中首个成功仍写入缓存
- **探针匹配与自适应默认回复（`match` + `cache_default`）**：默认短词含 `hi` / `hello` / `ping` / `pong` / `test` / `ok` / `check` / `alive` / `ready` / `status` / `health` / `健康` / `你好` / `测试` / `在吗`（`max_tokens <= 48`、`max_prompt_chars <= 80`，OpenAI/Gemini 缺省 token 上限也匹配），开启 `instructional_probes: true` 时进一步识别无系统词、无工具、单轮纯文本的指令式探活（如 `Reply with pong`、`Reply with exactly one word, pong.`、`请回复 pong`）；`ping` 及要求回复 `pong` 的探针默认回 `cache_default.pong_text`（`"pong"`），其余回 `cache_default.text`（`"ok"`），有效实时快照存在且 `prefer_live_snapshot: true` 时优先回放实时快照（明确要求回复 `pong` 时强制应答 `pong`）
- `cache_ttl_sec` 默认 900（Google 默认 5400）；`cache_models` 空=拦全部入站模型；官方 Claude Code、`x-kin-health-real: 1` 及包含系统提示词/工具/多轮/多模态附件的正常对话绝不命中
- 仅开启实时缓存且未开启 `cache_default.enabled` 时，若全池无可用凭证且 `fail_closed: true` 才回 503
- 设置页「探测」可热改所有开关、默认回复文本与探针关键词；`GET/POST /api/panel/health-probe`

## 身份出站

选槽之后：

- `device_id`：64 hex 原样出站（创建生成值或官方 `machineID`）。遗留 UUID 槽仍 sha256。官方初装成功后存储值被 `~/.claude.json` `machineID` 覆盖
- `session_id`：官方 CC 保留调用方原值；非官方用 CRS hash
- `metadata.user_id`：官方 `userID` + 凭证 email（不读残留 `.claude/.claude.json`）
- guest locale / tz 进 fingerprint；`/etc/machine-id` 是 `guest_machine_id`（systemd 32 hex）。新槽主机名与 machine-id 来自私有 `kin-computer`，不再限定 `<distro>-<4hex>`；已有容器启动时保留原身份。本机新建容器发布计算机身份挂载，远端槽位仍使用原有身份传输路径。

## 相关头

| 头 | 作用 |
|----|------|
| `x-kin-delivery: verified` | 缓冲到终态 |
| `x-kin-queue: off` | Claude 号池不排队等席位：能立刻拿到席位与内核槽位就照常接，全池没有可用席位时即回 529 `pool_overloaded`，不进全池等待队列。会话的原号被别的会话占满时按号池 `session_overflow_policy` 处理，且不做原号等待：默认 `spill_immediately` 换到别的号，`strict` 不换号、回 429 `session_node_busy`。同一会话的多轮仍按会话队列依次执行（`session_queue_timeout_ms`，默认 60 秒），不受此头影响。开启 `failover.keep_session_home` 时，原号内核没有空槽即回 529 `pool_overloaded`（`reason: session_home_slot_busy`），不等待 |
| `x-kin-cache-ttl: 1h` | Node 重写模式的首次会话 TTL 选择；不覆盖 native 透传 caller / 模板显式 TTL |
| `x-kin-vm` | 仅 master：钉槽（虚拟机测试 loopback） |
| `x-session-id` 等 | sticky 键，见 `routing.sticky` |
| `x-kin-debug` / `x-kin-log` | 单请求日志模式覆盖 |
| `X-Request-ID` | 回写响应头 |

槽内 kernel/worker 通道通过 trailer `X-Kin-Usage` / `X-Kin-Model` / `X-Kin-Stop-Reason` 回传合并 usage（控制面传输客户端沿用 `go-worker-client` 历史模块命名，实际推理走 Rust `cli-hop`；仓库 `worker/` 目录中的 Go 模块仅保留为 `kin-worker` OAuth Chrome TLS、`kin-egress` 与 `kin-slot-gate` 基础设施），与非流同一终态记账。

## Antigravity / Gemini 路由统一预准入与会话边界（V2）

Node 兼容入口收到上一轮带显式 ID 的多工具调用结果时，要求每个调用 ID 唯一且恰有一个结果。允许结果乱序并保留原始 ID；缺失、重复或未知 ID 返回 HTTP 400 `unmatched_tool_result`。仅有名称的旧格式仍走原有配对逻辑。一次响应能否下发整批调用取决于所用 Gemini 内核，入口校验不会把历史的多轮响应拼接成一轮。

面向 `target = 'antigravity'` 的四协议入口（Anthropic `/v1/messages`、OpenAI `/v1/chat/completions`、OpenAI `/v1/responses`、Gemini `/v1beta/models/*:(stream)generateContent`）在进入直连透传或 `/infer` 回退前统一经过幂等预准入（SSOT：`src/lib/gemini/prompt-normalizer.mjs::canonicalizeInboundForAntigravity` 与 `src/lib/protocol/gemini-convert.mjs::validateAntigravityTargetAdmission`）：

- **统一清洗与前缀稳定**：剥离上游计费头（`cch=`）、CLI 自报身份与双用途工作区标签、C0/ANSI 控制符与全层级 `cache_control`；8 类保留宿主标签（含孤立开/闭标签）无条件改名避让，TypeScript 泛型不受影响；对话中段 `system`/`developer` 就地折叠为相邻 `user` 轮的 `<system-reminder>`，不改动 `system_sha256` 与历史前缀摘要；内联 `text/*` 文档块就地展开为纯文本；工具 `toolSummary` 参数自动改写为 `_client_toolSummary` 并在回包还原。
- **Fail-Closed 400 准入**：单轮合并 `user` 文本上限 `190,000` UTF-8 字节（超限返回 `400 gemini_invalid_request`，`reason: "prompt_part_too_long"`）；仅允许内联 base64 图片（`image/png`、`image/jpeg`、`image/webp`、`image/gif`），PDF、音视频、BMP、外链 URL、`fileData`/`file_id`、`resource_link`、`item_reference`、孤立工具结果、非图片生成模型的 `candidateCount > 1` / `n > 1`、`logprobs`、`logit_bias`、`prediction`、`background: true`、顶层 `prompt` 与不支持的服务端工具均在选号前返回 `400`，不产生上游 hop 或账号熔断。未知顶层扩展字段按 7 天观测窗口剥离并记入 `hop_meta.acp_calibration.unknown_top_fields_observed`。
  仅 `/v1/responses` 的流式请求在尚未输出时，若 `400 gemini_invalid_request` 的 `details.reason = "prompt_part_too_long"` 且 `limit`、`actual` 均为安全整数、`actual > limit`，（本地预准入与 CRAGGemini 的 `prompt_part_too_long` 信封里的顶层 `limit` / `actual` 都映射成这组 `details`；缺少或非整数则保持原 HTTP 400）改以 HTTP 200 SSE 返回唯一的 `response.failed`（`response.error.code = "context_length_exceeded"`），供客户端压缩历史后重试；不返回 `response.completed` 或 `[DONE]`，仍记失败且不生成用量、不计费。
- **会话与回包一致性**：无显式会话种子、无客户端工具且非状态化 `/v1/responses`（`store: false` 或非 Responses 协议）的单轮请求附带 `X-Craggemini-Session-Ephemeral: 1`，不污染常驻会话池；`/v1/responses` 携带 `previous_response_id` 且仅提交增量输入时，若映射缺失/过期或跨账号无完整历史，立即返回 `404 conversation_not_found`（`retryable: false`），不静默丢失前序上下文。直连透传与回退双路径统一强制 `stopSequences`、`maxOutputTokens`、`thinking.display = "omitted"`、`disableParallelTools` 与 `stream_options.include_usage` 口径，绝不向客户端暴露底层原生会话 ID。

### Rust 网关：音视频多模态

本节只描述 Rust 网关（`crates/gateway/`）。上文 Node 兼容入口的 `antigravity` 预准入仍拒绝音视频。

- **入站识别**：
  - OpenAI Chat：`input_audio`（别名 `audio`，裸 base64 或 `data:` URL）、`audio_url`、`video_url`。
  - OpenAI Responses：官方 Codex 形态 `{"type":"input_audio","audio_url":"data:…"}` 与 `{"type":"input_audio","file_id":"…"}`，在 user 消息与 `function_call_output` 中均可用，并兼容 Chat 的 `input_audio{data,format}`；另有 `audio_url` / `video_url` / `input_video`。
  - Chat `file` 与 Responses `input_file` 按声明的 MIME、再按文件名扩展名归为音频、视频或文档。
  - Gemini：保留 Part 级 `videoMetadata`（`startOffset` / `endOffset` / `fps`，数字偏移写成 `"<n>s"`）与 `mediaResolution`，camelCase 与 snake_case 都接受。
- **本地文件一律拒绝**：`file:`、绝对/相对路径（`/`、`./`、`../`、`~/`）、UNC（`\\`）、盘符路径（`C:\`、`C:/`）作为媒体引用时不读盘、不外发；`file_data` 只接受 base64 或 `data:` URL，其他 `scheme://` 拒绝。
- **Codex 出站**：
  - 音频 base64 发 `{"type":"input_audio","audio_url":"data:<mime>;base64,…"}`。MIME 归一为 `audio/wav`、`audio/mpeg`、`audio/mp4`、`audio/webm`、`audio/ogg` 五种；超过 50 MiB 或 base64 非法时，改发官方占位文本。
  - 音频 `file_id` 发 `{"type":"input_audio","file_id":"…"}`；通过网关 `POST /v1/files` 上传的 `file_id` 由 24 小时归属登记（Redis，未配置时为进程内表）强制同 Key 校验（跨 Key 返回 `403 file_access_denied`）并钉选回原上传 Codex 账号。
  - 工具结果中的音频留在 `function_call_output` 的输出数组里。
  - 视频没有 `input_video`，按 `input_file` 发送。
- **Codex 内核 ABI 2 `/files` 与 `/realtime` 桥接**：
  - UDS 客户端在派发前探测 `/internal/v1/describe` 能力（`files_upload` / `realtime_calls`），缺失能力明确返回 `501` 而不静默降级；ABI 1 走 `/internal/v1/codex/{files,realtime/calls}`，ABI 2 共享模式走 `/internal/v1/accounts/{ref}/{files,realtime/calls}` 并透传 `x-kin-account-ref` / `x-kin-env-generation` / `x-kin-binding-generation`（仅 `409 account_generation_mismatch` 且 `x-kin-upstream-sent: 0` 时单次刷新代次重试）。
  - Realtime Sideband 在独立 UDS HTTP/1.1 连接上完成 WebSocket Upgrade 并双向透传帧；`call_id` 归属表采用 1 小时有界 TTL + 单调登记序号防陈旧挂断误删复用的 `call_id`，`sideband` 与 `hangup` 均强制比对 `api_key_id` 防止跨租户劫持或挂断。
- **Gemini 出站**：
  - 音视频 MIME 归一后发 `inlineData`（base64）或 `fileData`（远程 URI / `file_id`），并带上 `videoMetadata` / `mediaResolution`。
  - CRAGGemini 通道不接受 `videoMetadata` / `mediaResolution` 与外链 `fileData`：这两个键不下发，远程引用改成一段文字标注 `[Attached <mime> by reference (not fetched by this channel): <url>]`，不静默丢弃。音视频 `inlineData` 原样下发，但当前 CRAGGemini 仅放行图片 `inlineData`，会返回 400。
  - Google AI Plan 与 Gemini API Key 直连完整下发上述字段。
- **视频首包超时**：CRAGGemini 请求含视频（消息或工具结果附件）时，首包超时按配置值 ×2 计算，上限与流空闲超时上限相同（1 小时）；不含视频时仍用原配置（默认 180s）。

### Google 账号通道的回包遮罩与计费

`compatibility.craggemini_usage_passthrough_presets` 分别控制 `zero` 与 `official_full`，两档默认关闭。GeminiCrag 和 Google AI Plan 按成员、池、槽位、当前档位的顺序解析开关。Google 专属池沿用全局提示词策略，历史上随直通策略固定写入的 `off` 按继承处理。混合池可对 Gemini 账号显式设置非空 `override` 或 `append`。Gemini API 直连豁免。账号通道仅在已验证 `agy_cli` 且允许官方直通时豁免，关闭官方直通或选择 `convert` 时执行 WAF 和遮罩策略。

开启后，网关按最终出站保留的全局及池提示词遮罩流式与非流式响应中的文字和思考内容。共享和会话前缀缓存按指令来源区分同文的池提示词与调用方提示词，命中时同步恢复注入来源。GeminiCrag 按 ACP 预算裁剪后的 `systemInstruction.parts` 计算实际注入量。Google AI Plan 覆盖或清空系统指令后，原提示词退出遮罩与扣减。调用方已有的正文和公共段落受保护，网关额外注入的副本按实际份数扣减。无网关注入正文时沿用原响应与用量。

扣减量按脱敏后注入正文的 UTF-16 代码单元数除以 4.2 向下取整。冷轮和仅写缓存的轮次从输入扣除，保留调用方系统提示词估算下限。读命中时只从缓存读取量扣除，扣减上限为读取量，写入量按原值结算。对外用量、用户计费与 `usage_logs` 使用相同结果，客户端中断（499）按已观测用量结算。Rust 网关在扣减前保留原始用量用于流内核对，成功和 499 路径的 `request_attempts.usage_json` 沿用空值。

### Google 思考签名

「设置 → 思考签名 → 保留 Google 思考签名」和「系统提示词 → Google → 保留思考签名（thoughtSignature）」共用 `routing.compatibility.craggemini_preserve_thought_signatures`，默认关闭。Rust 网关的 Google 账号清洗链路在入站、切槽重试和切槽后续轮次使用同一策略：关闭时移除历史思考、文本和函数调用上的 Gemini 签名；开启时保留真实签名，不按槽位归属过滤。兼容 `thought_signature`，不生成占位签名，不改工具参数中的同名业务字段。

该开关独立于 WAF，不影响切槽时的会话重置、Google API Key 直连、Google AI Plan、Anthropic 签名或返回给客户端的新签名。

### Gemini 流终态验证

原生直通与 Gemini IR 回退在工具必需检查、会话保存和成功结算前验证流终态。裸 EOF 不代表成功：需要协议结束证据（Anthropic 的 stop reason + `message_stop`、Chat 的 finish reason + `[DONE]`、Responses 的匹配终态事件/状态、Gemini 的 finishReason），或 worker 明确的 `provider_complete=true`，或网关实际触发的本地长度/停止序列限制。缺失证据或显式 `provider_complete=false` 返回 502 `incomplete_response`；已有输出时保留 HTTP 200 并发送协议错误帧，不补成功终态、不再次调度。

header 与多个 `kin_provider_result` body 记录合并后，任何明确的未完成/无可见输出标记都不会被后续记录覆盖。正常长度截断与过滤终态保留原协议语义；有本地停止或 provider 完成证据时，可补齐缺失的客户端终态，且 `[DONE]` / `message_stop` 始终置于最后。正常完成却未调用必需工具仍按工具契约错误处理。取消和显式上游错误优先，已观察到的 usage 在失败/取消路径中保留；稀疏 provider usage 按字段覆盖，不累计相加或把缺失字段当作零。

尾部错误帧也参与上述校验：无效 JSON、非对象载荷，以及空内容或 `[DONE]` 作为错误事件数据时均拒绝；注释/普通心跳仍忽略。provider 完成信息只能补充缺失终态，不能覆盖矛盾的 Responses 事件/状态或明确 Gemini 异常结束原因。发生多种失败时，用户取消优先，其次为已解析上游错误，最后为传输异常；取消检查覆盖最终缓冲 flush。usage 按帧到达顺序更新，仅覆盖当前帧明确提供的字段，不在结束时重放旧快照。Responses 补终态按输出项身份合并 added/delta/done，保留已完成和在途正文/工具，冲突身份拒绝，不将已裁剪正文恢复为原始超限内容。
