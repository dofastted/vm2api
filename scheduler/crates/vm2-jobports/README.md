# vm2-jobports（S9b：S9 后台循环端口的生产实现）

vm2-slotjobs（S9）把 Node 的槽后台循环做成纯逻辑 + trait；本包给其中「还没人实现」的端口写生产实现，
vm2d `wire/jobs.rs` 的 `s9b_loops()` 只做接线。放独立 crate 的理由：实现的是 vm2-slotjobs 的 trait（vm2-hostports
不依赖它），且不动 I2 写好的文件；Docker 一律复用 I2 的 `DockerHosts`/`SlotDocker`（本机 + 节点 SSH）。

## 端口状态（vm2-slotjobs 全部端口）

| 端口 | 状态 | 实现 / 去处 |
|---|---|---|
| `SlotRecords` | vm2d 已接（I1） | `wire::jobs::FileRecords` |
| `ContainerPort` | vm2d 已接（I1） | `wire::jobs::EngineContainers`（本机 Engine） |
| `KernelPort` | vm2d 已接（I1 + I1b） | `wire::jobs::UdsKernel`：health 走 UDS，ensure/restart 走 I2 `KernelSupervisor` |
| `BootPort` | vm2d 已接（I1） | `wire::jobs::LifecycleBoot`（出口只保持或拒绝） |
| `RefreshPort` | vm2d 已接（I1） | vm2-oauth `RefreshMonitor` |
| `NodeHooks` | **S9b** | `cluster::ClusterNodeHooks`（看门狗、复活、容量、内存压力共用） |
| `SchedulerHooks` | **S9b（vm2d 内）** | `wire::jobs::EngineSchedulerHooks`（嵌入调度器的 inflight、排空等待、遥测） |
| `RestartPolicyPort` | **S9b** | `restart_policy::EngineRestartPolicy` |
| `CgroupPort` | **S9b** | `cgroup::CgroupPortImpl(DockerCgroups)` |
| `SlotShell` | **S9b** | `shell::HostSlotShell` |
| `GuardRecover` | **S9b** | `recover::LifecycleGuardRecover`（vm2-slot 新增 `recover_with`） |
| `StopPort` / `WatchdogReset` | **S9b** | `reaper::RuntimeStop` / `reaper::WatchdogResetPort` |
| `KernelInstallResumePort` | **S9b** | `install::InstallResume` + `install::KernelopsInstall`（S6c 安装器） |
| `CatalogPort` | **S9b**（models.dev 半边；上游目录半边等 P10 `ModelCatalog` 的生产实现） | `catalog::CatalogSync` |
| `CragGate` | 仍为 `Noop` | 许可证 / 运行准入在 I1b 的 `EngineSlotRuntime` 里已做；看门狗这道闸未单独接 |
| `EgressPort` | 无人实现 | 出口宿主执行器未实现（vm2d I1b-02）→ 桥修复（`bridges`）不注册 |
| `PoolHealthPort` | **TELEM** | vm2d `wire/telemetry.rs` 的 pool-maintenance（只读探测、worker 健康缓存，给 238 节点闸用；健康写回 PG 未做） |
| `WarmupPort` / `TestSchedulePort` / `HealthProbePort` | **S9c** | vm2-monitors（`WarmupMonitor`、`VmTestScheduleRunner` + `TestSchedulePort`、`HealthProbeMonitor`），vm2d `wire/monitors.rs` 接线 |
| `ProxyProbePort`（+ 面板 `ProxyNet`） | **PROBE** | vm2-proxyprobe `wiring::ProbeJob` / `wiring::LateNet`，vm2d `wire/probe.rs` 接线 |

## 测试（全部合成数据）

- `tests/ports_golden.rs`（`golden/ports.json`，`gen/ports.mjs` 跑真 Node 函数）：cgroup 解析 45 例 + 脚本逐字节 +
  真 `/bin/sh` 跑脚本；`raiseDockerSlotMemory` 20 场景、`raiseDockerSlotPids` 12 场景（Docker 调用序列、结果对象、
  记录写入、全程无建/删/启停容器）；重启策略同步 2 场景；cli-node 守护与僵尸扫描的 exec；models.dev 6 种结果。
- `tests/recover_and_safety.rs`（`golden/recover.json`，`gen/recover.mjs` 跑真 `recoverSlot`）：恢复选项 8 场景逐项相同；
  僵尸守卫与收尸在真 `SlotLifecycle` 上的安全场景（PG 待删槽不碰、不建/删容器、出口不变、park 在维护 hold 恢复之后）。
- `tests/install_resume.rs`：续装的停放 / 续做 / 等节点，以及续做请求形状。

重新生成：`NODE_MODULES=<项目>/.cache/vm2-merge-201201/node_modules bash tests/golden/gen/run.sh`
（脚本自己建 / 删 node_modules 软链接与临时目录）。
