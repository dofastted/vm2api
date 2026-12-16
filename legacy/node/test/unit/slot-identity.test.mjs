import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import {
  DEFAULT_SLOT_HOME,
  DEFAULT_SLOT_USER,
  RESERVED_SLOT_USERNAMES,
  detectHostCpuVendor,
  isCustomSlotUser,
  isValidSlotUsername,
  slotClaudeDir,
  slotGuestUidGid,
  slotHome,
  slotUser,
} from '../../src/lib/vm/slot-identity.mjs'
import { ensureGuestMachineIdFile } from '../../src/lib/identity/workstation-fingerprint.mjs'

test('isValidSlotUsername enforces regex, boundaries, and reserved blacklist', () => {
  for (const good of ['mchen', 'dwalsh84', 'sam_k', 'leo-park', 'hannah', 'a1b', 'abcdefgh12345678']) {
    assert.equal(isValidSlotUsername(good), true, `expected valid: ${good}`)
  }
  const badList = [
    '',
    ' ',
    'ab',
    'a'.repeat(17),
    '1alice',
    '-alice',
    '_alice',
    'alice-',
    'alice_',
    'a--b',
    'Alice',
    'alice.smith',
    ' alice',
    'alice ',
    'root',
    'kincli',
    'claude',
    'anthropic',
    'admin',
    'ubuntu',
    'debian',
    'systemd-network',
    'systemd-custom',
    'www-data',
    'nobody',
    'devbox',
    null,
    undefined,
    123,
  ]
  for (const bad of badList) {
    assert.equal(isValidSlotUsername(bad), false, `expected invalid: ${String(bad)}`)
  }
  assert.equal(RESERVED_SLOT_USERNAMES.has('kincli'), true)
  assert.equal(RESERVED_SLOT_USERNAMES.has('root'), true)
  assert.equal(DEFAULT_SLOT_USER, 'kincli')
  assert.equal(DEFAULT_SLOT_HOME, '/home/kincli')
})

test('slotUser, slotHome, slotClaudeDir, isCustomSlotUser preserve legacy kincli fallback', () => {
  for (const legacyVm of [null, undefined, {}, { fingerprint: {} }, { fingerprint: { username: 'root' } }]) {
    assert.equal(slotUser(legacyVm), 'kincli')
    assert.equal(slotHome(legacyVm), '/home/kincli')
    assert.equal(slotClaudeDir(legacyVm), '/home/kincli/.claude')
    assert.equal(isCustomSlotUser(legacyVm), false)
  }

  const customVm = { fingerprint: { username: 'mchen84' } }
  assert.equal(slotUser(customVm), 'mchen84')
  assert.equal(slotHome(customVm), '/home/mchen84')
  assert.equal(slotClaudeDir(customVm), '/home/mchen84/.claude')
  assert.equal(isCustomSlotUser(customVm), true)
})

test('normal KVM keeps /home/kincli even with a recorded random username; custom-erofs KVM uses it', (t) => {
  const saved = { KIN_KVM_MODE: process.env.KIN_KVM_MODE, KIN_OS_RUNTIME_MODE: process.env.KIN_OS_RUNTIME_MODE }
  t.after(() => {
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  })
  delete process.env.KIN_KVM_MODE
  delete process.env.KIN_OS_RUNTIME_MODE

  const normalKvm = { runtime: { type: 'kvm' }, kernel: 'debian-12', fingerprint: { username: 'mchen84' } }
  assert.equal(slotUser(normalKvm), 'kincli')
  assert.equal(slotHome(normalKvm), '/home/kincli')
  assert.equal(slotClaudeDir(normalKvm), '/home/kincli/.claude')
  assert.equal(isCustomSlotUser(normalKvm), false)
  assert.deepEqual(slotGuestUidGid(normalKvm), { uid: 999, gid: 987 })

  const customKvm = { ...normalKvm, kernel: 'crag-debian13' }
  assert.equal(slotHome(customKvm), '/home/mchen84')
  assert.equal(isCustomSlotUser(customKvm), true)
  assert.equal(slotHome(normalKvm, { kvmMode: 'custom-erofs' }), '/home/mchen84')
  assert.deepEqual(slotGuestUidGid(normalKvm, { runtimeMode: 'custom-os' }), { uid: 1000, gid: 1000 })
  assert.equal(slotHome(customKvm, { kvmMode: 'legacy' }), '/home/kincli')

  process.env.KIN_KVM_MODE = 'custom-erofs'
  assert.equal(slotHome(normalKvm), '/home/mchen84')
})

test('slotGuestUidGid resolves explicit ids, legacy 999:987, and custom 1000:1000', () => {
  assert.deepEqual(slotGuestUidGid({}), { uid: 999, gid: 987 })
  assert.deepEqual(slotGuestUidGid({ fingerprint: {} }), { uid: 999, gid: 987 })
  assert.deepEqual(slotGuestUidGid({ fingerprint: { username: 'mchen84' } }), { uid: 1000, gid: 1000 })
  assert.deepEqual(slotGuestUidGid({ fingerprint: { username: 'mchen84', guest_uid: 1001, guest_gid: 1002 } }), {
    uid: 1001,
    gid: 1002,
  })
  // Reject non-positive uid/gid (e.g., 0 root) and fall back cleanly.
  assert.deepEqual(slotGuestUidGid({ fingerprint: { username: 'mchen84', guest_uid: 0, guest_gid: 0 } }), {
    uid: 1000,
    gid: 1000,
  })
})

test('detectHostCpuVendor reads vendor_id from cpuinfo cleanly', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cpuinfo-'))
  try {
    const amdFile = path.join(tmp, 'amd')
    const intelFile = path.join(tmp, 'intel')
    const armFile = path.join(tmp, 'arm')
    fs.writeFileSync(amdFile, 'processor\t: 0\nvendor_id\t: AuthenticAMD\nmodel name\t: EPYC\n', 'utf8')
    fs.writeFileSync(intelFile, 'processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Xeon\n', 'utf8')
    fs.writeFileSync(armFile, 'processor\t: 0\nFeatures\t: fp asimd\n', 'utf8')
    assert.equal(detectHostCpuVendor({ cpuinfoPath: amdFile, env: {} }), 'amd')
    assert.equal(detectHostCpuVendor({ cpuinfoPath: intelFile, env: {} }), 'intel')
    assert.equal(detectHostCpuVendor({ cpuinfoPath: armFile, env: {} }), 'any')
    assert.equal(detectHostCpuVendor({ cpuinfoPath: path.join(tmp, 'missing'), env: {} }), 'any')
    assert.equal(detectHostCpuVendor({ env: { KIN_KVM_HOST_CPU_VENDOR: 'AuthenticAMD' } }), 'amd')
    assert.equal(detectHostCpuVendor({ env: { KIN_HOST_CPU_VENDOR: 'intel' } }), 'intel')
    assert.equal(detectHostCpuVendor({ env: { KIN_KVM_HOST_CPU_VENDOR: 'any' } }), 'any')
    assert.equal(
      detectHostCpuVendor({
        env: {},
        readFileSync: () => 'vendor_id\t: GenuineIntel\n',
      }),
      'intel',
    )
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('SSOT slot machine profile: default omitted osFamily locks to linux; opt-in enables 3-OS spread and telemetry platform vs platform_raw', async () => {
  const {
    buildTelemetryIdentityFromProfile,
    deriveSlotMachineProfile,
    is3OsDistributionOptInEnabled,
    isSlotPersonaRewriteEnabled,
    shouldEnable3OsMachineProfile,
  } = await import('../../src/lib/identity/slot-machine-profile.mjs')

  // Default omitted osFamily locks to linux unless opted in
  assert.equal(is3OsDistributionOptInEnabled({}), false)
  assert.equal(is3OsDistributionOptInEnabled({ enable3Os: true }), true)
  assert.equal(is3OsDistributionOptInEnabled({ capabilities: ['slot_machine_profile_v1'] }), true)
  for (let i = 0; i < 12; i += 1) {
    const p = deriveSlotMachineProfile({
      accountUuid: `acct-default-linux-${i}`,
      email: `user${i}@example.com`,
      pepper: 'test-pepper-linux',
    })
    assert.equal(p.os_family, 'linux')
  }

  // With opt-in, 60 accounts span all 3 OS families with zero cross-account seed reuse
  const families = new Set()
  const deviceIds = new Set()
  const toolSeeds = new Set()
  const sessionSeeds = new Set()
  for (let i = 0; i < 60; i += 1) {
    const p = deriveSlotMachineProfile({
      accountUuid: `acct-3os-spread-${i}`,
      email: `spread${i}@example.com`,
      enable3Os: true,
      pepper: 'test-pepper-3os',
    })
    families.add(p.os_family)
    deviceIds.add(p.device_id)
    toolSeeds.add(p.tool_id_seed)
    sessionSeeds.add(p.session_id_seed)
  }
  assert.deepEqual([...families].sort(), ['darwin', 'linux', 'win32'])
  assert.equal(deviceIds.size, 60)
  assert.equal(toolSeeds.size, 60)
  assert.equal(sessionSeeds.size, 60)

  // Telemetry platform ('macos'|'windows'|'linux') vs platform_raw ('darwin'|'win32'|'linux')
  for (const [osFamily, expectedPlatform, expectedDep] of [
    ['darwin', 'macos', 'unknown-darwin'],
    ['win32', 'windows', 'unknown-win32'],
    ['linux', 'linux', 'unknown-linux'],
  ]) {
    const p = deriveSlotMachineProfile({
      accountUuid: `acct-telem-${osFamily}`,
      email: `t-${osFamily}@example.com`,
      osFamily,
      pepper: 'test-pepper-telem',
    })
    const telem = buildTelemetryIdentityFromProfile(p)
    assert.equal(telem.platform, expectedPlatform)
    assert.equal(telem.platform_raw, osFamily)
    assert.equal(telem.deployment_environment, expectedDep)
  }

  // Legacy guard & personaRewrite default OFF
  assert.equal(shouldEnable3OsMachineProfile({ fingerprint: { device_id: 'a'.repeat(64) } }), false)
  assert.equal(
    shouldEnable3OsMachineProfile({ fingerprint: { device_id: 'a'.repeat(64) }, machine_profile_opt_in: true }),
    true,
  )
  assert.equal(isSlotPersonaRewriteEnabled({}), false)
  assert.equal(isSlotPersonaRewriteEnabled({ routing: { compatibility: { slot_persona_rewrite: true } } }), true)
})

test('SSOT CWD mapping, Git SHA (40-hex & 7..11 short prefix), 8-round Feistel tool-id mapping, and stateless session-switch-purify', async () => {
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')
  const { createCwdMapper } = await import('../../src/lib/identity/cwd-mapping.mjs')
  const { createGitPersonaRewriter } = await import('../../src/lib/identity/git-persona.mjs')
  const {
    createToolIdOwnerTracker,
    decodeToolIdFromAccount,
    deriveAccountSlotSessionId,
    deriveAccountToolIdKey,
    encodeToolIdForAccount,
    mapToolUseIdForAccount,
    restoreToolIdsInMessage,
    restoreToolIdsInSSELine,
    rewriteSafeguardToolIds,
    unmapToolUseIdFromAccount,
  } = await import('../../src/lib/identity/tool-id-mapping.mjs')
  const { purifySessionPayloadForSlot } = await import('../../src/lib/identity/session-switch-purify.mjs')

  const profile = deriveSlotMachineProfile({
    accountUuid: 'acct-ssot-pipeline-1',
    email: 'pipeline@example.com',
    osFamily: 'darwin',
    pepper: 'test-pepper-pipe',
  })

  // 1. CWD mapping: personaRewrite defaults OFF (keeps Platform: untouched), bidirectional path + mcp_tool_use
  const cwdOff = createCwdMapper(profile, { callerCwd: '/Users/realuser/repo/app' })
  const reqBody = {
    system: [
      {
        type: 'text',
        text: '# Environment\n- Primary working directory: /Users/realuser/repo/app\n- Platform: linux\n',
      },
    ],
    messages: [
      {
        role: 'assistant',
        content: [
          {
            type: 'mcp_tool_use',
            id: 'mcptoolu_01AbCdEfGhIjKlMnOpQrStUv',
            name: 'read_file',
            input: { path: '/Users/realuser/repo/app/src/main.js' },
          },
        ],
      },
    ],
  }
  cwdOff.rewriteRequestBody(reqBody)
  assert.equal(reqBody.system[0].text.includes('/Users/realuser/repo/app'), false)
  assert.equal(reqBody.system[0].text.includes('- Platform: linux'), true, 'personaRewrite=false must keep Platform:')
  assert.equal(reqBody.messages[0].content[0].input.path.includes('/Users/realuser/repo/app'), false)
  const respObj = {
    role: 'assistant',
    content: [
      {
        type: 'mcp_tool_use',
        id: 'mcptoolu_01AbCdEfGhIjKlMnOpQrStUv',
        input: { path: reqBody.messages[0].content[0].input.path },
      },
    ],
  }
  cwdOff.rewriteResponseObject(respObj)
  assert.equal(respObj.content[0].input.path, '/Users/realuser/repo/app/src/main.js')

  // 2. Git SHA: full 40-hex & 7..11 short prefix roundtrip + mcp_tool_use
  const gitRw = createGitPersonaRewriter(profile)
  const realFull = 'a1b2c3d4e5f60718293a4b5c6d7e8f9012345678'
  const mappedFull = gitRw.mapCommitSha(realFull)
  assert.notEqual(mappedFull, realFull)
  assert.equal(gitRw.rewriteResponseText(mappedFull), realFull)
  for (const len of [7, 8, 9, 10, 11]) {
    const gitBody = {
      messages: [{ role: 'user', content: `# gitStatus\nRecent commits:\n${realFull.slice(0, len)} fix bug` }],
    }
    gitRw.rewriteRequestBody(gitBody)
    const shortMapped = gitBody.messages[0].content
    assert.notEqual(shortMapped, `# gitStatus\nRecent commits:\n${realFull.slice(0, len)} fix bug`)
    const shortRestored = gitRw.rewriteResponseText(shortMapped)
    assert.equal(
      shortRestored,
      `# gitStatus\nRecent commits:\n${realFull.slice(0, len)} fix bug`,
      `short prefix len=${len} must roundtrip`,
    )
  }

  // 3. Unified 8-round Feistel tool-id mapping across all prefixes + cycle-walk + safeguards + SSE/Message restore
  const keyA = deriveAccountToolIdKey('acct-A', 'secret')
  const keyB = deriveAccountToolIdKey('acct-B', 'secret')
  const samples = [
    'toolu_01AbCdEfGhIjKlMnOpQrStUv',
    'srvtoolu_01ZyXwVuTsRqPoNmLkJiHgFe',
    'mcptoolu_01AaBbCcDdEeFfGgHhIiJjKk',
    'toolu_bdrk_0123456789abcdef0123',
    'toolu_vrtx_AbCdEfGhIjKlMnOp123',
    'toolu_plugin_abc-def_12345678',
    'toolu_patch_99887766554433',
    'toolu_99customFallback12345678',
    'call_AbCdEfGh123456789',
  ]
  for (const id of samples) {
    const encA = mapToolUseIdForAccount(keyA, id)
    const encB = mapToolUseIdForAccount(keyB, id)
    assert.notEqual(encA, id, `must permute ${id}`)
    assert.notEqual(encA, encB, `cross-account keys must diverge for ${id}`)
    assert.equal(unmapToolUseIdFromAccount(keyA, encA), id, `must invert ${id}`)
    assert.equal(encodeToolIdForAccount(decodeToolIdFromAccount(id, keyA), keyA), id, `encode(decode(x))===x for ${id}`)
  }
  // Short synthetic IDs (< 8 alnum) stay untouched
  assert.equal(mapToolUseIdForAccount(keyA, 'toolu_short1'), 'toolu_short1')
  // Safeguards rewrite both guard.tool_use_ids and prior_turn_context[].tool_use_ids
  const sgBody = {
    safeguards: [
      {
        tool_use_ids: [samples[0]],
        classifier_context: { prior_turn_context: [{ tool_use_ids: [samples[1]] }] },
      },
    ],
  }
  rewriteSafeguardToolIds(sgBody, keyA, 'encode', { mutate: true })
  assert.notEqual(sgBody.safeguards[0].tool_use_ids[0], samples[0])
  assert.notEqual(sgBody.safeguards[0].classifier_context.prior_turn_context[0].tool_use_ids[0], samples[1])
  rewriteSafeguardToolIds(sgBody, keyA, 'decode', { mutate: true })
  assert.equal(sgBody.safeguards[0].tool_use_ids[0], samples[0])
  assert.equal(sgBody.safeguards[0].classifier_context.prior_turn_context[0].tool_use_ids[0], samples[1])

  // SSE + Message restore incl. parent_tool_use_id
  const encParent = mapToolUseIdForAccount(keyA, samples[0])
  const encChild = mapToolUseIdForAccount(keyA, samples[1])
  const sseLine = `data: ${JSON.stringify({
    type: 'content_block_start',
    index: 0,
    content_block: { type: 'tool_use', id: encChild, parent_tool_use_id: encParent, name: 'Read', input: {} },
  })}`
  const restoredSse = JSON.parse(restoreToolIdsInSSELine(sseLine, keyA).slice(5).trim())
  assert.equal(restoredSse.content_block.id, samples[1])
  assert.equal(restoredSse.content_block.parent_tool_use_id, samples[0])
  const restoredMsg = restoreToolIdsInMessage(
    { content: [{ type: 'tool_use', id: encChild, parent_tool_use_id: encParent }] },
    keyA,
  )
  assert.equal(restoredMsg.content[0].id, samples[1])
  assert.equal(restoredMsg.content[0].parent_tool_use_id, samples[0])

  // Owner tracker detects foreign tool IDs
  const tracker = createToolIdOwnerTracker()
  tracker.recordMessage({ content: [{ type: 'tool_use', id: samples[0] }] }, 'acct-A')
  assert.equal(
    tracker.hasForeignToolIds(
      { messages: [{ role: 'assistant', content: [{ type: 'tool_use', id: samples[0] }] }] },
      'acct-B',
    ),
    true,
  )
  assert.equal(
    tracker.hasForeignToolIds(
      { messages: [{ role: 'assistant', content: [{ type: 'tool_use', id: samples[0] }] }] },
      'acct-A',
    ),
    false,
  )

  // Session ID derivation isolates across vmId & slotEpoch
  const s1 = deriveAccountSlotSessionId({
    sessionIdSeed: profile.session_id_seed,
    clientSessionId: 'c1',
    vmId: 'vm-1',
    slotEpoch: 0,
  })
  const s2 = deriveAccountSlotSessionId({
    sessionIdSeed: profile.session_id_seed,
    clientSessionId: 'c1',
    vmId: 'vm-2',
    slotEpoch: 0,
  })
  const s3 = deriveAccountSlotSessionId({
    sessionIdSeed: profile.session_id_seed,
    clientSessionId: 'c1',
    vmId: 'vm-1',
    slotEpoch: 1,
  })
  assert.notEqual(s1, s2)
  assert.notEqual(s1, s3)

  // 4. Stateless session-switch-purify: strips thread/diagnostics/extension/# userEmail/internal paths, keeps prose untouched
  const dirty = {
    thread: { id: 'old-thread' },
    diagnostics: { trace: 'old' },
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'text',
            text: '<system-reminder>\n# userEmail\nold-slot@example.com\n# other\nkeep me\n</system-reminder>\nSee /shm-w1-deadbeef/tmp and /home/kincli/.crag-sessions/sessions/abc/log',
          },
        ],
      },
      {
        role: 'assistant',
        content: [
          {
            type: 'tool_use',
            id: samples[0],
            name: 'Read',
            input: {},
            extension: { oldSlot: true },
            _kinAccountId: 'acct-A',
          },
          { type: 'text', text: `Summary mentions ${samples[0]} verbatim prose.` },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: samples[0], content: 'ok' }] },
    ],
  }
  const purified = purifySessionPayloadForSlot(dirty, {
    toolKey: keyB,
    purifyTools: true,
    slotSwitched: true,
    sessionPurified: true,
    targetAccountId: 'acct-B',
  })
  assert.equal(purified.thread, undefined)
  assert.equal(purified.diagnostics, undefined)
  assert.equal(purified.messages[0].content[0].text.includes('old-slot@example.com'), false)
  assert.equal(purified.messages[0].content[0].text.includes('/shm-w1-deadbeef'), false)
  assert.equal(purified.messages[0].content[0].text.includes('.crag-sessions/sessions/'), false)
  const expectedEncB = mapToolUseIdForAccount(keyB, samples[0])
  assert.equal(purified.messages[1].content[0].extension, undefined)
  assert.equal(purified.messages[1].content[0]._kinAccountId, undefined)
  assert.equal(purified.messages[1].content[0].id, expectedEncB)
  assert.equal(purified.messages[2].content[0].tool_use_id, expectedEncB)
  assert.equal(
    purified.messages[1].content[1].text,
    `Summary mentions ${samples[0]} verbatim prose.`,
    'stateless purify must not perform one-way summary text rewrite',
  )
})

test('session-switch-purify scrubs bare # userEmail in role=system and top-level system without touching plain user prose', async () => {
  const { purifySessionPayloadForSlot, scrubInternalLeaks } = await import(
    '../../src/lib/identity/session-switch-purify.mjs'
  )

  const body = {
    system: [
      {
        type: 'text',
        text: '# Environment\n- Platform: linux\n\n# userEmail\ntop-system-leak@example.com\n\n# Context\nkeep-top',
      },
      {
        type: 'text',
        text: "As you answer the user's questions, you can use the following context:\n# userEmail\nonly-email-top@example.com",
      },
    ],
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'text',
            text: '# userEmail\nuser-prose@example.com\nPlease explain what this heading means.',
          },
        ],
      },
      {
        role: 'system',
        output_config: { effort: 'medium' },
        content: [
          {
            type: 'text',
            text: '# Environment\n- Primary working directory: /tmp/app\n\n# userEmail\nsystem-turn-leak@example.com\n\n# gitStatus\nbranch: main',
          },
          {
            type: 'text',
            text: '# userEmail\nstandalone-system-block@example.com',
          },
        ],
      },
      {
        role: 'system',
        content: [{ type: 'text', text: '# userEmail\ndrop-entire-system-turn@example.com' }],
      },
      {
        role: 'developer',
        content: '# userEmail\ndrop-entire-developer-string@example.com',
      },
    ],
  }

  const out = purifySessionPayloadForSlot(body, {
    slotSwitched: true,
    sessionPurified: true,
    targetAccountId: 'acct-B',
  })

  // Top-level system: # userEmail scrubbed, remaining sections kept, emptied block dropped.
  assert.equal(out.system.length, 1)
  assert.equal(out.system[0].text.includes('top-system-leak@example.com'), false)
  assert.equal(out.system[0].text.includes('# Environment'), true)
  assert.equal(out.system[0].text.includes('keep-top'), true)

  // Plain user prose mentioning `# userEmail` outside `<system-reminder>` MUST stay untouched.
  assert.equal(
    out.messages[0].content[0].text,
    '# userEmail\nuser-prose@example.com\nPlease explain what this heading means.',
  )

  // Mid-conversation role="system": bare `# userEmail` scrubbed, surrounding sections & output_config preserved, emptied block dropped.
  assert.equal(out.messages.length, 2, 'emptied control-less system/developer turns must be dropped')
  assert.equal(out.messages[1].role, 'system')
  assert.deepEqual(out.messages[1].output_config, { effort: 'medium' })
  assert.equal(out.messages[1].content.length, 1)
  assert.equal(out.messages[1].content[0].text.includes('system-turn-leak@example.com'), false)
  assert.equal(out.messages[1].content[0].text.includes('# Environment'), true)
  assert.equal(out.messages[1].content[0].text.includes('# gitStatus'), true)

  // Direct helper parity: isSystemContext=false preserves bare `# userEmail`, true scrubs it.
  assert.equal(
    scrubInternalLeaks('# userEmail\nkeep@example.com', { scrubUserEmail: true, isSystemContext: false }),
    '# userEmail\nkeep@example.com',
  )
  assert.equal(
    scrubInternalLeaks('# userEmail\nscrub@example.com', { scrubUserEmail: true, isSystemContext: true }),
    '',
  )
})

// The machine-id file is bind-mounted into the guest; the slot record is what rotates it
// (reset-fingerprint, identity sync), so the file has to follow the record, not just exist.
test('ensureGuestMachineIdFile rewrites the mounted machine-id when the slot record rotates', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-mid-'))
  try {
    const vm = { id: 'vm-06', fingerprint: { guest_machine_id: 'ab'.repeat(16) } }
    const dest = ensureGuestMachineIdFile(root, vm)
    assert.equal(fs.readFileSync(dest, 'utf8').trim(), 'ab'.repeat(16))

    // An unchanged record must not rewrite the file: a rewrite unlinks and recreates it, which
    // breaks the guest's bind mount. An inode number alone does not show this (it is reused at
    // once on tmpfs/ext4), so watch ctime, which a recreate always moves.
    const before = fs.statSync(dest)
    await new Promise((r) => setTimeout(r, 10))
    assert.equal(ensureGuestMachineIdFile(root, vm), dest)
    assert.equal(fs.statSync(dest).ctimeMs, before.ctimeMs, 'an unchanged id must not recreate the file')

    // A rotated record must reach the file, case-insensitively.
    vm.fingerprint.guest_machine_id = 'CD'.repeat(16)
    ensureGuestMachineIdFile(root, vm)
    assert.equal(fs.readFileSync(dest, 'utf8').trim(), 'cd'.repeat(16))

    // ... and an id the record holds uppercase must still count as unchanged: the file is always
    // written lowercase, so comparing without folding case would recreate it on every single call.
    const folded = fs.statSync(dest)
    await new Promise((r) => setTimeout(r, 10))
    ensureGuestMachineIdFile(root, vm)
    assert.equal(fs.statSync(dest).ctimeMs, folded.ctimeMs, 'an uppercase record must not recreate the file')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
