import type { ComponentType } from 'react'
import { resolveByDashPrefix } from './dash-prefix-lookup'
import {
  iconFileForVendor,
  type VendorIconFileEntry,
} from './vendor-icon-files'

export type VendorIconComponent = ComponentType<{ className?: string }>
export type VendorIconLoader = () => Promise<{ default: VendorIconComponent }>

// 按变体深导入：根入口每个图标会挂上 Avatar/Combine（依赖 @lobehub/ui + antd-style），
// 打包器摇不掉，日志页因此多拉 1.2MB。共用 loader 的别名复用同一引用以便 Promise 缓存命中。
const loadBedrockColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Bedrock/components/Color')
const loadFireworksColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Fireworks/components/Color')
const loadGoogleColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Google/components/Color')
const loadTogetherColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Together/components/Color')

/**
 * vendor/provider slug -> 按需加载的本地品牌图标组件 loader(离线可用)。
 * 未覆盖的 slug 由 vendor-icon-files 的本地静态 SVG（public/model-icons）与
 * monogram 逐级兜底,视觉与云端价格表 providers 字典下发的 icon 一致。
 */
const VENDOR_ICON_LOADERS: Record<string, VendorIconLoader> = {
  // 主力厂商(与云端价格表 vendor slug 对齐)
  anthropic: () => import('@lobehub/icons/es/Claude/components/Color'),
  openai: () => import('@lobehub/icons/es/OpenAI/components/Mono'),
  google: loadGoogleColor,
  meta: () => import('@lobehub/icons/es/Meta/components/Color'),
  deepseek: () => import('@lobehub/icons/es/DeepSeek/components/Color'),
  alibaba: () => import('@lobehub/icons/es/Alibaba/components/Color'),
  qwen: () => import('@lobehub/icons/es/Qwen/components/Color'),
  mistral: () => import('@lobehub/icons/es/Mistral/components/Color'),
  xai: () => import('@lobehub/icons/es/Grok/components/Mono'),
  cohere: () => import('@lobehub/icons/es/Cohere/components/Color'),
  ai21: () => import('@lobehub/icons/es/Ai21/components/BrandColor'),
  moonshotai: () => import('@lobehub/icons/es/Moonshot/components/Mono'),
  zhipuai: () => import('@lobehub/icons/es/Zhipu/components/Color'),
  minimax: () => import('@lobehub/icons/es/Minimax/components/Color'),
  perplexity: () => import('@lobehub/icons/es/Perplexity/components/Color'),
  stepfun: () => import('@lobehub/icons/es/Stepfun/components/Mono'),
  baidu: () => import('@lobehub/icons/es/Baidu/components/Color'),
  tencent: () => import('@lobehub/icons/es/Tencent/components/Color'),
  bytedance: () => import('@lobehub/icons/es/ByteDance/components/Color'),
  '01-ai': () => import('@lobehub/icons/es/Yi/components/Color'),
  nvidia: () => import('@lobehub/icons/es/Nvidia/components/Color'),
  ibm: () => import('@lobehub/icons/es/IBM/components/Mono'),
  liquid: () => import('@lobehub/icons/es/Liquid/components/Mono'),
  amazon: () => import('@lobehub/icons/es/Aws/components/Color'),
  inception: () => import('@lobehub/icons/es/Inception/components/Mono'),
  morph: () => import('@lobehub/icons/es/Morph/components/Color'),
  '360': () => import('@lobehub/icons/es/Ai360/components/Color'),
  microsoft: () => import('@lobehub/icons/es/Microsoft/components/Color'),
  iflytek: () => import('@lobehub/icons/es/Spark/components/Color'),
  tii: () => import('@lobehub/icons/es/TII/components/Color'),
  jina: () => import('@lobehub/icons/es/Jina/components/Mono'),
  voyage: () => import('@lobehub/icons/es/Voyage/components/Color'),
  baai: () => import('@lobehub/icons/es/BAAI/components/Mono'),
  bfl: () => import('@lobehub/icons/es/Bfl/components/Mono'),
  kling: () => import('@lobehub/icons/es/Kling/components/Color'),
  recraft: () => import('@lobehub/icons/es/Recraft/components/Mono'),
  longcat: () => import('@lobehub/icons/es/LongCat/components/Color'),
  // LobeHub 品牌兜底集
  alephalpha: () => import('@lobehub/icons/es/AlephAlpha/components/Mono'),
  antgroup: () => import('@lobehub/icons/es/AntGroup/components/Color'),
  arcee: () => import('@lobehub/icons/es/Arcee/components/Color'),
  assemblyai: () => import('@lobehub/icons/es/AssemblyAI/components/Color'),
  baichuan: () => import('@lobehub/icons/es/Baichuan/components/Color'),
  coqui: () => import('@lobehub/icons/es/Coqui/components/Color'),
  databricks: () => import('@lobehub/icons/es/Dbrx/components/Color'),
  elevenlabs: () => import('@lobehub/icons/es/ElevenLabs/components/Mono'),
  essentialai: () => import('@lobehub/icons/es/EssentialAI/components/Color'),
  fishaudio: () => import('@lobehub/icons/es/FishAudio/components/Mono'),
  haiper: () => import('@lobehub/icons/es/Haiper/components/Mono'),
  hedra: () => import('@lobehub/icons/es/Hedra/components/Mono'),
  ideogram: () => import('@lobehub/icons/es/Ideogram/components/Mono'),
  inflection: () => import('@lobehub/icons/es/Inflection/components/Mono'),
  internlm: () => import('@lobehub/icons/es/InternLM/components/Color'),
  kwaipilot: () => import('@lobehub/icons/es/Kwaipilot/components/Color'),
  llava: () => import('@lobehub/icons/es/LLaVA/components/Color'),
  luma: () => import('@lobehub/icons/es/Luma/components/Color'),
  midjourney: () => import('@lobehub/icons/es/Midjourney/components/Mono'),
  myshell: () => import('@lobehub/icons/es/MyShell/components/Color'),
  nousresearch: () => import('@lobehub/icons/es/NousResearch/components/Mono'),
  novelai: () => import('@lobehub/icons/es/NovelAI/components/Mono'),
  openchat: () => import('@lobehub/icons/es/OpenChat/components/Color'),
  pika: () => import('@lobehub/icons/es/Pika/components/Mono'),
  pixverse: () => import('@lobehub/icons/es/PixVerse/components/Color'),
  runway: () => import('@lobehub/icons/es/Runway/components/Mono'),
  rwkv: () => import('@lobehub/icons/es/Rwkv/components/Color'),
  sensenova: () => import('@lobehub/icons/es/SenseNova/components/Color'),
  skywork: () => import('@lobehub/icons/es/Skywork/components/Color'),
  stability: () => import('@lobehub/icons/es/Stability/components/Color'),
  suno: () => import('@lobehub/icons/es/Suno/components/Mono'),
  tripo: () => import('@lobehub/icons/es/Tripo/components/Color'),
  upstage: () => import('@lobehub/icons/es/Upstage/components/Color'),
  vidu: () => import('@lobehub/icons/es/Vidu/components/Color'),
  xuanyuan: () => import('@lobehub/icons/es/Xuanyuan/components/Color'),
  yandex: () => import('@lobehub/icons/es/Yandex/components/Mono'),
  // 常见 provider 渠道(供应商价格对比等场景)
  openrouter: () => import('@lobehub/icons/es/OpenRouter/components/Mono'),
  groq: () => import('@lobehub/icons/es/Groq/components/Mono'),
  azure: () => import('@lobehub/icons/es/Azure/components/Color'),
  together: loadTogetherColor,
  'together-ai': loadTogetherColor,
  fireworks: loadFireworksColor,
  'fireworks-ai': loadFireworksColor,
  ollama: () => import('@lobehub/icons/es/Ollama/components/Mono'),
  bedrock: loadBedrockColor,
  'amazon-bedrock': loadBedrockColor,
  'google-vertex': loadGoogleColor,
}

const iconPromises = new Map<
  VendorIconLoader,
  Promise<VendorIconComponent | null>
>()
const resolvedIcons = new Map<VendorIconLoader, VendorIconComponent>()
const iconListeners = new Map<VendorIconLoader, Set<() => void>>()

/** slug 精确命中 -> 最长 dash 前缀家族回退(与 SVG 映射规则一致) */
export function getVendorIconLoader(slug: string): VendorIconLoader | null {
  return resolveByDashPrefix(slug, VENDOR_ICON_LOADERS)
}

/** 同步读取已加载完成的图标组件，未加载则返回 null。 */
export function getLoadedVendorIcon(
  loader: VendorIconLoader | null
): VendorIconComponent | null {
  return loader ? (resolvedIcons.get(loader) ?? null) : null
}

/** 按需加载图标组件，同一个 loader 全局只 import 一次。 */
export function loadVendorIcon(
  loader: VendorIconLoader
): Promise<VendorIconComponent | null> {
  const existing = iconPromises.get(loader)
  if (existing) return existing
  const promise = loader()
    .then((mod) => {
      resolvedIcons.set(loader, mod.default)
      for (const listener of iconListeners.get(loader) ?? []) {
        listener()
      }
      return mod.default
    })
    .catch(() => null)
  iconPromises.set(loader, promise)
  return promise
}

/** 订阅图标按需加载完成事件（供 useSyncExternalStore 使用）。 */
export function subscribeVendorIcon(
  loader: VendorIconLoader | null,
  onStoreChange: () => void
): () => void {
  if (!loader || resolvedIcons.has(loader)) {
    return () => {}
  }
  let listeners = iconListeners.get(loader)
  if (!listeners) {
    listeners = new Set()
    iconListeners.set(loader, listeners)
  }
  listeners.add(onStoreChange)
  void loadVendorIcon(loader)
  return () => {
    listeners.delete(onStoreChange)
    if (listeners.size === 0) {
      iconListeners.delete(loader)
    }
  }
}

export interface ModelVendorEntry {
  vendor: string
  /** 按需加载的本地图标组件 loader(可能为空,走静态 SVG/monogram 兜底) */
  iconLoader: VendorIconLoader | null
  /** public/model-icons 下的静态 SVG */
  iconFile: VendorIconFileEntry | null
}

/** 按 vendor slug 组装图标条目 */
export function getVendorEntry(vendor: string): ModelVendorEntry {
  return {
    vendor,
    iconLoader: getVendorIconLoader(vendor),
    iconFile: iconFileForVendor(vendor),
  }
}
