import type { Vm } from '@/types/panel-vm'
import { isCodexVm } from '@/lib/vm-kind'
import {
  DEFAULT_RESOLVED_ENGINE,
  inferenceEngineLabel,
  normalizeInferenceEngine,
} from './engine-contract'

export type KernelDataplane = 'wrap' | 'cc' | 'crag'

export function kernelRouteLabel(
  dataplane: unknown,
  cragVersion?: unknown
): string {
  if (dataplane === 'crag' && cragVersion === 'v2') return 'CRAG v2 原生内核'
  if (dataplane === 'crag') return 'CRAG（旧配置已退役）'
  if (dataplane === 'cc') return 'wrap kernel（旧 cc 配置已退役）'
  return 'cli-node + wrap kernel'
}

export function kernelRouteHint(
  dataplane: unknown,
  cragVersion?: unknown
): string {
  if (dataplane === 'crag' && cragVersion === 'v2') {
    return '使用 CRAG v2 原生内核直接运行，不经过 cli-node 与 cli-hop 转发。'
  }
  if (dataplane === 'crag') {
    return '该槽保留旧版 CRAG 配置；当前版本已退役 legacy 兼容内核，请在「内核」页重装 CRAG。'
  }
  if (dataplane === 'cc') {
    return '该槽保留旧 cc 配置；cc-node 已退役，建议在「内核」页切换至 CRAG 或 cli-node + wrap kernel。'
  }
  return 'cli-node 兼容路线：使用 cli-node 托管会话，经 wrap 内核与 cli-hop 转发调用。'
}

/**
 * 状态旁边写的推理内核。Claude 槽的引擎都是 Rust，分不出差别，所以写实际走的内核路线；
 * 引擎和完整路线放悬停提示。
 */
export function slotKernel(vm: Vm): { label: string; title: string } {
  if (vm.gemini) {
    const version = String(vm.gemini.kernel_version || '').trim()
    return {
      label: 'CRAGGemini',
      title: ['内核：CRAGGemini', version].filter(Boolean).join(' '),
    }
  }
  const engine = inferenceEngineLabel(
    normalizeInferenceEngine(
      vm.resolved_inference_engine ?? vm.runtime?.engine,
      DEFAULT_RESOLVED_ENGINE
    )
  )
  if (isCodexVm(vm)) {
    return { label: `Codex ${engine}`, title: `内核：Codex · 引擎 ${engine}` }
  }
  const dataplane = vm.resolved_dataplane ?? vm.dataplane
  const version = vm.resolved_crag_kernel_version ?? vm.crag_kernel_version
  const label =
    dataplane !== 'crag'
      ? 'cli-node'
      : version === 'v2'
        ? 'CRAG v2'
        : version === 'legacy'
          ? 'CRAG 旧版'
          : 'CRAG'
  const route =
    dataplane === 'crag' && !version
      ? 'CRAG'
      : kernelRouteLabel(dataplane, version)
  return { label, title: `内核：${route} · 引擎 ${engine}` }
}
