# P0-7　入站身份与执行链路校验

## 适用范围

两条独立 HTTP 请求可以携带相同的 `x-request-id`。过去普通请求把它同时用作调度重放键，第二次请求可能命中仍在执行的租约。在容量为 2 的节点上，两台网关各持有一条 SSE，向第一台再次提交同一客户端 ID，实测出现过 3 次上游收包。

这次只覆盖 Rust 统一 HTTP 中已安装共享执行位盘或设置了请求次数上限的请求。若客户端提供关联号，响应仍回显已验证的 `x-request-id`，服务端另生成 UUID，在 Rust 响应上以 `x-kin-ingress-id` 返回。查询 PG `request_id` 时应使用后者。未提供关联号时，使用入口已生成的 UUID。旧的 Node 透传响应不加这个头。早期拒绝可能发生在生成入站 ID 之前。

一次入站在重试循环之外确定身份。PG 预留仍使用独立的 `op_id`，同一调度申请的重放语义保持不变。两次独立调用即使内容和客户端关联号相同也必须分别授权。这里只调整身份边界，未启用新的调度策略、跨库事务或异步 PG 预留。

## 如何核验

1. 在两个独立进程中同时持有两条 SSE。重复客户端关联号的第三条请求应已有独立 PG 预留，在前一条释放前不得出站。释放后检查三条请求响应、三个入站 ID、PG 用量、尝试记录、计费、Redis 所有者和本地租约。
2. 逐条核对 Redis 成功授权节点、调度器选中节点和租约、传输层交接、实际收包端点。对每批入站 ID 联查 PG，用不同编号之间的业务关联确认同一请求。校验等待和执行期间没有超额并发。
3. 将网关 middleware 到传输交接拆成 14 个连续区间，逐条检查总时长与分段之和只差微秒取整。另记上游收包、首文本、完整返回和持久化排空。测试中的 `x-test-times` 只在夹具内使用。
4. 在隔离环境运行以下命令。双网关脚本需要 Docker、cli-replay 和仓库的离线报告依赖。PG 和状态 Redis 按脚本配置分别开启同步提交和 AOF always。

```sh
cargo test --locked -p gateway-bin --test e2e_gateway_integration -- request_quota:: --test-threads=1
cargo test --locked -p gateway-bin --test e2e_gateway_integration -- repeated_caller_id --ignored --nocapture
bash scripts/bench-20k/run-dispatch.sh --dual
DISPATCH_BALANCED=1 bash scripts/bench-20k/run-dispatch.sh --dual
bash scripts/bench-20k/run-dispatch.sh --dual-faults
```
