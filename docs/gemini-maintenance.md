# 设置 → Google → 宿主：维护与版本管理

此入口仅对管理员开放。它把 Gemini 宿主维护与账号真实试聊分开，不把 socket 可达、载荷已安装、已授权或模型列表当成推理成功。

导入、虚拟机列表与环境详情、终端、模型拉取/试聊、兑换过程遇到本地宿主或载荷故障时，可从提示中的「设置 → Google → 宿主」跳转到同一维护区域。跳转只导航，不会自动安装、修复或发送对话。非管理员显示联系管理员的提示；账号授权、地区资格、代理、额度及兑换码错误仍沿用原处理入口，不会误导为需要重装。

## 首次启用

一键安装会准备独立的 `vm2api-gemini-maintenance.service` 和待命的 `vm2api-gemini.service`，CRAGGemini 内核在订阅后从本页下载安装。已有部署可在宿主执行当前版本的 `sudo bash /opt/vm2api/deploy/install.sh prepare-gemini --dir /opt/vm2api`；请替换成实际已有安装目录，使用本地签名载荷时另加 `--gemini-payload-source DIR`。服务缺失时，非 root 的面板不能凭空取得 root 权限，页面会明确显示 bootstrap 前置条件和宿主命令，不会报告假安装任务。

Docker 部署需使用更新后的 Compose 配置，将 `/run/vm2api-gemini-maintenance` 只读挂载到控制面；只读目录挂载仍允许连接其中的 Unix socket。不用 Docker 直接运行的控制面进程需具备 `vm2api` 组权限。宿主无 systemd、平台非 Linux amd64 或发行包缺少维护组件时，按错误提示处理，不回退为任意 root 执行。

维护 unit 使用 `RuntimeDirectoryPreserve=yes`，使 broker 停止、启动或重启时保留 `/run/vm2api-gemini-maintenance` 的目录 inode。Compose 挂载的是该目录而不是 socket 文件，因此不必为 broker 重启重新创建网关容器。不要改成仅在 restart 时保留目录。若旧配置已删除并重建目录、现有网关已挂在旧 inode 上，则需要重新绑定挂载（例如一次性重新创建网关容器）；只恢复 broker 无法修复已经陈旧的挂载。

已有自定义 unit/drop-in 的部署应先由宿主管理员迁移到标准 Gemini unit。维护服务不会猜测或覆盖额外的启动、载荷和信任策略；它返回 `gemini_maintenance_unsupported_service_config`，而不是强制重启。源码部署的安装目录、代码及所有父目录也必须由 root 拥有且不可由其他用户写入，不能把面板可写脚本冻结成 root 维护代码。

## 页面操作

- **诊断宿主**：读取服务、签名载荷、激活和运行前置条件，显示逐项结果。
- **安装运行环境**：通过已初始化的维护服务执行固定安装动作，不接收浏览器提供的命令或目录。发行包没有捆绑 CRAGGemini 版本时，页面列出订阅可下载的版本，默认选最新的兼容版本；没有有效订阅时返回 `gemini_purchase_required`，宿主保持不变。
- **修复安装 / 恢复推理环境**：修复可验证的宿主输入并启动 Gemini 服务；apt 宿主缺少运行工具时，只安装固定的 python3/iproute2/nftables/util-linux/bubblewrap/curl/kbd 包。非 apt 宿主需先按诊断补齐工具。不重启控制面、不换绑代理、不修改 Google 资格或全局转发策略。完成后选择已有环境，在下方拉取模型并显式发送一次短文本试聊。
- **仅更新 CLI**：只允许与所选签名清单及已安装原生组件相容的 CLI。不能任意执行 `agy update` 或把最新官方 CLI 直接覆盖到受信路径。
- **Antigravity CLI（agy）版本**：只安装已验证版本，新安装及支持 `1.6.7` 的内核（例如 CRAGGemini `0.6.66+`）默认使用**未修改的官方原版** `1.6.7`（逐字节保持官方可执行文件不变，任何流程都不打补丁）；`1.6.1` 与 `1.6.0` 条目保留给旧内核（如 `0.6.65` / `0.6.64`）与回滚，`1.5.20`、`1.5.27`、`1.5.31` 条目保留给更早签名载荷维护与回滚。版本的下载地址、归档大小与 SHA-512、校验 SHA-256 与是否需要旧版补丁都钉在 `scripts/gemini_agy_patch.py` 的 `AGY_SUPPORTED`（闭源内核按 SHA-256 严格匹配，未登记的 agy 推理时一律被拒绝），不会拉取未登记的官方最新版。安装、一键升级（`deploy/install.sh install|upgrade|prepare-gemini`）、离线 `--gemini-payload-source` 与维护更新/修复都会读取目标载荷 `manifest.json` 声明的支持信息（`capabilities` / `protocol_capabilities` 中的 canonical gate 与特性最低版本、`min_agy_version`、`max_agy_version`、`calibrated_agy_version`、`sha256.agy`）：内核支持 `1.6.7` 时自动安装/升级至原版 `1.6.7` 且不降级已装好的 `1.6.7`；旧内核只认 `1.6.1` 或 `1.6.0` 时继续使用对应原版并在回滚时与旧内核一起退回；自动下载固定地址并校验归档 SHA-512、二进制 SHA-256 及 `--version` 后原子替换，任一步失败都保留原文件。诊断里的「Antigravity CLI 版本」缺文件为失败、摘要不在表内或超出当前载荷支持范围为警告；显式 `--agy-version` 仅在满足载荷支持范围时允许，不兼容会报错拒绝。
- **HEIC / HEIF 图片**需要宿主声明支持且实际运行的 `agy` 满足 `1.6.5+`。新控制面无法确认任一条件时返回 HTTP 400 `unsupported_media_type`，不会去掉图片后继续请求。升级期间旧宿主仍可处理原先支持的请求。先同步宿主维护组件，再更新内核和 CLI。
- **上游请求压缩**由 CRAGGemini `0.6.66` 和 `agy 1.6.7` 默认启用。符合条件的推理请求体达到 1024 字节且压缩后更小时才使用 gzip。上游返回 HTTP 415 时，内核用原始请求体重发，并对该上游主机停用压缩。
- **更新 CRAGGemini / 回滚上一版**：版本来自订阅可下载的目录，不公开分发；也可以通过 `--gemini-payload-source DIR` 提供本地签名载荷。发行包没有捆绑版本时，更新必须指定 `release_id`，否则返回 `gemini_maintenance_local_payload_source_required`；维护组件不支持订阅下载时，安装也返回这个错误。
- **默认联网搜索（Google Search）**：即时保存的全局开关（对应 `PUT /api/panel/routing` 中的 `gemini.default_google_search`，默认开启）。开启后，经由 CRAGGemini 通道的任意入站协议请求（Gemini 原生、Anthropic Messages、OpenAI Chat、OpenAI Responses，含已携带客户端工具的请求）均默认追加 `{"googleSearch": {}}`（自动去重），从而激活原生 `search_web` 联网搜索；仅跳过 `compact` 压缩回合与 `tool_choice: none` / 指定单个强制工具的请求，不影响 Gemini API Direct 或 Google AI Plan 通道。

维护任务单次运行，页面显示真实阶段、终态和错误；运行中的 Google 授权、终端或推理会阻止修改，不强杀进行中的任务。维护中断的 journal 会封锁新运行请求，直到维护服务完成恢复。新版清单若需要兑换，仍须通过正常兑换入口激活；不要把旧激活标记复制成新版本授权。

## 宿主维护组件的版本要求

面板升级只换控制面，宿主上的维护组件由下一节的自动同步更新，也可以在宿主机执行 `prepare-gemini` 手动更新。控制面不要求两边版本相同，只看 `crates/control-plane/vm2-gemini-admin/src/gemini_host/maintenance.rs` 里的两个版本号：

| 宿主维护组件的版本 | 面板显示 | 安装、修复、更新 CLI、更新 CRAGGemini |
| --- | --- | --- |
| 低于 `MIN_HOST_BUNDLE_VERSION`（最低可用版本），或没有报版本 | 需要更新，并给出同步命令 | 拒绝，返回 409 `gemini_host_bundle_outdated` |
| 不低于最低可用版本，但低于 `LATEST_HOST_BUNDLE_CHANGE`（最新变更版本） | 「宿主脚本有更新」，不影响使用 | 可以 |
| 不低于最新变更版本 | 通过 | 可以 |

诊断、恢复和回滚不受版本限制。宿主也会拿自己的 `VERSION` 比较并报告 `host_bundle` 检查项，控制面会用上表的结论覆盖它。

`test/unit/gemini-host-bundle-compat.test.mjs` 记录了 `deploy/install.sh` 复制到维护组件的文件，以及 `deploy/payload.json` 中 `kin-egress` 校验值等宿主会读取的字段的摘要。内容变了而版本号没有处理时，CI 失败。处理方法：

1. 把 `LATEST_HOST_BUNDLE_CHANGE` 改成会带上这次改动的发行版本。
2. 如果没同步的旧宿主配上新控制面，安装、修复或更新会失败或换错文件，就把 `MIN_HOST_BUNDLE_VERSION` 提高到同一个版本。`kin-egress` 校验值、公钥、`agy` 配对规则或维护流程的不兼容改动属于这一类；只改提示、日志或与换载荷无关的运行逻辑时不提高。
3. 按失败信息更新测试里记录的版本和摘要。

## 自动同步宿主组件

维护组件支持 `sync_host` 后，控制面升级会自动带上宿主，不需要再登录宿主机。更早的宿主没有这个动作，控制面不会向它发送请求，页面会提示最后手动同步一次，并给出命令。

触发：

- 只有当前主控制面触发。宿主维护组件低于 `LATEST_HOST_BUNDLE_CHANGE` 时，请求同步到控制面自己的版本；宿主已经更新时不降级。
- 同一版本最多自动尝试 4 次，失败后依次等 5 分钟、30 分钟、2 小时。次数记在宿主上，控制面重启不会重新计数。用完后页面仍可点「立即同步」。
- 点「更新 CRAGGemini」而宿主低于 `MIN_HOST_BUNDLE_VERSION` 时，先同步，成功后再更新；同步失败就停下，保留已安装的内核。

过程：

1. 维护服务从官方仓库的发行标签下载 `deploy/install.sh`，放进只有 root 能写的目录，再用 `systemd-run` 启动一次性任务 `vm2api-gemini-host-sync.service`。
2. 任务下载全部文件，确认新维护服务能在本机加载，然后才加锁替换。它与 Gemini 请求共用共享锁，不会拒绝或中断请求。
3. `/etc/vm2api/gemini-maintenance.json` 最后替换。维护服务启动时总是运行这份配置指向的 bundle，所以断电后运行的是完整的旧版或完整的新版。任何一步失败都恢复旧文件并重启旧维护服务。
4. 运行脚本（`/usr/local/lib/vm2api-gemini`）在宿主空闲时用原有的维护事务替换，不更换内核。宿主一直忙时显示「待同步」，不强制中断，也不计入失败次数。替换到一半断电，维护服务下次启动时自动恢复。

页面显示的版本取自维护服务正在运行的代码，运行脚本的状态另外比较文件内容和服务启动时间。结果记在 `/var/lib/vm2api-gemini/host-sync.json`，维护服务重启后按实际运行的版本判定成败。

以下情况不自动同步，只给手动命令：源码安装（安装目录有 `.git`）、从 fork 安装的宿主、不是官方正式发行镜像的控制面。官方镜像由发版流程写入 `OFFICIAL_RELEASE` 标记，内容与 `VERSION` 一致才生效。宿主机需要能直接访问 `raw.githubusercontent.com`；访问不了时同步失败并保留旧版，请用手动命令。

排查：`systemctl status vm2api-gemini-host-sync.service`、`journalctl -u vm2api-gemini-host-sync.service`。

## 权限与可信输入

维护服务仅监听 `/run/vm2api-gemini-maintenance/control.sock`，无 TCP 监听。操作只允许 diagnose/install/repair/recover/update_cli/update_native/rollback/sync_host；除 `sync_host` 外只接受受信目录中的 release_id，不接受下载地址、公钥、任意路径、shell 或包名。

`sync_host` 让维护服务可以按版本号下载 vm2api 官方仓库的代码，并以 root 运行：

- 请求只能是 `{"action":"sync_host","version":"X.Y.Z"}`。版本必须是正式版本，且不低于宿主当前版本；多一个字段就拒绝。仓库地址写死在维护服务里，不能由请求、配置或环境变量修改。
- 控制面若被攻破，攻击者可以触发宿主升级到某个官方版本；但不能指定网址、路径、仓库或命令，也不能降级。
- 信任来源与手动执行 `prepare-gemini` 相同：GitHub HTTPS 和发行标签，没有签名校验。官方仓库或标签被篡改时，启用自动同步的宿主会自动执行被篡改的代码，不再有人工操作这一步。
- 控制面容器不增加任何权限，不使用 docker.sock、特权容器或 nsenter 进入宿主。
- 浏览器只能提交 `{"action":"sync_host"}`，版本由控制面填写。

`/etc/vm2api/gemini-maintenance.json` 及其 bundle 必须由 root 拥有、不可由其他用户写入。bundle 在宿主安装或同步时从对应发行文件固定下来；维护请求不会从应用可写目录复制并执行代码。`kin-egress` 仅在大小和 SHA-256 与固定清单一致后复制到 root-owned 运行目录。手工信任设置、账号和代理绑定保持原有维护约束。

维护服务与运行服务使用同一个 `/var/lib/vm2api-gemini/maintenance.lock`。维护服务取得排他锁后再检查是否空闲；运行服务对新的变更请求持有共享锁。`maintenance.pending` 表示上次维护未完成，不能手工删除来绕过恢复。

## 管理 API

- `GET /api/panel/gemini/maintenance`：维护服务可用性、安装目录、当前 CLI/原生版本、兼容目录、诊断结果及最近任务。维护服务连不上（`gemini_maintenance_unavailable`）时另带 `host_installed`：`true` 装过 Google 宿主，`false` 没装过，`null` 读取安装目录出错。面板升级结果据此决定是否提示更新宿主。
- `POST /api/panel/gemini/maintenance/jobs`：`{action, release_id?}`。版本更新使用页面列出的精确 release_id；`install` 可以不带，此时安装发行包捆绑的版本，没有捆绑版本则安装订阅可下载的最新版本。其他操作不提交目录或命令。`{action: "sync_host"}` 立即同步宿主组件，不接受其他字段。

两个接口的 `data.host_sync` 是宿主组件的同步状态：`state` 为 `current`、`syncing`、`pending`、`waiting_idle`、`failed` 或 `manual`，`reason` 是失败或需要手动同步的原因，`gave_up` 表示已停止自动重试，`queued_update` 表示有一次 CRAGGemini 更新在等同步完成，`queue_error` 是它没有执行的原因。同步会重启维护服务，这段时间连不上时另带 `host_syncing: true`。

响应使用面板 `{ok,data}` 包装。不可用状态会区分权限、bootstrap、超时和传输失败；提交任务失败不能当作安装成功。维护结果不包含子进程原始 stdout/stderr、Google 凭据或兑换码。

Google 返回地区资格限制、OAuth 过期或代理错误时，仍按真实错误处理。恢复宿主不能保证这些外部条件恢复，也不会自动切换账号或代理。

## systemd / Compose 挂载回归

在本地 Docker Desktop 的 Linux amd64 / cgroup v2 环境，准备含 systemd、Python 3、util-linux、passwd 的测试镜像，并预先缓存 `node:24-bookworm-slim`。测试镜像可用以下最小 Dockerfile 构建：

```dockerfile
FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd python3 util-linux passwd && rm -rf /var/lib/apt/lists/*
```

运行 `python3 -B test/deploy/gemini-maintenance-systemd-smoke.py --broker-image YOUR_TEST_IMAGE`。脚本不构建/拉取镜像，不挂载宿主目录或 Docker socket；只在独立容器内挂载私有 cgroup2，运行时禁用外部网络，并清理本次创建的容器和卷。构建测试镜像时的 APT 下载不属于生产部署。

负对照会证实旧配置重建目录后，未重建的网关失去状态访问。修复阶段保留同一个网关容器，检查 broker stop/start 和 restart 后状态恢复、目录 inode 不变，以及网关 ID、PID、StartedAt 均未改变。

## 自动同步回归

同样的环境，测试镜像另需 curl、openssl 和 ca-certificates，运行 `python3 -B test/deploy/gemini-host-sync-systemd-smoke.py --broker-image YOUR_TEST_IMAGE`。容器没有外部网络，`raw.githubusercontent.com` 指向容器内用当前代码生成发行文件的 HTTPS 服务，其余都是真实的维护服务、安装脚本和 systemd。覆盖请求进行中的同步、下载失败、新维护服务起不来、替换中途被杀和断电，以及被拒绝的请求。

运行脚本的替换由 `test/deploy/test_gemini_host_sync.py` 覆盖，需要 root，CI 会运行。
