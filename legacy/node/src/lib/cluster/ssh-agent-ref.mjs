/**
 * Agent-backed SSH keys. Key-mode nodes store only the literal `agent:<id>` in
 * `cluster_nodes.private_key`; signing happens in the single-identity OpenSSH
 * agent listening on the fixed socket `/run/vm2api-ssh/<id>.sock`.
 * Dependency-free so the repository can validate at its boundary.
 */

export const SSH_KEY_ID_RE = /^[a-zA-Z0-9][a-zA-Z0-9_-]{0,47}$/
export const AGENT_REF_PREFIX = 'agent:'
export const AGENT_SOCKET_DIR = '/run/vm2api-ssh'

export function isSshKeyId(value) {
  return typeof value === 'string' && SSH_KEY_ID_RE.test(value)
}

export function agentRef(keyId) {
  if (!isSshKeyId(keyId)) throw new TypeError('invalid ssh key id')
  return `${AGENT_REF_PREFIX}${keyId}`
}

/** The key id of a well-formed `agent:<id>` reference, otherwise null. */
export function parseAgentRef(value) {
  if (typeof value !== 'string' || !value.startsWith(AGENT_REF_PREFIX)) return null
  const keyId = value.slice(AGENT_REF_PREFIX.length)
  return isSshKeyId(keyId) ? keyId : null
}

export function isAgentRef(value) {
  return parseAgentRef(value) !== null
}

export function agentSocketPath(keyId) {
  if (!isSshKeyId(keyId)) throw new TypeError('invalid ssh key id')
  return `${AGENT_SOCKET_DIR}/${keyId}.sock`
}
