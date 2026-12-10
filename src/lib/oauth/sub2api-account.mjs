/**
 * Convert an account export into KIN OAuth import fields.
 * Secrets stay on the returned object; callers must not log them.
 * Device / Windows profile / headers are ignored — official Claude Code
 * on the slot writes those after import.
 */
import { normalizeOauth } from './oauth-credentials.mjs'
import { credentialModeFromOauth, looksLikeConsoleApiKey } from './credential-mode.mjs'
import { resolveAuthScheme } from './auth-scheme.mjs'

function isPlainObject(v) {
  return !!v && typeof v === 'object' && !Array.isArray(v)
}

const MAX_CLONE_DEPTH = 8
const MAX_DETECT_DEPTH = 8

function clonePlainObject(v, depth = 0) {
  if (depth > MAX_CLONE_DEPTH || !isPlainObject(v)) return null
  const out = {}
  for (const [key, val] of Object.entries(v)) {
    if (key === '__proto__' || key === 'constructor' || key === 'prototype') continue
    if (Array.isArray(val)) {
      if (depth >= MAX_CLONE_DEPTH) continue
      out[key] = val.map((item) => (isPlainObject(item) ? clonePlainObject(item, depth + 1) : item))
    } else if (isPlainObject(val)) {
      const cloned = clonePlainObject(val, depth + 1)
      if (cloned !== null) out[key] = cloned
    } else {
      out[key] = val
    }
  }
  return out
}

function unwrapClaudeDoc(doc = {}) {
  if (!isPlainObject(doc)) return { root: {}, pkgAccount: null }
  if (doc.type === 'vm2api-vm-package' && isPlainObject(doc.credential)) {
    const inner = isPlainObject(doc.credential.export) ? doc.credential.export : doc.credential
    const pkgAccount = isPlainObject(doc.account) ? doc.account : null
    return { root: inner, pkgAccount }
  }
  if (
    isPlainObject(doc.account) &&
    (isPlainObject(doc.claudeAiOauth) || isPlainObject(doc.anthropicApiKey) || isPlainObject(doc.credentials))
  ) {
    return { root: doc, pkgAccount: doc.account }
  }
  return { root: doc, pkgAccount: null }
}

export function resolveCredObject(raw) {
  if (!isPlainObject(raw)) return {}
  const oauthAcct = isPlainObject(raw.oauthAccount)
    ? raw.oauthAccount
    : isPlainObject(raw.oauth_account)
      ? raw.oauth_account
      : {}
  if (isPlainObject(raw.claudeAiOauth)) {
    const inner = raw.claudeAiOauth
    const email =
      inner.email ||
      inner.email_address ||
      inner.emailAddress ||
      raw.email ||
      raw.email_address ||
      raw.emailAddress ||
      oauthAcct.emailAddress ||
      oauthAcct.email ||
      oauthAcct.account_email
    const accountUuid =
      inner.account_uuid ||
      inner.accountUuid ||
      raw.account_uuid ||
      raw.accountUuid ||
      oauthAcct.accountUuid ||
      oauthAcct.account_uuid
    const orgUuid =
      inner.org_uuid ||
      inner.orgUuid ||
      inner.organizationUuid ||
      inner.organization_uuid ||
      raw.org_uuid ||
      raw.orgUuid ||
      raw.organizationUuid ||
      raw.organization_uuid ||
      oauthAcct.organizationUuid ||
      oauthAcct.organization_uuid ||
      oauthAcct.orgUuid ||
      oauthAcct.org_uuid
    return {
      ...inner,
      ...(email ? { email } : {}),
      ...(accountUuid ? { account_uuid: accountUuid } : {}),
      ...(orgUuid ? { org_uuid: orgUuid } : {}),
      type: inner.type || raw.type,
      mode: inner.mode || raw.mode,
      auth_scheme: inner.auth_scheme || inner.authScheme || raw.auth_scheme || raw.authScheme,
      kinGeneration: inner.kinGeneration || inner.kin_generation || raw.kinGeneration || raw.kin_generation,
    }
  }
  if (isPlainObject(raw.anthropicApiKey)) {
    const inner = raw.anthropicApiKey
    return {
      type: raw.type || 'apikey',
      mode: raw.mode || 'apikey',
      api_key: inner.apiKey || inner.api_key || '',
      base_url: inner.baseUrl || inner.base_url || '',
      auth_scheme: raw.auth_scheme || raw.authScheme || inner.auth_scheme || inner.authScheme,
      email:
        inner.email ||
        inner.email_address ||
        inner.emailAddress ||
        raw.email ||
        raw.email_address ||
        raw.emailAddress ||
        oauthAcct.emailAddress ||
        oauthAcct.email,
    }
  }
  return raw
}

export function pickSub2apiAccount(doc = {}) {
  if (!isPlainObject(doc)) return null
  const { root } = unwrapClaudeDoc(doc)
  if (isPlainObject(root.credentials)) return root
  const accounts = Array.isArray(root.accounts) ? root.accounts : []
  return accounts.find((item) => isPlainObject(item)) || null
}

function normalizeOauthRegistration(value) {
  const s = String(value ?? '')
    .trim()
    .toLowerCase()
  if (s === 'console' || s === 'oauth') return s
  return null
}

export function sub2apiAccountToOauth(doc = {}, existing = {}) {
  const { root, pkgAccount } = unwrapClaudeDoc(doc)
  const account = pickSub2apiAccount(root) || {}
  const rawCred = isPlainObject(account.credentials)
    ? account.credentials
    : isPlainObject(root.credentials)
      ? root.credentials
      : root
  const cred = resolveCredObject(rawCred)
  const extra = isPlainObject(account.extra) ? account.extra : isPlainObject(root.extra) ? root.extra : {}
  const meta = pkgAccount || {}
  const email =
    cred.email ||
    cred.email_address ||
    cred.emailAddress ||
    extra.email_address ||
    extra.email ||
    meta.email ||
    existing.claude?.email
  const accountUuid =
    cred.account_uuid || cred.accountUuid || extra.account_uuid || meta.account_uuid || existing.claude?.account_uuid
  const orgUuid =
    cred.org_uuid ||
    cred.orgUuid ||
    cred.organizationUuid ||
    cred.organization_uuid ||
    extra.org_uuid ||
    extra.organization_uuid ||
    meta.org_uuid ||
    existing.claude?.org_uuid
  const subscriptionType =
    cred.subscription_type || cred.subscriptionType || extra.subscription_type || meta.subscription_type || undefined
  const rateLimitTier =
    cred.rate_limit_tier || cred.rateLimitTier || extra.rate_limit_tier || meta.rate_limit_tier || undefined
  const n = normalizeOauth({
    ...cred,
    email,
    account_uuid: accountUuid,
    org_uuid: orgUuid,
    ...(subscriptionType ? { subscription_type: subscriptionType } : {}),
    ...(rateLimitTier ? { rate_limit_tier: rateLimitTier } : {}),
    source: 'sub2api-account-export',
  })
  const scopes = Array.isArray(cred.scopes)
    ? cred.scopes.filter(Boolean)
    : String(n.scope || cred.scope || '')
        .split(/\s+/)
        .filter(Boolean)
  const apiKeyRaw = cred.api_key || cred.apiKey
  const mode = credentialModeFromOauth({
    ...cred,
    type: account.type || cred.type || root.type || existing.claude?.mode,
    api_key: apiKeyRaw,
    scopes,
    scope: scopes.join(' '),
  })
  const out = {
    ...n,
    api_key: apiKeyRaw || (looksLikeConsoleApiKey(n.access_token) ? n.access_token : null),
    type: mode,
    mode,
    scopes,
    source: 'sub2api-account-export',
    auth_scheme: resolveAuthScheme({
      mode,
      auth_scheme:
        extra.anthropic_apikey_auth_scheme ||
        extra.auth_scheme ||
        cred.auth_scheme ||
        cred.authScheme ||
        root.auth_scheme ||
        root.authScheme ||
        meta.auth_scheme,
    }),
  }
  const baseUrl = String(cred.base_url || cred.baseUrl || extra.base_url || meta.base_url || '').trim()
  if (mode === 'apikey' && baseUrl) out.base_url = baseUrl
  const accountTier = String(extra.account_tier || cred.account_tier || meta.account_tier || '').trim()
  if (accountTier) out.account_tier = accountTier
  const accountTierSource = String(
    extra.account_tier_source || cred.account_tier_source || meta.account_tier_source || '',
  ).trim()
  if (accountTierSource) out.account_tier_source = accountTierSource
  const oauthReg = normalizeOauthRegistration(
    extra.oauth_registration || cred.oauth_registration || meta.oauth_registration,
  )
  if (oauthReg) out.oauth_registration = oauthReg
  const subProfile = extra.subscription_profile || cred.subscription_profile || meta.subscription_profile
  if (isPlainObject(subProfile)) out.subscription_profile = clonePlainObject(subProfile)
  const subExpiresAt = extra.subscription_expires_at ?? cred.subscription_expires_at ?? meta.subscription_expires_at
  if (subExpiresAt != null && subExpiresAt !== '') out.subscription_expires_at = subExpiresAt
  return out
}

function credHasToken(cred, depth = 0) {
  if (depth > MAX_DETECT_DEPTH || !isPlainObject(cred)) return false
  if (isPlainObject(cred.claudeAiOauth)) return credHasToken(cred.claudeAiOauth, depth + 1)
  if (isPlainObject(cred.anthropicApiKey)) return credHasToken(cred.anthropicApiKey, depth + 1)
  return !!(
    cred.access_token ||
    cred.accessToken ||
    cred.refresh_token ||
    cred.refreshToken ||
    cred.api_key ||
    cred.apiKey
  )
}

export function isSub2apiAccountExport(doc, depth = 0) {
  if (depth > MAX_DETECT_DEPTH || !isPlainObject(doc)) return false
  if (doc.type === 'vm2api-vm-package') {
    const cred = doc.credential
    if (!isPlainObject(cred)) return false
    for (const rawTag of [cred.platform, doc.vm?.platform, doc.vm?.family]) {
      const tag = String(rawTag || '')
        .trim()
        .toLowerCase()
      if (tag && tag !== 'anthropic' && tag !== 'claude') return false
    }
    const target = cred.export || cred
    return isSub2apiAccountExport(target, depth + 1) || credHasToken(target, depth + 1)
  }
  if (Array.isArray(doc.accounts)) {
    return doc.accounts.some((item) => credHasToken(item?.credentials || item, depth + 1))
  }
  if (isPlainObject(doc.credentials)) return credHasToken(doc.credentials, depth + 1)
  if (isPlainObject(doc.claudeAiOauth)) return credHasToken(doc.claudeAiOauth, depth + 1)
  if (isPlainObject(doc.anthropicApiKey)) return credHasToken(doc.anthropicApiKey, depth + 1)
  return false
}

function oauthScopes(cred = {}, n = {}) {
  return Array.isArray(cred.scopes)
    ? cred.scopes.filter(Boolean)
    : String(n.scope || cred.scope || '')
        .split(/\s+/)
        .filter(Boolean)
}

/** Build an account export that the import parser can round-trip. */
export function oauthToSub2apiExport(vm = {}, cred = {}, { now = new Date(), accountName = null } = {}) {
  const resolvedCred = resolveCredObject(cred)
  const claudeMeta = isPlainObject(vm?.claude) ? vm.claude : {}
  const n = normalizeOauth({
    ...resolvedCred,
    email:
      resolvedCred.email || resolvedCred.email_address || resolvedCred.emailAddress || claudeMeta.email || vm.email,
    account_uuid: resolvedCred.account_uuid || resolvedCred.accountUuid || claudeMeta.account_uuid || vm.account_uuid,
    org_uuid: resolvedCred.org_uuid || resolvedCred.orgUuid || claudeMeta.org_uuid || vm.org_uuid,
    subscription_type:
      resolvedCred.subscription_type || resolvedCred.subscriptionType || claudeMeta.subscription_type || undefined,
    rate_limit_tier:
      resolvedCred.rate_limit_tier || resolvedCred.rateLimitTier || claudeMeta.rate_limit_tier || undefined,
  })
  const scopes = oauthScopes(resolvedCred, n)
  const credentials = {
    access_token: n.access_token || '',
    refresh_token: n.refresh_token || '',
    expires_at: n.expires_at || null,
  }
  if (n.email) {
    credentials.email = n.email
    credentials.email_address = n.email
  }
  if (n.account_uuid) credentials.account_uuid = n.account_uuid
  if (n.org_uuid) credentials.org_uuid = n.org_uuid
  if (n.subscription_type) credentials.subscription_type = n.subscription_type
  if (n.rate_limit_tier) credentials.rate_limit_tier = n.rate_limit_tier
  if (scopes.length) {
    credentials.scopes = scopes
    credentials.scope = scopes.join(' ')
  }
  const extra = {}
  if (n.email) extra.email_address = n.email
  if (n.account_uuid) extra.account_uuid = n.account_uuid
  if (n.org_uuid) extra.org_uuid = n.org_uuid
  if (n.subscription_type) extra.subscription_type = n.subscription_type
  if (n.rate_limit_tier) extra.rate_limit_tier = n.rate_limit_tier
  const accountTier = resolvedCred.account_tier || claudeMeta.account_tier
  if (accountTier) extra.account_tier = accountTier
  const accountTierSource = resolvedCred.account_tier_source || claudeMeta.account_tier_source
  if (accountTierSource) extra.account_tier_source = accountTierSource
  const oauthReg = normalizeOauthRegistration(resolvedCred.oauth_registration || claudeMeta.oauth_registration)
  if (oauthReg) extra.oauth_registration = oauthReg
  const subProfile = resolvedCred.subscription_profile || claudeMeta.subscription_profile
  if (isPlainObject(subProfile)) extra.subscription_profile = clonePlainObject(subProfile)
  const subExpiresAt =
    resolvedCred.subscription_expires_at ?? claudeMeta.subscription_expires_at ?? vm.subscription_expires_at
  if (subExpiresAt != null && subExpiresAt !== '') extra.subscription_expires_at = subExpiresAt
  const mode = credentialModeFromOauth({
    ...resolvedCred,
    type: resolvedCred.type || resolvedCred.mode || claudeMeta.mode,
    api_key: resolvedCred.api_key || resolvedCred.apiKey,
    scopes,
    scope: scopes.join(' '),
  })
  const authScheme = resolveAuthScheme({
    mode,
    auth_scheme: resolvedCred.auth_scheme || resolvedCred.authScheme || claudeMeta.auth_scheme,
  })
  if (authScheme) extra.anthropic_apikey_auth_scheme = authScheme
  if (mode === 'apikey') {
    credentials.api_key = resolvedCred.api_key || resolvedCred.apiKey || n.access_token || ''
    credentials.base_url =
      resolvedCred.base_url || resolvedCred.baseUrl || claudeMeta.base_url || 'https://api.anthropic.com'
    delete credentials.access_token
    delete credentials.refresh_token
    delete credentials.expires_at
    delete credentials.subscription_type
    delete credentials.rate_limit_tier
  }
  const explicitAccountName = typeof accountName === 'string' ? accountName.trim() : null
  const account = {
    name:
      explicitAccountName !== null
        ? explicitAccountName || n.email || 'claude-oauth'
        : vm.name || vm.id || n.email || 'claude-oauth',
    platform: 'anthropic',
    type: mode,
    credentials,
  }
  if (Object.keys(extra).length) account.extra = extra
  const conc = Number(vm.max_concurrency)
  if (Number.isFinite(conc) && conc > 0) account.concurrency = conc
  return {
    type: 'sub2api-data',
    version: 1,
    exported_at: now.toISOString(),
    accounts: [account],
  }
}

/** Accept GET payload, full export, single account, latest credentials.json, vm-package, or raw oauth fields. */
export function parseCredentialEdit(doc) {
  if (!isPlainObject(doc)) return null
  const nested = isPlainObject(doc.export) ? doc.export : doc
  if (isSub2apiAccountExport(nested) || credHasToken(nested) || credHasToken(nested.credentials)) {
    return sub2apiAccountToOauth(nested)
  }
  return null
}
