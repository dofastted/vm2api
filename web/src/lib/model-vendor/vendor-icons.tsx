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

// Deep-import variants: root entry pulls @lobehub/ui + antd-style (~1.2MB, not tree-shakeable).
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

const VENDOR_ICON_LOADERS: Record<string, VendorIconLoader | null> = {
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

export function getVendorIconComponent(
  slug: string
): VendorIconComponent | null {
  return resolveByDashPrefix(slug, VENDOR_ICON_COMPONENTS)
}

export function getVendorIconLoader(slug: string): VendorIconLoader | null {
  if (getVendorIconComponent(slug)) return null
  return resolveByDashPrefix(slug, VENDOR_ICON_LOADERS)
}

export function loadVendorIcon(
  loader: VendorIconLoader
): Promise<{ default: VendorIconComponent }> {
  const existing = iconPromises.get(loader)
  if (existing) return existing
  const promise = loader()
  iconPromises.set(loader, promise)
  return promise
}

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
  icon: VendorIconComponent | null
  iconLoader: VendorIconLoader | null
  lazyIcon: LazyVendorIconComponent | null
  iconFile: VendorIconFileEntry | null
}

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
