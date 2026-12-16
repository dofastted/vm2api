/**
 * SSH auth plan, ported from Tabby `tabby-ssh/src/session/authMethodSelection.ts`.
 *
 * ssh2's `authHandler(methodsLeft, partialSuccess, next)` hands us the server's
 * remaining methods after each failure; this keeps Tabby's rule of only trying
 * a configured method the server still allows, so a password is never sent to a
 * server that only accepts keys.
 */

import ssh2 from 'ssh2'
import { agentSocketPath, parseAgentRef } from './ssh-agent-ref.mjs'

const { BaseAgent, OpenSSHAgent } = ssh2

export function selectNextAuthMethod(remainingMethods, allowedMethods, getAuthType) {
  if (!allowedMethods.length) return remainingMethods[0]
  return remainingMethods.find((method) => allowedMethods.includes(getAuthType(method)))
}

export function updateAuthPlanAfterFailure(remainingMethods, failure, getAuthType, createPartialSuccessFallback) {
  const updatedRemainingMethods = [...remainingMethods]
  const updatedAllowedMethods = [...failure.remainingMethods]

  if (failure.partialSuccess) {
    for (const authType of updatedAllowedMethods) {
      if (!updatedRemainingMethods.some((method) => getAuthType(method) === authType)) {
        const fallback = createPartialSuccessFallback(authType)
        if (fallback) updatedRemainingMethods.push(fallback)
      }
    }
  }

  return {
    remainingMethods: updatedRemainingMethods,
    allowedMethods: updatedAllowedMethods,
  }
}

/** Refuses to offer anything unless the agent holds exactly one identity; signing stays in the agent. */
export class SingleIdentityAgent extends BaseAgent {
  constructor(inner, onProblem = () => {}) {
    super()
    this.inner = inner
    this.onProblem = onProblem
  }

  getIdentities(cb) {
    this.inner.getIdentities((err, keys) => {
      if (err) {
        this.onProblem('unreachable')
        return cb(err)
      }
      if (!Array.isArray(keys) || keys.length !== 1) {
        this.onProblem('identity_count')
        return cb(new Error('SSH agent must hold exactly one identity'))
      }
      cb(null, keys)
    })
  }

  sign(...args) {
    return this.inner.sign(...args)
  }
}

export function openSshAgent(socketPath) {
  return new OpenSSHAgent(socketPath)
}

/**
 * Build an ssh2 `authHandler` from stored credentials. Key mode signs only through the
 * agent socket derived from `privateKey` = `agent:<id>`; it never falls back to a password.
 * @param {{ username: string, authType: 'key'|'password', password?: string|null, privateKey?: string|null }} creds
 * @param {{ createAgent?: (socketPath: string) => import('ssh2').BaseAgent, onAgentProblem?: (problem: string) => void }} [options]
 */
export function createAuthHandler(creds, { createAgent = openSshAgent, onAgentProblem } = {}) {
  const methods = []
  if (creds.authType === 'key') {
    const keyId = parseAgentRef(creds.privateKey)
    if (keyId) {
      methods.push({
        type: 'agent',
        username: creds.username,
        agent: new SingleIdentityAgent(createAgent(agentSocketPath(keyId)), onAgentProblem),
      })
    }
  }
  if (creds.authType === 'password' && creds.password) {
    methods.push({ type: 'password', username: creds.username, password: creds.password })
    // Many sshd configs expose password auth only as keyboard-interactive.
    methods.push({
      type: 'keyboard-interactive',
      username: creds.username,
      prompt: (_name, _instructions, _lang, prompts, finish) => finish(prompts.map(() => creds.password)),
    })
  }

  let plan = { remainingMethods: methods, allowedMethods: [] }
  let started = false
  const typeOf = (m) => (m.type === 'agent' ? 'publickey' : m.type)

  return (methodsLeft, partialSuccess, next) => {
    if (started) {
      plan = updateAuthPlanAfterFailure(
        plan.remainingMethods,
        { partialSuccess: !!partialSuccess, remainingMethods: methodsLeft || [] },
        typeOf,
        () => null,
      )
    } else {
      started = true
      if (methodsLeft) plan = { ...plan, allowedMethods: [...methodsLeft] }
    }
    const method = selectNextAuthMethod(plan.remainingMethods, plan.allowedMethods, typeOf)
    if (!method) return next(false)
    plan = { ...plan, remainingMethods: plan.remainingMethods.filter((m) => m !== method) }
    return next(method)
  }
}
