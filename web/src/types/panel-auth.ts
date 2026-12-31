import type { AfoBackendMode, AfoModeConfig } from '@/features/afo/types'

export type CorePanelRole = 'admin' | 'super' | 'user'

export type PanelRole = CorePanelRole | (string & {})

export type MeResponse = {
  user: string
  role: PanelRole
  views?: string[]
  capabilities?: string[]
  vm_create_quota?: number
  version?: string
  backend_mode?: AfoBackendMode
  afo_mode?: AfoModeConfig
}

export type TwoFactorStatus = {
  enabled: boolean
  pending: boolean
  confirmed_at: string | null
  recovery_total: number
  recovery_remaining: number
  digits: number
  period: number
}

export type TwoFactorSetup = {
  secret: string
  uri: string
  digits: number
  period: number
  algorithm: string
}

export type TwoFactorCodes = TwoFactorStatus & {
  recovery_codes: string[]
}

export type LoginOutcome =
  | { kind: 'session'; token: string; user: string }
  | { kind: 'totp'; challenge: string; expiresIn: number }
