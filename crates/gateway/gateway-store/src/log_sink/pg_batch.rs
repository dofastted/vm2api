use super::{
    PendingToolContinuationMerge, QueuedDebugRow, apply_tool_continuation_to_debug_json,
    attempts_unnest_sql, build_compact_tool_continuation_debug_json, debug_unnest_sql, strip_nul,
    strip_nul_opt, usage_unnest_sql,
};
use crate::auth::now_iso;
use crate::models::{RequestAttemptRow, RequestDebugRow, UsageLogRow};
use std::collections::HashSet;
use tokio_postgres::types::ToSql;

// ============================================================================
// PostgreSQL 18 UNNEST batch writer with SAVEPOINT debug isolation & poison-row fallback
// ============================================================================

pub(crate) async fn exec_usage_unnest_pg(
    client: &impl deadpool_postgres::GenericClient,
    rows: &[UsageLogRow],
) -> Result<u64, tokio_postgres::Error> {
    let stmt = client.prepare_cached(usage_unnest_sql()).await?;
    let n = rows.len();
    let mut id = Vec::with_capacity(n);
    let mut request_id = Vec::with_capacity(n);
    let mut created_at = Vec::with_capacity(n);
    let mut log_mode = Vec::with_capacity(n);
    let mut method = Vec::with_capacity(n);
    let mut path = Vec::with_capacity(n);
    let mut protocol = Vec::with_capacity(n);
    let mut model = Vec::with_capacity(n);
    let mut stream = Vec::with_capacity(n);
    let mut status = Vec::with_capacity(n);
    let mut duration_ms = Vec::with_capacity(n);
    let mut api_key_kind = Vec::with_capacity(n);
    let mut api_key_id = Vec::with_capacity(n);
    let mut vm_id = Vec::with_capacity(n);
    let mut account_id = Vec::with_capacity(n);
    let mut workspace = Vec::with_capacity(n);
    let mut input_tokens = Vec::with_capacity(n);
    let mut output_tokens = Vec::with_capacity(n);
    let mut error_code = Vec::with_capacity(n);
    let mut error_message = Vec::with_capacity(n);
    let mut user_agent = Vec::with_capacity(n);
    let mut ip_address = Vec::with_capacity(n);
    let mut api_key_presented = Vec::with_capacity(n);
    let mut has_tools = Vec::with_capacity(n);
    let mut via = Vec::with_capacity(n);
    let mut cache_read_tokens = Vec::with_capacity(n);
    let mut cache_creation_tokens = Vec::with_capacity(n);
    let mut cache_creation_5m_tokens = Vec::with_capacity(n);
    let mut cache_creation_1h_tokens = Vec::with_capacity(n);
    let mut requested_model = Vec::with_capacity(n);
    let mut upstream_model = Vec::with_capacity(n);
    let mut model_mismatch = Vec::with_capacity(n);
    let mut first_token_ms = Vec::with_capacity(n);
    let mut first_byte_ms = Vec::with_capacity(n);
    let mut generation_ms = Vec::with_capacity(n);
    let mut stop_reason = Vec::with_capacity(n);
    let mut attempt_count = Vec::with_capacity(n);
    let mut final_state = Vec::with_capacity(n);
    let mut final_account_id = Vec::with_capacity(n);
    let mut usage_account_id = Vec::with_capacity(n);
    let mut input_cost = Vec::with_capacity(n);
    let mut output_cost = Vec::with_capacity(n);
    let mut cache_read_cost = Vec::with_capacity(n);
    let mut cache_creation_cost = Vec::with_capacity(n);
    let mut web_search_requests = Vec::with_capacity(n);
    let mut web_search_cost = Vec::with_capacity(n);
    let mut total_cost = Vec::with_capacity(n);
    let mut pricing_model = Vec::with_capacity(n);
    let mut price_source = Vec::with_capacity(n);
    let mut price_version = Vec::with_capacity(n);
    let mut user_id = Vec::with_capacity(n);
    let mut group_id = Vec::with_capacity(n);
    let mut actual_cost = Vec::with_capacity(n);
    let mut rate_multiplier = Vec::with_capacity(n);
    let mut service_tier = Vec::with_capacity(n);
    let mut upstream_service_tier = Vec::with_capacity(n);
    let mut speed = Vec::with_capacity(n);
    let mut long_context = Vec::with_capacity(n);
    let mut session_id = Vec::with_capacity(n);
    let mut outbound_session_id = Vec::with_capacity(n);
    let mut scheduler_session_id = Vec::with_capacity(n);
    let mut reasoning_effort = Vec::with_capacity(n);
    let mut actual_reasoning_effort = Vec::with_capacity(n);
    let mut inbound_device_id = Vec::with_capacity(n);
    let mut upstream_status = Vec::with_capacity(n);
    let mut upstream_400_message = Vec::with_capacity(n);
    let mut intercept = Vec::with_capacity(n);
    let mut jev_state = Vec::with_capacity(n);
    let mut vm_owner_user_id = Vec::with_capacity(n);
    let mut image_model = Vec::with_capacity(n);
    let mut image_usage = Vec::with_capacity(n);
    let mut image_input_tokens = Vec::with_capacity(n);
    let mut image_output_tokens = Vec::with_capacity(n);
    let mut image_cost = Vec::with_capacity(n);
    let mut advisor_usage = Vec::with_capacity(n);
    let mut advisor_cost = Vec::with_capacity(n);
    let mut upstream_type = Vec::with_capacity(n);
    let mut error_details = Vec::with_capacity(n);

    for r in rows {
        let row_id = if r.id.is_empty() {
            strip_nul(&r.request_id)
        } else {
            strip_nul(&r.id)
        };
        let req_id = if r.request_id.is_empty() {
            None
        } else {
            Some(strip_nul(&r.request_id))
        };
        let ts = if r.created_at.is_empty() {
            now_iso()
        } else {
            strip_nul(&r.created_at)
        };
        id.push(row_id);
        request_id.push(req_id);
        created_at.push(ts);
        log_mode.push(strip_nul_opt(&r.log_mode));
        method.push(strip_nul_opt(&r.method));
        path.push(strip_nul_opt(&r.path));
        protocol.push(strip_nul_opt(&r.protocol));
        model.push(strip_nul_opt(&r.model));
        stream.push(r.stream);
        status.push(r.status);
        duration_ms.push(r.duration_ms);
        api_key_kind.push(strip_nul_opt(&r.api_key_kind));
        api_key_id.push(strip_nul_opt(&r.api_key_id));
        vm_id.push(strip_nul_opt(&r.vm_id));
        account_id.push(strip_nul_opt(&r.account_id));
        workspace.push(strip_nul_opt(&r.workspace));
        input_tokens.push(r.input_tokens);
        output_tokens.push(r.output_tokens);
        error_code.push(strip_nul_opt(&r.error_code));
        error_message.push(strip_nul_opt(&r.error_message));
        user_agent.push(strip_nul_opt(&r.user_agent));
        ip_address.push(strip_nul_opt(&r.ip_address));
        api_key_presented.push(strip_nul_opt(&r.api_key_presented));
        has_tools.push(r.has_tools);
        via.push(strip_nul_opt(&r.via));
        cache_read_tokens.push(r.cache_read_tokens);
        cache_creation_tokens.push(r.cache_creation_tokens);
        cache_creation_5m_tokens.push(r.cache_creation_5m_tokens);
        cache_creation_1h_tokens.push(r.cache_creation_1h_tokens);
        requested_model.push(strip_nul_opt(&r.requested_model));
        upstream_model.push(strip_nul_opt(&r.upstream_model));
        model_mismatch.push(r.model_mismatch);
        first_token_ms.push(r.first_token_ms);
        first_byte_ms.push(r.first_byte_ms);
        generation_ms.push(r.generation_ms);
        stop_reason.push(strip_nul_opt(&r.stop_reason));
        attempt_count.push(r.attempt_count);
        final_state.push(strip_nul_opt(&r.final_state));
        final_account_id.push(strip_nul_opt(&r.final_account_id));
        usage_account_id.push(strip_nul_opt(&r.usage_account_id));
        input_cost.push(r.input_cost);
        output_cost.push(r.output_cost);
        cache_read_cost.push(r.cache_read_cost);
        cache_creation_cost.push(r.cache_creation_cost);
        web_search_requests.push(r.web_search_requests);
        web_search_cost.push(r.web_search_cost);
        total_cost.push(r.total_cost);
        pricing_model.push(strip_nul_opt(&r.pricing_model));
        price_source.push(strip_nul_opt(&r.price_source));
        price_version.push(strip_nul_opt(&r.price_version));
        user_id.push(strip_nul_opt(&r.user_id));
        group_id.push(r.group_id);
        actual_cost.push(r.actual_cost);
        rate_multiplier.push(r.rate_multiplier);
        service_tier.push(strip_nul_opt(&r.service_tier));
        upstream_service_tier.push(strip_nul_opt(&r.upstream_service_tier));
        speed.push(strip_nul_opt(&r.speed));
        long_context.push(r.long_context);
        session_id.push(strip_nul_opt(&r.session_id));
        outbound_session_id.push(strip_nul_opt(&r.outbound_session_id));
        scheduler_session_id.push(strip_nul_opt(&r.scheduler_session_id));
        reasoning_effort.push(strip_nul_opt(&r.reasoning_effort));
        actual_reasoning_effort.push(strip_nul_opt(&r.actual_reasoning_effort));
        inbound_device_id.push(strip_nul_opt(&r.inbound_device_id));
        upstream_status.push(r.upstream_status);
        upstream_400_message.push(strip_nul_opt(&r.upstream_400_message));
        intercept.push(strip_nul_opt(&r.intercept));
        jev_state.push(strip_nul_opt(&r.jev_state));
        vm_owner_user_id.push(strip_nul_opt(&r.vm_owner_user_id));
        image_model.push(strip_nul_opt(&r.image_model));
        image_usage.push(strip_nul_opt(&r.image_usage));
        image_input_tokens.push(r.image_input_tokens);
        image_output_tokens.push(r.image_output_tokens);
        image_cost.push(r.image_cost);
        advisor_usage.push(strip_nul_opt(&r.advisor_usage));
        advisor_cost.push(r.advisor_cost);
        upstream_type.push(strip_nul_opt(&r.upstream_type));
        error_details.push(strip_nul_opt(&r.error_details));
    }

    let snapshots: Vec<_> = rows
        .iter()
        .map(|r| r.image_billing_snapshot.as_ref())
        .collect();
    let params: [&(dyn ToSql + Sync); 79] = [
        &id,
        &request_id,
        &created_at,
        &log_mode,
        &method,
        &path,
        &protocol,
        &model,
        &stream,
        &status,
        &duration_ms,
        &api_key_kind,
        &api_key_id,
        &vm_id,
        &account_id,
        &workspace,
        &input_tokens,
        &output_tokens,
        &error_code,
        &error_message,
        &user_agent,
        &ip_address,
        &api_key_presented,
        &has_tools,
        &via,
        &cache_read_tokens,
        &cache_creation_tokens,
        &cache_creation_5m_tokens,
        &cache_creation_1h_tokens,
        &requested_model,
        &upstream_model,
        &model_mismatch,
        &first_token_ms,
        &first_byte_ms,
        &generation_ms,
        &stop_reason,
        &attempt_count,
        &final_state,
        &final_account_id,
        &usage_account_id,
        &input_cost,
        &output_cost,
        &cache_read_cost,
        &cache_creation_cost,
        &web_search_requests,
        &web_search_cost,
        &total_cost,
        &pricing_model,
        &price_source,
        &price_version,
        &user_id,
        &group_id,
        &actual_cost,
        &rate_multiplier,
        &service_tier,
        &upstream_service_tier,
        &speed,
        &long_context,
        &session_id,
        &outbound_session_id,
        &scheduler_session_id,
        &reasoning_effort,
        &actual_reasoning_effort,
        &inbound_device_id,
        &upstream_status,
        &upstream_400_message,
        &intercept,
        &jev_state,
        &vm_owner_user_id,
        &image_model,
        &image_usage,
        &image_input_tokens,
        &image_output_tokens,
        &image_cost,
        &advisor_usage,
        &advisor_cost,
        &upstream_type,
        &error_details,
        &snapshots,
    ];
    client.execute(&stmt, &params).await
}

async fn exec_attempts_unnest_pg(
    client: &deadpool_postgres::Transaction<'_>,
    rows: &[RequestAttemptRow],
) -> Result<(), tokio_postgres::Error> {
    let stmt = client.prepare_cached(attempts_unnest_sql()).await?;
    let n = rows.len();
    let mut request_id = Vec::with_capacity(n);
    let mut attempt_no = Vec::with_capacity(n);
    let mut vm_id = Vec::with_capacity(n);
    let mut account_id = Vec::with_capacity(n);
    let mut model = Vec::with_capacity(n);
    let mut selection_reason = Vec::with_capacity(n);
    let mut selection_notes_json = Vec::with_capacity(n);
    let mut started_at = Vec::with_capacity(n);
    let mut completed_at = Vec::with_capacity(n);
    let mut upstream_status = Vec::with_capacity(n);
    let mut error_scope = Vec::with_capacity(n);
    let mut action = Vec::with_capacity(n);
    let mut cooldown_until = Vec::with_capacity(n);
    let mut downstream_committed = Vec::with_capacity(n);
    let mut terminal_state = Vec::with_capacity(n);
    let mut usage_json = Vec::with_capacity(n);
    let mut wait_ms = Vec::with_capacity(n);
    let mut ttft_ms = Vec::with_capacity(n);
    let mut latency_ms = Vec::with_capacity(n);
    let mut queue_wait_ms = Vec::with_capacity(n);
    let mut scheduling_ms = Vec::with_capacity(n);
    let mut error_code = Vec::with_capacity(n);
    let mut upstream_type = Vec::with_capacity(n);
    let mut error_details_json = Vec::with_capacity(n);
    let mut hop_request_id = Vec::with_capacity(n);
    let mut provider_run_id = Vec::with_capacity(n);
    let mut provider_turn_id = Vec::with_capacity(n);
    let mut provider_attempt_id = Vec::with_capacity(n);
    let mut provider_request_id = Vec::with_capacity(n);

    for r in rows {
        let start = r
            .started_at
            .clone()
            .or_else(|| r.completed_at.clone())
            .unwrap_or_else(now_iso);
        request_id.push(strip_nul(&r.request_id));
        attempt_no.push(r.attempt_no);
        vm_id.push(strip_nul_opt(&r.vm_id));
        account_id.push(strip_nul_opt(&r.account_id));
        model.push(strip_nul_opt(&r.model));
        selection_reason.push(strip_nul_opt(&r.selection_reason));
        selection_notes_json.push(strip_nul_opt(&r.selection_notes_json));
        started_at.push(strip_nul(&start));
        completed_at.push(strip_nul_opt(&r.completed_at));
        upstream_status.push(r.upstream_status);
        error_scope.push(strip_nul_opt(&r.error_scope));
        action.push(strip_nul_opt(&r.action));
        cooldown_until.push(r.cooldown_until);
        downstream_committed.push(if r.downstream_committed.unwrap_or(0) > 0 {
            1i32
        } else {
            0i32
        });
        terminal_state.push(strip_nul_opt(&r.terminal_state));
        usage_json.push(strip_nul_opt(&r.usage_json));
        wait_ms.push(r.wait_ms);
        ttft_ms.push(r.ttft_ms);
        latency_ms.push(r.latency_ms);
        queue_wait_ms.push(r.queue_wait_ms);
        scheduling_ms.push(r.scheduling_ms);
        error_code.push(strip_nul_opt(&r.error_code));
        upstream_type.push(strip_nul_opt(&r.upstream_type));
        error_details_json.push(strip_nul_opt(&r.error_details_json));
        hop_request_id.push(strip_nul_opt(&r.hop_request_id));
        provider_run_id.push(strip_nul_opt(&r.provider_run_id));
        provider_turn_id.push(strip_nul_opt(&r.provider_turn_id));
        provider_attempt_id.push(r.provider_attempt_id);
        provider_request_id.push(strip_nul_opt(&r.provider_request_id));
    }

    let params: [&(dyn ToSql + Sync); 29] = [
        &request_id,
        &attempt_no,
        &vm_id,
        &account_id,
        &model,
        &selection_reason,
        &selection_notes_json,
        &started_at,
        &completed_at,
        &upstream_status,
        &error_scope,
        &action,
        &cooldown_until,
        &downstream_committed,
        &terminal_state,
        &usage_json,
        &wait_ms,
        &ttft_ms,
        &latency_ms,
        &queue_wait_ms,
        &scheduling_ms,
        &error_code,
        &upstream_type,
        &error_details_json,
        &hop_request_id,
        &provider_run_id,
        &provider_turn_id,
        &provider_attempt_id,
        &provider_request_id,
    ];
    client.execute(&stmt, &params).await?;
    Ok(())
}

async fn exec_debug_unnest_pg(
    client: &deadpool_postgres::Transaction<'_>,
    rows: &[RequestDebugRow],
) -> Result<(), tokio_postgres::Error> {
    let stmt = client.prepare_cached(debug_unnest_sql()).await?;
    let n = rows.len();
    let mut request_id = Vec::with_capacity(n);
    let mut ts = Vec::with_capacity(n);
    let mut record_json = Vec::with_capacity(n);
    for r in rows {
        request_id.push(strip_nul(&r.request_id));
        ts.push(strip_nul(&r.ts));
        record_json.push(strip_nul(&r.record_json));
    }
    let params: [&(dyn ToSql + Sync); 3] = [&request_id, &ts, &record_json];
    client.execute(&stmt, &params).await?;
    Ok(())
}

async fn exec_tool_continuation_merge_pg(
    client: &deadpool_postgres::Transaction<'_>,
    merge: &PendingToolContinuationMerge,
    max_debug_bytes: usize,
) -> Result<(), tokio_postgres::Error> {
    let parent_id = strip_nul(&merge.parent_request_id);
    let delta_ms = merge.duration_ms.max(0);
    if delta_ms > 0 {
        let upd = client
            .prepare_cached(
                "UPDATE usage_logs SET duration_ms = COALESCE(duration_ms, 0) + $1::bigint WHERE request_id = $2::text",
            )
            .await?;
        client.execute(&upd, &[&delta_ms, &parent_id]).await?;
    }
    let get_dbg = client
        .prepare_cached("SELECT ts, record_json FROM request_log_debug WHERE request_id = $1::text")
        .await?;
    let upsert_dbg = client
        .prepare_cached(
            "INSERT INTO request_log_debug (request_id, ts, record_json) VALUES ($1::text, $2::text, $3::text) \
             ON CONFLICT (request_id) DO UPDATE SET ts = EXCLUDED.ts, record_json = EXCLUDED.record_json",
        )
        .await?;
    if let Some(dbg_row) = client.query_opt(&get_dbg, &[&parent_id]).await? {
        let existing_ts: String = dbg_row.get(0);
        let existing_json: String = dbg_row.get(1);
        if let Some(updated_json) = apply_tool_continuation_to_debug_json(
            &existing_json,
            delta_ms,
            &merge.continuation,
            max_debug_bytes,
        ) {
            let ts = if existing_ts.is_empty() {
                now_iso()
            } else {
                strip_nul(&existing_ts)
            };
            client
                .execute(&upsert_dbg, &[&parent_id, &ts, &strip_nul(&updated_json)])
                .await?;
        }
    } else {
        let get_usage = client
            .prepare_cached(
                "SELECT created_at, duration_ms FROM usage_logs WHERE request_id = $1::text",
            )
            .await?;
        if let Some(parent_row) = client.query_opt(&get_usage, &[&parent_id]).await? {
            let created_at: Option<String> = parent_row.get(0);
            let total_dur: Option<i64> = parent_row.get(1);
            let ts = created_at
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(strip_nul)
                .or_else(|| {
                    (!merge.continuation.ts.trim().is_empty())
                        .then(|| strip_nul(merge.continuation.ts.trim()))
                })
                .unwrap_or_else(now_iso);
            let dur = total_dur.unwrap_or(delta_ms);
            let compact_json = build_compact_tool_continuation_debug_json(
                &parent_id,
                &ts,
                dur,
                &merge.continuation,
                max_debug_bytes,
            );
            client
                .execute(&upsert_dbg, &[&parent_id, &ts, &strip_nul(&compact_json)])
                .await?;
        }
    }
    Ok(())
}

pub(super) struct PgBatchFlushOutcome {
    pub(super) usage_ok: usize,
    pub(super) attempts_ok: usize,
    pub(super) debug_ok: usize,
    pub(super) merges_ok: usize,
    pub(super) errors: usize,
    pub(super) committed: bool,
    pub(super) committed_request_ids: Vec<String>,
    pub(super) committed_row_ids: Vec<String>,
}

impl PgBatchFlushOutcome {
    fn uncommitted(errors: usize) -> Self {
        Self {
            usage_ok: 0,
            attempts_ok: 0,
            debug_ok: 0,
            merges_ok: 0,
            errors: errors.max(1),
            committed: false,
            committed_request_ids: Vec::new(),
            committed_row_ids: Vec::new(),
        }
    }
}

fn push_committed_id(out: &mut Vec<String>, seen: &mut HashSet<String>, raw_id: &str) {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return;
    }
    if seen.insert(trimmed.to_owned()) {
        out.push(trimmed.to_owned());
    }
}

fn record_usage_row_locator(
    row: &UsageLogRow,
    req_ids: &mut Vec<String>,
    req_seen: &mut HashSet<String>,
    row_ids: &mut Vec<String>,
    row_seen: &mut HashSet<String>,
) {
    let rid = row.request_id.trim();
    if !rid.is_empty() {
        push_committed_id(req_ids, req_seen, rid);
    } else {
        push_committed_id(row_ids, row_seen, &row.id);
    }
}

pub(super) async fn flush_batch_pg(
    pool: &deadpool_postgres::Pool,
    usage_rows: &[UsageLogRow],
    attempt_rows: &[RequestAttemptRow],
    debug_rows: &[QueuedDebugRow],
    merge_items: &[PendingToolContinuationMerge],
    max_debug_bytes: usize,
    synchronous_commit: bool,
) -> PgBatchFlushOutcome {
    let mut connection = match pool.get().await {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(error = %err, "pg log sink pool acquire failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    };

    let mut usage_ok = 0usize;
    let mut attempts_ok = 0usize;
    let mut debug_ok = 0usize;
    let mut merges_ok = 0usize;
    let mut errors = 0usize;
    let mut committed_request_ids: Vec<String> = Vec::new();
    let mut committed_seen: HashSet<String> = HashSet::new();
    let mut committed_row_ids: Vec<String> = Vec::new();
    let mut committed_row_seen: HashSet<String> = HashSet::new();

    // Fast recycling does not reset transactions. Drop queues ROLLBACK before any
    // subsequent borrower can issue a query, including on cancellation or early return.
    let client = match connection.transaction().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::warn!(error = %err, "pg log sink BEGIN failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    };
    if !synchronous_commit {
        if let Err(err) = client
            .batch_execute("SET LOCAL synchronous_commit = off")
            .await
        {
            tracing::warn!(error = %err, "pg log sink SET LOCAL failed");
            return PgBatchFlushOutcome::uncommitted(1);
        }
    } else if let Err(err) = client
        .batch_execute("SET LOCAL synchronous_commit = on")
        .await
    {
        tracing::warn!(error = %err, "pg log sink SET LOCAL failed");
        return PgBatchFlushOutcome::uncommitted(1);
    }

    // 1. usage_logs inside SAVEPOINT so poison-row fallback preserves remaining tables.
    if !usage_rows.is_empty() {
        if let Err(err) = client.batch_execute("SAVEPOINT sp_usage").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_usage failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_usage_unnest_pg(&client, usage_rows).await.map(|_| ()) {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_usage").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_usage failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                usage_ok = usage_rows.len();
                for row in usage_rows {
                    record_usage_row_locator(
                        row,
                        &mut committed_request_ids,
                        &mut committed_seen,
                        &mut committed_row_ids,
                        &mut committed_row_seen,
                    );
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute("ROLLBACK TO SAVEPOINT sp_usage; RELEASE SAVEPOINT sp_usage")
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = usage_rows.len(), "usage_logs batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = usage_rows.len(), "usage_logs batch failed, isolating poison rows");
                for row in usage_rows {
                    if client
                        .batch_execute("SAVEPOINT sp_usage_row")
                        .await
                        .is_err()
                    {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_usage_unnest_pg(&client, std::slice::from_ref(row))
                        .await
                        .map(|_| ())
                    {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_usage_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            usage_ok += 1;
                            record_usage_row_locator(
                                row,
                                &mut committed_request_ids,
                                &mut committed_seen,
                                &mut committed_row_ids,
                                &mut committed_row_seen,
                            );
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_usage_row; RELEASE SAVEPOINT sp_usage_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. request_attempts inside SAVEPOINT.
    if !attempt_rows.is_empty() {
        if let Err(err) = client.batch_execute("SAVEPOINT sp_attempts").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_attempts failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_attempts_unnest_pg(&client, attempt_rows).await {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_attempts").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_attempts failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                attempts_ok = attempt_rows.len();
                for row in attempt_rows {
                    push_committed_id(
                        &mut committed_request_ids,
                        &mut committed_seen,
                        &row.request_id,
                    );
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute(
                            "ROLLBACK TO SAVEPOINT sp_attempts; RELEASE SAVEPOINT sp_attempts",
                        )
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = attempt_rows.len(), "request_attempts batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = attempt_rows.len(), "request_attempts batch failed, isolating poison rows");
                for row in attempt_rows {
                    if client.batch_execute("SAVEPOINT sp_att_row").await.is_err() {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_attempts_unnest_pg(&client, std::slice::from_ref(row)).await {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_att_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            attempts_ok += 1;
                            push_committed_id(
                                &mut committed_request_ids,
                                &mut committed_seen,
                                &row.request_id,
                            );
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_att_row; RELEASE SAVEPOINT sp_att_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. request_log_debug strictly isolated inside SAVEPOINT so debug errors never abort usage/attempts.
    if !debug_rows.is_empty() {
        let plain_debug: Vec<RequestDebugRow> = debug_rows.iter().map(|d| d.row.clone()).collect();
        if let Err(err) = client.batch_execute("SAVEPOINT sp_debug").await {
            tracing::warn!(error = %err, "pg log sink SAVEPOINT sp_debug failed");
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_debug_unnest_pg(&client, &plain_debug).await {
            Ok(()) => {
                if let Err(err) = client.batch_execute("RELEASE SAVEPOINT sp_debug").await {
                    tracing::warn!(error = %err, "pg log sink RELEASE sp_debug failed");
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                debug_ok = debug_rows.len();
                for item in debug_rows {
                    if item.notify_parent {
                        push_committed_id(
                            &mut committed_request_ids,
                            &mut committed_seen,
                            &item.row.request_id,
                        );
                    }
                }
            }
            Err(err) => {
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute("ROLLBACK TO SAVEPOINT sp_debug; RELEASE SAVEPOINT sp_debug")
                        .await
                        .is_err()
                {
                    tracing::warn!(error = %err, count = debug_rows.len(), "request_log_debug batch aborted due to connection/tx failure; requeuing batch");
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
                tracing::warn!(error = %err, count = debug_rows.len(), "request_log_debug batch failed, isolating poison rows");
                for item in debug_rows {
                    if client.batch_execute("SAVEPOINT sp_dbg_row").await.is_err() {
                        return PgBatchFlushOutcome::uncommitted(errors + 1);
                    }
                    match exec_debug_unnest_pg(&client, std::slice::from_ref(&item.row)).await {
                        Ok(()) => {
                            if client
                                .batch_execute("RELEASE SAVEPOINT sp_dbg_row")
                                .await
                                .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors + 1);
                            }
                            debug_ok += 1;
                            if item.notify_parent {
                                push_committed_id(
                                    &mut committed_request_ids,
                                    &mut committed_seen,
                                    &item.row.request_id,
                                );
                            }
                        }
                        Err(_) => {
                            errors += 1;
                            if client.client().is_closed()
                                || client
                                    .batch_execute("ROLLBACK TO SAVEPOINT sp_dbg_row; RELEASE SAVEPOINT sp_dbg_row")
                                    .await
                                    .is_err()
                            {
                                return PgBatchFlushOutcome::uncommitted(errors);
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Gemini tool-continuation merges isolated inside per-item SAVEPOINTs.
    for merge in merge_items {
        if client
            .batch_execute("SAVEPOINT sp_merge_row")
            .await
            .is_err()
        {
            return PgBatchFlushOutcome::uncommitted(errors + 1);
        }
        match exec_tool_continuation_merge_pg(&client, merge, max_debug_bytes).await {
            Ok(()) => {
                if client
                    .batch_execute("RELEASE SAVEPOINT sp_merge_row")
                    .await
                    .is_err()
                {
                    return PgBatchFlushOutcome::uncommitted(errors + 1);
                }
                merges_ok += 1;
                push_committed_id(
                    &mut committed_request_ids,
                    &mut committed_seen,
                    &merge.parent_request_id,
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    parent_request_id = %merge.parent_request_id,
                    "tool_continuation merge failed"
                );
                errors += 1;
                if client.client().is_closed()
                    || client
                        .batch_execute(
                            "ROLLBACK TO SAVEPOINT sp_merge_row; RELEASE SAVEPOINT sp_merge_row",
                        )
                        .await
                        .is_err()
                {
                    return PgBatchFlushOutcome::uncommitted(errors);
                }
            }
        }
    }

    if let Err(err) = client.commit().await {
        tracing::warn!(error = %err, "pg log sink COMMIT failed");
        return PgBatchFlushOutcome::uncommitted(errors + 1);
    }

    PgBatchFlushOutcome {
        usage_ok,
        attempts_ok,
        debug_ok,
        merges_ok,
        errors,
        committed: true,
        committed_request_ids,
        committed_row_ids,
    }
}
