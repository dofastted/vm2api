import { queryOptions } from '@tanstack/react-query'
import type { DockerLogs } from '@/types/panel-cluster'
import { api } from '@/lib/api'

/** 控制面所在主机；其余宿主机用节点 id。 */
export const LOCAL_HOST = 'local'

export type MachineKind = 'docker' | 'kvm'

export type Machine = {
  id: string
  machine_id: string | null
  kind: MachineKind
  name: string | null
  image: string
  state: string
  /** 配置有没有读到。没读到时下面的 null 不代表「没设上限」或「没开端口」。 */
  inspected: boolean
  exit_code: number | null
  created_at: string | null
  started_at: string | null
  /** 上限；没设为 null。 */
  cpus: number | null
  memory: number | null
  /** 读不到这台的配置时为 null。 */
  ports: string[] | null
  restart: string | null
  command: string[] | null
  /** 以下只有 KVM 有。 */
  os: string | null
  disk_gb: number | null
  ssh_port: number | null
}

/** 后台任务。成功的会直接消失，结果看列表；有提醒的留着，状态是 done。 */
export type MachineJob = {
  id: string
  /** 操作的容器；创建任务在容器建出来之前为 null。 */
  machine: string | null
  kind: MachineKind
  name: string
  action: 'create' | 'start' | 'stop' | 'restart' | 'resize' | 'delete'
  step: string
  status: 'running' | 'failed' | 'done'
  error: string | null
  /** 做成了，但有事要告诉用户。 */
  notice: string | null
  started_at: string
}

export type HostMachines = {
  /** 从外面访问这台宿主机的地址；本机没配置时为 null。 */
  address: string | null
  machines: Machine[]
  jobs: MachineJob[]
}

/** 正在用的核数和占用宿主机的字节；读不到为 null。 */
export type MachineUsage = {
  cpu: number | null
  memory: number | null
  /** 只有 KVM 有：虚拟机内部还剩多少内存，SSH 有没有响应。 */
  free?: number | null
  ssh?: boolean | null
}

/** 这台宿主机能不能建 KVM 虚拟机。 */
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
    // 有任务在跑时跟紧一点，步骤和结果才看得到。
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

/** 带上页面看到的大小：和机器现在的不一致时后端拒绝，免得把别处改过的写回去。 */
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
