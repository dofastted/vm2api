import type { ComputerOsOption } from '@/types/panel-routing'
import type { RuntimeType } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { localProxyText } from '@/lib/vm-status'
import { normalizeComputerOs } from '@/features/vm/machine-spec'

export type PackageFacts = {
  ok: true
  version: number
  stateless: boolean
  id: string
  name: string
  platform: string
  isCodex: boolean
  isGemini: boolean
  runtimeType: RuntimeType | null
  runtime: string
  kernel: string
  timezone: string
  email: string
  fingerprint: string
  hasFingerprint: boolean
  /** 包里 `vm.target_computer_os`，否则 `vm.computer_os`（未写为 null）。 */
  computerOs: ComputerOsOption | null
  /** `vm.computer_spec.os`：包带固定规格时系统由规格决定。 */
  specOs: ComputerOsOption | null
  /** 与后端 `imported_identity` 同口径：带指纹 / 机器档案 / 计算机文件时保留原身份，不新建计算机。 */
  keepsIdentity: boolean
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

function classifyPackagePlatform(raw: unknown): string | null {
  const value = textOf(raw, 24).toLowerCase()
  if (!value) return null
  if (value === 'gemini') return 'gemini'
  if (['openai', 'codex', 'gpt', 'chatgpt'].includes(value)) return 'openai'
  if (['anthropic', 'claude'].includes(value)) return 'anthropic'
  return `unknown:${value}`
}

function extractEmail(
  root: Record<string, unknown>,
  credential: Record<string, unknown> | null
): string {
  const account = record(root.account)
  const fromAccount =
    textOf(account?.email, 160) || textOf(account?.principal_email, 160)
  if (fromAccount) return fromAccount
  if (!credential) return '—'
  const data = record(credential.data)
  const fromData =
    textOf(data?.email, 160) || textOf(data?.principal_email, 160)
  if (fromData) return fromData
  const exp = record(credential.export)
  const accounts = Array.isArray(exp?.accounts)
    ? exp.accounts
    : Array.isArray(credential.accounts)
      ? credential.accounts
      : []
  const first = record(accounts[0])
  const firstCred = record(first?.credentials)
  const firstExtra = record(first?.extra)
  const claudeOauth = record(credential.claudeAiOauth)
  const apiKeyObj = record(credential.anthropicApiKey)
  const oauthAcct = record(credential.oauthAccount)
  return (
    textOf(firstCred?.email, 160) ||
    textOf(firstCred?.email_address, 160) ||
    textOf(firstExtra?.email_address, 160) ||
    textOf(first?.email, 160) ||
    textOf(claudeOauth?.email, 160) ||
    textOf(claudeOauth?.email_address, 160) ||
    textOf(claudeOauth?.emailAddress, 160) ||
    textOf(apiKeyObj?.email, 160) ||
    textOf(apiKeyObj?.email_address, 160) ||
    textOf(oauthAcct?.emailAddress, 160) ||
    textOf(oauthAcct?.email, 160) ||
    textOf(credential.email, 160) ||
    textOf(credential.email_address, 160) ||
    textOf(credential.emailAddress, 160) ||
    '—'
  )
}

function extractFingerprintSummary(env: Record<string, unknown> | null): {
  label: string
  present: boolean
} {
  if (!env) return { label: '新建指纹', present: false }
  const cp = record(env.computer_profile)
  const cpDevice = record(cp?.device)
  if (cpDevice) {
    const host = textOf(cpDevice.hostname, 40)
    const installId = textOf(cpDevice.installation_id, 12)
    const sf = record(env.system_files)
    const parts = [
      host || null,
      installId ? `id:${installId.slice(0, 8)}` : null,
      sf ? '含系统文件' : null,
    ].filter(Boolean)
    return {
      label: parts.length ? `保留 (${parts.join(' · ')})` : '保留完整指纹',
      present: true,
    }
  }
  const mp = record(env.machine_profile)
  const fp = record(env.fingerprint)
  const cf = record(env.computer_files)
  const machine = record(env.machine)
  const fileCount = cf ? Object.keys(cf).length : 0
  if (mp || fp || fileCount > 0 || machine) {
    const os = textOf(mp?.os_family || fp?.os_family, 16)
    const host = textOf(mp?.hostname || fp?.hostname, 40)
    const parts = [
      os || null,
      host || null,
      fileCount > 0 ? `${fileCount} 个文件` : null,
      textOf(machine?.mac, 24) ? '含 MAC' : null,
    ].filter(Boolean)
    return {
      label: parts.length ? `保留 (${parts.join(' · ')})` : '保留完整指纹',
      present: true,
    }
  }
  return { label: '新建指纹', present: false }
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
  const parsed = record(doc)
  const root =
    parsed && record(parsed.package) ? record(parsed.package) : parsed
  if (!root || root.type !== 'vm2api-vm-package') {
    return { ok: false, error: '这不是 vm2api 单槽包' }
  }
  const version = Number(root.version) || 1
  if (version !== 1 && version !== 2) {
    return { ok: false, error: `不支持的包版本 v${version}` }
  }
  const vm = record(root.vm)
  if (!vm) return { ok: false, error: '包里没有 vm' }
  const proxy = record(root.proxy)
  const credential = record(root.credential)
  const environment = record(root.environment)
  const kind = textOf(
    proxy?.kind || proxy?.scheme || proxy?.protocol
  ).toLowerCase()
  let proxyText = '未带代理'
  if (proxy) {
    if (kind === 'local' || proxy.host === 'local') {
      proxyText = `${localProxyText()}（本地代理）`
    } else {
      const scheme = kind === 'http' ? 'http' : 'socks5'
      const endpoint = [textOf(proxy.host), proxy.port]
        .filter(Boolean)
        .join(':')
      proxyText = endpoint ? `${scheme}://${endpoint}` : scheme.toUpperCase()
    }
  }
  const vmPlatformKind = classifyPackagePlatform(vm.platform)
  const vmFamilyKind = classifyPackagePlatform(vm.family)
  if (vmPlatformKind && vmFamilyKind && vmPlatformKind !== vmFamilyKind) {
    return { ok: false, error: 'vm.platform 与 vm.family 冲突' }
  }
  const explicitPlatform = vmPlatformKind || vmFamilyKind
  const credPlatform = textOf(credential?.platform, 24).toLowerCase()
  const credPlatformKind = classifyPackagePlatform(credential?.platform)
  const resolvedPlatform =
    explicitPlatform === 'gemini' ||
    explicitPlatform === 'openai' ||
    explicitPlatform === 'anthropic'
      ? explicitPlatform
      : explicitPlatform
        ? 'anthropic'
        : credPlatformKind === 'gemini' || credPlatformKind === 'openai'
          ? credPlatformKind
          : 'anthropic'
  const isGemini = resolvedPlatform === 'gemini'
  const isCodex = resolvedPlatform === 'openai'

  let credentialText = '无凭证'
  if (credential) {
    if (isGemini || credPlatform === 'gemini') {
      const authMethod = textOf(
        credential.auth_method || vm.auth_method
      ).toLowerCase()
      credentialText =
        authMethod === 'api_key' ? 'Gemini API Key' : 'Gemini OAuth'
    } else if (credPlatformKind === 'openai' || isCodex) {
      credentialText = 'Codex 凭证'
    } else {
      const exp = record(credential.export)
      const first = Array.isArray(exp?.accounts)
        ? record(exp.accounts[0])
        : null
      const mode = textOf(
        first?.type || credential.type || record(root.account)?.mode
      ).toLowerCase()
      credentialText =
        mode === 'apikey' || record(credential.anthropicApiKey)
          ? 'Claude API Key'
          : 'Claude OAuth'
    }
  }
  const platform =
    textOf(vm.platform || vm.family) ||
    (isGemini ? 'gemini' : isCodex ? 'openai' : '—')
  const rawRuntime = textOf(
    root.runtime_type ?? vm.runtime_type ?? environment?.runtime_type
  ).toLowerCase()
  const runtimeType: RuntimeType | null = isGemini
    ? 'host'
    : rawRuntime === 'host' || rawRuntime === 'host-kernel'
      ? 'host'
      : rawRuntime === 'kvm' || rawRuntime === 'qemu'
        ? 'kvm'
        : rawRuntime === 'docker'
          ? 'docker'
          : null
  const effectiveRuntime: RuntimeType =
    runtimeType ?? (isCodex || isGemini ? 'host' : 'docker')
  const runtimeLabel = isGemini
    ? 'Gemini 宿主环境'
    : effectiveRuntime === 'host'
      ? '宿主机服务'
      : effectiveRuntime === 'kvm'
        ? '虚拟机 (KVM)'
        : '容器 (Docker)'
  const rawId = textOf(vm.id)
  const stateless = version === 2 || root.stateless === true || !rawId
  const envTz = textOf(
    record(record(environment?.computer_profile)?.egress)?.geo &&
      record(record(record(environment?.computer_profile)?.egress)?.geo)
        ?.timezone
  )
  const fpSummary = extractFingerprintSummary(environment)
  const specOs = normalizeComputerOs(record(vm.computer_spec)?.os)
  return {
    ok: true,
    version,
    stateless,
    id: stateless ? '自动顺延（无状态）' : rawId,
    name: textOf(vm.name) || '自动编号',
    platform,
    isCodex,
    isGemini,
    runtimeType,
    runtime: runtimeLabel,
    kernel: isGemini
      ? 'CRAGGemini 宿主'
      : effectiveRuntime === 'host'
        ? '宿主机（无容器镜像）'
        : textOf(vm.kernel) || '—',
    timezone: textOf(vm.timezone) || envTz || '—',
    email: extractEmail(root, credential),
    fingerprint: fpSummary.label,
    hasFingerprint: fpSummary.present,
    computerOs:
      normalizeComputerOs(vm.target_computer_os) ??
      normalizeComputerOs(vm.computer_os),
    specOs: specOs === 'auto' ? null : specOs,
    keepsIdentity: !!(
      record(environment?.fingerprint) ||
      record(environment?.machine_profile) ||
      record(environment?.computer_files)
    ),
    proxy: proxyText,
    credential: credentialText,
  }
}

const FACTS = [
  ['id', '槽位'],
  ['name', '名称'],
  ['platform', '平台'],
  ['email', '邮箱'],
  ['runtime', '形态'],
  ['kernel', '系统'],
  ['fingerprint', '环境指纹'],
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
          <dd
            className='truncate font-mono text-xs text-foreground'
            title={facts[key]}
          >
            {facts[key]}
          </dd>
        </div>
      ))}
    </dl>
  )
}
