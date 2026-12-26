import file from '../../../../vendor/dubias/detector.bin?url'
import type { Output } from '../../../../vendor/dubias/types'
import { loadScorer } from './engine'

async function openBank() {
  const url = new URL(file, self.location.href)
  if (url.origin !== self.location.origin) throw Error('参考库地址错误')
  const response = await fetch(url, {
    mode: 'same-origin',
    credentials: 'omit',
    redirect: 'error',
  })
  if (!response.ok) throw Error('无法读取指纹库')
  return loadScorer(await response.arrayBuffer())
}
let loading: ReturnType<typeof openBank> | undefined
self.onmessage = async ({
  data,
}: {
  data: { id: number; outputs: Output[] }
}) => {
  const { id, outputs } = data
  try {
    const score = await (loading ??= openBank())
    self.postMessage({ id, result: score(outputs) })
  } catch {
    loading = undefined
    self.postMessage({
      id,
      error: '本地评分失败。请重新加载参考库，检查浏览器是否支持 WebAssembly。',
    })
  }
}
