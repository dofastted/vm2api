import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { scanDirectoryForSecrets } from '../../tools/os-image/verify-os-image-secrets.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const KVM_DIR = path.join(REPO_ROOT, 'docker', 'kin-kvm')
const LOAD_HW_PLAN = path.join(KVM_DIR, 'load-hw-plan.sh')
const KVM_ENTRY = path.join(KVM_DIR, 'kin-kvm-entry')
const GUEST_INIT = path.join(KVM_DIR, 'guest', 'kin-guest-init')
const SLOT_AGENT = path.join(KVM_DIR, 'guest', 'kin-slot-agent')
const KERNEL_RELAY = path.join(KVM_DIR, 'guest', 'kin-kernel-relay.py')
const SSHD_CONFIG = path.join(KVM_DIR, 'guest', 'sshd_config.kin')
const KVM_DOCKERFILE = path.join(KVM_DIR, 'Dockerfile')
const OS_DOCKERFILE = path.join(REPO_ROOT, 'docker', 'kin-os', 'debian-13', 'Dockerfile')
const BUILD_OS_SCRIPT = path.join(REPO_ROOT, 'tools', 'os-image', 'build-custom-debian13-os.sh')

const SAMPLE_UUID = '4d2a1b3c-5e6f-4789-9abc-def012345678'
const SAMPLE_SMBIOS_ARGS = [
  '-uuid',
  SAMPLE_UUID,
  '-smbios',
  'type=0,vendor=LENOVO,version=M47KT32A,date=03/14/2023,release=1.50,uefi=on',
  '-smbios',
  `type=1,manufacturer=LENOVO,product=11T30025US,version=ThinkCentre M70q Gen 3,serial=PCN12345,uuid=${SAMPLE_UUID},sku=LENOVO_MT_11T3,family=ThinkCentre`,
  '-smbios',
  'type=2,manufacturer=LENOVO,product=32E2,version=SDK0T76463 WIN,serial=L1HFM3E1234,asset=LN2304ABCD,location=System Board',
  '-smbios',
  'type=3,manufacturer=LENOVO,version=ThinkCentre Tiny,serial=PCN12345,asset=TK2314ABCD,sku=11T3-TINY',
  '-smbios',
  'type=4,sock_pfx=LGA1700,manufacturer=Intel(R) Corporation,version=12th Gen Intel(R) Core(TM) i5-12400T,serial=CPU2314ABCDEF01,asset=PROC-23ABCD,part=CM8071504650506,max-speed=4200,current-speed=1800',
  '-smbios',
  'type=17,loc_pfx=ChannelA-DIMM0,bank=BANK 0,manufacturer=Samsung,serial=3A7F91C4,asset=DIMM0023ABCD,part=M471A2K43EB1-CWE,speed=3200',
  '',
].join('\n')

const unixTest = process.platform === 'win32' ? test.skip : test

unixTest('load-hw-plan.sh safely parses hardware.json without eval and validates SMBIOS whitelist', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-hw-plan-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

  const marker = path.join(tmp, 'pwned')
  const trickySerial = `SN 1 $(touch ${marker})`
  fs.writeFileSync(
    path.join(tmp, 'hardware.json'),
    JSON.stringify({
      cpu_family: 6,
      cpu_model: 158,
      cpu_stepping: 0,
      logical_cpus: 4,
      ram_mb: 1024,
      en0_mac: '98:fa:9b:12:34:56',
      disk_serial: trickySerial,
    }),
  )
  fs.writeFileSync(
    path.join(tmp, 'bad.json'),
    JSON.stringify({
      en0_mac: '01:22:fb:f9:50:9d',
      disk_serial: 'BAD,COMMA',
    }),
  )
  fs.writeFileSync(path.join(tmp, 'good.args'), SAMPLE_SMBIOS_ARGS)
  fs.writeFileSync(path.join(tmp, 'injected.args'), '-chardev\nsocket,id=pwn,path=/tmp/pwn\n')

  const out = execFileSync(
    '/bin/bash',
    [
      '-ceu',
      `
      source "$1"
      export KIN_KVM_HOST_CPU_VENDOR="intel"
      export KIN_KVM_ACCEL="kvm"
      CPU_MODEL=""
      KIN_KVM_MEMORY_MB=""
      KIN_KVM_VCPUS=""
      KIN_KVM_MAC=""
      KIN_KVM_DISK_SERIAL=""
      load_hw_plan "$2/hardware.json"
      test ! -e "$3"
      python3 - "$CPU_MODEL" "$KIN_KVM_MEMORY_MB" "$KIN_KVM_VCPUS" "$KIN_KVM_MAC" "$KIN_KVM_DISK_SERIAL" "$not_applied" <<'PY'
import json, sys
print(json.dumps({
    "cpu": sys.argv[1],
    "mem": sys.argv[2],
    "vcpus": sys.argv[3],
    "mac": sys.argv[4],
    "serial": sys.argv[5],
    "not_applied": sys.argv[6],
}))
PY
      KIN_KVM_MAC=""
      KIN_KVM_DISK_SERIAL=""
      load_hw_plan "$2/bad.json"
      test -z "$KIN_KVM_MAC"
      test -z "$KIN_KVM_DISK_SERIAL"
      load_smbios_args "$2/good.args"
      test "\${#FP_SMBIOS[@]}" -eq 14
      if load_smbios_args "$2/injected.args" 2>/dev/null; then
        echo "expected injected.args to be rejected" >&2
        exit 1
      fi
      `,
      '--',
      LOAD_HW_PLAN,
      tmp,
      marker,
    ],
    { encoding: 'utf8' },
  )

  const parsed = JSON.parse(out.trim())
  assert.equal(parsed.cpu, 'max,kvm=off,-hypervisor,-vmx,family=6,model=158,stepping=0')
  assert.equal(parsed.mem, '1024')
  assert.equal(parsed.vcpus, '4')
  assert.equal(parsed.mac, '98:fa:9b:12:34:56')
  assert.equal(parsed.serial, trickySerial)
  assert.equal(parsed.not_applied, 'smc_version,rom_hex')
  assert.equal(fs.existsSync(marker), false)
})

function runEntryDryRun(tmp, extraEnv = {}) {
  const slotKvm = path.join(tmp, 'slot-kvm')
  const slotRun = path.join(tmp, 'slot-run')
  const slotHome = path.join(tmp, 'slot-home')
  const fpDir = path.join(slotKvm, 'fingerprint')
  const storeDir = path.join(tmp, 'store')
  const fakeBin = path.join(tmp, 'fake-bin')
  fs.mkdirSync(fpDir, { recursive: true })
  fs.mkdirSync(storeDir, { recursive: true })
  fs.mkdirSync(fakeBin, { recursive: true })

  fs.writeFileSync(path.join(fpDir, 'qemu-smbios.args'), SAMPLE_SMBIOS_ARGS)
  fs.writeFileSync(
    path.join(fpDir, 'hardware.json'),
    JSON.stringify({
      cpu_family: 6,
      cpu_model: 151,
      cpu_stepping: 5,
      logical_cpus: 4,
      ram_mb: 1024,
      en0_mac: '98:fa:9b:aa:bb:cc',
      disk_serial: 'S649NX0T04123456',
    }),
  )
  const fakeVirtiofsd = path.join(fakeBin, 'virtiofsd')
  fs.writeFileSync(fakeVirtiofsd, '#!/bin/sh\nexit 0\n', { mode: 0o755 })

  const env = {
    ...process.env,
    KIN_KVM_DRY_RUN: '1',
    KIN_KVM_SLOT_KVM: slotKvm,
    KIN_KVM_SLOT_RUN: slotRun,
    KIN_KVM_SLOT_HOME: slotHome,
    KIN_KVM_LOAD_HW_PLAN: LOAD_HW_PLAN,
    KIN_KVM_SMBIOS_ARGS_FILE: path.join(fpDir, 'qemu-smbios.args'),
    KIN_KVM_HW_PLAN_FILE: path.join(fpDir, 'hardware.json'),
    KIN_KVM_STORE_DIR: storeDir,
    KIN_KVM_VIRTIOFSD_BIN: fakeVirtiofsd,
    KIN_VM_ID: 'vm-p2-test',
    KIN_KVM_UID: '1000',
    KIN_KVM_GID: '1000',
    KIN_KVM_MEMORY_MB: '1024',
    KIN_KVM_VCPUS: '2',
    KIN_KVM_DISK_GB: '1',
    KIN_KVM_CPU_MODEL: 'host',
    KIN_KVM_MAC: '98:fa:9b:00:00:01',
    KIN_KVM_DISK_SERIAL: 'KIN0001',
    KIN_KVM_HOSTNAME: 'thinkcentre-123456',
    KIN_KVM_MACHINE_ID: '0123456789abcdef0123456789abcdef',
    KIN_KVM_ACCEL: 'kvm',
    KIN_KVM_HOST_CPU_VENDOR: 'intel',
    KIN_KVM_SMBIOS_MANUFACTURER: 'LENOVO',
    KIN_KVM_SMBIOS_PRODUCT: '11T30025US',
    KIN_KVM_SMBIOS_VERSION: '1.0',
    KIN_KVM_SMBIOS_FAMILY: 'ThinkCentre',
    KIN_KVM_SMBIOS_SERIAL: 'PCN12345',
    KIN_KVM_SMBIOS_UUID: SAMPLE_UUID,
    KIN_AGENT_TOKEN: 'a'.repeat(64),
    ...extraEnv,
  }
  const res = spawnSync('/bin/bash', [KVM_ENTRY], { env, encoding: 'utf8' })
  assert.equal(res.status, 0, `kin-kvm-entry dry-run failed:\n${res.stderr}`)
  return JSON.parse(res.stdout.trim())
}

unixTest(
  'kin-kvm-entry custom-erofs builds virtiofs + vsock + full SMBIOS + offline ext4 + zero 9p/KSM/cloud-init',
  (t) => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-erofs-vsock-'))
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

    const plan = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
    })

    assert.equal(plan.mode, 'custom-erofs')
    assert.equal(plan.store_mode, 'virtiofs')
    assert.equal(plan.transport, 'vsock')
    assert.equal(plan.agent_token_in_env, false, 'KIN_AGENT_TOKEN must be scrubbed before launching child processes')
    assert.equal(fs.existsSync(plan.state_disk), true, 'offline mke2fs slot-state.ext4 must be created')
    assert.equal(fs.statSync(plan.state_disk).size, 1024 ** 3, 'default slot-state.ext4 must be 1 GiB')
    const slotKey = path.join(tmp, 'slot-kvm', 'id_ed25519')
    const slotPub = path.join(tmp, 'slot-kvm', 'id_ed25519.pub')
    assert.equal(fs.existsSync(slotKey), true, 'ensure_key must generate per-slot id_ed25519 for kin-guest-exec')
    assert.equal(fs.existsSync(slotPub), true, 'ensure_key must generate per-slot id_ed25519.pub')

    // Inspect offline slot-state.ext4 layout when debugfs is installed on the host.
    const dbg = spawnSync('debugfs', ['-R', 'ls -l /home', plan.state_disk], { encoding: 'utf8' })
    if (dbg.status === 0) {
      assert.match(dbg.stdout, /\.claude\b/)
      assert.match(dbg.stdout, /\.claude\.json\b/)
      const dbgSsh = execFileSync('debugfs', ['-R', 'ls -l /ssh', plan.state_disk], { encoding: 'utf8' })
      assert.match(dbgSsh, /authorized_keys\b/)
      assert.match(dbgSsh, /ssh_host_ed25519_key\b/)
      const authKeys = execFileSync('debugfs', ['-R', 'cat /ssh/authorized_keys', plan.state_disk], {
        encoding: 'utf8',
      })
      assert.equal(authKeys.trim(), fs.readFileSync(slotPub, 'utf8').trim())
    }

    // Second boot with existing slot-state.ext4 must ALSO scrub KIN_AGENT_TOKEN before spawning QEMU/virtiofsd.
    const planReuse = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
    })
    assert.equal(
      planReuse.agent_token_in_env,
      false,
      'KIN_AGENT_TOKEN must be scrubbed even when slot-state.ext4 already exists',
    )

    const joined = plan.qemu.join(' ')
    assert.match(joined, /-machine q35,mem-merge=off/)
    assert.match(joined, /rootfstype=erofs ro init=\/usr\/local\/sbin\/kin-guest-init net\.ifnames=0 biosdevname=0/)
    assert.match(joined, /memory-backend-memfd,id=mem0,size=1024M,share=on/)
    assert.match(joined, /-m 1024 -smp 2\b/)
    assert.match(joined, /vhost-user-fs-pci,queue-size=1024,chardev=char_kinstore,tag=kinstore/)
    assert.match(joined, /user,id=net0,hostfwd=tcp:127\.0\.0\.1:2222-:22\b/)
    assert.match(joined, /vhost-vsock-pci,id=vsock0,guest-cid=1042/)
    assert.match(joined, new RegExp(`-uuid ${SAMPLE_UUID}`))
    for (const ty of ['type=0,', 'type=1,', 'type=2,', 'type=3,', 'type=4,']) {
      assert.ok(
        plan.qemu.some((arg) => arg.startsWith(ty)),
        `missing SMBIOS ${ty}`,
      )
    }
    assert.ok(
      !plan.qemu.some((arg) => arg.startsWith('type=17,')),
      'a 1024M slot drops the OEM SMBIOS Type 17 so QEMU derives it from -m',
    )
    assert.doesNotMatch(joined, /virtio-9p-pci/)
    assert.doesNotMatch(joined, /seed\.iso/)
    assert.ok(plan.virtiofsd.includes('--readonly'))
    assert.ok(plan.virtiofsd.includes('--sandbox=none'))
    assert.match(plan.socat_kernel.join(' '), /VSOCK-CONNECT:1042:7070/)
    assert.match(plan.socat_agent.join(' '), /VSOCK-CONNECT:1042:7071/)

    // Hardware profile with 16 GiB RAM / 12 vCPU must be clamped to host slot ceiling, dropping its 16 GiB SMBIOS Type 17.
    const bigHw = path.join(tmp, 'big-hardware.json')
    fs.writeFileSync(
      bigHw,
      JSON.stringify({
        cpu_family: 6,
        cpu_model: 154,
        cpu_stepping: 3,
        logical_cpus: 12,
        ram_mb: 16384,
        en0_mac: 'a0:d3:c1:17:5f:53',
        disk_serial: 'S649NX0T04999999',
      }),
    )
    const clamped = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_HW_PLAN_FILE: bigHw,
      KIN_KVM_MEMORY_MB: '1536',
      KIN_KVM_VCPUS: '2',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
    })
    const clampedJoined = clamped.qemu.join(' ')
    assert.match(clampedJoined, /-cpu max,kvm=off,-hypervisor,-vmx,family=6,model=154,stepping=3\b/)
    assert.match(clampedJoined, /-m 1536 -smp 2\b/)
    assert.match(clampedJoined, /memory-backend-memfd,id=mem0,size=1536M,share=on/)
    assert.ok(
      !clamped.qemu.some((arg) => arg.startsWith('type=17,')),
      'a clamped slot must drop the mismatched OEM SMBIOS Type 17',
    )
  },
)

unixTest(
  'kin-kvm-entry custom-erofs falls back cleanly to virtio-blk + virtio-serial when vsock/virtiofs unavailable',
  (t) => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-erofs-fallback-'))
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

    const storeBlk = path.join(tmp, 'store.erofs')
    fs.writeFileSync(storeBlk, 'stub-erofs')

    const plan = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_ACCEL: 'tcg',
      KIN_KVM_STORE_MODE: 'virtio-blk',
      KIN_KVM_STORE_BLK_IMAGE: storeBlk,
      KIN_KVM_VSOCK_CID: '1043',
    })

    assert.equal(plan.mode, 'custom-erofs')
    assert.equal(plan.store_mode, 'virtio-blk')
    assert.equal(plan.transport, 'virtio-serial')

    const joined = plan.qemu.join(' ')
    assert.match(joined, /id=store0,format=raw,readonly=on/)
    assert.match(joined, /virtio-blk-pci,drive=store0,serial=kinstore/)
    assert.match(joined, /user,id=net0,hostfwd=tcp:127\.0\.0\.1:2222-:22,hostfwd=tcp:127\.0\.0\.1:7070-:7070\b/)
    assert.match(joined, /virtio-serial-pci,id=vserial0/)
    assert.match(joined, /virtserialport,bus=vserial0\.0,chardev=char_agent,name=kin\.agent\.0/)
    assert.doesNotMatch(joined, /vhost-vsock-pci/)
    assert.doesNotMatch(joined, /vhost-user-fs-pci/)
    assert.doesNotMatch(joined, /virtio-9p-pci/)
  },
)

unixTest('kin-kvm-entry legacy mode stays 100% backward compatible while supporting full qemu-smbios.args', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-legacy-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

  const plan = runEntryDryRun(tmp, {
    KIN_KVM_MODE: 'legacy',
    KIN_KVM_APPLY_HW_PLAN: '0',
    // Above the 4096M pruning line the OEM Type 17 DIMMs pass through unchanged.
    KIN_KVM_MEMORY_MB: '8192',
  })

  assert.equal(plan.mode, 'legacy')
  const joined = plan.qemu.join(' ')
  assert.match(joined, /disk\.qcow2/)
  assert.match(joined, /seed\.iso/)
  assert.match(joined, /virtio-9p-pci,fsdev=fs_home,mount_tag=kinhome/)
  assert.ok(plan.qemu.some((arg) => arg.startsWith('type=17,')))
})

test('Dockerfile, kin-guest-init, and build-custom-debian13-os.sh align with Phase 2 EROFS and secret gate', (t) => {
  const dockerfile = fs.readFileSync(KVM_DOCKERFILE, 'utf8')
  assert.match(dockerfile, /^FROM debian:trixie-slim/m)
  for (const pkg of ['virtiofsd', 'erofs-utils', 'e2fsprogs']) {
    assert.match(dockerfile, new RegExp(`\\b${pkg}\\b`))
  }
  assert.match(dockerfile, /load-hw-plan\.sh/)
  assert.match(dockerfile, /kin-guest-init/)
  assert.match(dockerfile, /kin-slot-agent/)
  assert.match(dockerfile, /sshd_config\.kin/)

  const sshdCfg = fs.readFileSync(SSHD_CONFIG, 'utf8')
  for (const directive of [
    /^PermitRootLogin prohibit-password$/m,
    /^PasswordAuthentication no$/m,
    /^KbdInteractiveAuthentication no$/m,
    /^UsePAM no$/m,
    /^AuthorizedKeysFile \/var\/lib\/kin-slot\/ssh\/authorized_keys$/m,
    /^HostKey \/var\/lib\/kin-slot\/ssh\/ssh_host_ed25519_key$/m,
    /^PidFile \/run\/sshd\.pid$/m,
    /^AcceptEnv LANG LC_\*/m,
  ]) {
    assert.match(sshdCfg, directive, `sshd_config.kin missing directive ${directive}`)
  }

  const initText = fs.readFileSync(GUEST_INIT, 'utf8')
  const initCode = initText
    .split('\n')
    .filter((line) => !line.trimStart().startsWith('#'))
    .join('\n')
  assert.match(initCode, /\/run\/vm2api-crag/)
  assert.match(initCode, /RUN_KIN=\/run\/kin/)
  assert.match(initCode, /\$RUN_KIN\/crag-native-assets/)
  assert.match(initCode, /RUN_GUEST=\/run\/kin-guest/)
  assert.match(initCode, /chmod 0700 "\$RUN_KIN\/crag-native-assets"/)
  assert.match(initCode, /chmod 0770 "\$RUN_GUEST"/)
  assert.match(initCode, /mount -t tmpfs -o mode=0755,nosuid,nodev,noexec,size=4m tmpfs \/home/)
  assert.match(initCode, /mount --bind "\$STATE_DIR\/home" "\$SLOT_HOME"/)
  assert.doesNotMatch(initCode, /mkdir -p \/home\/kincli/)
  assert.match(initCode, /load_boot_env "\$STATE_DIR\/boot\.env"/)
  assert.match(initCode, /apply_kernel_uts_once/)
  assert.match(initCode, /--claude-dir "\$STATE_DIR\/home\/\.claude"/)
  assert.match(initCode, /--slot-uid "\$SLOT_UID"/)
  assert.match(initCode, /--slot-gid "\$SLOT_GID"/)
  assert.match(initCode, /--etc-tz-dir "\$ETC_TZ_DIR"/)
  assert.match(initCode, /mkdir -p \/run\/sshd/)
  assert.match(initCode, /"\$SSHD_BIN" -D -e -f "\$SSHD_CFG"/)
  assert.match(initCode, /kill -TERM "\$SSHD_PID"/)
  assert.match(initCode, /\/etc\/machine-id/)
  assert.match(initCode, /virtiofs/)
  assert.match(initCode, /virtio-kinstore/)
  assert.match(initCode, /kin-slot-agent/)
  assert.match(initCode, /kin-kernel-relay/)
  assert.match(initCode, /modprobe virtio_net/)
  assert.match(initCode, /\/sys\/class\/net\/\*/)
  assert.match(initCode, /"\$KIN_AGENT_TRANSPORT" != vsock/)
  assert.match(initCode, /setpriv --reuid="\$_eff_uid" --regid="\$_eff_gid"/)
  assert.match(initCode, /127\.0\.0\.1 localhost/)
  assert.match(initCode, /::1 localhost/)
  assert.match(initCode, /127\.0\.1\.1/)
  assert.match(initCode, /mount --bind "\$RUN_KIN\/hosts" \/etc\/hosts/)
  assert.match(initCode, /proc_alive\(\)/)
  assert.match(initCode, /mv -f "\$RUN_KIN\/\.crag\.pid\.tmp" "\$RUN_KIN\/crag\.pid"/)
  assert.match(initCode, /umount "\$SLOT_HOME"/)
  assert.match(initCode, /umount \/home/)
  assert.doesNotMatch(initCode, /cloud-init/)
  assert.doesNotMatch(initCode, /kin-crag-apparmor/)
  assert.doesNotMatch(initCode, /virtio-9p/)

  const entryText = fs.readFileSync(KVM_ENTRY, 'utf8')
  assert.match(entryText, /exec 3<>"\$VSOCK_DEV"/)
  assert.match(entryText, /net\.ifnames=0 biosdevname=0/)

  const buildScript = fs.readFileSync(BUILD_OS_SCRIPT, 'utf8')
  const osDockerfile = fs.readFileSync(OS_DOCKERFILE, 'utf8')
  const sharedPkgs = [
    'bash',
    'bubblewrap',
    'ca-certificates',
    'curl',
    'file',
    'git',
    'iproute2',
    'jq',
    'less',
    'locales',
    'ncurses-term',
    'nftables',
    'openssh-client',
    'procps',
    'python3',
    'ripgrep',
    'socat',
    'tzdata',
    'util-linux',
  ]
  const basePkgsMatch = buildScript.match(/^BASE_PKGS="([^"]+)"/m)
  assert.ok(basePkgsMatch, 'build-custom-debian13-os.sh must declare BASE_PKGS')
  assert.deepEqual(basePkgsMatch[1].split(',').sort(), [...sharedPkgs].sort())
  for (const pkg of sharedPkgs) {
    assert.match(osDockerfile, new RegExp(`\\b${pkg}\\b`), `docker/kin-os/debian-13/Dockerfile missing ${pkg}`)
  }
  assert.match(osDockerfile, /locale-gen en_US\.UTF-8/)
  assert.match(buildScript, /locale-gen en_US\.UTF-8/)
  assert.match(osDockerfile, /ln -sfn \/opt\/kin\/store\/claude\/current \/usr\/local\/bin\/claude/)
  assert.match(buildScript, /ln -sfn \/opt\/kin\/store\/claude\/current "\$1\/usr\/local\/bin\/claude"/)
  assert.match(buildScript, /EROFS_EXTRA_PKGS=\(kmod openssh-server\)/)
  assert.match(buildScript, /rm -f "\$\{ROOTFS_DIR\}"\/etc\/ssh\/ssh_host_\*_key\*/)
  assert.match(buildScript, /sshd_config\.kin/)
  assert.match(buildScript, /kin-guest-init/)
  assert.match(buildScript, /kin-slot-agent/)
  assert.match(buildScript, /kin-kernel-relay/)
  assert.match(
    buildScript,
    /ln -sfn \/opt\/kin\/store\/bin\/kin-oauth-auth "\$\{ROOTFS_DIR\}\/usr\/local\/bin\/kin-oauth-auth"/,
  )
  assert.match(
    buildScript,
    /ln -sfn \/opt\/kin\/store\/bin\/kin-worker "\$\{ROOTFS_DIR\}\/usr\/local\/bin\/kin-worker"/,
  )
  assert.match(buildScript, /home\/kincli\/\.claude/)
  assert.match(buildScript, /etc\/resolv\.conf/)
  assert.match(buildScript, /etc\/hosts/)

  // Stage a synthetic EROFS rootfs containing kin-guest-init + kin-slot-agent + kin-kernel-relay + sshd_config.kin
  // + /usr/local/bin/{claude,kin-oauth-auth,kin-worker} symlinks + managed-settings.json + /etc/hosts placeholder
  // and verify tools/os-image/verify-os-image-secrets.mjs passes with 0 violations.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-erofs-secret-gate-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const rootfs = path.join(tmp, 'rootfs')
  fs.mkdirSync(path.join(rootfs, 'usr', 'local', 'sbin'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'usr', 'local', 'bin'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'etc', 'ssh'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'home', 'kincli', '.claude'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'etc', 'claude-code', 'managed-settings.d'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'var', 'lib', 'kin-slot'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'run', 'kin'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'run', 'sshd'), { recursive: true })
  fs.mkdirSync(path.join(rootfs, 'run', 'vm2api-crag'), { recursive: true })
  fs.copyFileSync(GUEST_INIT, path.join(rootfs, 'usr', 'local', 'sbin', 'kin-guest-init'))
  fs.copyFileSync(SLOT_AGENT, path.join(rootfs, 'usr', 'local', 'sbin', 'kin-slot-agent'))
  fs.copyFileSync(KERNEL_RELAY, path.join(rootfs, 'usr', 'local', 'sbin', 'kin-kernel-relay'))
  fs.copyFileSync(SSHD_CONFIG, path.join(rootfs, 'etc', 'ssh', 'sshd_config.kin'))
  fs.symlinkSync('/opt/kin/store/claude/current', path.join(rootfs, 'usr', 'local', 'bin', 'claude'))
  fs.symlinkSync('/opt/kin/store/bin/kin-oauth-auth', path.join(rootfs, 'usr', 'local', 'bin', 'kin-oauth-auth'))
  fs.symlinkSync('/opt/kin/store/bin/kin-worker', path.join(rootfs, 'usr', 'local', 'bin', 'kin-worker'))
  fs.copyFileSync(
    path.join(REPO_ROOT, 'docker', 'kin-os', 'debian-13', 'managed-settings.json'),
    path.join(rootfs, 'etc', 'claude-code', 'managed-settings.json'),
  )
  fs.writeFileSync(path.join(rootfs, 'etc', 'machine-id'), '')
  fs.writeFileSync(path.join(rootfs, 'etc', 'resolv.conf'), '')
  fs.writeFileSync(path.join(rootfs, 'etc', 'hosts'), '')

  const scan = scanDirectoryForSecrets(rootfs)
  assert.equal(scan.ok, true, `secret gate failed: ${JSON.stringify(scan.violations)}`)
  assert.deepEqual(scan.violations, [])
})

unixTest(
  'kin-guest-init proc_alive + supervise_crag_once reaps SIGTERM-killed crag-v2 zombie and respawns with updated crag.pid',
  (t) => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-init-supervise-'))
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

    const runKin = path.join(tmp, 'run-kin')
    const storeDir = path.join(tmp, 'store')
    const cragDir = path.join(storeDir, 'crag', 'current')
    const fakeBin = path.join(tmp, 'fake-bin')
    fs.mkdirSync(runKin, { recursive: true })
    fs.mkdirSync(cragDir, { recursive: true })
    fs.mkdirSync(fakeBin, { recursive: true })
    fs.writeFileSync(path.join(runKin, 'kernel.json'), '{"rev":1}\n')

    // Pass-through setpriv shim so unprivileged test can run supervise_crag_once directly under /bin/sh.
    const fakeSetpriv = path.join(fakeBin, 'setpriv')
    fs.writeFileSync(
      fakeSetpriv,
      '#!/bin/sh\nwhile [ "$#" -gt 0 ]; do\n  if [ "$1" = "--" ]; then shift; break; fi\n  shift\ndone\nexec "$@"\n',
      { mode: 0o755 },
    )
    const stubCrag = path.join(cragDir, 'crag-v2')
    fs.writeFileSync(stubCrag, '#!/bin/sh\ntrap "exit 0" TERM\nwhile :; do sleep 1; done\n', { mode: 0o755 })

    // Extract function definitions from kin-guest-init (everything before trap/main execution).
    const initSrc = fs.readFileSync(GUEST_INIT, 'utf8')
    const markerIdx = initSrc.indexOf('\ntrap shutdown_guest ')
    assert.ok(markerIdx > 0, 'kin-guest-init missing main trap marker')
    const libPath = path.join(tmp, 'init-lib.sh')
    fs.writeFileSync(libPath, initSrc.slice(0, markerIdx + 1))

    const out = execFileSync(
      '/bin/sh',
      [
        '-eu',
        '-c',
        `
        . "$1"
        PATH="$2:$PATH"
        export PATH
        RUN_KIN="$3"
        STORE_DIR="$4"
        KIN_TZ="UTC"
        LANG="C.UTF-8"
        KINCLI_UID="$(id -u)"
        KINCLI_GID="$(id -g)"
        CRAG_PID=""
        supervise_crag_once
        pid1="$(cat "$RUN_KIN/crag.pid")"
        test -n "$pid1"
        proc_alive "$pid1"
        kill -TERM "$pid1"
        # Wait briefly so pid1 exits (possibly becoming a zombie under /bin/sh).
        i=0
        while [ "$i" -lt 30 ]; do
          if ! proc_alive "$pid1"; then
            break
          fi
          sleep 0.05 2>/dev/null || sleep 1
          i=$((i + 1))
        done
        # Re-run supervise_crag_once (as main loop does) after updating kernel.json.
        printf '{"rev":2}\\n' > "$RUN_KIN/kernel.json"
        supervise_crag_once
        pid2="$(cat "$RUN_KIN/crag.pid")"
        test -n "$pid2"
        test "$pid1" != "$pid2"
        proc_alive "$pid2"
        kill -TERM "$pid2" 2>/dev/null || true
        wait "$pid2" 2>/dev/null || true
        printf '%s %s\\n' "$pid1" "$pid2"
        `,
        '--',
        libPath,
        fakeBin,
        runKin,
        storeDir,
      ],
      { encoding: 'utf8' },
    )
    const [pid1, pid2] = out.trim().split(/\s+/)
    assert.ok(Number(pid1) > 1 && Number(pid2) > 1 && pid1 !== pid2)
  },
)

unixTest(
  'kin-kvm-entry auto-expands smaller slot-state.ext4 on boot without losing credentials and never shrinks',
  (t) => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-state-expand-'))
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

    // 1. Seed a legacy 32 MiB slot-state.ext4 via KIN_KVM_STATE_MB=32.
    const boot32 = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
      KIN_KVM_STATE_MB: '32',
    })
    assert.equal(fs.statSync(boot32.state_disk).size, 32 * 1024 * 1024)

    const envPath = { ...process.env, PATH: `/usr/sbin:/sbin:${process.env.PATH || '/usr/bin:/bin'}` }
    const credSrc = path.join(tmp, 'cred.json')
    const credPayload = '{"claudeAiOauth":{"accessToken":"sk-ant-oat01-preserve"}}\n'
    fs.writeFileSync(credSrc, credPayload)
    const writeCred = spawnSync(
      'debugfs',
      ['-w', '-R', `write ${credSrc} /home/.claude/credentials.json`, boot32.state_disk],
      {
        encoding: 'utf8',
        env: envPath,
      },
    )
    assert.equal(writeCred.status, 0, `debugfs write failed:\n${writeCred.stderr}`)

    // 2. Boot with default 1 GiB (KIN_KVM_DISK_GB=1, KIN_KVM_STATE_MB unset) -> auto-expands 32 MiB -> 1 GiB.
    const boot1g = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
      KIN_KVM_DISK_GB: '1',
    })
    assert.equal(fs.statSync(boot1g.state_disk).size, 1024 ** 3)
    assert.equal(
      execFileSync('debugfs', ['-R', 'cat /home/.claude/credentials.json', boot1g.state_disk], {
        encoding: 'utf8',
        env: envPath,
      }),
      credPayload,
    )
    const fsck1g = spawnSync('e2fsck', ['-fn', boot1g.state_disk], { encoding: 'utf8', env: envPath })
    assert.equal(fsck1g.status, 0, `e2fsck -fn after 1G expand failed:\n${fsck1g.stdout}\n${fsck1g.stderr}`)

    // 3. Boot with 2 GiB (max tier) -> auto-expands 1 GiB -> 2 GiB and preserves credentials.
    const boot2g = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
      KIN_KVM_DISK_GB: '2',
    })
    assert.equal(fs.statSync(boot2g.state_disk).size, 2 * 1024 ** 3)
    assert.equal(
      execFileSync('debugfs', ['-R', 'cat /home/.claude/credentials.json', boot2g.state_disk], {
        encoding: 'utf8',
        env: envPath,
      }),
      credPayload,
    )
    const fsck2g = spawnSync('e2fsck', ['-fn', boot2g.state_disk], { encoding: 'utf8', env: envPath })
    assert.equal(fsck2g.status, 0, `e2fsck -fn after 2G expand failed:\n${fsck2g.stdout}\n${fsck2g.stderr}`)

    // 4. Boot with smaller target (1 GiB) -> never shrinks existing 2 GiB state disk.
    const bootNoShrink = runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1042',
      KIN_KVM_DRY_RUN_VSOCK: '1',
      KIN_KVM_DISK_GB: '1',
    })
    assert.equal(fs.statSync(bootNoShrink.state_disk).size, 2 * 1024 ** 3)
  },
)

unixTest('state disk boot retries a marked resize without truncating and blocks failed verification', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-resize-pending-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const img = path.join(tmp, 'slot-state.ext4')
  fs.writeFileSync(img, Buffer.alloc(1024 * 1024))
  const entry = fs.readFileSync(KVM_ENTRY, 'utf8')
  const functions = ['resolve_state_mb', 'ensure_state_ext4']
    .map((name) => {
      const match = entry.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'))
      assert.ok(match, name)
      return match[0]
    })
    .join('\n')
  const toolsDir = path.join(tmp, 'tools')
  fs.mkdirSync(toolsDir)
  fs.writeFileSync(path.join(toolsDir, 'e2fsck'), '#!/bin/sh\necho fsck >> "$CALL_LOG"\nexit "${FSCK_EXIT:-0}"\n', {
    mode: 0o755,
  })
  fs.writeFileSync(
    path.join(toolsDir, 'resize2fs'),
    '#!/bin/sh\necho resize >> "$CALL_LOG"\nexit "${RESIZE_EXIT:-0}"\n',
    { mode: 0o755 },
  )
  const shell = `${functions}\nfind_e2fs_tool() { printf '%s/%s' "$TOOLS_DIR" "$1"; }\ndie() { echo "$*" >&2; exit 1; }\nlog() { :; }\nensure_state_ext4`
  const run = (extra = {}) =>
    spawnSync('bash', ['-eu', '-c', shell], {
      encoding: 'utf8',
      env: {
        ...process.env,
        SLOT_KVM: tmp,
        TOOLS_DIR: toolsDir,
        CALL_LOG: path.join(tmp, 'calls'),
        KIN_KVM_STATE_MB: '2',
        ...extra,
      },
    })
  assert.notEqual(run({ RESIZE_EXIT: '1' }).status, 0)
  assert.equal(fs.statSync(img).size, 2 * 1024 ** 2)
  assert.ok(fs.existsSync(`${img}.resize-pending`))
  const before = fs.readFileSync(path.join(tmp, 'calls'), 'utf8')
  assert.notEqual(run({ FSCK_EXIT: '4' }).status, 0)
  assert.equal(fs.readFileSync(path.join(tmp, 'calls'), 'utf8'), before + 'fsck\n')
  assert.ok(fs.existsSync(`${img}.resize-pending`))
  const recovered = run({ KIN_KVM_STATE_MB: '1' })
  assert.equal(recovered.status, 0, recovered.stderr)
  assert.equal(fs.statSync(img).size, 2 * 1024 ** 2)
  assert.equal(fs.existsSync(`${img}.resize-pending`), false)
  assert.ok(fs.readFileSync(path.join(tmp, 'calls'), 'utf8').endsWith('fsck\nresize\nfsck\n'))
})

unixTest('macOS slot computer: persona tools reach the state disk 0755 and the CPU stays host-vendor', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-macos-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const envPath = { ...process.env, PATH: `/usr/sbin:/sbin:${process.env.PATH || '/usr/bin:/bin'}` }

  // A Mac target with an Intel MacBook persona on an AMD host keeps the AMD CPUID.
  const hwDir = path.join(tmp, 'hw')
  fs.mkdirSync(hwDir)
  fs.writeFileSync(
    path.join(hwDir, 'hardware.json'),
    JSON.stringify({
      cpu_brand: '11th Gen Intel(R) Core(TM) i5-1135G7 @ 2.40GHz',
      cpu_family: 6,
      cpu_model: 140,
      cpu_stepping: 1,
    }),
  )
  fs.writeFileSync(path.join(hwDir, 'macos_persona.json'), '{"macos_product_version":"14.5"}')
  const planOut = execFileSync(
    '/bin/bash',
    [
      '-ceu',
      '. "$1"; load_hw_plan "$2/hardware.json"; printf "%s|%s" "$CPU_MODEL" "${not_applied:-}"',
      '--',
      LOAD_HW_PLAN,
      hwDir,
    ],
    { encoding: 'utf8', env: { ...process.env, KIN_KVM_ACCEL: 'kvm', KIN_KVM_HOST_CPU_VENDOR: 'amd' } },
  )
  const [cpu, skipped] = planOut.split('|')
  assert.match(cpu, /^max,kvm=off,-hypervisor,-svm/)
  assert.doesNotMatch(cpu, /Intel|family=6/)
  assert.match(skipped, /macos_cpu_model/)

  // kin-kvm-entry syncs the persona into slot-state.ext4: JSON + plist in /etc-override,
  // tools 0755 in /persona-bin, persona_volume.py in /persona-lib.
  const fp = path.join(tmp, 'slot-kvm', 'fingerprint')
  const bin = path.join(fp, 'persona', 'usr', 'local', 'bin')
  fs.mkdirSync(bin, { recursive: true })
  fs.mkdirSync(path.join(fp, 'persona', 'usr', 'local', 'lib'), { recursive: true })
  fs.mkdirSync(path.join(fp, 'persona', 'System', 'Library', 'CoreServices'), { recursive: true })
  fs.writeFileSync(path.join(fp, 'macos_persona.json'), '{"macos_product_version":"14.5"}')
  fs.writeFileSync(path.join(fp, 'persona', 'System', 'Library', 'CoreServices', 'SystemVersion.plist'), '<plist/>')
  // kin-computer writes its tools executable; a file that is not (a package import restores
  // every computer file 0644) never reaches /persona-bin.
  fs.writeFileSync(path.join(bin, 'sw_vers'), '#!/usr/bin/env python3\n', { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'ioreg'), '#!/usr/bin/env python3\n', { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'imported'), '#!/bin/sh\n', { mode: 0o644 })
  fs.writeFileSync(path.join(fp, 'persona', 'usr', 'local', 'lib', 'persona_volume.py'), 'layout = {}\n')
  const boot = () =>
    runEntryDryRun(tmp, {
      KIN_KVM_MODE: 'custom-erofs',
      KIN_KVM_STORE_MODE: 'auto',
      KIN_KVM_VSOCK_CID: '1044',
      KIN_KVM_DRY_RUN_VSOCK: '1',
    })
  const plan = boot()
  const stat = (p) => execFileSync('debugfs', ['-R', `stat ${p}`, plan.state_disk], { encoding: 'utf8', env: envPath })
  const cat = (p) => execFileSync('debugfs', ['-R', `cat ${p}`, plan.state_disk], { encoding: 'utf8', env: envPath })
  const ls = (dir) =>
    execFileSync('debugfs', ['-R', `ls -p ${dir}`, plan.state_disk], { encoding: 'utf8', env: envPath })
      .split('\n')
      .map((l) => l.split('/'))
      .filter((f) => f.length > 5 && f[2].startsWith('10'))
      .map((f) => f[5])
      .sort()
  const exists = (p) => /^Inode:\s+\d+/m.test(stat(p))
  assert.match(stat('/persona-bin/sw_vers'), /Type: regular\s+Mode:\s+0755/)
  assert.deepEqual(ls('/persona-bin'), ['ioreg', 'sw_vers'])
  assert.equal(cat('/etc-override/macos_persona.json'), '{"macos_product_version":"14.5"}')
  assert.equal(cat('/etc-override/SystemVersion.plist'), '<plist/>')
  assert.equal(cat('/persona-lib/persona_volume.py'), 'layout = {}\n')

  // The reused state disk follows the computer: a tool the persona dropped is removed, a new
  // persona replaces the old one.
  fs.rmSync(path.join(bin, 'ioreg'))
  fs.writeFileSync(path.join(fp, 'macos_persona.json'), '{"macos_product_version":"15.8.2"}')
  boot()
  assert.deepEqual(ls('/persona-bin'), ['sw_vers'])
  assert.equal(cat('/etc-override/macos_persona.json'), '{"macos_product_version":"15.8.2"}')

  // Back to a Linux computer: no persona JSON, plist, tool or library is left behind.
  fs.rmSync(path.join(fp, 'macos_persona.json'))
  boot()
  assert.equal(exists('/etc-override/macos_persona.json'), false)
  assert.equal(exists('/etc-override/SystemVersion.plist'), false)
  assert.deepEqual(ls('/persona-bin'), [])
  assert.deepEqual(ls('/persona-lib'), [])
  fs.writeFileSync(path.join(fp, 'macos_persona.json'), '{"macos_product_version":"14.5"}')

  // A persona that is not a JSON object fails the boot closed.
  fs.writeFileSync(path.join(fp, 'macos_persona.json'), '[]')
  assert.throws(
    () =>
      runEntryDryRun(tmp, {
        KIN_KVM_MODE: 'custom-erofs',
        KIN_KVM_STORE_MODE: 'auto',
        KIN_KVM_VSOCK_CID: '1044',
        KIN_KVM_DRY_RUN_VSOCK: '1',
      }),
    /macos_persona\.json is not a JSON object/,
  )

  // kin-guest-init puts the persona tools on crag's PATH only.
  const initSrc = fs.readFileSync(GUEST_INIT, 'utf8')
  assert.doesNotMatch(
    initSrc.slice(initSrc.indexOf('apply_macos_persona() {'), initSrc.indexOf('start_slot_agent() {')),
    /(^|[\s;])(src|tree|plist|f)=/m,
    'apply_macos_persona uses its own _amp_ names (POSIX sh has no local)',
  )
  assert.match(initSrc, /\napply_slot_identity_binds\napply_macos_persona\n/)
  const crag = initSrc.slice(initSrc.indexOf('supervise_crag_once() {'))
  assert.match(crag, /PATH="\$\{PERSONA_PATH:\+\$PERSONA_PATH:\}\$PATH"/)
  const agent = initSrc.slice(initSrc.indexOf('start_slot_agent() {'), initSrc.indexOf('start_kernel_relay() {'))
  assert.doesNotMatch(agent, /PERSONA_PATH/)
  assert.doesNotMatch(initSrc, /^PATH=.*kin-persona/m)
})

unixTest(
  'kin-guest-init apply_macos_persona stays inside KIN_GUEST_ROOT with and without the image mountpoints',
  (t) => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-persona-'))
    t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
    const initSrc = fs.readFileSync(GUEST_INIT, 'utf8')
    const markerIdx = initSrc.indexOf('\ntrap shutdown_guest ')
    assert.ok(markerIdx > 0, 'kin-guest-init missing main trap marker')
    const libPath = path.join(tmp, 'init-lib.sh')
    fs.writeFileSync(libPath, initSrc.slice(0, markerIdx + 1))

    // Watchdog: every absolute path handed to mount/chown/mkdir/chmod/cp/find must lie in the
    // scratch dir. Anything else (/Library, /Users, /etc, /System, /run/kin, ...) is recorded
    // and the call exits 97 before it runs. mount and chown are only logged; the others run.
    const fakeBin = path.join(tmp, 'fake-bin')
    fs.mkdirSync(fakeBin)
    const callLog = path.join(tmp, 'calls')
    const violations = path.join(tmp, 'violations')
    const guard = (tool, then) =>
      [
        '#!/bin/sh',
        'for a in "$@"; do',
        '  case "$a" in',
        `    *'/../'*|*/..) printf '${tool} %s\\n' "$a" >> "$KIN_TEST_VIOLATIONS"; exit 97 ;;`,
        '    "$KIN_TEST_TMP"|"$KIN_TEST_TMP"/*) ;;',
        `    /*) printf '${tool} %s\\n' "$a" >> "$KIN_TEST_VIOLATIONS"; exit 97 ;;`,
        '  esac',
        'done',
        then,
        '',
      ].join('\n')
    for (const tool of ['mount', 'chown']) {
      fs.writeFileSync(
        path.join(fakeBin, tool),
        guard(tool, `{ printf '${tool}'; for a in "$@"; do printf '|%s' "$a"; done; printf '\\n'; } >> "$CALL_LOG"`),
        { mode: 0o755 },
      )
    }
    for (const tool of ['mkdir', 'chmod', 'cp', 'find']) {
      fs.writeFileSync(path.join(fakeBin, tool), guard(tool, `PATH="$KIN_REAL_PATH" exec ${tool} "$@"`), {
        mode: 0o755,
      })
    }
    const shEnv = {
      ...process.env,
      CALL_LOG: callLog,
      KIN_TEST_TMP: tmp,
      KIN_TEST_VIOLATIONS: violations,
      KIN_REAL_PATH: process.env.PATH || '/usr/bin:/bin',
    }

    // The watchdog itself bites on a host path (the stubs never run anything).
    for (const [tool, args] of [
      ['chown', ['0:0', '/etc/passwd']],
      ['mount', ['--bind', path.join(tmp, 'x'), '/Users/demo']],
      ['mkdir', ['-p', `${tmp}/../escape`]],
    ]) {
      fs.writeFileSync(violations, '')
      const r = spawnSync(path.join(fakeBin, tool), args, { encoding: 'utf8', env: shEnv })
      assert.equal(r.status, 97, `${tool} ${args.join(' ')}`)
      assert.notEqual(fs.readFileSync(violations, 'utf8'), '')
    }
    assert.equal(fs.existsSync(path.join(path.dirname(tmp), 'escape')), false)

    const persona = '{"macos_product_version":"15.8.2"}'
    const run = (name, image) => {
      // The guest's own (production) paths, under a scratch root.
      const root = path.join(tmp, name)
      const at = (p) => path.join(root, p)
      fs.mkdirSync(at('var/lib/kin-slot/etc-override'), { recursive: true })
      fs.mkdirSync(at('var/lib/kin-slot/persona-bin'), { recursive: true })
      fs.mkdirSync(at('var/lib/kin-slot/persona-lib'), { recursive: true })
      fs.mkdirSync(at('var/lib/kin-slot/home'), { recursive: true })
      fs.mkdirSync(at('var/lib/kin-slot/managed-settings.d'), { recursive: true })
      fs.mkdirSync(at('run/kin'), { recursive: true })
      fs.writeFileSync(at('var/lib/kin-slot/etc-override/macos_persona.json'), persona)
      fs.writeFileSync(at('var/lib/kin-slot/etc-override/SystemVersion.plist'), '<plist/>')
      fs.writeFileSync(at('var/lib/kin-slot/persona-bin/sw_vers'), '#!/bin/sh\n', { mode: 0o755 })
      fs.writeFileSync(at('var/lib/kin-slot/persona-lib/persona_volume.py'), 'x = 1\n')
      if (image) {
        // The read-only image's mountpoints.
        fs.mkdirSync(at('var/lib/kin-persona'), { recursive: true })
        fs.mkdirSync(at('etc'), { recursive: true })
        fs.writeFileSync(at('etc/macos_persona.json'), '')
        for (const d of ['System', 'Library', 'Users']) fs.mkdirSync(at(d))
      }
      fs.writeFileSync(callLog, '')
      fs.writeFileSync(violations, '')
      const r = spawnSync(
        '/bin/sh',
        [
          '-eu',
          '-c',
          `
        . "$1"
        PATH="$2:$PATH"
        export PATH
        KIN_GUEST_ROOT="$3"
        SLOT_USER=demo
        SLOT_UID=4242
        SLOT_GID=4343
        apply_macos_persona
        printf '%s\\n%s\\n' "$PERSONA_ROOT" "$PERSONA_PATH"
        `,
          '--',
          libPath,
          fakeBin,
          root,
        ],
        { encoding: 'utf8', env: shEnv },
      )
      const bad = fs.readFileSync(violations, 'utf8')
      assert.equal(bad, '', `apply_macos_persona touched paths outside ${tmp}:\n${bad}`)
      assert.equal(r.status, 0, r.stderr)
      const [personaRoot, personaPath] = r.stdout.trim().split('\n')
      const calls = fs.readFileSync(callLog, 'utf8').trim().split('\n').filter(Boolean)
      return { root, at, personaRoot, personaPath, calls }
    }
    const mode = (p) => fs.statSync(p).mode & 0o777

    // An image with every mountpoint: tmpfs on the persona root, then /etc, /System, /Library
    // and /Users projected, all under the root.
    const full = run('full', true)
    const r = full.root
    const ro = 'remount,bind,ro,nosuid,nodev,noexec'
    const ms = `${r}/Library/Application Support/ClaudeCode/managed-settings.d`
    assert.deepEqual(full.calls, [
      `mount|-t|tmpfs|-o|mode=0755,nosuid,nodev,size=8m|tmpfs|${r}/var/lib/kin-persona`,
      `chown|-R|0:0|${r}/var/lib/kin-persona`,
      `mount|--bind|${r}/var/lib/kin-persona/macos_persona.json|${r}/etc/macos_persona.json`,
      `mount|-o|${ro}|${r}/etc/macos_persona.json`,
      `mount|--bind|${r}/var/lib/kin-persona/persona/System|${r}/System`,
      `mount|-o|${ro}|${r}/System`,
      `mount|-t|tmpfs|-o|mode=0755,nosuid,nodev,noexec,size=1m|tmpfs|${r}/Library`,
      `mount|--bind|${r}/var/lib/kin-slot/managed-settings.d|${ms}`,
      `mount|-o|${ro}|${ms}`,
      `mount|-t|tmpfs|-o|mode=0755,nosuid,nodev,noexec,size=4m|tmpfs|${r}/Users`,
      `chown|4242:4343|${r}/Users/demo`,
      `mount|--bind|${r}/var/lib/kin-slot/home|${r}/Users/demo`,
    ])
    // The guest-side globals keep the guest's paths; only the files moved under the root.
    assert.equal(full.personaRoot, '/var/lib/kin-persona')
    assert.equal(full.personaPath, `${r}/var/lib/kin-persona/persona/usr/local/bin`)
    assert.equal(fs.readFileSync(full.at('var/lib/kin-persona/macos_persona.json'), 'utf8'), persona)
    assert.equal(fs.readFileSync(full.at('var/lib/kin-persona/persona/etc/macos_persona.json'), 'utf8'), persona)
    assert.equal(fs.readFileSync(full.at('run/kin/macos_persona.json'), 'utf8'), persona)
    assert.equal(mode(full.at('run/kin/macos_persona.json')), 0o644)
    assert.equal(
      fs.readFileSync(full.at('var/lib/kin-persona/persona/System/Library/CoreServices/SystemVersion.plist'), 'utf8'),
      '<plist/>',
    )
    assert.equal(mode(path.join(full.personaPath, 'sw_vers')), 0o755)
    assert.equal(mode(full.at('var/lib/kin-persona/persona/usr/local/lib/persona_volume.py')), 0o644)
    assert.ok(fs.statSync(ms).isDirectory())
    assert.ok(fs.statSync(full.at('Users/demo')).isDirectory())
    assert.equal(mode(full.at('Users/demo')), 0o750)
    // The image's placeholder is only bind-mounted over, never written.
    assert.equal(fs.readFileSync(full.at('etc/macos_persona.json'), 'utf8'), '')

    // An image without any of those mountpoints: the tree lives under /run/kin, nothing is
    // mounted and no mountpoint is created.
    const bare = run('bare', false)
    const b = bare.root
    assert.deepEqual(bare.calls, [`chown|-R|0:0|${b}/run/kin/kin-persona`])
    assert.equal(bare.personaRoot, '/run/kin/kin-persona')
    assert.equal(bare.personaPath, `${b}/run/kin/kin-persona/persona/usr/local/bin`)
    assert.equal(fs.readFileSync(bare.at('run/kin/kin-persona/macos_persona.json'), 'utf8'), persona)
    assert.equal(
      fs.readFileSync(bare.at('run/kin/kin-persona/persona/System/Library/CoreServices/SystemVersion.plist'), 'utf8'),
      '<plist/>',
    )
    assert.equal(mode(path.join(bare.personaPath, 'sw_vers')), 0o755)
    for (const d of ['var/lib/kin-persona', 'etc', 'System', 'Library', 'Users']) {
      assert.equal(fs.existsSync(bare.at(d)), false, d)
    }
  },
)

unixTest('state disk persona sync fails closed on debugfs errors and re-checks /persona-bin before the switch', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-persona-sync-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const envPath = { ...process.env, PATH: `/usr/sbin:/sbin:${process.env.PATH || '/usr/bin:/bin'}` }
  const realDbg = execFileSync('/bin/sh', ['-c', 'command -v debugfs'], { encoding: 'utf8', env: envPath }).trim()
  assert.ok(realDbg, 'debugfs (e2fsprogs) is required')
  const img = path.join(tmp, 'slot-state.ext4')
  execFileSync('mke2fs', ['-q', '-F', '-t', 'ext4', img, '16M'], { env: envPath, stdio: 'ignore' })

  const entry = fs.readFileSync(KVM_ENTRY, 'utf8')
  const functions = [
    'debugfs_path_exists',
    'debugfs_ensure_dir',
    'debugfs_replace_file',
    'debugfs_list_dir',
    'debugfs_prune_files',
    'debugfs_verify_dir_manifest',
    'debugfs_remove_file',
    'sync_state_ext4_macos_persona',
  ]
    .map((name) => {
      const match = entry.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'))
      assert.ok(match, name)
      return match[0]
    })
    .join('\n')

  // The real debugfs behind one injected fault at a time.
  const fakeDbg = path.join(tmp, 'debugfs')
  fs.writeFileSync(
    fakeDbg,
    `#!/bin/sh
case "$FAULT:$1:$2" in
  'ls-io:-R:ls -p /persona-bin')
    echo 'debugfs 1.47.0 (5-Feb-2023)' >&2
    echo 'ls: EXT2 directory corrupted while reading directory /persona-bin' >&2
    exit 0 ;;
  'ls-exit:-R:ls -p /persona-bin') exit 3 ;;
  'ls-nonl:-R:ls -p /persona-bin')
    echo 'debugfs 1.47.0 (5-Feb-2023)' >&2
    printf '%s' 'ls: EXT2 directory corrupted while reading directory /persona-bin' >&2
    exit 0 ;;
esac
if [ "$1" = -w ] && [ "$2" = -f ]; then
  f="$3.fault"
  case "$FAULT" in
    keep-rm) sed '/^rm \\/persona-bin\\/ioreg$/d' "$3" > "$f" ;;
    mode-644) sed 's|^set_inode_field /persona-bin/sw_vers mode 0100755$|set_inode_field /persona-bin/sw_vers mode 0100644|' "$3" > "$f" ;;
    *) cp "$3" "$f" ;;
  esac
  "$REAL_DBG" -w -f "$f" "$4"
  rc=$?
  rm -f "$f"
  exit $rc
fi
exec "$REAL_DBG" "$@"
`,
    { mode: 0o755 },
  )

  // The slot computer: a macOS persona with two tools and a library.
  const fp = path.join(tmp, 'fingerprint')
  const bin = path.join(fp, 'persona', 'usr', 'local', 'bin')
  fs.mkdirSync(bin, { recursive: true })
  fs.mkdirSync(path.join(fp, 'persona', 'usr', 'local', 'lib'), { recursive: true })
  fs.writeFileSync(path.join(fp, 'macos_persona.json'), '{"macos_product_version":"15.8.2"}')
  fs.writeFileSync(path.join(bin, 'sw_vers'), '#!/usr/bin/env python3\n', { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'ioreg'), '#!/usr/bin/env python3\n', { mode: 0o755 })
  fs.writeFileSync(path.join(fp, 'persona', 'usr', 'local', 'lib', 'persona_volume.py'), 'layout = {}\n')

  const sync = (fault = '', disk = img) => {
    const syncDir = fs.mkdtempSync(path.join(tmp, 'sync-'))
    return spawnSync(
      'bash',
      [
        '-eu',
        '-c',
        `${functions}\ndie() { echo "FATAL: $*" >&2; exit 1; }\nlog() { :; }\nsync_state_ext4_macos_persona "$FAKE_DBG" "$SYNC_DIR"`,
      ],
      {
        encoding: 'utf8',
        env: {
          ...envPath,
          FAKE_DBG: fakeDbg,
          REAL_DBG: realDbg,
          FAULT: fault,
          SYNC_DIR: syncDir,
          STATE_IMG: disk,
          KIN_KVM_FINGERPRINT_DIR: fp,
          TMPDIR: tmp,
        },
      },
    )
  }
  const dbg = (...cmds) => {
    const f = path.join(tmp, 'cmds')
    fs.writeFileSync(f, `${cmds.join('\n')}\n`)
    execFileSync(realDbg, ['-w', '-f', f, img], { env: envPath, stdio: 'ignore' })
  }
  const ls = (dir) =>
    execFileSync(realDbg, ['-R', `ls -p ${dir}`, img], {
      encoding: 'utf8',
      env: envPath,
      stdio: ['ignore', 'pipe', 'ignore'],
    })
      .split('\n')
      .map((l) => l.split('/'))
      .filter((f) => f.length >= 7 && f[5] !== '' && f[5] !== '.' && f[5] !== '..')
      .map((f) => `${f[5]} ${f[2]}`)
      .sort()
  const published = () =>
    /^Inode:\s+\d+/m.test(
      execFileSync(realDbg, ['-R', 'stat /etc-override/macos_persona.json', img], {
        encoding: 'utf8',
        env: envPath,
        stdio: ['ignore', 'pipe', 'ignore'],
      }),
    )
  const blocked = (fault, why) => {
    const r = sync(fault)
    assert.notEqual(r.status, 0, `${fault}: sync must fail\n${r.stderr}`)
    assert.match(r.stderr, why, fault)
    assert.equal(published(), false, `${fault}: the persona switch must stay off`)
  }

  // A fresh disk (no /persona-bin yet): the not-found listing is empty, everything lands.
  dbg('mkdir /etc-override')
  let r = sync()
  assert.equal(r.status, 0, r.stderr)
  assert.deepEqual(ls('/persona-bin'), ['ioreg 100755', 'sw_vers 100755'])
  assert.deepEqual(ls('/persona-lib'), ['persona_volume.py 100644'])
  assert.equal(published(), true)

  // Reused disk: the persona dropped ioreg, and the disk carries a stale tool and a stale
  // symlink. All of them go, only the current tool stays.
  fs.rmSync(path.join(bin, 'ioreg'))
  const stale = path.join(tmp, 'stale')
  fs.writeFileSync(stale, '#!/bin/sh\n')
  dbg(`write ${stale} /persona-bin/old-tool`, 'symlink /persona-bin/old-link /usr/bin/true')
  r = sync()
  assert.equal(r.status, 0, r.stderr)
  assert.deepEqual(ls('/persona-bin'), ['sw_vers 100755'])
  assert.equal(published(), true)

  // A stale tool the prune failed to remove is caught by the re-check before the switch.
  dbg(`write ${stale} /persona-bin/ioreg`, 'set_inode_field /persona-bin/ioreg mode 0100755')
  blocked('keep-rm', /unexpected entry on .*\/persona-bin\/ioreg/)
  // A tool that is not 0755 on the disk.
  blocked('mode-644', /\/persona-bin\/sw_vers on .* is 100644, want 100755/)
  // A directory where only tools belong.
  // (the failed run above already pruned ioreg).
  dbg('mkdir /persona-bin/nested')
  blocked('', /unexpected entry on .*\/persona-bin\/nested/)
  dbg('rmdir /persona-bin/nested')
  // debugfs cannot read the directory (it still exits 0), or exits non-zero.
  blocked('ls-io', /debugfs ls \/persona-bin failed .*EXT2 directory corrupted/)
  blocked('ls-exit', /debugfs ls \/persona-bin failed .*exit=3/)
  // The error is the last stderr line and has no trailing newline.
  blocked('ls-nonl', /debugfs ls \/persona-bin failed .*EXT2 directory corrupted/)

  // Back to a clean run: the switch is on again with exactly the current tool.
  r = sync()
  assert.equal(r.status, 0, r.stderr)
  assert.deepEqual(ls('/persona-bin'), ['sw_vers 100755'])
  assert.equal(published(), true)

  // A Linux computer on a disk debugfs cannot open fails instead of keeping old tools.
  fs.rmSync(path.join(fp, 'macos_persona.json'))
  const garbage = path.join(tmp, 'garbage.ext4')
  fs.writeFileSync(garbage, Buffer.alloc(64 * 1024, 0x5a))
  r = sync('', garbage)
  assert.notEqual(r.status, 0)
  assert.match(r.stderr, /debugfs ls \/persona-bin failed/)
})

unixTest('kin-guest-init configure_locale keeps only a compiled KIN_LANG and pins LC_ALL to it', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-locale-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const src = fs.readFileSync(GUEST_INIT, 'utf8')
  const fns = ['configure_locale', 'locale_available']
    .map((name) => {
      const match = src.match(new RegExp(`^${name}\\(\\) \\{[\\s\\S]*?^\\}`, 'm'))
      assert.ok(match, name)
      return match[0]
    })
    .join('\n')
  // A guest whose `locale -a` lists only C, C.utf8, POSIX and en_US.utf8.
  const bin = path.join(tmp, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(path.join(bin, 'locale'), '#!/bin/sh\nprintf "C\\nC.utf8\\nPOSIX\\nen_US.utf8\\n"\n', {
    mode: 0o755,
  })
  const run = (lang) =>
    execFileSync(
      '/bin/sh',
      ['-eu', '-c', `${fns}\nKIN_LANG="$IN"\nconfigure_locale\nprintf '%s|%s' "$LANG" "$LC_ALL"`],
      {
        encoding: 'utf8',
        env: { PATH: `${bin}:/usr/bin:/bin`, IN: lang },
      },
    )
  assert.equal(run('en_US.UTF-8'), 'en_US.UTF-8|en_US.UTF-8')
  assert.equal(run('ja_JP.UTF-8'), 'C.UTF-8|C.UTF-8')
  assert.equal(run('zh_CN.UTF-8'), 'C.UTF-8|C.UTF-8')
  assert.equal(run('C.UTF-8'), 'C.UTF-8|C.UTF-8')
  assert.equal(run(''), 'en_US.UTF-8|en_US.UTF-8')
})
