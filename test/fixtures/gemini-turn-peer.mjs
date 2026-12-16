import { MultiTierCacheClient } from '../../legacy/node/src/lib/cache/cache-client.mjs'
import { createGeminiScheduler } from '../../legacy/node/src/lib/gemini/scheduler.mjs'
import { Readable } from 'node:stream'

const state = new MultiTierCacheClient({
  redisConfig: { url: process.env.VM2API_TEST_REDIS_STATE_URL, keyPrefix: process.argv[2] },
  enablePubSub: false,
})
const model = 'gemini-4-neon'
const environment = {
  id: 'mock-peer',
  proxy_id: 'mock-peer-proxy',
  auth_state: 'authorized',
  auth_method: 'oauth',
  models_discovered: true,
  models: [model],
}
let sent = 0
const scheduler = createGeminiScheduler({
  turnStateClient: state,
  schedulerRuntime: {
    async acquireNode() {
      return { lease_id: crypto.randomUUID(), selected_node: { node_id: environment.id } }
    },
    async commitLease() {},
    async releaseLease() {},
  },
  callHost: async () => ({ payload_state: 'installed', environments: [environment] }),
  callHostStream: async () => {
    sent += 1
    const frame = 'data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n'
    return Object.assign(Readable.from([frame]), { statusCode: 200, headers: { 'content-type': 'text/event-stream' } })
  },
})

try {
  await state.connect()
  if (!state.hasRedis) throw new Error('Isolated Redis is unavailable')
  for (const sessionId of ['shared-session', 'independent-session']) {
    try {
      const turn = await scheduler.complete({ model, text: 'sample', inboundIdentity: { sessionId } })
      console.log(turn.text)
    } catch (error) {
      if (error.code !== 'gemini_operation_busy') throw error
      console.log(error.code)
    }
  }
  console.log(sent)
} finally {
  await state.close()
}
