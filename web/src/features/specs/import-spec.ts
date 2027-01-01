import { createContext } from 'react'
import type { ComputerSource } from '@/types/panel-computer-specs'
import type { ComputerOsOption } from '@/types/panel-routing'
import type { VmCreateOptions } from '@/types/panel-vm'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import {
  computerSourceBlockedReason,
  databaseCountForOs,
} from './custom-spec-model'

export type ImportSpec = {
  source: ComputerSource
  specId: string
  computerOs?: ComputerOsOption
}
export const ImportSpecContext = createContext<ImportSpec | null>(null)

function pickDatabaseOs(options: VmCreateOptions): ComputerOsOption {
  const defaultOs = normalizeVmConfig(options.vm).default_computer_os ?? 'linux'
  const db = options.computer_database
  if (databaseCountForOs(db, defaultOs) > 0) return defaultOs
  for (const os of ['linux', 'macos', 'windows'] as const) {
    if (databaseCountForOs(db, os) > 0) return os
  }
  return defaultOs
}

export function resolveImportSpec(
  spec: string,
  options: VmCreateOptions
): ImportSpec | string | null {
  if (spec === 'default') return null
  if (spec === 'invalid') return '规格链接无效，请重新选择。'
  if (spec === 'user_db') {
    const computerOs = pickDatabaseOs(options)
    const choice: ImportSpec = { source: 'user_db', specId: '', computerOs }
    return (
      computerSourceBlockedReason({
        ...choice,
        specs: options.custom_specs ?? [],
        database: options.computer_database,
        capabilities: options.computer_capabilities,
        computerOs,
      }) ?? choice
    )
  }
  const specs = options.custom_specs ?? []
  const found = specs.find((s) => s.id === spec)
  const validOs: ComputerOsOption | null =
    found &&
    (found.os === 'linux' || found.os === 'macos' || found.os === 'windows')
      ? found.os
      : null
  if (found && !validOs) {
    return '所选自定义规格的系统不受支持，请重新选择'
  }
  const computerOs: ComputerOsOption =
    validOs ?? normalizeVmConfig(options.vm).default_computer_os ?? 'linux'
  const choice: ImportSpec = { source: 'custom_spec', specId: spec, computerOs }
  return (
    computerSourceBlockedReason({
      ...choice,
      specs,
      database: options.computer_database,
      capabilities: options.computer_capabilities,
      computerOs,
    }) ?? choice
  )
}
