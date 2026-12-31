import { createContext, useContext } from 'react'
import type { ScopeId } from './registry'
import type {
  CapacityPresetId,
  Draft,
  FieldProblem,
  SaveOutcome,
  ServerDocs,
} from './settings-model'

export type ScopeResult = {
  outcome: SaveOutcome
  submitted: Record<string, unknown>
}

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
  change: (path: string, value: unknown, message?: string | null) => void
  reject: (path: string, problem: FieldProblem) => void
  applyPreset: (preset: CapacityPresetId) => void
}

export const SettingsContext = createContext<SettingsStore | null>(null)

export function useSettings(): SettingsStore {
  const store = useContext(SettingsContext)
  if (!store) throw new Error('useSettings 只能在设置页里使用')
  return store
}
