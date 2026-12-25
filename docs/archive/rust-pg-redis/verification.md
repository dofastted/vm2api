# 首轮验证记录

本页保留首轮基线和测试结果，后续迁移修复与双网关测试见 [P0](p0.md)。

本页是历史记录：下面的 `legacy/` 路径和 `npm run test:db`、`test:ci` 命令属于当时的基线，主线已经删除，只能在 `legacy-node` 分支上复跑。

[进度表](README.md) · [历史基准](reads.md) · [跨进程反例](admission.md)

**本轮基线**为 `1b8c73783` 加本目录所述改动。用独立工作目录和临时服务运行测试。Rust 1.98.0，Linux 上 Node 24.13.0，PostgreSQL 18.7，两个独立的 Redis 8.12.0 实例。合同检查在本地 Node 26.15.0 执行。统计取最终成功批次，同一套件重跑只记一次。

## 本轮执行

| 范围 | 结果 | 检验内容 |
| --- | ---: | --- |
| Rust `gateway-store` 库测试 | 90 通过 | PG 增量并发、Redis 暂存和重复领取、失效、断路、限流回滚、并发许可释放 |
| Rust `vm2-panel`，`p0_` 筛选 | 9 通过 | 热鉴权单次查询、旧值并发刷新、权限变化和日志回放、上限 4 的池不嵌套借连接 |
| Rust `scheduler-core`，租约及提交筛选 | 15 通过 | 重复请求和尝试、过期与心跳、未知租约、释放及队列 |
| `npm run test:db` | 69 通过 | PG 集成 14、Redis/PG 9、旧库迁移 6、蓝绿迁移检查 40。提供独立状态 Redis 后双实例用例也执行，零跳过 |
| `npm run test:ci` | 90 通过 | 6 个既有 Node 回归文件，含租户计费、限流、密钥范围和面板权限 |
| `npm run test:contracts` | 13 通过 | 资产、表归属、业务域及调度接口。另跑严格模式和变更文件冻结检查 |
| Node 定向测试 | 34 通过 | Docker 构建描述、数据库指标、PG SQL 适配器、Codex 内核维护 |
| Python 部署测试 | 72 通过 | PG 安装脚本 65、Native CLI 构建工具 7 |
| 合计 | **392 通过** | Rust 114、Node 206、Python 72。另有网关编译和下列静态检查 |

`cargo check --offline --locked -p gateway-bin --bin kin-gateway`、变更 Rust 文件 rustfmt、JS 语法、入口脚本 `sh -n` 和 `git diff --check` 通过。Biome 2.5.11 检查的 12 个 JS 文件中 10 个完全通过，`panel-routes.mjs` 与 `docker-control-image.test.mjs` 有基线已存在的格式差异。对照修改前后的格式化补丁，未新增差异。

### 反例和数据核对

- 先运行新增测试，旧代码未识别 SQLite 离线边界，Rust 仍嵌入 Node 清单，两项失败。改动后两项均通过。另用临时 Rust 文件引用 `legacy/node`，即使两种 Dockerfile 都提供该文件，合同检查仍拒绝。
- 临时复制 50 个 dev 迁移，`listPgMigrationFiles` 正常枚举。再加入 `0284fff8c` 的 `043_proxies_retired_for.sql`，在建连前报 `duplicate pg migration version prefix "043"`。未更改实际迁移文件或账本。
- 两个 seccomp 文件分别与旧路径逐字节相同，新内嵌目录清单与迁移时的 Node 快照也相同。离线验收脚本在清空连接变量时按预期提示缺少 PG 地址并退出 2，确认移动后导入可解析。
- 通过 [compare.mjs](../../../tools/bench/perf/pg-redis-inheritance/compare.mjs) 复算历史 pool24 与 pool4。pool4 只允许基线错误降至零的差异。对 [CSV](benchmark.csv) 的 24 组、两侧各 5 项指标逐项回查原汇总，共 240 项一致。没有导出连接信息和数据库会话明细。

### 复跑入口

在隔离环境提供 `VM2API_TEST_PG_URL`、`VM2API_TEST_REDIS_URL`、`VM2API_TEST_REDIS_STATE_URL`。仓库 [测试 Compose](../../../docker-compose.test.yml) 仅提供 PG 和主 Redis，第三个变量需要另一个独立的测试 Redis 实例。不要把两个逻辑库当作两个实例。以下命令在仓库根执行。

```sh
cargo check --locked -p gateway-bin --bin kin-gateway
cargo test --locked -p gateway-store --lib -- --test-threads=1
cargo test --locked -p vm2-panel --lib -- p0_ --test-threads=1
cargo test --locked -p scheduler-core --test tier_rank_health_tests -- lease commit_is_idempotent --test-threads=1
npm run test:contracts
node scripts/ci/check-surfaces.mjs --strict
VM2API_TEST_CONCURRENCY=2 npm run test:db
VM2API_TEST_CONCURRENCY=2 npm run test:ci
node --test --test-concurrency=1 test/unit/docker-control-image.test.mjs \
  legacy/node/test/unit/database-metrics.test.mjs legacy/node/test/unit/pg-sql-compat.test.mjs \
  legacy/node/test/unit/codex-kernel-maintenance.test.mjs
python3 -B -m unittest discover -s test/deploy -p test_install_pg.py
python3 -B -m unittest discover -s test/deploy -p test_native_cli.py
```

## 证据边界

没有运行完整 Rust workspace、构建或部署两种镜像、迁移生产数据、执行旧版切换与回滚，也没有对当前 dev 做新的吞吐压测。#4645 只核对分支源码、历史记录和迁移碰撞。两台独立网关的最后一次额度争抢、上游真实费用、强杀恢复及蓝绿切换仍待实测。以上测试结果不能替代这些验收。
