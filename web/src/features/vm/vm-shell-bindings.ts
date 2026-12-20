import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { WsTerminal } from '@/components/ws-terminal-lazy'
import { probeSourceLabel } from './probe-status'

// 终端与详情共用的懒加载外壳和格式化函数由调用方提供，避免拆散首屏共享分包。
export const shellBindings = {
  Terminal: WsTerminal,
  format: { fmtResetClock, resetCountdown, probeSourceLabel },
}
