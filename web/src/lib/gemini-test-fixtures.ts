import type { Vm } from '@/types/panel-vm'

export type Environment = NonNullable<Vm['gemini']>
type Inference = NonNullable<Environment['last_inference']>

export const candidate: Environment = {
  id: 'gemini-01',
  account_health: { status: 'available' },
  availability_state: 'available',
  schedulable: true,
  schedule_state: 'on',
  name: 'Gemini',
  proxy_id: 'proxy-01',
  auth_state: 'authorized',
  auth_method: 'oauth',
  runtime_ready: false,
  billing_ready: false,
  proxy_ready: true,
  kernel_version: '0.3.0',
  created_at: null,
  updated_at: null,
  models_discovered: true,
  models: ['gemini-2.5-pro'],
  account: null,
}

export function evidence(
  state: Inference['state'],
  error_code: string | null = null
): Inference {
  return {
    state,
    model: candidate.models[0],
    started_at: '2026-11-22T09:00:00Z',
    finished_at: state === 'running' ? null : '2026-11-22T09:00:05Z',
    error_code,
  }
}

export function slot(gemini: Environment): Vm {
  return {
    id: gemini.id,
    gemini,
    has_token: gemini.auth_state === 'authorized',
  }
}

export const validation_url =
  'https://accounts.google.com/example-verification?fixture=synthetic'
