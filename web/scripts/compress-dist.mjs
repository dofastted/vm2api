import { execFile } from 'node:child_process'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'
import zlib from 'node:zlib'

const execFileAsync = promisify(execFile)
const brotliCompressAsync = promisify(zlib.brotliCompress)

const TARGET_EXTS = new Set(['.js', '.css', '.html', '.svg', '.json'])

async function collectTargetFiles(dir, out = []) {
  const entries = await fsp.readdir(dir, { withFileTypes: true })
  for (const entry of entries) {
    if (entry.isSymbolicLink()) continue
    const fullPath = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      await collectTargetFiles(fullPath, out)
    } else if (
      entry.isFile() &&
      TARGET_EXTS.has(path.extname(entry.name).toLowerCase())
    ) {
      out.push(fullPath)
    }
  }
  return out
}

async function writeSidecarIfSmaller(sidecarPath, compressed, rawLen) {
  if (compressed.byteLength > 0 && compressed.byteLength < rawLen) {
    await fsp.writeFile(sidecarPath, compressed)
    return true
  }
  await fsp.rm(sidecarPath, { force: true })
  return false
}

async function gzipFile9n(filePath, rawLen) {
  const maxBuffer = Math.max(
    4 * 1024 * 1024,
    rawLen + Math.ceil(rawLen * 0.05) + 1024 * 1024
  )
  const { stdout } = await execFileAsync(
    'gzip',
    ['-9n', '-c', '--', filePath],
    { encoding: 'buffer', maxBuffer }
  )
  return stdout
}

async function compressFile(filePath) {
  const raw = await fsp.readFile(filePath)
  if (raw.byteLength === 0) {
    await Promise.all([
      fsp.rm(`${filePath}.br`, { force: true }),
      fsp.rm(`${filePath}.gz`, { force: true }),
    ])
    return { br: false, gz: false }
  }

  const [brBuf, gzBuf] = await Promise.all([
    brotliCompressAsync(raw, {
      params: {
        [zlib.constants.BROTLI_PARAM_QUALITY]: 11,
        [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
        [zlib.constants.BROTLI_PARAM_SIZE_HINT]: raw.byteLength,
      },
    }),
    gzipFile9n(filePath, raw.byteLength),
  ])

  const [br, gz] = await Promise.all([
    writeSidecarIfSmaller(`${filePath}.br`, brBuf, raw.byteLength),
    writeSidecarIfSmaller(`${filePath}.gz`, gzBuf, raw.byteLength),
  ])
  return { br, gz }
}

async function main() {
  const targetDir = path.resolve(
    process.argv[2] || path.resolve(import.meta.dirname, '..', 'dist')
  )
  const files = await collectTargetFiles(targetDir)
  files.sort()

  const concurrency = Math.min(
    8,
    Math.max(
      2,
      typeof os.availableParallelism === 'function'
        ? os.availableParallelism()
        : 4
    )
  )
  let nextIdx = 0
  let brCount = 0
  let gzCount = 0

  async function worker() {
    while (nextIdx < files.length) {
      const idx = nextIdx++
      const res = await compressFile(files[idx])
      if (res.br) brCount += 1
      if (res.gz) gzCount += 1
    }
  }

  await Promise.all(
    Array.from(
      { length: Math.min(concurrency, Math.max(1, files.length)) },
      () => worker()
    )
  )
  process.stdout.write(
    `[compress-dist] scanned ${files.length} assets in ${targetDir}: ` +
      `wrote ${brCount} .br and ${gzCount} .gz sidecars\n`
  )
}

main().catch((err) => {
  process.stderr.write(`[compress-dist] failed: ${err?.stack || err}\n`)
  process.exit(1)
})
