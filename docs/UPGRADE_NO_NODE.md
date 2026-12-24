# 升级到不含 Node 的版本

v2.0.253 是最后一个带 Node 的版本。之后的控制面镜像只有 Rust 网关，没有 `node`、没有旧 Node 代码。升级前先看下面几件事。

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

分两步，见 [PostgreSQL 迁移指南](POSTGRES_MIGRATION.md)。用 curl 下载 `main` 上的 `install.sh` 来执行，**不要运行部署目录里的旧 `deploy/install.sh`**：

```bash
# 1) 升到 v2.0.251 并完成迁移
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.251
# 2) 迁移完成后升到最新版
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
```

**面板 `HOST` 改成了具体 IP 的**（默认是 `0.0.0.0`，一般改在 `docker-compose.override.yml` 里）：两步升级前先把 `HOST` 改回 `0.0.0.0`，都完成后再改回来。这期间面板会监听所有网卡，先确认防火墙。

如果已经用部署目录里的旧脚本执行了 `upgrade --auto-migrate`，结果取决于那份脚本的版本。两种情况都可以直接按上面两步恢复。

| 旧脚本版本 | 现象 | 当前状态 |
| --- | --- | --- |
| v1.5.160 | 先启动了新版控制面，新版发现库还没迁移就退出（退出码 78），容器反复重启 | 服务中断，数据库没有改动 |
| v2.0.253 | 迁移开始前被拦下 | 原控制面照常运行；部署目录里的文件已换成目标版本 |

**出厂面板密码：** 如果原来用的是出厂密码，旧脚本被拦下前可能已经在 `.env` 里写入了随机密码。账号密码这时还没有变：v1.5.x 的控制面只在账号不存在时读取 `.env` 的密码，重建或重启它都不会同步。先照常用原密码登录；上面第 1 步升到 v2.0.251 并启动后，面板启动时会把仍是出厂密码的账号改成 `.env` 里的值。之后用下面的命令查看新密码：

```bash
grep '^VM2API_ADMIN_PASSWORD=' .env
```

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

## 4. 有 Google 账号（Gemini 宿主）的机器

这一节适用于升级到 v2.0.255 之后的版本。

**用自签名 Gemini 载荷的机器，先看这段。** 自签名载荷指清单用 `files[]` 列文件的载荷，它只接受自带的 agy 1.5.9。较早的 `install.sh` 准备 Gemini 宿主时会把 agy 换成 1.6.0，宿主随后报 `gemini_payload_invalid`。v2.0.256 起已修复：这一版的脚本不再换掉自签名载荷的 agy。

- 仍在用更早脚本的，不要补跑 `prepare-gemini`。它按当前安装的版本下载宿主脚本，所以装的还是旧版本时，换用新的 `install.sh` 也没用：先用下面的 `upgrade` 命令升到 v2.0.256 或更新版本。
- 已经被旧脚本换掉 agy 的机器，把载荷目录里自带的 agy 复制回去，再重启宿主。`/opt/vm2api` 换成实际的部署目录，`/path/to/payload` 换成安装时用的载荷目录：

```bash
sudo install -m 755 /path/to/payload/agy /opt/vm2api/share/gemini/current/agy
sudo systemctl restart vm2api-gemini.service
```

换回的是载荷里的原样文件。宿主日志提示 `eligibility patch is NOT applied` 时，打上资格补丁再重启一次：

```bash
sudo python3 -I /usr/local/lib/vm2api-gemini/scripts/gemini_agy_patch.py patch --no-backup --path /opt/vm2api/share/gemini/current/agy
sudo systemctl restart vm2api-gemini.service
```

CRAG 订阅载荷按代码不受影响（宿主不校验它的 agy 摘要），`prepare-gemini` 没有在这种载荷上实测过。

v2.0.252 及更早版本的 `install.sh` 会从目标版本下载旧 Node 文件（`legacy/scripts/install-gemini-payload.mjs`、`legacy/node/src/lib/gemini/payload.mjs`、`scripts/fetch-artifact-grant.mjs` 和它引用的 `artifact-grant.mjs`）。这些文件已经删除，所以旧脚本能升级控制面，但更新不了 Gemini 宿主：它会提示「Gemini 宿主服务未就绪」。下载失败发生在停止任何服务之前，原来的 Gemini 宿主照常运行，版本停在旧版。

有 Google 账号的机器，用 curl 下载 `main` 上的 `install.sh` 升级：

```bash
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
```

已经用旧脚本升完的，补跑一次 `prepare-gemini`。命令行升级会把部署目录的 `deploy/install.sh` 换成新版；面板在线升级也会尝试替换，日志里出现 `could not refresh deploy/install.sh` 时说明没换成。拿不准就同样用 curl 下载来执行：

```bash
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- prepare-gemini --dir /opt/vm2api
```

`--dir` 换成实际的部署目录。

## 5. 虚拟机磁盘扩容

升级时的自动扩容行为见 [CHANGELOG](../CHANGELOG.md) 2.0.253 的升级说明。其中 custom-erofs 虚拟机的整机扩容没有做过实测，建议升级前先停掉并备份 `vms/<虚拟机 ID>/kvm/slot-state.ext4`。

原本在运行、扩容后没起来的虚拟机，在控制面起来后重跑扩盘（蓝绿部署把 `vm2api` 换成当前的容器名）：

```bash
docker exec vm2api /opt/vm2api/image-bin/kin-gateway vm-maintain --apply --components=disk --ids=<虚拟机 ID>
```
