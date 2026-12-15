# vm2-oauth（S7：OAuth + 凭据刷新单写者）

vm2d 的 OAuth 包：kin-worker / kin-oauth-auth 执行器、面板持有的 `credentials.json`、刷新单写者、导入流程、
用量与重置卡、凭据生命周期写入接口。等价性证明见 `tests/golden-gen/gen.mjs`（用 Node 原函数生成黄金样例，
全合成数据），与 Node 的差异见 `DIFFERENCES.md`。

## 硬规矩

- 本包**从不自己发刷新请求**，也没有 HTTP 客户端和 socket（`tests/no_self_refresh.rs` 在 CI 里扫源码与依赖）。
  刷新只有一条路：`RefreshCoordinator` → `kin-worker oauth refresh --attempt-guard`；Go 持
  `credentials.json.lock`、写 `.refresh-attempt` 日志。旧 worker 不认 `--attempt-guard` 时不回退。
- 需要访问上游的只读操作（usage / profile / models / count-tokens / reset-*、导入时补身份）也都走 kin-worker；
  换票与 Cookie 导入走 kin-oauth-auth。都经槽绑定的出口，未绑定一律 `proxy_required`。

## 单写者（同一个 RT 只会被送出一次）

1. 刷新巡检只在 leader 上跑（`Leadership`；leader = 持 `<project>/data` 目录 flock 的进程，与 Node 同一把锁）。
2. 进程内每槽串行（`SlotSerial`，默认 `KeyedSerializer`；vm2-slot 可用槽 actor 实现）。
3. 跨进程宿主锁 `data/run/oauth-refresh/<槽>.lock`（flock）。
4. 可选 PG 咨询锁 `hashtext('vm2api:oauth_refresh:'||槽)`（`OauthStore`）。
5. 锁内重读凭据：已被轮换或未到期就不起进程；同一 RT 10 秒内的失败直接复用（负缓存）。
6. kin-worker 自带 Go 文件锁 + attempt journal；启动自检发现「已发出未落定」的 journal 就挂起该槽，直到重新授权。
锁内刷新在独立任务里跑完：调用方断开或超时不会杀掉进行中的 kin-worker。

**切换前提（plan.md §4.2 T0）**：先确认 Node 进程已退出、data 目录 flock 空闲、没有在跑的 kin-worker，再起
vm2d（并设 `VM2D_REFRESH_FIRST_DELAY=600s`）。因此 Node 与 vm2d 不会同时刷新；Node 不认第 3、4 道锁这一点
不需要另做处理。回退时同理（先停 vm2d 再起 Node）。

## 对外接口（等其它包接上）

| trait | 由谁实现 | 用途 |
|---|---|---|
| `refresh::SlotRecordWriter` | vm2-slot 槽 actor | vm.json 变换（刷新后镜像、判死后不可调度 + auto_stop）由唯一写者落盘 |
| `serial::SlotSerial` | vm2-slot（可选） | 把凭据操作排进槽 actor |
| `worker::RefreshPublisher` | vm2-slot | 刷新封存后单向投影到槽（`syncCredentials`） |
| `worker::AttemptTelemetry` | vm2-dataplane / slot | `oauth_attempt` 事件发给槽内核 telemetry |
| `oauth_auth::GuestExec`、`AuthContext` | vm2-slot | kin-oauth-auth 在槽内执行、`prepareSlotOAuth` 的选择 |
| `monitor::MonitorHost`、`leader::Leadership` | vm2d | 列槽、出口、IPv6 开关、dead_slot_reap 配置、leader 判定 |
| `store::OauthStore`、`lifecycle::LifecycleStore` | vm2-store | PG 咨询锁；`credential_lifecycles` / 事件表写入 |
| `credfile::MachineProfileSource`、`import::PersistOptions.machine_profile` | vm2-slot（S2） | 机器画像来源与 CRAG 判定 |

## 测试

`bash .cache/vm2-rust/tools/lbuild.sh oauth <工作树> -- test -p vm2-oauth`。测试临时目录必须保留 Unix 权限位
（要比对 0444 封存），本机外接盘是 exFAT，会自动改用 `.cache/vm2-rust/tmp-oauth/scratch`（用完即删），也可用
`VM2_OAUTH_SCRATCH` 指定。重新生成黄金样例：把 node_modules 软链进工作树后
`node tests/golden-gen/gen.mjs <工作树> <golden 目录> <fixtures 目录> <临时目录>`，用完删软链。

## 待做（后续包接）

- sub2api / vm2api-vm-package 导出文件导入（`oauth/sub2api-account.mjs`）：`import::plan_import` 只识别出
  `Sub2apiExport`，转换未做。
- 重置卡兑换的租约 / fence 文件状态机（`claude-reset-credits.mjs redeemClaudeResetCredit`）：已有查询投影、
  兑换请求体与答复映射。
- CRAG 内核优先的用量探测与 Fable 权益探测（`crs-usage-probe.mjs`），以及 `usage-cache.mjs`、
  `usage-probe-monitor.mjs`、`slot-plan-sync.mjs`、`active-usage-query.mjs`：已有 `usage-interpret.mjs` 全部与
  kin-worker 兜底查询。
- 凭据生命周期的请求统计、面板叠加与 PG 聚合（`stats/credential-lifecycle-tracker.mjs` 其余部分）：已有凭据
  状态迁移与写入 trait。
- 导入编排（开机、重载内核、预热、官方 CC 初装排队，`import-commit.mjs`）属 S6；本包提供凭据写入、vm.json
  变换与生命周期调用。
