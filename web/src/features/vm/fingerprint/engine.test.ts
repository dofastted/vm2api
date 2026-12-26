import { readFileSync } from 'node:fs'
import { beforeAll, describe, expect, it } from 'vitest'
import { generateChallenges } from '../../../../vendor/dubias/challenge-browser.js'
import { parseNumbers } from '../../../../vendor/dubias/fingerprint-core.js'
import type { Output, Analysis } from '../../../../vendor/dubias/types'
import { loadScorer } from './engine'
import {
  acceptReply,
  confidence,
  requestBody,
  sampleProblem,
  sampleStatus,
} from './samples'

const fixtures = (n: string) => readFileSync('vendor/dubias/' + n)
const cases = JSON.parse(fixtures('analyze.fixture.json').toString()).cases as {
  name: string
  strict: boolean
  outputs: Output[]
  expected: Analysis
}[]
const compressed = Uint8Array.from(fixtures('detector.bin'))

describe('Dubias reference scoring', () => {
  let score: Awaited<ReturnType<typeof loadScorer>>
  beforeAll(async () => {
    score = await loadScorer(compressed.buffer)
  })
  it('matches the complete SDK parser fixtures and verifies the detector integrity', async () => {
    for (const sample of JSON.parse(fixtures('parse.fixture.json').toString()))
      expect(parseNumbers(sample.text)).toEqual(sample.numbers)
    const broken = compressed.slice()
    broken[2026] ^= 1
    await expect(loadScorer(broken.buffer)).rejects.toThrow('校验失败')
    await expect(loadScorer(broken.slice(0, -1).buffer)).rejects.toThrow(
      '长度不符'
    )
  })
  for (const c of cases)
    it('matches Dubias ' + c.name, () => {
      const got = score(c.outputs, c.strict),
        target = c.expected
      expect([
        got.decision ?? 'scored',
        got.prediction,
        got.used_outputs,
        got.probability_status,
      ]).toEqual([
        target.decision,
        target.prediction,
        target.used_outputs,
        target.probability_status,
      ])
      expect(got.results.map((x) => x.model)).toEqual(
        target.results.map((x) => x.model)
      )
      for (const [i, entry] of got.results.entries()) {
        const ref = target.results[i]
        expect(entry.score).toBeCloseTo(ref.score, 9)
        if (ref.probability === null) expect(entry.probability).toBeNull()
        else expect(entry.probability).toBeCloseTo(ref.probability, 9)
      }
    })
  it('rejects duplicates and requires the prescribed sample coverage', () => {
    const x = { expected_count: 300, text: '21 93 45 '.repeat(55) }
    expect(sampleStatus(x)).toMatchObject({
      accepted: true,
      count: 165,
      minimum: 165,
    })
    expect(sampleStatus({ ...x, text: x.text.slice(0, -3) }).accepted).toBe(
      false
    )
    expect(sampleProblem([x])).toBe('')
    expect(sampleProblem([x, x])).toContain('相同')
    expect(sampleProblem([x, { ...x, expected_count: 100 }])).toContain('截取')
    expect(sampleProblem([{ ...x, expected_count: 0 }])).toContain('原题')
    const oversized = { ...x, text: '22 '.repeat(6000) }
    expect(sampleStatus(oversized)).toMatchObject({ accepted: false, count: 0 })
    expect(sampleProblem([oversized])).toContain('太长')
    expect(confidence(null)).toBe('—')
    expect(confidence(0.996)).toBe('99.6%')
    expect(confidence(1)).toBe('>99.9%')
  })
  it('uses a single isolated operator request and never combines mismatched samples', () => {
    const ctx = {
      slot: 'gpt-slot-22',
      model: 'gpt-6.3-astra',
      effort: 'low',
      round: crypto.randomUUID(),
      binding: 'a'.repeat(64),
      reported: 'gpt-6.3-astra',
    }
    const c = generateChallenges()
    expect(new Set(c.map((x) => x.expected_count)).size).toBe(3)
    for (const t of c)
      expect(
        t.expected_count >= 292 &&
          t.expected_count <= 332 &&
          t.prompt.length > 20
      ).toBe(true)
    expect(requestBody(ctx, c[0])).toEqual({
      model: ctx.model,
      prompt: c[0].prompt,
      reasoning_effort: ctx.effort,
      fingerprint: {
        method: 'dubias-v1',
        round: ctx.round,
        binding: ctx.binding,
      },
    })
    const out = {
      ok: true,
      vm_id: ctx.slot,
      model: ctx.model,
      round: ctx.round,
      status: 200,
      stop_reason: 'completed',
      text: '1 2 3',
      binding: ctx.binding,
      reported_model: ctx.model,
    }
    expect(acceptReply(ctx, out).text).toBe(out.text)
    for (const bad of [
      { ok: false },
      { vm_id: 'other' },
      { model: 'gpt-6.2-sol' },
      { round: 'other' },
      { status: 429 },
      { stop_reason: 'incomplete' },
      { text: '' },
      { binding: 'b'.repeat(64) },
      { reported_model: 'other' },
    ])
      expect(() => acceptReply(ctx, { ...out, ...bad })).toThrow()
  })
})
