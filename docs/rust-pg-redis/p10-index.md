# P0-10　Rust 调度器候选查找

**决策**　保留按原位置直取编译成员的优化，保持 Redis 满位提示默认关闭。两项结论分开验收。[交接与退出条件](p10-handoff.md)和[双网关排队实验](p10-queue.md)都在本目录。下文的纳秒数据不能外推为网关 p95、p99 或吞吐收益。

## 改动与不变量

Rust 每次进入 [Stage 0 准入](../../crates/scheduler/scheduler-core/src/admission.rs)，包括释放唤醒后的重新规划，按配置顺序遍历池成员。快照内的成员按角色、优先级、顺序和键排序，两者下标可能不同。旧路径为每个通过前置过滤的成员从头查找一次 `member_idx`。当 n 个成员都要查时，一轮共比较 n(n+1)/2 次。仅靠两端点闭环无法衡量这一项在大池中的成本。

[快照构建](../../crates/scheduler/scheduler-core/src/snapshot.rs)在排序后一次生成配置下标到排序位置的映射。顺序相同的池不分配映射数组，乱序池额外使用每个成员一个 `usize`，另有每池一个切片句柄。快照更换会一起替换映射，不跨版本缓存动态状态。查找按原配置下标索引同一个编译成员，缺失情况沿用原快照和运行态回退路径。没有改排序、兼容性、票序、Redis 授权、PG 硬预留或结算。

[等价测试和固定工作量测试](../../crates/scheduler/scheduler-core/src/snapshot/member_index_tests.rs)覆盖空池、缺池、越界、已排序、逆序、有无运行时对象，逐项对照旧查法并验证指针相等。只说明成员定位这一步从整池平方级降至线性，其他过滤、排队和排序成本仍在。

## 一次限时验证

- 测量宿主 `wsl-dmit2`，12 个逻辑 CPU，Rust 1.98.0，`CARGO_BUILD_JOBS=1`。已安装的工具链与依赖，Cargo 构建参数 `--offline --locked`。测试配置仅给 scheduler-core 加 `opt-level=3`，其余仍为测试配置，Cargo 的整体 profile 摘要仍会显示 unoptimized。二进制 SHA-256 `0eeb20d2f3d9ff6eafc9cd85b755a6db3dff4da4e53929fba8c5cbdaec8b412c`。
- 同一进程同一逆序快照，调用 `black_box` 保留结果，计入运行时引用的克隆和释放。不计快照构建、实际门禁、网络和排队。每个尺寸两条路径各预热一次，8 对交替先后，一次执行完毕。每列是 8 个批次均值的中位数，非单次操作的时延分位数。[全部 32 对数据](p10-index-samples.csv)。
- WSL UTC 2026-12-21 15:52:33.964 至 15:52:34.121，进程记录测试耗时 0.10 s。前后负载 1.71，CPU、I/O、内存 PSI some avg10 均 0.00%，未观测到 rustc 或链接器，有一个 cargo 进程。临近 15:52:32–36 秒级样本 CPU 9.4–11.3%，iowait 0.0%。单次时间短于常驻采样周期，另有紧邻子进程启动和完成的采样。未做独占 CPU 或硬件频率控制，无法排除毫秒级并发。Mac 两个其他会话是否与 WSL 共享资源未知，Mac 负载未用于 WSL 结论。

| 成员数 | 每臂每批遍历次数 | 扫描 ns/次 | 索引 ns/次 | 索引更快 | 整池旧比较次数 → 新定位次数 |
| --- | --- | --- | --- | --- | --- |
| 2 | 65,536 | 5.99 | 5.95 | 4/8 | 3 → 2 |
| 64 | 2,048 | 11.69 | 7.28 | 8/8 | 2080 → 64 |
| 256 | 128 | 40.06 | 7.34 | 8/8 | 32896 → 256 |
| 1024 | 32 | 136.22 | 7.19 | 8/8 | 524800 → 1024 |

大池局部对照超过预设 7/8 门槛，2 成员 4/8，按持平处理。没有重跑计时。256、1,024 两组只是同进程一次试验的 8 对内部重复。全链路两轮测量均在此代码变更前，不能用作新索引的收益证明。

## 复现入口与日志

```sh
export CARGO_NET_OFFLINE=true MISE_OFFLINE=1 MISE_AUTO_INSTALL=false RUSTUP_AUTO_INSTALL=0
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
mise exec -- cargo test --offline --locked -p scheduler-core
mise exec -- cargo clippy --offline --locked -p scheduler-core --all-targets -- -D warnings
mise exec -- cargo --config 'profile.test.package.scheduler-core.opt-level=3' test --offline --locked \
  -p scheduler-core --lib --no-run
# 正式执行时先核对空闲条件，再直接调用冻结的二进制
./idx10-measure --exact snapshot::member_index_tests::measure_member_lookup \
  --ignored --nocapture --test-threads=1
mise exec -- cargo test --offline --locked -p gateway-bin --test e2e_gateway_integration --no-run
```

WSL 实验目录 `/home/mci777/build/vm2api-p10-OxycZDR0` 保留 `idx10-qa.log`、`idx10-lint.log`、`idx10-build.log`、`idx10-measure`、`idx10-bench.log`、`idx10-window.log`、`idx10-load.csv` 及网关构建和验证日志。Mac 并发与负载另存 `/Users/mci777/.desktop-codex/visualizations/2026/12/20/01a294ff-f869-70c1-8abc-0f96a8fead99/p10-mac-load.csv`。

直接使用已安装 Cargo 时，MBX 管理的 ring 只读缓存产物不可写，首次网关构建在跑测试前退出。保留 `idx10-gateway.log`。改用该工作区已安装的 mise / MBX 包装器，关闭在线获取和自动安装，沿用现存依赖和产物，记录 `idx10-gateway-mbx.log`。未调整硬链接权限。

## 结项记录

2026-12-21 UTC 15:48:17 开始，15:56:21 完成最后一项网关验证，15:56:30 采样结束，早于 16:03:17 的上限。调度器 393 项通过，单独计时用例默认忽略、在冻结二进制上另跑一次通过。`cargo fmt --all -- --check` 和 scheduler-core 全目标 Clippy 拒绝警告模式通过。WSL 的 crates、scripts 本轮增量文件及两个新增测试源文件与 Mac 按 SHA-256 比对一致。

新网关测试文件 `idx10-e2e` 的 SHA-256 为 `11e8839d762cddedf1b783e66970b2f36684695ba5737230302cb77411c8fe52`。沿用隔离 PG 和两套 Redis。入口及下列测试都在新索引下运行。

```sh
export KIN_EXECUTION_BOARD=redis KIN_EXECUTION_MATCH=off
./idx10-e2e 'e2e_gateway::request_quota::' --test-threads=1 --nocapture
suite=e2e_gateway::request_quota::dispatch::dual
KIN_EXECUTION_MATCH=live ./idx10-e2e --exact "${suite}::live_overflow_before_eof" --ignored --nocapture
./idx10-e2e --exact "${suite}::repeated_caller_id" --ignored --nocapture
```

| 日志 | 结果 |
| --- | --- |
| `idx10-quota.log` | 4 通过，6 项需单独启动。两个独立 PID 争 1 个名额返回 200、429，只有 1 次上游执行，PG 的 requests、used、ops 各为 1。另一个杀进程用例，重试 429，持有 1、结算 0，保留歧义待核对 |
| `idx10-alternate.log` | 1 通过。启用 live，两个 ep1 流同时保持，另一网关传来的满位提示使第三条在 EOF 前匹配 ep2，只有一次授权，零 Redis 忙回复和零唤醒 |
| `idx10-repeat.log` | 1 通过。相同调用方编号产生独立入站，释放前上游 2、持有 3。第三条在释放后才执行业务。检查对账和占位归零。epoch 消失后 503，未派发预留释放 |

完整测量期 WSL 477 条约一秒间隔样本，1 分钟负载 0.89–2.66，CPU、I/O PSI some avg10 峰值分别 0.18%、0.51%，同时观测到的 rustc 最多 1 个。PID 来源不据此推定。网关正确性窗口 15:56:15–22 负载 2.20–2.24，无观测到的 rustc，I/O PSI 0.02–0.06%。没有以此小样本计算吞吐。网关强杀测试保留未决预留，自动恢复及投递去重仍未解决。未为新索引重做整套压力矩阵和断库演练。

**后续决策**　可以单独审阅快照、准入和等价测试这三个文件。保留原身份、额度和执行位测试。生产级判断仍需代表性的大池流量、可比双网关窗口和独立故障回归。中途出现超额、错配、重复账、并行构建或持续资源压力即停，不从数据集删掉慢轮补测。
