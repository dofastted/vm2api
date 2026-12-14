import test from 'node:test'
import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import { promptBudget, planPieces } from '../../src/lib/translation/prompt-budget.mjs'
import { outboundCheck } from '../../src/lib/translation/outbound.mjs'
import { project, echoText } from '../../src/lib/translation/annotation.mjs'

const msg = (content) => ({ messages: [{ role: 'user', content }] })
const ok = (content, finish_reason = 'stop') => Response.json({ choices: [{ message: { content }, finish_reason }] })
function service(handle, patch = {}) {
  const calls = []
  const svc = createTranslation(
    { get: () => ({ enabled: true, adaptive_prompt: true, split_prompt: true, ...patch }), set() {} },
    {
      envKey: 'offline',
      validator: 'shadow',
      fetchImpl: async (_, o) => {
        const text = JSON.parse(o.body).messages[1].content
        calls.push(text)
        return handle(text, calls.length, o.signal)
      },
    },
  )
  return { svc, calls }
}
test('tiers, unknown route, configured reserve, earlier caller deadline and old config', () => {
  const config = { max_retries: 2, prompt_window_ms: 120000, reply_reserve_ms: 15000 }
  const plan = (n) => promptBudget(n, 0, config)
  assert.deepEqual(
    [2000, 2001, 8000, 8001].map((n) => [plan(n).attempt, plan(n).until]),
    [
      [15000, 32000],
      [30000, 65000],
      [30000, 65000],
      [60000, 90000],
    ],
  )
  assert.equal(plan(8001).retries, 1)
  assert.equal(promptBudget(8001, 0, config, 45000).until, 30000)
  assert.equal(promptBudget(8001, 0, { ...config, prompt_window_ms: 0 }).until, 25000)
  const svc = createTranslation({ get: () => ({ timeout_ms: 5432 }), set() {} })
  assert.equal(svc.publicConfig().adaptive_prompt, false)
  assert.equal(svc.save({ adaptive_prompt: true }).timeout_ms, 5432)
  assert.throws(() => svc.save({ reply_reserve_ms: -1 }))
  assert.throws(() => svc.save({ adaptive_prompt: 'true' }))
})
test('transient failure has one shared retry, retry-after cannot consume the response margin', async () => {
  const { svc, calls } = service((_, n) => (n === 1 ? new Response(null, { status: 429 }) : ok('Done.')))
  const result = await svc.translate(msg('完成。'))
  assert.equal(result.meta.status, 'translated')
  assert.equal(result.meta.retry_count, 1)
  assert.equal(calls.length, 2)
  const limited = service(() => new Response(null, { status: 429, headers: { 'retry-after': '3600' } }))
  assert.equal((await limited.svc.translate(msg('你好'))).meta.status, 'degraded')
  assert.equal(limited.calls.length, 1)
})
test('exhausted budget uses the original, caller cancellation never forwards', async () => {
  const { svc, calls } = service(async (_, n, signal) => {
    await delay(200, null, { signal })
    return ok('Hello')
  })
  const input = msg('你好')
  const r = await svc.translate(input, { deadline: performance.now() + 15020 })
  assert.equal(r.meta.status, 'degraded')
  assert.deepEqual(r.body, input)
  assert.ok(calls.length <= 1)
  const c = new AbortController()
  const p = svc.translate(input, { signal: c.signal })
  c.abort()
  await assert.rejects(p, /translation_cancelled/)
  const strict = service(() => ok('Half', 'length'), { on_failure: 'reject' })
  await assert.rejects(strict.svc.translate(input), /translation_invalid/)
})
test('out-of-order chunks are atomic, preserve literal spacing and never leak a partial result', async () => {
  const input = '检查。'.repeat(1600) + ' 不要删除 37。'
  const expected = 'Check. '.repeat(1600) + 'Do not delete 37.'
  assert.equal(planPieces(input).length, 2)
  for (const fail of [false, true]) {
    const { svc, calls } = service(async (text, n) => {
      if (n === 1) await delay(20)
      return ok(
        text.replaceAll('检查。', 'Check. ').replace(' 不要删除 37。', 'Do not delete 37.'),
        fail && n === 2 ? 'length' : 'stop',
      )
    })
    const r = await svc.translate(msg(input))
    assert.equal(calls.length, 2)
    assert.equal(r.meta.parts, 2)
    assert.equal(r.meta.status, fail ? 'degraded' : 'translated')
    assert.deepEqual(r.body, msg(fail ? input : expected))
  }
})
test('unsplittable text and hard limit never reach translator', async () => {
  const { svc, calls } = service(() => ok('Incomplete'))
  for (const n of [64001, 256001]) {
    const input = msg('查'.repeat(n))
    const r = await svc.translate(input)
    assert.deepEqual(r.body, input)
    assert.equal(r.meta.reason, 'translation_input_too_large')
  }
  assert.equal(calls.length, 0)
})
test('restore only the matching free answer and preserve adjacent tool data', async () => {
  const make = (value) => ({
    messages: [
      {
        role: 'assistant',
        content: [
          { type: 'tool_use', id: 't', name: 'AskUserQuestion', input: { questions: [{ question: 'Next?' }] } },
        ],
      },
      ...msg([
        {
          type: 'tool_result',
          tool_use_id: 't',
          content: JSON.stringify({ answers: { 'Next?': value }, other: '中文' }),
        },
      ]).messages,
    ],
  })
  const original = make('确认')
  const { svc } = service(() => ok('Confirm.'))
  const r = await svc.translate(original, { protocol: 'anthropic.messages' })
  const assistant = {
    role: 'assistant',
    content: [
      { type: 'text', text: echoText(original, r.body) },
      { type: 'text', text: 'Done.' },
    ],
  }
  const history = { messages: [...original.messages, assistant] }
  const projected = project(history)
  assert.deepEqual(projected.body.messages.slice(0, 2), make('Confirm.').messages)
  assert.deepEqual(project(projected.body).body, projected.body)
})
test('retries preserve approved text while respecting transformed fields', () => {
  const original = msg('检查')
  const chosen = msg('Check.')
  const verify = outboundCheck(original, chosen)
  assert.deepEqual(verify(original), chosen)
  assert.deepEqual(verify({ messages: [...chosen.messages, ...original.messages] }), chosen)
  assert.deepEqual(verify(msg('Edited')), msg('Edited'))
  assert.deepEqual(
    verify(msg([{ type: 'text', text: '检查', cache_control: { type: 'ephemeral' } }])),
    msg([{ type: 'text', text: 'Check.', cache_control: { type: 'ephemeral' } }]),
  )
})
