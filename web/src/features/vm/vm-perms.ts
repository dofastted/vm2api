import { useQuery } from '@tanstack/react-query'
import type { PanelRole } from '@/types/panel-auth'
import { meQueryOptions } from '@/features/auth/queries'

export type VmPerms = {
  known: boolean
  admin: boolean
  dashboard: boolean
  power: boolean
  test: boolean
  testModels: boolean
  usageQuery: boolean
  credential: boolean
  proxy: boolean
  remove: boolean
}

const NONE: VmPerms = {
  known: false,
  admin: false,
  dashboard: false,
  power: false,
  test: false,
  testModels: false,
  usageQuery: false,
  credential: false,
  proxy: false,
  remove: false,
}

export function vmPermsFor(
  role: PanelRole | string | null | undefined
): VmPerms {
  if (role === 'admin') {
    return {
      known: true,
      admin: true,
      dashboard: true,
      power: true,
      test: true,
      testModels: true,
      usageQuery: true,
      credential: true,
      proxy: true,
      remove: true,
    }
  }
  if (role === 'user') {
    return {
      ...NONE,
      known: true,
      power: true,
      test: true,
      usageQuery: true,
      credential: false,
      proxy: false,
    }
  }
  if (role === 'super')
    return { ...NONE, known: true, dashboard: true, proxy: true }
  return NONE
}

export function useVmPerms(override?: VmPerms): VmPerms {
  const hasOverride = override !== undefined
  const me = useQuery({
    ...meQueryOptions(),
    enabled: !hasOverride,
    subscribed: !hasOverride,
  })
  return override ?? vmPermsFor(me.data?.role)
}

export type VmDetailTab =
  'overview' | 'account' | 'proxy' | 'test' | 'ops' | 'desktop' | 'seed'

export function vmDetailTabs(perms: VmPerms): VmDetailTab[] {
  const tabs: VmDetailTab[] = ['overview', 'account']
  if (perms.proxy) tabs.push('proxy')
  if (perms.test) tabs.push('test')
  if (perms.admin) tabs.push('ops', 'desktop', 'seed')
  return tabs
}

export function visibleTab(tab: string, tabs: readonly string[]): string {
  return tabs.includes(tab) ? tab : 'overview'
}

export function pickBindTarget(
  bindId: string,
  candidates: readonly { id?: string | null }[]
): string {
  if (bindId && candidates.some((p) => p.id === bindId)) return bindId
  return candidates[0]?.id || ''
}
