import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { HealthDonut } from './health-gauge'

function parseSvgTexts(html: string) {
  const matches = [...html.matchAll(/<text\b([^>]*)>([^<]*)<\/text>/g)]
  return matches.map(([, attrs, content]) => {
    const y = Number(/y="([^"]+)"/.exec(attrs)?.[1])
    const baseline = /dominant-baseline="([^"]+)"/.exec(attrs)?.[1] ?? null
    const fontSize = Number(/font-size:\s*([0-9.]+)/i.exec(attrs)?.[1])
    return { content, y, baseline, fontSize }
  })
}

describe('HealthDonut', () => {
  it('separates score and CJK label vertically inside the inner ring without overlap', () => {
    for (const [score, size] of [
      [0, 92],
      [99, 92],
      [100, 80],
    ] as const) {
      const html = renderToStaticMarkup(
        <HealthDonut score={score} label='健康' size={size} />
      )
      const texts = parseSvgTexts(html)
      expect(texts).toHaveLength(2)

      const [scoreNode, labelNode] = texts
      expect(scoreNode.content).toBe(String(score))
      expect(labelNode.content).toBe('健康')
      expect(scoreNode.baseline).toBe('central')
      expect(labelNode.baseline).toBe('central')

      // Inner ring radius is r(30) - strokeWidth(5)/2 = 27.5 around cy=36 => y in [8.5, 63.5].
      const scoreTop = scoreNode.y - scoreNode.fontSize / 2
      const scoreBottom = scoreNode.y + scoreNode.fontSize / 2
      const labelTop = labelNode.y - labelNode.fontSize / 2
      const labelBottom = labelNode.y + labelNode.fontSize / 2

      expect(scoreTop).toBeGreaterThan(8.5)
      expect(labelBottom).toBeLessThan(63.5)
      // Full em-box clearance prevents score digits and CJK label from colliding.
      expect(labelTop - scoreBottom).toBeGreaterThanOrEqual(4)
    }
  })
})
