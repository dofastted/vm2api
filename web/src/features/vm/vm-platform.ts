import { isMobileViewport } from '@/lib/mobile-viewport'
import { storedUser } from '@/lib/session'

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

export function rememberListPlatform(platform: VmPlatform | undefined) {
  for (const area of ['sessionStorage', 'localStorage'] as const) {
    try {
      window[area].setItem(platformKey(), platform ?? '')
    } catch {
      // ignore
    }
  }
}

export function readListPlatform(): VmPlatform | undefined {
  if (isMobileViewport()) return undefined
  try {
    const key = platformKey()
    return parsePlatform(
      window.sessionStorage.getItem(key) ?? window.localStorage.getItem(key)
    )
  } catch {
    return undefined
  }
}
