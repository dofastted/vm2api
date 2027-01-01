# API 用法

协议口默认本机 `:8787`（生产可用 nginx 反代）。本文只写 **现在代码里的客户端契约**（对外 `/v1` 接口由 Rust 网关 `kin-gateway` 提供，实现目录见 [技术路线](技术路线.md#5-和实现目录的对应)）。面板口见 [PANEL_API.md](PANEL_API.md)。出站行为见 [PROTOCOL.md](PROTOCOL.md)。

```mermaid
flowchart LR
  C[客户端] -->|Bearer / x-api-key| N[kin-gateway /v1]
  N -->|cli-hop| K[Rust kernel / Claude Code]
  K -->|SOCKS5 或本地出口| A[Console API]
  A -->|SSE| K
  K -->|SSE / JSON| N
  N -->|原协议| C
```

## 鉴权

| 密钥 | 来源 | 能调 |
|------|------|------|
| Master `VM2API_API_KEY` | 环境变量 | `/v1/*` + `/api/panel/*` + `/admin/*` |
| `sk-vm-…` | 控制台签发 | **只** `/v1/*` |
| 面板会话 | 面板登录 | **只** `/api/panel/*` |

请求头任选其一：

```http
Authorization: Bearer sk-vm-…
x-api-key: sk-vm-…
```

没有密钥 → `401 missing_api_key`。协议密钥调面板 → `403 forbidden`。

## 端点

| 方法 | 路径 | 入站 | 出站给客户端 |
|------|------|------|--------------|
| `POST` | `/v1/messages` 或 `/messages` | Anthropic Messages | Anthropic Messages / SSE |
| `POST` | `/v1/messages/count_tokens` 或 `/messages/count_tokens` | Anthropic count_tokens | 仅本地 CJK 感知与结构化开销估算 `{ input_tokens }`，不请求上游、不选号、不绑定 sticky、不耗 RPM 与计费。**默认开**（显式 `false` 关），见下 |
| `GET` | `/v1/usage` | — | 当前账户 5H/7D，Claude 与 GPT 均可（`unit=percent_used`） |
| `GET` | `/v1/me/quota` | — | 本 Key 的额度、窗口、RPM、并发，以及现在会不会被拦（只限托管 Key） |
| `GET` | `/api/usage/token` | — | 本 Key 的美元总额度和余额，兼容 New API 格式 |
| `GET` | `/v1/me/usage` | — | 本 Key 今天 / 近 7 天 / 近 30 天用量（按模型）和最近请求（只限托管 Key） |
| `POST` | `/v1/chat/completions` 或 `/chat/completions` | OpenAI Chat | OpenAI Chat / SSE |
| `POST` | `/v1/completions` 或 `/completions` | OpenAI Completions | OpenAI Completions |
| `POST` | `/v1/responses` 或 `/responses` | OpenAI Responses | OpenAI Responses |
| `GET` + Upgrade | `/v1/responses` 或 `/responses` | Responses WebSocket | JSON `response.*` 帧，不包 SSE |
| `GET` | `/v1/models`（或 `/models`） | — | 本地模型策略目录（含 Anthropic/Google 对齐的能力字段）；启用且上游声明 `priority` 的 GPT 可公开 `<model>-fast` 别名 |
| `GET` | `/v1beta/models` · `/v1beta/models/:model` | — | Google Gemini 格式模型目录与单模型条目（需 Gemini 或 `all` 密钥） |
| `POST` | `/v1/images/generations` 或 `/images/generations` | OpenAI Images JSON | Codex Images JSON |
| `POST` | `/v1/images/edits` 或 `/images/edits` | OpenAI Images JSON / multipart | Codex Images JSON |
| `POST` | `/v1/audio/transcriptions` 或 `/audio/transcriptions` | OpenAI 转录 multipart | OpenAI 转录 `json` / `text` / `verbose_json` / `srt` / `vtt`（仅 Rust 网关，见下） |
| `POST` | `/v1/openai/backend-api/files`、`…/files/:file_id/uploaded`、`…/ps/mcp` | JSON / JSON-RPC | Codex 视频直传与理解（仅 Rust 网关，见下） |
| `POST` | `/v1/files` 或 `/files` | `multipart/form-data` · JSON · 原始二进制 | Codex 三段式上传结果（`file_id`/`id`、`uri`、`download_url` 等，仅 Rust 网关，见下） |
| `POST` | `/v1/realtime/calls` 或 `/realtime/calls` | SDP offer（JSON / `application/sdp` / multipart） | SDP answer + `Location` / `x-kin-realtime-call-id`（仅 Rust 网关，见下） |
| `GET` + Upgrade | `/v1/realtime?call_id=…` · `/v1/realtime/calls/:call_id` | Realtime Sideband WebSocket | 双向透传 Text / Binary / Ping / Pong / Close（普通 GET 返回 426，仅 Rust 网关） |
| `POST` | `/v1/realtime/calls/:call_id/hangup` 或 `/realtime/calls/:call_id/hangup` | 可选 JSON / 空体 | 透传挂断并立即清理 `call_id` 归属登记（仅 Rust 网关） |
| `GET` | `/health` · `/` · `/v1/meta` | 无鉴权 | 能力 / 限制 / 计数 |

上游 hop **永远** `stream: true`。客户端 `stream: true` 收 SSE；`stream: false` 或 `x-kin-delivery: verified` 由网关聚合成 JSON。
OpenAI 模型页的 Fast 开关只对已同步、已启用且目录明确声明 `service_tiers[].id = "priority"` 的模型生效。客户端使用 `<model>-fast` 时，网关在调度前还原基模型并发送 `service_tier: "priority"`；普通模型 ID 和普通档位不改写。OpenAI 分组池（`provider_scope = "openai"`）另支持配置池级推理速度策略 `service_tier_policy`（`follow_client` 默认跟随客户端、`force_fast` 强制 Fast 写入 `service_tier: "priority"`、`force_standard` 强制 Standard 还原基模型并剥离 Fast 档位），统一作用于 HTTP 流式、非流式及 WebSocket 每次 `response.create`，跨池溢出/重试按最终命中的池重新求值；模型或端点不支持 Fast 时自动回退到标准档并记入请求日志，计费遵循实际档位且不改动既有单价规则。图像目录包含启用的 `gpt-image-2`（及 `gpt-image-2-2026-04-21` 快照）、`gpt-image-2.5-flare`、`gpt-image-2.5-sunburst`、`gpt-image-2.6-flare` 和 `gpt-image-2.6-sunburst`；Images 请求直连 Codex Images 槽位，Free 套餐槽位不参与。

普通密钥调用 `/v1/images/generations`（JSON）或 `/v1/images/edits`（JSON 或 multipart）时，网关按名称最后一段识别生图模型、别名、快照和精确配置了图片费率的自定义模型。`openai/gpt-image-2` 和 `openai/gpt-image-studio`（已配置图片费率）保留原名发给 Codex，分别按 `gpt-image-2` 和 `gpt-image-studio` 计价。`google/gemini-3.1-flash-image` 和 `google/nano-banana-2` 都发送并按 `gemini-3.1-flash-image` 计价。

Images 接口按计价目录识别后缀。`gpt-image-2-fast`、`gpt-image-2-preview`、`gpt-image-2[1m]` 均明确发送 `gpt-image-2`，遵守它的开关并按它计价。去掉前后缀仍是对话模型名或未知名称时，网关在对应平台选用默认生图模型。默认模型关闭时按目录顺序选下一个启用项，该平台全部关闭时返回 `400 model_disabled`。

- **GPT** 默认用 `gpt-image-2.6-flare`。此前省略 `model` 或传空白时，网关原样转发，未检查 `image_tools`。现在这两种请求也按 `image_tools` 选择并明确发送启用的模型。点名已关闭的 GPT 生图模型仍返回 `400 model_disabled`。
- **流式保活** 请求设置 `stream: true`、`model` 非空且实际走 Codex 时，网关按配置在等待期间发送 SSE 注释保活。绑定号池、限定资源范围或携带 `x-vm2api-pool` 请求头不影响这条规则。省略或空白 `model` 时不发保活。
- **Gemini** 默认用 `gemini-nano-banana-3`。直接生图时，点名已注册的生图模型或其别名、省略 `model` 或传空白，均不受面板模型开关影响。只有替换非空的非生图名时才跳过已关闭的模型。普通密钥同时指定 `stream: true` 和 `Accept: text/event-stream` 时，网关收到完整图片后逐张发送 SSE 完成事件，不提供生成中的预览。只传 `stream: true` 仍返回 JSON。生图专用密钥使用 Gemini 时请用非流式请求。
- Gemini 明确返回当前模型额度耗尽和恢复时间后，网关只暂停该账号的这个模型。出图前可按密钥权限、换号上限和请求时限换到其他可用账号。账号并发已满时沿用号池排队设置。Images 和 Gemini 原生请求均可用 `x-no-queue: 1` 跳过号池排队。
- 只有密钥可用的该模型账号全部处于额度冷却时，HTTP 429 才提示最早恢复时间（UTC），`Retry-After` 表示还需等待的秒数。换号时如果其他账号只是繁忙，或因排队超时、换号次数或时间限制无法确认全池耗尽，网关返回 HTTP 429 繁忙提示和 `Retry-After: 1`。这两类失败均不扣费。面板账号的模型状态提示按浏览器本地时间显示预计恢复时间。
- 密钥的可用模型、号池和平台限制仍然生效。未绑定号池的 API-only 密钥不能调用 OAuth 生图。绑定号池后，替换模型与直接点名该生图模型受相同的授权限制，原请求名也须符合密钥的可用模型规则。

使用记录的 `requested_model` 保留传入的名称，`upstream_model` 记录实际发出的模型，`pricing_model` 和 `actual_cost` 记录计价依据与实扣金额。出图后缺少足以核价的用量时仍计一次请求，标记 `unpriced` 和 `image_usage_incomplete`，金额留空。生图专用密钥仍按其独立的授权和计价方式处理。

`/v1/models` 列出的图像模型也可直接用在 `/v1/chat/completions` 与 `/v1/responses`：网关取最后一条 user 消息的文本作 prompt，经内置 Images 通道调用（该消息带 `image_url` / `input_image` 时走 `/images/edits`，否则 `/images/generations`）；顶层 `size`、`quality`、`background`、`output_format`、`output_compression`、`moderation`、`n`、`input_fidelity` 原样带上。Chat 返回 Markdown 图片（`![image 1](data:image/png;base64,…)`），Responses 返回 `image_generation_call` 输出项；`stream: true` 时等待期间发 SSE 注释保活。日志按 Images 行（`openai.images`）计费。

使用生图专用密钥时，若 Codex 共享内核明确要求重新授权，网关会向调度器报告凭据失效。只有内核确认操作未发往上游且换号策略允许时，网关才会在原授权池内换一个可用槽位，最多一次，沿用原模型和同一笔计费预占。已发送或发送状态不明时不会换号重放。未恢复的 401 在响应提交前仍返回 `503 pool_unavailable`。

别名路径（无 `/v1` 前缀）与上表相同处理函数。

### 音频转录 `/v1/audio/transcriptions`

`multipart/form-data` 字段：`file`（必填，单个文件）、`model`（必填）、`language`（ISO-639-1，可选）、`prompt`（可选，作为拼写/上下文提示）、`response_format`（`json` 默认 · `text` · `verbose_json` · `srt` · `vtt`）、`temperature`（0–1）。不支持 `stream: true`。

- **鉴权与计费**：先鉴权再读上传体，未带 Key 直接 401。转录经统一数据面以 Gemini `generateContent` 执行，与普通 Gemini 请求同样经过 Key Scope、RPM/额度、并发、选号、切号与计费；用量日志的路径记为 `/v1/audio/transcriptions`。Key 的 `allowed_models` 按**实际执行的 Gemini 模型**校验。
- **模型路由**：`whisper-1`、`gpt-4o-transcribe`、`gpt-4o-mini-transcribe` 映射到 `gemini-3-flash`；也可直接传支持音频的 `gemini-*` 模型。图像、嵌入、TTS、Live 类模型与非 Gemini 模型返回 400 `model_not_supported`。
- **文件校验**：以容器魔数判定类型（WAV、MP3/MPEG 帧、AAC ADTS、M4A/MP4 `ftyp`、Ogg/Opus、FLAC、WebM/Matroska、AIFF），扩展名与 `Content-Type` 只做白名单检查；改了扩展名的非音频内容返回 400 `invalid_audio_file`，不产生上游请求。文件上限 25 MiB，且不超过当前入站体积上限换算成 base64 后可容纳的大小（默认 32 MiB 入站上限下约 24 MiB），超限返回 413 `file_too_large`。
- **结果过滤**：丢弃 `thought` 分片；无正文返回 502 `transcription_empty`；不足 320 字符且含“请提供音频”类话术的回复视为模型未读到音频，返回 502 `transcription_refused`。
- **时间轴**：Gemini 不返回分段时间。`verbose_json` / `srt` / `vtt` 只给一个从 0 开始的分段；WAV、FLAC 由文件头算出精确时长作为结束时间，其他容器 `duration` / `end` 为 `null`，字幕结束时间写 `99:59:59`。
- **不可用时**：Gemini 与 API 数据面平台都关闭时返回 503 `transcription_backend_disabled`。
- **通道限制**：当前 CRAGGemini 只接受图片 `inlineData`，选到 CRAGGemini 槽位的转录会收到上游 400；Google AI Plan 与 Gemini API Key 直连通道可正常处理音频。

### Codex 文件上传 `/v1/files`

仅 Rust 网关提供（需启用 Codex 数据面平台，且 `kin-codex-kernel` 以共享模式运行并在 `/internal/v1/describe` 声明 `files_upload` 能力；独占内核和远端槽位无法证明文件属于哪个登录，不接受上传。没有可用槽位时返回 `501 codex_kernel_capability_unsupported`，内核不可达返回 `503 codex_kernel_unavailable`）。

- **鉴权与载荷**：先校验 API Key、分组权限（`openai`/`all`）、额度/RPM 与并发，再读取请求体。支持 `multipart/form-data`（`file` 必填，可选 `purpose`/`use_case`）、`application/json`（`file_name` + `content_base64`；自动剥离入站伪造的 `account`/`env_generation`/`binding_generation`）及原始二进制（需携带 `x-kin-file-name`，可选 `x-kin-use-case`）。
- **租户隔离与同账号钉选**：上传成功后登记 `file_id -> (api_key_id, node_key/account_ref)`。后续 `/v1/responses`、`/v1/chat/completions` 或 Responses WebSocket 携带 `input_audio`/`input_image`/`input_file`/`file` 的 `file_id`（含 `sediment://` 前缀）命中登记表时：
  - 若发起方 `api_key_id` 与上传方不一致，调度前直接返回 `403 file_access_denied`（零上游请求）；
  - 若为同一 Key，调度自动将候选范围收窄回原上传 Codex 账号（不绕过池、租户或模型策略），保证 OpenAI `file_id` 回到上传时的同一账号；同一请求混用分属不同账号的已登记 `file_id` 返回 `400 conflicting_file_accounts`；
  - 登记同时记录上游账号与内核的 `binding_generation`。槽位换绑其他登录（包括同一工作区的另一个用户）后，再引用旧文件返回 `404 file_unavailable`，不会发给新账号；同一账号刷新登录不受影响；
  - 未登记的 `file_id`（在别处上传、登记已过期，或未配置 Redis 时网关重启过）不会发给 Codex 账号，返回 `404 file_unavailable`，需要重新上传。多个 Key 可能共用同一上游账号，放行就可能读到别人的文件。请求最终由 API 直连通道处理时不受此限制，`file_id` 原样转发；
  - 以上检查针对实际发往 Codex 的内容，`/v1/messages`、`/v1/images/edits` 等入口引用的文件同样适用。

- **归属登记的存放与生命周期**：配置了状态 Redis（`REDIS_STATE_URL`，未单独配置时用 `REDIS_URL`）时，登记写入 Redis，网关重启和多实例共享；未配置 Redis 时退回进程内有界表。有效期 24 小时，上传者每次命中都重新计时，到期自动删除，不写 PostgreSQL。Redis 已配置但不可用时返回 `503 file_registry_unavailable`，不猜测归属。登记过期后不再固定账号，需要重新上传。

### Codex 视频直传与理解 `/v1/openai/backend-api/*`

仅 Rust 网关提供（需启用 Codex 数据面平台，且 `kin-codex-kernel` 以共享模式运行并声明 `video_files_v1` / `video_mcp_v1`，即 0.5.23 及以上；缺失返回 `501 codex_kernel_capability_unsupported`）。视频由客户端直接传到上游签名地址，不经过网关，网关也不保存视频或签名地址。

#### 在 Codex 启用本地视频 MCP

安装、使用、版本要求和常见问题见 [Codex 本地视频 MCP](codex-video-mcp.md)。

原片由本机直传 OpenAI 签名存储。网关经手创建与确认信息、官方工具结果以及模型请求中的抽帧和音频。撤销 Key 或移除 MCP 后，上游副本仍按官方策略留存，当前接口未提供删除操作。

#### 网关请求

| 步骤 | 请求 | 说明 |
|------|------|------|
| 1 | `POST /v1/openai/backend-api/files` | 正文 `{"file_name","file_size","use_case":"codex"}`，可选 `codex_model`、`codex_thread_id`；返回 `file_id`、`upload_url` 和可选 `upload_headers` |
| 2 | `PUT <upload_url>` | 客户端用独立连接直传。缺省上传头为视频 MIME、`x-ms-blob-type: BlockBlob`、`x-ms-version: 2020-04-08`，禁转发网关凭证和跟随重定向 |
| 3 | `POST /v1/openai/backend-api/files/:file_id/uploaded` | 返回 `status`（`retry` 时稍后再确认）和 `download_url` |
| 4 | `POST /v1/openai/backend-api/ps/mcp` | JSON-RPC：`initialize`、`tools/list`、`tools/call`，另在本地应答 `ping` 与 `notifications/initialized` |

- **工具**：仅开放 `video_understanding.get_metadata`（`path.file_id` + `path.download_url`）与 `video_understanding.video_view`（`source_ref: "sediment://<file_id>"`）。请求正文上限 128 KiB，工具结果上限取决于内核：0.5.25 起为 64 MiB，0.5.23 / 0.5.24 为 8 MiB；超限返回 502，不返回截断内容。
- **归属**：创建时登记 API Key、槽位、上游账号和内核的 `binding_generation`，确认成功后再记下 `download_url` 的 SHA-256。确认和调用只允许原 Key，并固定回原账号；文件不存在、已过期、属于其他 Key、槽位已换绑其他账号、尚未确认或 `download_url` 不符时，一律返回 `404 video_file_unavailable`，不发往上游。存放与有效期同上。
- **账号权限**：不少账号没有视频权限。创建阶段会换账号重试；除上游 401 按账号登录失效处理外，视频失败对账号健康没有影响：不冷却账号，也不清除已有的失败记录。上游拒绝返回 `video_request_failed`，保留状态码（上游 401 转为 502，避免误认为是调用方的 Key 失效），不透出上游正文。
- 用量日志与计费见 [Codex 媒体用量与计费](#codex-媒体用量与计费)。

### Codex Sound 声音生成 `/v1/openai/backend-api/ps/mcp`

与视频共用上面的地址和请求步骤，默认关闭，由 `codex.media.sound` 控制。需要内核声明 `sound_mcp_v1`，即 0.5.26 及以上；缺失时 Sound 请求返回 `501 codex_kernel_capability_unsupported`，视频不受影响。调用示例见 [Codex Sound 声音生成](codex-sound-mcp.md)。

| 工具 | 网关检查的参数 |
|------|------|
| `sound.generate_audio` | 可选 `retry_task_id`；不接受 `source_state`、`voice_id` |
| `sound.extend_audio` | `source_state`（`file_id` + `download_url`）与 `voice_id` 必须且只能给一个；可选 `retry_task_id` |
| `sound.get_audio_result` | `task_id` |
| `sound.list_voices` | 只接受 `{"source":"voicecaster"}` |
| `sound.get_voice` | `voice_id` |

- **开关**：关闭时 `tools/list` 不含 Sound 工具，直接调用或创建续写文件返回 `403 codex_sound_disabled`。已创建的上传仍可确认。视频和 Sound 都打开时，网关分别向内核查询再合并成一份列表；其中一类查询失败就只返回另一类。
- **续写文件**：创建时加 `"codex_connector_id":"connector_openai_audiogen"` 和 `"codex_action_name":"extend_audio"`，文件名以 `.dat` 结尾；上传和确认与视频相同。视频文件不能当续写文件用，反过来也不行。
- **公开音色**：使用 `voice_id` 前，内核在同一账号的同一会话里核对公开目录，不在目录里的返回 `400 sound_request_failed`，因此用不到账号的私人音色。
- **账号**：只选付费账号，免费和套餐未知的都排除。密钥可用范围内没有付费账号时返回 `503 sound_account_unavailable`。
- **归属**：任务和文件都绑定 API Key、槽位、上游账号和 `binding_generation`，存放与有效期同 `/v1/files`。不存在、已过期、属于其他 Key 或槽位已换绑时，任务返回 `404 sound_task_unavailable`，文件返回 `404 sound_file_unavailable`，不发往上游。
- **不重发**：生成和续写只发送一次。超时、429、5xx 或连接中断都直接返回错误，不换账号，也不重试，因为上游可能已经开始生成。
- **任务 ID**：网关从回包的结构化 `task_id`，或资源链接旁唯一的 `Task ID:` 文本登记任务；`isError` 为 `true` 时不登记。

### Codex Realtime 语音 `/v1/realtime/*`

仅 Rust 网关提供（需启用 Codex 数据面平台，且 `kin-codex-kernel` 声明 `realtime_calls` 能力；缺失返回 `501 codex_kernel_capability_unsupported`）。

- **建链 `POST /v1/realtime/calls`（别名 `/realtime/calls`）**：先鉴权/配额/并发再读体，透传 `application/json`、`application/sdp`、`text/plain`（SDP 文本）或 `multipart/form-data` 及查询参数（如 `?intent=quicksilver&architecture=avas`）至内核；成功后从 `x-kin-realtime-call-id` / `Location` 解析 `call_id`，以 1 小时有界 TTL 登记 `call_id -> (api_key_id, node_id/account_ref, env_generation, binding_generation)`。
- **Sideband `GET /v1/realtime?call_id=…` 与 `GET /v1/realtime/calls/:call_id`（WebSocket Upgrade）**：普通 HTTP GET 返回 `426 websocket_upgrade_required`。升级前先鉴权并强制比对 `call_id` 归属（未知返回 `404 realtime_call_not_found`，跨 Key 返回 `403 realtime_call_forbidden`），再按登记的账号与 `binding_generation` 精准路由至原内核实例，经 UDS HTTP/1.1 WebSocket 双向透传所有帧；上游 404/410 立即清理登记，断连释放并发与连接句柄。支持 `?style=realtime_query|realtime_calls|live`。
- **挂断 `POST /v1/realtime/calls/:call_id/hangup`（别名 `/realtime/calls/:call_id/hangup`）**：先鉴权并强制比对 `call_id` 归属（跨 Key 返回 `403 realtime_call_forbidden`），精准路由至原内核账号；上游 2xx/404/410 立即清理登记。
- **额度用完后**：建链用掉密钥最后的额度后，这通电话仍可由原 Key 连接 sideband 和挂断。这里的额度包括请求数、总金额，以及 5 小时、1 天、7 天的周期金额限额。新建通话照常返回 429。密钥停用、过期和 RPM 限制不受此影响。

### Codex 媒体用量与计费

适用于上面几节的 `/v1/files`、视频、Sound 和 Realtime 接口。每次操作在用量日志里记一行，渠道分别为 `codex-files`、`codex-video`、`codex-sound`、`codex-live`，模型列显示工具名（通话显示实际的 Live 模型）。日志和调试记录不保存正文，因此不会留下签名地址。

| 操作 | 费用 | 请求数额度 |
|------|------|------------|
| `video_understanding.video_view` 成功 | `codex.media_prices.video_view` | 计 1 次 |
| Realtime 建链成功 | `codex.media_prices.live_call` | 计 1 次 |
| `sound.generate_audio` 成功 | `codex.media_prices.sound_generate` | 计 1 次 |
| `sound.extend_audio` 成功 | `codex.media_prices.sound_extend` | 计 1 次 |
| 创建和确认上传、`/v1/files`、`get_metadata`、`get_audio_result`、`list_voices`、`get_voice`、`initialize`、`tools/list`、sideband、挂断 | 0 | 不计 |
| 本地应答的 `ping`、`notifications/initialized` | 不记日志 | 不计 |

- **单价**：在面板「设置 → OpenAI → 接入 → 媒体」填写，单位美元/次，默认都是 0，不能为负。实际扣费为单价 × 密钥倍率。单价为 0 时不扣钱，仍计 1 次请求数。
- **Sound 任务只收一次**：上游受理并把结果交给客户端时收费，之后任务失败不退。只有返回的任务就是请求里 `retry_task_id` 指定的那个、且这把 Key 已付过费时，才记 0 元、不计请求数；没带 `retry_task_id` 或返回别的任务都正常收费。`retry_task_id` 只用于 `unconfirmed` 回执（10 分钟内、参数不变、只重试一次），超时或状态不明时先用 `get_audio_result` 查询。
- **额度用完后**：仍可用 `get_audio_result` 取回这把 Key 已生成的音频，其他调用照常返回 429。他人的或不存在的任务仍返回 404，密钥停用、过期和 RPM 限制不受此影响。
- **失败**：记 0 元和 `error_code`，不计请求数。JSON-RPC 返回 `error` 或 `result.isError` 为 `true` 也算失败：客户端仍收到上游的 HTTP 200，日志里记 502 与 `mcp_error` / `mcp_tool_error`。
- **客户端提前断开**：结果交回之前断开的，记 499 `client_cancelled`、0 元，不计请求数。已发出的 `video_view`、Sound 生成和续写、建链会在后台执行完，期间仍占用并发。
- 在确定要执行哪项操作之前就被拒绝的请求（密钥无效、额度已用完、RPM 不足、开关已关、正文不合法）不记用量日志。通过这些检查后，收费操作在预留请求数时才发现额度已被占满的，返回 `429 api_key_quota_exhausted`，并记一行 0 元日志。
- **SLA 统计**：`mcp_tool_error` 是工具拒绝了请求，仍显示为失败，但不拉低 SLA。`mcp_error` 会拉低 SLA：内核把上游的所有 JSON-RPC 错误合并成同一个错误码，其中可能有真正的服务故障。
- 重新计算价格时跳过这些记录。

### Anthropic 工具续接

`/v1/messages` 返回的 `tool_use` 是下一轮工具历史的依据。同一认证主体、入站会话和模型下，网关在完整响应后短期保留公开的工具块（含 `id`、`name`、解析后的 `input`、`caller` 和扩展字段）。客户端应优先原样回传。命中记录时，网关用原块还原历史，不改工具结果正文或 `is_error`。当调用 ID 和工具名均匹配 Bash 调用时，保留客户端回传的字符串 `input.command`，使父会话与新 fork 转发相同的历史命令。

即使调用 ID 未变，紧接的 user 消息也必须用 `tool_result.tool_use_id` 唯一回答整组调用。缺少、重复或引用其他调用的结果时，该组历史保持原样；并行结果可以按不同顺序返回。

若客户端同步重编了 `tool_use.id` 和 `tool_result.tool_use_id`，只有历史前缀、调用顺序、工具名和参数能唯一对应时，网关才一起还原这两处 ID。截断流、歧义或无记录时不猜测。记录只在当前网关进程内有界保留；进程重启、记录被淘汰或未提供可识别的会话时，仍以客户端历史为准。

历史匹配忽略消息内容块外层的 `cache_control`，因此客户端可以移动缓存断点。还原工具块时保留本轮指定的断点；`tool_use.input` 内的同名字段仍是业务参数，参与匹配。

## Responses WebSocket

用相同 Bearer API key 对 `GET /v1/responses` 发起标准 WebSocket Upgrade，然后发送文本帧：

```json
{"type":"response.create","model":"gpt-5.4","input":[{"role":"user","content":"hi"}]}
```

`stream` 可省略，显式指定时必须为 `true`。每轮走既有鉴权、密钥范围、限流、调度、用量与日志链路；响应为独立 JSON `response.*` 事件，不带 `event:` / `data:` 或 `[DONE]`。同连接串行执行，接收队列最多 32 条，累计排队字节还受现有请求体上限约束；超过帧/字节上限关闭 1009，队列条数超限关闭 1008，二进制帧关闭 1003。客户端断开会取消当前 hop。普通 GET 未带 Upgrade 返回 426。

同连接已完成响应的 `previous_response_id` 会展开为原输入与完整输出（含 reasoning / tool items）再执行，不依赖上游保留旧 WS。回放缓存最多 32 条 / 8 MiB。未知、已淘汰或另一连接的 ID 返回 `400 previous_response_not_found`，要求携带完整上下文重发；不会假装原生跨连接续接。当前只接受 `response.create`，未实现的控制事件返回明确协议错误，不伪装已转发或成功。

`websocket.enabled` 和 `codex.websocket.enabled` 必须同时为 true；任一关闭，新握手返回 `403 websocket_disabled`，已有连接的后续 create 也会复核。HTTP/SSE 不关闭，上游强制 HTTP。仅把 `codex.upstream_transport` 设为 `http` 时，入站 WS 仍可用，但每轮走 HTTP/SSE 上游；依赖 WS 的 `generate:false` 预热返回 `400 unsupported_prewarm`，零上游执行。配置入口见 [OpenAI 传输与隐私](PANEL_API.md#openai-传输与隐私)。

握手后的失败形态为 `{"type":"error","status":400,"error":{"type":"invalid_request_error","code":"…","message":"…"}}`，保留已确认的真实错误；没有终态时报告 `incomplete_response`，不合成 `response.completed`。

## 公共请求头

| 头 | 作用 |
|----|------|
| `content-type: application/json` | 必填 |
| `x-session-id` / `x-conversation-id` / `x-claude-code-session-id` | sticky 键（见 `routing.sticky`） |
| 交付模式 `verified` | 缓冲到 `message_stop` 再回放 |
| 缓存 TTL `1h` | 网关新增点的缺省值；`x-kin-cache-ttl: 5m` 参与首次会话选择，不覆盖 native 透传 caller / 模板显式 TTL |
| 调试开关 | 单请求日志模式 |
| 钉槽（仅 master） | 虚拟机测试 loopback |
| `X-Request-ID` | 原样回写响应头 |

体大小上限由设置 → 系统 → 请求体上限决定（`failover.max_request_mib`，未设置时入口与槽内 kernel 均为 32 MiB；Claude、GPT 与 Gemini 共用该值，指定走 Google 官方接口（`/v1/google-ai-plan/*`）的请求除外）。网关进程天花板是 `KIN_MAX_BODY`（默认 128MB），面板值不能超过它。超限在选号之前返回 `413 body_too_large`；Codex 转发还会按包含 headers/session/request_id 的实际序列化 envelope 检查槽内限额；封装后超限或内核返回的纯文本 413 均报告 `413 body_too_large`。改完保存后，各槽 kernel 在没有请求时重启一次才生效。

统一 HTTP 推理入口（含 `/v1/responses`、`/v1/chat/completions`、`/v1/messages`）单独计算上传时间。已验证的请求连续一个空闲时限（通常为 55 秒）没有收到新数据就会超时。上传总时间上限为 `min(空闲时限 + 已收字节数 ÷ 16 KiB/s, 600 秒)`。按解压前的实际字节数计算，分块上传也适用。未验证的请求仍受原截止时间限制。上传结束后，鉴权已用的时间仍计入派发预算，生图桥接仍沿用生图总时限。

上传超时返回 `504 gateway_timeout`。开启请求日志时，已验证的上传失败可在 `GET /v1/me/usage` 的 `recent.items` 查询，用响应头 `x-kin-ingress-id` 对应 `request_id`。这类失败不派发上游、不计费。运维可在 `usage_logs.error_details` 查看 `stage`、`bytes_read`、`content_length` 和 `elapsed_ms`。

## Messages

```bash
curl -sS http://127.0.0.1:8787/v1/messages \
  -H "Authorization: Bearer $KEY" \
  -H "content-type: application/json" \
  -H "x-session-id: conv-1" \
  -d '{
    "model": "claude-sonnet-5",
    "max_tokens": 128000,
    "messages": [{"role": "user", "content": "hello"}]
  }'
```

必填：`model`、非空 `messages[]`（每条有 `role`，以及 `content` 或 `tool_calls`）。`max_tokens` 可省；没写则用该模型目录的 `max_tokens_default`。写了且低于面板 `min_max_tokens` 时默认抬到该值，模式「不改」则不抬。

流式：`"stream": true`，响应 `text/event-stream`，事件与 Anthropic 相同（`message_start` … `message_stop`）。

非官方入站会被改写成配置选定的 persona system 再发给上游；**回包不带改写后的 system**。`persona_preset=official` 保留 billing、identity、调用方 agent prompt（若有）和调用方 system；`persona_preset=official_full` 才固定追加完整 Claude Code agent prompt。非官方 `usage` 按「没有 persona system、没有注入 tools」估算。官方 Claude Code 四闸全过则体不改、usage 不藏。

运维可在「API 渠道」为 Anthropic API 地址选择 `body_policy=caller`，恢复 `persona`（默认）即可关闭。请求头和请求体都不能开启它。该设置只适用于直连 API 地址。Claude VM、CRAG 和跨协议转换仍使用各自的协议处理流程。

同协议 Messages 请求在完成鉴权、风控、调度和清洗后，只有首次尝试、池提示词透传且不需要策略改写时，才复用原始 JSON 字节，包括未知字段、转义、空白和调用方已有的计费标记。模型映射、预算下限、缓存纠正、工具修复、脱敏、换号、签名清理等优先，发生冲突时按构建器结果发送，可能丢失未建模字段。保留同账号合法签名还需要 `compatibility.preserve_thinking_signatures=true`，签名替换策略也必须允许原值。不能从缺失的签名或密文推导原值。

该地址仅接收白名单中的客户端头，包括 User-Agent、x-app、部分 Stainless SDK 头、Claude Code 会话、代理标识和请求类别。Beta 仍按端点协商。凭据由网关配置，Cookie、客户端 IP、Host 和逐跳头不从客户端复制。中继已删除的头不会根据 `OfficialProxied`、提示词或调度会话补写。原有 `claude_code_only` 和可信中继校验照常执行。客户端特征分类不能证明中继身份。

原生 SSE 路径保留公开注释、id、retry、空帧、ping 和行尾。Realtime 在首次业务事件前暂存，Verified 在完成校验后交付。内部控制事件仍被消费，错误映射、断流处理、帧大小限制和用量统计仍生效。该路径关闭选定端点后的合成心跳。队列心跳可能在调度完成前发出，隔离验收可设置 `routing.failover.stream_keepalive_ms=0`，这会影响该实例其他流，恢复原值即可回退。长静默仍受网关截止时间、上游空闲超时和外部代理超时约束。比对解压后的实体字节，HTTP 分块边界不参与比对。`count_tokens` 仍由网关本地估算。

同协议直连 `caller` 收到 `Content-Encoding: gzip` 时增量解压，移除压缩编码和压缩长度，校验失败或压缩数据截断按上游读错误处理。

检查原生 SSE 时识别 UTF-8 BOM，保留公开帧的原始字节。重复 `event` 覆盖内部事件名、JSON 顶层重复 `type` 或分隔符含无法区分字段边界的单独 CR 时，网关按协议错误停止转发该帧，避免原文包含被覆盖的控制信息。普通 LF、CRLF 和内容块自身的嵌套 `type` 仍受支持。

上游传输异常中断时，已提交、无内容改写且未启用内部交接的 Realtime 直连 `caller` 流，在结束或错误事件之前可原样送出一种残片。它必须是单独一行 `data:`，JSON 仅写到首个 `"type"` 字符串内部，已包含完整的 `message_` 或 `content_block_` 事件族名且仍匹配公开生命周期事件的前缀。带其他字段、转义、内部标记、错误或无法判定的残片均丢弃。不补换行或结束事件，仍按断流和已观察到的用量结算。

Realtime 已提交后，若无需身份、工具、人设等改写且未启用内部交接，无法解析的无名 data 和未知公开事件（如 `broken`、`tail`）保留原始字节，包括 CRLF 和 EOF 残片。网关继续读取后续用量和结束事件，每条流至多记录一次解析告警，不记录正文。损坏帧中任一事件名属于内部控制、消息生命周期、ping 或错误事件，或数据含类型、错误标记或 Unicode 转义时，仍按协议错误处理。缺少终止事件时，容错转发过的残片不能作为完成凭据。首帧和 Verified 校验不放宽。

注意本页的「API 渠道测试」不走上述人设链路，它自建一个最简 Messages 请求。所以**面板测试通过不能推断托管 Key 正式入口的请求形状**；要比对两者，先确认该地址的 `body_policy`。

支持的 Messages 字段原样进入清洗层：`system`、`tools`、`tool_choice`、`thinking`、`output_config`、`metadata`、`stop_sequences`、图片块、`cache_control`。非法 `role` 会洗掉。OpenAI 形态 tools 出现在本口时先转成 Anthropic tools，但仍判非官方。

native cli-hop 开启官方家族透传时，合法的调用方 `cache_control` 位置、显式 TTL 与缺失 TTL 保留。若入站存在超过四个 breakpoint、thinking 上打点、嵌套 `tool_result.content` 断点、非法 TTL，或 `5m`（含缺失 TTL）之后出现 `1h`，前置层会自动纠错（剥离非法点、收敛至 4 个以内并保持 `1h → 5m` 单调顺序）而不是直接拒单；若 CRAG 内核在调度前仍返回 `CRAG_CACHE_CONTROL`，网关会剥离调用方缓存点并同账号单次重试，由内核按会话 TTL 重打干净断点。非透传仍按协议重写规则补齐并生成自产点。

### Claude VM / CRAG 的 `service_tier` 能力边界

Claude VM（`cli-node`）与当前 CRAG 内核默认无法保证 Anthropic Messages 的 `service_tier: "standard_only"` 标准容量约束：

- 传入 `service_tier: "standard_only"` 时，若所选 CRAG 内核未声明 `request_service_tier` 能力（以及所有 `cli-node` 路径），网关在预检阶段直接返回 `400 unsupported_capability`（`error.param = "service_tier"`，`error.details.execution_path` 标明 `crag` 或 `claude_vm`，`retryable: false`，零上游执行），**不会静默移除或改写为 `auto`**。
- 若未来 CRAG 运行时在健康能力里声明了 `request_service_tier`，网关会原样透传 `service_tier`。
- 仅当调用方接受默认容量时，请省略 `service_tier` 或显式传 `"auto"`。

### Sonnet 5.5 兼容边界

`claude-sonnet-5-5` 不支持原生强制工具调用，请求**直接拒绝，不做自动改写**：`tool_choice` 为 `any` 或 `tool` 时返回 `400 tool_choice_incompatible`。同一规则适用于其他只支持 adaptive thinking 的模型——`claude-opus-5-5`、`claude-fable-5`、`claude-fable-5-1`、`claude-fable-5-2`，以及路由别名 `auto`。校验在模型与 persona 重写之前执行，且与 `thinking` 无关：**没有传 `thinking` 同样会被拒，移除它不能绕过**。

允许模型自行选择时显式传 `tool_choice={type:auto}` 或 `{type:none}`；必须强制指定工具时改用支持该能力的模型，例如 `claude-sonnet-5`、`claude-opus-5`、`claude-opus-4-8`、`claude-haiku-5-5`。客户端工具的 `strict` 按调用方所传原样透传，不再自动注入。

强制工具调用另有两条与模型无关的限制，同样返回 `400 tool_choice_incompatible`：与 `thinking.type` 为 `enabled` 或 `adaptive` 同时出现；在 Haiku 5.5 上 effort 高于 `high`，或带 `thinking.budget_tokens`。

出站清洗覆盖 Messages、Chat Completions、Responses。`auto` / `none` 保持；不支持的 disabled/enabled thinking 转为 adaptive，保留 display。结构化输出转换保留 `output_config.effort`，已有 `output_config.format` 优先，否则从 `response_format` / `text.format` 合并，cli-hop 与普通出站路径均补齐对象 schema 的 `additionalProperties:false`（不覆盖显式值）。


## Chat Completions

```bash
curl -sS http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $KEY" \
  -H "content-type: application/json" \
  -d '{
    "model": "claude-sonnet-5",
    "messages": [
      {"role": "system", "content": "你是一个高速收费员。"},
      {"role": "user", "content": "你好呀。"}
    ]
  }'
```

转换：

| OpenAI | 上游 Messages |
|--------|----------------|
| `messages[].role=system\|developer` | 顶层 `system`；完整 official 模板先放 billing + identity + agent_prompt，再把调用方 system 作为末块 append |
| `tools[].function` | Anthropic `tools[]` |
| `tool_choice=required` | `{type:any}` |
| `tool_choice.function` | `{type:tool,name}` |
| `reasoning_effort` / `reasoning.effort` | `thinking.enabled + budget` |
| `response_format` | `output_config` |
| 图片 `image_url` | Anthropic image 块 |

回包：

```json
{
  "id": "chatcmpl-…",
  "object": "chat.completion",
  "choices": [{
    "index": 0,
    "message": {"role": "assistant", "content": "…", "tool_calls": []},
    "finish_reason": "stop"
  }],
  "usage": {
    "prompt_tokens": 0,
    "completion_tokens": 24,
    "total_tokens": 24,
    "prompt_tokens_details": {"cached_tokens": 0}
  }
}
```

`finish_reason`：`tool_use` → `tool_calls`，`max_tokens` → `length`，`refusal` → `content_filter`。空 refusal 会填 `message.refusal`，避免空白 completion。

流式：`data: {choices:[{delta:{content}}]}`，结束 `data: [DONE]`。

## Completions / Responses

`POST /v1/completions`：`prompt`（字符串或非空数组）必填，转成单条 user Messages。

`POST /v1/responses`：`input` 或 `messages` 必填。回包 `usage.input_tokens_details` 带缓存明细。`stop_reason=refusal` 同样映射 content_filter。

Codex HTTP 入口省略 `stream` 时，只有 `Accept` 对 `text/event-stream` 的偏好高于 `application/json`（按 q 值，同值算 JSON）才返回 SSE，否则返回 JSON；显式 `stream` 优先于 Accept。内部 kernel 仍使用 SSE，网关聚合后按入口返回 Responses 或 Chat/Completions JSON。入站 WebSocket 的事件格式不变。

Codex 首事件等待使用 `KIN_UPSTREAM_TIMEOUT`（默认 600 秒），收到事件后按 `failover.stream_idle_timeout_ms` / `KIN_STREAM_IDLE_TIMEOUT` 检查空闲时间；持续传输的长流不按总时长截断。内核返回 `503 no_capacity` 且尚未输出时可在现有候选范围与尝试次数限制内换槽；请求体超限不换槽。

## 模型目录

```bash
curl -sS http://127.0.0.1:8787/v1/models -H "Authorization: Bearer $KEY"
```

读面板持久化的 `model_policy`（`openai` / `anthropic` / `google`），**不** hop 槽位 `/v1/models`。列表按密钥 `group_type` 与绑定号池过滤：`openai` 只列 GPT，`anthropic` 只列 Claude，`all` 与 master 列已启用的 Claude、GPT 与 Google Gemini，Gemini 密钥列已启用的 Gemini。`POST /admin/models/refresh` 仍回完整目录。未入库的 id → `400`，请求被拒，不上游。别名如 `claude-haiku-4-5` 可解析到带日期的目录项。出站 `model` 去掉 `[1m]` 后缀。

- **能力与思考字段对齐（`/v1/models`）**：Anthropic 与 Google 模型条目除 `id`、`object`、`type: "model"`、`display_name`、`owned_by` 外，公开 `max_input_tokens`、`max_tokens` 以及 `capabilities`（含 `supported_efforts`、`min_effort`、`thinking: { supported, types: { adaptive, enabled } }`、`effort: { supported, minimal?, low, medium, high, xhigh, max }`）。
- **Google Gemini 基础模型抽象**：对外目录将 Google Gemini 统一抽象为基础模型 ID（剥离 `-(minimal|low|medium|high|xhigh)` 分档后缀）；可思考模型默认思考等级为 `medium`（无 `medium` 档时取模型支持的最低档，档位为空时回落 `medium`），图像等非思考模型公开 `thinking.supported: false` / `effort.supported: false`。调用方直接传基础模型 ID，并可通过 `thinkingLevel` / `reasoning_effort` / `output_config.effort` 指定思考等级（兼容旧分档别名，调度前自动还原到基础模型与对应档位）。
- **`/v1beta/models`**：`GET /v1beta/models` 与 `GET /v1beta/models/:model` 按 Google 原生模型条目形状返回（`name: "models/<id>"`、`baseModelId`、`displayName`、`supportedGenerationMethods` 等），沿用相同密钥/号池与策略过滤规则。

## count_tokens / usage

`POST /v1/messages/count_tokens`（含 `/messages/count_tokens`）受 `routing.compatibility.count_tokens` 控制，**默认开启**（仅显式设为 `false` 时返回 404；面板「设置 → Anthropic → 接入 → 详细设置 → 开放 token 计数接口」）。`routing.compatibility.count_tokens_mode` 固定为 `local`（缺省以及历史 `calibrated` / `passthrough` 等旧值均强制走本地估算，保存配置时自动归一化为 `local`）：

- 所有计数入口（Anthropic `/v1/messages/count_tokens`、`/messages/count_tokens` 返回 `{ input_tokens }`；OpenAI `/v1/responses/input_tokens` 返回 `{ object: "response.input_tokens", input_tokens }`；Gemini `:countTokens` 返回 `{ totalTokens }`）均在认证、Key 范围、模型校验、`claude_code_only`、`blocked_clients` 与风控等前置门禁通过后直接本地短路
- 仅使用本地 CJK 感知与结构化开销算法估算，**不进入调度、不选号、不建连、不绑定 sticky、不消耗 RPM、不计费、不发起真实上游请求**；前置门禁通过且池中无可用 VM/账号时仍返回 200 与零 RPM 消耗

```bash
curl -sS http://127.0.0.1:8787/v1/messages/count_tokens \
  -H "Authorization: Bearer $KEY" \
  -H "content-type: application/json" \
  -d '{"model":"claude-sonnet-5","messages":[{"role":"user","content":"hi"}]}'
```

`GET /v1/usage` 不受该开关影响。

```bash
curl -sS http://127.0.0.1:8787/v1/usage -H "Authorization: Bearer $KEY"
```

`GET /v1/usage` 返回调度器下一次会选到的账户的用量，只在调用方自己的属主范围和密钥范围内选：先选 Claude 账户；没有可用的 Claude 账户时，再选 GPT（Codex）槽位。可用 `?platform=claude` 或 `?platform=openai` 只看一类，其他值返回 `400 invalid_platform`。成功：

```json
{
  "unit": "percent_used",
  "five_hour": { "utilization": 12, "status": "active", "resets_at": "…" },
  "seven_day": { "utilization": 34, "status": "ok", "resets_at": "…" },
  "source": "extra",
  "platform": "anthropic"
}
```

`platform` 为 `anthropic` 或 `openai`。GPT 槽位读本地记录的 Codex 5h/7d 窗口（`source=codex`），不发起上游请求。

`utilization` 0–100。Claude 槽位：有 Messages Extra 用 Extra；两窗都空才走一次带缓存的官方 `/api/oauth/usage`（`source=oauth-usage`）。Setup Token 只有 `user:inference` 时官方 usage 会返回 scope 错误；服务端保留失败原因，不把它当吊销/封禁，也不改历史套餐。Console API Key 调 `/v1/usage` → `400 usage_unsupported`。窗缺失为 `null`，不伪装 0%。

## Key 自助查询

`/v1/usage` 看的是上游账户；拿托管 Key（`sk-vm-…`）的人要看**这把 Key 自己**的已用 / 剩余，用下面的只读接口。鉴权同其他 `/v1/*`（`Authorization: Bearer` 或 `x-api-key`）。

- 只返回本 Key 的数据：不含槽位、上游账户、代理 / 出口、属主用户、客户端 IP 或其他 Key。
- 已到期、额度用尽、窗口超限、RPM / 并发已满的 Key **照常可查**，用来看被拦的原因；停用、删除或属主被停用的 Key → `401`（停用为 `api_key_disabled`）。主密钥和面板会话 → `400 managed_key_required`。
- 不占并发、不计 RPM、不记用量、不进调度；另有按 Key 的自助查询限频，每分钟 60 次（突发 60、每秒补 1），超出 `429 gateway_rate_limit` 并带 `retry-after`。
- 限额字段 `limit` 为 `null` 表示不限（面板里填 0）。

### `GET /api/usage/token`

Magpie 等客户端可用 New API 格式读取托管 Key 的美元余额。鉴权、查询限频和停用规则同 `/v1/me/quota`。每美元对应 500,000 个额度单位，客户端用 `data.total_available / 500000` 得到美元余额。示例中还剩 7.5 美元。

```json
{
  "code": true,
  "message": "ok",
  "data": {
    "object": "token_usage",
    "total_granted": 5000000,
    "total_used": 1250000,
    "total_available": 3750000,
    "unlimited_quota": false
  }
}
```

额度用尽时余额为 0。没有美元总上限时，`unlimited_quota` 为 `true`，`total_granted` 和 `total_available` 为 `null`，客户端可能显示无可用余额信息。接口不返回属主余额或其他 Key 的信息。窗口、次数和过期状态仍通过 `/v1/me/quota` 查询。

### `GET /v1/me/quota`

```bash
curl -sS http://127.0.0.1:8787/v1/me/quota -H "Authorization: Bearer $KEY"
```

```json
{
  "object": "api_key_quota",
  "checked_at": "2026-11-06T12:00:00.000Z",
  "key": {
    "name": "client-a",
    "masked_key": "sk-vm-3f…9c1d",
    "status": "active",
    "expires_at": "2027-01-01T00:00:00.000Z",
    "expired": false,
    "created_at": "2026-11-01T08:00:00.000Z",
    "last_used_at": "2026-11-06T11:58:41.000Z"
  },
  "accepting": false,
  "blocked_by": {
    "code": "api_key_rate_limit",
    "message": "API key 5h spend limit exceeded",
    "status": 402,
    "limit_type": "spend_5h",
    "current": 5.1,
    "limit": 5,
    "remaining": 0,
    "reset_at": "2026-11-06T14:10:00.000Z",
    "retry_after": 7879
  },
  "usd": { "limit": 30, "used": 21.7, "remaining": 8.3, "exceeded": false },
  "windows": {
    "5h": { "limit": 5, "used": 5.1, "remaining": 0, "exceeded": true, "window_start": "2026-11-06T09:10:00.000Z", "reset_at": "2026-11-06T14:10:00.000Z" },
    "1d": { "limit": null, "used": 6.2, "remaining": null, "exceeded": false, "window_start": "2026-11-06T02:00:00.000Z", "reset_at": "2026-11-07T02:00:00.000Z" },
    "7d": { "limit": 50, "used": 18.4, "remaining": 31.6, "exceeded": false, "window_start": "2026-11-02T07:30:00.000Z", "reset_at": "2026-11-09T07:30:00.000Z" }
  },
  "requests": { "limit": 1000, "used": 412, "remaining": 588, "exceeded": false },
  "rpm": { "limit": 30, "current": 2, "exceeded": false },
  "concurrency": { "limit": 4, "inflight": 1, "exceeded": false },
  "user_concurrency": { "limit": 5, "inflight": 3, "exceeded": false }
}
```

数值就是调度前 Key 闸门读的那几列，`accepting` / `blocked_by` 是同一时刻闸门的判定（按闸门顺序取第一个原因：状态 → 到期 → 请求次数 → 美元 → 5h / 1d / 7d → RPM → Key 并发 → 用户并发；美元额度与 5h/1d/7d 花费窗口超限为 HTTP `402`，请求次数、RPM 与并发超限为 HTTP `429`，超限项附带统一的 `limit_type`、`current`、`limit`、`remaining`、`reset_at`、`retry_after` 元数据）。

- `usd`：美元配额，按实际费用（官方价 × 分组倍率）累计。`requests`：已计费的请求数。二者都是累计值，面板「重置额度」才清零。
- `windows`：美元窗口从第一笔花费开始计时，满 5h / 24h / 7d 后关闭；关闭后 `used` 为 0、`window_start` / `reset_at` 为 `null`，下一笔花费再开新窗口。没设上限的窗口也照样累计。
- `rpm.current`：最近 60 秒被受理的请求数。`concurrency.inflight`：本 Key 正在进行的请求。
- `user_concurrency`：Key 有属主时，属主所有 Key 合计的在途数与属主的并发上限（管理员属主不限，为 `null`）；没有属主时整个字段为 `null`。
- `rpm`、并发是本进程内存里的实时值。

### `GET /v1/me/usage`

```bash
curl -sS "http://127.0.0.1:8787/v1/me/usage?limit=20&tz=Asia/Shanghai" -H "Authorization: Bearer $KEY"
```

| 参数 | 说明 |
|------|------|
| `limit` | 最近请求条数，默认 20，最多 100（超出按 100） |
| `before` | 翻页游标：上一页的 `recent.next_before`；也可直接给 ISO 时间，只取更早的请求 |
| `tz` | 「今天」的时区（IANA 名），默认 / 无法识别时为 `UTC` |

```json
{
  "object": "api_key_usage",
  "timezone": "Asia/Shanghai",
  "periods": {
    "today": {
      "since": "2026-11-05T16:00:00.000Z",
      "requests": 2,
      "input_tokens": 10,
      "output_tokens": 20,
      "cache_read_tokens": 30,
      "cache_creation_tokens": 40,
      "total_tokens": 100,
      "cost": 0.5,
      "models": [
        { "model": "claude-sonnet-5", "requests": 2, "input_tokens": 10, "output_tokens": 20, "cache_read_tokens": 30, "cache_creation_tokens": 40, "total_tokens": 100, "cost": 0.5 }
      ]
    },
    "7d": { "since": "2026-10-30T16:00:00.000Z", "...": "同上" },
    "30d": { "since": "2026-10-07T16:00:00.000Z", "...": "同上" }
  },
  "recent": {
    "items": [
      {
        "request_id": "req_…",
        "created_at": "2026-11-06T11:59:00.000Z",
        "model": "claude-sonnet-5",
        "status": 200,
        "error_code": null,
        "input_tokens": 10,
        "output_tokens": 20,
        "cache_read_tokens": 30,
        "cache_creation_tokens": 40,
        "cost": 0.5,
        "duration_ms": 2310
      }
    ],
    "has_more": true,
    "next_before": "MjAyNi0xMS0wNlQxMTo1OTowMC4wMDBaCmxvZ18…"
  }
}
```

- 统计来自请求日志，含失败请求（失败通常 0 费用）；日志被清理后的部分不再计入。`7d` / `30d` 按 `tz` 的自然日，包含今天。
- `cost` 是实际费用（官方价 × 分组倍率），和 `usd.used` 同一口径；未定价的请求 `cost` 为 `null`，合计按 0 计。
- `model` 是客户端请求里写的模型名，不显示网关映射后的上游模型。`models` 按费用、请求数降序，最多 50 个。
- 游标格式不保证稳定，原样回传即可；非法 `before` → `400 invalid_cursor`。

## 面板额度探测

`POST /api/panel/probe` 是手动 fresh 探测，默认等同：

```json
{ "hop": true, "force": true }
```

可传 `{ "hop": false }` 只读最近 Messages 响应头缓存；`force:false` 则允许复用 usage cache。返回 `items[]`，每项 `ok:false` 会带 `error`，顶栏按成功/失败分别提示。

套餐判定只认成功且完整的官方 usage：必须有 5h、7d，并能确定 Fable 7d 是否存在；有 Fable 7d 即 Max，没有即 Pro。失败、scope 不足、只有 5h、CLI 文本不完整都不改套餐。未知但有票的账号在面板显示为“待探测/未确认”，不是第三套餐。



### 周期额度查询的重置后错峰

`PUT /api/panel/routing` 可设置（沿用面板鉴权；不是手动 `/probe` 请求体）：

```json
{
  "usage_probe": {
    "enabled": true,
    "reset_delay_sec": 120,
    "reset_jitter_sec": 600
  }
}
```

两项均默认 `0`、范围 `0`–`3600` 秒，省略时保留旧行为。对已到期且带有效重置时间的 Extra `5h` 窗口，周期查询的最早时间为 `reset + reset_delay_sec + 每账号稳定偏移`；偏移在 `0`–`reset_jitter_sec` 内，由账号身份和该轮 reset 确定，重复 tick、进程重启及列表重排不会重新抽签。上例为重置后 120–720 秒；实际执行仍受 `interval_sec` 的 tick 粒度、并发、单飞及退避限制，不保证每个账号不同秒执行。等待项在 `GET /api/panel/usage-probe` 的快照中显示 `reason: "reset_probe_delay"` 和 `next_probe_at`（最早时间，不是预约保证）。

这只调整**周期额度探测链路的执行时间**，不新增探测：现有链路以官方 `GET /api/oauth/usage` 查询为主，满足套餐复核条件时仍可能执行现有 Fable Messages 探测；本改动不改变这些条件。没有有效已到期 5h reset 的未采样账号、仅 7d 到期或无有效 5h reset 的账号保留原逻辑；已有 `last_probe.ok === true` 且探测时间不早于本轮 reset 的账号不再被旧 reset 延迟，仅由真实流量更新的 `headers.sampled_at` 不触发该豁免。官方 usage 退避优先，主动/过期样本和套餐复核路径不会绕过等待。主动调用 `POST /api/panel/usage-probe` 同样运行周期规则；手动 `POST /api/panel/probe`、事件 `probeNow`、真实用户流量及独立 Messages 健康检查不受此延迟影响。

因此，这些设置**不保证上游 5h 计费/额度窗口错开**：官方 usage GET 是否会开启窗口没有得到验证，既有 Fable Messages、真实流量及独立 Messages 健康检查也可能触发新窗口。延迟会让面板/额度恢复信息更晚刷新；需要即时查询时使用手动 `/probe`。当前仅提供 routing/API 配置，不新增面板控件。

### Codex 槽额度冷却的带外复核

Codex 槽撞额度窗口后，调度器会给它一张 `quota_exhausted` 节点罚单，到期时刻取自上游响应宣告的重置时间，可能是几天之后。冷却中的槽不进调度候选，而罚单只在「该槽有一次成功流量」时才被清除，所以账号的额度窗口一旦提前恢复，这张罚单要到宣告的时刻才会解除。

`quota_cooldown_revalidation` 定期复核这类罚单：对 Codex 槽上**尚未到期**的 `quota_exhausted` 罚单，用面板 `POST /api/panel/vms/:id/probe` 同款只读用量查询取一份新样本，**仅当**样本时间晚于罚单、且 5h 与 7d 两个窗口都明确未满（均 `< 100`、状态不是 `limited`）时才解除罚单。查询失败、样本不全或任一窗口仍满则保持原状；其它原因的冷却、永久封禁与 Gemini 环境一律不碰。全程不发送任何推理请求。

`PUT /api/panel/routing` 可设置（沿用面板鉴权；下例即默认值）：

```json
{
  "quota_cooldown_revalidation": {
    "enabled": true,
    "interval_secs": 600,
    "min_penalty_age_secs": 1800,
    "min_remaining_secs": 900,
    "recheck_backoff_secs": 1800,
    "max_per_tick": 3
  }
}
```

`interval_secs` 为复核周期（`60`–`3600`）；`min_penalty_age_secs` 让刚开出的罚单先交给调度器自行处理；`min_remaining_secs` 以内即将到期的罚单不再探测；`recheck_backoff_secs` 是一次「窗口仍满」的结论之后等待多久再问；`max_per_tick` 限制每轮探测的槽数（串行执行）。时间类取值范围 `0`–`86400`，`max_per_tick` 为 `1`–`50`。每次判定输出一行 `quota_cooldown_revalidation` 事件日志（`action` 为 `cleared` / `skipped` / `tick`）。

## 健康

```bash
curl -sS http://127.0.0.1:8787/health
```

无鉴权。含 `features`、`limitations`、`stats`。能力字面量：`passthrough`、`stream`、`verified-stream`、`protocol-convert`、`go-slot-worker`（历史兼容标识，保留给旧版健康检查消费方；当前推理统一走 Rust `cli-hop`，已无 Go 推理路径）、`account-pool-failover`、`tools`、`client-workspace`、`api-direct-kernel`、`account_usage`。`count_tokens` 开关开启（默认开）时，`features` 多一项 `count_tokens`（`/v1/meta` 的 `endpoints` 亦包含 `count_tokens`）；启动时写出的 `config/gateway-v2.public.json` 不随运行期开关变化，始终是静态清单。

## 错误

协议口错误体：

```json
{
  "error": {
    "type": "invalid_request_error",
    "code": "missing_field",
    "message": "…",
    "param": "model",
    "request_id": "…"
  }
}
```

| type | 典型 HTTP |
|------|-----------|
| `authentication_error` | 401 |
| `permission_error` | 403 |
| `policy_blocked`（拒答守卫 / 硬正则 / 蒸馏默认） | 400 |
| `invalid_request_error` | 400 |
| `rate_limit_error` | 429 |
| `quota_error` | 429 |
| `overloaded_error` | 429 / 503 / 529 |
| `timeout_error` | 504；客户端断开 499 |
| `upstream_error` | 401/403/502 |
| `api_error` | 500 |

Claude Code Usage Policy `API Error`（含内核报成 400 的）不换号、不修复重试，客户端收到 400 `policy_blocked` / `refusal_guard`，避免 Claude Code 误提示 `/login` 或按一般 400 做修复重试；并把该 prompt 永久写入拒答缓存；再次相同请求，或用户正文与已缓存正文的估计 Jaccard 达到面板阈值（默认 0.90，可选 0.80/0.85/0.90/0.95），都在 hop 前被拦。上游 HTTP 400/503「Third-party apps now draw from your extra usage」和「no third-party apps allowed」是计费限制（Anthropic 把调用方认成第三方客户端，而该号没有 extra usage），不是拒答：客户端收到 400 `third_party_client`（`invalid_request_error`，`details.upstream_message` 带上游原文，`retryable: false`），不换号、不冷却槽位、不写拒答缓存、不封设备，但真实上游 400 在开启「封锁拒答会话」时会临时封锁当前会话 10 分钟（`upstream_400:third_party_client`），请求日志归「请求格式」，不计 SLA 失败。`content_policy`、`cyber_policy`、`moderation_blocked` 等内容错误码（含 `upstream_code`）同样入库。协议硬正则命中（含系统提示词改写、禁用工具与内置类别正则）以及默认蒸馏拦截统一返回 400 `policy_blocked`（`details.retryable: false`，避免 Claude Code 将 403 误判为登录失效；蒸馏仍支持在 `distill-rules.json` 或面板中显式覆盖状态码与文案），不 hop、不写入拒答缓存，仅拒绝本次请求而不封设备或会话（其中 NSFW 类别强制走设备阶梯封禁，思考泄露类蒸馏硬正则仅封锁当前会话 10 分钟）。面板配置的 JEV 决策模型（`/v1/systemone`，默认高分安全、`noul < 0.5` 拦截）命中后不 hop、不写入拒答缓存：临界单次拦截返回 400 `policy_blocked`；设备或会话被封禁（临时或永久）一律返回 400 `refusal_guard`，不带 `Retry-After`、不伪装成 `pool_overloaded`，会话封禁的文案随面板「商业 400 提示」预设；`jev:distill`（仅封会话 10 分钟）首次命中返回蒸馏规则里配置的回复，同会话后续请求返回 `refusal_guard`；模型不可用且 `fail_open` 为 false 时返回 503（`overloaded_error` / `policy_blocked`），文案写明决策模型不可用，不封设备。近似和 device 封禁可在面板关闭。拒答命中在 `device_block_enabled` 开启时按设备封禁阶梯（默认 `[10, 10, 0]`，即第 1 次 10 分钟、第 2 次 10 分钟、第 3 次永久，非递减）封禁该入站设备。管理员把密钥设为中转 Key（`device_id_trust: "untrusted"`，见 `docs/PANEL_API.md` 的「密钥 / 日志」）后，该密钥的请求不带设备身份：不写、不查设备封禁，会话封禁与拒答指纹照常。400 的原文后追加原因，`details.reason` 为 `device` / `exact` / `similar`。

号池结果分开返回，不互相伪装：

| 情况 | HTTP | code | message |
|---|---|---|---|
| 拿不到执行位：排队超时、排队已满、同会话排队超时、内核槽忙，或号池账号因限流、额度、凭证、停用等原因暂时都不可用 | 429 | `pool_overloaded` | 号池负载过高，稍后再试 |
| 模型在号池里没有任何节点支持 | 404 | `model_not_found` | 保留原文 |
| 单个请求超过所有账号的额度守卫上限 | 429 | `quota_guard_request_too_large` | 保留原文 |
| 已经执行过、最后一跳失败 | 上游本义 | 上游错误码（如 `incomplete_response`、429、401） | 上游本义 |

`pool_overloaded` 是 HTTP 429，总带 `retry-after`（1–60 秒）。`type` 一般为 `rate_limit_error`，原会话槽忙为 `overloaded_error`。内部原因和节点明细只写请求日志，不返回给客户端。排队时长按设置取值：内置号池为「设置 → 排队 → 最长等待」（按厂商），自定义号池为号池编辑器的「全池满载抢槽等待」。排队已满时立即返回，不入队。密钥范围、模型白名单、停用等原因导致且没有恢复时刻时不排队，直接返回。主 HTTP 入口的面板诊断请求看到原始错误；`strict_pool` 的 Google AI Plan 配置提示保持原样。续接 `previous_response_id` 的 Responses 请求只能在原 GPT 账号上继续；该账号已不可用时返回 `409 response_not_portable`，请带完整上下文重新发起。

Google AI Plan 推理请求发出后，若等待响应头超时或提交给客户端前断流，且未收到上游明确的失败结果，网关返回 502 或 504，并设置 `x-should-retry: false`。请求可能已经在上游运行，请手动重试。此时网关不会换号或自动切到 CRAGGemini。建连失败或上游明确拒绝时，仍可按原配置回退。

客户端断开不计 SLA、不处罚账号。

### Claude 订阅账号的外来会话检查

管理面板 `/console#/settings/anthropic-session` →「详细设置」→「外来会话」。全局策略和信任记录保留时间随「保存 Anthropic」一起提交。展开后可查看各池继承的全局策略或本池指定的策略。点击池旁的「配置」可单独保存该池的策略，恢复继承时使用已保存的全局值。

建议升级后先观察。请求详情的「会话信息」在「思考强度」之后显示外来会话标记，缺少思考强度也会显示已有的标记。可在「风控与审核裁决」核对结果。历史未验证只表示没有匹配的信任记录，不能据此确定历史来自其他平台。升级时不从旧日志或调度粘性记录补登记，已有会话可能反复被标记。没有标记也不能证明已通过验证。

`PUT /api/panel/routing` 示例

```json
{"vendors":{"anthropic":{"session":{"reject_foreign_session":"observe","foreign_session_retention_days":30}}}}
```

| 模式 | 遇到没有本地可信记录的历史会话 |
|---|---|
| `off`（默认） | 不检查，也不登记 |
| `observe` | 放行并标记 `intercept.foreign_session=unknown_history`，本次成功也不登记 |
| `enforce` | 在投递给 Claude VM 前返回 400 `foreign_session_rejected`，提示使用 `/clear` 或新建会话 |

分组池粘性设置及 `PATCH /api/panel/pools/:id` 的 `reject_foreign_session` 可覆盖全局模式，传 `null` 恢复继承。回落到不同池时，入口池与实际池取较严格的模式。仅检查统一推理路径中实际发给 Claude 订阅 VM 的请求，含兼容协议。API 端点、其他平台和管理员钉选诊断不参与。本功能不限制已登记会话换号，也不改变出站 UUID 重建。

- 出现助手回复、工具调用或结果、思考块、已识别的压缩续聊标记、`previous_response_id` 等即视为携带历史。普通用户文本中的引用无法可靠判断来源。
- 同一平台用户可跨密钥续聊，无用户归属时按密钥隔离。授权检查照常执行。优先识别入站会话 ID，缺少时使用首轮用户内容、系统提示及工具定义派生摘要。相同开场可能匹配，提示或工具变化可能造成未命中。已验证的 Claude Code 子代理可沿用同一用户已登记的父会话。
- 观察和强制模式只在无历史的正常首轮成功后登记。流式响应以首个有效业务帧为准。失败请求、辅助调用和本地探测不建立信任。命中后成功续聊会刷新时间。查询失败时观察模式记录 `lookup_failed`，强制模式返回 503 `session_verification_unavailable`。成功后写入失败会记录服务端警告，下一轮可能被拒绝。
- PostgreSQL 迁移 060 新增 `claude_session_trust`，仅存作用域内的会话摘要与最后成功时间。全局 `foreign_session_retention_days` 支持 7、30、90、180 或 0（默认永久）。查询时判断是否过期，成功写入时分批清理过期记录。关闭功能不会清空已登记记录。

### 新号隔离窗口

`PUT /api/panel/routing` 可设置 `routing.pool.fresh_account_isolation_ms`（默认 `0` 关闭）。开启后，账号入池 N 毫秒内不承接**已绑定其他 VM 的续入会话**：把另一个账号的完整对话历史重放到一个全新账号，是供应商侧的强风控信号（同一段转写近期出现在不同账号上=换号关联）。这类请求继续等待老号或按常规回落。

**判据是会话归属，不是请求尺寸**：用户离开对话数小时后回来、缓存已过期、整段历史冷提交，与开一个全新长会话，都是正常流量、照常落到新号——把「大冷前缀」当信号会误伤这两类合法行为。真正区分正常 resume 与跨号续入的是前缀归属关系，而 sticky 行绑在哪个 VM 正是这一事实的本地记录。

新号调度资格不受影响（不写冷却、不摘调度）。**全新部署豁免**：池内全部账号都在窗口内时（全新池），续入会话没有窗口外的 home 可等待，直接放行保证首日可用。建议新号入池后开启 24–48 小时。

> **M3（v1.5）说明**：切换到 Rust 调度器后，`routing.pool.fresh_account_isolation_ms` 目前仅为配置兼容保留（默认 `0` 关闭），M3 Rust 调度引擎暂不据此执行新号隔离拦截。

### CLI / kernel 故障与取消

已知原因不会再被统一改成 `incomplete_response`。流式与非流式都保留错误码、真实 HTTP 状态和 `retry-after`；已写出业务 SSE 时只结束当前流，不重放。

| code | HTTP | 含义 |
|---|---|---|
| `upstream_network_error` | 502 | 建连 / 代理 / 网络失败，尚未收到上游事件 |
| `upstream_stream_interrupted` | 502 | 上游事件流中断 |
| `upstream_empty_stream` | 502 | 上游没有发出任何事件就结束 |
| `cli_error` / `kernel_error` | 502 | 本地 CLI / 内核失败，不写账号冷却 |
| `kernel_unavailable` | 503 | CLI 正在恢复或恢复预算耗尽；换到可用 VM |
| `upstream_timeout` | 504 | 上游或 job 静默超时 |

上游 400/404、401/403、429、5xx 分别保留 `upstream_invalid_request`、`upstream_auth_error`、`upstream_rate_limit`、`upstream_error`（过载为 `upstream_overloaded` / 529）。一次 native job 只发一次上游请求；CLI 不做隐藏重试、换模型或流式转非流式，重放预算由网关统一计数。

客户端取消经内部鉴权的 `POST /internal/v1/cancel {"request_id":"单次 hop ID"}` 传到 CLI。每次执行使用不同 ID；提前到达的取消也阻止后续提交。HTTP 断开是第二条兜底路径。取消不会触发重试、账号处罚或重启；CLI 任务真正结束并返回匹配 `cancel_ack` 前，内核不复用该 slot。取消一个任务不阻塞其他 slot 或探活。

自动恢复由低到高，不能由普通推理请求绕过：

1. Cancel ack 超过 30 秒：只关闭该 slot，最多重发 3 次取消，间隔 30 / 60 / 120 秒；匹配的迟到 ack 恢复该 slot。
2. 共享 CLI 60 秒无输出且有在途任务、job 超时或出现关闭 slot：用 `ping` / `pong` 探测，最多 3 次，间隔 10 秒。正常长请求可回答 pong，不按请求总时长判死。
3. 探活失败、进程退出、stdin 断管 / 写入超过 10 秒、全部 slot 关闭或至少半数关闭且无在途任务：内核只重启 CLI 子进程，10 分钟内最多 3 次，等待 10 / 30 / 60 秒。
4. 内核不可达或 CLI 恢复已耗尽：控制面 watchdog 才重启容器，1 小时内最多 3 次，每次先等待 1 / 5 / 15 分钟。
5. 容器恢复仍失败：停止自动重启，排除该 VM（粘性与诊断 pin 都不能绕过），经配置的通知渠道告警。观察到内核恢复健康后解除故障；运行中的 `cli-node` / CRAG（及历史遗留 `cc-node`）保留原有不重启例外。

VM / 节点下线通知由「设置 → 系统 → 通知」的 `notify.events.vm_down` 控制，默认开启，并遵循通知总开关及各通道开关。通知监控按 `notify.interval_sec`（默认 60 秒）读取调度器使用的节点 SSH 连通状态、watchdog 终止故障及 VM 运行状态；节点失联、内核恢复预算耗尽，或运行中的 VM 变为 stopped/dead/error 时，经已配置的 Telegram、企业微信群机器人、飞书群自定义机器人、钉钉群自定义机器人及邮件通道发送 VM ID、节点 ID 和原因。它不额外发起模型推理探测。

「设置 → 系统 → 通知 → 渠道、事件与报告 → OpenAI 单个账号频繁出错」默认关闭。开启总通知及 `notify.events.account_upstream_error_burst` 后，Codex 文本转发路径按账号记录已确认发送至上游并返回过载的尝试；每次检查最近 `notify.thresholds.account_error_window_min` 分钟（默认 5，范围 1–60），次数达到 `notify.thresholds.account_error_threshold`（默认 5，范围 1–10000）即发告警。通知同时显示过载尝试数与涉及的请求数。例如，同一请求在 A 上过载 5 次、切到 B 后成功，只计入 A 的 5 次过载、1 个请求。流式响应在 HTTP 200 之后明确报过载也计入；不统计只有状态码、发送状态未知、额度不足、本地冷却、客户端取消或仅有临时令牌身份的请求。记录从启用后开始，不需要 debug 日志。关闭请求日志时只保留告警所需的最小尝试记录，不记录原始账号或响应正文。

同站点按归属和上游账号归并，同一账号换槽不会把一次事故拆开，槽位换绑新账号也不会继承旧计数。持续达标只通知一次，使用既有通知通道和免打扰策略；窗口降到阈值以下后可再次触发，不发送恢复通知，也不改变调度。

管理员可在「设置 → 系统 → 通知 → 渠道、事件与报告 → 飞书」填写完整 HTTPS Webhook，支持飞书 `open.feishu.cn` 和 Lark `open.larksuite.com` 的群机器人 v2 地址；也可在同一处的「钉钉」填写 `oapi.dingtalk.com/robot/send?access_token=...` 的完整 HTTPS Webhook，按需配置加签密钥与 `@所有人`。保存和发送时均校验地址。「发送测试」可使用尚未保存的配置发送测试消息。启用并保存后，群机器人会接收已开启的通知事件，面板仅显示凭据是否已保存。

同一次下线只通知一次，不同 VM 不共享告警冷却；发送失败在后续检查中仅重试失败通道，VM 恢复、删除、进入人工停调或维护状态后取消待发告警。投递状态保存在内存中；控制面重启后重新建立基线，已失联的节点和内核终止故障会重新告警，原已停止的 VM 不补发。此事件独立于按凭证可用性判断的 `account_down`；额度冷却、人工停调、维护及未知运行状态不直接触发下线通知；凭证失效后被自动停机的 VM 也不触发，失效本身已单独通知。

账号数量和账号告警与「虚拟机」页使用同一份调度器实时健康结果：封禁、吊销、需人工处理分别写明；疑似封禁（复核中）、代理异常和故障冷却计为「故障」，不发凭证告警；会话或并发占满仍算有效；人工关闭和无凭证的槽位计为「已关闭」。「今日新增异常」按问题开始时间判断，不按最近一次探测或刷新时间。

同一账号的同一种状态只通知一次：吊销、封禁、失效经两次检查确认后各发一条，之后状态抖动、控制面重启或升级都不再重发；重新授权恢复满 30 分钟后再次失效才算新状态。账号池偏低与账号池为空算同一件事，变空时升级为紧急再发一条；池内账号数少于「最低可用数」时，以实际启用的账号数为阈值。告警条件消失满 30 分钟才发「已恢复」。订阅和 API Key 到期只在进入预警期、剩 3 天和已到期时各发一条，有效期短于预警天数的密钥不提醒。错误率不计调用方自身的错误请求；账号池告警期间，因没有可用账号而失败的请求也不再另报。开启「一切正常时不发汇总」时不发定期汇总，因为异常都已单独通知；想定期收到汇总请关闭它。

内部 `/internal/health` 暴露 `healthy`、`unhealthy_reason`、`recovering`、`closed_slots`、`cli_restarts`、`ready_slots`、`cli_pid`。`ready_slots=0` 且 CLI 存活是忙，`recovering=true` 是内核自身恢复；二者都不是容器重启理由。旧字段 `wedged_slots` 已移除。


### `502 incomplete_response`

```json
{"error":{"type":"upstream_error","code":"incomplete_response","message":"Assistant hop ended without visible output or stop_reason"}}
```

含义：请求已交给槽内 CLI，既没有明确的错误原因，也没有可见输出（text / tool_use / refusal）或 `stop_reason`。只有 thinking 也算。上一次执行已经结束且尚未向客户端写出时，网关先换到别的空闲 VM 重放，没有空位才回到同一 VM；同一请求在同一 VM 上最多实际执行 3 次（含传输层隐藏重试）。都用完仍不完整，才把这个 502 交回客户端。这一次请求不停调、不写账号冷却，也不因计数重启 CLI。一开始就没有可用账号时，返回 `pool_unavailable`。客户端主动断开是 `client_cancelled`，不是这个错误。诊断钉死在某一个槽时，停在该槽并返回这个错误。

常见原因与处理：

| 现象 | 原因 | 处理 |
|---|---|---|
| 同一个槽的请求**全部**失败，网络 / 超时错误；面板代理探测却是绿的 | 槽容器到宿主机 `kin-egress` 网关被宿主机防火墙拦截（常见于 UFW 入站默认拒绝）。容器内 DNS 和出站 TCP 超时 | 放行 `keg*` 网卡到网关端口的入站，见 [DEPLOY.md「防火墙」](DEPLOY.md#防火墙ufw--firewalld) |
| 偶发，重试后成功 | 上游流中断（新二进制报 `upstream_stream_interrupted`）或模型只返回了 thinking | 尚未提交的请求可重放；同一 VM 最多 3 次 |
| 某个槽持续失败 | slot 取消未结束或共享 CLI 不再响应 | 内核先隔离 slot / 重启 CLI；预算耗尽后 watchdog 才重启容器并最终告警，不需要每次手工重启 |

面板代理探测是从宿主机本机连网关端口，不经过「容器 → 网关」这一跳，所以防火墙拦截时它仍显示正常。确认方法：

```bash
# 在宿主机上，进入出问题的槽容器测 DNS 和出站
docker exec kin-<槽> getent hosts api.anthropic.com
docker exec kin-<槽> curl -sS -o /dev/null -w '%{http_code}\n' --max-time 10 https://api.anthropic.com
```

两条都超时即为防火墙拦截；能解析且返回 HTTP 状态码（如 404）说明出口正常，再查上游和凭证。

## 交付与粘性

```mermaid
stateDiagram-v2
  [*] --> 选槽
  选槽 --> 上游SSE
  上游SSE --> 可换号: 尚无业务事件
  上游SSE --> 已提交: 首个业务事件
  可换号 --> 选槽: realtime 失败
  已提交 --> 结束: 只报错不换号
  上游SSE --> 回放: verified 等到 message_stop
  回放 --> 结束
```

- **realtime（默认）**：第一段业务 SSE 写出后不再换账号。
- **verified**：收齐 `message_stop` 再给客户端；不完整则继续换号。
- 席位（预调度）：出站占位的首要身份是 device id / machine id，其次才是 session id。一个 machine（`metadata.user_id.device_id`、`device_id`、`x-kin-device-id`）再来的 session 可在同一调度等级内优先使用原 VM 的空槽。每个 session 在请求进行中独占一个槽；这一轮结束且该 session 没有排在这台 VM 上的后续请求时，槽立刻释放。粘性 TTL 只记住用过的 VM，不占 `session_slots`。没有 device / machine 时，按 session id 占槽；再没有才用 `cache_control: ephemeral` 内容哈希，然后是客户端 IP + 归一化 UA + system + 首轮 user 内容哈希。API key 从不参与。同一 session 的并发请求共用这一个席位。每台 VM 的席位数是 `session_slots`（VM 覆盖 → `inference.session_slots`，上限 20）。额度 / 凭证 / 暂停等确定失效，或换 VM 重试，才立刻释放，到新 VM 再占一个槽。排队使用全局 FIFO，最多等 `fallback_wait_timeout_ms`；家 VM 忙时立即溢出，没有单独的粘性等待。超时返回 429 `pool_overloaded`。一次性短探测和诊断 pin 不占席位。分配原因：`device-affinity` 是这台 machine 已有的 VM，`sticky` 是这个 session 自己的绑定，`family-affinity` 是父会话所在 VM。
- 调度等级与 sticky：已有会话绑定优先于调度等级和权重。调整等级或权重不会迁移已入座的请求、有效绑定的后续轮次，或正在原 VM 等待席位的续轮。新会话和原 VM 不再可用、粘性到期或粘性等待结束后的换槽，仍按调度等级选择。处于配额退水期的 VM 保留已经占用的席位，但不为同一会话跨等级优先重开席位。新会话的设备和父会话亲和仍在同级内比较。释放会话席位不等于解绑；原 VM 因其他请求占满而临时溢出时，新 VM 只是 stand-in，提交后仍保留原绑定，原 VM 空闲后会话回到原 VM。`routing.pool.session_affinity_first` 控制未走临时繁忙借 pin 路径的其他 `stood_in` 溢出，在其他 VM 成功提交后是否迁移绑定。
- 5h/7d 闸（`routing.quota`）：用量进入闸线下 `critical_band`（默认 5 个百分点）起为「临近闸线」，一直到闸线上 `gate_overshoot`（默认 5 个百分点）。这一段里已入座的 device 留在原 VM，此区不额外限制同账号的并发请求；同一调度等级内，新 device 优先开到其他正常 VM，用量已过闸线时不再开新席位。用量达到闸线 + `gate_overshoot` 才让出席位换 VM；上游 rejected / 100% / 429 冷却始终立即换。
- Claude 号池重试预算：每个 VM 每请求最多 3 次实际执行；准入竞争失败不算一次执行。Web 设置的 `failover.max_accounts_per_request` 严格限制单请求账号总数（含首号，`1–16`，默认 `4`），`max_account_switches` 严格限制切号次数；达到任一上限就不再尝试新账号，返回最后一次错误。`max_total_attempts` 限制同号重试，整个请求仍受 `total_retry_deadline_ms` 限制。上游 400 `refusal_guard` 直接终止，不修复重试、不切号。
- 流空闲上限：上游流连续无事件超过 `failover.stream_idle_timeout_ms`（默认 180 秒，面板「设置 → 对应厂牌 → 调度 → 详细设置 → 超时与保活」可调，30 秒–60 分钟）即判超时。网关、槽内 kernel 的流空闲上限和 job 看门狗（kernel 读的是不带前缀的环境变量 `JOB_IDLE_SECS`，由 kernel 启动脚本从 `kernel.json` 读取并导出；`KIN_JOB_IDLE_SECS` 不生效）共用这个值。保存后立即热写入各槽 `kernel.json`；job 看门狗只在 kernel 启动时读取，所以值变化后各运行中的 Claude 槽会在没有任务时自动重启 kernel（有任务则等它结束，另每 15 秒复查一次）。不带 `eager_input_streaming` 时，上游会把大工具入参（如长 `Write` 内容）整段缓冲，期间可能静默数分钟。未配置时用环境变量 `KIN_STREAM_IDLE_TIMEOUT`。
- 上游中途断流：HTTP 200 开始下发后，上游连接异常中断或空闲超时，网关不会补 `response.completed`、`[DONE]` 或 `message_stop`。Responses（HTTP SSE 与 WebSocket）改发一条 `response.failed`，Chat Completions 改发一条 `data: {"error":…}`；`code` 为 `stream_timeout`（超时）或 `server_error`（其他断流），客户端可以重试。Anthropic Messages 与 Gemini 保持直接断流：Claude Code 遇到断流会自行重试，收到错误事件反而会改发非流式请求或直接报错。
- Codex kernel 读空闲上限：`codex.ws_limits.read_idle_ms`，默认 1200000（20 分钟）。kernel 只在启动时读取，修改后要重启 kernel 才生效。实际生效的是它和 `failover.stream_idle_timeout_ms` 中较小的一个。
- 排队保活（仅 Claude `stream: true`）：选席、同会话串行、失败重试都发生在上游尝试开始之前，这段时间原先不下发任何字节。Cloudflare 约 100 秒收不到响应会回 524。`failover.queue_keepalive_delay_ms`（默认 60 秒，上限 90 秒，也可用 `KIN_QUEUE_KEEPALIVE_DELAY`）过后开始写 SSE `event: ping`，间隔与 `stream_keepalive_ms` 相同，并一直持续到首个内容事件。延迟之内失败仍返回对应的 HTTP 状态码。一旦写出 ping，状态码不能再改，后续失败改为 SSE `event: error`。同会话排队另有号池级 `session_queue_timeout_ms`（号池中心配置，默认 60 秒），超时按 429 `pool_overloaded` 返回，不会和仍在跑的上一轮并发。Codex / OpenAI 路径不变。
- 生图时限与保活：`/v1/images/*` 和 Chat / Responses 生图桥接的总时限为 300 秒（`total_retry_deadline_ms` 小于 60 秒时按设置值），其中排队等账号合计最多 55 秒。GPT 生图的 `stream: true` 请求按 `queue_keepalive_delay_ms` 和 `stream_keepalive_ms` 发保活，后者为 `0` 时关闭；保活开始后状态码已是 200，之后的失败改为 SSE 错误事件。非流式请求没有保活，客户端和中间代理的读超时要大于 300 秒。
- 流内保活帧：流开始后上游静默时定期下发保活（间隔 15 秒）。OpenAI 协议默认是 SSE 注释 `: keepalive`；Responses 协议上的 Codex（User-Agent 以 originator 开头，如 `codex_cli_rs/`、`codex-tui/`、`codex_exec/`、`codex_vscode/`、`codex_chatgpt_desktop/`、`Codex Desktop/`）改为收到不带 `response` 负载的 `response.in_progress` 事件：HTTP SSE 使用 `event:` / `data:` 帧，WebSocket 使用 JSON 事件；Rust 编码器沿用同一事件序号递增，并在终止后停止保活。Codex 的 `stream_idle_timeout_ms`（默认 300 秒）只认 SSE 事件，注释不会重置它：上游长时间静默（例如模型一次生成很大的工具参数）时，即使注释保活一直在发，Codex 也会判定空闲、断开并整轮重试。Codex 解析并忽略 `response.in_progress`，只用它重置空闲计时。
- 工具参数流式下发：`failover.eager_tool_streaming`（默认开，面板「设置 → Anthropic → 调度 → 详细设置 → 连接」开关；显式 `false` 关闭）。开启后给所有自定义工具加 `eager_input_streaming: true`（服务端工具不动），上游边生成边下发大参数，不再长时间静默。这与官方 Claude Code 开启细粒度工具流式时的形态一致：官方只在直连官方 base URL 且服务端开关 `tengu_fgts` 打开，或设置 `CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING=1` 时给全部工具加这个字段，所以经中转的客户端默认不带。客户端自己带了这个布尔值时以客户端为准。参数在 `max_tokens` 截断时可能是不完整的 JSON。OpenAI chat/responses 入口的 function 工具在转成 Anthropic 后同样加这个字段。
- 默认情况下, 带显式 `parent_session_id` / `root_session_id` 的子请求按父会话亲和选 VM, 每个子会话单独占席.
- 家族模式下, 带 `x-claude-code-agent-id` 的请求沿用派生子会话 ID 时的根. 优先读 `metadata.user_id.session_id`, 其次是会话头 (如 `x-session-id`) 和请求体会话键 (如 `conversation_id`). 其他请求可用 `metadata.root_session_id` 或 `x-kin-root-session` 显式声明根. 仅有 `parent_session_id` 或 `x-kin-parent-session` 的请求按普通主会话占席. Agent summary 带 agent-id 时按同一顺序读根, 否则取 metadata 中的会话 ID. 已验证的摘要计入 m, 保留独立执行身份和空 `stickyKey`.
- 开启家族模式的 VM 授予普通主会话席位时, 调度器同步在其 ownerScope 内登记根 VM. 登记有效期沿用 sticky TTL. 获准后即使客户端在取走前取消, 也只归还本次预约, 根登记本身不占容量. 子代理和 fallback 均不刷新登记. 热开启前尚未登记的根, 以及控制面重启后清空的根, 均在主会话下一次获准时登记. 此前到达的子代理按普通会话调度.
- 子代理只在根 VM 重新占席或等待执行. 根迁移时, 旧 VM 仍在执行的子代理计入同一个 m. 等 m 超时返回 429 `pool_overloaded`, 带 `Retry-After`. 同一子会话的后续请求先走原有 `sessionTails` 串行队列, 进入家族调度时才排 FIFO. 根 VM 失去资格或在提交响应前遇到需要换号的错误时, 子代理按普通会话重新选席, 记为 `subagent-fallback`.
- Claude Code 子会话 ID 由根会话 ID 和 `x-claude-code-agent-id` 派生. 每个 agent 单独串行, 可以与父请求并行. 官方入站若带 `x-claude-code-agent-id` 或 `x-claude-code-parent-agent-id`, 出站原样保留该值. 没有则不添加, 也不写入槽位头文件. 非官方入站不转发这两个头.
- 裸 429（没有 5h/7d 头、没有套餐文案）不按模型名定范围：当前执行单元短暂让位并触发一次 `/usage` 探测，由真实用量决定是否是账号额度。上游文本点名模型的才按模型冷却，每分钟限流按 RPM 短冷却。

**家族调度的已知限制**. 根迁移期间若同时热改配置且节点离线, 已放行的请求仍留在原 VM. 排队请求逐个复核归属. 仍在根 VM 上排队的请求沿用首次进入家族队列时的截止时间, 到期返回 429. 进入普通回退的请求按普通选席规则等待, 并受本次请求总截止时间约束.

## 用量回包

非官方：客户端看到的 `input_tokens` / `cache_*` 扣掉网关注入的 persona system 块和 server tools。调用方自己的 prompt / tools 仍计入。官方 Claude Code 不扣。

`request_logs` 与计费始终用上游真数（含 cache 5m/1h）。

## 最小联调清单

1. `GET /health` 200  
2. `GET /v1/models` 带密钥，看到策略目录  
3. `POST /v1/messages` 非流 `hello`  
4. 同请求加 `"stream": true`，能收到 `message_stop`  
5. `POST /v1/chat/completions` 一条 system + user  
6. 带 `x-session-id` 连打两轮，日志 attempt 落同一槽（该槽仍可用时）
