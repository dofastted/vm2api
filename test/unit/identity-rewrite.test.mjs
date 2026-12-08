import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  applyCrsIdentityReplace,
  buildStableSessionSeed,
  derivePurifiedParentSessionId,
  extractCallerSession,
  extractFirstUserIdentity,
  extractFirstUserAnchor,
  firstUserIdentityText,
  isSystemReminderOnly,
  normalizeSessionUserAgent,
  outboundSessionMode,
  rebuildOutboundSession,
  resolveOutboundSessionId,
  resolveInboundIdentity,
  resolveSchedulerIdentity,
  resolveSeatIdentity,
  sessionContextDiscriminator,
  REBUILD_SESSION_SEED,
  STABLE_SESSION_SEED,
  uuidFromSeed,
  UNOFFICIAL_SESSION_SEED,
  parseUserId,
} from '../../src/lib/identity/identity-rewrite.mjs'
import { stampBillingPromptId } from '../../src/lib/identity/crs-persona.mjs'
import {
  hasForeignMultiProtocolToolIds,
  purifyMultiProtocolPayloadForAccount,
  unmapMultiProtocolSseFrame,
} from '../../src/lib/identity/session-switch-purify.mjs'
import {
  createToolIdOwnerTracker,
  deriveAccountToolIdKey,
  mapToolUseIdForAccount,
} from '../../src/lib/identity/tool-id-mapping.mjs'

const SLOT = {
  vmId: 'vm-01',
  deviceId: 'vm-dev',
  accountUuid: 'vm-acc',
  sessionId: 'vm-sess',
  email: 'slot@example.com',
  metadataUserId: JSON.stringify({ device_id: 'vm-dev', account_uuid: 'vm-acc', session_id: 'vm-sess' }),
}

test('unofficial identity: device/account are slot, session is minted not caller raw', () => {
  const body = {
    settings: { theme: 'light' },
    metadata: {
      user_id: JSON.stringify({ device_id: 'win-dev', account_uuid: 'win-acc', session_id: 'win-sess' }),
      machine_id: 'pc',
    },
  }
  const out = applyCrsIdentityReplace(body, SLOT, body)
  const uid = JSON.parse(out.metadata.user_id)
  const minted = rebuildOutboundSession({ identity: 'win-sess', epoch: 'pending' })
  assert.equal(uid.device_id, 'vm-dev')
  assert.equal(uid.account_uuid, 'vm-acc')
  assert.equal(uid.session_id, minted)
  assert.notEqual(uid.session_id, 'win-sess')
  assert.notEqual(uid.session_id, 'vm-sess')
  assert.notEqual(uid.session_id, uuidFromSeed(UNOFFICIAL_SESSION_SEED + 'win-sess'))
  assert.equal(uid.email, undefined)
  assert.equal(String(out.metadata.user_id).includes('@'), false)
  assert.equal(out.settings, undefined)
  assert.equal(out.metadata.machine_id, undefined)
})

test('official Claude Code identity keeps the caller session under passthrough', () => {
  const body = {
    metadata: {
      user_id: JSON.stringify({ device_id: 'win-dev', account_uuid: 'win-acc', session_id: 'win-sess' }),
    },
  }
  const out = applyCrsIdentityReplace(body, SLOT, body, {}, { officialClient: true, mode: 'passthrough' })
  const uid = JSON.parse(out.metadata.user_id)
  assert.equal(uid.session_id, 'win-sess')
  assert.equal(uid.device_id, 'vm-dev')
  assert.equal(uid.account_uuid, 'vm-acc')
})

test('official Claude Code identity rebuilds the caller session by default', () => {
  const body = {
    metadata: {
      user_id: JSON.stringify({ device_id: 'win-dev', account_uuid: 'win-acc', session_id: 'win-sess' }),
    },
  }
  const out = applyCrsIdentityReplace(body, SLOT, body, {}, { officialClient: true, epoch: 1000 })
  const uid = JSON.parse(out.metadata.user_id)
  assert.notEqual(uid.session_id, 'win-sess')
  assert.equal(uid.session_id, rebuildOutboundSession({ identity: 'win-sess', epoch: 1000 }))
  assert.equal(uid.device_id, 'vm-dev')
  assert.equal(uid.account_uuid, 'vm-acc')
})

test('outboundSessionMode defaults to rebuild', () => {
  assert.equal(outboundSessionMode(), 'rebuild')
  assert.equal(outboundSessionMode({}), 'rebuild')
  assert.equal(outboundSessionMode({ sticky: {} }), 'rebuild')
  assert.equal(outboundSessionMode({ sticky: { outbound_session: 'rebuild' } }), 'rebuild')
  assert.equal(outboundSessionMode({ sticky: { outbound_session: 'passthrough' } }), 'passthrough')
  assert.equal(outboundSessionMode({ sticky: { outbound_session: 'other' } }), 'rebuild')
})

test('rebuildOutboundSession is stable for the same identity and epoch', () => {
  const a = rebuildOutboundSession({ identity: 'win-sess', epoch: 42 })
  const b = rebuildOutboundSession({ identity: 'win-sess', epoch: 42 })
  assert.equal(a, b)
  assert.match(a, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
  assert.notEqual(a, rebuildOutboundSession({ identity: 'win-sess', epoch: 43 }))
  assert.notEqual(a, uuidFromSeed(UNOFFICIAL_SESSION_SEED + 'win-sess'))
  assert.notEqual(a, uuidFromSeed(STABLE_SESSION_SEED + 'win-sess'))
  assert.equal(a, uuidFromSeed(`${REBUILD_SESSION_SEED}win-sess#42`))
})

test('resolveOutboundSessionId always returns a session', () => {
  const minted = resolveOutboundSessionId('caller-raw')
  assert.equal(minted, rebuildOutboundSession({ identity: 'caller-raw', epoch: 'pending' }))
  assert.notEqual(minted, 'caller-raw')
  assert.notEqual(resolveOutboundSessionId('keep-me', { officialClient: true }), 'keep-me')
  assert.equal(resolveOutboundSessionId('keep-me', { officialClient: true, mode: 'passthrough' }), 'keep-me')
  assert.match(resolveOutboundSessionId('', { officialClient: true }), /^[0-9a-f-]{36}$/)
  assert.match(resolveOutboundSessionId(''), /^[0-9a-f-]{36}$/)
})

test('identity replace is stable for the same inbound session', () => {
  const inbound = { metadata: { user_id: JSON.stringify({ device_id: 'd1', session_id: 's1' }) } }
  const id = { accountUuid: 'acc', deviceId: 'vm', vmId: 'vm-01' }
  const a = applyCrsIdentityReplace({ model: 'x' }, id, inbound)
  const b = applyCrsIdentityReplace({ model: 'x' }, id, inbound)
  assert.deepEqual(JSON.parse(a.metadata.user_id), JSON.parse(b.metadata.user_id))
})

test('parseUserId accepts JSON, object, and legacy underscore formats', () => {
  const json = parseUserId(JSON.stringify({ device_id: 'd', account_uuid: 'a', session_id: 's' }))
  assert.deepEqual(json, {
    device_id: 'd',
    account_uuid: 'a',
    session_id: 's',
    parent_session_id: '',
    root_session_id: '',
  })
  const obj = parseUserId({ deviceId: 'd2', accountUuid: 'a2', sessionId: 's2' })
  assert.deepEqual(obj, {
    device_id: 'd2',
    account_uuid: 'a2',
    session_id: 's2',
    parent_session_id: '',
    root_session_id: '',
  })
  const legacy = parseUserId('user_dev1_account_acc1_session_sess1')
  assert.deepEqual(legacy, { device_id: 'dev1', account_uuid: 'acc1', session_id: 'sess1' })
  assert.equal(parseUserId(''), null)
})

test('extractCallerSession prefers metadata, then sticky headers, then body keys', () => {
  assert.equal(
    extractCallerSession({
      inbound: { metadata: { user_id: { session_id: 'from-meta' } } },
      headers: { 'x-session-id': 'from-header' },
    }),
    'from-meta',
  )
  assert.equal(
    extractCallerSession({
      inbound: { model: 'x' },
      headers: { 'x-claude-code-session-id': 'from-header' },
    }),
    'from-header',
  )
  assert.equal(
    extractCallerSession({
      inbound: { conversation_id: 'from-body' },
      headers: {},
    }),
    'from-body',
  )
})

test('resolveInboundIdentity accepts JSON string metadata.user_id', () => {
  const identity = resolveInboundIdentity({
    inbound: {
      metadata: {
        user_id: JSON.stringify({ device_id: 'device-json', account_uuid: 'account-json', session_id: 'session-json' }),
      },
    },
    body: { device_id: 'device-body' },
    headers: { 'x-kin-device-id': 'device-header' },
  })
  assert.deepEqual(identity, { sessionId: 'session-json', deviceId: 'device-json', source: 'metadata' })
})

test('resolveInboundIdentity accepts object metadata.user_id', () => {
  const identity = resolveInboundIdentity({
    body: {
      metadata: { user_id: { deviceId: 'device-object', accountUuid: 'account-object', sessionId: 'session-object' } },
    },
  })
  assert.deepEqual(identity, { sessionId: 'session-object', deviceId: 'device-object', source: 'metadata' })
})

test('resolveInboundIdentity accepts legacy metadata.user_id', () => {
  const identity = resolveInboundIdentity({
    inbound: { metadata: { user_id: 'user_device-legacy_account_account-legacy_session_session-legacy' } },
  })
  assert.deepEqual(identity, { sessionId: 'session-legacy', deviceId: 'device-legacy', source: 'metadata' })
})

test('resolveInboundIdentity uses explicit device_id body field when metadata lacks device', () => {
  const identity = resolveInboundIdentity({
    inbound: { metadata: { user_id: { session_id: 'session-meta', account_uuid: 'account-meta' } } },
    body: { device_id: 'device-explicit' },
    headers: { 'x-kin-device-id': 'device-header' },
  })
  assert.deepEqual(identity, { sessionId: 'session-meta', deviceId: 'device-explicit', source: 'explicit-device' })
})

test('resolveInboundIdentity uses x-kin-device-id header when no metadata device or body device exists', () => {
  const identity = resolveInboundIdentity({
    body: { metadata: { user_id: { session_id: 'session-meta' } } },
    headers: { 'X-Kin-Device-Id': 'device-header' },
  })
  assert.deepEqual(identity, { sessionId: 'session-meta', deviceId: 'device-header', source: 'explicit-device' })
})

test('resolveInboundIdentity does not guess identity from auth, ip, user agent, or message text', () => {
  const identity = resolveInboundIdentity({
    inbound: {
      messages: [{ role: 'user', content: 'stable first message' }],
    },
    body: {
      messages: [{ role: 'user', content: 'another stable first message' }],
    },
    headers: {
      authorization: 'Bearer secret-api-key',
      'x-api-key': 'another-secret-api-key',
      'x-forwarded-for': '203.0.113.9',
      'user-agent': 'claude-cli/2.1.241',
    },
  })
  assert.deepEqual(identity, { sessionId: '', deviceId: '', source: 'none' })
})

test('uuidFromSeed is a deterministic v4-shaped uuid', () => {
  const a = uuidFromSeed('seed')
  const b = uuidFromSeed('seed')
  assert.equal(a, b)
  assert.match(a, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
})

test('missing caller session is stable across turns and not random', () => {
  const base = {
    officialClient: false,
    accountId: 'vm-01',
    clientIp: '203.0.113.9',
    userAgent: 'claude-cli/2.1.241 (external, sdk-cli)',
    apiKeyId: 'key-7',
    firstUserIdentity: 'first question',
    epoch: 'pending',
  }
  const seed = buildStableSessionSeed('vm-01', sessionContextDiscriminator(base), 'first question')
  const round1 = resolveOutboundSessionId('', base)
  const round2 = resolveOutboundSessionId('', { ...base, firstUserIdentity: 'first question' })
  assert.equal(round1, round2)
  assert.match(round1, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
  assert.equal(round1, rebuildOutboundSession({ identity: seed, epoch: 'pending' }))
  assert.notEqual(round1, uuidFromSeed(STABLE_SESSION_SEED + seed))
  assert.notEqual(resolveOutboundSessionId('', { ...base, firstUserIdentity: 'other opener' }), round1)
  assert.notEqual(resolveOutboundSessionId('', { ...base, accountId: 'vm-02' }), round1)
  assert.equal(resolveOutboundSessionId('', { ...base, userAgent: 'claude-cli/2.1.999 (external, sdk-cli)' }), round1)
  assert.notEqual(resolveOutboundSessionId('', { ...base, epoch: 99 }), round1)
})

test('first user identity skips a verbatim system-reminder opener', () => {
  const reminder = '<system-reminder>Today: 2026-10-04; current working directory: /work/demo</system-reminder>'
  const opener = (question) => [
    {
      role: 'user',
      content: [
        { type: 'text', text: reminder },
        { type: 'text', text: question },
      ],
    },
  ]
  assert.equal(extractFirstUserIdentity(opener('会话 A 的问题')), '会话 A 的问题')
  const base = { officialClient: false, accountId: 'vm-01', clientDiscriminator: 'ip:ua:key', epoch: 'pending' }
  const seed = (question) =>
    resolveOutboundSessionId('', { ...base, firstUserIdentity: extractFirstUserIdentity(opener(question)) })
  assert.notEqual(seed('会话 A 的问题'), seed('会话 B 的问题'))
  // A message that is only reminders still has an identity; a plain first block is used as-is.
  assert.equal(extractFirstUserIdentity([{ role: 'user', content: [{ type: 'text', text: reminder }] }]), reminder)
  assert.equal(
    extractFirstUserIdentity([
      {
        role: 'user',
        content: [
          { type: 'text', text: `${reminder}\n真正的问题` },
          { type: 'text', text: 'later' },
        ],
      },
    ]),
    `${reminder}\n真正的问题`,
  )
})

test('sticky outbound id is reused for the same VM and reminted after failover', () => {
  const opts = {
    accountId: 'vm-01',
    boundAccountId: 'vm-01',
    boundSessionId: '11111111-1111-4111-8111-111111111111',
    boundVmId: 'vm-01',
    vmId: 'vm-01',
    firstUserIdentity: 'trimmed current turn',
    clientDiscriminator: '203.0.113.9:claude-cli+sdk-cli:key-7',
    epoch: 10,
  }
  assert.equal(resolveOutboundSessionId('', opts), '11111111-1111-4111-8111-111111111111')
  const moved = resolveOutboundSessionId('', { ...opts, accountId: 'vm-02', vmId: 'vm-02' })
  assert.notEqual(moved, opts.boundSessionId)
  assert.equal(resolveOutboundSessionId('', { ...opts, accountId: 'vm-02', vmId: 'vm-02' }), moved)
  assert.equal(
    moved,
    rebuildOutboundSession({
      identity: buildStableSessionSeed('vm-02', opts.clientDiscriminator, 'trimmed current turn'),
      epoch: 10,
    }),
  )
  assert.equal(
    resolveOutboundSessionId('caller-raw', { ...opts, mode: 'passthrough' }),
    uuidFromSeed(UNOFFICIAL_SESSION_SEED + 'caller-raw'),
  )
  assert.equal(resolveOutboundSessionId('keep-me', { ...opts, officialClient: true, mode: 'passthrough' }), 'keep-me')
})

test('rebuild does not reuse a sticky session without a matching VM id', () => {
  const bound = '11111111-1111-4111-8111-111111111111'
  const minted = resolveOutboundSessionId('inbound-A', {
    boundSessionId: bound,
    vmId: 'vm-2',
    epoch: 7,
  })
  assert.notEqual(minted, bound)
  assert.equal(minted, rebuildOutboundSession({ identity: 'inbound-A', epoch: 7 }))
  assert.notEqual(resolveOutboundSessionId('inbound-A', { boundSessionId: bound, boundVmId: 'vm-1', epoch: 7 }), bound)
})

test('session user agent ignores version noise', () => {
  assert.equal(
    normalizeSessionUserAgent('claude-cli/2.1.241 (external, sdk-cli)'),
    normalizeSessionUserAgent('claude-cli/9.9.9 (external, sdk-cli)'),
  )
  assert.equal(normalizeSessionUserAgent('claude-cli/2.1.241 (external, sdk-cli)'), 'claude-cli')
})

test('billing prompt id follows the stable outbound session', () => {
  const body = {
    system: [
      {
        type: 'text',
        text: 'x-anthropic-billing-header: cc_version=2.1.241.abc; cc_entrypoint=sdk-cli; cch=00000; cc_prompt_id=aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa;',
      },
    ],
  }
  const stable = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
  const out = stampBillingPromptId(body, stable, 'first question')
  assert.match(out.system[0].text, new RegExp(`cc_prompt_id=${stable}`))
  assert.equal(body.system[0].text.includes('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'), true)
})

test('resolveInboundIdentity keeps a metadata session_id when no device exists', () => {
  const identity = resolveInboundIdentity({
    inbound: { metadata: { user_id: JSON.stringify({ session_id: 'session-only' }) } },
  })
  assert.deepEqual(identity, { sessionId: 'session-only', deviceId: '', source: 'metadata' })
})

test('resolveInboundIdentity reads explicit device_id from the raw inbound body', () => {
  const identity = resolveInboundIdentity({
    inbound: { device_id: 'device-raw', metadata: { user_id: { session_id: 'session-raw' } } },
    body: {},
  })
  assert.deepEqual(identity, { sessionId: 'session-raw', deviceId: 'device-raw', source: 'explicit-device' })
})

const LONG_TURN = 'please refactor the scheduler module and explain every single change you make'

test('resolveSeatIdentity: session id owns the seat; device id only when there is no session', () => {
  const both = { metadata: { user_id: JSON.stringify({ device_id: 'dev-1', session_id: 'sess-1' }) } }
  const inbound = { ...both, messages: [{ role: 'user', content: LONG_TURN }] }
  assert.deepEqual(resolveSeatIdentity({ inbound, body: inbound }), { key: 'seat:sess:sess-1', source: 'session' })
  const otherSession = {
    metadata: { user_id: JSON.stringify({ device_id: 'dev-1', session_id: 'sess-2' }) },
    messages: [{ role: 'user', content: LONG_TURN }],
  }
  assert.equal(resolveSeatIdentity({ inbound: otherSession, body: otherSession }).key, 'seat:sess:sess-2')
  const explicit = { device_id: 'dev-2', messages: [{ role: 'user', content: LONG_TURN }] }
  assert.equal(resolveSeatIdentity({ inbound: explicit, body: explicit }).key, 'seat:dev:dev-2')
  const header = resolveSeatIdentity({
    inbound: { messages: [{ role: 'user', content: LONG_TURN }] },
    headers: { 'X-Kin-Device-Id': 'dev-3' },
  })
  assert.equal(header.key, 'seat:dev:dev-3')
  const sessionOnly = {
    metadata: { user_id: JSON.stringify({ session_id: 'sess-9' }) },
    messages: [{ role: 'user', content: LONG_TURN }],
  }
  assert.deepEqual(resolveSeatIdentity({ inbound: sessionOnly, body: sessionOnly }), {
    key: 'seat:sess:sess-9',
    source: 'session',
  })
})

test('resolveSeatIdentity: two x-session-id values on one device are two seats', () => {
  const inbound = { device_id: 'dev-1', messages: [{ role: 'user', content: LONG_TURN }] }
  const a = resolveSeatIdentity({ inbound, headers: { 'x-session-id': '01a17519-60b0-7218-9d67-d31c47ceedbc' } })
  const b = resolveSeatIdentity({ inbound, headers: { 'x-session-id': '01b28620-71c1-8329-ae78-e42d58dffecd' } })
  assert.equal(a.source, 'session')
  assert.equal(a.key, 'seat:sess:01a17519-60b0-7218-9d67-d31c47ceedbc')
  assert.equal(b.key, 'seat:sess:01b28620-71c1-8329-ae78-e42d58dffecd')
  assert.notEqual(a.key, b.key)
  assert.notEqual(a.key, 'seat:dev:dev-1')
})

test('resolveSeatIdentity: same IP + UA + first turn hashes to one identity whatever the API key', () => {
  const turn = (extra = []) => ({
    system: [{ type: 'text', text: 'You are a helpful assistant.' }],
    messages: [{ role: 'user', content: LONG_TURN }, ...extra],
  })
  const headers = { 'user-agent': 'my-client/1.2.3', authorization: 'Bearer key-a', 'x-api-key': 'key-a' }
  const first = resolveSeatIdentity({ inbound: turn(), headers, clientIp: '10.0.0.7' })
  assert.equal(first.source, 'fingerprint')
  assert.match(first.key, /^seat:h:[0-9a-f]{64}$/)
  const otherKey = resolveSeatIdentity({
    inbound: turn(),
    headers: { 'user-agent': 'my-client/1.3.0', authorization: 'Bearer key-b', 'x-api-key': 'key-b' },
    clientIp: '10.0.0.7',
  })
  assert.equal(otherKey.key, first.key)
  const laterTurn = resolveSeatIdentity({
    inbound: turn([
      { role: 'assistant', content: 'done' },
      { role: 'user', content: 'next' },
    ]),
    headers,
    clientIp: '10.0.0.7',
  })
  assert.equal(laterTurn.key, first.key)
  const otherIp = resolveSeatIdentity({ inbound: turn(), headers, clientIp: '10.0.0.8' })
  assert.notEqual(otherIp.key, first.key)
  const otherContent = resolveSeatIdentity({
    inbound: { ...turn(), messages: [{ role: 'user', content: `${LONG_TURN} differently` }] },
    headers,
    clientIp: '10.0.0.7',
  })
  assert.notEqual(otherContent.key, first.key)
})

test('resolveSeatIdentity: cache_control ephemeral content outranks the client fingerprint', () => {
  const inbound = {
    system: [{ type: 'text', text: 'cached system prompt', cache_control: { type: 'ephemeral' } }],
    messages: [{ role: 'user', content: LONG_TURN }],
  }
  const a = resolveSeatIdentity({ inbound, headers: { 'user-agent': 'a/1' }, clientIp: '1.1.1.1' })
  const b = resolveSeatIdentity({ inbound, headers: { 'user-agent': 'b/1' }, clientIp: '2.2.2.2' })
  assert.equal(a.source, 'cache')
  assert.equal(a.key, b.key)
})

test('resolveSeatIdentity: a short one-shot probe takes no seat', () => {
  const probe = { max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }
  assert.deepEqual(resolveSeatIdentity({ inbound: probe, clientIp: '10.0.0.7' }), { key: null, source: 'probe' })
})

test('resolveOutboundSessionId enforces sameVm && sameAccount, slotSwitched passthrough isolation, and strictPassthrough bypass', () => {
  const caller = '11111111-1111-4111-8111-111111111111'
  const bound = '22222222-2222-4222-8222-222222222222'

  // Same VM + same account reuses boundSessionId
  assert.equal(
    resolveOutboundSessionId(caller, {
      mode: 'rebuild',
      boundSessionId: bound,
      boundVmId: 'vm-1',
      vmId: 'vm-1',
      boundAccountId: 'acct-1',
      accountId: 'acct-1',
    }),
    bound,
  )

  // Same VM + DIFFERENT account (credential swap on slot) MUST NOT reuse boundSessionId
  const swapped = resolveOutboundSessionId(caller, {
    mode: 'rebuild',
    boundSessionId: bound,
    boundVmId: 'vm-1',
    vmId: 'vm-1',
    boundAccountId: 'acct-1',
    accountId: 'acct-2',
    epoch: 'swap-1',
  })
  assert.notEqual(swapped, bound)
  assert.notEqual(swapped, caller)

  // slotSwitched in passthrough mode mints fresh isolated session ID
  const switchedPassthrough = resolveOutboundSessionId(caller, {
    mode: 'passthrough',
    officialClient: true,
    accountId: 'acct-2',
    vmId: 'vm-2',
    slotSwitched: true,
    epoch: 'slot:acct-2:vm-2:1',
  })
  assert.notEqual(switchedPassthrough, caller)

  // strictPassthrough: true ALWAYS preserves official caller session verbatim even when slotSwitched or sessionIdSeed is set
  assert.equal(
    resolveOutboundSessionId(caller, {
      mode: 'rebuild',
      officialClient: true,
      strictPassthrough: true,
      slotSwitched: true,
      sessionIdSeed: 'seed-should-be-ignored-under-strict',
      accountId: 'acct-2',
      vmId: 'vm-2',
    }),
    caller,
  )
})

test('derivePurifiedParentSessionId preserves sibling subagent cancel tree while isolating across slots and epochs', () => {
  const parent = '33333333-3333-4333-8333-333333333333'
  const child1 = derivePurifiedParentSessionId(parent, { accountId: 'acct-2', vmId: 'vm-2', parentEpoch: 0 })
  const child2 = derivePurifiedParentSessionId(parent, { accountId: 'acct-2', vmId: 'vm-2', parentEpoch: 0 })
  const otherSlot = derivePurifiedParentSessionId(parent, { accountId: 'acct-3', vmId: 'vm-3', parentEpoch: 0 })
  const bumpedEpoch = derivePurifiedParentSessionId(parent, { accountId: 'acct-2', vmId: 'vm-2', parentEpoch: 1 })

  assert.notEqual(child1, parent)
  assert.equal(child1, child2, 'sibling subagents on same target slot/epoch must share purified parent ID')
  assert.notEqual(child1, otherSlot)
  assert.notEqual(child1, bumpedEpoch)
})

test('purifyMultiProtocolPayloadForAccount & unmapMultiProtocolSseFrame purify all 4 protocols bijectively without fabricating Gemini IDs', () => {
  const seedA = deriveAccountToolIdKey('gemini:acct-a')
  const seedB = deriveAccountToolIdKey('gemini:acct-b')
  const callId = 'call_0aa4dd118a08484aad324cf883bf11fc'
  const tooluId = 'toolu_01AbCdEfGhIjKlMnOpQrStUv'
  const mappedCallB = mapToolUseIdForAccount(seedB, callId)
  const mappedCallA = mapToolUseIdForAccount(seedA, callId)
  const mappedTooluB = mapToolUseIdForAccount(seedB, tooluId)
  assert.notEqual(mappedCallB, callId)
  assert.notEqual(mappedCallB, mappedCallA)
  assert.notEqual(mappedTooluB, tooluId)

  // 1. Gemini protocol: strip signatures, thought parts, empty signature-only parts, session handles; preserve ID-less parts
  const geminiIn = {
    conversation_id: 'cs_old_handle',
    session_id: 'sess_old',
    contents: [
      {
        role: 'model',
        parts: [
          { thought: true, text: 'secret reasoning', thoughtSignature: 'sig-1' },
          { thoughtSignature: 'sig-only' },
          { functionCall: { id: callId, name: 'read_file', args: { p: 'a' } }, thoughtSignature: 'sig-fc' },
          { functionCall: { name: 'idless_tool', args: {} }, thought_signature: 'sig-idless' },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { id: callId, name: 'read_file', response: { ok: true } } },
          { functionResponse: { name: 'idless_tool', response: { ok: true } } },
        ],
      },
    ],
  }
  const geminiSnapshot = JSON.stringify(geminiIn)
  const geminiOut = purifyMultiProtocolPayloadForAccount('gemini', geminiIn, {
    toolIdSeed: seedB,
    stripThoughtSignatures: true,
    stripSessionHandles: true,
  })
  assert.equal(JSON.stringify(geminiIn), geminiSnapshot, 'input body must not be mutated (COW)')
  assert.equal(geminiOut.conversation_id, undefined)
  assert.equal(geminiOut.session_id, undefined)
  assert.equal(geminiOut.contents[0].parts.length, 2, 'thought and signature-only parts must be dropped')
  assert.equal(geminiOut.contents[0].parts[0].thoughtSignature, undefined)
  assert.equal(geminiOut.contents[0].parts[0].functionCall.id, mappedCallB)
  assert.equal(geminiOut.contents[0].parts[1].thought_signature, undefined)
  assert.equal(
    'id' in geminiOut.contents[0].parts[1].functionCall,
    false,
    'ID-less Gemini functionCall must stay strictly ID-less',
  )
  assert.equal(geminiOut.contents[1].parts[0].functionResponse.id, mappedCallB)
  assert.equal(
    'id' in geminiOut.contents[1].parts[1].functionResponse,
    false,
    'ID-less Gemini functionResponse must stay strictly ID-less',
  )

  const geminiFrame = `data: ${JSON.stringify({
    candidates: [
      { content: { role: 'model', parts: [{ functionCall: { id: mappedCallB, name: 'read_file', args: {} } }] } },
    ],
  })}\n\n`
  const unmappedGeminiFrame = unmapMultiProtocolSseFrame(geminiFrame, 'gemini', seedB)
  assert.ok(unmappedGeminiFrame.includes(callId), 'Gemini SSE tool call ID must unmap back to client space')
  assert.equal(unmappedGeminiFrame.includes(mappedCallB), false)

  // 2. Anthropic protocol: strip thinking/redacted_thinking blocks, map tool_use/tool_result
  const anthIn = {
    conversationId: 'conv_old',
    messages: [
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'hmm', signature: 'anth-sig' },
          { type: 'redacted_thinking', data: 'abc' },
          { type: 'tool_use', id: tooluId, name: 'bash', input: {} },
        ],
      },
      {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: tooluId, content: 'done' }],
      },
    ],
  }
  const anthOut = purifyMultiProtocolPayloadForAccount('anthropic', anthIn, {
    toolIdSeed: seedB,
    stripThoughtSignatures: true,
    stripSessionHandles: true,
  })
  assert.equal(anthOut.conversationId, undefined)
  assert.equal(anthOut.messages[0].content.length, 1)
  assert.equal(anthOut.messages[0].content[0].id, mappedTooluB)
  assert.equal(anthOut.messages[1].content[0].tool_use_id, mappedTooluB)
  const anthFrame = `event: content_block_start\ndata: ${JSON.stringify({
    type: 'content_block_start',
    index: 0,
    content_block: { type: 'tool_use', id: mappedTooluB, name: 'bash', input: {} },
  })}\n\n`
  assert.ok(unmapMultiProtocolSseFrame(anthFrame, 'anthropic', seedB).includes(tooluId))

  // 3. OpenAI Chat protocol: strip reasoning_details / thoughtSignature, map tool_calls & tool_call_id
  const chatIn = {
    prompt_cache_key: 'stale-key',
    messages: [
      {
        role: 'assistant',
        reasoning_details: [{ type: 'encrypted', data: 'x' }],
        thoughtSignature: 'chat-sig',
        tool_calls: [{ id: callId, type: 'function', function: { name: 'ls', arguments: '{}' } }],
      },
      { role: 'tool', tool_call_id: callId, content: 'ok' },
    ],
  }
  const chatOut = purifyMultiProtocolPayloadForAccount('openai-chat', chatIn, {
    toolIdSeed: seedB,
    stripThoughtSignatures: true,
    stripSessionHandles: true,
  })
  assert.equal(chatOut.prompt_cache_key, undefined)
  assert.equal(chatOut.messages[0].reasoning_details, undefined)
  assert.equal(chatOut.messages[0].thoughtSignature, undefined)
  assert.equal(chatOut.messages[0].tool_calls[0].id, mappedCallB)
  assert.equal(chatOut.messages[1].tool_call_id, mappedCallB)
  const chatFrame = `data: ${JSON.stringify({
    choices: [{ delta: { tool_calls: [{ index: 0, id: mappedCallB, type: 'function', function: { name: 'ls' } }] } }],
  })}\n\n`
  assert.ok(unmapMultiProtocolSseFrame(chatFrame, 'openai-chat', seedB).includes(callId))

  // 4. OpenAI Responses protocol: strip previous_response_id, reasoning.encrypted_content, rs_* id; map call_id
  const respIn = {
    previous_response_id: 'resp_prev_acct_a',
    thread_id: 'thr_old',
    input: [
      {
        type: 'reasoning',
        id: 'rs_acct_a_1',
        encrypted_content: 'enc-blob',
        summary: [{ type: 'summary_text', text: 's' }],
      },
      { type: 'function_call', call_id: callId, name: 'ls', arguments: '{}' },
      { type: 'function_call_output', call_id: callId, output: 'ok' },
    ],
  }
  const respOut = purifyMultiProtocolPayloadForAccount('openai-responses', respIn, {
    toolIdSeed: seedB,
    stripThoughtSignatures: true,
    stripPreviousResponseId: true,
    stripSessionHandles: true,
  })
  assert.equal(respOut.previous_response_id, undefined)
  assert.equal(respOut.thread_id, undefined)
  assert.equal(respOut.input[0].encrypted_content, undefined)
  assert.equal(respOut.input[0].id, undefined)
  assert.equal(respOut.input[1].call_id, mappedCallB)
  assert.equal(respOut.input[2].call_id, mappedCallB)
  const respFrame = `event: response.output_item.added\ndata: ${JSON.stringify({
    type: 'response.output_item.added',
    item: { type: 'function_call', call_id: mappedCallB, name: 'ls', arguments: '{}' },
  })}\n\n`
  assert.ok(unmapMultiProtocolSseFrame(respFrame, 'openai-responses', seedB).includes(callId))
})

test('hasForeignMultiProtocolToolIds detects cross-account tool ownership across all 4 protocols', () => {
  const tracker = createToolIdOwnerTracker({ maxEntries: 64 })
  const callA = 'call_0aa4dd118a08484aad324cf883bf11fc'
  const tooluA = 'toolu_01AbCdEfGhIjKlMnOpQrStUv'
  tracker.recordId(callA, 'env-a')
  tracker.recordId(tooluA, 'env-a')

  assert.equal(
    hasForeignMultiProtocolToolIds(
      { contents: [{ role: 'model', parts: [{ functionCall: { id: callA, name: 'f' } }] }] },
      'env-b',
      tracker,
    ),
    true,
  )
  assert.equal(
    hasForeignMultiProtocolToolIds(
      { contents: [{ role: 'model', parts: [{ functionCall: { id: callA, name: 'f' } }] }] },
      'env-a',
      tracker,
    ),
    false,
  )
  assert.equal(
    hasForeignMultiProtocolToolIds(
      { messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: tooluA }] }] },
      'env-b',
      tracker,
    ),
    true,
  )
  assert.equal(
    hasForeignMultiProtocolToolIds({ messages: [{ role: 'tool', tool_call_id: callA }] }, 'env-b', tracker),
    true,
  )
  assert.equal(
    hasForeignMultiProtocolToolIds(
      { input: [{ type: 'function_call_output', call_id: callA, output: 'ok' }] },
      'env-b',
      tracker,
    ),
    true,
  )
  assert.equal(
    hasForeignMultiProtocolToolIds(
      { contents: [{ role: 'model', parts: [{ functionCall: { name: 'idless' } }] }] },
      'env-b',
      tracker,
    ),
    false,
  )
})

test('extractCallerSession & resolveSchedulerIdentity honor client_metadata keys, wsChainSessionId, and isResponsesWs', () => {
  assert.equal(
    extractCallerSession({
      inbound: { client_metadata: { session_id: 'sess-from-cm' } },
      body: {},
      headers: {},
    }),
    'sess-from-cm',
  )
  assert.equal(
    extractCallerSession({
      inbound: { stream: false },
      body: { client_metadata: { thread_id: 'thread-from-cm' } },
      headers: {},
    }),
    'thread-from-cm',
  )

  const cmIdent = resolveSchedulerIdentity({
    inbound: { client_metadata: { session_id: 'sess-cm-ident' }, input: [] },
    headers: {},
  })
  assert.equal(cmIdent.sessionId, 'sess-cm-ident')
  assert.equal(cmIdent.sessionSource, 'explicit')
  assert.equal(cmIdent.generated, false)

  const wsWarmupIdent = resolveSchedulerIdentity({
    inbound: { generate: false, input: [] },
    headers: {},
    wsChainSessionId: 'ws-chain-uuid-1',
    isResponsesWs: true,
  })
  assert.equal(wsWarmupIdent.sessionId, 'ws-chain-uuid-1')
  assert.equal(wsWarmupIdent.sessionSource, 'explicit')
  assert.equal(wsWarmupIdent.generated, false)
  assert.equal(wsWarmupIdent.isEphemeralProbe, false)

  const wsShortProbeIdent = resolveSchedulerIdentity({
    inbound: { input: [{ role: 'user', content: [{ type: 'input_text', text: 'hi' }] }] },
    headers: {},
    wsChainSessionId: 'ws-chain-uuid-2',
    isResponsesWs: true,
  })
  assert.equal(wsShortProbeIdent.sessionId, 'ws-chain-uuid-2')
  assert.equal(wsShortProbeIdent.isEphemeralProbe, false)
})

test('isSystemReminderOnly and resolveSchedulerIdentity strip CC 2.1.337+ hex-ID <system-reminder> blocks with strict ID pairing', () => {
  // Nested bare <system-reminder> inside hex-ID reminder must close only on matching hex-ID closer.
  const hexNested =
    '<system-reminder id="0123456789abcdef0123">Today is 2026-12-08\n<system-reminder>nested</system-reminder> trailing context</system-reminder id="0123456789abcdef0123">'
  // Case-insensitive hex-ID match (16..32 hex chars).
  const hexMixedCase =
    '<system-reminder id="FEDCBA9876543210FEDC">Updated turn 2 git status</system-reminder id="fedcba9876543210fedc">'

  assert.equal(isSystemReminderOnly(hexNested), true)
  assert.equal(isSystemReminderOnly(`${hexNested}\n${hexMixedCase}`), true)
  assert.equal(isSystemReminderOnly(`${hexNested}\nActual user prompt`), false)

  // Single-rule counterexamples: mismatched hex-ID closer, bare closer for hex opener, or hex closer for bare opener must NOT strip.
  assert.equal(
    isSystemReminderOnly(
      '<system-reminder id="0123456789abcdef0123">payload</system-reminder id="fedcba9876543210fedc">',
    ),
    false,
  )
  assert.equal(isSystemReminderOnly('<system-reminder id="0123456789abcdef0123">payload</system-reminder>'), false)
  assert.equal(isSystemReminderOnly('<system-reminder>payload</system-reminder id="0123456789abcdef0123">'), false)

  assert.equal(firstUserIdentityText([hexNested, 'Refactor connection pool']), 'Refactor connection pool')

  const turn1 = {
    model: 'claude-sonnet-4-6',
    tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: hexNested },
          { type: 'text', text: 'Investigate the pool timeout' },
        ],
      },
    ],
  }
  const turn2 = {
    model: 'claude-sonnet-4-6',
    tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: hexMixedCase },
          { type: 'text', text: 'Investigate the pool timeout' },
        ],
      },
      { role: 'assistant', content: 'Checking...' },
      { role: 'user', content: 'Any update?' },
    ],
  }

  assert.deepEqual(extractFirstUserAnchor(turn1), { isMultiTurn: false, anchor: 'Investigate the pool timeout' })
  assert.deepEqual(extractFirstUserAnchor(turn2), { isMultiTurn: true, anchor: 'Investigate the pool timeout' })

  const id1 = resolveSchedulerIdentity({
    inbound: turn1,
    poolId: 'pool-main',
    apiKeyId: 'ak-1',
    headers: { 'x-machine-id': 'mach-1' },
  })
  const id2 = resolveSchedulerIdentity({
    inbound: turn2,
    poolId: 'pool-main',
    apiKeyId: 'ak-1',
    headers: { 'x-machine-id': 'mach-1' },
  })
  assert.equal(id1.sessionId, id2.sessionId)
  assert.equal(id1.sessionSource, 'derived_first_turn')
  assert.equal(id2.sessionSource, 'derived_multi_turn')
})
