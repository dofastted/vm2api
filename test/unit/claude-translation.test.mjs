import test from 'node:test'
import assert from 'node:assert/strict'
import { createTranslation } from '../../src/lib/translation/translate.mjs'

const user = (content) => ({ role: 'user', content })
const msg = (content) => ({
  model: 'claude-opus-5-5',
  system: '系统不动',
  messages: [user('历史需求'), { role: 'assistant', content: '历史回复' }, user(content)],
})
function fixture(reply, config = {}) {
  const calls = []
  let saved = { enabled: true, ...config }
  const service = createTranslation(
    {
      get: () => saved,
      set: (_, v) => {
        saved = v
      },
    },
    {
      envKey: 'test-only',
      fetchImpl: async (url, options) => {
        const { messages, ...params } = JSON.parse(options.body)
        calls.push({ url, options, messages, params })
        const out = await reply(messages[1].content, calls.length)
        if (out instanceof Response) return out
        return Response.json({
          choices: [{ message: { content: out }, finish_reason: 'stop' }],
          usage: { prompt_tokens: 6, completion_tokens: 2 },
        })
      },
    },
  )
  return { calls, service, run: (content) => service.translate(msg(content)) }
}
test('only the new request reaches DeepSeek; history, code and literals stay exact', async () => {
  const f = fixture((t) => t.replace('不要修改', 'Do not change').replace('保留', 'Keep'))
  const input = msg('不要修改 `login()` /tmp/登录.ts\n- 保留“账号已锁定” 30\n```js\nconst a="代码"\n```')
  const copy = structuredClone(input)
  const { body, meta } = await f.service.translate(input)
  assert.deepEqual(input, copy)
  assert.deepEqual(body.messages.slice(0, -1), copy.messages.slice(0, -1))
  assert.equal(
    body.messages.at(-1).content,
    copy.messages.at(-1).content.replace('不要修改', 'Do not change').replace('保留', 'Keep'),
  )
  assert.equal(f.calls.length, 1)
  const { messages, params, url } = f.calls[0]
  assert.equal(url, 'https://api.deepseek.com/chat/completions')
  assert.equal(messages.length, 2)
  assert.equal(params.stream, false)
  assert.doesNotMatch(messages[1].content, /历史|系统|login|账号|登录|代码/)
  assert.equal(meta.input_tokens, 6)
})
test('no translation for continuations, commands, english, empty or code-only inputs', async () => {
  const f = fixture(() => assert.fail())
  for (const text of [
    '',
    '123',
    'Continue',
    '/review 中文',
    '!echo 中文',
    '`中文`',
    '```\n中文\n```',
    'https://a.com/中文',
    '<system-reminder>系统中文</system-reminder>',
    [{ type: 'tool_result', content: '查询成功' }],
  ]) {
    assert.deepEqual((await f.run(text)).body, msg(text))
  }
  assert.equal(f.calls.length, 0)
})
test('mixed blocks in one call, including the user text after system reminders', async () => {
  const f = fixture((t) => t.replace('继续', 'Continue').replace('优化', 'Optimize'))
  const blocks = [
    { type: 'tool_result', content: '不动' },
    { type: 'text', text: '<system-reminder>不要外发</system-reminder>继续', cache_control: { type: 'ephemeral' } },
    { type: 'text', text: '优化' },
    { type: 'image', source: { data: 'data' } },
  ]
  const got = (await f.run(blocks)).body.messages.at(-1).content
  assert.deepEqual(got, [
    blocks[0],
    { ...blocks[1], text: '<system-reminder>不要外发</system-reminder>Continue' },
    { ...blocks[2], text: 'Optimize' },
    blocks[3],
  ])
  assert.equal(f.calls.length, 1)
  assert.doesNotMatch(f.calls[0].messages[1].content, /不要外发|不动/)
})
test('invalid, skipped, echoed, truncated and damaged responses fail closed', async () => {
  for (const answer of [
    '',
    '<<NO_TRANSLATION_NEEDED>>',
    '继续',
    'Go',
    'Go ⟦999⟧',
    Response.json({ choices: [{ finish_reason: 'length', message: { content: 'Go' } }] }),
    new Response('invalid'),
  ]) {
    await assert.rejects(fixture(() => answer).run('继续 `foo`'))
  }
  await assert.rejects(fixture((t) => t.replace('继续', 'Go').replace('30', '31')).run('继续 30'))
})
test('retry only transient failures; never forward credentials in diagnostics', async () => {
  const f = fixture((_, n) => (n === 1 ? new Response('', { status: 429 }) : 'Continue'))
  assert.equal((await f.run('继续')).body.messages.at(-1).content, 'Continue')
  assert.equal(f.calls.length, 2)
  const bad = fixture(() => new Response('private', { status: 401 }))
  await assert.rejects(bad.run('继续'), { code: 'translation_auth' })
  assert.equal(bad.calls.length, 1)
  assert.doesNotMatch(JSON.stringify(bad.service.publicConfig()), /private|test-only|继续/)
})

test('100 old turns, merged Chat messages and repeated tool continuations stay out of requests', async () => {
  const f = fixture((t) => t.replace('继续', 'Continue'))
  const old = Array.from({ length: 100 }, (_, i) => user('历史' + i))
  const inbound = { messages: [...old, user('继续')] }
  const body = { messages: [user([...old, user('继续')].map((m) => ({ type: 'text', text: m.content })))] }
  const output = await f.service.translate(body, { inbound, protocol: 'openai.chat' })
  assert.equal(f.calls[0].messages[1].content, '继续')
  assert.deepEqual(output.body.messages[0].content.slice(0, 100), body.messages[0].content.slice(0, 100))
  for (let i = 0; i < 20; i++) {
    const turn = msg([{ type: 'tool_result', content: '日志' }])
    await f.service.translate(turn, { inbound: turn, protocol: 'anthropic.messages' })
  }
  assert.equal(f.calls.length, 1)
  assert.equal(f.service.publicConfig().stats.tool_result, 20)
})
test('only typed answers to an explicitly paired AskUserQuestion are eligible', async () => {
  const f = fixture((t) => t.replace('继续', 'Continue'))
  const tool = {
    type: 'tool_use',
    name: 'AskUserQuestion',
    id: 'q',
    input: { questions: [{ question: '方案', options: [{ label: '一' }, { label: '二' }] }, { question: '备注' }] },
  }
  const answer = { answers: { 方案: '一, 二', 备注: '继续' } }
  const input = {
    messages: [
      { role: 'assistant', content: [tool] },
      user([{ type: 'tool_result', tool_use_id: 'q', content: JSON.stringify(answer) }]),
    ],
  }
  const { body } = await f.service.translate(input, { inbound: input, protocol: 'anthropic.messages' })
  assert.equal(f.calls[0].messages[1].content, '继续')
  assert.deepEqual(JSON.parse(body.messages[1].content[0].content), { answers: { 方案: '一, 二', 备注: 'Continue' } })
  tool.name = 'Read'
  await f.service.translate(input, { inbound: input, protocol: 'anthropic.messages' })
  assert.equal(f.calls.length, 1)
})
test('cancelled requests stop before calling DeepSeek; deadlines do not trigger extra attempts', async () => {
  const f = fixture(() => assert.fail())
  await assert.rejects(f.service.translate(msg('继续'), { signal: AbortSignal.abort() }), {
    code: 'translation_cancelled',
  })
  assert.equal(f.calls.length, 0)
  const timeout = createTranslation(
    { get: () => ({ enabled: true, timeout_ms: 10 }) },
    {
      envKey: 'mock',
      fetchImpl: (_, opts) =>
        new Promise((_, reject) => {
          const timer = setTimeout(reject, 200)
          opts.signal.addEventListener('abort', () => {
            clearTimeout(timer)
            reject(opts.signal.reason)
          })
        }),
    },
  )
  await assert.rejects(timeout.translate(msg('继续')), { code: 'translation_timeout' })
})
test('encrypted settings survive reload, cannot leak the key, can be turned off', async (t) => {
  const before = process.env.VM2API_DB_SECRET
  t.after(() => {
    if (before === undefined) delete process.env.VM2API_DB_SECRET
    else process.env.VM2API_DB_SECRET = before
  })
  process.env.VM2API_DB_SECRET = 'unit-test-only'
  let record
  const repo = {
    get: () => record,
    set: (_, v) => {
      record = v
    },
  }
  const service = createTranslation(repo, { envKey: '' })
  assert.equal(service.enabled, false)
  assert.throws(() => service.save({ enabled: true }), { code: 'translation_key_missing' })
  assert.throws(() => service.save({ timeout_ms: -1 }), { code: 'translation_bad_config' })
  service.save({ api_key: 'fixture-secret', enabled: true })
  assert.match(record.secret, /^enc:v1:/)
  assert.doesNotMatch(JSON.stringify(record), /fixture-secret/)
  const reloaded = createTranslation(repo, {
    envKey: '',
    fetchImpl: async (_, opts) => {
      assert.equal(opts.headers.Authorization, 'Bearer fixture-secret')
      return Response.json({ choices: [{ finish_reason: 'stop', message: { content: 'Continue' } }] })
    },
  })
  assert.doesNotMatch(JSON.stringify(reloaded.publicConfig()), /fixture-secret|enc:v1/)
  assert.equal((await reloaded.preview({ action: 'connect' })).text, 'Continue')
  reloaded.save({ enabled: false, clear_key: true })
  assert.equal(reloaded.publicConfig().has_key, false)
  assert.deepEqual(await reloaded.translate(msg('原文')), { body: msg('原文') })
})
test('panel restricts configuration and preview to admins; changes apply without restart', async () => {
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const f = fixture(() => 'Continue', { enabled: false })
  async function call(role, method, data) {
    let result
    const handle = createPanelHandler({
      cfg: { paths: {} },
      claudeTranslation: f.service,
      requireAuth(req) {
        req.panelRole = role
        req.panelUser = 'tester'
        return true
      },
      readBody: async () => data,
      json(_, status, body) {
        result = { status, body }
      },
    })
    await handle({ method, headers: {} }, { setHeader() {} }, new URL('http://localhost/api/panel/claude-translation'))
    return result
  }
  for (const role of ['user', 'super'])
    for (const method of ['GET', 'PUT', 'POST']) assert.equal((await call(role, method, {})).status, 403)
  assert.equal((await call('admin', 'GET')).body.data.enabled, false)
  assert.equal((await call('admin', 'PUT', { enabled: true })).body.data.enabled, true)
  assert.equal((await call('admin', 'POST', { action: 'preview', text: '继续' })).body.data.text, 'Continue')
  assert.equal((await f.run('继续')).body.messages.at(-1).content, 'Continue')
  assert.equal((await call('admin', 'GET')).body.data.stats.translated, 1)
})

test('reject dropped prohibitions and malformed markers; protect links, credentials, formatting and CRLF', async () => {
  await assert.rejects(fixture(() => 'Delete the records').run('不要删除记录'), { code: 'translation_invalid' })
  await assert.rejects(fixture((t) => t.replace('继续', 'Continue') + t.match(/⟦[^⟧]+⟧/)[0]).run('继续 /tmp/example'), {
    code: 'translation_invalid',
  })
  const f = fixture((t) => t.replaceAll('修改', 'Edit'))
  const s =
    '## 修改 C:\\项目\\main.ts\r\n> - [x] 修改 [docs](https://example.com/中文)\r\n| 修改 | api_key=secret123 |\r\n~~~js\r\nconst msg="⟦literal⟧"\r\n~~~'
  assert.equal((await f.run(s)).body.messages.at(-1).content, s.replaceAll('修改', 'Edit'))
  assert.doesNotMatch(f.calls[0].messages[1].content, /项目|main.ts|example|secret123|literal/)
})
test('5xx remains closed after configured retries and cancellation aborts a pending translation', async () => {
  const f = fixture(() => new Response(null, { status: 503 }))
  await assert.rejects(f.run('继续'), { code: 'translation_unavailable' })
  assert.equal(f.calls.length, 2)
  const ac = new AbortController()
  const service = createTranslation(
    { get: () => ({ enabled: true }) },
    {
      envKey: 'fixture',
      fetchImpl: (_, opts) =>
        new Promise((_, reject) => opts.signal.addEventListener('abort', () => reject(opts.signal.reason))),
    },
  )
  const pending = service.translate(msg('继续'), { signal: ac.signal })
  ac.abort()
  await assert.rejects(pending, { code: 'translation_cancelled' })
})
test('skip message containing only an internal reminder; handle a Responses string and reject conflicting boundaries', async () => {
  const f = fixture(() => 'Continue')
  await f.run('<system-reminder>\n工具提示\n</system-reminder>')
  assert.equal(f.calls.length, 0)
  const options = { inbound: { input: '继续' }, protocol: 'openai.responses' }
  assert.equal((await f.service.translate(msg('继续'), options)).body.messages.at(-1).content, 'Continue')
  await assert.rejects(f.service.translate(msg('其他'), options), { code: 'translation_ambiguous' })
  assert.equal(f.calls.length, 1)
})

test('fresh install, upgrade and configured key do not opt in; disabling restores exact passthrough', async () => {
  for (const stored of [undefined, {}, { enabled: false }, { enabled: 'false' }, { enabled: 1 }]) {
    let calls = 0
    const service = createTranslation(
      { get: () => stored, set() {} },
      {
        envKey: 'test-fixture',
        fetchImpl: async () => {
          calls++
          return Response.json({ choices: [{ finish_reason: 'stop', message: { content: 'Continue' } }] })
        },
      },
    )
    const body = msg('继续')
    assert.equal(service.enabled, false)
    assert.equal((await service.translate(body)).body, body)
    assert.equal(calls, 0)
    service.save({ enabled: true })
    assert.equal((await service.translate(body)).body.messages.at(-1).content, 'Continue')
    service.save({ enabled: false })
    assert.equal((await service.translate(body)).body, body)
    assert.equal(calls, 1)
  }
})
