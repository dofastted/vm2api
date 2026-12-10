import { test } from 'node:test'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import assert from 'node:assert/strict'
import { createHmac } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { NotifyAuditRepo } from '../../src/lib/db/repos/notify-audit-repo.mjs'
import {
  normalizeNotifyConfig,
  validateNotifyRoutingPatch,
  mergeNotifyConfig,
  publicNotifyConfig,
  publicRoutingConfig,
  summarizePoolAvailability,
  detectPoolNotifyEvents,
  DEFAULT_NOTIFY,
  formatNotifyMessage,
  notifyChannelsReady,
  sendTelegramNotify,
  sendWecomNotify,
  wecomWebhookUrl,
  dispatchNotify,
  sendNotifyTest,
  createNotifyMonitor,
  createSchedulerPoolSnapshot,
  SECRET_KEEP,
} from '../../src/lib/admin/notify.mjs'

test('normalize fills defaults and clamps', () => {
  const n = normalizeNotifyConfig({ interval_sec: 3, cooldown_sec: -5, min_available: 0, email: { port: '' } })
  assert.equal(n.enabled, false)
  assert.equal(n.interval_sec, 15)
  assert.equal(n.cooldown_sec, 30)
  assert.equal(n.min_available, 1)
  assert.equal(n.digest_sec, 21600)
  assert.equal(n.email.port, 587)
  assert.equal(normalizeNotifyConfig({ email: { port: 0 } }).email.port, 1)
  assert.equal(n.events.pool_empty, true)
  assert.equal(n.events.digest, true)
  assert.equal(n.events.revoked, true)
  assert.equal(n.events.invalid, true)
  assert.equal(n.events.account_down, false)
})

test('465 defaults to implicit TLS', () => {
  const n = normalizeNotifyConfig({ email: { port: 465 } })
  assert.equal(n.email.secure, true)
  assert.equal(normalizeNotifyConfig({ email: { port: 587 } }).email.secure, false)
})

test('merge keeps secrets when the panel sends empty or mask', () => {
  const prev = normalizeNotifyConfig({
    email: { enabled: true, host: 'smtp.example', to: 'a@x.com', pass: 'old-pass' },
    telegram: { enabled: true, bot_token: '123:secret', chat_id: '9' },
  })
  const merged = mergeNotifyConfig(prev, {
    enabled: true,
    email: { enabled: true, host: 'smtp.example', to: 'a@x.com', pass: '' },
    telegram: { enabled: true, bot_token: SECRET_KEEP, chat_id: '9' },
  })
  assert.equal(merged.email.pass, 'old-pass')
  assert.equal(merged.telegram.bot_token, '123:secret')
  const pub = publicNotifyConfig(merged)
  assert.equal(pub.email.pass, '')
  assert.equal(pub.email.pass_set, true)
  assert.equal(pub.telegram.bot_token, '')
  assert.equal(pub.telegram.bot_token_set, true)
})

test('publicRoutingConfig redacts notify secrets and keeps routing fields', () => {
  const pub = publicRoutingConfig({
    concurrency: 4,
    notify: {
      enabled: true,
      email: { enabled: true, host: 'smtp.example', to: 'a@x.com', pass: 'old-pass' },
      telegram: { enabled: true, bot_token: '123:secret', chat_id: '9' },
    },
  })
  assert.equal(pub.concurrency, 4)
  assert.equal(pub.notify.email.pass, '')
  assert.equal(pub.notify.email.pass_set, true)
  assert.equal(pub.notify.telegram.bot_token, '')
  assert.equal(pub.notify.telegram.bot_token_set, true)
})

const feishuWebhook = 'https://open.feishu.cn/open-apis/bot/v2/hook/test-webhook'
const larkWebhook = 'https://open.larksuite.com/open-apis/bot/v2/hook/test-webhook'

test('notification settings accept only official Feishu and Lark robot addresses', () => {
  for (const webhook of ['', SECRET_KEEP, feishuWebhook, larkWebhook]) {
    assert.doesNotThrow(() => validateNotifyRoutingPatch({ notify: { feishu: { webhook } } }))
  }
  for (const webhook of [
    'http://open.larksuite.com/open-apis/bot/v2/hook/test-webhook',
    'https://open.larksuite.com.example.test/open-apis/bot/v2/hook/test-webhook',
    larkWebhook + '?extra=1',
    larkWebhook + '/extra',
  ]) {
    assert.throws(() => validateNotifyRoutingPatch({ notify: { feishu: { webhook } } }), {
      code: 'invalid_feishu_webhook',
    })
  }
})

test('Feishu settings keep and redact credentials and allow removing the signature secret', () => {
  const config = mergeNotifyConfig(
    { feishu: { enabled: true, webhook: feishuWebhook, secret: 'test-secret' } },
    { feishu: { webhook: '', secret: SECRET_KEEP } },
  )
  assert.equal(config.feishu.webhook, feishuWebhook)
  assert.equal(config.feishu.secret, 'test-secret')
  assert.deepEqual(publicRoutingConfig({ notify: config }).notify.feishu, {
    enabled: true,
    webhook: '',
    webhook_set: true,
    secret: '',
    secret_set: true,
  })
  assert.equal(mergeNotifyConfig(config, { feishu: { clear_secret: true } }).feishu.secret, '')
  assert.equal(notifyChannelsReady(config).feishu, true)
  assert.equal(notifyChannelsReady({ feishu: { enabled: true, webhook: feishuWebhook + '?extra=1' } }).any, false)
})

test('Feishu manual test can use unsaved settings and sends a compact signed card', async () => {
  const config = normalizeNotifyConfig({ feishu: { webhook: feishuWebhook, secret: 'test-secret' } })
  const result = await sendNotifyTest(config, 'feishu', {
    title: '飞书测试',
    fetch: async (url, options) => {
      assert.equal(url, feishuWebhook)
      assert.equal(options.method, 'POST')
      assert.equal(options.redirect, 'error')
      const payload = JSON.parse(options.body)
      assert.equal(payload.msg_type, 'interactive')
      assert.equal(payload.card.schema, '2.0')
      assert.equal(payload.card.header.title.content, '飞书测试')
      assert.equal(payload.card.header.template, 'blue')
      assert.match(payload.card.body.elements[0].text.content, /测试通知/)
      assert.doesNotMatch(JSON.stringify(payload.card), /凭证 0|429 0|今日 \$0/)
      assert.match(payload.timestamp, /^\d+$/)
      assert.equal(payload.sign, createHmac('sha256', `${payload.timestamp}\ntest-secret`).digest('base64'))
      return Response.json({ code: 0 })
    },
  })
  assert.deepEqual(result, { ok: true, channel: 'feishu' })
})

test('Feishu regular dispatch recognizes provider errors and omits secrets from the result', async () => {
  const config = normalizeNotifyConfig({ feishu: { enabled: true, webhook: feishuWebhook } })
  const result = await dispatchNotify(
    config,
    { text: 'a'.repeat(5000) },
    {
      channels: ['feishu'],
      fetch: async (_url, options) => {
        const payload = JSON.parse(options.body)
        assert.equal(payload.sign, undefined)
        assert.ok(Buffer.byteLength(payload.card.body.elements[0].text.content) <= 3000)
        return Response.json({ code: 19024, msg: feishuWebhook })
      },
    },
  )
  assert.deepEqual(result, {
    ok: false,
    results: [{ ok: false, channel: 'feishu', error: '飞书机器人拒绝请求，请检查关键词设置' }],
  })
  await assert.rejects(sendNotifyTest(config, 'feishu', { fetch: async () => Response.json({}) }), /无效响应/)
  await assert.rejects(sendNotifyTest({ feishu: { webhook: 'https://example.test/' } }, 'feishu'), /飞书或 Lark/)
})

test('Lark receives the same card payload and can render metrics without pool details', async () => {
  const config = normalizeNotifyConfig({ feishu: { enabled: true, webhook: larkWebhook } })
  assert.equal(notifyChannelsReady(config).feishu, true)
  const result = await dispatchNotify(
    config,
    { title: '账号池汇报', metrics: [['可用', 3]] },
    {
      fetch: async (url, options) => {
        assert.equal(url, larkWebhook)
        const { card } = JSON.parse(options.body)
        assert.equal(card.body.elements[0].columns[0].elements[0].content, '**3**\n可用')
        return Response.json({ code: 0 })
      },
    },
  )
  assert.deepEqual(result, { ok: true, results: [{ ok: true, channel: 'feishu' }] })
})

test('Feishu delivery exposes safe DNS, TLS, and timeout diagnostics', async () => {
  const config = normalizeNotifyConfig({ feishu: { enabled: true, webhook: feishuWebhook } })
  for (const [code, message] of [
    ['ENOTFOUND', 'DNS 解析失败'],
    ['CERT_HAS_EXPIRED', 'TLS 校验失败'],
    ['UND_ERR_CONNECT_TIMEOUT', '请求超时'],
  ]) {
    const result = await dispatchNotify(
      config,
      { text: 'test' },
      {
        fetch: async () => {
          throw new TypeError(feishuWebhook, { cause: Object.assign(new Error(feishuWebhook), { code }) })
        },
      },
    )
    assert.deepEqual(result.results, [{ ok: false, channel: 'feishu', error: `飞书 / Lark Webhook ${message}` }])
  }
})

test('Feishu delivery propagates caller cancellation during the response body', async () => {
  const config = normalizeNotifyConfig({ feishu: { enabled: true, webhook: feishuWebhook } })
  const controller = new AbortController()
  const reason = new DOMException('test aborted', 'AbortError')
  await assert.rejects(
    dispatchNotify(
      config,
      { text: 'test' },
      {
        signal: controller.signal,
        fetch: async (_url, { signal }) => ({
          ok: true,
          text: async () => {
            controller.abort(reason)
            signal.throwIfAborted()
          },
        }),
      },
    ),
    (error) => error === reason,
  )
})

test('Feishu outage cards put incident details ahead of metrics and link to the console', async () => {
  const config = normalizeNotifyConfig({
    console_url: 'https://panel.example/cc/',
    feishu: { enabled: true, webhook: feishuWebhook },
  })
  const message = formatNotifyMessage(
    { type: 'vm_down', id: 'vm-01', node_id: 'node-01', reason: 'node_offline' },
    {
      available: 2,
      online: 2,
      unavailable: 1,
      with_token: 3,
      total: 3,
      today: { requests: 128, tokens: 92000, cost: 2.48, sla: 0.992, errors: 1, status_429: 1 },
    },
    config,
  )
  const result = await dispatchNotify(config, message, {
    fetch: async (_url, options) => {
      const { card } = JSON.parse(options.body)
      const elements = card.body.elements
      assert.equal(card.header.template, 'red')
      assert.equal(elements[0].content, '**事件详情**')
      assert.match(elements[1].text.content, /vm-01\n节点 node-01\n原因 node_offline/)
      assert.equal(elements[2].tag, 'hr')
      assert.equal(elements[3].columns.length, 3)
      const tables = elements.filter(({ tag }) => tag === 'table')
      assert.equal(tables.length, 2)
      assert.equal(tables[0].header_style.bold, true)
      assert.deepEqual(
        tables[0].columns.map(({ display_name }) => display_name),
        ['请求量', 'Token', '费用'],
      )
      assert.deepEqual(tables[0].rows, [{ value_0: '128', value_1: '92.0k', value_2: '$2.48' }])
      assert.deepEqual(tables[1].rows, [{ value_0: '99.2%', value_1: '1', value_2: '1 / 0' }])
      assert.equal(elements.at(-1).behaviors[0].default_url, 'https://panel.example/cc#/cluster')
      return Response.json({ StatusCode: 0 })
    },
  })
  assert.deepEqual(result, { ok: true, results: [{ ok: true, channel: 'feishu' }] })
})

const dingtalkWebhook = 'https://oapi.dingtalk.com/robot/send?access_token=0123456789abcdef0123456789abcdef'

test('notification settings accept only official DingTalk robot addresses', () => {
  for (const webhook of ['', SECRET_KEEP, dingtalkWebhook]) {
    assert.doesNotThrow(() => validateNotifyRoutingPatch({ notify: { dingtalk: { webhook } } }))
  }
  for (const webhook of [
    'http://oapi.dingtalk.com/robot/send?access_token=0123456789abcdef',
    'https://oapi.dingtalk.com.example.test/robot/send?access_token=0123456789abcdef',
    'https://oapi.dingtalk.com/robot/send',
    dingtalkWebhook + '&extra=1',
    'https://oapi.dingtalk.com/robot/send/extra?access_token=0123456789abcdef',
  ]) {
    assert.throws(() => validateNotifyRoutingPatch({ notify: { dingtalk: { webhook } } }), {
      code: 'invalid_dingtalk_webhook',
    })
  }
})

test('DingTalk settings keep and redact credentials and allow removing the signing secret', () => {
  const config = mergeNotifyConfig(
    {
      dingtalk: {
        enabled: true,
        webhook: dingtalkWebhook,
        secret: 'SECtestsecret',
        mention_all: true,
      },
    },
    { dingtalk: { webhook: '', secret: SECRET_KEEP } },
  )
  assert.equal(config.dingtalk.webhook, dingtalkWebhook)
  assert.equal(config.dingtalk.secret, 'SECtestsecret')
  assert.equal(config.dingtalk.mention_all, true)
  assert.deepEqual(publicRoutingConfig({ notify: config }).notify.dingtalk, {
    enabled: true,
    webhook: '',
    webhook_set: true,
    secret: '',
    secret_set: true,
    mention_all: true,
  })
  assert.equal(mergeNotifyConfig(config, { dingtalk: { clear_secret: true } }).dingtalk.secret, '')
  assert.equal(notifyChannelsReady(config).dingtalk, true)
  assert.equal(notifyChannelsReady({ dingtalk: { enabled: true, webhook: dingtalkWebhook + '&extra=1' } }).any, false)
})

test('DingTalk manual test signs millisecond timestamp in query and sends compact markdown', async () => {
  const secret = 'SECtest+slash/secret='
  const fixedNow = 1733212800123
  const config = normalizeNotifyConfig({
    dingtalk: { webhook: dingtalkWebhook, secret, mention_all: true },
  })
  const result = await sendNotifyTest(config, 'dingtalk', {
    now: () => fixedNow,
    fetch: async (url, options) => {
      const parsed = new URL(url)
      assert.equal(parsed.origin + parsed.pathname, 'https://oapi.dingtalk.com/robot/send')
      assert.equal(parsed.searchParams.get('access_token'), '0123456789abcdef0123456789abcdef')
      assert.equal(parsed.searchParams.get('timestamp'), String(fixedNow))
      const expectedSign = createHmac('sha256', secret).update(`${fixedNow}\n${secret}`, 'utf8').digest('base64')
      assert.equal(parsed.searchParams.get('sign'), expectedSign)
      assert.equal(options.method, 'POST')
      assert.equal(options.redirect, 'error')
      const payload = JSON.parse(options.body)
      assert.equal(payload.msgtype, 'markdown')
      assert.equal(payload.markdown.title, '钉钉通知测试')
      assert.match(payload.markdown.text, /钉钉群机器人已收到 VM2API 的测试通知/)
      assert.doesNotMatch(payload.markdown.text, /凭证 0|429 \/ 529|请求量/)
      assert.deepEqual(payload.at, { isAtAll: true })
      return Response.json({ errcode: 0, errmsg: 'ok' })
    },
  })
  assert.deepEqual(result, { ok: true, channel: 'dingtalk' })
})

test('DingTalk delivery reports safe errors without leaking webhook or secret', async () => {
  const config = normalizeNotifyConfig({
    dingtalk: { enabled: true, webhook: dingtalkWebhook, secret: 'SECtopsecret' },
  })
  for (const [responseBody, expected] of [
    [
      { errcode: 310000, errmsg: `sign not match ${dingtalkWebhook} SECtopsecret` },
      '钉钉签名校验失败，请检查机器人加签密钥或系统时间',
    ],
    [
      { errcode: 310000, errmsg: `keywords not in content ${dingtalkWebhook}` },
      '钉钉机器人拒绝请求，请检查自定义关键词设置',
    ],
    [{ errcode: 310000, errmsg: 'ip 1.2.3.4 not in whitelist' }, '钉钉机器人拒绝请求，请检查 IP 白名单'],
    [{ errcode: 300001, errmsg: dingtalkWebhook }, '钉钉机器人不存在或凭证无效，请检查 Webhook 地址'],
    [{ errcode: 130101, errmsg: 'send too fast' }, '钉钉机器人发送频率超限，请稍后重试'],
  ]) {
    const result = await dispatchNotify(
      config,
      { text: 'test' },
      {
        channels: ['dingtalk'],
        fetch: async () => Response.json(responseBody),
      },
    )
    assert.deepEqual(result, {
      ok: false,
      results: [{ ok: false, channel: 'dingtalk', error: expected }],
    })
  }
  await assert.rejects(sendNotifyTest(config, 'dingtalk', { fetch: async () => Response.json({}) }), /无效响应/)
  await assert.rejects(
    sendNotifyTest({ dingtalk: { webhook: 'https://example.test/' } }, 'dingtalk'),
    /钉钉群自定义机器人/,
  )
})

test('DingTalk delivery exposes safe DNS, TLS, timeout diagnostics and propagates cancellation', async () => {
  const config = normalizeNotifyConfig({ dingtalk: { enabled: true, webhook: dingtalkWebhook } })
  for (const [code, message] of [
    ['ENOTFOUND', 'DNS 解析失败'],
    ['CERT_HAS_EXPIRED', 'TLS 校验失败'],
    ['UND_ERR_CONNECT_TIMEOUT', '请求超时'],
  ]) {
    const result = await dispatchNotify(
      config,
      { text: 'test' },
      {
        fetch: async () => {
          throw new TypeError(dingtalkWebhook, { cause: Object.assign(new Error(dingtalkWebhook), { code }) })
        },
      },
    )
    assert.deepEqual(result.results, [{ ok: false, channel: 'dingtalk', error: `钉钉 Webhook ${message}` }])
  }

  const controller = new AbortController()
  const reason = new DOMException('test aborted', 'AbortError')
  await assert.rejects(
    dispatchNotify(
      config,
      { text: 'test' },
      {
        signal: controller.signal,
        fetch: async (_url, { signal }) => ({
          ok: true,
          text: async () => {
            controller.abort(reason)
            signal.throwIfAborted()
          },
        }),
      },
    ),
    (error) => error === reason,
  )
})

test('DingTalk outage markdown includes incident details, metrics, usage, and console link', async () => {
  const config = normalizeNotifyConfig({
    console_url: 'https://panel.example/cc/',
    dingtalk: { enabled: true, webhook: dingtalkWebhook },
  })
  const message = formatNotifyMessage(
    { type: 'vm_down', id: 'vm-01', node_id: 'node-01', reason: 'node_offline' },
    {
      available: 2,
      online: 2,
      unavailable: 1,
      with_token: 3,
      total: 3,
      today: { requests: 128, tokens: 92000, cost: 2.48, sla: 0.992, errors: 1, status_429: 1 },
    },
    config,
  )
  const result = await dispatchNotify(config, message, {
    fetch: async (_url, options) => {
      const { markdown, at } = JSON.parse(options.body)
      assert.equal(markdown.title, 'VM / 节点下线')
      assert.match(markdown.text, /### VM \/ 节点下线/)
      assert.match(markdown.text, /- vm-01\n- 节点 node-01\n- 原因 node_offline/)
      assert.match(markdown.text, /可用 \*\*2\*\* · 在线 \*\*2\*\* · 不可用 \*\*1\*\*/)
      assert.match(markdown.text, /请求量 128 · Token 92\.0k · 费用 \$2\.48/)
      assert.match(markdown.text, /SLA 99\.2% · 失败请求 1 · 429 \/ 529 1 \/ 0/)
      assert.match(markdown.text, /\[打开集群控制台\]\(https:\/\/panel\.example\/cc#\/cluster\)/)
      assert.deepEqual(at, { isAtAll: false })
      return Response.json({ errcode: 0 })
    },
  })
  assert.deepEqual(result, { ok: true, results: [{ ok: true, channel: 'dingtalk' }] })
})

test('summarize matches overview usable口径', () => {
  const now = Date.parse('2026-08-24T12:00:00+08:00')
  const snap = summarizePoolAvailability(
    [
      { id: 'vm-01', email: 'a@x', has_token: true, status: 'running', cred_status: { key: 'ok', text: '可用' } },
      {
        id: 'vm-02',
        email: 'b@x',
        has_token: true,
        status: 'running',
        cred_status: { key: 'quota', text: '5h 限制' },
        availability: { key: 'quota', text: '5h 限制', usable: true, accept: false },
      },
      { id: 'vm-03', has_token: true, status: 'running', cred_status: { key: 'bad', text: '不可用' } },
      {
        id: 'vm-04',
        has_token: true,
        status: 'running',
        cred_status: { key: 'bad', text: '已吊销' },
        availability: { usable: false, reason: 'invalid_grant', probed_at: '2026-08-24T03:10:00.000Z' },
      },
      { id: 'vm-05', has_token: false, cred_status: { key: 'none', text: '无凭证' } },
    ],
    now,
    { today: { requests: 12, tokens: 3400, total_cost: 1.25, errors: 2, status_429: 1, sla: 0.9 } },
  )
  assert.equal(snap.with_token, 4)
  assert.equal(snap.available, 2)
  assert.equal(snap.unavailable, 2)
  assert.equal(snap.online, 4)
  assert.equal(snap.revoked, 1)
  assert.equal(snap.today_revoked, 1)
  assert.equal(snap.today_unavailable, 1)
  assert.equal(snap.today_invalid, 0)
  assert.equal(snap.invalid, 1)
  assert.equal(snap.today.requests, 12)
  assert.equal(snap.today.errors, 2)
  assert.equal(snap.today.status_429, 1)
})

test('detect pool empty / recover / low', () => {
  const ok = summarizePoolAvailability([
    { id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } },
    { id: 'vm-02', has_token: true, cred_status: { key: 'ok', text: '可用' } },
  ])
  const empty = summarizePoolAvailability([
    { id: 'vm-01', has_token: true, cred_status: { key: 'bad', text: '不可用' } },
    { id: 'vm-02', has_token: true, cred_status: { key: 'bad', text: '被吊销' } },
  ])
  const low = summarizePoolAvailability([
    { id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } },
    { id: 'vm-02', has_token: true, cred_status: { key: 'bad', text: '不可用' } },
  ])
  const cfg = normalizeNotifyConfig({
    min_available: 2,
    events: { account_down: false, revoked: false, invalid: false },
  })
  assert.deepEqual(
    detectPoolNotifyEvents(ok, empty, cfg).map((e) => e.type),
    ['pool_empty'],
  )
  assert.deepEqual(
    detectPoolNotifyEvents(empty, ok, cfg).map((e) => e.type),
    ['pool_recovered'],
  )
  assert.deepEqual(
    detectPoolNotifyEvents(ok, low, cfg).map((e) => e.type),
    ['pool_low'],
  )
  assert.equal(detectPoolNotifyEvents(null, empty, cfg)[0].type, 'pool_empty')
})

test('detect new revoked and invalid credentials', () => {
  const prev = summarizePoolAvailability([
    { id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } },
    { id: 'vm-02', has_token: true, cred_status: { key: 'ok', text: '可用' } },
  ])
  const next = summarizePoolAvailability([
    {
      id: 'vm-01',
      has_token: true,
      cred_status: { key: 'bad', text: '已吊销' },
      availability: { usable: false, reason: 'oauth_revoked' },
    },
    { id: 'vm-02', has_token: true, cred_status: { key: 'bad', text: '无效凭证' } },
  ])
  const cfg = normalizeNotifyConfig({ events: { pool_empty: false, pool_low: false, account_down: false } })
  assert.deepEqual(
    detectPoolNotifyEvents(prev, next, cfg).map((e) => e.type),
    ['revoked', 'invalid'],
  )
})

test('account down only when enabled', () => {
  const prev = summarizePoolAvailability([{ id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } }])
  const next = summarizePoolAvailability([
    { id: 'vm-01', email: 'a@x', has_token: true, cred_status: { key: 'bad', text: '不可用' } },
  ])
  const off = normalizeNotifyConfig({
    events: { pool_empty: false, pool_low: false, account_down: false, revoked: false, invalid: false },
  })
  const on = normalizeNotifyConfig({
    events: { pool_empty: false, pool_low: false, account_down: true, revoked: false, invalid: false },
  })
  assert.equal(detectPoolNotifyEvents(prev, next, off).length, 0)
  const ev = detectPoolNotifyEvents(prev, next, on)
  assert.equal(ev[0].type, 'account_down')
  assert.equal(ev[0].id, 'vm-01')
})

test('format message stays Chinese, omits slot prefixes and verbose details, shows compact status and console url', () => {
  const now = Date.parse('2026-08-24T12:00:00+08:00')
  const snap = summarizePoolAvailability(
    [
      {
        id: 'vm-03',
        email: 'c@x',
        platform: 'anthropic',
        subscription_type: 'pro',
        has_token: true,
        cred_status: { key: 'bad', text: '不可用' },
      },
      {
        id: 'vm-04',
        email: 'd@x',
        platform: 'openai',
        plan_type: 'plus',
        has_token: true,
        cred_status: { key: 'bad', text: '无效凭证' },
        availability: { usable: false, probed_at: '2026-08-24T03:10:00.000Z' },
      },
      {
        id: 'vm-05',
        platform: 'anthropic',
        verified_subscription: { subscription_type: 'max' },
        has_token: true,
        cred_status: { key: 'bad', text: '已吊销' },
        availability: { usable: false, reason: 'invalid_grant', probed_at: '2026-08-24T04:00:00.000Z' },
      },
    ],
    now,
  )
  snap.pools = [{ id: 'p1', name: '主力池', member_ids: ['vm-04', 'vm-05'] }]
  const msg = formatNotifyMessage(
    { type: 'pool_empty', title: '账号池无可用账号' },
    snap,
    DEFAULT_NOTIFY,
    'http://127.0.0.1:8787',
  )
  assert.match(msg.text, /账号池无可用账号/)
  assert.match(msg.text, /凭证 3 · 可用 0/)
  assert.match(msg.text, /不可用 3/)
  assert.match(msg.text, /吊销 1 · 今日吊销 1 · 失效 2 · 今日失效 1/)
  assert.match(msg.text, /今日/)
  assert.match(msg.text, /错误 0 · 429 0/)
  assert.doesNotMatch(msg.text, /入池账号|调度池概览/)
  assert.match(msg.text, /今日新增异常/)
  assert.match(msg.text, /Anthropic \(Max\) · 已吊销/)
  assert.match(msg.text, /d@x \(Plus\) · 无效凭证/)
  assert.doesNotMatch(msg.text, /OpenAI · Plus · d@x|2026-08-24 12:00:00|2026-08-24 11:10:00/)
  assert.doesNotMatch(msg.text, /vm-05|vm-04|vm-03|c@x/)
  assert.doesNotMatch(msg.text, /^不可用$/m)
  assert.match(msg.text, /http:\/\/127\.0\.0\.1:8787\/cc#\/cluster/)
  const custom = formatNotifyMessage(
    { type: 'pool_empty' },
    snap,
    normalizeNotifyConfig({ console_url: 'https://panel.example/' }),
    'http://127.0.0.1:8787',
  )
  assert.match(custom.text, /https:\/\/panel\.example\/cc#\/cluster/)
  assert.doesNotMatch(formatNotifyMessage({ type: 'pool_empty' }, snap).text, /#\/cluster/)
  assert.match(msg.subject, /KIN/)

  // Digest overview keeps pool summary as available/total counts only, without member emails
  const digest = formatNotifyMessage({ type: 'digest', title: '账号池巡检汇总' }, snap, DEFAULT_NOTIFY)
  assert.match(digest.text, /调度池概览/)
  assert.match(digest.text, /主力池: 0\/2 可用/)
  assert.doesNotMatch(digest.text, /主力池 \(2\):/)

  // Non-account alert ignores unrelated snapshot today issues and pool lists
  const vmDown = formatNotifyMessage(
    { type: 'vm_down', id: 'vm-04', node_id: 'node-1', reason: 'node_offline' },
    snap,
    DEFAULT_NOTIFY,
  )
  assert.doesNotMatch(vmDown.text, /今日新增异常|调度池概览|入池账号/)
})

test('format lists only first 3 today issues and a leftover count', () => {
  const now = Date.parse('2026-08-24T12:00:00+08:00')
  const vms = Array.from({ length: 7 }, (_, i) => ({
    id: `vm-0${i + 1}`,
    platform: 'openai',
    chatgpt_plan_type: 'team',
    has_token: true,
    cred_status: { key: 'bad', text: '无效凭证' },
    availability: { usable: false, probed_at: '2026-08-24T03:00:00.000Z' },
  }))
  const snap = summarizePoolAvailability(vms, now)
  const msg = formatNotifyMessage({ type: 'digest', title: '账号池汇报', ids: vms.map((v) => v.id), count: 7 }, snap)
  assert.match(msg.text, /新增 7 个/)
  assert.doesNotMatch(msg.text, /vm-01|vm-05|vm-06|2026-08-24 11:00:00/)
  assert.match(msg.text, /· OpenAI \(Team\) · 无效凭证/)
  assert.match(msg.text, /另有 4 个，详见通知看板/)
})

test('channels ready requires both enable and destination', () => {
  const ready = notifyChannelsReady(
    normalizeNotifyConfig({
      email: { enabled: true, host: 'smtp.x', to: 'a@x.com' },
      telegram: { enabled: true, bot_token: '', chat_id: '1' },
    }),
  )
  assert.equal(ready.email, true)
  assert.equal(ready.telegram, false)
  assert.equal(ready.any, true)
})

test('telegram test send does not require the channel switch', async () => {
  const cfg = normalizeNotifyConfig({
    telegram: { enabled: false, bot_token: '999:secret-token', chat_id: '42' },
  })
  const out = await sendNotifyTest(cfg, 'telegram', {
    fetch: async () => ({ ok: true, status: 200, text: async () => '{"ok":true}' }),
    snapshot: { at: new Date().toISOString(), available: 0, with_token: 0, total: 0, accounts: [] },
  })
  assert.equal(out.ok, true)
  assert.equal(out.channel, 'telegram')
})

test('telegram send uses bot API and never echoes the token', async () => {
  const cfg = normalizeNotifyConfig({
    telegram: { enabled: true, bot_token: '999:secret-token', chat_id: '42' },
  })
  let called = null
  const out = await sendTelegramNotify(
    cfg,
    { text: 'hello' },
    {
      fetch: async (url, init) => {
        called = { url, init }
        return {
          ok: true,
          status: 200,
          text: async () => JSON.stringify({ ok: true }),
        }
      },
    },
  )
  assert.equal(out.ok, true)
  assert.match(called.url, /api\.telegram\.org\/bot999:secret-token\/sendMessage/)
  assert.equal(JSON.parse(called.init.body).chat_id, '42')

  await assert.rejects(
    () =>
      sendTelegramNotify(
        cfg,
        { text: 'x' },
        {
          fetch: async () => ({
            ok: false,
            status: 401,
            text: async () => JSON.stringify({ ok: false, description: '401 999:secret-token unauthorized' }),
          }),
        },
      ),
    (err) => {
      assert.doesNotMatch(String(err.message), /secret-token/)
      return true
    },
  )
})

test('monitor fires recover once and respects cooldown', async () => {
  const snaps = [
    summarizePoolAvailability([{ id: 'vm-01', has_token: true, cred_status: { key: 'bad', text: '不可用' } }]),
    summarizePoolAvailability([{ id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } }]),
    summarizePoolAvailability([{ id: 'vm-01', has_token: true, cred_status: { key: 'ok', text: '可用' } }]),
  ]
  let i = 0
  const sent = []
  const monitor = createNotifyMonitor({
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: { pool_empty: true, pool_recovered: true, digest: false, revoked: false, invalid: false },
    },
    snapshot: async () => snaps[Math.min(i++, snaps.length - 1)],
    send: async (msg, event) => {
      sent.push(event.type)
      return { ok: true }
    },
  })
  await monitor.runOnce()
  await monitor.runOnce()
  await monitor.runOnce()
  assert.deepEqual(sent, ['pool_empty', 'pool_recovered'])
})

test('test helper routes to the asked channel', async () => {
  const cfg = normalizeNotifyConfig({
    telegram: { enabled: true, bot_token: '1:t', chat_id: '2' },
  })
  const out = await sendNotifyTest(cfg, 'telegram', {
    fetch: async () => ({ ok: true, status: 200, text: async () => '{"ok":true}' }),
    snapshot: summarizePoolAvailability([]),
  })
  assert.equal(out.channel, 'telegram')
})

test('wecom webhook is redacted, merged and accepts a bare key', async () => {
  const url = 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abcd1234-ef56-7890'
  const prev = normalizeNotifyConfig({ wecom: { enabled: true, webhook: url } })
  const merged = mergeNotifyConfig(prev, { wecom: { enabled: true, webhook: '', mention_all: true } })
  assert.equal(merged.wecom.webhook, url)
  assert.equal(merged.wecom.mention_all, true)
  const pub = publicNotifyConfig(merged)
  assert.equal(pub.wecom.webhook, '')
  assert.equal(pub.wecom.webhook_set, true)
  assert.equal(notifyChannelsReady(merged).wecom, true)
  assert.equal(wecomWebhookUrl('abcd1234-ef56-7890'), url)
  assert.equal(wecomWebhookUrl('http://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=x'), '')
  assert.equal(wecomWebhookUrl('not a url'), '')
  assert.equal(
    notifyChannelsReady(normalizeNotifyConfig({ wecom: { enabled: true, webhook: 'bad url' } })).wecom,
    false,
  )
})

test('wecom send posts a text message and never echoes the key', async () => {
  const cfg = normalizeNotifyConfig({ wecom: { enabled: true, webhook: 'secret-key-123456', mention_all: true } })
  let called = null
  const out = await sendWecomNotify(
    cfg,
    { text: '你'.repeat(1000) },
    {
      fetch: async (u, init) => {
        called = { url: u, init }
        return { ok: true, status: 200, text: async () => '{"errcode":0,"errmsg":"ok"}' }
      },
    },
  )
  assert.equal(out.ok, true)
  assert.equal(out.channel, 'wecom')
  assert.match(called.url, /qyapi\.weixin\.qq\.com\/cgi-bin\/webhook\/send\?key=secret-key-123456/)
  const body = JSON.parse(called.init.body)
  assert.equal(body.msgtype, 'text')
  assert.deepEqual(body.text.mentioned_list, ['@all'])
  assert.ok(Buffer.byteLength(body.text.content) <= 2048)
  assert.match(body.text.content, /…$/)

  await assert.rejects(
    () =>
      sendWecomNotify(
        cfg,
        { text: 'x' },
        {
          fetch: async () => ({
            ok: true,
            status: 200,
            text: async () => '{"errcode":93000,"errmsg":"invalid webhook url, key=secret-key-123456"}',
          }),
        },
      ),
    (err) => {
      assert.match(String(err.message), /wecom_93000/)
      assert.doesNotMatch(String(err.message), /secret-key-123456/)
      return true
    },
  )
})

test('dispatch includes wecom and the test helper routes to it', async () => {
  const cfg = normalizeNotifyConfig({ wecom: { enabled: true, webhook: 'secret-key-123456' } })
  const fetch = async () => ({ ok: true, status: 200, text: async () => '{"errcode":0}' })
  const all = await dispatchNotify(cfg, { text: 'hi' }, { fetch })
  assert.equal(all.ok, true)
  assert.deepEqual(
    all.results.map((r) => r.channel),
    ['wecom'],
  )
  const out = await sendNotifyTest(normalizeNotifyConfig({ wecom: { webhook: 'secret-key-123456' } }), 'wecom', {
    fetch,
    snapshot: summarizePoolAvailability([]),
  })
  assert.equal(out.channel, 'wecom')
})

test('jev notify events default to enabled, edge-trigger, and respect event toggles', () => {
  const defaults = normalizeNotifyConfig({})
  assert.equal(defaults.events.jev_paused, true)
  assert.equal(defaults.events.jev_resumed, true)
  assert.equal(defaults.events.jev_http_400_burst, true)

  const baseSnap = summarizePoolAvailability([])
  const okJev = {
    enabled: true,
    total_keys: 1,
    active_keys: 1,
    paused: [],
    http_400: { count: 0, window_sec: 600, threshold: 20, first_at: null, last_at: null, key_fingerprints: [] },
  }
  const pausedRow = {
    key_fingerprint: 'a1b2c3d4e5f6',
    masked_key: 'apik********f8e2',
    reason: 'overloaded',
    http_status: 529,
    at: '2026-11-26T00:37:46.000Z',
    until: '2026-11-26T00:38:16.000Z',
    seconds_left: 30,
  }
  const pausedSnap = {
    ...baseSnap,
    jev: { ...okJev, active_keys: 0, paused: [pausedRow] },
  }
  const healthySnap = { ...baseSnap, jev: okJev }

  // Healthy -> paused fires jev_paused once
  const pausedEvents = detectPoolNotifyEvents(healthySnap, pausedSnap, defaults)
  assert.deepEqual(
    pausedEvents.map((e) => e.type),
    ['jev_paused'],
  )
  // Still paused does not repeat
  assert.deepEqual(detectPoolNotifyEvents(pausedSnap, pausedSnap, defaults), [])

  // Paused -> healthy fires jev_resumed once
  const resumedEvents = detectPoolNotifyEvents(pausedSnap, healthySnap, defaults)
  assert.deepEqual(
    resumedEvents.map((e) => e.type),
    ['jev_resumed'],
  )

  // Disabled switches suppress events
  const muted = normalizeNotifyConfig({
    events: { jev_paused: false, jev_resumed: false, jev_http_400_burst: false },
  })
  assert.deepEqual(detectPoolNotifyEvents(healthySnap, pausedSnap, muted), [])
  assert.deepEqual(detectPoolNotifyEvents(pausedSnap, healthySnap, muted), [])

  // 400 burst: 19 -> 20 triggers once, 20 -> 25 does not repeat, 10 -> 20 triggers again
  const make400Snap = (count) => ({
    ...baseSnap,
    jev: {
      ...okJev,
      http_400: {
        count,
        window_sec: 600,
        threshold: 20,
        first_at: '2026-11-26T00:16:11.000Z',
        last_at: '2026-11-26T00:37:18.000Z',
        key_fingerprints: ['a1b2c3d4e5f6'],
      },
    },
  })
  assert.deepEqual(detectPoolNotifyEvents(make400Snap(18), make400Snap(19), defaults), [])
  const burst1 = detectPoolNotifyEvents(make400Snap(19), make400Snap(20), defaults)
  assert.deepEqual(
    burst1.map((e) => e.type),
    ['jev_http_400_burst'],
  )
  assert.deepEqual(detectPoolNotifyEvents(make400Snap(20), make400Snap(25), defaults), [])
  assert.deepEqual(detectPoolNotifyEvents(make400Snap(19), make400Snap(20), muted), [])
  const burst2 = detectPoolNotifyEvents(make400Snap(10), make400Snap(20), defaults)
  assert.deepEqual(
    burst2.map((e) => e.type),
    ['jev_http_400_burst'],
  )
})

test('jev notify formatting covers cooling, permanent pause, resume, and 400 burst', () => {
  const snap = summarizePoolAvailability([])
  const coolingMsg = formatNotifyMessage(
    {
      type: 'jev_paused',
      key_fingerprint: 'a1b2c3d4e5f6',
      masked_key: 'apik********f8e2',
      reason: 'overloaded',
      http_status: 529,
      until: '2026-11-26T00:38:16.000Z',
      seconds_left: 30,
      active_keys: 0,
      total_keys: 1,
    },
    snap,
  )
  assert.match(coolingMsg.text, /审核密钥已暂停/)
  assert.match(coolingMsg.text, /apik\*{8}f8e2/)
  assert.match(coolingMsg.text, /529（过载）/)
  assert.match(coolingMsg.text, /自动恢复 30 秒后重试/)
  assert.match(coolingMsg.text, /可用密钥 0 \/ 1/)

  const permMsg = formatNotifyMessage(
    {
      type: 'jev_paused',
      key_fingerprint: 'a1b2c3d4e5f6',
      masked_key: 'apik********f8e2',
      reason: 'auth',
      http_status: 401,
      until: null,
      seconds_left: null,
      active_keys: 0,
      total_keys: 1,
    },
    snap,
  )
  assert.match(permMsg.text, /401（凭据失效）/)
  assert.match(permMsg.text, /需人工恢复/)

  const resumeMsg = formatNotifyMessage(
    {
      type: 'jev_resumed',
      key_fingerprint: 'a1b2c3d4e5f6',
      masked_key: 'apik********f8e2',
      active_keys: 1,
      total_keys: 1,
    },
    snap,
  )
  assert.match(resumeMsg.text, /审核密钥已恢复/)
  assert.match(resumeMsg.text, /已恢复调用/)
  assert.match(resumeMsg.text, /可用密钥 1 \/ 1/)

  const burstMsg = formatNotifyMessage(
    {
      type: 'jev_http_400_burst',
      count: 25,
      window_sec: 600,
      first_at: '2026-11-26T00:16:11.000Z',
      last_at: '2026-11-26T00:37:18.000Z',
      key_fingerprints: ['a1b2c3d4e5f6'],
    },
    snap,
  )
  assert.match(burstMsg.text, /审核上游 400 突增/)
  assert.match(burstMsg.text, /10 分钟内 25 次 400/)
  assert.match(burstMsg.text, /a1b2c3d4e5f6/)
})

test('notify monitor polls jevSnapshot and dispatches jev_paused then jev_resumed', async () => {
  const jevStates = [
    {
      enabled: true,
      total_keys: 1,
      active_keys: 1,
      paused: [],
      http_400: { count: 0, window_sec: 600, threshold: 20, first_at: null, last_at: null, key_fingerprints: [] },
    },
    {
      enabled: true,
      total_keys: 1,
      active_keys: 0,
      paused: [
        {
          key_fingerprint: 'deadbeef1234',
          masked_key: 'apik********f8e2',
          reason: 'overloaded',
          http_status: 529,
          at: '2026-11-26T00:37:46.000Z',
          until: '2026-11-26T00:38:16.000Z',
          seconds_left: 30,
        },
      ],
      http_400: { count: 0, window_sec: 600, threshold: 20, first_at: null, last_at: null, key_fingerprints: [] },
    },
    {
      enabled: true,
      total_keys: 1,
      active_keys: 1,
      paused: [],
      http_400: { count: 0, window_sec: 600, threshold: 20, first_at: null, last_at: null, key_fingerprints: [] },
    },
  ]
  let idx = 0
  const sent = []
  const monitor = createNotifyMonitor({
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: {
        digest: false,
        pool_empty: false,
        pool_low: false,
        pool_recovered: false,
        revoked: false,
        invalid: false,
        jev_paused: true,
        jev_resumed: true,
        jev_http_400_burst: true,
      },
    },
    snapshot: async () => summarizePoolAvailability([]),
    jevSnapshot: () => jevStates[Math.min(idx++, jevStates.length - 1)],
    send: async (_msg, event) => {
      sent.push(event.type)
      return { ok: true }
    },
  })
  await monitor.runOnce()
  await monitor.runOnce()
  await monitor.runOnce()
  assert.deepEqual(sent, ['jev_paused', 'jev_resumed'])
})

test('7-stage noise engine: debounce, dedup, cooldown escalation, quiet hours, coalescing, and paired recovery', async () => {
  const { createNoiseEngine, isWithinQuietHours } = await import('../../src/lib/admin/notify/noise-engine.mjs')
  const engine = createNoiseEngine()
  const baseCfg = {
    timezone: 'Asia/Shanghai',
    cooldown_sec: 1800,
    anti_noise: {
      debounce_sec: 120,
      aggregate_window_sec: 30,
      escalation_multiplier: 1.5,
      quiet_hours: { enabled: false, start: '00:00', end: '08:00', allow_p0: true },
    },
  }

  // 1. Debounce: first seen -> suppressed_debounce; clears before debounce_sec -> NO recovery
  const t0 = Date.parse('2026-12-03T02:00:00Z')
  const sigA = {
    fingerprint: 'anthropic_400:2026-12-03T02',
    event_type: 'anthropic_400_burst',
    severity: 'p1',
    platform: 'anthropic',
    title: 'Anthropic 上游 400 突增',
    value: 24,
    debounce_sec: 60,
  }
  const r1 = engine.evaluate([sigA], { cfg: baseCfg, now: t0 })
  assert.equal(r1.sendBatches.length, 0)
  assert.equal(r1.decisions[0].decision, 'suppressed_debounce')

  const rSelfHeal = engine.evaluate([], { cfg: baseCfg, now: t0 + 30_000 })
  assert.equal(rSelfHeal.recoveries.length, 0, 'self-healed debounce must NOT emit recovery')

  // 2. Fires after debounce_sec, then dedups, then escalates on >=1.5x
  engine.evaluate([sigA], { cfg: baseCfg, now: t0 + 60_000 })
  const rFire = engine.evaluate([sigA], { cfg: baseCfg, now: t0 + 130_000 })
  assert.equal(rFire.sendBatches.length, 1)

  const rDedup = engine.evaluate([sigA], { cfg: baseCfg, now: t0 + 190_000 })
  assert.equal(rDedup.sendBatches.length, 0)
  assert.equal(rDedup.decisions[0].decision, 'suppressed_dedup')

  const rSmallInc = engine.evaluate([{ ...sigA, value: 30 }], { cfg: baseCfg, now: t0 + 250_000 })
  assert.equal(rSmallInc.sendBatches.length, 0)
  assert.equal(rSmallInc.decisions[0].decision, 'suppressed_cooldown')

  const rEscalate = engine.evaluate([{ ...sigA, value: 40 }], { cfg: baseCfg, now: t0 + 310_000 })
  assert.equal(rEscalate.sendBatches.length, 1, '>=1.5x worsening must escalate during cooldown')

  // 3. Paired recovery fires ONLY because sent_count > 0
  const rRec = engine.evaluate([], { cfg: baseCfg, now: t0 + 400_000 })
  assert.equal(rRec.recoveries.length, 1)
  assert.equal(rRec.recoveries[0].fingerprint, sigA.fingerprint)

  // 4. Quiet hours: 02:00 CST (18:00Z prev day) suppresses P1, allows P0
  const quietNow = Date.parse('2026-12-02T18:30:00Z') // 02:30 Asia/Shanghai
  assert.equal(isWithinQuietHours(quietNow, { enabled: true, start: '00:00', end: '08:00' }, 'Asia/Shanghai'), true)
  const quietCfg = {
    ...baseCfg,
    anti_noise: {
      ...baseCfg.anti_noise,
      quiet_hours: { enabled: true, start: '00:00', end: '08:00', allow_p0: true },
    },
  }
  const rQuiet = engine.evaluate(
    [
      { fingerprint: 'p1:test', event_type: 'platform_pool_low', severity: 'p1', platform: 'openai', debounce_sec: 0 },
      {
        fingerprint: 'p0:test',
        event_type: 'platform_pool_empty',
        severity: 'p0',
        platform: 'google',
        debounce_sec: 0,
      },
    ],
    { cfg: quietCfg, now: quietNow },
  )
  assert.equal(rQuiet.sendBatches.length, 1)
  assert.equal(rQuiet.sendBatches[0].events[0].fingerprint, 'p0:test')
  assert.equal(
    rQuiet.decisions.some((d) => d.decision === 'suppressed_quiet_hours'),
    true,
  )

  // Clearing quiet-suppressed P1 must NOT emit recovery (never sent!)
  const rQuietRec = engine.evaluate([], { cfg: quietCfg, now: quietNow + 60_000 })
  assert.equal(rQuietRec.recoveries.length, 1)
  assert.equal(rQuietRec.recoveries[0].fingerprint, 'p0:test')

  // 5. Batch coalescing merges simultaneous signals into 1 batch and audits secondary as merged
  const rCoalesce = engine.evaluate(
    [
      {
        fingerprint: 'batch:1',
        event_type: 'platform_pool_empty',
        severity: 'p0',
        platform: 'anthropic',
        debounce_sec: 0,
      },
      { fingerprint: 'batch:2', event_type: 'node_or_vm_down', severity: 'p0', platform: 'system', debounce_sec: 0 },
    ],
    { cfg: baseCfg, now: t0 + 900_000 },
  )
  assert.equal(rCoalesce.sendBatches.length, 1)
  assert.equal(rCoalesce.sendBatches[0].mergedCount, 2)
  assert.equal(
    rCoalesce.decisions.some((d) => d.decision === 'merged'),
    true,
  )
})

test('3-platform snapshot (incl. Gemini), today_revoked SSOT dedup, and Anthropic 400 dual metrics', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const { classifyPlatformAccounts, detectOperationalSignals, queryPeriodStats, queryTodayRevokedByPlatform } =
    await import('../../src/lib/admin/notify/snapshot.mjs')
  const { renderNotifyPreview } = await import('../../src/lib/admin/notify/templates.mjs')

  const db = new DatabaseSync(':memory:')
  db.exec(`
    CREATE TABLE slot_identities (slot_id TEXT PRIMARY KEY, provider TEXT);
    CREATE TABLE credential_lifecycles (
      lifecycle_id TEXT PRIMARY KEY, credential_key TEXT, provider TEXT, status TEXT, ended_at TEXT
    );
    CREATE TABLE usage_logs (
      id TEXT PRIMARY KEY, created_at TEXT, vm_id TEXT, model TEXT, status INTEGER,
      upstream_status INTEGER, error_code TEXT, total_cost REAL
    );
    CREATE TABLE request_attempts (
      id INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT, attempt_no INTEGER,
      vm_id TEXT, model TEXT, started_at TEXT, upstream_status INTEGER
    );
  `)

  const now = Date.parse('2026-12-03T04:00:00Z') // 12:00 CST
  const dayStartIso = '2026-12-02T16:00:00.000Z'
  // Same credential_key revoked twice today -> deduplicated to 1; yesterday's revoked excluded
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc1',
    'cred-a',
    'anthropic',
    'revoked',
    '2026-12-03T01:00:00.000Z',
  )
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc2',
    'cred-a',
    'anthropic',
    'revoked',
    '2026-12-03T02:00:00.000Z',
  )
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc3',
    'cred-old',
    'anthropic',
    'revoked',
    '2026-12-01T10:00:00.000Z',
  )
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc4',
    'cred-g',
    'gemini',
    'revoked',
    '2026-12-03T03:00:00.000Z',
  )
  // Banned status is also counted in today_revoked and deduplicated by credential_key across revoked/banned
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc5',
    'cred-a',
    'anthropic',
    'banned',
    '2026-12-03T03:10:00.000Z',
  )
  db.prepare(`INSERT INTO credential_lifecycles VALUES (?, ?, ?, ?, ?)`).run(
    'lc6',
    'cred-o-ban',
    'openai',
    'banned',
    '2026-12-03T03:20:00.000Z',
  )

  const todayRevoked = queryTodayRevokedByPlatform({ db, dayStartIso })
  assert.deepEqual(todayRevoked, { anthropic: 1, openai: 1, google: 1 })

  const platforms = classifyPlatformAccounts({
    vms: [
      { id: 'vm-a1', kind: 'anthropic', has_token: true, availability: { key: 'ok', usable: true } },
      { id: 'vm-a2', kind: 'anthropic', has_token: true, availability: { key: 'quota', usable: false } },
      {
        id: 'vm-a3',
        kind: 'anthropic',
        has_token: true,
        availability: { key: 'bad', usable: false, reason: 'oauth_revoked', probed_at: '2026-12-03T03:00:00Z' },
      },
      { id: 'vm-c1', kind: 'codex', has_token: true, availability: { key: 'ok', usable: true } },
    ],
    geminiEnvs: [
      { id: 'g-1', auth_state: 'authorized', enabled: true, healthy: true },
      { id: 'g-2', auth_state: 'authorized', enabled: true, healthy: true, quota_exhausted: true },
      {
        id: 'g-3',
        auth_state: 'authorized',
        enabled: true,
        healthy: true,
        unschedulable_reason: 'reauth_required',
        schedulable: false,
      },
    ],
    todayRevokedByPlatform: todayRevoked,
    now,
  })

  assert.equal(platforms.anthropic.valid, 1)
  assert.equal(platforms.anthropic.limited, 1)
  assert.equal(platforms.anthropic.invalid, 1)
  assert.equal(platforms.anthropic.today_revoked, 1)
  assert.equal(platforms.openai.valid, 1)
  assert.equal(platforms.google.valid, 1)
  assert.equal(platforms.google.limited, 1)
  assert.equal(platforms.google.invalid, 1)
  assert.equal(platforms.google.recoverable, 2) // 1 limited + 1 reauth_required
  assert.equal(platforms.google.today_revoked, 1)

  // Anthropic 400 dual metrics: 25 upstream attempts (request_attempts) vs 4 risk-audit (usage_logs)
  db.prepare(`INSERT INTO slot_identities VALUES ('vm-a1', 'anthropic')`).run()
  for (let i = 0; i < 4; i += 1) {
    db.prepare(`INSERT INTO usage_logs VALUES (?, ?, ?, ?, ?, ?, ?, ?)`).run(
      `u-${i}`,
      '2026-12-03T03:55:00.000Z',
      'vm-a1',
      'claude-sonnet-4-5',
      400,
      400,
      null,
      0.5,
    )
  }
  for (let i = 0; i < 25; i += 1) {
    db.prepare(
      `INSERT INTO request_attempts (request_id, attempt_no, vm_id, model, started_at, upstream_status) VALUES (?, 1, 'vm-a1', 'claude-sonnet-4-5', ?, 400)`,
    ).run(`req-${i}`, '2026-12-03T03:56:00.000Z')
  }

  const stats = queryPeriodStats({ db, sinceIso: dayStartIso, label: '今日' })
  assert.equal(stats.anthropic_400.upstream_total, 25)
  assert.equal(stats.anthropic_400.risk_audit, 4)

  const snap = {
    platforms,
    periods: { daily: stats },
    anthropic_400_recent: stats.anthropic_400,
    rpm: { total: 42, by_platform: { anthropic: 25, openai: 10, google: 7 } },
    servers: {
      count: 1,
      offline_count: 0,
      nodes: [{ id: 'local', name: 'local', online: true, cpu_pct: 32, mem_pct: 55, disk_pct: 41 }],
    },
  }
  const signals = detectOperationalSignals(
    snap,
    { thresholds: { anthropic_400_threshold: 20, anthropic_400_window_min: 10 } },
    now,
  )
  const a400Sig = signals.find((s) => s.event_type === 'anthropic_400_burst')
  assert.ok(a400Sig, 'must trigger anthropic_400_burst on upstream_total >= 20')
  assert.equal(a400Sig.value, 25)

  const preview = renderNotifyPreview('daily', snap, { timezone: 'Asia/Shanghai' }, { now })
  assert.match(preview.html, /Anthropic 400/)
  assert.match(preview.html, /上游全量/)
  assert.match(preview.html, /风控审计/)
  assert.equal(preview.parse_mode, 'HTML')
  db.close()
})

test('NotifyAuditRepo PG18 read/write, efficiency KPI math, and cursor pagination', async () => {
  const { NotifyAuditRepo } = await import('../../src/lib/db/repos/notify-audit-repo.mjs')
  const { db, pgPool, close } = await openTestDatabase({ prefix: 'notify_audit' })
  try {
    const repo = new NotifyAuditRepo(db, { pgPool })
    const now = Date.parse('2026-12-03T10:00:00Z')
    await repo.recordDeliveryAsync({
      created_at: '2026-12-03T09:10:00.000Z',
      category: 'incident',
      event_type: 'anthropic_400_burst',
      severity: 'p1',
      platform: 'anthropic',
      fingerprint: 'fp1',
      decision: 'sent',
      channel: 'telegram',
      title: 'Alert 1',
      latency_ms: 120,
    })
    await repo.recordDeliveryAsync({
      created_at: '2026-12-03T09:15:00.000Z',
      category: 'incident',
      event_type: 'anthropic_400_burst',
      severity: 'p1',
      platform: 'anthropic',
      fingerprint: 'fp1',
      decision: 'suppressed_debounce',
      channel: 'all',
      reason: 'debounce',
    })
    await repo.recordDeliveryAsync({
      created_at: '2026-12-03T09:20:00.000Z',
      category: 'incident',
      event_type: 'anthropic_400_burst',
      severity: 'p1',
      platform: 'anthropic',
      fingerprint: 'fp1',
      decision: 'suppressed_dedup',
      channel: 'all',
      reason: 'dedup',
    })
    await repo.recordDeliveryAsync({
      created_at: '2026-12-03T09:25:00.000Z',
      category: 'incident',
      event_type: 'server_resource_high',
      severity: 'p2',
      platform: 'system',
      fingerprint: 'fp2',
      decision: 'merged',
      channel: 'all',
      merged_count: 2,
    })
    await repo.recordDeliveryAsync({
      created_at: '2026-12-03T09:30:00.000Z',
      category: 'daily',
      event_type: 'report_daily',
      severity: 'info',
      platform: 'all',
      fingerprint: 'report:daily',
      decision: 'failed',
      channel: 'telegram',
      error_message: 'timeout',
    })

    await repo.upsertIncidentStateAsync({
      fingerprint: 'fp1',
      event_type: 'anthropic_400_burst',
      severity: 'p1',
      platform: 'anthropic',
      state: 'firing',
      first_seen_at: '2026-12-03T09:05:00.000Z',
      last_seen_at: '2026-12-03T09:20:00.000Z',
      last_sent_at: '2026-12-03T09:10:00.000Z',
      last_sent_value: 25,
      sent_count: 1,
    })

    const eff = await repo.getEfficiencyAsync({ range: '24h', now })
    assert.equal(eff.kpi.total_evaluated, 5)
    assert.equal(eff.kpi.sent, 1)
    assert.equal(eff.kpi.failed, 1)
    assert.equal(eff.kpi.noise_reduced, 3)
    assert.equal(eff.kpi.noise_reduction_rate, 0.6)
    assert.equal(eff.kpi.delivery_success_rate, 0.5)
    assert.equal(eff.kpi.active_incidents, 1)
    assert.equal(eff.series.length, 24)

    const suppressedOnly = await repo.listDeliveriesAsync({ decision: 'suppressed', limit: 10 })
    assert.equal(suppressedOnly.items.length, 2)

    const page1 = await repo.listDeliveriesAsync({ limit: 2 })
    assert.equal(page1.items.length, 2)
    assert.equal(page1.has_more, true)
    const page2 = await repo.listDeliveriesAsync({ limit: 2, cursor: page1.next_cursor })
    assert.equal(page2.items.length, 2)
  } finally {
    await close()
  }
})

test('Telegram client: HTML escaping, <=4096 chunking, 429 retry_after, and proxy credential redaction', async () => {
  const { escapeTelegramHtml, redactTelegramError, sendTelegramMessage, splitTelegramMessage } = await import(
    '../../src/lib/admin/notify/telegram-client.mjs'
  )

  assert.equal(escapeTelegramHtml('<b>a & b</b>'), '&lt;b&gt;a &amp; b&lt;/b&gt;')

  const longMsg = Array.from({ length: 120 }, (_, i) => `Line ${i}: ${'x'.repeat(50)}`).join('\n')
  const chunks = splitTelegramMessage(longMsg, 4096)
  assert.ok(chunks.length >= 2)
  for (const c of chunks) assert.ok(c.length <= 4096)

  const redacted = redactTelegramError(
    'Failed connecting via http://admin:supersecret@127.0.0.1:7890 for bot123456:AAsecretTokenXYZ',
    { bot_token: '123456:AAsecretTokenXYZ', proxy_url: 'http://admin:supersecret@127.0.0.1:7890' },
  )
  assert.equal(redacted.includes('supersecret'), false)
  assert.equal(redacted.includes('AAsecretTokenXYZ'), false)

  let calls = 0
  const sleeps = []
  const out = await sendTelegramMessage(
    {
      telegram: {
        enabled: true,
        bot_token: '123:ABC',
        chat_id: '-10012345',
        thread_id: '42',
        parse_mode: 'HTML',
        disable_notification_low: true,
      },
    },
    { html: '<b>Hello</b>', severity: 'info' },
    {
      skipRateLimit: true,
      sleep: async (ms) => sleeps.push(ms),
      fetch: async (_url, init) => {
        calls += 1
        const body = JSON.parse(init.body)
        assert.equal(body.parse_mode, 'HTML')
        assert.equal(body.message_thread_id, 42)
        assert.equal(body.disable_notification, true)
        if (calls === 1) {
          return {
            ok: false,
            status: 429,
            text: async () => JSON.stringify({ ok: false, parameters: { retry_after: 1 } }),
          }
        }
        return {
          ok: true,
          status: 200,
          text: async () => JSON.stringify({ ok: true, result: { message_id: 99 } }),
        }
      },
    },
  )
  assert.equal(calls, 2)
  assert.deepEqual(sleeps, [1000])
  assert.equal(out.ok, true)
  assert.deepEqual(out.message_ids, [99])
})

test('Telegram direct delivery uses IPv4 HTTPS while explicit proxies keep their agent', async (t) => {
  const https = await import('node:https')
  const { readFileSync } = await import('node:fs')
  const { once } = await import('node:events')
  const { sendTelegramMessage } = await import('../../src/lib/admin/notify/telegram-client.mjs')
  const received = []
  const server = https.createServer(
    {
      cert: readFileSync(new URL('../fixtures/tls/localhost-cert.pem', import.meta.url)),
      key: readFileSync(new URL('../fixtures/tls/localhost-key.pem', import.meta.url)),
    },
    (req, res) => {
      let body = ''
      req.on('data', (chunk) => {
        body += chunk
      })
      req.on('end', () => {
        received.push(JSON.parse(body))
        res.setHeader('content-type', 'application/json')
        res.end('{"ok":true,"result":{"message_id":123}}')
      })
    },
  )
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const request = https.default.request
  let expectedProxy = false
  t.mock.method(globalThis, 'fetch', async () => {
    throw new Error('unexpected native fetch')
  })
  t.mock.method(https.default, 'request', (options, callback) => {
    assert.equal(options.hostname, 'api.telegram.org')
    if (expectedProxy) {
      assert.equal(options.agent.constructor.name, 'HttpsProxyAgent')
    } else {
      assert.equal(options.agent.options.family, 4)
    }
    // Exercise real TLS and node-fetch body handling without contacting Telegram
    // or the configured proxy; only the destination changes in this fixture.
    return request(
      {
        ...options,
        hostname: '127.0.0.1',
        port: server.address().port,
        agent: false,
        rejectUnauthorized: false,
      },
      callback,
    )
  })
  try {
    for (const proxy_url of ['', 'http://127.0.0.1:12345']) {
      expectedProxy = Boolean(proxy_url)
      const out = await sendTelegramMessage(
        { telegram: { bot_token: '123:test-token', chat_id: '42', proxy_url } },
        { text: 'network delivery' },
        { skipRateLimit: true },
      )
      assert.deepEqual(out.message_ids, [123])
    }
    assert.equal(received.length, 2)
    assert.ok(received.every((body) => body.chat_id === '42' && body.text === 'network delivery'))
  } finally {
    server.closeAllConnections()
    await new Promise((resolve) => server.close(resolve))
  }
})

test('Telegram response body failures are reported without leaking the bot token', async () => {
  await assert.rejects(
    sendTelegramNotify(
      { telegram: { bot_token: '123:secret-token', chat_id: '42' } },
      { text: 'delivery' },
      {
        fetch: async (_url, options) => {
          assert.equal(options.timeout, 10_000)
          return {
            ok: true,
            status: 200,
            text: async () => {
              throw new Error('response timeout bot123:secret-token')
            },
          }
        },
      },
    ),
    (error) => {
      assert.match(error.message, /response timeout/)
      assert.doesNotMatch(error.message, /secret-token/)
      return true
    },
  )
})

test('Telegram network failures preserve safe nested connection causes', async () => {
  for (const cause of [
    { code: 'UND_ERR_CONNECT_TIMEOUT' },
    { code: 'ETIMEDOUT', errors: [{ code: 'ENETUNREACH' }, { code: 'ETIMEDOUT' }] },
  ]) {
    await assert.rejects(
      sendTelegramNotify(
        { telegram: { bot_token: '123:secret-token', chat_id: '42' } },
        { text: 'delivery' },
        {
          fetch: async () => {
            throw new TypeError('fetch failed bot123:secret-token', { cause })
          },
        },
      ),
      (error) => {
        assert.match(error.message, new RegExp(cause.code))
        if (cause.errors) assert.match(error.message, /ENETUNREACH/)
        assert.doesNotMatch(error.message, /secret-token/)
        return true
      },
    )
  }
})

// GET /api/panel/notify/efficiency and /api/panel/notify/deliveries read their
// query string from the panel handler's parsed URL; both used to reference an
// undeclared `u` and threw ReferenceError on every call.
function panelWith(notifyMonitor) {
  let response = null
  const panel = createPanelHandler({
    cfg: { paths: {} },
    routingConfig: { notify: {} },
    notifyMonitor,
    requireAuth(req) {
      req.panelUser = 'operator'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response = { status, body }
    },
  })
  return async (pathAndQuery) => {
    response = null
    await panel({ method: 'GET', headers: {}, url: pathAndQuery }, {}, new URL(pathAndQuery, 'http://localhost'))
    return response
  }
}

test('notify efficiency passes the range query to the monitor', async () => {
  const ranges = []
  const get = panelWith({
    getEfficiency(range) {
      ranges.push(range)
      return { range, totals: { sent: 3 } }
    },
  })
  const withRange = await get('/api/panel/notify/efficiency?range=7d')
  assert.equal(withRange.status, 200)
  assert.deepEqual(withRange.body, { ok: true, data: { range: '7d', totals: { sent: 3 } } })
  const defaulted = await get('/api/panel/notify/efficiency')
  assert.equal(defaulted.status, 200)
  assert.deepEqual(ranges, ['7d', '24h'])
})

test('notify deliveries passes every filter and the cursor to the monitor', async () => {
  const calls = []
  const get = panelWith({
    listDeliveries(filter) {
      calls.push(filter)
      return { items: [{ id: 1 }], next_cursor: 'c2', has_more: true }
    },
  })
  const res = await get('/api/panel/notify/deliveries?decision=sent&category=slot&channel=telegram&limit=20&cursor=c1')
  assert.equal(res.status, 200)
  assert.deepEqual(res.body.data, { items: [{ id: 1 }], next_cursor: 'c2', has_more: true })
  assert.deepEqual(calls, [{ decision: 'sent', category: 'slot', channel: 'telegram', limit: 20, cursor: 'c1' }])
  await get('/api/panel/notify/deliveries')
  assert.deepEqual(calls[1], { decision: '', category: '', channel: '', limit: 50, cursor: '' })
})

test('quiet-hour suppressed incident fires once after DND ends, snapshot works without slot_identities + upstream_type, and deliveries cursor preserves same-tick rows', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const fs = await import('node:fs')
  const path = await import('node:path')
  const { createNoiseEngine } = await import('../../src/lib/admin/notify/noise-engine.mjs')
  const { collectOperationalSnapshot, queryPeriodStats, queryTodayRevokedByPlatform } = await import(
    '../../src/lib/admin/notify/snapshot.mjs'
  )
  const { NotifyAuditRepo } = await import('../../src/lib/db/repos/notify-audit-repo.mjs')

  // 1. Quiet hours: steady-state P1 suppressed during 00:00-08:00 CST must still fire at 08:05 CST, then dedup
  const engine = createNoiseEngine()
  const quietCfg = {
    timezone: 'Asia/Shanghai',
    cooldown_sec: 1800,
    anti_noise: {
      debounce_sec: 60,
      aggregate_window_sec: 0,
      escalation_multiplier: 1.5,
      quiet_hours: { enabled: true, start: '00:00', end: '08:00', allow_p0: true },
    },
  }
  const diskSig = {
    fingerprint: 'host_disk:local',
    event_type: 'server_resource_high',
    severity: 'p1',
    platform: 'system',
    title: '主机磁盘高水位 · local',
    value: 88,
    debounce_sec: 60,
    cooldown_sec: 3600,
  }
  const tQuiet0 = Date.parse('2026-12-02T18:00:00Z') // 02:00 CST
  const qDebounce = engine.evaluate([diskSig], { cfg: quietCfg, now: tQuiet0 })
  assert.equal(qDebounce.sendBatches.length, 0)
  assert.equal(qDebounce.decisions[0].decision, 'suppressed_debounce')

  const qSuppressed1 = engine.evaluate([diskSig], { cfg: quietCfg, now: tQuiet0 + 70_000 })
  assert.equal(qSuppressed1.sendBatches.length, 0)
  assert.equal(qSuppressed1.decisions[0].decision, 'suppressed_quiet_hours')

  // Still inside quiet hours -> remains suppressed_quiet_hours (not mislabeled suppressed_dedup)
  const qSuppressed2 = engine.evaluate([diskSig], { cfg: quietCfg, now: tQuiet0 + 130_000 })
  assert.equal(qSuppressed2.sendBatches.length, 0)
  assert.equal(qSuppressed2.decisions[0].decision, 'suppressed_quiet_hours')

  // 08:05 CST (00:05Z) -> quiet hours ended, steady-state alert must fire once!
  const tAfterQuiet = Date.parse('2026-12-03T00:05:00Z')
  const qWakeFire = engine.evaluate([diskSig], { cfg: quietCfg, now: tAfterQuiet })
  assert.equal(qWakeFire.sendBatches.length, 1, 'steady-state incident held back by quiet hours must fire after DND')
  assert.equal(qWakeFire.sendBatches[0].events[0].fingerprint, 'host_disk:local')

  // Subsequent post-quiet tick deduplicates normally
  const qPostDedup = engine.evaluate([diskSig], { cfg: quietCfg, now: tAfterQuiet + 60_000 })
  assert.equal(qPostDedup.sendBatches.length, 0)
  assert.equal(qPostDedup.decisions[0].decision, 'suppressed_dedup')

  // 2. Snapshot without slot_identities / credential_lifecycles + upstream_type attribution
  const dbNoSlotIdent = new DatabaseSync(':memory:')
  dbNoSlotIdent.exec(`
    CREATE TABLE usage_logs (
      id TEXT PRIMARY KEY, created_at TEXT, vm_id TEXT, model TEXT, upstream_type TEXT,
      status INTEGER, upstream_status INTEGER, error_code TEXT, total_cost REAL
    );
    CREATE TABLE request_attempts (
      id INTEGER PRIMARY KEY AUTOINCREMENT, request_id TEXT, attempt_no INTEGER,
      vm_id TEXT, model TEXT, started_at TEXT, upstream_status INTEGER
    );
  `)
  const nowSnap = Date.parse('2026-12-03T04:00:00Z')
  const sinceIso = '2026-12-02T16:00:00.000Z'
  // Custom model names routed via API channels attributed via upstream_type
  dbNoSlotIdent
    .prepare(`INSERT INTO usage_logs VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`)
    .run('u1', '2026-12-03T03:59:30.000Z', 'channel:oai-1', 'deepseek-r1', 'openai', 200, 200, null, 1.25)
  dbNoSlotIdent
    .prepare(`INSERT INTO usage_logs VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`)
    .run('u2', '2026-12-03T03:59:40.000Z', 'channel:gem-1', 'custom-flash', 'gemini', 200, 200, null, 0.75)
  dbNoSlotIdent
    .prepare(`INSERT INTO usage_logs VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`)
    .run('u3', '2026-12-03T03:59:50.000Z', 'vm-01', 'claude-sonnet-4-6', 'anthropic', 400, 400, null, 0.5)
  dbNoSlotIdent
    .prepare(
      `INSERT INTO request_attempts (request_id, attempt_no, vm_id, model, started_at, upstream_status) VALUES ('r1', 1, 'vm-01', 'claude-sonnet-4-6', '2026-12-03T03:59:50.000Z', 400)`,
    )
    .run()
  dbNoSlotIdent
    .prepare(
      `INSERT INTO request_attempts (request_id, attempt_no, vm_id, model, started_at, upstream_status) VALUES ('r2', 2, 'vm-02', 'claude-sonnet-4-6', '2026-12-03T03:59:51.000Z', 400)`,
    )
    .run()

  assert.equal(queryTodayRevokedByPlatform({ db: dbNoSlotIdent, dayStartIso: sinceIso }), null)
  const syncStats = queryPeriodStats({ db: dbNoSlotIdent, sinceIso, label: '今日' })
  assert.equal(syncStats.requests_total, 3)
  assert.deepEqual(syncStats.requests_by_platform, { anthropic: 1, openai: 1, google: 1 })
  assert.deepEqual(syncStats.cost_by_platform, { anthropic: 0.5, openai: 1.25, google: 0.75 })
  assert.equal(syncStats.anthropic_400.risk_audit, 1)
  assert.equal(syncStats.anthropic_400.upstream_total, 2)

  const asyncSnap = await collectOperationalSnapshot({
    db: dbNoSlotIdent,
    now: nowSnap,
    includeLongPeriods: true,
    cfg: { timezone: 'Asia/Shanghai', thresholds: { anthropic_400_window_min: 5 } },
  })
  assert.equal(asyncSnap.periods.daily.requests_total, 3)
  assert.equal(asyncSnap.periods.weekly.requests_total, 3)
  assert.equal(asyncSnap.periods.monthly.requests_total, 3)
  assert.deepEqual(asyncSnap.rpm.by_platform, { anthropic: 1, openai: 1, google: 1 })
  assert.equal(asyncSnap.anthropic_400_recent.upstream_total, 2)
  dbNoSlotIdent.close()

  // 3. NotifyAuditRepo.listDeliveries composite cursor preserves all rows sharing identical created_at
  const { db: auditDb, pgPool: auditPgPool, close: closeAudit } = await openTestDatabase({ prefix: 'notify_cursor' })
  try {
    const repo = new NotifyAuditRepo(auditDb, { pgPool: auditPgPool })
    const sameTs = '2026-12-03T10:00:00.000Z'
    for (const id of ['deliv-1', 'deliv-2', 'deliv-3', 'deliv-4', 'deliv-5']) {
      await repo.recordDeliveryAsync({
        id,
        created_at: sameTs,
        category: 'incident',
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: 'anthropic',
        fingerprint: `fp:${id}`,
        decision: 'suppressed_debounce',
        channel: 'all',
      })
    }
    const collectedIds = []
    let cursor = ''
    while (true) {
      const page = await repo.listDeliveriesAsync({ limit: 2, cursor })
      collectedIds.push(...page.items.map((x) => x.id))
      if (!page.has_more) break
      cursor = page.next_cursor
    }
    assert.deepEqual(collectedIds, ['deliv-5', 'deliv-4', 'deliv-3', 'deliv-2', 'deliv-1'])
  } finally {
    await closeAudit()
  }
})

test('period stats read the real migrated usage_logs schema (created_at, not ts)', async () => {
  // Runs real PG18 migrations so a column rename cannot hide behind a hand-made table.
  const { queryPeriodStats, queryPeriodStatsAsync } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const { db, close } = await openTestDatabase({ prefix: 'notify_real_schema' })
  try {
    const at = (minutesAgo) => new Date(Date.parse('2026-12-03T04:00:00Z') - minutesAgo * 60_000).toISOString()
    const insert = db.prepare(
      'INSERT INTO usage_logs (id, request_id, model, vm_id, status, created_at, total_cost, upstream_type) VALUES (?, ?, ?, ?, ?, ?, ?, ?)',
    )
    insert.run('r1', 'q1', 'claude-opus-5-5', 'vm-01', 200, at(5), 1, null)
    insert.run('r2', 'q2', 'gemini-4-neon', 'gemini:acc1', 200, at(10), 2, null)
    insert.run('r3', 'q3', 'custom-model-x', '', 502, at(20), 0, 'openai')
    insert.run('r4', 'q4', 'claude-opus-5-5', 'vm-02', 200, at(180), 3, null) // before the window
    const sinceIso = at(60)
    for (const stats of [queryPeriodStats({ db, sinceIso }), await queryPeriodStatsAsync({ db, sinceIso })]) {
      assert.equal(stats.requests_total, 3)
      assert.deepEqual(stats.requests_by_platform, { anthropic: 1, openai: 1, google: 1 })
      assert.equal(stats.cost_total, 3)
    }
  } finally {
    await close()
  }
})

test('quota notify config normalizes scope, pool mode, thresholds, and independent event switches', () => {
  const n = normalizeNotifyConfig({
    quota_scope: 'invalid',
    pool_quota_mode: 'unknown',
    pool_quota_ratio_pct: 500,
    pool_quota_min_available: 0,
  })
  assert.equal(n.quota_scope, 'all')
  assert.equal(n.pool_quota_mode, 'exhausted')
  assert.equal(n.pool_quota_ratio_pct, 100)
  assert.equal(n.pool_quota_min_available, 1)
  assert.equal(n.events.account_quota_5h, false)
  assert.equal(n.events.account_quota_7d, false)
  assert.equal(n.events.account_quota_5h_recovered, false)
  assert.equal(n.events.account_quota_7d_recovered, false)
  assert.equal(n.events.pool_quota_5h, true)
  assert.equal(n.events.pool_quota_7d, true)
  assert.equal(n.events.pool_quota_5h_recovered, true)
  assert.equal(n.events.pool_quota_7d_recovered, true)

  const custom = normalizeNotifyConfig({
    quota_scope: 'hard_only',
    pool_quota_mode: 'ratio',
    pool_quota_ratio_pct: 60,
    pool_quota_min_available: 3,
    events: { account_quota_5h: true, pool_quota_7d: false },
  })
  assert.equal(custom.quota_scope, 'hard_only')
  assert.equal(custom.pool_quota_mode, 'ratio')
  assert.equal(custom.pool_quota_ratio_pct, 60)
  assert.equal(custom.pool_quota_min_available, 3)
  assert.equal(custom.events.account_quota_5h, true)
  assert.equal(custom.events.pool_quota_7d, false)
})

test('single account 5h/7d quota limit and recovery respect quota_scope and independent switches', () => {
  const okVm = {
    id: 'vm-1',
    email: 'a@example.com',
    has_token: true,
    availability: { key: 'ok', usable: true, accept: true, text: '可用' },
  }
  const safety5hVm = {
    id: 'vm-1',
    email: 'a@example.com',
    has_token: true,
    utilization_5h: 0.92,
    availability: {
      key: 'quota',
      usable: true,
      accept: false,
      text: '5h 限制',
      reason: 'quota_5h_safety',
      window: '5h',
      until: Date.parse('2026-12-03T12:00:00Z'),
    },
  }
  const hard7dVm = {
    id: 'vm-1',
    email: 'a@example.com',
    has_token: true,
    utilization_7d: 1,
    availability: {
      key: 'quota',
      usable: true,
      accept: false,
      text: '7d 限制',
      reason: 'quota_7d_header',
      window: '7d',
      until: Date.parse('2026-12-08T00:00:00Z'),
    },
  }
  const prev = summarizePoolAvailability([okVm])
  const nextSafety5h = summarizePoolAvailability([safety5hVm])
  const nextHard7d = summarizePoolAvailability([hard7dVm])

  const allCfg = normalizeNotifyConfig({
    quota_scope: 'all',
    events: {
      account_quota_5h: true,
      account_quota_7d: true,
      account_quota_5h_recovered: true,
      account_quota_7d_recovered: true,
    },
  })
  const ev5h = detectPoolNotifyEvents(prev, nextSafety5h, allCfg)
  assert.deepEqual(
    ev5h.map((e) => e.type),
    ['account_quota_5h'],
  )
  assert.equal(ev5h[0].quota_mode, 'safety')
  assert.equal(ev5h[0].utilization_pct, 92)
  const msg = formatNotifyMessage(ev5h[0], nextSafety5h, allCfg)
  assert.match(msg.text, /账号触达 5h 额度上限/)
  assert.match(msg.text, /安全线限制/)

  const hardOnlyCfg = normalizeNotifyConfig({
    quota_scope: 'hard_only',
    events: { account_quota_5h: true, account_quota_7d: true },
  })
  assert.deepEqual(detectPoolNotifyEvents(prev, nextSafety5h, hardOnlyCfg), [])
  assert.deepEqual(
    detectPoolNotifyEvents(prev, nextHard7d, hardOnlyCfg).map((e) => e.type),
    ['account_quota_7d'],
  )

  const rec5h = detectPoolNotifyEvents(nextSafety5h, prev, allCfg)
  assert.deepEqual(
    rec5h.map((e) => e.type),
    ['account_quota_5h_recovered'],
  )
})

test('group pool 5h/7d quota limit and recovery support exhausted, ratio, and min_available modes', () => {
  const mkVm = (id, limitedWin = null) => ({
    id,
    has_token: true,
    availability: limitedWin
      ? {
          key: 'quota',
          usable: true,
          accept: false,
          text: `${limitedWin} 限制`,
          reason: `quota_${limitedWin}_header`,
          window: limitedWin,
          until: Date.parse('2026-12-03T15:00:00Z'),
        }
      : { key: 'ok', usable: true, accept: true, text: '可用' },
  })
  const pools = [{ id: 'pool-1', name: '主力池', slug: 'main', member_ids: ['vm-1', 'vm-2'] }]
  const healthy = { ...summarizePoolAvailability([mkVm('vm-1'), mkVm('vm-2')]), pools }
  const halfLimited = { ...summarizePoolAvailability([mkVm('vm-1', '5h'), mkVm('vm-2')]), pools }
  const allLimited = { ...summarizePoolAvailability([mkVm('vm-1', '5h'), mkVm('vm-2', '5h')]), pools }

  const exhaustedCfg = normalizeNotifyConfig({ pool_quota_mode: 'exhausted' })
  assert.deepEqual(detectPoolNotifyEvents(healthy, halfLimited, exhaustedCfg), [])
  const exhaustedEv = detectPoolNotifyEvents(halfLimited, allLimited, exhaustedCfg)
  assert.deepEqual(
    exhaustedEv.map((e) => e.type),
    ['pool_quota_5h'],
  )
  assert.equal(exhaustedEv[0].pool_name, '主力池')
  assert.match(formatNotifyMessage(exhaustedEv[0], allLimited, exhaustedCfg).text, /分组池 主力池/)

  const recoveredEv = detectPoolNotifyEvents(allLimited, halfLimited, exhaustedCfg)
  assert.deepEqual(
    recoveredEv.map((e) => e.type),
    ['pool_quota_5h_recovered'],
  )

  const ratioCfg = normalizeNotifyConfig({ pool_quota_mode: 'ratio', pool_quota_ratio_pct: 50 })
  assert.deepEqual(
    detectPoolNotifyEvents(healthy, halfLimited, ratioCfg).map((e) => e.type),
    ['pool_quota_5h'],
  )

  const minCfg = normalizeNotifyConfig({ pool_quota_mode: 'min_available', pool_quota_min_available: 2 })
  assert.deepEqual(
    detectPoolNotifyEvents(healthy, halfLimited, minCfg).map((e) => e.type),
    ['pool_quota_5h'],
  )
})

test('quota notify cooldown is scoped per account and per group pool', async () => {
  const sent = []
  let now = 1_700_000_000_000
  let step = 0
  const mkVm = (id, limited) => ({
    id,
    has_token: true,
    availability: limited
      ? { key: 'quota', usable: true, accept: false, text: '5h 限制', reason: 'quota_5h_header', window: '5h' }
      : { key: 'ok', usable: true, accept: true, text: '可用' },
  })
  const monitor = createNotifyMonitor({
    now: () => now,
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: {
        digest: false,
        account_quota_5h: true,
        pool_quota_5h: false,
      },
    },
    snapshot: () => {
      step += 1
      if (step === 1) return summarizePoolAvailability([mkVm('vm-a', false), mkVm('vm-b', false)])
      if (step === 2) return summarizePoolAvailability([mkVm('vm-a', true), mkVm('vm-b', false)])
      return summarizePoolAvailability([mkVm('vm-a', true), mkVm('vm-b', true)])
    },
    send: async (_msg, event) => {
      sent.push(`${event.type}:${event.id}`)
      return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
    },
  })

  await monitor.runOnce()
  now += 10_000
  await monitor.runOnce()
  now += 10_000
  await monitor.runOnce()
  assert.deepEqual(sent, ['account_quota_5h:vm-a', 'account_quota_5h:vm-b'])
})

test('createSchedulerPoolSnapshot uses real migrated PG18 SchedulerPoolsRepo.list(), logs errors, and fires pool_quota_5h through monitor', async () => {
  const { close } = await openTestDatabase({ prefix: 'notify_pool_snap', global: true })
  try {
    const poolsRepo = new SchedulerPoolsRepo()
    const auditRepo = new NotifyAuditRepo()

    const enabledPool = poolsRepo.insert({ id: 'pool-prod', name: '生产主力池', slug: 'prod-main', enabled: true })
    poolsRepo.setMembers(enabledPool.id, [
      { node_type: 'codex_vm', node_id: 'vm-1', enabled: true },
      { node_type: 'claude_vm', node_id: 'vm-2', enabled: true },
      { node_type: 'codex_vm', node_id: 'vm-disabled', enabled: false },
      { node_type: 'gemini_env', node_id: 'gem-1', enabled: true },
    ])
    const disabledPool = poolsRepo.insert({ id: 'pool-off', name: '停用池', slug: 'disabled', enabled: false })
    poolsRepo.setMembers(disabledPool.id, [{ node_type: 'codex_vm', node_id: 'vm-1', enabled: true }])

    const poolSnapshot = createSchedulerPoolSnapshot(() => new SchedulerPoolsRepo())
    const snap = poolSnapshot()
    assert.deepEqual(snap, [
      {
        id: 'pool-prod',
        name: '生产主力池',
        slug: 'prod-main',
        member_ids: ['vm-1', 'vm-2'],
      },
    ])

    // Verify server.mjs wires createSchedulerPoolSnapshot into createNotifyMonitor
    const serverSrc = fs.readFileSync(new URL('../../src/server.mjs', import.meta.url), 'utf8')
    assert.match(serverSrc, /poolSnapshot:\s*createSchedulerPoolSnapshot\(\(\)\s*=>\s*new SchedulerPoolsRepo\(\)\)/)

    // Verify catch logs error instead of silently swallowing it
    const logged = []
    const brokenSnap = createSchedulerPoolSnapshot(
      () => ({
        list() {
          throw new Error('db_pool_list_boom')
        },
      }),
      {
        log: (...args) => logged.push(args.join(' ')),
      },
    )
    assert.deepEqual(brokenSnap(), [])
    assert.equal(logged.length, 1)
    assert.match(logged[0], /poolSnapshot failed.*db_pool_list_boom/)

    // Drive createNotifyMonitor over 2 ticks with real SchedulerPoolsRepo + real NotifyAuditRepo
    const sent = []
    let step = 0
    let now = 1_700_000_000_000
    const mkVm = (id, limited) => ({
      id,
      has_token: true,
      availability: limited
        ? { key: 'quota', usable: true, accept: false, text: '5h 限制', reason: 'quota_5h_header', window: '5h' }
        : { key: 'ok', usable: true, accept: true, text: '可用' },
    })
    const monitor = createNotifyMonitor({
      now: () => now,
      auditRepo,
      poolSnapshot,
      config: {
        enabled: true,
        cooldown_sec: 300,
        pool_quota_mode: 'exhausted',
        events: {
          digest: false,
          pool_empty: false,
          pool_low: false,
          account_quota_5h: false,
          pool_quota_5h: true,
        },
      },
      snapshot: () => {
        step += 1
        return summarizePoolAvailability([mkVm('vm-1', step >= 2), mkVm('vm-2', step >= 2)])
      },
      send: async (_msg, event) => {
        sent.push(`${event.type}:${event.pool_id}`)
        return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
      },
    })

    await monitor.runOnce()
    now += 60_000
    await monitor.runOnce()
    assert.deepEqual(sent, ['pool_quota_5h:pool-prod'])

    const audits = auditRepo.listDeliveries({ limit: 10 }).items || []
    assert.ok(
      audits.some((row) => row.fingerprint === 'pool_quota_5h:pool-prod'),
      `expected pool-scoped audit fingerprint, got: ${JSON.stringify(audits.map((r) => r.fingerprint))}`,
    )
  } finally {
    await close()
  }
})

test('quota limit notifications are edge-triggered even after cooldown expires while staying limited', async () => {
  const sent = []
  let now = 1_700_000_000_000
  let step = 0
  const mkVm = (id, limited) => ({
    id,
    has_token: true,
    availability: limited
      ? { key: 'quota', usable: true, accept: false, text: '5h 限制', reason: 'quota_5h_header', window: '5h' }
      : { key: 'ok', usable: true, accept: true, text: '可用' },
  })
  const pools = [{ id: 'pool-edge', name: '边沿测试池', slug: 'edge', member_ids: ['vm-1'] }]
  const monitor = createNotifyMonitor({
    now: () => now,
    poolSnapshot: () => pools,
    config: {
      enabled: true,
      cooldown_sec: 30,
      pool_quota_mode: 'exhausted',
      events: {
        digest: false,
        pool_empty: false,
        pool_low: false,
        account_quota_5h: true,
        pool_quota_5h: true,
      },
    },
    snapshot: () => {
      step += 1
      // Tick 1: healthy; Tick 2 & Tick 3: stays limited past cooldown
      return summarizePoolAvailability([mkVm('vm-1', step >= 2)])
    },
    send: async (_msg, event) => {
      sent.push(`${event.type}:${event.id || event.pool_id}`)
      return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
    },
  })

  await monitor.runOnce()
  now += 60_000
  await monitor.runOnce()
  // Advance well past cooldown_sec (30s) while state stays limited -> must NOT resend
  now += 600_000
  await monitor.runOnce()
  assert.deepEqual(sent, ['account_quota_5h:vm-1', 'pool_quota_5h:pool-edge'])
})

test('group pool quota cooldown and audit fingerprints are isolated per pool_id', async () => {
  const { close } = await openTestDatabase({ prefix: 'notify_dual_pool', global: true })
  try {
    const auditRepo = new NotifyAuditRepo()
    const sent = []
    let now = 1_700_000_000_000
    let step = 0
    const mkVm = (id, limited) => ({
      id,
      has_token: true,
      availability: limited
        ? { key: 'quota', usable: true, accept: false, text: '5h 限制', reason: 'quota_5h_header', window: '5h' }
        : { key: 'ok', usable: true, accept: true, text: '可用' },
    })
    const pools = [
      { id: 'pool-a', name: 'A池', slug: 'pool-a', member_ids: ['vm-a'] },
      { id: 'pool-b', name: 'B池', slug: 'pool-b', member_ids: ['vm-b'] },
    ]
    const monitor = createNotifyMonitor({
      now: () => now,
      auditRepo,
      poolSnapshot: () => pools,
      config: {
        enabled: true,
        cooldown_sec: 300,
        pool_quota_mode: 'exhausted',
        events: {
          digest: false,
          pool_empty: false,
          pool_low: false,
          account_quota_5h: false,
          pool_quota_5h: true,
        },
      },
      snapshot: () => {
        step += 1
        if (step === 1) return summarizePoolAvailability([mkVm('vm-a', false), mkVm('vm-b', false)])
        if (step === 2) return summarizePoolAvailability([mkVm('vm-a', true), mkVm('vm-b', false)])
        return summarizePoolAvailability([mkVm('vm-a', true), mkVm('vm-b', true)])
      },
      send: async (_msg, event) => {
        sent.push(`${event.type}:${event.pool_id}`)
        return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
      },
    })

    await monitor.runOnce()
    now += 10_000
    await monitor.runOnce()
    // Still inside 300s cooldown of pool-a; pool-b must fire independently
    now += 10_000
    await monitor.runOnce()
    assert.deepEqual(sent, ['pool_quota_5h:pool-a', 'pool_quota_5h:pool-b'])

    const fingerprints = new Set((auditRepo.listDeliveries({ limit: 10 }).items || []).map((row) => row.fingerprint))
    assert.ok(fingerprints.has('pool_quota_5h:pool-a'))
    assert.ok(fingerprints.has('pool_quota_5h:pool-b'))
  } finally {
    await close()
  }
})

test('30s credential revocation confirmation cancels if recovered and broadcasts once when persistent', async () => {
  let now = Date.parse('2026-12-08T10:00:00Z')
  let accountState = {
    id: 'codex-01',
    email: 'oai@example.com',
    platform: 'openai',
    chatgpt_plan_type: 'pro',
    has_token: true,
    availability: { key: 'ok', usable: true, text: '可用' },
  }
  let confirmCalls = 0
  const sentMessages = []

  const monitor = createNotifyMonitor({
    now: () => now,
    confirmWaitMs: 30_000,
    confirmCredential: async () => {
      confirmCalls += 1
      return { usable: accountState.availability.usable }
    },
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: {
        digest: false,
        pool_empty: false,
        pool_low: false,
        revoked: true,
        invalid: true,
      },
    },
    snapshot: () => summarizePoolAvailability([accountState], now),
    send: async (msg, ev) => {
      sentMessages.push({ msg, ev })
      return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
    },
  })

  // Baseline ok
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  // t=0: transient revocation -> enters 30s confirmation window, must NOT send yet
  now += 1_000
  accountState = {
    ...accountState,
    availability: { key: 'bad', usable: false, reason: 'invalid_grant', probed_at: new Date(now).toISOString() },
    cred_status: { key: 'bad', text: '已吊销' },
  }
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  // t=15s: still revoked during intermediate re-check -> wait until 30s
  now += 15_000
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  // t=22s: recovers inside 30s window -> confirmation cancelled, 0 broadcasts
  now += 7_000
  accountState = {
    id: 'codex-01',
    email: 'oai@example.com',
    platform: 'openai',
    chatgpt_plan_type: 'pro',
    has_token: true,
    availability: { key: 'ok', usable: true, text: '可用' },
  }
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  // t=40s: real revocation stays bad across t=40s, t=55s, t=71s (>30s) -> confirmed and sent ONCE without slot prefix
  now += 18_000
  const revokedAtIso = new Date(now).toISOString()
  accountState = {
    id: 'codex-01',
    email: 'oai@example.com',
    platform: 'openai',
    chatgpt_plan_type: 'pro',
    has_token: true,
    availability: { key: 'bad', usable: false, reason: 'invalid_grant', probed_at: revokedAtIso },
    cred_status: { key: 'bad', text: '已吊销' },
  }
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  now += 15_000
  await monitor.runOnce()
  assert.equal(sentMessages.length, 0)

  now += 16_000
  await monitor.runOnce()
  assert.equal(sentMessages.length, 1)
  assert.ok(confirmCalls >= 1)
  assert.doesNotMatch(sentMessages[0].msg.text, /codex-01|OpenAI · Pro ·|2026-12-08/)
  assert.match(sentMessages[0].msg.text, /oai@example\.com \(Pro\) · 已吊销/)

  // Further checks while still revoked must NOT repeat
  now += 600_000
  await monitor.runOnce()
  assert.equal(sentMessages.length, 1)
})

test('operational mode avoids duplicate pipelines, P0 cooldown spam, and includes multi-disk + pools + timestamps', async () => {
  const { collectOperationalSnapshot, collectServerSnapshot } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const { renderIncidentMessage, renderReportMessage } = await import('../../src/lib/admin/notify/templates.mjs')
  let now = Date.parse('2026-12-08T12:00:00Z')
  const sent = []

  // Verify localDisk_pct fix (uses disk_pct and multi-disk max)
  const servers = collectServerSnapshot({
    hostStatsFn: () => ({ cpu_pct: 12.3, mem_pct: 41.2 }),
    localDiskFn: () => ({ disk_total: 1000, disk_used: 320, disk_pct: 32.0 }),
    localDisksFn: () => [
      { mount: '/', total: 1000, used: 320, pct: 32.0 },
      { mount: '/mnt/data', total: 2000, used: 1840, pct: 92.0 },
    ],
  })
  assert.equal(servers.nodes[0].disk_pct, 92)
  assert.equal(servers.nodes[0].disks.length, 2)

  // In-memory incident state store to prove persistent dedup across P0 & digest restart
  const stateMap = new Map()
  const repo = {
    getIncidentState: (fp) => stateMap.get(fp) || null,
    listIncidentStates: ({ state } = {}) => [...stateMap.values()].filter((r) => (!state ? true : r.state === state)),
    upsertIncidentState: (r) => {
      stateMap.set(r.fingerprint, { ...r })
      return r
    },
    recordDelivery: () => {},
    getSummary: () => ({ total_evaluated: 0, sent: 0, noise_reduced: 0, noise_reduction_rate: 0 }),
    pruneDeliveries: () => {},
  }

  const vms = [
    {
      id: 'claude-slot-1',
      email: 'a@x.com',
      platform: 'anthropic',
      verified_subscription: { subscription_type: 'max' },
      has_token: true,
      availability: { key: 'bad', usable: false, reason: 'invalid_grant', probed_at: '2026-12-08T11:30:00Z' },
    },
    {
      id: 'codex-slot-9',
      email: 'oai@x.com',
      codex_kernel: true,
      chatgpt_plan_type: 'plus',
      has_token: true,
      availability: { key: 'ok', usable: true },
    },
  ]
  const pools = [
    {
      id: 'pool-main',
      name: '主力调度池',
      slug: 'main',
      member_ids: ['claude-slot-1', 'codex-slot-9'],
    },
  ]
  Object.defineProperty(pools[0], 'all_members', {
    value: [
      { id: 'claude-slot-1', node_type: 'claude_vm' },
      { id: 'codex-slot-9', node_type: 'codex_vm' },
      { id: 'gem-slot-3', node_type: 'gemini_env' },
    ],
    enumerable: false,
  })

  const buildOpSnap = (base) =>
    collectOperationalSnapshot({
      baseSnapshot: base,
      geminiScheduler: {
        listEnvironments: () => [{ id: 'gem-slot-3', email: 'gem@x.com', auth_state: 'authorized', plan: 'ultra' }],
      },
      hostStatsFn: () => ({ cpu_pct: 12.3, mem_pct: 41.2 }),
      localDiskFn: () => ({ disk_total: 1000, disk_used: 320, disk_pct: 32.0 }),
      localDisksFn: () => [
        { mount: '/', total: 1000, used: 320, pct: 32.0 },
        { mount: '/mnt/data', total: 2000, used: 1840, pct: 92.0 },
      ],
      now,
    })

  const opSnap = await buildOpSnap({
    ...summarizePoolAvailability(vms, now),
    pools,
    ...(() => {
      const o = {}
      return o
    })(),
  })
  // Verify renderReportMessage output: pool overview counts (no member emails), compact today-only issues (max 3), multi-disk
  const reportSnap = {
    ...opSnap,
    issue_accounts: [
      ...(opSnap.issue_accounts || []),
      {
        platform: 'openai',
        plan: 'Plus',
        email: 'today2@x.com',
        revoked: true,
        status: '已吊销',
        issue_at: '2026-12-08T10:00:00Z',
      },
      {
        platform: 'google',
        plan: 'Pro',
        email: 'today3@x.com',
        invalid: true,
        status: '已失效',
        issue_at: '2026-12-08T09:00:00Z',
      },
      {
        platform: 'anthropic',
        plan: 'Pro',
        email: 'today4@x.com',
        invalid: true,
        status: '已失效',
        issue_at: '2026-12-08T08:00:00Z',
      },
      {
        platform: 'openai',
        plan: 'Team',
        email: 'old-hist@x.com',
        revoked: true,
        status: '已吊销',
        issue_at: '2026-12-05T10:00:00Z',
      },
    ],
  }
  const report = renderReportMessage('daily', reportSnap, { timezone: 'Asia/Shanghai' }, { now })
  assert.match(report.text, /调度池概览/)
  assert.match(report.text, /主力调度池：2\/3 可用/)
  assert.doesNotMatch(report.text, /oai@x\.com|gem@x\.com|old-hist@x\.com|today4@x\.com|2026-12-08 19:30:00/)
  assert.match(report.text, /今日新增异常/)
  assert.match(report.text, /a@x\.com \(Max\) · 已吊销/)
  assert.match(report.text, /另有 1 个，详见通知看板/)
  assert.match(report.text, /DISK \/ 32% · \/mnt\/data 92%/)
  assert.doesNotMatch(report.text, /claude-slot-1|codex-slot-9|gem-slot-3/)

  // Verify operational monitor emits P0 pool_empty at most ONCE (no duplicate pipeline, no cooldown repeat)
  const makeMonitor = () =>
    createNotifyMonitor({
      now: () => now,
      auditRepo: repo,
      confirmWaitMs: 30_000,
      poolSnapshot: () => pools,
      operationalSnapshot: ({ baseSnapshot, cfg }) =>
        collectOperationalSnapshot({
          baseSnapshot,
          cfg,
          hostStatsFn: () => ({ cpu_pct: 10, mem_pct: 40 }),
          localDiskFn: () => ({ disk_pct: 30 }),
          now,
        }),
      config: {
        enabled: true,
        cooldown_sec: 300,
        digest_sec: 21600,
        events: { digest: true, pool_empty: true, pool_low: true, server_resource_high: false },
      },
      snapshot: () => {
        const s = summarizePoolAvailability([vms[0]], now)
        Object.defineProperty(s, 'raw_vms', { value: [vms[0]], enumerable: false })
        return s
      },
      send: async (msg) => {
        sent.push(msg)
        return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
      },
    })

  const m1 = makeMonitor()
  await m1.runOnce()
  // Boot digest sent once (anomalies exist via operational pool), pool_empty still in 30s debounce
  assert.equal(sent.length, 1)

  // +31s: operational pool_empty fires ONCE (never fires Pipeline A's legacy pool_empty) and preserves isolated compact issue_accounts
  now += 31_000
  await m1.runOnce()
  assert.equal(sent.length, 2)
  assert.doesNotMatch(sent[1].text, /claude-slot-1|入池账号|调度池概览|2026-12-08 19:30:00/)
  assert.match(sent[1].text, /Anthropic/)
  assert.match(sent[1].text, /a@x\.com \(Max\) · 已吊销/)

  // +1000s (> cooldown_sec 300s): P0 must NOT repeat on cooldown!
  now += 1_000_000
  await m1.runOnce()
  assert.equal(sent.length, 2)

  // Simulated restart inside digest_sec (21600s): hydrated state prevents boot digest or P0 duplicate!
  const m2 = makeMonitor()
  now += 10_000
  await m2.runOnce()
  assert.equal(sent.length, 2)

  // Incident render isolation check: non-account alerts do not dump pool members or historical invalid accounts
  const incBurst = renderIncidentMessage(
    [
      {
        event_type: 'anthropic_400_burst',
        severity: 'p1',
        title: 'Anthropic 上游 400 突增',
        details: ['近 10 分钟上游全量 400: 26 次'],
      },
    ],
    opSnap,
  )
  assert.doesNotMatch(incBurst.text, /入池账号|调度池概览|吊销 \/ 失效账号|a@x\.com|oai@x\.com|gem@x\.com/)

  // Account incident with explicit issue_accounts uses compact line and still omits pools
  const incAcc = renderIncidentMessage(
    [
      {
        event_type: 'revoked',
        severity: 'p1',
        title: 'Anthropic 凭证吊销（30s 复核确认）',
        issue_accounts: [
          { platform: 'anthropic', plan: 'Max', email: 'a@x.com', status: '已吊销', issue_at: '2026-12-08T11:30:00Z' },
        ],
      },
    ],
    opSnap,
  )
  assert.match(incAcc.text, /a@x\.com \(Max\) · 已吊销/)
  assert.doesNotMatch(incAcc.text, /入池账号|调度池概览|Anthropic · Max · a@x\.com|2026-12-08 19:30:00/)
})

test('NotifyAuditRepo preserves first_seen_at when omitted across sync and async PG18 upserts and guards blank fingerprints and NaN values', {
  skip: !getTestPgUrl(),
}, async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_notify_audit' })
  try {
    const { db, pgPool } = tdb
    const repo = new NotifyAuditRepo(db, { pgPool })

    // 1. Blank fingerprint guards in sync and async upsert/delete
    assert.equal(repo.upsertIncidentState({ fingerprint: '   ' }), null)
    assert.equal(await repo.upsertIncidentStateAsync({ fingerprint: '' }), null)
    assert.equal(repo.deleteIncidentState('  '), false)
    assert.equal(await repo.deleteIncidentStateAsync(''), false)

    // 2. Sync upsert preserves original first_seen_at when omitted and normalizes NaN / fractional sent_count
    const syncInit = repo.upsertIncidentState({
      fingerprint: 'pool_empty:main',
      event_type: 'pool_empty',
      severity: 'p0',
      state: 'firing',
      first_seen_at: '2026-12-08T01:00:00.000Z',
      last_seen_at: '2026-12-08T01:00:00.000Z',
      last_sent_value: Number.NaN,
      sent_count: 1.7,
    })
    assert.equal(syncInit.first_seen_at, '2026-12-08T01:00:00.000Z')
    assert.equal(syncInit.last_sent_value, null)
    assert.equal(syncInit.sent_count, 2)

    const syncNext = repo.upsertIncidentState({
      fingerprint: 'pool_empty:main',
      event_type: 'pool_empty',
      severity: 'p0',
      state: 'resolved',
      last_seen_at: '2026-12-08T02:15:00.000Z',
      resolved_at: '2026-12-08T02:15:00.000Z',
      sent_count: 2,
    })
    assert.equal(syncNext.first_seen_at, '2026-12-08T01:00:00.000Z')
    assert.equal(syncNext.resolved_at, '2026-12-08T02:15:00.000Z')
    assert.equal(repo.deleteIncidentState('  pool_empty:main  '), true)

    // 3. Async PG18 upsert preserves original first_seen_at when omitted and updates when explicit
    const asyncInit = await repo.upsertIncidentStateAsync({
      fingerprint: 'pg_inc_1',
      event_type: 'pool_empty',
      severity: 'p0',
      state: 'firing',
      first_seen_at: '2026-12-08T01:00:00.000Z',
      last_seen_at: '2026-12-08T01:00:00.000Z',
      last_sent_value: Number.NaN,
      sent_count: 2.6,
    })
    assert.equal(asyncInit.first_seen_at, '2026-12-08T01:00:00.000Z')
    assert.equal(asyncInit.last_sent_value, null)
    assert.equal(asyncInit.sent_count, 3)

    const asyncNext = await repo.upsertIncidentStateAsync({
      fingerprint: 'pg_inc_1',
      event_type: 'pool_empty',
      severity: 'p0',
      state: 'resolved',
      last_seen_at: '2026-12-08T02:30:00.000Z',
      resolved_at: '2026-12-08T02:30:00.000Z',
      sent_count: 3,
    })
    assert.equal(asyncNext.first_seen_at, '2026-12-08T01:00:00.000Z')
    assert.equal(asyncNext.resolved_at, '2026-12-08T02:30:00.000Z')
    assert.equal(await repo.deleteIncidentStateAsync(' pg_inc_1 '), true)
  } finally {
    await tdb.close()
  }
})

const EXPIRY_DAY_MS = 86_400_000

test('normalizeNotifyConfig includes expiry defaults and clamps warn-day thresholds', () => {
  const def = normalizeNotifyConfig({})
  assert.equal(def.events.subscription_expiring, true)
  assert.equal(def.events.api_key_expiring, true)
  assert.equal(def.events.crag_license_expiring, true)
  assert.equal(def.thresholds.subscription_expiry_warn_days, DEFAULT_NOTIFY.thresholds.subscription_expiry_warn_days)
  assert.equal(def.thresholds.api_key_expiry_warn_days, DEFAULT_NOTIFY.thresholds.api_key_expiry_warn_days)
  assert.equal(def.thresholds.crag_license_expiry_warn_days, DEFAULT_NOTIFY.thresholds.crag_license_expiry_warn_days)

  const custom = normalizeNotifyConfig({
    events: { subscription_expiring: false, api_key_expiring: true, crag_license_expiring: false },
    thresholds: {
      subscription_expiry_warn_days: 0,
      api_key_expiry_warn_days: 999,
      crag_license_expiry_warn_days: 30,
    },
  })
  assert.equal(custom.events.subscription_expiring, false)
  assert.equal(custom.events.api_key_expiring, true)
  assert.equal(custom.events.crag_license_expiring, false)
  assert.equal(custom.thresholds.subscription_expiry_warn_days, 1)
  assert.equal(custom.thresholds.api_key_expiry_warn_days, 365)
  assert.equal(custom.thresholds.crag_license_expiry_warn_days, 30)

  // Every threshold clamps to 1..365 and falls back to its own default when unusable.
  for (const key of ['subscription_expiry_warn_days', 'api_key_expiry_warn_days', 'crag_license_expiry_warn_days']) {
    const read = (value) => normalizeNotifyConfig({ thresholds: { [key]: value } }).thresholds[key]
    assert.equal(read(0), 1, `${key} lower bound`)
    assert.equal(read(1), 1, `${key} at lower bound`)
    assert.equal(read(365), 365, `${key} at upper bound`)
    assert.equal(read(366), 365, `${key} upper bound`)
    assert.equal(read('abc'), DEFAULT_NOTIFY.thresholds[key], `${key} default`)
  }

  // A panel save keeps the new keys and leaves the untouched ones alone.
  const saved = publicNotifyConfig(
    mergeNotifyConfig(def, { thresholds: { api_key_expiry_warn_days: 3 }, events: { api_key_expiring: false } }),
  )
  assert.equal(saved.thresholds.api_key_expiry_warn_days, 3)
  assert.equal(saved.thresholds.crag_license_expiry_warn_days, 14)
  assert.equal(saved.events.api_key_expiring, false)
  assert.equal(saved.events.subscription_expiring, true)
})

test('parseExpiryTimestampMs reads a date-only value as the end of that day in the notify zone and rejects impossible dates', async () => {
  const { parseExpiryTimestampMs } = await import('../../src/lib/admin/notify/snapshot.mjs')
  // 2026-12-20 is valid through 23:59:59.999 Shanghai time (= 15:59:59.999Z), not UTC end of day.
  assert.equal(parseExpiryTimestampMs('2026-12-20'), Date.parse('2026-12-20T15:59:59.999Z'))
  assert.equal(parseExpiryTimestampMs('2026-12-20', 'Asia/Shanghai'), Date.parse('2026-12-20T15:59:59.999Z'))
  assert.equal(parseExpiryTimestampMs('2026-12-20', 'UTC'), Date.parse('2026-12-20T23:59:59.999Z'))
  assert.equal(parseExpiryTimestampMs('2026-12-20', 'America/Los_Angeles'), Date.parse('2026-12-21T07:59:59.999Z'))
  // Date.parse alone would roll these over into the next month.
  assert.equal(parseExpiryTimestampMs('2026-02-30'), null)
  assert.equal(parseExpiryTimestampMs('2027-02-29'), null)
  assert.equal(parseExpiryTimestampMs('2026-13-01'), null)
  assert.equal(parseExpiryTimestampMs('2028-02-29', 'UTC'), Date.parse('2028-02-29T23:59:59.999Z'))
  assert.equal(parseExpiryTimestampMs('2026-12-20T12:00:00Z'), Date.parse('2026-12-20T12:00:00Z'))
  assert.equal(parseExpiryTimestampMs(1_800_000_000), 1_800_000_000_000)
  assert.equal(parseExpiryTimestampMs(1_800_000_000_000), 1_800_000_000_000)
  for (const bad of ['', null, undefined, 0, -5, Number.NaN, 'not-a-date', {}]) {
    assert.equal(parseExpiryTimestampMs(bad), null, String(bad))
  }
})

test('collectExpirySnapshot gathers subscriptions, active API keys, and deduplicates shared CRAG licenses', async () => {
  const { collectExpirySnapshot } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const input = {
    vmList: [
      { id: 'gpt-1', kind: 'codex', email: 'a@example.com', subscription_expires_at: '2026-12-15' },
      {
        id: 'gpt-disabled',
        kind: 'codex',
        enabled: false,
        email: 'off@example.com',
        subscription_expires_at: '2026-12-10',
      },
      // The same slot listed twice is one subscription.
      { id: 'gpt-1', kind: 'codex', email: 'a@example.com', subscription_expires_at: '2026-12-15' },
    ],
    geminiEnvs: [
      { id: 'gem-1', auth_state: 'authorized', email: 'g@example.com' },
      { id: 'gem-off', auth_state: 'disabled', email: 'goff@example.com', subscription_expires_at: '2026-12-10' },
      { id: 'gem-swapped', auth_state: 'authorized', email: 'new@example.com' },
    ],
    geminiSlotPrefs: {
      get(id) {
        if (id === 'gem-1') {
          return { subscription_expires_at: '2026-12-12', subscription_expires_account: 'g@example.com' }
        }
        // A manual date saved for another account must not carry over to the account now on the slot.
        if (id === 'gem-swapped') {
          return { subscription_expires_at: '2026-12-11', subscription_expires_account: 'old@example.com' }
        }
        return null
      },
    },
    apiKeyStore: {
      async listAsync() {
        return [
          {
            id: 'k1',
            name: 'Prod Key',
            key_prefix: 'sk-vm-1234',
            status: 'active',
            expires_at: '2026-12-14T00:00:00Z',
          },
          { id: 'k2', name: 'Disabled Key', status: 'disabled', expires_at: '2026-12-10T00:00:00Z' },
          { id: 'k3', name: 'No Expiry', status: 'active', expires_at: null },
        ]
      },
    },
    cragLicensesFn: () => [
      { vm_id: 'claude-01', license_id: 'lic-shared', status: 'valid', valid: true, expires_at: 1_800_000_000 },
      { vm_id: 'claude-02', license_id: 'lic-shared', status: 'valid', valid: true, expires_at: 1_800_000_000 },
      { vm_id: 'claude-03', license_id: null, status: 'absent', valid: false, expires_at: null },
      { vm_id: 'claude-04', license_id: 'lic-bad', status: 'invalid', valid: false, expires_at: 1_800_000_000 },
      { vm_id: 'claude-05', license_id: 'lic-early', status: 'not_yet_valid', valid: false, expires_at: 1_800_000_000 },
    ],
  }
  const expiry = await collectExpirySnapshot(input)

  assert.equal(expiry.subscriptions.length, 2)
  assert.deepEqual(expiry.subscriptions.map((s) => `${s.platform}:${s.id}`).sort(), ['google:gem-1', 'openai:gpt-1'])
  assert.equal(expiry.api_keys.length, 1)
  assert.equal(expiry.api_keys[0].id, 'k1')
  assert.equal(expiry.api_keys[0].name, 'Prod Key')
  assert.equal(expiry.crag_licenses.length, 1)
  assert.equal(expiry.crag_licenses[0].license_id, 'lic-shared')
  assert.deepEqual(expiry.crag_licenses[0].vm_ids, ['claude-01', 'claude-02'])
  assert.equal(expiry.crag_licenses[0].slot_count, 2)

  // A host subscription entitlement has one expiry for every seat; its per-seat license ids must not
  // become one notice (and one recovery) per slot. Another host stays a separate item.
  const host = 'a'.repeat(64)
  const hosted = await collectExpirySnapshot({
    cragLicensesFn: () => [
      {
        vm_id: 'c1',
        scope: 'host',
        host_id: host,
        license_id: `${host}:1`,
        status: 'valid',
        expires_at: 1_800_000_000,
      },
      {
        vm_id: 'c2',
        scope: 'host',
        host_id: host,
        license_id: `${host}:2`,
        status: 'valid',
        expires_at: 1_800_000_000,
      },
      {
        vm_id: 'c3',
        scope: 'host',
        host_id: host,
        license_id: `${host}:3`,
        status: 'expired',
        expires_at: 1_800_000_000,
      },
      {
        vm_id: 'c4',
        scope: 'host',
        host_id: 'b'.repeat(64),
        license_id: `${'b'.repeat(64)}:1`,
        status: 'valid',
        expires_at: 1_800_000_000,
      },
    ],
  })
  assert.equal(hosted.crag_licenses.length, 2)
  assert.deepEqual(hosted.crag_licenses[0].vm_ids, ['c1', 'c2', 'c3'])
  assert.equal(hosted.crag_licenses[0].label, '主机订阅 aaaaaaaa')
  assert.doesNotMatch(JSON.stringify(hosted), new RegExp(host))

  // A disabled event does not read its source at all (no per-tick license scan or key listing).
  let reads = 0
  const skipped = await collectExpirySnapshot({
    ...input,
    apiKeyStore: { listAsync: async () => ((reads += 1), []) },
    cragLicensesFn: () => ((reads += 1), []),
    events: { subscription_expiring: false, api_key_expiring: false, crag_license_expiring: false },
  })
  assert.equal(reads, 0)
  assert.deepEqual(skipped, { subscriptions: [], api_keys: [], crag_licenses: [] })
  const onlyKeys = await collectExpirySnapshot({
    ...input,
    events: { api_key_expiring: false, crag_license_expiring: false },
  })
  assert.equal(onlyKeys.subscriptions.length, 2)
  assert.equal(onlyKeys.api_keys.length, 0)
  assert.equal(onlyKeys.crag_licenses.length, 0)
})

test('expiry notices name a key by name and prefix only and never carry its secret', async () => {
  const { collectExpirySnapshot, detectOperationalSignals } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const { renderIncidentMessage } = await import('../../src/lib/admin/notify/templates.mjs')
  const { publicKeyView } = await import('../../src/lib/admin/api-keys.mjs')
  const now = Date.parse('2026-12-09T00:00:00Z')
  const plain = 'sk-vm-SECRETBODYSECRETBODYzQ9x'
  // The real list projection: a stored record in, the panel view out.
  const view = publicKeyView(
    {
      id: 'key_abc',
      name: 'Prod <b>Key</b>',
      key: plain,
      key_prefix: plain.slice(0, 10),
      key_suffix: plain.slice(-4),
      status: 'active',
      expires_at: new Date(now + 2 * EXPIRY_DAY_MS).toISOString(),
    },
    { reveal: false },
  )
  const expiry = await collectExpirySnapshot({ apiKeys: [view] })
  assert.deepEqual(Object.keys(expiry.api_keys[0]).sort(), ['expires_at', 'expires_at_ms', 'id', 'key_prefix', 'name'])
  const cfg = normalizeNotifyConfig({})
  const signals = detectOperationalSignals({ expiry }, cfg, now)
  assert.equal(signals.length, 1)
  const msg = renderIncidentMessage(signals, {}, cfg)
  for (const text of [JSON.stringify(expiry), JSON.stringify(signals), msg.html, msg.text]) {
    assert.doesNotMatch(text, /SECRETBODY|zQ9x/)
  }
  assert.match(msg.text, /Prod/)
  assert.match(msg.text, /sk-vm-SECR…/)
  // The name is escaped, not injected as markup.
  assert.doesNotMatch(msg.html, /<b>Key<\/b>/)
})

test('detectOperationalSignals emits tiered expiry signals and respects event toggles', async () => {
  const { detectOperationalSignals } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const now = Date.parse('2026-12-09T00:00:00Z')
  const snapshot = {
    expiry: {
      subscriptions: [
        { id: 's-ok', label: 'ok@ex.com', platform: 'openai', expires_at_ms: now + 30 * EXPIRY_DAY_MS },
        { id: 's-warn', label: 'warn@ex.com', platform: 'openai', expires_at_ms: now + 5 * EXPIRY_DAY_MS },
        { id: 's-urgent', label: 'urgent@ex.com', platform: 'google', expires_at_ms: now + 2 * EXPIRY_DAY_MS },
        { id: 's-exp', label: 'exp@ex.com', platform: 'anthropic', expires_at_ms: now - 1 * EXPIRY_DAY_MS },
        // The window is the configured threshold, not a constant: 8 days is outside the default 7.
        { id: 's-edge-out', label: 'out@ex.com', platform: 'openai', expires_at_ms: now + 8 * EXPIRY_DAY_MS },
      ],
      api_keys: [
        { id: 'k-ok', name: 'LongKey', expires_at_ms: now + 20 * EXPIRY_DAY_MS },
        { id: 'k-warn', name: 'WarnKey', key_prefix: 'sk-vm-abcd', expires_at_ms: now + 6 * EXPIRY_DAY_MS },
        { id: 'k-exp', name: 'ExpKey', expires_at_ms: now - 2 * EXPIRY_DAY_MS },
      ],
      crag_licenses: [
        {
          id: 'lic-ok',
          license_id: 'lic-ok',
          label: 'lic-ok',
          vm_ids: ['c0'],
          expires_at_ms: now + 60 * EXPIRY_DAY_MS,
        },
        {
          id: 'lic-warn',
          license_id: 'lic-warn',
          label: 'lic-warn',
          vm_ids: ['c1', 'c2'],
          expires_at_ms: now + 10 * EXPIRY_DAY_MS,
        },
        {
          id: 'lic-urgent',
          license_id: 'lic-urgent',
          label: 'lic-urgent',
          vm_ids: ['c3'],
          expires_at_ms: now + 2 * EXPIRY_DAY_MS,
        },
        { id: 'lic-exp', license_id: 'lic-exp', label: 'lic-exp', vm_ids: ['c4'], expires_at_ms: now - 3600_000 },
      ],
    },
  }

  const cfg = normalizeNotifyConfig({})
  const signals = detectOperationalSignals(snapshot, cfg, now)
  const byFp = new Map(signals.map((s) => [s.fingerprint, s]))

  assert.equal(byFp.has('subscription_expiring:openai:s-ok'), false)
  assert.equal(byFp.has('subscription_expiring:openai:s-edge-out'), false)
  assert.equal(byFp.get('subscription_expiring:openai:s-warn')?.severity, 'p2')
  assert.equal(byFp.get('subscription_expiring:google:s-urgent')?.severity, 'p1')
  assert.equal(byFp.get('subscription_expiring:anthropic:s-exp')?.severity, 'p1')

  assert.equal(byFp.has('api_key_expiring:k-ok'), false)
  assert.equal(byFp.get('api_key_expiring:k-warn')?.severity, 'p2')
  assert.equal(byFp.get('api_key_expiring:k-exp')?.severity, 'p1')

  assert.equal(byFp.has('crag_license_expiring:lic-ok'), false)
  assert.equal(byFp.get('crag_license_expiring:lic-warn')?.severity, 'p2')
  assert.match(byFp.get('crag_license_expiring:lic-warn')?.details[0] || '', /影响槽位 2 个/)
  assert.equal(byFp.get('crag_license_expiring:lic-urgent')?.severity, 'p1')
  assert.equal(byFp.get('crag_license_expiring:lic-exp')?.severity, 'p0')

  // In the window an item reminds again once a day; an expired one does not repeat.
  assert.equal(byFp.get('subscription_expiring:openai:s-warn')?.repeat_on_cooldown, true)
  assert.equal(byFp.get('api_key_expiring:k-warn')?.repeat_on_cooldown, true)
  assert.equal(byFp.get('crag_license_expiring:lic-warn')?.repeat_on_cooldown, true)
  assert.equal(byFp.get('subscription_expiring:anthropic:s-exp')?.repeat_on_cooldown, false)
  assert.equal(byFp.get('api_key_expiring:k-exp')?.repeat_on_cooldown, false)
  assert.equal(byFp.get('crag_license_expiring:lic-exp')?.repeat_on_cooldown, false)
  // Only an expired subscription / key can be stale; a CRAG license never is (an expired one alerts once).
  assert.equal(byFp.get('subscription_expiring:anthropic:s-exp')?.stale_expired, false)
  assert.equal(byFp.get('api_key_expiring:k-exp')?.stale_expired, true)
  assert.equal(byFp.get('crag_license_expiring:lic-exp')?.stale_expired, undefined)

  // Thresholds are per kind.
  const wide = detectOperationalSignals(
    snapshot,
    normalizeNotifyConfig({ thresholds: { subscription_expiry_warn_days: 10, api_key_expiry_warn_days: 1 } }),
    now,
  )
  const wideFp = new Set(wide.map((s) => s.fingerprint))
  assert.equal(wideFp.has('subscription_expiring:openai:s-edge-out'), true)
  assert.equal(wideFp.has('api_key_expiring:k-warn'), false)

  // Each kind has its own switch.
  const only = (events) =>
    new Set(detectOperationalSignals(snapshot, normalizeNotifyConfig({ events }), now).map((s) => s.event_type))
  assert.deepEqual([...only({ subscription_expiring: false, api_key_expiring: false })], ['crag_license_expiring'])
  assert.deepEqual([...only({ api_key_expiring: false, crag_license_expiring: false })], ['subscription_expiring'])
  assert.deepEqual([...only({ subscription_expiring: false, crag_license_expiring: false })], ['api_key_expiring'])
  assert.equal(
    detectOperationalSignals(
      snapshot,
      normalizeNotifyConfig({
        events: { subscription_expiring: false, api_key_expiring: false, crag_license_expiring: false },
      }),
      now,
    ).length,
    0,
  )
})

test('a date-only subscription expiry keeps its calendar date in the notice and is due at the end of that day', async () => {
  const { collectExpirySnapshot, detectOperationalSignals } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const cfg = normalizeNotifyConfig({})
  const expiry = await collectExpirySnapshot({
    vmList: [{ id: 'gpt-1', kind: 'codex', email: 'a@example.com', subscription_expires_at: '2026-12-20' }],
    timeZone: cfg.timezone,
  })
  // 2026-12-20 23:00 Shanghai: still valid; the notice names the date the admin typed.
  const before = Date.parse('2026-12-20T15:00:00Z')
  const [open] = detectOperationalSignals({ expiry }, cfg, before)
  assert.equal(open.severity, 'p1')
  assert.match(open.details[0], /剩余 1 天（到期日 2026-12-20，/)
  // West of UTC the same date must not slip to the next day in the notice.
  const west = normalizeNotifyConfig({ timezone: 'America/Los_Angeles' })
  const westExpiry = await collectExpirySnapshot({
    vmList: [{ id: 'gpt-1', kind: 'codex', email: 'a@example.com', subscription_expires_at: '2026-12-20' }],
    timeZone: west.timezone,
  })
  const [westOpen] = detectOperationalSignals({ expiry: westExpiry }, west, Date.parse('2026-12-20T20:00:00Z'))
  assert.match(westOpen.details[0], /剩余 1 天（到期日 2026-12-20，/)
  // The instant itself counts as expired.
  const [instant] = detectOperationalSignals({ expiry }, cfg, Date.parse('2026-12-20T15:59:59.999Z'))
  assert.match(instant.details[0], /已到期（到期日 2026-12-20）/)
  // 2026-12-21 00:00:01 Shanghai: expired, still reported against the same date.
  const after = Date.parse('2026-12-20T16:00:01Z')
  const [gone] = detectOperationalSignals({ expiry }, cfg, after)
  assert.match(gone.details[0], /已到期（到期日 2026-12-20）/)
  assert.equal(gone.stale_expired, false)
  // More than a day later it is stale.
  const [stale] = detectOperationalSignals({ expiry }, cfg, Date.parse('2026-12-23T00:00:00Z'))
  assert.equal(stale.stale_expired, true)
  assert.match(stale.details[0], /已过期 2 天（到期日 2026-12-20）/)
})

test('expiry signals integrate with noise engine: daily reminder, severity escalation, no repeat once expired, and recovery on renewal', async () => {
  const { createNoiseEngine } = await import('../../src/lib/admin/notify/noise-engine.mjs')
  const { detectOperationalSignals } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const engine = createNoiseEngine()
  const cfg = normalizeNotifyConfig({ anti_noise: { aggregate_window_sec: 0 } })
  const baseNow = Date.parse('2026-12-09T00:00:00Z')
  const expiresAt = baseNow + 10 * EXPIRY_DAY_MS

  const snap = (expMs) => ({
    expiry: {
      crag_licenses: [
        { id: 'lic-1', license_id: 'lic-1', label: 'lic-1', vm_ids: ['claude-01'], expires_at_ms: expMs },
      ],
    },
  })
  const run = (t, expMs = expiresAt) => engine.evaluate(detectOperationalSignals(snap(expMs), cfg, t), { cfg, now: t })

  // 1. 10 days left -> p2 fires immediately (debounce_sec: 0)
  const r1 = run(baseNow)
  assert.equal(r1.sendBatches.length, 1)
  assert.equal(r1.sendBatches[0].severity, 'p2')

  // 2. 1 hour later -> deduplicated within the 24h cooldown
  assert.equal(run(baseNow + 3600_000).sendBatches.length, 0)

  // 3. 25 hours later, still p2 -> the daily reminder fires again
  const t3 = baseNow + 25 * 3600_000
  const r3 = run(t3)
  assert.equal(r3.sendBatches.length, 1)
  assert.equal(r3.sendBatches[0].severity, 'p2')
  assert.equal(run(t3 + 3600_000).sendBatches.length, 0)

  // 4. 8 days in (2 days left) -> escalates p2 -> p1 and re-alerts
  const t4 = baseNow + 8 * EXPIRY_DAY_MS
  const r4 = run(t4)
  assert.equal(r4.sendBatches.length, 1)
  assert.equal(r4.sendBatches[0].severity, 'p1')

  // 5. 10 days + 1h (expired) -> escalates p1 -> p0 and re-alerts
  const t5 = expiresAt + 3600_000
  const r5 = run(t5)
  assert.equal(r5.sendBatches.length, 1)
  assert.equal(r5.sendBatches[0].severity, 'p0')

  // 6. Expired for days: no daily repeat of the same P0
  assert.equal(run(t5 + 2 * EXPIRY_DAY_MS).sendBatches.length, 0)
  assert.equal(run(t5 + 5 * EXPIRY_DAY_MS).sendBatches.length, 0)

  // 7. Renewed for 365 days -> signal disappears -> recovery notification emitted
  const t7 = t5 + 6 * EXPIRY_DAY_MS
  const r7 = run(t7, t7 + 365 * EXPIRY_DAY_MS)
  assert.equal(r7.sendBatches.length, 0)
  assert.equal(r7.recoveries.length, 1)
  assert.equal(r7.recoveries[0].event_type, 'crag_license_expiring')
})

test('monitor does not announce long-expired keys on first sight, keeps tracking those it already alerted, and recovers them on renewal', async () => {
  const { collectOperationalSnapshot } = await import('../../src/lib/admin/notify/snapshot.mjs')
  let now = Date.parse('2026-12-09T00:00:00Z')
  const sent = []
  const keys = new Map()
  const setKey = (id, name, deltaMs) =>
    keys.set(id, { id, name, status: 'active', expires_at: new Date(now + deltaMs).toISOString() })
  setKey('k-dead', 'DeadTrialKey', -40 * EXPIRY_DAY_MS)
  setKey('k-soon', 'SoonKey', 3 * EXPIRY_DAY_MS)
  setKey('k-fresh', 'JustExpiredKey', -3 * 3600_000)
  let licenses = [
    {
      vm_id: 'c1',
      license_id: 'lic-dead',
      status: 'expired',
      valid: false,
      expires_at: Math.floor(now / 1000) - 30 * 86400,
    },
  ]
  const monitor = createNotifyMonitor({
    now: () => now,
    confirmWaitMs: 0,
    poolSnapshot: () => [],
    operationalSnapshot: ({ baseSnapshot, cfg }) =>
      collectOperationalSnapshot({
        baseSnapshot,
        cfg,
        apiKeys: [...keys.values()],
        cragLicenses: licenses,
        hostStatsFn: () => ({ cpu_pct: 10, mem_pct: 40 }),
        localDiskFn: () => ({ disk_pct: 30 }),
        now,
      }),
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: { digest: false, pool_empty: false, pool_low: false, server_resource_high: false },
    },
    snapshot: () => summarizePoolAvailability([], now),
    send: async (msg) => {
      sent.push(msg)
      return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
    },
  })

  // First check after upgrade: the key that expired 40 days ago is not announced; the others are, in one card.
  await monitor.runOnce()
  assert.equal(sent.length, 1)
  assert.match(sent[0].text, /SoonKey/)
  assert.match(sent[0].text, /JustExpiredKey/)
  assert.match(sent[0].text, /lic-dead/)
  assert.doesNotMatch(sent[0].text, /DeadTrialKey/)

  // Nothing new an hour later, and the dead key stays silent.
  now += 3600_000
  await monitor.runOnce()
  assert.equal(sent.length, 1)

  // SoonKey expires and stays expired for weeks while the admin ignores it: it was announced, so it is still
  // tracked, and neither repeats nor reads as "recovered".
  now += 30 * EXPIRY_DAY_MS
  setKey('k-soon', 'SoonKey', -26 * EXPIRY_DAY_MS)
  await monitor.runOnce()
  assert.equal(sent.length, 1)
  assert.equal(
    sent.some((m) => /已恢复/.test(m.text)),
    false,
  )

  // Renewing it sends exactly one recovery for the key that was alerted (the dead one never was).
  setKey('k-soon', 'SoonKey', 365 * EXPIRY_DAY_MS)
  await monitor.runOnce()
  const recoveries = sent.filter((m) => /已恢复/.test(m.text))
  assert.equal(recoveries.length, 1)
  assert.match(recoveries[0].text, /SoonKey/)
})

test('monitor repeats an in-window expiry notice once a day and never repeats it after it expires', async () => {
  const { collectOperationalSnapshot } = await import('../../src/lib/admin/notify/snapshot.mjs')
  let now = Date.parse('2026-12-09T00:00:00Z')
  const sent = []
  const expiresAt = new Date(now + 6.5 * EXPIRY_DAY_MS).toISOString()
  const monitor = createNotifyMonitor({
    now: () => now,
    confirmWaitMs: 0,
    poolSnapshot: () => [],
    operationalSnapshot: ({ baseSnapshot, cfg }) =>
      collectOperationalSnapshot({
        baseSnapshot,
        cfg,
        apiKeys: [{ id: 'k1', name: 'WatchedKey', status: 'active', expires_at: expiresAt }],
        hostStatsFn: () => ({ cpu_pct: 10, mem_pct: 40 }),
        localDiskFn: () => ({ disk_pct: 30 }),
        now,
      }),
    config: {
      enabled: true,
      cooldown_sec: 300,
      events: { digest: false, pool_empty: false, pool_low: false, server_resource_high: false },
    },
    snapshot: () => summarizePoolAvailability([], now),
    send: async (msg) => {
      sent.push(msg)
      return { ok: true, results: [{ ok: true, channel: 'telegram' }] }
    },
  })
  const t0 = now
  const check = async (hours) => {
    now = t0 + hours * 3600_000
    await monitor.runOnce()
    return sent.length
  }
  assert.equal(await check(0), 1) // 6.5 days left, P2
  assert.equal(await check(0.02), 1) // next tick: deduplicated
  assert.equal(await check(20), 1) // under 24h since the notice
  assert.equal(await check(25), 2) // past 24h: the daily reminder
  assert.equal(await check(25.5), 2)
  assert.equal(await check(73), 3) // 3.5 days left, still P2: reminded again
  assert.equal(await check(121), 4) // inside 3 days: escalates to P1
  assert.match(sent[3].text, /P1/)
  assert.equal(await check(146), 5) // still unexpired, P1: daily reminder
  // Expired at 156h: a reminder that has already been sent is not repeated, however long it stays expired.
  assert.equal(await check(172), 5)
  assert.equal(await check(200), 5)
  assert.equal(await check(400), 5)
})

test('collectOperationalSnapshot reads date-only expiries in the notify zone and skips sources whose event is off', async () => {
  const { collectOperationalSnapshot } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const vm = {
    id: 'gpt-9',
    email: 'z@x.com',
    codex_kernel: true,
    has_token: true,
    subscription_expires_at: '2026-12-20',
    availability: { key: 'ok', usable: true },
  }
  const base = summarizePoolAvailability([vm], Date.parse('2026-12-09T00:00:00Z'))
  Object.defineProperty(base, 'raw_vms', { value: [vm], enumerable: false })
  const collect = (cfg) =>
    collectOperationalSnapshot({
      baseSnapshot: base,
      cfg,
      apiKeyStore: {
        listAsync: async () => [{ id: 'k1', name: 'K', status: 'active', expires_at: '2026-12-20T00:00:00Z' }],
      },
      hostStatsFn: () => ({ cpu_pct: 10, mem_pct: 40 }),
      localDiskFn: () => ({ disk_pct: 30 }),
      now: Date.parse('2026-12-09T00:00:00Z'),
    })
  const utc = await collect({ timezone: 'UTC' })
  assert.equal(utc.expiry.subscriptions[0].expires_at_ms, Date.parse('2026-12-20T23:59:59.999Z'))
  const shanghai = await collect({ timezone: 'Asia/Shanghai' })
  assert.equal(shanghai.expiry.subscriptions[0].expires_at_ms, Date.parse('2026-12-20T15:59:59.999Z'))
  assert.equal(shanghai.expiry.api_keys.length, 1)
  const off = await collect({ timezone: 'UTC', events: { subscription_expiring: false, api_key_expiring: false } })
  assert.deepEqual(off.expiry, { subscriptions: [], api_keys: [], crag_licenses: [] })
})

test('CRAG license scan reads full non-Codex records without initializing, keeps only dated licenses, and is reused within its ttl', async () => {
  const { createCragLicenseScan } = await import('../../src/lib/admin/notify/snapshot.mjs')
  const summaries = [
    { id: 'claude-01', name: 'one', kind: 'claude' },
    { id: 'codex-01', kind: 'codex' },
    { id: 'claude-02', name: 'two', kind: 'claude' },
    { id: 'claude-03', kind: 'claude' },
    { id: 'claude-gone', kind: 'claude' },
    { id: 'claude-bad', kind: 'claude' },
  ]
  const calls = { list: 0, license: [] }
  const licenses = {
    'claude-01': { license_id: 'lic-1', status: 'valid', valid: true, expires_at: 1_800_000_000, term: '1y' },
    'claude-02': {
      scope: 'host',
      host_id: 'h'.repeat(64),
      license_id: `${'h'.repeat(64)}:2`,
      status: 'expired',
      expires_at: 1_700_000_000,
    },
    // no dated license: absent, or a failure result without an expiry
    'claude-03': { status: 'unlicensed', valid: false, code: 'license_required' },
  }
  let clock = 1_000
  const scan = createCragLicenseScan({
    projectRoot: '/srv/vm2api',
    listVms: (root) => {
      assert.equal(root, '/srv/vm2api')
      calls.list += 1
      return summaries
    },
    // The list summary is not what the license check should see.
    getVm: (root, id) =>
      id === 'claude-gone' ? null : { id, name: `full-${id}`, runtime: { type: 'docker' }, full: true },
    getCragLicense: (root, vm, options) => {
      calls.license.push({ id: vm?.id, full: vm?.full === true, options })
      if (vm?.id === 'claude-bad') throw new Error('unreadable')
      return { license: licenses[vm?.id] ?? null }
    },
    isCodexVm: (vm) => vm.kind === 'codex',
    ttlMs: 5_000,
    now: () => clock,
  })

  const rows = scan()
  assert.deepEqual(
    rows.map((r) => r.vm_id),
    ['claude-01', 'claude-02'],
  )
  assert.deepEqual(
    calls.license.map((c) => c.id),
    ['claude-01', 'claude-02', 'claude-03', 'claude-bad'],
  )
  assert.equal(
    calls.license.every((c) => c.full && c.options.initialize === false && Object.keys(c.options).length === 1),
    true,
  )
  assert.equal(rows[0].vm_name, 'full-claude-01')
  assert.equal(rows[0].license_id, 'lic-1')
  assert.equal(rows[0].term, '1y')
  assert.equal(rows[0].valid, true)
  assert.equal(rows[1].scope, 'host')
  assert.equal(rows[1].host_id, 'h'.repeat(64))
  assert.equal(rows[1].status, 'expired')

  // Within the ttl nothing is read again; after it the slots are scanned afresh.
  clock += 4_999
  assert.equal(scan(), rows)
  assert.equal(calls.list, 1)
  clock += 2
  assert.notEqual(scan(), rows)
  assert.equal(calls.list, 2)
})
