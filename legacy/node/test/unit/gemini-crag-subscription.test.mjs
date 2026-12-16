import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  AGY_PATCHED_SHA256,
  AGY_SHA256,
  CRAG_GEMINI_PRODUCT,
  installGeminiPayload,
  readCragGeminiPackageAuthority,
  readPinnedCragGeminiPublicKeySha256,
  verifyCragGeminiPayload,
  verifyGeminiPayload,
} from '../../src/lib/gemini/payload.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import {
  GEMINI_LICENSE_MESSAGES,
  RECOVERABLE_GEMINI_SEAT_CODES,
  createGeminiCragSubscription,
  parseCragGeminiMachineCode,
  probeCragGeminiCapabilities,
  supportsCragGeminiWrapV2,
  verifyCragGeminiHostEntitlement,
  verifyCragGeminiSlotPermit,
} from '../../src/lib/gemini/subscription.mjs'

const sha256 = (data) => crypto.createHash('sha256').update(data).digest('hex')

test('shipped payload keeps the local CRAGGemini public key trust anchor', () => {
  const projectRoot = fileURLToPath(new URL('../../../../', import.meta.url))
  assert.equal(
    readPinnedCragGeminiPublicKeySha256(projectRoot),
    'f6e3ef3a50fd49abd4ce3519db512af74fc438b47b1bbec83f6602ebe4b3930a',
  )
})

function makeAuthority() {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519')
  const payloadKey = crypto.randomBytes(32)
  const publicBytes = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url')
  return {
    publicKey,
    privateKey,
    publicPem: publicKey.export({ format: 'pem', type: 'spki' }),
    publicBytes,
    issuerId: sha256(publicBytes),
    payloadKey,
    payloadKeyId: sha256(payloadKey),
  }
}

function signToken(authority, prefix, claims) {
  const raw = Buffer.from(JSON.stringify(claims))
  const sig = crypto.sign(null, Buffer.concat([Buffer.from(`${prefix}\0`), raw]), authority.privateKey)
  return `${prefix}.${raw.toString('base64url')}.${sig.toString('base64url')}`
}

function makeMachineCode(vmId, { product = CRAG_GEMINI_PRODUCT } = {}) {
  const pair = crypto.generateKeyPairSync('x25519')
  const identity = {
    version: 1,
    product,
    vm_id: vmId,
    machine_id_hash: sha256(`machine-${vmId}`),
    device_public_key: pair.publicKey.export({ format: 'jwk' }).x,
  }
  return {
    pair,
    identity,
    machine_code: `CRAGM1.${Buffer.from(JSON.stringify(identity)).toString('base64url')}`,
  }
}

function issuePermit(authority, machineCode, hostId, seat, { product = CRAG_GEMINI_PRODUCT, version = 1 } = {}) {
  const c = JSON.parse(Buffer.from(machineCode.split('.')[1], 'base64url'))
  const ephemeral = crypto.generateKeyPairSync('x25519')
  const devPub = crypto.createPublicKey({ key: { kty: 'OKP', crv: 'X25519', x: c.device_public_key }, format: 'jwk' })
  const shared = crypto.diffieHellman({ privateKey: ephemeral.privateKey, publicKey: devPub })
  const wrapping = crypto.hkdfSync(
    'sha256',
    shared,
    Buffer.from(authority.payloadKeyId, 'hex'),
    Buffer.from('CRAG-LICENSE-KEYWRAP-V1\0'),
    32,
  )
  const nonce = crypto.randomBytes(12)
  const cipher = crypto.createCipheriv('aes-256-gcm', wrapping, nonce)
  cipher.setAAD(Buffer.from(`${c.vm_id}\0${c.machine_id_hash}\0${c.device_public_key}\0${authority.payloadKeyId}`))
  const ciphertext = Buffer.concat([cipher.update(authority.payloadKey), cipher.final()])
  const claims = {
    version,
    product,
    host_id: hostId,
    seat,
    vm_id: c.vm_id,
    machine_id_hash: c.machine_id_hash,
    device_public_key: c.device_public_key,
    payload_key_id: authority.payloadKeyId,
    wrapped_key: {
      ephemeral_public_key: ephemeral.publicKey.export({ format: 'jwk' }).x,
      nonce: nonce.toString('base64url'),
      ciphertext: ciphertext.toString('base64url'),
      tag: cipher.getAuthTag().toString('base64url'),
    },
  }
  const code = signToken(authority, 'CRAGS1', claims)
  return { claims, code, permit_sha256: sha256(code) }
}

function seedCragGeminiPayloadDir(root, authority, { product = CRAG_GEMINI_PRODUCT, agyDigestOverride = null } = {}) {
  const dir = path.join(root, 'payload-src')
  fs.mkdirSync(dir, { recursive: true })
  const bootstrap = Buffer.from('\x7fELF\x02\x01\x01\x03bootstrap-craggemini')
  const corePlain = Buffer.from('\x7fELF\x02\x01\x01\x03core-craggemini-binary')
  const bridge = Buffer.from('mock-libagy-bridge')
  const agy = Buffer.from('mock-agy-binary')

  const nonce = crypto.randomBytes(12)
  const cipher = crypto.createCipheriv('aes-256-gcm', authority.payloadKey, nonce)
  cipher.setAAD(Buffer.from('CRAG-GEMINI-PAYLOAD-V1\0'))
  const ct = Buffer.concat([cipher.update(corePlain), cipher.final()])
  const encrypted = Buffer.concat([Buffer.from('CRAGV2E1'), nonce, cipher.getAuthTag(), ct])

  const statement = {
    product,
    format: 'CRAGV2E1',
    algorithm: 'aes-256-gcm',
    key_id: authority.payloadKeyId,
    plaintext_sha256: sha256(corePlain),
    ciphertext_sha256: sha256(encrypted),
  }
  const signature = crypto
    .sign(
      null,
      Buffer.concat([Buffer.from('CRAG-PAYLOAD-V1\0'), Buffer.from(JSON.stringify(statement))]),
      authority.privateKey,
    )
    .toString('base64url')

  const files = {
    craggemini: bootstrap,
    'craggemini.payload.enc': encrypted,
    'libagy_bridge.so': bridge,
    'crag-license-public.pem': Buffer.from(authority.publicPem),
    agy,
  }
  for (const [name, content] of Object.entries(files)) {
    fs.writeFileSync(path.join(dir, name), content, { mode: name === 'craggemini' || name === 'agy' ? 0o755 : 0o644 })
  }
  const shaMap = Object.fromEntries(Object.entries(files).map(([name, content]) => [name, sha256(content)]))
  if (agyDigestOverride) shaMap.agy = agyDigestOverride
  const manifest = {
    family: 'crag',
    version: 'v1',
    software_version: '0.3.0-rc.3',
    arch: 'amd64',
    runtime: 'native',
    entrypoint: 'craggemini',
    encrypted: true,
    authorization: {
      scheme: 'ed25519-x25519-v1',
      product,
      public_key: authority.publicBytes.toString('base64url'),
      public_key_id: authority.issuerId,
    },
    payload: {
      path: 'craggemini.payload.enc',
      ...statement,
      signature,
    },
    sha256: shaMap,
  }
  fs.writeFileSync(path.join(dir, 'manifest.json'), JSON.stringify(manifest, null, 2))
  return { dir, manifest, encrypted }
}

test('CRAG encrypted craggemini payload verification rejects tampering, wrong issuer, and crag-v2 cross-product', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-pkg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const wrongAuthority = makeAuthority()

  // Dynamic agy binding: a valid 64-hex digest (or a newer/patched agy binary on disk) is accepted
  // while signed craggemini payload assets remain strictly pinned to manifest.json + Ed25519 signature.
  const dynamicAgy = seedCragGeminiPayloadDir(path.join(root, 'dynamic-agy'), authority, {
    agy: Buffer.from('newer-official-agy-1.5.20-binary'),
    agyDigestOverride: AGY_SHA256,
  })
  const dynamicVerified = await verifyCragGeminiPayload(dynamicAgy.dir, authority.publicPem)
  assert.equal(dynamicVerified.version, '0.3.0-rc.3')

  // Malformed non-hex agy digest in manifest.json is still rejected.
  const badAgyHex = seedCragGeminiPayloadDir(path.join(root, 'bad-agy-hex'), authority, {
    agyDigestOverride: 'not-a-valid-sha256',
  })
  await assert.rejects(() => verifyCragGeminiPayload(badAgyHex.dir, authority.publicPem), {
    code: 'gemini_payload_invalid_manifest',
  })

  // Seed with matching AGY_SHA256 pin (using readCragGeminiPackageAuthority for authority extraction).
  const okRoot = path.join(root, 'ok')
  const { dir: okDir } = seedCragGeminiPayloadDir(okRoot, authority, { agyDigestOverride: AGY_SHA256 })
  const extracted = readCragGeminiPackageAuthority(okDir, authority.publicPem)
  assert.equal(extracted.product, CRAG_GEMINI_PRODUCT)
  assert.equal(extracted.issuerId, authority.issuerId)
  assert.equal(extracted.payloadKeyId, authority.payloadKeyId)

  // Seed with matching AGY_PATCHED_SHA256 pin -> also accepted as pinned agy 1.5.9 eligibility build.
  const patchedRoot = path.join(root, 'patched-ok')
  const { dir: patchedDir } = seedCragGeminiPayloadDir(patchedRoot, authority, {
    agyDigestOverride: AGY_PATCHED_SHA256,
  })
  const patchedAuth = readCragGeminiPackageAuthority(patchedDir, authority.publicPem)
  assert.equal(patchedAuth.issuerId, authority.issuerId)

  // Wrong issuer public key rejected.
  assert.throws(() => readCragGeminiPackageAuthority(okDir, wrongAuthority.publicPem), {
    code: 'gemini_payload_invalid_signature',
  })

  // Cross-product ("crag-v2") rejected.
  const wrongProd = seedCragGeminiPayloadDir(path.join(root, 'wrong-prod'), authority, {
    product: 'crag-v2',
    agyDigestOverride: AGY_SHA256,
  })
  assert.throws(() => readCragGeminiPackageAuthority(wrongProd.dir, authority.publicPem), {
    code: 'gemini_payload_invalid_manifest',
  })

  // Tampered payload ciphertext rejected.
  const tamperedRoot = path.join(root, 'tampered')
  const tampered = seedCragGeminiPayloadDir(tamperedRoot, authority, { agyDigestOverride: AGY_SHA256 })
  const encFile = path.join(tampered.dir, 'craggemini.payload.enc')
  const raw = fs.readFileSync(encFile)
  raw[raw.length - 1] ^= 0xff
  fs.writeFileSync(encFile, raw)
  await assert.rejects(() => verifyGeminiPayload(tampered.dir, authority.publicPem), {
    code: 'gemini_payload_member_mismatch',
  })
})

test('readCragGeminiPackageAuthority enforces independent trust root and rejects symlinks', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-trust-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const wrongAuthority = makeAuthority()
  const { dir } = seedCragGeminiPayloadDir(path.join(root, 'pkg'), authority, { agyDigestOverride: AGY_SHA256 })
  const pinnedSha = sha256(Buffer.from(authority.publicPem))

  // Never self-attest when neither explicit PEM nor SHA-256 pin is provided.
  assert.throws(() => readCragGeminiPackageAuthority(dir), { code: 'gemini_payload_invalid_signature' })
  assert.throws(() => readCragGeminiPackageAuthority(dir, ''), { code: 'gemini_payload_invalid_signature' })
  assert.throws(() => readCragGeminiPackageAuthority(dir, null, { expectedPublicKeySha256: 'not-hex' }), {
    code: 'gemini_payload_invalid_signature',
  })

  // Valid SHA-256 pin verifies manifest and returns package authority.
  const pinned = readCragGeminiPackageAuthority(dir, null, { expectedPublicKeySha256: pinnedSha })
  assert.equal(pinned.issuerId, authority.issuerId)
  assert.equal(pinned.payloadKeyId, authority.payloadKeyId)
  assert.equal(pinned.product, CRAG_GEMINI_PRODUCT)

  // Mismatched SHA-256 pin rejected.
  assert.throws(
    () => readCragGeminiPackageAuthority(dir, null, { expectedPublicKeySha256: sha256(wrongAuthority.publicPem) }),
    { code: 'gemini_payload_invalid_signature' },
  )

  // Tampered bundled PEM rejected even when expectedPublicKeyPem is supplied.
  const swappedDir = seedCragGeminiPayloadDir(path.join(root, 'swapped-pem'), authority, {
    agyDigestOverride: AGY_SHA256,
  }).dir
  fs.writeFileSync(path.join(swappedDir, 'crag-license-public.pem'), wrongAuthority.publicPem)
  assert.throws(() => readCragGeminiPackageAuthority(swappedDir, authority.publicPem), {
    code: 'gemini_payload_invalid_signature',
  })

  // deploy/payload.json pin extraction succeeds on valid pin and returns null otherwise.
  const proj = path.join(root, 'proj')
  fs.mkdirSync(path.join(proj, 'deploy'), { recursive: true })
  assert.equal(readPinnedCragGeminiPublicKeySha256(proj), null)
  fs.writeFileSync(
    path.join(proj, 'deploy', 'payload.json'),
    JSON.stringify({
      geminiPublicKeyPin: {
        'crag-license-public.pem': { sha256: pinnedSha },
      },
    }),
  )
  assert.equal(readPinnedCragGeminiPublicKeySha256(proj), pinnedSha)

  // Symlinked manifest.json or crag-license-public.pem must be rejected via O_NOFOLLOW.
  if (process.platform !== 'win32') {
    const symManifest = seedCragGeminiPayloadDir(path.join(root, 'sym-manifest'), authority, {
      agyDigestOverride: AGY_SHA256,
    }).dir
    const externalManifest = path.join(root, 'external-manifest.json')
    fs.renameSync(path.join(symManifest, 'manifest.json'), externalManifest)
    fs.symlinkSync(externalManifest, path.join(symManifest, 'manifest.json'))
    assert.throws(() => readCragGeminiPackageAuthority(symManifest, authority.publicPem))

    const symPem = seedCragGeminiPayloadDir(path.join(root, 'sym-pem'), authority, {
      agyDigestOverride: AGY_SHA256,
    }).dir
    const externalPem = path.join(root, 'external-public.pem')
    fs.renameSync(path.join(symPem, 'crag-license-public.pem'), externalPem)
    fs.symlinkSync(externalPem, path.join(symPem, 'crag-license-public.pem'))
    assert.throws(() => readCragGeminiPackageAuthority(symPem, null, { expectedPublicKeySha256: pinnedSha }))
  }
})

test('createGeminiCragSubscription resolves trust root from deploy/payload.json or publicKeyFile and fails closed', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-root-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const wrongAuthority = makeAuthority()
  const pinnedSha = sha256(Buffer.from(authority.publicPem))

  const proj = path.join(root, 'proj')
  const currentDir = path.join(proj, 'share', 'gemini', 'current')
  const { dir: seeded } = seedCragGeminiPayloadDir(path.join(root, 'seed'), authority, {
    agyDigestOverride: AGY_SHA256,
  })
  fs.mkdirSync(path.dirname(currentDir), { recursive: true })
  fs.cpSync(seeded, currentDir, { recursive: true })
  fs.mkdirSync(path.join(proj, 'deploy'), { recursive: true })
  const payloadJsonPath = path.join(proj, 'deploy', 'payload.json')
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, 'fedcba9876543210fedcba9876543210\n')
  const callHost = async () => ({})

  // Without deploy/payload.json pin or publicKeyFile, runtime fails closed (no self-attestation).
  const unpinned = createGeminiCragSubscription({
    projectRoot: proj,
    dataDir: path.join(root, 'data-unpinned'),
    callHost,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })
  assert.equal((await unpinned.status()).configured, false)

  // With valid deploy/payload.json SHA-256 pin, runtime resolves package authority.
  fs.writeFileSync(
    payloadJsonPath,
    JSON.stringify({
      geminiPublicKeyPin: { 'crag-license-public.pem': { sha256: pinnedSha } },
    }),
  )
  const pinnedStatus = await unpinned.status()
  assert.equal(pinnedStatus.configured, true)
  assert.equal(pinnedStatus.issuer_public_key_id, authority.issuerId)
  assert.equal(pinnedStatus.payload_key_id, authority.payloadKeyId)

  // Mismatched deploy/payload.json pin fails closed.
  fs.writeFileSync(
    payloadJsonPath,
    JSON.stringify({
      geminiPublicKeyPin: {
        'crag-license-public.pem': { sha256: sha256(Buffer.from(wrongAuthority.publicPem)) },
      },
    }),
  )
  assert.equal((await unpinned.status()).configured, false)

  // Operator-rotated publicKeyFile overrides deploy/payload.json pin cleanly.
  const rotatedKeyFile = path.join(root, 'rotated-public.pem')
  fs.writeFileSync(rotatedKeyFile, authority.publicPem)
  const rotated = createGeminiCragSubscription({
    projectRoot: proj,
    dataDir: path.join(root, 'data-rotated'),
    publicKeyFile: rotatedKeyFile,
    callHost,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })
  const rotatedStatus = await rotated.status()
  assert.equal(rotatedStatus.configured, true)
  assert.equal(rotatedStatus.issuer_public_key_id, authority.issuerId)

  // Explicitly configured missing publicKeyFile fails closed (does not fall back to deploy/payload.json).
  fs.writeFileSync(
    payloadJsonPath,
    JSON.stringify({
      geminiPublicKeyPin: { 'crag-license-public.pem': { sha256: pinnedSha } },
    }),
  )
  const missingKeySub = createGeminiCragSubscription({
    projectRoot: proj,
    dataDir: path.join(root, 'data-missing'),
    publicKeyFile: path.join(root, 'does-not-exist.pem'),
    callHost,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })
  assert.equal((await missingKeySub.status()).configured, false)
})

test('verifyCragGeminiHostEntitlement & verifyCragGeminiSlotPermit enforce CRAGH1/CRAGH2/CRAGH3 and product isolation', () => {
  const authority = makeAuthority()
  const hostId = 'a1'.repeat(32)
  const vmId = 'gemini-000000000000000000000001'
  const now = 1_800_000_000
  const m = makeMachineCode(vmId)
  assert.equal(parseCragGeminiMachineCode(m.machine_code).vm_id, vmId)

  // Cross-product crag-v2 machine code rejected.
  const wrongMachine = makeMachineCode(vmId, { product: 'crag-v2' })
  assert.throws(() => parseCragGeminiMachineCode(wrongMachine.machine_code), { code: 'license_invalid' })

  const permit = issuePermit(authority, m.machine_code, hostId, 2)

  // CRAGH1
  const h1 = signToken(authority, 'CRAGH1', {
    version: 1,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 1,
    issued_at: now - 60,
    expires_at: now + 3600,
    slot_limit: 2,
  })
  const h1Claims = verifyCragGeminiHostEntitlement(h1, hostId, authority.publicKey, { now })
  assert.equal(
    verifyCragGeminiSlotPermit(permit.code, h1Claims, authority.publicKey, { expectedVmId: vmId, now }).permit.seat,
    2,
  )

  // CRAGH2 active vs revoked
  const h2Active = signToken(authority, 'CRAGH2', {
    version: 2,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 2,
    issued_at: now - 60,
    expires_at: now + 3600,
    slot_limit: 2,
    roster: [{ seat: 2, permit_sha256: permit.permit_sha256 }],
  })
  const h2ActiveClaims = verifyCragGeminiHostEntitlement(h2Active, hostId, authority.publicKey, { now })
  assert.equal(
    verifyCragGeminiSlotPermit(permit.code, h2ActiveClaims, authority.publicKey, { expectedVmId: vmId, now })
      .permit_sha256,
    permit.permit_sha256,
  )

  const h2Revoked = signToken(authority, 'CRAGH2', {
    version: 2,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 3,
    issued_at: now - 60,
    expires_at: now + 3600,
    slot_limit: 2,
    roster: [],
  })
  const h2RevokedClaims = verifyCragGeminiHostEntitlement(h2Revoked, hostId, authority.publicKey, { now })
  assert.throws(
    () => verifyCragGeminiSlotPermit(permit.code, h2RevokedClaims, authority.publicKey, { expectedVmId: vmId, now }),
    {
      code: 'license_binding_mismatch',
    },
  )

  // CRAGH3 grant ladder shrinks over time
  const h3 = signToken(authority, 'CRAGH3', {
    version: 3,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 4,
    issued_at: now - 60,
    expires_at: now + 5000,
    grants: [
      { slots: 1, expires_at: now + 1000 },
      { slots: 1, expires_at: now + 5000 },
    ],
  })
  const h3Claims = verifyCragGeminiHostEntitlement(h3, hostId, authority.publicKey, { now: now + 500 })
  assert.equal(
    verifyCragGeminiSlotPermit(permit.code, h3Claims, authority.publicKey, { expectedVmId: vmId, now: now + 500 })
      .permit.seat,
    2,
  )
  assert.throws(
    () =>
      verifyCragGeminiSlotPermit(permit.code, h3Claims, authority.publicKey, { expectedVmId: vmId, now: now + 1500 }),
    {
      code: 'license_binding_mismatch',
    },
  )

  // Malformed base64url tokens fail with license_invalid (403), never raw TypeError.
  assert.throws(() => parseCragGeminiMachineCode('CRAGM1.not!valid+base64'), {
    code: 'license_invalid',
    status: 403,
  })
  assert.throws(() => verifyCragGeminiHostEntitlement('CRAGH1.bad+payload.bad+sig', hostId, authority.publicKey), {
    code: 'license_invalid',
    status: 403,
  })

  // CRAGH3 with expires_at <= issued_at must be rejected as license_invalid.
  const h3InvalidWindow = signToken(authority, 'CRAGH3', {
    version: 3,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 5,
    issued_at: now,
    expires_at: now,
    grants: [{ slots: 1, expires_at: now }],
  })
  assert.throws(
    () => verifyCragGeminiHostEntitlement(h3InvalidWindow, hostId, authority.publicKey, { now, allowExpired: true }),
    {
      code: 'license_invalid',
      status: 403,
    },
  )
})

test('end-to-end Gemini CRAG subscription: redeem, bind OAuth seat, skip api_key, panel DELETE auto-reclaim, scheduler admission', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-sub-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)

  // In-memory mock CRAG Authority for product: "craggemini"
  let revision = 0
  const seatMap = new Map() // vm_id -> { seat, permitCode, permitSha }
  const slotLimit = 1
  const buildH2 = (hostId) => {
    const roster = [...seatMap.values()]
      .sort((a, b) => a.seat - b.seat)
      .map(({ seat, permitSha }) => ({ seat, permit_sha256: permitSha }))
    const claims = {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision,
      issued_at: now - 60,
      expires_at: now + 86400,
      slot_limit: slotLimit,
      roster,
    }
    return {
      entitlement: signToken(authority, 'CRAGH2', claims),
      expires_at: claims.expires_at,
      slot_limit: claims.slot_limit,
      revision: claims.revision,
      used_slots: roster.length,
      available_slots: slotLimit - roster.length,
      reclaim_supported: true,
    }
  }

  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      assert.equal(body.issuer_public_key_id, authority.issuerId)
      assert.equal(body.payload_key_id, authority.payloadKeyId)
      revision += 1
      return new Response(JSON.stringify({ ok: true, data: buildH2(body.host_id) }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }
    if (action === 'bind') {
      const identity = parseCragGeminiMachineCode(body.machine_code)
      if (!seatMap.has(identity.vm_id)) {
        if (seatMap.size >= slotLimit) {
          return new Response(JSON.stringify({ ok: false, error: { code: 'slot_limit_reached' } }), {
            status: 409,
            headers: { 'content-type': 'application/json' },
          })
        }
        const seat = 1
        const permit = issuePermit(authority, body.machine_code, body.host_id, seat)
        seatMap.set(identity.vm_id, { seat, permitCode: permit.code, permitSha: permit.permit_sha256 })
        revision += 1
      }
      const entry = seatMap.get(identity.vm_id)
      const h2 = buildH2(body.host_id)
      return new Response(
        JSON.stringify({
          ok: true,
          data: { entitlement: h2.entitlement, slot_permit: entry.permitCode, seat: entry.seat },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    if (action === 'release') {
      const entry = seatMap.get(body.vm_id)
      assert.equal(entry?.permitSha, body.permit_sha256)
      seatMap.delete(body.vm_id)
      revision += 1
      return new Response(JSON.stringify({ ok: true, data: buildH2(body.host_id) }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }
    throw new Error(`unexpected authority action: ${action}`)
  }

  // Mock Gemini Host storing OAuth env + API Key env
  const machines = {
    'gemini-oauth-1': makeMachineCode('gemini-oauth-1'),
    'gemini-oauth-2': makeMachineCode('gemini-oauth-2'),
  }
  const activePermits = new Map()
  const environments = new Map([
    [
      'gemini-oauth-1',
      {
        id: 'gemini-oauth-1',
        name: 'OAuth One',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-3.8-flash-medium'],
        capabilities: ['streaming', 'native_tui'],
      },
    ],
    [
      'gemini-oauth-2',
      {
        id: 'gemini-oauth-2',
        name: 'OAuth Two',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-3.8-flash-medium'],
        capabilities: ['streaming', 'native_tui'],
      },
    ],
    [
      'gemini-apikey-1',
      {
        id: 'gemini-apikey-1',
        name: 'API Key Env',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'api_key',
        models_discovered: true,
        models: ['gemini-4-neon'],
        capabilities: ['streaming', 'full_gemini_api'],
      },
    ],
  ])

  const envLicenseView = (env) => {
    if (env.auth_method === 'api_key') {
      return { product: CRAG_GEMINI_PRODUCT, status: 'not_required', valid: true, seat_required: false, vm_id: env.id }
    }
    const permit = activePermits.get(env.id)
    if (!permit) {
      return {
        product: CRAG_GEMINI_PRODUCT,
        status: 'unlicensed',
        valid: false,
        seat_required: true,
        vm_id: env.id,
        code: 'license_required',
      }
    }
    return {
      product: CRAG_GEMINI_PRODUCT,
      status: 'valid',
      valid: true,
      seat_required: true,
      vm_id: env.id,
      scope: 'host',
      seat: 1,
    }
  }

  const callHost = async (op, body) => {
    if (op === 'list') {
      return {
        payload_state: 'installed',
        payload_mode: 'crag_subscription',
        release_activated: true,
        environments: [...environments.values()].map((env) => ({ ...env, crag_license: envLicenseView(env) })),
      }
    }
    if (op === 'get') {
      const env = environments.get(body.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return { ...env, payload_mode: 'crag_subscription', crag_license: envLicenseView(env) }
    }
    if (op === 'license-machine-code') return { machine_code: machines[body.id].machine_code, vm_id: body.id }
    if (op === 'license-activate') {
      activePermits.set(body.id, body.code)
      return envLicenseView(environments.get(body.id))
    }
    if (op === 'license-status') return { license: envLicenseView(environments.get(body.id)) }
    if (op === 'license-release-candidate') {
      const code = activePermits.get(body.id)
      return { permit_sha256: code ? sha256(code) : null }
    }
    if (op === 'license-clear') {
      activePermits.delete(body.id)
      return { cleared: true }
    }
    if (op === 'delete') {
      environments.delete(body.id)
      return {}
    }
    throw new Error(`unexpected host op: ${op}`)
  }

  const machineIdPath = path.join(root, 'host-machine-id')
  fs.writeFileSync(machineIdPath, '0123456789abcdef0123456789abcdef\n')

  const subscription = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
      softwareVersion: '0.3.0-rc.3',
    }),
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  // Scheduler before binding: OAuth model blocked with 403 license_required; api_key model STILL available!
  const scheduler = createGeminiScheduler({
    callHost,
    cragSubscription: subscription,
    schedulerRuntime: createMockSchedulerRuntime(),
  })
  const initialCatalog = await scheduler.catalog()
  assert.deepEqual(
    initialCatalog.accounts.map((a) => a.id),
    ['gemini-apikey-1'],
  )
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-3.8-flash-medium',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      }),
    (err) => err.status === 403 && err.code === 'license_required',
  )

  // Redeem host voucher via panel handler
  const responses = []
  const json = (_res, status, payload) => responses.push({ status, payload })
  const makeReq = (method, body = {}) => ({ method, body })
  const readBody = async (req) => req.body
  const res = { setHeader() {} }
  const panel = createGeminiPanelHandler({
    json,
    readBody,
    proxyPool: () => null,
    cragSubscription: subscription,
    callHost,
  })

  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await panel(makeReq('POST', { redemption_code: voucher }), res, '/api/panel/gemini/crag-subscription/redeem')
  const redeemed = responses.pop()
  assert.equal(redeemed.status, 200)
  assert.equal(redeemed.payload.data.active, true)
  assert.equal(redeemed.payload.data.reclaim_supported, true)
  assert.equal(redeemed.payload.data.available_slots, 1)

  // API key environment refuses seat binding (409 gemini_subscription_oauth_only)
  await panel(makeReq('POST'), res, '/api/panel/gemini/environments/gemini-apikey-1/crag-license/bind')
  const apiKeyBind = responses.pop()
  assert.equal(apiKeyBind.status, 409)
  assert.equal(apiKeyBind.payload.error.code, 'gemini_subscription_oauth_only')

  // Bind OAuth 1 -> takes seat 1
  await panel(makeReq('POST'), res, '/api/panel/gemini/environments/gemini-oauth-1/crag-license/bind')
  const bind1 = responses.pop()
  assert.equal(bind1.status, 200)
  assert.equal(bind1.payload.data.seat, 1)
  assert.equal(bind1.payload.data.subscription.available_slots, 0)

  // Scheduler now admits OAuth 1!
  const afterBindCatalog = await scheduler.catalog()
  assert.deepEqual(afterBindCatalog.accounts.map((a) => a.id).sort(), ['gemini-apikey-1', 'gemini-oauth-1'])

  // Bind OAuth 2 -> 409 slot_limit_reached
  await panel(makeReq('POST'), res, '/api/panel/gemini/environments/gemini-oauth-2/crag-license/bind')
  const bind2Fail = responses.pop()
  assert.equal(bind2Fail.status, 409)
  assert.equal(bind2Fail.payload.error.code, 'slot_limit_reached')

  // Delete OAuth 1 via panel -> automatically reclaims seat via CRAGH2!
  await panel(makeReq('DELETE'), res, '/api/panel/gemini/environments/gemini-oauth-1')
  const delResp = responses.pop()
  assert.equal(delResp.status, 200)
  assert.equal(delResp.payload.data.deleted, true)
  assert.equal(delResp.payload.data.seat_released, true)

  // Bind OAuth 2 now succeeds and reclaims seat 1!
  await panel(makeReq('POST'), res, '/api/panel/gemini/environments/gemini-oauth-2/crag-license/bind')
  const bind2Ok = responses.pop()
  assert.equal(bind2Ok.status, 200)
  assert.equal(bind2Ok.payload.data.seat, 1)
  assert.equal(fs.existsSync(path.join(subscription.publicDir, 'entitlement.code')), true)
  assert.equal(fs.existsSync(path.join(subscription.publicDir, 'sync-pending')), false)
})

test('auto-binds CRAGGemini seats on create, panel inventory reconcile, and scheduler catalog', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-autobind-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)

  let revision = 0
  let nextSeat = 1
  const seatMap = new Map()
  const buildH2 = (hostId) => {
    const roster = [...seatMap.values()]
      .sort((a, b) => a.seat - b.seat)
      .map(({ seat, permitSha }) => ({ seat, permit_sha256: permitSha }))
    const claims = {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision,
      issued_at: now - 60,
      expires_at: now + 86400,
      slot_limit: 'unlimited',
      roster,
    }
    return {
      entitlement: signToken(authority, 'CRAGH2', claims),
      expires_at: claims.expires_at,
      slot_limit: claims.slot_limit,
      revision: claims.revision,
      used_slots: roster.length,
      available_slots: 10_000 - roster.length,
      reclaim_supported: true,
    }
  }

  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      revision += 1
      return new Response(JSON.stringify({ ok: true, data: buildH2(body.host_id) }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }
    if (action === 'bind') {
      const identity = parseCragGeminiMachineCode(body.machine_code)
      if (!seatMap.has(identity.vm_id)) {
        const seat = nextSeat++
        const permit = issuePermit(authority, body.machine_code, body.host_id, seat)
        seatMap.set(identity.vm_id, { seat, permitCode: permit.code, permitSha: permit.permit_sha256 })
        revision += 1
      }
      const entry = seatMap.get(identity.vm_id)
      const h2 = buildH2(body.host_id)
      return new Response(
        JSON.stringify({
          ok: true,
          data: { entitlement: h2.entitlement, slot_permit: entry.permitCode, seat: entry.seat },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    throw new Error(`unexpected authority action: ${action}`)
  }

  const machines = {}
  const activePermits = new Map()
  const environments = new Map()
  const addEnv = (env) => {
    environments.set(env.id, env)
    if (env.auth_method !== 'api_key') machines[env.id] = makeMachineCode(env.id)
  }

  const envLicenseView = (env) => {
    if (env.auth_method === 'api_key') {
      return { product: CRAG_GEMINI_PRODUCT, status: 'not_required', valid: true, seat_required: false, vm_id: env.id }
    }
    const seat = activePermits.get(env.id)
    if (!seat) {
      return {
        product: CRAG_GEMINI_PRODUCT,
        status: 'unlicensed',
        valid: false,
        seat_required: true,
        vm_id: env.id,
        code: 'license_required',
      }
    }
    return {
      product: CRAG_GEMINI_PRODUCT,
      status: 'valid',
      valid: true,
      seat_required: true,
      vm_id: env.id,
      scope: 'host',
      seat,
    }
  }

  let createCounter = 0
  const callHost = async (op, body) => {
    if (op === 'list') {
      return {
        payload_state: 'installed',
        payload_mode: 'crag_subscription',
        release_activated: true,
        environments: [...environments.values()].map((env) => ({ ...env, crag_license: envLicenseView(env) })),
      }
    }
    if (op === 'get') {
      const env = environments.get(body.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return { ...env, payload_mode: 'crag_subscription', crag_license: envLicenseView(env) }
    }
    if (op === 'create') {
      const id = `gemini-auto-${++createCounter}`
      const env = {
        id,
        name: body.name,
        proxy_id: body.proxy_id,
        auth_state: body.auth_method === 'api_key' ? 'authorized' : 'unverified',
        auth_method: body.auth_method === 'api_key' ? 'api_key' : 'oauth',
        models_discovered: body.auth_method === 'api_key',
        models: body.auth_method === 'api_key' ? ['gemini-2.5-pro'] : [],
      }
      addEnv(env)
      return { ...env, payload_mode: 'crag_subscription', crag_license: envLicenseView(env) }
    }
    if (op === 'license-machine-code') return { machine_code: machines[body.id].machine_code, vm_id: body.id }
    if (op === 'license-activate') {
      const claims = JSON.parse(Buffer.from(body.code.split('.')[1], 'base64url'))
      activePermits.set(body.id, claims.seat)
      return envLicenseView(environments.get(body.id))
    }
    throw new Error(`unexpected host op: ${op}`)
  }

  const machineIdPath = path.join(root, 'host-machine-id')
  fs.writeFileSync(machineIdPath, 'fedcba9876543210fedcba9876543210\n')
  const subscription = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
      softwareVersion: '0.3.0',
    }),
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  const responses = []
  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => responses.push({ status, payload }),
    readBody: async (req) => req.body,
    projectRoot: root,
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok', owner_user_id: null }] }),
      getProxyByIdWithAuth: () => ({ url: 'socks5h://192.0.2.10:1080' }),
    }),
    cragSubscription: subscription,
    callHost,
  })
  const res = { setHeader() {} }

  // 1. Activate host subscription
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await panel({ method: 'POST', body: { redemption_code: voucher } }, res, '/api/panel/gemini/crag-subscription/redeem')
  assert.equal(responses.pop().status, 200)

  // 2. Creating an OAuth env auto-binds seat #1 immediately
  await panel(
    { method: 'POST', body: { name: 'Fresh OAuth', proxy_id: 'px-1' } },
    res,
    '/api/panel/gemini/environments',
  )
  const createdOAuth = responses.pop()
  assert.equal(createdOAuth.status, 200)
  assert.equal(createdOAuth.payload.data.crag_license.valid, true)
  assert.equal(createdOAuth.payload.data.crag_license.seat, 1)

  // 3. Creating an API Key env never consumes a seat
  await panel(
    {
      method: 'POST',
      body: { name: 'Key Env', proxy_id: 'px-1', auth_method: 'api_key', api_key: 'AIzaSyTestKeyValue1234567890' },
    },
    res,
    '/api/panel/gemini/environments',
  )
  const createdKey = responses.pop()
  assert.equal(createdKey.status, 200)
  assert.equal(seatMap.size, 1)

  // 4. Existing unlicensed OAuth env is auto-bound on GET /api/panel/gemini; disabled env is skipped
  addEnv({
    id: 'gemini-existing-oauth',
    name: 'Existing OAuth',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3-flash'],
  })
  addEnv({
    id: 'gemini-disabled-oauth',
    name: 'Disabled OAuth',
    proxy_id: 'px-1',
    auth_state: 'disabled',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3-flash'],
  })
  await panel({ method: 'GET' }, res, '/api/panel/gemini')
  const listed = responses.pop()
  assert.equal(listed.status, 200)
  const existingView = listed.payload.data.environments.find((e) => e.id === 'gemini-existing-oauth')
  const disabledView = listed.payload.data.environments.find((e) => e.id === 'gemini-disabled-oauth')
  assert.equal(existingView.crag_license.valid, true)
  assert.equal(existingView.crag_license.seat, 2)
  assert.equal(disabledView.crag_license.valid, false)

  // 5. Headless scheduler.catalog() also auto-binds an unlicensed ready OAuth env
  addEnv({
    id: 'gemini-sched-oauth',
    name: 'Scheduler OAuth',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3-pro'],
  })
  const scheduler = createGeminiScheduler({
    callHost,
    cragSubscription: subscription,
    schedulerRuntime: createMockSchedulerRuntime(),
  })
  const catalog = await scheduler.catalog()
  assert.ok(catalog.accounts.some((a) => a.id === 'gemini-sched-oauth'))
  assert.equal(activePermits.get('gemini-sched-oauth'), 3)
})

test('createGeminiCragSubscription accepts path-prefixed authority URLs and surfaces stacked quota_grants', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-path-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '22222222222222222222222222222222\n')

  const seenUrls = []
  const fetchImpl = async (url, options) => {
    seenUrls.push(String(url))
    const body = JSON.parse(options.body)
    const ent = signToken(authority, 'CRAGH2', {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: body.host_id,
      revision: 2,
      issued_at: now - 5,
      expires_at: now + 7 * 86400,
      slot_limit: 20,
      roster: [],
    })
    return {
      ok: true,
      status: 200,
      headers: new Map([['x-request-id', 'req-stacked']]),
      async json() {
        return {
          ok: true,
          data: {
            entitlement: ent,
            slot_limit: 20,
            expires_at: now + 7 * 86400,
            quota_grants: [
              { code_id: 'code-7d', expires_at: now + 7 * 86400, slot_limit: 10 },
              { code_id: 'code-1m', expires_at: now + 30 * 86400, slot_limit: 10 },
            ],
          },
        }
      },
    }
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    origin: 'https://www.vm2api.org/gemini/',
    machineIdFile: machineIdPath,
  })
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  const status = await sub.redeem(voucher)
  assert.equal(seenUrls[0], 'https://www.vm2api.org/gemini/v1/host-subscriptions/redeem')
  assert.equal(status.slot_limit, 20)
  assert.equal(status.quota_grants.length, 2)
})

test('createGeminiCragSubscription defaults to https://www.vm2api.org/gemini and surfaces issuer_mismatch / payload_key_unknown without collapsing to authority_unavailable', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-default-origin-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const prevEnv = process.env.KIN_CRAG_GEMINI_AUTHORITY_URL
  delete process.env.KIN_CRAG_GEMINI_AUTHORITY_URL
  t.after(() => {
    if (prevEnv === undefined) delete process.env.KIN_CRAG_GEMINI_AUTHORITY_URL
    else process.env.KIN_CRAG_GEMINI_AUTHORITY_URL = prevEnv
  })

  const authority = makeAuthority()
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '33333333333333333333333333333333\n')

  const seenUrls = []
  let mode = 'issuer_mismatch'
  const fetchImpl = async (url) => {
    seenUrls.push(String(url))
    if (mode === 'issuer_mismatch') {
      return {
        ok: false,
        status: 409,
        headers: new Map([['x-request-id', 'req-issuer']]),
        async json() {
          return { ok: false, error: { code: 'issuer_mismatch', message: 'The issuer public key does not match.' } }
        },
      }
    }
    return {
      ok: false,
      status: 400,
      headers: new Map([['x-request-id', 'req-payload-key']]),
      async json() {
        return { ok: false, error: { code: 'payload_key_unknown', message: 'Unknown payload key.' } }
      },
    }
  }

  const dataDir = path.join(root, 'data')
  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    machineIdFile: machineIdPath,
  })
  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => ({ status, payload }),
    readBody: async (req) => req.body,
    cragSubscription: sub,
    callHost: async () => ({}),
  })
  const res = { setHeader() {} }
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`

  const r1 = await panel(
    { method: 'POST', body: { redemption_code: voucher } },
    res,
    '/api/panel/gemini/crag-subscription/redeem',
  )
  assert.equal(seenUrls[0], 'https://www.vm2api.org/gemini/v1/host-subscriptions/redeem')
  assert.equal(r1.status, 409)
  assert.equal(r1.payload.error.code, 'issuer_mismatch')
  assert.equal(fs.existsSync(path.join(dataDir, 'crag-gemini-subscription', 'public', 'sync-pending')), false)

  mode = 'payload_key_unknown'
  const r2 = await panel(
    { method: 'POST', body: { redemption_code: voucher } },
    res,
    '/api/panel/gemini/crag-subscription/redeem',
  )
  assert.equal(r2.status, 400)
  assert.equal(r2.payload.error.code, 'payload_key_unknown')
  assert.equal(fs.existsSync(path.join(dataDir, 'crag-gemini-subscription', 'public', 'sync-pending')), false)
})

test('verifyCragGeminiSlotPermit classifies payload_key_id drift as license_payload_key_mismatch', () => {
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const hostId = 'a'.repeat(64)
  const permit = signToken(authority, 'CRAGS1', {
    version: 1,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    seat: 1,
    vm_id: 'gemini-key-drift',
    machine_id_hash: 'b'.repeat(64),
    device_public_key: crypto.randomBytes(32).toString('base64url'),
    payload_key_id: 'c'.repeat(64),
    wrapped_key: {
      ephemeral_public_key: crypto.randomBytes(32).toString('base64url'),
      nonce: crypto.randomBytes(12).toString('base64url'),
      ciphertext: crypto.randomBytes(32).toString('base64url'),
      tag: crypto.randomBytes(16).toString('base64url'),
    },
  })
  const entitlementClaims = {
    version: 2,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 1,
    issued_at: now - 10,
    expires_at: now + 3600,
    slot_limit: 5,
    roster: [{ seat: 1, permit_sha256: crypto.createHash('sha256').update(permit).digest('hex') }],
  }
  assert.throws(
    () =>
      verifyCragGeminiSlotPermit(permit, entitlementClaims, authority.publicKey, {
        expectedHostId: hostId,
        expectedVmId: 'gemini-key-drift',
        expectedPayloadKeyId: authority.payloadKeyId,
        now,
      }),
    { code: 'license_payload_key_mismatch' },
  )
})

test('bindEnvironment retries with reissue: true on payload_key_conflict/host_binding_conflict and auto-heals recoverable license states', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-reissue-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '44444444444444444444444444444444\n')
  const dataDir = path.join(root, 'data')

  const envs = new Map([
    [
      'gemini-drift',
      {
        id: 'gemini-drift',
        name: 'Payload Drift',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-3-pro'],
        crag_license: {
          product: CRAG_GEMINI_PRODUCT,
          status: 'invalid',
          valid: false,
          seat_required: true,
          code: 'license_payload_key_mismatch',
        },
      },
    ],
    [
      'gemini-binding',
      {
        id: 'gemini-binding',
        name: 'Device Drift',
        proxy_id: 'px-1',
        auth_state: 'authorized',
        auth_method: 'oauth',
        models_discovered: true,
        models: ['gemini-3-pro'],
        crag_license: {
          product: CRAG_GEMINI_PRODUCT,
          status: 'invalid',
          valid: false,
          seat_required: true,
          code: 'license_binding_mismatch',
        },
      },
    ],
  ])

  const bindRequests = []
  let revision = 1
  const roster = []
  const fetchImpl = async (url, options) => {
    const body = JSON.parse(options.body)
    if (String(url).endsWith('/redeem')) {
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision,
        issued_at: now - 10,
        expires_at: now + 86400,
        slot_limit: 5,
        roster: [],
      })
      return {
        ok: true,
        status: 200,
        headers: new Map(),
        async json() {
          return { ok: true, data: { entitlement: ent, slot_limit: 5, used_slots: 0, available_slots: 5 } }
        },
      }
    }
    if (String(url).endsWith('/bind')) {
      bindRequests.push(body)
      const parsed = parseCragGeminiMachineCode(body.machine_code)
      if (!body.reissue) {
        const conflict = parsed.vm_id === 'gemini-drift' ? 'payload_key_conflict' : 'host_binding_conflict'
        return {
          ok: false,
          status: 409,
          headers: new Map(),
          async json() {
            return { ok: false, error: { code: conflict } }
          },
        }
      }
      const seat = parsed.vm_id === 'gemini-drift' ? 1 : 2
      const permit = signToken(authority, 'CRAGS1', {
        version: 1,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        seat,
        vm_id: parsed.vm_id,
        machine_id_hash: parsed.machine_id_hash,
        device_public_key: parsed.device_public_key,
        payload_key_id: authority.payloadKeyId,
        wrapped_key: {
          ephemeral_public_key: crypto.randomBytes(32).toString('base64url'),
          nonce: crypto.randomBytes(12).toString('base64url'),
          ciphertext: crypto.randomBytes(32).toString('base64url'),
          tag: crypto.randomBytes(16).toString('base64url'),
        },
      })
      const sha = crypto.createHash('sha256').update(permit).digest('hex')
      roster.push({ seat, permit_sha256: sha })
      roster.sort((a, b) => a.seat - b.seat)
      revision += 1
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision,
        issued_at: now - 10,
        expires_at: now + 86400,
        slot_limit: 5,
        roster,
      })
      return {
        ok: true,
        status: 200,
        headers: new Map(),
        async json() {
          return { ok: true, data: { seat, slot_permit: permit, entitlement: ent } }
        },
      }
    }
    throw new Error(`unexpected url ${url}`)
  }

  const callHost = async (op, payload) => {
    if (op === 'list') {
      return {
        payload_state: 'installed',
        payload_mode: 'crag_subscription',
        environments: [...envs.values()],
      }
    }
    if (op === 'get') return envs.get(payload.id)
    if (op === 'license-machine-code') {
      return { machine_code: makeMachineCode(payload.id).machine_code }
    }
    if (op === 'license-activate') {
      const env = envs.get(payload.id)
      env.crag_license = {
        product: CRAG_GEMINI_PRODUCT,
        status: 'valid',
        valid: true,
        seat_required: true,
        scope: 'host',
        seat: payload.id === 'gemini-drift' ? 1 : 2,
      }
      return env.crag_license
    }
    return {}
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost,
    fetchImpl,
    machineIdFile: machineIdPath,
  })
  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => ({ status, payload }),
    readBody: async (req) => req.body,
    cragSubscription: sub,
    callHost,
  })
  const res = { setHeader() {} }
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  const redeemed = await panel(
    { method: 'POST', body: { redemption_code: voucher } },
    res,
    '/api/panel/gemini/crag-subscription/redeem',
  )
  assert.equal(redeemed.status, 200)
  assert.equal(redeemed.payload.data.active, true)
  const listed = await panel({ method: 'GET', url: '/api/panel/gemini' }, res, '/api/panel/gemini')
  assert.equal(listed.status, 200)
  assert.equal(listed.payload.data.crag_subscription.used_slots, 2)
  assert.equal(envs.get('gemini-drift').crag_license.valid, true)
  assert.equal(envs.get('gemini-binding').crag_license.valid, true)
  assert.equal(bindRequests.length, 4)
  assert.equal(bindRequests[0].reissue, undefined)
  assert.equal(bindRequests[1].reissue, true)
  assert.equal(bindRequests[2].reissue, undefined)
  assert.equal(bindRequests[3].reissue, true)
})

test('recover(), POST /crag-subscription/sync, and refreshExpiredEntitlement() clear stuck sync-pending and refresh stacked expiry', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-recover-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '55555555555555555555555555555555\n')
  const dataDir = path.join(root, 'data')
  const publicDir = path.join(dataDir, 'crag-gemini-subscription', 'public')

  let remoteRevision = 1
  let remoteExpiresAt = now - 60
  let statusCalls = 0
  const fetchImpl = async (url, options) => {
    const body = JSON.parse(options.body)
    if (String(url).endsWith('/redeem') || String(url).endsWith('/status')) {
      if (String(url).endsWith('/status')) statusCalls += 1
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision: remoteRevision,
        issued_at: now - 3600,
        expires_at: remoteExpiresAt,
        slot_limit: 10,
        roster: [],
      })
      return {
        ok: true,
        status: 200,
        headers: new Map(),
        async json() {
          return { ok: true, data: { entitlement: ent, slot_limit: 10, used_slots: 0, available_slots: 10 } }
        },
      }
    }
    throw new Error(`unexpected url ${url}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({ payload_state: 'installed', payload_mode: 'crag_subscription', environments: [] }),
    fetchImpl,
    machineIdFile: machineIdPath,
  })
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await sub.redeem(voucher)

  // Simulate stacked voucher expiry rollover: local entitlement expired, remote now serves next grant.
  remoteRevision = 2
  remoteExpiresAt = now + 86400
  const refreshed = await sub.refreshExpiredEntitlement()
  assert.equal(refreshed.refreshed, true)
  assert.equal(refreshed.status.active, true)
  assert.equal(refreshed.status.revision, 2)

  // Simulate leftover sync-pending marker from interrupted authority request.
  fs.writeFileSync(path.join(publicDir, 'sync-pending'), 'pending\n')
  assert.equal(sub.hasSyncPending(), true)
  assert.equal((await sub.status()).active, false)
  assert.equal((await sub.status()).sync_pending, true)

  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => ({ status, payload }),
    readBody: async (req) => req.body,
    cragSubscription: sub,
    callHost: async () => ({ payload_state: 'installed', payload_mode: 'crag_subscription', environments: [] }),
  })
  const res = { setHeader() {} }
  const synced = await panel(
    { method: 'POST', url: '/api/panel/gemini/crag-subscription/sync' },
    res,
    '/api/panel/gemini/crag-subscription/sync',
  )
  assert.equal(synced.status, 200)
  assert.equal(synced.payload.data.sync_pending, false)
  assert.equal(synced.payload.data.active, true)
  assert.equal(sub.hasSyncPending(), false)
  assert.ok(statusCalls >= 2)
})

test('createGeminiCragSubscription.recover() reconciles stale sync-pending and auto-rebinds license_binding_mismatch', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-recover-mismatch-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '44444444444444444444444444444444\n')

  let revision = 1
  const seatMap = new Map()
  const buildH2 = (hostId) => {
    const roster = [...seatMap.values()]
      .sort((a, b) => a.seat - b.seat)
      .map(({ seat, permitSha }) => ({ seat, permit_sha256: permitSha }))
    return {
      entitlement: signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: hostId,
        revision,
        issued_at: now - 60,
        expires_at: now + 86400,
        slot_limit: 5,
        roster,
      }),
      revision,
      slot_limit: 5,
      used_slots: roster.length,
      available_slots: 5 - roster.length,
    }
  }

  let failRedeemOnce = false
  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      revision += 1
      if (failRedeemOnce) {
        failRedeemOnce = false
        throw new Error('simulated network drop after authority commit')
      }
      return new Response(JSON.stringify({ ok: true, data: buildH2(body.host_id) }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }
    if (action === 'status') {
      return new Response(JSON.stringify({ ok: true, data: buildH2(body.host_id) }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }
    if (action === 'bind') {
      const identity = parseCragGeminiMachineCode(body.machine_code)
      const seat = seatMap.size + 1
      const permit = issuePermit(authority, body.machine_code, body.host_id, seat)
      seatMap.set(identity.vm_id, { seat, permitCode: permit.code, permitSha: permit.permit_sha256 })
      revision += 1
      const h2 = buildH2(body.host_id)
      return new Response(
        JSON.stringify({
          ok: true,
          data: { entitlement: h2.entitlement, slot_permit: permit.code, seat },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    throw new Error(`unexpected action: ${action}`)
  }

  const machine = makeMachineCode('gemini-mismatch-1')
  let activatedCode = null
  const callHost = async (op, body) => {
    if (op === 'get') {
      return {
        id: 'gemini-mismatch-1',
        auth_method: 'oauth',
        auth_state: 'authorized',
        payload_mode: 'crag_subscription',
        crag_license: activatedCode
          ? { valid: true, seat: 1, seat_required: true }
          : { valid: false, seat_required: true, code: 'license_binding_mismatch' },
      }
    }
    if (op === 'license-machine-code') return { machine_code: machine.machine_code, vm_id: 'gemini-mismatch-1' }
    if (op === 'license-activate') {
      activatedCode = body.code
      return { valid: true, seat: 1, seat_required: true }
    }
    throw new Error(`unexpected op: ${op}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  // 1. Simulate redeem transport failure leaving sync-pending on disk.
  failRedeemOnce = true
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await assert.rejects(() => sub.redeem(voucher), { code: 'gemini_subscription_authority_unavailable' })
  assert.equal(sub.hasSyncPending(), true)

  // 2. recover() reconciles with authority status, writes entitlement.code, and removes sync-pending.
  const rec = await sub.recover()
  assert.equal(rec.recovered, true)
  assert.equal(sub.hasSyncPending(), false)
  assert.equal(rec.status.active, true)

  // 3. Reconcile auto-rebinds an environment stuck in license_binding_mismatch.
  const res = await sub.reconcileEnvironmentSeats(
    [
      {
        id: 'gemini-mismatch-1',
        auth_method: 'oauth',
        auth_state: 'authorized',
        payload_mode: 'crag_subscription',
        crag_license: { valid: false, seat_required: true, code: 'license_binding_mismatch' },
      },
    ],
    { payloadMode: 'crag_subscription' },
  )
  assert.deepEqual(res.boundIds, ['gemini-mismatch-1'])
  assert.ok(activatedCode?.startsWith('CRAGS1.'))
})

test('createGeminiCragSubscription status({ sync: true }) bootstraps direct-credited entitlement and binds local credential', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-direct-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '55555555555555555555555555555555\n')

  let statusCalls = 0
  let recoverCalls = 0
  let boundCredential = null
  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    const auth = options.headers?.authorization || null
    const h2 = signToken(authority, 'CRAGH2', {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: body.host_id,
      revision: 1,
      issued_at: now - 60,
      expires_at: now + 86400,
      slot_limit: 3,
      roster: [],
    })
    if (action === 'status') {
      statusCalls += 1
      if (boundCredential && auth !== boundCredential) {
        return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
          status: 403,
          headers: { 'content-type': 'application/json' },
        })
      }
      return new Response(
        JSON.stringify({
          ok: true,
          data: { entitlement: h2, revision: 1, slot_limit: 3, used_slots: 0, available_slots: 3 },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    if (action === 'recover') {
      recoverCalls += 1
      assert.ok(auth?.startsWith('Bearer '))
      assert.equal(body.entitlement, h2)
      boundCredential = auth
      return new Response(
        JSON.stringify({
          ok: true,
          data: { entitlement: h2, revision: 1, slot_limit: 3, used_slots: 0, available_slots: 3 },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    throw new Error(`unexpected action: ${action}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  // Fresh host with no local credential or entitlement pulls direct-credited CRAGH2 and binds credential.
  const synced = await sub.status({ sync: true })
  assert.equal(synced.active, true)
  assert.equal(synced.slot_limit, 3)
  assert.equal(statusCalls, 1)
  assert.equal(recoverCalls, 1)
  assert.ok(boundCredential)

  // Subsequent sync uses the bound credential cleanly.
  const again = await sub.status({ sync: true })
  assert.equal(again.active, true)
  assert.equal(statusCalls, 2)
  assert.equal(recoverCalls, 1)
})

test('redeem auto-materializes staged payload via ensure-payload when share/gemini/current is absent', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-ensure-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n')

  const targetPayloadDir = path.join(root, 'share', 'gemini', 'current')
  let ensureCalls = 0
  const callHost = async (op) => {
    if (op === 'ensure-payload') {
      ensureCalls += 1
      const { dir } = seedCragGeminiPayloadDir(path.join(root, 'staged'), authority, { agyDigestOverride: AGY_SHA256 })
      fs.mkdirSync(path.dirname(targetPayloadDir), { recursive: true })
      fs.cpSync(dir, targetPayloadDir, { recursive: true })
      return { version: '0.4.13', payload_state: 'installed', payload_mode: 'crag_subscription' }
    }
    throw new Error(`unexpected host op: ${op}`)
  }

  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    assert.equal(action, 'redeem')
    const body = JSON.parse(options.body)
    assert.equal(body.issuer_public_key_id, authority.issuerId)
    assert.equal(body.payload_key_id, authority.payloadKeyId)
    const h2 = signToken(authority, 'CRAGH2', {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: body.host_id,
      revision: 1,
      issued_at: now - 60,
      expires_at: now + 7 * 86400,
      slot_limit: 10,
      roster: [],
    })
    return new Response(
      JSON.stringify({
        ok: true,
        data: { entitlement: h2, revision: 1, slot_limit: 10, used_slots: 0, available_slots: 10 },
      }),
      { status: 200, headers: { 'content-type': 'application/json' } },
    )
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    publicKeyPem: authority.publicPem,
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  // Before redeem, share/gemini/current does not exist yet (install_on_create).
  assert.equal(fs.existsSync(targetPayloadDir), false)
  const before = await sub.status()
  assert.equal(before.configured, false)

  // Redeem triggers ensure-payload once, materializes current, and succeeds.
  const voucher = `CRAGR1.${'A'.repeat(43)}`
  const redeemed = await sub.redeem(voucher)
  assert.equal(ensureCalls, 1)
  assert.equal(redeemed.configured, true)
  assert.equal(redeemed.active, true)
  assert.equal(redeemed.slot_limit, 10)
  assert.equal(redeemed.available_slots, 10)
})

test('createGeminiCragSubscription supports orders, claimByOrder collision auto-rebuild, migrate, renewalProof, redeem recovery, and panel routes', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-full-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '11223344556677881122334455667788\n')

  const collidedHostId = sha256('crag-gemini-host-v1:11223344556677881122334455667788')
  const fromUuid = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
  const expectedFromHostId = sha256('crag-gemini-host-v1:aaaaaaaabbbbccccddddeeeeeeeeeeee')
  const orderId = crypto.randomUUID()
  const reqUuid = crypto.randomUUID()

  let revision = 0
  let validCredential = null
  let forceForbiddenOnce = false
  const actions = []

  const buildH2 = (hostId, slotLimit = 10) => {
    revision += 1
    const claims = {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision,
      issued_at: now - 60,
      expires_at: now + 30 * 86400,
      slot_limit: slotLimit,
      roster: [],
    }
    return {
      entitlement: signToken(authority, 'CRAGH2', claims),
      expires_at: claims.expires_at,
      slot_limit: slotLimit,
      revision,
      used_slots: 0,
      available_slots: slotLimit,
    }
  }

  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    const auth = options.headers?.authorization || null
    actions.push({ action, body, auth })

    if (action === 'redeem') {
      if (body.host_id === collidedHostId) {
        return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
          status: 403,
          headers: { 'content-type': 'application/json', 'x-request-id': reqUuid },
        })
      }
      if (forceForbiddenOnce) {
        forceForbiddenOnce = false
        return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
          status: 403,
          headers: { 'content-type': 'application/json', 'x-request-id': reqUuid },
        })
      }
      validCredential = auth
      return Response.json({ ok: true, data: buildH2(body.host_id, 20) })
    }
    if (action === 'recover') {
      assert.ok(auth?.startsWith('Bearer '))
      assert.ok(typeof body.entitlement === 'string' && body.entitlement.startsWith('CRAGH2.'))
      validCredential = auth
      return Response.json({ ok: true, data: { recovered: true } })
    }
    if (action === 'claim-by-order') {
      if (body.host_id === collidedHostId) {
        return new Response(JSON.stringify({ ok: false, error: { code: 'auth_forbidden' } }), {
          status: 403,
          headers: { 'content-type': 'application/json', 'x-request-id': reqUuid },
        })
      }
      assert.equal(body.order_id, orderId)
      validCredential = auth
      return Response.json({ ok: true, data: buildH2(body.host_id, 10) })
    }
    if (action === 'orders') {
      return Response.json({
        ok: true,
        data: {
          host_id: body.host_id,
          product: CRAG_GEMINI_PRODUCT,
          orders: [
            {
              order_id: orderId,
              sku: 'gemini-monthly',
              order_kind: 'new',
              payment_method: 'alipay',
              amount_minor: 9900,
              months: 1,
              slot_limit: 10,
              paid_at: now - 100,
              expires_at: now + 30 * 86400,
              status: 'active',
              active: true,
            },
          ],
          vouchers: [],
          total: 1,
          limit: body.limit,
          offset: body.offset,
        },
      })
    }
    if (action === 'migrate') {
      // crag-auth HostMigrateRequest uses #[serde(deny_unknown_fields)] — no host_id field!
      assert.equal('host_id' in body, false)
      assert.equal(body.from_host_id, expectedFromHostId)
      assert.equal(body.proof_order_id, orderId)
      return Response.json({
        ok: true,
        data: {
          from_host_id: body.from_host_id,
          to_host_id: body.to_host_id,
          migrated_vouchers: 1,
          migrated_orders: 1,
          rights: buildH2(body.to_host_id, 10),
        },
      })
    }
    if (action === 'renewal-proof') {
      assert.equal(auth, validCredential)
      return Response.json({ ok: true, data: { proof: 'CRAGRP1.payload.signature' } })
    }
    throw new Error(`unexpected action: ${action}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  const responses = []
  const json = (_res, status, payload) => responses.push({ status, payload })
  const res = { setHeader() {} }
  const panel = createGeminiPanelHandler({
    json,
    readBody: async (req) => req.body,
    proxyPool: () => null,
    cragSubscription: sub,
    callHost: async () => ({}),
    publicBaseUrl: 'https://panel.example.test',
  })
  const makeReq = (method, body = {}, headers = {}) => ({
    method,
    body,
    headers: {
      host: 'panel.example.test',
      origin: 'https://panel.example.test',
      'sec-fetch-site': 'same-origin',
      ...headers,
    },
  })

  // 1. purchaseDeviceId pins host_id
  assert.equal(sub.purchaseDeviceId(), collidedHostId)

  // 2. Redeem on a collided host_id surfaces details.recovery === 'host_id_collision' + request ID
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await panel(makeReq('POST', { redemption_code: voucher }), res, '/api/panel/gemini/crag-subscription/redeem')
  const collisionResp = responses.pop()
  assert.equal(collisionResp.status, 403)
  assert.equal(collisionResp.payload.error.code, 'auth_forbidden')
  assert.equal(collisionResp.payload.error.details.recovery, 'host_id_collision')
  assert.equal(collisionResp.payload.error.details.authority_request_id, reqUuid)

  // 3. Cross-origin POST to claim-by-order is rejected when publicBaseUrl is configured
  await panel(
    makeReq('POST', { order_id: orderId }, { origin: 'https://evil.example.test', 'sec-fetch-site': 'cross-site' }),
    res,
    '/api/panel/gemini/crag-subscription/claim-by-order',
  )
  assert.equal(responses.pop().status, 403)

  // 4. claim-by-order auto-rebuilds host identity once on host_id_collision and activates subscription!
  await panel(makeReq('POST', { order_id: orderId }), res, '/api/panel/gemini/crag-subscription/claim-by-order')
  const claimed = responses.pop()
  assert.equal(claimed.status, 200)
  assert.equal(claimed.payload.data.active, true)
  assert.notEqual(claimed.payload.data.host_id, collidedHostId)
  const rebuiltHostId = claimed.payload.data.host_id

  // 5. Subsequent redeem with stale credential auto-recovers via /recover + retries once!
  forceForbiddenOnce = true
  const stacked = await sub.redeemRenewal(`CRAGR1.${crypto.randomBytes(32).toString('base64url')}`)
  assert.equal(stacked.active, true)
  assert.equal(stacked.slot_limit, 20)
  assert.ok(actions.some((entry) => entry.action === 'recover'))

  // 6. renewalProof succeeds with the recovered credential
  assert.equal(await sub.renewalProof(), 'CRAGRP1.payload.signature')

  // 7. GET /orders returns cloud orders ledger
  await panel(
    { method: 'GET', url: '/api/panel/gemini/crag-subscription/orders?limit=20&offset=0', headers: {} },
    res,
    '/api/panel/gemini/crag-subscription/orders',
  )
  const listed = responses.pop()
  assert.equal(listed.status, 200)
  assert.equal(listed.payload.data.product, CRAG_GEMINI_PRODUCT)
  assert.equal(listed.payload.data.orders.length, 1)
  assert.equal(listed.payload.data.orders[0].order_id, orderId)

  // 8. POST /migrate hashes UUID with crag-gemini-host-v1: and omits stray host_id
  await panel(
    makeReq('POST', { from_host_id: fromUuid, proof: orderId }),
    res,
    '/api/panel/gemini/crag-subscription/migrate',
  )
  const migrated = responses.pop()
  assert.equal(migrated.status, 200)
  assert.equal(migrated.payload.data.from_host_id, expectedFromHostId)
  assert.equal(migrated.payload.data.to_host_id, rebuiltHostId)
  assert.equal(migrated.payload.data.migrated_orders, 1)

  // 9. POST /rebuild-identity rotates host_id and clears local entitlement
  await panel(makeReq('POST', {}), res, '/api/panel/gemini/crag-subscription/rebuild-identity')
  const rotated = responses.pop()
  assert.equal(rotated.status, 200)
  assert.equal(rotated.payload.data.active, false)
  assert.notEqual(rotated.payload.data.host_id, rebuiltHostId)

  // 10. Same-origin CSRF check is enforced even when publicBaseUrl is unset (null)
  const panelNoBase = createGeminiPanelHandler({
    json,
    readBody: async (req) => req.body,
    proxyPool: () => null,
    cragSubscription: sub,
    callHost: async () => ({}),
  })
  await panelNoBase(
    makeReq('POST', {}, { origin: 'https://sibling.example.test', 'sec-fetch-site': 'same-site' }),
    res,
    '/api/panel/gemini/crag-subscription/rebuild-identity',
  )
  const csrfBlocked = responses.pop()
  assert.equal(csrfBlocked.status, 403)
  assert.equal(csrfBlocked.payload.error.code, 'crag_subscription_origin_denied')
})

test('verifyCragGeminiSlotPermit accepts v1 and v2 permits and rejects unsupported versions', () => {
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const hostId = 'd'.repeat(64)
  const vmId = 'gemini-wrap-v2'
  const machine = makeMachineCode(vmId)

  const permitV1 = issuePermit(authority, machine.machine_code, hostId, 1, { version: 1 })
  const permitV2 = issuePermit(authority, machine.machine_code, hostId, 1, { version: 2 })
  const permitV0 = issuePermit(authority, machine.machine_code, hostId, 1, { version: 0 })
  const permitV3 = issuePermit(authority, machine.machine_code, hostId, 1, { version: 3 })
  const permitStr = issuePermit(authority, machine.machine_code, hostId, 1, { version: '2' })

  const makeH2 = (permit) => ({
    version: 2,
    product: CRAG_GEMINI_PRODUCT,
    host_id: hostId,
    revision: 1,
    issued_at: now - 10,
    expires_at: now + 3600,
    slot_limit: 2,
    roster: [{ seat: 1, permit_sha256: permit.permit_sha256 }],
  })

  const v1Ok = verifyCragGeminiSlotPermit(permitV1.code, makeH2(permitV1), authority.publicKey, {
    expectedHostId: hostId,
    expectedVmId: vmId,
    expectedPayloadKeyId: authority.payloadKeyId,
    now,
  })
  assert.equal(v1Ok.permit.version, 1)
  assert.equal(v1Ok.permit.seat, 1)

  const v2Ok = verifyCragGeminiSlotPermit(permitV2.code, makeH2(permitV2), authority.publicKey, {
    expectedHostId: hostId,
    expectedVmId: vmId,
    expectedPayloadKeyId: authority.payloadKeyId,
    now,
  })
  assert.equal(v2Ok.permit.version, 2)
  assert.equal(v2Ok.permit.seat, 1)

  for (const bad of [permitV0, permitV3, permitStr]) {
    assert.throws(
      () =>
        verifyCragGeminiSlotPermit(bad.code, makeH2(bad), authority.publicKey, {
          expectedHostId: hostId,
          expectedVmId: vmId,
          expectedPayloadKeyId: authority.payloadKeyId,
          now,
        }),
      { code: 'license_invalid' },
    )
  }
})

test('bindEnvironment probes craggemini --license-capabilities and sends x-crag-wrap: 2 only when wrap_profiles includes 2', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-wrap-v2-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '55555555555555555555555555555555\n')
  const dataDir = path.join(root, 'data')

  // Unit-check supportsCragGeminiWrapV2 & probeCragGeminiCapabilities fail-safe behavior.
  assert.equal(
    supportsCragGeminiWrapV2({
      product: CRAG_GEMINI_PRODUCT,
      host_subscription: 2,
      entitlement_versions: [1, 2, 3],
      wrap_profiles: [1, 2],
    }),
    true,
  )
  assert.equal(
    supportsCragGeminiWrapV2({ product: CRAG_GEMINI_PRODUCT, host_subscription: 2, entitlement_versions: [1, 2, 3] }),
    false,
  )
  assert.equal(supportsCragGeminiWrapV2({ product: 'crag-v2', wrap_profiles: [1, 2] }), false)
  assert.equal(supportsCragGeminiWrapV2({ product: CRAG_GEMINI_PRODUCT, wrap_profiles: [1, '2'] }), false)
  assert.equal(
    await probeCragGeminiCapabilities('/nonexistent/craggemini', {
      execFileImpl: async () => {
        throw new Error('ENOENT')
      },
    }),
    null,
  )
  assert.deepEqual(
    await probeCragGeminiCapabilities('/opt/craggemini', {
      execFileImpl: async (_bin, args) => {
        assert.deepEqual(args, ['--license-capabilities'])
        return { stdout: JSON.stringify({ product: CRAG_GEMINI_PRODUCT, wrap_profiles: [1, 2] }) }
      },
    }),
    { product: CRAG_GEMINI_PRODUCT, wrap_profiles: [1, 2] },
  )

  const machine = makeMachineCode('gemini-wrap-slot')
  const observedBindHeaders = []
  let capsResponse = { product: CRAG_GEMINI_PRODUCT, host_subscription: 2, entitlement_versions: [1, 2, 3] }
  let conflictOnce = false
  let revision = 1

  const fetchImpl = async (url, opts) => {
    const action = url.split('/').pop()
    const body = JSON.parse(opts.body)
    if (action === 'redeem') {
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision: revision++,
        issued_at: now - 10,
        expires_at: now + 3600,
        slot_limit: 2,
        roster: [],
      })
      return new Response(JSON.stringify({ ok: true, data: { entitlement: ent } }), { status: 200 })
    }
    if (action === 'bind') {
      observedBindHeaders.push({
        wrap: opts.headers['x-crag-wrap'] ?? null,
        reissue: Boolean(body.reissue),
      })
      if (conflictOnce && !body.reissue) {
        conflictOnce = false
        return new Response(JSON.stringify({ ok: false, error: { code: 'payload_key_conflict' } }), { status: 409 })
      }
      const wrapHeader = opts.headers['x-crag-wrap']
      const version = wrapHeader === '2' ? 2 : 1
      const permit = issuePermit(authority, body.machine_code, body.host_id, 1, { version })
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision: revision++,
        issued_at: now - 10,
        expires_at: now + 3600,
        slot_limit: 2,
        roster: [{ seat: 1, permit_sha256: permit.permit_sha256 }],
      })
      return new Response(JSON.stringify({ ok: true, data: { seat: 1, slot_permit: permit.code, entitlement: ent } }), {
        status: 200,
      })
    }
    throw new Error(`unexpected authority action: ${action}`)
  }

  const activatedCodes = []
  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    probeCapabilities: async () => {
      if (capsResponse instanceof Error) throw capsResponse
      return capsResponse
    },
    callHost: async (op, params) => {
      if (op === 'get') return { id: params.id, auth_method: 'oauth', auth_state: 'authorized' }
      if (op === 'license-machine-code') return { machine_code: machine.machine_code }
      if (op === 'license-activate') {
        activatedCodes.push(params.code)
        return { valid: true, seat: 1, status: 'valid' }
      }
      throw new Error(`unexpected host op: ${op}`)
    },
    fetchImpl,
    machineIdFile: machineIdPath,
  })

  await sub.redeem(`CRAGR1.${crypto.randomBytes(32).toString('base64url')}`)

  // 1) Legacy 0.5.x capabilities (no wrap_profiles): omits x-crag-wrap and activates v1 permit.
  await sub.bindEnvironment('gemini-wrap-slot')
  assert.deepEqual(observedBindHeaders.at(-1), { wrap: null, reissue: false })
  assert.equal(JSON.parse(Buffer.from(activatedCodes.at(-1).split('.')[1], 'base64url')).version, 1)

  // 2) Upgraded 0.6.0 capabilities (wrap_profiles: [1, 2]): sends x-crag-wrap: 2 on initial bind and reissue retry, accepts v2 permit.
  capsResponse = {
    product: CRAG_GEMINI_PRODUCT,
    host_subscription: 2,
    entitlement_versions: [1, 2, 3],
    wrap_profiles: [1, 2],
  }
  conflictOnce = true
  await sub.bindEnvironment('gemini-wrap-slot')
  assert.deepEqual(observedBindHeaders.slice(-2), [
    { wrap: '2', reissue: false },
    { wrap: '2', reissue: true },
  ])
  assert.equal(JSON.parse(Buffer.from(activatedCodes.at(-1).split('.')[1], 'base64url')).version, 2)

  // 3) Probe error fails safe to legacy v1 (omits x-crag-wrap header).
  capsResponse = new Error('probe failed')
  await sub.bindEnvironment('gemini-wrap-slot')
  assert.deepEqual(observedBindHeaders.at(-1), { wrap: null, reissue: false })
  assert.equal(JSON.parse(Buffer.from(activatedCodes.at(-1).split('.')[1], 'base64url')).version, 1)

  // 4) license_format_superseded is mapped by checkAdmission and auto-healed by ensureEnvironmentSeat.
  assert.ok(RECOVERABLE_GEMINI_SEAT_CODES.has('license_format_superseded'))
  assert.ok(typeof GEMINI_LICENSE_MESSAGES.license_format_superseded === 'string')
  const supersededEnv = {
    id: 'gemini-wrap-slot',
    auth_method: 'oauth',
    auth_state: 'authorized',
    payload_mode: 'crag_subscription',
    crag_license: { valid: false, seat_required: true, code: 'license_format_superseded' },
  }
  const adm = sub.checkAdmission(supersededEnv, { payloadMode: 'crag_subscription' })
  assert.equal(adm.ok, false)
  assert.equal(adm.status, 403)
  assert.equal(adm.code, 'license_format_superseded')

  capsResponse = { product: CRAG_GEMINI_PRODUCT, wrap_profiles: [1, 2] }
  const healed = await sub.ensureEnvironmentSeat('gemini-wrap-slot', {
    env: supersededEnv,
    payloadMode: 'crag_subscription',
  })
  assert.equal(healed.attempted, true)
  assert.equal(healed.bound, true)
  assert.deepEqual(observedBindHeaders.at(-1), { wrap: '2', reissue: false })
})

test('deferred Gemini seat reclamation persists before delete and flushes via status(sync), bindEnvironment, and reconcileEnvironmentSeats', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-deferred-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '66666666666666666666666666666666\n')
  const dataDir = path.join(root, 'data')
  const deferredFile = path.join(dataDir, 'crag-gemini-subscription', 'private', 'deferred-releases.json')

  let revision = 0
  let authorityDown = false
  const seatMap = new Map()
  const releaseCalls = []
  const slotLimit = 1

  const buildH2 = (hostId) => {
    const roster = [...seatMap.values()]
      .sort((a, b) => a.seat - b.seat)
      .map(({ seat, permitSha }) => ({ seat, permit_sha256: permitSha }))
    const claims = {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision,
      issued_at: now - 60,
      expires_at: now + 86400,
      slot_limit: slotLimit,
      roster,
    }
    return {
      entitlement: signToken(authority, 'CRAGH2', claims),
      expires_at: claims.expires_at,
      slot_limit: claims.slot_limit,
      revision: claims.revision,
      used_slots: roster.length,
      available_slots: slotLimit - roster.length,
      reclaim_supported: true,
    }
  }

  const fetchImpl = async (url, options) => {
    if (authorityDown) {
      return new Response('upstream unavailable', { status: 502 })
    }
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      revision += 1
      return Response.json({ ok: true, data: buildH2(body.host_id) })
    }
    if (action === 'status') {
      return Response.json({ ok: true, data: buildH2(body.host_id) })
    }
    if (action === 'bind') {
      const identity = parseCragGeminiMachineCode(body.machine_code)
      if (!seatMap.has(identity.vm_id)) {
        if (seatMap.size >= slotLimit) {
          return Response.json({ ok: false, error: { code: 'slot_limit_reached' } }, { status: 409 })
        }
        const permit = issuePermit(authority, body.machine_code, body.host_id, 1)
        seatMap.set(identity.vm_id, { seat: 1, permitCode: permit.code, permitSha: permit.permit_sha256 })
        revision += 1
      }
      const entry = seatMap.get(identity.vm_id)
      const h2 = buildH2(body.host_id)
      return Response.json({
        ok: true,
        data: { entitlement: h2.entitlement, slot_permit: entry.permitCode, seat: entry.seat },
      })
    }
    if (action === 'release') {
      releaseCalls.push({ vm_id: body.vm_id, permit_sha256: body.permit_sha256 })
      const entry = seatMap.get(body.vm_id)
      assert.equal(entry?.permitSha, body.permit_sha256)
      seatMap.delete(body.vm_id)
      revision += 1
      return Response.json({ ok: true, data: buildH2(body.host_id) })
    }
    throw new Error(`unexpected authority action: ${action}`)
  }

  const machines = {}
  const activePermits = new Map()
  const environments = new Map()
  const addOAuthEnv = (id) => {
    machines[id] = makeMachineCode(id)
    environments.set(id, {
      id,
      name: id,
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-2.5-pro'],
    })
  }
  addOAuthEnv('gemini-def-1')
  addOAuthEnv('gemini-def-2')
  addOAuthEnv('gemini-def-3')
  addOAuthEnv('gemini-def-4')

  const envLicenseView = (env) => {
    const code = activePermits.get(env.id)
    if (!code) {
      return {
        product: CRAG_GEMINI_PRODUCT,
        status: 'unlicensed',
        valid: false,
        seat_required: true,
        vm_id: env.id,
        code: 'license_required',
      }
    }
    return { product: CRAG_GEMINI_PRODUCT, status: 'valid', valid: true, seat_required: true, vm_id: env.id, seat: 1 }
  }

  const callHost = async (op, body) => {
    if (op === 'list') {
      return {
        payload_state: 'installed',
        payload_mode: 'crag_subscription',
        environments: [...environments.values()].map((env) => ({ ...env, crag_license: envLicenseView(env) })),
      }
    }
    if (op === 'get') {
      const env = environments.get(body.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return { ...env, payload_mode: 'crag_subscription', crag_license: envLicenseView(env) }
    }
    if (op === 'license-machine-code') return { machine_code: machines[body.id].machine_code, vm_id: body.id }
    if (op === 'license-activate') {
      activePermits.set(body.id, body.code)
      return envLicenseView(environments.get(body.id))
    }
    if (op === 'license-release-candidate') {
      const code = activePermits.get(body.id)
      return { permit_sha256: code ? sha256(code) : null }
    }
    if (op === 'license-clear') {
      activePermits.delete(body.id)
      return { cleared: true }
    }
    if (op === 'delete') {
      environments.delete(body.id)
      activePermits.delete(body.id)
      return { deleted: true }
    }
    throw new Error(`unexpected host op: ${op}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      product: CRAG_GEMINI_PRODUCT,
      publicKey: authority.publicKey,
      publicKeyBytes: authority.publicBytes,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  const responses = []
  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => responses.push({ status, payload }),
    readBody: async (req) => req.body,
    proxyPool: () => null,
    cragSubscription: sub,
    callHost,
  })
  const res = { setHeader() {} }

  await sub.redeem(`CRAGR1.${crypto.randomBytes(32).toString('base64url')}`)
  await sub.bindEnvironment('gemini-def-1')
  const permit1Sha = seatMap.get('gemini-def-1').permitSha

  // 1) Authority goes down: manual release (non-delete) still throws without deferring.
  authorityDown = true
  await assert.rejects(() => sub.releaseEnvironment('gemini-def-1'), {
    code: 'gemini_subscription_authority_unavailable',
  })
  assert.equal(fs.existsSync(deferredFile), false)
  // Clear sync-pending left by the manual non-deferred release attempt before testing DELETE.
  fs.rmSync(path.join(sub.publicDir, 'sync-pending'), { force: true })

  // 2) Panel DELETE during Authority outage persists permit_sha256 BEFORE deleting env and succeeds.
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-def-1')
  const del1 = responses.pop()
  assert.equal(del1.status, 200)
  assert.deepEqual(del1.payload.data, { deleted: true, seat_released: false, reclaim_pending: true })
  assert.equal(environments.has('gemini-def-1'), false)
  assert.equal(sub.hasDeferredReleases(), true)
  assert.equal(sub.hasSyncPending(), false)

  const queued1 = JSON.parse(fs.readFileSync(deferredFile, 'utf8'))
  assert.equal(queued1.version, 1)
  assert.equal(queued1.entries.length, 1)
  assert.equal(queued1.entries[0].vm_id, 'gemini-def-1')
  assert.equal(queued1.entries[0].permit_sha256, permit1Sha)
  assert.equal(Number.isSafeInteger(queued1.entries[0].queued_at), true)

  const statusWhileDown = await sub.status()
  assert.equal(statusWhileDown.active, true)
  assert.equal(statusWhileDown.sync_pending, false)
  assert.equal(statusWhileDown.reclaim_pending_count, 1)

  // While Authority is still down, status({ sync: true }) fails without dropping deferred queue.
  await assert.rejects(() => sub.status({ sync: true }), { code: 'gemini_subscription_authority_unavailable' })
  assert.equal(fs.existsSync(deferredFile), true)

  // 3) Authority recovers -> status({ sync: true }) flushes deferred permit, updates entitlement, clears queue.
  authorityDown = false
  const synced = await sub.status({ sync: true })
  assert.equal(synced.used_slots, 0)
  assert.equal(synced.available_slots, 1)
  assert.equal(synced.reclaim_pending_count, 0)
  assert.equal(sub.hasDeferredReleases(), false)
  assert.equal(fs.existsSync(deferredFile), false)
  assert.deepEqual(releaseCalls, [{ vm_id: 'gemini-def-1', permit_sha256: permit1Sha }])

  // 4) Produce -> bindEnvironment reuse path: delete env 2 during outage, recover, bind env 3 reclaims seat 1!
  await sub.bindEnvironment('gemini-def-2')
  const permit2Sha = seatMap.get('gemini-def-2').permitSha
  authorityDown = true
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-def-2')
  assert.equal(responses.pop().payload.data.reclaim_pending, true)
  assert.equal(sub.hasDeferredReleases(), true)

  authorityDown = false
  const bound3 = await sub.bindEnvironment('gemini-def-3')
  assert.equal(bound3.seat, 1)
  assert.equal(bound3.subscription.reclaim_pending_count, 0)
  assert.equal(sub.hasDeferredReleases(), false)
  assert.equal(releaseCalls.at(-1).vm_id, 'gemini-def-2')
  assert.equal(releaseCalls.at(-1).permit_sha256, permit2Sha)

  // 5) Produce -> reconcileEnvironmentSeats path on a 1/1 full host: delete env 3 during outage, recover, reconcile binds env 4!
  const permit3Sha = seatMap.get('gemini-def-3').permitSha
  authorityDown = true
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-def-3')
  assert.equal(responses.pop().payload.data.reclaim_pending, true)
  assert.equal(sub.hasDeferredReleases(), true)

  authorityDown = false
  const env4Snapshot = await callHost('get', { id: 'gemini-def-4' })
  const reconciled = await sub.reconcileEnvironmentSeats([env4Snapshot], { payloadMode: 'crag_subscription' })
  assert.deepEqual(reconciled.boundIds, ['gemini-def-4'])
  assert.equal(sub.hasDeferredReleases(), false)
  assert.equal(releaseCalls.at(-1).vm_id, 'gemini-def-3')
  assert.equal(releaseCalls.at(-1).permit_sha256, permit3Sha)
})

test('deferred Gemini seat reclamation handles package_unready, already-released pruning, non-deferred clean paths, fail-closed persistence, and queue integrity checks', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-deferred-edge-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '77777777777777777777777777777777\n')
  const dataDir = path.join(root, 'data')
  const deferredFile = path.join(dataDir, 'crag-gemini-subscription', 'private', 'deferred-releases.json')

  let packageReady = true
  let revision = 0
  let entitlementVersion = 2
  const seatMap = new Map()
  const releaseCalls = []

  const buildEntitlement = (hostId) => {
    if (entitlementVersion === 1) {
      const claims = {
        version: 1,
        product: CRAG_GEMINI_PRODUCT,
        host_id: hostId,
        revision,
        issued_at: now - 60,
        expires_at: now + 86400,
        slot_limit: 2,
      }
      return { entitlement: signToken(authority, 'CRAGH1', claims), revision, slot_limit: 2, reclaim_supported: false }
    }
    const roster = [...seatMap.values()]
      .sort((a, b) => a.seat - b.seat)
      .map(({ seat, permitSha }) => ({ seat, permit_sha256: permitSha }))
    const claims = {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision,
      issued_at: now - 60,
      expires_at: now + 86400,
      slot_limit: 2,
      roster,
    }
    return {
      entitlement: signToken(authority, 'CRAGH2', claims),
      revision,
      slot_limit: 2,
      used_slots: roster.length,
      available_slots: 2 - roster.length,
      reclaim_supported: true,
    }
  }

  let failReleaseWith502 = false
  const fetchImpl = async (url, options) => {
    const action = url.split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      revision += 1
      return Response.json({ ok: true, data: buildEntitlement(body.host_id) })
    }
    if (action === 'status') {
      return Response.json({ ok: true, data: buildEntitlement(body.host_id) })
    }
    if (action === 'bind') {
      const identity = parseCragGeminiMachineCode(body.machine_code)
      const seat = seatMap.size + 1
      const permit = issuePermit(authority, body.machine_code, body.host_id, seat)
      seatMap.set(identity.vm_id, { seat, permitCode: permit.code, permitSha: permit.permit_sha256 })
      revision += 1
      const h2 = buildEntitlement(body.host_id)
      return Response.json({ ok: true, data: { entitlement: h2.entitlement, slot_permit: permit.code, seat } })
    }
    if (action === 'release') {
      if (failReleaseWith502) return new Response('unavailable', { status: 502 })
      releaseCalls.push({ vm_id: body.vm_id, permit_sha256: body.permit_sha256 })
      seatMap.delete(body.vm_id)
      revision += 1
      return Response.json({ ok: true, data: buildEntitlement(body.host_id) })
    }
    throw new Error(`unexpected authority action: ${action}`)
  }

  const machines = {
    'gemini-pkg-1': makeMachineCode('gemini-pkg-1'),
    'gemini-pruned-1': makeMachineCode('gemini-pruned-1'),
    'gemini-failclosed-1': makeMachineCode('gemini-failclosed-1'),
  }
  const activePermits = new Map()
  const environments = new Map([
    ['gemini-pkg-1', { id: 'gemini-pkg-1', auth_method: 'oauth', auth_state: 'authorized' }],
    ['gemini-pruned-1', { id: 'gemini-pruned-1', auth_method: 'oauth', auth_state: 'authorized' }],
    ['gemini-failclosed-1', { id: 'gemini-failclosed-1', auth_method: 'oauth', auth_state: 'authorized' }],
    ['gemini-unbound-1', { id: 'gemini-unbound-1', auth_method: 'oauth', auth_state: 'authorized' }],
    ['gemini-apikey-1', { id: 'gemini-apikey-1', auth_method: 'api_key', auth_state: 'authorized' }],
  ])

  const callHost = async (op, body) => {
    if (op === 'ensure-payload') {
      if (!packageReady)
        throw Object.assign(new Error('package unready'), { code: 'gemini_subscription_package_unready' })
      return { payload_state: 'installed' }
    }
    if (op === 'get') {
      const env = environments.get(body.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      return env
    }
    if (op === 'license-machine-code') return { machine_code: machines[body.id].machine_code }
    if (op === 'license-activate') {
      activePermits.set(body.id, body.code)
      return { valid: true }
    }
    if (op === 'license-release-candidate') {
      const code = activePermits.get(body.id)
      return { permit_sha256: code ? sha256(code) : null }
    }
    if (op === 'license-clear') {
      activePermits.delete(body.id)
      return { cleared: true }
    }
    if (op === 'delete') {
      environments.delete(body.id)
      activePermits.delete(body.id)
      return { deleted: true }
    }
    throw new Error(`unexpected host op: ${op}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => {
      if (!packageReady) {
        throw Object.assign(new Error('package unready'), { code: 'gemini_subscription_package_unready', status: 409 })
      }
      return {
        product: CRAG_GEMINI_PRODUCT,
        publicKey: authority.publicKey,
        publicKeyBytes: authority.publicBytes,
        issuerId: authority.issuerId,
        payloadKeyId: authority.payloadKeyId,
      }
    },
    callHost,
    fetchImpl,
    origin: 'http://127.0.0.1:18790',
    machineIdFile: machineIdPath,
  })

  const responses = []
  const panel = createGeminiPanelHandler({
    json: (_res, status, payload) => responses.push({ status, payload }),
    readBody: async (req) => req.body,
    proxyPool: () => null,
    cragSubscription: sub,
    callHost,
  })
  const res = { setHeader() {} }

  await sub.redeem(`CRAGR1.${crypto.randomBytes(32).toString('base64url')}`)
  const hostId = (await sub.status()).host_id
  await sub.bindEnvironment('gemini-pkg-1')
  const pkgPermitSha = seatMap.get('gemini-pkg-1').permitSha

  // 1) package_unready during DELETE still persists permit_sha256 and does NOT drop while unready.
  packageReady = false
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-pkg-1')
  assert.deepEqual(responses.pop().payload.data, { deleted: true, seat_released: false, reclaim_pending: true })
  assert.equal(environments.has('gemini-pkg-1'), false)
  assert.equal((await sub.status()).configured, false)
  assert.equal((await sub.status()).reclaim_pending_count, 1)
  const unreadyRec = await sub.recover()
  assert.equal(unreadyRec.recovered, false)
  assert.equal(unreadyRec.pending, true)
  assert.equal(fs.existsSync(deferredFile), true)

  // Once package recovers, recover() flushes the queued permit!
  packageReady = true
  const readyRec = await sub.recover()
  assert.equal(readyRec.recovered, true)
  assert.equal(readyRec.released_count, 1)
  assert.equal(readyRec.status.reclaim_pending_count, 0)
  assert.equal(readyRec.status.available_slots, 2)
  assert.equal(fs.existsSync(deferredFile), false)
  assert.deepEqual(releaseCalls, [{ vm_id: 'gemini-pkg-1', permit_sha256: pkgPermitSha }])

  // 2) Already-released permit_sha256 (removed remotely before flush) gets pruned without calling /release.
  await sub.bindEnvironment('gemini-pruned-1')
  failReleaseWith502 = true
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-pruned-1')
  assert.equal(responses.pop().payload.data.reclaim_pending, true)
  // Simulate Authority already having removed the seat in an earlier lost response.
  seatMap.delete('gemini-pruned-1')
  revision += 1
  failReleaseWith502 = false
  const callsBeforePrune = releaseCalls.length
  const prunedStatus = await sub.status({ sync: true })
  assert.equal(prunedStatus.reclaim_pending_count, 0)
  assert.equal(fs.existsSync(deferredFile), false)
  assert.equal(releaseCalls.length, callsBeforePrune)

  // 3) Clean non-deferred cases: api_key and unbound OAuth env never set reclaim_pending or write queue.
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-apikey-1')
  assert.deepEqual(responses.pop().payload.data, { deleted: true, seat_released: false })
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-unbound-1')
  assert.deepEqual(responses.pop().payload.data, { deleted: true, seat_released: false })
  assert.equal(fs.existsSync(deferredFile), false)

  // 4) Fail-closed persistence & single-rule-violation integrity counterexamples for deferred-releases.json.
  await sub.bindEnvironment('gemini-failclosed-1')
  const failPermitSha = seatMap.get('gemini-failclosed-1').permitSha
  const validEntry = { vm_id: 'gemini-other', permit_sha256: 'a'.repeat(64), queued_at: now }
  const counterexamples = [
    ['invalid_json', '{not-json'],
    ['bad_version', JSON.stringify({ version: 2, host_id: hostId, entries: [validEntry] })],
    ['extra_top_key', JSON.stringify({ version: 1, host_id: hostId, entries: [validEntry], extra: 1 })],
    ['wrong_host_id', JSON.stringify({ version: 1, host_id: 'b'.repeat(64), entries: [validEntry] })],
    ['non_array_entries', JSON.stringify({ version: 1, host_id: hostId, entries: {} })],
    ['extra_entry_key', JSON.stringify({ version: 1, host_id: hostId, entries: [{ ...validEntry, extra: 1 }] })],
    ['invalid_vm_id', JSON.stringify({ version: 1, host_id: hostId, entries: [{ ...validEntry, vm_id: ' bad ' }] })],
    [
      'invalid_permit_sha',
      JSON.stringify({ version: 1, host_id: hostId, entries: [{ ...validEntry, permit_sha256: 'zz' }] }),
    ],
    [
      'negative_queued_at',
      JSON.stringify({ version: 1, host_id: hostId, entries: [{ ...validEntry, queued_at: -1 }] }),
    ],
    ['duplicate_permit', JSON.stringify({ version: 1, host_id: hostId, entries: [validEntry, validEntry] })],
    [
      'conflicting_vm_id',
      JSON.stringify({
        version: 1,
        host_id: hostId,
        entries: [{ vm_id: 'other-env', permit_sha256: failPermitSha, queued_at: now }],
      }),
    ],
  ]

  failReleaseWith502 = true
  for (const [label, payload] of counterexamples) {
    fs.writeFileSync(deferredFile, payload, { mode: 0o600 })
    await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-failclosed-1')
    const failResp = responses.pop()
    assert.equal(failResp.status, 409, `expected fail-closed 409 for ${label}`)
    assert.equal(
      failResp.payload.error.code,
      'gemini_subscription_invalid_reclaim',
      `expected invalid_reclaim for ${label}`,
    )
    assert.equal(environments.has('gemini-failclosed-1'), true, `host env must survive fail-closed persist (${label})`)
  }

  // Also verify non-regular file (directory at deferredFile path) fails closed and preserves host env.
  fs.rmSync(deferredFile, { force: true })
  fs.mkdirSync(deferredFile)
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-failclosed-1')
  const dirFailResp = responses.pop()
  assert.notEqual(dirFailResp.status, 200)
  assert.equal(environments.has('gemini-failclosed-1'), true)
  fs.rmSync(deferredFile, { recursive: true, force: true })

  // 5) v1 entitlement when package is ready: clears local without setting reclaim_pending or queueing.
  failReleaseWith502 = false
  entitlementVersion = 1
  revision += 1
  const v1Ent = buildEntitlement(hostId)
  fs.writeFileSync(path.join(sub.publicDir, 'entitlement.code'), `${v1Ent.entitlement}\n`)
  await panel({ method: 'DELETE' }, res, '/api/panel/gemini/environments/gemini-failclosed-1')
  assert.deepEqual(responses.pop().payload.data, { deleted: true, seat_released: false })
  assert.equal(environments.has('gemini-failclosed-1'), false)
  assert.equal(fs.existsSync(deferredFile), false)
})

test('createGeminiCragSubscription.orders bootstraps placeholder direct-credit credential before fetching orders', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-orders-boot-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '44444444444444444444444444444444\n')

  let boundBearer = null
  const seenActions = []
  const fetchImpl = async (url, options) => {
    const action = String(url).split('/').pop()
    seenActions.push(action)
    const body = JSON.parse(options.body)
    const authHeader = options.headers?.authorization || ''
    if (action === 'status') {
      const ent = signToken(authority, 'CRAGH2', {
        version: 2,
        product: CRAG_GEMINI_PRODUCT,
        host_id: body.host_id,
        revision: 1,
        issued_at: now - 5,
        expires_at: now + 30 * 86400,
        slot_limit: 2,
        roster: [],
      })
      return {
        ok: true,
        status: 200,
        headers: new Map([['x-request-id', 'req-boot-status']]),
        async json() {
          return { ok: true, data: { entitlement: ent, slot_limit: 2, expires_at: now + 30 * 86400 } }
        },
      }
    }
    if (action === 'recover') {
      boundBearer = authHeader
      return {
        ok: true,
        status: 200,
        headers: new Map([['x-request-id', 'req-boot-recover']]),
        async json() {
          return { ok: true, data: { recovered: true } }
        },
      }
    }
    if (action === 'orders') {
      if (!boundBearer || authHeader !== boundBearer) {
        return {
          ok: false,
          status: 403,
          headers: new Map([['x-request-id', 'req-boot-403']]),
          async json() {
            return { ok: false, error: { code: 'auth_forbidden', message: 'Forbidden' } }
          },
        }
      }
      return {
        ok: true,
        status: 200,
        headers: new Map([['x-request-id', 'req-boot-orders']]),
        async json() {
          return {
            ok: true,
            data: {
              host_id: body.host_id,
              product: CRAG_GEMINI_PRODUCT,
              orders: [{ order_id: 'ord-direct-1', amount_minor: 2000 }],
              vouchers: [],
              total: 1,
              limit: 50,
              offset: 0,
            },
          }
        },
      }
    }
    throw new Error(`unexpected action: ${action}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir: path.join(root, 'data'),
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    machineIdFile: machineIdPath,
  })

  const res = await sub.orders()
  assert.equal(res.orders.length, 1)
  assert.equal(res.orders[0].order_id, 'ord-direct-1')
  assert.deepEqual(seenActions, ['status', 'recover', 'orders'])
})

test('createGeminiCragSubscription retries transient 503 once, supports known_revision fallback, and backs off expired probes with 1st-failure grace', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-crag-backoff-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const authority = makeAuthority()
  const now = Math.floor(Date.now() / 1000)
  const machineIdPath = path.join(root, 'machine-id')
  fs.writeFileSync(machineIdPath, '66666666666666666666666666666666\n')
  const dataDir = path.join(root, 'data')

  const statusBodies = []
  let statusMode = 'ok'
  let failOnce503 = false
  let remoteRevision = 1
  let remoteExpiresAt = now - 60

  const makeEnt = (hostId) =>
    signToken(authority, 'CRAGH2', {
      version: 2,
      product: CRAG_GEMINI_PRODUCT,
      host_id: hostId,
      revision: remoteRevision,
      issued_at: now - 3600,
      expires_at: remoteExpiresAt,
      slot_limit: 5,
      roster: [],
    })

  const fetchImpl = async (url, options) => {
    const action = String(url).split('/').pop()
    const body = JSON.parse(options.body)
    if (action === 'redeem') {
      return {
        ok: true,
        status: 200,
        headers: new Map(),
        async json() {
          return {
            ok: true,
            data: { entitlement: makeEnt(body.host_id), slot_limit: 5, used_slots: 0, available_slots: 5 },
          }
        },
      }
    }
    if (action === 'status') {
      statusBodies.push(body)
      if (failOnce503) {
        failOnce503 = false
        return {
          ok: false,
          status: 503,
          headers: new Map([['retry-after', '0']]),
          async json() {
            throw new Error('503 upstream')
          },
        }
      }
      if (statusMode === 'fail') {
        return {
          ok: false,
          status: 503,
          headers: new Map(),
          async json() {
            throw new Error('503 outage')
          },
        }
      }
      if (statusMode === 'reject-kr' && body.known_revision !== undefined) {
        return {
          ok: false,
          status: 400,
          headers: new Map(),
          async json() {
            return { ok: false, error: { code: 'invalid_request' } }
          },
        }
      }
      if (body.known_revision === remoteRevision && statusMode === 'unchanged') {
        return {
          ok: true,
          status: 200,
          headers: new Map(),
          async json() {
            return {
              ok: true,
              data: { unchanged: true, revision: remoteRevision, expires_at: remoteExpiresAt, slot_limit: 5 },
            }
          },
        }
      }
      return {
        ok: true,
        status: 200,
        headers: new Map(),
        async json() {
          return {
            ok: true,
            data: { entitlement: makeEnt(body.host_id), slot_limit: 5, used_slots: 0, available_slots: 5 },
          }
        },
      }
    }
    throw new Error(`unexpected action ${action}`)
  }

  const sub = createGeminiCragSubscription({
    projectRoot: root,
    dataDir,
    resolveAuthority: () => ({
      publicKey: authority.publicKey,
      issuerId: authority.issuerId,
      payloadKeyId: authority.payloadKeyId,
    }),
    callHost: async () => ({}),
    fetchImpl,
    machineIdFile: machineIdPath,
    transientRetryDelayMs: 5,
    expiryBackoffMs: [35, 110, 220],
    expiryJitterRatio: 0,
  })
  const voucher = `CRAGR1.${crypto.randomBytes(32).toString('base64url')}`
  await sub.redeem(voucher)

  // 1. status({ sync: true }) retries once on 503 and succeeds on 2nd chance.
  failOnce503 = true
  const synced = await sub.status({ sync: true })
  assert.equal(synced.revision, 1)
  assert.equal(statusBodies.length, 2)

  // 2. Expired background probe uses known_revision and backs off with 1st-failure grace.
  statusBodies.length = 0
  statusMode = 'fail'
  await assert.rejects(() => sub.refreshExpiredEntitlement(), { code: 'gemini_subscription_authority_unavailable' })
  assert.equal(statusBodies.length, 1)
  assert.equal(statusBodies[0].known_revision, 1)

  // Within 35ms grace window -> suppressed.
  await sub.refreshExpiredEntitlement()
  assert.equal(statusBodies.length, 1)

  // After 45ms -> 2nd failure escalates to 110ms.
  await new Promise((r) => setTimeout(r, 45))
  await assert.rejects(() => sub.refreshExpiredEntitlement(), { code: 'gemini_subscription_authority_unavailable' })
  assert.equal(statusBodies.length, 2)

  // After 45ms (< 110ms) -> suppressed.
  await new Promise((r) => setTimeout(r, 45))
  await sub.refreshExpiredEntitlement()
  assert.equal(statusBodies.length, 2)

  // 3. After > 110ms, old Authority rejecting known_revision with 400 degrades cleanly and refreshes renewal.
  statusBodies.length = 0
  statusMode = 'reject-kr'
  remoteRevision = 2
  remoteExpiresAt = now + 86400
  await new Promise((r) => setTimeout(r, 80))
  const refreshed = await sub.refreshExpiredEntitlement()
  assert.equal(refreshed.refreshed, true)
  assert.equal(refreshed.status.active, true)
  assert.equal(refreshed.status.revision, 2)
  assert.equal(statusBodies.length, 2)
  assert.equal(statusBodies[0].known_revision, 1)
  assert.equal(statusBodies[1].known_revision, undefined)
})
