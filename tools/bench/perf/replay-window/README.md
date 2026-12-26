# 双网关回放的构建隔离

本目录用于核验既有 WSL 合成实验，依赖同一用户的 mbx 2.0.0、Linux /proc 和原有实验控制脚本。只在新的隔离副本使用。实验目录、合成数据、镜像、网关和控制脚本的版本见[本轮记录](../../../../docs/archive/rust-pg-redis/p14-isolation.md)。

## 接入

以归档 cli-replay-p14-dual-1518 的 B/harness 为模板，复制到全新目录，分别用 `git apply --check` 和 `git apply` 核对并应用本目录的 `harness-guard.patch` 以及 [采集补丁](../../bench-20k/cli-replay-500/harness-resources.patch)。补丁目标是模板根目录，不能对本仓根目录或已有证据目录执行。将 `cache_guard.py`、`reserve_window.py` 和 `verify_window.py` 放到模板根目录。按[资源说明](../../bench-20k/cli-replay-500/README.md)同步后处理模块。两组使用独立目录和容器，按组替换路径、进程名和网关 SHA-256。启动前核对规范化后的输入完全相同。只有确认全离线、隔离网络、镜像及二进制校验和、接收端握手及 PG/Redis 回归均通过后，才允许原控制器调用 `reserve.sh`。

控制器的 600 秒被动观察不持锁，返回码 73 表示未取得测量窗口。持锁上限每组 25 分钟。当前版本要求 12 核和原有的可用内存下限，拒绝复用旧采集。只在已知缓存上非阻塞加锁，不能阻止之后新建的缓存或独立编译。守卫会记录首个干扰及停发标志。已经接纳的请求继续排空。任一组无窗口、证据缺失、检测到并发编译或业务核验失败即停止配对判定。

## P0-16 单版功能验证

预检只在本用户租约文件对应的进程已不存在且内核锁表也没有该设备和 inode 时排除遗留文件。未知格式、无权读取或仍有持锁者时按忙处理。不修改租约文件。取得 mbx 后仍需唯一的 12 槽租约、对应进程的内核排他锁以及所有缓存锁。

集中修正后的单次验收使用 `python3 -Bu reserve_window.py --functional-pair --no-wait`。仅采样一次，忙、可用内存不足 12950 MiB 或抢锁失败即以 73 退出，不进入等待循环。已取得预留则完整执行原控制器，保留预热、发压、排空和资源守卫。该选项只适用于功能验收，不改变性能 A/B 预检。

在独立回放目录运行 `python3 -Bu reserve_window.py --functional-pair`。保留原性能对照模式。功能模式在首次空闲时取得一次预留，避免短测结束后重新抢锁。两组共用上限 1490 秒的预留，仍须分别经过原资源检查。预留前最多被动观察 600 秒。

实验目录须包含本轮归档的 `pair` 控制器及两个已经隔离初始化、实时镜像握手完成的新目录。由 `reserve-body.sh` 指定绝对路径 `SHORT_GROUP` 和 `LONG_GROUP`，调用 `pair-controller.sh`。要求 `gateway.sha256`、每组的 `harness.sha256`、`correctness.py`、`guard.py` 和原有预留辅助脚本。不得在生产或已发压目录运行。可选的本地准备脚本需要另行授权，不包含在通用回放中。

短测的发送与业务对账通过后再进行长流，窗口内实际交接率独立报告。长流启动前预留剩余不足 1240 秒则退出。AOF、PG、终态、队列和按发送分钟的对账由各组独立生成。功能模式记录并发编译，不用于宣称版本间性能收益。

预检的 `jobs` 记录当次看到的编译进程，`compiler_ticks` 只累计相邻采样中同 PID、启动时间、进程名的 CPU 增量。首次出现和短命进程可能没有增量，`unsampled` 统计二次读取时已退出或变名的进程。`cargo_wait` 记录 Cargo 等待位置与直接子进程名，避免把在等测试进程的 Cargo 误标为在排缓存锁。只有锁证据才能确认排队。诊断字段不参与调低起测要求。

## 离线验证

在本目录用已安装的 Python 运行。锁测试要求 Linux，`REPLAY_LOCK_FIXTURES` 指向由测试创建的全新隔离路径，未设置时跳过两项。禁止指向实际 Cargo 缓存。

```sh
python3 -B -m unittest -v test_cache_guard test_verify_window test_reservation
python3 -B verify_reservation.py "$GROUP"
```

`GROUP` 含组根目录的预留及监测文件和 `live/joint/out` 镜像。仅对实际取得预留的组调用后者。它负责判定窗口质量，请求终态、额度、授权与续租须另外核对。
