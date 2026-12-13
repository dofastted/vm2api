# 槽位数据面切换（crag ⇄ wrap）

把一个**在跑的 Claude 号**从 CRAG 槽切到 cli-node（wrap）槽，或切回去，而不丢号、不换出口 IP、不换设备指纹。

工具：`scripts/slot-dataplane-switch.mjs`（在控制面机器上跑，默认 `--root=/opt/vm2api`）。

## 为什么要切

| 数据面 | 内核 | system 块谁渲染 | 零注入实测 |
| --- | --- | --- | --- |
| `crag` | CRAG print worker（真实 `claude` CLI） | CLI 自己 | **做不到**：内置工具定义结构性去不掉，`persona_preset=zero` 实测仍约 3.4k token |
| `wrap`（= `cli-node` = `native-messages`） | `kin-kernel` + `cli-node` | 槽内 native host，按 `kernel.json` 的 `system_layout` | `zero` 只剩约 20 token 的计费头 |

所以**真零注入档只能跑在 wrap 槽上**。CRAG 槽选 `zero` 与选 `official_full` 的实际注入量只差几个 token，对客户等于没区别。

`--tools ""` / `--no-chrome` 只在 TUI 模式可用，`--bare` 会丢 OAuth，print worker 也不读 `kernel.json` 的 `persona_preset`——CRAG 这条路堵死了，不要再试。

## 两条路线

工具按槽的 OS kernel 自己选：

- **in-place**：`debian-12` / `ubuntu-24.04` 等普通镜像。走 `POST /api/panel/dataplane`，只重启槽内内核。容器、凭据、代理、设备指纹全部原地不动，分钟级。
- **rebuild**：`crag-debian13` 槽。`applySlotPolicyWithRuntime` 会用 `crag_debian13_crag_only` 直接拒绝切数据面，只能删掉重建成 `debian-12`。这条路线有坑，见下。

用 `plan` 看它选了哪条：

```bash
node scripts/slot-dataplane-switch.mjs plan --vm=vm-a-170 --to=wrap
```

## 怎么用

```bash
# 1. 看计划（不动任何东西）
node scripts/slot-dataplane-switch.mjs plan --vm=vm-a-170 --to=wrap --persona=zero

# 2. 演练：每一步都打印出来，但不改生产
node scripts/slot-dataplane-switch.mjs run --vm=vm-a-170 --to=wrap --persona=zero

# 3. 真的切
node scripts/slot-dataplane-switch.mjs run --vm=vm-a-170 --to=wrap --persona=zero --apply

# 4. 中途断了就续跑（状态在 data/slot-switch/<vm_id>/state.json）
node scripts/slot-dataplane-switch.mjs run --vm=vm-a-170 --resume --apply
node scripts/slot-dataplane-switch.mjs run --vm=vm-a-170 --from-step=credential --apply

# 5. 实测注入量（必做，别只看配置字段）
node scripts/slot-dataplane-switch.mjs verify --vm=vm-a-170

# 6. 确认没问题再放回号池、开调度
node scripts/slot-dataplane-switch.mjs reattach --vm=vm-a-170 --apply
```

`status` 看当前状态和已完成的步骤，`abort --apply` 放弃状态文件（备份目录保留）。

**默认不加回号池。** `run` 跑完槽仍然是停调度、不在任何池里的；先 `verify`，自己看一眼再 `reattach`。要一气呵成就加 `--reattach`。

## 步骤与每一步的坑

### detach：单槽停调度

```
PATCH /api/panel/vm-pools/<pool>  {"vm_ids": [剩下的]}
POST  /api/panel/vms/<id>/schedulable  {"schedulable": false}
```

**绝对不要用 `POST /api/panel/vms/schedule/hold`。** 它是全局暂停、不按槽过滤：传 `{"vm_ids":[...]}` 它照样把所有可调度的槽打上维护标记（2026-12-13 踩过一次，38 个槽全中，生产停摆约 1.5 分钟）。真要恢复得用 `/api/panel/vms/schedule/resume`，而且 `reason` 必须传 hold 时传的那个字符串——hold 把它塞进 `schedule_hold.detail.tag`，`reason` 字段固定是 `maintenance`，空 body 只认缺省的 `KERNEL_UPDATE_HOLD`，否则返回 `restored: 0`。

同理 **`POST /api/panel/dataplane` 的 `ids` 必须传**：`all` 的缺省是「`ids` 不是数组就 true」，漏传等于给全机队切核。工具里写死了 `ids`。

停调度后要等 `inflight` 归零再动手，工具会轮询。

### backup：备份凭据与槽记录

备份到 `data/slot-switch/<vm_id>/`（0600）：

- `credentials.json`（来自 `vms/<id>/cli-home/.claude/credentials.json`）
- `slot.json`（槽的完整记录，含 `machine` / `fingerprint` / `seed_policy`）

**token 值不要打到终端或日志里。** 工具在进程内读文件、就地构造 `POST /api/panel/vms/import` 的 body，从不打印，也不把 token 放到命令行上。

### destroy：删槽（只在 rebuild 路线）

`DELETE /api/panel/vms/<id>` 只做 `proxyPool.unbindVm`，**不删代理**，所以出口 IP 能保住，后面绑回同一个 `px-` 就还是原来的 IP。

删除走退役流程（lock → drain → archive → destroy_and_release），远程 KVM 槽要几分钟。**唯一的完成信号是 `/opt/vm2api/vms/<id>.json` 消失**，工具会轮询到它消失为止。

### create：建槽（只在 rebuild 路线）

`POST /api/panel/vms/create`，带 `start: false`、原来的 `node_id` / `runtime_type` / `proxy_id` / 内存规格。

坑：第一次可能返回 **409 `placement_preflight_failed`**（预检里内存那条是 warn 级），但**槽其实已经建出来了**；再 create 就报 `vm id exists`。工具的判断是：返回码 >= 400 时先看 `vms/<id>.json` 在不在，在就继续往下走。

claudify 之前那次推送留下的 `[kernel-install] background <id> crag` 队列任务会在新槽上重试并失败（`crag_update_target_changed`），无害，不用管。

### fingerprint：回填设备指纹（只在 rebuild 路线，不能省）

**建槽必然重随机设备指纹**：`resolveMachineSpec()`（`src/lib/vm/machine-spec.mjs:399-414`）对 `mac` / `smbios` / `disk_serial` 是无条件 `randomMac()` / `randomSerial()` / `randomUUID()`，建槽时把旧值传进去也会被盖掉；新槽的 CC `fingerprint`（hostname / guest_machine_id / device_id / username）也是重新生成的。

**同一个号换设备指纹是已知封号模式**（「多终端共号 ＋ 跨号 ＝ 关联簇」），所以这一步不能跳过。工具趁虚拟机没启动，把备份里的 `machine.mac` / `machine.smbios` / `machine.disk_serial` 和整个 `fingerprint` 写回 `vms/<id>.json`。`ensureSlotSmbios` 只补缺失、不覆盖，所以写回之后不会被重置。

槽已经在 `running` 时工具会拒绝回填，先 `POST /api/panel/vms/<id>/stop`。

### policy / proxy / start / credential / supplier

```
PATCH /api/panel/vms/<id>            {"dataplane":"wrap","persona_preset":"zero"}
POST  /api/panel/proxies/<pid>/bind  {"vm_id":"<id>"}
POST  /api/panel/vms/<id>/start
POST  /api/panel/vms/import          {"vm_id":"<id>","access_token":"…","refresh_token":"…"}
PATCH /api/panel/vms/<id>/supplier   {"supplier_id":"platform-self"}
```

`kernel` 不在 `vmWithSlotPolicyPatch` 的可改字段里（只有 `inference_engine` / `persona_preset` / `prompt_mask_override` / `dataplane` / `crag_kernel_version`），所以换镜像只能重建。

**供应商标签一定要打回去**：没有标签的槽 heyroute 不会调度（AFO 买家 key 只调度带标签的槽）。

启动后等 `GET /api/panel/vms/<id>/diagnose` 里 `kernel` 那项 `status: ok` 再导凭据。

## 验证：只认实测注入量

配置字段对了不代表真的零注入。打一发**不带 system、不带 tools** 的请求，然后看 `GET /api/panel/usage-logs?limit=N` 里的 `actualInputTokens`——客户侧的 usage 会被内部读缓存短路，看不出真实值。

| 实测 `actualInputTokens` | 结论 |
| --- | --- |
| 约 20 | 真零注入（wrap + zero） |
| 约 3470 | 还在 CRAG 槽上，或 persona 没生效 |
| 约 3472 | 官方提示词档（`official_full`） |

`verify` 子命令就是干这个的。

## 另外两件事

- **wrap 槽一度整条路径是坏的**：Rust 网关给每个 Claude 槽都往 body 里塞 `crag_persona_preset` / `crag_prompt_spec`（统一路径在 `unified.rs` 序列化 body 时追加，failover 路径在 `failover.rs` 用 `attach_to_body_as_crag_prompt_spec = true`），cli-node 原样转发给 Anthropic，上游回 400 `crag_persona_preset: Extra inputs are not permitted`。Node 侧的 `gateCragBody()` 本来就按内核类型把这些字段摘掉了，Rust 侧漏了这道闸。修复是按 `vm.dataplane` 决定要不要挂（`VmRuntimeRecord::is_crag_dataplane()`）。现网 2.0.191 / 2.0.193 没有这个修复的话，wrap 槽任何 persona 都发不出请求。
- **新号不用切**：claudify 的新槽位设置和每次推送都能直接选槽位类型（CRAG / CLI）和注入模式，新号直接推成 wrap 槽就行。这个工具是给**已经在跑的号**用的。
