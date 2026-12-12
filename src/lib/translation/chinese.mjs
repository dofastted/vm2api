// Keep dictionary loading and long longest-match scans off the gateway event loop.
// One lazy worker per process, with a bounded queue. Never fall back to a remote service.
import { Worker } from 'node:worker_threads'
import { TranslationError } from './current-prompt.mjs'

let worker
let sequence = 0
const pending = new Map()

function startWorker() {
  const instance = new Worker(new URL('./chinese-worker.mjs', import.meta.url))
  instance.on('message', ({ id, text }) => {
    pending.get(id)?.resolve(text)
    pending.delete(id)
    if (!pending.size) instance.unref()
  })
  function failed() {
    if (worker !== instance) return
    worker = undefined
    for (const job of pending.values()) job.reject(new TranslationError('translation_dictionary_error'))
    pending.clear()
  }
  instance.on('error', failed)
  instance.on('exit', failed)
  return instance
}

export async function convertScript(text, script, signal) {
  if (pending.size >= 32) throw new TranslationError('translation_busy')
  if (signal?.aborted) throw new TranslationError('translation_cancelled')
  worker ??= startWorker()
  worker.ref()
  const id = ++sequence
  const { promise, resolve, reject } = Promise.withResolvers()
  pending.set(id, { resolve, reject })
  const abort = () => reject(new TranslationError('translation_cancelled'))
  signal?.addEventListener('abort', abort, { once: true })
  try {
    worker.postMessage({ id, text, script })
    return await promise
  } finally {
    signal?.removeEventListener('abort', abort)
  }
}
