# PostgreSQL 一键安装、无缝迁移与多级缓存运维指南

从 v2.0.0 起，业务运行时只支持 **PostgreSQL**。

> **还在用 SQLite 的部署要分两步升级。** v2.0.253 之后的版本不含 Node，不能迁移 SQLite：
>
> ```bash
> # 1) 升到 v2.0.251 并完成迁移
> curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.251
> # 2) 迁移完成后升到最新版
> curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
> ```
>
> 直接升级会在停止控制面之前被拦下，原服务和 `.env` 不变。下文的迁移器、依赖检查和参数说明适用于第 1 步（v2.0.251）。
默认 Rust 网关支持进程内缓存、可选 Redis 和跨进程失效，具体读写路径及降级限制见[存储归属与 legacy 分割](rust-pg-redis/storage-and-legacy.md)。

---

## 1. 架构与依赖保障

| 组件 | 作用与依赖保障 |
| --- | --- |
| `postgres:18-alpine` | 主库（显式 `PGDATA=/var/lib/postgresql/data`，仅监听 `127.0.0.1`）。迁移器通过 Advisory Lock、`SET LOCAL lock_timeout`、`55P03` 重试和 SHA-256 校验执行仓库根目录 `migrations/` 中的 SQL。默认端口 `5432` 被本机其他服务占用时自动顺延至空闲端口 |
| `redis:8-alpine`（可选） | 默认 Compose 将缓存与状态分开。网关用 Redis 做 L2、失效分发、并发与 RPM 计数等。无 Redis 时可用 L1 与 PG 通知，部分限流回退到单进程，无法保证集群总上限 |
| 控制面镜像（amd64 / arm64） | `Dockerfile` 与 `deploy/Dockerfile.arm64-control` 均预装 `postgresql-client`（`pg_dump` / `pg_restore` / `psql` / `pg_isready`）；不含 Node |
| 一键脚本自动补装依赖 | `deploy/install-pg.sh`、`deploy/install.sh`、`deploy/replace-db-to-pg.sh` 自动检测包管理器（`apt` / `dnf` / `yum` / `apk`），在停服前补齐 `git`、`curl`、`python3`、`openssl`、`postgresql-client`、`docker` + Compose 插件；systemd 宿主机模式自动校验 Node >= 22.5 并补装 `pg` / `ioredis`（`npm ci --omit=dev`），无 Docker 时支持 `--pg-runtime native` 原生安装 `postgresql` + `redis-server` |

---

## 2. PostgreSQL 版一键安装 / 存量无缝升级迁移（推荐）

无论全新服务器还是存量 SQLite 部署，统一入口均为 `deploy/install-pg.sh`：

```bash
# 全新服务器：自动补装依赖 + 部署 PostgreSQL 18 + Redis 8 + vm2api
# 存量 SQLite：自动升级控制面 + 补装依赖 + 校验迁移 + 原子切换至 PostgreSQL（不碰运行中的 kin-* 槽位）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash
```

常用参数示例：

```bash
# 对接外部/云端 PostgreSQL 与 Redis（自动跳过本地 PG/Redis 容器，停服前先探针连通性）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- \
  --database-url "postgresql://vm2api:STRONG_PASS@pg.example.com:5432/vm2api?sslmode=require" \
  --redis-url "redis://:REDIS_PASS@redis.example.com:6379/0"

# 仅使用 L1 + PG LISTEN/NOTIFY（不启动本地 Redis）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- --no-redis

# 将 PG / Redis 数据直接挂载到独立数据盘（自动启用 docker-compose.local.yml）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- \
  --pg-data-dir /mnt/data/vm2api-pg \
  --redis-data-dir /mnt/data/vm2api-redis

# 仅做依赖检查、零停机 SQLite 表结构/约束预扫或迁移预演（零停机、不写数据）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- --check-deps
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- --preflight
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- --dry-run
```

等价的 `deploy/install.sh` 显式命令：

```bash
# 仅补齐宿主基础、Docker 与 PostgreSQL 客户端依赖
sudo bash /opt/vm2api/deploy/install.sh prepare-deps

# 存量升级并选择保持 SQLite（锁定在最终 SQLite 兼容版，不启本地 PG/Redis）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite

# 存量升级并走 Migrate-Before-Boot 无损迁移至 PG18 + Redis 8（--auto-migrate 等价）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.251
```

---

## 3. 存量 SQLite 独立替换脚本（`deploy/replace-db-to-pg.sh`）

适用于已完成控制面升级、或需要细粒度控制迁移参数的 Docker / 蓝绿 / 宿主机 systemd 部署：

### 3.1 零停机预检

```bash
# 校验并补齐宿主机/Node/镜像依赖
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --check-deps

# 完整预演（含磁盘空间、端口冲突、外部库连通性探针，不停止服务）
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --dry-run
```

### 3.2 执行替换切换

```bash
# Docker Compose 本地 PG + Redis（自动精确匹配 vm2api-postgres 容器，不误碰同机其他 PG）
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh

# 宿主机 systemd（无 Docker 时自动使用原生 postgresql + redis-server，或显式 --pg-runtime native）
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --mode systemd --pg-runtime native

# 外部云数据库（停服前先做 SELECT 1 认证与连通性探针）
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh \
  --database-url "postgresql://vm2api:STRONG_PASS@pg.example.com:5432/vm2api?sslmode=require" \
  --no-redis
```

切换过程保证：
1. **停服前完成全部前置校验**：依赖检查/自动补装（`postgresql-client`、`docker`/Compose、systemd 下 Node >= 22.5 + `pg`/`ioredis` + v2.0.251 的 `legacy/scripts/migrate-sqlite-to-pg.mjs` 自动同步、Docker 镜像内 `migrate-sqlite-to-pg.mjs` + `pg`）、零停机 SQLite `--preflight`（表/列完整性、大小写重复用户名、外键孤儿行、目标库 `CREATE` 权限）、端口冲突检测与顺延、目标 PG `SELECT 1` 探针——任何条件不满足都在零停机下安全退出。
2. **绝不触碰运行中的 `kin-*` 槽容器、`vms/` 目录或设备授权**；仅短暂停机 `vm2api` 控制面（兼容普通 Compose、蓝绿与 systemd/overlay 部署，自动识别 `vm2api.service` 及 `strangler.conf` 等 drop-in 的真实 `PORT`/`KIN_API_KEY`/`KIN_DB_PATH`）。
3. 停服后先对 `kin.db` 做 `WAL checkpoint(TRUNCATE)`；若检测到旧版 SQLite（低于最低基线 `084` / 80 迁移），自动先备份原始库至 `pre-catchup/` 并使用最终 SQLite 兼容版镜像离线追平至 `084` 后再将原 `kin.db`（含 WAL/SHM）、`.env`、`VERSION`、`docker-compose.yml` 与当前镜像标签快照备份至 `data/backups/pre-pg-migration-<时间戳>/`（ARM64 源码安装位于 `.local/arm64/data/backups/`），原 SQLite 永不删除。
4. 流式分批迁移全部 48 张静态活跃业务表 + `thinking_signature_owners`（共 **49 张表**；历史废弃表 `*_legacy` 自动跳过；若发现未映射新表或缺失列立即中止防止静默丢数据），清理 PostgreSQL 禁止的 UTF-8 NUL 字节，协调 `groups`/`jev_usage_meta` 预置种子行，保留原 SQLite 建库时间至 `settings.usage_logs_db_created_at` 以保持 `logCoverageStart()` 连续，重置全部 `BIGSERIAL` 序列并运行 `ANALYZE`。
5. 自动执行 `--verify`（全表行数 + `BIGSERIAL` 序列水位 + `usage_logs` Token/费用总额 + `users.balance` + `api_keys` + `crag_shop_orders` + `vms` 精确核对）与 `--rollup`（预热仪表盘聚合表并清理过期 Outbox）。
6. systemd 模式将数据库/Redis 连接串写入 `0600` 权限的 `.env.postgres` 并通过 `20-postgres.conf` 的 `EnvironmentFile=` 加载（含 `[Unit] After=` 启动序约束）；Docker 模式使用 `--force-recreate` 启动控制面；随后核验真实端口 `/health` 与 `/api/panel/database/metrics` 返回 `engine: "postgres"` 且 `ok: true`；在 Linux amd64 且已部署 `vm2api-gemini.service` 的宿主机上自动初始化独立 `craggemini` schema 并同步 `/etc/vm2api/gemini-postgres.env`（与主库 `public` schema 隔离以免影响逻辑备份恢复）；停服后的失败通过 `EXIT` 触发恢复检查，仅在备份、原 SQLite 和 Git 状态核实通过后恢复 SQLite，不能核实时保留现场并报错。

### 3.3 仅执行纯数据迁移工具（开发/测试）

下面的命令在 v2.0.251 的代码里执行（`git checkout v2.0.251` 或该版本的部署目录）：

```bash
# 零停机预扫 SQLite 表结构与约束隐患
node legacy/scripts/migrate-sqlite-to-pg.mjs \
  --sqlite /path/to/kin.db \
  --pg-url "postgresql://vm2api:pass@127.0.0.1:5432/vm2api" \
  --preflight

# 执行流式迁移 + 全量校验 + 聚合回填
node legacy/scripts/migrate-sqlite-to-pg.mjs \
  --sqlite /path/to/kin.db \
  --pg-url "postgresql://vm2api:pass@127.0.0.1:5432/vm2api" \
  --verify --rollup
```

---

## 4. 一键回滚至 SQLite

若切换后需要回退，以下命令会先核实最新迁移备份和原 SQLite，再还原切换前 `.env` / systemd 配置并使用 `--no-deps` 重启控制面。PostgreSQL 数据保留不删；切换后写入 PostgreSQL 的新数据不会同步回 SQLite。

```bash
sudo bash /opt/vm2api/deploy/install-pg.sh --rollback
# 或
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --rollback
# 或
sudo bash /opt/vm2api/deploy/install.sh db-rollback
```

回滚检查要求：

- 最新一次迁移目录中的 SQLite、配置和元数据备份完整。存在 `snapshot-incomplete` 时中止，不自动改用更早的备份。
- 原 SQLite 文件仍在记录的路径，设备号/inode 未变，数据库与 WAL 内容均与快照一致。缺失、被替换或发生新写入时中止，不创建空库，也不覆盖现有数据库。数据库和 `.env` 路径经过软链时也中止，避免 Git 检出改变其指向。SHM 是可重建索引，不比较其内容。
- 旧版本生成的备份没有原库路径/身份记录，必须先核实服务使用的实际宿主机数据库路径，再显式指定 `--sqlite /actual/path/kin.db`；脚本仍会比较数据库和 WAL。该参数只用于核实原文件，不会修改容器挂载或 systemd 配置。
- Git 安装仅使用保留本地改动的检出；覆盖已暂存/未暂存修改、未跟踪文件或数据库/环境文件的检出将中止。

例如，回滚旧备份时：

```bash
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --rollback --sqlite /actual/path/kin.db
```

停服前检查不通过时，当前控制面与配置保持不变。停服失败时不切换配置；停服后再次检查失败时，控制面保持停止，需人工核实备份和当前状态后恢复。迁移曾执行离线 schema 追平（存在 `pre-catchup/`）时，追平后的数据库不一定兼容原运行时，脚本拒绝自动回退；应由管理员核实 `pre-catchup/` 原始快照和对应运行时后恢复。不要删除完整性标记或移走最新备份来绕过检查。

---

## 5. 备份与恢复

- 切换 PostgreSQL 后，面板「数据备份」自动使用 `pg_dump --format=custom`（amd64 与 arm64 控制面镜像及宿主脚本均预装 `postgresql-client`）；若宿主未装 `pg_dump`，自动降级为纯 JS 流式 `kin.pg.ndjson.gz` 逻辑备份。
- 恢复时同样支持 `pg_restore` 与逻辑快照恢复，并在恢复完成后自动失效全部多级缓存。
