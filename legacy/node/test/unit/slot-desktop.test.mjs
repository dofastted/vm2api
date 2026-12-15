import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { PassThrough } from 'node:stream'
import http from 'node:http'
import { once } from 'node:events'
import { WebSocket } from 'ws'
import { createDockerFrameDecoder } from '../../src/lib/cluster/docker-remote.mjs'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { isCodexVm } from '../../src/lib/vm/vm-kind.mjs'
import { isKvmRuntime } from '../../src/lib/vm/runtime-kind.mjs'
import {
  DESKTOP_SOCKET,
  createSlotDesktop,
  desktopAction,
  desktopContainerBody,
  desktopNames,
  desktopUnsupported,
  dropInheritedVolume,
  removeMigratedDesktopProfile,
  ensureSlotDesktop,
  singleFlight,
  volumeOwnership,
} from '../../src/lib/vm/slot-desktop.mjs'

const IMAGE = 'ghcr.io/example/kin-desktop:debian-12'

function frame(type, text) {
  const payload = Buffer.from(text)
  const head = Buffer.alloc(8)
  head[0] = type
  head.writeUInt32BE(payload.length, 4)
  return Buffer.concat([head, payload])
}

test('docker frame decoder demuxes stdout/stderr across chunk boundaries', () => {
  const seen = []
  const decode = createDockerFrameDecoder((type, buf) => seen.push([type, buf.toString()]))
  const wire = Buffer.concat([frame(1, 'RFB 003.008\n'), frame(2, 'warn'), frame(1, ''), frame(1, '\x03\r\x00')])
  // Feed byte by byte: frames must reassemble regardless of how the socket splits them.
  for (const b of wire) decode(Buffer.from([b]))
  assert.deepEqual(seen, [
    [1, 'RFB 003.008\n'],
    [2, 'warn'],
    [1, '\x03\r\x00'],
  ])
})

test('desktop companion joins the slot netns and keeps the slot hardening', () => {
  const vm = { id: 'vm-07', timezone: 'America/Chicago', locale: 'en_US.UTF-8' }
  const body = desktopContainerBody(vm, { slotId: 'abc123', image: IMAGE })
  assert.equal(body.Image, IMAGE)
  assert.equal(body.HostConfig.NetworkMode, 'container:abc123')
  assert.equal(body.HostConfig.ReadonlyRootfs, true)
  assert.deepEqual(body.HostConfig.CapDrop, ['ALL'])
  assert.deepEqual(body.HostConfig.SecurityOpt, ['no-new-privileges'])
  assert.equal(body.HostConfig.PortBindings, undefined, 'no port is ever published')
  assert.equal(body.ExposedPorts, undefined)
  assert.deepEqual(body.HostConfig.Mounts, [{ Type: 'volume', Source: 'kin-07-desktop-home', Target: '/home/desktop' }])
  assert.ok(body.Env.includes('TZ=America/Chicago'))
  assert.ok(body.Env.includes(`KIN_DESKTOP_SOCKET=${DESKTOP_SOCKET}`))
  assert.equal(body.Labels['kin.vm'], undefined, 'companion must stay out of slot listings')
  assert.equal(body.Labels['kin.companion'], 'desktop')
})

test('desktop companion falls back to UTC for an invalid timezone', () => {
  const body = desktopContainerBody({ id: 'vm-1', timezone: 'Mars/Base' }, { slotId: 'x', image: IMAGE })
  assert.ok(body.Env.includes('TZ=UTC'))
})

test('desktop names follow the recorded slot container', () => {
  assert.deepEqual(desktopNames({ id: 'vm-03' }), {
    slot: 'kin-03',
    container: 'kin-03-desktop',
    volume: 'kin-03-desktop-home',
  })
  assert.equal(desktopNames({ id: 'vm-03', runtime: { container: 'kin-custom' } }).container, 'kin-custom-desktop')
})

test('desktopAction follows the slot netns', () => {
  const slot = { Id: 's1', State: { Running: true, StartedAt: '2026-11-18T10:00:00Z' } }
  const good = {
    HostConfig: { NetworkMode: 'container:s1' },
    Config: { Image: IMAGE },
    State: { Running: true, StartedAt: '2026-11-18T10:00:05Z' },
  }
  assert.equal(desktopAction(slot, null, IMAGE), 'create')
  assert.equal(desktopAction(slot, good, IMAGE), 'ok')
  // Slot recreated: new container id, old netns is gone.
  assert.equal(desktopAction({ ...slot, Id: 's2' }, good, IMAGE), 'recreate')
  // Desktop image upgraded.
  assert.equal(desktopAction(slot, good, 'other:tag'), 'recreate')
  // Same tag re-pulled / rebuilt: the image id moved under the companion.
  assert.equal(desktopAction(slot, { ...good, Image: 'sha256:old' }, IMAGE, 'sha256:new'), 'recreate')
  assert.equal(desktopAction(slot, { ...good, Image: 'sha256:new' }, IMAGE, 'sha256:new'), 'ok')
  assert.equal(desktopAction(slot, { ...good, State: { Running: false } }, IMAGE), 'start')
  // Slot restarted in place after the companion: companion holds a stale netns.
  const restarted = { ...slot, State: { Running: true, StartedAt: '2026-11-18T11:00:00Z' } }
  assert.equal(desktopAction(restarted, good, IMAGE), 'restart')
})

test('desktop is refused for slots without a docker netns', () => {
  const codex = { id: 'vm-1', platform: 'openai', family: 'codex' }
  const kvm = { id: 'vm-2', runtime: { type: 'kvm' } }
  assert.equal(isCodexVm(codex), true)
  assert.equal(isKvmRuntime(kvm), true)
  const docker = { ...codex, runtime: { type: 'docker' } }
  const required = { env: { KIN_CODEX_REQUIRE_VM: '1' } }
  assert.equal(desktopUnsupported(docker, { env: {} }).code, 'no_container')
  assert.equal(desktopUnsupported(docker, required), null)
  assert.equal(desktopUnsupported({ ...codex, runtime: { type: 'host' } }, required).code, 'no_container')
  assert.equal(desktopUnsupported({ ...codex, runtime: { type: 'kvm' } }, required).code, 'kvm_unsupported')
  assert.equal(desktopUnsupported(kvm).code, 'kvm_unsupported')
  assert.equal(desktopUnsupported(null).code, 'vm_not_found')
  assert.equal(desktopUnsupported({ id: 'vm-3' }), null)
})

test('desktop routes are admin-only', () => {
  for (const [method, p] of [
    ['GET', '/api/panel/vms/vm-01/desktop'],
    ['POST', '/api/panel/vms/vm-01/desktop'],
    ['POST', '/api/panel/vms/vm-01/desktop-ticket'],
  ]) {
    assert.equal(authorizePanelRoute(method, p, 'user').ok, false, `${method} ${p} user`)
    assert.equal(authorizePanelRoute(method, p, 'admin').ok, true, `${method} ${p} admin`)
  }
})

function projectWith(vms) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-desktop-'))
  fs.mkdirSync(path.join(root, 'vms'))
  for (const vm of vms) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  return root
}

function fakeSocket() {
  const s = new PassThrough()
  s.written = ''
  s.write = (chunk) => {
    s.written += String(chunk)
    return true
  }
  s.destroy = () => {
    s.destroyed = true
  }
  return s
}

test('desktop ticket requires the toggle and is single use', async () => {
  const root = projectWith([{ id: 'vm-01' }, { id: 'vm-02', desktop: { enabled: true } }])
  let ensured = 0
  const desk = createSlotDesktop({
    projectRoot: root,
    ops: {
      ensureSlotDesktop: async () => {
        ensured += 1
        return { ok: true, action: 'ok' }
      },
    },
  })
  const off = await desk.issueTicket('vm-01')
  assert.equal(off.ok, false)
  assert.equal(off.error.code, 'desktop_disabled')

  const on = await desk.issueTicket('vm-02')
  assert.equal(on.ok, true)
  assert.equal(ensured, 1, 'issuing a ticket converges the companion first')

  // Wrong slot burns the ticket.
  const sock = fakeSocket()
  const req = { url: `/api/panel/vms/vm-01/desktop/ws?ticket=${on.ticket}`, headers: {} }
  assert.equal(desk.handleUpgrade(req, sock, Buffer.alloc(0)), true)
  assert.match(sock.written, /^HTTP\/1\.1 401/)
  const again = fakeSocket()
  desk.handleUpgrade(
    { url: `/api/panel/vms/vm-02/desktop/ws?ticket=${on.ticket}`, headers: {} },
    again,
    Buffer.alloc(0),
  )
  assert.match(again.written, /^HTTP\/1\.1 401/)

  // Unrelated paths are left to other upgrade handlers.
  assert.equal(desk.handleUpgrade({ url: '/api/panel/vms/vm-02/shell', headers: {} }, fakeSocket(), null), false)
})

test('desktop ticket surfaces a stopped slot', async () => {
  const root = projectWith([{ id: 'vm-05', desktop: { enabled: true } }])
  const desk = createSlotDesktop({
    projectRoot: root,
    ops: {
      ensureSlotDesktop: async () => ({ ok: false, status: 409, code: 'slot_not_running', message: 'x' }),
    },
  })
  const r = await desk.issueTicket('vm-05')
  assert.equal(r.ok, false)
  assert.equal(r.error.code, 'slot_not_running')
})

test('singleFlight collapses concurrent ensures of one companion', async () => {
  let runs = 0
  let release
  const gate = new Promise((r) => {
    release = r
  })
  const work = async () => {
    runs += 1
    await gate
    return { ok: true, action: 'create' }
  }
  // Slot-start follow hook and a viewer ticket hit the same companion together.
  const a = singleFlight('local:kin-07-desktop', work)
  const b = singleFlight('local:kin-07-desktop', work)
  const other = singleFlight('local:kin-08-desktop', work)
  release()
  const [ra, rb] = await Promise.all([a, b, other])
  assert.equal(runs, 2, 'one run per companion, not per caller')
  assert.equal(ra, rb)
  // Settled: the next call starts a fresh run.
  await singleFlight('local:kin-07-desktop', work)
  assert.equal(runs, 3)
})

test('desktop viewer drops a client flooding input before the exec stream is up', async (t) => {
  const root = projectWith([{ id: 'vm-02', desktop: { enabled: true } }])
  let openStream
  const opened = new Promise((r) => {
    openStream = r
  })
  const desk = createSlotDesktop({
    projectRoot: root,
    logger: { warn() {} },
    ops: {
      ensureSlotDesktop: async () => ({ ok: true, action: 'ok' }),
      // The exec stream never comes up during the flood.
      openExecStream: () => opened,
    },
  })
  const server = http.createServer()
  server.on('upgrade', (req, socket, head) => desk.handleUpgrade(req, socket, head))
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => {
    openStream({ stream: new PassThrough() })
    server.closeAllConnections?.()
    server.close()
  })
  const issued = await desk.issueTicket('vm-02')
  assert.equal(issued.ok, true)
  const ws = new WebSocket(
    `ws://127.0.0.1:${server.address().port}/api/panel/vms/vm-02/desktop/ws?ticket=${issued.ticket}`,
    'binary',
  )
  await once(ws, 'open')
  assert.equal(desk.viewerCount(), 1)
  const chunk = Buffer.alloc(256 << 10)
  for (let i = 0; i < 8; i += 1) ws.send(chunk)
  const [code] = await once(ws, 'close')
  assert.equal(code, 1009)
  assert.equal(desk.viewerCount(), 0, 'the viewer slot is released')
})

// ---------------------------------------------------------------------------
// Inherited volume guard: slot ids are reused after a delete; a failed teardown
// (or a manual container rm) can leave the previous occupant's browser-profile
// volume behind under the same name, and the engine would silently re-mount it
// onto the new slot. `ensureSlotDesktop` must drop such a volume before the
// companion mounts it, and must never drop a volume this slot created itself.

async function fakeEngine(t, { volumes = {}, containers = {} } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-desktop-engine-'))
  const socket = path.join(dir, 'docker.sock')
  const requests = []
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      const body = raw ? JSON.parse(raw) : null
      requests.push({ method: req.method, path: req.url, body })
      if (req.method === 'GET' && /^\/volumes\/[^/]+$/.test(req.url)) {
        const name = decodeURIComponent(req.url.split('/')[2])
        const volume = volumes[name]
        if (!volume) {
          res.writeHead(404).end('{}')
          return
        }
        res.writeHead(200).end(JSON.stringify(volume))
        return
      }
      if (req.method === 'DELETE' && /^\/volumes\/[^/]+$/.test(req.url)) {
        const name = decodeURIComponent(req.url.split('/')[2].split('?')[0])
        delete volumes[name]
        res.writeHead(204).end()
        return
      }
      if (req.method === 'POST' && req.url === '/volumes/create') {
        if (!volumes[body.Name]) {
          volumes[body.Name] = {
            Name: body.Name,
            Labels: body.Labels || {},
            CreatedAt: new Date().toISOString(),
          }
        }
        res.writeHead(201).end(JSON.stringify(volumes[body.Name]))
        return
      }
      res.writeHead(404).end('{}')
    })
  })
  await new Promise((resolve) => server.listen(socket, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    server.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const { localDocker } = await import('../../src/lib/cluster/docker-remote.mjs')
  return { connect: localDocker(socket), volumes, requests }
}

test('migrated profiles are removed only for the original occupant', async (t) => {
  const vm = {
    id: 'vm-20',
    created_at: '2026-12-03T00:00:00Z',
    runtime: { type: 'host', migrated_from: 'docker', desktop_profile: { container: 'custom' } },
  }
  const name = 'custom-desktop-home'
  const labels = { 'kin.companion.vm': vm.id, 'kin.companion.vm.created_at': '2026-12-04T00:00:00Z' }
  const engine = await fakeEngine(t, { volumes: { [name]: { Labels: labels } } })
  await removeMigratedDesktopProfile(vm, engine)
  assert.ok(engine.volumes[name])
  labels['kin.companion.vm.created_at'] = vm.created_at
  await removeMigratedDesktopProfile(vm, engine)
  assert.equal(engine.volumes[name], undefined)
  await removeMigratedDesktopProfile(vm, engine)
})

// One counter-example per rule in removeMigratedDesktopProfile. Slot ids are
// reused: the parked container name may already belong to another slot, and
// the live `desktopNames(vm)` volume of the host-mode slot is never the parked
// one, so neither may be deleted on this path.
test('a migrated profile claimed by another slot id or an unlabeled volume is left alone', async (t) => {
  const vm = {
    id: 'vm-20',
    created_at: '2026-12-03T00:00:00Z',
    runtime: { type: 'host', migrated_from: 'docker', desktop_profile: { container: 'custom' } },
  }
  const name = 'custom-desktop-home'
  // Rule 1: the volume now carries another slot's id (reused container name).
  const engine = await fakeEngine(t, {
    volumes: {
      [name]: { Labels: { 'kin.companion.vm': 'vm-77', 'kin.companion.vm.created_at': vm.created_at } },
    },
  })
  await removeMigratedDesktopProfile(vm, engine)
  assert.ok(engine.volumes[name], 'another slot id must survive')

  // Rule 2: right id, no created_at label and no CreatedAt -> not provably ours.
  const unlabeled = await fakeEngine(t, { volumes: { [name]: {} } })
  await removeMigratedDesktopProfile(vm, unlabeled)
  assert.ok(unlabeled.volumes[name], 'an unlabeled volume must survive')
})

test('volumeOwnership classifies by the companion label', () => {
  const vm = { id: 'vm-20', created_at: '2026-12-03T00:00:00Z' }
  assert.equal(volumeOwnership(vm, null), 'fresh')
  // The label is the ground truth, not the name.
  assert.equal(volumeOwnership(vm, { Labels: { 'kin.companion.vm': 'vm-20' } }), 'own')
  assert.equal(volumeOwnership(vm, { Labels: { 'kin.companion.vm': 'vm-99' } }), 'inherited')
  // A reused id: the previous occupant's volume carries the very same id, so
  // only the occupant's created_at tells the two apart.
  const occupant = (createdAt, volumeCreatedAt) => ({
    Labels: { 'kin.companion': 'desktop', 'kin.companion.vm': 'vm-20', 'kin.companion.vm.created_at': createdAt },
    CreatedAt: volumeCreatedAt,
  })
  assert.equal(volumeOwnership(vm, occupant('2026-12-03T00:00:00Z', '2026-12-03T00:01:00Z')), 'own')
  assert.equal(
    volumeOwnership(vm, occupant('2026-11-20T08:00:00Z', '2026-11-20T08:01:00Z')),
    'inherited',
    'same id, previous occupant',
  )
  // A same-id label without created_at is not proof of ownership: age decides.
  assert.equal(
    volumeOwnership(vm, { Labels: { 'kin.companion.vm': 'vm-20' }, CreatedAt: '2026-11-01T00:00:00Z' }),
    'inherited',
  )
  // Without the slot's own created_at the label cannot be compared: fail open.
  assert.equal(volumeOwnership({ id: 'vm-20' }, occupant('2026-11-20T08:00:00Z', '2026-11-20T08:01:00Z')), 'own')
  // Unlabeled volumes (implicit creation, predates the label scheme) fall
  // back to age: created before this slot existed -> inherited.
  const old = { Labels: {}, CreatedAt: '2026-11-01T00:00:00Z' }
  const young = { Labels: {}, CreatedAt: '2026-12-03T00:05:00Z' }
  assert.equal(volumeOwnership(vm, old), 'inherited')
  assert.equal(volumeOwnership(vm, young), 'own')
  // Unprovable inputs fail open: the volume stays (pre-fix behavior).
  assert.equal(volumeOwnership(vm, { Labels: {} }), 'own')
  assert.equal(volumeOwnership({ id: 'vm-20' }, old), 'own', 'no slot created_at -> keep the volume')
})

test('dropInheritedVolume removes a stranger volume, keeps own and missing ones', async (t) => {
  const vm = { id: 'vm-20' }
  const engine = await fakeEngine(t, {
    volumes: {
      'kin-20-desktop-home': { Name: 'kin-20-desktop-home', Labels: { 'kin.companion.vm': 'vm-19' } },
      'kin-20-own-home': { Name: 'kin-20-own-home', Labels: { 'kin.companion.vm': 'vm-20' } },
    },
  })
  const gone = await dropInheritedVolume(vm, 'kin-20-desktop-home', engine.connect)
  assert.equal(gone, true)
  assert.equal(engine.volumes['kin-20-desktop-home'], undefined, 'the stranger volume is deleted')
  const kept = await dropInheritedVolume(vm, 'kin-20-own-home', engine.connect)
  assert.equal(kept, false)
  assert.ok(engine.volumes['kin-20-own-home'], 'the own volume survives')
  const missing = await dropInheritedVolume(vm, 'kin-20-nope', engine.connect)
  assert.equal(missing, false)
})

test('dropInheritedVolume tolerates an unreachable engine', async () => {
  const vm = { id: 'vm-20' }
  const failing = async () => {
    throw new Error('engine down')
  }
  // A failed inspect must read as "nothing to do", not throw.
  const r = await dropInheritedVolume(vm, 'kin-20-desktop-home', failing)
  assert.equal(r, false)
})

test('ensureSlotDesktop drops an inherited profile before mounting, then labels the fresh volume', async (t) => {
  // vm-20 was deleted once; its teardown failed; the id got reused. The
  // companion runs on the engine-backed connector, exercising the full
  // create path: inherited volume is removed, a labeled volume is created,
  // and the container mounts it.
  const vm = { id: 'vm-20', created_at: '2026-12-03T06:00:00.000Z', runtime: { container: 'kin-20' } }
  // The volume name derives from the slot container name, so the previous
  // occupant that left it behind had the same id: only its created_at differs.
  const engine = await fakeEngine(t, {
    volumes: {
      'kin-20-desktop-home': {
        Name: 'kin-20-desktop-home',
        Labels: {
          'kin.companion': 'desktop',
          'kin.companion.vm': 'vm-20',
          'kin.companion.vm.created_at': '2026-11-20T08:00:00.000Z',
        },
        CreatedAt: '2026-11-20T08:01:00Z',
      },
    },
  })
  const slot = { Id: 'slot-1', State: { Running: true, StartedAt: new Date().toISOString() } }
  // One fake engine serving volume, image and container routes on a single
  // socket: `ensureSlotDesktop` gets one connector and must walk every route
  // (volume inspect/delete/create, image presence, container create/start).
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      const body = raw ? JSON.parse(raw) : null
      // --- volume routes (same shape fakeEngine serves) ---
      if (req.method === 'GET' && /^\/volumes\/[^/]+$/.test(req.url)) {
        const name = decodeURIComponent(req.url.split('/')[2])
        const volume = engine.volumes[name]
        if (!volume) {
          res.writeHead(404).end('{}')
          return
        }
        res.writeHead(200).end(JSON.stringify(volume))
        return
      }
      if (req.method === 'DELETE' && /^\/volumes\/[^/]+$/.test(req.url)) {
        const name = decodeURIComponent(req.url.split('/')[2].split('?')[0])
        delete engine.volumes[name]
        res.writeHead(204).end()
        return
      }
      if (req.method === 'POST' && req.url === '/volumes/create') {
        if (!engine.volumes[body.Name]) {
          engine.volumes[body.Name] = {
            Name: body.Name,
            Labels: body.Labels || {},
            CreatedAt: new Date().toISOString(),
          }
        }
        res.writeHead(201).end(JSON.stringify(engine.volumes[body.Name]))
        return
      }
      // --- slot / image / companion routes ---
      if (req.method === 'GET' && /^\/containers\/[^/]+\/json/.test(req.url)) {
        const id = decodeURIComponent(req.url.split('/')[2])
        if (id === 'kin-20') {
          res.writeHead(200).end(JSON.stringify(slot))
          return
        }
        res.writeHead(404).end('{}')
        return
      }
      if (req.method === 'GET' && /^\/images\/[^/]+\/json/.test(req.url)) {
        res.writeHead(200).end(JSON.stringify({ Id: 'sha256:img' }))
        return
      }
      if (req.method === 'POST' && /^\/images\/create/.test(req.url)) {
        // Pull: stream the JSON progress the reader tolerates, then end.
        res.writeHead(200)
        res.end('{"status":"Download complete"}')
        return
      }
      if (req.method === 'POST' && /^\/containers\/create/.test(req.url)) {
        const created = {
          Id: 'c-new',
          Name: `/${(body?.HostConfig?.Mounts || []).map((m) => m.Source).join('')}-companion`,
        }
        res.writeHead(201).end(JSON.stringify(created))
        return
      }
      if (req.method === 'POST' && /^\/containers\/[^/]+\/start$/.test(req.url)) {
        res.writeHead(204).end()
        return
      }
      res.writeHead(404).end('{}')
    })
  })
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-desktop-slot-'))
  const socket = path.join(dir, 'docker.sock')
  await new Promise((resolve) => server.listen(socket, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    server.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  // The fake engine above owns `engine.volumes`; this test's server shares
  // that store, so the assertions below read the same state the routes see.
  const { localDocker } = await import('../../src/lib/cluster/docker-remote.mjs')
  const slotConnect = localDocker(socket)
  const r = await ensureSlotDesktop(vm, { connect: slotConnect, image: IMAGE })
  assert.equal(r.ok, true)
  assert.equal(r.action, 'create')
  assert.equal(r.volume, 'inherited_removed', 'the previous occupant profile is reported as removed')
  assert.equal(
    engine.volumes['kin-20-desktop-home']?.Labels?.['kin.companion.vm'],
    'vm-20',
    'the fresh volume carries this slot id',
  )
  assert.equal(
    engine.volumes['kin-20-desktop-home']?.Labels?.['kin.companion.vm.created_at'],
    vm.created_at,
    'and this occupant',
  )
  // The next ensure of the same occupant keeps the labeled volume.
  assert.equal(volumeOwnership(vm, engine.volumes['kin-20-desktop-home']), 'own')
})

test('desktop heartbeat rejects invalid intervals and reaps a dead viewer missing pong', async (t) => {
  for (const heartbeatIntervalMs of [0, -1, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => createSlotDesktop({ heartbeatIntervalMs }), RangeError)
  }

  const root = projectWith([{ id: 'vm-02', desktop: { enabled: true } }])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const execStream = new PassThrough()
  const intervals = new Set()
  const origSetInterval = globalThis.setInterval
  const origClearInterval = globalThis.clearInterval
  t.mock.method(globalThis, 'setInterval', (...args) => {
    const timer = origSetInterval(...args)
    intervals.add(timer)
    return timer
  })
  t.mock.method(globalThis, 'clearInterval', (timer) => {
    intervals.delete(timer)
    return origClearInterval(timer)
  })

  const desk = createSlotDesktop({
    projectRoot: root,
    logger: { warn() {} },
    heartbeatIntervalMs: 30,
    ops: {
      ensureSlotDesktop: async () => ({ ok: true, action: 'ok' }),
      openExecStream: async () => ({ stream: execStream }),
    },
  })
  const server = http.createServer()
  server.on('upgrade', (req, socket, head) => desk.handleUpgrade(req, socket, head))
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => {
    for (const timer of intervals) origClearInterval(timer)
    server.closeAllConnections?.()
    server.close()
  })

  const issued = await desk.issueTicket('vm-02')
  assert.equal(issued.ok, true)
  const ws = new WebSocket(
    `ws://127.0.0.1:${server.address().port}/api/panel/vms/vm-02/desktop/ws?ticket=${issued.ticket}`,
    'binary',
    { autoPong: false },
  )
  t.after(() => ws.terminate())
  await once(ws, 'open')
  assert.equal(desk.viewerCount(), 1)
  assert.equal(intervals.size, 1)

  await once(ws, 'close', { signal: AbortSignal.timeout(1500) })
  assert.equal(desk.viewerCount(), 0, 'viewer slot must be released after missed pongs')
  assert.equal(execStream.destroyed, true, 'companion socat stream must be destroyed')
  assert.equal(intervals.size, 0, 'desktop heartbeat timer must be cleared')
})
