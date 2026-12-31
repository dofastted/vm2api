# 文档（v1.5 基线）

## 部署、构建与基础设施

> 架构分层定位：控制面、数据面、出口代理与节点接入全部是 Rust（`crates/`，程序为 `kin-gateway` 与 `kin-proxy`）；仓库已无 Go 模块。详见 [技术路线](技术路线.md#5-和实现目录的对应) 与 [BUILD.md](BUILD.md)。

- [DEPLOY.md](DEPLOY.md) — 安装与升级（含 `deploy/install.sh` 一键安装 / 更新、CRAG `5.0.0`、`panel-upgrade.sh` 与防火墙）
- [BUILD.md](BUILD.md) — 版本、payload 钉选、Rust 自编二进制与本机验证
- [ARM64.md](ARM64.md) — 实验性 Linux ARM64 控制平面部署与 Native CLI overlay
- [MACOS_NODE.md](MACOS_NODE.md) — Apple Silicon macOS 原生节点接入（仅 `legacy-node` 分支，主线不支持）
- [UPGRADE_NO_NODE.md](UPGRADE_NO_NODE.md) — 升级到不含 Node 的版本前要做的三件事
- [BLUEGREEN.md](BLUEGREEN.md) — 单机不停服蓝绿部署（`bg-deploy.sh`）
- [POSTGRES_MIGRATION.md](POSTGRES_MIGRATION.md) — PostgreSQL 18 + Redis 8 安装与多级缓存运维；存量 SQLite 要先升到 v2.0.251 迁移
- [Rust、PostgreSQL 与 Redis 迁移跟踪](archive/rust-pg-redis/README.md) — 读路径基准、写入归属、请求原子性与 legacy 退出条件
- [技术路线.md](技术路线.md) — 产品主路线（Setup Token → Console API、原生 subagent、0 提示词注入）

## 协议、推理与安全

- [API.md](API.md) — `/v1` 对外协议接口（Messages / Chat / Responses / Images / Models / Key 自助查询）
- [Codex 本地视频 MCP](codex-video-mcp.md) — 让本机 Codex 看 MP4 / WebM：版本要求、安装、使用与排障
- [Codex Sound 声音生成](codex-sound-mcp.md) — 用付费 ChatGPT 账号生成和续写音频：开启、调用、费用与排障
- [PANEL_API.md](PANEL_API.md) — 管理台 API（`/api/panel/*`、RBAC、四态调度、槽位与集群）
- [INTEGRATION_API.md](INTEGRATION_API.md) — 通用外部集成 API（`/api/integration/v1`，独立令牌、细粒度权限与回环/SSH 安全接入）
- [PROTOCOL.md](PROTOCOL.md) — 出站协议行为、CRAG 整流、thinking / max_tokens 与 Gemini 预准入边界
- [INFERENCE.md](INFERENCE.md) — 推理数据面实现备查（Rust `cli-hop`、原生交接 v1、CRAG 托管策略）
- [OAUTH.md](OAUTH.md) — OAuth 凭证生命周期、Panel SSOT 单向投影与刷新规则
- [TELEMETRY.md](TELEMETRY.md) — VM 原生遥测规范
- [RISK.md](RISK.md) — 封控拦截（封禁 → 禁用工具 → 系统提示词改写 → 蒸馏 → 硬正则 → 拒答缓存 → JEV 决策模型 → 放行出站）
- [advisor.md](advisor.md) — `advisor_20260301` 工具：调用方形状、白名单校验与结果块三态 union
- [archive/redaction/README.md](archive/redaction/README.md) — 旧版 `kin-redact` 脱敏插件的设计记录；现行脱敏在网关内（`gateway-sanitize/src/redactor.rs`）

## 槽位、CRAG 与排障

- [托管节点内核排障与验收](managed-kernel-troubleshooting.md) — CRAG 缺包、控制面连接、单槽重装、Claude 版本与账号状态的分层检查
- [CRAG 集群共用额度使用说明](crag-cluster-quota.md) — 同一主控下多节点自动共用 CRAG 额度、防重复购买提醒与常见排障
- [CRAG KVM 部署与内核更换](crag-kvm.md) — Linux amd64 本机/集群 KVM 槽与 `CRAGS1` 订阅绑定回收
- [CRAG 宿主兑换恢复](crag-redemption-recovery.md) — 宿主订阅与设备订单兑换恢复协议
- [CRAG 支付与鉴权验收](crag-payment-acceptance.md) — 商城调用、回调归属、宿主订阅兑换与实付复跑（历史验收记录）
- [CRAG 网关僵尸子进程说明](crag-gateway-zombies.md) — CRAG KVM 槽 `claude` 子进程未回收症状与处理
- [槽位伴生浏览器桌面](slot-desktop.md) — Docker 槽同出口伴生 Chromium / noVNC 桌面
- [槽位迁移说明](slot-migration.md) — 集群 KVM 槽冷迁移与在线内存扩容
- [同一会话换账号](session-account-switch.md) — 三个会话字段的含义、换号率与换号原因 SQL
- [Docker CPU 限制](docker-cpu-limits.md) — Docker 槽 `machine.docker_cpus` 上限说明
- [主动查询官方额度](active-usage-query.md) — Claude 槽主动额度查询接口与退避规则
- [共享出口内核参数](egress-shared-kernel.md) · [共享出口切换手册](egress-shared-switch.md)（仅 v2.0.253 及更早版本） — 节点折叠共享出口网络配置
- [nginx-shell.md](nginx-shell.md) — 集群 / 槽运维终端与 Responses WebSocket 代理配置

## Gemini 宿主机与维护

- [Gemini 宿主机候选](gemini-host.md) — Linux amd64 CRAGGemini 本地签名载荷安装、导入、多协议调度与账号状态
- [Gemini 维护与版本管理](gemini-maintenance.md) — 设置 → Google → 宿主（`vm2api-gemini-maintenance.service`）操作与回滚
- [Gemini 面板状态与调度](gemini-panel-status.md) — 账号状态优先级与完成态证据投影
- [Gemini 账号配额准入](gemini-quota-admission.md) — 5h / weekly 窗口准入与 M3 调度交集门控

## 开发、CI 与历史记录

- [DEVELOPMENT.md](DEVELOPMENT.md) — 分支（`dev` 开发 / `main` 发布）、工作树、验证、CI 触发与发版流程
- [开发验证与 CI](../README.md#开发验证与-ci) — 日常 CI 的改动检测、后端与前端核心集、Rust 检查
- [FORMAT.md](FORMAT.md) — 仅格式化改动文件；手动全量 CI 使用同一套 Biome / Prettier 配置（LF）
- [M3 调度对照](archive/scheduler-m3-parity.md) — JS 调度规则向 Rust 调度器迁移的历史对照
- [CRAG 面板历史复用](archive/performance/crag-panel-history-reuse.md) — 入站优化过程、CPU 对照、长会话回放和缓存边界
- [干净度基准评测](benchmarks/README.md) — 公开纯净度测试套件与评测报告
- 配置示例：[.env.example](../.env.example) · [gemini-host.service.example](../deploy/gemini-host.service.example) · [gemini-maintenance.service.example](../deploy/gemini-maintenance.service.example)

## 历史归档

历史设计、迁移过程记录和早期压测基线放在 [archive/](archive/)，只供追溯，不代表现行行为。

总览：[README](../README.md)。版本：[CHANGELOG.md](../CHANGELOG.md)

入门站：[vm2api.fkcodex.com/zh](https://vm2api.fkcodex.com/zh/)

Telegram：[t.me/VM2API](https://t.me/VM2API)
