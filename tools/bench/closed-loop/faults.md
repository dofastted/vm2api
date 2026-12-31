# 完整档的预期与注入证据

客户端经 HAProxy 请求一次。除明确写出换槽的用例外，关闭重复派发或只使用一个槽位。一次正常回答指 HTTP 200、正文和终帧准确、一次上游、一次 PG 使用记录、一次对应预占的结算及一次密钥扣费。Claude 普通样本输入 120、输出 40，费用为 0.000960 美元。每项结束均检查预占、执行槽、会话锁和排队残留。无法证实注入时报告环境错误。恢复探针是另一个有独立账目的请求。

| 用例 | 在什么位置注入及如何证明 | 客户端、派发和账目预期 |
| --- | --- | --- |
| `same-session` | 首请求占住会话，第二个同会话请求已预占且未派发 | 串行输出，两次正常回答，同槽，粘性命中递增 |
| `slot-queue` | 唯一执行槽被首请求占住，另一会话实际进入本地队列或持有共享排队票据 | 等待后两次正常回答，先后释放 |
| `queue-cancel` | 证明排队后关闭第二条连接，在首请求放行前核对队列或票据清零 | 首请求正常。取消者无响应、零上游、零结算、零扣费 |
| `upstream-429`、`upstream-503` | 首槽返回指定 HTTP 错误，无用量，允许换槽。检查上游序列与 PG 尝试 | 客户端 200，两次派发到不同槽，只有一次成功推理和一次正常结算 |
| `stream-drop` | 下游收到首段后，上游关闭未结束的分块流 | 200 后 EOF，首段可见，无伪造终帧。一次上游，按已见 120 输入、1 输出结算 0.000375 美元，一条 incomplete 记录 |
| `client-cancel` | 客户端收到首段后关闭流，在上游观察断连 | 客户端只见 200 和首段，内部 499，单次派发，按 120 输入、1 输出结算 0.000375 美元 |
| `pg-pause` | 请求前暂停独立 PG 容器，核对暂停标记、在途请求和零上游，再解除 | 短暂停顿不跨预算，恢复后一次正常回答 |
| `pg-disconnect` | 上游在途时断开本次网关到临时 PG 的现有连接，核实原连接消失 | 已派发请求不得重发，恢复后一次正常回答和一次结算 |
| `slow-disk` | 只延迟本次测试 PG 的 WAL `fsync`，取阻塞时间及同步提交等待证据 | 短停写期间不能提前派发，解除后一次正常回答。503、429、超时均单独报告 |
| `redis-disconnect` | 上游在途，断开两库已有客户端连接，确认连接 ID 消失 | 已派发请求正常回答一次，不能重复执行。恢复后两库与 PG 一致 |
| `kill-gateway` | 已有派发意图、上游收到请求但尚未发任何响应时 SIGKILL，核对退出信号和重启 | 入口 502，一次上游，零结算零扣费，不自动重发。没有终态时应保留原预占等待核对。按发布要求另列未归零差异，不把未知状态算通过 |
| `blue-green` | 一条请求停在旧实例，检查 standby → leader、leader → draining 和切换后新实例接入 | 旧请求完成，新请求由新实例接收，各一次正常回答 |
| `config-change` | 已派发后改请求密钥的额度上限，独立查询确认生效，随后发第二个请求 | 在途回答按原许可结算一次，新请求 429 `api_key_quota_exhausted`，零上游、零扣费 |

## 依据和不确定点

- `crates/gateway/gateway-bin/src/wiring.rs` 的 `open_with_handover` 在环境变量缺省时使用进程内执行板。快速档默认 `local`，完整档和镜像档默认依次跑两种模式。`local` 通过 `/internal/v1/gateway/stats` 读取租约和会话门，通过 `/api/panel/pool/stream` 的 `seats` 帧读取全局队列、节点等待数、在途数及有效并发上限。`scheduler-core/src/engine/live_snapshot.rs` 汇总池队列和节点等待者，`gateway-bin/src/cp_wire/p10live.rs` 将其投影到面板。仅有计数为空或上游没有收到第二条请求不能证明排队。
- `local` 同会话时有一个会话门和一个节点等待者，全局池队列为零。不同会话争用容量 1 的槽时，全局队列和节点等待者均为 1。排队取消必须在原槽仍占用时看到两项归零，且只剩首条预占。结束后租约、在途、会话门、等待者及池队列全部为零。拿不到真实观测时退出 2。`redis` 要求对应的执行代次、所有者和槽位记录，争用时检查下述两种票据。
- `crates/scheduler/scheduler-core/src/session_gate.rs` 的 `acquire_for_parent` 持有者释放后才唤醒等待者。`engine/acquire.rs` 的 `plan_and_reserve_holding_gate` 持锁等待执行槽。`crates/gateway/gateway-bin/src/execution/queue.rs` 的 `SYNC` 把排队项写入 `queue:n:` 和 `queue:t:`。进程序号和心跳不代表排队者。
- `crates/gateway/gateway-upstream/src/unified.rs` 的 `reserve_for_dispatch` 在尝试外预占一次，失败分为额度耗尽 429 和预占不可用 503。`gateway-store/src/auth/request_quota.rs` 先持久化派发意图，回收器只自动处理准备超时及已有终态的条目。`migrations/063_request_recovery.sql` 允许已准入的工作在限额变更后结算。没有终态的崩溃请求不能凭空推断费用。
- `gateway-upstream/src/unified/stream_tasks.rs` 的 `truncated_stream_error` 对 Anthropic 中途断流保留 EOF，`record_usage_and_billing_standalone` 使用已观测计数，`lifecycle.rs` 的 `enqueue_client_cancelled_usage_log` 写内部 499。见 [协议说明](../../../docs/PROTOCOL.md) 和 [蓝绿交接](../../../docs/BLUEGREEN.md)。`unified/tests/failover_and_routing.rs` 覆盖已提交后禁止换槽、未提交前允许换槽。
- 短停顿及连接重建后的成功是本套测试的验收目标，代码不保证任意时长均能成功。排队取消是否另写未提交的诊断记录不作强假设，但不得出现已派发尝试或任何费用。崩溃后的自动清理时限也没有承诺。报告分别给出观察到的记录和残留。
- [P0 恢复约定](../../../docs/archive/rust-pg-redis/p0-recovery.md)规定已记录派发意图但没有终态时继续占额，禁止按年龄退款。`kill-gateway` 同时检查该约定与独立的归零要求，保留红项。未知费用、执行位和 Key 并发应分别核查。`gateway-store/src/auth.rs` 的默认并发租期为 300 秒，`auth/lua.rs` 按 Redis 时间和有序集合成员分数清理，集合本身另有过期余量。`log_sink.rs` 的会话观测键具有 3600 秒 TTL，不能据此推断会话锁会阻塞一小时。
