/**
 * Browser OAuth-link import.
 * CAI and Setup Token share PKCE + paste-code, then exchange using the target
 * VM's bound egress. Native Claude Code login does not use this helper. Legacy kernels use the
 * controller helper with the same exit. The VM context selects the live binding;
 * proxyUrl validates the authorize session and null means unbound.
 */
import crypto from 'node:crypto'
import { exchangeTokenViaCookieAuth } from './cookie-auth.mjs'
import { flattenOauthIdentity } from './oauth-identity.mjs'
import { BROWSER_OAUTH_SCOPE } from './oauth-contract.mjs'
import { carryOAuthAttempt } from './guest-oauth-helper.mjs'

export const CLIENT_ID = '9d1c250a-e61b-44d9-88ed-5944d1962f5e'
export const SESSION_TTL_MS = 30 * 60 * 1000
export const MAX_OAUTH_SESSIONS = 1000

export const OAUTH_FLAVORS = Object.freeze({
  cai: {
    flavor: 'cai',
    authorizeUrl: 'https://claude.com/cai/oauth/authorize',
    redirectUri: 'https://platform.claude.com/oauth/code/callback',
    tokenUrls: ['https://platform.claude.com/v1/oauth/token', 'https://api.anthropic.com/v1/oauth/token'],
    scope: BROWSER_OAUTH_SCOPE,
    source: 'oauth-auth-url',
  },
  setup_token: {
    flavor: 'setup_token',
    // Same consent page and full six-scope browser grant (including
    // org:create_api_key) as CAI so Console/Claude.ai flows and post-token hops
    // acquire full platform permissions.
    authorizeUrl: 'https://claude.com/cai/oauth/authorize',
    redirectUri: 'https://platform.claude.com/oauth/code/callback',
    tokenUrls: ['https://platform.claude.com/v1/oauth/token', 'https://api.anthropic.com/v1/oauth/token'],
    scope: BROWSER_OAUTH_SCOPE,
    source: 'oauth-setup-token',
  },
})

export const AUTHORIZE_URL = OAUTH_FLAVORS.cai.authorizeUrl
export const REDIRECT_URI = OAUTH_FLAVORS.cai.redirectUri
export const SCOPE_OAUTH = OAUTH_FLAVORS.cai.scope

const sessions = new Map()

function b64url(buf) {
  return Buffer.from(buf).toString('base64').replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '')
}

function generateState() {
  return b64url(crypto.randomBytes(32))
}

function generateCodeVerifier() {
  return b64url(crypto.randomBytes(32))
}

function generateCodeChallenge(verifier) {
  return b64url(crypto.createHash('sha256').update(verifier).digest())
}

function generateSessionId() {
  return crypto.randomBytes(16).toString('hex')
}

function sweepExpired(now = Date.now()) {
  for (const [id, session] of sessions) {
    if (now - session.createdAt > SESSION_TTL_MS) sessions.delete(id)
  }
}

function fail(code, message) {
  const err = new Error(message)
  err.code = code
  return err
}

/**
 * Whether a slot has a bound exit at all, for refusing an authorize link before
 * the user walks through a browser flow. `''` is local egress (bound, direct).
 * This is not address resolution: the exchange resolves its own exit at the
 * point of use, and the public SOCKS formatter lives in socks-address.mjs.
 */
function hasBoundExitUrl(proxyUrl) {
  return proxyUrl === '' || Boolean(String(proxyUrl || '').trim())
}

export function normalizeOauthFlavor(raw) {
  const key = String(raw || 'cai')
    .trim()
    .toLowerCase()
    .replace(/-/g, '_')
  if (key === 'claude_code' || key === 'cc' || key === 'official') return 'claude_code'
  if (key === 'setup_token' || key === 'inference') return 'setup_token'
  return 'cai'
}

export function oauthFlavorSpec(raw) {
  const flavor = normalizeOauthFlavor(raw)
  if (flavor === 'claude_code') throw fail('native_login_required', 'Claude Code 授权须在槽位原生终端完成')
  return OAUTH_FLAVORS[flavor]
}

export function resetAuthUrlSessions() {
  sessions.clear()
}

export function peekAuthUrlSession(sessionId) {
  sweepExpired()
  return sessions.get(sessionId) || null
}

export function buildAuthorizationURL(state, codeChallenge, scope = SCOPE_OAUTH, flavor = 'cai') {
  const spec = oauthFlavorSpec(flavor)
  const encodedRedirectURI = encodeURIComponent(spec.redirectUri)
  const encodedScope = encodeURIComponent(scope || spec.scope).replace(/%20/g, '+')
  return `${spec.authorizeUrl}?code=true&client_id=${CLIENT_ID}&response_type=code&redirect_uri=${encodedRedirectURI}&scope=${encodedScope}&code_challenge=${codeChallenge}&code_challenge_method=S256&state=${state}`
}

export function generateAuthUrl({ vmId, proxyUrl, flavor } = {}) {
  sweepExpired()
  if (!vmId) throw fail('vm_required', 'vm_id required (先创建虚拟机)')
  if (!hasBoundExitUrl(proxyUrl)) {
    throw fail('proxy_required', '虚拟机未绑定 SOCKS5，请先分配代理再生成授权链接')
  }
  const spec = oauthFlavorSpec(flavor)
  const state = generateState()
  const codeVerifier = generateCodeVerifier()
  const codeChallenge = generateCodeChallenge(codeVerifier)
  const sessionId = generateSessionId()
  const createdAt = Date.now()
  while (sessions.size >= MAX_OAUTH_SESSIONS) {
    const oldest = sessions.keys().next().value
    if (oldest === undefined) break
    sessions.delete(oldest)
  }
  sessions.set(sessionId, {
    state,
    codeVerifier,
    flavor: spec.flavor,
    scope: spec.scope,
    redirectUri: spec.redirectUri,
    tokenUrls: spec.tokenUrls.slice(),
    source: spec.source,
    proxyUrl: proxyUrl === '' ? '' : String(proxyUrl),
    vmId: String(vmId),
    createdAt,
  })
  return {
    auth_url: buildAuthorizationURL(state, codeChallenge, spec.scope, spec.flavor),
    session_id: sessionId,
    expires_at: createdAt + SESSION_TTL_MS,
    vm_id: String(vmId),
    flavor: spec.flavor,
  }
}

function safeDecodeURIComponent(part) {
  try {
    return decodeURIComponent(part)
  } catch {
    return part
  }
}

export function parseAuthCode(fullCode) {
  const raw = String(fullCode || '')
    .replace(/\x1b\[20[01]~/g, '')
    .trim()
  if (!raw) return { code: '', state: '' }
  if (/^https?:\/\//i.test(raw)) {
    try {
      const parsed = new URL(raw)
      if (/\/oauth\/authorize(?:\/|$)/i.test(parsed.pathname)) {
        return { code: '', state: '', reason: 'authorize_url' }
      }
      const queryCode = String(parsed.searchParams.get('code') || '').trim()
      if (queryCode) {
        return { code: queryCode, state: String(parsed.searchParams.get('state') || '').trim() }
      }
      if (parsed.hash) {
        const hashParams = new URLSearchParams(parsed.hash.replace(/^#/, ''))
        const hashCode = String(hashParams.get('code') || '').trim()
        if (hashCode) {
          return { code: hashCode, state: String(hashParams.get('state') || '').trim() }
        }
      }
      return { code: '', state: '', reason: 'missing_code_param' }
    } catch {
      return { code: '', state: '', reason: 'invalid_url' }
    }
  }
  const hash = raw.indexOf('#')
  if (hash !== -1 && !/(?:^|[?&])code=/.test(raw)) {
    return {
      code: safeDecodeURIComponent(raw.slice(0, hash)).trim(),
      state: safeDecodeURIComponent(raw.slice(hash + 1)).trim(),
    }
  }
  if (/(?:^|[?&])code=/.test(raw)) {
    const query = raw.startsWith('?') ? raw.slice(1) : raw
    const [searchPart, fragPart = ''] = query.split('#', 2)
    const params = new URLSearchParams(searchPart)
    const fragParams = fragPart ? new URLSearchParams(fragPart) : null
    const codePart = String(params.get('code') || fragParams?.get('code') || '').trim()
    const statePart = String(params.get('state') || fragParams?.get('state') || '').trim()
    if (codePart) return { code: codePart, state: statePart }
  }
  if (hash !== -1) {
    return {
      code: safeDecodeURIComponent(raw.slice(0, hash)).trim(),
      state: safeDecodeURIComponent(raw.slice(hash + 1)).trim(),
    }
  }
  return { code: raw, state: '' }
}

async function exchangeCodeForToken(authCode, codeVerifier, state, session, options = {}) {
  // The execution context resolves the VM's current bound exit at the point of
  // use, including controller execution for legacy kernels and native nodes.
  // `proxyUrl` here is the fetchImpl test seam only; a session's stored proxy is
  // a snapshot from authorize time and never decides the exchange.
  return exchangeTokenViaCookieAuth({
    code: authCode,
    codeVerifier,
    state,
    redirectUri: session.redirectUri,
    tokenUrls: session.tokenUrls,
    // Runtime mode selects the transport profile: setup-token for the README
    // mint flow, OAuth for pasted CAI authorization codes.
    runtimeMode: session.flavor === 'setup_token' ? 'setup-token' : 'oauth',
    ...options,
  })
}

/**
 * The helper already ran the README's post-token sequence (profile → eval →
 * roles → first token date → eval → bootstrap), so its reply carries
 * `organization_role`, `subscription_created_at` and `oauth_account` as well.
 * Keep every field it returned; only the canonical ones are re-stated here.
 */
export function linkCredentialFromToken(token = {}, session = {}) {
  const identity = flattenOauthIdentity(token)
  const expiresIn = Number(token.expires_in || 0)
  const now = Math.floor(Date.now() / 1000)
  // kin-oauth-auth completes bootstrap through the same bound exit as the
  // exchange, whether in the VM or on the controller. Do not bootstrap twice.
  return carryOAuthAttempt(token, {
    ...token,
    access_token: token.access_token,
    refresh_token: token.refresh_token || '',
    token_type: token.token_type || 'Bearer',
    expires_in: expiresIn,
    expires_at: token.expires_at || now + expiresIn,
    scope: token.scope || session.scope,
    email: identity.email || token.email,
    email_address: identity.email || token.email_address,
    account_uuid: identity.account_uuid || token.account_uuid,
    org_uuid: identity.org_uuid || token.org_uuid,
    subscription_type: identity.subscription_type || token.subscription_type,
    rate_limit_tier: identity.rate_limit_tier || token.rate_limit_tier,
    organization_role: identity.organization_role || token.organization_role,
    subscription_created_at: identity.subscription_created_at || token.subscription_created_at,
    source: session.source || 'oauth-auth-url',
    flavor: session.flavor || 'cai',
  })
}

export async function exchangeAuthCode({
  sessionId,
  code,
  proxyUrl,
  vmId,
  fetchImpl = null,
  exec,
  projectRoot,
  routing,
  proxyPool,
} = {}) {
  sweepExpired()
  const session = sessions.get(sessionId)
  if (!session || Date.now() - session.createdAt > SESSION_TTL_MS) {
    if (session) sessions.delete(sessionId)
    throw fail('session_expired', '授权会话不存在或已过期，请重新生成授权链接')
  }
  if (vmId && session.vmId && session.vmId !== String(vmId)) {
    throw fail('session_vm_mismatch', '授权会话与当前虚拟机不匹配')
  }
  if (exec && exec.vmId !== session.vmId) {
    throw fail('session_vm_mismatch', '授权会话与目标执行虚拟机不匹配')
  }
  const parsed = parseAuthCode(code)
  if (!parsed.code) {
    if (parsed.reason === 'authorize_url') {
      throw fail('code_required', '请粘贴授权完成后的回调链接或授权码，不要粘贴授权链接本身')
    }
    if (parsed.reason === 'missing_code_param' || parsed.reason === 'invalid_url') {
      throw fail('code_required', '回调链接无效或缺少 code 参数，请粘贴完整回调链接或 code#state')
    }
    throw fail('code_required', '请粘贴授权码或回调链接')
  }
  if (session.flavor === 'setup_token' && parsed.state && parsed.state !== session.state)
    throw fail('state_mismatch', '授权 state 不匹配，请重新生成授权链接')
  // session.proxyUrl stays on the record for audit only. A pool reallocation
  // inside SESSION_TTL_MS is a legitimate operation, so the exchange resolves
  // the exit itself rather than refusing or reusing this snapshot.

  if (process.env.KIN_FAKE_SESSION_OAUTH === '1' || process.env.KIN_FAKE_SESSION_OAUTH === 'true') {
    sessions.delete(sessionId)
    const now = Math.floor(Date.now() / 1000)
    const setup = session.flavor === 'setup_token'
    return {
      type: setup ? 'setup-token' : 'oauth',
      mode: setup ? 'setup-token' : 'oauth',
      access_token: 'sk-ant-oat01-FAKE-AUTH-URL',
      refresh_token: 'sk-ant-ort01-FAKE-AUTH-URL',
      token_type: 'Bearer',
      expires_in: 8 * 3600,
      expires_at: now + 8 * 3600,
      scope: session.scope,
      email: 'fake-oauth@kin.test',
      email_address: 'fake-oauth@kin.test',
      account_uuid: 'acct-fake-auth-url',
      org_uuid: 'org-fake-auth-url',
      source: 'KIN_FAKE_SESSION_OAUTH',
      flavor: session.flavor || 'cai',
    }
  }

  // Full OAuth paste codes carry the provider's exchange state, not necessarily
  // the authorize nonce. PKCE still binds the code to this VM's live session.
  const exchangeState = session.flavor === 'setup_token' ? parsed.state || session.state : parsed.state
  const token = await exchangeCodeForToken(parsed.code, session.codeVerifier, exchangeState, session, {
    exec,
    projectRoot,
    routing,
    proxyPool,
    proxyUrl,
    fetchImpl,
  })
  sessions.delete(sessionId)
  return linkCredentialFromToken(token, session)
}
