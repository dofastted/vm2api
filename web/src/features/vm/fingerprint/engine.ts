import bank from '../../../../vendor/dubias/bank.json'
import { decodeDetector } from '../../../../vendor/dubias/detector-codec'
import manifest from '../../../../vendor/dubias/manifest.json'
import {
  analyzeSharedOutputs,
  supportsSharedDetector,
} from '../../../../vendor/dubias/shared-detector'
import type { Output } from '../../../../vendor/dubias/types'

export async function loadScorer(compressed: ArrayBuffer) {
  if (compressed.byteLength !== manifest.gzip_bytes)
    throw Error('指纹库长度不符')
  const digest = new Uint8Array(
    await crypto.subtle.digest('SHA-256', compressed)
  )
  const hash = Array.from(digest, (b) => b.toString(16).padStart(2, '0')).join(
    ''
  )
  if (hash !== manifest.gzip_sha256) throw Error('指纹库校验失败')
  const stream = new Blob([compressed])
    .stream()
    .pipeThrough(new DecompressionStream('gzip'))
  const data = await new Response(stream).arrayBuffer()
  if (data.byteLength !== manifest.raw_bytes) throw Error('指纹库解压不完整')
  const model = decodeDetector(new Uint8Array(data))
  if (
    !supportsSharedDetector(bank, model) ||
    model.source_reference_sha256 !== bank.reference_sha256 ||
    bank.built_at !== manifest.bank ||
    bank.models.length !== manifest.models
  )
    throw Error('评分器与参考库版本不同')
  return (outputs: Output[], strict = false) =>
    analyzeSharedOutputs(outputs, bank, model, { allowPartial: !strict })
}
