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
> 直接升级会在停止控制面之前被拦下，原服务和 `.env` 不变。迁移器、依赖检查和迁移参数都在 v2.0.251 里，见[该版本的迁移指南](https://github.com/dofastted/vm2api/blob/v2.0.251/docs/POSTGRES_MIGRATION.md)。
默认 Rust 网关支持进程内缓存、可选 Redis 和跨进程失效，具体读写路径及降级限制见[存储归属与 legacy 分割](rust-pg-redis/storage-and-legacy.md)。

---

## 1. 架构与依赖保障

| 组件 | 作用与依赖保障 |
| --- | --- |
| `postgres:18-alpine` | 主库（显式 `PGDATA=/var/lib/postgresql/data`，仅监听 `127.0.0.1`）。迁移器通过 Advisory Lock、`SET LOCAL lock_timeout`、`55P03` 重试和 SHA-256 校验执行仓库根目录 `migrations/` 中的 SQL。默认端口 `5432` 被本机其他服务占用时自动顺延至空闲端口 |
| `redis:8-alpine`（可选） | 默认 Compose 将缓存与状态分开。网关用 Redis 做 L2、失效分发、并发与 RPM 计数等。无 Redis 时可用 L1 与 PG 通知，部分限流回退到单进程，无法保证集群总上限 |
| 控制面镜像（amd64 / arm64） | `Dockerfile` 与 `deploy/Dockerfile.arm64-control` 均预装 `postgresql-client`（`pg_dump` / `pg_restore` / `psql` / `pg_isready`）；不含 Node |
| 一键脚本自动补装依赖 | `deploy/install.sh` 自动检测包管理器（`apt` / `dnf` / `yum` / `apk`），补齐 `git`、`curl`、`python3`、`openssl`、`postgresql-client`、`docker` + Compose 插件 |

---

## 2. PostgreSQL 版一键安装与升级

统一入口是 `deploy/install.sh`。`deploy/install-pg.sh` 为旧链接保留，它按参数和现状转到 `install.sh`：

```bash
# 全新服务器：自动补装依赖 + 部署 PostgreSQL 18 + Redis 8 + vm2api
# 已在 PostgreSQL 的部署：升级控制面
# 还在用 SQLite 的部署：在改动任何东西之前拒绝，并打印上面的两步命令
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash
```

常用参数示例：

```bash
# 对接外部/云端 PostgreSQL 与 Redis（自动跳过本地 PG/Redis 容器）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- \
  --database-url "postgresql://vm2api:STRONG_PASS@pg.example.com:5432/vm2api?sslmode=require" \
  --redis-url "redis://:REDIS_PASS@redis.example.com:6379/0"

# 仅使用 L1 + PG LISTEN/NOTIFY（不启动本地 Redis）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- --no-redis

# 将 PG / Redis 数据直接挂载到独立数据盘（自动启用 docker-compose.local.yml）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-pg.sh | sudo bash -s -- \
  --pg-data-dir /mnt/data/vm2api-pg \
  --redis-data-dir /mnt/data/vm2api-redis

# 仅补齐宿主基础、Docker 与 PostgreSQL 客户端依赖
sudo bash /opt/vm2api/deploy/install.sh prepare-deps

# 存量升级并选择保持 SQLite（锁定在最终 SQLite 兼容版，不启本地 PG/Redis）
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite
```

---

## 3. `deploy/replace-db-to-pg.sh`

本版的这个脚本只做两件事：

```bash
# 查看数据库引擎、SQLite 文件与容器状态
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --status
# 回滚到迁移前的 SQLite（见第 4 节）
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --rollback
```

其他调用只打印两步升级命令，不停服务、不改文件。迁移本身由 v2.0.251 的同名脚本完成，参数和保证见[该版本的迁移指南](https://github.com/dofastted/vm2api/blob/v2.0.251/docs/POSTGRES_MIGRATION.md)。用新下载的 `install.sh` 执行第 1 步时，它会取目标版本自带的脚本。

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
