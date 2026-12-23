import { createContext, useContext } from 'react'
import type { ScopeId } from './registry'
import type {
  CapacityPresetId,
  Draft,
  FieldProblem,
  SaveOutcome,
  ServerDocs,
} from './settings-model'

/** 一次保存的结果。submitted 用来在对应的行上说明存了什么。 */
export type ScopeResult = {
  outcome: SaveOutcome
  submitted: Record<string, unknown>
}

/** 当前厂牌的读写入口；每次改动只落在这一家。 */
export type SettingsStore = {
  scope: ScopeId
  docs: ServerDocs
  draft: Draft
  saving: boolean
  result: ScopeResult | undefined
  value: (path: string) => unknown
  isChanged: (path: string) => boolean
  problem: (path: string) => FieldProblem | undefined
  hasProblem: (prefix: string) => boolean
  /** message 用于值要保留、但现在还不能保存的情况。 */
  change: (path: string, value: unknown, message?: string | null) => void
  /** 填错时只保留用户打的字，这一项不进改动。 */
  reject: (path: string, problem: FieldProblem) => void
  applyPreset: (preset: CapacityPresetId) => void
}

export const SettingsContext = createContext<SettingsStore | null>(null)

export function useSettings(): SettingsStore {
  const store = useContext(SettingsContext)
  if (!store) throw new Error('useSettings 只能在设置页里使用')
  return store
}
