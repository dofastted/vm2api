// Emit at the same once-only lifecycle boundary as the ordinary usage record.
// A client can supply a request ID. Only the gateway UUID format is safe to echo.
export function emitTranslationSummary(ctx, meta, stream, finished, write = console.info) {
  if (!meta || ctx.mode === 'off' || meta.validator === 'legacy') return
  try {
    const id = ctx.request_id
    const request_id = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i.test(id) ? id : null
    const { mode, model, validator, status, reason, duration_ms, retry_count, numbers, reply } = meta
    write(
      JSON.stringify({
        event: 'claude_translation',
        request_id,
        mode,
        model,
        validator,
        stream: !!stream,
        finished: !!finished,
        status,
        reason,
        duration_ms,
        tier: meta.tier,
        budget_ms: meta.budget_ms,
        parts: meta.parts,
        attempts: meta.attempts,
        retry_count,
        numbers,
        reply,
      }),
    )
  } catch {
    // Diagnostics must not prevent the request log from being persisted.
  }
}
