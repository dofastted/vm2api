import { describe, expect, it } from 'vitest'
import {
  migrateLegacyOfficialTemplate,
  parsePersonaTemplateLines,
  selectedPreviewBlocks,
} from '@/lib/persona-template'
// An official template saved before caller_system existed, and what it migrates to.
import fixture from './legacy-official-template.fixture.json'
import { seedPersonaDrafts } from './persona-drafts'

const { legacy, migrated } = fixture

describe('saved official default compatibility', () => {
  it('migrates the saved default and exposes the restored caller block in the editor', () => {
    const before = structuredClone(legacy)
    expect(migrateLegacyOfficialTemplate('official', legacy)).toEqual(migrated)
    const drafts = seedPersonaDrafts({
      persona_templates: { official: legacy },
    })
    expect(parsePersonaTemplateLines(drafts.official).blocks).toEqual(migrated)
    expect(legacy).toEqual(before)
    expect(migrateLegacyOfficialTemplate('official', migrated)).toEqual(
      migrated
    )
  })

  it('keeps an explicit caller-system opt-out after migration', () => {
    const blocks = migrateLegacyOfficialTemplate('official', legacy)
    expect(
      selectedPreviewBlocks(
        blocks,
        { persona_block_presets: { official: { caller_system: false } } },
        'official'
      ).some((block) => block.id === 'caller_system')
    ).toBe(false)
  })

  it('leaves edited templates and other presets unchanged', () => {
    const edited = legacy.map((block) =>
      block.id === 'harness' ? { ...block, text: 'Edited harness' } : block
    )
    expect(migrateLegacyOfficialTemplate('official', edited)).toEqual(edited)
    expect(migrateLegacyOfficialTemplate('zero', legacy)).toEqual(legacy)
  })
})
