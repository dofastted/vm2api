import { createContext } from 'react'
import type { ComputerSource } from '@/types/panel-computer-specs'
import type { VmCreateOptions } from '@/types/panel-vm'
import { computerSourceBlockedReason } from './custom-spec-model'

type ImportSpec = { source: ComputerSource; specId: string }
export const ImportSpecContext = createContext<ImportSpec | null>(null)

export function resolveImportSpec(
  spec: string,
  options: VmCreateOptions
): ImportSpec | string | null {
  if (spec === 'default') return null
  if (spec === 'invalid') return '规格链接无效，请重新选择。'
  const choice: ImportSpec =
    spec === 'user_db'
      ? { source: 'user_db', specId: '' }
      : { source: 'custom_spec', specId: spec }
  return (
    computerSourceBlockedReason({
      ...choice,
      specs: options.custom_specs ?? [],
      database: options.computer_database,
      computerOs: 'linux',
    }) ?? choice
  )
}
