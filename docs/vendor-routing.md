# 厂牌业务配置

`GET /api/panel/routing` 和 `PUT /api/panel/routing` 的 `data` 含 `vendors`、`routing_version`、`applied`、`redaction_runtime`。PUT 只提交改动字段，例如 `{"vendors":{"openai":{"scheduler":{"strategy":"fill"}}}}`。`vendors` 是三家的完整配置，`applied` 表示当前网关已加载该版本。`redaction_runtime.<厂牌>` 返回 `enabled`、`ready`、`active` 布尔值。宿主同步另看 `gemini_sync`。旧共享字段 PUT 返回 400，报错指向新路径。

以下路径相对 `vendors.anthropic`、`vendors.openai`、`vendors.google`。A、O、G 分别表示这三家。`_ms` 单位毫秒，`_seconds` 单位秒，计数和时长为整数，开关为布尔。默认按安装模板，首次加载旧文件按实际值固化，含旧文件缺项时 Rust 的缺省值。厂牌已有专用的完整设置对象保留原路径，复用既有校验和宿主协议，避免两套可写副本。

付费 API 按渠道出站协议选 A（Anthropic）、O（OpenAI Chat / Responses）或 G（Gemini）。混合默认池 Virtual Legacy API 和 Virtual Legacy All 在请求时按目标模型厂牌选择默认策略，绑定渠道以渠道厂牌为准。混合分组池保留迁移时的策略，单厂牌分组池继承所属厂牌。四个 `sticky_escape_*` 在分组池里没有单独设置：单厂牌池用所属厂牌的值，混合池用安装默认。

`routing_version` 是网关运行时快照的整数版本。`vendors` 取自已加载快照，加载失败时 `applied=false`，返回上次已加载的值和版本，无法读取快照时两者为 null。`applied` 为布尔值。Google 宿主需要同步时检查 `gemini_sync.ok`，false 表示宿主未完全应用，此时 `applied=false`，`vendors` 仍表示网关值。`gemini_sync=null` 表示本次无需同步。

## scheduler

分组池可在「同优先级调度策略」中选「按剩余额度平衡」，或通过 `POST /api/panel/pools`、`PATCH /api/panel/pools/:id` 设置 `intra_tier_strategy` 为 `quota_balanced`。选回 `inherit` 即恢复继承。厂牌默认策略仍为 `balanced`。

该策略只调整同一角色、同一优先级内可用账号的分配。新会话和需要改派的请求按剩余额度调整权重后平滑轮转。已绑定的会话仍按原有粘性规则续话，单个重会话可能继续消耗原账号的额度。续话不再按请求次数重复扣轮转分。

取 5 小时和 7 天窗口中较小的剩余比例，将它的平方作为原权重的系数，系数最低 5%，结果四舍五入且至少为 1。比如原权重均为 100，剩余 90% 和 25% 时，有效权重分别为 81 和 6。缺少额度数据的账号采用同角色同档账号的剩余比例中位数，整档都缺数据则沿用原权重。并发上限与权重独立，低权重取整后可能相同。

|字段|厂牌|安装默认|范围|读取方|
|---|---|---|---|---|
|strategy|全部|balanced|balanced / fill / cache_first|vm2-schedcfg 默认池、继承策略的分组池。Google 选 `cache_first` 时，网关按它选账号，宿主按 `balanced` 运行|
|reset_priority|全部|true|开关|vm2-schedcfg 节点|
|queue_max|全部|50，G 32|1–999，G 0–64|默认池、G 宿主|
|queue_timeout_ms|全部|30000，G 20000|0–600000，G 100–600000|默认池、G 宿主|
|queue_keepalive_delay_ms|全部|50000|0–90000|gateway-proto 排队保活|
|stream_keepalive_ms|全部|15000|0–3600000，0 关闭|gateway-upstream 流保活|
|cancel_drain_timeout_ms|全部|5000|0–5000|gateway-upstream 取消排空|
|signature_repair|A|true|开关，任一思考签名保留开启时生效|failure_and_retry|
|max_primary_sessions|全部|null|null 或 1–20|vm2-schedcfg 节点，null 使用套餐规则|
|max_subagents_per_session|O G|null|null 或 0–20|vm2-schedcfg 节点|
|credential_health|全部|enforce|off / shadow / enforce|scheduler-core 凭据健康策略|
|max_account_switches|全部|3|0–20|gateway-upstream pre_dispatch|
|max_accounts_per_request|全部|4|1–16|pre_dispatch|
|max_total_attempts|全部|12|1–100|pre_dispatch|
|total_retry_deadline_ms|全部|120000|1–3600000|pre_dispatch|
|max_same_account_retries|全部|3，旧文件缺省 1|0–100|failure_and_retry|
|same_account_retry_delay_ms|全部|500|0–600000|failure_and_retry|
|same_account_retry_max_hop_ms|全部|10000|0–3600000，0 禁止同号重试|failure_and_retry|
|first_byte_timeout_ms|全部|600000，G 180000|100–3600000|dispatch、G 宿主|
|stream_idle_timeout_ms|全部|180000|30000–3600000，G 下限 100|dispatch、G 宿主|
|keep_session_home|A O|false|开关|unified 获取槽位|
|home_slot_busy_retry_ms|A O|2000|0–600000|failure_and_retry 原槽忙等|
|home_slot_busy_max_wait_ms|A O|0|0–3600000，0 等至请求截止|failure_and_retry|
|websocket_enabled|全部|true|开关|Responses WS 各请求，O 同时控制 Codex 上游|
|eager_tool_streaming|A|true|开关|dispatch|
|delivery_mode|A|realtime|realtime / verified|dispatch|
|fable_requires_max|A|true|开关|vm2-schedcfg Anthropic 配额、探测与账号可用性|
|fable_7d_gate|A|false|开关|vm2-schedcfg Anthropic 配额|
|account_max_concurrency|O|null|null 或 1–1024|vm2-schedcfg Codex 账号并发|
|attach_native_side_requests、intercept_side_requests|G|true|开关|gemini-host.py|
|side_request_block_list|G|["/v1internal:writeTrajectoryAcls"]|最多 64 条不重复路径，每条以 / 开头，最多 256 字符，禁空白、控制字符和 /internal 子树|gemini-host.py|
|prompt_policy|G|{"preset":"default"}|preset 为 default / zero|pre_dispatch|
|acp_spec|G|{}|对象，可选 acp_admission_v1 布尔，缺省由 worker 协商|request_prep|

## session

|字段|厂牌|默认|范围|读取方|
|---|---|---|---|---|
|enabled、machine_enabled|全部|true|开关|vm2-schedcfg 默认池|
|session_ttl_seconds|全部|A 86400，O、G 3600（保留显式旧值）|60–604800，G 可为 0 关闭|默认池|
|machine_ttl_seconds|全部|604800|60–2592000|默认池|
|session_queue_max|全部|16|1–128|scheduler-core 会话队列|
|session_busy_wait_ms|全部|5000|0–30000|scheduler-core acquire|
|session_overflow_policy|全部|wait_then_spill|wait_then_spill / spill_immediately / strict|scheduler-core acquire|
|foreign_session_retention_days|A|0|0 / 7 / 30 / 90 / 180 天|gateway-upstream foreign_session|
|session_queue_timeout_ms|全部|60000，O 120000|1000–300000，O 迁移取重试预算截到 60000–300000|scheduler-core 会话队列|
|sticky_escape_enabled|全部|true|开关|scheduler-core quality_stats|
|sticky_escape_ttft_ms|全部|15000|0–3600000|quality_stats|
|sticky_escape_error_rate|全部|0.5|0–1 小数|quality_stats|
|sticky_escape_cooldown_ms|全部|180000|0–3600000|scheduler-core engine|
|session_affinity_first、keep_pin_on_model_gate|全部|true、false|开关|gateway-upstream request_prep|
|gate_derived_sessions|全部|false|开关|pre_dispatch|
|skip_session_gate|O|false|开关|pre_dispatch|
|outbound_session|A O|rebuild|rebuild / passthrough|dispatch|
|reject_foreign_session|A|off|off / observe / enforce|unified Claude VM|

## redaction

三家使用原 `redaction` 对象的相同字段与校验。`enabled=false`、`secrets=true`、`personal=true`、`wordsAnyCase=false` 为开关，`words=[]`、`allow=[]` 为字符串数组，`rules=[]` 为规则数组，`kinds={}` 为分类开关。读取方为 gateway-upstream 原生脱敏器，统一推理路径按目标厂牌选用。

原生 Agent Sessions（`/v1/agent/sessions`）使用 `vendors.anthropic.redaction`，Google Interactions（`interactions:createPerUserQuota` 及其别名）使用 `vendors.google.redaction`。两者都支持请求脱敏和流式、非流式成功响应还原。

Agent Sessions 每次请求使用独立的随机代号，同一次请求的重试和换号复用代号。网关只在本次请求内保留还原映射。模型引用前几轮的敏感值时，客户端会看到当时的代号。统一推理和 Google Interactions 每次仍从 1 开始编号，便于复用相同的提示词前缀。

## 套餐容量

GET 和容量操作的回执包含 `data.capacity_presets.<厂牌>`，其中 `standard`、`high_concurrency` 各为本家套餐行组成的对象，可直接作为 `capacity_defaults` 保存。`current` 取 `standard`、`high_concurrency` 或 `custom`，按当前值逐项比较。标准取自 `config/capacity-defaults.json`，高并发仅将 `max_concurrency`、`session_slots`、`max_sessions`、`max_subagents_per_session` 乘二，按 `capacity::validate` 的字段上限截断，其他字段沿用标准值。套装选择只写具体数值。

`sticky_overflow` 的范围为 0–20，两套默认值用同一个数，不参与翻倍。

`PUT /api/panel/routing` 的 `capacity_action`（`save` / `reset` / `apply`）必须带 `capacity_vendor`（`anthropic` / `openai` / `google`）。`save` 的 `capacity_defaults` 提交所选厂牌全部套餐行，键名前缀分别为 `anthropic_`、`openai_`、`gemini_`。也接受整表，仅使用所选行。`expected_defaults` 同理，只对该厂牌做并发检查，冲突返回 409。响应仍返回完整 `capacity_defaults` 和仅本厂牌的 `capacity_stats`。`apply` 仅处理该厂牌继承默认值的账号。各套餐默认值和范围见 `config/capacity-defaults.json` 和 vm2-core `capacity::validate`。

## 探测

沿用 `health_probe.anthropic`、`health_probe.openai`、`health_probe.google`。每家 `enabled` 控制定时探测，顶层 `health_probe.enabled` 是派生值，取消其写入口。每家新增下列字段，支持局部 PUT。`data.health_probe` 提供运行时值。旧共享项仅用于迁移。vm2-monitors 按 `health_platform(model)` 选择厂牌，gateway-proto 按推理目标选择探测响应。

|相对字段|默认值与范围|读取方|
|---|---|---|
|realtime_probe、intercept_unofficial|true，布尔|定时探测与非官方探测拦截|
|intercept_warmup|仅 A、G，true，布尔|Messages 预热拦截|
|fail_closed|仅 A、O，true，布尔|缺少可调度账号时拦截。G 固定放行，提交该字段返回 400|
|run_on_start|true，布尔|启动及启用时立即探测|
|cache_models|空数组，每项最多 120 字符，空表表示匹配全部|监控器实时快照允许匹配的入站模型，迁移复制旧匹配表，保留前缀匹配语义|
|cache_model|空字符串，最多 120 字符|入站缺少模型时优先返回的模型名，空时取 model_fallback|
|cache_default.enabled、cache_default.prefer_live_snapshot|false、true，布尔|探测缓存响应|
|cache_default.text、cache_default.pong_text|ok、pong，1–200 字符|探测缓存响应|
|cache_default.usage.input_tokens、output_tokens|8、2，0–100000 个 token|探测缓存响应|
|cache_default.model_fallback|单个字符串，1–120 字符。A claude-haiku-4-5-20251001，O gpt-5.4，G gemini-2.5-flash|探测缓存响应|
|match.max_tokens、match.max_prompt_chars|1024（1–4096 个 token）、80（1–512 字符）|探测匹配|
|match.prompts|非空字符串数组，默认见 config/routing.json 的 health_probe.match.prompts|探测匹配|
|match.instructional_probes、require_no_system、require_no_tools、require_single_user、skip_official、allow_missing_max_tokens、sub2api_account_test|true，布尔|探测匹配|
|match.ua_regex|空字符串，最多 200 字符|探测匹配|

`models` 是主动发起探测的模型列表，与入站匹配表独立。`health_probe` 下只接受三家对象。顶层 `enabled`、`interval_sec`、`cache_ttl_sec`、`max_stale_sec`、`probe_all_slots`、`concurrency`、`real`、`gemini` 和上表各旧共享项是迁移输入或派生值，直接写入返回 400。

## 已独立的专用配置

|路径|厂牌|默认值与范围|读取方|
|---|---|---|---|
|compatibility.preserve_pruned_tool_results|A|false，布尔|订阅请求在脱敏前核对同密钥、明确会话及历史，官方原样转发和付费渠道豁免|
|compatibility.tool_result_prune_cache_mib|A|32，16 / 32 / 64 / 128 MiB|工具历史内存缓存，单会话 2 MiB，单段 256 KiB，保留 1 小时|
|compatibility.home_path_unify|A（入口）|true，布尔|在「设置 › Anthropic › 接入」启停。开启时，发往托管槽位（Anthropic CRAG/SHM、Codex OAuth、CRAGGemini）前将客户端 macOS、Linux、Windows 和 WSL 的 2 层家目录路径映射为目标槽位主目录，并在流式/非流式回复中自动还原；付费 API 直连与 Google 官方转发始终豁免。保存后热生效，缺省或 null 按 true 处理|
|compatibility.min_max_tokens|A|`{"enabled":true,"value":128,"mode":"floor"}`，value 为 1–4096 整数 token，mode 为 floor / preserve|仅 Anthropic 付费 API 直连。订阅请求沿用官方输出基线。思考预算不足时始终补到预算加 4096，随后仅在开启且为 floor 时应用 value 下限。preserve 和关闭均保留原有自动补足。允许部分 PUT，省略的键保留原值。旧 no_raise、raise 仅迁移读取|
|codex.convert.completions_to_codex|O|true，布尔|`/v1/completions` 转 Codex，关闭返回 400 `protocol_not_allowed`，独立于 Chat|
|codex.session_isolation_by_key|O|false，布尔|发往 Codex 账号前，把客户端自带的会话标识按 API Key 隔离|
|capacity_defaults.openai_*.ws_warm_target|O|整数 0–128|每个账号独立的 WS 预热目标。Plus / Business 2、Pro Lite 5、Pro 10、Pro Ultra 15。独立的 Business Premium 档默认 0。|

套餐沿用并发分档。两份 Plus 各自预热 2 路，四档各一份的目标合计为 32，各账号之间不分配总额。单账号用 `PATCH /api/panel/vms/:id` 的 `ws_warm_target` 覆盖，`null` 恢复跟随，`0` 仅关闭该账号主动预连，仍可复用连接并保持滚动粘性。禁用 WebSocket 或只用 HTTP 时下发 0，保留保存值。列表和详情分别显示套餐值、账号目标、配置有效上限和限制原因，实际空闲连接数还受请求、代理和资源余量影响。

共享 ABI 2 通过 `describe` 声明 `ws_account_warm_v1` 后，网关在注册和更新时显式传 `AccountEnv.ws_warm_target`。旧协议省略此字段。旧的 `codex.ws_limits.warm_target` 只保留 0 占位，历史值不参与迁移计算。接管和保存时，通过 `ws_warm_reload` 的 GET / PUT 核对全局占位、粘性时长和容量约束，再更新运行中的本地注册账号并回读代次、目标和有效上限。旧内核仅支持全局热更新时也会清零旧目标，并报告 `unsupported`。完全没有热更新能力的在运行旧内核无法在线清除旧值，需升级后重新同步。

路由 PUT 的 `applied` 只表示网关状态。检查 `ws_warm_reload.status` 或套餐回执 `capacity_stats.ws_warm_status`。`applied` 表示同步已确认，`not_running` 表示共享内核或指定账号未运行，`unsupported` 表示协议不支持，`failed` 表示无法确认，可能部分生效。向同一受保护的路由 PUT 提交 `{"ws_warm_sync":true}` 可按最新配置重新同步，无需重启。

`sticky_ttl_ms` 由 OpenAI 会话保持时长换算，关闭会话保持时为 0；只有实际请求续期，心跳和预热不续期。

`warm_account_limit` 仅取 `codex.quota.max_sessions`、OpenAI 调度的 `max_primary_sessions`、`account_max_concurrency` 中最小的正数。账号注册或更新时，`AccountEnv.ws_warm_limit` 单独取该账号的有效并发（套餐或单独覆盖）、会话位、主会话位中最小的正数，不含溢出或收尾余量。两级上限均以 0 表示不附加限制，由内核按账号取严，不计每日额度，不替代代理、入口限制或真实请求准入。派生字段均不可直接写入。

证据文件保留设置三家共用，在 `evidence` 下：`refusal_retain_days`（拒绝和认证事件，默认 30，1–365 天）、`snapshot_retain_days`（会话快照，默认 7，1–30 天；发生过拒绝的会话按前一项保留）、`max_total_mb`（总量，默认 10240，64–1048576 MiB）。超过后从最旧的开始删，已固定的不删，下一次清理生效。PUT 只写这三项且只接受范围内的整数，`evidence` 下其他键保持原值。

`evidence.snapshot_enabled`（布尔，默认 false）决定普通成功请求是否新增会话快照，只有写成 `true` 才开启，保存后不用重启。它不影响拒绝和认证事件留证。关闭时，这些事件之前的正常请求不会留下会话快照，只有事件当次的请求会留证。已有快照仍按上面的规则清理。面板没有这个开关，PUT 也不写它，要直接改 `config/routing.json`。面板保存设置时会用它启动时读到的内容写回，长期开启请改完后重启一次，否则下次保存会把这个键恢复成改动前的样子。

四个保护开关默认都关闭，缺省时也按关闭处理。前三个只有写成布尔 `true` 才打开。用 `PUT /api/panel/routing` 提交，或直接改 `routing.json`，保存后生效，不用重启。面板没有对应控件。

|路径|打开后的行为|读取方|
|---|---|---|
|failover.account_auto_stop|每 30 秒检查一次账号健康记录，把已封号、凭据吊销、需验证或需重新登录的 Claude、Codex、Google 账号停用，并写处置记录和通知。跑在 Google 宿主上的账号除外：需验证、地区不支持、客户端不支持、资格不符时不停用，每小时自动复测。所属厂牌的 `credential_health` 不是 `enforce`，或该厂牌批量熔断时，本轮跳过。手动启用、解封或重新导入凭据后，只有之后的新记录才会再次停用。关闭时不停用、不写处置记录|gateway-bin 账号处置任务|
|failover.refusal_account_cooldown|同一账号 10 分钟内收到 2 次内容拒答，整个账号冷却 20 分钟，1 小时内再犯冷却 30 分钟|gateway-upstream unified|
|concurrency.small_pool_key_cap|Key 绑定的 Claude 池可用账号少于 4 个，或在途请求达到可用账号数的 3 倍时，把该 Key 的并发压到可用账号数的 3 倍。没绑池的 Key 不受影响|gateway-bin Key 并发检查|
|health_probe.anthropic.block.enabled、health_probe.openai.block.enabled、health_probe.google.block.enabled|按厂牌拦截探测请求，直接返回 403，不占用账号：`1+1=` 这类算术探测，以及 `max_tokens` 不超过 8 的单轮短请求。Claude Desktop 的连接测试不受影响，仍在本地返回 200|gateway-upstream unified|

例如 `{"failover":{"account_auto_stop":true}}`，或 `{"health_probe":{"anthropic":{"block":{"enabled":true}}}}`。

GET 和 PUT 回执按运行时读取规则补齐省略的设置，缺省值仅用于返回。

- `quota.exhaustion_guard` 默认 false，`quota.exhaustion_guard_new_session` 默认 0.85，取值不超过 `quota.exhaustion_guard_stop`（默认 0.95）。`inference.prewarm_enabled` 默认 false。
- `codex.quota.daily_session_limit`、`codex.quota.daily_image_limit` 和 `codex.quota.new_session_ratio` 默认 0。`gemini.default_google_search` 默认 true。`failover.max_request_mib` 默认 32 MiB，受进程 `KIN_MAX_BODY` 字节上限约束。
- `compatibility` 下 `detect_proxied_official_cc` 默认 true，`cc_entrypoint` 默认 `cli`，`official_cc_passthrough`、`blocked_clients.openclaw`、`blocked_clients.t3_code`、`claude_code_only` 默认 false。全局 `claude_client_policy` 有效且非 `off` 或 `claude_code_only` 开启时，回执显示 `claude_code_only=true`。单独保存开关时清除全局旧策略，分组池仍可覆盖。

以下沿用原路径、字段、范围、单位和安装默认。A 使用 `tiers`、`quota`、`inference.prewarm_enabled`、`inference.mode_b_*`、`inference.session_idle_ttl_seconds`、`anthropic.brand_sanitizer`、`anthropic.thinking_signature_pool`（默认 `{"enabled":false,"signatures":[],"account_ids":[]}`，支持局部 PUT，最多 2048 条非空无空白指纹与最多 512 个可选生效账号白名单 ID；`account_ids` 留空时对全部 Anthropic 账号生效）、`compatibility.preserve_thinking_signatures`（默认 false）、`compatibility.preserve_thinking_signatures_on_switch`（默认 false）。签名修复移至 `vendors.anthropic.scheduler.signature_repair`，默认 true，failure_and_retry 在本次请求保留签名时读取。O 使用 `codex.quota` 其余字段及 `codex.upstream_transport`。G 使用 `gemini.pool` 其余宿主参数、`gemini.shm`、`gemini.waf_sanitizer`、`compatibility.craggemini_preserve_thought_signatures`。`ABV_TEXT_DATA_URL_MODE` 仅曾参与面板展示，实际以 `gemini.waf_sanitizer.text_data_url_mode` 为准。套餐表和单账号覆盖沿用原接口。

PUT 请省略旧 `pool` 中已移动键、`failover` 中已移动键、`sticky`、`redaction`、`credential_health`、`websocket`、`codex.pool`、`codex.websocket`、`codex.skip_session_gate`、`codex.gate_derived_sessions`、`codex.quota.account_max_concurrency`、`gemini.sticky`、`gemini.failover`、`gemini.pool.{strategy,max_queue,queue_timeout_ms,first_byte_timeout_ms,idle_timeout_ms}` 及已移动的 Google 侧请求和策略字段。`oauth_401_cooldown_ms` 和 `quota_cooldown_ms` 退役。
