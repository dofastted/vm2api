# 蓝绿部署（不停服升级）

单容器部署每次升级都要重启控制面：旧进程排空、新进程启动，前置代理这段时间挂住请求（约 1–2 分钟），长流可能被砍。蓝绿部署让两个控制面（`blue` / `green`）在同一台机器上轮流接班：

- 切换约 1 秒，切换前后新请求照常返回；
- 旧实例在后台跑完手上的流再退出（最长 `BG_DRAIN_MS`，默认 60 分钟）；
- 任一步失败都会回到原状态，旧实例继续服务。

## 日常使用

```bash
deploy/bluegreen/bg-deploy.sh            # 部署 compose/.env 当前描述的版本（改 VM2API_IMAGE_TAG 或挂载后运行）
deploy/bluegreen/bg-deploy.sh --status   # 两个颜色是否在跑、角色、haproxy 状态
deploy/bluegreen/bg-deploy.sh --restart  # 普通重启当前颜色：带需要停机的新迁移时用，会中断一次
```

- 部署命令在旧实例开始排空后就返回，收尾在后台进行，结果写进 `bluegreen/deploy.log`。要在前台等到收尾完成，加 `--wait`。
- 部署过程中按 Ctrl-C 或断开 SSH：日志出现 `handing over` 之前会停下，旧实例照常服务（可能留下还没接班的新颜色，再次部署报 `still running` 时先 `docker stop` 它）；之后脚本会把切换做完，或者让旧实例重新做 leader。`--restart` 从通知容器停止起，会做到新容器建好（建不起来就重新启动原容器）。命令行可能先断开，结果看 `bluegreen/deploy.log`。
- 同一个安装目录同时只能有一次部署、`--restart`、`--cutover`、`--bootstrap` 或 `replace-db-to-pg.sh --rollback`。上一次还没做完时再执行会立刻被拒绝（`still running; nothing was changed`），什么都不改。断线后上一次可能还在后台做，先看 `--status`、`bluegreen/deploy.log`，回滚看 `data/backups/` 下最新的 `rollback-*`。排空旧实例的后台收尾不算在内。锁在做完、进程被杀或主机重启后自动释放，不用清理。系统里没有 `flock`（util-linux）时只打警告，不拦。
- 旧实例还没退出时再次部署会被拒绝（`still running`），等它跑完长流即可。
- 蓝绿安装后**不要再直接 `docker compose up -d`**：控制面容器会拒绝以单容器方式启动（日志 `vm2api_bluegreen_install`），避免和当前颜色抢锁。手工 compose 操作请照脚本里的 `dc()` 带齐 `-p` 和 `-f`。

## 工作原理

同一时刻只有一个 **leader**：持有数据目录锁、跑后台任务、改共享状态。另一个实例要么是 **standby**（已启动，等着接班，业务请求返回 503 `controller_standby`），要么是 **draining**（已交出领导权，只跑完手上的请求）。

| 步骤 | 做什么 |
|---|---|
| 1 预检 | compose 能渲染；挂进来的项目内文件都在；挂载的入口脚本可执行 |
| 2 迁移护栏 | 新镜像带新数据库迁移时，用 `kin-gateway migration-guard` 检查：只加不改的 PostgreSQL 迁移照常蓝绿；其余情况 `exit 2`，改用 `--restart`（见下文「新迁移」） |
| 3 standby | 新颜色以 `KIN_STANDBY=1` 启动：不拿锁、不跑后台任务、不改共享文件；预先连好节点链路、算好槽镜像摘要后报 `standby-warm` |
| 4 让权 | 旧实例收到 `SIGUSR1`：停后台任务（报 `handover-jobs-stopped`）、落盘、结束面板实时流、释放锁；监听不关 |
| 5 激活 | 新实例收到 `SIGUSR2`：拿锁、跑后台任务。重叠期间会破坏旧实例在途请求的维护先推迟（重建出口容器/远端 gate、重启槽内核、备份） |
| 6 切流量 | haproxy 新 `ready`、旧 `drain`（不断已有连接） |
| 7 排空 | 旧实例收到 `SIGTERM`，在后台跑完剩下的流后退出；正在跑的备份会被中止 |
| 8 收尾 | 旧容器退出后，后台 watcher 删掉它、把 haproxy 里的旧 server 设为 `maint`，给新实例 `SIGHUP`；新实例同步共享二进制、补做推迟的维护（`handover-exclusive`），再把仍跑旧程序（Go，或旧版 Rust）的出口代理逐个换成当前程序（每个断一次连接，程序没变的不动），结果记进 `bluegreen/deploy.log`。watcher 没跑完（被杀、宿主重启）时，新实例发现旧实例走了也会自己收尾（`handover-peer-gone`） |

重叠期间的保证：

- **锁**：只有 leader 持有数据目录锁；draining 实例的面板/管理接口返回 503 `controller_draining`。`SIGUSR1` 只对蓝绿实例（`KIN_STANDBY=1`）生效。
- **容量**：draining 实例把在途请求占用的槽、账号、席位（含已离开原槽、子代理还在跑的 family 席位）和托管 key 的并发写进 `data/run/handover-load.json`，新 leader 调度时算进去，不会把一个槽超发到两倍。文件超过 15 秒没刷新时保留最后一份快照（日志 `handover-load-stale`，恢复时 `handover-load-fresh`），旧实例退出、文件被删或 60 秒无刷新才撤掉。
- **共享资源**：draining 实例关停时不删节点 relay socket；出口容器、gate、内核重启、备份都等旧实例退出后再做。
- **CRAG 授权文件**：新控制面先比对节点上已发布的订阅文件，相同就不重写；确实要更新时整组一次换上。
- **数据库**：PostgreSQL 18 + Redis 8 支持双实例并发读写；新颜色启动时执行的迁移只允许只加不改（迁移执行器带 `SET LOCAL lock_timeout` + `55P03` 重试），其余由迁移护栏挡住。

## 安装（一次性）

需要：

- 单机：两个颜色共用同一个安装目录和数据目录。
- `haproxy`（2.x）和 `socat`。haproxy 占对外端口（默认 8787），后端是 `blue` / `green` 两个 server；两个颜色自己的端口（默认 8788 / 8789）不要对公网开放。
- 宿主上要 `docker exec` 控制面的脚本（定时任务等）不要写死容器名，改读 `bluegreen/container`。

```bash
sudo apt install haproxy socat
sudo cp deploy/bluegreen/haproxy.cfg.example /etc/haproxy/haproxy.cfg   # 按需改地址/端口
```

先**不要**重启 haproxy：单容器还占着对外端口。控制面监听的不是 `127.0.0.1` 时（例如 `HOST` 是公网 IP），haproxy 后端地址和 `BG_HOST` 都写这个地址：

```bash
echo 'BG_HOST=203.0.113.10' > bluegreen/bg.env
deploy/bluegreen/bg-deploy.sh --bootstrap
```

`--bootstrap` 校验 haproxy 配置，停掉单容器，以 `vm2api-blue` 启动，再启动（或重载）haproxy 并指向 blue。这一次会中断一次。从停单容器起，按 Ctrl-C 或断开 SSH 也会做完。单容器等 blue 正常后才删；blue 起不来时会停掉 blue，重新启动单容器，原因看 `docker logs vm2api-blue`。要用 root 执行：启动 haproxy 的命令脱离终端运行，不能输密码，它的输出在 `bluegreen/deploy.log`。blue 正常但 haproxy 起不来时，修好后直接启动 haproxy，不用重跑 `--bootstrap`。

## 配置

环境变量或 `bluegreen/bg.env`（环境变量优先）：

| 变量 | 默认 | 说明 |
|---|---|---|
| `BG_HOST` | `127.0.0.1` | 探活和 haproxy 后端用的地址 |
| `BG_BLUE_PORT` / `BG_GREEN_PORT` | `8788` / `8789` | 两个颜色的监听端口 |
| `BG_DRAIN_MS` | `3600000` | 旧实例最长排空时间 |
| `BG_RESTART_GRACE` | `100` | `--restart` 和部署失败后重启旧实例时，等旧容器退出的总秒数，超时强杀；其中最后 20 秒留给结算，小于 12 秒不够结算，脚本会打警告；不是整数秒时打警告并按 100 处理（见下文「停止时没跑完的请求」） |
| `BG_ADDITIVE_MIGRATIONS` | `1` | `0` = 有新迁移就要求 `--restart`，不做只加不改判断 |
| `BG_MIGRATION_INDEX_MAX_ROWS` | `100000` | 新迁移给已有表建索引时允许的最大行数 |
| `BG_NAME` | `vm2api` | 容器/项目名前缀（`vm2api-blue` / `vm2api-green`） |
| `BG_SERVICE` | `vm2api` | compose 服务名 |
| `BG_COMPOSE_FILES` | `docker-compose.yml` [+ `docker-compose.override.yml`] | 基础 compose 文件 |
| `BG_HAPROXY_SOCK` | `/run/haproxy/admin.sock` | haproxy admin socket |
| `BG_HAPROXY_BACKEND` | `app` | backend 名，里面要有 `server blue` / `server green` |
| `BG_HAPROXY_STATE` | `/var/lib/haproxy/server-state` | server-state-file |
| `BG_HAPROXY_CFG` | `/etc/haproxy/haproxy.cfg` | `--bootstrap` 校验的配置 |
| `BG_HAPROXY_RELOAD` | `systemctl reload-or-restart haproxy` | `--bootstrap` 启动/重载 haproxy 的命令 |
| `BG_PROJECT_DIR` / `BG_STATE_DIR` | 脚本上两级 / `$BG_PROJECT_DIR/bluegreen` | 安装目录 / 状态目录 |

站点自己的额外挂载、环境（补丁、调试开关）放 `bluegreen/override.yml`，存在就叠在最后。`bluegreen/` 下的 `active`、`container`、`draining`、`deploy.log` 由脚本维护。

`deploy/bluegreen/` 里的脚本和 overlay 跟版本走：镜像部署执行 `install.sh upgrade` 时换成目标版本的（原文件备份为 `.bak`），不要在里面写站点设置。已有的 `haproxy.cfg.example` 不覆盖。

## 停止时没跑完的请求

网关收到停止信号后不再接新请求，已有请求最多再跑 `KIN_SHUTDOWN_DRAIN_TIMEOUT_MS`（单容器默认 30 秒，蓝绿为 `BG_DRAIN_MS`）。到时还没跑完的，网关主动断开，按客户端中途断开的规则结算：上游已报用量的扣一次，没报的不扣，占用的次数额度归还。

进程什么时候退出：

- 等到时间用完仍有请求没跑完：等待结束后 12 秒内退出。
- 请求提前跑完：收尾最多用 12 秒加上没用完的等待时间，其中没用完的等待时间最多算 30 秒。
- 两种情况从收到信号起都不超过「等待时间 + 12 秒」，单容器默认配置下总共不超过 42 秒。
- 等待（排空）期间再收到一次停止信号：不再等，立即断开剩余请求并结算，12 秒内退出。对正在排空的旧颜色执行 `docker stop` 也算一次。重复执行 `--cutover` 不会给已经在排空的旧实例再发信号。

**停止宽限至少要等于等待时间加 12 秒，建议加 15 秒**，否则 Docker 会在结算完之前强杀。单容器的宽限是 `VM2API_STOP_GRACE_PERIOD`（默认 45 秒），调大 `KIN_SHUTDOWN_DRAIN_TIMEOUT_MS` 时要一起调大。

`--restart`、部署失败后重启旧实例，都是先发一次停止信号，留最后 20 秒发第二次，之后才强杀。`replace-db-to-pg.sh --rollback` 相同，总共 60 秒。**第二次信号要正在运行的旧容器支持才有用**：第一次从不支持的旧版本重启时，到时没跑完的请求仍会被强杀，可能漏扣、占住额度；从下一次重启起生效。正常蓝绿切换不受影响，旧实例照常排空。

部署失败后重启旧实例时，脚本要看到旧容器在运行、而且启动时间变了，才算成功。等不到就在 `deploy.log` 写 `does not start; the service is down`，这时要手动 `docker start`。

`replace-db-to-pg.sh --rollback` 等控制面停止期间按 Ctrl-C，等于取消回滚：不切库、不改配置，重新启动原容器。停止失败时也一样。最后的提示会写明控制面有没有重新启动。容器停好之后再按 Ctrl-C 或断开 SSH 就不能取消了：脚本会切完配置并启动控制面（停服后再次核对不通过时例外：不改配置，控制面保持停止）。切换前的配置没有另存，切到一半退不回去；而 SQLite 已经核对过和备份一致，做完才能保证数据库和配置对得上。单容器和 systemd 安装从开始停止起就不能取消。

回滚的过程和结果写进 `data/backups/rollback-<时间>.log.<随机后缀>`，开始时会打印路径，断线后看它。控制面停着时，里面有恢复服务的命令。启动命令自己的报错只打印在终端，不写进日志，因为 compose 读不懂 `.env` 时会把那一行原样打印出来。

停止命令一直不返回（Docker 或 systemd 没有响应）时，Ctrl-C 和普通的 `kill` 都不起作用。用 `ps -eo pid,pgid,ppid,args` 找到卡住的那条停止命令（`docker stop`、`docker compose … stop` 或 `systemctl stop`），只对它的 PID 执行 `kill -9`。回滚会按“停止失败”处理，不改配置；单容器会接着再试一次 `docker stop`，可能要杀两次。不要杀脚本本身，也不要杀整个进程组，否则可能停在没有主控的状态。之后用 `--status` 确认服务是否在运行。

`replace-db-to-pg.sh --rollback` 发现另一个颜色还在运行，或者查不到它的状态时，会在停服前拒绝，什么都不改。它会继续写 PostgreSQL，`--restart` 也会因为它拒绝启动。先执行 `bg-deploy.sh --status`，看另一个颜色那一行：

| 状态 | 是什么 | 怎么办 |
|---|---|---|
| `http=down` 或 `role=draining` | 在排空上次部署前的请求 | 等它退出，最长 1 小时；`deploy.log` 末尾有 `FAILED` 时先照提示做。不想等就 `docker stop -t 20 <容器>`，会断开剩下的请求 |
| `role=leader` | 已经是主控，只是流量没切过去，不会自己退出 | 修好 haproxy，执行 `bg-deploy.sh --cutover <当前颜色> <另一个颜色>`，再等当前颜色退出 |
| `role=standby` | 上次部署中断留下的，没有接班，不会自己退出 | `docker stop -t 20 <容器>`，它没有在处理请求 |

v2.0.282 及更早的版本不认第二次停止信号：`docker stop -t 20` 到时会强杀，没跑完的请求可能漏扣、占住额度。

## 失败与恢复

| 情况 | 脚本做什么 | 你要做什么 |
|---|---|---|
| 新颜色起不来 / 不是 standby | 删掉新颜色，旧实例原样服务 | 看 `docker logs <新容器>` |
| 旧实例对 `SIGUSR1` 没反应（20 秒内连 `handover-jobs-stopped` 都没有） | 同上 | 看旧实例日志 |
| 旧实例开始让权（已报 `handover-jobs-stopped`）但 20 秒内没报 `handover-released` | 删掉新颜色，**重启**旧实例做回 leader（中断一次） | 看旧实例日志；多半是数据库慢，落盘没在 20 秒内做完 |
| 新实例没激活，或激活信号发不出去 | 同上 | 看新实例日志里的 `standby-activate-failed` |
| haproxy 切不过去（重试 5 次） | `exit 3`：新实例已是 leader，旧实例 draining 但照常接流量（面板 503） | 修好 haproxy 后 `bg-deploy.sh --cutover <旧色> <新色>` |
| `--bootstrap` 时 blue 起不来 | 停掉 blue，重新启动原来的单容器，`exit 1`；单容器也起不来时 `deploy.log` 里有 `the service is down` | 看 `docker logs vm2api-blue`，修好后重跑 `--bootstrap` |
| `--restart` 时新容器建不起来 | 原容器还在就重新启动并恢复重启策略，`exit 1`；起不来时 `deploy.log` 里有 `the service is down` | 看 `deploy.log` 和 `--status`，修好后重跑 `--restart` |
| 流量已切到新实例，但关不掉旧实例的重启策略或发不出停止信号 | `exit 3`：新实例正常服务，旧实例可能还在运行，收尾没有开始；`deploy.log` 写明原因 | Docker 恢复后 `bg-deploy.sh --cutover <旧色> <新色>` |
| 带需要停机的新迁移 | `exit 2`，什么都不动；日志写明是哪条语句 | `bg-deploy.sh --restart` |

排查时看 `bluegreen/deploy.log`、`--status`，以及两个颜色日志里的事件：`standby-warm`、`handover-jobs-stopped`、`handover-released`、`standby-activated`、`handover-peer-gone`、`handover-exclusive`。

## 验证

不改版本跑一次 `bg-deploy.sh` 就是一次完整演练（同版本切换）。建议在低峰、没有别的运维操作时做，同时用前置端口压一些短请求和长流，看有没有失败或卡顿。

## 回滚到单容器

```bash
c=$(cat bluegreen/active)
docker update --restart=no vm2api-$c              # 自己退出后不要被重启策略拉起来
docker kill --signal=TERM vm2api-$c               # 第一次信号：不再接新请求，已有请求继续跑
timeout 80 docker wait vm2api-$c || true          # 最多等 80 秒；提前退出就提前往下走
docker stop -t 20 vm2api-$c                       # 还没退出就发第二次信号：结算剩余请求，最多再等 20 秒
BG_COLOR=$c docker compose -p vm2api-$c down
sudo cp /etc/haproxy/haproxy.cfg.<备份> /etc/haproxy/haproxy.cfg   # 或停掉 haproxy，让单容器直接占对外端口
rm -f data/run/bg-active-* bluegreen/active bluegreen/container
docker compose up -d
```

## 已知限制

- 只支持单机。
- 重叠期间内存约翻倍，长流越多重叠越久。
- 旧实例退出前，新实例的出口/gate 重建、内核重启、备份都在排队；`BG_DRAIN_MS` 不宜比最长请求长太多。
- 收尾时（`KIN_AUTO_SYNC_WRAP=1` 且 wrap 有变化）本机槽内核等空闲再重载；集群槽先建好镜像，等新 leader 在该槽上没有请求再重建容器，10 分钟内一直忙的槽留到下次内核同步（`handover-wrap-sync` 的 `failed` 里是 `slot_busy`）。
- 节点接入跑的是 `kin-proxy`：以后 `kin-proxy` 的内容一变（哪怕改动与节点接入无关），收尾阶段就会重建节点接入，经过它的长连接断一次。节点接入没有按连接排空的升级方式。
- 带需要停机的新迁移（见下文「新迁移」）不能蓝绿，只能 `--restart`。
- 首次 `--bootstrap` 会中断一次。

## 新迁移

新颜色以 standby 启动时就会执行迁移，此时旧颜色还在用同一个库服务。`bg-deploy.sh` 发现新镜像多了迁移文件时，在新镜像的一次性容器里运行 `kin-gateway migration-guard`（同一份 compose 配置；目标镜像里的网关还没有这个子命令时，回退到 `deploy/bluegreen/migration-guard.mjs`），逐条检查本部署会执行的迁移：

| 语句 | 蓝绿 |
|---|---|
| `CREATE TABLE`（不是 `AS SELECT`） | 可以 |
| `ALTER TABLE … ADD COLUMN`，默认值是常量；`NOT NULL` 带默认值；不带 `PRIMARY KEY`、`UNIQUE`、`CHECK`、`REFERENCES`、`GENERATED`、`COLLATE` | 可以 |
| `CREATE INDEX CONCURRENTLY`（非唯一，且位于 `*_notx.sql` 文件中） | 可以 |
| `CREATE INDEX`（普通）建在本批新建的表上，或建在行数不超过 `BG_MIGRATION_INDEX_MAX_ROWS` 的已有表上 | 可以 |
| `CREATE UNIQUE INDEX` 建在已有表上 | 不可以 |
| 其他语句：`DROP`、`RENAME`、改列、易失默认值（如 `now()`）、多动作 `ALTER TABLE`、`UPDATE`/`INSERT`/`DELETE` 回填、触发器、视图、`PRAGMA` 等 | 不可以 |

- 只加不改时旧代码不受影响：PostgreSQL 11+ 的常量默认值 `ADD COLUMN` 只改元数据、不重写表；PostgreSQL 迁移执行器默认启用 `SET LOCAL lock_timeout = '3000ms'` + `55P03` 有界重试，避免 `ACCESS EXCLUSIVE` 锁排在长查询后阻塞旧颜色请求；大表新增索引请放进 `*_notx.sql` 并使用 `CREATE INDEX CONCURRENTLY`。
- 检查本身出错（检查容器起不来、读不了库）时按「需要停机」处理。
- 回滚：旧版本只按自己的迁移文件执行，多出来的列、表和 `schema_migrations` 记录不影响它。

