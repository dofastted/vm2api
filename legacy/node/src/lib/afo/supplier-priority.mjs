/**
 * Supplier-provided Gemini accounts start at the top scheduling priority.
 *
 * A supplier account is one whose AFO supplier tag names the same user that
 * owns the environment (AFO creates supplier slots with owner = supplier).
 * Platform accounts carrying an AFO tag for routing (no owner, or an owner
 * different from the supplier) are not supplier accounts.
 *
 * The level is written once, when the account first becomes a supplier
 * account, and only while its level is still automatic. An operator's manual
 * level, or a level sent in the same request, always wins and is kept on
 * later tag edits.
 */

export const SUPPLIER_DEFAULT_SCHEDULE_LEVEL = 10

function clean(value) {
  return typeof value === 'string' ? value.trim() : ''
}

export function isSupplierOwnedTag(tag, ownerUserId) {
  const supplierId = clean(tag?.supplier_id)
  const owner = clean(ownerUserId)
  return Boolean(tag && tag.external_source === 'afo' && supplierId && owner && supplierId === owner)
}

/**
 * @returns {boolean} true when the default level was written
 */
export function applySupplierDefaultScheduleLevel({
  slotPrefs,
  envId,
  previousTag = null,
  previousOwner = null,
  nextTag = null,
  nextOwner = null,
  body = null,
} = {}) {
  if (!envId || !slotPrefs?.get || !slotPrefs?.patch) return false
  if (body && typeof body === 'object' && Object.hasOwn(body, 'schedule_level')) return false
  if (!isSupplierOwnedTag(nextTag, nextOwner)) return false
  if (isSupplierOwnedTag(previousTag, previousOwner)) return false
  if (slotPrefs.get(envId)?.schedule_level != null) return false
  slotPrefs.patch(envId, { schedule_level: SUPPLIER_DEFAULT_SCHEDULE_LEVEL })
  return true
}
