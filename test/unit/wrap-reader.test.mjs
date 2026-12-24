import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { StringDecoder } from 'node:string_decoder'
import test from 'node:test'

// Supply the same decoder binding as the embedded Bun module.
const source = readFileSync(new URL('../../deploy/read-ndjson.js', import.meta.url), 'utf8')
const readLines = new Function('StringDecoder3', source + '\nreturn readNdjsonLines')(StringDecoder)

async function collect(chunks) {
  const lines = []
  for await (const line of readLines(chunks)) lines.push(line)
  return lines
}

test('wrap preserves UTF-8, split CRLF, empty lines and an unterminated final frame', async () => {
  const bytes = Buffer.from('你好🌍\r\n\nnext\nlast\r')
  for (let i = 0; i <= bytes.length; i++) {
    assert.deepEqual(await collect([bytes.subarray(0, i), bytes.subarray(i)]), ['你好🌍', '', 'next', 'last'])
  }
  assert.deepEqual(await collect(['one\n', '', 'two\n']), ['one', 'two'])
  assert.deepEqual(await collect([new Uint8Array([0x61, 0xe2])]), ['a�'])
})

test('wrap joins a fragmented 30 MB frame and preserves the next frame in the same chunk', async () => {
  const chunks = Array(3000).fill(Buffer.alloc(10000, 120))
  chunks.push(Buffer.from('\n{}\n'))
  const lines = await collect(chunks)
  assert.equal(lines.length, 2)
  assert.equal(lines[0], 'x'.repeat(30000000))
  assert.equal(lines[1], '{}')
})
