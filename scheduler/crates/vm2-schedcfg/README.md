# vm2-schedcfg（TOPO）

Node `SchedulerRuntime.buildConfigSnapshot`（src/lib/scheduler/scheduler-runtime.mjs:3024）的移植：
从槽摘要、Gemini 环境、调度池、账号、routing 构造嵌入式调度引擎的 `ConfigSnapshot`，外加 Node 决定
「什么时候重建」的漂移检查和由记录推得的基线遥测。纯函数，不依赖 vm2d，不做 I/O（CRAG manifest
回退读盘除外，与 Node 相同）。

| 模块 | Node 来源 |
|---|---|
| `build_config_snapshot` | scheduler-runtime.mjs:3024-3624 |
| `claude` | :3073-3223 槽循环；`findAccountForVm` :1078、`collectVmHealthCapabilities` :1413、`buildVmRuntimeCapabilities` :1463、`buildActiveHoursWindow` :753 |
| `tier` | `resolveClaudePlanTier` :731、`resolveGeminiNodeScheduleLevel` :1029、`resolveGeminiAutoResetAtMs` :1004 |
| `gemini` | :3225-3279 Gemini 环境循环（`gemini_env:<id>`、`__platform__`） |
| `pools` | DB 池映射 :3334、虚拟池 :3428-3596、`resolveGlobalPromptPolicy` :1115、`buildAnthropicQuotaPolicy` :774 |
| `drift` | `#computeAutoTierSignature` :4385、`#needsGeminiMembersConfigSync` :2751、日会话闸比较 :4453 |
| `telemetry` | `buildTelemetryBatch` :3630 的记录部分、`vmProxyReady` :454、`geminiUnschedulableReason` :836 |
| `gate`（TELEM） | node-gates.mjs:107 `claudeNodeGate`、schedule-eligibility.mjs（凭据 / 代理同步 / 运行态闸）、`#claudeNodeGateReason` :3909、`effectiveMaxConcurrency`（pool-scheduler.mjs:1480）、`extractQuotaDetailsForVm` :657、`readWorkerProxyEndpoint` / `readWorkerEgressMode`（vm-runtime.mjs:909/:920） |
| `telemetry::build_live_telemetry`（TELEM） | `buildTelemetryBatch` :3630 全部 Claude 字段（节点闸、宿主内存、CRAG 授权、外部在途、额度、kernel_busy） |
| `gemini_envs` | gemini/scheduler.mjs `updateCachedEnvironments` :3968 + `listEnvironments` :4633 |
| `list_vms` | vm-registry.mjs `listVms`（`summarizeVm` 用 vm2-panel 的移植） |

Gemini 节点键 `gemini_env:<id>` 与属主哨兵 `__platform__` 与 vm2-gemini G3 调度请求
（`dispatch.rs` 的 `allowed_node_keys` / `owner_id_for_rust_scope`）一致。

## 测试

```
VM2_DIFFTEST_NODE_MODULES=<abs>/.cache/vm2-merge-201201/node_modules \
  bash .cache/vm2-rust/tools/lbuild.sh topo vm2-rust-topo -- test -p vm2-schedcfg
```

黄金文件（Node 真实函数、假时钟 2026-12-11T04:00Z、合成数据）：`snapshot_*.json` 43 例（每例比两次：
用 Node 的 listVms 摘要、用原始记录经 `list_vms`），`drift_reasons.json` 14 例，`telemetry_baseline.json`
26 例，`telemetry_live.json` 16 例 / 86 条更新（TELEM：真 `buildTelemetryBatch` + 真 PoolScheduler / AccountQuota / kernelFaults / 宿主内存压力 / worker.json），`gemini_list_environments.json` 2 视图 / 17 个环境。`VM2_DIFFTEST_REGEN=1` 重新生成。
差异登记见 DIFFERENCES.md。
