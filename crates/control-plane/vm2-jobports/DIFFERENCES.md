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
| JP-10 | docker-slot-memory.mjs:285-291、321 `readSlotCgroupStats` | 只读 cgroup v2 的五个文件；v1 宿主上全是 `ENOENT`，`memEvents` / `pidsEvents` 都为 null → 返回 `null` | 另外读 v1 每控制器挂载下的同名文件（v2 优先、逐字段回退，v2 段空白按缺失算）；有字段来自 v1 时，再在容器内读 `/proc/self/cgroup` + `/proc/self/mountinfo`，逐控制器核对「恰好挂在 `/sys/fs/cgroup/<控制器>` 上、唯一、其后没有祖先目录再挂载、文件本身也不是挂载点的那个 cgroup 挂载的 root」等于「进程自己在该控制器下的 cgroup 路径」，不等或无法证明（挂的是宿主根 / 父级 / 整棵 `/sys/fs/cgroup`、同目录叠挂、祖先遮挡、文件被单独挂载）就按读不到处理，只记 `debug`（上层 `stats_unreadable` 每槽每小时一条 warn，S9-14）。两次 exec 之前先 `inspect` 取容器 ID，两次都按 ID 执行，名字被新容器复用也不会各答各的 | v1 宿主上调节器对每个槽都拿到 `null`（S9-14），槽永远停在创建时的限额；v1 宿主上 Docker 默认不建 cgroup 命名空间，挂到宿主 `/sys/fs/cgroup` 的容器会读到宿主 / 父级的限额与计数，误信会把槽按别人的限额扩容。限额相等不能证明归属（两个控制器可分别挂载），所以按挂载的 root 与进程自己的路径逐控制器核 |
