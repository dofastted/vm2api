# Gemini TTFT 实测与代理地区/工程优化经验沉淀

记录日期：2026-12-23 ～ 2026-12-24  
环境：`lax-vm2api-control-01`（`45.58.174.2`），宿主机位于洛杉矶；`vm2api-green`（`v2.0.253-remediation-blockedby`）+ `vm2api-gemini.service`（`craggemini 0.6.60`）

---

## 一、核心结论速览

1. **最大性能杠杆不是代理 RTT，也不是账号新旧，而是「代理出口地区 / 落入的 Google 推理集群」**：
   - 美西低 RTT 代理（`21–98ms`，CA / AZ / MI）稳定慢在 **`4.46s–4.87s`**（`≤3s` 达标率 `0%–3.7%`）。
   - 美东 / 加拿大高 RTT 代理（`240–360ms`，VA / NJ / MD / NY / ON）稳定快在 **`2.20s–2.67s`**（`≤3s` 达标率 **`71.4%–100.0%`**）。
   - **反直觉但已实锤**：将 5 个慢号迁到美东/加拿大分散代理后，同一账号 `gemini-4-neon` 短流式 `p50_ttft` 直接砍半（**−1.97s ～ −2.62s，−42% ～ −54%**），且 5/5 零封禁、零报错。
2. **账号新旧无速度差异**：控制模型/提示词/流式变量后，老号（`≤2026-12-20`，`p50=4,177ms`）与新号（`≥2026-12-21`，`p50=4,158ms`）仅差 `19ms`。
3. **Rust 网关本身几乎零损耗**：`request_attempts.scheduling_ms` 仅 `1–2ms`，`queue_wait_ms` 为 `0ms`。
4. **模型与思考档位物理边界（本机 Mac 直连 `agy --effort low`，10 轮/模型）**：
   - `Gemini Helium (Low)`：`p50=1.509s`（`10/10 ≤ 3s`）— **唯一稳进 3s**
   - `Gemini Hydrogen (Low)`：`p50=1.706s`（`8/10 ≤ 3s`，有 `14s/45s` 长尾）
   - `Gemini Neon (Low)`：`p50=2.592s`（`8/10 ≤ 3s`）
   - `Gemini Carbon (Low)`：`p50=6.127s`（`0/10 ≤ 3s`）

---

## 二、真实数据证据

### 1. 本机 `agy` A/B 实测（`effort` 与 `verbosity`）
提示词：`"用两句话解释什么是 HTTP 304"`，模型：`gemini-4-hydrogen`（每组 3 轮）

| 组别 | 中位数 TTFT | 平均 thinking tokens | 平均输出 tokens |
| :--- | ---: | ---: | ---: |
| `medium` + `verbosity=high` | `2.649s` | `202.3` | `281.7` |
| `low` + `verbosity=high` | `1.791s` (−32%) | `40.3` | `111.0` |
| `low` + `verbosity=low` | `1.500s` (−43%) | `43.0` | `96.3` |

### 2. 线上 `low` vs `high` 同账号对照（`2.0.252` + `0.6.59`）
- `gemini-4-hydrogen`（`gemini-ca1eb23`）：`low` `4.373s` (`out=368`) vs `high` `5.794s` (`out=656`) → **`low` 快 `1.42s`**。
- `gemini-4-neon`（`gemini-83f22b6`）：`low` `4.778s` (`out=340`) vs `high` `6.013s` (`out=517`) → **`low` 快 `1.24s`**。
- **关键口径提醒**：`usage_logs.first_token_ms` 记录的是**上游首块（可能含思考块）**，客户端真实看到首个可见字符（`delta.content`）还要再等思考结束（`high` 多等 `1.7s–2.2s`，`low` 多等 `0.4s–0.9s`）。

### 3. 代理地区迁移前后累计战绩（`gemini-4-neon`, `stream=1`, `input_tokens < 500`）

| 账号 | 迁移路线 | 换绑前 `p50` | 换绑前 `≤3s` | 换绑后 `p50` (`n`) | 换绑后 `avg` | 换绑后 `p90` | 换绑后 `≤3s` |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `gemini-b8a9ee6` | `68ms` → **US/VA · NTT** (`px-c110eb1d`) | `4,818ms` | `0.0%` | **`2,246ms`** (20) | `2,298ms` | `2,786ms` | **`100.0%`** |
| `gemini-3f36b13` | `98ms` → **US/NJ · Comcast** (`px-381a3620`) | `4,459ms` | `3.7%` | **`2,262ms`** (42) | `2,442ms` | `3,116ms` | **`83.3%`** |
| `gemini-ca1eb23` | **US/CA** → **US/MD · RCN** (`px-f3ac7ae7`) | `4,874ms` | `0.0%` | **`2,464ms`** (14) | `2,539ms` | `3,153ms` | **`71.4%`** |
| `gemini-ad4f1cc` | **US/AZ** → **US/NY · Cogent** (`px-ae3d1644`) | `4,638ms` | `0.0%` | **`2,549ms`** (16) | `2,719ms` | `3,737ms` | **`81.3%`** |
| `gemini-e3a3363` | `67ms` → **CA/ON · Rogers** (`px-43ac1214`) | `4,640ms` | `0.0%` | **`2,656ms`** (18) | `2,513ms` | `3,246ms` | **`72.2%`** |

全池 `gemini-4-neon (medium, stream=1)` 也从换绑前 `p50=4,553ms`（`17.4% ≤ 3s`）稳步压到了 **`p50=2,728ms`（`57.4% ≤ 3s`，`att=1.00`）**。

---

## 三、哪些优化「有效」vs「收益有限」

| 优化项 | 实测结论 | 建议 |
| :--- | :--- | :--- |
| **迁出美西低 RTT → 美东/加拿大分散代理** | **最大收益（−2.0s ～ −2.6s）** | **强烈推荐**，按「一州/省、一 ISP、一独立 `/24`」分批迁移 |
| **客户选对模型/档位（`helium`/`hydrogen` + `low`）** | **极大收益（−1.2s ～ −3.0s）** | 延迟敏感流量优先 `helium`/`hydrogen` + `low` |
| **热态预热槽位（`min_warm_slots`）** | 消除突发冷启动（`~2.7s`） | 内存富裕宿主建议随并发上限调高 |
| **长尾短冷却（`first_byte_timeout` / `admission_unavailable`）** | 防止连环切号白等 `15s–50s` | 已在本地写好补丁（见 `health.rs`），需合入 Rust 发版分支 |
| **`verbosity: "low"`** | 本机省 `~0.29s`；线上 `craggemini` 链接下收益不显著，但无副作用 | 可配置保留；已用 systemd `ExecStartPre` 守卫防发版覆盖 |
| **代理 `latency_ms` 越小越快（误区）** | **证伪**：洛杉矶宿主测美西 `21–84ms` 反而落入 Google 慢集群 | 选代理必须以**真实流式 TTFT** 为准，不能只看 ICMP/probe RTT |

---

## 四、防风控换绑规范与持久化经验

### 1. 代理分散换绑 4 条硬约束
- **一 `/24` 网段最多 1 个活跃 Gemini 账号**（优先选池内未用过的全新 `/24`）。
- **分散州/省与运营商（ISP）**：不要全堆在同一个州/ASN（如避开扎堆的 `US/Wyoming ST Network LLC` 或已占满的 `MD/RCN`）。
- **避开不稳定动态代理**：如 `isp.decodo.com` 实测曾触发连续 `503 gemini_upstream_unavailable`，换绑后必须跑 `proxy/probe` + `models` + `2 条 test-chat` 校验，失败立即回滚。
- **分批灰度**：每批 3–5 个观察 12 小时，确认零 `VALIDATION_REQUIRED` / `403`。

### 2. 防发版覆盖的临时持久化方案（`lax-vm2api-control-01`）
在补丁合入正式 Rust 发版分支前，通过幂等脚本 + systemd drop-in 保证 `vm2api-gemini.service` 每次重启不丢配置：
- 脚本：`/etc/vm2api/ensure-gemini-verbosity.py`（先 `py_compile` 校验再原子替换；若上游已原生支持则自动跳过）。
- drop-in：`/etc/systemd/system/vm2api-gemini.service.d/verbosity-override.conf`：
  ```ini
  [Service]
  ExecStartPre=+/usr/bin/python3 /etc/vm2api/ensure-gemini-verbosity.py
  ```
- 上游正式合入后撤销：`rm -f /etc/systemd/system/vm2api-gemini.service.d/verbosity-override.conf /etc/vm2api/ensure-gemini-verbosity.py && systemctl daemon-reload`。

### 3. 垃圾清理与安全回收经验
- 清理 `/var/lib/vm2api-gemini/gemini-*` 孤儿目录前，**必须同时核验**：① 不在 `environments.json`；② 无任何 `ps` 进程引用；③ 先 `tar.gz` 归档再删。本次已归档并清理 `180` 个孤儿目录（`291 → 111`）。
- 清理 `scheduler_credential_health_states` 孤儿记录前，先导出 JSON 备份再按 `NOT EXISTS (accounts ... deleted_at IS NULL)` 删除。本次已清理 `73` 条 Claude 孤儿记录（`91 → 18`）。
- 归档路径：`/opt/vm2api/backups/garbage-cleanup-20261223-202431/`。

### 4. 高并发下仍需持续关注的风险
- `gemini-4-neon xhigh` 突发大流量（实测可达 **`5,589 req/h`**）会明显抬高 `account_quota_exhausted`、`gemini_submission_uncertain`、`gemini_operation_busy` 切号率与 `xhigh` 本身的 TTFT（`9.5s`）。这部分已单独交给调度优化工作流跟进。
