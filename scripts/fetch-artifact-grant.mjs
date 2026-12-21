#!/usr/bin/env node
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { parseArgs } from 'node:util'
import { pathToFileURL } from 'node:url'
import {
  artifactArch,
  cragIssuerPin,
  nativeCragArch,
  resolveArtifactBrokerOrigin,
  validateArtifactGrantResponse,
} from '../legacy/node/src/lib/gemini/artifact-grant.mjs'

const DEFAULT_AUTHORITIES = {
  crag: 'https://www.vm2api.org',
  craggemini: 'https://www.vm2api.org/gemini',
}
const failure = (code, status = 502) => Object.assign(new Error(code), { code, status })

function resolveAuthorityOrigin(product, override = null) {
  const envUrl =
    product === 'craggemini' ? process.env.KIN_CRAG_GEMINI_AUTHORITY_URL : process.env.KIN_CRAG_AUTHORITY_URL
  const value = (override || envUrl || DEFAULT_AUTHORITIES[product] || '').trim().replace(/\/+$/, '')
  if (
    value !== DEFAULT_AUTHORITIES[product] &&
    !/^https:\/\/[A-Za-z0-9.-]+(?::[1-9][0-9]{0,4})?(?:\/[A-Za-z0-9_-]+)*$/.test(value) &&
    !/^http:\/\/127\.0\.0\.1:[1-9][0-9]{0,4}(?:\/[A-Za-z0-9_-]+)*$/.test(value)
  ) {
    throw failure('artifact_authority_unconfigured', 503)
  }
  return value
}

function checkCredentialParents(directory, ownerUid) {
  const callerUid = typeof process.geteuid === 'function' ? process.geteuid() : 0
  for (let current = path.resolve(directory); ; current = path.dirname(current)) {
    const info = fs.lstatSync(current)
    if (
      !info.isDirectory() ||
      (info.uid !== 0 && info.uid !== ownerUid && info.uid !== callerUid) ||
      ((info.mode & 0o022) !== 0 && !(info.uid === 0 && (info.mode & 0o1000) !== 0))
    ) {
      throw failure('artifact_credential_invalid', 403)
    }
    if (current === path.dirname(current)) break
  }
}

function readRegular(file, maxBytes, { privateFile = false, ownerUid = 0 } = {}) {
  const callerUid = typeof process.geteuid === 'function' ? process.geteuid() : 0
  const fd = fs.openSync(file, fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0) | (fs.constants.O_NONBLOCK ?? 0))
  try {
    const info = fs.fstatSync(fd)
    if (
      !info.isFile() ||
      info.size < 1 ||
      info.size > maxBytes ||
      (info.uid !== 0 && info.uid !== ownerUid && info.uid !== callerUid) ||
      (privateFile && info.uid !== ownerUid) ||
      (info.mode & (privateFile ? 0o077 : 0o022)) !== 0
    )
      throw failure('artifact_credential_invalid', 403)
    const bytes = Buffer.alloc(maxBytes + 1)
    let length = 0
    while (length < bytes.length) {
      const n = fs.readSync(fd, bytes, length, bytes.length - length, null)
      if (!n) break
      length += n
    }
    if (length !== info.size || length > maxBytes) throw failure('artifact_credential_invalid', 403)
    return new TextDecoder('utf-8', { fatal: true }).decode(bytes.subarray(0, length))
  } finally {
    fs.closeSync(fd)
  }
}

export async function requestArtifactGrantFromFiles({
  manifest,
  subscriptionDir,
  product = 'craggemini',
  authorityOrigin = null,
  brokerUrl = null,
  fetchImpl = globalThis.fetch,
}) {
  if (!['crag', 'craggemini'].includes(product)) throw failure('artifact_product_invalid', 400)
  let hostId
  let credential
  try {
    const ownerUid = fs.lstatSync(subscriptionDir).uid
    checkCredentialParents(path.join(subscriptionDir, 'public'), ownerUid)
    checkCredentialParents(path.join(subscriptionDir, 'private'), ownerUid)
    hostId = readRegular(path.join(subscriptionDir, 'public/host_id'), 128, { ownerUid }).trim()
    credential = readRegular(path.join(subscriptionDir, 'private/credential'), 128, {
      privateFile: true,
      ownerUid,
    }).trim()
  } catch (error) {
    if (error.code === 'ENOENT') throw failure('artifact_purchase_required', 403)
    throw error
  }
  if (
    !/^[a-f0-9]{64}$/.test(hostId) ||
    !/^[A-Za-z0-9_-]{43}$/.test(credential) ||
    Buffer.from(credential, 'base64url').toString('base64url') !== credential
  ) {
    throw failure('artifact_credential_invalid', 403)
  }
  const descriptor = JSON.parse(readRegular(manifest, 256 * 1024))
  const auth =
    product === 'crag'
      ? descriptor.crag_authorization
      : descriptor.geminiPublicKeyPin?.issuer_public_key_pem
        ? descriptor.geminiPublicKeyPin
        : descriptor.geminiDefaultLinuxAmd64
  const publicKeyPem = auth?.issuer_public_key_pem
  if (typeof publicKeyPem !== 'string') throw failure('artifact_authority_unconfigured', 503)
  const key = crypto.createPublicKey(publicKeyPem)
  const rawKey = key.asymmetricKeyType === 'ed25519' ? Buffer.from(key.export({ format: 'jwk' }).x, 'base64url') : null
  const pinnedHash =
    product === 'crag'
      ? (nativeCragArch === 'arm64' ? descriptor.cragDefaultLinuxArm64 : descriptor.cragDefaultLinuxAmd64)
          ?.issuer_public_key_sha256 || cragIssuerPin(descriptor)
      : descriptor.geminiPublicKeyPin?.['crag-license-public.pem']?.sha256 ||
        descriptor.geminiDefaultLinuxAmd64?.assets?.['crag-license-public.pem']?.sha256
  if (
    !rawKey ||
    rawKey.length !== 32 ||
    crypto.createHash('sha256').update(rawKey).digest('hex') !== auth.issuer_public_key_id ||
    (pinnedHash && crypto.createHash('sha256').update(publicKeyPem).digest('hex') !== pinnedHash)
  ) {
    throw failure('artifact_authority_unconfigured', 503)
  }
  const authority = resolveAuthorityOrigin(product, authorityOrigin)
  const expectedBrokerUrl = resolveArtifactBrokerOrigin(brokerUrl)
  const response = await fetchImpl(`${authority}/v1/host-subscriptions/artifact-grant`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${credential}`, 'Content-Type': 'application/json', Accept: 'application/json' },
    body: JSON.stringify({ host_id: hostId, arch: artifactArch(product) }),
    redirect: 'error',
    signal: AbortSignal.timeout(8000),
  })
  if ([401, 403, 404].includes(response.status)) throw failure('artifact_purchase_required', 403)
  if (!response.ok) throw failure('artifact_authority_unavailable')
  if (!response.body) throw failure('artifact_grant_invalid')
  const chunks = []
  let size = 0
  for await (const chunk of response.body) {
    size += chunk.length
    if (size > 16 * 1024) throw failure('artifact_grant_invalid')
    chunks.push(chunk)
  }
  const result = JSON.parse(Buffer.concat(chunks, size).toString('utf8'))
  if (result?.ok !== true) throw failure('artifact_grant_invalid')
  validateArtifactGrantResponse(result.data, { product, hostId, publicKeyPem, expectedBrokerUrl })
  return result.data
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    const { values } = parseArgs({
      options: {
        manifest: { type: 'string' },
        'subscription-dir': { type: 'string' },
        product: { type: 'string', default: 'craggemini' },
        'broker-url': { type: 'string' },
      },
    })
    if (!values.manifest || !values['subscription-dir']) throw failure('artifact_request_invalid', 400)
    const result = await requestArtifactGrantFromFiles({
      manifest: values.manifest,
      subscriptionDir: values['subscription-dir'],
      product: values.product,
      brokerUrl: values['broker-url'] || null,
    })
    process.stdout.write(JSON.stringify(result))
  } catch (error) {
    process.stderr.write(`${error.code || 'artifact_authority_unavailable'}\n`)
    process.exitCode = error.code === 'artifact_purchase_required' ? 3 : 1
  }
}
