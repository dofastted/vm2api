import { useMemo, useState } from 'react'
import { queryOptions, skipToken, useQuery } from '@tanstack/react-query'
import {
  DEFAULT_SIZE,
  lines,
  RESTART,
  sizeOf,
  sizeProblem,
  splitCommand,
  SYSTEMS,
  tightness,
  type Host,
  type SizeDraft,
} from './model'
import { portProblem, suggestPorts, takenPorts } from './ports'
import {
  kvmQueryOptions,
  type Machine,
  type MachineInput,
  type MachineKind,
} from './queries'
import { checkKey, lastKey } from './ssh-key'

export type PurposeId = 'web' | 'server' | 'linux' | 'own'

export type Draft = {
  /** 还没选用途时为 null。 */
  purpose: PurposeId | null
  host: string
  kind: MachineKind
  image: string
  os: string
  size: SizeDraft
  sshKey: string
  name: string
  ports: string
  /** 用户自己动过端口，就不再跟着镜像换。 */
  portsTouched: boolean
  env: string
  restart: string
  cmd: string
}

export const newDraft = (host: string): Draft => ({
  purpose: null,
  host,
  kind: 'docker',
  image: '',
  os: SYSTEMS[0].id,
  size: DEFAULT_SIZE,
  sshKey: lastKey(),
  name: '',
  ports: '',
  portsTouched: false,
  env: '',
  restart: RESTART[0].value,
  cmd: '',
})

/** 打开面板以后新建的一台，和当时填的内容。 */
export type Recent = {
  /** 任务的 id，也是机器自己的 id。 */
  id: string
  host: string
  name: string
  kind: MachineKind
  draft: Draft
}

/**
 * 后端的任务不带创建时填的内容，这里记着才能「改一下再建」。放在查询缓存里：离开这一页再
 * 回来还在，退出登录时跟着清掉；环境变量里可能有密码，所以不写进浏览器存储。
 */
export const recentQueryOptions = queryOptions({
  queryKey: ['panel', 'machines-recent'] as const,
  queryFn: skipToken,
  initialData: [] as Recent[],
  staleTime: Infinity,
  gcTime: Infinity,
})

function nameProblem(name: string, machines: Machine[]): string | null {
  if (!name) return null
  if (!/^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$/.test(name)) {
    return '名称只能用字母、数字和 _ . -，以字母或数字开头，最长 63 个字。'
  }
  return machines.some((m) => m.name === name)
    ? '这个名称已经有机器在用了。'
    : null
}

/** 新建时填的内容，以及现在能不能建、还差什么。 */
export function useDraft(
  hosts: Host[],
  machines: Record<string, Machine[]>,
  init: Draft
) {
  const [d, setD] = useState(init)
  const set = (patch: Partial<Draft>) =>
    setD((old) => {
      const next = { ...old, ...patch }
      const moved =
        next.image !== old.image ||
        next.host !== old.host ||
        next.kind !== old.kind ||
        next.portsTouched !== old.portsTouched
      if (moved && !next.portsTouched) {
        next.ports =
          next.kind === 'docker'
            ? suggestPorts(next.image, takenPorts(machines[next.host] ?? []))
            : ''
      }
      return next
    })

  const kvm = d.kind === 'kvm'
  const host = hosts.find((h) => h.id === d.host && !h.blocked)
  const there = useMemo(() => machines[d.host] ?? [], [machines, d.host])
  const taken = useMemo(() => takenPorts(there), [there])
  const key = useMemo(() => checkKey(d.sshKey), [d.sshKey])
  const size = sizeOf(d.size, d.kind)

  // 第一次检查要在宿主机上拉一个小镜像，所以选了 KVM 才查。
  const probe = useQuery(kvmQueryOptions(d.host, kvm && !!host))
  const noKvm = !kvm
    ? null
    : probe.error
      ? `检查 KVM 失败：${probe.error.message}`
      : probe.data?.ok === false
        ? (probe.data.reason ?? '这台宿主机不支持 KVM')
        : null
  const checking = kvm && !!host && probe.isFetching && !probe.data?.ok

  const badEnv = lines(d.env).find((l) => !/^[A-Za-z_][A-Za-z0-9_]*=/.test(l))
  const errors = {
    port: portProblem(lines(d.ports), taken, kvm),
    name: nameProblem(d.name.trim(), there),
    env: !kvm && badEnv ? `「${badEnv}」写得不对，要写成 名字=值。` : null,
  }
  const sizeError = size && host ? sizeProblem(size, host) : null

  /** 现在还不能建的原因，按页面从上到下的顺序；能建为 null。 */
  const missing = !host
    ? '先选一台能用的宿主机'
    : checking
      ? '正在检查这台宿主机能不能建 KVM'
      : noKvm
        ? '这台宿主机不能建 KVM'
        : !kvm && !d.image.trim()
          ? '还没填镜像名'
          : !size
            ? '还没填好大小'
            : (sizeError ??
              errors.port ??
              errors.name ??
              errors.env ??
              (!kvm || key.state === 'ok'
                ? null
                : key.state === 'empty'
                  ? '还差 SSH 公钥'
                  : 'SSH 公钥不对'))

  const input = (): MachineInput => ({
    kind: d.kind,
    ...size,
    name: d.name.trim() || undefined,
    ports: lines(d.ports),
    ...(kvm
      ? { os: d.os, ssh_key: key.state === 'ok' ? key.key : '' }
      : {
          image: d.image.trim(),
          env: lines(d.env),
          restart: d.restart,
          cmd: splitCommand(d.cmd),
        }),
  })

  return {
    d,
    set,
    hosts,
    host,
    taken,
    key,
    size,
    errors,
    missing,
    input,
    tight: size && host && !sizeError ? tightness(size, host) : [],
    kvm: { checking, reason: noKvm, recheck: () => void probe.refetch() },
  }
}

export type Form = ReturnType<typeof useDraft>
