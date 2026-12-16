import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  assertCliHopAllowed,
  CO_LOCATED_SHM_PROFILE,
  CRAG_SHM_PROFILES,
  DEFAULT_CRAG_SHM_PROFILE,
  isNativeMultisessionCaps,
  isNativeMultisessionSlot,
  KERNEL_NATIVE_SLOT_COUNT,
  NATIVE_MULTISESSION_PROFILE,
  normalizeCragShmProfile,
  normalizeInferenceConfig,
  normalizeKernelDataplane,
  normalizeSessionSlots,
  parseCragShmProfilePatch,
  parseSlotEnginePolicyPatch,
  parseSlotPolicyTargets,
  parseSlotPromptMaskOverridePatch,
  personaModeFromPreset,
  SLOT_PROMPT_MASK_OVERRIDES,
  normalizeSlotPromptMaskOverride,
  resolveCliSystemLayout,
  resolveInferenceEngine,
  resolveCragKernelVersion,
  resolveKernelDataplane,
  resolveOfficialCcInference,
  resolveSessionSlots,
  resolveSlotPersonaPreset,
  resolveSlotShmProfile,
  slotPersonaModeOverride,
  validateInferenceRoutingPatch,
} from '../../src/lib/vm/slot-engine.mjs'

import { getVm, listVms, persistSlotEnginePolicy, summarizeVm } from '../../src/lib/vm/vm-registry.mjs'

test('session slots default to native capacity and clamp persisted values', () => {
  assert.equal(KERNEL_NATIVE_SLOT_COUNT, 20)
  assert.equal(normalizeSessionSlots(undefined), 20)
  assert.equal(normalizeSessionSlots(0), 1)
  assert.equal(normalizeSessionSlots(99), 20)
  assert.equal(resolveSessionSlots({ policy: { sessionSlots: 4 } }, { inference: { session_slots: 8 } }), 4)
  assert.equal(resolveSessionSlots({}, { inference: { session_slots: 8 } }), 8)
  assert.equal(normalizeInferenceConfig({}).session_slots, 20)
  assert.equal(normalizeInferenceConfig({}).prewarm_enabled, false)
  assert.equal(normalizeInferenceConfig({ prewarm_enabled: true }).prewarm_enabled, true)
  // health_timeout_ms is consumed by rustHealthTimeoutMs; normalization must
  // keep it or the panel can never configure it (silent dead key).
  assert.equal(normalizeInferenceConfig({}).health_timeout_ms, 800)
  assert.equal(normalizeInferenceConfig({ health_timeout_ms: 5000 }).health_timeout_ms, 5000)
  assert.equal(normalizeInferenceConfig({ health_timeout_ms: -1 }).health_timeout_ms, 800)
  // kernel_down_reprobe_ms (rustDownReprobeMs) must survive a panel save; 0 means "off".
  assert.equal(normalizeInferenceConfig({}).kernel_down_reprobe_ms, 2500)
  assert.equal(normalizeInferenceConfig({ kernel_down_reprobe_ms: 0 }).kernel_down_reprobe_ms, 0)
  assert.equal(normalizeInferenceConfig({ kernel_down_reprobe_ms: 4000 }).kernel_down_reprobe_ms, 4000)
  assert.equal(normalizeInferenceConfig({ kernel_down_reprobe_ms: 99999 }).kernel_down_reprobe_ms, 10000)
  assert.equal(normalizeInferenceConfig({ kernel_down_reprobe_ms: -5 }).kernel_down_reprobe_ms, 2500)
  // Saving an unrelated inference field keeps a configured re-probe window.
  assert.equal(
    normalizeInferenceConfig({ ...normalizeInferenceConfig({ kernel_down_reprobe_ms: 0 }), health_ttl_ms: 1500 })
      .kernel_down_reprobe_ms,
    0,
  )
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { prewarm_enabled: false } }), [])
  assert.ok(validateInferenceRoutingPatch({ inference: { prewarm_enabled: 'false' } }).length)
})

test('routing patch rejects session slots outside the native range', () => {
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { session_slots: 0 } }), [
    'inference.session_slots 必须是 1–20 的整数',
  ])
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { session_slots: 21 } }), [
    'inference.session_slots 必须是 1–20 的整数',
  ])
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { session_slots: 8 } }), [])
})

function makeRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-engine-'))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  return root
}

function writeVm(root, id, extra = {}) {
  const file = path.join(root, 'vms', `${id}.json`)
  fs.writeFileSync(
    file,
    JSON.stringify({
      id,
      name: id,
      policy: { maxConcurrency: 2 },
      ...extra,
    }),
  )
  return file
}

test('vm engine overrides routing, empty inherits rust', () => {
  assert.equal(resolveInferenceEngine({}, {}), 'rust')
  assert.equal(resolveInferenceEngine({}, { inference: { engine: 'rust' } }), 'rust')
  assert.equal(resolveInferenceEngine({ inference_engine: 'go' }, { inference: { engine: 'rust' } }), 'rust')
  assert.equal(resolveInferenceEngine({ inference_engine: 'rust' }, { inference: { engine: 'go' } }), 'rust')
})

test('kernel dataplane defaults wrap and accepts cc and crag', () => {
  assert.equal(resolveKernelDataplane({}, {}), 'wrap')
  assert.equal(resolveKernelDataplane({}, { inference: { dataplane: 'crag' } }), 'crag')
  assert.equal(resolveKernelDataplane({}, { inference: { dataplane: 'cc-node' } }), 'cc')
  assert.equal(resolveKernelDataplane({ dataplane: 'wrap' }, { inference: { dataplane: 'crag' } }), 'wrap')
  assert.equal(normalizeKernelDataplane('cli-node'), 'wrap')
  assert.equal(normalizeKernelDataplane('cc'), 'cc')
  assert.equal(normalizeKernelDataplane('official-cli'), 'crag')
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { dataplane: 'nope' } }), [
    'inference.dataplane 必须是 wrap、cc 或 crag',
  ])
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { dataplane: 'cc' } }), [])
  const patch = parseSlotEnginePolicyPatch({ dataplane: 'cc' })
  assert.equal(patch.ok, true)
  assert.equal(patch.patch.dataplane, 'cc')
  const cragPatch = parseSlotEnginePolicyPatch({ dataplane: 'crag' })
  assert.equal(cragPatch.ok, true)
  assert.equal(cragPatch.patch.dataplane, 'crag')
})

test('crag kernel version is native v2, including a stored legacy pin', () => {
  assert.equal(resolveCragKernelVersion({}, {}), 'v2')
  assert.equal(resolveCragKernelVersion({}, { inference: { crag_kernel_version: 'crag-v2' } }), 'v2')
  assert.equal(
    resolveCragKernelVersion({ crag_kernel_version: 'legacy' }, { inference: { crag_kernel_version: 'v2' } }),
    'v2',
  )
  assert.equal(resolveCragKernelVersion({ crag_kernel_version: 'elf' }, {}), 'v2')
  assert.equal(resolveCragKernelVersion({ crag_kernel_version: 'crag-v2' }, {}), 'v2')
  assert.equal(normalizeInferenceConfig({}).crag_kernel_version, 'v2')
  assert.equal(parseSlotEnginePolicyPatch({ crag_kernel_version: 'nope' }).ok, false)
  const legacy = parseSlotEnginePolicyPatch({ crag_kernel_version: 'legacy' })
  assert.equal(legacy.ok, true)
  assert.equal(legacy.patch.crag_kernel_version, 'v2')
  const patch = parseSlotEnginePolicyPatch({ dataplane: 'crag', crag_kernel_version: 'v2' })
  assert.equal(patch.ok, true)
  assert.equal(patch.patch.dataplane, 'crag')
  assert.equal(patch.patch.crag_kernel_version, 'v2')
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { crag_kernel_version: '' } }), [
    'inference.crag_kernel_version 必须是 v2',
  ])
})

test('resolveCliSystemLayout follows unified persona_preset, not legacy identity alias', () => {
  assert.equal(resolveCliSystemLayout({}, {}), 'official_full')
  assert.equal(resolveCliSystemLayout({}, { compatibility: { persona_preset: 'official_full' } }), 'official_full')
  assert.equal(resolveCliSystemLayout({}, { compatibility: { persona_preset: 'official' } }), 'official')
  assert.equal(resolveCliSystemLayout({}, { compatibility: { persona_inject: 'rewrite' } }), 'custom')
  assert.equal(resolveCliSystemLayout({}, { compatibility: { persona_preset: 'zero' } }), 'zero')
  assert.equal(
    resolveCliSystemLayout({ persona_preset: 'zero' }, { compatibility: { persona_inject: 'rewrite' } }),
    'zero',
  )
})

test('official_cc inference: rust is always cli-hop; stored go is rust', () => {
  assert.equal(resolveOfficialCcInference({}, {}), 'cli-hop')
  assert.equal(resolveOfficialCcInference({}, { official_cc: {} }), 'cli-hop')
  assert.equal(resolveOfficialCcInference({}, { official_cc: { inference: 'cli-hop' } }), 'cli-hop')
  assert.equal(
    resolveOfficialCcInference(
      { inference_engine: 'go', official_cc_inference: 'http' },
      { official_cc: { inference: 'cli-hop' } },
    ),
    'cli-hop',
  )

  assert.equal(resolveOfficialCcInference({ inference_engine: 'go' }, {}), 'cli-hop')
  assert.equal(resolveOfficialCcInference({ inference_engine: 'rust' }, {}), 'cli-hop')
  assert.equal(resolveOfficialCcInference({ inference_engine: 'rust', official_cc_inference: 'http' }, {}), 'cli-hop')
  assert.equal(assertCliHopAllowed({}, { official_cc: { inference: 'cli-hop' } }).ok, true)
  assert.equal(assertCliHopAllowed({ inference_engine: 'rust' }, {}).ok, true)
  assert.equal(assertCliHopAllowed({ inference_engine: 'go' }, { official_cc: { inference: 'cli-hop' } }).ok, true)
})

test('setup-token rust slots still cli-hop; only token minting skips CLI', () => {
  const rust = { inference_engine: 'rust', claude: { mode: 'setup-token' } }
  assert.equal(resolveInferenceEngine(rust, {}), 'rust')
  assert.equal(resolveOfficialCcInference(rust, {}), 'cli-hop')
})

test('slot persona inherit vs override', () => {
  const routing = { compatibility: { persona_preset: 'official_full' } }
  assert.equal(resolveSlotPersonaPreset({}, routing), 'official_full')
  assert.equal(resolveSlotPersonaPreset({ persona_preset: 'zero' }, routing), 'zero')
  assert.equal(resolveSlotPersonaPreset({ persona_preset: 'official' }, routing), 'official')
  assert.equal(resolveSlotPersonaPreset({ persona_preset: 'official_full' }, routing), 'official_full')
  assert.equal(slotPersonaModeOverride({}), null)
  assert.equal(slotPersonaModeOverride({ persona_preset: 'official' }), 'official_prompt')
  assert.equal(slotPersonaModeOverride({ persona_preset: 'zero' }), 'zero')
  assert.equal(slotPersonaModeOverride({ persona_preset: 'official_full' }), 'official_full')
  assert.equal(personaModeFromPreset('official'), 'official_prompt')
  assert.equal(personaModeFromPreset('official_full'), 'official_full')
})

test('persistSlotEnginePolicy writes inherit as deleted fields', () => {
  const root = makeRoot()
  const file = writeVm(root, 'vm-01')
  persistSlotEnginePolicy(root, 'vm-01', { inference_engine: 'rust', persona_preset: 'zero' })
  let saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.inference_engine, 'rust')
  assert.equal(saved.persona_preset, 'zero')
  assert.equal(summarizeVm(saved).inference_engine, 'rust')
  assert.equal(summarizeVm(saved).persona_preset, 'zero')
  persistSlotEnginePolicy(root, 'vm-01', { inference_engine: '', persona_preset: '' })
  saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.inference_engine, undefined)
  assert.equal(saved.persona_preset, undefined)
  assert.equal(summarizeVm(saved).inference_engine, null)
  assert.equal(summarizeVm(saved).persona_preset, null)
  fs.rmSync(root, { recursive: true, force: true })
})

test('persisted CRAG pin survives summary projection and overrides conflicting global defaults', (t) => {
  const root = makeRoot()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  writeVm(root, 'vm-01', { dataplane: 'wrap', crag_kernel_version: 'legacy' })
  getVm(root, 'vm-01')
  persistSlotEnginePolicy(root, 'vm-01', { dataplane: 'crag', crag_kernel_version: 'v2' })
  const summary = listVms(root)[0]
  assert.equal(summary.dataplane, 'crag')
  assert.equal(summary.crag_kernel_version, 'v2')
  assert.equal(resolveKernelDataplane(summary, { inference: { dataplane: 'wrap' } }), 'crag')
  assert.equal(resolveCragKernelVersion(summary, { inference: { crag_kernel_version: 'legacy' } }), 'v2')
  persistSlotEnginePolicy(root, 'vm-01', { dataplane: 'wrap', crag_kernel_version: '' })
  const wrapped = listVms(root)[0]
  assert.equal(wrapped.dataplane, 'wrap')
  assert.equal(wrapped.crag_kernel_version, null)
  assert.equal(resolveKernelDataplane(wrapped, { inference: { dataplane: 'crag' } }), 'wrap')
})

test('patch parsers reject unknown values', () => {
  assert.equal(parseSlotEnginePolicyPatch({}).ok, false)
  assert.equal(parseSlotEnginePolicyPatch({ inference_engine: 'kvm' }).ok, false)
  assert.equal(parseSlotEnginePolicyPatch({ persona_preset: 'custom' }).ok, false)
  const ok = parseSlotEnginePolicyPatch({ inference_engine: 'inherit', persona_preset: 'official_prompt' })
  assert.equal(ok.ok, true)
  assert.equal(ok.patch.inference_engine, '')
  assert.equal(ok.patch.persona_preset, 'official')
  const full = parseSlotEnginePolicyPatch({ persona_preset: 'official_full' })
  assert.equal(full.ok, true)
  assert.equal(full.patch.persona_preset, 'official_full')
  const targets = parseSlotPolicyTargets({ ids: ['vm-01', 'vm-01', ''] })
  assert.deepEqual(targets.ids, ['vm-01'])
  assert.equal(parseSlotPolicyTargets({ all: true }).all, true)
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { engine: 'rust' } }), [])
  assert.ok(validateInferenceRoutingPatch({ inference: { engine: '' } }).length)
  assert.equal(normalizeInferenceConfig({ engine: 'rust', fallback_to_go: false }).fallback_to_go, false)
  assert.equal(normalizeInferenceConfig({ engine: 'rust', strict: true }).strict, true)
  const omitted = normalizeInferenceConfig({ engine: 'go' })
  assert.equal(omitted.engine, 'rust')
  assert.equal(omitted.fallback_to_go, false)
  assert.equal(omitted.eager_start, true)
  assert.equal(omitted.health_ttl_ms, 2000)
  assert.equal(omitted.tcp_nodelay, true)

  assert.equal(
    normalizeInferenceConfig({ eager_start: false, health_ttl_ms: 0, tcp_nodelay: false }).eager_start,
    false,
  )
  assert.equal(normalizeInferenceConfig({ health_ttl_ms: 0 }).health_ttl_ms, 0)
  assert.ok(validateInferenceRoutingPatch({ inference: { strict: 'true' } }).length)
  assert.ok(validateInferenceRoutingPatch({ inference: { fallback_to_go: 1 } }).length)
  assert.ok(validateInferenceRoutingPatch({ inference: { eager_start: 1 } }).length)
  assert.ok(validateInferenceRoutingPatch({ inference: { health_ttl_ms: -1 } }).length)
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { eager_start: false, health_ttl_ms: 0 } }), [])
})

test('CRAG shm_profile defaults to native_multisession and supports explicit co_located_256m opt-out', (t) => {
  assert.deepEqual(CRAG_SHM_PROFILES, ['co_located_256m', 'native_multisession'])
  assert.equal(CO_LOCATED_SHM_PROFILE, 'co_located_256m')
  assert.equal(DEFAULT_CRAG_SHM_PROFILE, 'native_multisession')
  assert.equal(NATIVE_MULTISESSION_PROFILE, 'native_multisession')
  assert.equal(normalizeCragShmProfile(undefined), 'native_multisession')
  assert.equal(normalizeCragShmProfile('co_located_256m'), 'co_located_256m')
  assert.equal(normalizeCragShmProfile('native_multisession'), 'native_multisession')
  assert.equal(normalizeCragShmProfile('native-multisession'), 'native_multisession')
  assert.equal(normalizeCragShmProfile('unknown'), null)

  assert.deepEqual(parseCragShmProfilePatch('inherit'), { ok: true, value: '' })
  assert.deepEqual(parseCragShmProfilePatch('default'), { ok: true, value: '' })
  assert.deepEqual(parseCragShmProfilePatch('native_multisession'), { ok: true, value: 'native_multisession' })
  assert.deepEqual(parseCragShmProfilePatch('co_located_256m'), { ok: true, value: 'co_located_256m' })
  assert.equal(parseCragShmProfilePatch('invalid_profile').ok, false)

  assert.equal(isNativeMultisessionCaps(['native_multisession_v51']), true)
  assert.equal(isNativeMultisessionCaps(['headless_claude_bridge_v1']), false)

  const cragRouting = { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } }
  // CRAG v2 slots default to native_multisession unless explicitly opted out.
  assert.equal(resolveSlotShmProfile({ id: 'vm-01' }, cragRouting), 'native_multisession')
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01' }, cragRouting), true)
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', dataplane: 'crag' }, {}), true)
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', shm_profile: 'native_multisession' }, cragRouting), true)
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', native_multisession: true }, cragRouting), true)

  // Explicit opt-outs cleanly fall back to co_located_256m.
  assert.equal(resolveSlotShmProfile({ id: 'vm-01', shm_profile: 'co_located_256m' }, cragRouting), 'co_located_256m')
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', shm_profile: 'co_located_256m' }, cragRouting), false)
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', native_multisession: false }, cragRouting), false)
  assert.equal(
    isNativeMultisessionSlot({ id: 'vm-01', policy: { shm_profile: 'co_located_256m' } }, cragRouting),
    false,
  )
  assert.equal(
    isNativeMultisessionSlot({ id: 'vm-01', runtime: { shm_profile: 'co_located_256m' } }, cragRouting),
    false,
  )
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01', runtime: { native_multisession: false } }, cragRouting), false)
  assert.equal(
    isNativeMultisessionSlot(
      { id: 'vm-01' },
      { inference: { dataplane: 'crag', crag_kernel_version: 'v2', shm_profile: 'co_located_256m' } },
    ),
    false,
  )

  // Non-CRAG or Codex slots never activate native_multisession.
  assert.equal(isNativeMultisessionSlot({ id: 'vm-01' }, {}), false)
  assert.equal(
    isNativeMultisessionSlot({ id: 'vm-01', dataplane: 'wrap', shm_profile: 'native_multisession' }, cragRouting),
    false,
  )
  assert.equal(
    isNativeMultisessionSlot(
      { id: 'vm-cx', platform: 'openai', family: 'codex', shm_profile: 'native_multisession' },
      cragRouting,
    ),
    false,
  )

  // Patch parser + routing validation + persistence round-trip.
  const okPatch = parseSlotEnginePolicyPatch({ shm_profile: 'co_located_256m' })
  assert.equal(okPatch.ok, true)
  assert.equal(okPatch.patch.shm_profile, 'co_located_256m')
  const clearPatch = parseSlotEnginePolicyPatch({ shm_profile: 'inherit' })
  assert.equal(clearPatch.ok, true)
  assert.equal(clearPatch.patch.shm_profile, '')
  assert.equal(parseSlotEnginePolicyPatch({ shm_profile: 'bogus' }).ok, false)

  assert.deepEqual(validateInferenceRoutingPatch({ inference: { shm_profile: 'native_multisession' } }), [])
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { shm_profile: 'co_located_256m' } }), [])
  assert.ok(validateInferenceRoutingPatch({ inference: { shm_profile: 'bogus' } }).length > 0)
  assert.equal(normalizeInferenceConfig({}).shm_profile, 'native_multisession')
  assert.equal(normalizeInferenceConfig({ shm_profile: 'co_located_256m' }).shm_profile, 'co_located_256m')
  assert.equal(normalizeInferenceConfig({ shm_profile: 'native_multisession' }).shm_profile, 'native_multisession')

  const root = makeRoot()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  writeVm(root, 'vm-ms', { dataplane: 'crag', native_multisession: false })
  assert.equal(summarizeVm(getVm(root, 'vm-ms')).native_multisession, false)
  persistSlotEnginePolicy(root, 'vm-ms', { shm_profile: 'co_located_256m' })
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-ms.json'), 'utf8'))
  assert.equal(saved.shm_profile, 'co_located_256m')
  assert.equal(summarizeVm(saved).shm_profile, 'co_located_256m')
  persistSlotEnginePolicy(root, 'vm-ms', { shm_profile: '' })
  const cleared = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-ms.json'), 'utf8'))
  assert.equal(cleared.shm_profile, undefined)
  assert.equal(summarizeVm(cleared).shm_profile, undefined)
})

test('mode_b_builder_profile and mode_b_max_builders normalize and validate strictly', () => {
  assert.equal(normalizeInferenceConfig({}).mode_b_builder_profile, 'auto')
  assert.equal(normalizeInferenceConfig({}).mode_b_max_builders, null)
  for (const profile of ['auto', 'eco', 'balanced', 'performance']) {
    assert.equal(normalizeInferenceConfig({ mode_b_builder_profile: profile }).mode_b_builder_profile, profile)
    assert.deepEqual(validateInferenceRoutingPatch({ inference: { mode_b_builder_profile: profile } }), [])
  }
  assert.equal(normalizeInferenceConfig({ mode_b_builder_profile: 'bogus' }).mode_b_builder_profile, 'auto')
  assert.ok(validateInferenceRoutingPatch({ inference: { mode_b_builder_profile: 'turbo' } }).length > 0)
  assert.ok(validateInferenceRoutingPatch({ inference: { mode_b_builder_profile: 123 } }).length > 0)

  assert.equal(normalizeInferenceConfig({ mode_b_max_builders: 4 }).mode_b_max_builders, 4)
  assert.equal(normalizeInferenceConfig({ mode_b_max_builders: 99 }).mode_b_max_builders, null)
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { mode_b_max_builders: null } }), [])
  assert.deepEqual(validateInferenceRoutingPatch({ inference: { mode_b_max_builders: 6 } }), [])
  assert.ok(validateInferenceRoutingPatch({ inference: { mode_b_max_builders: 0 } }).length > 0)
  assert.ok(validateInferenceRoutingPatch({ inference: { mode_b_max_builders: 21 } }).length > 0)
  assert.ok(validateInferenceRoutingPatch({ inference: { mode_b_max_builders: '4' } }).length > 0)
})

test('slot prompt_mask_override normalizes, validates, persists, and summarizes cleanly', (t) => {
  assert.deepEqual(SLOT_PROMPT_MASK_OVERRIDES, ['on', 'off'])
  assert.equal(normalizeSlotPromptMaskOverride('on'), 'on')
  assert.equal(normalizeSlotPromptMaskOverride('OFF'), 'off')
  assert.equal(normalizeSlotPromptMaskOverride('inherit'), null)
  assert.equal(normalizeSlotPromptMaskOverride(null), null)

  assert.deepEqual(parseSlotPromptMaskOverridePatch('on'), { ok: true, value: 'on' })
  assert.deepEqual(parseSlotPromptMaskOverridePatch('OFF'), { ok: true, value: 'off' })
  assert.deepEqual(parseSlotPromptMaskOverridePatch('inherit'), { ok: true, value: '' })
  assert.deepEqual(parseSlotPromptMaskOverridePatch(''), { ok: true, value: '' })
  assert.deepEqual(parseSlotPromptMaskOverridePatch(null), { ok: true, value: '' })
  assert.equal(parseSlotPromptMaskOverridePatch('always').ok, false)

  const onPatch = parseSlotEnginePolicyPatch({ prompt_mask_override: 'on' })
  assert.equal(onPatch.ok, true)
  assert.equal(onPatch.patch.prompt_mask_override, 'on')
  const inheritPatch = parseSlotEnginePolicyPatch({ prompt_mask_override: 'inherit' })
  assert.equal(inheritPatch.ok, true)
  assert.equal(inheritPatch.patch.prompt_mask_override, '')
  assert.equal(parseSlotEnginePolicyPatch({ prompt_mask_override: 'bad' }).ok, false)

  const root = makeRoot()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const file = writeVm(root, 'vm-mask')
  persistSlotEnginePolicy(root, 'vm-mask', { prompt_mask_override: 'off' })
  let saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.prompt_mask_override, 'off')
  assert.equal(summarizeVm(saved).prompt_mask_override, 'off')

  persistSlotEnginePolicy(root, 'vm-mask', { prompt_mask_override: '' })
  saved = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.equal(saved.prompt_mask_override, undefined)
  assert.equal(summarizeVm(saved).prompt_mask_override, null)
})
