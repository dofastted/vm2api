import type { RuntimeType } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { localProxyText } from '@/lib/vm-status'

export type PackageFacts = {
  ok: true
  id: string
  name: string
  platform: string
  isCodex: boolean
  runtimeType: RuntimeType | null
  runtime: string
  kernel: string
  timezone: string
  proxy: string
  credential: string
}

export type PackageRead =
  { ok: false; error: string } | ({ ok: true } & PackageFacts)

function textOf(value: unknown, max = 80) {
  return String(value ?? '')
    .trim()
    .slice(0, max)
}

function record(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value as Record<string, unknown>
}

export function readPackageFacts(text: string): PackageRead | null {
  const raw = text.trim()
  if (!raw) return null
  let doc: unknown
  try {
    doc = JSON.parse(raw)
  } catch {
    return { ok: false, error: 'JSON 还不是一份完整的包' }
  }
  const root = record(doc)
  if (!root || root.type !== 'vm2api-vm-package') {
    return { ok: false, error: '这不是 vm2api 单槽包' }
  }
  const vm = record(root.vm)
  if (!vm) return { ok: false, error: '包里没有 vm' }
  const proxy = record(root.proxy)
  const credential = record(root.credential)
  const kind = textOf(proxy?.kind || proxy?.scheme).toLowerCase()
  let proxyText = '未带代理'
  if (proxy) {
    proxyText =
      kind === 'local' || proxy.host === 'local'
        ? `${localProxyText()}（本地代理）`
        : [textOf(proxy.host), proxy.port].filter(Boolean).join(':') || 'SOCKS5'
  }
  let credentialText = '无凭证'
  if (credential) {
    const platform = textOf(credential.platform).toLowerCase()
    credentialText = platform === 'openai' ? 'Codex 凭证' : 'Claude 凭证'
  }
  const platform = textOf(vm.platform || vm.family) || '—'
  const isCodex =
    ['openai', 'codex', 'gpt', 'chatgpt'].includes(
      textOf(vm.platform).toLowerCase()
    ) ||
    ['codex', 'openai', 'gpt'].includes(textOf(vm.family).toLowerCase()) ||
    textOf(credential?.platform).toLowerCase() === 'openai'
  const rawRuntime = textOf(root.runtime_type ?? vm.runtime_type).toLowerCase()
  const runtimeType: RuntimeType | null =
    rawRuntime === 'host' || rawRuntime === 'host-kernel'
      ? 'host'
      : rawRuntime === 'kvm' || rawRuntime === 'qemu'
        ? 'kvm'
        : rawRuntime === 'docker'
          ? 'docker'
          : null
  const effectiveRuntime: RuntimeType =
    runtimeType ?? (isCodex ? 'host' : 'docker')
  const runtimeLabel =
    effectiveRuntime === 'host'
      ? '宿主机服务'
      : effectiveRuntime === 'kvm'
        ? '虚拟机 (KVM)'
        : '容器 (Docker)'
  return {
    ok: true,
    id: textOf(vm.id) || '—',
    name: textOf(vm.name) || '—',
    platform,
    isCodex,
    runtimeType,
    runtime: runtimeLabel,
    kernel:
      effectiveRuntime === 'host'
        ? '宿主机（无容器镜像）'
        : textOf(vm.kernel) || '—',
    timezone: textOf(vm.timezone) || '—',
    proxy: proxyText,
    credential: credentialText,
  }
}

const FACTS = [
  ['id', '槽位'],
  ['name', '名称'],
  ['platform', '平台'],
  ['runtime', '形态'],
  ['kernel', '系统'],
  ['timezone', '时区'],
  ['proxy', '出口'],
  ['credential', '凭证'],
] as const

export function PackageFacts({
  text,
  className,
}: {
  text: string
  className?: string
}) {
  const facts = readPackageFacts(text)
  if (!facts) return null
  if (!facts.ok) {
    return <p className='text-xs text-destructive'>{facts.error}</p>
  }
  return (
    <dl
      className={cn(
        'grid grid-cols-2 gap-x-6 gap-y-3 sm:grid-cols-4',
        className
      )}
    >
      {FACTS.map(([key, label]) => (
        <div key={key} className='min-w-0'>
          <dt className='text-[11px] text-muted-foreground'>{label}</dt>
          <dd className='truncate font-mono text-xs text-foreground'>
            {facts[key]}
          </dd>
        </div>
      ))}
    </dl>
  )
}
