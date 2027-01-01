# 网关闭环验证

在仓库根目录运行。需要 Python 3.11+、本机 Docker 和同架构的 Linux `kin-gateway`。使用本机 Docker 守护进程，容器需要能够挂载当前目录和网关二进制。首次准备环境时执行以下命令。

```sh
for image in postgres:18-alpine redis:8-alpine haproxy:3.0-alpine python:3.13-slim-trixie; do
  docker pull "$image" || exit 1
done
cargo build --locked -p gateway-bin --bin kin-gateway
```

每次验证只需一条命令。指定本次构建的文件，避免误测旧产物。

```sh
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --report result.json
```

## 执行板与档位

默认快速档在 `local` 运行 40 项。完整档和镜像档各顺序运行 `local` 和 `redis`，每种模式独立跑 40 项快速检查及 14 项[并发与故障用例](faults.md)。每种故障新建一套隔离环境。只指定 `--image` 仍是快速档。镜像内直接启动 `kin-gateway`，不启动安装程序或外部工作节点。

| 参数 | 执行槽、排队与归零证据 |
| --- | --- |
| `--board local` | 不设置 `KIN_EXECUTION_BOARD` 或 `KIN_EXECUTION_MATCH`，与网关默认行为一致。通过网关统计和面板的实时池快照检查进程内租约、槽位、会话和队列。临时面板的随机口令和登录令牌仅留在隔离容器内。PG 和状态 Redis 中不得出现共享执行板的代次或占用。 |
| `--board redis` | 显式启用 `KIN_EXECUTION_BOARD=redis`。检查 PG 与状态 Redis 的执行代次、槽位和所有者。槽位排队及取消两例另设 `KIN_EXECUTION_MATCH=queue`，检查票据的建立与消失。 |
| `--board both` | 两种模式都跑，适用于比较单条重放或快速档。 |

两种模式都使用 PG、缓存 Redis 和状态 Redis。Key 并发许可和会话观测计数独立于执行板。单模式报告用 `board` 和 `results`，双模式报告用 `board=both`、`boards.local` 和 `boards.redis`，分别记录结果与秒数。控制台按模式分段。失败重放命令固定执行板，单独指定故障 `--case` 默认按完整档选板。

```sh
docker pull postgres:18
python3 tools/bench/closed-loop/run.py --tier full --binary target/debug/kin-gateway --report full.json
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --case slow-disk --report disk.json
```

慢盘用例需要 Linux 和 `cc`。使用与本机架构匹配的 Debian 版 `postgres:18`，在临时目录编译小型共享库，仅在该测试容器内延迟 `pg_wal` 的 `fsync`。不更改宿主机文件系统或 Docker 设置。报告记录等待中的数据库会话数、实际阻塞毫秒数、停顿中上游次数和放行后的账目。此用例模拟短时 WAL 停写，不覆盖整机 I/O 故障。

`--quota-wait` 显式为测试网关设置 `VM2API_QUOTA_WAIT=1`。单独重放 `slow-disk` 时，`--quota-lock-seconds` 可选 3、6、10，让另一个 PG 会话在同步提交中持有同一把 Key 的预留锁，使用未设置次数和金额上限的普通 Key。报告保留持锁会话、WAL 等待、客户端响应、上游次数及结算明细。去掉 `--quota-wait` 可复现原来的 503，校验仍按正常请求成功及逐项对账判定，此对照应退出 1。省略 `--quota-lock-seconds` 时仍由网关自身的提交触发短停写。

```sh
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --case slow-disk --quota-lock-seconds 3 --quota-wait --report wait.json
```

镜像档需要支持 `docker image inspect --platform` 的 Docker 以及目标架构的执行环境。交叉架构须预先提供模拟器，脚本不安装或注册模拟器。PG、Redis 和 HAProxy 均为测试机本地架构。按架构分别拉取并运行，可将标签换成对应的发布清单摘要。

```sh
image=ghcr.io/dofastted/vm2api:v2.0.289
arch=amd64
docker pull --platform "linux/$arch" "$image"
python3 tools/bench/closed-loop/run.py --tier image --arch "$arch" --image "$image" --report "$arch.json"
```

另一个架构用 `arch=arm64`。镜像下载、架构匹配或注入取证失败时应排查测试环境。报告里的 `environment` 表示本次没有证实故障，不能放行。`errors` 列出具体差异，`replay` 给出单独重放命令，`mid` 和 `after` 分别保存故障前后的数据库观测。预期故障有指定的客户端结果和费用，不能只检查 HTTP 状态。

输出逐请求的 HTTP 状态、上游次数、使用记录数、结算次数、扣费次数和美元金额。退出码 `0` 表示全部通过，`1` 表示出现差异，`2` 表示环境或运行错误。缺失依赖、没有实际执行、环境错误都不能作为通过证据。`--report` 可省略。报告内金额单位是 `0.000000001` 美元，例如 `960000` 代表 `0.000960000` 美元。

## PR 快速档

向 `dev` 或 `main` 提交 PR 时，`closed-loop-quick` 使用本次 `rust-gateway` 测过的网关和同一份工具，独立运行默认 `local` 的 40 项。它只报告结果，`ci` 汇总不等待它。纯前端等未触发 Rust 构建的变更，以及命中网关指纹复用的变更，检查显示跳过，原因见工作流摘要。网关任务失败时下游检查也会跳过。

检查摘要列出用例名和差异，另列快速档耗时和从下载构建产物到生成报告的总耗时。`closed-loop-quick-<attempt>` 保留 14 天，只有经过筛选的 JSON。`failed` 表示用例差异，按对应行的 `replay` 在本地重放。`environment` 表示网关、容器或报告不完整，先检查 `stage` 和退出码。每次构建的临时传递包 `closed-loop-input-<attempt>` 只保留 1 天。快速档使用临时托管 runner，不检出仓库，不接收仓库密钥。

## 强杀重启后的独立影响实验

以下命令不计入日常三档。`now` 分别检查原会话、单并发 Key、限次 Key 和单并发槽位。`ttl` 在独立环境里分别等到单成员逻辑租期和整个 Key 并发集合的实际过期，再测限次与槽位。两种模式默认都测，`ttl` 最多同时保留八套测试环境约七分钟，按需加 `--board local` 或 `--board redis`。

```sh
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --impact now --report immediate.json
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --impact ttl --report expiry.json
```

`probes` 记录重启至发起请求的时间、派发或拒绝等待时间、客户端状态、上游次数、预占与费用变化。`residual` 是归零检查，未知派发仍占额时实验可正常结束并返回 1。SIGTERM 退出 2 并清理本次容器、匿名卷。强制杀死验证脚本自身或 Docker 服务不可用时无法保证清理。

## 单独重放

报错时复制该行下面的重放命令。`--case` 可重复使用。单测 `claude-resume` 会先实际调用 `claude-tool`，使用客户端收到的工具 ID 和参数续接。每次执行使用新的隔离环境。

```sh
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --case windows-json
python3 -B -m unittest discover -s tools/bench/closed-loop -v
```

## 校验边界

所有容器共享一个仅有回环接口的网络命名空间，不发布端口。网关在空 PG 上完成自身初始化，载入虚构用户、槽位和端点后启动。客户端经 HAProxy 发送请求，禁用代理重试。Anthropic 走托管槽位和直连，OpenAI Responses 走直连和托管 Codex 槽位，Gemini 走原生 `generateContent` 和 `streamGenerateContent`。模拟上游只提供固定协议帧和用量，无需真实凭据、供应商或工作节点。运行结束删除本次创建的容器及匿名卷。

`claude`、`openai`、`codex`、`gemini` 分别有 `tool`、`resume`、`windows` 的 JSON 与 SSE 组合。续接以实际返回的调用 ID 和参数构造第二轮。SSE 使用 HTTP 分块传输，Windows 用例的 `wire` 记录切入中文、emoji 和转义序列的字节位置及实际写出的块长。检查的是分块边界，TCP 可能合并网络包。

1. 上游收到请求后暂缓响应。记录实际调用，读取 PG 已派发预占中的请求 ID、操作 ID，检查所选执行板的占用、状态 Redis 的并发计数及缓存 Redis 的在途记录。
2. 放行响应，校验客户端正文、流事件顺序和终帧、工具结果、路径出站改写和内嵌 JSON 解码。网关内部计数与 Redis 的异步写入共享 5 秒排空预算。`live_pending` 记录计数归零后仍在等待的请求和会话。轮询只读取状态，不重发请求。到期后仍按原条件检查快照中的所有残留。
3. 独立按样本用量和固定单价计算期望值。逐笔比对 PG 使用记录、派发尝试、结算操作 ID 和所有测试密钥的计数及费用变化，核对 Redis 最近记录、执行板状态、剩余占用和托管多轮会话绑定。`retry-veto` 预期 HTTP 500 `api_error`、一次上游、一次失败记录、零结算和零扣费。

耗时包括临时容器创建、网关初始化、逐请求取证与清理。镜像下载和源码编译单独计时。快速档不覆盖真实上游、生产流量、全量故障注入或跨架构发布验收。

## 用旧版校验门禁

先拉取对应版本的正式镜像，再以 `--image ghcr.io/dofastted/vm2api:v2.0.288 --case windows-json` 替换 `--binary ...`。此模式直接运行镜像内的 `kin-gateway`。判定规则对所有版本一致。旧版须因表中指定差异返回 `1`，单纯启动失败不能证明抓住了回归。

| 镜像 | `--case` | 应观察到的差异 |
| --- | --- | --- |
| v2.0.285 | `retry-veto` | 上游已禁止重试，仍派发两次（#5448） |
| v2.0.285 | `claude-short` | 未指定 TTL 的 1000 个缓存写入按 1 小时收费，期望 5 分钟（#5462） |
| v2.0.286 | `unicode-json` | 中文路径触发网关 panic，入口返回 502（#5480） |
| v2.0.286 | `openai-cache` | 30 分钟和 12 小时写入未分别定价（#5468） |
| v2.0.288 | `windows-json` | HTTP 200，内嵌 JSON 的 Windows 反斜杠丢失（#5519） |
| v2.0.289 | 省略该参数 | 快速档全部通过 |
