# 隔离的宿主机 SSH 用户与 ssh-agent（key 模式）

本文说明怎样给节点的 `auth_type='key'` 模式准备宿主机侧组件：私钥只存在于宿主机上一个专用、不可登录的系统用户里，控制面容器只能通过一个受限 socket 请求“列出公钥”和“签名”，拿不到私钥本身。

所有步骤都需要你在 Linux + systemd 宿主机上以 root 手动执行。仓库里的文件不会自动安装，也不会自动改动任何线上环境。

## 1. 安全模型

| 组件 | 运行身份 | 位置 | 能做什么 |
|---|---|---|---|
| 私钥文件 | 属主 `vm2api-ssh`，0600 | `/var/lib/vm2api-ssh/keys/<id>` | 只有 `vm2api-ssh` 和 root 能读 |
| `vm2api-ssh-agent@<id>.service` | `vm2api-ssh` | 私有 socket `/var/lib/vm2api-ssh/agents/<id>.sock`（目录 0700） | 每个 id 一个 OpenSSH `ssh-agent`，只加载这一把 key |
| `vm2api-ssh-proxy@<id>.socket/.service` | socket 属主 root:root 0600；代理进程是 `vm2api-ssh` | `/run/vm2api-ssh/<id>.sock`（目录 0700 root） | 只放行 agent 协议的 list（11）和 sign（13） |
| vm2api 容器 | 容器内 root（rootful Docker，宿主 uid 0） | 只读挂载 `/run/vm2api-ssh` | 只能列公钥、签 SSH 登录请求 |

代理的限制：

- 只接受 `SSH_AGENTC_REQUEST_IDENTITIES` 和 `SSH_AGENTC_SIGN_REQUEST`。add、remove、remove-all、lock/unlock、smartcard、extension 等请求一律回 `SSH_AGENT_FAILURE`，不会转发给 agent。
- 签名请求必须是标准的 SSH 用户认证数据（session id + `SSH_MSG_USERAUTH_REQUEST`），不能拿来给任意数据签名。flags 只允许 RSA 的 SHA-2 标志位。
- 通过 `SO_PEERCRED` 检查对端，uid 不是 0 就直接断开。所以 rootless Docker 和启用了 `userns-remap` 的 Docker 都用不了（会安全地失败），只支持 rootful Docker。
- 单条消息上限 256 KiB，最多 32 个并发连接，空闲 60 秒断开，agent 30 秒不响应就断开。一个连接里可以顺序发多次请求。agent 的响应不符合预期时直接断开，不做猜测。
- socket 路径写死为 `/run/vm2api-ssh/<id>.sock`，id 必须匹配 `^[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}$`（区分大小写），不接受任意路径。

两个 systemd 单元都开了 `NoNewPrivileges`、空的 capability 集合、`PrivateNetwork`、`ProtectSystem=strict`、只允许 `AF_UNIX`、系统调用过滤，并关闭 core dump。代理进程还看不到 `keys/` 目录。

和应用层的约定（由其他模块实现，这里只列出来对齐）：

- 节点的 `auth_type` 仍然只有 `key` 和 `password`。key 模式只接受 `ssh_key_id`，所有原始 `private_key` / `privateKey` / `passphrase` 输入都会被拒绝。
- 数据库 `private_key` 列只保存明文字符串 `agent:<id>`，`passphrase` 为 NULL。旧的非 agent 私钥一律不加载、不解密，必须由管理员重新绑定 `ssh_key_id`。
- 两种模式之间不会自动回退：key 模式连不上不会改用密码，反过来也一样。
- 公开的节点接口不返回这个引用。编辑节点时 `ssh_key_id` 留空表示沿用原来的 id。

## 2. 前置条件

- Linux，systemd 是 PID 1。
- 已安装 `openssh-client`（提供 `/usr/bin/ssh-agent`、`ssh-add`、`ssh-keygen`）、`python3`（3.7 或更高，只用标准库）、`util-linux`（`runuser`）。
- rootful Docker，Compose v2.24.4 或更高（override 文件用到了 `!override` 和 `!reset`）。

## 3. 安装

先审阅 `deploy/ssh-agent/` 下的全部文件，再执行：

```bash
sudo sh deploy/ssh-agent/install.sh
```

脚本会做这些事：

1. 创建系统用户和同名组 `vm2api-ssh`：不可登录（shell 是 `nologin`，密码锁定），不属于任何附加组。家目录是 `/var/lib/vm2api-ssh`，权限 0700，不在仓库内（脚本会检查）。
2. 创建 `keys/`、`agents/` 两个子目录，都是 0700。
3. 把 `agent-proxy.py`、`agent-load` 装到 `/usr/local/libexec/vm2api-ssh/`（root 所有，0755）。把 `vm2api-ssh-key` 装到 `/usr/local/sbin/`（0700，只有 root 能执行）。
4. 把 systemd 单元装进 `/etc/systemd/system/`，把 tmpfiles 配置装成 `/etc/tmpfiles.d/vm2api-ssh.conf`（开机时创建 `/run/vm2api-ssh`，0700 root），然后执行 `daemon-reload`。

脚本可以重复执行。它不会生成、改动或删除任何密钥。

安全建议：

- 不要把 `vm2api-ssh` 加进 `docker`、`sudo`、`wheel` 等组，也不要给它设置密码或 `authorized_keys`。
- 不要把 `/var/lib/vm2api-ssh` 挂进任何容器，也不要放到 NFS 或同步盘上。
- 宿主机 root 本来就能读到私钥、也能使用 socket，所以 root 账号本身必须可信。

## 4. 生成 key 并部署公钥

```bash
sudo vm2api-ssh-key add vps-tokyo-1
```

- 以 `vm2api-ssh` 身份运行 `ssh-keygen -t ed25519`，生成一把新的 Ed25519 key。如果同名 key 已经存在，会拒绝执行，绝不覆盖。
- 启用并启动 `vm2api-ssh-agent@vps-tokyo-1.service` 和 `vm2api-ssh-proxy@vps-tokyo-1.socket`，开机和崩溃后都会由 systemd 自动拉起。
- 标准输出只打印公钥这一行，可以直接重定向或复制。

把这行公钥追加到 VPS 目标账号的 `~/.ssh/authorized_keys`。建议再加上来源限制，例如：

```
from="控制面公网IP",no-agent-forwarding,no-X11-forwarding ssh-ed25519 AAAA... vm2api:vps-tokyo-1
```

其他命令：

```bash
sudo vm2api-ssh-key list                 # 列出 id
sudo vm2api-ssh-key pubkey vps-tokyo-1   # 再次输出公钥
sudo vm2api-ssh-key remove vps-tokyo-1   # 交互确认后停掉单元并删除 key
```

然后在管理台把节点设为 key 模式，`ssh_key_id` 填 `vps-tokyo-1`。

自检（只读）：

```bash
systemctl status vm2api-ssh-agent@vps-tokyo-1.service vm2api-ssh-proxy@vps-tokyo-1.socket
sudo SSH_AUTH_SOCK=/run/vm2api-ssh/vps-tokyo-1.sock ssh-add -l   # 应只列出 1 把 key
```

## 5. Docker Compose override

先用本分支的源码构建镜像，并在 `.env` 中设置对应的 `VM2API_IMAGE` 和 `VM2API_IMAGE_TAG`。默认上游镜像没有这里的密钥别名功能。合并多个 Compose 文件时，把隔离配置放在最后，用 `docker compose ... config` 核对最终挂载。

```bash
docker compose -f docker-compose.yml -f docker-compose.ssh-agent.yml up -d
```

如果还在用 `docker-compose.local.yml`，把它也加进 `-f` 列表。`docker-compose.ssh-agent.yml` 只改 `vm2api` 服务：

- `volumes: !override` 整体替换挂载列表：**完全去掉 `/var/run/docker.sock`**，不挂任何宿主 `~/.ssh` 或 `/var/lib/vm2api-ssh`。保留应用必需的 `vms`、`data`、`bin`、`share`、`store`、`config`、gemini 的只读 socket 目录和 machine-id。
- 只读挂载 `/run/vm2api-ssh` 这个目录（`create_host_path: false`，目录不存在时直接报错，不会悄悄建一个空目录）。
- `cap_add: !reset []` 去掉 `NET_ADMIN`、`NET_RAW`，同时去掉默认的 `MKNOD`、`SETFCAP`、`SETPCAP`、`AUDIT_WRITE`、`SYS_CHROOT`。
- `no-new-privileges:true`。

postgres 和 redis 不受影响。

注意：

- 必须先执行安装脚本，`/run/vm2api-ssh` 才会存在。挂载的是目录，所以之后新增 key 不用重启容器。但不要手动删除再重建这个目录，否则容器里还挂着旧目录，需要重新 `up -d`。
- 以后升级 vm2api 时，命令里也要带上这个 override。如果主 compose 文件新增了挂载，需要同步到 override 里（docker.sock 除外）。

## 6. 代价：失去本机 Docker 控制

去掉 docker.sock 是这个方案的核心目的：拿到 docker.sock 就等于拿到宿主 root，也就能直接读私钥。代价是控制面不能再管理本机 Docker：

- 本机槽位容器不能创建、启动或检查（入口脚本会打印 `docker.sock not mounted` 的警告，这是预期行为）。
- 本机的 `kin-cp-egress-*` 出口容器不能拉起。另外 `NET_ADMIN` 已去掉，本机 iptables 出口相关功能也不可用。
- 面板里的“一键更新”（`POST /api/panel/update`）和自省 Compose 项目的功能都不可用，只能在宿主机上手动 `docker compose pull && docker compose ... up -d`。
- 蓝绿部署（`deploy/bluegreen/`）不在这份 override 的覆盖范围内。

这份 override 适合只把这台机器当控制面、槽位都放在远端 SSH 节点上的部署。如果还需要本机槽位，就不要用它。也不要为了这些功能把 docker.sock 加回来，否则隔离就没有意义了。

## 7. 迁移与轮换

更换版本不会清除数据库和备份中已有的私钥。应用进程有数据库访问权限，旧密钥在撤销之前仍有泄露风险。迁移应在维护窗口完成，限制旧库和备份访问权限，逐台撤销旧公钥。不要把曾经交给控制面的密钥导入新代理。

**旧节点迁移**：数据库里旧的私钥（非 `agent:` 开头）不会被加载或解密，这些节点在管理员重新绑定前会一直连接失败（故意失败，而不是回退到别的方式）。处理步骤：为每个节点 `vm2api-ssh-key add <新id>`，把公钥部署到 VPS，在管理台把节点改绑到新 id，确认连通后，从 VPS 的 `authorized_keys` 删掉旧公钥。

**轮换现有 key**（key 不覆盖、id 不复用）：

1. `sudo vm2api-ssh-key add vps-tokyo-1-2027`
2. 把新公钥追加到 VPS，暂时保留旧公钥。
3. 在管理台把节点的 `ssh_key_id` 改成新 id，确认连接正常。
4. 从 VPS 的 `authorized_keys` 删掉旧公钥。
5. `sudo vm2api-ssh-key remove vps-tokyo-1`

怀疑私钥泄露时，先从所有 VPS 删掉对应的公钥，再按上面的步骤换 key。

## 8. 不要备份私钥

- `/var/lib/vm2api-ssh/keys` 要从所有备份、快照同步、rsync 和镜像打包中排除。私钥出现在备份介质上，就失去了隔离的意义。
- 这台宿主机丢了，就在新宿主机上重新生成 key，把新公钥部署到 VPS，再在管理台重新绑定。需要备份的只有 id 和 VPS 的对应关系（不敏感）。
- 私钥没有 passphrase（agent 需要无人值守加载），保护完全靠文件权限和这个隔离用户。

## 9. 卸载（手动）

```bash
sudo systemctl disable --now 'vm2api-ssh-proxy@*.socket' 'vm2api-ssh-proxy@*.service' 'vm2api-ssh-agent@*.service'
```

然后按需删除 `/etc/systemd/system/vm2api-ssh-*`、`/etc/tmpfiles.d/vm2api-ssh.conf`、`/usr/local/libexec/vm2api-ssh`、`/usr/local/sbin/vm2api-ssh-key`，最后在确认不再需要后删除 `/var/lib/vm2api-ssh` 和 `vm2api-ssh` 用户。
