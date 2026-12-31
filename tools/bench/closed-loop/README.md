# 网关快速闭环验证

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

输出逐请求的 HTTP 状态、上游次数、使用记录数、结算次数、扣费次数和美元金额。退出码 `0` 表示全部通过，`1` 表示出现差异，`2` 表示环境或运行错误。缺失依赖、没有实际执行、环境错误都不能作为通过证据。`--report` 可省略。报告内金额单位是 `0.000000001` 美元，例如 `960000` 代表 `0.000960000` 美元。

## 单独重放

报错时复制该行下面的重放命令。`--case` 可重复使用。单测 `claude-resume` 会先实际调用 `claude-tool`，使用客户端收到的工具 ID 和参数续接。每次执行使用新的隔离环境。

```sh
python3 tools/bench/closed-loop/run.py --binary target/debug/kin-gateway --case windows-json
python3 -B -m unittest discover -s tools/bench/closed-loop -v
```

## 校验边界

所有容器共享一个仅有回环接口的网络命名空间，不发布端口。网关在空 PG 上完成自身初始化，载入虚构用户、槽位和端点后启动。客户端经 HAProxy 发送请求，禁用代理重试。Anthropic 走托管槽位和直连，OpenAI Responses 走直连和托管 Codex 槽位，Gemini 走原生 `generateContent` 和 `streamGenerateContent` 直连。模拟上游只提供固定协议帧和用量，无需真实凭据、供应商或工作节点。运行结束删除本次创建的容器及匿名卷。

1. 上游收到请求后暂缓响应。记录实际调用，读取 PG 已派发预占中的请求 ID、操作 ID，检查状态 Redis 的执行槽、并发计数及缓存 Redis 的在途记录。
2. 放行响应，校验客户端正文、流事件顺序和终帧、工具结果、路径出站改写和内嵌 JSON 解码。网关内部写入队列排空后核对 PG、Redis 和调度状态。轮询只读取状态，不重发请求。
3. 独立按样本用量和固定单价计算期望值。逐笔比对 PG 使用记录、派发尝试、结算操作 ID 和所有测试密钥的计数及费用变化，核对 Redis 最近记录、执行代次、剩余占用和托管多轮会话绑定。`retry-veto` 预期 HTTP 500 `api_error`、一次上游、一次失败记录、零结算和零扣费。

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
