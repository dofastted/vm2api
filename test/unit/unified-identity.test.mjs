import '../fixtures/kin-computer-test-env.mjs'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { ensureComputerDir } from '../../src/lib/identity/slot-computer.mjs'
import {
  buildComputerSeed,
  createUnifiedComputerIdentity,
  DEFAULT_UNIFIED_PLATFORM,
  deriveDeviceIdentifiers,
  FALLBACK_US_GEOS,
  readComputerProfile,
  resolveGeoProfile,
  sanitizeComputerProfileForApi,
  syncUnifiedIdentityNetwork,
  toPosixLocale,
  writeAgyInstallationIds,
} from '../../src/lib/identity/unified-identity.mjs'

const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
const HEX_64_RE = /^[0-9a-f]{64}$/
const HEX_32_RE = /^[0-9a-f]{32}$/
const MAC_RE = /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/

function findRealKinComputerBin() {
  const candidates = [
    process.env.REAL_KIN_COMPUTER_BIN,
    path.resolve(process.cwd(), 'bin', 'kin-computer'),
    '/mnt/x/vm2api/bin/kin-computer',
  ].filter(Boolean)
  for (const candidate of candidates) {
    try {
      const st = fs.statSync(candidate)
      if (st.isFile() && st.size > 100_000) return candidate
    } catch {}
  }
  return null
}

function withKinComputerBin(binPath, fn) {
  const prev = process.env.KIN_COMPUTER_BIN
  process.env.KIN_COMPUTER_BIN = binPath
  try {
    return fn()
  } finally {
    if (prev == null) delete process.env.KIN_COMPUTER_BIN
    else process.env.KIN_COMPUTER_BIN = prev
  }
}

test('resolveGeoProfile enforces explicitGeo > proxyGeo > 3-region US fallback', () => {
  const explicit = resolveGeoProfile({
    explicitGeo: {
      country: 'United States',
      iso3166: 'US',
      region: 'New York',
      city: 'New York',
      timezone: 'America/New_York',
    },
    proxyGeo: {
      country: 'Japan',
      country_code: 'JP',
      region: 'Tokyo',
      city: 'Tokyo',
      timezone: 'Asia/Tokyo',
    },
  })
  assert.equal(explicit.source, 'explicit')
  assert.equal(explicit.iso3166, 'US')
  assert.equal(explicit.region_code, 'NY')
  assert.equal(explicit.timezone, 'America/New_York')
  assert.equal(explicit.locale, 'en-US')

  const measured = resolveGeoProfile({
    proxyGeo: {
      ip: '203.0.113.55',
      country: 'Japan',
      country_code: 'JP',
      region: 'Tokyo',
      city: 'Tokyo',
      timezone: 'Asia/Tokyo',
    },
  })
  assert.equal(measured.source, 'proxy_geo')
  assert.equal(measured.iso3166, 'JP')
  assert.equal(measured.timezone, 'Asia/Tokyo')
  assert.equal(measured.locale, 'ja-JP')
  assert.equal(toPosixLocale(measured.locale), 'ja_JP.UTF-8')

  // Failed proxy geo lookup falls back cleanly to NY / LA / OR
  const fromFailedProxy = resolveGeoProfile({
    proxyGeo: { ip: null, country: null, error: 'geo_lookup_failed' },
    randomFn: () => 0.5,
  })
  assert.equal(fromFailedProxy.source, 'fallback_random')
  assert.equal(fromFailedProxy.city, 'Los Angeles')
  assert.equal(fromFailedProxy.region_code, 'CA')
  assert.equal(fromFailedProxy.timezone, 'America/Los_Angeles')

  // Explicit randomFn sweeps all 3 fallback geos
  assert.equal(resolveGeoProfile({ randomFn: () => 0.0 }).city, 'New York')
  assert.equal(resolveGeoProfile({ randomFn: () => 0.4 }).city, 'Los Angeles')
  assert.equal(resolveGeoProfile({ randomFn: () => 0.9 }).city, 'Portland')

  // True random draws strictly land in NY / LA / OR
  const allowedCities = new Set(FALLBACK_US_GEOS.map((g) => g.city))
  const seen = new Set()
  for (let i = 0; i < 60; i++) {
    const g = resolveGeoProfile({})
    assert.equal(g.source, 'fallback_random')
    assert.equal(g.iso3166, 'US')
    assert.equal(g.locale, 'en-US')
    assert.equal(allowedCities.has(g.city), true)
    seen.add(g.city)
  }
  assert.equal(seen.size >= 2, true, 'random fallback should distribute across US regions')

  // Invalid timezone in proxyGeo falls back to a valid IANA zone
  const badTz = resolveGeoProfile({
    proxyGeo: { country: 'United States', country_code: 'US', region: 'New York', timezone: 'Not/A_Zone' },
  })
  assert.equal(badTz.source, 'proxy_geo')
  assert.equal(badTz.timezone, 'America/New_York')
})

test('buildComputerSeed and deriveDeviceIdentifiers are deterministic and isolated', () => {
  assert.equal(buildComputerSeed('gem-1', '198.51.100.10', 1), 'gem-1:198.51.100.10:v1')
  assert.equal(buildComputerSeed('gem-1', null, 1), 'gem-1:noip:v1')
  assert.equal(buildComputerSeed('gem-1', '198.51.100.10', 2), 'gem-1:198.51.100.10:v2')

  const sampleIdent = {
    uuid: 'b39835bd-0c23-4dab-80d6-cf3acee23f20',
    hostname: 'nuc12wshi5-ce7f68',
    machine_id: 'ce7f6831cfb9c49da065bb5064e3428f',
    source_profile: 'Mini Pc/Intel/NUC/NUC12WSHi5/NUC12WSHi5',
    os_release: { name: 'Microsoft Windows 11 Pro', version_id: '23H2', version_codename: '22631' },
    hardware: {
      hardware_uuid: 'b39835bd-0c23-4dab-80d6-cf3acee23f20',
      en0_mac: '00:1b:21:86:b5:94',
      serial_number_12: 'BTNU23506XZNBZ',
      mlb_serial_17: 'GENU2350EVPBDF',
      sys_vendor: 'Intel(R) Client Systems',
      model_identifier: 'NUC12WSHi5',
      cpu_brand: '12th Gen Intel(R) Core(TM) i5-1240P',
    },
  }

  const a1 = deriveDeviceIdentifiers({ seedId: 'gem-1:198.51.100.10:v1', identityJson: sampleIdent })
  const a2 = deriveDeviceIdentifiers({ seedId: 'gem-1:198.51.100.10:v1', identityJson: sampleIdent })
  const b = deriveDeviceIdentifiers({ seedId: 'gem-2:198.51.100.10:v1', identityJson: sampleIdent })

  assert.deepEqual(a1, a2)
  assert.match(a1.installation_id, UUID_V4_RE)
  assert.equal(a1.clearcut_device_id, a1.installation_id)
  assert.match(a1.device_fingerprint, HEX_64_RE)
  assert.match(a1.machine_id, HEX_32_RE)
  assert.match(a1.mac_address, MAC_RE)
  assert.notEqual(a1.installation_id, a1.hardware_uuid)
  assert.notEqual(a1.installation_id, b.installation_id)
})

test('createUnifiedComputerIdentity, Strategy 2A network sync, and fingerprintRev reset (stub)', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'unified-id-stub-'))
  try {
    const dirA1 = path.join(root, 'env-a-1')
    const dirA2 = path.join(root, 'env-a-2')
    const dirB = path.join(root, 'env-b')

    const resA1 = createUnifiedComputerIdentity({
      projectRoot: root,
      envId: 'gem-alpha',
      outDir: dirA1,
      boundIp: '198.51.100.10',
      proxyGeo: {
        ip: '198.51.100.10',
        country: 'United States',
        country_code: 'US',
        region: 'New York',
        city: 'New York',
        timezone: 'America/New_York',
      },
      account: {
        principal_email: 'alice@example.com',
        oauth_client_id: 'client-123.apps.googleusercontent.com',
        tos_accepted: true,
        is_gcp_tos: false,
        firebase_id_token: 'secret-raw-jwt-must-never-persist',
      },
    })

    const resA2 = createUnifiedComputerIdentity({
      projectRoot: root,
      envId: 'gem-alpha',
      outDir: dirA2,
      boundIp: '198.51.100.10',
      proxyGeo: {
        ip: '198.51.100.10',
        country: 'United States',
        country_code: 'US',
        region: 'New York',
        city: 'New York',
        timezone: 'America/New_York',
      },
    })

    const resB = createUnifiedComputerIdentity({
      projectRoot: root,
      envId: 'gem-beta',
      outDir: dirB,
      boundIp: '198.51.100.11',
      fallbackSeed: 'gem-beta',
    })

    assert.equal(resA1.profile.schema_version, 1)
    assert.equal(resA1.profile.platform, DEFAULT_UNIFIED_PLATFORM)
    assert.equal(resA1.profile.egress.use_client_ip_as_quota_user, true)
    assert.equal(resA1.profile.egress.block_in_embargoed_countries, false)
    assert.equal(resA1.profile.telemetry.enabled, true)
    assert.equal(resA1.profile.telemetry.clearcut_per_device_sampling, true)
    assert.equal(resA1.profile.account.has_firebase_id_token, true)
    assert.equal('firebase_id_token' in resA1.profile.account, false)
    assert.match(resA1.profile.device.installation_id, UUID_V4_RE)
    assert.equal(resA1.profile.device.clearcut_device_id, resA1.profile.device.installation_id)

    // Determinism for same (envId, boundIp, rev)
    assert.deepEqual(resA1.profile.device, resA2.profile.device)

    // Complete isolation between different accounts
    assert.notEqual(resA1.profile.device.hardware_uuid, resB.profile.device.hardware_uuid)
    assert.notEqual(resA1.profile.device.mac_address, resB.profile.device.mac_address)
    assert.notEqual(resA1.profile.device.machine_id, resB.profile.device.machine_id)
    assert.notEqual(resA1.profile.device.hostname, resB.profile.device.hostname)
    assert.notEqual(resA1.profile.device.device_fingerprint, resB.profile.device.device_fingerprint)
    assert.notEqual(resA1.profile.device.installation_id, resB.profile.device.installation_id)

    // Persisted computer-profile.json matches returned profile
    const onDisk = readComputerProfile(dirA1)
    assert.deepEqual(onDisk, resA1.profile)
    assert.equal(resA1.systemFiles.hostname, resA1.profile.device.hostname)
    assert.equal(resA1.systemFiles.machine_id, resA1.profile.device.machine_id)
    assert.equal(resA1.systemFiles.timezone, 'America/New_York')
    assert.equal(resA1.systemFiles.locale, 'en_US.UTF-8')
    assert.equal(typeof resA1.systemFiles.dmi, 'object')
    assert.equal(typeof resA1.systemFiles.hardware, 'object')

    // Strategy 2A IP rotation: IP/Geo/TZ change, hardware & installation_id strictly preserved
    const beforeDevice = { ...resA1.profile.device }
    const synced = syncUnifiedIdentityNetwork({
      computerDir: dirA1,
      requestIp: '203.0.113.77',
      proxyGeo: {
        ip: '203.0.113.77',
        country: 'United States',
        country_code: 'US',
        region: 'Oregon',
        city: 'Portland',
        timezone: 'America/Los_Angeles',
      },
    })
    assert.equal(synced.profile.egress.bound_ip, '198.51.100.10')
    assert.equal(synced.profile.egress.request_ip_address, '203.0.113.77')
    assert.equal(synced.profile.egress.geo.city, 'Portland')
    assert.equal(synced.profile.egress.geo.region_code, 'OR')
    assert.equal(synced.profile.egress.geo.timezone, 'America/Los_Angeles')
    assert.equal(synced.profile.device.timezone, 'America/Los_Angeles')
    assert.equal(synced.profile.device.hardware_uuid, beforeDevice.hardware_uuid)
    assert.equal(synced.profile.device.mac_address, beforeDevice.mac_address)
    assert.equal(synced.profile.device.machine_id, beforeDevice.machine_id)
    assert.equal(synced.profile.device.hostname, beforeDevice.hostname)
    assert.equal(synced.profile.device.hardware_identifier, beforeDevice.hardware_identifier)
    assert.equal(synced.profile.device.device_fingerprint, beforeDevice.device_fingerprint)
    assert.equal(synced.profile.device.installation_id, beforeDevice.installation_id)
    assert.equal(synced.profile.device.clearcut_device_id, beforeDevice.clearcut_device_id)
    assert.equal(fs.readFileSync(path.join(dirA1, 'system', 'etc', 'timezone'), 'utf8').trim(), 'America/Los_Angeles')

    // Explicit reset (fingerprintRev + 1) in the same outDir regenerates all hardware + installation_id
    const reset = createUnifiedComputerIdentity({
      projectRoot: root,
      envId: 'gem-alpha',
      outDir: dirA1,
      boundIp: '198.51.100.10',
      requestIp: '203.0.113.77',
      fingerprintRev: 2,
      proxyGeo: {
        ip: '203.0.113.77',
        country: 'United States',
        country_code: 'US',
        region: 'Oregon',
        city: 'Portland',
        timezone: 'America/Los_Angeles',
      },
    })
    assert.equal(reset.created, true)
    assert.equal(reset.profile.fingerprint_rev, 2)
    assert.notEqual(reset.profile.device.hardware_uuid, beforeDevice.hardware_uuid)
    assert.notEqual(reset.profile.device.mac_address, beforeDevice.mac_address)
    assert.notEqual(reset.profile.device.machine_id, beforeDevice.machine_id)
    assert.notEqual(reset.profile.device.hostname, beforeDevice.hostname)
    assert.notEqual(reset.profile.device.hardware_identifier, beforeDevice.hardware_identifier)
    assert.notEqual(reset.profile.device.device_fingerprint, beforeDevice.device_fingerprint)
    assert.notEqual(reset.profile.device.installation_id, beforeDevice.installation_id)

    // API sanitization strips any raw secret fields
    const dirty = {
      ...reset.profile,
      account: {
        ...reset.profile.account,
        firebase_id_token: 'raw-firebase-jwt',
        access_token: 'raw-access',
        refresh_token: 'raw-refresh',
      },
      secret_blob: 'do-not-leak',
    }
    const safe = sanitizeComputerProfileForApi(dirty)
    const serialized = JSON.stringify(safe)
    assert.equal(serialized.includes('raw-firebase-jwt'), false)
    assert.equal(serialized.includes('raw-access'), false)
    assert.equal(serialized.includes('raw-refresh'), false)
    assert.equal(serialized.includes('do-not-leak'), false)
    assert.equal(safe.platform, 'windows')
    assert.equal(safe.fingerprint_rev, 2)
    assert.equal(safe.device.installation_id, reset.profile.device.installation_id)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('writeAgyInstallationIds writes both CLI and IDE installation_id files with 0600 mode', () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'agy-install-id-'))
  try {
    const id = '11111111-2222-4333-8444-555555555555'
    const out = writeAgyInstallationIds(home, id.toUpperCase())
    assert.equal(out.installationId, id)
    assert.equal(fs.readFileSync(out.cliPath, 'utf8'), id)
    assert.equal(fs.readFileSync(out.idePath, 'utf8'), id)
    if (process.platform !== 'win32') {
      assert.equal(fs.statSync(out.cliPath).mode & 0o777, 0o600)
      assert.equal(fs.statSync(out.idePath).mode & 0o777, 0o600)
    }
    assert.throws(() => writeAgyInstallationIds(home, 'not-a-uuid'))
  } finally {
    fs.rmSync(home, { recursive: true, force: true })
  }
})

test('ensureComputerDir and createUnifiedComputerIdentity with real native bin/kin-computer', (t) => {
  const realBin = findRealKinComputerBin()
  if (!realBin || process.platform === 'win32') {
    t.skip('real Linux bin/kin-computer binary not present in this environment')
    return
  }
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'unified-id-real-'))
  try {
    withKinComputerBin(realBin, () => {
      const standaloneDir = path.join(root, 'standalone-win')
      const comp = ensureComputerDir({
        projectRoot: root,
        seedId: 'standalone-seed:1.1.1.1:v1',
        outDir: standaloneDir,
        runtime: 'docker',
        os: 'windows',
        tz: 'America/New_York',
        locale: 'en_US.UTF-8',
      })
      assert.equal(comp.created, true)
      assert.match(comp.mac, MAC_RE)
      assert.equal(comp.os_release?.id, 'windows')

      const env1a = createUnifiedComputerIdentity({
        projectRoot: root,
        envId: 'gemini-real-1',
        outDir: path.join(root, 'env-1a'),
        boundIp: '198.51.100.42',
        proxyGeo: {
          ip: '198.51.100.42',
          country: 'United States',
          country_code: 'US',
          region: 'California',
          city: 'Los Angeles',
          timezone: 'America/Los_Angeles',
        },
      })
      const env1b = createUnifiedComputerIdentity({
        projectRoot: root,
        envId: 'gemini-real-1',
        outDir: path.join(root, 'env-1b'),
        boundIp: '198.51.100.42',
        proxyGeo: {
          ip: '198.51.100.42',
          country: 'United States',
          country_code: 'US',
          region: 'California',
          city: 'Los Angeles',
          timezone: 'America/Los_Angeles',
        },
      })
      const env2 = createUnifiedComputerIdentity({
        projectRoot: root,
        envId: 'gemini-real-2',
        outDir: path.join(root, 'env-2'),
        boundIp: '198.51.100.43',
      })

      assert.equal(env1a.profile.platform, 'windows')
      assert.match(env1a.profile.device.os_name, /Windows/i)
      assert.ok(env1a.profile.device.source_profile.length > 0)
      assert.ok(Object.keys(env1a.systemFiles.dmi).length >= 10)
      assert.ok(Object.keys(env1a.systemFiles.hardware).length >= 5)
      assert.deepEqual(env1a.profile.device, env1b.profile.device)
      assert.notEqual(env1a.profile.device.hardware_uuid, env2.profile.device.hardware_uuid)
      assert.notEqual(env1a.profile.device.mac_address, env2.profile.device.mac_address)
      assert.notEqual(env1a.profile.device.installation_id, env2.profile.device.installation_id)

      // Reset rev=2 in same directory produces completely fresh native Windows machine
      const env1Rev2 = createUnifiedComputerIdentity({
        projectRoot: root,
        envId: 'gemini-real-1',
        outDir: path.join(root, 'env-1a'),
        boundIp: '198.51.100.42',
        fingerprintRev: 2,
        proxyGeo: {
          ip: '198.51.100.42',
          country: 'United States',
          country_code: 'US',
          region: 'California',
          city: 'Los Angeles',
          timezone: 'America/Los_Angeles',
        },
      })
      assert.equal(env1Rev2.created, true)
      assert.notEqual(env1Rev2.profile.device.hardware_uuid, env1a.profile.device.hardware_uuid)
      assert.notEqual(env1Rev2.profile.device.mac_address, env1a.profile.device.mac_address)
      assert.notEqual(env1Rev2.profile.device.installation_id, env1a.profile.device.installation_id)
      assert.notEqual(env1Rev2.profile.device.device_fingerprint, env1a.profile.device.device_fingerprint)
    })
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
