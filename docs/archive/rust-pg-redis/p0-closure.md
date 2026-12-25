# P0 集中修正与验收边界

接续 [P0-16](p16-integrated.md) 和 [普通次数额度](p0.md)。本次基于 `feat/p10-board-match` 的本地集成工作树，HEAD 为 `5f932225f0be0fc16ea8077239118f9cdf7e1181`，包括既有未提交改动。只推进 P0。此前 P0-16 的 53 项测试和 WSL 构建哈希不能代表这版。

## 同一条请求经过哪些边界

1. Rust 在入口分配内部 ID，客户端关联 ID 可重复。Google 原生 Interactions 也剥离传入的 `x-kin-ingress-id`，回传内部 ID，保留公开关联头。调度请求 ID 有可能不同，按映射关联。
2. 原先仅对双并发限制合并的 Redis 准入，现在也支持 RPM 加单独密钥或单独用户并发。一次 Lua 按服务端分钟选桶，申请配置的范围，返回临时额度提示。并发满时保留有界等待。超时未知结果不得盲目重扣。准入许可和执行位各有自己的所有者。
3. 普通有限次密钥在调度前向 PG 申请一次预留。Agent Sessions、原生 Google、Codex 搜索和两条图片路径复用同一个条件和请求级计费句柄，重试和流尾沿用该句柄。保留合成内部身份及图片专用额度的分流。耗尽或存储不可用时不派发。统一入口预留失败走既有日志开关，记录拦截和零次尝试，不覆盖所有鉴权前错误。
4. 选位和优先级仍由 Rust 决定，Redis 授权后才允许调度交接。执行位所有者包含可解析的调度 UUID 和每次尝试的新随机串，不能只凭请求号释放。非 UUID 保持随机串。重定向和抑制探测日志携带请求号。释放仍校验完整所有者和代次，没有增设第二份授权，live 和 flex 保持默认关闭。
5. 调度交接、上游收包、首字节、首正文、流终态、释放和 PG 落账分开核对。Agent SSE 无终态即 EOF 按中断记录，明确成功但零 token 的有限次请求仍扣一次。Codex 图片流按有界 SSE 帧检查完成事件、非空图片或 URL 及错误。HTTP 200、保活、局部图片和单独的 `[DONE]` 均不足以证明成功。响应头已发出时内部错误状态无法改写线上 HTTP 头。
6. 延用 PG 行锁、预留操作 ID 和幂等消费。未认领句柄由既有释放逻辑处理。Redis 只协调，不能凭缓存放行 PG 硬额度。没有新增迁移或改动容量、阈值。

## 尚未闭环

- 需要真实隔离 PG 复核跨路由抢末次额度、取消退款、迟到结算和重复回放。混用旧网关及无限改有限后的旧鉴权缓存仍有绕开预留的风险。
- 所有者只在 Redis 状态尚存时帮助核对。它不构成持久派发凭据。强杀后未知上游结果、持久终态重试和跨节点接管仍有缺口。不得按等待时长直接退款或重新派发。
- [Web 设置](p16-settings.md)现有回归覆盖保存和加载，未在两台运行网关上验证同时更新。未做线上改动。

## P1 盘点

| 原计划 | 剩余工作 | 当前状态 |
| --- | --- | --- |
| P1-1 面板与存储 | 同数据、同池复测密钥热读与风险聚合，拆借池、SQL、投影及压缩 | 有历史基线，待复测 |
| P1-2 列表并发与失效 | Gemini、VM、代理和集成列表并发冷读合并、写入隔离、失效防旧值覆盖、权限与分页 | 部分保护已有，待集成 |
| P1-3 缓存与协调 | 区分读缓存和状态键，核验失效链、双 Redis、单 Redis、无 Redis 与断线恢复下的额度 | 策略与矩阵待完成 |

三项均未整体验收，本轮没有进入 P1。

## 一次验收，不在每个补丁后回放

[窗口工具](../../../tools/bench/perf/replay-window/README.md)新增 `--functional-pair --no-wait`。只看一次当时的资源和占用，冲突时退出 73。抢锁未成功也不重试。取得预留后仍按原守卫和 1490 秒上限执行原两组，已接纳的请求独立排空。该参数不适用于性能 A/B。

WSL 于 2026-12-22 19:46:56 UTC 的一次只读采样见 `host-probe.log`。MemAvailable 4410 MiB，起测线 12950 MiB，交换空间剩余 0 MiB，内存 full PSI avg10 为 73.67，I/O full 为 31.98。有 4 个 rustc 进程，快照不能证明各自窗口内的 CPU 增量或来源。未占锁、停进程、启动回放或等待。两段均发送 0 条，不能报告成功率或性能变化。

最终验收需在原隔离环境用新源码离线构建一次，核验同一二进制和夹具。先跑隔离 PG 和 Redis 回归，再在新隔离目录调用 `python3 -Bu reserve_window.py --functional-pair --no-wait`。

| 负载 | 通过条件 |
| --- | --- |
| 短突发 | 准备 100 条，6 秒内计划 500 条，单条持位 2 秒。按实际发送、同窗调度交接、终态、唯一授权、扣次分别对账。不把到达 5000 RPM 当作出站能力。 |
| 长流 | 两个网关、400 个端点各 5 位、每网关 PG 池 4。预热 5 分钟，正式 10 分钟按发送分钟各 500/500 最终成功。核对 300 秒双范围续租、无漏单和重复授权、最终释放及 PG 仅结算一次。 |
| 计时 | 分别报告完整入站至调度交接的 p95/p99、准入等待、排队匹配、PG 等待、首字节、首正文、最终返回和结算积压。按自然分钟另计出站量与完成量。 |

任一正确性失败、资源触线或证据不全时保留现场，不补发、不把已发子集当作整体验收。只有取得同条件对照才能归因性能变化。

## 本轮离线验证

在 Mac 已安装的 Rust 1.98、Python 3.13 和本机隔离 Redis 上，采用单任务编译。测试只用合成数据、进程内模拟上游和回环地址。没有可用的本机 PG 服务端。本轮执行的 Rust 用例去重后 22 项通过，另有 12 项窗口工具测试通过。

| 项目 | 通过 | 日志 |
| --- | ---: | --- |
| 单范围、双范围 Redis 准入，跨分钟退款，续租和过期替换保护 | 4 | `redis-store.log` |
| 执行位竞争与取消、所有者、图片证据和 Agent 流式计费 | 14 | `lib-final.log` |
| 默认忽略的批量释放重放与旧代次隔离，在单独 Redis 补跑 | 1 | `redis-board.log` |
| 搜索、统一入口和 Google 路由模拟，含慢结算、拒绝前无派发、重复公开 ID | 3 | `routes-final-e2e.log` 前两项、`google-final.log` |
| 单次抢锁与窗口审核模拟 | 12 | `window-final.log` |

Google 用例最初错误地要求聚合 JSON 返回流式透传才带的 `x-vm2api-request-id`，失败保留在 `routes-final-e2e.log`。随后按原合同分别断言 JSON 不带该头、流式返回公开 ID，两条路径都检查内部入站 ID。Mac 构建有 `rust-objcopy` 找不到 libLLVM 的调试信息剥离警告和链接器展开表大小警告，构建退出 0，相关测试二进制实际执行通过。`rustfmt --check` 和 `git diff --check` 通过。

主要命令如下。`route_final.py` 和 `redis_test.py` 为本地证据目录内的测试启动器，须使用本次编出的可执行文件。Redis 用例各自创建隔离实例，启用 AOF always 和 noeviction，不连接现有数据库。

```sh
export CARGO_NET_OFFLINE=true RUSTUP_AUTO_INSTALL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test --locked --offline -j 1 -p gateway-store --lib --no-run
cargo test --locked --offline -j 1 -p gateway-bin --lib --test e2e_gateway_integration --test google_ai_plan_e2e --no-run
(cd scripts/perf/replay-window && python3.13 -B -m unittest -v test_reservation test_verify_window)
```

原始记录目录 `cli-replay-p0-code-closure-1797967731304`。`before/`、`after/` 和 `p0-closure.patch` 只跟踪本轮局部增量，不含全部前置工作。搜索测试文件的起点从工作树前段及 HEAD 后段重建，SHA-256 与改动前 WSL 隔离副本一致。`SHA256SUMS` 覆盖日志、增量与脚本，另存测试构建目录。
