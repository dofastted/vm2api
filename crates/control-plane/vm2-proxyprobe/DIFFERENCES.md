# vm2-proxyprobe：与 Node（2.0.148.2）的已登记差异

等价性证明：`tests/probe_golden.rs` 对 `tests/golden/probe.json`（`tests/golden/gen/probe.mjs` 跑 src/ 里真的
`ProxyPool`、真的 socks / https-proxy-agent / node-fetch，和真的 `reconcileProxyScheduleHold`），29 个场景、295 项比对、
0 差异。比对内容：判定对象，每一行的健康列（status / enabled / consecutive_failures / last_error / latency* / geo*），
每个槽记录的调度字段（schedule_hold / schedulable / schedule_disabled_reason / proxy），停 / 恢复调度的调用及原因，出口 helper
的检查和修复调用，节点测速请求，告警，以及每个假代理收到的字节。下表以外的差异一律视为缺陷。

## 判死 / 停调度规则（与 Node 逐条一致，黄金样例覆盖）

| # | 规则 | Node 位置 | 场景 |
|---|---|---|---|
| R1 | SOCKS/HTTP 握手失败才计入失败次数；失败满 `max_failures`（默认 2，`|| 2`）→ `enabled=false, status=dead`，该行**控制面**槽挂 `proxy_cooldown`（`proxy_probe_failed:<错误>`） | `_applyProbeResultInner` :2933 | remote_auth_rejected_dead, remote_auth_required_no_creds, forwarder_timeout_boot_grace |
| R2 | 开机宽限（`boot_grace_min`，默认 10）内，超时类错误（`/^([a-z_]+_)?timeout(：|$)/`）把连续失败压在 `max_failures-1`，不判死；认证 / 拒绝 / 非代理照常判死 | :2925, `bootStormShaped` :348 | forwarder_timeout_boot_grace |
| R3 | 延迟目标失败只写 `latency_error`，不算代理失败 | `probeOne` :2125 | latency_errors_do_not_hurt_health |
| R4 | 出口 helper 修不好 → `scope: egress`：行保持 ok/enabled，`last_error=egress_down:<原因>`，只停**本机且运行中**的控制面槽，其余槽恢复 | :2905, `_egressState` :2137 | egress_helper_down_unrepairable |
| R5 | helper 检查不可用（`pending`）、行被操作员中途改动（`probe_superseded`）、内部错误：不下结论，行和槽都不动 | :2112, :2120, :2525 | egress_pending_no_verdict, operator_edit_mid_probe |
| R6 | 运维停用（dead 且无 last_error）：不进 probeAll，单测也不改健康 | :2690, :2891 | operator_disabled_left_alone |
| R7 | 探测判死的行（dead 且有 last_error）仍在 probeAll 里，恢复后自动启用并解除本行的槽保留 | :2896 | remote_recovers_from_auto_dead |
| R8 | 节点槽：每个节点独立计数，满 `max_failures` 只停该节点的槽（`proxy_probe_failed:node:<code>`），成功后恢复；`pending` 不计数；只有节点在用的行由节点结论决定行状态，且永不停用该行 | `_probeNodeSite` :999, `_applyNodeOnlyVerdict` :1071 | node_slots_split, node_only_row |
| R9 | 本机出口行（px-local）恒为 ok；节点出口行跟随节点链路（ready → ok，idle/connecting → pending，其他 → fail），不停用 | `probeOne` :2060 | node_local_rows |
| R10 | IPv6 关闭时 IPv6 行：policy，不探测，不改健康 | :2044 | ipv6_policy |
| R11 | api.anthropic.com 与地理只作信息展示，从不改健康或槽 | :2556, :2729 | anthropic_checks, geo_detect |

**探测从不改槽的出口**：判定只经 vm2-slot `ExitController::probe_result`（行健康 + `proxy_cooldown` 保留），不写 `vm.proxy`、不换绑；
整机用例 `vm2d/tests/probe_e2e.rs` 核对每个槽的 `vm.proxy` 前后逐字节相同、行的绑定列表不变。

## 允许的差异

| # | 位置 | Node 行为 | Rust 行为 | 理由 / 影响 |
|---|---|---|---|---|
| PROBE-01 | server.mjs:927 `repairEgress` → `ensureProxyEgress` | 检查到 helper 没在跑 / 没监听，就当场重建 helper（建网络、iptables、拉起 kin-egress）再查一次 | vm2d 的修复是空操作（打 warn 日志）；再查一次仍失败 → 按 Node 的 R4 给 `egress_down`（只保留本机运行中的控制面槽，行不停用） | 出口宿主执行器还没接（vm2d I1b-02，等 I2b / 出口执行器包）。判定规则与 Node 相同，只是「修好后恢复」要等执行器；切换时 helper 都在跑（V3 认领），不影响现有槽。**切换后再做**：接上执行器后把 `HelperCheck::repair` 换成 `ensure_proxy_egress`（`should_start` 已按 Node 传入） |
| PROBE-02 | 假代理记录的 TLS 结束状态 | 握手完成后立即销毁 socket，假服务端看到 `client_aborted` | 刷出 Finished，假服务端看到 `established` | 只是测试替身记录的时序；结论（成功 / 失败及错误码）逐项比对一致。字节比对覆盖到 ClientHello 之前的全部内容 |
| PROBE-03 | `proxy-anthropic-probe.mjs` `tlsErrorVerdict` 的 `error` 文本 | 自签证书：`DEPTH_ZERO_SELF_SIGNED_CERT self-signed certificate; …`（OpenSSL） | `UNABLE_TO_VERIFY_LEAF_SIGNATURE unable to verify the first certificate`（rustls 把自签和未知签发者都报为 UnknownIssuer） | 稳定码 `code: tls_cert_invalid` 相同；只是面板上的说明文字。证书域名不符的文字（`ERR_TLS_CERT_ALTNAME_INVALID Hostname/IP does not match …`）与 Node 逐字相同 |
| PROBE-04 | server.mjs:886 `localExitUrl` → `nodeEgressProxyUrl` | 节点出口的 SOCKS 前端（经 SSH 转发）存在时，节点出口行的 api.anthropic.com 检查和地理走它 | vm2d 还没启动节点 SOCKS 前端（vm2-cluster `egress_socks` 未接）：节点出口行的这两项回 `node_egress_unavailable`（Node 在前端不可用时的同一答复） | 只影响节点出口行的信息展示；健康判定不经它。**切换后再做**：启动 `NodeEgressSocks` 后把 `ClusterProbeNodes::local_exit_url` 指过去 |
| PROBE-05 | proxy-timezone.mjs:94 `fillVmTimezoneFromExit` → `persistVmTimezone` | 写记录（timezone、source、fingerprint / machine_profile 的时区），同时改身份文件、credentials.json 的 machineProfile、kernel.json | vm2d 只写记录的这几项；身份投影、credentials、kernel.json 由随后的开机按记录写出（`start_ready` 本就在填完时区后执行）；节点槽无节点出口行时（Node 的 `exitGeo` 分支）不填 | 开机路径里填时区之后紧接着就是开机，产物相同；没填到的情况下记录时区保持为空（与 Node 地理查询失败时相同） |
| PROBE-06 | `_probeAndApply` 的 `_activeProbes`（WeakMap，按行对象） | 同一行对象并发探测共用一次 | 按行身份（`Pool::row_identity`）共用 | 同语义：行对象被替换（停用 / 改连接）后身份也变 |
| PROBE-07 | `_socksProbe` 等的 socket 级取消（`ipv6_enabled` 关闭时销毁在途 IPv6 探测 socket） | 立即销毁 | 探测结束时重新检查策略（`finish` 里同样的检查），结论为 policy、不改健康 | 结果相同（policy），只是在途连接多存活到它自己的超时 |

## 测试

- `cargo test -p vm2-proxyprobe --features fakeworld --test probe_golden`（无 Node / 无数据库；黄金样例已提交）。
- 重新录：`cargo build -p vm2-proxyprobe --features fakeworld --bin vm2-proxyprobe-fake`，然后
  `FAKE_BIN=<target>/debug/vm2-proxyprobe-fake NODE_MODULES=<项目>/.cache/vm2-merge-201201/node_modules bash tests/golden/gen/run.sh`
  （Node 在 sandbox-exec 下只能连回环；只信合成测试 CA；脚本自己建 / 删 node_modules 软链接和临时目录）。
- 整机：`VM2API_TEST_PG_URL=… cargo test -p vm2d --test probe_e2e`（schema `probe_e2e_*`，结束删除）。
