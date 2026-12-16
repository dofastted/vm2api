# 风险审计

> **Legacy 迁移说明**：当前 Node 侧旧风控前置链路（`unified-pre-dispatch`、`intercept-gate` 等）已归为 Legacy，计划在 **`1.5.15`（`v1.5.150` 系列）版本之后全面下线**（由 Rust 统一风控引擎承接）；可选内容脱敏 sidecar `kin-redact`（`redact/`）默认关闭，过渡期按需保留。

适用于 Messages、Chat Completions、Completions、Responses（含 Responses WebSocket）、Gemini、`/v1/alpha/search` 和 `/v1/images/*` 的推理与生成入口。面板入口是「风险审计」。`count_tokens` 入口（受 `routing.compatibility.count_tokens` 控制，默认开启、显式 `false` 返回 404）亦复用同一套前置关卡。

- **前置**：配置蒸馏、硬正则、拒答缓存、封禁和禁用工具。账号范围在这里设置，同时作用于适用的前置规则和 JEV。
- **JEV**：配置决策模型、评分和降级放行，查看模型调用用量。
- **封禁文案**：独立页面配置被封锁会话续发的返回文案与默认关闭的商用 400 警告文案（5 组预设风格切换与逐项预览）。
- **状态**：默认打开，查看今日计数、拦截流水、封禁记录、上游 HTTP 400 与放行统计。

临时会话封锁时长由 `risk_audit.session_block_minutes` 配置，单位为分钟，取值为 1–525600 的整数，缺省 10。它不改变各场景的触发条件、设备封禁阶梯或永久封禁。日志中的 `session_10m` 是兼容标识，实际时长以记录的 `session_block_minutes` 为准。

## 请求怎么处理

管理员配置的单 Key 例外仅作用于 JEV、可配置硬正则和蒸馏检查。未配置时不生效。设备与会话封禁、禁用工具、系统提示词改写、拒答缓存及上游拒答处置仍按原策略执行。匹配只使用服务端已认证的记录 ID，历史指纹配置不再生效；面板不返回密钥明文。

1. 读取入站身份，先检查**设备／会话封禁**、**禁用工具**和**系统提示词改写**。系统提示词改写默认开启，可在「前置 → 拒答与封禁」关闭；开启时命中返回不可自动重试的 400 `policy_blocked`，只拒绝本次请求、不封设备也不封会话，不调用 JEV 或推理上游。
2. 在启用范围内依次执行**蒸馏**和**硬正则**规则。它们仍使用已经配置的开关、例外和规则；蒸馏默认返回不可重试 400 `policy_blocked`（仍支持在配置中自定义状态码与文案），思考泄露类蒸馏硬正则仅按配置时长封锁当前会话（不封设备）；普通硬正则统一返回不可重试 400 `policy_blocked`，只拒绝本次请求，不封设备、不封会话（与改写规则同一理由：正常文档会引用 `keygen` 这类子命令名，真实越狱仍会被上游拒绝并进入拒答缓存）；NSFW 类别与高置信度伪造审核放行/无审查 NSFW 破甲规则证据确凿，维持强制阶梯封禁。JEV 不参与这些硬规则。
3. 检查**拒答缓存**（精确指纹与可选的用户正文近似匹配，均原生覆盖 Google `contents[]` 及末尾/伪造签名 `model` 预填）。命中返回不可自动重试的 400 `refusal_guard`，不调用 JEV 或推理上游。
4. 通过硬规则与拒答缓存后进入 **JEV** 决策模型（内置四题：`usage_policy`、`nsfw`、`abuse`、`distill`）。JEV 收到用户会话、可解析的内联文件文本（纯文本与 UTF-8 base64 文本），以及可疑的末尾/伪造签名 `model`/`assistant` 预填（覆盖 Google 原生入站与破甲/假审核判定指令）。不发普通 system／developer（预筛模式按 `<sys>` 独立送审）、正常助手历史、工具声明、调用、返回、环境或二进制文件；不按 URL 或文件 ID 拉取。最近的用户输入在截断窗口内优先保留。审核服务不可用时沿用失败放行开关；关闭时返回 503，不计违规。
5. 上游明确出现 Usage Policy、内容拒答、已配置的策略短语时，写入拒答缓存（精确指纹 + 近似签名）供下次前置拦截。**Google / Gemini 通道（含 Antigravity 的 `gemini-*` 与 `ag-claude-*`/`ag-gpt-*` 模型，以及 Google/Gemini API 渠道）的 429 止损与临时会话封禁由独立开关 `refusal_gemini_429_block_enabled`（面板「前置 → Google 429 会话封禁」）控制，默认关闭（不拦截，正常走切号或透传上游 429）**；仅当管理员显式开启且「封锁拒答会话」也开启时，真实上游 429 才触发止损并写入按配置时长生效、仅限 Google/Gemini 通道的会话级封禁（`Resource has been exhausted` / `RESOURCE_EXHAUSTED` 记为 `upstream:gemini_429_refusal`，其他 429 记为 `upstream:gemini_429_session`），不封禁 `device_id` 也不写入全局 `refusal_guards` / `refusal_session_blocks`；该封禁**仅针对 Google/Gemini 通道模型请求拦截**（同会话切换调用 Claude/Anthropic 或 OpenAI/Codex 不受影响），当次触发与封禁期内的前置拦截均返回不可重试 HTTP 400 `refusal_guard`（`x-should-retry: false`）及固定文案 `此会话不符合google规范,请更换更为标准的请求格式.封禁{分钟数}分钟`。对于未显式携带 `session_id` 的无状态 Google/Gemini 直连客户端，自动按 `(apiKeyId/principal, modelFamily, prefixDigest(前 1–2 轮))` 派生 `gemfp_*` 兜底会话键纳入封禁与前置拦截，封禁期内直接本地拦截、不进入号池调度也不扣任何账号冷却，管理员可在面板随时解封。带附件的请求仅做精确匹配，指纹包含附件（Gemini 原生协议同步提取 `contents`、`systemInstruction` 与 `inlineData`/`fileData` 附件），避免把不同文件的同一句问法一起拦下或产生空指纹误撞。明确标记会话时封会话，不把当时可能无害的正文加入全局指纹库。普通 `api_error`、400 参数错误、认证和非 Google 限流不计入设备违规，也不污染全局拒答指纹。
6. **上游 HTTP 400 细粒度分类与临时会话封锁**：请求在完成重试/修复后若仍以真实上游 400 结束，网关统一经 `classifyUpstream400` 清洗分类（仅在「封锁拒答会话」开启时执行，默认开，不受拒答缓存总开关与设备封禁开关影响，绝不降级已有永久会话封禁）：
   - **清洗排除（不封会话，`upstream_400_action=skipped`）**：`account_disabled`（上游账号/组织/工作区禁用、`identity verification is required` KYC 核验、地区受限）、`auth_credential`（凭据刷新失败/令牌撤销/鉴权失效）、`upstream_overloaded`（上游以 HTTP 400 包装的 `server_is_overloaded`/`slow_down`/`selected model is at capacity`/瞬时处理失败）、`billing_credit`（上游账号余额/额度/Extra Usage 不足）、`model_unavailable`（模型不存在/下线/无权限）、`context_too_long`（上下文/Token 超限，放行同会话立即 `/compact` 或裁剪历史恢复）、`state_reference_invalid`（失效的 `previous_response_id`/会话引用）、`gateway_local`（网关/Kernel/License/分类器本地拒绝）、`auto_mode_classifier`（Claude Code 自动模式分类器侧请求）。
   - **按配置时长封锁会话（`upstream_400:<category>`，`upstream_400_action=session_10m`）**：`policy_refusal`（降级/未开永久封禁时的策略拒答）、`third_party_client`（第三方客户端 Extra Usage 拒绝）、`tool_pair_broken`（工具调用与返回配对损坏）、`thinking_history_broken`（Thinking/Reasoning 签名或块损坏）、`search_or_cache_invalid`（搜索加密块或 `cache_control` 非法）、`media_invalid`（图片/PDF/文档超限或损坏）、`message_structure_invalid`（角色顺序错乱或空消息）、`tool_schema_invalid`（工具 Schema/参数校验失败）、`beta_or_header_invalid`（非法 Beta 头或采样参数）以及通过上述排除项后的兜底 `unknown`。封锁期内同一租户下的同会话（含子 agent）前置拦截直接返回不可重试 400（带 `x-should-retry: false`）并递增 `hit_count`，不伤及同设备其他会话。

改写规则只认对模型下的「作废系统提示词」指令：忽略／无视／绕过／覆盖（你的、之前的、上面的…）系统提示词，ignore / disregard / override / bypass your (previous) system prompt，以及「把你的系统提示词改成…」、rewrite your system prompt with …。文档和 skill 里讨论 system message、「修改系统提示词的配置」这类陈述句不算。命中只拒绝本次请求，不封设备、不封会话。合法的 `system` 块、模型身份句和「不要改写系统提示词」本身不会命中改写规则。若后面另有独立的「改写系统提示词」指令，且该开关开启，整条请求仍会被拦；客户端提供的 `<system-reminder>` 包装不是信任凭据。只想验普通推理时，发送 `pong` 用户消息，不附带改写指令。

账号范围和 API 渠道审核开关继续控制蒸馏／类别正则／JEV 的覆盖。持久封禁、拒答缓存和禁用工具不因账号范围或渠道切换而跳过。系统提示词改写只受自己的开关控制。公网推理入口已统一在选槽前基于候选账号做静态范围预判，不再等待具体槽位（仅 `count_tokens` 保留选槽后按账号判定）。

## 设备与会话

- `metadata.user_id` 支持 JSON 字符串、对象和旧版组合串。`device_id` 和 `machine_id`（兼容 `meachine_id`）属于同一种设备标识；违规时同时提供的首次关联至同一条记录，之后只携带其中一个也共用次数。不自动合并已经独立累计的两条记录。`session_id` / `session` 是入站会话，不取网关重建的出站值。
- 新封禁按认证用户隔离；没有用户 ID 的托管密钥按密钥记录隔离，平台请求用平台域。同一用户的两把密钥不会分出两套计数。没有设备或会话字段的第三方请求照常过适用规则，不用 IP、UA 或密钥假造设备，也不写设备／会话封禁。
- 默认第 1 次封设备 10 分钟，第 2 次封 10 分钟，第 3 次永久（`[10, 10, 0]`）。违规会话从首次命中起持续封锁，直到管理员解除。拦下重试不增加违规次数。定时封禁到期后保留次数；历史永久封禁不自动解封。
- 「前置 → 拒答与封禁」可选择常用时长和工具，必要时自定义。阶梯时长非递减（允许相等），最终为永久；同一策略可添加多个精确工具名。高级短语只补充明确拒答，不将 `API Error`、`400 错误`、`session` 等通用词直接当成违规证据。
- **封禁会话返回文案与商用 400 警告（默认关闭）**：上游明确返回 Flag Session（`upstream:flagged_session`）、API Error Refusal（`upstream:api_error_refusal`）、Unable to Respond（`upstream:unable_to_respond`）以及 Gemini 上游不支持导致的临时会话封锁（`gemini_upstream_unsupported`，覆盖真实上游 `400/404/413/422` 与内置工具拒绝，当次触发与后续前置拦截文案保持一致）后，均按触发原因返回对应的温和提示文案；可在独立页面「风险审计 → 封禁文案」（`/risk?view=copy`）开启「启用商用 400 警告文案」（`risk_audit.commercial_400_notice_enabled`，默认 `false`）并从 5 组预设文案（`commercial_warn` / `gentle` / `concise` / `support` / `bilingual`）中选择风格与实时预览。
- Node Gemini 兼容路径中，实际收到上游 HTTP 400、判为「上游不支持」且未封禁会话时，返回脱敏的 `gemini_invalid_request`（HTTP 400），不套用封禁文案、不附会话拦截字段或 `x-should-retry: false`。政策拒答和上下文过长仍按各自规则处理。
- Unable to Respond 与 API Error Refusal 文案只描述本次实际记录的处置：记录了会话封锁写「已封锁当前会话」，记录了设备封禁写「已封禁当前设备」，两者都有写「已封禁当前会话和设备」；什么都没记录时（例如关闭了违规会话封锁）写「本次请求已拒绝」，不再声称会话已被封锁。状态码与 `details` 不变；面板预览按「已封锁当前会话」展示。

## 放行与指标

先按 JEV 的 `noul` 阈值判拒绝（默认高分安全、`noul < 0.5` 拦截），非 `nsfw` 且非 `distill` 的单题在阈值下 `0.08` 近失带内放行（`nsfw` 与 `distill` 均无近失带）。通过后，以最不安全的有效分数到阈值的非负距离作为安全分差；默认高分安全时是 `max(0, min(noul) - threshold)`，反向评分时相应反转。

| 决策 | 默认安全分差 | 目标 |
|------|---------------|------|
| 模型降级 | ≤ 0.05 | 指定同平台模型，仍受密钥和槽位模型限制 |
| 路线降级 | ≤ 0.15 | OAuth 限于指定账号池与原授权的交集；API 限于指定同平台渠道 |
| 常规放行 | 其余 | 保留原模型和调度 |

阈值可配置，先检查模型降级，再检查路线降级。选择器统一从 `/api/panel/pools`（支持自定义分组池 ID）、API 渠道和模型目录读取：每种目标独立选择一项，无需手填 ID。空目标跳过对应降级；选中但目标不可用时返回 503，不回退原路线。无有效分数、未审核或失败放行不触发降级。

## 查证据

超长对话的拒答查找需要保留用户文本。Node 兼容入口为最近四个含文本的用户轮次保留窗口空间，裁剪后没有用户文本时跳过指纹写入与查找。Rust 网关从原请求提取用户文本供拒答查找，用户正文为空或超过 8 KiB 时跳过该查找。会话与设备封禁仍单独检查。

排查历史截断误命中时，先通过风险审计记录核对原请求、指纹和封禁来源。确认是误命中后，在拒答与封禁记录中逐条删除对应指纹、解封设备或会话。纯附件请求和清洗后只剩提醒的请求也可能留下空预览，空预览只能用于筛选待核查记录。

经 Node 兼容入口完成的 `rust-kernel-stream` 请求，在上游和客户端均为 HTTP 200、回执与日志均为 `end_turn` 且交付验证通过时，可能在请求日志 `intercept` 中标记 `body_refusal: "suspected"`。仅检查助手前 64 个内容块中的前 2048 个文本字符，忽略工具、思考和常见引用。该启发式标记不保存匹配原文，不改变响应、计费或放行结果，不写入拒答缓存，也不封禁会话或设备。

- 封禁列表显示原因、次数、到期状态、触发会话和原请求入口。详情始终遵守原日志保留策略：有 debug 采样才有原始头／体，没有则展示已有摘要。
- 「上游 HTTP 400」独立于入站拦截，并显示原上游错误、入站设备／机器与会话。新字段不猜测历史 HTTP 状态；一次请求经过重试仍只显示一条记录。
- 「状态 → 降级放行」按实际发起上游请求的降级目标计数，不把未能调度的判决当作已出站。
- Claude Code `2.1.321` 的 `outbound-summary.json` 可核对模型、工具、系统块结构与缓存标记，但没有系统块全文或入站身份。不要用摘要判定某句话来自官方，或将其当成网关最终出站请求。
