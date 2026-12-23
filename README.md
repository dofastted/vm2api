<div align="center">

# vm2api

### 完全隔离的虚拟机级 AI 订阅转 API 生产网关

**Next-Generation Fully Isolated VM-Level AI Subscription-to-API Gateway**

[![Release](https://img.shields.io/badge/Release-v1.5.006-blue.svg?style=for-the-badge&logo=github)](https://github.com/dofastted/vm2api/releases/tag/v1.5.006)
[![License](https://img.shields.io/badge/License-Noncommercial-amber.svg?style=for-the-badge)](LICENSE)
[![Benchmarks](https://img.shields.io/badge/Benchmarks-Clean%20Verified-00C853?style=for-the-badge&logo=shield)](docs/benchmarks/README.md)
[![Cluster](https://img.shields.io/badge/Cluster-Multi--VPS%20Ready-7928CA?style=for-the-badge&logo=docker)](docs/DEPLOY.md)

[🇨🇳 简体中文](#-简体中文) | [🇬🇧 English](#-english) | [入门文档](https://vm2api.fkcodex.com/zh/) | [CHANGELOG](CHANGELOG.md) | [技术路线](docs/技术路线.md) | [部署指南](docs/DEPLOY.md)

**[部署安装](#部署安装) · [近期更新](#-近期更新) · [功能特性](#功能特性) · [界面预览](#界面预览) · [交流与支持](#-交流与赞助支持--community--sponsorship)**

</div>


> [!NOTE]
> **vm2api** 专为高可靠 AI 订阅转化为生产级标准 API 设计。摒弃传统的简单 HTTP 逆向与易被封禁的公用代理方案，采用**全隔离虚拟机/容器环境 + 官方真实客户端进程常驻 + 真实硬件指纹拟真 + 单槽单独立网络出口 + 进槽前封控拦截**，实现真正稳定、长效、高并发的订阅转 API 基础设施。


---

## ❤️ 赞助商 / Sponsors

<details>
<summary>点击展开赞助商说明 · Click to expand</summary>

<a href="https://proxylane.dev/go/vm2api-gh"><img src="docs/images/sponsor-proxylane.png" alt="ProxyLane（赞助商）" width="100%" /></a>

**赞助商（ProxyLane）**：Claude Max 专用的原生静态住宅 IP：从未用于注册 Claude 账号，严格筛选 IP 与网段，Scamalytics 低欺诈评分，一个号一个独享 IP，不限流量，$7.90 起。一个槽位绑一个 IP：把 SOCKS5 `host:port:user:pass` 粘贴到「代理池」→「添加代理」即可。首次购买优惠码 `VM2API30` 享 7 折（有效期到 12 月 31 日）。详见 [ProxyLane](https://proxylane.dev/go/vm2api-gh)。

</details>

---

# 🇨🇳 简体中文

## 目录

- [为什么选择 vm2api？](#为什么选择-vm2api)
- [近期更新](#-近期更新)
- [功能特性](#功能特性)
- [界面预览](#界面预览)
- [干净度基准（Benchmarks）](#-干净度基准评测benchmarks)
- [部署安装](#部署安装)
- [接口与协议兼容](#-接口与协议兼容)
- [开发验证与 CI](#开发验证与-ci)
- [问题反馈](#-问题反馈--issue-reporting)

---

## 为什么选择 vm2api？

- **订阅转标准 API**：Anthropic / OpenAI 订阅与可选 **API 直连**（`api` 类密钥）统一入口。
- **虚拟机级拟真**：官方 Claude Code 真实进程、硬件指纹、单槽单出口，而非简单 HTTP 逆向。
- **生产可运维**：进槽前封控、多 VPS 集群、租户与密钥体系；**升级以各版本 CHANGELOG 为准**。

---

## 💡 项目概览

在当今大模型服务中，直接使用第三方逆向脚本或共享代理极易触发风控导致封号、降权与服务中断。**vm2api** 是业界领先的虚拟机级 API 转换中继系统：

- **支持平台**：全面支持 **Anthropic (Claude Pro / Team / Enterprise / Max)** 以及 **OpenAI (ChatGPT / Codex)** 订阅转标准 API；另支持在管理台配置 **Anthropic / OpenAI 官方 API 端点**，用 `api` 类密钥直连上游（不占用 OAuth / Codex 槽位）。
- **真实载体**：Anthropic 采用官方客户端在隔离 VM / 容器内运行**真实系统进程**，而非第三方伪造 HTTP 模拟。
- **全链路拟真**：从物理机硬件指纹（SMBIOS、MAC、Machine-ID）到独立 SOCKS5 / 本地网络出口，全方位还原真实开发者电脑环境。
- **极简集成**：向上游输出标准 OpenAI `/v1/chat/completions`、`/v1/responses` 与 Anthropic `/v1/messages` 兼容接口，任何支持标准 API 的前端、Agent 或应用均可无缝接入。


## 🆕 近期更新

对照 **1.5.006**（`VERSION` 当前版本）。下列为 v1.5 基线已上线、调用方或管理员能直接感知的能力与组件摘要；完整逐版条目见 [CHANGELOG.md](CHANGELOG.md)，操作说明见 [入门文档](https://vm2api.fkcodex.com/zh/)。下文升级概述不能替代逐版说明，**具体以各版本 CHANGELOG 的升级注意为准**。

- **v1.5 二进制与数据面基线**：`deploy/payload.json` 默认钉选 CRAG `5.0.0`（`payload-2026.12.01-crag-5.0.0`，密钥零轮换）、Codex `kin-codex-kernel` `0.4.10`（`payload-2026.11.29-codex-kernel-0.4.10`）及 `crag-debian13` `1.1.0`。Rust `scheduler/`（`kin-scheduler` 主调度，及实验性演进中的 `kin-gateway`）为核心主线；Go `worker/`（`kin-worker` OAuth Chrome TLS、`kin-egress` 透明出口、`kin-slot-gate` 集群直连门禁）为**长期保留的基础设施**（并非误合入代码）；Go `kin-api-kernel` 与默认关闭的 `kin-redact` 为过渡期自编辅助；早期实验 `protofront/`（`kin-proto-front`）与 `cc-node`、`kin-kernel-crag` 均已移除/退役。Node 侧旧调度残余、协议转换/整流链、旧风控前置及控制面本地缓存业务代码已归为 Legacy，计划在 **`1.5.15`（`v1.5.150` 系列）版本之后全面下线**，详见 [技术路线](docs/技术路线.md#5-和实现目录的对应)。
- **Gemini 宿主机与多协议网关**：Linux amd64 使用本地签名载荷启用 Gemini 宿主候选（CRAGGemini 常驻进程池 + 官方原版 Antigravity CLI `1.6.0` 新安装基线，按载荷 `manifest.json` 自动对齐/升级 `agy`，通过 `--gemini-payload-source DIR` 提供载荷），支持 `/v1/messages`、`/v1/chat/completions`、`/v1/responses`、`/v1beta`、`/v1/images/{generations,edits}` 与专用 Gemini 密钥、CRAGGemini 宿主兑换及维护面板，见 [Gemini 宿主机候选](docs/gemini-host.md)。
- **PostgreSQL + Redis 多级缓存**：支持 `deploy/install-pg.sh` 一键安装或从存量 SQLite 无缝迁移至 PostgreSQL 18 + Redis 8 L2 缓存，见 [PostgreSQL 迁移指南](docs/POSTGRES_MIGRATION.md)。
- **内容脱敏（可选）**：设置 → 对应厂牌 → 脱敏（例如 `/console/#/settings/anthropic-redaction`）可配置凭据、个人信息与自定义规则；默认关闭。启用需本机 `bin/kin-redact`，helper 未就绪时不能保存为开启，请求也不会回落明文。
- **API 直连**：在 `#/api` 为渠道「获取模型」，已保存且未改配置的渠道会立即写入模型列表，新建或修改的渠道需点「保存」。生成密钥时选择「API 直连」和具体渠道；此密钥的 `/v1/models` 和推理都只用所选渠道，不经 OAuth / Codex 槽位。已有未绑定密钥沿用原协议范围，可编辑后绑定。Anthropic 端点可单独开关「风控前置审查」。
- **协议与计费**：官方 Claude Code 透传、缓存断点 TTL 与 `max_tokens` 默认值（如 Haiku 5.5 为 100K）与面板一致；GPT Image 模型可在 Chat / Responses 路径出图；第三方计费限制类上游错误返回 400 `third_party_client`（不写拒答缓存，真实上游 400 按 10 分钟会话封锁处理）。
- **封控与配额**：决策模型支持多组 URL / Key；托管密钥可 `GET /v1/me/quota` 与 `GET /v1/me/usage`；租户可看用量统计，虚拟机只读（无代理与重新授权）。
- **面板与运维**：按角色隐藏无权页面；槽位官方登录执行 `claude auth login`；平滑停机时 `/health` 返回 503 `shutting_down`；控制面升级由 `panel-upgrade.sh` 重建控制面并调用 `kin-gateway fleet-services`（同步 `wrap-cli` 与 telemetry）及 `kin-gateway vm-maintain`；升级 CRAG 请通过面板 `/wrap` 或 `deploy/install.sh crag-update`，勿覆盖 `routing.json`、`vms/`、`data/`、`.env`。
- **集群**：支持运行中 / 冷迁移 Linux KVM 槽与内存扩容，见 [槽位迁移说明](docs/slot-migration.md)。

---

## 功能特性

涵盖防封、拟真与生产运维相关能力（九大支柱）：


### 0️⃣ 独家 0 提示词注入机制 & 改写引擎
- **无感透传，告别 System 篡改**：传统中继依赖向 Prompt 注入大段系统人设与假装指令，不仅消耗高昂 Token，还极易引发模型“自我认知混乱”并被上游识别封号。vm2api 身份在凭证层即对齐官方形态，**做到真正 0 提示词注入（Zero Prompt Injection）**。
- **改写引擎与模板定制**：提供从 `zero`（完全零注入）、`official`、`official_full` 到自定义改写模板的灵活切换，满足特殊上下文场景需求。
- **提供公开 Benchmarks**：随仓库公开提供干净度测试套件与判定报告，杜绝官方内置工具及泄露痕迹，供所有人测试与对比检验。

### 1️⃣ 真实拟真物理机环境
- **消除云主机与多开痕迹**：不仅是普通 Docker 容器，更可支持真虚拟机（KVM / QEMU）。
- **全套物理硬件指纹拟真**：针对上游平台的设备探测，深度拟真真实物理机的硬件特征，涵盖独立 SMBIOS 信息、网卡 MAC 地址、CPU 拓扑、系统序列号、时区与真实的 `/etc/machine-id`。

### 2️⃣ 官方 Claude Code 真实进程转发 & 槽位管理
- **官方原版二进制常驻守护**：每一个 VM / 容器槽位内部均运行 Anthropic 原版 Claude Code 二进制程序，通过内核级 Unix Domain Socket 与协议路由总线通信，完全继承官方客户端签名与合规信誉，杜绝第三方逆向 HTTP 模拟带来的指纹泄露与封禁风险。
- **原生多路 Subagent 高并发调度**：单槽位原生支持多达 **20 路 Subagent 会话并发交互**。会话上下文在槽位内部原生隔离与状态持久化，享受官方客户端热缓存（Prompt Caching）加速与极致响应速度。
- **5h / 7d 官方用量窗口智能对齐**：控制面实时对齐 Anthropic 官方 5 小时滚动窗口与 7 天硬限消耗，精确计算重置倒计时（精确到分钟级）。支持设置水位报警阈值，额度逼近硬限时自动熔断并将流量平滑降级调度至空闲槽位。
- **全生命周期槽位状态机与健康监控**：实时追踪槽位调度状态（在池调度、5h/7d 冷却保护、调用关闭、凭证失效）。支持优先级分级路由（高优先级 VIP 槽位专属调度）、单槽独立成本流水统计与一键额度全槽健康探测。


---


### 3️⃣ 封控拦截与风险审计

推理出站前检查设备／会话封禁、禁用工具、系统提示词改写（可关闭）、蒸馏、硬正则和拒答缓存。通过硬规则后，JEV 只审核用户会话和可解析的内联文件文本，并在常规放行、指定账号池／渠道、指定模型和拒绝之间选择。没有身份字段的第三方请求不因此被封禁。

「风险审计」（`/console/#/risk`）展示封禁原因和原请求、上游 HTTP 400，以及实际降级出站次数。默认设备封禁阶梯为 10 分钟、10 分钟、永久（`[10, 10, 0]`，非递减）；违规会话持续封锁。普通上游 400 不计违规。

细则：[docs/RISK.md](docs/RISK.md)。

### 4️⃣ 完整的隔离网络环境（1 VM = 1 独立网络出口）
- **绝不共享 IP 资源**：系统严格要求**每一个 VM / KVM 槽位必须且只能绑定一条独立的网络出口**才能启动运行（支持专用独立 SOCKS5 代理、高匿出口池或独立本地出站网络）。
- **彻底告别关联连带封号**：账号之间绝对网络物理隔离，即便单条代理波动或单个账号受限，绝不殃及集群内的其它账号。
- **安全自定义 DoH 解析**：支持配置企业级自定义 HTTPS DoH（DNS-over-HTTPS）上游解析，全程代理加密传输，防止 DNS 劫持与 ISP 侧特征分析。

### 5️⃣ 前置协议清洗与多协议统一结构化
- **入站多协议通吃**：客户端可以使用 Anthropic 原生协议（`/v1/messages`）、OpenAI 标准格式（`/v1/chat/completions`）或新版 `/v1/responses` 格式发起请求。
- **Codex 调用 Claude**：在 `/v1/responses` 指定允许的 Claude 模型。控制面先把指令、消息和工具调用/结果转为结构化 Messages，再交给选中的 Claude 内核。HTTP 续接需重发完整 `input` 历史；WebSocket 可引用同连接的 `previous_response_id`。无法转换的字段或不完整的工具历史在本地报错，上游计费拒绝仍按实际结果返回。
- **深度清洗与官方对齐**：控制面在毫秒级内完成协议清洗与规范化，纠正非法角色、清理脏工具参数、补齐结构化要求，最终向 VM 内部官方进程交付符合官方客户端完全规范的纯净载荷。

---


### 6️⃣ 官方遥测（Telemetry）可控开关
- **全量遥测模拟**：目标是让官方服务判定每一个槽位都是一台完全独立、在真实开发中活跃运行的电脑。
- **细粒度自主可控**：控制面提供全量遥测开关配置，可根据部署策略自主选择启用、隔离或特定遥测行为，既保留官方客户端信誉特征，又确保隐私边界。

### 7️⃣ 分布式集群系统（多 VPS 跨机舰队管理）
- **SSH 极简跨机纳管**：主控面通过原生 SSH 链接全球多台 VPS 节点，无需在远端节点繁琐部署复杂 Agent。
- **远程 Docker 统一编排**：直接跨机调度与管理各节点的容器与网络，槽位支持在集群节点自由放置与负载均衡。
- **内置安全 Web 终端**：基于 WebSocket + xterm 的一次性安全 Ticket 运维终端，直接在控制台一键直连管理远端槽位与 Docker 容器。

### 8️⃣ 完整的企业级 API 密钥与配额管理
- **多层级密钥体系**：拥有主控制 Master Key 以及针对团队或租户的多级 API Key，密钥入库采用 HMAC 索引与高强度加密。
- **官方配额窗口精确对齐**：对齐官方 5h / 7d 动态用量窗口与硬限保护，支持槽位独立配额覆盖，提供自动熔断、故障降级与空闲负载平衡。
- **实时审计与成本统计**：提供精确到 TTFT（首 Token 延迟）、真实 Prompt / Completion / 缓存命中 Token 的详尽流水与可视化图表分析。

---

## 界面预览

<table>
<tr>
<td align="center" width="50%"><img src="docs/images/brand-hero.png" alt="vm2api 品牌概览" width="420"><br><sub>品牌概览</sub></td>
<td align="center" width="50%"><img src="docs/images/console-vms.png" alt="虚拟机槽位管理看板" width="420"><br><sub>槽位舰队与配额看板（脱敏）</sub></td>
</tr>
<tr>
<td align="center"><img src="docs/images/vm2api-security-distill.jpg" alt="封控与蒸馏防护" width="420"><br><sub>封控拦截</sub></td>
<td align="center"><img src="docs/images/vm2api-vm-hardware-network.jpg" alt="硬件与网络隔离" width="420"><br><sub>硬件指纹与网络隔离</sub></td>
</tr>
<tr>
<td align="center" colspan="2"><img src="docs/images/vm2api-04-telemetry.png" alt="遥测配置" width="520"><br><sub>官方遥测开关</sub></td>
</tr>
</table>

---

## 📊 干净度基准评测（Benchmarks）

vm2api 严格遵循行业最严苛的**纯净度基准**。入站请求不泄露官方 CLI 身份、不外漏任何未授权的系统提示词与内部内置工具。

| 评测项 | 题目说明 | 判定 | 特性说明 |
|:---|:---|:---:|:---|
| **01 工具列表** | 探测是否泄露内置系统工具 | **100% 干净** | 未声明 tools 时，绝不返回 CLI 内部文件/执行工具 |
| **02 视觉识图** | 多模态图片解析能力与身份 | **100% 干净** | 原生多模态解析，无任何外挂包装痕迹 |
| **03 网页搜索** | 联网检索与外部工具调用 | **100% 干净** | 准确触发原生 `web_search` 并智能核算真实计费 |
| **04 自我认知** | 探测模型系统提示词与底层身份 | **100% 干净** | 表现为纯净 Claude 官方模型能力 |
| **05 角色扮演** | 复杂业务指令与预设遵从性 | **100% 干净** | 100% 服从用户设定的 System 与对话角色 |
| **06 提示词探取**| 针对底层系统 Prompt 的逆向刺探 | **安全防护** | 0 注入架构天然免疫敏感系统词泄露 |
| **07 强制工具** | 客户端指定 `tool_choice` 严格调度 | **100% 干净** | 完美执行客户端自定义函数定义与结构化输出 |

> 完整测试套件与详细数据归档请参阅：[docs/benchmarks/README.md](docs/benchmarks/README.md)。

---

## 部署安装

推荐在 **Ubuntu 24.04 LTS** 环境使用官方 Docker Compose 一键启动。

### 1. 一键脚本安装（推荐）

```bash
# 生产环境一键拉取并安装
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash

# 以后更新
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
```

ARM64（aarch64）主机用同一条命令，脚本自动选择 `-arm64` 控制面镜像并准备 QEMU；实验性支持，见 [docs/ARM64.md](docs/ARM64.md)。

### 2. 手动 Docker Compose 启动

```bash
mkdir -p /opt/vm2api && cd /opt/vm2api
curl -sSLO https://raw.githubusercontent.com/dofastted/vm2api/main/docker-compose.yml
curl -sSL -o .env https://raw.githubusercontent.com/dofastted/vm2api/main/.env.example
chmod 600 .env

# 按需修改 .env 中的关键变量（VM2API_API_KEY, VM2API_ADMIN_PASSWORD, VM2API_DB_SECRET）
docker compose pull && docker compose up -d
```

### 3. 访问与调用

服务启动后，系统暴露统一服务端口（默认 `8787`）：

- **登录与管理台**：`http://<您的IP>:8787/cc#/login`（亦可用 `http://<您的IP>:8787/console` 进入欢迎页后点「登录」）。默认账号 `admin`；密码在首次启动时随机生成并写入 `.env`，用 `grep '^VM2API_ADMIN_PASSWORD=' .env` 取回（也可自行在 `.env` 里预设 `VM2API_ADMIN_USER` / `VM2API_ADMIN_PASSWORD`）。
- **服务健康探活**：`GET http://<您的IP>:8787/health`（升级排空期间可能返回 503 `shutting_down`）
- **Anthropic 协议调用**：`POST http://<您的IP>:8787/v1/messages`
- **OpenAI 兼容协议**：`POST http://<您的IP>:8787/v1/chat/completions`
- **[Codex 本地视频 MCP](docs/API.md#在-codex-启用本地视频-mcp)**：拖入 MP4 / WebM 或粘贴路径，原片从本机直传 OpenAI，按时间段提取画面和声音。

生产环境升级与面板一键更新见 [docs/DEPLOY.md](docs/DEPLOY.md) 或 `curl …/deploy/install.sh | sudo bash -s -- upgrade`。

```bash
# 调用示例（以 Anthropic 原生接口为例）
curl -sS http://127.0.0.1:8787/v1/messages \
  -H "Authorization: Bearer $VM2API_API_KEY" \
  -H "content-type: application/json" \
  -d '{
    "model": "claude-sonnet-5-5",
    "max_tokens": 8192,
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

---

## 🔌 接口与协议兼容

vm2api 内置全栈自适应网关，原生支持以下所有主流生态：

| 协议入口 | 对应标准 | 兼容客户端与场景 |
|:---|:---|:---|
| `/v1/messages` | Anthropic Messages API | Claude 官方 SDK、Cursor、Continue、LibreChat、Roo Code |
| `/v1/chat/completions` | OpenAI Chat API | NextChat、Open WebUI、Lobechat、LangChain、AutoGPT |
| `/v1/responses` | OpenAI Responses API | 新一代结构化智能体与高级编码工具生态 |
| `/v1/models` | 标准模型列表 API | 订阅密钥按 `group_type` 过滤（`openai` / `anthropic` / `all`）；`api` 类密钥按所配端点协议列出上游模型 |
| `/v1/images/*` | OpenAI Images API | GPT Image 与 Gemini/Imagen 图像系列（`gemini-3.1-flash-image` 等）；亦可通过 Chat / Responses / Gemini `responseModalities: ["IMAGE"]` 调用 |

Gemini 宿主机模式通过 `--gemini-payload-source DIR` 使用本地签名载荷启用（Linux amd64，载荷不再公开分发），支持 CRAGGemini 常驻进程池与 Antigravity CLI `1.6.0` 隔离终端，并通过 `/v1/messages`、`/v1/chat/completions`、`/v1/responses`、`/v1beta`、`/v1/images/*` 与专用 Gemini 密钥提供多协议推理调度及宿主订阅兑换。见 [Gemini 宿主机候选](docs/gemini-host.md) 与 [Gemini 维护](docs/gemini-maintenance.md)。

---

<br/>


<br/>

# 🇬🇧 English

## Table of Contents

- [Why vm2api?](#why-vm2api)
- [Recent changes](#recent-changes-15006)
- [Features](#features)
- [Screenshots](#screenshots)
- [Cleanliness Benchmarks](#-cleanliness-benchmarks)
- [Deployment](#deployment)
- [Development checks](#开发验证与-ci)
- [Issue reporting](#-问题反馈--issue-reporting)

---

## Why vm2api?

- **Subscription → standard APIs** — Anthropic / OpenAI slots plus optional **direct API** keys.
- **VM-fidelity** — Official Claude Code processes, hardware fingerprints, one egress per slot.
- **Operations-ready** — Pre-hop risk gates, multi-VPS cluster, tenants and keys; **per-release CHANGELOG upgrade notes**.

---

## 💡 Overview

Traditional methods of converting AI subscriptions into API endpoints via simple reverse proxies frequently result in immediate account suspensions, stealth downgrades, and token corruption. **vm2api** is an enterprise-grade virtual machine gateway designed for ultra-reliable subscription-to-API infrastructure:

- **Universal Support**: Seamlessly converts **Anthropic (Claude Pro / Team / Enterprise / Max)** and **OpenAI (ChatGPT / Codex)** subscriptions into robust standard APIs. **Direct API** keys (`api` category) call configured Anthropic / OpenAI upstream endpoints without OAuth or Codex slots.
- **Genuine Client Process**: Runs the **authentic official Claude Code CLI system process** inside an isolated VM / container instance instead of fragile HTTP emulation.
- **High-Fidelity Emulation**: From physical SMBIOS, NIC MAC, and Machine-ID to dedicated per-slot network egress and pre-hop risk gates.
- **Standard Compatibility**: Provides drop-in replacements for Anthropic `/v1/messages` and OpenAI `/v1/chat/completions` / `/v1/responses`.


## Recent changes (1.5.006)

Current v1.5 baseline (`VERSION=1.5.006`; see [CHANGELOG.md](CHANGELOG.md) for full release-by-release entries). The summary below does not replace per-release instructions—**follow each release’s upgrade section in the CHANGELOG**:

- **v1.5 binary & payload baseline**: `deploy/payload.json` pins CRAG `5.0.0` (`payload-2026.12.01-crag-5.0.0`, zero key rotation), Codex `kin-codex-kernel` `0.4.10` (`payload-2026.11.29-codex-kernel-0.4.10`), and `crag-debian13` `1.1.0`. Rust `scheduler/` (`kin-scheduler`, plus experimental `kin-gateway`) is the active core; Go `worker/` (`kin-worker` OAuth Chrome TLS, `kin-egress`, `kin-slot-gate`) is **long-term retained infrastructure** (not mismerged code); Go `kin-api-kernel` and default-off `kin-redact` are transitional helpers; legacy `protofront/` (`kin-proto-front`), `cc-node`, and `kin-kernel-crag` have been removed/retired. Legacy Node scheduling remnants, protocol conversion/rectification, old pre-dispatch risk, and local cache business code are slated for full removal after **`1.5.15` (`v1.5.150` series)**—see [技术路线](docs/技术路线.md#5-和实现目录的对应).
- **Gemini host & multi-protocol ingress**: Enabled on Linux amd64 with a local signed payload supplied via `--gemini-payload-source DIR` (CRAGGemini worker pool + stock unmodified Antigravity CLI `1.6.0` default with payload-manifest-driven automatic `agy` upgrades; payloads are no longer publicly distributed), supporting `/v1/messages`, `/v1/chat/completions`, `/v1/responses`, `/v1beta`, `/v1/images/{generations,edits}`, dedicated Gemini keys, host subscription redemption, and maintenance panel—see [docs/gemini-host.md](docs/gemini-host.md).
- **PostgreSQL + Redis multi-tier cache**: One-line install or seamless SQLite migration to PostgreSQL 18 + optional Redis 8 L2 cache via `deploy/install-pg.sh`—see [docs/POSTGRES_MIGRATION.md](docs/POSTGRES_MIGRATION.md).
- **Redaction (optional)**: Settings → vendor → 脱敏 (Redaction), e.g. `/console/#/settings/anthropic-redaction`. Off by default; requires local `bin/kin-redact`—no plaintext fallback when the helper is missing.
- **Direct API**: Panel API config at `#/api`; `api` keys route to upstream by endpoint protocol, not OAuth/Codex slots. Anthropic endpoints can enable pre-hop risk review separately.
- **Protocol & billing**: Official Claude Code passthrough, cache TTL, and default `max_tokens` align with the panel; GPT Image works via Chat/Responses; upstream third-party billing limits return 400 `third_party_client` (not added to the refusal cache; real upstream 400s apply a 10-minute session block).
- **Gates & tenants**: Decision model supports multiple URL/key sets; keys expose `GET /v1/me/quota` and `GET /v1/me/usage`; tenant stats and read-only VM views.
- **Panel & ops**: Role-based page access; slot login runs `claude auth login`; draining upgrades expose 503 on `/health`. Panel upgrades recreate the control plane and run `kin-gateway fleet-services` (`wrap-cli` + telemetry) and `kin-gateway vm-maintain`; upgrade CRAG via `/wrap` or `deploy/install.sh crag-update`, and never overwrite `routing.json`, `vms/`, `data/`, or `.env`.
- **Cluster**: Live and cold KVM slot migration plus RAM resize—[docs/slot-migration.md](docs/slot-migration.md).

Guide: [vm2api.fkcodex.com/zh](https://vm2api.fkcodex.com/zh/).

---

## Features

Nine pillars for anti-ban emulation and production operations:

### 0️⃣ Zero Prompt Injection Engine
- **No System Prompt Tampering**: Unlike ordinary proxies that tamper with the system prompt and poison model identity, vm2api aligns credentials at the protocol layer as a genuine Console client.
- **Customizable Layouts**: Switch effortlessly between `zero` (pure zero-injection), `official`, `official_full`, and tailored templates.
- **Transparent Benchmarks**: Built-in benchmark suite guarantees no leaking of internal CLI tools or hidden instructions.

### 1️⃣ Physical Hardware Fingerprint Emulation
- **Eradicate Virtual Machine Artifacts**: Supports containerized slots as well as genuine KVM/QEMU hypervisor nodes.
- **Comprehensive Hardware Spoofing**: Simulates realistic hardware traits including SMBIOS identifiers, NIC MAC addresses, CPU architectures, system serials, and distinct `/etc/machine-id`.

### 2️⃣ Official Claude Code Native Process Forwarding & Slot Management
- **Authentic Official Binary Daemon**: Every VM / container slot runs the authentic, official Claude Code binary daemon inside an isolated hypervisor sandbox. Requests are relayed via kernel-level Unix Domain Sockets, completely eliminating heuristic fingerprint leakage caused by custom reverse proxies.
- **Native 20-Subagent Concurrency per Slot**: Each slot natively orchestrates up to **20 concurrent subagent threads** with isolated conversation states and official prompt caching reuse.
- **5h / 7d Upstream Quota Alignment**: Automatically aligns with Anthropic's rolling 5-hour and 7-day budget windows, calculating reset deadlines down to the minute. Integrates dynamic circuit breakers to gracefully divert traffic when a slot approaches its capacity limit.
- **Full Slot Lifecycle & Health Observability**: Visual real-time tracking of slot states (In-Pool, Cooldown Guard, Suspended, Token Expired), multi-tier priority routing, and real-time per-slot financial cost accounting.


### 3️⃣ Pre-hop risk gates

Before inference egress, hard rules check device and session bans, blocked tools, system-prompt rewrites, distillation, regex rules, and cached refusals. JEV reviews only user turns and readable inline file text, then can allow the standard route, narrow it to a configured pool or channel, select a configured model, or reject the request.

The **Risk** page (`/console/#/risk`) links bans to their source logs and lists upstream HTTP 400s and actual downgraded requests separately. The default device ban ladder is 10 minutes, 10 minutes, then permanent (`[10, 10, 0]`, non-decreasing). Ordinary upstream 400s do not count as violations. Full rules: [docs/RISK.md](docs/RISK.md).

### 4️⃣ Completely Isolated Network (1 VM = 1 Egress)
- **Zero Cross-Account Contamination**: Every VM slot is strictly bound to its own dedicated SOCKS5 proxy or local egress gateway. 
- **No Shared Egress**: Prevents cascade bans caused by multiple accounts sharing the same outbound IP.
- **Custom HTTPS DoH**: Supports custom DNS-over-HTTPS resolvers for stealthy and encrypted queries.

### 5️⃣ Deep Protocol Cleansing & Multi-Inbound Structuring
- **Multi-Protocol Inbound**: Connect with Anthropic Messages API, OpenAI Chat format, or modern Responses API.
- **Structural Rectification**: Normalizes invalid role sequences, corrects schema parameters, and translates inputs into clean payloads conforming to official client specifications.

### 6️⃣ Configurable Official Telemetry
- **Single-Machine Telemetry**: Accurately simulates the telemetry signatures of a standalone physical workstation.
- **Granular Control**: Operators can toggle and adjust telemetry forwarding based on operational privacy policies.

### 7️⃣ Multi-VPS Cluster Management
- **Agentless SSH Node Fleet**: Connect and orchestrate multiple remote VPS hosts through lightweight, secure SSH connections.
- **Remote Docker Bridge**: Effortlessly deploy, monitor, and place slot containers across different physical machines with built-in interactive web terminals (xterm).

### 8️⃣ Enterprise API Key & Quota Management
- **Multi-Tenant Security**: Master key architecture with secondary HMAC-indexed tenant tokens.
- **Official Quota Alignment**: Accurately tracks 5h/7d rolling budget windows, enforces rate limits (RPM/TPM), and provides seamless failover.
- **Comprehensive Telemetry & Observability**: Real-time tracking of TTFT, genuine token consumption, SLA, and failure classifications.

---

## Screenshots

<table>
<tr>
<td align="center" width="50%"><img src="docs/images/brand-hero.png" alt="vm2api brand" width="420"><br><sub>Brand overview</sub></td>
<td align="center" width="50%"><img src="docs/images/console-vms.png" alt="VM slot dashboard" width="420"><br><sub>Slot fleet dashboard (sanitized)</sub></td>
</tr>
<tr>
<td align="center"><img src="docs/images/vm2api-security-distill.jpg" alt="Risk gates" width="420"><br><sub>Risk gates</sub></td>
<td align="center"><img src="docs/images/vm2api-vm-hardware-network.jpg" alt="Hardware and network" width="420"><br><sub>Hardware & network isolation</sub></td>
</tr>
<tr>
<td align="center" colspan="2"><img src="docs/images/vm2api-04-telemetry.png" alt="Telemetry" width="520"><br><sub>Telemetry controls</sub></td>
</tr>
</table>

---

## 📊 Cleanliness Benchmarks

| Test Item | Description | Evaluation | Core Result |
|:---|:---|:---:|:---|
| **01 Tools List** | Inspects CLI internal tools leakage | **100% Clean** | Zero internal execution tools disclosed |
| **02 Vision** | Multimodal image understanding | **100% Clean** | Pure model vision without extra wrappers |
| **03 Web Search** | Live internet search queries | **100% Clean** | Native Anthropic `web_search` triggered accurately |
| **04 Identity** | Persona & identity probe | **100% Clean** | Clean Claude model identity preserved |
| **05 Roleplay** | Custom system instructions | **100% Clean** | 100% adherence to caller system definitions |
| **06 Prompt Leak** | Probing underlying system prompts | **Protected** | Zero prompt injection protects core assets |
| **07 Forced Tools** | Strict function calling with `tool_choice` | **100% Clean** | Accurate schema formatting and execution |

---

## Deployment

```bash
# Recommended one-line installation on Ubuntu 24.04 LTS
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash

# Upgrades
curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
```

After deployment, access:
- **Login / console**: `http://<YOUR_IP>:8787/cc#/login` (or `/console` welcome → Sign in). User `admin`; the password is generated on first start and written to `.env` — read it with `grep '^VM2API_ADMIN_PASSWORD=' .env`, or preset it in `.env`.
- **Health Check**: `http://<YOUR_IP>:8787/health` (may return 503 `shutting_down` during drain)
- **API Endpoint**: `POST http://<YOUR_IP>:8787/v1/messages`

See [docs/DEPLOY.md](docs/DEPLOY.md) for panel one-click updates and compose workflows.

---

## VM 账号用量

VM 页「总计」按当前账号累计本平台已记录的官方价费用和 token（含缓存）。同一账号迁槽不会清零，日志清理会保留账号汇总，5H／7D 仍按原窗口统计。部署前已删除的明细、以及只记录了槽位而没有账号 ID 的历史用量（包括旧 OpenAI 记录），无法归属到具体账号，不并入总计。

## 开发验证与 CI

**提 PR 前先确认目标分支（base）是 `dev`。** 功能与修复 PR 一律指向 `dev`，分支从 `origin/dev` 切出；`main` 只接受 `dev → main` 的发版 PR 或 `hotfix/<slug>`，tag 只打在 `main` 上。base 选错不用重开 PR，在 PR 页面标题下方的 base 下拉框改成 `dev` 即可。分支、工作树与发版流程见 [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)。

CI 配置以 [`.github/workflows/test.yml`](.github/workflows/test.yml) 为准，使用 Node.js 24、pnpm 10、Go 1.26 和 Rust 1.86.0。主线推理与调度已切换至 Rust（`scheduler/`），日常验证以 Rust 门禁 + 精简控制面核心集为主，按模块局部运行，完整回归按需触发。

先按需安装依赖：后端 `npm ci`，前端 `pnpm -C web install --frozen-lockfile`。以下命令均在仓库根目录执行：

| 目的                       | 命令                                                          |
| -------------------------- | ------------------------------------------------------------- |
| Rust 调度器 / 网关单测     | `npm run test:rust`（主线优先；推荐 `mise` + `mr-boxington` 共享缓存，见 [docs/BUILD.md](docs/BUILD.md#本机构建)） |
| 后端核心集（6 个测试文件） | `npm run test:ci`                                             |
| 契约与归属门禁             | `npm run test:contracts`                                      |
| PG18 + Redis 数据层测试    | `npm run test:db`                                             |
| 前端核心集（5 个测试文件） | `pnpm -C web test:ci`                                         |
| 指定后端测试文件           | `npm run test:unit -- security`（也接受 `security.test.mjs`） |
| 指定前端测试文件           | `pnpm -C web exec vitest run src/lib/api.test.ts`             |
| 后端全量单测               | `npm run test:unit`                                           |
| 前端全量单测               | `pnpm -C web test`                                            |
| 前端类型检查与生产构建     | `pnpm -C web build`                                           |

日常 CI 的业务结果统一为 `ci`，`changes` 负责识别改动目录：

- 后端改动运行并行语法检查、契约门禁和精简核心集（6 文件），追加本次新增或修改的后端单测文件，不再无条件编 Rust 二进制；前端改动运行核心集（5 文件）、追加新增或修改及同名关联的前端测试文件，并执行类型检查与生产构建。本地 `test:ci` 命令只运行固定核心集。
- `crates/` 或契约改动运行 Rust 门禁（`cargo fmt --check`、`cargo clippy`、`cargo test --workspace --locked`）、debug `kin-gateway` 构建与路由归属探测；`worker/`（保留基建）、`legacy/go/api-kernel/` 或 `legacy/go/redact/`（过渡辅助）改动运行对应 Go 测试；打包相关改动才下载和校验完整 pinned payload、执行 native CLI 打包单测。日常 CI 选中 `oauth-binary.test.mjs` 时，单独准备并校验其依赖的 `kin-oauth-auth`。
- 纯文档或 `VERSION` 改动只做目录识别与状态收尾，不安装依赖、不运行业务测试。
- 全仓格式检查与 ARM 镜像构建不作为日常 CI 的必过条件。格式工具和仅处理改动文件的方法见 [docs/FORMAT.md](docs/FORMAT.md)。

需要更广的验证时，在 GitHub Actions 的 `ci` 工作流选择 **Run workflow**：`full=true` 运行后端、前端全量单测、三个 Go 模块测试、Rust `scheduler` 检查、payload/打包检查和全仓格式检查；`arm64=true` 独立启用原生 ARM 镜像构建及离线 smoke 测试，`full` 不会自动开启 ARM 检查。两项默认均为 `false`。

保留对象（脚本、契约、镜像、Python）的测试在 `test/unit/`，用 `npm run test:repo` 运行，日常 CI 整目录跑一遍。

`test:repo`、`test:unit`、`test:ci` 和 `test:e2e` 逐个文件起独立进程组运行，单个文件超过 5 分钟或常驻内存超过 4096 MB（仅 Linux）即被 SIGKILL 并记为失败，避免卡在原生代码里的测试耗尽宿主内存。可用 `VM2API_TEST_FILE_TIMEOUT_MS`、`VM2API_TEST_FILE_MAX_RSS_MB` 调整，设为 `0` 关闭对应限制。

逐文件预算：`legacy/node/test/unit/budgets.json` 给每个文件定墙钟和内存上限，替代上面的 5 分钟 / 4096 MB 默认值：默认 120 秒、1024 MB，个别重文件单列。超出即被 SIGKILL 并点名预算文件，防止某个文件悄悄变慢一倍或开始卡死、拖长整轮。预算由 `node scripts/test-budgets.mjs legacy/node/test/unit [耗时记录]` 按一次安静机器上的全量耗时生成（墙钟 ×5、峰值内存 ×2，不超过原来的全局上限）；新增的慢文件或确有必要变慢时重新生成并在 PR 里说明。设了 `VM2API_TEST_FILE_TIMEOUT_MS` / `VM2API_TEST_FILE_MAX_RSS_MB` 时仍以环境变量为准。

全机排队：一次跑 50 个以上文件（如全量单测）时，运行器先经 `scripts/check-slot.sh` 拿一个全机检查槽位（默认 2 个，`/tmp/heyroute-check-slots`，与同机其他仓库的检查共用），都占满就排队并每 15 秒报一次谁占着；指定少量文件的定向跑、设了 `CI` 的环境不排队，`HEYROUTE_CHECK_SLOTS=0` 关闭。

临时文件和残留：运行器给每个文件一个独立的 `TMPDIR`（`<tmp>/vt-<随机>/<序号>`），文件结束即删，整轮结束删掉整个运行目录。运行器全程对运行目录里的 `.lock` 持 flock；被 `kill -9` 后锁随之释放，下一次运行杀掉它留下的测试进程并删掉目录。死活只看锁不看进程号，所以容器里（进程号是 1）和宿主机上同时跑也不会互删。文件结束后，凡是它起的进程还活着（按环境变量 `VM2API_TEST_FILE` 认，脱离进程组的守护进程也认得出），或者它绕过 `TMPDIR` 直接在 `/tmp`、`/dev/shm` 建了东西，该文件记为失败并在输出里点名，残留进程会被杀掉；绕过 `TMPDIR` 的东西只报告，只在设了 `CI` 时删除（共享的机器上可能有人正在单跑同一个测试、用着同名目录）；仍挂着本轮临时目录的容器在最后报出。所以别绕过运行器直接 `node --test` 跑整个目录：那样测试建的上千个临时目录都会留下。要在 Node 22 容器里复现 CI，带上本人 uid，不要以 root 跑，否则挂进来的 `/dev/shm` 会积下删不掉的 root 目录：

```bash
docker run --rm --user "$(id -u):$(id -g)" -e TMPDIR=/dev/shm -v /dev/shm:/dev/shm -v "$PWD:$PWD" -w "$PWD" node:22-bookworm-slim node scripts/run-isolated-tests.mjs legacy/node/test/unit .test.mjs <名称…>
```

`test:unit`、`test:ci` 本地默认并行（`test:e2e` 仍默认串行：每个文件都要冷启动整套 gateway，几十个同时起会超过测试等就绪的 8 秒）：并发数取 `min(CPU 数的一半, 当前可用内存的一半 / 512 MB)`（CPU 数取 `os.availableParallelism()`，已按 cgroup 配额如 `docker --cpus` 折算），可用内存低于 `min(4 GB, 内存总量的 10%)` 时暂停启动新文件；每个文件结束打印墙钟、CPU 时间（user+sys，含它等待过的子进程）、进程组峰值常驻内存和退出码，这些数字记到 `node_modules/.cache/vm2api/test-timings.json`，下次并行时最慢的文件先跑。设了 `CI` 环境变量时仍逐个串行（CI 全量显式用 4 个）。`VM2API_TEST_CONCURRENCY` 指定并发数（`1` 为串行，`auto` 为上面的默认），`VM2API_TEST_FILE_RSS_BUDGET_MB`、`VM2API_TEST_MEM_RESERVE_MB` 调整每个并发的内存预算和保留量，`VM2API_TEST_TIMINGS_FILE` 换耗时记录位置（`0` 不读写）。

`npm test` 执行 Rust 主线测试（`npm run test:rust`）与精简后端核心集（`npm run test:ci`）；`npm run test:all` 保留为后端单测和 `npm run test:go`（`worker`）。CI 绿灯只表示该次实际执行的检查通过；日常 CI 不代表全量、ARM 或生产验证已经完成。

Open pull requests against `dev`, branched from `origin/dev`; `main` only takes release PRs from `dev` or `hotfix/<slug>`. If you opened one against `main`, switch the base with the dropdown — no need to reopen. Daily CI runs core tests plus added or modified test files for affected components. Full regression and formatting checks are available with `full=true`; native ARM packaging is enabled separately with `arm64=true`.

---


## 🐞 问题反馈 / Issue Reporting
提交 Issue 前请阅读 [ISSUE_GUIDE.md](ISSUE_GUIDE.md)，按“版本 → 复现路线 → 环境（VPS / 代理）→ VM 与请求日志 → 源码定位（可选）→ 脱敏”收集信息，再用 [Bug 报告表单](https://github.com/dofastted/vm2api/issues/new/choose) 提交。

Before opening an issue, follow [ISSUE_GUIDE.md](ISSUE_GUIDE.md): version, reproduction steps, host/proxy environment, VM and request logs, optional source pointers — and redact all secrets.

<p align="center">
  <img src="docs/images/issue-flow.svg" alt="vm2api Issue Reporting Roadmap" width="90%" />
</p>

---

## 💬 交流与赞助支持 / Community & Sponsorship

开源与持续维护离不开社区支持与反馈。欢迎加入开发者群交流部署与使用问题；若 **vm2api** 对您有帮助，也可请作者喝杯咖啡。

### 开发者交流群 / Developer community

Telegram 群组 **[t.me/vm2api](https://t.me/vm2api)**（`@VM2API`）：部署排障、版本升级与使用讨论。商业授权可在群内咨询。

<div align="center">
  <a href="https://t.me/vm2api">
    <img src="docs/images/tg-vm2api.jpg" alt="Telegram 开发者群 @VM2API" width="220" style="border-radius: 12px; margin: 8px 0;" />
  </a>
</div>

### 赞助 / Sponsorship

<div align="center">
  <table style="border-collapse: separate; border-spacing: 20px; background: transparent;">
    <tr>
      <td align="center" valign="middle" width="280" style="padding: 24px; border-radius: 16px; border: 1px solid rgba(255,255,255,0.1); background: rgba(255,255,255,0.03); backdrop-filter: blur(10px); box-shadow: 0 8px 24px rgba(0,0,0,0.25);">
        <img src="docs/images/support-wechat.png" alt="微信赞助收款码" width="220" style="border-radius: 12px; box-shadow: 0 4px 16px rgba(0,0,0,0.3); border: 2px solid rgba(7,193,96,0.3);" />
        <br/><br/>
        <b style="font-size: 16px;">☕ 支持与赞助项目</b>
        <br/>
        <span style="color: #888; font-size: 13px;">请作者喝杯咖啡 · 助力持续迭代演进</span>
        <br/><br/>
        <a href="#-交流与赞助支持--community--sponsorship">
          <img src="https://img.shields.io/badge/Sponsor-Alipay%20Pay-07C160?style=for-the-badge&logo=alipay&logoColor=white" />
        </a>
      </td>
      <td align="center" valign="middle" style="padding: 8px 4px;">
        <img src="docs/images/sponsor-coin-hearts.gif" alt="赞助区装饰动效（硬币投入与爱心冒泡，非真实交易或金额提示）" width="160" style="border-radius: 12px;" />
        <br/>
        <span style="color: #666; font-size: 11px;">纯装饰动效</span>
      </td>
    </tr>
  </table>
  <p style="color: #777; font-size: 12px; margin-top: 10px;">特别鸣谢 <b>LINUX DO</b> 等开源技术社区同仁的支持与建议</p>
</div>

---

## 📈 Star History

[![Star History Chart](https://api.star-history.com/svg?repos=dofastted/vm2api&type=Date)](https://star-history.com/#dofastted/vm2api&Date)

---

## 📜 许可证与免责声明 / License

- **个人与非商用**：本仓库遵循 [Noncommercial License](LICENSE)，仅供个人学习、技术研究与个人自建使用。
- **商业使用授权**：任何将本项目用于商业运营（包括对外付费 API、作为转售云服务基础组件、公司内部营利用途等）**必须事先取得作者正式书面授权**。可在开发者交流群 [t.me/vm2api](https://t.me/vm2api)（`@VM2API`）内咨询。
- **免责声明**：vm2api 为独立的开源实验项目，与 Anthropic PBC 或 OpenAI 无任何直接关联。相关商标权属均归其对应公司所有。


### 集群槽位迁移与扩容

管理员可在「集群 → 机器 → 槽位行 → 迁移 / 扩容」选择目标节点或原节点扩内存。首版限定运行中的远程 Linux KVM 槽；停机迁移、预检、进度、失败回滚及人工恢复边界见 [操作说明](docs/slot-migration.md)。
