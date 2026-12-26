# P0-9　入站协调保留版

普通请求在 PG 硬额度预留之前仍要完成凭据校验、RPM 计数、并发控制和风险检查。此版本保留以下变化，独立基于 dev。执行位盘与入站身份整合、规则编译复用、定向唤醒和候选排序实验不随本次变更交付。

## Redis RPM

[计数入口](../../../crates/gateway/gateway-store/src/auth/concurrency_rpm.rs)按请求时间提出分钟桶。[Lua](../../../crates/gateway/gateway-store/src/auth/lua.rs)先读取 Redis 时间并核对桶，再判断限额、计数并设置 TTL。脚本已加载且桶一致时，原先两次串行请求合并为一次。错桶明确未写入时最多再试两次，超时不主动重放可能已经执行的写入。只读 peek 合并 TIME 与 GET，错桶时重读正确键。回滚跟随实际计费窗口和后端。

Redis 故障沿用本地 RPM 降级，降级时无法保证跨进程全局 RPM。网络超时后仍可能出现保守多计。PG 硬额度、幂等账务、并发许可和执行位授权协议不变。

## 风险检查

[拒绝门禁](../../../crates/control-plane/vm2-risk/src/gate.rs)先检查设备封禁。精确索引为空时跳过请求指纹生成，未命中且签名索引为空时跳过相似匹配的签名生成。每次读取当前索引，不跨请求记忆空状态。无法判空的存储默认继续检查。独立快照匹配、设备与会话隔离、过期和相似阈值保持原样。

DEBUG 事件区分身份缓存未命中、实际冷刷新、原生检查配置获取、快照扫描、片段和重放。两次进入 Tier 1 时测试单独记录审查阶段，不把后一次读取算入预调度。没有新增客户端计时头。

## 复测边界

在独立 PG 和两个 Redis 测试实例上设置 `VM2API_TEST_PG_URL`、`VM2API_TEST_REDIS_URL`、`VM2API_TEST_REDIS_STATE_URL`，确保 Redis 测试没有提前返回。

```sh
cargo fmt --all -- --check
cargo test --locked --offline -p gateway-store -p gateway-risk -p vm2-risk --lib -- --test-threads=2
cargo clippy --locked --offline -p gateway-store -p gateway-risk -p vm2-risk --all-targets -- -D warnings
```

回归覆盖两个独立 Redis 连接争最后一个 RPM 名额、时钟偏差、无写入 peek、过期和回滚，以及空索引下设备封禁、索引新增后精确及相似匹配立即生效。此前双网关性能对照使用整合工作树，不能直接归因于这个独立提交。
