# 同一会话换账号：字段与统计

`usage_logs` 有三个会话字段，只有 `scheduler_session_id` 能用来统计换号。

| 字段 | 含义 | 换账号后 |
| --- | --- | --- |
| `session_id` | 客户端带来的会话 id，没带时为 NULL。2026-12 之前的 Gemini 行写的是占位值 `第三方`，不是会话 id | 不变 |
| `scheduler_session_id` | 调度器用来绑定账号的会话键，派发前失败的请求也有。迁移 081（PG 022）之前的行为 NULL | 不变 |
| `outbound_session_id` | 发给上游的会话 id | 会变 |

按 `outbound_session_id` 统计，换过号的会话会被拆成两个，换号率必然偏低；按 `session_id` 统计会漏掉没带会话 id 的请求。

## 换号率（PostgreSQL）

`created_at` 是请求结束时间，排序要减去 `duration_ms`。键值含 `:bg:` 的是批处理成员，多个不相关的对话共用，不参与统计。

```sql
WITH served AS (
  SELECT api_key_id, scheduler_session_id, final_account_id AS account,
         LAG(final_account_id) OVER (
           PARTITION BY api_key_id, scheduler_session_id
           ORDER BY created_at::timestamptz - COALESCE(duration_ms, 0) * INTERVAL '1 millisecond', id
         ) AS previous
  FROM usage_logs
  WHERE created_at >= to_char((now() - INTERVAL '24 hours') AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS')
    AND scheduler_session_id NOT LIKE '%:bg:%'
    AND final_account_id IS NOT NULL
    -- AND vm_id LIKE 'gemini:%'   -- 只看 Gemini
)
SELECT COUNT(*) FILTER (WHERE previous IS NOT NULL) AS follow_up_requests,
       COUNT(*) FILTER (WHERE previous <> account)  AS switched_requests,
       ROUND(100.0 * COUNT(*) FILTER (WHERE previous <> account)
             / NULLIF(COUNT(*) FILTER (WHERE previous IS NOT NULL), 0), 2) AS switch_pct,
       COUNT(DISTINCT (api_key_id, scheduler_session_id)) FILTER (WHERE previous <> account) AS switched_sessions
FROM served;
```

## 换号原因（PostgreSQL）

```sql
SELECT n->>'why' AS why, n->>'reason' AS reason, n->>'detail' AS detail, COUNT(*)
FROM request_attempts a
CROSS JOIN LATERAL jsonb_array_elements(a.selection_notes_json::jsonb) AS n
WHERE a.started_at >= to_char((now() - INTERVAL '24 hours') AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS')
  AND a.attempt_no = 1
GROUP BY 1, 2, 3
ORDER BY 4 DESC;
```

`selection_notes_json` 是 `[{why, node, reason, detail}]`，`node` 是没被选中的原账号：

- `why`：调度器的判断。`session_node_unavailable` 原账号不可用，`session_spill_busy` 原账号忙，`machine_home_unavailable` 同设备的账号不可用，`session_moved` 调度器没有给出说明。
- `reason`：原账号被排除的具体原因，例如 `quota_exhausted`、`not_schedulable`（`detail` 里是 `disabled`、`cooldown` 等）。`ephemeral_probe` 表示一次性短请求，不跟随绑定。
- 为 NULL：沿用了原账号，或者此前没有有效绑定（新会话、绑定过期）。
- `attempt_no > 1` 是同一请求内的重试换号，原因看上一次尝试的 `error_code` 和 `upstream_status`。

Codex、API 端点和 agent-sessions 不写 `request_attempts`，只能统计换号率，查不到原因。
