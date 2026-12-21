import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as confirmation from '@/components/confirm-dialog'
import { CragDeviceIdentity } from './crag-device-identity'
import type { CragHostStatus } from './queries'

const UUID = '12345678-90ab-cdef-1234-567890abcdef'

const render = (status?: Partial<CragHostStatus>) =>
  renderToStaticMarkup(
    <CragDeviceIdentity
      status={status as CragHostStatus}
      busy={false}
      onUnbind={() => {}}
      onClaim={() => {}}
    />
  )

describe('CragDeviceIdentity', () => {
  it('only opts slot dialogs into outline modes, pressed state and busy input locks', () => {
    const dialog = vi
      .spyOn(confirmation, 'ConfirmDialog')
      .mockImplementation(({ desc, children }) => (
        <>
          {desc}
          {children}
        </>
      ))
    const migration = (slotDialog?: boolean) =>
      renderToStaticMarkup(
        <CragDeviceIdentity
          slotDialog={slotDialog}
          busy
          status={{ state: 'active', device_uuid: UUID } as CragHostStatus}
          onClaim={vi.fn()}
          onUnbind={vi.fn()}
          onMigrateHost={vi.fn()}
        />
      )
    try {
      const plain = migration()
      expect(plain).toMatch(/bg-primary [^>]*><span[^>]*>按原宿主机/)
      expect(plain).toMatch(
        /hover:bg-accent [^>]*text-destructive[^>]*><span[^>]*>注销本机订阅/
      )
      expect(plain).not.toContain('aria-pressed')
      expect(plain).not.toMatch(/<input[^>]* disabled=""/)
      const slot = migration(true)
      expect(slot).toMatch(/border-destructive[^>]*><span[^>]*>注销本机订阅/)
      expect(slot).toMatch(
        /disabled=""[^>]*aria-pressed="true"[^>]*><span[^>]*>按原宿主机/
      )
      expect(slot).toContain('aria-pressed="false"')
      expect(slot).toMatch(/<input[^>]* disabled=""/)
    } finally {
      dialog.mockRestore()
    }
  })

  it('says nothing when there is no identity to quote', () => {
    // An install whose original source is gone reports no UUID rather than a
    // fabricated one, so there is nothing to show -- and nothing to copy.
    expect(render(undefined)).toBe('')
    expect(render({ ready: true, state: 'active' })).toBe('')
  })

  it('shows the identity in full so it can be quoted in a support request', () => {
    const html = render({ ready: true, state: 'active', device_uuid: UUID })
    // Not truncated: unlike a voucher id, this is the thing the operator has to
    // hand over verbatim.
    expect(html).toContain(UUID)
    expect(html).toContain('设备标识')
  })

  it('offers retirement only while there is a subscription to retire', () => {
    for (const state of ['active', 'expired'] as const) {
      expect(render({ ready: true, state, device_uuid: UUID })).toContain(
        '注销本机订阅'
      )
    }
    for (const state of [
      'unredeemed',
      'unavailable',
      'sync_pending',
    ] as const) {
      expect(render({ ready: true, state, device_uuid: UUID })).not.toContain(
        '注销本机订阅'
      )
    }
  })

  it('offers the migration entry whatever this host currently holds', () => {
    // Asserted across every state on purpose: replacing hardware means arriving at
    // an empty machine, so gating the entry on already having a subscription would
    // hide it from exactly the host that needs it.
    for (const state of [
      'unredeemed',
      'unavailable',
      'active',
      'expired',
    ] as const) {
      expect(render({ ready: true, state, device_uuid: UUID })).toContain(
        '从其他设备迁移'
      )
    }
  })
})
