import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { describe, it } from 'node:test'
import { createCwdMapper, detectCallerCwdFromBody, validateCallerCwd } from '../../src/lib/identity/cwd-mapping.mjs'
import { resolveVmCharacteristicHeaders } from '../../src/lib/identity/crs-headers.mjs'
import { applyCrsUnofficialPersona, officialSystemEnvFromIdentity } from '../../src/lib/identity/crs-persona.mjs'
import { createGitPersonaRewriter, feistelHex } from '../../src/lib/identity/git-persona.mjs'
import { buildOfficialContinuationText } from '../../src/lib/identity/official-cc-system-2.1.241.mjs'
import { rememberComputer, syncSlotIdentityTimezoneAndPreset } from '../../src/lib/identity/slot-computer.mjs'
import { resolveSystemPromptSpec, sanitizePromptSpec } from '../../src/lib/identity/system-prompt-spec.mjs'
import { validateCallerCwd as validateCallerCwdFromCragPrompt } from '../../src/lib/protocol/crag-print-prompt.mjs'
import { resolveSlotMachineProfileForVm } from '../../src/lib/protocol/slot-boundary.mjs'
import { handleUserCountTokens } from '../../src/lib/protocol/user-count-tokens.mjs'
import {
  DARWIN_HARDWARE_CATALOG,
  DISALLOWED_PERSONA_USERNAMES,
  LINUX_DISTROS,
  PC_DMI_CATALOG,
  buildTelemetryIdentityFromProfile,
  deriveSlotMachineProfile,
  ensureVmSlotMachineProfile,
  nativeCcProjectSlug,
  projectProfileToVmFingerprint,
  shouldEnable3OsMachineProfile,
  toPublicSlotMachineProfile,
} from '../../src/lib/identity/slot-machine-profile.mjs'
import {
  deriveAccountSlotSessionId,
  mapToolUseIdForAccount,
  rewriteRequestToolIds,
  rewriteResponseToolIds,
  unmapToolUseIdFromAccount,
} from '../../src/lib/identity/tool-id-mapping.mjs'
import { loadVmIdentity, persistVmSettings } from '../../src/lib/identity/vm-identity.mjs'
import { buildKinSeedJson } from '../../src/lib/identity/workstation-profile.mjs'
import { workerEnvelope } from '../../src/lib/transport/go-worker-client.mjs'
import { ensureKvmMachineRecord } from '../../src/lib/vm/kvm-machine.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { persistVmTimezone } from '../../src/lib/vm/vm-registry.mjs'
import { buildKvmRunArgs } from '../../src/lib/vm/vm-runtime.mjs'

const UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
const HEX64_RE = /^[0-9a-f]{64}$/

describe('slot-machine-profile', () => {
  it('embeds complete 3-OS physical hardware catalogs meeting minimums', () => {
    assert.ok(DARWIN_HARDWARE_CATALOG.length >= 12)
    assert.ok(PC_DMI_CATALOG.length >= 16)
    assert.ok(LINUX_DISTROS.length >= 6)
    assert.ok(DARWIN_HARDWARE_CATALOG.some((m) => m.arch === 'arm64'))
    assert.ok(DARWIN_HARDWARE_CATALOG.some((m) => m.arch === 'x64'))
  })

  it('derives authentic darwin, win32, and linux profiles with exact CC 2.1.321 wire grammar', () => {
    const mac = deriveSlotMachineProfile({
      accountUuid: '11111111-2222-4333-8444-555555555555',
      email: 'team01@corp.example.com',
      osFamily: 'darwin',
    })
    assert.equal(mac.os_family, 'darwin')
    assert.equal(mac.stainless_os, 'MacOS')
    assert.ok(mac.stainless_arch === 'arm64' || mac.stainless_arch === 'x64')
    assert.match(mac.os_version, /^Darwin 2[34]\.\d+\.\d+$/)
    assert.equal(mac.shell, 'zsh')
    assert.equal(mac.machine_home, `/Users/${mac.username}`)
    assert.equal(mac.ls_group, 'staff')
    assert.equal(mac.path_sep, '/')
    assert.match(mac.device_id, HEX64_RE)
    assert.match(mac.machine_id, HEX64_RE)

    const win = deriveSlotMachineProfile({
      accountUuid: '22222222-3333-4444-8555-666666666666',
      email: 'team02@corp.example.com',
      osFamily: 'win32',
    })
    assert.equal(win.os_family, 'win32')
    assert.equal(win.stainless_os, 'Windows')
    assert.equal(win.stainless_arch, 'x64')
    assert.match(win.os_version, /^Windows 1[01] Pro 10\.0\.\d+$/)
    assert.ok(!win.os_version.includes('Windows_NT'))
    assert.equal(win.shell, 'bash')
    assert.equal(win.machine_home, `C:\\Users\\${win.username}`)
    assert.equal(win.path_sep, '\\')

    const lin = deriveSlotMachineProfile({
      accountUuid: '33333333-4444-4555-8666-777777777777',
      email: 'team03@corp.example.com',
      osFamily: 'linux',
    })
    assert.equal(lin.os_family, 'linux')
    assert.equal(lin.stainless_os, 'Linux')
    assert.equal(lin.stainless_arch, 'x64')
    assert.match(lin.os_version, /^Linux 6\.\d+\.\d+/)
    assert.equal(lin.shell, 'bash')
    assert.equal(lin.machine_home, `/home/${lin.username}`)
    assert.equal(lin.ls_group, lin.username)
    assert.ok(lin.linux_distro_id)
    assert.ok(lin.linux_kernel)
  })

  it('guarantees determinism per account and zero cross-account correlation on batch emails', () => {
    const a1 = deriveSlotMachineProfile({
      accountUuid: 'aaaaaaaa-0001-4000-8000-000000000001',
      email: 'team01@batch-domain.io',
    })
    const a2 = deriveSlotMachineProfile({
      accountUuid: 'aaaaaaaa-0001-4000-8000-000000000001',
      email: 'TEAM01@batch-domain.io',
    })
    assert.deepEqual(a1, a2)

    const seenDevices = new Set()
    const seenToolSeeds = new Set()
    const osCounts = { darwin: 0, win32: 0, linux: 0 }
    for (let i = 1; i <= 60; i++) {
      const p = deriveSlotMachineProfile({
        accountUuid: `bbbbbbbb-0000-4000-8000-${String(i).padStart(12, '0')}`,
        email: `team${String(i).padStart(2, '0')}@batch-domain.io`,
        enable3Os: true,
      })
      osCounts[p.os_family] += 1
      assert.ok(!DISALLOWED_PERSONA_USERNAMES.has(p.username))
      assert.ok(!p.username.startsWith('team'))
      assert.match(p.git_persona.email, /^[a-z]+-[a-z]+-\d{3}@users\.noreply\.github\.com$/)
      assert.ok(!seenDevices.has(p.device_id))
      assert.ok(!seenToolSeeds.has(p.tool_id_seed))
      seenDevices.add(p.device_id)
      seenToolSeeds.add(p.tool_id_seed)
    }
    assert.ok(osCounts.darwin > 5 && osCounts.win32 > 5 && osCounts.linux > 5)
  })

  it('strips secret seeds in toPublicSlotMachineProfile and preserves vm.fingerprint.username (#2015)', () => {
    const mac = deriveSlotMachineProfile({
      accountUuid: '12345678-1234-4123-8123-1234567890ab',
      email: 'user@example.com',
      osFamily: 'darwin',
    })
    const pub = toPublicSlotMachineProfile(mac)
    assert.equal(pub.device_id, mac.device_id)
    assert.equal(pub.tool_id_seed, undefined)
    assert.equal(pub.session_id_seed, undefined)
    assert.equal(pub.cwd_seed, undefined)
    assert.equal(pub.account_key, undefined)
    assert.equal(pub.git_persona.feistel_seed, undefined)
    assert.equal(pub.linux_kernel, undefined)

    const fp = projectProfileToVmFingerprint(mac, {
      username: 'kincli',
      guest_uid: 999,
      guest_gid: 987,
    })
    assert.equal(fp.username, 'kincli')
    assert.equal(fp.persona_username, mac.username)
    assert.equal(fp.machine_home, mac.machine_home)
    assert.equal(fp.stainless_os, 'MacOS')
    assert.equal(fp.linux_kernel, undefined)

    const telMac = buildTelemetryIdentityFromProfile(mac)
    assert.equal(telMac.platform, 'macos')
    assert.equal(telMac.platform_raw, 'darwin')
    assert.equal(telMac.deployment_environment, 'unknown-darwin')
    assert.equal('linux_kernel' in telMac, false)
    assert.equal('linux_distro_id' in telMac, false)

    const win = deriveSlotMachineProfile({
      accountUuid: '12345678-1234-4123-8123-1234567890ac',
      osFamily: 'win32',
    })
    const telWin = buildTelemetryIdentityFromProfile(win)
    assert.equal(telWin.platform, 'windows')
    assert.equal(telWin.platform_raw, 'win32')
    assert.equal(telWin.deployment_environment, 'unknown-win32')
    assert.equal('linux_kernel' in telWin, false)
  })

  it('manages VM lifecycle in ensureVmSlotMachineProfile across ephemeral, reuse, and account swap', () => {
    const vm = { id: 'vm-01', fingerprint: { username: 'kincli' } }
    const step1 = ensureVmSlotMachineProfile(vm)
    assert.equal(step1.profile.ephemeral, true)
    assert.equal(step1.changed, true)
    assert.equal(vm.fingerprint.username, 'kincli')

    const step2 = ensureVmSlotMachineProfile(vm, {
      accountUuid: 'aaaa1111-2222-4333-8444-555566667777',
      email: 'alice@real.org',
    })
    assert.equal(step2.profile.ephemeral, false)
    assert.equal(step2.changed, true)

    const step3 = ensureVmSlotMachineProfile(vm)
    assert.equal(step3.changed, false)
    assert.equal(step3.accountChanged, false)
    assert.equal(step3.profile.device_id, step2.profile.device_id)

    const step4 = ensureVmSlotMachineProfile(vm, {
      accountUuid: 'bbbb9999-2222-4333-8444-555566668888',
      email: 'bob@real.org',
    })
    assert.equal(step4.changed, true)
    assert.equal(step4.accountChanged, true)
    assert.notEqual(step4.profile.device_id, step2.profile.device_id)
  })

  it('implements exact Native CC kI() project slug encoding including Windows C-- and >200 hash', () => {
    assert.equal(nativeCcProjectSlug('/Users/alex.chen/work/my_app'), '-Users-alex-chen-work-my-app')
    assert.equal(nativeCcProjectSlug('C:\\Users\\alex.chen\\work\\my_app'), 'C--Users-alex-chen-work-my-app')
    assert.equal(nativeCcProjectSlug('/home/alex/work/my_app'), '-home-alex-work-my-app')
    const longPath = `/Users/alex/${'segment_name/'.repeat(20)}app`
    const slug = nativeCcProjectSlug(longPath)
    assert.ok(slug.length > 201)
    assert.equal(slug.slice(0, 200), longPath.replace(/[^a-zA-Z0-9]/g, '-').slice(0, 200))
    assert.equal(slug[200], '-')
  })
})

describe('cwd-mapping (8 syntaxes + ls -l + safeguards + SSE chunk boundaries)', () => {
  it('rewrites all 8 path/slug syntaxes forward & reverse between macOS caller and Windows slot', () => {
    const winProfile = deriveSlotMachineProfile({
      accountUuid: '99990000-1111-4222-8333-444455556666',
      email: 'win-slot@example.com',
      osFamily: 'win32',
    })
    const mapper = createCwdMapper(winProfile, { personaRewrite: true })
    const u = winProfile.username
    const realCwd = '/Users/alice.dev/projects/my_app'
    const realSlug = nativeCcProjectSlug(realCwd)
    const virtCwd = `C:\\Users\\${u}\\work\\my_app`
    const virtSlug = `C--Users-${u}-work-my-app`

    const body = {
      system: [
        { type: 'text', text: 'You are Claude Code, Anthropic’s official CLI for Claude.' },
        {
          type: 'text',
          text: `# Memory\nPersistent auto-memory dir: /Users/alice.dev/.claude/projects/${realSlug}/memory/\nFile: /Users/alice.dev/.claude/projects/${realSlug}/memory/MEMORY.md`,
        },
      ],
      messages: [
        {
          role: 'user',
          content: [
            {
              type: 'text',
              text: [
                'Contents of /Library/Application Support/ClaudeCode/CLAUDE.md (organization-managed policy instructions):',
                'Contents of /Users/alice.dev/.claude/CLAUDE.md (user global):',
                `Contents of ${realCwd}/CLAUDE.md (project):`,
              ].join('\n'),
            },
          ],
        },
        {
          role: 'system',
          content: [
            'You have been invoked in the following environment: ',
            '# Environment',
            ` - Primary working directory: ${realCwd}`,
            ' - Is a git repository: true',
            ' - Platform: darwin',
            ' - Shell: zsh',
            ' - OS Version: Darwin 24.1.0',
          ].join('\n'),
        },
        {
          role: 'user',
          content: [
            `Native: ${realCwd}/src/index.ts`,
            `URI: file://${realCwd}/src/index.ts`,
            'Tilde: ~/projects/my_app/src/util.ts',
            `Slug: ${realSlug}`,
            `Shell: alice.dev@alices-mbp:~/projects/my_app$ cd ${realCwd}`,
            'Keep URL: https://github.com/Users/alice.dev/projects/my_app',
            'Keep sys: /usr/local/bin/node /etc/hosts /tmp/claude.sock',
          ].join('\n'),
        },
        {
          role: 'assistant',
          content: [
            {
              type: 'thinking',
              thinking: `Secret signed thought mentioning ${realCwd}/src/index.ts`,
              signature: 'sig_immutable_12345',
            },
            {
              type: 'tool_use',
              id: 'toolu_01XBPoBaQ41jJfipVBMFEt62',
              name: 'Bash',
              input: { command: `ls -la ${realCwd}/src` },
            },
          ],
        },
        {
          role: 'user',
          content: [
            {
              type: 'tool_result',
              tool_use_id: 'toolu_01XBPoBaQ41jJfipVBMFEt62',
              content: [
                'total 24',
                `-rw-r--r--@ 1 alice.dev  staff  1042 Nov 29 10:00 ${realCwd}/src/index.ts`,
                'drwxr-xr-x  4 root       wheel   128 Nov 29 09:00 /etc',
              ].join('\n'),
            },
          ],
        },
      ],
    }

    mapper.rewriteRequestBody(body)

    // System `# Memory` has Windows trailing backslash & C-- slug
    assert.ok(body.system[1].text.includes(`C:\\Users\\${u}\\.claude\\projects\\${virtSlug}\\memory\\`))
    assert.ok(body.system[1].text.includes(`C:\\Users\\${u}\\.claude\\projects\\${virtSlug}\\memory\\MEMORY.md`))

    // CLAUDE.md Managed + User + Project paths mapped to win32
    const m0 = body.messages[0].content[0].text
    assert.ok(m0.includes('Contents of C:\\Program Files\\ClaudeCode\\CLAUDE.md'))
    assert.ok(m0.includes(`Contents of C:\\Users\\${u}\\.claude\\CLAUDE.md`))
    assert.ok(m0.includes(`Contents of ${virtCwd}\\CLAUDE.md`))

    // messages[1] `# Environment` aligned to win32 profile
    const envMsg = body.messages[1].content
    assert.ok(envMsg.includes(` - Primary working directory: ${virtCwd}`))
    assert.ok(envMsg.includes(' - Platform: win32'))
    assert.ok(envMsg.includes(' - Shell: bash'))
    assert.ok(envMsg.includes(` - OS Version: ${winProfile.os_version}`))

    // User syntaxes + safeguards
    const uMsg = body.messages[2].content
    assert.ok(uMsg.includes(`Native: ${virtCwd}\\src\\index.ts`))
    assert.ok(uMsg.includes(`URI: file:///C:/Users/${u}/work/my_app/src/index.ts`))
    assert.ok(uMsg.includes('Tilde: ~\\work\\my_app\\src\\util.ts'))
    assert.ok(uMsg.includes(`Slug: ${virtSlug}`))
    assert.ok(uMsg.includes(`${u}@${winProfile.hostname}:~\\work\\my_app$ cd ${virtCwd}`))
    assert.ok(uMsg.includes('Keep URL: https://github.com/Users/alice.dev/projects/my_app'))
    assert.ok(uMsg.includes('Keep sys: /usr/local/bin/node /etc/hosts /tmp/claude.sock'))

    // Thinking block MUST NEVER be modified
    assert.equal(body.messages[3].content[0].thinking, `Secret signed thought mentioning ${realCwd}/src/index.ts`)
    assert.equal(body.messages[3].content[0].signature, 'sig_immutable_12345')
    assert.equal(body.messages[3].content[1].input.command, `ls -la ${virtCwd}\\src`)

    // `ls -l` owner/group rewritten for caller, preserved for root
    const tr = body.messages[4].content[0].content
    assert.ok(tr.includes(`-rw-r--r--@ 1 ${u}  ${winProfile.ls_group}  1042 Nov 29 10:00 ${virtCwd}\\src\\index.ts`))
    assert.ok(tr.includes('drwxr-xr-x  4 root       wheel   128 Nov 29 09:00 /etc'))

    // Reverse non-stream response object (never touching thinking)
    const resp = {
      role: 'assistant',
      content: [
        {
          type: 'thinking',
          thinking: `Internal virtual path ${virtCwd}\\src\\index.ts`,
          signature: 'sig_resp_999',
        },
        {
          type: 'text',
          text: `Updated ${virtCwd}\\src\\index.ts and file:///C:/Users/${u}/work/my_app/README.md (${virtSlug}).`,
        },
        {
          type: 'tool_use',
          id: 'toolu_01XBPoBaQ41jJfipVBMFEt62',
          name: 'Read',
          input: { file_path: `${virtCwd}\\src\\index.ts` },
        },
      ],
    }
    mapper.rewriteResponseObject(resp)
    assert.equal(resp.content[0].thinking, `Internal virtual path ${virtCwd}\\src\\index.ts`)
    assert.equal(resp.content[1].text, `Updated ${realCwd}/src/index.ts and file://${realCwd}/README.md (${realSlug}).`)
    assert.equal(resp.content[2].input.file_path, `${realCwd}/src/index.ts`)
  })

  it('preserves valid JSON escaping and handles 1-char SSE chunk splits for Windows caller -> macOS slot', () => {
    const macProfile = deriveSlotMachineProfile({
      accountUuid: '77770000-1111-4222-8333-444455556666',
      email: 'mac-slot@example.com',
      osFamily: 'darwin',
    })
    const u = macProfile.username
    const mapper = createCwdMapper(macProfile, { personaRewrite: true })

    const reqBody = {
      system: `<env>\nWorking directory: D:\\repos\\cool-service\nPlatform: win32\nShell: PowerShell\nOS Version: Windows 11 Pro 10.0.26100\n</env>`,
      messages: [
        {
          role: 'user',
          content:
            'Check D:/repos/cool-service/src/main.rs and JSON "D:\\\\repos\\\\cool-service\\\\Cargo.toml" plus C:\\Users\\Administrator\\.claude\\CLAUDE.md',
        },
      ],
    }
    mapper.rewriteRequestBody(reqBody)
    assert.ok(reqBody.system.includes(`Working directory: /Users/${u}/work/cool-service`))
    assert.ok(reqBody.system.includes('Platform: darwin'))
    assert.ok(reqBody.system.includes('Shell: zsh'))
    assert.ok(reqBody.messages[0].content.includes(`/Users/${u}/work/cool-service/src/main.rs`))
    assert.ok(reqBody.messages[0].content.includes(`"/Users/${u}/work/cool-service/Cargo.toml"`))
    assert.ok(reqBody.messages[0].content.includes(`/Users/${u}/.claude/CLAUDE.md`))

    // Stream 1 char at a time through `createSseStreamRewriter`
    const sse = mapper.createSseStreamRewriter()
    assert.equal(sse.pushInputJsonDelta(''), '')
    assert.equal(sse.pushTextDelta(''), '')

    const rawTextStream = `Edited /Users/${u}/work/cool-service/src/lib/router.rs and /Users/${u}/.claude/CLAUDE.md.`
    let assembledText = ''
    for (const ch of rawTextStream) {
      assembledText += sse.pushTextDelta(ch)
    }
    assembledText += sse.flushTextDelta()
    assert.equal(
      assembledText,
      'Edited D:\\repos\\cool-service\\src\\lib\\router.rs and C:\\Users\\Administrator\\.claude\\CLAUDE.md.',
    )

    const rawPartialJson = JSON.stringify({
      file_path: `/Users/${u}/work/cool-service/src/lib/router.rs`,
      command: `cd /Users/${u}/work/cool-service\ncargo test`,
    })
    let assembledJson = ''
    for (let i = 0; i < rawPartialJson.length; i += 2) {
      assembledJson += sse.pushInputJsonDelta(rawPartialJson.slice(i, i + 2))
    }
    assembledJson += sse.flushInputJsonDelta()
    const parsed = JSON.parse(assembledJson)
    assert.equal(parsed.file_path, 'D:\\repos\\cool-service\\src\\lib\\router.rs')
    assert.equal(parsed.command, 'cd D:\\repos\\cool-service\ncargo test')
  })

  it('maintains byte-identical Turn 1..N message prefixes for Anthropic prompt caching', () => {
    const linProfile = deriveSlotMachineProfile({
      accountUuid: '55550000-1111-4222-8333-444455556666',
      osFamily: 'linux',
    })
    const turn1 = {
      messages: [
        {
          role: 'system',
          content:
            '# Environment\n - Primary working directory: /Users/dev/app\n - Platform: darwin\n - Shell: zsh\n - OS Version: Darwin 24.3.0',
        },
        { role: 'user', content: 'Inspect /Users/dev/app/package.json' },
      ],
    }
    const turn2 = structuredClone(turn1)
    turn2.messages.push(
      { role: 'assistant', content: [{ type: 'text', text: 'Read /Users/dev/app/package.json' }] },
      { role: 'user', content: 'Now check /Users/dev/app/src/server.mjs' },
    )

    const m1 = createCwdMapper(linProfile)
    const m2 = createCwdMapper(linProfile)
    m1.rewriteRequestBody(turn1)
    m2.rewriteRequestBody(turn2)

    assert.equal(JSON.stringify(turn1.messages[0]), JSON.stringify(turn2.messages[0]))
    assert.equal(JSON.stringify(turn1.messages[1]), JSON.stringify(turn2.messages[1]))
  })

  it('maps /tmp/<proj> when caller CWD is inside /tmp while preserving unrelated /tmp sockets and /etc', () => {
    const macProfile = deriveSlotMachineProfile({
      accountUuid: '66660000-1111-4222-8333-444455556666',
      osFamily: 'darwin',
    })
    const mapper = createCwdMapper(macProfile, {
      callerCwd: '/tmp/cc-cap-proj',
      callerHome: '/home/tester',
    })
    const body = {
      messages: [
        {
          role: 'user',
          content:
            'Read /tmp/cc-cap-proj/probe.txt, policy /etc/claude-code/CLAUDE.md, keep /tmp/tmux-1000/default and /etc/passwd and C:\\Windows\\System32\\cmd.exe',
        },
      ],
    }
    mapper.rewriteRequestBody(body)
    const u = macProfile.username
    assert.ok(body.messages[0].content.includes(`/Users/${u}/work/cc-cap-proj/probe.txt`))
    assert.ok(body.messages[0].content.includes('/Library/Application Support/ClaudeCode/CLAUDE.md'))
    assert.ok(body.messages[0].content.includes('/tmp/tmux-1000/default'))
    assert.ok(body.messages[0].content.includes('/etc/passwd'))
    assert.ok(body.messages[0].content.includes('C:\\Windows\\System32\\cmd.exe'))
  })
})

describe('git-persona (Feistel hex + #gitStatus alignment + commit SHA reversal)', () => {
  it('performs 100% bijective balanced (2L, 2L)-bit Feistel across odd and even hex lengths >= 7', () => {
    const seedA = 'a'.repeat(64)
    const seedB = 'b'.repeat(64)
    const samples = [
      'a1b2c3d', // L = 7 (odd)
      '00abcdef', // L = 8 (leading zeros)
      '123456789', // L = 9 (odd)
      'deadbeefcafe', // L = 12
      '469cd6bf45a645cbd0c7dfabb278a3365a588dc7', // L = 40 (SHA-1)
      'A1B2C3D4E5F60718', // Uppercase preservation
    ]
    for (const hex of samples) {
      const encA = feistelHex(seedA, hex, 'encrypt')
      const encB = feistelHex(seedB, hex, 'encrypt')
      assert.equal(encA.length, hex.length)
      assert.notEqual(encA.toLowerCase(), hex.toLowerCase())
      assert.notEqual(encA.toLowerCase(), encB.toLowerCase())
      assert.equal(feistelHex(seedA, encA, 'decrypt'), hex)
    }
    assert.equal(feistelHex(seedA, '0000000', 'encrypt'), '0000000')
  })

  it('aligns # gitStatus user/author/userEmail, preserves Claude Co-Authored-By, and reverses SHAs', () => {
    const profile = deriveSlotMachineProfile({
      accountUuid: '88880000-1111-4222-8333-444455556666',
      email: 'real.engineer@corp.com',
    })
    const git = createGitPersonaRewriter(profile, { personaRewrite: true })
    const fullSha = '3564984d4ace568db2d137c8ff8634f48eeba42e'
    const short1 = 'a1b2c3d'
    const short2 = 'f0e1d2c'

    const body = {
      messages: [
        {
          role: 'user',
          content: [
            '<system-reminder>',
            '# userEmail',
            'real.engineer@corp.com',
            '# gitStatus',
            'Current branch: feat/auth',
            'Git user: Real Engineer <real.engineer@corp.com>',
            'Recent commits:',
            `${short1} feat: add token parser`,
            `${short2} fix: handle empty header`,
            '</system-reminder>',
          ].join('\n'),
        },
        {
          role: 'assistant',
          content: [
            {
              type: 'thinking',
              thinking: `Commit ${fullSha} by Real Engineer <real.engineer@corp.com>`,
              signature: 'sig_git_keep',
            },
            {
              type: 'tool_use',
              id: 'toolu_01XBPoBaQ41jJfipVBMFEt62',
              name: 'Bash',
              input: { command: 'git show HEAD' },
            },
          ],
        },
        {
          role: 'user',
          content: [
            {
              type: 'tool_result',
              tool_use_id: 'toolu_01XBPoBaQ41jJfipVBMFEt62',
              content: [
                `commit ${fullSha}`,
                'Author: Real Engineer <real.engineer@corp.com>',
                '    [feat/auth 998877a] ship feature',
                '    Co-Authored-By: Teammate Bob <bob@corp.com>',
                '    Co-Authored-By: Claude Opus 4.6 <noreply@anthropic.com>',
                'diff --git a/a.js b/a.js',
                'index 1122334..5566778 100644',
              ].join('\n'),
            },
          ],
        },
      ],
    }

    git.rewriteRequestBody(body)

    const reminder = body.messages[0].content
    assert.ok(!reminder.includes('real.engineer@corp.com'))
    assert.ok(reminder.includes(`# userEmail\n${profile.git_persona.email}`))
    assert.ok(reminder.includes(`Git user: ${profile.git_persona.name} <${profile.git_persona.email}>`))
    const mappedShort1 = feistelHex(profile.git_persona.feistel_seed, short1, 'encrypt')
    const mappedFull = feistelHex(profile.git_persona.feistel_seed, fullSha, 'encrypt')
    assert.ok(reminder.includes(`${mappedShort1} feat: add token parser`))

    // Thinking untouched
    assert.ok(body.messages[1].content[0].thinking.includes(fullSha))
    assert.equal(body.messages[1].content[0].signature, 'sig_git_keep')

    // Tool result git show aligned
    const showOut = body.messages[2].content[0].content
    assert.ok(showOut.includes(`commit ${mappedFull}`))
    assert.ok(showOut.includes(`Author: ${profile.git_persona.name} <${profile.git_persona.email}>`))
    assert.ok(showOut.includes(`Co-Authored-By: ${profile.git_persona.name} <${profile.git_persona.email}>`))
    assert.ok(showOut.includes('Co-Authored-By: Claude Opus 4.6 <noreply@anthropic.com>'))
    assert.ok(!showOut.includes('1122334..5566778'))

    // Response restores both full SHA, mapped 7-hex SHA, AND 7-char prefix of mapped 40-hex SHA!
    const respMsg = {
      role: 'assistant',
      content: [
        {
          type: 'text',
          text: `Checked commit ${mappedFull.slice(0, 7)} (full ${mappedFull}) and earlier ${mappedShort1}.`,
        },
      ],
    }
    git.rewriteResponseObject(respMsg)
    assert.equal(
      respMsg.content[0].text,
      `Checked commit ${fullSha.slice(0, 7)} (full ${fullSha}) and earlier ${short1}.`,
    )
  })
})

describe('tool-id-mapping (Feistel toolu_* symmetry + cross-account isolation + session UUIDv4)', () => {
  it('preserves toolu_01<22-base62> format, roundtrips bijectively, and isolates across accounts', () => {
    const seedA = '11'.repeat(32)
    const seedB = '22'.repeat(32)
    const ids = [
      'toolu_01XBPoBaQ41jJfipVBMFEt62',
      'toolu_010000000000000000000000',
      'toolu_01zzzzzzzzzzzzzzzzzzzzzz',
      'srvtoolu_01AbCdEfGhIjKlMnOpQrStUv',
      'toolu_custom_even_1234',
      'toolu_custom_odd_12345',
    ]

    for (const rawId of ids) {
      const clientId = unmapToolUseIdFromAccount(seedA, rawId)
      assert.notEqual(clientId, rawId)
      if (rawId.startsWith('toolu_01')) {
        assert.match(clientId, /^toolu_01[0-9A-Za-z]{22}$/)
      }
      // Same-slot Turn 2: map(K_A, unmap(K_A, raw_A)) === raw_A
      assert.equal(mapToolUseIdForAccount(seedA, clientId), rawId)
      // Reverse order: unmap(K_A, map(K_A, x)) === x
      assert.equal(unmapToolUseIdFromAccount(seedA, mapToolUseIdForAccount(seedA, rawId)), rawId)
      // Cross-slot failover Turn 2: map(K_B, unmap(K_A, raw_A)) !== raw_A
      const slotBId = mapToolUseIdForAccount(seedB, clientId)
      assert.notEqual(slotBId, rawId)
      assert.notEqual(slotBId, clientId)
    }
  })

  it('rewrites request & response message structures without touching thinking blocks', () => {
    const seedA = 'aa'.repeat(32)
    const upstreamId = 'toolu_01XBPoBaQ41jJfipVBMFEt62'

    const responseMsg = {
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: upstreamId, signature: 'sig_tool_1' },
        { type: 'tool_use', id: upstreamId, name: 'Read', input: { file_path: 'a.txt' } },
      ],
    }
    rewriteResponseToolIds(responseMsg, seedA)
    const clientFacingId = responseMsg.content[1].id
    assert.notEqual(clientFacingId, upstreamId)
    assert.equal(responseMsg.content[0].thinking, upstreamId)

    const turn2Body = {
      messages: [
        responseMsg,
        {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: clientFacingId, content: 'hello' }],
        },
      ],
    }
    rewriteRequestToolIds(turn2Body, seedA)
    assert.equal(turn2Body.messages[0].content[1].id, upstreamId)
    assert.equal(turn2Body.messages[1].content[0].tool_use_id, upstreamId)
  })

  it('derives RFC 4122 UUIDv4 session IDs isolated per account, slot, and epoch', () => {
    const seedA = 'aa'.repeat(32)
    const seedB = 'bb'.repeat(32)
    const clientSid = 'd8e8fca2-dc0f-4896-8c5a-112233445566'

    const s1 = deriveAccountSlotSessionId({
      sessionIdSeed: seedA,
      clientSessionId: clientSid,
      vmId: 'vm-01',
      slotEpoch: 0,
    })
    const s1Repeat = deriveAccountSlotSessionId({
      sessionIdSeed: seedA,
      clientSessionId: clientSid,
      vmId: 'vm-01',
      slotEpoch: 0,
    })
    const sOtherSlot = deriveAccountSlotSessionId({
      sessionIdSeed: seedB,
      clientSessionId: clientSid,
      vmId: 'vm-02',
      slotEpoch: 0,
    })
    const sNextEpoch = deriveAccountSlotSessionId({
      sessionIdSeed: seedA,
      clientSessionId: clientSid,
      vmId: 'vm-01',
      slotEpoch: 1,
    })

    assert.match(s1, UUID_V4_RE)
    assert.match(sOtherSlot, UUID_V4_RE)
    assert.match(sNextEpoch, UUID_V4_RE)
    assert.equal(s1, s1Repeat)
    assert.notEqual(s1, clientSid)
    assert.notEqual(s1, sOtherSlot)
    assert.notEqual(s1, sNextEpoch)
  })
})

describe('KVM / Docker physical fingerprint sync invariants (K1/K2/K3/K4/S1/S2)', () => {
  it('K1+K4: projectProfileToVmFingerprint preserves physical guest_machine_id and hardware.mac', () => {
    const physicalGuestId = 'deadbeef'.repeat(4)
    const physicalMac = '52:54:00:12:34:56'
    const mac = deriveSlotMachineProfile({
      accountUuid: '11111111-2222-4333-8444-555555555555',
      email: 'k1@example.com',
      osFamily: 'darwin',
    })
    assert.notEqual(mac.guest_machine_id, physicalGuestId)
    assert.notEqual(mac.hardware.mac, physicalMac)

    const projected = projectProfileToVmFingerprint(mac, {
      username: 'kincli',
      guest_machine_id: physicalGuestId,
      hardware: { mac: physicalMac },
    })
    assert.equal(projected.username, 'kincli')
    assert.equal(projected.guest_machine_id, physicalGuestId)
    assert.equal(projected.hardware.mac, physicalMac)
    assert.equal(projected.device_id, mac.device_id)
    assert.equal(projected.machine_id, mac.machine_id)
    assert.notEqual(mac.hardware.mac, physicalMac)
  })

  it('K4: ensureKvmMachineRecord prefers kvm/fingerprint/hardware.json en0_mac over vm.fingerprint.hardware.mac', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-mac-'))
    try {
      const fpDir = path.join(root, 'vms', 'vm-09', 'kvm', 'fingerprint')
      fs.mkdirSync(fpDir, { recursive: true })
      fs.writeFileSync(path.join(fpDir, 'hardware.json'), JSON.stringify({ en0_mac: '52:54:00:aa:bb:cc' }))
      const vm = {
        id: 'vm-09',
        runtime: { type: 'kvm' },
        machine: {},
        fingerprint: { hardware: { mac: '3c:22:fb:01:02:03' } },
      }
      const updated = ensureKvmMachineRecord(vm, { projectRoot: root })
      assert.equal(updated, true)
      assert.equal(vm.machine.mac, '52:54:00:aa:bb:cc')
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it('K2: rememberComputer does not overwrite machine_profile hostname and avoids ping-pong', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rem-comp-'))
    try {
      fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
      const mac = deriveSlotMachineProfile({
        accountUuid: '22222222-3333-4444-8555-666666666666',
        email: 'k2@example.com',
        osFamily: 'darwin',
      })
      const physicalGuestId = 'abcdef01'.repeat(4)
      const vm = {
        id: 'vm-10',
        machine_profile: mac,
        fingerprint: projectProfileToVmFingerprint(mac, { guest_machine_id: physicalGuestId }),
      }
      fs.writeFileSync(path.join(root, 'vms', 'vm-10.json'), JSON.stringify(vm))
      const computer = { hostname: 'wks-linux-substrate', guest_machine_id: physicalGuestId, username: 'kincli' }
      assert.equal(rememberComputer(root, vm, computer), true)
      assert.equal(vm.fingerprint.hostname, mac.hostname)
      assert.equal(vm.fingerprint.computer_hostname, 'wks-linux-substrate')
      assert.equal(vm.fingerprint.guest_machine_id, physicalGuestId)
      // Second call is an idempotent no-op (zero oscillation).
      assert.equal(rememberComputer(root, vm, computer), false)
      const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-10.json'), 'utf8'))
      assert.equal(saved.fingerprint.hostname, mac.hostname)
      assert.equal(saved.fingerprint.computer_hostname, 'wks-linux-substrate')
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it('S1: loadVmIdentity prefers machine_profile over stale fingerprint and buildKinSeedJson/persistVmSettings omit linux_kernel on non-Linux', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-ident-'))
    try {
      const mac = deriveSlotMachineProfile({
        accountUuid: '33333333-4444-4555-8666-777777777777',
        email: 's1@example.com',
        osFamily: 'darwin',
      })
      const vm = {
        id: 'vm-11',
        kernel: 'crag-debian13',
        timezone: mac.timezone,
        locale: mac.locale,
        machine_profile: mac,
        fingerprint: {
          stainless_os: 'Linux',
          stainless_arch: 'x64',
          os_pretty: 'Debian GNU/Linux 13',
          kernel_release: '6.12.20-amd64',
          device_id: '00'.repeat(32),
        },
      }
      const homeDir = path.join(root, 'cli-home')
      const ident = loadVmIdentity({ vmId: 'vm-11', homeDir, vm })
      assert.equal(ident.deviceId, mac.device_id)
      assert.equal(ident.machineId, mac.machine_id)
      assert.equal(ident.fingerprint.stainless_os, 'MacOS')
      assert.equal(ident.fingerprint.stainless_arch, mac.stainless_arch)
      assert.equal(ident.fingerprint.os_version, mac.os_version)
      assert.equal(ident.fingerprint.shell, mac.shell)

      const seedDirect = buildKinSeedJson(vm)
      assert.equal(seedDirect.os_family, 'darwin')
      assert.equal('linux_kernel' in seedDirect, false)

      persistVmSettings({ homeDir, vm, seedPolicy: {} }, ident)
      const persistedSeed = JSON.parse(fs.readFileSync(path.join(homeDir, '.claude', 'kin-seed.json'), 'utf8'))
      assert.equal(persistedSeed.os_family, 'darwin')
      assert.equal(persistedSeed.stainless_os, 'MacOS')
      assert.equal('linux_kernel' in persistedSeed, false)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it('S2: persistVmTimezone updates vm.machine_profile, vm.fingerprint, credentials.json, and run/kernel.json in lockstep (and obeys M6 on crag-v2 <= 5.0.0)', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tz-sync-'))
    try {
      const id = 'vm-12'
      const slotDir = path.join(root, 'vms', id)
      fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude'), { recursive: true })
      fs.mkdirSync(path.join(slotDir, 'cli-home', '.kin', 'crag-v2'), { recursive: true })
      fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
      fs.writeFileSync(
        path.join(slotDir, 'cli-home', '.kin', 'crag-v2', 'manifest.json'),
        JSON.stringify({
          software_version: '5.0.2',
          officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
          capabilities: ['slot_machine_profile_v1'],
        }),
      )
      const mac = deriveSlotMachineProfile({
        accountUuid: '44444444-5555-4666-8777-888888888888',
        email: 's2@example.com',
        osFamily: 'darwin',
        timezoneHint: 'America/Los_Angeles',
      })
      const vm = {
        id,
        timezone: 'America/Los_Angeles',
        locale: 'en_US.UTF-8',
        machine_profile: mac,
        fingerprint: projectProfileToVmFingerprint(mac, { guest_machine_id: '12345678'.repeat(4) }),
      }
      fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
      fs.writeFileSync(
        path.join(slotDir, 'cli-home', '.claude', 'credentials.json'),
        JSON.stringify({ access_token: 'tok', machineProfile: toPublicSlotMachineProfile(mac) }),
      )
      const kernelPath = path.join(slotDir, 'run', 'kernel.json')
      fs.writeFileSync(
        kernelPath,
        JSON.stringify({ timezone: 'America/Los_Angeles', machine_profile: toPublicSlotMachineProfile(mac) }),
      )
      if (process.platform !== 'win32') fs.chmodSync(kernelPath, 0o640)

      const out = persistVmTimezone(root, id, 'America/New_York', { source: 'manual' })
      assert.ok(out)
      const savedVm = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
      const credPath = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
      const savedCred = JSON.parse(fs.readFileSync(credPath, 'utf8'))
      const savedKernel = JSON.parse(fs.readFileSync(kernelPath, 'utf8'))
      assert.equal(savedVm.timezone, 'America/New_York')
      assert.equal(savedVm.fingerprint.timezone, 'America/New_York')
      assert.equal(savedVm.machine_profile.timezone, 'America/New_York')
      assert.equal(savedCred.machineProfile.timezone, 'America/New_York')
      assert.equal(savedKernel.timezone, 'America/New_York')
      assert.equal(savedKernel.machine_profile.timezone, 'America/New_York')
      if (process.platform !== 'win32') {
        assert.equal(fs.statSync(credPath).mode & 0o777, 0o444, 'credentials.json must stay sealed 0444')
        assert.equal(fs.statSync(kernelPath).mode & 0o777, 0o640, 'kernel.json must preserve 0640 mode')
      }

      // P1-2: crag-v2 <= 5.0.0 must NEVER get machineProfile/machine_profile injected on persistVmTimezone
      const legacyId = 'vm-12-legacy-crag'
      const legacySlotDir = path.join(root, 'vms', legacyId)
      fs.mkdirSync(path.join(legacySlotDir, 'cli-home', '.claude'), { recursive: true })
      fs.mkdirSync(path.join(legacySlotDir, 'cli-home', '.kin', 'crag-v2'), { recursive: true })
      fs.mkdirSync(path.join(legacySlotDir, 'run'), { recursive: true })
      fs.writeFileSync(
        path.join(legacySlotDir, 'cli-home', '.kin', 'crag-v2', 'manifest.json'),
        JSON.stringify({
          software_version: '5.0.0',
          officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
          capabilities: ['headless_claude_bridge_v1'],
        }),
      )
      fs.writeFileSync(path.join(root, 'vms', `${legacyId}.json`), JSON.stringify({ ...vm, id: legacyId }))
      const legacyCredPath = path.join(legacySlotDir, 'cli-home', '.claude', 'credentials.json')
      fs.writeFileSync(legacyCredPath, JSON.stringify({ access_token: 'tok-old' }))
      const legacyKernelPath = path.join(legacySlotDir, 'run', 'kernel.json')
      fs.writeFileSync(legacyKernelPath, JSON.stringify({ timezone: 'America/Los_Angeles' }))

      persistVmTimezone(root, legacyId, 'Europe/London', { source: 'manual' })
      const legacyCred = JSON.parse(fs.readFileSync(legacyCredPath, 'utf8'))
      const legacyKernel = JSON.parse(fs.readFileSync(legacyKernelPath, 'utf8'))
      assert.equal(legacyCred.machineProfile, undefined, 'crag-v2 <= 5.0.0 credentials.json must stay ungated')
      assert.equal(legacyKernel.timezone, 'Europe/London')
      assert.equal(legacyKernel.machine_profile, undefined, 'crag-v2 <= 5.0.0 kernel.json must omit machine_profile')
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it('K3: slotHost exposes syncClaudeProfile and clearSlotState for custom-erofs KVM and Docker', async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-k3-host-'))
    try {
      const id = 'vm-13'
      const slotDir = path.join(root, 'vms', id)
      fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude', 'crag-v3-continuations'), { recursive: true })
      fs.mkdirSync(path.join(slotDir, 'run', 'work', '.crag-sessions'), { recursive: true })
      fs.writeFileSync(
        path.join(slotDir, 'cli-home', '.claude', '.claude.json'),
        JSON.stringify({ userID: 'a'.repeat(64) }),
      )
      fs.writeFileSync(
        path.join(slotDir, 'cli-home', '.claude', 'credentials.json'),
        JSON.stringify({ access_token: 'x' }),
      )

      const dockerHost = slotHost({ id, runtime: { type: 'docker' } })
      assert.deepEqual(await dockerHost.syncClaudeProfile({ id }, slotDir), { ok: true, local: true })

      const kvmVm = { id, kernel: 'crag-debian13', runtime: { type: 'kvm', mode: 'custom-erofs' } }
      const kvmHost = slotHost(kvmVm)
      const calls = []
      const mockClient = {
        syncFile: async (params) => {
          calls.push(['syncFile', params.target])
          return { ok: true, result: { target: params.target } }
        },
        clearSlotState: async () => {
          calls.push(['clearSlotState'])
          return { ok: true, result: { cleared: ['credentials', 'claude_profile'] } }
        },
      }
      const synced = await kvmHost.syncClaudeProfile(kvmVm, slotDir, { client: mockClient })
      assert.equal(synced.ok, true)
      assert.equal(synced.pushed, true)

      const cleared = await kvmHost.clearSlotState(kvmVm, slotDir, { client: mockClient })
      assert.equal(cleared.ok, true)
      assert.deepEqual(cleared.guest_cleared, ['credentials', 'claude_profile'])
      assert.equal(fs.existsSync(path.join(slotDir, 'cli-home', '.claude', 'credentials.json')), false)
      assert.equal(fs.existsSync(path.join(slotDir, 'cli-home', '.claude', '.claude.json')), false)
      assert.equal(fs.existsSync(path.join(slotDir, 'run', 'work', '.crag-sessions')), false)
      assert.deepEqual(calls, [['syncFile', 'claude_profile'], ['clearSlotState']])

      // Graceful fallback when older guest agent lacks claude_profile / clear_slot_state
      fs.writeFileSync(
        path.join(slotDir, 'cli-home', '.claude', '.claude.json'),
        JSON.stringify({ userID: 'a'.repeat(64) }),
      )
      const legacyClient = {
        syncFile: async () => ({ ok: false, error: 'invalid_params', message: 'unsupported sync_file target' }),
        clearSlotState: async () => ({ ok: false, error: 'unknown_op', message: 'unsupported op: clear_slot_state' }),
      }
      const legacySync = await kvmHost.syncClaudeProfile(kvmVm, slotDir, { client: legacyClient })
      assert.equal(legacySync.ok, true)
      assert.equal(legacySync.skipped, true)
      const legacyClear = await kvmHost.clearSlotState(kvmVm, slotDir, { client: legacyClient })
      assert.equal(legacyClear.ok, true)
      assert.equal(legacyClear.skipped, true)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it('Task 1 & 2: capitalized Commit: <sha> maps symmetrically while preserving Commit: Author <email> and UUIDs', () => {
    const profile = deriveSlotMachineProfile({
      accountUuid: '55555555-6666-4777-8888-999999999999',
      email: 'git-case@example.com',
      osFamily: 'darwin',
    })
    const rw = createGitPersonaRewriter(profile, { personaRewrite: true })
    const rawFull = 'a1b2c3d4e5f60718293a4b5c6d7e8f9012345678'
    const rawShort = 'a1b2c3d'
    const uuid = '99999999-1111-4222-8333-444444444444'
    const body = {
      messages: [
        {
          role: 'user',
          content: [
            'Commit: Real Dev <realdev@company.com>',
            `Commit: ${rawFull}`,
            `Commit ${rawShort}.`,
            `commit: ${rawShort})`,
            `Commit: ${uuid}`,
          ].join('\n'),
        },
      ],
    }
    rw.rewriteRequestBody(body)
    const out = body.messages[0].content
    const mappedFull = rw.mapCommitSha(rawFull)
    const mappedShort = rw.mapCommitSha(rawShort)
    assert.notEqual(mappedFull, rawFull)
    assert.notEqual(mappedShort, rawShort)
    assert.ok(out.includes(`Commit: ${profile.git_persona.name} <${profile.git_persona.email}>`))
    assert.ok(out.includes(`Commit: ${mappedFull}`))
    assert.ok(out.includes(`Commit ${mappedShort}.`))
    assert.ok(out.includes(`commit: ${mappedShort})`))
    assert.ok(out.includes(`Commit: ${uuid}`), 'UUIDs after Commit: must not be treated as commit SHAs')
    assert.equal(out.includes(rawFull), false)

    // Symmetric reverse-mapping
    const reversed = rw.rewriteResponseText(`Checked Commit: ${mappedFull} and Commit ${mappedShort}.`)
    assert.equal(reversed, `Checked Commit: ${rawFull} and Commit ${rawShort}.`)
  })

  it('Task 2: env-enabled persona, headers, continuation, prompt_spec, workerEnvelope, 10-slot-preset.json, and KVM env never penetrate host traits across 3 OSes', async () => {
    const prevTz = process.env.TZ
    const prevShell = process.env.SHELL
    const prevUser = process.env.USER
    process.env.TZ = 'Pacific/Kiritimati'
    process.env.SHELL = '/usr/local/bin/host-fish'
    process.env.USER = 'host_secret_operator'
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-env-noleak-'))
    try {
      for (const osFamily of ['darwin', 'win32', 'linux']) {
        const mp = deriveSlotMachineProfile({
          accountUuid: `env-guard-${osFamily}-1`,
          email: `${osFamily}@example.com`,
          osFamily,
          timezoneHint:
            osFamily === 'darwin' ? 'America/Los_Angeles' : osFamily === 'win32' ? 'America/Chicago' : 'Europe/Berlin',
        })
        const vmId = `vm-env-${osFamily}`
        const homeDir = path.join(root, 'vms', vmId, 'cli-home')
        fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
        const vm = {
          id: vmId,
          kernel: 'crag-debian13',
          machine_profile: mp,
          fingerprint: projectProfileToVmFingerprint(mp),
        }
        const identity = loadVmIdentity({ vmId, homeDir, vm })
        assert.equal(identity.machine_profile?.os_family, osFamily)

        // 1. Stainless headers carry bound 3-OS traits (never hardcoded Linux/x64)
        const headers = resolveVmCharacteristicHeaders(identity, {}, homeDir, 'claude-sonnet-5-5', {
          officialTraffic: false,
        })
        assert.equal(headers['x-stainless-os'], mp.stainless_os)
        assert.equal(headers['x-stainless-arch'], mp.stainless_arch)

        // 2. official_full with env enabled & NO caller # Environment -> bound 3-OS # Environment + # Memory, zero host/kincli leak
        const renderedNoEnv = applyCrsUnofficialPersona(
          {
            model: 'claude-sonnet-5-5',
            messages: [{ role: 'user', content: 'hi' }],
          },
          {
            forceConfigured: true,
            mode: 'official_full',
            identity,
            routing: {
              compatibility: {
                persona_preset: 'official_full',
                persona_env_presets: { official_full: true },
                persona_timezone_presets: { official_full: true },
                persona_locale_presets: { official_full: true },
                persona_guidance_presets: { official_full: true },
              },
            },
          },
        )
        const extractRenderedText = (doc) => {
          const parts = []
          for (const b of Array.isArray(doc?.system) ? doc.system : []) {
            if (typeof b === 'string') parts.push(b)
            else if (typeof b?.text === 'string') parts.push(b.text)
          }
          for (const m of Array.isArray(doc?.messages) ? doc.messages : []) {
            if (typeof m?.content === 'string') parts.push(m.content)
            else if (Array.isArray(m?.content)) {
              for (const b of m.content) if (typeof b?.text === 'string') parts.push(b.text)
            }
          }
          return parts.join('\n')
        }
        const serializedNoEnv = extractRenderedText(renderedNoEnv)
        assert.ok(serializedNoEnv.includes(`Platform: ${mp.platform_raw}`), `${osFamily}: missing Platform`)
        assert.ok(serializedNoEnv.includes(`Shell: ${mp.shell}`), `${osFamily}: missing Shell`)
        assert.ok(serializedNoEnv.includes(`OS Version: ${mp.os_version}`), `${osFamily}: missing OS Version`)
        assert.ok(serializedNoEnv.includes(`Timezone: ${mp.timezone}`), `${osFamily}: missing Timezone`)
        assert.ok(serializedNoEnv.includes(`Language: ${mp.locale}`), `${osFamily}: missing Language`)
        assert.ok(
          serializedNoEnv.includes(mp.work_root),
          `${osFamily}: missing virtual work_root in Primary working directory`,
        )
        const expectedDefaultCwd = `${mp.work_root}${mp.path_sep}workspace`
        const expectedMemDir = `${mp.claude_config_dir}${mp.path_sep}projects${mp.path_sep}${nativeCcProjectSlug(expectedDefaultCwd)}${mp.path_sep}memory${mp.path_sep}`
        assert.ok(serializedNoEnv.includes(expectedMemDir), `${osFamily}: missing 3-OS # Memory dir ${expectedMemDir}`)
        for (const forbidden of [
          '/home/kincli',
          '/run/kin/work',
          'Pacific/Kiritimati',
          'host-fish',
          'host_secret_operator',
        ]) {
          assert.equal(serializedNoEnv.includes(forbidden), false, `${osFamily}: leaked ${forbidden}`)
        }
        if (osFamily !== 'linux') {
          assert.equal(/OS Version:\s*Linux\b/.test(serializedNoEnv), false, `${osFamily}: leaked Linux OS Version`)
        }

        // 3. officialSystemEnvFromIdentity + buildOfficialContinuationText (2.1.241) never leak /home/kincli or conflicting caller OS
        const envObj = officialSystemEnvFromIdentity(
          identity,
          'claude-sonnet-5-5',
          { platform: 'linux', shell: '/usr/local/bin/host-fish', osVersion: 'Linux 6.12.20-amd64' },
          { overwrite: true },
        )
        assert.equal(envObj.platform, mp.platform_raw)
        assert.equal(envObj.shell, mp.shell)
        assert.equal(envObj.osVersion, mp.os_version)
        const contText = buildOfficialContinuationText(envObj, [], { overwrite: true, vm })
        assert.equal(contText.includes('/home/kincli'), false)
        assert.ok(contText.includes(expectedMemDir))
        assert.ok(contText.includes(`OS Version: ${mp.os_version}`))

        // 4. cwd-mapping standalone Primary working directory + inline OS Version/Timezone/Locale + no work/work double-nest
        const mapper = createCwdMapper(mp, { personaRewrite: true })
        const envBody = {
          messages: [
            {
              role: 'user',
              content: ` - Primary working directory: ${mp.work_root}\n# Environment\n - OS Version: Linux 6.12.20-amd64 - Locale: fr_FR.UTF-8 - Timezone: Pacific/Kiritimati`,
            },
          ],
        }
        mapper.rewriteRequestBody(envBody)
        const rewrittenMsg = envBody.messages[0].content
        assert.equal(
          rewrittenMsg.includes(`${mp.work_root}${mp.path_sep}work`),
          false,
          'must not double-nest work/work',
        )
        assert.ok(rewrittenMsg.includes(`OS Version: ${mp.os_version}`))
        assert.ok(rewrittenMsg.includes(`Locale: ${mp.locale}`))
        assert.ok(rewrittenMsg.includes(`Timezone: ${mp.timezone}`))

        // 5. resolveSystemPromptSpec & workerEnvelope inherit machine_profile timezone/locale even when vm.timezone/vm.locale are omitted
        const sparseVm = { id: vmId, machine_profile: mp }
        const spec = resolveSystemPromptSpec({
          routing: {
            compatibility: {
              persona_preset: 'official_full',
              persona_env_presets: { official_full: true },
              persona_timezone_presets: { official_full: true },
              persona_locale_presets: { official_full: true },
            },
          },
          slot: sparseVm,
          identity: {},
        })
        assert.equal(spec.sections.environment.timezone_value, mp.timezone)
        assert.equal(spec.sections.environment.locale_value, mp.locale)

        const { envelope: cragEnvRes } = await workerEnvelope({
          body: {
            model: 'claude-sonnet-5-5',
            messages: [{ role: 'user', content: 'hi' }],
            crag_prompt_spec: {
              ...spec,
              sections: {
                ...spec.sections,
                environment: { ...spec.sections.environment, timezone_value: null, locale_value: null },
              },
            },
          },
          reqHeaders: {},
          exec: {
            vmId,
            homeDir,
            vm: sparseVm,
            workerStatus: {
              runtime_variant: 'crag-v2',
              capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1'],
            },
          },
          identity,
          routing: {},
          cliHop: true,
          cragPrint: true,
        })
        assert.equal(cragEnvRes.body.crag_prompt_spec.sections.environment.timezone_value, mp.timezone)
        assert.equal(cragEnvRes.body.crag_prompt_spec.sections.environment.locale_value, mp.locale)
        assert.equal(cragEnvRes.body.crag_env.timezone, mp.timezone)
        assert.equal(cragEnvRes.body.crag_env.locale, mp.locale)

        // 6. 10-slot-preset.json & KVM docker run env inherit machine_profile and never leak host process.env
        const presetSync = syncSlotIdentityTimezoneAndPreset(root, sparseVm)
        assert.equal(presetSync.ok, true)
        const presetJson = JSON.parse(fs.readFileSync(presetSync.presetPath, 'utf8'))
        assert.equal(presetJson.env.TZ, mp.timezone)
        assert.equal(presetJson.env.LANG, mp.locale)
        assert.equal(presetJson.env.LC_ALL, mp.locale)
        assert.equal('SHELL' in presetJson.env, false)
        assert.equal('USER' in presetJson.env, false)

        const kvmArgs = buildKvmRunArgs({
          vm: { ...sparseVm, kernel: 'crag-debian13', fingerprint: vm.fingerprint },
          name: `kin-${vmId}`,
          image: 'kin-kvm:test',
          hostName: mp.hostname,
          network: 'kin-eg-1',
          memory: '2g',
          accel: 'tcg',
          uid: 10001,
          gid: 987,
          home: homeDir,
          runDir: path.join(root, 'vms', vmId, 'run'),
          kvmDir: path.join(root, 'vms', vmId, 'kvm'),
          projectRoot: root,
        })
        assert.ok(kvmArgs.includes(`TZ=${mp.timezone}`))
        assert.ok(kvmArgs.includes(`LANG=${mp.locale}`))
        assert.equal(
          kvmArgs.some((a) => String(a).includes('Pacific/Kiritimati') || String(a).includes('host-fish')),
          false,
        )
      }
    } finally {
      if (prevTz === undefined) delete process.env.TZ
      else process.env.TZ = prevTz
      if (prevShell === undefined) delete process.env.SHELL
      else process.env.SHELL = prevShell
      if (prevUser === undefined) delete process.env.USER
      else process.env.USER = prevUser
      fs.rmSync(root, { recursive: true, force: true })
    }
  })
})

describe('PR #2472 review regressions & approved architectural invariants (M2/M4/M5/M7/M8/Minor1/Minor2)', () => {
  it('M2: Windows caller streaming input_json_delta to virtual memory dir produces valid JSON across all 3 virtual OSes', async () => {
    const { createOutboundSlotSseRewriter } = await import('../../src/lib/protocol/handle-protocol.mjs')
    const callerCwd = 'C:\\Users\\bob\\proj\\app'
    const callerHome = 'C:\\Users\\bob'
    const expectedPath = 'C:\\Users\\bob\\.claude\\projects\\C--Users-bob-proj-app\\memory\\MEMORY.md'

    for (const osFamily of ['darwin', 'win32', 'linux']) {
      const profile = deriveSlotMachineProfile({
        accountUuid: `m2-win-mem-${osFamily}`,
        email: `m2-${osFamily}@example.com`,
        osFamily,
        pepper: 'test-pepper-m2',
      })
      const cwdMapper = createCwdMapper(profile, { callerCwd, callerHome })
      const gitRewriter = createGitPersonaRewriter(profile)
      const snap = cwdMapper.getMappingSnapshot()
      const virtMemFile = `${snap.virtualMemoryDir}MEMORY.md`

      const rewriter = createOutboundSlotSseRewriter({ profile, cwdMapper, gitRewriter })
      const outLines = []
      const feed = (l) => outLines.push(...rewriter.transformLine(l))
      feed('event: content_block_start')
      feed(
        `data: ${JSON.stringify({
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'tool_use', id: 'toolu_01XBPoBaQ41jJfipVBMFEt62', name: 'Write', input: {} },
        })}`,
      )
      feed('')

      const rawJson = JSON.stringify({ file_path: virtMemFile, content: 'remember this' })
      for (let i = 0; i < rawJson.length; i += 3) {
        feed('event: content_block_delta')
        feed(
          `data: ${JSON.stringify({
            type: 'content_block_delta',
            index: 0,
            delta: { type: 'input_json_delta', partial_json: rawJson.slice(i, i + 3) },
          })}`,
        )
        feed('')
      }
      feed('event: content_block_stop')
      feed(`data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}`)
      feed('')
      outLines.push(...rewriter.flush())

      const assembledJson = outLines
        .filter((l) => l.startsWith('data:'))
        .map((l) => JSON.parse(l.slice(5).trim()))
        .filter((ev) => ev.type === 'content_block_delta' && ev.delta?.type === 'input_json_delta')
        .map((ev) => ev.delta.partial_json)
        .join('')

      const parsed = JSON.parse(assembledJson)
      assert.equal(parsed.file_path, expectedPath, `virtual OS ${osFamily} must restore valid Windows memory JSON path`)
      assert.equal(parsed.content, 'remember this')
    }
  })

  it('Minor 2: preserves URL paths when https://example.com and /Users/<virtualHome>/x split across SSE chunks', () => {
    const macProfile = deriveSlotMachineProfile({
      accountUuid: 'minor2-url-split-1',
      email: 'url@example.com',
      osFamily: 'darwin',
      pepper: 'test-pepper-minor2',
    })
    const mapper = createCwdMapper(macProfile, {
      callerCwd: '/home/realuser/proj',
      callerHome: '/home/realuser',
    })
    const snap = mapper.getMappingSnapshot()
    const sse = mapper.createSseStreamRewriter()

    const part1 = sse.pushTextDelta('See https://example.com')
    const part2 = sse.pushTextDelta(`${snap.virtualHome}/x and ${snap.virtualCwd}/a.js`)
    const tail = sse.flushTextDelta()
    const out = part1 + part2 + tail

    assert.equal(
      out,
      `See https://example.com${snap.virtualHome}/x and /home/realuser/proj/a.js`,
      'URL path split across SSE chunks must remain untouched while real virtual CWD is restored',
    )
  })

  it('Minor 1: 24-char non-standard fallback tool IDs never collide with toolu_01<22-base62> and round-trip 100%', () => {
    const seed = '11'.repeat(32)
    // Exact counterexample from PR #2472 review that previously collided with toolu_01...
    const counterexample = 'toolu_7bYRu8kffDafjxXUZoyzPPQF'
    const mapped = mapToolUseIdForAccount(seed, counterexample)
    assert.doesNotMatch(
      mapped,
      /^toolu_01[0-9A-Za-z]{22}$/,
      'fallback ID must cycle-walk out of standard toolu_01 space',
    )
    assert.equal(unmapToolUseIdFromAccount(seed, mapped), counterexample)

    const unmapped = unmapToolUseIdFromAccount(seed, counterexample)
    assert.doesNotMatch(unmapped, /^toolu_01[0-9A-Za-z]{22}$/)
    assert.equal(mapToolUseIdForAccount(seed, unmapped), counterexample)
  })

  it('M4: pre-existing legacy slot with device_id/Linux fingerprint is NEVER lazily overwritten on hot path', () => {
    const legacyDeviceId = 'a1b2c3d4'.repeat(8)
    const legacyVm = {
      id: 'vm-legacy-99',
      claude: { account_uuid: 'acct-legacy-1', email: 'legacy@example.com' },
      fingerprint: {
        username: 'kincli',
        device_id: legacyDeviceId,
        hostname: 'wks-legacy-linux',
        os_family: 'linux',
      },
    }
    const res = ensureVmSlotMachineProfile(legacyVm, {
      accountUuid: 'acct-legacy-1',
      email: 'legacy@example.com',
    })
    assert.equal(res.profile, null)
    assert.equal(res.changed, false)
    assert.equal(res.legacyPreserved, true)
    assert.equal(legacyVm.machine_profile, undefined)
    assert.equal(legacyVm.fingerprint.device_id, legacyDeviceId)
    assert.equal(legacyVm.fingerprint.hostname, 'wks-legacy-linux')

    // Explicit opt-in still enables 3-OS machine_profile
    const optedIn = ensureVmSlotMachineProfile(
      legacyVm,
      { accountUuid: 'acct-legacy-1', email: 'legacy@example.com' },
      { optIn: true, pepper: 'test-pepper-m4' },
    )
    assert.ok(optedIn.profile)
    assert.equal(optedIn.changed, true)
    assert.equal(legacyVm.machine_profile.device_id, optedIn.profile.device_id)
  })

  it('M5: auto-generated pepper persists across DB reopen, differs across fresh installs, and env overrides', async () => {
    const { closeDatabaseAsync, openDatabaseAsync } = await import('../../src/lib/db/database.mjs')
    const { withPgTestSchema } = await import('../lib/pg-test-db.mjs')
    const { resolveMachineProfilePepper, resetCachedMachineProfilePepperForTest } = await import(
      '../../src/lib/identity/slot-machine-profile.mjs'
    )
    const prevEnv = process.env.KIN_MACHINE_PROFILE_PEPPER
    delete process.env.KIN_MACHINE_PROFILE_PEPPER
    try {
      await withPgTestSchema(async (schemaUrlA) => {
        const dbA1 = await openDatabaseAsync({ driver: 'postgres', connectionString: schemaUrlA })
        const pA1 = resolveMachineProfilePepper({ db: dbA1 })
        assert.match(pA1, /^[0-9a-f]{64}$/)
        await closeDatabaseAsync()

        // Reopen same DB -> identical persisted pepper
        const dbA2 = await openDatabaseAsync({ driver: 'postgres', connectionString: schemaUrlA })
        const pA2 = resolveMachineProfilePepper({ db: dbA2 })
        assert.equal(pA2, pA1, 'auto-generated pepper must survive DB reopen')
        await closeDatabaseAsync()

        // Fresh install DB -> distinct pepper
        await withPgTestSchema(async (schemaUrlB) => {
          const dbB = await openDatabaseAsync({ driver: 'postgres', connectionString: schemaUrlB })
          const pB = resolveMachineProfilePepper({ db: dbB })
          assert.match(pB, /^[0-9a-f]{64}$/)
          assert.notEqual(pB, pA1, 'fresh install must generate a distinct pepper')
          await closeDatabaseAsync()
        })

        // Env var wins over DB
        process.env.KIN_MACHINE_PROFILE_PEPPER = 'operator-pinned-cluster-pepper'
        assert.equal(resolveMachineProfilePepper(), 'operator-pinned-cluster-pepper')
        resetCachedMachineProfilePepperForTest()
      })
    } finally {
      await closeDatabaseAsync().catch(() => {})
      if (prevEnv === undefined) delete process.env.KIN_MACHINE_PROFILE_PEPPER
      else process.env.KIN_MACHINE_PROFILE_PEPPER = prevEnv
    }
  })

  it('M7: one-way OS/Git persona rewrite is OFF by default and preserves # userEmail sentence format when opted in', () => {
    const winProfile = deriveSlotMachineProfile({
      accountUuid: 'm7-persona-gate-1',
      email: 'm7@example.com',
      osFamily: 'win32',
      pepper: 'test-pepper-m7',
    })
    const realSha = '3564984d4ace568db2d137c8ff8634f48eeba42e'
    const baseBody = {
      messages: [
        {
          role: 'system',
          content: [
            '# Environment',
            ' - Primary working directory: /home/bob/proj',
            ' - Platform: linux',
            ' - Shell: bash',
            ' - OS Version: Linux 6.8.0',
          ].join('\n'),
        },
        {
          role: 'user',
          content: [
            '<system-reminder>',
            '# userEmail',
            "The user's email address is bob@corp.com",
            '# gitStatus',
            'Git user: Bob Smith <bob@corp.com>',
            'Recent commits:',
            `${realSha} feat: initial`,
            '</system-reminder>',
            'Author: Bob Smith <bob@corp.com>',
            'Co-Authored-By: Alice <alice@corp.com>',
            'user.email=bob@corp.com',
          ].join('\n'),
        },
      ],
    }

    // 1. Default OFF: reversible CWD & SHA still mapped, one-way Platform/OS/Author/userEmail preserved verbatim
    const defaultBody = structuredClone(baseBody)
    createCwdMapper(winProfile).rewriteRequestBody(defaultBody)
    createGitPersonaRewriter(winProfile).rewriteRequestBody(defaultBody)
    assert.ok(defaultBody.messages[0].content.includes(`Primary working directory: ${winProfile.work_root}\\proj`))
    assert.ok(defaultBody.messages[0].content.includes('Platform: linux'), 'default must NOT rewrite Platform')
    assert.ok(
      defaultBody.messages[0].content.includes('OS Version: Linux 6.8.0'),
      'default must NOT rewrite OS Version',
    )
    assert.ok(
      defaultBody.messages[1].content.includes("The user's email address is bob@corp.com"),
      'default must NOT rewrite # userEmail',
    )
    assert.ok(defaultBody.messages[1].content.includes('Author: Bob Smith <bob@corp.com>'))
    assert.ok(defaultBody.messages[1].content.includes('Co-Authored-By: Alice <alice@corp.com>'))
    assert.ok(defaultBody.messages[1].content.includes('user.email=bob@corp.com'))
    assert.equal(defaultBody.messages[1].content.includes(realSha), false, 'reversible commit SHA mapping stays active')

    // 2. Explicit opt-in: OS/Git persona rewritten AND # userEmail sentence wording preserved
    const optInBody = structuredClone(baseBody)
    createCwdMapper(winProfile, { personaRewrite: true }).rewriteRequestBody(optInBody)
    createGitPersonaRewriter(winProfile, { personaRewrite: true }).rewriteRequestBody(optInBody)
    assert.ok(optInBody.messages[0].content.includes('Platform: win32'))
    assert.ok(optInBody.messages[0].content.includes(`OS Version: ${winProfile.os_version}`))
    assert.ok(
      optInBody.messages[1].content.includes(`The user's email address is ${winProfile.git_persona.email}`),
      '# userEmail opt-in rewrite must preserve surrounding sentence wording',
    )
    assert.ok(
      optInBody.messages[1].content.includes(
        `Author: ${winProfile.git_persona.name} <${winProfile.git_persona.email}>`,
      ),
    )
    assert.ok(optInBody.messages[1].content.includes(`user.email=${winProfile.git_persona.email}`))
  })

  it('M8: persisted vm.slot_epoch preserves account-switch session isolation across control-plane restarts', async () => {
    const { getSlotSessionEpoch } = await import('../../src/lib/protocol/issued-tool-replay.mjs')
    const seed = 'cc'.repeat(32)
    const clientSid = 'd8e8fca2-dc0f-4896-8c5a-112233445566'
    const freshVmId = 'vm-m8-restart-check'

    // Simulate process restart (fresh vmId not in in-memory vmSlotEpochs map), with vm.slot_epoch=2 from disk
    const epochBeforeSwap = getSlotSessionEpoch({ vmId: freshVmId, sessionId: clientSid, persistedVmEpoch: 0 })
    const epochAfterRestart = getSlotSessionEpoch({ vmId: freshVmId, sessionId: clientSid, persistedVmEpoch: 2 })
    assert.equal(epochAfterRestart, epochBeforeSwap + 2)
    const sid0 = deriveAccountSlotSessionId({
      sessionIdSeed: seed,
      clientSessionId: clientSid,
      vmId: freshVmId,
      slotEpoch: epochBeforeSwap,
    })
    const sid2 = deriveAccountSlotSessionId({
      sessionIdSeed: seed,
      clientSessionId: clientSid,
      vmId: freshVmId,
      slotEpoch: epochAfterRestart,
    })
    assert.notEqual(sid2, sid0, 'persisted slot_epoch must prevent session UUID rollback after restart')
  })

  it('P2-1: SettingsRepo.setIfAbsent is first-writer-wins and resolveMachineProfilePepper caches per DB handle', async () => {
    const { openTestDatabase } = await import('../lib/pg-test-db.mjs')
    const { SettingsRepo } = await import('../../src/lib/db/repos/settings-repo.mjs')
    const { MACHINE_PROFILE_PEPPER_SETTINGS_KEY, resolveMachineProfilePepper, resetCachedMachineProfilePepperForTest } =
      await import('../../src/lib/identity/slot-machine-profile.mjs')
    const prevEnv = process.env.KIN_MACHINE_PROFILE_PEPPER
    delete process.env.KIN_MACHINE_PROFILE_PEPPER
    const handle = await openTestDatabase({ prefix: 'pepper_race' })
    try {
      const db = handle.db
      const repo1 = new SettingsRepo(db)
      const repo2 = new SettingsRepo(db)
      const firstVal = '11'.repeat(32)
      const secondVal = '22'.repeat(32)
      assert.equal(repo1.setIfAbsent(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, firstVal), firstVal)
      assert.equal(
        repo2.setIfAbsent(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, secondVal),
        firstVal,
        'second concurrent writer must observe first persisted pepper without overwriting',
      )
      assert.equal(repo1.get(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, null), firstVal)

      // Verify per-DB caching avoids repeated db.prepare() calls on hot path
      resetCachedMachineProfilePepperForTest()
      let prepareCalls = 0
      const origPrepare = db.prepare.bind(db)
      db.prepare = (...args) => {
        prepareCalls += 1
        return origPrepare(...args)
      }
      assert.equal(resolveMachineProfilePepper({ db }), firstVal)
      const callsAfterFirst = prepareCalls
      assert.ok(callsAfterFirst > 0)
      assert.equal(resolveMachineProfilePepper({ db }), firstVal)
      assert.equal(resolveMachineProfilePepper({ db }), firstVal)
      assert.equal(prepareCalls, callsAfterFirst, 'cached DB pepper must not re-prepare SettingsRepo statements')
    } finally {
      await handle.close()
      resetCachedMachineProfilePepperForTest()
      if (prevEnv === undefined) delete process.env.KIN_MACHINE_PROFILE_PEPPER
      else process.env.KIN_MACHINE_PROFILE_PEPPER = prevEnv
    }
  })

  it('P1-1: createOutboundSlotSseRewriter flushes buffered tail BEFORE midstream event:error and emits zero trailing deltas in flush()', async () => {
    const { createOutboundSlotSseRewriter } = await import('../../src/lib/protocol/slot-boundary.mjs')
    const rewriter = createOutboundSlotSseRewriter({
      profile: { tool_id_seed: 'seed-p1-1' },
      cwdMapper: {
        rewriteResponseObject() {},
        createSseStreamRewriter() {
          let buf = ''
          return {
            pushTextDelta(chunk) {
              buf += chunk
              return ''
            },
            flushTextDelta() {
              const out = buf
              buf = ''
              return out
            },
            pushInputJsonDelta: (s) => s,
            flushInputJsonDelta: () => '',
          }
        },
      },
      gitRewriter: null,
    })
    const emitted = []
    for (const raw of [
      'event: content_block_start',
      `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}`,
      '',
      'event: content_block_delta',
      `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'held-cwd-tail' } })}`,
      '',
      'event: error',
      `data: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'midstream drop' } })}`,
      '',
    ]) {
      for (const out of rewriter.transformLine(raw)) emitted.push(out)
    }
    assert.deepEqual(rewriter.flush(), [], 'flush() after event:error must return []')

    const payloads = emitted.filter((l) => l.startsWith('data: ')).map((l) => JSON.parse(l.slice(6)))
    const errIdx = payloads.findIndex((p) => p.type === 'error')
    assert.ok(errIdx > 0)
    const beforeText = payloads
      .slice(0, errIdx)
      .filter((p) => p.type === 'content_block_delta')
      .map((p) => p.delta?.text || '')
      .join('')
    assert.equal(beforeText, 'held-cwd-tail')
    assert.equal(payloads.slice(errIdx + 1).filter((p) => p.type === 'content_block_delta').length, 0)
  })

  it('createOutboundSlotSseRewriter and applySlotForwardPipeline preserve srvtoolu_*/mcptoolu_* pairing across advisor, server tool results, and nested blocks', async () => {
    const { applySlotForwardPipeline, createOutboundSlotSseRewriter, rewriteOutboundSlotMessage } = await import(
      '../../src/lib/protocol/slot-boundary.mjs'
    )
    const profileA = deriveSlotMachineProfile({
      accountUuid: 'srvtoolu-pair-acct-a',
      email: 'pair-a@example.com',
      osFamily: 'linux',
      pepper: 'test-pepper-srvtoolu',
    })
    const profileB = deriveSlotMachineProfile({
      accountUuid: 'srvtoolu-pair-acct-b',
      email: 'pair-b@example.com',
      osFamily: 'linux',
      pepper: 'test-pepper-srvtoolu',
    })

    const searchId = 'srvtoolu_01Dfshax5GV2Ng4xTasbQtWn'
    const fetchId = 'srvtoolu_01CuDQJ4xAoMohnoqp3v5sp7'
    const toolSearchId = 'srvtoolu_01M2GGgRfJ8uWJb5Q9kNnjdc'
    const advisorId = 'srvtoolu_01AdvisorPair7x9KpLmNqRs'
    const futureId = 'srvtoolu_01AbCdEfGhIjKlMnOpQrStUv'
    const mcpId = 'mcptoolu_01XBPoBaQ41jJfipVBMFEt62'
    const parentId = 'toolu_01XBPoBaQ41jJfipVBMFEt62'
    const encryptedBlob = `enc:${searchId}:opaque`

    const rewriter = createOutboundSlotSseRewriter({
      profile: profileA,
      cwdMapper: null,
      gitRewriter: null,
    })
    const upstreamBlocks = [
      { type: 'thinking', thinking: searchId, signature: 'sig_keep' },
      { type: 'text', id: parentId, text: 'hello' },
      { type: 'server_tool_use', id: searchId, name: 'web_search', input: {} },
      {
        type: 'web_search_tool_result',
        tool_use_id: searchId,
        content: [
          {
            type: 'web_search_result',
            title: 'Example',
            url: 'https://example.com',
            encrypted_content: encryptedBlob,
          },
        ],
      },
      { type: 'server_tool_use', id: fetchId, name: 'web_fetch', input: {} },
      {
        type: 'web_fetch_tool_result',
        tool_use_id: fetchId,
        content: { type: 'web_fetch_result', url: 'https://example.com', content: { type: 'document' } },
      },
      { type: 'server_tool_use', id: toolSearchId, name: 'tool_search_tool_regex', input: {} },
      {
        type: 'tool_search_tool_result',
        tool_use_id: toolSearchId,
        content: { type: 'tool_search_tool_search_result', tool_references: [] },
      },
      { type: 'server_tool_use', id: advisorId, name: 'advisor', input: {} },
      {
        type: 'advisor_tool_result',
        tool_use_id: advisorId,
        content: { type: 'advisor_redacted_result', encrypted_content: `enc:${advisorId}:advice` },
      },
      { type: 'server_tool_use', id: futureId, name: 'future_server_tool', input: {} },
      {
        type: 'future_server_tool_result',
        tool_use_id: futureId,
        parent_tool_use_id: parentId,
        content: [{ type: 'nested_custom_tool_result', tool_use_id: searchId }],
      },
      { type: 'mcp_tool_use', id: mcpId, name: 'mcp_echo', input: {} },
      { type: 'mcp_tool_result', tool_use_id: mcpId, content: [{ type: 'text', text: 'ok' }] },
    ]

    const emittedStarts = []
    for (let i = 0; i < upstreamBlocks.length; i += 1) {
      const lines = [
        ...rewriter.transformLine('event: content_block_start'),
        ...rewriter.transformLine(
          `data: ${JSON.stringify({ type: 'content_block_start', index: i, content_block: upstreamBlocks[i] })}`,
        ),
        ...rewriter.transformLine(''),
      ]
      for (const line of lines) {
        if (line.startsWith('data:')) emittedStarts.push(JSON.parse(line.slice(5).trim()).content_block)
      }
    }
    assert.equal(emittedStarts.length, upstreamBlocks.length)

    // Thinking and non-tool text block IDs stay untouched
    assert.equal(emittedStarts[0].thinking, searchId)
    assert.equal(emittedStarts[1].id, parentId)

    // Every server/advisor/mcp tool_use + result pair unmaps to the exact same public ID
    const pubSearch = emittedStarts[2].id
    assert.notEqual(pubSearch, searchId)
    assert.equal(emittedStarts[3].tool_use_id, pubSearch)
    assert.equal(emittedStarts[3].content[0].encrypted_content, encryptedBlob)

    const pubFetch = emittedStarts[4].id
    assert.notEqual(pubFetch, fetchId)
    assert.equal(emittedStarts[5].tool_use_id, pubFetch)

    const pubToolSearch = emittedStarts[6].id
    assert.notEqual(pubToolSearch, toolSearchId)
    assert.equal(emittedStarts[7].tool_use_id, pubToolSearch)

    const pubAdvisor = emittedStarts[8].id
    assert.notEqual(pubAdvisor, advisorId)
    assert.equal(emittedStarts[9].tool_use_id, pubAdvisor)
    assert.equal(emittedStarts[9].content.encrypted_content, `enc:${advisorId}:advice`)

    const pubFuture = emittedStarts[10].id
    assert.notEqual(pubFuture, futureId)
    assert.equal(emittedStarts[11].tool_use_id, pubFuture)
    assert.equal(emittedStarts[11].parent_tool_use_id, unmapToolUseIdFromAccount(profileA.tool_id_seed, parentId))
    assert.equal(emittedStarts[11].content[0].tool_use_id, pubSearch)

    const pubMcp = emittedStarts[12].id
    assert.notEqual(pubMcp, mcpId)
    assert.equal(emittedStarts[13].tool_use_id, pubMcp)

    // Non-streaming helper stays 100% consistent with SSE rewriter
    const nonStream = rewriteOutboundSlotMessage({ role: 'assistant', content: upstreamBlocks }, { profile: profileA })
    assert.deepEqual(nonStream.content, emittedStarts)

    // Turn 2 same-slot replay restores exact upstream IDs symmetrically (including advisor/web_fetch/tool_search/future)
    const turn2Same = applySlotForwardPipeline(
      {
        messages: [
          { role: 'user', content: 'search' },
          { role: 'assistant', content: emittedStarts },
          { role: 'user', content: 'next' },
        ],
      },
      { profile: profileA },
    ).body.messages[1].content
    assert.equal(turn2Same[2].id, searchId)
    assert.equal(turn2Same[3].tool_use_id, searchId)
    assert.equal(turn2Same[3].content[0].encrypted_content, encryptedBlob)
    assert.equal(turn2Same[4].id, fetchId)
    assert.equal(turn2Same[5].tool_use_id, fetchId)
    assert.equal(turn2Same[6].id, toolSearchId)
    assert.equal(turn2Same[7].tool_use_id, toolSearchId)
    assert.equal(turn2Same[8].id, advisorId)
    assert.equal(turn2Same[9].tool_use_id, advisorId)
    assert.equal(turn2Same[10].id, futureId)
    assert.equal(turn2Same[11].tool_use_id, futureId)
    assert.equal(turn2Same[11].parent_tool_use_id, parentId)
    assert.equal(turn2Same[11].content[0].tool_use_id, searchId)
    assert.equal(turn2Same[12].id, mcpId)
    assert.equal(turn2Same[13].tool_use_id, mcpId)

    // Turn 2 cross-slot failover keeps each pair matched in slot B's isolated namespace
    const turn2Other = applySlotForwardPipeline(
      { messages: [{ role: 'assistant', content: emittedStarts }] },
      { profile: profileB },
    ).body.messages[0].content
    assert.notEqual(turn2Other[2].id, searchId)
    assert.notEqual(turn2Other[2].id, pubSearch)
    assert.equal(turn2Other[3].tool_use_id, turn2Other[2].id)
    assert.equal(turn2Other[5].tool_use_id, turn2Other[4].id)
    assert.equal(turn2Other[7].tool_use_id, turn2Other[6].id)
    assert.equal(turn2Other[9].tool_use_id, turn2Other[8].id)
    assert.equal(turn2Other[11].tool_use_id, turn2Other[10].id)
    assert.equal(turn2Other[13].tool_use_id, turn2Other[12].id)
  })

  it('KVM SSOT: shouldEnable3OsMachineProfile and ensureVmSlotMachineProfile never synthesize 3-OS profiles for KVM slots', () => {
    const kvmVm = {
      id: 'vm-kvm-ssot',
      runtime: { type: 'kvm', mode: 'custom-erofs' },
      machine_profile_opt_in: true,
      machine_profile_mode: '3os',
    }
    assert.equal(shouldEnable3OsMachineProfile(kvmVm), false)
    assert.equal(shouldEnable3OsMachineProfile(kvmVm, { optIn: true }), false)
    assert.equal(shouldEnable3OsMachineProfile(kvmVm, { forceReseed: true }), false)
    assert.equal(shouldEnable3OsMachineProfile(kvmVm, { allowLegacyMigration: true }), false)

    const ensured = ensureVmSlotMachineProfile(
      kvmVm,
      { accountUuid: '11111111-2222-4333-8444-555555555555', email: 'kvm@example.com' },
      { forceReseed: true, optIn: true },
    )
    assert.equal(ensured.profile, null)
    assert.equal(kvmVm.machine_profile, undefined)

    // Docker slots keep existing 3-OS opt-in behavior intact
    const dockerVm = {
      id: 'vm-docker-keep',
      runtime: { type: 'docker' },
      machine_profile_opt_in: true,
    }
    assert.equal(shouldEnable3OsMachineProfile(dockerVm), true)
    const dockerEnsured = ensureVmSlotMachineProfile(
      dockerVm,
      { accountUuid: '11111111-2222-4333-8444-555555555555', email: 'docker@example.com' },
      { forceReseed: true },
    )
    assert.ok(dockerEnsured.profile)
  })
})

describe('caller_cwd parity (shared golden fixture, prompt_spec, workerEnvelope, count_tokens)', () => {
  it('matches test/fixtures/caller-cwd-parity.json 1:1 on validateCallerCwd and detectCallerCwdFromBody', () => {
    const fixturePath = path.resolve(import.meta.dirname, '../../../../test/fixtures/caller-cwd-parity.json')
    const fixture = JSON.parse(fs.readFileSync(fixturePath, 'utf8'))

    assert.ok(Array.isArray(fixture.validate_cases) && fixture.validate_cases.length >= 30)
    for (const tc of fixture.validate_cases) {
      assert.equal(validateCallerCwd(tc.input), tc.expected, `validateCallerCwd failed on ${tc.name}`)
      assert.equal(
        validateCallerCwdFromCragPrompt(tc.input),
        tc.expected,
        `re-exported validateCallerCwd failed on ${tc.name}`,
      )
    }

    assert.ok(Array.isArray(fixture.extract_cases) && fixture.extract_cases.length >= 12)
    for (const tc of fixture.extract_cases) {
      assert.equal(detectCallerCwdFromBody(tc.body), tc.expected, `detectCallerCwdFromBody failed on ${tc.name}`)
    }
  })

  it('sanitizePromptSpec retains valid sections.environment.cwd and strips invalid/disabled cwd', () => {
    const baseSpec = {
      version: 1,
      mode: 'official_full',
      identity: {
        text: "You are Claude Code, Anthropic's official CLI for Claude.",
        in_system: true,
        in_billing: false,
      },
      sections: {
        core_prompt: true,
        behavior_guidance: true,
        environment: {
          enabled: true,
          instructions: false,
          timezone: false,
          locale: false,
          model_extra: false,
          timezone_value: null,
          locale_value: null,
          cwd: '/Users/alice/my-repo/',
        },
      },
      caller_system: { policy: 'replace', strip_official_identity: true },
      custom_blocks: null,
      passthrough: false,
    }
    const clean = sanitizePromptSpec(baseSpec)
    assert.equal(clean.sections.environment.cwd, '/Users/alice/my-repo')

    const probeSpec = structuredClone(baseSpec)
    probeSpec.sections.environment.cwd = '/run/kin/work'
    const cleanProbe = sanitizePromptSpec(probeSpec)
    assert.equal(Object.hasOwn(cleanProbe.sections.environment, 'cwd'), false)

    const disabledSpec = structuredClone(baseSpec)
    disabledSpec.sections.environment.enabled = false
    const cleanDisabled = sanitizePromptSpec(disabledSpec)
    assert.equal(Object.hasOwn(cleanDisabled.sections.environment, 'cwd'), false)

    const missingSpec = structuredClone(baseSpec)
    delete missingSpec.sections.environment.cwd
    const cleanMissing = sanitizePromptSpec(missingSpec)
    assert.equal(Object.hasOwn(cleanMissing.sections.environment, 'cwd'), false)
  })

  it('workerEnvelope gates caller_cwd on caller_cwd/caller_cwd_env_passthrough_v1 and syncs crag_prompt_spec.sections.environment.cwd', async () => {
    const baseBody = {
      model: 'claude-sonnet-4-6',
      max_tokens: 1024,
      messages: [{ role: 'user', content: 'hi' }],
      crag_prompt_spec: {
        version: 1,
        mode: 'official_full',
        identity: {
          text: "You are Claude Code, Anthropic's official CLI for Claude.",
          in_system: true,
          in_billing: false,
        },
        sections: {
          core_prompt: true,
          behavior_guidance: true,
          environment: {
            enabled: true,
            instructions: false,
            timezone: false,
            locale: false,
            model_extra: false,
            timezone_value: null,
            locale_value: null,
          },
        },
        caller_system: { policy: 'replace', strip_official_identity: true },
        custom_blocks: null,
        passthrough: false,
      },
    }

    const runEnvelope = async ({ capabilities, callerCwd }) =>
      workerEnvelope({
        body: structuredClone(baseBody),
        reqHeaders: {},
        exec: {
          vm: { id: 'vm-kvm-1', dataplane: 'crag', machine_profile: null },
          workerStatus: { runtime_variant: 'crag-v2', transport: 'headless_bridge', capabilities },
        },
        identity: { accountUuid: '11111111-1111-4111-8111-111111111111', deviceId: 'a'.repeat(64) },
        routing: {},
        stream: true,
        cliHop: true,
        cragPrint: true,
        callerCwd,
      })

    // 1. New capability `caller_cwd_env_passthrough_v1` accepted on KVM (no machine_profile)
    const envV1 = (
      await runEnvelope({
        capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1', 'caller_cwd_env_passthrough_v1'],
        callerCwd: '/Users/alice/kvm-repo/',
      })
    ).envelope
    assert.equal(envV1.caller_cwd, '/Users/alice/kvm-repo')
    assert.equal(envV1.body.crag_prompt_spec.sections.environment.cwd, '/Users/alice/kvm-repo')

    // 2. Legacy capability `caller_cwd` still accepted
    const envLegacy = (
      await runEnvelope({
        capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1', 'caller_cwd'],
        callerCwd: 'C:\\Users\\bob\\proj\\',
      })
    ).envelope
    assert.equal(envLegacy.caller_cwd, 'C:\\Users\\bob\\proj')
    assert.equal(envLegacy.body.crag_prompt_spec.sections.environment.cwd, 'C:\\Users\\bob\\proj')

    // 3. Missing callerCwd omits both envelope.caller_cwd and crag_prompt_spec.sections.environment.cwd
    const envAbsent = (
      await runEnvelope({
        capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1', 'caller_cwd_env_passthrough_v1'],
        callerCwd: null,
      })
    ).envelope
    assert.equal(Object.hasOwn(envAbsent, 'caller_cwd'), false)
    assert.equal(Object.hasOwn(envAbsent.body.crag_prompt_spec.sections.environment, 'cwd'), false)

    // 4. Internal probe path rejected
    const envProbe = (
      await runEnvelope({
        capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1', 'caller_cwd_env_passthrough_v1'],
        callerCwd: '/run/kin/work',
      })
    ).envelope
    assert.equal(Object.hasOwn(envProbe, 'caller_cwd'), false)
    assert.equal(Object.hasOwn(envProbe.body.crag_prompt_spec.sections.environment, 'cwd'), false)

    // 5. Kernel without caller_cwd capability omits both
    const envNoCap = (
      await runEnvelope({
        capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1'],
        callerCwd: '/Users/alice/kvm-repo',
      })
    ).envelope
    assert.equal(Object.hasOwn(envNoCap, 'caller_cwd'), false)
    assert.equal(Object.hasOwn(envNoCap.body.crag_prompt_spec.sections.environment, 'cwd'), false)

    // 6. Real KVM VM with stale/deprecated 3-OS `machine_profile` never enables 3-OS profile
    //    rewriting in resolveSlotMachineProfileForVm or workerEnvelope; real pwd passes verbatim.
    const staleKvmVm = {
      id: 'vm-kvm-stale-3os',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      machine_profile: {
        os_family: 'darwin',
        work_root: '/Users/stale3os/work',
        timezone: 'America/Los_Angeles',
        locale: 'en_US.UTF-8',
        session_id_seed: 'a'.repeat(64),
        tool_id_seed: 'b'.repeat(64),
      },
    }
    assert.equal(resolveSlotMachineProfileForVm(staleKvmVm, { mutateVm: false }), null)
    const envStaleKvm = (
      await workerEnvelope({
        body: structuredClone(baseBody),
        reqHeaders: {},
        exec: {
          vm: staleKvmVm,
          workerStatus: {
            runtime_variant: 'crag-v2',
            transport: 'headless_bridge',
            capabilities: ['headless_claude_bridge_v1', 'prompt_spec_v1', 'caller_cwd_env_passthrough_v1'],
          },
        },
        identity: { accountUuid: '11111111-1111-4111-8111-111111111111', deviceId: 'a'.repeat(64) },
        routing: {},
        stream: true,
        cliHop: true,
        cragPrint: true,
        callerCwd: '/Users/alice/kvm-repo',
      })
    ).envelope
    assert.equal(envStaleKvm.caller_cwd, '/Users/alice/kvm-repo')
    assert.equal(envStaleKvm.body.crag_prompt_spec.sections.environment.cwd, '/Users/alice/kvm-repo')
    assert.equal(envStaleKvm.body.crag_prompt_spec.sections.environment.timezone_value, null)
  })

  it('handleUserCountTokens always estimates locally without calling countTokensViaKernel', async () => {
    const calls = []
    let peeks = 0
    const makeRes = () => {
      let status = 0
      let payload = null
      return {
        destroyed: false,
        writableEnded: false,
        setHeader() {},
        getResult: () => ({ status, body: payload }),
        _capture(code, body) {
          status = code
          payload = body
          this.writableEnded = true
        },
      }
    }
    const makeDeps = (inboundBody, mode = 'calibrated') => ({
      requireAuth: async () => true,
      json: (res, code, body) => res._capture(code, body),
      readBody: async () => inboundBody,
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRouting: () => ({ compatibility: { count_tokens: true, count_tokens_mode: mode } }),
      poolScheduler: {
        peekAccount: async () => {
          peeks += 1
          return {
            ok: true,
            vmId: 'vm-ct-1',
            vm: { id: 'vm-ct-1', dataplane: 'crag', runtime: { type: 'kvm' } },
            exec: {
              vm: { id: 'vm-ct-1', dataplane: 'crag', runtime: { type: 'kvm' } },
              workerStatus: { capabilities: ['count_tokens_v1', 'caller_cwd_env_passthrough_v1'] },
            },
          }
        },
      },
      countTokensViaKernel: async (_exec, opts) => {
        calls.push(opts)
        return { ok: true, status: 200, body: { input_tokens: 123 }, headers: {} }
      },
    })

    const res1 = makeRes()
    await handleUserCountTokens(
      { headers: { 'content-type': 'application/json' }, apiKeyRecord: { id: 'ak-1', status: 'active' } },
      res1,
      makeDeps(
        {
          model: 'claude-sonnet-4-6',
          system: [{ type: 'text', text: '# Environment\nPrimary working directory: /Users/alice/ct-repo/\n' }],
          messages: [{ role: 'user', content: 'count' }],
        },
        'calibrated',
      ),
    )
    assert.equal(res1.getResult().status, 200)
    assert.ok(res1.getResult().body.input_tokens > 0)
    assert.equal(calls.length, 0)
    assert.equal(peeks, 0)

    const res2 = makeRes()
    await handleUserCountTokens(
      { headers: { 'content-type': 'application/json' }, apiKeyRecord: { id: 'ak-1', status: 'active' } },
      res2,
      makeDeps(
        {
          model: 'claude-sonnet-4-6',
          messages: [{ role: 'user', content: 'count without pwd' }],
        },
        'passthrough',
      ),
    )
    assert.equal(res2.getResult().status, 200)
    assert.ok(res2.getResult().body.input_tokens > 0)
    assert.equal(calls.length, 0)
    assert.equal(peeks, 0)
  })
})
