import { type ComponentType, type LazyExoticComponent, lazy } from 'react'
import AlibabaColor from '@lobehub/icons/es/Alibaba/components/Color'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import DeepSeekColor from '@lobehub/icons/es/DeepSeek/components/Color'
import GoogleColor from '@lobehub/icons/es/Google/components/Color'
import Moonshot from '@lobehub/icons/es/Moonshot/components/Mono'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'
import QwenColor from '@lobehub/icons/es/Qwen/components/Color'
import RwkvColor from '@lobehub/icons/es/Rwkv/components/Color'
import ZhipuColor from '@lobehub/icons/es/Zhipu/components/Color'
import { resolveByDashPrefix } from './dash-prefix-lookup'
import {
  iconFileForVendor,
  type VendorIconFileEntry,
} from './vendor-icon-files'

export type VendorIconComponent = ComponentType<{ className?: string }>
export type VendorIconLoader = () => Promise<{ default: VendorIconComponent }>
export type LazyVendorIconComponent = LazyExoticComponent<VendorIconComponent>

// 按变体深导入：根入口每个图标会挂上 Avatar/Combine（依赖 @lobehub/ui + antd-style），
// 打包器摇不掉，日志页因此多拉 1.2MB。
// 1. 高频主力厂商（含智谱、月之暗面）与无静态 SVG 备份的 useFillId 图标保持同步引入：
//    消除首屏主流多厂商样本的动态分片，同时避免 useFillId 跨静态/动态边界被拆成独立请求波及 12 条无关路由；
// 2. 其余 18 个依赖 useFillId 的品牌已在 public/model-icons/*-color.svg 内置同源 LobeHub 彩色 SVG，
//    直接走静态 SVG 兜底即可保持视觉一致且不产生额外 useFillId 公共块；
// 3. 剩余非 useFillId 品牌保留深导入按需 lazy 加载，共用 loader 的别名复用同一引用以便 Promise 去重。
const VENDOR_ICON_COMPONENTS: Record<string, VendorIconComponent> = {
  anthropic: ClaudeColor,
  openai: OpenAI,
  google: GoogleColor,
  'google-vertex': GoogleColor,
  deepseek: DeepSeekColor,
  alibaba: AlibabaColor,
  qwen: QwenColor,
  rwkv: RwkvColor,
  zhipuai: ZhipuColor,
  moonshotai: Moonshot,
}

const loadFireworksColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Fireworks/components/Color')
const loadTogetherColor: VendorIconLoader = () =>
  import('@lobehub/icons/es/Together/components/Color')

/**
 * vendor/provider slug -> 按需加载的本地品牌图标组件 loader(离线可用)。
 * 未覆盖的 slug 由 vendor-icon-files 的本地静态 SVG（public/model-icons）与
 * monogram 逐级兜底,视觉与云端价格表 providers 字典下发的 icon 一致。
 */
const VENDOR_ICON_LOADERS: Record<string, VendorIconLoader | null> = {
  // 主力厂商(与云端价格表 vendor slug 对齐)
  mistral: () => import('@lobehub/icons/es/Mistral/components/Color'),
  xai: () => import('@lobehub/icons/es/Grok/components/Mono'),
  cohere: () => import('@lobehub/icons/es/Cohere/components/Color'),
  ai21: () => import('@lobehub/icons/es/Ai21/components/BrandColor'),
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
  // amazon-bedrock 及其 dash 子项对应 bedrock-color.svg，显式阻断回退到短前缀 amazon (Aws/Color)
  'amazon-bedrock': null,
  inception: () => import('@lobehub/icons/es/Inception/components/Mono'),
  morph: () => import('@lobehub/icons/es/Morph/components/Color'),
  microsoft: () => import('@lobehub/icons/es/Microsoft/components/Color'),
  iflytek: () => import('@lobehub/icons/es/Spark/components/Color'),
  tii: () => import('@lobehub/icons/es/TII/components/Color'),
  jina: () => import('@lobehub/icons/es/Jina/components/Mono'),
  voyage: () => import('@lobehub/icons/es/Voyage/components/Color'),
  baai: () => import('@lobehub/icons/es/BAAI/components/Mono'),
  bfl: () => import('@lobehub/icons/es/Bfl/components/Mono'),
  recraft: () => import('@lobehub/icons/es/Recraft/components/Mono'),
  longcat: () => import('@lobehub/icons/es/LongCat/components/Color'),
  // LobeHub 品牌兜底集
  alephalpha: () => import('@lobehub/icons/es/AlephAlpha/components/Mono'),
  arcee: () => import('@lobehub/icons/es/Arcee/components/Color'),
  assemblyai: () => import('@lobehub/icons/es/AssemblyAI/components/Color'),
  coqui: () => import('@lobehub/icons/es/Coqui/components/Color'),
  databricks: () => import('@lobehub/icons/es/Dbrx/components/Color'),
  elevenlabs: () => import('@lobehub/icons/es/ElevenLabs/components/Mono'),
  fishaudio: () => import('@lobehub/icons/es/FishAudio/components/Mono'),
  haiper: () => import('@lobehub/icons/es/Haiper/components/Mono'),
  hedra: () => import('@lobehub/icons/es/Hedra/components/Mono'),
  ideogram: () => import('@lobehub/icons/es/Ideogram/components/Mono'),
  inflection: () => import('@lobehub/icons/es/Inflection/components/Mono'),
  internlm: () => import('@lobehub/icons/es/InternLM/components/Color'),
  midjourney: () => import('@lobehub/icons/es/Midjourney/components/Mono'),
  nousresearch: () => import('@lobehub/icons/es/NousResearch/components/Mono'),
  novelai: () => import('@lobehub/icons/es/NovelAI/components/Mono'),
  pika: () => import('@lobehub/icons/es/Pika/components/Mono'),
  runway: () => import('@lobehub/icons/es/Runway/components/Mono'),
  sensenova: () => import('@lobehub/icons/es/SenseNova/components/Color'),
  skywork: () => import('@lobehub/icons/es/Skywork/components/Color'),
  suno: () => import('@lobehub/icons/es/Suno/components/Mono'),
  tripo: () => import('@lobehub/icons/es/Tripo/components/Color'),
  xuanyuan: () => import('@lobehub/icons/es/Xuanyuan/components/Color'),
  yandex: () => import('@lobehub/icons/es/Yandex/components/Mono'),
  // 常见 provider 渠道(供应商价格对比等场景)
  openrouter: () => import('@lobehub/icons/es/OpenRouter/components/Mono'),
  groq: () => import('@lobehub/icons/es/Groq/components/Mono'),
  together: loadTogetherColor,
  'together-ai': loadTogetherColor,
  fireworks: loadFireworksColor,
  'fireworks-ai': loadFireworksColor,
  ollama: () => import('@lobehub/icons/es/Ollama/components/Mono'),
}

const iconPromises = new Map<
  VendorIconLoader,
  Promise<{ default: VendorIconComponent }>
>()
const lazyVendorIcons = new WeakMap<VendorIconLoader, LazyVendorIconComponent>()

/** slug 精确命中 -> 最长 dash 前缀家族回退(与 SVG 映射规则一致) */
export function getVendorIconComponent(
  slug: string
): VendorIconComponent | null {
  return resolveByDashPrefix(slug, VENDOR_ICON_COMPONENTS)
}

/** slug 精确命中 -> 最长 dash 前缀家族回退(与 SVG 映射规则一致) */
export function getVendorIconLoader(slug: string): VendorIconLoader | null {
  if (getVendorIconComponent(slug)) return null
  return resolveByDashPrefix(slug, VENDOR_ICON_LOADERS)
}

/** 按需加载图标组件，同一个 loader 全局只 import 一次。 */
export function loadVendorIcon(
  loader: VendorIconLoader
): Promise<{ default: VendorIconComponent }> {
  const existing = iconPromises.get(loader)
  if (existing) return existing
  const promise = loader()
  iconPromises.set(loader, promise)
  return promise
}

/** 获取由 React.lazy 管理的按需图标组件，别名共用同一 loader 时复用同一组件实例。 */
export function getLazyVendorIcon(
  loader: VendorIconLoader
): LazyVendorIconComponent {
  const existing = lazyVendorIcons.get(loader)
  if (existing) return existing
  const LazyIcon = lazy(() => loadVendorIcon(loader))
  lazyVendorIcons.set(loader, LazyIcon)
  return LazyIcon
}

export interface ModelVendorEntry {
  vendor: string
  /** 同步可用的本地核心图标组件 */
  icon: VendorIconComponent | null
  /** 按需加载的本地图标组件 loader(可能为空,走静态 SVG/monogram 兜底) */
  iconLoader: VendorIconLoader | null
  /** React.lazy 包装的按需图标组件(由框架管理加载结果) */
  lazyIcon: LazyVendorIconComponent | null
  /** public/model-icons 下的静态 SVG */
  iconFile: VendorIconFileEntry | null
}

/** 按 vendor slug 组装图标条目 */
export function getVendorEntry(vendor: string): ModelVendorEntry {
  const icon = getVendorIconComponent(vendor)
  const iconLoader = icon ? null : getVendorIconLoader(vendor)
  return {
    vendor,
    icon,
    iconLoader,
    lazyIcon: iconLoader ? getLazyVendorIcon(iconLoader) : null,
    iconFile: iconFileForVendor(vendor),
  }
}
