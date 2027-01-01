export type CustomSpecOs = 'macos' | 'linux' | 'windows'

export type ComputerSource =
  'synthetic' | 'user_db' | 'merged_prefer_user' | 'custom_spec' | 'builtin'

/** `kin-computer capabilities` 返回的内置备份库能力与各系统条目计数。 */
export type ComputerCapabilities = {
  schema_version: number
  builtin_backup_enabled: boolean
  builtin_counts: {
    linux: number
    macos: number
    macos_arm64: number
    macos_x64: number
    windows: number
  }
  supported_os?: string[]
  algorithms?: string[]
}

export type CustomSpecHardware = Record<string, string | number>

export type CustomSpecPreset = {
  theme?: 'light' | 'dark'
  locale?: string
  timezone?: string
}

export type CustomSpec = {
  id: string
  name: string
  os: CustomSpecOs
  hardware: CustomSpecHardware
  preset: CustomSpecPreset
  mac_oui?: string
  created_at: string
  created_by?: string | null
  updated_at: string
  updated_by?: string | null
}

export type CustomSpecInput = {
  name: string
  os: CustomSpecOs
  hardware: CustomSpecHardware
  preset: CustomSpecPreset
  mac_oui?: string
}

export type ComputerDatabaseKind = 'linux' | 'windows' | 'macos' | 'pc'

export type ComputerDatabaseDistribution = {
  linux?: number
  windows?: number
  macos: number
  pc: number
}

export type SharedDatabaseItem = {
  id: string
  kind: ComputerDatabaseKind
  label: string
  added_at: string
}

export type SharedDatabase = {
  id: string
  name: string
  entries: number
  limit: number
  kinds: ComputerDatabaseKind[]
  distribution: ComputerDatabaseDistribution
  capabilities?: ComputerCapabilities
  stripped_fields: Record<string, number>
  updated_at: string | null
  updated_by: string | null
  items: SharedDatabaseItem[]
}

export type DatabaseImportMode = 'append' | 'replace'

export type ComputerDatabaseReport = {
  valid: boolean
  total: number
  entries: number
  kinds: ComputerDatabaseKind[]
  distribution: ComputerDatabaseDistribution
  stripped_fields: Record<string, number>
  ignored_fields: Record<string, number>
  warnings: string[]
  errors: { index: number | null; message: string }[]
  mode?: DatabaseImportMode
  added?: number
  duplicates?: number
  replaced?: number
}

export type StrippedReport = {
  stripped_fields: Record<string, number>
  ignored_fields: Record<string, number>
}

export type CreateOptionSpec = Pick<CustomSpec, 'id' | 'name' | 'os'>
export type CreateOptionDatabase = Pick<
  SharedDatabase,
  'id' | 'name' | 'entries' | 'kinds' | 'distribution'
>
