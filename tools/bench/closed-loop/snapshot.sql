SELECT json_build_object(
  'usage', ARRAY(SELECT row_to_json(u) FROM (
    SELECT request_id,api_key_id,status,vm_id,account_id,attempt_count,input_tokens,output_tokens,
           cache_read_tokens,cache_creation_tokens,cache_creation_5m_tokens,cache_creation_1h_tokens,
           round(total_cost::numeric * 1000000000) AS total,round(actual_cost::numeric * 1000000000) AS cost,
           error_code FROM usage_logs ORDER BY id
  ) u),
  'attempts', ARRAY(SELECT row_to_json(a) FROM (
    SELECT request_id,attempt_no,vm_id,account_id,upstream_status FROM request_attempts ORDER BY request_id,attempt_no
  ) a),
  'holds', ARRAY(SELECT json_build_array(request_id,api_key_id,op_id,dispatch_intent_at IS NOT NULL) FROM request_quota_holds),
  'unresolved', ARRAY(SELECT op_id FROM request_quota_holds WHERE dispatch_intent_at IS NOT NULL
                      AND prepare_until IS NULL AND terminal_delta IS NULL AND recover_after IS NULL ORDER BY op_id),
  'states', (SELECT json_object_agg(request_id,final_state) FROM usage_logs),
  'ops', ARRAY(SELECT json_build_array(api_key_id,op_id) FROM billing_applied_ops ORDER BY op_id),
  'keys', (SELECT json_object_agg(id,json_build_object('requests',requests,'debited',quota_requests_used,
                         'cost',round(quota_used::numeric * 1000000000),'input',tokens_in,'output',tokens_out,
                         'read',cache_read_tokens,'write',cache_creation_tokens)) FROM api_keys),
  'sticky', ARRAY(SELECT json_build_array(identity_id,pool_id,node_type,node_id,hits) FROM scheduler_sticky_bindings ORDER BY identity_id),
  'reservations', (SELECT count(*) FROM vm_daily_session_reservations),
  'epochs', (SELECT json_object_agg(board,epoch) FROM execution_board_epochs),
  'releases', (SELECT count(*) FROM execution_release_retries)
);
