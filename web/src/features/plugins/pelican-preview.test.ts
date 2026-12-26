import { describe, expect, it } from 'vitest'
import { buildSafePelicanPreviewDoc } from './pelican-preview'

describe('buildSafePelicanPreviewDoc', () => {
  it('puts the CSP before any model output, even a script ahead of <head>', () => {
    const doc = buildSafePelicanPreviewDoc(
      '<script>steal()</script><!DOCTYPE html><html><head></head><body><svg></svg></body></html>',
      true
    )
    const csp = doc.indexOf('Content-Security-Policy')
    expect(csp).toBeGreaterThan(-1)
    expect(csp).toBeLessThan(doc.indexOf('steal()'))
  })
})
