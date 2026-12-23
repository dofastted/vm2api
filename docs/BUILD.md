# 版本与构建

git 里只有源码。`bin/`、`web/dist`、`share/crag`、`share/os` 与 `share/wrap-cli` 里的 ELF / glibc / 客体系统资产都不进 git：

- `web/dist`、Rust 控制面二进制（`kin-scheduler` 与可选实验 `kin-gateway`，Rust 1.86.0）以及 Go 过渡辅助二进制 `kin-api-kernel`、`kin-redact`（默认关闭）由源码编译（镜像构建内或本机；不随 `deploy/payload.json` 或 Release 附件分发）。Go 基础设施 `worker/`（`kin-worker`、`kin-egress`、`kin-slot-gate`）在 amd64 由 `deploy/payload.json` 分发，ARM64 控制面镜像另从源码编译 ARM64/amd64 `kin-worker`、`kin-egress` 与 amd64 `kin-slot-gate`。早期 Legacy 实验 `protofront/`（`kin-proto-front`）已从仓库移除。
- 来源可核验的 linux amd64 kernel / helper、`cli-node`、完整签名加密 CRAG 包（`5.0.0`）、glibc shim 与 `crag-debian13`（`1.1.0`）客体资产由 [`deploy/payload.json`](../deploy/payload.json) 按大小和 SHA-256 钉住。清单的 `release` 指向已公开、不可变的 payload Release（可为独立 prerelease），不是必须自指应用版本；`npm run fetch:payload`（默认含 OS 资产，传 `--skip-os` 可跳过 409 MiB `share/os/crag-debian13`，传 `--crag-debian13` 仅拉取 OS 资产）与镜像构建使用同一份清单，校验失败即停止。来源与完整性校验不等于生产运行验收。CRAGGemini 载荷不再公开分发，仅通过 `--gemini-payload-source DIR` 使用本地签名载荷；`deploy/payload.json` 仅保留其验签公钥摘要 `geminiPublicKeyPin`。

## 完整应用交付

发版流程（`dev` → `main` → tag）见 [DEVELOPMENT.md](DEVELOPMENT.md#发版)。发版必须先取得最新 `origin/main` 和最新应用正式版。正式版 tag 若包含尚未进入 `main` 的提交，先保留历史地合并，不能从旧本地分支或单一组件分支覆盖云端已发布功能。当前 v1.5 基线（`VERSION=1.5.006`）在 [`deploy/payload.json`](../deploy/payload.json) 中固定了 CRAG `5.0.0`（`payload-2026.12.01-crag-5.0.0`）、Codex kernel `0.4.10`（`payload-2026.11.29-codex-kernel-0.4.10`）及 `crag-debian13` `1.1.0`（`payload-2026.11.28-crag-debian13-1.1.0`）。

1. 对照最新应用正式版与候选提交的 `deploy/payload.json`。清单不变就复用已发布的 payload，不新建二进制发行版；只在更换组件时重新固定实际变更的资产。不从未提交的本地 `bin/` 取出厂文件。
2. 更换组件时，将完整资产集发布到新的不可变 payload prerelease，保持非 Latest。逐项更新变更成员的大小与 SHA-256，其余保留旧 pin。`--pin` 只用于已完整核验的独立 staging；用 `--check` 校验，`--stage <目录>` 导出发布附件。
3. CRAG 在独立供应仓构建。vm2api 不检出或编译 CRAG 源码，只消费公开的 `payload-YYYY.MM.DD-crag-X.Y.Z` Release：签名加密的 `crag-v2-licensed-amd64.tar.gz` 含原生 CRAG、原版 Claude Code（`2.1.321`）和校验材料。`release` 固定出厂 wrapper/helper 下载源，`crag_release` 固定面板默认拉取的 CRAG 版本（当前 `5.0.0`）。
4. 如有二进制变更，提交新清单及构建来源。应用 `VERSION` / `CHANGELOG.md` 单独做版本提交；按改动范围验证，并遵守分支必过检查后合并。日常 CI 自动择项；全量回归（`full=true`）与独立 ARM 烟测（`arm64=true`）仅按需启用。tag 只指向包含版本提交的云端合并结果，不移动已有 tag，也不引用尚不可下载的 payload。
5. `release` 工作流必须完成全部 amd64 payload 资产、ARM64 helper、amd64/arm64 控制面镜像及多架构 manifest。必要时在同一不可变 tag 上手动触发 `gh workflow run release.yml --ref v<VERSION>`。不等待 CI 检查不等于省略发布构建。
6. 核对完整附件、`payload.json`、`SHA256SUMS`、构建来源与两种镜像架构，再确认正式版与 Latest。发布与部署是独立操作：未部署、未重启不得记为生产验收；槽内已有选择/缓存仍需另行排空并通过内核安装流程激活，不能用出厂文件证明运行中 CLI 已更新。

v1.5 基线全量 payload 纳入 Codex kernel `0.4.10`、`cli-node`、CRAG `5.0.0`（内嵌 Claude `2.1.321`）与 `crag-debian13` `1.1.0`，不混入本地并行工作区产物。

## Codex 共享内核独立维护

管理员可在「内核管理」检查、安装或回退本机 Linux x64 共享内核。Rust 网关检查时读取上游 main 的 `config/codex-kernel-updates.json`，目录尚未发布（404）时使用随包清单。维护者验证目标组合后，按控制器 VERSION、随包二进制 SHA-256、平台和 ABI 添加条目。无需修改应用代码。下载只使用本仓库 Release 的 `kin-codex-kernel`，安装时重新核对目录、大小、摘要，并在独立 Unix socket 上验证健康状态与 ABI 2 多账号能力。

候选文件保存在数据目录的 `codex-kernels/`。验证失败不改变当前选择。切换和回退在没有其他在途请求时按需生效，持续繁忙时可能需要等待。运行异常可离线回退上一版，再回到随包版。控制器版本或随包摘要变化时自动使用随包版。蓝绿交接期间暂停维护。逐槽模式、远端槽镜像和自定义路径继续使用原配置。

推理 UA 为 auto 时由实际运行内核决定。独立升级不会修改手填 UA、模型目录、价格或账号权限。需要配套控制面变更时仍须升级完整应用。

## Codex 组件版本与历史资产

Codex kernel `0.4.10` 是组件版本（对应 `payload-2026.11.29-codex-kernel-0.4.10`），不是应用版本；随完整应用清单、Release 和镜像交付。私有源码不进入公开 git；早期历史 `codex-kernel-v0.1.1` / `codex-kernel-v0.1.2`（见 [0.1.2 构建记录](releases/codex-kernel-v0.1.2.json)）资产保持不变，作为历史可校验记录，不作为完整应用升级替代方案。正常升级使用应用 `v*` Release；不要把只替换 `bin/kin-codex-kernel` 当作完整部署。VM Analytics 的槽内身份采集、开关和出口边界见 [OpenAI 传输与隐私](PANEL_API.md#openai-传输与隐私)。

## 版本怎么记

| 记号 | 谁写 | 含义 |
|---|---|---|
| 仓库根 `VERSION` | 人改 | 对外 semver，和 tag 对齐 |
| git tag `v*` | 人打 | 触发 Release 工作流 |
| Actions run 的 commit SHA | GitHub | 对照源码与构建；不再单独上传 `VERSION.txt` |

`VERSION` 是唯一应用版本来源；`package.json` / lockfile 不再重复记录版本。发版当天改 `VERSION` 和 [CHANGELOG.md](../CHANGELOG.md)，再打 annotated tag。`Dockerfile` 把这两个文件拷进控制面镜像，面板才能读当前版本。一键脚本 `deploy/install.sh` 按 GitHub Release tag 升级，不改版本文件。

## 打一个 Release

仓库要有 `contents: write`。流程在 `.github/workflows/release.yml`。

```bash
git tag -a v1.5.006 -m "vm2api v1.5.006"
git push origin v1.5.006
```

`v*` tag 推上去之后，Actions 按 `deploy/payload.json` 拉 payload（含 Go helper，不再从源码编译），并把这些 ELF 挂到该 tag 的 Release（面板按版本 Release 的同名附件下载 kernel / CLI）：

| 文件 | 角色 |
|---|---|
| `kin-kernel` | Claude Code 槽内核（payload，推理必带） |
| `kin-codex-kernel` | Codex 槽内核（payload，`0.4.10`） |
| `kin-oauth-auth` | OAuth / Setup Token 换票服务二进制（payload；源码不随部署上传） |
| `kin-computer` | 槽位计算机身份生成二进制（payload） |
| `kin-egress` | 远程 SOCKS5 透明网关（**Go `worker/` 基础设施，长期保留**；amd64 走 payload，ARM64 源码编） |
| `kin-slot-gate` | 扩展节点直连通道入口（**Go `worker/` 基础设施，长期保留**；amd64 走 payload，控制面每请求一条 TLS 连接直达节点槽位） |
| `kin-worker` | OAuth Chrome TLS 换票/刷新与探测客户端（**Go `worker/` 基础设施，长期保留**；**只**做辅助与探测，不是推理 hop 也不是遥测发送器） |
| `cli-node` | 槽内标准 wrap CLI（payload） |
| `kin-kernel-crag` / `cc-node` | **已退役**（v1.5 标准安装/升级流程不再使用；仅作历史兼容保留） |

> 开源自编控制面二进制：`kin-scheduler` / `kin-gateway`（Rust）与过渡期 Go 辅助 `kin-api-kernel`（API 转发）、`kin-redact`（内容脱敏，默认关闭）随仓库源码在 Docker 多阶段构建或本机编译，**不进** `deploy/payload.json`，也不随 GitHub Release 附件分发（早期 Legacy `protofront/` / `kin-proto-front` 已从仓库移除）。

没有 tag、只点 workflow_dispatch 时，产物进 artifact，不会建 Release。

控制面镜像（amd64 `Dockerfile` 与 `deploy/Dockerfile.arm64-control`）是多阶段构建：在镜像里编 `web/dist`、Go 过渡辅助（`kin-api-kernel`、`kin-redact`）与 Rust 控制面（`kin-scheduler` / `kin-gateway`，Rust 1.86.0），amd64 payload（含 `worker/` 三件套）按清单下载（传入 `--skip-os` 跳过 `share/os/crag-debian13`）；ARM64 镜像的 `worker/` Go 基础设施（`kin-worker`/`kin-egress`/`kin-slot-gate`）也在镜像内从源码编译（含 ARM64 控制面自用与 amd64 集群用）。artifact 保留 7 天，正式 Release assets 不受此期限影响。

槽位 OS 镜像由 `.github/workflows/guest-images.yml` 独立发布：main 上 `docker/kin-os/`、`docker/kin-kvm/` 或该 workflow 有变化时触发，也可手动运行。四种系统并行构建，各用独立缓存；普通应用发版不再重复构建槽位 OS / KVM runner 镜像。

KVM runner 镜像（`ghcr.io/dofastted/kin-kvm-{ubuntu,debian,arch,fedora}`）在同一 workflow 的 `kvm` job 构建：单 Dockerfile `docker/kin-kvm/` + `ARG CLOUD_IMAGE_URL`（官方 cloud image URL 见 `src/lib/vm/os-catalog.mjs` 的 `kvm.cloud_image`）。本机构建：

```bash
node docker/kin-kvm/build.mjs ubuntu          # 与 kin-os 同语义：--force / --pull / --pull-only / 过滤器
```

装到机器上（Compose 部署可跳过，镜像入口会把镜像内的同名文件写进挂载的 `bin/`）：

```bash
install -m 755 kin-kernel kin-egress kin-worker kin-codex-kernel kin-oauth-auth /opt/vm2api/bin/
```

然后按 [DEPLOY.md](DEPLOY.md) 指环境变量。槽进程不是 root：权限必须是 `755`，不要 `700`。

控制面镜像：`docker compose -f docker-compose.yml -f docker-compose.build.yml build` 在镜像内编控制台与开源 Go/Rust 控制面组件并下载 payload（带 `--skip-os`），构建机需要能访问 GitHub Release（见 [DEPLOY.md](DEPLOY.md#安装)）。槽位 `kin-os/*` 首次启动编 ubuntu，或 `node docker/kin-os/build.mjs`；KVM 槽编 `kin-kvm-*`，或 `node docker/kin-kvm/build.mjs`。

## 本机构建

依赖：Node 22、Go 1.25、Rust / Cargo 1.86.0（用于编译控制面调度器 `bin/kin-scheduler`）、pnpm 10、python3（官方 CLI PTY 脚本）。OAuth 换票由控制面 spawn `bin/kin-oauth-auth` 完成；本地构建私有产物不上传到公开控制面。槽内 kernel / wrap CLI 用 payload ELF，不要在本机重编 Claude Code。

```bash
npm ci
pnpm -C web install --frozen-lockfile

npm run fetch:payload     # bin/kin-{kernel,codex-kernel,oauth-auth,computer,worker,egress,slot-gate}、share/wrap-cli、share/crag（传 --skip-os 可跳过 share/os/crag-debian13；传 --crag-debian13 仅拉 OS 资产）
npm run build:scheduler   # bin/kin-scheduler（Rust 1.86.0，等价于 cd scheduler && cargo +1.86.0 build --release --locked --bin kin-scheduler）
npm run build:gateway     # bin/kin-gateway（可选实验 Rust 网关，默认关闭）
CGO_ENABLED=0 go build -trimpath -o bin/kin-api-kernel ./api-kernel/cmd/kin-api-kernel
CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o bin/kin-redact ./redact/cmd/kin-redact
npm run build:web         # web/dist
```

> **本地 Rust 共享编译缓存（推荐）**：安装 `mise`（`>= 2026.9.2`）并执行 `mise use --global --tool-option mr_boxington=true rust mr-boxington` 后，进入 `scheduler/` 会自动读取 [`scheduler/mise.toml`](../scheduler/mise.toml)（锁定 Rust `1.86.0` 并启用 `mr-boxington`/`mbx` 共享缓存与托管 `target` 软链接，跨 worktree 复用产物并按预算自动 GC）。请勿手动设置 `CARGO_TARGET_DIR` 覆盖托管目录；需要手动清理当前工作区可执行 `mbx clean`，单次绕过用 `MBX_DISABLE=1 cargo ...`；在 `mise` 下手动切换工具链请用 `cargo +1.86.0`（或 `MISE_RUST_VERSION=1.86.0`），不要依赖 `RUSTUP_TOOLCHAIN`。未安装 `mise` 时直接使用 `rustup` 的 `cargo +1.86.0` 即可。

`bin/kin-scheduler`（及可选 `bin/kin-gateway`）、`bin/kin-api-kernel` 与 `bin/kin-redact` 为开源自编控制面二进制，不随 `deploy/payload.json` 或 GitHub Release 附件分发：Docker 部署由镜像多阶段构建自动编入并在启动时同步到 `bin/`；本机 Node / systemd 部署必须先按上文自编（也可用 `KIN_SCHEDULER_BIN`、`KIN_GATEWAY_BIN`、`KIN_API_KERNEL_BIN`、`KIN_REDACT_BIN` 指定绝对路径）。早期 Legacy 实验 `protofront/`（`kin-proto-front`）已从仓库移除；Node 旧调度残余、协议转换/整流链、旧风控前置及本地缓存业务代码亦已归为 Legacy，计划在 `1.5.15`（`v1.5.150` 系列）版本之后全面下线。缺少可执行 `kin-scheduler` 时，全部推理数据面按 fail-closed 返回 `503`（`/health` 仍返回 `200`）。

格式：和 CI 同一套，全文 LF。说明见 [FORMAT.md](FORMAT.md)。

```bash
npm run format
npm run format:check
```

本地调试 `worker/` 时可从源码重编（会覆盖 `deploy/payload.json` 钉住的文件，`fetch:payload --check` 随之失败；要随版本发出，须按上文换 payload 重新钉）：

```bash
npm run build:egress      # bin/kin-egress
npm run build:gate        # bin/kin-slot-gate
npm run build:worker      # bin/kin-worker
pnpm -C web build
```

`kin-worker` 保留 OAuth 与探测子命令，已不再承担 `/v1/messages` hop。

## 验证

```bash
npm run test:ci           # 后端 13 套核心单测
npm test                  # 后端全量单测 + npm run test:go（worker）
pnpm -C web test:ci       # 前端 9 套核心单测
npm run test:web          # 前端全量单测（要先 pnpm -C web install）
node --check src/server.mjs
```

CI（[`.github/workflows/test.yml`](../.github/workflows/test.yml)）在 `dev` push 与向 `dev`/`main` 的 PR 上运行，也可手动触发，包含 `changes`、`ci` 及按需 `arm64-native-cli` 三个 job：Node 格式与语法、`worker/` / `api-kernel/` / `redact/` 的 gofmt 与测试、Rust `scheduler/` 的 fmt / clippy / test、Node 核心集（13 套）/ 全量单测、web 核心集（9 套）/ 全量单测与构建、以及按改动或 `full=true` 触发的 payload 校验。CI 不做真链路 e2e 或历史升级回归。PR 的 run 会先合入 base 分支的最新提交（GitHub 的 `refs/pull/<n>/merge` 停在 PR 最后一次 push 时的 base，重跑也沿用），所以重跑即对着当前目标分支；`dev` 的 `ci` 由红转绿时，`.github/workflows/pr-rerun.yml` 自动重跑最近一次 `ci` 失败的 open PR（非草稿、无冲突），也可手动触发。

## 升级一台已部署的机

生产环境推荐使用 `deploy/install.sh upgrade`（同时覆盖控制面、Gemini 宿主、CRAG 默认更新 `kin-gateway update-crag` 与 `wrap-cli` 同步）或面板一键更新（`scripts/panel-upgrade.sh` 重建控制面后调用无参 `kin-gateway fleet-services` 同步 `wrap-cli` 与 telemetry 并运行 `kin-gateway vm-maintain`；升级 CRAG 请通过面板 `/wrap` 或 `deploy/install.sh crag-update`）。详细步骤与注意事项见 [DEPLOY.md](DEPLOY.md)。

**Compose（通用）**

```bash
cd /opt/vm2api
git pull
docker compose up -d --build
curl -sS --noproxy '*' http://127.0.0.1:8787/health
```

槽位容器不会被升级脚本无条件 `docker rm`。一键更新默认把 `share/wrap-cli` 同步到本机槽并重启槽内 dataplane；集群槽在同一次同步里重建内容哈希镜像并换容器。仅在明确需要延后时使用 `--no-sync-wrap`。

**本机 Node + systemd**

1. `git pull` 或检出目标 tag。
2. `npm ci`；`pnpm -C web install --frozen-lockfile && npm run build:web`；`npm run build:scheduler`（按需 `npm run build:gateway`）并编译过渡辅助 `bin/kin-api-kernel`、`bin/kin-redact`（缺少 `bin/kin-scheduler` 时全部推理数据面按 fail-closed 返回 `503`）。
3. `npm run fetch:payload` 换 `bin/` 和 `share/` ELF，再调用 `POST /api/panel/wrap-cli/sync` 并传 `{"restart":true}`。同步优先 `bin/kin-kernel`。
4. `node --check src/server.mjs`。
5. `systemctl restart vm2api` **一次**。确认 `/health`。

静态 HTML / `web/dist` 单独更新不必重启。同一轮不要 restart 两次，不要 `stop` 后不拉起。


---

交流见仓库 [README](../README.md)。
