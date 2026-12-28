import type { ApiEndpointAuthScheme } from '@/types/panel-api-endpoints'
import { type Protocol, PROTOCOLS, type TestResult } from './channel-model'

/** 只记在这个浏览器里。上游密钥、调用密钥和上游原话都不写进来。 */
const PREFIX = 'vm2api.api-channels.'

function read<T>(key: string): T | null {
  try {
    return JSON.parse(localStorage.getItem(PREFIX + key) ?? 'null') as T | null
  } catch {
    return null
  }
}

function write(key: string, value: unknown) {
  try {
    if (value == null) localStorage.removeItem(PREFIX + key)
    else localStorage.setItem(PREFIX + key, JSON.stringify(value))
  } catch {
    /* 隐私模式写不进去，只在当前页面里有效 */
  }
}

/** 每把上游密钥的上次测试结果。 */
export function readResults(): Record<string, TestResult> {
  return read<Record<string, TestResult>>('results') ?? {}
}

export function writeResults(results: Record<string, TestResult>) {
  write(
    'results',
    Object.fromEntries(
      Object.entries(results).map(([id, r]) => [
        id,
        { ...r, raw: undefined, text: undefined },
      ])
    )
  )
}

export type GuideForm = {
  protocol: Protocol
  name: string
  base_url: string
  auth: ApiEndpointAuthScheme
  proxy_id: string
  max: string
}

export function newForm(protocol: Protocol = 'anthropic'): GuideForm {
  return {
    protocol,
    name: '',
    base_url: PROTOCOLS[protocol].url,
    auth: PROTOCOLS[protocol].auths[0],
    proxy_id: '',
    max: '20',
  }
}

/** 填了一半的渠道，不含密钥。 */
export function readDraft(): GuideForm | null {
  const draft = read<GuideForm>('draft')
  return draft && PROTOCOLS[draft.protocol]
    ? { ...newForm(draft.protocol), ...draft }
    : null
}

export function writeDraft(form: GuideForm | null) {
  write('draft', form)
}

/** 引导做到哪了，刷新后接着做。还没存渠道时两项都空。 */
export type GuideProgress = { epId?: string; keyId?: string }

export function readProgress(): GuideProgress | null {
  return read<GuideProgress>('guide')
}

export function writeProgress(progress: GuideProgress | null) {
  write('guide', progress)
}
