# Codex 本地视频 MCP

让本机的 Codex 看懂 MP4 / WebM：把视频拖进对话或粘贴路径，模型会自己调用工具，按时间段取画面和声音。原片从你的电脑直接传到 OpenAI，不经过 vm2api 服务器，服务器也不保存。

接口细节（请求字段、归属校验、错误码）见 [API.md](API.md#codex-视频直传与理解-v1openaibackend-api)。

## 先确认服务端版本

网关和 Codex 内核都要达标，只满足一个用不了。

| vm2api 版本 | 随附 Codex 内核 | 视频接口 | 能否使用 |
| --- | --- | --- | --- |
| v2.0.242 及更早 | 0.5.20 或更旧 | 无 | 不能，需要升级 |
| v2.0.243 – v2.0.271 | 0.5.25 | 有 | 能 |
| v2.0.272 及以后 | 0.5.26 | 有 | 能 |

- 内核从 0.5.23 起支持视频，0.5.25 起单次工具结果上限从 8 MiB 提高到 64 MiB。0.5.26 的视频功能与 0.5.25 相同，另外支持 [Sound 声音生成](codex-sound-mcp.md)。
- 只给旧版本换内核没有用，网关仍缺少视频接口。请升级整个 vm2api，内核会随镜像一起更新。
- 内核须以共享模式运行（默认即是，勿将 `KIN_CODEX_KERNEL_MODE` 设为 `per-slot`），账号池里要有带视频权限的 ChatGPT / Codex 账号。
- 断线重传由客户端脚本提供，和服务端版本无关。v2.0.250 至 v2.0.256 附带的脚本没有重传，请按下文重新下载。

不确定服务端是否支持时，不带密钥请求一次：

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'content-type: application/json' -d '{}' \
  https://你的域名/v1/openai/backend-api/files
```

`401` 表示接口存在，`404` 表示版本太旧。这一步不检查内核；内核不支持时，调用会返回 `501 codex_kernel_capability_unsupported`。

## 安装

需要 macOS 或 Linux、支持直接声明 MCP 工具的 Codex（已验证 CLI 0.179.0 和内置同版 CLI 的桌面端），以及 [uv](https://docs.astral.sh/uv/getting-started/installation/)。

**1. 下载脚本**

```bash
curl -fLsS https://raw.githubusercontent.com/dofastted/vm2api/main/scripts/codex-video-mcp.py \
  -o ~/.codex/codex-video-mcp.py
```

**2. 确认 Codex 已接入 vm2api**

`~/.codex/config.toml`（设置过 `CODEX_HOME` 时，改用该目录下的 `config.toml`）里要有下面的内容。provider 的名字必须是 `vm2api`，脚本按这个名字读取地址和密钥。

```toml
model = "gpt-6.3-astra"
model_provider = "vm2api"

[model_providers.vm2api]
name = "vm2api"
base_url = "https://你的域名/v1"
env_key = "VM2API_KEY"
wire_api = "responses"
```

`base_url` 须为 HTTPS，或本机回环地址，并以 `/v1` 结尾。`VM2API_KEY` 填客户端密钥，不要填管理密钥。

**3. 加上视频 MCP**

在同一个文件里追加，并替换两个绝对路径：

```toml
[mcp_servers.vm2api_video]
command = "uv"
args = ["run", "--no-project", "--script", "/绝对路径/codex-video-mcp.py", "/绝对路径/视频目录"]
env_vars = ["VM2API_KEY", "CODEX_HOME"]
omit_tools_from = ["deferred", "code_mode"]
startup_timeout_sec = 120
tool_timeout_sec = 1800
```

- 最后一个参数是允许读取的范围。填目录时，每个新文件都会弹窗确认；填单个视频的绝对路径时，等于预先授权这个文件。
- `omit_tools_from` 让每次对话都直接带上这两个工具，模型不用先搜索工具。
- 桌面端找不到 `uv` 时，把 `command` 改成 `command -v uv` 输出的绝对路径。

**4. 重启 Codex**

从已设置 `VM2API_KEY` 的终端启动。首次启动时 uv 会安装依赖，要多等一会儿。

## 使用

1. 把视频拖进对话，或粘贴它的绝对路径，例如：`分析 /Users/me/Movies/demo.mp4 第 4 到 6 秒的画面和声音`。
2. 弹出授权提示时，核对路径再同意。
3. 直接追问，例如「第 8 秒呢」。会沿用已上传的视频，不用重传。

| 工具 | 作用 |
| --- | --- |
| `get_metadata(path)` | 上传视频，返回时长、分辨率、帧率、有无音轨和 `source_ref` |
| `video_view(source_ref, …)` | 按时间段取画面和声音；`modalities=[]` 只查元数据 |

结果分页时，工具会返回 `next_cursor`，模型带着它继续取，音频可能在后面的页才出现。

## 限制

- 只支持能正常解码的 MP4 / WebM，单个不超过 512 MiB，不能是符号链接或硬链接。
- 上传后的引用有效期 24 小时，每次使用重新计时。引用只能由上传它的密钥使用；过期、换密钥或账号换绑后需要重新上传。
- 视频优先传到当前对话所用的账号；该账号暂不可用或没有视频权限时，会换其他账号，不影响使用。
- 断线后从头重传，不能续传，最多传 4 次。连续 300 秒没有进展会放弃。
- 遇到 503 会自动重试，最多请求 4 次。
- 目录授权需要 Codex 支持 MCP 表单确认。非交互的 `codex exec` 可能无法确认，请改用交互式，或只授权单个视频。
- 上传到 OpenAI 的副本按官方策略保留，目前没有删除接口。请勿上传不愿交给 OpenAI 的内容。
- 上传和 `get_metadata` 只写用量日志，不收费。`video_view` 每成功一次计 1 次请求，并按管理员设的单价收费，默认 0；失败或中途断开不收费。模型对话照常计费。详见 [API.md](API.md#codex-媒体用量与计费)。

## 常见问题

| 提示或现象 | 处理 |
| --- | --- |
| `MCP tool call requires approval, but approval policy is never` | Codex 设成了从不询问审批，同时用只读沙箱。改用会询问审批的设置 |
| 请拖入视频或粘贴已授权、可读的绝对路径 | 文件不在授权范围内，或路径不可读。检查 MCP 配置的最后一个参数 |
| 宿主无法确认上传 | 当前 Codex 不支持弹窗确认。把最后一个参数改成该视频的绝对路径 |
| 请核对 Codex 的 vm2api provider、model 和 env_vars | provider 名字不是 `vm2api`、缺少 `model`，或没有传入 `VM2API_KEY` |
| 视频网关请求失败 (HTTP 501) | 内核不支持视频，或没有以共享模式运行。升级 vm2api 并检查内核模式 |
| 视频网关请求失败 (HTTP 403) | 可用账号没有视频权限，或密钥不允许使用该模型 |
| 原 Key 下的引用不可用或已过期 | 重新给出视频路径，再传一次；服务端版本过旧、没有视频接口时也会这样提示 |
| 上传连接多次中断 | 4 次都没传完。换个稳定的网络，或先压缩、裁剪视频 |
| 大文件传到一半被 Codex 中止 | 确认 `tool_timeout_sec` 是 `1800` |

## 更新与移除

- 更新：重新执行第 1 步的下载命令，再重启 Codex。
- 移除：执行 `codex mcp remove vm2api_video`，重启 Codex，再删除下载的脚本。
