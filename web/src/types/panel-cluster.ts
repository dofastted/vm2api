export type ClusterLinkState =
  'idle' | 'connecting' | 'ready' | 'backoff' | 'error'

export type ClusterNodePlatform = 'linux' | 'darwin'

export type ClusterNodeCreator = {
  source: 'session' | 'master_key'
  user_id: string | null
  username: string | null
}

export type ClusterApiNode = {
  id: string
  label: string
  host: string
  port: number
  username: string
  auth_type: 'key' | 'password'
  host_key_alg: string
  host_key_sha256: string
  jump_node_id: string | null
  created_at: string
  updated_at: string
  created_by?: ClusterNodeCreator | null
  platform?: ClusterNodePlatform
  link: {
    state: ClusterLinkState
    error?: { code: string; message: string } | null
    attempt?: number
    connected_at?: string | null
    next_retry_at?: string | null
    host_key?: { alg: string; sha256: string } | null
  }
  health: {
    latency_ms: number | null
    docker: { ok: boolean; error: string | null }
    containers: { total: number | null; running: number | null } | null
    host?: NodeHostStats | null
    checked_at: string
  } | null
  bridge: {
    socket_path: string
    listening: boolean
    error: string | null
    active: number
  } | null
  install: DockerInstallJob | null
  memory_pressure?: HostMemoryPressure | null
  direct_link?: ClusterDirectLink | null
}

export type ClusterDirectLink = {
  address: string
  port: number
  state: 'ok' | 'down' | 'pending'
  latency_ms: number | null
  error: string | null
  gate_error: string | null
  checked_at: string | null
}

export type ClusterDisk = {
  device: string
  mount: string
  total: number
  used: number
  pct: number
}

export type NodeHostStats = {
  cpu_count: number
  load1: number
  load5: number | null
  load15: number | null
  cpu_pct: number
  mem_total: number
  mem_used: number
  mem_pct: number
  containers_mem: number | null
  disk_total?: number | null
  disk_used?: number | null
  disk_pct?: number | null
  disks?: ClusterDisk[]
}

export type DockerInstallJob = {
  status: 'running' | 'done' | 'failed'
  log: string
  exit_code: number | null
  started_at: string
  finished_at: string | null
}

export type SlotImageJob = {
  status: 'running' | 'done' | 'failed'
  ref: string
  kernel: string
  log: string
  started_at: string
  finished_at: string | null
}

export type PreflightCheckId =
  | 'ssh'
  | 'docker'
  | 'arch'
  | 'memory'
  | 'disk'
  | 'sudo'
  | 'swap'
  | 'image'
  | 'hostd'
  | 'relay'
  | 'kvm'
  | 'runtime'
  | 'macos'
  | 'launchd'
  | 'sleep'
  | 'socket_path'
  | 'payload'

export type PreflightCheck = {
  id: PreflightCheckId
  ok: boolean
  level: 'error' | 'warn'
  message: string
}

export type NodePreflight = {
  node_id: string
  ok: boolean
  image: { ref: string; present: boolean; job: SlotImageJob | null }
  checks: PreflightCheck[]
}

export type ClusterNodeInput = {
  label?: string
  host: string
  port: number
  username: string
  auth_type: 'key' | 'password'
  private_key?: string
  passphrase?: string
  password?: string
  jump_node_id?: string | null
  host_key_sha256?: string
  host_key_alg?: string
}

export type ClusterProbeResult = {
  host_key: { alg: string; sha256: string }
  docker: { ok: boolean; error: string | null }
  uname: string | null
  platform?: ClusterNodePlatform
  existing_id: string | null
}

export type ClusterNodePatch = {
  expected_updated_at: string
  label?: string
  host?: string
  port?: number
  username?: string
  auth_type?: 'key' | 'password'
  private_key?: string
  passphrase?: string
  password?: string
}

export type ClusterNodeUpdateProbe = {
  host_key: { alg: string; sha256: string }
  docker: { ok: boolean; error: string | null }
  platform?: ClusterNodePlatform
  vm_count: number
  dependent_count: number
}

export type DockerInfo = {
  version: string | null
  api_version: string | null
  os: string | null
  arch: string | null
  cpus: number | null
  mem_bytes: number | null
  containers: number | null
  running: number | null
  images: number | null
}

export type DockerContainer = {
  id: string
  name: string
  image: string
  state: string
  status: string
  created_at: string | null
  ports: string[]
  managed: boolean
  vm_id: string | null
  role: 'slot' | 'egress' | null
}

export type DockerContainerInput = {
  image: string
  name?: string
  ports?: string[]
  env?: string[]
  restart?: 'no' | 'always' | 'unless-stopped' | 'on-failure'
}

export type DockerLogs = {
  tty: boolean
  lines: { stream: 'stdout' | 'stderr'; text: string }[]
}

export type ClusterLocalStatus = {
  checked_at: string
  control: {
    mode: 'process' | 'container'
    container: string | null
    network_mode: string | null
    listen_host: string | null
    listen_port: number | null
    loopback_only: boolean
  }
  nat: {
    public_ip: string | null
    observed_via: { id: string; label: string } | null
    local_ips: string[]
    behind_nat: boolean | null
    inbound: 'open' | 'closed' | 'loopback' | null
    note?: string
  }
  docker: {
    ok: boolean
    version: string | null
    running: number | null
    containers: number | null
    slots: number | null
    slots_mem?: number | null
    managed_containers?: number | null
    error: string | null
  }
  disks?: ClusterDisk[]
  disk?: {
    disk_total: number | null
    disk_used: number | null
    disk_pct: number | null
  }
  kvm?: {
    ok: boolean
    accel: 'kvm' | 'tcg' | null
    error: string | null
  }
}

export type HostMemoryPressure = {
  level: 'ok' | 'tight' | 'critical'
  ratio: number
}
