# P0-7A　统一 Rust 入站身份

基于 `dev 3cc2a61a2`。本阶段只统一业务身份，保留已有 PG 额度、调度授权和结算顺序。

- [统一 HTTP 入口](../../../crates/gateway/gateway-bin/src/proxy/unified_http.rs)区分外部关联与服务端入站。合法的 `x-request-id` 用于响应关联。入站传入的 `x-kin-ingress-id` 被移除。Rust 在入口确定服务端 UUID，同一次入站内部切换节点时沿用该编号。两个相同报文的独立调用仍需分别授权。
- Rust 响应以 `x-kin-ingress-id` 提供服务端查询键。按自定义关联号检索 PG `usage_logs.request_id` 的工具需改用这个响应头。网关前置拦截和 Node 透传可能没有此头。专用图片密钥保留已有编号，WebSocket 每轮生成 `ws_` 加 UUID。
- 无请求次数上限的两个同号 SSE 在旧流未完成时应有两个活跃租约。结束后检查两个独立的用量与尝试记录，租约归零。搜索切换节点应保持同一个内部 ID，Agent Sessions 保留外部回显，慢请求在出站前失败也能按内部编号查日志。Gemini 同会话有其他持有者时必须返回 503，释放后才可正常响应。
- [#4808](https://github.com/dofastted/vm2api/pull/4808) 还包含共享盘和限次请求的全链路验证。两项整合时只在入口确定一次内部 ID，保留跨进程断言，避免在构造 `UnifiedRequestContext` 时再次生成 ID。没有引入定向唤醒或让行策略。

在隔离环境配置 `VM2API_TEST_PG_URL`、`VM2API_TEST_REDIS_URL`、`VM2API_TEST_REDIS_STATE_URL` 后运行以下回归。

```sh
cargo test --locked --offline -p gateway-bin --test e2e_gateway_integration -- --test-threads=2
```
