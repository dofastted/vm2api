import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  finishOAuthImport,
  prepareSlotOAuth,
  runGuestOAuthAuthService,
} from '../../src/lib/oauth/guest-oauth-helper.mjs'
import { CRAG_CLAUDE_VERSION } from '../../src/lib/vm/slot-engine.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

test('OAuth without native telemetry uses the persisted bound exit without starting the slot', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-legacy-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  for (const health of [{ ok: true }, { ok: true, vm_telemetry: true, telemetry_ready: false }]) {
    for (const proxy of [{ id: 'px-bound', host: '127.0.0.1', port: 20881 }, { id: 'px-local' }]) {
      const vm = { id: 'vm-01', runtime: { type: 'docker' }, status: 'running', schedulable: false, proxy }
      const vmFile = path.join(root, 'vms', `${vm.id}.json`)
      const before = JSON.stringify(vm)
      fs.writeFileSync(vmFile, before)
      const inputs = []
      for (const payload of [
        { operation: 'exchange_code', code: 'fixture-code', code_verifier: 'fixture-verifier', state: 'fixture-state' },
        { operation: 'session_key', session_key: 'sk-ant-sid-fixture', runtime_mode: 'setup-token' },
      ]) {
        const credential = await runGuestOAuthAuthService(
          { ...payload, proxy_url: 'socks5h://127.0.0.1:1' },
          {
            exec: {
              projectRoot: root,
              vmId: vm.id,
              vm: { ...vm, proxy: { id: 'px-stale', host: '127.0.0.1', port: 1 } },
            },
            prepare: (options) =>
              prepareSlotOAuth({
                ...options,
                readHealth: async () => health,
                startReady: async () => assert.fail('OAuth must not start or restart a legacy slot'),
              }),
            runDocker: async () => assert.fail('Legacy OAuth must not execute in the slot'),
            postTelemetry: async () => assert.fail('Missing telemetry must not delay OAuth'),
            runNative: async (input) => {
              inputs.push(input)
              if (payload.operation === 'session_key') {
                const config = JSON.parse(fs.readFileSync(input.worker_config_path, 'utf8'))
                assert.equal(config.vm_id, vm.id)
                assert.equal(config.proxy_url, input.proxy_url)
                assert.equal(config.egress_mode, proxy.id === 'px-local' ? 'transparent' : 'socks')
              }
              return { access_token: 'fixture-access', refresh_token: 'fixture-refresh' }
            },
          },
        )
        assert.equal(credential.access_token, 'fixture-access')
        assert.equal(await finishOAuthImport(credential, true), null)
        const { worker_config_path: workerConfigPath, ...input } = inputs.at(-1)
        if (payload.operation === 'session_key') assert.equal(fs.existsSync(workerConfigPath), false)
        assert.deepEqual(input, {
          ...payload,
          proxy_url: proxy.id === 'px-local' ? '' : 'socks5h://127.0.0.1:20881',
        })
      }
      assert.equal(inputs.length, 2)
      assert.equal(fs.readFileSync(vmFile, 'utf8'), before)
    }
  }
})

test('guest OAuth helper delegates egress selection to the slot network', async () => {
  const inputs = []
  const proxies = [
    { id: 'px-loopback', host: '127.0.0.1', port: 20881 },
    { id: 'px-remote', host: '192.0.2.10', port: 1080 },
  ]

  for (const proxy of proxies) {
    const exec = {
      projectRoot: '/srv/vm2api',
      vmId: 'vm-01',
      vm: { id: 'vm-01', runtime: { type: 'docker' }, proxy },
    }
    const credential = await runGuestOAuthAuthService(
      {
        operation: 'exchange_code',
        code: 'fixture-code',
        code_verifier: 'fixture-verifier',
        proxy_url: 'socks5h://127.0.0.1:1',
        claude_version: '2.1.303',
      },
      {
        exec,
        prepare: async () => ({
          exec,
          host: {
            bins: { oauthAuth: '/usr/local/bin/kin-oauth-auth' },
            dockerEnv: () => ({}),
            execUser: () => 'kincli',
          },
          configDir: '/home/kincli/.claude',
          home: '/home/kincli',
        }),
        postTelemetry: async () => ({ ok: true }),
        runDocker: async (_argv, { stdin }) => {
          inputs.push(JSON.parse(stdin))
          return {
            code: 0,
            stdout: JSON.stringify({ ok: true, credential: { access_token: 'fixture-access' } }),
          }
        },
      },
    )
    assert.equal(credential.access_token, 'fixture-access')
  }

  assert.equal(inputs.length, proxies.length)
  for (const input of inputs) {
    assert.equal(input.proxy_url, '')
    assert.equal(input.code, 'fixture-code')
    assert.equal(input.claude_version, '2.1.303')
  }
})

test('a helper failure without a usable code falls back instead of reporting undefined', async () => {
  const exec = {
    projectRoot: '/srv/vm2api',
    vmId: 'vm-01',
    vm: { id: 'vm-01', runtime: { type: 'docker' } },
  }
  const run = (error) =>
    runGuestOAuthAuthService(
      { operation: 'exchange_code', code: 'fixture-code', code_verifier: 'fixture-verifier' },
      {
        exec,
        prepare: async () => ({
          exec,
          host: {
            bins: { oauthAuth: '/usr/local/bin/kin-oauth-auth' },
            dockerEnv: () => ({}),
            execUser: () => 'kincli',
          },
          configDir: '/home/kincli/.claude',
          home: '/home/kincli',
        }),
        postTelemetry: async () => ({ ok: true }),
        runDocker: async () => ({ code: 0, stdout: JSON.stringify({ ok: false, ...(error ? { error } : {}) }) }),
      },
    )

  // A code the panel can act on is kept.
  await assert.rejects(run({ code: 'authorize_client_attestation', message: 'boom' }), {
    code: 'authorize_client_attestation',
    message: 'boom',
  })
  // Everything the pattern rejects becomes the fallback, including a missing or
  // non-string code — `undefined`/`null` used to pass the bare regexp test.
  for (const error of [undefined, {}, { message: 'boom' }, { code: null }, { code: 'Bad Code' }, { code: 42 }]) {
    await assert.rejects(run(error), (err) => {
      assert.equal(err.code, 'oauth_auth_failed')
      return true
    })
  }
})

test('guest OAuth takes the version from the locked crag entrypoint, without an extra exec', async () => {
  const exec = {
    projectRoot: '/srv/vm2api',
    vmId: 'vm-01',
    vm: { id: 'vm-01', dataplane: 'crag', crag_kernel_version: 'v2', runtime_type: 'kvm' },
  }
  const calls = []
  const run = (vm) =>
    runGuestOAuthAuthService(
      // A caller-supplied version must not win over the entrypoint's own.
      { operation: 'exchange_code', claude_version: '0.0.0' },
      {
        exec: { ...exec, vm },
        prepare: async () => ({
          exec: { ...exec, vm },
          host: {
            bakedKernel: true,
            bins: { oauthAuth: '/usr/local/bin/kin-oauth-auth', cli: '/opt/kin/cli-node' },
            dockerEnv: () => ({}),
            execUser: () => 'kincli',
          },
          configDir: '/home/kincli/.claude',
          home: '/home/kincli',
        }),
        postTelemetry: async () => ({ ok: true }),
        runDocker: async (argv, { stdin }) => {
          calls.push({ argv, stdin })
          return { code: 0, stdout: JSON.stringify({ ok: true, credential: { access_token: 'fixture-access' } }) }
        },
      },
    )

  const credential = await run(exec.vm)
  assert.equal(credential.access_token, 'fixture-access')
  assert.equal(JSON.parse(calls[0].stdin).claude_version, CRAG_CLAUDE_VERSION)
  // One exec only: the helper itself. Reading the version back off the CLI cost an
  // exec per exchange and refused valid exchanges when it failed.
  assert.equal(calls.length, 1)
  assert.ok(!calls.some((call) => call.argv.includes('--version')))

  // A non-crag slot has no locked entrypoint, so the caller's value stands.
  await run({ ...exec.vm, dataplane: 'wrap' })
  assert.equal(JSON.parse(calls[1].stdin).claude_version, '0.0.0')
  assert.equal(calls.length, 2)
})

test('guest OAuth helper resolves upgraded 2.1.337 claude_version from active CRAG manifest on local and cluster slots', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-337-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedEncryptedPackage(root, {
    arch: 'amd64',
    revision: '6.0.6',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })

  for (const bakedKernel of [false, true]) {
    const vm = {
      id: 'vm-01',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { type: 'docker', arch: 'amd64' },
      ...(bakedKernel ? { node_id: 'node-a' } : {}),
    }
    const exec = { projectRoot: root, vmId: vm.id, vm }
    const sent = []
    await runGuestOAuthAuthService(
      { operation: 'exchange_code', claude_version: '2.1.321' },
      {
        exec,
        projectRoot: root,
        prepare: async () => ({
          exec,
          host: {
            bakedKernel,
            bins: { oauthAuth: '/usr/local/bin/kin-oauth-auth', cli: '/opt/kin/cli-node' },
            dockerEnv: () => ({}),
            execUser: () => 'kincli',
          },
          configDir: '/home/kincli/.claude',
          home: '/home/kincli',
        }),
        postTelemetry: async () => ({ ok: true }),
        runDocker: async (_argv, { stdin }) => {
          sent.push(JSON.parse(stdin))
          return { code: 0, stdout: JSON.stringify({ ok: true, credential: { access_token: 'fixture-access' } }) }
        },
      },
    )
    assert.equal(sent.length, 1)
    assert.equal(sent[0].claude_version, '2.1.337')
  }
})

test('a slot that is not ready reports why in the OAuth error message', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-notready-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  const vm = {
    id: 'vm-01',
    runtime: { type: 'docker' },
    status: 'running',
    proxy: { id: 'px-bound', host: '127.0.0.1', port: 20881 },
  }
  fs.writeFileSync(path.join(root, 'vms', 'vm-01.json'), JSON.stringify(vm))
  const prepare = (boot) =>
    prepareSlotOAuth({
      exec: { projectRoot: root, vmId: vm.id, vm },
      readHealth: async () => ({ vm_telemetry: true, telemetry_ready: true }),
      startReady: async () => boot,
    })
  await assert.rejects(prepare({ ok: false, code: 'cluster_unavailable' }), {
    code: 'cluster_unavailable',
    message: 'Target VM native CLI is not ready (cluster_unavailable)',
  })
  await assert.rejects(prepare({ ok: false }), {
    message: 'Target VM native CLI is not ready (oauth_runtime_not_ready)',
  })
})

test('the readiness error code and message stay consistent for odd codes', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-oauth-notready2-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  const vm = {
    id: 'vm-01',
    runtime: { type: 'docker' },
    status: 'running',
    proxy: { id: 'px-bound', host: '127.0.0.1', port: 20881 },
  }
  fs.writeFileSync(path.join(root, 'vms', 'vm-01.json'), JSON.stringify(vm))
  const prepare = (boot) =>
    prepareSlotOAuth({
      exec: { projectRoot: root, vmId: vm.id, vm },
      readHealth: async () => ({ vm_telemetry: true, telemetry_ready: true }),
      startReady: async () => boot,
    })
  const fallback = {
    code: 'oauth_runtime_not_ready',
    message: 'Target VM native CLI is not ready (oauth_runtime_not_ready)',
  }
  // not a safe code: err.code is sanitized too, not only the text
  await assert.rejects(prepare({ ok: false, code: 'Bad Code: /etc/passwd' }), fallback)
  await assert.rejects(prepare({ ok: false, code: '9starts_with_digit' }), fallback)
  await assert.rejects(prepare({ ok: false, code: null }), fallback)
  // nested rust code wins over the outer one
  await assert.rejects(prepare({ ok: false, code: 'outer_code', rust: { ok: false, code: 'kernel_faulted' } }), {
    code: 'kernel_faulted',
    message: 'Target VM native CLI is not ready (kernel_faulted)',
  })
})
