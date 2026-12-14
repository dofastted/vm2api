import test from 'node:test'
import assert from 'node:assert/strict'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import { digest, segment, strip } from '../../src/lib/translation/annotation.mjs'

const user = (content) => ({ role: 'user', content })
const msg = (content) => ({
  model: 'claude-opus-5-5',
  system: '系统不动',
  messages: [user('历史需求'), { role: 'assistant', content: '历史回复' }, user(content)],
})
// AbortSignal.timeout timers are unref'd; keep the loop alive while a fetch stalls.
function stall(opts) {
  return new Promise((_, reject) => {
    const keep = setTimeout(reject, 5000)
    opts.signal.addEventListener('abort', () => {
      clearTimeout(keep)
      reject(opts.signal.reason)
    })
  })
}
// A tool-loop follow-up: the current turn is a tool result after a human prompt.
const loop = (prompt) => ({
  messages: [
    { role: 'user', content: prompt },
    { role: 'assistant', content: [{ type: 'tool_use', id: 't1', name: 'Read', input: {} }] },
    { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'done' }] },
  ],
})
function fixture(reply, config = {}, options = {}) {
  const calls = []
  let saved = { enabled: true, on_failure: 'reject', ...config }
  const service = createTranslation(
    {
      get: () => saved,
      set: (_, v) => {
        saved = v
      },
    },
    {
      ...options,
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
test('cancelled requests stop before calling DeepSeek; a stalled attempt is retried once before timing out', async () => {
  const f = fixture(() => assert.fail())
  await assert.rejects(f.service.translate(msg('继续'), { signal: AbortSignal.abort() }), {
    code: 'translation_cancelled',
  })
  assert.equal(f.calls.length, 0)
  let stalls = 0
  const timeout = createTranslation(
    { get: () => ({ enabled: true, timeout_ms: 10, on_failure: 'reject' }) },
    {
      envKey: 'mock',
      fetchImpl: (_, opts) =>
        new Promise((_, reject) => {
          stalls++
          const timer = setTimeout(reject, 200)
          opts.signal.addEventListener('abort', () => {
            clearTimeout(timer)
            reject(opts.signal.reason)
          })
        }),
    },
  )
  await assert.rejects(timeout.translate(msg('继续')), { code: 'translation_timeout' })
  assert.equal(stalls, 2)
})

test('a stall on the first attempt recovers on the retry with a fresh deadline', async () => {
  let n = 0
  const service = createTranslation(
    { get: () => ({ enabled: true, timeout_ms: 500 }) },
    {
      envKey: 'mock',
      fetchImpl: (_, opts) => {
        if (++n === 1) return stall(opts)
        return Response.json({ choices: [{ message: { content: 'Continue' }, finish_reason: 'stop' }], usage: {} })
      },
    },
  )
  const { body, meta } = await service.translate(msg('继续'))
  assert.equal(body.messages.at(-1).content, 'Continue')
  assert.equal(meta.status, 'translated')
  assert.equal(meta.retry_count, 1)
})

test('forward policy sends the original prompt on degradation; operator faults stay closed', async () => {
  const cases = [
    ['timeout', { timeout_ms: 500, max_retries: 0 }, (_, opts) => stall(opts)],
    ['unavailable', {}, () => new Response(null, { status: 503 })],
    ['invalid', {}, () => Response.json({ choices: [{ message: { content: '继续' }, finish_reason: 'stop' }] })],
  ]
  for (const [name, config, fetchImpl] of cases) {
    const service = createTranslation({ get: () => ({ enabled: true, ...config }) }, { envKey: 'mock', fetchImpl })
    const input = msg('继续')
    const copy = structuredClone(input)
    const out = await service.translate(input)
    assert.deepEqual(out.body, copy, name)
    assert.equal(out.meta.status, 'degraded', name)
    assert.match(out.meta.code, /^translation_/, name)
    assert.equal(out.reply, undefined, name)
    assert.equal(service.publicConfig().stats.degraded, 1, name)
    assert.equal(service.publicConfig().stats.failed, 0, name)
  }
  const auth = createTranslation(
    { get: () => ({ enabled: true }) },
    { envKey: 'mock', fetchImpl: () => new Response(null, { status: 401 }) },
  )
  await assert.rejects(auth.translate(msg('继续')), { code: 'translation_auth' })
  const missing = createTranslation({ get: () => ({ enabled: true }) }, { envKey: '', fetchImpl: () => assert.fail() })
  await assert.rejects(missing.translate(msg('继续')), { code: 'translation_key_missing' })
  const cancelled = createTranslation(
    { get: () => ({ enabled: true }) },
    { envKey: 'mock', fetchImpl: () => assert.fail() },
  )
  await assert.rejects(cancelled.translate(msg('继续'), { signal: AbortSignal.abort() }), {
    code: 'translation_cancelled',
  })
})

test('on_failure defaults to forward, validates, and survives reload', async () => {
  const service = createTranslation({ get: () => ({}), set() {} }, { envKey: 'mock' })
  assert.equal(service.publicConfig().on_failure, 'forward')
  assert.throws(() => service.save({ on_failure: 'drop' }), { code: 'translation_bad_config' })
  assert.equal(service.save({ on_failure: 'reject' }).on_failure, 'reject')
  const legacy = createTranslation({ get: () => ({ enabled: true, on_failure: 'bogus' }) }, { envKey: 'mock' })
  assert.equal(legacy.publicConfig().on_failure, 'forward')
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
    { get: () => ({ enabled: true, on_failure: 'reject' }) },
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

test('script conversion uses the pinned IT vocabulary in both directions, without credentials or network', async () => {
  let calls = 0
  let saved = {}
  const repo = {
    get: () => saved,
    set: (_, v) => {
      saved = v
    },
  }
  const service = createTranslation(repo, {
    envKey: '',
    fetchImpl: async () => {
      calls++
    },
  })
  assert.equal(service.publicConfig().mode, 'zh-en')
  assert.equal(service.publicConfig().translate_replies, false)
  assert.throws(() => service.save({ mode: 'typo' }), { code: 'translation_bad_config' })
  assert.throws(() => service.save({ translate_replies: 'true' }), { code: 'translation_bad_config' })
  service.save({ enabled: true, mode: 's2t', translate_replies: true })
  const protectedText = ' 『软件』 ‘信息’ “内存” 「运行时」 `实例` https://example.org/软件 [x](软件)\n~~~\n软件\n~~~'
  const input = msg('软件信息内存运行时抽象类实例' + protectedText)
  const { body, meta, reply } = await service.translate(input)
  assert.deepEqual(body, msg('軟體資訊記憶體執行階段抽象類別實例' + protectedText))
  assert.equal(meta.provider, 'opencc')
  assert.equal((await service.preview({ text: '运行时错误' })).text, '執行階段錯誤')
  assert.throws(() => service.save({ english_fallback: true }), { code: 'translation_key_missing' })
  service.save({ mode: 't2s' })
  assert.equal((await service.preview({ text: '工作階段與協定' })).text, '会话与协议')
  assert.equal(await reply('軟體與「資訊」'), '软件与「信息」')
  assert.equal(await reply('English reply'), 'English reply')
  assert.equal(service.publicConfig().stats.input_tokens, 0)
  assert.equal(calls, 0)
  assert.throws(() => service.save({ mode: 'en-zh' }), { code: 'translation_key_missing' })
})

test('English input translates to Simplified Chinese, replies reverse the saved direction, with guarded fallback', async () => {
  const f = fixture((t) => t.replace('Do not change', '不要修改').replace('继续', 'Continue'), {
    mode: 'en-zh',
    translate_replies: true,
  })
  const { body, reply } = await f.run('Do not change `login()`')
  assert.deepEqual(body, msg('不要修改 `login()`'))
  assert.match(f.calls[0].messages[0].content, /Simplified Chinese/)
  assert.equal(await reply('继续'), 'Continue')
  assert.equal(await reply('Continue'), 'Continue')
  assert.deepEqual((await f.run('继续')).body, msg('继续'))
  assert.equal(f.calls.length, 2)
  const bad = fixture(() => 'Wrong language', { mode: 'en-zh' })
  await assert.rejects(bad.run('Continue'), { code: 'translation_invalid' })
  const failure = fixture(() => new Response('', { status: 401 }), { translate_replies: true })
  assert.equal((await failure.run('Continue')).reply, undefined)
  const request = await failure.service.translate(loop('继续'))
  assert.equal(await request.reply('Ready'), 'Ready')
  assert.equal(failure.service.publicConfig().stats.reply_fallbacks, 1)
  // Reply translation off: replies stay English, but the echo still carries
  // the English prompt so later requests can project the history.
  const echoOnly = (await fixture(() => 'Continue').run('继续')).reply
  assert.equal(echoOnly.append, true)
  assert.equal(strip(echoOnly.echo).echoes[0].text, 'Continue')
  assert.equal(await echoOnly('Ready'), 'Ready')
})

test('script mode sends only unexpected English replies to DeepSeek when separately opted in', async () => {
  const f = fixture(() => '软件信息', { mode: 't2s', translate_replies: true, english_fallback: true })
  const { reply } = await f.run('軟體')
  assert.equal(await reply('软件'), '軟體')
  assert.equal(await reply('Software information'), '軟體資訊')
  assert.equal(f.calls.length, 1)
  assert.equal(f.calls[0].messages[1].content, 'Software information')
  assert.equal(await reply('Software information…'), '軟體資訊')
  assert.equal(f.calls.length, 2)
  const wrong = fixture(() => 'Wrong language', { mode: 's2t', translate_replies: true, english_fallback: true })
  const request = await wrong.run('软件')
  assert.equal(await request.reply('Ready'), 'Ready')
  assert.equal(wrong.service.publicConfig().stats.reply_fallbacks, 1)
})

test('stream protects fragmented Markdown and untouched tool, thinking, citation and interrupted events', async () => {
  const { createReplyStream, translateMessage } = await import('../../src/lib/translation/reply.mjs')
  const f = fixture((t) => (t === '继续' ? 'Continue' : t.replace('Ready', '已就绪')), { translate_replies: true })
  const { reply } = await f.service.translate(loop('继续'))
  assert.equal(reply.append, true)
  assert.equal(reply.echo, '')
  const message = {
    content: [
      { type: 'thinking', thinking: 'Hidden', signature: 'signed' },
      { type: 'tool_use', name: 'Edit', input: { text: 'Tool' } },
      { type: 'text', text: 'Cited', citations: [{}] },
      { type: 'text', text: 'Ready' },
    ],
  }
  const copy = structuredClone(message)
  const result = await translateMessage(message, reply)
  assert.deepEqual(message, copy)
  assert.deepEqual(result.content.slice(0, 3), copy.content.slice(0, 3))
  assert.equal(result.content.at(-1).text, 'Ready' + segment('zh', '已就绪', digest('Ready')))
  assert.equal(strip(result.content.at(-1).text).text, 'Ready')
  const lines = []
  const stream = createReplyStream(reply, null, (line) => lines.push(line))
  const start = 'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}'
  const delta = (text) =>
    'data: ' + JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })
  const stop = 'data: {"type":"content_block_stop","index":0}'
  for (const line of [start, delta('Rea'), delta('dy\n```\nsecret'), delta('Code\n```'), stop]) await stream.push(line)
  const english = 'Ready\n```\nsecretCode\n```'
  const streamed = lines
    .filter((line) => line.startsWith('data:') && JSON.parse(line.slice(6)).type === 'content_block_delta')
    .map((line) => JSON.parse(line.slice(6)).delta.text)
  assert.deepEqual(streamed.slice(0, 3), ['Rea', 'dy\n```\nsecret', 'Code\n```'])
  assert.equal(streamed.join(''), english + segment('zh', '已就绪\n```\nsecretCode\n```', digest(english)))
  assert.equal(strip(streamed.join('')).text, english)
  assert.doesNotMatch(JSON.stringify(f.calls), /secretCode|Hidden|Cited|Tool/)
  const raw = [start, delta('Interrupted'), 'data: {"type":"error"}', start, delta('unfinished')]
  for (const line of raw) await stream.push(line)
  stream.flush()
  assert.deepEqual(
    lines.slice(-raw.length).map((l) => JSON.parse(l.slice(5))),
    raw.map((l) => JSON.parse(l.slice(5))),
  )
  assert.equal(f.calls.length, 2)
})

test('reply conversion has a per-request limit and passes through large streams and cancelled work', async () => {
  const { createReplyStream } = await import('../../src/lib/translation/reply.mjs')
  const f = fixture((t) => (t === '继续' ? 'Continue' : '好的'), { translate_replies: true })
  const { reply } = await f.service.translate(loop('继续'))
  const output = []
  const stream = createReplyStream(reply, null, (line) => output.push(line))
  const block = [
    'event: content_block_start',
    'data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}',
    'data: ' +
      JSON.stringify({
        type: 'content_block_delta',
        index: 1,
        delta: { type: 'text_delta', text: 'a'.repeat(524288) },
      }),
    'data: {"type":"content_block_stop","index":1}',
  ]
  for (const line of block) await stream.push(line)
  assert.deepEqual(output, block)
  assert.equal(await reply('Ready', AbortSignal.abort()), 'Ready')
  assert.equal(f.calls.length, 0)
  for (let i = 0; i < 8; i++) assert.equal(await reply('Ready'), '好的')
  assert.equal(await reply('Ready'), 'Ready')
  assert.equal(f.calls.length, 8)
  const next = await f.service.translate(loop('继续'))
  assert.equal(await next.reply('Ready'), '好的')
  assert.equal(f.calls.length, 9)
})

test('count validator compares the same candidate under both policies, including strict tokens', async () => {
  const cases = [
    [
      '请导出三行订单数据，不要改动源文件。',
      'Export 3 rows of order data. Do not modify the source file.',
      null,
      false,
    ],
    ['导出3行', 'Export three lines', null, false],
    ['导出３行', 'Export 3 rows', null, false],
    ['导出三行', 'Export three lines', null, true],
    ['导出3行', 'Export 3 rows', null, true],
    ['最多重试二十三次', 'Retry at most twenty-three times', null, true],
    ['导出九十九行', 'Export 99 lines', null, false],
    ['保留零个文件', 'Keep zero files', null, true],
    ['导出三行', 'Export five rows', 'value', true],
    ['导出三行', 'Export rows', 'missing', true],
    ['导出三行', 'Export three rows twice and one line', 'added', true],
    ['导出3行', 'Export 5 lines', 'value', false],
    ['保留-3', 'Keep 3', 'sign', true],
    ['导出三行', 'Export one hundred and three rows', 'missing', true],
    ['导出三行', 'Export negative three rows', 'sign', true],
    ['保留3%', 'Keep 3', 'unit', true],
    ['最多重试3次', 'Retry at least 3 times', 'bound', true],
    ['重试三次，超时五秒', 'Retry five times, timeout three seconds', 'value', true],
    ['重试3次，超时3秒', 'Timeout 3 seconds, retry 3 times', 'unit', true],
    ['导出2到3行', 'Export 3 to 2 rows', 'value', false],
    ['导出二到三行', 'Export five to three rows', 'value', true],
    ['导出二到三行', 'Export 2 to 3 rows', null, false],
    ['导出2到3行', 'Export 2 and 3 rows', 'range', true],
    ['导出两行和两行', 'Export two rows', 'missing', true],
    ['编号001', 'ID 1', 'value', false],
    ['保留1e3', 'Keep 1000', 'value', false],
    ['保留3,000', 'Keep 3000', 'value', false],
    ['导出100行', 'Export one hundred lines', 'missing', false],
    [
      '使用一次性密码，三方确认第一版',
      'Use a one-time password, one of the parties confirms the first release',
      null,
      true,
    ],
  ]
  for (const [input, output, reason, legacy] of cases) {
    for (const validator of ['shadow', 'v2', 'legacy']) {
      const f = fixture(() => output, {}, { validator })
      const expected = validator === 'v2' ? !reason : legacy
      const result = await f.run(input).catch((e) => e)
      assert.equal(!result.code, expected, [input, output, validator].join(' / '))
      if (expected) assert.equal(result.body.messages.at(-1).content, output)
      else assert.equal(result.code, 'translation_invalid')
      if (validator !== 'legacy') {
        assert.equal(result.meta.numbers.legacy, legacy, input)
        assert.equal(result.meta.numbers.candidate, !reason, input)
        if (reason) assert.equal(result.meta.numbers.reason, 'translation_number_' + reason, input)
      }
      assert.equal(f.calls.length, 1)
    }
  }
})
test('v2 cannot waive other invariants or compensate across blocks', async () => {
  for (const [input, out, reason] of [
    ['不要导出三行', 'Export 3 lines', 'negation'],
    ['导出三行', '导出3行', 'language'],
    ['导出三行', 'Export 3\nlines', 'layout'],
    ['保留 v1.2 和 3.0', 'Keep v1.3 and 3', 'marker'],
    ['保留 `id=001`', 'Keep id=1', 'marker'],
    ['导出三行', '', 'response_empty'],
    ['导出三行', new Response('{'), 'response_parse'],
    ['导出三行', Response.json({ choices: [{ finish_reason: 'length' }] }), 'response_truncated'],
  ]) {
    const f = fixture(() => out, {}, { validator: 'v2' })
    await assert.rejects(f.run(input), { code: 'translation_invalid', reason: 'translation_' + reason })
  }
  const f = fixture(
    (t) => t.replace('三行', 'rows').replace('两行', 'three rows and two lines'),
    {},
    { validator: 'v2' },
  )
  await assert.rejects(
    f.run([
      { type: 'text', text: '三行' },
      { type: 'text', text: '两行' },
    ]),
    { reason: 'translation_number_missing' },
  )
})
test('canary is managed-key scoped and replies stay on the original validator', async () => {
  const f = fixture(
    (_, i) => (i === 3 ? '三行' : 'Export 3 rows'),
    { translate_replies: true },
    { validator: 'canary', canaryKeyId: '42' },
  )
  await assert.rejects(f.run('导出三行'), { reason: 'translation_number_format' })
  const { meta, reply } = await f.service.translate(msg('导出三行'), { managedKeyId: 42 })
  assert.equal(meta.validator, 'v2')
  assert.equal(await reply('3 rows'), '3 rows')
  assert.equal(meta.reply.attempts, 1)
  assert.equal(meta.reply.fallbacks, 1)
  assert.equal(meta.reply.numbers.candidate, true)
  assert.equal(meta.reply.numbers.legacy, false)
  assert.equal(f.calls.length, 3)
})

test('summary is bounded, suppresses custom IDs and does not persist prompts, numbers or keys', async () => {
  const { emitTranslationSummary } = await import('../../src/lib/translation/summary.mjs')
  const f = fixture(() => 'Export 38 rows', {}, { validator: 'shadow' })
  const { meta } = await f.run('导出38行')
  const lines = []
  const ctx = { mode: 'normal', request_id: 'unsafe-client-header' }
  emitTranslationSummary(ctx, meta, true, false, (s) => lines.push(s))
  emitTranslationSummary({ ...ctx, mode: 'off' }, meta, true, false, (s) => lines.push(s))
  emitTranslationSummary(ctx, meta, true, false, () => {
    throw Error('broken log sink')
  })
  assert.equal(lines.length, 1)
  assert.doesNotMatch(lines[0], /unsafe-client-header|test-only|导出|Export|rows/)
  const data = JSON.parse(lines[0])
  assert.equal(data.request_id, null)
  assert.equal(data.numbers.count, 1)
  assert.equal(data.finished, false)
})
