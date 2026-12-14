# vm2-jobports 与 Node 的差异登记

Node 基准：2.0.148.2（工作树 `src/`）。凡未列出的，等价性由 `tests/ports_golden.rs`、`tests/recover_and_safety.rs`
的黄金样例证明。

| 编号 | Node（文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| JP-1 | slot-capacity-reconciler.mjs:196-199 | 加内存时 `getVm(...) \|\| vm`：槽在列表之后被删也照样对旧容器做在线扩容，最后写记录失败 | 槽记录已不存在直接回 `vm_not_found`，不调 Docker | 已删的槽不该再动它的容器 |
| JP-2 | 同上 `withVmLock` | 槽锁忙时等待 | 槽队列拒收（迁移 / 重置等独占作业）回 `slot_busy`，30 秒后下一轮再试 | 不和独占作业抢；结果只是推迟一轮 |
| JP-3 | server.mjs:2061 `park` → `markUnschedulable` | 在 `verifyAfter` 里同步写记录，早于 `withSlotMaintenance` 恢复原 hold | 进同一槽队列，排在恢复作业之后执行（即维护 hold 已恢复之后） | 两次写记录不交错；最终记录相同（`maintenance_failed` + 原 hold） |
| JP-4 | server.mjs:2037-2042 zombie `recover` | 只复查「仍是目标、仍可调度」 | 另外拒绝迁移中 / needs_attention 与 PG 待删队列里的槽（`slot_state_changed`） | 硬规矩：不碰待删、不碰迁移中的槽（同 S9-1） |
| JP-5 | kernel-install.mjs:1005 `resumePendingKernelInstalls` | 决策后调 `installKernelTargets({ resumeId })` | 决策复用 vm2-slot `resume_decision`，续做调 vm2-kernelops `Installer::install`（S6c，日志由它写）；不用 vm2-slot 自带的 `resume_pending_kernel_installs`（它围绕 S6 小安装器再写一遍日志） | 避免同一操作两套日志；请求与决策与 Node 相同（`tests/install_resume.rs`） |
| JP-6 | price-catalog.mjs:391 `syncModelsDev` | undici：正文中途断开报 `terminated`；JSON 里超出双精度的数字 `JSON.parse` 给 Infinity | 中途断开同为 `terminated`；超范围数字按 `models.dev invalid JSON` 处理 | models.dev 没有这种数字；失败时沿用上一次快照（同 Node） |
| JP-7 | catalog-monitor.mjs:337-348 upstream | 总是跑 `syncClaudeCatalog` / `syncGeminiCatalog` | 未接 P10 `ModelCatalog` 生产实现时上游半边只记日志 `status: unwired` | 目录同步本身无人移植；models.dev 半边照常 |
| JP-8 | catalog-monitor.mjs:333 `log` | `console.log` 到 stdout | 走 tracing（stderr） | vm2d 的 stdout 只给交接事件行（vm2d #3） |
| JP-9 | docker-slot-memory.mjs `inspectContainerOrNull` | 任何 404 都当「容器不存在」 | 只有点名该容器的 Engine 404 才算不存在，其余是错误 | 硬规矩：not found 只认点名的 404 |
