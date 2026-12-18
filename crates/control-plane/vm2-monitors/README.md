# vm2-monitors（S9c：账号预热、槽测试计划、健康探针）

三个在 Node 里各自 `setInterval` 的后台模块，移植为纯逻辑 + 一个小 `*World` trait，由 vm2d `wire/monitors.rs` 接到整机上，
经 vm2-slotjobs 的 `WarmupPort` / `TestSchedulePort` / `HealthProbePort` 以 S9 任务注册（leader-only）。

| 模块 | Node | 端口 | vm2d 任务 |
|---|---|---|---|
| `warmup` | pool/warmup-monitor.mjs + pool/account-warmup.mjs | `WarmupPort` | `warmup-monitor`（`warmup.interval_sec`，默认 600 s，启动即跑一次） |
| `test_schedule` + `cron` | admin/vm-test-schedule.mjs + croner 10 + admin/vm-test-preheat-window.mjs（Claude） | `TestSchedulePort` | `vm-test-schedule`（1 s 取到点计划；60 s 续窗扫描） |
| `health_probe` | admin/health-probe.mjs `createHealthProbeMonitor` | `HealthProbePort` | `health-probe` / `health-probe:google`（监控自己的配置） |
| `test_chat` | admin/vm-test-chat.mjs `runVmTestChat`（Claude） | 测试计划的 `runTest`、探针的 `runChat` | — |

pool-maintenance（`PoolHealthPort`）不在本包，归 TELEM。

## 安全规矩

- 预热不发任何请求，只读 usage_logs / 池成员并改 `policy.warmup` / `maxRpm` / `rpmOverride`（槽队列里写）。
- 测试计划与探针只在 Node 会发的条件下发（计划启用且到点、预热不进活跃窗口 / 不碰停放槽；探针只挑可调度、有凭据、
  在班、模型允许的槽，串行、单飞）。请求一律定槽（`x-kin-vm`）；数据面还不认定槽时传输层拒发（DIFFERENCES S9c-01）。
- 不改出口、不换绑、不重建/启停容器、不碰待删的槽（删槽时连带删计划与续窗记录）。

## 黄金样例（Node 真函数 + 假时钟，全部合成数据；JSON 数字形式也严格比对）

| 文件 | 生成器 | 内容 |
|---|---|---|
| `warmup.json` | `gen/warmup.mjs` | 规整 11 + 判定 11；18 场景 / 32 跳 / 298 条事件（每条 SQL 读与参数、load、save 记录、继承、同步、日志、告警）+ 每跳后的记录与配置 |
| `test_schedule.json` | `gen/test_schedule.mjs` | 规整 68（结构 21、计划 31、合并 10、显式 6）；croner nextRun 432 对（6 时区 × 8 表达式 × 9 时刻，含美/欧/豪勋爵夏令时）；预热窗口 48；运行器 7 场景 / 98 步（结果或类型化错误、runTest 调用与参数、闸门跳过、settings 行、各计划下次运行、running） |
| `health_probe.json` | `gen/health_probe.mjs` | 纯函数 123（规整 16、模型键 91、选槽 9、模型解析 7）+ 目录；decide 10；监控 7 场景 / 37 步（每次 runChat / Gemini 调用与请求、结果视图、getSnapshots、原始快照、配置） |
| `test_chat.json` | `gen/test_chat.mjs` | 16 例：网关收到的请求（方法、路径、头的顺序、体）与完整结果（含每行日志）；另验默认测试模型 |

重新生成：`NODE_MODULES=<项目>/.cache/vm2-merge-201201/node_modules bash tests/golden/gen/run.sh [warmup|test_schedule|health_probe|test_chat]`
（脚本自己建 / 删 node_modules 软链接与临时目录；test_chat 只在 127.0.0.1 起一个记录请求的回环服务）。
