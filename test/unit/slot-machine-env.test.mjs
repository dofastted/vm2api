import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { describe, it } from 'node:test'
import { createCwdMapper } from '../../src/lib/identity/cwd-mapping.mjs'
import { createGitPersonaRewriter, feistelHex } from '../../src/lib/identity/git-persona.mjs'
import { rememberComputer } from '../../src/lib/identity/slot-computer.mjs'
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
import { ensureKvmMachineRecord } from '../../src/lib/vm/kvm-machine.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { persistVmTimezone } from '../../src/lib/vm/vm-registry.mjs'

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
    const mapper = createCwdMapper(winProfile)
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
    const mapper = createCwdMapper(macProfile)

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
    const git = createGitPersonaRewriter(profile)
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

  it('S2: persistVmTimezone updates vm.machine_profile, vm.fingerprint, credentials.json, and run/kernel.json in lockstep', () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tz-sync-'))
    try {
      const id = 'vm-12'
      const slotDir = path.join(root, 'vms', id)
      fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude'), { recursive: true })
      fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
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
})
