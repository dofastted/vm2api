# 升级到不含 Node 的版本

v2.0.253 是最后一个带 Node 的版本。之后的控制面镜像只有 Rust 网关，没有 `node`、没有旧 Node 代码。升级前先看下面三件事。

## 1. 删掉要求走 Node 的旧设置

在部署目录的 `.env` 和 compose 覆盖文件里检查这些项。升级脚本发现后会在停止旧控制面之前中止；如果用的是旧版脚本，新网关启动时会报错退出。

| 设置 | 会被拦下的取值 | 改法 |
| --- | --- | --- |
| `KIN_LEGACY_NODE` | `1` / `true` / `yes` | 删掉这一行 |
| `KIN_GATEWAY_ENABLED` | `0` / `false` / `no` | 删掉这一行 |
| `KIN_CONTROL_PLANE` | `node` | 删掉，或改为 `rust` |
| `KIN_SCHEDULER_TOPOLOGY_OWNER` | `node` | 删掉，或改为 `rust` |
| `KIN_ROUTE_OWNER_<GROUP>` | `node` | 删掉这一行 |
| `KIN_RUST_DATAPLANE_PLATFORMS` | 没有覆盖全部平台（如 `anthropic`、`off`） | 删掉这一行 |
| `KIN_RUST_DATAPLANE_MODE`（未设 `PLATFORMS` 时） | 不是 `all`（如 `off`、`shadow`、`anthropic`） | 删掉这一行 |

`KIN_NODE_BIN`、`KIN_NODE_SCRIPT`、`KIN_NODE_INTERNAL_PORT` 不再使用，留着不会报错。

网关启动报错时的恢复办法：删掉设置后在部署目录执行

```bash
docker compose up -d --no-deps --force-recreate vm2api   # 单容器
bash deploy/bluegreen/bg-deploy.sh --restart              # 蓝绿
```

要退回旧版，把 `.env` 的 `VM2API_IMAGE_TAG` 改为 `v2.0.253`（ARM64 加 `-arm64`），再执行同一条命令。

## 2. 还在用 SQLite

分两步，见 [PostgreSQL 迁移指南](POSTGRES_MIGRATION.md)：先 `upgrade --migrate-pg --version v2.0.251`，完成后再 `upgrade`。

## 3. 蓝绿部署先更新脚本再升级

`deploy/install.sh upgrade` **不会**下发 `deploy/bluegreen/`。旧版 `bg-deploy.sh --restart` 会先停当前颜色再启动新版本，新版本如果因为旧设置拒绝启动，服务就会中断；新版脚本会在停之前检查。

升级前把这两个文件换成目标版本（源码部署用 `git checkout <版本>`；镜像部署从同一版本的仓库里复制）：

- `deploy/bluegreen/bg-deploy.sh`
- `deploy/bluegreen/compose.bluegreen.yml`

```bash
TAG=v2.0.254   # 换成要升级到的版本
for f in bg-deploy.sh compose.bluegreen.yml; do
  curl -fsSL "https://raw.githubusercontent.com/dofastted/vm2api/$TAG/deploy/bluegreen/$f" -o "deploy/bluegreen/$f.new" &&
    mv "deploy/bluegreen/$f.new" "deploy/bluegreen/$f"
done
chmod +x deploy/bluegreen/bg-deploy.sh
```

本机改过这两个文件的，先备份并把改动合进新版。站点自己的挂载和环境放在 `bluegreen/override.yml`，不受影响。

如果没换脚本就用 `--restart` 升级，而 `.env` 里还有第 1 节的设置，当前颜色会反复重启（`docker logs vm2api-blue` 或 `vm2api-green` 能看到原因），haproxy 后面没有可用实例。删掉那些设置，或把 `VM2API_IMAGE_TAG` 改回 `v2.0.253`，再执行 `bash deploy/bluegreen/bg-deploy.sh --restart` 即可恢复。

另外两点：

- 蓝绿部署执行 `deploy/install.sh upgrade` 时，它更新完文件和 `.env` 的镜像标签后，会在 CRAG 步骤报 `控制面容器 vm2api 未运行` 并以非零状态退出。这是已有行为，和本次改动无关；接着执行 `bg-deploy.sh` 切换即可。
- `bg-deploy.sh` 发现新版本带有不能与旧版本并存的数据库迁移时，会拒绝蓝绿切换并提示改用 `--restart`，旧实例继续服务。从 v2.0.251 升级就属于这种情况。

