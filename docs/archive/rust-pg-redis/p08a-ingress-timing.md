# P0-8A　入站至 PG 预留的计时

本阶段只增加观测，基于 `dev 51c81ff01`。保持请求身份、额度预留和结算、执行位授权、队列与释放策略不变。无须启用执行位匹配实验。生产路径只提供 DEBUG 事件，响应中的详细计时头由双网关测试中间件注入。

## 各段边界

- `pre_pg` 从 [Rust 网关测试中间件](../../../crates/gateway/gateway-bin/tests/e2e_gateway/dispatch/dual.rs)开始，截止[次数预留](../../../crates/gateway/gateway-store/src/auth/request_quota.rs)向 PG 连接池申请连接之前。鉴权等更早的步骤仍可能访问 PG。
- `to_unified` 覆盖路由、凭据、读体、解码、认证、RPM、并发许可及上下文构造。`credential_lookup` 单独累计路由前调用认证存储的耗时。后续 `auth` 可以复用凭据。`parse` 包括协议、模型和会话解析。`gates` 包含在途登记与[预调度门禁](../../../crates/gateway/gateway-risk/src/pre_dispatch.rs)，细分为准备、客户端和配置、身份封禁、拒绝与重放、硬规则、分类及返回。`policy` 到次数预留入口，`redis_hint` 包含满额提示查询。
- `pg` 包含取连接、准备、锁查询、条件写入、提交及回到调用方。锁查询含网络往返和执行。`before_match` 记录完成预留到调度开始。`handoff` 记录网关入站到 Rust 交给上游传输层，`wire`、`text_sse`、`end_sse` 分别记录客户端发起到模拟上游收到、首个文本增量、客户端读完。
- [离线报表](../../../tools/bench/bench-20k/dispatch-report.mjs)逐请求校验分段之和，仅允许微秒截断误差。`sse_*` 为各自 p50/p95/p99。`pre_pg_tail_*`、`handoff_tail_*` 分别取对应指标最慢的 5% 流式请求，再对同一批请求求各段平均值，单位 ms。分位数不能直接相加。旧样本不含这些埋点时留空。

## 复现

在仓库根目录使用可访问 Docker 的 Linux 主机，配置 Cargo 工具链、cli-replay 与 bench-20k 依赖。脚本使用专属 PG 和两套 Redis 容器。

```sh
DISPATCH_BALANCED=0 bash scripts/bench-20k/run-dispatch.sh --dual
DISPATCH_BALANCED=1 bash scripts/bench-20k/run-dispatch.sh --dual
```

两轮分别使用 3∶1 和 1∶1 入口分流。脚本会生成每轮结果和汇总。测试上游是回显服务，指标反映本机调度与执行路径。其他分支的性能数字不能直接视为本分支的实测值。
