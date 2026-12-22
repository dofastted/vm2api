# 存储归属与 legacy 分割

[回到进度表](README.md) · [入站与结算](admission.md)

## 两个 043 的历史和升级检查

**当前迁移清单** 保留 dev 的 056 调度器，新增 057 次数预留和 058 代理列。[最新校验 SQL](https://github.com/dofastted/vm2api/blob/923098ba9/migrations/compat/proxy_history.sql) 还会核对历史代理 056。见[最新迁移验证](p0.md#已同步-dev-的迁移历史)。下文首轮 056 仅用于追溯。

[#4645 的修复](https://github.com/dofastted/vm2api/commit/efc1c840e) 保留 dev 编号，将代理变更移至 `056`。两种迁移器在读取账本前共用[校验 SQL](https://github.com/dofastted/vm2api/blob/efc1c840e/migrations/compat/proxy_history.sql)。下文描述原冲突和发布前检查，[实测结果](p0.md)单独记录。

`dev` 的 [043_codex_slot_revision.sql](../../migrations/043_codex_slot_revision.sql) 新建表，给删除后重新出现的槽位记录保留顺序。[#4645 的 043_proxies_retired_for.sql](https://github.com/dofastted/vm2api/blob/0284fff8c/migrations/043_proxies_retired_for.sql) 给代理表加列。两者都是有效业务变更，但 [Rust 迁移器](../../crates/control-plane/vm2-store/src/migrations.rs) 按首个下划线之前的前缀识别版本，`schema_migrations.version` 是主键。同目录放两份会被拒绝，已经应用一份的库换上另一份会遇到校验和冲突。仅解决 Git 文本冲突无法合并这两段历史。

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

[构建脚本](../../crates/control-plane/vm2-store/build.rs) 检查内嵌文件清单与目录一致。`VM2_STORE_MIGRATIONS_DIR` 会替换嵌入集，注册校验和只覆盖指定版本，不能证明外部目录与二进制同步。发布前要比对全量文件名和摘要，并给“外部目录缺少 `055`”补反例。`049` 到 `055` 的缺号本身不说明漏迁移。

## 谁读、谁写、谁负责失效

| 层 | 默认路径 | 一致性和限制 |
| --- | --- | --- |
| PostgreSQL 18 | [网关启动](../../crates/gateway/gateway-bin/src/main.rs) 在无 Node 或部分 Rust 控制面时先做迁移。控制面 [Store::from_gateway](../../crates/control-plane/vm2-store/src/lib.rs) 复用网关池 | [配置](../../crates/gateway/gateway-store/src/config.rs) 优先 `VM2API_DATABASE_URL`、`DATABASE_URL`，也支持主机配置。无 URL 时跳过该迁移步骤，不能据此判定库就绪。驱动显式选 SQLite 会失败 |
| 控制面 L1 | [CacheHub](../../crates/control-plane/vm2-store/src/cache.rs) 创建独立进程内缓存，用户和设置等有各自 TTL | 与网关双向桥接失效。同名键可能存不同 Rust 类型，不能把控制面命中都算作 Redis 命中 |
| 网关缓存 Redis | [GatewayCache](../../crates/gateway/gateway-store/src/cache.rs) 与 [订阅监听](../../crates/gateway/gateway-store/src/cache/listeners.rs) 提供 L2、失效分发和断路恢复 | [Compose](../../docker-compose.yml) 缓存实例默认 `volatile-lru`，关闭 AOF。订阅中断、重连清空、回填世代需要分别观测，PG 通知不提供持久重放 |
| 网关状态 Redis | 独立实例默认 `noeviction` 并开启 AOF，承载计费暂存、并发和 RPM 等状态 | `VM2API_REDIS_STATE_DISABLED=1` 关闭独立配置，未配置独立实例或 URL 等价时复用主实例。外部 Redis 需核实状态地址。`VM2API_REDIS_DISABLED=1` 禁用两者。全局限额降级见[原子性分析](admission.md) |
| 宿主与进程 | [调度 Engine](../../crates/scheduler/scheduler-core/src/engine/mod.rs)、[槽位执行](../../crates/gateway/gateway-bin/src/cp_wire/slotexec.rs)、[代理服务](../../crates/control-plane/vm2-panel/src/handlers/proxies.rs) | 租约、文件、容器状态和代理池内存副本仍有独立生命周期。优先把期望状态、操作 ID、版本和完成证据落库，实际宿主状态通过核对与补偿收敛 |

`cache_mode` 日志按配置生成。判断 Redis 是否真的生效还要看实例连接、分域命中和回源、超时、断路、失效延迟与恢复后的旧值读数。双实例故障演练应分别中断缓存与状态实例，另测同时不可用和恢复。

[写入权检查器](../../scripts/ci/check-data-ownership.mjs) 扫描静态表名和部分已知写入构造器，无法覆盖所有动态 SQL、宿主工具和外部服务。8 张只登记 Rust 的表为 `codex_drain_order`、`codex_slot_revision`、`image_billing_holds`、`plugin_runs`、`plugin_slot_states`、`plugins`、`policy_device_cooldowns` 和 `risk_dynamic_rules`。旧库迁移的 49 张表是独立口径，无法用 67 减 49 计算迁移缺失数。

## 本轮分割

| 对象 | 处理 | 验证和保留理由 |
| --- | --- | --- |
| SQLite 离线工具 | 将验收脚本从 `scripts/verify-pg-migration-e2e.mjs` 迁至 [legacy/scripts](../../legacy/scripts/verify-pg-migration-e2e.mjs)。连同迁移器、造数器单列为 `sqlite_migration_scripts`，外部直接调用者需更新路径 | [检查器](../../scripts/ci/check-surfaces.mjs) 拒绝在 `legacy/node/src`、`scripts` 和其余 `legacy/scripts` 的 JS 文件直接引入 SQLite 驱动。此检查只认字面量，测试夹具及部署脚本中的旧库保护仍保留 |
| 死代码 | 删除 [出口检查](../../scripts/verify-oauth-egress.mjs) 中不会到达的 SQLite 查询。驱动解析只会返回 postgres 或抛错。删除一直返回空值的 `getDbPath` 及指标调用中无人读取的参数 | [指标采集](../../legacy/node/src/lib/db/database-metrics.mjs) 在 PG 上执行。保留显式拒绝 SQLite 和未迁移旧库的启动保护 |
| 易误删的代码 | [sqlite-pool.mjs](../../legacy/node/src/lib/db/sqlite-pool.mjs) 实际使用 PG 线程池，去掉单一引擎的冗余模式标志并修正停止函数名。保留冻结模块使用的旧文件名 | [SQL 适配器](../../legacy/node/src/lib/db/pg/sql-compat.mjs) 把旧查询转换为 PG 语法，旧模块、回退及测试仍调用它。删除会破坏 PG 读取 |
| Rust 构建 | [网关](../../crates/gateway/gateway-bin/src/cp_routes/vm_codex.rs) 的随包清单及默认上游地址迁到 [config](../../config/codex-kernel-updates.json)。新地址在 main 发布前返回 404 时使用内嵌清单。Node 留下迁移时的冻结副本 | 两种架构的构建阶段只复制独立清单。[检查器](../../scripts/ci/check-contracts.mjs) 拒绝非测试 Rust 跨目录字面量 `include_str!`、`include_bytes!` 引用 `legacy/`。测试金样仍单独保留 |
| 槽位资源 | 两种镜像直接复制 [vm2-slot 自带的两个 seccomp 文件](../../crates/control-plane/vm2-slot/data/slotdrv)，新布局优先用它们。旧布局下仍能找到原目录 | 两套 JSON 本轮逐字节相同。未改策略内容。运行中容器的历史布局兼容和实际创建仍需镜像测试 |

[镜像构建上下文](../../.dockerignore) 已排除 SQLite 造数和端到端验收工具。升级脚本仍能在镜像中找到离线迁移器。

## 剩余 Node 依赖和删除顺序

1. **业务回退**。默认由 Rust 应答，未知路由返回 404。`KIN_CONTROL_PLANE=node`、任一 `KIN_ROUTE_OWNER_<GROUP>=node`（含 `INFERENCE`）或缩窄 Rust 数据面都会启用托管 Node，统一接管 `panel`、`oauth`、`vm_cluster`、`gemini_host`、`billing_shop`、`integration` 和 `other`。网关启动时会发出一条告警，列出触发项和被覆盖的显式设置。例如同时设置 `KIN_CONTROL_PLANE=node` 和 `KIN_ROUTE_OWNER_GEMINI_HOST=rust` 时，Gemini 宿主控制面也由 Node 处理。[入口](../../scripts/docker-entrypoint.sh) · [路由](../../contracts/routes.json)

   - Node 控制面下，插件、风控聚合日志、实时用量日志、电脑规格、机器、电脑数据库、Gemini 接入验证进度和重试、修改风控动态规则、手动封禁设备和会话、密钥范围预览的面板接口返回 404。设备和会话仍可通过 `DELETE` 解封。
   - **Google AI Plan** 的面板请求由 Rust 数据面在控制面分派前处理。即使设置 `KIN_RUST_DATAPLANE_MODE=off`，只要网关成功初始化数据面，仍会走 Rust 处理。纯 Node 或网关缺少 Rust 数据面时，只有 `GET /api/panel/gemini/google-ai-plan/status` 返回 `supported: false`，其余 Google AI Plan 管理接口返回 404。
   - 若 Claude 推理仍由 Rust 处理，Node 收不到请求产生的被动配额样本，面板上的 Claude 配额只随探测更新，建议开启定时配额探测。实际推理取决于 `KIN_RUST_DATAPLANE_PLATFORMS` 和 `KIN_RUST_DATAPLANE_MODE`。例如仅设 `KIN_ROUTE_OWNER_INFERENCE=node` 时，Rust 默认仍处理 Claude 推理。设 `KIN_RUST_DATAPLANE_MODE=off` 且未指定平台时，Claude 推理由 Node 处理。

   要恢复全 Rust，移除所有指向 Node 的路由和控制面设置，清空 `KIN_RUST_DATAPLANE_MODE` 和 `KIN_RUST_DATAPLANE_PLATFORMS` 后重建容器。`KIN_LEGACY_NODE=1` 或 `KIN_GATEWAY_ENABLED=0` 仍可启动纯 Node。[npm start](../../package.json) 也仍启动旧服务器。先采集各部署实际配置、子进程数和按组请求数，完成差分及上一镜像回滚演练。

2. **镜像与工具**。[amd64](../../Dockerfile) 和 [arm64](../../deploy/Dockerfile.arm64-control) 最终层仍含 Node、生产依赖和旧代码。即使没有 Node 服务进程，入口还可能调用 `docker/kin-os/build.mjs`，构建工具 [fetch-payload](../../scripts/fetch-payload.mjs) 会动态加载旧模块。先把这些依赖分别迁到构建阶段、Rust 工具或独立运维包，再验证无 Node 运行镜像。Web 构建工具与槽内 CLI 独立计数。
3. **SQLite 升级**。[安装替换脚本](../../deploy/replace-db-to-pg.sh) 依赖离线迁移器、PG 模块和旧版兼容路径。保持 `084` / 80 次迁移的最低源库门槛、未知表阻断、账实核对和失败恢复。`--keep-sqlite` 固定旧版本。待独立迁移包在离线环境通过后，才从常规镜像剥离工具。
4. **删旧写入**。逐域撤掉调用和动态入口，在 [合同](../../contracts/data-ownership.json) 同步收窄写者。用同一夹具验证 Rust 响应、写后读、重启恢复与账本一致后移除对应 Node 代码及无主测试。最终运行镜像应能在缺少 Node 解释器和 `legacy/node` 时启动、升级和处理请求。代码图谱零调用只产生候选，不能代替对路由注册、配置、脚本和打包的核对。
