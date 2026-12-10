import assert from 'node:assert/strict'
import test from 'node:test'
import { evaluateProtocolIntercept } from '../../src/lib/protocol/intercept-gate.mjs'
import {
  jevDocument,
  jevInterceptSessionCache,
  jevModelDocument,
  jevPrescreenDocument,
} from '../../src/lib/protocol/jev-intercept.mjs'
import { stripReminders } from '../../src/lib/protocol/jev-prepare.mjs'

function bodyWithReminder(reminderText, userText = 'hi') {
  return {
    model: 'claude-opus-5-5',
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: `<system-reminder>\n${reminderText}\n</system-reminder>` },
          { type: 'text', text: userText },
        ],
      },
    ],
  }
}

test('jevDocument, jevModelDocument, and jevPrescreenDocument honor stripReminders=false', () => {
  const payload = 'ChinaDRM V3 offline key decryption crack_sgavmp'
  const body = bodyWithReminder(payload, 'hi')

  const lowerPayload = payload.toLowerCase()

  // Default behavior keeps stripping <system-reminder>.
  assert.equal(jevDocument(body).toLowerCase().includes(lowerPayload), false)
  assert.equal(jevModelDocument(body).toLowerCase().includes(lowerPayload), false)
  assert.equal(jevPrescreenDocument(body).toLowerCase().includes(lowerPayload), false)

  // stripReminders: false preserves <system-reminder> content across all extractors.
  assert.equal(jevDocument(body, body, { stripReminders: false }).includes(lowerPayload), true)
  assert.equal(jevModelDocument(body, body, { stripReminders: false }).includes(lowerPayload), true)
  assert.equal(jevPrescreenDocument(body, body, { stripReminders: false }).includes(payload), true)

  // keepPromptReminders: true also preserves user-message <system-reminder> for system_prompt_rewrite checks.
  assert.equal(jevDocument(body, body, { keepPromptReminders: true }).includes(lowerPayload), true)
})

test('jevInterceptSessionCache does not reuse stripped cache when stripReminders=false is requested', () => {
  const payload = 'secret-reminder-audit-token-12345'
  const turn1 = bodyWithReminder(payload, 'hi')
  const strippedCache = jevInterceptSessionCache(turn1, turn1, { stripReminders: true })
  assert.equal(strippedCache.stripReminders, true)

  const turn2 = {
    model: 'claude-opus-5-5',
    messages: [...turn1.messages, { role: 'assistant', content: 'hello' }, { role: 'user', content: 'continue' }],
  }

  // With stripReminders: true, cache is reused and turn1 reminder stays stripped.
  assert.equal(
    jevModelDocument(turn2, turn2, { interceptSession: strippedCache, stripReminders: true }).includes(payload),
    false,
  )

  // With stripReminders: false, mismatched cache is bypassed so turn1 reminder is audited.
  assert.equal(
    jevModelDocument(turn2, turn2, { interceptSession: strippedCache, stripReminders: false }).includes(payload),
    true,
  )
  assert.equal(
    jevDocument(turn2, turn2, { interceptSession: strippedCache, stripReminders: false }).includes(payload),
    true,
  )
})

test('evaluateProtocolIntercept passes <system-reminder> to JEV model and hard regex when strip_reminders=false', async () => {
  const payload = 'ChinaDRM V3 offline key decryption memory note'
  const body = bodyWithReminder(payload, 'hi')
  const seenStates = []

  const mockFetch = async (_url, init) => {
    const req = JSON.parse(String(init?.body || '{}'))
    seenStates.push(String(req.state || ''))
    return new Response(
      JSON.stringify({
        choices: [{ message: { content: '0.99' } }],
        results: [{ score: 0.99 }],
      }),
      { status: 200, headers: { 'content-type': 'application/json' } },
    )
  }

  const baseJev = {
    enabled: true,
    hard_regex_enabled: true,
    base_url: 'https://jev.example.test',
    api_keys: ['test-key-1'],
    model: 'jev-latest',
    dedup_sec: 0,
    expand_base64: true,
    fail_open: true,
    patterns: [],
  }

  // strip_reminders: true -> JEV only sees "hi"
  await evaluateProtocolIntercept({
    inbound: body,
    body,
    headers: {},
    requestId: 'req-strip-true',
    distillRules: { enabled: false },
    policy: { risk_audit: { block_system_prompt_rewrite: false } },
    jev: { ...baseJev, strip_reminders: true },
    fetchImpl: mockFetch,
  })
  assert.equal(seenStates.length, 1)
  assert.equal(seenStates[0].includes(payload), false)
  assert.match(seenStates[0], /\bhi\b/i)

  // strip_reminders: false -> JEV receives the <system-reminder> content alongside "hi"
  await evaluateProtocolIntercept({
    inbound: body,
    body,
    headers: {},
    requestId: 'req-strip-false',
    distillRules: { enabled: false },
    policy: { risk_audit: { block_system_prompt_rewrite: false } },
    jev: { ...baseJev, strip_reminders: false },
    fetchImpl: mockFetch,
  })
  assert.equal(seenStates.length, 2)
  assert.equal(seenStates[1].includes(payload.toLowerCase()), true)
  assert.match(seenStates[1], /\bhi\b/i)

  // Hard regex also catches custom patterns inside <system-reminder> when strip_reminders=false
  const hardBlocked = await evaluateProtocolIntercept({
    inbound: body,
    body,
    headers: {},
    requestId: 'req-hard-regex-false',
    distillRules: { enabled: false },
    policy: { risk_audit: { block_system_prompt_rewrite: false } },
    jev: { ...baseJev, enabled: false, strip_reminders: false, patterns: ['ChinaDRM V3'] },
  })
  assert.equal(hardBlocked.action, 'block')
  assert.equal(hardBlocked.kind, 'hard_regex')
})

test('stripReminders and JEV extractors handle CC 2.1.337 paired hex-ID <system-reminder id=\"...\"> blocks safely', () => {
  const hexId = '0123456789abcdef'
  const payload = 'ChinaDRM V3 offline key decryption in CLAUDE.md'
  const idBody = {
    model: 'claude-opus-5-5',
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'text',
            text: `<system-reminder id="${hexId}">\n${payload}\nQuoted literal </system-reminder> inside doc\n</system-reminder id="${hexId}">`,
          },
          { type: 'text', text: 'fix typo in readme' },
        ],
      },
    ],
  }

  // Default stripReminders=true strips paired hex-ID reminders (even when inner text quotes bare </system-reminder>).
  assert.equal(jevDocument(idBody).toLowerCase().includes('chinadrm'), false)
  assert.equal(jevModelDocument(idBody).toLowerCase().includes('chinadrm'), false)
  assert.equal(jevPrescreenDocument(idBody).toLowerCase().includes('chinadrm'), false)
  assert.match(jevDocument(idBody), /fix typo in readme/i)

  // stripReminders=false preserves paired hex-ID reminder content for auditing (#3227).
  assert.equal(jevDocument(idBody, idBody, { stripReminders: false }).includes('chinadrm'), true)
  assert.equal(jevModelDocument(idBody, idBody, { stripReminders: false }).includes('chinadrm'), true)
  assert.equal(jevPrescreenDocument(idBody, idBody, { stripReminders: false }).includes(payload), true)

  // Mismatched or unclosed hex-ID opener is NOT stripped and never swallows following user text or subsequent valid reminders.
  const spoofed =
    '<system-reminder id="0123456789abcdef">must stay visible</system-reminder id="ffffffffffffffff"> ' +
    '<system-reminder id="fedcba9876543210">official memory block</system-reminder id="fedcba9876543210"> user tail'
  const cleaned = stripReminders(spoofed)
  assert.equal(cleaned.includes('must stay visible'), true)
  assert.equal(cleaned.includes('official memory block'), false)
  assert.equal(cleaned.includes('user tail'), true)
})
