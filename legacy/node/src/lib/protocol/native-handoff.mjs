import { StringDecoder } from 'node:string_decoder'
import { isDeepStrictEqual } from 'node:util'
import { isClaudeSlotOAuthError, makeRefusalGuardError } from '../core/errors.mjs'
import { applyClaudeSSELineToMessage, createClaudeMessageAssembler } from './convert.mjs'
import { mergeUsage } from './openai-usage.mjs'
import { isRecoverableThinkingOnly } from '../transport/go-worker-client.mjs'

const RESULT_HEADER = 'x-kin-provider-result'
const MAX_METADATA_BYTES = 32 * 1024
const MAX_BUFFER_BYTES = 64 * 1024 * 1024
const STOPS = new Set([
  'end_turn',
  'max_tokens',
  'stop_sequence',
  'tool_use',
  'pause_turn',
  'refusal',
  'model_context_window_exceeded',
  'compaction',
])
const PUBLIC_EVENTS = new Set([
  'message_start',
  'content_block_start',
  'content_block_delta',
  'content_block_stop',
  'message_delta',
  'message_stop',
  'ping',
  'error',
])
const object = (value) => value != null && typeof value === 'object' && !Array.isArray(value)
const identity = (value) =>
  typeof value === 'string' && value.length > 0 && value.length <= 256 && !/[\x00-\x1f\x7f]/.test(value)
const toolBlock = (block) => block?.type === 'tool_use'

export function negotiateNativeHandoff(exec, { managedCrag, requestPath, envelope, requestContext } = {}) {
  return (
    managedCrag === true &&
    requestPath === '/internal/v1/messages' &&
    envelope?.request_context?.purpose !== 'auto_mode_classifier' &&
    requestContext?.purpose !== 'auto_mode_classifier' &&
    Array.isArray(exec?.workerStatus?.capabilities) &&
    exec.workerStatus.capabilities.includes('native_handoff_v1')
  )
}

export function negotiateProviderResult(exec, { managedCrag, requestPath } = {}) {
  return (
    managedCrag === true &&
    requestPath === '/internal/v1/messages' &&
    Array.isArray(exec?.workerStatus?.capabilities) &&
    exec.workerStatus.capabilities.includes('provider_result_v2')
  )
}

function protocolError(code, message) {
  return Object.assign(new Error(message), { code, status: 502 })
}

function validateUsage(value, complete) {
  if (value == null) return !complete
  if (!object(value)) return false
  const valid = (item, depth = 0) => {
    if (depth > 8) return false
    if (item == null || typeof item === 'string' || typeof item === 'boolean') return true
    if (typeof item === 'number') return Number.isSafeInteger(item) && item >= 0
    if (Array.isArray(item)) return item.every((child) => valid(child, depth + 1))
    if (!object(item)) return false
    return Object.entries(item).every(
      ([key, child]) => !['__proto__', 'constructor', 'prototype'].includes(key) && valid(child, depth + 1),
    )
  }
  if (!valid(value)) return false
  for (const key of ['input_tokens', 'output_tokens', 'cache_creation_input_tokens', 'cache_read_input_tokens']) {
    if (Object.hasOwn(value, key) && (!Number.isSafeInteger(value[key]) || value[key] < 0)) return false
  }
  return (
    !complete || ['input_tokens', 'output_tokens'].every((key) => Number.isSafeInteger(value[key]) && value[key] >= 0)
  )
}

function parseProviderResult(raw) {
  let value
  try {
    const encoded = typeof raw === 'string' ? raw : JSON.stringify(raw)
    if (typeof encoded !== 'string' || Buffer.byteLength(encoded) > MAX_BUFFER_BYTES) throw new Error('size')
    value = JSON.parse(encoded)
  } catch {
    throw protocolError('native_handoff_invalid', 'Invalid native provider result metadata')
  }
  const v2 = value?.schema_version === 2
  const complete = v2 ? value.provider_complete === true && !value.error : value?.usage_complete === true
  if (
    !object(value) ||
    value.type !== 'kin_provider_result' ||
    (value.schema_version != null && value.schema_version !== 1 && !v2) ||
    (v2 && typeof value.provider_complete !== 'boolean') ||
    typeof value.usage_complete !== 'boolean' ||
    !validateUsage(value.usage, value.usage_complete) ||
    (complete
      ? !/^msg_[A-Za-z0-9_-]+$/.test(value.message_id || '') || !identity(value.model) || !STOPS.has(value.stop_reason)
      : (value.message_id != null && !/^msg_[A-Za-z0-9_-]+$/.test(value.message_id)) ||
        (value.model != null && !identity(value.model)) ||
        (value.stop_reason != null && !STOPS.has(value.stop_reason))) ||
    (value.stop_sequence != null && typeof value.stop_sequence !== 'string') ||
    (value.error != null &&
      (!object(value.error) || !identity(value.error.type) || typeof value.error.message !== 'string')) ||
    (value.http_status != null &&
      (!Number.isInteger(value.http_status) || value.http_status < 100 || value.http_status > 599)) ||
    (value.public_status != null &&
      (!Number.isInteger(value.public_status) || value.public_status < 100 || value.public_status > 599)) ||
    ['handoff_complete', 'delivery_complete', 'response_valid'].some(
      (key) => value[key] != null && typeof value[key] !== 'boolean',
    ) ||
    ['request_id', 'source', 'run_id', 'turn_id', 'execution_mode'].some(
      (key) => value[key] != null && !identity(value[key]),
    ) ||
    (value.attempt_id != null && (!Number.isSafeInteger(value.attempt_id) || value.attempt_id < 0)) ||
    ['__proto__', 'constructor', 'prototype'].some((key) => Object.hasOwn(value, key))
  ) {
    throw protocolError('native_handoff_invalid', 'Invalid native provider identity, stop reason or usage')
  }
  // V2 is the authenticated fact carrier, not the public error projection.
  // Keep its bounded raw observation intact for internal accounting/diagnosis.
  if (v2) return value
  const result = {
    type: value.type,
    message_id: value.message_id ?? null,
    model: value.model ?? null,
    stop_reason: value.stop_reason ?? null,
    stop_sequence: value.stop_sequence ?? null,
    usage: value.usage ?? null,
    usage_complete: value.usage_complete,
  }
  for (const key of ['stop_details', 'error', 'http_status', 'request_id', 'run_id', 'turn_id', 'attempt_id']) {
    if (Object.hasOwn(value, key)) result[key] = value[key]
  }
  return result
}

function mergeProviderResult(previous, next) {
  if (!previous) return next
  if (previous.schema_version !== 2 || next.schema_version !== 2) {
    if (isDeepStrictEqual(previous, next)) return previous
    throw protocolError('native_handoff_conflict', 'Conflicting native provider result metadata')
  }
  const merged = { ...previous }
  for (const [key, value] of Object.entries(next)) {
    if (value == null && previous[key] != null) continue
    if (previous[key] == null || isDeepStrictEqual(previous[key], value)) {
      merged[key] = value
      continue
    }
    const advanced =
      (['provider_complete', 'usage_complete', 'handoff_complete', 'delivery_complete'].includes(key) &&
        previous[key] === false &&
        value === true) ||
      (key === 'response_valid' && value === false) ||
      (key === 'usage' && !previous.usage_complete && validateUsage(value, next.usage_complete)) ||
      (key === 'public_status' && object(next.delivery_error) && next.delivery_error.status === value)
    if (!advanced) throw protocolError('native_handoff_conflict', 'Conflicting native provider result metadata')
    merged[key] = key === 'usage' ? mergeUsage(previous.usage, value) : value
  }
  return merged
}

function mergeAuthoritativeUsage(observed, authoritative) {
  if (!authoritative || typeof authoritative !== 'object') return observed || null
  if (!observed || typeof observed !== 'object') return authoritative
  const hasCacheBreakdown =
    authoritative.cache_creation == null && observed.cache_creation && typeof observed.cache_creation === 'object'
  const hasIterations =
    (!Array.isArray(authoritative.iterations) || authoritative.iterations.length === 0) &&
    Array.isArray(observed.iterations) &&
    observed.iterations.length > 0
  if (!hasCacheBreakdown && !hasIterations) return authoritative
  const out = { ...authoritative }
  if (hasCacheBreakdown) out.cache_creation = { ...observed.cache_creation }
  if (hasIterations) out.iterations = observed.iterations
  return out
}

/** One response's authenticated observations only; never a continuation/history ledger. */
export function createNativeHandoffState({ nativeHandoff = true, strictPassthrough = false } = {}) {
  let providerResult = null
  let failure = null
  let observedUsage = null
  let observedModel = null
  let observedStop = null
  let observedError = null
  let resultIndex = null
  const messageIds = new Set()
  const models = new Set()
  const stops = new Set()
  const stopSequences = new Set()
  const checkIdentity = () => {
    if (!providerResult) return
    if (
      resultIndex &&
      ['run_id', 'turn_id', 'attempt_id', 'message_id', 'model', 'stop_reason', 'http_status'].some(
        (key) =>
          resultIndex[key] != null &&
          providerResult[key] != null &&
          !isDeepStrictEqual(resultIndex[key], providerResult[key]),
      )
    )
      throw protocolError('native_handoff_conflict', 'Provider result index conflicts with the complete facts')
    // An agent response may aggregate multiple provider attempts and usage.
    if (!nativeHandoff) return
    if (
      [...messageIds].some((id) => providerResult.message_id != null && id !== providerResult.message_id) ||
      [...models].some((model) => providerResult.model != null && model !== providerResult.model) ||
      [...stops].some((stop) => providerResult.stop_reason != null && stop !== providerResult.stop_reason) ||
      [...stopSequences].some((sequence) => sequence !== providerResult.stop_sequence)
    ) {
      throw protocolError('native_handoff_conflict', 'Native provider result conflicts with the delivered message')
    }
  }
  return {
    get providerResult() {
      return failure ? null : providerResult
    },
    get errorBody() {
      // V1 metadata already contains the public provider error and outranks
      // later CLI diagnostics. Under strictPassthrough, V2 providerResult.error
      // is also exposed verbatim instead of being masked as native_handoff_incomplete.
      if (
        !failure &&
        nativeHandoff &&
        (providerResult?.schema_version !== 2 || strictPassthrough) &&
        providerResult?.error
      )
        return {
          type: 'error',
          error: providerResult.error,
          ...(providerResult.request_id ? { request_id: providerResult.request_id } : {}),
        }
      if (observedError) return observedError
      if (!failure && nativeHandoff && providerResult?.error)
        return {
          type: 'error',
          error: {
            type: 'api_error',
            code: 'native_handoff_incomplete',
            message: 'Provider request failed without a public error projection',
          },
        }
      return null
    },
    observeError(body) {
      if (body?.type === 'error') observedError = body
      else if (body?.error)
        observedError = {
          type: 'error',
          error: body.error,
          ...(body.request_id ? { request_id: body.request_id } : {}),
        }
    },
    get metadata() {
      const validated = this.providerResult
      if (!nativeHandoff) return { nativeHandoff: false, providerResult: validated }
      return {
        nativeHandoff: true,
        providerResult: validated,
        usage: validated?.usage_complete
          ? mergeAuthoritativeUsage(observedUsage, validated.usage)
          : mergeUsage(observedUsage, validated?.usage),
        model: validated?.model ?? observedModel,
        stopReason: validated?.stop_reason ?? observedStop,
      }
    },
    observeResult(raw) {
      try {
        const next = parseProviderResult(raw)
        if (
          !nativeHandoff &&
          providerResult?.attempt_id != null &&
          next.attempt_id > providerResult.attempt_id &&
          next.run_id === providerResult.run_id &&
          next.turn_id === providerResult.turn_id
        ) {
          providerResult = next
          resultIndex = null
        } else {
          providerResult = mergeProviderResult(providerResult, next)
        }
        checkIdentity()
      } catch (error) {
        failure ||= error
      }
    },
    observeHeaders(headers = {}) {
      if (!Object.hasOwn(headers, RESULT_HEADER)) return
      try {
        const raw = headers[RESULT_HEADER]
        if (typeof raw !== 'string' || Buffer.byteLength(raw) > MAX_METADATA_BYTES) throw new Error('size')
        const index = JSON.parse(raw)
        if (index?.schema_version !== 2) {
          this.observeResult(raw)
          return
        }
        // A truncated convenience index never replaces the full JSON/SSE facts.
        if (index.summary_truncated === true) return
        resultIndex = index
        checkIdentity()
      } catch {
        failure ||= protocolError('native_handoff_invalid', 'Invalid provider result index')
      }
    },
    consumeBody(body) {
      if (!object(body) || !Object.hasOwn(body, '_kin_provider_result')) return body
      const { _kin_provider_result: facts, ...publicBody } = body
      this.observeResult(facts)
      return publicBody
    },
    observeMessage(message) {
      if (!object(message)) return
      if (message.id != null) messageIds.add(message.id)
      if (message.model != null) {
        models.add(message.model)
        if (identity(message.model)) observedModel = message.model
      }
      if (message.stop_reason != null) {
        stops.add(message.stop_reason)
        if (STOPS.has(message.stop_reason)) observedStop = message.stop_reason
      }
      if (message.stop_sequence != null) stopSequences.add(message.stop_sequence)
      if (message.usage != null) {
        if (validateUsage(message.usage, false)) observedUsage = mergeUsage(observedUsage, message.usage)
        else failure ||= protocolError('native_handoff_invalid', 'Invalid observed native usage')
      }
      try {
        checkIdentity()
      } catch (error) {
        failure ||= error
      }
    },
    finish(body, { stream = false, sawMessageStop = false, committed = false } = {}) {
      body = this.consumeBody(body)
      this.observeError(body)
      if (!nativeHandoff) {
        if (failure) throw failure
        return body
      }
      this.observeMessage(body?.type === 'error' ? null : body)
      if (this.errorBody) return this.errorBody
      if (failure) throw failure
      if (!providerResult) throw protocolError('native_handoff_missing', 'Native provider result metadata is missing')
      const complete =
        providerResult.schema_version === 2 ? providerResult.provider_complete : providerResult.usage_complete
      if (!complete || providerResult.response_valid === false || providerResult.delivery_error) {
        const error = {
          type: 'api_error',
          code: 'native_handoff_incomplete',
          message: 'Native provider response is incomplete',
        }
        return { type: 'error', error, ...(providerResult.request_id ? { request_id: providerResult.request_id } : {}) }
      }
      if (body?.type === 'error' || body?.error) return body
      if (
        !object(body) ||
        body.type !== 'message' ||
        !Array.isArray(body.content) ||
        !body.id ||
        (stream && !sawMessageStop)
      ) {
        throw protocolError('native_handoff_incomplete', 'Native provider response ended before its message terminal')
      }
      const keepCommittedMaxTokensTools =
        committed && stream && providerResult.stop_reason === 'max_tokens' && body.content.some(toolBlock)
      const content =
        providerResult.stop_reason === 'tool_use' || keepCommittedMaxTokensTools
          ? body.content
          : body.content.filter((block) => !toolBlock(block))
      if (providerResult.stop_reason === 'tool_use' && !content.some(toolBlock)) {
        throw protocolError('native_handoff_conflict', 'Native tool_use stop has no complete tool batch')
      }
      if (
        providerResult.schema_version === 2 &&
        providerResult.stop_reason === 'tool_use' &&
        providerResult.handoff_complete !== true
      ) {
        throw protocolError('native_handoff_incomplete', 'Native tool callback reconciliation is incomplete')
      }
      if (providerResult.stop_reason === 'tool_use') {
        // Name the first offending tool_use block and which check failed, never its content,
        // so an operator can tell a bad id/name from an unfinished or non-object input.
        const tools = content.filter(toolBlock)
        const at = tools.findIndex(
          (block) =>
            !identity(block.id) || !identity(block.name) || !object(block.input) || Object.hasOwn(block, '_inputJson'),
        )
        if (at >= 0) {
          const block = tools[at]
          const reason = !identity(block.id)
            ? 'id'
            : !identity(block.name)
              ? 'name'
              : Object.hasOwn(block, '_inputJson')
                ? 'input_unfinished'
                : 'input_not_object'
          throw protocolError(
            'native_handoff_invalid',
            `Native tool batch has invalid identity or arguments (tool_use #${at} of ${tools.length}: ${reason})`,
          )
        }
      }
      if (
        committed &&
        providerResult.stop_reason !== 'tool_use' &&
        providerResult.stop_reason !== 'max_tokens' &&
        stream &&
        body.content.some(toolBlock)
      ) {
        // The client already holds tool blocks it must not run, so the stream still ends in an
        // error. A refusal keeps its own error: a generic api_error reads as a transient failure
        // and gets the refused request retried elsewhere.
        if (providerResult.stop_reason === 'refusal') {
          return { type: 'error', error: makeRefusalGuardError({ requestId: providerResult.request_id }).body.error }
        }
        return {
          type: 'error',
          error: {
            type: 'api_error',
            code: 'native_handoff_conflict',
            message: 'Native tool stream was not completed',
          },
        }
      }
      return {
        ...body,
        content,
        model: providerResult.model,
        stop_reason: providerResult.stop_reason,
        stop_sequence: providerResult.stop_sequence,
        usage: mergeAuthoritativeUsage(observedUsage, providerResult.usage),
        ...(Object.hasOwn(providerResult, 'stop_details') ? { stop_details: providerResult.stop_details } : {}),
      }
    },
  }
}

/** Frame-level parser keeps internal metadata and ungranted tool arguments off the public stream. */
export async function consumeNativeHandoffStream(
  response,
  {
    state,
    deliveryMode,
    onEvent,
    onCommit,
    onObserve,
    onOutboundHeaders,
    restoreEvent,
    isCommitEvent,
    onProviderResult,
  } = {},
) {
  const decoder = new StringDecoder('utf8')
  const assembler = createClaudeMessageAssembler()
  const pending = []
  const publicPending = []
  const tools = new Set()
  const openBlocks = new Set()
  const toolJson = new Map()
  const publicIndices = new Map()
  let buffer = ''
  let frame = []
  let frameBytes = 0
  let bufferedBytes = 0
  let holding = deliveryMode === 'verified'
  let committed = false
  let sawMessageStop = false
  let lastError = null
  let headers = {}
  state.observeHeaders(response.headers)
  const dispatch = async (event) => {
    if (!onEvent) return
    await onEvent(`event: ${event.type}`)
    await onEvent(`data: ${JSON.stringify(event)}`)
    await onEvent('')
  }
  const commit = async () => {
    if (committed) return
    committed = true
    onCommit?.({ ...response.headers, ...headers })
    for (const event of publicPending) await dispatch(event)
    publicPending.length = 0
  }
  const emit = async (event) => {
    let output = event
    if (Number.isInteger(event.index)) {
      if (!publicIndices.has(event.index)) publicIndices.set(event.index, publicIndices.size)
      output = { ...event, index: publicIndices.get(event.index) }
    }
    if (!committed) {
      publicPending.push(output)
      if (isCommitEvent?.(output)) await commit()
    } else await dispatch(output)
  }
  const acceptFrame = async () => {
    if (!frame.length) return
    const lines = frame
    frame = []
    frameBytes = 0
    const name = lines
      .find((line) => line.startsWith('event:'))
      ?.slice(6)
      .trim()
    const data = lines
      .filter((line) => line.startsWith('data:'))
      .map((line) => line.slice(5).trimStart())
      .join('\n')
    if (!data) return
    let event
    try {
      event = JSON.parse(data)
    } catch {
      throw protocolError('native_handoff_invalid', 'Malformed native SSE frame')
    }
    if (name === 'kin_provider_result' || event?.type === 'kin_provider_result') {
      state.observeResult(event)
      if (state.providerResult) onProviderResult?.(state.providerResult)
      return
    }
    if (name === 'kin_outbound_headers' || event?.type === 'kin_outbound_headers') {
      onOutboundHeaders?.(event)
      return
    }
    if ((name === 'error' || !name) && !event?.type && isClaudeSlotOAuthError(event)) {
      event = { ...event, type: 'error' }
    }
    if (!object(event) || !identity(event.type) || (name && name !== event.type)) {
      throw protocolError('native_handoff_invalid', 'Invalid native SSE event')
    }
    if (!PUBLIC_EVENTS.has(event.type) && event.type !== 'response_headers') {
      throw protocolError('native_handoff_invalid', 'Unexpected native Messages event')
    }
    if (restoreEvent) event = await restoreEvent(event)
    onObserve?.(event)
    if (event.type === 'response_headers') {
      if (object(event.headers)) {
        state.observeHeaders(event.headers)
        headers = { ...headers, ...event.headers }
      }
      return
    }
    if (event.type === 'message_start') {
      state.observeMessage(event.message)
      if (event.message?.content?.some(toolBlock)) holding = true
    }
    if (event.type === 'message_delta') state.observeMessage({ ...event.delta, usage: event.usage })
    if (event.type === 'content_block_start') {
      if (!Number.isInteger(event.index) || event.index < 0 || openBlocks.has(event.index))
        throw protocolError('native_handoff_invalid', 'Invalid native content block')
      openBlocks.add(event.index)
      if (toolBlock(event.content_block)) {
        tools.add(event.index)
        toolJson.set(event.index, '')
        if (deliveryMode !== 'realtime') holding = true
      }
    }
    if (event.type === 'content_block_delta' && (!Number.isInteger(event.index) || !openBlocks.has(event.index))) {
      throw protocolError('native_handoff_invalid', 'Native content delta has no open block')
    }
    if (event.type === 'content_block_delta' && tools.has(event.index) && event.delta?.type === 'input_json_delta') {
      toolJson.set(event.index, toolJson.get(event.index) + (event.delta.partial_json || ''))
    }
    if (event.type === 'content_block_stop') openBlocks.delete(event.index)
    if (event.type === 'error') {
      lastError = event
      state.observeError(event)
    }
    if (event.type === 'message_stop') sawMessageStop = true
    for (const line of [`data: ${JSON.stringify(event)}`, '']) applyClaudeSSELineToMessage(line, assembler)
    const toolFrame = deliveryMode === 'realtime' && tools.has(event.index)
    const terminal = ['message_delta', 'message_stop', 'error'].includes(event.type)
    if (
      (holding && !toolFrame) ||
      terminal ||
      (event.type === 'message_start' && event.message?.content?.some(toolBlock))
    ) {
      pending.push(event)
      bufferedBytes += Buffer.byteLength(data)
      if (bufferedBytes > MAX_BUFFER_BYTES)
        throw protocolError('worker_response_too_large', 'Native stream buffer exceeds limit')
    } else {
      while (pending[0]?.type === 'message_start') await emit(pending.shift())
      await emit(event)
    }
  }
  try {
    for await (const chunk of response) {
      buffer += decoder.write(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
      if (Buffer.byteLength(buffer) > MAX_BUFFER_BYTES)
        throw protocolError('worker_response_too_large', 'Native SSE frame exceeds limit')
      let newline
      while ((newline = buffer.indexOf('\n')) >= 0) {
        const line = buffer.slice(0, newline).replace(/\r$/, '')
        buffer = buffer.slice(newline + 1)
        if (line === '') await acceptFrame()
        else {
          frame.push(line)
          frameBytes += Buffer.byteLength(line)
          if (frameBytes > MAX_BUFFER_BYTES)
            throw protocolError('worker_response_too_large', 'Native SSE frame exceeds limit')
        }
      }
    }
    buffer += decoder.end()
    if (buffer) frame.push(buffer.replace(/\r$/, ''))
    await acceptFrame()
    state.observeHeaders(response.trailers)
  } catch (error) {
    if (!committed) throw error
    await dispatch({ type: 'error', error: { type: 'api_error', code: error.code, message: error.message } })
    return {
      body: { type: 'error', error: { type: 'api_error', code: error.code, message: error.message } },
      headers,
      sawMessageStop,
      committed,
    }
  }
  let body
  try {
    body = state.finish(lastError || assembler.message, { stream: true, sawMessageStop, committed })
  } catch (error) {
    if (!committed) throw error
    await dispatch({ type: 'error', error: { type: 'api_error', code: error.code, message: error.message } })
    return {
      body: { type: 'error', error: { type: 'api_error', code: error.code, message: error.message } },
      headers,
      sawMessageStop,
      committed,
    }
  }
  let publicBody = body
  const failed = body.type === 'error' || !!body.error
  if (failed && committed && !isRecoverableThinkingOnly({ ok: false, providerResult: state.providerResult }))
    await dispatch(
      body.type === 'error'
        ? body
        : {
            type: 'error',
            error: body.error || { type: 'api_error', message: 'Native tool stream was not completed' },
          },
    )
  if (!failed) {
    try {
      if (openBlocks.size && state.providerResult.stop_reason === 'tool_use')
        throw protocolError('native_handoff_incomplete', 'Native tool batch is incomplete')
      if (state.providerResult.stop_reason === 'tool_use') {
        for (const text of toolJson.values()) {
          if (!text) continue
          try {
            if (!object(JSON.parse(text))) throw new Error('tool input')
          } catch {
            throw protocolError('native_handoff_invalid', 'Native tool arguments are not a complete JSON object')
          }
        }
      }
      if (!pending.some((event) => event.type === 'message_delta')) {
        throw protocolError('native_handoff_incomplete', 'Native stream has no terminal message_delta')
      }
      if (committed && state.providerResult.stop_reason === 'max_tokens' && openBlocks.size) {
        for (const index of [...openBlocks].sort((a, b) => a - b)) {
          await emit({ type: 'content_block_stop', index })
        }
        openBlocks.clear()
      }
      for (const event of pending) {
        if (Number.isInteger(event.index) && tools.has(event.index) && state.providerResult.stop_reason !== 'tool_use')
          continue
        if (event.type === 'message_start') {
          await emit({
            ...event,
            message: {
              ...event.message,
              content: (event.message.content || []).filter(
                (block) => state.providerResult.stop_reason === 'tool_use' || !toolBlock(block),
              ),
            },
          })
        } else if (event.type === 'message_delta') {
          await emit({
            ...event,
            delta: { ...event.delta, stop_reason: body.stop_reason, stop_sequence: body.stop_sequence },
            usage: body.usage,
          })
        } else await emit(event)
      }
      await commit()
    } catch (error) {
      if (!committed) throw error
      await dispatch({ type: 'error', error: { type: 'api_error', message: error.message } })
      publicBody = { type: 'error', error: { type: 'api_error', code: error.code, message: error.message } }
    }
  }
  return { body: publicBody, headers, sawMessageStop, committed }
}
