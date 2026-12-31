import { queryOptions } from '@tanstack/react-query'
import type { DockerLogs } from '@/types/panel-cluster'
import { api } from '@/lib/api'

export const LOCAL_HOST = 'local'

export type MachineKind = 'docker' | 'kvm'

export type Machine = {
  id: string
  machine_id: string | null
  kind: MachineKind
  name: string | null
  image: string
  state: string
  inspected: boolean
  exit_code: number | null
  created_at: string | null
  started_at: string | null
  cpus: number | null
  memory: number | null
  ports: string[] | null
  restart: string | null
  command: string[] | null
  os: string | null
  disk_gb: number | null
  ssh_port: number | null
}

export type MachineJob = {
  id: string
  machine: string | null
  kind: MachineKind
  name: string
  action: 'create' | 'start' | 'stop' | 'restart' | 'resize' | 'delete'
  step: string
  status: 'running' | 'failed' | 'done'
  error: string | null
  notice: string | null
  started_at: string
}

export type HostMachines = {
  address: string | null
  machines: Machine[]
  jobs: MachineJob[]
}

export type MachineUsage = {
  cpu: number | null
  memory: number | null
  free?: number | null
  ssh?: boolean | null
}

export type KvmStatus = { ok: boolean; reason: string | null }

export type MachineInput = {
  kind: MachineKind
  image?: string
  os?: string
  ssh_key?: string
  cpus?: number
  memory_mb?: number
  disk_gb?: number
  name?: string
  ports?: string[]
  env?: string[]
  restart?: string
  cmd?: string[]
}

const base = (host: string) => `/api/panel/machines/${encodeURIComponent(host)}`

export const machinesKey = (host: string) =>
  ['panel', 'machines', host] as const

export function hostMachinesQueryOptions(host: string, enabled: boolean) {
  return queryOptions({
    queryKey: machinesKey(host),
    queryFn: ({ signal }) => api<HostMachines>(base(host), { signal }),
    enabled,
    refetchInterval: (query) =>
      query.state.data?.jobs.some((j) => j.status === 'running')
        ? 1500
        : 10_000,
    refetchIntervalInBackground: false,
    retry: false,
  })
}

export function machineUsageQueryOptions(host: string, enabled: boolean) {
  return queryOptions({
    queryKey: [...machinesKey(host), 'usage'] as const,
    queryFn: ({ signal }) =>
      api<Record<string, MachineUsage | null>>(`${base(host)}/usage`, {
        signal,
      }),
    enabled,
    refetchInterval: 8000,
    refetchIntervalInBackground: false,
    retry: false,
  })
}

export function kvmQueryOptions(host: string, enabled: boolean) {
  return queryOptions({
    queryKey: [...machinesKey(host), 'kvm'] as const,
    queryFn: ({ signal }) => api<KvmStatus>(`${base(host)}/kvm`, { signal }),
    enabled,
    staleTime: 60_000,
    retry: false,
  })
}

export function machineLogsQueryOptions(host: string, id: string) {
  return queryOptions({
    queryKey: [...machinesKey(host), 'logs', id] as const,
    queryFn: ({ signal }) =>
      api<DockerLogs>(`${base(host)}/${id}/logs?tail=300`, { signal }),
    refetchInterval: 5000,
    refetchIntervalInBackground: false,
    retry: false,
  })
}

const send = (path: string, method: string, body?: unknown) =>
  api<MachineJob>(path, {
    method,
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })

export const createMachine = (host: string, input: MachineInput) =>
  send(base(host), 'POST', input)

export const powerMachine = (
  host: string,
  id: string,
  action: 'start' | 'stop' | 'restart'
) => send(`${base(host)}/${id}/${action}`, 'POST')

export const resizeMachine = (
  host: string,
  {
    id,
    cpus,
    memory,
    disk_gb,
  }: Pick<Machine, 'id' | 'cpus' | 'memory'> &
    Partial<Pick<Machine, 'disk_gb'>>,
  size: { cpus: number; memory_mb: number; disk_gb?: number }
) =>
  send(`${base(host)}/${id}/resize`, 'POST', {
    ...size,
    current: { cpus, memory, ...(disk_gb == null ? {} : { disk_gb }) },
  })

export const deleteMachine = (host: string, id: string) =>
  send(`${base(host)}/${id}`, 'DELETE')

export const dismissJob = (host: string, job: string) =>
  send(`${base(host)}/jobs/${job}`, 'DELETE')
