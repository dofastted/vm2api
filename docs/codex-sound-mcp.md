# Codex Sound 声音生成

用 vm2api 的密钥调用 ChatGPT 账号里的 Sound：按描述生成音效、续写已有音频、查公开音色。生成和续写会消耗账号自己的上游额度。

接口字段、归属校验和错误码见 [API.md](API.md#codex-sound-声音生成-v1openaibackend-apipsmcp)。

## 使用前

- vm2api 高于 v2.0.273，Codex 内核 0.5.26 或更新，并以共享模式运行。内核随镜像更新，不用单独换。
- 账号池里要有付费的 ChatGPT 账号。免费账号和套餐未知的账号不会被选中。
- Sound 默认关闭。在面板「设置 → OpenAI → 接入 → 媒体」打开。同一处可以填生成和续写的单价，默认 0。

## 生成

所有工具都是向同一个地址发 JSON-RPC 请求：

```bash
curl -sS https://你的域名/v1/openai/backend-api/ps/mcp \
  -H "Authorization: Bearer $VM2API_KEY" -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"sound.generate_audio",
        "arguments":{"caption":{"description":"Light rain on a window"},"seconds":3}}}'
```

- `caption.description` 和 `seconds` 必填，`seconds` 为 0.1 到 180，最多一位小数。
- 返回里可能直接带音频，也可能只有任务 ID（形如 `ag_…` 或 `audiogen_…`）。只有任务 ID 时，用 `get_audio_result` 查询：

```bash
curl -sS https://你的域名/v1/openai/backend-api/ps/mcp \
  -H "Authorization: Bearer $VM2API_KEY" -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"sound.get_audio_result","arguments":{"task_id":"ag_…"}}}'
```

完成后，`result.content` 里的 `resource_link` 是音频文件和续写用的 `.dat` 状态文件，下载地址在各自的 `_meta["openai/downloadUrl"]`。下载地址带临时授权，不要转发或写进日志。

**请求超时、报错或状态不明时，不要直接再发一次生成，也不要直接带 `retry_task_id` 重发。** 上游可能已经开始，重发会再用一次账号额度。网关自己不会换号重发。手里有任务 ID 时，先用 `sound.get_audio_result` 查询。

`retry_task_id` 只用于状态为 `unconfirmed` 的回执：在 10 分钟内，把回执里的任务 ID 放进 `arguments.retry_task_id`，其余参数与原请求完全相同，只重试一次。上游返回的仍是这个任务、且已经收过费时，不会重复收费；返回别的任务则正常收费。

## 续写

`sound.extend_audio` 同样要 `caption` 和 `seconds`，另外在下面两项里选一项：

- `voice_id`：公开音色。先用 `sound.list_voices` 查，参数固定为 `{"source":"voicecaster"}`。账号里的私人音色不能用。
- `source_state`：上次得到的 `.dat` 文件。先上传并确认：

```bash
BASE=https://你的域名/v1/openai/backend-api
# 1. 创建，返回 file_id、upload_url，可能还有 upload_headers
curl -sS $BASE/files -H "Authorization: Bearer $VM2API_KEY" -H 'content-type: application/json' \
  -d "{\"file_name\":\"rain.dat\",\"file_size\":$(wc -c < rain.dat),\"use_case\":\"codex\",
       \"codex_connector_id\":\"connector_openai_audiogen\",\"codex_action_name\":\"extend_audio\"}"
# 2. 直接传到 upload_url，带上返回的 upload_headers，不要带 vm2api 的密钥
curl -sS -T rain.dat "$UPLOAD_URL" -H 'x-ms-blob-type: BlockBlob' -H 'x-ms-version: 2020-04-08' \
  -H 'content-type: application/octet-stream'
# 3. 确认，返回 download_url；status 为 retry 时稍后再试
curl -sS $BASE/files/$FILE_ID/uploaded -H "Authorization: Bearer $VM2API_KEY" \
  -H 'content-type: application/json' -d '{}'
```

然后传 `"source_state":{"file_id":"…","download_url":"…"}`。`download_url` 要用第 3 步返回的原文。

## 费用

- 生成和续写每成功一次计 1 次请求，并按管理员设的单价收费。失败，或在收到结果前断开，不收费也不计次。
- 查询结果、查音色、上传和确认都不收费，也不计次。
- 密钥额度用完后，仍可用 `get_audio_result` 取回这把密钥已经生成的音频。密钥停用、过期或超过 RPM 时照常拒绝。

## 常见问题

| 提示 | 处理 |
| --- | --- |
| `403 codex_sound_disabled` | 管理员没有打开 Sound |
| `501 codex_kernel_capability_unsupported` | 内核太旧，或没有以共享模式运行。升级 vm2api |
| `503 sound_account_unavailable` | 这把密钥可用的账号里没有付费账号，或套餐还没识别出来。在面板刷新账号用量后再试 |
| `404 sound_task_unavailable` | 任务不是这把密钥创建的、已超过 24 小时未使用，或账号已换绑 |
| `404 sound_file_unavailable` | 原因同上，或文件未确认、`download_url` 不符、上传时没按续写文件创建。重新上传 |
| `400 sound_request_failed` | 参数不对，或 `voice_id` 不在公开音色里 |
