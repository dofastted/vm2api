/**
 * Shared SSOT slot forward/reverse boundary pipeline used by both
 * `/v1/messages` (`handle-protocol.mjs`) and `/v1/messages/count_tokens`
 * (`user-count-tokens.mjs`).
 *
 * Centralizes:
 * - Slot machine profile resolution (+ lazy persistence)
 * - Forward request rewriting: CWD mapping, Git persona/SHA mapping,
 *   8-round Feistel toolu_* mapping across messages + safeguards
 * - Reverse response rewriting: JSON messages + streaming SSE (with split
 *   40-hex Git SHA boundary buffering & idempotent truncated-stream flush)
 * - No-DB cross-slot thinking signature stripping fallback
 */
import {
  ensureVmSlotMachineProfile,
  isSlotPersonaRewriteEnabled,
  shouldEnable3OsMachineProfile,
} from '../identity/slot-machine-profile.mjs'
import { createCwdMapper } from '../identity/cwd-mapping.mjs'
import { createGitPersonaRewriter } from '../identity/git-persona.mjs'
import {
  rewriteRequestToolIds,
  rewriteResponseToolIds,
  rewriteSafeguardToolIds,
  unmapToolUseIdFromAccount,
} from '../identity/tool-id-mapping.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { patchVmRecord } from '../vm/vm-registry.mjs'
import { mapThinkingBlocks } from './anthropic-policy.mjs'

function cloneAttemptJson(value) {
  if (!value || typeof value !== 'object') return value
  try {
    return structuredClone(value)
  } catch {
    return JSON.parse(JSON.stringify(value))
  }
}

export function unmapSafeguardResultToolIds(results, toolIdSeed) {
  if (!Array.isArray(results) || !toolIdSeed) return results
  return results.map((guard) => {
    const uses = guard?.status?.tool_uses
    if (!uses || typeof uses !== 'object' || Array.isArray(uses)) return guard
    const mappedUses = {}
    for (const [rawId, entry] of Object.entries(uses)) {
      mappedUses[unmapToolUseIdFromAccount(toolIdSeed, rawId)] = entry
    }
    return {
      ...guard,
      status: {
        ...guard.status,
        tool_uses: mappedUses,
      },
    }
  })
}

/**
 * Resolve (and optionally persist) the active slot machine profile for a Claude VM.
 * Returns null for Codex VMs or legacy VMs without profile/account hints.
 */
export function resolveSlotMachineProfileForVm(
  vm,
  { persistProjectRoot = null, workerStatus = null, capabilities = null, mutateVm = true } = {},
) {
  if (!vm || typeof vm !== 'object' || isCodexVm(vm)) return null
  if (vm.machine_profile?.session_id_seed && vm.machine_profile?.tool_id_seed) {
    return vm.machine_profile
  }
  const hasHints = Boolean(
    shouldEnable3OsMachineProfile(vm) &&
      (vm.machine_profile || vm.claude?.account_uuid || vm.claude?.email || vm.account_uuid || vm.email),
  )
  if (!hasHints) return null

  const targetVm = mutateVm ? vm : { ...vm }
  const ensured = ensureVmSlotMachineProfile(targetVm, {
    accountUuid: targetVm.claude?.account_uuid || targetVm.account_uuid || '',
    email: targetVm.claude?.email || targetVm.email || '',
    orgUuid: targetVm.claude?.org_uuid || targetVm.org_uuid || '',
    timezoneHint: targetVm.timezone || targetVm.fingerprint?.timezone || undefined,
    ...(workerStatus ? { workerStatus } : {}),
    ...(capabilities ? { capabilities } : {}),
  })
  if (mutateVm && ensured.changed && persistProjectRoot && targetVm.id) {
    try {
      patchVmRecord(persistProjectRoot, targetVm.id, {
        machine_profile: targetVm.machine_profile,
        fingerprint: targetVm.fingerprint,
      })
    } catch {}
  }
  return ensured.profile || null
}

/**
 * Apply the forward slot boundary rewrite (CWD + Git SHA + Feistel toolu_* + safeguards).
 */
export function applySlotForwardPipeline(
  rawBody,
  { profile, callerCwd = null, routing = null, vm = null, personaRewrite } = {},
) {
  if (!profile || !rawBody || typeof rawBody !== 'object') {
    return { body: rawBody, slotRewrite: null, mappedCallerCwd: callerCwd }
  }
  const attemptBody = cloneAttemptJson(rawBody)
  const enablePersonaRewrite =
    typeof personaRewrite === 'boolean' ? personaRewrite : isSlotPersonaRewriteEnabled({ routing, vm, profile })
  const cwdMapper = createCwdMapper(profile, {
    ...(callerCwd ? { callerCwd } : {}),
    personaRewrite: enablePersonaRewrite,
  })
  const gitRewriter = createGitPersonaRewriter(profile, { personaRewrite: enablePersonaRewrite })
  cwdMapper.rewriteRequestBody(attemptBody, { callerCwd })
  gitRewriter.rewriteRequestBody(attemptBody)
  rewriteRequestToolIds(attemptBody, profile.tool_id_seed)
  rewriteSafeguardToolIds(attemptBody, profile.tool_id_seed, 'encrypt', { mutate: true })
  const snap = cwdMapper.getMappingSnapshot()
  const mappedCallerCwd = snap?.callerCwd && snap?.virtualCwd ? snap.virtualCwd : callerCwd
  return {
    body: attemptBody,
    slotRewrite: { profile, cwdMapper, gitRewriter },
    mappedCallerCwd,
  }
}

export function rewriteOutboundSlotMessage(messageObj, slotRewrite) {
  if (!messageObj || typeof messageObj !== 'object' || !slotRewrite?.profile || messageObj.type === 'error') {
    return messageObj
  }
  const out = cloneAttemptJson(messageObj)
  const { profile, cwdMapper, gitRewriter } = slotRewrite
  rewriteResponseToolIds(out, profile.tool_id_seed)
  if (Array.isArray(out.safeguard_results)) {
    out.safeguard_results = unmapSafeguardResultToolIds(out.safeguard_results, profile.tool_id_seed)
  }
  cwdMapper?.rewriteResponseObject(out)
  gitRewriter?.rewriteResponseObject(out)
  return out
}

function createHexBoundaryBuffer(rewriteFn) {
  let pending = ''
  return {
    push(chunk) {
      if (typeof chunk !== 'string' || !chunk) return ''
      pending += chunk
      const match = /(?<![0-9a-fA-F-])([0-9a-fA-F]{1,40})$/.exec(pending)
      if (!match) {
        const ready = pending
        pending = ''
        return rewriteFn ? rewriteFn(ready) : ready
      }
      const cut = pending.length - match[1].length
      if (cut <= 0) return ''
      const ready = pending.slice(0, cut)
      pending = pending.slice(cut)
      return rewriteFn ? rewriteFn(ready) : ready
    },
    flush() {
      if (!pending) return ''
      const rest = pending
      pending = ''
      return rewriteFn ? rewriteFn(rest) : rest
    },
  }
}

export function createOutboundSlotSseRewriter(slotRewrite) {
  if (!slotRewrite?.profile) return null
  const { profile, cwdMapper, gitRewriter } = slotRewrite
  const blockTypes = new Map()
  const streamRewriters = new Map()
  const hexTextBuffers = new Map()
  const hexJsonBuffers = new Map()
  let pendingEventLine = null
  let suppressNextBlank = false
  let sawEventLine = false
  let terminalSeen = false
  let lastDataPrefix = 'data:'

  const getHexTextBuf = (idx) => {
    if (!gitRewriter) return null
    let buf = hexTextBuffers.get(idx)
    if (!buf) {
      buf = createHexBoundaryBuffer((s) => gitRewriter.rewriteResponseText(s))
      hexTextBuffers.set(idx, buf)
    }
    return buf
  }

  const getHexJsonBuf = (idx) => {
    if (!gitRewriter) return null
    let buf = hexJsonBuffers.get(idx)
    if (!buf) {
      buf = createHexBoundaryBuffer((s) => gitRewriter.rewriteResponseText(s))
      hexJsonBuffers.set(idx, buf)
    }
    return buf
  }

  const flushBlockTail = (idx, emitEventHeader) => {
    const bType = blockTypes.get(idx)
    const rw = streamRewriters.get(idx)
    const hexText = hexTextBuffers.get(idx)
    const hexJson = hexJsonBuffers.get(idx)
    const extraLines = []
    if (bType === 'text') {
      const cwdFlushed = rw ? rw.flushTextDelta() : ''
      const tail = hexText ? hexText.push(cwdFlushed) + hexText.flush() : cwdFlushed
      if (tail) {
        const flushEvent = { type: 'content_block_delta', index: idx, delta: { type: 'text_delta', text: tail } }
        if (emitEventHeader) extraLines.push('event: content_block_delta')
        extraLines.push(`${lastDataPrefix} ${JSON.stringify(flushEvent)}`)
        if (emitEventHeader) extraLines.push('')
      }
    } else if (bType === 'tool_use' || bType === 'server_tool_use' || bType === 'mcp_tool_use') {
      const cwdFlushed = rw ? rw.flushInputJsonDelta() : ''
      const tail = hexJson ? hexJson.push(cwdFlushed) + hexJson.flush() : cwdFlushed
      if (tail) {
        const flushEvent = {
          type: 'content_block_delta',
          index: idx,
          delta: { type: 'input_json_delta', partial_json: tail },
        }
        if (emitEventHeader) extraLines.push('event: content_block_delta')
        extraLines.push(`${lastDataPrefix} ${JSON.stringify(flushEvent)}`)
        if (emitEventHeader) extraLines.push('')
      }
    }
    streamRewriters.delete(idx)
    hexTextBuffers.delete(idx)
    hexJsonBuffers.delete(idx)
    blockTypes.delete(idx)
    return extraLines
  }

  const flushOpenBlocks = (emitEventHeader) => {
    const out = []
    const openIndices = Array.from(
      new Set([...blockTypes.keys(), ...streamRewriters.keys(), ...hexTextBuffers.keys(), ...hexJsonBuffers.keys()]),
    ).sort((a, b) => a - b)
    for (const idx of openIndices) {
      out.push(...flushBlockTail(idx, emitEventHeader))
    }
    return out
  }

  return {
    transformLine(line) {
      const raw = String(line ?? '')
      const trimmed = raw.trim()
      if (suppressNextBlank && trimmed === '') {
        suppressNextBlank = false
        return []
      }
      suppressNextBlank = false

      if (trimmed.startsWith('event:')) {
        sawEventLine = true
        if (pendingEventLine !== null) {
          const prev = pendingEventLine
          pendingEventLine = raw
          return [prev]
        }
        pendingEventLine = raw
        return []
      }

      if (!trimmed.startsWith('data:')) {
        if (pendingEventLine !== null) {
          const prev = pendingEventLine
          pendingEventLine = null
          return [prev, raw]
        }
        return [raw]
      }

      const evLine = pendingEventLine
      pendingEventLine = null
      const dataIdx = raw.indexOf('data:')
      const dataPrefix = raw.slice(0, dataIdx + 5)
      lastDataPrefix = dataPrefix
      const jsonStr = raw.slice(dataIdx + 5).trim()
      let payload
      try {
        payload = JSON.parse(jsonStr)
      } catch {
        return evLine ? [evLine, raw] : [raw]
      }
      if (!payload || typeof payload !== 'object') {
        return evLine ? [evLine, raw] : [raw]
      }

      if (payload.type === 'message_start' && payload.message && typeof payload.message === 'object') {
        rewriteResponseToolIds(payload.message, profile.tool_id_seed)
        cwdMapper?.rewriteResponseObject(payload.message)
        gitRewriter?.rewriteResponseObject(payload.message)
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'content_block_start') {
        const idx = payload.index
        const block = payload.content_block
        if (Number.isInteger(idx) && block && typeof block === 'object') {
          blockTypes.set(idx, block.type)
          if (cwdMapper) streamRewriters.set(idx, cwdMapper.createSseStreamRewriter())
          if (block.type !== 'thinking' && block.type !== 'redacted_thinking') {
            if (typeof block.id === 'string') {
              block.id = unmapToolUseIdFromAccount(profile.tool_id_seed, block.id)
            }
            if (typeof block.parent_tool_use_id === 'string') {
              block.parent_tool_use_id = unmapToolUseIdFromAccount(profile.tool_id_seed, block.parent_tool_use_id)
            }
            if (block.type === 'text' && typeof block.text === 'string' && block.text) {
              const rw = streamRewriters.get(idx)
              let nextText = rw ? rw.pushTextDelta(block.text) : block.text
              const hexBuf = getHexTextBuf(idx)
              if (hexBuf) nextText = hexBuf.push(nextText)
              block.text = nextText
            } else if (block.input && typeof block.input === 'object' && Object.keys(block.input).length > 0) {
              cwdMapper?.rewriteResponseObject(block)
              gitRewriter?.rewriteResponseObject(block)
            }
          }
        }
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'content_block_delta') {
        const idx = payload.index
        const delta = payload.delta
        if (delta && typeof delta === 'object') {
          if (delta.type === 'text_delta' && typeof delta.text === 'string') {
            const orig = delta.text
            const rw = streamRewriters.get(idx)
            const hexBuf = getHexTextBuf(idx)
            if (orig !== '') {
              let nextText = rw ? rw.pushTextDelta(orig) : orig
              if (hexBuf) nextText = hexBuf.push(nextText)
              if (nextText === '') {
                suppressNextBlank = Boolean(evLine)
                return []
              }
              delta.text = nextText
            }
          } else if (delta.type === 'input_json_delta' && typeof delta.partial_json === 'string') {
            const orig = delta.partial_json
            const rw = streamRewriters.get(idx)
            const hexBuf = getHexJsonBuf(idx)
            if (orig === '') {
              // Preserve empty `partial_json: ""` before `content_block_stop` (LESSONS.md);
              // if any buffered path/SHA tail remained, flush it here cleanly.
              const cwdFlushed = rw ? rw.flushInputJsonDelta() : ''
              const flushed = hexBuf ? hexBuf.push(cwdFlushed) + hexBuf.flush() : cwdFlushed
              delta.partial_json = flushed
            } else {
              let nextJson = rw ? rw.pushInputJsonDelta(orig) : orig
              if (hexBuf) nextJson = hexBuf.push(nextJson)
              if (nextJson === '') {
                suppressNextBlank = Boolean(evLine)
                return []
              }
              delta.partial_json = nextJson
            }
          }
        }
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'content_block_stop') {
        const idx = payload.index
        const extraLines = flushBlockTail(idx, Boolean(evLine))
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return [...extraLines, ...(evLine ? [evLine] : []), rewritten]
      }

      if (payload.type === 'message_delta' && Array.isArray(payload.delta?.safeguard_results)) {
        payload.delta.safeguard_results = unmapSafeguardResultToolIds(
          payload.delta.safeguard_results,
          profile.tool_id_seed,
        )
        const rewritten = `${dataPrefix} ${JSON.stringify(payload)}`
        return evLine ? [evLine, rewritten] : [rewritten]
      }

      if (payload.type === 'error' || payload.type === 'message_stop') {
        const extraLines = flushOpenBlocks(Boolean(evLine) || sawEventLine)
        terminalSeen = true
        return [...extraLines, ...(evLine ? [evLine] : []), raw]
      }

      return evLine ? [evLine, raw] : [raw]
    },
    flush() {
      if (terminalSeen) {
        pendingEventLine = null
        return []
      }
      const out = []
      if (pendingEventLine !== null) {
        out.push(pendingEventLine)
        pendingEventLine = null
      }
      out.push(...flushOpenBlocks(sawEventLine))
      return out
    },
  }
}

export function stripCrossSlotSignaturesFallback(body, { purifyPrefill = false } = {}) {
  if (!Array.isArray(body?.messages)) return { body, dropped: 0, thinkingOff: false }
  const messages = body.messages
  let loopStart = 0
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const content = Array.isArray(messages[i]?.content) ? messages[i].content : null
    const pureToolResult = Boolean(content?.length && content.every((b) => b?.type === 'tool_result'))
    if (messages[i]?.role === 'user' && !pureToolResult) {
      loopStart = i + 1
      break
    }
  }
  const lastIdx = messages.length - 1
  let openLoopLost = false
  let dropped = 0
  const mapped = mapThinkingBlocks(body, (block, message) => {
    const msgIdx = messages.indexOf(message)
    if (!purifyPrefill && msgIdx === lastIdx && message?.role === 'assistant') return block
    if (msgIdx >= loopStart) openLoopLost = true
    dropped += 1
    return null
  })
  if (!dropped) return { body, dropped: 0, thinkingOff: false }
  let next = mapped.body
  let thinkingOff = false
  if (openLoopLost) {
    next = { ...next }
    if (next.thinking) {
      delete next.thinking
      thinkingOff = true
    }
    if (Array.isArray(next.context_management?.edits)) {
      const edits = next.context_management.edits.filter((edit) => edit?.type !== 'clear_thinking_20251015')
      next.context_management = { ...next.context_management }
      if (edits.length) next.context_management.edits = edits
      else delete next.context_management.edits
    }
  }
  return { body: next, dropped, thinkingOff }
}
