# vm2-admission：与 Node（2.0.148.2）的已登记差异

按用户 12-10 决定（plan.md §6.1 U1）：Node 缺陷可直接修，逐条登记；等价性测试把这里列的当作「允许差异」，其余必须逐字段一致（`tests/*_golden.rs`）。

本包**没有改动任何判定结论**：分类、签名校验、策略、按池覆盖、屏蔽客户端、错误体都与 Node 逐字段一致。下表只列实现方式不同、但对外结论相同或按设计删掉的部分。

| # | Node 位置 | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| D1 | `identity/client-admission-relay.mjs:23,44-50` | nonce 存在一个按插入顺序的 `Map`，单线程事件循环里「查重 → 计数 → 插入」天然原子 | `RelayVerifier`：`VecDeque`（插入顺序 + 到期时间）+ `HashSet`，整段校验后半（清过期 → 查重 → 容量 → 插入）在一把 `parking_lot::Mutex` 下完成；清理顺序、`expiry >= now` 保留、65 536 上限、满了拒绝（`capacity`）不提前淘汰，与 Node 相同 | 多线程下同一 nonce 只能被接受一次（两个线程同时验同一签名时 Node 不存在这个问题） |
| D2 | `client-admission-relay.mjs:4,13-20` `recordAdmissionBody` / `requestBodyDigest` | 原始请求体摘要挂在 `WeakMap<req>` 上，没读过 body 的请求取不到（`digest` 拒绝） | 调用方在读完原始字节后自己算 `relay::body_digest(bytes)`，以 `RelayRequest.body_digest: Option<&str>` 传入；`None` 同样回 `digest` | 没有 req 对象；数据面读 body 时算一次（摘要同时给 400 重放键用，同 Node） |
| D3 | `client-admission-relay.mjs:24` | 每次校验读 `process.env.VM2_CLIENT_ADMISSION_SECRET` | `relay::secret_from_env()` 给调用方在启动时读一次（`OsString` 按 UTF-8 宽松解码，同 Node 读 env）；`verify` 接收 secret 字节 | env 运行中不变；改 secret 本来就要求两端重启（docs/CLIENT_ADMISSION.md） |
| D4 | `admin/key-scope.mjs:321-350` `poolClientPolicyFromRequest` | 每请求一次 `SELECT claude_client_policy FROM vm_pools WHERE id = ?`（同步 PG），结果记在 req 上 | `PoolPolicySource` trait，实现为内存快照 `PoolPolicySnapshot`（store 层装载、整体原子替换）；取值规则（master 不覆盖、`pool_[a-f0-9]{8}` 才查、三值外忽略）相同 | 架构 §6（热路径不连库，快照读）；PG 用例 `pool_snapshot_from_postgres` 验证从真表装载后结论不变 |
| D5 | `protocol/handle-protocol.mjs:1867` `isHealthShape(...)` | 受限请求若是健康探测形状（含 CLI 横幅账号测试、`ping`），即使客户端已放行也回 403 | 本包不重写 `isHealthShape`，`MessagesAdmission::claude_code_only_rejection(request_id, health_shape)` 由调用方传入结果；判定所需的 `officialTraffic` 由本包 `system::official_traffic()` 给出（已对拍） | 上游 Rust 已有 `gateway-proto::health_probe::is_health_shape`；e2e 黄金样例里记录了 Node 的 `health_shape` 值（264 例为真），集成时须用同一实现对拍 |
| D6 | `protocol/handle-protocol.mjs:1836`、`user-count-tokens.mjs:495` | 受限且请求带 OpenAI 格式入口（`openai.chat`/`openai.responses`）时一律 403 | 不实现：只有 `/v1/messages` 与 `/v1/messages/count_tokens` | 用户 12-10 决定（§6.1）：OpenAI 格式入口去掉 |
| D7 | `identity/crs-persona.mjs:1108` `looksLikeAgentPrompt` | 先与 2.1.241 官方 agent 提示词、扩展文本做全等比较，再做三条模式匹配 | 只做三条模式匹配 | 两段全等文本本身分别命中第 2、3 条模式（已用 Node 核对），结论不变，省去嵌入 10KB 提示词 |

## 拿不准、需要主会话或用户决定的地方（未改，照 Node）

- **特征识别不是程序鉴真**（docs/CLIENT_ADMISSION.md 已写明）：完整复制官方请求头 + 计费行 + `metadata.user_id` + 会话头的第三方仍会被认作官方客户端；`desktop_probe` 只回本地 OK，不会推理。要防就开 `claude_require_trusted_relay`。
- **count_tokens 没有面板诊断豁免**（user-count-tokens.mjs:492-498）：master key + `x-kin-vm` 的 count_tokens 在受限策略下照样被拦（e2e 例 `count:third_party:code:master_pinned`）。Messages 有豁免。照 Node。
- **一个签名在 Messages 和 count_tokens 共用同一 nonce 表**：同一 nonce 先在一边用过，另一边回 `replay`。照 Node（进程级单例）。
- **签名有效但类别是 `omp` 而策略只到 `claude_code`**：拒绝，且不会退回特征识别（防止降级）；Sub2 与 vm2 策略不一致时会出现。照 Node。
- **池策略覆盖整个策略值，不覆盖 `claude_require_trusted_relay`**：池设 `off` 时，即使全局要求受信入口也全部放行（不验签名、不消耗 nonce）。照 Node。
