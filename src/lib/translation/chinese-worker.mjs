import { parentPort } from 'node:worker_threads'
import { convertChinese } from './fanyi/chinese.mjs'

parentPort.on('message', ({ id, text, script }) => {
  parentPort.postMessage({ id, text: convertChinese(text, script) })
})
