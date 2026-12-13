/**
 * Per-API-key trust boundary for the inbound client device id
 * (`api_keys.device_id_trust`).
 *
 * - `trusted` (default): the inbound device id (metadata.user_id device_id, body
 *   device_id, x-kin-device-id, machine_id fallback) is the caller's device and
 *   feeds refusal device bans, as before.
 * - `untrusted`: the key fronts a relay (many end users forwarded through one
 *   key, all carrying the relay's device id). The risk identity drops the device
 *   and machine id, so device bans are neither written nor matched for this key.
 *   Session bans, refusal fingerprints and similarity blocks are unchanged.
 *
 * Mirrors Rust `ApiKeyAuthRecord::trusts_inbound_device_id`.
 */

export const DEVICE_ID_TRUST_VALUES = Object.freeze(['trusted', 'untrusted'])
export const DEFAULT_DEVICE_ID_TRUST = 'trusted'

/** Returns the normalized value, or null when `value` is not a known setting. */
export function normalizeDeviceIdTrust(value) {
  if (value === undefined || value === null || value === '') return null
  const text = String(value).trim().toLowerCase()
  return DEVICE_ID_TRUST_VALUES.includes(text) ? text : null
}

/** Stored/record value with the default applied (unknown values read as trusted). */
export function deviceIdTrustOf(record) {
  return normalizeDeviceIdTrust(record?.device_id_trust) || DEFAULT_DEVICE_ID_TRUST
}

export function apiKeyTrustsInboundDevice(record) {
  return deviceIdTrustOf(record) !== 'untrusted'
}

/** Whether the inbound device id of this request is the caller's own device. */
export function requestTrustsInboundDevice(req) {
  return apiKeyTrustsInboundDevice(req?.apiKeyRecord)
}
