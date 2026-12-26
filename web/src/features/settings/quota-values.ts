export const DAILY_SESSION_LIMIT_MAX = 100000

export const DAILY_SESSION_STEPS: [number, string][] = [
  [0, '不限'],
  [10, '10'],
  [20, '20'],
  [50, '50'],
  [100, '100'],
  [200, '200'],
]

/** 主会话、子代理和「老会话可超出」的最大值，与后端 capacity::session_limit_max 一致。 */
export const sessionLimitMax = (openai: boolean) => (openai ? 256 : 20)
