# 连续 500 RPM 的隔离回放

## P1-Q 持久化和执行位核对

使用含 `pg_wait_io_wal` 的 PG 18 模板时，`stage_replay.py` 在临时副本内接入 `replay_io.py`。创建全新的隔离环境前，将启动模板字节交给 `replay_io.instrument_setup(raw)`，保留 PG 同步写入及 Redis AOF always，并开启 WAL I/O 计时和 Redis 1 ms 事件采集。实验室脚本和容器名称不匹配时应停止并核对版本。老模板缺少 WAL 字段时仅更新执行位审计。

`python3 -B replay_io.py joint/out/host.jsonl` 计算相邻采样的写入及同步耗时增量，单位微秒。缺样、计数回退或计时关闭的区间不可当作零。Redis LATENCY LATEST 只提供每类事件最近一条及历史峰值，按服务端秒去重，不能据此计算单请求刷盘分位数。AOF 审计要求每次盘从空到非空都有带容量的首条 HSET，此后允许复用容量，DEL 后重新核验。保留完整 AOF 和原始 `host.jsonl`。

## P1 连续调度出站窗口

完整分钟使用 `stage_replay.py` 的 `--minutes` 选项，与 `--windows` 互斥。在 Q 模板的 12 秒 100 条预热后，每 12 ms 发送一条，连续三个完整分钟，共 15,100 条，持位 2 秒。用 `verify_p15.py joint --baseline reference --require-window` 和 `pg_windows.py joint` 分别核对闭环、逐分钟交接与借池分段。保留正式窗口之后的所有返回和 PG 结算。严格退出码要求同批同窗，单独用 `every_window_at_rate` 判定各自然测试窗口实际交接与收包是否都达到 5,000。第一分钟只接在低速预热之后，须明确列出窗末积压。

在下文的 Q 模板准备命令追加 `--windows`，校验原模板后生成模式为 `windows`、发送 5100 条的新副本。该命令只调整回放计划与校验工具，网关、迁移和观测补丁仍需来自同一测试版本。保留前 100 条 12 秒预热，随后连续 60 秒按 12 ms 间隔发送，期间不排空。每个 6 秒窗口 500 条，模拟上游持位 2 秒。用 `python3 -B verify_p15.py joint --require-window` 核对。不得将短持位结果代替长流验收。

报告中 `windows` 的 handoff 和 upstream 包含前窗延后处理的请求，带 _same 后缀的列只看本窗发送，_pending 为窗末仍未到达相应阶段的累计请求数。每窗实际至少 500 次交接和收包对应 `every_window_at_rate`。严格同批同窗还要求每条都在所属窗口截止前收到，延后返回和结算按实际发送分钟单列。任一窗口出现迟发跨窗、缺失账本或多重授权都不能作为通过依据。

同宿主的 Redis TIME 作为脚本开始附近的时钟样本，`to_script_us` 计客户端开始至该时刻，`from_script_us` 含脚本、AOF 同步、响应和任务重新获得调度的时间。跨宿主时钟不同步时不可据此归因。

当合成回放没有专用 grant 事件时，仅对单次授权模式使用 `native_grants.py`。保留现场，在全新副本中排除 `out/grants.csv`，待生成 joined.csv 和 joint-owners.csv 后执行下列命令。只有原授权列全部为空或零，且原生成功申请、调度身份、AOF 持有者、端点、调度租约和交接逐条唯一吻合，才输出标注来源的派生文件。任一缺失、重复、未释放或混合证据均停止。绑定是交叉推导，不能当作独立的 grant 埋点。仍须执行原始闭环检查。

```sh
python3 -B native_grants.py "$COPY/joint/out" "$RAW/joint/out/grants.csv"
python3 -B verify_p15.py "$COPY/joint" --baseline "$BASELINE" --require-window
python3 -B pg_windows.py "$COPY/joint" > "$COPY/pg.csv"
```

`pg_windows.py` 仅支持完整的 windows 和 sustain 计划。按实际发送时间拆分网关内同键并发等待、连接池、事务准备、获取锁结果、写入、提交和返回。各阶段分位不可相加。lane_share_pct 为该批同键等待时长之和占该批 PG 预留时长之和的百分比。

## P0-15 快速定位与长流验收

`replay-plan.cjs` 为发送端和持位端提供同一份计划。`burst` 先用 12 秒发 100 条，再用 6 秒发 500 条，每条持位 2 秒，适合定位瞬时入口积压。`sustain` 按下文的原始混合时长和 120 ms 间隔发 7500 条。发送使用绝对截止时间，同时等单调时钟和墙钟到期，以免提前跨分钟。发送中触发停发标志、超过 2048 条未完成或时钟明显跳变时停止新请求，等待已发请求。发送端和模拟上游均拒绝带非回环接口的环境。

以下命令在本目录运行。`CAPTURE` 指向[本轮归档](../../../../docs/archive/rust-pg-redis/p15-replay.md)解包后的根目录。`stage_replay.py` 为该版 WSL 功能实验准备全新副本，校验来源清单、脚本语法和计划条数，不启动服务。传入未占用的一个字母加四位数字的标签和已构建的网关文件名。模板依赖原实验挂载路径、镜像和二进制，不能直接指向生产或已有采集目录。

```sh
node --test replay-plan.test.cjs
python3 -B stage_replay.py "$CAPTURE/Q" fresh-short t1743 p15-auth
python3 -B stage_replay.py "$CAPTURE/S" fresh-long v1743 p15-auth
```

准备好的 `harness` 在原实验隔离父目录下对应 `p14<标签>`，`setup.sh` 使用 `--pull=never`。运行需另行设置原实验的镜像握手、二进制 SHA-256 和资源保护，参见归档中的 `start.sh`、`correctness.py` 和各组 `mirror-quiet.sh`。本模板仅供功能验证，独占性能窗口使用[原预留流程](../../perf/replay-window/README.md)。

以下离线命令不发压。短测必须逐条核对终帧、执行位和 PG，不能满足持续验收。`replay_stages.py` 对已完成且已对账的数据按实际发送时刻分组，`events` 含之前批次在窗口内完成的事件，`same_cohort_in_window` 只看本批，`final_ok` 与 `final_settled` 含窗口后的排空。分位数组依次为 p50、p95、p99、最大值。旧网关没有凭据计数时显式输出 unknown。

```sh
python3 -B verify_burst.py "$CAPTURE/Q/live/joint"
python3 -B replay_stages.py "$CAPTURE/Q/live/joint"
python3 -B verify_p13.py "$CAPTURE/S/live/joint" --baseline "$CAPTURE/S/harness/reference"
python3 -B replay_stages.py "$CAPTURE/S/live/joint"
```

### 三头同密钥场景

在[最终版采集](../../../../docs/archive/rust-pg-redis/p15-final.md)解包目录设置 `FINAL`。用 `python3 -B verify_p15.py "$FINAL/Y/live/joint"` 核对短测。长流传入该组的 `live/joint` 和 `--baseline` 指向同组的 `harness/reference`。脚本只读已有采集。

退出码 0 表示原对账通过、所有请求按计划窗口实际发送、三处相同凭据仅查一次并最终返回和结算。验收出站速率还要单独看 `all_handed_off_in_window` 和 `handoff_backlog_at_end`。前者只判断本批请求是否都在窗口内交接。混合批次的窗口交接速率和本批从窗口起点到最后一次交接的速率分别列出。未发满或提前发送时不输出速率。PG 分段基于网关事件时间，不能作为服务端独占耗时。

## P0-14 资源采样与对账

在[全新实验模板](../../perf/replay-window/README.md)应用 `harness-resources.patch` 后，复制本目录的 `resource_samples.py` 到模板的 `joint/scripts/` 和 `scripts/`，同步 `flow_windows.py`、`verify_p13.py` 和 `verify_match.py` 到 `scripts/`。原始采集目录保留只读。独立重放时在副本中先核对执行位 AOF，再生成逐请求账本和窗口数据。缺失样本按字段留空，详见 `out/sample-coverage.json`，不能将缺失解释成零、无等待或没有干扰。核对已发请求与完整验收分开，后者还要求监测覆盖及完整负载。可在本目录用 `python3 -B -m unittest -v test_resource_samples` 验证。

这里的 `seed.sql` 只给 CLI Replay 本地实验创建合成端点。没有迁移生产数据的用途。首次执行需要独立且空的 `scaleup` 库、既有迁移、关闭对外路由和只监听回环地址的代理。用户、密钥、端点或风控配置已有记录时会拒绝执行。脚本使用单个事务，未包含任何删除旧实验的命令。

## 容量设置

- Claude、Codex、AGY 各用一个独立协议池，每池 80 个端点。OMP 和 Pi 共用 160 个 Chat 端点。端点都是本地代理上的独立逻辑账号。测试构建 `gateway5` 给每个端点 5 个 Redis 执行位，合计 2,000 位。种子本身不能给未改动的网关注入每端点上限。用 AOF 的每次授权核对上限。
- 协议流量比为 1∶1∶1∶2。每分钟分别发 5 条 300 秒、5 条 240 秒和 490 条 180 秒的流。按每 120 ms 发一条、持位区间左闭右开计算，无等待时同时需要 303、303、303、606 位。实际占用还包括调度、上游响应与释放开销。这套设置留有余量，未求最小可用账号数。
- 单一合成用户和密钥的并发上限均为 2,048。两个网关交替接收请求，单进程主体上限 1,024。限流、PG 硬额度、Redis 授权与原路由的队长及截止时间都保持开启。

## 从已经排空的实验目录验收

在仓库根目录用本机 Python 3.9+ 标准库读取已保留的两份采集目录。命令不会发请求，也不会写库。`SCALEUP` 和 `SUSTAIN` 分别指向新、旧记录的目录，各自包含 `out/`。

```sh
python3 -B tools/bench/bench-20k/cli-replay-500/verify.py "$SCALEUP" --baseline "$SUSTAIN"
```

读取 `out/` 下的客户端 JSONL、`joined.csv`、PG 的 `*-holds.csv`、`*-attempts.csv`、`*-ops.csv`、`*-totals.csv`、由 Redis AOF 解码的 `*-owners.csv` 和逐笔交叉验证生成的 `checks.json`。报告生成命令和原始采集脚本见[本轮记录](../../../../docs/archive/rust-pg-redis/p11-capacity.md)。输出 JSON，全部条件成立才退出 0。将第一个目录也设为 `$SUSTAIN` 可检查负例，预期退出 1。

- 核对与原负载的计划时间、画像、网关交替、标记、session、轮次、流标志和请求体字节数。相同大小本身不能证明内容相同，仍需比较请求生成脚本。
- 根据客户端记录的发送时间划分十个实际分钟。每批必须发出 500 条，500 条都要收到正文、回显标记和终帧，无传输或流内错误，有完整的网关、上游和 PG 证据。每条必须达到指定上游持位时长。
- 同一入站只允许一次已验证的上游尝试、一对匹配的额度预留与撤销记录、一笔已提交扣次。最终未决预留为零。Redis 检查每个 owner 在同一端点释放、每账号最多 5 位。不把 owner 次数直接等同于出站数。
- 发压期的完成数另读 `windows.csv`。停发时仍在途的请求可以在排空后计入原发送批次，不能回填成发压期间已完成。

仅适用于本实验格式和固定负载。并发阈值是实验配置，不能按相同数字直接调整真实租户。

## 含 5 分钟预热的调度器验收

带授权追踪的双网关实验另用以下只读命令。`ALIGN` 指向本轮包含 `out/grants.csv`、`out/steady.json` 和原始采集表的目录。`SCALEUP` 指向上一轮未预热的 5,000 条对照。

```sh
python3 -B tools/bench/bench-20k/cli-replay-500/verify_match.py "$ALIGN" --baseline "$SCALEUP"
```

`issued_checks` 核对每个已发请求的回显终帧、协议池、执行租约、Redis 授权与归还、PG 尝试、预留及扣次。此场景另要求每条只拿一次授权。`load_checks` 要求没有提前停发，前 5 分钟和后 10 分钟都各发 500 条/分钟，后 5,000 条的计划与原对照一致，采集端交叉核对通过。`windows` 从 0 开始，0–4 是预热。两组条件都满足才退出 0。安全停发的样本即使全部收回仍退出 1。稳态完成量和延迟须另看事件时间窗，不能从该退出码推断性能。

## 预留前分段与授权重叠

以下命令要求完整采集目录，先保留上面严格验收的退出码，再读取补充诊断。此次 WSL 采集文件部分缺失，已保存的服务端证据请使用[长流内存与预留前分析](../../../../docs/archive/rust-pg-redis/p11-flow.md)末尾的只读命令复核。

```sh
python3 -B tools/bench/bench-20k/cli-replay-500/flow_windows.py "$FLOW"
python3 -B tools/bench/bench-20k/cli-replay-500/flow_windows.py "$FLOW" --csv
```

需要采集端生成的 `phase.csv`、`joined.csv`、`grants.csv`、`windows.csv`、宿主与两个网关日志及 AOF 解码的 owner 流水。只读取本地文件。按入站 ID 对齐，检查调度出站时刻，再按 Redis 实际变更顺序判断同请求的授权有无重叠。诊断脚本正常退出仅表示能完整统计，不改变 `verify_match.py` 的单授权标准。

JSON 分位数为 p50、p95、p99、最大值，默认毫秒，`claim_us` 为微秒。CSV 中 `cohort_` 按实际发送分钟归组，其他事件按发生分钟计。Redis 忙回复没有请求 ID，只能按事件时间归组。`match` 从 Rust scheduler_start 到 scheduler_end，`handoff` 的分段耗时从 scheduler_end 到交给出站层，`dispatch` 从 Rust 入站到交给出站层。

## P0-12 采集边界

只在合成环境使用。上游代理写第一帧后调用 `untilHeld(holdMs, finish)`，回调收到单调时钟的已持位毫秒数。连接关闭时调用返回的取消函数，并记录 `held_ms` 和响应是否完整。墙钟或单调钟未到期时均重新定时。可用 `node tools/bench/bench-20k/cli-replay-500/hold.cjs` 做本地短测。

两端运行 `mirror.py` 时，发送端读取只追加的原始目录，接收端必须指定全新的空路径。举例使用本地管道，跨宿主时沿用原有可信通道。源端写完所有文件后才生成 `capture-ended`，超过时限或校验失败需保留两端现场，不能将镜像当成完整结果。

```sh
set -o pipefail
python3 -Bu tools/bench/bench-20k/cli-replay-500/mirror.py send "$SOURCE/out" --seconds 2520 |
  python3 -B tools/bench/bench-20k/cli-replay-500/mirror.py receive "$NEW_COPY/out" > "$RECEIPT"
```

普通文件每两秒追增量，每次接收写盘后同步。AOF 在关闭标记后传输。回执包含相对路径与 SHA-256，仍需用 `verify_match.py` 和 `flow_windows.py` 对账。这条管道没有替代数据库持久化，也不能恢复源端首次采集前已丢失的数据。详见[本轮实验记录](../../../../docs/archive/rust-pg-redis/p12-atomic.md)。

断线后保留原目录，确认原镜像接收端已退出。在同一采集源重新执行只读发送命令，接收端改用 `mirror.py receive "$NEW_COPY/out" --previous "$INTERRUPTED/out"`。将文件完整传到新目录后，工具校验源端回执和旧文件的每个已保存字节，任一缺失或前缀变化都拒绝出具回执。原发压控制器不重启。接收端要求 Python 3.11 及以上。

从 P0-12 起，使用 `verify_match.py "$ALIGN" --baseline "$SCALEUP" --require-monotonic` 同时核对墙钟与单调计时。缺少任一结束事件、重复、非有限数或哪怕提前不足一毫秒都会失败。该选项不降低原授权、窗口和计费条件。旧实验没有单调时钟字段，只能沿用原命令。

## P0-13 入站准入

从[单候选复验](../../../../docs/archive/rust-pg-redis/p13-close.md)起，完整的双网关采集还可以运行 `python3 -B tools/bench/bench-20k/cli-replay-500/verify_p13.py "$ALIGN" --baseline "$SCALEUP"`。要求两个网关端口为 13970、13971，终止时保存 `out/admission-final.txt` 三个计数，按密钥、用户和活跃范围排列。该命令包含原严格负载与单调持位校验，额外检查准入、归还、每分钟最终状态和两个新增埋点。数组按 p50 / p95 / p99 / 最大值排列，`ingress_ms` 从凭据校验前的 HTTP 单调起点到出站交接。旧采集缺少新埋点，不能据此补算完整入口时长。

续租版按 Redis 写入顺序区分首次发放和续租。只有同一有效 token 在上次确认后不足 300 秒的 `ZADD XX` 才算续租，两范围的时间序列必须一致。检查 `slots` 下的 issued、released、remaining、expired、renewed 和 same_tokens。未出现过的过期计数可能省略。并发许可与 Redis 出站 owner 是两套生命周期，须另核对额外授权和同时占位。[本轮实测与严格校验结果](../../../../docs/archive/rust-pg-redis/p13-leases.md)包含两个口径。

在完成采集并按上面步骤核对执行位和 PG 后，运行 `python3 -B tools/bench/bench-20k/cli-replay-500/admission_report.py "$ALIGN"`。仅适用于本轮 `lab11joint` 独立前缀、`lab1` 合成用户与密钥、两个网关都打开 `gateway_dispatch=debug` 的数据。要求 `out/joined.csv`、网关日志及完整的 `out/full.aof` 或 `out/held.aof`。

按入站 ID 汇总任务启动、结果取回、客户端轮询、挂起到唤醒、唤醒到再次轮询。数组依次为 p50、p95、p99、最大值，单位微秒。`round_trips` 只统计合并准入决策。`out/commands-start.log` 和 `out/commands-end.log` 为状态 Redis 的 `INFO commandstats` 快照，`server_all_scripts` 是两次采样间全实例 EVAL 和 EVALSHA 统计差，覆盖准入、归还及其他业务，不分摊到单请求。AOF 中的 RPM、密钥和用户并发许可单独核对过期与显式释放，执行位授权仍须使用 `verify_match.py` 与 `flow_windows.py` 检查。

## P1 连续满速预热和固定稳态窗口

短持位模板可用 `stage_replay.py --steady`。原 `--minutes` 计划保持不变。新计划开头 100 条低速请求后连续六个整分钟，每 12 ms 一条，合计 30,100 条。第 1–3 分钟作为原严格对照并为稳态预热，第 4–6 分钟单列。原样保留每条请求的截止时间和所有时间戳。

运行 `verify_p15.py "$CAPTURE/joint" --require-window` 后分别检查 `closure_ok`、`original` 和 `steady`。只有闭环成功且对应区间的 `every_window_at_rate` 为真才能判定该区间连续吞吐达标。每分钟核对交接及实收两套积压守恒，跨窗流入只计当窗事件。严格同批同窗还要求 `every_cohort_in_window`。统计中 `returned_before_board_free` 包含密钥、用户任一并发令牌比执行位先归还，缺少令牌摘要的旧记录不能通过本轮释放顺序校验。
