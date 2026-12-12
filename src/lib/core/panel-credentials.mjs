export const LEGACY_INSECURE_PANEL_ADMIN_PASSWORD = '123456'

const INSECURE_PANEL_ADMIN_PASSWORDS = new Set([LEGACY_INSECURE_PANEL_ADMIN_PASSWORD])

/** Repository-published administrator passwords that must never authenticate. */
export function isInsecurePanelAdminPassword(password) {
  return INSECURE_PANEL_ADMIN_PASSWORDS.has(String(password ?? ''))
}
