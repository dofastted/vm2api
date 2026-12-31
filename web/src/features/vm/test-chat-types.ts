// 外层 envelope.ok 恒为 true，调用方必须判 data.ok，不能指望 mutation onError。

export type TestChatLogLevel = 'info' | 'error' | 'ok' | 'content'

export type TestChatLogLine = {
  at: string
  level: TestChatLogLevel
  message: string
}

export type TestChatUsage = {
  input_tokens?: number
  output_tokens?: number
  cache_read_input_tokens?: number
  cache_creation_input_tokens?: number
  [key: string]: unknown
}

export type TestChatError = {
  code?: string
  message?: string
  type?: string
  param?: string
  request_id?: string
  retry_after?: number
  status?: number
  upstream_message?: string
  [key: string]: unknown
}

export type TestChatResult = {
  ok: boolean
  log: TestChatLogLine[]
  duration_ms: number
  vm_id?: string
  vm_name?: string | null
  account_uuid?: string | null
  model?: string
  prompt?: string
  max_tokens?: number
  status?: number
  stop_reason?: string | null
  usage?: TestChatUsage | null
  text?: string | null
  body?: Record<string, unknown> | null
  error?: TestChatError | null
  via?: string
  credential_mode?: string
  inference_engine?: string | null
  dataplane?: string | null
  official_cc_inference?: string | null
  debug?: Record<string, unknown>
}

export type TestChatStage = {
  key: string
  label: string
  lines: TestChatLogLine[]
  failed: boolean
}

const STAGE_RULES: [string, string, RegExp][] = [
  ['start', '槽位', /^(开始测试|状态 |推理 )/],
  ['cred', '凭证', /^(凭证 |无 OAuth)/],
  ['proxy', '代理', /^(代理 |未绑定 SOCKS5)/],
  ['model', '模型', /^(模型|prompt=)/],
  ['send', '发起请求', /^(入站 |入站请求 |loopback |\/v1 loopback)/],
  ['result', '结果', /^(成功 |失败 |命中槽 |usage |request_id=)/],
]

export function groupTestChatStages(log: TestChatLogLine[]): TestChatStage[] {
  const out: TestChatStage[] = []
  for (const line of log) {
    if (line.level === 'content') continue
    const rule = STAGE_RULES.find(([, , re]) => re.test(line.message))
    const key = rule ? rule[0] : 'other'
    const label = rule ? rule[1] : '其它'
    let stage = out.find((s) => s.key === key)
    if (!stage) {
      stage = { key, label, lines: [], failed: false }
      out.push(stage)
    }
    stage.lines.push(line)
    if (line.level === 'error') stage.failed = true
  }
  return out
}

export function lineElapsedMs(
  log: TestChatLogLine[],
  index: number
): number | null {
  if (index <= 0) return null
  const prev = Date.parse(log[index - 1]?.at || '')
  const cur = Date.parse(log[index]?.at || '')
  if (!Number.isFinite(prev) || !Number.isFinite(cur)) return null
  const d = cur - prev
  return d > 0 ? d : null
}
