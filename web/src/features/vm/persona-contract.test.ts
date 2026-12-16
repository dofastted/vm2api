import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { patchVm } from '@/lib/api'
import {
  SLOT_PERSONA_OPTIONS,
  normalizeSlotPersonaPreset,
  slotPersonaPatchValue,
} from './persona-contract'
import { VmPersonaEditor } from './persona-editor'

vi.mock('@/lib/session', () => ({
  apiBase: () => '',
  clearSession: vi.fn(),
  hasSession: () => true,
  sessionToken: () => '',
}))

vi.mock('@tanstack/react-router', async () => {
  const React = await import('react')
  return {
    Link: ({ children, to }: { children?: ReactNode; to: string }) =>
      React.createElement('a', { href: to }, children),
  }
})

vi.mock('./vm-perms', () => ({
  useVmPerms: () => ({ admin: true }),
}))

describe('VM persona preset contract', () => {
  it('exposes inherit, official, official_full, and zero, and canonicalizes retired official_303 to official_full', () => {
    expect(SLOT_PERSONA_OPTIONS.map((option) => option.value)).toEqual([
      'inherit',
      'official',
      'official_full',
      'zero',
    ])
    expect(normalizeSlotPersonaPreset('303')).toBe('official_full')
    expect(normalizeSlotPersonaPreset('official_303')).toBe('official_full')
    expect(normalizeSlotPersonaPreset('official-303')).toBe('official_full')
  })

  it.each([
    ['inherit', ''],
    ['official', 'official'],
    ['official_full', 'official_full'],
    ['zero', 'zero'],
  ] as const)('maps %s to the Gateway PATCH value %s', (preset, expected) => {
    expect(slotPersonaPatchValue(preset)).toBe(expected)
  })

  it('reads stored official_full instead of collapsing to official', () => {
    expect(normalizeSlotPersonaPreset('official_full')).toBe('official_full')
    expect(normalizeSlotPersonaPreset('official')).toBe('official')
    expect(normalizeSlotPersonaPreset('')).toBe('inherit')
    expect(normalizeSlotPersonaPreset('custom')).toBe('inherit')
  })

  it('encodes the VM id and sends only the per-VM PATCH body', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(JSON.stringify({ ok: true, data: {} }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    )

    await patchVm('vm/with spaces', { persona_preset: 'official_full' })

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/panel/vms/vm%2Fwith%20spaces',
      expect.objectContaining({
        method: 'PATCH',
        body: JSON.stringify({ persona_preset: 'official_full' }),
      })
    )
    expect(fetchMock.mock.calls[0]?.[0]).not.toContain('/routing')
    fetchMock.mockRestore()
  })

  it('normalizes SLOT_PROMPT_MASK_OPTIONS and patches vm prompt_mask_override', async () => {
    const {
      SLOT_PROMPT_MASK_OPTIONS,
      normalizeSlotPromptMaskOverride,
      slotPromptMaskPatchValue,
    } = await import('./persona-contract')

    expect(SLOT_PROMPT_MASK_OPTIONS.map((o) => o.value)).toEqual([
      'inherit',
      'on',
      'off',
    ])
    expect(normalizeSlotPromptMaskOverride('on')).toBe('on')
    expect(normalizeSlotPromptMaskOverride('OFF')).toBe('off')
    expect(normalizeSlotPromptMaskOverride('inherit')).toBe('inherit')
    expect(normalizeSlotPromptMaskOverride('unknown')).toBe('inherit')
    expect(slotPromptMaskPatchValue('on')).toBe('on')
    expect(slotPromptMaskPatchValue('off')).toBe('off')
    expect(slotPromptMaskPatchValue('inherit')).toBe('inherit')

    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(
        JSON.stringify({ ok: true, data: { vm: { id: 'vm-01' } } }),
        {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }
      )
    )
    await patchVm('vm-01', { prompt_mask_override: 'on' })
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0] ?? []
    expect(url).toContain('/api/panel/vms/vm-01')
    expect(init?.method).toBe('PATCH')
    expect(JSON.parse(String(init?.body ?? '{}'))).toEqual({
      prompt_mask_override: 'on',
    })
    fetchMock.mockRestore()
  })

  it('renders both persona_preset and prompt_mask_override selectors and shows ZeroInjectNotice for zero', async () => {
    const React = await import('react')
    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      React.createElement(
        QueryClientProvider,
        { client: qc },
        React.createElement(VmPersonaEditor, {
          id: 'vm-01',
          vm: {
            id: 'vm-01',
            name: 'Claude 01',
            platform: 'anthropic',
            persona_preset: 'zero',
            resolved_persona_preset: 'zero',
            prompt_mask_override: 'on',
          } as unknown as Vm,
        })
      )
    )

    expect(html).toContain('vm-persona-preset-vm-01')
    expect(html).toContain('单账号系统提示词版本')
    expect(html).toContain('vm-prompt-mask-vm-01')
    expect(html).toContain('单账号提示词回包遮蔽与计费扣减')
    expect(html).toContain('zero-inject-notice')
  })
})
