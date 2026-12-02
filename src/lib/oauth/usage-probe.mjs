/**
 * Account probe — VM UID only (CRS oauth/usage + fable).
 * Gateway process never calls Anthropic.
 */
import { probeVmUsage } from './crs-usage-probe.mjs'
import { flattenOauthIdentity, oauthSubscriptionFromProfile } from './oauth-identity.mjs'
import { runSlotOauth } from '../transport/slot-oauth.mjs'

export async function probeAccount(opts = {}) {
  if (opts && typeof opts === 'object' && (opts.exec || opts.homeDir || opts.vm)) {
    const exec = opts.exec || {
      vmId: opts.vm?.id,
      homeDir: opts.homeDir,
      oauth: opts.vm?.claude || { access_token: opts.accessToken },
      vm: opts.vm,
    }
    const result = await (opts.probeUsage || probeVmUsage)({
      exec,
      includeFable: opts.includeFable !== false,
      timeoutMs: opts.timeoutMs,
      identity: opts.identity || null,
      slotOauth: opts.slotOauth,
    })
    if (result.usage_scope_missing || 'subscription_profile' in result) return result
    const profileStartedAt = Date.now()
    const profile = await (opts.slotOauth || runSlotOauth)(exec, 'profile', { timeoutMs: opts.timeoutMs || 20000 })
    const identity = profile?.ok ? flattenOauthIdentity(profile.body) : null
    const subscription = profile?.ok ? oauthSubscriptionFromProfile(profile.body, profileStartedAt) : null
    return {
      ...result,
      subscription_type: subscription?.subscription_type || null,
      rate_limit_tier: subscription?.rate_limit_tier || null,
      subscription_profile: subscription,
      email: identity?.email || null,
      account_uuid: identity?.account_uuid || null,
      org_uuid: identity?.org_uuid || null,
      subscription_error: profile?.ok ? null : profile?.body?.error?.code || `http_${profile?.status || 0}`,
    }
  }
  return {
    ok: false,
    source: 'vm-oauth-usage',
    error: 'probe_requires_vm_exec',
    probed_at: new Date().toISOString(),
  }
}
