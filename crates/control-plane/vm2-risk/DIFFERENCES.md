# vm2-risk：与 Node（2.0.148.2）的允许差异登记（plan.md §6.1）

| 编号 | 用例 | 路径 | Node 值 | Rust 值 | Node 位置 | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|---|---|---|---|
| R3-1 | `step 57 match`（db.json） | `refusal_guards` 行 | 视快照年龄而定 | 不删 | src/lib/db/repos/refusal-guards-repo.mjs:200-211 | 查到已过期的拒答指纹时，只有 60 秒进程快照里还留着该行才 DELETE；快照一旦重载就只跳过不删（全仓库也没有别处调用 `pruneExpired`） | 查询从不删行，过期行一律跳过（等同 Node 快照重载后的行为）；之后同一提示词再被记住时与 Node 一样合并进旧行 | Node 的删除取决于缓存年龄，是实现偶然；请求路径上不写库 |
| R3-2 | `step 65 check  guard <fpT>`（db.json） | `$`（match.row / repo.get 返回值） | 用新请求的 first_seen/source/error 拼出的记录 | 库里实际存的行 | refusal-guards-repo.mjs:254-290 | 已过期行被快照隐藏时再 `remember`，内存记录按「新插入」拼装，而库里 upsert 保留了旧的 first_seen/source_request_id/error_message，二者不一致（≤60 秒后重载才对） | 索引在写后重读该行，显示库里的真实值 | Node 缓存缺陷；表状态两边一致 |
| R3-3 | `*` | 跨进程可见时间 | 设备封禁/冷却每请求直查 PG；指纹 60 秒快照 | 写后立即可见（本进程）；对端经 NOTIFY 重载 | refusal-guards-repo.mjs:15、architecture.md §7.3 | 指纹最长 60 秒后才对其他进程可见 | 写入后立即更新内存索引；对端收到失效通知后整表重载 | 架构 §7.3 已定的允许差异 |
| R3-4 | `*` | 指纹 / 附件 | 读 Responses `input`、`instructions` | 不读 | refusal-guard.mjs:330-345、distill-detect.mjs:103-150 | OpenAI Responses 入站的 `input` 也参与指纹与附件哈希 | 继承 vm2-review 的 D1：只认 Claude `/v1/messages` 与 Gemini `contents` | 用户 12-10 定：OpenAI 格式入站去掉 |
| R3-5 | `*` | `disposition.expires_at` | V8 `Date.parse` 全部格式 | 只认 ISO 形式 | src/lib/core/errors.mjs:372 | `rfc3339OrNull` 用 `Date.parse`，也接受 "Dec 10 2026" 之类旧格式 | 只解析 ISO 8601（vm2-store `parse_date_ms`），其他回 `null` | 值都来自本进程写的 ISO 串；集群节点转发的也是 ISO |
| R3-6 | `*` | `hit` 计数写入时机 | 同步写完才回响应 | 排进该主体的写入通道，不等 | intercept-gate.mjs:250、268、284 | `repo.hit` / `devices.hit` / `cooldowns.hit` 同步执行（出错忽略） | 计数写入排队到同一主体的串行通道，响应不等它；同主体后续写入仍按提交顺序执行，最终表状态相同。**命中时间在入队时取**（`hit_at`，12-11 修：原先在写入执行时取，机器忙时 last_seen_at 会晚一步，golden_db 偶发失败；tests/hit_time.rs 稳定复现并锁住） | Node 也忽略这些写入的失败；只差时序 |
| R3-7 | `*` | 会话封禁 | 不执行 | 不执行 | refusal-guard.mjs:1233 `matchRefusalSession`、handle-protocol.mjs:345 | fork 请求路径从不写、也不查 `refusal_session_blocks`（上游 10 分钟会话封禁已由 400 重放取代） | 同样不实现；表只为面板载入与镜像 | 与 fork 一致，登记以免误以为漏了 |
