# P0 故障恢复、跨网关接管与次数额度

接续 [集中修正](p0-closure.md)。工作树 `feat/p10-board-match` 基线 `5f932225f0be0fc16ea8077239118f9cdf7e1181`，包含上一轮尚未提交的改动。仅处理 P0。账本以 PostgreSQL 为准，执行位仍由 Redis 授权。

## 发生中断时的接管规则

| 可观察证据 | 另一网关能执行的动作 | 保护条件 |
| --- | --- | --- |
| PG 已预留，尚无派发意图 | 取回过期准备记录，每批最多 64 条 | 30 秒仅作用于未获派发许可的阶段。原网关必须按密钥、操作号、实例和未过期条件更新成功并同步提交，才可进入调度 |
| PG 已记录派发意图，尚无终态 | 继续占额，保留入站和调度 ID 供核对 | 派发意图在调度之前，不代表出站、上游收包或返回。旧版未知记录同样不得按年龄退款 |
| 已提交计费数据，扣次事务失败或网关退出 | 任一网关可重新执行原操作，不发送新的推理 | 每 5 秒检查一次，最多 32 条。PG 行锁跳过已锁项，重试领取有效 15 秒。原操作号、密钥和首笔持久数据不可替换，消费预留与计费账本、计数同事务 |
| 已提交扣次，客户端或网关未收到确认 | 重放同一计费操作无第二次扣款 | 已消费或释放的操作不能重新入账。相同客户端关联号不会被视作同一次入站 |
| Redis 上一次释放连续失败 | 将明确要求释放的完整持有者和节点写入 PG。其他网关限批领取，以原代次和完整随机凭据重放 | 校验通过且旧所有者已不存在也可确认。代次不符不删除，旧消息不能移除新占位 |

PG 迁移 [063](../../migrations/063_request_recovery.sql) 是新增文件。本地集成分支到 059，开发期间本地 `origin/dev` 更新至 `f4212fb8b`，062 已由 Gemini 测试迁移占用。本轮未发布草稿从 062 改为 063，SQL 内容相同。未重写已发布迁移或线上账本。升级要先有新结构，再让共享密钥的所有调度进程使用新逻辑。旧实例仍能绕过新派发检查，数据库写保护无法阻止旧二进制先向上游发请求。

## 一致性与代价

- 真实 PG 存储对非内部、标准密钥执行预留，即便鉴权缓存仍标记为无限。预留前按密钥加行锁，变更正额度和增加已用次数时，PG 同时检查存量占额。收紧上限小于已用和已占之和时拒绝更新。图片专用额度和内部合成身份不变。
- 执行位盘对可解析的服务端调度 UUID 建立同一哈希槽内的活跃所有者索引。授权与写入索引使用同一 Lua 脚本，跨节点冲突时在命令时限内等释放通知再尝试。释放时完整随机所有者一致才移除索引。无 UUID 的旧调用仍只有节点容量与所有者保护。启动 live、flex 的默认行为未改。
- 预留和派发许可分两次提交。终态在首次进入 PG 计费提交路径时先写入独立事务。数据库可用时增加了同步提交与连接池压力，不能预设调度长尾会下降。未扩大池、容量、等待上限或降低内存保护线。
- 后台接管需要同一 PG 数据库与同一 Redis 执行位命名空间。Redis 和 PG 无跨库事务。进程在终态尚在内存时退出、实际释放意图尚未写入 PG 时退出、或 PG 与 Redis 同时不可用，仍可能留下待核对记录。不能凭心跳超时证明外部副作用已经结束，也不自动重新执行上游请求。

## 只读核查

以下聚合分别查看未授权、未知终态、待重放和旧版账本，不导出正文、密钥或持有者凭据。

```sql
SELECT count(*) FILTER (WHERE prepare_until IS NOT NULL) AS preparing,
       count(*) FILTER (WHERE dispatch_intent_at IS NOT NULL AND terminal_delta IS NULL) AS unknown,
       count(*) FILTER (WHERE terminal_delta IS NOT NULL) AS pending_billing,
       count(*) FILTER (WHERE owner_id IS NULL AND terminal_delta IS NULL) AS legacy,
       min(reserved_at) AS oldest
FROM request_quota_holds;
SELECT count(*) AS pending_release, min(retry_at) AS next_retry FROM execution_release_retries;
```

## 隔离 PG 和 Redis 验证

WSL 使用已安装的 Rust 1.98、PG 18.7 和 Redis 8。仅使用原合成实验的回环网络，PG 开启 fsync 和同步提交，状态 Redis 开启 AOF always 与 noeviction。原始记录目录 `p0-recovery-1797969174030`，WSL 子目录 `rc1797969486436`。所有 Cargo 命令带 `--locked --offline -j 1`，测试程序在没有外网路由的容器中执行，沿用保留测试 schema 的隔离副本。

1. `store-tests.log` 中 11 项 PG 与计费测试、4 项真实 Redis 准入测试通过。覆盖并发争最后一份额度、取消、旧操作回放、事务失败、过期准备记录与旧版记录区分、无限转限次、旧写入越额、跨实例接管、Redis 失效提示、单范围与双范围、跨分钟退款和续租。
2. `process-final.log` 使用额外的 Rust 子进程和独立 PG 连接。人为阻止扣次事务提交，确认终态已独立持久化，子进程以 42 退出，跳过析构。父进程解除测试约束，推进重试时间，接管一次后再接管为 0。PG 只记 73 输入 token、1 次请求，另一条无终态预留仍在并阻止再次准入。测试直接调用接管逻辑，未测后台定时器的真实恢复时长。
3. `migration063.log` 验证原始 059 合成空库升级。`mixed.log` 验证相同空库按顺序应用本地 `f4212fb8b` 的 060、061、062，随后应用本轮 063。两个触发器同时存在。仅在独立数据库内执行 SQL，未测试线上数据或真实混合版本切换。先前测试使用 062 草稿的独立库，脚本正文的 SHA-256 与最终 063 相同，为 `328fc6d97780591125ec6bcb6aa39f24a7e308a5486c03b3b237278e655b02be`。
4. 首次网关测试编译因副本缺少 `integration-guard-golden.json` 退出。补入 SHA-256 与工作树一致的既有夹具。新增的两个隔离测试首次因测试地址断言中的主机字符串错误被拦截，修正为严格的本地回环地址。首轮错误与修正日志均保留。

主要构建命令如下。测试运行需要专用 PG 数据库、带 063 表结构的执行位测试库和空白 Redis 命名空间。未配置连接时部分普通测试会提前返回，本轮已核对真实创建的测试 schema 和 Redis 服务。

```sh
export CARGO_NET_OFFLINE=true RUSTUP_AUTO_INSTALL=0 CARGO_INCREMENTAL=0
cargo test --locked --offline -j 1 -p gateway-store --lib --no-run
cargo test --locked --offline -j 1 -p gateway-bin --lib --no-run
cargo build --locked --offline -j 1 -p gateway-bin --bin kin-gateway
```
