import { useCallback, useRef, useState } from 'react'
import type {
  ApiEndpoint,
  ApiEndpointAuthScheme,
  ApiKeyEntry,
} from '@/types/panel-api-endpoints'
import type { VmProxySnap } from '@/types/panel-vm'
import {
  keyProxy,
  modelNames,
  proxyRoute,
  type TestResult,
  upstreamModel,
} from './channel-model'
import { runLimited, testKey } from './requests'
import { readResults, writeResults } from './stored'

export type TestJob = { ep: ApiEndpoint; key: ApiKeyEntry }
export type Trial = { base_url: string; auth: ApiEndpointAuthScheme }
export type KeyTests = ReturnType<typeof useKeyTests>

const MAX_PARALLEL = 3

/** 逐把测试上游密钥：结果按自己发出的请求对应到行，一把一把地出。 */
export function useKeyTests(proxies: VmProxySnap[] | undefined) {
  const [results, setResults] = useState(readResults)
  /** 用没保存的地址测的，不改这把密钥的状态。 */
  const [trials, setTrials] = useState<Record<string, TestResult>>({})
  const [testing, setTesting] = useState<Record<string, 'wait' | 'run'>>({})
  const [batch, setBatch] = useState<{ done: number; total: number } | null>(
    null
  )
  const [shared, setShared] = useState({ message: 'Hi', max_tokens: 256 })
  const [models, setModels] = useState<Record<string, string>>({})
  // 测到一半换了密钥或代理，回来的结果已经不算数。
  const version = useRef<Record<string, number>>({})
  const running = useRef(new Set<string>())

  const store = useCallback(
    (
      change: (
        current: Record<string, TestResult>
      ) => Record<string, TestResult>
    ) =>
      setResults((current) => {
        const next = change(current)
        writeResults(next)
        return next
      }),
    []
  )

  const forget = useCallback(
    (ids: string[]) => {
      for (const id of ids) version.current[id] = (version.current[id] ?? 0) + 1
      const without = (current: Record<string, TestResult>) =>
        Object.fromEntries(
          Object.entries(current).filter(([id]) => !ids.includes(id))
        )
      store(without)
      setTrials(without)
    },
    [store]
  )

  const modelOf = (ep: ApiEndpoint) => models[ep.id] || modelNames(ep)[0] || ''

  async function testOne(
    { ep, key }: TestJob,
    options: { trial?: Trial; model?: string } = {}
  ): Promise<TestResult | null> {
    if (running.current.has(key.id)) return null
    running.current.add(key.id)
    setTesting((t) => ({ ...t, [key.id]: 'run' }))
    const seen = version.current[key.id] ?? 0
    const name = options.model || modelOf(ep)
    const model = upstreamModel(ep, name)
    const reply = await testKey(key.id, { ...shared, model }, options.trial)
    running.current.delete(key.id)
    setTesting(({ [key.id]: _done, ...rest }) => rest)
    if ((version.current[key.id] ?? 0) !== seen) return null
    const result: TestResult = {
      ...reply,
      model,
      route: proxyRoute(keyProxy(key, proxies)),
      at: Date.now(),
      ...(options.trial ? { trial: true } : {}),
    }
    if (options.trial) setTrials((t) => ({ ...t, [key.id]: result }))
    else store((r) => ({ ...r, [key.id]: result }))
    return result
  }

  /** 最多同时测 3 把，测完一把出一行。 */
  async function testMany(
    jobs: TestJob[],
    options: { trial?: Trial; model?: string } = {}
  ): Promise<TestResult[]> {
    const out: TestResult[] = []
    if (batch || !jobs.length) return out
    setBatch({ done: 0, total: jobs.length })
    setTesting((t) => ({
      ...Object.fromEntries(jobs.map(({ key }) => [key.id, 'wait' as const])),
      ...t,
    }))
    await runLimited(jobs, MAX_PARALLEL, async (job) => {
      const result = await testOne(job, options)
      if (result) out.push(result)
      setBatch((b) => (b ? { ...b, done: b.done + 1 } : b))
    })
    setBatch(null)
    return out
  }

  return {
    results,
    trials,
    testing,
    batch,
    shared,
    modelOf,
    testOne,
    testMany,
    forget,
    clearTrials: useCallback(() => setTrials({}), []),
    /** 保存了试过的地址：这些结果从此算数，没试过的作废。 */
    adoptTrials: (ids: string[]) => {
      const kept = Object.fromEntries(
        ids
          .filter((id) => trials[id])
          .map((id) => [id, { ...trials[id], trial: undefined }])
      )
      forget(ids)
      store((r) => ({ ...r, ...kept }))
    },
    setContent: (
      epId: string,
      content: { model: string; message: string; max_tokens: number }
    ) => {
      setModels((m) => ({ ...m, [epId]: content.model }))
      setShared({ message: content.message, max_tokens: content.max_tokens })
    },
  }
}
