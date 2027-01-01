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
### 在 `.env` 里设过 `KIN_DB_PATH` 的，先看这里

绝大多数安装没有这一行，直接执行上面两步即可。先查一下：

```bash
grep '^KIN_DB_PATH=' /opt/vm2api/.env    # 换成实际部署目录
```

v2.0.251 的迁移脚本只在找到的库路径与宿主上的 `<部署目录>/data/kin.db` 一字不差时能迁移。`KIN_DB_PATH` 是容器里的路径，容器的 `/opt/vm2api/data/` 就是宿主的 `<部署目录>/data/`。

| 情况 | 直接执行第 1 步会看到什么 | 处理 |
| --- | --- | --- |
| 没有这一行；或部署目录是 `/opt/vm2api` 且值是 `/opt/vm2api/data/kin.db` | 正常迁移 | 不用处理 |
| 值指向 `data/kin.db`，但部署目录不是 `/opt/vm2api` | 停服前中止：`找不到源 SQLite 文件: /opt/vm2api/data/kin.db`，服务不受影响 | 做法一 |
| 值指向 `data/` 下别的文件名，部署目录是 `/opt/vm2api` | **会先停服**，报 `unable to open database file`，然后自动恢复旧版本 | 做法二 |
| 值指向 `data/` 下别的文件名，部署目录不是 `/opt/vm2api` | 停服前中止：`找不到源 SQLite 文件: …`，服务不受影响 | 做法二 |
| 值指向 `data/` 之外 | 未验证 | 不要套用下面的命令 |

ARM64 源码安装（数据在 `.local/arm64/data/`）也未验证，不要套用下面的命令。

**做法一：库本来就是 `data/kin.db`，删掉多余的设置。** 值不是指向 `data/kin.db` 时，这段命令什么都不改：

```bash
sudo bash -eu <<'EOF'
cd /opt/vm2api                # 换成实际部署目录
grep -qxE 'KIN_DB_PATH=(/opt/vm2api/|\./)?data/kin\.db' .env
test -f data/kin.db
cp -p .env .env.before-kin-db-path
sed -i '/^KIN_DB_PATH=/d' .env
docker compose up -d --no-deps vm2api </dev/null
EOF
```

**做法二：停服，把库改名为 `data/kin.db`。** 已经有 `data/kin.db` 时命令会停下，不会覆盖。改名前的库会另存一份在 `data/before-rename-<时间>/`：

```bash
sudo bash -eu <<'EOF'
cd /opt/vm2api                # 换成实际部署目录
name=custom.db                # 换成 KIN_DB_PATH 里的文件名（文件必须直接在 data/ 下）
test -f "data/$name"
test ! -L "data/$name"
for f in data/kin.db data/kin.db-wal data/kin.db-shm; do
  if [ -e "$f" ] || [ -L "$f" ]; then echo "$f 已存在，停下" >&2; exit 1; fi
done
docker compose stop vm2api </dev/null
backup="data/before-rename-$(date +%Y%m%d%H%M%S)"
mkdir -m 700 "$backup"
for s in "" -wal -shm; do [ ! -e "data/$name$s" ] || cp -p "data/$name$s" "$backup/"; done
for s in "" -wal -shm; do [ ! -e "data/$name$s" ] || mv "data/$name$s" "data/kin.db$s"; done
cp -p .env .env.before-rename
sed -i '/^KIN_DB_PATH=/d' .env
docker compose up -d --no-deps vm2api </dev/null
EOF
```

两种做法执行完，**先打开面板确认账号、密钥和槽位都在，再执行第 1 步**。数据不对时不要继续：改名前的库在备份目录里，原 `.env` 是 `.env.before-rename`（做法一是 `.env.before-kin-db-path`）。

默认 Rust 网关支持进程内缓存、可选 Redis 和跨进程失效，具体读写路径及降级限制见[存储归属与 legacy 分割](archive/rust-pg-redis/storage-and-legacy.md)。

---

## 1. 架构与依赖保障

| 组件 | 作用与依赖保障 |
| --- | --- |
| `postgres:18-alpine` | 主库（显式 `PGDATA=/var/lib/postgresql/data`，仅监听 `127.0.0.1`）。迁移器通过 Advisory Lock、`SET LOCAL lock_timeout`、`55P03` 重试和 SHA-256 校验执行仓库根目录 `migrations/` 中的 SQL。默认端口 `5432` 被本机其他服务占用时自动顺延至空闲端口 |
| `redis:8-alpine`（可选） | 默认 Compose 将缓存与状态分开。网关用 Redis 做 L2、失效分发、并发与 RPM 计数等。无 Redis 时可用 L1 与 PG 通知，部分限流回退到单进程，无法保证集群总上限 |
| 控制面镜像（amd64 / arm64） | `Dockerfile` 与 `deploy/Dockerfile.arm64-control` 均预装 `postgresql-client`（`pg_dump` / `pg_restore` / `psql` / `pg_isready`）；不含 Node |
| 一键脚本自动补装依赖 | `deploy/install.sh` 自动检测包管理器（`apt` / `dnf` / `yum` / `apk`），补齐 `git`、`curl`、`python3`、`openssl`、`postgresql-client`、`docker` + Compose 插件 |

---

### 数百个运行槽位的 PostgreSQL 18 容量规划

先扣除槽位、网关、Redis 和操作系统的峰值内存，再按 PostgreSQL 可独占的预算选择起点。16 GiB 整机混部或经常内存吃紧时，保留 [Compose](../docker-compose.yml) 默认值。下表适用于 SSD、活跃重查询较少的实例，填入 `.env` 前先量并发。

| 变量 | Compose 默认 | PG 可用 8 GiB | PG 可用 16 GiB |
| --- | --- | --- | --- |
| `PG_SHM_SIZE` | 256mb | 512mb | 1gb |
| `PG_SHARED_BUFFERS` | 256MB | 2GB | 4GB |
| `PG_EFFECTIVE_CACHE_SIZE` | 768MB | 5GB | 10GB |
| `PG_WORK_MEM` | 16MB | 16MB | 32MB |
| `PG_MAINTENANCE_WORK_MEM` | 128MB | 256MB | 512MB |
| `PG_MAX_WAL_SIZE` | 1GB | 4GB | 8GB |

`work_mem` 按每个排序或哈希操作、每个并行进程计算。20 条并发查询、每条两个排序、每个排序由三个进程参与，32 MiB 就可能用掉 3.75 GiB；哈希还要乘 `hash_mem_multiplier`。另留连接、自动清理、共享缓冲和系统余量。高并发时先降低 `PG_WORK_MEM` 或限制重查询并发。`effective_cache_size` 仅影响规划器估算，`shm_size` 限制容器共享内存，`max_wal_size` 影响检查点和磁盘预算，后两者都不能解决排序落盘。

**定位临时文件写入** 先在目标库确认 `pg_stat_statements` 已启用。Compose 已预加载模块，外部数据库请联系其管理员。在相同负载窗口开始和结束时各执行一次，按 `queryid` 比较写入增量和调用次数，同时检查统计重置时间。不要把累计值当成日写入量。

```sql
SELECT stats_reset FROM pg_stat_statements_info;
SELECT queryid, calls, temp_blks_read, temp_blks_written,
       pg_size_pretty(temp_blks_written * current_setting('block_size')::bigint) AS temp_written
FROM pg_stat_statements
WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
  AND temp_blks_written > 0
ORDER BY temp_blks_written DESC LIMIT 10;
```

在受控环境按 `queryid` 核对语句，使用脱敏样本对只读查询执行 `EXPLAIN (ANALYZE, BUFFERS)`，关注 `external merge`、哈希分批和 `temp written`。例如每日会话统计可利用现有主键按平台分别顺序读取，合并后跨平台去重。实际执行计划取决于数据分布和表的可见性。只有少数报表溢写时，优先在其事务内试 `SET LOCAL work_mem = '64MB'`。

修改前备份 `.env`。在维护窗口用原有 Compose 文件组合重建 `postgres` 服务，保留数据卷，等待健康检查恢复。用 `SHOW work_mem`、`SHOW shared_buffers` 核对生效值，复测临时写入和峰值内存。若内存压力或尾延迟升高，恢复原 `.env` 后按相同步骤重建。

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
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- db-rollback
```

部署目录不是 `/opt/vm2api` 时加 `--dir /实际目录`。镜像安装用这种方式执行、且已装的脚本是 v2.0.146 或之后的版本时，会先把 `deploy/replace-db-to-pg.sh` 换成 `main` 上的版本；下载不到就用机器上已有的脚本，并打印一行说明。更早版本装下的脚本保持原样：它们写的备份没有原库身份记录，当前脚本不接受。直接运行部署目录里的脚本（`install.sh db-rollback`、`install-pg.sh --rollback`、`replace-db-to-pg.sh --rollback`）用的是已装的版本。源码安装始终用检出里的脚本。

回滚检查要求：

- 最新一次迁移目录中的 SQLite、配置和元数据备份完整。存在 `snapshot-incomplete` 时中止，不自动改用更早的备份。
- 原 SQLite 文件仍在记录的路径，设备号/inode 未变，数据库与 WAL 内容均与快照一致（0 字节的 WAL 视为没有）。缺失、被替换或发生新写入时中止，不创建空库，也不覆盖现有数据库。数据库和 `.env` 路径经过软链时也中止，避免 Git 检出改变其指向。SHM 是可重建索引，不比较其内容。
- 旧版本生成的备份没有原库路径/身份记录，必须先核实服务使用的实际宿主机数据库路径，再显式指定 `--sqlite /actual/path/kin.db`；脚本仍会比较数据库和 WAL。该参数只用于核实原文件，不会修改容器挂载或 systemd 配置。
- 蓝绿安装的另一个颜色已经退出。它还在运行时会继续写 PostgreSQL，脚本在停服前拒绝，怎么处理见 [BLUEGREEN.md](BLUEGREEN.md) 的「停止时没跑完的请求」。
- Git 安装仅使用保留本地改动的检出；覆盖已暂存/未暂存修改、未跟踪文件或数据库/环境文件的检出将中止。

例如，回滚旧备份时：

```bash
sudo bash /opt/vm2api/deploy/replace-db-to-pg.sh --rollback --sqlite /actual/path/kin.db
```

停服前检查不通过时，当前控制面与配置保持不变。停服失败时不切换配置；停服后再次检查失败时，控制面保持停止，需人工核实备份和当前状态后恢复。过程和结果写进 `data/backups/rollback-<时间>.log.<随机后缀>`，开始时会打印路径，里面有恢复服务的命令；断开 SSH 后看它。迁移曾执行离线 schema 追平（存在 `pre-catchup/`）时，追平后的数据库不一定兼容原运行时，脚本拒绝自动回退；应由管理员核实 `pre-catchup/` 原始快照和对应运行时后恢复。不要删除完整性标记或移走最新备份来绕过检查。

### 回滚报“原 SQLite 或 WAL 与备份不一致”

迁移时以只读方式打开过原库，原库旁可能留下一个 **0 字节** 的 `kin.db-wal`。当前的脚本把它当作没有；v2.0.251 到 v2.0.264 装下的脚本会因此拒绝回滚。镜像安装先按上面的 `curl … db-rollback` 执行，它会换成能处理的脚本。

第 1 步迁移中途失败、自动恢复也报这个错时，控制面会保持停止。镜像安装同样执行 `curl … db-rollback`，可以直接恢复到迁移前的版本和 SQLite。

只有下载不到新脚本（断网，或源码安装停在旧版本）时才需要手动处理。报错末尾给出了备份目录。下面的命令只在 `-wal` 是 0 字节的普通文件时，把它和 `-shm` 改名挪开，再重新回滚：

```bash
sudo bash -eu <<'EOF'
cd /opt/vm2api                # 换成实际部署目录
backup=data/backups/pre-pg-migration-XXXXXXXXTXXXXXXZ   # 换成报错里的备份目录
db="$(cat "$backup/sqlite-source-path")"
test -f "$db-wal"
test ! -L "$db-wal"
if [ -s "$db-wal" ]; then echo "$db-wal 有内容，里面是还没写回库文件的数据，不要动它" >&2; exit 1; fi
mv "$db-wal" "$db-wal.empty"
[ ! -e "$db-shm" ] || mv "$db-shm" "$db-shm.old"
bash deploy/replace-db-to-pg.sh --dir "$PWD" --rollback </dev/null
EOF
```

`-wal` 有内容时不要删除或移走它。那说明原库在迁移后被写过，需要人工核对后再决定。

### 回滚到 SQLite 之后，想再次迁移

第 1 步不会清空 PostgreSQL。新版 `install.sh`（`curl … main` 取到的就是它，要等带这项检查的版本发布后）会在停服和写 PostgreSQL 之前查目标库，里面已有上次迁移或使用过的数据时直接中止：

```
PostgreSQL 里已有上次迁移或使用过的数据，直接迁移会失败。已中止（控制面未停，数据未改）
```

看到这行提示时，控制面照常在运行。按下面的步骤把旧库改名保留、建一个同名空库，再重跑第 1 步。

首次迁移中途失败、恢复后重试，也会看到这行提示。这时库里只有那次没完成的迁移写的数据，同样按下面改名。

更早的 `install.sh` 没有这项检查，直接重跑会出问题：PostgreSQL 里已有的记录保留旧值（回滚期间在 SQLite 上的修改带不过去），没有账号分组关系时 `groups` 表会被 SQLite 的内容整表覆盖，最后校验失败、控制面停住。这时先执行上面的 `curl … db-rollback` 恢复，再做下面的步骤。

```bash
sudo bash -eu <<'EOF'
cd /opt/vm2api                # 换成实际部署目录
if grep -qx 'VM2API_DB_DRIVER=postgres' .env; then echo "控制面还在用 PostgreSQL，先回滚到 SQLite" >&2; exit 1; fi
docker start vm2api-postgres >/dev/null
for i in $(seq 1 30); do docker exec vm2api-postgres sh -c 'pg_isready -q -h 127.0.0.1 -U "$POSTGRES_USER"' && break; sleep 2; done
docker exec -i -e STAMP="$(date -u +%Y%m%d%H%M%S)" vm2api-postgres sh -c 'psql -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d postgres -v db="$POSTGRES_DB" -v old="${POSTGRES_DB}_before_remigrate_$STAMP"' <<'SQL'
ALTER DATABASE :"db" RENAME TO :"old";
CREATE DATABASE :"db";
\l
SQL
EOF
```

然后重新执行第 1 步。旧库 `vm2api_before_remigrate_<时间>` 留在同一个 PostgreSQL 里，上次切换后写入的数据在里面，不会自动合并到新库。以上只适用于本机容器里的 PostgreSQL。用 `--database-url` 指向外部库时，请换一个空库；本机没有能用的 `psql` 或连不上时，脚本只打印一行提醒、不拦截。

---

## 5. 备份与恢复

- 切换 PostgreSQL 后，面板「数据备份」自动使用 `pg_dump --format=custom`（amd64 与 arm64 控制面镜像及宿主脚本均预装 `postgresql-client`）；若宿主未装 `pg_dump`，自动降级为纯 JS 流式 `kin.pg.ndjson.gz` 逻辑备份。
- 恢复时同样支持 `pg_restore` 与逻辑快照恢复，并在恢复完成后自动失效全部多级缓存。
