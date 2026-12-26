import wasm from './rerank-wasm'

interface Kernel {
  memory: WebAssembly.Memory
  allocate: (words: number) => number
  adjust: () => number
  adjust_v2: () => number
  prepare_reference: () => number
  reference_buffer: () => number
  restore_reference: () => void
}

export const RERANK_VERSION = 2

let instance: Kernel | undefined
function kernel() {
  if (!instance) {
    const bytes = Uint8Array.from(atob(wasm), c => c.charCodeAt(0))
    instance = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports as unknown as Kernel
  }
  return instance
}

/** The same group layout is used in the detector and all four SDKs. */
export function packGroup(answers: number[][]) {
  return answers.flatMap(values => [values.length, ...values])
}

/** Only a complete triple can be compared on cross-answer features. */
export function rerank(scores: number[], answers: number[][], references: number[][], version: 1 | 2) {
  if (answers.length !== 3 || answers.some(x => x.length < 80)) return scores
  const top = scores.map((_, i) => i).sort((a, b) => scores[b] - scores[a]).slice(0, 4)
  const query = packGroup(answers)
  const size = 1 + top.reduce((n, i) => n + references[i].length, 0) + query.length
  const api = kernel()
  const offset = api.allocate(size)
  const input = new Uint32Array(api.memory.buffer, offset, size)
  input[0] = top.length
  let pos = 1
  for (const i of top) {
    input.set(references[i], pos)
    pos += references[i].length
  }
  input.set(query, pos)
  const output = version === 2 ? api.adjust_v2() : api.adjust()
  if (!output) throw new Error('Invalid reference groups for shortlist ranking.')
  const delta = new Float64Array(api.memory.buffer, output, top.length)
  const ranking = scores.slice()
  top.forEach((i, j) => { ranking[i] += delta[j] })
  if (!ranking.every(Number.isFinite)) throw new Error('Invalid shortlist ranking.')
  return ranking
}

/** Preload one reference triple at a time so a browser worker can yield between batches.
 * The scratch views cannot survive a Wasm memory growth. Copy before returning. */
export function referenceCodec(first: Uint32Array) {
  const api = kernel()
  function load(triple: Uint32Array) {
    const offset = api.allocate(triple.length)
    new Uint32Array(api.memory.buffer, offset, triple.length).set(triple)
  }
  load(first)
  const width = api.prepare_reference()
  if (!width) throw new Error('Invalid reference triple.')
  const buffer = () => new Float64Array(api.memory.buffer, api.reference_buffer(), width)
  return {
    width,
    prepare(triple: Uint32Array, target?: Float64Array) {
      load(triple)
      if (api.prepare_reference() !== width) throw new Error('Unexpected reference feature width.')
      target?.set(buffer())
    },
    restore(triple: Uint32Array, values: Float64Array) {
      load(triple)
      buffer().set(values)
      api.restore_reference()
    },
  }
}
