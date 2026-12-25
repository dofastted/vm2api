# 数据读取的实测与待复核项

[进度表](README.md) · [24 组数据 CSV](benchmark.csv) · [对比工具](../../../tools/bench/perf/pg-redis-inheritance/compare.mjs)

## 哪些收益有数据支持

重算 [#4673](https://github.com/dofastted/vm2api/pull/4673) 修正 SQL 隔离后的 4 份结果，比较 Rust 网关 `7b38f1086` 与 `46f892469`，均为 debug 构建。两个版本在池上限 24 各跑 1,115 次，在池上限 4 各跑 283 次。固定种子，10 万条用量日志、5,000 个密钥和 500 个用户。严格 SQL 隔离开启，空闲标定 62 秒，各识别 40 类后台查询。未采用早期混入备份任务的结果。

下表 p95 单位为毫秒，箭头左侧是基线，右侧是候选。n 为每个版本的请求数。两侧都没有错误的用例才适合直接判断延迟。

| 接口与状态 | 池 / 并发 / n | p95 | SQL 每请求 | 结论 |
| --- | --- | ---: | ---: | --- |
| `me` 热读 | 24 / 1 / 200 | 9.980 → 5.591 | 2 → 1 | 单并发延迟下降 44.0% |
| `me` 热读 | 24 / 8 / 200 | 10.354 → 10.763 | 2 → 1 | SQL 减半，尾延迟仍升 4.0% |
| `api-keys` 热读 | 24 / 1 / 200 | 44.519 → 22.204 | 2.02 → 1 | 下降 50.1% |
| `api-keys` 热读 | 24 / 8 / 200 | 60.478 → 98.008 | 2 → 1 | **升 62.1%**，p50 同时升 47.0% |
| `api-keys` 可用旧值 | 24 / 8 / 24 | 541.390 → 50.995 | 6 → 1.5 | 下降 90.6%，样本小，需看返回数据年龄 |
| 风险聚合 | 24 / 1 / 48 | 34.420 → 104.101 | 11 → 10 | **升 202.4%**，需查冷启动、执行计划与负载 |
| 风险聚合 | 24 / 16 / 48 | 84.044 → 54.807 | 11 → 10 | 下降 34.8% |
| 日志详情缺 debug | 24 / 16 / 48 | 11.319 → 10.003 | 4 → 3 | 下降 11.6% |
| `api-keys` 热读 | 4 / 8 / 40 | 74.438 → 50.384 | 2 → 1 | 在小池方向相反，不能据此直接缩小生产连接池 |

**连接池耗尽是这轮最清楚的改善。** 池上限 4 时，风险聚合在并发 8、16 各失败 12/16、14/16，日志详情缺 debug 各失败 11/16、14/16。候选四组全部 0/16，p95 分别为 49.314、84.744、9.617、14.317 ms。基线大量请求中途失败，不能把这些组的 SQL 数上升解释为查询浪费，也不宜把失败耗时当作正常吞吐提升。

这批数据比较的是两个 Rust 版本。未单独切换 Redis，不能计算 Redis 独立收益，也不能外推成 Node 对 Rust、当前 dev 或生产发布版的性能。`compare.mjs` 检查用例、样本、错误及 SQL 隔离，**不会因延迟上升自动失败**。

## 机制与证据

- **鉴权**。[会话查询](../../../crates/control-plane/vm2-panel/src/store.rs) 通过 `LEFT JOIN users` 合并会话和用户查询。[鉴权测试](../../../crates/control-plane/vm2-panel/src/auth.rs) 同时检查禁用、角色变化、过期和撤销。减少这次往返不等于整条接口只有一条 SQL。
- **密钥列表**。[处理器](../../../crates/control-plane/vm2-panel/src/handlers/keys.rs) 使用 [SWR](../../../crates/control-plane/vm2-panel/src/swr.rs)，5 秒内直接命中，15 秒硬上限内允许返回旧值并合并后台刷新。已有 20 并发只重建一次、写入或强刷后旧构建不能回写、用户隔离等测试。展示缓存不得用于授权放行。
- **风险和日志**。[风险聚合](../../../crates/control-plane/vm2-panel/src/handlers/risk.rs) 与 [日志视图](../../../crates/control-plane/vm2-store/src/usage_logs_view.rs) 对应小池下嵌套借连接的问题。连接池等待、执行 SQL、组装行、序列化及压缩需单独计时。只按查询条数无法解释热读回退。
- **SSE**。[#4671 的独立报告](https://github.com/dofastted/vm2api/pull/4671) 每档 1,800 个完成请求，订阅数 1、20、100 时，流批查 PG 分别 65、63、64 次，完成到投递 p95 分别 278、311、366 ms。该组没有发现逐订阅者放大的 PG 查询，仍需看进程 CPU、慢客户端和断线重放。本轮仅核对报告，没有重放该场景。

## 分支差异与仍在排队的读取

基线 [p10live.rs](../../../crates/gateway/gateway-bin/src/cp_wire/p10live.rs) 的 `pool_snapshot_async`、`proxy_snapshot_async` 先读槽位视图，再等待 `proxies.ctl` 并在持锁期间组装快照。[代理写路径](../../../crates/control-plane/vm2-panel/src/handlers/proxies.rs) 有持锁保存的调用。基线 [集成列表](../../../crates/gateway/gateway-bin/src/cp_routes/integration_v1.rs) 已区分 10 秒新鲜期和 120 秒旧值上限，并有写入世代检查，但多个未命中请求可以分别委派构建。读到 stale 标签也不意味着本次已发起异步刷新。

[#4645 的修复记录](https://github.com/dofastted/vm2api/commit/5be1bf0cc) 记载在 126 个环境下 Gemini 逐环境查代理的旧耗时从 71.7 秒升至 478.6 秒，VMS 单独的 pool 阶段曾耗时 1.1–17.8 秒。这是修复前的现场记录。`0284fff8c` 上有以下改动，尚不能计作 dev 成果。

| 分支路径 | 已写入分支的限制 | 仍需验收 |
| --- | --- | --- |
| [代理副本](https://github.com/dofastted/vm2api/blob/0284fff8c/crates/control-plane/vm2-panel/src/handlers/proxies.rs) | 最多等锁 500 ms，超时取上次副本，按修订号防止旧副本覆盖新值，列表在锁外组装 | 锁等待上限不约束整个请求。记录副本年龄，区分只读展示和必须读新的写操作 |
| [Gemini 清单](https://github.com/dofastted/vm2api/blob/0284fff8c/crates/control-plane/vm2-gemini-admin/src/panel/envs.rs) | 一次构建共享代理副本，同一构建合并等待，有 60 秒超时 | 断开首个请求，其他读者仍能完成。故障时不得无限沿用旧数据。对齐角色和账号绑定 |
| [集成列表](https://github.com/dofastted/vm2api/blob/0284fff8c/crates/gateway/gateway-bin/src/cp_routes/integration_v1.rs) | VMS、Gemini、dashboard 的委派列表。等待预算 25 秒，构建 30 秒，最多 32 项、16 个在途构建、每项 8 个变体、变体总计 64 MiB | 这些预算不覆盖全部面板路由。强刷、不同字段及身份并发时应有界排队，旧世代不能回写 |

## 下一轮实验

1. 用 [seed.sql](../../../tools/bench/perf/pg-redis-inheritance/seed.sql) 在独立测试库固定数据量。通过 [run.mjs](../../../tools/bench/perf/pg-redis-inheritance/run.mjs) 记录版本、编译模式、连接池上限、并发、响应大小、命中状态、错误和 SQL 隔离结果。脚本会重置统计，不能指向共享实例。
2. 固定同一 Rust 提交，按 PG 加 L1、加单 Redis、加独立状态 Redis 三组重复同一批请求。分别采冷读、热读、过期重建、写后立即读与实例恢复。单独比较新旧 Rust 提交，避免把版本变化和 Redis 变化混在一起。
3. 优先复测上表两项明显回退，交替运行至少三轮，扩大 24 和 48 次的小样本。保留 p50、p95、p99、错误率、连接池等待、每请求 SQL、锁等待、CPU 和旧值年龄。拟议门槛为零新错误，连续多轮 p95 回退超过 10% 先查原因。该门槛尚未纳入 CI。
4. 另设 Gemini、VMS、代理写入及 SSE 并发场景。检验响应字段和权限、冷读合并次数以及故障恢复时间。缓存失效导致的跨账号旧值、已撤权仍放行均直接判失败。
