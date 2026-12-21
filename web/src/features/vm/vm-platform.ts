import { storedUser } from '@/lib/session'

/** 路由和详情页都要用，单独成文件，免得把整张列表带进它们的首屏。 */
export const VM_PLATFORMS = ['claude', 'gpt', 'gemini'] as const
export type VmPlatform = (typeof VM_PLATFORMS)[number]
export const PLATFORM_LABELS: Record<VmPlatform, string> = {
  claude: 'Anthropic',
  gpt: 'OpenAI',
  gemini: 'Google',
}

export function parsePlatform(value: unknown): VmPlatform | undefined {
  return VM_PLATFORMS.find((platform) => platform === value)
}

function platformKey(): string {
  const name = (storedUser() || '').trim()
  return name ? `kin.vm.list-platform:${name}` : 'kin.vm.list-platform'
}

/** 记下列表页当前打开的平台弹窗，槽位详情的「列表」据此回到同一个弹窗。 */
export function rememberListPlatform(platform: VmPlatform | undefined) {
  try {
    window.sessionStorage.setItem(platformKey(), platform ?? '')
  } catch {
    // 写不进去时「列表」回到主列表
  }
}

export function readListPlatform(): VmPlatform | undefined {
  try {
    return parsePlatform(window.sessionStorage.getItem(platformKey()))
  } catch {
    return undefined
  }
}
