/** 规格页：手动填写的自定义规格与自有真机库（/api/panel/computer-specs、/computer-databases）。 */

export type CustomSpecOs = 'macos' | 'linux' | 'windows'

/** 建槽时的规格来源；不传即 builtin，与旧行为一致。 */
export type ComputerSource =
  'builtin' | 'user_db' | 'merged_prefer_user' | 'custom_spec'

export type CustomSpecHardware = Record<string, string | number>

export type CustomSpecPreset = {
  theme?: 'light' | 'dark'
  locale?: string
  timezone?: string
}

/** 全员共享的自定义规格（无按账号隔离；created_by / updated_by 仅作审计）。 */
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

export type ComputerDatabaseKind = 'macos' | 'pc'

/** 共享真机数据库里的一条模板（只有摘要，不含模板内容）。 */
export type SharedDatabaseItem = {
  id: string
  kind: ComputerDatabaseKind
  label: string
  added_at: string
}

/** 系统唯一的共享真机数据库（`GET /api/panel/computer-databases`）。 */
export type SharedDatabase = {
  id: string
  name: string
  entries: number
  limit: number
  kinds: ComputerDatabaseKind[]
  distribution: { macos: number; pc: number }
  stripped_fields: Record<string, number>
  updated_at: string | null
  updated_by: string | null
  items: SharedDatabaseItem[]
}

export type DatabaseImportMode = 'append' | 'replace'

/** 「校验并预览」的干跑结果（导入时另带 mode / added / duplicates / replaced），不含模板内容。 */
export type ComputerDatabaseReport = {
  valid: boolean
  total: number
  entries: number
  kinds: ComputerDatabaseKind[]
  distribution: { macos: number; pc: number }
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

/** create-options 里可选的来源摘要。 */
export type CreateOptionSpec = Pick<CustomSpec, 'id' | 'name' | 'os'>
export type CreateOptionDatabase = Pick<
  SharedDatabase,
  'id' | 'name' | 'entries' | 'kinds' | 'distribution'
>
