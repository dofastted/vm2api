# P16 · Web 设置到执行位等待

Gemini 页面允许把分片排队长度设为 0。原先保存和回显均为 0，调度虚拟池却把它抬到 1。现在 `VirtualCfg` 保留 0，容量队列的 `try_acquire_counter` 会直接拒绝入队，空闲执行位仍可正常使用。PG 回退加载虚拟池时也保留解析出的 `queue_max` 和 `queue_wait_ms`。独立会话队列和切换队列沿用原规则。

## 配置读取

Web 的 `features/settings` 下，`pool-pane.tsx` 与 `gemini-config-pane.tsx` 修改草稿，`routing-draft.ts` 生成变更，`queries.ts` PUT 到 `/api/panel/routing`。`index.tsx` 在保存成功后使查询失效，通过同一路径 GET 回显。`vm2-panel/src/routing/mod.rs` 校验、合并并持久化，`cp_wire/hot.rs` 的 `scheduler_reload` 通知重读。

Rust 默认拓扑由 `gateway-bin/src/wiring.rs` 的 `RustTopologyController` 从本机 `runtime_view.routing()` 读取，经过 `list_vms`、`build_config_snapshot` 和 `sync_config` 生效。每台网关独立检查版本。两个进程需要都能读到更新后的 routing.json，Redis 共享执行位不会分发配置。PG 回退仅在非 Rust 拓扑且控制面还未接管时使用。

| 范围 | 容量队列 |
| --- | --- |
| Claude、API、混合虚拟池 | `pool.queue_max`，等待优先 `pool.fallback_wait_timeout_ms`，再取旧 `pool.queue_timeout_ms`。未配置时原始快照默认 50、15000 ms。面板归一化默认 50、30000 ms，保存后按显式值生效。 |
| Codex 虚拟池 | 使用全局队长，等待优先 `codex.pool.queue_timeout_ms`、`codex.pool.fallback_wait_timeout_ms`，再继承全局。 |
| Gemini 虚拟池 | `gemini.pool.max_queue`、`queue_timeout_ms` 分别覆盖全局，缺项继承。队长 0 关闭容量排队。 |
| 自定义池 | 使用池自己的 `queue_max` 和 `queue_wait_ms`，等待 0 关闭容量排队。 |

共享执行位路径在 `scheduler-core/src/engine/acquire.rs` 按起始池限制本进程排队深度，等待受请求截止时间约束。`no_queue` 或等待 0 跳过排队。请求能否占用执行位仍由节点并发、当前有效容量和外部占用共同约束。

## 并发和会话

Claude 分档并发通过 tier hooks 同步到未锁定实例，Codex 从 `codex.quota.max_concurrency` 解析实例继承值，Gemini 从 `gemini.pool.max_concurrency_per_account` 读取账号默认并发。实例覆盖与内核容量逻辑保留。`inference.session_slots`、`pool.max_primary_sessions` 和 `pool.max_subagents_per_session` 限制会话，不能替代执行位并发。

现有 Web Settings 没有独立的 API 端点执行位设置。`vm2-schedcfg/src/api.rs` 在端点缺少 `max_concurrency` 时默认 20。压测的每端点 5 位来自 gateway5 测试构建。未更改这两个值。

## 验证边界

Web 侧离线 Vitest 覆盖保存请求、禁排和会话字段隔离，负责该项的 Agent 报告两个文件共 56 项通过。使用相邻工作树已有依赖，package.json 和 pnpm-lock.yaml 已比对一致。WSL Rust 回归以 `settings_capacity` 为过滤词，vm2-panel 写入后重新加载和 vm2-schedcfg 虚拟池反序列化各 1 项通过，日志见 P0-16 归档的 `tests16.log`。未在双网关运行中修改或广播 Web 配置。
