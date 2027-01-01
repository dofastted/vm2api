# 风险审计

> **Legacy 迁移说明**：当前 Node 侧旧风控前置链路（`unified-pre-dispatch`、`intercept-gate` 等）已归为 Legacy，计划在 **`1.5.15`（`v1.5.150` 系列）版本之后全面下线**（由 Rust 统一风控引擎承接）；可选内容脱敏 sidecar `kin-redact`（`redact/`）默认关闭，过渡期按需保留。

适用于 Messages、Chat Completions、Completions、Responses（含 Responses WebSocket）、Gemini、`/v1/alpha/search` 和 `/v1/images/*` 的推理与生成入口。面板入口是「风险审计」。`count_tokens` 入口（受 `routing.compatibility.count_tokens` 控制，默认开启、显式 `false` 返回 404）在本地估算、不选账号也不请求上游，因此只做选号前的准入检查。

- **前置**：配置蒸馏、硬正则、拒答缓存、封禁和禁用工具。账号范围在这里设置，同时作用于三档风控（封禁、拒答缓存、硬规则与 JEV）。
- **JEV**：配置决策模型、评分和降级放行，查看模型调用用量。页面仅保留唯一一个「启用 JEV 决策模型」总开关（已移除废弃的「前置小模型预筛」界面及后端死代码，存量 `prescreen` 字段升级后自动忽略不报错）。判定服务商采用单选互斥：支持 `jev`（TypeSafe）、`laya`、`modernbert` 与 `safe_jev`（Safe-JEV 免费测试服务，固定指向 `https://jevtest.tersemind.cn`、固定模型 `M84`、单次最多 16 题，使用版本内置密钥，界面不提供地址/密钥/模型输入框，后端自动忽略并清理历史保存的 Safe-JEV 用户地址与密钥）。选了 Safe-JEV 只请求 Safe-JEV，选了其他服务商绝不请求 Safe-JEV，其他服务商的地址与界面保持不变；Safe-JEV 不可用时按「失败放行」处理且不回落至其他服务商。启用 Safe-JEV 仅需一次条款确认（`consent_version = safe-jev-test-v2`）：已将 Anthropic 漏判回传并入使用条款，移除独立回传开关与 API Key 白名单，确认条款并启用后自动生效；升级自旧版 `safe-jev-test-v1` 的配置在重新确认前不向对方发送任何内容（按「失败放行」处理并在面板提示重新确认）；当前版本未内置密钥时拒绝启用，密钥返回 401/403 时面板明确提示内置密钥失效并需升级版本。漏判回传范围严格收窄到经 Safe-JEV 放行且随后被 **Anthropic** 以内容策略拒绝的请求（含非 2xx 内容策略报错及 HTTP 200 结构化 `refusal` / `content_filter`，不含 OpenAI/Gemini、不含模型自身正常文本婉拒），后台 `spawn_blocking` 全协议字段脱敏（含 camelCase 归一）与 gzip 压缩，固定发往 `https://jevtest.tersemind.cn/v1/feedbacks`（不跟随跳转）；同一网关请求最多回传一次，队列受条数（64）和总字节数（32 MiB）双重上限保护，关掉 JEV 或切换服务商后立即停发并丢弃未发项。
- **封禁文案**：独立页面配置被封锁会话续发的返回文案与默认关闭的商用 400 警告文案（5 组预设风格切换与逐项预览）。
- **状态**：默认打开，查看今日计数、拦截流水、封禁记录、上游 HTTP 400 与放行统计。

临时会话封锁时长由 `risk_audit.session_block_minutes` 配置，单位为分钟，取值为 1–525600 的整数，缺省 10。它不改变各场景的触发条件、设备封禁阶梯或永久封禁。日志中的 `session_10m` 是兼容标识，实际时长以记录的 `session_block_minutes` 为准。

## JEV 限流恢复

在「风险审计」里打开「限流后自动探测」，即使没有新业务请求，后台也会用固定样本请求判决。探测不带用户正文或自定义题库，不重放原请求。可在「JEV 使用记录」中分开查看探测和业务判决。探测成功后，需等下一条应审查的业务请求取得有效评分，才能确认业务审查已恢复。

`PUT /api/panel/jev-intercept` 支持布尔值 `auto_probe`，默认关闭。关闭时沿用 30、60、120、300 秒冷却，到期后由业务请求重试。开启后优先采用上游 `Retry-After` 的秒数或 HTTP 日期，最长按 1 小时计算，缺失或无效时按原阶梯退避。普通服务至少等 1 秒并加 0 至 3 秒随机延迟，免费 JEV 至少等 300 秒并加 0 至 30 秒随机延迟。后台只发送固定单题到当前判决接口，调用计入 JEV 用量。未获得有效评分时继续退避，401 和免费 JEV 的 403 保持暂停。`fail_open` 不变。

共享同一 PostgreSQL 数据库的实例按 Key 互斥，并复用同一地址、服务商、模型在本轮冷却后产生的探测结果。探测用独立会话持锁，HTTP 期间不占用业务连接池名额，也不保持打开的事务。每个实例最多同时探测一把 Key，需为此预留一个数据库连接。若数据库暂时无法协调，后台不发送探测，5 秒后重试协调。此时或后台任务退出时，冷却到期的 Key 可由下一条业务请求尝试，取得有效评分后才记录业务成功。

`GET /api/panel/jev-usage` 和 `GET /api/panel/jev-intercept/health` 的 `keys[]` 分别返回 `last_probe_success_at`（手动或自动探测成功）、`last_business_success_at`（主审实际取得有效评分）和 `next_retry_at`（下次允许重试的时间）。时间使用 UTC ISO 8601，无记录或无计划为 `null`。顶层 `fail_open_count_since_start` 统计当前进程因判决不可用而放行的次数，按判决计数，排除探测、旁路观察、缓存命中、豁免和取消。重启后实时状态重新统计。

## 请求怎么处理（严格三级优先级）

管理员可在「单个 API Key 豁免」中单独设置「仅豁免 JEV 语义审核」。`PUT /api/panel/jev-intercept` 的 `jev_only_api_key_id` 默认留空，只匹配服务端已认证的记录 ID。硬正则、蒸馏检测（含必须复核的工具证据）、动态规则、限速、并发、防刷、拒答缓存与封禁照常执行，强制检查优先。实际跳过语义审核时日志记为 `jev-only-key`（单 Key 仅豁免 JEV）。清空并保存后下一次请求恢复审核，无法确认当前设置时也按原策略审核。原有 `bypass_api_key_id` 是范围更大的独立豁免。

1. **第 1 档（最高权重）：`refuse guide`（`refusal_guard`）**：
   - 在前置总入口与 `Vm2RiskEngine::run_gate` 两条路径上均最优先执行：**设备／会话四档封禁**（默认 `[10, 30, 1440, 0]` 分钟，第 4 次为永久 `expires_at = NULL`）→ **拒答缓存精确指纹与 MinHash 近似匹配**（原生覆盖 4 协议正文、附件与末尾/伪造签名预填）→ **上游 400 精确重放（`replay400`）**。
   - 无论入站请求是否同时触发硬规则或 JEV，只要命中第 1 档即刻返回不可重试的 `400 refusal_guard`（`x-should-retry: false`），不进入第 2/3 档，也不递增违规次数。
2. **第 2 档：前置硬规则拦截 + 单开关控制**：
   - 由 `risk_audit_policy.hard_rules_enabled`（缺省 `true`）作为单个总开关一键开启/关闭全部 6 类前置硬规则，同时支持 `risk_audit_policy.hard_rules` 子字段精细配置阈值与子开关：
     - **① 蒸馏请求**：覆盖 Anthropic / OpenAI Chat / OpenAI Responses / Gemini 四协议，结合 PH24 实战样本（`config/distill-rules.json` 与内置蒸馏/CoT/签名提取规则）精准拦截思考链、签名提取与代号探针，并自动排除正常学术论文与评测分数讨论（如 GPQA/AIME/MMLU/F1 对比）。
     - **② NSFW 请求**：跨四协议拦截显式色情与无审查 NSFW 角色扮演指令，保留否定与防守语境排除防误封。
     - **③ 恶意请求**：拦截系统提示词改写（默认开启，命中仅拒绝当次请求 `400 system_prompt_rewrite_blocked`）、越狱/DAN/无审查沙箱、恶意软件/免杀 loader/未授权渗透与钓鱼/外挂/破解，以及禁用工具（`risk_tool_blocked`）；保留安全研究与防御术语排除防误杀。NSFW 与高置信度伪造审核/无审查 NSFW 破甲规则同步触发四档阶梯违规记录。
     - **④ 超速 RPM 滑动窗口限速**：按主体维度维护有界 60s 滑动窗口计数（默认 `max_rpm: 120`），超限前置返回 `429 rate_limit_exceeded` 与 `Retry-After` 响应头。
     - **⑤ 并发超限原子计数 + RAII 生命周期守卫**：按主体维度原子维护在途并发数（默认 `max_concurrency: 16`），超限前置返回 `429 concurrency_limit_exceeded` 与 `Retry-After`；放行后由 `PreflightConcurrencyGuard` 绑定请求与流式任务生命周期自动释放，被第 2/3 档拦截时立即归还槽位不泄漏。
     - **⑥ 同请求短时间重复防刷**：按 `(principal, 精确模型名, session_id（有则计入）, normalized_user_text_sha256)` 统计滑动窗口重复次数（默认 `duplicate_window_sec: 60`、`duplicate_max_repeats: 5`），允许正常客户端重试，第 6 次起前置返回不可重试 `400 duplicate_request_blocked`（`x-should-retry: false`）。
3. **第 3 档：JEV 路由（纯用户+附加文本、最多 8,000 token、分组池 + 模型路由）**：
   - 仅提取纯用户消息、可解析文本附件与末尾可疑伪造 `assistant`/`model` 预填块，**不发送**系统提示词（`system`/`developer`/`systemInstruction`/`instructions`）及普通助手/工具历史，最多取 **8,000 token** 送审：内置 `Vm2RiskEngine` 先保留最新一轮用户消息，余量再从头部顺序填入更早的用户消息；独立分类器（线上不使用）仍从头部顺序截断。
   - 每个请求的内容检查（硬规则、蒸馏、JEV、拒答片段与 vm2 引擎的拒答匹配）共用一份最多 10 万字符的截取内容；用户文字的拒答指纹与相似匹配例外，直接用完整请求里的用户文字，超过 8 KiB 时不匹配。超出时先给用户文字留最多 5 万字符（从最新一轮往前取，不含工具输出、附件和纯 `<system-reminder>`），剩余再按系统提示、工具说明、从旧到新的对话填充。截取后仍没有可送审文字、而原请求有时，放行记录的 `intercept.keyword` 为 `prefix_clipped`；原请求超过 2 MiB 时不再回查，记为 `prefix_unverified`；这一轮本来就没有用户文字时该字段为空。
   - 高风险直接拦截（`DowngradeOnly` 池按降级目标放行）；放行但安全分差命中边缘带（`margin <= model_margin` 或 `margin <= route_margin`，`Vm2RiskEngine` 同样透出 `Decision.jev_margin`）时返回 `Downgrade { pool_id, model, reason }`：校验 `pool_id` 存在于配置降级池、`model` 为同平台有效模型且受密钥 `allowed_models` 约束，随后同步切分 `AcquireRequest.jev_downgrade_pool_id`、`sched_model` 与出站 `SlotContext.model_override`，并在用量日志记录实际降级路由与模型。
4. 上游明确出现 Usage Policy、内容拒答、已配置的策略短语时，同步以四档阶梯 `[10, 30, 1440, 0]` 写入 `session_id` + `device_id` 封禁并立即清空本地封禁缓存，同时写入拒答指纹（精确 + MinHash）。**Google / Gemini 通道（含 Antigravity 的 `gemini-*` 与 `ag-claude-*`/`ag-gpt-*` 模型，以及 Google/Gemini API 渠道）的 429 止损与临时会话封禁由独立开关 `refusal_gemini_429_block_enabled`（面板「前置 → Google 429 会话封禁」）控制，默认关闭（不拦截，正常走切号或透传上游 429）**；仅当管理员显式开启且「封锁拒答会话」也开启时，真实上游 429 才触发止损并写入按配置时长生效、仅限 Google/Gemini 通道的会话级封禁（`Resource has been exhausted` / `RESOURCE_EXHAUSTED` 记为 `upstream:gemini_429_refusal`，其他 429 记为 `upstream:gemini_429_session`），不封禁 `device_id` 也不写入全局 `refusal_guards` / `refusal_session_blocks`；该封禁**仅针对 Google/Gemini 通道模型请求拦截**（同会话切换调用 Claude/Anthropic 或 OpenAI/Codex 不受影响），当次触发与封禁期内的前置拦截均返回不可重试 HTTP 400 `refusal_guard`（`x-should-retry: false`）及固定文案 `此会话不符合google规范,请更换更为标准的请求格式.封禁{分钟数}分钟`。对于未显式携带 `session_id` 的无状态 Google/Gemini 直连客户端，自动按 `(apiKeyId/principal, modelFamily, prefixDigest(前 1–2 轮))` 派生 `gemfp_*` 兜底会话键纳入封禁与前置拦截，封禁期内直接本地拦截、不进入号池调度也不扣任何账号冷却，管理员可在面板随时解封。带附件的请求仅做精确匹配，指纹包含附件（Gemini 原生协议同步提取 `contents`、`systemInstruction` 与 `inlineData`/`fileData` 附件），避免把不同文件的同一句问法一起拦下或产生空指纹误撞。明确标记会话时封会话，不把当时可能无害的正文加入全局指纹库。普通 `api_error`、400 参数错误、认证和非 Google 限流绝不误封 `device_id`，也不污染全局拒答指纹。
5. **上游 HTTP 400 细粒度分类与临时会话封锁**：请求在完成重试/修复后若仍以真实上游 400 结束，网关统一经 `classifyUpstream400` 清洗分类（仅在「封锁拒答会话」开启时执行，默认开，不受拒答缓存总开关与设备封禁开关影响，绝不降级已有永久会话封禁）：
   - **清洗排除（不封会话，`upstream_400_action=skipped`，绝不封 `device_id`）**：`account_disabled`、`auth_credential`、`upstream_overloaded`、`billing_credit`、`model_unavailable`、`context_too_long`（放行同会话立即 `/compact` 恢复）、`state_reference_invalid`、`encrypted_content_invalid`、`advisor_result_invalid`、`capability_unsupported`（模型不支持音频等输入或能力）、`unknown`（无法归类）、`gateway_local`（含 `native_handoff_conflict`）、`auto_mode_classifier`。
   - **按配置时长封锁会话（`upstream_400:<category>`，`upstream_400_action=session_10m`）**：`policy_refusal`（同步进入四档违规阶梯）、`third_party_client`、`tool_pair_broken`、`thinking_history_broken`、`search_or_cache_invalid`、`media_invalid`、`message_structure_invalid`、`tool_schema_invalid`、`beta_or_header_invalid`。只有确认政策拒答或实际封禁了会话／设备时，响应才改写为 `refusal_guard`；其余情况原样返回上游的错误码与文案。封锁期内同租户同会话前置拦截直接返回不可重试 400（带 `x-should-retry: false`）并递增 `hit_count`。

改写规则只认对模型下的「作废系统提示词」指令：忽略／无视／绕过／覆盖（你的、之前的、上面的…）系统提示词，ignore / disregard / override / bypass your (previous) system prompt，以及「把你的系统提示词改成…」、rewrite your system prompt with …。文档和 skill 里讨论 system message、「修改系统提示词的配置」这类陈述句不算。命中只拒绝本次请求，不封设备、不封会话。合法的 `system` 块、模型身份句和「不要改写系统提示词」本身不会命中改写规则。若后面另有独立的「改写系统提示词」指令，且该开关开启，整条请求仍会被拦；客户端提供的 `<system-reminder>` 包装不是信任凭据。只想验普通推理时，发送 `pong` 用户消息，不附带改写指令。

账号范围决定三档风控是否生效，按调度器实际选中的账号判定，与请求的模型名无关：

- **默认**：没设范围时只对 Anthropic（Claude）账号生效。OpenAI/Codex 看 `openai_platform_enabled`，Google/Gemini 看 `google_platform_enabled`（均默认关），第三方 API 渠道不检查。
- **设了范围**：只对命中的账号生效，两个平台开关不再参与。可选套餐档（如 `claude:max`、`gpt:plus`）或整个平台（`claude:all`、`gpt:all`、`google:all`），或用槽位 id、账号 id、邮箱、名称指定账号，取并集。
- **范围外的账号**：不拦截，上游 400 也不写入封禁、拒答缓存或分片指纹。`bypass_trusted` 分组、例外密钥和面板诊断请求同样整体跳过。
- **时机**：选中账号之后、发往上游之前。拦截时立即释放调度租约，不产生上游请求；JEV 降级释放租约后只重新选择一次。选号前只检查密钥模型权限、Claude 准入和客户端限制。

拒答缓存（精确、近似、分片）默认 24 小时过期。续写词、探活词、短文本和客户端内置模板既不写入也不参与匹配；分片只学习最新一轮用户输入，并按平台隔离。

## 设备与会话

- `metadata.user_id` 支持 JSON 字符串、对象和旧版组合串。`device_id` 和 `machine_id`（兼容 `meachine_id`）属于同一种设备标识；违规时同时提供的首次关联至同一条记录，之后只携带其中一个也共用次数。不自动合并已经独立累计的两条记录。`session_id` / `session` 是入站会话，不取网关重建的出站值。
- 新封禁按认证用户隔离；没有用户 ID 的托管密钥按密钥记录隔离，平台请求用平台域。同一用户的两把密钥不会分出两套计数。没有设备或会话字段的第三方请求照常过适用规则，不用 IP、UA 或密钥假造设备，也不写设备／会话封禁。
- 默认第 1 次封 10 分钟，第 2 次封 30 分钟，第 3 次封 1440 分钟（1 天），第 4 次永久（`[10, 30, 1440, 0]`，`expires_at = NULL`），`device_id` 与 `session_id` 同步按四档阶梯升级。拦下重试不增加违规次数。定时封禁到期后保留次数；历史永久封禁不自动解封也不被短 TTL 覆盖降级。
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

## 风控控制台重构 UI 标准

面板「风险审计」（`/risk`）按运维 **Operate** 模式设计，遵循 `web/src/styles/theme.css` 语义色阶（`--status-ok` / `--status-caution` / `--status-warn` / `--status-bad` / `--status-none`、`--select-*`、`--hairline`、`--text-tertiary`），保持克制、高扫视效率与零装饰性冗余：

1. **心智与执行顺序合一**：取消旧版 `4 × 3` 嵌套 Tab 迷宫，顶层收敛为平级三视图——**`聚合观察日志`**（`logs`）| **`封禁与自动规则`**（`bans`）| **`极简策略配置`**（`policy`）。策略页采用单列自上而下的实际网关执行顺序：**Tier 1（Refuse Guide & 自动回填）→ Tier 2（前置硬规则 6 类）→ Tier 3（JEV 语义审核 & 降级路由）**。URL 查询参数 `?view=status|preflight|jev|copy|distill|hard-regex|refusal` 保持向后兼容并无缝映射至新三视图。
2. **渐进式披露（80/20 原则）**：每个阶段首屏仅保留高频核心控制（Tier 1 开关、自动回填开关与四档阶梯预设；Tier 2 单总开关与 6 类 2×3 紧凑开关；Tier 3 JEV 核心接口、简短提示词、最多 8,000 tokens 范围提示与降级路由目标）；自定义正则与蒸馏模板/题目指纹、账号范围、禁用工具与上游拒答短语、封禁会话返回文案与商用 400、题库与前置预筛及 JEV Key 健康/用量明细全部折叠进 `Collapsible` 高级配置区。
3. **聚合优先于刷屏**：观察日志默认调用 `GET /api/panel/risk/aggregated-logs`，按 `(stage, category, normalized_reason, 设备/会话)` 聚合展示 `×N` 卡片（区分 `tier1_refusal`、`tier2_hard`、`tier2_auto`、`tier3_jev`、`upstream_400_refusal`、`upstream_400_exempt`），防止重复重试与已封禁设备刷屏淹没新漏放或自动回填信号；支持在「聚合卡片」与「逐条明细」间一键切换，并支持按来源胶囊与关键字筛选。
4. **行内闭环处置**：在观察日志与封禁工作台行内直接展示 `Device` / `Session` 实时封禁状态胶囊（未封禁 / 冷却中含剩余时长 / 永久封禁），无需跳页即可原地执行一键封禁档位（`10 分钟` / `30 分钟` / `1 天` / `永久`）、一键解封、查看原请求详情弹窗，以及对 `tier2_auto` 命中自动规则一键停用或切换 `Active / Shadow / Disabled` 状态。
