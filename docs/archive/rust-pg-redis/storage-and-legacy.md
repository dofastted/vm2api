# 存储归属与 legacy 分割

[回到进度表](README.md) · [入站与结算](admission.md)

## 两个 043 的历史和升级检查

**当前迁移清单** 保留 dev 的 056 调度器，新增 057 次数预留和 058 代理列。[最新校验 SQL](https://github.com/dofastted/vm2api/blob/923098ba9/migrations/compat/proxy_history.sql) 还会核对历史代理 056。见[最新迁移验证](p0.md#已同步-dev-的迁移历史)。下文首轮 056 仅用于追溯。

[#4645 的修复](https://github.com/dofastted/vm2api/commit/efc1c840e) 保留 dev 编号，将代理变更移至 `056`。两种迁移器在读取账本前共用[校验 SQL](https://github.com/dofastted/vm2api/blob/efc1c840e/migrations/compat/proxy_history.sql)。下文描述原冲突和发布前检查，[实测结果](p0.md)单独记录。

`dev` 的 [043_codex_slot_revision.sql](../../../migrations/043_codex_slot_revision.sql) 新建表，给删除后重新出现的槽位记录保留顺序。[#4645 的 043_proxies_retired_for.sql](https://github.com/dofastted/vm2api/blob/0284fff8c/migrations/043_proxies_retired_for.sql) 给代理表加列。两者都是有效业务变更，但 [Rust 迁移器](../../../crates/control-plane/vm2-store/src/migrations.rs) 按首个下划线之前的前缀识别版本，`schema_migrations.version` 是主键。同目录放两份会被拒绝，已经应用一份的库换上另一份会遇到校验和冲突。仅解决 Git 文本冲突无法合并这两段历史。

合并前由数据库维护者确认每一条升级路径。以下检查只读，应用使用自定义 schema 时须使用相同的搜索路径。

```sql
SELECT version, name, checksum FROM schema_migrations
WHERE version IN ('042','043','044','045','046','047','048','049','055','056','057','058')
ORDER BY version;

SELECT to_regclass('codex_slot_revision') AS slot_revision,
       to_regclass('codex_drain_order') AS drain_order,
       EXISTS (
         SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'proxies' AND column_name = 'retired_for'
       ) AS retired_column;
```

| 起点 | 合入前的工作 | 验收 |
| --- | --- | --- |
| 空库、仅有 dev 的库 | 保留已发布的 dev 迁移和校验和。确认 `056` 为调度器、`058` 为代理，同步嵌入清单 | 首次执行后表、列和索引齐备，第二次无新增，Rust 和回退迁移器读到同一账本 |
| 已执行分支 `043` 的库 | 先核对旧文件名、校验和、实际列和数据，在副本上验证受控的历史对齐步骤，确保两项 DDL 都生效。常规新编号迁移无法绕过启动前校验 | 备份能恢复，旧代理归属不变，槽位删后重建不回退，无重复版本，双向切换通过 |
| 未知校验和或对象缺失 | 暂停切换并核对来源，不删除账本行、不改写历史文件、不关闭校验 | 取得可追溯的升级和恢复记录 |

[构建脚本](../../../crates/control-plane/vm2-store/build.rs) 检查内嵌文件清单与目录一致。`VM2_STORE_MIGRATIONS_DIR` 会替换嵌入集，注册校验和只覆盖指定版本，不能证明外部目录与二进制同步。发布前要比对全量文件名和摘要，并给“外部目录缺少 `055`”补反例。`049` 到 `055` 的缺号本身不说明漏迁移。

## 谁读、谁写、谁负责失效

| 层 | 默认路径 | 一致性和限制 |
| --- | --- | --- |
| PostgreSQL 18 | [网关启动](../../../crates/gateway/gateway-bin/src/main.rs) 在无 Node 或部分 Rust 控制面时先做迁移。控制面 [Store::from_gateway](../../../crates/control-plane/vm2-store/src/lib.rs) 复用网关池 | [配置](../../../crates/gateway/gateway-store/src/config.rs) 优先 `VM2API_DATABASE_URL`、`DATABASE_URL`，也支持主机配置。无 URL 时跳过该迁移步骤，不能据此判定库就绪。驱动显式选 SQLite 会失败 |
| 控制面 L1 | [CacheHub](../../../crates/control-plane/vm2-store/src/cache.rs) 创建独立进程内缓存，用户和设置等有各自 TTL | 与网关双向桥接失效。同名键可能存不同 Rust 类型，不能把控制面命中都算作 Redis 命中 |
| 网关缓存 Redis | [GatewayCache](../../../crates/gateway/gateway-store/src/cache.rs) 与 [订阅监听](../../../crates/gateway/gateway-store/src/cache/listeners.rs) 提供 L2、失效分发和断路恢复 | [Compose](../../../docker-compose.yml) 缓存实例默认 `volatile-lru`，关闭 AOF。订阅中断、重连清空、回填世代需要分别观测，PG 通知不提供持久重放 |
| 网关状态 Redis | 独立实例默认 `noeviction` 并开启 AOF，承载计费暂存、并发和 RPM 等状态 | `VM2API_REDIS_STATE_DISABLED=1` 关闭独立配置，未配置独立实例或 URL 等价时复用主实例。外部 Redis 需核实状态地址。`VM2API_REDIS_DISABLED=1` 禁用两者。全局限额降级见[原子性分析](admission.md) |
| 宿主与进程 | [调度 Engine](../../../crates/scheduler/scheduler-core/src/engine/mod.rs)、[槽位执行](../../../crates/gateway/gateway-bin/src/cp_wire/slotexec.rs)、[代理服务](../../../crates/control-plane/vm2-panel/src/handlers/proxies.rs) | 租约、文件、容器状态和代理池内存副本仍有独立生命周期。优先把期望状态、操作 ID、版本和完成证据落库，实际宿主状态通过核对与补偿收敛 |

`cache_mode` 日志按配置生成。判断 Redis 是否真的生效还要看实例连接、分域命中和回源、超时、断路、失效延迟与恢复后的旧值读数。双实例故障演练应分别中断缓存与状态实例，另测同时不可用和恢复。

[写入权检查器](../../../scripts/ci/check-data-ownership.mjs) 扫描静态表名和部分已知写入构造器，无法覆盖所有动态 SQL、宿主工具和外部服务。8 张只登记 Rust 的表为 `codex_drain_order`、`codex_slot_revision`、`image_billing_holds`、`plugin_runs`、`plugin_slot_states`、`plugins`、`policy_device_cooldowns` 和 `risk_dynamic_rules`。旧库迁移的 49 张表是独立口径，无法用 67 减 49 计算迁移缺失数。

## 分割记录（历史）

下表是删除 `legacy/` 之前那一轮的记录，里面的 `legacy/` 路径现在只在 `legacy-node` 分支上。

| 对象 | 处理 | 验证和保留理由 |
| --- | --- | --- |
| SQLite 离线工具 | 将验收脚本从 `scripts/verify-pg-migration-e2e.mjs` 迁至 [legacy/scripts](https://github.com/dofastted/vm2api/blob/legacy-node/legacy/scripts/verify-pg-migration-e2e.mjs)。连同迁移器、造数器单列为 `sqlite_migration_scripts`，外部直接调用者需更新路径 | [检查器](../../../scripts/ci/check-surfaces.mjs) 拒绝在 `legacy/node/src`、`scripts` 和其余 `legacy/scripts` 的 JS 文件直接引入 SQLite 驱动。此检查只认字面量，测试夹具及部署脚本中的旧库保护仍保留 |
| 死代码 | 删除 [出口检查](https://github.com/dofastted/vm2api/blob/legacy-node/scripts/verify-oauth-egress.mjs) 中不会到达的 SQLite 查询。驱动解析只会返回 postgres 或抛错。删除一直返回空值的 `getDbPath` 及指标调用中无人读取的参数 | [指标采集](https://github.com/dofastted/vm2api/blob/legacy-node/legacy/node/src/lib/db/database-metrics.mjs) 在 PG 上执行。保留显式拒绝 SQLite 和未迁移旧库的启动保护 |
| 易误删的代码 | [sqlite-pool.mjs](https://github.com/dofastted/vm2api/blob/legacy-node/legacy/node/src/lib/db/sqlite-pool.mjs) 实际使用 PG 线程池，去掉单一引擎的冗余模式标志并修正停止函数名。保留冻结模块使用的旧文件名 | [SQL 适配器](https://github.com/dofastted/vm2api/blob/legacy-node/legacy/node/src/lib/db/pg/sql-compat.mjs) 把旧查询转换为 PG 语法，旧模块、回退及测试仍调用它。删除会破坏 PG 读取 |
| Rust 构建 | [网关](../../../crates/gateway/gateway-bin/src/cp_routes/vm_codex.rs) 的随包清单及默认上游地址迁到 [config](../../../config/codex-kernel-updates.json)。新地址在 main 发布前返回 404 时使用内嵌清单。Node 留下迁移时的冻结副本 | 两种架构的构建阶段只复制独立清单。[检查器](../../../scripts/ci/check-contracts.mjs) 拒绝非测试 Rust 跨目录字面量 `include_str!`、`include_bytes!` 引用 `legacy/`。测试金样仍单独保留 |
| 槽位资源 | 两种镜像直接复制 [vm2-slot 自带的两个 seccomp 文件](../../../crates/control-plane/vm2-slot/data/slotdrv)，新布局优先用它们。旧布局下仍能找到原目录 | 两套 JSON 本轮逐字节相同。未改策略内容。运行中容器的历史布局兼容和实际创建仍需镜像测试 |

[镜像构建上下文](../../../.dockerignore) 已排除 SQLite 造数和端到端验收工具。升级脚本仍能在镜像中找到离线迁移器。

## Node 删除进度

1. **业务回退（已删除）**。网关不再启动 Node 子进程，要求走 Node 的旧设置在启动和升级前被拒绝，见[升级说明](../../UPGRADE_NO_NODE.md)。网关里转发到 Node 端口的代码路径已不可达，待清理 Rust 时删除。
2. **镜像与工具（已完成）**。[amd64](../../../Dockerfile) 和 [arm64](../../../deploy/Dockerfile.arm64-control) 最终层不含 Node；`/usr/local/bin/node` 是给旧升级脚本用的 [shell 垫片](../../../scripts/node-shim.sh)，停止支持从 v2.0.253 及更早版本直接升级后删除。构建和 CI 阶段仍用 Node（Web 构建、[fetch-payload](../../../scripts/fetch-payload.mjs) 和契约检查）。槽内 CLI 独立计数。
3. **SQLite 升级（已完成）**。主线不带迁移器。[安装替换脚本](../../../deploy/replace-db-to-pg.sh)只做状态查看和回滚，任何迁移调用都在停服前打印两步命令后退出，主人定的路径是先升到 v2.0.251 完成 PostgreSQL 迁移再升级。`--keep-sqlite` 固定旧版本。
4. **源码（已删除）**。`legacy/` 整个目录从 `dev` 删除，旧代码在 `legacy-node` 分支。[写入权合同](../../../contracts/data-ownership.json)和[表面登记表](../../../contracts/surfaces.json)只剩 Rust。
