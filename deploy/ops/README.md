# Host Ops Scripts & Systemd Units

宿主机配套的运维定时任务与配置模板：

## 1. `routing-override/`

每 60 秒核对 `/api/panel/routing` 与 `/api/panel/refusal-guards`，若与本地覆盖 JSON 偏离则自动 `PUT` 归位，避免升级或误操作重置关键参数。

- 脚本：`/opt/vm2api/bin/ensure-routing-overrides.py`
- 覆盖配置：
  - `/opt/vm2api/data/routing.override.json`（参考 `routing.override.json.example`）
  - `/opt/vm2api/data/refusal-guard.override.json`（参考 `refusal-guard.override.json.example`）
- 环境变量（可选，放 `/opt/vm2api/config/routing-override.env`）：
  - `VM2API_API_BASES`：逗号分隔的面板地址列表，默认 `http://127.0.0.1:8787,http://127.0.0.1:8788,http://127.0.0.1:8789`
  - `VM2API_API_KEY`：留空时自动从运行中的 `vm2api-blue`/`vm2api-green`/`vm2api` 容器读取
- systemd 单元：`vm2api-routing-override.service` + `vm2api-routing-override.timer`

## 2. `jev-health-watch/`

每 5 分钟只读巡检 `jev_usage_events` 近 5 分钟的 401/402、非 200 失败率与 P95 延迟，写入 `/opt/vm2api/data/jev-health-watch.log`，异常时按 15 分钟冷却期推送 `ALERT_WEBHOOK_URL`（在 `/opt/vm2api/config/jev-alert.env` 中配置）。

- 脚本：`/opt/vm2api/bin/jev-health-watch.sh`
- systemd 单元：`vm2api-jev-health-watch.service` + `vm2api-jev-health-watch.timer`

## 3. `verify-remediation-live.sh`

发布后/巡检用只读校验脚本：向 `POST /api/panel/remediation/recover` 发送空体 `{}` 确认自动处置模块已接线（正常返回 `HTTP 400`，若返回 `404`/`503` 说明误上了不含自动处置的上游镜像），并检查近 15 分钟是否存在 Gemini 401 死循环或超 5 分钟未处置的 Claude Class-A 封号。

## 4. Gemini `verbosity` 配置

`scripts/gemini-host.py` 已原生支持 `runtime-policy.json` 中的 `verbosity`（`low` / `medium` / `high`，默认 `high`），新版本上线后无需再依赖宿主机启动前热改脚本。

## 5. `gemini-pool-watch/`

每 15 分钟主动巡检 Gemini 号池状态（可用数、`gemini_proxy_unavailable`、`model_test_pending`、`reauth_required`、`verification_required`、同 `/24` 网段冲突），写入 `/opt/vm2api/data/gemini-pool-watch.log` 并按冷却期推送 `ALERT_WEBHOOK_URL`；在 `/opt/vm2api/config/gemini-pool-watch.env` 开启 `AUTO_HEAL_PROXY=1` / `AUTO_HEAL_PENDING=1` 后，可对代理离线的已授权假死号自动换绑独享 `/24` 非高危机房健康代理并实测恢复调度。

- 脚本：`/opt/vm2api/bin/gemini-pool-watch.py`
- 配置模板：`gemini-pool-watch.env.example`（复制到 `/opt/vm2api/config/gemini-pool-watch.env`）
- systemd 单元：`vm2api-gemini-pool-watch.service` + `vm2api-gemini-pool-watch.timer`

## 5. `host-tuning/`

大内存 KVM + PostgreSQL 宿主机内核内存/回写调优配置（`99-vm2api-host-tuning.conf`）：

- 宿主机路径：`/etc/sysctl.d/99-vm2api-host-tuning.conf`
- 核心项：`vm.swappiness=10`、`vm.dirty_background_bytes=268435456`（256 MiB）、`vm.dirty_bytes=1073741824`（1 GiB）、`vm.vfs_cache_pressure=50`，避免大内存宿主按比例攒几十 GiB 脏页触发回写抖动，并减少 KVM/PG 内存被无谓换出。
- 热生效：`sysctl -p /etc/sysctl.d/99-vm2api-host-tuning.conf`
