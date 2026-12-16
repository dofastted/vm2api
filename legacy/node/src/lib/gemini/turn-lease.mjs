import { createHash, randomUUID } from 'node:crypto'

const TURN_LEASE_MS = 90_000
const CLAIM = `
for _, key in ipairs(KEYS) do
  if redis.call('EXISTS', key) == 1 then return 0 end
end
for _, key in ipairs(KEYS) do redis.call('SET', key, ARGV[1], 'PX', ARGV[2]) end
return 1`

const RENEW = `
for _, key in ipairs(KEYS) do
  if redis.call('GET', key) ~= ARGV[1] then return 0 end
end
for _, key in ipairs(KEYS) do redis.call('PEXPIRE', key, ARGV[2]) end
return 1`

const RELEASE = `
for _, key in ipairs(KEYS) do
  if redis.call('GET', key) == ARGV[1] then redis.call('DEL', key) end
end
return 1`

export function createTurnGuard(stateClient, { ttlMs = TURN_LEASE_MS } = {}) {
  const local = new Set()
  return async function acquire(resources) {
    if (!stateClient) {
      if (resources.some((resource) => local.has(resource))) return false
      for (const resource of resources) local.add(resource)
      let released = false
      const remove = () => {
        for (const resource of resources) local.delete(resource)
      }
      return {
        release(uncertain) {
          if (released) return
          released = true
          if (uncertain) setTimeout(remove, ttlMs).unref()
          else remove()
        },
      }
    }

    const keys = resources.map(
      (resource) => `lock:{gemini-turn}:${createHash('sha256').update(resource).digest('hex')}`,
    )
    const owner = randomUUID()
    const run = async (script) => {
      try {
        return await stateClient.evalLua(script, keys, [owner, ttlMs])
      } catch {
        return null
      }
    }
    const started = performance.now()
    const claimed = await run(CLAIM)
    if (claimed === 0) return false
    if (claimed !== 1) return null
    if (performance.now() - started >= ttlMs / 2) {
      await run(RELEASE)
      return null
    }

    const lost = new AbortController()
    let finished = false
    let renewal
    let deadline
    const schedule = (since) => {
      const elapsed = performance.now() - since
      deadline = setTimeout(() => lost.abort(), ttlMs * 0.8 - elapsed)
      deadline.unref()
      renewal = setTimeout(renew, ttlMs / 3 - elapsed)
      renewal.unref()
    }
    async function renew() {
      const before = performance.now()
      const renewed = await run(RENEW)
      if (finished || lost.signal.aborted) return
      clearTimeout(deadline)
      if (renewed !== 1 || performance.now() - before >= ttlMs / 2) {
        lost.abort()
        return
      }
      schedule(before)
    }
    schedule(started)
    return {
      signal: lost.signal,
      async release(uncertain) {
        if (finished) return
        finished = true
        clearTimeout(renewal)
        clearTimeout(deadline)
        if (uncertain) return
        if ((await run(RELEASE)) !== 1) console.warn('[gemini] Shared turn release not confirmed; awaiting expiry')
      },
    }
  }
}
