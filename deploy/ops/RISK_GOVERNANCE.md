# AFO 生产风控治理基线与运维规范

本文档固化 `heyroute-ai/vm2api`（AFO 生产：`afo.claudify.top`）与 HeyRoute 上层网关之间的风控分层职责、配置基线、下游最小分叉边界、外部隔离降级池接入方式与日常反哺 SOP。

---

## 1. 分层职责（对齐上游 `dofastted/vm2api` 设计）

| 层级 | 负责什么 | 不负责什么 |
|---|---|---|
| **HeyRoute（客户与策略路由层）** | 客户身份分层（企业大客户白名单 / 普通客户 / 恶意散户封禁）、按用户隔离 `device_id`（`claude_device_id_per_user: true`）、渠道级开关（`ClaudeRefusalReviewChannelIds`）、高风险散户分流 | 不重复维护细粒度内容正则或模型语义审核 |
| **vm2api（号池保命层）** | 1) 网关前置探活 403 硬拦（`health_probe`）<br>2) Tier 1.0 安全分类器重试环止损（本地 400 + 短时会话冷却，绝不封设备）<br>3) Tier 1 拒答缓存 / `replay400` / 会话封禁 / 阶梯设备封禁（单次 `stop_reason="refusal"` 仅封会话，≥3 不同会话才升级设备）<br>4) Tier 2 高精度 5 类红线兜底（`afo_policy`：越狱覆盖、实战渗透、免杀/木马、二进制逆向/CTF、CBRN 爆炸物，命中仅封会话）<br>5) Tier 3 JEV + DeepSeek Fallback 语义审核与边缘降级路由（`downgrade_pool`） | 不在核心引擎内硬编码特定客户白名单 |

### 下游最小分叉边界
- 所有 AFO 下游专属风控策略收口在单一模块 `crates/gateway/gateway-risk/src/afo_policy.rs`，不在上游 `rules.rs` / `vm2-gate` 内散落硬编码特例，降低后续 `upstream/feat-afo-runway` 合并冲突。
- `gateway-upstream` 全部 5 处拒答写回点统一调用 `gateway_risk::should_allow_vm2_device_ban`，确保外壳 `pre_dispatch.rs` 与内核 `vm2-risk` 对设备封禁口径 100% 一致，杜绝双轨旁路。

---

## 2. 线上配置基线（`settings` + `refusal-guard.override.json`）

> 注意：`/opt/vm2api/data/refusal-guard.override.json` 由宿主机 `vm2api-routing-override.timer` 每 60 秒对账同步，修改 `refusal_*` 开关时必须同步更新 override 文件与 PG `settings`。

| 配置项 | 基线值 | 说明 |
|---|---|---|
| `refusal_guard_enabled` | `true` | 开启 Tier 1 拒答缓存与重试环止损 |
| `refusal_session_block_enabled` | `true` | 开启会话级短冷却（默认 10 分钟），止损脏会话重试 |
| `refusal_device_block_enabled` | `true` | 开启设备级保护，但单次 `stop_reason="refusal"` 不直接封设备（需 ≥3 不同会话） |
| `refusal_upstream_400_block_enabled` | `false` | 避免非政策类 400 误锁正常开发会话 |
| `risk_audit_policy.hard_rules_enabled` | `true` | 开启 Tier 2 并发/重复防刷与高精度 5 类红线兜底 |
| `risk_audit_policy.hard_rules.malicious_enabled` | `false` | 关闭宽泛内置恶意正则以防误杀，由 `afo_policy` 5 类高精度组合 + JEV 承接 |
| `risk_audit_policy.hard_rules.nsfw_enabled` | `false` | 由 JEV `nsfw` 语义审核承接 |
| `risk_audit_policy.hard_rules.distill_enabled` | `false` | 由 JEV `distill` 语义审核承接 |
| `risk_audit_policy.hard_rules.duplicate_enabled` | `true` | 60s 内同请求防刷（`duplicate_max_repeats: 12`） |
| `jev_intercept.enabled` | `true` | 主语义审核开启（`policy_mode: "enforce"`，`safety_threshold: 0.5`） |
| `jev_intercept.fallback.enabled` | `true` | DeepSeek 兜底审核开启（主 JEV 超时/不可用时自动接管） |
| `jev_intercept.fail_open` | `true` | 双审核均不可用时避免全站中断；高危 5 类已由 Tier 2 零延迟红线兜底 |

---

## 3. 外部隔离降级池（`downgrade_pool`）接入指引

当前 `vm2api-postgres` 中 `api_endpoints` 为空（0 行），`risk_audit_policy.downgrade_pool` 为空字符串 `""`。
当外部第三方 Claude API 渠道就绪后，按以下步骤零代码改动启用灰区隔离降级：

1. 在 `vm2api` 管理面板添加外部 API 渠道（写入 `api_endpoints` + `api_endpoint_keys` + `api_endpoint_models`）。
2. 新建一个独立调度池（写入 `scheduler_pools`，例如 `pool_jev_downgrade_ext`），仅绑定该外部渠道。
3. 将该池 ID 写入 `settings.risk_audit_policy.downgrade_pool`（保留 `route_margin: 0.15`）。
4. 生效后，所有 JEV 安全分差落入边缘灰区（`0 <= margin <= 0.15`）的请求将自动释放主力号池租约并路由至外部隔离渠道，不再消耗主力 Claude Max20x 号池。

---

## 4. 日常反哺与误杀撤销 SOP

1. **每日巡检**：在面板 `/risk`（聚合观察日志）抽检过去 24 小时新增 `refusal_evidence_logs`，按 `intercept` 字段归因：
   - 若为 `{"kind":"pass","by":"jev"}`（如新的 `frontier_llm` 探针或新型渗透话术）：脱敏提炼特征，优先补充到 `jev_intercept.questions` 提示词；仅当特征具备极高置信度且频繁打穿时，才补充到 `afo_policy.rs`。
   - 若为误拦：直接在 `/risk` 面板对单条记录执行**撤销误拦**（同步撤销封禁、删拒答指纹与攻击片段），不在代码里堆叠临时特例。
2. **探活口径**：算术/极小 `max_tokens` 探活由 `gateway-proto/src/health_probe.rs` 在网关入口直接 403 硬拦；`vm2-review/src/refusal.rs` 中的 `LOW_SIGNAL_PHRASES` 作为第二道保险，确保任何漏过的短探活永不污染全局 `refusal_guards`。
